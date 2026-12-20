//! DynamicCollection — a runtime-typed table facade over VirtualStorage.
//!
//! The typed `Collection<S, K, R>` binds document/key types at compile time; this
//! facade binds them at runtime through a `CollectionSchema` + declared
//! `AccessMethod`s. Put/get/delete/scan produce and consume the same
//! bytes as the derive (codec shared with the typed path, byte equality
//! locked by the cross tests).
//!
//! Single-writer only (same contract as `Collection`): writes take `&self`,
//! so one owner per table — `_owned` carries a `Cell` marker and keeps this
//! type `!Sync`. The engine arbitrates cross-process exclusion.
//!
//! Capability scope (ADR-0022): subscribe stays excluded; reduce and
//! function/partial indexes are binding-implementable via host-language
//! callables under the deployment-shape contract (embedded: in-process
//! calling discipline; remote: operation payloads carry semantic
//! results, single-writer-per-group).

use crate::storage::VirtualStorage;

use crate::decode::decode_payload;
use crate::model::access_method::{AccessMethod, scan_access_method};
use crate::model::byte_reduce::{BoundReduce, ReduceSpec};
use crate::model::schema::CollectionSchema;
use okm_value::{Dict, Variant};

/// Codec errors surfaced as strings (dynamic callers are host-language
/// bridges — error values, not typed hierarchies).
fn codec<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// A runtime-declared table: schema + access methods + a namespaced
/// slot of storage. `ns` MUST be unique within the store instance —
/// one keyspace, one ns vocabulary. Keeping allocations apart is the
/// deployment's duty (aura reserves the framework bands and allocates
/// booth types above them, ADR-0040), never a runtime check.
pub struct DynamicCollection<S: VirtualStorage> {
    pub(crate) store: S,
    pub(crate) schema: CollectionSchema,
    pub(crate) ns: Vec<u8>,
    pub(crate) indexes: Vec<AccessMethod>,
    pub(crate) reduces: Vec<BoundReduce>,
    /// The compiled route, for a handle that READ its declaration (ADR-0074 §5).
    ///
    /// `None` when the caller declared the table ([`new`]): its declaration also names access
    /// methods and reduce groups, which the store never records (ADR-0076), so the shape is
    /// the caller's. `Some` after [`open`], where the stored bytes are the only declaration
    /// there is — and the plan is compiled from them once, at a constant address a key can be
    /// tested against.
    plan: Option<crate::model::table_plan::TablePlan>,
    /// The table's field-name vocabulary, loaded once per handle and kept
    /// current by PROBES rather than reloads.
    ///
    /// It used to be rebuilt per verb from the engine — twice inside one `merge`
    /// (`dynamic_map` plus the plan) — i.e. a full-vocabulary scan per document
    /// write. The cached form is safe because both doors resolve a miss against
    /// the store: `resolve_names` adopts a name before the planner can allocate
    /// a second id for it, and the decode door probes the id face for an id the
    /// mirror does not name. The allocation WATERMARK is still read per write
    /// (`refresh_cursor`), since a second handle on the same engine allocates
    /// from the same counter.
    ///
    /// A `RefCell` for the same reason the typed `Collection`'s mirror is one:
    /// the verbs take `&self`, and the mirror is per-collection state.
    fields_vocab: std::cell::RefCell<Option<crate::model::plan_fields::VocabMirror>>,
    /// The `Plain` faces compiled once (ADR-0076 §1): their entries are a walk over the key and
    /// the payload bytes the write already built, not a name lookup per field per entry.
    ///
    /// `Err` carries the refusal: a `Plain` face naming a field the schema does not declare, or
    /// ordering a variable-width field before the last. The declaration is validated when it
    /// arrives ([`declare_index`]), so a handle from [`new`] can only hold this error if the
    /// caller assembled the access-method list itself — the first write then answers with it,
    /// which is where the same declaration was refused before.
    entry_layout: Result<crate::model::entry_layout::EntryLayout, String>,
    /// One buffer per handle, reused by every write: the walk appends key and value bytes here
    /// and the plan copies spans out of it, so a warm write's entries allocate nothing.
    entries: std::cell::RefCell<crate::model::entries::Entries>,
    /// Single-writer by construction, not by convention: `!Sync`, so a
    /// `&DynamicCollection` cannot be handed to a second thread while a
    /// read-modify-write is in flight (the typed `Collection` gets the same
    /// property from its `Cell` epoch counter).
    _owned: std::marker::PhantomData<std::cell::Cell<()>>,
}

/// The replay seam (ADR-0056 §5): core owns the mechanism, this type is the target it
/// cannot name. Every method is a delegation — the trait exists for the dependency
/// direction, not for behaviour.
///
/// Gated on the feature that carries the replay module itself, not on the
/// `replay` feature the dynamic form used to have: the gate travelled with its
/// subject, and the old name no longer exists here.
#[cfg(feature = "schema-serde")]
impl<S: VirtualStorage> crate::changelog::replay::ReplayTarget for DynamicCollection<S> {
    type Store = S;

    fn store(&self) -> &S {
        DynamicCollection::store(self)
    }

    fn name(&self) -> &str {
        &self.schema().name
    }

    fn put(&self, pkey: &[u8], row: &Dict) -> Result<(), String> {
        DynamicCollection::put(self, pkey, row)
    }

    fn purge(&self, pkey: &[u8]) -> Result<bool, String> {
        DynamicCollection::purge(self, pkey)
    }

    fn fetch(&self, pkey: &[u8]) -> Result<Option<Dict>, String> {
        DynamicCollection::fetch(self, pkey)
    }

    fn document_keys(&self) -> Result<Vec<Vec<u8>>, String> {
        DynamicCollection::scan_document_keys(self)
    }
}

impl<S: VirtualStorage> DynamicCollection<S> {
    /// Declare a dynamic table. `ns` is the 2-byte BE namespace segment
    /// (the table's own allocation; access methods share it, slot bytes
    /// discriminate within). Slots on the access methods are caller-
    /// allocated (1-based, unique per table) — mirroring declaration
    /// order in the typed path.
    ///
    /// No I/O: this is the declaration, and the meta row is written by the first
    /// `ensure_layout`. [`open`] is the other side — a handle for a table the store
    /// already describes, which carries no access methods because the store never
    /// records them (ADR-0076).
    pub fn new(store: S, ns: u16, schema: CollectionSchema, indexes: Vec<AccessMethod>) -> Self {
        Self::with_reduces(store, ns, schema, indexes, Vec::new())
    }

