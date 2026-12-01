# ADR-0028: In-browser VirtualStorage — the async wire client; the sync localStorage engine is withdrawn

> **Languages:** [English](0028-in-browser-virtualstorage.md) (primary) · [中文](0028-in-browser-virtualstorage.zh-CN.md)

**Status:** Split. The wire-client half is implemented: `WireClient` + `WireTransport` in `okm-async`, the async face ADR-0059 moved out of core. The sync browser engine (`LocalStorageStore`, the `localstorage` feature, `web-sys` in okm-core) is WITHDRAWN — `## Withdrawn` below states what it was, what killed it, and what would legitimately replace it.

## Context

mudra R3 (mudra `PLAN.md` §11) puts two storage roles inside the browser:

1. **panel-local UI state** (tree expansion, sort preference, drafts) — a
   few dozen bytes, best effort, defaults win when absent. The typed layer
   (`Collection`/`Graph`) binds the SYNC `VirtualStorage`, and no browser
   store with durability is synchronous: localStorage's API is sync
   (`getItem`/`setItem`/`removeItem`) but holds strings only; IndexedDB is
   async by birth and structurally does not fit the sync trait. The panel
   holds `web_sys::Storage` directly (~30 lines, base64 crossing) — a cache
   of two blobs is not a reason to implement a full engine.
2. **remote business data** — the panel hand-rolled a RemoteStore-over-WS
   (mudra `crates/mudra-panel/src/remote.rs`): one WS message = one
   `okm-wire` frame, frames paired FIFO with responses. The receiver
   answers every well-formed frame exactly once — a write's answer is the
   empty ack, a refusal a `fault` (ADR-0021) — and the shared client pairs
   EVERY frame, writes included: waiting for the ack is what makes a
   refused commit an `Err` instead of a lost write that looked successful
   (ADR-0039). That hand-rolled panel client is retired; it was the FIRST
   production consumer of the aligned async surface (ADR-0027); R3 asks:
   lift the pattern into okm as a shared wire client.

The trait split is forced, not chosen: `RemoteStore` (sync, ADR-0010) blocks
on `mpsc::recv()` — inside a browser (no runtime to block on; re-entrant
`block_on` panics even natively, see the async module header) a sync WS
sender is structurally impossible. So the browser's remote path speaks the
ASYNC trait, and its local path is not an engine at all.

## Decision

1. **`WireClient<T: WireTransport>`, okm-async, implements `VirtualStorageAsync`**
   (ADR-0059 moved the async face out of core; the trait and the sender ship together)
   — the generic form of the panel's RemoteStore:
   - transport INJECTED (`fn post(bytes) -> Result`), no platform import: the
     client never learns whether it rides a WS message, a UDS datagram, or an
     in-process pump. The receiver-side intake is already transport-free
     (`NestStorage::apply`); this makes the sender side symmetric.
   - the caller pumps inbound responses via `deliver(bytes)`; the client
     answers WAITERS IN FIFO ORDER — legal because the receiver applies a
     connection's frames sequentially (order = send order). EVERY frame
     enqueues exactly one waiter, writes included: a write waits for its
     empty ack, and a host refusal arrives as a `fault` the client turns
     into `Err` (ADR-0021, ADR-0039) — a refused commit must not look like
     a successful one.
   - waiters are a hand-rolled std-only oneshot cell (waker registration),
     no tokio dependency — the crate must stay wasm-buildable under this
     feature alone.
   - transport failure surfaces as explicit `Err` to outstanding waiters
     (no silent park) — the mudra panel's disconnect rule, generalized.
2. **`VirtualStorageAsync` lives in `okm-async/src/storage.rs`** — the
   aligned surface is the engine contract (ADR-0027), not a slatedb
   property, and the async face is a crate (ADR-0059). The trait is
   feature-free (AFIT, `#[allow(async_fn_in_trait)]` rationale rides with it).
3. **Typed layer unchanged** — `Collection`/`Graph` still bind sync
   `VirtualStorage`; browser-local UI state is held directly by the panel,
   remote access speaks `WireClient` over raw bytes. Type semantics stay
   node-side (the same boundary ADR-0010 drew for remote backends).

## Alternatives considered

- **IndexedDB backend** — rejected: async origin cannot satisfy the sync
  typed layer, and for the async wire client it would only add a second
  shape with no consumer.
