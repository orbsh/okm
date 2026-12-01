# ADR-0056: The segment is the migration path

> **Languages:** [English](0056-the-segment-is-the-migration-path.md) (primary) · [中文](0056-the-segment-is-the-migration-path.zh-CN.md)

**Status:** Accepted (2026-11-10) — landed. Capture sits at the store boundary (`ChangelogStore`, §2); the segment container is self-describing (§7, format 3: the declaration rides every header); `ensure_baseline` covers the whole truth half (§3); the decoder and the window join live in core; replay is `okm-log replay` (rows re-written through the target's write path, vocabulary ids re-interned) followed by the post-migration reconciliation scan (`--reconcile`); the sink turns the exported directory into a Delta change table where a removal is a row (`okm_lake::delta`, ADR-0058); the single-writer handover is the per-table `owner` file with a lease and the position-equality assertion (§6, `changelog::owner`). `okm-lake` (segments → Parquet windows → Delta) and `okm-log` (the log's own side: status, compaction, replay, migrate, vacuum) are the two standalone binaries. The store's self-description is ADR-0074's; a generation change is a per-table migration, ADR-0075's. Still owed: row-level deletion vectors, partitioning, file-size targets.
**Date:** 2026-11-10
**Depends on:** ADR-0010 (wire bytes), ADR-0034 (a table has a name), ADR-0042 (a layout change is a version, and an upgrade is a deployment shape), ADR-0045 (the log: capture, segments, drain), ADR-0046 (`okm-series`, the other append-only container)

## Context

ADR-0045 left the log as an export feed: captured at the commit boundary, drained into Parquet, consumed by a lake. Two things it did not answer, and one it answered too narrowly.

1. **There was no way back in.** The drain produced Parquet; the typed import (`parquet_io::import_parquet`) restored a store through the write path. No consumer turned segments back into a store — the log was a one-way valve.
2. **The sink could not express the truth it was fed.** An append-only Parquet file has no place for "this row is gone", so a window containing a delete stopped the drain. The log carries removals; a columnar append cannot. That constraint is why the export is a change table: a removal is a row (`okm_op` = `del`, ADR-0058), and the sink refuses nothing.
3. **ADR-0042 §7 named the deployment shape (a second process, a short handover, incremental catch-up) but not its carrier.** The catch-up was left as "import", which in practice means Parquet — which loses the deletes and collapses history into an append.

Meanwhile three structural facts about capture decide what is possible:

- **The captured half is the truth half.** `side_of` (`okm-core/src/changelog/mod.rs`) drops declared indexes, reduces, lead faces, the graph's derived faces, the derived cluster indexes, the vector snapshot and the table meta row, and keeps primary rows, the dynamic segment, every vocabulary's two directions, the edge row, the cluster and member rows and the handle registry's forward face. What the log carries is documents, not entries — which is exactly what a write path needs to rebuild the derived half.
- **The filter is bytes, not declaration.** `side_of` reads the slot number against the `SlotMap`'s boundaries and nothing else. It therefore does not need a schema, a type, or an assembly point — only the key space.
- **Capture was wired per collection instance.** A per-instance constructor opened that table's directory and staged only through that instance's commits; an instance assembled without it wrote rows no log would ever mention, and a caller-owned batch had to remember the capture pair to be captured at all. §2 is what removed that wiring.

## Decision

### 1. Vocabulary: changelog, segment, baseline, drain, replay

| term | what it is |
|---|---|
| **changelog** | the mechanism: one change stream per table, appended at the commit boundary, drained out of process (ADR-0045) |
| **segment** | the stream's sealed file unit (`.segment`), immutable, ordered by name |
| **baseline** | a segment whose kind is *state* instead of *delta*: the table's whole truth half at one moment |
| **drain** | a consumer that turns segments into another format (Parquet + Delta today) |
| **replay** | a consumer that turns segments back into writes on a store |

`okm-series` is **not** a second segment. Its sealed parts are `.log` files with a different body (bucketed directories, time deltas, compressed blocks with an index, nTLV bodies, ADR-0046). The two containers share conventions — directory of parts, seal by rename, a torn tail is truncation — and nothing else. So each format carries its own magic and a reader refuses the other one; there is no cross-format kind byte. Inside the segment format one kind byte remains, because delta and baseline have the same record shape and the same file extension but opposite replay meaning.

### 2. Capture moves to the store boundary, enabled globally

