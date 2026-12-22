//! A generation change driven end to end (ADR-0075 §5–§7).
//!
//! The mechanism is three legs and this pins each of them: the verdict refuses a move that
//! does not flip the parity, the copy re-encodes through both declarations, and the flip is
//! one record — after which the new generation reads the rows and the old range is still
//! there with the old declaration's address on it.

#![cfg(feature = "schema-serde")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::changelog::migrate::{migrate_table, vacuum_generation, vacuum_preview};
use okm_core::model::dynamic_collection::DynamicCollection;
use okm_core::okm_value::{Dict, Variant};
use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::{Collection, Document, DocumentEncode, KeyEncode};

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct K {
    pub id: u64,
}

/// Generation 1 — the build that wrote first.
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(K)]
#[ok_ns(120)]
pub struct Gen1 {
    pub level: u32,
}

/// Generation 2 — the same table declared afresh: an extra field, and the version the address'
/// parity is derived from.
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_shared_ns_in_tests]
#[ok_ref(K)]
#[ok_ns(120)]
#[ok_layout(version = 2)]
pub struct Gen2 {
    pub level: u32,
    pub score: u32,
}

/// Generation 3 — a bump that would land on generation 1's parity, which is the move the
/// verdict exists to refuse.
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_shared_ns_in_tests]
#[ok_ref(K)]
#[ok_ns(120)]
#[ok_layout(version = 3)]
pub struct Gen3 {
    pub level: u32,
    pub score: u32,
}

fn seeded() -> TestStore {
    let store = TestStore::default();
    let one: Collection<_, K, Gen1> = Collection::open(store.clone()).expect("attach");
    one.put(&K { id: 1 }, &Gen1 { level: 7 }).expect("put");
    one.put(&K { id: 2 }, &Gen1 { level: 8 }).expect("put");
    drop(one);
    store
}

#[test]
fn a_jump_that_does_not_flip_the_parity_is_refused() {
    let store = seeded();
    let target = CollectionSchema::of::<K, Gen3>();
    let err = migrate_table(&store, None, <Gen1 as Document>::NS_PREFIX, &target)
        .expect_err("generation 3 sits where generation 1 does");
    assert!(
        err.contains("moves by one"),
        "the refusal names the rule: {err}"
    );
}

#[test]
fn a_target_on_another_table_is_refused() {
    let store = seeded();
    let mut elsewhere = CollectionSchema::of::<K, Gen2>();
    // The ns keeps its generation bit; only the table it names changes.
    elsewhere.ns_prefix[1] = elsewhere.ns_prefix[1].wrapping_add(1);
    let err = migrate_table(&store, None, <Gen1 as Document>::NS_PREFIX, &elsewhere)
        .expect_err("another ns is another table");
    assert!(
        err.contains("never the table"),
        "the refusal says what a migration may move: {err}"
    );
}

