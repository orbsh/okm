//! v2 declared-field matrix: every okm FieldType survives the acc schema projection and the
//! fixed/variable declared cells, with no JSON boundary in the path.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::field::FieldType;
use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::v2;
use okm_core::{
    Bytes, DocumentEncode, KeyEncode, Offset, Quant, Uuid4, Uuid7, VarInt, Vector, VectorElem,
    Vocab,
};
use okm_value::{Dict, Variant as Value};

#[derive(KeyEncode, Clone, Debug, Default, PartialEq)]
pub struct AllKey {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, Debug, PartialEq)]
#[ok_ref(AllKey)]
#[ok_ns(82)]
pub struct AllTypes {
    pub small: u8,
    pub a: u16,
    pub b: u32,
    pub c: u64,
    pub fixed: [u8; 4],
    pub text: String,
    pub raw: Bytes,
    pub var: VarInt<u64>,
    pub price: Quant<2>,
    pub status: Vocab<u16>,
    #[ok_offset(base = 1000)]
    pub created: Offset,
    pub token: Uuid4,
    pub device: Uuid7,
    pub embed: Vector<f32>,
}

fn schema() -> CollectionSchema {
    CollectionSchema::of::<AllKey, AllTypes>()
}

#[test]
fn every_declared_field_type_round_trips_through_the_merged_value() {
    let schema = schema();
    let kinds: Vec<FieldType> = schema
        .hot_fields
        .iter()
        .chain(schema.cold_fields.iter())
        .map(|f| f.ty)
        .collect();
    for expected in [
        FieldType::U8,
        FieldType::U16,
        FieldType::U32,
        FieldType::U64,
        FieldType::FixedBytes,
        FieldType::Str,
        FieldType::Bytes,
        FieldType::VarInt,
        FieldType::Quant(2),
        FieldType::Vocab(0),
        FieldType::Offset(1000),
        FieldType::Uuid4,
        FieldType::Uuid7,
        FieldType::Vector(okm_core::field::Elem::F32),
    ] {
        if let FieldType::Vocab(_) = expected {
            assert!(kinds.iter().any(|k| matches!(k, FieldType::Vocab(_))));
        } else {
            assert!(
                kinds.contains(&expected),
                "missing schema kind {expected:?}"
            );
        }
    }
    let acc_schema = v2::schema_for(&schema).expect("projection");
    assert!(matches!(acc_schema.root, acc::Spec::Struct { .. }));

    let mut doc = Dict::new();
    doc.insert("small".into(), Value::Uint(7));
    doc.insert("a".into(), Value::Uint(258));
    doc.insert("b".into(), Value::Uint(0xDEAD_BEEF));
    doc.insert("c".into(), Value::Uint(u64::MAX - 1));
    doc.insert("fixed".into(), Value::Bytes(vec![1, 2, 3, 4]));
    doc.insert("text".into(), Value::Str("héllo".into()));
    doc.insert("raw".into(), Value::Bytes(vec![0, 0xFE, 0xFF]));
    doc.insert("var".into(), Value::Uint(u64::MAX));
    doc.insert("price".into(), Value::F64(12.34));
    doc.insert("status".into(), Value::Bytes(vec![0, 7]));
    doc.insert("created".into(), Value::Int(1900));
    let token = [0xAB; 16];
    let device = [0xCD; 16];
    doc.insert("token".into(), Value::Bytes(token.to_vec()));
    doc.insert("device".into(), Value::Bytes(device.to_vec()));
    let embed = vec![1u8, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0];
    doc.insert("embed".into(), Value::Bytes(embed));

    let col = v2::V2Collection::new(TestStore::default(), schema).expect("new");
    col.ensure_layout().expect("layout");
    let key = AllKey { id: 1 }.encode();
    col.put(&key, &doc).expect("put");
    let got = col.fetch(&key).expect("fetch").expect("present");
    for (name, value) in &doc {
        assert_eq!(got.get(name), Some(value), "field {name} changed");
    }
}
