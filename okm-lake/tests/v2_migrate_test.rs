//! v2 migration import: the neutral key + whole-document variant Parquet snapshot.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use std::sync::Arc;

use arrow::array::BinaryArray;
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::v2;
use okm_core::{DocumentEncode, KeyEncode};
use okm_value::{Dict, Variant};

#[derive(KeyEncode, Clone, Debug, Default, PartialEq)]
pub struct UserKey {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, Debug, PartialEq)]
#[ok_ref(UserKey)]
#[ok_ns(83)]
pub struct User {
    pub level: u32,
    pub name: String,
}

#[test]
fn v2_migration_imports_neutral_parquet_rows() {
    let schema = CollectionSchema::of::<UserKey, User>();
    let col = v2::V2Collection::new(TestStore::default(), schema).expect("v2 collection");
    col.ensure_layout().expect("layout");

    let key = UserKey { id: 3 }.encode();
    let mut doc = Dict::new();
    doc.insert("level".into(), Variant::Uint(9));
    doc.insert("name".into(), Variant::Str("migrated".into()));
    doc.insert("note".into(), Variant::Str("dynamic".into()));

    let keys = BinaryArray::from_iter_values([key.as_slice()]);
    let maps = [Some(&doc)];
    let (doc_field, doc_col) = okm_lake::bridge::variant_column("document", &maps);
    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Binary, false),
        doc_field,
    ]));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(keys), doc_col]).expect("batch");

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("users.parquet");
    let file = std::fs::File::create(&path).expect("create");
    let mut writer = parquet::arrow::ArrowWriter::try_new(file, batch.schema(), None).expect("w");
    writer.write(&batch).expect("write");
    writer.close().expect("close");

    let count =
        okm_lake::migrate::import_v2_parquet(&col, &path).expect("import migration parquet");
    assert_eq!(count, 1);
    let got = col.fetch(&key).expect("fetch").expect("present");
    assert_eq!(got, doc);
}
