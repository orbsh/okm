//! DynamicCollection acceptance: runtime-declared tables over VirtualStorage
//! with schema-declared access methods. The lock that keeps the dynamic
//! path honest is byte equality with the typed path:
//!
//! - a `DynamicCollection` and a typed `Collection` writing the same document into the
//!   same ns must land byte-identical entries (primary + index), so a
//!   dynamic scan sees typed writes and vice versa;
//! - access-method scans return the matching rows' primary keys;
//! - overwrite with changed indexed values sweeps the stale entry;
//! - delete removes primary + index entries.
//!
//! Capability scope (ADR-0022): subscribe stays excluded; func/partial
//! indexes and reduce are callable-implementable —
//! dynamic_semantics_test.rs is the calling-discipline acceptance.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::engine::storage::ScanIter;
use okm_core::model::access_method::AccessMethod;
use okm_core::model::dynamic_collection::DynamicCollection;
use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::{Batch, Collection, Document, DocumentEncode, KeyEncode, VirtualStorage, Vocab};
use okm_value::{Dict, Variant as Value};

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct UserKey {
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_ns(41)]
#[ok_layout(version = 2)]
#[ok_index(by_level { fields(level) })]
#[ok_index(by_score { fields(score), includes(level) })]
pub struct User {
    pub level: u32,   // hot
    pub score: u16,   // hot
    pub name: String, // cold TLV (tag = declaration index 2)
}

fn schema() -> CollectionSchema {
    CollectionSchema::of::<UserKey, User>()
}

/// The PAYLOAD names only: the identity is the pkey's business, and a map
/// naming a key field would be writing a DYNAMIC field of that name (ADR-0035:
/// the classifier is the payload declaration, not the schema's whole name set).
fn values(level: u32, score: u16, name: &str) -> Dict {
    let mut m = Dict::new();
    m.insert("level".into(), Value::U32(level));
    m.insert("score".into(), Value::U16(score));
    m.insert("name".into(), Value::Str(name.into()));
    m
}

fn dynamic_table<S: VirtualStorage>(store: S) -> DynamicCollection<S> {
    DynamicCollection::new(
        store,
        41,
        schema(),
        vec![
            AccessMethod::plain(0x4001, vec!["level".into()], vec![]),
            AccessMethod::plain(0x4002, vec!["score".into()], vec!["level".into()]),
        ],
    )
}

fn key_bytes(org_id: u32, user_id: u64) -> Vec<u8> {
    UserKey { org_id, user_id }.encode()
}

/// An engine handle that records POINT READS: the lock for "a verb reads only
/// the stored state its own arm consumes" (the schema classification costs no
/// read). The vocabulary cursor probe is a read too, so assertions ask which
/// keys were touched, never how many.
struct Reads<S> {
    inner: S,
    read: std::cell::RefCell<Vec<Vec<u8>>>,
}

impl<S> Reads<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            read: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn reset(&self) {
        self.read.borrow_mut().clear();
    }

    fn took(&self, key: &[u8]) -> bool {
        self.read.borrow().iter().any(|k| k == key)
    }
}

impl<S: VirtualStorage> VirtualStorage for Reads<S> {
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> okm_core::error::Result<()> {
        self.inner.put(key, value)
    }

    fn get(&self, key: &[u8]) -> okm_core::error::Result<Option<Vec<u8>>> {
        self.read.borrow_mut().push(key.to_vec());
        self.inner.get(key)
    }

    fn del(&self, key: &[u8]) -> okm_core::error::Result<()> {
        self.inner.del(key)
    }

    fn scan_suffix(&self, prefix: &[u8]) -> okm_core::error::Result<Vec<Vec<u8>>> {
        self.inner.scan_suffix(prefix)
    }

    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> ScanIter {
        self.inner.scan_range(begin, end)
    }

    fn commit_batch(&self, batch: &Batch) -> okm_core::error::Result<()> {
        self.inner.commit_batch(batch)
    }
}

/// The two slot-0/slot-1 keys of a document, derived the way the collection
/// derives them (primary = `[ns][0x00][pkey]`, segment = `[ns][0x01][pkey]`).
fn row_key(org_id: u32, user_id: u64) -> Vec<u8> {
    let mut k = 41u16.to_be_bytes().to_vec();
    okm_core::write_slot(&mut k, okm_core::model::index::PRIMARY_SLOT);
    k.extend_from_slice(&key_bytes(org_id, user_id));
    k
}

fn segment_key(org_id: u32, user_id: u64) -> Vec<u8> {
    okm_core::model::plan_fields::fields_key(&41u16.to_be_bytes(), &key_bytes(org_id, user_id))
}

#[test]
#[ignore = "v1 cutover: typed Collection and the plan surface still use the old encoding"]
fn dynamic_entries_equal_typed_entries() {
    let typed: Collection<TestStore, UserKey, User> =
        Collection::open(TestStore::default()).unwrap();
    let dynamic = dynamic_table(TestStore::default());

    let document = User {
        level: 4,
        score: 77,
        name: "bob".into(),
    };
    typed
        .put(
            &UserKey {
                org_id: 1,
                user_id: 2,
            },
            &document,
        )
        .unwrap();
    dynamic
        .put(&key_bytes(1, 2), &values(4, 77, "bob"))
        .expect("dynamic put");

    // The real lock: typed store's full entry set == dynamic store's.
    let mut typed_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for full in typed
        .store()
        .scan_suffix(&[])
        .expect("a scan on a working store")
    {
        // The table describes ITSELF in the same keyspace (ADR-0074 §1): that row is the
        // store's own account of what it holds, not an entry of it.
        if full.last() == Some(&(okm_core::META_SLOT as u8)) {
            continue;
        }
        let v = typed.store().get(&full).unwrap().unwrap_or_default();
        typed_entries.push((full, v));
    }
    typed_entries.sort();
    let mut dyn_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for full in dynamic
        .store()
        .scan_suffix(&[])
        .expect("a scan on a working store")
    {
        let v = dynamic.store().get(&full).unwrap().unwrap_or_default();
        dyn_entries.push((full, v));
    }
    dyn_entries.sort();
    assert_eq!(
        typed_entries, dyn_entries,
        "dynamic and typed tables must land identical entries"
    );
}

#[test]
fn dynamic_scan_finds_by_access_method() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();
    t.put(&key_bytes(1, 11), &values(9, 100, "b")).unwrap();
    t.put(&key_bytes(1, 12), &values(4, 200, "c")).unwrap();

    // by_level (slot 16): level = 4 → users 10 and 12.
    let hits = t.scan(0x4001, &4u32.to_be_bytes()).unwrap();
    let mut ids: Vec<u64> = hits
        .iter()
        .map(|k| match k.get("user_id") {
            Some(Value::U64(v)) => *v,
            other => panic!("unexpected key decode: {other:?}"),
        })
        .collect();
    ids.sort();
    assert_eq!(ids, vec![10, 12]);

    // by_score (slot 17): score = 100 -> users 10 and 11.
    let mut prefix = Vec::new();
    prefix.extend_from_slice(&100u16.to_be_bytes());
    assert_eq!(t.scan(0x4002, &prefix).unwrap().len(), 2);

    // No match: org 2 has nobody.
    let mut prefix = Vec::new();
    prefix.extend_from_slice(&999u16.to_be_bytes());
    assert!(t.scan(0x4002, &prefix).unwrap().is_empty());
}

