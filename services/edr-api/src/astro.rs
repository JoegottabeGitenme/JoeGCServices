//! Astronomical calculations for the astro EDR collection.
//!
//! Provides on-demand computation of solar and lunar data for any location and time,
//! using the `astro` crate which implements algorithms from Jean Meeus's
//! "Astronomical Algorithms" and the `sunrise-sunset-calculator` crate for
//! accurate rise/set times using the NREL Solar Position Algorithm.

use astro::time as astro_time;
use astro::{lunar, sun};
use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use std::f64::consts::{PI, TAU};
use sunrise_sunset_calculator::spa::SpaData;
use sunrise_sunset_calculator::{
    SSC_DEFAULT_ATMOSPHERIC_REFRACTION, SSC_DEFAULT_ELEVATION, SSC_DEFAULT_PRESSURE,
    SSC_DEFAULT_TEMPERATURE,
};

/// Solar data for a specific location and time.
#[derive(Debug, Clone)]
pub struct SolarData {
    /// Sunrise time (Unix timestamp), None if no sunrise (polar night)
    pub sunrise: Option<i64>,
    /// Sunset time (Unix timestamp), None if no sunset (midnight sun)
    pub sunset: Option<i64>,
    /// Solar noon (Unix timestamp): the sun's transit nearest to the requested instant, i.e.
    /// the noon of the local solar day containing it (depends on longitude)
    pub solar_noon: i64,
    /// Sun altitude/elevation angle in degrees (-90 to 90, negative = below horizon).
    /// Geometric (no refraction); NaN when the date is outside the solar algorithm's range.
    pub altitude: f64,
    /// Sun azimuth in degrees (0=N, 90=E, 180=S, 270=W)
    pub azimuth: f64,
}

/// Lunar data for a specific location and time.
#[derive(Debug, Clone)]
pub struct LunarData {
    /// Moonrise time (Unix timestamp), None if no moonrise
    pub moonrise: Option<i64>,
    /// Moonset time (Unix timestamp), None if no moonset
    pub moonset: Option<i64>,
    /// Moon phase name
    pub phase: MoonPhase,
    /// Illuminated fraction (0.0 to 1.0)
    pub illumination: f64,
    /// Days since new moon (0-29.5 approximately)
    pub age_days: f64,
}

/// Moon phase enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoonPhase {
    NewMoon,
    WaxingCrescent,
    FirstQuarter,
    WaxingGibbous,
    FullMoon,
    WaningGibbous,
    LastQuarter,
    WaningCrescent,
}

impl MoonPhase {
    /// Get the phase name as a string for CoverageJSON output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NewMoon => "new_moon",
            Self::WaxingCrescent => "waxing_crescent",
            Self::FirstQuarter => "first_quarter",
            Self::WaxingGibbous => "waxing_gibbous",
            Self::FullMoon => "full_moon",
            Self::WaningGibbous => "waning_gibbous",
            Self::LastQuarter => "last_quarter",
            Self::WaningCrescent => "waning_crescent",
        }
    }

    /// Determine moon phase from age in days since new moon, assuming a mean lunation.
    ///
    /// Same eight sectors as [`MoonPhase::from_elongation`], with the principal phases in the
    /// middle of theirs. Prefer `from_elongation`: real lunations are not uniform.
    pub fn from_age(age_days: f64) -> Self {
        Self::from_elongation(age_days / SYNODIC_MONTH * 360.0)
    }

    /// Determine moon phase from the moon-sun elongation (difference of geocentric ecliptic
    /// longitudes, degrees, growing eastward: 0 = new, 90 = first quarter, 180 = full,
    /// 270 = last quarter).
    ///
    /// The circle is cut into eight 45-degree sectors centred on the four principal phases and
    /// the four intermediate ones, so "full_moon" is elongation 157.5..202.5 (the instant of
    /// full moon is in the middle of the bin, not on its edge).
    pub fn from_elongation(elongation_deg: f64) -> Self {
        let phase_index = ((elongation_deg.rem_euclid(360.0) + 22.5) / 45.0) as usize % 8;

        match phase_index {
            0 => Self::NewMoon,
            1 => Self::WaxingCrescent,
            2 => Self::FirstQuarter,
            3 => Self::WaxingGibbous,
            4 => Self::FullMoon,
            5 => Self::WaningGibbous,
            6 => Self::LastQuarter,
            _ => Self::WaningCrescent,
        }
    }
}

/// Convert chrono DateTime to Julian Day Number.
///
/// The Julian Day is the continuous count of days since the beginning of
/// the Julian Period (January 1, 4713 BCE).
pub fn datetime_to_jd(dt: &DateTime<Utc>) -> f64 {
    let date = astro_time::Date {
        year: dt.year() as i16,
        month: dt.month() as u8,
        decimal_day: dt.day() as f64
            + dt.hour() as f64 / 24.0
            + dt.minute() as f64 / 1440.0
            + dt.second() as f64 / 86400.0
            + dt.timestamp_subsec_nanos() as f64 / 86400_000_000_000.0,
        cal_type: astro_time::CalType::Gregorian,
    };
    astro_time::julian_day(&date)
}

