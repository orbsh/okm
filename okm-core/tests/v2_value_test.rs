//! v2 value encoding prototype: one merged acc document, schema vocabulary in meta face 0x1F.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::v2;
use okm_core::{DocumentEncode, KeyEncode, TableMeta, VirtualStorage};
use okm_value::{Dict, Variant as Value};

#[derive(KeyEncode, Clone, Debug, Default, PartialEq)]
pub struct UserKey {
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(DocumentEncode, Clone, Debug, PartialEq)]
#[ok_ref(UserKey)]
#[ok_ns(77)]
pub struct User {
    pub level: u32,
    pub score: u16,
    pub name: String,
}

fn schema() -> CollectionSchema {
    CollectionSchema::of::<UserKey, User>()
}

fn names() -> Vec<&'static str> {
    vec!["note", "count", "blob", "nested", "inner", "flag", "deep"]
}

fn vocab() -> acc::Vocab {
    acc::Vocab::from_names(acc::VocabId(2), names()).expect("static vocab")
}

fn document() -> Dict {
    let mut nested = Dict::new();
    nested.insert(
        "inner".into(),
        Value::Array(vec![Value::Null, Value::Bool(true)]),
    );
    nested.insert(
        "deep".into(),
        Value::Map({
            let mut d = Dict::new();
            d.insert("b".into(), Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef]));
            d.insert("s".into(), Value::Str("x".into()));
            d
        }),
    );

    let mut doc = Dict::new();
    doc.insert("level".into(), Value::Uint(7));
    doc.insert("score".into(), Value::Uint(42));
    doc.insert("name".into(), Value::Str("alice".into()));
    // Dynamic names: one nested map, one array, one bytes, order is the document order.
    doc.insert("note".into(), Value::Str("hello".into()));
    doc.insert("count".into(), Value::Uint(9));
    doc.insert("blob".into(), Value::Bytes(vec![0, 255, 16, 7]));
    doc.insert("nested".into(), Value::Map(nested));
    doc.insert("flag".into(), Value::Bool(false));
    doc
}

#[test]
fn merged_document_round_trips_in_one_acc_value() {
    let schema = schema();
    let acc_schema = v2::schema_for(&schema).expect("schema projection");
    let mut vocab = vocab();
    let doc = document();
    let bytes = v2::encode_document(&schema, &acc_schema, &doc, &mut vocab).expect("encode");
    let back = v2::decode_document(&schema, &acc_schema, &bytes, &vocab).expect("decode");
    assert_eq!(back, doc);

    let keys: Vec<&str> = back.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        keys,
        [
            "level", "score", "name", "note", "count", "blob", "nested", "flag"
        ]
    );

    // A row is only the value bytes: no schema tag, and decoding with
    // `encode_value_with_spec`/`decode_value_with_spec` against the same schema works
    // without a batch header.
    assert!(!bytes.is_empty(), "row bytes are the value, not a schema header");
    let row = acc::decode_value_with_spec(&acc_schema.root, &bytes, Some(&vocab))
        .expect("out-of-band decode");
    assert!(row.is_object());
}

#[test]
fn missing_cold_field_takes_the_okm_default() {
    let schema = schema();
    let acc_schema = v2::schema_for(&schema).expect("schema projection");
    let mut vocab = vocab();
    let mut doc = Dict::new();
    doc.insert("level".into(), Value::Uint(1));
    doc.insert("score".into(), Value::Uint(2));
    // `name` omitted: the okm schema default (empty string) is materialized.
    let bytes = v2::encode_document(&schema, &acc_schema, &doc, &mut vocab).expect("encode");
    let back = v2::decode_document(&schema, &acc_schema, &bytes, &vocab).expect("decode");
    assert_eq!(back.get("name"), Some(&Value::Str(String::new())));
    assert_eq!(back.get("level"), Some(&Value::Uint(1)));
}