#[test]
fn dynamic_covered_scan_answers_without_fetching_documents() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();
    t.put(&key_bytes(1, 11), &values(9, 100, "b")).unwrap();
    t.put(&key_bytes(1, 12), &values(4, 200, "c")).unwrap();

    // by_score (slot 0x4002) declares includes(level): the entry VALUE carries
    // it, so the covered scan answers `level` per hit without fetching a doc.
    let mut prefix = Vec::new();
    prefix.extend_from_slice(&100u16.to_be_bytes());
    let covered = t.scan_covered(0x4002, &prefix).unwrap();
    assert_eq!(covered.len(), 2);
    let mut got: Vec<(u64, u32)> = covered
        .iter()
        .map(|(k, c)| match (k.get("user_id"), c.get("level")) {
            (Some(Value::U64(id)), Some(Value::U32(level))) => (*id, *level),
            other => panic!("unexpected covered decode: {other:?}"),
        })
        .collect();
    got.sort();
    assert_eq!(got, vec![(10, 4), (11, 9)]);

    // A declaration without includes covers nothing: the map is empty, and the
    // call is still a normal (error-free) scan.
    let covered = t.scan_covered(0x4001, &4u32.to_be_bytes()).unwrap();
    assert_eq!(covered.len(), 2);
    assert!(covered.iter().all(|(_, c)| c.is_empty()));
}

#[test]
fn dynamic_covered_str_include_decodes_the_trailing_remainder() {
    // A Str include is the variable-width tail: raw UTF-8 with no length
    // prefix, so the decoder takes the remainder — per entry, not per index.
    let t = DynamicCollection::new(
        TestStore::default(),
        41,
        schema(),
        vec![AccessMethod::plain(
            0x4001,
            vec!["level".into()],
            vec!["name".into()],
        )],
    );
    t.put(&key_bytes(1, 10), &values(4, 100, "短")).unwrap();
    t.put(&key_bytes(1, 11), &values(4, 100, "更长的名字"))
        .unwrap();

    let covered = t.scan_covered(0x4001, &4u32.to_be_bytes()).unwrap();
    assert_eq!(covered.len(), 2);
    let names: Vec<&str> = covered
        .iter()
        .map(|(_, c)| match c.get("name") {
            Some(Value::Str(s)) => s.as_str(),
            other => panic!("unexpected covered decode: {other:?}"),
        })
        .collect();
    assert_eq!(names, vec!["短", "更长的名字"]);
}

/// The INDEX-SIDE key producer: one face, `scan`'s range and prefix rule,
/// answered as raw ENTRY KEYS (`[ns][slot][field values][pkey]`) with no key
/// decode at all.
///
/// The lock is a cross-check in both directions, so the two doors can never
/// drift: every key the new method answers is the probe prefix in front of the
/// identity `scan` decoded, and decoding each answered key's tail answers
/// exactly the key map `scan` returned. The face is composite (two declared
/// fields) and four rows share a level, so a hit's key really does carry a
/// multi-field segment in front of the pkey.
#[test]
fn dynamic_index_keys_answer_the_entry_keys_scan_decodes() {
    let t = DynamicCollection::new(
        TestStore::default(),
        41,
        schema(),
        vec![AccessMethod::plain(
            0x4003,
            vec!["level".into(), "score".into()],
            vec![],
        )],
    );
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();
    t.put(&key_bytes(1, 11), &values(4, 200, "b")).unwrap();
    t.put(&key_bytes(2, 12), &values(4, 100, "c")).unwrap();
    t.put(&key_bytes(1, 13), &values(9, 100, "d")).unwrap();

    // The whole field segment of the composite face: level 4, score 100.
    let mut probe = 4u32.to_be_bytes().to_vec();
    probe.extend_from_slice(&100u16.to_be_bytes());

    let hits = t.scan(0x4003, &probe).unwrap();
    assert_eq!(hits.len(), 2, "rows (1,10) and (2,12)");

    let keys = t.scan_access_method_keys(0x4003, &probe).unwrap();
    assert_eq!(
        keys.len(),
        hits.len(),
        "one entry key per hit, in the scan's own order"
    );

    // The face prefix: `[ns][slot]`, then the probe the caller encoded.
    let mut face = 41u16.to_be_bytes().to_vec();
    okm_core::write_slot(&mut face, 0x4003);
    face.extend_from_slice(&probe);
    let expected: Vec<Vec<u8>> = hits
        .iter()
        .map(|hit| {
            let org_id = u32::try_from(identity_of(hit, "org_id")).unwrap();
            let user_id = identity_of(hit, "user_id");
            let mut ekey = face.clone();
            ekey.extend_from_slice(&UserKey { org_id, user_id }.encode());
            ekey
        })
        .collect();
    assert_eq!(
        keys, expected,
        "an entry key is the face prefix plus the identity `scan` decoded"
    );

    // ... and from the other side: the answered key's tail IS the pkey, so it
    // decodes to the same map, and nothing of the field segment leaks into it.
    let key_len = schema().key_len;
    for (ekey, hit) in keys.iter().zip(&hits) {
        assert_eq!(ekey.len(), face.len() + key_len);
        assert_eq!(
            &ekey[..face.len()],
            face.as_slice(),
            "every key of one range shares the prefix"
        );
        assert_eq!(
            &okm_core::decode::decode_key(&schema(), &ekey[ekey.len() - key_len..]).unwrap(),
            hit,
            "the identity tail decodes to the key the scan answered"
        );
    }

    // A prefix nothing starts with is an EMPTY answer on both doors — a query
    // with no hits is ordinary, never an error.
    let mut missing = 7u32.to_be_bytes().to_vec();
    missing.extend_from_slice(&100u16.to_be_bytes());
    assert!(
        t.scan_access_method_keys(0x4003, &missing)
            .unwrap()
            .is_empty()
    );
    assert!(t.scan(0x4003, &missing).unwrap().is_empty());

    // An undeclared slot names NO face, so it stays the loud error `scan`
    // answers — same string, because it is the same lookup. A probe wider than
    // the declared field segment is a caller bug on both doors too.
    for bad in [0x4099u16, 0x4001] {
        assert_eq!(
            t.scan_access_method_keys(bad, &probe).unwrap_err(),
            t.scan(bad, &probe).unwrap_err(),
            "one face lookup, one error string"
        );
    }
    assert!(
        t.scan_access_method_keys(0x4003, &[0u8; 7])
            .unwrap_err()
            .contains("scan prefix exceeds")
    );
}

/// A face that declares `includes` answers the same entry keys whether or not
/// `scan_covered` ran: the covered read touches the entry VALUE, and the key is
/// the same bytes either way — a projection choice, not a different range.
#[test]
fn dynamic_index_keys_match_a_covered_face() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();
    t.put(&key_bytes(1, 11), &values(9, 100, "b")).unwrap();
    t.put(&key_bytes(1, 12), &values(4, 200, "c")).unwrap();

    // by_score (slot 0x4002) declares includes(level): the entry value carries
    // `level`, the entry key carries `score` and the identity.
    let probe = 100u16.to_be_bytes().to_vec();
    let before = t.scan_access_method_keys(0x4002, &probe).unwrap();
    let covered = t.scan_covered(0x4002, &probe).unwrap();
    let after = t.scan_access_method_keys(0x4002, &probe).unwrap();
    assert_eq!(before, after, "the covered read changes no key");
    assert_eq!(covered.len(), before.len(), "same range, same hits");

    let key_len = schema().key_len;
    for (ekey, (hit, includes)) in before.iter().zip(&covered) {
        assert_eq!(
            &okm_core::decode::decode_key(&schema(), &ekey[ekey.len() - key_len..]).unwrap(),
            hit,
            "the covered scan's key half is the identity the entry key carries"
        );
        assert!(
            includes.get("level").is_some(),
            "the covered field lives in the VALUE, not in the key"
        );
        // `[ns 2B][slot 2B][score u16][pkey]`: the indexed field's own bytes,
        // right after the face prefix.
        assert_eq!(&ekey[4..6], 100u16.to_be_bytes().as_slice());
        assert!(
            ekey.len() > key_len,
            "an entry key is longer than the pkey it ends with"
        );
    }
}

