//! Read an exported table back, and fold history into current state.
//!
//! The drain writes CHANGE files (ADR-0058 § Amendment): every row carries `okm_op`,
//! `okm_slot` and `okm_seq`, and the Delta log says which file was added by which version.
//! A table may also hold FINAL files — what `publish` writes and what a fold leaves — whose
//! rows carry no ops at all, because they state the answer rather than a step towards it.
//! That is enough to answer the two questions a reader has without any of okm's types:
//!
//! * what does this table say NOW — [`current_state`], which applies the ops in order, keeps
//!   the last one per key, and MERGES the open fields a key wrote across windows;
//! * hand me that as files — [`condense`], which rewrites the table to one current-state
//!   file and commits the removal of the ones it replaced.
//!
//! Nothing here decodes a document: the columns are the declaration's, the key is marked in
//! the log's schema metadata (`okm.key`), and a fold is a filter plus a `take` over Arrow
//! batches. Folding is the sink-side half of the pair ADR-0058 names — expressing a removal
//! as table STATE (a Delta `remove` action over whole files) rather than as a change row.

use arrow::array::{
    Array, ArrayRef, BinaryArray, RecordBatch, StringArray, StructArray, UInt32Array,
};
use arrow::compute::{concat_batches, take};
use arrow::row::{RowConverter, SortField};
use okm_value::{Dict, Variant};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::delta;
use crate::store::{LakeStore, table_key};

/// What a failed read or fold says. Same rules as the drain's error: the caller's decision
/// is the same for io, Parquet, schema and op problems — stop, fix, run again.
#[derive(Debug)]
pub struct ReadError {
    pub what: String,
    /// True when the TABLE is fine and this FOLD is not — the answer a caller that folds on
    /// a policy needs, because a table that cannot be folded must not stop the drain.
    pub refused: bool,
}

impl ReadError {
    fn new(what: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            refused: false,
        }
    }

    fn refused(what: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            refused: true,
        }
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "okm-lake: {}", self.what)
    }
}

impl std::error::Error for ReadError {}

impl From<std::io::Error> for ReadError {
    fn from(e: std::io::Error) -> Self {
        Self::new(e.to_string())
    }
}

impl From<parquet::errors::ParquetError> for ReadError {
    fn from(e: parquet::errors::ParquetError) -> Self {
        Self::new(format!("parquet: {e}"))
    }
}

impl From<arrow::error::ArrowError> for ReadError {
    fn from(e: arrow::error::ArrowError) -> Self {
        Self::new(format!("arrow: {e}"))
    }
}

impl From<String> for ReadError {
    fn from(e: String) -> Self {
        Self::new(e)
    }
}

pub type Result<T> = std::result::Result<T, ReadError>;

/// The op names a change row carries (ADR-0058 § Amendment). Re-exported from the writer's
/// constants so a reader and a writer cannot drift apart.
pub use crate::{OKM_DEL, OKM_PUT, OKM_PUT_OPEN};

/// The export's open-fields column: one `variant` cell per row (ADR-0045 §4).
const OPEN_FIELDS_COLUMN: &str = "variant";

/// Which columns are the table's key, in the order the log's schema states them.
///
/// Read from the log, not guessed: `okm.key` in the schema metadata is the one thing a file
/// cannot say about itself, and an export written before the amendment has none — which is a
/// refusal here rather than a fold on a made-up identity.
pub fn key_columns(store: &dyn LakeStore, table: &str) -> Result<Vec<String>> {
    let schema = delta::schema_string(store, table)?
        .ok_or_else(|| ReadError::new("this table has no schema in its log yet"))?;
    let parsed: serde_json::Value = serde_json::from_str(&schema)
        .map_err(|e| ReadError::new(format!("schema string is not JSON: {e}")))?;
    let mut keys = Vec::new();
    for field in parsed["fields"]
        .as_array()
        .ok_or_else(|| ReadError::new("schema string has no fields"))?
    {
        let marked = field["metadata"]["okm.key"].as_str() == Some("true");
        if marked && let Some(name) = field["name"].as_str() {
            keys.push(name.to_string());
        }
    }
    if keys.is_empty() {
        return Err(ReadError::new(
            "the log's schema marks no key columns — an export written before ADR-0058's \
             amendment cannot be folded, and its rows have no identity to fold on",
        ));
    }
    Ok(keys)
}

