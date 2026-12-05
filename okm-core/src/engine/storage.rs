//! Storage abstraction: the sync [`VirtualStorage`] and async
//! The synchronous engine contract plus the shared batch carrier. Every backend
//! (fjall / redb / localStorage / the remote sender) implements it; the async
//! mirror and the engines that speak it live in `okm-async` (ADR-0059).
//! Unit tests run on [`crate::engine::ephemeral::EphemeralStore`]; the real-engine
//! matrix is `okm_core::testing::TestStore`, used by integration tests.

/// The exclusive upper bound of a prefix as a FULL key: increment the
/// last byte with carry (`[0x01, 0x7F]` -> `[0x01, 0x80]`). `None` when
/// the prefix is all `0xFF` (no finite terminator — the range is
/// unbounded). This is how prefix semantics ride on top of a range
/// primitive without a second physical operation.
pub fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    for b in end.iter_mut().rev() {
        if *b < 0xFF {
            *b += 1;
            return Some(end);
        }
        *b = 0x00;
    }
    None
}

/// The tables a store has attested in this process (ADR-0078).
///
/// A header is two to four bytes and the set holds one entry per table the store carries, so a
/// linear scan beats hashing at this size; the lock is taken on `open`, never on a write.
#[derive(Default)]
pub struct AttachSet(std::sync::Mutex<Vec<(Vec<u8>, &'static str)>>);

impl AttachSet {
    /// Has this header been attested by this declaration?
    ///
    /// The declaration is part of the key because two declarations can occupy one header: a
    /// `#[ok_shared_ns_in_tests]` twin, which exists precisely to be refused. Keyed by header
    /// alone, the twin would take the fast path and never be compared.
    pub fn contains(&self, header: &[u8], decl: &'static str) -> bool {
        let seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
        seen.iter().any(|(h, d)| h == header && *d == decl)
    }

    /// Record it. Called from attach, once per table per store per process.
    pub fn insert(&self, header: &[u8], decl: &'static str) {
        let mut seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.iter().any(|(h, d)| h == header && *d == decl) {
            seen.push((header.to_vec(), decl));
        }
    }
}

/// Minimal KV engine interface: one ordered-read primitive (`scan_range`)
/// plus point reads and batches. The `fjall` / `redb` features
/// each provide an implementation; unit tests run on
/// [`crate::engine::ephemeral::EphemeralStore`], and the real-engine matrix is
/// `okm_core::testing::TestStore` (ADR-0059).
/// How a range visitor answers (ADR-0083 §3): `Continue` reads on, `Break` stops
/// the walk, and an `Err` is the fail-stop the iterator would have delivered as
/// an item — a fold has somewhere to put a failure, so it does not have to wait
/// for one to arrive as data.
pub type Visit<'a> =
    &'a mut dyn FnMut(&[u8], &[u8]) -> crate::error::Result<std::ops::ControlFlow<()>>;

pub trait VirtualStorage {
    /// Announce that a table exists, so a wrapper that keeps history can learn about it
    /// (ADR-0074 §3).
    ///
    /// Called once per table per process, from attach — never from a write. The default is a
    /// no-op because an engine is a place to put bytes, not a place that keeps history; a
    /// store that does keep one overrides this and reads the table's meta row, which attach
    /// has just written. What travels is the compiled PLAN, not a header: attach has the
    /// declaration in hand and the log does not, so the one place that knows what the table is
    /// answers once, and every later commit indexes that answer (ADR-0074 §3).
    fn note_table(&self, _plan: &'static crate::model::table_plan::TablePlan) {}
    /// Has this store already attested this table? (ADR-0078)
    ///
    /// Attach is the only place a table is verified against its store, and nothing it checks can
    /// move under a running binary: the declaration is compiled in, and a store has one writer,
    /// so the row it wrote cannot change beneath it. A store that answered once can therefore
    /// answer from memory, and the second and every later `Collection::open` in the process
    /// costs a lookaside hit instead of a point read plus a schema comparison.
    ///
    /// The header (`[partition][ns]`) is the key, not the ns: two partitions are two tables.
    ///
    /// The default is `false` — always correct, and the behaviour every engine had before this
    /// method existed. A store opts in by carrying an [`AttachSet`] and forwarding both calls.
    /// The declaration is `std::any::type_name::<R>()` rather than a `TypeId`: `Document` does
    /// not require `'static`, and the key only has to be unique inside this process.
    fn attached(&self, _header: &[u8], _decl: &'static str) -> bool {
        false
    }

    /// Remember the attestation. Called by attach after the row was written or confirmed, never
    /// before, so a failed attach leaves no claim behind.
    fn mark_attached(&self, _header: &[u8], _decl: &'static str) {}
    /// Point write. `Err` is the engine refusing the bytes — the mirror of
    /// `get`'s error, and the reason this answers `Result` instead of `()`:
    /// a write that cannot report a refused commit has no error channel at all,
    /// so every backend used to swallow the failure as a panic in its own text
    /// (ADR-0037's follow-up, the storage trait).
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> crate::error::Result<()>;

    /// The same write from borrowed bytes — how the entry path hands over what it just built
    /// in the write's own buffer (ADR-0074 §3). The default copies into the owning form, so an
    /// engine that cannot take a span is correct if not optimal; the ones that can (every real
    /// one: their backends take `&[u8]`) override it and skip the copy entirely.
    fn put_bytes(&self, key: &[u8], value: &[u8]) -> crate::error::Result<()> {
        self.put(key.to_vec(), value.to_vec())
    }
    /// Point read. `Ok(None)` is "no such key" — the normal answer of a KV
    /// read, never an error. `Err` is the engine failing to answer at all
    /// (I/O, a fenced handle, a dead transport): the two used to be the same
    /// `None`, which made a read failure look like an absent row.
    fn get(&self, key: &[u8]) -> crate::error::Result<Option<Vec<u8>>>;
    /// Point delete. `Ok(())` also covers "there was nothing to delete": absence
    /// is not a failure, the same rule `get` follows for `Ok(None)`. `Err` is the
    /// engine refusing the operation.
    fn del(&self, key: &[u8]) -> crate::error::Result<()>;
    /// Prefix scan; returns each matching key's "suffix" (prefix removed).
    /// A convenience bound over [`scan_range`](Self::scan_range): the
    /// physical operation is the same ordered iteration, the prefix is
    /// the range whose end is the prefix's terminator (see
    /// [`prefix_end`]). Engines override when they have a native prefix
    /// scan (`scan_prefix(prefix, subrange)`) that beats a range.
    ///
    /// This is one of the two names that still answers a `Vec` (the other is
    /// [`commit_batch`](Self::commit_batch)); it derives from the ONE iterator
    /// primitive, so a backend that can only scan lazily pays nothing extra to
    /// satisfy it.
    fn scan_suffix(&self, prefix: &[u8]) -> crate::error::Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        for item in self.scan_range(prefix, prefix_end(prefix).as_deref()) {
            let (key, _) = item?;
            // The default MUST honor the documented return shape: `scan_range`
            // hands back FULL keys, so the prefix is stripped here. A default
            // that forwarded full keys kept every tail-slicing caller working
            // (they slice from the end) while silently turning every
            // LENGTH-based judgement into a no-op — an impl with only the raw
            // ops (a host-injected engine) then reported suffixes one prefix
            // too long, and exact matching could never fire there. The range
            // holds exactly the keys carrying `prefix`, so the slice is total;
            // `get` keeps it panic-free regardless. The value is discarded:
            // a suffix scan is a key question, and the pair iterator is the
            // shape the contract has.
            out.push(key.get(prefix.len()..).unwrap_or(&[]).to_vec());
        }
        Ok(out)
    }
    /// Range scan over FULL `(key, value)` pairs: `[begin, end)` in byte
    /// order — `None` end = unbounded. Begin is inclusive. This is the
    /// ONE ordered-read primitive of the engine contract; prefix scanning
    /// is its special case (see `scan_suffix`). Byte order == value
    /// order for every OKM-encoded field (BE fixed-width, VarInt's
    /// prefix-monotonic encoding), so a `1 < a < 100` predicate IS a
    /// key interval — the engine reads only rows inside it.
    ///
    /// The answer is LAZY, pulled on demand: half-way abandonment (LIMIT,
    /// first-match) costs only the reads actually performed. The opaque
    /// [`ScanIter`] is the trait's streaming contract — every native backend
    /// iterator (fjall `Iter`, redb `OwnedRange`, an async engine's
    /// iterator, the remote page) is 'static and owned, so wrapping is free;
    /// buffers never materialize unless the consumer collects. A caller that
    /// wants the keys or the pairs as a `Vec` writes
    /// `.collect::<crate::error::Result<Vec<_>>>()` — the eager form is the
    /// caller's mirror, not a second method. Engines with no streaming
    /// source state themselves as `ScanIter::Buffered`.
    ///
    /// Errors ride the ITEMS: a constructor cannot answer for a failure the
    /// engine only discovers per key, and swallowing it is how "failed" used
    /// to read as "empty" (ADR-0038).
    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> ScanIter;

    /// The same range, VISITED instead of pulled (ADR-0083 §3).
    ///
    /// [`scan_range`](Self::scan_range) hands every entry over as an owned
    /// `(Vec<u8>, Vec<u8>)`: two allocations and two copies per entry, which a
    /// caller that only FOLDS the bytes — a rebuild sweep, a reduce pass, a
    /// counter — pays and then throws away. This form hands the engine's own
    /// bytes to the visitor and copies nothing.
    ///
    /// The visitor's answer is a `ControlFlow`, so a fold can stop early (a
    /// LIMIT, a first match) without the engine reading on; `Break` ends the
    /// walk and is not an error. The bytes are valid only for the duration of
    /// the call: a visitor that keeps them must copy, and one that needs them
    /// after returning (buffering one side to compare against the other) belongs
    /// on the iterator — that is the set operators' shape, and they stay there.
    ///
    /// The default derives from `scan_range`, so an engine with nothing cheaper
    /// answers the same entries with the same copies; backends whose range hands
    /// out borrowed slices (redb's page cache, fjall's refcounted `Slice`)
    /// override it and skip both.
    fn scan_range_visit(
        &self,
        begin: &[u8],
        end: Option<&[u8]>,
        visit: Visit<'_>,
    ) -> crate::error::Result<()> {
        for item in self.scan_range(begin, end) {
            let (key, value) = item?;
            if visit(&key, &value)?.is_break() {
                break;
            }
        }
        Ok(())
    }
    /// Prefix scan returning `(key suffix, value)` pairs, in key order,
    /// is NOT a trait method — it lives as the free function
    /// [`scan_suffix_kv`] (ADR-0027).
    /// Commit an accumulated [`Batch`]: one engine-level write over
    /// all ops in the list. This is the cross-collection atomicity
    /// primitive (ADR-0003): single-collection writes are already atomic
    /// inside `Collection::put`; primary + index across two assembly
    /// points share one batch and commit once. Default replays the op
    /// list through put/del (single-threaded, so the sequence is atomic
    /// within the caller's write order); engines with a native batch API
    /// (fjall `Batch`, redb one write txn) override to execute the list
    /// as ONE engine-level atomic unit — the single WAL commit is real,
    /// not a replay.
    fn commit_batch(&self, batch: &Batch) -> crate::error::Result<()> {
        for (k, v) in batch.iter() {
            match v {
                Some(v) => self.put_bytes(k, v)?,
                None => self.del(k)?,
            }
        }
        Ok(())
    }
}

/// Prefix scan returning `(key suffix, value)` pairs, in key order:
/// ONE pass over [`VirtualStorage::scan_range`] (ADR-0027 moved this
/// off the trait — its old default derived from `scan_suffix` + `get`,
/// an N+1 shape no engine ever overrode).
pub fn scan_suffix_kv<S: VirtualStorage + ?Sized>(
    store: &S,
    prefix: &[u8],
) -> crate::error::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let end = prefix_end(prefix);
    let mut out = Vec::new();
    for item in store.scan_range(prefix, end.as_deref()) {
        let (mut full, v) = item?;
        // Drop the prefix from the key the iterator already allocated instead of copying
        // the suffix into a second buffer: the range guarantees the key starts with the
        // prefix, so this is a memmove inside one allocation, not two allocations.
        full.drain(..prefix.len().min(full.len()));
        out.push((full, v));
    }
    Ok(out)
}

/// The engine contract's streaming iterator, returned by
/// [`VirtualStorage::scan_range`]. An opaque enum over the
/// backends' native owned iterators rather than a `dyn` box: the enum
/// keeps `DoubleEndedIterator` — a consumer may walk the range
/// backwards (e.g. "last N entries") without a second buffer pass —
/// and [`ScanIter::seek`] repositions it.
/// Variants without a native backwards walk (an async-forward engine's
/// iterator, the remote buffered round trip) degrade to buffered
/// `next_back` over a materialized tail — semantics identical, laziness
/// lost only where the engine cannot give it back.
pub enum ScanIter {
    /// fjall: a `Snapshot` plus its cursor, so `seek` reopens the range on
    /// the same snapshot (`fjall_backend::FjallScan`), both directions.
    #[cfg(feature = "fjall")]
    Fjall(super::fjall_backend::FjallScan),
    /// redb: the `ReadTransaction` plus its `OwnedRange`, so `seek` reopens
    /// on the same snapshot (`redb_backend::RedbScan`), both directions.
    /// Boxed because this is the largest arm (the transaction and its range);
    /// the enum is created once per scan, so one allocation is cheaper than
    /// moving the whole thing around.
    #[cfg(feature = "redb")]
    Redb(Box<super::redb_backend::RedbScan>),
    /// Remote paged stream (ADR-0021): lazy over the wire, one
    /// OP_SCAN_STREAM page per refill; `next_back` degrades to buffered.
    Remote(super::nest::RemoteScanIter),
    /// Owning buffer: a non-streaming source, and any test map.
    Buffered(std::vec::IntoIter<crate::error::Result<(Vec<u8>, Vec<u8>)>>),
    /// The ephemeral engine's cursor (ADR-0071): a skip-list position that
    /// re-locks the store per item, so a scan never materializes the range.
    Ephemeral(crate::engine::ephemeral::EphemeralScan),
    /// An engine that lives OUTSIDE this crate (ADR-0059): type-erased because
    /// the iterator's type belongs to a crate core must not name. It is what
    /// keeps a scan lazy for engines that left — buffering would delete the
    /// guarantee ADR-0020 ruled, on the `LIMIT 10` over a million rows case.
    External(ExternalScan),
}

/// What an engine outside this crate hands a scan back as (ADR-0059): the
/// iterator type belongs to that crate, so the source is type-erased. The
/// wrapper adds the one thing a type-erased source cannot express — a place to
/// hold an item while a forward-only `seek` decides whether to keep it — so an
/// external engine still honors `ScanIter::seek`'s contract.
pub struct ExternalScan {
    inner: ExternalSource,
    /// One item pulled while seeking; handed out before the source.
    pending: Option<ExternalItem>,
}

/// One item a type-erased external scan yields.
type ExternalItem = crate::error::Result<(Vec<u8>, Vec<u8>)>;

/// The type-erased, forward-or-backward source behind an [`ExternalScan`].
type ExternalSource = Box<dyn DoubleEndedIterator<Item = ExternalItem> + Send>;

impl ExternalScan {
    pub fn new(inner: ExternalSource) -> Self {
        Self {
            inner,
            pending: None,
        }
    }

    /// Fallback seek: a type-erased `DoubleEndedIterator` has no cursor to
    /// move, so this drains forward, holding the first entry at or after
    /// `lower` (and any fault it meets) in `pending` so nothing is lost.
    fn seek(&mut self, lower: &[u8]) -> bool {
        while let Some(item) = self.pending.take().or_else(|| self.inner.next()) {
            match &item {
                Ok((k, _)) if k.as_slice() < lower => continue,
                // A fault is an answer, not an end: hand it out and say
                // "not exhausted".
                _ => {
                    self.pending = Some(item);
                    return true;
                }
            }
        }
        false
    }
}

impl Iterator for ExternalScan {
    type Item = crate::error::Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.pending.take().or_else(|| self.inner.next())
    }
}

impl DoubleEndedIterator for ExternalScan {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self.inner.next_back() {
            Some(item) => Some(item),
            // The held item is the only one left once the back is spent.
            None => self.pending.take(),
        }
    }
}

