//! Key decoding and schema defaults; row values are acc wire 11 documents (see `v2`).

use crate::field::FieldType;
use crate::schema::CollectionSchema;
use okm_value::{CodecError, Dict, Variant};

/// Inside a decode walk the tree reads better under its short name; it is the
/// one value vocabulary the crate has (ADR-0056 §8).
use Variant as Value;

/// Decode the key bytes into the value map (fields at their static
/// offsets; nested segments would recurse — v1 keys are flat).
pub fn decode_key(schema: &CollectionSchema, bytes: &[u8]) -> Result<Dict, CodecError> {
    if bytes.len() < schema.key_len {
        return Err(CodecError::Truncated {
            field: "<key>".into(),
            needed: schema.key_len,
            got: bytes.len(),
        });
    }
    let mut out = Dict::new();
    for f in &schema.key_fields {
        let raw = &bytes[f.offset..f.offset + f.width];
        out.insert(
            f.name.clone(),
            decode_fixed(f.name.clone(), f.ty, f.width, raw)?,
        );
    }
    Ok(out)
}

/// Fill every declared payload field the map does not carry with the schema's
/// default: the exported literal when `CollectionSchema` has one, else the
/// kind's zero image (a `Vector` gets an empty frame, a `Vocab` a zero id).
///
/// ONE definition for every schema-driven whole-document rewrite that may name
/// only some declared fields: a map that skips a field takes the schema's
/// default, because the stored document is positional and a half row cannot be
/// encoded. The same default answers dynamic reads and the merged `replace` arm.
pub fn fill_schema_defaults(schema: &CollectionSchema, out: &mut Dict) {
    for f in schema.hot_fields.iter().chain(schema.cold_fields.iter()) {
        if out.contains_key(&f.name) {
            continue;
        }
        let v = match &f.default {
            Some(crate::schema::DefaultValue::U64(x)) => Value::Uint(*x),
            Some(crate::schema::DefaultValue::I64(x)) => Value::Int(*x),
            Some(crate::schema::DefaultValue::F64(x)) => Value::F64(*x),
            Some(crate::schema::DefaultValue::Bool(x)) => Value::Bool(*x),
            Some(crate::schema::DefaultValue::Str(x)) => Value::Str(x.clone()),
            Some(crate::schema::DefaultValue::ZeroBytes(n)) => Value::Bytes(vec![0; *n]),
            None => match f.ty {
                FieldType::U8 => Value::Uint(0),
                FieldType::U16 => Value::Uint(0),
                FieldType::U32 => Value::Uint(0),
                FieldType::U64 => Value::Uint(0),
                // The zero IMAGE of a wrapper kind is not logical zero: an
                // absent `Offset` field decodes from a zeroed u32 to `base`,
                // so the default must be `base` or a version migration would
                // invent a different value than the typed reader's.
                FieldType::Offset(base) => Value::Int(base),
                FieldType::Quant(_) => Value::F64(0.0),
                FieldType::VarInt => Value::Uint(0),
                FieldType::Str => Value::Str(String::new()),
                FieldType::Bytes => Value::Bytes(vec![0; f.width]),
                FieldType::FixedBytes => Value::Bytes(vec![0; f.width]),
                // Zero is not a uuid either, but an absent uuid field decodes to the zero image the
                // typed reader would produce; a caller that needs validity must look at the value.
                FieldType::Uuid4 | FieldType::Uuid7 => Value::Bytes(vec![0; 16]),
                // ADR-0032: absent Vocab field → a zero id image of the declared
                // width; `resolve_vocab_labels` turns it into a label when the
                // vocabulary has id 0.
                FieldType::Vocab(_) => Value::Bytes(vec![0; f.width]),
                // Vector default = empty frame (count 0) — the natural
                // default for a variable-length list.
                FieldType::Vector(_) => Value::Bytes(vec![0, 0, 0, 0]),
            },
        };
        out.insert(f.name.clone(), v);
    }
}

pub fn decode_fixed(
    name: String,
    ty: FieldType,
    width: usize,
    raw: &[u8],
) -> Result<Value, CodecError> {
    let need = |got: usize| CodecError::Truncated {
        field: name.clone(),
        needed: width,
        got,
    };
    Ok(match ty {
        FieldType::U8 => Value::Uint(u64::from(*raw.first().ok_or_else(|| need(raw.len()))?)),
        FieldType::U16 => Value::Uint(u64::from(u16::from_be_bytes(
            raw.try_into().map_err(|_| need(raw.len()))?,
        ))),
        FieldType::U32 => Value::Uint(u64::from(u32::from_be_bytes(
            raw.try_into().map_err(|_| need(raw.len()))?,
        ))),
        FieldType::U64 => Value::Uint(u64::from_be_bytes(
            raw.try_into().map_err(|_| need(raw.len()))?,
        )),
        FieldType::FixedBytes => Value::Bytes(raw.to_vec()),
        // A uuid is 16 raw bytes on the wire; the text form is the edge's business.
        FieldType::Uuid4 | FieldType::Uuid7 => {
            let raw = raw.get(..16).ok_or_else(|| need(raw.len()))?;
            Value::Bytes(raw.to_vec())
        }
        // Wrapper kinds: the wire is not the value. `Quant` is fixed point —
        // /10^P gives the f64 the column type promises; `Offset` is biased by
        // the schema's base. Both are 8/4 bytes wide, so both can be hot, and
        // before this arm existed the whole ROW failed to decode.
        FieldType::Quant(p) => Value::F64(crate::dequantize(
            i64::from_be_bytes(raw.try_into().map_err(|_| need(raw.len()))?),
            p,
        )),
        FieldType::Offset(base) => Value::Int(
            base + u32::from_be_bytes(raw.try_into().map_err(|_| need(raw.len()))?) as i64,
        ),
        // ADR-0032: the id in the field's data vocabulary, handed out as raw
        // bytes — `resolve_vocab_labels` (store-aware, run by the collection)
        // replaces it with the label. This decoder has no store, so it never
        // invents one.
        FieldType::Vocab(_) => Value::Bytes(raw.to_vec()),
        // Str/Bytes are cold-only; hot segment never carries them (width 0).
        // Vector is hot-capable but decoded via its own arm below — the
        // generic fixed walk treats it as raw bytes.
        FieldType::Vector(_) => Value::Bytes(raw.to_vec()), // frame payload as-is
        FieldType::Str | FieldType::Bytes | FieldType::VarInt => {
            return Err(CodecError::TypeMismatch {
                field: name,
                expected: "hot-capable fixed-width kind",
            });
        }
    })
}