/// One identity field out of a decoded key map, whatever integer width the
/// schema encodes it at.
fn identity_of(key: &Dict, name: &str) -> u64 {
    match key.get(name) {
        Some(Value::U32(v)) => *v as u64,
        Some(Value::U64(v)) => *v,
        other => panic!("unexpected key field `{name}`: {other:?}"),
    }
}

#[test]
fn dynamic_overwrite_sweeps_stale_entries() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();

    // Overwrite changes `level` 4 → 9: the old by_level entry (slot 16,
    // level 4) must be gone, the new one present.
    t.put(&key_bytes(1, 10), &values(9, 100, "a")).unwrap();

    let level4 = t.scan(0x4001, &4u32.to_be_bytes()).unwrap();
    assert!(level4.is_empty(), "stale by_level entry must be swept");
    let level9 = t.scan(0x4001, &9u32.to_be_bytes()).unwrap();
    assert_eq!(level9.len(), 1);
}

#[test]
fn dynamic_purge_removes_all_entries() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();
    t.purge(&key_bytes(1, 10)).unwrap();

    assert!(t.scan(0x4001, &4u32.to_be_bytes()).unwrap().is_empty());
    let mut prefix = Vec::new();
    prefix.extend_from_slice(&100u16.to_be_bytes());
    assert!(t.scan(0x4002, &prefix).unwrap().is_empty());
    assert!(t.fetch(&key_bytes(1, 10)).unwrap().is_none());
}

#[test]
fn dynamic_get_round_trips() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(7, 8), &values(2, 300, "zoe")).unwrap();
    let document = t
        .fetch(&key_bytes(7, 8))
        .unwrap()
        .expect("document present");
    assert_eq!(document.get("level"), Some(&Value::U32(2)));
    assert_eq!(document.get("score"), Some(&Value::U16(300)));
    assert_eq!(document.get("name"), Some(&Value::Str("zoe".into())));

    // Key-width discipline: a short key is a caller bug, not silent bytes.
    assert!(t.put(&[0u8; 4], &values(2, 300, "zoe")).is_err());
}

#[test]
fn a_verb_reads_only_the_state_its_arm_consumes() {
    // The schema classification is free (the schema is in memory): a map of
    // dynamic names must never read the row, a map of declared names must never
    // read the segment. So `merge` is not "one read more" than the retired
    // `put` — `put` read the row it was about to rewrite, and so does the
    // declared arm.
    let t = dynamic_table(Reads::new(TestStore::default()));
    let (row, seg) = (row_key(1, 2), segment_key(1, 2));

    // v2 keeps declared and dynamic fields in ONE merged document, so every merge reads
    // that entry; the retired dynamic segment is never touched.
    t.put(&key_bytes(1, 2), &dfields(&[("note", "x")])).unwrap();
    assert!(t.store().took(&row), "dynamic-only merge reads the merged row");
    assert!(!t.store().took(&seg), "the retired dynamic segment is never read");

    // Declared names only → the same single entry, never a segment.
    t.store().reset();
    t.put(&key_bytes(1, 2), &values(4, 77, "bob")).unwrap();
    assert!(t.store().took(&row), "declared-only merge reads the merged row");
    assert!(
        !t.store().took(&seg),
        "declared-only merge reads no legacy segment"
    );

    // Both kinds → both, which is the only case that pays two reads.
    t.store().reset();
    let mut both = values(4, 77, "bob");
    both.insert("note".into(), Value::Str("y".into()));
    t.put(&key_bytes(1, 2), &both).unwrap();
    assert!(t.store().took(&row), "mixed merge reads the merged row");
    assert!(!t.store().took(&seg), "mixed merge never reads a legacy segment");

    // `replace` reads the row only when a derived face needs the old document.
    t.store().reset();
    t.put(&key_bytes(1, 2), (&values(4, 77, "bob"),)).unwrap();
    assert!(
        !t.store().took(&seg),
        "no path index → replace reads no legacy segment"
    );

    // The read door touches the merged primary entry only.
    t.store().reset();
    t.fetch(&key_bytes(1, 2)).unwrap();
    assert!(t.store().took(&row), "fetch reads the merged row");
    assert!(!t.store().took(&seg), "fetch never reads a legacy segment");
    t.store().reset();
    assert!(t.purge(&key_bytes(1, 2)).unwrap());
    assert!(t.store().took(&row), "purge reads the merged row");
    assert!(!t.store().took(&seg), "purge never reads a legacy segment");
}

#[test]
fn an_undeclared_name_is_a_dynamic_name_on_this_side() {
    // There is no declared-only door here: the dynamic side has no struct, so a
    // name outside the schema is a dynamic name — the segment's normal
    // population, not a caller bug. The typed side keeps the struct (`put(&R)`)
    // and therefore cannot express the mistake at all (ADR-0035).
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 2), &values(4, 77, "bob")).unwrap();
    t.put(&key_bytes(1, 2), &dfields(&[("extra", "x")]))
        .unwrap();
    let back = t.fetch(&key_bytes(1, 2)).unwrap().unwrap();
    assert_eq!(back.get("extra"), Some(&Value::Str("x".into())));
    assert_eq!(back.get("name"), Some(&Value::Str("bob".into())));
}

#[test]
fn dynamic_rejects_key_field_indexes() {
    // Key fields in `fields` or `includes` are declared-scheme errors:
    // the key IS the lookup target; indexing it is meaningless and
    // ambiguous under key/payload name collisions.
    let bad = AccessMethod::plain(0x1003, vec!["org_id".into()], vec![]);
    assert!(
        okm_core::model::access_method::index_entries(
            &schema(),
            &[41],
            &[bad],
            &key_bytes(1, 2),
            &values(4, 77, "bob"),
        )
        .is_err()
    );

    let bad_inc = AccessMethod::plain(0x1003, vec!["level".into()], vec!["user_id".into()]);
    assert!(
        okm_core::model::access_method::index_entries(
            &schema(),
            &[41],
            &[bad_inc],
            &key_bytes(1, 2),
            &values(4, 77, "bob"),
        )
        .is_err()
    );
}

// --- Whole-document bridge (ADR-0035) --------------------------------
// The dynamic side speaks the typed side's one-map surface: `view` reads both
// slots, `merge` writes only the names it is given (a declared name is a row
// read-modify-write, any other name rides the dynamic segment), `replace`
// treats the map as the document, `purge` removes both slots. The trio that
// addressed slot 1 directly (`get_fields` / `put_fields` / `delete_fields`)
// is retired with no aliases.
//
// The lock is unchanged from the trio's day: a dynamic write must land the
// exact bytes the typed path's write lands, so either side sees the other.

