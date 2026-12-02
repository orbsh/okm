//! The exported directory IS a Delta table (ADR-0056 §8).
//!
//! What a Delta table is, for a writer: a directory holding `data/*.parquet` and a
//! `_delta_log/` of numbered JSON files, each one a list of ACTIONS. The first version
//! declares the protocol and the schema; every later version is a commit. Appending a
//! window is one line (`add`) in one new JSON file, which is why this writer is small
//! enough to read in one sitting — no manifests, no manifest lists, no snapshot files,
//! no Avro encoder, no absolute URIs (an `add` path is relative to the table directory
//! by specification), and no version-hint file to keep in step.
//!
//! Commits are per-file and additive: a window that lands file F writes a version
//! holding `add F` and nothing else, so the log grows by the size of the change rather
//! than by the size of the table.
//!
//! **The variant feature is table-wide.** A `variant` column must be declared as such,
//! and declaring it means `minReaderVersion 3` / `minWriterVersion 7` plus
//! `readerFeatures/writerFeatures: ["variantType"]` — a reader that does not know the
//! feature refuses the whole table. That is the price of a column engines actually
//! DECODE: as a plain binary it is readable everywhere and understood nowhere
//! (measured: the flat form decoded to NULL in every row, the struct form to the value).
//!
//! This lives HERE and not in `okm-core`: the log is derived from the change log, one
//! projection further out than the window. Core produces segments and joins windows;
//! a table format — Parquet, the log, replay — is what this crate does with them
//! (ADR-0056, the "only the formats move out" bullet).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use crate::store::{LakeStore, LocalFs};
use arrow::datatypes::DataType;
use arrow::datatypes::Field as ArrowField;

/// One commit: which version was written, and what it added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// The version number (the file stem), 0 for the first.
    pub version: u64,
    /// The log key this commit wrote (relative to the lake root).
    pub path: String,
    /// How many data files this commit added — files already in the log are skipped,
    /// so re-running a drain over the same directory is a no-op version.
    pub added: usize,
}

/// The columns of one data file, in file order, with their Delta type names, plus its
/// row count. One file describes the table: every file a window writes carries the
/// declared schema.
/// What a commit records about one data file: the columns (name + Delta type), the row
/// count, and the per-column bounds a reader can skip on.
#[derive(Debug, Clone, Default)]
pub struct FileSummary {
    pub columns: Vec<(String, String)>,
    pub rows: u64,
    /// `column → min` / `column → max` / `column → nulls`, for the columns whose type
    /// has a JSON form Delta's stats schema accepts (signed integers, floats, strings,
    /// booleans). Binary, variant, struct and UNSIGNED columns are left out: the first
    /// three have no scalar bound, and an unsigned value has no exact Delta type to
    /// state it in.
    pub min: serde_json::Map<String, serde_json::Value>,
    pub max: serde_json::Map<String, serde_json::Value>,
    pub nulls: serde_json::Map<String, serde_json::Value>,
}

/// Which leaf column of the Parquet metadata carries `name`.
///
/// The metadata's column order is not the Arrow schema's: a struct field expands into one
/// leaf per member, so a field after it sits at an offset the Arrow index does not have.
/// A field with no single leaf of its own (struct, list) answers `None` — its type is
/// skipped anyway, and a bound attributed to the wrong column is worse than none.
fn leaf_of(metadata: &parquet::file::metadata::ParquetMetaData, name: &str) -> Option<usize> {
    let first = metadata.row_groups().first()?;
    (0..first.columns().len()).find(|&i| {
        let parts = first.column(i).column_path().parts();
        parts.len() == 1 && parts[0] == name
    })
}

