//! An append-only log of timestamped records.
//!
//! The shape is ADR-0046: one directory per bucket (an hour by default), parts inside
//! it that are pure append and sealed by rename, varint deltas for time, compressed
//! blocks with an index beside them, and a body that is nTLV so a reader can look
//! without a schema. A log may declare ONE partition field, whose value becomes a
//! directory between the bucket and the parts.
//!
//! Who uses it: `bindings/okm-series-python` — the PyO3 extension CI builds a wheel from,
//! installs into a venv and accepts with `accept_embedded.py`. Nothing in this workspace
//! depends on the crate: the engine never writes here, so a change to it cannot reach the
//! store by accident, and its own tests plus that wheel round trip are the whole gate.
//!
//! What this crate is NOT: a queue (no ack, no redelivery, no per-consumer cursor), a
//! table (no keys, faces, reduces or changelog), or a time-series database (no
//! aggregation). It is the append-and-read half, and the reason it can be a file
//! instead of a table is retention — a directory is dropped in one syscall, where an
//! LSM row leaves a tombstone behind.
//!
//! Following a log is a `read(from)` loop, and the position belongs to the caller:
//! `read` takes an offset and every record comes back with its own, so stopping exactly
//! where the last read stopped is arithmetic on a `u64` rather than a cursor this crate
//! hands out.
//!
//! It is not a timestamp. Several records can share a millisecond — resuming with `>`
//! drops the rest of that millisecond, resuming with `>=` delivers them twice — and
//! retention removes whole buckets, so a clock can also be cut from behind. An offset is
//! per STREAM (ADR-0046 §9): a partitioned log has one position per partition value,
//! which is what `parts()` reports. An offset that retention (or a lost tail) retired
//! resumes at the oldest record the log still has, and the caller sees the gap in the
//! offsets it gets back and decides what a gap means.
//!
//! How far behind is the same arithmetic: `PartInfo` carries `first_offset`, `records`,
//! `first_ts` and `last_ts`, so lag is a subtraction, not an API. A notification would
//! need a thread and a clock this crate does not own — and a writer in another process
//! could not reach the caller's — which is the engine's in-process event stream
//! (ADR-0047), not this log's job.

pub mod body;
pub mod dict;
pub mod format;
pub mod part;

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

pub use body::{Body, Value};
pub use dict::DictConfig;
pub use format::{Codec, Footer, IndexRow, PartHeader, Precision};

use part::{PartReader, PartWriter};

/// The prefix a partition directory carries. Hex, so any value that fits in a body can
/// be one, and the prefix separates it from a bucket directory (which is all digits).
const PARTITION_PREFIX: &str = "p-";

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    BadFrame(&'static str),
    BadMeta(String),
    BadPath,
    Codec,
    Overflow,
    /// A record older than its predecessor, refused rather than filed out of order: the
    /// byte order IS the time order.
    ///
    /// Raised by the PART-level writer (`part::PartWriter::append`), which owns the
    /// invariant. `Log` never raises it — it stamps the time itself and clamps to
    /// `max(clock, last)` (ADR-0046 §2), so a stepped clock is two records sharing one
    /// timestamp, not a failed write. That is the layering, not a leftover: the log owns
    /// policy (never lose a caller's record to a clock step), the writer owns the invariant
    /// (never write a part out of order).
    TimeBackwards {
        last: u64,
        given: u64,
    },
    /// A partitioned log got a record without the declared partition field. Refused
    /// rather than filed somewhere plausible: a layout that lies cannot be read back.
    MissingPartition(u16),
    /// Another process holds the log's OS lock. The number is the holder's pid when it has
    /// got as far as recording it (`0` when the loser read the file inside the moment
    /// between the lock being taken and the pid being written) — a label for this message,
    /// never the thing the decision was made on.
    Locked(u32),
    /// A second `Log` for the same root inside one process. The `LOCK` file names a pid,
    /// which cannot distinguish two writers that share one, and two writers over one part
    /// interleave their bytes into a record that neither of them wrote.
    AlreadyOpen(PathBuf),
    ConfigMismatch(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(error) => write!(f, "io: {error}"),
            Error::BadFrame(what) => write!(f, "malformed frame: {what}"),
            Error::BadMeta(what) => write!(f, "bad log.meta: {what}"),
            Error::BadPath => write!(f, "a part file has no stem"),
            Error::Codec => write!(f, "block codec failed"),
            Error::Overflow => write!(f, "a length or offset does not fit"),
            Error::TimeBackwards { last, given } => {
                write!(f, "time went backwards: last {last}, given {given}")
            }
            Error::MissingPartition(tag) => {
                write!(f, "the record has no partition field (tag {tag})")
            }
            Error::Locked(0) => write!(f, "the log is held by another process"),
            Error::Locked(pid) => write!(f, "the log is held by process {pid}"),
            Error::AlreadyOpen(root) => write!(
                f,
                "the log at {} is already open in this process",
                root.display()
            ),
            Error::ConfigMismatch(what) => write!(f, "log.meta disagrees: {what}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Io(error)
    }
}

#[derive(Clone)]
pub struct Config {
    pub precision: Precision,
    /// Seconds per bucket. One hour by default; buckets are aligned to absolute Unix
    /// seconds, so two logs on one machine agree on a directory name.
    pub bucket_seconds: u64,
    /// Records are compressed this many bytes at a time. This is the write path's main
    /// knob: the per-record cost is dominated by the per-block work.
    pub block_bytes: usize,
    /// A part is sealed when it would grow past this, so retention has a unit.
    pub part_bytes: u64,
    pub zstd_level: i32,
    /// `Codec::Raw` writes blocks uncompressed. Compression is on by default because
    /// the measurement says it is nearly free (`docs/internals/benchmarks.md`). Per BLOCK,
    /// not per log: every block header records its codec, so a log reopened with another
    /// codec still reads the old blocks.
    pub block_codec: Codec,
    /// `Some` interns strings when WRITING; `None` writes every string inline. Reading does
    /// not depend on it — a part carries its dictionary beside it and the reader loads that
    /// file whether or not anyone asked for one, because a code in a block needs it to mean
    /// anything. This setting is a writer's tuning.
    pub dict: Option<DictConfig>,
    /// The body tag whose value partitions the log, declared once and never changed.
    /// `None` = every part lives directly under its bucket.
    pub partition_tag: Option<u16>,
    /// The log's notion of "now". `None` = the system clock, which is what production
    /// uses; tests set it to make buckets and windows deterministic.
    ///
    /// It is NOT a way for a caller to stamp a record: `append` takes no timestamp at
    /// all, because the write time is the log's to decide (ADR-0046 §2).
    pub clock: Option<Clock>,
}

/// A source of timestamps in the log's precision. Tests use it; production leaves
/// `Config::clock` empty.
pub type Clock = std::sync::Arc<dyn Fn() -> u64 + Send + Sync>;

/// Which streams a read covers: every one, or a single one. Private, because the public
/// surface says this with two methods (`read` / `read_stream`) instead of one argument whose
/// `None` would have to mean two different things.
#[derive(Clone, Copy)]
enum Which<'a> {
    EveryStream,
    Stream(Option<&'a str>),
}

impl Which<'_> {
    fn covers(self, partition: Option<&str>) -> bool {
        match self {
            Which::EveryStream => true,
            Which::Stream(want) => partition == want,
        }
    }

    fn is_every_stream(self) -> bool {
        matches!(self, Which::EveryStream)
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("precision", &self.precision)
            .field("bucket_seconds", &self.bucket_seconds)
            .field("block_bytes", &self.block_bytes)
            .field("part_bytes", &self.part_bytes)
            .field("zstd_level", &self.zstd_level)
            .field("block_codec", &self.block_codec)
            .field("dict", &self.dict)
            .field("partition_tag", &self.partition_tag)
            .field("clock", &self.clock.as_ref().map(|_| "<fn>"))
            .finish()
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            precision: Precision::Ns,
            bucket_seconds: 3600,
            block_bytes: 64 * 1024,
            part_bytes: 64 * 1024 * 1024,
            zstd_level: part::DEFAULT_ZSTD_LEVEL,
            block_codec: Codec::Zstd,
            dict: Some(DictConfig::default()),
            partition_tag: None,
            clock: None,
        }
    }
}