/// Convert Julian Day Number back to `DateTime<Utc>`.
pub fn jd_to_datetime(jd: f64) -> DateTime<Utc> {
    // JD to Unix timestamp conversion
    // Unix epoch (1970-01-01 00:00:00) = JD 2440587.5
    const UNIX_EPOCH_JD: f64 = 2440587.5;
    let unix_timestamp = (jd - UNIX_EPOCH_JD) * 86400.0;

    let seconds = unix_timestamp.floor() as i64;
    let nanos = ((unix_timestamp - seconds as f64) * 1_000_000_000.0) as u32;

    DateTime::from_timestamp(seconds, nanos).unwrap_or(Utc::now())
}

/// The sun counts as "up" while its apparent elevation is at or above this (degrees): upper limb
/// on the horizon with standard refraction. Same criterion and SPA atmosphere as the
/// `sunrise-sunset-calculator` crate, whose rise/set instants agree with PyEphem/USNO to ~11 s.
const SUN_UP_ELEVATION_DEG: f64 = -0.8333;

/// Half a day in seconds: from a transit back to the previous / on to the next solar midnight.
const HALF_DAY_S: f64 = 43_200.0;

/// Is the sun up (rise/set criterion, with refraction) at this instant? `None` outside the
/// SPA's date range.
fn sun_is_up(lat: f64, lon: f64, unix: f64) -> Option<bool> {
    spa_at(lat, lon, unix, true).map(|spa| spa.e >= SUN_UP_ELEVATION_DEG)
}

/// The second at which the sun's visibility changes between `down_at` (sun down) and `up_at`
/// (sun up), by bisection. The two may be in either order; they are at most half a day apart,
/// so this is ~16 SPA evaluations whatever the latitude or season.
fn visibility_change(lat: f64, lon: f64, down_at: f64, up_at: f64) -> Option<i64> {
    let (mut down, mut up) = (down_at, up_at);
    while (up - down).abs() > 0.5 {
        let mid = (down + up) / 2.0;
        if sun_is_up(lat, lon, mid)? {
            up = mid;
        } else {
            down = mid;
        }
    }
    Some(((down + up) / 2.0).round() as i64)
}

/// Sunrise and sunset of the solar day whose solar noon (transit) is `solar_noon` (Unix
/// seconds, e.g. from [`solar_transit_near`]): the sunrise in the half day before that noon and
/// the sunset in the half day after it.
///
/// Returns `None` for an event that does not happen in that solar day:
/// - polar night (the sun is down even at noon): `(None, None)`;
/// - midnight sun (the sun is still up at both solar midnights): `(None, None)`;
/// - the first/last day of a midnight-sun period may have one of the two.
///
/// The search never leaves the day (the `sunrise-sunset-calculator` search walks until
/// visibility changes, i.e. into another month at high latitudes, at ~100x the cost), so a
/// polar date costs no more than any other.
pub fn sunrise_sunset_around_noon(
    lat: f64,
    lon: f64,
    solar_noon: f64,
) -> (Option<i64>, Option<i64>) {
    if sun_is_up(lat, lon, solar_noon) != Some(true) {
        return (None, None);
    }
    let before = solar_noon - HALF_DAY_S;
    let after = solar_noon + HALF_DAY_S;
    let sunrise = match sun_is_up(lat, lon, before) {
        Some(false) => visibility_change(lat, lon, before, solar_noon),
        _ => None,
    };
    let sunset = match sun_is_up(lat, lon, after) {
        Some(false) => visibility_change(lat, lon, after, solar_noon),
        _ => None,
    };
    (sunrise, sunset)
}

/// Compute sunrise and sunset times for a specific date and location.
///
/// Uses the NREL Solar Position Algorithm (SPA) for accurate calculations.
///
/// `date` is the LOCAL calendar date at that longitude (local mean solar time): the result is
/// the sunrise before and the sunset after the solar noon that falls on that local date. For
/// Denver on 2026-06-21 that is sunrise 11:32 UTC on the 21st and sunset 02:31 UTC on the 22nd;
/// for Fiji the sunrise is at 18:20 UTC on the 20th.
///
/// # Arguments
/// * `lat` - Latitude in degrees (-90 to 90, negative = south)
/// * `lon` - Longitude in degrees (-180 to 180, negative = west)
/// * `date` - The local date to compute sunrise/sunset for
///
/// # Returns
/// Tuple of (sunrise_timestamp, sunset_timestamp) in Unix seconds.
/// Returns (None, None) during polar night or midnight sun conditions
/// (see [`sunrise_sunset_around_noon`]).
pub fn compute_sunrise_sunset(lat: f64, lon: f64, date: NaiveDate) -> (Option<i64>, Option<i64>) {
    // 12:00 local mean solar time on that date, in UTC
    let Some(midday_utc) = date.and_hms_opt(12, 0, 0) else {
        return (None, None);
    };
    let local_mean_noon = midday_utc.and_utc().timestamp() as f64 - lon * 240.0;
    // the true transit is within the equation of time (~16 min) of it
    let solar_noon = solar_transit_near(lat, lon, local_mean_noon);
    sunrise_sunset_around_noon(lat, lon, solar_noon)
}

