# ADR-0084: The store keeps one read handle, and every write drops it

**Status**: Decided 2026-12-05, no code yet — the work is the PLAN item this record creates. Numbers
from `docs/internals/benchmarks.md`, "Where redb's two numbers come from" (100 000 rows, one
machine).

`VirtualStorage::get(&self, key)` has nowhere to put a read view, so every call constructs whatever
its engine needs to answer once. For fjall that is nothing to construct — `Keyspace::get` is
`tree.get(key, SeqNo::MAX)`, a bloom probe and a descent, 0.48 µs end to end. For redb it is a
transaction and a table handle around a lookup: 363 ns `begin_read` + 397 ns `open_table` + 297 ns
`get`. The engine is the fastest of the three at the lookup and the adapter sells it at 1.16 µs.

## Context

**What the 0.76 µs is.** redb's read side is a `ReadTransaction` — a snapshot pinned by an
`Arc<TransactionGuard>` — plus a `ReadOnlyTable` resolved from the master table by name. Neither can
be built once per process: a transaction that never ends means reads never see a commit, which is the
read-your-writes contract every `put` is followed by. So the ceremony is genuine *per call* cost
under the current shape, and the 363 + 397 ns are paid by every point read: a key lookup in a loop,
a `parts::<(Row,)>` handler fetching one row, the row-per-key page paying one `get` per row.

**Why caching the transaction alone is not the fix.** It buys 363 ns and leaves 397: 0.80 µs, still
behind fjall's 0.48. The interesting fact is one level down — `ReadOnlyTable` stores its own
`Arc<TransactionGuard>` beside the resolved `Btree` and carries **no lifetime parameter**
(`redb-4.2.0/src/table.rs:857`). The table handle is therefore an owning value: it can outlive the
call that opened it, and it is exactly the thing worth keeping.

## Decision

**`RedbStore` keeps one `ReadOnlyTable<&'static [u8], &'static [u8]>` behind a lock, and every write
empties the slot.**

One slot, not a map: ADR-0081 puts one physical table per store, so a table handle is the store's
whole read side. It is opened lazily on the first read and handed back to the caller's closure under
the lock (the lock is not held across the caller's work — the handle answers one `get` and returns).
Any write — `put`, `del`, `commit_batch` — takes the slot and drops it **before** it starts, so no
commit can land under a handle that predates it; a write that then fails leaves the slot empty, which
costs the next read 0.76 µs and nothing else.

The point read becomes 297 ns of lookup plus the copy: **~0.33 µs**, ahead of bare fjall's 0.48 and
a third of today's 1.16. What changes is the engine comparison, not the model: redb stops looking
like the slow engine on point reads and starts looking like the fastest one.

## Rejected

**Caching the `ReadTransaction` and re-opening the table per call.** 363 ns saved, 397 ns left, and
`ReadOnlyTable` already owns the guard — caching the transaction separately would be two caches with
one owner between them.

**A read view on the `VirtualStorage` contract.** It would move the decision onto every caller and
every engine for a saving only this adapter has, and `Collection::get(&self, key)` would still open
one view per call — the API that would have to change is the *user's*, not the engine's.

**Lazy invalidation, a TTL, or a generation counter checked on read.** A stale window is precisely
the read-your-writes bug; there is no correct TTL, and a generation check per read costs about what
the transaction costs.

**A transaction that lives for the process.** Reads would stop seeing writes entirely, and the pinned
snapshot would block page reclamation for the life of the process — the file would grow without
bound.

## Consequences

The worst case is today's case: a read after every write pays 0.76 µs, exactly as it does now. The
common case — many reads per write — pays it once. While the handle is held it pins the pages it
touched, and its lifetime is "since the last write", i.e. no longer than a scan's.

The store must stay `Send + Sync`: the slot sits behind a `Mutex` or `RwLock`, so a read pays one
lock acquisition (~15–20 ns). If `ReadOnlyTable` proves not to be `Sync`, that lock is what makes the
composition legal rather than a workaround.

Scans are untouched. A scan already amortizes one transaction over its whole walk, and `RedbScan`
needs its own seekable range and transaction — the cached handle answers point reads, and giving the
scan path a second purpose is a separate question with its own lifecycle.

Nothing user-visible changes: same answers, same signatures, and every other engine implements
nothing. This is an adapter detail that happens to be worth 3.5x on one of the two engine arms the
comparison measures.