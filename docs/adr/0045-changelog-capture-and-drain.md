# 0045 — The change log: capture at the commit boundary, drain out of process

> **Languages:** [English](0045-changelog-capture-and-drain.md) (primary) · [中文](0045-changelog-capture-and-drain.zh-CN.md)

**Status:** Accepted (2026-10-28); implemented in `okm-core::changelog`. Capture
lives at the store boundary (`ChangelogStore`, ADR-0056 §2): each commit's frame
is staged and appended only after the engine returned `Ok`, a multi-table batch
is split by key header, segments seal by rename, and the declaration rides every
segment header and the store's meta row (ADR-0074) — there is no sidecar. The
readers a drainer needs are here (`read_sealed`, `read_open_tail`,
`sealed_segments`); a `baseline` segment kind carries a table's state at one
moment (ADR-0056 §3), and replay is the migration consumer (ADR-0075). The drain
itself is out of process by decision and belongs to its consumer, not to this
crate. What does not change: commit first, append after, at most once, the log
is a hint.

## Context

The proposal was to record every write at the storage layer, accumulate by time
and count the way a rolling log does, and turn the accumulation into Iceberg
files once it is big enough. Counting and rotation are the easy half; six facts
about this codebase decide what the record can be and where it may live.

- **The storage boundary is bytes and nothing else.** `VirtualStorage` speaks
  `put`/`get`/`del`/`scan_suffix`/`scan_range`/`commit_batch`; slot meaning lives in
  `model/index.rs`, and reading a payload back needs the declaration. A capturer
  at that boundary sees physical ops, not rows.
- **One semantic write is one `Batch`, and the batch is more than rows**: the
  primary entry, one entry per declared face, embedded children, the reduce
  fold/unfold, vocabulary growth. Index and reduce entries are derived state, and the
  export contract already excludes them. A relation table's rows need no
  exclusion: since ADR-0051 a relation is an ordinary collection, so its row is a row.
- **The subscribe sink cannot carry it.** Emission is best-effort by contract,
  and `save_with_prev_into` deliberately emits nothing (ADR-0031 §5) — so
  the map arms of `put`, `purge` and every cross-collection batch write would be
  invisible.
- **`epoch` is in-process.** It orders writes inside one process lifetime and
  cannot address anything durable.
- **A key's time is the application's declaration.** okm keeps no implicit
  timestamp anywhere; keys are fixed-width and `KeyEncode` rejects `String`. So
  "everything newer than T" is not a question every table can answer, and a
  scan-based delta only exists for tables that lay their key out to allow it.
- **The engines are the wrong shape for a queue.** fjall/slatedb/redb are LSM or
  B-tree stores: appending and then deleting in key order maximizes compaction
  churn, every record carries per-entry overhead it does not need, and
  truncation costs one delete per drained entry.

## Decision

**1. The capture point is the store boundary — `ChangelogStore::commit_batch`.**
A `Collection` assembled over a capturing store commits every semantic write
through it (the private `commit` funnel behind `put`, `purge`, `upsert_with`),
and a batch writer that commits through the same store is captured the same way
(`Collection::commit_batch`: stage, commit, append, one path). ADR-0031 §5
already says a batch writer's events are its own concern; this is how it
discharges that. Filtering happens in memory before the commit; the append
happens only after the engine commit returned `Ok`. Not the subscribe sink
(ADR-0031 §5), and not a per-collection hook a second assembly path could
forget.

A batch may carry another table's keys; a log directory belongs to one header, so
the store splits one commit per header and each table's log gets its own frame from
the same commit — no table's writes are lost, and none of them describe a write the
engine refused.

**2. One committed batch is one frame, encoded by `okm_wire::OpFrame`.** That is
the encoding the remote path already uses (`write_batch` over the batch's op
spans, keys and values opaque). A file is a byte stream, so the writer adds the
one thing the codec deliberately does not carry: an outer length prefix. No
second format, and vocabulary growth needs no record of its own — it is already
an op in the batch.

