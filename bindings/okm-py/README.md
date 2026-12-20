# okm-py — the Python binding for OKM

[中文版](README.zh-CN.md)

`okm-py` brings OKM to Python: declare a table with ordinary class annotations, then read and write documents in-process. Encoding, ordering, indexes, aggregates and storage run in the Rust core (`okm-core`); Python collects declarations and makes calls, so the same model produces the same schema and the same bytes as the Rust version.

It fits two kinds of work: scripts or services that need a small embedded document store without running a separate database process, or Python code that reads and writes tables whose storage already lives on the Rust side of OKM.

## Install

Release wheels are published on okm's GitHub Releases, not on PyPI. Download the wheel for your CPython version and install it:

```bash
pip install okm-0.3.0-cp314-cp314-manylinux_2_34_x86_64.whl
```

The current release workflow builds wheels for Python 3.14. For other Python versions, or when changing the binding, build from source:

```bash
cd bindings/okm-py
maturin build --release          # wheels land in target/wheels/
# or, for development, install in place
maturin develop
```

After installing:

```python
import okm
from okm.okm_schema import (
    KeyEncode, DocumentEncode, ok_ref, ok_ns, ok_layout, ok_index, assemble,
)
```

A hand-copied `okm/*.so` left in the source directory will shadow an installed wheel. Run with `python -P` when checking the wheel itself, or move that `.so` out of the way.

## Five-minute start

```python
import json
import okm
from okm.okm_schema import KeyEncode, DocumentEncode, ok_ref, ok_ns, assemble

@KeyEncode
class UserKey:
    org_id: "u32"
    user_id: "u64"

@DocumentEncode
@ok_ref(UserKey)
@ok_ns(42)
class User:
    level: "u32"
    score: "u16"
    name: "str"

entry = assemble(User)
schema = okm.Schema(json.dumps(entry["schema"]))

store = okm.Store.fjall("data/users", "app")
users = okm.Collection(store, schema, 42)
users.ensure_layout()

key = schema.encode_key({"org_id": 1, "user_id": 10})
users.put(key, {"level": 4, "score": 100, "name": "alice"})
print(users.fetch(key))

users.put(key, {"score": 120})                 # merge: change only the named fields
users.put(key, {"level": 9, "score": 1, "name": "bob"}, replace=True)
print(users.fetch(key))

users.purge(key)                               # remove the whole row; True if it existed
```

What the pieces mean:

- `assemble(User)` returns the table entry: always `schema`, plus `ns` and `indexes` when the declaration carries `ok_ns` / `ok_index`. `okm.Schema` takes the JSON text of `schema`.
- `schema.encode_key({...})` encodes the key fields in declaration order as fixed-width big-endian bytes with no separators. You can build the bytes yourself with `struct`, but there is no need.
- `put` is a **merge** by default: it overwrites only the names in the dictionary; other fields (including undeclared dynamic fields) stay as they are. `replace=True` is **whole-document replacement**: declared fields not named take their schema default, and dynamic fields not named are removed.
- `Collection(store, schema, 42)` puts the table on an explicit `Store`. `okm.Collection(schema, 42)` without a store opens a fresh in-process ephemeral engine, handy for tests and scratch data.
- `ensure_layout()` records the schema version and faces fingerprint in the store on first use; later calls only check it. `meta()` is the read-only query.

Three storage engines:

```python
mem   = okm.Store.ephemeral()                 # non-persistent, in-process
fjall = okm.Store.fjall("data/app", "app")    # directory + keyspace, LSM engine, write-heavy default
redb  = okm.Store.redb("data/app.redb")       # one database file, read-friendly
```

Open a path once and share the `Store` handle between `Collection`/`Graph` objects; a handle is one keyspace, not a copy.

## Modeling at a glance

This section condenses the core ideas from [`docs/MODELING.md`](../../docs/MODELING.md) into the minimum a Python user needs. Keep three things in mind: **a table is a key, a document and an ns; the key is a fixed-width ordered identity and the document is the payload; indexes and dynamic fields are paths declared on the table.**

