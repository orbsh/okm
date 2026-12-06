//! Remote storage backend (ADR-0010 Phase 7). Sender: implements
//! [`VirtualStorage`] by framing the already-encoded op list — writes are
//! fire-and-forget, reads block on the round trip. Receiver:
//! [`NestStorage`] prepends its declared prefix and executes frames on a
//! plain byte-level engine. Neither side parses key contents; the wire
//! carries only op bytes (ADR-0010 §2: no semantic parsing, no generic
//! serialization library — the frame is counted fields, not a protocol).
//!
//! The frame codec itself lives in `okm-wire` (zero dependencies, zero
//! OKM semantics) so a transport that reuses other channels — Aura's WS
//! connection, a TCP client, UDS — depends only on the codec, not on
//! okm-core. This module is the okm-core binding of that codec: the
//! sender's `impl VirtualStorage`, the receiver host, and the mpsc
//! reference transport.
//!
//! ONE execution surface (no read/write split): the host's intake is
//! `apply(frame) -> Option<OpResponse>`. Every op executes in frame
//! order; mutating ops commit together; get/scan fill the response.
//! A put/delete answer is the empty (default) response — the sender
//! learns success by receiving A response; the delivery guarantee is
//! the transport's, never the frame's (ADR-0010 §6). Read correlation
//! also rides the transport envelope (an mpsc sender beside each
//! frame), never the frame bytes.
//!
//! The `NestStorage` derive (with `#[ok_ns]`) generates exactly the [`NestStorage`]
//! shape; this manual form is the reference implementation the derive
//! targets.

use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use okm_wire::{
    OP_DELETE, OP_GET, OP_PUT, OP_SCAN, OP_SCAN_STREAM, OpFrame, OpResponse, TAIL_FINAL, TAIL_MORE,
};

use crate::engine::storage::{Batch, SharedVirtualStorage, VirtualStorage, prefix_end};

// ============ sender side ============

/// Sender handle over the in-process reference transport. Implements
/// [`VirtualStorage`]: writes ship as one framed batch and WAIT for the
/// frame's answer (one frame = one receiver execution pass; channel order
/// = write order), because a write that never hears back cannot report a
/// commit the engine refused — the receiver's ack is empty, its refusal is
/// a fault. Reads block on the same round trip. A TCP client would be
/// another `impl VirtualStorage` with the same `okm-wire` frames over a
/// stream — everything here is transport-shaped, not contract-shaped.
pub struct RemoteStore {
    exec_tx: mpsc::Sender<(mpsc::Sender<OpResponse>, Vec<u8>)>,
}

impl RemoteStore {
    /// A handle the iterator can own: same channel endpoints, same
    /// physical store — a clone of the sender side (the channel sender
    /// is `Clone`; the store has no other state).
    fn clone_for_iter(&self) -> Self {
        Self {
            exec_tx: self.exec_tx.clone(),
        }
    }

    /// One `OP_SCAN_STREAM` page request. `exclusive` re-sends the last
    /// key as begin and lets the receiver's `[0x02]` flag do the
    /// increment — the sender never parses or derives key bytes
    /// (ADR-0021: the sender owns the cursor, the receiver owns keys).
    fn stream_page(
        &self,
        begin: &[u8],
        end: Option<&[u8]>,
        exclusive: bool,
        page: u8,
    ) -> crate::error::Result<OpResponse> {
        let mut value = vec![match (exclusive, end.is_some()) {
            (true, true) => 0x02,
            (true, false) => 0x03,  // unbounded + exclusive (ADR-0021
            (false, true) => 0x01,  // closure: the cursor resume of an
            (false, false) => 0x00, // unbounded stream needs this corner
        }];
        if let Some(end) = end {
            value.extend_from_slice(end);
        }
        value.push(page);
        let resp = self.round_trip(&OpFrame::one(OP_SCAN_STREAM, begin.to_vec(), value))?;
        debug_assert!(resp.tail.is_some(), "stream answer is a chunk");
        Ok(resp)
    }
}

/// The sender-side endpoints a [`NestStorage::new`] hands out. Each read
/// round trip carries its own reply box in the transport envelope, so
/// several senders can share one host without cross-reading answers.
pub struct VirtualHandle {
    exec_tx: mpsc::Sender<(mpsc::Sender<OpResponse>, Vec<u8>)>,
}

impl VirtualHandle {
    /// Open one sender endpoint.
    pub fn open(&self) -> RemoteStore {
        RemoteStore {
            exec_tx: self.exec_tx.clone(),
        }
    }
}

impl RemoteStore {
    fn round_trip(&self, frame: &OpFrame) -> crate::error::Result<OpResponse> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.exec_tx
            .send((reply_tx, frame.encode()))
            .map_err(|e| crate::error::Error::Engine(format!("nest executor gone: {e}")))?;
        let resp = reply_rx
            .recv()
            .map_err(|e| crate::error::Error::Engine(format!("nest reply missing: {e}")))?;
        match resp.fault {
            Some(fault) => Err(crate::error::Error::Engine(fault)),
            None => Ok(resp),
        }
    }
}

impl crate::engine::storage::SharedVirtualStorage for RemoteStore {
    /// The same channel endpoints, the same physical store behind them — what a
    /// lazy scan needs to keep fetching after it returns.
    fn shared_handle(&self) -> Self {
        self.clone_for_iter()
    }
}

