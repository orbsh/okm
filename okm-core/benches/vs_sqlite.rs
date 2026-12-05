//! The same rows, the same questions, two stores: OKM over fjall against SQLite.
//!
//! SQLite is the in-process baseline this crate is measured against on the
//! README's own terms ("if embedding is what you need, rusqlite is the safer
//! choice"), so the comparison is a feature of the record, not a verdict: the
//! numbers say where the model layer is cheap and where it costs, on a corpus
//! neither side can tune its way out of.
//!
//! **The corpus** is [`query_cost`](super)': 90 % of the rows in tenant 1, the
//! rest interleaved over twenty tenants, `status` from a hash independent of the
//! tenant assignment. Three scales, `10_000`, `50_000`, `100_000` — the range
//! where both stores are still a working set in the page cache and neither is
//! making a point about disk.
//!
//! **What makes the arms comparable, pinned before anything is measured:**
//!
//! - SQLite is a `WITHOUT ROWID` table keyed by `(org_id, row_id)` — clustered on
//!   the primary key, the way OKM's primary entries are ordered — not a heap with
//!   a second B-tree copy of the key.
//! - Three secondary indexes on both sides: `by_org(org_id)`,
//!   `by_org_status(org_id, status)`, `by_org_covered(org_id) + amount`. SQLite
//!   maintains them inside every INSERT (it has no choice), and an OKM `put`
//!   writes its entries in the same read-modify-write — the semantic write is
//!   what both numbers are.
//! - Durability is the same class on both sides: fjall's default buffered write,
//!   SQLite `journal_mode=WAL, synchronous=NORMAL` (one commit does not fsync).
//! - One connection, prepared statements reused, both corpora seeded once per
//!   scale and warmed before measuring. The fjall side seals its memtable and
//!   waits for compaction to settle, so a read is not measuring the memtable.
//!
//! **What the arms do NOT hide.** NO reduce is declared: SQLite has no
//! counterpart, and a reduce would be charged to OKM alone (it is priced on its
//! own in `core_paths`). The `update` arm rewrites a row's non-indexed columns;
//! OKM's `put` re-writes its index entries unless the replaced row's own faces
//! are byte-identical to the new ones (ADR-0086), which is the same shape as
//! SQLite leaving an untouched index alone — the arms are comparable because
//! both sides now skip what they can, and neither skip is hidden.
//! `range_rows` pays one point read per key because that is what the typed
//! primary verb answered when this record was written; `primary_rows` is the
//! same page through the primary AS an access method (ADR-0083 §1), where the
//! entry already holds the row and the second read is a decode. Both are kept:
//! the difference between the two columns is the price of the second read.
//!
//! Run:
//!
//! ```text
//! cargo bench -p okm-core --features fjall --bench vs_sqlite
//! ```
//!
//! or one group: `... --bench vs_sqlite -- rows_10000`. Numbers are recorded in
//! `docs/internals/benchmarks.md` (the "okm against SQLite" section).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use criterion::{BatchSize, Criterion, Throughput};
use rusqlite::{Connection, params};
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::Duration;

use okm_core::engine::fjall_backend::FjallStore;
use okm_core::engine::redb_backend::RedbStore;
use okm_core::engine::storage::prefix_end;
use okm_core::{
    Batch, Collection, DocumentEncode, KeyEncode, KvIndex, Primary, VirtualStorage, parts,
};

// ---------- the corpus ----------

/// The scales the bench sweeps. Ten thousand to a hundred thousand: the point
/// where an embedded store is a real application's table rather than a demo.
const SCALES: [u64; 3] = [10_000, 50_000, 100_000];
const BIG_TENANT: u32 = 1;
const SCATTERED: u64 = 20;
/// The tenant the index arms probe: a scattered one, never the big tenant.
const PROBE_ORG: u32 = 2;
/// The rows a range arm walks: one page in primary-key order.
const RANGE_ROWS: usize = 1_000;
/// Rows per batch on both sides of the batched-load arm.
const BATCH_ROWS: u64 = 1_000;

fn org_of(i: u64) -> u32 {
    if !i.is_multiple_of(10) {
        BIG_TENANT
    } else {
        2 + ((i / 10) % SCATTERED) as u32
    }
}

/// Three bits of a multiplicative hash: independent of the tenant assignment.
fn status_of(i: u64) -> u8 {
    ((i.wrapping_mul(2_654_435_761) >> 29) & 7) as u8
}

#[derive(KeyEncode, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct CmpKey {
    pub org_id: u32, // 4B — leading, low cardinality
    pub row_id: u64, // 8B — trailing, one per row
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(CmpKey)]
#[ok_ns(12)]
#[ok_index(by_org { fields(org_id) })]
#[ok_index(by_org_status { fields(org_id, status) })]
#[ok_index(by_org_covered { fields(org_id), includes(amount) })]
pub struct CmpRow {
    pub org_id: u32,
    pub status: u8,
    pub amount: u64,
    pub label: String,
}

use __OkmIndex_CmpRow_by_org as ByOrg;
use __OkmIndex_CmpRow_by_org_covered as ByOrgCovered;