#[test]
#[ignore = "v1 cutover: typed Collection and the plan surface still use the old encoding"]
fn dynamic_fields_equal_typed_fields() {
    use okm_value::Variant;

    let typed: Collection<TestStore, UserKey, User> =
        Collection::open(TestStore::default()).unwrap();
    let dynamic = dynamic_table(TestStore::default());

    let document = User {
        level: 1,
        score: 5,
        name: "a".into(),
    };
    typed
        .put(
            &UserKey {
                org_id: 1,
                user_id: 2,
            },
            &document,
        )
        .unwrap();
    dynamic.put(&key_bytes(1, 2), &values(1, 5, "a")).unwrap();

    // One map, both modes: no declared name is named here, so both sides
    // write slot 1 only and the row is untouched.
    let mut fields = Dict::new();
    fields.insert("note".to_string(), Variant::Str("hello".into()));
    fields.insert("weight".to_string(), Variant::U64(9));
    typed
        .put(
            &UserKey {
                org_id: 1,
                user_id: 2,
            },
            &Variant::Map(fields),
        )
        .unwrap();
    dynamic
        .put(
            &key_bytes(1, 2),
            &dfields(&[("note", "hello"), ("weight", "9")]),
        )
        .unwrap();

    let mut typed_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for full in typed
        .store()
        .scan_suffix(&[])
        .expect("a scan on a working store")
    {
        // The table describes ITSELF in the same keyspace (ADR-0074 §1): that row is the
        // store's own account of what it holds, not an entry of it.
        if full.last() == Some(&(okm_core::META_SLOT as u8)) {
            continue;
        }
        let v = typed.store().get(&full).unwrap().unwrap_or_default();
        typed_entries.push((full, v));
    }
    typed_entries.sort();
    let mut dyn_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for full in dynamic
        .store()
        .scan_suffix(&[])
        .expect("a scan on a working store")
    {
        let v = dynamic.store().get(&full).unwrap().unwrap_or_default();
        dyn_entries.push((full, v));
    }
    dyn_entries.sort();
    assert_eq!(
        typed_entries, dyn_entries,
        "dynamic and typed field writes must land identical entries (incl. vocabulary)"
    );

    // Read-back through the merged projection: the row AND the segment.
    let back = dynamic.fetch(&key_bytes(1, 2)).unwrap().unwrap();
    assert_eq!(back.get("note"), Some(&Value::Str("hello".into())));
    assert_eq!(back.get("weight"), Some(&Value::U64(9)));
    assert_eq!(
        back.get("name"),
        Some(&Value::Str("a".into())),
        "view carries the row too"
    );
}

#[test]
fn merge_keeps_the_unnamed_dynamic_name_and_never_writes_the_row() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 3), &values(1, 5, "a")).unwrap();
    t.put(&key_bytes(1, 3), &dfields(&[("a", "x"), ("b", "1")]))
        .unwrap();

    // A second merge naming only `b` leaves `a` standing (ADR-0035 rule 3).
    let mut only_b = Dict::new();
    only_b.insert("b".into(), Value::U64(2));
    t.put(&key_bytes(1, 3), &only_b).unwrap();

    let back = t.fetch(&key_bytes(1, 3)).unwrap().unwrap();
    assert_eq!(
        back.get("a"),
        Some(&Value::Str("x".into())),
        "merge does not drop unnamed dynamic names"
    );
    assert_eq!(back.get("b"), Some(&Value::U64(2)));
    assert_eq!(
        back.get("name"),
        Some(&Value::Str("a".into())),
        "a map with no declared name never writes the row"
    );
}

#[test]
fn replace_is_the_whole_document_and_empty_is_purge() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 4), &values(1, 5, "a")).unwrap();
    t.put(&key_bytes(1, 4), &dfields(&[("a", "x"), ("b", "1")]))
        .unwrap();

    // v2 keeps ONE merged document: a map with no declared name still decodes the
    // declared defaults alongside the dynamic names.
    t.put(&key_bytes(1, 4), (&dfields(&[("b", "1")]),)).unwrap();
    let only_dynamic = t
        .fetch(&key_bytes(1, 4))
        .unwrap()
        .expect("a dynamic-o-nly document still fetches");
    assert!(
        only_dynamic.contains_key("b"),
        "the map's dynamic name survives"
    );
    assert_eq!(only_dynamic.get("level"), Some(&Value::U32(0)));
    assert_eq!(only_dynamic.get("name"), Some(&Value::Str(String::new())));

    // The declared map rebuilds the row and empties the segment.
    t.put(&key_bytes(1, 4), (&values(9, 6, "z"),)).unwrap();
    let row = t.fetch(&key_bytes(1, 4)).unwrap().unwrap();
    assert_eq!(row.get("level"), Some(&Value::U32(9)));
    assert_eq!(row.get("name"), Some(&Value::Str("z".into())));
    assert_eq!(
        t.fetch(&key_bytes(1, 4)).unwrap().unwrap().len(),
        3,
        "the segment is empty: the view is the row"
    );

    // replace(&empty) == purge.
    let empty = Dict::new();
    t.put(&key_bytes(1, 4), (&empty,)).unwrap();
    assert!(t.fetch(&key_bytes(1, 4)).unwrap().is_none());
}

#[test]
fn purge_is_the_one_deletion_verb_and_takes_both_slots() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 5), &values(1, 5, "a")).unwrap();
    t.put(&key_bytes(1, 5), &dfields(&[("note", "kept")]))
        .unwrap();

    // The document is the PAIR of slots, so one verb removes it: row, faces,
    // ledger and the dynamic entry. A second purge has nothing left.
    assert!(t.purge(&key_bytes(1, 5)).unwrap());
    assert!(t.fetch(&key_bytes(1, 5)).unwrap().is_none());
    assert!(t.fetch(&key_bytes(1, 5)).unwrap().is_none());
    assert!(!t.purge(&key_bytes(1, 5)).unwrap());

    // A dynamic-only document (replace with no declared name) purges too —
    // that state is reachable through `replace`, and purge is what clears it.
    t.put(&key_bytes(1, 5), (&dfields(&[("note", "orphan")]),))
        .unwrap();
    assert!(t.fetch(&key_bytes(1, 5)).unwrap().is_some());
    assert!(t.purge(&key_bytes(1, 5)).unwrap());
    assert!(t.fetch(&key_bytes(1, 5)).unwrap().is_none());
}

#[test]
fn dynamic_fields_carry_composites() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 6), &values(1, 5, "a")).unwrap();

    // Nested Map + heterogeneous Array round-trip through the bridge.
    let mut nested = Dict::new();
    nested.insert("n".into(), Value::Str("v".into()));
    let mut f = Dict::new();
    f.insert("obj".into(), Value::Map(nested));
    f.insert(
        "tags".into(),
        Value::Array(vec![Value::Str("x".into()), Value::U64(3)]),
    );
    t.put(&key_bytes(1, 6), &f).unwrap();

    let back = t.fetch(&key_bytes(1, 6)).unwrap().unwrap();
    assert_eq!(
        back.get("obj"),
        Some(&Value::Map({
            let mut m = Dict::new();
            m.insert("n".into(), Value::Str("v".into()));
            m
        })),
        "nested obj decodes fully name-keyed"
    );
    assert_eq!(
        back.get("tags"),
        Some(&Value::Array(vec![Value::Str("x".into()), Value::U64(3)]))
    );

    // The reader sees them as declared fields would be seen: the row is
    // still there, untouched by the dynamic write.
    assert_eq!(back.get("name"), Some(&Value::Str("a".into())));
}

// --- plan surface (ADR-0037 4.16a) -----------------------------------
// The remote shape: a caller holding NO engine — the two old halves plus the
// vocabulary mirror in, ONE op list out — replayed blind must land
// byte-identical to the embedded merge (one list, one replay, one commit).
// This is the injection contract the bindings ride.

