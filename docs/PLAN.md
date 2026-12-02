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

## The log, the segment, and the lake

- [x] 2026-10-27 — the graph faces carry both endpoints — ADR-0020, ADR-0041, ADR-0048
- [x] 2026-10-27 — layout versions are stamps — ADR-0042
- [x] 2026-10-28 — the table's own record — ADR-0042, ADR-0043
- [x] 2026-10-28 — a table is a key type plus a row type — ADR-0036, ADR-0044
- [x] 2026-10-28 — the change log: capture at the commit boundary, drain out of process — ADR-0032, ADR-0043, ADR-0045, ADR-0058, ADR-0065
- [x] 2026-10-28 — the append-only log — ADR-0046
- [x] Uuid4 / Uuid7 — an id is 16 bytes, and identity belongs in the key
- [x] Junction as a table — implementation checklist — ADR-0045, ADR-0050
- [x] Phase 4.14 — The junction retires — ADR-0015, ADR-0045, ADR-0050, ADR-0051, ADR-0054
- [x] 2026-11-10 — the segment is the migration path — ADR-0007, ADR-0026, ADR-0034, ADR-0042, ADR-0056, ADR-0058
- [x] 2026-11-10 — the dynamic segment gets a block table at its head — ADR-0012, ADR-0030, ADR-0045, ADR-0056, ADR-0057
- [x] 2026-11-10 — the payload loses its header — ADR-0042
- [x] 2026-11-10 — the async face becomes a crate — ADR-0010, ADR-0020, ADR-0028, ADR-0059
- [x] 2026-11-10 — the cutover announces itself — ADR-0056
- [x] 2026-11-10 — the changelog directory is permanent — ADR-0042, ADR-0043, ADR-0048, ADR-0056
- [x] 2026-11-10 — the sync browser engine leaves core — ADR-0028
- [x] 2026-11-11 — the entry header is one byte, and the codec moves out — ADR-0012, ADR-0043, ADR-0056, ADR-0057, ADR-0060
- [x] 2026-11-11 — the lake is a key space — ADR-0061, ADR-0065
- [x] 2026-11-12 — a point read answers parts, not one assembled map — ADR-0035
- [x] 2026-11-12 — one write verb, and no assembly function — ADR-0035
- [x] 2026-11-12 — the document map is opaque and insertion-ordered — ADR-0012, ADR-0035
- [x] 2026-11-20 — the lake's parquet files are written with zstd(1), one codec for every writer — ADR-0071
- [x] 2026-11-20 — the baseline is a pinned lake version; replay is lake@V plus the tail, the scanned baseline as fallback — ADR-0071
- [x] 2026-11-20 — the pointer is verified, not trusted: re-list the lake at the version it names — ADR-0071
- [x] 2026-11-21 — the tail crosses as exported parquet, not sealed segment blobs — ADR-0071 §2
- [x] 2026-11-21 — capture defaults to on; `#[ok_uncaptured]` opts out and `Location::Off` is a physical statement — ADR-0071 §7–§8, ADR-0074
- [x] 2026-11-20 — the store describes its tables and the log reads that description; `Collection::open` is the only constructor — ADR-0074
- [x] 2026-11-21 — a dynamic reader opens from the store (`DynamicCollection::open`) — ADR-0074 §5
- [x] 2026-11-20 — routing is one lookup keyed by the ns word, not a prefix scan — ADR-0074
- [x] 2026-11-20 — the plan lives in the table's own static (`__OKM_NS_{ns}_ENTRY`), filled once at attach — ADR-0074, ADR-0079
- [x] 2026-11-20 — a batch stops owning its ops: the boundary is one bytes buffer plus op spans — ADR-0076
- [x] 2026-11-21 — the mechanism moves under the declaration; okm-dynamic dissolved (projections to `okm_lake::columns`), the engine matrix splits with the engines — ADR-0076, ADR-0059
- [x] 2026-11-21 — the dynamic write path executes the same plan as the typed one (one producer per face) — ADR-0076 §1
- [x] 2026-11-20 — the window follows the recovery term (pinned vs scanned baseline) — ADR-0071

## The stores

- [x] 2026-11-20 — the ephemeral engine is a packed B+tree and okm's non-persistent mode — ADR-0072
- [x] 2026-11-20 — the matrix's zero-fs default is the ephemeral engine; slatedb stays the disagreeing fixture arm — ADR-0073
- [x] 2026-11-21 — a generation change moves one table without stopping it: the generation is one bit of the address; `okm-log migrate`/`vacuum` drive copy → replay → flip → vacuum, and the quiesce is the caller's (`--root` replays the tail) — ADR-0075
- [x] 2026-11-23 — the migrated table is verified before the flip and before vacuum deletes (`compare_generations`; `vacuum --dry-run`) — ADR-0075

