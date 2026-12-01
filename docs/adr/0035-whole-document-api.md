# ADR-0035: One whole-document surface — one `put`, `purge`, and parts reads

**Status**: Accepted. This record owns the whole-document surface: ONE write verb `put`, whose payload TYPE selects the arm; `purge` the only removal; point reads that name their parts (`get<P>`). The map type is ADR-0063's (`Dict`); the write-verb error surface is ADR-0037's; the event rule is ADR-0047's; the dynamic carrier lives in okm-core (ADR-0076).
**Date**: 2026-10-22
**Chinese**: [0035-whole-document-api.zh-CN.md](0035-whole-document-api.zh-CN.md)

## Context

The document API was split along the STORAGE layout instead of the caller's
intent: slot 0 had `put` / `get` / `delete`, slot 1 had `get_fields` /
`put_fields` / `delete_fields`, and a whole-document write (`put_document`)
routed by name across both. Three consequences followed.

1. **The caller had to know the layout.** Whether a name lives in the declared
   struct or in the dynamic segment is a storage fact. A caller holding an
   external map had to know its own schema before it could pick an entry point.
2. **A whole-document write cost two commits.** `put_document` was `put` +
   `put_fields`, i.e. two engine commits, so the two slots could tear across a
   crash — the operation was not atomic with itself.
3. **`put_document`'s name lied.** It was called put but behaved as a merge:
   declared fields the map did not name kept their stored values. Nothing in
   the API ever said "the map is the document".

Also observed while implementing: the typed side has no per-field setter at all
(the derive generates none), so "update one static field" already meant
read-modify-write of the whole struct. Whole-struct replacement is the only
typed write there is.

## Decision

The surface splits by VALUE SHAPE rather than by slot — and the value's TYPE
is the declaration of that shape: one write verb, `put`, whose payload selects
the arm. A caller never translates its data into a verb name.

| operation | covers | commits |
|---|---|---|
| `get_row(&key)` / `get::<P>(&key)` | point reads by parts: `parts::Row` (the struct), `parts::Value` (the dynamic segment as `Variant::Map`), or a tuple of them; absence is per part | — |
| `put(&key, &R)` | the typed row: primary entry + faces + ledgers; the fresh-row fast path | 1 |
| `put(&key, &Variant::Map(map))` | the merge arm: declared names → row RMW; every other name → that name in slot 1 | 1 |
| `put(&key, (&Variant::Map(map),))` | the replace arm: the row rebuilt from the map; slot 1 = exactly the map's non-declared names | 1 |
| `purge(&key) -> bool` | both slots removed | 1 |

The one-element tuple is the replace marker; a scalar or array payload is not
a document and is refused (`Error::NotADocument`). The typed arm allocates no
map — unifying the verb name costs the fast path nothing, which is what makes
one verb worth it. `DynamicCollection` carries the same shape: `put<W: DictWrite>`
(`&Dict` is merge, `(&Dict,)` is replace, plus the `&Variant` spellings),
`fetch` for the assembled document, `purge`.

1. **The static segment speaks the struct.** `put(&R)` keeps "never cleans the
   previous values' faces" — `index_test.rs` locks it deliberately — and nothing
   can clean them from a held old row: the overwrite arms sweep the STORED
   row's faces. The typed arm is the fresh-row fast path.
2. **The whole document speaks one name-keyed map.** The map is `Dict`
   (ADR-0063). On the typed side a point read names its parts:
   `get::<(parts::Row, parts::Value)>` answers both halves, each its own
   `Option` — a dynamic-only document answers `(None, Some(object))` — and the
   two merge as values (`Variant::merged`); `get_row` is the one-part sugar.
   On the dynamic side `fetch` reads the pair as one `Dict`; a dynamic-only
   document still fetches, because the document is the PAIR of slots, not the
   primary entry. Reading and writing speak the same shape.
3. **The merge arm touches only the names it is given.** A declared name is a
   row read-modify-write through the semantic path (`save_with_prev_into`), so
   the previous values' faces ARE removed and the reduce ledger compensates.
   Any other name overwrites that name in slot 1 and leaves the rest alone. A
   map with no declared name never writes the row — nor reads it: the stored
   state an arm touches is decided per arm by the schema, which costs no read.
   The field-name vocabulary is the segment arm's too: it is loaded only when
   the map carries a non-declared name (a declared-only patch on a table with
   no open fields would otherwise pay two prefix scans and a cursor read for
   nothing).
4. **The replace arm treats the map as the whole document.** Declared names
   rebuild the row; a declared field the map does not name takes `from_map`'s
   default (the payload is positional — a half row cannot be encoded). The
   dynamic segment is exactly the map's non-declared names, so a replace of
   the empty map is `purge`. A map with no declared name leaves the static
   segment absent, deleting the row if it existed. The stored row is therefore
   ALWAYS read — rebuilt means its faces must be swept, absent means it must
   be deleted, and only the stored row says which.
5. **`purge` removes both slots** in one commit, answers whether there was
   anything to remove, and carries the Delete event for subscribers. The same
   rule covers the map arms (ADR-0047): they announce the row they leave
   (`Put`), and a replace whose map names no declared field announces the
   Delete, since that write IS `purge`'s. `purge` is the ONE removal verb: a
   document is the pair of slots, so "delete the row, keep the segment" has no
   sound use.
