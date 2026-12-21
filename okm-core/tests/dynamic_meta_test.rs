//! Table meta on the dynamic side (ADR-0043): a runtime-declared table writes the
//! SAME `[ns][0x0F]` row the typed path writes.
//!
//! The point of the lock is the shared format, not a second implementation: the row
//! carries the caller's names and the declaration's face fingerprint, computed the
//! same way on both sides, so a store stamped by the derive satisfies
//! `DynamicCollection::ensure_layout` and the reverse.
//!
//! The payload's GENERATION is deliberately not in this row (ADR-0042 as amended):
//! it is the segment header's statement, checked where a log is opened, because a
//! row that must be decoded before it can be trusted cannot vouch for its own bytes.
//!
//! Locks: byte equality across both modes, a caller name beside the fingerprint, and
//! the entry's exclusion from dynamic scans.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::model::dynamic_collection::DynamicCollection;
use okm_core::schema::CollectionSchema;
use okm_core::{Document, DocumentEncode, KeyEncode, VirtualStorage, meta};
use okm_value::{Dict, Variant as Value};

use okm_core::testing::TestStore;
/// ns 92 = `[0x00, 0x5C]` — the hex locks below spell it out.
#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct MetaKey {
    pub id: u32,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(MetaKey)]
#[ok_ns(92)]
#[ok_layout(version = 3)]
#[ok_name("dynamic_meta_probe")]
pub struct MetaRow {
    pub label: String,
}

/// The table's ADDRESS (ns with the layout generation's bit, ADR-0075 §2), which is where
/// both modes write the stamp.
fn header() -> Vec<u8> {
    <MetaRow as okm_core::Document>::NS_PREFIX.to_vec()
}

fn dynamic<S: VirtualStorage>(store: S) -> DynamicCollection<S> {
    DynamicCollection::new(
        store,
        92,
        CollectionSchema::of::<MetaKey, MetaRow>(),
        Vec::new(),
    )
}

fn document(label: &str) -> Dict {
    let mut m = Dict::new();
    m.insert("label".into(), Value::Str(label.into()));
    m
}

#[test]
fn the_dynamic_stamp_is_the_row_the_typed_path_writes() {
    let typed_store = TestStore::default();
    let typed = <MetaRow as Document>::open(typed_store.clone()).unwrap();
    let typed_meta = typed.ensure_layout().unwrap();
    assert!(
        typed_meta.faces().is_some(),
        "one name, written by the declaration itself"
    );

    let dynamic_store = TestStore::default();
    let table = dynamic(dynamic_store.clone());
    let dynamic_meta = table.ensure_layout().unwrap();

    assert_eq!(dynamic_meta.get(meta::SCHEMA), typed_meta.get(meta::SCHEMA));
    assert_eq!(dynamic_meta.faces(), typed_meta.faces());
    assert_eq!(dynamic_meta.table_name(), typed_meta.table_name());
    assert!(dynamic_meta.get("acc_schema").is_some());
    let key = meta::meta_key(&header());
    // `[ns 2B][0x1F]`, no suffix — the ns's high byte carries the generation's parity.
    assert_eq!(key, vec![0x80, 0x5C, 0x1F], "`[ns 2B][0x1F]`, no suffix");
    assert!(dynamic_store.get(&key).unwrap().is_some());
}

#[test]
fn either_mode_answers_the_other_modes_stamp() {
    let store = TestStore::default();
    dynamic(store.clone()).ensure_layout().unwrap();
    let typed = <MetaRow as Document>::open(store.clone()).unwrap();
    assert_eq!(
        typed.ensure_layout().unwrap().faces(),
        Some(MetaRow::FACES),
        "the fingerprint the dynamic side computed is the declaration's own"
    );

    let store = TestStore::default();
    let typed = <MetaRow as Document>::open(store.clone()).unwrap();
    typed.ensure_layout().unwrap();
    assert_eq!(
        dynamic(store.clone()).ensure_layout().unwrap().faces(),
        Some(MetaRow::FACES)
    );
}

#[test]
fn a_caller_name_rides_beside_the_fingerprint() {
    let store = TestStore::default();
    let table = dynamic(store.clone());

    // The first-touch verb writes the fingerprint on a store that has no row.
    let stamped = table.ensure_layout().unwrap();
    assert_eq!(stamped.faces(), Some(MetaRow::FACES));

    // `set_meta` then adds the caller's name BESIDE it, next to the two names the
    // runtime owns (the fingerprint and the table's own name).
    let after = table.set_meta("build", b"20261030".to_vec()).unwrap();
    assert_eq!(after.get("build"), Some(&b"20261030"[..]));
    assert_eq!(after.faces(), Some(MetaRow::FACES));
    assert_eq!(table.meta().unwrap(), Some(after.clone()));
}

