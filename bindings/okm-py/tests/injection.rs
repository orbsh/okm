// Gate: `cargo test --no-default-features --features host-tests` (the
// default wheel-posture test run skips this file — extension-module
// forbids linking libpython; reading a PyErr or calling the collection
// face needs the interpreter linked, the embedding case). Both flags are
// required: `--features host-tests` alone keeps extension-module on and
// the link fails. On a nix host the interpreter also has to be on the
// linker's path: `RUSTFLAGS=-L native=<python3-env>/lib`.

//! The host-injected face (ADR-0037 §1, Phase 4.16a) end to end: a
//! Collection built over an ENGINE THE HOST OWNS must (a) drive its
//! reads/writes through that engine — the realm's store, not a private
//! orphan — and (b) behave exactly like the embedded face (declared
//! index + preset reduce included). This is what the probe carrier's
//! python injection rides; the byte contract lives in the dynamic form,
//! already locked there — this test locks the BINDING wiring.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use okm::pyo3_impl::{Collection, Engine, Graph, Schema, Store};
use okm_value::{Dict, Variant as Value};
use pyo3::types::{PyAnyMethods, PyDict};

/// A host-owned in-memory engine behind the byte-level face (the realm
/// store's shape at this seam).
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
    // The face answers `Result<_, String>`: an engine that can fail says so, and the
    // binding's enum maps the string onto its own error. An in-memory map cannot fail, but
    // a fake that cannot fail is still obliged to speak the trait's language.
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

/// The `counters` shape the aura/nu fixtures declare: key `id` (U64),
/// hot field `count` (U64), one declared index `by_count`, one preset
/// reduce (count over all). Slot bases match the schema's `slots` block.
fn counters_entry() -> serde_json::Value {
    serde_json::json!({
        "schema": {
            "key_len": 8,
            "key_fields": [{"name": "id", "ty": "U64", "width": 8, "offset": 0, "tag": 0}],
            "layout_version": 1, "hot_width": 8,
            "hot_fields": [{"name": "count", "ty": "U64", "width": 8, "offset": 0, "tag": 0}],
            "cold_fields": [],
            "slots": {"primary": 0, "dynamic": 1, "field_vocab_id": 2, "field_vocab_name": 3,
                      "declared_index_base": 16384, "declared_reduce_base": 20480,
                      "junction_base": 12288}
        },
        "indexes": [{"name": "by_count", "slot": 16385, "fields": ["count"], "kind": "plain"}],
        "reduces": [{"name": "total", "slot": 20481, "group": [], "kind": "count"}]
    })
}

fn key_bytes(id: u64) -> Vec<u8> {
    id.to_be_bytes().to_vec()
}

fn doc(count: u64) -> Dict {
    let mut m = Dict::new();
    m.insert("id".into(), Value::Uint(count));
    m.insert("count".into(), Value::Uint(count));
    m
}

#[test]
fn injected_collection_writes_to_the_host_engine() {
    let engine = Arc::new(MemEngine::new());
    let coll = Collection::with_store(engine.clone(), &counters_entry(), 7).unwrap();

    // The host owns the engine — before any write it is empty; the
    // collection wrote NOTHING to a private store, it wrote HERE.
    assert_eq!(engine.len(), 0, "fresh host engine holds no rows");
    coll.put_doc(&key_bytes(1), &doc(10), false).unwrap();
    assert!(
        engine.len() > 0,
        "the put landed in the HOST engine, not an orphan store"
    );

    // Read-back through the injected engine.
    let back = coll.fetch_doc(&key_bytes(1)).unwrap().unwrap();
    assert_eq!(back.get("count"), Some(&Value::Uint(10)));
    assert!(coll.fetch_doc(&key_bytes(999)).unwrap().is_none());

    // Declared index routes through the same engine (plan wrote the
    // index entry, scan reads it): by_count prefix = 10u64 BE.
    let hits = coll.scan_doc(16385, &10u64.to_be_bytes()).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].get("id"), Some(&Value::Uint(1)));

    // Overwrite sweeps the stale index entry (10 → 11): the old prefix
    // finds nothing, the new one finds the key.
    coll.put_doc(&key_bytes(1), &doc(11), false).unwrap();
    assert!(coll
        .scan_doc(16385, &10u64.to_be_bytes())
        .unwrap()
        .is_empty());
    assert_eq!(coll.scan_doc(16385, &11u64.to_be_bytes()).unwrap().len(), 1);

    // Delete removes primary + index.
    coll.purge_doc(&key_bytes(1)).unwrap();
    assert!(coll.fetch_doc(&key_bytes(1)).unwrap().is_none());
    assert!(coll
        .scan_doc(16385, &11u64.to_be_bytes())
        .unwrap()
        .is_empty());
}

