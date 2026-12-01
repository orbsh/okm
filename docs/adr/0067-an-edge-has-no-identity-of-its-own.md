# 0067 — An edge has no identity of its own

Status: decided 2026-11-14, implemented — including the boundary-only handle registry (`0x10`/`0x11`, `model/handles.rs`). Supersedes the `edge_id` part of ADR-0017 §1 and narrows ADR-0066's member rows.

## The decision

An edge is identified by `(src, predicate, dst)`. There is no edge number: nothing to allocate, nothing to preserve across a restore, nothing for a caller to remember.

The identity is fully determined because every part of it is already fixed:

- `src` and `dst` are `NodeRef` = `[ns 2B][pkey]`, and every node collection has its own ns by rule (one ns per entity class, never reused) — the ns is the collection tag, so two collections cannot collide.
- The predicate is a vocabulary id (`Vocabulary::<u16>` behind the `0x04`/`0x05` faces), assigned by the declaration, not by the writer.
- Node keys are fixed-width integer encodings, not strings, so the whole tuple is a fixed shape.

The tuple is what the PUBLIC surface speaks. Inside the store, edge keys carry the graph's own 8-byte handles instead of refs (`[src_h][pred][dst_h]`, eighteen bytes), and the handle registry below resolves them at the boundary.

## What this changes

`0x06` stops being an index that points at an edge and becomes the edge: `[ns][0x06][src_h][pred][dst_h] -> payload`, the same row that already had to exist for traversal. `0x07` stays the reverse face and stays empty. Cluster member rows and the edge-to-cluster index carry the tuple instead of a number. `Decl::edge_at`, the edge-number issuer, and the "preserve the number across a restore" rule all disappear.

Two things this buys beyond fewer concepts:

- Writing the same edge twice is writing the same row. Idempotence stops being a claim in the docs and becomes a property of the key.
- A cascade delete can no longer orphan an edge whose number was reused, because there are no numbers to reuse.

## The multiplicity question

Someone will ask how to record "the same pair, the same relation, five times" (five contracts, five clicks). The answer is that those are not five edges: the payload is a `Variant` (`okm-value/src/value.rs`), which holds an array, and the array is read, replaced and appended to atomically as one value. A conflict hook makes the append explicit: `on_edge_conflict(|old, new| { old.extend(new); old })`.

That is also why this ADR could not have been written before the hooks existed. With a mutator closure that only saw the stored row, multiplicity had nowhere to live except duplicated structure.

## The compact graph-internal id: priced, and taken as the registry

A dense `u64` per node, with `(ns, pkey) -> gid` and `gid -> (ns, pkey)` beside it, makes keys shorter: `NodeRef` is 10 bytes for a `u64` key versus 8, and an edge's tuple appears in two to four keys, so a node pays for its mapping rows inside two to three edges. This is the shape the handle registry below ships — two rows per node in the CORE band (`0x10`/`0x11`), not Extension subkinds, because the registry is the graph's own structure.

The read-side cost the option was once deferred for is paid by the boundary rule: a hop still reads no row (`far` is the handle and traversal stays in handles), and a reference is resolved once per result, or in bulk — handles are issued monotonically, so a sorted set of results is one range scan over `0x10`. The lifecycle cost is accepted as bounded waste rather than reference counting: a handle outlives its last edge, nothing reclaims it, and `2^64` makes that a space question, not a correctness one.

The space trade, stated so it can be re-measured rather than re-argued: a tuple costs `2 + key + 2 + key` bytes; the ordinary case is a composite identity such as `(u32, u64, u32)` — sixteen bytes — which makes a tuple thirty-eight and a handle eighteen, less than half, four times per edge (`0x06`, `0x07` and the two predicate faces). A bare `u64` key gives twenty-two against eighteen, where the saving is small. The registry's two rows per node (roughly fifty bytes together) are paid once per node rather than per edge: a sixteen-byte composite key breaks even at a degree below one, while a bare `u64` key needs a degree of three or four before it wins on space alone.

## Other ways to shorten a key, cheapest first

1. **ns as a set ordinal.** The `#[ok_nodes(..)]` list is a closed, compile-time known set, so a member table's ns can be written into edge keys as a one-byte ordinal instead of two bytes of ns. Saves two bytes per endpoint occurrence, costs nothing at run time, and keeps the key deterministic. It trades the "ns is the collection tag" property for "ordinal is the collection tag inside this graph", which is why it is not free: two graphs can no longer share a key layout by accident, and a reader needs the graph declaration to interpret an ordinal where it used to need nothing. (The handle registry buys the same saving without the trade: a handle carries no ns at all.)
2. **Predicate width.** `u16` becomes `u8` only if the vocabulary is capped at 256 labels. Worth it only for a graph known to stay small; the cap is a declaration-time decision, not a runtime check.
3. **Nothing else, honestly.** Prefix compression in the storage engine already removes the repeat: rows under one `src` are adjacent, so their shared prefix is stored once per block. What remains expensive is the differing suffix and the comparison cost, not the disk bytes. Varint keys would save bytes and destroy the ordering the faces depend on, unless an order-preserving variant is used — at which point the saving is a byte or two on the widest keys only.

## Splitting a tuple that has variable-width segments

