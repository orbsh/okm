# OKM — Implementation Plan

Design decisions live in `docs/adr/`; this file is the index — what shipped, when, and which record decided it. The reasoning, the alternatives and the costs are in those files, never here.

## The key space

- [x] Phase 1 — Core key/edge layer — ADR-0001, ADR-0003, ADR-0049
- [x] Phase 2 — Rows / Nodes (core) — ADR-0003, ADR-0004, ADR-0006, ADR-0035, ADR-0042
- [x] Phase 3 — Secondary indexes / access methods — ADR-0005, ADR-0019
  - [x] Header unification trigger (edge direction bit) — ADR-0001

## Rows, documents, and the graph

- [x] Phase 4 — Snapshots & packaging — ADR-0007
- [x] Phase 5 — Event layer: reduce, subscribe, okm-stream — ADR-0008, ADR-0009
  - [x] Preset reduce combinators — ADR-0023, ADR-0024
  - [x] Reduce hooks receive the decoded key — ADR-0023, ADR-0024
- [x] Phase 6 — Commanded RMW: `Table::upsert_with`
- [x] Phase 7 — VirtualStorage: engine as boundary, remote backend, NestStorage derive — ADR-0002, ADR-0005, ADR-0010, ADR-0011, ADR-0020, ADR-0022, ADR-0029, ADR-0035, ADR-0038
- [x] Phase 8 — Object model: one encoding, field-name vocabulary, kv_ → ok_ — ADR-0006, ADR-0011, ADR-0012
- [x] Phase 9 — wrappers: `Option<T>`
- [x] Phase 10 — edge keys via slots: retire the direction-bit niche — ADR-0001
- [x] Slot shapes: fixed face / counting family — ADR-0030
- [x] Graph edge: one declaration, a handle, a predicate vocabulary — ADR-0010, ADR-0017
- [x] 2026-11-14 — a grouping of edges is a set of rows, not a node — ADR-0066, ADR-0067
- [x] 2026-11-17 — a cluster can hold nodes (faces `0x12`/`0x13`) — ADR-0068
- [x] Embedded documents (2026-09-17, shipped)
- [x] Terminology (2026-09-17, decided)
- [x] Parquet Variant export (shipped, 2026-09-17) — ADR-0012, ADR-0022
- [x] Scalar list fields (closed, 2026-09-21)
- [x] Junction rename + ns derivation — ADR-0015, ADR-0016, ADR-0017
- [x] Plural modeling types — ADR-0015
- [x] Range scan + lazy iteration — ADR-0020, ADR-0021
- [x] Wire encoding refinements (execution order, 2026-09-17) — ADR-0004, ADR-0012, ADR-0015
- [x] Phase 7 — Two-mode record — ADR-0025, ADR-0026
- [x] In-browser VirtualStorage family — ADR-0018, ADR-0028
- [x] Semantic batch writes — ADR-0026, ADR-0031, ADR-0047
- [x] Categorical values as data — ADR-0007, ADR-0030, ADR-0032, ADR-0037
- [x] ADR-0034 — table names and the export shape (2026-10-21) — ADR-0034, ADR-0035
- [x] Whole-document API: one `put`, `purge`, parts reads — ADR-0005, ADR-0010, ADR-0018, ADR-0030, ADR-0035, ADR-0037, ADR-0038
  - [x] A value too big for the row is its own table — ADR-0003, ADR-0031, ADR-0036
  - [x] Vocabulary allocation: one rule, two implementations, only one checked — ADR-0012, ADR-0030, ADR-0032, ADR-0037
- [x] Panic surface audit and the unwrap gate (2026-10-24, gated) — ADR-0010, ADR-0028, ADR-0037, ADR-0039, ADR-0040

## The record, the log, the segment, and the lake

### The record