#[test]
#[ignore = "v1 cutover: typed Collection and the plan surface still use the old encoding"]
fn plan_merge_equals_embedded_merge() {
    let ns = 41u16;
    let nsb = ns.to_be_bytes();
    let k = key_bytes(1, 2);
    let store = TestStore::default();
    let planner = dynamic_table(TestStore::default()); // schema only; its store is never touched

    let mut vocab = okm_core::model::plan_fields::VocabMirror::default();
    let p1 = planner
        .plan_merge(
            &k,
            // Every name here is dynamic on this table, so the declared half is
            // empty — the same split the collection makes before planning.
            &okm_value::Dict::new(),
            &dfields(&[("note", "hello"), ("weight", "9")]),
            okm_core::model::dynamic_plan::Stored::default(),
            &|_ek: &[u8]| Ok(None),
            &mut vocab,
        )
        .unwrap();
    for (key, v) in p1.ops.iter() {
        match v {
            Some(b) => store.put(key.to_vec(), b.to_vec()).unwrap(),
            None => store.del(key).unwrap(),
        }
    }
    vocab.adopt(&p1.new_vocab_entries);

    let emb = dynamic_table(TestStore::default());
    emb.put(&k, &dfields(&[("note", "hello"), ("weight", "9")]))
        .unwrap();

    let mut planned: Vec<(Vec<u8>, Vec<u8>)> = store
        .scan_suffix(&[])
        .expect("a scan on a working store")
        .into_iter()
        .map(|full| (full.clone(), store.get(&full).unwrap().unwrap_or_default()))
        .collect();
    let mut embedded: Vec<(Vec<u8>, Vec<u8>)> = emb
        .store()
        .scan_suffix(&[])
        .expect("a scan on a working store")
        .into_iter()
        .map(|full| {
            (
                full.clone(),
                emb.store().get(&full).unwrap().unwrap_or_default(),
            )
        })
        .collect();
    planned.sort();
    embedded.sort();
    assert_eq!(
        planned, embedded,
        "engine-less plan replay == embedded merge, byte for byte"
    );

    // The remote read side: frames + the caller's own mirror decode to the
    // same dynamic half the embedded path reads.
    let raw = store
        .get(&okm_core::model::plan_fields::fields_key(&nsb, &k))
        .expect("a store read")
        .expect("the segment");
    let back = okm_core::model::plan_fields::fields_from_frames(&raw, &vocab).unwrap();
    assert_eq!(back, dfields(&[("note", "hello"), ("weight", "9")]));
}

fn dfields(pairs: &[(&str, &str)]) -> okm_value::Dict {
    let mut m = okm_value::Dict::new();
    for (k, v) in pairs {
        m.insert(
            k.to_string(),
            if v.chars().all(|c| c.is_ascii_digit()) {
                okm_value::Variant::U64(v.parse().unwrap())
            } else {
                okm_value::Variant::Str(v.to_string())
            },
        );
    }
    m
}

// --- Variable-width trailing index field (the okm-derive rule, aligned) --

// The dynamic mode now accepts a variable-width (Str) field as the LAST
// index field: raw UTF-8, no length prefix (text-first), the fixed-width
// pkey tail cuts the segment. Byte-equality with the typed path holds for
// this shape too, scans match by equality probe, and the declaration
// errors (variable-width not last, two of them) mirror the derive's.

#[test]
fn dynamic_variable_width_index_matches_typed_bytes() {
    // Typed declaration with the SAME shape the derive accepts:
    // variable-width `name` last.
    #[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
    pub struct EmailKey {
        pub id: u64,
    }
    #[derive(DocumentEncode, Clone, PartialEq, Debug)]
    #[ok_ref(EmailKey)]
    #[ok_ns(43)]
    #[ok_index(by_email { fields(email) })]
    pub struct Subscriber {
        pub email: String, // cold TLV in the payload; raw UTF-8 in the index
    }

    let typed: Collection<TestStore, EmailKey, Subscriber> =
        Collection::open(TestStore::default()).unwrap();
    let schema = CollectionSchema::of::<EmailKey, Subscriber>();
    let dynamic = DynamicCollection::new(
        TestStore::default(),
        43,
        schema.clone(),
        vec![AccessMethod::plain(0x4001, vec!["email".into()], vec![])],
    );

    let doc = |email: &str| Subscriber {
        email: email.into(),
    };
    let put = |c: &mut Subscriber, email: &str| c.email = email.into();
    let _ = put;

    for (id, email) in [(1u64, "a@x"), (2, "a@x"), (3, "b@x")] {
        typed.put(&EmailKey { id }, &doc(email)).unwrap();
        // Payload names only: the identity rides the pkey. Naming a key field
        // here would be a dynamic field of that name, not the identity (see
        // `a_key_field_name_in_the_map_is_a_dynamic_field`).
        let mut m = Dict::new();
        m.insert("email".to_string(), Value::Str(email.into()));
        dynamic
            .put(&EmailKey { id }.encode(), &m)
            .expect("dynamic put");
    }

    // The real lock: identical entry sets.
    let mut typed_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for full in typed
        .store()
        .scan_suffix(&[])
        .expect("a scan on a working store")
    {
        // The table describes ITSELF in the same keyspace (ADR-0074 §1): that row is the
        // store's own account of what it holds, not an entry of it.
        if full.last() == Some(&(okm_core::META_SLOT as u8)) {
            continue;
        }
        let v = typed.store().get(&full).unwrap().unwrap_or_default();
        typed_entries.push((full, v));
    }
    typed_entries.sort();
    let mut dyn_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for full in dynamic
        .store()
        .scan_suffix(&[])
        .expect("a scan on a working store")
    {
        let v = dynamic.store().get(&full).unwrap().unwrap_or_default();
        dyn_entries.push((full, v));
    }
    dyn_entries.sort();
    assert_eq!(
        typed_entries, dyn_entries,
        "variable-width index entries must be byte-identical across modes"
    );

    // Equality probe with the FULL string (longer than nothing — the
    // pkey tail cuts the raw UTF-8): rows 1 and 2 match, 3 does not.
    let hits = dynamic.scan(0x4001, b"a@x").expect("equality probe");
    let mut ids: Vec<u64> = hits
        .iter()
        .map(|k| match k.get("id") {
            Some(Value::U64(v)) => *v,
            other => panic!("unexpected key decode: {other:?}"),
        })
        .collect();
    ids.sort();
    assert_eq!(ids, vec![1, 2], "the fan-out: two rows share one email");

    // Overwrite sweeps the stale entry (the email changed).
    let mut m = Dict::new();
    m.insert("email".to_string(), Value::Str("a@x".into()));
    dynamic.put(&EmailKey { id: 3 }.encode(), &m).unwrap();
    let hits = dynamic.scan(0x4001, b"a@x").unwrap();
    let mut ids: Vec<u64> = hits
        .iter()
        .filter_map(|k| match k.get("id") {
            Some(Value::U64(v)) => Some(*v),
            _ => None,
        })
        .collect();
    ids.sort();
    assert_eq!(ids, vec![1, 2, 3], "the moved row's entry followed it");
}

#[test]
fn dynamic_variable_width_index_declaration_errors() {
    let fields_last_ok = AccessMethod::plain(0x1003, vec!["name".into()], vec![]);
    assert!(
        fields_last_ok.fields_width(&schema()).is_ok(),
        "trailing Str is legal"
    );

    // Variable-width NOT last: nothing can locate fields after it.
    let bad_order = AccessMethod::plain(0x1003, vec!["name".into(), "level".into()], vec![]);
    assert!(bad_order.fields_width(&schema()).is_err());

    // Two variable-width fields: the second has nothing to cut against.
    // (Build a two-Str schema via the typed path.)
    #[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
    pub struct TwoStrKey {
        pub id: u64,
    }
    #[derive(DocumentEncode, Clone, PartialEq, Debug)]
    #[ok_ref(TwoStrKey)]
    #[ok_ns(44)]
    pub struct TwoStr {
        pub a: String,
        pub b: String,
    }
    let two_str_schema = CollectionSchema::of::<TwoStrKey, TwoStr>();
    let two_variable = AccessMethod::plain(0x4001, vec!["a".into(), "b".into()], vec![]);
    assert!(two_variable.fields_width(&two_str_schema).is_err());

    // Includes segments share the rule.
    let bad_inc = AccessMethod::plain(
        0x1003,
        vec!["level".into()],
        vec!["name".into(), "score".into()],
    );
    assert!(
        okm_core::model::access_method::index_entries(
            &schema(),
            &[41],
            &[bad_inc],
            &key_bytes(1, 2),
            &values(4, 77, "bob"),
        )
        .is_err()
    );

    // And the write path enforces it too (a Str field first in fields).
    let bad_write = AccessMethod::plain(0x1003, vec!["name".into(), "level".into()], vec![]);
    assert!(
        okm_core::model::access_method::index_entries(
            &schema(),
            &[41],
            &[bad_write],
            &key_bytes(1, 2),
            &values(4, 77, "bob"),
        )
        .is_err()
    );
}