/// Dynamic-segment ints cross as `U64` when they fit, else `I64`: the segment already carries
/// signed ints (`Variant::Int`), and the binding used to extract every Python int as `u64`, refusing
/// negatives. Values outside both ranges still refuse.
/// ADR-0090 §1: the one-declared-field verbs run the schema coercion/encoding/plan path
/// in Rust with a single scalar across the boundary, and refuse tables with zero or
/// several payload fields.
#[test]
fn put_value_and_fetch_value_take_one_payload_field() {
    pyo3::Python::initialize();
    pyo3::Python::attach(|py| {
        let engine = Arc::new(MemEngine::new());
        let coll = Collection::with_store(engine, &counters_entry(), 7).unwrap();
        let handle = pyo3::Py::new(py, coll).unwrap().into_bound(py);
        let key = pyo3::types::PyBytes::new(py, &key_bytes(3));
        handle
            .call_method1("put_value", (key, 42u64))
            .expect("put_value on a one-payload table");
        let back = handle
            .call_method1(
                "fetch_value",
                (pyo3::types::PyBytes::new(py, &key_bytes(3)),),
            )
            .expect("fetch_value");
        assert_eq!(back.extract::<u64>().unwrap(), 42);
        assert!(handle
            .call_method1(
                "fetch_value",
                (pyo3::types::PyBytes::new(py, &key_bytes(4)),)
            )
            .expect("missing key answers None")
            .is_none());

        let two = okm_entry::assemble_entry_json(
            &serde_json::json!({
                "key": [["id", "u64"]],
                "document": [["a", "u64"], ["b", "u64"]]
            })
            .to_string(),
        )
        .unwrap();
        let two: serde_json::Value = serde_json::from_str(&two).unwrap();
        let coll = Collection::with_store(Arc::new(MemEngine::new()), &two, 7).unwrap();
        let handle = pyo3::Py::new(py, coll).unwrap().into_bound(py);
        let err = handle
            .call_method1(
                "put_value",
                (pyo3::types::PyBytes::new(py, &key_bytes(3)), 1u64),
            )
            .expect_err("two payload fields refuse the one-field verb");
        assert!(err.is_instance_of::<pyo3::exceptions::PyValueError>(py));
        assert!(err.to_string().contains("exactly one"), "{err}");
    });
}

