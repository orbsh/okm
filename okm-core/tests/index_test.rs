//! 二级索引集成测试（ADR-0006 Document 形状）：DocumentEncode 派生、Collection 装配点
//! put/scan 回表、entry 布局 hex 锁定（entry = [ns 2B][slot 2B][索引字段]
//! [key前缀]，value = includes 段）、最左前缀扫描、includes 覆盖、
//! 截断 key 前缀（尾段去冗余，前提：剩余字段已唯一）。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::{
    Document, DocumentEncode, KeyEncode, KvIndex, PrefixKey, Primary, Vector, VectorElem,
    VirtualStorage,
};
use okm_value::Variant;

use okm_core::testing::TestStore;
// marker struct 生成在 derive 展开点（本文件），直接引用
use __OkmIndex_Post_by_timeline as ByTimeline;
use __OkmIndex_Session_by_kind as ByKind;
use __OkmIndex_User_by_reputation as ByReputation;

/// UserKey：代理主键，不含任何属性信息。
#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct UserKey {
    pub id: u64,
}

/// User 行：by_reputation 按 payload 的 reputation 排序，key 前缀取满
/// 主键（默认）。
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_index(by_reputation { fields(reputation) })]
#[ok_ns(9)]
pub struct User {
    pub reputation: u32,
}

/// PostKey：代理主键。作者/时间等业务维度是行的属性（payload），
/// 不是身份——身份由代理 id 承担，避免同一信息存两处。
#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct PostKey {
    pub id: u64,
}

/// Post 行：by_timeline 按 (author_id, created_at) 排序——分组维度
/// author_id 是 payload 外键属性，排在 fields 首位，一条
/// `entry_prefix(author_id)` 前缀扫描即返回该作者的整个时间线；
/// includes(title_len) 使扫描无需回表。
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(PostKey)]
#[ok_index(by_timeline {
    fields(author_id, created_at),
    includes(title_len),
})]
#[ok_ns(12)]
pub struct Post {
    pub author_id: u64,
    pub created_at: u64,
    pub title_len: u32,
}

/// SessionKey：自然复合键（用户 + 会话），session_id 全局唯一。
#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct SessionKey {
    pub user_id: u64,
    pub session_id: u64,
}

/// Session 行：by_kind 演示截断 key 前缀——fields(kind) 已含分组
/// 维度，尾段只需 session_id（全局唯一）即可区分行，user_id 从尾段
/// 去掉是安全的去冗余（(kind, session_id) 仍行级唯一）。
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(SessionKey)]
#[ok_index(by_kind {
    fields(kind),
    key(session_id),
})]
#[ok_ns(15)]
pub struct Session {
    pub kind: u8,
}

fn mk_user(id: u64, reputation: u32) -> (UserKey, User) {
    (UserKey { id }, User { reputation })
}

fn mk_post(id: u64, author: u64, created_at: u64, title_len: u32) -> (PostKey, Post) {
    (
        PostKey { id },
        Post {
            author_id: author,
            created_at,
            title_len,
        },
    )
}

fn mk_session(user: u64, sid: u64, kind: u8) -> (SessionKey, Session) {
    (
        SessionKey {
            user_id: user,
            session_id: sid,
        },
        Session { kind },
    )
}

#[test]
fn table_put_writes_primary_and_indexes() {
    let t = <User as Document>::open(TestStore::default()).unwrap();
    let (k, r) = mk_user(101, 100);
    t.put(&k, &r).unwrap();

    // 主键写入固定面 0x00：头 [0x80,9,0]（ns 2B + 固定面 1 字节）+ key payload。
    // ns 首字节最高位是布局代际的奇偶（ADR-0075 §2）——这张表的版本是奇数，故为 0x80。
    let kl = <UserKey as KeyEncode>::KEY_LEN;
    let pk = t.primary_key(&k);
    assert_eq!(&pk[..3], &[0x80, 9, 0]);
    assert_eq!(&pk[3..], &k.encode()[..]);
    // value = 行载荷 TLV，可解码回原行
    let raw = t.store().get(&pk).unwrap().unwrap();
    let dec = <User as Document>::decode_payload(&raw);
    assert_eq!(dec, r);

    // 索引 entry：ns 9 + slot 0x4001（by_reputation，index 段计数 1）
    // entry key 尾部 = 完整主键 id；value = includes 段（无 includes → 空）
    let e1 = t.index_key::<ByReputation>(&k, &r);
    assert_eq!(&e1[..4], &[0x80, 9, 0x40, 0x01]); // ns=9（代际位 0x80）、slot=0x4001
    assert_eq!(&e1[e1.len() - kl..], &k.encode()[..]);
    assert!(t.store().get(&e1).unwrap().is_some());

    // delete：主键 + 全部声明索引一并移除（声明即注册表）
    t.purge(&k).unwrap();
    assert!(t.store().get(&t.primary_key(&k)).unwrap().is_none());
    assert!(
        t.store()
            .get(&t.index_key::<ByReputation>(&k, &r))
            .unwrap()
            .is_none()
    );
}

#[test]
fn delete_by_pkey_fetches_row_and_cleans_indexes() {
    let t = <User as Document>::open(TestStore::default()).unwrap();
    let (k, r) = mk_user(101, 100);
    t.put(&k, &r).unwrap();

    // 只给主键：内部 get 回 document，两半同源派生
    assert!(t.purge(&k).unwrap());
    assert!(t.store().get(&t.primary_key(&k)).unwrap().is_none());
    assert!(
        t.store()
            .get(&t.index_key::<ByReputation>(&k, &r))
            .unwrap()
            .is_none()
    );

    // 不存在的主键：no-op，返回 false
    let (missing, _) = mk_user(999, 1);
    assert!(!t.purge(&missing).unwrap());
}

#[test]
fn scan_via_index_returns_rows() {
    let t = <User as Document>::open(TestStore::default()).unwrap();
    let rows_in = [
        mk_user(101, 10),
        mk_user(102, 20),
        mk_user(103, 30),
        mk_user(104, 40),
    ];
    for (k, r) in &rows_in {
        t.put(k, r).unwrap();
    }

    // 最左前缀 reputation=10 → 1 行回表（key 前缀取满，可完整解码）
    let rows = t
        .scan::<ByReputation>(&10u32.to_be_bytes())
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.taken, <UserKey as KeyEncode>::KEY_LEN);
    assert_eq!(rows[0].1.decoded, rows_in[0].0);
    assert_eq!(rows[0].2.as_ref().unwrap(), &rows_in[0].1);

    // 空前缀 = 全索引扫描，按索引字段序（10..40）排列
    let all = t
        .scan::<ByReputation>(&[])
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(all[0].2.as_ref().unwrap(), &rows_in[0].1);
    assert_eq!(all[3].1.decoded.id, 104);
}

