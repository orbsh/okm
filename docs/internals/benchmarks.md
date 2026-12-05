# Baseline Benchmarks

> **Languages:** [English](benchmarks.md) (primary) · [中文](benchmarks.zh-CN.md)

Baseline numbers for the core paths (PLAN Phase 7 "Benchmarks"), recorded 2026-09-12 on the initial criterion baseline (`--save-baseline initial`). Purpose: relative comparison across engine/codec changes — **not** absolute truth. Shared-runner variance is ±5%; no CI regression gates until a dedicated runner exists. Shape-dependent sizing (how the dynamic segment behaves as fields and bodies grow) is not a baseline and lives in [dynamic segment](dynamic-segment.md).

Re-run: `cargo bench -p okm-core --bench core_paths` (add `-- --baseline initial` to compare against this table). Engine-specific benches (fjall/slatedb/remote round trip) land as separate bench files when wired.

## Environment

- dev profile (criterion builds benches in release by default — numbers
are release-grade), local runner
- MockStore is gone; baseline engine = TestStore default (slatedb
in-memory) — memory-locality representatives, not disk-engine representatives

## Declarations under test

- `BenchKey { org_id: u32, user_id: u64, tag: [u8; 4] }` — 16-byte key
- `BenchRow { level: u32, score: Reverse<u64>, visits: VarInt<u64>, name: String }`
— hot 6B + two cold TLV frames, one field index (by_level) + one reduce (count+sum per level)

## Key / payload encoding

| path | mean |
|---|---|
| key encode (16B, 3 fields) | 5.5 ns |
| key decode | 3.0 ns |
| encode_prefix_named (full 3 fields) | 7.7 ns |
| encode_prefix_named (first 2) | 7.0 ns |
| payload encode (hot 6B + 2 cold frames) | 92.4 ns |
| payload decode | 11.8 ns |
| Reverse\<u64\> bit-flip | 4.9 ns |

Readings: pure pointer-slicing decode is ~2× faster than encode (no allocation). Payload encode is dominated by the two TLV frames + String heap copy; hot-segment arithmetic is sub-ns.

## Index scan + fetch-back (per prefix value)

Recorded 2026-09-12:

| fanout | scan_index + fetch-back | scan_covered |
|---|---|---|
| 1 | 124 ns | 85 ns |
| 100 | 11.1 µs (~111 ns/row) | — |
| 10,000 | 1.29 ms (~129 ns/row) | — |

Linear in fanout (~110-130 ns/row: key decode + payload point-read per hit). scan_covered at fanout 1 saved the fetch-back read (~30%).

Re-run 2026-10-24, after `includes` gained its read side and both doors became comparable at every fanout (the bench index is now `by_level { fields(level), includes(score) }`, so the covered scan really decodes an 8-byte field instead of an empty segment):

| fanout | scan (fetch-back) | scan_covered | ratio |
|---|---|---|---|
| 1 | 11.0 µs | 6.4 µs | 1.7× |
| 100 | 515 µs (5.2 µs/row) | 104 µs (1.0 µs/row) | 4.9× |
| 10,000 | 60.8 ms (6.1 µs/row) | 10.7 ms (1.1 µs/row) | 5.7× |

The absolute values do not line up with the 2026-09-12 block (runner and engine version both moved), so compare ratios within a block, never across. What the ratio says: one fetch-back hit costs ~5 µs more than a covered hit, so a high-fanout read is ~5× faster through the covered door — that gap is the whole reason `includes` exists, and the reason it is opt-in (every row write pays for the copied bytes).

## Write path (in-memory engine)

| path | mean |
|---|---|
| put (row + index entry + reduce fold) | 1.31 µs |
| point get | 42 ns |
| batch commit (100 ops) | 4.1 µs (~41 ns/op) |

The full semantic put (primary + index + reduce RMW) costs ~1.3 µs on an in-memory map — the reduce's read-modify-write and the index entry are the dominant parts, not the primary write. Raw batch ops commit at ~41 ns/op; the gap to a semantic put is index/reduce maintenance.

## The same rows in four places: OKM+fjall, bare fjall, Redis, Parquet

`cargo run -p okm-core --release --example engine_paths --features fjall` — one machine, one thread, **1,000,000 rows** of the shape used throughout this document (`BenchKey` + `BenchRow`: one index, one reduce).

Writes are one timed pass: a second pass would overwrite, and an overwrite in an LSM is a tombstone plus a reduce unfold, several times slower than an insert — a median over three runs would have measured that instead of the write. Reads and scans are the median of three. The scan probe is one index value holding a hundredth of the table (`level = i % 100`), so 10,000 rows behind one value.

**Bare fjall** is the arm that matters here: the same index value and the same documents, split into two keyspaces, iterated with fjall's own iterator — no okm in between, so no key struct, no document decode, no reduce, no `VirtualStorage` hop. It answers "can an LSM do a batch scan", and it says where okm's scan spends its time.

The Redis arm spoke to valkey 9.1.2 over loopback through a RESP client written into the example, so no crate joins `okm-core` for it; `REDIS_URL` points it elsewhere and it skips itself when nothing answers.

The mapping, because it is what makes the columns comparable: an OKM **put** is the row, its index entry and its reduce fold in one call; bare fjall's put is two writes, document and index entry, with no reduce; in Redis it is `SET` + `SADD` + two `HINCRBY` inside `MULTI`/`EXEC`. A **batch** is one `Batch::commit` against one `MULTI`+`EXEC`. A **scan** is one index value with 10,000 rows behind it, with the row fetched and without it (`scan_covered` / `SMEMBERS` with the score in the member). Parquet has no counterpart to any of the point operations, so those cells are empty.

| arm | put | get | batch (100 rows) | scan (10,000 rows) | covered | on disk / in server |
|---|---|---|---|---|---|---|
| okm + fjall (Buffer mode) | 4.8 µs | 1.2 µs | 0.97 µs/row | 10.1 ms (1.01 µs/row) | 5.0 ms (0.50 µs/row) | 208 MB |
| bare fjall (no okm) | 1.7 µs | 782 ns | — | 4.4 ms (0.44 µs/row) | 1.2 ms (0.12 µs/row) | 208 MB |
| parquet (zstd 1) | 0.12 µs | — | — | 25.4 ms, full pass (25 ns/row) | — | 3.3 MB |
| redis / valkey (loopback) | 22 µs | 8.4 µs | 3.1 µs/row | 4.4 ms (0.44 µs/row) | 1.2 ms (0.12 µs/row) | 171 MB |

How to read it:

