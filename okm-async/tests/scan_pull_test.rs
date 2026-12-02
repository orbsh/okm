//! A scan through the sync slatedb facade answers what was written — and it pulls, so the
//! driver is free between batches.
//!
//! What a reader can see is checked here: the keys come back in order across more than one
//! batch, the eager twin (which never changed shape) agrees with the pulled one, and a second
//! scan starts from the beginning because a cursor belongs to one call.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_async::SlatedbSync;
use okm_core::engine::storage::VirtualStorage;

fn store() -> SlatedbSync {
    SlatedbSync::open_mem("scan-pull").expect("slatedb mem open")
}

/// More than one `SCAN_BATCH`, so the cursor really is re-opened mid-walk.
const KEYS: u16 = 300;

fn key(i: u16) -> Vec<u8> {
    vec![b'a', (i >> 8) as u8, i as u8]
}

#[test]
fn a_scan_returns_what_was_written_across_several_batches() {
    let store = store();
    for i in 0..KEYS {
        store.put(key(i), vec![b'v']).unwrap();
    }
    let expected: Vec<Vec<u8>> = (0..KEYS).map(key).collect();

    // The eager path is the reference: same engine, a shape that never changed.
    let eager = store.scan_range_sync(b"a", Some(b"b")).unwrap();
    assert_eq!(eager, expected, "the eager scan is the reference");

    let got: Vec<Vec<u8>> = store
        .scan_range(b"a", Some(b"b"))
        .map(|item| item.expect("a scan item").0)
        .collect();
    assert_eq!(got, expected, "a pulled scan answers every key, in order");

    // Cursors are per call: a second scan does not resume the first.
    let again: Vec<Vec<u8>> = store
        .scan_range(b"a", Some(b"b"))
        .map(|item| item.expect("a scan item").0)
        .take(3)
        .collect();
    assert_eq!(
        again,
        expected[..3].to_vec(),
        "a new scan starts at the beginning"
    );
}

#[test]
fn a_scan_that_is_dropped_early_leaves_the_driver_usable() {
    let store = store();
    for i in 0..KEYS {
        store.put(key(i), vec![b'v']).unwrap();
    }
    // Two keys, then out: the driver still holds the cursor until the drop tells it, and a
    // forgotten cursor would be a leak rather than a wrong answer.
    let head: Vec<Vec<u8>> = store
        .scan_range(b"a", Some(b"b"))
        .map(|item| item.expect("a scan item").0)
        .take(2)
        .collect();
    assert_eq!(head, (0..2).map(key).collect::<Vec<_>>());

    // The same store answers a get and a fresh full scan afterwards.
    assert_eq!(store.get(&key(299)).unwrap(), Some(vec![b'v']));
    let all: Vec<Vec<u8>> = store
        .scan_range(b"a", Some(b"b"))
        .map(|item| item.expect("a scan item").0)
        .collect();
    assert_eq!(all.len(), KEYS as usize);
}