/// What `log.meta` says: identity, written once, read by every process that opens the
/// log. Deliberately not where the index lives — appending block rows here would grow
/// identity without bound.
#[derive(Clone, Debug)]
pub struct Meta {
    pub epoch_unix_ms: u64,
    pub precision: Precision,
    pub bucket_seconds: u64,
    pub partition_tag: Option<u16>,
}

struct Active {
    bucket: u64,
    partition: Option<String>,
    writer: PartWriter,
}

pub struct Log {
    /// Everything a reader needs. The write half adds the claim and the writers, and sharing
    /// this struct with `LogReader` is why reading while a writer is alive takes no lock.
    side: ReadSide,
    /// The in-process claim on this root. Held for its `Drop` — dropping the log (or an
    /// open that fails after the claim) releases it, so reopening after a close works.
    _claim: RootClaim,
    /// The OS lock on `<root>/LOCK`, i.e. the claim between processes. Held for its `Drop`:
    /// closing the file releases the lock, and so does the process dying — which is why
    /// there is no stale-pid rule to get wrong.
    _lock: File,
    /// One writer per (bucket, partition): a partition is a file's worth of writer, and
    /// the single-writer rule is per file.
    active: Vec<Active>,
    /// The newest timestamp each stream has seen. Monotone time is a property of the
    /// STREAM, not of a part: without this, a record an hour older than its predecessor
    /// would land in an older bucket, open a fresh part with no history, and pass.
    last_ts: HashMap<Option<String>, u64>,
}

/// The read half of a log: the directory, its identity, the settings a reader needs, and the
/// parsed-reader cache. `Log` holds one and can also write; `LogReader` holds one and cannot —
/// the same code path answers both, and a reader needs no lock because every block it reads
/// is already complete (a writer appends an index row only after its block is written).
struct ReadSide {
    root: PathBuf,
    meta: Meta,
    config: Config,
    /// Parsed part readers, keyed by path and held with the file length they were built from.
    /// A point read is 52 µs, of which opening the part is 11 — header, footer, dictionary
    /// and a 70 KB index — and that is the half a cache can pay once instead of per call.
    readers: Mutex<HashMap<PathBuf, CachedReader>>,
}

/// A `PartReader` and the file length it was built from. Length is the whole validity check:
/// a part is append-only, so it can only grow, and a grown part means the index the reader
/// parsed is missing rows. No mtime, no polling, no invalidation protocol.
struct CachedReader {
    bytes: u64,
    reader: std::sync::Arc<PartReader>,
}

/// How many parsed readers to hold. Each costs its index (~70 KB on the measured shape) and a
/// file descriptor, so this is a budget in the megabytes, not a free map: the point is the hot
/// part of a tail or a recent-window scan, not every part the log ever had.
const READER_CACHE_LIMIT: usize = 48;

/// The identity a caller can act on. The writers, the per-stream clock and the held claim
/// are left out on purpose — none of them is something a log's owner can do anything with,
/// and `finish_non_exhaustive` says so rather than pretending the list is complete.
impl std::fmt::Debug for Log {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Log")
            .field("root", &self.side.root)
            .field("precision", &self.side.meta.precision)
            .field("bucket_seconds", &self.side.meta.bucket_seconds)
            .field("partition_tag", &self.side.meta.partition_tag)
            .finish_non_exhaustive()
    }
}