    /// Declare a dynamic table with reduce groups (ADR-0022). Slots on
    /// the reduces are caller-allocated (unique per table, mirroring the
    /// derive's declaration-order rule in the reduce segment).
    pub fn with_reduces(
        store: S,
        ns: u16,
        schema: CollectionSchema,
        indexes: Vec<AccessMethod>,
        reduces: Vec<ReduceSpec>,
    ) -> Self {
        let slots: Vec<u16> = indexes.iter().map(|i| i.slot).collect();
        debug_assert!(
            slots.iter().all(|s| *s > 0) && {
                let mut sorted = slots.clone();
                sorted.sort_unstable();
                sorted.dedup();
                sorted.len() == slots.len()
            },
            "access method slots must be unique and 1-based"
        );
        let rslots: Vec<u16> = reduces.iter().map(|r| r.slot).collect();
        debug_assert!(
            rslots.iter().all(|s| *s > 0) && {
                let mut sorted = rslots.clone();
                sorted.sort_unstable();
                sorted.dedup();
                sorted.len() == rslots.len()
            },
            "reduce slots must be unique and 1-based"
        );
        let entry_layout = Self::compile_entries(&schema, &indexes);
        // The ADDRESS, not the plain ns: the schema carries the generation it was compiled
        // from, and the high bit of the first byte is that generation (ADR-0075 §2).
        let address = crate::model::table_plan::address_for(&schema, ns);
        Self {
            store,
            schema,
            ns: address,
            indexes,
            reduces: reduces.into_iter().map(BoundReduce::new).collect(),
            fields_vocab: std::cell::RefCell::new(None),
            entry_layout,
            entries: std::cell::RefCell::new(crate::model::entries::Entries::new()),
            plan: None,
            _owned: std::marker::PhantomData,
        }
    }

    /// Open a table the store already describes (ADR-0074 §5).
    ///
    /// The declaration comes from the table's meta row — the same bytes `Collection::open`
    /// verifies — so a reader that knows only the ns sees the view a writer assembled: the
    /// ordered field lists ARE the position plan (a field is found by index, not by name per
    /// record), and the route is compiled once here from those bytes.
    ///
    /// What the row does not carry, and therefore what a handle from `open` does not have, is
    /// the caller's access methods and reduce groups: the store never records them (ADR-0076).
    /// Reading and writing rows by key needs neither; a caller that wants probes assembles
    /// with [`new`] and the [`schema`] it reads here.
    ///
    /// The compile leaks the two-byte header by design ([`TablePlan`] is `'static`), so a handle
    /// is opened once and kept — that is the shape of a declared table, not of a request.
    ///
    /// Errors are strings, like every verb on this type: dynamic callers are host-language
    /// bridges, and the two refusals name what to do — no row (nothing described this table,
    /// attach it first) or a row that describes another ns (the pair disagrees, ADR-0017 §4).
    pub fn open(store: S, ns: u16) -> Result<Self, String> {
        // Which generation the store is on, from ONE pass over the table's two addresses
        // (ADR-0075 §3) — a reader with no compiled declaration has no version to assume, so
        // the store's own records decide, and the newer number is the live one.
        let (version, header, row) = crate::model::meta::current(&store, &ns.to_be_bytes(), 0)
            .map_err(codec)?
            .ok_or_else(|| {
                format!(
                    "ns {ns}: the store has no meta row for this table, so there is no \
                         declaration to open — attach it first (ADR-0074)"
                )
            })?;
        let _ = version;
        let stored = row.get(crate::model::meta::SCHEMA).ok_or_else(|| {
            format!("ns {ns}: the meta row names no schema, so there is nothing to open")
        })?;
        let schema = CollectionSchema::decode(stored);
        // The row sits at an address; the schema names one. Compare the TABLES (ADR-0075 §2):
        // a row that describes another ns is a disagreement, whichever range it sits in.
        let agrees = schema.ns_prefix.len() == header.len()
            && schema.ns_prefix[header.len() - 2] & 0x7F == header[header.len() - 2] & 0x7F
            && schema.ns_prefix[header.len() - 1] == header[header.len() - 1];
        if !agrees {
            // Name the TABLE it describes: the first byte's high bit is the generation
            // (ADR-0075 §2), and "which table is this row about" is an identity question.
            let found: String = schema
                .ns_prefix
                .iter()
                .enumerate()
                .map(|(i, b)| {
                    if i == 0 {
                        format!("{:02x}", b & 0x7F)
                    } else {
                        format!("{b:02x}")
                    }
                })
                .collect();
            return Err(format!(
                "ns {ns}: the row describes ns {found}, so the pair disagrees — the ns was \
                 not read from where the declaration says it is (ADR-0017 §4)"
            ));
        }
        let plan = crate::model::table_plan::TablePlan::compile(&schema);
        // A handle from `open` carries no access methods (the store never records them), so its
        // entry layout has no faces and the walk produces nothing: rows are read and written by
        // key here, and a caller that wants entries assembles with `new`.
        let entry_layout = crate::model::entry_layout::EntryLayout::compile(&schema, &[])
            .map_err(|unsupported| unsupported.to_string());
        Ok(Self {
            store,
            schema,
            ns: header,
            indexes: Vec::new(),
            reduces: Vec::new(),
            fields_vocab: std::cell::RefCell::new(None),
            entry_layout,
            entries: std::cell::RefCell::new(crate::model::entries::Entries::new()),
            plan: Some(plan),
            _owned: std::marker::PhantomData,
        })
    }

    /// The compiled route, when this handle read its declaration ([`open`]).
    ///
    /// `None` for a handle assembled with [`new`]: that handle carries the caller's access
    /// methods, and the caller knows the shape it declared.
    pub fn plan(&self) -> Option<&crate::model::table_plan::TablePlan> {
        self.plan.as_ref()
    }

    pub fn schema(&self) -> &CollectionSchema {
        &self.schema
    }

    /// Direct store access (tests, maintenance sweeps).
    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn indexes(&self) -> &[AccessMethod] {
        &self.indexes
    }

    /// The table's meta entry (fixed face 0x1F, ADR-0043) — the SAME row the
    /// typed `Collection` stamps, addressed by this table's ns. `None` = the
    /// store was never stamped; an engine failure surfaces as its message (this
    /// crate answers dynamic callers, which carry no typed error hierarchy).
    pub fn meta(&self) -> Result<Option<crate::TableMeta>, String> {
        crate::meta::read(&self.store, &self.ns).map_err(codec)
    }

