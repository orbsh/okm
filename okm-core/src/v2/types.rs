//! okm-owned acc type extension and schema projection for acc v10.
//!
//! This is the boundary between okm field types and acc. Declared field types map onto acc's
//! native schema kinds (fixed-width integers, wrappers, strings, bytes, lists/maps, variant);
//! acc owns the wire encoding. okm keeps its semantic `Variant` tree and the `CollectionSchema`
//! source of truth: types, defaults, indexes and PLAN. Only `Vector` stays an opaque okm frame
//! (`Spec::Bytes`) because acc has no fixed-count vector cell yet.

use std::collections::HashSet;

use acc::{Decode, Encode, Field, Reader, SchemaVocab, Spec, Value as AccValue, VocabId, Writer};
use okm_value::Variant;

use crate::model::field::FieldType;
use crate::model::meta::TableMeta;
use crate::model::schema::{CollectionSchema, FieldSchema};

use super::{ACC_SCHEMA_META, ACC_SCHEMA_SCOPE};

/// The acc schema derived from one okm `CollectionSchema` and its scope.
#[derive(Clone, Debug)]
pub struct AccSchema {
    pub root: Spec,
    pub scope: VocabId,
}

fn acc_field(name: &str, ty: Spec) -> Field {
    Field {
        name: name.to_string(),
        ty,
        optional: false,
    }
}

fn spec_for_field(f: &FieldSchema) -> Result<Spec, String> {
    Ok(match f.ty {
        FieldType::U8 => Spec::U8,
        FieldType::U16 => Spec::U16,
        FieldType::U32 => Spec::U32,
        FieldType::U64 => Spec::U64,
        FieldType::FixedBytes => {
            if f.width == 0 {
                return Err(format!("okm v2: FixedBytes field {:?} has width 0", f.name));
            }
            Spec::FixedBytes(f.width)
        }
        FieldType::Str => Spec::Str,
        FieldType::Bytes => Spec::Bytes,
        FieldType::VarInt => Spec::Vint(8),
        FieldType::Quant(p) => Spec::Quant(
            u8::try_from(p)
                .map_err(|_| format!("okm v2: Quant precision {p} for {:?} exceeds u8", f.name))?,
        ),
        FieldType::Vocab(_) => Spec::Vocab(
            u8::try_from(f.width).map_err(|_| {
                format!(
                    "okm v2: Vocab width {} for {:?} exceeds u8",
                    f.width, f.name
                )
            })?,
        ),
        FieldType::Offset(base) => Spec::Offset(base),
        FieldType::Uuid4 => Spec::Uuid4,
        FieldType::Uuid7 => Spec::Uuid7,
        FieldType::Vector(_) => Spec::Bytes,
    })
}