#[test]
fn entry_layout_hex_lock() {
    // 直接锁定 by_reputation entry 字节布局：[ns 2B][slot 2B][reputation 4B][id 8B]
    // ns 首字节带上布局代际的奇偶位（ADR-0075 §2）。
    let (k, r) = mk_user(101, 100);
    let kl = <UserKey as KeyEncode>::KEY_LEN; // 8
    assert_eq!(kl, 8);

    let e = ByReputation::entry_key(<User as Document>::NS_PREFIX, &k, &r);
    assert_eq!(&e[..4], &[0x80, 9, 0x40, 0x01]); // ns=9（代际位 0x80）、slot=0x4001
    assert_eq!(&e[4..8], &100u32.to_be_bytes()); // 索引字段 reputation 来自 payload
    assert_eq!(&e[8..], &k.encode()[..]); // key 前缀取满 = 完整主键
    assert_eq!(e.len(), 4 + 4 + kl);
    // value：无 includes → 空
    assert!(ByReputation::entry_value(&k, &r).is_empty());

    // Post.by_timeline：ns 12 + slot 0x4001，索引字段 author_id(8B)+created_at(8B)
    // （均来自 payload），key 前缀取满 id(8B)；value = includes(title_len) 段
    let (pk, pr) = mk_post(500, 7, 1700000000, 42);
    let e2 = ByTimeline::entry_key(<Post as Document>::NS_PREFIX, &pk, &pr);
    assert_eq!(&e2[..4], &[0x80, 12, 0x40, 0x01]); // ns=12（代际位 0x80）、slot=0x4001
    assert_eq!(&e2[4..12], &7u64.to_be_bytes()); // author_id 来自 payload
    assert_eq!(&e2[12..20], &1700000000u64.to_be_bytes()); // created_at 来自 payload
    assert_eq!(&e2[20..], &pk.encode()[..]); // key 前缀取满
    assert_eq!(e2.len(), 4 + 8 + 8 + 8);
    assert_eq!(
        ByTimeline::entry_value(&pk, &pr),
        42u32.to_be_bytes().to_vec()
    );

    // Session.by_kind：ns = 15+1，索引字段 kind(1B)，key 前缀截断到
    // session_id(8B)——user_id 从尾段去掉（去冗余）
    let (sk, sr) = mk_session(9, 777, 3);
    let e3 = ByKind::entry_key(<Session as Document>::NS_PREFIX, &sk, &sr);
    assert_eq!(&e3[..4], &[0x80, 15, 0x40, 0x01]); // ns=15（代际位 0x80）、slot=0x4001
    assert_eq!(&e3[4..5], &[3]); // kind 来自 payload
    assert_eq!(&e3[5..], &777u64.to_be_bytes()); // 截断尾段 = session_id
    assert_eq!(e3.len(), 4 + 1 + 8);
}

#[test]
fn timeline_is_a_list_encoding() {
    // by_timeline：fields(author_id, created_at)，分组维度在 fields 首位，
    // 一条前缀扫描（author=7）即返回该作者的整个时间线，组内按
    // created_at 升序；includes(title_len) 覆盖，无需回表。
    let t = <Post as Document>::open(TestStore::default()).unwrap();
    let rows = [
        mk_post(500, 7, 30, 10),
        mk_post(501, 7, 20, 11),
        mk_post(502, 7, 10, 12),
        mk_post(503, 8, 40, 13), // 另一位作者，不进作者 7 的列表
    ];
    for (k, r) in &rows {
        t.put(k, r).unwrap();
    }

    // 原始前缀扫描：author=7 → 3 条 entry。suffix（去掉 ns+author 前缀）
    // = created_at(8B) + 完整主键 id(8B) = 16B。
    let p = ByTimeline::entry_prefix(<Post as Document>::NS_PREFIX, &7u64.to_be_bytes());
    let hits = t.store().scan_suffix(&p).unwrap();
    assert_eq!(hits.len(), 3);
    for sfx in &hits {
        assert_eq!(sfx.len(), 16);
    }

    // scan API：taken = 8（PostKey 宽度），可完整解码 → 回表
    let listed = t
        .scan::<ByTimeline>(&7u64.to_be_bytes())
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0].1.taken, <PostKey as KeyEncode>::KEY_LEN);
    assert_eq!(listed[0].1.decoded.id, 502); // created_at=10 最先
    assert!(listed[0].2.is_some());

    // scan_covered：includes(title_len) 在 value 里，无需回表即可读——
    // 解出来的是生成的覆盖结构体，不是字节
    // 按 (author, created_at) 升序：10, 20, 30 → title_len 12, 11, 10
    let covered = t
        .scan::<ByTimeline>(&7u64.to_be_bytes())
        .parts::<(parts::Fields, parts::Key, parts::Include)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(covered.len(), 3);
    assert_eq!(covered[0].2.title_len, 12);
    assert_eq!(covered[2].2.title_len, 10);
}

#[test]
fn truncated_key_prefix_drops_redundant_tail() {
    // by_kind：fields(kind) 分组 + key(session_id) 截断尾段。session_id
    // 全局唯一，(kind, session_id) 行级唯一——user_id 留在尾段只会冗余。
    // 扫描 kind=3 → 该类型的全部会话（列表语义），不回表。
    let t = <Session as Document>::open(TestStore::default()).unwrap();
    let rows = [
        mk_session(9, 777, 3),
        mk_session(9, 778, 3), // 同用户同类型的另一会话：session_id 区分，不覆盖
        mk_session(10, 779, 3), // 另一用户，同类型
        mk_session(10, 780, 5), // 另一类型，不进 kind=3 的列表
    ];
    for (k, r) in &rows {
        t.put(k, r).unwrap();
    }

    let p = ByKind::entry_prefix(<Session as Document>::NS_PREFIX, &[3]);
    let hits = t.store().scan_suffix(&p).unwrap();
    assert_eq!(hits.len(), 3);
    for sfx in &hits {
        // 尾段只有 8B（session_id），小于完整 KEY_LEN(16B)
        assert_eq!(sfx.len(), 8);
    }

    // scan API：taken = 8（session_id 宽度），decoded.user_id 不可信
    let listed = t
        .scan::<ByKind>(&[3])
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0].1.taken, 8);
    assert!(listed[0].2.is_none()); // 截断身份 → 不回表

    // 覆盖扫描本例无 includes → `Covered = ()`：仅验证条数与顺序
    let covered = t
        .scan::<ByKind>(&[3])
        .parts::<(parts::Fields, parts::Key, parts::Include)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(covered.len(), 3);
}

#[test]
fn slot_allocation() {
    // 计数族（ADR-0030）：索引族 0x3（词汇表占 0x1/0x2，ADR-0032），计数从 1 起；
    // 族号 = slot >> 12，在集合 ns 段内结构化区分条目种类
    assert_eq!(<ByReputation as KvIndex>::SLOT, 0x4001);
    assert_eq!(<ByTimeline as KvIndex>::SLOT, 0x4001);
    assert_eq!(<ByKind as KvIndex>::SLOT, 0x4001);
    assert_eq!(<ByReputation as KvIndex>::FIELDS, &["reputation"]);
    assert_eq!(
        <ByTimeline as KvIndex>::FIELDS,
        &["author_id", "created_at"]
    );
    assert_eq!(<ByTimeline as KvIndex>::INCLUDES, &["title_len"]);
    assert_eq!(<ByTimeline as KvIndex>::KEY_PREFIX, &[] as &[&str]);
    assert_eq!(<ByKind as KvIndex>::KEY_PREFIX, &["session_id"]);
    assert_eq!(okm_core::PRIMARY_SLOT, 0x00);
    let _ = std::marker::PhantomData::<PrefixKey<UserKey>>;
}

