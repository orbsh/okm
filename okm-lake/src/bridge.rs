//! The typed export: a `Collection` or a `Graph` as Arrow `RecordBatch`es (ADR-0007,
//! ADR-0034). It lives in the drain crate, not in `okm-core`, because a batch IS the
//! format — and because core would otherwise carry Arrow and Parquet as dependencies
//! to write a store that has neither in it.
//!
//! The methods keep their names; the types they extend cannot be extended from here
//! (Rust forbids inherent impls across crates), so they are traits: `ToRecordBatch`
//! for a collection, `EdgeTable` for a graph. A caller adds one import and nothing
//! else changes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

//! Arrow RecordBatch bridge (ADR-0007 Phase 1 — eager export).
//!
//! Streams a collection's documents as Arrow `RecordBatch`es: the key fields and the
//! TLV payload fields become columns, with the schema generated from the
//! same `FieldDesc` tables the derive macros emit ("code as DDL" — one
//! struct is the single source for key encoding, payload encoding, index
//! slots, snapshot columns, and Arrow schema).
//!
//! This module reads bytes, not structs: key fields are big-endian slices
//! of the key encoding, payload fields are TLV-framed slices of the document
//! payload. Column builders copy those slices straight in — no intermediate
//! struct materialization on the export path.
//!
//! Read-only by contract (ADR-0007 Boundaries): nothing here writes back.

// The export side reads bytes this SDK wrote and assembles batches from arrays it
// built itself: a failure here is the codec/construction being wrong, not input
// (ADR-0040 — the import side, where the file is foreign, answers `Err` instead).
use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::datatypes::{DataType, Schema};

use okm_core::engine::storage::VirtualStorage;
use okm_core::model::field::{FieldDesc, FieldType};
use okm_core::model::index::Document;
use okm_core::model::key::KeyEncode;
// The graph's edge table (and the variant column it appends) is a PARQUET
// shape, so these two are too: `--features arrow` alone must stay buildable.
use crate::columns::arrow_type;
use okm_core::model::document::Collection;
use okm_core::model::graph::EdgeKey;
use okm_core::model::graph::{Graph, GraphEncode};
use okm_core::acc::Value as AccValue;
use okm_value::Variant;

/// Columnar projection of a collection: key fields then payload fields, in
/// declaration order within each half. Two sources, one schema.
struct Projection<K: KeyEncode, R: Document<Key = K>> {
    key_fields: &'static [FieldDesc],
    row_fields: &'static [FieldDesc],
    /// `#[ok_redact]` fields (ADR-0069 §4): the column is declared and stays in
    /// the file, every value in it is NULL. Taken from the declaration rather than
    /// from a runtime list, so an export cannot be configured into leaking one.
    redacted: &'static [&'static str],
    _marker: std::marker::PhantomData<(K, R)>,
}

impl<K: KeyEncode, R: Document<Key = K>> Projection<K, R> {
    fn new() -> Self {
        let key_fields = <K as KeyEncode>::FIELDS;
        let row_fields = <R as Document>::FIELDS;
        Self {
            key_fields,
            row_fields,
            redacted: <R as Document>::REDACTED,
            _marker: std::marker::PhantomData,
        }
    }

    fn total_width(&self) -> usize {
        self.key_fields.iter().map(|f| f.width).sum::<usize>()
            + self.row_fields.iter().map(|f| f.width).sum::<usize>()
    }
}

/// Per-row-field `id bytes → label` maps for the categorical fields (ADR-0032),
/// each from ONE prefix scan of that field's id face. Empty for a table with no
/// `Vocab` field.
///
/// The scan is bounded by the VOCABULARY, not by the row count, and export is a
/// read path, so it is legal here (`BatchStore` refuses ordered reads, but a
/// snapshot never runs against a pending batch). Rows then resolve by an
/// in-memory lookup on the id bytes — no per-row probe, and no width matching:
/// the map key IS the payload slice.
fn vocab_labels<S: VirtualStorage + ?Sized>(
    store: &S,
    header: &[u8],
    row_fields: &'static [FieldDesc],
) -> okm_core::error::Result<
    std::collections::HashMap<usize, std::collections::HashMap<Vec<u8>, String>>,
