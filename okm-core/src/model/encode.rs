//! Key and index-segment encoding walks: schema fields in declaration order,
//! values from the map, fixed-width big-endian bytes. Row values themselves are
//! merged acc documents (ADR-0093) encoded by `v2::encode_document`.

use acc::Value as AccValue;
use crate::model::schema::CollectionSchema;
use okm_value::{CodecError, Dict, Variant as Value};

/// Encode the key from the value map: fields in schema order, BE widths.
/// Returns exactly `schema.key_len` bytes (nested segments recurse).
pub fn encode_key(schema: &CollectionSchema, values: &Dict) -> Result<Vec<u8>, CodecError> {
    let mut buf = Vec::with_capacity(schema.key_len);
    for f in &schema.key_fields {
        encode_field(f, values, &mut buf)?;
    }
    debug_assert_eq!(buf.len(), schema.key_len, "key width composition must hold");
    Ok(buf)
}

/// Encode the given schema fields (by name, in the caller's order) from
/// a value map — the general primitive behind key and index-prefix
/// encoding. All named fields must be fixed-width schema fields (key or
/// hot); variable-length kinds error (they cannot order as prefixes).
pub fn encode_fields(
    schema: &CollectionSchema,
    names: &[String],
    values: &Dict,
) -> Result<Vec<u8>, CodecError> {
    let mut buf = Vec::new();
    for name in names {
        let f = schema
            .key_fields
            .iter()
            .chain(schema.hot_fields.iter())
            .chain(schema.cold_fields.iter())
            .find(|f| &f.name == name)
            .ok_or_else(|| CodecError::UnknownField(name.clone()))?;
        // A cold (variable-width) field encodes as raw storage bytes in a
        // probe/index segment (the trailing-tail regime — raw UTF-8 for
        // Str, no frame); hot/key fields keep their fixed-width walk.
        if f.width == 0 {
            let v = field_pair(f, values)?;
            match v.as_acc() {
                AccValue::Str(s) => buf.extend_from_slice(s.as_bytes()),
                _ => {
                    return Err(CodecError::TypeMismatch {
                        field: f.name.clone(),
                        expected: "variable-width (Str)",
                    });
                }
            }
        } else {
            encode_field(f, values, &mut buf)?;
        }
    }
    Ok(buf)
}

