//! Verification audit (area `render`): PNG encoders and data-PNG value encoding.
//!
//! Everything is checked by decoding with the independent `image` crate.
//! Tests ending in `_finding` are EXPECTED TO FAIL on the audited revision; see
//! `.verification/findings/render.md`.
//!
//! Run: `cargo test -p renderer -j 3 --test verif_render_png -- --test-threads=4`

use image::{ColorType, DynamicImage, GenericImageView};
use renderer::data_png::{compute_data_range, DataPng8BitEncoder, DataPngEncoder};
use renderer::png::{create_png, create_png_auto, create_png_indexed};

/// Small deterministic generator (no external RNG needed).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
    fn f(&mut self) -> f32 {
        self.next() as f32 / (u32::MAX >> 1) as f32
    }
}

/// Walk the chunks of a PNG, verifying every CRC; returns (type, data) pairs.
fn chunks(png: &[u8]) -> Vec<(String, Vec<u8>)> {
    assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10], "signature");
    let mut out = Vec::new();
    let mut p = 8;
    while p < png.len() {
        let len = u32::from_be_bytes(png[p..p + 4].try_into().unwrap()) as usize;
        let ty = String::from_utf8(png[p + 4..p + 8].to_vec()).unwrap();
        let data = png[p + 8..p + 8 + len].to_vec();
        let crc = u32::from_be_bytes(png[p + 8 + len..p + 12 + len].try_into().unwrap());
        // independent bitwise CRC-32 (ISO 3309), as the PNG spec's sample code
        let mut c = 0xFFFF_FFFFu32;
        for &b in png[p + 4..p + 8 + len].iter() {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
        assert_eq!(crc, c ^ 0xFFFF_FFFF, "CRC of {ty} chunk");
        out.push((ty, data));
        p += 12 + len;
    }
    assert_eq!(p, png.len(), "trailing bytes");
    assert_eq!(out.first().unwrap().0, "IHDR");
    assert_eq!(out.last().unwrap().0, "IEND");
    out
}

// ---------------------------------------------------------------------------
// RGBA / indexed encoders
// ---------------------------------------------------------------------------

#[test]
fn rgba_png_round_trips_exactly_with_straight_alpha() {
    let mut rng = Lcg(1);
    for (w, h) in [(1usize, 1usize), (3, 5), (256, 256), (257, 13), (1, 300)] {
        let px: Vec<u8> = (0..w * h * 4).map(|_| rng.next() as u8).collect();
        let png = create_png(&px, w, h).unwrap();
        let ch = chunks(&png);
        assert_eq!(
            &ch[0].1[8..13],
            &[8, 6, 0, 0, 0],
            "8-bit RGBA, no interlace"
        );
        let img = image::load_from_memory(&png).expect("decodes");
        assert_eq!(img.dimensions(), (w as u32, h as u32));
        assert_eq!(img.color(), ColorType::Rgba8);
        // straight (non-premultiplied) alpha: bytes come back untouched
        assert_eq!(img.to_rgba8().into_raw(), px, "{w}x{h}");
    }
}

#[test]
fn indexed_png_round_trips_palette_and_trns() {
    let mut rng = Lcg(2);
    for ncol in [1usize, 2, 17, 255, 256] {
        let palette: Vec<(u8, u8, u8, u8)> = (0..ncol)
            .map(|i| {
                let a = match i % 3 {
                    0 => 0,
                    1 => 255,
                    _ => rng.next() as u8,
                };
                (rng.next() as u8, rng.next() as u8, rng.next() as u8, a)
            })
            .collect();
        let (w, h) = (61usize, 47usize);
        let idx: Vec<u8> = (0..w * h)
            .map(|_| (rng.next() as usize % ncol) as u8)
            .collect();
        let png = create_png_indexed(w, h, &palette, &idx).unwrap();
        let ch = chunks(&png);
        assert_eq!(&ch[0].1[8..13], &[8, 3, 0, 0, 0], "8-bit indexed");
        let order: Vec<&str> = ch.iter().map(|c| c.0.as_str()).collect();
        let plte = order.iter().position(|c| *c == "PLTE").expect("PLTE");
        let idat = order.iter().position(|c| *c == "IDAT").unwrap();
        assert!(plte < idat);
        if let Some(trns) = order.iter().position(|c| *c == "tRNS") {
            assert!(plte < trns && trns < idat, "tRNS between PLTE and IDAT");
            assert!(ch[trns].1.len() <= ncol);
        }
        let got = image::load_from_memory(&png).expect("decodes").to_rgba8();
        for (i, p) in got.pixels().enumerate() {
            let (r, g, b, a) = palette[idx[i] as usize];
            assert_eq!(p.0, [r, g, b, a], "ncol {ncol} pixel {i}");
        }
    }
}

