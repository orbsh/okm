//! The dynamic graph's binding face (ADR-0017 §4 / ADR-0066) end to end: the
//! two write verbs, the traversal cursor, the cluster reads and the key-set
//! algebra, over the real engine (no mock store, no parallel layout).
//!
//! The layout itself is locked in the dynamic form's own suite; what is locked HERE
//! is the BINDING wiring — that the heads the verbs report are the heads the
//! reads answer, that a delete cascades (nodes) or does not (edges), that a
//! walk is lazy enough to abandon, and that a `KeySet` keeps "set algebra
//! first, one fetch after" instead of a loop over keys.
//!
//! ADR-0067 rides through this whole file: an edge has NO number, its identity
//! is the tuple `(src, predicate, dst)`. The Rust helpers speak `EdgeKey` (the
//! tuple plus the interned predicate id, which is what the faces carry) and the
//! Python shells speak the head `{src, dst, predicate}` — the `python_face`
//! module below is what locks that translation.
//!
//! Gate: `cargo test --no-default-features --features host-tests` — the same
//! posture as `injection.rs`, for the same reason: the test names pyclass
//! types, so the rlib drags the interpreter's symbols in and the
//! wheel-posture run (extension-module, libpython forbidden) cannot link it.
//! The nix host also needs the interpreter on the linker's path:
//! `RUSTFLAGS=-L native=<python3-env>/lib`.
//!
//! Two layers, and both are claims about the BINDING:
//!
//! - the tests below drive the plain-Rust helpers (`incorporate_dyn`,
//!   `next_step`, `member_of_dyn`, …) — the same code the shells call;
//! - `python_face` drives it through Python objects: dict fragments,
//!   `__next__`, `pulled`, and the `ValueError` a mixed fragment raises.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use okm::pyo3_impl::{Collection, Engine, EngineBox, Graph, KeyRowValue, KeySet};
use okm_core::model::dynamic_cluster::{Cluster, ClusterRef, Decl, DynFragment, Kind};
use okm_core::model::dynamic_graph::DynEdge;
use okm_core::schema::CollectionSchema;
use okm_core::{Direction, EdgeKey, Handle, Handles, NodeRef};
use okm_value::Variant as Value;
use okm_value::{Dict, Variant};

/// The graph table's ns — a second table in the store, beside the collection's.
const NS: u16 = 0x0190;

// The CALLER's vocabulary, defined here because a test is a caller: `Kind` is one
// byte and okm assigns it no meaning. An application picks its own bytes beside
// its schema (k10r: 1 = community, 5 = flow); the store never learns the words.
const COMMUNITY: &str = "community";
const EVENT: &str = "event";

/// The document collection's ns: same store, different table.
const DOC_NS: u16 = 7;

fn node(ns: u16, key: u64) -> NodeRef {
    NodeRef::new(&ns.to_be_bytes(), &key.to_be_bytes())
}

/// The member tables' ADDRESSES: `#[ok_ns(0x10)]` with layout 1 puts the rows at 0x8010
/// (ADR-0075 §2), and a node reference names where the rows are — not the table's identity.
/// The widths below say the same thing, because that is what a declaration exports.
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

/// The identity a head names, resolved through the graph's OWN vocabulary.
///
/// ADR-0067: an edge has no number — the tuple IS the identity, so a test says
/// which edge it means and asks the vocabulary what id that tuple carries. A
/// predicate that was never interned names no edge at all, hence the panic.
fn key(g: &Graph, src: NodeRef, dst: NodeRef, predicate: &str) -> EdgeKey {
    // The graph's own rows sit at its ADDRESS (0x8190 for `NS` at layout 1, ADR-0075 §2); the
    // vocabulary lives inside that range, so the probe has to ask there, not at the identity.
    let ns = okm_core::model::document::ns_address(NS, 1).expect("the graph's address");
    let id = okm_core::model::dynamic_graph::predicate_id_in(&g.store_handle(), &ns, predicate)
        .expect("the vocabulary probe")
        .unwrap_or_else(|| panic!("predicate `{predicate}` was never interned"));
    EdgeKey::new(src, id, dst)
}

/// A graph declaration as an export carries it. The member set is DECLARED
/// (`members` + `member_widths`) even though the writer checks nothing against
/// it — ADR-0067 made the width table the only boundary an edge key has, so a
/// graph with no declared width cannot parse one of its own endpoints, let
/// alone walk one.
fn graph_schema() -> CollectionSchema {
    serde_json::from_value(serde_json::json!({
        "name": "edges",
        "key_len": 8,
        "key_fields": [{"name": "id", "ty": "U64", "width": 8, "offset": 0, "tag": 0}],
        "layout_version": 1,
        "hot_width": 8,
        "hot_fields": [{"name": "at", "ty": "U64", "width": 8, "offset": 0, "tag": 0}],
        "cold_fields": [],
        "members": [16, 17],
        "member_widths": [[32784, 8], [32785, 8]],
        "indexes": [],
        "slots": {"primary": 0, "dynamic": 1, "field_vocab_id": 2, "field_vocab_name": 3,
                  "declared_index_base": 16384, "declared_reduce_base": 20480,
                  "junction_base": 12288}
    }))
    .expect("the graph schema parses")
}

/// A document table's entry — the sibling collection in test 0's store.
fn doc_entry() -> serde_json::Value {
    serde_json::json!({
        "schema": {
            "key_len": 8,
            "key_fields": [{"name": "id", "ty": "U64", "width": 8, "offset": 0, "tag": 0}],
            "layout_version": 1,
            "hot_width": 8,
            "hot_fields": [{"name": "count", "ty": "U64", "width": 8, "offset": 0, "tag": 0}],
            "cold_fields": [],
            "slots": {"primary": 0, "dynamic": 1, "field_vocab_id": 2, "field_vocab_name": 3,
                      "declared_index_base": 16384, "declared_reduce_base": 20480,
                      "junction_base": 12288}
        },
        "indexes": [],
        "reduces": []
    })
}

fn graph() -> Graph {
    Graph::assemble(
        EngineBox::Ephemeral(okm_core::engine::ephemeral::EphemeralStore::new()),
        graph_schema(),
        NS,
    )
    .unwrap_or_else(|_| panic!("graph assembly over a fresh store"))
}

/// Every step of one walk, RESOLVED at the boundary: the bulk resolver reads the
/// whole run's far handles in one registry scan.
fn walk(g: &Graph, node: &NodeRef) -> Vec<okm::pyo3_impl::StepView> {
    drain(g.out_dyn(node))
}

