//! Verification audit (area `edr-spec`): EDR query-parameter parsing.
//!
//! Tests named `ok_*` pin behaviour that was verified correct.
//! Tests named `f_edr_NN_*` are the executable evidence for finding F-EDR-NN in
//! `.verification/findings/edr-spec.md`; they FAIL on the audited code on purpose.
//!
//! Run: `cargo test -p edr-protocol -j 3 --test verif_edr_query_parsing -- --test-threads=4`

use edr_protocol::queries::DateTimeQuery;
use edr_protocol::{
    AreaQuery, BboxQuery, CoordinateParseError, DistanceUnit, LineStringType, ParsedCoords,
    ParsedPolygons, PositionQuery, RadiusQuery, TrajectoryQuery,
};

// ---------------------------------------------------------------------------------------------
// Verified correct
// ---------------------------------------------------------------------------------------------

#[test]
fn ok_point_is_lon_lat_and_tolerates_case_and_whitespace() {
    for wkt in [
        "POINT(-97.5 35.2)",
        "POINT (-97.5 35.2)",
        "  point(  -97.5    35.2  )  ",
        "Point(-97.5 35.2)",
    ] {
        assert_eq!(
            PositionQuery::parse_coords(wkt).unwrap(),
            (-97.5, 35.2),
            "{wkt}"
        );
    }
    // latitude can never be 95: the first number is not silently taken as latitude
    assert!(matches!(
        PositionQuery::parse_coords("POINT(35.2 -97.5)"),
        Err(CoordinateParseError::OutOfRange(_))
    ));
    // longitude is wrapped, not rejected
    assert_eq!(
        PositionQuery::parse_coords("POINT(190 10)").unwrap(),
        (-170.0, 10.0)
    );
    assert_eq!(
        PositionQuery::parse_coords("POINT(-190 10)").unwrap(),
        (170.0, 10.0)
    );
    assert_eq!(
        PositionQuery::parse_coords("POINT(180 10)").unwrap(),
        (180.0, 10.0)
    );
}

#[test]
fn ok_bad_point_input_is_an_error_not_a_panic() {
    for bad in [
        "",
        "POINT",
        "POINT(",
        "POINT)",
        "POINT)(",
        "POINT()",
        "POINT(1)",
        "POINT(a b)",
        "POINT(1 2 3 4 5)",
        "POINT(1,2)",
        "POINT(1 91)",
        "POINT(1 -90.0001)",
        "garbage",
        "MULTIPOINT()",
        "MULTIPOINT(())",
        "MULTIPOINT((1 2),(3))",
        "MULTIPOINT((1 2),(3 95))",
        "POINT(\u{00e9} 1)",
        "\u{00e9}\u{00e9}\u{00e9}",
    ] {
        assert!(
            PositionQuery::parse_coords_multi(bad).is_err(),
            "{bad:?} must be rejected"
        );
    }
}

#[test]
fn ok_multipoint_with_parenthesised_points() {
    assert_eq!(
        PositionQuery::parse_coords_multi("MULTIPOINT((-97.5 35.2),(-100 40))").unwrap(),
        ParsedCoords::Multi(vec![(-97.5, 35.2), (-100.0, 40.0)])
    );
    assert_eq!(
        PositionQuery::parse_coords_multi("multipoint ( ( -97.5 35.2 ) , ( -100 40 ) )").unwrap(),
        ParsedCoords::Multi(vec![(-97.5, 35.2), (-100.0, 40.0)])
    );
}

