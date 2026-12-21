# The acc value codec: schema, tags, and dynamic values

> **Languages:** English (primary) · [中文](acc-value-codec.zh-CN.md)

Mechanism/implementation document: how one okm v2 row is encoded as an acc value — acc's two byte spaces (value tags and schema kinds), the schema tree and its definition forms, the tag-free cells of the schema-driven path, the generic value layer exposed through `Spec::Dynamic`, and how okm's field-name vocabulary and the retired dynamic-segment nTLV map onto it. Decision records: okm [ADR-0093](../adr/0093-value-encoding-v2-merged-acc-document.md); acc ADR-0002 through ADR-0011 (`~/world/acc/docs/adr/`). Code: `okm-core/src/v2/{types,codec,store}.rs`; the format itself is acc v0.7.0, wire `VERSION = 9`.

## Where the row sits

A row is one acc value stored under the primary key; `Collection::fetch` decodes it and `get_row` projects the same decode (ADR-0093). The schema does not travel in the row: the meta face 0x1F carries a separate `acc_schema` entry holding the serialized `SchemaVocab` entries (scope `VocabId(1)`, entry 1 is the root), while the existing `schema` entry stays the canonical `CollectionSchema` for PLAN and export. The dynamic-name vocabulary rides the okm field-name dictionary faces as an acc map-key scope `VocabId(2)` (the schema scope plus one), loaded in id order. Rows go through the out-of-band spec API (`encode_value_with_spec` / `decode_value_with_spec`) in the native `acc::Value` currency — no `serde_json`, no base64 on the storage path (ADR-0018).

okm maps declared fields to transparent byte cells: hot fields are `Spec::Bytes(Some(width))`, cold fields are `Spec::Bytes(None)`, and one optional `Spec::Dynamic` cell named `__okm_dynamic__` closes the struct (`schema_for`, `okm-core/src/v2/types.rs`). A table with no declared payload field has root `Spec::Dynamic`; its document is the dynamic map itself, with no wrapper struct and no presence bitmap.

## Two byte spaces

acc has two separate one-byte spaces that must not be confused: **value tags** on the generic value layer, and **schema kind bytes** inside a schema value. `TAG_SCHEMA = 0` is a value tag; `KIND_NULL = 0` and `KIND_DYNAMIC = 6` are schema kinds.

### Value tags

| tag | name | payload |
|---|---|---|
| 0 | `TAG_SCHEMA` | compact schema value (a schema as data, decoded with `Spec`) |
| 1 | `TAG_NULL` | none |
| 2 | `TAG_FALSE` | none |
| 3 | `TAG_TRUE` | none |
| 4 | `TAG_INT` | zigzag varint |
| 5 | `TAG_UINT` | prefix-monotonic varint |
| 6 | `TAG_FLOAT` | f64 little-endian, 8 bytes |
| 7 | `TAG_STR` | length varint + UTF-8 |
| 8 | `TAG_BYTES` | length varint + raw bytes (the JSON boundary spells it `acc:bytes:<base64>`) |
| 9 | `TAG_ARRAY` | count varint + tagged values |
| 10 | `TAG_MAP` | count varint + (string key, tagged value) pairs |
| 11 | `TAG_MAP_VOCAB` | count varint + (key id varint, tagged value) pairs |

The generic decoder refuses tag 0 ("schema is a first-class acc value; decode it with Spec"); an unknown tag is an error, because the generic tag set is closed. Tags moved with the wire history: v5 added `TAG_MAP_VOCAB`, v6 added `TAG_SCHEMA = 0` and shifted the generic tags by one, v8 added `TAG_BYTES`.

### Schema kinds

| kind | name | notes |
|---|---|---|
| 0 | null | |
| 1 | bool | |
| 2 | int | zigzag varint cell |
| 3 | uint | prefix-monotonic varint cell |
| 4 | float | f64 LE cell |
| 5 | str | length varint + UTF-8 cell |
| 6 | dyn | the generic value layer: the cell carries one tagged value |
| 7 | list | followed by one nested schema |
| 8 | map | followed by one nested schema (string keys) |
| 9 | struct | field count varint, then per field: name length + UTF-8, kind byte (bit 7 = optional), nested schema for compound kinds |
| 10 | ref | varint id into the caller-owned schema vocabulary (ADR-0007) |
| 11 | bytes | width code varint: `0` = variable length (length-prefixed cell), `n+1` = fixed `n` raw bytes |

