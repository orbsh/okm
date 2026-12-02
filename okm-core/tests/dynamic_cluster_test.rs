//! Clusters on the DYNAMIC form (ADR-0066 + ADR-0017 §4) over the real engine
//! matrix: the four faces at the layout the ADR states, one `incorporate` verb,
//! one `retract` verb, and the two rules a delete follows.
//!
//! Every assertion is about BYTES or about an answer a read verb gives — no mock
//! store, no parallel implementation of the layout. Keys are built by hand in the
//! helper below on purpose: the test states the layout the ADR states, so a drift
//! in `model/dynamic_cluster.rs` fails here instead of agreeing with itself.
//!
//! The seven claims:
//!
//! 1. Every row kind round-trips at the ADR's layout, nested clusters included.
//! 2. Membership is idempotent: a double add is one row, byte for byte.
//! 3. A node's delete takes every edge that names it.
//! 4. An edge's delete leaves both endpoints (and their other edges) alone.
//! 5. `member_of` answers before and after a retract — the derived face follows.
//! 6. The derived faces rebuild from `0x0A`/`0x0B` alone to the bytes the write
//!    path produced.
//! 7. A traversal is lazy: `find` reads a few entries of a 50-entry face, the
//!    predicate pushdown reads the predicate's own entries, and the stream is
//!    `Seekable`, so `okm-query`'s `intersect_seek` applies unchanged.
//! 8. Allocation reads ONE point per kind: a high water at the row prefix with a
//!    zero-length suffix, written in the same batch as the ids it hands out, and
//!    never a reissue when the cursor is missing.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use okm_core::engine::storage::{ExternalScan, ScanIter};
use okm_core::error::Result as CoreResult;
use okm_core::model::cluster::intern_kind;
use okm_core::model::dynamic_cluster::{Cluster, Decl, DynFragment, Kind};
use okm_core::model::dynamic_graph::{DynEdge, DynGraph};
use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::{
    DocumentEncode, EdgeKey, EdgeStep, GraphEncode, HandleKey, KeyEncode, NodeRef, Seekable,
    VirtualStorage, write_slot,
};
use okm_core::{EdgeSet, NodeSet};
use okm_query::intersect_seek;
use okm_value::{Dict, Variant};

const NS: u16 = 0x0190; // 400 — the same ns the byte-equality suite uses

/// The graph's ADDRESS: its ns bytes with the layout generation's parity in the high bit
/// (ADR-0075 §2). Every raw-byte check here asks for the header this way, so a generation bump
/// moves the address and the check moves with it.
fn ns_bytes() -> [u8; 2] {
    let prefix = <WorksAt as okm_core::Document>::NS_PREFIX;
    [prefix[0], prefix[1]]
}

// The CALLER's vocabulary, defined here because a test is a caller: a kind is a
// WORD the store interns, and okm assigns it no meaning. The words are the only
// input; the ids are what the vocabulary answers.
const COMMUNITY: &str = "community";
const EVENT: &str = "event";
const SCOPE: &str = "scope";

/// A word -> the id the vocabulary holds for it (interning is idempotent, so this
/// is the same id a write will land on).
fn kid(store: &TestStore, label: &str) -> Kind {
    intern_kind(store, &ns_bytes(), label).expect("kind")
}

fn node(ns: u16, key: u64) -> NodeRef {
    NodeRef::new(&ns.to_be_bytes(), &key.to_be_bytes())
}

/// The member tables' ADDRESSES: `#[ok_ns(0x10)]` with `#[ok_layout(version = 1)]` puts the rows
/// at 0x8010 (ADR-0075 §2), and a node reference names where the rows are.
fn person(id: u64) -> NodeRef {
    node(0x8010, id)
}

fn org(id: u64) -> NodeRef {
    node(0x8011, id)
}

fn attrs(pairs: &[(&str, Variant)]) -> Dict {
    let mut map = Dict::new();
    for (name, value) in pairs {
        map.insert((*name).to_string(), value.clone());
    }
    map
}

fn edge(src: NodeRef, dst: NodeRef, predicate: &str) -> DynEdge {
    DynEdge {
        src,
        dst,
        predicate: predicate.into(),
        attrs: Dict::new(),
    }
}

fn edge_with(src: NodeRef, dst: NodeRef, predicate: &str, attrs: Dict) -> DynEdge {
    DynEdge {
        src,
        dst,
        predicate: predicate.into(),
        attrs,
    }
}

// ---- the node collections the member set names (tables, by type) ----

#[derive(Clone, Default, KeyEncode)]
pub struct PersonId {
    pub id: u64,
}

#[derive(Clone, Default, DocumentEncode)]
#[ok_ns(0x10)]
#[ok_ref(PersonId)]
pub struct Person {}

#[derive(Clone, Default, KeyEncode)]
pub struct OrgId {
    pub id: u64,
}

#[derive(Clone, Default, DocumentEncode)]
#[ok_ns(0x11)]
#[ok_ref(OrgId)]
pub struct Org {}

/// The graph declaration the dynamic handle is assembled from (ns + member
/// set). The dynamic form declares no payload type — that is the point — so the
/// declaration's only content is its ns and its members.
#[derive(Clone, Default, GraphEncode)]
#[ok_ns(400)]
#[ok_nodes(Person, Org)]
pub struct WorksAt {}

fn schema() -> CollectionSchema {
    CollectionSchema::of_graph::<WorksAt>()
}

fn graph(store: &TestStore) -> DynGraph<TestStore> {
    DynGraph::new(store.clone(), NS, schema())
}

// ---- the layout, spelled out by hand ----

/// `[ns 2B][slot][kind][cluster_id][tail…]` — the face address the ADR states.
fn row_key(kind: Kind, slot: u8, cluster_id: u64, tail: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(3 + 1 + 8 + tail.len());
    k.extend_from_slice(&ns_bytes());
    k.push(slot);
    k.extend_from_slice(&kind.0.to_be_bytes());
    k.extend_from_slice(&cluster_id.to_be_bytes());
    k.extend_from_slice(tail);
    k
}

/// The cluster row's key: `[ns][0x0A][kind][cluster_id]`, one segment shorter
/// than its members'.
fn cluster_face(kind: Kind, cluster_id: u64, tail: &[u8]) -> Vec<u8> {
    row_key(kind, 0x0C, cluster_id, tail)
}

/// The stored row identity of a caller's tuple — the registry read twice, which
/// is what the member and derived faces are actually keyed by (ADR-0067). The
/// test spells it out so a drift in the graph's row layout fails here instead of
/// agreeing with itself.
fn row_of(store: &TestStore, edge: &EdgeKey) -> HandleKey {
    let registry = okm_core::Handles::new(store, ns_bytes());
    let src = registry
        .handle_of(&edge.src)
        .expect("registry")
        .expect("a written edge's source was issued a handle");
    let dst = registry
        .handle_of(&edge.dst)
        .expect("registry")
        .expect("a written edge's destination was issued a handle");
    HandleKey::new(src, edge.predicate, dst)
}

/// `[ns 2B][0x0F][src_h][pred][dst_h][kind][cluster_id]` — the derived reverse
/// index, keyed by the edge's stored handle row (eighteen bytes, whatever width
/// the node tables' keys are).
fn edge_cluster_face(row: &HandleKey, kind: Kind, cluster_id: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(3 + HandleKey::WIDTH + 1 + 8);
    k.extend_from_slice(&ns_bytes());
    k.push(0x0F);
    row.write(&mut k);
    k.extend_from_slice(&kind.id().to_be_bytes());
    k.extend_from_slice(&cluster_id.to_be_bytes());
    k
}

/// Every `(key, value)` under one fixed face of the graph's ns.
fn face(store: &TestStore, slot: u8) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut prefix = ns_bytes().to_vec();
    prefix.push(slot);
    let end = okm_core::engine::storage::prefix_end(&prefix);
    store
        .scan_range(&prefix, end.as_deref())
        .map(|item| item.expect("engine read"))
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Every row kind, at the layout the ADR states
// ---------------------------------------------------------------------------

