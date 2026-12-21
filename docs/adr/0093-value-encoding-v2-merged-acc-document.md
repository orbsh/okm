# 093 — Value encoding v2: one merged acc document (branch `v2` experiment)

**Status:** Experiment accepted (2026-12-21) — landed on branch `v2`, kept as an exploration branch; `main` stays on the current two-slot value encoding.

## Context

okm's keyspace encoding stays okm's: `[ns][slot]...`, fixed faces, prefix/range order and all derived faces are unchanged. The value side, however, currently has two encodings: declared fields as `[hot][cold TLV]` in slot 0 and the dynamic segment as a block table in slot 1. acc's later decisions (schema as a tagged compact value, schema-vocabulary references, transparent bytes, ordered maps) make a single schema-driven value format practical: one document = one acc value, with the table schema in the metadata face, not in every row.

The user ruled the direction: value uses acc, the metadata face stays untouched and carries the acc schema vocabulary, PLAN still comes from `CollectionSchema`, and static/dynamic merge into one document API (API compatibility is not required; performance may not regress noticeably). Extension types in acc are not wanted — transparent bytes interpreted by okm cover okm-specific types, and acc core exchange stays self-describing. A `v2` branch carries the experiment; the two release lines are tagged together with odd/even version numbers.

## Decision

1. **One acc value per document.** The acc schema is derived from `CollectionSchema`: hot fields become fixed-width transparent byte cells, cold fields variable-length byte cells, and one optional `Dynamic` cell (`__okm_dynamic__`) carries the dynamic half. The two old storage slots collapse: keys stay `[ns][primary slot][okm key]`, the whole document lives in the primary value, and no slot 0x01 entry is written. Keys and slot/face layout are untouched.
1. (framing note) The layout generation's parity is not in the value: it is the high bit of the first ns byte in the key address (`[ns_with_parity][slot]...`, ADR-0075), and the table's `version` byte lives inside the meta face value map. A row value has no okm header, length or version byte, and no acc frame version byte either (acc `VERSION = 8` starts only framed messages); the stored value starts directly with the acc row encoding.
2. **Meta face carries the acc schema vocabulary.** Face `0x1F` keeps its `name → bytes` map and its existing names (`version`, `faces`, `table`, `schema`) untouched. A new `acc_schema` entry holds the serialized acc schema vocabulary (`SchemaVocab` entries); `schema` stays the canonical `CollectionSchema` source for PLAN/export. Rows carry no schema bytes (`decode_with_spec` / `encode_with_spec` out-of-band API).
3. **Transparent bytes for okm-specific declared types.** okm maps its field types to `Spec::Bytes(Some(width))` / `Spec::Bytes(None)` and keeps the semantics in its own schema/codec (Quant scale, Offset base, Vocab faces, Uuid, VarInt, Vector). acc does not learn an extension kind or a codec registry.
4. **The dynamic half is acc.** The dynamic cell is an acc `Dynamic` value; names use the okm field-name vocabulary as the acc map-key scope; values use acc core types (Bool/Int/Uint/Float/Str/Bytes/Null/List/Map) through the native `acc::Value` codec (no JSON, no base64 in the normal path; `acc:bytes:<base64>` belongs only to the JSON interchange boundary). Maps are insertion-ordered. The old block-table layout is not carried into v2.
5. **Merged API semantics.** `v2::encode_document` / `decode_document` take and return one flat `Dict`: declared fields in schema order followed by dynamic fields in insertion order. Missing cold fields take okm defaults before encoding. `v2::put_document` / `get_document` demonstrate the one-entry storage path. Semantics compatibility with the old `get_row`/dynamic split is deliberately not promised.

## What landed on branch `v2`

- acc main (`v0.6.0` tag, wire `VERSION = 8`, ADR-0008 + native `Value` section): `Spec::Bytes(Option<usize>)` kind 11, ordered maps, native `acc::Value` (`encode_value_with_spec`/`decode_value_with_spec`, no JSON/base64, distinct Int/Uint), JSON boundary forms; tests `transparent_bytes.rs` (6 pass). No acc experiment branch: transparent types are normal evolution.
- okm branch `v2`: `okm-core/src/v2.rs` (schema projection from `CollectionSchema`, meta `acc_schema` install/load, flat document encode/decode, `init_store`/`put_store`/`get_store` over a real `VirtualStorage` + the existing field-name dictionary faces 0x02/0x03 as the acc map-key vocabulary), `okm-core/tests/v2_value_test.rs` (5 pass: merged round trip, cold default, no-dynamic row, meta face beside unchanged `schema`, one store entry + real dictionary intern); `V2Collection` facade (`new`/`ensure_layout`/`put`/`replace`/`merge`/`fetch`/`purge`/`scan_keys`, cached field-name vocab) and `v2_collection_test.rs` (3 pass: CRUD/merge/purge/scan; 100-row comparison vs old `DynamicCollection`; round trip on every enabled engine in `TestStore::matrix()`). okm-core depends on acc main (`branch = "main"`).
- Not yet landed in this prototype: existing `Collection`/`DynamicCollection` storage paths not rewired; indexes/reduces/events/path indexes/graph faces/changelog/bindings still run the old value encoding; low-level `encode_document`/`decode_document` still take an explicit `Vocab` (the store functions load it from the real dictionary); no migration.

## Prototype result (2026-12-21)

100 documents on `TestStore` ephemeral (3 declared fields + 8 dynamic names incl. bytes, int/float/null/array and a nested map), total store bytes (keys + values, both meta rows included): old two-slot encoding 11 095 B, v2 merged acc value 9 386 B (−15.4 %). Release timings over 5 warmed rounds × 100 rows, median of 3 runs: put 6 890 µs old vs 4 750 µs v2 (−31.1 %), fetch 4 676 µs old vs 4 728 µs v2 (+1.1 %, parity). The native `acc::Value` codec removed JSON/base64 from the normal path (base64 stays a boundary conversion test only); it also preserves signed zero/positive values. Round-trip passes on every enabled engine in `TestStore::matrix()` (ephemeral, fjall, redb). Remaining width normalization: dynamic `U8`/`U16`/`U32` decode as `U64` because `acc::Value` carries one unsigned kind; declared fields keep their exact bytes.

## Rejected

- **Extension kind + namespaced id + codec registry in acc.** Transparent bytes with schema width carries okm's types without acc knowing them; no external codec state and no unknown-extension skip problem. The user accepted that okm-internal extensions need not be self-describing to an outside reader.
- **Wrapping the old dynamic block table in opaque bytes as the merged dynamic cell.** That would only rename the two-slot split; acc is meant to own the mixed-document encoding (ordered maps + vocab + bytes).
- **Keeping the old API semantics (`get_row` absent vs defaults, partial dynamic writes).** The point of merging is one document API; semantic compatibility was explicitly waived, performance is the bar.
- **Every row carrying its root schema.** fluxen's declared layer proves schema can live in code/meta; okm keeps it in the meta face vocabulary. Root-inline stays for acc's self-describing `TypedRecords` batches only.

## Open

- Wire `v2` into `Collection`/`DynamicCollection` behind a branch/layout-generation switch and measure bytes and hot-path latency against the old encoding.
- Real dictionary adapter exists in `load_name_vocab` (fields faces 0x02/0x03 sorted by id → acc `Vocab` scope); finish wiring it through the existing high-level collection write path.
- Define the index/include path (included field bytes now come from the acc value encoding), event/partial-write semantics for the merged document, and migration/replay for old stores.
- Keep branch `v2` and `main` on a simultaneous odd/even tag cadence when releases start.