/// One stream: its bucket, its partition (`None` = the log itself when nothing is declared),
/// and its parts in offset order.
type Stream = (u64, Option<String>, Vec<std::path::PathBuf>);

/// The read half's own methods: everything that only looks at bytes on disk. `Log` delegates
/// to these so that a reader and a writer answer with the same code, and `LogReader` exposes
/// them without the write half existing at all.
impl ReadSide {
    /// Read up to `max` records from a logical offset, across parts and partitions.
    ///
    /// With partitions the offset applies to EVERY stream (offsets are per stream, see
    /// ADR-0046 9) and rows come back in time order. For one stream, use `read_stream`.
    pub fn read(&self, from: u64, max: usize) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.read_streams(Which::EveryStream, from, max)
    }

    /// Read one stream: the records filed under one partition value, or — with `None` — the
    /// single stream of an unpartitioned log.
    ///
    /// The value is the one `parts()` reports: a `Str` as itself, an integer in decimal, bytes
    /// as hex (identical renderings, because both are the directory name). `read` is the union
    /// of every stream; this is the primitive underneath it, since an offset is a stream's own
    /// counter (ADR-0046 §9).
    pub fn read_stream(
        &self,
        partition: Option<&str>,
        from: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.read_streams(Which::Stream(partition), from, max)
    }

    fn read_streams(
        &self,
        which: Which<'_>,
        from: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        // `max` is a budget over the ANSWER, and the answer is ordered by time across streams.
        // A stream's own rows are already in that order (the part writer refuses a record older
        // than its predecessor, and the log clamps a stepped clock), so the earliest `max` rows
        // of the union all lie inside the earliest `max` rows of some stream. That is what lets
        // every stream be read with the full budget and the answers merged afterwards.
        //
        // A flat loop over parts spent the budget in the order the DIRECTORY handed them over:
        // a part that came first ate it with rows that were not the earliest, and the sort
        // afterwards only reordered what survived. Two streams interleaved six milliseconds
        // apart answered "the first two by time" with one stream's 3 ms and 9 ms and dropped
        // the other's 8 ms.
        let mut rows = Vec::new();
        for (_, partition, paths) in self.streams()? {
            if !which.covers(partition.as_deref()) {
                continue;
            }
            let mut mine = Vec::new();
            for path in &paths {
                if mine.len() >= max {
                    break;
                }
                let reader = self.reader_for(path)?;
                let (start, end) = reader.offset_span();
                if end <= from {
                    continue;
                }
                // An offset that retention (or a lost tail) took away starts at the oldest
                // record the log still has: the caller sees the gap in the offsets.
                reader.read_from(from.max(start), max, &mut mine)?;
            }
            rows.extend(mine);
        }
        if which.is_every_stream() {
            // Across partitions the streams have independent clocks, so the caller gets the
            // time order it can act on rather than a directory order it did not ask for. One
            // stream is already in that order — its parts are sorted by offset.
            rows.sort_by_key(|(ts, offset, _)| (*ts, *offset));
            rows.truncate(max);
        }
        Ok(rows)
    }

    /// Every stream's parts, each stream's own parts in offset order: `(bucket, partition)`
    /// names a stream, and an offset counts inside one (ADR-0046 §9), so a stream is the unit a
    /// read spends its budget on and the unit a merge starts from.
    fn streams(&self) -> Result<Vec<Stream>, Error> {
        let mut by_stream: std::collections::BTreeMap<(u64, Option<String>), Vec<PathBuf>> =
            std::collections::BTreeMap::new();
        for (bucket, partition, path) in self.parts_by_offset()? {
            by_stream.entry((bucket, partition)).or_default().push(path);
        }
        Ok(by_stream
            .into_iter()
            .map(|((bucket, partition), paths)| (bucket, partition, paths))
            .collect())
    }

    /// Read every record whose timestamp is in `[from_ts, to_ts]`, up to `max`, across
    /// partitions. Rows come back in time order; `read_stream_by_time` reads one stream.
    pub fn read_by_time(
        &self,
        from_ts: u64,
        to_ts: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.read_by_time_streams(Which::EveryStream, from_ts, to_ts, max)
    }

    /// Read one stream's records whose timestamp is in `[from_ts, to_ts]`, up to `max`.
    pub fn read_stream_by_time(
        &self,
        partition: Option<&str>,
        from_ts: u64,
        to_ts: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.read_by_time_streams(Which::Stream(partition), from_ts, to_ts, max)
    }

    fn read_by_time_streams(
        &self,
        which: Which<'_>,
        from_ts: u64,
        to_ts: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        // The same budget rule as `read_streams`, inside a window: a part is skipped by its ts
        // span, but the order the parts are VISITED in is not the order the answer is in.
        let mut rows = Vec::new();
        for (_, partition, paths) in self.streams()? {
            if !which.covers(partition.as_deref()) {
                continue;
            }
            let mut mine = Vec::new();
            for path in &paths {
                if mine.len() >= max {
                    break;
                }
                let reader = self.reader_for(path)?;
                match reader.ts_span() {
                    Some((first, last)) if last < from_ts || first > to_ts => continue,
                    Some(_) => {}
                    None => continue,
                }
                reader.read_by_time(from_ts, to_ts, max, &mut mine)?;
            }
            rows.extend(mine);
        }
        if which.is_every_stream() {
            rows.sort_by_key(|(ts, offset, _)| (*ts, *offset));
            rows.truncate(max);
        }
        Ok(rows)
    }

    /// Every part on disk, ordered by bucket and then by the offset it starts at.
    pub fn parts(&self) -> Result<Vec<PartInfo>, Error> {
        let mut parts = Vec::new();
        for (bucket, partition, path) in self.parts_by_offset()? {
            let reader = self.reader_for(&path)?;
            let (first_offset, end) = reader.offset_span();
            let (first_ts, last_ts) = reader.ts_span().unwrap_or((0, 0));
            let bytes = std::fs::metadata(&path)?.len();
            parts.push(PartInfo {
                bucket,
                partition,
                path,
                sealed: reader.sealed(),
                first_offset,
                records: end - first_offset,
                first_ts,
                last_ts,
                bytes,
            });
        }
        Ok(parts)
    }

    pub fn bucket_of(&self, ts: u64) -> u64 {
        let per_second = u128::from(self.meta.precision.per_second());
        let bucket = u128::from(self.meta.bucket_seconds);
        u64::try_from(u128::from(ts) / per_second / bucket).unwrap_or(u64::MAX)
    }

    fn bucket_dir(&self, bucket: u64) -> PathBuf {
        self.root.join(format!("{bucket:012}"))
    }

    fn partition_dir(&self, bucket: u64, partition: Option<&str>) -> PathBuf {
        let dir = self.bucket_dir(bucket);
        match partition {
            Some(value) => dir.join(format!("{PARTITION_PREFIX}{}", hex(value.as_bytes()))),
            None => dir,
        }
    }

    /// A parsed reader for one part, reused while the file has not grown.
    ///
    /// The validity key is the file's length, because a part is append-only: it can grow (an
    /// open part taking another block) and it can be renamed at seal, but its bytes never
    /// change behind a given length. A rename is a different path, so a sealed part simply
    /// arrives as a new key; the old entry ages out of the bounded map. Concurrent reads share
    /// one reader through an `Arc`, which is sound because `PartReader`'s read methods take
    /// `&self`.
    fn reader_for(&self, path: &Path) -> Result<std::sync::Arc<PartReader>, Error> {
        let bytes = std::fs::metadata(path)?.len();
        {
            let cache = self.readers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.get(path)
                && cached.bytes == bytes
            {
                return Ok(cached.reader.clone());
            }
        }
        let reader = std::sync::Arc::new(PartReader::open(path, self.config.dict.as_ref())?);
        let mut cache = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= READER_CACHE_LIMIT {
            // No LRU bookkeeping: the workloads this serves walk the recent parts, and a
            // wholesale drop costs one reopen each, not a rebuild.
            cache.clear();
        }
        cache.insert(
            path.to_path_buf(),
            CachedReader {
                bytes,
                reader: reader.clone(),
            },
        );
        Ok(reader)
    }

    /// Every part, ordered by bucket, then partition, then part number.
    fn all_parts(&self) -> Result<Vec<(u64, Option<String>, PathBuf)>, Error> {
        let mut buckets: Vec<(u64, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = match name.to_str() {
                Some(name) => name,
                None => continue,
            };
            if let Ok(bucket) = name.parse::<u64>() {
                buckets.push((bucket, entry.path()));
            }
        }
        buckets.sort_by_key(|(bucket, _)| *bucket);

        let mut parts = Vec::new();
        for (bucket, dir) in buckets {
            for path in part::sealed_parts(&dir)? {
                parts.push((bucket, None, path));
            }
            if let Some(path) = part::open_part(&dir)? {
                parts.push((bucket, None, path));
            }
            let mut partitions: Vec<(String, PathBuf)> = Vec::new();
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let name = entry.file_name();
                let name = match name.to_str() {
                    Some(name) => name,
                    None => continue,
                };
                if let Some(value) = partition_of_dir(name) {
                    partitions.push((value, entry.path()));
                }
            }
            partitions.sort_by(|left, right| left.0.cmp(&right.0));
            for (value, partition_dir) in partitions {
                for path in part::sealed_parts(&partition_dir)? {
                    parts.push((bucket, Some(value.clone()), path));
                }
                if let Some(path) = part::open_part(&partition_dir)? {
                    parts.push((bucket, Some(value), path));
                }
            }
        }
        Ok(parts)
    }

    /// The same parts, ordered by the logical offset they start at — the order a reader
    /// has to walk them in once offsets are global and partitions interleave.
    fn parts_by_offset(&self) -> Result<Vec<(u64, Option<String>, PathBuf)>, Error> {
        let parts = self.all_parts()?;
        let mut keyed = Vec::with_capacity(parts.len());
        for part in parts {
            // The header answers the ordering question; opening the part would parse an
            // index that `read` is about to parse again.
            let first_offset = part::first_offset_of(&part.2)?;
            keyed.push((first_offset, part));
        }
        keyed.sort_by_key(|(first_offset, _)| *first_offset);
        Ok(keyed.into_iter().map(|(_, part)| part).collect())
    }

    /// Where a stream's offsets continue: the highest end any of its parts reports. Read-only
    /// by nature — the writer asks it before creating a part.
    fn stream_next_offset(&self, bucket: u64, partition: Option<&str>) -> Result<u64, Error> {
        let dir = self.partition_dir(bucket, partition);
        let mut paths = part::sealed_parts(&dir)?;
        if let Some(open) = part::open_part(&dir)? {
            paths.push(open);
        }
        let mut end = 0u64;
        for path in paths {
            // An unreadable part must not be skipped: a new part starting inside its
            // offset range would duplicate a logical address.
            let reader = PartReader::open(&path, None)?;
            let (_, high) = reader.offset_span();
            end = end.max(high);
        }
        Ok(end)
    }
}