impl ScanIter {
    /// Reposition the scan at the first entry whose key is `>= lower`.
    ///
    /// FORWARD-ONLY: a `lower` at or behind the current position is a no-op
    /// that keeps the position. That is deliberate — a seek is a cursor move,
    /// not a re-query, so a caller walking ascending targets never pays to go
    /// back, and one walking descending targets keeps the position it has
    /// rather than silently re-reading rows it already consumed.
    ///
    /// `false` means the source has nothing at or after `lower` — the scan is
    /// exhausted. `true` means at least one item may still arrive; a fault
    /// item counts as an answer (it will surface on the next pull), never as
    /// an end. A seek that REOPENS the range (fjall, redb, remote) resets the
    /// back cursor to the range's end, so `next_back` afterwards walks the
    /// range from the top; a drain (buffered, external) has no cursor to
    /// reset and keeps the back position it already had.
    ///
    /// What each backend actually gets:
    ///
    /// - **fjall** — no native cursor seek (`fjall::Iter` is a boxed
    ///   `DoubleEndedIterator`; the crate has no `seek`), so the range is
    ///   reopened on the SAME [`Snapshot`](fjall::Snapshot) the scan was born
    ///   with. One snapshot per scan, shared by every seek.
    /// - **redb** — `OwnedRange` has no seek and redb's `Cursor` is behind its
    ///   `experimental-api-5` feature, so the range is reopened on the SAME
    ///   [`ReadTransaction`](redb::ReadTransaction) the iterator holds. This
    ///   is also why a scan opens one read transaction instead of one per
    ///   scan.
    /// - **remote** — the paged stream is repositioned and one page is
    ///   requested, so the answer is a real request and not a guess. Chunk
    ///   consistency is unchanged (ADR-0021: no snapshot across pages).
    /// - **ephemeral** (ADR-0071) — the skip-list cursor re-descends from the
    ///   key it last handed out, so a seek is a real cursor move and costs one
    ///   descent.
    /// - **buffered** (`ScanIter::Buffered`: mem/test maps, the slatedb sync
    ///   facade, a remote failure) — drain forward over the buffer. This is
    ///   NOT a real seek: it costs one step per skipped entry, and it exists
    ///   because a materialized `Vec` has no cursor to move. It inspects the
    ///   buffer without consuming, so a fault inside the skipped prefix still
    ///   surfaces on the next pull.
    /// - **external engines** (ADR-0059) — the same forward drain over the
    ///   type-erased source, holding the first hit so it is not lost.
    pub fn seek(&mut self, lower: &[u8]) -> bool {
        match self {
            #[cfg(feature = "fjall")]
            ScanIter::Fjall(it) => it.seek(lower),
            #[cfg(feature = "redb")]
            ScanIter::Redb(it) => it.seek(lower),
            ScanIter::Remote(it) => it.seek(lower),
            ScanIter::Buffered(it) => buffered_seek(it, lower),
            ScanIter::Ephemeral(it) => it.seek(lower),
            ScanIter::External(it) => it.seek(lower),
        }
    }
}