### A table = identity (key) + document + ns

- A `KeyEncode` class describes identity. Every field must be fixed-width (`u8`/`u16`/`u32`/`u64`), encoded big-endian in declaration order with no separators; that order is both the byte order and the sort order. `UserKey(7, 101)` occupies `[org_id: 4 bytes][user_id: 8 bytes]`, 12 bytes in total.
- A `DocumentEncode` class describes the business fields (the payload) of a row. `@ok_ref(UserKey)` pins the document to its key type; `@ok_ns(42)` gives the table its number (ns) inside a store.
- Do not repeat key fields in the document dictionary. Identity lives in the key bytes only; a name that also appears in the document dictionary is stored as a dynamic field and does not change identity.
- One ns per table. Give tables in the same store different ns numbers; the ns passed to `Collection(..., ns)` should match `@ok_ns`. If you omit `@ok_ns`, the schema carries no `ns_prefix` and the host or constructor decides the ns.
- Declarations and `assemble` output are byte-for-byte equal to the Rust derive's `CollectionSchema::of` (`tests/test_schema_dsl.py` locks this), so a table declared in Python can be opened by a Rust host and vice versa.

### Field types

| Annotation | Encoding | Notes |
|---|---|---|
| `"u8"` / `"u16"` / `"u32"` / `"u64"` | fixed-width big-endian integer | pass a Python `int`; range checked against the field width |
| `"int"` | same as `u64` | an alias, not a signed type |
| `"str"` | variable UTF-8 (length-framed) | pass a Python `str` |
| `"bytes"` | variable raw bytes (length-framed) | pass `bytes`; hashes, ciphertext, CBOR, etc. |

- Fixed-width fields are packed in declaration order; `str`/`bytes` are variable-width and live in the document's cold segment, delimited by length frames.
- Keys cannot use `str`/`bytes` (keys must be fixed-width). Hash variable data or choose a fixed width if it must be an identity.
- `@ok_layout(version=2)` declares a layout generation, default 1. Bump it when the field layout changes; old rows do not migrate automatically, rebuild or export/import under the new schema.

### ns and table metadata

- ns is a 16-bit table number in the key space; tables in one store use distinct ns numbers.
- `@ok_ns(N)` writes N into the schema's `ns_prefix`; `Collection(store, schema, N)` uses the same N to derive the table address.
- `ensure_layout()` writes or checks the table's metadata in the store (layout version and faces fingerprint) and returns `{"version": bytes, "faces": bytes, "schema": bytes}`. `meta()` is read-only and returns `None` before anything was stamped.
- `set_meta(name, bytes)` records application metadata; the runtime version stamp cannot be overwritten by it.

### Indexes (access methods / faces)

An index is not a separate table; it is a face declared on the document. Each write updates the entries synchronously, and a query starts with a prefix scan over those entries. See the [modeling guide](../../docs/MODELING.md) for the full model; here is how to use it.

Declarative indexes live on the document class:

```python
@DocumentEncode
@ok_ref(UserKey)
@ok_ns(42)
@ok_index("by_level", fields=("level",), includes=("name",))
@ok_index("by_level_name", fields=("level", "name"))
class User:
    level: "u32"
    score: "u16"
    name: "str"
```

- `fields` is the sort/group sequence of the index entry, and order matters: `fields(level, name)` groups by `level` first and orders by `name` within a group (the variable-width `name` must come last); if the payload has `org_id` and `created_at`, `fields(org_id, created_at)` answers "recent users in this org".
- `includes` copies payload fields into the index entry value to avoid a primary-row fetch-back; it is not a sort key and must not be put in `fields`.
- `fields`/`includes` may only name declared payload fields; if they include a variable-width field (`str`/`bytes`), at most one is allowed and it must come last.
- Index slots follow source declaration order, and declarations are **append-only**: do not insert or reorder declarations once data exists, because slots would shift and old entries would remain under the old slots.

