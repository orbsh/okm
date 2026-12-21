//! v2 value encoding experiment (branch `v2` only).
//!
//! One document is one acc value: declared fields are transparent fixed/variable byte cells
//! (`Spec::Bytes`), the dynamic half is an acc `Dynamic` cell whose names use the okm field-name
//! vocabulary as the acc map-key scope. The acc schema lives in the untouched meta face 0x1F as
//! a separate entry (`acc_schema`), serialized as `SchemaVocab` entries; the existing `schema`
//! entry stays the source for `CollectionSchema` and PLAN generation. Rows carry no schema bytes;
//! keys and slot/face layout are unchanged. The two document APIs are merged into one flat `Dict`.

use std::collections::{BTreeSet, HashSet};

use acc::{
    Decode, Encode, Field, Reader, SchemaVocab, Spec, Value as AccValue, Vocab, VocabId, Writer,
    decode_value_with_spec, encode_value_with_spec,
};
use okm_value::{Dict, Variant};

use crate::engine::storage::VirtualStorage;
use crate::model::field::FieldType;
use crate::model::meta::TableMeta;
use crate::model::schema::{CollectionSchema, FieldSchema};

/// The meta-face entry holding the acc schema vocabulary (the meta face itself is unchanged).
pub const ACC_SCHEMA_META: &str = "acc_schema";
/// The schema-vocabulary scope and root id used by the row codec.
pub const ACC_SCHEMA_SCOPE: u64 = 1;
/// The reserved struct field that carries the dynamic half. A declared field with this name is
/// refused rather than silently colliding.
pub const DYNAMIC_FIELD: &str = "__okm_dynamic__";

/// The acc schema derived from one okm `CollectionSchema` and its scope.
#[derive(Clone, Debug)]
pub struct AccSchema {
    pub root: Spec,
    pub scope: VocabId,
}

fn acc_field(name: &str, ty: Spec, optional: bool) -> Field {
    Field {
        name: name.to_string(),
        ty,
        optional,
    }
}

/// Derive the acc value schema from the canonical okm schema: hot fields are fixed-width byte
/// cells, cold fields are variable-length byte cells, and one optional dynamic cell closes the
/// struct. okm's `CollectionSchema` stays the semantic source (types, defaults, PLAN).
pub fn schema_for(schema: &CollectionSchema) -> Result<AccSchema, String> {
    // A table with no declared payload field is a dynamic-only table: its root value is a
    // dynamic acc map whose keys are the okm field-name vocabulary directly (no wrapper
    // struct, no presence bitmap).
    if schema.hot_fields.is_empty() && schema.cold_fields.is_empty() {
        return Ok(AccSchema {
            root: Spec::Dynamic,
            scope: VocabId(ACC_SCHEMA_SCOPE),
        });
    }
    let mut fields = Vec::with_capacity(schema.hot_fields.len() + schema.cold_fields.len() + 1);
    for f in &schema.hot_fields {
        fields.push(acc_field(&f.name, Spec::Bytes(Some(f.width)), false));
    }
    for f in &schema.cold_fields {
        fields.push(acc_field(&f.name, Spec::Bytes(None), false));
    }
    if fields.iter().any(|f| f.name == DYNAMIC_FIELD) {
        return Err(format!(
            "okm v2: declared field {DYNAMIC_FIELD:?} collides with the reserved dynamic field"
        ));
    }
    fields.push(acc_field(DYNAMIC_FIELD, Spec::Dynamic, true));
    Ok(AccSchema {
        root: Spec::Struct(fields),
        scope: VocabId(ACC_SCHEMA_SCOPE),
    })
}