- [x] 2026-10-27 — the graph faces carry both endpoints — ADR-0020, ADR-0041, ADR-0048
- [x] 2026-10-27 — layout versions are stamps — ADR-0042
- [x] 2026-10-28 — the table's own record — ADR-0042, ADR-0043
- [x] 2026-10-28 — a table is a key type plus a row type — ADR-0036, ADR-0044
- [x] Uuid4 / Uuid7 — an id is 16 bytes, and identity belongs in the key
- [x] Junction as a table — implementation checklist — ADR-0045, ADR-0050
- [x] Phase 4.14 — The junction retires — ADR-0015, ADR-0045, ADR-0050, ADR-0051, ADR-0054
- [x] 2026-11-11 — a table can be rooted at another namespace, and the lake's restore is what reads that — ADR-0062
- [x] 2026-11-12 — a point read answers parts, not one assembled map — ADR-0035
- [x] 2026-11-12 — one write verb, and no assembly function — ADR-0035
- [x] 2026-11-12 — the document map is opaque and insertion-ordered — ADR-0012, ADR-0035
- [x] 2026-11-17 — a secret is stored as ciphertext, exported as a redacted column; the engine never holds the key — ADR-0069
- [x] 2026-11-20 — a batch stops owning its ops: the boundary is one bytes buffer plus op spans — ADR-0076
- [x] 2026-11-21 — the dynamic write path executes the same plan as the typed one (one producer per face) — ADR-0076 §1
- [x] 2026-11-24 — the declaration emits addresses, not a table per type — ADR-0081

### The log

- [x] 2026-10-28 — the change log: capture at the commit boundary, drain out of process — ADR-0032, ADR-0043, ADR-0045, ADR-0058, ADR-0065
- [x] 2026-10-28 — the append-only log — ADR-0046
- [x] 2026-11-10 — the cutover announces itself — ADR-0056
- [x] 2026-11-10 — the changelog directory is permanent — ADR-0042, ADR-0043, ADR-0048, ADR-0056
- [x] 2026-11-20 — the store describes its tables and the log reads that description; `Collection::open` is the only constructor that attests it — ADR-0074
- [x] 2026-11-20 — routing is one lookup keyed by the ns word, not a prefix scan — ADR-0074
- [x] 2026-11-20 — the plan lives in the table's own static (`__OKM_NS_{ns}_ENTRY`), filled once at attach — ADR-0074, ADR-0079
- [x] 2026-11-20 — the window follows the recovery term (pinned vs scanned baseline) — ADR-0071
- [x] 2026-11-21 — a dynamic reader opens from the store (`DynamicCollection::open`) — ADR-0074 §5
- [x] 2026-11-21 — capture defaults to on; `#[ok_uncaptured]` opts out and `Location::Off` is a physical statement — ADR-0071 §7–§8, ADR-0074

### The segment

- [x] 2026-11-10 — the segment is the migration path — ADR-0007, ADR-0026, ADR-0034, ADR-0042, ADR-0056, ADR-0058
- [x] 2026-11-10 — the dynamic segment gets a block table at its head — ADR-0012, ADR-0030, ADR-0045, ADR-0056, ADR-0057
- [x] 2026-11-10 — the payload loses its header — ADR-0042
- [x] 2026-11-11 — the entry header is one byte, and the codec moves out — ADR-0012, ADR-0043, ADR-0056, ADR-0057, ADR-0060

### The lake

- [x] 2026-11-11 — the lake is a key space — ADR-0061, ADR-0065
- [x] 2026-11-20 — the lake's parquet files are written with zstd(1), one codec for every writer — ADR-0071
- [x] 2026-11-20 — the baseline is a pinned lake version; replay is lake@V plus the tail, the scanned baseline as fallback — ADR-0071
- [x] 2026-11-20 — the pointer is verified, not trusted: re-list the lake at the version it names — ADR-0071
- [x] 2026-11-21 — the tail crosses as exported parquet, not sealed segment blobs — ADR-0071 §2

## The stores

- [x] 2026-11-20 — the ephemeral engine is a packed B+tree and okm's non-persistent mode — ADR-0072
- [x] 2026-11-20 — the matrix's zero-fs default is the ephemeral engine; slatedb stays the disagreeing fixture arm — ADR-0073
- [x] 2026-11-21 — a generation change moves one table without stopping it: the generation is one bit of the address; `okm-log migrate`/`vacuum` drive copy → replay → flip → vacuum, and the quiesce is the caller's (`--root` replays the tail) — ADR-0075
- [x] 2026-11-23 — the migrated table is verified before the flip and before vacuum deletes (`compare_generations`; `vacuum --dry-run`) — ADR-0075

