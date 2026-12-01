# 0041 — The Graph's Faces Carry Both Endpoints

> **Languages:** [English](0041-graph-faces-carry-both-endpoints.md) (primary) · [中文](0041-graph-faces-carry-both-endpoints.zh-CN.md)

**Status:** Accepted (2026-10-27); implemented. The pairing rule stands; the
`edge_id` suffix it was written with is ADR-0067's now — an edge has no number,
`0x06` IS the edge row, and the identity is `(src, predicate, dst)`. The face
numbers below are the current band (ADR-0030); the cluster and node faces beside
them are ADR-0066/0068's.

## Context

The problem this decision solved: the edge collection's faces each named ONE
endpoint, so the pair was not addressable. "Is this assertion already in the
graph" — the question a write path asks before it writes, and the question a
re-reading pass asks every time it re-reads a span — could only be answered by
scanning the source's entire out-degree under that predicate and filtering the
destination in memory. On a hub (a member node, a task node) that is the hottest
and worst-shaped read in the store. A predicate-only face was also a
denormalized copy of what a predicate-leading face's prefix already yields.

## Decision

**1. Every face carries both endpoints, in traversal order — and `0x06` is the
edge itself.**

```text
0x06  edge row        [ns][0x06][src_h][pred][dst_h] -> payload   (authority)
0x07  in-edges        [ns][0x07][dst_h][pred][src_h]              (derived)
0x08  predicate+out   [ns][0x08][pred][src_h][dst_h]              (derived)
0x09  predicate+in    [ns][0x09][pred][dst_h][src_h]              (derived)
```

`src_h`/`dst_h` are the graph's boundary handles (a dense `u64` per node, issued
when a node first appears as an endpoint; the registry's forward face `0x10`
maps handle → `[node_ns][pkey]`, the reverse `0x11` is derived). Adjacency is
preserved because the traversed endpoint still leads; the pair is additive.
`(src, pred, dst)` is addressable on 0x06 — and since ADR-0067 that key IS the
assertion identity, with the payload as its value: writing the same edge twice
is writing the same row, idempotence as a property of the key. The three mirrors
are pure derivations of 0x06.

**2. There is no separate predicate index.** Scanning 0x08 by its bare
`[predicate]` prefix returns the whole edge set of that predicate. It is a
prefix scan, not an intersection: deriving "all edges of P" by intersecting the
predicate's edges with a node's edges would re-do the work the index exists to
skip, and `edges_of_predicate` is a real query (`MATCH ()-[r:P]->()`), not a
convenience.

The cost is bytes, not entries: each mirror suffix carries two endpoints and a
predicate where a single-endpoint face carried less.

**3. The suffix rule follows the prefix, and no suffix is an edge number.**
After a single node the entry's suffix is `[pred][far handle]` — exactly ten
bytes (`parse_predicate_far`), so a suffix of another width belongs to another
layout and is refused, not guessed. After the full tuple the prefix has consumed
the whole identity: on 0x06 the suffix is empty and the value is the payload.
An edge has no number (ADR-0067): nothing to allocate, nothing to preserve
across a restore, nothing for a caller to remember.

**4. There is no `edge → endpoints` face, and that is deliberate.** The edge row
on 0x06 already carries both endpoints and the predicate in its key
(`get_edge` / `edge_row` decode the tuple; the member check is that both
endpoints belong to this graph's closed `#[ok_nodes]` set, `ForeignEndpoint`
otherwise). A face keyed `[edge][head][tail]` would store the row's own data a
second time, and its key order would destroy adjacency — you cannot scan by
head when an edge identifier leads. What the store owes is a verb
(`edge(key)` reading the row), not a face.

**5. The traversal band is compact: 0x06–0x09.** The faces beside it have their
own owners: the cluster-kind vocabulary 0x0A/0x0B, the cluster row 0x0C and its
edge members 0x0D, the derived child index 0x0E and edge→cluster index 0x0F
(ADR-0066), the handle registry 0x10/0x11, the node members 0x12 and node→cluster
index 0x13 (ADR-0068). The vector snapshot is a subkind of the extension face
0x1E, a droppable cache whose header magic and version are checked before
anything is decoded. The full band is ADR-0030's table.

**6. A store written under another face set is reindexed, not read.**
`Graph::reindex(chunk)` rebuilds every DERIVED face (0x07/0x08/0x09) from the
edges on 0x06 — the authority — and sweeps the retired numbered-edge primary
slot that an older build wrote. `chunk` bounds the ops per commit
(`usize::MAX` is the single-commit shape); a reader running DURING the rebuild
sees a half-built face, so the operator contract is a window: do not read while
it runs. The edge rows themselves — the only thing that cannot be rebuilt — are
never touched. Face-set drift in general is ADR-0048's: the declaration carries
a fingerprint of its faces, the meta row is stamped with it, and
`faces_status()` answers Match / Stale / Unknown.

## Consequences

- **The assertion identity is one seek** (`edge_at`, `out_edges_to`), whatever
  the source's out-degree. A duplicate check is an exact lookup, not a scan and
  a filter.
- **A re-reading pass is harmless.** A pass that reads an overlapping span writes
  the same facts again, and they land on the row that already stands — the same
  key, the same identity.
- **An edge write puts one row and three mirror entries; a retract deletes
  four.** The mirrors are derived, so a rebuild can always reproduce them from
  the row.
- **`edges_of_predicate` pays bytes.** Same entries, longer keys; the predicate
  scan reads two endpoints per entry it skips past.
- **Suffix widths fail closed.** A reader that expects the ten-byte
  `[pred][far handle]` suffix finds nothing rather than garbage when the width
  differs — the same direction the fixed-width decoder always failed in, and
  the reason the pairing helper and the plain helper are separate functions.
- **`reindex` is chunked and has no clock.** It commits at most `chunk` ops per
  batch, so a large store rebuilds without one giant commit; it is still an
  operator window, not a background walk — the face fingerprint (ADR-0048) is
  what tells an operator a rebuild is owed.

## Related records

ADR-0017 (the graph edge), ADR-0030 (fixed faces and counting families),
ADR-0067 (an edge has no identity of its own — the successor of the `edge_id`
suffix), ADR-0048 (a derived face carries the declaration's fingerprint),
ADR-0066/0068 (the cluster and node faces beside the traversal band).