#[test]
fn every_cluster_face_round_trips_at_the_adr_layout() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut fragment = DynFragment::new([
            Decl::edge(edge_with(
                person(1),
                org(9),
                "works_at",
                attrs(&[("since", Variant::U64(2020))]),
            )),
            Decl::edge(edge(person(2), org(9), "works_at")),
        ]);
        fragment.cluster(Cluster::edges(
            "community",
            attrs(&[("label", Variant::Str("acme".into()))]),
        ));
        let report = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: commit: {e}"));

        assert_eq!(report.edges.len(), 2, "{engine}: one edge per edge decl");
        assert_eq!(
            report.edge_sets.len() + report.node_sets.len(),
            1,
            "{engine}: one id per cluster"
        );
        let id = report.edge_sets[0].id;
        assert_eq!(id, 1, "{engine}: ids start at 1 — 0 is \"no parent\"");

        // 0x0A — `[parent u64 BE][dynamic payload]`, and NOTHING longer lives
        // under it: the members sit on a face of their own.
        let row = store
            .get(&cluster_face(kid(&store, COMMUNITY), id, &[]))
            .expect("read")
            .unwrap_or_else(|| panic!("{engine}: cluster row"));
        assert_eq!(&row[..8], &0u64.to_be_bytes(), "{engine}: root head");
        assert_eq!(
            store
                .get(&cluster_face(kid(&store, COMMUNITY), id, &[0x00]))
                .expect("read"),
            None,
            "{engine}: the cluster row is the only row of its face"
        );
        let stored = g
            .lookup(kid(&store, COMMUNITY), id)
            .expect("lookup")
            .expect("row");
        assert_eq!(stored.parent, 0, "{engine}: no parent");
        assert_eq!(
            stored.payload.get("label"),
            Some(&Variant::Str("acme".to_string())),
            "{engine}: the Dict payload round-trips through the field vocabulary"
        );
        assert_eq!(
            g.edge_count(kid(&store, COMMUNITY), id).expect("count"),
            2,
            "{engine}: member count stamped in the row"
        );

        // 0x0B — one empty-valued row per member edge, in row order: the
        // cluster prefix then the edge's handle row `[src_h 8][pred 2][dst_h 8]`
        // (ADR-0067), never the tuple's variable-width references.
        assert_eq!(
            g.edge_members(kid(&store, COMMUNITY), id).expect("members"),
            report.edges,
            "{engine}: one scan of 0x0B"
        );
        for edge in &report.edges {
            let spelled = row_of(&store, edge);
            assert_eq!(
                spelled.wire().len(),
                HandleKey::WIDTH,
                "{engine}: a member row's tail is the fixed-width handle row"
            );
            assert_eq!(
                store
                    .get(&row_key(kid(&store, COMMUNITY), 0x0D, id, &spelled.wire()))
                    .expect("read"),
                Some(Vec::new()),
                "{engine}: a member row carries no value — the edge does"
            );
        }

        // 0x0D — the same membership the other way round, one row per member.
        for edge in &report.edges {
            assert_eq!(
                store
                    .get(&edge_cluster_face(
                        &row_of(&store, edge),
                        kid(&store, COMMUNITY),
                        id
                    ))
                    .expect("read"),
                Some(Vec::new()),
                "{engine}: the derived edge → cluster row"
            );
        }
        assert_eq!(
            face(&store, 0x0F).len(),
            2,
            "{engine}: one derived row per member row"
        );
        // 0x0C is the child index — no parent, so no child row.
        assert!(
            face(&store, 0x0E).is_empty(),
            "{engine}: no parent, no child"
        );

        // Nesting rides the row's own head: a second cluster `.under(id)`.
        let mut fragment = DynFragment::new([
            Decl::edge(edge(person(3), org(3), "works_at")),
            Decl::edge(edge(person(4), org(4), "works_at")),
        ]);
        fragment.cluster(Cluster::edges("community", Dict::new()).under(id));
        let child = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: child: {e}"))
            .edge_sets[0]
            .id;

        assert_eq!(
            g.children(kid(&store, COMMUNITY), id).expect("children"),
            vec![child],
            "{engine}: one scan of 0x0C"
        );
        assert_eq!(
            g.parent(kid(&store, COMMUNITY), child).expect("parent"),
            id,
            "{engine}: the head is the parent, one point read"
        );
        assert_eq!(
            g.clusters(kid(&store, COMMUNITY)).expect("clusters"),
            vec![id, child],
            "{engine}: one scan of 0x0A, ids only"
        );
        assert_eq!(face(&store, 0x0E).len(), 1, "{engine}: one child row");
    }
}

// ---------------------------------------------------------------------------
// 2. Idempotent membership
// ---------------------------------------------------------------------------

#[test]
fn a_double_add_is_one_row_and_leaves_the_attributes_standing() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut fragment = DynFragment::new([
            Decl::edge(edge_with(
                person(1),
                org(1),
                "works_at",
                attrs(&[("since", Variant::U64(2020))]),
            )),
            Decl::edge(edge(person(2), org(2), "works_at")),
        ]);
        fragment.cluster(Cluster::edges(
            "community",
            attrs(&[("label", Variant::Str("a".to_string()))]),
        ));
        let first = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: commit: {e}"));
        let id = first.edge_sets[0].id;
        let ids = first.edges.clone();

        let members_before = face(&store, 0x0D);
        let reverse_before = face(&store, 0x0F);
        let attrs_before = face(&store, 0x01);

        // The same (src, predicate, dst) triple twice: naming an edge by its own
        // head and putting it into the cluster it is already in is one row,
        // byte-identical — an upsert, not an append.
        for round in 0..2 {
            let mut fragment = DynFragment::new([
                Decl::edge(edge(person(1), org(1), "works_at")),
                Decl::edge(edge(person(2), org(2), "works_at")),
            ]);
            fragment.cluster(Cluster::edges("community", Dict::new()).at(id));
            let again = g
                .incorporate(fragment)
                .unwrap_or_else(|e| panic!("{engine}: re-assert {round}: {e}"));
            assert_eq!(
                again.edges, ids,
                "{engine}: the same heads are answered back"
            );
            assert!(
                again.edge_sets.is_empty() && again.node_sets.is_empty(),
                "{engine}: nothing was created, so nothing was allocated"
            );
        }

        assert_eq!(
            face(&store, 0x0D),
            members_before,
            "{engine}: member rows unchanged"
        );
        assert_eq!(
            face(&store, 0x0F),
            reverse_before,
            "{engine}: the derived mirror unchanged"
        );
        assert_eq!(
            face(&store, 0x01),
            attrs_before,
            "{engine}: a re-assertion carries the stored attributes, not a rewrite"
        );
        assert_eq!(
            g.get_edge(&ids[0])
                .expect("read")
                .expect("edge")
                .attrs
                .get("since"),
            Some(&Variant::U64(2020)),
            "{engine}: the Dict payload stands"
        );
        assert_eq!(
            g.edge_count(kid(&store, COMMUNITY), id).expect("count"),
            2,
            "{engine}: the count did not double"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. A node's delete takes every edge that names it
// ---------------------------------------------------------------------------

#[test]
fn deleting_a_node_takes_every_edge_incident_to_it() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        // p1 has two edges out, one of them shared with p2 (o1); p3 is an
        // unrelated assertion, so "everything else survived" has a witness.
        let mut fragment = DynFragment::new([
            Decl::edge(edge(person(1), org(1), "works_at")),
            Decl::edge(edge(person(1), org(2), "works_at")),
            Decl::edge(edge(person(2), org(1), "works_at")),
            Decl::edge(edge(person(3), org(3), "works_at")),
        ]);
        fragment.cluster(Cluster::edges("community", Dict::new()));
        let report = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: write: {e}"));
        let id = report.edge_sets[0].id;
        let (first, second) = (report.edges[0].clone(), report.edges[1].clone());
        let shared = report.edges[2].clone();
        let unrelated = report.edges[3].clone();

        // One entry per edge on each of the four traversal faces: the byte-level
        // statement of "incident". There is no `0x00` row — an edge's payload
        // lives on `0x06`, so the tuple face holds the row itself.
        let faces = [0x06u8, 0x07, 0x08, 0x09];
        let before: Vec<usize> = faces.iter().map(|slot| face(&store, *slot).len()).collect();
        assert_eq!(
            before,
            vec![4, 4, 4, 4],
            "{engine}: one row per edge on each of the four tuple faces (0x06–0x09)"
        );
        assert!(
            face(&store, 0x00).is_empty(),
            "{engine}: an edge writes no primary row — 0x06 holds the payload"
        );

        let mut fragment = DynFragment::new([]);
        fragment.delete_node(person(1));
        let retracted = g
            .retract(fragment)
            .unwrap_or_else(|e| panic!("{engine}: retract: {e}"));

        assert_eq!(
            (retracted.nodes, retracted.edges, retracted.memberships),
            (1, 2, 2),
            "{engine}: the node, both its edges, and their two membership rows"
        );
        let after: Vec<usize> = faces.iter().map(|slot| face(&store, *slot).len()).collect();
        assert_eq!(
            after,
            vec![2, 2, 2, 2],
            "{engine}: every face lost exactly the two rows those edges wrote"
        );
        // The dynamic segment goes with the edge: four edges wrote four
        // attribute entries, and the two doomed ones left with their edges.
        assert_eq!(
            face(&store, 0x01).len(),
            2,
            "{engine}: only the surviving edges' segments are left"
        );
        assert!(
            g.get_edge(&first).expect("read").is_none()
                && g.get_edge(&second).expect("read").is_none(),
            "{engine}: no dangling edge, because the edges are gone"
        );
        assert!(
            g.get_edge(&unrelated).expect("read").is_some(),
            "{engine}: an edge that does not name the node is untouched"
        );
        assert!(
            g.out_edges(&person(1)).expect("out").is_empty(),
            "{engine}: the node has no outgoing edge left"
        );
        assert_eq!(
            g.in_edges(&org(1)).expect("in"),
            vec![shared.clone()],
            "{engine}: the other edge into o1 stays"
        );
        assert_eq!(
            g.edge_members(kid(&store, COMMUNITY), id).expect("members"),
            vec![shared, unrelated],
            "{engine}: the cluster kept the members that still exist"
        );
        assert_eq!(
            g.edge_count(kid(&store, COMMUNITY), id).expect("count"),
            2,
            "{engine}: the count follows the cascade"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. An edge's delete leaves both endpoints alone
// ---------------------------------------------------------------------------

#[test]
fn deleting_an_edge_leaves_both_endpoints_and_their_other_edges() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut fragment = DynFragment::new([
            Decl::edge(edge(person(1), org(1), "works_at")),
            Decl::edge(edge(person(1), org(2), "works_at")),
            Decl::edge(edge(person(2), org(3), "works_at")),
        ]);
        fragment.cluster(Cluster::edges("community", Dict::new()));
        let report = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: write: {e}"));
        let id = report.edge_sets[0].id;
        let (doomed, kept) = (report.edges[0].clone(), report.edges[1].clone());

        let mut fragment = DynFragment::new([]);
        fragment.delete_edge(doomed.clone());
        let retracted = g
            .retract(fragment)
            .unwrap_or_else(|e| panic!("{engine}: retract: {e}"));

        assert_eq!(
            (retracted.nodes, retracted.edges, retracted.memberships),
            (0, 1, 1),
            "{engine}: one edge and one membership row — no node is a delete's business"
        );
        assert!(
            g.get_edge(&doomed).expect("read").is_none(),
            "{engine}: the edge row is gone"
        );
        assert!(
            g.in_edges(&org(1)).expect("in").is_empty(),
            "{engine}: its incoming face is gone too"
        );
        assert_eq!(
            g.out_edges(&person(1)).expect("out"),
            vec![kept.clone()],
            "{engine}: the endpoint keeps its OTHER edges"
        );

        // Both endpoints are still nodes of this graph: a new assertion between
        // them lands without anything being re-created. That is the rule — "a
        // node exists only as an endpoint" is about creation, and a delete may
        // leave an endpoint connected to nothing.
        let again = g
            .incorporate(DynFragment::new([Decl::edge(edge(
                person(1),
                org(1),
                "works_at",
            ))]))
            .unwrap_or_else(|e| panic!("{engine}: the endpoints are still endpoints: {e}"));
        assert_eq!(
            g.in_edges(&org(1)).expect("in"),
            vec![again.edges[0].clone()],
            "{engine}: the endpoint took a new edge"
        );
        assert_eq!(
            g.edge_members(kid(&store, COMMUNITY), id).expect("members"),
            vec![kept, report.edges[2].clone()],
            "{engine}: the cluster kept its other members"
        );
    }
}