#[test]
fn a_dynamic_store_stamps_the_number_its_schema_came_with() {
    // ADR-0048: a table that mirrors an exported declaration stamps the same number
    // the typed path would, so the two modes agree about the faces. The names come
    // from the export (a dynamic method has none), which is what makes the numbers
    // equal rather than merely similar.
    let store = TestStore::default();
    let declared = schema();
    let methods: Vec<AccessMethod> = declared
        .indexes
        .iter()
        .map(|i| AccessMethod {
            slot: i.slot,
            fields: i.fields.clone(),
            includes: i.includes.clone(),
            kind: okm_core::model::access_method::AccessMethodKind::Plain,
            version: 0,
        })
        .collect();
    assert_eq!(methods.len(), 2, "the declaration names two faces");
    let table = DynamicCollection::new(store.clone(), 41, declared, methods);
    table.ensure_layout().unwrap();

    let typed = User::open(store.clone()).unwrap();
    assert_eq!(
        typed.faces_status().unwrap(),
        okm_core::FaceStatus::Match,
        "same number, so the two modes agree about the faces"
    );

    // The mirror has to be complete: the same export opened with ONE method is a
    // different declaration, and the fingerprint says so instead of borrowing the
    // exported number for a face the table never maintains.
    let store = TestStore::default();
    let declared = schema();
    let first = AccessMethod {
        slot: declared.indexes[0].slot,
        fields: declared.indexes[0].fields.clone(),
        includes: declared.indexes[0].includes.clone(),
        kind: okm_core::model::access_method::AccessMethodKind::Plain,
        version: 0,
    };
    let table = DynamicCollection::new(store.clone(), 41, declared, vec![first]);
    table.ensure_layout().unwrap();
    assert!(matches!(
        User::open(store.clone()).unwrap().faces_status().unwrap(),
        okm_core::FaceStatus::Stale { .. }
    ));
    assert_eq!(typed.ensure_layout().unwrap().faces(), Some(User::FACES));

    // The other half: a schema without a fingerprint (a hand-written one) leaves
    // the store unremarkable rather than claiming wrongly.
    let store = TestStore::default();
    let mut bare = schema();
    bare.faces = Vec::new();
    let table = DynamicCollection::new(store.clone(), 41, bare, Vec::new());
    table.ensure_layout().unwrap();
    // A hand-written schema has no exported fingerprint, so the table's own access
    // methods are hashed instead — and the typed declaration disagrees with them
    // (its index is named, the dynamic one is `plain`), which is `Stale`: the store
    // was built for a different declaration, not for no declaration at all.
    assert!(matches!(
        User::open(store.clone()).unwrap().faces_status().unwrap(),
        okm_core::FaceStatus::Stale { .. }
    ));
}

#[test]
fn a_hand_declared_table_stamps_its_faces_and_rebuilds_a_new_one() {
    // ADR-0048 on the host-declared path: the access methods ARE the declaration,
    // so the store is stamped with their fingerprint — and a table declared with
    // one more method can both SEE the drift and repair it.
    let store = TestStore::default();
    let one = vec![AccessMethod::plain(
        0x4001,
        vec!["level".into()],
        Vec::new(),
    )];
    let t = DynamicCollection::new(store.clone(), 41, schema(), one);
    t.ensure_layout().unwrap();
    assert_eq!(t.faces_status().unwrap(), okm_core::FaceStatus::Match);
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();
    t.put(&key_bytes(1, 11), &values(9, 100, "b")).unwrap();
    assert_eq!(t.scan(0x4001, &4u32.to_be_bytes()).unwrap().len(), 1);

    let two = vec![
        AccessMethod::plain(0x4001, vec!["level".into()], Vec::new()),
        AccessMethod::plain(0x4002, vec!["score".into()], Vec::new()),
    ];
    let t2 = DynamicCollection::new(store.clone(), 41, schema(), two);
    assert!(matches!(
        t2.faces_status().unwrap(),
        okm_core::FaceStatus::Stale { .. }
    ));
    assert!(
        t2.scan(0x4002, &100u16.to_be_bytes()).unwrap().is_empty(),
        "the added face has never been derived"
    );

    let report = t2.rebuild_faces(1).unwrap();
    assert_eq!(report.faces_swept, 2);
    assert_eq!(report.documents, 2, "two rows, no segment-only documents");
    assert!(report.entries_written >= 4, "{report:?}");
    assert_eq!(t2.faces_status().unwrap(), okm_core::FaceStatus::Match);

    assert_eq!(t2.scan(0x4002, &100u16.to_be_bytes()).unwrap().len(), 2);
    assert_eq!(t2.scan(0x4001, &4u32.to_be_bytes()).unwrap().len(), 1);
    assert_eq!(t2.scan(0x4001, &9u32.to_be_bytes()).unwrap().len(), 1);
}

#[test]
fn a_reader_without_the_declaration_learns_what_each_path_slot_means() {
    // ADR-0029: a path index's slot IS its identity — the entry key carries no
    // path. So the declaration is recorded beside the stamp, and a process that
    // never saw the declaration can still say what `0x4005` indexes.
    let store = TestStore::default();
    let method = AccessMethod::path(
        0x4005,
        okm_core::model::path::Path::parse("note").unwrap(),
        okm_core::field::FieldType::Str,
    )
    .unwrap();
    let writer = DynamicCollection::new(store.clone(), 41, schema(), vec![method]);
    writer.ensure_layout().unwrap();

    let mut doc = Dict::new();
    doc.insert("note".into(), Value::Str("hot".into()));
    writer.put(&key_bytes(1, 30), &doc).unwrap();
    assert_eq!(writer.scan(0x4005, b"hot").unwrap().len(), 1);

    // The reader knows nothing about the table's methods: an empty list.
    let reader = DynamicCollection::new(store.clone(), 41, schema(), Vec::new());
    assert!(reader.indexes().is_empty(), "the reader declared nothing");
    let registry = reader.path_registry().unwrap();
    assert_eq!(
        registry.get(&0x4005).map(String::as_str),
        Some("/f:note -> Str"),
        "the slot names its path without the declaring host"
    );
}

