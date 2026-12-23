//! Schema-driven columns: `(key bytes, decoded payload)` → `RecordBatch`.
//!
//! The typed bridge (`okm_lake::bridge`) reads a `Collection`, so it
//! is bound to the declaration at compile time. A drainer has no `Collection` and
//! no row type — it has a segment file and a `CollectionSchema` sidecar — so this
//! is the other half of ADR-0045 §9: the same columns built from the SAME
//! declaration.
//!
//! Two rules keep the two from drifting:
//!
//! * the Arrow type is `okm_core::arrow_type` and nothing else (that function is
//!   public precisely so this module does not restate `FieldType → DataType`; a
//!   restated mapping is how one table becomes two Arrow schemas);
//! * a `Vocab` column carries LABELS, resolved through the caller's vocabulary
//!   (the log replays the id faces) — an id that has no label is NULL, never an
//!   invented name.

use arrow::array::{
    ArrayRef, BinaryArray, FixedSizeBinaryArray, Float64Array, Int64Array, StringArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow::datatypes::{DataType, Field as ArrowField, Schema};
use arrow::record_batch::RecordBatch;
use okm_core::FieldType;
use okm_core::decode::decode_key;
use okm_core::schema::{CollectionSchema, FieldSchema};
use okm_core::acc::Value as AccValue;
use okm_value::{CodecError, Dict, Variant as Value};
use std::sync::Arc;

/// `id slot, id bytes → label` for a `Vocab<N>` field. The drainer answers from
/// the vocabulary entries it replayed out of the log.
pub type Labels<'a> = &'a dyn Fn(u16, &[u8]) -> Option<String>;

/// The payload columns a table declares, in DECLARATION order.
///
/// `CollectionSchema` splits hot from cold and a row may interleave them
/// (`note: String` before `level: u32`), so the order is reconstructed: a cold
/// field's TLV tag is its declaration index and hot fields fill what is left in
/// their offset order. Both were assigned in declaration order, which is what
/// makes this exact rather than a guess — and a tag that is out of range or used
/// twice is a refusal, because then the declaration and the tags disagree.
pub fn ordered_fields(schema: &CollectionSchema) -> Result<Vec<&FieldSchema>, CodecError> {
    let n = schema.hot_fields.len() + schema.cold_fields.len();
    let mut slots: Vec<Option<&FieldSchema>> = vec![None; n];
    for f in &schema.cold_fields {
        let Some(tag) = f.tag else {
            return Err(CodecError::ColdFieldWithoutTag(f.name.clone()));
        };
        let i = usize::from(tag);
        if i >= n || slots[i].is_some() {
            return Err(CodecError::Column {
                what: format!(
                    "field `{}`: TLV tag {tag} is outside the declaration or used twice",
                    f.name
                ),
            });
        }
        slots[i] = Some(f);
    }
    let mut hot = schema.hot_fields.iter();
    for slot in slots.iter_mut() {
        if slot.is_none() {
            *slot = hot.next();
        }
    }
    if hot.next().is_some() {
        return Err(CodecError::Column {
            what: "more hot fields than the targets leave room for".into(),
        });
    }
    slots
        .into_iter()
        .map(|s| {
            s.ok_or_else(|| CodecError::Column {
                what: "a gap in the declaration order".into(),
            })
        })
        .collect()
}

/// Key columns first (non-nullable), then the payload half in DECLARATION order
/// (nullable: a document may have no row, and a `Vocab` id may be unlabelled).
/// The payload order must be `ordered_fields`' — arrow checks the batches built
/// against it, so a schema that says hot-then-cold while the arrays say
/// declaration order is a mismatched batch, not a subtle drift.
pub fn schema_of(schema: &CollectionSchema) -> Result<Schema, CodecError> {
    let declared = ordered_fields(schema)?;
    let mut fields = Vec::with_capacity(schema.key_fields.len() + declared.len());
    for f in &schema.key_fields {
        fields.push(ArrowField::new(f.name.clone(), arrow_type(f.ty), false));
    }
    for f in declared {
        fields.push(ArrowField::new(f.name.clone(), arrow_type(f.ty), true));
    }
    Ok(Schema::new(fields))
}

/// Build one batch: `keys[i]` is the encoded key, `rows[i]` the decoded payload
/// (`None` for a segment-only document, whole payload half NULL).
pub fn record_batch(
    schema: &CollectionSchema,
    keys: &[Vec<u8>],
    rows: &[Option<Dict>],
    labels: Option<Labels<'_>>,
) -> Result<RecordBatch, CodecError> {
    if keys.len() != rows.len() {
        return Err(CodecError::Column {
            what: format!("{} keys against {} rows", keys.len(), rows.len()),
        });
    }
    let declared = ordered_fields(schema)?;
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(schema.key_fields.len() + declared.len());

    // Key half: decoded once per document, so a missing key field is a decode
    // error rather than a NULL — an identity has no hole.
    let key_maps = keys
        .iter()
        .map(|k| decode_key(schema, k))
        .collect::<Result<Vec<Dict>, CodecError>>()?;
    for f in &schema.key_fields {
        let vals: Vec<Option<&Value>> = key_maps
            .iter()
            .map(|m| {
                m.get(&f.name)
                    .map(Some)
                    .ok_or_else(|| CodecError::MissingField(f.name.clone()))
            })
            .collect::<Result<_, _>>()?;
        arrays.push(column(f, &vals, labels)?);
    }

    for f in declared {
        let vals: Vec<Option<&Value>> = rows
            .iter()
            .map(|r| r.as_ref().and_then(|m| m.get(&f.name)))
            .collect();
        arrays.push(column(f, &vals, labels)?);
    }

    RecordBatch::try_new(Arc::new(schema_of(schema)?), arrays).map_err(|e| CodecError::Column {
        what: format!("arrow refused the batch: {e}"),
    })
}

/// Gather one column. A NULL cell and a cell of the WRONG kind are different
/// things: the first is what a nullable column means, the second is a caller
/// writing a value the declaration never promised, and it is an error rather
/// than another NULL.
fn gather<'a, T>(
    f: &FieldSchema,
    vals: &[Option<&'a Value>],
    get: impl Fn(&'a Value) -> Option<T>,
) -> Result<Vec<Option<T>>, CodecError> {
    vals.iter()
        .map(|v| match v {
            None => Ok(None),
            Some(v) => get(v).map(Some).ok_or_else(|| CodecError::TypeMismatch {
                field: f.name.clone(),
                expected: "a value of the field's declared kind",
            }),
        })
        .collect()
}

/// One column from one declared field. Dispatch is on the DECLARED kind, the same
/// way the codec's is: `Str` and `Vocab` are both Utf8 but only the second holds
/// ids to resolve.
fn column(
    f: &FieldSchema,
    vals: &[Option<&Value>],
    labels: Option<Labels<'_>>,
) -> Result<ArrayRef, CodecError> {
    Ok(match f.ty {
        FieldType::U8 => Arc::new(UInt8Array::from_iter(gather(f, vals, |v| match v.as_acc() {
            AccValue::Uint(x) => u8::try_from(*x).ok(),
            _ => None,
        })?)),
        FieldType::U16 => Arc::new(UInt16Array::from_iter(gather(f, vals, |v| match v.as_acc() {
            AccValue::Uint(x) => u16::try_from(*x).ok(),
            _ => None,
        })?)),
        FieldType::U32 => Arc::new(UInt32Array::from_iter(gather(f, vals, |v| match v.as_acc() {
            AccValue::Uint(x) => u32::try_from(*x).ok(),
            _ => None,
        })?)),
        // VarInt's logical value IS its integer; the frame coding lives in the
        // codec, not in the export.
        FieldType::U64 | FieldType::VarInt => {
            Arc::new(UInt64Array::from_iter(gather(f, vals, |v| match v.as_acc() {
                AccValue::Uint(x) => Some(*x),
                _ => None,
            })?))
        }
        FieldType::Quant(_) => Arc::new(Float64Array::from_iter(gather(f, vals, |v| match v.as_acc() {
            AccValue::Float(x) => Some(*x),
            _ => None,
        })?)),
        FieldType::Offset(_) => Arc::new(Int64Array::from_iter(gather(f, vals, |v| match v.as_acc() {
            AccValue::Int(x) => Some(*x),
            _ => None,
        })?)),
        FieldType::Str => Arc::new(StringArray::from_iter(gather(f, vals, |v| match v.as_acc() {
            AccValue::Str(s) => Some(s.as_str()),
            _ => None,
        })?)),
        FieldType::Vocab(id_slot) => {
            let ids = gather(f, vals, |v| match v.as_acc() {
                AccValue::Bytes(b) => Some(b.clone()),
                AccValue::Uint(x) => {
                    if f.width == 0 || f.width > 8 {
                        None
                    } else {
                        Some(x.to_be_bytes()[8 - f.width..].to_vec())
                    }
                }
                _ => None,
            })?;
            let named: Vec<Option<String>> = ids
                .iter()
                .map(|id| match (id, labels) {
                    (Some(id), Some(resolve)) => resolve(id_slot, id),
                    _ => None,
                })
                .collect();
            Arc::new(StringArray::from_iter(named.iter().map(|s| s.as_deref())))
        }
        // A uuid is a FIXED 16-byte column (matching `arrow_type`), so absent values are the only
        // nulls and every present one must be exactly 16 bytes.
        FieldType::Uuid4 | FieldType::Uuid7 => {
            let items = gather(f, vals, |v| match v.as_acc() {
                AccValue::Bytes(b) if b.len() == 16 => Some(b.as_slice()),
                _ => None,
            })?;
            Arc::new(
                FixedSizeBinaryArray::try_from_sparse_iter_with_size(items.into_iter(), 16)
                    .map_err(|e| CodecError::Column {
                        what: format!("{}: {}", f.name, e),
                    })?,
            )
        }
        FieldType::FixedBytes | FieldType::Bytes | FieldType::Vector(_) => {
            Arc::new(BinaryArray::from_iter(gather(f, vals, |v| match v.as_acc() {
                AccValue::Bytes(b) => Some(b.as_slice()),
                _ => None,
            })?))
        }
    })
}

/// Arrow column type for a declared field kind.
///
/// THE mapping: a schema-driven column builder (the drain path, a third-party
/// adapter) must call this rather than restate `FieldType → DataType`, or the
/// same table exports as two different Arrow schemas depending on who wrote the
/// file. Logical kinds are resolved here once — `VarInt` is its integer, `Quant`
/// its dequantized f64, `Offset` its rebased i64, `Vocab` its LABEL (the id is
/// the store's numbering, not something a warehouse can name, and the column is
/// nullable because a row may name an id the vocabulary does not know).
pub fn arrow_type(ty: FieldType) -> DataType {
    match ty {
        FieldType::U8 => DataType::UInt8,
        FieldType::U16 => DataType::UInt16,
        FieldType::U32 => DataType::UInt32,
        FieldType::U64 => DataType::UInt64,
        FieldType::FixedBytes => DataType::Binary,
        // A uuid is a 16-byte id: fixed-size binary, not a variable one. It exports as bytes —
        // the hyphenated text is a display form, and a warehouse column should keep the value.
        FieldType::Uuid4 | FieldType::Uuid7 => DataType::FixedSizeBinary(16),
        FieldType::Str => DataType::Utf8,
        FieldType::Bytes => DataType::Binary,
        // Logical types: VarInt decodes to its integer, Quant dequantizes
        // to f64, Offset re-adds the base.
        FieldType::VarInt => DataType::UInt64,
        FieldType::Quant(_) => DataType::Float64,
        // A categorical value exports its LABEL (ADR-0032): the id is the
        // store's internal numbering, not something a warehouse can name. The
        // column is nullable because a row may name an id the vocabulary does
        // not know — the export records that hole instead of inventing a label.
        FieldType::Vocab(_) => DataType::Utf8,
        FieldType::Offset(_) => DataType::Int64,
        // Variable-length frame → opaque binary column (like Bytes); the
        // element type lives in the schema, Arrow stays byte-opaque.
        FieldType::Vector(_) => DataType::Binary,
    }
}
