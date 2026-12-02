//! slatedb engine adapter: `SlatedbStore` (async engine over object storage).
//!
//! slatedb is an async API with immutable borrows (WAL/flush managed
//! internally), so this module wraps it for the async world; the async
//! engine contract itself — `VirtualStorageAsync` — lives in
//! `engine::storage` (ADR-0028: the aligned surface is the engine
//! contract, not a slatedb property). Object stores are constructed via
//! the `slatedb::object_store` re-export so versions always match
//! slatedb's internals.

use okm_core::engine::storage::VirtualStorage;
// The trait + the pair-scan twin live in this crate's `storage` (ADR-0028
// moved them beside the engines, ADR-0059 moved the whole face out of core);
// re-exported here so the slatedb-era import path keeps resolving.
pub use crate::storage::{VirtualStorageAsync, scan_suffix_kv_async};
use slatedb::Db;
use slatedb::object_store::ObjectStore;
use std::ops::RangeFull;
use std::sync::Arc;

/// Owned lazy adapter over the slatedb driver thread: the iterator holds a cursor the DRIVER
/// keeps, and pulls a batch at a time.
///
/// It used to hold a per-item channel the driver filled by looping over the range inside its
/// command loop — so one open scan stopped every other command until it ended, and a slow
/// consumer grew an unbounded buffer in the driver. Pull-shaped now: the driver answers
/// `ScanNext` with up to [`SCAN_BATCH`] entries and then goes back to serving commands, so the
/// cost of an open scan is one round trip per batch and the consumer pays only for what it
/// reads. Backwards walk (`next_back`) has no native counterpart — it drains the rest of the
/// range once and reads from the tail (laziness lost, semantics kept — the old shape's trade).
pub struct SlatedbIter {
    /// The driver, so the iterator can ask for its next batch. A dead driver is a fault item.
    tx: Arc<std::sync::mpsc::Sender<Cmd>>,
    /// The driver's cursor. `None` once the range is exhausted or the driver is gone.
    id: Option<u64>,
    /// Entries pulled but not handed out yet.
    buf: std::collections::VecDeque<(Vec<u8>, Vec<u8>)>,
    done: bool,
    back_buf: Option<BackBuf>,
}

/// How many entries one `ScanNext` brings back.
///
/// One entry per round trip would make a walk pay a channel crossing per key; unbounded batches
/// are what the old channel did. This is the middle: the driver does a fixed amount of work
/// before it answers, so a second command queued behind a scan waits for a batch, not a range.
pub(crate) const SCAN_BATCH: usize = 128;

/// One batch an open range hands back: the entries, and whether the range ended with them (so
/// the consumer knows this was the last pull without asking again).
type ScanBatch = (Vec<(Vec<u8>, Vec<u8>)>, bool);

/// The driver's answer to one `ScanNext`: a batch, the end of the range, or a fault.
type ScanReply = std::sync::mpsc::Sender<Result<Option<ScanBatch>, String>>;

/// Entries an iterator has pulled but not handed out yet.
type Entries = Vec<(Vec<u8>, Vec<u8>)>;

impl SlatedbIter {
    /// Ask the driver for one batch. `Ok(None)` is the end of the range.
    fn pull(&mut self) -> Result<Option<Entries>, String> {
        let Some(id) = self.id else {
            return Ok(None);
        };
        let (tx, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::ScanNext { id, reply: tx }).is_err() {
            self.id = None;
            return Err("slatedb driver gone mid-scan".to_string());
        }
        match rx.recv() {
            Ok(Ok(Some((batch, finished)))) => {
                if finished {
                    self.id = None;
                }
                Ok(Some(batch))
            }
            // The driver walked the range to its end: nothing more will come.
            Ok(Ok(None)) => {
                self.id = None;
                Ok(None)
            }
            Ok(Err(text)) => {
                self.id = None;
                Err(text)
            }
            Err(e) => {
                self.id = None;
                Err(format!("slatedb driver reply missing: {e}"))
            }
        }
    }
}