impl Log {
    /// Open (or create) a log. One writer per root, across processes (an OS lock on
    /// `<root>/LOCK`) and within one (a registry keyed by the canonical root).
    pub fn open(root: &Path, config: Config) -> Result<Self, Error> {
        std::fs::create_dir_all(root)?;
        // A log that already exists states its identity, and a caller with the wrong config
        // should hear that rather than "someone holds it" — so the check runs first: it
        // creates nothing and takes no claim. Creation itself waits for the claims below.
        let meta_path = root.join("log.meta");
        if meta_path.exists() {
            check_meta(&read_meta(&meta_path)?, &config)?;
        }
        // Both claims come before anything is CREATED, not just before a writer exists: a
        // fresh root has no `log.meta` yet, and two openers racing to create it would each
        // write the same temp name — one renames it, the other's rename finds nothing. The
        // registry answers "the same process" and the OS lock answers "another process", so
        // the registry goes first: two `Log`s in one process must be told apart as
        // `AlreadyOpen` (a lock held by this very process would only ever say `Locked`).
        let claim = RootClaim::claim(std::fs::canonicalize(root)?)?;
        let lock = acquire_lock(root)?;
        let meta = read_or_create_meta(root, &config)?;

        let dict_config = config.dict.clone();
        let block_bytes = config.block_bytes;
        let zstd_level = config.zstd_level;
        let block_codec = config.block_codec;
        let mut log = Log {
            side: ReadSide {
                root: root.to_path_buf(),
                meta,
                config,
                readers: Mutex::new(HashMap::new()),
            },
            _claim: claim,
            _lock: lock,
            active: Vec::new(),
            last_ts: HashMap::new(),
        };

        // Recover: adopt the open parts (at most one per partition), and learn where
        // offsets continue from everything that is already there.
        for (bucket, partition, path) in log.side.all_parts()? {
            let reader = PartReader::open(&path, dict_config.as_ref())?;
            if let Some((_, last)) = reader.ts_span() {
                let seen = log.last_ts.entry(partition.clone()).or_insert(last);
                *seen = (*seen).max(last);
            }
            if reader.sealed() || log.active_part(bucket, partition.as_deref()).is_some() {
                continue;
            }
            let writer = PartWriter::adopt(
                &path,
                block_bytes,
                zstd_level,
                block_codec,
                dict_config.as_ref(),
            )?;
            // A part in a bucket the clock has left is finished: no record can land in it
            // (a record carries `max(clock, last)`), and an unsealed part has no footer and
            // keeps its bucket from retention. Sealing it here is the restart half of the
            // idle-log answer; the running half is `retain_before`.
            if bucket < log.side.bucket_of(log.raw_now()) {
                writer.seal()?;
                continue;
            }
            log.active.push(Active {
                bucket,
                partition,
                writer,
            });
        }
        Ok(log)
    }

