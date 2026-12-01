# 0042 — Layout Versions Are Stamps, Not Compatibility Promises

> **Languages:** [English](0042-layout-versions-are-stamps.md) (primary) · [中文](0042-layout-versions-are-stamps.zh-CN.md)

**Status:** Accepted (2026-10-27); implemented. The stamp thesis is this
record's; the carrier is ADR-0074's (the declaration rides the store's meta row
and every segment header — there is no sidecar), and a generation change is
ADR-0075's per-table migration.

## Context

A per-row version byte with a decoder rule beside it — a payload newer than the
reader refused, an older one accepted with the fields it lacks defaulted — is a
magnet: once a codec can absorb a shape change, shape changes start to be
designed AROUND it. The number is an identity, and it belongs where the identity
can be checked without decoding anything.

Two things were written the other way before this record, and they are the
problem it answers:

- The entity row's usage counters were appended at the tail «because appending is
  the legal addition» — a decision about the codec deciding where a field sits.
  A reader looking for a node's counters finds them after the name, in the part of
  the struct that is supposed to be the residue.
- Removing a field (the vector, ADR-0019) shifted every frame, so every existing
  store had to be rebuilt — and that rebuild became a paragraph of reasoning in an
  ADR, as though a memory core that has never held production data owed an upgrade
  path to its own scratch directories.

## Decision

**1. The layout number is a STAMP, and it is the SEGMENT's.** It records which
shape the bytes were written in. It is not a promise that another build can read
them. The payload carries no header at all — `[hot segment][cold TLV]`, the
boundary being the declaration's `HOT_WIDTH` — so a row repeats nothing its
reader already knows, and an empty document is zero bytes. The number is stated
twice: in the segment header (`layout_version`, beside the format byte, the
kind, the table's header and name, the face fingerprint and the declaration
itself as `CollectionSchema` bytes — FORMAT=3, ADR-0056 §7 / ADR-0074 §2) and in
the declaration (`#[ok_layout(version = N)]`, default 1). The declaration rides
WITH the bytes: a segment is decoded under the schema its own header carries,
and the store's meta row (`[ns][0x1F]`) holds the same facts per generation.
There is no JSON sidecar — a human-readable schema view is a rendering of those
bytes, produced on demand. A directory that carries several generations is the
ordinary state of a log that has outlived a build, and a build opens it whatever
its newest segment says. There is no per-row comparison, because a row is never
read without the log it came from, and no directory-level verdict, because a
generation stamps BYTES and not a path.

**2. The number may simply go up, and that is the ordinary style.** A shape change
gives the table a new number — incrementing is the default, and resetting to 1 is
equally legitimate (a table with no history worth distinguishing, a corpus that
will be regenerated anyway). The number has exactly one duty: two incompatible
shapes must be nameably different. It is not a ladder, and version N+1 is under no
obligation to read version N's bytes.

**3. Fields go where they belong.** Declaration order is chosen for the reader —
identity first, then what a read touches, then the residue — never by what the
codec finds convenient to append.

**4. No table owes a compatibility reader.** Reading an older shape is a per-table,
WRITTEN decision (a record that says these payloads must survive a shape change,
and says why). Silence means the store is carried across by migration — never
that the new build keeps a decoder for the old shape.

**5. A generation change is a per-table MIGRATION (ADR-0075).** The generation's
parity bit rides the ns address (`ns < 0x8000`), so two consecutive generations
occupy two disjoint key ranges one store can hold at once. The migrator copies
the old range into the new one under the new declaration, then replays the old
generation's log from the copy's start as catch-up — each segment decoded under
the declaration it carries, which the store itself holds. The flip is one record
put at the new generation's meta row; the larger version is the current one.
Nothing keeps a decoder for another shape alive in the binary: the old
declaration is data in the store, not a second reader. An in-place
upgrade-on-read path (old records staying in the old format, a build absorbing a
shape it does not declare) is not the design — and neither is routing an upgrade
through Parquet, which cannot express a removal.

**6. What a decoder still absorbs is absence, and only in the cold half.** A cold TLV
frame that is not there is a field that was never written, and it takes its declared
default (`#[ok_default]`, else `T::default()`) — that is a property of the frame format,
not of a generation. A **hot** append moves the boundary and shifts every cold frame
after it, so it is a shape change: a new number, a new generation. Defaults are not
"fields may be absent anywhere", and they are not a migration strategy.

**7. What would actually earn compatibility — and how a production upgrade really
happens.** The scenario that pays for it: production data that cannot be lost and
is large enough that an export/import window is unacceptable. A tolerant decoder
is still not the answer; the answer is the migration mechanism above. The copy
reads the old range through the stored declaration and never holds the writer;
the log is the catch-up channel, so nothing is written twice; the flip is a
quiesce of microseconds — stop taking writes, replay the last slice, write the
new record, resume — unrelated to the size of the table. Where the volume is the
problem, the cold side is a lakehouse / object-store export (ADR-0056 §5, the
analytics consumer and the disaster path), so a backfill is a bulk load rather
than a re-import through the write path — but a generation change does not pass
through the lake.

Two builds never share one store — a KV store has a single writer. The price of
that used to be a stop-and-swap even for an upgrade that changed no byte format;
with the flip a quiesce, the standing downtime is a restart when the number did
not change and a microsecond window when it did. SQL's story is still better on
paper — DDL lets the schema change online — and the difficulty there is in the
APPLICATION, not the engine (multi-environment testing, a snapshot before the
release, a rollback plan). Looking seamless is the bar.

## Consequences

- **Schemas stay legible.** A field's position says what it is for; nothing is at
  the tail because it arrived late.
- **No ADR per rebuild.** A memory core before real use regenerates its corpus;
  that is a one-line note in a commit, not a migration design.
- **A stale store is never silently reinterpreted.** Attach compares the stored
  declaration against the one this build compiles, and a disagreement is a
  `LayoutMismatch` naming the table (ADR-0074): the table it names is the table
  to migrate, and nothing else stops. A process that finds a NEWER generation is
  a stale process and says so.
- **An in-place binary swap is free exactly when the number did not change**,
  which is the common upgrade: nothing moves, the downtime is a restart. A
  changed number makes the swap a per-table migration beside the serving store
  (ADR-0075), not a rebuild of everything.
- **The cost lands on whoever needs compatibility**, and it lands as a written
  requirement paid in the migration tooling or in an engine's own format, never
  as an accident of the codec.
- **The upgrade story is a deployment shape, not a codec feature.** The quiesce
  window is the price of a single-writer store, and it is scheduled and absorbed
  by users who never see it — not designed around in the payload.

## Related records

ADR-0019 (the vector's side table — a shape change that was treated as a
migration), ADR-0030 (fixed faces and counting families), ADR-0043 (the table
meta row), ADR-0056 (the self-describing segment container), ADR-0074 (the store
describes its tables), ADR-0075 (a generation change is a migration), okm
MODELING §"Payload versions and field defaults" (the mechanism this record
bounds).