#[test]
fn row_value_tlv_roundtrip() {
    let (_k, r) = mk_user(101, 100);
    let dec = <User as Document>::decode_payload(&r.encode_payload());
    assert_eq!(dec, r);

    let (_pk, pr) = mk_post(500, 7, 1, 2);
    let dec = <Post as Document>::decode_payload(&pr.encode_payload());
    assert_eq!(dec, pr);

    let (_sk, sr) = mk_session(9, 777, 3);
    let dec = <Session as Document>::decode_payload(&sr.encode_payload());
    assert_eq!(dec, sr);
}

/// DocKey：代理主键。name 是变长 payload 字段（text-first 索引 regime），
/// city 是分组维度（定宽，居首可定位）。
#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct DocKey {
    pub id: u64,
}

/// Doc 行：by_city_name 复合索引 = (city, name)，变长 name 居末；
/// by_name 单字段文本索引。排序 = 字典序（裸 UTF-8 字节，无长度前缀——
/// 长度前缀会先按长度后按字节，摧毁字典序）。
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(DocKey)]
#[ok_index(
    by_city_name {
        fields(city, name),
    },
    by_name { fields(name) },
)]
#[ok_ns(21)]
pub struct Doc {
    pub city: u32,
    pub name: String,
}

use __OkmIndex_Doc_by_city_name as ByCityName;
use __OkmIndex_Doc_by_name as ByName;

fn mk_doc(id: u64, city: u32, name: &str) -> (DocKey, Doc) {
    (
        DocKey { id },
        Doc {
            city,
            name: name.to_string(),
        },
    )
}

#[test]
fn variable_length_index_text_first() {
    // 变长字段索引（text-first regime）：裸 UTF-8 字节参与排序，共享前缀
    // 文本按字典序相邻；精确匹配靠尾部主键回表核验（无定界符是本 regime
    // 的代价——"ab" 的前缀扫描会扫到 "abc"，这正是字典序的行为）。
    let t = <Doc as Document>::open(TestStore::default()).unwrap();
    let rows = [
        mk_doc(1, 10, "alpha"),
        mk_doc(2, 10, "alphabet"), // "alpha" 的扩展，字典序紧随其后
        mk_doc(3, 10, "beta"),
        mk_doc(4, 20, "alpha"), // 同名不同城市，city 维度隔开
    ];
    for (k, r) in &rows {
        t.put(k, r).unwrap();
    }

    // entry 布局：[ns 2B][slot 2B][city 4B][name 裸 UTF-8][id 8B]
    // value：无 includes → 空
    let kl = <DocKey as KeyEncode>::KEY_LEN;
    assert_eq!(kl, 8);
    let (k, r) = &rows[0];
    let e = ByCityName::entry_key(<Doc as Document>::NS_PREFIX, k, r);
    assert_eq!(&e[..4], &[0x80, 21, 0x40, 0x01]); // ns=21（代际位 0x80）、slot=0x4001
    assert_eq!(&e[4..8], &10u32.to_be_bytes()); // city 定宽可定位
    assert_eq!(&e[8..13], b"alpha"); // name 居末：裸字节，无长度前缀
    assert_eq!(&e[13..], &k.encode()[..]); // 尾部主键干净切出
    assert_eq!(e.len(), 4 + 4 + 5 + kl);

    // 前缀扫描 "alpha" 命中 alpha + alphabet（共享前缀 = 同一字典序区间）
    let p = ByCityName::entry_prefix(<Doc as Document>::NS_PREFIX, &10u32.to_be_bytes());
    let hits = t.store().scan_suffix(&p).unwrap();
    assert_eq!(hits.len(), 3); // city=10 的 3 行

    // scan API：name="beta"，回表核验后返回行
    let listed = t
        .scan::<ByCityName>(&[&10u32.to_be_bytes()[..], b"beta"].concat())
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].1.decoded.id, 3);
    assert_eq!(listed[0].2.as_ref().unwrap(), &rows[2].1);

    // by_name：单字段文本索引，空前缀 = 全表按 name 字典序
    let all = t
        .scan::<ByName>(&[])
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    let names: Vec<&str> = all
        .iter()
        .map(|(_, _, r)| r.as_ref().unwrap().name.as_str())
        .collect();
    assert_eq!(names, ["alpha", "alpha", "alphabet", "beta"]);
    // 精确匹配："alpha" 扫出 2 行（含 alphabet），去重靠主键
    let alphas = t
        .scan::<ByName>(b"alpha")
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(alphas.len(), 3);
}

/// 扫描按哪一列排序，就把那一列还回来。它本来就在条目里
/// （`[slot][字段段][主键尾段]`），旧 API 只交回尾段——于是按 name 做 join 的
/// 调用方必须回表或声明 `includes` 才能读出自己刚扫描的那一列。
#[test]
fn the_sort_segment_comes_back_with_each_hit() {
    let t = <Doc as Document>::open(TestStore::default()).unwrap();
    let rows = [
        mk_doc(1, 10, "alpha"),
        mk_doc(2, 10, "beta"),
        mk_doc(3, 20, "alpha"),
    ];
    for (k, r) in &rows {
        t.put(k, r).unwrap();
    }

    // 全表按 name：字段段解出 name 本身，命中序就是 name 序。
    let all = t
        .scan::<ByName>(&[])
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        all.iter()
            .map(|(f, _, _)| f.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "alpha", "beta"],
    );

    // 组探针（只钉住复合索引的首位 city）解出的是**整段**：探针那部分也要算进去，
    // 否则 city 解不出来、断言会先崩在解码上。
    let group = t
        .scan::<ByCityName>(&10u32.to_be_bytes())
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(group.len(), 2);
    assert_eq!(group[0].0.city, 10);
    assert_eq!(group[0].0.name, "alpha");
    assert_eq!(group[1].0.name, "beta");

    // 覆盖扫描同样带字段段：covered 值的解码与字段段解码互不影响。
    let covered = t
        .scan::<ByCityName>(&[&10u32.to_be_bytes()[..], b"beta"].concat())
        .parts::<(parts::Fields, parts::Key, parts::Include)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(covered[0].1.decoded.id, 2);
}

/// 载荷元组：顺序由调用方给，数目由调用方给。同一个扫描，(Key, Fields) 与
/// (Fields, Key) 是两个问题，(Fields, Row) 是第三个——数量少了就是活儿少了。
#[test]
fn the_parts_tuple_order_and_count_are_the_callers() {
    let t = <Doc as Document>::open(TestStore::default()).unwrap();
    for (k, r) in [mk_doc(1, 10, "a"), mk_doc(2, 10, "b")] {
        t.put(&k, &r).unwrap();
    }
    let probe = &10u32.to_be_bytes();

    // 顺序照写：主键在前、字段段在后。
    let flipped = t
        .scan::<ByCityName>(probe)
        .parts::<(parts::Key, parts::Fields)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(flipped[0].0.decoded.id, 1);
    assert_eq!(flipped[0].1.name, "a");

    // 少一个部分：只要行。
    let rows = t
        .scan::<ByCityName>(probe)
        .parts::<(parts::Row,)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].0.as_ref().unwrap().name, "b");

    // 一个部分也不要：只问"有几条"，不解码、不回表。
    assert_eq!(t.scan::<ByCityName>(probe).parts::<()>().count(), 2);
}