// ---------------------------------------------------------------------------
// 5. `member_of` before and after a retract
// ---------------------------------------------------------------------------

#[test]
fn member_of_answers_before_and_after_a_retract() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut fragment = DynFragment::new([
            Decl::edge(edge(person(1), org(1), "works_at")),
            Decl::edge(edge(person(2), org(2), "works_at")),
            Decl::edge(edge(person(3), org(3), "works_at")),
        ]);
        fragment.cluster(Cluster::edges("community", Dict::new()));
        let report = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: write: {e}"));
        let id = report.edge_sets[0].id;
        let ids = report.edges.clone();

        assert!(
            g.edge_member_of(kid(&store, COMMUNITY), id, &ids[1])
                .unwrap_or_else(|e| panic!("{engine}: member_of: {e}")),
            "{engine}: a member answers true — one point read of 0x0D"
        );
        assert!(
            !g.edge_member_of(
                kid(&store, COMMUNITY),
                id,
                &EdgeKey::new(person(9), ids[1].predicate, org(9))
            )
            .unwrap_or_else(|e| panic!("{engine}: member_of: {e}")),
            "{engine}: an edge that is not a member answers false"
        );
        assert!(
            !g.edge_member_of(kid(&store, EVENT), id, &ids[1])
                .unwrap_or_else(|e| panic!("{engine}: member_of: {e}")),
            "{engine}: the same head under another kind is a different cluster"
        );
        assert_eq!(face(&store, 0x0F).len(), 3, "{engine}: three derived rows");

        // Retract one edge: its member row AND its derived mirror leave in one
        // batch, and the cluster — now two members — survives.
        let mut fragment = DynFragment::new([]);
        fragment.delete_edge(ids[0].clone());
        g.retract(fragment)
            .unwrap_or_else(|e| panic!("{engine}: retract: {e}"));

        assert!(
            !g.edge_member_of(kid(&store, COMMUNITY), id, &ids[0])
                .unwrap_or_else(|e| panic!("{engine}: member_of: {e}")),
            "{engine}: the mirror left with the member row"
        );
        assert_eq!(
            g.edge_members(kid(&store, COMMUNITY), id).expect("members"),
            vec![ids[1].clone(), ids[2].clone()],
            "{engine}: the authority still holds the surviving members"
        );
        assert_eq!(
            face(&store, 0x0F).len(),
            2,
            "{engine}: the derived face followed it exactly"
        );
        assert_eq!(
            g.edge_count(kid(&store, COMMUNITY), id).expect("count"),
            2,
            "{engine}: the count is the member rows' own number"
        );

        // A cluster's `delete` is a removal, so it rides `retract` too.
        let mut fragment = DynFragment::new([]);
        fragment.delete_edges(EdgeSet::new(kid(&store, COMMUNITY), id));
        let removed = g
            .retract(fragment)
            .unwrap_or_else(|e| panic!("{engine}: delete cluster: {e}"));
        assert_eq!(
            removed.memberships, 2,
            "{engine}: the cluster's remaining member rows went with it"
        );
        assert!(
            g.lookup(kid(&store, COMMUNITY), id)
                .expect("lookup")
                .is_none(),
            "{engine}: the cluster row is gone"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. The derived faces rebuild to exactly what the write path wrote
// ---------------------------------------------------------------------------

#[test]
fn the_derived_faces_rebuild_to_the_write_paths_bytes() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        // Three edges in one community cluster, the same three adopted by an
        // event cluster, and a child cluster nested under the first — so `0x0C`
        // and `0x0D` both have rows and neither can be rebuilt by accident.
        let mut fragment = DynFragment::new([
            Decl::edge(edge(person(1), org(1), "works_at")),
            Decl::edge(edge(person(2), org(2), "works_at")),
            Decl::edge(edge(person(3), org(3), "works_at")),
        ]);
        fragment.cluster(Cluster::edges(
            "community",
            attrs(&[("label", Variant::Str("a".to_string()))]),
        ));
        let first = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: first: {e}"));
        let parent = first.edge_sets[0].id;
        let ids = first.edges.clone();

        // The same three heads re-asserted under a second cluster: the edges are
        // the ones already there, so only the membership is new.
        let mut fragment = DynFragment::new([
            Decl::edge(edge(person(1), org(1), "works_at")),
            Decl::edge(edge(person(2), org(2), "works_at")),
            Decl::edge(edge(person(3), org(3), "works_at")),
        ]);
        fragment.cluster(Cluster::edges("event", Dict::new()));
        g.incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: second: {e}"));

        let mut fragment = DynFragment::new([
            Decl::edge(edge(person(4), org(4), "works_at")),
            Decl::edge(edge(person(5), org(5), "works_at")),
        ]);
        fragment.cluster(Cluster::edges("community", Dict::new()).under(parent));
        g.incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: child: {e}"));

        let written_child = face(&store, 0x0E);
        let written_reverse = face(&store, 0x0F);
        assert_eq!(written_child.len(), 1, "{engine}: one nested cluster");
        assert_eq!(
            written_reverse.len(),
            8,
            "{engine}: three member rows twice, two more for the child"
        );

        // Wipe the derived faces by hand — the state an interrupted rebuild, a
        // restore without them, or a build that never wrote them would leave.
        for slot in [0x0Eu8, 0x0F] {
            for (key, _) in face(&store, slot) {
                store.del(&key).expect("delete");
            }
            assert!(
                face(&store, slot).is_empty(),
                "{engine}: face {slot:02X} really is gone"
            );
        }

        let report = g
            .rebuild_derived(usize::MAX)
            .unwrap_or_else(|e| panic!("{engine}: rebuild: {e}"));
        assert_eq!(
            report.clusters, 3,
            "{engine}: three cluster rows were walked"
        );
        assert_eq!(
            report.members, 8,
            "{engine}: the rebuild walked the member rows"
        );
        assert_eq!(
            face(&store, 0x0E),
            written_child,
            "{engine}: 0x0C rebuilt to the same bytes the write path produced"
        );
        assert_eq!(
            face(&store, 0x0F),
            written_reverse,
            "{engine}: 0x0D rebuilt to the same bytes the write path produced"
        );
        // Derived rows are an INDEX, not a second truth.
        assert_eq!(
            g.edge_members(kid(&store, COMMUNITY), parent)
                .expect("members"),
            ids,
            "{engine}: the authority was never touched"
        );
    }
}

