//! The plan surface (ADR-0022 remote mode): the put/delete expansion as
//! a pure function over caller-held state — no engine access.
//!
//! Embedded mode's `DynamicCollection::put`/`purge` and the remote
//! mode's `plan_put`/`plan_delete` share ONE expansion: the embedded
//! path is plan + local engine replay, the remote path ships the plan's
//! ops as one wire frame (ADR-0010 single `commit_batch` — document
//! write + index entries + acc updates land atomically). Byte equality
//! between the modes is structural, not a test coincidence.
//!
//! The caller holds the remote state: the OLD document (actor cache or
//! a prior GET — the read the embedded path does against its engine is
//! the remote caller's responsibility) and the current accumulators
//! (the actor IS the authoritative acc holder — ADR-0022's
//! single-writer-per-group ownership rule; steady state costs zero
//! extra round trips, only restart recovery reads accs once).

use crate::model::access_method::{index_entries, index_keys, path_index_entries};
use crate::model::dynamic_collection::DynamicCollection;
use crate::schema::CollectionSchema;
use crate::storage::VirtualStorage;
use okm_value::Dict;

/// One planned write: the engine-shaped op list (Batch's
/// `(key, Option<value>)` — None = delete) plus the new accumulator
/// values the caller must adopt into its local cache.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedPut {
    pub ops: crate::Batch,
    /// Group entry key → the accumulator bytes that entry now holds.
    /// The actor updates its local acc cache from this receipt; the
    /// next plan reads the same keys through its `acc_of` closure.
    pub new_accs: Vec<(Vec<u8>, Vec<u8>)>,
}

/// One planned delete: index-entry removals + acc unfold + primary
/// delete (empty when the caller says no old document exists — the
/// embedded path's delete of a missing key is a no-op, mirrored here).
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedDelete {
    pub ops: crate::Batch,
    pub new_accs: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Current-accumulator lookup for one group entry key. `None` = the
/// caller's cache has no entry for the group (first fold seeds it); `Err` =
/// the read behind it failed — a cache miss and a broken store are not the
/// same answer here either.
pub type AccOf<'a> = dyn Fn(&[u8]) -> Result<Option<Vec<u8>>, String> + 'a;

/// The plan's own acc overlay: within ONE plan, a later arm reads the
/// acc a prior arm wrote (overwrite = unfold-then-fold on the same
/// group; the fold must see the unfolded value, not the engine's stale
/// one). The caller's cache adopts the overlay at the end (`new_accs`).
struct AccOverlay<'a> {
    base: &'a AccOf<'a>,
    written: std::collections::HashMap<Vec<u8>, Option<Vec<u8>>>,
}

impl<'a> AccOverlay<'a> {
    fn new(base: &'a AccOf<'a>) -> Self {
        Self {
            base,
            written: std::collections::HashMap::new(),
        }
    }
    fn get(&self, ek: &[u8]) -> Result<Option<Vec<u8>>, String> {
        match self.written.get(ek) {
            Some(v) => Ok(v.clone()),
            None => (self.base)(ek),
        }
    }
    fn put(&mut self, ek: Vec<u8>, acc: Vec<u8>) {
        self.written.insert(ek, Some(acc));
    }
}