#[test]
fn dynamic_ints_take_u64_or_i64() {
    pyo3::Python::initialize();
    pyo3::Python::attach(|py| {
        let engine = Arc::new(MemEngine::new());
        let coll = Collection::with_store(engine, &counters_entry(), 7).unwrap();
        let handle = pyo3::Py::new(py, coll).unwrap().into_bound(py);

        let values = pyo3::types::PyDict::new(py);
        values.set_item("count", 10u64).unwrap();
        values.set_item("delta", -7i64).unwrap();
        values.set_item("huge", u64::MAX).unwrap();
        let nested = pyo3::types::PyDict::new(py);
        nested.set_item("floor", i64::MIN).unwrap();
        values.set_item("nested", nested).unwrap();
        handle
            .call_method1(
                "put",
                (pyo3::types::PyBytes::new(py, &key_bytes(1)), values),
            )
            .expect("put with signed and unsigned dynamic ints");

        let back = handle
            .call_method1("fetch", (pyo3::types::PyBytes::new(py, &key_bytes(1)),))
            .expect("fetch");
        let back = back.cast::<pyo3::types::PyDict>().unwrap();
        assert_eq!(
            back.get_item("delta").unwrap().extract::<i64>().unwrap(),
            -7
        );
        assert_eq!(
            back.get_item("huge").unwrap().extract::<u64>().unwrap(),
            u64::MAX
        );
        let nested_value = back.get_item("nested").unwrap();
        let nested = nested_value.cast::<pyo3::types::PyDict>().unwrap();
        assert_eq!(
            nested.get_item("floor").unwrap().extract::<i64>().unwrap(),
            i64::MIN
        );

        let beyond = pyo3::types::PyModule::import(py, "builtins")
            .unwrap()
            .call_method1("int", ("18446744073709551616",))
            .unwrap();
        let out_of_range = pyo3::types::PyDict::new(py);
        out_of_range.set_item("count", 1u64).unwrap();
        out_of_range.set_item("beyond", beyond).unwrap();
        let err = handle
            .call_method1(
                "put",
                (pyo3::types::PyBytes::new(py, &key_bytes(2)), out_of_range),
            )
            .expect_err("an int beyond u64 and i64 refuses");
        assert!(err.is_instance_of::<pyo3::exceptions::PyTypeError>(py));
        assert!(err.to_string().contains("out of range"), "{err}");
    });
}

#[test]
fn injected_reduce_preset_accums_in_the_host_engine() {
    let engine = Arc::new(MemEngine::new());
    let coll = Collection::with_store(engine.clone(), &counters_entry(), 7).unwrap();
    // Two puts fold the count preset once each — the accumulator is an
    // engine row (group bytes = u64 BE count == 2).
    coll.put_doc(&key_bytes(1), &doc(5), false).unwrap();
    coll.put_doc(&key_bytes(2), &doc(7), false).unwrap();
    // The count group entry key: [ns][slot BE][group segment=empty].
    let mut ek = vec![0u8, 7];
    ek.extend_from_slice(&20481u16.to_be_bytes());
    let acc = engine
        .get(&ek)
        .unwrap()
        .expect("the preset reduce wrote its accumulator to the host engine");
    assert_eq!(u64::from_be_bytes(acc.as_slice().try_into().unwrap()), 2);
    // Unfold on delete brings it back to 1 (Count is reversible).
    coll.purge_doc(&key_bytes(1)).unwrap();
    let acc = engine.get(&ek).unwrap().unwrap();
    assert_eq!(u64::from_be_bytes(acc.as_slice().try_into().unwrap()), 1);
}

#[test]
fn bad_declaration_is_an_error_not_a_silent_empty() {
    // Reading a PyErr's message needs the interpreter (Display walks
    // the Python exception) — the only test here that inspects one.
    pyo3::Python::initialize();
    let engine = Arc::new(MemEngine::new());
    // A func index cannot be built from data (needs a host callable).
    let entry = serde_json::json!({
        "schema": counters_entry()["schema"].clone(),
        "indexes": [{"name": "f", "slot": 16385, "fields": [], "kind": "func"}]
    });
    let err = match Collection::with_store(engine, &entry, 7) {
        Err(e) => e,
        Ok(_) => panic!("a func index must not build from data"),
    };
    assert!(err.to_string().contains("host callable"), "{err}");
    // A bad schema JSON is an error value too.
    let garbage = serde_json::json!({"schema": {"nope": 1}});
    assert!(Collection::with_store(Arc::new(MemEngine::new()), &garbage, 7).is_err());
}

// ---------------------------------------------------------------------------
// ADR-0088: declaration authority follows the store's owner
// ---------------------------------------------------------------------------

/// The refusal sentence every borrowed-handle declaration verb carries.
const OWNER_REFUSAL: &str = "belongs to the host that owns the store";

