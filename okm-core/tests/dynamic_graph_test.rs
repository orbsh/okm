//! Dynamic graph edges (ADR-0017 §4, second form): empty declarations,
//! attributes as nTLV frames in the dynamic segment (fixed face 0x01). The
//! byte-equality test against the fixed-ontology form is the drift lock — the
//! two forms MUST land identical bytes for the same edge.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::model::dynamic_graph::{DynEdge, DynGraph};
use okm_core::schema::CollectionSchema;
use okm_core::storage::VirtualStorage;
use okm_core::testing::TestStore;
use okm_core::{Decl, Fragment};
use okm_core::{
    DocumentEncode, EdgeHead, EdgeKey, Graph as StaticGraph, GraphEncode, KeyEncode, NodeRef,
};
use okm_value::{Dict, Variant};

const NS: u16 = 0x0190; // 400

fn node(ns: u16, key: u64) -> NodeRef {
    NodeRef::new(&ns.to_be_bytes(), &key.to_be_bytes())
}

/// The member tables' ADDRESSES, not their identities: `#[ok_ns(0x10)]` declares the table, and
/// the rows live one generation bit higher (ADR-0075 §2). A reference that carries the identity
/// names a range nothing was written to, which the typed graph refuses.
const PERSON: u16 = 0x8010;
const ORG: u16 = 0x8011;

fn person(id: u64) -> NodeRef {
    node(PERSON, id)
}

fn org(id: u64) -> NodeRef {
    node(ORG, id)
}

fn attrs(since: u16) -> Dict {
    let mut m = Dict::new();
    m.insert("since".to_string(), Variant::U64(since as u64));
    m
}