fn key_of(i: u64) -> CmpKey {
    CmpKey {
        org_id: org_of(i),
        row_id: i,
    }
}

fn row_of(i: u64) -> CmpRow {
    CmpRow {
        org_id: org_of(i),
        status: status_of(i),
        amount: i.wrapping_mul(1_000_003),
        label: format!("order-{i}"),
    }
}

fn org_probe(org: u32) -> [u8; 4] {
    org.to_be_bytes()
}

// ---------- one seeded pair, shared by every arm of a scale ----------

type Col = Collection<FjallStore, CmpKey, CmpRow>;
type RedbCol = Collection<RedbStore, CmpKey, CmpRow>;

struct Fixture {
    // Declared first: the store must be dropped before the directory it lives in.
    col: Col,
    redb_col: RedbCol,
    sql: Connection,
    // Handles and the SQLite file's directory, kept alive for the fixture's
    // lifetime and never read after seeding (dropping either would take the
    // corpus with it).
    #[allow(dead_code)]
    ks: fjall::Keyspace,
    #[allow(dead_code)]
    db: fjall::Database,
    dir: tempfile::TempDir,
    #[allow(dead_code)]
    sql_dir: tempfile::TempDir,
    #[allow(dead_code)]
    redb_dir: tempfile::TempDir,
    sql_path: PathBuf,
    /// Rows behind the probe tenant — the fan-out every index arm pays.
    probe_rows: usize,
    n: u64,
}

fn dir_bytes(path: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&p) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else {
                total += md.len();
            }
        }
    }
    total
}

/// The SQLite side's schema: clustered on the primary key, one index per
/// declared access method, `amount` carried by the covered one.
const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE t (
    org_id INTEGER NOT NULL,
    row_id INTEGER NOT NULL,
    status INTEGER NOT NULL,
    amount INTEGER NOT NULL,
    label  TEXT    NOT NULL,
    PRIMARY KEY (org_id, row_id)
) WITHOUT ROWID;
CREATE INDEX by_org ON t(org_id);
CREATE INDEX by_org_status ON t(org_id, status);
CREATE INDEX by_org_covered ON t(org_id, amount);
";

impl Fixture {
    fn seed(n: u64) -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("temp dir");
        let db = fjall::Database::create_or_recover(fjall::Config::new(dir.path()))
            .expect("open fjall db");
        let ks = db
            .keyspace("vs-sqlite", fjall::KeyspaceCreateOptions::default)
            .expect("keyspace");
        let store = FjallStore::from_db(db.clone(), "vs-sqlite").expect("open fjall");
        let col: Col = Collection::open(store).unwrap();

        let t0 = std::time::Instant::now();
        for i in 0..n {
            col.put(&key_of(i), &row_of(i)).expect("seed okm");
        }
        let okm_seed = t0.elapsed();
        // Seal the memtable and let the worker drain: otherwise every read is served
        // from memory and the comparison measures two memtables.
        col.store().persist().ok();
        ks.rotate_memtable_and_wait().expect("seal memtable");
        col.store().persist().ok();
        let mut last = db.compactions_completed();
        let mut stable = 0u32;
        for _ in 0..600 {
            std::thread::sleep(Duration::from_millis(50));
            let now = db.compactions_completed();
            if db.active_compactions() == 0 && now == last {
                stable += 1;
                if stable >= 10 {
                    break;
                }
            } else {
                stable = 0;
            }
            last = now;
        }

