//! Cross-language byte equality (dynamic codec's core discipline): the
//! bytes the dynamic codec produces from a schema + value tree must be
//! byte-for-byte identical to what the Rust derive produces from the
//! same declaration. This is the lock that keeps two encoding
//! implementations from drifting — the schema export is the one
//! declaration driving both sides.
//!
//! Also covers: decode round trips (Rust write → dynamic read, dynamic
//! write → Rust read), cold TLV frames, version rejection, unknown-field
//! rejection.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::{
    Collection, Document, DocumentEncode, KeyEncode, Offset, Quant, VarInt, VirtualStorage,
};
use okm_value::{CodecError, Dict, Variant as Value};

/// The document as one map: the row's value with the dynamic segment laid over
/// it — a point read answers parts, a row converts to a value, and values
/// merge. Test-local on purpose: the crate offers no assembly function.
fn doc_of<S, K, R>(
    col: &okm_core::Collection<S, K, R>,
    key: &K,
) -> okm_core::error::Result<Option<Dict>>
where
    S: okm_core::VirtualStorage,
    K: okm_core::KeyEncode,
    R: okm_core::Document<Key = K>,
{
    let row = col.get_row(key)?;
    let seg: Option<okm_value::Variant> = None;
    let doc = match (row, seg) {
        (None, None) => return Ok(None),
        (row, seg) => row
            .map(|r| r.to_value())
            .unwrap_or_default()
            .merged(seg.unwrap_or_default()),
    };
    match doc {
        okm_value::Variant::Map(map) => Ok(Some(map)),
        other => Err(okm_core::error::Error::Corrupt {
            what: format!(
                "a document composes to an object, got {}",
                okm_value::dyn_kind(&other)
            ),
        }),
    }
}

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct UserKey {
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_ns(41)]
#[ok_layout(version = 2)]
#[ok_index(by_level { fields(level) })]
pub struct User {
    pub level: u32,   // hot
    pub score: u16,   // hot
    pub name: String, // cold TLV (tag = declaration index 2)
}

/// v3 evolution of `User`: appended `tier` (hot, literal default 3) and
/// `region` (cold, literal default "eu"). Older payloads lack both —
/// the dynamic reader fills them from the schema export.
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_shared_ns_in_tests]
#[ok_ref(UserKey)]
#[ok_ns(41)]
#[ok_layout(version = 3)]
pub struct UserV3 {
    pub level: u32,
    pub score: u16,
    pub name: String,
    #[ok_default(3)]
    pub tier: u8,
    #[ok_default("eu".to_string())]
    pub region: String,
}

#[test]
fn schema_export_matches_declaration() {
    let s = CollectionSchema::of::<UserKey, User>();
    assert_eq!(s.key_len, 12);
    assert_eq!(s.layout_version, 2);
    assert_eq!(s.hot_width, 4 + 2);
    assert_eq!(
        s.key_fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["org_id", "user_id"]
    );
    assert_eq!(
        s.key_fields.iter().map(|f| f.offset).collect::<Vec<_>>(),
        [0, 4]
    );
    assert_eq!(
        s.hot_fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["level", "score"]
    );
    assert_eq!(
        s.cold_fields
            .iter()
            .map(|f| (f.name.as_str(), f.tag))
            .collect::<Vec<_>>(),
        [("name", Some(2))]
    );
}

fn sample_values() -> Dict {
    let mut m = Dict::new();
    m.insert("org_id".into(), Value::Uint(0x0A0B_0C0D));
    m.insert("user_id".into(), Value::Uint(0x1122_3344_5566_7788));
    m.insert("level".into(), Value::Uint(9));
    m.insert("score".into(), Value::Uint(500));
    m.insert("name".into(), Value::Str("alice".into()));
    m
}

/// The wrapper kinds are where a "framing" codec and a "typed" codec diverge
/// silently: `Quant` is a fixed-point i64, `Offset` a 4-byte biased u32, `VarInt`
/// a prefix-monotonic varint whose frame length is the encoding's own. Writing
/// them as one 8-byte BE image (what a value-only dispatch does) makes a typed
/// reader overrun a varint frame, truncate an offset frame, and return an
/// integer for a quantised value.
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_ns(42)]
pub struct Wrapped {
    pub n: u32, // hot, 4
    #[ok_offset(base = 1_700_000_000)]
    pub created: Offset, // hot, u32 wire
    pub price: Quant<3>, // hot, i64 wire (f64 logical)
    pub views: VarInt<u64>, // cold TLV, variable width
}

fn wrapped_row() -> Wrapped {
    Wrapped {
        n: 7,
        created: Offset(1_700_000_050),
        price: Quant::<3>(12.345),
        views: VarInt(300u64),
    }
}

fn wrapped_values() -> Dict {
    let mut m = Dict::new();
    m.insert("n".into(), Value::Uint(7));
    m.insert("created".into(), Value::Int(1_700_000_050));
    m.insert("price".into(), Value::F64(12.345));
    m.insert("views".into(), Value::Uint(300));
    m
}

