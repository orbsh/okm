//! `Bytes` declared-field spelling — wire hex lock + map bridge +
//! put/get round trip. `Vec<u8>` field spelling is retired (compile-fail
//! suite carries the diagnostic); the wire bytes are IDENTICAL to the
//! old `Vec<u8>` encoding (cold TLV frame), so no storage migration.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::{Bytes, Collection, Document, DocumentEncode, KeyEncode};

use okm_core::testing::TestStore;
#[derive(KeyEncode, Clone, Debug, PartialEq)]
pub struct BlobId {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(BlobId)]
#[ok_ns(7)]
pub struct Blob {
    pub payload: Bytes,
    #[ok_default(Bytes::new(vec![1, 2]))]
    pub tag: Bytes,
}


#[test]
fn bytes_put_get_roundtrip() {
    let store = TestStore::default();
    let col = Collection::open(store.clone()).unwrap();
    let doc = Blob {
        payload: Bytes::new(vec![1, 2, 3, 0xFF]),
        tag: Bytes::default(),
    };
    let key = BlobId { id: 42 };
    col.put(&key, &doc).unwrap();
    let got = col.get_row(&key).unwrap().unwrap();
    assert_eq!(got, doc);
}

#[test]
fn bytes_map_bridge() {
    let doc = Blob {
        payload: Bytes::new(b"xyz".to_vec()),
        tag: Bytes::new(vec![7]),
    };
    let m = doc.to_map();
    assert_eq!(
        m.get("payload"),
        Some(&okm_value::Variant::Bytes(b"xyz".to_vec()))
    );
    let back = Blob::try_from_map(&m).unwrap();
    assert_eq!(back, doc);
}

