//! Storage wiring for the v2 experiment: meta schema entry, primary key, and V2Collection.

use std::collections::{BTreeMap, BTreeSet};

use acc::{Spec, Vocab, VocabId};
use okm_value::{Dict, Variant};

use crate::engine::storage::Batch;
use crate::model::access_method::{
    AccessMethod, index_entries, index_keys, path_index_entries, scan_access_method,
    scan_access_method_covered, scan_access_method_exact, scan_access_method_keys,
};
use crate::model::byte_reduce::{BoundReduce, ReduceSpec};

use crate::engine::storage::VirtualStorage;
use crate::model::meta::TableMeta;
use crate::model::schema::CollectionSchema;

use super::access::{read_declared_field, write_declared_field, write_declared_field_in_place};
use super::codec::{
    collect_dynamic_names, decode_document, decode_document_with_scope, encode_document,
    load_name_vocab,
};
use super::types::{AccSchema, install_schema, load_schema, schema_for};
use super::{ACC_SCHEMA_META, ACC_SCHEMA_SCOPE, DYNAMIC_FIELD};

/// Initialize the v2 meta entry for a table in a real store: keep the existing okm meta face,
/// add the canonical `schema` and `version` when absent, and install/load the `acc_schema`
/// vocabulary. The header is `schema.ns_prefix`.
pub fn init_store<S: VirtualStorage + ?Sized>(
    store: &S,
    schema: &CollectionSchema,
) -> Result<AccSchema, String> {
    let header = schema.ns_prefix.as_slice();
    let mut meta = crate::model::meta::read(store, header)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    if meta.get(crate::model::meta::SCHEMA).is_none() {
        meta.set(crate::model::meta::SCHEMA, schema.encode());
    }
    if meta.get(crate::model::meta::VERSION).is_none() {
        meta.set(crate::model::meta::VERSION, vec![schema.layout_version]);
    }
    let acc_schema = if meta.get(ACC_SCHEMA_META).is_some() {
        load_schema(&meta)?
    } else {
        install_schema(&mut meta, schema)?
    };
    crate::model::meta::write(store, header, &meta).map_err(|e| e.to_string())?;
    // Tell capture stores (changelog) what this table is, once the meta row exists. The plan
    // is `'static` by construction, like every attached table's plan.
    let plan: &'static crate::model::table_plan::TablePlan =
        Box::leak(Box::new(crate::model::table_plan::TablePlan::compile(schema)));
    store.note_table(plan);
    Ok(acc_schema)
}

fn pkey_entry(schema: &CollectionSchema, pkey: &[u8]) -> Result<Vec<u8>, String> {
    if pkey.len() != schema.key_len {
        return Err(format!(
            "okm v2: key width mismatch: got {}, schema declares {}",
            pkey.len(),
            schema.key_len
        ));
    }
    let mut entry = schema.ns_prefix.clone();
    crate::model::index::write_slot(&mut entry, crate::model::index::PRIMARY_SLOT);
    entry.extend_from_slice(pkey);
    Ok(entry)
}

fn encode_store_value<S: VirtualStorage + ?Sized>(
    store: &S,
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    doc: &Dict,
) -> Result<Vec<u8>, String> {
    let mut names = BTreeSet::new();
    collect_dynamic_names(schema, doc, &mut names);
    for name in &names {
        let id = crate::model::obj_vocab::vocab_id(
            store,
            &schema.ns_prefix,
            crate::model::obj_vocab::FIELD_VOCAB,
            crate::model::layout::FIELD_VOCAB_WIDTH,
            name,
        )
        .map_err(|e| e.to_string())?;
        if id.is_none() {
            return Err(format!("okm v2: field-name vocabulary refused {name:?}"));
        }
    }
    let mut vocab = load_name_vocab(store, &schema.ns_prefix)?;
    encode_document(schema, acc_schema, doc, &mut vocab)
}