`[src][pred][dst]` with no edge number leaves a key whose first and last segment have widths the reader does not a priori know. Three encodings were weighed.

**Length in front** (`[ns][len varint][pkey]`). Parse left to right: read one self-delimiting reference, skip the two predicate bytes, the remainder is `dst`; validation is "a strict parse must consume exactly the key". Cost: one or two bytes per hop, and ordering within a `(src, pred)` group is length-first, not value-first.

**Length in the tail** (`... [len_src][len_dst]`, fixed width, read from the end). Ordering starts with content, and adjacent rows share a longer prefix. Costs: the lengths must be fixed width (a per-key ceiling of 255 with one byte), range bounds have to carry the tail, and the "a key that prefixes another" case flips order — the shorter key's length byte is compared against the longer key's next content byte, so short-before-long only holds when the length happens to be smaller. Value ordering through a prefix relation is therefore not reliable.

**No length at all.** This is the one that matters, because it follows from the model rather than from an encoding trick: every collection's key is already fixed width (`KeyEncode` emits a fixed byte count per declaration), so a fixed-width identity makes both length fields redundant. A `NodeRef` is `[ns][pkey]` with NO length; `[ns][pkey][pred][ns][pkey]` parses by width alone, sorts by value, and costs nothing per hop. Inside the store the handle makes the width fixed regardless of the member key's width.

The corollary is a constraint worth stating once: a table that wants to appear in a graph must have a fixed-width key. Variable-width fields (`Str`, byte strings, anything length-encoded) may still be indexed inside a collection; they are refused as graph member identities. Where a variable key genuinely must participate, the honest options are to pad it to a declared width (right-padding preserves lexicographic order if the pad byte sorts low) or to accept a hash identity and its collision check — not to smuggle a length into every key.

## The graph's own identity: a boundary-only handle

The tuple identity is what the surface speaks. Inside the store the graph carries its own handle: a dense `u64` per node, issued when a node first appears as an endpoint, resolved to `(ns, pkey)` only where a caller, a collection read or a delete needs the real reference (`model/handles.rs`).

Two **fixed faces** — one byte each, adjacent, right after the cluster faces
(`0x0A`–`0x0F`), neither of them in Extension (`0x1E`):

    0x10  handle -> node   [ns][0x10][handle u64]         -> [node_ns 2B][pkey]
    0x11  node -> handle   [ns][0x11][node_ns][pkey]       -> [handle u64]

The direction IS the face number, so no key carries a discriminator byte. The
node-cluster faces (`0x12`/`0x13`, ADR-0068) sit after the registry that defines a
handle. The allocation cursor (the next handle to issue) is the bare prefix
`[ns][0x10]`, legal because every real entry of that face is exactly eight bytes
past it; a reader tells cursor and entry apart by length.

Traversal faces keep the same counts and the same slots; their interior is handles: `[src_h][pred][dst_h]`, eighteen bytes regardless of how wide a member table's key is. Nothing else is stored in the row but the edge's payload — the opposite endpoint does not need to be duplicated into the value, because the handle is the graph's own identity and resolving it is what the handle face is for.

What it costs and what it buys:

- Space. The tuple-versus-handle arithmetic is in the priced trade above; the registry is what makes eighteen bytes the interior of every traversal entry.
- Registry. Two rows per node, roughly fifty bytes together, paid once per node rather than per edge.
- Reads. A hop reads no row, because `far` is the handle and traversal stays in handles. A reference is resolved once per result, or in bulk: handles are issued monotonically, so a sorted set of results is one range scan over `0x10` (`Graph::node` / `Graph::nodes`).
- Writes. One handle lookup per unique endpoint in a fragment, plus the two rows and the cursor on first sight — all in the fragment's own batch, so a refused fragment leaves no handle behind.
- Lifecycle. A handle outlives its last edge only as waste; the alternative is reference counting, which is a resource the model does not otherwise have. Waste is bounded by the number of nodes that have ever had an edge, and a handle space of `2^64` makes it a space question, not a correctness one. Compaction, when it exists, reissues from zero.

Ordering is issue order, not key order: a range over handles is a range over "when this node first appeared", which no face may rely on for value ordering. That is why a handle can never serve as a key-order proxy, and why the graph's own faces never claim to be sorted by node key.

## Nothing local leaves the store

A handle is an access structure, not data. It is derivable from the identity, so it is never written to an export: not to the lake, not to parquet, not into a Python dict. A round trip is asserted by the tuple, never by a handle, and a handle table may be allocated in any order after a restore — the only stable property is that within one store handles are monotonic and never reused.

The same rule covers every interned code. A vocabulary entry exports as its **label**, not as its number: the ids are local to a store's vocabulary and a restore re-interns them, in whatever order the target's own allocation produces (ADR-0062 already rules that the label is the identity and the id is local).

The reason is not purity. Local codes are what a store does to make its own access cheap; an export exists to be read by something else. A columnar format carries its own compression, and a columnar reader has the whole column in view — it belongs in the dictionary, the run lengths and the encodings that fit the actual data, not in a narrow integer whose value means something only to the store that minted it. Exporting labels and tuples keeps the file self-describing and lets the storage engine compress better than any per-value choice we could make at write time.