/// Unix seconds (fractional) to Julian Day (UT).
fn unix_to_jd(unix: f64) -> f64 {
    unix / 86400.0 + 2440587.5
}

/// Run the NREL Solar Position Algorithm for one instant.
///
/// `refraction` selects the atmosphere the rise/set search uses (the defaults of
/// `sunrise-sunset-calculator`); without it the elevation is the geometric (airless) one.
/// Returns `None` when the instant is outside the algorithm's range (years -2000..6000) or the
/// coordinates are out of bounds.
fn spa_at(lat: f64, lon: f64, unix: f64, refraction: bool) -> Option<SpaData> {
    let mut data = SpaData {
        jd: unix_to_jd(unix),
        delta_t: 0.0,
        longitude: lon,
        latitude: lat,
        elevation: SSC_DEFAULT_ELEVATION,
        pressure: if refraction {
            SSC_DEFAULT_PRESSURE
        } else {
            0.0
        },
        temperature: SSC_DEFAULT_TEMPERATURE,
        atmos_refract: SSC_DEFAULT_ATMOSPHERIC_REFRACTION,
        ..Default::default()
    };
    data.calculate().ok()?;
    Some(data)
}

/// Topocentric position of the sun's centre in the sky: `(altitude, azimuth)` in degrees.
///
/// Altitude is the geometric elevation above the astronomical horizon (-90..90, no atmospheric
/// refraction); azimuth is measured clockwise from true north (0..360, 90 = east).
/// Computed with the NREL SPA (ecliptic -> equatorial -> hour angle from apparent sidereal time
/// and longitude -> horizontal, with parallax). Agrees with PyEphem to better than 0.01 degrees.
///
/// Returns `None` outside the SPA's supported date range.
pub fn sun_position(lat: f64, lon: f64, datetime: &DateTime<Utc>) -> Option<(f64, f64)> {
    let unix = datetime.timestamp() as f64 + datetime.timestamp_subsec_nanos() as f64 / 1e9;
    let spa = spa_at(lat, lon, unix, false)?;
    let phi = lat.to_radians();
    let h = spa.h_prime.to_radians();
    let dec = spa.delta_prime.to_radians();
    // Meeus 13.5 gives the azimuth westward from south; +180 makes it eastward from north.
    let azimuth = (h
        .sin()
        .atan2(h.cos() * phi.sin() - dec.tan() * phi.cos())
        .to_degrees()
        + 180.0)
        .rem_euclid(360.0);
    Some((spa.e0, azimuth))
}

/// The sun's upper transit (local apparent solar noon) nearest to `unix`, in Unix seconds.
///
/// "Nearest" means within half a solar day either side, so the result is the noon of the local
/// solar day that contains the instant: it depends on longitude (4 minutes per degree) and on
/// the equation of time. Found by driving the SPA hour angle to zero; agrees with PyEphem's
/// `next_transit` to within a few seconds.
///
/// Outside the SPA's date range the mean solar noon (longitude only) is returned.
pub fn solar_transit_near(lat: f64, lon: f64, unix: f64) -> f64 {
    let mut t = unix;
    for _ in 0..4 {
        let Some(spa) = spa_at(lat, lon, t, false) else {
            // Mean solar time: local mean noon is when (UT + lon/15 h) = 12 h.
            let offset = (unix + lon * 240.0).rem_euclid(86_400.0) - 43_200.0;
            return unix - offset;
        };
        // Hour angle in (-180, 180]: positive after the transit.
        let h = (spa.h + 180.0).rem_euclid(360.0) - 180.0;
        t -= h * 240.0;
        if h.abs() < 1e-4 {
            break;
        }
    }
    t
}

/// Compute solar data for a specific location and time.
///
/// # Arguments
/// * `lat` - Latitude in degrees (-90 to 90, negative = south)
/// * `lon` - Longitude in degrees (-180 to 180, negative = west)
/// * `datetime` - UTC datetime for the calculation
///
/// # Returns
/// Solar data including sunrise, sunset, position, etc.
pub fn compute_solar(lat: f64, lon: f64, datetime: &DateTime<Utc>) -> SolarData {
    compute_solar_with_day(lat, lon, datetime, None).0
}