    pub fn meta(&self) -> &Meta {
        &self.side.meta
    }

    pub fn root(&self) -> &Path {
        self.side.root.as_path()
    }

    /// Read up to `max` records from a logical offset, across every stream. Rows come back in
    /// time order. One stream at a time is `read_stream`; the work is `ReadSide::read`.
    pub fn read(&self, from: u64, max: usize) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.side.read(from, max)
    }

    /// Read one stream — the records under one partition value, or the single stream of an
    /// unpartitioned log. Offsets are that stream's own counter (ADR-0046 §9).
    pub fn read_stream(
        &self,
        partition: Option<&str>,
        from: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.side.read_stream(partition, from, max)
    }

    /// Read every record whose timestamp is in `[from_ts, to_ts]`, across every stream.
    pub fn read_by_time(
        &self,
        from_ts: u64,
        to_ts: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.side.read_by_time(from_ts, to_ts, max)
    }

    /// Read one stream's records whose timestamp is in `[from_ts, to_ts]`.
    pub fn read_stream_by_time(
        &self,
        partition: Option<&str>,
        from_ts: u64,
        to_ts: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.side
            .read_stream_by_time(partition, from_ts, to_ts, max)
    }

    /// Every part on disk, ordered by bucket and then by the offset it starts at.
    pub fn parts(&self) -> Result<Vec<PartInfo>, Error> {
        self.side.parts()
    }

    /// Which bucket a timestamp falls in — the unit retention and sealing are decided in.
    pub fn bucket_of(&self, ts: u64) -> u64 {
        self.side.bucket_of(ts)
    }

    /// Append one body at the write time. Returns its logical offset, which is the only
    /// address this crate hands out: `read(offset)` is `read` starting there.
    ///
    /// **The caller does not supply the time** (ADR-0046 §2). There is no timestamp
    /// argument: the log stamps the record when it is written, so the time axis is
    /// ingestion order and cannot contradict itself. A body may of course carry the
    /// application's own time under any tag it likes — that value is data, not the
    /// record's address.
    ///
    /// The record is buffered until a block fills, so a reader sees it after the flush,
    /// not after the call (see `append_durable` and `flush` for the callers who will not
    /// accept that window).
    pub fn append(&mut self, body: &Body) -> Result<u64, Error> {
        let partition = match self.side.meta.partition_tag {
            Some(tag) => Some(partition_of(body, tag)?),
            None => None,
        };
        let ts = self.now(&partition);
        let bucket = self.side.bucket_of(ts);
        self.ensure_part(bucket, &partition, ts)?;
        let index = self
            .active_index(bucket, partition.as_deref())
            .ok_or(Error::BadPath)?;
        let offset = self.active[index].writer.append(ts, body)?;
        self.last_ts.insert(partition, ts);
        Ok(offset)
    }

    /// Append and make it durable before returning: the block holding this record is
    /// written and fsynced. Costs a block per record, which is the trade the caller
    /// chose.
    pub fn append_durable(&mut self, body: &Body) -> Result<u64, Error> {
        let offset = self.append(body)?;
        self.flush()?;
        Ok(offset)
    }

    /// Write and fsync every buffered block without appending anything. This is the
    /// durability boundary a caller who batches wants: `append` a batch, then `flush`,
    /// then treat the batch as on disk.
    pub fn flush(&mut self) -> Result<(), Error> {
        for active in self.active.iter_mut() {
            active.writer.flush_block()?;
        }
        Ok(())
    }

    /// Close every open part (footer, fsync, rename). The log stays usable: the next
    /// append opens new parts.
    pub fn seal(&mut self) -> Result<Vec<Footer>, Error> {
        // Sealing renames every open part, so every cached path under the old name is dead.
        self.side
            .readers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut footers = Vec::with_capacity(self.active.len());
        for active in std::mem::take(&mut self.active) {
            footers.push(active.writer.seal()?);
        }
        Ok(footers)
    }

    /// Drop every bucket older than the one `ts` falls in — every partition inside it,
    /// because a bucket is a time interval and a partition is not.
    pub fn retain_before(&mut self, ts: u64) -> Result<Vec<u64>, Error> {
        let cutoff = self.side.bucket_of(ts);
        // A part older than the cutoff will not be appended to again, so sealing it here is
        // what lets the drop below happen at all: otherwise "retention never touches a
        // bucket with a live writer" keeps last night's bucket alive until some later append
        // happens to cross a boundary — which for an idle log is never. ADR-0046 §3 has no
        // timer, so the caller's own call is the tick.
        self.seal_parts_older_than(cutoff, None)?;
        // Whatever the drop below removes must not stay open in the cache.
        self.side
            .readers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut dropped = Vec::new();
        for entry in std::fs::read_dir(&self.side.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = match name.to_str() {
                Some(name) => name,
                None => continue,
            };
            let bucket = match name.parse::<u64>() {
                Ok(bucket) => bucket,
                Err(_) => continue,
            };
            if bucket >= cutoff || self.active.iter().any(|active| active.bucket == bucket) {
                continue;
            }
            std::fs::remove_dir_all(entry.path())?;
            dropped.push(bucket);
        }
        dropped.sort_unstable();
        Ok(dropped)
    }

    /// The write time for the next record of this stream, in the log's precision.
    ///
    /// A system clock can step backwards (NTP, a suspended machine). That is not the
    /// caller's error and must not become a failed write, so the timestamp is clamped to
    /// the stream's last one: two records may share a timestamp, and their offsets still
    /// order them.
    fn now(&self, partition: &Option<String>) -> u64 {
        let raw = self.raw_now();
        match self.last_ts.get(partition) {
            Some(last) => raw.max(*last),
            None => raw,
        }
    }

    /// The clock, unclamped. Sealing decisions ask "which bucket does the clock say we are
    /// in", not "what time may the next record carry".
    fn raw_now(&self) -> u64 {
        match self.side.config.clock.as_ref() {
            Some(clock) => clock(),
            None => unix_now(self.side.meta.precision),
        }
    }

    fn active_index(&self, bucket: u64, partition: Option<&str>) -> Option<usize> {
        self.active
            .iter()
            .position(|active| active.bucket == bucket && active.partition.as_deref() == partition)
    }

    fn active_part(&self, bucket: u64, partition: Option<&str>) -> Option<&PartWriter> {
        self.active_index(bucket, partition)
            .map(|index| &self.active[index].writer)
    }

    /// Seal every active part whose bucket is older than `cutoff`, optionally limited to one
    /// partition. `ensure_part` calls it for the stream it is writing (a bucket crossing);
    /// `retain_before` calls it with no filter, because a bucket it is about to drop must not
    /// be held open by a writer that will never append there again.
    fn seal_parts_older_than(
        &mut self,
        cutoff: u64,
        only: Option<&Option<String>>,
    ) -> Result<(), Error> {
        let stale: Vec<usize> = self
            .active
            .iter()
            .enumerate()
            .filter(|(_, active)| active.bucket < cutoff)
            .filter(|(_, active)| only.is_none_or(|partition| active.partition == *partition))
            .map(|(index, _)| index)
            .collect();
        for index in stale.into_iter().rev() {
            let active = self.active.remove(index);
            active.writer.seal()?;
        }
        Ok(())
    }

    fn ensure_part(
        &mut self,
        bucket: u64,
        partition: &Option<String>,
        ts: u64,
    ) -> Result<(), Error> {
        // Time has moved into a later bucket: the previous one's part is finished. Left
        // open it would keep its bucket permanent, because retention refuses to drop a
        // bucket that still has a writer.
        self.seal_parts_older_than(bucket, Some(partition))?;
        let full = match self.active_index(bucket, partition.as_deref()) {
            None => true,
            Some(index) => {
                let writer = &self.active[index].writer;
                writer.written_bytes() + writer.pending_bytes() as u64
                    >= self.side.config.part_bytes
            }
        };
        if !full {
            return Ok(());
        }
        if let Some(index) = self.active_index(bucket, partition.as_deref()) {
            let active = self.active.remove(index);
            active.writer.seal()?;
        }
        let dir = self.side.partition_dir(bucket, partition.as_deref());
        std::fs::create_dir_all(&dir)?;
        let number = part::part_numbers(&dir)?.last().map(|n| n + 1).unwrap_or(0);
        for candidate in number..number.saturating_add(1024) {
            let path = part::open_path(&dir, candidate);
            if path.exists() {
                continue;
            }
            let header = PartHeader {
                precision: self.side.meta.precision,
                bucket,
                base_ts: ts,
                first_offset: self.side.stream_next_offset(bucket, partition.as_deref())?,
                created_unix_ms: now_unix_ms()?,
            };
            let writer = PartWriter::create(
                &path,
                header,
                self.side.config.block_bytes,
                self.side.config.zstd_level,
                self.side.config.block_codec,
                self.side.config.dict.as_ref(),
            )?;
            self.active.push(Active {
                bucket,
                partition: partition.clone(),
                writer,
            });
            return Ok(());
        }
        Err(Error::BadPath)
    }
}

