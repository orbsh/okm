//! Generic acc document codec over okm's schema projection and field-name vocabulary.

use std::collections::BTreeSet;

use acc::{
    Spec, Value as AccValue, Vocab, VocabId, decode_value_with_spec, encode_value_with_spec,
};
use okm_value::{Dict, Variant};

use crate::engine::storage::VirtualStorage;
use crate::model::schema::CollectionSchema;

use super::types::{AccSchema, declared_names, decode_declared_value, encode_declared_value};
use super::{ACC_SCHEMA_SCOPE, DYNAMIC_FIELD};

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
