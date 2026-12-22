//! ADR-0035: the whole-document API over slots 0 and 1 (ADR-0012 layout,
//! ADR-0032 vocabulary): one name-keyed map surface — `view` / `merge` /
//! `replace` / `purge` — beside the typed `get` / `put` / `delete`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_value::{Dict, Variant};

use okm_core::testing::TestStore;
use okm_core::{Collection, DocumentEncode, KeyEncode, VirtualStorage};

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct UserKey {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_index(by_level { fields(level) })]
#[ok_ns(9)]
pub struct User {
    pub legacy: u32,
    pub level: u32,
}

use __OkmIndex_User_by_level as ByLevel;

/// The document as one map: the row's value with the dynamic segment laid over
/// it — a point read answers parts, a row converts to a value, and values
/// merge. Test-local on purpose: the crate offers no assembly function.
fn doc_of<S, K, R>(
    col: &okm_core::Collection<S, K, R>,
    key: &K,
) -> okm_core::error::Result<Option<Dict>>
where
    S: okm_core::VirtualStorage,
    K: okm_core::KeyEncode,
    R: okm_core::Document<Key = K>,
{
    let row = col.get_row(key)?;
    let seg: Option<okm_value::Variant> = None;
    let doc = match (row, seg) {
        (None, None) => return Ok(None),
        (row, seg) => row
            .map(|r| r.to_value())
            .unwrap_or_default()
            .merged(seg.unwrap_or_default()),
    };
    match doc {
        okm_value::Variant::Map(map) => Ok(Some(map)),
        other => Err(okm_core::error::Error::Corrupt {
            what: format!(
                "a document composes to an object, got {}",
                okm_value::dyn_kind(&other)
            ),
        }),
    }
}

fn key(id: u64) -> UserKey {
    UserKey { id }
}

fn user(legacy: u32, level: u32) -> User {
    User { legacy, level }
}

fn dmap(pairs: &[(&str, Variant)]) -> Dict {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_string(), value.clone()))
        .collect()
}

#[test]
fn merge_of_a_declared_field_is_an_rmw_and_cleans_the_old_face() {
    let t: Collection<TestStore, UserKey, User> = Collection::open(TestStore::default()).unwrap();
    t.put(&key(1), &user(1, 5)).unwrap();
    assert_eq!(
        t.scan::<ByLevel>(&5u32.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        1
    );

    t.put(&key(1), &Variant::Map(dmap(&[("level", Variant::Uint(30))])))
        .unwrap();

    let row = t.get_row(&key(1)).unwrap().unwrap();
    assert_eq!(
        (row.legacy, row.level),
        (1, 30),
        "unnamed declared field kept"
    );
    assert!(
        t.scan::<ByLevel>(&5u32.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .is_empty(),
        "the previous value's face is gone — merge cleans, put does not"
    );
    assert_eq!(
        t.scan::<ByLevel>(&30u32.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        1
    );
}

// ---- from_map 的两条规则：缺席填默认，出现但种类/范围不对则具名拒绝 ----------

#[test]
fn from_map_defaults_an_absent_name() {
    use okm_core::Document;
    // 缺失的名字是版本演进的正常形态（旧 map 本来就没有这个字段）：取声明默认。
    let doc = User::try_from_map(&dmap(&[("level", Variant::Uint(7))])).unwrap();
    assert_eq!(
        doc,
        User {
            legacy: 0,
            level: 7
        }
    );
}

#[test]
fn from_map_refuses_a_present_name_of_the_wrong_kind() {
    use okm_core::Document;
    // 出现但种类不对是调用方错误：静默填默认等于写入调用方从没要过的值。
    let err = User::try_from_map(&dmap(&[("level", Variant::Str("seven".into()))])).unwrap_err();
    assert_eq!(
        err.to_string(),
        "from_map: field `level` declares UInt; the map carries Str"
    );
}

#[test]
fn from_map_refuses_a_value_that_does_not_fit_the_declared_width() {
    use okm_core::Document;
    // 种类对、宽度不对：截断和填默认一样是凭空造数据。
    let err =
        User::try_from_map(&dmap(&[("level", Variant::Uint(u32::MAX as u64 + 1))])).unwrap_err();
    assert_eq!(
        err.to_string(),
        "from_map: field `level` declares u32; the map carries 4294967296, which cannot be represented"
    );
}

#[test]
fn a_refused_merge_returns_the_error_and_writes_nothing() {
    // 拒绝发生在任何 op 进 batch 之前：存储原封不动，调用方拿到 Err 而不是
    // 一个静默改过的文档（也不是 panic —— 这是调用方数据，不是故障）。
    let t: Collection<TestStore, UserKey, User> = Collection::open(TestStore::default()).unwrap();
    t.put(&key(1), &user(3, 4)).unwrap();

    let err = t
        .put(
            &key(1),
            &Variant::Map(dmap(&[("level", Variant::Str("x".into()))])),
        )
        .unwrap_err();
    assert!(
        matches!(err, okm_core::Error::KindMismatch { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        t.get_row(&key(1)).unwrap().unwrap(),
        user(3, 4),
        "a refused merge writes nothing"
    );

    // 同一个 API 上的成功路径不受影响。
    t.put(&key(1), &Variant::Map(dmap(&[("level", Variant::Uint(9))])))
        .unwrap();
    assert_eq!(t.get_row(&key(1)).unwrap().unwrap(), user(3, 9));
}

