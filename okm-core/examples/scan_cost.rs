//! What does a bounded range scan cost, and what does it scale with?
//!
//! Written to explain a measurement on mudra's live store: `get_row` is ~5 µs
//! there, while every `scan_range` call is 2–16 ms — and 68 ms on a copy taken
//! under a live writer. A fresh one-keyspace store answers the same bounded
//! range in ~19 µs, so the cost is not "fjall scans are slow"; something about
//! the store's SHAPE is.
//!
//! The candidate shapes, each one row of the table below:
//!
//! 1. `fresh`      — 50k keys, one namespace, written in a few batches
//! 2. `shared-ks`  — the same 50k under one prefix, plus 350k under another
//!                   prefix in the SAME keyspace (mudra keeps eleven
//!                   collections in one keyspace, distinguished by a ns bytes
//!                   prefix)
//! 3. `commits`    — 50k keys in 5,000 small commits (more flushes/segments)
//! 4. `rewrite`    — 50k keys, then every key rewritten 10 times (versions)
//! 5. `reopened`   — shape 1 closed and reopened (recovery path)
//!
//! Each row prints: point get, a bounded range that matches one key, and a
//! bounded range that matches nothing — separated, because a seek that finds
//! nothing and a seek that finds one row should cost the same, and if they do
//! not, the cost is the WALK, not the setup.
//!
//! Run:
//! ```text
//! cargo run -p okm-core --release --example scan_cost --features fjall
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fjall::{Database, Keyspace, KeyspaceCreateOptions};

const KEYS: usize = 50_000;
const VALUE: usize = 2048;

fn open(dir: &Path) -> (Database, Keyspace) {
    let db = Database::builder(dir).open().expect("open");
    let ks = db
        .keyspace("data", KeyspaceCreateOptions::default)
        .expect("keyspace");
    (db, ks)
}

fn key(prefix: &str, i: usize) -> Vec<u8> {
    format!("{prefix}{i:08}").into_bytes()
}

fn fill(db: &Database, ks: &Keyspace, prefix: &str, n: usize, chunk: usize) {
    let value = vec![9u8; VALUE];
    let mut i = 0;
    while i < n {
        let mut b = db.batch();
        for j in i..(i + chunk).min(n) {
            b.insert(ks, key(prefix, j), &value);
        }
        b.commit().expect("commit");
        i += chunk;
    }
}

/// `iters` point gets on one key; ns/call.
fn time_get(ks: &Keyspace, k: &[u8], iters: usize) -> Duration {
    let t = Instant::now();
    for _ in 0..iters {
        std::hint::black_box(ks.get(k).unwrap());
    }
    t.elapsed() / iters as u32
}

/// `iters` bounded ranges matching exactly one key.
fn time_range_hit(ks: &Keyspace, lo: &[u8], iters: usize) -> Duration {
    let mut hi = lo.to_vec();
    *hi.last_mut().unwrap() = hi.last().unwrap().wrapping_add(1);
    let t = Instant::now();
    for _ in 0..iters {
        let n = ks.range(lo..hi.as_slice()).count();
        std::hint::black_box(n);
    }
    t.elapsed() / iters as u32
}

/// `iters` bounded ranges in a region that holds nothing.
fn time_range_miss(ks: &Keyspace, iters: usize) -> Duration {
    let t = Instant::now();
    for _ in 0..iters {
        let n = ks.range(&b"zzzzzzzz"[..]..&b"zzzzzzzz~"[..]).count();
        std::hint::black_box(n);
    }
    t.elapsed() / iters as u32
}

fn report(name: &str, ks: &Keyspace, probe: &[u8], iters: usize) {
    let get = time_get(ks, probe, iters);
    let hit = time_range_hit(ks, probe, iters);
    let miss = time_range_miss(ks, iters);
    println!("{name:<24} get {get:>10?}  range(one) {hit:>10?}  range(none) {miss:>10?}");
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("okm-scan-cost-{name}"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn main() {
    let iters = 200;
    println!("{KEYS} keys x {VALUE} B per shape; {iters} iterations each\n");

    // 1. fresh
    {
        let d = tmp("fresh");
        let (db, ks) = open(&d);
        fill(&db, &ks, "a", KEYS, 2000);
        report("fresh", &ks, &key("a", KEYS / 2), iters);
    }

    // 2. one keyspace, two prefixes (mudra's eleven collections share one)
    {
        let d = tmp("shared");
        let (db, ks) = open(&d);
        fill(&db, &ks, "a", KEYS, 2000);
        fill(&db, &ks, "b", 7 * KEYS, 2000);
        report("shared-keyspace(8x)", &ks, &key("a", KEYS / 2), iters);
    }

    // 3. many small commits
    {
        let d = tmp("commits");
        let (db, ks) = open(&d);
        fill(&db, &ks, "a", KEYS, 10);
        report("many-commits", &ks, &key("a", KEYS / 2), iters);
    }

    // 4. rewrite churn
    {
        let d = tmp("rewrite");
        let (db, ks) = open(&d);
        fill(&db, &ks, "a", KEYS, 2000);
        for _ in 0..10 {
            fill(&db, &ks, "a", KEYS, 2000);
        }
        report("rewritten-10x", &ks, &key("a", KEYS / 2), iters);
    }

    // 5. reopened (recovery)
    {
        let d = tmp("reopen");
        {
            let (db, ks) = open(&d);
            fill(&db, &ks, "a", KEYS, 2000);
        } // drop = close
        let (_db, ks) = open(&d);
        report("reopened", &ks, &key("a", KEYS / 2), iters);
    }

    // 6. random overwrite churn — mudra's real pattern: rows are rewritten in
    // no particular order for months, so every key accumulates versions across
    // whatever segments the flushes produced
    {
        let d = tmp("churn");
        let (db, ks) = open(&d);
        fill(&db, &ks, "a", KEYS, 2000);
        let value = vec![9u8; VALUE];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let t = Instant::now();
        for round in 0..20 {
            let mut b = db.batch();
            for _ in 0..KEYS / 4 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let i = (seed % KEYS as u64) as usize;
                b.insert(&ks, key("a", i), &value);
            }
            b.commit().unwrap();
            if round % 5 == 4 {
                report(&format!("churn-{round}x"), &ks, &key("a", KEYS / 2), iters);
            }
        }
        println!("  (churn writes took {:?})", t.elapsed());
    }
}
