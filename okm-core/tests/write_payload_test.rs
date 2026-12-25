//! One write verb, and the payload type chooses the path (ADR-0035 as amended).
//!
//! `Collection::put` used to be three verbs — `put(&R)` for a typed row,
//! `merge(&map)` for a partial document, `replace(&map)` for a whole one — so a
//! caller had to translate its data into a verb name first. The three face
//! lifecycles never followed from the names anyway: they follow from the
//! payload. These tests pin that mapping, one payload shape at a time:
//!
//! - `&R` writes the row and its faces and does NOT sweep the previous values'
//!   entries (the fresh-row fast path; `purge` and `save_with_prev_into` are the
//!   verbs that clean).
//! - `&Variant::Map(map)` merges: a declared name is a row read-modify-write
//!   whose superseded face is removed, every other name overwrites just itself,
//!   and names the map omits are untouched.
//! - `(&Variant::Map(map),)` replaces: the map IS the document, so a name it
//!   omits is gone.
//! - A scalar or array payload is refused before anything reaches the store.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]
#![allow(dead_code)]

use okm_value::{Dict, Variant};

use okm_core::testing::TestStore;
use okm_core::{Collection, Document, DocumentEncode, KeyEncode};

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct DocKey {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(DocKey)]
#[ok_index(by_owner { fields(owner) })]
#[ok_ns(69)]
pub struct Doc {
    pub owner: u64,
    pub tag: String,
}

use __OkmIndex_Doc_by_owner as Doc_ByOwner;

fn table() -> Collection<TestStore, DocKey, Doc> {
    <Doc as Document>::open(TestStore::default()).unwrap()
}

fn map(pairs: &[(&str, Variant)]) -> Dict {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_string(), value.clone()))
        .collect()
}

/// How many entries the `by_owner` face holds for `owner`.
fn faces(t: &Collection<TestStore, DocKey, Doc>, owner: u64) -> usize {
    t.scan::<Doc_ByOwner>(&owner.to_be_bytes())
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap()
        .len()
}

/// The whole document as a map, or the empty one for `None` — a missing
/// document and an empty one answer the same question here. The composition
/// is the two primitives: a point read answers parts, the row converts to a
/// value, values merge.
fn doc_map(t: &Collection<TestStore, DocKey, Doc>, k: &DocKey) -> Dict {
    t.fetch(k).unwrap().unwrap_or_default()
}

#[test]
fn a_typed_payload_writes_the_row_and_its_faces_and_sweeps_nothing() {
    let t = table();
    let k = DocKey { id: 1 };
    t.put(
        &k,
        &Doc {
            owner: 1,
            tag: "a".into(),
        },
    )
    .unwrap();

    assert_eq!(faces(&t, 1), 1, "the face was written from the row");
    assert_eq!(t.get_row(&k).unwrap().unwrap().owner, 1);

    // The struct door's documented contract: a changed indexed value leaves the
    // old entry dangling. `put` is the one write that does not read the row
    // first, so it is the one that cannot sweep — this is the `&R` arm's
    // lifecycle, not an accident of the new spelling.
    t.put(
        &k,
        &Doc {
            owner: 2,
            tag: "b".into(),
        },
    )
    .unwrap();

    assert_eq!(t.get_row(&k).unwrap().unwrap().owner, 2);
    assert_eq!(faces(&t, 2), 1, "the new value's face is here");
    assert_eq!(
        faces(&t, 1),
        1,
        "the superseded face is left in place — no read, no sweep"
    );
}

