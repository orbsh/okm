//! v2 migration import: read the neutral two-column Parquet snapshot produced by the legacy
//! exporter and write every row through `V2Collection::put`.
//!
//! The snapshot format is deliberately value-only: `key` holds the okm primary-key bytes, and
//! `document` is an Arrow Parquet variant object holding the whole flat document (declared and
//! dynamic fields together). No legacy payload bytes are read here; the new build never has to
//! know the v1 hot/cold layout or the retired dynamic slot.

use std::path::Path;

use arrow::array::{Array, BinaryArray, StructArray};
use okm_core::engine::storage::VirtualStorage;
use okm_core::model::field::FieldType;
use okm_core::v2::V2Collection;
use okm_core::acc::Value as AccValue;
use okm_value::{Dict, Variant};

/// Read a migration Parquet file into a v2 collection. Returns the number of rows written.
pub fn import_v2_parquet<S: VirtualStorage>(
    collection: &V2Collection<S>,
    path: &Path,
) -> Result<usize, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| format!("{}: parquet: {e}", path.display()))?
        .build()
        .map_err(|e| format!("{}: parquet: {e}", path.display()))?;
    let mut count = 0usize;
    for batch in reader {
        let batch = batch.map_err(|e| format!("{}: parquet batch: {e}", path.display()))?;
        let key_col = batch
            .column_by_name("key")
            .and_then(|c| c.as_any().downcast_ref::<BinaryArray>())
            .ok_or_else(|| "migration parquet: missing binary `key` column".to_string())?;
        let doc_col = batch
            .column_by_name("document")
            .and_then(|c| c.as_any().downcast_ref::<StructArray>())
            .ok_or_else(|| "migration parquet: missing variant `document` column".to_string())?;
        for row in 0..batch.num_rows() {
            if key_col.is_null(row) || doc_col.is_null(row) {
                return Err(format!("migration parquet: null key/document at row {row}"));
            }
            let key = key_col.value(row);
            let mut doc = crate::read::open_fields(doc_col, row).map_err(|e| e.to_string())?;
            coerce_declared(collection.schema(), &mut doc)?;
            collection.put(key, &doc)?;
            count += 1;
        }
    }
    Ok(count)
}


/// Parquet's variant integers arrive signed; declared unsigned fields take the value back under
/// their schema type (the v1 exporter wrote declared columns typed, the neutral map is uniform).
fn coerce_declared(
    schema: &okm_core::schema::CollectionSchema,
    doc: &mut Dict,
) -> Result<(), String> {
    for f in schema.hot_fields.iter().chain(schema.cold_fields.iter()) {
        let Some(value) = doc.get_mut(&f.name) else {
            continue;
        };
        let int = match value.as_acc() {
            AccValue::Int(n) => Some(*n),
            AccValue::Uint(n) => i64::try_from(*n).ok(),
            _ => None,
        };
        let converted = match f.ty {
            FieldType::U8 => int
                .and_then(|n| u8::try_from(n).ok().map(u64::from).or_else(|| {
                    (i64::from(i8::MIN)..0).contains(&n).then_some(u64::from(n as u8))
                }))
                .map(Variant::Uint),
            FieldType::U16 => int
                .and_then(|n| u16::try_from(n).ok().map(u64::from).or_else(|| {
                    (i64::from(i16::MIN)..0)
                        .contains(&n)
                        .then_some(u64::from(n as u16))
                }))
                .map(Variant::Uint),
            FieldType::U32 => int
                .and_then(|n| u32::try_from(n).ok().map(u64::from).or_else(|| {
                    (i64::from(i32::MIN)..0)
                        .contains(&n)
                        .then_some(u64::from(n as u32))
                }))
                .map(Variant::Uint),
            FieldType::U64 => int
                .map(|n| Variant::Uint(n as u64)),
            FieldType::VarInt => int
                .and_then(|n| u64::try_from(n).ok())
                .map(Variant::Uint),
            _ => None,
        };
        if let Some(v) = converted {
            *value = v;
        } else if matches!(
            f.ty,
            FieldType::U8
                | FieldType::U16
                | FieldType::U32
                | FieldType::U64
                | FieldType::VarInt
        ) {
            return Err(format!(
                "migration parquet: field {:?} has wrong or out-of-range value {value:?} for {:?}",
                f.name, f.ty
            ));
        }
    }
    Ok(())
}