        let sql_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("temp dir");
        let sql_path = sql_dir.path().join("cmp.db");
        let t0 = std::time::Instant::now();
        let sql = {
            let mut conn = Connection::open(&sql_path).expect("open sqlite");
            conn.execute_batch(SCHEMA).expect("schema");
            let tx = conn.transaction().expect("txn");
            {
                let mut ins = tx
                    .prepare(
                        "INSERT INTO t (org_id, row_id, status, amount, label) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .expect("prepare insert");
                for i in 0..n {
                    let row = row_of(i);
                    ins.execute(params![
                        org_of(i) as i64,
                        i as i64,
                        row.status as i64,
                        row.amount as i64,
                        row.label,
                    ])
                    .expect("seed sqlite");
                }
            }
            tx.commit().expect("commit seed");
            conn
        };
        let sql_seed = t0.elapsed();

        // The third engine: redb, a copy-on-write B-tree. Same rows, same
        // declarations — the arm that says whether the engine's iteration or the
        // model layer is what separates okm from a page-cursor store.
        let redb_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("temp dir");
        let redb_store = RedbStore::open(&redb_dir.path().join("cmp.redb")).expect("open redb");
        let redb_col: RedbCol = Collection::open(redb_store).unwrap();
        let t0 = std::time::Instant::now();
        for i in 0..n {
            redb_col.put(&key_of(i), &row_of(i)).expect("seed redb");
        }
        let redb_seed = t0.elapsed();

        let mut f = Fixture {
            col,
            redb_col,
            sql,
            ks,
            db,
            dir,
            sql_dir,
            sql_path,
            redb_dir,
            probe_rows: 0,
            n,
        };

        // Both corpora must agree before any delta between the arms means
        // anything: a silent divergence (an off-by-one seed, a dropped row)
        // would show up as a timing difference and never as an error.
        let okm_probe = f
            .col
            .scan_exact::<ByOrg>(&org_probe(PROBE_ORG))
            .parts::<()>()
            .count();
        let sql_probe: i64 = f
            .sql
            .query_row(
                "SELECT COUNT(*) FROM t WHERE org_id = ?1",
                params![PROBE_ORG as i64],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(okm_probe, sql_probe as usize, "probe tenant's fan-out");
        assert_eq!(okm_probe, (n / 10 / SCATTERED) as usize, "expected fan-out");

        let okm_rows = f.col.scan_keys(&CmpKey::prefix().finish()).count();
        let sql_rows: i64 = f
            .sql
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(okm_rows as i64, sql_rows, "total rows");
        assert_eq!(sql_rows, n as i64, "seeded row count");
        let redb_rows = f.redb_col.scan_keys(&CmpKey::prefix().finish()).count();
        assert_eq!(redb_rows as i64, sql_rows, "redb total rows");

        // The first page in primary-key order must be the same page on both sides.
        let okm_first: Vec<CmpKey> = f
            .col
            .scan_keys(&CmpKey::prefix().org_id(BIG_TENANT).finish())
            .take(RANGE_ROWS)
            .map(|k| k.unwrap())
            .collect();
        assert_eq!(okm_first.len(), RANGE_ROWS, "range page");
        let mut stmt = f
            .sql
            .prepare("SELECT row_id FROM t WHERE org_id = ?1 ORDER BY row_id LIMIT ?2")
            .unwrap();
        let sql_first: Vec<u64> = stmt
            .query_map(params![BIG_TENANT as i64, RANGE_ROWS as i64], |r| {
                r.get::<_, i64>(0).map(|v| v as u64)
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        drop(stmt);
        assert_eq!(
            okm_first.iter().map(|k| k.row_id).collect::<Vec<_>>(),
            sql_first,
            "the same first page"
        );

        f.probe_rows = okm_probe;
        // Warm every page the measured arms touch.
        black_box(f.col.get_row(&key_of(n / 3)).unwrap().is_some());
        black_box(
            f.sql
                .query_row(
                    "SELECT org_id, row_id, status, amount, label FROM t \
                     WHERE org_id = ?1 AND row_id = ?2",
                    params![org_of(n / 3) as i64, (n / 3) as i64],
                    |r| Ok(r.get::<_, i64>(0)?.to_string()),
                )
                .unwrap(),
        );

        println!("--- corpus: {n} rows ---");
        println!("probe tenant #{PROBE_ORG}:  {okm_probe} rows behind one index value");
        println!("seed, okm (one put per row): {okm_seed:?}");
        println!("seed, redb (one put per row): {redb_seed:?}");
        println!("seed, sqlite (one txn):      {sql_seed:?}");
        // The journal is a fixed allocation, so the store's own files are what
        // compares with a database file — the same split `size_vs_parquet` draws.
        let total = f.db.disk_space().expect("disk_space");
        let journal = f.db.journal_disk_space().expect("journal");
        println!(
            "on disk, okm:             {:.1} MiB data + {:.1} MiB journal (dir {:.1} MiB)",
            (total - journal) as f64 / (1024.0 * 1024.0),
            journal as f64 / (1024.0 * 1024.0),
            dir_bytes(f.dir.path()) as f64 / (1024.0 * 1024.0)
        );
        let mut sql_bytes = std::fs::metadata(&f.sql_path).map(|m| m.len()).unwrap_or(0);
        let mut wal = f.sql_path.clone().into_os_string();
        wal.push("-wal");
        let wal_bytes = std::fs::metadata(PathBuf::from(wal))
            .map(|m| m.len())
            .unwrap_or(0);
        sql_bytes += wal_bytes;
        println!(
            "on disk, sqlite:          {:.1} MiB db + {:.1} MiB wal",
            sql_bytes as f64 / (1024.0 * 1024.0),
            wal_bytes as f64 / (1024.0 * 1024.0)
        );
        // What the pragmas actually landed on, printed so the fairness claim in
        // the module note is checkable rather than asserted.
        let jm: String = f
            .sql
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        let sync: i64 = f
            .sql
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        println!("sqlite config:            journal_mode={jm}, synchronous={sync} (1 = NORMAL)");
        f
    }
}

// ---------- the read and write arms, per scale ----------

fn ops(c: &mut Criterion, f: &Fixture) {
    let n = f.n;
    let point = key_of(n / 3);
    let probe = org_probe(PROBE_ORG);
    let range_probe = CmpKey::prefix().org_id(BIG_TENANT).finish();
    let mut g = c.benchmark_group(format!("rows_{n}"));
    g.sample_size(50);
    g.measurement_time(Duration::from_secs(4));
    g.warm_up_time(Duration::from_secs(1));

    // --- point get: one row by full primary key ---
    g.throughput(Throughput::Elements(1));
    {
        let mut stmt = f
            .sql
            .prepare(
                "SELECT org_id, row_id, status, amount, label FROM t \
                 WHERE org_id = ?1 AND row_id = ?2",
            )
            .unwrap();
        let (org, rid) = (point.org_id as i64, point.row_id as i64);
        g.bench_function("okm/point_get", |b| {
            b.iter(|| black_box(f.col.get_row(black_box(&point)).unwrap().map(|r| r.amount)))
        });
        g.bench_function("sqlite/point_get", |b| {
            b.iter(|| {
                black_box(
                    stmt.query_row(params![black_box(org), black_box(rid)], |r| {
                        let _label: String = r.get(4)?;
                        r.get::<_, i64>(3)
                    })
                    .unwrap(),
                )
            })
        });
    }

    // --- index scan with fetch-back: the probe tenant's rows ---
    g.throughput(Throughput::Elements(f.probe_rows as u64));
    {
        let mut stmt = f
            .sql
            .prepare("SELECT org_id, row_id, status, amount, label FROM t WHERE org_id = ?1")
            .unwrap();
        g.bench_function("okm/index_scan", |b| {
            b.iter(|| {
                let mut acc = 0u64;
                for hit in f.col.scan_exact::<ByOrg>(black_box(&probe)) {
                    acc += hit.unwrap().2.map(|r| r.amount).unwrap_or(0);
                }
                black_box(acc)
            })
        });
        g.bench_function("sqlite/index_scan", |b| {
            b.iter(|| {
                let mut acc = 0i64;
                let mut rows = stmt
                    .query_map(params![black_box(PROBE_ORG as i64)], |r| {
                        let _label: String = r.get(4)?;
                        r.get::<_, i64>(3)
                    })
                    .unwrap();
                for row in rows.by_ref() {
                    acc += row.unwrap();
                }
                black_box(acc)
            })
        });
    }

    // --- covered: the same index value, no row read on either side ---
    {
        let mut stmt = f
            .sql
            .prepare("SELECT amount FROM t WHERE org_id = ?1")
            .unwrap();
        g.bench_function("okm/covered_scan", |b| {
            b.iter(|| {
                black_box(
                    f.col
                        .scan_exact::<ByOrgCovered>(black_box(&probe))
                        .parts::<(parts::Include,)>()
                        .filter(|r| r.is_ok())
                        .count(),
                )
            })
        });
        g.bench_function("sqlite/covered_scan", |b| {
            b.iter(|| {
                let mut acc = 0i64;
                let mut rows = stmt
                    .query_map(params![black_box(PROBE_ORG as i64)], |r| r.get::<_, i64>(0))
                    .unwrap();
                for row in rows.by_ref() {
                    acc += row.unwrap();
                }
                black_box(acc)
            })
        });
    }

    // --- a 1 000-row page in primary-key order: keys only ---
    g.throughput(Throughput::Elements(RANGE_ROWS as u64));
    {
        let mut stmt = f
            .sql
            .prepare("SELECT row_id FROM t WHERE org_id = ?1 ORDER BY row_id LIMIT ?2")
            .unwrap();
        g.bench_function("okm/range_keys", |b| {
            b.iter(|| {
                black_box(
                    f.col
                        .scan_keys(black_box(&range_probe))
                        .take(RANGE_ROWS)
                        .map(|k| k.unwrap().row_id)
                        .sum::<u64>(),
                )
            })
        });
        g.bench_function("sqlite/range_keys", |b| {
            b.iter(|| {
                let mut acc = 0i64;
                let mut rows = stmt
                    .query_map(
                        params![black_box(BIG_TENANT as i64), RANGE_ROWS as i64],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap();
                for row in rows.by_ref() {
                    acc += row.unwrap();
                }
                black_box(acc)
            })
        });
    }

    // --- the same page, rows: the primary verb answers keys, so OKM pays one
    //     point read per key here; SQLite's clustered read hands back the row. ---
    {
        let mut stmt = f
            .sql
            .prepare(
                "SELECT org_id, row_id, status, amount, label FROM t \
                 WHERE org_id = ?1 ORDER BY row_id LIMIT ?2",
            )
            .unwrap();
        g.bench_function("okm/range_rows", |b| {
            b.iter(|| {
                let mut acc = 0u64;
                for k in f.col.scan_keys(black_box(&range_probe)).take(RANGE_ROWS) {
                    let k = k.unwrap();
                    acc += f.col.get_row(&k).unwrap().map(|r| r.amount).unwrap_or(0);
                }
                black_box(acc)
            })
        });
        // The same page through the PRIMARY as an access method (ADR-0083 §1):
        // its entries carry the payload, so `Row` is a decode here, not a read.
        g.bench_function("okm/primary_rows", |b| {
            b.iter(|| {
                let mut acc = 0u64;
                for item in f
                    .col
                    .scan::<Primary<CmpRow>>(black_box(range_probe.as_bytes()))
                    .parts::<(parts::Key, parts::Row)>()
                    .take(RANGE_ROWS)
                {
                    let (_, row) = item.unwrap();
                    acc += row.unwrap().amount;
                }
                black_box(acc)
            })
        });
        g.bench_function("sqlite/range_rows", |b| {
            b.iter(|| {
                let mut acc = 0i64;
                let mut rows = stmt
                    .query_map(
                        params![black_box(BIG_TENANT as i64), RANGE_ROWS as i64],
                        |r| {
                            let _label: String = r.get(4)?;
                            r.get::<_, i64>(3)
                        },
                    )
                    .unwrap();
                for row in rows.by_ref() {
                    acc += row.unwrap();
                }
                black_box(acc)
            })
        });
    }

    // --- overwrite an existing row (non-indexed columns: see the module note) ---
    g.throughput(Throughput::Elements(1));
    {
        let mut stmt = f
            .sql
            .prepare("UPDATE t SET amount = ?3, label = ?4 WHERE org_id = ?1 AND row_id = ?2")
            .unwrap();
        let fresh = CmpRow {
            amount: 42,
            label: "updated".to_string(),
            ..row_of(n / 3)
        };
        g.bench_function("okm/update", |b| {
            b.iter(|| {
                f.col.put(black_box(&point), black_box(&fresh)).unwrap();
                black_box(())
            })
        });
        g.bench_function("sqlite/update", |b| {
            b.iter(|| {
                black_box(
                    stmt.execute(params![
                        black_box(point.org_id as i64),
                        black_box(point.row_id as i64),
                        42i64,
                        "updated",
                    ])
                    .unwrap(),
                )
            })
        });
    }

    // --- the engine alone: what the same questions cost with no model layer.
    //     These are the arm that says whether a gap is the store or okm: raw
    //     entry bytes, no key struct, no document decode, no fetch-back. ---
    {
        let point_pk = f.col.primary_key(&point);
        g.throughput(Throughput::Elements(1));
        g.bench_function("fjall/point_get", |b| {
            b.iter(|| {
                black_box(
                    f.col
                        .store()
                        .get(black_box(&point_pk))
                        .unwrap()
                        .map(|v| v.len()),
                )
            })
        });

        let mut index_begin = ByOrg::entry_prefix(f.col.header(), &[]);
        index_begin.extend_from_slice(&probe);
        let index_end = prefix_end(&index_begin);
        g.throughput(Throughput::Elements(f.probe_rows as u64));
        g.bench_function("fjall/index_scan", |b| {
            b.iter(|| {
                let mut n = 0u64;
                for item in f
                    .col
                    .store()
                    .scan_range(black_box(&index_begin), index_end.as_deref())
                {
                    let (k, v) = item.unwrap();
                    n += (k.len() + v.len()) as u64;
                }
                black_box(n)
            })
        });

        // The engine's own view: `into_inner` hands back fjall's `Slice` (a
        // refcounted view into the block) and only the length is touched, so
        // nothing is copied. The delta against `fjall/index_scan` is what the
        // trait's owned `(Vec, Vec)` item costs on top of the engine's walk.
        let scan_bounds = index_begin.clone()..index_end.clone().unwrap();
        g.bench_function("fjall/index_scan_nocopy", |b| {
            b.iter(|| {
                let mut n = 0u64;
                for g in f.ks.range(black_box(scan_bounds.clone())) {
                    if let Ok((k, v)) = g.into_inner() {
                        n += (k.as_ref().len() + v.as_ref().len()) as u64;
                    }
                }
                black_box(n)
            })
        });

        // The tenant's primary prefix: the same 1 000-entry window the typed
        // arms walk, bounded by `.take` exactly as `scan_keys(..).take` is.
        let mut range_begin = f.col.primary_key(&CmpKey {
            org_id: BIG_TENANT,
            row_id: 0,
        });
        range_begin.truncate(range_begin.len() - std::mem::size_of::<u64>());
        let range_end = prefix_end(&range_begin);
        g.throughput(Throughput::Elements(RANGE_ROWS as u64));
        g.bench_function("fjall/range_1000", |b| {
            b.iter(|| {
                let mut n = 0u64;
                for item in f
                    .col
                    .store()
                    .scan_range(black_box(&range_begin), range_end.as_deref())
                    .take(RANGE_ROWS)
                {
                    let (k, v) = item.unwrap();
                    n += (k.len() + v.len()) as u64;
                }
                black_box(n)
            })
        });

        // The same window through the VISITOR (ADR-0083 §3): the fold reads the
        // engine's bytes where they are, so the difference against the arm
        // above is exactly the two copies per entry.
        g.bench_function("fjall/range_visit_1000", |b| {
            b.iter(|| {
                let mut n = 0u64;
                let mut seen = 0usize;
                f.col
                    .store()
                    .scan_range_visit(
                        black_box(&range_begin),
                        range_end.as_deref(),
                        &mut |k, v| {
                            n += (k.len() + v.len()) as u64;
                            seen += 1;
                            Ok(if seen >= RANGE_ROWS {
                                std::ops::ControlFlow::Break(())
                            } else {
                                std::ops::ControlFlow::Continue(())
                            })
                        },
                    )
                    .unwrap();
                black_box(n)
            })
        });
    }

    // --- the same questions on redb: a copy-on-write B-tree in the same
    //     process, so a gap that survives here is the model layer's, and a gap
    //     that closes here was the LSM's. ---
    {
        let point_pk = f.redb_col.primary_key(&point);
        g.throughput(Throughput::Elements(1));
        g.bench_function("redb/point_get", |b| {
            b.iter(|| {
                black_box(
                    f.redb_col
                        .store()
                        .get(black_box(&point_pk))
                        .unwrap()
                        .map(|v| v.len()),
                )
            })
        });

        let mut index_begin = ByOrg::entry_prefix(f.redb_col.header(), &[]);
        index_begin.extend_from_slice(&probe);
        let index_end = prefix_end(&index_begin);
        g.throughput(Throughput::Elements(f.probe_rows as u64));
        g.bench_function("redb/index_scan", |b| {
            b.iter(|| {
                let mut n = 0u64;
                for item in f
                    .redb_col
                    .store()
                    .scan_range(black_box(&index_begin), index_end.as_deref())
                {
                    let (k, v) = item.unwrap();
                    n += (k.len() + v.len()) as u64;
                }
                black_box(n)
            })
        });
        g.bench_function("redb/covered_scan", |b| {
            b.iter(|| {
                black_box(
                    f.redb_col
                        .scan_exact::<ByOrgCovered>(black_box(&probe))
                        .parts::<(parts::Include,)>()
                        .filter(|r| r.is_ok())
                        .count(),
                )
            })
        });

        let mut range_begin = f.redb_col.primary_key(&CmpKey {
            org_id: BIG_TENANT,
            row_id: 0,
        });
        range_begin.truncate(range_begin.len() - std::mem::size_of::<u64>());
        let range_end = prefix_end(&range_begin);
        g.throughput(Throughput::Elements(RANGE_ROWS as u64));
        g.bench_function("redb/range_1000", |b| {
            b.iter(|| {
                let mut n = 0u64;
                for item in f
                    .redb_col
                    .store()
                    .scan_range(black_box(&range_begin), range_end.as_deref())
                    .take(RANGE_ROWS)
                {
                    let (k, v) = item.unwrap();
                    n += (k.len() + v.len()) as u64;
                }
                black_box(n)
            })
        });
        g.bench_function("redb/primary_rows", |b| {
            b.iter(|| {
                let mut acc = 0u64;
                for item in f
                    .redb_col
                    .scan::<Primary<CmpRow>>(black_box(range_probe.as_bytes()))
                    .parts::<(parts::Key, parts::Row)>()
                    .take(RANGE_ROWS)
                {
                    let (_, row) = item.unwrap();
                    acc += row.unwrap().amount;
                }
                black_box(acc)
            })
        });
        g.bench_function("redb/range_rows", |b| {
            b.iter(|| {
                let mut acc = 0u64;
                for k in f
                    .redb_col
                    .scan_keys(black_box(&range_probe))
                    .take(RANGE_ROWS)
                {
                    let k = k.unwrap();
                    acc += f
                        .redb_col
                        .get_row(&k)
                        .unwrap()
                        .map(|r| r.amount)
                        .unwrap_or(0);
                }
                black_box(acc)
            })
        });
    }

    g.finish();
}

// ---------- ingest: the whole corpus, per iteration ----------

fn load(c: &mut Criterion, n: u64) {
    let mut g = c.benchmark_group(format!("load_rows_{n}"));
    g.sample_size(10);
    g.measurement_time(Duration::from_secs(20));
    g.throughput(Throughput::Elements(n));

    // One put per row: the semantic write, index entries included, one engine
    // commit each — the shape of a loader that cannot batch.
    g.bench_function("okm/row_at_a_time", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
                let db =
                    fjall::Database::create_or_recover(fjall::Config::new(dir.path())).unwrap();
                let store = FjallStore::from_db(db.clone(), "load").unwrap();
                let col: Col = Collection::open(store).unwrap();
                (dir, db, col)
            },
            |(dir, db, col)| {
                for i in 0..n {
                    col.put(&key_of(i), &row_of(i)).unwrap();
                }
                black_box(db.compactions_completed());
                drop(col);
                drop(dir);
            },
            BatchSize::PerIteration,
        )
    });

    // The batched shape: 1 000 rows per commit, which is what a bulk loader
    // does on either store.
    g.bench_function("okm/batched_1000", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
                let db =
                    fjall::Database::create_or_recover(fjall::Config::new(dir.path())).unwrap();
                let store = FjallStore::from_db(db.clone(), "load").unwrap();
                let col: Col = Collection::open(store).unwrap();
                (dir, db, col)
            },
            |(dir, db, col)| {
                let mut batch = Batch::default();
                for i in 0..n {
                    col.save_with_prev_into(&mut batch, &key_of(i), &row_of(i), None)
                        .unwrap();
                    if (i + 1) % BATCH_ROWS == 0 {
                        col.commit_batch(&batch).unwrap();
                        batch.clear();
                    }
                }
                if !batch.is_empty() {
                    col.commit_batch(&batch).unwrap();
                }
                black_box(db.compactions_completed());
                drop(col);
                drop(dir);
            },
            BatchSize::PerIteration,
        )
    });

    // SQLite, one INSERT per row in autocommit: its own "no batching".
    g.bench_function("sqlite/row_at_a_time", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
                let path = dir.path().join("load.db");
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(SCHEMA).unwrap();
                (dir, path, conn)
            },
            |(dir, path, conn)| {
                let mut ins = conn
                    .prepare(
                        "INSERT INTO t (org_id, row_id, status, amount, label) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .unwrap();
                for i in 0..n {
                    let row = row_of(i);
                    ins.execute(params![
                        org_of(i) as i64,
                        i as i64,
                        row.status as i64,
                        row.amount as i64,
                        row.label,
                    ])
                    .unwrap();
                }
                black_box(&path);
                drop(ins);
                drop(dir);
            },
            BatchSize::PerIteration,
        )
    });

    // SQLite, one transaction per 1 000 rows — the same commit cadence.
    g.bench_function("sqlite/batched_1000", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
                let path = dir.path().join("load.db");
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(SCHEMA).unwrap();
                (dir, path, conn)
            },
            |(dir, path, mut conn)| {
                let mut i = 0u64;
                while i < n {
                    let end = (i + BATCH_ROWS).min(n);
                    let tx = conn.transaction().unwrap();
                    {
                        let mut ins = tx
                            .prepare(
                                "INSERT INTO t (org_id, row_id, status, amount, label) \
                                 VALUES (?1, ?2, ?3, ?4, ?5)",
                            )
                            .unwrap();
                        while i < end {
                            let row = row_of(i);
                            ins.execute(params![
                                org_of(i) as i64,
                                i as i64,
                                row.status as i64,
                                row.amount as i64,
                                row.label,
                            ])
                            .unwrap();
                            i += 1;
                        }
                    }
                    tx.commit().unwrap();
                }
                black_box(&path);
                drop(dir);
            },
            BatchSize::PerIteration,
        )
    });

    g.finish();
}