/// Write the acc schema vocabulary into the meta face's `acc_schema` entry. `schema`, `version`,
/// `faces` and every other meta name stay untouched.
pub fn install_schema(
    meta: &mut TableMeta,
    schema: &CollectionSchema,
) -> Result<AccSchema, String> {
    let acc_schema = schema_for(schema)?;
    let vocab = SchemaVocab::from_specs(acc_schema.scope, [acc_schema.root.clone()])
        .map_err(|e| e.to_string())?;
    let mut w = Writer::new();
    w.put_usize(vocab.len());
    for id in 1..=vocab.len() as u64 {
        let spec = vocab
            .get(id)
            .ok_or_else(|| format!("okm v2: missing schema entry {id}"))?;
        spec.encode(&mut w).map_err(|e| e.to_string())?;
    }
    meta.set(ACC_SCHEMA_META, w.into_vec());
    Ok(acc_schema)
}

/// Load the acc schema vocabulary from the meta face.
pub fn load_schema(meta: &TableMeta) -> Result<AccSchema, String> {
    let bytes = meta
        .get(ACC_SCHEMA_META)
        .ok_or_else(|| format!("okm v2: meta has no {ACC_SCHEMA_META:?} entry"))?;
    let mut r = Reader::new(bytes);
    let count = r.get_usize().map_err(|e| e.to_string())?;
    let mut specs = Vec::with_capacity(count);
    for _ in 0..count {
        specs.push(Spec::decode(&mut r).map_err(|e| e.to_string())?);
    }
    r.finish().map_err(|e| e.to_string())?;
    let scope = VocabId(ACC_SCHEMA_SCOPE);
    let vocab = SchemaVocab::from_specs(scope, specs).map_err(|e| e.to_string())?;
    let root = vocab
        .get(1)
        .cloned()
        .ok_or_else(|| "okm v2: acc schema vocabulary has no root entry".to_string())?;
    Ok(AccSchema { root, scope })
}

fn declared_names(schema: &CollectionSchema) -> HashSet<&str> {
    schema
        .hot_fields
        .iter()
        .chain(schema.cold_fields.iter())
        .map(|f| f.name.as_str())
        .collect()
}

fn encode_declared_value(f: &FieldSchema, v: &Variant) -> Result<Vec<u8>, String> {
    let ty = f.ty;
    let bad = |what: &str| format!("okm v2: field {:?} expected {what}, got {v:?}", f.name);
    match ty {
        FieldType::U8 => match v {
            Variant::U8(x) => Ok(vec![*x]),
            _ => Err(bad("U8")),
        },
        FieldType::U16 => match v {
            Variant::U16(x) => Ok(x.to_be_bytes().to_vec()),
            _ => Err(bad("U16")),
        },
        FieldType::U32 => match v {
            Variant::U32(x) => Ok(x.to_be_bytes().to_vec()),
            _ => Err(bad("U32")),
        },
        FieldType::U64 => match v {
            Variant::U64(x) => Ok(x.to_be_bytes().to_vec()),
            _ => Err(bad("U64")),
        },
        FieldType::FixedBytes => match v {
            Variant::Bytes(b) if b.len() == f.width => Ok(b.clone()),
            _ => Err(bad("FixedBytes")),
        },
        FieldType::Str => match v {
            Variant::Str(s) => Ok(s.as_bytes().to_vec()),
            _ => Err(bad("Str")),
        },
        FieldType::Bytes => match v {
            Variant::Bytes(b) => Ok(b.clone()),
            Variant::Str(s) => Ok(s.as_bytes().to_vec()),
            _ => Err(bad("Bytes")),
        },
        FieldType::VarInt => match v {
            Variant::U64(x) => Ok(crate::VarInt::<u64>(*x).encode()),
            _ => Err(bad("VarInt as U64")),
        },
        FieldType::Quant(p) => match v {
            Variant::F64(x) => Ok(crate::wire_to_be_bytes(crate::quantize(*x, p))),
            _ => Err(bad("F64 (Quant)")),
        },
        FieldType::Vocab(_) => match v {
            Variant::U8(x) => Ok(vec![*x]),
            Variant::Bytes(b) if b.len() == f.width => Ok(b.clone()),
            _ => Err(bad("Vocab id")),
        },
        FieldType::Offset(base) => match v {
            Variant::I64(x) => {
                let diff = x.checked_sub(base).ok_or_else(|| bad("Offset in range"))?;
                let diff = u32::try_from(diff).map_err(|_| bad("Offset in range"))?;
                Ok(diff.to_be_bytes().to_vec())
            }
            _ => Err(bad("I64 (Offset)")),
        },
        FieldType::Uuid4 | FieldType::Uuid7 => match v {
            Variant::Bytes(b) if b.len() == 16 => Ok(b.clone()),
            _ => Err(bad("16-byte uuid")),
        },
        FieldType::Vector(_) => match v {
            Variant::Bytes(b) => Ok(b.clone()),
            _ => Err(bad("Vector frame bytes")),
        },
    }
}