impl VirtualStorage for RemoteStore {
    /// The write waits for the frame's answer: an empty ack means the host
    /// committed it, a fault means it could not (`round_trip` turns that into
    /// `Err`). Fire-and-forget made a lost write look like a successful one.
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> crate::error::Result<()> {
        self.round_trip(&OpFrame::one(OP_PUT, key, value))
            .map(|_ack| ())
    }

    fn get(&self, key: &[u8]) -> crate::error::Result<Option<Vec<u8>>> {
        Ok(self
            .round_trip(&OpFrame::one(OP_GET, key.to_vec(), Vec::new()))?
            .value)
    }

    fn del(&self, key: &[u8]) -> crate::error::Result<()> {
        self.round_trip(&OpFrame::one(OP_DELETE, key.to_vec(), Vec::new()))
            .map(|_ack| ())
    }

    fn scan_suffix(&self, prefix: &[u8]) -> crate::error::Result<Vec<Vec<u8>>> {
        Ok(self
            .round_trip(&OpFrame::one(OP_SCAN, prefix.to_vec(), Vec::new()))?
            .suffixes)
    }
    /// Range scan rides the SAME OP_SCAN_STREAM frame as the lazy form:
    /// one page per refill, values on the chunk (no N+1). The eager
    /// one-frame key read (`OP_SCAN`) is still what `scan_suffix` uses —
    /// a prefix answer needs keys only — but a range scan is the trait's
    /// one ordered-read primitive and answers the lazy iterator.
    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> crate::engine::storage::ScanIter {
        crate::engine::storage::ScanIter::Remote(RemoteScanIter {
            store: self.clone_for_iter(),
            begin: begin.to_vec(),
            end: end.map(|e| e.to_vec()),
            page: 0, // 0 = engine default (256)
            buf: VecDeque::new(),
            cursor: None,
            done: false,
            at: begin.to_vec(),
            fault: None,
        })
    }

    /// One `commit_batch` = one frame = one receiver execution pass: the
    /// cross-assembly-point atomic path (ADR-0003) survives remoteness
    /// because the receiver commits the whole op list in one call.
    fn commit_batch(&self, batch: &Batch) -> crate::error::Result<()> {
        // The frame is bytes on a socket: it owns its copy, taken once here.
        self.round_trip(&OpFrame::write_batch(&batch.collect_pairs()))
            .map(|_ack| ())
    }
}

// ============ sender-side stream iterator (ADR-0021) ============

/// The `ScanIter::Remote` engine arm: lazy over the wire. State lives on
/// the SENDER (the receiver is stateless by contract): the drained page
/// buffer, the cursor (the last key returned — re-sent verbatim as the
/// next request's begin), and the stream-end flag set from the chunk's
/// tail byte.
pub struct RemoteScanIter {
    store: RemoteStore,
    begin: Vec<u8>,
    end: Option<Vec<u8>>,
    page: u8,
    buf: std::collections::VecDeque<(Vec<u8>, Vec<u8>)>,
    /// The last CONSUMED key — the sender-owned cursor. `None` before
    /// the first item; `Some` re-sent verbatim as the next page's
    /// exclusive begin (the receiver does the increment).
    cursor: Option<Vec<u8>>,
    done: bool,
    /// The lower bound the stream was opened (or last seeked) at; the
    /// `cursor` supersedes it once an entry has been consumed.
    at: Vec<u8>,
    /// A fault found while repositioning. `seek` has no error channel, so the
    /// fault is held and handed out by the next pull (a fault is an item).
    fault: Option<crate::error::Error>,
}

impl RemoteScanIter {
    fn refill(&mut self) -> crate::error::Result<()> {
        if self.done {
            return Ok(());
        }
        let (exclusive, begin) = match self.cursor.take() {
            // Resume: the last CONSUMED key is the cursor — re-sent as
            // begin with the exclusive flag (receiver-side increment).
            Some(last) => (true, last),
            None => (false, std::mem::take(&mut self.begin)),
        };
        let resp = self
            .store
            .stream_page(&begin, self.end.as_deref(), exclusive, self.page)?;
        self.done = resp.tail != Some(TAIL_MORE);
        self.buf.extend(resp.hits);
        Ok(())
    }

    /// Reposition at `lower` (forward-only, like the trait's other arms).
    /// One page is requested so the answer is real: `false` means the
    /// repositioned range is empty. Chunk consistency is the stream's own
    /// (ADR-0021: no snapshot across pages).
    pub fn seek(&mut self, lower: &[u8]) -> bool {
        let pos = self.cursor.as_deref().unwrap_or(self.at.as_slice());
        if lower <= pos {
            // Backwards (or same position): a no-op that keeps the stream.
            return self.fault.is_some() || !(self.buf.is_empty() && self.done);
        }
        self.at.clear();
        self.at.extend_from_slice(lower);
        self.begin = lower.to_vec();
        self.page = 0;
        self.buf.clear();
        self.cursor = None;
        self.done = false;
        self.fault = None;
        // The repositioning request doubles as the probe: a page either fills
        // the buffer or marks the walk done.
        while self.buf.is_empty() && !self.done {
            if let Err(e) = self.refill() {
                self.done = true;
                self.fault = Some(e);
                return true;
            }
        }
        self.fault.is_some() || !self.buf.is_empty()
    }