// ---------- the graph: many small hops ----------

/// The traversal corpus: 100 000 nodes at average out-degree 10 — a million
/// edges — walked from 1 000 seeds. Both stores keep the edge keyed by
/// `(src, dst)` and only read KEYS on a hop, because the neighbour's identity is
/// in the key on both sides: a `WITHOUT ROWID` table whose primary key is
/// `(src, dst)` and a primary entry whose key is the same pair. Neither pays for
/// a row read per edge, so the number is the hop, not the payload.
const NODES: u64 = 100_000;
const DEGREE: u64 = 10;
const SEEDS: u64 = 1_000;
/// Hop counts: one step (the unit cost), two (frontier × 10), four (saturated —
/// the frontier is nearly every node by then).
const HOPS: [u8; 3] = [1, 2, 4];

#[derive(KeyEncode, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct AdjKey {
    pub src: u64,
    pub dst: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(AdjKey)]
#[ok_ns(13)]
pub struct AdjEdge {
    pub weight: u32,
}

type AdjCol = Collection<FjallStore, AdjKey, AdjEdge>;

fn edge_of(i: u64) -> (AdjKey, AdjEdge) {
    let src = i / DEGREE;
    // Scattered successors: a hop really jumps, which is the case a cache would
    // otherwise flatter.
    let dst = (i.wrapping_mul(2_654_435_761) >> 8) % NODES;
    (
        AdjKey { src, dst },
        AdjEdge {
            weight: (i % 97) as u32,
        },
    )
}

