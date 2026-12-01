# ADR-0007: DataFrame bridge — Arrow RecordBatch as the single contact surface

Date: 2026-09-07
Status: Implemented — the eager bridge is `ToRecordBatch::to_record_batch` in `okm-lake/src/bridge.rs` (one `RecordBatch` per call), with Parquet export/import in `okm-lake/src/snapshot.rs` (`parquet_io`); lazy pushdown stays load-gated.

## Context

OKM's query surface is the KV extreme: access paths are fixed at key-design
time, with no optimizer and no query language. Analysis loads (multi-dimension
aggregation, ad-hoc filtering over materialized rows) do not fit that surface —
they are exactly what DataFrame semantics (composable method chains, in-process
lazy graphs) exist for. The two are load-sharing, not competing layers: KV
provides persistence + row-level access (OLTP), the DataFrame provides the
in-memory analysis layer. The missing piece is the interface between them.

Apache Arrow is the natural contact surface for three reasons: it is the
native memory format of the Arrow-native DataFrame ecosystem (the consumers
OKM exports to), the physical basis of Parquet (the snapshot path), and the
closest columnar analog of OKM's pointer-slicing decode (fixed offsets, zero
parsing). One format aligns all three; no intermediate conversion tax appears
anywhere. OKM itself carries no DataFrame dependency — the bridge produces
batches, and any Arrow-native engine consumes them.

## Decision

**The bridge is a read path only, built on Arrow `RecordBatch`.** A
`Collection` streams its rows as a `RecordBatch` through the `ToRecordBatch`
trait; a `Graph`'s edge set exports as one table through the companion trait.
Concretely, two depths, phased:

### Phase 1 — eager export: `to_record_batch()`

- Scan the table's documents via the existing `VirtualStorage` scan surface;
  decode each entry (key fields + TLV payload) and emit columns into one
  `RecordBatch`. `to_record_batch_with_variant` appends the open half as a
  Parquet Variant column, so a document with dynamic fields exports whole.
- **Schema is generated from the declaration**, not inferred: field names from the
  row declaration, type mapping fixed in `okm-lake/src/columns.rs` (`arrow_type`:
  `u32`→`UInt32`, `u64`→`UInt64`, `[u8; N]`→`Binary`, wrappers per their read
  path — `Vocab<N>` exports its LABEL as `Utf8` and is nullable (ADR-0032: the
  id is the store's numbering, and an id no vocabulary names exports as NULL),
  `Offset<T>`/`Quant<T>` as their resolved logical values, `Reverse<T>` inverted
  before emission, `String` as `Utf8`). This continues "code as DDL": one
  struct is the single source for key encoding, payload encoding, index slots,
  snapshot columns, and Arrow schema — five destinations, zero drift surface.
- **Fixed-size binary columns are built at the schema's width**: `Uuid4`/`Uuid7`
  map to `FixedSizeBinary(16)`, and the batch builder matches
  `DataType::FixedSizeBinary(n)` and takes `n` from the schema `arrow_type`
  produced rather than restating 16 — a column and its declaration cannot
  drift, and a wider or narrower fixed kind needs no new arm. Values are
  copied verbatim (a uuid's byte order IS its order), a NULL cell (a
  segment-only document) stays NULL, and `import_parquet` reads them back
  through `FixedSizeBinaryArray`, so export → Parquet → import returns the
  same bytes. Locked by `uuid_field_exports_as_fixed_size_binary` and
  `uuid_field_survives_a_parquet_round_trip`
  (`okm-lake/tests/arrow_bridge_test.rs`).
- The row→columnar pass is O(N) and is the one unavoidable layout conversion
  (row store → column store); it is paid per query, which is exactly the
  trade the eager tier makes for maximum freshness.
- **The gate is the crate, not a feature**: the bridge lives in `okm-lake`,
  which carries the `arrow`/`parquet` dependencies; `okm-core` carries neither,
  so builds that never touch the analysis path pay nothing for it.

### Phase 2 — lazy pushdown (deferred, load-gated)

A custom lazy source letting a host DataFrame engine's optimizer push
filters/projections into OKM scans (predicate hits a `#[ok_index]` leftmost
prefix → index scan + fetch-back; else full segment scan). This is the full
composability payoff — method-chain forks/merges live in the consumer's DAG
while the data source keeps embedded zero-RTT access — but it depends on the
consumer optimizer's internals and pays off only when analysis predicates
actually hit declared index dimensions. Deferred until the eager tier reveals
the real load shape.

### Phase 3 — scale-out stays the snapshot path (already ADR-0006)

When data exceeds memory or analysis repeats on a hot path, per-query
row→column conversion stops being worthwhile: use the snapshot export
(rows → Parquet) and read it with the analysis engine's own Parquet scanner.
KV remains source of truth; Parquet is a converted-once, allowed-to-be-stale
analysis snapshot. The two tiers complement: in-process bridge = pay
conversion per query, buy freshness; snapshot = pay conversion once, buy
throughput.

## Boundaries

- **Read-only.** All writes go through `Collection::put` — the primary-key +
  index-entries one-batch contract must not be bypassable from the DataFrame
  side. Analysis results that need to persist back are explicit new row types
  written through the normal write path. This preserves the KV-side as sole
  source of truth and prevents dual-write drift.
- **Single-machine ceiling is accepted, not fought.** The bridge is for
  in-process, medium-scale data (the KV + DF tier of the composition ladder).
  Beyond that, the answer is the snapshot/lakehouse path, not distributed
  pushdown inside OKM — OKM does not grow a Spark.
- **Indexes are not exported through the bridge** (same as snapshots): derived
  state, rebuilt deterministically; the DataFrame sees rows only.

## Consequences

- The bridge module is `okm-lake/src/bridge.rs`, with the field→column mapping
  in `okm-lake/src/columns.rs`. The methods extend `Collection`/`Graph` through
  traits (`ToRecordBatch`, and the graph's edge-table export trait), because
  Rust forbids inherent impls across crates — a caller adds one import and
  nothing else changes.
- **Export is crate-gated**: `okm-lake` and its dependencies (`arrow`,
  `parquet`) are optional members of the dependency graph — builds that never
  touch the analysis path (embedded OLTP, CI, embedded devices) pay no compile
  time or binary size for it; the core API surface is untouched.
- **The table's name never leaks as ns bytes**: a batch must know its source
  table, and the name comes from the declaration and the store's meta row
  (ADR-0043), not from the key's `[ns 2B]` header. The graph export takes a
  `name_of` ns→name mapping; an ns it does not know yields a null cell, never
  an invented name. Same discipline as ADR-0006's self-describing snapshots:
  the binary ns header never leaks to consumers.
- `DocumentEncode` gains one more generated artifact: the `FieldDesc` tables
  the column builders read, derived from the same field list as the payload
  codec. Macro complexity stays bounded: one item, one field list, one more
  output.
- Variable-length payload fields map naturally to Arrow `Utf8` (`String` is
  landed; the mapping is in `arrow_type`).
- Wiki documentation (query-language-design.md, KV + DF section) gains one
  sentence: the contact surface is Arrow RecordBatch; Parquet snapshot is the
  scale-out exit. No design exposition there — this ADR owns it.
