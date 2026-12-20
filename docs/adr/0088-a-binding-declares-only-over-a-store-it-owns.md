# 088 — A binding declares only over a store it owns

**Status:** Accepted (2026-12-20) — implemented

## Context

The ruling is: `okm-python` may read and write a Rust host's data, but it may not define schema; defining schema is allowed only when `okm-python` is the standalone host, not mixed with Rust. The same authority split is what ADR-0022's deployment-shape contract assumes: standalone Python is the ONLY writer (so it may declare indexes, reduces and schema), while a host-injected store has the Rust host as its declaring writer. ADR-0074 §4 makes the declaration a row the declaring writer writes at attach; ADR-0076 §`What follows` records that access methods and reduce groups are declared and never recorded, so a declaration made on the binding side is invisible to the other side.

Today `bindings/okm-python/src/lib.rs` has one `Collection` type and one `Graph` type, with no provenance on either: a handle built over a Python-owned engine and a handle built over a host-injected engine carry the same Python methods. The host-injected faces (`Collection::with_store` at `lib.rs:242`, `Graph::with_store` at `lib.rs:1948`) are plain Rust — the host passes its schema/entry — but every declaration-shaped verb is a `#[pymethods]` method reachable from the script on **any** handle:

- `add_func_index` (`lib.rs:432`), `add_partial_index` (`lib.rs:468`), `add_path_index` (`lib.rs:508`), `add_reduce` (`lib.rs:534`) declare access methods and reduce groups over whatever engine the handle holds. On a host-injected store the host's own handles do not know these faces (they are declared, never recorded — ADR-0076) and the callables are Python-only, so host writes do not maintain them and Python's writes maintain faces the host never declared; that is the single-writer-per-declaration contract ADR-0022 rests on, broken.
- `ensure_layout` (`lib.rs:669`), `set_meta` (`lib.rs:700`) and `rebuild_faces` (`lib.rs:588`) write the table's declaration record / derived faces into the host's store; the declaration record belongs to the declaring writer (ADR-0074 §4).
- `Graph.from_collection(collection, schema=None)` (`lib.rs:2212`) assembles a `DynGraph` over any `Collection`'s store with a schema supplied from Python (or inherited from the collection). A graph assembled from a schema has no meta row to attest (the comment at `lib.rs:1968` says so), so on an injected collection Python is defining an unattested graph schema over the host's words.
- `Collection::open(store, ns)` (`lib.rs:404`) itself is fine — it reads the stored declaration (ADR-0074 §5) — but the handle it returns carries no provenance either, so it inherits the same open declaration surface if the source store was injected.

`bindings/okm-steel/src/collection.rs` carries the same injected face and exposes `ensure_layout` (`:339`) and `set_meta` (`:369`), so the gate is needed on the shared seam, not only in Python.

One thing is not a violation but belongs in the record: the standalone exception is today an in-memory session only — `Collection::new` and `Graph::new` open `EngineBox::Test(TestStore::slatedb_mem())` (`lib.rs:377`, `:2198`), so a standalone Python host may declare schema but cannot persist the store. A durable owned engine is a separate decision and is not settled by this ADR.

## Decision

**Declaration authority follows engine provenance.** A handle whose engine the binding created (`Collection::new`, `Graph::new`) is the declaring writer and keeps the full surface. A handle over an engine the host owns (`with_store`), and any handle derived from it (`Collection::open`, `Graph.from_collection`), is a borrowed handle: rows may be read and written, declarations may not.