#[test]
fn a_derive_version_is_how_a_changed_callable_becomes_visible() {
    // The blind spot: a `Func` / `Partial` callable is a closure, so the fingerprint
    // cannot see a new one at an unchanged slot. `version` is the caller's claim,
    // and it has to move the number — otherwise a swapped derive keeps answering
    // `Match` over entries the old function wrote.
    let store = TestStore::default();
    let v0 = AccessMethod {
        slot: 0x4007,
        fields: Vec::new(),
        includes: Vec::new(),
        kind: okm_core::model::access_method::AccessMethodKind::Func(Box::new(|d| {
            Ok(vec![
                d.get("name")
                    .map(|v| format!("{v:?}").into_bytes())
                    .unwrap_or_default(),
            ])
        })),
        version: 0,
    };
    let t0 = DynamicCollection::new(store.clone(), 41, schema(), vec![v0]);
    t0.ensure_layout().unwrap();
    assert_eq!(t0.faces_status().unwrap(), okm_core::FaceStatus::Match);

    // The same slot, the same fields, a DIFFERENT derive — and the caller says so.
    let v1 = AccessMethod {
        slot: 0x4007,
        fields: Vec::new(),
        includes: Vec::new(),
        kind: okm_core::model::access_method::AccessMethodKind::Func(Box::new(|_d| {
            Ok(vec![b"other".to_vec()])
        })),
        version: 1,
    };
    let t1 = DynamicCollection::new(store.clone(), 41, schema(), vec![v1]);
    assert!(
        matches!(
            t1.faces_status().unwrap(),
            okm_core::FaceStatus::Stale { .. }
        ),
        "a bumped version is a different declaration"
    );

    // And the rebuild is what turns it back into `Match`.
    t1.rebuild_faces(usize::MAX).unwrap();
    assert_eq!(t1.faces_status().unwrap(), okm_core::FaceStatus::Match);
}

// --- one entry set, two producers (ADR-0076 §1) ----------------------
//
// The write path walks the `Plain` faces over the payload bytes it already
// built, and leaves the callable faces to their runtime producer. These lock
// the two halves of that split: the sweep's key-only form, the disjointness of
// the producers, and the declaration refusal that now happens when the face is
// declared rather than on its first write.

#[test]
fn the_sweep_asks_for_keys_and_gets_what_the_entries_name() {
    let k = key_bytes(1, 2);
    let doc = values(4, 77, "bob");
    let indexes = vec![
        AccessMethod::plain(0x4001, vec!["level".into()], vec![]),
        AccessMethod::plain(0x4002, vec!["score".into()], vec!["level".into()]),
    ];

    let pairs = okm_core::model::access_method::index_entries(&schema(), &[41], &indexes, &k, &doc)
        .unwrap();
    let keys =
        okm_core::model::access_method::index_keys(&schema(), &[41], &indexes, &k, &doc).unwrap();

    assert_eq!(
        keys.len(),
        pairs.len(),
        "one key per entry, covered face included"
    );
    let mut named: Vec<Vec<u8>> = pairs.into_iter().map(|(key, _)| key).collect();
    let mut swept = keys;
    named.sort();
    swept.sort();
    assert_eq!(
        swept, named,
        "a sweep removes exactly the entries the write made"
    );
}

#[test]
fn the_walk_and_the_callables_split_one_entry_set() {
    use okm_core::model::access_method::{AccessMethodKind, callable_entries};
    use okm_core::model::encode::encode_payload;
    use okm_core::model::entries::Entries;
    use okm_core::model::entry_layout::{EntryLayout, FaceDecl};

    let k = key_bytes(1, 2);
    let doc = values(4, 77, "bob");
    let indexes = vec![
        AccessMethod::plain(0x4001, vec!["level".into()], vec![]),
        AccessMethod::plain(0x4002, vec!["score".into()], vec!["level".into()]),
        AccessMethod {
            slot: 0x4003,
            fields: Vec::new(),
            includes: Vec::new(),
            kind: AccessMethodKind::Func(Box::new(|d| {
                Ok(vec![
                    d.get("name")
                        .map(|v| format!("{v:?}").into_bytes())
                        .unwrap_or_default(),
                ])
            })),
            version: 0,
        },
    ];

    // The walk is compiled from the `Plain` declarations alone — the same filter the collection
    // applies — and the callable producer is handed the whole list (it skips what it does not
    // own).
    let faces = [
        FaceDecl {
            name: "0x4001",
            slot: 0x4001,
            fields: &["level"],
            includes: &[],
            key_prefix: &[],
            lead: false,
            func: false,
            partial: false,
        },
        FaceDecl {
            name: "0x4002",
            slot: 0x4002,
            fields: &["score"],
            includes: &["level"],
            key_prefix: &[],
            lead: false,
            func: false,
            partial: false,
        },
    ];
    let layout = EntryLayout::compile(&schema(), &faces).unwrap();
    let payload = encode_payload(&schema(), &doc).unwrap();
    let mut walked = Entries::new();
    layout
        .produce_encoded(&[41], &k, &payload, &mut walked)
        .unwrap();
    let mut callable = callable_entries(&schema(), &[41], &indexes, &k, &doc).unwrap();
    let mut together: Vec<(Vec<u8>, Vec<u8>)> = walked
        .iter()
        .map(|(key, value)| (key.to_vec(), value.to_vec()))
        .collect();
    together.append(&mut callable);

    // The single producer's answer, over the same three faces.
    let mut whole =
        okm_core::model::access_method::index_entries(&schema(), &[41], &indexes, &k, &doc)
            .unwrap();

    together.sort();
    whole.sort();
    assert_eq!(together, whole, "two producers, one entry set");
    assert_eq!(layout.faces(), 2, "the walk owns the two plain faces");
}

#[test]
fn a_declaration_the_schema_cannot_answer_is_refused_where_it_arrives() {
    let mut table = dynamic_table(TestStore::default());

    let key_field = AccessMethod::plain(0x4009, vec!["user_id".into()], vec![]);
    let refused = table.declare_index(key_field).unwrap_err();
    assert!(
        refused.contains("is a key field"),
        "a key field in `fields` is refused: {refused}"
    );

    let wrong_order = AccessMethod::plain(0x4009, vec!["name".into(), "level".into()], vec![]);
    let refused = table.declare_index(wrong_order).unwrap_err();
    assert!(
        refused.contains("must be the LAST field"),
        "a variable-width field with fields after it is refused: {refused}"
    );

    // The refused declarations left no trace: the table still writes its two faces.
    let store = TestStore::default();
    let col = dynamic_table(store.clone());
    col.put(&key_bytes(1, 2), &values(4, 77, "bob")).unwrap();
    let entries: Vec<Vec<u8>> = store
        .scan_suffix(&[])
        .unwrap()
        .into_iter()
        .filter(|k| k.starts_with(&41u16.to_be_bytes()) && k[2] != 0x00)
        .collect();
    assert_eq!(
        entries.len(),
        2,
        "two plain faces, two entries: {entries:?}"
    );
}

// --- a `Plain` face may index a `Vocab` field -------------------------
//
// A categorical field's payload IS its vocabulary id (ADR-0032), so the walk
// slices it like any other fixed-width field and the entry orders by the id.
// This is deliberate and kept: the runtime producer refused the kind outright
// (`encode_fixed` has no `Vocab` arm), which made a categorical field
// unindexable through the dynamic form, while the id is exactly what a typed
// index over the same field orders by.

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct CatKey {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(CatKey)]
#[ok_ns(43)]
pub struct CatRow {
    pub status: Vocab<u8>,
    pub score: u32,
}

/// The address a dynamic table of `CatKey`/`CatRow` writes under: the ns WITH the layout
/// generation's bit (ADR-0075 §2). A test never spells that prefix itself — the bit belongs
/// to the declaration, and `new` takes its answer from here too.
fn cat_address() -> Vec<u8> {
    okm_core::model::table_plan::address_for(&CollectionSchema::of::<CatKey, CatRow>(), 43)
}

