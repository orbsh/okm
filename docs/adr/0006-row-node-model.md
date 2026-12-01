# ADR-0006: Row/Node model — one macro declares the row; ValueEncode absorbed

Date: 2026-09-07
Chinese: [0006-row-node-model.zh-CN.md](0006-row-node-model.zh-CN.md)
Status: Implemented. The row macro is `DocumentEncode` and the row trait is `Document`; the assembly vocabulary is `Collection`/`Graph` (ADR-0003). The index entry's slot form and numbering are ADR-0016/ADR-0030's; the edge model is ADR-0017/ADR-0067's; incremental change shipping is the changelog's (ADR-0045/ADR-0046), not the snapshot's.

## Context

Secondary indexes (ADR-0005) were declared on the key struct, which forced row
attributes (e.g. `name`) into the key type. That is backwards: a key is pure
identity, `name` lives in the row, and hanging an index on the key struct only
so the macro can see the field pollutes the data model with tool constraints.
It also blocks variable-length fields — keys must stay fixed-width, but indexed
attributes have no such requirement.

At the same time the planned `ValueEncode` macro (ADR-0004) would have
re-declared the very fields a row macro already declares — two places for one
field list is redundant and a worse developer experience.

## Decision

**One macro per row.** `DocumentEncode` declares identity, payload, and access
methods in a single item; the three concerns share one field list:

```rust
#[derive(KeyEncode, Clone, PartialEq, Debug)]
pub struct UserKey {              // pure identity, fixed-width, unchanged
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]                // identity: encoded via KeyEncode
#[ok_ns(1)]                       // the document is the table's declaration point
#[ok_layout(version = 2)]         // payload layout version (ADR-0042)
#[ok_index(by_name { fields(name), includes(age) })]   // access methods
pub struct UserRow {
    pub name: String,             // payload: value-layout mechanisms (ADR-0004)
    pub age: u8,                  //   version byte, TLV ext section, wrappers —
}                                 //   all apply to the payload half
```

Consequences of the single declaration:

- **The `ValueEncode` macro is cancelled** (ADR-0004's mechanisms are not):
  versioned payload, hot/TLV sections, and field wrappers (`Vocab<N>`,
  `VarInt<T>`, `Reverse<T>`, …) become the expansion rules for the row's
  payload half. A wrapper annotates the row field once and applies wherever
  that field is encoded (value, index entry).
- **Variable-length payload fields are now natural**: `String` lives in the
  value (TLV / length-prefixed) and in index entries (variable-length regime:
  discriminating text first, primary key ID at the tail). The key stays
  fixed-width and untouched.

## Node and Edge are peers

The type system resolves into two record kinds sharing one physical base
(ns header + BE field encoding):

| | identity | payload | access methods | scans |
|:--|:--|:--|:--|:--|
| **Node** (document) | `#[ok_ref]` key | yes (versioned/TLV) | declared indexes (`#[ok_index]`) | by key / by index |
| **Edge** | the tuple `(src, predicate, dst)` — no edge number (ADR-0067) | yes (edge attributes) | declared indexes (`#[ok_index]`) plus the derived reverse / predicate faces (0x07–0x09) | forward / reverse / predicate-qualified |

Node rows assemble as `Collection<S, K, R>`; edges as `Graph<S, E>`
(ADR-0017). A relation with fixed endpoints that owns attributes is an
ordinary collection keyed by the endpoint pair, with a declared reverse face
(ADR-0051) — the Junction type is retired.

## Assembly points and storage binding

`Collection<S, K, R>` is the document surface; `Graph<S, E>` the edge surface
— both plain generic structs, **no assembly macro** (the ADR-0003 discipline
is unchanged: binding is a type parameter, never code generation; the row
macro's motivation is index declaration plus the single-source field list,
not binding):

```rust
let store = FjallStore::open(path)?;                            // storage binds here
let users = Collection::<_, UserKey, UserRow>::open(store.clone())?;  // document surface
let edges = Graph::<_, UserToSessionEdge>::open(store)?;              // edge surface
```

Storage is bound the moment the engine instance is opened. Both assembly
points hold the **same store instance** — that is what makes cross-ns scans
and engine-level atomic writes (one WAL batch covering table + indexes + edge
keys) possible. Assembly points are operation surfaces, not storage binders.

`Collection::put` is the write orchestration point: the payload selects the
arm (ADR-0035), and the row's primary entry, faces and index entries land in
one engine batch.

### Multi-engine mixing

Because the binding unit is the **store instance**, not a global singleton,
different engines can coexist in one process — transactions on a local engine
(fjall / redb), remote bytes on another node's engine (`RemoteStore`,
ADR-0010). Each ns segment follows its engine; the ns vocabulary (ADR-0002)
already lives in code, so the "segment → engine" mapping is just one more
explicit choice at the call site.