Capture is a store decorator (`ChangelogStore`) above `commit_batch`, split per table by the key's 2-byte header, enabled once at startup by configuration, with a per-type opt-out (`#[ok_uncaptured]`) for tables nobody wants history for (an application's own audit trail, an activity log, a cache). Reasons:

- Every write path passes a `Batch` through `commit_batch`, including caller-owned cross-table batches — so the two documented ways to be invisible (an instance assembled without a log; a batch committed directly on the store) disappear, instead of being documented as discipline.
- `side_of` needs no declaration, so a boundary with no schema knowledge can enforce the truth-half rule.
- A process-level switch matches the operational fact: the log is either the table's history or it is not, and that is not a per-call-site decision.

Two consequences are part of the decision, not side effects:

- **The declaration travels with the store and the file.** The schema rides the meta row and every segment header (ADR-0074), so a globally captured table's segments are decodable by any reader — there is no sidecar to forget.
- **The opt-out is declared on the type, not in the assembly.** Capture is whole-store by default and has to be: one table missing from the log is a restore that will not start, so the exception must be rare, explicit and visible where the table is defined. A list passed at startup is a second declaration site that nothing checks — it drifts from the code silently until someone restores a backup and finds a table absent. `#[ok_uncaptured]` becomes `const CAPTURED: bool = false` next to `NS_PREFIX` and `TABLE_NAME`, and attach is the only place that reads it: it writes the `capture` name in the meta row, and the boundary keeps that table's rows out of the log. A hand-written `Document` impl sets the constant directly; the attribute is only its spelling. The boundary still splits tables by ns, because bytes are all it has — but that is a different question from where the exception is written down.

### 3. A baseline exists before the first delta is trusted

At startup, with capture on: if a table has no baseline segment, one is produced — scan the table's **truth half** and write the frames into a segment whose kind is baseline. The verb is `ChangelogStore::ensure_baseline`, and it covers the whole truth set, not slot 0 alone: primary rows, the dynamic segment `0x01`, the field-name and predicate vocabularies `0x02`–`0x05`, the cluster-kind vocabulary `0x0A`/`0x0B`, the cluster row and its member rows, the edge row, the handle registry's forward face, and both directions of every declared categorical vocabulary (`0x2nnn` label→id / `0x3nnn` id→label).

Two properties of that step are structural:

- **It can only run inside the process that holds the store.** A KV store has one writer, so a second process cannot read the engine's directory. The baseline is therefore a boot cost — one bounded full scan per table, once, not a standing tax — and it is the reason this ADR does not make export depend on an external tool.
- **A log enabled mid-life is still complete.** Without a baseline, everything written before capture is invisible to every consumer, forever. With one, the log becomes a migration source regardless of when it was turned on, which is what makes a global switch safe to flip on an existing deployment.

### 4. The log stays a hint; completeness is verified against the store

This ADR does **not** promote the log to a write-ahead record. Nothing is appended before the engine commit returns `Ok` (ADR-0045 §7, unchanged), there is no fsync on the hot path, and a crash between the commit and the append still loses the tail. Consequence for migration, stated once so nobody discovers it during a handover:

**A migration ends with a reconciliation pass against the still-live old store.** The replay covers the bulk; the old store is the authority for whatever the log missed. `reconcile` scans the old store's primary and dynamic faces once and repairs BOTH directions: rows the target lacks are adopted, and rows the target holds that the store does not are purged — that is the delete whose append was lost, which no segment mentions and which nothing else can recover. The handover order keeps that window short: the old instance stops accepting writes, its sealed segments are shipped, one reconciliation scan closes the gap, then traffic moves.

Why not the other way round — log first, then store, one fsync per write, the log as the recovery authority? Because every engine here already has a journal of its own (fjall, redb, slatedb), and a second one above it is double bookkeeping bought with per-write latency; and because at-most-once with a store-side check is the cheaper of the two ways to be honest about a file that can be torn. The name "WAL" would promise both durability-before-ack and recovery, and this file has neither.

### 5. Replay is the migration consumer; the lake is the analytics consumer

Replay reads baseline + segments in order and applies them **through the new build's write path**: decode with the declaration the segment header carries (ADR-0074), re-encode under the new declaration, commit. Derived state (indexes, reduces, lead faces, graph faces, vector rows) is rebuilt by the write path and never copied. Vocabulary ids are **re-resolved through the label faces** (`id → label → new id`), never copied, because an id is per-store first-write order (ADR-0032) while the label is the fact.