/// A log opened for READING ONLY: no `LOCK`, no claim, no writers, and nothing written to
/// disk — not even a `log.meta`, if the directory does not already have one.
///
/// Every other open takes the lock, which makes a reader and a writer mutually exclusive
/// across processes. The format does not need that: a writer writes a block's bytes and only
/// then appends the block's row to the index, and the index parser ignores a half-written row
/// at its end. A reader therefore sees whole blocks and a tail that is at most one block
/// behind, which is the only thing a reader can honestly promise about a live file. What it
/// cannot promise is staying current by itself: read again (the reader caches by file length,
/// so a grown part is re-parsed) to see more.
pub struct LogReader {
    side: ReadSide,
}

impl LogReader {
    /// Open an existing log for reading. A reader cannot create a log — `log.meta` must be
    /// there, and the three identity fields are checked exactly as a writer's open checks them.
    pub fn open(root: &Path, config: Config) -> Result<Self, Error> {
        let meta_path = root.join("log.meta");
        if !meta_path.exists() {
            return Err(Error::BadMeta(format!(
                "{} is not a log: no log.meta",
                root.display()
            )));
        }
        let meta = read_meta(&meta_path)?;
        check_meta(&meta, &config)?;
        Ok(LogReader {
            side: ReadSide {
                root: root.to_path_buf(),
                meta,
                config,
                readers: Mutex::new(HashMap::new()),
            },
        })
    }