// ---------------------------------------------------------------------------
// 8. Allocation: one point read at the kind's high water
// ---------------------------------------------------------------------------

/// The high water's key: `[ns][0x14][kind]` — a face of its own, so no lister of
/// the cluster rows has to bound its key length.
fn high_water_key(kind: Kind) -> Vec<u8> {
    let mut k = Vec::with_capacity(3 + 1 + 2);
    k.extend_from_slice(&ns_bytes());
    k.push(0x14);
    k.extend_from_slice(&kind.0.to_be_bytes());
    k
}

#[test]
fn allocation_advances_one_high_water_per_kind() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::edges("community", Dict::new()));
        fragment.cluster(Cluster::edges("community", Dict::new()));
        let report = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: commit: {e}"));
        assert_eq!(
            report.edge_sets.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![1, 2],
            "{engine}: ids in declaration order, from 1"
        );

        // The cursor states the NEXT free id, and it rode the same batch as the
        // rows: a commit that never landed could not leave it pointing past
        // nothing.
        let kind = kid(&store, "community");
        let cursor = store
            .get(&high_water_key(kind))
            .expect("read")
            .unwrap_or_else(|| panic!("{engine}: the high water is written"));
        assert_eq!(
            cursor,
            3u64.to_be_bytes().to_vec(),
            "{engine}: the high water is the id after the last one handed out"
        );

        // The next batch continues at 3 — one point read, not a walk of the rows.
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::edges("community", Dict::new()));
        let report = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: second commit: {e}"));
        assert_eq!(report.edge_sets[0].id, 3, "{engine}: continues above");

        // And the cursor is not a row: the listing answers the live clusters only.
        assert_eq!(
            g.all_clusters().expect("clusters").len(),
            3,
            "{engine}: a zero-length suffix is not a cluster"
        );
    }
}

/// A store written before cursors existed has rows and no high water: the fallback
/// scans what is there, and the next id is above every live one — never a reissue.
#[test]
fn a_store_without_a_high_water_allocates_above_its_rows() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::edges("community", Dict::new()));
        fragment.cluster(Cluster::edges("community", Dict::new()));
        g.incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: commit: {e}"));

        let kind = kid(&store, "community");
        store.del(&high_water_key(kind)).expect("delete the cursor");

        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::edges("community", Dict::new()));
        let report = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: commit without a cursor: {e}"));
        assert_eq!(
            report.edge_sets[0].id, 3,
            "{engine}: the rows say where allocation stands"
        );
        let cursor = store
            .get(&high_water_key(kind))
            .expect("read")
            .unwrap_or_else(|| panic!("{engine}: the cursor is restated"));
        assert_eq!(
            cursor,
            4u64.to_be_bytes().to_vec(),
            "{engine}: the next allocation is above the repaired high water"
        );
    }
}

// ---------------------------------------------------------------------------
// 7. Traversal: laziness, pushdown, and the repositionable stream
// ---------------------------------------------------------------------------

/// What the store was asked to do, shared with the test after the graph has
/// taken the handle by value.
#[derive(Clone, Default)]
struct Calls {
    /// `scan_range` calls: one per scan opened.
    scans: Rc<Cell<usize>>,
    /// `get` calls — a point read, i.e. a ROW fetched.
    gets: Rc<Cell<usize>>,
    /// Entries the CURSOR handed the traversal. This is the number the laziness
    /// claims are about, and the only one a consumer can influence.
    pulled: Arc<AtomicUsize>,
}

impl Calls {
    fn reset(&self) {
        self.scans.set(0);
        self.gets.set(0);
        self.pulled.store(0, Ordering::Relaxed);
    }

    fn pulled(&self) -> usize {
        self.pulled.load(Ordering::Relaxed)
    }
}

/// A store that forwards everything and records the calls that mean "read
/// something": an ordered scan, a point fetch, and every entry the scan's cursor
/// actually handed out.
///
/// The range is materialized here on purpose: [`ScanIter`] is opaque, so a
/// wrapper cannot count its pulls from the outside — but the counter this test
/// needs is the CONSUMER's, i.e. "how many entries did the traversal ask for",
/// and that is measurable through `ScanIter::External`, whose item stream this
/// store owns.
#[derive(Clone)]
struct Counting<S> {
    inner: S,
    calls: Calls,
}

struct Counted {
    items: std::vec::IntoIter<CoreResult<(Vec<u8>, Vec<u8>)>>,
    pulled: Arc<AtomicUsize>,
}

impl Iterator for Counted {
    type Item = CoreResult<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.items.next()?;
        self.pulled.fetch_add(1, Ordering::Relaxed);
        Some(item)
    }
}

impl DoubleEndedIterator for Counted {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.items.next_back()
    }
}

impl<S: VirtualStorage> VirtualStorage for Counting<S> {
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> CoreResult<()> {
        self.inner.put(key, value)
    }

    fn get(&self, key: &[u8]) -> CoreResult<Option<Vec<u8>>> {
        self.calls.gets.set(self.calls.gets.get() + 1);
        self.inner.get(key)
    }

    fn del(&self, key: &[u8]) -> CoreResult<()> {
        self.inner.del(key)
    }

    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> ScanIter {
        self.calls.scans.set(self.calls.scans.get() + 1);
        let items: Vec<CoreResult<(Vec<u8>, Vec<u8>)>> =
            self.inner.scan_range(begin, end).collect();
        ScanIter::External(ExternalScan::new(Box::new(Counted {
            items: items.into_iter(),
            pulled: self.calls.pulled.clone(),
        })))
    }
}

/// Entry keys already in hand, ordered, seekable by binary search — the second
/// side of a set operator when the keys did not come from a scan.
struct KeySet {
    keys: Vec<Vec<u8>>,
    at: usize,
}

impl KeySet {
    fn new(mut keys: Vec<Vec<u8>>) -> Self {
        keys.sort();
        Self { keys, at: 0 }
    }
}

impl Seekable for KeySet {
    type Key = Vec<u8>;

    fn key(&self) -> Option<&Vec<u8>> {
        self.keys.get(self.at)
    }

    fn step(&mut self) -> bool {
        if self.at < self.keys.len() {
            self.at += 1;
        }
        self.key().is_some()
    }

    fn seek(&mut self, lower: &Vec<u8>) -> bool {
        let base = self.at;
        self.at += self.keys[base..].partition_point(|key| key < lower);
        self.key().is_some()
    }
}

/// The `0x06` entry key of one edge, spelled by hand: the face a walk of its
/// source visits. `[ns][0x06][src_h][pred][dst_h]` — the suffix is the edge's
/// stored handle row, eighteen bytes whatever width the node tables' keys are
/// (ADR-0067), so the tuple's references go through the registry first.
fn out_face_key<S: VirtualStorage>(store: &S, edge: &EdgeKey) -> Vec<u8> {
    let registry = okm_core::Handles::new(store, ns_bytes());
    let src = registry
        .handle_of(&edge.src)
        .expect("registry")
        .expect("a written edge's source was issued a handle");
    let dst = registry
        .handle_of(&edge.dst)
        .expect("registry")
        .expect("a written edge's destination was issued a handle");
    let mut key = ns_bytes().to_vec();
    write_slot(&mut key, 0x06);
    HandleKey::new(src, edge.predicate, dst).write(&mut key);
    key
}

const WORKS: u64 = 20;
const ADVISES: u64 = 30;

