# ADR-0025: Two schema carriers, one keyspace — static codegen and dynamic schema-data modes

> **Languages:** [English](0025-runtime-ns-dynamic-collection.md) (primary) · [中文](0025-runtime-ns-dynamic-collection.zh-CN.md)

**Status:** Accepted (2026-09-24) — architecture record; the mechanism predates this ADR. §1 (one engine contract, one key layout, two schema carriers) and §3 (the consumption shape) stay here. §2's crate boundary is ADR-0076's: the dynamic mode lives in okm-core, the okm-dynamic crate is dissolved. §4's storage ruling is ADR-0043/ADR-0074's: the schema IS stored, in the table's meta row and every segment header.

> File-name note: this ADR was drafted as "runtime-ns dynamic collection"
> proposing a new okm-core collection type; the draft was WITHDRAWN the
> same day — the dynamic `DynamicCollection` (runtime ns, schema-typed
> keys, then in the okm-dynamic crate) already covered the need, and a
> second, order-preserving key wire in okm-core would have broken the
> byte-equality contract this ADR records. The ADR survives as the
> two-mode architecture record.

## Context

Aura's ADR-0026 (type-scoped booth storage) raised the question of which
okm surface a host uses when the namespace is a RUN-TIME value: every
registered booth type allocates one real ns from a registry, and the
application declares its collections in a schema carried at upload. Two
candidate answers appeared:

1. A new okm-core collection type whose keys are run-time field frames
   (an order-preserving wire, `KeyKind` lists carried to the decoder).
2. The EXISTING dynamic `DynamicCollection`: run-time ns constructor,
   keys encoded from a `CollectionSchema` value — the same fixed-width BE
   discipline the derive produces.

Option 1 re-invented, and degraded: the dynamic mode already existed
(ADR-0022 lineage — schema-driven codec, bindings, shared plan surface),
and a second key wire would fork the byte-level contract. The confusion
it exposed is worth recording: WHERE the dynamic mode lives, and how the
two schema carriers relate.

## Decision

### 1. One engine contract, one key layout, TWO schema carriers

- **Static mode — code generation.** Rust types + okm-derive; the
  compiler is the schema validator (key widths, offsets, index
  declarations are compile-time facts); `Collection<S, K, R>` is the
  assembly point. For Rust hosts and wasm booths compiled from Rust
  source.
- **Dynamic mode — schema as data.** A `CollectionSchema` value (exported
  from the static side via `CollectionSchema::of`, or authored as data).
  `DynamicCollection` takes a run-time ns and the schema value
  (`new(store, ns, schema, indexes)`), or opens an existing table from its
  stored meta (`open(store, ns)`); encode/decode mirrors the derive
  byte-for-byte. For embedded-language booths (Python/Steel bindings) and
  hosts assembling collections at run time.

For the same declaration the two carriers produce IDENTICAL bytes: same
header discipline, same key encoding, same payload frames, same
vocabulary behavior. Data written by one reads back through the other —
**mode is a property of the WRITER, not the data**. The external API is
aligned on purpose (one `put` whose payload selects the arm, `purge`,
document reads — ADR-0035), so application code shapes do not fork.

### 2. The dynamic mode lives in okm-core, under the declaration

okm-core hosts the WHOLE runtime: the engine contract (`VirtualStorage`),
the compiled-mode assembly point (`Collection`), the document/dynamic-
segment machinery, reduce, subscribe — and the schema-driven codec with
`DynamicCollection`/`DynGraph` beside them. ADR-0076 dissolved the
okm-dynamic crate: every mechanism module moved into core (`encode`,
`path`, `access_method`, `plan_fields`, `byte_reduce`,
`dynamic_collection`, `dynamic_plan`, `dict_write`, `dynamic_graph`,
`dynamic_cluster`), because one declaration must have ONE entry producer
and ONE ledger orchestration whichever carrier wrote it. okm-derive is
the static codegen; okm-wire the remote wire format;
okm-query/stream/graph/vector/ngram are consumer-side operators above the
core. The two carriers are two doors into one mechanism, not two crates.

### 3. Aura consumption shape (ADR-0026)

- **python / steel booths**: `ctx.store.emit(op)` → the realm resolves
  the type's registry-allocated ns (`meta::ns_of`) and executes the op
  through `DynamicCollection` (okm-core) built on the booth's declared
  schema.
- **wasm (Rust source) booths**: the static path compiled INTO the module
  — derive + `Collection` over a script-implemented `VirtualStorage`
  whose engine calls cross the host bridge. Full power: indexes, reduces,
  compile-time validation; no schema-data detour.
- Both write the same bytes at the same ns, so data is interoperable
  across carrier languages.

### 4. The schema IS stored — meta row and segment headers

The table's declaration travels with its data. The meta row
`[ns][0x1F]` carries the generation's version, schema (`CollectionSchema`
bytes), capture flag, faces and table name (ADR-0043); every segment
header carries the same `CollectionSchema` bytes beside the name and face
fingerprint (ADR-0074 §2), so a file read anywhere — copied out of its
directory, restored on another machine — can turn its payloads into
columns. `DynamicCollection::open(store, ns)` reads the meta row, compiles
the plan and serves the table with no compiled declaration in hand.

The rejections that shaped the earlier "schema stays out" ruling survive
as constraints on WHERE the schema rides, not WHETHER:

- **The data plane stays semantics-free.** A receiver prepends its declared
  prefix and executes bytes (ADR-0010); it never parses the schema record.
  The schema is written by the declaring writer at attach, into the
  table's own meta row — the receiver hosts it as opaque bytes like any
  other row.
- **Byte equality.** The same declaration produces the same bytes from
  either carrier (§1), and the meta row is one more write both carriers
  make identically — attach attests once per store (ADR-0078), so the
  record cannot fork between carriers.
- **Name vocabularies remain FACTS, not declarations.** The field-name
  vocabulary (fixed faces 0x02/0x03, ADR-0012) and a graph's predicate
  vocabulary (0x04/0x05, ADR-0017 §3) record names that were actually
  written, first-seen allocation — they are not the schema record and do
  not replace it.

The reference landing is Aura's: the introspected schema rides the
booth-definition row's dynamic segment — one entry, native frames, never
JSON text — beside the rows it describes, with the type's ns and schema
resolving in one read (aura ADR-0025 meta-plane-fate + ADR-0040 bands).

## Honest semantic cost

- **Two carriers, one drift surface.** Byte-equality is load-bearing and
  locked by cross-language tests; a derive change that does not update
  the dynamic codec (or vice versa) silently forks the layouts. The
  bindings' frame byte-equality acceptance tests are the guard.
- **The dynamic mode's schema is runtime data** — no compile-time
  validation of key widths or index declarations; malformed schemas
  surface as codec errors at execution, not at build.
- **A keyspace describes its tables, and the description has a price.**
  The meta row and segment headers make a store self-describing
  (ADR-0074); the price is one more write per attach and per segment, and
  a declaration evolution is a per-table migration to a new generation
  (ADR-0075), not a silent reinterpretation of old bytes.

## Consequences

- The withdrawn okm-core draft is removed; the dynamic mode's home is
  okm-core (ADR-0076), and the lake, the log and the bindings write core
  module paths directly. README records the two-mode division at the root.
- Aura's executor work proceeds on core's `DynamicCollection`; the
  two-carrier byte contract is what ADR-0026 rests on.