impl<S: VirtualStorage> DynamicCollection<S> {
    /// Plan one put's full op list WITHOUT touching an engine. `old`
    /// is the currently-stored document at `pkey` (None = fresh key);
    /// `acc_of` resolves a group's current accumulator from the
    /// caller's cache.
    pub fn plan_put(
        &self,
        pkey: &[u8],
        document: &Dict,
        old: Option<&Dict>,
        acc_of: &AccOf,
    ) -> Result<PlannedPut, String> {
        self.check_key(pkey)?;
        self.check_declared(document)?;
        let mut plan = PlannedPut {
            ops: crate::Batch::default(),
            new_accs: Vec::new(),
        };
        let mut overlay = AccOverlay::new(acc_of);
        if let Some(old_row) = old {
            let mut old_filled = old_row.clone();
            crate::decode::fill_schema_defaults(self.schema(), &mut old_filled);
            for ek in index_keys(
                self.schema(),
                &self.ns,
                self.inner.indexes(),
                pkey,
                &old_filled,
            )? {
                plan.ops.del(&ek);
            }
            self.plan_reduces(pkey, old_row, false, &mut plan, &mut overlay)?;
        }
        // Only payload fields belong in the merged document: key fields are the identity,
        // carried by pkey, and the old payload encoder ignored them too.
        let mut payload_doc = Dict::new();
        for field in self
            .schema()
            .hot_fields
            .iter()
            .chain(self.schema().cold_fields.iter())
        {
            if let Some(value) = document.get(&field.name) {
                payload_doc.insert(field.name.clone(), value.clone());
            }
        }
        let mut vocab = acc::Vocab::from_names(
            acc::VocabId(crate::v2::ACC_SCHEMA_SCOPE + 1),
            Vec::<&'static str>::new(),
        )
        .map_err(|e| e.to_string())?;
        let payload = crate::v2::encode_document(
            self.schema(),
            self.inner.acc_schema(),
            &payload_doc,
            &mut vocab,
        )?;
        self.plan_reduces(pkey, document, true, &mut plan, &mut overlay)?;
        let primary = self.primary_key(pkey);
        plan.ops.put_bytes(&primary, &payload);
        let mut filled = payload_doc;
        crate::decode::fill_schema_defaults(self.schema(), &mut filled);
        for (ek, ev) in index_entries(
            self.schema(),
            &self.ns,
            self.inner.indexes(),
            pkey,
            &filled,
        )? {
            plan.ops.put_bytes(&ek, &ev);
        }
        for (ek, ev) in path_index_entries(
            self.schema(),
            &self.ns,
            self.inner.indexes(),
            pkey,
            &filled,
        )? {
            plan.ops.put_bytes(&ek, &ev);
        }
        Ok(plan)
    }

    /// Plan one delete's op list WITHOUT touching an engine. `old` is
    /// the stored document (None = nothing to remove: an empty plan,
    /// mirroring the embedded delete's no-op on a missing key).
    pub fn plan_delete(
        &self,
        pkey: &[u8],
        old: &Dict,
        acc_of: &AccOf,
    ) -> Result<PlannedDelete, String> {
        self.check_key(pkey)?;
        let mut plan = PlannedDelete {
            ops: crate::Batch::default(),
            new_accs: Vec::new(),
        };
        let mut overlay = AccOverlay::new(acc_of);
        let entries = index_keys(self.schema(), &self.ns, &self.inner.indexes(), pkey, old)?;
        for ek in entries {
            plan.ops.del(&ek);
        }
        self.plan_reduces(pkey, old, false, &mut plan, &mut overlay)?;
        plan.ops.del(&self.primary_key(pkey));
        Ok(plan)
    }

    /// Is this name one the schema OWNS at all (identity or payload)? The row
    /// map an assembled write carries holds both — `row_base` folds the identity
    /// in from the pkey — so validation asks this, while classification asks
    /// [`Self::is_payload_field`].
    pub(crate) fn is_declared(&self, name: &str) -> bool {
        self.schema()
            .key_fields
            .iter()
            .chain(self.schema().hot_fields.iter())
            .chain(self.schema().cold_fields.iter())
            .any(|f| f.name == name)
    }

