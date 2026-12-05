# 086 — A face that would land identical is not written

**Status:** Accepted (2026-12-05)

## Context

A write's access-method entries — the faces — are a pure function of `(key, payload)`. `Collection::put`
on an existing row therefore computes a set of entries that is largely the one already in the store:
change one non-indexed column and every index entry comes out byte-identical, because neither its
segment nor its `includes` reads that column.

Writing them anyway costs three things. The engine stores a second version of the same bytes, which on
an LSM becomes garbage that compaction has to reclaim. The changelog records an op for a value that
did not change. And the write path pays a commit-sized cost for a row that changed one field: the
bench's `update` arm — one non-indexed column rewritten on 100 000-row corpora — was 5.88 µs on fjall,
against 11.5 µs for SQLite, which leaves an untouched index alone and says so in one word.

`put` already reads the replaced row: the reduce fold/unfold discipline needs it (ADR-0008). So the
comparison needs no read of its own.

## Decision

Keep the replaced row's bytes, derive its faces into the buffer the RMW path already has
(`entries_prev`, ADR-0074 §3), and write only the entries whose bytes differ. Insert (`prev` absent)
takes the previous path unchanged.

Nothing else moves. In particular **the stale-face question stays where it was**: a write that changes
an indexed value still leaves the old entry dangling and `purge` is still the verb that removes it.
That asymmetry is visible in the tree — `save_with_prev_into` deletes the faces the new row no longer
produces, `put` does not — and folding one into the other is a SEMANTIC decision about whether a scan
may see an entry whose row no longer matches it. This ADR does not take it.

## Interface

None. The typed write, the `*_into` writes, the reads, the errors and the subscribe events are
unchanged. The one observable difference is in a derived stream: a rewrite that changes nothing in a
face appends fewer ops to the changelog. A sink replaying those ops ends in the same state, because
the op it no longer sees would have written the bytes that are already there.

## Measured

`rows_100000/okm/update`: 5.88 → 2.97 µs (−45 %) — the two indexes that read only `org_id`/`status`
are skipped, the covering index whose `includes` carries `amount` is still written, and the primary
entry still is. The insert path (`load_rows_100000/okm/row_at_a_time`) is 7.18 µs against 6.97: no
faces to skip, so within the noise of a re-run.

## Rejected

**Skip the whole write when the payload is identical.** Narrower, and it misses the case that actually
happens: one non-indexed column changed, every face unchanged.

**Hash the two face sets and compare digests.** The sets are three to five entries; a linear compare of
the bytes is free and has no collision story to tell.

**Compare against the new row's own re-encode of the old payload.** That is the same computation with
an extra buffer: the old payload is already in hand, and `entry_layout` — one producer per table
(ADR-0076 §1) — derives both sets, so they are comparable by construction rather than by convention.