/// The buffered fallback: skip the leading entries that sort before `lower`
/// without consuming them (`as_slice` gives the lookahead), then report
/// whether anything is left. A fault in the skipped prefix stops the walk so
/// the next pull still reports it.
fn buffered_seek(
    it: &mut std::vec::IntoIter<crate::error::Result<(Vec<u8>, Vec<u8>)>>,
    lower: &[u8],
) -> bool {
    let mut skip = 0usize;
    for item in it.as_slice() {
        match item {
            Ok((k, _)) if k.as_slice() < lower => skip += 1,
            _ => break,
        }
    }
    if skip > 0 {
        it.nth(skip - 1);
    }
    !it.as_slice().is_empty()
}

impl Iterator for ScanIter {
    /// An error can surface mid-scan (a native iterator fault, a dropped
    /// transport on a remote page), so it rides the ITEM — the constructor
    /// cannot answer for it, and swallowing it is how "failed" used to read as
    /// "empty".
    type Item = crate::error::Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            #[cfg(feature = "fjall")]
            ScanIter::Fjall(it) => it.next(),
            #[cfg(feature = "redb")]
            ScanIter::Redb(it) => it.next(),
            ScanIter::Remote(it) => it.next(),
            ScanIter::Buffered(it) => it.next(),
            ScanIter::Ephemeral(it) => it.next(),
            ScanIter::External(it) => it.next(),
        }
    }
}

