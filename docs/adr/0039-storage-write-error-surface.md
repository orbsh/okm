# ADR-0039: the storage trait's write verbs return `Result`

Status: Accepted (2026-10-24). Follow-up to ADR-0037 — that one gave the write
verbs an error channel and named the two surfaces it left closed; this one opens
the storage trait. The codec's decode half stays closed on purpose (ADR-0040).

## Context

ADR-0037 made every write verb fallible and recorded what it deliberately did
not touch: the raw per-op storage methods (`VirtualStorage::put` / `del`), left
as "the store is not what it claims" failures pending a different subject
(integrity reporting, storage trait).

The storage trait is the last place a caller's `Result` dead-ends if it stays
closed. `get` and every scan answer `Result` (ADR-0038, "a failed read is not an
absent row"), so a backend has a place to put a read refusal; while `put` and
`del` return `()`, the same backend has nowhere to put a write refusal — and the
engines prove it: write errors answered with panics and `expect`s inside the
backends, and the two senders (`nest`'s `RemoteStore`, `WireClient`) dropped a
write on a closed channel or a dead connection without a word.

The failure modes those sites hide are exactly the ones a caller CAN act on:

- the store refused the commit (I/O, a fenced writer, a full quota, a store
  closed for writes);
- the transport is gone, so this frame will never leave.

Neither is "the store is not what it claims". A corrupt payload is that; a
refused write is a store saying no, and the writer is the party that must hear it.

## Decision

1. **`VirtualStorage::put` / `del` and their async twins return
   `crate::error::Result<()>`.** `Err` is `Error::Engine(text)` carrying the
   backend's own message. `Ok(())` from `put` means the store has the bytes (not
   just that the call was accepted); `Ok(())` from `del` also covers "there was
   nothing to delete" — absence is not a failure, the same rule `get` follows for
   `Ok(None)`.
2. **Every in-crate backend maps its native error**, no `expect` left on the
   write path: `redb` reuses its `eng` mapper (begin_write / open_table / insert /
   remove / commit), `fjall` maps `insert` / `remove`, `slatedb`'s async impl
   awaits the durable handle so `Ok` means the WAL boundary was crossed — the
   same rule its `commit_batch` override follows. `EphemeralStore` is infallible
   by construction and answers the same type.
3. **The sync slatedb path is one round trip.** `Cmd::Put` / `Cmd::Del` carry a
   reply channel, so `put_sync` / `del_sync` answer the engine's verdict instead
   of posting into the void; the driver thread awaits durability and answers,
   rather than panicking on the driver thread where no caller could see it.
   Channel order already guarantees a later read observes the write, so the price
   is one `recv`, not a scheduling change.
4. **`RemoteStore`'s write verbs round-trip.** `put`, `del` and `commit_batch`
   each send one frame and wait for its answer (`round_trip`): a closed executor
   channel means the nest went away and the frame is lost, reported as `Err`
   rather than unwrapped.
5. **`WireClient` waits for the receiver's answer, not just its own post.** EVERY
   frame — query and write alike — enqueues exactly one waiter and consumes one
   response; a write's answer is the empty ack, a refusal is a `fault` that
   `ask` turns into `Err`. A dead connection or a refused `post` is `Err` too.
   Fire-and-forget could report only the client's own half while the case that
   matters stayed invisible: the host took the frame and could not commit it.
6. **`BatchStore` stays infallible** (`Ok(())`): buffering an op into a `Batch`
   cannot fail; `commit_batch` is where the engine answers.
7. **The async face's write verbs answer the same `Result`**
   (`VirtualStorageAsync` in okm-async), matching the sync trait.

## Alternatives rejected

- **Keep `()` plus a panic in the backend** (the state before). A server that
  writes through `put` dies where the same store error through a collection verb
  is a value — ADR-0037's own argument, one layer down. The layer boundary does
  not change who can act on the error.
- **A deferred error slot the next `get` reports.** The write that failed would
  surface as another operation's error, attributed to the wrong caller; an
  embedding that writes and never reads again would never learn, and a batch
  would report one error for N ops with no way to say which.
- **`put` kept, plus a `try_put`.** Two verbs for one operation invites the
  silent path — the same shape ADR-0037 rejected as "half-Result".
- **Make the host-injected `Engine` trait in `bindings/` carry `okm_core::Error`.**
  That trait is an FFI contract that deliberately carries no okm types ("bytes in,
  bytes out", rev-independent): the host may hold a different okm build, so its
  failure type is not ours to name. It answers `Result<_, String>` instead, and
  the box that adapts it maps the string into `Error::Engine`.

## Consequences

- The write path of every backend can refuse in type: the native engines'
  `map_err` lines, the slatedb driver's reply arms, `nest`'s write verbs and
  `commit_batch`, and the two wire senders.
- Sync slatedb writes wait for durability and for the driver's answer. That is
  a latency change on the sync path — the correctness it buys is that `Ok` means
  committed, which the other sync engines (redb commit, fjall insert) already
  meant.
- `bindings/*` are NOT workspace members, so no workspace check or test sees them.
  The host-injected seam is `Result<_, String>`: okm's error type must not cross
  that boundary, a plain string can. The bindings' own bodies carry zero
  `unwrap`/`expect`; the three separate workspaces do not inherit the root gate,
  and whether to give them their own `[lints]` is an open decision.
- **`Error` is `#[non_exhaustive]`.** This ADR and ADR-0038 were each a new arm of
  the same enum, so the next one must be additive by construction: a new variant
  has to be a compile-time no-op for everyone downstream. Matching `Error` from
  another crate costs one `_ =>` arm, which is the price of being able to answer
  a new failure at all.
- **The read arms answer too**: the slatedb driver's `Get`, `ScanRange`, `ScanSuffix`,
  `ScanOpen`, `ScanNext` and `ScanClose` answer over the channel (`SlatedbSync::request`
  returns `crate::error::Result`, and `ScanNext` carries the fault on the item, per
  ADR-0038, because a scan that has already been opened cannot answer for a read that fails
  later), and redb's `scan_range_iter` reports a failed `begin_read`/`range` the same way —
  the item carries the fault. What remains in the engine layer is construction and
  invariants only: `SlatedbSync::open_mem`'s runtime/thread spawn (a path that runs once),
  `nest`'s executor invariants (exec_rx lock, serve twice, engine lock, begin present), and
  the test engines' open helpers — all registered in ADR-0040.
- **A refused write comes back as `Err`, and tests lock it**:
  `write_refusal_test::a_refused_write_comes_back_as_the_engines_text` drives a
  store that refuses through `Collection::put` and asserts the engine's own text,
  and `wire_client_test::a_write_on_a_dead_connection_answers_err` /
  `a_write_whose_post_fails_answers_err` cover the sender's half. Still NOT
  covered: fault injection into the native engines themselves (forcing redb /
  fjall / slatedb to refuse means corrupting a live store; their mapping is one
  `map_err` line with no branch to get wrong), and the nest's "executor gone" arm,
  which cannot fire while any sender is alive — it stays a defensive arm.
- **The default `commit_batch` is not atomic under a refusal.** It replays ops
  through `put`/`del`, so an engine that refuses op N leaves ops 1..N applied —
  only engines with a native batch (fjall, redb, slatedb) commit all-or-nothing.
  `a_replayed_batch_leaves_the_ops_before_the_refusal` locks that boundary. It is
  also why ADR-0037's "a refused write writes nothing" holds for *validation*
  refusals (they run before any op enters the batch) but not for engine refusals.
- **A write answers, so an engine panic in one is visible too.** The nest pump
  wraps each frame in `catch_unwind`; every well-formed frame answers exactly once
  (a write's answer is the empty ack, a refusal is a `fault`), both senders wait
  for it, and the pump turns a caught panic into a fault instead of leaving its
  caller parked. The cost is the fire-and-forget write shape: a write is a round
  trip.
- Downstream migration is mechanical and is the reason this ships as one API
  break: `?` where the caller already returns a result, `.unwrap()` in tests
  (ADR-0037's migration rule).