6. **Every write is one engine commit.** Row ops and the slot-1 entry accumulate
   in one `Batch` and reach the engine once, so a crash lands all of them or
   none.
7. **The old names have no aliases** (pre-1.0; consumers ride the git
   dependency and are swept in the same session): the slot-carve-out verbs and
   `put_document` / `get_document` are gone, and `delete` / `delete_by_pkey` do
   not exist either. The merge and replace paths live as `put`'s dispatch arms
   (`merge_map` / `replace_map`).
8. **`Graph`'s edge-attribute face drops the slot carve-out vocabulary too**:
   `attrs` reads the edge's open attributes, `replace_into` replaces the
   segment outright — naming it `merge_into` would describe behaviour it does
   not have; an edge's typed half is the payload, not a map, so a
   whole-document read name would over-claim as well.
9. **The ledger and the enumeration follow the ROW.** A segment-only document
   folds nothing — `Count` / `Sum` / `HighWater` are written by the row arm —
   and one merge-arm write folds ONCE: the fold belongs to the arm, not to the
   number of names in the map, so a patch writing both halves does not count
   twice. Enumeration has two modes for the same reason the document does:
   `scan_keys` enumerates rows (one prefix scan), `scan_document_keys`
   enumerates documents (that scan plus a key-only scan of the segment slot,
   merged in memory, no point read); materializing is a point read's job —
   `get` over `(parts::Row, parts::Value)`. The Parquet backup carries both
   halves as well — the typed columns plus the `variant` column for the open
   half — so a segment-only document restores as one instead of gaining an
   invented row of defaults.
10. **The write verbs take `&self`; exclusivity comes from the type, not the
   borrow.** Building a write set is `&self` work — the batch carrier is a local
   value, and a batch is already a read-through writer (its pending ops sit in a
   `RefCell`), so `commit_batch` takes a shared store handle too. The engine APIs
   behind it are all `&self` (`fjall`'s `db.batch()`, redb's `begin_write()`,
   slatedb's `write()`), and the remote engines already hold their transport
   behind `Rc<RefCell<…>>`. What a merge arm's read-modify-write actually needs is
   that no second writer interleaves; that is the collection being `!Sync` —
   the epoch counter, the one piece of mutable state a write touches, is a
   `Cell`. One owner per collection, checked at compile time, and no verb needs a
   `&mut` binding to be called in a row.

## Why not

- **Keep the slot-split verbs alongside the new ones.** Two ways to write one
  document, one of them misnamed (`put_document` behaved as a merge) and half
  the atomicity. The cost of keeping them is that every future reader has to
  learn the layout before choosing.
- **Generate a setter per declared field.** One API surface per field (a
  1000-field document becomes 1000 methods), and each setter is a
  read-modify-write of the whole payload anyway — exactly what the merge arm
  does with a name. Struct-in / struct-out is smaller and faster.
- **Let the merge arm keep the typed arm's face contract (leak the old
  entry).** The typed arm is the one write that does not read the row first,
  so it is the only one that can leave a stale face; the map arms read the
  stored row and sweep it. Two arms must not have two face lifecycles — hence
  the typed arm is named for what it is (the struct door, the fresh-row fast
  path) and carries no whole-document claim.
- **Reject a value whose kind mismatches the declaration here.** `from_map`
  never falls back to the default (`_ => #dflt`) — the blast radius was the
  reason it is its own change, not a reason to skip it.
  The rule is presence, not the value: an ABSENT name takes its declared default
  (the append-only evolution rule), while a name the map CARRIES with another
  kind, or a value that does not fit the declared width, comes back as
  `okm_core::Error` — the map arms return `Result`, and nothing is written
  when they refuse (ADR-0037).

## Consequences

- One commit per semantic write: a crash cannot leave the primary entry
  landed while its faces and ledgers are missing. `write_commit_test` locks the
  op counts — 3 for an insert, 4 for an overwrite, +1 when a previous face must
  be deleted, +1 per slot-1 entry.
- Callers stop choosing slots. An external map (HTTP body, decoded Parquet row,
  host-language dict) writes with `put` — the map payload selects the merge
  arm, the one-element tuple the replace arm — and reads with `get` parts or
  `fetch`.
- A dynamic-only document answers: the old `get_document` returned `None`
  whenever the primary entry was absent, hiding the segment;
  `get::<(parts::Row, parts::Value)>` answers `(None, Some(object))` and
  `fetch` answers the map.
- Cost: a both-halves point read costs two point reads (row + segment) plus
  the vocabulary lookups its dynamic names need; the merge arm adds the row
  read only when its map names a declared field, and loads the vocabulary only
  when it names a non-declared one.
- The dynamic side reads per ARM, not per verb: a map of dynamic names never
  reads the row, a map of declared names never reads the segment, both kinds
  read both. `scan` stays — it is an access-method read, not a point read.
- `DynamicCollection` (okm-core, ADR-0076) keeps its own surface (it does not
  wrap the typed assembly point) and carries the same one-`put` shape on the
  whole document, with its replay committing one `Batch`. Its plan surface
  emits one op list per document (`plan_merge` / `plan_replace` / `plan_purge`
  → `PlannedWrite`: row ops, segment ops and the path-index sweep), so a
  remote plan stays one replay.
