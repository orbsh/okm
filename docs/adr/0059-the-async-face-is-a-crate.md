# ADR-0059: The async face is a crate, so not depending on it means it is not there

**Status**: Accepted and landed (2026-11-10) — `okm-async` exists, core carries no `slatedb`, no `test-engines` and no `tokio` in its contract, and `ScanIter::External` is what the sync adapter hands back.
**Date**: 2026-11-10
**Chinese**: [0059-the-async-face-is-a-crate.zh-CN.md](0059-the-async-face-is-a-crate.zh-CN.md)
**Depends on**: ADR-0020 (a scan is lazy), ADR-0027 (the surface audit), ADR-0028 (the wire sender is a client, not a storage)
**Related**: ADR-0010 (the remote backend carries bytes)

## Context

Core's storage contract is synchronous and has been all along: `VirtualStorage` (`okm-core/src/engine/storage.rs`) is `put` / `get` / `del` / `scan_suffix` / `scan_range` / `commit_batch`, no `async fn` anywhere. The asynchronous surface is a separate, small thing: `VirtualStorageAsync` in `okm-async`, a six-method mirror with **exactly two implementors** — `SlatedbStore` (an engine whose API is async) and `WireClient<T>` (a sender over a transport that answers in futures). `SlatedbSync` (`okm-async/src/slatedb_backend.rs`) drives the async engine back down to the sync contract: it holds one `mpsc::Sender<Cmd>` and a thread runs `drive(rt, db, rx, durable)` with a tokio runtime inside it, one reply per call.

The async face exists for two reasons and costs two different things, only one of which is visible in the source:

- **Runtime.** `tokio` enters the tree through exactly one feature: `okm-async`'s `slatedb = ["dep:slatedb", "dep:tokio"]`. `WireClient` needs no runtime at all — `wire_client.rs` is hand-written `Future` / `Waker` / `Poll` over `std::future`, no tokio.
- **Boundary.** A feature flag is not a boundary: cargo unifies features across a build graph, so any crate that enables a core feature carrying tokio puts it into every user of core in that graph. While the async face lived in core behind `slatedb` and `test-engines = ["slatedb"]`, every `cargo test --workspace` carried tokio and slatedb whether or not the caller wanted them.

Census at the time of the decision (2026-11-10):

- `WireClient` has no consumer outside its own test (`okm-async/tests/wire_client_test.rs`). The live remote shape is mudra's `NestStorage<FjallStore>` receiving frames over WS, and aura applying `okm_wire::OpFrame`s to a sync store.
- `TestStore` is the matrix over the real backends, and it is split where the engines are: `okm_core::testing::TestStore` holds the arms core owns — the ephemeral engine (zero fs, the default), fjall temp-dir, redb temp-file — and `okm_async::TestStore` wraps that enum to add the one arm whose backend is async, slatedb in-memory (`SlatedbSync`).
- No crate in `~/world` names `SlatedbStore`, `SlatedbSync` or `WireClient`.

## Decision

**The async face ships as `okm-async`, and core does not carry it.** The crate holds:

    VirtualStorageAsync        the mirror, with its default methods and its async_fn_in_trait allow
    WireClient / WireTransport the async sender over an injected byte transport
    SlatedbStore / SlatedbSync / SlatedbIter, and the DB-opening helpers
    TestStore                  the engine matrix wrapper — the slatedb arm can only exist
                               where its backend lives

Dependencies point one way: `okm-async → okm-core` (for `Batch`, `ScanIter`, `Error`) plus `okm-wire`; nothing in core names it. Core keeps the whole sync contract — `VirtualStorage`, `Batch`, `ScanIter`, `SharedVirtualStorage`, `NestStorage` (the receiver) and `RemoteStore` (the sync sender over an mpsc transport, `nest.rs`), none of which is about async.

**Core gains one variant: `ScanIter::External(ExternalScan)`.** `ScanIter` is a closed enum whose arms are feature-gated (`Fjall`, `Redb`, `Remote`, `Buffered`, `Ephemeral`) and whose `Iterator` / `DoubleEndedIterator` implementations live in core. `ExternalScan` wraps a type-erased `Box<dyn DoubleEndedIterator<Item = Result<(Vec<u8>, Vec<u8>)>> + Send>` plus one pending-item slot, so an external engine still honors `seek`'s contract. The `Slatedb` arm lives with the crate, and the alternative — making the sync adapter buffer the whole range — deletes a guarantee, not an optimization: ADR-0020 makes a scan lazy so that abandoning it half way costs only the reads performed. A type-erased arm is engine-agnostic: it is the door any engine living outside core hands its iterator through, so the next crate that leaves does not need another core change.

**`test-engines` is not a feature**, and nothing points upward from core: the matrix over core's own engines ships with core (`testing::TestStore`), and the slatedb arm ships with the crate that hosts its backend. Crates whose tests want slatedb take a dev-dependency on `okm-async`; core does not — core's own unit tests cannot use it (a dev-dependency back into the package builds core twice; see Consequences). Core's dev-dependencies keep `tokio` for its own tests; that is a test-only edge, not part of the contract.

**The boundary is enforced by the build, not by memory.** CI asserts that `cargo tree -p okm-core` (normal edges) contains neither `tokio` nor `slatedb`, and that `slatedb` appears nowhere under `okm-core/src`.