impl Iterator for SlatedbIter {
    type Item = okm_core::error::Result<(Vec<u8>, Vec<u8>)>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            // A back pull materialized the rest of the range into `back_buf`,
            // reversed: its FAR end is the next item in forward order. Feeding
            // `next` from there keeps a mix of the two directions meeting in
            // the middle instead of dropping the entries the forward walk had
            // not reached.
            return self.back_buf.as_mut().and_then(|b| b.next_back());
        }
        loop {
            if let Some(kv) = self.buf.pop_front() {
                return Some(Ok(kv));
            }
            match self.pull() {
                Ok(Some(batch)) => self.buf.extend(batch),
                // The driver reported a fault: the item says so and the scan ends.
                Ok(None) => {
                    self.done = true;
                    return None;
                }
                Err(text) => {
                    self.done = true;
                    return Some(Err(okm_core::error::Error::Engine(text)));
                }
            }
        }
    }
}

impl DoubleEndedIterator for SlatedbIter {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.back_buf.is_none() {
            // Everything not yet consumed, in reverse: what the iterator is holding plus the
            // rest of the range, pulled batch by batch to its end.
            let mut tail: Vec<okm_core::error::Result<(Vec<u8>, Vec<u8>)>> =
                self.buf.drain(..).map(Ok).collect();
            while let Ok(Some(batch)) = self.pull() {
                tail.extend(batch.into_iter().map(Ok));
            }
            tail.reverse();
            self.back_buf = Some(tail.into_iter());
            self.done = true;
            self.buf.clear();
        }
        self.back_buf.as_mut().and_then(std::iter::Iterator::next)
    }
}

impl Drop for SlatedbIter {
    /// Tell the driver to forget a cursor nobody will read again. Exhaustion already did it;
    /// this is the other exit — a consumer that stopped early.
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = self.tx.send(Cmd::ScanClose { id });
        }
    }
}

/// The reverse buffer `next_back` drains into (pairs, or the one fault item).
type BackBuf = std::vec::IntoIter<okm_core::error::Result<(Vec<u8>, Vec<u8>)>>;

/// Commands the driver thread executes against the async Db. Every
/// arm is flat (no re-entrant nesting — okm's call shapes are engine
/// methods only, the same rule the old shared-runtime doc recorded).
enum Cmd {
    Put {
        key: Vec<u8>,
        value: Vec<u8>,
        /// The engine's answer, not just "accepted": the caller is a write verb
        /// that owes its own caller a `Result`, so the driver cannot swallow an
        /// I/O refusal into its own panic (ADR-0039).
        reply: std::sync::mpsc::Sender<Result<(), String>>,
    },
    Get {
        key: Vec<u8>,
        reply: std::sync::mpsc::Sender<Result<Option<Vec<u8>>, String>>,
    },
    Del {
        key: Vec<u8>,
        reply: std::sync::mpsc::Sender<Result<(), String>>,
    },
    /// Full keys in [begin, end) (the `scan_range_sync` contract);
    /// `end: None` = unbounded tail.
    ScanRange {
        begin: Vec<u8>,
        end: Option<Vec<u8>>,
        reply: std::sync::mpsc::Sender<Result<Vec<Vec<u8>>, String>>,
    },
    /// Keys MINUS the prefix under `prefix` (the `scan_suffix_sync`
    /// contract).
    ScanSuffix {
        prefix: Vec<u8>,
        reply: std::sync::mpsc::Sender<Result<Vec<Vec<u8>>, String>>,
    },
    /// Open a range: the driver keeps its place and answers an id, then goes back to serving
    /// commands. Reading happens in `ScanNext`, a batch at a time.
    ScanOpen {
        begin: Vec<u8>,
        end: Option<Vec<u8>>,
        reply: std::sync::mpsc::Sender<u64>,
    },
    /// Take up to `SCAN_BATCH` entries from an open range. The flag says the range ended, so
    /// the consumer knows this batch was its last; `Ok(None)` means it was over already.
    ScanNext {
        id: u64,
        reply: ScanReply,
    },
    /// Forget a range whose consumer stopped reading (`Drop`, not exhaustion).
    ScanClose { id: u64 },
}