fn decode_store_value<S: VirtualStorage + ?Sized>(
    store: &S,
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    value: &[u8],
) -> Result<Dict, String> {
    let vocab = load_name_vocab(store, &schema.ns_prefix)?;
    decode_document(schema, acc_schema, value, &vocab)
}

/// A high-level v2 collection over a store: one merged acc document per primary entry, no
/// dynamic slot. This is the wiring prototype for the v2 branch; indexes/reduces are not part
/// of this facade yet.
pub struct V2Collection<S: VirtualStorage> {
    store: S,
    schema: CollectionSchema,
    acc_schema: AccSchema,
    vocab_cache: std::cell::RefCell<Option<Vocab>>,
    indexes: Vec<AccessMethod>,
    reduces: Vec<BoundReduce>,
}

impl<S: VirtualStorage> V2Collection<S> {
    pub fn new(store: S, schema: CollectionSchema) -> Result<Self, String> {
        let acc_schema = schema_for(&schema)?;
        Ok(Self {
            store,
            schema,
            acc_schema,
            vocab_cache: std::cell::RefCell::new(None),
            indexes: Vec::new(),
            reduces: Vec::new(),
        })
    }

    /// Construct a collection that maintains declared index/path faces over the merged value
    /// (plain, partial, func and path access methods are planned by the shared access_method
    /// entry producers; the old slot-1 dynamic table is not involved).
    pub fn with_indexes(
        store: S,
        schema: CollectionSchema,
        indexes: Vec<AccessMethod>,
    ) -> Result<Self, String> {
        let mut col = Self::new(store, schema)?;
        col.indexes = indexes;
        Ok(col)
    }

    /// Infallible declaration constructor used by the runtime facade: a schema that `schema_for`
    /// refuses yields a placeholder projection here and fails on first encode instead, preserving
    /// the old `DynamicCollection::new` signature.
    pub(crate) fn from_declaration(
        store: S,
        schema: CollectionSchema,
        indexes: Vec<AccessMethod>,
        reduces: Vec<ReduceSpec>,
    ) -> Self {
        let acc_schema = match schema_for(&schema) {
            Ok(schema) => schema,
            Err(_) => AccSchema {
                root: Spec::Struct(Vec::new()),
                scope: VocabId(ACC_SCHEMA_SCOPE),
            },
        };
        Self {
            store,
            schema,
            acc_schema,
            vocab_cache: std::cell::RefCell::new(None),
            indexes,
            reduces: reduces.into_iter().map(BoundReduce::new).collect(),
        }
    }

    /// Construct a collection with both index faces and byte-reduce groups.
    pub fn with_reduces(
        store: S,
        schema: CollectionSchema,
        indexes: Vec<AccessMethod>,
        reduces: Vec<ReduceSpec>,
    ) -> Result<Self, String> {
        let slots: Vec<u16> = reduces.iter().map(|r| r.slot).collect();
        let mut sorted = slots.clone();
        sorted.sort_unstable();
        if slots.iter().any(|s| *s == 0) || sorted.windows(2).any(|w| w[0] == w[1]) {
            return Err("reduce slots must be unique and non-zero".to_string());
        }
        let mut col = Self::new(store, schema)?;
        col.indexes = indexes;
        col.reduces = reduces.into_iter().map(BoundReduce::new).collect();
        Ok(col)
    }

    pub fn indexes(&self) -> &[AccessMethod] {
        &self.indexes
    }

    /// Declare one access method after construction (binding-time registration). Slots are
    /// one-based and unique within the table; the declaration's own refusal is checked first.
    pub fn declare_index(&mut self, index: AccessMethod) -> Result<(), String> {
        if index.slot == 0 || self.indexes.iter().any(|i| i.slot == index.slot) {
            return Err(format!(
                "access method slot {} must be unique and non-zero",
                index.slot
            ));
        }
        index.validate(&self.schema)?;
        self.indexes.push(index);
        Ok(())
    }