/// A handle over a host-owned engine is BORROWED: the seven declaration verbs
/// refuse with `ValueError` naming the owner, while reads stay allowed and the
/// refused calls write nothing into the host engine.
#[test]
fn borrowed_collection_refuses_its_declaration_verbs() {
    pyo3::Python::initialize();
    pyo3::Python::attach(|py| {
        let engine = Arc::new(MemEngine::new());
        let coll = Collection::with_store(engine.clone(), &counters_entry(), 7).unwrap();
        let handle = pyo3::Py::new(py, coll).unwrap().into_bound(py);

        let calls = [
            (
                "add_func_index",
                handle.call_method1("add_func_index", (16386u16, py.None())),
            ),
            (
                "add_partial_index",
                handle.call_method1("add_partial_index", (16387u16, vec!["count"], py.None())),
            ),
            (
                "add_path_index",
                handle.call_method1("add_path_index", (16388u16, "note")),
            ),
            (
                "add_reduce",
                handle.call_method1("add_reduce", (0x5001u16, Vec::<String>::new(), py.None())),
            ),
            ("ensure_layout", handle.call_method0("ensure_layout")),
            (
                "set_meta",
                handle.call_method1("set_meta", ("build", vec![1u8])),
            ),
            ("rebuild_faces", handle.call_method0("rebuild_faces")),
        ];
        for (verb, outcome) in calls {
            match outcome {
                Ok(_) => panic!("{verb} must refuse on a borrowed handle"),
                Err(err) => {
                    assert!(
                        err.is_instance_of::<pyo3::exceptions::PyValueError>(py),
                        "{verb}: {err}"
                    );
                    let text = err.to_string();
                    assert!(text.contains(verb), "{verb}: {text}");
                    assert!(text.contains(OWNER_REFUSAL), "{verb}: {text}");
                }
            }
        }

        // Reads stay allowed: the store answers for itself.
        assert!(handle
            .call_method0("meta")
            .expect("meta is a read")
            .is_none());
        assert!(handle
            .call_method0("faces_status")
            .expect("faces_status is a read")
            .is_instance_of::<pyo3::types::PyDict>());
        assert_eq!(engine.len(), 0, "the refused declarations wrote nothing");
    });
}

/// `Graph.from_collection` is itself a declaration, so both spellings — with
/// the collection's schema and with an explicit one — are refused on a
/// borrowed collection.
#[test]
fn graph_from_collection_requires_an_owned_collection() {
    pyo3::Python::initialize();
    pyo3::Python::attach(|py| {
        let engine = Arc::new(MemEngine::new());
        let borrowed = Collection::with_store(engine, &counters_entry(), 7).unwrap();
        let borrowed = pyo3::Py::new(py, borrowed).unwrap().into_bound(py);
        let graph_type = py.get_type::<Graph>();
        let schema = py
            .get_type::<Schema>()
            .call1((counters_entry()["schema"].to_string(),))
            .expect("a schema object");

        let err = graph_type
            .call_method1("from_collection", (borrowed.clone(),))
            .expect_err("a borrowed collection cannot assemble a graph");
        assert!(err.is_instance_of::<pyo3::exceptions::PyValueError>(py));
        assert!(err.to_string().contains(OWNER_REFUSAL), "{err}");

        let err = graph_type
            .call_method1("from_collection", (borrowed.clone(), schema))
            .expect_err("an explicit schema does not make the collection owned");
        assert!(err.to_string().contains(OWNER_REFUSAL), "{err}");
    });
}