impl DoubleEndedIterator for ScanIter {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            #[cfg(feature = "fjall")]
            ScanIter::Fjall(it) => it.next_back(),
            #[cfg(feature = "redb")]
            ScanIter::Redb(it) => it.next_back(),
            ScanIter::Remote(it) => it.next_back(),
            ScanIter::Buffered(it) => it.next_back(),
            ScanIter::Ephemeral(it) => it.next_back(),
            ScanIter::External(it) => it.next_back(),
        }
    }
}

/// An engine that can be genuinely shared across hosts and handles:
/// the `shared_handle()` view IS the same physical keyspace (fjall's and
/// redb's handles are Arc-kernel and already behave this way).
/// `NestStorage` requires it — a nest wraps the engine in an
/// `Arc<Mutex<S>>`, and "wrapped" must mean shared, not copied.
/// Deep-copy-Clone engines (test maps) deliberately do not implement
/// this: a copied engine behind two hosts would silently fork the
/// keyspace.
pub trait SharedVirtualStorage: VirtualStorage {
    /// A handle to the same physical engine. Cheap; shares all state.
    fn shared_handle(&self) -> Self;
}

/// A BORROWED store is a store: `&S` forwards every method, so several
/// collections (and a caller's batch) can sit over ONE engine handle without
/// cloning it. Writes already take `&self` (ADR-0026); this is the type-level
/// half of the same claim, and it is what lets one capturing store
/// ([`crate::changelog::ChangelogStore`]) serve every collection in a process —
/// two decorators over one directory would be two writers on one segment number.
impl<S: VirtualStorage + ?Sized> VirtualStorage for &S {
    fn note_table(&self, plan: &'static crate::model::table_plan::TablePlan) {
        // A wrapper that forgets this one is a silent hole: attach speaks to `&store`, and the
        // log behind it would never learn the table.
        (**self).note_table(plan)
    }