> {
    let mut out = std::collections::HashMap::new();
    for (fi, f) in row_fields.iter().enumerate() {
        let FieldType::Vocab(id_slot) = f.ty else {
            continue;
        };
        let mut prefix = header.to_vec();
        okm_core::model::index::write_slot(&mut prefix, id_slot);
        let mut by_id = std::collections::HashMap::new();
        for (suffix, label) in okm_core::engine::storage::scan_suffix_kv(store, &prefix)? {
            // A real entry of the id face is exactly the id width; the
            // bare-prefix singleton (the allocation cursor) is zero bytes and
            // falls out here by length.
            if suffix.len() != f.width {
                continue;
            }
            if let Ok(name) = String::from_utf8(label) {
                by_id.insert(suffix, name);
            }
        }
        out.insert(fi, by_id);
    }
    Ok(out)
}

/// The label maps for one collection: its ns header (`[part][ns]`, the same one
/// the intern hook writes through) plus the row fields of its projection.
/// Tables with no `Vocab` field pay one constant check and no scan.
fn labels_for<S: VirtualStorage, K: KeyEncode, R: Document<Key = K>>(
    collection: &Collection<S, K, R>,
    proj: &Projection<K, R>,
) -> okm_core::error::Result<
    std::collections::HashMap<usize, std::collections::HashMap<Vec<u8>, String>>,
> {
    if !R::HAS_VOCAB {
        return Ok(std::collections::HashMap::new());
    }
    let mut header = R::PARTITION_PREFIX.to_vec();
    header.extend_from_slice(R::NS_PREFIX);
    vocab_labels::<S>(collection.store(), &header, proj.row_fields)
}