**3. The filter is a truth ALLOW-LIST, compiled per declaration, and it fails
closed toward the lake.** `TablePlan` carries one bit per slot (`0x0000`–`0x00FF`,
set = the log carries that slot); the counting families above the bitmap are
answered by `changelog::side_of`, the single place the split is written — the
drainer reads the same answer instead of matching on the numbers again. Carried
(the truth an export replays): primary `0x00`, dynamic segment `0x01`, field-name
vocabulary `0x02`/`0x03`, predicate vocabulary `0x04`/`0x05`, cluster-kind
vocabulary `0x0A`/`0x0B`, the cluster row `0x0C` and its edge members `0x0D`
(ADR-0066 — a grouping is an assertion, not a derivation), the edge row `0x06`
(ADR-0067 — the edge IS a row, payload and all), the handle registry's forward
face `0x10`, a cluster's node members `0x12` (ADR-0068), and BOTH directions of
every declared categorical vocabulary (`0x2nnn`/`0x3nnn`, ADR-0032 — the payload
stores ids, so the labels are truth, not decoration). Dropped (derived — a
reader rebuilds them by replaying the truth through a write path): declared
indexes `0x4nnn`, reduces `0x5nnn`, lead faces `0x6nnn`, the graph's traversal
mirrors `0x07`–`0x09` (`Graph::reindex` rebuilds them from the edge row), the
child index `0x0E` and edge→cluster index `0x0F`, the handle reverse `0x11` and
node→cluster index `0x13`, the extension face `0x1E` (the vector snapshot is its
subkind), table meta `0x1F`, and **bare-face keys** — a key whose length is the
header plus the slot width is a face-level singleton (the vocabulary allocation
cursor, the table's meta row), and no row ever has that shape. Anything
unrecognised is dropped too: a log that is visibly incomplete can be repaired by
a reconciliation scan, a lake that quietly holds derived state cannot. Faces are
allocated in code (ADR-0030/0033), so adding one is a code change, and `side_of`
is the required part of that change — the bitmap compiles from it, so the two
answers agree by construction.

**4. The log is files, not a face and not a second engine.**
`<root>/<header hex>/<nnnnnnnn>.partial` while it is being written, renamed to
`.segment` on seal — the extension names the artifact, not the transport (`.log`
reads as an application log, which this is not). Rotation on
bytes and on wall clock. Written here and not in the keyspace because the three
costs invert: a plain append is 1x bytes with no per-entry overhead, reclamation
is `unlink` of a whole segment instead of one delete per drained record, and the
hot keyspace's compaction budget is untouched.

**5. The address is `(segment, offset)`, so there is no producer counter.** The
next segment number is the highest name in the directory plus one; the offset is
the append position the writer already holds. No reservation, no hi-lo blocks, no
sequence holes to reason about, and a sealed segment's name is the durable fact
that it is complete.

**6. Order is commit, then append. The guarantee is at-most-once, and never a
phantom row.** A crash between the two loses the tail; the lake is then missing
rows the store still has, which a reconciliation scan repairs. The other order
would put rows into the lake that the store never accepted — a lake that
disagrees with the store is worse than a lake that lags behind it.
`sync_data = true` narrows the hole to one append and never changes the failure
class.

**7. Nothing in core owns the schedule, and the write side has no reader.**
No timer, no executor, no background
thread — the same rule the event layer already follows (`subscribe.rs`: the
sink is whatever the caller registers). okm provides the writer, `seal`, and the
segment reader. A store with the changelog on appends, rotates, and
otherwise forgets the file; the drain, the export window, the reconciliation scan
and the lake write belong to the process that owns them.

The reading side never opens the store — it opens a directory. So it can be
another process on another machine, fed by whatever moves files (a copy, an
object-store sync, a queue of blobs): a sealed segment is immutable, and the only
two invariants across the boundary are "a `.segment` never changes" and "nothing
is deleted before its consumer's watermark passes it".

**8. Watermarks live where the consumer's commit lives.** One consumer: the act of
committing window W to the lake IS the watermark — a second file kept in step
with it would be a second truth. Several consumers: one small file each,
replaced by atomic rename, never edited in place.

**9. The declaration rides the log.** Names are recoverable because the
vocabulary faces ride along; types and key layout ride too — every segment
header carries the `CollectionSchema` bytes that wrote it (FORMAT=3, ADR-0074
§2), and the store's meta row holds the same per generation. The schema carries
`key_len` and `key_fields` with their offsets and widths, the hot/cold field
lists with tags, `layout_version` and the slot map — the same facts the typed
Arrow bridge builds its columns from. Sufficient **as a declaration**: the value
side has to agree with it. The wrapper kinds are where a value-only dispatch
goes wrong — they are not "an integer", they are a prefix-monotonic varint, a
fixed-point i64 and a 4-byte biased u32 — so the codec dispatches on the field
kind and hands over the LOGICAL value (it applies `Quant`'s precision and
`Offset`'s base, both of which the schema carries), locked against the derive
byte for byte by `dynamic_cross_test`. A column builder can be built on the
decode rather than beside it.

**10. This is not a third event mechanism.** The event layer is `reduce` and
`subscribe` (ADR-0008). This is an entry in the write set plus a file: no
callback, no declaration surface, no delivery promise beyond the ordering in §6.

**11. The switch is the store, not the declaration.** `ChangelogStore::new(inner,
config)` turns capture on for everything above it; WHICH tables are exempt is a property
of the declaration — `Document::CAPTURED` is true by default, `#[ok_uncaptured]` opts a
table out, and the choice travels as data in the table's meta row, compared at attach
(ADR-0074). There is no assembly-time registration verb to forget: `Collection::open` is
the only way in, and it attaches (ADR-0078). A derive attribute for the store-wide switch
would make a deployment policy a breaking declaration change, and the switch is the same
kind of decision as engine choice. No cargo feature: the writer needs no dependency, and
the cost when off is one `Option` check per commit.

**12. The record carries the key AND the value.** A put stages both byte strings
(`stage_spans` emits an `OP_PUT` with key and value); a removal stages the key
(`OP_DELETE`). History rides the log — every version as committed, not just the
last write — and a reader reconstructs a row from the record without opening the
store. The log is self-sufficient for replay and for columns; the store is not
on the drain's read path.

**13. okm produces a window, not a table format.** The output side of this
mechanism is a sealed set of Parquet files plus a manifest of what the window
holds (`<stem>.manifest.json`: the segments it covers, the layout version, the
row count and the columns with their Arrow types — written before the watermark
moves, so a window is never half-described). The declaration the columns are
built from rides the segment headers. The three layers are distinct: the store
produces self-describing segments, the drainer groups N sealed segments into one
window (the window's size is the DRAINER's policy, because the sink decides its
own file target), and the adapter loads windows into a table format. Iceberg,
Delta and whatever replaces them are
adapters ABOVE that, in their own crate and their own process: each ingests
"Parquet plus a manifest", so the adapter owns the catalog, the snapshot log and
the delete mechanism, and a deployment that wants no lake pays for no lake.
What must not vary with the format is the semantics — a window is an append of
rows as they were committed, a current-state view needs compaction (rewrite) or a
sink that can express deletes, and no sink may buy itself a cheaper capture by
weakening the ordering in §6. Otherwise "format-agnostic" turns into one crate
per format with different guarantees.

An adapter needs three things from a sink and no more: it can hold the key
columns, it can reach "current state" somehow (a native upsert key, delete files,
or periodic compaction), and it can hold the dynamic segment — natively as a
variant type, or degraded to a JSON string under a mapping okm writes down ONCE
(Binary as base64, `Int`/`UInt` kept as numbers, lists and maps as arrays and
objects). Which of the three a sink offers is the adapter's business; the
mapping is not, or every third-party adapter invents its own dialect.

## Rejected

**A face in the table's own keyspace.** The cheapest
to wire — capture is already a batch write, so it commits atomically with the row
— and the most expensive to run: the record pays LSM per-entry overhead, is
rewritten as it moves levels, needs a tombstone, and is compacted away, so a
useful 30-byte record can cost several times that in write amplification; and
truncation is one delete per drained record, which doubles a stream that exists to
save writes. Capture and store are separate decisions, and tying them to get
atomicity buys the wrong half.

**A second local engine instance.** It moves the churn out of the hot keyspace and
stops there: it is still LSM (same per-entry overhead, same compaction), it adds a
second WAL and therefore a second durability domain — a commit that lands in one
and not the other is either a hole or a phantom — and `VirtualStorage` has no
log-structured implementation to point it at.

**The log as the system of record** (append and `fsync` before the commit). It
makes the file authoritative, and then okm owns recovery: an undo/replay of
un-drained records on open. That is a second WAL in front of engines that already
keep one, and it would be the real implementation of `commit_batch`'s durability
rather than a consumer of it. The log answers "what changed"; it must not answer
"what is true".

**Capturing from the subscribe sink.** Zero new write-path code, and silently
wrong: `save_with_prev_into` emits nothing by design (ADR-0031 §5), so
the map arms of `put`, `purge` and every cross-collection batch would never
appear in the log.

**Capturing index and reduce entries.** They are derived state; the
export contract already leaves them out, and a replay would double-write work the
store rebuilds deterministically.

**A producer sequence counter.** A durable counter is what a keyspace-based log
needs and what a file-based log does not: the segment number plus the offset is
already a total order, and it is free.

**Exactly-once.** A retried write is a second record. Deduping by key inside a
window is the consumer's business, and saying so is cheaper than a uniqueness
guarantee the writer cannot provide.

## Consequences

- Hot path: one `Option` check and one `memcpy` into a buffered writer; no extra
  `fsync`, no extra entry in the hot keyspace. The numbers to compare against are
  the recorded ones: 1.31 µs for a semantic put (in-memory engine), 0.71 µs for a
  256 B fjall put.
- A directory per table header, so a partitioned table's streams cannot collide;
  the declaration rides each segment's header, not a file beside it.
- **The segment files stay this log's own.** ADR-0046's `okm-series` shares the
  convention — a directory of parts, seal by rename, cut a torn tail — but not the
  contract, and three of that crate's requirements are ones this log must not take:
  a monotone timestamp on every record (there is no clock here at all, only `Instant`
  for segment age, and a capture path that can fail because the host's clock stepped
  backwards is worse than no capture), an fsync before the ack (this log acks after
  the commit and repairs holes by rescanning the store, so an fsync here is a latency
  tax on every write), and retention by time (retention here is a per-consumer
  watermark: a segment may be dropped only once the lake has taken it). What could be
  borrowed without any of that is block compression inside a segment, when segment
  size is shown to matter — the drainer already compresses what it writes.
- Deleting rows from the store after an export is only safe once the window is
  sealed and taken; after a crash the reconciliation scan runs before any
  deletion resumes. This is part of the offload procedure, not the caller's
  discretion — otherwise the at-most-once hole becomes permanent data loss.
- The lake side still lacks what this ADR does not provide: delete files (or
  deletion vectors), partitioning, and file-size targets. The log's own append is
  no longer part of that list — the exported directory became a Delta table
  (ADR-0058), where a window is one commit. Deleting, partitioning and file sizing
  remain the writer-side work of a separate crate.
- The drainer needs less than the application and more than the file: `okm-wire`
  reads the frames, and the segment header supplies the declaration — but a
  drainer that does not link the application's rows needs columns from a
  DECLARATION, and the typed bridge cannot give it those. That builder is
  `okm_lake::columns` (`okm-lake/src/columns.rs`), beside the typed bridge: the
  decode it builds on is core's (ADR-0076), so one codec serves both. What is
  shared is the mapping — `arrow_type` is public for exactly that reason — so the
  same `FieldType → DataType` exists once. A full lake writer
  (delete files or vectors, partitioning, file-size targets) belongs in its own
  crate: that is the piece with real policy, and `okm_lake::delta` is a log
  encoder with none.
- The log does not make every table's delta cheap: it is the answer for tables
  with no usable time-ordered dimension. Where one exists, an interval scan over
  the key or an index is the cheaper delta, and this feature earns nothing.
- This is not the event face (ADR-0008) and does not replace it: what this carries is bytes, what
  it promises is eventual and repairable, and what it costs is a file. A consumer that lives in
  the same process and wants the decoded document is served by that face; a consumer that lives
  elsewhere, or wants a record it can replay, is served here (ADR-0047).
- Configuration:
  `ChangelogConfig { dir, segment_bytes: 64 MiB, segment_seconds: 300, buffer_bytes: 1 MiB, sync_data: false }`
  — the first three are the writer's rotation policy, the last is the only knob
  that changes the size of the crash window. `compact` sets an optional
  self-compaction policy (the verb stays available when it is `None`), and the
  handover hook program rides the same config (ADR-0056 §6).

## Related records

ADR-0008 (the event layer is `reduce` and `subscribe`), ADR-0010 (the storage
boundary speaks bytes), ADR-0030/0033 (face numbering and slot order), ADR-0031 §5
(batch writers emit no events), ADR-0032 (the vocabulary cursor is a bare
prefix), ADR-0034 (table names and the export shape), ADR-0040 (bytes this SDK
cannot decode are refused, never guessed), ADR-0043 (`new` stays I/O-free),
ADR-0047 (the two faces of a committed write, and why both), ADR-0056 (the
self-describing segment container), ADR-0074 (the store describes its tables),
ADR-0075 (replay as the migration consumer).