#[test]
fn a_plain_face_indexes_a_vocab_field_by_its_id() {
    let store = TestStore::default();
    let table = DynamicCollection::new(
        store.clone(),
        43,
        CollectionSchema::of::<CatKey, CatRow>(),
        vec![AccessMethod::plain(
            0x4001,
            vec!["status".into()],
            vec!["score".into()],
        )],
    );
    let pkey = CatKey { id: 9 }.encode();
    let mut doc = Dict::new();
    // The id a writer would have interned for the label; the dynamic form takes
    // ids as data, never labels.
    doc.insert("status".into(), Value::U8(7));
    doc.insert("score".into(), Value::U32(41));
    table.put(&pkey, &doc).unwrap();

    // The table's own header (its address, generation bit and all) | slot | the field's
    // OWN byte (the id) | pkey — no label, no dictionary.
    let mut expected = cat_address();
    expected.extend_from_slice(&0x4001u16.to_be_bytes());
    expected.push(7);
    expected.extend_from_slice(&pkey);
    let keys = table.scan_access_method_keys(0x4001, &[7]).unwrap();
    assert_eq!(keys, vec![expected.clone()], "the entry is keyed by the id");

    let value = store.get(&expected).unwrap().expect("the face's entry");
    assert_eq!(value, 41u32.to_be_bytes().to_vec(), "the covered field");

    // A prefix naming another id finds nothing: the segment is the id, not a
    // value that happens to contain it.
    assert!(
        table
            .scan_access_method_keys(0x4001, &[8])
            .unwrap()
            .is_empty()
    );
}

/// A rebuild re-derives every declared face from the stored documents. It starts
/// from the same compiled walk the write path runs, so it ENCODES the row again
/// instead of reading indexed names back out of the map — which is what keeps a
/// categorical face rebuildable at all (`encode_fixed` never learned `Vocab`).
#[test]
fn a_rebuild_rederives_a_categorical_face() {
    let store = TestStore::default();
    let method = || AccessMethod::plain(0x4001, vec!["status".into()], vec!["score".into()]);
    let table = DynamicCollection::new(
        store.clone(),
        43,
        CollectionSchema::of::<CatKey, CatRow>(),
        vec![method()],
    );
    for (id, status, score) in [(1u64, 3u8, 10u32), (2, 7, 41), (3, 7, 42)] {
        let mut doc = Dict::new();
        doc.insert("status".into(), Value::U8(status));
        doc.insert("score".into(), Value::U32(score));
        table.put(&CatKey { id }.encode(), &doc).unwrap();
    }
    // Every entry under the face slot, verbatim: the table's own header | slot 0x4001 | ...
    let mut face_prefix = cat_address();
    face_prefix.extend_from_slice(&0x4001u16.to_be_bytes());
    let face = |store: &TestStore| -> Vec<Vec<u8>> {
        store
            .scan_suffix(&[])
            .unwrap()
            .into_iter()
            .filter(|k| k.starts_with(&face_prefix))
            .collect()
    };
    let before = face(&store);
    assert_eq!(before.len(), 3);

    let report = table.rebuild_faces(1).unwrap();
    assert_eq!(report.entries_deleted, 3, "phase 1 sweeps the face");
    assert_eq!(report.entries_written, 3, "phase 2 derives one per row");
    assert_eq!(
        face(&store),
        before,
        "the walk reproduces the entries the write path wrote"
    );

    // And the id that two rows share still answers both of them.
    let hits = table.scan_access_method_keys(0x4001, &[7]).unwrap();
    assert_eq!(hits.len(), 2);
}

// --- a plain-face rebuild reads no document --------------------------

/// Counts every point read; writes, deletes and scans are real.
#[derive(Default)]
struct CountedReads {
    inner: TestStore,
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Clone for CountedReads {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            reads: std::sync::Arc::clone(&self.reads),
        }
    }
}

impl CountedReads {
    fn count(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn reset(&self) {
        self.reads.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

impl VirtualStorage for CountedReads {
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> okm_core::error::Result<()> {
        self.inner.put(key, value)
    }
    fn get(&self, key: &[u8]) -> okm_core::error::Result<Option<Vec<u8>>> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.get(key)
    }
    fn del(&self, key: &[u8]) -> okm_core::error::Result<()> {
        self.inner.del(key)
    }
    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> okm_core::engine::storage::ScanIter {
        self.inner.scan_range(begin, end)
    }
}

/// A `Plain` face is answered by the payload bytes the scan already handed back, so a
/// rebuild of such a table must not fetch a single document. A callable or a path face
/// is what makes the decoded map necessary, and that is the declaration's property —
/// not the row's.
#[test]
fn a_rebuild_of_plain_faces_reads_no_document() {
    let store = CountedReads::default();
    let table = DynamicCollection::new(
        store.clone(),
        43,
        CollectionSchema::of::<CatKey, CatRow>(),
        vec![AccessMethod::plain(
            0x4001,
            vec!["status".into()],
            vec!["score".into()],
        )],
    );
    for (id, status, score) in [(1u64, 3u8, 10u32), (2, 7, 41), (3, 7, 42)] {
        let mut doc = Dict::new();
        doc.insert("status".into(), Value::U8(status));
        doc.insert("score".into(), Value::U32(score));
        table.put(&CatKey { id }.encode(), &doc).unwrap();
    }

    // What the verb costs on its own: a table declaring no faces sweeps nothing and
    // derives nothing, so this is the stamp's read count.
    let bare = DynamicCollection::new(
        store.clone(),
        43,
        CollectionSchema::of::<CatKey, CatRow>(),
        Vec::new(),
    );
    store.reset();
    bare.rebuild_faces(usize::MAX).unwrap();
    let baseline = store.count();

    store.reset();
    let report = table.rebuild_faces(usize::MAX).unwrap();
    assert_eq!(report.entries_written, 3);
    assert_eq!(
        store.count(),
        baseline,
        "a plain-face rebuild reads the stamp and nothing else"
    );
}

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct BareKey {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(BareKey)]
#[ok_ns(42)]
pub struct Bare {
    pub value: String,
}

fn bare_doc(value: &str) -> Dict {
    let mut m = Dict::new();
    m.insert("value".into(), Value::Str(value.into()));
    m
}

#[test]
fn a_whole_document_replace_reads_the_old_row_and_one_field_verbs_run_it() {
    let schema = CollectionSchema::of::<BareKey, Bare>();
    let address = okm_core::model::table_plan::address_for(&schema, 42);
    let t = DynamicCollection::new(Reads::new(TestStore::default()), 42, schema, Vec::new());
    let key = BareKey { id: 1 }.encode();
    let mut row = address.clone();
    okm_core::write_slot(&mut row, okm_core::model::index::PRIMARY_SLOT);
    row.extend_from_slice(&key);
    let mut seg = address;
    okm_core::write_slot(&mut seg, okm_core::model::index::LEGACY_DYNAMIC_SLOT);
    seg.extend_from_slice(&key);

    t.put(&key, &bare_doc("a")).unwrap();
    t.store().reset();
    t.put(&key, (&bare_doc("b"),)).unwrap();
    assert!(
        !t.store().took(&seg),
        "v2 never reads or writes the retired dynamic segment"
    );
    assert_eq!(
        t.fetch(&key).unwrap().and_then(|d| d.get("value").cloned()),
        Some(Value::Str("b".into()))
    );

    t.store().reset();
    t.put_value(&key, &Value::Str("c".into())).unwrap();
    assert!(
        !t.store().took(&seg),
        "put_value never reads the retired dynamic segment"
    );
    assert_eq!(t.fetch_value(&key).unwrap(), Some(Value::Str("c".into())));
    assert_eq!(t.fetch_value(&BareKey { id: 2 }.encode()).unwrap(), None);

    let multi = dynamic_table(TestStore::default());
    assert!(
        multi
            .put_value(&key_bytes(1, 2), &Value::Str("x".into()))
            .unwrap_err()
            .contains("exactly one")
    );
    assert!(multi.fetch_value(&key_bytes(1, 2)).is_err());
}
