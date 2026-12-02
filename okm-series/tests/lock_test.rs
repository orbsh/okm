#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! One writer per root, and what happens when the writer is not polite about leaving.
//!
//! The rule lives in two places and they answer different questions: an OS lock on `LOCK`
//! (so another PROCESS is refused, and the kernel drops the claim when the holder dies —
//! `kill -9` included), and an in-process registry keyed by canonical path (so a second
//! `Log` in this process is refused, which the lock cannot tell apart from a re-entrant one).
//! The pid written inside `LOCK` is a label for the error message, not the authority. Both
//! are tested here, along with the case the design exists for: a writer that was killed
//! mid-batch leaves a directory the next process opens.

use std::path::Path;

use okm_series::{Config, Error, Log, Precision};

fn config() -> Config {
    Config {
        precision: Precision::Ms,
        ..Config::default()
    }
}

fn write_lock(root: &Path, contents: &str) {
    std::fs::create_dir_all(root).expect("create root");
    std::fs::write(root.join("LOCK"), contents).expect("write LOCK");
}

/// A pid that no process holds: /proc is asked rather than assumed dead, because the test
/// writes that number into `LOCK` and needs it to be genuinely free.
fn dead_pid() -> u32 {
    (1_000_000..2_000_000)
        .find(|pid| !Path::new(&format!("/proc/{pid}")).exists())
        .expect("no free-looking pid")
}

/// A process that really holds the log: it opens one and sleeps. Liveness is the OS lock, so
/// a test that wants a held log has to have something holding it — a pid in a file is not a
/// claim any more.
fn a_holding_child(root: &Path) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", "child_holder", "--nocapture", "--ignored"])
        .env("OKM_SERIES_HOLD_CHILD", root)
        .stdout(std::process::Stdio::null())
        // Inherited so a child that dies on its own explains itself instead of showing up as
        // "the child never claimed the log" ten seconds later.
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .expect("spawn the holder")
}

#[test]
fn a_second_log_for_one_root_is_refused_in_this_process() {
    let dir = tempfile::tempdir().expect("temp dir");
    let first = Log::open(dir.path(), config()).expect("first open");

    let refused = Log::open(dir.path(), config());
    match refused {
        Err(Error::AlreadyOpen(root)) => {
            assert_eq!(
                std::fs::canonicalize(dir.path()).expect("canonical"),
                root,
                "the error names the root it refused"
            );
        }
        other => panic!("a second writer in one process must be refused, got {other:?}"),
    }

    // The claim leaves with the log: closing and reopening is the ordinary path, and a
    // refused open must not have wedged anything.
    drop(first);
    Log::open(dir.path(), config()).expect("reopen after close");
}

#[test]
fn the_same_root_under_another_name_is_the_same_root() {
    let dir = tempfile::tempdir().expect("temp dir");
    let _held = Log::open(dir.path(), config()).expect("first open");

    // `root/.` and `root/../root` are the same directory; a registry keyed by the string a
    // caller passed would hand both of them a writer.
    for alias in [
        dir.path().join("."),
        dir.path().join("..").join(dir.path().file_name().unwrap()),
    ] {
        match Log::open(&alias, config()) {
            Err(Error::AlreadyOpen(_)) => {}
            other => panic!(
                "{} must resolve to the held root, got {other:?}",
                alias.display()
            ),
        }
    }
}

#[test]
fn a_symlink_to_a_held_root_is_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let _held = Log::open(dir.path(), config()).expect("first open");

    let link = dir.path().join("alias");
    std::os::unix::fs::symlink(dir.path(), &link).expect("symlink");
    match Log::open(&link, config()) {
        Err(Error::AlreadyOpen(_)) => {}
        other => panic!("a symlink is the same root, got {other:?}"),
    }
}

#[test]
fn a_held_lock_is_refused_and_names_the_holder() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut child = a_holding_child(dir.path());

    // The child holds the log for its own lifetime; this process waits for its claim to
    // land rather than for a file to appear, because the file appears before the lock.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut named = None;
    while std::time::Instant::now() < deadline {
        match Log::open(dir.path(), config()) {
            Err(Error::Locked(pid)) => {
                named = Some(pid);
                break;
            }
            // A log, not the lock: the child has not claimed it yet. Drop and look again.
            Ok(log) => drop(log),
            Err(other) => panic!("unexpected open error: {other:?}"),
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let named = named.expect("the child never claimed the log");
    assert_eq!(named, child.id(), "the error names the process holding it");

    let _ = child.kill();
    let _ = child.wait();
}

/// The pid inside `LOCK` is a label, not a claim: a file naming a LIVE pid that holds nothing
/// is taken over. Deciding from `/proc` refused this case forever — which is the bug.
#[test]
fn a_lock_naming_a_live_pid_is_taken_over_when_nobody_holds_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut idle = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn a live process that holds nothing");
    write_lock(dir.path(), &format!("{}\n", idle.id()));

    let log = Log::open(dir.path(), config()).expect("an unlocked LOCK is not a claim");
    let lock = std::fs::read_to_string(dir.path().join("LOCK")).expect("read LOCK");
    assert_eq!(
        lock.trim().parse::<u32>().expect("a pid"),
        std::process::id(),
        "the LOCK now names this process"
    );
    drop(log);

    let _ = idle.kill();
    let _ = idle.wait();
}