/// What a Parquet file holds, from its bytes: a lake's files are read the same way whether
/// they arrived from a directory or a bucket.
pub fn file_summary(bytes: &[u8]) -> Result<FileSummary, String> {
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
        bytes::Bytes::copy_from_slice(bytes),
    )
    .map_err(|e| format!("parquet summary: {e}"))?;
    let arrow = reader.schema().clone();
    let mut columns = Vec::with_capacity(arrow.fields().len());
    for f in arrow.fields() {
        let ty = delta_type(f).ok_or_else(|| {
            format!(
                "column `{}` has no Delta type for {:?}",
                f.name(),
                f.data_type()
            )
        })?;
        columns.push((f.name().clone(), ty));
    }
    let metadata = reader.metadata();
    // The row count is the sum over row groups.
    let rows: u64 = metadata
        .row_groups()
        .iter()
        .map(|g| g.num_rows() as u64)
        .sum();

    // Bounds come from the Parquet statistics the writer already computed, folded per
    // column across row groups. A column with no statistics simply gets none here —
    // claiming a bound that was not measured is worse than not skipping.
    let mut summary = FileSummary {
        columns,
        rows,
        ..FileSummary::default()
    };
    let skip_unsigned = |ty: &DataType| {
        matches!(
            ty,
            DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64
                | DataType::Decimal128(_, _)
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::Struct(_)
                | DataType::List(_)
        )
    };
    for field in arrow.fields().iter() {
        if skip_unsigned(field.data_type()) {
            continue;
        }
        // The Parquet metadata's column order is NOT the Arrow schema's: a struct column
        // (the `variant` half of a document) expands into one leaf column per member, so a
        // field AFTER it would be read from the wrong leaf — a bound and a null count
        // attributed to the wrong name, which a reader then uses to skip the file. Resolve
        // each field to its leaf by PATH instead of trusting the index.
        let Some(leaf) = leaf_of(metadata, field.name()) else {
            continue;
        };
        let mut min: Option<serde_json::Value> = None;
        let mut max: Option<serde_json::Value> = None;
        let mut nulls: u64 = 0;
        let mut counted = true;
        for group in metadata.row_groups() {
            let Some(column) = group.columns().get(leaf) else {
                counted = false;
                break;
            };
            let Some(stats) = column.statistics() else {
                counted = false;
                break;
            };
            match stats.null_count_opt() {
                Some(n) => nulls += n,
                None => {
                    counted = false;
                    break;
                }
            }
            match bounds(stats, field.data_type()) {
                Some((lo, hi)) => {
                    min = Some(match min {
                        None => lo,
                        Some(prev) => pick(prev, lo, true),
                    });
                    max = Some(match max {
                        None => hi,
                        Some(prev) => pick(prev, hi, false),
                    });
                }
                None => {
                    counted = false;
                    break;
                }
            }
        }
        if !counted {
            continue;
        }
        if let Some(lo) = min {
            summary.min.insert(field.name().clone(), lo);
        }
        if let Some(hi) = max {
            summary.max.insert(field.name().clone(), hi);
        }
        summary
            .nulls
            .insert(field.name().clone(), serde_json::Value::from(nulls));
    }
    Ok(summary)
}

/// The smaller (or larger) of two bounds of the same column. Numbers compare numerically,
/// strings lexicographically — which is what the Parquet statistics were built from.
fn pick(a: serde_json::Value, b: serde_json::Value, want_min: bool) -> serde_json::Value {
    let less = match (&a, &b) {
        // Integers compare exactly: f64 rounds past 2^53, which would keep the wrong
        // extreme in a folded bound.
        (serde_json::Value::Number(x), serde_json::Value::Number(y)) => {
            match (x.as_i64(), y.as_i64()) {
                (Some(x), Some(y)) => x <= y,
                _ => match (x.as_u64(), y.as_u64()) {
                    (Some(x), Some(y)) => x <= y,
                    _ => x.as_f64() <= y.as_f64(),
                },
            }
        }
        (serde_json::Value::String(x), serde_json::Value::String(y)) => x <= y,
        (serde_json::Value::Bool(x), serde_json::Value::Bool(y)) => x <= y,
        _ => true,
    };
    if less == want_min { a } else { b }
}

/// One row group's `(min, max)` for a column, as JSON, or `None` when the type has no
/// scalar form here. Strings are cut to the 32 characters Delta's stats schema promises:
/// a longer bound is reported as a prefix, never as a different value.
fn bounds(
    stats: &parquet::file::statistics::Statistics,
    ty: &DataType,
) -> Option<(serde_json::Value, serde_json::Value)> {
    use parquet::file::statistics::Statistics;
    let num = |n: i64| serde_json::Value::from(n);
    let float = |f: f64| serde_json::Number::from_f64(f).map(serde_json::Value::Number);
    match (stats, ty) {
        (Statistics::Boolean(s), DataType::Boolean) => Some((
            serde_json::Value::Bool(*s.min_opt()?),
            serde_json::Value::Bool(*s.max_opt()?),
        )),
        (Statistics::Int32(s), DataType::Int8 | DataType::Int16 | DataType::Int32) => {
            Some((num(*s.min_opt()? as i64), num(*s.max_opt()? as i64)))
        }
        (Statistics::Int64(s), DataType::Int64) => Some((num(*s.min_opt()?), num(*s.max_opt()?))),
        (Statistics::Float(s), DataType::Float32) => {
            Some((float(*s.min_opt()? as f64)?, float(*s.max_opt()? as f64)?))
        }
        (Statistics::Double(s), DataType::Float64) => {
            Some((float(*s.min_opt()?)?, float(*s.max_opt()?)?))
        }
        (Statistics::ByteArray(s), DataType::Utf8) => {
            let lo = std::str::from_utf8(s.min_bytes_opt()?).ok()?;
            let hi = std::str::from_utf8(s.max_bytes_opt()?).ok()?;
            // A prefix is <= the value, so truncation is a valid LOWER bound; it is NOT an
            // upper bound, so the max is kept whole — a truncated max would let a reader
            // skip a file that still holds matching rows.
            let floor = serde_json::Value::String(lo.chars().take(32).collect());
            Some((floor, serde_json::Value::String(hi.to_string())))
        }
        _ => None,
    }
}