/// The graph's schema on the SQLite side: a clustered key on `(src, dst)` and no
/// other index — the same access the OKM side has.
const GRAPH_SCHEMA: &str = "
    PRAGMA journal_mode=WAL;
    PRAGMA synchronous=NORMAL;
    CREATE TABLE edges (src INTEGER NOT NULL, dst INTEGER NOT NULL, w INTEGER NOT NULL,
                        PRIMARY KEY (src, dst)) WITHOUT ROWID;
    CREATE TEMP TABLE seeds (n INTEGER PRIMARY KEY);
";

/// okm: k hops from the seeds, deduplicating `(node, depth)` — the same set a
/// `WITH RECURSIVE ... UNION` produces, so both sides answer one question.
fn walk_okm(col: &AdjCol, hops: u8) -> usize {
    use std::collections::HashSet;
    let mut reached: HashSet<(u64, u8)> = (0..SEEDS).map(|n| (n, 0)).collect();
    let mut frontier: Vec<u64> = (0..SEEDS).collect();
    for depth in 1..=hops {
        let mut next: Vec<u64> = Vec::new();
        for &src in &frontier {
            let probe = AdjKey::prefix().src(src).finish();
            for k in col.scan_keys(&probe) {
                let k = k.unwrap();
                if reached.insert((k.dst, depth)) {
                    next.push(k.dst);
                }
            }
        }
        frontier = next;
    }
    reached.len()
}

