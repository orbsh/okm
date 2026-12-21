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

use crate::model::access_method::AccessMethod;
use crate::model::byte_reduce::ReduceSpec;
use crate::model::schema::CollectionSchema;
use crate::v2::V2Collection;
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
    /// The v2 merged-document storage: one acc value per primary entry, no legacy dynamic slot.
    pub(crate) inner: V2Collection<S>,
    pub(crate) schema: CollectionSchema,
    pub(crate) ns: Vec<u8>,
    /// The compiled route, for a handle that READ its declaration (ADR-0074 §5).
    plan: Option<crate::model::table_plan::TablePlan>,
    /// Legacy plan-surface helpers kept until `dynamic_plan` is removed.
    entry_layout: Result<crate::model::entry_layout::EntryLayout, String>,
    entries: std::cell::RefCell<crate::model::entries::Entries>,
    /// Single-writer by construction, not by convention: `!Sync`.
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
    /// Declare a dynamic table. `ns` is the 2-byte BE namespace segment.
    pub fn new(store: S, ns: u16, schema: CollectionSchema, indexes: Vec<AccessMethod>) -> Self {
        Self::with_reduces(store, ns, schema, indexes, Vec::new())
    }

    /// Declare a dynamic table with reduce groups.
    pub fn with_reduces(
        store: S,
        ns: u16,
        schema: CollectionSchema,
        indexes: Vec<AccessMethod>,
        reduces: Vec<ReduceSpec>,
    ) -> Self {
        let entry_layout = Self::compile_entries(&schema, &indexes);
        let address = crate::model::table_plan::address_for(&schema, ns);
        let inner = V2Collection::from_declaration(store, schema.clone(), indexes, reduces);
        Self {
            inner,
            schema,
            ns: address,
            plan: None,
            entry_layout,
            entries: std::cell::RefCell::new(crate::model::entries::Entries::new()),
            _owned: std::marker::PhantomData,
        }
    }

    /// Open a table the store already describes.
    pub fn open(store: S, ns: u16) -> Result<Self, String> {
        let inner = V2Collection::open(store, ns)?;
        let (_, header, _) = crate::model::meta::current(inner.store(), &ns.to_be_bytes(), 0)
            .map_err(codec)?
            .ok_or_else(|| format!("ns {ns}: the store has no meta row for this table"))?;
        let schema = inner.schema().clone();
        let plan = crate::model::table_plan::TablePlan::compile(&schema);
        let entry_layout = crate::model::entry_layout::EntryLayout::compile(&schema, &[])
            .map_err(|unsupported| unsupported.to_string());
        Ok(Self {
            inner,
            schema,
            ns: header,
            plan: Some(plan),
            entry_layout,
            entries: std::cell::RefCell::new(crate::model::entries::Entries::new()),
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
        self.inner.store()
    }

    pub fn indexes(&self) -> &[AccessMethod] {
        &self.inner.indexes()
    }

    /// The table's meta entry (fixed face 0x1F, ADR-0043) — the SAME row the
    /// typed `Collection` stamps, addressed by this table's ns. `None` = the
    /// store was never stamped; an engine failure surfaces as its message (this
    /// crate answers dynamic callers, which carry no typed error hierarchy).
    pub fn meta(&self) -> Result<Option<crate::TableMeta>, String> {
        crate::meta::read(self.inner.store(), &self.ns).map_err(codec)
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
        let _ = crate::v2::init_store(self.inner.store(), &self.schema)?;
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
            crate::meta::ensure_layout(self.inner.store(), &self.ns, self.schema.layout_version, faces)
                .map_err(codec)?;

        // ADR-0029: a path index's SLOT is its identity — the entry key carries no
        // path — so a reader who is not the declarer sees `0x4001` and nothing else.
        // The declaration is recorded beside the stamp, one name per path face
        // (`path:0x4001` → the canonical text), which is what makes a slot
        // answerable once the declaring process is gone. Drift detection stays the
        // fingerprint's job; this record is for the reader.
        let mut changed = false;
        if meta.faces().is_none() {
            meta.set(crate::meta::FACES, faces.to_vec());
            changed = true;
        }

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

        for method in self.inner.indexes() {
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
            crate::meta::write(self.inner.store(), &self.ns, &meta).map_err(codec)?;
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
        let Some(meta) = crate::meta::read(self.inner.store(), &self.ns).map_err(codec)? else {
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
        let mut methods: Vec<&AccessMethod> = self.inner.indexes().iter().collect();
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
            match crate::meta::read(self.inner.store(), &self.ns).map_err(codec)? {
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
        let mut batch = Batch::default();
        for method in self.inner.indexes() {
            let mut prefix = ns.clone();
            crate::write_slot(&mut prefix, method.slot);
            let end = prefix_end(&prefix);
            for item in self.inner.store().scan_range(&prefix, end.as_deref()) {
                let (key, _) = item.map_err(codec)?;
                batch.del(&key);
                report.entries_deleted += 1;
                if batch.ops.len() >= chunk {
                    self.inner
                        .store()
                        .commit_batch(&std::mem::take(&mut batch))
                        .map_err(codec)?;
                    report.chunks += 1;
                }
            }
            report.faces_swept += 1;
        }
        for pkey in self.inner.scan_keys()? {
            let Some(document) = self.inner.fetch(&pkey)? else {
                continue;
            };
            let mut filled = document;
            crate::decode::fill_schema_defaults(&self.schema, &mut filled);
            let entries = crate::model::access_method::index_entries(
                &self.schema,
                &ns,
                &self.inner.indexes(),
                &pkey,
                &filled,
            )?;
            for (ek, ev) in entries {
                batch.put_bytes(&ek, &ev);
                report.entries_written += 1;
            }
            for (ek, ev) in crate::model::access_method::path_index_entries(
                &self.schema,
                &ns,
                &self.inner.indexes(),
                &pkey,
                &filled,
            )? {
                batch.put_bytes(&ek, &ev);
                report.entries_written += 1;
            }
            report.documents += 1;
            if batch.ops.len() >= chunk {
                self.inner
                    .store()
                    .commit_batch(&std::mem::take(&mut batch))
                    .map_err(codec)?;
                report.chunks += 1;
            }
        }
        if !batch.ops.is_empty() {
            self.inner
                .store()
                .commit_batch(&std::mem::take(&mut batch))
                .map_err(codec)?;
            report.chunks += 1;
        }
        let faces = self.computed_faces();
        crate::meta::stamp_layout(self.inner.store(), &ns, self.schema.layout_version, faces)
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
        crate::meta::write(self.inner.store(), &self.ns, &meta).map_err(codec)?;
        Ok(meta)
    }

    /// Declare an access method at runtime (binding-time registration,
    /// ADR-0022: the host language registers its callables after the
    /// table exists). The slot must be unique and non-zero — a collision
    /// is a caller bug surfaced as an error, not silently merged.
    pub fn declare_index(&mut self, index: AccessMethod) -> Result<(), String> {
        if index.slot == 0 || self.inner.indexes().iter().any(|i| i.slot == index.slot) {
            return Err(format!(
                "access method slot {} must be unique and non-zero",
                index.slot
            ));
        }
        index.validate(&self.schema)?;
        self.inner.declare_index(index)?;
        self.entry_layout = Self::compile_entries(&self.schema, self.inner.indexes());
        self.entry_layout.as_ref().map_err(Clone::clone).map(|_| ())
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
        if spec.slot == 0 || self.inner.reduces().iter().any(|r| r.spec.slot == spec.slot) {
            return Err(format!(
                "reduce slot {} must be unique and non-zero",
                spec.slot
            ));
        }
        self.inner.declare_reduce(spec)
    }

    /// A reduce group's entry key for a group-field value map (read-side
    /// probe: the caller names the GROUP fields, same rule as the
    /// Rust-side `reduce_get` probe).
    pub fn reduce_entry_key(&self, _ns: u16, group_values: &Dict) -> Result<Vec<u8>, String> {
        // The first registered reduce owns this probe shape (single-reduce
        // tables; multi-reduce probes go through BoundReduce directly).
        let reduce = self
            .inner
            .reduces()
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
        self.inner.store()
            .commit_batch(batch)
            .map_err(|e| format!("dynamic write failed: {e}"))
    }

    /// Access-method scan (leftmost prefix over the indexed fields): matching primary keys, decoded.
    pub fn scan(&self, index_slot: u16, encoded_prefix: &[u8]) -> Result<Vec<Dict>, String> {
        self.inner.scan(index_slot, encoded_prefix)
    }

    /// Access-method scan answering the raw entry keys of one declared face.
    pub fn scan_access_method_keys(
        &self,
        index_slot: u16,
        encoded_prefix: &[u8],
    ) -> Result<Vec<Vec<u8>>, String> {
        self.inner
            .scan_access_method_keys(index_slot, encoded_prefix)
    }

    /// Every document's primary key, in key order.
    pub fn scan_document_keys(&self) -> Result<Vec<Vec<u8>>, String> {
        self.inner.scan_keys()
    }

    /// Equality scan over one access method.
    pub fn scan_exact(&self, index_slot: u16, encoded_prefix: &[u8]) -> Result<Vec<Dict>, String> {
        self.inner.scan_exact(index_slot, encoded_prefix)
    }

    /// Covered scan over one access method.
    pub fn scan_covered(
        &self,
        index_slot: u16,
        encoded_prefix: &[u8],
    ) -> Result<Vec<(Dict, Dict)>, String> {
        self.inner.scan_covered(index_slot, encoded_prefix)
    }

    /// The document as ONE name-keyed map (declared and dynamic fields together).
    pub fn fetch(&self, pkey: &[u8]) -> Result<Option<Dict>, String> {
        self.inner.fetch(pkey)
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

    pub(crate) fn merge_map(&self, pkey: &[u8], object: &Dict) -> Result<(), String> {
        self.inner.merge(pkey, object)
    }

    pub(crate) fn replace_map(&self, pkey: &[u8], object: &Dict) -> Result<(), String> {
        if object.is_empty() {
            let _ = self.inner.purge(pkey)?;
            return Ok(());
        }
        self.inner.replace(pkey, object)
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

    /// Write the sole declared payload field as the WHOLE document.
    pub fn put_value(&self, pkey: &[u8], value: &Variant) -> Result<(), String> {
        let name = self.sole_payload_field()?.name.clone();
        let mut document = Dict::new();
        document.insert(name, value.clone());
        self.inner.replace(pkey, &document)
    }

    /// Read the sole declared payload field, or `None` when the key has no row.
    pub fn fetch_value(&self, pkey: &[u8]) -> Result<Option<Variant>, String> {
        let name = self.sole_payload_field()?.name.clone();
        match self.inner.fetch(pkey)? {
            Some(document) => Ok(document.get(&name).cloned()),
            None => Ok(None),
        }
    }

    /// Remove the whole document in one commit.
    pub fn purge(&self, pkey: &[u8]) -> Result<bool, String> {
        self.inner.purge(pkey)
    }

    /// Is any path index declared on this table? The gate that keeps the
    /// old-map read off the common (no path index) write path.
    fn has_path_index(&self) -> bool {
        self.inner.indexes().iter().any(|i| {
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
            &self.inner.indexes(),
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