#[test]
fn ok_polygon_and_multipolygon() {
    let ring = vec![
        (-100.0, 35.0),
        (-95.0, 35.0),
        (-95.0, 40.0),
        (-100.0, 40.0),
        (-100.0, 35.0),
    ];
    assert_eq!(
        AreaQuery::parse_polygon_multi("POLYGON((-100 35,-95 35,-95 40,-100 40,-100 35))").unwrap(),
        ParsedPolygons::Single(ring.clone())
    );
    assert_eq!(
        AreaQuery::parse_polygon_multi(
            "polygon (( -100 35 , -95 35 , -95 40 , -100 40 , -100 35 ))"
        )
        .unwrap(),
        ParsedPolygons::Single(ring.clone())
    );
    match AreaQuery::parse_polygon_multi(
        "MULTIPOLYGON(((-100 35,-95 35,-95 40,-100 40,-100 35)),((0 0,1 0,1 1,0 1,0 0)))",
    )
    .unwrap()
    {
        ParsedPolygons::Multi(p) => {
            assert_eq!(p.len(), 2);
            assert_eq!(p[0], ring);
        }
        other => panic!("{other:?}"),
    }
    for bad in [
        "POLYGON",
        "POLYGON(())",
        "POLYGON((0 0,1 1,0 0))",
        "POLYGON((0 0,1 0,1 95,0 0))",
        "POLYGON((0 0,400 0,400 1,0 0))",
        "POLYGON((0 0,1 0,1 1,0 x))",
        "POLYGON))((",
        "POINT(1 2)",
        "MULTIPOLYGON()",
    ] {
        assert!(AreaQuery::parse_polygon_multi(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn ok_linestring_variants_and_m_is_epoch_seconds() {
    let t = TrajectoryQuery::parse_coords("LINESTRING(-100 40,-99 41)").unwrap();
    assert_eq!(t.line_type, LineStringType::LineString);
    assert_eq!(t.waypoints.len(), 2);
    assert_eq!((t.waypoints[1].lon, t.waypoints[1].lat), (-99.0, 41.0));

    let t = TrajectoryQuery::parse_coords("linestringz(-100 40 850,-99 41 700)").unwrap();
    assert_eq!(t.line_type, LineStringType::LineStringZ);
    assert_eq!(t.waypoints[1].z, Some(700.0));
    assert_eq!(t.waypoints[1].m, None);

    let t =
        TrajectoryQuery::parse_coords("LINESTRINGM(-100 40 1735689600,-99 41 1735693200)").unwrap();
    assert_eq!(t.line_type, LineStringType::LineStringM);
    assert_eq!(t.waypoints[0].m, Some(1_735_689_600)); // 2025-01-01T00:00:00Z
    assert_eq!(t.waypoints[0].z, None);

    // ZM order is x y z m
    let t =
        TrajectoryQuery::parse_coords("LINESTRINGZM(-100 40 850 1735689600,-99 41 700 1735693200)")
            .unwrap();
    assert_eq!(t.line_type, LineStringType::LineStringZM);
    assert_eq!(t.waypoints[1].z, Some(700.0));
    assert_eq!(t.waypoints[1].m, Some(1_735_693_200));

    let t =
        TrajectoryQuery::parse_coords("MULTILINESTRING((-100 40,-99 41),(-98 42,-97 43))").unwrap();
    assert!(t.is_multi);
    assert_eq!(t.waypoints.len(), 4);

    for bad in [
        "LINESTRING",
        "LINESTRING()",
        "LINESTRING(1 2 3)",
        "LINESTRINGZ(1 2)",
        "LINESTRINGM(1 2 notatime)",
        "LINESTRINGM(1 2 1.5)",
        "LINESTRINGZM(1 2 3)",
        "LINESTRING(1 95, 2 3)",
        "POLYGON((0 0,1 0,1 1,0 0))",
        "MULTILINESTRING()",
        "MULTI",
    ] {
        assert!(TrajectoryQuery::parse_coords(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn ok_datetime_forms() {
    assert_eq!(
        DateTimeQuery::parse("2024-12-29T12:00:00Z").unwrap(),
        DateTimeQuery::Instant("2024-12-29T12:00:00Z".into())
    );
    assert_eq!(
        DateTimeQuery::parse("2024-12-29T00:00:00Z/2024-12-29T23:59:59Z").unwrap(),
        DateTimeQuery::Interval {
            start: Some("2024-12-29T00:00:00Z".into()),
            end: Some("2024-12-29T23:59:59Z".into())
        }
    );
    assert_eq!(
        DateTimeQuery::parse("../2024-12-29T23:59:59Z").unwrap(),
        DateTimeQuery::Interval {
            start: None,
            end: Some("2024-12-29T23:59:59Z".into())
        }
    );
    assert_eq!(
        DateTimeQuery::parse("2024-12-29T00:00:00Z/..").unwrap(),
        DateTimeQuery::Interval {
            start: Some("2024-12-29T00:00:00Z".into()),
            end: None
        }
    );
    for bad in [
        "",
        "yesterday",
        "2024-13-01T00:00:00Z",
        "2024-12-29T25:00:00Z",
        "2024-12-29T12:00:00Z/",
        "/2024-12-29T12:00:00Z",
        "a/b",
        "2024-12-29T00:00:00Z/2024-12-29T01:00:00Z/2024-12-29T02:00:00Z",
        "2024-12-29T12:00:00Z,nope",
    ] {
        assert!(DateTimeQuery::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn ok_interval_expansion_is_inclusive_and_handles_offsets() {
    let available: Vec<String> = [
        "2024-12-29T00:00:00Z",
        "2024-12-29T06:00:00Z",
        "2024-12-29T12:00:00Z",
        "2024-12-29T18:00:00Z",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();

    let q = DateTimeQuery::parse("2024-12-29T06:00:00Z/2024-12-29T12:00:00Z").unwrap();
    assert_eq!(
        q.expand_against_available_times(&available),
        vec!["2024-12-29T06:00:00Z", "2024-12-29T12:00:00Z"]
    );
    // +01:00 offset: 07:00+01:00 == 06:00Z
    let q = DateTimeQuery::parse("2024-12-29T07:00:00+01:00/..").unwrap();
    assert_eq!(q.expand_against_available_times(&available).len(), 3);
    let q = DateTimeQuery::parse("../2024-12-29T06:00:00Z").unwrap();
    assert_eq!(q.expand_against_available_times(&available).len(), 2);
}

#[test]
fn ok_z_single_and_list() {
    assert_eq!(PositionQuery::parse_z("850").unwrap(), vec![850.0]);
    assert_eq!(
        PositionQuery::parse_z("850, 700,500").unwrap(),
        vec![850.0, 700.0, 500.0]
    );
    for bad in [
        "", "abc", "850,", "1/2/3", "R/1/2", "R0/1/2", "R101/1/2", "R-1/1/2", "R5/1",
    ] {
        assert!(PositionQuery::parse_z(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn ok_bbox_four_values() {
    let b = BboxQuery::parse("-100, 35, -95, 40").unwrap();
    assert_eq!(
        (b.west, b.south, b.east, b.north),
        (-100.0, 35.0, -95.0, 40.0)
    );
    assert_eq!(b.area_sq_degrees(), 25.0);
    // south > north is an error
    assert!(BboxQuery::parse("-100,40,-95,35").is_err());
    // west > east is an antimeridian crossing: 170..-170 is 20 degrees wide
    let b = BboxQuery::parse("170,-10,-170,10").unwrap();
    assert_eq!(b.area_sq_degrees(), 400.0);
    for bad in ["", "1,2,3", "1,2,3,4,5", "a,b,c,d", "0,-91,1,0", "0,0,1,91"] {
        assert!(BboxQuery::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn ok_radius_within_and_units() {
    assert_eq!(RadiusQuery::parse_within(" 50.5 ").unwrap(), 50.5);
    for bad in ["0", "-1", "abc", ""] {
        assert!(RadiusQuery::parse_within(bad).is_err(), "{bad:?}");
    }
    assert_eq!(DistanceUnit::parse("KM").unwrap().to_meters(1.0), 1000.0);
    assert_eq!(DistanceUnit::parse("mi").unwrap().to_meters(1.0), 1609.344);
    assert_eq!(DistanceUnit::parse("nm").unwrap().to_meters(1.0), 1852.0);
    assert!(DistanceUnit::parse("furlong").is_err());
    // haversine against the textbook value: 1 degree of latitude on the mean sphere
    let d = RadiusQuery::haversine_distance(0.0, 0.0, 0.0, 1.0);
    assert!((d - 111_195.08).abs() < 1.0, "{d}");
}

// ---------------------------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------------------------

/// EDR 1.1 (19-086r6) req /req/edr/z-definition, statement D + example:
/// `z=R20/100/50` = "Data at 20 levels at 50 unit intervals starting at level 100", with the
/// grammar `"R" number-of-intervals "/" min-level "/" height-to-increment-by`.
/// The second field is the MINIMUM and the third is added.
#[test]
fn f_edr_05_z_repeating_interval_counts_up_from_the_minimum_level() {
    let got = PositionQuery::parse_z("R5/100/50").unwrap();
    assert_eq!(
        got,
        vec![100.0, 150.0, 200.0, 250.0, 300.0],
        "spec: start at min level 100 and INCREMENT by 50"
    );
}

/// EDR 1.1 z-definition example: `z=100/550` = "All data between levels 100 and 550".
/// `parse_z` returned the two bounds as if they were the list `100,550`; every handler then
/// required both to be exact levels (`validate_z_against_vertical_extent`) and read those two.
///
/// WX-068: `parse_z_query` keeps the two apart (`ZQuery::Range` vs `ZQuery::Levels`) and the
/// handlers expand a range against the collection's levels (`edr_api::validation::resolve_z`,
/// tested there). `parse_z` itself still returns a `Vec<f64>` because a handler outside this
/// fix's ownership (corridor.rs) calls it, so the assertion is on `parse_z_query`.
#[test]
fn f_edr_05_z_interval_is_not_the_same_request_as_a_two_element_list() {
    use edr_protocol::ZQuery;
    let range = PositionQuery::parse_z_query("100/550").unwrap();
    let list = PositionQuery::parse_z_query("100,550").unwrap();
    assert_ne!(
        range, list,
        "a min/max interval and a two-level list parse to the same thing, so 'all levels \
         between' cannot be answered"
    );
    assert_eq!(
        range,
        ZQuery::Range {
            min: 100.0,
            max: 550.0
        }
    );
    // written top-down, as pressure levels often are: the same range
    assert_eq!(PositionQuery::parse_z_query("550/100").unwrap(), range);
    assert_eq!(list, ZQuery::Levels(vec![100.0, 550.0]));
}

/// `validate_datetime` accepts `2024-12-29` and `2024-12-29T00:00:00` (no zone), but the
/// expansion only understands RFC 3339, so such a bound silently becomes "unbounded".
#[test]
fn f_edr_04_date_only_interval_bounds_are_honoured() {
    let available: Vec<String> = [
        "2024-12-01T00:00:00Z",
        "2024-12-29T12:00:00Z",
        "2025-06-01T00:00:00Z",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();

    for interval in [
        "2024-12-29/2024-12-30",
        "2024-12-29T00:00:00/2024-12-30T00:00:00",
    ] {
        let q = DateTimeQuery::parse(interval)
            .expect("the parser accepts this form, so it has to be honoured");
        assert_eq!(
            q.expand_against_available_times(&available),
            vec!["2024-12-29T12:00:00Z"],
            "datetime={interval} must select only the instants inside it"
        );
    }
}

/// An interval whose start is after its end is not a valid interval (RFC 3339 / ISO 8601
/// interval, EDR /req/core/datetime-definition) and should be a 400, not an empty selection
/// (which the handlers then answer with the LATEST data, see F-EDR-03).
#[test]
fn f_edr_04_reversed_interval_is_rejected() {
    assert!(
        DateTimeQuery::parse("2024-12-30T00:00:00Z/2024-12-29T00:00:00Z").is_err(),
        "start > end accepted"
    );
}

/// A bare `..` is only meaningful as one side of an interval. On its own it is accepted as
/// the INSTANT "..", which no handler can parse, so the request is answered as if no
/// datetime had been given (latest data).
#[test]
fn f_edr_04_a_bare_double_dot_is_not_an_instant() {
    let r = DateTimeQuery::parse("..");
    assert!(r.is_err(), "datetime=.. accepted as {r:?}");
}

/// Rust's `f64::from_str` accepts `NaN`, `inf`, `infinity`. Latitude NaN is caught by the
/// range test, but longitude, z, within and bbox values are not.
#[test]
fn f_edr_13_non_finite_numbers_are_rejected() {
    let mut accepted = Vec::new();
    if let Ok(v) = PositionQuery::parse_coords("POINT(NaN 40)") {
        accepted.push(format!("coords=POINT(NaN 40) -> {v:?}"));
    }
    if let Ok(v) = PositionQuery::parse_coords("POINT(inf 40)") {
        accepted.push(format!("coords=POINT(inf 40) -> {v:?}"));
    }
    if let Ok(v) = PositionQuery::parse_coords_multi("MULTIPOINT((1 2),(NaN 3))") {
        accepted.push(format!("coords=MULTIPOINT((1 2),(NaN 3)) -> {v:?}"));
    }
    if let Ok(v) = TrajectoryQuery::parse_coords("LINESTRINGZ(NaN 1 inf, 2 3 NaN)") {
        accepted.push(format!(
            "LINESTRINGZ(NaN 1 inf, 2 3 NaN) -> {:?}",
            v.waypoints
        ));
    }
    if let Ok(v) = PositionQuery::parse_z("NaN") {
        accepted.push(format!("z=NaN -> {v:?}"));
    }
    if let Ok(v) = PositionQuery::parse_z("R3/inf/1") {
        accepted.push(format!("z=R3/inf/1 -> {v:?}"));
    }
    if let Ok(v) = RadiusQuery::parse_within("NaN") {
        accepted.push(format!("within=NaN -> {v:?}"));
    }
    if let Ok(v) = BboxQuery::parse("NaN,10,20,30") {
        accepted.push(format!(
            "bbox=NaN,10,20,30 -> {v:?} area={}",
            v.area_sq_degrees()
        ));
    }
    assert!(
        accepted.is_empty(),
        "non-finite values accepted:\n  {}",
        accepted.join("\n  ")
    );
}

/// EDR 1.1 Requirement A.38 /req/core/rc-bbox-definition: bbox is 4 OR 6 numbers.
#[test]
fn f_edr_10_bbox_with_six_values_is_supported() {
    let b = BboxQuery::parse("-100,35,850,-95,40,500");
    assert!(b.is_ok(), "6-value bbox rejected: {b:?}");
}

/// A full-width box given on the 0..360 convention collapses to zero width because each
/// longitude is wrapped independently (360 -> 0).
#[test]
fn f_edr_10_bbox_0_to_360_is_not_collapsed_to_zero_width() {
    let b = BboxQuery::parse("0,-10,360,10").unwrap();
    assert_eq!(
        b.area_sq_degrees(),
        7200.0,
        "bbox=0,-10,360,10 parsed as west={} east={}",
        b.west,
        b.east
    );
}

/// 190,..,200 (a 10 degree box east of the antimeridian in extended notation) is wrapped to
/// -170..-160, fine; but 170,..,190 becomes west=170 east=-170 and 350,..,370 (10..370?) etc.
/// The wrap must keep the box's width.
#[test]
fn f_edr_10_bbox_wider_than_360_or_wrapped_keeps_its_width() {
    let b = BboxQuery::parse("-190,-10,190,10").unwrap(); // 380 degrees wide: the whole globe
    assert!(
        b.area_sq_degrees() >= 7200.0,
        "bbox=-190,-10,190,10 (wider than the globe) became west={} east={} area={}",
        b.west,
        b.east,
        b.area_sq_degrees()
    );
}

/// OGC 06-103r4 (Simple Features) and the EDR coords definition: a POLYGON ring is closed
/// (first position == last position).
#[test]
fn f_edr_12_polygon_ring_must_be_closed() {
    let r = AreaQuery::parse_polygon_multi("POLYGON((0 0,10 0,10 10,0 10))");
    assert!(r.is_err(), "unclosed ring accepted: {r:?}");
}

/// WKT that is valid per Simple Features but rejected (-> HTTP 400), and invalid WKT that is
/// accepted. Each entry: (input, should_parse).
#[test]
fn f_edr_12_wkt_acceptance_matches_the_grammar() {
    let mut wrong = Vec::new();

    let mut point = |wkt: &str, should_parse: bool| {
        let ok = PositionQuery::parse_coords_multi(wkt).is_ok();
        if ok != should_parse {
            wrong.push(format!("{wkt:?}: parsed={ok}, should parse={should_parse}"));
        }
    };
    // valid: MULTIPOINT without inner parentheses (SFA 1.2.1 BNF allows both forms)
    point("MULTIPOINT(-97.5 35.2, -100 40)", true);
    // invalid: trailing garbage, misspelt keyword, unbalanced parentheses
    point("POINT(-97.5 35.2) DROP TABLE", false);
    point("POINTLESS(-97.5 35.2)", false);
    point("POINT((-97.5 35.2)", false);
    point("MULTIPOINT((1 2)))", false);

    let mut line = |wkt: &str, should_parse: bool| {
        let ok = TrajectoryQuery::parse_coords(wkt).is_ok();
        if ok != should_parse {
            wrong.push(format!("{wkt:?}: parsed={ok}, should parse={should_parse}"));
        }
    };
    // valid: the ISO/SFA spelling with a space before the dimension tag
    line("LINESTRING Z(-100 40 850,-99 41 700)", true);
    line("LINESTRING M (-100 40 1735689600,-99 41 1735693200)", true);
    line(
        "LINESTRING ZM (-100 40 850 1735689600,-99 41 700 1735693200)",
        true,
    );
    // invalid: a line needs two positions
    line("LINESTRING(-100 40)", false);
    line("LINESTRINGFOO(-100 40,-99 41)", false);

    let mut poly = |wkt: &str, should_parse: bool| {
        let ok = AreaQuery::parse_polygon_multi(wkt).is_ok();
        if ok != should_parse {
            wrong.push(format!("{wkt:?}: parsed={ok}, should parse={should_parse}"));
        }
    };
    // A polygon with an interior ring is valid WKT, but holes are not supported by the area
    // query (`AreaQuery` holds one ring). WX-079: it is refused with a 400 naming the reason
    // (EDR A.43 statement C: unsupported WKT SHOULD be a 400), instead of being answered as if
    // the hole were not there, which is what accepting it without honouring it would do. The
    // audit listed it as "should parse"; supporting holes is a feature, not this fix.
    poly(
        "POLYGON((0 0,10 0,10 10,0 10,0 0),(2 2,3 2,3 3,2 3,2 2))",
        false,
    );
    poly("POLYGON((0 0,10 0,10 10,0 10,0 0))", true);
    poly("POLYGON ((0 0,10 0,10 10,0 10,0 0))", true);
    poly(
        "MULTIPOLYGON(((0 0,10 0,10 10,0 10,0 0)),((20 0,30 0,30 10,20 10,20 0)))",
        true,
    );
    poly("POLYGON((0 0,10 0,10 10,0 10,0 0)) x", false);
    poly("POLYGON(0 0,10 0,10 10,0 10,0 0)", false);
    poly("MULTIPOLYGON((0 0,10 0,10 10,0 10,0 0))", false);
    poly("POLYGONAL((0 0,10 0,10 10,0 10,0 0))", false);

    assert!(wrong.is_empty(), "\n  {}", wrong.join("\n  "));
}

/// A radius query whose circle crosses the antimeridian: the bounding box that the handler
/// reads (`RadiusQuery::bounding_box`, services/edr-api/src/handlers/radius.rs
/// `compute_union_bbox`) is clamped at +-180, so cells on the other side are never read even
/// though `contains_point` says they are inside the circle.
#[test]
fn f_edr_11_radius_bounding_box_covers_the_circle_across_the_antimeridian() {
    let q = RadiusQuery::new(179.9, 0.0, 100.0, DistanceUnit::Kilometers);
    // 0.2 degrees of longitude at the equator = 22 km from the centre
    assert!(q.contains_point(-179.9, 0.0));
    let b = q.bounding_box();
    let covers = if b.west <= b.east {
        (b.west..=b.east).contains(&-179.9) || (b.west..=b.east).contains(&180.1)
    } else {
        -179.9 >= b.west || -179.9 <= b.east
    };
    assert!(
        covers,
        "point (-179.9, 0) is 22 km from the centre of a 100 km circle but outside the box \
         that is read: west={} east={}",
        b.west, b.east
    );
}

/// The area handler (services/edr-api/src/handlers/area.rs:1128-1140 and :1611-1622) tests each
/// cell with `lon_normalized = if lon > 180 { lon - 360 } else { lon }` against the polygon
/// AS GIVEN. The same handler REQUIRES antimeridian polygons in extended notation
/// (170..190, area.rs:487-511), so every cell east of 180 is tested at -180..-170 against a
/// polygon at 180..190 and masked out.
#[test]
fn f_edr_11_extended_notation_polygon_contains_its_cells_east_of_180() {
    // a non-rectangular polygon so the handler takes the per-cell path
    let polygon = match AreaQuery::parse_polygon_multi(
        "POLYGON((170 30,190 30,190 40,180 45,170 40,170 30))",
    )
    .unwrap()
    {
        ParsedPolygons::Single(p) => p,
        other => panic!("{other:?}"),
    };
    let q = AreaQuery {
        polygon,
        z: None,
        datetime: None,
        parameter_names: None,
        crs: None,
    };
    assert!(q.uses_crossing_notation().is_none());
    // a cell at 185E, 35N is inside
    assert!(q.contains_point(185.0, 35.0));
    // what the handler computes for that cell
    let lon = 185.0_f64;
    let lon_normalized = if lon > 180.0 { lon - 360.0 } else { lon };
    assert!(
        q.contains_point(lon_normalized, 35.0),
        "the cell at 185E/35N is inside POLYGON((170 30,190 30,...)) but the handler tests it \
         at lon={lon_normalized} and masks it to null"
    );
}

/// WX-067: every instant a parsed `datetime` holds is RFC 3339, so the handlers (which parse
/// with `DateTime::parse_from_rfc3339`) honour exactly what the parser accepted.
#[test]
fn f_edr_04_accepted_forms_come_out_as_rfc3339() {
    let rfc3339 = |q: &DateTimeQuery| {
        q.to_vec()
            .iter()
            .all(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
    };
    assert_eq!(
        DateTimeQuery::parse("2026-12-01").unwrap(),
        DateTimeQuery::Instant("2026-12-01T00:00:00Z".into())
    );
    assert_eq!(
        DateTimeQuery::parse("2026-12-01T06:00:00").unwrap(),
        DateTimeQuery::Instant("2026-12-01T06:00:00Z".into())
    );
    // a date as the END of an interval is the whole day
    assert_eq!(
        DateTimeQuery::parse("2026-12-01/2026-12-01").unwrap(),
        DateTimeQuery::Interval {
            start: Some("2026-12-01T00:00:00Z".into()),
            end: Some("2026-12-01T23:59:59Z".into())
        }
    );
    for ok in [
        "2026-12-01,2026-12-02T00:00:00,2026-12-03T00:00:00+01:00",
        "2026-12-01/..",
        "../2026-12-01",
        "../..",
        "2026-12-01T00:00:00Z/2026-12-01T00:00:00Z",
    ] {
        let q = DateTimeQuery::parse(ok).unwrap_or_else(|e| panic!("{ok}: {e:?}"));
        assert!(rfc3339(&q), "{ok} -> {q:?}");
    }
    // `..` only as one side of an interval; offsets are compared as instants
    for bad in [
        "..",
        "..,2026-12-01T00:00:00Z",
        ",",
        "2026-12-01T01:00:00+01:00/2026-11-30T23:59:59Z",
        "2026-12-02/2026-12-01",
    ] {
        assert!(DateTimeQuery::parse(bad).is_err(), "{bad:?}");
    }
}

/// WX-072: the pair of longitudes keeps its width whatever convention it is written in, and
/// the six-value form yields its vertical range.
#[test]
fn f_edr_10_bbox_longitudes_are_normalised_as_a_pair() {
    let b = |s: &str| {
        let b = BboxQuery::parse(s).unwrap_or_else(|e| panic!("{s}: {e:?}"));
        (b.west, b.east)
    };
    assert_eq!(b("-100,35,-95,40"), (-100.0, -95.0));
    // 0..360 notation, not crossing 180: the same box
    assert_eq!(b("260,35,265,40"), (-100.0, -95.0));
    // 0..360 notation across 180: west > east, 20 degrees wide
    assert_eq!(b("170,-10,190,10"), (170.0, -170.0));
    assert_eq!(
        BboxQuery::parse("170,-10,190,10")
            .unwrap()
            .area_sq_degrees(),
        400.0
    );
    // written the short way round: unchanged
    assert_eq!(b("170,-10,-170,10"), (170.0, -170.0));
    // the whole globe, however it is written
    for globe in [
        "0,-10,360,10",
        "-180,-10,180,10",
        "-190,-10,190,10",
        "-360,-10,360,10",
    ] {
        assert_eq!(b(globe), (-180.0, 180.0), "{globe}");
    }
    // six values: west,south,min-z,east,north,max-z (z in either order)
    let (bbox, z) = BboxQuery::parse_with_z("-100,35,850,-95,40,500").unwrap();
    assert_eq!(
        (bbox.west, bbox.south, bbox.east, bbox.north),
        (-100.0, 35.0, -95.0, 40.0)
    );
    assert_eq!(z, Some((500.0, 850.0)));
    assert_eq!(BboxQuery::parse_with_z("-100,35,-95,40").unwrap().1, None);
    for bad in ["1,2,3,4,5", "1,2,3,4,5,6,7", "0,0,inf,1,1,2", "0,5,0,1,1,2"] {
        assert!(BboxQuery::parse_with_z(bad).is_err(), "{bad:?}");
    }
}