/// A hop that knows how dense its frontier is. Costs per SOURCE, so when the
/// frontier covers a large share of the node space, N prefix scans cost more
/// than one sequential pass over every edge: the same relation, read the other
/// way round. The threshold is the crude part — a real planner would price both.
fn walk_okm_adaptive(col: &AdjCol, hops: u8) -> usize {
    use std::collections::HashSet;
    let mut reached: HashSet<(u64, u8)> = (0..SEEDS).map(|n| (n, 0)).collect();
    let mut frontier: Vec<u64> = (0..SEEDS).collect();
    for depth in 1..=hops {
        let dense = (frontier.len() as u64) * 4 > NODES;
        let members: HashSet<u64> = if dense {
            frontier.iter().copied().collect()
        } else {
            HashSet::new()
        };
        let mut next: Vec<u64> = Vec::new();
        if dense {
            for k in col.scan_keys(&okm_core::PrefixProbe::empty()) {
                let k = k.unwrap();
                if members.contains(&k.src) && reached.insert((k.dst, depth)) {
                    next.push(k.dst);
                }
            }
        } else {
            for &src in &frontier {
                let probe = AdjKey::prefix().src(src).finish();
                for k in col.scan_keys(&probe) {
                    let k = k.unwrap();
                    if reached.insert((k.dst, depth)) {
                        next.push(k.dst);
                    }
                }
            }
        }
        frontier = next;
    }
    reached.len()
}