    fn attached(&self, header: &[u8], decl: &'static str) -> bool {
        (**self).attached(header, decl)
    }

    fn mark_attached(&self, header: &[u8], decl: &'static str) {
        (**self).mark_attached(header, decl)
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> crate::error::Result<()> {
        (**self).put(key, value)
    }

    fn put_bytes(&self, key: &[u8], value: &[u8]) -> crate::error::Result<()> {
        (**self).put_bytes(key, value)
    }

    fn get(&self, key: &[u8]) -> crate::error::Result<Option<Vec<u8>>> {
        (**self).get(key)
    }

    fn del(&self, key: &[u8]) -> crate::error::Result<()> {
        (**self).del(key)
    }

    fn scan_suffix(&self, prefix: &[u8]) -> crate::error::Result<Vec<Vec<u8>>> {
        (**self).scan_suffix(prefix)
    }

    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> ScanIter {
        (**self).scan_range(begin, end)
    }

    fn commit_batch(&self, batch: &Batch) -> crate::error::Result<()> {
        (**self).commit_batch(batch)
    }
}

/// The batch carrier: an ordered op list, accumulated by callers and
/// consumed by one engine-level `commit_batch` (ADR-0027 retired the
/// `KvBatch` trait — `batch()` returned this concrete type, so no engine
/// could ever wrap a different carrier, and `KvBatch::commit` had zero
/// callers: the commit boundary is the engine method, never the carrier).
#[derive(Default, Clone)]
pub struct Batch {
    /// Every op's bytes, back to back.
    bytes: Vec<u8>,
    /// Where each op's key and value sit in `bytes`, in write order.
    pub ops: Vec<OpSpan>,
    /// Key hash → the newest op index holding it (ADR-0083 §2). Consulted by
    /// [`Batch::pending`]: a batch that reads through itself used to answer by
    /// walking `ops` backwards, which is one op per read and therefore
    /// quadratic over a batch (1 000 rows ≈ 4 000 ops ≈ 2 M comparisons per
    /// commit). `u32` because an op index is already a `u32` span.
    ///
    /// Empty until `ops.len()` reaches [`Batch::INDEX_THRESHOLD`]: a small
    /// batch walks faster than it hashes, and the write path's allocation
    /// ceilings (`tests/alloc_test.rs`) count every map growth on a warm write.
    index: std::collections::HashMap<u64, u32>,
    /// Whether `index` is being maintained. `ops` is `pub` for the plan builders
    /// that only read it, so a direct push would leave the index short — the flag
    /// only turns on after a build from the whole list, and `pending` walks
    /// whenever it is off.
    index_started: bool,
}

/// One op of a [`Batch`], by span into the batch's buffer: `(start, end)` for the key, and
/// the same for a value when the op is a put. Spans, not owned strings, so appending an op is
/// a copy into one buffer rather than two allocations (ADR-0074 §3) — the write path already
/// built the bytes once and the store will copy them again anyway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpSpan {
    pub key: (u32, u32),
    pub value: Option<(u32, u32)>,
}