#[test]
fn a_traversal_find_reads_fewer_entries_than_the_face_holds() {
    for (engine, store) in TestStore::matrix() {
        let calls = Calls::default();
        let counted = Counting {
            inner: store.clone(),
            calls: calls.clone(),
        };
        let mut g: DynGraph<_> = DynGraph::new(counted, NS, schema());

        // One hub (person 1) with WORKS + ADVISES out-edges, and a second person
        // pointing at the first org so the in-face has a mirror.
        let mut decls: Vec<Decl> = Vec::new();
        for id in 1..=WORKS {
            decls.push(Decl::edge(edge(person(1), org(id), "works_at")));
        }
        for id in 100..100 + ADVISES {
            decls.push(Decl::edge(edge(person(1), org(id), "advises")));
        }
        decls.push(Decl::edge(edge(person(2), org(1), "works_at")));
        let report = g
            .incorporate(DynFragment::new(decls))
            .unwrap_or_else(|e| panic!("{engine}: commit: {e}"));
        let edges = report.edges;
        assert_eq!(edges.len() as u64, WORKS + ADVISES + 1);
        let works: Vec<EdgeKey> = edges[..WORKS as usize].to_vec();

        // ---- one edge, both directions: the same head, mirrored far ends ----
        // A step states HANDLES (ADR-0067); a reference behind one is
        // `DynGraph::node`, and the tuple a step names is `DynGraph::edge_key`.
        let out_step = g
            .out(&person(1))
            .find(|step| g.edge_key(step).is_ok_and(|key| key == works[0]))
            .expect("the hub's first out-edge");
        let in_step = g
            .inn(&org(1))
            .find(|step| g.edge_key(step).is_ok_and(|key| key == works[0]))
            .expect("the same edge from the far side");
        assert_eq!(
            (
                g.node(out_step.far_handle).expect("resolves"),
                g.node(out_step.head.src_handle).expect("resolves"),
                g.node(out_step.head.dst_handle).expect("resolves")
            ),
            (org(1), person(1), org(1)),
            "{engine}: an out hop's far end is the destination"
        );
        assert_eq!(
            (
                g.node(in_step.far_handle).expect("resolves"),
                g.node(in_step.head.dst_handle).expect("resolves")
            ),
            (person(1), org(1)),
            "{engine}: the in hop's far end is the source"
        );
        assert_eq!(
            out_step.head, in_step.head,
            "{engine}: one edge states one head, whichever face read it"
        );
        let works_id = g
            .predicate_id("works_at")
            .expect("probe")
            .expect("interned");
        assert_eq!(
            out_step.head.predicate, works_id,
            "{engine}: the untyped face still carries the predicate — it is in the key"
        );

        // ---- the far endpoint comes from the KEY: no row is read ----
        calls.reset();
        let walked = g.out(&person(1)).count();
        assert_eq!(walked as u64, WORKS + ADVISES, "{engine}: the whole face");
        // Opening a walk costs exactly ONE registry read (node → handle); the
        // entries themselves name both endpoints in their key.
        assert_eq!(
            calls.gets.get(),
            1,
            "{engine}: a hop reads no edge row — the walk's only point read is the \
             registry's node → handle probe, once at the open, over {walked} entries"
        );

        // ---- laziness: the answer's position bounds the reads ----
        calls.reset();
        let found = g
            .out(&person(1))
            .find(|step| g.node(step.far_handle).is_ok_and(|far| far == org(1)))
            .expect("org 1 is the first destination");
        let find_pulled = calls.pulled();
        assert_eq!(
            g.edge_key(&found).expect("resolves"),
            works[0],
            "{engine}: the step `find` stopped on is the first edge written"
        );
        assert!(
            find_pulled <= 3,
            "{engine}: `find` must stop at the answer, pulled {find_pulled} of {}",
            WORKS + ADVISES
        );

        calls.reset();
        let taken: Vec<EdgeStep> = g.out(&person(1)).take(3).collect();
        let take_pulled = calls.pulled();
        let head_of_face: Vec<EdgeKey> = taken
            .iter()
            .map(|step| g.edge_key(step).expect("resolves"))
            .collect();
        assert_eq!(head_of_face.len(), 3);
        assert!(
            take_pulled <= 4,
            "{engine}: `take(3)` reads three entries plus the one position it keeps \
             on top, pulled {take_pulled}"
        );

        // ---- predicate pushdown: same set, fewer entries ----
        assert!(
            g.predicate_id("works_at").expect("probe").is_some(),
            "{engine}: the predicate was interned"
        );
        // The steps are collected FIRST and resolved after: the tuple is a
        // registry scan, and the counters below are about what the walk pulled.
        calls.reset();
        let untyped: Vec<EdgeStep> = g.out(&person(1)).collect();
        let untyped_pulled = calls.pulled();
        assert_eq!(untyped.len() as u64, WORKS + ADVISES);

        calls.reset();
        let narrowed = g.out(&person(1)).by("works_at").expect("predicate id");
        let pushed_steps: Vec<EdgeStep> = narrowed.collect();
        let pushed_pulled = calls.pulled();
        let pushed_gets = calls.gets.get();
        let mut pushed: Vec<EdgeKey> = pushed_steps
            .iter()
            .map(|step| g.edge_key(step).expect("resolves"))
            .collect();
        pushed.sort_unstable();
        let mut want = works.clone();
        want.sort_unstable();
        assert_eq!(
            pushed, want,
            "{engine}: the pushed-down stream answers exactly the predicate's edges"
        );
        assert!(
            pushed_pulled < untyped_pulled,
            "{engine}: pushdown reads fewer entries ({pushed_pulled} vs {untyped_pulled} \
             over a {}-entry face)",
            WORKS + ADVISES
        );
        assert_eq!(
            pushed_gets, 2,
            "{engine}: the pushed-down walk's point reads are the open's two probes — the \
             node → handle registry row and the predicate's own vocabulary entry — and none \
             per entry: no edge row is read"
        );

        // A predicate nobody interned answers empty without opening a scan.
        calls.reset();
        let probe = g.out(&person(1));
        let opened = calls.scans.get();
        let unknown = probe.by("never_written").expect("a probe, not a fault");
        assert_eq!(
            unknown.count(),
            0,
            "{engine}: an unknown predicate answers empty"
        );
        assert_eq!(
            calls.scans.get(),
            opened,
            "{engine}: and opens no further scan to read and throw away"
        );

        // ---- Seekable: `intersect_seek` over a walk and a key set ----
        //
        // Two of the hub's edges go into one cluster; "which of this node's
        // edges are members of C" is then one alignment of two ordered streams
        // that share a key space (the 0x06 face), not a set built beforehand.
        let mut fragment = DynFragment::new([
            Decl::edge(edge(person(1), org(1), "works_at")),
            Decl::edge(edge(person(1), org(2), "works_at")),
        ]);
        fragment.cluster(Cluster::edges("community", Dict::new()));
        let grouped = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: cluster: {e}"));
        let cluster = grouped.edge_sets[0].id;

        let member_keys: Vec<Vec<u8>> = g
            .edge_members(kid(&store, COMMUNITY), cluster)
            .expect("members")
            .iter()
            .map(|edge| out_face_key(&store, edge))
            .collect();
        let shared: Vec<Vec<u8>> =
            intersect_seek(g.out(&person(1)), KeySet::new(member_keys)).collect();
        assert_eq!(shared.len(), 2, "{engine}: two of the hub's edges are in C");
        let mut want = vec![
            out_face_key(&store, &works[0]),
            out_face_key(&store, &works[1]),
        ];
        want.sort_unstable();
        assert_eq!(
            shared, want,
            "{engine}: the alignment answers what the member scan says"
        );

        // The point query as a filter predicate inside the traversal: same edges,
        // no set built first.
        let filtered: Vec<EdgeKey> = g
            .out(&person(1))
            .filter(|step| {
                g.edge_member_of(
                    kid(&store, COMMUNITY),
                    cluster,
                    &g.edge_key(step).expect("a step resolves"),
                )
                .unwrap_or(false)
            })
            .map(|step| g.edge_key(&step).expect("a step resolves"))
            .collect();
        let mut filtered_sorted = filtered;
        filtered_sorted.sort_unstable();
        let mut want_edges = vec![works[0].clone(), works[1].clone()];
        want_edges.sort_unstable();
        assert_eq!(
            filtered_sorted, want_edges,
            "{engine}: `member_of` filters a hop without a set built first"
        );
    }
}

// ---------------------------------------------------------------------------
// 8. The two verbs refuse each other's declarations
// ---------------------------------------------------------------------------

#[test]
fn the_two_verbs_refuse_each_others_declarations() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let report = g
            .incorporate(DynFragment::new([Decl::edge(edge(
                person(1),
                org(1),
                "works_at",
            ))]))
            .expect("write");

        // A write fragment that also deletes: one batch, two meanings.
        let mut fragment = DynFragment::new([Decl::edge(edge(person(2), org(2), "works_at"))]);
        fragment.delete_edge(report.edges[0].clone());
        let err = g.incorporate(fragment).expect_err("incorporate writes");
        assert!(
            err.contains("retract's verb"),
            "{engine}: unexpected error: {err}"
        );

        // A retract fragment that also declares rows.
        let mut fragment = DynFragment::new([Decl::edge(edge(person(3), org(3), "works_at"))]);
        fragment.delete_edge(report.edges[0].clone());
        let err = g.retract(fragment).expect_err("retract removes");
        assert!(
            err.contains("incorporate's verb"),
            "{engine}: unexpected error: {err}"
        );

        // Neither refusal wrote or removed anything.
        assert!(
            g.get_edge(&report.edges[0]).expect("read").is_some(),
            "{engine}: the refused batch left the edge alone"
        );
        assert!(
            g.out_edges(&person(2)).expect("out").is_empty()
                && g.out_edges(&person(3)).expect("out").is_empty(),
            "{engine}: and no edge was born either"
        );

        // A cluster over ONE member is a legal write: a cluster is a scope, so the
        // row lands with an honest count of one instead of being refused, and the
        // edge it holds lands with it.
        let mut fragment = DynFragment::new([Decl::edge(edge(person(4), org(4), "works_at"))]);
        fragment.cluster(Cluster::edges("community", Dict::new()));
        let report = g
            .incorporate(fragment)
            .expect("a one-member cluster is a scope, not a refusal");
        let one = report.edge_sets[0].id;
        assert_eq!(
            g.out_edges(&person(4)).expect("out").len(),
            1,
            "{engine}: the edge that would have been its member landed"
        );
        assert_eq!(
            g.edge_count(kid(&store, COMMUNITY), one).expect("count"),
            1,
            "{engine}: the row states the count it has"
        );
        assert_eq!(
            g.edge_members(kid(&store, COMMUNITY), one)
                .expect("members")
                .len(),
            1,
            "{engine}: one member row, written in the same batch"
        );
        assert_eq!(
            g.clusters(kid(&store, COMMUNITY)).expect("clusters").len(),
            1,
            "{engine}: and the cluster row exists at that id"
        );
    }
}