    fn consume_front(&mut self) -> Option<(Vec<u8>, Vec<u8>)> {
        let item = self.buf.pop_front()?;
        self.cursor = Some(item.0.clone());
        Some(item)
    }

    fn consume_back(&mut self) -> Option<(Vec<u8>, Vec<u8>)> {
        let item = self.buf.pop_back()?;
        self.cursor = Some(item.0.clone());
        Some(item)
    }
}

impl Iterator for RemoteScanIter {
    type Item = crate::error::Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(e) = self.fault.take() {
            return Some(Err(e));
        }
        // Same shape as `next_back`: refill until there is something to hand
        // out (a refill either fills the buffer or marks the walk done).
        while self.buf.is_empty() && !self.done {
            if let Err(e) = self.refill() {
                self.done = true;
                return Some(Err(e));
            }
        }
        self.consume_front().map(Ok)
    }
}

impl DoubleEndedIterator for RemoteScanIter {
    /// NOT overridden as lazy (ADR-0021: a backwards remote walk would
    /// need a descending-page request shape — deferred): first call
    /// materializes the remaining range through ordinary forward pages,
    /// then drains from the back — semantics identical, laziness lost
    /// where the wire shape cannot give it back (the async-forward rule).
    fn next_back(&mut self) -> Option<Self::Item> {
        if let Some(e) = self.fault.take() {
            return Some(Err(e));
        }
        // Materialize the remaining range through ordinary forward pages, then
        // drain from the back (ADR-0021: the wire has no descending-page shape).
        // Between pages the cursor advances to the last FETCHED key — not the
        // last consumed one — so each page resumes after everything buffered.
        // Once `done` no refill can run, so a mixed next/next_back walk cannot
        // re-emit or skip a key across a page boundary.
        while !self.done {
            if let Err(e) = self.refill() {
                self.done = true;
                return Some(Err(e));
            }
            if !self.done
                && let Some((k, _)) = self.buf.back()
            {
                self.cursor = Some(k.clone());
            }
        }
        self.consume_back().map(Ok)
    }
}

// ============ receiver side ============

/// Receiver side: a **nested storage** — an existing engine nested
/// inside a declared prefix, executing frames through one intake. Owns
/// the real engine behind a mutex (single-writer discipline, held
/// across one execution pass — the same boundary a local caller's
/// `&mut self` provides) and knows exactly one thing: its declared
/// prefix. No TLV, no documents, no OKM semantics — storing garbage is
/// indistinguishable from storing data (ADR-0010 §2). The `NestStorage`
/// derive generates this shape; this manual form is its reference.
/// Transport-free execution core (ADR-0010 §6): ONE intake for every op
/// — receive, execute, answer if the op produces output. The mpsc
/// reference pump and a WS/UDS adapter (holding `Arc<NestStorage>`)
/// serialize on the same engine mutex; see
/// `docs/integration/WS-CHANNEL.md` for the adapter shape.
struct ExecCore<S: VirtualStorage> {
    /// The write handle, under the mutex: the total order of commits is what a
    /// bare shard's consistency rests on.
    engine: Arc<Mutex<S>>,
    /// A second handle to the SAME physical engine, outside the mutex. Frames
    /// that only read run here, so a commit in flight does not park them
    /// (ADR-0087 §the rest of the audit).
    reader: S,
    prefix: Option<Vec<u8>>,
    mode: Mode,
}

/// What a host will execute (ADR-0087 §the rest of the audit).
///
/// The prefix decides WHICH keys a host may touch; the mode decides WHAT it may
/// do to them. A host that only feeds a panel needs the reads and nothing else,
/// and until now the only thing standing between it and the whole keyspace was
/// a paragraph of documentation — which is exactly the gap that made mudra's
/// `:9300` look like an application surface.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Every op the frame codec carries.
    ReadWrite,
    /// `OP_GET` / `OP_SCAN` / `OP_SCAN_STREAM` only. A mutating op is refused
    /// with a fault and the frame stops there — the receiver does not silently
    /// skip an op it was asked to perform.
    ReadOnly,
}

/// One queued request on the reference mpsc transport: where to send the
/// response (fire-and-forget writers drop their end), and the raw frame.
type ExecRequest = (mpsc::Sender<OpResponse>, Vec<u8>);

pub struct NestStorage<S: VirtualStorage> {
    /// Shared execution core — the pump thread and every `apply` caller
    /// serialize on the same engine mutex. Holding the core (not engine +
    /// prefix separately) makes `Arc<NestStorage>` `Send + Sync`
    /// by construction (WS-CHANNEL.md), with no receiver half inside.
    core: Arc<ExecCore<S>>,
    /// Receiver half of the reference mpsc transport, parked here until
    /// `serve` moves it into the pump thread. `Mutex<Option<..>>` (not a
    /// bare `Receiver`, which is `!Sync`) keeps the struct `Sync` both
    /// before and after serving; after `serve` it stays `None` forever.
    exec_rx: Mutex<Option<mpsc::Receiver<ExecRequest>>>,
}