impl Batch {
    /// The op count at which the key index starts paying for its allocations:
    /// below it the reverse walk is a handful of comparisons, above it the walk
    /// is what makes a batch quadratic.
    pub const INDEX_THRESHOLD: usize = 64;

    /// How many ops are buffered.
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Append one op in the pair form plans are built in (`None` = remove). The
    /// planning side speaks `(key, Option<value>)` because a plan may or may not carry
    /// bytes for an op; the batch is where that becomes a span either way.
    pub fn put_opt(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        match value {
            Some(value) => self.put(key, value),
            None => self.del(&key),
        }
    }

    /// Empty the op list, KEEPING the buffer: the next write of a collection that owns its
    /// batch reuses it (ADR-0074 §3 — the buffer is the write's, not the row's).
    pub fn clear(&mut self) {
        self.bytes.clear();
        self.ops.clear();
        self.index.clear();
        self.index_started = false;
    }

    pub fn put(&mut self, key: Vec<u8>, value: Vec<u8>) {
        self.put_bytes(&key, &value);
    }

    /// Append a put from borrowed bytes — the form the entry path hands over.
    pub fn put_bytes(&mut self, key: &[u8], value: &[u8]) {
        let key_start = self.bytes.len() as u32;
        self.bytes.extend_from_slice(key);
        let key_end = self.bytes.len() as u32;
        let value_start = self.bytes.len() as u32;
        self.bytes.extend_from_slice(value);
        let value_end = self.bytes.len() as u32;
        self.ops.push(OpSpan {
            key: (key_start, key_end),
            value: Some((value_start, value_end)),
        });
        self.note_op(key_hash(key));
    }

    pub fn del(&mut self, key: &[u8]) {
        let start = self.bytes.len() as u32;
        self.bytes.extend_from_slice(key);
        let end = self.bytes.len() as u32;
        self.ops.push(OpSpan {
            key: (start, end),
            value: None,
        });
        self.note_op(key_hash(key));
    }

    /// Keep the key index current — only once it exists. Before the threshold the
    /// index is off and this is a branch.
    fn note_op(&mut self, hash: u64) {
        if self.index_started {
            self.index.insert(hash, self.ops.len() as u32 - 1);
        }
    }

    /// Build the key index from the whole op list (ADR-0083 §2). Called when a
    /// read-through finds the list long enough to be worth it; everything after
    /// this point maintains it incrementally.
    fn build_index(&mut self) {
        self.index.clear();
        self.index.reserve(self.ops.len());
        for idx in 0..self.ops.len() {
            let key = resolve(&self.bytes, self.ops[idx]).0;
            self.index.insert(key_hash(key), idx as u32);
        }
        self.index_started = true;
    }

    /// Append another batch's ops, spans rebased onto this buffer — how a plan
    /// assembled in pieces (a row plan plus its path-index sweep) becomes one
    /// carrier without walking pairs.
    pub fn append(&mut self, other: &Batch) {
        let base = self.bytes.len() as u32;
        self.bytes.extend_from_slice(&other.bytes);
        self.ops.reserve(other.ops.len());
        for op in &other.ops {
            // The hash comes from the OP'S OWN buffer: its spans are still
            // relative to `other` at this point.
            let hash = key_hash(resolve(&other.bytes, *op).0);
            self.ops.push(OpSpan {
                key: (op.key.0 + base, op.key.1 + base),
                value: op.value.map(|(start, end)| (start + base, end + base)),
            });
            self.note_op(hash);
        }
    }

    /// The newest op for `key`, read through a `&mut` so a big batch can turn the
    /// index on first: `Some(None)` is a delete that shadows earlier puts,
    /// `Some(Some(v))` a put, `None` no op at all (ADR-0083 §2).
    pub fn pending_mut(&mut self, key: &[u8]) -> Option<Option<&[u8]>> {
        if !self.index_started && self.ops.len() >= Self::INDEX_THRESHOLD {
            self.build_index();
        }
        self.pending(key)
    }