/// Arrow → Delta type name. Unsigned integers have no Delta type of their own, so they
/// WIDEN into the signed type that holds every value (the alternative is a column that
/// cannot be written at all, or a narrowing cast that loses data).
fn delta_type(field: &ArrowField) -> Option<String> {
    let ty = field.data_type();
    let is_variant = field
        .metadata()
        .get("ARROW:extension:name")
        .is_some_and(|n| n == "arrow.parquet.variant");
    if is_variant {
        return Some("variant".to_string());
    }
    Some(match ty {
        DataType::Boolean => "boolean".to_string(),
        DataType::Int8 => "byte".to_string(),
        DataType::Int16 => "short".to_string(),
        DataType::Int32 => "integer".to_string(),
        DataType::Int64 => "long".to_string(),
        DataType::UInt8 => "short".to_string(),
        DataType::UInt16 => "integer".to_string(),
        DataType::UInt32 => "long".to_string(),
        DataType::UInt64 => "decimal(20,0)".to_string(),
        DataType::Float32 => "float".to_string(),
        DataType::Float64 => "double".to_string(),
        DataType::Utf8 | DataType::LargeUtf8 => "string".to_string(),
        // A UUID key is `FixedSizeBinary(16)`: one Delta type, `binary`,
        // covers every byte string — the width is the writer's business.
        DataType::Binary | DataType::LargeBinary | DataType::FixedSizeBinary(_) => {
            "binary".to_string()
        }
        DataType::Date32 => "date".to_string(),
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, Some(tz))
            if tz.as_ref() == "UTC" =>
        {
            "timestamp".to_string()
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, _) => {
            "timestamp_ntz".to_string()
        }
        DataType::Decimal128(p, s) => format!("decimal({p},{s})"),
        DataType::Struct(fields) => {
            let inner = fields
                .iter()
                .map(|f| {
                    let t = delta_type(f)?;
                    Some(format!("\"{}\":\"{}\"", f.name(), t))
                })
                .collect::<Option<Vec<_>>>()?;
            format!("struct<{}>", inner.join(","))
        }
        DataType::List(fields) => {
            let t = delta_type(fields)?;
            format!("array<{t}>")
        }
        _ => return None,
    })
}

/// The fields an existing schema declares, in order, with any NEW ones appended.
///
/// A commit describes a table, not the file that happened to trigger it: dropping a field
/// because this window did not carry it would hand a reader a table that quietly lost a
/// column (and the Delta metadata would disagree with the files already in `data/`).
fn union_columns(
    existing_schema: &str,
    file: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    // The stored schema is the table's declaration, not a hint: a string that does not
    // parse must refuse the commit, never narrow the table to this window's columns.
    let parsed = serde_json::from_str::<serde_json::Value>(existing_schema)
        .map_err(|e| format!("the log's schemaString does not parse: {e}"))?;
    let fields = parsed["fields"]
        .as_array()
        .ok_or_else(|| "the log's schemaString has no `fields` array".to_string())?;
    for field in fields {
        if let (Some(name), Some(ty)) = (field["name"].as_str(), field["type"].as_str()) {
            out.push((name.to_string(), ty.to_string()));
        }
    }
    for (name, ty) in file {
        if !out.iter().any(|(kept, _)| kept == name) {
            out.push((name.clone(), ty.clone()));
        }
    }
    Ok(out)
}

/// The partition values that place a file in the table's key space, by column.
pub type Partition = Vec<(String, String)>;

/// One file an `add` action names, and the partition values that place it.
///
/// A partitioned table keeps one directory per value (`data/org=1/…`), and Delta carries the
/// same value as a STRING in the action — the directory is a convention a reader may use, the
/// action is what a reader is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Addition {
    /// Where the file sits inside its table directory — a lake key, not a path on one
    /// machine's disk, because a lake may be a bucket.
    pub path: String,
    /// `(column, value)` for each partition column; empty for an unpartitioned table.
    pub partition: Partition,
    /// The bytes the file holds. A store has no `stat`, and the writer just wrote them.
    pub size: u64,
}

impl Addition {
    pub fn plain(path: impl Into<String>, size: u64) -> Self {
        Self {
            path: path.into(),
            partition: Vec::new(),
            size,
        }
    }
}

/// The Delta schema JSON: a struct of the columns, by NAME. Delta identifies columns by
/// name, so the Parquet field ids okm stamps for its own readers are not needed here.
///
/// Key columns carry `{"okm.key": "true"}` in their metadata. That is the one thing a
/// reader cannot derive from the file: which columns are a document's IDENTITY, and
/// therefore what "the same row" means when history is folded into current state.
fn schema_json(columns: &[(String, String)], keys: &[String]) -> String {
    let fields: Vec<String> = columns
        .iter()
        .map(|(name, ty)| {
            let metadata = if keys.iter().any(|k| k == name) {
                "{\"okm.key\":\"true\"}".to_string()
            } else {
                "{}".to_string()
            };
            format!(
                "{{\"name\":{},\"type\":{},\"nullable\":true,\"metadata\":{}}}",
                serde_json::Value::String(name.clone()),
                serde_json::Value::String(ty.clone()),
                metadata
            )
        })
        .collect();
    format!("{{\"type\":\"struct\",\"fields\":[{}]}}", fields.join(","))
}

