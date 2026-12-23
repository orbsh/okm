# 093 — fjall keyspaces partition index and filter blocks at every level

**Status:** Accepted (2026-12-23) — landed in `okm-core/src/engine/fjall_backend.rs`

## Context

A 118 MB fjall store (skiff, single keyspace, 5 535 live keys / 0.9 MB of payload) took ~0.37 ms
per present-key point read on average while a missing-key read cost 0.6 µs. Per-key timing on 426
present keys gave p50 = 4 µs, p90 = 900 µs, max = 2.6 ms — a fast majority and a slow tail, not a
uniform cost. `strace` on that loop showed the cause: 192 of the 426 gets issued one 6 306 064-byte
`pread64` at the same offset (a block whose header says `type=Index`, `data_len=6 306 031`), the
index block of a 65.7 MB table; one get read the 44.2 MB table's 15 079 957-byte index block. 426
gets read 1.27 GB in total. After `major_compact` the same keys cost 2.2 µs (one table, 5 533
entries, 348 KB).

The store held ~243 000 entries (5 535 live, the rest tombstones and old versions left by the
migration import, the History-table purge and repeated face rebuilds); the tables also carried
thousand-byte URL keys from the retired History table, which is why the index blocks reach
megabytes. But the size alone is not the defect — a sorted table with a block index is supposed to
answer a point read in O(log blocks). The defect is which block it reads, and who keeps it:

- lsm-tree 3.1.10 defaults: `index_block_pinning_policy [true, true, false]` pins the index block
  only for L0/L1; `index_block_partitioning_policy [false, false, false, true]` partitions only from
  L3. L2 is the one level that is neither pinned nor partitioned, so its tables use the volatile
  full block index: every lookup re-reads the whole index block through the block cache, and on a
  miss that is one `pread` plus checksum of the entire multi-megabyte block.
- `filter_block_pinning_policy [true, false]` and `filter_block_partitioning_policy
  [false, false, false, true]` have the same shape: an unpinned, unpartitioned filter block at L1/L2
  grows with key count (~1.25 B/key at 10 bits) and fails the same way once a table is large.
- fjall's `CreateOptions::default()` copies those four policies verbatim; its own keyspace
  defaults are the ones okm's `FjallStore::open` / `from_db` called.

Partitioned tables instead keep a top-level index (the TLI) in memory and store the index as ~4 KiB
partitions; a lookup seeks the TLI, loads one partition block and one data block. That cost does not
grow with table size or key length.

## Decision

`fjall_backend::keyspace_create_options()` is the single set of keyspace options okm uses when it
creates a keyspace, and it partitions both index and filter blocks at every level:

```rust
KeyspaceCreateOptions::default()
    .index_block_partitioning_policy(PartitioningPolicy::all(true))
    .filter_block_partitioning_policy(PartitioningPolicy::all(true))
```

Everything else stays at fjall's defaults (4 KiB data blocks, restart interval [10, 16], bloom
[FPR 1e-4, 10 bits/key], hash ratio 0, compression [None, None, Lz4], Leveled with ratio 10 and
64 MiB table target, 64 MiB memtable). The pinning policies stay as they are — with partitioning
the TLI is loaded once at table open, so pinning an unpartitioned index no longer arises.

fjall bakes create options into the keyspace at creation time (it stores them in the meta keyspace
and reads them back in `CreateOptions::from_kvs`; `Database::keyspace` ignores the options argument
when the keyspace already exists). So the policy only reaches a keyspace created after this change:
an existing store of a consumer has to copy its rows into a fresh keyspace. Nothing else about the
layout changes — same encoding, same keys, same tables. The options function stays crate-private;
maintenance that needs a keyspace handle is exposed as `FjallStore::major_compact()`, so fjall's
`KeyspaceCreateOptions` never reaches okm's public surface.

## Why fjall's default is not `all(true)`

Pinning and partitioning answer the same question ("how does a lookup get the block that maps a key
to a data block without loading too much") at different table sizes, and shallow tables are pinned:
their index block is small and lives in RAM for the table's lifetime, so partitioning them adds a
TLI allocation, an extra indirection and partition metadata for no saving. Deep tables cannot be
pinned affordably once they hold many blocks, so partitioning is what bounds their lookup — hence
"pin L0/L1, partition L3+". The two policies are meant to cover the levels between them; they
misalign at L2 because the pinning array has three entries (`[true, true, false]`) and the
partitioning array reaches its first `true` at index 3 (`[false, false, false, true]`), leaving
`get(2)` false on both sides. For a keyspace created by okm the cost of partitioning L0–L2 as well
is negligible (a small table's partition is one block), so we set it everywhere rather than track
this gap. Pinning a large L2 index block in RAM instead would make memory grow with data size per
table and is not a fix.

## Other engines

- **redb** (`redb_backend.rs`): no equivalent knob or failure mode. A COW B-tree has no separate
  per-table index block: every node (internal pages included) is bounded by the page size (4 KiB
  default), so a lookup is a descent through `depth` small pages served by the byte-bounded page
  cache (1 GiB cap by default in redb 5.0.1). There is no multi-megabyte block to pin or partition.
  `RedbStore::open` keeps `Database::create(path)` defaults; nothing to change.
- **EphemeralStore**: no on-disk blocks.
- **slatedb**: test fixture only (ADR-0073), not a deployment engine.