The split of duties: **replay is the migration consumer** — it expresses a removal through the target's write path (`purge`), so migration goes through replay, and a generation change through ADR-0075's per-table migration. The Delta export expresses removals too, as rows (`okm_op` = `del`, ADR-0058) — history for analytics and backup, where compaction belongs to the sink. A shape change therefore does not pass through the lake at all.

### 6. The upgrade flow, in full

The new build runs as a second process on its own store. It replays baseline + segments until it is caught up, then asks the old writer to stop. The old instance drains its tail into the log and shuts down gracefully; the new instance applies that tail (seconds), claims, and only then is traffic moved to it — after which it serves, writing to its own store and appending to the **same per-table log**. The log belongs to the table, not to the store instance, so the history is one continuous stream across however many generations of stores it feeds.

The handshake is the part that must not stay vague, because what it protects is single-writer. **A hook that returns zero while the old writer can still commit is a split brain**, and process state cannot rule that out: `Changelog::drop` drains on a best-effort basis and cannot report a failure, and a killed process leaves a `.partial` that readers ignore by contract. The proof of the fence therefore has to be an artifact on the same medium as the segments, and the right to write has to be a fact that outlives any one process.

That artifact is one file per table, `<dir>/owner`, written the way a segment is sealed — temporary file, fsync, rename. It carries `holder`, `epoch`, `state` and the position: `writing`, `draining`, `handed-over`. A writer may commit only while the state is `writing`, the holder is itself, and its lease is fresh; it refreshes the lease on a timer and **stops writing when it cannot renew it**, because a directory and an object prefix cannot enforce exclusion on their own. Self-fencing is the only correct posture when the backend has no lock to give. Commits read a gate in memory, never the file: the poll is one `stat` (or one HEAD) every few hundred milliseconds, off the write path.

The file is text, one `key value` per line, unknown keys ignored — because its reader is a different BUILD by construction (the old version writes it, the new one reads it across an upgrade), so forward compatibility has to be free and `cat owner` has to be readable at 3 a.m. The state is one word (`writing`, `draining`, `handed-over`) and never a sentence; the position names a segment file rather than an ordinal, so "how a name is derived" stays in the code instead of being restated in the protocol. A claim this build cannot parse is an error and never a default: guessing is the split brain the file exists to prevent. A renewal is a read-verify-write, which is exactly atomic only on a backend with conditional puts; where it is not, the takeover side retries until it sees `handed-over` or gives up, and the loss is an extra round, never a second writer.

The handover is then three writes and one assertion. The new instance, caught up, writes `draining` with `epoch + 1`; the old one sees it at its next refresh, refuses new work, lets the in-flight commits land, `seal_last()`s, and writes `handed-over` with the last segment and its position; the new instance sees `handed-over`, replays once more, and **may claim `writing` only if its own position equals the one it was handed**. Not equal, replay again; still not equal, abandon the handover and stay read-only.

The position in that handover is the last sealed segment, and that is the whole of it — because the log lives on a POSIX filesystem: a disk, a bind mount, an NFS mount. That is the only place where a seal IS an atomic rename, a tail can be fsynced before a handover is announced, and two processes can both read the same file. An object store is not a log (no rename, no fsync), so S3 is not a location for the changelog; what leaves the machine leaves as a Delta table (ADR-0058), which serves backup, restore and analytics in one format and is readable by tools that have never heard of okm. A remote file protocol (FTP, WebDAV) is not a location either: both leave atomicity to the implementation, so the fence would have to be re-argued per server. A deployment that needs a shared log mounts a filesystem; one that needs a copy exports.

A log that only grows is a log that replays forever, so compaction is a first-class verb, not a chore left to the host. `ChangelogStore::compact(keep)` writes one baseline per table — close the writer, scan the truth half through the same filter capture uses, seal — and then deletes every segment numbered below the FIRST file of that baseline, keeping the newest `keep` of them as a window for a human. A baseline is a checkpoint, so what it covers is not lost: a replay applies the newest baseline and everything above it (ADR-0056 §3), and the segments below are exactly the history that snapshot already contains. `keep = 0` is the default shape of the mechanism's purpose — history lives in the Delta export, whose versions nothing here can prune.
Compaction is automatic, and the policy rides on the same parameter object as everything else (`ChangelogConfig.compact: Option<CompactPolicy>` — uncovered bytes, age of the covering point, and how many segments to keep). The trigger is a ROTATION and nothing else: that is where the writer is already at a boundary, already paying for an fsync, and already the process that may write; the check costs one directory read on a rare event, never a stat per commit. It is deliberately lazy about time — core has no clock and no scheduler (ADR-0045 §7), so a quiet table compacts at its next write, or when the host calls the verb itself. What a separate process CAN do is the maintenance side, and `okm-log` carries it: `status` reports what a directory holds and who holds it (segments, bytes the baseline does not cover, age of the covering point, and the claim) without opening anything; `compact` takes the STORE as a second argument — a baseline is a snapshot of state, and state lives in the store, not in the log — and refuses while a fresh claim says someone is writing. It cannot be a separate process: the baseline's scan has to be consistent with the writer's numbering, and a scanner running beside a live writer can miss a row that landed in a segment numbered below the new baseline — unrecoverable, and with no assertion that would notice. A second process may compact only what nothing is writing to, which makes it a repair tool, not a schedule.