/// [`key_columns`] for a table inside a local lake directory.
pub fn key_columns_at(table_dir: &Path) -> Result<Vec<String>> {
    let (store, table) = delta::lake_of(table_dir).map_err(ReadError::new)?;
    key_columns(&store, &table)
}

/// The schema the table's files agree on: every field any of them carries, in first-seen
/// order. A file that lacks one (the `variant` column of windows with no open fields) reads
/// as NULL for it rather than failing the fold.
fn union_schema(batches: &[RecordBatch]) -> Result<arrow::datatypes::SchemaRef> {
    let mut fields: Vec<arrow::datatypes::Field> = Vec::new();
    for batch in batches {
        for field in batch.schema().fields() {
            match fields.iter().find(|f| f.name() == field.name()) {
                Some(known) if known.data_type() == field.data_type() => {}
                Some(known) => {
                    return Err(ReadError::new(format!(
                        "column `{}` is {} in one file and {} in another",
                        field.name(),
                        known.data_type(),
                        field.data_type()
                    )));
                }
                None => fields.push(field.as_ref().clone()),
            }
        }
    }
    Ok(std::sync::Arc::new(arrow::datatypes::Schema::new(fields)))
}

/// One batch against the union schema, with NULLs for the columns it does not have.
fn aligned(batch: &RecordBatch, schema: &arrow::datatypes::SchemaRef) -> Result<RecordBatch> {
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());
    for field in schema.fields() {
        match batch.column_by_name(field.name()) {
            Some(column) => arrays.push(column.clone()),
            None => arrays.push(arrow::array::new_null_array(
                field.data_type(),
                batch.num_rows(),
            )),
        }
    }
    Ok(RecordBatch::try_new(schema.clone(), arrays)?)
}

/// The given data files, in the order given, one batch list per file.
///
/// Read through the store, not through `File`: a lake may be a bucket, and a Parquet reader
/// takes bytes just as happily as a file handle.
fn read_files(store: &dyn LakeStore, table: &str, files: &[String]) -> Result<Vec<RecordBatch>> {
    if files.is_empty() {
        return Err(ReadError::new("this table has no data files"));
    }
    let mut batches = Vec::new();
    for rel in files {
        let key = table_key(table, rel);
        let bytes = store.get(&key)?;
        let reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes))
            .map_err(|e| ReadError::new(format!("{key}: {e}")))?;
        let rows = reader
            .build()
            .map_err(|e| ReadError::new(format!("{key}: {e}")))?;
        for batch in rows {
            batches.push(batch?);
        }
    }
    Ok(batches)
}

/// The files' batches against the schema the table agrees on.
fn aligned_files(
    store: &dyn LakeStore,
    table: &str,
    files: &[String],
) -> Result<(arrow::datatypes::SchemaRef, Vec<RecordBatch>)> {
    let raw = read_files(store, table, files)?;
    // Files of one table do not have to be column-for-column identical: a window with no
    // open fields has no `variant` column. The table's schema is the union, and a file that
    // lacks a column reads as NULL in it.
    let schema = union_schema(&raw)?;
    let batches = raw
        .iter()
        .map(|b| aligned(b, &schema))
        .collect::<Result<_>>()?;
    Ok((schema, batches))
}

/// The table as of its newest version: one row per key that was put and not removed, with
/// `okm_seq` renumbered (it means "position in this file", and after folding there is one).
///
/// Order inside a file is `okm_seq`; order ACROSS files is the Delta version that added them,
/// which is what `files_in_order` reads. A key whose row was removed is simply absent — that is
/// what current state means, and the change history is still in the log for anyone who asks the
/// question the other way round. A removal of the document's OPEN HALF (a `del` on
/// `okm_slot = 1`) is not a removal of the row: the key stays, with its declared columns and no
/// open fields.
pub fn current_state(store: &dyn LakeStore, table: &str) -> Result<RecordBatch> {
    Ok(state_and_total(store, table)?.0)
}

/// The table as of a VERSION, not as of now — what a pinned baseline hands over
/// (ADR-0071 §1). The lake will have drained windows since; a reader restoring version V
/// must see V's own rows, or the tail it replays on top would be applied to a later state
/// than the log directory says it is.
pub fn current_state_at_version(
    store: &dyn LakeStore,
    table: &str,
    version: u64,
) -> Result<RecordBatch> {
    let files = delta::files_in_order_at_version(store, table, version).map_err(ReadError::new)?;
    let (schema, batches) = aligned_files(store, table, &files)?;
    let keys = key_columns(store, table)?;
    resolve(&schema, &batches, &keys).map(|(batch, _)| batch)
}

