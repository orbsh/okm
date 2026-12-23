//! PyO3 bridge for the ADR-0022 semantic surfaces: a Python-owned
//! DynamicCollection (embedded mode — Python is the only writer) with
//! binding-time registration of host callables.
//!
//! - `ByteReduce` subclass → `ReduceSpec` (seed/fold/unfold mirror the
//!   typed `ReduceLogic` + `ReduceCodec: Default` pair).
//! - `add_func_index(slot, func, includes=[])` / `add_partial_index(slot,
//!   fields, admits, includes=[])` — callables receive the decoded
//!   document dict and return encoded bytes / bool.
//!
//! - `Graph` — the dynamic graph's SECOND face over the same store
//!   (ADR-0017 §4): `incorporate` / `retract` take fragment dicts, the
//!   cluster reads answer plain values, `out`/`inn`/`walk` hand back a
//!   lazily-driven `EdgeStream`, and `KeySet` keeps the two-step
//!   semantics (set algebra first, one fetch after) instead of
//!   degenerating into loops over ids — a thin `#[pyclass]` over
//!   `okm_core::KeySet` (the container) and `okm_query::HeldSets` (the
//!   algebra), so the Steel binding holds the same two rather than a copy
//!   of either. Its layout knowledge stays in the dynamic form: this file
//!   drives the cursor and never re-derives a key shape.
//!
//! Errors cross as Python ValueError (dynamic-side discipline: errors
//! are ordinary input).
pub mod pyo3_impl {
    use okm_core::model::access_method::{AccessMethod, AccessMethodKind};
    use okm_core::model::byte_reduce::ByteReduce;
    use okm_core::model::dynamic_cluster::{
        Cluster, ClusterRef, Decl, DynFragment, Kind, RetractReport, WriteReport,
    };
    use okm_core::model::dynamic_graph::DynEdge;
    use okm_core::model::dynamic_graph::DynGraph;
    use okm_core::model::graph::EdgeStep;
    use okm_core::model::key::KeySet as SharedKeySet;
    use okm_core::storage::VirtualStorage;
    use okm_core::{Direction, EdgeKey, Handle, Members, NodeRef};
    use okm_core::{EdgeSet, NodeSet};
    use okm_query::HeldSets;
    use okm_value::{Dict, Variant as Value};
    use pyo3::exceptions::{PyTypeError, PyValueError};
    use pyo3::prelude::*;
    use pyo3::Py;
    use std::sync::{Arc, Mutex};

