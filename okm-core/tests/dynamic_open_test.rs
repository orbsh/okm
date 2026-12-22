//! A dynamic reader opens from the store (ADR-0074 §5).
//!
//! The declaration the typed path puts in the meta row is the whole view a dynamic reader
//! needs: field positions, widths, key length, the ns pair. `DynamicCollection::open` reads it
//! there instead of asking the caller to carry a copy — and refuses the row that does not
//! describe the ns it was found at.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::model::dynamic_collection::DynamicCollection;
use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::{Collection, DocumentEncode, KeyEncode};

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct K {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(K)]
#[ok_ns(76)]
#[ok_name("opened_rows")]
pub struct R {
    pub level: u32,
    pub name: String,
}

/// A store that never described the table has no declaration to open, and the refusal says
/// what to do about it.
#[test]
fn a_store_with_no_row_is_refused() {
    let store = TestStore::default();
    let refused = match DynamicCollection::<TestStore>::open(store, 76) {
        Ok(_) => panic!("a store that described nothing must not open"),
        Err(e) => e,
    };
    assert!(refused.contains("no meta row"), "{refused}");
    assert!(refused.contains("attach it first"), "{refused}");
}

/// The ns and the declaration travel as a pair: a row whose schema names another ns is a
/// refusal, not an override (ADR-0017 §4).
#[test]
fn a_row_that_describes_another_ns_is_refused() {
    let store = TestStore::default();
    let declared = DynamicCollection::new(
        store.clone(),
        76,
        CollectionSchema::of::<K, R>(),
        Vec::new(),
    );
    declared
        .ensure_layout()
        .expect("the row is written at ns 76");

    // The pair is not something a caller can now mismatch — `new` takes the address from the
    // schema — so the disagreement this refusal guards is a row on disk whose schema names a
    // different table than the address it sits at.
    let address = <R as okm_core::Document>::NS_PREFIX;
    let mut row = okm_core::model::meta::read(&store, address)
        .expect("read")
        .expect("the row");
    let mut lying = CollectionSchema::of::<K, R>();
    lying.ns_prefix = vec![0x80, 0x4d];
    row.set(okm_core::model::meta::SCHEMA, lying.encode());
    okm_core::model::meta::write(&store, address, &row).expect("rewrite");

    let refused = match DynamicCollection::<TestStore>::open(store, 76) {
        Ok(_) => panic!("a row that describes another ns must not open"),
        Err(e) => e,
    };
    assert!(
        refused.contains("004d"),
        "the refusal names the ns it found: {refused}"
    );
    assert!(refused.contains("pair disagrees"), "{refused}");
}

/// A handle the caller declared carries no compiled route: it carries the access methods the
/// store never saw, so the shape is the caller's to know.
#[test]
fn a_declared_handle_has_no_compiled_route() {
    let store = TestStore::default();
    let declared = DynamicCollection::new(store, 76, CollectionSchema::of::<K, R>(), Vec::new());
    assert!(declared.plan().is_none());
}