/// Sunrise/sunset of one solar day, remembered between consecutive instants of a series.
#[derive(Debug, Clone, Copy)]
struct SolarDay {
    /// Solar noon (transit), Unix seconds.
    noon: f64,
    sunrise: Option<i64>,
    sunset: Option<i64>,
}

/// [`compute_solar`] that reuses `previous` when the instant belongs to the same solar day (its
/// nearest transit is the same one), so a series searches for rise/set once per day rather than
/// once per instant.
fn compute_solar_with_day(
    lat: f64,
    lon: f64,
    datetime: &DateTime<Utc>,
    previous: Option<SolarDay>,
) -> (SolarData, SolarDay) {
    let (altitude, azimuth) = sun_position(lat, lon, datetime).unwrap_or((f64::NAN, f64::NAN));

    // The solar day this instant belongs to is the one whose noon is nearest: from one solar
    // midnight to the next. Its sunrise and sunset are "today's" for an observer at that
    // longitude at that instant - whatever the UTC date says (F-MET-05).
    let unix = datetime.timestamp() as f64 + datetime.timestamp_subsec_nanos() as f64 / 1e9;
    let noon = solar_transit_near(lat, lon, unix);

    let day = match previous {
        Some(day) if (day.noon - noon).abs() < 60.0 => day,
        _ => {
            let (sunrise, sunset) = sunrise_sunset_around_noon(lat, lon, noon);
            SolarDay {
                noon,
                sunrise,
                sunset,
            }
        }
    };

    (
        SolarData {
            sunrise: day.sunrise,
            sunset: day.sunset,
            solar_noon: day.noon.round() as i64,
            altitude,
            azimuth,
        },
        day,
    )
}

/// [`compute_solar`] for a series of instants at one place. Equivalent to mapping
/// `compute_solar` over `times`, but the rise/set search runs once per solar day when
/// consecutive instants share one (a 1000-step hourly request covers 42 days, not 1000).
pub fn compute_solar_series(lat: f64, lon: f64, times: &[DateTime<Utc>]) -> Vec<SolarData> {
    let mut previous = None;
    times
        .iter()
        .map(|time| {
            let (solar, day) = compute_solar_with_day(lat, lon, time, previous);
            previous = Some(day);
            solar
        })
        .collect()
}

/// Mean synodic month in days.
const SYNODIC_MONTH: f64 = 29.530588853;

/// Moon-sun elongation along the ecliptic (radians, 0..2pi, 0 = new, pi = full) and the
/// illuminated fraction of the lunar disk (Meeus ch. 48: phase angle from the geocentric
/// elongation and the two distances) at Julian Ephemeris Day `jde`.
fn moon_elongation_and_illumination(jde: f64) -> (f64, f64) {
    const KM_PER_AU: f64 = 149_597_870.7;
    let (moon, moon_dist_km) = lunar::geocent_ecl_pos(jde);
    let (sun_pos, sun_dist_au) = sun::geocent_ecl_pos(jde);
    let elongation = (moon.long - sun_pos.long).rem_euclid(TAU);
    let illumination = lunar::illum_frac_frm_ecl_coords(
        moon.long,
        moon.lat,
        sun_pos.long,
        moon_dist_km,
        sun_dist_au * KM_PER_AU,
    );
    (elongation, illumination.clamp(0.0, 1.0))
}