const HOP_SQL: &str = "
    WITH RECURSIVE reach(n, d) AS (
        SELECT n, 0 FROM seeds
        UNION
        SELECT e.dst, r.d + 1 FROM edges e JOIN reach r ON e.src = r.n WHERE r.d < ?1
    ) SELECT count(*) FROM reach";

fn walk_sqlite(conn: &Connection, hops: u8) -> i64 {
    let mut st = conn.prepare_cached(HOP_SQL).unwrap();
    st.query_row(params![hops], |r| r.get(0)).unwrap()
}

fn graph(c: &mut Criterion) {
    let edges = NODES * DEGREE;

    // One fixture per store, built once, walked by every arm.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let db = fjall::Database::create_or_recover(fjall::Config::new(dir.path())).unwrap();
    let store = FjallStore::from_db(db.clone(), "graph").unwrap();
    let col: AdjCol = Collection::open(store).unwrap();
    let mut batch = Batch::default();
    for i in 0..edges {
        let (k, e) = edge_of(i);
        col.save_with_prev_into(&mut batch, &k, &e, None).unwrap();
        if (i + 1) % BATCH_ROWS == 0 {
            col.commit_batch(&batch).unwrap();
            batch.clear();
        }
    }
    if !batch.is_empty() {
        col.commit_batch(&batch).unwrap();
    }
    black_box(db.compactions_completed());

    let sql_path = dir.path().join("graph.sqlite");
    let conn = Connection::open(&sql_path).unwrap();
    conn.execute_batch(GRAPH_SCHEMA).unwrap();
    {
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut ins = tx
                .prepare("INSERT INTO edges (src, dst, w) VALUES (?1, ?2, ?3)")
                .unwrap();
            let mut seed = tx.prepare("INSERT INTO seeds (n) VALUES (?1)").unwrap();
            for n in 0..SEEDS {
                seed.execute(params![n as i64]).unwrap();
            }
            for i in 0..edges {
                let (k, e) = edge_of(i);
                ins.execute(params![k.src as i64, k.dst as i64, e.weight as i64])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    conn.execute_batch("ANALYZE").unwrap();

    // The arms are comparable only if both stores answer the same question: one
    // assertion, at the deepest hop, before anything is timed.
    let reachable = walk_sqlite(&conn, 4);
    assert_eq!(
        walk_okm(&col, 4) as i64,
        reachable,
        "the two stores must reach the same set"
    );
    assert_eq!(
        walk_okm_adaptive(&col, 4) as i64,
        reachable,
        "the dense arm answers the same question"
    );

    let mut g = c.benchmark_group("graph_100000");
    g.sample_size(10);
    g.measurement_time(Duration::from_secs(20));
    g.throughput(Throughput::Elements(NODES * DEGREE));

    for &hops in &HOPS {
        g.bench_function(format!("okm/{hops}_hop"), |b| {
            b.iter(|| black_box(walk_okm(&col, hops)))
        });
        g.bench_function(format!("sqlite/{hops}_hop"), |b| {
            b.iter(|| black_box(walk_sqlite(&conn, hops)))
        });
        g.bench_function(format!("okm/{hops}_hop_dense"), |b| {
            b.iter(|| black_box(walk_okm_adaptive(&col, hops)))
        });
    }
    g.finish();
}

fn main() {
    let mut c: Criterion<_> = Criterion::default().configure_from_args();
    for &n in &SCALES {
        let f = Fixture::seed(n);
        ops(&mut c, &f);
        // Drop the corpus before the ingest arms: they build their own stores.
        drop(f);
        load(&mut c, n);
    }
    graph(&mut c);
    c.final_summary();
}