fn decode_declared_value(f: &FieldSchema, raw: &[u8]) -> Result<Variant, String> {
    let trunc = |need: usize| {
        format!(
            "okm v2: field {:?} needs {need} byte(s), got {}",
            f.name,
            raw.len()
        )
    };
    match f.ty {
        FieldType::U8 => {
            let x = *raw.first().ok_or_else(|| trunc(1))?;
            Ok(Variant::U8(x))
        }
        FieldType::U16 => {
            let arr: [u8; 2] = raw.try_into().map_err(|_| trunc(2))?;
            Ok(Variant::U16(u16::from_be_bytes(arr)))
        }
        FieldType::U32 => {
            let arr: [u8; 4] = raw.try_into().map_err(|_| trunc(4))?;
            Ok(Variant::U32(u32::from_be_bytes(arr)))
        }
        FieldType::U64 => {
            let arr: [u8; 8] = raw.try_into().map_err(|_| trunc(8))?;
            Ok(Variant::U64(u64::from_be_bytes(arr)))
        }
        FieldType::FixedBytes => {
            if f.width > 0 && raw.len() != f.width {
                return Err(trunc(f.width));
            }
            Ok(Variant::Bytes(raw.to_vec()))
        }
        FieldType::Str => std::str::from_utf8(raw)
            .map(|s| Variant::Str(s.to_string()))
            .map_err(|e| format!("okm v2: field {:?} invalid UTF-8: {e}", f.name)),
        FieldType::Bytes => Ok(Variant::Bytes(raw.to_vec())),
        FieldType::VarInt => {
            let Some(&first) = raw.first() else {
                return Err(trunc(1));
            };
            let w = crate::prefix_width(first);
            if raw.len() != w {
                return Err(trunc(w));
            }
            Ok(Variant::U64(crate::VarInt::<u64>::decode(raw).0))
        }
        FieldType::Quant(p) => {
            let arr: [u8; 8] = raw.try_into().map_err(|_| trunc(8))?;
            Ok(Variant::F64(crate::dequantize(i64::from_be_bytes(arr), p)))
        }
        FieldType::Vocab(_) => Ok(Variant::Bytes(raw.to_vec())),
        FieldType::Offset(base) => {
            let arr: [u8; 4] = raw.try_into().map_err(|_| trunc(4))?;
            Ok(Variant::I64(base + u32::from_be_bytes(arr) as i64))
        }
        FieldType::Uuid4 | FieldType::Uuid7 => {
            if raw.len() != 16 {
                return Err(trunc(16));
            }
            Ok(Variant::Bytes(raw.to_vec()))
        }
        FieldType::Vector(_) => Ok(Variant::Bytes(raw.to_vec())),
    }
}

fn variant_to_acc(v: &Variant) -> Result<AccValue, String> {
    Ok(match v {
        Variant::U8(x) => AccValue::Uint(u64::from(*x)),
        Variant::U16(x) => AccValue::Uint(u64::from(*x)),
        Variant::U32(x) => AccValue::Uint(u64::from(*x)),
        Variant::U64(x) => AccValue::Uint(*x),
        Variant::I64(x) => AccValue::Int(*x),
        Variant::F64(x) => {
            if !x.is_finite() {
                return Err(format!("okm v2: non-finite float {x} in dynamic value"));
            }
            AccValue::Float(*x)
        }
        Variant::Str(s) => AccValue::Str(s.clone()),
        Variant::Bytes(b) => AccValue::Bytes(b.clone()),
        Variant::Bool(b) => AccValue::Bool(*b),
        Variant::Null => AccValue::Null,
        Variant::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(variant_to_acc(item)?);
            }
            AccValue::List(out)
        }
        Variant::Map(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, item) in map.iter() {
                out.push((k.clone(), variant_to_acc(item)?));
            }
            AccValue::Map(out)
        }
    })
}