/// 条目级扫描：同一批命中、同一顺序、同样的探针语义，只是不读 payload。
/// join 的第一步只需要 (字段, 主键)；先把行读出来再丢掉是白花。
#[test]
fn scan_entries_answers_the_same_hits_without_the_row() {
    let t = <Doc as Document>::open(TestStore::default()).unwrap();
    for (k, r) in [
        mk_doc(1, 10, "alpha"),
        mk_doc(2, 10, "beta"),
        mk_doc(3, 20, "alpha"),
    ] {
        t.put(&k, &r).unwrap();
    }

    // 与 scan 的 (字段段, 主键) 逐条相同——同一批命中，少的只是 Option<R>。
    let full = t
        .scan::<ByCityName>(&10u32.to_be_bytes())
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    let entries = t
        .scan::<ByCityName>(&10u32.to_be_bytes())
        .parts::<(parts::Fields, parts::Key)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        entries,
        full.into_iter().map(|(f, k, _)| (f, k)).collect::<Vec<_>>()
    );
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0.name, "alpha", "字段段照样解出来");
    assert_eq!(entries[0].1.decoded.id, 1, "主键照样切出来");

    // exact 形态：段必须整段等于探针，比探针更长的值不算命中。
    let exact = t
        .scan_exact::<ByName>(b"alpha")
        .parts::<(parts::Fields, parts::Key)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        exact.len(),
        2,
        "both alphas, and nothing that merely extends"
    );

    // 空探针 = 全表条目，与 scan 同长。
    assert_eq!(
        t.scan::<ByName>(&[])
            .parts::<(parts::Fields, parts::Key)>()
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        3
    );
}

/// `func` 索引的段是函数的输出，类型属于那个函数，声明无法命名它——
/// 于是它交回裸字节。
#[test]
fn a_function_index_hands_back_the_raw_segment() {
    let t = <DocFunc as Document>::open(TestStore::default()).unwrap();
    let rows = [mk_docf(1, 10, "RUST KV"), mk_docf(2, 10, "Rust")];
    for (k, r) in &rows {
        t.put(k, r).unwrap();
    }

    // by_lower 的段是函数的输出（小写后的 name）；声明里没有类型可以命名它。
    let hits = t
        .scan::<ByLower>(b"rust")
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].0.as_str(), Some("rust"), "the function's own bytes");
}

#[test]
fn probe_never_spills_into_the_key_tail() {
    // 值的末尾与主键尾段之间没有边界字节，所以"探针比值长"的一族必须由
    // 扫描侧判掉：探针 "ad1" 的字节可以由 name="ad" 加上主键首字节 0x31
    // 拼出来（字母数字混用是完全合法的数据，不能靠纪律禁止）。
    // 判据是一个长度比较：剩余字节短于尾段宽度 ⇒ 字段段比探针短 ⇒ 值不
    // 可能以探针开头。
    let t = <Doc as Document>::open(TestStore::default()).unwrap();
    let id_trap = 0x3100_0000_0000_0001; // 主键编码首字节 = 0x31（'1'）
    let rows = [
        mk_doc(id_trap, 10, "ad"), // 假命中：值 "ad" + 主键首字节 '1'
        mk_doc(2, 10, "ad1"),
        mk_doc(3, 10, "ad1_to_cart"),
    ];
    for (k, r) in &rows {
        t.put(k, r).unwrap();
    }

    // 前言落实情况：假命中确实存在——entry 的字节以探针为前缀
    let (k, r) = &rows[0];
    let e = ByName::entry_key(<Doc as Document>::NS_PREFIX, k, r);
    assert_eq!(&e[4..], b"ad\x31\x00\x00\x00\x00\x00\x00\x01");
    let probe = ByName::entry_prefix(<Doc as Document>::NS_PREFIX, b"ad1");
    assert!(e.starts_with(&probe));

    // 前缀扫描：只返回以 "ad1" 开头的值，假命中被丢掉（过去这里 panic）
    let hits = t
        .scan::<ByName>(b"ad1")
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    let names: Vec<&str> = hits
        .iter()
        .map(|(_, _, r)| r.as_ref().unwrap().name.as_str())
        .collect();
    assert_eq!(names, ["ad1", "ad1_to_cart"]);

    // 等值扫描：只返回 name 恰好等于探针的行——不回表核验、不需要 includes
    let exact = t
        .scan_exact::<ByName>(b"ad1")
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].1.decoded.id, 2);

    // 真正的短值不受影响：等值扫描仍能找到 "ad" 那一行
    let ad = t
        .scan_exact::<ByName>(b"ad")
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(ad.len(), 1);
    assert_eq!(ad[0].1.decoded.id, id_trap);
    // 而 "ad" 的前缀扫描返回三行（共享前缀 = 同一字典序区间）
    assert_eq!(
        t.scan::<ByName>(b"ad")
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        3
    );

    // 惰性区间迭代器走同一条判据（过去在剩余字节短于尾段时减法下溢）
    let mut it = t.scan_range::<ByName>(b"ad1", None);
    let first = it.next().unwrap();
    assert_eq!(first.as_ref().unwrap().2.as_ref().unwrap().name, "ad1");
    assert_eq!(it.count(), 1); // 剩下 "ad1_to_cart"

    // 覆盖扫描看的是同一条范围，同样丢掉假命中
    assert_eq!(
        t.scan::<ByName>(b"ad1")
            .parts::<(parts::Fields, parts::Key, parts::Include)>()
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        2
    );
}

/// 函数索引（function-index regime）：归一化函数同时驱动写入端编码与
/// 查询端探针——一条声明，两侧共用。返回形态是 `IntoIterator`（ADR-0055）：
/// 单值写成单元素数组，多值写 `Vec`/切片/迭代器，同一个契约。
fn lower_name(document: &DocFunc) -> [String; 1] {
    [document.name.to_lowercase()]
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_shared_ns_in_tests]
#[ok_ref(DocKey)]
#[ok_index(by_lower { func(lower_name) })]
#[ok_ns(21)]
pub struct DocFunc {
    pub city: u32,
    pub name: String,
}

use __OkmIndex_DocFunc_by_lower as ByLower;

fn mk_docf(id: u64, city: u32, name: &str) -> (DocKey, DocFunc) {
    (
        DocKey { id },
        DocFunc {
            city,
            name: name.to_string(),
        },
    )
}

#[test]
fn function_index_normalizes_both_sides() {
    // 写入端：entry 排序段 = lower_name(&document) 的结果（裸 UTF-8，字典序）；
    // 查询端：探针行调用同一个函数归一化，两侧共享一条声明。
    let t = <DocFunc as Document>::open(TestStore::default()).unwrap();
    let rows = [
        mk_docf(1, 10, "Apple"),
        mk_docf(2, 10, "APPLE"),
        mk_docf(3, 10, "banana"),
    ];
    for (k, r) in &rows {
        t.put(k, r).unwrap();
    }

    // entry 布局：[ns 2B][slot 2B][func 结果裸字节][id 8B]——无 fields 段
    let kl = <DocKey as KeyEncode>::KEY_LEN;
    let (k, r) = &rows[0];
    let e = ByLower::entry_key(<DocFunc as Document>::NS_PREFIX, k, r);
    assert_eq!(&e[..4], &[0x80, 21, 0x40, 0x01]); // ns=21（代际位 0x80）、slot=0x4001
    assert_eq!(&e[4..9], b"apple"); // 归一化后的结果
    assert_eq!(&e[9..], &k.encode()[..]);
    assert_eq!(e.len(), 4 + 5 + kl);
    assert_eq!(ByLower::FUNC, "lower_name");

    // 查询端探针：同一函数归一化 probe 行 → 前缀扫描 → 回表
    let probe = DocFunc {
        city: 0,
        name: "APPLE".to_string(),
    };
    let probe_seg = &lower_name(&probe)[0];
    let listed = t
        .scan::<ByLower>(probe_seg.as_bytes())
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(listed.len(), 2); // Apple + APPLE 归一化到同一区间
    let ids: Vec<u64> = listed.iter().map(|(_, pk, _)| pk.decoded.id).collect();
    assert_eq!(ids, [1, 2]); // 字典序（同结果 → 主键序）

    // delete：函数索引 entry 一并移除
    t.purge(k).unwrap();
    assert!(t.store().get(&e).unwrap().is_none());
}

