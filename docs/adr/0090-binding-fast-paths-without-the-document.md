# 090 — Binding fast paths: one declared field, a face-less replace

**Status:** Proposed (2026-12-20) — not landed

## Context

reflux now keeps its named backend on okm-py (`OkmStore`): one table, a 16-byte key (two `u64` key fields), one declared cold field `value` holding a JSON string, no declared access methods and no reduces. Measured on the same machine, Python 3.14.10, value `{"n": 42, "label": "counter"}`, 10k ops median, JSON encode/decode included:

- pyfjall, fjall keyspace: save 5.55 µs, load 4.59 µs
- okm-py, `OkmStore` over fjall: save 10.90 µs, load 6.03 µs
- okm-py, `OkmStore` over redb: save 248.1 µs (one committed redb write transaction per put), load 2.30 µs
- binding floor (prebuilt key/document, ephemeral engine): pyfjall set 1.82 µs, get 0.60 µs; okm-py `put` 3.34 µs, `fetch` 2.40 µs for a document with only the declared `value` field

Two facts from the code frame what can and cannot be recovered:

1. **The compiled entry layout is already in use; the `TablePlan` is not on the hot path.** `DynamicCollection::new` compiles `EntryLayout` once at declaration (`dynamic_collection.rs:167`), and `plan_put` produces faces through `entry_layout.produce_encoded` (`dynamic_plan.rs:143`). The `Option<TablePlan>` is compiled only by `DynamicCollection::open` from the stored meta row, and the tree reads it only through the `plan()` accessor and tests; neither `put` nor `fetch` touches it. Routing okm-py through `open()` therefore has nothing to speed up, and `Collection(schema, ns)` already uses the compiled layout.
2. **What is left per call is binding conversion and the document object.** On the write side, `py_values_to_map_any` (`bindings/okm-py/src/lib.rs:1137`) iterates the Python dict, scans `key_fields`/`hot_fields`/`cold_fields` by name, coerces each value into an okm `Dict`, and `DynamicCollection`'s merge/replace then reads the old row (`stored_document`) to merge declared fields and sweep faces/reduces before `encode_payload`, plan, and one batch commit. On the read side `fetch` decodes the row into a `Dict`, then `map_to_dict` builds a Python dict. One caller error was measured along the way: naming key fields in the document (`k0`, `k1`) is not a payload declaration — merge routes them to the dynamic segment and pays the field-name vocabulary on every write (reflux's save 16.80 → 10.90 µs and load 8.64 → 6.03 µs after the document became `{"value": …}`). The key fields belong to the `pkey` argument, not the document.

The redb write cost (~250 µs) is the engine's per-transaction commit durability, not a binding defect; nothing here changes it.

## Decision (directions, proposed, not landed)

1. **One-declared-field verbs on `Collection`: `put_value(pkey, value)` / `fetch_value(pkey)`.** For a table with exactly one declared payload field (key fields excluded), the binding encodes that one Python scalar through the declared field type (str/bytes/number per `coerce`) into the payload without building an okm `Dict`, scanning field names, or turning the fetched `Dict` back into a Python dict; `fetch_value` returns the field value or `None`. Schema is not bypassed: the schema chooses the field, its declared type drives coercion and the payload encoder, and the write still runs through `plan_put`, `entry_layout.produce_encoded`, faces, reduces and `commit_batch`; only the Python dict wrapper and the name scan are removed, so schema/face semantics do not fork. A table with any other payload-field count refuses the verb and uses `put`/`fetch`. No raw-payload (caller-supplied bytes) escape hatch: that would let callers bypass okm's encoder and face production. Scope is the Python binding's hot path; core gains only what a one-field encode/decode helper needs, if anything.
2. **A face-less whole-document replace skips reading the old row.** The old row is the document currently stored at `pkey` — its primary row plus its dynamic segment — which `stored_document` decodes before a write. When the table declares no access methods and no reduces, and the replacement covers every declared payload field with no dynamic names, that read is not needed: the old row is used today only to sweep faces/reduces and to know the old dynamic fields. There are none of the first two, the primary put overwrites the payload, and the old dynamic segment is cleared by one unconditional `del` on the dynamic slot (no decode of its frames). Partial merges still read the old row to retain unspecified fields; this is the `replace` path only. With that in place a caller that always writes the complete document (reflux's `{value}`) can pass `replace=True` without the old-row penalty it pays today (measured replace 3.61 µs vs merge 3.34 µs on ephemeral before the change).
3. **Signed dynamic ints are the binding's job, and the binding was fixed; JSON beyond 64 bits stays out of `Variant`.** The segment already carries signed integers (`Variant::I64`, `segment.rs:235`) and `map_to_dict` returns them as Python ints, but `py_dynamic_value` extracted every Python int as `u64` and refused negatives. It now takes `U64` when the value fits and falls back to `I64`, refusing only values outside both ranges (`okm-py/src/lib.rs`, test `dynamic_ints_take_u64_or_i64`). Arbitrary JSON is still not fully representable as `Variant`: Python ints beyond `u64`/`i64` (e.g. 2^100) have no arm, so a store of arbitrary JSON keeps one string field (as reflux does) unless a big-int representation is added — that is a separate decision, not part of these directions.

## What would land

- `bindings/okm-py/src/lib.rs`: `put_value` and `fetch_value` on `Collection` (one declared payload field, refuse otherwise); tests in `bindings/okm-py/tests/` over ephemeral, fjall and redb, including refusal for zero/two payload fields and face/declaration parity with `put`.
- `okm-core`: the replace fast path in the dynamic dictionary write (`dict_write.rs` / `dynamic_collection.rs`), with the condition (no access methods, no reduces, full declared coverage, no dynamic names) stated in one predicate and a test that faces/reduces/partial merges still read the old row.
- `docs/internals/benchmarks.md`: the reflux-shaped table (16-byte key, one cold `Str`, no faces) before/after for put/fetch on fjall, redb and ephemeral, broken into binding conversion, old-row read and engine commit.
- Not in scope: `TablePlan` on the put/fetch path, a bytes-only opaque store API, the dynamic-`Variant` JSON encoding, redb's per-write transaction cost.

## Rejected

- **Route `Collection(store, schema, ns)` through `TablePlan` / `Collection.open`.** The plan is compiled only at `open` and is read only by `plan()`; the write and read paths already walk the compiled `EntryLayout`, so this adds a declaration-read dependency without removing a measured cost.
- **Change the Python API to raw key/value bytes for owned stores.** It would match pyfjall's 1.82/0.60 µs floor but bypass okm's payload encoding and face production, and would make a caller's serializer the source of truth for a schema-typed table; the one-field verb removes the same conversion without giving up the encoder.
- **Store the JSON string as `Variant` in the dynamic segment.** Loses integers outside `u64`/`i64` (negatives are covered by the fixed `I64` fallback, 2^100 and beyond are not); arbitrary JSON would silently change type or fail; the dynamic path also measured slower on put than a declared cold field (6.17 vs 5.45 µs prebuilt on ephemeral, before dropping the key fields).
- **Skip the old-row read for merge as well.** A merge with a partial document must keep unspecified declared fields; only a complete replacement with no faces/reduces has no old-row consumer.