/// What the log already says — read back so a commit knows what it is adding to.
#[derive(Default)]
struct LogState {
    max_version: Option<u64>,
    table_id: Option<String>,
    schema: Option<String>,
    /// The `protocol` action as it was written, so a checkpoint can restate it verbatim
    /// instead of inventing a feature list from the schema.
    protocol: Option<serde_json::Value>,
    /// The `metaData` action as it was written: id, schema, partition columns, created time.
    meta: Option<serde_json::Value>,
    /// Membership: what a reader would see now.
    files: BTreeSet<String>,
    /// The same files in the order the log added them — a window's order IS the version
    /// that added it, and folding history needs that order, not a name sort.
    order: Vec<String>,
    /// Every file a `remove` action took out of the table, and the version that did it —
    /// what a vacuum needs to tell "history still covers this file" from "nothing does".
    removed: Vec<(String, u64)>,
    /// The columns the table is partitioned by, as `metaData` declares them.
    partition: Vec<String>,
    /// Where each live file sits in the key space, by path.
    partitions: HashMap<String, Partition>,
    /// The version the state was read from, when the read started at a checkpoint. A reader
    /// that starts there does not know — and must not need — anything older.
    from_checkpoint: Option<u64>,
}

/// One action applied to a log state.
///
/// A version and a checkpoint carry the SAME action vocabulary, which is the whole point: a
/// checkpoint is not a second format, it is the log's own actions with the history already
/// resolved. `version` is `None` for every action a checkpoint states — a checkpoint does not
/// name a version, it IS one.
fn absorb(state: &mut LogState, action: &serde_json::Value, version: Option<u64>) {
    if let Some(protocol) = action.get("protocol") {
        state.protocol = Some(protocol.clone());
    }
    if let Some(meta) = action.get("metaData") {
        if let Some(id) = meta.get("id").and_then(|v| v.as_str()) {
            state.table_id = Some(id.to_string());
        }
        if let Some(schema) = meta.get("schemaString").and_then(|v| v.as_str()) {
            state.schema = Some(schema.to_string());
        }
        if let Some(columns) = meta.get("partitionColumns").and_then(|v| v.as_array()) {
            state.partition = columns
                .iter()
                .filter_map(|c| c.as_str().map(|c| c.to_string()))
                .collect();
        }
        state.meta = Some(meta.clone());
    }
    if let Some(add) = action.get("add")
        && let Some(p) = add.get("path").and_then(|v| v.as_str())
    {
        let values = add
            .get("partitionValues")
            .and_then(|v| v.as_object())
            .map(|object| {
                object
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .as_str()
                            .map(|value| (name.clone(), value.to_string()))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        state.partitions.insert(p.to_string(), values);
        if state.files.insert(p.to_string()) {
            state.order.push(p.to_string());
        }
    }
    if let Some(remove) = action.get("remove")
        && let Some(p) = remove.get("path").and_then(|v| v.as_str())
    {
        state.files.remove(p);
        state.order.retain(|kept| kept != p);
        // A checkpoint restates the removals a reader would otherwise have to replay, so the
        // version that removed the file travels IN the action: the version of the artifact the
        // action sits in is the checkpoint's, and retention is decided on the removal's.
        let removed_at = remove
            .get("removedAtVersion")
            .and_then(|v| v.as_u64())
            .or(version)
            .unwrap_or(0);
        state.removed.push((p.to_string(), removed_at));
    }
}

/// The version a checkpoint's file name states.
fn checkpoint_version(name: &str) -> Option<u64> {
    name.strip_suffix(".checkpoint.json")?.parse().ok()
}

fn read_log(store: &dyn LakeStore, table: &str) -> Result<LogState, String> {
    read_log_upto(store, table, None)
}

/// The log AS OF a version: what a reader at version `upto` would see.
///
/// Delta's whole point is that a version is addressable — a baseline may name an old one and
/// the lake will have moved on since (ADR-0071 §1). `None` is the live state.
fn read_log_upto(
    store: &dyn LakeStore,
    table: &str,
    upto: Option<u64>,
) -> Result<LogState, String> {
    let log = crate::store::table_key(table, "_delta_log/");
    let mut state = LogState::default();
    let mut versions: Vec<(u64, String)> = Vec::new();
    let mut checkpoints: Vec<(u64, String)> = Vec::new();
    for entry in store.list(&log)? {
        let name = entry.path.strip_prefix(log.as_str()).unwrap_or(&entry.path);
        // A checkpoint is a reader's optimisation, and the newest one is where reading
        // starts. Versions stay the format's authority: a checkpoint only saves reading
        // the versions before it.
        if let Some(version) = checkpoint_version(name) {
            checkpoints.push((version, entry.path));
            continue;
        }
        // Only `NNN.json` counts: `.json.tmp` is a commit in flight.
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if stem.contains('.') {
            continue;
        }
        if let Ok(version) = stem.parse::<u64>() {
            versions.push((version, entry.path));
        }
    }
    checkpoints.sort();
    versions.sort();
    if let Some(upto) = upto {
        checkpoints.retain(|(version, _)| *version <= upto);
        versions.retain(|(version, _)| *version <= upto);
    }

    let mut from = None;
    if let Some((version, key)) = checkpoints.pop() {
        for action in actions_of(store, &key)? {
            absorb(&mut state, &action, None);
        }
        // The checkpoint states the log AS OF this version: that is the newest one seen so
        // far, even if the version files behind it were reclaimed.
        state.max_version = Some(version);
        state.from_checkpoint = Some(version);
        from = Some(version);
    }
    for (version, key) in versions {
        if from.is_some_and(|start| version <= start) {
            continue;
        }
        for action in actions_of(store, &key)? {
            absorb(&mut state, &action, Some(version));
        }
        state.max_version = Some(version);
    }
    Ok(state)
}

/// The actions one log artifact holds, in order.
fn actions_of(store: &dyn LakeStore, key: &str) -> Result<Vec<serde_json::Value>, String> {
    let text = String::from_utf8(store.get(key)?).map_err(|e| format!("{key}: {e}"))?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(|e| format!("{key}: {e}")))
        .collect()
}

/// A table id that is stable for a directory: Delta only requires uniqueness, and a
/// drain re-run must not invent a new identity for the same table.
fn table_id(table: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    table.hash(&mut hasher);
    let h = hasher.finish();
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        (h >> 32) as u32,
        (h >> 16) as u16,
        (h >> 4) as u16 & 0x0fff,
        (h as u16) & 0x0fff,
        h & 0x000f_ffff_ffff_ffff
    )
}