`assemble(User)` carries each declared index's `slot` in `entry["indexes"]`; that is the same data a Rust host loads from an interface schema. In a standalone Python script, `Collection(store, schema, ns)` takes only the schema object, so live indexes are declared with runtime methods:

```python
c = okm.Collection(schema, 42)       # ephemeral table with the indexed User schema above
c.ensure_layout()

# function index: the callable returns encoded values, one entry per value (multi-value fan-out)
c.add_func_index(0x4001, lambda doc: [doc["name"].lower().encode()])

# partial index: only rows admitted by the predicate produce an entry
c.add_partial_index(0x4002, ["level"], lambda doc: doc["name"] != "")

# path index: index a dynamic field (nested objects and arrays included)
c.add_path_index(0x4003, "note", "str")

k = schema.encode_key({"org_id": 1, "user_id": 10})
c.put(k, {"level": 4, "score": 100, "name": "Alice", "note": "hot"})

hits = c.scan(0x4001, b"alice")      # decoded primary keys of matching rows
row = c.fetch(schema.encode_key(hits[0]))
print(c.scan(0x4003, b"hot"))        # path indexes return primary-key dicts too
```

- `scan(slot, prefix)` returns a list of **primary-key dictionaries**, not full documents; encode a hit back with `schema.encode_key` and call `fetch` for the row.
- `scan_exact(slot, prefix)` requires the probe to cover the whole data segment for full-field equality; `scan` is the prefix/group scan.
- Register indexes before writing. Adding one after rows exist does not backfill old rows; call `faces_status()` to see whether the declaration matches the stored fingerprint (`stale` means it does not) and `rebuild_faces()` to re-derive all faces from existing documents.
- `add_func_index` / `add_partial_index` take Python callables that must be pure: deletes and rebuilds recompute entries from the current document, so clocks, randomness or external state leave dangling entries. Bump `version=...` after changing a callable so the fingerprint sees the change.
- `add_path_index(slot, path, value_ty="str")` accepts `u8`/`u16`/`u32`/`u64`/`str`/`fixed` as `value_ty`; paths support nested objects (`a.b`), array fan-out (`tags`) and pinned positions (`tags[1]`).

### Dynamic fields (undeclared fields)

Fields that are not in the document class need no schema change: put them in the dictionary and they land in the **dynamic segment**:

```python
k = schema.encode_key({"org_id": 1, "user_id": 11})
users.put(k, {"level": 4, "score": 120, "name": "alice", "note": "prefers tea", "tags": ["a", "b"]})
print(users.fetch(k))
# {'level': 4, 'score': 120, 'name': 'alice', 'note': 'prefers tea', 'tags': ['a', 'b']}
```

- Undeclared fields accept `None`, `bool`, `int` (within `i64`/`u64`), `float`, `str`, `bytes`, `list` and `dict`, including nesting.
- `put` changes only the names you pass; `put(..., replace=True)` replaces the whole document and drops unnamed dynamic fields; `purge(key)` removes the entire row (primary row, index entries and dynamic segment together).
- Dynamic fields can be indexed with `add_path_index`; that is their main indexing path (declared fields are simpler with an ordinary index).
- Identity always comes from the key bytes; no number of dynamic fields can change a row's identity.

### Single-field tables: `put_value` / `fetch_value`

Tables with exactly one declared payload field (a counter, for example) can store and read a scalar without a dictionary round trip:

```python
@KeyEncode
class CounterKey:
    id: "u64"

@DocumentEncode
@ok_ref(CounterKey)
@ok_ns(7)
class Counter:
    value: "u64"

schema = okm.Schema(json.dumps(assemble(Counter)["schema"]))
counters = okm.Collection(okm.Store.ephemeral(), schema, 7)
counters.ensure_layout()

k = schema.encode_key({"id": 5})
counters.put_value(k, 41)
print(counters.fetch_value(k))   # 41
print(counters.fetch(k))         # {'value': 41}
```