Two guards, both about the claim. Compaction runs only for the holder that may write, and never while a handover is in flight: the position the holder named has to exist when the successor arrives, and a segment pruned under its feet is a handover that can never finish. What compaction deletes is the LOG's history, never the store's state.

Nor is there a second copy of the segments to keep honest. The log on disk is the record of change; what leaves the machine leaves as a Delta table, and a copy of the internal format somewhere else would be a backup nobody can restore from and a second thing to keep consistent.

Readers need none of this. A sealed segment is immutable, so replay can run beside a live writer for as long as it takes; the file answers two questions only — may I write, and where did the last writer stop. Whatever triggers the drain — a signal, `kubectl delete`, an HTTP call to a drain route the application happens to expose — is a deployment-layer choice whose sole contract is the one above: non-zero aborts, and zero is honest only once the old writer is fenced. okm ships no control plane and no endpoint for this; it ships the file, the verbs that move it, and one program it will run when the claim changes hands — named by the deployment, never authored by okm.

Claiming the log makes an instance the writer; it does not move traffic, and it cannot, because where requests come from is never in the log. A gateway in front of two ports on one machine, a load balancer in front of two containers, a DNS weight — each is a fact about the deployment, and okm holds no control plane to publish it with. So the last step of a handover is a PROGRAM the host names: `ChangelogConfig.handover: Option<HandoverHook>`, run once per take-over by the **successor** — the instance that just became the writer and is about to serve. Not the drainer: a holder on its way out has nothing to announce, and it may be gone before the switch is possible.

The order is claim first, announce second, and the reverse is a silent failure. An announcement that runs before the claim points traffic at an instance that can still fail to claim, and the gateway then sends requests to a process that may not write; with this order a hook failure leaves the store owned by the instance that could not announce, so single-writer holds, nothing is rolled back (a claim is never undone), and the operator sees a half-done handover — owned, not announced — rather than a switch that quietly did nothing.