## Why the split axis is async, not the backend

fjall and redb stay where they are, behind features, and that asymmetry is correct rather than an oversight. A crate per backend draws a boundary where nothing varies: `FjallStore` and `RedbStore` are one synchronous byte KV, interchangeable from the contract's side, differing in constants (memory vs file, iteration shape) and in one dependency edge. `slatedb` differs on an axis the type system can see: it implements a *second trait*, needs a runtime, and needs an adapter thread before the sync contract can drive it.

The unit of the split is the unit that varies. Here that is the contract — one synchronous byte KV with a lazy ordered scan — so the contract stays in `okm-core` and everything that speaks the other one goes to `okm-async`. The crate is also named for the axis rather than for a product: the next async engine joins it, and a future async sink or watcher has an obvious address.

The crate is the unit of **removal**, not the unit of the contract. slatedb is a supported engine today, and "we may not want it later" is answered by a directory: delete `okm-async`, drop the dev-dependency lines, and the optional `ScanIter::External` arm (engine-agnostic, harmless when unused). Nothing in core has to be untangled, because nothing in core was ever interleaved with it. That is the property this decision buys, and it is why the question "do we keep slatedb?" does not need answering now.

## Rejected

- **`okm-slatedb` — one crate per engine that leaves.** Same structure, wrong axis: a crate named after a product makes the *next* async backend choose between joining a crate named after a competitor and forking a third one. The asymmetry against fjall/redb is real; naming it after one engine hides it instead of stating it.
- **Keep everything in core behind features.** It fails exactly where removal is felt: the variant, the adapter, the feature and the tests interleave, taking slatedb out means surgery on `storage.rs`, `test_engine.rs`, `lib.rs`, `engine.rs` and the test matrix, and feature unification puts tokio into builds that never asked for it.
- **Leave `VirtualStorageAsync` in core and move only the engines and the client.** Cheaper by one file and worse: the two halves of one contract then live in two crates and mirror each other by convention, with nothing mechanical to check they still agree. The trait moves with its implementors.
- **Let the sync adapter buffer and skip `ScanIter::External`.** It removes the only change core has to take, at the price of the laziness ADR-0020 ruled: a `LIMIT 10` over a million-row range would materialize the range first. A dynamic-dispatch arm is the cheaper side of that trade.

## What this gives up

- **Adjacency.** The mirror and the trait it mirrors are not in one file; ADR-0027's "the two surfaces stay aligned" is a review rule instead of something the compiler and the reader see at once.
- **One flag moves down instead of disappearing.** `okm-async` needs an internal `slatedb` feature (default off): the mirror and `WireClient` bring no runtime, `SlatedbStore` brings tokio. Anyone wanting only the trait must not be handed the engine.
- **A vtable per item** for scans of engines outside core (`ScanIter::External`). Constant-factor, on a path already crossing a channel per call in the adapter.

## Consequences

Where the pieces live:

    okm-async/src/slatedb_backend.rs   SlatedbStore / SlatedbSync / SlatedbIter
    okm-async/src/wire_client.rs       WireClient / WireTransport
    okm-async/src/test_engine.rs       the slatedb arm of the matrix
    okm-async/tests/                   slatedb_eval, wire_client_test
    okm-core/src/engine/storage.rs     VirtualStorage stays; ScanIter carries External

Test fanout: `okm-lake`, `okm-query`, `bindings/okm-entry`, `bindings/okm-python` each take a dev-dependency on `okm-async` and import `okm_async::TestStore`; `okm-core` imports its own `okm_core::testing::TestStore`.

Nothing downstream moves: no crate outside okm uses any of the types this crate takes.

**The matrix splits where the engines split, because core's own unit tests cannot use `okm_async::TestStore`.** A dev-dependency that leads back to this package makes cargo build `okm-core` twice — once for the tests, once for the dependency edge — and the two copies' `VirtualStorage` traits are distinct types, so the matrix can never satisfy the bound. Integration tests do not have the problem (there the lib is a dependency, not the unit under test) and keep using the real engines. Three of the four arms are engines core owns (ephemeral, fjall, redb); only slatedb needs a runtime, which is why only slatedb belongs above. So `okm_core::testing::TestStore` carries the three arms core can build, `okm_async::TestStore` wraps it and adds `Slatedb`, and core has no dev-dependency on `okm-async` — the dependency graph is one-way. Core's unit tests run on `TestStore::default()` (the ephemeral engine, ADR-0072).

What this costs: core's suite does not cross-check slatedb. The `--all-features` job still runs the slatedb arm, but from the crates above (lake, async), not from core. `cargo test --workspace` alone does not enable core's `redb`/`fjall` features, so the engine-gated tests appear only in the `--all-features` run — both commands are in CI, and that is load-bearing rather than incidental. What core's unit tests do not cover is engine behaviour — the async adapter's thread and channels, fjall's snapshot semantics — which is exactly what lives in `okm-async`'s tests and the integration matrix.

Reopen on evidence, not on taste:

- slatedb stops being a supported engine → `okm-async` holds only the mirror and an unclaimed sender, and the honest move is deleting the crate rather than keeping a placeholder;
- `WireClient` gains a real consumer outside okm → the crate has a reason independent of any engine;
- a second async engine arrives → the crate is doing the job its name describes.