    /// Convert a Dict (decoded document) into a Python dict.
    fn map_to_dict<'py>(py: Python<'py>, m: &Dict) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        let d = pyo3::types::PyDict::new(py);
        for (k, v) in m {
            d.set_item(k, value_to_py(py, v)?)?;
        }
        Ok(d)
    }

    /// Value → python object: every Variant arm directly, Map through a dict
    /// and Array through a list (no clone, no throwaway wrapper map).
    fn value_to_py<'py>(py: Python<'py>, v: &Value) -> PyResult<Py<PyAny>> {
        use okm_core::acc::Value as AccValue;
        Ok(match v.as_acc() {
            AccValue::Uint(x) => x.into_pyobject(py)?.unbind().into_any(),
            AccValue::Int(x) => x.into_pyobject(py)?.unbind().into_any(),
            AccValue::Float(x) => x.into_pyobject(py)?.unbind().into_any(),
            AccValue::Bool(x) => pyo3::types::PyBool::new(py, *x)
                .to_owned()
                .unbind()
                .into_any(),
            AccValue::Null => py.None(),
            AccValue::Str(s) => s.into_pyobject(py)?.unbind().into_any(),
            AccValue::Bytes(b) => b.into_pyobject(py)?.unbind().into_any(),
            AccValue::Map(_) => map_to_dict(
                py,
                v.as_map()
                    .ok_or_else(|| pyo3::exceptions::PyRuntimeError::new_err("map has no map view"))?,
            )?
            .into_any()
            .unbind(),
            AccValue::List(items) => {
                let list = pyo3::types::PyList::empty(py);
                for item in items {
                    list.append(value_to_py(py, okm_value::Variant::from_ref(item))?)?;
                }
                list.into_any().unbind()
            }
        })
    }

    /// The value types a path-index entry can encode (ADR-0029): the fixed
    /// unsigned widths, `str`, and fixed-width bytes. Everything else is refused
    /// at declaration — a face that can never produce an entry answers nothing,
    /// silently, forever.
    fn path_value_type(name: &str) -> PyResult<okm_core::field::FieldType> {
        Ok(match name {
            "u8" => okm_core::field::FieldType::U8,
            "u16" => okm_core::field::FieldType::U16,
            "u32" => okm_core::field::FieldType::U32,
            "u64" => okm_core::field::FieldType::U64,
            "str" => okm_core::field::FieldType::Str,
            "fixed" => okm_core::field::FieldType::FixedBytes,
            other => {
                return Err(PyValueError::new_err(format!(
                    "path index value type must be u8/u16/u32/u64/str/fixed, got {other}"
                )));
            }
        })
    }

    fn call_err(e: PyErr) -> String {
        e.to_string()
    }

    fn py_to_string(py: Python<'_>, err: PyErr) -> String {
        let v = err.value(py);
        v.str().map(|s| s.to_string()).unwrap_or_default()
    }

    /// The Python `ByteReduce` subclass held as a Rust-side trait object.
    struct PyReduce {
        obj: Py<PyAny>,
    }

    impl ByteReduce for PyReduce {
        fn seed(&self) -> Result<Vec<u8>, String> {
            Python::attach(|py| {
                self.obj
                    .call_method(py, "seed", (), None)
                    .and_then(|b| b.extract::<Vec<u8>>(py))
                    .map_err(|e| format!("reduce seed: {}", py_to_string(py, e)))
            })
        }

        fn fold(&self, acc: &mut Vec<u8>, key: &Dict, document: &Dict) -> Result<(), String> {
            Python::attach(|py| self.apply(py, "fold", acc, key, document))
        }

        fn unfold(&self, acc: &mut Vec<u8>, key: &Dict, document: &Dict) -> Result<(), String> {
            Python::attach(|py| self.apply(py, "unfold", acc, key, document))
        }
    }

    impl PyReduce {
        fn apply(
            &self,
            py: Python<'_>,
            method: &str,
            acc: &mut Vec<u8>,
            key: &Dict,
            document: &Dict,
        ) -> Result<(), String> {
            let py_acc = pyo3::types::PyByteArray::new(py, acc);
            // ADR-0024: the host callable sees the DECODED key dict — one
            // object model, never bytes.
            let py_key = map_to_dict(py, key).map_err(call_err)?;
            let doc = map_to_dict(py, document).map_err(call_err)?;
            self.obj
                .call_method(py, method, (py_acc.clone(), py_key, doc), None)
                .map_err(|e| format!("reduce {method}: {}", py_to_string(py, e)))?;
            *acc = py_acc.to_vec();
            Ok(())
        }
    }

    /// The injected engine face + the one-executor enum (ADR-0037 4.16a)
    /// RE-EXPORTED from `okm-entry` — the single source shared with
    /// okm-steel's Collection face (4.16b); a binding re-implementing
    /// it is the layout-fork the user rejected.
    pub use okm_entry::{Engine, EngineBox};

    /// The Rust schema assembler (ADR-0091) as a plain Rust entry point for hosts
    /// that embed OKM_SCHEMA_PY without the Python extension module (effector's
    /// Python carrier binds it as `_okm_assemble_entry`).
    pub fn assemble_entry_json(declaration: &str) -> Result<String, String> {
        okm_entry::assemble_entry_json(declaration)
    }

    /// The plan receipts the remote face ships: (frame bytes, [(group key,
    /// new acc)]) — named once for the two plan methods' signatures.
    type PlanReceipt = (Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>);

    /// A table's meta record (ADR-0043) → `{name: bytes}`: the one shape all
    /// three verbs answer with, so `ensure_layout`, `meta` and `set_meta`
    /// cannot drift apart.
    fn meta_to_py(py: Python<'_>, meta: &okm_core::TableMeta) -> PyResult<Py<PyAny>> {
        let dict = pyo3::types::PyDict::new(py);
        for (name, value) in meta.iter() {
            dict.set_item(name, value)?;
        }
        Ok(dict.unbind().into_any())
    }

    /// The ADDRESS of a table at `ns` under the declaration's layout: the plain ns
    /// with the generation bit (ADR-0075 §2). Every face a binding opens — edge
    /// faces, the handle registry, vocabularies, reduce rows — lives at the address;
    /// a handle built from the plain ns reads a range no writer touched.
    fn addr_of(ns: u16, schema: &okm_core::schema::CollectionSchema) -> PyResult<[u8; 2]> {
        okm_core::model::document::ns_address(ns, u16::from(schema.layout_version))
            .map_err(PyValueError::new_err)
    }

    /// Who owns the store a handle sits on (ADR-0088). A handle the binding
    /// created (`Collection::new`, `Graph::new`) is the declaring writer and keeps
    /// the full surface; a handle over an engine the host owns (`with_store`), and
    /// any handle derived from it (`Collection::open`, `Graph.from_collection`),
    /// is borrowed: rows may be read and written, declarations may not. One bit
    /// set by the constructor that created or received the store — never inferred
    /// from the engine's construction variant (a host may inject an in-memory
    /// engine, and an owned durable engine will not be `Test`).
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Provenance {
        Owned,
        Borrowed,
    }

    impl Provenance {
        /// Refuse a declaration-shaped verb on a borrowed handle with the one
        /// sentence every refused verb carries: the declaration belongs to the
        /// host that owns the store (ADR-0088).
        fn guard(self, verb: &str) -> PyResult<()> {
            match self {
                Provenance::Owned => Ok(()),
                Provenance::Borrowed => Err(PyValueError::new_err(format!(
                    "{verb}: the table's declaration belongs to the host that owns the store; \
                     a script reads and writes rows through this handle"
                ))),
            }
        }
    }

    /// An OWNED store the binding created (ADR-0089): one of okm-core's own
    /// engines behind the handle a `Collection` or `Graph` sits on.
    /// `Store.ephemeral()` is okm-core's non-persistent engine (ADR-0072) — what
    /// `Collection(schema, ns)` and `Graph(schema, ns)` use when no store is
    /// named; `Store.fjall(path, name)` and `Store.redb(path)` are okm-core's
    /// durable engines (fjall is the production default). A handle on a store
    /// created here inherits OWNED provenance (ADR-0088): the full declaration
    /// surface is allowed.
    #[pyclass]
    pub struct Store {
        engine: EngineBox,
    }

    impl Store {
        /// The engine handle — a clone is the keyspace, not a copy, so a
        /// `Collection` and a `Graph` over the same `Store` see each other's rows.
        pub fn engine(&self) -> EngineBox {
            self.engine.clone()
        }
    }

    #[pymethods]
    impl Store {
        /// The in-process store that does not persist: okm-core's own ephemeral
        /// engine (ADR-0072).
        #[staticmethod]
        fn ephemeral() -> Self {
            Store {
                engine: EngineBox::Ephemeral(okm_core::engine::ephemeral::EphemeralStore::new()),
            }
        }

        /// okm-core's durable fjall engine on `path`, in keyspace `name` (default
        /// `"okm"`). One process opens a directory once — share the returned
        /// `Store` between every handle over it.
        #[staticmethod]
        #[pyo3(signature = (path, name = "okm"))]
        fn fjall(path: &str, name: &str) -> PyResult<Self> {
            let store =
                okm_core::engine::fjall_backend::FjallStore::open(std::path::Path::new(path), name)
                    .map_err(|e| PyValueError::new_err(format!("fjall open {path}: {e}")))?;
            Ok(Store {
                engine: EngineBox::Fjall(store),
            })
        }

        /// okm-core's durable redb engine (one database file) on `path`.
        #[staticmethod]
        fn redb(path: &str) -> PyResult<Self> {
            let store = okm_core::engine::redb_backend::RedbStore::open(std::path::Path::new(path))
                .map_err(|e| PyValueError::new_err(format!("redb open {path}: {e}")))?;
            Ok(Store {
                engine: EngineBox::Redb(store),
            })
        }
    }

    /// Parse the owned constructors' two shapes (ADR-0089): `(schema, ns)` opens
    /// okm-core's ephemeral engine; `(store, schema, ns)` sits on the caller's
    /// `Store`. Both are owned — the binding created the engine.
    fn owned_args(
        first: &Bound<'_, PyAny>,
        second: &Bound<'_, PyAny>,
        third: Option<u16>,
        what: &str,
    ) -> PyResult<(EngineBox, okm_core::schema::CollectionSchema, u16)> {
        if let Ok(store) = first.extract::<PyRef<Store>>() {
            let Some(ns) = third else {
                return Err(PyTypeError::new_err(format!(
                    "{what}(store, schema, ns): a store needs all three arguments"
                )));
            };
            let schema: PyRef<Schema> = second.extract()?;
            return Ok((store.engine(), schema.inner.as_ref().clone(), ns));
        }
        if third.is_some() {
            return Err(PyTypeError::new_err(format!(
                "{what}(schema, ns) or {what}(store, schema, ns)"
            )));
        }
        let schema: PyRef<Schema> = first.extract()?;
        let ns: u16 = second.extract()?;
        Ok((
            EngineBox::Ephemeral(okm_core::engine::ephemeral::EphemeralStore::new()),
            schema.inner.as_ref().clone(),
            ns,
        ))
    }

    /// A Python-owned dynamic collection: the embedded-mode facade (ADR-0022).
    /// Python holds the engine (okm-core's ephemeral engine, or a `Store` the
    /// binding opened — ADR-0089), registers host
    /// callables at binding time, and drives put/get/delete/scan — the
    /// calling discipline (fold/unfold/seed) runs inside the Rust put path.
    /// The injected face (`Collection::with_store`) swaps ONLY the engine:
    /// a host-supplied `Engine` parks the table in the realm's real store
    /// while Python still writes nothing but Collection calls (zero
    /// translation, ADR-0037 §1).
    #[pyclass]
    pub struct Collection {
        inner: Arc<Mutex<okm_core::model::dynamic_collection::DynamicCollection<EngineBox>>>,
        schema: okm_core::schema::CollectionSchema,
        ns: u16,
        /// The table's ADDRESS: the plain ns with the declaration's generation
        /// bit (ADR-0075 §2). Every face this binding opens needs the address —
        /// a reader on the plain ns opens a range no writer touched.
        addr: [u8; 2],
        /// Whether the binding created the store (ADR-0088). A borrowed handle
        /// reads and writes rows, but a declaration belongs to the host that owns
        /// the store.
        provenance: Provenance,
    }

    impl Collection {
        /// The host-injected face (ADR-0037 §1, Phase 4.16a): build a
        /// collection over an ENGINE THE HOST OWNS — the realm's live store
        /// behind the byte-level `Engine` face, zero translation. Lives in a
        /// PLAIN Rust impl (not `#[pymethods]`): Python never constructs this
        /// shape — the carrier's load step calls it per declared collection
        /// and registers the instance into the module namespace — and its
        /// host-side argument types (`Arc<dyn Engine>`, `&serde_json::Value`)
        /// are not marshalable by pyo3. Construction needs no GIL: the
        /// pyclass is plain Rust data until a method runs.
        ///
        /// The handle is BORROWED (ADR-0088): rows may be read and written
        /// through it, but every declaration verb is refused — the declaration
        /// belongs to the host that owns the store.
        ///
        /// `entry` is the RAW interface_schema storage entry:
        /// `{ "schema": <CollectionSchema>, "indexes": [{name, slot, fields,
        /// includes, kind}], "reduces": [{name, slot, group, kind}] }` (the
        /// bare schema object is also accepted). Declared indexes must be
        /// plain (host callables — func/partial — register through the
        /// embedded-mode add_* surface instead); reduce kinds take the
        /// the dynamic form's preset spellings ("count", {"high_water": f},
        /// {"low_water": f}). ns is NOT in the entry (the DSL's rule: it
        /// binds at construction).
        pub fn with_store(
            engine: Arc<dyn Engine>,
            entry: &serde_json::Value,
            ns: u16,
        ) -> PyResult<Self> {
            // The entry parsing (schema + declared plain indexes + preset
            // reduces) lives in `okm-entry` — the single source shared with
            // okm-steel (4.16b); a binding-side copy is the layout fork the
            // user rejected.
            let (schema, table) =
                okm_entry::collection_from_entry(EngineBox::Injected(engine), entry, ns)
                    .map_err(PyValueError::new_err)?;
            let addr = addr_of(ns, &schema)?;
            Ok(Collection {
                inner: Arc::new(Mutex::new(table)),
                schema,
                ns,
                addr,
                provenance: Provenance::Borrowed,
            })
        }

        /// The PLAIN Rust method face (host-side callers: the carrier's
        /// injection checks, embedded harnesses). Same executor, same
        /// `DynamicCollection` calls the #[pymethods] shell makes — the
        /// python shell adds only dict <-> Dict coercion on top.
        /// `replace = false` merges the names the map carries; `true` makes the
        /// map the whole document (a name it omits is gone). One verb either
        /// way — the payload type is what selects the path.
        pub fn put_doc(&self, pkey: &[u8], document: &Dict, replace: bool) -> Result<(), String> {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if replace {
                inner.put(pkey, (document,))
            } else {
                inner.put(pkey, document)
            }
            .map_err(|e| e.to_string())
        }

        pub fn fetch_doc(&self, pkey: &[u8]) -> Result<Option<Dict>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .fetch(pkey)
                .map_err(|e| e.to_string())
        }

        pub fn purge_doc(&self, pkey: &[u8]) -> Result<bool, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .purge(pkey)
                .map_err(|e| e.to_string())
        }

        /// Declared-index scan by slot + encoded prefix → decoded keys.
        pub fn scan_doc(&self, slot: u16, encoded_prefix: &[u8]) -> Result<Vec<Dict>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .scan(slot, encoded_prefix)
                .map_err(|e| e.to_string())
        }

        /// Table meta (ADR-0043): stamp the store with this schema's layout
        /// version, or answer the stamp it already carries. Same row the typed
        /// path writes — one format, two modes.
        pub fn ensure_layout_doc(&self) -> Result<okm_core::TableMeta, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ensure_layout()
        }

        /// The store's table record as it stands (ADR-0043), `None` when the
        /// store was never stamped. A READ — stamping is `ensure_layout`.
        pub fn meta_doc(&self) -> Result<Option<okm_core::TableMeta>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .meta()
        }

        /// Record one caller-owned name beside the runtime's stamp (ADR-0043
        /// §5), answering the whole record. The executor re-stamps `version`
        /// after the caller's name lands, so this verb cannot edit the shape
        /// away.
        pub fn set_meta_doc(
            &self,
            name: &str,
            value: &[u8],
        ) -> Result<okm_core::TableMeta, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_meta(name, value.to_vec())
        }

        /// This collection as a key set's fetch SITE: the TABLE, not just its
        /// engine. A key set's `fetch` reads through here because assembling a
        /// document needs the schema and the dynamic-segment layout, and only the
        /// collection has them — the same table `key-fetch!` reads through on the
        /// Steel side, so the two bindings answer one key set identically.
        pub fn row_site(&self) -> KeySite {
            KeySite::Collection(Arc::clone(&self.inner))
        }

        /// Build a collection over a binding-created engine: owned provenance, the
        /// full declaration surface (ADR-0088). `Collection::new` reaches here with
        /// the fresh ephemeral engine or the caller's `Store` handle (ADR-0089).
        fn over_engine(
            engine: EngineBox,
            schema: okm_core::schema::CollectionSchema,
            ns: u16,
        ) -> PyResult<Self> {
            let addr = addr_of(ns, &schema)?;
            Ok(Collection {
                inner: Arc::new(Mutex::new(
                    okm_core::model::dynamic_collection::DynamicCollection::new(
                        engine,
                        ns,
                        schema.clone(),
                        Vec::new(),
                    ),
                )),
                schema,
                ns,
                addr,
                provenance: Provenance::Owned,
            })
        }

        /// This collection's engine as a HANDLE — a clone is the keyspace, not a
        /// copy, so a second face over it (a `Graph`, a traversal cursor) reads the
        /// rows this collection wrote. The dynamic form is schema-as-data, which is
        /// what makes one store carry both. NOT a key set's read site: a store can
        /// `get` a key but cannot assemble the document at it, which is why
        /// `row_site` exists.
        pub fn store_handle(&self) -> EngineBox {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .store()
                .clone()
        }
    }

    #[pymethods]
    impl Collection {
        /// Open a table on its own fresh ephemeral store (`Collection(schema, ns)`),
        /// or over an explicit store (`Collection(store, schema, ns)`).
        ///
        /// Without a store the binding opens okm-core's non-persistent ephemeral
        /// engine (ADR-0072); with a `Store` the table lands in that store's keyspace
        /// (ADR-0089). Either way the handle is OWNED — the binding created the
        /// engine — so it keeps the full declaration surface (ADR-0088).
        #[new]
        #[pyo3(signature = (first, second, third=None))]
        fn new(
            first: &Bound<'_, PyAny>,
            second: &Bound<'_, PyAny>,
            third: Option<u16>,
        ) -> PyResult<Self> {
            let (engine, declared, ns) = owned_args(first, second, third, "Collection")?;
            Self::over_engine(engine, declared, ns)
        }

        /// Open a table the store already describes (ADR-0074 §5) — core's
        /// `DynamicCollection::open`, with the store taken from a `Store` or from
        /// another face's engine (a clone is the keyspace, not a copy), so
        /// `Collection.open(writer, ns)` reads the declaration the writer attached —
        /// the same row `Collection::open` verifies on the Rust side — instead of
        /// asking the caller to carry a copy of the schema. The ns must be the one
        /// the declaration names: a row that describes another ns is a ValueError.
        ///
        /// The handle carries no access methods or reduce groups, because the store
        /// never records them (ADR-0076). Reads and writes by key need neither; a
        /// table declared from Python — with function or path indexes — is still
        /// created by the constructor, which is where those are declared. Its
        /// provenance follows the source: a `Store` is owned, and an opened handle
        /// over a borrowed collection stays borrowed (ADR-0088).
        #[staticmethod]
        fn open(source: &Bound<'_, PyAny>, ns: u16) -> PyResult<Self> {
            let (engine, provenance) = if let Ok(store) = source.extract::<PyRef<Store>>() {
                (store.engine(), Provenance::Owned)
            } else {
                let store: PyRef<Collection> = source.extract()?;
                (store.store_handle(), store.provenance)
            };
            let inner = okm_core::model::dynamic_collection::DynamicCollection::open(engine, ns)
                .map_err(PyValueError::new_err)?;
            let schema = inner.schema().clone();
            let addr = addr_of(ns, &schema)?;
            Ok(Collection {
                inner: Arc::new(Mutex::new(inner)),
                schema,
                ns,
                addr,
                provenance,
            })
        }

        /// Register a function index (ADR-0022): `func(document) ->
        /// list[bytes]` produces one entry per derived value (multi-entry
        /// fan-out, the inverted-index regime). The slot must be unique
        /// within the table and outside the plain-index range used so far.
        /// `version` is the caller's claim that the DERIVE changed: a closure has no
        /// hashable identity, so the fingerprint cannot see a new function at an
        /// unchanged slot. Bump it and the table answers `Stale`; the rebuild
        /// re-derives every entry. `0` means no claim.
        ///
        /// Refused (`ValueError`) on a borrowed handle: the declaration belongs to the host that owns the store (ADR-0088).
        #[pyo3(signature = (slot, func, includes=None, version=0))]
        fn add_func_index(
            &self,
            slot: u16,
            func: Py<PyAny>,
            includes: Option<Vec<String>>,
            version: u32,
        ) -> PyResult<()> {
            self.provenance.guard("add_func_index")?;
            let derive = move |document: &Dict| -> Result<Vec<Vec<u8>>, String> {
                Python::attach(|py| {
                    let doc = map_to_dict(py, document).map_err(call_err)?;
                    let raw = func
                        .call(py, (doc,), None)
                        .map_err(|e| py_to_string(py, e))?;
                    raw.extract::<Vec<Vec<u8>>>(py)
                        .map_err(|e| py_to_string(py, e))
                })
            };
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .declare_index(AccessMethod {
                    slot,
                    fields: vec![], // the derive result IS the segment
                    includes: includes.unwrap_or_default(),
                    kind: AccessMethodKind::Func(Box::new(derive)),
                    version,
                })
                .map_err(PyValueError::new_err)
        }

        /// Register a partial index: `admits(document) -> bool` gates whether
        /// the declared fields produce an entry (Postgres-style). Purity is
        /// the caller's contract (an impure predicate leaves dangling entries).
        /// `version`: the same claim as `add_func_index` — a predicate change alters
        /// which entries exist and cannot be hashed.
        ///
        /// Refused (`ValueError`) on a borrowed handle: the declaration belongs to the host that owns the store (ADR-0088).
        #[pyo3(signature = (slot, fields, admits, includes=None, version=0))]
        fn add_partial_index(
            &self,
            slot: u16,
            fields: Vec<String>,
            admits: Py<PyAny>,
            includes: Option<Vec<String>>,
            version: u32,
        ) -> PyResult<()> {
            self.provenance.guard("add_partial_index")?;
            let predicate = move |document: &Dict| -> Result<bool, String> {
                Python::attach(|py| {
                    let doc = map_to_dict(py, document).map_err(call_err)?;
                    let raw = admits
                        .call(py, (doc,), None)
                        .map_err(|e| py_to_string(py, e))?;
                    raw.extract::<bool>(py).map_err(|e| py_to_string(py, e))
                })
            };
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .declare_index(AccessMethod {
                    slot,
                    fields,
                    includes: includes.unwrap_or_default(),
                    kind: AccessMethodKind::Partial(Box::new(predicate)),
                    version,
                })
                .map_err(PyValueError::new_err)
        }

        /// Register a path index (ADR-0029): `path` resolves inside the
        /// dynamic segment, one entry per resolved value (fan-out over
        /// arrays), encoded as `value_ty`. The slot is the path's identity —
        /// the entry key does not carry the path, so the same slot may not be
        /// declared twice.
        ///
        /// `value_ty` is one of `u8` / `u16` / `u32` / `u64` / `str` /
        /// `fixed`: the types the entry encoder can produce. Anything else is
        /// refused here rather than declared as a face that never answers.
        ///
        /// Refused (`ValueError`) on a borrowed handle: the declaration belongs to the host that owns the store (ADR-0088).
        #[pyo3(signature = (slot, path, value_ty = "str", version = 0))]
        fn add_path_index(
            &self,
            slot: u16,
            path: &str,
            value_ty: &str,
            version: u32,
        ) -> PyResult<()> {
            self.provenance.guard("add_path_index")?;
            let path = okm_core::model::path::Path::parse(path).map_err(PyValueError::new_err)?;
            let value_ty = path_value_type(value_ty)?;
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .declare_index(AccessMethod {
                    slot,
                    // The path IS the source; `fields` stays empty (ADR-0029).
                    fields: vec![],
                    includes: vec![],
                    kind: AccessMethodKind::Path { path, value_ty },
                    version,
                })
                .map_err(PyValueError::new_err)
        }

        /// Register a reduce group: a `ByteReduce` subclass instance whose
        /// seed/fold/unfold implement the accumulator semantics (the mirror
        /// of the typed `ReduceLogic` + `ReduceCodec: Default` pair).
        ///
        /// Refused (`ValueError`) on a borrowed handle: the declaration belongs to the host that owns the store (ADR-0088).
        fn add_reduce(
            &self,
            slot: u16,
            group_fields: Vec<String>,
            logic: Py<PyAny>,
        ) -> PyResult<()> {
            self.provenance.guard("add_reduce")?;
            let logic = PyReduce { obj: logic };
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .declare_reduce(okm_core::model::byte_reduce::ReduceSpec {
                    slot,
                    group_fields,
                    logic: Box::new(logic),
                })
                .map_err(PyValueError::new_err)
        }

        /// Whether the store's faces were built for THIS declaration (ADR-0048):
        /// `{"state": "match" | "stale" | "unknown", "current": bytes,
        /// "stored": bytes | None}`. A host that declares its methods at runtime
        /// changes the declaration without a compiler noticing, so it needs a way to
        /// ask — this is it.
        fn faces_status(&self) -> PyResult<Py<PyAny>> {
            use okm_core::FaceStatus;
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let status = guard.faces_status().map_err(PyValueError::new_err)?;
            // `Match` carries no bytes of its own — the stored stamp IS the number,
            // so read it once and report it as both sides.
            let header = self.addr;
            let stamped = okm_core::meta::read(guard.store(), &header)
                .map_err(|e| PyValueError::new_err(e.to_string()))?
                .and_then(|m| m.faces());
            Python::attach(|py| {
                let d = pyo3::types::PyDict::new(py);
                let (state, current, stored) = match status {
                    FaceStatus::Match => ("match", stamped.unwrap_or_default(), stamped),
                    FaceStatus::Stale { stored, current } => ("stale", current, Some(stored)),
                    FaceStatus::Unknown { current } => ("unknown", current, None),
                };
                d.set_item("state", state)?;
                d.set_item("current", current.to_vec())?;
                d.set_item("stored", stored.map(|f| f.to_vec()))?;
                Ok(d.into_any().unbind())
            })
        }

        /// Rebuild every face this table declares, then stamp (ADR-0048): the
        /// repair for a `stale` answer. `chunk` bounds ops per commit — the default
        /// is one commit, which is atomic but holds the whole face set in memory.
        ///
        /// Refused (`ValueError`) on a borrowed handle: the declaration belongs to the host that owns the store (ADR-0088).
        #[pyo3(signature = (chunk=None))]
        fn rebuild_faces(&self, chunk: Option<usize>) -> PyResult<Py<PyAny>> {
            self.provenance.guard("rebuild_faces")?;
            let report = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .rebuild_faces(chunk.unwrap_or(usize::MAX))
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| {
                let d = pyo3::types::PyDict::new(py);
                d.set_item("faces_swept", report.faces_swept)?;
                d.set_item("entries_deleted", report.entries_deleted)?;
                d.set_item("documents", report.documents)?;
                d.set_item("entries_written", report.entries_written)?;
                d.set_item("chunks", report.chunks)?;
                Ok(d.into_any().unbind())
            })
        }

        /// Write one document: `{name: value}` — a declared name rewrites that
        /// field of the row, any other name rides the dynamic segment. Runs the
        /// index entry lifecycle and the reduce calling discipline.
        ///
        /// `replace=True` makes the map the WHOLE document: a declared field it
        /// does not name takes the schema's default, and an unnamed dynamic
        /// field is removed. `replace=False` (the default) touches only the
        /// names it carries. One write verb here too (ADR-0035 as amended).
        #[pyo3(signature = (pkey, document, replace=None))]
        fn put(
            &self,
            pkey: Vec<u8>,
            document: &Bound<'_, PyAny>,
            replace: Option<bool>,
        ) -> PyResult<()> {
            // Schema-coerced for a DECLARED name (Python ints carry no width; the
            // schema kind drives the coercion — same rule as the codec surface),
            // and typed by the Python value for any other name, which rides the
            // dynamic segment (ADR-0035). A path index (ADR-0029) indexes exactly
            // that segment, so refusing undeclared names here would make
            // `add_path_index` a face nothing can feed.
            let map = py_values_to_map_any(&self.schema, document)?;
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if replace.unwrap_or(false) {
                inner.put(&pkey, (&map,))
            } else {
                inner.put(&pkey, &map)
            }
            .map_err(PyValueError::new_err)
        }

        /// Write the sole declared payload field as the whole document (ADR-0090):
        /// a table with exactly one payload field gets the single-scalar door, with
        /// schema coercion/encoding and plan replay in Rust; zero or several fields
        /// refuse and keep `put`/`fetch`.
        #[pyo3(signature = (pkey, value))]
        fn put_value(&self, pkey: Vec<u8>, value: &Bound<'_, PyAny>) -> PyResult<()> {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let field = inner.sole_payload_field().map_err(PyValueError::new_err)?;
            let coerced = coerce(&field.name, field.ty, value)?;
            inner
                .put_value(&pkey, &coerced)
                .map_err(PyValueError::new_err)
        }

        /// Read the sole declared payload field, or None — one scalar out, no dict
        /// (ADR-0090). Key-check and single-field refusal match `put_value`.
        fn fetch_value(&self, pkey: Vec<u8>) -> PyResult<Option<Py<PyAny>>> {
            let value = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .fetch_value(&pkey)
                .map_err(PyValueError::new_err)?;
            match value {
                Some(v) => Python::attach(|py| value_to_py(py, &v).map(Some)),
                None => Ok(None),
            }
        }

        /// The whole document (both slots) → dict or None: the read door.
        fn fetch(&self, pkey: Vec<u8>) -> PyResult<Option<Py<PyAny>>> {
            let doc = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .fetch(&pkey)
                .map_err(PyValueError::new_err)?;
            match doc {
                Some(m) => Python::attach(|py| Ok(Some(map_to_dict(py, &m)?.unbind().into_any()))),
                None => Ok(None),
            }
        }

        /// Remove the whole document — row, faces, ledger, dynamic segment — in
        /// one commit. `True` = there was something to remove.
        fn purge(&self, pkey: Vec<u8>) -> PyResult<bool> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .purge(&pkey)
                .map_err(PyValueError::new_err)
        }

        /// Stamp this table on the store, or answer the stamp it already carries
        /// (ADR-0043): `{name: bytes}`. Raises `ValueError` when the row is not of
        /// this generation — another layout version (naming both numbers) or no
        /// version at all — the shape check belongs where the host attaches, not on
        /// the write path.
        ///
        /// Refused (`ValueError`) on a borrowed handle: the declaration belongs to the host that owns the store (ADR-0088).
        fn ensure_layout(&self) -> PyResult<Py<PyAny>> {
            self.provenance.guard("ensure_layout")?;
            let meta = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ensure_layout()
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| meta_to_py(py, &meta))
        }

        /// This table's record on the store as it stands (ADR-0043):
        /// `{name: bytes}`, or `None` when nothing has stamped it. A read —
        /// stamping belongs to `ensure_layout`, and a `None` here is a fresh
        /// (or foreign) store, not an error.
        fn meta(&self) -> PyResult<Option<Py<PyAny>>> {
            let meta = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .meta()
                .map_err(PyValueError::new_err)?;
            match meta {
                Some(meta) => Python::attach(|py| meta_to_py(py, &meta)).map(Some),
                None => Ok(None),
            }
        }

        /// Record one caller-owned name beside the runtime's stamp (ADR-0043
        /// §5) and answer the whole record. `version` is re-stamped afterwards,
        /// so this verb cannot edit the shape away; a store stamped in another
        /// version still raises `ValueError` naming both numbers.
        ///
        /// Refused (`ValueError`) on a borrowed handle: the declaration belongs to the host that owns the store (ADR-0088).
        fn set_meta(&self, name: String, value: Vec<u8>) -> PyResult<Py<PyAny>> {
            self.provenance.guard("set_meta")?;
            let meta = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_meta(&name, value)
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| meta_to_py(py, &meta))
        }

        /// Access-method scan: return the matching documents' primary keys,
        /// decoded as dicts (dynamic counterpart of `Collection::scan_index`).
        fn scan(&self, slot: u16, encoded_prefix: Vec<u8>) -> PyResult<Vec<Py<PyAny>>> {
            let docs = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .scan(slot, &encoded_prefix)
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| {
                docs.iter()
                    .map(|m| Ok(map_to_dict(py, m)?.unbind().into_any()))
                    .collect()
            })
        }

        /// Equality scan over one access method: only documents whose indexed
        /// fields are EXACTLY the probe, so the probe must name every field of
        /// the data segment (a partial probe is a group query — use `scan`).
        /// Row-free exact matching: a longer stored value and a probe completed
        /// by the primary-key tail are both excluded (dynamic counterpart of
        /// `Collection::scan_exact`).
        fn scan_exact(&self, slot: u16, encoded_prefix: Vec<u8>) -> PyResult<Vec<Py<PyAny>>> {
            let docs = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .scan_exact(slot, &encoded_prefix)
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| {
                docs.iter()
                    .map(|m| Ok(map_to_dict(py, m)?.unbind().into_any()))
                    .collect()
            })
        }

        /// Read one reduce group's accumulator bytes (None = no group yet).
        /// The layout is the host's contract — decode with the same rule the
        /// `ByteReduce` class writes.
        fn reduce_get(&self, group: &Bound<'_, PyAny>) -> PyResult<Option<Vec<u8>>> {
            let map = py_values_to_map(&self.schema, group)?;
            let t = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ek = t
                .reduce_entry_key(self.ns, &map)
                .map_err(PyValueError::new_err)?;
            t.store()
                .get(&ek)
                .map_err(|e| PyValueError::new_err(e.to_string()))
        }
        /// Scan every group of one reduce: list of (group segment bytes,
        /// acc bytes). Group fields decode with the schema's BE rule.
        fn scan_reduces(&self, slot: u16) -> PyResult<Vec<(Vec<u8>, Vec<u8>)>> {
            let t = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            okm_core::model::byte_reduce::scan_reduces(t.store(), &self.addr, slot)
                .map_err(PyValueError::new_err)
        }

        // ---- remote mode (ADR-0022): plan surfaces, Python wraps only ----

        /// Plan one put WITHOUT touching a local engine: returns
        /// `(frame bytes, [(group_key, new_acc)])`. The frame is the wire
        /// write frame (one `commit_batch` — document + index entries + acc
        /// updates atomically); `new_accs` is the receipt the actor adopts
        /// into its acc cache. `old` is the caller-held stored document
        /// (None = fresh key); `accs` maps group entry key → current acc
        /// bytes (the actor IS the authoritative acc holder,
        /// single-writer-per-group).
        #[pyo3(signature = (pkey, document, old=None, accs=None))]
        fn plan_put(
            &self,
            pkey: Vec<u8>,
            document: &Bound<'_, PyAny>,
            old: Option<&Bound<'_, PyAny>>,
            accs: Option<&Bound<'_, PyAny>>,
        ) -> PyResult<PlanReceipt> {
            let map = py_values_to_map(&self.schema, document)?;
            let old = match old {
                Some(d) => Some(py_values_to_map(&self.schema, d)?),
                None => None,
            };
            let accs = accs_dict(accs)?;
            let t = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let plan = t
                .plan_put(&pkey, &map, old.as_ref(), &|ek| {
                    Ok(accs.as_ref().and_then(|a| a.get(ek).cloned()))
                })
                .map_err(PyValueError::new_err)?;
            let frame = okm_wire::OpFrame::write_batch(&plan.ops.collect_pairs()).encode();
            Ok((frame, plan.new_accs))
        }

        /// Plan one delete: `(frame bytes, new_accs)` — same contract as
        /// `plan_put`; an absent `old` means there is nothing to remove
        /// (empty frame).
        #[pyo3(signature = (pkey, old, accs=None))]
        fn plan_delete(
            &self,
            pkey: Vec<u8>,
            old: &Bound<'_, PyAny>,
            accs: Option<&Bound<'_, PyAny>>,
        ) -> PyResult<PlanReceipt> {
            let old = py_values_to_map(&self.schema, old)?;
            let accs = accs_dict(accs)?;
            let t = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let plan = t
                .plan_delete(&pkey, &old, &|ek| {
                    Ok(accs.as_ref().and_then(|a| a.get(ek).cloned()))
                })
                .map_err(PyValueError::new_err)?;
            let frame = okm_wire::OpFrame::write_batch(&plan.ops.collect_pairs()).encode();
            Ok((frame, plan.new_accs))
        }

        /// Decode a stored payload (the receiver's GET answer) into the
        /// `old` document dict for the next `plan_put` — the cache-refill
        /// helper the embedded path does against its own engine.
        fn decode_stored(&self, payload: Vec<u8>) -> PyResult<Py<PyAny>> {
            let m = okm_core::model::dynamic_plan::decode_stored(&self.schema, &payload)
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| Ok(map_to_dict(py, &m)?.unbind().into_any()))
        }
    }

    /// `{group_key bytes: acc bytes}` → Rust lookup (None = no dict given).
    fn accs_dict(
        accs: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Option<std::collections::HashMap<Vec<u8>, Vec<u8>>>> {
        let Some(a) = accs else { return Ok(None) };
        let d = a.cast::<pyo3::types::PyDict>().map_err(|_| {
            PyTypeError::new_err("accs must be a dict {group_key bytes: acc bytes}")
        })?;
        let mut m = std::collections::HashMap::new();
        for (k, v) in d.iter() {
            let key: Vec<u8> = k.extract()?;
            let val: Vec<u8> = v.extract()?;
            m.insert(key, val);
        }
        Ok(Some(m))
    }

    /// Every schema a script has built, as `(declaration name, ADDRESS)` — the registry the
    /// node boundary resolves through (ADR-0075 §2).
    ///
    /// A script names a table by its IDENTITY (`ns: 16`), while a node reference has to carry
    /// the ADDRESS its rows live at. Steel reads that from the declarations its session holds;
    /// python has no session, so the `Schema` objects themselves are the registry — they are
    /// exactly the declarations the script made, and `okm.Schema(json)` is the one door every
    /// one of them comes through.
    fn claims() -> std::sync::MutexGuard<'static, Vec<(String, u16)>> {
        static CLAIMS: std::sync::OnceLock<Mutex<Vec<(String, u16)>>> = std::sync::OnceLock::new();
        CLAIMS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Record one declaration: its name and where its rows live, when it names a table at all.
    ///
    /// A GRAPH schema declares its members as data — `member_widths` is `(address, key width)` —
    /// so one `okm.Schema(graph_json)` is enough to resolve the tables it points at: a script need
    /// not build a separate `Schema` per node collection to write a node reference by identity.
    fn register_schema(schema: &okm_core::schema::CollectionSchema) {
        let mut claims = claims();
        let mut remember = |name: String, address: u16| {
            let entry = (name, address);
            if !claims.contains(&entry) {
                claims.push(entry);
            }
        };
        if schema.ns_prefix.len() == 2 {
            let address = okm_core::model::table_plan::address_of(schema);
            if let [high, low] = address.as_slice() {
                remember(schema.name.clone(), u16::from_be_bytes([*high, *low]));
            }
        }
        for (address, _width) in &schema.member_widths {
            remember(format!("member 0x{:04X}", address), *address);
        }
    }

    /// A parsed OKM table schema (re-exported from the codec module so the
    /// Collection constructor takes the same object the codec surface returns).
    #[pyclass]
    pub struct Schema {
        inner: Arc<okm_core::schema::CollectionSchema>,
    }

    #[pymethods]
    impl Schema {
        /// Build from `Collection::json_schema()` output or any serde'd
        /// CollectionSchema JSON.
        #[new]
        fn from_json(json: &str) -> PyResult<Self> {
            let schema: okm_core::schema::CollectionSchema = serde_json::from_str(json)
                .map_err(|e| PyValueError::new_err(format!("bad schema json: {e}")))?;
            register_schema(&schema);
            Ok(Schema {
                inner: Arc::new(schema),
            })
        }

        /// Layout version this schema declares.
        #[getter]
        fn layout_version(&self) -> u8 {
            self.inner.layout_version
        }

        /// Encode key fields from `{field: value}` (subset order-independent;
        /// missing key fields are a ValueError).
        fn encode_key(&self, values: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
            let map = py_values_to_map(&self.inner, values)?;
            okm_core::model::encode::encode_key(&self.inner, &map).map_err(codec_err)
        }

        /// Encode the payload (hot segment + cold TLV) from `{field: value}`.
        fn encode_payload(&self, values: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
            let map = py_values_to_map(&self.inner, values)?;
            okm_core::v2::encode_typed_payload(&self.inner, &map)
                .map_err(PyValueError::new_err)
        }

        /// Decode key bytes → `{field: value}`.
        fn decode_key(&self, bytes: &[u8]) -> PyResult<Py<PyAny>> {
            okm_core::decode::decode_key(&self.inner, bytes)
                .map_err(codec_err)
                .and_then(|m| {
                    Python::attach(|py| map_to_dict(py, &m).map(|d| d.unbind().into_any()))
                })
        }

        /// Decode payload bytes → `{field: value}`. Absent tail fields arrive
        /// as their schema defaults (version migration).
        fn decode_payload(&self, bytes: &[u8]) -> PyResult<Py<PyAny>> {
            okm_core::v2::decode_typed_payload(&self.inner, bytes)
                .map_err(PyValueError::new_err)
                .and_then(|m| {
                    Python::attach(|py| map_to_dict(py, &m).map(|d| d.unbind().into_any()))
                })
        }
    }

    /// A document dict for a write verb: a DECLARED name is coerced by the schema
    /// (Python ints carry no width), anything else is typed by its Python value and
    /// rides the dynamic segment (ADR-0035).
    fn py_values_to_map_any(
        schema: &okm_core::schema::CollectionSchema,
        values: &Bound<'_, PyAny>,
    ) -> PyResult<Dict> {
        let dict = values
            .cast::<pyo3::types::PyDict>()
            .map_err(|_| PyTypeError::new_err("values must be a dict {field: value}"))?;
        let mut out = Dict::new();
        for (k, v) in dict.iter() {
            let name: String = k.extract()?;
            let declared = schema
                .key_fields
                .iter()
                .chain(schema.hot_fields.iter())
                .chain(schema.cold_fields.iter())
                .find(|f| f.name == name);
            let value = match declared {
                Some(f) => coerce(&name, f.ty, &v)?,
                None => py_dynamic_value(&name, &v)?,
            };
            out.insert(name, value);
        }
        Ok(out)
    }

    /// Python value → dynamic-segment `Value`, typed by the Python type alone: the
    /// segment carries no width, so an `int` has none either. `bool` is checked
    /// before `int` (Python's `bool` IS an `int`), and a `list` / `dict` becomes the
    /// segment's composite forms (ADR-0012 nTLV / count-prefixed elements).
    fn py_dynamic_value(name: &str, v: &Bound<'_, PyAny>) -> PyResult<Value> {
        use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString};
        if v.is_none() {
            return Ok(Value::Null);
        }
        if v.is_instance_of::<PyBool>() {
            return Ok(Value::Bool(v.extract::<bool>()?));
        }
        if v.is_instance_of::<PyInt>() {
            // The segment's wire form carries widthless signed and unsigned ints (`U64` / `I64`);
            // try the non-negative range first so positive values keep their existing arm.
            if let Ok(u) = v.extract::<u64>() {
                return Ok(Value::Uint(u));
            }
            if let Ok(i) = v.extract::<i64>() {
                return Ok(Value::Int(i));
            }
            return Err(PyTypeError::new_err(format!(
                "field `{name}`: int out of range (u64 or i64)"
            )));
        }
        if v.is_instance_of::<PyFloat>() {
            return Ok(Value::F64(v.extract::<f64>()?));
        }
        if v.is_instance_of::<PyString>() {
            return Ok(Value::Str(v.extract::<String>()?));
        }
        if v.is_instance_of::<PyBytes>() {
            return Ok(Value::Bytes(v.extract::<Vec<u8>>()?));
        }
        if v.is_instance_of::<PyList>() {
            let list = v.cast::<PyList>()?;
            let mut items = Vec::with_capacity(list.len());
            for item in list.iter() {
                items.push(py_dynamic_value(name, &item)?);
            }
            return Ok(Value::Array(items));
        }
        if v.is_instance_of::<PyDict>() {
            let dict = v.cast::<PyDict>()?;
            let mut obj = Dict::new();
            for (k, item) in dict.iter() {
                let key: String = k.extract()?;
                obj.insert(key.clone(), py_dynamic_value(&key, &item)?);
            }
            return Ok(Value::Map(obj));
        }
        Err(PyTypeError::new_err(format!(
            "field `{name}`: an undeclared name takes str / int / float / bool / bytes / list / dict / None"
        )))
    }

    /// Schema-coerced dict → Dict (ints carry no Python width; the
    /// schema kind drives the coercion).
    fn py_values_to_map(
        schema: &okm_core::schema::CollectionSchema,
        values: &Bound<'_, PyAny>,
    ) -> PyResult<Dict> {
        let dict = values
            .cast::<pyo3::types::PyDict>()
            .map_err(|_| PyTypeError::new_err("values must be a dict {field: value}"))?;
        let mut out = Dict::new();
        for (k, v) in dict.iter() {
            let name: String = k.extract()?;
            let f = schema
                .key_fields
                .iter()
                .chain(schema.hot_fields.iter())
                .chain(schema.cold_fields.iter())
                .find(|f| f.name == name)
                .ok_or_else(|| {
                    PyValueError::new_err(format!("field `{name}`: not declared in the schema"))
                })?;
            out.insert(name.clone(), coerce(&name, f.ty, &v)?);
        }
        Ok(out)
    }

    /// Python has no integer-width distinction; coerce by the field's schema
    /// kind so `{"level": 9}` fills a U32 field, a U64 field, etc.
    fn coerce(name: &str, kind: okm_core::FieldType, v: &Bound<'_, PyAny>) -> PyResult<Value> {
        use okm_core::FieldType;
        let bad =
            |expected: &str| PyTypeError::new_err(format!("field `{name}`: expected {expected}"));
        Ok(match kind {
            FieldType::U8 => {
                let n = v.extract::<u64>().map_err(|_| bad("u8"))?;
                if n > u64::from(u8::MAX) {
                    return Err(bad("u8"));
                }
                Value::Uint(n)
            }
            FieldType::U16 => {
                let n = v.extract::<u64>().map_err(|_| bad("u16"))?;
                if n > u64::from(u16::MAX) {
                    return Err(bad("u16"));
                }
                Value::Uint(n)
            }
            FieldType::U32 => {
                let n = v.extract::<u64>().map_err(|_| bad("u32"))?;
                if n > u64::from(u32::MAX) {
                    return Err(bad("u32"));
                }
                Value::Uint(n)
            }
            FieldType::U64 | FieldType::VarInt => {
                Value::Uint(v.extract::<u64>().map_err(|_| bad("u64"))?)
            }
            // A wrapper carries its own arithmetic in the schema, so its value is
            // LOGICAL here: `Quant` takes an f64 (the codec quantises with P) and
            // `Offset` an i64 (the codec biases with the base).
            FieldType::Quant(_) => Value::F64(v.extract::<f64>().map_err(|_| bad("f64"))?),
            FieldType::Offset(_) => Value::Int(v.extract::<i64>().map_err(|_| bad("i64"))?),
            FieldType::FixedBytes | FieldType::Bytes => {
                Value::Bytes(v.extract::<Vec<u8>>().map_err(|_| bad("bytes"))?)
            }
            // A uuid crosses as its 16 raw bytes, like any fixed-width binary field.
            FieldType::Uuid4 | FieldType::Uuid7 => {
                Value::Bytes(v.extract::<Vec<u8>>().map_err(|_| bad("16 bytes (uuid)"))?)
            }
            FieldType::Str => Value::Str(v.extract::<String>().map_err(|_| bad("str"))?),
            // ADR-0032: a Vocab field travels as its id on the wire; the read
            // side resolves ids to labels through the vocabulary.
            FieldType::Vocab(_) => {
                Value::Uint(v.extract::<u64>().map_err(|_| bad("vocab id"))?)
            }
            FieldType::Vector(_) => Value::Bytes(
                v.extract::<Vec<u8>>()
                    .map_err(|_| bad("flat LE vector bytes"))?,
            ),
        })
    }

    // =================================================================
    // The dynamic graph (ADR-0017 §4 / ADR-0066) — the SECOND face
    // =================================================================
    //
    // A graph is not a wider Collection: its endpoints are `NodeRef`s, its
    // edge payload is a `Dict`, its clusters are rows of their own four
    // faces, and its two verbs (`incorporate` / `retract`) take a
    // fragment. So it is a second `#[pyclass]` over the same store — the
    // dynamic form is schema-as-data, which is exactly what lets a graph
    // and a document collection coexist in one keyspace.

    /// The ns a script writes is the table's IDENTITY; the reference it gets is the ADDRESS its
    /// rows live at (ADR-0075 §2), read from the declarations this binding holds — never guessed.
    ///
    /// An address passes through, one claim answers that table's address, two claims are refused
    /// with both named (a script cannot say which generation it means), and an ns nobody declared
    /// is left alone: nothing registered can say where its rows are.
    fn resolve_node_ns(ns: u16, what: &str) -> PyResult<u16> {
        let claims = claims();
        okm_core::model::table_plan::resolve_identity(ns, &claims)
            .map_err(|e| PyValueError::new_err(format!("{what}: {e}")))
    }

    /// A node reference across the boundary: `{"ns": 16, "key": b"…"}` in,
    /// the same shape out — so a step's `far` can be fed straight back into
    /// `out` / `inn` / a delete. A `(ns, key)` pair is accepted too: it is the
    /// spelling a caller writing a fixture by hand reaches for.
    fn node_of(obj: &Bound<'_, PyAny>, what: &str) -> PyResult<NodeRef> {
        if let Ok(dict) = obj.cast::<pyo3::types::PyDict>() {
            let ns: u16 = dict
                .get_item("ns")?
                .ok_or_else(|| PyValueError::new_err(format!("{what}: a node dict needs `ns`")))?
                .extract()?;
            let key: Vec<u8> = dict
                .get_item("key")?
                .ok_or_else(|| PyValueError::new_err(format!("{what}: a node dict needs `key`")))?
                .extract()?;
            let ns = resolve_node_ns(ns, what)?;
            return Ok(NodeRef::new(&ns.to_be_bytes(), &key));
        }
        obj.extract::<(u16, Vec<u8>)>()
            .map_err(|_| {
                PyTypeError::new_err(format!(
                    "{what}: a node is {{\"ns\": int, \"key\": bytes}} or (ns, key)"
                ))
            })
            .and_then(|(ns, key)| {
                let ns = resolve_node_ns(ns, what)?;
                Ok(NodeRef::new(&ns.to_be_bytes(), &key))
            })
            .map_err(|_| {
                PyTypeError::new_err(format!(
                    "{what}: a node is {{\"ns\": int, \"key\": bytes}} or (ns, key)"
                ))
            })
    }

    /// `NodeRef` → `{"ns": int, "key": bytes}` — the one shape the node reads
    /// and the traversal steps answer with.
    fn node_to_py(py: Python<'_>, node: &NodeRef) -> PyResult<Py<PyAny>> {
        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("ns", node.ns_id())?;
        dict.set_item("key", node.pkey.clone())?;
        Ok(dict.into_any().unbind())
    }

    /// An edge's identity as Python states it: the two endpoints and the
    /// predicate by NAME.
    ///
    /// ADR-0067 retired the edge id: the tuple IS the identity, so this is the
    /// handle every edge-shaped read and delete takes, and it is what the write
    /// report and every read answer with — a head can feed straight back into
    /// `edge` / `member_of` / `edge_sets_of` / a `retract`.
    struct Head {
        src: NodeRef,
        dst: NodeRef,
        predicate: String,
    }

    /// A head across the boundary: `{"src": node, "dst": node, "predicate":
    /// str}` or the 3-tuple `(src, dst, predicate)` — the dict is what the
    /// verbs answer with, the tuple is the spelling a caller writing one by hand
    /// reaches for (a node takes the same two spellings, see `node_of`).
    fn head_of(obj: &Bound<'_, PyAny>, what: &str) -> PyResult<Head> {
        if let Ok(dict) = obj.cast::<pyo3::types::PyDict>() {
            return Ok(Head {
                src: node_of(&need(dict, "src", what)?, &format!("{what}.src"))?,
                dst: node_of(&need(dict, "dst", what)?, &format!("{what}.dst"))?,
                predicate: need(dict, "predicate", what)?.extract().map_err(|_| {
                    PyTypeError::new_err(format!(
                        "{what}: `predicate` is a str (the name, never an id)"
                    ))
                })?,
            });
        }
        let tuple = obj.cast::<pyo3::types::PyTuple>().map_err(|_| {
            PyTypeError::new_err(format!(
                "{what}: an edge head is {{\"src\": node, \"dst\": node, \"predicate\": str}} \
                 or (src, dst, predicate)"
            ))
        })?;
        if tuple.len() != 3 {
            return Err(PyTypeError::new_err(format!(
                "{what}: a head tuple is (src, dst, predicate), got {} entries",
                tuple.len()
            )));
        }
        Ok(Head {
            src: node_of(&tuple.get_item(0)?, &format!("{what}.src"))?,
            dst: node_of(&tuple.get_item(1)?, &format!("{what}.dst"))?,
            predicate: tuple
                .get_item(2)?
                .extract()
                .map_err(|_| PyTypeError::new_err(format!("{what}: `predicate` is a str")))?,
        })
    }

    /// A predicate's NAME for the id a face entry carried.
    ///
    /// One point read through okm-core's own vocabulary door — the key shape is
    /// okm-core's, never re-derived here. A member or step row whose predicate
    /// has no name is a graph that lost its vocabulary under itself: an error,
    /// never a blank label.
    fn predicate_name(store: &EngineBox, addr: [u8; 2], id: u16) -> Result<String, String> {
        okm_core::obj_vocab::vocab_label(
            store,
            &addr,
            okm_core::obj_vocab::PREDICATE_VOCAB,
            &id.to_be_bytes(),
        )
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!(
                "predicate {id} has no vocabulary name — the graph's vocabulary was lost under it"
            )
        })
    }

    /// A head → the identity the dynamic form takes. `None` when no edge ever
    /// interned the predicate: no row can hold that edge, so a read answers
    /// nothing and a delete is nothing to do (never a refusal).
    fn head_key(
        store: &EngineBox,
        addr: [u8; 2],
        obj: &Bound<'_, PyAny>,
        what: &str,
    ) -> PyResult<Option<EdgeKey>> {
        let head = head_of(obj, what)?;
        let id = okm_core::model::dynamic_graph::predicate_id_in(store, &addr, &head.predicate)
            .map_err(PyValueError::new_err)?;
        Ok(id.map(|predicate| EdgeKey::new(head.src, predicate, head.dst)))
    }

    /// An identity → the head dict, predicate resolved to its NAME.
    fn head_to_py(
        py: Python<'_>,
        store: &EngineBox,
        addr: [u8; 2],
        key: &EdgeKey,
    ) -> PyResult<Py<PyAny>> {
        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("src", node_to_py(py, &key.src)?)?;
        dict.set_item("dst", node_to_py(py, &key.dst)?)?;
        dict.set_item(
            "predicate",
            predicate_name(store, addr, key.predicate).map_err(PyValueError::new_err)?,
        )?;
        Ok(dict.into_any().unbind())
    }

    /// A cluster kind by its byte. The vocabulary is the CALLER's: okm assigns no
    /// meaning to a byte, so this takes an int and nothing else — an application
    /// that wants names defines them beside its schema.
    fn kind_of(obj: &Bound<'_, PyAny>, what: &str) -> PyResult<Kind> {
        let id = obj.extract::<u16>().map_err(|_| {
            PyTypeError::new_err(format!(
                "{what}: kind is a LABEL (str) or its interned id (int, 0-65535); the labels live \
                 in the collection's cluster-kind vocabulary, and `kind_id` is what writes one"
            ))
        })?;
        Ok(Kind(id))
    }

    /// A kind argument at the binding's boundary: an interned id, or the caller's
    /// LABEL — which interns on first sight. ADR-0068's `Kind` is a number with no
    /// vocabulary of its own, so a script that says `kind="community"` must have a
    /// door that turns the word into the number; this is it for every verb that
    /// takes a kind.
    fn kind_arg(
        store: &EngineBox,
        addr: [u8; 2],
        obj: &Bound<'_, PyAny>,
        what: &str,
    ) -> PyResult<Kind> {
        if let Ok(label) = obj.extract::<String>() {
            return okm_core::model::dynamic_cluster::intern_kind(store, &addr, &label)
                .map_err(PyValueError::new_err);
        }
        kind_of(obj, what)
    }

    /// One `{name: value}` dict → the dynamic segment's `Dict`. Every name here
    /// is runtime data (an edge's attributes, a cluster payload, a reducer's
    /// fold), so the values type themselves — the same rule the document path
    /// follows for an undeclared name (ADR-0035).
    fn dyn_map_of(obj: &Bound<'_, PyAny>, what: &str) -> PyResult<Dict> {
        let dict = obj
            .cast::<pyo3::types::PyDict>()
            .map_err(|_| PyTypeError::new_err(format!("{what} must be a dict {{name: value}}")))?;
        let mut out = Dict::new();
        for (k, v) in dict.iter() {
            let name: String = k.extract()?;
            let value = py_dynamic_value(&name, &v)?;
            out.insert(name, value);
        }
        Ok(out)
    }

    /// The required member of a fragment/declaration dict.
    fn need<'py>(
        dict: &Bound<'py, pyo3::types::PyDict>,
        name: &str,
        what: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        dict.get_item(name)?
            .ok_or_else(|| PyValueError::new_err(format!("{what}: missing `{name}`")))
    }

    /// A sequence entry list (`edges`, `clusters`, `nodes`, `remove`).
    fn entries<'py>(obj: &Bound<'py, PyAny>, what: &str) -> PyResult<Vec<Bound<'py, PyAny>>> {
        let iter = obj
            .try_iter()
            .map_err(|_| PyTypeError::new_err(format!("{what} must be a list")))?;
        let mut out = Vec::new();
        for item in iter {
            out.push(item?);
        }
        Ok(out)
    }

    /// One `edges` entry as a declaration: `{src, dst, predicate, attrs?}`.
    ///
    /// There is no `edge_id` and no update-by-id: ADR-0067 made the tuple the
    /// identity, so a declaration naming a tuple no row holds CREATES the edge
    /// and one naming a live tuple RE-ASSERTS it (this fragment's
    /// `on_edge_conflict` decides the attributes, and a cluster declaration in
    /// the same fragment adopts the edge as a member).
    fn edge_decl_of(obj: &Bound<'_, PyAny>, what: &str) -> PyResult<Decl> {
        let dict = obj.cast::<pyo3::types::PyDict>().map_err(|_| {
            PyTypeError::new_err(format!(
                "{what}: an edge declaration is a dict {{src, dst, predicate, attrs?}}"
            ))
        })?;
        let src = node_of(&need(dict, "src", what)?, &format!("{what}.src"))?;
        let dst = node_of(&need(dict, "dst", what)?, &format!("{what}.dst"))?;
        let predicate: String = need(dict, "predicate", what)?.extract().map_err(|_| {
            PyTypeError::new_err(format!(
                "{what}: `predicate` is a str (the name, never an id)"
            ))
        })?;
        let attrs = match dict.get_item("attrs")? {
            Some(v) if !v.is_none() => dyn_map_of(&v, &format!("{what}.attrs"))?,
            _ => Dict::new(),
        };
        Ok(Decl::edge(DynEdge {
            src,
            dst,
            predicate,
            attrs,
        }))
    }

    /// Whether an `edges` entry is a DELETE TARGET: a head and nothing else.
    /// The edge-side twin of [`cluster_is_target`] — one dict parses under both
    /// verbs, and the key that changes the reading is `attrs`: a dict that
    /// carries them is a declaration, so `retract` refuses it with
    /// the dynamic form's own "that is incorporate's verb".
    fn head_is_target(obj: &Bound<'_, PyAny>) -> bool {
        let Ok(dict) = obj.cast::<pyo3::types::PyDict>() else {
            return false;
        };
        !dict
            .get_item("attrs")
            .ok()
            .flatten()
            .is_some_and(|v| !v.is_none())
    }

    /// One cluster entry as a DECLARATION: `{kind, payload?, parent?, id?,
    /// nodes?}`. `id` incorporates into the cluster already there (`None`
    /// allocates one and reports it), `parent` nests it under another, and
    /// `nodes` declares node members — `[{ns, key}, …]`, the same node shape
    /// `delete_nodes` takes (ADR-0068).
    fn cluster_decl_of(obj: &Bound<'_, PyAny>, what: &str) -> PyResult<Cluster> {
        let dict = obj.cast::<pyo3::types::PyDict>().map_err(|_| {
            PyTypeError::new_err(format!(
                "{what}: a cluster declaration is a dict {{kind, payload?, parent?, id?, nodes?}}"
            ))
        })?;
        // A declaration names its kind by WORD: the vocabulary interns it in the
        // same batch, so there is no id to hand in and none to hand back.
        let kind_obj = need(dict, "kind", what)?;
        let kind: String = kind_obj.extract().map_err(|_| {
            PyTypeError::new_err(format!(
                "{what}: a cluster declaration names its kind by word (\"community\"), not by id — the vocabulary interns the word on write"
            ))
        })?;
        let payload = match dict.get_item("payload")? {
            Some(v) if !v.is_none() => dyn_map_of(&v, &format!("{what}.payload"))?,
            _ => Dict::new(),
        };
        let parent: u64 = match dict.get_item("parent")? {
            Some(v) if !v.is_none() => v.extract()?,
            _ => 0,
        };
        // `nodes` makes it an ENTITY group; without it, a group of this batch's
        // assertions. The two never meet in one declaration — a caller that wants
        // both declares both, and its own logic is what ties them together.
        let cluster = match dict.get_item("nodes")? {
            Some(v) if !v.is_none() => {
                let what_nodes = format!("{what}.nodes");
                let nodes: Vec<NodeRef> = v
                    .try_iter()?
                    .map(|item| node_of(&item?, &what_nodes))
                    .collect::<PyResult<Vec<NodeRef>>>()?;
                Cluster::nodes(&kind, payload, nodes)
            }
            _ => Cluster::edges(&kind, payload),
        };
        let cluster = match dict.get_item("id")? {
            Some(v) if !v.is_none() => cluster.at(v.extract::<u64>()?),
            _ => cluster,
        };
        Ok(if parent == 0 {
            cluster
        } else {
            cluster.under(parent)
        })
    }

    /// One `{kind, id}` pair: the identity every cluster verb speaks.
    fn cluster_ref_of(
        store: &EngineBox,
        addr: [u8; 2],
        obj: &Bound<'_, PyAny>,
        what: &str,
    ) -> PyResult<ClusterRef> {
        let dict = obj.cast::<pyo3::types::PyDict>().map_err(|_| {
            PyTypeError::new_err(format!("{what}: a cluster is a dict {{kind, id}}"))
        })?;
        Ok(ClusterRef::new(
            kind_arg(store, addr, &need(dict, "kind", what)?, what)?,
            need(dict, "id", what)?.extract::<u64>()?,
        ))
    }

    /// The reducer's value: a DICT OF FIELDS to fold, and never a callable.
    ///
    /// The Rust face's conflict hooks are `Fn(&Dict, &Dict) -> Dict`, so an
    /// honest callable would have to hand Python both decoded payloads and read
    /// the answer back as an encoded `Dict` on every entry of the batch — a
    /// re-encode per edge for what is, on this form, plain data. So the dynamic
    /// equivalent is data too: every name in the dict is written into every
    /// payload the batch resolves, and the folds that need to read before writing
    /// stay in Rust (they are the ones the payload's own shape cannot express).
    fn fold_of(obj: &Bound<'_, PyAny>, what: &str) -> PyResult<Dict> {
        if obj.is_callable() {
            return Err(PyValueError::new_err(format!(
                "{what} takes a dict of fields to fold, not a callable: a callable would be handed \
                 both payloads and would have to re-encode the whole row per entry, and on this \
                 form the fold is data"
            )));
        }
        dyn_map_of(obj, what)
    }

    /// Which verb a fragment is being read for. The two verbs share ONE
    /// fragment shape — the delete keys (`delete_edges`, `delete_nodes`,
    /// `delete_clusters`, and integer `edges`) belong to `retract`, the write
    /// keys to `incorporate` — so a mixed dict parses on both sides and the
    /// REFUSAL is the Rust verb's own, message included. The only place the
    /// verb changes a reading is a cluster entry that names nothing but
    /// `kind`/`id`: a target for `retract`, a declaration for `incorporate`.
    #[derive(Clone, Copy, PartialEq)]
    enum ReadFor {
        Write,
        Delete,
    }

    /// A fragment dict → `DynFragment`. Nothing here decides whether the mix is
    /// legal: `incorporate` refuses a fragment carrying deletions and `retract`
    /// refuses one carrying writes, with the same strings the Rust face raises.
    ///
    /// `store`/`ns` are here for ONE reason: an edge delete is a HEAD, and a
    /// head names its predicate by name while the face keys carry the interned
    /// id — so the id comes from the graph's own vocabulary. A head whose
    /// predicate nobody interned names no row at all, so as a delete it is
    /// nothing to do and drops out here (never a refusal).
    fn fragment_of(
        obj: &Bound<'_, PyAny>,
        verb: ReadFor,
        store: &EngineBox,
        addr: [u8; 2],
    ) -> PyResult<DynFragment> {
        let dict = obj
            .cast::<pyo3::types::PyDict>()
            .map_err(|_| PyTypeError::new_err("a fragment must be a dict"))?;
        let mut decls: Vec<Decl> = Vec::new();
        let mut edge_deletes: Vec<EdgeKey> = Vec::new();
        let mut node_deletes: Vec<NodeRef> = Vec::new();
        let mut cluster_decls: Vec<Cluster> = Vec::new();
        let mut cluster_deletes: Vec<ClusterRef> = Vec::new();
        let mut removes: Vec<(ClusterRef, Vec<NodeRef>)> = Vec::new();

        for item in list_of(dict, "edges")? {
            // A HEAD is a delete target, a dict with attributes (or the tuple)
            // is a declaration — the same verb-dependent reading clusters get.
            // Reading both here is what lets `incorporate` answer with "that is
            // retract's verb" instead of a type complaint about the shape the
            // caller fed the other verb.
            if verb == ReadFor::Delete && head_is_target(&item) {
                if let Some(key) = head_key(store, addr, &item, "edges")? {
                    edge_deletes.push(key);
                }
            } else {
                decls.push(edge_decl_of(&item, "edges")?);
            }
        }

        for item in list_of(dict, "clusters")? {
            if verb == ReadFor::Delete && cluster_is_target(&item) {
                cluster_deletes.push(cluster_ref_of(store, addr, &item, "clusters")?);
            } else {
                cluster_decls.push(cluster_decl_of(&item, "clusters")?);
            }
        }

        for item in list_of(dict, "delete_edges")? {
            if let Some(key) = head_key(store, addr, &item, "delete_edges")? {
                edge_deletes.push(key);
            }
        }
        for item in list_of(dict, "delete_nodes")? {
            node_deletes.push(node_of(&item, "delete_nodes")?);
        }
        for item in list_of(dict, "delete_clusters")? {
            cluster_deletes.push(cluster_ref_of(store, addr, &item, "delete_clusters")?);
        }
        for item in list_of(dict, "remove")? {
            // `{kind, id}` detaches this batch's EDGES; `{kind, id, nodes: […]}}`
            // also retracts declarations, which is the only way a node leaves a
            // cluster without being deleted (ADR-0068).
            let cluster = cluster_ref_of(store, addr, &item, "remove")?;
            let nodes: Vec<NodeRef> = match item.cast::<pyo3::types::PyDict>() {
                Ok(entry) => match entry.get_item("nodes")? {
                    Some(v) if !v.is_none() => {
                        let what = "remove.nodes";
                        v.try_iter()?
                            .map(|node| node_of(&node?, what))
                            .collect::<PyResult<Vec<NodeRef>>>()?
                    }
                    _ => Vec::new(),
                },
                Err(_) => Vec::new(),
            };
            removes.push((cluster, nodes));
        }

        // The declarations are the fragment's seed (`DynFragment::new` is the
        // only door that takes them), and everything else attaches after. The
        // order among the cluster operations is not a contract: the plan is a
        // map keyed by cluster, and a write's `add` wins over a `remove`.
        let mut fragment = DynFragment::new(decls);
        for id in edge_deletes {
            fragment.delete_edge(id);
        }
        for node in node_deletes {
            fragment.delete_node(node);
        }
        for cluster in cluster_decls {
            fragment.cluster(cluster);
        }
        for cluster in cluster_deletes {
            // A row is a row: deleting it drops both faces' rows either way, so
            // the spelling only says which set the caller named.
            fragment.delete_edges(EdgeSet::new(cluster.kind, cluster.id));
        }
        for (cluster, nodes) in removes {
            if nodes.is_empty() {
                fragment.remove_edges(EdgeSet::new(cluster.kind, cluster.id));
            } else {
                fragment.remove_nodes(NodeSet::new(cluster.kind, cluster.id), nodes);
            }
        }
        install_conflict_hooks(&mut fragment, dict)?;
        Ok(fragment)
    }

    /// One of a fragment's entry lists, or nothing when the key is absent (or
    /// carries `None`, which reads as absent — a caller that built its dict
    /// conditionally should not have to delete the key).
    fn list_of<'py>(
        dict: &Bound<'py, pyo3::types::PyDict>,
        name: &str,
    ) -> PyResult<Vec<Bound<'py, PyAny>>> {
        match dict.get_item(name)? {
            Some(v) if !v.is_none() => entries(&v, name),
            _ => Ok(Vec::new()),
        }
    }

    /// The ONE place this binding installs a conflict hook on a fragment.
    ///
    /// Everything a Python fragment can say about payload resolution arrives
    /// here — `{"reduce_edge": {…}, "reduce_cluster": {…}}` — and this function
    /// is the only code that names the install calls. That is deliberate: the
    /// Rust builders take `Fn(&old, &new) -> row`, and keeping the install calls
    /// in one function makes a re-signing of them a one-function diff instead of
    /// a hunt through the fragment parser.
    ///
    /// What it installs is the FOLD the binding states: a Python callable would
    /// re-encode the whole payload per entry, so the fold is a dict of fields
    /// instead — "these names are written onto every payload this batch writes"
    /// (see `Graph.incorporate`). The hook is where that meets the two-argument
    /// shape: the STORED payload is the base (so an update keeps what the row
    /// already had), the declaration's own entries go over it, and the fields
    /// last, so a field the caller named always wins.
    fn install_conflict_hooks(
        fragment: &mut DynFragment,
        spec: &Bound<'_, pyo3::types::PyDict>,
    ) -> PyResult<()> {
        if let Some(v) = spec.get_item("reduce_edge")? {
            if !v.is_none() {
                let fields = fold_of(&v, "reduce_edge")?;
                fragment.on_edge_conflict(move |stored: &Dict, declared: &Dict| {
                    let mut row = stored.clone();
                    for (name, value) in declared.iter() {
                        row.insert(name.clone(), value.clone());
                    }
                    for (name, value) in &fields {
                        row.insert(name.clone(), value.clone());
                    }
                    row
                });
            }
        }
        if let Some(v) = spec.get_item("reduce_cluster")? {
            if !v.is_none() {
                let fields = fold_of(&v, "reduce_cluster")?;
                // A fold is not a decision: the binding states "these names land on
                // every cluster payload this batch writes", and one statement covers
                // both spellings — so it registers on both hooks.
                let for_edges = fields.clone();
                fragment.on_edge_set_conflict(move |stored: &Dict, declared: &Dict| {
                    fold_payload(stored, declared, &for_edges)
                });
                fragment.on_node_set_conflict(move |stored: &Dict, declared: &Dict| {
                    fold_payload(stored, declared, &fields)
                });
            }
        }
        Ok(())
    }

    /// The fold body both cluster hooks run: the stored payload as the base, the
    /// declaration's own entries over it, the caller's fields last.
    fn fold_payload(stored: &Dict, declared: &Dict, fields: &Dict) -> Dict {
        let mut row = stored.clone();
        for (name, value) in declared.iter() {
            row.insert(name.clone(), value.clone());
        }
        for (name, value) in fields {
            row.insert(name.clone(), value.clone());
        }
        row
    }

    /// Whether a cluster entry is a DELETE TARGET (kind + id, nothing else) —
    /// the one reading that depends on the verb.
    fn cluster_is_target(obj: &Bound<'_, PyAny>) -> bool {
        let Ok(dict) = obj.cast::<pyo3::types::PyDict>() else {
            return false;
        };
        let names = ["payload", "parent"];
        !names.iter().any(|n| {
            dict.get_item(*n)
                .ok()
                .flatten()
                .is_some_and(|v| !v.is_none())
        })
    }

    /// One handle's node, read through the graph's registry — ONE point read,
    /// the boundary's unit operation. A handle an edge row names but the registry
    /// does not hold is a corrupt graph, never a blank ref.
    fn handle_node(store: &EngineBox, addr: [u8; 2], handle: Handle) -> Result<NodeRef, String> {
        okm_core::Handles::new(store, addr)
            .node(handle)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "handle {} is named by an edge entry but the registry has no node for it",
                    handle.id()
                )
            })
    }

    /// The BULK form: a sorted set of handles in ONE registry range scan — what a
    /// materialisation of several steps pays, instead of one read per step.
    fn handles_nodes(
        store: &EngineBox,
        addr: [u8; 2],
        handles: &[Handle],
    ) -> Result<Vec<NodeRef>, String> {
        let mut sorted: Vec<Handle> = handles.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let refs = okm_core::Handles::new(store, addr)
            .nodes(&sorted)
            .map_err(|e| e.to_string())?;
        handles
            .iter()
            .map(|wanted| {
                sorted
                    .binary_search(wanted)
                    .ok()
                    .and_then(|at| refs.get(at).cloned())
                    .ok_or_else(|| {
                        format!(
                            "handle {} is named by an edge entry but the registry has no node for it",
                            wanted.id()
                        )
                    })
            })
            .collect::<Result<Vec<NodeRef>, String>>()
    }

    /// One step, RESOLVED at the boundary: the refs the Python dict names.
    ///
    /// A traversal entry states handles (ADR-0067) — the far endpoint and both
    /// head handles — and a handle becomes a node in ONE registry point read.
    /// That read happens HERE, once per step the boundary materialises, never
    /// inside the walk: the entry key already carried everything but the ref.
    #[derive(Clone, Debug)]
    pub struct StepView {
        /// The entry's raw face key — the position a [`KeySet`] takes.
        pub key: Vec<u8>,
        /// The far endpoint, read through the registry.
        pub far: NodeRef,
        /// The edge's source, as a ref.
        pub src: NodeRef,
        /// The edge's destination, as a ref.
        pub dst: NodeRef,
        /// The predicate's interned id (a name is one vocabulary read away).
        pub predicate: u16,
    }

    impl StepView {
        /// The identity the view states — the tuple as the faces key it. Read off
        /// the resolved refs, so it costs nothing: a step that was materialised
        /// already paid for its one resolution.
        pub fn edge(&self) -> EdgeKey {
            EdgeKey::new(self.src.clone(), self.predicate, self.dst.clone())
        }
        /// Pair a step with the node the walk started from — the near side is
        /// already a ref (the cursor resolved it at its open), so only the FAR
        /// handle costs a read, and which head handle is the near one is a
        /// comparison, not a second lookup.
        fn new(
            key: Vec<u8>,
            head: &okm_core::model::graph::HopHead,
            near_handle: Handle,
            near: &NodeRef,
            far: NodeRef,
        ) -> Self {
            let (src, dst) = if head.src_handle == near_handle {
                (near.clone(), far.clone())
            } else {
                (far.clone(), near.clone())
            };
            StepView {
                key,
                far,
                src,
                dst,
                predicate: head.predicate,
            }
        }
    }

    /// One step dict: the edge's HEAD (its identity — `{src, dst, predicate}`),
    /// the FAR endpoint and the entry's own key — the last one because it is the
    /// position `okm-query`'s operators speak, so a walk can feed a [`KeySet`]
    /// directly.
    ///
    /// The predicate comes back by NAME: the entry carries the interned id, and
    /// this is the one place a step spends a vocabulary point read on it. The
    /// refs are the view's — resolved once, at the boundary.
    fn step_to_py(
        py: Python<'_>,
        store: &EngineBox,
        addr: [u8; 2],
        view: &StepView,
    ) -> PyResult<Py<PyAny>> {
        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("far", node_to_py(py, &view.far)?)?;
        dict.set_item("key", view.key.clone())?;
        let head = pyo3::types::PyDict::new(py);
        head.set_item("src", node_to_py(py, &view.src)?)?;
        head.set_item("dst", node_to_py(py, &view.dst)?)?;
        head.set_item(
            "predicate",
            predicate_name(store, addr, view.predicate).map_err(PyValueError::new_err)?,
        )?;
        dict.set_item("head", head)?;
        Ok(dict.into_any().unbind())
    }

    fn write_report_to_py(
        py: Python<'_>,
        store: &EngineBox,
        addr: [u8; 2],
        report: &WriteReport,
    ) -> PyResult<Py<PyAny>> {
        let dict = pyo3::types::PyDict::new(py);
        let edges = pyo3::types::PyList::empty(py);
        for key in &report.edges {
            edges.append(head_to_py(py, store, addr, key)?)?;
        }
        dict.set_item("edges", edges)?;
        // Each allocated group answers `(kind id, cluster id)` with the word the
        // caller named it by: `kind_label` turns the id back into that word.
        // Two keys, one per spelling: a caller that wrote a declaration knows
        // which kind it asked for, and the report says the same thing back
        // instead of handing it a list that mixes the two.
        let edge_sets: Vec<(u16, u64)> = report
            .edge_sets
            .iter()
            .map(|set| (set.kind.0, set.id))
            .collect();
        let node_sets: Vec<(u16, u64)> = report
            .node_sets
            .iter()
            .map(|set| (set.kind.0, set.id))
            .collect();
        dict.set_item("edge_sets", edge_sets)?;
        dict.set_item("node_sets", node_sets)?;
        Ok(dict.into_any().unbind())
    }

    fn retract_report_to_py(py: Python<'_>, report: &RetractReport) -> PyResult<Py<PyAny>> {
        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("nodes", report.nodes)?;
        dict.set_item("edges", report.edges)?;
        dict.set_item("memberships", report.memberships)?;
        Ok(dict.into_any().unbind())
    }

    fn cluster_ref_to_py(py: Python<'_>, cluster: &ClusterRef) -> PyResult<Py<PyAny>> {
        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("kind", cluster.kind.id())?;
        dict.set_item("id", cluster.id)?;
        Ok(dict.into_any().unbind())
    }

    /// A dynamic GRAPH over an embedded (or injected) store: the write verbs,
    /// the traversal streams and the cluster reads of ADR-0017 §4.
    ///
    /// It shares the store, not the declaration: a `Collection` beside it on the
    /// same engine is a different table in the same keyspace, because the
    /// dynamic form is schema-as-data (`Graph.from_collection` is the one-liner
    /// for "the graph over this collection's rows").
    #[pyclass]
    pub struct Graph {
        /// The Rust face. `Mutex` because `incorporate`/`retract` take `&mut`
        /// (they warm the vocabulary caches) while the reads take `&self`, and
        /// Python may reach both from two threads.
        inner: Arc<Mutex<DynGraph<EngineBox>>>,
        /// The same engine as a HANDLE (a clone is the keyspace, not a copy) —
        /// what a traversal cursor owns, because it cannot hold a borrow into
        /// `inner` across its own calls.
        store: EngineBox,
        ns: u16,
        /// The graph's own ADDRESS — the ns with its layout generation's bit (ADR-0075 §2). Every
        /// face, the handle registry, both vocabularies and the cluster rows live at this range,
        /// so the boundary hands it to the helpers instead of asking the store to re-derive it:
        /// a graph assembled from a schema has no meta row to ask.
        addr: [u8; 2],
        /// The declared endpoint widths ([`Members`]): what turns "where does
        /// this endpoint end" into a lookup — the whole reason an edge key needs
        /// no length prefix (ADR-0067). Captured at assembly because a cursor
        /// owns its scan and cannot borrow the graph's copy.
        members: Members,
        /// Whether the binding created the store (ADR-0088); `from_collection`
        /// inherits the source collection's provenance.
        provenance: Provenance,
    }

    impl Graph {
        /// Assemble over an engine the caller owns. A schema whose `ns_prefix`
        /// names another ns is REFUSED here rather than asserted in
        /// `okm_core::model::dynamic_graph::DynGraph::new`: the ns and the schema travel as a pair
        /// (ADR-0025), and a binding's job is to report the disagreement, not
        /// to abort the interpreter on it.
        pub fn assemble(
            store: EngineBox,
            schema: okm_core::schema::CollectionSchema,
            ns: u16,
        ) -> Result<Self, String> {
            Self::assemble_with(store, schema, ns, Provenance::Borrowed)
        }

        /// `assemble` with the provenance the constructing face carries: `Graph::new`
        /// owns the store it creates, a graph over a received store is borrowed
        /// (ADR-0088).
        fn assemble_with(
            store: EngineBox,
            schema: okm_core::schema::CollectionSchema,
            ns: u16,
            provenance: Provenance,
        ) -> Result<Self, String> {
            let addr = okm_core::model::document::ns_address(ns, u16::from(schema.layout_version))?;
            // The declaration's prefix may carry the identity bits only, so the
            // generation bit is masked — the same rule `DynGraph::new` applies.
            let agrees = schema.ns_prefix.is_empty()
                || (schema.ns_prefix.len() == 2
                    && schema.ns_prefix[0] & 0x7F == addr[0] & 0x7F
                    && schema.ns_prefix[1] == addr[1]);
            if !agrees {
                return Err(format!(
                    "graph assembly: ns {ns} disagrees with the schema's declared ns {:?} — the \
                     pair comes from one declaration, never from two",
                    schema.ns_prefix
                ));
            }
            let inner = DynGraph::new(store.clone(), ns, schema.clone());
            let members = inner.member_widths().clone();
            // The declarations this graph knows are claims a script may write a node by identity
            // against: its members (`member_widths` carries their addresses) and itself.
            register_schema(&schema);
            Ok(Graph {
                inner: Arc::new(Mutex::new(inner)),
                store,
                ns,
                addr,
                members,
                provenance,
            })
        }

        /// The host-injected face (plain Rust, like `Collection::with_store`):
        /// build a graph over an ENGINE THE HOST OWNS. Not a `#[pymethods]`
        /// shape — `Arc<dyn Engine>` is not marshalable — which is why it lives
        /// beside the shells rather than in them.
        pub fn with_store(
            engine: Arc<dyn Engine>,
            schema: &okm_core::schema::CollectionSchema,
            ns: u16,
        ) -> Result<Self, String> {
            Self::assemble(EngineBox::Injected(engine), schema.clone(), ns)
        }

        /// The engine handle this graph reads through.
        pub fn store_handle(&self) -> EngineBox {
            self.store.clone()
        }

        /// This graph as a key set's fetch SITE. A graph row IS its entry, so the
        /// site is the engine handle and nothing else — the arm that needs no
        /// assembly, stated where the choice is made.
        pub fn row_site(&self) -> KeySite {
            KeySite::Graph(self.store.clone())
        }

        /// The declared endpoint widths — what a host opening its own cursor
        /// ([`EdgeStream::filtered`]) needs, because the table that delimits an
        /// endpoint is the declaration's, not the key's (ADR-0067).
        pub fn member_widths(&self) -> &Members {
            &self.members
        }

        pub fn ns_id(&self) -> u16 {
            self.ns
        }

        /// Whether the binding created this graph's store (ADR-0088): `Graph::new`
        /// is owned, a graph over a received store is borrowed and a
        /// `from_collection` graph inherits the source collection's provenance.
        pub fn is_owned(&self) -> bool {
            self.provenance == Provenance::Owned
        }

        /// The write verb, plain Rust: `incorporate` with a fragment already
        /// built (the shells below add only the dict → fragment coercion).
        pub fn incorporate_dyn(&self, fragment: DynFragment) -> Result<WriteReport, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .incorporate(fragment)
        }

        /// The delete verb, plain Rust.
        pub fn retract_dyn(&self, fragment: DynFragment) -> Result<RetractReport, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retract(fragment)
        }

        /// One hop out of `node`, as an OWNED cursor.
        pub fn out_dyn(&self, node: &NodeRef) -> EdgeStream {
            EdgeStream::open(
                self.store.clone(),
                self.addr,
                Direction::Out,
                node.clone(),
                self.members.clone(),
            )
        }

        /// One hop in to `node` — the mirror face.
        pub fn inn_dyn(&self, node: &NodeRef) -> EdgeStream {
            EdgeStream::open(
                self.store.clone(),
                self.addr,
                Direction::In,
                node.clone(),
                self.members.clone(),
            )
        }

        /// Is `key` a member of cluster `(kind, cluster)`? One point read.
        ///
        /// The plain-Rust face speaks `EdgeKey` — the tuple plus its interned
        /// predicate id, which is what the faces carry; the head-shaped
        /// spelling lives in the `#[pymethods]` shell. [`Graph::key_of`] is the
        /// one translation, for a host that holds names.
        pub fn edge_member_of_dyn(
            &self,
            kind: Kind,
            cluster: u64,
            key: &EdgeKey,
        ) -> Result<bool, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .edge_member_of(kind, cluster, key)
        }

        pub fn edge_members_dyn(&self, kind: Kind, cluster: u64) -> Result<Vec<EdgeKey>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .edge_members(kind, cluster)
        }

        pub fn children_dyn(&self, kind: Kind, parent: u64) -> Result<Vec<u64>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .children(kind, parent)
        }

        pub fn parent_dyn(&self, kind: Kind, id: u64) -> Result<u64, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .parent(kind, id)
        }

        pub fn clusters_dyn(&self, kind: Kind) -> Result<Vec<u64>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clusters(kind)
        }

        pub fn all_clusters_dyn(&self) -> Result<Vec<ClusterRef>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .all_clusters()
        }

        pub fn edge_count_dyn(&self, kind: Kind, id: u64) -> Result<u64, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .edge_count(kind, id)
        }

        pub fn edge_sets_of_dyn(&self, key: &EdgeKey) -> Result<Vec<ClusterRef>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .edge_sets_of(key)
                .map(|sets| {
                    sets.into_iter()
                        .map(|set| ClusterRef::new(set.kind, set.id))
                        .collect()
                })
        }

        /// The declared member NODES of a cluster, in key order (ADR-0068).
        pub fn node_members_dyn(&self, kind: Kind, cluster: u64) -> Result<Vec<NodeRef>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .node_members(kind, cluster)
        }

        /// Is `node` a DECLARED member of `(kind, cluster)`? One point read — and
        /// the declared half only: a node an edge names is a member of the
        /// clusters that edge belongs to, which is `edge_sets_of`.
        pub fn node_member_of_dyn(
            &self,
            kind: Kind,
            cluster: u64,
            node: &NodeRef,
        ) -> Result<bool, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .node_member_of(kind, cluster, node)
        }

        /// The node count the cluster row states (0 when it has no row).
        pub fn node_count_dyn(&self, kind: Kind, id: u64) -> Result<u64, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .node_count(kind, id)
        }

        /// Every cluster that DECLARES `node` a member: one scan of the node →
        /// cluster face. Incident edges are a different question — ask
        /// `edge_sets_of` per edge for those.
        pub fn node_sets_of_dyn(&self, node: &NodeRef) -> Result<Vec<ClusterRef>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .node_sets_of(node)
                .map(|sets| {
                    sets.into_iter()
                        .map(|set| ClusterRef::new(set.kind, set.id))
                        .collect()
                })
        }

        /// Intern a kind label (0x0A/0x0B) and hand back its id — a write of the
        /// collection's own vocabulary, which is why nothing declared it up front.
        pub fn kind_id_dyn(&self, label: &str) -> Result<Kind, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .kind_id(label)
        }

        /// The label a kind was interned under; `None` for an unminted number.
        pub fn kind_label_dyn(&self, kind: Kind) -> Result<Option<String>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .kind_label(kind)
        }

        /// Every interned kind, id-ordered.
        pub fn kinds_dyn(&self) -> Result<Vec<(u16, String)>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .kinds()
        }

        /// One edge, decoded: endpoints, predicate by NAME, attributes.
        pub fn edge_dyn(&self, key: &EdgeKey) -> Result<Option<DynEdge>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_edge(key)
        }

        /// A head's identity in this graph's vocabulary — the ONE translation
        /// from "the tuple a caller names" to "the key the faces carry".
        ///
        /// `None` when no edge ever interned the predicate: no row can hold
        /// that edge, so a read answers nothing and a delete is nothing to do.
        pub fn key_of(&self, head: &Bound<'_, PyAny>, what: &str) -> PyResult<Option<EdgeKey>> {
            head_key(&self.store, self.addr, head, what)
        }

        pub fn lookup_dyn(
            &self,
            kind: Kind,
            id: u64,
        ) -> Result<Option<okm_core::model::dynamic_cluster::ClusterRow>, String> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .lookup(kind, id)
        }
    }

    #[pymethods]
    impl Graph {
        /// A graph over its own fresh ephemeral store (`Graph(schema, ns)`), or over
        /// an explicit `Store` (`Graph(store, schema, ns)` — ADR-0089). Either way the
        /// graph is OWNED and may declare (ADR-0088). For a graph over an existing
        /// collection's rows see `from_collection`.
        #[new]
        #[pyo3(signature = (first, second, third=None))]
        fn new(
            first: &Bound<'_, PyAny>,
            second: &Bound<'_, PyAny>,
            third: Option<u16>,
        ) -> PyResult<Self> {
            let (engine, schema, ns) = owned_args(first, second, third, "Graph")?;
            Self::assemble_with(engine, schema, ns, Provenance::Owned)
                .map_err(PyValueError::new_err)
        }

        /// The graph over the SAME store a `Collection` writes — the
        /// schema-as-data case: one keyspace, a document table and a graph
        /// beside it. `schema` defaults to the collection's own; pass one that
        /// declares a `members` set (the graph declaration's node collections)
        /// to have endpoints checked against it.
        ///
        /// The collection must be OWNED (ADR-0088): deciding that this table is a
        /// graph table with this member set is itself a declaration, so both
        /// spellings are refused on a borrowed collection (the host injects a
        /// `Graph` when it wants a scripted graph over its store).
        #[staticmethod]
        #[pyo3(signature = (collection, schema=None))]
        fn from_collection(collection: &Collection, schema: Option<&Schema>) -> PyResult<Self> {
            collection.provenance.guard("Graph.from_collection")?;
            let schema = match schema {
                Some(s) => s.inner.as_ref().clone(),
                None => collection.schema.clone(),
            };
            Self::assemble_with(
                collection.store_handle(),
                schema,
                collection.ns,
                collection.provenance,
            )
            .map_err(PyValueError::new_err)
        }

        /// Write one fragment — the verb (ADR-0066 §7, dynamic form). One engine
        /// commit, so a reader sees all of it or none of it, and a fragment that
        /// is refused writes nothing.
        ///
        /// The fragment is a dict:
        ///
        /// ```text
        /// {
        ///   "edges":     [{src, dst, predicate, attrs?}, …],
        ///   "clusters":  [{kind, payload?, parent?, id?, nodes?}, …],
        ///   "reduce_edge":    {name: value},   # folded onto every edge payload
        ///   "reduce_cluster": {name: value},   # folded onto every declared payload
        ///   "remove":    [{kind, id, nodes?}, …],  # detach this batch's edges,
        ///                                        # and retract node declarations
        /// }
        /// ```
        ///
        /// `kind` is `community` / `event` / `subgraph` / `scope` or its byte.
        /// A node is `{"ns": int, "key": bytes}` or `(ns, key)`. An EDGE has no
        /// id (ADR-0067): its head — `(src, dst, predicate)` — IS its identity,
        /// so a declaration naming a tuple no row holds creates the edge and one
        /// naming a live tuple re-asserts it (the reducer decides its attributes,
        /// and a cluster declaration in the same fragment adopts it).
        ///
        /// The reducers take a DICT OF FIELDS, not a callable: the Rust hooks are
        /// `Fn(&Dict, &Dict) -> Dict`, so a Python callable would be handed both
        /// payloads and would re-encode the whole row for every entry — and on this
        /// form the payload is data, so the fold is data too. The folds a dict
        /// cannot express (accumulate, read-then-write) stay in Rust.
        ///
        /// A fragment that carries deletions is REFUSED by this verb with
        /// the dynamic form's own message ("incorporate writes; … that is retract's
        /// verb"), as `ValueError` — the same refusal the Rust face raises.
        ///
        /// Answers `{"edges": […], "edge_sets": [(kind, id), …], "node_sets": [(kind, id), …]}`:
        /// the heads this write asserted, in declaration order, and the ids the
        /// declarations were given — one key per spelling (an `id` the caller
        /// supplied is not in either list). A head feeds straight back into
        /// `edge` / `member_of` / `edge_sets_of` / a `retract`.
        fn incorporate(&self, fragment: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
            let fragment = fragment_of(fragment, ReadFor::Write, &self.store, self.addr)?;
            let report = self
                .incorporate_dyn(fragment)
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| write_report_to_py(py, &self.store, self.addr, &report))
        }

        /// Remove — the inverse verb, same fragment shape:
        ///
        /// ```text
        /// {
        ///   "edges":            [{src, dst, predicate}, …],   # heads; a dict with attrs is refused
        ///   "clusters":         [{kind, id, nodes?}, …],       # node members are nested here
        ///   "delete_edges":     [{src, dst, predicate}, …],
        ///   "delete_nodes":     [{ns, key}, …],
        ///   "delete_clusters":  [{kind, id}, …],
        /// }
        /// ```
        ///
        /// An edge is named by its HEAD: `(src, dst, predicate)`, a dict or the
        /// 3-tuple. There is no id to delete by any more (ADR-0067).
        ///
        /// Deleting a NODE takes every edge incident to it (both directions, the
        /// predicate faces, the payload row, the dynamic segment, those edges'
        /// membership rows). Deleting an EDGE leaves both endpoints standing,
        /// even when they are then connected to nothing. A head nobody holds —
        /// including a predicate nothing ever interned — is nothing to do, not a
        /// refusal.
        ///
        /// A fragment that declares writes (edge/cluster declarations, a
        /// reducer, a `remove`) is refused with the dynamic form's message
        /// ("retract removes; … that is incorporate's verb"). An edge dict
        /// carrying `attrs` is a DECLARATION, so that is the shape it is read as.
        ///
        /// Answers `{"nodes": n, "edges": n, "memberships": n}`.
        fn retract(&self, fragment: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
            let fragment = fragment_of(fragment, ReadFor::Delete, &self.store, self.addr)?;
            let report = self.retract_dyn(fragment).map_err(PyValueError::new_err)?;
            Python::attach(|py| retract_report_to_py(py, &report))
        }

        /// One edge by HEAD: `{src, dst, predicate, attrs}`, or `None`.
        /// The predicate comes back by NAME (the vocabulary resolves it), and the
        /// attributes as the map the edge was written with.
        ///
        /// `None` also covers a predicate nothing ever interned — no edge can
        /// carry a name the vocabulary does not hold.
        fn edge(&self, head: &Bound<'_, PyAny>) -> PyResult<Option<Py<PyAny>>> {
            let Some(key) = self.key_of(head, "edge")? else {
                return Ok(None);
            };
            let Some(edge) = self.edge_dyn(&key).map_err(PyValueError::new_err)? else {
                return Ok(None);
            };
            Python::attach(|py| {
                let dict = pyo3::types::PyDict::new(py);
                dict.set_item("src", node_to_py(py, &edge.src)?)?;
                dict.set_item("dst", node_to_py(py, &edge.dst)?)?;
                dict.set_item("predicate", edge.predicate.clone())?;
                dict.set_item("attrs", map_to_dict(py, &edge.attrs)?)?;
                Ok(Some(dict.into_any().unbind()))
            })
        }

        // ---- traversal: one hop, as a real iterator ----

        /// The out-edges of `node`, as a LAZY iterator: one entry per `next()`,
        /// read straight off the face. The entry key states the predicate and the
        /// far endpoint as a HANDLE; turning that into the `far` dict a caller
        /// sees is ONE registry point read per step, at the boundary (ADR-0067) —
        /// never a read of the walked face and never a per-hop walk of the graph.
        ///
        /// Dropping the stream stops the scan where it stands — that is what the
        /// laziness is for, and `pulled` reports how many entries the walk
        /// actually read, so the saving is visible rather than claimed.
        fn out(&self, node: &Bound<'_, PyAny>) -> PyResult<EdgeStream> {
            Ok(self.out_dyn(&node_of(node, "out")?))
        }

        /// The in-edges of `node`, the mirror face. Its step's `far` is the
        /// SOURCE, and `head.dst` is the node the walk started from.
        fn inn(&self, node: &Bound<'_, PyAny>) -> PyResult<EdgeStream> {
            Ok(self.inn_dyn(&node_of(node, "inn")?))
        }

        /// One hop out — the chainable spelling of `out`: two hops is
        /// `flat_map` over the first walk's `far`, and the depth lives in the
        /// caller's iterator chain.
        fn walk(&self, node: &Bound<'_, PyAny>) -> PyResult<EdgeStream> {
            self.out(node)
        }

        // ---- cluster reads ----

        /// Is the edge named by `head` a member of cluster `(kind, cluster)`? One
        /// point read. A head nothing holds — or a predicate nothing ever
        /// interned — answers `False`.
        fn edge_member_of(
            &self,
            kind: &Bound<'_, PyAny>,
            cluster: u64,
            head: &Bound<'_, PyAny>,
        ) -> PyResult<bool> {
            let kind = kind_arg(&self.store, self.addr, kind, "member_of")?;
            let Some(key) = self.key_of(head, "member_of")? else {
                return Ok(false);
            };
            self.edge_member_of_dyn(kind, cluster, &key)
                .map_err(PyValueError::new_err)
        }

        /// The member edges of one cluster, in key order: one prefix scan of
        /// the authority face. One HEAD per member — `{src, dst, predicate}`,
        /// the shape `member_of` / `edge_sets_of` / `edge` take back.
        fn edge_members(&self, kind: &Bound<'_, PyAny>, cluster: u64) -> PyResult<Vec<Py<PyAny>>> {
            let kind = kind_arg(&self.store, self.addr, kind, "members")?;
            let keys = self
                .edge_members_dyn(kind, cluster)
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| {
                keys.iter()
                    .map(|key| head_to_py(py, &self.store, self.addr, key))
                    .collect()
            })
        }

        /// The declared member NODES of one cluster, in key order: one prefix
        /// scan of the authority face plus one registry batch. One dict per
        /// member — `{"ns": int, "key": bytes}`, the shape `delete_nodes` reads.
        fn node_members(&self, kind: &Bound<'_, PyAny>, cluster: u64) -> PyResult<Vec<Py<PyAny>>> {
            let kind = kind_arg(&self.store, self.addr, kind, "nodes")?;
            let nodes = self
                .node_members_dyn(kind, cluster)
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| nodes.iter().map(|node| node_to_py(py, node)).collect())
        }

        /// Is `node` a DECLARED member of cluster `(kind, cluster)`? A node an
        /// edge touches is a member of the clusters that EDGE belongs to —
        /// `edge_sets_of(head)` — which is the other half of the union.
        fn node_member_of(
            &self,
            kind: &Bound<'_, PyAny>,
            cluster: u64,
            node: &Bound<'_, PyAny>,
        ) -> PyResult<bool> {
            let kind = kind_arg(&self.store, self.addr, kind, "node_member_of")?;
            let node = node_of(node, "node_member_of")?;
            self.node_member_of_dyn(kind, cluster, &node)
                .map_err(PyValueError::new_err)
        }

        /// The node count the cluster row states (0 when it has no row).
        fn node_count(&self, kind: &Bound<'_, PyAny>, id: u64) -> PyResult<u64> {
            let kind = kind_arg(&self.store, self.addr, kind, "node_count")?;
            self.node_count_dyn(kind, id).map_err(PyValueError::new_err)
        }

        /// Every cluster that DECLARES `node` a member:
        /// `[{"kind": int, "id": int}]`, one scan of the derived mirror.
        fn node_sets_of(&self, node: &Bound<'_, PyAny>) -> PyResult<Vec<Py<PyAny>>> {
            let node = node_of(node, "node_sets_of")?;
            let clusters = self
                .node_sets_of_dyn(&node)
                .map_err(PyValueError::new_err)?;
            Python::attach(|py| clusters.iter().map(|c| cluster_ref_to_py(py, c)).collect())
        }

        /// Intern a kind label and hand back its id: the vocabulary is the
        /// caller's, and this is the door that writes it (faces 0x0A/0x0B). Every
        /// verb below takes either this id or the label itself.
        fn kind_id(&self, label: &str) -> PyResult<u16> {
            self.kind_id_dyn(label)
                .map(|kind| kind.0)
                .map_err(PyValueError::new_err)
        }

        /// The label a kind was interned under; `None` for a number nobody minted.
        fn kind_label(&self, kind: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
            let kind = kind_arg(&self.store, self.addr, kind, "kind_label")?;
            self.kind_label_dyn(kind).map_err(PyValueError::new_err)
        }

        /// Every kind this collection has interned, id-ordered: `[(id, label), …]`.
        fn kinds(&self) -> PyResult<Vec<(u16, String)>> {
            self.kinds_dyn().map_err(PyValueError::new_err)
        }

        /// The children of one cluster: one scan of the child index.
        fn children(&self, kind: &Bound<'_, PyAny>, parent: u64) -> PyResult<Vec<u64>> {
            let kind = kind_arg(&self.store, self.addr, kind, "children")?;
            self.children_dyn(kind, parent)
                .map_err(PyValueError::new_err)
        }

        /// One cluster row: `{kind, id, parent, edge_count, node_count,
        /// payload}`, or `None` when no row holds it. `parent` 0 means "no
        /// parent"; the two counts are the numbers the row states, one per
        /// member kind (ADR-0068).
        fn lookup(&self, kind: &Bound<'_, PyAny>, id: u64) -> PyResult<Option<Py<PyAny>>> {
            let kind = kind_arg(&self.store, self.addr, kind, "lookup")?;
            let Some(row) = self.lookup_dyn(kind, id).map_err(PyValueError::new_err)? else {
                return Ok(None);
            };
            Python::attach(|py| {
                let dict = pyo3::types::PyDict::new(py);
                dict.set_item("kind", kind.id())?;
                dict.set_item("id", id)?;
                dict.set_item("parent", row.parent)?;
                dict.set_item("edge_count", row.edge_count())?;
                dict.set_item("node_count", row.node_count())?;
                dict.set_item("payload", map_to_dict(py, &row.payload)?)?;
                Ok(Some(dict.into_any().unbind()))
            })
        }

        /// The parent of one cluster — one point read; `0` = no parent.
        fn parent(&self, kind: &Bound<'_, PyAny>, id: u64) -> PyResult<u64> {
            let kind = kind_arg(&self.store, self.addr, kind, "parent")?;
            self.parent_dyn(kind, id).map_err(PyValueError::new_err)
        }

        /// Every cluster of one kind, in id order.
        fn clusters(&self, kind: &Bound<'_, PyAny>) -> PyResult<Vec<u64>> {
            let kind = kind_arg(&self.store, self.addr, kind, "clusters")?;
            self.clusters_dyn(kind).map_err(PyValueError::new_err)
        }

        /// Every cluster of every kind: `[{"kind": int, "id": int}]`.
        fn all_clusters(&self) -> PyResult<Vec<Py<PyAny>>> {
            let clusters = self.all_clusters_dyn().map_err(PyValueError::new_err)?;
            Python::attach(|py| clusters.iter().map(|c| cluster_ref_to_py(py, c)).collect())
        }

        /// The member count the cluster row states (0 when it has no row).
        fn edge_count(&self, kind: &Bound<'_, PyAny>, id: u64) -> PyResult<u64> {
            let kind = kind_arg(&self.store, self.addr, kind, "edge_count")?;
            self.edge_count_dyn(kind, id).map_err(PyValueError::new_err)
        }

        /// Every cluster the edge named by `head` belongs to:
        /// `[{"kind": int, "id": int}]`.
        ///
        /// The reverse of `members`, one scan of the derived mirror. This is the
        /// EDGE half only: for the declared half of the same question ask
        /// `node_sets_of` (ADR-0068 — the two are two facts, so they are two
        /// verbs).
        fn edge_sets_of(&self, head: &Bound<'_, PyAny>) -> PyResult<Vec<Py<PyAny>>> {
            let Some(key) = self.key_of(head, "edge_sets_of")? else {
                return Ok(Vec::new());
            };
            let clusters = self.edge_sets_of_dyn(&key).map_err(PyValueError::new_err)?;
            Python::attach(|py| clusters.iter().map(|c| cluster_ref_to_py(py, c)).collect())
        }
    }

    /// One node's edges, one direction, as a LAZY, ORDERED cursor — the binding
    /// side of `okm_core::model::dynamic_graph::DynEdgeStream`.
    ///
    /// It is a cursor of its OWN because a `#[pyclass]` cannot hold the borrowed
    /// stream: a `DynEdgeStream<'a, S>` borrows the store, and the store lives
    /// inside the graph, so the borrow could not outlive one call. This type
    /// OWNS the engine handle (a clone is the keyspace) and the scan it opened,
    /// and asks the dynamic form what each entry means (`edge_step`) and where a walk
    /// starts (`edge_face_prefix`) — the layout stays in one place; only the
    /// position lives here.
    ///
    /// The contracts it inherits, unchanged:
    ///
    /// - **One entry per step.** Construction puts the first entry on top and
    ///   each `next` hands it back and pulls at most one more, so a consumer
    ///   reads at most one entry ahead and dropping the cursor stops the scan.
    /// - **Ordered by entry key** — the far endpoint's handle order, which is the
    ///   face's own address order, not an insertion order.
    /// - **Cycle-unaware.** One node's edges and stop; a visited set would price
    ///   every walk for a question only the caller can ask.
    ///
    /// `unsendable` because the engine's scan cursor is not `Sync` (a native
    /// backend's snapshot and range are thread-affine), and a cursor is a
    /// POSITION anyway: it belongs to the thread that opened it. The `Graph` it
    /// came from stays sendable — opening a walk per thread is the shape.
    #[pyclass(unsendable)]
    pub struct EdgeStream {
        store: EngineBox,
        /// The graph's ADDRESS: `[ns][slot]` faces live at the plain ns OR'd with
        /// the declaration's generation bit (ADR-0075 §2).
        addr: [u8; 2],
        /// The declared endpoint widths — the cursor OWNS its scan, so it owns
        /// the table that says where each endpoint ends (ADR-0067: no length
        /// prefix in the key, the declaration delimits it).
        members: Members,
        dir: Direction,
        node: NodeRef,
        /// That node's HANDLE — the face prefix and the near side of every head
        /// the cursor reports. Resolved ONCE, at the open; [`Handle::NONE`] means
        /// the graph never saw the node as an endpoint (an empty walk).
        handle: Handle,
        /// The pushed-down predicate id, or `None` for the untyped face.
        filter: Option<u16>,
        /// The face cursor; `None` means spent before its first item (a
        /// predicate nobody interned has no face to walk).
        scan: Option<okm_core::storage::ScanIter>,
        /// Bytes of key before the far endpoint (the scanned prefix's length).
        suffix_at: usize,
        /// The entry on top; `None` once spent.
        cur: Option<(Vec<u8>, EdgeStep)>,
        /// The fault that ended the walk, if one did.
        err: Option<String>,
        /// Whether `__next__` already raised that fault (it raises once and then
        /// answers `None`, so a Python `for` loop is not interrupted twice).
        err_raised: bool,
        /// Entries the cursor READ — the number the laziness claims are about.
        pulled: usize,
        /// Entries it ANSWERED.
        steps: usize,
    }

    impl EdgeStream {
        /// A cursor over one node's edges. Plain Rust, so a host test can drive
        /// a traversal without an interpreter (the same reason `Collection`
        /// keeps its `_doc` methods beside the `#[pymethods]` shell).
        pub fn open(
            store: EngineBox,
            addr: [u8; 2],
            dir: Direction,
            node: NodeRef,
            members: Members,
        ) -> Self {
            let mut stream = EdgeStream {
                store,
                addr,
                members,
                dir,
                node,
                handle: Handle::NONE,
                filter: None,
                scan: None,
                suffix_at: 0,
                cur: None,
                err: None,
                err_raised: false,
                pulled: 0,
                steps: 0,
            };
            // The row-level rule at the open, as the core cursor holds it: an identity names no
            // range to walk, and this cursor answers that in its fault channel rather than as an
            // empty walk (ADR-0075 §2).
            if let Err(e) = stream.members.check_address(&stream.node) {
                stream.err = Some(e.to_string());
                return stream;
            }
            // ONE resolution at the open: the face is keyed by the node's
            // handle, so a node the graph never saw has no face at all (an empty
            // walk, not a fault) — and the near side of every head this cursor
            // reports is the ref it was opened on.
            match okm_core::Handles::new(&stream.store, stream.addr).handle_of(&stream.node) {
                Ok(Some(handle)) => {
                    stream.handle = handle;
                    stream.reopen(None);
                }
                Ok(None) => {}
                Err(e) => stream.err = Some(e.to_string()),
            }
            stream
        }

        fn prefix(&self) -> Vec<u8> {
            okm_core::model::dynamic_graph::edge_face_prefix(
                self.addr,
                self.dir,
                self.filter,
                self.handle,
            )
        }

        /// Point the cursor at (possibly) another face and re-fill it. A filter
        /// change is a different FACE, not a narrower range on the same one, so
        /// the position does not survive — the old scan is dropped and the new
        /// one starts at its own first entry.
        fn reopen(&mut self, filter: Option<u16>) {
            self.filter = filter;
            let prefix = self.prefix();
            self.suffix_at = prefix.len();
            self.cur = None;
            self.err = None;
            let end = okm_core::storage::prefix_end(&prefix);
            self.scan = Some(self.store.scan_range(&prefix, end.as_deref()));
            self.fill();
        }

        /// Put the next decodable entry on top, or clear it when the face ends.
        /// An entry whose key this face cannot carry is SKIPPED rather than
        /// guessed at — it belongs to some other layout.
        fn fill(&mut self) {
            self.cur = None;
            loop {
                let next = match self.scan.as_mut() {
                    Some(scan) => scan.next(),
                    None => return,
                };
                match next {
                    None => return,
                    Some(Err(e)) => {
                        self.err = Some(e.to_string());
                        self.scan = None;
                        return;
                    }
                    Some(Ok((key, _))) => {
                        self.pulled += 1;
                        // The entry's key states the predicate and the far handle;
                        // nothing is resolved here (that is the boundary's job,
                        // `next_view` / `views`).
                        if let Some(step) = okm_core::model::dynamic_graph::edge_step(
                            &key,
                            self.suffix_at,
                            self.dir,
                            self.handle,
                            self.filter,
                        ) {
                            self.cur = Some((key, step));
                            return;
                        }
                    }
                }
            }
        }

        /// The next hop — its raw face key and the step it decodes to.
        ///
        /// Handles, not refs: the walk resolves nothing (see [`Self::next_view`]
        /// for the boundary's one read).
        pub fn next_step(&mut self) -> Option<(Vec<u8>, EdgeStep)> {
            let entry = self.cur.take()?;
            self.fill();
            self.steps += 1;
            Some(entry)
        }

        /// The next hop, RESOLVED at the boundary: ONE registry point read for
        /// the far endpoint (the near side is the node the cursor was opened on),
        /// and the head read off the entry.
        pub fn next_view(&mut self) -> Result<Option<StepView>, String> {
            let Some((key, step)) = self.next_step() else {
                return Ok(None);
            };
            Ok(Some(self.view(key, &step)?))
        }

        /// One materialised step: the far handle through the registry, once.
        fn view(&self, key: Vec<u8>, step: &EdgeStep) -> Result<StepView, String> {
            let far = handle_node(&self.store, self.addr, step.far_handle)?;
            Ok(StepView::new(key, &step.head, self.handle, &self.node, far))
        }

        /// The boundary for SEVERAL steps at once: the whole run's far handles
        /// through ONE registry range scan (the bulk resolver), instead of one
        /// read per step. The same views `next_view` answers one at a time.
        pub fn views(&self, steps: &[(Vec<u8>, EdgeStep)]) -> Result<Vec<StepView>, String> {
            let handles: Vec<Handle> = steps.iter().map(|(_, step)| step.far_handle).collect();
            let far = handles_nodes(&self.store, self.addr, &handles)?;
            Ok(steps
                .iter()
                .zip(far)
                .map(|((key, step), far)| {
                    StepView::new(key.clone(), &step.head, self.handle, &self.node, far)
                })
                .collect())
        }

        /// The same hop narrowed to one predicate, PUSHED DOWN onto the
        /// `0x08`/`0x09` prefix: the cursor OPENS on that predicate's entries,
        /// so not one entry of the node's whole face is read and thrown away.
        ///
        /// An unknown name is an EMPTY cursor with no scan behind it at all — no
        /// edge can carry a predicate nobody wrote.
        pub fn filtered(
            store: EngineBox,
            addr: [u8; 2],
            dir: Direction,
            node: NodeRef,
            predicate: &str,
            members: Members,
        ) -> Result<Self, String> {
            let filter = okm_core::model::dynamic_graph::predicate_id_in(&store, &addr, predicate)?;
            let mut stream = EdgeStream {
                store,
                addr,
                members,
                dir,
                node,
                handle: Handle::NONE,
                filter,
                scan: None,
                suffix_at: 0,
                cur: None,
                err: None,
                err_raised: false,
                pulled: 0,
                steps: 0,
            };
            // One resolution at the open, like `open`: the face is the
            // predicate's AND the node's handle, so an unknown predicate or a
            // node the graph never saw is an empty cursor with no scan behind it.
            let handle = okm_core::Handles::new(&stream.store, addr)
                .handle_of(&stream.node)
                .map_err(|e| e.to_string())?;
            if let (Some(id), Some(handle)) = (filter, handle) {
                stream.handle = handle;
                stream.reopen(Some(id));
            }
            Ok(stream)
        }

        /// Entries the cursor has READ (the number a laziness claim is about).
        pub fn pulled_count(&self) -> usize {
            self.pulled
        }

        /// Entries it has ANSWERED.
        pub fn step_count(&self) -> usize {
            self.steps
        }

        pub fn error_text(&self) -> Option<&str> {
            self.err.as_deref()
        }

        /// Which face family this cursor walks.
        pub fn direction_of(&self) -> Direction {
            self.dir
        }

        /// The pushed-down predicate id, or `None` for the untyped face.
        pub fn filter_id(&self) -> Option<u16> {
            self.filter
        }
    }

    #[pymethods]
    impl EdgeStream {
        fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
            slf
        }

        /// The next hop: `{far: {ns, key}, key, head: {src, dst, predicate}}`.
        /// A spent face answers `StopIteration` — the iterator protocol, so
        /// `for step in g.out(n)` (and `next(it, None)`) work.
        ///
        /// `head` is the edge's IDENTITY (ADR-0067), so it feeds straight back
        /// into `edge` / `member_of` / `edge_sets_of` / a `retract`. The predicate
        /// is resolved to its name here (one vocabulary point read per step), and
        /// the FAR endpoint costs ONE registry point read — the near one is the
        /// node the walk started from, which the cursor resolved at its open.
        /// The walk itself reads no row.
        ///
        /// A fault mid-walk RAISES `ValueError` rather than reading as "no more
        /// neighbours" (the distinction an iterator cannot draw, and the one a
        /// caller needs before it trusts an empty answer). It raises once;
        /// `error` keeps the text afterwards.
        fn __next__(&mut self) -> PyResult<Option<Py<PyAny>>> {
            match self.next_view() {
                Ok(Some(view)) => {
                    Python::attach(|py| step_to_py(py, &self.store, self.addr, &view).map(Some))
                }
                Ok(None) => match (&self.err, self.err_raised) {
                    (Some(e), false) => {
                        let message = format!("graph traversal: {e}");
                        self.err_raised = true;
                        Err(PyValueError::new_err(message))
                    }
                    _ => Ok(None),
                },
                Err(e) => {
                    self.err = Some(e.clone());
                    self.err_raised = true;
                    Err(PyValueError::new_err(format!("graph traversal: {e}")))
                }
            }
        }

        /// The same hop, narrowed to one predicate — a NEW iterator over that
        /// predicate's own face (the position restarts there: a filter change is
        /// a different key space, so the old one's position is not a bound in
        /// it). An unknown predicate answers an empty iterator, not an error.
        fn by(&self, predicate: &str) -> PyResult<Self> {
            EdgeStream::filtered(
                self.store.clone(),
                self.addr,
                self.dir,
                self.node.clone(),
                predicate,
                self.members.clone(),
            )
            .map_err(PyValueError::new_err)
        }

        /// Entries the cursor has READ. Compare it with the face's size after a
        /// `break`: that difference is the scan the laziness saved.
        #[getter]
        fn pulled(&self) -> usize {
            self.pulled
        }

        /// Entries the cursor has ANSWERED.
        #[getter]
        fn steps(&self) -> usize {
            self.steps
        }

        /// The fault that ended this walk, if one did (`None` for a face that
        /// simply ran out).
        #[getter]
        fn error(&self) -> Option<String> {
            self.err.clone()
        }

        /// `"out"` or `"in"`.
        #[getter]
        fn direction(&self) -> &'static str {
            match self.dir {
                Direction::Out => "out",
                Direction::In => "in",
            }
        }

        /// The pushed-down predicate id, when `by` narrowed this walk.
        #[getter]
        fn predicate(&self) -> Option<u16> {
            self.filter
        }

        /// The node the walk started from.
        #[getter]
        fn node(&self) -> PyResult<Py<PyAny>> {
            Python::attach(|py| node_to_py(py, &self.node))
        }
    }

    /// An ordered, deduplicated set of ENTRY KEYS: the second input of a set
    /// operator, and the shape okm-query's alignment speaks.
    ///
    /// The point is the TWO-STEP semantics, kept instead of degenerating into a
    /// Python loop over ids: the set operators run inside one call, and `fetch`
    /// turns the surviving keys into rows in one more. A `for` loop in Python
    /// would be a round trip per id, which is exactly what the operators exist
    /// to avoid.
    ///
    /// A THIN wrapper, and nothing else: the container is `okm_core::KeySet`
    /// (ordered, deduplicated, algebra-free) and the algebra over two of them is
    /// `okm_query::HeldSets`. This type exists only to make those two a Python
    /// object — it stores no logic, so the Steel binding holds the same
    /// container and the same operators instead of a copy of each. `fetch` is the
    /// one thing that is not shared, and cannot be: reading rows needs the SITE
    /// the keys came from — a collection knows its schema and both segments, a
    /// store alone knows neither — which is a binding's business, not a key
    /// type's.
    #[pyclass]
    pub struct KeySet {
        inner: SharedKeySet<Vec<u8>>,
    }

    /// What a key set's `fetch` reads rows THROUGH: the site the keys came from,
    /// with everything that site needs to answer a row.
    ///
    /// The distinction is the whole point of this type. A store can `get` a key,
    /// but only a COLLECTION can say what the row AT that key is: the assembled
    /// document is the primary row plus the dynamic segment, and the segment's
    /// layout lives in the collection's schema. `merge` / `#[ok_reduce]` put
    /// their fields in the segment, so a fetch that resolved to a bare engine
    /// answered a partial row for exactly the documents a caller most wanted —
    /// the same key set reading differently here than through `key-fetch!`.
    pub enum KeySite {
        /// A collection: keys are document pkeys, rows are the ASSEMBLED
        /// document (`DynamicCollection::fetch` — the call the Steel binding's
        /// `key-fetch!` makes, so the two bindings cannot answer differently).
        Collection(Arc<Mutex<okm_core::model::dynamic_collection::DynamicCollection<EngineBox>>>),
        /// A graph: keys are face entry keys, rows are the entries' value bytes.
        /// There is nothing to assemble — a graph row IS its entry — so this arm
        /// reads the store directly, as it always did.
        Graph(EngineBox),
    }

    /// One row behind a key set's `fetch`: the key, and what the site answers at
    /// it (`None` when the key is gone — a normal race on a live store, not a
    /// failure).
    #[derive(Clone, Debug, PartialEq)]
    pub enum KeyRowValue {
        /// A collection row: the whole document, both segments merged.
        Document(Dict),
        /// A graph row: the entry's value bytes, unassembled by design.
        Entry(Vec<u8>),
    }

    /// One row behind a key set's `fetch`: the key and its value.
    pub type KeyRow = (Vec<u8>, Option<KeyRowValue>);

    impl KeySet {
        /// A set from any key sequence: the sort and dedupe that make a `Vec` a
        /// set happen in `okm_core::KeySet`, once.
        pub fn of(keys: Vec<Vec<u8>>) -> Self {
            Self {
                inner: SharedKeySet::new(keys),
            }
        }

        pub fn keys_ref(&self) -> &[Vec<u8>] {
            self.inner.as_slice()
        }

        pub fn intersect_dyn(&self, other: &KeySet) -> KeySet {
            Self {
                inner: self.inner.and(&other.inner),
            }
        }

        pub fn union_dyn(&self, other: &KeySet) -> KeySet {
            Self {
                inner: self.inner.or(&other.inner),
            }
        }

        pub fn difference_dyn(&self, other: &KeySet) -> KeySet {
            Self {
                inner: self.inner.minus(&other.inner),
            }
        }

        /// The rows behind the surviving keys, in key order — one read per key,
        /// all of them inside this call, THROUGH the site that owns them.
        ///
        /// A collection answers the ASSEMBLED document (`DynamicCollection::fetch`:
        /// primary row plus dynamic segment), which is the same call the Steel
        /// binding's `key-fetch!` makes — so the two bindings answer the same key
        /// set identically, and a field a `merge` / reduce left in the segment is
        /// in the answer. A graph answers the entry's value bytes; `None` = the key
        /// is not in the store any more (a normal race on a live store, not a
        /// failure).
        pub fn fetch_dyn(&self, site: &KeySite) -> Result<Vec<KeyRow>, String> {
            let mut rows = Vec::with_capacity(self.inner.len());
            match site {
                KeySite::Collection(table) => {
                    let table = table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for key in self.inner.iter() {
                        let value = table.fetch(key)?.map(KeyRowValue::Document);
                        rows.push((key.clone(), value));
                    }
                }
                KeySite::Graph(store) => {
                    for key in self.inner.iter() {
                        let value = store
                            .get(key)
                            .map_err(|e| e.to_string())?
                            .map(KeyRowValue::Entry);
                        rows.push((key.clone(), value));
                    }
                }
            }
            Ok(rows)
        }
    }

    /// The site behind a key set's `fetch`: a `Graph` or a `Collection` owns the
    /// rows, and either names everything the read needs — a collection carries the
    /// table (schema + both segments), a graph its engine handle.
    ///
    /// An object that only exposes an ENGINE is refused, not read: a bare store
    /// can `get` a key, but it cannot assemble the document at it (that needs the
    /// schema and the dynamic-segment layout), so the answer would be the primary
    /// row and nothing else — a partial document returned as if it were whole.
    fn site_of(source: &Bound<'_, PyAny>) -> PyResult<KeySite> {
        if let Ok(graph) = source.cast::<Graph>() {
            return Ok(graph.borrow().row_site());
        }
        if let Ok(collection) = source.cast::<Collection>() {
            return Ok(collection.borrow().row_site());
        }
        Err(PyTypeError::new_err(
            "fetch takes the SITE the keys came from: a Collection (rows are its \
             assembled documents) or a Graph (rows are the entries' values). An \
             object that only exposes an engine cannot answer: assembling a \
             document needs the collection's schema and dynamic-segment layout, \
             and a store alone has neither",
        ))
    }

    #[pymethods]
    impl KeySet {
        /// A set from a list of entry keys (order and duplicates do not
        /// matter — it is a set).
        #[new]
        #[pyo3(signature = (keys=None))]
        fn new(keys: Option<Vec<Vec<u8>>>) -> Self {
            KeySet::of(keys.unwrap_or_default())
        }

        /// The keys, in ascending byte order.
        fn keys(&self) -> Vec<Vec<u8>> {
            self.inner.as_slice().to_vec()
        }

        fn __len__(&self) -> usize {
            self.inner.len()
        }

        fn __contains__(&self, key: Vec<u8>) -> bool {
            self.inner.contains(&key)
        }

        /// `a & b` — the keys on both sides, once each (okm-query's `and`).
        fn __and__(&self, other: &KeySet) -> KeySet {
            self.intersect_dyn(other)
        }

        /// `a | b` — the keys on either side, once each, in key order.
        fn __or__(&self, other: &KeySet) -> KeySet {
            self.union_dyn(other)
        }

        /// `a - b` — the keys on the left with no match on the right.
        fn __sub__(&self, other: &KeySet) -> KeySet {
            self.difference_dyn(other)
        }

        fn __repr__(&self) -> String {
            format!("KeySet({} key(s))", self.inner.len())
        }

        /// The rows behind this set, in key order: `[{"key": bytes, "value": ...}]`,
        /// where `value` is what the SITE answers at that key:
        ///
        /// - over a `Collection`, the ASSEMBLED DOCUMENT as a dict — the primary
        ///   row plus the dynamic segment, the same thing `Collection.fetch`
        ///   answers for the same key, so a field a `merge` or a reduce left in
        ///   the segment is in the answer;
        /// - over a `Graph`, the entry's value bytes (a graph row IS its entry —
        ///   there is nothing to assemble).
        ///
        /// A key with no row answers `None` — the key surviving the algebra and
        /// then being gone is a normal race on a live store, not a failure. One
        /// call, one read per key: the second step of "set algebra first, fetch
        /// after".
        fn fetch(&self, source: &Bound<'_, PyAny>) -> PyResult<Vec<Py<PyAny>>> {
            let site = site_of(source)?;
            let rows = self.fetch_dyn(&site).map_err(PyValueError::new_err)?;
            Python::attach(|py| {
                rows.iter()
                    .map(|(key, value)| {
                        let dict = pyo3::types::PyDict::new(py);
                        dict.set_item("key", key.clone())?;
                        let value: Py<PyAny> = match value {
                            Some(KeyRowValue::Document(document)) => {
                                map_to_dict(py, document)?.into_any().unbind()
                            }
                            Some(KeyRowValue::Entry(bytes)) => {
                                bytes.clone().into_pyobject(py)?.unbind().into_any()
                            }
                            None => py.None(),
                        };
                        dict.set_item("value", value)?;
                        Ok(dict.into_any().unbind())
                    })
                    .collect()
            })
        }
    }

    fn codec_err(e: okm_value::CodecError) -> PyErr {
        PyValueError::new_err(format!("{e}"))
    }

    /// Assemble a binding declaration (a JSON string of key/document field pairs,
    /// optional layout/ns/indexes) through okm-entry — the single assembler behind
    /// the Python DSL (ADR-0091). Returns the storage entry as JSON text.
    #[pyfunction]
    fn assemble_entry(declaration: &str) -> PyResult<String> {
        okm_entry::assemble_entry_json(declaration).map_err(PyValueError::new_err)
    }

    /// okm — OKM dynamic codec + embedded-mode table for Python.
    #[pymodule]
    fn okm(m: &Bound<'_, PyModule>) -> PyResult<()> {
        m.add_class::<Schema>()?;
        m.add_class::<Store>()?;
        m.add_class::<Collection>()?;
        m.add_class::<Graph>()?;
        m.add_class::<EdgeStream>()?;
        m.add_class::<KeySet>()?;
        m.add_function(pyo3::wrap_pyfunction!(assemble_entry, m)?)?;
        Ok(())
    }
}

/// The python schema-declaration DSL as an embeddable string (ADR-0026
/// §4): hosts (probe's python carrier, aura) inject this module into
/// actor scripts so `@KeyEncode` / `@DocumentEncode` / `@ok_*` resolve
/// and `assemble_module` produces the storage block — one source, every
/// consumer embedding the same module.
pub const OKM_SCHEMA_PY: &str = include_str!("../okm/okm_schema.py");
