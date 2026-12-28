//! Verification audit (area `grid`): pyramid generation and level selection.
//!
//! Findings exercised (see `.verification/findings/grid.md`):
//! - F-GRID-04  projected models (HRRR, NBM) are read from the same coarse level at every zoom
//! - F-GRID-06  wind / wave direction is downsampled by arithmetic mean
//! - F-GRID-05  the `downsample:` key of the model configs is never read; the method comes from a
//!              name heuristic that disagrees with the config for 18 parameters
//!
//! Tests named `*_FAILS_*` are expected to fail today; they state the property that should hold.
#![allow(non_snake_case)]

use grid_processor::downsample::downsample_2x;
use grid_processor::types::point_spacing;
use grid_processor::{
    generate_pyramid, BoundingBox, DownsampleMethod, MultiscaleMetadata, ProjectionType,
    PyramidLevel, RowOrigin,
};

// ---------------------------------------------------------------------------------------------
// Characterisation of the three methods (all pass)
// ---------------------------------------------------------------------------------------------

/// Block (2k, 2k+1) x (2j, 2j+1) -> cell (k, j); not transposed, not shifted; an odd last
/// column / row is dropped, never folded into the previous block.
#[test]
fn verif_blocks_are_aligned_to_cell_0_and_odd_remainders_are_dropped() {
    let (w, h) = (7usize, 5usize);
    let data: Vec<f32> = (0..h)
        .flat_map(|r| (0..w).map(move |c| (c * 100 + r) as f32))
        .collect();
    for method in [
        DownsampleMethod::Mean,
        DownsampleMethod::Max,
        DownsampleMethod::Nearest,
    ] {
        let (out, ow, oh) = downsample_2x(&data, w, h, method);
        assert_eq!((ow, oh), (3, 2));
        for j in 0..oh {
            for k in 0..ow {
                let block = [
                    data[(2 * j) * w + 2 * k],
                    data[(2 * j) * w + 2 * k + 1],
                    data[(2 * j + 1) * w + 2 * k],
                    data[(2 * j + 1) * w + 2 * k + 1],
                ];
                let want = match method {
                    DownsampleMethod::Mean => block.iter().sum::<f32>() / 4.0,
                    DownsampleMethod::Max => block.iter().cloned().fold(f32::MIN, f32::max),
                    DownsampleMethod::Nearest => block[0],
                    other => unreachable!("{other:?} is not one of the methods looped over"),
                };
                assert_eq!(out[j * ow + k], want, "{method:?} ({k},{j})");
            }
        }
    }
}

/// Missing cells: mean and max use whatever is present (a block with ONE valid cell of four is
/// valid), nearest takes the top-left cell whatever it is (a block with THREE valid cells whose
/// top-left is missing is missing). Recorded as behaviour, with the coverage it implies.
#[test]
fn verif_how_each_method_treats_partly_missing_blocks() {
    let n = f32::NAN;
    // one valid of four
    for method in [DownsampleMethod::Mean, DownsampleMethod::Max] {
        let (out, _, _) = downsample_2x(&[n, n, n, 7.0], 2, 2, method);
        assert_eq!(out, [7.0], "{method:?}");
    }
    let (out, _, _) = downsample_2x(&[n, 7.0, 7.0, 7.0], 2, 2, DownsampleMethod::Nearest);
    assert!(out[0].is_nan());
    // all missing stays missing; zero is a value, not missing
    for method in [
        DownsampleMethod::Mean,
        DownsampleMethod::Max,
        DownsampleMethod::Nearest,
    ] {
        assert!(
            downsample_2x(&[n; 4], 2, 2, method).0[0].is_nan(),
            "{method:?}"
        );
        assert_eq!(
            downsample_2x(&[0.0; 4], 2, 2, method).0,
            [0.0],
            "{method:?}"
        );
    }
    // mean is over the valid cells only: no bias toward zero at a coverage edge
    assert_eq!(
        downsample_2x(&[n, n, 10.0, 20.0], 2, 2, DownsampleMethod::Mean).0,
        [15.0]
    );
    // max of negative values (MESH's -1 "covered, no hail") is not replaced by 0 or by NaN
    assert_eq!(
        downsample_2x(&[-1.0, -1.0, n, -1.0], 2, 2, DownsampleMethod::Max).0,
        [-1.0]
    );

    // Coverage over a pyramid: a diagonal coverage edge on a 64 x 64 grid.
    // Mean / max: a level cell is valid iff ANY native cell of its block is, so coverage only
    // grows, by up to (scale - 1) native cells past the real edge.
    // Nearest: a level cell is valid iff its block's top-left native cell is.
    let (w, h) = (64usize, 64usize);
    let valid = |c: usize, r: usize| c + r < 61;
    let data: Vec<f32> = (0..h)
        .flat_map(|r| (0..w).map(move |c| if valid(c, r) { 1.0 } else { f32::NAN }))
        .collect();
    for method in [
        DownsampleMethod::Mean,
        DownsampleMethod::Max,
        DownsampleMethod::Nearest,
    ] {
        let levels = generate_pyramid(&data, w, h, 4, method);
        assert_eq!(levels.len(), 5);
        for level in &levels[1..] {
            let s = level.scale as usize;
            let mut grown = 0usize;
            for j in 0..level.height {
                for k in 0..level.width {
                    let got = !level.data[j * level.width + k].is_nan();
                    let any = (0..s).any(|dj| (0..s).any(|dk| valid(k * s + dk, j * s + dj)));
                    let all = (0..s).all(|dj| (0..s).all(|dk| valid(k * s + dk, j * s + dj)));
                    let want = match method {
                        DownsampleMethod::Nearest => valid(k * s, j * s),
                        _ => any,
                    };
                    assert_eq!(got, want, "{method:?} level {} cell ({k},{j})", level.level);
                    if got && !all {
                        grown += 1;
                    }
                }
            }
            println!(
                "{method:?} level {} ({}x{}): {grown} cells are valid over a block that is partly missing",
                level.level, level.width, level.height
            );
        }
    }
}