/// The same, over the mirror face: the edges that END at `node`.
fn walk_in(g: &Graph, node: &NodeRef) -> Vec<okm::pyo3_impl::StepView> {
    drain(g.inn_dyn(node))
}

fn drain(mut stream: okm::pyo3_impl::EdgeStream) -> Vec<okm::pyo3_impl::StepView> {
    let mut raw = Vec::new();
    while let Some(step) = stream.next_step() {
        raw.push(step);
    }
    stream
        .views(&raw)
        .unwrap_or_else(|e| panic!("resolve the walk's handles: {e}"))
}

/// A default fragment with the builder calls already applied — `DynFragment`'s
/// builders take `&mut self`, so the tests read better chained.
trait Tap: Sized {
    fn tap(self, f: impl FnOnce(&mut Self)) -> Self;
}

impl Tap for DynFragment {
    fn tap(mut self, f: impl FnOnce(&mut Self)) -> Self {
        f(&mut self);
        self
    }
}

// ---------------------------------------------------------------------------
// 0. One store, two faces: a graph beside a document collection
// ---------------------------------------------------------------------------

/// A host-owned in-memory engine (the realm store's shape at the byte seam).
struct MemEngine {
    rows: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
}

impl MemEngine {
    fn new() -> Self {
        Self {
            rows: Mutex::new(BTreeMap::new()),
        }
    }
    fn len(&self) -> usize {
        self.rows.lock().unwrap().len()
    }
}

impl Engine for MemEngine {
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> Result<(), String> {
        self.rows.lock().unwrap().insert(key, value);
        Ok(())
    }
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        Ok(self.rows.lock().unwrap().get(key).cloned())
    }
    fn del(&self, key: &[u8]) -> Result<(), String> {
        self.rows.lock().unwrap().remove(key);
        Ok(())
    }
    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> Result<Vec<Vec<u8>>, String> {
        let rows = self.rows.lock().unwrap();
        let start = begin.to_vec();
        let iter: Box<dyn Iterator<Item = (&Vec<u8>, &Vec<u8>)>> = match end {
            Some(e) => Box::new(rows.range(start..e.to_vec())),
            None => Box::new(rows.range(start..)),
        };
        Ok(iter.map(|(k, _)| k.clone()).collect())
    }
}

/// The binding's own claim about sharing: a graph assembled over a COLLECTION's
/// store handle writes into the engine the host handed the collection — not an
/// orphan store that would quietly answer "empty" for the rows next door.
///
/// This is why `EngineBox` is `Clone`: a handle is a keyspace, not a copy.
#[test]
fn the_graph_writes_into_the_store_the_collection_was_given() {
    let engine = Arc::new(MemEngine::new());
    let collection =
        Collection::with_store(engine.clone(), &doc_entry(), DOC_NS).expect("collection");
    let g = Graph::assemble(collection.store_handle(), graph_schema(), NS)
        .unwrap_or_else(|_| panic!("graph over the collection's store"));

    assert_eq!(engine.len(), 0, "a fresh engine holds nothing yet");
    let report = g
        .incorporate_dyn(DynFragment::new([Decl::edge(edge(
            person(1),
            org(1),
            "works_at",
        ))]))
        .unwrap_or_else(|e| panic!("incorporate: {e}"));
    assert_eq!(report.edges.len(), 1);
    assert!(
        engine.len() > 0,
        "the graph wrote into the HOST engine, not an orphan store"
    );

    // The document table still works beside it: both faces, one keyspace.
    let mut doc = Dict::new();
    doc.insert("id".into(), Variant::Uint(1));
    doc.insert("count".into(), Variant::Uint(42));
    collection
        .put_doc(&1u64.to_be_bytes(), &doc, false)
        .unwrap_or_else(|e| panic!("collection put: {e}"));
    assert_eq!(
        collection
            .fetch_doc(&1u64.to_be_bytes())
            .expect("collection read")
            .and_then(|m| m.get("count").cloned()),
        Some(Variant::Uint(42))
    );
    // ... and the graph's row survived the collection's write.
    let written = key(&g, person(1), org(1), "works_at");
    assert!(
        g.edge_dyn(&written).expect("edge read").is_some(),
        "the document write did not disturb the graph's rows"
    );
}

// ---------------------------------------------------------------------------
// 1. A write is visible after `incorporate`
// ---------------------------------------------------------------------------