    /// The reduce calling discipline, planned form: same order and the
    /// same seed/unfold-missing rules as the embedded `apply_reduces`,
    /// reading accs through `acc_of` instead of the engine.
    fn plan_reduces(
        &self,
        pkey: &[u8],
        document: &Dict,
        add: bool,
        plan: &mut impl PlanSink,
        overlay: &mut AccOverlay,
    ) -> Result<(), String> {
        // A table that declares no reduce group has nothing to fold, and the decode below is
        // the only reason a plan touches the key: spending it per write for an empty loop is
        // an allocation the declaration never asked for.
        if self.inner.reduces().is_empty() {
            return Ok(());
        }
        // The key decoded ONCE per plan (schema-driven slicing of the
        // caller's pkey — the embedded path's &Key twin).
        let key = crate::decode::decode_key(self.schema(), pkey).map_err(|e| e.to_string())?;
        for reduce in self.inner.reduces() {
            let ek = reduce.entry_key(self.schema(), &self.ns, &key, document)?;
            let mut ledger = PlanLedger {
                sink: &mut *plan,
                overlay: &mut *overlay,
            };
            // The same read-modify-write the typed path runs (ADR-0076 §2); only the carrier
            // differs — here a write becomes the ops the caller records.
            let wrote = crate::model::reduce::apply_group(
                &mut ledger,
                &ek,
                || reduce.spec.logic.seed(),
                add,
                |acc: &mut Vec<u8>| {
                    if add {
                        reduce.spec.logic.fold(acc, &key, document)
                    } else {
                        reduce.spec.logic.unfold(acc, &key, document)
                    }
                },
            )?;
            if !wrote {
                // Seed only on the fold arm: an unfold hitting a missing entry is a discipline
                // violation, not a zero group.
                return Ok(());
            }
        }
        Ok(())
    }

    fn check_key(&self, pkey: &[u8]) -> Result<(), String> {
        if pkey.len() != self.schema().key_len {
            return Err(format!(
                "key width mismatch: got {}, schema declares {}",
                pkey.len(),
                self.schema().key_len
            ));
        }
        Ok(())
    }
}

/// The two plan shapes share the sink's push form.
trait PlanSink {
    fn push(&mut self, op: (Vec<u8>, Option<Vec<u8>>));
    fn push_acc(&mut self, entry: (Vec<u8>, Vec<u8>));
}

/// The plan as a ledger: a write becomes the ops the sink records, and the overlay answers the
/// reads that follow within the same plan — the second carrier of ADR-0076 §2, next to
/// `StoreLedger`.
struct PlanLedger<'a, 'b, P: PlanSink> {
    sink: &'a mut P,
    overlay: &'a mut AccOverlay<'b>,
}

impl<P: PlanSink> crate::model::reduce::AccLedger<Vec<u8>> for PlanLedger<'_, '_, P> {
    type Error = String;
    fn get_acc(&mut self, entry_key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.overlay.get(entry_key)
    }
    fn put_acc(&mut self, entry_key: &[u8], acc: &Vec<u8>) -> Result<(), String> {
        self.sink.push((entry_key.to_vec(), Some(acc.clone())));
        self.sink.push_acc((entry_key.to_vec(), acc.clone()));
        self.overlay.put(entry_key.to_vec(), acc.clone());
        Ok(())
    }
}

impl PlanSink for PlannedPut {
    fn push(&mut self, op: (Vec<u8>, Option<Vec<u8>>)) {
        match op {
            (key, Some(value)) => self.ops.put(key, value),
            (key, None) => self.ops.del(&key),
        }
    }
    fn push_acc(&mut self, entry: (Vec<u8>, Vec<u8>)) {
        self.new_accs.push(entry);
    }
}

impl PlanSink for PlannedDelete {
    fn push(&mut self, op: (Vec<u8>, Option<Vec<u8>>)) {
        match op {
            (key, Some(value)) => self.ops.put(key, value),
            (key, None) => self.ops.del(&key),
        }
    }
    fn push_acc(&mut self, entry: (Vec<u8>, Vec<u8>)) {
        self.new_accs.push(entry);
    }
}

/// Decode a stored payload into the caller-side `old` document (the
/// remote actor's cache-refill helper — what the embedded path does
/// against its engine on overwrite, offered here so the binding wraps
/// it instead of re-implementing the decode).
pub fn decode_stored(schema: &CollectionSchema, payload: &[u8]) -> Result<Dict, String> {
    let acc_schema = crate::v2::schema_for(schema)?;
    let vocab = acc::Vocab::from_names(
        acc::VocabId(crate::v2::ACC_SCHEMA_SCOPE + 1),
        Vec::<&'static str>::new(),
    )
    .map_err(|e| e.to_string())?;
    crate::v2::decode_document(schema, &acc_schema, payload, &vocab)
}
