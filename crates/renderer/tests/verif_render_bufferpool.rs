//! Verification audit (area `render`): thread-local buffer pool under rayon.
//!
//! `take_pixel_buffer` holds a `RefCell` borrow of the thread-local buffer while the
//! fill closure runs, and the fill closure (`apply_style_gradient_into`) is itself a
//! rayon `par_chunks_mut`. When the caller is a rayon worker, that worker can steal
//! another queued render while it waits, re-enter `take_pixel_buffer` on the same
//! thread and hit `already borrowed`.
//!
//! wms-api currently calls the renderer from tokio worker threads (never from inside
//! the rayon pool), so this is latent there; the test documents the hazard for any
//! caller that parallelises tile rendering with rayon (warming, benches, batch export).
//!
//! EXPECTED TO FAIL on the audited revision. Work stealing makes a single round
//! probabilistic (2 of 3 single-round audit runs panicked), so the test repeats the
//! round up to 20 times and fails on the first panic. See
//! `.verification/findings/render.md` (F-REND-16).
//!
//! Run: `cargo test -p renderer -j 3 --test verif_render_bufferpool -- --test-threads=1`

use rayon::prelude::*;
use renderer::style::{apply_style_gradient, ColorStop, StyleDefinition};

#[test]
fn rendering_many_tiles_from_inside_rayon_does_not_panic_finding() {
    let style = StyleDefinition {
        name: "t".into(),
        description: None,
        style_type: "gradient".into(),
        default: true,
        units: None,
        range: None,
        transform: None,
        stops: vec![
            ColorStop {
                value: 0.0,
                color: "#FF0000".into(),
                label: None,
            },
            ColorStop {
                value: 10.0,
                color: "#0000FF".into(),
                label: None,
            },
        ],
        interpolation: None,
        out_of_range: None,
        legend: None,
        wind: None,
    };
    let data = vec![5.0f32; 512 * 512];
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(3)
        .build()
        .unwrap();
    for round in 0..20 {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.install(|| {
                (0..200)
                    .into_par_iter()
                    .with_max_len(1)
                    .map(|_| apply_style_gradient(&data, 512, 512, &style).len())
                    .sum::<usize>()
            })
        }));
        match result {
            Ok(total) => assert_eq!(total, 200 * 512 * 512 * 4),
            Err(e) => {
                let msg = e
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                panic!(
                    "round {round}: rendering 200 tiles from inside a rayon pool panicked: {msg}"
                );
            }
        }
    }
}