## Packaging and gates

- [x] 2026-10-31 — packaging and CI: four workspaces, one gate
- [x] 2026-11-10 — the async face becomes a crate — ADR-0010, ADR-0020, ADR-0028, ADR-0059
- [x] 2026-11-10 — the sync browser engine leaves core — ADR-0028
- [x] 2026-11-18 — formatting is its own gate, and it stops at the workspace it names
- [x] 2026-11-21 — the mechanism moves under the declaration; okm-dynamic dissolved (projections to `okm_lake::columns`), and each engine adapter stays in the crate its engine lives in (fjall and redb in core, slatedb in okm-async, with the matrix still driven by `TestStore::matrix()`) — ADR-0076, ADR-0059

## Ideas — recorded, not designed

- [x] Recorded (2026-11-10) — a SIMD intersection proposal, evaluated — ADR-0020, ADR-0021, ADR-0059

## Open

- [x] **v2 value encoding (decided, ADR-0093, `v2` merged into `main`)** — ADR-0093 Accepted 2026-12-21: one merged acc document per entry; old two-slot split is a retired wrong path; slot 0x01 is filled and fixed faces pack from 0x00 (field-name vocabulary 0x01/0x02); version tags jump directly to 0.5.x. Landed: `okm-core/src/v2/` split into `types.rs` (okm type extension + acc schema projection), `access.rs` (declared-field partial read/patch over acc random access), `codec.rs` (document/vocab codec), `store.rs` (meta entry + V2Collection); `V2Collection::fetch_field`/`patch_field` tested (read skips corrupted dynamic sibling, fixed cells patch in place, variable cells splice); `V2Collection::open` reconstructs from meta `schema` + `acc_schema`; `V2Collection::with_indexes` maintains plain/partial/func/path faces over the merged document in one batch; `scan`/`scan_exact`/`scan_access_method_keys`/`scan_covered` reuse the shared access-method scan producers; `with_reduces` maintains byte-reduce ledgers on put/replace/patch/purge; `V2Collection` implements `ReplayTarget` and merged-source `SourceEncoding::MergedDocument`, so old-schema and v2 logs replay into v2 rows (plain + path face + reduce + replay tests); native `acc::Value` path (no JSON/base64); dynamic-only root `Spec::Dynamic` + root-level vocab map; static-only reads skip dictionary faces; `v2_value_test.rs` (5 pass), `v2_collection_test.rs` (11 pass, all enabled engines), `v2_declared_types_test.rs` (1 pass: every declared FieldType). Results (100 rows, release): mixed 11 095→9 386 B (−15.4%), put −27.8%, fetch −4.1%; static 3 156→3 189 B (+1.0%), put −55.6%, fetch −4.1%; dynamic 9 707→9 467 B (−2.5%), put −37.4%, fetch +1.8%. **Cutover landed**: fixed faces compacted from 0x00, the legacy dynamic slot and its capture/replay path removed, typed `Document` payloads switched to merged v2 documents, `okm-derive` payload generators deleted (`__okm_payload_map` keeps schema/key/index metadata), typed Collection installs meta `acc_schema`, and okm-core/okm-lake/workspace tests are green. Partial field operations remain a later extension layer over acc.
- [ ] **Python big integers in the dynamic half** — recorded, not designed: they can ride in acc `Bytes` but need an in-band Python-side type tag (a bigint read back without it is `bytes`); whether this lands waits on the v2 experiment's test results / wholesale migration call — `docs/ideas/python-bigint-bytes.md`
- [x] 2026-12-05 — a batch answers by key: `Batch` carries a key→op index that starts at 64 ops, and a MISS is an answer (the index holds every op once it is on; only a hash collision walks) — without that, a load walked the whole op list per row and the batched column looked like 10.8–11.0 µs. With it: 14.1 → 5.5 / 5.9 / 6.0 µs per row at 10k/50k/100k, below the per-row put path; what is left is the engine's ~1.08 µs per op inside `commit_batch`, flat in batch size — ADR-0083 §2
- [x] 2026-12-05 — redb keeps one read handle and drops it before every write: `ReadOnlyTable` owns its transaction guard, so a point read stops paying 0.36 + 0.40 µs of ceremony (1.06–1.16 µs → 348–463 ns) — ADR-0084
- [x] 2026-12-05 — the primary answers rows: `Primary<R>` is an access method whose entries already hold the payload (`CARRIES_ROW`), so `Row` is a decode; the 1 000-row page goes 2.07 → 0.48 ms on fjall and 1.39 → 0.24 ms on redb, 2.5x and 1.2x of SQLite instead of 10x and 7x — ADR-0083 §1
- [x] 2026-12-05 — a zero-copy walk as a visitor: `scan_range_visit` with a default over `scan_range`, overridden by fjall (`Slice` views) and redb (page-cache slices); the rebuild's delete sweep moved onto it and got simpler (chunk commit between visits, resume from the face's own prefix); fjall's raw primary window 401 → 336 ns an entry (16 %), nothing on redb or on the owned typed verbs — ADR-0083 §3
- [x] 2026-12-05 — a face that would land identical is not written: `put` derives the replaced row's faces into the existing `entries_prev` buffer and writes only what differs (update 5.88 → 2.97 µs, −45 %); the insert path untouched — ADR-0086
- [x] 2026-12-05 — the deep-hop gap was the per-source constant, and a dense frontier already fixes it: when the frontier covers more than a quarter of the node space, one pass over the edge table beats a scan per source (4 hops: 2.177 → 1.223 s, against SQLite's 1.774) — benchmarks.md, "The graph"
- [ ] ~~A range SET as one probe~~ — measured 2026-12-05 and put aside: coalescing 1 000 adjacent sources into one run costs 4.12 µs per source against 6.07 for 1 000 separate ranges, a 1.47x on the engine's part and ~30 % end to end, which does not buy new scan semantics over the `probe_len`/`taken` rules (ADR-0083's filter). The dense arm already takes 44 % at saturation. Reopen only if a real frontier lands in the middle band
- [x] 2026-12-05 — every arrived frame is answered: `apply` yields a `fault` for bytes that do not decode (and `None` now means "no message" alone), so version skew is an error at the call site instead of a thread parked on `reply_rx.recv()` — ADR-0087
- [x] 2026-12-05 — a read-only host: `Mode::{ReadWrite, ReadOnly}` as the axis (a parameter, not a second constructor family), `NestStorage::read_only(engine)` for the bare case, and a mutating op refused with a fault that stops the frame — ADR-0087 §the rest of the audit
- [x] 2026-12-05 — reads behind writes: split. `ExecCore` holds two handles to one engine (`engine` under the mutex for mutating frames, `reader` outside it), chosen per frame from its ops. Tail behind a 1 000-row-per-frame writer 1.73 ms → **12 µs**; reader and writer now both at full speed. p50 paid ~16% (671 → 781 ns) for sharing the engine. Semantics: a read racing a commit answers from the commit before it; batch commits stay atomic, so no half-state is observable — ADR-0087 §the rest of the audit
- [x] 2026-12-14 — a declaration with no name still describes its store: `DynamicCollection::ensure_layout` wrote `meta::SCHEMA` only inside the name-claim branch, so an anonymous schema — what every export of a table without `#[ok_name]` is — stamped `version`/`faces` and nothing else, and `DynamicCollection::open` then refused the store it had just written (`ns N: the meta row names no schema`). The write is its own step now, with the typed attach's two answers (ADR-0074 §4): a different shape is refused and the difference is named, a different description of the same shape is rewritten while `faces` stays as stamped (ADR-0048). Found by `bindings/okm-py/accept_embedded.py`, red in CI on exactly this; the wheel acceptance passes locally against `okm-0.3.0-cp314` and `okm-core/tests/dynamic_meta_test.rs` locks both halves
- [ ] Optimistic CAS write (`save_with_cas`) — deferred 2026-10-31, no owner
- [ ] A bitmap index for set membership (Roaring) — recorded, not designed; reopens on a measured reuse ratio — `docs/ideas/bitmap-index.md`
- [x] 2026-12-20 — a binding declares only over a store it owns: declaration authority follows engine provenance. `Collection`/`Graph` carry one bit (owned for `new`, borrowed for `with_store`, inherited by `open`/`from_collection`); the seven declaration verbs (`add_func_index`/`add_partial_index`/`add_path_index`/`add_reduce`/`ensure_layout`/`set_meta`/`rebuild_faces`) and `Graph.from_collection` (both spellings) refuse with `ValueError` on a borrowed handle while reads and row writes stay; `okm-steel`'s injected face refuses `collection-ensure-layout!`/`collection-set-meta!` the same way and `collection-meta!` stays a read. Core untouched — ADR-0088
- [x] 2026-12-20 — the binding opens okm-core's engines: `EngineBox` carries okm-core's arms (`Ephemeral` always, `Fjall`/`Redb` feature-gated) and forwards the full `VirtualStorage` surface; `test-engines` and okm-py's `okm-async` dependency are gone (the standalone default was slatedb's test engine, not a core engine). Python gets `Store` (`ephemeral()`, `fjall(path, name)`, `redb(path)`); `Collection`/`Graph` accept `(schema, ns)` (fresh ephemeral store) or `(store, schema, ns)`; `Collection.open` accepts a `Store` or a `Collection`. Everything Python builds is owned (ADR-0088). Tests lock owned surface, keyspace sharing, and fjall/redb persistence across a full handle drop — ADR-0089
- [x] 2026-12-20 — dynamic-segment ints take `Int` when negative: the segment already carried signed ints (`Variant::Int`, `segment.rs:235`) and `map_to_dict` returned them, but the binding's `py_dynamic_value` extracted every Python int as `u64` and refused negatives. It now tries `u64` then `i64` and refuses only values outside both (test `dynamic_ints_take_u64_or_i64`); ints beyond `u64`/`i64` (2^100) still have no `Variant` arm — ADR-0090 §3
- [x] 2026-12-20 — binding fast paths: `DynamicCollection::sole_payload_field`/`put_value`/`fetch_value` and okm-py's `Collection.put_value`/`fetch_value` take one declared payload scalar through the schema type path (no Python dict↔Dict map), refusing zero/two-field tables; `replace_map` skipped `stored_document` when the declared map was non-empty and the table had no access methods/reduces (revoked 2026-12-21 — ADR-0092; dynamic-slot del still clears the segment); `value_to_py` converts every Variant arm directly. reflux `OkmStore` uses the verbs: load 6.03 → 5.60 µs, save 10.90 → 11.15 µs (noise), fjall `put_value`/`fetch_value` 5.56/1.58 µs vs `put` merge 6.04 / `fetch` 2.98; ephemeral 2.78/0.94 vs 3.25/1.27; redb save still ~244 µs. Tests: `dynamic_table_test::a_whole_document_replace_reads_the_old_row_and_one_field_verbs_run_it`, injection `put_value_and_fetch_value_take_one_payload_field`; `TablePlan` still off the hot path, old-row ops all in Rust, binding-facing compositions beyond okm-py belong in a Rust crate (`okm-combo`), not Python or okm-query — ADR-0090
- [x] 2026-12-20 — the schema assembler is Rust: `okm-entry::assemble_entry`/`assemble_entry_json` builds `CollectionSchema`/`IndexSchema`/`SlotMap::standard()` from plain declaration data (ns_prefix from ns, faces via `fingerprint_specs`), replacing the duplicated layout rules in `okm_schema.py`; Python collects annotations and calls native hook (`_okm_assemble_entry` in globals, else `okm.assemble_entry`); okm-py registers `assemble_entry`, effector binds `_okm_assemble_entry`; test_schema_dsl byte-equality with the derive now passes (7/7) — ADR-0091
- [x] 2026-12-21 — the declared payload is a typed column, not a wrapper for schema-less data: ADR-0090 decision 2 (the face-less replace skip) is revoked — `replace_map` reads `stored_document` unconditionally again, because its only client was the shape MODELING assigns to the dynamic segment; segment read stays gated on `has_path_index()`, and `put_value`/`fetch_value` and the `Int` fallback stand. The dynamic segment is the storage shape for schema-less values: names interned once per table in the field-name vocabulary (nested maps share it), `entry = id varint | head u8 | body`, minimal-width ints, 8-byte F64, length-prefixed strings; costs that stay are the append-only vocabulary and the top-level map (a scalar/array rides under a name), and integers outside `u64`/`i64` are a typed refusal. MODELING (en+zh) states the rule. reflux `OkmStore` moves its value into the dynamic segment (key-only schema, `put(..., replace=True)`/`fetch`, no JSON codec): fjall save 11.15 → 7.72 / load 5.60 → 4.74 µs, redb save 244 → 230 / load 2.18 → 3.80 µs. Tests: `dynamic_table_test::a_whole_document_replace_reads_the_old_row_and_one_field_verbs_run_it`, okm-core suite green with `schema-serde,fjall,redb`, reflux 688 tests, rebuilt okm-py wheel round-tripped on fjall and redb — ADR-0092
- [x] 2026-12-23 — fjall keyspaces partition index and filter blocks at every level: lsm-tree 3.1.10's defaults pin the index block only for L0/L1 (`[true,true,false]`) and partition only from L3 (`[false,false,false,true]`), leaving L2 neither — a present-key get on an L2 table then re-reads its whole index block on a block-cache miss. Measured on a 118 MB skiff store (5 535 live keys): mean 370 µs per present-key get (p50 4 µs / p90 900 µs / max 2.6 ms), 0.6 µs for a missing key; strace: 192 of 426 gets pread 6 306 064 bytes (the 65.7 MB table's index block), 1 get its 15 MB twin, 1.27 GB read in total; after major_compact 2.2 µs. `fjall_backend::keyspace_create_options()` sets `index_block_partitioning_policy`/`filter_block_partitioning_policy` to `PartitioningPolicy::all(true)` for every keyspace okm creates (other defaults untouched, pinning untouched). fjall stores create options per keyspace and ignores the argument on reopen, so existing stores need their rows copied into a fresh keyspace. redb unaffected (B-tree nodes bounded by page size, no per-table index block) — ADR-0093