impl<S: SharedVirtualStorage + Send + Sync + 'static> NestStorage<S> {
    /// Hosted form: bind the host to its declared prefix and engine —
    /// prefix escape is not expressible afterwards (physical separation,
    /// not naming filters, ADR-0010 §4). Multi-tenant: several hosted
    /// hosts may share one engine; their 2-byte prefixes are byte-wise
    /// disjoint, and each carries its own private ns vocabulary inside.
    /// Returns the sender endpoints.
    pub fn new(engine: S, prefix: &[u8]) -> (Self, VirtualHandle) {
        Self::with_prefix(engine, Some(prefix.to_vec()))
    }

    /// Bare shard form: NO prefix — frames execute byte-identical on the
    /// engine. The sender's keyspace IS the engine's keyspace; sharding
    /// and routing belong to the orchestrator. Prerequisite: every OKM
    /// instance pointing at this host shares one domain model (one ns
    /// vocabulary, one encoding) — same binary deployed per shard makes
    /// this automatic. Coexistence with a hosted host on one engine is
    /// legal as long as the orchestrator keeps the bare instances' ns
    /// numbers off the hosted segments' numbers (an allocation duty, not
    /// a runtime check — the host has no global view and needs none).
    /// Singleton per engine is the practical shape.
    pub fn bare(engine: S) -> VirtualHandle {
        let (host, handle) = Self::with_prefix(engine, None);
        let _ = host.serve(); // pump owns its Arc; drop the intake handle
        handle
    }

    /// A bare host that refuses to write: the shape a panel or a dashboard
    /// needs, expressed in the type system instead of in a sentence.
    pub fn read_only(engine: S) -> (Self, VirtualHandle) {
        Self::with_mode(engine, None, Mode::ReadOnly)
    }

    pub fn with_prefix(engine: S, prefix: Option<Vec<u8>>) -> (Self, VirtualHandle) {
        Self::with_mode(engine, prefix, Mode::ReadWrite)
    }

    pub fn with_mode(engine: S, prefix: Option<Vec<u8>>, mode: Mode) -> (Self, VirtualHandle) {
        let (exec_tx, exec_rx) = mpsc::channel();
        // Both handles name one engine: the write side under the mutex, the read
        // side outside it. Taken before the engine moves into the mutex.
        let reader = engine.shared_handle();
        (
            Self {
                core: Arc::new(ExecCore {
                    engine: Arc::new(Mutex::new(engine)),
                    reader,
                    prefix,
                    mode,
                }),
                exec_rx: Mutex::new(Some(exec_rx)),
            },
            VirtualHandle { exec_tx },
        )
    }

    /// Start serving on the reference mpsc transport: one pump, one loop
    /// — receive frame, execute, answer. Returns `Arc<Self>` so the
    /// caller can share the same intake with other transports (a WS/UDS
    /// adapter calls `apply` on it directly — see
    /// `docs/integration/WS-CHANNEL.md`). An async receiver would
    /// task-spawn the same loop.
    // `serve` twice is a caller bug (the pump owns its receiver exactly once);
    // aborting is the point.
    #[allow(
        clippy::expect_used,
        clippy::unwrap_in_result,
        clippy::panic_in_result_fn
    )]
    pub fn serve(self) -> Arc<Self> {
        // The receiver end moves into the pump thread (it owns its end
        // exclusively, the correct shape anyway). Pump and returned
        // intake share the SAME core, so `apply` from a WS adapter and
        // the pump serialize on the same engine mutex.
        // Poison recovery on the lock (a panicking pump must not wedge the
        // intake); `take` answering None IS the invariant — `serve` runs once.
        let pump_rx = self
            .exec_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("serve called twice");
        let pump_core = Arc::clone(&self.core);
        std::thread::spawn(move || {
            for (reply_tx, bytes) in pump_rx {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    pump_core.apply(&bytes)
                }));
                let answer = match r {
                    Ok(Some(resp)) => Some(resp),
                    // No message (a fragment, not a frame). A frame that
                    // arrives is always answered — see `apply` (ADR-0087).
                    Ok(None) => None,
                    // The engine panicked inside this frame. The sender is
                    // WAITING for an answer, so unwinding past it would leave
                    // that caller parked forever — the panic becomes a fault
                    // like any other refusal.
                    Err(_) => Some(OpResponse {
                        fault: Some("nest: the host panicked while applying the frame".to_string()),
                        ..OpResponse::default()
                    }),
                };
                if let Some(resp) = answer {
                    // Every sender waits for its frame's answer, a write's empty
                    // ack included, so a failed send means the caller gave up
                    // (it dropped its own box) — never a pump death.
                    let _ = reply_tx.send(resp);
                }
            }
        });
        Arc::new(self)
    }

    /// Transport-free intake: the WS/UDS adapter calls this on the
    /// `Arc<NestStorage>` returned by `serve` (see
    /// `docs/integration/WS-CHANNEL.md`). One well-formed frame in, one
    /// answer out — a write's answer is the empty ack, a failure is a `fault`.
    pub fn apply(&self, bytes: &[u8]) -> Option<OpResponse> {
        self.core.apply(bytes)
    }
}

