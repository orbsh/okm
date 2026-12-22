//! `Reverse<T>` in the document-map bridge: the map carries the LOGICAL value —
//! the same number `Reverse::from_dyn` and the dynamic codec read — never the
//! bit-flipped wire form. The wire flips bytes so the store sorts descending;
//! the map is data, not an ordering device.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::{Document, DocumentEncode, KeyEncode, Reverse};

#[derive(KeyEncode, Clone, Debug, PartialEq)]
pub struct BeatId {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug, Default)]
#[ok_ref(BeatId)]
#[ok_ns(7)]
pub struct Beat {
    pub ts: Reverse<u64>,
    pub skew: Reverse<i64>,
}

#[test]
fn reverse_fields_carry_the_logical_value_in_the_map() {
    let doc = Beat {
        ts: Reverse(1_700),
        skew: Reverse(-5),
    };
    let m = doc.to_map();
    assert_eq!(
        m.get("ts"),
        Some(&okm_value::Variant::Uint(1_700)),
        "u64 inner: the map holds the value, not its complement"
    );
    assert_eq!(
        m.get("skew"),
        Some(&okm_value::Variant::Int(-5)),
        "i64 inner: signed values survive (the wire transform is bias-then-flip)"
    );
    let back = Beat::try_from_map(&m).unwrap();
    assert_eq!(back, doc);
}

#[test]
fn a_signed_reverse_field_survives_the_payload_round_trip() {
    let doc = Beat {
        ts: Reverse(u64::MAX),
        skew: Reverse(i64::MIN),
    };
    let wire = doc.encode_payload();
    assert_eq!(Beat::decode_payload(&wire), doc);
}