    /// First-touch verb (ADR-0043) on the dynamic side: record this declaration's
    /// layout generation and faces on a fresh store; on an existing row, refuse a row
    /// that is not of this generation and otherwise answer the row as it is.
    ///
    /// The number compared is the SCHEMA's (`CollectionSchema::layout_version`, the
    /// typed declaration's `LAYOUT_VERSION`): a layout change is a cutover, so a store
    /// stamped with another number is refused here instead of being decoded row by
    /// row under a schema that never wrote it — and so is a row that records no
    /// number at all (`LayoutUnstamped`), because a row this build did not stamp is
    /// not a store of this layout. Only an absent row is exempt: nothing exists to
    /// disagree with, and this verb seeds it.
    ///
    /// One point read when stamped, one point write when not: call it where the host
    /// attaches to a store, never on the write path.
    pub fn ensure_layout(&self) -> Result<crate::TableMeta, String> {
        // An exported schema carries the compile-time fingerprint, and that value is
        // authoritative — it is the number a Rust build will compare against.
        //
        // A hand-built schema names no faces, and this used to leave the store
        // unstamped (`FaceStatus::Unknown` forever). That exempted exactly the path
        // that drifts most easily: the host declares its access methods at runtime,
        // no compiler answers for them. The methods ARE the declaration here, so
        // they are what gets hashed (ADR-0048).
        let faces = self.computed_faces();
        let mut meta =
            crate::meta::ensure_layout(&self.store, &self.ns, self.schema.layout_version, faces)
                .map_err(codec)?;

        // ADR-0029: a path index's SLOT is its identity — the entry key carries no
        // path — so a reader who is not the declarer sees `0x4001` and nothing else.
        // The declaration is recorded beside the stamp, one name per path face
        // (`path:0x4001` → the canonical text), which is what makes a slot
        // answerable once the declaring process is gone. Drift detection stays the
        // fingerprint's job; this record is for the reader.
        let mut changed = false;

        // The store-side half of the ns claim (the compile-time half is a name per ns,
        // and only inside one module -- a derive cannot see the next module over). Two
        // tables in one ns share this row, so the second name to arrive is a conflict
        // rather than a second tenant that silently writes over the same faces.
        if !self.schema.name.is_empty() {
            match meta.table_name() {
                Some(existing) if existing != self.schema.name => {
                    // Decimal, because that is what the declaration writes
                    // (`#[ok_ns(92)]`); the typed side's error says the same number.
                    // The identity: a message about a name names a table, and the address's
                    // high bit is the layout generation (ADR-0075 §2).
                    let ns = self.identity_ns();
                    return Err(format!(
                        "ns {ns} is already claimed by table `{existing}`; this declaration is `{}`. \
                         One namespace is one table: give the second table its own ns",
                        self.schema.name
                    ));
                }
                Some(_) => {}
                None => {
                    meta.set(crate::meta::TABLE, self.schema.name.as_bytes().to_vec());
                    changed = true;
                }
            }
        }

        // The declaration itself, in the same bytes the typed path writes (ADR-0074 §2): one
        // format, two modes — a dynamic table's store is as self-describing as a derived one's.
        // This is NOT the name claim's business. A declaration with no `#[ok_name]` claims no
        // name and still has to answer `open`, which reads this value and nothing else; gating
        // the write on the name left exactly those stores unable to describe themselves, and
        // the export path (a schema built at runtime from a Rust declaration's JSON) is the
        // path that has no name most often.
        //
        // The two answers are the typed attach's (ADR-0074 §4): a different SHAPE is a
        // mismatch and names the difference; a different DESCRIPTION of the same shape is
        // ADR-0048's repairable drift — the row is updated, the `faces` stamp stays what
        // `ensure_layout` first recorded, and `faces_status` is what reports the drift.
        let declared = self.schema.encode();
        match meta.get(crate::meta::SCHEMA) {
            Some(stored) if stored == declared.as_slice() => {}
            Some(stored) => {
                let stored = crate::model::schema::CollectionSchema::decode(stored);
                if let Some(what) = crate::model::schema::shape_difference(&stored, &self.schema) {
                    return Err(format!(
                        "ns {}: the store's schema and this declaration disagree — {what}",
                        self.identity_ns()
                    ));
                }
                meta.set(crate::meta::SCHEMA, declared);
                changed = true;
            }
            None => {
                meta.set(crate::meta::SCHEMA, declared);
                changed = true;
            }
        }

        for method in &self.indexes {
            if !matches!(
                method.kind,
                crate::model::access_method::AccessMethodKind::Path { .. }
            ) {
                continue;
            }
            let (_, text) = method.face_spec();
            let name = format!("path:0x{:04X}", method.slot);
            if meta.get(&name) != Some(text.as_bytes()) {
                meta.set(&name, text.into_bytes());
                changed = true;
            }
        }
        if changed {
            crate::meta::write(&self.store, &self.ns, &meta).map_err(codec)?;
        }
        Ok(meta)
    }

    /// The table's identity in its address: the ns with the layout generation's bit masked
    /// off (ADR-0075 §2). A message about a table names a table, and a table is named by its
    /// identity — the high bit says which generation stamped the row, which is not something
    /// a reader acts on.
    fn identity_ns(&self) -> u16 {
        match self.ns.as_slice() {
            [hi, lo] => u16::from_be_bytes([*hi, *lo]) & crate::model::document::IDENTITY_MASK,
            _ => 0,
        }
    }

    /// The path faces this table's store declares, read from its own record:
    /// `slot → canonical text` (`0x4001 → /f:note -> Str`).
    ///
    /// A reader that did not declare the methods (another process, another language,
    /// an operator with a shell) learns what each path slot means without the
    /// declaring host — the slot is the face's identity, and nothing else in the key
    /// space names it. An empty answer means no path index was ever RECORDED, not
    /// that the table has none: a table declared before this record existed answers
    /// the same way, which is why `faces_status` is the drift check and this is not.
    pub fn path_registry(&self) -> Result<std::collections::BTreeMap<u16, String>, String> {
        let Some(meta) = crate::meta::read(&self.store, &self.ns).map_err(codec)? else {
            return Ok(std::collections::BTreeMap::new());
        };
        let mut out = std::collections::BTreeMap::new();
        for (name, value) in meta.iter() {
            let Some(hex) = name.strip_prefix("path:0x") else {
                continue;
            };
            let Ok(slot) = u16::from_str_radix(hex, 16) else {
                continue;
            };
            out.insert(slot, String::from_utf8_lossy(value).into_owned());
        }
        Ok(out)
    }