/// The pyramid stops while the smaller side is still at least `min_dimension`; scales are powers
/// of two; shapes are the floor of the previous level's.
#[test]
fn verif_pyramid_shapes_of_the_real_grids() {
    let shapes = |w: usize, h: usize| -> Vec<(usize, usize, u32)> {
        generate_pyramid(&vec![0.0; w * h], w, h, 256, DownsampleMethod::Mean)
            .iter()
            .map(|l| (l.width, l.height, l.scale))
            .collect()
    };
    assert_eq!(shapes(1440, 721), [(1440, 721, 1), (720, 360, 2)]);
    assert_eq!(
        shapes(1799, 1059),
        [(1799, 1059, 1), (899, 529, 2), (449, 264, 4)]
    );
    assert_eq!(
        shapes(2345, 1597),
        [(2345, 1597, 1), (1172, 798, 2), (586, 399, 4)]
    );
    assert_eq!(shapes(300, 200), [(300, 200, 1)]);
}

// ---------------------------------------------------------------------------------------------
// F-GRID-06
// ---------------------------------------------------------------------------------------------

/// `WDIR` (NBM 10 m wind direction, GFS-Wave surface wind direction) and `WVDIR` (direction of
/// wind waves) are in degrees. Their overview levels are built with the arithmetic mean, so a
/// block of northerlies either side of north (350, 10, 350, 10) becomes a southerly (180).
#[test]
fn verif_FAILS_wind_direction_is_not_downsampled_by_arithmetic_mean() {
    for parameter in ["WDIR", "WVDIR"] {
        let method = DownsampleMethod::for_parameter(parameter);
        let (out, _, _) = downsample_2x(&[350.0, 10.0, 350.0, 10.0], 2, 2, method);
        let from_north = out[0].min(360.0 - out[0]);
        assert!(
            from_north <= 10.0,
            "{parameter} is downsampled with {method:?}: a block of 350/10/350/10 degrees becomes {} degrees",
            out[0]
        );
    }
}

// ---------------------------------------------------------------------------------------------
// F-GRID-05
// ---------------------------------------------------------------------------------------------

fn config_models_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/models")
}

/// `(model, parameter, configured method)` for every GRIB parameter block of every model config.
fn configured_methods() -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut files: Vec<_> = std::fs::read_dir(config_models_dir())
        .expect("config/models")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .collect();
    files.sort();
    for file in files {
        let model = file.file_stem().unwrap().to_string_lossy().to_string();
        let text = std::fs::read_to_string(&file).unwrap();
        let Some(parameters) = text.split("\nparameters:").nth(1) else {
            continue;
        };
        for block in parameters.split("\n  - name:").skip(1) {
            let name = block
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .to_string();
            let method = block.lines().find_map(|l| {
                l.trim_start()
                    .strip_prefix("downsample:")
                    .map(|v| v.split('#').next().unwrap_or("").trim().to_string())
            });
            if let (Some(method), true) = (method, block.contains("grib2:")) {
                out.push((model.clone(), name, method));
            }
        }
    }
    out
}