/// [`current_state`] for a table inside a local lake directory.
pub fn current_state_at(table_dir: &Path) -> Result<RecordBatch> {
    let (store, table) = delta::lake_of(table_dir).map_err(ReadError::new)?;
    current_state(&store, &table)
}

/// The same answer, plus how many change rows the files hold — the number a fold compares
/// itself against to decide whether there is anything to fold.
fn state_and_total(store: &dyn LakeStore, table: &str) -> Result<(RecordBatch, usize)> {
    let files = delta::files_in_order(store, table)?;
    let (schema, batches) = aligned_files(store, table, &files)?;
    let keys = key_columns(store, table)?;
    resolve(&schema, &batches, &keys)
}

/// The ops a batch carries, or `None` when it carries none — the two shapes one thing can take.
///
/// A CHANGE file has `okm_op` on every row. A file of FINAL rows (`publish`, and any sink that
/// states its own current state) has no op column at all: its rows say nothing about history, so
/// there is nothing to fold and the rows ARE the answer. The third shape is a final file aligned
/// against a union schema that HAS `okm_op` because another file brought it: there the column
/// exists and is NULL for every row, which means the same thing as its absence.
///
/// A column that exists, carries values and is NOT a string array is none of the three: folding
/// it as final rows would read a change file as current state, so it is a refusal.
fn ops_of(batch: &RecordBatch) -> Result<Option<&StringArray>> {
    let Some(column) = batch.column_by_name("okm_op") else {
        return Ok(None);
    };
    if column.null_count() == column.len() {
        return Ok(None);
    }
    column
        .as_any()
        .downcast_ref::<StringArray>()
        .map(Some)
        .ok_or_else(|| ReadError::new("`okm_op` carries values but is not a string column"))
}

/// The document's open half, as the engine numbers it (`okm_core::model::index::DYNAMIC_SLOT`).
/// Re-stated here for the same reason the op names are: a reader of an export must be able to
/// name the face without depending on okm's types, and the number is the format's, not an
/// implementation detail of one writer.
const OKM_SLOT_OPEN: u16 = 1;

/// The faces a batch's `del` rows name, `None` when it has no `okm_slot` column (an export
/// written before the amendment, whose removals can only be whole-row).
fn slots_of(batch: &RecordBatch) -> Option<&arrow::array::UInt16Array> {
    batch
        .column_by_name("okm_slot")
        .and_then(|c| c.as_any().downcast_ref::<arrow::array::UInt16Array>())
}

/// Does this removal name the document's OPEN HALF alone?
///
/// `okm_slot = 1` is the dynamic segment, and a write path DOES emit a removal of it by itself:
/// a whole-document put whose map carries only declared names (`replace_map` →
/// `slot1_into`, which deletes the entry rather than writing a zero-frame list). The row it
/// belongs to is written by the same commit, so reading that `del` as "the key is gone" loses a
/// row that still exists. Without an `okm_slot` column there is no face to read, and every
/// removal is the whole row — the conservative answer.
fn face_is_open(slots: Option<&arrow::array::UInt16Array>, row: usize) -> bool {
    slots.is_some_and(|slots| !slots.is_null(row) && slots.value(row) == OKM_SLOT_OPEN)
}