    /// The fingerprint of the faces this table declares at runtime (ADR-0048).
    ///
    /// The runtime methods are the declaration: they are what the write path
    /// maintains, and a host changes them without any compiler noticing. But their
    /// NAMES do not exist — `#[ok_index(name)]` belongs to the derive — so a name is
    /// borrowed from the exported schema when it has that slot, and synthesized from
    /// the kind otherwise (`plain` / `partial` / `func` / `path(<components>)`).
    ///
    /// That borrowing is what makes the two modes agree: a dynamic table built from
    /// an export and passing methods that mirror it reproduces the compiled number
    /// exactly, so a store crosses between them without a false `Stale`. A method the
    /// export does not describe (a host-declared index) can only be synthesized, and
    /// then the two modes legitimately disagree — the fingerprint says which
    /// declaration built the store, not whether the bytes happen to line up.
    ///
    /// What it cannot see: a `Func` / `Partial` CALLABLE is a boxed closure, so two
    /// different derives at one slot produce the same number. No fingerprint can
    /// hash a function body.
    fn computed_faces(&self) -> [u8; crate::FINGERPRINT_LEN] {
        let mut methods: Vec<&AccessMethod> = self.indexes.iter().collect();
        methods.sort_by_key(|m| m.slot);

        // Borrowed views have to outlive the spec list, hence the parallel vectors.
        let fields: Vec<Vec<&str>> = methods
            .iter()
            .map(|m| m.fields.iter().map(String::as_str).collect())
            .collect();
        let includes: Vec<Vec<&str>> = methods
            .iter()
            .map(|m| m.includes.iter().map(String::as_str).collect())
            .collect();
        let synthesized: Vec<(&'static str, String)> = methods
            .iter()
            .map(
                |m| match self.schema.indexes.iter().find(|i| i.slot == m.slot) {
                    // The export names this slot: use its identifiers so the number
                    // matches the compiled one.
                    Some(_) => ("exported", String::new()),
                    None => m.face_spec(),
                },
            )
            .collect();
        let exported: Vec<Option<&crate::schema::IndexSchema>> = methods
            .iter()
            .map(|m| self.schema.indexes.iter().find(|i| i.slot == m.slot))
            .collect();

        let specs: Vec<crate::FaceSpec<'_>> = (0..methods.len())
            .map(|i| crate::FaceSpec {
                name: match exported[i] {
                    Some(e) => e.name.as_str(),
                    None => synthesized[i].0,
                },
                slot: methods[i].slot,
                fields: &fields[i],
                includes: &includes[i],
                func: match exported[i] {
                    Some(e) => e.func.as_str(),
                    None => synthesized[i].1.as_str(),
                },
                deprecated: exported[i].is_some_and(|e| e.deprecated),
            })
            .collect();
        crate::fingerprint_specs(&specs)
    }

    /// Whether the store's faces were built for THIS declaration (ADR-0048), the
    /// dynamic twin of the typed status verb: `Match`, `Stale { stored, current }`
    /// (the table was declared with another set of access methods) or `Unknown`
    /// (no stamp was ever recorded).
    pub fn faces_status(&self) -> Result<crate::FaceStatus, String> {
        let current = self.computed_faces();
        Ok(
            match crate::meta::read(&self.store, &self.ns).map_err(codec)? {
                Some(meta) => meta.face_status(current),
                None => crate::FaceStatus::Unknown { current },
            },
        )
    }

    /// Rebuild every face this table declares, then stamp the fingerprint — the
    /// dynamic twin of [`crate::Collection::rebuild_faces`] (ADR-0048).
    ///
    /// Same two phases for the same reason: an entry's key encodes the value it
    /// indexes, so the faces are swept first (a changed value left its entry at a
    /// key no document produces any more) and then re-derived from the documents.
    /// `chunk` bounds ops per commit, so a large table costs one chunk of memory.
    ///
    /// Both entry families are re-derived per document: the access methods
    /// (`index_entries` — plain, partial and func) and the path indexes
    /// (`path_index_entries`). Documents are walked through the two slots a
    /// document occupies, so a segment-only document (a `merge` naming no declared
    /// field) is rebuilt too — unlike the typed verb, which has no row to start
    /// from.
    ///
    /// A reader running DURING the rebuild sees a half-built face; the stamp is
    /// written last, so an interrupted run leaves the store answering `Stale`.
    ///
    /// `RebuildReport::documents` counts VISITS, not documents: a row-bearing
    /// document with a dynamic segment is walked on both slots (the row pass derives
    /// the access methods, the segment pass derives the path entries), so it is
    /// counted twice. The typed verb, which has only one slot to walk, counts rows.
    pub fn rebuild_faces(&self, chunk: usize) -> Result<crate::RebuildReport, String> {
        use crate::engine::storage::{Batch, prefix_end};

        let chunk = chunk.max(1);
        let ns = self.ns.clone();
        let mut report = crate::RebuildReport::default();

        // Phase 1 — sweep every declared method's slot.
        let mut batch = Batch::default();
        for method in &self.indexes {
            let mut prefix = ns.clone();
            crate::write_slot(&mut prefix, method.slot);
            let end = prefix_end(&prefix);
            for item in self.store.scan_range(&prefix, end.as_deref()) {
                let (key, _) = item.map_err(codec)?;
                batch.del(&key);
                report.entries_deleted += 1;
                if batch.ops.len() >= chunk {
                    self.store
                        .commit_batch(&std::mem::take(&mut batch))
                        .map_err(codec)?;
                    report.chunks += 1;
                }
            }
            report.faces_swept += 1;
        }
        if !batch.ops.is_empty() {
            self.store
                .commit_batch(&std::mem::take(&mut batch))
                .map_err(codec)?;
            report.chunks += 1;
        }

        // Phase 2 — derive from the documents, one slot's worth at a time. A
        // document is the PAIR of slots (ADR-0035), so both are walked; a document
        // that has both is visited twice and writes the same entries twice, which
        // is cheaper than a merge by key.
        //
        // Whether the DECODED document is needed at all is a property of the
        // declaration, not of the row: a `Plain` face is answered by the payload bytes
        // alone, while a callable reads declared names back out of the map and a path
        // face reads the dynamic segment. A table that declares nothing else therefore
        // rebuilds without `fetch` — which is two point reads (`stored_document` and
        // `dynamic_map`) and two decodes per row that the walk never asked for.
        let needs_document = self.indexes.iter().any(|m| {
            !matches!(
                &m.kind,
                crate::model::access_method::AccessMethodKind::Plain
            )
        });
        // TODO: with no `Path` face declared, the segment pass below scans a range whose
        // every hit it ignores — `path_index_entries` answers nothing there and the visit
        // only moves `RebuildReport::documents`. Skipping the pass would halve that count
        // for such a table, and the field's contract is "visits", so it waits for a caller
        // that reads the number. Not urgent: a rebuild is not a hot path, and the extra
        // pass is one ordered scan of the segment slot with no decode and no `fetch`.
        for slot in [crate::index::PRIMARY_SLOT, crate::index::DYNAMIC_SLOT] {
            let mut prefix = ns.clone();
            crate::write_slot(&mut prefix, slot);
            let end = prefix_end(&prefix);
            for item in self.store.scan_range(&prefix, end.as_deref()) {
                let (key, value) = item.map_err(codec)?;
                let pkey = &key[prefix.len()..];
                let document = if needs_document {
                    match self.fetch(pkey)? {
                        Some(document) => Some(document),
                        None => continue,
                    }
                } else {
                    None
                };
                // The access methods address the PAYLOAD declaration, so they are
                // derived on the row slot only: a segment-only document has no row to
                // index, and a `Func` callable asking for a declared field there would
                // see a map that never had one — the write path does not call it in
                // that case either. A path index addresses the SEGMENT, so it is
                // derived on both slots (same bytes for a row-bearing document, which
                // is why the double derivation is harmless).
                let mut entries = self.entries();
                entries.clear();
                if slot == crate::index::PRIMARY_SLOT {
                    // The row slot's VALUE IS the payload the row was written with, so the
                    // compiled walk starts from the bytes the scan just handed us — no
                    // re-encode, no name lookup, and one producer for the write path and the
                    // repair (`index_entries` over the same two faces costs 187.7 ns, the
                    // walk 27.1). `produce` rather than `produce_encoded`: these bytes did
                    // not come from this declaration's encoder, so the cold tags the walk
                    // reads are checked before the first entry is appended.
                    self.entry_layout()?
                        .produce(&ns, pkey, &value, &mut entries)
                        .map_err(|m| m.to_string())?;
                    // The faces the walk cannot produce keep their runtime producer, exactly
                    // as on the write path — one producer per face, both paths. They read the
                    // document, so they are the ones `needs_document` exists for.
                    if let Some(document) = &document {
                        for (ek, ev) in crate::model::access_method::callable_entries(
                            &self.schema,
                            &ns,
                            &self.indexes,
                            pkey,
                            document,
                        )? {
                            entries.extend_pair(&ek, &ev);
                        }
                    }
                }
                if let Some(document) = &document {
                    for (ek, ev) in crate::model::access_method::path_index_entries(
                        &self.schema,
                        &ns,
                        &self.indexes,
                        pkey,
                        document,
                    )? {
                        entries.extend_pair(&ek, &ev);
                    }
                }
                for (ek, ev) in entries.iter() {
                    batch.put_bytes(ek, ev);
                    report.entries_written += 1;
                }
                report.documents += 1;
                if batch.ops.len() >= chunk {
                    self.store
                        .commit_batch(&std::mem::take(&mut batch))
                        .map_err(codec)?;
                    report.chunks += 1;
                }
            }
        }
        if !batch.ops.is_empty() {
            self.store
                .commit_batch(&std::mem::take(&mut batch))
                .map_err(codec)?;
            report.chunks += 1;
        }

        // Phase 3 — the stamp, the last write, exactly as the typed verb does it.
        let faces = self.computed_faces();
        crate::meta::stamp_layout(&self.store, &ns, self.schema.layout_version, faces)
            .map_err(codec)?;
        Ok(report)
    }

    /// Record one caller-owned name in the meta row, creating it when the store has
    /// none. `version` belongs to the runtime: this verb re-stamps it with the
    /// schema's own number after applying the caller's name, and refuses
    /// (`LayoutMismatch`) rather than relabel a row already stamped with a layout
    /// this schema does not speak — a row with no `version` at all is refused the
    /// same way (`LayoutUnstamped`), since it is not an older store but one this
    /// build did not stamp. `faces` belongs to the stamp verbs.
    pub fn set_meta(&self, name: &str, value: Vec<u8>) -> Result<crate::TableMeta, String> {
        let mut meta = match self.meta()? {
            Some(meta) => {
                crate::meta::check_layout(&meta, self.schema.layout_version).map_err(codec)?;
                meta
            }
            None => crate::TableMeta::new(),
        };
        meta.set(name, value);
        meta.set(crate::meta::VERSION, vec![self.schema.layout_version]);
        crate::meta::write(&self.store, &self.ns, &meta).map_err(codec)?;
        Ok(meta)
    }

    /// Declare an access method at runtime (binding-time registration,
    /// ADR-0022: the host language registers its callables after the
    /// table exists). The slot must be unique and non-zero — a collision
    /// is a caller bug surfaced as an error, not silently merged.
    pub fn declare_index(&mut self, index: AccessMethod) -> Result<(), String> {
        if index.slot == 0 || self.indexes.iter().any(|i| i.slot == index.slot) {
            return Err(format!(
                "access method slot {} must be unique and non-zero",
                index.slot
            ));
        }
        // The declaration's own refusals, answered here instead of on the first write: a key
        // field in `fields`/`includes`, or a variable-width field with fields after it.
        index.validate(&self.schema)?;
        self.indexes.push(index);
        // A `Plain` face is compiled the moment it is declared, so a name the schema does not
        // carry — or a variable-width field that is not last — is refused HERE rather than on the
        // first write. A refused declaration leaves the list as it was.
        match Self::compile_entries(&self.schema, &self.indexes) {
            Ok(layout) => {
                self.entry_layout = Ok(layout);
                Ok(())
            }
            Err(why) => {
                self.indexes.pop();
                Err(why)
            }
        }
    }

    /// The `Plain` faces compiled once, as the write path walks them (ADR-0076 §1).
    ///
    /// The callable forms are deliberately NOT compiled: a `Func` segment IS its callable's
    /// result and a `Partial` face's admission is a predicate over the document — neither is in
    /// the declaration bytes — while a `Path` segment resolves out of the dynamic segment, which
    /// the payload does not carry. Those keep their runtime producers
    /// ([`access_method::callable_entries`](crate::model::access_method::callable_entries),
    /// `path_index_entries`); one producer per face.
    ///
    /// `Err` is the compile's refusal verbatim, so the caller sees the same sentence on the
    /// declaration that a write used to answer with.
    fn compile_entries(
        schema: &CollectionSchema,
        indexes: &[AccessMethod],
    ) -> Result<crate::model::entry_layout::EntryLayout, String> {
        use crate::model::access_method::AccessMethodKind;
        use crate::model::entry_layout::{EntryLayout, FaceDecl};

        let plain: Vec<&AccessMethod> = indexes
            .iter()
            .filter(|i| matches!(&i.kind, AccessMethodKind::Plain))
            .collect();
        // The compiler reads `&[&str]`, the runtime declaration holds `Vec<String>`: one borrow
        // level flattened for the call. Nothing outlives it — `compile` copies what it needs.
        let fields: Vec<Vec<&str>> = plain
            .iter()
            .map(|i| i.fields.iter().map(String::as_str).collect())
            .collect();
        let includes: Vec<Vec<&str>> = plain
            .iter()
            .map(|i| i.includes.iter().map(String::as_str).collect())
            .collect();
        let names: Vec<String> = plain
            .iter()
            .map(|i| format!("slot {:#06x}", i.slot))
            .collect();
        let faces: Vec<FaceDecl<'_>> = plain
            .iter()
            .enumerate()
            .map(|(n, i)| FaceDecl {
                name: &names[n],
                slot: i.slot,
                fields: &fields[n],
                includes: &includes[n],
                // A dynamic access method always indexes the FULL key (prefix truncation is the
                // Rust-side `key(...)` refinement), and it never reads the key for its segment.
                key_prefix: &[],
                lead: false,
                func: false,
                partial: false,
            })
            .collect();
        EntryLayout::compile(schema, &faces).map_err(|unsupported| unsupported.to_string())
    }

    /// The compiled faces, or the refusal the declaration earned.
    pub(crate) fn entry_layout(&self) -> Result<&crate::model::entry_layout::EntryLayout, String> {
        self.entry_layout.as_ref().map_err(Clone::clone)
    }

    /// The write's entry buffer: one per handle, empty on arrival (ADR-0076 §1).
    pub(crate) fn entries(&self) -> std::cell::RefMut<'_, crate::model::entries::Entries> {
        self.entries.borrow_mut()
    }