/// The model configs declare a method per parameter (`downsample: mean|max|min|nearest`, 200+
/// entries). The audit found that no code read the key and that `min` did not exist as a method.
///
/// What GRIB ingestion does now (`ingestion::grib2`): `configured_downsample` parses the config
/// word with `DownsampleMethod`'s serde names; a word that is not a method, or a categorical
/// parameter, falls back to `DownsampleMethod::for_parameter(name)`; and
/// `ZarrWriter::write_multiscale` builds the levels with `DownsampleMethod::for_dataset`. This
/// test follows the same three steps for every configured block (it cannot call the ingestion
/// crate, which depends on this one) and compares the outcome with the config. The original
/// compared the config with `for_parameter(name)`, which ingestion no longer uses when the
/// config names a method, so it could not turn green.
///
/// The one deliberate difference: a direction (`WDIR`, `WVDIR`, `DIRPW`) configured `mean` is
/// reduced on the circle (WX-101).
#[test]
fn verif_FAILS_the_configured_downsample_method_is_the_one_used() {
    use grid_processor::downsample::{is_categorical_parameter, is_direction_parameter};
    let configured = configured_methods();
    assert!(
        configured.len() > 150,
        "parsed only {} parameter blocks",
        configured.len()
    );
    let mut mismatches: std::collections::BTreeMap<(String, String, String), Vec<String>> =
        Default::default();
    for (model, name, method) in &configured {
        let parsed: Option<DownsampleMethod> = serde_json::from_value(serde_json::Value::String(
            method.trim().to_ascii_lowercase(),
        ))
        .ok();
        let requested = match parsed {
            Some(configured) if !is_categorical_parameter(name) => configured,
            _ => DownsampleMethod::for_parameter(name),
        };
        let used = format!("{:?}", DownsampleMethod::for_dataset(name, requested)).to_lowercase();
        let on_the_circle = is_direction_parameter(name) && used == "circular" && method == "mean";
        if &used != method && !on_the_circle {
            mismatches
                .entry((name.clone(), method.clone(), used))
                .or_default()
                .push(model.clone());
        }
    }
    let report: Vec<String> = mismatches
        .iter()
        .map(|((name, want, used), models)| {
            format!(
                "{name}: config says {want}, ingestion uses {used} ({})",
                models.join(", ")
            )
        })
        .collect();
    assert!(
        report.is_empty(),
        "{} of {} configured GRIB parameters are downsampled with another method than their config says:\n  {}",
        mismatches.values().map(Vec::len).sum::<usize>(),
        configured.len(),
        report.join("\n  ")
    );
}

// ---------------------------------------------------------------------------------------------
// Level selection
// ---------------------------------------------------------------------------------------------

fn multiscale(
    bbox: BoundingBox,
    shapes: &[(usize, usize)],
    projection: ProjectionType,
    row_origin: RowOrigin,
) -> MultiscaleMetadata {
    MultiscaleMetadata {
        name: "test_TEST".to_string(),
        axes: vec![],
        levels: shapes
            .iter()
            .enumerate()
            .map(|(i, s)| {
                PyramidLevel::new(i as u32, i.to_string(), *s, 2f64.powi(i as i32), (512, 512))
            })
            .collect(),
        downsample_method: "mean".to_string(),
        native_resolution: (
            point_spacing(bbox.width(), shapes[0].0),
            point_spacing(bbox.height(), shapes[0].1),
        ),
        bbox,
        row_origin,
        projection,
    }
}

