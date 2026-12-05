# ADR-0083: What the entry already holds is the answer

**Status**: Decided 2026-12-05, no code yet — the work is the PLAN item this record creates. The
numbers are the cross-store comparison in `docs/internals/benchmarks.md` ("The same rows in a SQLite
file"), 100 000 rows, one machine.

Three costs the comparison priced, in the order they are worth taking: a typed primary scan that
answers keys and then reads every row again, a batch whose read-through answers by scanning its own
op list, and a walk that copies bytes the engine is still holding. None of the three is the engine's
or SQLite's. At 100 000 rows the first is 1.6 ms of a 2.07 ms page (11x SQLite's 195 ns per row), the
second is 14.1 µs per row against 6.2–7.0 for one put per row — the batched path is *slower* than the
unbatched one, 2.8–8.5 µs per row on SQLite's side — and the third is 32 ns per entry of the covered
walk (363 against 331).

## Context

**The page.** `scan_keys(&PrefixProbe<K>)` walks the table's primary entries and decodes `K` out of
each one. A primary entry is `[header][slot 0][key] → payload`: the iterator hands back both halves,
`scan_keys` keeps the key and drops the value (`let (full, _value) = item?`). A caller that wants
rows therefore reads each key again through `get_row`, and the page costs one primary walk
(0.38 ms per 1 000 rows) plus 1 000 point reads (1.84 µs each). Bare fjall walking the same 1 000
entries *with* their values takes 448 µs, bare redb 183 µs — redb is already at SQLite's own 195 µs
per row. The second read is 75–80 % of the page and it is not the store's.

**The batch.** `Batch` is a byte buffer plus `ops: Vec<OpSpan>`. `BatchStore::get` answers by
scanning `ops` in reverse for the key. That is the right shape for a one-row batch, and a quadratic
one for a thousand-row batch: each row's `save_with_prev_into(prev = None)` reads the previous row
through the store view, so a 1 000-row batch (≈4 000 ops: primary plus three index entries per row)
performs ~2 M op comparisons per commit. Measured: 14 µs per row batched against 6.2–7.0 per row
unbatched, at 10k, 50k and 100k alike — the flat ratio is the tell that it is the scan, not the
engine.

**Why the primary has no way to say "give me the row".** `parts` exists and names exactly this:
`Parts<I: KvIndex>` with `Fields`, `Key`, `Row`, `Include`, and `Row` is documented as "the only part
that reads the store". But `I` is an index: the derive emits a marker per `#[ok_index]`, and the
primary slot (`PRIMARY_SLOT = 0x00`) is not one. So the one entry type whose value *is* the payload
is the one that cannot name `Row` — and naming `Row` on a secondary index is a fetch, not a
shortcut, because that entry's value is the `includes` bytes.

**The copies.** Every entry crosses the engine boundary as `(Vec<u8>, Vec<u8>)`: `guard_item` in the
fjall adapter copies both halves out of the view the engine already has (`k.to_vec()`, `v.to_vec()`,
`fjall_backend.rs:220`), and the scan copies the key again into `RawHit`'s segment and tail. The
engine itself is not the obstacle — fjall's `Slice` is a refcounted view into the block, and redb's
`OwnedRange` yields slices into the page cache. Measured on the same walk: 363 ns per entry with the
copies, 331 without (`fjall/index_scan_nocopy`).

## Decision

**1. The primary is an access method with no fields, and `Row` reads the entry it was given.**

`KvIndex` gains one associated constant, `CARRIES_ROW: bool` (default `false`): it says what an
entry's value IS. Every declared index answers `false` — its value is the `includes` segment — and
one access method per table answers `true`: `Primary<R>`, a generic zero-field marker in okm-core,
`FIELDS = &[]`, `INCLUDES = &[]`, `KEY_PREFIX = &[]`, `Fields = ()`, `Covered = ()`,
`SLOT = PRIMARY_SLOT`. It is generic over the document instead of emitted per document by the
derive, because it declares nothing: no field list, no slot of its own, no schema entry, no write
path. It is a READ view of a layout that already exists, so a new marker per table would be a name
for a thing that has no declaration — and a generated name is a name a caller has to spell.

`Part::Row` then answers from the value it already has when `CARRIES_ROW`, and fetches otherwise.
The decode is not `R::decode_payload` alone: it is `Collection::decode_row`, the same half of
`get_row` that does no reading, so embedded references and vocab labels dereference exactly as they
do on a point read — a scan that returned a differently-filled document would be a second row shape
by the back door. `Hit` carries two closures for this reason, `fetch` (key → row) and `decode`
(payload → row); `decode` is dead weight on an index scan and costs a null pointer.