#[test]
fn a_write_is_visible_after_incorporate() {
    let g = graph();
    let mut fragment = DynFragment::new([
        Decl::edge(DynEdge {
            attrs: attrs(&[("since", Variant::Uint(2020))]),
            ..edge(person(1), org(9), "works_at")
        }),
        Decl::edge(edge(person(2), org(9), "works_at")),
    ]);
    fragment.cluster(Cluster::edges(
        "community",
        attrs(&[("label", Variant::Str("acme".into()))]),
    ));
    let report = g
        .incorporate_dyn(fragment)
        .unwrap_or_else(|e| panic!("incorporate: {e}"));

    assert_eq!(report.edges.len(), 2, "one head per edge declaration");
    assert_eq!(
        report.edge_sets.len() + report.node_sets.len(),
        1,
        "one id per cluster declaration"
    );
    let cluster = report.edge_sets[0].id;
    assert_eq!(cluster, 1, "ids start at 1 — 0 is \"no parent\"");

    // The edge row, decoded: endpoints, predicate by NAME, attributes by name.
    let first = g
        .edge_dyn(&report.edges[0])
        .expect("edge read")
        .expect("the edge is there");
    assert_eq!(first.src, person(1));
    assert_eq!(first.dst, org(9));
    assert_eq!(
        first.predicate, "works_at",
        "the predicate resolves to its name, never a bare id"
    );
    assert_eq!(first.attrs.get("since"), Some(&Variant::Uint(2020)));
    assert_eq!(
        report.edges[0],
        key(&g, person(1), org(9), "works_at"),
        "the report names the tuple it wrote — there is no id to hand back"
    );

    // The cluster: its row, its members (in key order) and its count.
    let row = g
        .lookup_dyn(g.kind_id_dyn("community").expect("kind"), cluster)
        .expect("lookup")
        .expect("the cluster row");
    assert_eq!(row.parent, 0);
    assert_eq!(
        row.payload.get("label"),
        Some(&Variant::Str("acme".into())),
        "the Dict payload round-trips through the field vocabulary"
    );
    assert_eq!(
        g.edge_members_dyn(g.kind_id_dyn("community").expect("kind"), cluster)
            .expect("members"),
        report.edges,
        "one scan of the authority face, and it answers the same tuples"
    );
    assert_eq!(
        g.edge_count_dyn(g.kind_id_dyn("community").expect("kind"), cluster)
            .expect("count"),
        2
    );
    assert_eq!(
        g.clusters_dyn(g.kind_id_dyn("community").expect("kind"))
            .expect("clusters"),
        vec![cluster]
    );
    assert_eq!(
        g.all_clusters_dyn().expect("all"),
        vec![ClusterRef::new(
            g.kind_id_dyn("community").expect("kind"),
            cluster
        )]
    );
    // The reverse direction: which clusters does an edge belong to?
    assert_eq!(
        g.edge_sets_of_dyn(&report.edges[1]).expect("edge sets"),
        vec![ClusterRef::new(
            g.kind_id_dyn("community").expect("kind"),
            cluster
        )]
    );
    assert!(
        g.edge_sets_of_dyn(&key(&g, person(9), org(9), "works_at"))
            .expect("edge sets")
            .is_empty(),
        "an edge nobody clustered answers nothing"
    );

    // A SECOND handle over the same store sees it — visible through the store,
    // not through a warm cache in the handle that wrote it.
    let again = Graph::assemble(g.store_handle(), graph_schema(), NS)
        .unwrap_or_else(|_| panic!("second handle"));
    assert_eq!(
        again
            .edge_dyn(&report.edges[0])
            .expect("read")
            .map(|e| e.predicate),
        Some("works_at".to_string())
    );

    // The traversal answers the same fact from the entry alone.
    let steps = walk(&g, &person(1));
    assert_eq!(steps.len(), 1);
    assert_eq!(
        steps[0].edge(),
        report.edges[0],
        "the entry IS the identity — the write's tuple and the hop's tuple agree"
    );
    assert_eq!(
        steps[0].far,
        org(9),
        "an out hop's far end is the destination"
    );
    assert_eq!(
        steps[0].src,
        person(1),
        "the near side is the edge's source"
    );
    assert_eq!(
        steps[0].predicate, report.edges[0].predicate,
        "the untyped face carries the predicate id beside the endpoints"
    );

    // The mirror face: same head, mirrored far end.
    let incoming = walk_in(&g, &org(9));
    assert_eq!(incoming.len(), 2, "two edges end at org 9");
    let mirrored = incoming
        .iter()
        .find(|view| view.edge() == report.edges[0])
        .expect("the same edge from the far side")
        .clone();
    assert_eq!(
        mirrored.far,
        person(1),
        "the in hop's far end is the source"
    );
    assert_eq!(
        (
            mirrored.src.clone(),
            mirrored.dst.clone(),
            mirrored.predicate
        ),
        (
            steps[0].src.clone(),
            steps[0].dst.clone(),
            steps[0].predicate
        ),
        "one edge states one head, whichever face read it"
    );
}

// ---------------------------------------------------------------------------
// 2. A node delete takes its edges; an edge delete leaves the endpoints
// ---------------------------------------------------------------------------

#[test]
fn deleting_a_node_takes_its_edges_and_deleting_an_edge_leaves_the_endpoints() {
    let g = graph();
    let report = g
        .incorporate_dyn(DynFragment::new([
            Decl::edge(edge(person(1), org(1), "works_at")),
            Decl::edge(edge(person(2), org(1), "works_at")),
            Decl::edge(edge(person(2), org(3), "works_at")),
        ]))
        .unwrap_or_else(|e| panic!("incorporate: {e}"));
    let p1_to_o1 = key(&g, person(1), org(1), "works_at");
    let p2_to_o1 = key(&g, person(2), org(1), "works_at");
    let p2_to_o3 = key(&g, person(2), org(3), "works_at");
    assert_eq!(
        report.edges,
        vec![p1_to_o1.clone(), p2_to_o1.clone(), p2_to_o3.clone()],
        "the report names the tuples, in declaration order"
    );
    assert_eq!(walk(&g, &person(2)).len(), 2);

    // ---- a node's delete cascades: both faces, the row, the segment ----
    let removed = g
        .retract_dyn(DynFragment::default().tap(|f| {
            f.delete_node(person(1));
        }))
        .unwrap_or_else(|e| panic!("retract: {e}"));
    assert_eq!(
        (removed.nodes, removed.edges, removed.memberships),
        (1, 1, 0),
        "one node, its one edge, no membership rows to sweep"
    );
    assert!(
        g.edge_dyn(&p1_to_o1).expect("read").is_none(),
        "the node took its edge's primary row with it"
    );
    assert!(
        walk(&g, &person(1)).is_empty(),
        "and its traversal entry: a node cannot be left with a dangling edge"
    );
    assert_eq!(
        walk(&g, &person(2)).len(),
        2,
        "the other node's edges are untouched"
    );
    assert_eq!(
        walk_in(&g, &org(1)).len(),
        1,
        "org 1's in-face lost exactly one"
    );

    // ---- an edge's delete leaves both endpoints standing ----
    let removed = g
        .retract_dyn(DynFragment::default().tap(|f| {
            f.delete_edge(p2_to_o1.clone());
        }))
        .unwrap_or_else(|e| panic!("retract: {e}"));
    assert_eq!((removed.nodes, removed.edges), (0, 1));
    assert!(g.edge_dyn(&p2_to_o1).expect("read").is_none());
    assert!(
        g.edge_dyn(&p2_to_o3).expect("read").is_some(),
        "the surviving edge is not collateral"
    );
    assert_eq!(
        walk(&g, &person(2))
            .iter()
            .map(|view| view.edge())
            .collect::<Vec<_>>(),
        vec![p2_to_o3.clone()],
        "person 2 is still an endpoint — of one edge now"
    );
    assert!(
        walk_in(&g, &org(1)).is_empty(),
        "org 1 is still an endpoint too — of nothing"
    );
    // A head nobody holds is nothing to do, not a refusal.
    let nothing = g
        .retract_dyn(DynFragment::default().tap(|f| {
            f.delete_edge(key(&g, person(9), org(9), "works_at"));
        }))
        .unwrap_or_else(|e| panic!("retract: {e}"));
    assert_eq!(
        (nothing.nodes, nothing.edges, nothing.memberships),
        (0, 0, 0)
    );
}