    /// Declare a reduce group at runtime (binding-time registration).
    /// Slot rule mirrors `declare_index`.
    pub fn declare_reduce(
        &mut self,
        spec: crate::model::byte_reduce::ReduceSpec,
    ) -> Result<(), String> {
        if spec.slot == 0 || self.reduces.iter().any(|r| r.spec.slot == spec.slot) {
            return Err(format!(
                "reduce slot {} must be unique and non-zero",
                spec.slot
            ));
        }
        self.reduces
            .push(crate::model::byte_reduce::BoundReduce::new(spec));
        Ok(())
    }

    /// A reduce group's entry key for a group-field value map (read-side
    /// probe: the caller names the GROUP fields, same rule as the
    /// Rust-side `reduce_get` probe).
    pub fn reduce_entry_key(&self, _ns: u16, group_values: &Dict) -> Result<Vec<u8>, String> {
        // The first registered reduce owns this probe shape (single-reduce
        // tables; multi-reduce probes go through BoundReduce directly).
        let reduce = self
            .reduces
            .first()
            .ok_or_else(|| "no reduce registered".to_string())?;
        // Read probe: the caller's map supplies the group-field values;
        // it rides both the key and document slots so a group name from
        // EITHER source resolves (the values are the caller's).
        reduce.entry_key(&self.schema, &self.ns, group_values, group_values)
    }

