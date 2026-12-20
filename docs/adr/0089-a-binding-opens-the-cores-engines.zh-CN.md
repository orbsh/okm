# 089 — 绑定打开 core 的引擎

**状态：** Accepted（2026-12-20）——已落地

## 背景

ADR-0088 定了谁能在一个 store 上做声明，并记下一件不在它范围内的事：独立 Python 这条例外只是一个内存会话。`Collection::new` 与 `Graph::new` 开的是 `EngineBox::Test(okm_async::TestStore::slatedb_mem())`，而 `bindings/okm-entry/Cargo.toml` 通过 `test-engines` feature（`okm-async/slatedb`）把这个臂拉了进来。于是绑定连 okm-core 自己的引擎都没接——连 ephemeral 也没接——能声明 schema 的独立 Python 宿主无法持久化。

引擎是 core 的，不是别的 crate 的：`okm_core::engine::ephemeral::EphemeralStore`（ADR-0072——okm 自己的非持久引擎，恒编译）、`FjallStore::open(path, name)`（feature `fjall`，生产默认）、`RedbStore::open(path)`（feature `redb`）。`bindings/okm-python` 对 `okm-core` 的依赖只有 `features = ["schema-serde"]`，两个持久引擎都够不着。旧的独立默认也违背存储规则——fjall 是生产默认，slatedb 内存是测试引擎。

## 裁决

**绑定打开 okm-core 的引擎，`Store` 句柄指名 collection 或 graph 坐在哪个 store 上。**

1. **`EngineBox` 携带 okm-core 的引擎。** 自有臂：`Ephemeral(EphemeralStore)`（恒有）、`Fjall(FjallStore)`（feature `fjall`）、`Redb(RedbStore)`（feature `redb`）；加上 `Injected(Arc<dyn Engine>)`。删掉 `Test(okm_async::TestStore)` 臂与 okm-entry 的 `test-engines` feature；`okm-python` 不再依赖 `okm-async`，独立默认换成 okm-core 的 `EphemeralStore`。`EngineBox` 把完整 `VirtualStorage` 面（`note_table`、`attached`、`mark_attached`、`put`、`put_bytes`、`get`、`del`、`scan_range`、`scan_range_visit`、`commit_batch`）转发给引擎臂，于是持久写拿到引擎自己的原子批与走查路径，而不是 trait 默认的 op 重放。
2. **Python 得到 `Store`——自有的 store 句柄。** `Store.ephemeral()`（okm-core 的 ephemeral 引擎）、`Store.fjall(path, name="okm")`、`Store.redb(path)`。它存在的理由是 fjall 一个目录每进程只能开一次：压在该 keyspace 上的每一个面（collection、graph、遍历游标）都由同一个 `Store` 句柄构造，而克隆是 keyspace，不是副本。
3. **`Collection` 与 `Graph` 接受两种形状。** `Collection(store, schema, ns)` / `Graph(store, schema, ns)` 压在显式 `Store` 上；`Collection(schema, ns)` / `Graph(schema, ns)` 保留为简写，打开 okm-core 的 ephemeral 引擎。各只有一个构造器、两种参数形状——不搞第二个构造器家族。Python 造出的一切都是自有（OWNED，ADR-0088），保留完整声明面。`Collection.open(source, ns)` 接受 `Store`（自有）或 `Collection`（继承其来源，所以从借用 collection 打开的句柄仍拒绝声明）。
4. **core 不动。** 引擎本来就在；这一步是绑定追上 core 已支持的东西。

## 落地内容

- `bindings/okm-entry`：`EngineBox` 臂集合与完整 `VirtualStorage` 转发；feature `fjall`/`redb`；删掉 `test-engines` 与 `okm-async` 依赖。
- `bindings/okm-python`：`Store` pyclass；`Collection`/`Graph` 的多态构造器（`(schema, ns)` 或 `(store, schema, ns)`）；`Collection.open` 接受 `Store` 或 `Collection`；删掉 `okm-async`，启用 `okm-entry` 的 `fjall`/`redb` feature；`tempfile` dev 依赖。
- `bindings/okm-python/tests/injection.rs`：`a_store_handle_is_owned_and_shares_its_keyspace`（自有声明面、keyspace 共享、从 `Store` `open`、两种 `Graph` 形状）与 `a_store_on_a_core_engine_persists`（fjall 与 redb：经 `Collection(store, ...)` 写，丢掉全部句柄，重开路径读回该行）；`tests/graph.rs` 用 ephemeral 引擎替换旧的测试臂。
- 文档：本记录；ADR-0088 的注记更新到已定状态；`docs/PLAN.md`；`docs/adr/README.zh-CN.md`。

## 被否

- **保留 `slatedb_mem` 作为独立默认。** 让 okm-async 的测试引擎顶替 okm-core 自己的 ephemeral 引擎：违背存储规则（slatedb 内存是测试引擎，fjall 是生产默认），并把别的 crate 的测试夹具放到了绑定的独立路径上。
- **在 `Collection`/`Graph` 上加 path 关键字参数，而不是 `Store` 句柄。** 同一持久路径上的两个句柄各自开引擎，而 fjall 每进程只允许一个目录锁；表与图无法共用一个持久 keyspace，路径与引擎的知识还会散进每个构造器。
- **单独一套持久构造器家族。** 轴是 store，不是持久性：`ephemeral`/`fjall`/`redb` 是三个 `Store` 构造器，`Collection`/`Graph` 压在 store 上；只为已经定过的选择再造一个「仅持久」动词，就是把 API 分叉。
- **只把 fjall 作为持久引擎。** redb 也是 okm-core 的引擎之一，规则是 core 支持的绑定都该支持。
- **从自有臂推断权限。** ADR-0088 不变：来源是构造器设的那一位，不从引擎读出来。