#[test]
fn multi_entry_function_index_fans_out() {
    // 多值函数索引：func 返回 Vec<String>，一行 fan out 成 N 条 entry
    // （倒排索引形态：token → 该 token 下的主键集合）。读路径复用
    // 既有 scan::<I>——token 就是数据段，主键前缀从尾部反推。
    fn tokens(document: &DocTags) -> Vec<String> {
        document.tags.split(',').map(|s| s.to_string()).collect()
    }

    #[derive(DocumentEncode, Clone, PartialEq, Debug)]
    #[ok_shared_ns_in_tests]
    #[ok_ref(DocKey)]
    #[ok_ns(21)]
    #[ok_index(by_tag { func(tokens) })]
    pub struct DocTags {
        pub tags: String,
    }

    use __OkmIndex_DocTags_by_tag as ByTag;

    let t = <DocTags as Document>::open(TestStore::default()).unwrap();
    let rows = [
        (
            DocKey { id: 1 },
            DocTags {
                tags: "rust,kv".into(),
            },
        ),
        (
            DocKey { id: 2 },
            DocTags {
                tags: "rust,storage".into(),
            },
        ),
    ];
    for (k, r) in &rows {
        t.put(k, r).unwrap();
    }

    // 一行两条 entry：token 居数据段（变长，贴主键前），主键 8B 从尾部切出
    let e = ByTag::entry_pairs(<DocTags as Document>::NS_PREFIX, &rows[0].0, &rows[0].1);
    assert_eq!(e.len(), 2);
    let kl = <DocKey as KeyEncode>::KEY_LEN;
    let mut toks: Vec<&[u8]> = e.iter().map(|(k, _)| &k[4..k.len() - kl]).collect();
    toks.sort();
    assert_eq!(toks, vec![b"kv".as_slice(), b"rust".as_slice()]);

    // scan 语义：按 token 前缀扫 → 回表（返回行）
    let rust_rows = t
        .scan::<ByTag>(b"rust")
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rust_rows.len(), 2); // 两行都打了 rust

    let kv_rows = t
        .scan::<ByTag>(b"kv")
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(kv_rows.len(), 1);
    assert_eq!(kv_rows[0].1.decoded.id, 1);

    // 删除：delete 沿 entry_pairs 逐条清除，无悬挂条目
    t.purge(&rows[0].0).unwrap();
    let remaining = t
        .scan::<ByTag>(b"rust")
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap()
        .len();
    assert_eq!(remaining, 1); // 只剩 id 2
}

// ---------------------------------------------------------------------------
// 函数索引的返回形态：IntoIterator（ADR-0055）
// ---------------------------------------------------------------------------

/// 任意迭代器都算数——写入端不为它先 collect。这里返回惰性 iterator，
/// 一行展开成 span+1 条 entry（分桶场景的常见形状）。
#[test]
fn function_index_accepts_any_iterator() {
    fn buckets(row: &HourRow) -> impl Iterator<Item = u64> {
        (0..=row.span).map(move |i| row.base + u64::from(i))
    }

    #[derive(DocumentEncode, Clone, PartialEq, Debug)]
    #[ok_ref(DocKey)]
    #[ok_index(by_bucket { func(buckets) })]
    #[ok_ns(23)]
    pub struct HourRow {
        pub base: u64,
        pub span: u8,
    }

    use __OkmIndex_HourRow_by_bucket as ByBucket;

    let t = <HourRow as Document>::open(TestStore::default()).unwrap();
    let k = DocKey { id: 7 };
    t.put(&k, &HourRow { base: 100, span: 2 }).unwrap();

    for b in [100u64, 101, 102] {
        let hits = t
            .scan::<ByBucket>(&b.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(hits.len(), 1, "bucket {b} 应有该行");
        assert_eq!(hits[0].1.decoded.id, 7);
    }
    assert!(
        t.scan::<ByBucket>(&103u64.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .is_empty()
    );

    // 删除沿同一迭代重建集合：三条一起走
    t.purge(&k).unwrap();
    for b in [100u64, 101, 102] {
        assert!(
            t.scan::<ByBucket>(&b.to_be_bytes())
                .collect::<okm_core::error::Result<Vec<_>>>()
                .unwrap()
                .is_empty()
        );
    }
}

/// 借用也能迭代：`&T` 与 `T` 的段编码相同，所以对集合字段直接 `.iter()`
/// 就能产出条目，不必先 clone 成临时集合。
#[test]
fn function_index_iterates_borrowed_values() {
    fn bucket_ids(row: &Borrowed) -> std::slice::Iter<'_, u32> {
        row.ids.elems.iter()
    }

    #[derive(DocumentEncode, Clone, PartialEq, Debug)]
    #[ok_ref(DocKey)]
    #[ok_index(by_bucket { func(bucket_ids) })]
    #[ok_ns(25)]
    pub struct Borrowed {
        pub ids: Vector<u32>,
    }

    use __OkmIndex_Borrowed_by_bucket as ByBucket;

    let t = <Borrowed as Document>::open(TestStore::default()).unwrap();
    let k = DocKey { id: 11 };
    let row = Borrowed {
        ids: Vector::new(vec![7u32, 9]),
    };
    t.put(&k, &row).unwrap();

    let pairs = ByBucket::entry_pairs(<Borrowed as Document>::NS_PREFIX, &k, &row);
    assert_eq!(pairs.len(), 2);
    assert_eq!(
        t.scan::<ByBucket>(&7u32.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        1
    );
    assert!(
        t.scan::<ByBucket>(&8u32.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .is_empty()
    );
}

/// 空迭代器 = 这行不产生任何 entry（行级过滤的一种写法；声明上的 where 更清楚）。
/// 这条同时锁住 encode_named 的 `next()` 分支：空集合不能 panic。
#[test]
fn function_index_with_no_values_writes_no_entries() {
    fn nothing(_row: &Quiet) -> std::iter::Empty<u64> {
        std::iter::empty()
    }

    #[derive(DocumentEncode, Clone, PartialEq, Debug)]
    #[ok_ref(DocKey)]
    #[ok_index(by_none { func(nothing) })]
    #[ok_ns(24)]
    pub struct Quiet {
        pub x: u64,
    }

    use __OkmIndex_Quiet_by_none as ByNone;

    let t = <Quiet as Document>::open(TestStore::default()).unwrap();
    let k = DocKey { id: 9 };
    let row = Quiet { x: 1 };
    t.put(&k, &row).unwrap();

    let pairs = ByNone::entry_pairs(<Quiet as Document>::NS_PREFIX, &k, &row);
    assert!(pairs.is_empty());
    // 主表仍有行：函数索引是派生面，不是写入的门
    assert!(t.has_row(&k).unwrap());
}

// ---------------------------------------------------------------------------
// 部分索引（partial index）：where(path) 行级谓词
// ---------------------------------------------------------------------------

/// TicketKey：代理主键。
#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct TicketKey {
    pub id: u64,
}

/// 谓词收整行，读哪些列由业务决定——这里读的是不参与排序的 status
/// （非索引列同样可以）。
fn ticket_is_open(document: &Ticket) -> bool {
    document.status == 0
}

/// 函数索引形态的等价过滤：空 Vec = 该行不产生任何 entry（无 where）。
/// 与 where 的分工——where 管行级条件（声明可见），函数体内过滤管
/// 逐值丢弃（某个 token 不要，其它保留）。
fn live_tokens(document: &Ticket) -> Vec<String> {
    if document.status != 0 {
        return Vec::new();
    }
    document.tags.split(',').map(|s| s.to_string()).collect()
}

/// Ticket：open_by_assignee 是「常规字段索引 + 覆盖段 + 谓词」三者叠加
/// （只索引未关闭工单是常见分布——存量里 99% 已关闭）；by_live_token 是
/// 函数索引形态的同一条件，靠空 Vec 表达。
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(TicketKey)]
#[ok_index(open_by_assignee {
    fields(assignee_id, created_at),
    includes(title_len),
    where(ticket_is_open),
})]
#[ok_index(by_live_token { func(live_tokens) })]
#[ok_index(by_open_token { func(all_tokens), where(ticket_is_open) })]
#[ok_ns(22)]
pub struct Ticket {
    pub assignee_id: u64,
    pub created_at: u64,
    pub title_len: u32,
    /// 0 = open，1 = closed——谓词读的非索引列
    pub status: u8,
    pub tags: String,
}