impl<S: VirtualStorage + Send + Sync> ExecCore<S> {
    /// Apply one request frame — THE execution surface, all ops:
    /// decode, then execute in frame order. Mutating ops (put/delete)
    /// accumulate; reaching a query commits what has accumulated and then
    /// answers from the engine, so a frame reads its own earlier writes. A
    /// frame of writes alone makes exactly one engine `commit_batch` — one
    /// WAL write, ADR-0010 §2 — and each query in a mixed frame makes one
    /// more, which is what answering from the store costs instead of
    /// answering from a view over the batch.
    ///
    /// EVERY frame answers exactly once (ADR-0087) — a read with its
    /// value/absence/page, a write with the empty ack, either with a
    /// `fault` if the host could not serve it, and a frame the receiver
    /// cannot decode with a `fault` too. Answers pair by POSITION, so a
    /// silent drop does not protect the alignment, it shifts every later
    /// answer by one; and an unanswered frame on the in-process transport
    /// blocks the sender on a reply channel nobody will write. `None` now
    /// means only "there was no message" — a fragment, not a frame.
    fn apply(&self, bytes: &[u8]) -> Option<OpResponse> {
        // ADR-0087: an ARRIVED frame has a position in the answer stream, so it
        // has an answer slot. Refusing to answer does not protect the pairing —
        // it shifts every later answer by one — and on the in-process transport
        // it leaves the sender blocked on a reply that will never come, with no
        // timeout to cut it short. What the receiver cannot do is guess at the
        // bytes; what it can do is say it did not read them.
        let frame = match OpFrame::decode(bytes) {
            Some(frame) => frame,
            None => {
                return Some(OpResponse {
                    fault: Some("nest: frame does not decode".to_string()),
                    ..OpResponse::default()
                });
            }
        };
        // ADR-0087 §the rest of the audit: a frame that only READS does not take
        // the write lock — it runs on the shared handle, so a commit in flight no
        // longer parks it (measured: tail 1.73 ms -> sub-microsecond, and a busy
        // writer no longer costs readers an order of magnitude of throughput).
        // A frame that MUTATES keeps the lock for its whole duration: the total
        // order of commits is the mechanism's asset, and a mixed frame has to
        // read its own writes. The cost of the split is that a read racing a
        // commit may answer from the commit before it; a sender that waits for
        // the ack (which the host sends after the commit lands) never sees it.
        let mutating = self.mode == Mode::ReadWrite
            && frame.0.iter().any(|op| matches!(op.0, OP_PUT | OP_DELETE));
        if !mutating {
            return self.execute(frame, &self.reader);
        }
        let guard = self
            .engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.execute(frame, &guard)
    }