    pub(crate) fn primary_key(&self, pkey: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(3 + self.schema.key_len);
        buf.extend_from_slice(&self.ns);
        crate::write_slot(&mut buf, crate::index::PRIMARY_SLOT);
        buf.extend_from_slice(pkey);
        buf
    }

    /// The static segment takes declared names only — the row plan's
    /// invariant (`plan_put`). A map is the schema's stand-in for the struct
    /// here, so a name the schema does not declare is a caller bug rather than
    /// a value silently dropped on the floor. The whole-document verbs split by
    /// declaration before they get here, so this fires only on a direct
    /// `plan_put`; dynamic names belong to `merge` / `replace`.
    pub(crate) fn check_declared(&self, document: &Dict) -> Result<(), String> {
        for name in document.keys() {
            if !self.is_declared(name) {
                return Err(format!(
                    "the static segment takes declared names: `{name}` is not a \
                     declared field of this table — merge / replace write the segment"
                ));
            }
        }
        Ok(())
    }

    /// The stored document at `pkey`, decoded (None = absent): the row half
    /// of `fetch`, and the state every write verb reads before planning.
    fn stored_document(&self, pkey: &[u8]) -> Result<Option<Dict>, String> {
        if pkey.len() != self.schema.key_len {
            return Err(format!(
                "key width mismatch: got {}, schema declares {}",
                pkey.len(),
                self.schema.key_len
            ));
        }
        let Some(payload) = self
            .store
            .get(&self.primary_key(pkey))
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let mut values = decode_payload(&self.schema, &payload).map_err(codec)?;
        crate::decode::resolve_vocab_labels(&self.schema, &self.store, &self.ns, &mut values)?;
        Ok(Some(values))
    }