Two boundaries:

- **Atomicity stops at one engine.** The one-WAL-batch guarantee (table +
  indexes) holds within a single store instance only. Writes spanning two
  engines have no distributed transaction — eventual consistency with
  retry/reconciliation is the user's architectural decision; OKM stays a KV
  access layer and does not grow 2PC.
- **ns numbering stays globally unique across engines.** Two engines each
  holding "ns 1" are physically isolated and won't error, but segment numbers
  must remain unique database-wide — otherwise cross-engine migration/scan
  tooling would find the same segment meaning different things on each side.

## Snapshot export — columnar conversion, engine-independent

Rows can be converted to a columnar snapshot format (Parquet, or other
engines' equivalents). One mechanism, three uses:

- **Backup** — point-in-time copy outside the engine's own file format.
- **Data exchange** — Parquet is the lingua franca; anything downstream
  (Spark/DuckDB, another OKM instance, a non-OKM system) reads it.
- **Analysis / lakehouse** — the snapshot lands directly in object storage as
  a lakehouse table.

Design points:

- **Engine-independent by construction**: the conversion reads rows through
  the `VirtualStorage` trait's scan surface and writes the row's declared fields —
  it never touches engine-specific file formats. fjall-backed and redb-backed
  tables produce identical Parquet.
- **Self-describing output**: the table's name and schema ride its meta row
  (ADR-0043) and every segment header (ADR-0074). Column names are field
  names. A snapshot needs no sidecar schema file to interpret.
- **What indexes are NOT in the snapshot**: index entries are derived state,
  not data. Only rows are exported — documents and edges alike, since an edge
  IS a row (ADR-0067); rebuilding indexes on import is deterministic from the
  row declaration.
- **Round trip**: import restores rows; primary keys and payload decode back
  via the same field declarations. This is a bulk snapshot path; its
  consistency = the moment the scan was taken. Incremental change shipping is
  a different mechanism: the changelog captures every committed write (key
  and value) and drains it to the lake (ADR-0045, ADR-0046, ADR-0058).

## Index entries and covering

Index key layout — the slot form ADR-0016/ADR-0030 own:

```
[ns 2B][slot 2B][indexed fields][key tail]   value = includes segment: the covered fields' bare encodings, INCLUDES order (empty when absent)
slot = 0x4nnn — family nibble 0x4 (declared index) + 12-bit declaration-order counter
```

- The indexed fields come from the **row payload** (payload-side encoders,
  declaration order; the first field is the grouping dimension). The key tail
  defaults to the full primary key and may be truncated to a named subset via
  `key(…)` — truncation changes row-level uniqueness, not grouping; use it
  only when the subset is unique per row.
- `includes(age)` copies payload fields into the index **value**, making the
  scan self-sufficient (no point-lookup back to the row): the value is a bare
  concatenation located by declared width, and a scan that names its parts
  (`.parts::<P>()`) decodes it through `parts::Include` into the covered
  fields' typed form — the read half of the feature, per ADR-0005.
  **Positioning: this is a materialized view for high-fanout queries, not a
  default optimization** — in KV, a fetch-back is one bloom-filtered point
  lookup, cheap; widening every index entry and enlarging the update surface
  to save a couple of point lookups is a losing trade at low fanout. The
  mechanism is free (a longer field list); the posture is deliberate.
- Updating a covered field rewrites the index entry — cost belongs to the
  user's explicit `includes` choice.

## Consequences

- `DocumentEncode` expand-time work: identity codec via the referenced `KeyEncode`
  type; payload codec per ADR-0004 rules; per-index `KvIndex` impls with a
  per-index slot in the table's own ns — counting family `0x4nnn`,
  declaration-order counter (ADR-0016/ADR-0030).
- Macro count stays at two derive families (key, document/edge) plus existing
  engine-agnostic traits; no assembly macro returns.
- ADR-0004 remains authoritative for value byte layout; its macro-level claims
  are superseded by this ADR. ADR-0005's key-struct mounting is superseded
  (indexes declare on the document); its item-local slot allocation stands,
  in the counting-family form ADR-0016/ADR-0030 own.