    /// The op loop, over whichever handle the caller chose: the write engine
    /// under the mutex, or the shared read handle with no lock at all.
    // A scan frame always carries its begin: the encoder writes it, so a
    // missing one is our own wire bug (ADR-0040's abort class).
    #[allow(
        clippy::expect_used,
        clippy::unwrap_in_result,
        clippy::panic_in_result_fn
    )]
    fn execute(&self, frame: OpFrame, engine: &S) -> Option<OpResponse> {
        let mut batch = Batch::default();
        let mut resp = OpResponse::default();
        for (tag, key, value) in frame.0 {
            match tag {
                OP_PUT if self.mode == Mode::ReadOnly => {
                    resp.fault = Some("nest: read-only host refuses OP_PUT".to_string());
                    return Some(resp);
                }
                OP_DELETE if self.mode == Mode::ReadOnly => {
                    resp.fault = Some("nest: read-only host refuses OP_DELETE".to_string());
                    return Some(resp);
                }
                OP_PUT => batch.put(hosted_key(&self.prefix, &key), value),
                OP_DELETE => batch.del(&hosted_key(&self.prefix, &key)),
                OP_GET => {
                    // Flush pending mutations first: reads see prior ops in the
                    // same frame. A flush that cannot land makes every later
                    // answer a guess, so the frame stops here with a fault.
                    if let Some(fault) = flush_pending(engine, &mut batch) {
                        resp.fault = Some(fault);
                        return Some(resp);
                    }
                    // A read the engine could not answer is a FAULT in the
                    // answer, never an absent row: the sender's `get` turns it
                    // back into an `Err` instead of reporting "no such key".
                    match engine.get(&hosted_key(&self.prefix, &key)) {
                        Ok(value) => resp.value = value,
                        Err(e) => resp.fault = Some(e.to_string()),
                    }
                }
                OP_SCAN => {
                    if let Some(fault) = flush_pending(engine, &mut batch) {
                        resp.fault = Some(fault);
                        return Some(resp);
                    }
                    let hk = hosted_key(&self.prefix, &key);
                    // Wire contract: answers are PREFIX-RELATIVE keys —
                    // the sender's key space never sees the hosted prefix
                    // (it prepends on write and the round trip must be
                    // the inverse). Range answers strip hk from every
                    // full key; prefix answers are already relative.
                    let plen = self.prefix.as_ref().map_or(0, Vec::len);
                    let strip = move |k: Vec<u8>| k[plen..].to_vec();
                    // The trait's one scan primitive yields pairs lazily; the
                    // wire answer is keys only, so this is the eager mirror.
                    let keys_of = |it: crate::engine::storage::ScanIter| {
                        let pairs: crate::error::Result<Vec<(Vec<u8>, Vec<u8>)>> = it.collect();
                        pairs.map(|ps| ps.into_iter().map(|(k, _)| strip(k)).collect::<Vec<_>>())
                    };
                    let scanned: crate::error::Result<Vec<Vec<u8>>> = match value.first() {
                        // [0x01][end] = bounded range; [0x00] alone =
                        // begin-only range (unbounded end); EMPTY value =
                        // the legacy prefix scan. (A begin-only range and
                        // a prefix scan are different predicates.)
                        Some(&0x00) if value.len() == 1 => {
                            // A hosted receiver never scans past its own prefix: an
                            // unbounded end is the band end, not the engine's end
                            // (ADR-0010 §4 — physical separation, not a naming filter).
                            let band_end = self.prefix.as_ref().and_then(|p| prefix_end(p));
                            keys_of(engine.scan_range(&hk, band_end.as_deref()))
                        }
                        Some(&0x01) => {
                            let end = hosted_key(&self.prefix, &value[1..]);
                            keys_of(engine.scan_range(&hk, Some(&end)))
                        }
                        // A prefix answer is ALREADY relative to `hk`; stripping
                        // the hosted prefix again would eat real key bytes.
                        _ => engine.scan_suffix(&hk),
                    };
                    resp.suffixes = match scanned {
                        Ok(keys) => keys,
                        Err(e) => {
                            resp.fault = Some(e.to_string());
                            Vec::new()
                        }
                    };
                }
                OP_SCAN_STREAM => {
                    // ADR-0021: one page per apply — the host stays
                    // stateless (constraint 2); the sender's next request
                    // carries the cursor. Value segment =
                    // [flag][end bytes?][page u8] with flag 0x00 unbounded
                    // / 0x01 + end / 0x02 + end AND exclusive begin (the
                    // resume request re-sends the last key as begin; the
                    // flag moves inclusivity, not the bytes). page:
                    // 0 = engine default (256), 0xFF = one giant page
                    // (the legacy buffered shape).
                    if let Some(fault) = flush_pending(engine, &mut batch) {
                        resp.fault = Some(fault);
                        return Some(resp);
                    }
                    // Grammar: [flag][end bytes?][page u8] — page is
                    // always the last byte; the flag says whether an end
                    // span sits between it and the flag. A frame that
                    // decodes as an op but not as this grammar is a FAULT,
                    // not "does not decode": the sender is waiting for an
                    // answer (ADR-0040), and a silent drop reads as a
                    // transport failure.
                    let Some(&page) = value.last() else {
                        resp.fault = Some("nest: OP_SCAN_STREAM carries no page byte".to_string());
                        return Some(resp);
                    };
                    let (end, exclusive) = match value[0] {
                        0x00 => (None, false),
                        // The end span sits between the flag and the page byte; an
                        // empty one would slice backwards (start > end).
                        0x01 | 0x02 => {
                            if value.len() < 3 {
                                resp.fault =
                                    Some("nest: OP_SCAN_STREAM end span is empty".to_string());
                                return Some(resp);
                            }
                            (
                                Some(hosted_key(&self.prefix, &value[1..value.len() - 1])),
                                value[0] == 0x02,
                            )
                        }
                        // unbounded + exclusive (ADR-0021 closure): the
                        // cursor resume of an unbounded stream — no end
                        // span sits between flag and page byte.
                        0x03 => (None, true),
                        flag => {
                            resp.fault =
                                Some(format!("nest: OP_SCAN_STREAM has no flag 0x{flag:02x}"));
                            return Some(resp);
                        }
                    };
                    // A hosted receiver clamps an unbounded end to its own band: the
                    // stream must not walk into another prefix (ADR-0010 §4). A
                    // bounded end already sits inside the band by construction.
                    let end = end.or_else(|| self.prefix.as_ref().and_then(|p| prefix_end(p)));
                    let hk = hosted_key(&self.prefix, &key);
                    // Exclusive begin: bump past the cursor with the same
                    // carry increment `prefix_end` uses (an all-0xFF begin
                    // cannot occur here — the cursor key just existed).
                    let begin: Option<Vec<u8>> = if exclusive { prefix_end(&hk) } else { Some(hk) };
                    let want = match page {
                        0xFF => usize::MAX,
                        0 => 256,
                        p => p as usize,
                    };
                    // Hits are prefix-relative (same contract as OP_SCAN):
                    // the sender owns cursor bytes it can re-send verbatim.
                    let plen = self.prefix.as_ref().map_or(0, Vec::len);
                    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
                    for item in
                        engine.scan_range(begin.as_deref().expect("begin present"), end.as_deref())
                    {
                        match item {
                            Ok((k, v)) => pairs.push((k[plen..].to_vec(), v)),
                            // A page that cannot be read is a fault; the
                            // sender turns it into an error item.
                            Err(e) => {
                                resp.fault = Some(e.to_string());
                                break;
                            }
                        }
                        if pairs.len() == want {
                            break;
                        }
                    }
                    // More pages only when the page filled to its exact
                    // budget (0xFF = giant page is always FINAL — it asked
                    // for the whole buffered answer).
                    let tail = if pairs.len() == want && want != usize::MAX {
                        TAIL_MORE
                    } else {
                        TAIL_FINAL
                    };
                    resp.hits = pairs;
                    resp.tail = Some(tail);
                }
                _ => return None, // unknown op tag = malformed frame
            }
        }
        // The frame's mutations land as ONE engine write (ADR-0010 §2). A
        // commit that cannot land fails the caller's whole frame, so it answers
        // a fault even when the frame carried no query: a write has no other
        // way to report anything, and silence would read as success.
        if let Err(e) = engine.commit_batch(&batch) {
            resp.fault = Some(e.to_string());
            return Some(resp);
        }
        Some(resp)
    }
}