    /// Declare one byte-reduce group after construction.
    pub fn declare_reduce(&mut self, spec: ReduceSpec) -> Result<(), String> {
        if spec.slot == 0 || self.reduces.iter().any(|r| r.spec.slot == spec.slot) {
            return Err(format!(
                "reduce slot {} must be unique and non-zero",
                spec.slot
            ));
        }
        self.reduces.push(BoundReduce::new(spec));
        Ok(())
    }

    pub fn reduces(&self) -> &[BoundReduce] {
        &self.reduces
    }

    /// Open an already attached v2 table from the store's meta row (schema + `acc_schema`
    /// vocabulary), without carrying a declaration. Mirrors `DynamicCollection::open`: the row
    /// supplies the schema and the generation header decides where the table lives.
    pub fn open(store: S, ns: u16) -> Result<Self, String> {
        let (_, header, row) = crate::model::meta::current(&store, &ns.to_be_bytes(), 0)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!("ns {ns}: the store has no meta row for this table; attach it first")
            })?;
        let stored = row
            .get(crate::model::meta::SCHEMA)
            .ok_or_else(|| format!("ns {ns}: the meta row names no schema"))?;
        let schema = CollectionSchema::decode(stored);
        let agrees = schema.ns_prefix.len() == header.len()
            && schema.ns_prefix[header.len() - 2] & 0x7F == header[header.len() - 2] & 0x7F
            && schema.ns_prefix[header.len() - 1] == header[header.len() - 1];
        if !agrees {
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
        let acc_schema = load_schema(&row)?;
        Ok(Self {
            store,
            schema,
            acc_schema,
            vocab_cache: std::cell::RefCell::new(None),
            indexes: Vec::new(),
            reduces: Vec::new(),
        })
    }

    pub fn into_store(self) -> S {
        self.store
    }

    pub fn schema(&self) -> &CollectionSchema {
        &self.schema
    }

    pub fn acc_schema(&self) -> &AccSchema {
        &self.acc_schema
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// Stamp the meta face with the canonical schema, layout version and the acc schema
    /// vocabulary (leaving existing meta names intact).
    pub fn ensure_layout(&self) -> Result<TableMeta, String> {
        let _ = init_store(&self.store, &self.schema)?;
        self.meta()?
            .ok_or_else(|| "okm v2: meta row was not written".to_string())
    }

    pub fn meta(&self) -> Result<Option<TableMeta>, String> {
        crate::model::meta::read(&self.store, &self.schema.ns_prefix).map_err(|e| e.to_string())
    }

    fn indexed_document(&self, doc: &Dict) -> Dict {
        let mut filled = doc.clone();
        crate::decode::fill_schema_defaults(&self.schema, &mut filled);
        filled
    }

    fn entries_for(&self, doc: &Dict, pkey: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
        let filled = self.indexed_document(doc);
        let mut entries = index_entries(
            &self.schema,
            &self.schema.ns_prefix,
            &self.indexes,
            pkey,
            &filled,
        )?;
        entries.extend(path_index_entries(
            &self.schema,
            &self.schema.ns_prefix,
            &self.indexes,
            pkey,
            &filled,
        )?);
        Ok(entries)
    }

    fn keys_for(&self, doc: &Dict, pkey: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let filled = self.indexed_document(doc);
        let mut keys = index_keys(
            &self.schema,
            &self.schema.ns_prefix,
            &self.indexes,
            pkey,
            &filled,
        )?;
        keys.extend(
            path_index_entries(
                &self.schema,
                &self.schema.ns_prefix,
                &self.indexes,
                pkey,
                &filled,
            )?
            .into_iter()
            .map(|(k, _)| k),
        );
        Ok(keys)
    }

    fn step_reduces(
        &self,
        batch: &mut Batch,
        pkey: &[u8],
        old_doc: Option<&Dict>,
        new_doc: Option<&Dict>,
    ) -> Result<(), String> {
        if self.reduces.is_empty() {
            return Ok(());
        }
        let key = crate::decode::decode_key(&self.schema, pkey).map_err(|e| e.to_string())?;
        let old_filled = old_doc.map(|d| self.indexed_document(d));
        let new_filled = new_doc.map(|d| self.indexed_document(d));
        let mut overlay: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for reduce in &self.reduces {
            for (doc, add) in [(old_filled.as_ref(), false), (new_filled.as_ref(), true)] {
                let Some(doc) = doc else {
                    continue;
                };
                let ek = reduce.entry_key(&self.schema, &self.schema.ns_prefix, &key, doc)?;
                let existing = if let Some(acc) = overlay.get(&ek) {
                    Some(acc.clone())
                } else {
                    self.store.get(&ek).map_err(|e| e.to_string())?
                };
                let mut acc = match existing {
                    Some(acc) => acc,
                    None if add => reduce.spec.logic.seed()?,
                    None => continue,
                };
                if add {
                    reduce.spec.logic.fold(&mut acc, &key, doc)?;
                } else {
                    reduce.spec.logic.unfold(&mut acc, &key, doc)?;
                }
                overlay.insert(ek, acc);
            }
        }
        for (key, acc) in overlay {
            batch.put(key, acc);
        }
        Ok(())
    }

    fn commit_entries(
        &self,
        primary: Vec<u8>,
        primary_value: Vec<u8>,
        old_doc: Option<&Dict>,
        pkey: &[u8],
        new_doc: &Dict,
    ) -> Result<(), String> {
        let mut batch = Batch::default();
        if let Some(old) = old_doc {
            for key in self.keys_for(old, pkey)? {
                batch.del(&key);
            }
        }
        for (key, value) in self.entries_for(new_doc, pkey)? {
            batch.put(key, value);
        }
        self.step_reduces(&mut batch, pkey, old_doc, Some(new_doc))?;
        batch.put(primary, primary_value);
        self.store.commit_batch(&batch).map_err(|e| e.to_string())
    }

    /// Encode with the collection's cached field-name vocabulary; new dynamic names are
    /// interned into the okm dictionary faces first and appended to the cache in the same
    /// allocation order.
    fn encode_cached(&self, doc: &Dict) -> Result<Vec<u8>, String> {
        let mut names = BTreeSet::new();
        collect_dynamic_names(&self.schema, doc, &mut names);
        if names.is_empty() {
            // Static-only document: no name needs an id, so don't touch the dictionary faces.
            let mut empty = Vocab::new(VocabId(ACC_SCHEMA_SCOPE + 1));
            return encode_document(&self.schema, &self.acc_schema, doc, &mut empty);
        }
        let mut slot = self.vocab_cache.borrow_mut();
        if slot.is_none() {
            *slot = Some(load_name_vocab(&self.store, &self.schema.ns_prefix)?);
        }
        let Some(vocab) = slot.as_mut() else {
            return Err("okm v2: vocabulary cache did not initialize".to_string());
        };
        for name in &names {
            if vocab.id_of(name).is_some() {
                continue;
            }
            let id = crate::model::obj_vocab::vocab_id(
                &self.store,
                &self.schema.ns_prefix,
                crate::model::obj_vocab::FIELD_VOCAB,
                crate::model::layout::FIELD_VOCAB_WIDTH,
                name,
            )
            .map_err(|e| e.to_string())?;
            if id.is_none() {
                return Err(format!("okm v2: field-name vocabulary refused {name:?}"));
            }
            vocab.intern(name);
        }
        encode_document(&self.schema, &self.acc_schema, doc, vocab)
    }

    /// Whole-document replacement: the map IS the document (declared omissions take defaults,
    /// non-declared names are the dynamic half).
    pub fn replace(&self, pkey: &[u8], doc: &Dict) -> Result<(), String> {
        let entry = pkey_entry(&self.schema, pkey)?;
        let value = self.encode_cached(doc)?;
        if self.indexes.is_empty() && self.reduces.is_empty() {
            return self.store.put(entry, value).map_err(|e| e.to_string());
        }
        let old = self.fetch(pkey)?;
        self.commit_entries(entry, value, old.as_ref(), pkey, doc)
    }

    /// Whole-document write alias (single merged write path).
    pub fn put(&self, pkey: &[u8], doc: &Dict) -> Result<(), String> {
        self.replace(pkey, doc)
    }

    /// Partial update: merge the patch's names into the stored document (declared and dynamic
    /// are one map now), then rewrite the single value.
    pub fn merge(&self, pkey: &[u8], patch: &Dict) -> Result<(), String> {
        let mut doc = self.fetch(pkey)?.unwrap_or_default();
        for (name, value) in patch.iter() {
            doc.insert(name.clone(), value.clone());
        }
        self.replace(pkey, &doc)
    }

    pub fn fetch(&self, pkey: &[u8]) -> Result<Option<Dict>, String> {
        let entry = pkey_entry(&self.schema, pkey)?;
        let Some(value) = self.store.get(&entry).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let needs_vocab = match &self.acc_schema.root {
            Spec::Dynamic => true,
            Spec::Struct(fields) => {
                let optional = fields.iter().filter(|f| f.optional).count();
                if optional == 0 {
                    false
                } else {
                    let bits = u64::from(*value.first().unwrap_or(&0));
                    let bit = fields
                        .iter()
                        .filter(|f| f.optional)
                        .position(|f| f.name == DYNAMIC_FIELD)
                        .unwrap_or(0);
                    (bits & (1u64 << bit)) != 0
                }
            }
            _ => true,
        };
        if !needs_vocab {
            return decode_document_with_scope(&self.schema, &self.acc_schema, &value, None)
                .map(Some);
        }
        // Reads reload the field-name map: another handle may have interned a name since this
        // handle's last decode, and a stale map would drop that field as an unknown id.
        let vocab = load_name_vocab(&self.store, &self.schema.ns_prefix)?;
        decode_document(&self.schema, &self.acc_schema, &value, &vocab).map(Some)
    }

    /// Read one declared field (hot/cold) without decoding the rest of the row.
    pub fn fetch_field(&self, pkey: &[u8], name: &str) -> Result<Option<Variant>, String> {
        let entry = pkey_entry(&self.schema, pkey)?;
        let Some(value) = self.store.get(&entry).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        read_declared_field(&self.schema, &self.acc_schema, &value, name)
    }

    /// Replace one declared field, re-encoding only that cell and splicing it into the row.
    pub fn patch_field(&self, pkey: &[u8], name: &str, value: &Variant) -> Result<(), String> {
        let entry = pkey_entry(&self.schema, pkey)?;
        if !self.indexes.is_empty() || !self.reduces.is_empty() {
            let mut doc = self
                .fetch(pkey)?
                .ok_or_else(|| "okm v2: patch_field on a missing row".to_string())?;
            doc.insert(name.to_string(), value.clone());
            return self.replace(pkey, &doc);
        }
        let Some(mut raw) = self.store.get(&entry).map_err(|e| e.to_string())? else {
            return Err("okm v2: patch_field on a missing row".to_string());
        };
        if write_declared_field_in_place(&self.schema, &self.acc_schema, &mut raw, name, value)? {
            return self.store.put(entry, raw).map_err(|e| e.to_string());
        }
        let next = write_declared_field(&self.schema, &self.acc_schema, &raw, name, value)?;
        self.store.put(entry, next).map_err(|e| e.to_string())
    }

    pub fn purge(&self, pkey: &[u8]) -> Result<bool, String> {
        let entry = pkey_entry(&self.schema, pkey)?;
        if self.store.get(&entry).map_err(|e| e.to_string())?.is_none() {
            return Ok(false);
        }
        if self.indexes.is_empty() && self.reduces.is_empty() {
            self.store.del(&entry).map_err(|e| e.to_string())?;
            return Ok(true);
        }
        let old = self.fetch(pkey)?;
        let mut batch = Batch::default();
        if let Some(old) = &old {
            for key in self.keys_for(old, pkey)? {
                batch.del(&key);
            }
        }
        self.step_reduces(&mut batch, pkey, old.as_ref(), None)?;
        batch.del(&entry);
        self.store.commit_batch(&batch).map_err(|e| e.to_string())?;
        Ok(true)
    }

    fn index_by_slot(&self, slot: u16) -> Result<&AccessMethod, String> {
        self.indexes
            .iter()
            .find(|i| i.slot == slot)
            .ok_or_else(|| format!("no access method with slot {slot}"))
    }

    /// Access-method scan (leftmost prefix over the indexed fields, caller-encoded): returns the
    /// matching documents' key maps, same contract as `DynamicCollection::scan`.
    pub fn scan(&self, index_slot: u16, encoded_prefix: &[u8]) -> Result<Vec<Dict>, String> {
        let index = self.index_by_slot(index_slot)?;
        scan_access_method(
            &self.store,
            &self.schema,
            &self.schema.ns_prefix,
            index,
            encoded_prefix,
        )
    }

    pub fn scan_exact(&self, index_slot: u16, encoded_prefix: &[u8]) -> Result<Vec<Dict>, String> {
        let index = self.index_by_slot(index_slot)?;
        scan_access_method_exact(
            &self.store,
            &self.schema,
            &self.schema.ns_prefix,
            index,
            encoded_prefix,
        )
    }

    /// The raw entry keys `[ns][slot][indexed values][pkey]` for one face within a prefix.
    pub fn scan_access_method_keys(
        &self,
        index_slot: u16,
        encoded_prefix: &[u8],
    ) -> Result<Vec<Vec<u8>>, String> {
        let index = self.index_by_slot(index_slot)?;
        scan_access_method_keys(
            &self.store,
            &self.schema,
            &self.schema.ns_prefix,
            index,
            encoded_prefix,
        )
    }

    /// Covered scan: `(key fields, covered fields)` per hit, decoded from the entry value.
    pub fn scan_covered(
        &self,
        index_slot: u16,
        encoded_prefix: &[u8],
    ) -> Result<Vec<(Dict, Dict)>, String> {
        let index = self.index_by_slot(index_slot)?;
        scan_access_method_covered(
            &self.store,
            &self.schema,
            &self.schema.ns_prefix,
            index,
            encoded_prefix,
        )
    }

    /// Every document's primary key (pkey bytes), in key order.
    pub fn scan_keys(&self) -> Result<Vec<Vec<u8>>, String> {
        let mut prefix = self.schema.ns_prefix.clone();
        crate::model::index::write_slot(&mut prefix, crate::model::index::PRIMARY_SLOT);
        self.store.scan_suffix(&prefix).map_err(|e| e.to_string())
    }
}

