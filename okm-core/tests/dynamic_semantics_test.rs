//! ADR-0022 acceptance: the binding-implementable semantic surfaces.
//!
//! - Embedded mode: the calling-discipline test (put/delete/overwrite
//!   against the accumulator) is the core case — a wrong call site is a
//!   silent accumulator drift, so every discipline arm is locked here.
//! - Byte-layout parity: func-index and reduce entries share the exact
//!   layout of the Rust-side derive, verified against a typed
//!   `Collection` with the equivalent declarations landing in the same ns.
//! - Purity failure mode is documented, not engineered around: the acc
//!   callable contract (`unfold(fold(a, x)) = a`) is the implementor's
//!   obligation, same as the typed `ReduceLogic`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::model::access_method::{AccessMethod, AccessMethodKind};
use okm_core::model::byte_reduce::{BoundReduce, ReduceSpec};
use okm_core::model::dynamic_collection::DynamicCollection;
use okm_core::schema::CollectionSchema;
use okm_core::testing::TestStore;
use okm_core::{DocumentEncode, KeyEncode, VirtualStorage};
use okm_value::{Dict, Variant as Value};

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct UserKey {
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_ns(42)]
#[ok_layout(version = 2)]
#[ok_index(by_level { fields(level), includes(score) })]
#[ok_index(by_tag { func(user_tags) })]
#[ok_index(active_only { fields(level), includes(score), where(user_active) })]
pub struct User {
    pub level: u32,
    pub score: u16,
    pub name: String,
}

/// Rust-side func-index derive function (fan-out on the name's bytes).
fn user_tags(document: &User) -> Vec<u32> {
    document.name.bytes().map(|b| b as u32).collect()
}

/// Rust-side partial-index predicate (mirror of the host closure).
fn user_active(document: &User) -> bool {
    // The dynamic side gates on the name's first byte as its "active"
    // bit (bool fields are not a typed schema kind); the Rust side
    // mirrors that so both sides admit the same documents.
    document.name.as_bytes() == b"a"
}

// The Rust-side reduce logic, for byte-parity: count of documents per
// level group (u64 BE accumulator).
mod rust_reduce {
    use super::{User, UserKey};
    use okm_core::model::reduce::{Reduce, ReduceCodec, ReduceLogic};

    #[derive(Default)]
    pub struct GroupCount(pub u64);

    impl ReduceCodec for GroupCount {
        fn encode_acc(&self) -> Vec<u8> {
            self.0.to_be_bytes().to_vec()
        }
        fn decode_acc(bytes: &[u8]) -> Self {
            GroupCount(u64::from_be_bytes(bytes.try_into().unwrap()))
        }
    }

    impl ReduceLogic for GroupCount {
        type Document = User;
        type Acc = GroupCount;
        fn fold(acc: &mut GroupCount, _key: &UserKey, _item: &User) {
            acc.0 += 1;
        }
        fn unfold(acc: &mut GroupCount, _key: &UserKey, _item: &User) {
            acc.0 -= 1;
        }
    }

    impl Reduce for GroupCount {
        const SLOT: u16 = 0x5001;
        const GROUP: &'static [&'static str] = &["level"];
        fn group_bytes(_key: &UserKey, document: &User) -> Vec<u8> {
            // Hand-written mirror of the derive's payload walk: the
            // GROUP field `level` is a u32 payload field, BE-encoded —
            // the same encoder the dynamic schema path uses (ADR-0022
            // byte-parity acceptance is only real if this runs).
            document.level.to_be_bytes().to_vec()
        }
    }
}

fn schema() -> CollectionSchema {
    CollectionSchema::of::<UserKey, User>()
}

/// The PAYLOAD names only: the identity is the pkey's business, and a map
/// naming a key field would be writing a DYNAMIC field of that name (ADR-0035:
/// the classifier is the payload declaration, not the schema's whole name set).
fn values(level: u32, score: u16, name: &str) -> Dict {
    let mut m = Dict::new();
    m.insert("level".into(), Value::Uint(u64::from(level)));
    m.insert("score".into(), Value::Uint(u64::from(score)));
    m.insert("name".into(), Value::Str(name.into()));
    m
}

fn key_bytes(org_id: u32, user_id: u64) -> Vec<u8> {
    UserKey { org_id, user_id }.encode()
}