#[test]
fn auto_png_is_lossless_for_few_and_many_colours() {
    let mut rng = Lcg(3);
    for (w, h, ncol) in [
        (64usize, 64usize, 5u32),
        (200, 200, 256),
        (200, 200, 257),
        (300, 300, 70_000),
        (40, 40, 3),
    ] {
        let colours: Vec<[u8; 4]> = (0..ncol)
            .map(|i| {
                [
                    (i & 255) as u8,
                    (i >> 8) as u8,
                    (i >> 16) as u8,
                    if i % 7 == 0 { 0 } else { 255 - (i % 5) as u8 },
                ]
            })
            .collect();
        let mut px = Vec::with_capacity(w * h * 4);
        for i in 0..w * h {
            // make sure every colour appears when the image is big enough
            let c = if (i as u32) < ncol {
                i as u32
            } else {
                rng.next() % ncol
            };
            px.extend_from_slice(&colours[c as usize]);
        }
        let png = create_png_auto(&px, w, h).unwrap();
        chunks(&png);
        let got = image::load_from_memory(&png)
            .expect("decodes")
            .to_rgba8()
            .into_raw();
        assert_eq!(got, px, "{w}x{h} with {ncol} colours");
    }
}

/// A pixel buffer shorter than width*height*4 must be an `Err`, not a panic in the
/// request handler.
#[test]
fn short_pixel_buffer_is_an_error_not_a_panic_finding() {
    let r = std::panic::catch_unwind(|| create_png(&[0u8; 16], 4, 4));
    assert!(
        matches!(r, Ok(Err(_))),
        "create_png(16 bytes, 4x4) should return Err; it {}",
        if r.is_err() {
            "panicked"
        } else {
            "returned Ok"
        }
    );
}

// ---------------------------------------------------------------------------
// data PNG
// ---------------------------------------------------------------------------

fn text_chunks(png: &[u8]) -> std::collections::HashMap<String, Vec<u8>> {
    chunks(png)
        .into_iter()
        .filter(|c| c.0 == "tEXt")
        .map(|c| {
            let z = c.1.iter().position(|&b| b == 0).unwrap();
            (
                String::from_utf8(c.1[..z].to_vec()).unwrap(),
                c.1[z + 1..].to_vec(),
            )
        })
        .collect()
}

#[test]
fn data_png_16bit_round_trip_scale_offset_nodata_endianness() {
    let mut rng = Lcg(4);
    for (min, max) in [
        (-50.0f32, 50.0f32),
        (180.0, 330.0),
        (0.0, 1.0),
        (95_000.0, 105_000.0),
        (-1e-3, 3e-3),
    ] {
        let (w, h) = (97usize, 53usize);
        let data: Vec<Option<f32>> = (0..w * h)
            .map(|i| match i % 11 {
                0 => None,
                1 => Some(f32::NAN),
                2 => Some(min),
                3 => Some(max),
                _ => Some(min + rng.f() * (max - min)),
            })
            .collect();
        let enc = DataPngEncoder::new(min, max)
            .encode_with_metadata(&data, w, h, "p", "u", [-10.0, 20.0, 30.0, 40.0])
            .unwrap();
        let ch = chunks(&enc.png_bytes);
        assert_eq!(&ch[0].1[8..13], &[16, 4, 0, 0, 0], "16-bit gray+alpha");
        let txt = text_chunks(&enc.png_bytes);
        assert_eq!(txt["EDR:encoding"], b"uint16");
        // min / max in the metadata parse back to exactly the f32 used
        let tmin: f32 = String::from_utf8(txt["EDR:min"].clone())
            .unwrap()
            .parse()
            .unwrap();
        let tmax: f32 = String::from_utf8(txt["EDR:max"].clone())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!((tmin, tmax), (min, max));
        assert_eq!(txt["EDR:bbox"], b"-10,20,30,40");

        let img = image::load_from_memory(&enc.png_bytes).expect("decodes");
        let DynamicImage::ImageLumaA16(buf) = img else {
            panic!("not LumaA16")
        };
        let lsb = (max - min) as f64 / 65535.0;
        for (i, p) in buf.pixels().enumerate() {
            let [g, a] = p.0;
            match data[i] {
                Some(v) if !v.is_nan() => {
                    assert_eq!(a, 65535, "valid pixel alpha");
                    let decoded = min as f64 + g as f64 / 65535.0 * (max - min) as f64;
                    let err = (decoded - v as f64).abs();
                    // truncating quantiser: error < 1 LSB (plus f32 noise)
                    assert!(
                        err <= lsb * 1.01 + (v.abs() as f64) * 1e-6,
                        "v={v} decoded={decoded} err={err} lsb={lsb}"
                    );
                    if v == min {
                        assert_eq!(g, 0);
                    }
                    if v == max {
                        assert_eq!(g, 65535);
                    }
                }
                _ => assert_eq!((g, a), (0, 0), "no-data pixel {i}"),
            }
        }
    }
}