/// Store one merged document in a real store: field names are interned in the existing okm
/// field-name dictionary faces (0x02/0x03), loaded as the acc map-key vocabulary scope, and the
/// whole document goes into the single primary entry.
pub fn put_store<S: VirtualStorage + ?Sized>(
    store: &S,
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    key: &Dict,
    doc: &Dict,
) -> Result<Vec<u8>, String> {
    let entry = primary_key(schema, key)?;
    let value = encode_store_value(store, schema, acc_schema, doc)?;
    store.put(entry.clone(), value).map_err(|e| e.to_string())?;
    Ok(entry)
}

/// Fetch one v2 document from a real store, resolving dynamic names through the field-name
/// dictionary faces.
pub fn get_store<S: VirtualStorage + ?Sized>(
    store: &S,
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    key: &Dict,
) -> Result<Option<Dict>, String> {
    let entry = primary_key(schema, key)?;
    let Some(value) = store.get(&entry).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    decode_store_value(store, schema, acc_schema, &value).map(Some)
}

/// The primary key bytes for one row in the v2 layout: unchanged okm ns header, primary slot
/// 0x00 and the unchanged okm key encoding. There is no slot 0x01: the whole document is one
/// value under this key.
pub fn primary_key(schema: &CollectionSchema, key: &Dict) -> Result<Vec<u8>, String> {
    let mut buf = schema.ns_prefix.clone();
    crate::model::index::write_slot(&mut buf, crate::model::index::PRIMARY_SLOT);
    let pkey = crate::model::encode::encode_key(schema, key).map_err(|e| e.to_string())?;
    buf.extend_from_slice(&pkey);
    Ok(buf)
}