// ---------------------------------------------------------------------------
// 3. The traversal stops when the caller breaks
// ---------------------------------------------------------------------------

#[test]
fn a_traversal_reads_only_the_entries_the_caller_asks_for() {
    let g = graph();
    const WORKS: u64 = 40;
    const ADVISES: u64 = 10;
    let mut decls: Vec<Decl> = Vec::new();
    for id in 1..=WORKS {
        decls.push(Decl::edge(edge(person(1), org(id), "works_at")));
    }
    for id in 100..100 + ADVISES {
        decls.push(Decl::edge(edge(person(1), org(id), "advises")));
    }
    let report = g
        .incorporate_dyn(DynFragment::new(decls))
        .unwrap_or_else(|e| panic!("incorporate: {e}"));
    let works: Vec<EdgeKey> = report.edges[..WORKS as usize].to_vec();

    // The whole face, one entry per step.
    let mut stream = g.out_dyn(&person(1));
    let mut all = Vec::new();
    while let Some(view) = stream.next_view().expect("every far handle resolves") {
        all.push(view.edge());
    }
    assert_eq!(all.len() as u64, WORKS + ADVISES);
    assert_eq!(
        stream.pulled_count(),
        (WORKS + ADVISES) as usize,
        "a full walk reads the face exactly once"
    );
    // The steps ARE what the write reported — same tuples, no id in between.
    let mut reported = report.edges.clone();
    reported.sort_unstable();
    let mut walked = all.clone();
    walked.sort_unstable();
    assert_eq!(walked, reported, "one identity, two spellings of it");

    // ---- the caller breaks after three: the scan stops where it stands ----
    let mut stream = g.out_dyn(&person(1));
    for _ in 0..3 {
        assert!(stream.next_step().is_some());
    }
    let pulled = stream.pulled_count();
    assert_eq!(stream.step_count(), 3);
    assert!(
        pulled <= 4,
        "breaking after three must not read the {} entry face (read {pulled})",
        WORKS + ADVISES
    );
    drop(stream);

    // ---- predicate pushdown: same set, fewer entries ----
    let mut untyped = g.out_dyn(&person(1));
    while untyped.next_step().is_some() {}
    let untyped_pulled = untyped.pulled_count();

    let mut pushed = okm::pyo3_impl::EdgeStream::filtered(
        g.store_handle(),
        okm_core::model::document::ns_address(NS, 1).expect("the graph's address"),
        Direction::Out,
        person(1),
        "works_at",
        g.member_widths().clone(),
    )
    .expect("probe");
    assert!(pushed.filter_id().is_some(), "the pushdown names a face");
    let mut ids = Vec::new();
    while let Some(view) = pushed.next_view().expect("every far handle resolves") {
        ids.push(view.edge());
    }
    ids.sort_unstable();
    let mut want = works;
    want.sort_unstable();
    assert_eq!(
        ids, want,
        "the pushed-down walk answers exactly its predicate"
    );
    assert!(
        pushed.pulled_count() < untyped_pulled,
        "pushdown reads fewer entries ({} vs {untyped_pulled})",
        pushed.pulled_count()
    );

    // A predicate nobody interned answers empty, without opening a scan — not
    // "scan the whole face and discard".
    let mut unknown = okm::pyo3_impl::EdgeStream::filtered(
        g.store_handle(),
        okm_core::model::document::ns_address(NS, 1).expect("the graph's address"),
        Direction::Out,
        person(1),
        "never_written",
        g.member_widths().clone(),
    )
    .expect("a probe, not a fault");
    assert!(unknown.next_step().is_none());
    assert_eq!(
        unknown.pulled_count(),
        0,
        "and reads no entry only to throw it away"
    );
    assert_eq!(unknown.direction_of(), Direction::Out);
    assert!(
        unknown.error_text().is_none(),
        "an empty face is not a fault"
    );
}

// ---------------------------------------------------------------------------
// 4. `member_of` before and after a retract
// ---------------------------------------------------------------------------

#[test]
fn member_of_answers_before_and_after_a_retract() {
    let g = graph();
    let mut fragment = DynFragment::new([
        Decl::edge(edge(person(1), org(1), "works_at")),
        Decl::edge(edge(person(2), org(2), "works_at")),
        Decl::edge(edge(person(3), org(3), "works_at")),
    ]);
    fragment.cluster(Cluster::edges("community", Dict::new()));
    let report = g
        .incorporate_dyn(fragment)
        .unwrap_or_else(|e| panic!("incorporate: {e}"));
    let cluster = report.edge_sets[0].id;
    let keys = report.edges.clone();

    for key in &keys {
        assert!(
            g.edge_member_of_dyn(g.kind_id_dyn("community").expect("kind"), cluster, key)
                .expect("member_of"),
            "every edge of the batch is a member"
        );
    }
    assert!(
        !g.edge_member_of_dyn(
            g.kind_id_dyn("community").expect("kind"),
            cluster,
            &EdgeKey::new(person(4), keys[0].predicate, org(4)),
        )
        .expect("member_of"),
        "a tuple no cluster holds"
    );
    assert!(
        !g.edge_member_of_dyn(g.kind_id_dyn("event").expect("kind"), cluster, &keys[0])
            .expect("member_of"),
        "membership is per KIND — the same tuple on another kind is another cluster"
    );

    // One member leaves: the cluster survives on the other two, and the derived
    // faces follow the retract rather than the row they used to hold.
    let removed = g
        .retract_dyn(DynFragment::default().tap(|f| {
            f.delete_edge(keys[1].clone());
        }))
        .unwrap_or_else(|e| panic!("retract: {e}"));
    assert_eq!(removed.edges, 1);
    assert_eq!(removed.memberships, 1, "one membership row swept");
    assert!(
        !g.edge_member_of_dyn(g.kind_id_dyn("community").expect("kind"), cluster, &keys[1])
            .expect("member_of"),
        "the retracted edge is no longer a member"
    );
    assert!(
        g.edge_member_of_dyn(g.kind_id_dyn("community").expect("kind"), cluster, &keys[0])
            .expect("member_of"),
        "the others still are"
    );
    assert_eq!(
        g.edge_members_dyn(g.kind_id_dyn("community").expect("kind"), cluster)
            .expect("members"),
        vec![keys[0].clone(), keys[2].clone()]
    );
    assert_eq!(
        g.edge_count_dyn(g.kind_id_dyn("community").expect("kind"), cluster)
            .expect("count"),
        2,
        "the row's count was re-stamped"
    );
    assert!(
        g.edge_sets_of_dyn(&keys[1]).expect("edge sets").is_empty(),
        "the edge-first mirror lost the row too"
    );

    // A second retract drops it to ONE member — and the cluster keeps its row: a
    // scope is not an alias for the edges inside it, so the count is 1 rather
    // than the row leaving with the edge.
    let removed = g
        .retract_dyn(DynFragment::default().tap(|f| {
            f.delete_edge(keys[2].clone());
        }))
        .unwrap_or_else(|e| panic!("retract: {e}"));
    assert_eq!(removed.memberships, 1, "one membership row swept");
    assert!(
        g.edge_member_of_dyn(g.kind_id_dyn("community").expect("kind"), cluster, &keys[0])
            .expect("member_of"),
        "the remaining edge is still a member of a one-member cluster"
    );
    assert!(
        g.lookup_dyn(g.kind_id_dyn("community").expect("kind"), cluster)
            .expect("lookup")
            .is_some(),
        "the scope outlives its members"
    );
    assert_eq!(
        g.edge_members_dyn(g.kind_id_dyn("community").expect("kind"), cluster)
            .expect("members"),
        vec![keys[0].clone()]
    );
    assert_eq!(
        g.edge_count_dyn(g.kind_id_dyn("community").expect("kind"), cluster)
            .expect("count"),
        1,
        "the row's count is honest"
    );
}