#[test]
fn data_png_8bit_round_trip() {
    let mut rng = Lcg(5);
    let (min, max) = (-30.0f32, 75.0f32);
    let (w, h) = (40usize, 30usize);
    let data: Vec<Option<f32>> = (0..w * h)
        .map(|i| {
            if i % 9 == 0 {
                None
            } else {
                Some(min + rng.f() * (max - min))
            }
        })
        .collect();
    let enc = DataPng8BitEncoder::new(min, max)
        .encode_with_metadata(&data, w, h, "refl", "dBZ", [0.0, 0.0, 1.0, 1.0])
        .unwrap();
    let ch = chunks(&enc.png_bytes);
    assert_eq!(&ch[0].1[8..13], &[8, 4, 0, 0, 0]);
    let DynamicImage::ImageLumaA8(buf) = image::load_from_memory(&enc.png_bytes).unwrap() else {
        panic!("not LumaA8")
    };
    let lsb = (max - min) / 255.0;
    for (i, p) in buf.pixels().enumerate() {
        match data[i] {
            Some(v) => {
                assert_eq!(p.0[1], 255);
                let decoded = min + p.0[0] as f32 / 255.0 * (max - min);
                assert!((decoded - v).abs() <= lsb * 1.01, "v={v} decoded={decoded}");
            }
            None => assert_eq!(p.0, [0, 0]),
        }
    }
}

/// Values outside [min, max] are stored as valid pixels saturated at the range end, and
/// a degenerate range yields mid-grey: both decode to a value that was never there. Pin
/// the behaviour so a change is noticed.
#[test]
fn data_png_saturates_out_of_range_values_as_valid() {
    let enc = DataPngEncoder::new(0.0, 100.0);
    let out = enc
        .encode(
            &[
                Some(-50.0),
                Some(150.0),
                Some(f32::INFINITY),
                Some(f32::NEG_INFINITY),
            ],
            4,
            1,
        )
        .unwrap();
    let DynamicImage::ImageLumaA16(buf) = image::load_from_memory(&out.png_bytes).unwrap() else {
        panic!()
    };
    let px: Vec<[u16; 2]> = buf.pixels().map(|p| p.0).collect();
    // WX-017: finite out-of-range values still saturate (documented), but an infinity
    // is not data and is written as a no-data pixel (it used to be a valid range end).
    assert_eq!(px, vec![[0, 65535], [65535, 65535], [0, 0], [0, 0]]);
    // all-equal data gets a +/-0.5 range from compute_data_range, so it survives
    let same = vec![Some(7.0f32); 4];
    let (lo, hi) = compute_data_range(&same);
    assert_eq!((lo, hi), (6.5, 7.5));
    // WX-017: an infinity no longer collapses the automatic range to (0, 1)
    assert_eq!(
        compute_data_range(&[Some(250.0), Some(f32::INFINITY)]),
        (249.5, 250.5)
    );
    assert_eq!(
        compute_data_range(&[Some(250.0), Some(f32::NEG_INFINITY), Some(260.0), None]),
        (250.0, 260.0)
    );
    assert_eq!(compute_data_range(&[Some(f32::INFINITY), None]), (0.0, 1.0));
}

/// The quantiser truncates instead of rounding: the decoded value is biased low and the
/// error bound is a full LSB, twice what the bit depth allows.
#[test]
fn data_png_quantisation_error_is_at_most_half_an_lsb_finding() {
    let (min, max) = (0.0f32, 255.0f32);
    let data: Vec<Option<f32>> = (0..2550).map(|i| Some(i as f32 * 0.1)).collect();
    let enc = DataPng8BitEncoder::new(min, max)
        .encode_with_metadata(&data, 2550, 1, "x", "", [0.0, 0.0, 1.0, 1.0])
        .unwrap();
    let DynamicImage::ImageLumaA8(buf) = image::load_from_memory(&enc.png_bytes).unwrap() else {
        panic!()
    };
    let (mut worst, mut bias) = (0.0f32, 0.0f64);
    for (i, p) in buf.pixels().enumerate() {
        let v = data[i].unwrap();
        let d = p.0[0] as f32 - v; // LSB == 1.0 here
        worst = worst.max(d.abs());
        bias += d as f64;
    }
    bias /= 2550.0;
    assert!(
        worst <= 0.5 + 1e-3,
        "worst quantisation error {worst:.2} LSB, mean bias {bias:.2} LSB (rounding gives <= 0.5 and ~0)"
    );
}