/// Store one merged document as one entry (prototype storage path; faces/indexes/reduces still
/// live on the old path). Returns the entry key.
#[allow(clippy::too_many_arguments)]
pub fn put_document<S: VirtualStorage + ?Sized>(
    store: &S,
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    key: &Dict,
    doc: &Dict,
    vocab: &mut Vocab,
) -> Result<Vec<u8>, String> {
    let entry = primary_key(schema, key)?;
    let value = encode_document(schema, acc_schema, doc, vocab)?;
    store.put(entry.clone(), value).map_err(|e| e.to_string())?;
    Ok(entry)
}

/// Fetch and decode one v2 document entry.
pub fn get_document<S: VirtualStorage + ?Sized>(
    store: &S,
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    key: &Dict,
    vocab: &Vocab,
) -> Result<Option<Dict>, String> {
    let entry = primary_key(schema, key)?;
    let Some(value) = store.get(&entry).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    decode_document(schema, acc_schema, &value, vocab).map(Some)
}

impl<S: VirtualStorage> crate::changelog::replay::ReplayTarget for V2Collection<S> {
    type Store = S;

    fn store(&self) -> &S {
        &self.store
    }

    fn name(&self) -> &str {
        "okm v2 collection"
    }

    fn put(&self, pkey: &[u8], row: &Dict) -> Result<(), String> {
        V2Collection::put(self, pkey, row)
    }