What the program is given is the environment, the one channel a script in a container shares with the process that spawned it: `OKM_CHANGELOG_ROOT`, `OKM_ROLE` (`successor` when it caught up from another instance, `resume` when the claim was already its own), `OKM_HOLDER`, `OKM_DATA` (this instance's store location, as configured) and `OKM_TABLES`. Nothing about the deployment is added. The shared-mount case needs no more than that: the script reads the owner files itself when it wants a position. The two-ports-on-one-machine case needs no more either: its own port is already in its environment, and the script's job is one write to the gateway's upstream. The alternative — okm publishing a routing API — would be a control plane, and a control plane is the thing this design keeps out (ADR-0045 §7).

A fresh log announces nothing: there is no predecessor, no traffic to move, and the deployment that just created the directory is the one that points at it. A `resume` does announce, because that is the retry path for a hook that failed after the claim: the instance is the writer either way, and its own restart is the cheapest place to try again.

Both sides of that are one call in `okm-core`, because the alternative is every host re-deriving the sequence: `ChangelogStore::drain_and_hand_over` seals every open table, waits for the copies it can wait for, and writes the position for each table whose claim asks it to; `ChangelogStore::take_over` decides the role per table, announces, waits, applies the log byte for byte up to the handed position, and claims — in that order, which is the safety argument. Capture itself is a parameter, never a config file okm reads: a location (`Local(path)`) or `Off`, where `Off` keeps the assembly identical and costs one branch per commit with nothing opened and nothing written.

A generation change is a per-table migration (ADR-0075), not a directory that silently changes shape. The log directory is named by the table header — the address, generation bit included (`table_dir`) — so each generation owns its own directory, and the old generation's log is the catch-up channel the migrator replays. The declaration is chosen per SEGMENT from the schema bytes in its header (ADR-0074): a build reads a segment under the declaration that segment carries, and a segment whose schema it cannot compile is refused rather than borrowed against — borrowing is how a payload gets read as the wrong row. Two consequences follow. **A window is one generation**: a sink decodes with a single declaration, so a segment of another generation ends the window and starts the next one. And **the handover's apply is generation-aware**: a byte copy is honest only for segments this build's declaration produced, so a handover across a shape change replays the tail through the target's write path and takes the claim with that position (`take_over`'s `after`), instead of copying payloads its own store would read as another row. Two builds still never share a store: single-writer is the invariant the whole shape rests on, and it is what makes "old drains, new applies" well defined.

### 7. The container describes itself

A bare record stream (`[u32 BE len][OpFrame]`) is only readable inside its directory: the table is the directory's name in hex and the shape lives elsewhere. That is exactly what stops a segment from being usable away from its producer, which is the point of a file-based migration path. The container (format 3) therefore describes itself:

```text
header  fmt u8 (=3) | kind u8 (delta=1, baseline=2) | layout_version u8 | hdr_len u8
        header | name_len u16 BE | name | faces fingerprint [16]
        schema_len u32 BE | schema (CollectionSchema bytes)
body    the record stream: [u32 BE len][OpFrame] …
footer  body_len u64 BE | records u64 BE | ordinal u64 BE | crc32 u32 BE
```

- **Header at open, footer at seal.** The rename is the commit, so a footer written just before it is atomic with the file.
- **`name` and `ns` make the table identity travel.** The name comes from `#[ok_name]` via `Document::TABLE_NAME` (ADR-0034) and becomes a field of `CollectionSchema`, because the directory name is the header in hex and a lake table has to be named.
- **The fingerprint ties bytes to their declaration**: the reader verifies the declaration it decodes with is the one this file was written under, instead of trusting the directory.
- **The ordinal (also in the file name) and the checksum make a copy trustworthy**: a gap becomes detectable instead of being silently skipped by `> watermark`, and a short transfer is refused instead of half-replayed.
- **No mark, no compatibility.** Neither end carries an ASCII magic: the file opens with its format byte and closes with a 28-byte footer, and a segment of any other format is refused. A marker had two jobs — telling formats apart, and confirming that what sits at the tail is a footer. The first is the format byte's; the second is `body_len` against the file's own length plus the checksum, which a marker cannot improve.
- **The schema rides every header.** The same `CollectionSchema` bytes the store's meta row holds (ADR-0074) are written once per file, so a segment copied out of its directory still turns its payloads into columns. There is no sidecar: the segment is self-sufficient, and the table directory is what a copy ships.

### 8. The cut inside the workspace

- **Core keeps the bytes and takes the drain.** Segment frame iteration, the truth-half filter (derived from `SlotMap`'s boundaries instead of a hand-kept list — the declared index/reduce/lead bases and the vocabulary pairs already say which side a slot is on), window joining, the watermark and the local hand-off of a turned window all belong to the mechanism that produces the files. The window join lives in core; the format half lives in `okm-lake`.
- **The document decoder lives in core.** `decode_payload` (`okm-core/src/decode.rs`) is a pure function over `CollectionSchema` — a core type — returning a map of core `Variant`s. That is what makes "the drain is core functionality" true rather than nominal, and it leaves the drain with no upward dependency.
- **Only the formats live out**: the schema-driven Arrow column builder, Parquet, the Delta table log, the TYPED bridge (`to_record_batch`, the graph's edge table) and the snapshot export (`parquet_io`) are `okm-lake`'s. A core that cannot depend upward cannot host them (ADR-0045 makes the same point about the Arrow batch builder), and each of them is a projection of a segment rather than part of producing one. **Replay does not move out**: applying a segment — the order, the row decode, the vocabulary re-interning, what a removal means — is mechanism, so it lives in core beside the window join (`okm_core::changelog::replay`), and the one thing core cannot name, the schema-driven target, comes in through the `ReplayTarget` trait that `DynamicCollection` implements in core. The binary that drives it (`okm-log replay`) is a CLI over that API, not its owner.
- **Two standalone CLIs, one per artifact, with no link to the application.** A tool is named for the artifact it owns, not for the format it happens to write — a format is an implementation detail the artifact merely uses, and naming a tool after it makes a verb with no columnar stack in it (like `replay`) look like it belongs to the format. `okm-lake` reads table directories (self-describing segments), writes Parquet windows and commits them to the Delta table log. `okm-log` owns the log's own side — `status`, `compact`, `replay`, `migrate`, `vacuum` — and carries no Arrow or Parquet dependency, because a migration never needs the columnar stack and a tool that drags it along would be claiming the two jobs are one. The "the application must hand the exporter an interface" requirement disappears together with the store-scan export that needed it: lake tables take their names from the segment header, and columns from the schema the header carries.
- **Replay needs one file, not one interface.** The target declaration travels as a `CollectionSchema` the new build exports once; baseline, segments and ordinals are all on disk. So the tool is fully independent for the lake export, and independent-with-one-file for replay.
- **The watermark is per `(consumer, table)`.** One file per consumer while segment numbers are per table means a multi-table drain silently skips every table that is behind the highest one.

### 9. Not decided here: S3, slatedb, multi-writer, other engines

Recorded because they were asked and they constrain what lands next:

- **S3 as a shipping path for the log.** Withdrawn: an object store has no atomic rename and no fsync, so it cannot be where a seal lands, and a copy of the internal format with no restore verb beside it is a backup nobody can use. Data leaves the machine as a Delta table (ADR-0058) — backup, restore and analytics in one format.
- **`slatedb` stays an engine option.** Rebuilding a store from a log is a boot-time cost; a store that lives on object storage is a different capability (no local disk, low-latency writes after boot). Log + baseline in S3 makes the *system* recoverable; it does not make any engine redundant.
- **Multi-writer is declined, not missing.** Two builds never share a store (ADR-0042 §7); implementing concurrent writers would add coordination (leases, CAS, conflict resolution) to a contract whose simplicity is the product. If a deployment needs many writers, that is a different system.
- **Any engine that satisfies the store contract qualifies** — ordered `scan_range` plus atomic batch. `surrealkv` is a candidate on capability (deferred, ADR-0064); rocksdb is declined on build cost, not capability.

## Alternatives

- **A Parquet round trip as the migration path.** Rejected: a round trip through a columnar file is a lossy re-declaration of a shape we already have as bytes plus a self-describing header, and the analytics sink's contract (history as rows) is not a store's write path. Migration goes through replay.
- **Raw byte replay of the segment's ops** (no decode/re-encode). Rejected: it re-writes derived entries into the derived slots, so a shape change keeps the old faces and the old reduce totals, and vocabulary ids carry across stores where they mean nothing.
- **A true WAL: append before the commit, fsync, rebuild the store from the log.** Rejected as above — double journaling above engines that already journal, plus a per-write latency tax, for a recovery authority we do not need.
- **Per-collection capture, kept as is.** Rejected: it is opt-in per assembly site, so completeness depends on the application remembering; and it costs a documented discipline around caller-owned batches.
- **A per-segment embedded schema** is the shape that holds, as ADR-0074's ruling: the header carries the same bytes the store's meta row holds, from one codec, checked at attach — one declaration in two carriers, not two truths. The sidecar it replaced was the copy that drifted.

## Consequences

- The log becomes the thing that survives: stores are replaceable, the directory is the history. Export, migration and lake loading all read one format.
- The hot path is unchanged: one Option check, one memcpy, no fsync. Capture is either on or off for the whole store, and an exception is an attribute on the table's own type.
- Boot gains one bounded scan the first time a table is captured, and nothing after that.
- Two failure windows are explicit and priced: a crash between commit and append (closed by the reconciliation pass at handover), and a delete that a row scan cannot repair (closed by shipping the sealed segment that carried it).
- `okm-core` keeps the bytes, takes the drain (window join and the document decoder) and parts with the file formats; a standalone binary owns Parquet and replay.
- A table name stops being a compile-time secret of the export path: it travels in the segment.
- A handover costs a lease: one poll loop and one self-fencing gate per writer, paid only by a deployment that runs two of them. A single-process deployment never opens the file.

## Related records

ADR-0045 (the log itself: capture point, at-most-once, segments, drain), ADR-0047 (the two faces of a commit — this ADR consumes the durable one), ADR-0042 (layout versions as stamps; the two-process upgrade shape this ADR gives a carrier), ADR-0034 (table names, `#[ok_name]`, export shape), ADR-0032 (vocabulary ids are per store, labels are the fact), ADR-0046 (`okm-series`, the container this one is not), ADR-0058 (the exported table is a Delta change table), ADR-0074 (the store describes its tables; the schema in every header), ADR-0075 (a generation change is a per-table migration).
