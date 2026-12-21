//! Partial field access for okm's declared cells over acc's random-access API.
//!
//! The merged document stays the serialization unit; this layer lets okm read or patch one
//! declared field without decoding or re-encoding its siblings. Only top-level declared fields of
//! a mixed table's `Spec::Struct` root are addressed; a dynamic-only root has no declared fields.

use acc::{Value as AccValue, replace_field, write_field_in_place};
use okm_value::Variant;

use crate::model::schema::{CollectionSchema, FieldSchema};

use super::types::{AccSchema, decode_declared_value, encode_declared_value};

fn declared_field<'a>(schema: &'a CollectionSchema, name: &str) -> Result<&'a FieldSchema, String> {
    schema
        .hot_fields
        .iter()
        .chain(schema.cold_fields.iter())
        .find(|f| f.name == name)
        .ok_or_else(|| format!("okm v2: {name:?} is not a declared payload field"))
}

fn require_struct_root(acc_schema: &AccSchema) -> Result<(), String> {
    if matches!(acc_schema.root, acc::Spec::Dynamic) {
        return Err("okm v2: dynamic-only tables have no declared fields".to_string());
    }
    Ok(())
}

/// Read one declared field from an already encoded row without decoding any sibling field.
pub fn read_declared_field(
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    raw: &[u8],
    name: &str,
) -> Result<Option<Variant>, String> {
    require_struct_root(acc_schema)?;
    let field = declared_field(schema, name)?;
    let Some(value) =
        acc::decode_field(&acc_schema.root, raw, name, None).map_err(|e| e.to_string())?
    else {
        return Err(format!(
            "okm v2: declared field {name:?} is missing from the row"
        ));
    };
    let AccValue::Bytes(encoded) = value else {
        return Err(format!(
            "okm v2: declared field {name:?} is not a bytes cell"
        ));
    };
    decode_declared_value(field, &encoded).map(Some)
}

/// Replace one declared field in an already encoded row, re-encoding only that field and
/// splicing it in place (same fixed width) or into a copy (length change).
pub fn write_declared_field(
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    raw: &[u8],
    name: &str,
    value: &Variant,
) -> Result<Vec<u8>, String> {
    require_struct_root(acc_schema)?;
    let field = declared_field(schema, name)?;
    let encoded = encode_declared_value(field, value)?;
    replace_field(&acc_schema.root, raw, name, &AccValue::Bytes(encoded), None)
        .map_err(|e| e.to_string())
}

/// Patch one declared field in place when its encoded width is unchanged (okm's fixed-width
/// cells). Returns `false` and leaves `raw` untouched when the width changed.
pub fn write_declared_field_in_place(
    schema: &CollectionSchema,
    acc_schema: &AccSchema,
    raw: &mut [u8],
    name: &str,
    value: &Variant,
) -> Result<bool, String> {
    require_struct_root(acc_schema)?;
    let field = declared_field(schema, name)?;
    let encoded = encode_declared_value(field, value)?;
    write_field_in_place(&acc_schema.root, raw, name, &AccValue::Bytes(encoded), None)
        .map_err(|e| e.to_string())
}