The probe means something slightly different here, and the mechanism is one branch: on an index, the
probe names a FIELD prefix and must fit inside the entry's field segment; on the primary there is no
field segment, so the probe names a KEY prefix and reaches into the tail. `Scan::matched` reads
`CARRIES_ROW` and asks the other question — does the entry hold at least the bytes the probe named —
where the range bound has already fixed the leading bytes.

`scan_keys` stays, and is not a second verb for the same question: it also filters to keys that
COMPLETE exactly (`PrefixProbe::taken`), which is what a truncated key prefix needs. The primary
scan answers every entry in the prefix range with its full key, which is the shape a page walk
wants. `scan::<Primary<R>>(probe).parts::<(Key,)>()` is the general form; the axis for "which
payload do you want" is the parts tuple, where the repository already put every other such question
(ADR-0005, ADR-0035).

**2. A batch answers by key, not by scanning its ops.**

`Batch` keeps a hash index beside `ops`: `HashMap<u64, u32>` from the key's hash to the newest op
index that holds it. `BatchStore::get` hashes, looks up, and compares the bytes at that index (a hash
collision falls back to the reverse scan from there, which is what the current code does in all
cases). `Batch::clear` clears it with the ops; `put`/`del` overwrite the entry for their hash (newest
wins, which is the contract the reverse scan implements today). Once the index is on it holds every
op the batch has made, so **a miss is an answer**: a key it does not know is a key the batch has not
touched, and only a probe that lands on different bytes (a hash collision) falls back to the walk.
That distinction is the whole of this decision's performance, and it is not a detail — see below.

The index costs ~16 B per op and is built only by writers that use it — a batch committed straight to
the store never touches it — so the one-row write path, which is the default shape, pays nothing.

**Measured, in three steps, because the second one was wrong.** The batch's key index landed first and
took the load from 14.1 to 10.8 / 10.9 / 11.0 µs per row — 22 %, which looked like "the op scan was a
third of the gap". It was not: the index answered the keys it knew, and fell through to the full
backwards walk for the keys it did not, which is exactly what a load asks about (every row is new). A
profile-shaped probe put the read-through at **5.4 µs a row** against 0.25 for a plain engine get, and
the fix is one sentence of the decision above: a miss is `None`. The batched load is now **5.5 / 5.9 /
6.0 µs per row**, below the per-row `put` path (6.7–7.0) for the first time, which is what batching is
for.

What is left is the engine's per-op price and nothing else: a commit costs ~1.08 µs per op whether the
batch holds 100 ops or 4 000 (1.17 vs 1.08 measured), so a 1 000-row batch pays ~4.3 µs a row inside
`commit_batch` and saves only the per-commit constant. Batching fjall's writes is therefore not a
lever this layer has; a loader that wants to go below ~6 µs a row needs the engine to amortize.

The primary-as-access-method half landed after it, and it landed better than the forecast: a 1 000-row page at 100 000 rows goes 2.07 ms → 0.48 ms on fjall (4.3x) and 1.39 ms → 0.24 ms on redb (5.9x). The bare engines with their values walk the same window in 448 µs and 183 µs, so what is left above them is the payload decode — 33 ns and 52 ns a row. Against SQLite's 191–195 µs the page is now 2.5x (fjall) and 1.2x (redb) instead of 10x and 7x.

**3. A zero-copy walk is a visitor over the engine's own bytes, and it stops at the set operators.**

`VirtualStorage` gains one method, with a default implementation:

```rust
fn scan_range_visit(&self, begin: &[u8], end: Option<&[u8]>,
                    f: &mut dyn FnMut(&[u8], &[u8]) -> Result<ControlFlow<()>>) -> Result<()>;
```

The default loops over `scan_range` and calls `f`, so an engine that cannot borrow inherits correct
behaviour and pays exactly what it pays today — the method is an optional capability, not a new
obligation. Two engines override it. redb already holds the bytes: `RedbScan` iterates
`OwnedRange<&'static [u8], &'static [u8]>` and `k.value()` is a slice into the page cache, so its
override hands the closure real borrows and allocates nothing per entry. fjall yields the refcounted
`Slice` view from `Guard::into_inner()`, and `as_ref()` on it is not a copy — that override is the
331 ns arm we measured against 363 with the `Vec` copies.