Tables with zero or several payload fields refuse these two methods; use `put`/`fetch` there. The single-field path uses the same schema validation and encoding, only a scalar crosses the boundary.

### Relations

- **One-to-many**: no relation table needed. Put the "many" side in its own table and make the parent id the first field of an index (`fields(org_id, created_at)`, for example); a prefix scan by parent id yields the children. Put fetch-back-free fields in `includes`.
- **Many-to-many**: the key itself can be the two identities: one row with key `[a_id][b_id]` is one relationship, carrying only the relationship's own fields; declare a reverse index starting with `b_id` when you need the other direction. Relations can also be graph edges (next section).
- **Two-step reads**: compute the key set first, then fetch rows by primary key. Python exposes `okm.KeySet` with `&`, `|`, `-` and `.fetch(collection)`:

```python
a = okm.KeySet([key1, key2])
b = okm.KeySet([key2, key3])
rows = (a & b).fetch(users)      # [{'key': ..., 'value': {...}}, ...]
```

There is no query optimiser: the code decides which index to use and in what order.

### Graph and aggregates (advanced)

**Graph**: when relations carry a type (predicate), attributes, parallel edges, or you need to traverse edges, use `okm.Graph`. An edge has no numeric id: its identity is the tuple `(src, predicate, dst)`, and attributes live on the edge. One `incorporate` writes a fragment (edges, clusters, etc.) as one engine commit; `retract` is the inverse.

```python
# graph_schema carries the members/member_widths declaration, usually exported from a Rust declaration or host
graph = okm.Graph(store, graph_schema, 0x0190)
graph.incorporate({
    "edges": [
        {"src": person_node, "dst": org_node, "predicate": "works_at", "attrs": {"since": 2024}},
    ],
})
for step in graph.out(person_node).by("works_at"):
    print(step["far"], step["head"])
```

A node is `{"ns": node_table_address, "key": primary_key_bytes}`; a graph schema declares the allowed node tables and key widths with `members`/`member_widths` (usually from a Rust declaration or a host-exported schema). `out`/`inn`/`walk` return a lazy `EdgeStream`, and `.by("predicate")` pushes the predicate down to the scan prefix; clusters maintain sets of edges or nodes with counts. See the [graph section of the modeling guide](../../docs/MODELING.md) for the full semantics.

**Cross-row aggregates (reduce)**: when you need a write-time value per group (a counter, a high-water mark), use `add_reduce(slot, group_fields, logic)`. `logic` is an object with `seed()`, `fold(acc, key, doc)` and `unfold(acc, key, doc)` methods; `put` folds, an overwrite unfolds the old row before folding the new one, and `purge` unfolds the old row:

```python
class Count:
    def seed(self):
        return (0).to_bytes(8, "big")

    def fold(self, acc, key, doc):
        acc[:] = (int.from_bytes(bytes(acc), "big") + 1).to_bytes(8, "big")

    def unfold(self, acc, key, doc):
        acc[:] = (int.from_bytes(bytes(acc), "big") - 1).to_bytes(8, "big")

table.add_reduce(0x5001, ["level"], Count())
# after puts / overwrites / purges:
n = int.from_bytes(table.reduce_get({"level": 4}), "big")
```

The write path maintains the accumulator automatically; its byte format is the caller's contract (an 8-byte big-endian count here). `scan_reduces(slot)` walks all groups of one aggregate.

## API quick reference