/// Fold a run of batches (already aligned to one schema) into current state.
///
/// Works on whatever run of files the caller hands it: the whole table for
/// [`current_state`], or only the files a fold has to rewrite.
fn resolve(
    schema: &arrow::datatypes::SchemaRef,
    batches: &[RecordBatch],
    keys: &[String],
) -> Result<(RecordBatch, usize)> {
    // Key columns in FILE order, so two batches are compared the same way.
    let key_fields: Vec<_> = schema
        .fields()
        .iter()
        .filter(|f| keys.iter().any(|k| k == f.name()))
        .map(|f| SortField::new(f.data_type().clone()))
        .collect();
    if key_fields.len() != keys.len() {
        return Err(ReadError::new(format!(
            "the log marks {} key columns but the file has {}: {:?}",
            keys.len(),
            key_fields.len(),
            keys
        )));
    }
    let key_names: Vec<&str> = schema
        .fields()
        .iter()
        .filter(|f| keys.iter().any(|k| k == f.name()))
        .map(|f| f.name().as_str())
        .collect();
    let converter = RowConverter::new(key_fields)?;

    // Per key, which row states what. Walking files in log order and rows in file order
    // means the last row for a key is the newest op: that is what decides whether the key
    // is still there. What it CARRIES is not so simple — a `put_open` row states the open
    // fields and nothing else, so the declared columns come from the last `put` and the open
    // half from the last row that carried any. A removal can name ONE FACE, so the two halves
    // are resolved separately: a `del` for the open half clears the open fields and leaves the
    // row, while a `del` for the row takes the key with it (and the open half, since nothing
    // reads it any more).
    struct Winner {
        /// The key still states something a reader sees.
        live: bool,
        order: usize,
        put: Option<usize>,
        /// The document's open half, accumulated across every window that wrote one.
        open: Option<Dict>,
    }
    let mut newest: HashMap<Vec<u8>, Winner> = HashMap::new();
    let open_at = schema.index_of(OPEN_FIELDS_COLUMN).ok();
    let mut base = 0usize;
    for batch in batches {
        let columns: Vec<ArrayRef> = key_names
            .iter()
            .map(|n| {
                batch
                    .column_by_name(n)
                    .cloned()
                    .ok_or_else(|| ReadError::new(format!("a file has no key column `{n}`")))
            })
            .collect::<Result<_>>()?;
        let rows = converter.convert_columns(&columns)?;
        // A file without ops states FINAL rows: every row is a `put`, so it needs no folding —
        // it is what a `publish` writes, and treating its rows as anything else would either
        // drop them or need an op that file does not carry.
        let ops = ops_of(batch)?;
        // Which face a removal names (`None`: an export that cannot tell, i.e. whole-row).
        let slots = slots_of(batch);
        let opens = open_at.map(|at| batch.column(at).clone());
        for row in 0..batch.num_rows() {
            let at = base + row;
            let op = ops.map_or(OKM_PUT, |ops| ops.value(row));
            let entry = newest
                .entry(rows.row(row).as_ref().to_vec())
                .or_insert(Winner {
                    live: true,
                    order: at,
                    put: None,
                    open: None,
                });
            if op == crate::OKM_PUT {
                entry.live = true;
                entry.put = Some(at);
                entry.order = at;
            } else if op == crate::OKM_PUT_OPEN {
                entry.live = true;
                if entry.put.is_none() {
                    entry.order = at;
                }
            } else if op == OKM_DEL {
                if face_is_open(slots, row) {
                    // The document's open half is gone and the row lives: the change a
                    // whole-document put makes when its map carries only declared names.
                    entry.open = None;
                } else {
                    // The row is gone, so whatever open fields it had are unreadable state.
                    entry.live = false;
                    entry.put = None;
                    entry.open = None;
                }
                // A removal states no values, so there is no cell to merge.
                continue;
            }
            if let Some(cell) = opens
                .as_ref()
                .and_then(|c| c.as_any().downcast_ref::<StructArray>())
                && !cell.is_null(row)
            {
                let half = open_fields(cell, row)?;
                match entry.open.as_mut() {
                    Some(kept) => merge_open(kept, &half),
                    None => entry.open = Some(half),
                }
                if entry.put.is_none() {
                    entry.order = at;
                }
            }
        }
        base += batch.num_rows();
    }

    // Live rows, in the order their state was last written. A key with neither a row nor an open
    // half states nothing: an open-only document whose half a later write removed is as gone as
    // one whose row was deleted.
    let mut live: Vec<(usize, Winner)> = newest
        .into_values()
        .filter(|w| w.live && (w.put.is_some() || w.open.is_some()))
        .map(|w| (w.order, w))
        .collect();
    live.sort_by_key(|(order, _)| *order);

    let rows = live.len();

    let joined = concat_batches(schema, batches)?;
    // The declared side comes from the row that last wrote a full row; the open side is
    // re-encoded from the map below, because it may be a half no single row holds.
    let declared = UInt32Array::from(
        live.iter()
            .map(|(_, w)| w.put.unwrap_or(w.order) as u32)
            .collect::<Vec<_>>(),
    );
    let (variant_at, okm_op_at, okm_slot_at, okm_seq_at) = (
        schema.index_of(OPEN_FIELDS_COLUMN).ok(),
        schema.index_of("okm_op").ok(),
        schema.index_of("okm_slot").ok(),
        schema.index_of("okm_seq").ok(),
    );
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());
    for column in joined.columns() {
        arrays.push(take(column.as_ref(), &declared, None)?);
    }
    if let Some(at) = variant_at {
        let maps: Vec<Option<&Dict>> = live.iter().map(|(_, w)| w.open.as_ref()).collect();
        let (_, column) = crate::bridge::variant_column(OPEN_FIELDS_COLUMN, &maps);
        arrays[at] = column;
    }
    if let Some(at) = okm_op_at {
        // A row that outlived the fold is either a full row or open fields only.
        let ops: Vec<&str> = live
            .iter()
            .map(|(_, w)| {
                if w.put.is_some() {
                    crate::OKM_PUT
                } else {
                    crate::OKM_PUT_OPEN
                }
            })
            .collect();
        arrays[at] = std::sync::Arc::new(StringArray::from(ops));
    }
    if let Some(at) = okm_slot_at {
        // No removal survives a fold, so nothing names a face any more.
        arrays[at] = arrow::array::new_null_array(schema.field(at).data_type(), rows);
    }
    if let Some(at) = okm_seq_at {
        // The sequence was a position in ITS file; the folded file has its own.
        arrays[at] = std::sync::Arc::new(UInt32Array::from((0..rows as u32).collect::<Vec<_>>()));
    }
    let batch = RecordBatch::try_new(schema.clone(), arrays)?;
    let total = batches.iter().map(RecordBatch::num_rows).sum();
    Ok((batch, total))
}