/// tEXt is Latin-1 by the PNG specification; units such as the degree sign are written
/// as UTF-8 bytes and read back as mojibake by conforming decoders.
#[test]
fn data_png_text_chunks_are_latin1_finding() {
    let enc = DataPngEncoder::new(0.0, 1.0)
        .encode_with_metadata(&[Some(0.5)], 1, 1, "TMP", "\u{b0}C", [0.0, 0.0, 1.0, 1.0])
        .unwrap();
    let units = &text_chunks(&enc.png_bytes)["EDR:units"];
    assert_eq!(
        units.as_slice(),
        &[0xB0, b'C'],
        "units bytes {units:02X?} (Latin-1 for the degree sign is B0)"
    );
}

/// WX-017: 16-bit quantisation rounds too (error <= half a level, no bias), and the
/// web client's decode `gray / 255 * (max - min) + min` (webgl-spa edr-client.ts) of an
/// 8-bit temperature tile over 150..350 K is within half a step (0.39 K) of the input.
#[test]
fn data_png_rounds_to_the_nearest_level_at_both_depths() {
    let (min, max) = (0.0f32, 65535.0f32);
    let data: Vec<Option<f32>> = (0..4000).map(|i| Some(i as f32 * 16.37 + 0.3)).collect();
    let enc = DataPngEncoder::new(min, max)
        .encode(&data, 4000, 1)
        .unwrap();
    let DynamicImage::ImageLumaA16(buf) = image::load_from_memory(&enc.png_bytes).unwrap() else {
        panic!()
    };
    let (mut worst, mut bias) = (0.0f32, 0.0f64);
    for (i, p) in buf.pixels().enumerate() {
        let d = p.0[0] as f32 - data[i].unwrap(); // LSB == 1.0
        worst = worst.max(d.abs());
        bias += d as f64;
    }
    bias /= 4000.0;
    assert!(worst <= 0.5 + 1e-2, "16-bit worst error {worst} LSB");
    assert!(bias.abs() < 0.05, "16-bit mean bias {bias} LSB");

    let (min, max) = (150.0f32, 350.0f32);
    let data: Vec<Option<f32>> = (0..2000).map(|i| Some(150.0 + i as f32 * 0.1)).collect();
    let enc = DataPng8BitEncoder::new(min, max)
        .encode_with_metadata(&data, 2000, 1, "TMP", "K", [0.0, 0.0, 1.0, 1.0])
        .unwrap();
    let DynamicImage::ImageLumaA8(buf) = image::load_from_memory(&enc.png_bytes).unwrap() else {
        panic!()
    };
    let step = (max - min) / 255.0;
    for (i, p) in buf.pixels().enumerate() {
        let decoded = p.0[0] as f32 / 255.0 * (max - min) + min;
        let err = (decoded - data[i].unwrap()).abs();
        assert!(
            err <= step / 2.0 + 1e-3,
            "value {:?} decodes {decoded}",
            data[i]
        );
    }
}

/// WX-017: text that does not fit Latin-1 goes into an iTXt chunk as UTF-8; Latin-1
/// text stays a tEXt chunk with one byte per character.
#[test]
fn data_png_non_latin1_text_uses_itxt() {
    let enc = DataPngEncoder::new(0.0, 1.0)
        .encode_with_metadata(
            &[Some(0.5)],
            1,
            1,
            "PWAT",
            "kg m\u{207b}\u{b2}",
            [0.0, 0.0, 1.0, 1.0],
        )
        .unwrap();
    assert!(!text_chunks(&enc.png_bytes).contains_key("EDR:units"));
    let itxt: Vec<Vec<u8>> = chunks(&enc.png_bytes)
        .into_iter()
        .filter(|c| c.0 == "iTXt")
        .map(|c| c.1)
        .collect();
    assert_eq!(itxt.len(), 1);
    let mut want = b"EDR:units\0\0\0\0\0".to_vec();
    want.extend_from_slice("kg m\u{207b}\u{b2}".as_bytes());
    assert_eq!(itxt[0], want);
    // the image still decodes
    assert!(image::load_from_memory(&enc.png_bytes).is_ok());
}