/// The owned constructor keeps the full surface, and `open` inherits the
/// SOURCE handle's provenance: an opened handle over a host's store is still
/// borrowed even though the host stamped the declaration row.
#[test]
fn owned_and_opened_handles_follow_the_stores_owner() {
    pyo3::Python::initialize();
    pyo3::Python::attach(|py| {
        let schema = py
            .get_type::<Schema>()
            .call1((counters_entry()["schema"].to_string(),))
            .expect("a schema object");
        let coll_type = py.get_type::<Collection>();

        // Collection(schema, ns) creates its own store: the declaring writer.
        let owned = coll_type
            .call1((schema.clone(), 7u16))
            .expect("an owned collection");
        owned
            .call_method1("add_path_index", (16388u16, "note"))
            .expect("an owned handle declares");
        let owned_graph = py
            .get_type::<Graph>()
            .call_method1("from_collection", (owned.clone(),))
            .expect("from_collection accepts an owned collection");
        let owned_graph = owned_graph
            .extract::<pyo3::Py<Graph>>()
            .expect("a Graph handle");
        assert!(
            owned_graph.borrow(py).is_owned(),
            "from_collection inherits the owned collection's provenance"
        );

        // The host stamps through its own plain-Rust face; an opened handle over
        // that store is borrowed and inherits the refusal. `open` compares the
        // stored schema's declared ns against the stored row's, so the schema
        // names the table it describes.
        let engine = Arc::new(MemEngine::new());
        let mut entry = counters_entry();
        entry["schema"]["ns_prefix"] = serde_json::json!([0, 7]);
        let borrowed = Collection::with_store(engine, &entry, 7).unwrap();
        borrowed
            .ensure_layout_doc()
            .expect("the host declares its own store");
        let borrowed = pyo3::Py::new(py, borrowed).unwrap().into_bound(py);
        let opened = coll_type
            .call_method1("open", (borrowed.clone(), 7u16))
            .expect("open reads the stored declaration");
        let err = opened
            .call_method0("ensure_layout")
            .expect_err("an opened handle over a host store is borrowed");
        assert!(err.to_string().contains(OWNER_REFUSAL), "{err}");
        assert!(opened
            .call_method0("meta")
            .expect("meta is a read")
            .is_instance_of::<pyo3::types::PyDict>());
    });
}

// ---------------------------------------------------------------------------
// ADR-0089: the binding opens okm-core's own engines
// ---------------------------------------------------------------------------

fn schema_object<'py>(py: pyo3::Python<'py>, json: &str) -> pyo3::Bound<'py, pyo3::PyAny> {
    py.get_type::<Schema>()
        .call1((json,))
        .expect("a schema object")
}

fn open_store<'py>(
    py: pyo3::Python<'py>,
    engine: &str,
    path: &str,
) -> pyo3::Bound<'py, pyo3::PyAny> {
    let t = py.get_type::<Store>();
    match engine {
        "fjall" => t.call_method1("fjall", (path,)),
        "redb" => t.call_method1("redb", (path,)),
        other => panic!("unknown engine {other}"),
    }
    .unwrap_or_else(|e| panic!("{engine} open {path}: {e}"))
}