- **Point lookups are what this store is for, and at this size fjall is an order of magnitude ahead**: 777 ns bare, 1.1 µs through okm, 8.3 µs on Redis. The gap is not memory against disk — by the storage hierarchy in the wiki, that difference is one order of magnitude at most, and zero when the working set sits in the page cache — it is one round trip, which every Redis read pays.
- **Batch scanning is not the core scenario, and it belongs to Parquet anyway**: okm exports Parquet, and the exported directory is a table (Delta log) on top of it, at 3.4 bytes per row and 25 ns per row for a full pass. Judging a store by "scan a hundred rows, scan ten thousand" is analytic work pushed into an OLTP engine.
- **And in the case Redis is supposed to win — one set, every member in one round trip — it does not win much.** Against bare fjall: fanout 100 is 109 ns per row for the LSM against 192 for Redis; 1,000 rows is 102 against 121; 10,000 is 132 against 116; 100,000 is 196 against 136. Redis's advantage appears past ten thousand rows and tops out at 1.4x, while below a thousand the LSM is faster.
- **okm's own scan is slower than both** (490 ns per row at fanout 100, 4.6x bare fjall), and that difference is the model layer, not the engine. Where it goes, measured: one redundant copy (the suffix of each entry re-allocated so the prefix could be dropped) was worth 26 ns per row in isolation — 151 ns against 125 ns over the same 10,000 entries, now drained instead of copied — and the rest is `ScanIter` handing back an owned `(Vec, Vec)` per row plus the typed entry decode. Removing those copies is a `VirtualStorage` trait change, and it is not worth it for a scenario whose real home is Parquet. Charging any of this to "disk is slow" is the misattribution the wiki argues against.
- **Writes: 1.7 µs bare, 22 µs on Redis.** Nothing in those 22 µs is the data structure; it is round trips and protocol parsing.
- **The durability knob is worth 76x**: the same fjall, same put, 4.8 µs buffered against 0.37 ms with an fsync per write.
- **Footprints**: fjall's LSM files at 208 MB (218 B/row; 130–208 MB across runs depending on where compaction stood), Redis's 171 MB of `used_memory`, Parquet's 3.3 MB. None is comparable with the series log's 56 B/record — a KV store with an index and a reduce is a different job.

### One index value, covered: okm's scan, bare fjall, and Redis

| fanout | okm scan | bare fjall | redis | bare fjall ÷ redis |
|---|---|---|---|---|
| 1 | 7.0 µs | 842 ns | 7.8 µs | 0.1x |
| 10 | 1.1 µs | 144 ns | 879 ns | 0.2x |
| 100 | 490 ns | 107 ns | 197 ns | 0.5x |
| 1,000 | 452 ns | 102 ns | 128 ns | 0.8x |
| 10,000 | 495 ns | 124 ns | 177 ns | 0.7x |
| 100,000 | 356 ns | 188 ns | 142 ns | 1.3x |

Cost per row, no row reads, one run.