fn dyn_edge(src: NodeRef, dst: NodeRef, predicate: &str, since: u16) -> DynEdge {
    DynEdge {
        src,
        dst,
        predicate: predicate.into(),
        attrs: attrs(since),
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

#[derive(Clone, Default, KeyEncode)]
pub struct TeamId {
    pub id: u64,
}

#[derive(Clone, Default, DocumentEncode)]
#[ok_ns(0x12)]
#[ok_ref(TeamId)]
pub struct Team {}

/// The fixed-ontology twin: same ns, no declared payload fields — the
/// byte-equality counterpart of the empty dynamic declaration. Its member set
/// is GENERATED from the three node tables (ns 0x10/0x11/0x12).
#[derive(Clone, Default, GraphEncode)]
#[ok_ns(400)]
#[ok_nodes(Person, Org, Team)]
pub struct WorksAt {}

fn works_at_schema() -> CollectionSchema {
    CollectionSchema::of_graph::<WorksAt>()
}

/// A value a reader cannot follow is refused at the WRITE, not filed and then read as nothing.
///
/// The segment codec follows at most `okm_value::segment::MAX_DEPTH` levels; the writer had no
/// such bound, so an attribute nested past it was accepted and decoded to an empty value — the
/// edge kept its key and lost its attributes, which is indistinguishable from an edge whose
/// attributes were empty.
#[test]
fn an_attribute_nested_past_what_a_reader_follows_is_refused() {
    let store = TestStore::default();
    let mut g: DynGraph<_> = DynGraph::new(store.clone(), NS, works_at_schema());

    let mut deep = Dict::new();
    deep.insert("leaf".to_string(), Variant::U64(1));
    for _ in 0..(okm_value::segment::MAX_DEPTH + 1) {
        let mut next = Dict::new();
        next.insert("n".to_string(), Variant::Map(deep));
        deep = next;
    }
    let edge = DynEdge {
        src: person(1),
        dst: org(9),
        predicate: "works_at".to_string(),
        attrs: deep,
    };
    let text = g
        .link(&edge)
        .expect_err("a reader cannot follow it, so the writer refuses")
        .to_string();
    assert!(
        text.contains("nests") && text.contains(&format!("{}", okm_value::segment::MAX_DEPTH)),
        "the refusal names the bound: {text}"
    );

    // And nothing was filed: the same edge with ordinary attributes still lands.
    g.link(&dyn_edge(person(1), org(9), "works_at", 2020))
        .expect("a shallow attribute writes");
}

/// ADR-0075 §2 at the dynamic boundary: a node reference is an ADDRESS.
///
/// A dynamic caller hands over raw bytes, so it can name a member table by its IDENTITY — the
/// value the declaration carries — while the rows live one generation bit higher. The write, the
/// eager read and the lazy walk all have to say so: a mistake answered as "no edges" is
/// indistinguishable from an empty graph, and a graph whose edges are keyed by identity is an
/// empty graph to every reader that opens the address.
#[test]
fn a_dynamic_endpoint_named_by_identity_is_refused() {
    let store = TestStore::default();
    let mut g: DynGraph<_> = DynGraph::new(store.clone(), NS, works_at_schema());

    let by_identity = node(PERSON & okm_core::model::document::IDENTITY_MASK, 1);
    let by_address = person(1);
    assert_ne!(
        by_identity.ns_id(),
        by_address.ns_id(),
        "the identity and the address are different headers"
    );

    // WRITE: refused, and the message names both numbers so the caller can fix the reference.
    let text = g
        .link(&dyn_edge(by_identity.clone(), org(9), "works_at", 2020))
        .expect_err("an identity is not a node reference")
        .to_string();
    assert!(
        text.contains(&format!("0x{:04X}", by_identity.ns_id()))
            && text.contains(&format!("0x{:04X}", by_address.ns_id())),
        "the refusal names the identity and the address: {text}"
    );
    assert!(
        g.out_edges(&by_address)
            .expect("an address reads")
            .is_empty(),
        "the refused fragment left no row behind"
    );

    // EAGER READ: refused rather than answered as "no neighbours".
    g.out_edges(&by_identity)
        .expect_err("an identity has no face to read");
    g.in_edges(&by_identity)
        .expect_err("an identity has no face to read");

    // LAZY WALK: the fault travels in the stream, which is where a walk reports what ended it.
    let stream = g.out(&by_identity);
    assert!(
        stream.error().is_some(),
        "the walk carries the refusal instead of ending quietly"
    );

    // And the address form still works end to end.
    g.link(&dyn_edge(by_address.clone(), org(9), "works_at", 2020))
        .expect("an address writes");
    assert_eq!(g.out_edges(&by_address).expect("an address reads").len(), 1);
}

#[test]
fn dynamic_link_traverse_and_fetch_back() {
    let store = TestStore::default();
    let mut g: DynGraph<_> = DynGraph::new(store.clone(), NS, works_at_schema());

    let key = g
        .link(&dyn_edge(person(1), org(9), "works_at", 2020))
        .unwrap();
    // The writer's answer IS the identity: the tuple, with the predicate as the
    // vocabulary id it was interned at (ADR-0067).
    assert_eq!(key.src, person(1));
    assert_eq!(key.dst, org(9));

    assert_eq!(g.out_edges(&person(1)).unwrap(), vec![key.clone()]);
    assert_eq!(g.in_edges(&org(9)).unwrap(), vec![key.clone()]);
    assert_eq!(
        g.typed_out("works_at", &person(1)).unwrap(),
        vec![key.clone()]
    );
    assert_eq!(g.typed_in("works_at", &org(9)).unwrap(), vec![key.clone()]);
    assert_eq!(g.edges_of_predicate("works_at").unwrap(), vec![key.clone()]);
    assert_eq!(
        g.edge_at("works_at", &person(1), &org(9)).unwrap(),
        Some(key.clone()),
        "the identity lookup is one exact key"
    );
    // Unknown predicates scan empty (no face, no panic) — on a handle that
    // was never primed: the read itself loads the vocabulary.
    assert!(g.typed_out("owns", &person(1)).unwrap().is_empty());

    let back = g.get_edge(&key).unwrap().unwrap();
    assert_eq!(back.src, person(1));
    assert_eq!(back.dst, org(9));
    assert_eq!(back.predicate, "works_at");
    assert_eq!(back.attrs.get("since"), Some(&Variant::U64(2020)));

    // The predicate is listed from the predicate vocabulary (0x04), never from
    // the index faces, and attribute names never share its id space.
    assert_eq!(
        g.predicates().unwrap(),
        vec![(0u16, "works_at".to_string())]
    );
    assert_eq!(g.predicate_vocab_name(0).unwrap().unwrap(), "works_at");
}

#[test]
fn dynamic_unlink_removes_all_faces() {
    let store = TestStore::default();
    let mut g: DynGraph<_> = DynGraph::new(store.clone(), NS, works_at_schema());

    let first = g
        .link(&dyn_edge(person(1), org(9), "works_at", 2020))
        .unwrap();
    let second = g
        .link(&dyn_edge(person(2), org(9), "works_at", 2021))
        .unwrap();
    g.unlink(&first).unwrap();

    assert_eq!(g.out_edges(&person(1)).unwrap(), Vec::<EdgeKey>::new());
    assert_eq!(
        g.edges_of_predicate("works_at").unwrap(),
        vec![second.clone()]
    );
    assert!(g.get_edge(&first).unwrap().is_none());
    assert!(g.unlink(&first).is_err(), "double unlink errors");
    // The dynamic segment entry goes with it: no attribute frame survives.
    let mut dyn_key = NS.to_be_bytes().to_vec();
    okm_core::write_slot(&mut dyn_key, okm_core::index::DYNAMIC_SLOT);
    first.write(&mut dyn_key);
    assert!(store.get(&dyn_key).unwrap().is_none());
}

#[test]
fn a_reassertion_is_the_same_row_and_widths_come_from_the_declaration() {
    let store = TestStore::default();
    let mut g: DynGraph<_> = DynGraph::new(store.clone(), NS, works_at_schema());
    let first = g
        .link(&dyn_edge(person(1), org(9), "works_at", 2020))
        .unwrap();
    // Writing the same tuple again is writing the same row (ADR-0067) — there is
    // no number to collide over. The attribute segment is REPLACED, not merged.
    let again = g
        .link(&dyn_edge(person(1), org(9), "works_at", 2021))
        .unwrap();
    assert_eq!(again, first, "the tuple is the identity");
    assert_eq!(
        g.out_edges(&person(1)).unwrap(),
        vec![first.clone()],
        "one row, not two"
    );
    assert_eq!(
        g.get_edge(&first).unwrap().unwrap().attrs.get("since"),
        Some(&Variant::U64(2021)),
        "the second assertion's frame replaced the first's"
    );

    // Widths come from each member table's OWN declaration: a pkey that does
    // not match its table is refused, not smuggled in by a length prefix. The
    // `Team` table is keyed by a `u64`, so a 4-byte pkey in its ns is wrong.
    // `Team` is `#[ok_ns(0x12)] #[ok_layout(version = 1)]` — its rows are at 0x8012, and a
    // reference has to name the address (ADR-0075 §2).
    let wrong_width = NodeRef::new(&0x8012u16.to_be_bytes(), &7u32.to_be_bytes());
    let err = g
        .link(&dyn_edge(person(1), wrong_width, "joins", 2021))
        .unwrap_err();
    assert!(err.contains("byte(s) wide"), "unexpected error: {err}");

    // The declared width round-trips.
    let team = NodeRef::new(&0x8012u16.to_be_bytes(), &7u64.to_be_bytes());
    let joins = g
        .link(&dyn_edge(person(1), team.clone(), "joins", 2021))
        .unwrap();
    let back = g.get_edge(&joins).unwrap().unwrap();
    assert_eq!(back.dst.pkey, 7u64.to_be_bytes().to_vec());
    assert_eq!(g.in_edges(&team).unwrap(), vec![joins]);
}

#[test]
fn member_set_travels_in_the_schema_and_is_enforced() {
    // The declaration's member set reaches a runtime writer as DATA — the
    // half of a graph declaration the payload layout cannot carry.
    let schema = works_at_schema();
    assert_eq!(
        schema.members,
        vec![0x10, 0x11, 0x12],
        "WorksAtNode::NS_VALUES exported"
    );

    let store = TestStore::default();
    let mut g: DynGraph<_> = DynGraph::new(store.clone(), NS, schema);
    // ns 0x13 is nobody's collection in this graph: rejected at write, the same
    // way the static form's `E::Nodes` rejects it.
    let stranger = NodeRef::new(&0x13u16.to_be_bytes(), &1u64.to_be_bytes());
    let err = g
        .link(&dyn_edge(person(1), stranger, "works_at", 2020))
        .unwrap_err();
    assert!(err.contains("not a member"), "unexpected error: {err}");
    assert!(
        g.out_edges(&person(1)).unwrap().is_empty(),
        "nothing was written"
    );

    // Without a member set there is no width for any endpoint, so
    // `[src][pred][dst]` has no boundary to parse by (ADR-0067). The writer
    // refuses rather than guessing a length — an edge needs a declaration to
    // exist at all.
    let mut plain: DynGraph<_> = DynGraph::new(
        store.clone(),
        NS,
        CollectionSchema::of::<EdgeKey, WorksAt>(),
    );
    assert!(plain.schema().members.is_empty());
    assert!(plain.schema().member_widths.is_empty());
    let loose = NodeRef::new(&0x13u16.to_be_bytes(), &1u64.to_be_bytes());
    let err = plain
        .link(&dyn_edge(person(1), loose, "works_at", 2020))
        .unwrap_err();
    assert!(
        err.contains("declare it in the schema's member set"),
        "unexpected error: {err}"
    );
}

#[test]
#[should_panic(expected = "disagrees with the schema's declared ns")]
fn assembly_rejects_a_disagreeing_ns_pair() {
    // The pair comes from ONE declaration: an ns argument that disagrees
    // with the schema's own ns is rejected, never overridden.
    let store = TestStore::default();
    let _g: DynGraph<_> = DynGraph::new(store, NS + 1, works_at_schema());
}

#[test]
fn byte_equality_with_fixed_ontology_form() {
    // THE drift lock: the same edge written through the dynamic form and the
    // fixed-ontology form must land an identical entry set. Attribute frames
    // differ by declaration regime (nTLV in the dynamic segment vs declared
    // payload fields), so the lock covers an edge with NO attributes — the
    // shared wire is everything else, including the empty obj payload.
    let store_dyn = TestStore::default();
    let mut gd: DynGraph<_> = DynGraph::new(store_dyn.clone(), NS, works_at_schema());
    gd.link(&DynEdge {
        src: person(1),
        dst: org(9),
        predicate: "works_at".into(),
        attrs: Dict::new(),
    })
    .unwrap();

    let store_fix = TestStore::default();
    let mut gf: StaticGraph<_, WorksAt> = StaticGraph::open(store_fix.clone()).unwrap();
    let fragment = Fragment::<WorksAt>::new([Decl::edge(EdgeHead {
        src: person(1),
        dst: org(9),
        predicate: "works_at".into(),
    })]);
    gf.incorporate(fragment).unwrap();

    let collect = |store: &okm_core::testing::TestStore, prefix: &[u8]| -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for sfx in store
            .scan_suffix(prefix)
            .expect("a scan on a working store")
        {
            let mut full = prefix.to_vec();
            full.extend_from_slice(&sfx);
            out.push(full);
        }
        out
    };

    // Fixed faces (ADR-0030): one byte each, no counter.
    let face = |s: u8| [NS.to_be_bytes().as_slice(), &[s]].concat();
    for f in [0x00u8, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A] {
        let mut a = collect(&store_dyn, &face(f));
        let mut b = collect(&store_fix, &face(f));
        a.sort();
        b.sort();
        assert_eq!(a, b, "face {f:02X} must be byte-identical across forms");
    }
}

/// The graph holds its two vocabularies per handle. Its allocations commit
/// immediately (through the real store, not an edge batch), so a successful
/// `link` promotes them — otherwise every later write would probe the engine
/// once per name, for the life of the handle.
#[test]
fn link_promotes_its_vocabulary_allocations() {
    let store = TestStore::default();
    let mut g: DynGraph<_> = DynGraph::new(store, NS, works_at_schema());

    let first = g
        .link(&dyn_edge(person(1), org(9), "works_at", 2020))
        .unwrap();
    assert_eq!(g.vocab_pending(), 0, "an immediate commit is evidence");

    // The same names on a new edge allocate nothing, and leave nothing pending.
    // A re-assertion of the same tuple reuses them too.
    g.link(&dyn_edge(person(1), org(8), "works_at", 2021))
        .unwrap();
    assert_eq!(g.vocab_pending(), 0);
    g.link(&dyn_edge(person(1), org(9), "works_at", 2021))
        .unwrap();
    assert_eq!(g.vocab_pending(), 0, "a re-assertion interns nothing");
    let back = g.get_edge(&first).unwrap().unwrap();
    assert_eq!(back.predicate, "works_at");
    assert_eq!(back.attrs.get("since"), Some(&Variant::U64(2021)));
}

// ---- open from the store's meta row: the Document principle for graphs (ADR-0074) ----

#[test]
fn open_reads_the_member_set_from_meta_and_registers_capture() {
    use okm_core::changelog::{ChangelogConfig, ChangelogStore, table_dir};
    use okm_core::model::meta;

    let log = tempfile::tempdir().unwrap();
    let store = ChangelogStore::new(TestStore::default(), ChangelogConfig::new(log.path()));
    let schema = works_at_schema();

    // Seed the meta row the way a typed graph's attach would: the declaration as
    // data (member set + widths) at the table's address, generation bit included.
    let mut addr = NS.to_be_bytes();
    addr[0] |= (schema.layout_version & 1) << 7;
    let mut row = meta::ensure_layout(&store, &addr, schema.layout_version, [0u8; 16]).unwrap();
    row.set(meta::SCHEMA, schema.encode());
    meta::write(&store, &addr, &row).unwrap();

    // No compile-time enum is consulted: the width table comes from the stored bytes.
    let mut g: DynGraph<_> = DynGraph::open(store, NS).unwrap();
    assert_eq!(g.member_widths().pairs(), schema.member_widths);
    assert_eq!(g.schema().members, vec![0x10u16, 0x11, 0x12]);

    // Registration happened: the log knows the graph, so a write lands a segment in
    // its table directory (the truth half — edge row + predicate vocabulary).
    g.link(&dyn_edge(person(1), org(9), "works_at", 2020))
        .unwrap();
    let dir = table_dir(log.path(), &addr);
    assert!(
        std::fs::read_dir(&dir)
            .map(|d| d.count() > 0)
            .unwrap_or(false),
        "open registered the graph's plan, so the log captures its truth half"
    );
}

#[test]
fn open_refuses_a_graph_with_no_meta_row() {
    let store = TestStore::default();
    let err = DynGraph::open(store, NS)
        .err()
        .expect("a graph with no meta row is refused");
    assert!(err.contains("no meta row"), "{err}");
}

#[test]
fn typed_graph_open_seeds_meta_that_dyngraph_opens() {
    // The Document principle end to end: a typed graph's attach writes the declaration
    // as data, and a dynamic reader opens it from the store with no compile-time enum.
    let engine = TestStore::default();
    let _typed: StaticGraph<_, WorksAt> = StaticGraph::open(engine.clone()).unwrap();
    let dynamic: DynGraph<_> = DynGraph::open(engine.clone(), NS).unwrap();
    let schema = works_at_schema();
    assert_eq!(dynamic.member_widths().pairs(), schema.member_widths);
    assert_eq!(dynamic.schema().members, vec![0x10u16, 0x11, 0x12]);
}

#[test]
fn typed_graph_open_registers_capture() {
    use okm_core::changelog::{ChangelogConfig, ChangelogStore, table_dir};

    let log = tempfile::tempdir().unwrap();
    let store = ChangelogStore::new(TestStore::default(), ChangelogConfig::new(log.path()));
    let mut g: StaticGraph<_, WorksAt> = StaticGraph::open(store).unwrap();
    g.incorporate(Fragment::<WorksAt>::new([Decl::edge(EdgeHead {
        src: person(1),
        dst: org(9),
        predicate: "works_at".into(),
    })]))
    .unwrap();

    let mut addr = NS.to_be_bytes();
    addr[0] |= (works_at_schema().layout_version & 1) << 7;
    let dir = table_dir(log.path(), &addr);
    assert!(
        std::fs::read_dir(&dir)
            .map(|d| d.count() > 0)
            .unwrap_or(false),
        "a graph opened through attach is captured: its truth half reaches the log"
    );
}