    pub fn meta(&self) -> &Meta {
        &self.side.meta
    }

    pub fn root(&self) -> &Path {
        self.side.root.as_path()
    }

    /// Every part on disk, ordered by bucket and then by the offset it starts at.
    pub fn parts(&self) -> Result<Vec<PartInfo>, Error> {
        self.side.parts()
    }

    /// Read up to `max` records from a logical offset, across every stream, in time order.
    pub fn read(&self, from: u64, max: usize) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.side.read(from, max)
    }

    /// Read one stream — the records under one partition value, or the single stream of an
    /// unpartitioned log. Offsets are that stream's own counter (ADR-0046 §9).
    pub fn read_stream(
        &self,
        partition: Option<&str>,
        from: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.side.read_stream(partition, from, max)
    }

    /// Read every record whose timestamp is in `[from_ts, to_ts]`, across every stream.
    pub fn read_by_time(
        &self,
        from_ts: u64,
        to_ts: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.side.read_by_time(from_ts, to_ts, max)
    }

    /// Read one stream's records whose timestamp is in `[from_ts, to_ts]`.
    pub fn read_stream_by_time(
        &self,
        partition: Option<&str>,
        from_ts: u64,
        to_ts: u64,
        max: usize,
    ) -> Result<Vec<(u64, u64, Body)>, Error> {
        self.side
            .read_stream_by_time(partition, from_ts, to_ts, max)
    }

    /// Which bucket a timestamp falls in.
    pub fn bucket_of(&self, ts: u64) -> u64 {
        self.side.bucket_of(ts)
    }
}

/// A reader's identity is the same four things a log's is — it has no writers, no clock and no
/// claim to hide, but `finish_non_exhaustive` keeps the shape honest if one is added.
impl std::fmt::Debug for LogReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogReader")
            .field("root", &self.side.root)
            .field("precision", &self.side.meta.precision)
            .field("bucket_seconds", &self.side.meta.bucket_seconds)
            .field("partition_tag", &self.side.meta.partition_tag)
            .finish_non_exhaustive()
    }
}

/// What `parts()` reports: the physical summary of a part, which is as far as the
/// statistics go (no field-level statistics — those belong to the lake).
#[derive(Clone, Debug)]
pub struct PartInfo {
    pub bucket: u64,
    /// The partition value this part lives under, decoded from the directory name.
    pub partition: Option<String>,
    pub path: PathBuf,
    pub sealed: bool,
    pub first_offset: u64,
    pub records: u64,
    pub first_ts: u64,
    pub last_ts: u64,
    pub bytes: u64,
}

/// The value of the declared partition tag, rendered for a directory name. A record
/// without it is refused: filing it somewhere plausible would make the layout lie.
fn partition_of(body: &Body, tag: u16) -> Result<String, Error> {
    let value = body.get(tag).ok_or(Error::MissingPartition(tag))?;
    Ok(match value {
        Value::Str(text) => text.clone(),
        Value::U64(number) => number.to_string(),
        Value::I64(number) => number.to_string(),
        Value::F64(number) => number.to_string(),
        Value::Bytes(bytes) => hex(bytes),
    })
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        out.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in bytes.chunks(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        out.push((high * 16 + low) as u8);
    }
    Some(out)
}

fn partition_of_dir(name: &str) -> Option<String> {
    let rest = name.strip_prefix(PARTITION_PREFIX)?;
    String::from_utf8(unhex(rest)?).ok()
}

/// The three fields that make a directory a particular log, checked on every open: a reader
/// that cannot tell which layout it is looking at cannot read it, so a disagreement is refused
/// and named rather than guessed at.
fn check_meta(meta: &Meta, config: &Config) -> Result<(), Error> {
    if meta.precision != config.precision {
        return Err(Error::ConfigMismatch(format!(
            "precision is {}, not {}",
            meta.precision.label(),
            config.precision.label()
        )));
    }
    if meta.bucket_seconds != config.bucket_seconds {
        return Err(Error::ConfigMismatch(format!(
            "bucket is {}s, not {}s",
            meta.bucket_seconds, config.bucket_seconds
        )));
    }
    if meta.partition_tag != config.partition_tag {
        return Err(Error::ConfigMismatch(format!(
            "partition tag is {:?}, not {:?}",
            meta.partition_tag, config.partition_tag
        )));
    }
    Ok(())
}

