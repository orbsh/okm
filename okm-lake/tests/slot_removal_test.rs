//! A removal can name ONE FACE, and a reader has to resolve it that way.
//!
//! `okm_slot = 1` is a document's open half. It is drainable (a full-length suffix makes it
//! deletable), and ONE write path emits it alone: a whole-document put whose map carries only
//! declared names — `Collection::put(&k, (&Variant::Map(obj),))` → `replace_map` →
//! `slot1_into`, which DELETES the dynamic entry instead of writing a zero-frame list. The row it
//! belongs to is written by the same commit, so a reader that treats the `del` as "the key is
//! gone" drops a row that still exists.
//!
//! This suite drives that path through the real engine, the real changelog and the real drain —
//! not a hand-built change file — so what it proves is what a sink actually receives.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use arrow::array::{Array, Int64Array, StringArray, UInt16Array};
use okm_async::TestStore;
use okm_core::changelog::{ChangelogConfig, ChangelogStore};
use okm_core::{Collection, DocumentEncode, KeyEncode};
use okm_lake::store::{LakeStore, LocalFs};
use okm_lake::{DrainConfig, drain, read};
use okm_value::{Dict, Variant};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

#[derive(KeyEncode, Clone, PartialEq, Debug)]
pub struct K {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(K)]
#[ok_ns(95)]
#[ok_name("slot_rows")]
pub struct R {
    pub level: u32,
    pub name: String,
}

const K1: K = K { id: 1 };
const K2: K = K { id: 2 };

/// A handle over the SAME keyspace: clones share the state, so a second window sees what the
/// first one wrote — which is what makes `purge` (and `replace`) a read-modify-write of a real
/// document instead of a blind write.
fn collection(
    store: &TestStore,
    root: &std::path::Path,
) -> Collection<ChangelogStore<TestStore>, K, R> {
    Collection::open(ChangelogStore::new(
        store.clone(),
        ChangelogConfig::new(root),
    ))
    .expect("the log opens")
}

/// A map of declared names only: the shape whose dynamic half is empty.
fn declared_only(level: u32, name: &str) -> Dict {
    let mut map = Dict::new();
    map.insert("level".to_string(), Variant::Uint(level as u64));
    map.insert("name".to_string(), Variant::Str(name.to_string()));
    map
}

fn open_field(name: &str, value: &str) -> Dict {
    let mut map = Dict::new();
    map.insert(name.to_string(), Variant::Str(value.to_string()));
    map
}

/// Every `(okm_op, okm_slot)` pair in one change file, in file order.
fn ops_of(file: &std::path::Path) -> Vec<(String, Option<u16>)> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(std::fs::File::open(file).expect("open"))
        .expect("reader")
        .build()
        .expect("build");
    let mut out = Vec::new();
    for batch in reader {
        let batch = batch.expect("batch");
        let ops = batch
            .column_by_name("okm_op")
            .expect("a change file carries ops")
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("an op column");
        let slots = batch
            .column_by_name("okm_slot")
            .and_then(|c| c.as_any().downcast_ref::<UInt16Array>());
        for row in 0..batch.num_rows() {
            let slot = match slots {
                Some(slot) if !slot.is_null(row) => Some(slot.value(row)),
                _ => None,
            };
            out.push((ops.value(row).to_string(), slot));
        }
    }
    out
}

/// The table directory a drained file belongs to.
fn table_of(file: &std::path::Path) -> std::path::PathBuf {
    file.parent()
        .expect("data/")
        .parent()
        .expect("the table directory")
        .to_path_buf()
}

/// A change file built by hand, with the shape of an export written before `okm_slot` existed:
/// the slot column is absent, so every removal can only mean the whole row. Nothing may change
/// for that table.
#[test]
fn a_table_without_a_slot_column_reads_a_removal_as_the_whole_row() {
    use arrow::array::RecordBatch;
    use arrow::datatypes::{DataType, Field, Schema};

    let dir = tempfile::tempdir().expect("lake");
    let lake = LocalFs::new(dir.path());
    let table = "old";
    let keys = vec!["id".to_string()];

    let schema = std::sync::Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("okm_op", DataType::Utf8, false),
        Field::new("okm_seq", DataType::UInt32, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            std::sync::Arc::new(Int64Array::from(vec![1i64, 1])),
            std::sync::Arc::new(StringArray::from(vec!["put", "del"])),
            std::sync::Arc::new(arrow::array::UInt32Array::from(vec![0u32, 1])),
        ],
    )
    .expect("a batch");
    let bytes = okm_lake::snapshot::parquet_io::batch_bytes(&batch).expect("bytes");
    lake.put(&format!("{table}/data/old.parquet"), &bytes)
        .expect("a file");
    okm_lake::delta::commit_files(
        &lake,
        table,
        &[okm_lake::delta::Addition::plain(
            "data/old.parquet".to_string(),
            bytes.len() as u64,
        )],
        &keys,
    )
    .expect("a commit");

    let state = read::current_state(&lake, table).expect("the table reads");
    assert_eq!(
        state.num_rows(),
        0,
        "no slot column: a removal can only mean the whole row"
    );
}