/// Where an open scan stands: the range, and the last key it handed out.
///
/// The cursor is a KEY, not a live iterator. That is what lets the driver do a fixed amount of
/// work per command: a slatedb iterator is only good inside the `block_on` that created it —
/// created in one and advanced in another, it answers "end of range" at once — so each batch
/// re-opens the range just past this key.
struct ScanCursor {
    begin: Vec<u8>,
    end: Option<Vec<u8>>,
    last: Option<Vec<u8>>,
}

/// Sync facade over a slatedb instance: a DEDICATED driver thread owns
/// the current-thread runtime and the Db, and executes commands from a
/// channel. This is what the sync `VirtualStorage` tests and engines
/// run on — the in-memory object store gives a zero-fs test engine; a
/// real object store gives production.
///
/// Why a thread and not a held runtime: `Runtime::block_on` panics
/// when called from a thread that already has a tokio context entered
/// — aura's realm line constructs and drives injections inside
/// `spawn_blocking`, which KEEPS the context. The old shape (runtime
/// handle + block_on per call) worked only for consumers outside any
/// runtime, and that assumption silently broke the first time a real
/// host embedded the engine. Commands cross an mpsc instead: the
/// consumer blocks on the channel, never on `block_on`.
pub struct SlatedbSync {
    tx: Arc<std::sync::mpsc::Sender<Cmd>>,
}

/// Run the command loop for one Db.
///
/// `durable` decides whether a single write waits for the WAL before it returns.
/// It is a property of the STORE, not of the caller, because it is about what
/// there is to recover: the in-memory object store dies with the process, so the
/// wait buys nothing — and it costs a LOT: `await_durable` waits for the next WAL
/// flush, whose default interval is 100 ms, so a serial put loop runs at 10
/// writes/second (measured: 101 ms per put, flat, no matter how big the store is).
fn drive(rt: tokio::runtime::Runtime, db: Db, rx: std::sync::mpsc::Receiver<Cmd>, durable: bool) {
    // Open scans, owned by this thread. A cursor lives between commands, which is what makes a
    // scan pull-shaped: the driver advances it by one batch and returns to the queue.
    let mut cursors: std::collections::HashMap<u64, ScanCursor> = std::collections::HashMap::new();
    let mut next_cursor: u64 = 0;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Put { key, value, reply } => {
                let out = rt.block_on(async {
                    let h = db.put(key, value).await?;
                    if durable {
                        h.await_durable().await
                    } else {
                        Ok(())
                    }
                });
                let _ = reply.send(out.map_err(|e| e.to_string()));
            }
            Cmd::Get { key, reply } => {
                let out = rt.block_on(db.get(&key)).map(|v| v.map(|v| v.to_vec()));
                let _ = reply.send(out.map_err(|e| e.to_string()));
            }
            Cmd::Del { key, reply } => {
                let out = rt.block_on(async {
                    let h = db.delete(key).await?;
                    if durable {
                        h.await_durable().await
                    } else {
                        Ok(())
                    }
                });
                let _ = reply.send(out.map_err(|e| e.to_string()));
            }
            Cmd::ScanRange { begin, end, reply } => {
                let out = rt.block_on(async {
                    let mut it = match &end {
                        Some(end) => {
                            db.scan_prefix(b"", begin.as_slice()..end.as_slice())
                                .await?
                        }
                        None => db.scan_prefix(b"", begin.as_slice()..).await?,
                    };
                    let mut out = Vec::new();
                    while let Some(kv) = it.next().await? {
                        out.push(kv.key.to_vec());
                    }
                    Ok::<Vec<Vec<u8>>, slatedb::Error>(out)
                });
                let _ = reply.send(out.map_err(|e| e.to_string()));
            }
            Cmd::ScanSuffix { prefix, reply } => {
                let out = rt.block_on(async {
                    let mut it = db.scan_prefix(&prefix, RangeFull).await?;
                    let mut out = Vec::new();
                    while let Some(kv) = it.next().await? {
                        out.push(kv.key[prefix.len()..].to_vec());
                    }
                    Ok::<Vec<Vec<u8>>, slatedb::Error>(out)
                });
                let _ = reply.send(out.map_err(|e| e.to_string()));
            }
            Cmd::ScanOpen { begin, end, reply } => {
                cursors.insert(
                    next_cursor,
                    ScanCursor {
                        begin,
                        end,
                        last: None,
                    },
                );
                next_cursor += 1;
                let _ = reply.send(next_cursor - 1);
            }
            Cmd::ScanNext { id, reply } => {
                let Some(cursor) = cursors.get_mut(&id) else {
                    let _ = reply.send(Err(format!("scan {id} is not open")));
                    continue;
                };
                let step = rt.block_on(async {
                    use std::ops::Bound;
                    // Just past the last key handed out: the range is re-opened, never
                    // resumed, because the iterator that made it cannot outlive this call.
                    let lower = match &cursor.last {
                        Some(last) => Bound::Excluded(last.clone()),
                        None => Bound::Included(cursor.begin.clone()),
                    };
                    let upper = match &cursor.end {
                        Some(end) => Bound::Excluded(end.clone()),
                        None => Bound::Unbounded,
                    };
                    let mut it = db.scan_prefix(b"", (lower, upper)).await?;
                    let mut batch = Vec::with_capacity(SCAN_BATCH.min(64));
                    let mut ended = false;
                    while batch.len() < SCAN_BATCH {
                        match it.next().await? {
                            Some(kv) => {
                                cursor.last = Some(kv.key.to_vec());
                                batch.push((kv.key.to_vec(), kv.value.to_vec()));
                            }
                            // The range is finished inside this batch: say so with it, so the
                            // consumer does not need one more round trip to learn it.
                            None => {
                                ended = true;
                                break;
                            }
                        }
                    }
                    Ok::<_, slatedb::Error>(Some((batch, ended)))
                });
                let step = step.map_err(|e| e.to_string());
                if matches!(&step, Ok(None) | Err(_)) {
                    cursors.remove(&id);
                }
                let _ = reply.send(step);
            }
            // A consumer that stopped reading early: nothing is owed to it.
            Cmd::ScanClose { id } => {
                cursors.remove(&id);
            }
        }
    }
}