/// Buffer adapter: arrow wants `Buffer` + length; the bytes come from a
/// caller-owned `Vec`. Each column is a contiguous BE run of the source
/// bytes, so per-column we produce (offset, len) views of the document buffer.
///
/// One `RecordBatch` per call: documents are appended column-wise into
/// `Vec<Vec<u8>>` scratch (column-major), then each column becomes a single
/// `Buffer` of concatenated fixed-width values — arrow primitives are
/// little-endian, so a byte-swapping copy is required per value.
fn build_batch<K: KeyEncode, R: Document<Key = K>>(
    proj: &Projection<K, R>,
    documents: &[(Vec<u8>, Option<Vec<u8>>)],
    labels: &std::collections::HashMap<usize, std::collections::HashMap<Vec<u8>, String>>,
) -> RecordBatch {
    let schema = okm_core::schema::CollectionSchema::of::<K, R>();
    let keys: Vec<Vec<u8>> = documents.iter().map(|(k, _)| k.clone()).collect();
    let rows: Vec<Option<okm_value::Dict>> = documents
        .iter()
        .map(|(_, v)| {
            v.as_deref()
                .map(|b| {
                    okm_core::v2::decode_typed_payload(&schema, b)
                        .expect("okm v2: document decode")
                })
        })
        .collect();
    let mut by_slot: std::collections::HashMap<u16, &std::collections::HashMap<Vec<u8>, String>> =
        std::collections::HashMap::new();
    for (fi, f) in proj.row_fields.iter().enumerate() {
        if let FieldType::Vocab(id_slot) = f.ty
            && let Some(m) = labels.get(&fi)
        {
            by_slot.insert(id_slot, m);
        }
    }
    let resolver = |slot: u16, id: &[u8]| -> Option<String> {
        by_slot.get(&slot).and_then(|m| m.get(id)).cloned()
    };
    let batch = crate::columns::record_batch(&schema, &keys, &rows, Some(&resolver))
        .expect("okm v2: record batch");
    if proj.redacted.is_empty() {
        return batch;
    }
    let schema_ref = batch.schema();
    let mut fields = Vec::with_capacity(batch.num_columns());
    let mut arrays: Vec<Arc<dyn arrow::array::Array>> = Vec::with_capacity(batch.num_columns());
    for (i, f) in schema_ref.fields().iter().enumerate() {
        fields.push(f.as_ref().clone());
        if proj.redacted.contains(&f.name().as_str()) {
            arrays.push(arrow::array::new_null_array(f.data_type(), batch.num_rows()));
        } else {
            arrays.push(batch.column(i).clone());
        }
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("batch construction")
}

/// `Variant` -> `parquet_variant::Variant` via the builder API (nested `Map`/`Array`
/// recurse; scalars map 1:1). UInt widens to i64 — Parquet's Variant integers are
/// signed, and OKM UInt fields are u64: values above i64::MAX wrap. This
/// is a documented export limitation, not a storage change.
fn push_variant<B: parquet_variant::VariantBuilderExt>(b: &mut B, v: &Variant) {
    match v.as_acc() {
        AccValue::Null => b.append_null(),
        AccValue::Bool(x) => b.append_value(*x),
        // Unsigned numbers widen to Parquet's signed Variant integer; the
        // declaration, not the value, carries the width.
        AccValue::Uint(x) => b.append_value(*x as i64),
        AccValue::Int(x) => b.append_value(*x),
        AccValue::Float(x) => b.append_value(*x),
        AccValue::Str(sv) => b.append_value(sv.as_str()),
        AccValue::Bytes(bv) => b.append_value(bv.as_slice()),
        AccValue::List(items) => {
            let mut lb = b.new_list();
            for it in items {
                push_variant(&mut lb, Variant::from_ref(it));
            }
            lb.finish();
        }
        AccValue::Map(_) => {
            // ObjectBuilder does not impl VariantBuilderExt — fields go
            // through keyed sub-builders / field builders.
            let mut ob = b.new_object();
            if let Some(map) = v.as_map() {
                push_variant_obj(&mut ob, map);
            }
            ob.finish();
        }
    }
}
fn push_variant_obj<S: parquet_variant::BuilderSpecificState>(
    ob: &mut parquet_variant::ObjectBuilder<'_, S>,
    map: &okm_value::Dict,
) {
    for (k, val) in map {
        match val.as_acc() {
            AccValue::Map(_) => {
                let mut sub = ob.new_object(k);
                if let Some(sub_map) = val.as_map() {
                    push_variant_obj(&mut sub, sub_map);
                }
                sub.finish();
            }
            AccValue::List(items) => {
                let mut sub = ob.new_list(k);
                for it in items {
                    push_variant(&mut sub, Variant::from_ref(it));
                }
                sub.finish();
            }
            _ => {
                let mut fb = parquet_variant::ObjectFieldBuilder::new(k, ob);
                push_variant(&mut fb, val);
            }
        }
    }
}

/// The Parquet Variant value of one open-field map, split into the two parts the canonical
/// Arrow storage type requires: `(metadata, value)`.
///
/// The Parquet Variant binary form is `[metadata][value]` with the metadata's length known
/// from its own header; the ANALYTICS container is not that concatenation, it is a
/// struct of the two binaries. Writing the flat form and calling it a variant was a
/// real defect: DuckDB read the column as `blob` and `variant_extract` answered NULL
/// for every row, while the same bytes in the struct form decoded correctly.
pub fn variant_parts(map: &okm_value::Dict) -> (Vec<u8>, Vec<u8>) {
    let mut b = parquet_variant::VariantBuilder::new();
    push_variant(&mut b, Variant::from_ref(map.as_acc()));
    b.finish()
}

/// The Arrow storage type of a Parquet Variant column: `struct<metadata: binary, value: binary>`
/// (`arrow.parquet.variant` in the canonical extension list). Both children are declared
/// nullable so a null row is a null struct rather than a validation error; a present row
/// always carries both halves.
fn variant_type() -> DataType {
    use arrow::datatypes::Field as ArrowField;
    DataType::Struct(
        vec![
            ArrowField::new("metadata", DataType::Binary, true),
            ArrowField::new("value", DataType::Binary, true),
        ]
        .into(),
    )
}

/// A Parquet Variant-typed Arrow extension field, the analytics-layer twin of the dynamic
/// segment. The extension name is the canonical one, `arrow.parquet.variant`.
fn variant_field(name: &str, nullable: bool) -> arrow::datatypes::Field {
    use arrow::datatypes::Field as ArrowField;
    let mut f = ArrowField::new(name, variant_type(), nullable);
    f.set_metadata(std::collections::HashMap::from([(
        "ARROW:extension:name".to_string(),
        "arrow.parquet.variant".to_string(),
    )]));
    f
}

/// A `variant` column over a run of open-field maps. `None` is a null cell — a row with
/// no open fields has nothing to say, and a null says it without inventing an empty
/// object.
pub fn variant_array(maps: &[Option<&okm_value::Dict>]) -> arrow::array::StructArray {
    use arrow::array::{Array, BinaryBuilder, StructArray};
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::Field as ArrowField;

    let mut metadata = BinaryBuilder::new();
    let mut value = BinaryBuilder::new();
    let mut present = Vec::with_capacity(maps.len());
    for m in maps {
        match m {
            Some(map) => {
                let (md, val) = variant_parts(map);
                metadata.append_value(md);
                value.append_value(val);
                present.push(true);
            }
            None => {
                metadata.append_null();
                value.append_null();
                present.push(false);
            }
        }
    }
    let fields = vec![
        ArrowField::new("metadata", DataType::Binary, true),
        ArrowField::new("value", DataType::Binary, true),
    ];
    StructArray::new(
        fields.into(),
        vec![
            Arc::new(metadata.finish()) as Arc<dyn Array>,
            Arc::new(value.finish()) as Arc<dyn Array>,
        ],
        Some(NullBuffer::from(present)),
    )
}

/// A `variant` column with its field: what a caller appends to a batch.
pub fn variant_column(
    name: &str,
    maps: &[Option<&okm_value::Dict>],
) -> (
    arrow::datatypes::Field,
    std::sync::Arc<dyn arrow::array::Array>,
) {
    (variant_field(name, true), Arc::new(variant_array(maps)))
}

/// The typed export: a `Collection` as one Arrow `RecordBatch` (ADR-0007).
pub trait ToRecordBatch {
    fn to_record_batch(&self) -> okm_core::error::Result<RecordBatch>;
    fn to_record_batch_with_variant(&mut self) -> okm_core::error::Result<RecordBatch>;
    /// The columns this export produces: `(name, Arrow type)`.
    fn export_columns(&self) -> Vec<(&'static str, DataType)>;
    /// Key bytes plus payload bytes: what a row occupies on the wire.
    fn row_width(&self) -> usize;
}

impl<S: VirtualStorage, K: KeyEncode, R: Document<Key = K>> ToRecordBatch for Collection<S, K, R> {
    /// Export all documents as one Arrow `RecordBatch` (ADR-0007 Phase 1).
    ///
    /// Columns: key fields (declaration order) then payload fields. Key and
    /// ordinary payload columns are non-nullable; a `Vocab` column is `Utf8`
    /// (labels) and NULLABLE — null means the row's id has no label in the
    /// field's vocabulary, which the export records rather than invents.
    ///
    /// Reads through the engine's scan surface — engine-independent, same
    /// batch shape for fjall / slatedb-backed tables. Categorical fields cost
    /// one prefix scan of their id face, not a probe per row.
    fn to_record_batch(&self) -> okm_core::error::Result<RecordBatch> {
        let proj = Projection::<K, R>::new();
        let documents = self.scan_documents_raw()?;
        let labels = labels_for(self, &proj)?;
        Ok(build_batch(&proj, &documents, &labels))
    }

    /// Export with a `variant` column appended: each row's dynamic segment
    /// (slot 1) encoded as one Parquet Variant value (nested Map/Array
    /// recurse; names resolved through the field-name vocabulary). Rows
    /// without a dynamic segment get `null`. The declared fields stay
    /// typed columns — the variant column is the analytics-layer twin of the
    /// dynamic path, not a replacement for it (ADR-0007).
    fn to_record_batch_with_variant(&mut self) -> okm_core::error::Result<RecordBatch> {
        use arrow::datatypes::{Field as ArrowField, Schema as ArrowSchema};

        let proj = Projection::<K, R>::new();
        let documents = self.scan_documents_raw()?;

        // Base (typed) columns from the same projection.
        let labels = labels_for(self, &proj)?;
        let base = build_batch(&proj, &documents, &labels);

        // v2 removes the per-document dynamic segment; the variant column is null for
        // declared rows until the v2 merged document export lands.
        let per_row: Vec<Option<okm_value::Dict>> = vec![None; documents.len()];
        let refs: Vec<Option<&okm_value::Dict>> = per_row.iter().map(|m| m.as_ref()).collect();
        let variant_col = Arc::new(variant_array(&refs)) as Arc<dyn arrow::array::Array>;

        // Schema: base fields + variant field (extension-typed).
        let mut fields: Vec<ArrowField> = base
            .schema()
            .fields()
            .iter()
            .map(|f| f.as_ref().clone())
            .collect();
        fields.push(variant_field("variant", true));
        let schema = Arc::new(ArrowSchema::new(fields));

        let mut arrays: Vec<Arc<dyn arrow::array::Array>> = base.columns().to_vec();
        arrays.push(variant_col);

        // Assembly invariants (column count vs schema) are this function's
        // own shape, not a store condition — the fallible part above is the read.
        Ok(RecordBatch::try_new(schema, arrays).expect("batch with variant column"))
    }

    /// Exported column names (key fields then payload fields) with their
    /// Arrow types — the schema as declared, handy for callers assembling
    /// downstream tables.
    fn export_columns(&self) -> Vec<(&'static str, DataType)> {
        let proj = Projection::<K, R>::new();
        proj.key_fields
            .iter()
            .chain(proj.row_fields)
            .map(|f| (f.name, arrow_type(f.ty)))
            .collect()
    }

    /// Approximate per-batch memory: one document's full field width.
    fn row_width(&self) -> usize {
        Projection::<K, R>::new().total_width()
    }
}

// ---- the graph's edge set as ONE table (ADR-0034) -------------------------

/// The graph's edge set as ONE table (ADR-0034).
pub trait EdgeTable {
    fn to_record_batch_table<F>(&mut self, name_of: F) -> okm_core::error::Result<RecordBatch>
    where
        F: Fn(u16) -> Option<String>;
}

impl<S: VirtualStorage, E: GraphEncode> EdgeTable for Graph<S, E> {
    /// The graph's edges as one `RecordBatch`, in the shape a table has:
    /// `[src_table, src_pkey, dst_table, dst_pkey, predicate]`, then the edge
    /// declaration's own fields, then the edge's OPEN ATTRIBUTES as a `variant`
    /// column (the 0x01 segment, if the store has one for that edge).
    ///
    /// The endpoints are (table, primary key) pairs — what a node reference IS —
    /// with the pkey as RAW BYTES: one edge table spans node collections, so it
    /// cannot decode another table's key into that table's fields without that
    /// table's declaration. `name_of` maps an ns to its table name; an ns it does
    /// not know yields a null cell, never an invented name.
    fn to_record_batch_table<F>(&mut self, name_of: F) -> okm_core::error::Result<RecordBatch>
    where
        F: Fn(u16) -> Option<String>,
    {
        use arrow::array::{Array, BinaryArray};
        use arrow::buffer::{Buffer, OffsetBuffer, ScalarBuffer};
        use arrow::datatypes::{Field as ArrowField, Schema as ArrowSchema};

        // The edges themselves, in key order — an edge has no number, so the
        // export walks identities (ADR-0067).
        let keys = self.edges()?;
        // Edge rows always have a body: `None` (no row) does not arise here.
        let mut documents: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::with_capacity(keys.len());
        // (src name, src pkey, dst name, dst pkey, predicate) per row
        type EdgeRow = (Option<String>, Vec<u8>, Option<String>, Vec<u8>, String);
        let mut rows: Vec<EdgeRow> = Vec::with_capacity(keys.len());
        let mut variants: Vec<Option<okm_value::Dict>> = Vec::with_capacity(keys.len());

        for key in keys {
            let Some(body) = self.get_edge(&key)? else {
                continue;
            };
            let predicate = self
                .predicate_vocab_name(body.predicate_vocab_id)?
                .ok_or_else(|| okm_core::error::Error::Corrupt {
                    what: format!(
                        "edge predicate id {} has no label; the export cannot name it",
                        body.predicate_vocab_id
                    ),
                })?;
            // An endpoint carries an ADDRESS (the node's own header bytes); `name_of` maps
            // a TABLE to its name, so the generation bit comes off here — the caller never
            // has to know which range the node sits in (ADR-0075 §2).
            let identity = |ns: u16| ns & okm_core::model::document::IDENTITY_MASK;
            rows.push((
                name_of(identity(body.src.ns_id())),
                body.src.pkey.clone(),
                name_of(identity(body.dst.ns_id())),
                body.dst.pkey.clone(),
                predicate,
            ));
            variants.push(
                self.attrs(&key)?
                    .map(|fields| fields.into_iter().collect::<okm_value::Dict>()),
            );
            // The payload half of the row; the identity's own bytes travel as the
            // endpoint columns above, because that IS the identity now.
            documents.push((key.wire(), Some(body.payload)));
        }

        // The declaration's own columns: the payload fields, exactly the document
        // projection. The identity needs no column of its own — the endpoint and
        // predicate columns in front ARE it.
        let proj = Projection::<EdgeKey, E>::new();
        let mut header = E::PARTITION_PREFIX.to_vec();
        header.extend_from_slice(E::NS_PREFIX);
        let labels = if E::HAS_VOCAB {
            vocab_labels::<S>(self.store(), &header, proj.row_fields)?
        } else {
            std::collections::HashMap::new()
        };
        let base = build_batch(&proj, &documents, &labels);

        // The table columns, in front.
        let string_col = |vals: &[Option<String>]| -> Arc<dyn Array> {
            let mut buf = arrow::array::StringBuilder::new();
            for v in vals {
                match v {
                    Some(s) => buf.append_value(s),
                    None => buf.append_null(),
                }
            }
            Arc::new(buf.finish())
        };
        let binary_col = |vals: &[Vec<u8>]| -> Arc<dyn Array> {
            let mut offsets: Vec<i32> = Vec::with_capacity(vals.len() + 1);
            offsets.push(0);
            let mut data = Vec::new();
            for v in vals {
                data.extend_from_slice(v);
                offsets.push(data.len() as i32);
            }
            Arc::new(BinaryArray::new(
                OffsetBuffer::new(ScalarBuffer::from(offsets)),
                Buffer::from(data),
                None,
            ))
        };

        let src_tables: Vec<Option<String>> = rows.iter().map(|r| r.0.clone()).collect();
        let src_pkeys: Vec<Vec<u8>> = rows.iter().map(|r| r.1.clone()).collect();
        let dst_tables: Vec<Option<String>> = rows.iter().map(|r| r.2.clone()).collect();
        let dst_pkeys: Vec<Vec<u8>> = rows.iter().map(|r| r.3.clone()).collect();
        let predicates: Vec<Option<String>> = rows.iter().map(|r| Some(r.4.clone())).collect();

        let mut fields: Vec<ArrowField> = vec![
            ArrowField::new("src_table", DataType::Utf8, true),
            ArrowField::new("src_pkey", DataType::Binary, false),
            ArrowField::new("dst_table", DataType::Utf8, true),
            ArrowField::new("dst_pkey", DataType::Binary, false),
            ArrowField::new("predicate", DataType::Utf8, false),
        ];
        for f in base.schema().fields() {
            fields.push(f.as_ref().clone());
        }
        fields.push(variant_field("variant", true));
        let schema = Arc::new(ArrowSchema::new(fields));

        let mut arrays: Vec<Arc<dyn Array>> = vec![
            string_col(&src_tables),
            binary_col(&src_pkeys),
            string_col(&dst_tables),
            binary_col(&dst_pkeys),
            string_col(&predicates),
        ];
        arrays.extend(base.columns().iter().cloned());

        // The variant column, the same struct<metadata, value> shape as the document
        // path — one encoding, or a reader meets two.
        let refs: Vec<Option<&okm_value::Dict>> = variants.iter().map(|m| m.as_ref()).collect();
        arrays.push(Arc::new(variant_array(&refs)));

        // Same split as the document export: the read above is fallible, the
        // column-vs-schema shape is this function's own invariant.
        Ok(RecordBatch::try_new(schema, arrays).expect("edge table batch"))
    }
}