/// Encode one fixed-width key or hot field at its static placement.
fn encode_field(
    f: &crate::schema::FieldSchema,
    values: &Dict,
    buf: &mut Vec<u8>,
) -> Result<(), CodecError> {
    let v = field_pair(f, values)?;
    debug_assert_eq!(buf.len(), f.offset, "static placement must be contiguous");
    // Wrapper kinds carry their parameters in the SCHEMA — `Quant<P>` its
    // precision, `Offset<B>` its base — so the codec does the arithmetic. The
    // other contract, "hand me the storage form", pushes the precision and the
    // base back into every caller's hands and is exactly the drift the schema
    // export exists to prevent (and what made these kinds write an 8-byte image
    // no typed reader could consume).
    match f.ty {
        crate::FieldType::Quant(p) => {
            let AccValue::Float(x) = v.as_acc() else {
                return Err(type_err(&f.name, "f64 (Quant's logical value)"));
            };
            buf.extend_from_slice(&crate::wire_to_be_bytes(crate::quantize(*x, p)));
            return Ok(());
        }
        crate::FieldType::Offset(base) => {
            let AccValue::Int(x) = v.as_acc() else {
                return Err(type_err(&f.name, "i64 (Offset's logical value)"));
            };
            buf.extend_from_slice(&offset_bytes(*x, base, &f.name)?);
            return Ok(());
        }
        // Variable width, so cold by construction: a hot walk that reaches a
        // VarInt field means the schema disagrees with the declaration.
        crate::FieldType::VarInt => {
            return Err(type_err(&f.name, "cold TLV (VarInt has no static width)"));
        }
        _ => {}
    }
    match (f.ty, v.as_acc()) {
        (crate::FieldType::U8, AccValue::Uint(x)) => {
            buf.push(u8::try_from(*x).map_err(|_| type_err(&f.name, "u8"))?);
        }
        (crate::FieldType::U16, AccValue::Uint(x)) => {
            let x = u16::try_from(*x).map_err(|_| type_err(&f.name, "u16"))?;
            buf.extend_from_slice(&x.to_be_bytes());
        }
        (crate::FieldType::U32, AccValue::Uint(x)) => {
            let x = u32::try_from(*x).map_err(|_| type_err(&f.name, "u32"))?;
            buf.extend_from_slice(&x.to_be_bytes());
        }
        (crate::FieldType::U64, AccValue::Uint(x)) => buf.extend_from_slice(&x.to_be_bytes()),
        (crate::FieldType::Vocab(_), AccValue::Uint(x)) => {
            if f.width == 0 || f.width > 8 {
                return Err(type_err(&f.name, "vocab id width"));
            }
            if f.width < 8 && *x >= (1u64 << (f.width * 8)) {
                return Err(type_err(&f.name, "vocab id fits declared width"));
            }
            buf.extend_from_slice(&x.to_be_bytes()[8 - f.width..]);
        }
        (_, AccValue::Bytes(b)) => {
            if b.len() != f.width {
                return Err(CodecError::Truncated {
                    field: f.name.clone(),
                    needed: f.width,
                    got: b.len(),
                });
            }
            buf.extend_from_slice(b);
        }
        (_, AccValue::Str(_)) => {
            return Err(CodecError::TypeMismatch {
                field: f.name.clone(),
                expected: "fixed-width (Str is a cold TLV kind)",
            });
        }
        (_, AccValue::Int(_))
        | (_, AccValue::Float(_))
        | (_, AccValue::Bool(_))
        | (_, AccValue::Null)
        | (_, AccValue::Map(_))
        | (_, AccValue::List(_)) => {
            return Err(CodecError::TypeMismatch {
                field: f.name.clone(),
                expected: "fixed-width numeric/bytes (signed/float/bool/null are dynamic-segment kinds)",
            });
        }
        _ => {
            return Err(CodecError::TypeMismatch {
                field: f.name.clone(),
                expected: "fixed-width numeric/bytes",
            });
        }
    }
    Ok(())
}

/// `value − base` as a 4-byte BE u32, WITHOUT the panic in
/// [`crate::offset_encode`]: a caller-supplied value outside the window is an
/// error, not a crash.
fn offset_bytes(value: i64, base: i64, name: &str) -> Result<Vec<u8>, CodecError> {
    value
        .checked_sub(base)
        .filter(|d| (0..=u32::MAX as i64).contains(d))
        .map(|d| (d as u32).to_be_bytes().to_vec())
        .ok_or_else(|| {
            type_err(
                name,
                "an Offset value inside [base, base + 2^32) (u32 wire)",
            )
        })
}

fn type_err(field: &str, expected: &'static str) -> CodecError {
    CodecError::TypeMismatch {
        field: field.to_string(),
        expected,
    }
}