impl SlatedbSync {
    /// In-memory instance: zero fs, per-test isolation by construction
    /// (each call builds a fresh InMemory object store). The open runs
    /// on the driver thread — the caller may hold a tokio context, and
    /// `block_on` there panics.
    // Construction, once per store: a machine that cannot build a current-thread
    // runtime or spawn the driver thread cannot host a store at all.
    #[allow(
        clippy::expect_used,
        clippy::unwrap_in_result,
        clippy::panic_in_result_fn
    )]
    pub fn open_mem(name: &str) -> Result<Self, slatedb::Error> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let name = name.to_string();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio current-thread runtime");
            let store: Arc<dyn ObjectStore> =
                Arc::new(slatedb::object_store::memory::InMemory::new());
            match rt.block_on(slatedb::Db::open(format!("/{name}"), store)) {
                Ok(db) => {
                    let _ = ready_tx.send(Ok(()));
                    // Not durable on purpose: see `drive`. Nothing to recover, and
                    // the wait is 100 ms per write.
                    drive(rt, db, cmd_rx, false);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        });
        ready_rx.recv().expect("slatedb open thread")?;
        Ok(Self {
            tx: Arc::new(cmd_tx),
        })
    }

    /// Sync adapter over an already-open async Db (the production
    /// shape: the caller built the Db on its own runtime; this hands
    /// the Db AND the runtime to a driver thread).
    ///
    /// Writes here wait for the WAL, because this Db is somebody's durable
    /// store — see [`drive`] for what that costs and why the in-memory
    /// constructor opts out. A host that opens slatedb over an in-memory object
    /// store should either build it with a small `flush_interval` or route through
    /// [`SlatedbSync::open_mem`].
    pub fn from_db(rt: tokio::runtime::Runtime, db: Db) -> Self {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || drive(rt, db, cmd_rx, true));
        Self {
            tx: Arc::new(cmd_tx),
        }
    }

    /// One round trip whose answer is `Result<_, String>`: the driver's verdict
    /// reaches the caller as a value instead of a panic on a thread nobody can
    /// see. Every read and write verb rides this.
    fn request<R>(
        &self,
        make: impl FnOnce(std::sync::mpsc::Sender<Result<R, String>>) -> Cmd,
    ) -> okm_core::error::Result<R> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.tx
            .send(make(tx))
            .map_err(|e| okm_core::error::Error::Engine(format!("slatedb driver gone: {e}")))?;
        match rx.recv() {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(text)) => Err(okm_core::error::Error::Engine(text)),
            Err(e) => Err(okm_core::error::Error::Engine(format!(
                "slatedb driver reply missing: {e}"
            ))),
        }
    }

    /// Open a range and answer its id — the consumer then pulls batches from it.
    fn open_scan(&self, begin: &[u8], end: Option<&[u8]>) -> okm_core::error::Result<u64> {
        let begin = begin.to_vec();
        let end = end.map(|e| e.to_vec());
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .send(Cmd::ScanOpen { begin, end, reply })
            .map_err(|e| okm_core::error::Error::Engine(format!("slatedb driver gone: {e}")))?;
        rx.recv().map_err(|e| {
            okm_core::error::Error::Engine(format!("slatedb driver reply missing: {e}"))
        })
    }
}