/// Host-side callable spelling: closures over the decoded document,
/// returning encoded bytes — the shape a Python/Steel callable fills.
/// Fan-out on the name's bytes (inverted-index regime); the encoding is
/// the caller's (BE u32 here, matching the Rust `user_tags`).
fn func_tags(document: &Dict) -> Result<Vec<Vec<u8>>, String> {
    match document.get("name").map(|v| v.as_acc()) {
        Some(okm_core::acc::Value::Str(s)) => Ok(s
            .bytes()
            .map(|b| (b as u32).to_be_bytes().to_vec())
            .collect()),
        _ => Err("func index field `name` missing or not a string".into()),
    }
}

/// The reduce logic as ONE object — the mirror of the Rust-side
/// `ByteReduce` + `ReduceCodec: Default` pair. `seed` is the
/// `Default::default()` counterpart (8B BE zero for a u64 counter).
struct GroupCount;

impl okm_core::model::byte_reduce::ByteReduce for GroupCount {
    fn seed(&self) -> Result<Vec<u8>, String> {
        Ok(0u64.to_be_bytes().to_vec())
    }
    fn fold(&self, acc: &mut Vec<u8>, _key: &Dict, _document: &Dict) -> Result<(), String> {
        let n = be_u64(acc) + 1;
        *acc = n.to_be_bytes().to_vec();
        Ok(())
    }
    fn unfold(&self, acc: &mut Vec<u8>, _key: &Dict, _document: &Dict) -> Result<(), String> {
        let n = be_u64(acc)
            .checked_sub(1)
            .ok_or("accumulator underflow: unfold without fold")?;
        *acc = n.to_be_bytes().to_vec();
        Ok(())
    }
}

fn be_u64(b: &[u8]) -> u64 {
    assert!(
        b.len() == 8,
        "u64 acc must be 8B BE (host-side layout rule)"
    );
    u64::from_be_bytes(b.try_into().unwrap())
}

/// The dynamic-side "active" predicate: the host closure gates on the
/// name's first byte (bool is not a typed schema kind in v1 scope).
fn active(document: &Dict) -> Result<bool, String> {
    Ok(matches!(
        document.get("name").map(|v| v.as_acc()),
        Some(okm_core::acc::Value::Str(s)) if s.as_bytes() == b"a"
    ))
}

fn dynamic_table(store: TestStore) -> DynamicCollection<TestStore> {
    DynamicCollection::with_reduces(
        store,
        42,
        schema(),
        vec![
            AccessMethod::plain(0x4001, vec!["level".into()], vec!["score".into()]),
            AccessMethod {
                slot: 0x4002,
                fields: vec![], // func: the derive result IS the segment
                includes: vec![],
                kind: AccessMethodKind::Func(Box::new(func_tags)),
                version: 0,
            },
            AccessMethod {
                slot: 0x4003,
                fields: vec!["level".into()],
                includes: vec!["score".into()],
                kind: AccessMethodKind::Partial(Box::new(active)),
                version: 0,
            },
        ],
        vec![ReduceSpec {
            slot: 0x5001,
            group_fields: vec!["level".into()],
            logic: Box::new(GroupCount),
        }],
    )
}

fn reduce_entry_key(t: &DynamicCollection<TestStore>, level: u32) -> Vec<u8> {
    let reduce = BoundReduce::new(ReduceSpec {
        slot: 0x5001,
        group_fields: vec!["level".into()],
        logic: Box::new(GroupCount),
    });
    let mut m = Dict::new();
    m.insert("level".into(), Value::Uint(u64::from(level)));
    reduce
        .entry_key(t.schema(), &42u16.to_be_bytes(), &m, &m)
        .unwrap()
}

fn acc_of(t: &DynamicCollection<TestStore>, level: u32) -> Option<u64> {
    t.store()
        .get(&reduce_entry_key(t, level))
        .expect("a store read")
        .map(|b| be_u64(&b))
}

/// A host seed that fails is a caller error, not a zero group.
///
/// The seed is host code (`fn seed()` on a Python or Steel class), so it can raise; answering
/// that with empty bytes folds the group onto an accumulator the host never chose. For a
/// `low_water` reduce — seeded at `u64::MAX` — the empty answer reads back as 0, so every
/// minimum collapses to zero and nothing reports it.
struct RefusingSeed;

