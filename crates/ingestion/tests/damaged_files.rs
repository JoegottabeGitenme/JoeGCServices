//! WX-128 / WX-117: a truncated or corrupt GRIB2 file is ingested as far as it can be read
//! AND reported as failed, so the downloader does not delete it as done.
//!
//! Real NOAA messages (`fixtures/real/nbm_co_20261226_00z_f006_sel.grib2`, 9 messages).
//! `plan_messages` + `damage_error` are exactly what `ingest_grib2` returns its error from.

use std::path::Path;

use bytes::Bytes;
use grib2_parser::Grib2Reader;
use ingestion::tables::{build_filter_for_model, build_tables_for_model};
use ingestion::{damage_error, plan_messages, IngestionError, MessagePlan};

fn set_config_dir() {
    std::env::set_var(
        "CONFIG_DIR",
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"),
    );
}

fn messages() -> Vec<Bytes> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/real/nbm_co_20261226_00z_f006_sel.grib2");
    let data = Bytes::from(std::fs::read(path).unwrap());
    let mut reader = Grib2Reader::new(data, build_tables_for_model("nbm-conus"));
    let mut out = Vec::new();
    while let Some(m) = reader.next_message().unwrap() {
        out.push(m.raw_data.clone());
    }
    assert_eq!(out.len(), 9);
    out
}

fn plan(bytes: Vec<u8>) -> MessagePlan {
    let filter = build_filter_for_model("nbm-conus").unwrap();
    plan_messages(
        Bytes::from(bytes),
        build_tables_for_model("nbm-conus"),
        &filter,
    )
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn names(plan: &MessagePlan) -> Vec<String> {
    let mut v: Vec<(usize, String)> = plan
        .chosen
        .iter()
        .map(|(o, d)| (*o, d.param.clone()))
        .collect();
    v.sort();
    v.into_iter().map(|(_, n)| n).collect()
}

#[test]
fn an_intact_file_is_not_an_error() {
    set_config_dir();
    let m = messages();
    let all: Vec<&[u8]> = m.iter().map(|b| b.as_ref()).collect();
    let plan = plan(concat(&all));
    assert!(plan.unreadable.is_empty(), "{:?}", plan.unreadable);
    assert!(damage_error("f.grib2", &plan.unreadable, plan.chosen.len()).is_none());
    assert!(plan.chosen.len() >= 5, "{:?}", names(&plan));
}

#[test]
fn a_truncated_file_stores_what_it_has_and_is_an_error() {
    set_config_dir();
    let m = messages();
    let all: Vec<&[u8]> = m.iter().map(|b| b.as_ref()).collect();
    let intact = plan(concat(&all));
    // the download stopped in the middle of the last message (TMP 2 m ens std dev) ...
    let mut bytes = concat(&all);
    bytes.truncate(bytes.len() - m[8].len() / 2);
    let cut_last = plan(bytes);
    // ... and in the middle of the sixth (TCDC), losing it and everything after it
    let mut bytes = concat(&all[..6]);
    bytes.truncate(bytes.len() - m[5].len() / 2);
    let cut_sixth = plan(bytes);

    for (what, plan) in [("last", &cut_last), ("sixth", &cut_sixth)] {
        assert!(
            plan.unreadable.iter().any(|u| u.lost_message),
            "{what}: {:?}",
            plan.unreadable
        );
        match damage_error("blend.f006.grib2", &plan.unreadable, plan.chosen.len()) {
            Some(IngestionError::Grib2Parse(text)) => {
                assert!(text.contains("blend.f006.grib2"), "{text}");
                assert!(text.contains("unreadable message"), "{text}");
            }
            other => panic!("{what}: expected a GRIB2 parse error, got {other:?}"),
        }
        // WX-117: what could be read is still planned for storing
        assert!(!plan.chosen.is_empty(), "{what}");
    }
    assert_eq!(
        names(&cut_last),
        names(&intact),
        "only the std dev twin was cut"
    );
    assert!(names(&cut_sixth).len() < names(&intact).len());
    assert!(!names(&cut_sixth).contains(&"TMP".to_string()));
}

#[test]
fn one_damaged_message_in_the_middle_does_not_end_the_file_but_fails_it() {
    set_config_dir();
    let m = messages();
    let all: Vec<&[u8]> = m.iter().map(|b| b.as_ref()).collect();
    let intact = plan(concat(&all));
    // message 5 (TCDC:surface) keeps its "GRIB" and loses its second half
    let half = &m[5][..m[5].len() / 2];
    let mut parts: Vec<&[u8]> = all.clone();
    parts[5] = half;
    let damaged = plan(concat(&parts));

    let lost: Vec<_> = damaged
        .unreadable
        .iter()
        .filter(|u| u.lost_message)
        .collect();
    assert_eq!(lost.len(), 1, "{:?}", damaged.unreadable);
    // the messages AFTER the damaged one are still read (WX-117) ...
    let mut expected = names(&intact);
    expected.retain(|n| n != "TCDC");
    assert_eq!(names(&damaged), expected);
    assert!(names(&damaged).contains(&"TMP".to_string()));
    // ... and the file is still reported as failed (WX-128)
    assert!(damage_error("f.grib2", &damaged.unreadable, damaged.chosen.len()).is_some());
}

#[test]
fn bytes_around_the_messages_that_are_no_grib_are_not_damage() {
    set_config_dir();
    let m = messages();
    let mut parts: Vec<&[u8]> = vec![b"\x01\r\r\n000 \r\r\nLTUA98 KWBN 260000\r\r\n"];
    parts.extend(m.iter().map(|b| b.as_ref()));
    parts.push(b"\r\r\n\x03"); // bulletin trailer: not zero padding, not a message
    let plan = plan(concat(&parts));
    assert_eq!(plan.chosen.len(), {
        let all: Vec<&[u8]> = m.iter().map(|b| b.as_ref()).collect();
        self::plan(concat(&all)).chosen.len()
    });
    assert!(
        plan.unreadable.iter().all(|u| !u.lost_message),
        "{:?}",
        plan.unreadable
    );
    assert!(damage_error("f.grib2", &plan.unreadable, plan.chosen.len()).is_none());
}