fn acc_to_variant(v: &AccValue) -> Result<Variant, String> {
    Ok(match v {
        AccValue::Null => Variant::Null,
        AccValue::Bool(b) => Variant::Bool(*b),
        AccValue::Int(i) => Variant::I64(*i),
        AccValue::Uint(u) => Variant::U64(*u),
        AccValue::Float(f) => Variant::F64(*f),
        AccValue::Str(s) => Variant::Str(s.clone()),
        AccValue::Bytes(b) => Variant::Bytes(b.clone()),
        AccValue::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(acc_to_variant(item)?);
            }
            Variant::Array(out)
        }
        AccValue::Map(pairs) => {
            let mut dict = Dict::new();
            for (k, item) in pairs {
                dict.insert(k.clone(), acc_to_variant(item)?);
            }
            Variant::Map(dict)
        }
    })
}

/// Encode one document (declared + dynamic names, one flat map) as one acc value. The caller
/// supplies the dynamic-name vocabulary scope (in okm the field-name dictionary is that table);
/// faces whose values are missing take the okm schema defaults, matching the dynamic reader.
pub fn encode_document(
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    doc: &Dict,
    vocab: &mut Vocab,
) -> Result<Vec<u8>, String> {
    if matches!(acc_schema.root, Spec::Dynamic) {
        let mut pairs = Vec::with_capacity(doc.len());
        for (name, value) in doc.iter() {
            pairs.push((name.clone(), variant_to_acc(value)?));
        }
        return encode_value_with_spec(&acc_schema.root, &AccValue::Map(pairs), Some(vocab))
            .map_err(|e| e.to_string());
    }
    let declared = declared_names(schema);
    let mut filled = doc.clone();
    crate::decode::fill_schema_defaults(schema, &mut filled);
    let mut row: Vec<(String, AccValue)> =
        Vec::with_capacity(schema.hot_fields.len() + schema.cold_fields.len() + 1);
    for f in schema.hot_fields.iter().chain(schema.cold_fields.iter()) {
        let value = filled
            .get(&f.name)
            .ok_or_else(|| format!("okm v2: missing declared field {:?}", f.name))?;
        let raw = encode_declared_value(f, value)?;
        row.push((f.name.clone(), AccValue::Bytes(raw)));
    }
    let mut dynamic = Vec::new();
    for (name, value) in doc.iter() {
        if !declared.contains(name.as_str()) {
            dynamic.push((name.clone(), variant_to_acc(value)?));
        }
    }
    if !dynamic.is_empty() {
        row.push((DYNAMIC_FIELD.to_string(), AccValue::Map(dynamic)));
    }
    encode_value_with_spec(&acc_schema.root, &AccValue::Map(row), Some(vocab))
        .map_err(|e| e.to_string())
}

/// Decode one document: declared fields in schema order followed by dynamic fields in wire
/// insertion order. The result is the single merged document map.
pub fn decode_document(
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    bytes: &[u8],
    vocab: &Vocab,
) -> Result<Dict, String> {
    decode_document_with_scope(schema, acc_schema, bytes, Some(vocab))
}

