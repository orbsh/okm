//! v2 high-level wiring test: merged acc document collection vs the old two-slot DynamicCollection.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use std::time::Instant;

use okm_core::model::dynamic_collection::DynamicCollection;
use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::v2;
use okm_core::{DocumentEncode, KeyEncode, VirtualStorage};
use okm_value::{Dict, Variant as Value};

#[derive(KeyEncode, Clone, Debug, Default, PartialEq)]
pub struct UserKey {
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(DocumentEncode, Clone, Debug, PartialEq)]
#[ok_ref(UserKey)]
#[ok_ns(78)]
pub struct User {
    pub level: u32,
    pub score: u16,
    pub name: String,
}

fn schema() -> CollectionSchema {
    CollectionSchema::of::<UserKey, User>()
}

fn doc(i: u32) -> Dict {
    let mut nested = Dict::new();
    nested.insert("inner".into(), Value::Str(format!("v{i}")));
    nested.insert("flag".into(), Value::Bool(i % 2 == 0));
    let mut d = Dict::new();
    d.insert("level".into(), Value::U32(i));
    d.insert("score".into(), Value::U16((i % 100) as u16));
    d.insert("name".into(), Value::Str(format!("user-{i}")));
    d.insert("note".into(), Value::Str(format!("note-{i}")));
    d.insert("count".into(), Value::U64(i as u64 * 10));
    d.insert("signed".into(), Value::I64(-(i as i64) - 1));
    d.insert("ratio".into(), Value::F64(0.5 + i as f64));
    d.insert("nothing".into(), Value::Null);
    d.insert(
        "tags".into(),
        Value::Array(vec![
            Value::Str(format!("t{i}")),
            Value::U64(i as u64),
            Value::Bool(i % 2 == 0),
        ]),
    );
    d.insert("blob".into(), Value::Bytes(vec![i as u8, 0, 255, 7]));
    d.insert("nested".into(), Value::Map(nested));
    d
}

fn pkey(i: u32) -> Vec<u8> {
    UserKey {
        org_id: 1,
        user_id: i as u64,
    }
    .encode()
}

fn store_bytes<S: VirtualStorage + ?Sized>(store: &S) -> usize {
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = store
        .scan_range(b"", None)
        .collect::<Result<Vec<_>, _>>()
        .expect("scan");
    pairs.iter().map(|(k, v)| k.len() + v.len()).sum()
}

#[test]
fn merged_collection_round_trip_merge_purge_scan() {
    let schema = schema();
    let store = TestStore::default();
    let col = v2::V2Collection::new(store, schema).expect("new");
    let meta = col.ensure_layout().expect("ensure layout");
    assert!(meta.get("acc_schema").is_some());
    assert!(meta.get("schema").is_some());

    let d = doc(7);
    let key = pkey(7);
    col.put(&key, &d).expect("put");
    assert_eq!(col.fetch(&key).expect("fetch").expect("present"), d);
    assert_eq!(col.scan_keys().expect("scan"), vec![key.clone()]);

    let mut patch = Dict::new();
    patch.insert("level".into(), Value::U32(99));
    patch.insert("note".into(), Value::Str("changed".into()));
    patch.insert("extra".into(), Value::Bool(true));
    col.merge(&key, &patch).expect("merge");
    let got = col.fetch(&key).expect("fetch").expect("present");
    assert_eq!(got.get("level"), Some(&Value::U32(99)));
    assert_eq!(got.get("name"), Some(&Value::Str("user-7".into())));
    assert_eq!(got.get("note"), Some(&Value::Str("changed".into())));
    assert_eq!(got.get("extra"), Some(&Value::Bool(true)));
    assert_eq!(got.get("count"), Some(&Value::U64(70)));

    assert!(col.purge(&key).expect("purge"));
    assert!(col.fetch(&key).expect("fetch").is_none());
    assert!(!col.purge(&key).expect("purge absent"));
}

#[test]
fn merged_collection_size_and_latency_against_the_old_encoding() {
    const N: u32 = 100;
    const ROUNDS: usize = 5;
    let schema = schema();
    let old_store = TestStore::default();
    let old = DynamicCollection::new(old_store, 78, schema.clone(), Vec::new());
    old.ensure_layout().expect("old layout");
    let new_store = TestStore::default();
    let new = v2::V2Collection::new(new_store, schema).expect("new");
    new.ensure_layout().expect("new layout");

    // One warm-up pass on both sides before timing.
    for i in 0..N {
        old.put(&pkey(i), (&doc(i),)).expect("old warmup put");
        new.replace(&pkey(i), &doc(i)).expect("new warmup put");
    }
    for i in 0..N {
        let _ = old.fetch(&pkey(i)).expect("old warmup fetch");
        let _ = new.fetch(&pkey(i)).expect("new warmup fetch");
    }

    let mut old_put_us = 0u128;
    let mut new_put_us = 0u128;
    let mut old_fetch_us = 0u128;
    let mut new_fetch_us = 0u128;
    for _ in 0..ROUNDS {
        let t0 = Instant::now();
        for i in 0..N {
            old.put(&pkey(i), (&doc(i),)).expect("old put");
        }
        old_put_us += t0.elapsed().as_micros();

        let t1 = Instant::now();
        for i in 0..N {
            new.replace(&pkey(i), &doc(i)).expect("new put");
        }
        new_put_us += t1.elapsed().as_micros();

        let t2 = Instant::now();
        for i in 0..N {
            let got = old.fetch(&pkey(i)).expect("old fetch").expect("old row");
            assert_eq!(got, doc(i));
        }
        old_fetch_us += t2.elapsed().as_micros();

        let t3 = Instant::now();
        for i in 0..N {
            let got = new.fetch(&pkey(i)).expect("new fetch").expect("new row");
            assert_eq!(got, doc(i));
        }
        new_fetch_us += t3.elapsed().as_micros();
    }

    let old_bytes = store_bytes(old.store());
    let new_bytes = store_bytes(new.store());
    eprintln!(
        "v2 result: rows={N} rounds={ROUNDS} old_bytes={old_bytes} new_bytes={new_bytes} old_put_us={old_put_us} new_put_us={new_put_us} old_fetch_us={old_fetch_us} new_fetch_us={new_fetch_us}",
    );
    assert_eq!(new.scan_keys().expect("scan").len(), N as usize);
    assert!(new_bytes > 0 && old_bytes > 0);
}

#[test]
fn v2_collection_round_trips_on_every_enabled_engine() {
    for (name, store) in TestStore::matrix() {
        let schema = schema();
        let col = v2::V2Collection::new(store, schema).expect("new");
        col.ensure_layout().expect("layout");
        for i in 0..5 {
            let d = doc(i);
            let key = pkey(i);
            col.put(&key, &d).expect(name);
            assert_eq!(col.fetch(&key).expect(name).expect("present"), d, "{name}");
        }
        assert_eq!(col.scan_keys().expect(name).len(), 5, "{name}");
    }
}