The verbs that FOLD move onto it, and the ones that answer owned items do not — which is a smaller
set than it looked like on paper. The rebuild's delete sweep moved first, and it got simpler doing
so: it commits its chunk BETWEEN visits and resumes from the face's own prefix, because the entries
it just deleted are gone, so no key has to be kept across the boundary. `scan_keys`, `scan` and the
covered walk did not move: their items are `Vec<Key>`, `PrefixKey` and decoded fields, so the copies
the walk would save are copies the caller asked for. Moving them means handing out borrowed items —
the lending iterator this ADR rejects a paragraph down. The set operators never qualified: an
intersection needs two streams in lockstep and a callback cannot be pulled.

**Measured on the one arm where it can be isolated** (1 000-entry primary window, 100 000 rows, warm):
fjall's raw range is 401 µs through the iterator and 337 µs through the visitor — 401 to 336 ns an
entry, **16 %**, not the 9 % the index walk suggested, because a primary entry carries a larger value
than an index entry does. redb gains nothing measurable here, and that is consistent with its own
probe: copying out of its page cache was already free (135.4 ns with the copies, 136.4 without), so
the copy was never redb's cost. The typed page stayed at 455–481 µs across both, which is the
boundary above restated as a number.

Two constraints are part of the decision rather than details of an implementation. The slices are
valid only for the duration of the call, so whatever the caller keeps it copies (a primary key of
fixed width, a decoded include — 16 bytes, not the entry), and a closure must not open another cursor
on the same snapshot. And a second surface has to agree byte for byte with the first: the default
implementation is what makes that agreement free, because it *is* the iterator, and every override is
the thing under test.

**Order, not alternatives.** The visitor recovers 16 % of a raw primary walk (401 → 336 ns an
entry) and nothing on the typed verbs, while decisions 1 and 2 recover 3–6x on the paths they touch.
It is the third step, after both — and, measured, the smallest of the three by an order of magnitude.

## Rejected

**A second verb (`scan_rows`, `scan_documents_lazy`).** The same question with a different name:
"which payload do you want" is already a type parameter, and a verb would fork every future part of
the answer (fields for a primary are empty, includes do not exist) into a parallel API. `parts` is
the place the answer belongs; the primary's absence from it was an omission, not a design.

**A lending iterator instead of a visitor.** `ScanIter` is a public enum with one arm per engine, so
changing its item type from `(Vec<u8>, Vec<u8>)` to a borrow rewrites all nine `scan_range`
implementations (`fjall`, `redb`, `nest` three times, `changelog`, `testing`, the `okm-vector`
fixture, the default), every consumer (`okm-query`'s set operators, `graph`, `wire`, the lake, wasm)
from a `for` loop to a `while let` over a lending `next`, and the engine contract itself (ADR-0010) —
for a saving the visitor reaches without changing any of it. fjall cannot even produce a borrowed
item: `Guard::key`, `Guard::value` and `Guard::into_inner` all consume the guard and answer owned
`Slice`s, and `lsm_tree::IterGuard` has the same shape, so a lending contract would still need an
upstream change before the default engine could honour it.

**Rebuilding a sorted op index on each `get`.** Still `O(n log n)` per row when pushes and reads
interleave, which is exactly the `save_with_prev_into` pattern.

**Declaring `includes` for every column so scans can be covered.** That is the write-side mirror of
this ADR's problem: it moves the cost to every write and only pays for the columns the caller guessed
right.

## Consequences

`Hit::value()` changes meaning by access method — the payload on the primary, the `includes` bytes on
an index — so `Hit` documents it and the two `Part`s that read it (`Row`, `Include`) are the only
place that branch on `CARRIES_ROW`. `Part::Include` on the primary is a compile-time-empty selection
(`INCLUDES = ()`), not a runtime test.

The primary marker is emitted per document, so a hand-written `KvIndex` implementation (tests,
bindings) is no longer the only way to make a table scannable — but nothing in the assembly path
grows an argument: the marker is a type, not a value, and `Collection` does not know it exists.

`scan_documents_raw` stays: it answers the pair of slots (ADR-0035) and is not this verb.

**What this does not fix.** The 4.7x that a covered walk pays against SQLite's covering index is the
engine's iterator: the visitor takes the copies out of it (9 %), and the merge across memtable and
SSTs with an MVCC comparison per entry stays exactly where it is — closing that would take a
different engine or in-page records, not a read path. Point reads, writes and ingest were already
OKM's; the page, the batched load and the copies were the three measurable holes the comparison
found, and this closes them.