/// Look up a field's value, rejecting unknown/missing names up front —
/// both sides of every encode walk this gate, so byte layout and error
/// reporting stay in one place.
pub fn field_pair<'a>(
    field: &crate::schema::FieldSchema,
    map: &'a Dict,
) -> Result<&'a Value, CodecError> {
    let name = field.name.as_str();
    let schema_ty = field.ty;
    let v = map
        .get(name)
        .ok_or_else(|| CodecError::MissingField(name.to_string()))?;
    let ok = match (schema_ty, v.as_acc()) {
        (crate::field::FieldType::U8, AccValue::Uint(_))
        | (crate::field::FieldType::U16, AccValue::Uint(_))
        | (crate::field::FieldType::U32, AccValue::Uint(_))
        | (crate::field::FieldType::U64, AccValue::Uint(_))
        | (crate::field::FieldType::FixedBytes, AccValue::Bytes(_))
        | (crate::field::FieldType::Str, AccValue::Str(_))
        // Wrapper kinds carry their parameters in the schema (`Quant<P>`,
        // `Offset<B>`) and the codec applies them, so the value tree holds the
        // LOGICAL value — the same shape a decoded row has. A storage-form
        // contract would make `Quant` indistinguishable from a plain integer.
        | (crate::field::FieldType::Quant(_), AccValue::Float(_))
        | (crate::field::FieldType::Offset(_), AccValue::Int(_))
        | (crate::field::FieldType::VarInt, AccValue::Uint(_))
        // ADR-0032: the id, not the label. An id is BYTES of the field's declared
        // width (`Vocab<N>`: one byte to sixteen), so `Bytes` of exactly that width
        // is the general form and `U8` the one-byte convenience. Demanding `U8`
        // alone made every `Vocab<u16>`-and-wider field unwritable through this
        // path while the encoder below already accepted its id bytes.
        | (crate::field::FieldType::Vocab(_), AccValue::Uint(_)) => true,
        (crate::field::FieldType::Vocab(_), AccValue::Bytes(b)) if b.len() == field.width => true,
        _ => false,
    };
    if ok {
        Ok(v)
    } else {
        Err(CodecError::TypeMismatch {
            field: name.to_string(),
            expected: schema_predicate_vocab_name(schema_ty),
        })
    }
}

fn schema_predicate_vocab_name(ty: crate::field::FieldType) -> &'static str {
    match ty {
        crate::field::FieldType::U8 => "U8",
        crate::field::FieldType::U16 => "U16",
        crate::field::FieldType::U32 => "U32",
        crate::field::FieldType::U64 => "U64",
        crate::field::FieldType::FixedBytes => "bytes",
        crate::field::FieldType::Uuid4 | crate::field::FieldType::Uuid7 => "bytes (uuid)",
        crate::field::FieldType::Str => "string",
        crate::field::FieldType::Bytes => "bytes",
        crate::field::FieldType::VarInt => "U64 (VarInt storage form)",
        crate::field::FieldType::Quant(_) => "U64 (fixed-point storage form)",
        crate::field::FieldType::Vocab(_) => "the vocab id (U8, or id bytes of the declared width)",
        crate::field::FieldType::Offset(_) => "U64 (biased storage form)",
        crate::field::FieldType::Vector(_) => "bytes (flat LE vector)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_pair_rejects_mismatches() {
        let mut m = Dict::new();
        m.insert("a".into(), Value::Uint(1));
        assert!(field_pair(&field("a", crate::field::FieldType::U32, 4), &m).is_ok());
        assert!(field_pair(&field("a", crate::field::FieldType::U64, 8), &m).is_ok());
        let mut wrong = Dict::new();
        wrong.insert("a".into(), Value::Str("x".into()));
        assert!(matches!(
            field_pair(&field("a", crate::field::FieldType::U32, 4), &wrong),
            Err(CodecError::TypeMismatch { .. })
        ));
        assert!(matches!(
            field_pair(&field("b", crate::field::FieldType::U32, 4), &m),
            Err(CodecError::MissingField(_))
        ));
    }

    fn field(name: &str, ty: crate::field::FieldType, width: usize) -> crate::schema::FieldSchema {
        crate::schema::FieldSchema {
            name: name.to_string(),
            ty,
            offset: 0,
            width,
            tag: None,
            default: None,
            expect_len: None,
        }
    }

    /// A `Vocab<u16>` id is two bytes: the pair rule had to admit them, or a
    /// categorical field wider than a byte could not be written at all.
    #[test]
    fn a_wide_vocab_id_is_admitted_by_its_width() {
        let mut m = Dict::new();
        m.insert("v".into(), Value::Bytes(vec![0, 7]));
        let vocab = field("v", crate::field::FieldType::Vocab(0x21), 2);
        assert!(field_pair(&vocab, &m).is_ok());
        m.insert("v".into(), Value::Bytes(vec![0, 7, 0]));
        assert!(matches!(
            field_pair(&vocab, &m),
            Err(CodecError::TypeMismatch { .. })
        ));
    }
}