/// A slatedb wrapper: the ns prefix rides the key encoding, so one Db carries every edge type.
pub struct SlatedbStore {
    db: Db,
}

impl SlatedbStore {
    pub async fn open(path: &str, store: Arc<dyn ObjectStore>) -> Result<Self, slatedb::Error> {
        Ok(Self {
            db: Db::open(path, store).await?,
        })
    }

    pub fn from_db(db: Db) -> Self {
        Self { db }
    }
}

impl VirtualStorageAsync for SlatedbStore {
    async fn put(&self, key: Vec<u8>, value: Vec<u8>) -> okm_core::error::Result<()> {
        let h = self
            .db
            .put(key, value)
            .await
            .map_err(|e| okm_core::error::Error::Engine(e.to_string()))?;
        // The durable wait mirrors the sync engines' WAL boundary: `Ok` here
        // means the store HAS the bytes, not just that it accepted the call.
        h.await_durable()
            .await
            .map_err(|e| okm_core::error::Error::Engine(e.to_string()))
    }
    async fn get(&self, key: &[u8]) -> okm_core::error::Result<Option<Vec<u8>>> {
        self.db
            .get(key)
            .await
            .map(|v| v.map(|v| v.to_vec()))
            .map_err(|e| okm_core::error::Error::Engine(e.to_string()))
    }
    async fn del(&self, key: &[u8]) -> okm_core::error::Result<()> {
        let h = self
            .db
            .delete(key)
            .await
            .map_err(|e| okm_core::error::Error::Engine(e.to_string()))?;
        h.await_durable()
            .await
            .map_err(|e| okm_core::error::Error::Engine(e.to_string()))
    }
    async fn scan_suffix(&self, prefix: &[u8]) -> okm_core::error::Result<Vec<Vec<u8>>> {
        let mut it = self
            .db
            .scan_prefix(prefix, RangeFull)
            .await
            .map_err(|e| okm_core::error::Error::Engine(e.to_string()))?;
        let mut out = Vec::new();
        loop {
            let kv = it
                .next()
                .await
                .map_err(|e| okm_core::error::Error::Engine(e.to_string()))?;
            match kv {
                Some(kv) => out.push(kv.key[prefix.len()..].to_vec()),
                None => break,
            }
        }
        Ok(out)
    }
    async fn scan_range(
        &self,
        begin: &[u8],
        end: Option<&[u8]>,
    ) -> okm_core::error::Result<Vec<Vec<u8>>> {
        if let Some(end) = end
            && end <= begin
        {
            return Ok(Vec::new());
        }
        // The subrange is relative to the prefix (slatedb semantics);
        // an empty prefix makes the FULL-key range the subrange.
        let mut it = match end {
            Some(end) => self.db.scan_prefix(b"", begin..end).await,
            None => self.db.scan_prefix(b"", begin..).await,
        }
        .map_err(|e| okm_core::error::Error::Engine(e.to_string()))?;
        let mut out = Vec::new();
        loop {
            let kv = it
                .next()
                .await
                .map_err(|e| okm_core::error::Error::Engine(e.to_string()))?;
            match kv {
                Some(kv) => out.push(kv.key.to_vec()),
                None => break,
            }
        }
        Ok(out)
    }
    /// Override of the buffered default (ADR-0027): materialize the range
    /// in ONE native pass — keys and values come from the same
    /// `DbIterator`, fixing the default's N+1 (`scan_range` + per-key
    /// `get`). No lazy `SlatedbIter` wrapper here on purpose: its
    /// `next()` calls `block_on`, which PANICS inside the async caller's
    /// runtime (module header; the sync world's `SlatedbSync` is the only
    /// legal home for the lazy adapter).
    async fn scan_range_iter(
        &self,
        begin: &[u8],
        end: Option<&[u8]>,
    ) -> okm_core::engine::storage::ScanIter {
        if let Some(end) = end
            && end <= begin
        {
            return okm_core::engine::storage::ScanIter::Buffered(Vec::new().into_iter());
        }
        let mut pairs: Vec<okm_core::error::Result<(Vec<u8>, Vec<u8>)>> = Vec::new();
        let opened = match end {
            Some(end) => self.db.scan_prefix(b"", begin..end).await,
            None => self.db.scan_prefix(b"", begin..).await,
        };
        let mut it = match opened {
            Ok(it) => it,
            Err(e) => {
                pairs.push(Err(okm_core::error::Error::Engine(e.to_string())));
                return okm_core::engine::storage::ScanIter::Buffered(pairs.into_iter());
            }
        };
        loop {
            match it.next().await {
                Ok(Some(kv)) => pairs.push(Ok((kv.key.to_vec(), kv.value.to_vec()))),
                Ok(None) => break,
                Err(e) => {
                    pairs.push(Err(okm_core::error::Error::Engine(e.to_string())));
                    break;
                }
            }
        }
        okm_core::engine::storage::ScanIter::Buffered(pairs.into_iter())
    }
    /// Native batch (ADR-0027): slatedb's `WriteBatch` ships as ONE
    /// `db.write` — a real single-write atomic form, not a replay; the
    /// durable wait mirrors the sync engines' WAL boundary.
    async fn commit_batch(
        &self,
        batch: &okm_core::engine::storage::Batch,
    ) -> okm_core::error::Result<()> {
        let mut wb = slatedb::WriteBatch::new();
        for (k, v) in batch.iter() {
            match v {
                Some(v) => wb.put(k, v),
                None => wb.delete(k),
            }
        }
        let h = self
            .db
            .write(wb)
            .await
            .map_err(|e| okm_core::error::Error::Engine(e.to_string()))?;
        h.await_durable()
            .await
            .map_err(|e| okm_core::error::Error::Engine(e.to_string()))
    }
}