// ---------------------------------------------------------------------------
// 5. `KeySet`: set algebra first, one fetch after
// ---------------------------------------------------------------------------

#[test]
fn a_key_set_intersects_then_fetches_in_one_call() {
    let g = graph();
    let report = g
        .incorporate_dyn(DynFragment::new([
            Decl::edge(edge(person(1), org(1), "works_at")),
            Decl::edge(edge(person(1), org(2), "works_at")),
            Decl::edge(edge(person(1), org(3), "works_at")),
            Decl::edge(edge(person(1), org(4), "works_at")),
            Decl::edge(edge(person(1), org(5), "works_at")),
        ]))
        .unwrap_or_else(|e| panic!("incorporate: {e}"));
    assert_eq!(report.edges.len(), 5, "five declarations, five heads");
    // A cluster over TWO of them — "which of this node's edges are in C" — by
    // re-asserting those two heads: on a live tuple a declaration adopts the
    // edge into the cluster instead of creating anything.
    let mut fragment = DynFragment::new([
        Decl::edge(edge(person(1), org(1), "works_at")),
        Decl::edge(edge(person(1), org(2), "works_at")),
    ]);
    fragment.cluster(Cluster::edges("community", Dict::new()));
    let grouped = g
        .incorporate_dyn(fragment)
        .unwrap_or_else(|e| panic!("cluster: {e}"));
    let cluster = grouped.edge_sets[0].id;
    let members = g
        .edge_members_dyn(g.kind_id_dyn("community").expect("kind"), cluster)
        .expect("members");

    // The walk's own face keys — the position okm-query's operators speak.
    let steps = walk(&g, &person(1));
    assert_eq!(steps.len(), 5);
    let all_keys: Vec<Vec<u8>> = steps.iter().map(|view| view.key.clone()).collect();
    let member_keys: Vec<Vec<u8>> = steps
        .iter()
        .filter(|view| members.contains(&view.edge()))
        .map(|view| view.key.clone())
        .collect();
    assert_eq!(member_keys.len(), 2, "the cluster holds two of the five");

    let all = KeySet::of(all_keys.clone());
    let grouped_keys = KeySet::of(member_keys.clone());
    assert_eq!(all.keys_ref().len(), 5);
    assert_eq!(grouped_keys.keys_ref().len(), 2);

    // Set algebra: one call each, no loop over keys in the caller.
    assert_eq!(
        all.intersect_dyn(&grouped_keys).keys_ref(),
        member_keys.as_slice()
    );
    assert_eq!(all.union_dyn(&grouped_keys).keys_ref(), all_keys.as_slice());
    assert_eq!(all.difference_dyn(&grouped_keys).keys_ref().len(), 3);
    assert_eq!(grouped_keys.intersect_dyn(&all).keys_ref().len(), 2);
    // A set is a set: input order and duplicates do not survive.
    assert_eq!(
        KeySet::of(vec![b"z".to_vec(), b"a".to_vec(), b"a".to_vec()]).keys_ref(),
        [b"a".to_vec(), b"z".to_vec()]
    );

    // ... then ONE fetch for the surviving rows, THROUGH the site the keys came
    // from: a graph's rows ARE its entries, so this arm reads the store and has
    // nothing to assemble.
    let site = g.row_site();
    let rows = all
        .intersect_dyn(&grouped_keys)
        .fetch_dyn(&site)
        .unwrap_or_else(|e| panic!("fetch: {e}"));
    assert_eq!(rows.len(), 2);
    for (key, value) in &rows {
        assert!(
            member_keys.contains(key),
            "the fetch answers the intersection"
        );
        // A member row (0x0b) carries no value — the key is the fact — while a
        // traversal row (0x06) carries the edge's payload. The intersection can
        // hold both kinds, so the value is whatever that entry row holds; the
        // claim worth asserting is the key, which the line above already does.
        let _ = value;
    }
    // The entry key states HANDLES (`[ns][slot][src_h 8][pred 2][dst_h 8]`), so
    // the far endpoint is one registry read away, never a slice of the key — the
    // edge row no longer carries a ref at all.
    let store = g.store_handle();
    let registry = Handles::new(
        &store,
        okm_core::model::document::ns_address(NS, 1).expect("the graph's address"),
    );
    let mut fetched_far: Vec<NodeRef> = rows
        .iter()
        .map(|(key, _)| {
            let tail = &key[key.len() - 18..];
            let dst = Handle::parse(&tail[10..]).expect("the row names a dst handle");
            registry
                .node(dst)
                .expect("the registry read")
                .expect("the far handle resolves")
        })
        .collect();
    fetched_far.sort_unstable();
    let mut want_far: Vec<NodeRef> = steps
        .iter()
        .filter(|view| member_keys.contains(&view.key))
        .map(|view| view.far.clone())
        .collect();
    want_far.sort_unstable();
    assert_eq!(fetched_far, want_far);

    // A key that is no longer in the store answers `None`, not a refusal.
    let stale = KeySet::of(vec![b"nope".to_vec()])
        .fetch_dyn(&site)
        .expect("fetch");
    assert_eq!(stale, vec![(b"nope".to_vec(), None)]);
}