/// The keys a file holds, and whether it holds a removal — read with a PROJECTION, so the
/// payload is never touched. This is the index a fold needs: a key that appears in one file
/// and was never removed there is already final.
fn keys_of_file(
    store: &dyn LakeStore,
    table: &str,
    rel: &str,
    keys: &[String],
) -> Result<(Vec<Vec<u8>>, bool)> {
    let key = table_key(table, rel);
    let bytes = store.get(&key)?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes))
        .map_err(|e| ReadError::new(format!("{key}: {e}")))?;
    let descriptor = builder.metadata().file_metadata().schema_descr().clone();
    let schema = builder.schema().clone();
    let mut roots = Vec::new();
    for (at, field) in schema.fields().iter().enumerate() {
        if field.name() == "okm_op" || keys.iter().any(|k| k == field.name()) {
            roots.push(at);
        }
    }
    // A final-rows file has no `okm_op`: it removes nothing, so the op column is optional here
    // and its absence is an answer rather than a fault.
    let has_ops = schema.column_with_name("okm_op").is_some();
    if roots.len() != keys.len() + usize::from(has_ops) {
        return Err(ReadError::new(format!(
            "{key}: a file is missing a key column or `okm_op`"
        )));
    }
    let reader = builder
        .with_projection(parquet::arrow::ProjectionMask::roots(&descriptor, roots))
        .build()?;
    let mut out = Vec::new();
    let mut removed = false;
    let mut converter: Option<(RowConverter, Vec<String>)> = None;
    for batch in reader {
        let batch = batch?;
        let key_names: Vec<String> = batch
            .schema()
            .fields()
            .iter()
            .filter(|f| keys.iter().any(|k| k == f.name()))
            .map(|f| f.name().clone())
            .collect();
        let (conv, names) = match converter.take() {
            Some(ready) => ready,
            None => {
                let fields: Vec<SortField> = batch
                    .schema()
                    .fields()
                    .iter()
                    .filter(|f| keys.iter().any(|k| k == f.name()))
                    .map(|f| SortField::new(f.data_type().clone()))
                    .collect();
                (RowConverter::new(fields)?, key_names.clone())
            }
        };
        let columns: Vec<ArrayRef> = names
            .iter()
            .map(|n| {
                batch
                    .column_by_name(n)
                    .cloned()
                    .ok_or_else(|| ReadError::new(format!("a file has no key column `{n}`")))
            })
            .collect::<Result<_>>()?;
        let rows = conv.convert_columns(&columns)?;
        if let Some(ops) = ops_of(&batch)? {
            for row in 0..batch.num_rows() {
                if ops.value(row) == OKM_DEL {
                    removed = true;
                }
            }
        }
        for row in 0..batch.num_rows() {
            out.push(rows.row(row).as_ref().to_vec());
        }
        converter = Some((conv, key_names));
    }
    Ok((out, removed))
}

