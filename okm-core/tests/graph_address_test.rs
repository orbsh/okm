//! A node reference is an ADDRESS, and a graph says so out loud (ADR-0075 §2).
//!
//! `#[ok_ns(0x40)]` declares the TABLE — the identity, which never moves. Its rows live at the
//! table's ADDRESS: the parity of `LAYOUT_VERSION` rides in the high bit of the ns's first
//! byte, so a default declaration (version 1) puts `Person` at `0x8040`. The two ranges are
//! disjoint on purpose: a generation bump opens a new range beside the old one.
//!
//! A caller holding only the identity has named a range nothing was written to. The graph used
//! to answer "no edges" for it, which is what it answers for a node that has none — the same
//! silence for "you asked in the wrong space" and "there is nothing there". These tests pin the
//! difference: the write refuses, and so does the read.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::testing::TestStore;
use okm_core::{
    Decl, Document, DocumentEncode, EdgeHead, Fragment, Graph, GraphEncode, KeyEncode, NodeRef,
};

// ---- the two member tables, at their own ns values ----

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct PersonId {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug, Default)]
#[ok_ref(PersonId)]
#[ok_ns(0x40)]
pub struct Person {
    pub seen: u64,
}

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct OrgId {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug, Default)]
#[ok_ref(OrgId)]
#[ok_ns(0x41)]
pub struct Org {
    pub seen: u64,
}

#[derive(Clone, Default, GraphEncode)]
#[ok_ns(0x0193)]
#[ok_nodes(Person, Org)]
pub struct Employment {
    pub weight: u64,
}

/// The declared way to name a node: the table's own header bytes, generation bit included.
fn person(id: u64) -> NodeRef {
    NodeRef::new(Person::NS_PREFIX, &PersonId { id }.encode())
}

fn org(id: u64) -> NodeRef {
    NodeRef::new(Org::NS_PREFIX, &OrgId { id }.encode())
}

/// What a script writes when it says `(list 64 …)`: the IDENTITY, because that is the number
/// the declaration names and the only one that does not move with the layout.
fn person_identity(id: u64) -> NodeRef {
    NodeRef::new(&0x40u16.to_be_bytes(), &PersonId { id }.encode())
}

fn edge(src: NodeRef, dst: NodeRef) -> Decl<Employment> {
    Decl::edge(EdgeHead {
        src,
        dst,
        predicate: "works_at".to_string(),
    })
}

#[test]
fn the_declaration_puts_the_rows_at_the_address_not_the_identity() {
    assert_eq!(
        Person::NS_PREFIX,
        &[0x80, 0x40],
        "a default declaration's address carries the generation bit"
    );
    assert_eq!(
        person(1).ns_id(),
        0x8040,
        "the endpoint helper names the address"
    );
    assert_eq!(
        person_identity(1).ns_id(),
        0x0040,
        "the script names the identity"
    );
}

#[test]
fn the_write_refuses_an_identity_where_an_address_belongs() {
    let mut g: Graph<_, Employment> = Graph::open(TestStore::ephemeral()).unwrap();

    let err = g
        .incorporate(Fragment::new(vec![edge(person_identity(1), org(1))]))
        .expect_err("an identity is not where rows live");
    let text = err.to_string();
    assert!(
        text.contains("0x0040") && text.contains("0x8040"),
        "the refusal names the identity it was given and the address the table declares: {text}"
    );

    // Nothing was written under either name: the refusal happens before the fragment lands.
    assert!(
        g.out_edges(&person(1)).unwrap().is_empty(),
        "a refused fragment leaves no edge behind"
    );
}

#[test]
fn the_eager_read_refuses_the_same_reference() {
    let mut g: Graph<_, Employment> = Graph::open(TestStore::ephemeral()).unwrap();
    g.incorporate(Fragment::new(vec![edge(person(1), org(1))]))
        .expect("the address writes");

    assert_eq!(
        g.out_edges(&person(1)).unwrap().len(),
        1,
        "the address finds the edge that was written under it"
    );
    assert!(
        g.out_edges(&person_identity(1)).is_err(),
        "the identity does not answer \"no edges\" — it is the wrong space, and that is an error"
    );
}

/// A boundary that holds declarations resolves an identity instead of guessing.
///
/// The three answers are the whole rule: one claim is that table's address, two claims are two
/// live generations and the caller has to be exact, and no claim leaves the ns alone because
/// nothing registered knows where its rows are. An address is never re-resolved.
#[test]
fn a_boundary_resolves_an_identity_through_the_declarations_it_holds() {
    use okm_core::model::table_plan::resolve_identity;

    let one = [("Person".to_string(), 0x8040u16)];
    assert_eq!(resolve_identity(0x0040, &one).unwrap(), 0x8040);
    // An address passes through untouched, even when a declaration claims its identity.
    assert_eq!(resolve_identity(0x8040, &one).unwrap(), 0x8040);
    // Nothing claims it: the caller's ns is already the only answer there is.
    assert_eq!(resolve_identity(0x0055, &one).unwrap(), 0x0055);

    let two = [
        ("Person v1".to_string(), 0x8040u16),
        ("Person v2".to_string(), 0x0040u16),
    ];
    let text = resolve_identity(0x0040, &two).expect_err("two generations cannot be guessed");
    assert!(
        text.contains("0x8040") && text.contains("0x0040") && text.contains("Person v1"),
        "the refusal names every claim: {text}"
    );
}