/// Commit `files` (each already written into `<table_dir>/data/`) as the next version.
///
/// A file already named in the log is skipped, so draining twice over the same window
/// cannot double-count it. The version file is written under a `.tmp` name and renamed
/// into place: a reader that lists `NNN.json` never sees a half-written commit.
pub fn commit_files(
    store: &dyn LakeStore,
    table: &str,
    files: &[Addition],
    keys: &[String],
) -> Result<Commit, String> {
    let state = read_log(store, table)?;

    if files.is_empty() {
        return Err("no data files to commit".to_string());
    }

    // Which files are new, and what each one holds. A path is recorded relative to the
    // table directory, which is what the specification wants and what makes the table
    // relocatable — including the partition directory a file sits in.
    struct Add {
        path: String,
        partition: Partition,
        size: u64,
        stats: String,
    }
    let mut adds: Vec<Add> = Vec::new();
    let mut summary: Option<FileSummary> = None;
    let mut partition: Vec<String> = Vec::new();
    for file in files {
        let relative = file.path.clone();
        let size = file.size;
        let summary_of_file =
            file_summary(&store.get(&crate::store::table_key(table, &relative))?)?;
        // A table is partitioned by ONE set of columns for its whole life: a reader that was
        // told `partitionColumns` reuses that answer, so a window may not change it.
        let names: Vec<String> = file
            .partition
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        if partition.is_empty() {
            partition = names;
        } else if partition != names {
            return Err(format!(
                "this table is partitioned by {partition:?}; this window would write {names:?}"
            ));
        }
        if !state.files.contains(&relative) {
            adds.push(Add {
                path: relative,
                partition: file.partition.clone(),
                size,
                stats: stats_json(&summary_of_file),
            });
        }
        summary.get_or_insert(summary_of_file);
    }
    if !state.partition.is_empty() && partition != state.partition {
        return Err(format!(
            "this table is partitioned by {:?}; this window would write {partition:?}",
            state.partition
        ));
    }
    if state.partition.is_empty() && !partition.is_empty() && state.max_version.is_some() {
        return Err(format!(
            "this table was written unpartitioned; a window cannot start partitioning it by {partition:?}"
        ));
    }

    // Every file a window writes carries the declared schema, so any of them describes
    // the table; the first one we looked at is the one the metadata quotes.
    let summary = summary.ok_or_else(|| "no data files to commit".to_string())?;
    // The table's schema is the UNION of what its files carry, never narrowed by the last
    // one: the `variant` column shows up only in windows that wrote open fields, and a
    // window without them must not retract the column from a table that already declared
    // it — a reader would lose the file's other half (ADR-0058 § Amendment).
    let columns = match state.schema.as_deref() {
        Some(existing) => union_columns(existing, &summary.columns)?,
        None => summary.columns.clone(),
    };
    let schema = schema_json(&columns, keys);
    let has_variant = columns.iter().any(|(_, ty)| ty == "variant");

    let version = state.max_version.map(|v| v + 1).unwrap_or(0);
    let mut actions: Vec<serde_json::Value> = Vec::new();

    // The protocol is written once, and again only if a variant column changes the
    // features — a table that starts as plain parquet must say so before a reader
    // takes its schema for the truth.
    if version == 0 || has_variant {
        let mut protocol = serde_json::json!({
            "minReaderVersion": if has_variant { 3 } else { 1 },
            "minWriterVersion": if has_variant { 7 } else { 2 },
        });
        if has_variant {
            protocol["readerFeatures"] = serde_json::json!(["variantType"]);
            protocol["writerFeatures"] = serde_json::json!(["variantType"]);
        }
        actions.push(serde_json::json!({ "protocol": protocol }));
    }

    // The schema is written once, and again when it changed (a new declared field).
    if state.schema.as_deref() != Some(schema.as_str()) {
        actions.push(serde_json::json!({
            "metaData": {
                "id": state.table_id.clone().unwrap_or_else(|| table_id(table)),
                "format": { "provider": "parquet", "options": {} },
                "schemaString": schema,
                "partitionColumns": partition,
                "configuration": {},
                "createdTime": now_ms(),
            }
        }));
    }

    let modification = now_ms();
    for add in &adds {
        actions.push(serde_json::json!({
            "add": {
                "path": add.path,
                "partitionValues": partition_object(&add.partition),
                "size": add.size,
                "modificationTime": modification,
                "dataChange": true,
                "stats": add.stats,
            }
        }));
    }

    let added = adds.len();
    write_actions(store, table, version, &actions, added)
}