#[test]
fn a_dead_pid_is_taken_over_and_the_lock_rewritten() {
    let dir = tempfile::tempdir().expect("temp dir");
    // A dead pid is the common shape of a lock left by a crash: nothing holds the OS lock, so
    // the next open takes it — the number in the file never enters the decision.
    write_lock(dir.path(), &format!("{}\n", dead_pid()));

    let log = Log::open(dir.path(), config()).expect("take over a stale lock");
    let lock = std::fs::read_to_string(dir.path().join("LOCK")).expect("read LOCK");
    assert_eq!(
        lock.trim().parse::<u32>().expect("a pid"),
        std::process::id(),
        "the LOCK names the new writer"
    );
    drop(log);
}

#[test]
fn a_writer_killed_mid_batch_leaves_a_log_the_next_open_can_read() {
    // The whole point of the file-per-bucket design is that a crash costs the tail of a
    // batch, not the directory. The child writes in plain `append` calls (buffered, no
    // fsync) and is killed without warning; the parent then takes the stale lock and reads
    // whatever is there. Buffered records are expected to be lost — what must NOT happen is
    // an open that fails, or a read that returns torn records.
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("log");

    let child = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", "child_writer", "--nocapture", "--ignored"])
        .env("OKM_SERIES_CRASH_CHILD", &root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn the child writer");

    // Wait for the child to actually be writing: LOCK plus a part file, then a moment.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "the child never opened the log"
        );
        if root.join("LOCK").exists() && part_exists(&root) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::thread::sleep(std::time::Duration::from_millis(60));

    let mut child = child;
    child.kill().expect("kill -9 the writer");
    let _ = child.wait();

    let log = Log::open(&root, config()).expect("the next open takes the stale lock");
    let rows = log.read(0, 1_000_000).expect("read what survived");
    for (ts, offset, body) in &rows {
        assert!(*ts > 0, "a surviving record keeps its stamped time");
        assert!(!body.is_empty(), "offset {offset} read back empty");
    }
    // Not "some records": whatever count, the offsets are a dense run from 0, which is what
    // tells a reader that nothing in the middle was torn.
    for (index, (_, offset, _)) in rows.iter().enumerate() {
        assert_eq!(*offset, index as u64, "offsets are dense and in order");
    }

    // And the log is usable, not merely readable.
    let mut log = log;
    log.append(&body(1)).expect("append after recovery");
    log.flush().expect("flush after recovery");
    assert_eq!(
        log.read(0, 1_000_000).expect("read again").len(),
        rows.len() + 1
    );
}

fn part_exists(root: &Path) -> bool {
    let Ok(buckets) = std::fs::read_dir(root) else {
        return false;
    };
    for bucket in buckets.flatten() {
        let Ok(entries) = std::fs::read_dir(bucket.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("part-") {
                return true;
            }
        }
    }
    false
}

fn body(index: u64) -> okm_series::Body {
    let mut body = okm_series::Body::new();
    body.push(1, okm_series::Value::U64(index));
    body
}

/// The holder half of `a_held_lock_is_refused_and_names_the_holder`: opens the log and sleeps
/// until the parent kills it. Both sides retry, so whichever wins first the test converges.
/// Ignored by default, run only through its own binary.
#[test]
#[ignore]
fn child_holder() {
    let Ok(root) = std::env::var("OKM_SERIES_HOLD_CHILD") else {
        return;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let _log = loop {
        match Log::open(Path::new(&root), config()) {
            Ok(log) => break log,
            Err(Error::Locked(_)) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(error) => panic!("child open: {error}"),
        }
    };
    std::thread::sleep(std::time::Duration::from_secs(60));
}

/// The child half of `a_writer_killed_mid_batch_...`: ignored by default, run only by the
/// test above through its own binary, and it never returns — it is killed.
#[test]
#[ignore]
fn child_writer() {
    let Ok(root) = std::env::var("OKM_SERIES_CRASH_CHILD") else {
        return;
    };
    let mut log = Log::open(Path::new(&root), config()).expect("child open");
    let mut index = 0u64;
    loop {
        log.append(&body(index)).expect("child append");
        if index.is_multiple_of(64) {
            // Buffered, not fsynced: the records between two flushes are the ones a crash
            // is allowed to take.
            log.flush().expect("child flush");
        }
        index += 1;
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}