/// Identity for a writer: read it if the directory is already a log, otherwise declare it.
fn read_or_create_meta(root: &Path, config: &Config) -> Result<Meta, Error> {
    let meta_path = root.join("log.meta");
    if meta_path.exists() {
        let meta = read_meta(&meta_path)?;
        check_meta(&meta, config)?;
        return Ok(meta);
    }
    let meta = Meta {
        epoch_unix_ms: now_unix_ms()?,
        precision: config.precision,
        bucket_seconds: config.bucket_seconds,
        partition_tag: config.partition_tag,
    };
    write_meta(&meta_path, &meta)?;
    Ok(meta)
}

fn read_meta(path: &Path) -> Result<Meta, Error> {
    let text = std::fs::read_to_string(path)?;
    let mut epoch_unix_ms = 0u64;
    let mut precision = Precision::Ns;
    let mut bucket_seconds = 3600u64;
    let mut partition_tag = None;
    let mut seen = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let key = parts.next().unwrap_or_default();
        let value = parts.next().unwrap_or_default();
        match key {
            "okm-series" => seen = true,
            "epoch" => {
                epoch_unix_ms = value
                    .parse()
                    .map_err(|_| Error::BadMeta("epoch".to_string()))?
            }
            "precision" => {
                precision = match value {
                    "s" => Precision::S,
                    "ms" => Precision::Ms,
                    "us" => Precision::Us,
                    "ns" => Precision::Ns,
                    other => return Err(Error::BadMeta(format!("precision {other}"))),
                }
            }
            "bucket" => {
                bucket_seconds = value
                    .parse()
                    .map_err(|_| Error::BadMeta("bucket".to_string()))?
            }
            "partition" if value != "-" => {
                partition_tag = Some(
                    value
                        .parse()
                        .map_err(|_| Error::BadMeta("partition".to_string()))?,
                );
            }
            _ => {}
        }
    }
    if !seen {
        return Err(Error::BadMeta("missing header".to_string()));
    }
    if bucket_seconds == 0 {
        return Err(Error::BadMeta("bucket of zero".to_string()));
    }
    Ok(Meta {
        epoch_unix_ms,
        precision,
        bucket_seconds,
        partition_tag,
    })
}

fn write_meta(path: &Path, meta: &Meta) -> Result<(), Error> {
    let partition = match meta.partition_tag {
        Some(tag) => tag.to_string(),
        None => "-".to_string(),
    };
    let text = format!(
        "okm-series {}\nepoch {}\nprecision {}\nbucket {}\npartition {}\n",
        format::VERSION,
        meta.epoch_unix_ms,
        meta.precision.label(),
        meta.bucket_seconds,
        partition
    );
    let temp = path.with_extension("meta.tmp");
    {
        let mut file = File::create(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, path)?;
    part::sync_dir(path.parent().unwrap_or(Path::new(".")))
}

/// The roots this process holds open, keyed by canonical path.
///
/// The OS lock on `LOCK` answers "another process", and it cannot answer "this one": a lock
/// taken again by the same process on a second open file description is refused like any
/// other, so a second `Log` here would be reported as held by ourselves and the caller could
/// never tell which mistake it made. The registry keyed by the canonical path is that answer
/// — `root`, `root/.`, and a symlink to `root` are one root — and it refuses with
/// `AlreadyOpen` before the lock is touched.
fn open_roots() -> &'static Mutex<HashSet<PathBuf>> {
    static OPEN_ROOTS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    OPEN_ROOTS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// A claimed root, released when the log that holds it goes away — including the log of an
/// open that fails after the claim, so a failed `Log::open` never wedges the directory.
struct RootClaim {
    root: PathBuf,
}

impl RootClaim {
    fn claim(root: PathBuf) -> Result<Self, Error> {
        // A poisoned registry means a holder panicked while the lock was taken; the set is
        // still exactly as consistent as it was, so the entries are kept rather than
        // thrown away and handed to a second writer.
        let mut held = open_roots().lock().unwrap_or_else(PoisonError::into_inner);
        if !held.insert(root.clone()) {
            return Err(Error::AlreadyOpen(root));
        }
        Ok(RootClaim { root })
    }
}

impl Drop for RootClaim {
    fn drop(&mut self) {
        open_roots()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.root);
    }
}

/// Claim the log for this process: an OS lock on `<root>/LOCK`, and the pid written inside.
///
/// The file is where the claim LIVES, the lock is the claim. `try_lock` is atomic — there is
/// no read-then-write window — and the kernel drops the lock when the holder exits, `kill -9`
/// included, so no stale rule is needed and no clock or `/proc` is consulted. The pid inside
/// is a label for the next process's error message; deciding ownership from it was the bug
/// this replaced: `/proc` answers "is a process with this number alive", which is not the
/// same question as "is the holder alive" — a reused pid looks alive forever, and a holder
/// that has not yet been reused looks dead.
fn acquire_lock(root: &Path) -> Result<File, Error> {
    let path = root.join("LOCK");
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(Error::Locked(holder_pid(&path)));
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(Error::Io(error)),
    }
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(format!("{}\n", std::process::id()).as_bytes())?;
    file.sync_all()?;
    Ok(file)
}

/// The pid the holder recorded, or `0` if the loser arrived between the lock being taken and
/// the pid being written. A short retry, because that window is real: the write is the first
/// thing the winner does after locking, but it is not atomic with the lock.
fn holder_pid(path: &Path) -> u32 {
    for _ in 0..20 {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    0
}

/// Wall clock in the log's precision. Seconds/millis/micros are exact; nanos come from
/// the nanosecond field, which is the whole point of declaring a precision at all.
fn unix_now(precision: Precision) -> u64 {
    let now = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(now) => now,
        Err(_) => return 0,
    };
    match precision {
        Precision::S => now.as_secs(),
        Precision::Ms => now.as_millis() as u64,
        Precision::Us => now.as_micros() as u64,
        Precision::Ns => now.as_nanos() as u64,
    }
}

fn now_unix_ms() -> Result<u64, Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::BadMeta("clock before the epoch".to_string()))?;
    Ok(now.as_millis() as u64)
}