- **Sync `VirtualStorage` over WS via `block_on`** — rejected as structurally
  impossible (Context); the wasm main thread parks forever.
- **Ship the panel's RemoteStore as-is instead of a generic client** —
  rejected: the FIFO pairing, explicit-Err teardown, and the write-frame
  ack discipline are wire-CONTRACT facts discovered by the first consumer;
  keeping them in mudra means the next wasm consumer re-implements (and
  re-discovers) them. R3 already ruled the landing: okm, with its test
  discipline.
- **A client handshake / version header on the wire** — rejected: frames
  carry no semantics, layout versioning is the sender's in-process concern
  (existing reuse-contract decision; do not re-propose).

## Boundaries

- Browser-local state is UI state ONLY, held directly by the panel.
  Business writes keep their single control point: shape-preserving
  mutations go through the owning node's surface (mudra: the 8899 verbs),
  never a direct client write.
- FIFO pairing is per CONNECTION with a sequential-apply receiver; multiple
  concurrent connections need one `WireClient` each.
- `scan_range_iter` on `WireClient` is a buffered page walk: one
  `OP_SCAN_STREAM` page per round trip, values riding the chunk (no N+1),
  the sender-owned cursor re-sent as the next page's exclusive begin
  (ADR-0021). The async trait hands back the sync `ScanIter`, so the pages
  are materialized — laziness across the await boundary is structurally
  out until the wire surface grows an async iterator.

## Consumer

mudra R3: the panel's `remote.rs` migrates to `WireClient` (its hand-rolled
pairing becomes the crate's test baseline — ported to okm as the native
in-memory-transport suite); panel local state (`filters`/`collapsed`/
`sortNew`) is held directly over `web_sys::Storage`. Gated by the mudra
offline criterion: `cargo check --target wasm32-unknown-unknown` green.

## Withdrawn: the sync browser engine

**What it was.** `LocalStorageStore` implemented the full sync
`VirtualStorage` over `web_sys::Storage` behind okm-core's `localstorage`
feature: `put`/`get`/`del` as `setItem`/`getItem`/`removeItem` with a base64
crossing (ADR-0018's string-only-host exception), `scan_range` as a full
key enumeration decoded and SORTED IN RUST (JS string order is UTF-16 unit
order, not UTF-8 byte order), `commit_batch` as the trait's default replay
(no engine-level atomicity — UI state tolerates partial writes).

**The facts that killed it.** Its only consumer stored two keys of UI
state — `filters` and `collapsed`, a few dozen bytes, best effort — and a
full engine (scan over every key on the origin, batch, remote handle) is
the wrong tool for a cache of two blobs; the panel holds `web_sys::Storage`
directly with the same byte shape. And core's dependency closure is a
checked boundary: ADR-0059 removed tokio and slatedb from it and added a CI
check, because a store library that carries an async runtime and an object
store is a store library every consumer pays for. `web-sys` was the same
impurity one layer over — and unlike the local engines, this backend could
not be exercised by a single test in this repository: its only target is
`wasm32`, and the one testable piece was the base64 crossing. The sync
trait itself is the structural wall: IndexedDB is async by birth, and no
browser store with durability satisfies the sync contract.

**What stands.** The other half of this ADR is untouched: `WireClient` +
`WireTransport` are the async surface a browser uses for everything that
is not local, and the panel's remote path still goes through them.

**What would replace it, and at which layer.** A browser-local *engine* is
still a reasonable thing to want — an app whose whole dataset lives in the
page. That engine cannot be a `VirtualStorage` (core is sync, and no
browser store with durability is), so it belongs in `okm-async`, beside
`SlatedbStore`, as an implementation of `VirtualStorageAsync`. SurrealKV is
the obvious candidate on paper (synchronous point reads and iteration,
asynchronous commit pipeline, Apache-2.0, `wasm32` build in CI) and is what
to evaluate when such a consumer appears, with the constraints its own
README states: a `Tree` mounts in a **dedicated Web Worker** over OPFS, one
worker owns a database at a time, and the wasm target is Tier 2 (built, not
natively tested). Its link cost, its Tokio-runtime requirement and the rest
of the measurement are in ADR-0064, which defers it. A UI-state cache is
not a reason to put an LSM engine in a panel.