/// A `Store` the binding opened is OWNED: a `Collection(store, schema, ns)` over
/// it keeps the full declaration surface, a second collection on the same store
/// shares its keyspace (different ns is a different table), and `Collection.open`
/// accepts the `Store` as its source. The two constructor shapes of `Graph` both
/// stay owned as well.
#[test]
fn a_store_handle_is_owned_and_shares_its_keyspace() {
    pyo3::Python::initialize();
    pyo3::Python::attach(|py| {
        let schema = schema_object(py, &counters_entry()["schema"].to_string());

        let store = py
            .get_type::<Store>()
            .call_method0("ephemeral")
            .expect("the ephemeral store opens");
        let coll_type = py.get_type::<Collection>();
        let coll = coll_type
            .call1((store.clone(), schema.clone(), 7u16))
            .expect("a collection over the store");
        coll.call_method1("add_path_index", (16388u16, "note"))
            .expect("an owned handle over a Store declares");
        let pkey = 1u64.to_be_bytes().to_vec();
        let doc = PyDict::new(py);
        doc.set_item("id", 1u64).unwrap();
        doc.set_item("count", 42u64).unwrap();
        coll.call_method1("put", (pkey.clone(), doc))
            .expect("the write");

        // Same store, another ns: a different table — no row at that key.
        let other = coll_type
            .call1((store.clone(), schema.clone(), 8u16))
            .expect("a second collection over the same store");
        assert!(other
            .call_method1("fetch", (pkey.clone(),))
            .expect("the read")
            .is_none());

        // `open` over a Store reads the declaration the writer stamped, and the
        // opened handle is owned (the Store is the binding's). The schema names
        // the table it describes, because `open` compares the stored schema's ns
        // against the row's.
        let mut entry = counters_entry();
        entry["schema"]["ns_prefix"] = serde_json::json!([0, 7]);
        let declared = schema_object(py, &entry["schema"].to_string());
        let stamped_store = py
            .get_type::<Store>()
            .call_method0("ephemeral")
            .expect("a second ephemeral store");
        let writer = coll_type
            .call1((stamped_store.clone(), declared, 7u16))
            .expect("a collection over the store");
        writer
            .call_method1("add_path_index", (16390u16, "note"))
            .expect("an owned handle declares");
        writer.call_method0("ensure_layout").expect("the stamp");
        let opened = coll_type
            .call_method1("open", (stamped_store, 7u16))
            .expect("open reads the stored declaration");
        opened
            .call_method1("add_path_index", (16389u16, "note"))
            .expect("an opened handle over a Store is owned");

        // The Graph constructors take both shapes and are owned.
        let graph_type = py.get_type::<Graph>();
        for g in [
            graph_type
                .call1((schema.clone(), 9u16))
                .expect("Graph(schema, ns)"),
            graph_type
                .call1((store.clone(), schema.clone(), 10u16))
                .expect("Graph(store, schema, ns)"),
        ] {
            let g: pyo3::Py<Graph> = g.extract().expect("a Graph");
            assert!(g.borrow(py).is_owned(), "both Graph shapes are owned");
        }
    });
}

/// A `Store.fjall(path)` / `Store.redb(path)` sits on okm-core's durable engine:
/// the declaration is allowed (owned), and the row written through it survives
/// dropping every handle and reopening the path.
#[test]
fn a_store_on_a_core_engine_persists() {
    pyo3::Python::initialize();
    pyo3::Python::attach(|py| {
        let dir = tempfile::tempdir().expect("tempdir");
        let fjall_dir = dir.path().join("fjall-store");
        std::fs::create_dir_all(&fjall_dir).expect("fjall dir");
        let redb_path = dir.path().join("okm.redb");
        for (engine, path) in [("fjall", fjall_dir), ("redb", redb_path)] {
            let path = path.to_str().expect("utf8 path").to_string();
            let schema = schema_object(py, &counters_entry()["schema"].to_string());
            let pkey = 1u64.to_be_bytes().to_vec();
            {
                let store = open_store(py, engine, &path);
                let coll = py
                    .get_type::<Collection>()
                    .call1((store.clone(), schema.clone(), 7u16))
                    .expect("a collection over the store");
                coll.call_method1("add_path_index", (16388u16, "note"))
                    .expect("an owned handle declares");
                let doc = PyDict::new(py);
                doc.set_item("id", 1u64).unwrap();
                doc.set_item("count", 10u64).unwrap();
                coll.call_method1("put", (pkey.clone(), doc))
                    .expect("the write");
                let r: pyo3::Py<Collection> = coll.extract().expect("a Collection");
                assert_eq!(
                    r.borrow(py)
                        .fetch_doc(&pkey)
                        .expect("fetch")
                        .and_then(|m| m.get("count").cloned()),
                    Some(Value::Uint(10))
                );
            }
            // Every handle is dropped: the row is on disk, not in a handle.
            let store = open_store(py, engine, &path);
            let coll = py
                .get_type::<Collection>()
                .call1((store.clone(), schema, 7u16))
                .expect("a collection over the reopened store");
            let r: pyo3::Py<Collection> = coll.extract().expect("a Collection");
            assert_eq!(
                r.borrow(py)
                    .fetch_doc(&pkey)
                    .expect("fetch")
                    .and_then(|m| m.get("count").cloned()),
                Some(Value::Uint(10)),
                "{engine}: the row survives dropping every handle"
            );
        }
    });
}