## Closed — decided against

Kept because the reasons are the useful part: each of these was measured or argued to a verdict, and the verdict does not need re-deriving. They are not a backlog — nothing here is waiting for a slot.

- [x] A schema-aware index layer (block index or custom ART) — closed 2026-11-23: the ceiling on a 200 000-row fjall corpus is 1.20× end to end with the search itself at 0.3 % of a query, and every option owns the engine — ADR-0080
- [x] SurrealKV as an `okm-async` backend — closed 2026-11-23: the capabilities that distinguish it are the ones nothing here asks for (engine MVCC snapshots belong to the changelog, in-engine encryption belongs to the volume), while it costs +2.86 MB, 150 transitive crates and a Tokio-only commit — ADR-0064
- [x] Interning exposed to the bindings — closed 2026-11-23: the bindings already reach core directly (`okm-py`, `okm-steel`, `okm-entry` all depend on `okm-core`, and `okm-steel` reads the predicate vocabulary through `obj_vocab`), so what was owed was a surface — write a categorical field by name instead of its `u8` id — and no binding host declares `Vocab<N>`: every such field in the tree is Rust (`krystallizer`'s node kind, log event and source) — ADR-0032
- [x] FeOxDB as a backend, persistent or ephemeral — closed 2026-11-24: the refusals are semantic, not about speed (it links 484 KB lighter than redb) — it refuses empty values, `Ok` does not mean the bytes are on disk, and it has no multi-key commit, while its memory mode costs ~3.9 KB/entry against `EphemeralStore`'s 25–137 B — ADR-0082