    /// Replay a plan's ops against the local engine as ONE commit (the
    /// embedded execution arm). A native batch backend (fjall, redb, slatedb)
    /// executes the list as a single WAL unit; the trait's default replays the
    /// ops in order inside one call. Either way the document write, its faces,
    /// the reduce ledger and the dynamic-segment entry land together — the same
    /// one-commit rule the typed `Collection` keeps (ADR-0035 rule 6).
    fn replay(&self, batch: &crate::Batch) -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        // The engine's refusal travels out as the write verb's `Err` — the same
        // `String` channel every other dynamic verb answers on, carrying the
        // engine's own text rather than a generic message.
        self.store
            .commit_batch(batch)
            .map_err(|e| format!("dynamic write failed: {e}"))
    }

    /// Access-method scan (leftmost prefix over the indexed fields,
    /// caller-encoded): returns the matching documents' primary keys, decoded.
    /// THE routing primitive — an event resolves its targets here.
    pub fn scan(&self, index_slot: u16, encoded_prefix: &[u8]) -> Result<Vec<Dict>, String> {
        let index = self
            .indexes
            .iter()
            .find(|i| i.slot == index_slot)
            .ok_or_else(|| format!("no access method with slot {index_slot}"))?;
        scan_access_method(&self.store, &self.schema, &self.ns, index, encoded_prefix)
    }

    /// Access-method scan answering the RAW ENTRY KEYS of one declared face —
    /// [`scan`](Self::scan)'s range and prefix rule, stopping before the key
    /// decode.
    ///
    /// An entry key is `[ns][slot][indexed field values][pkey]`: the face
    /// prefix, the declared fields' encodings, then the document's identity
    /// tail. It is not a document key — `scan_document_keys` answers pkeys,
    /// and no field bytes of the face appear in one — so this is the
    /// INDEX-SIDE key producer: build a key set from one face, narrow it
    /// against another producer, and pay a decode only for the survivors.
    /// Same face lookup and same error strings as [`scan`](Self::scan); a
    /// declared face with a prefix nothing matches is an empty answer, not an
    /// error (an unknown slot still names no face and stays the loud one).
    pub fn scan_access_method_keys(
        &self,
        index_slot: u16,
        encoded_prefix: &[u8],
    ) -> Result<Vec<Vec<u8>>, String> {
        let index = self
            .indexes
            .iter()
            .find(|i| i.slot == index_slot)
            .ok_or_else(|| format!("no access method with slot {index_slot}"))?;
        crate::model::access_method::scan_access_method_keys(
            &self.store,
            &self.schema,
            &self.ns,
            index,
            encoded_prefix,
        )
    }

    /// Every document's KEY (the pkey bytes), in key order: the rows (slot 0)
    /// merged with the segments that have NO row (slot 1) — the dynamic face's
    /// twin of `crate::Collection::scan_document_keys`.
    ///
    /// A document is the pair of slots (ADR-0035), so a `merge` / `replace` that
    /// carried no declared name left a document a primary scan cannot see. Two
    /// prefix scans plus an in-memory merge, no point read; materializing is
    /// [`fetch`](Self::fetch)'s job.
    pub fn scan_document_keys(&self) -> Result<Vec<Vec<u8>>, String> {
        let mut rows = self.ns.clone();
        crate::write_slot(&mut rows, crate::index::PRIMARY_SLOT);
        let mut segs = self.ns.clone();
        crate::write_slot(&mut segs, crate::index::DYNAMIC_SLOT);
        let rows = self.store.scan_suffix(&rows).map_err(|e| e.to_string())?;
        let segs = self.store.scan_suffix(&segs).map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(rows.len() + segs.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < rows.len() || j < segs.len() {
            let take_row = match (rows.get(i), segs.get(j)) {
                (Some(r), Some(s)) => r <= s,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if take_row {
                if segs.get(j) == rows.get(i) {
                    j += 1; // a row and its segment are ONE document
                }
                out.push(rows[i].clone());
                i += 1;
            } else {
                out.push(segs[j].clone());
                j += 1;
            }
        }
        Ok(out)
    }

    /// Equality scan over one access method (same routing primitive as
    /// [`scan`](Self::scan)): only documents whose field segment is exactly
    /// the probe — the probe must name every field of the data segment.
    pub fn scan_exact(&self, index_slot: u16, encoded_prefix: &[u8]) -> Result<Vec<Dict>, String> {
        let index = self
            .indexes
            .iter()
            .find(|i| i.slot == index_slot)
            .ok_or_else(|| format!("no access method with slot {index_slot}"))?;
        crate::model::access_method::scan_access_method_exact(
            &self.store,
            &self.schema,
            &self.ns,
            index,
            encoded_prefix,
        )
    }

    /// Covered scan over one access method: same range as [`scan`](Self::scan),
    /// but the entries' VALUE (the declared `includes` fields) is read and
    /// decoded, so the answer needs no document fetch. Returns
    /// `(key fields, covered fields)` per hit, both name-keyed.
    ///
    /// The read half of `includes`: `scan` returns keys and callers `fetch` each
    /// hit; this pays one entry-value decode instead. An access method declaring
    /// no `includes` covers nothing — the second map is empty.
    pub fn scan_covered(
        &self,
        index_slot: u16,
        encoded_prefix: &[u8],
    ) -> Result<Vec<(Dict, Dict)>, String> {
        let index = self
            .indexes
            .iter()
            .find(|i| i.slot == index_slot)
            .ok_or_else(|| format!("no access method with slot {index_slot}"))?;
        crate::model::access_method::scan_access_method_covered(
            &self.store,
            &self.schema,
            &self.ns,
            index,
            encoded_prefix,
        )
    }
    // --- Dynamic segment bridge (slot 1, vocabulary slots 2/3) -----------
    // The same per-document extension the typed Collection exposes:
    // name-keyed fields outside the schema's declared vocabulary, encoded
    // as nTLV frames in the dynamic entry, names resolved through the
    // per-table field-name vocabulary (one vocabulary per table; the
    // vocabulary lives inside the SAME ns segment as the data it names).
    // Dynamic-segment ops ride the plan surface (plan_fields): the
    // embedded path loads a vocabulary mirror from its engine, plans
    // WITHOUT engine access, and replays the ops — byte-identical to
    // what a remote caller ships as one wire frame (the same
    // plan+replay discipline as put/delete).
    //
    // The Value <-> Variant bridge maps composites natively: the
    // dynamic segment is the schema-free zone, so nested Map/Array are
    // legitimate field values here (schema-declared fixed-width paths
    // reject them upstream).

    /// Dynamic-segment entry key: `[ns 2B][DYNAMIC_SLOT 2B][pkey]` —
    /// identical byte layout to the typed path's `fields_key`.
    fn fields_key(&self, pkey: &[u8]) -> Vec<u8> {
        crate::model::plan_fields::fields_key(&self.ns, pkey)
    }

    /// The stored dynamic segment as a name-keyed map (`None` = no entry; a
    /// zero-frame list is never written, so empty and absent are one state).
    /// The read half every whole-document verb shares: `fetch` merges it with
    /// the row, `merge` / `replace` read-modify-write it.
    fn dynamic_map(&self, pkey: &[u8]) -> Result<Option<Dict>, String> {
        let raw = match self
            .store
            .get(&self.fields_key(pkey))
            .map_err(|e| e.to_string())?
        {
            Some(r) => r,
            None => return Ok(None),
        };
        // The handle's mirror, kept current by PROBES: an id it cannot name is
        // resolved from the id face inside the decode (one point get), so a name
        // another handle wrote is dropped only when the engine has no entry for
        // it either.
        let mut vocab = self.vocab()?;
        Ok(Some(crate::model::plan_fields::fields_from_frames_probing(
            &raw,
            &mut vocab,
            &self.store,
            &self.ns,
        )?))
    }

    /// The table's vocabulary mirror, loaded on first use. The field's doc
    /// carries why a cached mirror is safe; the short version is that both doors
    /// probe the store on a miss, so freshness is a performance question here,
    /// not a correctness one.
    fn vocab(
        &self,
    ) -> Result<std::cell::RefMut<'_, crate::model::plan_fields::VocabMirror>, String> {
        let mut slot = self.fields_vocab.borrow_mut();
        if slot.is_none() {
            *slot = Some(crate::model::plan_fields::VocabMirror::load(
                &self.store,
                &self.ns,
            )?);
        }
        std::cell::RefMut::filter_map(slot, Option::as_mut)
            .map_err(|_| "vocabulary mirror: unloaded right after loading".to_string())
    }

    /// The document as ONE name-keyed map — the read door of the whole-document
    /// surface (ADR-0035), paired with `merge` / `replace` / `purge`. `None` =
    /// nothing in either slot: a dynamic-only document still fetches, because
    /// the document is the pair of slots, not the primary entry.
    ///
    /// A dynamic name that collides with a declared one shadows it, the rule
    /// the typed `fetch` applies (its `extend` order). `merge` and `replace`
    /// split by declaration and therefore cannot produce such a name; the only
    /// source is a write that predates this surface.
    pub fn fetch(&self, pkey: &[u8]) -> Result<Option<Dict>, String> {
        let row = self.stored_document(pkey)?;
        let dynamic = self.dynamic_map(pkey)?;
        if row.is_none() && dynamic.is_none() {
            return Ok(None);
        }
        let mut out = row.unwrap_or_default();
        if let Some(fields) = dynamic {
            out.extend(fields);
        }
        Ok(Some(out))
    }

    /// Write one document. The verb is one; the payload type selects the path
    /// (ADR-0035 as amended):
    ///
    /// ```ignore
    /// t.put(&pkey, &map)?;        // partial document: the names this map carries
    /// t.put(&pkey, (&map,))?;     // whole document: the map IS the document
    /// ```
    ///
    /// `&okm_value::Variant` is accepted as the payload too — an object,
    /// refused otherwise — so a caller holding a decoded value writes without
    /// re-wrapping it. The two paths keep the contracts their verbs had; see
    /// [`DictWrite`](crate::model::dict_write::DictWrite).
    pub fn put<W: crate::model::dict_write::DictWrite<S>>(
        &self,
        pkey: &[u8],
        payload: W,
    ) -> Result<(), String> {
        payload.write(self, pkey)
    }

    /// The `&Dict` arm of [`put`](Self::put): partial whole-document
    /// update, ONE commit (ADR-0035 rule 3).
    ///
    /// - A name the schema declares is a read-modify-write of the row: the
    ///   stored document is decoded, the named fields overwrite it, and the row
    ///   is rewritten through the semantic path — the previous values' faces are
    ///   removed and the reduce ledger unfolds then refolds. Declared fields the
    ///   map does not name keep their stored values; a fresh row takes the
    ///   schema's defaults.
    /// - Every other name overwrites that name in the dynamic segment and
    ///   leaves the other dynamic names alone.
    /// - A map with no declared name never writes the row — and never READS it
    ///   either: the schema answers which arm the plan takes, so the stored
    ///   state is read per arm, not per verb (a dynamic-only map pays one
    ///   segment read, a declared-only map one row read).
    pub(crate) fn merge_map(&self, pkey: &[u8], object: &Dict) -> Result<(), String> {
        let (declared, dynamic) = self.split_names(object);
        let old_row = if declared.is_empty() {
            None
        } else {
            self.stored_document(pkey)?
        };
        let old_dynamic = if dynamic.is_empty() {
            None
        } else {
            self.dynamic_map(pkey)?
        };
        let plan = {
            let store = &self.store;
            // The vocabulary is the segment arm's business: a patch with no
            // non-declared name allocates nothing, so the mirror is not touched.
            let mut cached = if dynamic.is_empty() {
                None
            } else {
                let mut m = self.vocab()?;
                // Two cheap reads that also carry correctness: the watermark
                // comes from the store (a second handle allocates from the same
                // counter), and a name the store already knows is ADOPTED before
                // the planner can allocate a second id for it.
                m.refresh_cursor(store, &self.ns)?;
                m.resolve_names(store, &self.ns, &dynamic)?;
                Some(m)
            };
            let mut fresh = crate::model::plan_fields::VocabMirror::default();
            let vocab = match cached.as_mut() {
                Some(m) => &mut **m,
                None => &mut fresh,
            };
            self.plan_merge(
                pkey,
                &declared,
                &dynamic,
                crate::model::dynamic_plan::Stored {
                    row: old_row.as_ref(),
                    dynamic: old_dynamic.as_ref(),
                },
                &|ek| store.get(ek).map_err(|e| e.to_string()),
                vocab,
            )?
        };
        self.replay(&plan.ops)?;
        Ok(())
    }

    /// The `(&Dict,)` arm of [`put`](Self::put): whole-document
    /// replacement, ONE commit — the map IS the document (ADR-0035 rule 4).
    ///
    /// - Declared names rebuild the row; a declared field the map does not name
    ///   takes the schema's default (the payload is positional — a half row
    ///   cannot be encoded). The row's previous faces are removed.
    /// - A map with NO declared name leaves the static segment absent, deleting
    ///   the row if it existed; the result is a dynamic-only document.
    /// - The dynamic segment is exactly the map's non-declared names, so
    ///   `replace(pkey, &empty_map)` is `purge(pkey)`.
    ///
    /// Reads: the row unless the map carries a declared name and the table declares no
    /// access methods and no reduces (ADR-0090: nothing consumes the old row there — the
    /// primary put overwrites it and the segment arm clears the dynamic slot); the segment
    /// only when a path index has entries to sweep, because the entry is written wholesale
    /// from the map (an empty map deletes it).
    pub(crate) fn replace_map(&self, pkey: &[u8], object: &Dict) -> Result<(), String> {
        let (declared, dynamic) = self.split_names(object);
        // A full replacement with no declared faces to sweep and no reduce group to unfold has
        // no consumer of the old row: the primary put overwrites the payload, and the segment
        // arm writes/deletes the dynamic slot on its own. A declared-empty replace still reads
        // the row (it has to delete it), so the skip is gated on a non-empty declared map too.
        let faceless = !declared.is_empty() && self.indexes.is_empty() && self.reduces.is_empty();
        let old_row = if faceless {
            None
        } else {
            self.stored_document(pkey)?
        };
        let old_dynamic = if self.has_path_index() {
            self.dynamic_map(pkey)?
        } else {
            None
        };
        let plan = {
            let store = &self.store;
            // Same rule as `merge`: with no dynamic name to write and no stored
            // segment to name, nothing needs the vocabulary.
            let mut cached = if dynamic.is_empty() && old_dynamic.is_none() {
                None
            } else {
                let mut m = self.vocab()?;
                m.refresh_cursor(store, &self.ns)?;
                m.resolve_names(store, &self.ns, &dynamic)?;
                Some(m)
            };
            let mut fresh = crate::model::plan_fields::VocabMirror::default();
            let vocab = match cached.as_mut() {
                Some(m) => &mut **m,
                None => &mut fresh,
            };
            self.plan_replace(
                pkey,
                &declared,
                &dynamic,
                crate::model::dynamic_plan::Stored {
                    row: old_row.as_ref(),
                    dynamic: old_dynamic.as_ref(),
                },
                &|ek| store.get(ek).map_err(|e| e.to_string()),
                vocab,
            )?
        };
        self.replay(&plan.ops)?;
        Ok(())
    }

    /// The one declared payload field this table has, or the refusal for a table
    /// whose one-field verbs are meaningless (zero or more than one payload field;
    /// key fields are not payload). The one-field verbs address a table whose whole
    /// document is that field, so the schema — not the caller — picks it.
    pub fn sole_payload_field(&self) -> Result<&crate::model::schema::FieldSchema, String> {
        let mut fields = self
            .schema
            .hot_fields
            .iter()
            .chain(self.schema.cold_fields.iter());
        let first = fields.next().ok_or_else(|| {
            "this table declares no payload field; put_value/fetch_value need exactly one"
                .to_string()
        })?;
        if fields.next().is_some() {
            return Err(
                "this table declares more than one payload field; put_value/fetch_value need exactly one"
                    .to_string(),
            );
        }
        Ok(first)
    }

    /// Write the sole declared payload field as the WHOLE document (the single-field
    /// fast path): the same replace arm `put(&(map,))` runs, without a caller-built
    /// map or a per-call schema field scan. A table that does not declare exactly one
    /// payload field refuses.
    pub fn put_value(&self, pkey: &[u8], value: &Variant) -> Result<(), String> {
        let name = self.sole_payload_field()?.name.clone();
        let mut document = Dict::new();
        document.insert(name, value.clone());
        self.put(pkey, (&document,))
    }

    /// Read the sole declared payload field, or `None` when the key has no row.
    /// Reads the row slot only — the dynamic segment is not part of a one-field
    /// document's read — and a table that does not declare exactly one payload field
    /// refuses.
    pub fn fetch_value(&self, pkey: &[u8]) -> Result<Option<Variant>, String> {
        let name = self.sole_payload_field()?.name.clone();
        match self.stored_document(pkey)? {
            Some(document) => Ok(document.get(&name).cloned()),
            None => Ok(None),
        }
    }

    /// Remove the whole document — both slots — in one commit. `false` = there
    /// was nothing to remove (mirrors the typed `purge`).
    pub fn purge(&self, pkey: &[u8]) -> Result<bool, String> {
        let old_row = self.stored_document(pkey)?;
        let old_dynamic = self.dynamic_map(pkey)?;
        if old_row.is_none() && old_dynamic.is_none() {
            return Ok(false);
        }
        let plan = {
            let store = &self.store;
            self.plan_purge(pkey, old_row.as_ref(), old_dynamic.as_ref(), &|ek| {
                store.get(ek).map_err(|e| e.to_string())
            })?
        };
        self.replay(&plan.ops)?;
        Ok(true)
    }

    /// Is any path index declared on this table? The gate that keeps the
    /// old-map read off the common (no path index) write path.
    fn has_path_index(&self) -> bool {
        self.indexes.iter().any(|i| {
            matches!(
                i.kind,
                crate::model::access_method::AccessMethodKind::Path { .. }
            )
        })
    }

    /// Path-index ops for one dynamic map: entries when `write`, the same
    /// entry keys as deletions otherwise (the sweep arm). Empty when no
    /// path index is declared. `pub(crate)` because the whole-document plan
    /// arms (`plan_dynamic`, `plan_purge`) owe the same sweep.
    pub(crate) fn path_entry_ops(
        &self,
        pkey: &[u8],
        fields: &Dict,
        write: bool,
    ) -> Result<crate::Batch, String> {
        let mut out = crate::Batch::default();
        if !self.has_path_index() {
            return Ok(out);
        }
        let entries = crate::model::access_method::path_index_entries(
            &self.schema,
            &self.ns,
            &self.indexes,
            pkey,
            fields,
        )?;
        for (k, v) in entries {
            if write {
                out.put(k, v);
            } else {
                out.del(&k);
            }
        }
        Ok(out)
    }
}