    /// The newest op for `key` against whatever index state exists: a probe when
    /// the index is on, the reverse walk before it starts.
    ///
    /// A MISS is an answer, not a reason to walk. Once the index is on it holds
    /// every op the batch has made, so a key it does not know is a key the batch
    /// has not touched — and a caller reading keys that are NOT pending (a load:
    /// every row is new) would otherwise walk the whole op list per read, which
    /// is the quadratic this index was built to remove. Only a hash COLLISION —
    /// a probe that lands on different bytes — falls back to the walk, because
    /// the map remembers one op per hash and a second key sharing it is the one
    /// thing the probe cannot rule out.
    pub fn pending(&self, key: &[u8]) -> Option<Option<&[u8]>> {
        if self.index_started
            && let Some(&idx) = self.index.get(&key_hash(key))
        {
            let (k, v) = resolve(&self.bytes, self.ops[idx as usize]);
            if k == key {
                return Some(v);
            }
            return self.walk(key);
        }
        if self.index_started {
            return None;
        }
        self.walk(key)
    }

    /// The newest op for `key`, walking the op list backwards — what `pending`
    /// is before the index starts, and its collision fallback after.
    fn walk(&self, key: &[u8]) -> Option<Option<&[u8]>> {
        self.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    /// The batch's ops as `(key, value-when-a-put)`, in write order.
    pub fn iter(&self) -> Ops<'_> {
        Ops {
            bytes: &self.bytes,
            ops: &self.ops,
            front: 0,
            back: self.ops.len(),
        }
    }

    /// The ops as owned pairs — for the callers that must keep them (a remote frame, a test
    /// assertion). The write path does not: it hands the spans to `commit_batch` directly.
    pub fn collect_pairs(&self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        self.iter()
            .map(|(k, v)| (k.to_vec(), v.map(<[u8]>::to_vec)))
            .collect()
    }
}

impl PartialEq for Batch {
    /// Equal when they carry the same ops with the same bytes — the comparison a plan's
    /// `PartialEq` needs, and the reason spans are resolved rather than compared.
    fn eq(&self, other: &Self) -> bool {
        self.ops.len() == other.ops.len() && self.iter().eq(other.iter())
    }
}

impl Eq for Batch {}

impl std::fmt::Debug for Batch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Batch")
            .field("ops", &DebugOps(self))
            .finish()
    }
}

struct DebugOps<'a>(&'a Batch);

impl std::fmt::Debug for DebugOps<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut list = f.debug_list();
        for (key, value) in self.0.iter() {
            list.entry(&(String::from_utf8_lossy(key), value.map(|v| v.len())));
        }
        list.finish()
    }
}

/// [`Batch::iter`]: spans resolved against the batch's buffer. Concrete (not `impl Iterator`)
/// because the staging path needs `Clone` to count before it writes, and an `impl` type cannot
/// promise that.
#[derive(Clone)]
pub struct Ops<'a> {
    bytes: &'a [u8],
    ops: &'a [OpSpan],
    front: usize,
    back: usize,
}

impl<'a> Iterator for Ops<'a> {
    type Item = (&'a [u8], Option<&'a [u8]>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        let op = self.ops[self.front];
        self.front += 1;
        Some(resolve(self.bytes, op))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.back - self.front;
        (left, Some(left))
    }
}

impl DoubleEndedIterator for Ops<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        self.back -= 1;
        Some(resolve(self.bytes, self.ops[self.back]))
    }
}

impl ExactSizeIterator for Ops<'_> {}