/// The files a fold has to rewrite: those holding a removal, and every file whose key also
/// appears in another file. A file whose keys are exclusive to it (and that removes nothing)
/// already states final rows — rewriting it would be work with no answer behind it.
///
/// Deciding this costs a look at the manifests, not at the table: each one records the range
/// its keys cover, so two files can only share a key when those ranges overlap. Files that
/// cannot overlap anything are never opened; only the overlapping ones have their key columns
/// read, and that read confirms what the ranges only guessed.
fn files_to_fold(
    store: &dyn LakeStore,
    table: &str,
    files: &[String],
    keys: &[String],
) -> Result<(Vec<String>, usize)> {
    use crate::bounds::Bounds;

    // Ranges and removals from the manifests: no data file is opened here.
    let mut bounds: Vec<Option<Bounds>> = Vec::with_capacity(files.len());
    let mut removes = vec![false; files.len()];
    for (at, rel) in files.iter().enumerate() {
        let manifest = crate::status::manifest_at(store, table, rel);
        removes[at] = manifest.as_ref().is_some_and(|m| m.deletes > 0);
        bounds.push(
            manifest
                .map(|m| crate::bounds::from_manifest(&m.key_bounds))
                .filter(|b| !b.is_empty()),
        );
    }

    // A file is a candidate when it removes something, when nothing bounds it, or when its
    // range overlaps another's. Overlap on ONE key column is a necessary condition for sharing
    // a key, so sweeping that column finds every candidate pair in a sorted pass.
    let mut candidate = removes.clone();
    let first = keys.first().cloned().unwrap_or_default();
    // One column's ranges, in sortable order: overlap there is a necessary condition for
    // sharing a key, so this pass finds every pair a key read would confirm.
    let mut ranged: Vec<(usize, Vec<u8>, Vec<u8>)> = Vec::new();
    for at in 0..files.len() {
        match bounds[at].as_ref().and_then(|b| b.on(&first)) {
            Some(bound) => ranged.push((at, bound.min.clone(), bound.max.clone())),
            None => candidate[at] = true,
        }
    }
    ranged.sort_by(|left, right| left.1.cmp(&right.1));
    let mut reach: Option<(usize, Vec<u8>)> = None;
    for (at, min, max) in ranged {
        match reach.take() {
            None => reach = Some((at, max)),
            Some((prev, widest)) => {
                if min <= widest {
                    candidate[at] = true;
                    candidate[prev] = true;
                }
                reach = Some(if max > widest {
                    (at, max)
                } else {
                    (prev, widest)
                });
            }
        }
    }

    // Only the candidates have their keys read, and only they can share one.
    let mut seen: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut touched = vec![false; files.len()];
    for (at, rel) in files.iter().enumerate() {
        if !candidate[at] {
            continue;
        }
        let (here, removed) = keys_of_file(store, table, rel, keys)?;
        if removed {
            touched[at] = true;
        }
        for key in here {
            match seen.entry(key) {
                std::collections::hash_map::Entry::Occupied(first) => {
                    touched[at] = true;
                    touched[*first.get()] = true;
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(at);
                }
            }
        }
    }
    // Files the ranges excluded are not "untouched by luck": they were never opened, and
    // saying so is what makes the pruning visible from outside.
    let pruned = candidate.iter().filter(|c| !**c).count();
    Ok((
        files
            .iter()
            .zip(touched)
            .filter(|(_, touched)| *touched)
            .map(|(rel, _)| rel.clone())
            .collect(),
        pruned,
    ))
}

/// One row's open half, decoded from its `variant` cell: the object a document's open fields
/// live in. Public because a reader of the export needs it as much as a fold does.
///
/// The cell is `struct(metadata, value)` in the Parquet variant encoding, and the cell's object
/// is a document's open fields. Reading it is what lets a fold MERGE two windows' open halves
/// instead of dropping the older one.
pub fn open_fields(cell: &StructArray, row: usize) -> Result<Dict> {
    let bytes = |at: usize| -> Result<&[u8]> {
        let column = cell
            .column(at)
            .as_any()
            .downcast_ref::<BinaryArray>()
            .ok_or_else(|| ReadError::new("a variant cell is not (metadata, value) bytes"))?;
        Ok(column.value(row))
    };
    let variant = parquet_variant::Variant::try_new(bytes(0)?, bytes(1)?)
        .map_err(|e| ReadError::new(format!("variant cell: {e}")))?;
    let object = variant
        .as_object()
        .ok_or_else(|| ReadError::new("a variant cell holds no object"))?;
    let mut map = Dict::new();
    for (name, value) in object.iter() {
        map.insert(name.to_string(), as_dynamic(&value)?);
    }
    Ok(map)
}