use __OkmIndex_Ticket_by_live_token as ByLiveToken;
use __OkmIndex_Ticket_by_open_token as ByOpenToken;
use __OkmIndex_Ticket_open_by_assignee as ByOpenAssignee;

/// 无条件的 token 切分——过滤交给声明上的 where（函数索引形态的谓词）。
fn all_tokens(document: &Ticket) -> Vec<String> {
    document.tags.split(',').map(|s| s.to_string()).collect()
}

fn mk_ticket(
    id: u64,
    assignee: u64,
    created_at: u64,
    title_len: u32,
    status: u8,
    tags: &str,
) -> (TicketKey, Ticket) {
    (
        TicketKey { id },
        Ticket {
            assignee_id: assignee,
            created_at,
            title_len,
            status,
            tags: tags.to_string(),
        },
    )
}

#[test]
fn partial_index_admits_only_matching_rows() {
    let t = <Ticket as Document>::open(TestStore::default()).unwrap();
    let open_a = mk_ticket(1, 7, 10, 3, 0, "");
    let closed = mk_ticket(2, 7, 20, 5, 1, "");
    let open_b = mk_ticket(3, 7, 30, 2, 0, "");
    for (k, r) in [&open_a, &closed, &open_b] {
        t.put(k, r).unwrap();
    }

    // 谓词在 entry_pairs 里短路：被拒的行主表条目在、索引条目不在。
    // entry key 仍可算（它是行的派生地址），只是写路径没写它。
    let e_closed = t.index_key::<ByOpenAssignee>(&closed.0, &closed.1);
    assert!(t.store().get(&t.primary_key(&closed.0)).unwrap().is_some());
    assert!(t.store().get(&e_closed).unwrap().is_none());
    assert!(!ByOpenAssignee::admits(&closed.1));
    assert!(ByOpenAssignee::admits(&open_a.1));

    // 扫描只返回被接纳的行，组内按 created_at（10, 30）
    let rows = t
        .scan::<ByOpenAssignee>(&7u64.to_be_bytes())
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    let ids: Vec<u64> = rows.iter().map(|(_, pk, _)| pk.decoded.id).collect();
    assert_eq!(ids, [1, 3]);
    // 整索引扫描（空前缀）同样只有 2 条——稀疏性对读侧透明
    assert_eq!(
        t.scan::<ByOpenAssignee>(&[])
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        2
    );

    // 覆盖扫描不受谓词影响：includes(title_len) 仍在 value 里
    let covered = t
        .scan::<ByOpenAssignee>(&7u64.to_be_bytes())
        .parts::<(parts::Fields, parts::Key, parts::Include)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(covered.len(), 2);
    assert_eq!(covered[0].2.title_len, 3);
    assert_eq!(covered[1].2.title_len, 2);

    // delete 走同一个 entry_pairs：被接纳的行清干净
    t.purge(&open_a.0).unwrap();
    assert!(
        t.store()
            .get(&t.index_key::<ByOpenAssignee>(&open_a.0, &open_a.1))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        t.scan::<ByOpenAssignee>(&7u64.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn partial_index_flip_needs_delete_then_put() {
    // 谓词翻转（open → closed）：entry key 只由索引字段决定，谓词不进 key
    // ——同一个地址，写侧只是这次不再产它。put 覆盖不清理旧索引条目
    // （document.rs 的既有契约，值变化与谓词翻转同类），于是旧条目悬挂，
    // 且扫描把它当被接纳的行返回——谓词的保证到 delete 为止。
    let t = <Ticket as Document>::open(TestStore::default()).unwrap();
    let (k, open) = mk_ticket(1, 7, 10, 3, 0, "");
    t.put(&k, &open).unwrap();
    let e = t.index_key::<ByOpenAssignee>(&k, &open);

    let closed = Ticket {
        status: 1,
        ..open.clone()
    };
    t.put(&k, &closed).unwrap();
    assert_eq!(e, t.index_key::<ByOpenAssignee>(&k, &closed));
    assert!(
        t.store().get(&e).unwrap().is_some(),
        "悬挂条目——既有覆盖写契约，非谓词引入"
    );
    let hit = t
        .scan::<ByOpenAssignee>(&7u64.to_be_bytes())
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(hit.len(), 1);
    assert_eq!(
        hit[0].2.as_ref().unwrap().status,
        1,
        "扫描返回了谓词拒绝的行"
    );

    // 删除集合由「存储的行」派生：先清再写就干净。
    let t2 = <Ticket as Document>::open(TestStore::default()).unwrap();
    t2.put(&k, &open).unwrap();
    t2.purge(&k).unwrap(); // 派生自 open → 条目清掉
    t2.put(&k, &closed).unwrap();
    assert!(t2.store().get(&e).unwrap().is_none());
    assert!(
        t2.scan::<ByOpenAssignee>(&7u64.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .is_empty()
    );

    // 但存储的行此时已是 closed，而 closed 不产条目 —— 所以 purge 清不掉
    // 早前那次裸 put 覆盖留下的悬挂条目：没有任何 API 能再点到「产生它的
    // 那一行」。这条即 put 的覆盖写契约的代价（ADR-0035：put 不清旧面）。
    t.purge(&k).unwrap();
    assert!(
        t.store().get(&e).unwrap().is_some(),
        "purge 派生自存储行（closed 不产条目），悬挂条目留在库里"
    );

    // 该走的覆盖路径：merge / replace 先扫存储行的面再写 —— 同一次覆盖
    // 不产生悬挂条目。put 是「新行」快路径，不是更新路径。
    let t3 = <Ticket as Document>::open(TestStore::default()).unwrap();
    t3.put(&k, &open).unwrap();
    t3.put(&k, &Variant::Map(closed.to_map())).unwrap();
    assert!(
        t3.store().get(&e).unwrap().is_none(),
        "merge 扫掉存储行的面：没有悬挂条目"
    );
    assert!(
        t3.scan::<ByOpenAssignee>(&7u64.to_be_bytes())
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .is_empty()
    );

    // replace 也是覆盖路径：它读存储行（重建或删行只有存储行说了算），
    // 所以旧值产生的面同样随之扫掉。这是 rule 4「row's previous faces are
    // removed」的可执行版本 —— prev 传 None 会留下悬挂条目。
    let t4 = <Ticket as Document>::open(TestStore::default()).unwrap();
    t4.put(&k, &open).unwrap();
    t4.put(&k, (&Variant::Map(closed.to_map()),)).unwrap();
    assert!(
        t4.store().get(&e).unwrap().is_none(),
        "replace 扫掉存储行的面"
    );
    assert_eq!(t4.get_row(&k).unwrap().unwrap().status, 1, "map 就是文档");
}

#[test]
fn function_index_empty_vec_skips_row() {
    let t = <Ticket as Document>::open(TestStore::default()).unwrap();
    let open = mk_ticket(1, 7, 10, 3, 0, "rust,kv");
    let closed = mk_ticket(2, 7, 20, 5, 1, "rust");
    t.put(&open.0, &open.1).unwrap();
    t.put(&closed.0, &closed.1).unwrap();

    // 被接纳的行 fan out 成 2 条 token entry；空 Vec → 0 条
    assert_eq!(
        ByLiveToken::entry_pairs(<Ticket as Document>::NS_PREFIX, &open.0, &open.1).len(),
        2
    );
    assert!(
        ByLiveToken::entry_pairs(<Ticket as Document>::NS_PREFIX, &closed.0, &closed.1).is_empty()
    );
    assert!(
        t.store()
            .get(&t.index_key::<ByLiveToken>(&closed.0, &closed.1))
            .unwrap()
            .is_none()
    );

    // 扫描只见被接纳的行
    let rust = t
        .scan::<ByLiveToken>(b"rust")
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rust.len(), 1);
    assert_eq!(rust[0].1.decoded.id, 1);

    // delete 对称：写入集合与删除集合同源（空 Vec 的行删除是 no-op）
    t.purge(&open.0).unwrap();
    assert_eq!(
        t.scan::<ByLiveToken>(b"rust")
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn function_index_with_where_filters_row() {
    // 函数索引形态叠加声明谓词：切分无条件，过滤在 where——同一个谓词对
    // 两种索引形态一视同仁（都是 admits 覆盖 + entry_pairs 短路）。
    let t = <Ticket as Document>::open(TestStore::default()).unwrap();
    let open = mk_ticket(1, 7, 10, 3, 0, "rust,kv");
    let closed = mk_ticket(2, 7, 20, 5, 1, "rust");
    t.put(&open.0, &open.1).unwrap();
    t.put(&closed.0, &closed.1).unwrap();

    assert_eq!(
        ByOpenToken::entry_pairs(<Ticket as Document>::NS_PREFIX, &open.0, &open.1).len(),
        2
    );
    assert!(
        ByOpenToken::entry_pairs(<Ticket as Document>::NS_PREFIX, &closed.0, &closed.1).is_empty()
    );
    assert!(!ByOpenToken::admits(&closed.1));

    // 与空 Vec 写法等价（by_live_token 的 live_tokens 内嵌同一条件）
    assert_eq!(
        t.scan::<ByOpenToken>(b"rust")
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        t.scan::<ByLiveToken>(b"rust")
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len()
    );
    assert_eq!(
        t.scan::<ByOpenToken>(b"rust")
            .collect::<okm_core::error::Result<Vec<_>>>()
            .unwrap()
            .len(),
        1
    );
}

// ---- 覆盖段（includes）的读侧：解出来是字段，不是字节 ----------------------

/// Note：includes 里放一个变宽字段（String）。覆盖段是裸拼接，变宽字段取
/// “该条 value 的剩余字节”，所以它只能排在最后（声明期规则，与 fields 同一条）。
#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct NoteKey {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_shared_ns_in_tests]
#[ok_ref(NoteKey)]
#[ok_index(by_note_author { fields(author_id), includes(rank, title) })]
#[ok_ns(24)]
pub struct Note {
    pub author_id: u64,
    pub rank: u32,
    /// 变宽字段：includes 里它只能排最后
    pub title: String,
}

use __OkmCovered_Post_by_timeline as PostCovered;
use __OkmIndex_Note_by_note_author as ByNoteAuthor;

#[test]
fn covered_scan_answers_without_the_primary_table() {
    // includes 是派生副本，不是第二份真相：主表行删掉（索引条目留着），覆盖
    // 扫描照样答得出。一次 entry-value 解码代替一次点读 + 整行解码，这就是
    // includes 用字节换回来的东西。
    let t = <Post as Document>::open(TestStore::default()).unwrap();
    let (k, r) = mk_post(601, 7, 11, 77);
    t.put(&k, &r).unwrap();

    // 生成的覆盖结构体：名字与字段即契约（一个 include 字段 = 一个字段）
    let covered = t
        .scan::<ByTimeline>(&7u64.to_be_bytes())
        .parts::<(parts::Fields, parts::Key, parts::Include)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(covered[0].2, PostCovered { title_len: 77 });

    t.store().del(&t.primary_key(&k)).unwrap();
    assert!(!t.has_row(&k).unwrap(), "主表行已不在");
    let covered = t
        .scan::<ByTimeline>(&7u64.to_be_bytes())
        .parts::<(parts::Fields, parts::Key, parts::Include)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(covered.len(), 1);
    assert_eq!(covered[0].2.title_len, 77);
}

#[test]
fn covered_includes_walk_fixed_widths_then_the_variable_tail() {
    // 覆盖段按声明顺序解：定宽字段按宽度切（rank 4B），最后一个变宽字段取
    // 剩余字节——两条不同长度的 title 各自解回自己，rank 不串位。
    let t = <Note as Document>::open(TestStore::default()).unwrap();
    t.put(
        &NoteKey { id: 1 },
        &Note {
            author_id: 7,
            rank: 5,
            title: "短".into(),
        },
    )
    .unwrap();
    t.put(
        &NoteKey { id: 2 },
        &Note {
            author_id: 7,
            rank: 9,
            title: "更长的标题文本".into(),
        },
    )
    .unwrap();
    t.put(
        &NoteKey { id: 3 },
        &Note {
            author_id: 8,
            rank: 1,
            title: "别人".into(),
        },
    )
    .unwrap();

    let covered = t
        .scan::<ByNoteAuthor>(&7u64.to_be_bytes())
        .parts::<(parts::Fields, parts::Key, parts::Include)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(covered.len(), 2);
    assert_eq!(covered[0].2.rank, 5);
    assert_eq!(covered[0].2.title, "短");
    assert_eq!(covered[1].2.rank, 9);
    assert_eq!(covered[1].2.title, "更长的标题文本");
}

/// 宽度行走的测试行：定宽字段 + 变长字段同处一段——段宽只能从文档读出来
/// （`4 + name.len()`），但读出来之后是精确值，不是上界。
#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct NamedKey {
    pub id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_shared_ns_in_tests]
#[ok_ref(NamedKey)]
#[ok_index(by_named_city { fields(city, name), includes(name) })]
#[ok_ns(22)]
pub struct NamedRow {
    pub city: u32,
    pub name: String,
}

use __OkmIndex_NamedRow_by_named_city as ByNamedCity;
use okm_core::parts;

/// `KvIndex::encoded_width` 必须**精确**：它存在的唯一目的是让 `fields_bytes` /
/// `entry_value` 一次分配到位，答小了会多一次 realloc（正是要消掉的东西），答大了
/// 会白白占内存。精确性不是约定而是构造出来的——它求和的就是 payload 编码器用的
/// 那些 per-field 宽度表达式（`len_expr`：定宽字段是声明宽度，变长字段是**值**的
/// 长度）。函数索引答 `None`：它的段是函数输出，命名行走不到。
#[test]
fn the_width_walk_is_exact_and_a_func_index_declines() {
    let k = NamedKey { id: 7 };
    let row = NamedRow {
        city: 3,
        name: "Apple".to_string(),
    };
    let seg = <ByNamedCity as KvIndex>::fields_bytes(&k, &row);
    assert_eq!(
        <ByNamedCity as KvIndex>::encoded_width(&k, &row, <ByNamedCity as KvIndex>::FIELDS),
        Some(seg.len())
    );
    assert_eq!(seg.len(), 4 + "Apple".len()); // 定宽 4B + 变长段

    // 变长段的宽度随值变化：宽度行走读的是值，不是常量。
    let longer = NamedRow {
        city: 3,
        name: "a-longer-name".to_string(),
    };
    assert_eq!(
        <ByNamedCity as KvIndex>::encoded_width(&k, &longer, <ByNamedCity as KvIndex>::FIELDS),
        Some(4 + "a-longer-name".len())
    );

    // includes 段走同一条行走。
    let covered = <ByNamedCity as KvIndex>::entry_value(&k, &row);
    assert_eq!(covered.len(), "Apple".len());
    assert_eq!(
        <ByNamedCity as KvIndex>::encoded_width(&k, &row, <ByNamedCity as KvIndex>::INCLUDES),
        Some(covered.len())
    );

    // 函数索引：段是 func(&document) 的输出，命名行走看不到 → None。
    assert_eq!(
        <ByLower as KvIndex>::encoded_width(
            &DocKey { id: 7 },
            &DocFunc {
                city: 3,
                name: "Apple".to_string()
            },
            <ByLower as KvIndex>::FIELDS
        ),
        None
    );
}

/// 单缓冲重写不能改动字节：`entry_key` 现在是 "ns + slot + 字段段 + key 前缀" 一路
/// 写进同一个缓冲，之前是先编到两个临时 Vec 再拼。这条锁住重组等式，顺带锁住
/// `encode_into` 与 `encode`、`write_key_prefix` 与 `key_prefix_bytes` 产出同一
/// 字节序列——同一张字段表养两套写法，正是最容易漂的地方。
#[test]
fn the_single_buffer_entry_matches_the_recomposed_segments() {
    let k = SessionKey {
        user_id: 4,
        session_id: 9,
    };
    let r = Session { kind: 3 };
    let ns = <Session as Document>::NS_PREFIX;

    let mut recomposed = Vec::new();
    recomposed.extend_from_slice(ns);
    okm_core::write_slot(&mut recomposed, <ByKind as KvIndex>::SLOT);
    recomposed.extend_from_slice(&<ByKind as KvIndex>::fields_bytes(&k, &r));
    recomposed.extend_from_slice(&<ByKind as KvIndex>::key_prefix_bytes(&k));
    assert_eq!(<ByKind as KvIndex>::entry_key(ns, &k, &r), recomposed);

    let mut written = Vec::new();
    <ByKind as KvIndex>::write_key_prefix(&k, &mut written);
    assert_eq!(written, <ByKind as KvIndex>::key_prefix_bytes(&k));

    let mut into = Vec::new();
    k.encode_into(&mut into);
    assert_eq!(into, k.encode());

    // 截断的 key 前缀（key(session_id)）：尾段只有 8B，不是 KEY_LEN = 16。
    assert_eq!(<ByKind as KvIndex>::key_prefix_width(), 8);
    assert_eq!(written.len(), 8);
}

/// 主键本身是一种访问方法（ADR-0083 §1）：主条目就是行——它的值就是载荷，
/// 所以 `Row` 是一次解码、不是一次读。答案必须与 `scan_keys` + `get_row`
/// 逐条相同（含行内容），否则「省掉第二次读」就变成了「省掉了一点东西」。
#[test]
fn primary_scan_answers_the_row_the_entry_holds() {
    let t = <Post as Document>::open(TestStore::default()).unwrap();
    for (id, author, created_at, title_len) in [(1, 7, 10, 3), (2, 7, 20, 4), (3, 9, 30, 5)] {
        let (key, row) = mk_post(id, author, created_at, title_len);
        t.put(&key, &row).unwrap();
    }

    let walked: Vec<(PostKey, Post)> = t
        .scan::<Primary<Post>>(&[][..])
        .parts::<(parts::Key, parts::Row)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap()
        .into_iter()
        .map(|(key, row)| (key.decoded, row.expect("主条目自带行")))
        .collect();

    // 同一批键走老路：扫主键、再逐条回表。
    let expected: Vec<(PostKey, Post)> = t
        .scan_keys(&okm_core::PrefixProbe::empty())
        .map(|key| {
            let key = key.unwrap();
            let row = t.get_row(&key).unwrap().unwrap();
            (key, row)
        })
        .collect();

    assert_eq!(walked, expected);

    // 前缀探测照常收窄：主条目的 key 是完整的，给 8 字节就只扫那一行。
    let one = t
        .scan::<Primary<Post>>(&2u64.to_be_bytes()[..])
        .parts::<(parts::Key, parts::Row)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].0.decoded.id, 2);
    assert_eq!(one[0].1.as_ref().unwrap().created_at, 20);
}

/// 重写一行只该写回真正变了的那些面（ADR-0086）：面是 (key, payload) 的纯函数，
/// 替换掉的那一行已经持有其中大部分。这条测试从读侧验它——`title_len` 在
/// `includes` 里，所以改它必须写回；`author_id`/`created_at` 是排序段，没变就不
/// 该出现第二条条目。
#[test]
fn rewriting_a_row_writes_back_only_the_faces_that_changed() {
    let t = <Post as Document>::open(TestStore::default()).unwrap();
    let (key, row) = mk_post(1, 7, 10, 3);
    t.put(&key, &row).unwrap();
    t.put(
        &key,
        &Post {
            title_len: 9,
            ..row.clone()
        },
    )
    .unwrap();

    // 排序段没变 → 条目键不变，所以这个索引下仍然只有一条条目。
    let mut prefix = t.header().to_vec();
    okm_core::index::write_slot(&mut prefix, <ByTimeline as KvIndex>::SLOT);
    let end = okm_core::engine::storage::prefix_end(&prefix);
    let entries: Vec<_> = t
        .store()
        .scan_range(&prefix, end.as_deref())
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(entries.len(), 1, "one face, written once");

    // 而变了的那个 include 必须是新的值：跳过写回要是多跳了，这里读到的是 3。
    let covered = t
        .scan::<ByTimeline>(&[&7u64.to_be_bytes()[..], &10u64.to_be_bytes()[..]].concat())
        .parts::<(parts::Key, parts::Include)>()
        .collect::<okm_core::error::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(covered.len(), 1);
    assert_eq!(covered[0].1.title_len, 9);
}