// ---------------------------------------------------------------------------
// 9. The edge conflict hook decides between the stored and the declared frame
// ---------------------------------------------------------------------------

/// The two-argument hook on this form: a re-assertion hands it the row's STORED
/// attributes beside the declaration's own, so "the newer frame wins" is one
/// expression. A mutator that only saw the stored map could not state it — it had
/// nothing to compare the incoming `ts` against — and a hook that only saw the
/// declaration would drop the stored frame on every re-assertion.
#[test]
fn an_edge_hook_keeps_the_newer_frame_across_a_reassertion() {
    fn newest(stored: &Dict, declared: &Dict) -> Dict {
        fn ts(row: &Dict) -> u64 {
            match row.get("ts") {
                Some(Variant::U64(ts)) => *ts,
                _ => 0,
            }
        }
        if ts(declared) >= ts(stored) {
            declared.clone()
        } else {
            stored.clone()
        }
    }

    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut fragment = DynFragment::new([Decl::edge(edge_with(
            person(1),
            org(1),
            "works_at",
            attrs(&[
                ("ts", Variant::U64(10)),
                ("label", Variant::Str("old".into())),
            ]),
        ))]);
        fragment.on_edge_conflict(newest);
        let report = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: commit: {e}"));
        let id = report.edges[0].clone();

        // An OLDER declaration for the same head: the stored frame stands, and
        // the head and its faces are untouched.
        let mut fragment = DynFragment::new([Decl::edge(edge_with(
            person(1),
            org(1),
            "works_at",
            attrs(&[
                ("ts", Variant::U64(4)),
                ("label", Variant::Str("stale".into())),
            ]),
        ))]);
        fragment.on_edge_conflict(newest);
        g.incorporate(fragment).expect("stale re-assert");
        let stored = g.get_edge(&id).expect("read").expect("edge");
        assert_eq!(
            stored.attrs.get("ts"),
            Some(&Variant::U64(10)),
            "{engine}: the stored frame survived a declaration with an older ts"
        );
        assert_eq!(
            stored.attrs.get("label"),
            Some(&Variant::Str("old".to_string())),
            "{engine}: the whole frame is the stored one, not a name-by-name mix"
        );

        // A NEWER declaration: the declared frame lands, at the same head.
        let mut fragment = DynFragment::new([Decl::edge(edge_with(
            person(1),
            org(1),
            "works_at",
            attrs(&[
                ("ts", Variant::U64(11)),
                ("label", Variant::Str("new".into())),
            ]),
        ))]);
        fragment.on_edge_conflict(newest);
        g.incorporate(fragment).expect("fresh re-assert");
        let stored = g.get_edge(&id).expect("read").expect("edge");
        assert_eq!(
            stored.attrs.get("ts"),
            Some(&Variant::U64(11)),
            "{engine}: the newer frame won"
        );
        assert_eq!(
            stored.attrs.get("label"),
            Some(&Variant::Str("new".to_string())),
            "{engine}: and it is the declared one, whole"
        );
        assert_eq!(
            g.out_edges(&person(1)).expect("out").len(),
            1,
            "{engine}: a re-assertion is the same edge — no second one appeared"
        );
    }
}

// ---------------------------------------------------------------------------
// 11. An empty cluster is a scope, and its row is a row like any other
// ---------------------------------------------------------------------------

#[test]
fn a_cluster_created_with_no_members_at_all_is_a_scope() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        // The declaration and nothing else: no edge, no member. An empty scope is
        // a statement — "something used to be here and is gone now" — so the row
        // it makes is legal and says zero.
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::edges(
            "scope",
            attrs(&[("label", Variant::Str("gone".to_string()))]),
        ));
        let report = g
            .incorporate(fragment)
            .expect("an empty scope is a declared scope");
        assert_eq!(
            report.edge_sets.len() + report.node_sets.len(),
            1,
            "{engine}: one id allocated"
        );
        assert!(report.edges.is_empty(), "{engine}: no edge declared");
        let scope = report.edge_sets[0].id;

        let row = g
            .lookup(kid(&store, SCOPE), scope)
            .expect("lookup")
            .expect("row");
        assert_eq!(
            g.edge_count(kid(&store, SCOPE), scope).expect("count"),
            0,
            "{engine}: zero is the honest count"
        );
        assert_eq!(
            row.payload.get("label"),
            Some(&Variant::Str("gone".to_string())),
            "{engine}: the payload is the statement the scope makes"
        );
        assert!(
            g.edge_members(kid(&store, SCOPE), scope)
                .expect("members")
                .is_empty(),
            "{engine}: an empty member list, not an error"
        );
        assert_eq!(
            g.clusters(kid(&store, SCOPE)).expect("clusters"),
            vec![scope],
            "{engine}: and the kind scan still lists it"
        );
        assert!(
            face(&store, 0x0D).is_empty(),
            "{engine}: nothing was invented to join it to the graph"
        );
    }
}

#[test]
fn an_explicitly_declared_empty_cluster_survives_a_rebuild() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        // A parent scope with no edges and a child scope under it, also empty:
        // the child index is derived from the cluster rows, so the rebuild has to
        // work off rows whose member face is empty.
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::edges("scope", Dict::new()));
        let parent = g.incorporate(fragment).expect("parent").edge_sets[0].id;
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::edges("scope", Dict::new()).under(parent));
        let child = g.incorporate(fragment).expect("child").edge_sets[0].id;
        assert_eq!(
            g.children(kid(&store, SCOPE), parent).expect("children"),
            vec![child],
            "{engine}: the child index was written with the rows"
        );

        let report = g.rebuild_derived(usize::MAX).expect("rebuild");
        assert_eq!(report.clusters, 2, "{engine}: both rows walked");
        assert_eq!(report.members, 0, "{engine}: and no member row exists");

        for (id, label) in [(parent, "parent"), (child, "child")] {
            g.lookup(kid(&store, SCOPE), id)
                .expect("lookup")
                .unwrap_or_else(|| panic!("{engine}: {label} survived the rebuild"));
            assert_eq!(
                g.edge_count(kid(&store, SCOPE), id).expect("count"),
                0,
                "{engine}: {label} still says zero"
            );
        }
        assert_eq!(
            g.children(kid(&store, SCOPE), parent).expect("children"),
            vec![child],
            "{engine}: the derived child index rebuilt from the rows alone"
        );
    }
}

// ---------------------------------------------------------------------------
// A cluster of entities (ADR-0068)
// ---------------------------------------------------------------------------

/// A cluster member named by IDENTITY is refused, and nothing is filed.
///
/// `apply_plan` issues a handle before it can key a membership row, and a handle lives inside
/// one generation's range — so the reference that names it has to be that generation's address
/// (ADR-0075 §2). Before this, an identity issued a handle in a range no reader opens: the
/// membership existed and answered `node_member_of` only to a reader holding the same wrong ns.
#[test]
fn a_dynamic_cluster_member_declared_by_identity_is_refused() {
    let store = TestStore::default();
    let mut g = graph(&store);
    let identity = node(0x10, 7);
    let mut fragment = DynFragment::new([]);
    fragment.cluster(Cluster::nodes("scope", attrs(&[]), [identity.clone()]));

    let text = g
        .incorporate(fragment)
        .expect_err("an identity is not a node reference")
        .to_string();
    assert!(
        text.contains(&format!("0x{:04X}", identity.ns_id()))
            && text.contains(&format!("0x{:04X}", 0x8010u16)),
        "the refusal names the identity and the address: {text}"
    );
    assert!(
        g.clusters(kid(&store, SCOPE)).expect("clusters").is_empty(),
        "the refused fragment filed no cluster"
    );
}