/// A variant value as the dynamic vocabulary. The widths are the variant's, not the
/// declaration's: a column's type is the declaration's business, and a fold only has to
/// carry the value through.
fn as_dynamic(value: &parquet_variant::Variant<'_, '_>) -> Result<Variant> {
    if value.as_null().is_some() {
        return Ok(Variant::Null);
    }
    if let Some(x) = value.as_boolean() {
        return Ok(Variant::Bool(x));
    }
    if let Some(x) = value.as_string() {
        return Ok(Variant::Str(x.to_string()));
    }
    if let Some(x) = value.as_u8_slice() {
        return Ok(Variant::Bytes(x.to_vec()));
    }
    if let Some(x) = value.as_int64() {
        return Ok(Variant::I64(x));
    }
    if let Some(x) = value.as_u64() {
        return Ok(Variant::U64(x));
    }
    if let Some(x) = value.as_f64() {
        return Ok(Variant::F64(x));
    }
    if let Some(list) = value.as_list() {
        let mut items = Vec::with_capacity(list.len());
        for item in list.iter() {
            items.push(as_dynamic(&item)?);
        }
        return Ok(Variant::Array(items));
    }
    if let Some(object) = value.as_object() {
        let mut map = Dict::new();
        for (name, value) in object.iter() {
            map.insert(name.to_string(), as_dynamic(&value)?);
        }
        return Ok(Variant::Map(map));
    }
    Err(ReadError::new(
        "a variant cell holds a value outside the dynamic vocabulary (date, decimal, uuid…)",
    ))
}

/// `source` over `target`: a field the later window wrote wins, and two objects merge field by
/// field so a document's open half accumulates instead of being replaced wholesale.
pub(crate) fn merge_open(target: &mut Dict, source: &Dict) {
    for (name, value) in source {
        let nested = match (target.get(name), value) {
            (Some(Variant::Map(kept)), Variant::Map(next)) => {
                let mut merged = kept.clone();
                merge_open(&mut merged, next);
                Some(Variant::Map(merged))
            }
            _ => None,
        };
        match nested {
            Some(merged) => {
                target.insert(name.clone(), merged);
            }
            None => {
                target.insert(name.clone(), value.clone());
            }
        }
    }
}

/// What one fold did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoldReport {
    /// The version the fold committed.
    pub version: u64,
    /// The lake keys that now hold the table's current state: one per partition, or one when
    /// the table is not partitioned.
    pub keys: Vec<String>,
    /// The same files as paths, when the lake is a directory; empty when it is a bucket.
    pub files: Vec<PathBuf>,
    /// How many files it replaced.
    pub replaced: usize,
    /// How many files it left alone because they already state final rows.
    pub untouched: usize,
    /// How many files the key ranges excluded without opening them at all.
    pub pruned: usize,
    /// Rows in that file.
    pub rows: usize,
}

/// Replace the change files that need it with ONE file of current state (ADR-0058 §
/// Amendment: the sink half, stated as a `remove` action over whole files).
///
/// Only files that share a key with another file, or that hold a removal, are rewritten — a
/// file whose keys are exclusive to it already states final rows. That is what makes a fold
/// affordable on a table that keeps growing: the index it needs is the key columns, read with
/// a projection, never the payload.
///
/// A table with nothing to resolve is refused rather than rewritten: folding it would churn
/// the log without changing what a reader sees.
pub fn condense(store: &dyn LakeStore, table: &str) -> Result<FoldReport> {
    condense_on(store, table, 0)
}

/// [`condense`] for a table inside a local lake directory.
pub fn condense_at(table_dir: &Path, max_rows: usize) -> Result<FoldReport> {
    let (store, table) = delta::lake_of(table_dir).map_err(ReadError::new)?;
    condense_on(&store, &table, max_rows)
}