/// FNV-1a, 64-bit — the batch index's key hash (ADR-0083 §2). Not a security
/// hash: the index compares the bytes after a probe, so a collision costs a
/// reverse walk, never a wrong answer.
fn key_hash(key: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in key {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn resolve(bytes: &[u8], op: OpSpan) -> (&[u8], Option<&[u8]>) {
    let key = &bytes[op.key.0 as usize..op.key.1 as usize];
    let value = op
        .value
        .map(|(start, end)| &bytes[start as usize..end as usize]);
    (key, value)
}

/// A batch seen as a *writer* the semantic write path can use (ADR-0031):
/// reads consult the batch's pending ops first (last op per key wins),
/// then fall through to the store; writes only accumulate into the batch.
/// Nothing reaches the engine until the caller's own `commit_batch`.
///
/// This is what lets `Collection::save_with_prev_into` run the reduce
/// fold/unfold through a batch: the read-modify-write of a group
/// accumulator needs a `get`, and `Batch` alone has none — so a
/// same-group fold would read the pre-batch value twice and double-count.
/// Read-through also covers the batch's own writes, in order.
///
/// `VirtualStorage`'s writes take `&self` (ADR-0026), so the borrowed
/// batch sits behind a `RefCell`; the caller keeps ownership and gets the
/// accumulated ops back when the adapter is dropped.
///
/// **Point reads only.** A scan that merges pending ops with the store's
/// iterator is a different operation (read, decide, then open a batch),
/// and a partial view would be worse than none: every scan shape
/// (`scan_range`, and `scan_suffix` which derives from it) answers the
/// contract's one failure item instead of a view.
pub struct BatchStore<'a, S: VirtualStorage> {
    store: &'a S,
    batch: std::cell::RefCell<&'a mut Batch>,
}

impl<'a, S: VirtualStorage> BatchStore<'a, S> {
    pub fn new(store: &'a S, batch: &'a mut Batch) -> Self {
        Self {
            store,
            batch: std::cell::RefCell::new(batch),
        }
    }
}

impl<S: VirtualStorage> VirtualStorage for BatchStore<'_, S> {
    fn note_table(&self, plan: &'static crate::model::table_plan::TablePlan) {
        self.store.note_table(plan)
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> crate::error::Result<()> {
        // Buffering an op cannot fail; the commit is where the engine answers.
        self.batch.borrow_mut().put(key, value);
        Ok(())
    }

    fn put_bytes(&self, key: &[u8], value: &[u8]) -> crate::error::Result<()> {
        // A batch owns its ops (it outlives the write), so the span has to become bytes — and
        // `Batch::put_bytes` is that one copy, straight into the batch's buffer. Going through
        // `put` first cost two `to_vec` allocations per op for bytes the buffer copied anyway.
        self.batch.borrow_mut().put_bytes(key, value);
        Ok(())
    }

    fn get(&self, key: &[u8]) -> crate::error::Result<Option<Vec<u8>>> {
        // Newest op wins: a put-then-del leaves a `del` that shadows the
        // put, a del-then-put leaves the put — both answer correctly. The
        // batch answers it through its key index (ADR-0083 §2), not by walking
        // the op list.
        let mut batch = self.batch.borrow_mut();
        match batch.pending_mut(key) {
            Some(v) => Ok(v.map(<[u8]>::to_vec)),
            None => self.store.get(key),
        }
    }

    fn del(&self, key: &[u8]) -> crate::error::Result<()> {
        // Buffering an op cannot fail; the commit is where the engine answers.
        self.batch.borrow_mut().del(key);
        Ok(())
    }

    fn scan_range(&self, _begin: &[u8], _end: Option<&[u8]>) -> ScanIter {
        // Every scan shape funnels through here; the contract's error rides
        // the ITEM, so a scan over a batch answers one failure instead of a
        // partial view.
        ScanIter::Buffered(vec![Err(crate::error::Error::ScanThroughBatch)].into_iter())
    }
}

#[cfg(test)]
mod tests {
    use super::Batch;

    fn key(n: u32) -> Vec<u8> {
        n.to_be_bytes().to_vec()
    }

    /// The index must never answer differently from the walk it replaced
    /// (ADR-0083 §2): the same questions before the threshold (walking) and
    /// after it (probing), with a delete shadowing a put and a put shadowing a
    /// delete.
    #[test]
    fn pending_answers_the_same_before_and_after_the_index_starts() {
        let mut batch = Batch::default();
        for n in 0..(Batch::INDEX_THRESHOLD as u32 + 8) {
            batch.put(key(n), vec![n as u8]);
        }
        batch.del(&key(3));
        batch.put(key(4), vec![9]);

        // Before: no read has happened, so this is the walk.
        assert!(!batch.index_started);
        let walked: Vec<_> = (0..(Batch::INDEX_THRESHOLD as u32 + 10))
            .map(|n| batch.pending(&key(n)).map(|v| v.map(<[u8]>::to_vec)))
            .collect();
        assert!(walked[0].is_some() && walked[0].as_ref().unwrap().is_some());
        assert!(
            walked[3].as_ref().unwrap().is_none(),
            "the delete shadows the put"
        );
        assert_eq!(walked[4].as_ref().unwrap().as_deref(), Some(&[9u8][..]));
        assert!(
            walked[Batch::INDEX_THRESHOLD + 9].is_none(),
            "never written"
        );

        // After: the same questions, answered by the index.
        let _ = batch.pending_mut(&key(0));
        assert!(batch.index_started);
        let probed: Vec<_> = (0..(Batch::INDEX_THRESHOLD as u32 + 10))
            .map(|n| batch.pending_mut(&key(n)).map(|v| v.map(<[u8]>::to_vec)))
            .collect();
        assert_eq!(walked, probed);
    }

    /// `append` hashes each op out of the batch it comes FROM — its spans are
    /// relative to that buffer until they are rebased.
    #[test]
    fn append_indexes_the_keys_of_the_source_batch() {
        let mut source = Batch::default();
        source.put(b"alpha".to_vec(), b"1".to_vec());
        source.put(b"beta".to_vec(), b"2".to_vec());

        let mut target = Batch::default();
        for _ in 0..Batch::INDEX_THRESHOLD {
            target.put(b"filler".to_vec(), b"f".to_vec());
        }
        target.append(&source);

        let _ = target.pending_mut(b"alpha");
        assert!(target.index_started);
        assert_eq!(
            target.pending(b"beta").map(|v| v.map(<[u8]>::to_vec)),
            Some(Some(b"2".to_vec()))
        );
        assert_eq!(target.pending(b"gamma"), None);
    }

    /// A reused batch drops the index with its ops: the next batch must not
    /// inherit the previous one's answers.
    #[test]
    fn clear_drops_the_index() {
        let mut batch = Batch::default();
        for n in 0..(Batch::INDEX_THRESHOLD as u32) {
            batch.put(key(n), vec![1]);
        }
        let _ = batch.pending_mut(&key(0));
        assert!(batch.index_started);
        batch.clear();
        assert!(!batch.index_started);
        assert_eq!(batch.pending(&key(0)), None);
    }
}
