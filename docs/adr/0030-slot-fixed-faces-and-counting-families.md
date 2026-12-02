# ADR-0030: Slot — one byte per fixed face, two for counting families

**Status**: Accepted (2026-10-17) — implemented. The slot is self-delimiting in
`index::slot` / `write_slot` (a first byte below `0x20` means one byte, anything
else two), the caps are asserts rather than masks, the fixed band is `0x00`–`0x1F`
and the counting families in use are 0x2–0x6.
**Date**: 2026-10-17
**Chinese**: [0030-slot-fixed-faces-and-counting-families.zh-CN.md](0030-slot-fixed-faces-and-counting-families.zh-CN.md)
**Supersedes**: the segment table of ADR-0016 (the 4-byte head survives for
counting families; the slot's width now depends on the family)
**Depends on**: ADR-0005 (index slots), ADR-0012 (object model and field
vocabulary), ADR-0016 (head and segments), ADR-0017 (graph faces), ADR-0032
(declared vocabularies), ADR-0041 (graph faces carry both endpoints)

## Context

A fixed face is a family with a single instance: the primary row, the dynamic
segment, a vocabulary direction, a graph face, the table meta. Numbering such a
face inside a counting family pins its counter to a constant, so the counter
carries no information yet costs one byte on every such key. The entries paying
for it are the most numerous in the store — the primary (one per document, one
per edge) and the graph's traversal faces (thousands per edge collection).
ADR-0017 §2 priced one byte on a reference at ~5% and took it seriously; here the
byte would sit on every primary key and every traversal entry. One face, one
number, and a width that follows from the number is the uniform rule.

## Decision

### 1. The slot is self-delimiting — the family decides its width

The slot's first byte says whether a counter follows:

```text
fixed face        first byte < 0x20             slot = 1 byte    [ns 2B][0x1F]
counting family   first byte >= 0x20            slot = 2 bytes   [ns 2B][0x2n][nn]
                                                                 counter = (n << 8) | nn
```

So every fixed face — the primary, the dynamic segment, the vocabularies, the
graph's faces, the cluster faces, the handle registry, the node-cluster faces,
the Extension face, the table meta — reads one byte, and the counting families
that carry instances keep their two.

In the implementation the width follows from the slot's **value**: a slot
≤ 0x1F is written as one byte, anything else as two big-endian bytes.
`0x0020`–`0x1FFF` is neither — a slot in that gap is refused, not squeezed into
a form: one byte would make it a face it is not, two bytes would make its high
byte the fixed face `0x00`–`0x1F`. `write_slot` asserts that rule, and
`slot_len` gives the width — both live in `okm-core::model::index` next to the
constants, so every site that assembles a key writes a slot the same way.

### 2. The fixed-face table (1 byte, 32 numbers)

The fixed faces are DEFINED in one file — `okm-core/src/model/layout.rs`, with
every width beside them. The table below states the current band; the rules that
produced it are this ADR's. A face moves by editing that file, and every key
builder asks it for the width it adds, so a renumbering is one edit and a compile.

```text
0x00  PRIMARY_SLOT            the primary row
0x01  DYNAMIC_SLOT            the dynamic segment (open attributes)
0x02  FIELD_VOCAB_ID_SLOT     field-name vocabulary, id → name (cursor at bare [ns][0x02])
0x03  FIELD_VOCAB_NAME_SLOT   field-name vocabulary, name → id
0x04  PREDICATE_VOCAB_ID_SLOT predicate vocabulary, id → name (cursor at [ns][0x04])
0x05  PREDICATE_VOCAB_NAME_SLOT predicate vocabulary, name → id
0x06  EDGE_OUT_SLOT           the edge ROW itself — value = payload (ADR-0067), not an index
0x07  EDGE_IN_SLOT            reverse edge face, derived from 0x06
0x08  EDGE_PREDICATE_OUT_SLOT edge set ordered by predicate first, derived
0x09  EDGE_PREDICATE_IN_SLOT  reverse of 0x08, derived
0x0A  CLUSTER_KIND_ID_SLOT    cluster-kind vocabulary, id → name (cursor at [ns][0x0A])
0x0B  CLUSTER_KIND_NAME_SLOT  cluster-kind vocabulary, name → id
0x0C  CLUSTER_SLOT            cluster row [kind][cluster_id] → [parent u64 BE][dynamic payload]
0x0D  EDGE_MEMBER_SLOT        one row per member EDGE (authority for membership)
0x0E  CHILD_INDEX_SLOT        derived child index [kind][parent][child]
0x0F  EDGE_CLUSTER_SLOT       derived edge → cluster index
0x10  HANDLE_NODE_SLOT        handle registry forward [handle] → [node_ns][pkey] (authority)
0x11  NODE_HANDLE_SLOT        handle registry reverse, derived from 0x10
0x12  NODE_MEMBER_SLOT        one row per member NODE (authority for a cluster of entities, ADR-0068)
0x13  NODE_CLUSTER_SLOT       derived node → cluster index [handle][kind][cluster_id]
0x14  CLUSTER_CURSOR_SLOT     a kind's cluster-id high water [kind] → next free id (u64 BE, authority)
0x15–0x1D                     unassigned — one contiguous reserve (9 numbers)
0x1E  EXTENSION_SLOT          extension face; each subkind owns its contract (0x01 = vector snapshot)
0x1F  META_SLOT               table meta — name → bytes map (ADR-0043)
```

Rows are grouped by ROLE — a vocabulary precedes the faces that read its
ids; the NUMBERS are the mechanism. 0x1F is the highest face on purpose:
`slot <= 0x1F` is the one-byte/two-byte delimiter, so the meta sits on the
boundary and no face added later can squeeze it out. The band is packed from
`0x00`: core structure (`0x00`–`0x0F`), the handle pair (`0x10`/`0x11`), the
node-cluster faces (`0x12`/`0x13`), then the single reserve (`0x14`–`0x1D`), then
the two tail mnemonics — E for Extension, F for the final face. Nothing is
reserved at the low end for growth, so a new face takes `0x14` and no existing
number moves.

**The PREDICATE VOCABULARY holds its own pair (0x04/0x05).** A collection's
token vocabulary beyond field names — a graph's predicates, a node
collection's kind tokens — is not the payload's field-name vocabulary
(0x02/0x03): listing it is one prefix scan of 0x04, and two allocating
caches can no longer hand one id to two names (ADR-0017 §3). The graph's
declared attribute faces are ordinary declared indexes, family 0x4, in the
edge collection's own ns.

### 3. The counting families (2 bytes, 12-bit counter)

```text
0x2nnn  vocabularies       label → id; counter = the vocabulary's number (from 1)
                           (key = label, value = id; plus the allocation cursor at the bare prefix)
0x3nnn  vocabularies       id → label; same counter, other family
0x4nnn  declared indexes   counter = declaration order (from 1 → 4095 per collection)
0x5nnn  reduces            counter = declaration order, independent quota (4095)
0x6nnn  lead faces         counter = declaration order (from 1 → 4095 per collection, ADR-0054)
segments 0x7–0xF           free (9 segments)
```

The families are numbered in declaration order from the bottom of the family
space — label, id, index, reduce, lead. A layout change is a per-table migration
(ADR-0075), so a declaration's numbering is its own; there is no older numbering
within a generation for a family to stay clear of.

Family `0x1` is not a family number, and neither is `0x0`: `0x1nnn`
would encode as `0x10nn`–`0x1Fnn`, whose first byte is a fixed face, so the two
spaces would overlap on the delimiter byte itself. `index::slot` refuses both
ends rather than masking them.

The counter width is 12 bits: a collection keeps 4095 declared indexes and
4095 reduces (the counter's 4096 values with 0 reserved).

### 4. The delimiter is a fact about the byte, not a lookup

`b < 0x20` reads one slot byte, anything else reads two. The two spaces
cannot overlap on the first byte (0x00–0x1F versus ≥0x20), so a
family-prefix scan is exact without consulting the table: `[ns][0x07]`
cannot match a counting family, `[ns][0x2n][nn]` cannot match a fixed
face. Being a property of the byte rather than of a maintained list is the
same posture as the ns escape byte (`0xFF`, ADR-0012) and the self-
describing endpoint references (ADR-0017 §2).

### 5. Vocabulary

"Segment" means the counting families' number only (the high nibble of
their first byte). A single-face family is a **fixed face number**: one
byte, no counter, nothing to enumerate.

## Alternatives considered

- **A flat 1-byte slot, families carved out as level-1 ranges** (fixed
  faces first, then one range each for indexes / reduces). Rejected: a
  level-1 range split presupposes how each family will grow. A two-ended
  "heap/stack" band (fixed roles growing up from 0, edges pinned at the top
  growing down, an unassigned buffer between) can only delimit two categories —
  a third has no boundary until the two ends meet. It also caps the families
  that genuinely count at whatever the split left them.
- **Promotion without the width change** (fixed faces get their own
  segments, everything keeps 2-byte slots). Rejected: it renumbers the
  counting families (forcing a migration) and still pays the dead counter byte
  on the most numerous entries. Its only gain is vocabulary, bought with a
  harder migration.
- **A narrower delimiter** (e.g. first byte < 0x10 → 1 byte, sixteen fixed
  faces). Rejected: the band fills up. The handle registry needs two adjacent
  numbers and a cluster of entities needs its own member/index pair; sixteen
  faces cannot hold the core rows, three vocabulary pairs, the graph's four
  faces, the cluster band, the handle pair and the node faces together. The
  delimiter is `first byte < 0x20` (`k = 3`): thirty-two faces, families
  `0x2nnn`–`0xFnnn`. `k` is the only knob: top `k` bits zero → `2^(8−k)` fixed
  faces, and the family nibble still names the family. A wider delimiter
  (`< 0x80`, 128 faces) would buy fixed faces nothing consumes while halving the
  family space.
- **A 3-byte slot for counting families** (family byte + full u16 counter,
  e.g. 0x0100_01). Rejected: it makes index entries longer than today to
  buy counter headroom nothing consumes.

## Boundaries

- **A fixed face carries no counter.** If a family that is one face today
  ever needs instances, it becomes a counting family (take a family number from
  0x7–0xF) — it does not reuse its fixed-face number for sub-kinds. New
  single-face kinds take the next free number in the reserve (`0x14`–`0x1D`).
- **One counter width, 12 bits.** There is no per-family counter width;
  the family byte's low nibble belongs to the counter.
- **Declared indexes and reduces are 4095 per collection** (the counter's
  4096 values with 0 reserved), not 4096 — 4096 would collide with the next
  family's segment.
- **The caps are checked where the numbers are built.** `index::slot(family,
  counter)` asserts both halves instead of masking them: it is a `const fn`, so
  a bad declaration-time constant fails at compile time, and the derive's
  `declared_slot` runs its bound during expansion while a runtime caller gets
  the same refusal. A masked value would not be a wrong number but a
  legitimate slot of another kind — `0x4FFF + 1 = 0x5000` is the reduce family,
  so a 4096th index would be written into the reduce segment and read back as a
  reduce row, and a family above `0xF` wraps into the fixed-face space.
- The head is not uniform across families (3 or 4 bytes). Family is
  a compile-time constant at every site, so prefix assembly and the
  primary-key tail slicing stay static arithmetic — no runtime probing.

**A face-level singleton is not a band.** One metadata value per face may take
the bare face prefix as its key — `[ns][slot]` with no suffix. It is admissible
only when every real entry of that face carries at least one suffix byte; then a
zero-length suffix is unrepresentable as data, so the collision this ADR's "no
bands" rule exists to prevent cannot happen at all — it is excluded by LENGTH,
not by a reserved id or a reserved label. The rule generalises to any
one-value-per-face metadata (a version stamp, a watermark), and its two
counter-examples are part of it: the LABEL face (the empty label is legal) and a
no-group REDUCE face (its entry key is the bare prefix) admit no singleton.
Readers separate the two cases by suffix length, and every fixed-width decoder
already rejects a length mismatch. The table meta (0x1F) and each vocabulary's
allocation cursor are the singletons in use.

Every declared vocabulary pair takes one, and the key is DERIVED rather than
numbered: the cursor is `[ns][id face]`, so the exported slot map (`SlotMap`)
names both faces of each pair and no cursor at all. A host-side writer that
allocates ids itself therefore has to build the key from the id slot
(`obj_vocab::cursor_key`) and bump it in the same commit as the entries that
spend it. That is the one place the convention leaves the schema — stated here
because the alternative, giving the cursor a slot number, would make it a face
of its own, which is what this ADR's "no bands" rule exists to prevent.

## Consequences

- **Two slot widths, one delimiter.** Every fixed face is one byte; every
  counting family is two. The graph's traversal faces sit at 0x06–0x09, the
  cluster band at 0x0A–0x0F, the handle registry at 0x10/0x11 and the
  node-cluster faces at 0x12/0x13; the vector snapshot is the Extension face's
  0x01 subkind (0x1E), and the table meta is 0x1F. Index, reduce and lead slots
  are 0x4nnn, 0x5nnn and 0x6nnn — the slot values the bindings pass.
- `SlotMap` (schema export) keeps its `u16` fields — the values are
  0x00–0x1F for the fixed faces and 0x2nnn–0x6nnn for the
  counting families, with the width implied by the value. The bindings'
  slot arguments are unchanged.
- ADR-0016's segment table is superseded; its head-width decision survives
  for the counting families.
- docs/internals/key-layout and slot-mechanism carry the layout tables;
  the mechanism text there is the pair of this decision.

## What the slot space actually is

A slot is a `u16`, and the encoding splits it, it is not a pool of 256 numbers. `0x0000`-`0x001F` are the fixed faces. A `0x2nnn`-`0xFnnn` value is a counting family, whose low twelve bits carry the counter. The gap in between — `0x0020` through `0x1FFF` — is rejected by the delimiter, so it is not available for a new fixed face even though it looks free in a byte dump.

Two consequences:

- A new core row type cannot simply take a number that looks free in the gap. If it is a single row per key it needs one of the thirty-two fixed faces; if it is a growing family it takes a family number. There is no "grow from both ends" pool.
- A subsystem that needs a handful of its own faces either spends fixed-face numbers (twenty-two of the thirty-two are in use, ten — `0x14`–`0x1D` — are the reserve) or takes one family number and keeps its discriminator inside the family's low bits.