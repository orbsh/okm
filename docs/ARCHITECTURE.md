# ARCHITECTURE — the two-layer declaration machine

> 中文版：[ARCHITECTURE.zh-CN.md](ARCHITECTURE.zh-CN.md)。

OKM is a KV counterpart of ORM. This document explains its central
mechanism: how a Rust struct declaration becomes KV bytes, and why the
implementation is split the way it is. Normative modeling guidance
lives in [MODELING](MODELING.md); design decisions live in
[docs/adr/](adr/).

## The two layers: compile-time expansion + constant tables

Every feature in OKM crosses two layers, and the split is deliberate:

**Layer 1 — derive expansion (hot path).** The derive macros
(`KeyEncode`, `DocumentEncode`, `GraphEncode`) expand a struct
declaration into *direct byte-manipulation code* — key encoding,
access-method field codecs, and `to_map`/`try_from_map` bridges. Row
values themselves are one acc wire 11 struct document per entry: declared
fields project onto acc's native schema kinds, the dynamic half is the
struct's open root variant segment, and acc owns the wire encoding
(ADR-0093; acc `docs/internals/wire-format.md`).

**Layer 2 — constant tables (everything else).** Alongside the encode
code, the derive emits **associated constants on the type** —
`PAYLOAD_FIELDS` (name, width per field), `FIELDS` (typed field
descriptors), `NS_PREFIX`, `SLOT` per access method,
`DEFAULTS`, `FIELD_CONTRACTS`. These constants are the *reflection
surface*: everything that is NOT the hot path reads them instead of
re-deriving the declaration.

```text
#[derive(DocumentEncode)]
#[ok_ns(9)]
#[ok_index(by_a { fields(x) })]
struct User { x: u32, name: String }
        │ derive
        ▼
Layer 1 (code)                    Layer 2 (constants)
payload map + acc wire 11 encode       FIELDS: [FieldDesc(..), ..]
decode_payload()                  FIELDS: [FieldDesc; 2]
index_entries()                   HOT_WIDTH: 4
__okm_encode_named()              NS_PREFIX: [0,9]
        │                         by_a::SLOT: 0x4001
        ▼                         DEFAULTS / FIELD_CONTRACTS
Collection::put/get/scan ───────── both layers meet here
        │
VirtualStorage (ephemeral / Fjall / redb / slatedb)
```

**Why the split matters**: consumers of the declaration — the schema
export (`CollectionSchema::of`), the dynamic reader (in core), the
Arrow/Parquet bridge, snapshot tooling — need *knowledge* of the
schema, not its code. They read the constants. Adding a consumer never
requires touching the derive; adding a field requires only that the
derive knows how to emit one more constant entry. The two layers are
independently extensible, coupled only by the `Document` trait's
associated items.

This is also why the dynamic mode can exist at all: `CollectionSchema`
(assembled from the constants) is a complete, serializable description
of the schema — the Python and Steel bindings build collections from
it without any Rust type in sight.

## Module layout

```text
okm-core/src/
├── model/      declaration-facing core — key codecs, the Document trait
│               and Collection, Graph, indexes, lead faces, reduces,
│               schema export, acc schema projection, wrappers
├── engine/     the KV boundary — VirtualStorage and its adapters:
│               ephemeral (the default), Fjall, redb, remote nesting.
│               cfg-gated per engine; the model layer sees only the trait.
├── changelog/  capture and drain — the per-table log, migration, the
│               owner lease
├── testing.rs  TestStore — the engine matrix (ephemeral / fjall / redb)
└── subscribe   write-path event emission (cross-cutting)

okm-async/src/  the async mirror — SlatedbStore / SlatedbSync, WireClient,
                and the TestStore arm that adds slatedb
okm-lake/src/   exports to the outside world — the Arrow/Parquet columnar
                bridge (bridge.rs) and snapshot tooling; reads Layer-2
                constants only
```

Dependency direction is one-way: `model` never names an engine; the
lake bridge (`okm-lake`) never computes the model — it reads the Layer-2
constants and formats.

## The key grammar

Every key shares one header discipline:

```text
[ (0xFF part 1B) ][ ns 2B BE ][ slot 1B (fixed face) | 2B (counting) ][ identity / fields ... ]
```

- **ns** (u16 BE): the collection's identity, declared once on the
  document (`#[ok_ns]`), full 16-bit space shared by all entry kinds.
- **slot**: the first byte decides its own width. High nibble 0 → one
  byte, a fixed face, packed from 0x00 after the dynamic slot retired:
  primary 0x00, field-name vocabulary 0x01/0x02, predicate vocabulary
  0x03/0x04, graph faces 0x05–0x08, cluster-kind vocabulary 0x09/0x0A,
  cluster faces 0x0B–0x0E, handle registry 0x0F/0x10, node-cluster faces
  0x11/0x12, cluster cursor 0x13, reserve 0x14–0x1D, Extension 0x1E,
  table meta 0x1F.
  Anything else → two bytes: a family number in the high nibble plus a
  12-bit counter (declared vocabularies 0x2nnn/0x3nnn, indexes 0x4nnn,
  reduces 0x5nnn, lead faces 0x6nnn). Delimiting on the byte's own bit,
  not on a table, is what keeps a family-prefix scan exact (ADR-0030; it
  supersedes ADR-0016's segment table).
- **identity tail**: always the primary-key encoding (full or a
  declared truncation), so every derived entry is reversible to its
  source document.

Lead faces are the one entry kind whose segment is not the payload:
`0x6nnn`, sliced out of the KEY's own encoding (ADR-0054), so an
identity ordering cannot drift from the key it orders and is rebuilt
without a decode. A many-to-many relation needs no separate carrier —
it is a row keyed by the pair, with one face per reading direction
(ADR-0051).

## The wire discipline

All variable-length framing uses one codec — the prefix-monotonic
varint (`wrappers/wire.rs`, P1/P2): byte comparison equals numeric
comparison, so `VarInt<T>` is index-segment legal, and key/index
segments keep byte order equal to value order. Row values are one
merged acc wire 11 document per entry; declared fields use acc's native schema
kinds (integers, strings, bytes, wrappers), and dynamic names use the
field-name vocabulary as the acc map-key scope on the open root variant
segment.

## What the derive does NOT do

- No I/O, ever. Every generated function is pure bytes-in/bytes-out.
- No engine knowledge. `Collection<S, K, R>` binds an engine at the
  assembly site; the derive cannot name one.
- No runtime registry. "The declaration IS the registry" — index
  slots, contracts, and defaults are constants read at compile time or
  assembled into `CollectionSchema` once.

## Where things go next

The PLAN tracks open work — every deferred item carries the condition that would reopen it.
The ADR series records why each decision above is the way it is — ADR-0002 (ns
vocabulary), ADR-0005 (index slots), ADR-0012 (object model +
vocabulary), ADR-0015/0016 (relations + the entry head), ADR-0030 (the
slot's two shapes: fixed face / counting family).
