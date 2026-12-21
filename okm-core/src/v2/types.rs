//! okm-owned acc type extension and schema projection.
//!
//! This is the boundary between okm field types and acc: okm maps every declared type to
//! acc's transparent `Spec::Bytes(Some(width))` / `Spec::Bytes(None)` and owns the exact byte
//! payload semantics; acc core knows none of okm's types. Adding or changing an okm field type
//! stops here; changing acc's generic schema/value format stops in acc only.

use std::collections::HashSet;

use acc::{Decode, Encode, Field, Reader, SchemaVocab, Spec, VocabId, Writer};
use okm_value::Variant;

use crate::model::field::FieldType;
use crate::model::meta::TableMeta;
use crate::model::schema::{CollectionSchema, FieldSchema};

use super::{ACC_SCHEMA_META, ACC_SCHEMA_SCOPE, DYNAMIC_FIELD};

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

pub(super) fn declared_names(schema: &CollectionSchema) -> HashSet<&str> {
    schema
        .hot_fields
        .iter()
        .chain(schema.cold_fields.iter())
        .map(|f| f.name.as_str())
        .collect()
}

pub(super) fn encode_declared_value(f: &FieldSchema, v: &Variant) -> Result<Vec<u8>, String> {
    let ty = f.ty;
    let bad = |what: &str| format!("okm v2: field {:?} expected {what}, got {v:?}", f.name);
    match ty {
        FieldType::U8 => match v {
            Variant::U8(x) => Ok(vec![*x]),
            Variant::U16(x) => u8::try_from(*x).map(|x| vec![x]).map_err(|_| bad("U8")),
            Variant::U32(x) => u8::try_from(*x).map(|x| vec![x]).map_err(|_| bad("U8")),
            Variant::U64(x) => u8::try_from(*x).map(|x| vec![x]).map_err(|_| bad("U8")),
            Variant::I64(x) => i8::try_from(*x)
                .map(|x| vec![x as u8])
                .map_err(|_| bad("U8")),
            _ => Err(bad("U8")),
        },
        FieldType::U16 => match v {
            Variant::U16(x) => Ok(x.to_be_bytes().to_vec()),
            Variant::U8(x) => Ok((*x as u16).to_be_bytes().to_vec()),
            Variant::U32(x) => u16::try_from(*x).map(|x| x.to_be_bytes().to_vec()).map_err(|_| bad("U16")),
            Variant::U64(x) => u16::try_from(*x).map(|x| x.to_be_bytes().to_vec()).map_err(|_| bad("U16")),
            Variant::I64(x) => i16::try_from(*x).map(|x| (x as u16).to_be_bytes().to_vec()).map_err(|_| bad("U16")),
            _ => Err(bad("U16")),
        },
        FieldType::U32 => match v {
            Variant::U32(x) => Ok(x.to_be_bytes().to_vec()),
            Variant::U8(x) => Ok((*x as u32).to_be_bytes().to_vec()),
            Variant::U16(x) => Ok((*x as u32).to_be_bytes().to_vec()),
            Variant::U64(x) => u32::try_from(*x).map(|x| x.to_be_bytes().to_vec()).map_err(|_| bad("U32")),
            Variant::I64(x) => i32::try_from(*x).map(|x| (x as u32).to_be_bytes().to_vec()).map_err(|_| bad("U32")),
            _ => Err(bad("U32")),
        },
        FieldType::U64 => match v {
            Variant::U64(x) => Ok(x.to_be_bytes().to_vec()),
            Variant::U8(x) => Ok((*x as u64).to_be_bytes().to_vec()),
            Variant::U16(x) => Ok((*x as u64).to_be_bytes().to_vec()),
            Variant::U32(x) => Ok((*x as u64).to_be_bytes().to_vec()),
            Variant::I64(x) => Ok((*x as u64).to_be_bytes().to_vec()),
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
            Variant::U16(x) => {
                let b = x.to_be_bytes();
                if f.width <= 2 { Ok(b[2 - f.width..].to_vec()) } else { Err(bad("Vocab id width")) }
            }
            Variant::U32(x) => {
                let b = x.to_be_bytes();
                if f.width <= 4 { Ok(b[4 - f.width..].to_vec()) } else { Err(bad("Vocab id width")) }
            }
            Variant::U64(x) => {
                let b = x.to_be_bytes();
                if f.width <= 8 { Ok(b[8 - f.width..].to_vec()) } else { Err(bad("Vocab id width")) }
            }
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
            Variant::Bytes(b) => {
                if let Some(n) = f.expect_len {
                    let got = if b.len() >= 4 {
                        u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize
                    } else {
                        usize::MAX
                    };
                    if got != n {
                        return Err(format!(
                            "count {got} violates the #[ok_len({n})] contract"
                        ));
                    }
                }
                Ok(b.clone())
            }
            _ => Err(bad("Vector frame bytes")),
        },
    }
}

pub(super) fn decode_declared_value(f: &FieldSchema, raw: &[u8]) -> Result<Variant, String> {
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