/// A COLLECTION site answers the ASSEMBLED document, not the primary row.
///
/// The divergence this locks: `merge` and `#[ok_reduce]` put their names in the
/// dynamic segment, so the primary row is not the document. A fetch that
/// resolved its source to the bare engine (`store_of` → `store.get`) read the
/// primary row and answered a document with the merged names missing — the same
/// key set reading differently here than through Steel's `key-fetch!`, which has
/// always gone through `DynamicCollection::fetch`. One read path, one answer.
#[test]
fn a_collection_key_set_fetches_the_assembled_document() {
    let collection = Collection::with_store(Arc::new(MemEngine::new()), &doc_entry(), DOC_NS)
        .expect("a collection over the host engine");
    let pkey = 9u64.to_be_bytes().to_vec();

    // `id`/`count` are declared (the primary row); `label` is not, so the write
    // lands it in the dynamic segment — the exact shape a merge produces.
    let mut doc = Dict::new();
    doc.insert("id".into(), Variant::Uint(9));
    doc.insert("count".into(), Variant::Uint(3));
    doc.insert("label".into(), Variant::Str("merged".into()));
    collection
        .put_doc(&pkey, &doc, false)
        .unwrap_or_else(|e| panic!("collection put: {e}"));

    let rows = KeySet::of(vec![pkey.clone()])
        .fetch_dyn(&collection.row_site())
        .unwrap_or_else(|e| panic!("fetch: {e}"));
    assert_eq!(rows.len(), 1, "one key in, one row out");
    let (key, value) = &rows[0];
    assert_eq!(key, &pkey, "the answer is in key order, keyed by the pkey");
    let Some(KeyRowValue::Document(document)) = value else {
        panic!("a collection row is the assembled document, got {value:?}");
    };
    assert_eq!(
        document.get("count"),
        Some(&Variant::Uint(3)),
        "the declared field rides the primary row"
    );
    assert_eq!(
        document.get("label"),
        Some(&Variant::Str("merged".into())),
        "the merged field rides the DYNAMIC SEGMENT — a primary-row read cannot see it"
    );
    assert_eq!(
        Some(document.clone()),
        collection
            .fetch_doc(&pkey)
            .expect("the collection's own read"),
        "one read path: a key set's fetch and `Collection.fetch` answer the same document"
    );

    // A key with no row at a collection site is `None`, not an error: the key can
    // survive the algebra and then be gone (a normal race on a live store).
    let gone = KeySet::of(vec![42u64.to_be_bytes().to_vec()])
        .fetch_dyn(&collection.row_site())
        .expect("fetch");
    assert_eq!(gone, vec![(42u64.to_be_bytes().to_vec(), None)]);
}

// ---------------------------------------------------------------------------
// 6. The Python face (host-tests: the interpreter is linked)
// ---------------------------------------------------------------------------

#[cfg(feature = "host-tests")]
mod python_face {
    use super::*;
    use pyo3::prelude::*;
    use pyo3::types::{PyDict, PyList};

