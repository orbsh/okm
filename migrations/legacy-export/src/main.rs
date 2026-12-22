//! Legacy exporter: old store → neutral Parquet (one `key` Binary + one `document` variant).
//!
//! Built against the last v1 tag; the new build has no v1 reader. Output contract matches
//! `okm_lake::migrate::import_v2_parquet`:
//!   - `<out>/<ns-hex>.parquet`: columns `key` (Binary) and `document` (Parquet variant object);
//!   - `<out>/<ns-hex>.schema.json`: the table's `CollectionSchema` as JSON.
//!
//! Usage: `legacy-export <fjall-store-dir> <out-dir>` (defaults to the old single-writer keyspace
//! name `okm`). Every table is discovered from its meta face (`[ns][0x1F]`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::BinaryArray;
use arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
use arrow::record_batch::RecordBatch;
use okm_core::engine::fjall_backend::FjallStore;
use okm_core::model::dynamic_collection::DynamicCollection;
use okm_core::schema::CollectionSchema;
use okm_core::storage::VirtualStorage;

fn main() {
    if let Err(e) = run() {
        eprintln!("legacy-export: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (store_dir, out_dir, keyspace) = match args.as_slice() {
        [store, out] => (PathBuf::from(store), PathBuf::from(out), "okm".to_string()),
        [store, out, keyspace] => (
            PathBuf::from(store),
            PathBuf::from(out),
            keyspace.clone(),
        ),
        _ => {
            return Err(
                "usage: legacy-export <fjall-store-dir> <out-dir> [keyspace]".to_string(),
            );
        }
    };
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let store = FjallStore::open(&store_dir, &keyspace).map_err(|e| e.to_string())?;

    // Discover tables from their meta rows: [ns 2B][0x1F] (the meta face is unchanged).
    let mut headers: Vec<[u8; 2]> = Vec::new();
    for item in store.scan_range(&[], None) {
        let (key, _) = item.map_err(|e| e.to_string())?;
        if key.len() == 3 && key[2] == 0x1F {
            headers.push([key[0], key[1]]);
        }
    }
    headers.sort_unstable();
    headers.dedup();
    for header in headers {
        let ns = u16::from_be_bytes([header[0] & 0x7F, header[1]]);
        let table = DynamicCollection::open(store.clone(), ns)
            .map_err(|e| format!("ns {ns}: {e}"))?;
        let schema = table.schema().clone();
        let keys = table.scan_document_keys().map_err(|e| e.to_string())?;
        let mut docs = Vec::with_capacity(keys.len());
        let mut rows: Vec<Vec<u8>> = Vec::with_capacity(keys.len());
        for pkey in &keys {
            if let Some(doc) = table.fetch(pkey).map_err(|e| e.to_string())? {
                rows.push(pkey.clone());
                docs.push(doc);
            }
        }
        write_table(&out_dir, &header, &schema, &rows, &docs)?;
        println!(
            "ns {ns} ({}): {} rows -> {}",
            schema.name,
            rows.len(),
            out_dir.join(format!("{}.parquet", hex(&header))).display()
        );
    }
    Ok(())
}

fn write_table(
    out: &Path,
    header: &[u8],
    schema: &CollectionSchema,
    keys: &[Vec<u8>],
    docs: &[okm_value::Dict],
) -> Result<(), String> {
    let key_col = BinaryArray::from_iter_values(keys.iter().map(|k| k.as_slice()));
    let refs: Vec<Option<&okm_value::Dict>> = docs.iter().map(Some).collect();
    let (doc_field, doc_col) = okm_lake::bridge::variant_column("document", &refs);
    let arrow_schema = Arc::new(ArrowSchema::new(vec![
        Field::new("key", DataType::Binary, false),
        doc_field,
    ]));
    let batch = RecordBatch::try_new(arrow_schema, vec![Arc::new(key_col), doc_col])
        .map_err(|e| e.to_string())?;
    let path = out.join(format!("{}.parquet", hex(header)));
    let file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
    let mut writer =
        parquet::arrow::ArrowWriter::try_new(file, batch.schema(), None).map_err(|e| e.to_string())?;
    writer.write(&batch).map_err(|e| e.to_string())?;
    writer.close().map_err(|e| e.to_string())?;
    let schema_path = out.join(format!("{}.schema.json", hex(header)));
    std::fs::write(
        &schema_path,
        serde_json::to_vec(schema).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn hex(header: &[u8]) -> String {
    header.iter().map(|b| format!("{b:02x}")).collect()
}