#[test]
fn a_second_name_at_one_ns_is_refused() {
    // Two runtime declarations of ns 92 with DIFFERENT names: the store, not the
    // compiler, is where they meet (a derive sees one module; a host declares these
    // at runtime, so nothing sees them together at all).
    let store = TestStore::default();
    let first = DynamicCollection::new(
        store.clone(),
        92,
        CollectionSchema::of::<MetaKey, MetaRow>(),
        Vec::new(),
    );
    first.ensure_layout().unwrap();

    let mut renamed = CollectionSchema::of::<MetaKey, MetaRow>();
    renamed.name = "another_table".into();
    let second = DynamicCollection::new(store.clone(), 92, renamed, Vec::new());

    let err = second.ensure_layout().unwrap_err();
    assert!(
        err.contains("already claimed by table `dynamic_meta_probe`")
            && err.contains("another_table")
            && err.contains("ns 92"),
        "the message names the ns and both tables: {err}"
    );

    // The refused declaration left the row as the first one stamped it.
    assert_eq!(
        first.meta().unwrap().unwrap().table_name(),
        Some("dynamic_meta_probe")
    );
}

#[test]
fn the_meta_entry_never_surfaces_in_a_dynamic_scan() {
    let store = TestStore::default();
    let table = dynamic(store.clone());
    table.ensure_layout().unwrap();

    let pkey = MetaKey { id: 7 }.encode();
    table.put(&pkey, &document("row")).unwrap();

    assert_eq!(table.scan_document_keys().unwrap(), vec![pkey.clone()]);
    assert_eq!(table.fetch(&pkey).unwrap().unwrap(), document("row"));
}

#[test]
fn an_unnamed_declaration_still_describes_its_store() {
    // A host declares its schema at runtime and gives the table no `#[ok_name]`: there is no
    // name to claim, and the DECLARATION still has to be recorded — `open` reads that value
    // and nothing else (ADR-0074 §2, §5). The export path hits this most: a schema built from
    // a Rust declaration's JSON carries whatever name that declaration had, often none.
    let store = TestStore::default();
    let mut anonymous = CollectionSchema::of::<MetaKey, MetaRow>();
    anonymous.name = String::new();
    let table = DynamicCollection::new(store.clone(), 92, anonymous.clone(), Vec::new());

    let stamped = table.ensure_layout().unwrap();
    assert_eq!(
        stamped.get(meta::SCHEMA),
        Some(anonymous.encode().as_slice()),
        "the declaration is in the row, name or no name"
    );
    assert_eq!(
        stamped.table_name(),
        None,
        "and no name was claimed on its behalf"
    );

    let pkey = MetaKey { id: 3 }.encode();
    table.put(&pkey, &document("row")).unwrap();

    // A reader with no compiled declaration: the store is what it has.
    let opened = DynamicCollection::<TestStore>::open(store.clone(), 92).unwrap();
    assert_eq!(
        opened.meta().unwrap().unwrap().get(meta::SCHEMA),
        Some(anonymous.encode().as_slice()),
        "the opened handle reads the same declaration"
    );
    assert_eq!(
        opened.fetch(&pkey).unwrap().unwrap(),
        document("row"),
        "it reads what the writer put"
    );
}

#[test]
fn a_different_shape_at_one_ns_is_refused_and_named() {
    let store = TestStore::default();
    let mut anonymous = CollectionSchema::of::<MetaKey, MetaRow>();
    anonymous.name = String::new();
    DynamicCollection::new(store.clone(), 92, anonymous.clone(), Vec::new())
        .ensure_layout()
        .unwrap();

    // Same ns, one field fewer: the store's declaration and this one disagree about the
    // BYTES, which is the one thing attach refuses (ADR-0074 §4). One difference, named —
    // "the bytes differ" is true and useless at the hour it gets read.
    let mut narrowed = anonymous.clone();
    narrowed.cold_fields.pop();
    let second = DynamicCollection::new(store.clone(), 92, narrowed, Vec::new());
    let err = second.ensure_layout().unwrap_err();
    assert!(
        err.contains("ns 92") && err.contains("disagree") && err.contains("field"),
        "the message names the ns, the refusal and the difference: {err}"
    );
}
