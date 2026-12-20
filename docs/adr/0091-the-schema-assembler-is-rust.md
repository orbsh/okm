# 091 — The schema assembler is Rust; bindings collect metadata

**Status:** Accepted (2026-12-20) — landed

## Context

`bindings/okm-py/okm/okm_schema.py` was the one substantial piece of declaration logic left in a host language: it walked the Python annotation classes, computed key/payload offsets, hot/cold split, cold tags, `payload_header_len`, the slot map and the index slot allocation, validated variable-width placement, and emitted the `CollectionSchema` JSON by hand. It duplicated rules that live in okm-core and okm-derive, violating the single-source discipline `okm-entry` states ("bindings must not re-implement the entry semantics any more than the byte layout"). Its output had drifted from `CollectionSchema::of`: it emitted a `payload_header_len` field the struct no longer has and omitted `name`/`ns_prefix`/`members`/`member_widths`/`indexes`/`faces`/`redacted`; `tests/test_schema_dsl.py`'s byte-equality check against the derive already failed for that reason.

The DSL is also injected as text (`OKM_SCHEMA_PY`) by hosts that have no okm extension module: effector's Python carrier execs it into an operation namespace and calls `assemble_module(globals())`. Any move of the assembler to Rust must give those hosts a hook rather than assuming `import okm`.

## Decision

**One assembler, in Rust: `okm_entry::assemble_entry` / `assemble_entry_json`. Bindings only gather annotations and decorator stamps.**

1. **`okm-entry` builds and validates the schema from plain declaration data.** Input: key and document field pairs `[name, ty]`, optional `layout`, `ns`, and plain `indexes` (source order). It constructs `okm-core`'s own `CollectionSchema`/`FieldSchema`/`IndexSchema`/`SlotMap::standard()` values — no copied numbers — sets `ns_prefix` from `ns`, computes the faces fingerprint with `fingerprint_specs` over the exported index list, and emits the storage entry `{schema, ns?, indexes?}`. The output is equal to the Rust derive's `CollectionSchema::of` export for the same declaration (the Python DSL test now passes the byte-equality check). Errors keep the derive's words where the DSL's tests name them (`must be the last field`, `payload-only`, `unsupported type`).
2. **The Python module is metadata only.** `okm_schema.py` keeps the annotation read and the decorators (`@KeyEncode`, `@DocumentEncode`, `@ok_ref`, `@ok_ns`, `@ok_layout`, `@ok_index`), collects them into a JSON declaration, and calls a native hook: `_okm_assemble_entry` from the module globals first (the embedded-host case), else `okm.assemble_entry` from the extension. No slot constants, offsets, header lengths or index validation remain in Python.
3. **Every host provides the hook.** `okm-py` registers `assemble_entry` (a pyfunction over `assemble_entry_json`) in the extension; its `pyo3_impl` re-exports `assemble_entry_json` as a plain Rust entry point. Effector's Python carrier binds `_okm_assemble_entry` into the operation globals after executing the DSL text, so the raw-CPython host assembles through the same Rust code. Steel receives schema JSON through `schema-from-json!` and is unaffected.

## What landed

- `bindings/okm-entry/src/lib.rs`: `assemble_entry` and `assemble_entry_json`; unit tests `a_declaration_assembles_the_core_schema_and_its_indexes` and `an_assembled_declaration_refuses_what_the_derive_refuses` (5 okm-entry tests pass).
- `bindings/okm-py/src/lib.rs`: `assemble_entry` pyfunction registered on the module; `pyo3_impl::assemble_entry_json` re-export.
- `bindings/okm-py/okm/okm_schema.py`: rewritten to metadata collection + native hook; `tests/test_schema_dsl.py` adjusted to take the index base from the assembled schema (7 passed, including byte-equality with the Rust derive).
- `effector/crates/runtime/src/carrier/python.rs`: binds `_okm_assemble_entry` after executing `OKM_SCHEMA_PY`.
- Verified: wheel rebuilt (`okm-0.3.0-cp314`), `accept_embedded.py` ALL PASS; `cargo check` of effector-runtime passes.

## Rejected

- **Keep the Python assembler as a fallback when no hook exists.** Two assemblers drift (this record exists because they already had); a host that lacks the hook is fixed by binding it, not by reviving the copy.
- **Put the assembler only in `okm-py`.** Effector embeds the DSL without the extension module; putting the assembler behind `okm_entry` gives every host and binding one target.
- **Export raw layout constants to Python and keep assembling there.** Callers would keep computing offsets, tags and index slots — the rules that must live with the derive and core.
- **Let Python keep emitting the old nine-field schema object.** The core serde already defaults the missing export fields, but the byte-equality check against the derive is the lock that keeps the DSL honest; a canonical serialization from Rust restores it.