fn decode_document_with_scope(
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    bytes: &[u8],
    vocab: Option<&Vocab>,
) -> Result<Dict, String> {
    let value =
        decode_value_with_spec(&acc_schema.root, bytes, vocab).map_err(|e| e.to_string())?;
    let AccValue::Map(row) = value else {
        return Err("okm v2: row is not an acc object".to_string());
    };
    if matches!(acc_schema.root, Spec::Dynamic) {
        let mut out = Dict::new();
        for (name, value) in row {
            out.insert(name, acc_to_variant(&value)?);
        }
        return Ok(out);
    }
    let mut out = Dict::new();
    for f in schema.hot_fields.iter().chain(schema.cold_fields.iter()) {
        let Some((_, AccValue::Bytes(raw))) = row.iter().find(|(k, _)| k == &f.name) else {
            return Err(format!(
                "okm v2: row is missing declared field {:?}",
                f.name
            ));
        };
        let value = decode_declared_value(f, raw)?;
        out.insert(f.name.clone(), value);
    }
    if let Some((_, dynamic)) = row.iter().find(|(k, _)| k == DYNAMIC_FIELD) {
        let AccValue::Map(pairs) = dynamic else {
            return Err("okm v2: dynamic cell is not an acc object".to_string());
        };
        for (name, value) in pairs {
            if out.contains_key(name) {
                return Err(format!(
                    "okm v2: dynamic name {name:?} collides with a declared field"
                ));
            }
            out.insert(name.clone(), acc_to_variant(value)?);
        }
    }
    Ok(out)
}

fn collect_dynamic_names(schema: &CollectionSchema, doc: &Dict, out: &mut BTreeSet<String>) {
    fn walk(value: &Variant, out: &mut BTreeSet<String>) {
        match value {
            Variant::Map(map) => {
                for (name, item) in map.iter() {
                    out.insert(name.clone());
                    walk(item, out);
                }
            }
            Variant::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            _ => {}
        }
    }
    let declared = declared_names(schema);
    for (name, value) in doc.iter() {
        if !declared.contains(name.as_str()) {
            out.insert(name.clone());
            walk(value, out);
        }
    }
}

fn load_name_vocab<S: VirtualStorage + ?Sized>(store: &S, header: &[u8]) -> Result<Vocab, String> {
    let mut prefix = header.to_vec();
    crate::model::index::write_slot(&mut prefix, crate::model::layout::FIELD_VOCAB_ID_SLOT);
    let mut pairs: Vec<(u16, String)> = Vec::new();
    for (suffix, label) in
        crate::engine::storage::scan_suffix_kv(store, &prefix).map_err(|e| e.to_string())?
    {
        if suffix.len() != crate::model::layout::FIELD_VOCAB_WIDTH {
            continue;
        }
        let Ok(id_bytes) = <[u8; 2]>::try_from(suffix.as_slice()) else {
            continue;
        };
        if let Ok(name) = String::from_utf8(label) {
            pairs.push((u16::from_be_bytes(id_bytes), name));
        }
    }
    pairs.sort_by_key(|(id, _)| *id);
    let names: Vec<&str> = pairs.iter().map(|(_, name)| name.as_str()).collect();
    Vocab::from_names(VocabId(ACC_SCHEMA_SCOPE + 1), names).map_err(|e| e.to_string())
}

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
}

impl<S: VirtualStorage> V2Collection<S> {
    pub fn new(store: S, schema: CollectionSchema) -> Result<Self, String> {
        let acc_schema = schema_for(&schema)?;
        Ok(Self {
            store,
            schema,
            acc_schema,
            vocab_cache: std::cell::RefCell::new(None),
        })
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
        self.store.put(entry, value).map_err(|e| e.to_string())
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
        let mut slot = self.vocab_cache.borrow_mut();
        if slot.is_none() {
            *slot = Some(load_name_vocab(&self.store, &self.schema.ns_prefix)?);
        }
        let Some(vocab) = slot.as_ref() else {
            return Err("okm v2: vocabulary cache did not initialize".to_string());
        };
        decode_document(&self.schema, &self.acc_schema, &value, vocab).map(Some)
    }

    pub fn purge(&self, pkey: &[u8]) -> Result<bool, String> {
        let entry = pkey_entry(&self.schema, pkey)?;
        if self.store.get(&entry).map_err(|e| e.to_string())?.is_none() {
            return Ok(false);
        }
        self.store.del(&entry).map_err(|e| e.to_string())?;
        Ok(true)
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