/// Fold the table, with at most `max_rows` rows per file (`0` = one file per partition).
pub fn condense_on(store: &dyn LakeStore, table: &str, max_rows: usize) -> Result<FoldReport> {
    let files = delta::files_in_order(store, table)?;
    let keys = key_columns(store, table)?;
    let (touched, pruned) = files_to_fold(store, table, &files, &keys)?;
    if touched.is_empty() {
        return Err(ReadError::refused(format!(
            "{table}: every key lives in one file and nothing is removed, nothing to fold"
        )));
    }
    let untouched = files.len() - touched.len();

    let hex = table.to_string();
    let version = delta::next_version(store, table)?;

    // A fold stays INSIDE the partition it resolves: a table is partitioned by a KEY column,
    // so the same key cannot be in two partitions, and a fold that crossed them would write
    // one file whose partitionValues describe two different values.
    let live = delta::live_adds(store, table)?;
    let mut groups: Vec<(delta::Partition, Vec<String>)> = Vec::new();
    for rel in &touched {
        let values = live
            .iter()
            .find(|(path, _)| path == rel)
            .map(|(_, values)| values.clone())
            .unwrap_or_default();
        match groups.iter_mut().find(|(kept, _)| *kept == values) {
            Some((_, files)) => files.push(rel.clone()),
            None => groups.push((values, vec![rel.clone()])),
        }
    }

    let stem = format!("{hex}-fold-{version:020}");
    let mut additions: Vec<delta::Addition> = Vec::new();
    let mut written: Vec<String> = Vec::new();
    let mut rows = 0usize;
    for (values, files) in &groups {
        let (schema, batches) = aligned_files(store, table, files)?;
        let (batch, _) = resolve(&schema, &batches, &keys)?;
        // Nothing left to say in this partition: its files go, and no file replaces them.
        if batch.num_rows() == 0 {
            continue;
        }
        let dir = match values.first() {
            Some((column, value)) => format!("data/{column}={}", crate::partition_dir(value)),
            None => "data".to_string(),
        };
        // A folded partition larger than the limit becomes several files, the same way a
        // window does — and each part's manifest states a narrower key range than the whole.
        let parts = crate::split_rows(&batch, max_rows).map_err(|e| ReadError::new(e.what))?;
        for (part, chunk) in parts.iter().enumerate() {
            let suffix = if parts.len() == 1 {
                String::new()
            } else {
                format!("-p{part}")
            };
            let name = format!("{stem}{suffix}.parquet");
            let relative = format!("{dir}/{name}");
            // The bytes are the file: a store has no `stat`, and the writer just made them.
            let bytes = crate::snapshot::parquet_io::batch_bytes(chunk)
                .map_err(|e| ReadError::new(format!("{relative}: {e}")))?;
            // A fold's name carries its version, so this is a fresh path every time; the guard
            // is here for the case that is not: a version number handed out twice would put
            // one fold's bytes where another version's record already points.
            crate::store::put_immutable(store, &table_key(table, &relative), &bytes)
                .map_err(ReadError::new)?;

            // A folded file gets a manifest too: it carries the segments the files it
            // replaced described, so provenance survives a fold and `status` can still
            // count rows.
            let mut segments: Vec<String> = Vec::new();
            let mut layout_version = 0u8;
            for rel in files {
                if let Some(manifest) = crate::status::manifest_at(store, table, rel) {
                    layout_version = layout_version.max(manifest.layout_version);
                    for segment in manifest.segments {
                        if !segments.contains(&segment) {
                            segments.push(segment);
                        }
                    }
                }
            }
            let manifest = crate::WindowManifest {
                table: hex.clone(),
                layout_version,
                segments,
                rows: chunk.num_rows(),
                deletes: 0,
                columns: chunk
                    .schema()
                    .fields()
                    .iter()
                    .map(|f| {
                        (
                            f.name().clone(),
                            format!("{:?}", f.data_type()),
                            f.is_nullable(),
                        )
                    })
                    .collect(),
                file: name.clone(),
                key_bounds: crate::bounds::to_manifest(
                    &crate::bounds::of_batch(chunk, &keys).map_err(ReadError::new)?,
                ),
            };
            store.put(
                &table_key(table, &crate::status::manifest_key(&relative)),
                serde_json::to_string_pretty(&manifest)
                    .map_err(|e| ReadError::new(format!("manifest: {e}")))?
                    .as_bytes(),
            )?;

            rows += chunk.num_rows();
            additions.push(delta::Addition {
                path: relative.clone(),
                partition: values.clone(),
                size: bytes.len() as u64,
            });
            written.push(relative);
        }
    }

    let commit = delta::commit_compaction(store, table, &touched, &additions, &keys)?;
    // Paths only where a path exists: a bucket's keys are not files this process can open.
    let files = match store.local_root() {
        Some(root) => written.iter().map(|key| root.join(key)).collect(),
        None => Vec::new(),
    };
    Ok(FoldReport {
        version: commit.version,
        keys: written,
        files,
        replaced: touched.len(),
        untouched,
        pruned,
        rows,
    })
}