1. **The gate is explicit in the binding shells.** Each pyclass carries its provenance — owned or borrowed — set at construction; `open` and `from_collection` inherit their source handle's provenance. Provenance is not inferred from `EngineBox` (`Test` vs `Injected`): the enum names an engine, not an owner, and a future owned disk engine is not `Test`, while a host may inject an in-memory engine that looks like `Test`.
2. **Borrowed `Collection` verbs refused with `ValueError`:** `add_func_index`, `add_partial_index`, `add_path_index`, `add_reduce`, `ensure_layout`, `set_meta`, `rebuild_faces`. The message names the owner ("the table's declaration belongs to the host that owns the store; a script reads and writes rows through this handle"). Reads (`meta`, `faces_status`, `scan`, `scan_exact`, `reduce_get`, `scan_reduces`, `fetch`, `decode_stored`) and row writes (`put`, `purge`, `plan_put`, `plan_delete`) stay allowed on borrowed handles. The injected entry's own plain indexes and preset reduces stay allowed because the host declared them and passed them in.
3. **`Graph.from_collection` requires an owned `Collection`.** Both spellings — with an explicit `schema=` and with it omitted — are refused on a borrowed collection, because deciding that this table is a graph table with this member set is itself a declaration. A host that wants a scripted graph injects a `Graph` through `Graph::with_store` with its own schema. `Graph::new`, `incorporate`, `retract`, the reads and the walks are unchanged; `Graph::with_store` stays the host-side borrowed constructor.
4. **Core is untouched.** `DynamicCollection`/`DynGraph` stay authority-free: Rust callers legitimately assemble declarations over any store they hold. Authority is a binding/host boundary fact and the guard lives at that boundary, not in core.
5. **`okm-steel` gets the same gate on the injected Collection face** (`ensure_layout`, `set_meta` in `bindings/okm-steel/src/collection.rs`), because it is the same seam with the same rule.

## What landed

- `bindings/okm-python/src/lib.rs`: `Provenance::{Owned, Borrowed}` on `Collection` and `Graph`; set in `new` (owned) / `with_store` (borrowed) / `open` (inherited from `store`) / `from_collection` (inherited from `collection`, guarded before assembly); the guard sits at the top of the seven `Collection` verb bodies; docstrings carry the rule.
- `bindings/okm-python/tests/injection.rs`: `borrowed_collection_refuses_its_declaration_verbs` (one refusal per verb, `ValueError` naming the verb and the owner, reads still allowed, host engine untouched), `graph_from_collection_requires_an_owned_collection` (both spellings refused), `owned_and_opened_handles_follow_the_stores_owner` (an owned handle keeps declaring; `open` inherits the borrowed refusal); the existing injected row-write tests (`injected_collection_writes_to_the_host_engine`, `injected_reduce_preset_accums_in_the_host_engine`) stay green.
- `bindings/okm-python/accept_embedded.py`: unchanged — the standalone path is owned and keeps declaring.
- `bindings/okm-steel/src/collection.rs`: `Bound` carries `owned` (false for every `inject`-built entry); `collection-ensure-layout!` and `collection-set-meta!` refuse through one guard; `tests/injection.rs` — `injected_collection_refuses_the_declaration_verbs` (the refusal names the owner, `collection-meta!` still answers void, the host engine is untouched).
- Docs: this record; `docs/PLAN.md` Open line; `docs/adr/README.zh-CN.md` entry. The bindings' docstrings carry the same sentence as §Decision.

## Rejected

- **Infer authority from `EngineBox::Test` vs `EngineBox::Injected`.** The enum describes the engine's construction, not who owns the store: a host may inject an in-memory engine, and an owned durable engine will not be `Test`. Provenance is one bit the handle carries, set by the constructor that created or received it.
- **Guard inside `DynamicCollection`.** Core has no host-ownership concept and Rust callers (a host building a graph beside a collection, a test harness, a future wrapper) legitimately declare over any store handle they hold; the rule is about a script facing a host's store, which exists only at the binding boundary.
- **Refuse only the callable surfaces (`add_func_index`/`add_partial_index`/`add_reduce`) and leave `set_meta`/`ensure_layout`/`rebuild_faces`.** Those write the declaration record and the faces the declaration fingerprints; leaving them open lets a script stamp or repair a table its host owns, which is the same authority by another verb.
- **Allow `Graph.from_collection` on a borrowed collection when `schema` is omitted.** The default is the collection's own schema, and what is being defined is the graph declaration itself (member set, graph ns) over the host's store; if the host wants a scripted graph over its store, the host injects the Graph.
- **A runtime "host mode" flag in the session that turns the gate off.** One switch that disables the boundary is a rule with an off switch; the host controls what it injects, and that is the surface.
