//! Generic acc document codec over okm's schema projection and field-name vocabulary.

use std::collections::BTreeSet;

use acc::{
    Spec, Value as AccValue, Vocab, VocabId, decode_value_with_spec, encode_value_with_spec,
};
use okm_value::{Dict, Variant};

use crate::engine::storage::VirtualStorage;
use crate::model::schema::CollectionSchema;

use super::types::{AccSchema, acc_to_declared, declared_names, declared_to_acc};
use super::ACC_SCHEMA_SCOPE;

fn variant_to_acc(v: &Variant) -> Result<AccValue, String> {
    Ok(match v {
        Variant::Uint(x) => AccValue::Uint(*x),
        Variant::Int(x) => AccValue::Int(*x),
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
        AccValue::Int(i) => Variant::Int(*i),
        AccValue::Uint(u) => Variant::Uint(*u),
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

/// Encode a full document map (declared + dynamic names) against the field-name
/// vocabulary at `header`. Dynamic names are interned through `store` (a batch on
/// the write path); the vocabulary is assembled from the ids actually used so a
/// batch store never has to scan.
pub(crate) fn encode_document_store<S: VirtualStorage + ?Sized>(
    store: &S,
    header: &[u8],
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    doc: &Dict,
) -> Result<Vec<u8>, String> {
    let mut names = BTreeSet::new();
    collect_dynamic_names(schema, doc, &mut names);
    if names.is_empty() {
        let mut vocab = Vocab::new(VocabId(ACC_SCHEMA_SCOPE + 1));
        return encode_document(schema, acc_schema, doc, &mut vocab);
    }
    let mut cache = crate::model::obj_vocab::Vocabulary::<u16>::new();
    let mut door = crate::model::obj_vocab::Faces::<_, crate::model::obj_vocab::FieldNameId>::new(
        store,
        header,
        crate::model::obj_vocab::FIELD_VOCAB,
    );
    let mut max_id: Option<u16> = None;
    for name in names {
        let id = cache.ensure(&mut door, &name).map_err(|e| e.to_string())?;
        max_id = Some(max_id.map_or(id, |m| m.max(id)));
    }
    let max_id = max_id.unwrap_or(0);
    let mut names_by_id = Vec::with_capacity(usize::from(max_id) + 1);
    for id in 0..=max_id {
        let name = cache
            .name_of(&mut door, id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("okm v2: field vocabulary has no id {id}"))?;
        names_by_id.push(name);
    }
    let mut vocab = Vocab::from_names(VocabId(ACC_SCHEMA_SCOPE + 1), names_by_id)
        .map_err(|e| e.to_string())?;
    encode_document(schema, acc_schema, doc, &mut vocab)
}

/// Decode a full document map (declared + dynamic names) using the field-name
/// vocabulary at `header`.
pub(crate) fn decode_document_store<S: VirtualStorage + ?Sized>(
    store: &S,
    header: &[u8],
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    bytes: &[u8],
) -> Result<Dict, String> {
    let vocab = load_name_vocab(store, header)?;
    decode_document(schema, acc_schema, bytes, &vocab)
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
    if matches!(acc_schema.root, Spec::Variant) {
        let mut pairs = Vec::with_capacity(doc.len());
        for (name, value) in doc.iter() {
            pairs.push((name.clone(), variant_to_acc(value)?));
        }
        return encode_value_with_spec(&acc_schema.root, &AccValue::Map(pairs), Some(&*vocab))
            .map_err(|e| e.to_string());
    }
    let declared = declared_names(schema);
    let mut filled = doc.clone();
    crate::decode::fill_schema_defaults(schema, &mut filled);
    let mut row: Vec<(String, AccValue)> =
        Vec::with_capacity(schema.hot_fields.len() + schema.cold_fields.len() + doc.len());
    for f in schema.hot_fields.iter().chain(schema.cold_fields.iter()) {
        let value = filled
            .get(&f.name)
            .ok_or_else(|| format!("okm v2: missing declared field {:?}", f.name))?;
        row.push((f.name.clone(), declared_to_acc(f, value)?));
    }
    for (name, value) in doc.iter() {
        if !declared.contains(name.as_str()) {
            row.push((name.clone(), variant_to_acc(value)?));
        }
    }
    encode_value_with_spec(&acc_schema.root, &AccValue::Map(row), Some(&*vocab))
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

pub(super) fn decode_document_with_scope(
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
    if matches!(acc_schema.root, Spec::Variant) {
        let mut out = Dict::new();
        for (name, value) in row {
            out.insert(name, acc_to_variant(&value)?);
        }
        return Ok(out);
    }
    let declared = declared_names(schema);
    let mut out = Dict::new();
    for f in schema.hot_fields.iter().chain(schema.cold_fields.iter()) {
        let Some((_, value)) = row.iter().find(|(k, _)| k == &f.name) else {
            return Err(format!(
                "okm v2: row is missing declared field {:?}",
                f.name
            ));
        };
        out.insert(f.name.clone(), acc_to_declared(f, value)?);
    }
    for (name, value) in &row {
        if declared.contains(name.as_str()) {
            continue;
        }
        if out.contains_key(name) {
            return Err(format!(
                "okm v2: dynamic name {name:?} collides with a declared field"
            ));
        }
        out.insert(name.clone(), acc_to_variant(value)?);
    }
    Ok(out)
}


fn walk_map_names(value: &Variant, out: &mut BTreeSet<String>) {
    match value {
        Variant::Map(map) => {
            for (name, item) in map.iter() {
                out.insert(name.clone());
                walk_map_names(item, out);
            }
        }
        Variant::Array(items) => {
            for item in items {
                walk_map_names(item, out);
            }
        }
        _ => {}
    }
}

/// Encode an open name-keyed map (edge attributes, cluster payloads) as one acc
/// variant document under the namespace field-name vocabulary. An empty map is
/// the empty byte slice; callers keep that sentinel.
pub fn encode_open_map<S: VirtualStorage + ?Sized>(
    store: &S,
    header: &[u8],
    map: &Dict,
) -> Result<Vec<u8>, String> {
    if map.is_empty() {
        return Ok(Vec::new());
    }
    let mut names = BTreeSet::new();
    walk_map_names(&Variant::Map(map.clone()), &mut names);
    let mut cache = crate::model::obj_vocab::Vocabulary::<u16>::new();
    let mut door = crate::model::obj_vocab::Faces::<_, crate::model::obj_vocab::FieldNameId>::new(
        store,
        header,
        crate::model::obj_vocab::FIELD_VOCAB,
    );
    let mut max_id: Option<u16> = None;
    for name in names {
        let id = cache.ensure(&mut door, &name).map_err(|e| e.to_string())?;
        max_id = Some(max_id.map_or(id, |m| m.max(id)));
    }
    let max_id = max_id.unwrap_or(0);
    let mut names_by_id = Vec::with_capacity(usize::from(max_id) + 1);
    for id in 0..=max_id {
        let name = cache
            .name_of(&mut door, id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("okm v2: field vocabulary has no id {id}"))?;
        names_by_id.push(name);
    }
    let vocab = Vocab::from_names(VocabId(ACC_SCHEMA_SCOPE + 1), names_by_id)
        .map_err(|e| e.to_string())?;
    let pairs: Vec<(String, AccValue)> = map
        .iter()
        .map(|(name, value)| Ok((name.clone(), variant_to_acc(value)?)))
        .collect::<Result<_, String>>()?;
    encode_value_with_spec(&Spec::Variant, &AccValue::Map(pairs), Some(&vocab))
        .map_err(|e| e.to_string())
}

/// Decode one acc variant document back into a name-keyed map.
pub fn decode_open_map<S: VirtualStorage + ?Sized>(
    store: &S,
    header: &[u8],
    bytes: &[u8],
) -> Result<Dict, String> {
    if bytes.is_empty() {
        return Ok(Dict::new());
    }
    let vocab = load_name_vocab(store, header)?;
    let value = decode_value_with_spec(&Spec::Variant, bytes, Some(&vocab))
        .map_err(|e| e.to_string())?;
    let AccValue::Map(pairs) = value else {
        return Err("okm v2: open map is not an acc object".to_string());
    };
    let mut out = Dict::new();
    for (name, value) in pairs {
        out.insert(name, acc_to_variant(&value)?);
    }
    Ok(out)
}

pub(super) fn collect_dynamic_names(
    schema: &CollectionSchema,
    doc: &Dict,
    out: &mut BTreeSet<String>,
) {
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

pub(super) fn load_name_vocab<S: VirtualStorage + ?Sized>(
    store: &S,
    header: &[u8],
) -> Result<Vocab, String> {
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


/// Encode a declared-field map as one merged v2 document (no dynamic names).
pub fn encode_typed_payload(
    schema: &crate::schema::CollectionSchema,
    map: &okm_value::Dict,
) -> Result<Vec<u8>, String> {
    let acc_schema = super::schema_for(schema)?;
    let mut vocab = acc::Vocab::from_names(
        acc::VocabId(super::ACC_SCHEMA_SCOPE + 1),
        Vec::<&'static str>::new(),
    )
    .map_err(|e| e.to_string())?;
    encode_document(schema, &acc_schema, map, &mut vocab)
}

/// Decode one merged v2 document into its declared-field map (no dynamic vocab).
pub fn decode_typed_payload(
    schema: &crate::schema::CollectionSchema,
    payload: &[u8],
) -> Result<okm_value::Dict, String> {
    let acc_schema = super::schema_for(schema)?;
    let vocab = acc::Vocab::from_names(
        acc::VocabId(super::ACC_SCHEMA_SCOPE + 1),
        Vec::<&'static str>::new(),
    )
    .map_err(|e| e.to_string())?;
    decode_document(schema, &acc_schema, payload, &vocab)
}