| Name | What it does |
|---|---|
| `okm_schema.KeyEncode` / `DocumentEncode` | mark key and document classes |
| `okm_schema.ok_ref(KeyClass)` / `ok_ns(N)` / `ok_layout(version=N)` / `ok_index(name, fields=..., includes=...)` | declare the key binding, table number, layout version and plain indexes |
| `okm_schema.assemble(DocClass)` | assemble one table; returns `{"schema": ..., "ns"?: ..., "indexes"?: [...]}` |
| `okm_schema.assemble_module(globals())` | assemble every document class in a namespace; returns `{"collections": {...}}` (for embedded hosts) |
| `okm.Schema(json_text)` | parse a schema; `layout_version`, `encode_key`, `decode_key`, `encode_payload`, `decode_payload` |
| `okm.Store.ephemeral()` / `Store.fjall(path, name="okm")` / `Store.redb(path)` | the three storage engines |
| `okm.Collection(store, schema, ns)` / `Collection(schema, ns)` | open a table over an explicit store or a scratch ephemeral engine |
| `Collection.open(source, ns)` | open a table described by the store's metadata, without passing the schema again |
| `ensure_layout()` / `meta()` / `set_meta(name, bytes)` | check, read and add to the table metadata |
| `put(pkey, document, replace=False)` / `fetch(pkey)` / `purge(pkey)` | write, read and delete documents; `fetch` merges declared and dynamic fields |
| `put_value(pkey, value)` / `fetch_value(pkey)` | scalar shortcuts for single-payload-field tables |
| `scan(slot, prefix)` / `scan_exact(slot, prefix)` | prefix/exact scans over an index; return primary-key dictionaries |
| `add_func_index` / `add_partial_index` / `add_path_index` / `add_reduce` | declare runtime function/partial/path indexes and aggregates |
| `faces_status()` / `rebuild_faces(chunk=None)` | compare the stored faces fingerprint with the declaration; rebuild when stale |
| `reduce_get(group)` / `scan_reduces(slot)` | read one aggregate value / iterate all groups of one aggregate |
| `plan_put` / `plan_delete` / `decode_stored` | remote-mode planning surface (produce write frames without touching a local engine) |
| `okm.Graph` | dynamic graph: `incorporate` / `retract` / `edge` / `out` / `inn` / `walk` / cluster reads |
| `okm.EdgeStream` | lazy graph traversal iterator yielding `{"far", "key", "head"}` |
| `okm.KeySet` | ordered, deduplicated key set with `&`, `\|`, `-` and `fetch(collection)` |

## Relationship to the Rust version

- The Python `okm_schema.py` only collects annotations and decorator stamps, then hands plain data to Rust's `okm_entry::assemble_entry`. Field offsets, hot/cold placement, cold tags, slot numbers and the faces fingerprint have one implementation, in Rust (ADR-0091). `tests/test_schema_dsl.py` compares the result byte-for-byte with the Rust derive's exported schema.
- This binding is OKM's **schema-as-data** face: basic declared types, dynamic fields, runtime callable indexes, `KeySet` and the dynamic graph. The Rust side has a larger type system — wrapper types, embedded documents, typed graph declarations — and Python does not re-implement those wrappers; use a Rust host or typed declaration when you need them.
- A host can embed `OKM_SCHEMA_PY` (the text of `okm_schema.py`) and bind `_okm_assemble_entry` to `okm::pyo3_impl::assemble_entry_json` so a raw CPython host without the extension module can assemble the same schemas; `assemble_module(globals())` produces the `storage` block of the interface schema. A host-injected `Collection` handle is borrowed: it reads and writes rows, but declaration verbs (`add_*`, `ensure_layout`, `set_meta`) are refused because declaring belongs to the host that owns the store.

## Self-checks

The repository ships two verification scripts, neither needing pytest:

```bash
# schema DSL vs Rust derive byte equality + declaration rules
python tests/test_schema_dsl.py

# after building and installing the wheel, run semantic acceptance against that wheel
python -P accept_embedded.py
```

`accept_embedded.py` covers table metadata, function/partial/path indexes, reduce folding on put/overwrite/delete, `Collection.open` and `faces_status`/`rebuild_faces`. For the full modeling rules — one-to-many and many-to-many key layouts, covering-index restraint, layout generations, graph and temporal queries, set algebra — see [`docs/MODELING.md`](../../docs/MODELING.md).

The API is not yet promised to be stable; at this stage it is suitable for evaluation and experiment.