pub use slatedb::object_store;

impl SlatedbSync {
    /// slatedb ops are &self-safe (the driver thread serializes them);
    /// these inherent methods are what shared handles call — each is
    /// one command over the channel, never a `block_on` on the CALLER's
    /// thread (that is the panic the driver-thread shape exists to kill:
    /// aura's realm drives these inside spawn_blocking, a live tokio
    /// context).
    /// One round trip: the driver answers with the engine's verdict, so an I/O
    /// refusal reaches the caller instead of dying on the driver thread. The
    /// durable wait inside the driver mirrors `commit_batch` (the WAL boundary),
    /// and channel ORDER still guarantees a later read observes this write.
    pub fn put_sync(&self, key: Vec<u8>, value: Vec<u8>) -> okm_core::error::Result<()> {
        self.request(|reply| Cmd::Put { key, value, reply })
    }
    pub fn get_sync(&self, key: &[u8]) -> okm_core::error::Result<Option<Vec<u8>>> {
        let key = key.to_vec();
        self.request(|reply| Cmd::Get { key, reply })
    }
    pub fn del_sync(&self, key: &[u8]) -> okm_core::error::Result<()> {
        self.request(|reply| Cmd::Del {
            key: key.to_vec(),
            reply,
        })
    }
    pub fn scan_range_sync(
        &self,
        begin: &[u8],
        end: Option<&[u8]>,
    ) -> okm_core::error::Result<Vec<Vec<u8>>> {
        if let Some(end) = end
            && end <= begin
        {
            return Ok(Vec::new());
        }
        let begin = begin.to_vec();
        let end = end.map(|e| e.to_vec());
        self.request(|reply| Cmd::ScanRange { begin, end, reply })
    }
    /// Owned lazy adapter over the driver's per-item channel (ADR-0027
    ///'s laziness contract: the driver walks the range as the consumer
    /// pulls; a dropped iterator stops the producer on its send error).
    pub fn scan_range_iter_sync(
        &self,
        begin: &[u8],
        end: Option<&[u8]>,
    ) -> okm_core::engine::storage::ScanIter {
        if let Some(end) = end
            && end <= begin
        {
            let empty: Vec<okm_core::error::Result<(Vec<u8>, Vec<u8>)>> = Vec::new();
            return okm_core::engine::storage::ScanIter::Buffered(empty.into_iter());
        }
        let begin = begin.to_vec();
        let end = end.map(|e| e.to_vec());
        match self.open_scan(&begin, end.as_deref()) {
            // Lazy across the crate boundary: the sync contract's `ScanIter`
            // opens one type-erased arm for engines that live out here
            // (ADR-0059), so the consumer still pays only for what it reads.
            Ok(id) => okm_core::engine::storage::ScanIter::External(
                okm_core::engine::storage::ExternalScan::new(Box::new(SlatedbIter {
                    tx: Arc::clone(&self.tx),
                    id: Some(id),
                    buf: std::collections::VecDeque::new(),
                    done: false,
                    back_buf: None,
                })),
            ),
            // The stream could not even be opened: hand back an iterator whose
            // one item is the failure, so the consumer still learns about it.
            Err(e) => {
                let one = vec![Err(e)];
                okm_core::engine::storage::ScanIter::Buffered(one.into_iter())
            }
        }
    }

    pub fn scan_suffix_sync(&self, prefix: &[u8]) -> okm_core::error::Result<Vec<Vec<u8>>> {
        let prefix = prefix.to_vec();
        self.request(|reply| Cmd::ScanSuffix { prefix, reply })
    }
}

impl VirtualStorage for SlatedbSync {
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> okm_core::error::Result<()> {
        self.put_sync(key, value)
    }
    fn get(&self, key: &[u8]) -> okm_core::error::Result<Option<Vec<u8>>> {
        self.get_sync(key)
    }
    fn del(&self, key: &[u8]) -> okm_core::error::Result<()> {
        self.del_sync(key)
    }
    fn scan_suffix(&self, prefix: &[u8]) -> okm_core::error::Result<Vec<Vec<u8>>> {
        let prefix = prefix.to_vec();
        self.request(|reply| Cmd::ScanSuffix { prefix, reply })
    }
    /// The trait's one scan primitive: the driver's lazy per-item channel,
    /// type-erased as `ScanIter::External` because the iterator belongs to
    /// this crate (ADR-0059). The eager key list is the caller's `.collect()`.
    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> okm_core::engine::storage::ScanIter {
        self.scan_range_iter_sync(begin, end)
    }
}
