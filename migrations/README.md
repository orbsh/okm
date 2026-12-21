# Legacy store → Parquet → v2

The new build has no v1 reader. Migration is two sides:

1. `legacy-export` is built against the last v1 tag (`v0.3.3`): it opens the old store's tables
   via `DynamicCollection::open`, reads every document as a flat `Dict` (declared + dynamic), and
   writes one Parquet file plus `<ns>.schema.json` per table. Parquet columns: `key` (Binary) and
   `document` (Parquet variant object).
2. The new build imports that snapshot with `okm_lake::migrate::import_v2_parquet`: it reads the
   neutral rows and writes them through `V2Collection::put`, rebuilding the merged acc value and
   the dictionary faces. No v1 payload byte or dynamic slot is read.

Run:

```text
cargo run --manifest-path migrations/legacy-export/Cargo.toml -- <old-store-dir> <out-dir>
```

Then pass each `<out>/<ns>.parquet` to `okm_lake::migrate::import_v2_parquet` on the new store
(the manifest schema JSON identifies the table for `V2Collection::with_indexes`/`with_reduces`
when faces are configured).