## Packaging and gates

- [x] 2026-10-31 — packaging and CI: four workspaces, one gate
- [x] 2026-11-18 — formatting is its own gate, and it stops at the workspace it names

## Ideas — recorded, not designed

- [x] Recorded (2026-11-10) — a SIMD intersection proposal, evaluated — ADR-0020, ADR-0021, ADR-0059

## Open

- [ ] Optimistic CAS write (`save_with_cas`) — deferred 2026-10-31, no owner
- [ ] A bitmap index for set membership (Roaring) — recorded, not designed; reopens on a measured reuse ratio — `docs/ideas/bitmap-index.md`
- [ ] Audit leftovers (2026-12-01) — reviewed, not fixed; each line names the decision that unblocks it:
  - [ ] Cluster allocation has no per-kind watermark: `next_free_cluster` scans `[ns][0x0A][kind]` per issue, so k clusters cost O(k²) reads — a cursor row per kind presumes ONE writer per ns, and that contract is not stated anywhere yet
  - [ ] `publish` puts its data files with overwrite before claiming the version, so two publishers sharing a file name can leave bytes the log's size and stats do not describe — the fix is an order (claim, then write) or a `put_new` refusal, not a retry
  - [ ] `SlatedbSync` scan streams the whole range into an unbounded channel inside the driver loop, so no other command runs until it ends; a bounded channel would block the driver instead — the fix is a pull-shaped command
  - [ ] The series LOCK is read-then-write (`acquire_lock`): two processes can both pass the check and both write it, so both believe they own the log, and the liveness rule is `/proc`-only — needs an atomic claim (O_EXCL) plus a portable stale rule
  - [ ] Cross-stream reads pick rows in offset order and sort by time afterwards, so a later-offset part holding earlier timestamps is truncated away before the sort — needs a k-way merge over parts, not a wider window
  - [ ] `vacuum` cannot reclaim a file removed before the newest checkpoint (an unbounded leak): the checkpoint carries no remove, so pre-checkpoint deletions leave state entirely — needs tombstones in the checkpoint
  - [ ] `okm-series` writes a `.dict.tail` (fsync + rename) on every dictionary flush and never reads it: ADR-0046 §5's backwards chain from the tail is not what the code does — either the write goes or the read arrives, and that is an ADR-0046 decision
  - [ ] `status`/`maybe_fold` read a store error, and a missing live file, as zero bytes (the `okm_op` half of this finding is fixed) — the honest answer is "unknown", which the status shape has no room for
  - [ ] Encoding is infallible by signature (`ByteReduce::seed`, `encode_payload`, the Python reduce seed): a value nested too deep and a seed that raises are both silently dropped — a fallible encode is an ADR-0012 decision, not a patch
  - [ ] `includes(Secret)` is accepted where `fields(Secret)` is refused, so ciphertext is copied into index values — ADR-0069 surface decision
  - [ ] Binding leftovers, each a small surface fix with no decision behind it: steel's codec-schema `thread_local` has no release path; entry drops non-string map names silently
  - [ ] A member node's ns crosses the boundary as an IDENTITY (a script says `(list 16 …)`), while the handle registry keys by the member's ADDRESS: a member table declared with an odd layout generation resolves to no handle and its walks answer empty — the boundary needs the member's declaration, or a `NodeRef` that carries the address

## Closed — decided against

Kept because the reasons are the useful part: each of these was measured or argued to a verdict, and the verdict does not need re-deriving. They are not a backlog — nothing here is waiting for a slot.

- [x] A schema-aware index layer (block index or custom ART) — closed 2026-11-23: the ceiling on a 200 000-row fjall corpus is 1.20× end to end with the search itself at 0.3 % of a query, and every option owns the engine — ADR-0080
- [x] SurrealKV as an `okm-async` backend — closed 2026-11-23: the capabilities that distinguish it are the ones nothing here asks for (engine MVCC snapshots belong to the changelog, in-engine encryption belongs to the volume), while it costs +2.86 MB, 150 transitive crates and a Tokio-only commit — ADR-0064
- [x] Interning exposed to the bindings — closed 2026-11-23: the bindings already reach core directly (`okm-python`, `okm-steel`, `okm-entry` all depend on `okm-core`, and `okm-steel` reads the predicate vocabulary through `obj_vocab`), so what was owed was a surface — write a categorical field by name instead of its `u8` id — and no binding host declares `Vocab<N>`: every such field in the tree is Rust (`krystallizer`'s node kind, log event and source) — ADR-0032