impl okm_core::model::byte_reduce::ByteReduce for RefusingSeed {
    fn seed(&self) -> Result<Vec<u8>, String> {
        Err("host seed failed: the caller's default is unavailable".into())
    }
    fn fold(&self, _acc: &mut Vec<u8>, _key: &Dict, _document: &Dict) -> Result<(), String> {
        Ok(())
    }
    fn unfold(&self, _acc: &mut Vec<u8>, _key: &Dict, _document: &Dict) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn a_seed_the_host_refuses_stops_the_write_instead_of_founding_the_group() {
    let t = DynamicCollection::with_reduces(
        TestStore::default(),
        42,
        schema(),
        vec![],
        vec![ReduceSpec {
            slot: 0x5001,
            group_fields: vec!["level".into()],
            logic: Box::new(RefusingSeed),
        }],
    );
    let text = t
        .put(&key_bytes(1, 10), &values(4, 100, "a"))
        .expect_err("a seed the host refuses is not a group")
        .to_string();
    assert!(
        text.contains("host seed failed"),
        "the host's words ride out: {text}"
    );
    assert!(
        acc_of(&t, 4).is_none(),
        "no group was founded on bytes the host never gave"
    );

    // The store is not poisoned: the same row lands once the seed answers.
    let ok = DynamicCollection::with_reduces(
        t.store().clone(),
        42,
        schema(),
        vec![],
        vec![ReduceSpec {
            slot: 0x5001,
            group_fields: vec!["level".into()],
            logic: Box::new(GroupCount),
        }],
    );
    ok.put(&key_bytes(1, 10), &values(4, 100, "a"))
        .expect("a seed that answers writes the row");
    assert_eq!(acc_of(&ok, 4), Some(1));
}

#[test]
fn func_index_fans_out_and_sweeps() {
    let t = dynamic_table(TestStore::default());
    // "bob" → entries for 'b' 'o' 'b' (two 'b' entries, one 'o').
    t.put(&key_bytes(1, 2), &values(4, 77, "bob")).unwrap();

    let b = (b'b' as u32).to_be_bytes();
    let o = (b'o' as u32).to_be_bytes();
    // Duplicate derived values ('b' twice in "bob") map to the SAME
    // entry key and collapse — identical to the Rust-side fan-out.
    assert_eq!(t.scan(0x4002, &b).unwrap().len(), 1, "collapsed 'b' entry");
    assert_eq!(t.scan(0x4002, &o).unwrap().len(), 1, "one 'o' entry");

    // Overwrite to a name sharing no characters: all old entries swept.
    t.put(&key_bytes(1, 2), &values(4, 77, "zig")).unwrap();
    assert!(t.scan(0x4002, &b).unwrap().is_empty());
    assert!(t.scan(0x4002, &o).unwrap().is_empty());
    let z = (b'z' as u32).to_be_bytes();
    assert_eq!(t.scan(0x4002, &z).unwrap().len(), 1);

    // Delete removes the fan-out entirely.
    t.purge(&key_bytes(1, 2)).unwrap();
    assert!(t.scan(0x4002, &z).unwrap().is_empty());
}

#[test]
fn partial_index_admits_gates_entries() {
    let t = dynamic_table(TestStore::default());
    // Not active ("bob"): no entry in the partial index.
    t.put(&key_bytes(1, 10), &values(4, 100, "bob")).unwrap();
    assert!(t.scan(0x4003, &4u32.to_be_bytes()).unwrap().is_empty());

    // Overwrite to active ("a"): the entry appears (predicate flip on
    // overwrite inserts without a stale entry to remove).
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();
    assert_eq!(t.scan(0x4003, &4u32.to_be_bytes()).unwrap().len(), 1);

    // Overwrite back to inactive: the entry is swept.
    t.put(&key_bytes(1, 10), &values(4, 100, "zig")).unwrap();
    assert!(t.scan(0x4003, &4u32.to_be_bytes()).unwrap().is_empty());

    // Delete of an admitted document removes its partial entry.
    t.put(&key_bytes(1, 11), &values(9, 50, "a")).unwrap();
    t.purge(&key_bytes(1, 11)).unwrap();
    assert!(t.scan(0x4003, &9u32.to_be_bytes()).unwrap().is_empty());
}

#[test]
fn reduce_calling_discipline() {
    let t = dynamic_table(TestStore::default());

    // put (no old document): fold only. Two documents in group level=4.
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();
    t.put(&key_bytes(1, 11), &values(4, 200, "b")).unwrap();
    assert_eq!(acc_of(&t, 4), Some(2));

    // put into another group: independent accumulators.
    t.put(&key_bytes(1, 12), &values(9, 50, "c")).unwrap();
    assert_eq!(acc_of(&t, 9), Some(1));
    assert_eq!(acc_of(&t, 4), Some(2));

    // overwrite within a group: unfold old, fold new → net zero.
    t.put(&key_bytes(1, 10), &values(4, 100, "a2")).unwrap();
    assert_eq!(acc_of(&t, 4), Some(2), "overwrite must not drift the acc");

    // overwrite across groups: old group unfolds, new group folds.
    t.put(&key_bytes(1, 12), &values(4, 50, "c")).unwrap();
    assert_eq!(
        acc_of(&t, 9),
        Some(0),
        "group 9 emptied: zero acc, entry kept (no GC)"
    );
    assert_eq!(acc_of(&t, 4), Some(3));

    // delete: unfold the stored document.
    t.purge(&key_bytes(1, 10)).unwrap();
    assert_eq!(acc_of(&t, 4), Some(2));

    // delete again (missing document): no double unfold.
    t.purge(&key_bytes(1, 10)).unwrap();
    assert_eq!(acc_of(&t, 4), Some(2));
}

#[test]
fn reduce_entry_layout_matches_rust_side() {
    // The dynamic reduce entry key must be byte-identical to the
    // Rust-side Reduce::entry_key layout: [ns 2B][slot u16 BE][group
    // segment].
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 10), &values(4, 100, "a")).unwrap();

    let expected = reduce_entry_key(&t, 4);
    assert!(
        t.store().get(&expected).expect("a store read").is_some(),
        "dynamic reduce entry must land at the Rust-side layout key"
    );

    // And the accumulator value must match the Rust fold's encoding:
    // one document folded → u64 BE of 1.
    assert_eq!(
        t.store().get(&expected).expect("a store read"),
        Some(1u64.to_be_bytes().to_vec())
    );

    // The typed side must land the SAME bytes: group_bytes for the
    // equivalent document (level=4), assembled through the trait's
    // default entry_key. Without this arm the parity test only checks
    // the dynamic side against itself.
    let key = UserKey {
        org_id: 1,
        user_id: 10,
    };
    let doc = User {
        level: 4,
        score: 100,
        name: "a".into(),
    };
    let typed = <rust_reduce::GroupCount as okm_core::model::reduce::Reduce>::entry_key(
        &42u16.to_be_bytes(),
        &key,
        &doc,
    );
    assert_eq!(
        typed, expected,
        "typed and dynamic reduce keys byte-identical"
    );
    // A folded acc on the typed side encodes identically (u64 BE of 1).
    let mut acc = <rust_reduce::GroupCount as okm_core::model::reduce::ReduceLogic>::Acc::default();
    <rust_reduce::GroupCount as okm_core::model::reduce::ReduceLogic>::fold(&mut acc, &key, &doc);
    assert_eq!(
        okm_core::model::reduce::ReduceCodec::encode_acc(&acc),
        t.store()
            .get(&typed)
            .expect("a store read")
            .expect("the accumulator")
    );
}

#[test]
fn func_index_exact_scan() {
    let t = dynamic_table(TestStore::default());
    t.put(&key_bytes(1, 10), &values(4, 100, "zig")).unwrap();
    let z = (b'z' as u32).to_be_bytes();
    assert_eq!(
        t.scan(0x4002, &z).unwrap().len(),
        1,
        "the value is a prefix hit"
    );
    assert_eq!(
        t.scan_exact(0x4002, &z).unwrap().len(),
        1,
        "…and an exact hit"
    );
    // The key tail follows the 4-byte value with no boundary byte, so the
    // 5-byte probe (value + the key's first byte, 0x00 for org 1) is
    // satisfied by this entry's BYTES. It is not a match on the value for
    // either variant: the stored value is shorter than the probe.
    let spill = [z.as_slice(), b"\x00"].concat();
    assert!(
        t.scan(0x4002, &spill).unwrap().is_empty(),
        "spill is no prefix hit"
    );
    assert!(
        t.scan_exact(0x4002, &spill).unwrap().is_empty(),
        "spill is no exact hit"
    );
}