/// A partition's values as Delta states them: strings, keyed by column.
fn partition_object(partition: &Partition) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    for (name, value) in partition {
        object.insert(name.clone(), serde_json::Value::String(value.clone()));
    }
    serde_json::Value::Object(object)
}

/// One commit: the actions, claimed under their final name with a create-only write.
///
/// Locally that is a `create_new`; on a bucket it is a conditional PUT. Both mean a reader
/// listing `NNN.json` never sees a half-written commit, and a version that already exists
/// is somebody else's — reported rather than overwritten.
fn write_actions(
    store: &dyn LakeStore,
    table: &str,
    version: u64,
    actions: &[serde_json::Value],
    added: usize,
) -> Result<Commit, String> {
    let path = crate::store::table_key(table, &format!("_delta_log/{version:020}.json"));
    // A `serde_json::Value` always serialises; the error would mean a bug in this
    // function's own construction, so it is reported rather than assumed away.
    let mut body = String::new();
    for action in actions {
        let line = serde_json::to_string(action).map_err(|e| format!("action: {e}"))?;
        body.push_str(&line);
        body.push('\n');
    }
    if !store.put_new(&path, body.as_bytes())? {
        return Err(format!(
            "{path} already exists: another writer claimed version {version}"
        ));
    }
    Ok(Commit {
        version,
        path,
        added,
    })
}

/// the table's schema string (which is where the key columns are marked).
pub fn files_in_order(store: &dyn LakeStore, table: &str) -> Result<Vec<String>, String> {
    Ok(read_log(store, table)?.order)
}

/// The table's live files as of a version — [`files_in_order`] for a reader that names one.
///
/// This is what a lake reference is checked against (ADR-0071 §4): the pointer says version V
/// covered segment S, and the answer has to come from V's own state, not from a lake that has
/// drained three more windows since.
pub fn files_in_order_at_version(
    store: &dyn LakeStore,
    table: &str,
    version: u64,
) -> Result<Vec<String>, String> {
    Ok(read_log_upto(store, table, Some(version))?.order)
}

/// The table's live files with the partition values each one carries, in log order.
///
/// A fold writes its output into the same partition directories as the files it replaces, so
/// it has to know which value each file belongs to — the log says, the path only hints.
pub fn live_adds(store: &dyn LakeStore, table: &str) -> Result<Vec<(String, Partition)>, String> {
    let state = read_log(store, table)?;
    Ok(state
        .order
        .into_iter()
        .map(|path| {
            let values = state.partitions.get(&path).cloned().unwrap_or_default();
            (path, values)
        })
        .collect())
}

/// Files that left the table, with the version that removed them, and the newest version.
///
/// A file that was removed and later re-added with the same path is not listed: it is in the
/// table again, and deleting it would delete a live file. That cannot happen with this
/// writer's names (a fold's name carries its version), but the check costs one set lookup.
pub fn removed_files(
    store: &dyn LakeStore,
    table: &str,
) -> Result<(Vec<(String, u64)>, u64), String> {
    let state = read_log(store, table)?;
    let latest = state.max_version.unwrap_or(0);
    let gone = state
        .removed
        .into_iter()
        .filter(|(path, _)| !state.files.contains(path))
        .collect();
    Ok((gone, latest))
}

/// Every file the table has ever added — the set a vacuum deletes from disk. A path here that
/// is not in `files_in_order` is a file the table no longer reads.
pub fn added_files(store: &dyn LakeStore, table: &str) -> Result<Vec<String>, String> {
    let state = read_log(store, table)?;
    let mut all: Vec<String> = state.order;
    all.extend(state.removed.into_iter().map(|(path, _)| path));
    all.sort();
    all.dedup();
    Ok(all)
}

/// The version a commit would take next.
pub fn next_version(store: &dyn LakeStore, table: &str) -> Result<u64, String> {
    Ok(read_log(store, table)?
        .max_version
        .map(|v| v + 1)
        .unwrap_or(0))
}

/// The version a reader starts at: the newest checkpoint, if the table has one.
///
/// A reader needs nothing older than this line, which is what makes the checkpoint worth
/// writing — and what makes reclaiming the versions behind it legal.
pub fn checkpoint_at(store: &dyn LakeStore, table: &str) -> Result<Option<u64>, String> {
    Ok(read_log(store, table)?.from_checkpoint)
}