/// Lat/lon grids: the level chosen is the coarsest that still has at least one cell per output
/// pixel on both axes, so a tile is never drawn from data coarser than its pixels and reads at
/// most ~2x2 cells per pixel more than it needs.
#[test]
fn verif_lat_lon_level_selection_never_goes_coarser_than_the_output() {
    let mrms = multiscale(
        BoundingBox::new(-129.995, 20.005, -60.005, 54.995),
        &[(7000, 3500), (3500, 1750), (1750, 875), (875, 437)],
        ProjectionType::Geographic,
        RowOrigin::North,
    );
    for z in 3..=12u32 {
        let width_deg = 360.0 / 2f64.powi(z as i32);
        // a tile of this zoom over the central US (square in degrees is close enough here)
        let tile = BoundingBox::new(-100.0, 35.0, -100.0 + width_deg, 35.0 + width_deg * 0.8);
        let level = mrms.optimal_level_for(&tile, (256, 256));
        let scale = mrms.get_level(level).unwrap().scale;
        let cells_x = tile.width() / 0.01 / scale;
        let cells_y = tile.height() / 0.01 / scale;
        let coarsest = level as usize == mrms.levels.len() - 1;
        println!("z{z}: level {level} -> {cells_x:.0} x {cells_y:.0} cells for 256 x 256 px");
        if level > 0 {
            assert!(
                cells_x >= 255.0 && cells_y >= 255.0,
                "z{z}: level {level} is coarser than the tile"
            );
        }
        if !coarsest {
            assert!(
                cells_x.min(cells_y) < 2.0 * 256.0 + 2.0,
                "z{z}: level {level} is finer than needed"
            );
        }
    }
}

/// How `wms-api` asked for a projected model's tile when the audit ran: `read_bbox` was the WHOLE
/// grid's bbox whenever `requires_full_grid` and `output_size` the tile's pixel size, so
/// `optimal_level_for` compared the whole grid's cell count with one tile's pixel count, which
/// says nothing about the zoom: HRRR (3 km, 1799 x 1059) and NBM CONUS (2.5 km, 2345 x 1597) were
/// read from level 2 at every zoom.
///
/// The loader no longer does that (WX-056, `wms_api::rendering::loaders::pyramid_level_for_request`):
/// it takes the tile's footprint on the native grid and asks for the coarsest level that still
/// has a cell per pixel. The original test called `optimal_level_for` with the whole-grid box,
/// i.e. the abandoned call, and stayed red by construction; it now drives the two grid-processor
/// primitives the loader's selection is made of, `Footprint::of` and `coarsest_level_for`, with a
/// tile's own box. (`optimal_level_for` with a whole-grid box still answers level 2: that is the
/// right answer to "the whole grid in 256 px".)
#[test]
fn verif_FAILS_a_zoomed_in_tile_of_a_projected_model_is_read_at_native_resolution() {
    use grid_processor::projection::NativeGrid;
    use grid_processor::Footprint;

    let hrrr = multiscale(
        BoundingBox::new(-134.09548, 21.138123, -60.917193, 47.842195),
        &[(1799, 1059), (899, 529), (449, 264)],
        ProjectionType::LambertConformal,
        RowOrigin::South,
    );
    let nbm = multiscale(
        BoundingBox::new(-138.3732, 19.229, -59.0419, 54.3725),
        &[(2345, 1597), (1172, 798), (586, 399)],
        ProjectionType::LambertConformal,
        RowOrigin::South,
    );
    // A z10 tile is ~0.35 degrees = ~30 km wide at 40N: 256 px over ~10 native cells. It needs
    // level 0; anything coarser is visibly blocky / smoothed.
    let z10 = BoundingBox::new(-105.1171875, 39.90973623, -104.765625, 40.17887331);
    // A z4 tile is 22.5 degrees wide: several hundred native cells for 256 px.
    let z4 = BoundingBox::new(-112.5, 21.94304553, -90.0, 40.97989807);
    for (name, ms, native_km) in [("hrrr", &hrrr, 3.0), ("nbm-conus", &nbm, 2.5)] {
        let native = NativeGrid::for_model(name, ms.projection).expect("a known projected grid");
        let level_for = |tile: &BoundingBox| {
            Footprint::of(&native, tile)
                .expect("the tile is on the grid")
                .coarsest_level_for(&ms.levels, (256, 256))
        };
        let level = level_for(&z10);
        let scale = ms.get_level(level).unwrap().scale;
        assert_eq!(
            level, 0,
            "{name}: a z10 256 px tile is read from level {level} ({} km cells instead of {native_km} km)",
            native_km * scale
        );
        // ... and zoomed out, an overview level is still used
        assert!(level_for(&z4) >= 1, "{name}: a z4 tile reads level 0");
    }
}