    fn node_dict<'py>(py: Python<'py>, ns: u16, key: u64) -> Bound<'py, PyDict> {
        let dict = PyDict::new(py);
        dict.set_item("ns", ns).unwrap();
        dict.set_item("key", key.to_be_bytes().to_vec()).unwrap();
        dict
    }

    fn edge_dict<'py>(
        py: Python<'py>,
        src: (u16, u64),
        dst: (u16, u64),
        predicate: &str,
    ) -> Bound<'py, PyDict> {
        let dict = PyDict::new(py);
        dict.set_item("src", node_dict(py, src.0, src.1)).unwrap();
        dict.set_item("dst", node_dict(py, dst.0, dst.1)).unwrap();
        dict.set_item("predicate", predicate).unwrap();
        dict
    }

    fn as_dict<'py>(obj: Bound<'py, PyAny>) -> Bound<'py, PyDict> {
        obj.cast_into::<PyDict>().unwrap()
    }

    /// The dict fragments, the iterator protocol and the `ValueError` mapping —
    /// the layer the plain tests above cannot reach, because it needs a GIL.
    #[test]
    fn the_verbs_and_the_iterator_answer_through_python() {
        Python::initialize();
        Python::attach(|py| {
            // One Bound handle: every call below is the SAME Python path a
            // script takes, not a Rust method with a nicer name.
            let g = Py::new(py, graph()).unwrap().into_bound(py);

            // ---- incorporate: dict in, id report out ----
            let fragment = PyDict::new(py);
            let edges = PyList::empty(py);
            edges
                .append(edge_dict(py, (0x10, 1), (0x11, 1), "works_at"))
                .unwrap();
            edges
                .append(edge_dict(py, (0x10, 1), (0x11, 2), "works_at"))
                .unwrap();
            fragment.set_item("edges", edges).unwrap();
            let cluster = PyDict::new(py);
            cluster.set_item("kind", "community").unwrap();
            let payload = PyDict::new(py);
            payload.set_item("label", "acme").unwrap();
            cluster.set_item("payload", payload).unwrap();
            fragment
                .set_item("clusters", PyList::new(py, [cluster]).unwrap())
                .unwrap();
            // The reducer is a dict of fields, not a callable (see the docstring).
            let fold = PyDict::new(py);
            fold.set_item("seen", 1).unwrap();
            fragment.set_item("reduce_edge", fold).unwrap();

            let report = as_dict(g.call_method1("incorporate", (fragment,)).unwrap());
            // ADR-0067: the report names the HEADS, not ids.
            let heads: Vec<Bound<'_, PyAny>> = report
                .get_item("edges")
                .unwrap()
                .unwrap()
                .cast_into::<PyList>()
                .unwrap()
                .iter()
                .collect();
            let hypers: Vec<(u16, u64)> = report
                .get_item("edge_sets")
                .unwrap()
                .unwrap()
                .extract()
                .unwrap();
            assert_eq!(heads.len(), 2);
            assert_eq!(hypers.len(), 1, "one cluster per declaration");
            let id_of = |i: usize| hypers[i].1;
            assert_eq!(
                heads[0]
                    .cast::<PyDict>()
                    .unwrap()
                    .get_item("predicate")
                    .unwrap()
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "works_at",
                "the report answers the predicate by NAME, so the head feeds back in"
            );
            assert!(
                report.get_item("edge_ids").unwrap().is_none(),
                "there is no edge id to report any more"
            );

            // ---- a mixed fragment is REFUSED, in the dynamic form's own words ----
            let mixed = PyDict::new(py);
            let deletes = PyList::empty(py);
            deletes.append(heads[0].clone()).unwrap();
            mixed.set_item("delete_edges", deletes).unwrap();
            let err = g
                .call_method1("incorporate", (mixed,))
                .expect_err("incorporate writes; a deletion is retract's verb");
            assert!(
                err.to_string().contains("retract's verb"),
                "the binding reports the Rust face's refusal: {err}"
            );
            // A declaration carries ATTRIBUTES (a head and nothing else is a
            // delete target), so this is the shape `retract` must refuse.
            let mixed = PyDict::new(py);
            let declares = PyList::empty(py);
            let declared = edge_dict(py, (0x10, 3), (0x11, 3), "works_at");
            declared.set_item("attrs", PyDict::new(py)).unwrap();
            declares.append(declared).unwrap();
            mixed.set_item("edges", declares).unwrap();
            let err = g
                .call_method1("retract", (mixed,))
                .expect_err("retract removes; a declaration is incorporate's verb");
            assert!(
                err.to_string().contains("incorporate's verb"),
                "and the symmetric one: {err}"
            );
            // A callable reducer is refused with the reason, not silently taken.
            let callable = PyDict::new(py);
            callable
                .set_item("reduce_edge", py.get_type::<PyList>())
                .unwrap();
            let err = g
                .call_method1("incorporate", (callable,))
                .expect_err("a callable would re-encode the payload per entry");
            assert!(err.to_string().contains("dict of fields"), "{err}");

            // ---- the traversal: a real iterator, and `pulled` proves it ----
            let walk = g.call_method1("out", (node_dict(py, 0x10, 1),)).unwrap();
            let first = as_dict(walk.call_method0("__next__").unwrap());
            assert!(
                first.get_item("edge_id").unwrap().is_none(),
                "a step has no id to carry — the head is the identity"
            );
            let first_head = as_dict(first.get_item("head").unwrap().unwrap());
            assert_eq!(
                first_head
                    .get_item("predicate")
                    .unwrap()
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "works_at"
            );
            // The boundary answers the ADDRESS, not the identity: `0x10` at layout 1 is `0x8010`.
            // A reference that comes back is fed in again as-is, so it has to name the range the
            // rows live in — an identity would be ambiguous the moment two generations are live.
            assert_eq!(
                as_dict(first_head.get_item("src").unwrap().unwrap())
                    .get_item("ns")
                    .unwrap()
                    .unwrap()
                    .extract::<u16>()
                    .unwrap(),
                0x8010
            );
            assert_eq!(
                as_dict(first_head.get_item("dst").unwrap().unwrap())
                    .get_item("ns")
                    .unwrap()
                    .unwrap()
                    .extract::<u16>()
                    .unwrap(),
                0x8011,
                "an out hop states the edge's own direction, not the walk's"
            );
            let far = as_dict(first.get_item("far").unwrap().unwrap());
            assert_eq!(
                far.get_item("ns")
                    .unwrap()
                    .unwrap()
                    .extract::<u16>()
                    .unwrap(),
                0x8011
            );
            assert!(
                first
                    .get_item("key")
                    .unwrap()
                    .unwrap()
                    .extract::<Vec<u8>>()
                    .unwrap()
                    .len()
                    > 8,
                "the step carries the face key — the position a KeySet speaks"
            );
            // The walk answers BOTH edges of the node's face, in entry order,
            // and only then trips the iterator protocol's StopIteration — the
            // thing that makes `for step in g.out(n)` terminate.
            let second = as_dict(walk.call_method0("__next__").unwrap());
            let second_head = as_dict(second.get_item("head").unwrap().unwrap());
            assert_eq!(
                as_dict(second_head.get_item("dst").unwrap().unwrap())
                    .get_item("key")
                    .unwrap()
                    .unwrap()
                    .extract::<Vec<u8>>()
                    .unwrap(),
                2u64.to_be_bytes().to_vec(),
                "the second hop ends at the second org"
            );
            let end = walk.call_method0("__next__");
            assert!(
                end.expect_err("a spent iterator answers StopIteration")
                    .is_instance_of::<pyo3::exceptions::PyStopIteration>(py),
                "exhaustion is StopIteration, not an error of ours"
            );
            assert_eq!(
                walk.getattr("pulled").unwrap().extract::<usize>().unwrap(),
                2
            );
            assert_eq!(
                walk.getattr("direction")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "out"
            );

            // `.by()` reopens on the predicate's own face — a NEW iterator.
            let narrowed = walk.getattr("by").unwrap().call1(("works_at",)).unwrap();
            let mut narrowed_count = 0;
            loop {
                match narrowed.call_method0("__next__") {
                    Ok(_) => narrowed_count += 1,
                    Err(e) if e.is_instance_of::<pyo3::exceptions::PyStopIteration>(py) => break,
                    Err(e) => panic!("unexpected error from a walk: {e}"),
                }
            }
            assert_eq!(narrowed_count, 2, "both edges carry the predicate");
            assert_eq!(
                narrowed
                    .getattr("pulled")
                    .unwrap()
                    .extract::<usize>()
                    .unwrap(),
                2
            );

            // ---- cluster reads take a HEAD and answer plain values ----
            assert!(g
                .call_method1("edge_member_of", ("community", 1u64, heads[1].clone()))
                .unwrap()
                .extract::<bool>()
                .unwrap());
            // The tuple spelling is accepted too — it is the same head.
            let tuple_head = (
                node_dict(py, 0x10, 1),
                node_dict(py, 0x11, 2),
                "works_at".to_string(),
            );
            assert!(
                g.call_method1("edge_member_of", ("community", 1u64, tuple_head.clone()))
                    .unwrap()
                    .extract::<bool>()
                    .unwrap(),
                "a 3-tuple head is the same identity as the dict"
            );
            let row = as_dict(g.call_method1("lookup", ("community", 1u64)).unwrap());
            assert_eq!(
                row.get_item("edge_count")
                    .unwrap()
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                2
            );
            let members = g.call_method1("edge_members", ("community", 1u64)).unwrap();
            assert_eq!(members.len().unwrap(), 2, "one head per member edge");
            assert_eq!(
                as_dict(members.get_item(0).unwrap())
                    .get_item("predicate")
                    .unwrap()
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "works_at",
                "a member is a head, not an id"
            );
            let refs = g.call_method1("edge_sets_of", (heads[0].clone(),)).unwrap();
            assert_eq!(refs.len().unwrap(), 1);

            // ---- a predicate nobody interned names no edge at all ----
            let unknown = edge_dict(py, (0x10, 9), (0x11, 9), "never_written");
            assert!(
                !g.call_method1("edge_member_of", ("community", 1u64, unknown.clone()))
                    .unwrap()
                    .extract::<bool>()
                    .unwrap(),
                "no face can hold an edge whose predicate was never interned"
            );
            assert_eq!(
                g.call_method1("edge_sets_of", (unknown.clone(),))
                    .unwrap()
                    .len()
                    .unwrap(),
                0
            );
            assert!(g
                .call_method1("edge", (unknown.clone(),))
                .unwrap()
                .is_none());
            let nowhere = PyDict::new(py);
            nowhere
                .set_item("delete_edges", PyList::new(py, [unknown]).unwrap())
                .unwrap();
            let removed = as_dict(g.call_method1("retract", (nowhere,)).unwrap());
            assert_eq!(
                removed
                    .get_item("edges")
                    .unwrap()
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                0,
                "a head nobody holds is nothing to do, not a refusal"
            );

            // ---- `edge` answers the head it was asked for ----
            let one = as_dict(g.call_method1("edge", (heads[1].clone(),)).unwrap());
            assert_eq!(
                one.get_item("predicate")
                    .unwrap()
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "works_at"
            );
            assert_eq!(
                one.get_item("attrs")
                    .unwrap()
                    .unwrap()
                    .cast::<PyDict>()
                    .unwrap()
                    .get_item("seen")
                    .unwrap()
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                1,
                "the reducer's fields are on the stored attributes"
            );

            // ---- KeySet: algebra inside one call, rows in the next ----
            let keys = PyList::empty(py);
            keys.append(first.get_item("key").unwrap().unwrap())
                .unwrap();
            let big = py.get_type::<KeySet>().call1((keys.clone(),)).unwrap();
            let small = py.get_type::<KeySet>().call1((keys,)).unwrap();
            let both = big.call_method1("__and__", (small,)).unwrap();
            let rows = both.call_method1("fetch", (g.clone(),)).unwrap();
            assert_eq!(rows.len().unwrap(), 1, "one key in, one row out");
        });
    }

    /// A cluster of ENTITIES through the binding: the declaration's `nodes`
    /// key, the four read verbs, and the `node_count` the row states
    /// (ADR-0068). No edge is written anywhere in this test.
    #[test]
    fn a_node_cluster_is_declared_and_read_through_python() {
        Python::initialize();
        Python::attach(|py| {
            let g = Py::new(py, graph()).unwrap().into_bound(py);

            let fragment = PyDict::new(py);
            let cluster = PyDict::new(py);
            cluster.set_item("kind", "community").unwrap();
            let nodes = PyList::empty(py);
            // Entities no edge touches: the declaration is the only reason they
            // are in the graph at all.
            nodes.append(node_dict(py, 0x10, 9)).unwrap();
            nodes.append(node_dict(py, 0x10, 10)).unwrap();
            cluster.set_item("nodes", nodes).unwrap();
            fragment
                .set_item("clusters", PyList::new(py, [cluster]).unwrap())
                .unwrap();
            let report = as_dict(g.call_method1("incorporate", (fragment,)).unwrap());
            let hypers: Vec<(u16, u64)> = report
                .get_item("node_sets")
                .unwrap()
                .unwrap()
                .extract()
                .unwrap();
            let id = hypers[0].1;

            // ---- the member list: one dict per entity, the node shape ----
            let members = g
                .call_method1("node_members", ("community", id))
                .unwrap()
                .cast_into::<PyList>()
                .unwrap();
            assert_eq!(members.len(), 2);
            let first = as_dict(members.get_item(0).unwrap());
            // The node dict answers the ADDRESS (`0x10` at layout 1 → `0x8010`), so a script can
            // feed it straight back into a verb.
            assert_eq!(
                first
                    .get_item("ns")
                    .unwrap()
                    .unwrap()
                    .extract::<u16>()
                    .unwrap(),
                0x8010
            );
            assert_eq!(
                first
                    .get_item("key")
                    .unwrap()
                    .unwrap()
                    .extract::<Vec<u8>>()
                    .unwrap(),
                9u64.to_be_bytes()
            );

            // ---- the point test, both answers ----
            assert!(g
                .call_method1("node_member_of", ("community", id, node_dict(py, 0x10, 9)))
                .unwrap()
                .extract::<bool>()
                .unwrap());
            assert!(!g
                .call_method1("node_member_of", ("community", id, node_dict(py, 0x10, 99)))
                .unwrap()
                .extract::<bool>()
                .unwrap());

            // ---- the count the row states, and the per-entity mirror ----
            assert_eq!(
                g.call_method1("node_count", ("community", id))
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                2
            );
            let mine = g
                .call_method1("node_sets_of", (node_dict(py, 0x10, 9),))
                .unwrap()
                .cast_into::<PyList>()
                .unwrap();
            assert_eq!(mine.len(), 1);
            assert_eq!(
                as_dict(mine.get_item(0).unwrap())
                    .get_item("id")
                    .unwrap()
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                id
            );
            let row = g.call_method1("lookup", ("community", id)).unwrap();
            assert_eq!(
                row.cast::<PyDict>()
                    .unwrap()
                    .get_item("node_count")
                    .unwrap()
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                2,
                "the row states both counts"
            );

            // ---- retracting the declaration leaves the entity alone ----
            let removal = PyDict::new(py);
            let entry = PyDict::new(py);
            entry.set_item("kind", "community").unwrap();
            entry.set_item("id", id).unwrap();
            let gone = PyList::empty(py);
            gone.append(node_dict(py, 0x10, 9)).unwrap();
            entry.set_item("nodes", gone).unwrap();
            removal
                .set_item("remove", PyList::new(py, [entry]).unwrap())
                .unwrap();
            g.call_method1("incorporate", (removal,)).unwrap();

            let left = g
                .call_method1("node_members", ("community", id))
                .unwrap()
                .cast_into::<PyList>()
                .unwrap();
            assert_eq!(left.len(), 1, "the declared row went, the other stayed");
            assert_eq!(
                g.call_method1("node_count", ("community", id))
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                1
            );
        });
    }
}