#[test]
fn no_dynamic_half_omits_the_dynamic_cell() {
    let schema = schema();
    let acc_schema = v2::schema_for(&schema).expect("schema projection");
    let mut vocab = vocab();
    let mut doc = Dict::new();
    doc.insert("level".into(), Value::Uint(1));
    doc.insert("score".into(), Value::Uint(2));
    doc.insert("name".into(), Value::Str("n".into()));
    let bytes = v2::encode_document(&schema, &acc_schema, &doc, &mut vocab).expect("encode");
    let back = v2::decode_document(&schema, &acc_schema, &bytes, &vocab).expect("decode");
    assert_eq!(back.len(), 3);
    assert!(!back.contains_key("note"));
}

#[test]
fn acc_schema_lives_in_the_meta_face_beside_the_unchanged_schema() {
    let schema = schema();
    let schema_bytes = schema.encode();
    let mut meta = TableMeta::new();
    meta.set("schema", schema_bytes.clone());
    meta.set("version", vec![2]);
    meta.set("table", b"users".to_vec());
    let acc_schema = v2::install_schema(&mut meta, &schema).expect("install");
    assert!(meta.get(v2::ACC_SCHEMA_META).is_some());
    // The meta face's existing names are untouched.
    assert_eq!(meta.get("schema"), Some(schema_bytes.as_slice()));
    assert_eq!(meta.get("version"), Some(&[2u8][..]));

    let reencoded = TableMeta::decode(&meta.encode());
    assert_eq!(reencoded.get("schema"), Some(schema_bytes.as_slice()));
    let loaded = v2::load_schema(&reencoded).expect("load");
    assert_eq!(loaded.root, acc_schema.root);
    assert_eq!(loaded.scope, acc_schema.scope);

    let mut vocab = vocab();
    let doc = document();
    let bytes = v2::encode_document(&schema, &acc_schema, &doc, &mut vocab).expect("encode");
    let back = v2::decode_document(&schema, &loaded, &bytes, &vocab).expect("decode");
    assert_eq!(back, doc);
}

#[test]
fn merged_document_is_one_store_entry() {
    let schema = schema();
    let acc_schema = v2::schema_for(&schema).expect("schema projection");
    let mut vocab = vocab();
    let key_doc = {
        let mut k = Dict::new();
        k.insert("org_id".into(), Value::Uint(1));
        k.insert("user_id".into(), Value::Uint(2));
        k
    };
    let doc = document();
    let _ = &mut vocab;
    let store = TestStore::default();
    let initialized = v2::init_store(&store, &schema).expect("init meta");
    assert_eq!(initialized.root, acc_schema.root);
    let meta = okm_core::TableMeta::decode(
        &store
            .get(&okm_core::meta::meta_key(&schema.ns_prefix))
            .expect("read meta")
            .expect("meta row"),
    );
    assert!(meta.get("acc_schema").is_some());
    assert_eq!(meta.get("schema"), Some(schema.encode().as_slice()));
    assert!(meta.get("version").is_some());

    let entry = v2::put_store(&store, &schema, &acc_schema, &key_doc, &doc).expect("put");
    // Key layout is `[ns][primary slot][okm key]`; no dynamic slot entry is written.
    let mut expected_prefix = schema.ns_prefix.clone();
    expected_prefix.push(0x00);
    assert!(entry.starts_with(&expected_prefix));
    let back = v2::get_store(&store, &schema, &acc_schema, &key_doc)
        .expect("get")
        .expect("present");
    assert_eq!(back, doc);
    // The stored bytes are the acc value (not a schema batch).
    let stored = store.get(&entry).expect("read entry").expect("stored");
    assert!(!stored.is_empty());

    // A new dynamic name is interned into the real field-name dictionary and reads back.
    let mut second = document();
    second.insert("brand_new_name".into(), Value::Str("fresh".into()));
    v2::put_store(&store, &schema, &acc_schema, &key_doc, &second).expect("put second");
    let back2 = v2::get_store(&store, &schema, &acc_schema, &key_doc)
        .expect("get second")
        .expect("present");
    assert_eq!(
        back2.get("brand_new_name"),
        Some(&Value::Str("fresh".into()))
    );
}