/// Derive the acc value schema from the canonical okm schema. A table with declared fields is
/// an open struct: declared fields use native acc kinds and the dynamic half is the root variant
/// segment. A table with no declared payload field is a bare variant root.
pub fn schema_for(schema: &CollectionSchema) -> Result<AccSchema, String> {
    let declared: Vec<&FieldSchema> = schema
        .hot_fields
        .iter()
        .chain(schema.cold_fields.iter())
        .collect();
    if declared.is_empty() {
        return Ok(AccSchema {
            root: Spec::Variant,
            scope: VocabId(ACC_SCHEMA_SCOPE),
        });
    }
    let mut fields = Vec::with_capacity(declared.len());
    for f in declared {
        fields.push(acc_field(&f.name, spec_for_field(f)?));
    }
    Ok(AccSchema {
        root: Spec::Struct { fields, open: true },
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

fn bad(f: &FieldSchema, expected: &str, got: &Variant) -> String {
    format!("okm v2: field {:?} expected {expected}, got {got:?}", f.name)
}

fn as_u8(v: &Variant) -> Option<u64> {
    match v {
        Variant::U8(x) => Some(u64::from(*x)),
        Variant::U16(x) => u8::try_from(*x).ok().map(u64::from),
        Variant::U32(x) => u8::try_from(*x).ok().map(u64::from),
        Variant::U64(x) => u8::try_from(*x).ok().map(u64::from),
        Variant::I64(x) => u8::try_from(*x).ok().map(u64::from),
        _ => None,
    }
}

fn as_u16(v: &Variant) -> Option<u64> {
    match v {
        Variant::U8(x) => Some(u64::from(*x)),
        Variant::U16(x) => Some(u64::from(*x)),
        Variant::U32(x) => u16::try_from(*x).ok().map(u64::from),
        Variant::U64(x) => u16::try_from(*x).ok().map(u64::from),
        Variant::I64(x) => u16::try_from(*x).ok().map(u64::from),
        _ => None,
    }
}

fn as_u32(v: &Variant) -> Option<u64> {
    match v {
        Variant::U8(x) => Some(u64::from(*x)),
        Variant::U16(x) => Some(u64::from(*x)),
        Variant::U32(x) => Some(u64::from(*x)),
        Variant::U64(x) => u32::try_from(*x).ok().map(u64::from),
        Variant::I64(x) => u32::try_from(*x).ok().map(u64::from),
        _ => None,
    }
}

fn as_u64(v: &Variant) -> Option<u64> {
    match v {
        Variant::U8(x) => Some(u64::from(*x)),
        Variant::U16(x) => Some(u64::from(*x)),
        Variant::U32(x) => Some(u64::from(*x)),
        Variant::U64(x) => Some(*x),
        // A signed declaration (i64 / Reverse<i64>) lowers through the same 8-byte slot as its
        // two's-complement bit pattern; the logical I64 is restored by the derive bridge.
        Variant::I64(x) => Some(*x as u64),
        _ => None,
    }
}

fn vocab_id(v: &Variant, width: usize) -> Option<AccValue> {
    if width == 0 {
        return None;
    }
    let bytes = match v {
        Variant::U8(x) => vec![*x],
        Variant::U16(x) => x.to_be_bytes().to_vec(),
        Variant::U32(x) => x.to_be_bytes().to_vec(),
        Variant::U64(x) => x.to_be_bytes().to_vec(),
        Variant::Bytes(b) if b.len() == width => return Some(AccValue::Bytes(b.clone())),
        _ => return None,
    };
    if width > 8 || bytes.len() < width {
        return None;
    }
    let mut id = 0u64;
    for b in &bytes[bytes.len() - width..] {
        id = (id << 8) | u64::from(*b);
    }
    Some(AccValue::Uint(id))
}

/// Convert an okm logical field value into the native acc value its projected spec expects.
pub(super) fn declared_to_acc(f: &FieldSchema, v: &Variant) -> Result<AccValue, String> {
    match f.ty {
        FieldType::U8 => as_u8(v).map(AccValue::Uint).ok_or_else(|| bad(f, "U8", v)),
        FieldType::U16 => as_u16(v)
            .map(AccValue::Uint)
            .ok_or_else(|| bad(f, "U16", v)),
        FieldType::U32 => as_u32(v)
            .map(AccValue::Uint)
            .ok_or_else(|| bad(f, "U32", v)),
        FieldType::U64 => as_u64(v)
            .map(AccValue::Uint)
            .ok_or_else(|| bad(f, "U64", v)),
        FieldType::FixedBytes => match v {
            Variant::Bytes(b) if b.len() == f.width => Ok(AccValue::Bytes(b.clone())),
            _ => Err(bad(f, "FixedBytes", v)),
        },
        FieldType::Str => match v {
            Variant::Str(s) => Ok(AccValue::Str(s.clone())),
            _ => Err(bad(f, "Str", v)),
        },
        FieldType::Bytes => match v {
            Variant::Bytes(b) => Ok(AccValue::Bytes(b.clone())),
            Variant::Str(s) => Ok(AccValue::Bytes(s.as_bytes().to_vec())),
            _ => Err(bad(f, "Bytes", v)),
        },
        FieldType::VarInt => match v {
            Variant::U64(x) => Ok(AccValue::Uint(*x)),
            _ => Err(bad(f, "VarInt as U64", v)),
        },
        FieldType::Quant(p) => match v {
            Variant::F64(x) => Ok(AccValue::Int(crate::quantize(*x, p))),
            _ => Err(bad(f, "F64 (Quant)", v)),
        },
        FieldType::Vocab(_) => vocab_id(v, f.width).ok_or_else(|| bad(f, "Vocab id", v)),
        FieldType::Offset(_) => match v {
            Variant::I64(x) => Ok(AccValue::Int(*x)),
            _ => Err(bad(f, "I64 (Offset)", v)),
        },
        FieldType::Uuid4 | FieldType::Uuid7 => match v {
            Variant::Bytes(b) if b.len() == 16 => Ok(AccValue::Bytes(b.clone())),
            _ => Err(bad(f, "16-byte uuid", v)),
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
                        return Err(format!("count {got} violates the #[ok_len({n})] contract"));
                    }
                }
                Ok(AccValue::Bytes(b.clone()))
            }
            _ => Err(bad(f, "Vector frame bytes", v)),
        },
    }
}