/// Commit what a frame has accumulated so far, if anything: a query answers from the
/// engine, so the frame's own earlier writes land first. `None` = nothing pending, or the
/// commit landed; `Some(fault)` = the engine refused it and the frame stops here.
fn flush_pending<S: VirtualStorage>(engine: &S, batch: &mut Batch) -> Option<String> {
    if batch.ops.is_empty() {
        return None;
    }
    engine
        .commit_batch(&std::mem::take(batch))
        .err()
        .map(|e| e.to_string())
}

/// Sender key bytes → receiver-side physical key. Hosted (Some): pure
/// concatenation, receiver bytes first, sender bytes after, order never
/// adjusted (ADR-0010 §5) — the receiver never parses what follows its
/// prefix. Bare shard (None): byte-identical — the engine's keyspace IS
/// the sender's.
fn hosted_key(prefix: &Option<Vec<u8>>, sender_key: &[u8]) -> Vec<u8> {
    match prefix {
        Some(p) => {
            let mut full = Vec::with_capacity(p.len() + sender_key.len());
            full.extend_from_slice(p);
            full.extend_from_slice(sender_key);
            full
        }
        None => sender_key.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::storage::VirtualStorage;
    use std::collections::BTreeMap;

    #[derive(Default, Clone)]
    struct TestEngine(std::sync::Arc<std::sync::Mutex<BTreeMap<Vec<u8>, Vec<u8>>>>);

    impl VirtualStorage for TestEngine {
        fn put(&self, key: Vec<u8>, value: Vec<u8>) -> crate::error::Result<()> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, value);
            Ok(())
        }
        fn get(&self, key: &[u8]) -> crate::error::Result<Option<Vec<u8>>> {
            Ok(self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(key)
                .cloned())
        }
        fn del(&self, key: &[u8]) -> crate::error::Result<()> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(key);
            Ok(())
        }
        fn scan_suffix(&self, prefix: &[u8]) -> crate::error::Result<Vec<Vec<u8>>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .range(prefix.to_vec()..)
                .take_while(|(k, _)| k.starts_with(prefix))
                .map(|(k, _)| k[prefix.len()..].to_vec())
                .collect())
        }
        fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> crate::engine::storage::ScanIter {
            let map = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pairs: Vec<crate::error::Result<(Vec<u8>, Vec<u8>)>> = map
                .range(begin.to_vec()..)
                .take_while(|(k, _)| match end {
                    Some(end) => k.as_slice() < end,
                    None => true,
                })
                .map(|(k, v)| Ok((k.clone(), v.clone())))
                .collect();
            crate::engine::storage::ScanIter::Buffered(pairs.into_iter())
        }
    }

    impl SharedVirtualStorage for TestEngine {
        fn shared_handle(&self) -> Self {
            self.clone()
        }
    }

    #[test]
    fn round_trip_via_handle() {
        // bare() serves internally and returns the handle — the exact
        // path bare_shard_test exercises.
        let handle = NestStorage::bare(TestEngine::default());
        let rs: RemoteStore = handle.open();
        rs.put(b"k".to_vec(), b"v".to_vec()).unwrap();
        assert_eq!(rs.get(b"k").unwrap().as_deref(), Some(b"v".as_slice()));
    }

    /// ADR-0087: the frame that does not decode still owes an answer, and the
    /// answer says so. Silence here was a hang on the in-process transport and
    /// a shifted answer stream on the positional one.
    #[test]
    fn a_frame_that_does_not_decode_is_answered_with_a_fault() {
        let (host, _handle) = NestStorage::new(TestEngine::default(), &[0, 9]);
        for garbage in [
            b"\x02not-a-frame".to_vec(),  // a count with no ops behind it
            b"\x01\x7f\x00\x00".to_vec(), // one op, an unknown tag
            Vec::new(),                   // nothing at all
        ] {
            let resp = host
                .apply(&garbage)
                .expect("an arrived frame is answered, decodable or not");
            assert!(
                resp.fault.is_some(),
                "an undecodable frame is a fault, not an empty ack: {garbage:?}"
            );
        }
    }

    /// ADR-0087 §the rest of the audit: a read-only host is a type-level
    /// choice, not a doc paragraph. The refusal is a fault and the frame stops
    /// — nothing earlier in the frame is committed either, because the answer
    /// says the frame was not performed.
    #[test]
    fn a_read_only_host_refuses_a_write_and_still_reads() {
        let (host, _handle) = NestStorage::read_only(TestEngine::default());
        let put = OpFrame::one(OP_PUT, b"k".to_vec(), b"v".to_vec());
        let refused = host.apply(&put.encode()).expect("an arrived frame answers");
        assert!(
            refused
                .fault
                .as_deref()
                .unwrap_or_default()
                .contains("read-only"),
            "a write to a read-only host is a fault: {:?}",
            refused.fault
        );

        // Nothing landed, and the read path still answers.
        let get = OpFrame::one(OP_GET, b"k".to_vec(), Vec::new());
        let read = host.apply(&get.encode()).expect("an arrived frame answers");
        assert!(
            read.fault.is_none() && read.value.is_none(),
            "the key is absent"
        );
    }

    #[test]
    fn apply_put_get_round_trip() {
        let (host, _handle) = NestStorage::new(TestEngine::default(), &[0, 9]);
        let put = OpFrame::one(OP_PUT, b"k".to_vec(), b"v".to_vec());
        let ack = host
            .apply(&put.encode())
            .expect("a write frame answers its ack");
        assert!(
            ack.fault.is_none() && ack.value.is_none(),
            "a successful write's answer is the empty ack"
        );
        let get = OpFrame::one(OP_GET, b"k".to_vec(), Vec::new());
        let r = host.apply(&get.encode());
        assert_eq!(r.unwrap().value.as_deref(), Some(b"v".as_slice()));
    }

    #[test]
    fn a_mixed_frame_reads_its_own_writes() {
        // The frame carried two contradictions: writes accumulated in a local
        // batch committed AFTER the op loop, while the read "flushed" an EMPTY
        // batch — so the query answered from the store as it stood before the
        // frame, and the write landed afterwards. A frame that cannot read its
        // own writes is two round trips wearing one frame.
        let (host, _handle) = NestStorage::new(TestEngine::default(), &[0, 9]);
        let frame = OpFrame::new(vec![
            (OP_PUT, b"k".to_vec(), b"v".to_vec()),
            (OP_GET, b"k".to_vec(), Vec::new()),
        ]);
        let resp = host.apply(&frame.encode()).expect("a frame answers");
        assert!(resp.fault.is_none(), "{:?}", resp.fault);
        assert_eq!(
            resp.value.as_deref(),
            Some(b"v".as_slice()),
            "the read sees the frame's own put"
        );
    }

    #[test]
    fn a_malformed_stream_frame_answers_a_fault() {
        let (host, _handle) = NestStorage::new(TestEngine::default(), &[0, 9]);
        // Every one of these decodes as an op and is malformed as this frame's
        // grammar. The sender is waiting for an answer either way, so silence (or
        // a panic that the pump turns into "the host panicked") is the wrong reply.
        for value in [vec![], vec![0x01], vec![0x01, 0x00], vec![0x07, 0x00]] {
            let frame = OpFrame::one(OP_SCAN_STREAM, Vec::new(), value.clone());
            let resp = host
                .apply(&frame.encode())
                .expect("a well-formed op frame answers");
            assert!(
                resp.fault.is_some(),
                "value {value:?} must be refused with a fault, not silence"
            );
        }
    }

    #[test]
    fn a_mixed_frame_scans_what_it_wrote_and_deleted() {
        let (host, _handle) = NestStorage::new(TestEngine::default(), &[0, 9]);
        let frame = OpFrame::new(vec![
            (OP_PUT, b"a".to_vec(), b"1".to_vec()),
            (OP_PUT, b"b".to_vec(), b"2".to_vec()),
            (OP_DELETE, b"a".to_vec(), Vec::new()),
            (OP_SCAN, Vec::new(), Vec::new()),
        ]);
        let resp = host.apply(&frame.encode()).expect("a frame answers");
        assert!(resp.fault.is_none(), "{:?}", resp.fault);
        assert_eq!(
            resp.suffixes,
            vec![b"b".to_vec()],
            "the scan sees this frame's puts and its delete"
        );
    }

    /// The engine refuses every batch — what a full disk or a broken WAL looks
    /// like from above. Reads still work, so the refusal cannot be mistaken
    /// for a dead store.
    #[derive(Default, Clone)]
    struct RefusingEngine(TestEngine);

    impl VirtualStorage for RefusingEngine {
        fn put(&self, key: Vec<u8>, value: Vec<u8>) -> crate::error::Result<()> {
            self.0.put(key, value)
        }
        fn get(&self, key: &[u8]) -> crate::error::Result<Option<Vec<u8>>> {
            self.0.get(key)
        }
        fn del(&self, key: &[u8]) -> crate::error::Result<()> {
            self.0.del(key)
        }
        fn scan_suffix(&self, prefix: &[u8]) -> crate::error::Result<Vec<Vec<u8>>> {
            self.0.scan_suffix(prefix)
        }
        fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> crate::engine::storage::ScanIter {
            self.0.scan_range(begin, end)
        }
        fn commit_batch(&self, _batch: &Batch) -> crate::error::Result<()> {
            Err(crate::error::Error::Engine("the batch was refused".into()))
        }
    }

    impl SharedVirtualStorage for RefusingEngine {
        fn shared_handle(&self) -> Self {
            self.clone()
        }
    }

    #[test]
    fn a_refused_commit_answers_a_fault() {
        let (host, _handle) = NestStorage::new(RefusingEngine::default(), &[0, 9]);
        let put = OpFrame::one(OP_PUT, b"k".to_vec(), b"v".to_vec());
        let resp = host
            .apply(&put.encode())
            .expect("a write frame answers even when it failed");
        let fault = resp.fault.expect("the refusal IS the answer to the frame");
        assert!(
            fault.contains("refused"),
            "the fault carries the engine's reason: {fault}"
        );
    }

    #[test]
    fn the_sender_reads_a_refused_commit_as_an_error() {
        let handle = NestStorage::bare(RefusingEngine::default());
        let rs: RemoteStore = handle.open();
        let err = rs
            .put(b"k".to_vec(), b"v".to_vec())
            .expect_err("a refused commit is not a landed write");
        assert!(
            err.to_string().contains("refused"),
            "the caller sees the engine's own reason, not a bare failure: {err}"
        );
    }
}