Limits enforced on the schema tree: nesting depth 64 (`MAX_DEPTH`), duplicate field names in one struct refused, at most 64 optional fields per struct (the presence bitmap is a `u64`). A nested schema is a finite tree, never a reference graph — recursive types are not expressible; a kind 10 ref expands to a finite tree.

### The varint

One unsigned varint is used across the whole format (ADR-0011, also okm's `VarInt<T>` layout): width `w` is 1..=9 bytes and comes from the first byte's leading ones (`w-1` ones then a zero terminator; `w = 9` is `0xFF` plus the full 8-byte big-endian `u64`). The payload is big-endian within the width; widths match LEB128 through `w = 8` and `w = 9` covers all 64 bits. `128 = [0x80, 0x80]`, `1000 = [0x83, 0xE8]`, `u64::MAX` is nine bytes starting `0xFF`. Non-minimal widths are refused (`Error::OverlongVarint`). ZigZag maps signed values to unsigned first and then rides the same layout.

## Schema tree and definition forms

A `Spec` is always a self-contained tree. Names never appear on the wire for types: the root schema is written inline, and a nested `Spec::Struct` may sit directly in a field (kind 9), inside a list (kind 7), inside a map (kind 8), or as an optional field — no list or map wrapper is needed for a plain nested struct. `TypedRecords` additionally requires its top-level schema to be a `struct`; the out-of-band spec API accepts any root, including `Spec::Dynamic`.

"Defined ahead" is a caller-side act, not a wire feature: the caller constructs a `Spec` once in code or stores it out of band and passes it at encode/decode — okm stores the root once per table in the meta face `acc_schema`. For reuse inside one tree, a caller-declared `SchemaVocab` can map varint ids to compound `Spec` trees: `Spec::encode_with_schema_vocab` writes the root inline and replaces nested compound nodes that match a table entry with a 2-byte ref (`0x0a + varint id`, optional `0x8a + varint id`); the decoder resolves refs anywhere and accepts a root ref from a foreign producer (ADR-0007). References need the declared scope; a schema vocabulary is a separate namespace from the map-key vocabulary. Inline-everything stays the fully self-describing form, and neither form makes recursion expressible.

Shape that varies is not expressed by defining an ad-hoc struct inline at a field: the root schema is fixed for the whole batch or table. Per-row variation is a `Spec::Dynamic` cell (the schema records `dyn`; each value carries its own tags). Per-table variation is a different root `Spec` stored with each table.

## Tag-free cells on the schema-driven path

Once a schema declares the types, cells carry no per-cell type tag, and fixed-width cells carry no length either.

| kind | cell encoding |
|---|---|
| null | nothing |
| bool | 1 byte |
| int | zigzag varint |
| uint | prefix-monotonic varint |
| float | 8 bytes f64 LE |
| str | length varint + UTF-8 |
| bytes fixed `Some(n)` | exactly `n` raw bytes, no length, no tag |
| bytes variable `None` | length varint + raw bytes |
| list | count varint + element cells (recursing on the element schema) |
| map | count varint + (string key encoding, value cell) pairs |
| struct | presence bitmap when it has optional fields, then required and present optional cells in declaration order |
| dynamic | one generic tagged value |

The presence bitmap is `ceil(optional_fields / 8)` bytes, LSB first, over the struct's optional fields only; an absent optional field writes nothing. Presence is key presence: an optional field is present iff its key exists, and a present key with `null` is a value allowed only for `null`/`dyn` specs. Nested structs recurse with their own presence bitmap at each level. Unknown keys, missing required keys and wrong-kind cells are encode errors.

okm's declared fields are all `Spec::Bytes` cells, so every declared cell on the wire is raw bytes with no tag and no length (fixed width) or a length prefix only (cold fields). The exact byte semantics of those cells are okm's extension: `okm-core/src/v2/types.rs` encodes `u32` as 4 bytes BE, `String` as UTF-8, and so on; acc never interprets a `Bytes` payload. Because okm's mixed-table schema always includes the optional `__okm_dynamic__` field, such a row begins with a 1-byte presence bitmap (required declared cells, then the dynamic cell when its bit is set); a dynamic-only root has no bitmap and starts directly with the dynamic map, whose first byte is `TAG_MAP_VOCAB` (`0x0B`).

## The generic value layer and Dynamic

`Spec::Dynamic` is schema kind 6 — a schema node, not a value tag. It means "this position holds a generic tagged value"; there is no embedded schema inside the cell (and `decode_value` refuses `TAG_SCHEMA`, so a schema value cannot stand where a generic value goes). `Dynamic` is an ordinary node usable as a struct field (required or optional), as a list or map element, or as the root (okm's dynamic-only table). In a `Dynamic` map, every nested map shares the caller's `Vocab` scope: keys are written as varint ids under `TAG_MAP_VOCAB` (ids start at 1, 0 is invalid), while inline-name maps (`TAG_MAP`) remain legal inside the same value; nested lists and maps recurse under the same scope (ADR-0003, ADR-0010). Unknown ids and a missing scope are errors; scope pairing is the caller's contract.

The okm adapter (`okm-core/src/v2/codec.rs`) maps `Variant` onto acc's native values: unsigned variants become `Value::Uint` (and read back as `U64`), signed become `Value::Int`/`I64`, `Bytes` stays raw bytes, `Map` becomes the insertion-ordered acc map, `Array` becomes `Value::List`, non-finite floats are refused. Dynamic map keys are strings in acc's native model; under the okm `Vocab` scope they are resolved to ids on the wire.

## What remains of the old nTLV ("a map is an nTLV list")

The retired okm dynamic segment (slot `0x01`) closed at layout v3 with a block table (ADR-0057, ADR-0060):

```text
value = toc_len u16 BE | blocks | values
block = count varint | entry*
entry = id varint | head u8 | body        (leaf; body follows the head)
      | id varint | head u8               (composite: bit 7 set, owns the next block)
head  = bit 7 composite | bits 6..4 len (0..6 inline, 7 = varint escape) | bits 3..0 type
type  = 0 UInt, 1 F64, 2 Str, 3 Bytes, 4 Bool, 5 Null, 6 Array, 7 Obj, 8 Int
```

There a map *was* an nTLV list: a list of `(id, type, len, value)` entries, with structure living in the values rather than in a per-document schema; arrays were entries with `id = 0` (ids start at 1); insertion order was the writer's queue order; composites had no length because the next block's `count` delimited them; bit 7 of the head marked an entry that owns the next block, so an unknown type stayed skippable. okm v2 retired the whole slot (ADR-0093).

acc does not keep "a map is an nTLV list" as a type rule. A map is its own tag (`TAG_MAP = 10` with string keys, `TAG_MAP_VOCAB = 11` with key ids) and carries a count; an array is tag 9 with a count and no keys; a struct on the schema path is positional with no ids at all. What survives is byte-level: `TAG_MAP_VOCAB` entries are `[key id varint][tagged value]` pairs walked as a list — the old list of keyed entries without the per-entry length, the composite bit, or `id = 0`. The okm field-name dictionary is still the table holding the ids, now loaded into an acc `Vocab` scope rather than read inside a segment codec.

A separate crate keeps a different nTLV: `okm-series` (ADR-0046) bodies are `[tag varint][kind u8][payload]` delimited by the record length, with kinds `0 Bytes, 1 Str, 2 U64, 3 I64, 4 F64` and dictionary tiers as kind `16 + k`; that is neither the retired dynamic segment nor acc.

## Two designs compared: nesting and independent frame length

### Nesting

The retired okm segment split a value into two regions: a contiguous block table (all entry headers) and a value area. Blocks are breadth-first: the j-th composite entry met while walking owns block j+1; a block's value base is a sum over the leaf lengths before it, so no offsets are stored. A reader walks blocks in order; reaching a nested block means walking the blocks before it, and every entry self-delimits (length for leaves, block `count` for composites) without understanding its type. Depth is capped by one `MAX_DEPTH` constant shared by writer and reader (`TooDeep`).

acc has no second region: nesting is depth-first in one stream. A container is a tag and a count followed by its children's bytes inline; a child self-delimits by its own tag (its payload length, its varint, its width, or its count), so decode is a recursive tag-driven walk bounded by `MAX_DEPTH = 64`. Nothing can be skipped without understanding it: an unknown tag is an error, not a skippable span. What acc gains instead is locality of the subtree (a nested value is contiguous and can be built bottom-up as an `acc::Value` tree), one uniform reader for every schema and value, and, on the schema path, root-level random field access (`field_span` / `decode_field` / `replace_field`, ADR-0009) derived from the schema's declaration order and cell widths rather than from wire offsets. Generic (`Dynamic`) values have no such spans and are read by the whole-value codec.

| | okm dynamic segment v3 (retired) | acc generic value layer |
|---|---|---|
| structure region | block table + value area | one stream, no table |
| child order | breadth-first (composite owns the next block) | depth-first (child bytes inline in the parent) |
| reaching a nested value | walk preceding blocks, sum leaf lengths | walk sibling entries by count |
| skipping an unknown type | yes (composite bit + length) | no — closed tags, unknown tag is an error |
| array vs map | entries; array = `id 0` | distinct tags (9 vs 10/11), each with a count |
| random access | none; header locality is the table's win | schema path: top-level struct spans; generic values: none |
| depth bound | `MAX_DEPTH`, shared writer/reader | `MAX_DEPTH = 64` |
| reader | block walker over (table, values) | recursive tag-driven reader |

### Independent frame length

The old segment stored a length on every leaf entry (3 bits in the head byte, escape to a varint at 7 or more; fixed-width `Bool`/`Null`/`F64` ignore it because the type is the length). A composite had no length: its block's `count` delimited it. The stored length bought three things — an unknown type could be skipped (`pos += len`), truncation was detectable entry by entry, and a reader could reach field k by arithmetic over headers without decoding bodies. Its cost was the size of the length field (and a size pass, or a reserved/patched byte, at write time).

acc stores no independent frame length anywhere. Each kind is self-delimiting by its own rule: `str`/`bytes` carry their payload length varint, containers carry an element count, varints carry their width in the first byte, fixed scalars have a known width, `null`/`bool` have none. The trade is explicit: per-value header bytes are smaller, and there is no length to disagree with the body; in exchange, a subtree cannot be skipped without walking it, an unknown tag must be refused rather than ignored, a new generic kind means a new tag and a wire version bump (the tag set is closed), and truncation is reported by the walk running out of bytes (plus non-minimal varints being refused) rather than by a stored length check. Counts still require knowing the element count when the header is written — a streaming writer that does not know it must buffer children, the same constraint the old length had.

### Why the value tag is a whole byte

The old okm head byte did pack a 4-bit type next to a 3-bit length and a composite bit (ADR-0060), so packing is possible in principle — under constraints acc does not have. In acc's generic layer the first payload byte after the tag is occupied by the prefix-monotonic varint for `int`, `uint`, `str`, `bytes`, `array` and `map` (width 1..9; `u64::MAX` starts `0xFF`, all eight bits are width), `float` starts with raw mantissa bytes, and `null`/`bool` have no payload at all. A 4-bit tag could not share that byte without replacing the unified varint with a second length encoding (a CBOR-style head byte). The tag set is also 12 of 16 values and has grown three times (v5, v6, v8), and tagged cells are not the hot path: schema-driven rows are tag-free by design. A full tag byte keeps the rule uniform — read one byte, dispatch, then read the payload's own encoding unmodified.

## Worked layouts

Schema value for `struct { slot: str, price: uint }` (16 bytes; it was 58 bytes as a generic map before ADR-0006):

```text
00            TAG_SCHEMA
09            struct
02            two fields
04 "slot"     field name
05            str
05 "price"    field name
03            uint
```

Cells and entries:

```text
tag-free typed str cell        [len varint][UTF-8]                      (no tag)
tag-free fixed bytes cell      [n raw bytes]                            (no tag, no length)
dynamic str cell               [07][len varint][UTF-8]                  (tag + length + value)
dynamic map (1 str entry)      [0B][01][01][07][03]"abc"                (map tag, count 1, key id 1, str "abc")
okm mixed-table row            [presence:1 byte][declared Bytes cells...][optional dyn cell]
```

In the last line the presence byte covers the single optional `__okm_dynamic__` field; bit 0 set means the dynamic cell follows the declared cells as a `TAG_MAP_VOCAB` map, clear means the row is static-only and ends after the declared cells.

## Layer boundary

acc owns the schema grammar, the value tags, tag-free cells, `Dynamic`, the varint and the vocabulary mechanisms; okm's type extension (`okm-core/src/v2/types.rs`) owns every okm-specific mapping (`FieldType` ↔ `Spec::Bytes` widths, `Variant` ↔ `acc::Value`) and its own schema projection. Adding an okm field type stops in okm; changing the generic schema/value format stops in acc. The JSON-shaped descriptor tree (`Spec::to_value`) and JSON Schema (ADR-0004) are interchange forms only, and the JSON/base64 currency exists only at those boundaries, never on the storage path (ADR-0018).