/// What one checkpoint wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    /// The version whose state it states.
    pub version: u64,
    /// The log key it was written under.
    pub path: String,
    /// Live files it names.
    pub files: usize,
}

/// State the log as of its newest version, in ONE artifact.
///
/// The artifact carries the log's OWN actions — the protocol, the table's `metaData`, and one
/// `add` per live file in log order — with every `remove` resolved away. That is what makes it
/// a checkpoint rather than a second format: the reader's action loop is the same one, it just
/// starts here instead of at version 0 (ADR-0065).
///
/// It is claimed with a create-only write, like a version: two writers may not disagree about
/// what one version's state was. Asking for a checkpoint of a version that already has one
/// answers with it rather than writing a second.
pub fn write_checkpoint(store: &dyn LakeStore, table: &str) -> Result<Checkpoint, String> {
    let state = read_log(store, table)?;
    let version = state
        .max_version
        .ok_or_else(|| format!("{table}: this table has no version to checkpoint"))?;
    let path = crate::store::table_key(table, &format!("_delta_log/{version:020}.checkpoint.json"));
    if state.from_checkpoint == Some(version) {
        return Ok(Checkpoint {
            version,
            path,
            files: state.order.len(),
        });
    }

    let mut actions: Vec<serde_json::Value> = Vec::new();
    // The protocol and the schema travel verbatim: a checkpoint that restated them from the
    // files would be a second opinion about the table's identity.
    if let Some(protocol) = &state.protocol {
        actions.push(serde_json::json!({ "protocol": protocol }));
    }
    if let Some(meta) = &state.meta {
        actions.push(serde_json::json!({ "metaData": meta }));
    }
    for live in &state.order {
        let partition = state.partitions.get(live).cloned().unwrap_or_default();
        let key = crate::store::table_key(table, live);
        let size = store
            .head(&key)?
            .ok_or_else(|| format!("{key}: a live file is missing, so its state cannot be stated"))?
            .size;
        actions.push(serde_json::json!({
            "add": {
                "path": live,
                "partitionValues": partition_object(&partition),
                "size": size,
                "modificationTime": now_ms(),
                // A checkpoint restates files a reader already had; it changes no data.
                "dataChange": false,
            }
        }));
    }
    // A checkpoint exists to make the versions behind it unreachable, so it has to carry what
    // those versions said. A `remove` whose file is still in `data/` is the only thing naming a
    // byte vacuum may reclaim, and forgetting it here leaks that file for good: the versions
    // that named it are gone, the live set never names it, and no reader would miss it.
    //
    // A removal whose file is already gone is NOT restated — there is nothing left to reclaim,
    // and a table that folds forever must not carry its whole history in every checkpoint. The
    // newest of two removals of one path wins, because retention is decided on it.
    let mut tombstones: std::collections::BTreeMap<&str, u64> = std::collections::BTreeMap::new();
    for (gone, removed_at) in &state.removed {
        if state.files.contains(gone) {
            // Removed and added again: the file is live, and it is restated above.
            continue;
        }
        tombstones
            .entry(gone.as_str())
            .and_modify(|kept| *kept = (*kept).max(*removed_at))
            .or_insert(*removed_at);
    }
    for (gone, removed_at) in tombstones {
        if store.head(&crate::store::table_key(table, gone))?.is_none() {
            continue;
        }
        actions.push(serde_json::json!({
            "remove": {
                "path": gone,
                // The version that removed it, restated: a reader of the checkpoint has to be
                // able to decide retention without the version file that said so.
                "removedAtVersion": removed_at,
                "deletionTimestamp": now_ms(),
                "dataChange": false,
            }
        }));
    }

    let mut body = String::new();
    for action in &actions {
        let line = serde_json::to_string(action).map_err(|e| format!("action: {e}"))?;
        body.push_str(&line);
        body.push('\n');
    }
    if !store.put_new(&path, body.as_bytes())? {
        return Err(format!(
            "{path} already exists: another writer checkpointed version {version}"
        ));
    }
    Ok(Checkpoint {
        version,
        path,
        files: state.order.len(),
    })
}

/// The table's current schema string, if it has one yet.
pub fn schema_string(store: &dyn LakeStore, table: &str) -> Result<Option<String>, String> {
    Ok(read_log(store, table)?.schema)
}

