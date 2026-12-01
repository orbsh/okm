# Slot Mechanism: in-namespace dispatch of derived entries

> **Languages:** [English](slot-mechanism.md) (primary) · [中文](slot-mechanism.zh-CN.md)

Mechanism/implementation document: how the slot dispatches derived entries
inside a 2-byte namespace, what the constraints are, and why. Modeling
discipline lives in [MODELING](../MODELING.md); decision records live in
[ADR-0005](../adr/0005-secondary-index-slots.md),
[ADR-0016](../adr/0016-four-byte-head-and-slot-segments.md) (the widened
head, superseded for the fixed faces) and
[ADR-0030](../adr/0030-slot-fixed-faces-and-counting-families.md) (the
current allocation: a fixed face is one byte — no counter — and only the
counting families carry the 2-byte slot).

## Entry layout

A collection's entries come in two shapes, decided by the slot's first byte:

```text
fixed face      [ ns 2B BE ][ slot 0x00–0x1F ]                             value = TLV payload (primary)
counting family [ ns 2B BE ][ slot 0x4nnn ][ index fields ][ pkey ]        value = includes TLV (declared index)
```

The discriminator = the 2-byte namespace + the slot: the ns segment scopes
the whole collection, and the slot's first byte either delimits the slot
(below `0x20` — a fixed face, one number per face) or carries a family
number in its high nibble with a 12-bit counter in the rest. The full key
layout lives in [key layout](key-layout.md); this page expands only the slot
level. `#[ok_ns]` keeps its cleanest semantics — one number per collection,
the collection's ns allocation fully decoupled from the number of derived
entries (ADR-0005).

## Slot allocation

`SLOT` is a compile-time constant. A fixed face's slot is its one byte
(primary = `0x00`, `PRIMARY_SLOT`; the dynamic segment `0x01`; the
field-name vocabulary's two directions `0x02`/`0x03`; the predicate vocabulary
`0x04`/`0x05`; the graph's faces
`0x06`–`0x0F`; the handle registry `0x10`/`0x11`; the node-cluster faces
`0x12`/`0x13`; `0x1E` Extension, `0x1F`
the table meta — the whole band and its one reserve are in
[key layout](key-layout.md)). A counting family's slot is its family number plus
a counter allocated by **declaration order** — the declared-index family is
`0x4`, so the first `#[ok_index]` is `0x4001`, the second `0x4002`, …

The counting families, in declaration order from the bottom of the family space:
vocabularies own `0x2` (label → id) and `0x3` (id → label), sharing one counter
per vocabulary; declared indexes `0x4`; reduces `0x5`; lead faces `0x6`. A
vocabulary's allocation cursor is not a face at all — it is the id face's
face-level singleton (bare prefix, no suffix; see
[key layout](key-layout.md)).

The numbers are positions in the layout, not compatibility offsets: a layout
change is a per-table migration (ADR-0075), so no family ever has to dodge an
older numbering.

```text
#[ok_ns(9)]
struct User { ... }
#[ok_index(by_a ...)]   →  SLOT=0x4001, entry head = [0,9,0x40,0x01]
#[ok_index(by_b ...)]   →  SLOT=0x4002, entry head = [0,9,0x40,0x02]
```

Reduces live in family 0x5, lead faces in 0x6 — each with its own
independent counter (ADR-0016 removed the old coupling where reduce
continued the index counter). Cross-collection isolation is guaranteed by
the manual ns vocabulary (ADR-0002); the slot only isolates **within** a
collection. The per-collection cap is 4095 indexes, 4095 reduces and 4095 lead
faces (a 12-bit counter with 0 reserved) — overflow is a compile-time fact
(literal overflow), never a runtime risk.

## What compiles to constants

The generic parameter `I: KvIndex` gives the scan path three pieces of
static information at compile time, zero runtime lookup:

- `SLOT`: for a counting family, bytes 3–4 of the scan prefix (the
  `[ns 2B][slot 2B]` head); a fixed face occupies byte 3 only;
- the index-field segment width: `encode_named` encodes payload fields
  big-endian in declaration order, widths determined by
  `KeyEncode`/field-type arithmetic;
- the key-prefix width: `key_prefix_width()` — `KEY_PREFIX` empty means
  `KEY_LEN` (full primary key); truncated means the summed width of the
  named subset.

The runtime does three things: assemble the prefix (`entry_prefix`), range
scan the engine (`scan_suffix`), and slice the primary-key encoding off the
entry key's tail by the known width and decode it.

## The append-only discipline

SLOT depending on declaration order means **the index declaration sequence
is a persisted contract**:

- Append-only. Inserting mid-sequence shifts every later index's slot;
  existing entries stay at their old slot positions and `scan::<I>` returns
  empty after the prefix moved — a silent error.
- **No deleting declarations directly** — deleting a middle declaration
  shifts all later slots down and new writes land on the previous
  declaration's existing entries (silent corruption, same class as the
  rejected additive derivation). The correct retirement path is the
  `deprecated` marker: `#[ok_index(by_old { … }, deprecated)]` keeps the
  slot occupied and generates no write/scan surface; historical entries are
  cleared explicitly by `Collection::prune_deprecated_slots()` (prefix
  scan-delete over `[ns][deprecated slot]`, idempotent, returns the count).
- Backfill is explicit: an appended index only affects documents written after
  it; existing documents get entries only when `Collection::rebuild_faces`
  sweeps and re-derives them.

Reordering equals changing the layout: a per-table migration (ADR-0075); there
is no in-place reorder path.

## Rejected

- **Additive derivation** (`index_ns = table_ns + SLOT`, saving the slot byte).
  A table's ns allocation would stop being self-contained: assigning an ns
  requires reserving headroom for future indexes, and adding an index can crash
  into the next table's segment — silently, because two overlapping segments
  still scan and return the other table's entries. The slot is a separate byte
  precisely so the ns allocation stays one number per table (ADR-0005).
- **Packing the slot into the ns byte** (bit-packed, or `ns << 4 | slot`). It
  caps the indexes at 15 and halves the ns space, and carries the same
  overflow-into-the-next-table failure as additive derivation.