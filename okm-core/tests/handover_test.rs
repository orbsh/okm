//! Two instances, one log: the handover end to end (ADR-0056 §6).
//!
//! The shape is blue/green with the log as the only thing they share. A holds the claim,
//! serves and appends; B opens on its own store, finds it is the successor, asks A to
//! stop, waits for the position A stopped at, applies the log — and only then claims.
//!
//! A reacts to the request by polling, which is what an instance without a watcher thread
//! does: the request is a file, so noticing it is a `read`, and sealing is the same verb
//! its shutdown path uses.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use std::time::Duration;

use okm_core::changelog::owner::{self, Role, State};
use okm_core::changelog::{ChangelogConfig, ChangelogStore, Location, table_dir};
use okm_core::testing::TestStore;
use okm_core::{Collection, Document, DocumentEncode, KeyEncode};

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct RowKey {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(RowKey)]
#[ok_ns(59)]
#[ok_name("handover_rows")]
pub struct Row {
    pub title: String,
}

fn store(root: &std::path::Path) -> ChangelogStore<TestStore> {
    ChangelogStore::new(TestStore::default(), ChangelogConfig::new(root))
}

fn write(collection: &Collection<ChangelogStore<TestStore>, RowKey, Row>, id: u64, title: &str) {
    collection
        .put(
            &RowKey { id },
            &Row {
                title: title.to_string(),
            },
        )
        .unwrap();
}

#[test]
fn the_successor_asks_applies_and_then_claims() {
    let log = tempfile::tempdir().unwrap();
    let header = <Row as Document>::NS_PREFIX.to_vec();
    let dir = table_dir(log.path(), &header);
    let timeout = Duration::from_secs(5);

    // --- A: the holder. It claims, then serves. ---
    let mut holder_store = store(log.path());
    let _: Collection<_, RowKey, Row> = Collection::open(&holder_store).expect("attach");
    assert_eq!(
        holder_store
            .take_over("A", "/data/a", None, timeout)
            .unwrap()[0]
            .1,
        Role::First,
        "nothing claimed the log yet"
    );
    let holder = Collection::<_, RowKey, Row>::open(holder_store).unwrap();
    write(&holder, 1, "one");
    write(&holder, 2, "two");

    // --- B asks. This is the successor's first write, and it is all it takes. ---
    let request = owner::announce_drain(&dir, "B", "/data/b").unwrap();
    assert_eq!(request.state, State::Draining);

    // --- A notices (an instance without a watcher thread polls) and hands over. ---
    let drained = holder.store().drain_and_hand_over("A", "/data/a").unwrap();
    let position = drained[0].1.sealed.clone().expect("the tail was sealed");
    let claim = owner::read(&dir).unwrap().unwrap();
    assert_eq!(claim.state, State::HandedOver);
    assert_eq!(claim.epoch, request.epoch, "the answer is to this round");
    assert_eq!(claim.position.as_deref(), Some(position.as_str()));

    // --- B finishes: apply the log, then claim. ---
    let mut successor_store = store(log.path());
    let _: Collection<_, RowKey, Row> = Collection::open(&successor_store).expect("attach");
    let roles = successor_store
        .take_over("B", "/data/b", None, timeout)
        .unwrap();
    assert!(
        matches!(roles[0].1, Role::HandedOver { .. }),
        "{:?}",
        roles[0].1
    );

    let claim = owner::read(&dir).unwrap().unwrap();
    assert_eq!(claim.holder, "B");
    assert_eq!(claim.state, State::Writing);
    assert_eq!(claim.data, "/data/b");

    let successor = Collection::<_, RowKey, Row>::open(successor_store).unwrap();
    assert_eq!(
        successor.get_row(&RowKey { id: 1 }).unwrap().unwrap().title,
        "one"
    );
    assert_eq!(
        successor.get_row(&RowKey { id: 2 }).unwrap().unwrap().title,
        "two"
    );

    // And it keeps writing to the same log, above what A left behind.
    write(&successor, 3, "three");
    assert_eq!(
        successor.get_row(&RowKey { id: 3 }).unwrap().unwrap().title,
        "three"
    );
}

#[test]
fn a_second_instance_over_the_same_store_is_refused() {
    let log = tempfile::tempdir().unwrap();
    let mut first = store(log.path());
    let _: Collection<_, RowKey, Row> = Collection::open(&first).expect("attach");
    assert_eq!(
        first
            .take_over("A", "/data/a", None, Duration::from_secs(1))
            .unwrap()[0]
            .1,
        Role::First
    );

    let mut intruder = store(log.path());
    let _: Collection<_, RowKey, Row> = Collection::open(&intruder).expect("attach");
    let err = intruder
        .take_over("B", "/data/a", None, Duration::from_secs(1))
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("share one store"), "{text}");
}

#[test]
fn capture_off_opens_nothing_and_writes_nothing() {
    let log = tempfile::tempdir().unwrap();
    let off = ChangelogStore::new(
        TestStore::default(),
        ChangelogConfig {
            location: Location::Off,
            ..ChangelogConfig::new(log.path())
        },
    );
    let _: Collection<_, RowKey, Row> = Collection::open(&off).expect("attach");
    let app = Collection::<_, RowKey, Row>::open(off).unwrap();
    write(&app, 1, "one");

    assert_eq!(app.store().dir(), None, "no root, so nothing to open");
    assert!(
        app.store().status::<Row>().is_none(),
        "no writer was ever opened"
    );
    assert_eq!(
        std::fs::read_dir(log.path()).unwrap().count(),
        0,
        "the log directory is untouched"
    );
    // The write itself still happened: capture is a hint, the store is the record.
    assert_eq!(
        app.get_row(&RowKey { id: 1 }).unwrap().unwrap().title,
        "one"
    );
}

#[test]
fn a_caught_up_successor_claims_with_after_at_the_handed_position() {
    // The shape-change cutover the take_over doc names: the caller already replayed
    // the tail through its own write path, so nothing is left to apply and `after`
    // names the handed position. The claim is the whole of the step — applying
    // nothing must not be mistaken for "has not caught up".
    let log = tempfile::tempdir().unwrap();
    let header = <Row as Document>::NS_PREFIX.to_vec();
    let dir = table_dir(log.path(), &header);
    let timeout = Duration::from_secs(5);

    let mut holder_store = store(log.path());
    let _: Collection<_, RowKey, Row> = Collection::open(&holder_store).expect("attach");
    holder_store
        .take_over("A", "/data/a", None, timeout)
        .unwrap();
    let holder = Collection::<_, RowKey, Row>::open(holder_store).unwrap();
    write(&holder, 1, "one");
    write(&holder, 2, "two");

    owner::announce_drain(&dir, "B", "/data/b").unwrap();
    let drained = holder.store().drain_and_hand_over("A", "/data/a").unwrap();
    let position = drained[0].1.sealed.clone().expect("the tail was sealed");

    // B is already caught up: it passes the handed position as `after`. Every
    // segment is <= after, so apply_log applies nothing — and the claim still lands.
    let mut successor_store = store(log.path());
    let _: Collection<_, RowKey, Row> = Collection::open(&successor_store).expect("attach");
    let roles = successor_store
        .take_over("B", "/data/b", Some(&position), timeout)
        .unwrap();
    assert!(
        matches!(roles[0].1, Role::HandedOver { .. }),
        "{:?}",
        roles[0].1
    );
    let claim = owner::read(&dir).unwrap().unwrap();
    assert_eq!(claim.holder, "B");
    assert_eq!(claim.state, State::Writing);
}