#[test]
fn a_node_cluster_holds_an_entity_that_has_no_edge() {
    for (engine, store) in TestStore::matrix() {
        let lonely = person(99);
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::nodes("scope", attrs(&[]), [lonely.clone()]));
        let mut g = graph(&store);
        let report = g
            .incorporate(fragment)
            .unwrap_or_else(|e| panic!("{engine}: commit: {e}"));
        let scope = report.node_sets[0].id;

        assert_eq!(
            g.node_members(kid(&store, SCOPE), scope).expect("nodes"),
            vec![lonely.clone()],
            "{engine}: the declared entity is a member, resolved at the boundary"
        );
        assert!(
            g.node_member_of(kid(&store, SCOPE), scope, &lonely)
                .expect("point read"),
            "{engine}: the member face's exact key answers"
        );
        assert_eq!(
            g.node_count(kid(&store, SCOPE), scope).expect("count"),
            1,
            "{engine}: the entity count"
        );
        assert_eq!(
            g.edge_count(kid(&store, SCOPE), scope).expect("count"),
            0,
            "{engine}: no edge members at all"
        );
        assert_eq!(
            g.node_sets_of(&lonely)
                .expect("mirror")
                .iter()
                .map(|set| (set.kind, set.id))
                .collect::<Vec<_>>(),
            vec![(kid(&store, SCOPE), scope)],
            "{engine}: the per-entity question is one scan of the mirror"
        );
        assert_eq!(face(&store, 0x12).len(), 1, "{engine}: one member row");
        assert_eq!(face(&store, 0x13).len(), 1, "{engine}: one mirror row");
        assert_eq!(face(&store, 0x0D).len(), 0, "{engine}: no edge members");
    }
}

#[test]
fn retracting_a_node_takes_its_own_memberships() {
    for (engine, store) in TestStore::matrix() {
        let member = person(7);
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::nodes("scope", attrs(&[]), [member.clone()]));
        let mut g = graph(&store);
        let report = g.incorporate(fragment).expect("commit");
        let scope = report.node_sets[0].id;

        let mut retract = DynFragment::new([]);
        retract.delete_node(member.clone());
        let done = g
            .retract(retract)
            .unwrap_or_else(|e| panic!("{engine}: retract: {e}"));
        assert_eq!(
            done.nodes, 1,
            "{engine}: a node whose only trace is a membership still counts"
        );
        assert!(
            !g.node_member_of(kid(&store, SCOPE), scope, &member)
                .expect("point read"),
            "{engine}: the membership went with the entity"
        );
        assert_eq!(
            g.node_count(kid(&store, SCOPE), scope).expect("count"),
            0,
            "{engine}: the count is the honest zero"
        );
        assert_eq!(face(&store, 0x12).len(), 0, "{engine}: member rows gone");
        assert_eq!(face(&store, 0x13).len(), 0, "{engine}: mirror rows gone");
    }
}

#[test]
fn retracting_an_edge_leaves_every_node_cluster_alone() {
    for (engine, store) in TestStore::matrix() {
        let src = person(1);
        let dst = org(1);
        // The edge and the entity cluster in one fragment: the same cluster holds
        // both kinds for a moment.
        let mut fragment = DynFragment::new([Decl::edge(DynEdge {
            src: src.clone(),
            dst: dst.clone(),
            predicate: "works_at".to_string(),
            attrs: attrs(&[]),
        })]);
        fragment.cluster(Cluster::nodes("community", attrs(&[]), [src.clone()]));
        let mut g = graph(&store);
        let report = g.incorporate(fragment).expect("commit");
        let cluster = report.node_sets[0].id;
        assert_eq!(
            (
                g.edge_count(kid(&store, COMMUNITY), cluster)
                    .expect("count"),
                g.node_count(kid(&store, COMMUNITY), cluster)
                    .expect("count")
            ),
            (0, 1),
            "{engine}: an entity group holds the entity and no assertion"
        );

        let mut retract = DynFragment::new([]);
        retract.delete_edge(report.edges[0].clone());
        g.retract(retract).expect("retract");

        assert!(
            g.node_member_of(kid(&store, COMMUNITY), cluster, &src)
                .expect("point read"),
            "{engine}: deleting an assertion does not remove an entity from a group"
        );
        assert_eq!(
            g.edge_count(kid(&store, COMMUNITY), cluster)
                .expect("count"),
            0,
            "{engine}: the edge member row left"
        );
        assert_eq!(
            g.node_count(kid(&store, COMMUNITY), cluster)
                .expect("count"),
            1,
            "{engine}: the entity stayed"
        );
    }
}

#[test]
fn the_node_index_rebuilds_from_the_node_member_rows_alone() {
    for (engine, store) in TestStore::matrix() {
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::nodes(
            "scope",
            attrs(&[]),
            [person(1), person(2), org(1)],
        ));
        let mut g = graph(&store);
        g.incorporate(fragment).expect("commit");
        let written = face(&store, 0x13);
        assert_eq!(written.len(), 3, "{engine}: one mirror row per entity");

        for (key, _) in &written {
            store.del(key).expect("wipe");
        }
        assert_eq!(face(&store, 0x13).len(), 0, "{engine}: the mirror is gone");
        let report = g.rebuild_derived(64).expect("rebuild");
        assert_eq!(report.node_members, 3, "{engine}: three member rows walked");
        assert_eq!(
            face(&store, 0x13),
            written,
            "{engine}: rebuild equals the write path, byte for byte"
        );
    }
}
#[test]
fn removing_a_declared_member_leaves_the_entity_alone() {
    for (engine, store) in TestStore::matrix() {
        let a = person(1);
        let b = person(2);
        let mut fragment = DynFragment::new([]);
        fragment.cluster(Cluster::nodes("scope", attrs(&[]), [a.clone(), b.clone()]));
        let mut g = graph(&store);
        let report = g.incorporate(fragment).expect("commit");
        let scope = report.node_sets[0].id;

        let mut removal = DynFragment::new([]);
        removal.remove_nodes(NodeSet::new(kid(&store, SCOPE), scope), [a.clone()]);
        g.incorporate(removal).expect("removal");

        assert_eq!(
            g.node_members(kid(&store, SCOPE), scope).expect("nodes"),
            vec![b.clone()],
            "{engine}"
        );
        assert!(
            !g.node_member_of(kid(&store, SCOPE), scope, &a)
                .expect("point read"),
            "{engine}: the declared row went"
        );
        assert_eq!(
            g.node_count(kid(&store, SCOPE), scope).expect("count"),
            1,
            "{engine}"
        );
        assert!(g.node_sets_of(&a).expect("mirror").is_empty(), "{engine}");
        assert_eq!(face(&store, 0x12).len(), 1, "{engine}: one member row left");
        assert_eq!(face(&store, 0x13).len(), 1, "{engine}: one mirror row left");
    }
}

#[test]
fn a_removed_declaration_leaves_the_assertion_alone() {
    for (engine, store) in TestStore::matrix() {
        let src = person(1);
        let dst = org(1);
        let mut fragment = DynFragment::new([Decl::edge(DynEdge {
            src: src.clone(),
            dst: dst.clone(),
            predicate: "works_at".to_string(),
            attrs: attrs(&[]),
        })]);
        fragment.cluster(Cluster::nodes("scope", attrs(&[]), [src.clone()]));
        let mut g = graph(&store);
        let report = g.incorporate(fragment).expect("commit");
        let scope = report.node_sets[0].id;

        let mut removal = DynFragment::new([]);
        removal.remove_nodes(NodeSet::new(kid(&store, SCOPE), scope), [src.clone()]);
        g.incorporate(removal).expect("removal");

        assert!(
            !g.node_member_of(kid(&store, SCOPE), scope, &src)
                .expect("point read"),
            "{engine}: the declared half is what the verb speaks for"
        );
        assert!(
            g.node_members(kid(&store, SCOPE), scope)
                .expect("nodes")
                .is_empty(),
            "{engine}"
        );
        // No EDGE group ever held it: membership is declared per set, and this
        // verb speaks for the entity set alone.
        let via = g.edge_sets_of(&report.edges[0]).expect("edge sets");
        assert!(via.is_empty(), "{engine}: no edge set names the assertion");
        assert_eq!(
            g.edge_count(kid(&store, SCOPE), scope).expect("count"),
            0,
            "{engine}"
        );
    }
}