- **Redis's "batching advantage" only exists against okm's model layer.** Against the bare LSM it is slower below a thousand rows and at best 1.3x faster at a hundred thousand — in its best shape (one set, one `SMEMBERS`, no decoding), that is the whole win.
- **Bare fjall is 100–190 ns per row and nearly flat**; the 356–495 ns okm shows is about 4x model layer (the engine iterator's owned pair per row, the typed decode, the result vector), not engine.
- **At fanout 1 none of the three is cheap** (6.7 µs / 952 ns / 8.0 µs): opening a range, decoding one entry and building a result set is fixed cost. Asking for one row should be a primary-key read — the get column: 1.1 µs okm, 777 ns bare, 8.3 µs Redis.
- **A covered row costs less than half a point get** (500 ns against 1.2 µs through okm, and a sixth of one bare): the index half was never the expensive half; the row reads are, and a batch scenario should avoid them or hand them to Parquet.
- **So**: point lookups lose to Redis by an order of magnitude, batch scans win by 1.1–1.4x at best, and batch scans are not what a store is for. That is the wiki's critique measured — Redis's problem is not that in-memory is bad, it is that it is ahead in neither direction and still costs a network hop and a process to operate.

## The same rows in a SQLite file: okm against rusqlite, 10 000 to 100 000 rows

`cargo bench -p okm-core --features fjall --bench vs_sqlite`

SQLite is the in-process baseline the README itself names ("if embedding is what you need, rusqlite is the safer choice"), and it is the one comparison here where the other side is the same kind of thing: a library inside the caller's process, one file on the same disk, no network in between. The corpus is the shape used above (`CmpKey` = `u32` tenant + `u64` row id, `CmpRow` = tenant, status, amount, label) with 90 % of the rows in tenant 1 and the rest interleaved over twenty tenants, at 10 000, 50 000 and 100 000 rows — the range where an embedded store is a real application's table and both sides are still a working set in the page cache.

What makes the arms comparable is pinned in the harness rather than argued here: SQLite holds a `WITHOUT ROWID` table keyed `(org_id, row_id)`, clustered on the primary key the way OKM's primary entries are ordered, with the same three secondary indexes OKM declares (`by_org`, `by_org_status`, and `by_org_covered` carrying `amount`) — not a heap plus a second B-tree copy of the key; fjall runs its default buffered write while SQLite runs `journal_mode=WAL, synchronous=NORMAL` — the WAL setting that does not sync on every commit — and the harness prints both values it reads back, so the config is checkable rather than asserted; one connection, prepared statements reused, both corpora seeded once per scale, the fjall memtable sealed and compaction settled before measuring, every page warmed; and no `#[ok_reduce]`, because SQLite has no counterpart and the reduce is priced on its own above.

### Point reads and index reads

Two more arms sit beside each pair: bare fjall and bare redb on the same corpus — the raw entry bytes through the same store, no key struct, no document decode, no fetch-back. They are the only thing that separates a model-layer cost from an engine cost, and the answer differs by question and by engine.

| rows | bare fjall `get` | okm point `get` | bare redb `get` | SQLite `SELECT` by primary key |
|---|---|---|---|---|
| 10 000 | 490 ns | 1.61 µs | 348 ns | 1.81 µs |
| 50 000 | 496 ns | 1.78 µs | 353 ns | 1.93 µs |
| 100 000 | 481 ns | 1.78 µs | 463 ns | 1.95 µs |

One index value, tenant 2 (50, 250 and 500 rows behind it). The bare engines walk the index entries only, so they belong beside the covered columns:

| rows | fan-out | bare fjall | okm covered | bare redb | okm+redb covered | SQLite covered | okm fetch-back | SQLite rows |
|---|---|---|---|---|---|---|---|---|
| 10 000 | 50 | 483 ns/entry | 491 ns/entry | 205 ns/entry | 248 ns/entry | 108 ns/entry | 2.08 µs/row | 226 ns/row |
| 50 000 | 250 | 390 ns/entry | 453 ns/entry | 180 ns/entry | 226 ns/entry | 83 ns/entry | 2.10 µs/row | 200 ns/row |
| 100 000 | 500 | 374 ns/entry | 431 ns/entry | 178 ns/entry | 222 ns/entry | 80 ns/entry | 2.20 µs/row | 194 ns/row |

A 1 000-row page in primary-key order — `scan_keys` on `CmpKey::prefix().org_id(1)` for OKM, `WHERE org_id = 1 ORDER BY row_id LIMIT 1000` for SQLite. The bare engines walk the same window as raw `(key, value)` pairs, values included:

| rows | bare fjall (pairs) | okm keys | okm rows (key + read) | okm rows (primary) | bare redb (pairs) | okm+redb rows (key + read) | okm+redb rows (primary) | SQLite keys | SQLite rows |
|---|---|---|---|---|---|---|---|---|---|
| 10 000 | 470 µs | 380 µs | 1.92 ms | 484 µs | 183 µs | 1.30 ms | 237 µs | 80.8 µs | 191 µs |
| 50 000 | 472 µs | 376 µs | 1.99 ms | 486 µs | 183 µs | 1.31 ms | 238 µs | 79.7 µs | 192 µs |
| 100 000 | 448 µs | 376 µs | 2.07 ms | 481 µs | 183 µs | 1.39 ms | 235 µs | 80.0 µs | 195 µs |

- **A point read is a tie with SQLite, and both LSM numbers are the engine's.** Bare fjall answers the primary key in 0.48–0.50 µs, bare redb in 1.06–1.16 µs, and a decoded document costs 1.61–1.78 µs on the fjall side — so the key encode, the payload decode and one owned copy of the value are ~1.3 µs on top of the engine read. SQLite's row assembly lands at 1.81–1.95 µs, which is why the tie is real at the question's own scale; it is a tie between OKM's model layer and SQLite's engine, not between two engines. Redb now answers it fastest of the three — 348–463 ns, below bare fjall's 0.48–0.50 µs and a quarter of SQLite's 1.81–1.95 — because the store keeps one read handle instead of opening a transaction and a table handle per call (ADR-0084). Before that fix the same arm was 1.06–1.16 µs, and the ceremony was the whole difference.
- **The covered walk splits cleanly by engine.** SQLite's covering index answers in 80–108 ns per entry; bare redb is 178–205 ns, bare fjall 374–483 ns; the model layer adds 15 % on fjall (431 ns at 100 000 rows) and 25 % on redb (222 ns). So the ~4.7x against SQLite on the LSM is an LSM cost — an owned `(key, value)` per entry plus the iterator's per-entry merge across memtable and SSTs with an MVCC key comparison (block compression is off at L0/L1 under fjall's default policy, so it is not the codec) — while a copy-on-write B-tree halves it. The copies are priced separately: the same walk reading fjall's own refcounted `Slice` views instead of copying them into `Vec`s (`fjall/index_scan_nocopy`) is 331 ns/entry against 363 with them — 9 %, and the model's own `RawHit` copies are another ~15 % above that. Borrowed slices would therefore buy about a sixth of the gap; the other 4x is the iterator, and reaching SQLite's 80 ns would also take in-page records instead of separate key/value bytes, which is a B-tree property rather than a model-layer one.
- **The row page is now a decode, not a read.** The `key + read` columns are what the typed primary verb answered until ADR-0083 §1 landed: a key walk plus one point read per row — 2.07 ms on fjall and 1.39 ms on redb for 1 000 rows, against 448 µs and 183 µs for the bare engines walking the same entries WITH their values. The `primary` columns are the same page asked through `Primary<R>`, whose entry value is the payload: 484 / 486 / 481 µs on fjall and 237 / 238 / 235 µs on redb, flat in the store's size. That is 7 % above the bare fjall pair walk and 29 % above the bare redb one, and the difference is the payload decode — 33 ns and 52 ns a row. Against SQLite's 191–195 µs the page is 2.5x on fjall and 1.2x on redb, where it was 10x and 7x.
- **A fold can skip the copies, and the saving is the engine's.** `scan_range_visit` (ADR-0083 §3) hands the engine's own bytes to a callback instead of allocating a `(Vec, Vec)` per entry. On the same 1 000-entry primary window at 100 000 rows: `fjall/range_1000` 401 µs through the iterator, `fjall/range_visit_1000` 337 µs — 401 → 336 ns an entry, 16 %. redb shows nothing, which its own probe already said: copying out of its page cache was free (135.4 ns with the copies, 136.4 without). The typed arms do not move — 455–481 µs either way — because their items are owned by definition, and that is the boundary the decision drew.
- **Both page columns are flat in the store's size** (376–380 µs, 80 µs) because the page is bounded by the LIMIT, so these are per-row costs of the walk, not scaling effects.

### Where redb's two numbers come from

Neither is the engine's, so a separate probe (100 000 entries, 30-byte keys, 4-byte values, one write transaction, warm) takes them apart:

| step | cost |
|---|---|
| `begin_read()` | 363 ns |
| `open_table()` | 397 ns |
| `get()` on an already-open table | 297 ns |
| range walk, guards only, no copy | 136 ns/entry |
| the same walk with `to_vec()` on both halves | 135 ns/entry |
| the same walk without per-item range bounds (`iter()`) | 113 ns/entry |
| the same walk with 8-byte keys instead of 30 | 127 ns/entry |
| 100 000 rows seeded in one write transaction | 1.8 µs/row |

So the point read is a 0.30 µs lookup sold at 1.16 µs: the trait's `get(&self, key)` cannot hold a read view, so every call opens a transaction and a table handle — 0.76 µs of ceremony. And the 178 ns covered walk is 136 ns of engine plus ~42 ns of adapter (two `to_vec`s, and `RedbScan::set_pos` copying the key once more to answer `seek`) plus the covered decode; on redb the copies themselves are free (135 against 136), unlike fjall's 32 ns.

The engine floor is still 1.7x SQLite's 80 ns, and three things are measurable in it: the range bound re-checked per item (23 ns), a 30-byte byte-string key compared instead of a 4-byte varint (9 ns), and a refcounted guard per item where SQLite pins a page once and then walks pointers inside it. Both are B-trees; what differs is the unit of work per step — a guard over two separate byte strings against a cursor inside a pinned page.

The ceremony is removable, and it was removed the same day (ADR-0084): `ReadOnlyTable` owns its `Arc<TransactionGuard>` and carries no lifetime parameter (`redb/src/table.rs:857`), so the store caches one table handle and drops it before every write. The point arm is now 348–463 ns across the three sizes — 297 ns of lookup plus the copy, ahead of bare fjall's 0.48. Two conditions came with it: it must be dropped on every write or reads stop seeing writes, and while it lives it pins the pages it touched — the same lifetime a scan already has. fjall needs none of this: `Keyspace::get` is `tree.get(key, SeqNo::MAX)`, with no transaction object to open, and its 3.1 `Snapshot` exposes only `seqno()` and `range()`, so there is no handle to cache. The walk half of this section is unchanged: 136 ns of engine, 178 through the adapter.

The seeding phase is the other half of the story: `Collection::put` commits per row and redb's default durability is `Immediate`, so that column pays one fsync per row and nothing else; the same 100 000 rows in one write transaction are 1.8 µs per row, ahead of SQLite's 3.07 per row in one transaction.

### Writes and space

| rows | okm overwrite | SQLite `UPDATE` | okm load, 1 put/row | SQLite load, 1 INSERT/row | okm load, 1 000/commit | SQLite load, 1 000/txn |
|---|---|---|---|---|---|---|
| 10 000 | 5.62 µs | 11.1 µs | 62.3 ms (6.2 µs/row) | 970 ms (97 µs/row; 0.54–1.36 s) | 55 ms (5.5 µs/row) | 28.1 ms (2.8 µs/row) |
| 50 000 | 5.72 µs | 11.4 µs | 334 ms (6.7 µs/row) | 8.72 s (174 µs/row; 3.0–16.0 s) | 295 ms (5.9 µs/row) | 184 ms (3.7 µs/row) |
| 100 000 | 2.97 µs | 11.5 µs | 718 ms (7.2 µs/row) | 15.5 s (155 µs/row; 7.8–25.9 s) | 601 ms (6.0 µs/row) | 850 ms (8.5 µs/row) |

| rows | okm data files | okm journal | SQLite db | SQLite wal |
|---|---|---|---|---|
| 10 000 | 0.7 MiB (73 B/row) | 64.0 MiB | 0.7 MiB (73 B/row) | 0.7 MiB |
| 50 000 | 3.6 MiB (76 B/row) | 64.0 MiB | 3.4 MiB (71 B/row) | 3.4 MiB |
| 100 000 | 7.2 MiB (76 B/row) | 64.0 MiB | 13.9 MiB (146 B/row) | 7.0 MiB |

- **An overwrite is OKM's by ~4x, and the comparison is only fair because both sides now skip what they can.** Before ADR-0086 `put` re-wrote all three index entries and the primary entry whether the indexed values changed or not, for 5.6–5.9 µs; now it derives the replaced row's faces and writes only the ones whose bytes differ — the two indexes that read `org_id`/`status` are skipped, the covering index whose `includes` carries `amount` is not — for **2.97 µs**. SQLite updates two non-indexed columns and pays 11.1–11.5 µs for the page rewrite and the commit, which is its own version of the same asymmetry: it also re-writes a page for a row it changed. The insert rows are untouched (7.2 µs a row, from 7.0).
- **One commit per row costs SQLite 15–25x what it costs OKM, and neither is paying for the row.** 6.2–7.0 µs per put against 97–174 µs per autocommit INSERT: both write the same row and the same three index entries. The difference is the commit path — an LSM's append to a memtable and a sequential journal against SQLite writing each transaction's dirty pages into the WAL and updating its index, which is also why the SQLite column moves 2–3x from run to run (the quoted ranges are the 10 samples' confidence bounds) while the OKM column does not.
- **Batched is now the cheap column, and getting there took two fixes, not one.** OKM at 1 000 rows per commit was 14.1 µs a row — *slower than its own per-row path*. `save_with_prev_into(prev = None)` reads the previous row through `BatchStore`, and `BatchStore::get` answered by scanning the batch's op list backwards: ~4 000 ops per 1 000-row batch, so each row's read walked up to 4 000 of them. A key index in `Batch` (ADR-0083 §2) took it to 10.8–11.0 — and that was not the end of it: the index answered the keys it knew and fell back to the walk for the ones it did not, which in a load is every key (every row is new), so the read-through still cost 5.4 µs a row against 0.25 for a plain engine `get`. A miss is `None`, and the column drops to **5.5 / 5.9 / 6.0 µs a row** at 10k/50k/100k — below the per-row `put` path (6.2–7.2), which is the point of a batch. What is left is the engine's per-op price: a commit costs ~1.08 µs an op whether the batch holds 100 ops or 4 000, so ~4.3 µs of each row is `commit_batch` and batching saves only the per-commit constant.
- **The documents are the same size; the files are not.** 73–76 B per row on both sides is the encoding meeting its own claim — OKM stores four entries per row (primary plus three indexes) in that. SQLite's db file is quoted as loaded, with no `VACUUM`: 71 B/row at 50 000 and 146 at 100 000 is a clustered B-tree receiving interleaved inserts, i.e. page fill, which is why the space question is answered properly at five million rows in the section above and only sketched here. fjall's journal is the same fixed 64 MiB allocation as everywhere in this document, excluded from the data column and shown beside it.
- **What this does not say.** One machine, one thread, warm cache; the SQLite autocommit arm moves 2–3x run to run, so read its column as "hundreds of microseconds per row" and the OKM column as the stable one. Reduce, capture and the changelog are not in these tables, and neither is Parquet: this is the same-kind-of-thing comparison, not the whole case for or against a store.

## The graph: a million edges, k hops

100 000 nodes at average out-degree 10, walked from 1 000 seeds. Both stores key
the edge by `(src, dst)` and read only keys on a hop — SQLite a `WITHOUT ROWID`
table with that primary key, OKM a primary entry with that key — so a hop costs
what a hop costs, not a row assembly. Both deduplicate `(node, depth)`, i.e. the
arms answer one reachability question, asserted before timing.

| hops | okm, a scan per source | okm, one pass when the frontier is dense | sqlite |
|---|---|---|---|
| 1 | 9.82 ms | 9.42 ms | 14.17 ms |
| 2 | **120.5 ms** | 120.9 ms | 158.0 ms |
| 4 | 2.177 s | **1.223 s** | 1.774 s |

- **The order flips at depth, and each side flips for its own reason.** OKM wins
  one and two hops by 1.4x and 1.2x; SQLite wins four by 1.16x. OKM's cost is
  per SOURCE, not per hop: 10 µs for a node with ten edges, unchanged from the
  first hop to the fourth, because that is what opening a prefix scan per source
  costs (setup, not the ten bytes it returns). SQLite's per-hop cost is
  per QUERY — the recursive CTE's machinery, ~13 ms of it at one hop — and its
  per-row marginal is cheaper than OKM's (80 ns in a covered walk against 400),
  so the more edges a hop reads, the better SQLite looks. Deep traversal is the
  one place in this document where the row store wins, and it wins on arithmetic
  rather than on structure.
- **The lever is a planning decision, and the caller can make it today.** The
  third column is the same graph walked by code that asks how dense its frontier
  is: below a quarter of the node space it scans each source, above it reads the
  whole edge table once and filters. One and two hops take the first path and
  measure the same as the second column (9.42 vs 9.82, 120.9 vs 120.5 — identical
  code, so that is the control). Four hops take the second: **1.223 s, 1.45x
  faster than SQLite and 44 % faster than a scan per source.** So the deep-hop
  verdict was never structural — it was 10 µs of per-source setup multiplied by a
  frontier that had covered most of the graph. What OKM cannot express is the
  middle of that range: a set of adjacent sources as one range, which would beat
  both paths when the frontier is neither sparse nor saturated (PLAN.md).
- **What this does not say.** One machine, one thread, warm cache, and the SQLite
  graph ride a 13.9 MiB file with its WAL drained. Out-degree 10 and scattered
  successors: a graph whose neighbours are contiguous in key order would favour
  whichever side exploits that, and neither arm does.

## Space: the same rows in OKM, Parquet, PostgreSQL 18 and InnoDB

`cargo run -p okm-core --release --example size_vs_parquet --features fjall`

Five million order rows of medium width: a `u32`+`u64` key, a 1-byte categorical, a 3-byte currency code, two `i64` stamps, two `u64` ids, a `u16` count, a ~20-byte email and a ~53-byte note — 127.5 B/row as CSV text. The generator is seeded, so every arm sees the same bytes, and `--emit-csv <path>` writes those rows out for the engines this crate cannot link; the PostgreSQL and InnoDB numbers below were measured on that file.

What each number counts:

- **okm** — the store's data files once the write burst has been replayed on reopen and compaction has drained (`disk_space` minus the journal). The journal is quoted separately: it is one bounded segment holding the not-yet-flushed tail, not a second copy of the table.
- **PostgreSQL 18.7** — heap + primary-key btree + one secondary index (`pg_relation_size`), after `VACUUM ANALYZE`. "Packed" adds `REINDEX` to both btrees.
- **MariaDB 11.4 (InnoDB, `DYNAMIC`, 16 KiB pages)** — clustered index + one secondary index (`data_length`, `index_length`), after `ANALYZE`. "Packed" adds `OPTIMIZE TABLE`.
- **Parquet** — one file, arrow-rs 60, 100 000-row row groups, dictionary encoding in both arms.
- **WAL is excluded everywhere**, because a database's log is not its table: PostgreSQL's `pg_wal` reached 1.0 GB during this load and InnoDB's `ib_logfile` is 100 MB preallocated. fjall's journal is the one that had to be shown, since it sits inside the store directory.

| store | B/row | total | what it is |
|---|---|---|---|
| okm, document only | 112.2 | 560.9 MB | entries, no index (logical 121.4 B/row) |
| okm, + one secondary index | 128.5 | 642.4 MB | entries + index (logical 153.4 B/row; 50.9 MB live journal beside it) |
| PostgreSQL 18.7, packed | 220.8 | 1,104.0 MB | heap 788.7 + PK btree 157.7 + index 157.5 |
| PostgreSQL 18.7, as loaded | 231.2 | 1,156.1 MB | the PK btree at 50 % fill before `REINDEX` |
| MariaDB/InnoDB, packed | 182.8 | 914.2 MB | clustered 740.3 + secondary 173.9 |
| MariaDB/InnoDB, as loaded | 188.1 | 940.5 MB | before `OPTIMIZE` |
| Parquet, zstd(1) | 33.0 | 165.1 MB | dictionary + RLE + zstd |
| Parquet, uncompressed | 115.6 | 577.9 MB | dictionary + RLE only |
| the CSV these were loaded from | 127.5 | 637.7 MB | raw text, for scale |

How to read it:

- **The row stores are one family and the columnar file is another.** okm 128.5, InnoDB 182.8, PostgreSQL 220.8 — a 1.7× spread among engines that all answer point reads; Parquet is **3.9× below okm** and cannot answer one at all. Which of the two matters is a workload question, not a format ranking.
- **Where okm's bytes go**: 153.4 logical = 121.4 document entry (15-byte key + 106-byte value) + 32.0 index entry. On disk it is 128.5, not 186: block prefix sharing is worth ~8 % on the documents (121.4 → 112.2) and it halves the index entry, whose 32 logical bytes cost 16 on disk — every entry in a block starts with the same namespace and key prefix.
- **Where PostgreSQL's go**: the heap spends 157.7 B/row to hold 119 B of column data. The 38.7 B difference is the 24-byte tuple header (23 + the alignment step), the 4-byte item pointer, per-attribute alignment padding (four `int8`s force `int4` neighbours to pad), and the page header. The other 63.1 B/row is btrees — and the primary-key btree is a second copy of the key, because a PostgreSQL heap has no order of its own.
- **Where InnoDB's go**: clustering on the primary key removes that second copy, and it pays for it differently — 18 B/row of hidden columns (5-byte record header, 6-byte `DB_TRX_ID`, 7-byte `DB_ROLL_PTR`) plus 15/16 page fill. The secondary index carries the PK again, which is why it is 34.8 B/row for a 16-byte row.
- **What Parquet is doing**: no compressor is involved in the 115.6 arm — dictionary encoding and RLE alone put one file *below* the CSV it was loaded from, because repeated categories and email domains collapse to ids. zstd then does the remaining 3.5×, on the columns whose entropy is not structural (the note text, the ids).
- **One knob, not a property**: compression. fjall's block compression is off in the default keyspace options, PostgreSQL compresses only TOAST-able values (≥ ~2 KB), InnoDB needs page compression or `ROW_FORMAT=COMPRESSED`. Turning on fjall's block compression would put okm well below both SQL engines and nowhere near the column store — that gap is the encoding, not the codec.
- **The LSM number depends on where compaction stood.** The same table at one million rows reads 142.9 B/row for the indexed arm, because that run measured the first flush generation; five million rows have merged levels behind them. Quote the shape (well below the two SQL engines), not the last digit.
- **Index cost is real but small at this width**: 16.3 B/row on disk for a declared secondary index whose entry is 32 B logically — and that is the entry `includes(amount)` pays for on every row write.

Scaling what was measured (single copy, no replicas): 100 million of these rows is **12.9 GB** on okm, 22.1 GB in PostgreSQL, 18.3 GB in InnoDB, 3.3 GB in Parquet.

Reproducing the two SQL arms — the same CSV, each engine's own narrowest natural type (a PG enum is a 4-byte OID, an InnoDB `ENUM` is 1 byte, which is part of the gap):

```sql
-- PostgreSQL 18
CREATE TYPE order_status AS ENUM ('pending','paid','shipped','refunded','cancelled');
CREATE TABLE orders (
  org_id int4 NOT NULL, order_id int8 NOT NULL, status order_status NOT NULL,
  currency char(3) NOT NULL, amount int8 NOT NULL, created_at int8 NOT NULL,
  customer_id int8 NOT NULL, items int2 NOT NULL, email text NOT NULL, note text NOT NULL,
  PRIMARY KEY (org_id, order_id)
);
CREATE INDEX by_created ON orders (created_at) INCLUDE (amount);
\copy orders FROM 'orders.csv' WITH (FORMAT csv)
VACUUM ANALYZE orders;
SELECT pg_relation_size('orders'), pg_relation_size('orders_pkey'), pg_relation_size('by_created');

-- MariaDB 11.4
CREATE TABLE orders (
  org_id INT UNSIGNED NOT NULL, order_id BIGINT UNSIGNED NOT NULL,
  status ENUM('pending','paid','shipped','refunded','cancelled') NOT NULL,
  currency VARCHAR(3) NOT NULL, amount BIGINT UNSIGNED NOT NULL,
  created_at BIGINT NOT NULL, customer_id BIGINT UNSIGNED NOT NULL,
  items SMALLINT UNSIGNED NOT NULL, email VARCHAR(64) NOT NULL, note VARCHAR(128) NOT NULL,
  PRIMARY KEY (org_id, order_id), KEY by_created (created_at, amount)
) ENGINE=InnoDB;
LOAD DATA LOCAL INFILE 'orders.csv' INTO TABLE orders FIELDS TERMINATED BY ',';
ANALYZE TABLE orders;
SELECT data_length, index_length FROM information_schema.tables WHERE table_name = 'orders';
```

## Space: what the change log costs, and what the lake gives back

A capturing table pays two bills: the frames it appends, and the baseline compaction writes so that a reader has somewhere to start. Both carry the **truth half** with payloads (ADR-0056) — index, reduce and graph faces are derived and never logged. Measured by the `changelog_size` probe on the same 1 M rows as the space table above, writing through `ChangelogStore` and then calling `compact(0)`:

| what | B/row | on disk | notes |
|---|---|---|---|
| log, delta segments | 130.0 | 130.0 MB | 2 sealed segments, 64 MiB rotation |
| log, baseline after `compact(0)` | 125.4 | 125.4 MB | full scan of the truth half, written back as segments |
| store, one secondary index | 142.9 | 142.9 MB | the indexed arm of the table above |
| lake export, as drained today | 36.3 | 36.3 MB | parquet zstd(1) + `okm_op`/`okm_slot`/`okm_seq`; 120.2 before ADR-0071 §5 |
| parquet zstd(1), same rows | 33.0 | 33.0 MB | no change columns |
| lance v2, default encoding | 39.5 | 39.5 MB | 4 files, written in 0.2 s |

Three things are worth reading off it:

- **The frame costs 8.6 B per write** (4 B frame length, 1 B op count, 3 B op header over a 15-byte key and a 106-byte value): 130.0 measured against 121.4 logical, about 7 %. It is fixed, so a 20-byte row would pay 40 %.
- **The log is the only copy with no prefix sharing.** Against the store's documents (112.2 B/row) it is larger; against the indexed store it is 0.91×.
- **The baseline is a full state copy**, so the steady state is `1 × table + ≤ 1 GiB`, and the 1 GiB default is bigger than a table under a gigabyte: at 5 M rows that window alone is 214.7 B/row. Whole-host accounting with capture on is therefore ~2× the table — 253.9 B/row at 5 M, against 128.5 for the store.

What a write rate turns that into (130 B/write, 64 MiB segments, the 1 GiB compaction trigger):

| writes/s | bytes/s | per day | a segment seals every | compaction fires every |
|---|---|---|---|---|
| 1 000 | 0.13 MB | 11.2 GB | 8.6 min | 2.3 h |
| 10 000 | 1.3 MB | 112.3 GB | 52 s | 14 min |
| 100 000 | 13 MB | 1.12 TB | 5.2 s | 1.4 min |

The log is a hint, not a WAL: frames are at-most-once and are not individually fsync'd, which is why a migration still ends with a reconcile scan of the old store.

The lake side of the same rows is **36.3 B/row**: `snapshot::parquet_io` writes with zstd level 1 (ADR-0071 §5), where the same file came out at 120.2 before the codec was set, and the change columns cost the difference against the plain 33.0 arm.
## Dynamic codec tax (the dynamic form vs the Rust derive, same declaration)

| path | dynamic | derive | tax |
|---|---|---|---|
| key encode | 40.0 ns | 5.1 ns | ~7.8× |
| payload encode | 84.2 ns | 107.7 ns | ~0.8× (dynamic was faster here) |

The interpreter tax on keys is real but absolute-scale tiny (40 ns vs 5 ns — both far below any engine op). The payload reversal (dynamic faster than derive) indicates the derive's String TLV path allocates more than the schema walk — worth an investigate later, not a blocker. Dynamic decode benchmarks land with the PyO3 binding work.

### Entry production: the document by name vs the payload by bytes (2026-11-21)

Two declared faces over one row — a hot field, a covered field, a cold `Str` tail:

| path | mean |
|---|---|
| `dynamic-tax/index_entries/plain_from_names` | 187.7 ns |
| `dynamic-tax/entry_layout/plain_from_bytes` | 27.1 ns |

The first reads the document by NAME: one map lookup per field per entry, a fresh `Vec` for every key and every includes segment. The second is the compiled walk, which slices the key bytes the write encoded and the payload bytes it is about to store (ADR-0076 §1); the two answer byte-identical entries (`okm-core/tests/entry_layout_test.rs`). This is the gap the dynamic write path now runs on, and the reason it compiles its `Plain` faces at declaration time.

## The change log's capture tax

`cargo run --release --example changelog_tax -p okm-core --features fjall` (9 paired rounds × 5,000 puts, order flipped each round, median of the per-round ratios — two fjall stores compact on their own schedule, so an unpaired median drifts):

| path | mean |
|---|---|
| put, no log | 1.32–1.55 µs |
| put, captured | 1.37–1.71 µs |
| capture tax | **+84 to +99 ns/write, +6.9 to +8.5%** (one outlier run: +54 ns, +5.4%) |

Six runs on this machine: +54/+5.4%, +84/+7.2%, +95/+8.5%, +99/+6.9%, +132/+4.7%, and one unpaired early run that printed a NEGATIVE tax (that is what the paired rounds fixed). Read it as **~+50 to +135 ns/write, ~5 to 8%**, call it ~90 ns.

The tax is the encode of the frame plus a memcpy into the segment buffer: at 16 B keys and a ~45 B payload it is well under a tenth of a durable put, and it does not touch the store's own cost. The spread is the machine, not the code — the two arms are two fjall stores compacting on their own schedule, which is why the numbers come from paired rounds with the order flipped each time.

Measured against `fjall_tmp`, a durable store — which is the honest arm for a capture tax. The in-memory engine was NOT usable for this until now: `SlatedbSync` awaited `WriteHandle::await_durable` on every `put`, and durability waits for the next WAL flush, whose slatedb default is **100 ms** — measured 101 ms per put, flat, independent of store size (300 puts = 30.3 s), which is what made `cargo bench … write-changelog` look like a hang. The in-memory engine now skips the wait (the object store dies with the process: there is nothing to recover), and the same loop runs in 5 ms (**~17 µs/put**, 6,000x).

## Context: versus a network KV service (Redis, public data)

Public redis-benchmark data (official docs, same-AZ r7g/c6i measurements): a GET/SET is **~100-300 µs p50** (loopback or same-AZ TCP; single core ~145K ops/s, pipelined ~1.5-1.8M ops/s). The breakdown is consistent across published analyses: hash-table lookup ~50-100 ns, everything else — RESP parse/serialize, kernel syscalls, network round-trip — is ~97% of the operation. Value size scales the network side linearly (1 MB value → ~12 ms).

OKM is an **in-process library** — the same comparison class as the "in-process cache" numbers (31 ns hash-lookup + pointer), not the network-service class. Per-operation costs from the baseline above sit exactly where an in-process store should:

| operation | Redis (network, public data) | OKM (in-process, baseline) |
|---|---|---|
| point get | ~100-300 µs | 42 ns (put+get path) / ~130 ns with index fetch-back |
| point put | ~150-300 µs | 1.3 µs (semantic: primary + index entry + reduce fold) |
| raw batch commit | pipelined ~0.6 µs/op (16-deep) | ~41 ns/op |
| scan a prefix value's entries | N round trips (or SCAN iteration) | ~120 ns/row, one call |

Reading the table honestly:

- The 3-4 order-of-magnitude gap is the **network**, not server quality —
Redis's own hash lookup is 50-100 ns, the same class as OKM's map ops. Comparing Redis's *total* latency to OKM's *core* latency compares different segments of the stack.
- What OKM **loses** to Redis — nothing structural, because the
comparison unit is wrong. Redis is always "cache service + the application serving API on top"; Krystallizer-style services are exactly that app, so the honest unit is **OKM+service vs Redis+service**. The "multi-client / shared-state / TTL" list lives in the service layer either way: concurrent access is the service's connection plane (WS handlers, the same concurrency regardless of storage), shared state across instances is a deployment concern (OKM hosts on shared engines or sharded instances, ADR-0010 §5's bare/hosted forms are the vocabulary), and TTL/expiry is application logic Redis never implemented for you either. What the application gains modeling on OKM instead of Redis patterns: semantic writes (one put = primary + index + reduce, vs N round trips + client-side bookkeeping), schema'd bytes (no serialize/deserialize per hop), and ordered structures (prefix scans) without ZSET workarounds.
- Deployment topology: Redis's is fixed (network server, its
persistence, its eviction policy); OKM's is a free composition — in-process engine (this baseline), sharded bare hosts (one engine per shard, orchestrator-routed), hosted multi-tenant segments (one engine, `NestStorage` (with `#[ok_ns]`) executors), or a Redis-like network service (RemoteStore behind the service's connection plane — the WS-CHANNEL integration) — each form is a constructor call away, and the byte format is unchanged across all of them.
- Throughput: Redis single-core ~145K ops/s (I/O bound); OKM single
thread ~700K semantic puts/s (1.3 µs each). The honest statement: for in-process Booth storage (OKM's design point), the network service's latency floor is a cost you delete — and if a network surface is needed, wrapping a host in the service's connection plane rebuilds the Redis shape without the Redis patterns.

## The series log's write path (`okm-series`)

`cargo run -p okm-series --release --example series_tax` — 50,000 records into one part of 64 KiB blocks, one bucket, three shapes of body (256 distinct bodies for the first two, one per record for the third). Bytes are deterministic; times are single-run figures, and re-running them on a loaded machine moves them by up to a factor of two (the same shape measured 872, 1,083, 1,494 and 1,826 ns/record across four runs of the same binary). Read the ORDER of the columns, not the digits. Each append now also reads the log's clock, because the caller cannot supply a time (ADR-0046 §2).

| workload | shape | bytes | B/rec | x smaller than raw | write ns/rec | read M rec/s |
| --- | --- | --- | --- | --- | --- | --- |
| repetitive text | no compression, dictionary on | 1,419,466 | 28.4 | 3.3x | 347 | 9.3 |
| repetitive text | no compression, dictionary off | 4,984,033 | 99.7 | 0.9x | 862 | 8.8 |
| repetitive text | zstd 1, dictionary on | 64,517 | 1.3 | 73x | 357 | 15.6 |
| repetitive text | zstd 1, dictionary off | 249,694 | 5.0 | 18.9x | 812 | 15.2 |
| repetitive text | zstd 3, dictionary on | 58,437 | 1.2 | 81x | 348 | 17.3 |
| identity heavy | no compression, dictionary on | 1,302,483 | 26.0 | 1.4x | 353 | 8.8 |
| identity heavy | no compression, dictionary off | 2,062,171 | 41.2 | 0.9x | 386 | 8.5 |
| identity heavy | zstd 1, dictionary on | 29,136 | 0.6 | 62x | 348 | 7.2 |
| identity heavy | zstd 1, dictionary off | 104,812 | 2.1 | 17.3x | 363 | 7.3 |
| identity heavy | zstd 3, dictionary on | 29,094 | 0.6 | 62x | 318 | 10.2 |
| unique id per record | no compression, dictionary on | 3,340,331 | 66.8 | 1.1x | 857 | 8.1 |
| unique id per record | no compression, dictionary off | 4,090,999 | 81.8 | 0.9x | 894 | 5.6 |
| unique id per record | zstd 1, dictionary on | 251,179 | 5.0 | 15.3x | 872 | 7.4 |
| unique id per record | zstd 1, dictionary off | 259,980 | 5.2 | 14.8x | 683 | 6.3 |
| unique id per record | zstd 3, dictionary on | 250,453 | 5.0 | 15.3x | 859 | 5.6 |

Block size, same 50,000 unique-id records, zstd 1, dictionary on:

| block | write ns/record | blocks on disk | bytes |
| --- | --- | --- | --- |
| 16 KiB | 2,267 | 235 | 276,179 |
| 64 KiB | 942 | 59 | 251,179 |
| 256 KiB | 556 | 15 | 245,302 |

How to read it:

- **Compression is free at 64 KiB blocks, and that is why it is on by default.** A block
is compressed once per ~1,000 records, so the codec's cost sits inside the run-to-run noise; on the two shapes that compress well the compressed path is even faster than the uncompressed one, because the write syscall carries 20–70x fewer bytes.
- **Block size is worth more than compression level.** The per-block work (compress,
write, fsync, index row) dominates the per-record work: 16 KiB blocks cost 2.3 µs per record and 256 KiB blocks cost 0.56 µs. Level 3 buys 9% of the bytes on highly repetitive data and nothing measurable elsewhere.
- **The index is not fsynced per block, deliberately** — it is derived data and adoption
rebuilds it. Dropping that second sync took the write path from 1,345 to 882 ns/record at 64 KiB blocks.
- **The dictionary and the codec are not interchangeable.** On closed-set values interning
removes repetition before the codec sees it: 4x fewer bytes on top of compression, and no write-time cost (872 against 683 ns/record is the counter-case). With one unique id per record it buys 3% of the bytes for ~15% of the write time — that is the shape `Config::dict = None` is for.
- **Reads are 5–17 M records/s**, one block decompressed at a time and nothing cached
between calls; the spread tracks how much work each block's decompression is, not how many records it holds.
- Single-threaded, XFS on NVMe (`/tmp` here is not tmpfs, so the fsync per block is real),
no concurrent readers, 59 blocks per run.

## One million log records: okm-series against Parquet

`cargo run -p okm-series --release --example log_vs_parquet` — the same million records written twice, once into a log and once into a Parquet file (arrow 60, ZSTD level 1, dictionary encoding on, the defaults on both sides). The record is a realistic log line: level, service, host, a message with an id and a latency in it, a 32-hex trace id, a latency, a status, a tenant. Two of the eight fields are unique per record and three are closed sets of 5/8/16 values.

The test prints a baseline first — 195 ns/record to generate the record, 302 ns with the `Body` built — so neither side is charged for the harness's own arithmetic.

| writer | bytes | B/record | MB/s | write ns/record |
|---|---|---|---|---|
| okm-series, zstd 1, dictionary | 56,087,068 | 56.1 | 28.4 | 1,881 |
| okm-series, zstd 1, no dictionary | 60,123,961 | 60.1 | 33.7 | 1,703 |
| okm-series, raw (no codec, no dictionary) | 165,774,882 | 165.8 | 66.6 | 2,374 |
| parquet, 65,536-row groups | 44,819,259 | 44.8 | 65.8 | 650 |
| parquet, 4,096-row groups | 48,393,042 | 48.4 | 68.3 | 676 |

| reader | full scan | one record |
|---|---|---|
| okm-series | 2.64 M records/s | 52 µs (`read(offset, 1)`) |
| parquet, 65,536-row groups | 9.84 M records/s | 6,618 µs |
| parquet, 4,096-row groups | 8.39 M records/s | 887 µs |

How to read it:

- **Parquet is 20% smaller and ~3x faster to write.** Columnar encoding plus dictionary
encoding per column is simply a better answer for bytes than interleaved records, and the writer batches a row group at a time instead of compressing every 64 KiB.
- **The log is the only one of the two that can fetch one record by address.** 52 µs
against 887 µs is not a tuning difference: Parquet has no way to reach row *n* without decoding the columns of its row group, so a 4,096-row group is the *cheapest* shape for this and a 65,536-row group costs 6.3 ms. The log seeks by offset, decompresses one block and stops.
- **The full-scan numbers are not like for like.** The Parquet scan hands back Arrow
arrays; the log materialises every record as a `Body` with eight values and five owned strings. A caller that only wants one column should be reading Parquet.
- **A point read is one decompression with an open around it.** The example measures the
pieces separately, and they add up to the number above:

| piece, per call | µs |
|---|---|
| `read_from(one offset)` — one 64 KiB block decompressed and scanned | 43.2 |
| directory scan, one header read per part, sort (`parts_by_offset`) | ~8 |
| `PartReader::open` — header, footer, dictionary, 70 KB index | 11.3, **paid once per part now** |
| `File::open` | 0.6 |

  So block size is the knob: 64 KiB blocks mean a point read decompresses 64 KiB, and 256 KiB blocks would cut the write cost and multiply this one. The index is *not* re-parsed twice any more: ordering the parts used to open each one and read its index, which cost 5 µs of the 68 (the header answers the same question for 0.6 µs) — small, because the index is read once and sliced rather than row by row. `Log` now caches the parsed reader per part, keyed by the file's length, which is sound because a part is append-only and can only grow (a rename at seal is a new path, so the sealed part arrives as a fresh key). That took the same call from 62 µs to **51.5 µs** and `parts()` from 18.4 to 8.0; the decompression is what is left, and that one is a format question.
- **The dictionary barely pays at this shape, and after the fix below it no longer
costs.** 7% of the bytes for 8% of the write time: two of eight fields are unique per record, so the tiers keep them inline and the dictionary only removes 29 distinct strings. It is the closed-set shape that pays, as the table in the section above shows.

### Two defects this test found

Both were invisible at 50,000 records and both were fixed in the run that produced the numbers above.

1. **The part index was read one row per `read` syscall.** An unbuffered `File` costs
~200 ns per call whatever the size, and a million-record part has 2,214 blocks, so every point read paid 429 µs of syscalls before touching a record. Reading the whole index once and slicing it took `read(offset, 1)` from 472 µs to 67 µs (and `parts()` from 429 µs to 23 µs). Ordering the parts no longer opens them at all — the header carries the first offset — which put the same call at 62 µs in the 2026-10-31 run.
2. **The dictionary's frequency table was keyed by an owned `String`.** Every string that
was not already interned allocated a copy just to count it, so a field that is unique per record — a trace id — filled the table with strings that could never reach the second occurrence the tiers demand. On this shape that was two million live `String`s and 1,077 ns per record (2,859 → 1,862 after keying the table by the string's 64-bit hash, with the table capped at 2^20 tracked strings). A hash collision can only promote a string that occurred once; it cannot resolve to the wrong text, because the block and the `promoted` map are keyed by the string.

## Not yet benched

- fjall / slatedb engine paths (feature benches)
- remote round trip (framed put through okm-wire + NestStorage pump)
— blocked on the WS/transport integration landing
- reduce fold at large group cardinality (current table: single group)

## Where a query's time goes

A 1 000-entry indexed query with fetch-back costs 943.8 µs on fjall with a sealed memtable: the engine's index read is 157.7 ns per entry (16.7 %), the fetch-back point read 758.7 ns per entry (80.4 %), materialisation 20 ns (2.1 %). The search itself — one descent through the block index — is 2.76 µs, 0.3 % of the query. Full table, corpus and attribution: `query-cost-attribution.md`; harness `okm-core/benches/query_cost.rs`.