/// Convert a native acc field value back into the okm logical `Variant`.
pub(super) fn acc_to_declared(f: &FieldSchema, v: &AccValue) -> Result<Variant, String> {
    let wrong = |expected: &str| format!("okm v2: field {:?} expected {expected} from acc", f.name);
    match f.ty {
        FieldType::U8 => match v {
            AccValue::Uint(u) => u8::try_from(*u).map(Variant::U8).map_err(|_| wrong("u8")),
            _ => Err(wrong("U8")),
        },
        FieldType::U16 => match v {
            AccValue::Uint(u) => u16::try_from(*u)
                .map(Variant::U16)
                .map_err(|_| wrong("u16")),
            _ => Err(wrong("U16")),
        },
        FieldType::U32 => match v {
            AccValue::Uint(u) => u32::try_from(*u)
                .map(Variant::U32)
                .map_err(|_| wrong("u32")),
            _ => Err(wrong("U32")),
        },
        FieldType::U64 => match v {
            AccValue::Uint(u) => Ok(Variant::U64(*u)),
            _ => Err(wrong("U64")),
        },
        FieldType::FixedBytes => match v {
            AccValue::Bytes(b) if b.len() == f.width => Ok(Variant::Bytes(b.clone())),
            _ => Err(wrong("FixedBytes")),
        },
        FieldType::Str => match v {
            AccValue::Str(s) => Ok(Variant::Str(s.clone())),
            _ => Err(wrong("Str")),
        },
        FieldType::Bytes => match v {
            AccValue::Bytes(b) => Ok(Variant::Bytes(b.clone())),
            _ => Err(wrong("Bytes")),
        },
        FieldType::VarInt => match v {
            AccValue::Uint(u) => Ok(Variant::U64(*u)),
            _ => Err(wrong("VarInt")),
        },
        FieldType::Quant(p) => match v {
            AccValue::Int(scaled) => Ok(Variant::F64(crate::dequantize(*scaled, p))),
            _ => Err(wrong("Quant")),
        },
        FieldType::Vocab(_) => match v {
            AccValue::Uint(u) => {
                let full = u.to_be_bytes();
                let width = f.width;
                if width == 0 || width > full.len() {
                    return Err(wrong("Vocab width"));
                }
                Ok(Variant::Bytes(full[full.len() - width..].to_vec()))
            }
            AccValue::Bytes(b) if b.len() == f.width => Ok(Variant::Bytes(b.clone())),
            _ => Err(wrong("Vocab id")),
        },
        FieldType::Offset(_) => match v {
            AccValue::Int(x) => Ok(Variant::I64(*x)),
            _ => Err(wrong("Offset")),
        },
        FieldType::Uuid4 | FieldType::Uuid7 => match v {
            AccValue::Bytes(b) if b.len() == 16 => Ok(Variant::Bytes(b.clone())),
            _ => Err(wrong("16-byte uuid")),
        },
        FieldType::Vector(_) => match v {
            AccValue::Bytes(b) => Ok(Variant::Bytes(b.clone())),
            _ => Err(wrong("Vector frame bytes")),
        },
    }
}