/// Compute lunar data for a specific location and time.
///
/// Illumination and phase come from the actual sun-moon geometry (geocentric; `lat`/`lon` do
/// not matter at this precision), the age from the actual preceding new moon.
///
/// # Arguments
/// * `lat` - Latitude in degrees (-90 to 90, negative = south)
/// * `lon` - Longitude in degrees (-180 to 180, negative = west)
/// * `datetime` - UTC datetime for the calculation
///
/// # Returns
/// Lunar data including moonrise, moonset, phase, illumination, etc.
pub fn compute_lunar(_lat: f64, _lon: f64, datetime: &DateTime<Utc>) -> LunarData {
    // The lunar and solar theories take dynamical time (TT = UT + delta T, ~69 s in the 2020s).
    const DELTA_T_DAYS: f64 = 69.2 / 86_400.0;
    let jde = datetime_to_jd(datetime) + DELTA_T_DAYS;

    let (elongation, illumination) = moon_elongation_and_illumination(jde);

    // Age = time since the last new moon (elongation 0). Start from the mean-motion estimate
    // and refine with Newton steps on the real elongation; each step shrinks the error ~10x.
    let mut new_moon = jde - elongation / TAU * SYNODIC_MONTH;
    for _ in 0..6 {
        let (e, _) = moon_elongation_and_illumination(new_moon);
        // signed distance from conjunction, in (-pi, pi]
        let e = if e > PI { e - TAU } else { e };
        new_moon -= e / TAU * SYNODIC_MONTH;
        if e.abs() < 1e-7 {
            break;
        }
    }
    let age_days = (jde - new_moon).max(0.0);

    // Phase name from the real elongation (not from the age: lunations are not uniform)
    let phase = MoonPhase::from_elongation(elongation.to_degrees());

    // For now, return None for moonrise/moonset
    // TODO: Implement accurate transit time calculations
    let moonrise = None;
    let moonset = None;

    LunarData {
        moonrise,
        moonset,
        phase,
        illumination,
        age_days,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn test_datetime_to_jd_conversion() {
        // Test known value: January 1, 2000, 12:00 UTC = JD 2451545.0
        let dt = Utc.with_ymd_and_hms(2000, 1, 1, 12, 0, 0).unwrap();
        let jd = datetime_to_jd(&dt);
        assert!((jd - 2451545.0).abs() < 0.001);
    }

    #[test]
    fn test_jd_to_datetime_roundtrip() {
        let original = Utc.with_ymd_and_hms(2026, 1, 15, 14, 30, 45).unwrap();
        let jd = datetime_to_jd(&original);
        let converted = jd_to_datetime(jd);

        // Allow small precision loss (within 1 second)
        assert!((original.timestamp() - converted.timestamp()).abs() <= 1);
    }

    #[test]
    fn test_moon_phase_from_age() {
        assert_eq!(MoonPhase::from_age(0.0), MoonPhase::NewMoon);
        assert_eq!(MoonPhase::from_age(7.4), MoonPhase::FirstQuarter);
        assert_eq!(MoonPhase::from_age(14.8), MoonPhase::FullMoon);
        // 22.1 days is in the last quarter phase (between 22.1 and 25.9)
        let phase_at_22 = MoonPhase::from_age(22.1);
        assert!(matches!(
            phase_at_22,
            MoonPhase::WaningGibbous | MoonPhase::LastQuarter
        ));
    }

    #[test]
    fn test_solar_data_sanity() {
        // Test for San Francisco on a known date
        let dt = Utc.with_ymd_and_hms(2026, 1, 15, 20, 0, 0).unwrap();
        let solar = compute_solar(37.77, -122.42, &dt);

        // Sunrise/sunset should be computed (not None) for typical latitudes
        assert!(solar.sunrise.is_some(), "Sunrise should be computed");
        assert!(solar.sunset.is_some(), "Sunset should be computed");

        // Verify sunrise comes before sunset
        if let (Some(sunrise), Some(sunset)) = (solar.sunrise, solar.sunset) {
            assert!(sunrise < sunset, "Sunrise should occur before sunset");
        }

        // Solar noon is the local transit: San Francisco (122.42W) ~20:19 UTC in mid January
        let noon_dt = Utc.with_ymd_and_hms(2026, 1, 15, 20, 19, 0).unwrap();
        assert!(
            (solar.solar_noon - noon_dt.timestamp()).abs() < 120,
            "solar noon {}",
            solar.solar_noon
        );
        // ... and 12 hours of longitude away it is 12 hours earlier/later, not 12:00 UTC
        let fiji = compute_solar(
            -17.7,
            178.0,
            &Utc.with_ymd_and_hms(2026, 9, 23, 0, 0, 0).unwrap(),
        );
        let fiji_noon = Utc
            .with_ymd_and_hms(2026, 9, 23, 0, 0, 30)
            .unwrap()
            .timestamp();
        assert!(
            (fiji.solar_noon - fiji_noon).abs() < 120,
            "fiji solar noon {}",
            fiji.solar_noon
        );

        // Azimuth should be valid (0-360)
        assert!(solar.azimuth >= 0.0 && solar.azimuth < 360.0);
        assert!((-90.0..=90.0).contains(&solar.altitude));
    }

    #[test]
    fn test_sun_position_against_ephem_and_cardinal_directions() {
        let at = |y, mo, d, h| Utc.with_ymd_and_hms(y, mo, d, h, 0, 0).unwrap();
        // Reference: PyEphem (pressure 0). Denver 2026-06-21T18Z alt 69.110 az 136.697.
        let (alt, az) = sun_position(39.7392, -104.9903, &at(2026, 6, 21, 18)).unwrap();
        assert!((alt - 69.110).abs() < 0.05, "alt {alt}");
        assert!((az - 136.697).abs() < 0.05, "az {az}");
        // London midnight in December: far below the horizon, roughly north.
        let (alt, az) = sun_position(51.5, -0.12, &at(2026, 12, 21, 0)).unwrap();
        assert!((alt - -61.934).abs() < 0.05, "alt {alt}");
        assert!(!(20.0..=340.0).contains(&az), "az {az}");
        // Greenwich: morning sun east of south, afternoon sun west of south.
        let (_, az_am) = sun_position(51.5, 0.0, &at(2026, 3, 20, 9)).unwrap();
        let (_, az_pm) = sun_position(51.5, 0.0, &at(2026, 3, 20, 15)).unwrap();
        assert!(az_am > 90.0 && az_am < 180.0, "morning azimuth {az_am}");
        assert!(az_pm > 180.0 && az_pm < 270.0, "afternoon azimuth {az_pm}");
        // Dates outside the algorithm's range do not panic.
        assert!(sun_position(0.0, 0.0, &at(9000, 1, 1, 0)).is_none());
    }

    #[test]
    fn test_sunrise_sunset_denver() {
        // Test sunrise/sunset for Denver, CO on January 14, 2026
        // Expected: sunrise ~7:15 AM MST, sunset ~5:15 PM MST
        let date = NaiveDate::from_ymd_opt(2026, 1, 14).unwrap();
        let (sunrise, sunset) = compute_sunrise_sunset(39.7392, -104.9903, date);

        assert!(sunrise.is_some(), "Denver should have sunrise on Jan 14");
        assert!(sunset.is_some(), "Denver should have sunset on Jan 14");

        if let (Some(sr), Some(ss)) = (sunrise, sunset) {
            // Convert to DateTime for easier debugging
            let sr_dt = Utc.timestamp_opt(sr, 0).unwrap();
            let ss_dt = Utc.timestamp_opt(ss, 0).unwrap();

            println!("Sunrise: {} (timestamp: {})", sr_dt, sr);
            println!("Sunset: {} (timestamp: {})", ss_dt, ss);

            // Verify sunrise before sunset
            assert!(
                sr < ss,
                "Sunrise ({}) should occur before sunset ({})",
                sr_dt,
                ss_dt
            );

            // Verify they're within a reasonable range (sunrise should be morning-ish in UTC)
            // Denver is UTC-7, so 7 AM local = 14:00 UTC
            let sr_hour = sr_dt.hour();
            assert!(
                sr_hour >= 12 && sr_hour <= 16,
                "Sunrise hour should be reasonable (~14 UTC for Denver MST), got {} ({})",
                sr_hour,
                sr_dt
            );

            // Sunset in Denver (~5 PM MST = ~midnight UTC or 00:00 next day)
            // Could be late on Jan 14 or early on Jan 15 in UTC
            let time_diff = ss - sr;
            assert!(
                time_diff >= (8 * 3600) && time_diff <= (12 * 3600),
                "Time between sunrise and sunset should be 8-12 hours, got {} hours",
                time_diff / 3600
            );
        }
    }

    #[test]
    fn test_polar_night_and_midnight_sun_return_none() {
        let on = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // Longyearbyen (78.2N): polar night in mid January, midnight sun at the June solstice
        assert_eq!(
            compute_sunrise_sunset(78.22, 15.63, on(2026, 1, 15)),
            (None, None)
        );
        assert_eq!(
            compute_sunrise_sunset(78.22, 15.63, on(2026, 6, 21)),
            (None, None)
        );
        // 70N: still polar night on 15 January (PyEphem: NeverUpError); the old search
        // returned the sunrise of 17 January
        assert_eq!(
            compute_sunrise_sunset(70.0, 20.0, on(2026, 1, 15)),
            (None, None)
        );
        // McMurdo (77.85S): the seasons the other way round
        assert_eq!(
            compute_sunrise_sunset(-77.85, 166.67, on(2026, 6, 21)),
            (None, None)
        );
        assert_eq!(
            compute_sunrise_sunset(-77.85, 166.67, on(2026, 12, 21)),
            (None, None)
        );
        // the poles themselves do not panic
        assert_eq!(
            compute_sunrise_sunset(90.0, 0.0, on(2026, 6, 21)),
            (None, None)
        );
        assert_eq!(
            compute_sunrise_sunset(-90.0, 0.0, on(2026, 6, 21)),
            (None, None)
        );
        // ... and at the equinox the same places have an ordinary day
        let (rise, set) = compute_sunrise_sunset(78.22, 15.63, on(2026, 3, 20));
        let (rise, set) = (rise.unwrap(), set.unwrap());
        assert!(
            set - rise > 11 * 3600 && set - rise < 14 * 3600,
            "{}",
            set - rise
        );
    }

    /// An event returned for a date is that date's: within half a day of its solar noon, never
    /// another month's (F-MET-04), for every place and season.
    #[test]
    fn test_sunrise_and_sunset_stay_within_their_own_solar_day() {
        for lat in [
            -89.0, -78.0, -66.6, -45.0, 0.0, 45.0, 65.7, 66.6, 70.0, 80.0, 89.0,
        ] {
            for lon in [-179.9, -105.0, 0.0, 139.7, 179.9] {
                for day in (0..365).step_by(9) {
                    let date =
                        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + chrono::Duration::days(day);
                    let noon = date.and_hms_opt(12, 0, 0).unwrap().and_utc().timestamp()
                        - (lon * 240.0) as i64;
                    let (rise, set) = compute_sunrise_sunset(lat, lon, date);
                    if let Some(rise) = rise {
                        assert!(
                            rise < noon + 1200 && rise > noon - 44_400,
                            "{lat},{lon} {date}: sunrise {rise} vs local noon {noon}"
                        );
                    }
                    if let Some(set) = set {
                        assert!(
                            set > noon - 1200 && set < noon + 44_400,
                            "{lat},{lon} {date}: sunset {set} vs local noon {noon}"
                        );
                    }
                }
            }
        }
    }

    /// WX-095: whenever the sun is up, the sunrise/sunset pair returned for that instant contains
    /// it - at every longitude and in both seasons (it used to depend on whether the sun
    /// happened to be up at 03:00 UTC: Alaska in summer got yesterday's pair).
    #[test]
    fn test_daytime_instant_is_between_its_sunrise_and_sunset() {
        // (place, lat, lon)
        let places = [
            ("anchorage", 61.2, -149.9),
            ("adak", 51.88, -176.65),
            ("honolulu", 21.3, -157.86),
            ("denver", 39.7392, -104.9903),
            ("london", 51.5, -0.12),
            ("tokyo", 35.68, 139.69),
            ("guam", 13.4, 144.8),
            ("sydney", -33.87, 151.21),
            ("fiji", -17.7, 178.0),
        ];
        let mut checked = 0;
        for (name, lat, lon) in places {
            for (y, m, d) in [(2026, 6, 21), (2026, 12, 21), (2026, 3, 20)] {
                for hour in 0..24 {
                    let t = Utc.with_ymd_and_hms(y, m, d, hour, 0, 0).unwrap();
                    let s = compute_solar(lat, lon, &t);
                    let (rise, set) = (s.sunrise.unwrap(), s.sunset.unwrap());
                    assert!(rise < s.solar_noon && s.solar_noon < set, "{name} {t}");
                    assert!((s.solar_noon - t.timestamp()).abs() <= 43_300, "{name} {t}");
                    let up = s.altitude > 0.0;
                    let inside = rise <= t.timestamp() && t.timestamp() <= set;
                    // within a degree of the horizon either answer is right (refraction)
                    if s.altitude.abs() > 1.0 {
                        assert_eq!(
                            up, inside,
                            "{name} at {t}: altitude {:.1}, sunrise {rise}, sunset {set}",
                            s.altitude
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 500);
    }

    /// F-CLIENT-09: folkweather-mcp asks at local noon and at local noon yesterday. Guam
    /// (UTC+10) at 02:00Z on the 26th must get the sunrise of ~20:20Z on the 25th (06:20 ChST
    /// that morning) and that evening's sunset, and "yesterday" exactly the day before.
    #[test]
    fn test_local_noon_queries_get_that_local_days_pair() {
        let noon = Utc.with_ymd_and_hms(2026, 12, 26, 2, 0, 0).unwrap();
        let today = compute_solar(13.4, 144.8, &noon);
        let yesterday = compute_solar(13.4, 144.8, &(noon - chrono::Duration::days(1)));
        let (rise, set) = (today.sunrise.unwrap(), today.sunset.unwrap());
        let expected_rise = Utc
            .with_ymd_and_hms(2026, 12, 25, 20, 38, 0)
            .unwrap()
            .timestamp();
        assert!((rise - expected_rise).abs() < 1800, "sunrise {rise}");
        assert!(rise < noon.timestamp() && noon.timestamp() < set);
        assert!(set - rise > 11 * 3600 && set - rise < 12 * 3600);
        let day = 86_400;
        assert!((rise - yesterday.sunrise.unwrap() - day).abs() < 120);
        assert!((set - yesterday.sunset.unwrap() - day).abs() < 120);
    }

    #[test]
    fn test_solar_series_matches_per_instant_computation() {
        let start = Utc.with_ymd_and_hms(2026, 6, 20, 0, 0, 0).unwrap();
        let times: Vec<_> = (0..72)
            .map(|h| start + chrono::Duration::hours(h))
            .collect();
        for (lat, lon) in [(61.2, -149.9), (-17.7, 178.0), (78.22, 15.63)] {
            let series = compute_solar_series(lat, lon, &times);
            assert_eq!(series.len(), times.len());
            for (t, got) in times.iter().zip(&series) {
                let want = compute_solar(lat, lon, t);
                assert_eq!(got.sunrise, want.sunrise, "{lat},{lon} {t}");
                assert_eq!(got.sunset, want.sunset, "{lat},{lon} {t}");
                assert!(
                    (got.solar_noon - want.solar_noon).abs() <= 1,
                    "{lat},{lon} {t}"
                );
                assert_eq!(got.altitude, want.altitude);
            }
            // three days of hourly instants are three or four solar days, not 72
            let mut noons: Vec<i64> = series.iter().map(|s| s.solar_noon).collect();
            noons.dedup();
            assert!(noons.len() <= 4, "{} distinct solar noons", noons.len());
        }
    }

    #[test]
    fn test_lunar_data_sanity() {
        let dt = Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
        let lunar = compute_lunar(37.77, -122.42, &dt);

        // Illumination should be between 0 and 1
        assert!(lunar.illumination >= 0.0 && lunar.illumination <= 1.0);

        // Age should be within a synodic month
        assert!(lunar.age_days >= 0.0 && lunar.age_days < 30.0);

        // Phase should have a valid string representation
        assert!(!lunar.phase.as_str().is_empty());
    }

    /// Reference instants from PyEphem: full moon 2026-01-03T10:03Z (illumination 0.9986),
    /// new moon 2026-01-18T19:52Z (0.0009), first quarter 2026-01-26T04:48Z,
    /// last quarter 2026-01-10T15:48Z.
    #[test]
    fn test_lunar_phase_illumination_and_age_at_known_phases() {
        let at = |d, h, mi| Utc.with_ymd_and_hms(2026, 1, d, h, mi, 0).unwrap();
        let full = compute_lunar(0.0, 0.0, &at(3, 10, 3));
        assert_eq!(full.phase, MoonPhase::FullMoon);
        assert!(full.illumination > 0.99, "{}", full.illumination);
        assert!((full.age_days - 14.35).abs() < 0.05, "{}", full.age_days);

        let just_after_new = compute_lunar(0.0, 0.0, &at(18, 20, 52));
        assert_eq!(just_after_new.phase, MoonPhase::NewMoon);
        assert!(just_after_new.illumination < 0.01);
        assert!(
            (just_after_new.age_days - 1.0 / 24.0).abs() < 0.01,
            "{}",
            just_after_new.age_days
        );
        let just_before_new = compute_lunar(0.0, 0.0, &at(18, 18, 52));
        assert_eq!(just_before_new.phase, MoonPhase::NewMoon);
        assert!(just_before_new.age_days > 29.0 && just_before_new.age_days < 30.0);

        let first_quarter = compute_lunar(0.0, 0.0, &at(26, 4, 48));
        assert_eq!(first_quarter.phase, MoonPhase::FirstQuarter);
        assert!((first_quarter.illumination - 0.5).abs() < 0.02);
        let last_quarter = compute_lunar(0.0, 0.0, &at(10, 15, 48));
        assert_eq!(last_quarter.phase, MoonPhase::LastQuarter);
        assert!((last_quarter.illumination - 0.5).abs() < 0.02);

        // Between the principal phases
        assert_eq!(
            compute_lunar(0.0, 0.0, &at(22, 12, 0)).phase,
            MoonPhase::WaxingCrescent
        );
        assert_eq!(
            compute_lunar(0.0, 0.0, &at(7, 0, 0)).phase,
            MoonPhase::WaningGibbous
        );
    }

    #[test]
    fn test_moon_phase_from_elongation_sectors() {
        assert_eq!(MoonPhase::from_elongation(0.0), MoonPhase::NewMoon);
        assert_eq!(MoonPhase::from_elongation(359.0), MoonPhase::NewMoon);
        assert_eq!(MoonPhase::from_elongation(22.6), MoonPhase::WaxingCrescent);
        assert_eq!(MoonPhase::from_elongation(90.0), MoonPhase::FirstQuarter);
        assert_eq!(MoonPhase::from_elongation(135.0), MoonPhase::WaxingGibbous);
        assert_eq!(MoonPhase::from_elongation(180.0), MoonPhase::FullMoon);
        assert_eq!(MoonPhase::from_elongation(225.0), MoonPhase::WaningGibbous);
        assert_eq!(MoonPhase::from_elongation(270.0), MoonPhase::LastQuarter);
        assert_eq!(MoonPhase::from_elongation(315.0), MoonPhase::WaningCrescent);
        assert_eq!(MoonPhase::from_elongation(-90.0), MoonPhase::LastQuarter);
    }

    #[test]
    fn test_moon_phase_string_values() {
        assert_eq!(MoonPhase::NewMoon.as_str(), "new_moon");
        assert_eq!(MoonPhase::FullMoon.as_str(), "full_moon");
        assert_eq!(MoonPhase::FirstQuarter.as_str(), "first_quarter");
        assert_eq!(MoonPhase::WaxingCrescent.as_str(), "waxing_crescent");
    }
}