/// One commit that REPLACES files: every `removes` entry leaves the table, `add` joins it.
///
/// This is the shape a fold needs — dropping history for a file that holds current state of
/// the same table. Protocol and schema are not rewritten: the replacing files carry the same
/// columns as the ones they replace, and a commit that restated the schema would only give a
/// reader a second chance to disagree with it.
pub fn commit_compaction(
    store: &dyn LakeStore,
    table: &str,
    removes: &[String],
    adds: &[Addition],
    keys: &[String],
) -> Result<Commit, String> {
    if removes.is_empty() {
        return Err("no files to remove: a fold that replaces nothing is a drain".to_string());
    }
    // A fold may resolve every key away (the table is now empty); then it removes files
    // and adds none, which is a state a reader has to be able to see.
    let state = read_log(store, table)?;
    for path in removes {
        if !state.files.contains(path) {
            return Err(format!("{path} is not in this table's log"));
        }
    }

    let version = state.max_version.map(|v| v + 1).unwrap_or(0);
    let mut actions: Vec<serde_json::Value> = Vec::new();
    if version == 0 || state.schema.is_none() {
        return Err("the folded file does not carry the table's schema".to_string());
    }

    // Every add first, so the schema is checked against what the table already declares: a
    // fold that changed a column would be a different table, not a fold of this one.
    struct Add {
        path: String,
        partition: Vec<(String, String)>,
        size: u64,
        stats: String,
    }
    let mut kept: Vec<Add> = Vec::new();
    for addition in adds {
        let relative = addition.path.clone();
        let summary = file_summary(&store.get(&crate::store::table_key(table, &relative))?)?;
        let union = union_columns(&state.schema.clone().unwrap_or_default(), &summary.columns)?;
        if schema_json(&union, keys) != state.schema.clone().unwrap_or_default() {
            return Err(format!(
                "{}: the folded file does not carry the table's schema",
                addition.path
            ));
        }
        kept.push(Add {
            path: relative,
            partition: addition.partition.clone(),
            size: addition.size,
            stats: stats_json(&summary),
        });
    }

    let stamp = now_ms();
    for path in removes {
        actions.push(serde_json::json!({
            "remove": {
                "path": path,
                "deletionTimestamp": stamp,
                "dataChange": true,
            }
        }));
    }
    for add in &kept {
        actions.push(serde_json::json!({
            "add": {
                "path": add.path,
                "partitionValues": partition_object(&add.partition),
                "size": add.size,
                "modificationTime": stamp,
                "dataChange": true,
                "stats": add.stats,
            }
        }));
    }

    let added = kept.len();
    write_actions(store, table, version, &actions, added)
}

/// without opening it; a file whose statistics were not computed gets the row count only.
fn stats_json(file: &FileSummary) -> String {
    let mut stats = serde_json::Map::new();
    stats.insert("numRecords".into(), serde_json::Value::from(file.rows));
    if !file.min.is_empty() {
        stats.insert(
            "minValues".into(),
            serde_json::Value::Object(file.min.clone()),
        );
        stats.insert(
            "maxValues".into(),
            serde_json::Value::Object(file.max.clone()),
        );
    }
    if !file.nulls.is_empty() {
        stats.insert(
            "nullCount".into(),
            serde_json::Value::Object(file.nulls.clone()),
        );
    }
    serde_json::Value::Object(stats).to_string()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The lake a table directory sits in, and the table's own name there. A verb given a
/// directory means exactly this: a local lake one level up, and the directory's name as the
/// table. The store form is what a bucket uses, and both end in the same code.
pub(crate) fn lake_of(table_dir: &Path) -> Result<(LocalFs, String), String> {
    let table = table_dir
        .file_name()
        .ok_or_else(|| format!("{}: no table name", table_dir.display()))?
        .to_string_lossy()
        .to_string();
    let root = table_dir
        .parent()
        .ok_or_else(|| format!("{}: no lake root", table_dir.display()))?;
    Ok((LocalFs::new(root), table))
}

/// [`commit_files`] for a lake that is a directory.
pub fn commit_files_at(
    table_dir: &Path,
    files: &[Addition],
    keys: &[String],
) -> Result<Commit, String> {
    let (store, table) = lake_of(table_dir)?;
    commit_files(&store, &table, files, keys)
}

/// [`commit_compaction`] for a lake that is a directory.
pub fn commit_compaction_at(
    table_dir: &Path,
    removes: &[String],
    adds: &[Addition],
    keys: &[String],
) -> Result<Commit, String> {
    let (store, table) = lake_of(table_dir)?;
    commit_compaction(&store, &table, removes, adds, keys)
}

/// [`files_in_order`] for a lake that is a directory.
pub fn files_in_order_at(table_dir: &Path) -> Result<Vec<String>, String> {
    let (store, table) = lake_of(table_dir)?;
    files_in_order(&store, &table)
}

/// [`live_adds`] for a lake that is a directory.
pub fn live_adds_at(table_dir: &Path) -> Result<Vec<(String, Partition)>, String> {
    let (store, table) = lake_of(table_dir)?;
    live_adds(&store, &table)
}

/// [`removed_files`] for a lake that is a directory.
pub fn removed_files_at(table_dir: &Path) -> Result<(Vec<(String, u64)>, u64), String> {
    let (store, table) = lake_of(table_dir)?;
    removed_files(&store, &table)
}

/// [`added_files`] for a lake that is a directory.
pub fn added_files_at(table_dir: &Path) -> Result<Vec<String>, String> {
    let (store, table) = lake_of(table_dir)?;
    added_files(&store, &table)
}

/// [`next_version`] for a lake that is a directory.
pub fn next_version_at(table_dir: &Path) -> Result<u64, String> {
    let (store, table) = lake_of(table_dir)?;
    next_version(&store, &table)
}

/// [`schema_string`] for a lake that is a directory.
pub fn schema_string_at(table_dir: &Path) -> Result<Option<String>, String> {
    let (store, table) = lake_of(table_dir)?;
    schema_string(&store, &table)
}
