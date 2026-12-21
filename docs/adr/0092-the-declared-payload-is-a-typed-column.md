# 092 — The declared payload is a typed column; revoke the face-less replace skip

**Status:** Accepted (2026-12-21) — landed; supersedes decision 2 (and the third Rejected bullet) of ADR-0090

## Context

ADR-0090 decision 2 added a shape-specific shortcut: `DynamicCollection::replace_map` reads no old row when the replacement map carries a declared name and the table declares no access methods and no reduces. Its rationale was reflux's `OkmStore`: one declared cold `Str` field `value` holding a JSON string, no faces, no reduces. The same ADR's Rejected section kept JSON out of the dynamic segment for two reasons — the dynamic path measured slower on put (6.17 vs 5.45 µs prebuilt on ephemeral) and `Variant` has no arm for Python ints beyond `u64`/`i64`.

The modeling premise is the problem. MODELING states the rule already: payload fields hold type-stable columns that queries filter, sort or group on; values whose shape varies per record live in the dynamic segment. A single declared `Str` wrapping arbitrary JSON has none of the declared-column properties — no probe, no index, no reduce, and the declared type does not describe the content — so it is schema-shaped storage for data the model assigns to the dynamic segment. Both objections to the dynamic segment also do not hold: 0.7 µs on a micro-bench is small against a structural, compact representation (names interned once per table in the field-name vocabulary and shared by nested maps; `entry = id varint | head u8 | body` with minimal-width big-endian ints, an 8-byte F64 and length-prefixed strings; okm-py's `py_dynamic_value` already maps null/bool/int/float/str/list/dict and `value_to_py` maps every arm back, so a Python host needs no JSON codec), and JSON's interoperable number range is the double's (`|n| ≤ 2^53 − 1`), which `u64`/`i64`/`f64` already exceeds — only Python's >64-bit ints fall outside, and they can be refused with a typed error until a bigint representation is a decision of its own.

The shortcut itself was correct in isolation — with no faces and no reduces the old row has no consumer in `plan_replace` — but with the modeling corrected the store's document carries no declared names at all, `!declared.is_empty()` is false and the shortcut never fires. What it does keep alive is a branch on the write path whose only reader is a table shape MODELING says should not exist.

## Decision

1. **Revoke ADR-0090 decision 2.** `replace_map` reads `stored_document` unconditionally. The segment read stays gated on `has_path_index()` (no path index means no old path entries to sweep; the segment entry is written wholesale from the map, an empty map plans its deletion). `put_value`/`fetch_value` and the signed-int fix stand — they are generic verbs for a table declaring exactly one payload field, not tied to the revoked shape.
2. **The dynamic segment is the storage shape for schema-less values.** Declared payload fields are typed columns with query or probe semantics; per-row-varying values go to the dynamic segment. MODELING states this rule and the two costs that travel with the segment: the field-name vocabulary is append-only (every distinct nested key accumulates), and a document is a map, so a top-level scalar or array rides under a name. Integers outside `u64`/`i64` are refused with a typed error; a bigint arm is a separate extension.
3. **reflux's `OkmStore` moves its value into the dynamic segment.** Key-only schema (two `u64` key fields, no payload fields), `put(pkey, {"value": …}, replace=True)` and `fetch`; the JSON codec (`json.dumps`/`json.loads`) goes away.

## What landed

- `okm-core/src/model/dynamic_collection.rs`: `replace_map` reads `stored_document` unconditionally; the `faceless` branch and its doc paragraph are gone.
- `okm-core/tests/dynamic_table_test.rs`: `a_faceless_replace_skips_the_old_row_and_one_field_verbs_run_it` became `a_whole_document_replace_reads_the_old_row_and_one_field_verbs_run_it` (asserts the old row is read and no dynamic segment is read without a path index; keeps the one-field verbs' round trip and the multi-field refusal).
- `docs/MODELING.md` + `docs/MODELING.zh-CN.md`: the declared-columns-versus-dynamic-segment rule in "Dynamic fields: the document API", with the vocabulary-growth and top-level-map costs and the 64-bit integer boundary.
- `reflux/stores.py`: `OkmStore` uses a key-only schema and the dynamic segment; no JSON text on either side. Tests: `reflux` suite 688 ok; rebuilt okm-py wheel round-tripped on fjall and redb (nested dict/list/bool/null/float/negatives/top-level scalars, overwrite, close-reopen, `2**100` and `set` refused).
- Verified: okm-core suite green with `--features schema-serde,fjall,redb` (78 test-result targets ok); `rustfmt --check` on the touched source file clean.

## Rejected

- **Keep the skip because the proof is sound.** It is sound (nothing consumes the old row when no faces/reduces exist), but after the modeling correction no store in the tree triggers it, and a shape-specific shortcut on the write path is what the next reader copies. The typed path also reads the previous row on every write (reduce unfold and the face diff, ADR-0086); uniform read is the simpler rule.
- **Gate the read on "the schema declares no payload fields".** That is the same shape-specific reasoning one step narrower: a dynamic-only replace's row read is one point lookup that misses, and a second rule is not worth saving it.
- **Keep the declared `Str` field for arbitrary JSON, or add a bigint `Variant` arm now.** JSON's interoperable numbers are doubles; >64-bit ints are an extension no interoperable reader carries. Add a bigint representation when a real value needs it.

## Related records

ADR-0035 (whole-document API), ADR-0057 (dynamic-segment layout), ADR-0076 (mechanism under the declaration), ADR-0090 (decisions 1 and 3 stand; decision 2 and the third Rejected bullet are revoked here).