    fn purge(&self, pkey: &[u8]) -> Result<bool, String> {
        V2Collection::purge(self, pkey)
    }

    fn fetch(&self, pkey: &[u8]) -> Result<Option<Dict>, String> {
        V2Collection::fetch(self, pkey)
    }

    fn document_keys(&self) -> Result<Vec<Vec<u8>>, String> {
        self.scan_keys()
    }

    fn decode_merged_row(
        &self,
        schema: &CollectionSchema,
        _header: &[u8],
        _suffix: &[u8],
        payload: &[u8],
        labels: &std::collections::HashMap<(u16, Vec<u8>), String>,
    ) -> Result<Dict, String> {
        use crate::model::layout::{FIELD_VOCAB_ID_SLOT, FIELD_VOCAB_WIDTH};
        let mut pairs: Vec<(u16, String)> = labels
            .iter()
            .filter(|((slot, suffix), _)| {
                *slot == FIELD_VOCAB_ID_SLOT && suffix.len() == FIELD_VOCAB_WIDTH
            })
            .filter_map(|((_, suffix), label)| {
                let id = <[u8; 2]>::try_from(suffix.as_slice()).ok()?;
                Some((u16::from_be_bytes(id), label.clone()))
            })
            .collect();
        pairs.sort_by_key(|(id, _)| *id);
        let names: Vec<&str> = pairs.iter().map(|(_, name)| name.as_str()).collect();
        let vocab =
            Vocab::from_names(VocabId(ACC_SCHEMA_SCOPE + 1), names).map_err(|e| e.to_string())?;
        let acc_schema = schema_for(schema)?;
        decode_document(schema, &acc_schema, payload, &vocab)
    }
}
