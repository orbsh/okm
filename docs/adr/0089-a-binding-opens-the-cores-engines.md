# 089 — A binding opens the core's engines

**Status:** Accepted (2026-12-20) — implemented

## Context

ADR-0088 settled who may declare over a store and recorded one thing outside its scope: the standalone Python exception was an in-memory session only. `Collection::new` and `Graph::new` opened `EngineBox::Test(okm_async::TestStore::slatedb_mem())`, and `bindings/okm-entry/Cargo.toml` pulled that arm through a `test-engines` feature (`okm-async/slatedb`). The binding therefore carried none of okm-core's own engines — not even the ephemeral one — and a standalone Python host that could declare a schema could not persist it.

The engines are core's, not another crate's: `okm_core::engine::ephemeral::EphemeralStore` (ADR-0072 — okm's own non-persistent engine, always compiled), `FjallStore::open(path, name)` (feature `fjall`, the production default), and `RedbStore::open(path)` (feature `redb`). `bindings/okm-python` depended on `okm-core` with `features = ["schema-serde"]` only, so neither durable engine was reachable from the binding at all. The old standalone default also contradicted the storage rule — fjall is the production default and slatedb memory is a test engine.

## Decision

**The binding opens okm-core's engines, and a `Store` handle names the store a collection or graph sits on.**

1. **`EngineBox` carries okm-core's engines.** Owned arms: `Ephemeral(EphemeralStore)` (always), `Fjall(FjallStore)` (feature `fjall`), `Redb(RedbStore)` (feature `redb`); plus `Injected(Arc<dyn Engine>)`. The `Test(okm_async::TestStore)` arm and okm-entry's `test-engines` feature are gone; `okm-python` no longer depends on `okm-async`, and its standalone default is okm-core's `EphemeralStore`. `EngineBox` forwards the full `VirtualStorage` surface (`note_table`, `attached`, `mark_attached`, `put`, `put_bytes`, `get`, `del`, `scan_range`, `scan_range_visit`, `commit_batch`) to the engine arm, so a durable write gets the engine's own atomic batch and visit path instead of the trait default's op replay.
2. **Python gets `Store` — the owned store handle.** `Store.ephemeral()` (okm-core's ephemeral engine), `Store.fjall(path, name="okm")`, `Store.redb(path)`. It exists because one process opens a fjall directory once: every face over that keyspace (a collection, a graph, a traversal cursor) is built from the same `Store` handle, and a clone is the keyspace, not a copy.
3. **`Collection` and `Graph` take either shape.** `Collection(store, schema, ns)` / `Graph(store, schema, ns)` sit on an explicit `Store`; `Collection(schema, ns)` / `Graph(schema, ns)` keep the shorthand and open okm-core's ephemeral engine. One constructor each, two argument shapes — no second constructor family. Everything Python constructs is OWNED (ADR-0088) and keeps the full declaration surface. `Collection.open(source, ns)` accepts a `Store` (owned) or a `Collection` (its provenance inherited, so a borrowed collection opened from still refuses declarations).
4. **Core is untouched.** The engines already exist; this is the binding catching up to what core supports.

## What landed

- `bindings/okm-entry`: `EngineBox` arm set and full `VirtualStorage` forwarding; features `fjall`/`redb`; `test-engines` and the `okm-async` dependency removed.
- `bindings/okm-python`: `Store` pyclass; polymorphic `Collection`/`Graph` constructors over `(schema, ns)` or `(store, schema, ns)`; `Collection.open` accepting a `Store` or a `Collection`; `okm-async` removed, `okm-entry` features `fjall`/`redb` enabled; `tempfile` dev-dependency.
- `bindings/okm-python/tests/injection.rs`: `a_store_handle_is_owned_and_shares_its_keyspace` (owned declaration surface, keyspace sharing, `open` from a `Store`, both `Graph` shapes) and `a_store_on_a_core_engine_persists` (fjall and redb: write through a `Collection(store, ...)`, drop every handle, reopen the path and read the row back); `tests/graph.rs` uses the ephemeral engine instead of the old test arm.
- Docs: this record; ADR-0088's note updated to the settled state; `docs/PLAN.md`; `docs/adr/README.zh-CN.md`.

## Rejected

- **Keep `slatedb_mem` as the standalone default.** A test engine from `okm-async` standing in for okm-core's own ephemeral engine: it violates the storage rule (slatedb memory is a test engine, fjall is the production default) and puts another crate's fixture on the binding's standalone path.
- **A path keyword on `Collection`/`Graph` instead of a `Store` handle.** Two handles over one durable path each open the engine, and fjall takes a directory lock per process; a table and a graph could not share one durable keyspace, and path/engine knowledge would live in every constructor.
- **A separate durable constructor family.** The axis is the store, not durability: `ephemeral` / `fjall` / `redb` are three `Store` constructors and `Collection`/`Graph` sit on a store; a durable-only verb would fork the API over a choice already made once.
- **Only fjall as the durable engine.** redb is one of okm-core's engines too, and the rule is that the binding supports what core supports.
- **Infer authority from the owned arms.** ADR-0088 stands: provenance is the one bit the constructor sets, never a property read off the engine.