/// A repoint moves an assertion and keeps its attributes, and a replacement that
/// does not state every half-edge of a retired entity is refused.
///
/// The dynamic form carries attributes on the declaration itself (`DynEdge.attrs`),
/// so a repoint is a prepass that reads the row being replaced and states it at
/// the new head — the ordinary write path then resolves it like any assertion.
#[test]
fn a_repoint_carries_its_attributes_and_the_cut_is_checked() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut lead = edge(person(1), org(9), "works_at");
        lead.attrs = attrs(&[("role", Variant::Str("lead".into()))]);
        let mut facts = DynFragment::new([
            Decl::edge(lead),
            Decl::edge(edge(person(1), person(3), "knows")),
        ]);
        facts.on_edge_conflict(|_stored, declared| declared.clone());
        g.incorporate(facts)
            .unwrap_or_else(|e| panic!("{engine}: write: {e}"));

        // Merge person 1 into person 2: the works_at edge moves, the knows edge
        // has nowhere to go and is stated as deleted.
        let knows = g.key_of(&edge(person(1), person(3), "knows")).expect("key");
        let mut replacement = DynFragment::new([]);
        replacement
            .repoint(
                edge(person(1), org(9), "works_at"),
                edge(person(2), org(9), "works_at"),
            )
            .delete_edge(knows)
            .delete_node(person(1));
        let report = g
            .replace(replacement)
            .unwrap_or_else(|e| panic!("{engine}: replace: {e}"));
        assert_eq!(report.nodes, 1, "{engine}: one entity retired");
        assert_eq!(
            report.written.edges.len(),
            1,
            "{engine}: one moved assertion"
        );

        let moved = g.key_of(&edge(person(2), org(9), "works_at")).expect("key");
        let body = g
            .get_edge(&moved)
            .expect("read")
            .expect("the moved edge is live");
        assert_eq!(
            body.attrs.get("role").cloned(),
            Some(Variant::Str("lead".into())),
            "{engine}: the attributes travelled with the assertion"
        );

        let gone = g.key_of(&edge(person(1), org(9), "works_at")).expect("key");
        assert!(
            g.get_edge(&gone).expect("read").is_none(),
            "{engine}: and the head it replaced is gone"
        );

        // Now the refusal: person 2 has one edge left, and a replacement that
        // retires it without stating that edge must not land.
        let mut forgetful = DynFragment::new([]);
        forgetful.delete_node(person(2));
        let err = g
            .replace(forgetful)
            .expect_err("an unstated half-edge is a refusal");
        assert!(
            err.contains("1 half-edge(s)"),
            "{engine}: the refusal names the count, got {err}"
        );
        assert!(
            g.get_edge(&moved).expect("read").is_some(),
            "{engine}: a refused replacement writes nothing"
        );
    }
}

/// A node set reads as a subgraph: its members, the edges with both ends inside,
/// and the crossings — and the crossings are what a rewrite has to answer for.
#[test]
fn a_cut_answers_the_boundary_of_a_selection() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut facts = DynFragment::new([
            Decl::edge(edge(person(1), person(2), "knows")),
            Decl::edge(edge(person(1), org(9), "works_at")),
            Decl::edge(edge(person(2), org(9), "works_at")),
            Decl::edge(edge(person(3), org(7), "works_at")),
        ]);
        facts.on_edge_conflict(|_stored, declared| declared.clone());
        facts.cluster(Cluster::nodes("scope", Dict::new(), [person(1), person(2)]));
        let report = g
            .incorporate(facts)
            .unwrap_or_else(|e| panic!("{engine}: write: {e}"));
        let scope = report.node_sets[0];

        let sub = g
            .cut(scope.into())
            .unwrap_or_else(|e| panic!("{engine}: subgraph: {e}"));
        assert_eq!(sub.members.len(), 2, "{engine}: both members");
        assert_eq!(sub.interior.len(), 1, "{engine}: the knows edge is inside");
        assert_eq!(
            sub.interior[0].src,
            person(1),
            "{engine}: and it is that one"
        );
        assert_eq!(
            sub.boundary.len(),
            2,
            "{engine}: two crossings out to orgs, the third edge not touched"
        );
        let of_first = sub.boundary_of(&person(1));
        assert_eq!(of_first.len(), 1, "{engine}: one crossing per member");
        assert_eq!(
            of_first[0].far,
            org(9),
            "{engine}: and it names the far end"
        );
        assert!(
            sub.boundary.iter().all(|c| c.member != person(3)),
            "{engine}: an entity outside the set is never an `inside`"
        );
    }
}

/// A walk names a selection on the dynamic form too: the rings inside `hops` are
/// the members, and the last ring's faces are scanned WITHOUT adding their far
/// ends — those edges are the boundary, and a k-hop neighbourhood's own boundary
/// would otherwise be empty by construction.
#[test]
fn a_walk_names_a_selection_and_its_boundary_dynamic() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let mut facts = DynFragment::new([
            Decl::edge(edge(person(1), person(2), "knows")),
            Decl::edge(edge(person(1), org(9), "works_at")),
            Decl::edge(edge(person(2), org(9), "works_at")),
            Decl::edge(edge(person(3), org(9), "works_at")),
        ]);
        facts.on_edge_conflict(|_stored, declared| declared.clone());
        g.incorporate(facts)
            .unwrap_or_else(|e| panic!("{engine}: write: {e}"));

        // Zero hops: the seed alone, every edge of it on the boundary.
        let near = g
            .subgraph(
                okm_core::model::dynamic_cluster::Selection::of([person(1)]),
                0,
                &[],
            )
            .unwrap_or_else(|e| panic!("{engine}: walk: {e}"));
        assert_eq!(near.members, vec![person(1)], "{engine}: the seed alone");
        assert!(near.interior.is_empty(), "{engine}: nothing inside yet");
        assert_eq!(
            near.boundary.len(),
            2,
            "{engine}: both of its edges leave it"
        );

        // One hop: neighbours join, their edges become the boundary.
        let one = g
            .subgraph(
                okm_core::model::dynamic_cluster::Selection::of([person(1)]),
                1,
                &[],
            )
            .unwrap_or_else(|e| panic!("{engine}: walk: {e}"));
        assert_eq!(one.members.len(), 3, "{engine}: 1, 2 and the org");
        assert_eq!(one.interior.len(), 3, "{engine}: every edge among them");
        assert_eq!(one.boundary.len(), 1, "{engine}: the one leaving the org");
        assert_eq!(one.boundary[0].member, org(9), "{engine}: the inside end");
        assert_eq!(
            one.boundary[0].far,
            person(3),
            "{engine}: the end to re-attach"
        );

        // The predicate limits the walk, so it limits what the answer can report.
        let filtered = g
            .subgraph(
                okm_core::model::dynamic_cluster::Selection::of([person(1)]),
                1,
                &["knows"],
            )
            .unwrap_or_else(|e| panic!("{engine}: walk: {e}"));
        assert_eq!(
            filtered.members.len(),
            2,
            "{engine}: only the knows neighbour"
        );
        assert_eq!(filtered.interior.len(), 1, "{engine}: one edge inside");
        assert!(
            filtered.boundary.is_empty(),
            "{engine}: and nothing crosses out of two"
        );
    }
}

/// A computed selection can be persisted on the dynamic form too, and the stored
/// set cuts like any other.
#[test]
fn a_selection_can_be_persisted_dynamic() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let set = g
            .materialize(
                okm_core::model::dynamic_cluster::Selection::of([person(1), person(2), person(2)]),
                "scope",
                Dict::new(),
            )
            .unwrap_or_else(|e| panic!("{engine}: materialize: {e}"));

        let cut = g
            .cut(set.into())
            .unwrap_or_else(|e| panic!("{engine}: cut: {e}"));
        assert_eq!(
            cut.members.len(),
            2,
            "{engine}: two member rows — the duplicate was dropped"
        );
        assert!(
            cut.interior.is_empty() && cut.boundary.is_empty(),
            "{engine}: and no edge touches them"
        );
    }
}

/// A repoint with no node deletion MOVES the assertion on the dynamic form too:
/// the source row has to reach the plan, or the move is a duplicate.
#[test]
fn a_repoint_without_a_node_delete_does_not_duplicate_dynamic() {
    for (engine, store) in TestStore::matrix() {
        let mut g = graph(&store);
        let moved_edge = edge(person(1), org(9), "works_at");
        let mut facts = DynFragment::new([Decl::edge(moved_edge.clone())]);
        facts.on_edge_conflict(|_stored, declared| declared.clone());
        g.incorporate(facts)
            .unwrap_or_else(|e| panic!("{engine}: write: {e}"));

        let to = edge(person(2), org(9), "works_at");
        let mut split = DynFragment::new([]);
        split.repoint(moved_edge, to.clone());
        let report = g
            .replace(split)
            .unwrap_or_else(|e| panic!("{engine}: replace: {e}"));
        assert_eq!(report.edges, 1, "{engine}: the move counts as one removal");

        let from_key = g
            .key_of(&edge(person(1), org(9), "works_at"))
            .expect("lookup");
        assert!(
            g.get_edge(&from_key).expect("read").is_none(),
            "{engine}: the old head is gone, not duplicated"
        );
        assert!(
            g.out_edges(&person(1)).expect("faces").is_empty(),
            "{engine}: and its face is empty"
        );
        assert_eq!(
            g.out_edges(&person(2)).expect("faces").len(),
            1,
            "{engine}: the moved edge is on the new endpoint"
        );
    }
}
