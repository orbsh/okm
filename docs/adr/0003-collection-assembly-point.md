# ADR-0003: Collection as the sole assembly point; no KvRecord macro

Date: 2026-09-06
Status: Accepted; implemented — `save_into` is the cross-collection atomic path (`Collection::save_into` and the graph encode the full write set into one `Batch`, committed by `VirtualStorage::commit_batch`).

## Context

The original design had three macros: `KeyEncode` (key side), `ValueEncode` (value side), and `KvRecord` — an assembly-layer macro binding a key struct and a value struct into one record type with generated access methods (`#[kv_record(key = K, value = V)]` on a unit struct).

The rationale for a separate assembly macro was that key fields and value fields have different physical destinies (byte-ordered encoding vs serialized blob), so forcing them into one struct with attribute-based partitioning would blur semantics.

## Analysis

Binding key and value types does not require code generation at all. `Collection<S, E>` — a struct generic over the engine and the edge/record type — achieves the same with plain trait bounds:

- The binding is a type parameter, not generated code; nothing needs to be "expanded".
- A third macro means a third item to maintain, worse IDE diagnostics, and a redundant indirection the type system already provides.
- The original motivation (avoiding mixed key/value fields in one struct) is preserved by the two-macro split itself: key side uses `KeyEncode`, value side will use `ValueEncode` ([ADR-0004](0004-value-side-and-wrappers.md)); the assembly point consumes both via bounds.

## Decision

`KvRecord` is dropped. `Graph` has edge-only duty; node rows assemble in `Collection<S, K, R>` — a plain generic struct, still no assembly macro. Query methods are generated onto the endpoint types (e.g. `user.get_session(&edges)`), not onto a record marker type. The row macro's motivation is index declaration and the single-source field list, not binding, so the no-`KvRecord` conclusion stands.

Atomicity note: a relation write performs the forward+reverse double write as one logical operation (a relation is an ordinary collection, ADR-0051); true cross-collection atomic writes remain an engine-level property (one WAL commit over a shared batch) and stay on the engine side when needed.

## Cross-collection atomic commits (mechanism note)

Two collections each calling `commit_batch()` produce two independent WAL commits — so any pair of rows that must live or die together across collections (a relation plus a counter, say) needs one commit. Atomicity across collections is an **engine-level property** (one WAL commit), not something the collection layer can synthesize; the mechanism is to return to the engine handle and let collections fall back to what they are good at — encoding only:

```rust
// two collections share one engine-level batch
let mut batch = Batch::new();
users.save_into(&mut batch, &user_key, &user_value);
counters.save_into(&mut batch, &counter_key, &counter_value);
engine.commit_batch(&batch)?;                             // one WAL, atomic

// division of labor:
// single-collection routine write → internal buffer via save + commit (convenience path)
// cross-collection atomic write   → save_into into a shared batch + commit_batch (consistency path)
```

`save_into` encodes into an externally owned batch without touching the internal buffer; the two paths do not interfere. No "shared buffer" variant is offered — that would only move the batch elsewhere; atomicity still comes from one engine commit.

`Batch` is the carrier; `Collection::save_into` and the graph's edge encode the full write set (primary + declared faces / forward + reverse) into it; `VirtualStorage::commit_batch` commits — the default replays the op list, fjall overrides with its native cross-keyspace batch (one real WAL write). The carrier is the engine-agnostic `Batch` (bytes + op spans), not the engine's raw type — encoding stays storage-free, engines opt into their native batch at commit. save_into bypasses put's semantic hooks (reduce folds, subscribe emission, overwrite unfold) by design: it is the encoding surface; rows in reduce/subscribe groups go through `put`/`upsert_with`.

The graph's fragment verb follows the same division: `Graph::replace` is `replace_fragment_into(&mut Batch, Fragment)` plus one `commit_batch`, so a caller whose own documents must live or die with the replacement hands over the batch instead of watching two commits. k10r is that caller — a merge moves the loser's edges and purges the loser's entity row and vector, and two commits there left a window in which the rows outlived the edges that named them (2026-12-01). The plan is computed against committed state, so a caller's ops go into the batch AFTER the encode.

**Convenience path**: the routine writes own that internal buffer themselves instead of issuing one engine call per op. `Collection::put` builds one `Batch` holding the primary entry, every declared face, the embedded children with their own faces, the releases the old document dropped, the reduce fold/unfold RMWs and any vocabulary growth, then commits it once; `purge` and the whole-document write arms (`put` with its merge/replace payloads, ADR-0035) follow the same rule. The reduce RMW reads through a `BatchStore` (ADR-0031's read-through adapter), so a fold sees the writes the same batch already produced — the op order is unchanged, which is why the semantics are. Two consequences worth naming: call count drops from N to 1 per semantic write, and the write becomes atomic under a crash (the row, its faces and its ledgers commit together or not at all) rather than only under the single writer. Ordering against subscribe emission is unchanged — the event still fires after the commit.
