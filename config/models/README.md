# Model Configuration

This directory contains YAML configuration files for each weather data model/source.
Each file defines the data source, grid properties, schedule, and available parameters.

## Validation

Run the validation script to check all configuration files:

```bash
# Validate all YAML files
./validate.py

# Validate with verbose output
./validate.py -v

# Validate specific files
./validate.py gfs.yaml hrrr.yaml

# Quiet mode (errors only)
./validate.py -q
```

## Adding a New Model

1. Copy an existing configuration file as a template
2. Update all sections for your model
3. Run `./validate.py your_model.yaml` to check for errors
4. Test with the ingester and WMS API

## Configuration Schema

### `model` (required)

Basic model identification.

```yaml
model:
  id: gfs                              # Unique identifier (lowercase, alphanumeric)
  name: "GFS - Global Forecast System" # Display name
  description: "..."                   # Optional description
  enabled: true                        # Enable/disable this model
```

`enabled: false` stops the downloader fetching the model, but on its own it does **not**
delete anything: the ingester's retention keeps applying the model's normal `retention`
settings to whatever is already in the catalog. Several models are disabled for reasons
unrelated to freeing space (the NLDAS models are off until their upstream request is fixed
and keep their data, VIIRS is ingested by hand), so purging is opt-in per model with
`retention.purge_when_disabled: true` (see [`retention`](#retention-recommended)).

WMS/WMTS layers and EDR collections are only advertised while the catalog has data for
them. When disabling a model for good, also remove its `config/layers/` and `config/edr/`
entries so they disappear immediately instead of when the purge finishes.

### `dimensions` (recommended)

Defines which WMS/WMTS dimensions are exposed for this model.

```yaml
# For forecast models (GFS, HRRR, etc.)
dimensions:
  type: forecast      # Uses RUN + FORECAST dimensions
  run: true           # RUN dimension - model initialization time (ISO8601)
  forecast: true      # FORECAST dimension - hours ahead from run time
  elevation: true     # ELEVATION dimension - vertical levels

# For observation data (GOES, MRMS, etc.)
dimensions:
  type: observation   # Uses TIME dimension
  time: true          # TIME dimension - observation timestamp (ISO8601)
  elevation: false    # Usually no vertical levels for imagery/radar
```

**Dimension Types:**
- `forecast` - Data with model run cycles and forecast hours (NWP models)
- `observation` - Real-time observational data (satellite, radar)

### `source` (required)

Data source configuration.

```yaml
source:
  type: aws_s3              # Source type (see below)
  bucket: noaa-gfs-bdp-pds  # S3 bucket name
  region: us-east-1         # AWS region
  prefix_template: "..."    # Path template with variables
  file_pattern: "..."       # Filename pattern
```

**Source Types:**
- `aws_s3` - Standard AWS S3 bucket (GRIB2 data)
- `aws_s3_goes` - GOES satellite data (NetCDF)
- `aws_s3_grib2` - GRIB2 data with compression support
- `local` - Local filesystem
- `http` - HTTP/HTTPS endpoint

### `grid` (required)

Grid and projection information.

```yaml
grid:
  projection: geographic    # Projection type
  resolution: "0.25deg"     # Grid resolution
  bbox:
    min_lon: -180.0
    min_lat: -90.0
    max_lon: 180.0
    max_lat: 90.0
  lon_convention: 0_to_360  # Optional: longitude convention
```

**Projection Types:**
- `geographic` / `latlon` - Lat/lon (EPSG:4326)
- `geostationary` - Geostationary satellite (requires `projection_params`)
- `lambert_conformal` - Lambert Conformal Conic
- `mercator` - Mercator projection

### `schedule` (required)

Data availability schedule.

```yaml
# For forecast models
schedule:
  cycles: [0, 6, 12, 18]    # UTC hours when model runs
  forecast_hours:
    start: 0
    end: 384
    step: 3
  poll_interval_secs: 3600
  delay_hours: 4            # Time after cycle before data available

# For observation data
schedule:
  type: observation
  poll_interval_secs: 300
  lookback_minutes: 60
```

### `retention` (recommended)

How long to keep ingested data, with safeguards to prevent data loss.

```yaml
# For forecast models
retention:
  hours: 24              # Keep data for 24 hours
  keep_latest_runs: 1    # Always keep at least 1 complete run

# For observation models  
retention:
  hours: 2                       # Keep data for 2 hours
  keep_latest_observations: 60   # Always keep at least 60 observations
```

**Safeguard options:**
- `keep_latest_runs` (forecast models): Protects N complete runs from deletion
- `keep_latest_observations` (observation models): Protects N recent observations

These safeguards ensure data is never completely deleted during ingestion outages.

**Purging a disabled model:**
- `purge_when_disabled: true` (default `false`): once the model is also `model.enabled: false`,
  the ingester expires everything it left in the catalog and object storage on its next
  cycle (cutoff = now, `keep_latest_*` ignored, since nothing will refresh the model again).
  It has no effect while the model is enabled, and leaves `hours` / `keep_latest_*` as written,
  so setting `enabled: true` again restores normal retention. Without the flag a disabled model
  keeps its normal retention. Static datasets (`static: true`) are never purged.

### `precaching` (optional)

Grid cache warming configuration.

```yaml
precaching:
  enabled: true
  keep_recent: 3              # Number of recent observations/cycles to cache
  warm_on_ingest: true        # Warm cache when new data ingested
  poll_interval_secs: 60
  parameters: [TMP, UGRD]     # Parameters to precache
```

### `parameters` (required)

List of available parameters/variables.

```yaml
parameters:
  - name: TMP                     # GRIB2 parameter name
    description: "Temperature"
    levels:
      - type: height_above_ground
        value: 2
        display: "2 m above ground"
      - type: isobaric
        level_code: 100
        value: 85000                  # PASCALS: 850 mb. One `value:` per level.
        display_template: "{value_mb} mb"   # stored level name: "850 mb"
    units: K                      # Native units
    display_units: "C"           # Display units
    conversion: K_to_C            # Unit conversion
```

**Level Types:**
- `surface` - Surface level
- `height_above_ground` - Height in meters above ground
- `height_above_ground_layer` - Layer averaged (e.g., 0-6km)
- `isobaric` - Pressure level, written in **pascals** (850 mb = `85000`), one `value:` per level.
  The ingester compares the number with the GRIB2 level value (Pa) and `{value_mb}` divides by
  100 for the stored name. Do not write millibars (a millibar number selects a different level
  without any error) and do not use a `values:` list (the downloader reads it as millibars).
  `validate.py` and the ingestion tests reject non-pascal values.
- `mean_sea_level` - Mean sea level
- `entire_atmosphere` - Column-integrated
- `low_cloud_layer` / `middle_cloud_layer` / `high_cloud_layer` - Cloud layers
- `cloud_top` - Cloud top
- `top_of_atmosphere` - TOA (satellite)
- `depth_below_surface` - Soil depth
- `boundary_layer` - Planetary boundary layer
- `tropopause` - Tropopause level

**Unit Conversions:**
- `K_to_C` - Kelvin to Celsius
- `K_to_F` - Kelvin to Fahrenheit
- `Pa_to_hPa` / `Pa_to_mb` - Pascals to hectopascals/millibars
- `m_to_km` - Meters to kilometers
- `m_to_ft` - Meters to feet
- `m_to_kft` - Meters to kilofeet
- `ms_to_kt` - m/s to knots
- `ms_to_mph` - m/s to mph

**Downsample Methods:**

The `downsample` field specifies how values are aggregated when building Zarr pyramids (lower resolution levels). Choose based on the physical meaning of the data:

```yaml
parameters:
  - name: REFL
    downsample: max      # For reflectivity - preserve storm peaks
```

- `max` - Maximum value in cell (default). Best for:
  - Radar reflectivity (preserve storm intensity)
  - Precipitation rate (preserve peak values)
  - Any field where peaks are significant

- `mean` - Average of values. Best for:
  - Temperature (smooth gradients)
  - Wind components (avoid artificial peaks)
  - Accumulated precipitation (total matters, not peaks)
  - Humidity/cloud cover (percentage fields)

- `nearest` - Nearest neighbor (no interpolation). Best for:
  - Categorical data (precipitation type, cloud type)
  - Discrete values that shouldn't be averaged

**Which message a parameter is (`time_range`, `product_kind`):**

A GRIB2 code and a level do not identify a field. One file can hold, with the same
discipline/category/number and level: two accumulation windows (GFS and HRRR `APCP`), an
instantaneous and a time-averaged field (GFS `TCDC`), the probability of exceeding a
threshold, percentiles and the ensemble standard deviation (NBM). The ingester identifies
each message by code, level, product kind and time window and keeps ONE message per
parameter and level:

```yaml
parameters:
  - name: APCP06
    grib2: { discipline: 0, category: 1, number: 8 }
    time_range:
      type: accumulation        # accumulation | average | maximum | minimum | instantaneous
      hours: 6                  # a window exactly 6 h long ending at the forecast time
  - name: POP06                 # probability of >= 0.254 mm in 6 h, in percent
    grib2: { discipline: 0, category: 1, number: 8 }
    time_range: { type: accumulation, hours: 6 }
    product_kind: { type: probability, above: 0.254 }
```

- `time_range.hours: N` - a window exactly N hours long.
- `time_range.window: run_total` - the window that starts at the reference time (`0-N hour`).
- `time_range.window: bucket` with `hours: N` - the accumulation since the last multiple of
  N hours of lead time (GFS's first `APCP` message with N = 6: 0-3, 0-6, 6-7, 6-9, 6-12 ...).
- `time_range.type: instantaneous` - only a field with no statistical processing.
- `product_kind.type`: `deterministic` (default), `probability` (`above:` or `below:` a
  threshold in the parameter's units), `percentile` (`value:`), `ensemble_spread`.

Rules, in order:

1. A parameter WITHOUT `product_kind` is the quantity itself. A probability, percentile,
   ensemble spread or single ensemble member is never stored under it (an ensemble mean is
   accepted when the file has no deterministic field).
2. A parameter WITH `time_range` only takes the window it names.
3. A parameter WITHOUT `time_range` takes, of the messages that are left, the instantaneous
   one; failing that the one with the longest window; on a tie the first in the file.

Two parameters may share a GRIB2 code when their `time_range` / `product_kind` differ
(`APCP01` / `APCP06` / `POP06`). An unknown `type` or `window` is a config error, not ignored.

`idx_name` is the parameter's name in NOAA's `.idx` files (the wgrib2 short name) when it
is not `name`: `APCP01`, `APCP06` and `POP06` are all `APCP` there, `FZRA06` is `FICEAC`,
`SNOLEV` is `SNOWLVL`, `HCB` is `CEIL` (at level "cloud base"). The selective downloader
matches `idx_name` + level + `time_range` + `product_kind` against the index
(`ParamFilter::for_parameter` in `services/downloader/src/grib_index.rs`) and fetches the
one message the ingester keeps.

**Sentinel Value Handling (valid_range):**

The `valid_range` field is **required** for every parameter. It defines the bounds for valid data values. During ingestion, values outside this range are automatically converted to NaN:

- Used to filter out sentinel/missing values (e.g., -999, -9999)
- Enables data quality warnings when significant data is out of range
- The renderer only needs to handle NaN for transparency

```yaml
parameters:
  - name: REFL
    valid_range: [-30, 80]    # Values outside this range are converted to NaN
    
  - name: TMP
    valid_range: [150, 350]   # Temperature in Kelvin (~-123°C to 77°C)
    
  - name: UGRD
    valid_range: [-200, 200]  # Wind components can be negative (directional)
```

**Common valid_range values by parameter type:**

| Parameter Type | Example Range | Notes |
|---------------|---------------|-------|
| Temperature (K) | [150, 350] | ~-123°C to 77°C, covers stratosphere |
| Wind components | [-200, 200] | Can be negative (directional) |
| Wind speed/gust | [0, 150] | Always positive (magnitude) |
| Pressure (Pa) | [85000, 110000] | 850-1100 hPa |
| Relative humidity | [0, 100] | Percentage |
| Cloud cover | [0, 100] | Percentage |
| Reflectivity (dBZ) | [-30, 80] | Radar range |
| CAPE | [0, 10000] | J/kg |
| CIN | [-1000, 0] | Typically negative |
| Visibility (m) | [0, 100000] | 0-100 km |
| GOES reflectance | [0, 1.5] | Can exceed 1.0 for bright surfaces |
| GOES IR temp (K) | [180, 350] | Brightness temperature |

### Storage Paths

Ingested data is stored as Zarr V3 pyramids with sharding. The path format differs based on dimension type:

**Forecast Models** (GFS, HRRR, etc.):
```
grids/{model}/{date}/{HH}/{param}_f{fhr:03}.zarr
```
Example: `grids/gfs/2024-01-15/00/TMP_f006.zarr`

**Observation Models** (MRMS, GOES, etc.):
```
grids/{model}/{date}/{HH}/{param}_{MM}.zarr
```
Example: `grids/mrms/2024-01-15/12/REFL_05.zarr` (12:05 UTC observation)

The minute component (`{MM}`) allows observation data to be stored at the actual observation time rather than being bucketed by hour.

### `composites` (optional)

Derived layers from multiple parameters.

```yaml
composites:
  - name: WIND_BARBS
    description: "Wind barbs visualization"
    requires: [UGRD, VGRD]    # Required parameters
    renderer: wind_barbs
    style: wind_barbs
```

## Example: Minimal Forecast Model

```yaml
model:
  id: mymodel
  name: "My Weather Model"
  enabled: true

dimensions:
  type: forecast
  run: true
  forecast: true
  elevation: true

source:
  type: aws_s3
  bucket: my-bucket
  region: us-east-1

grid:
  projection: geographic
  resolution: "0.5deg"
  bbox:
    min_lon: -180
    min_lat: -90
    max_lon: 180
    max_lat: 90

schedule:
  cycles: [0, 12]
  forecast_hours:
    start: 0
    end: 72
    step: 6
  poll_interval_secs: 3600

retention:
  hours: 24

parameters:
  - name: TMP
    description: "Temperature"
    levels:
      - type: surface
        display: "surface"
    units: K
```

## Example: Observation Model

```yaml
model:
  id: myradar
  name: "My Radar Network"
  enabled: true

dimensions:
  type: observation
  time: true
  elevation: false

source:
  type: aws_s3
  bucket: my-radar-bucket
  region: us-east-1

grid:
  projection: latlon
  resolution: "0.01deg"
  bbox:
    min_lon: -130
    min_lat: 20
    max_lon: -60
    max_lat: 55

schedule:
  type: observation
  poll_interval_secs: 120
  lookback_minutes: 30

retention:
  hours: 2

parameters:
  - name: REFL
    description: "Reflectivity"
    levels:
      - type: surface
        display: "composite"
    units: dBZ
```
