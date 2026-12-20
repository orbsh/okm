# 088 — 绑定只在自己拥有的 store 上做声明

**状态：** Accepted（2026-12-20）——已落地

## 背景

裁决是：`okm-python` 可以读写 Rust 宿主的数据，但不能定义 schema；只有 `okm-python` 宿主独立使用、不与 Rust 混用时才允许定义 schema。这条权限划分正是 ADR-0022 部署形态契约的前提：独立 Python 是唯一的写者（因此可以声明索引、reduce 与 schema），而宿主注入的 store 由 Rust 宿主充当声明写者。ADR-0074 §4 把声明做成声明写者在 attach 时写入的一行；ADR-0076 的「会原样落地的那一面」一节记下：访问方法与 reduce 组属于声明、从不记录，所以绑定侧做的声明对另一侧不可见。

今天 `bindings/okm-python/src/lib.rs` 只有一种 `Collection` 与一种 `Graph`，句柄上都没有来源标记：压在 Python 自有引擎上的句柄和压在宿主注入引擎上的句柄暴露同一套 Python 方法。宿主注入面（`Collection::with_store` 在 `lib.rs:242`，`Graph::with_store` 在 `lib.rs:1948`）是纯 Rust——schema/entry 由宿主传入——但所有声明形状的动词都是 `#[pymethods]`，脚本在**任何**句柄上都能调到：

- `add_func_index`（`lib.rs:432`）、`add_partial_index`（`lib.rs:468`）、`add_path_index`（`lib.rs:508`）、`add_reduce`（`lib.rs:534`）在句柄持有的任意引擎上声明访问方法与 reduce 组。在宿主注入的 store 上，宿主自己的句柄不知道这些面（面是声明、不记录——ADR-0076），且 callable 只存在于 Python 进程内，于是宿主的写不会维护它们，而 Python 的写会维护宿主从未声明的面；ADR-0022 赖以成立的「每个声明只有一个写者」契约被破坏。
- `ensure_layout`（`lib.rs:669`）、`set_meta`（`lib.rs:700`）与 `rebuild_faces`（`lib.rs:588`）把表的声明记录与本应派生的面写进宿主的 store；声明记录属于声明写者（ADR-0074 §4）。
- `Graph.from_collection(collection, schema=None)`（`lib.rs:2212`）在任意 `Collection` 的 store 上用 Python 提供的 schema（或从 collection 继承的 schema）组装 `DynGraph`。按 schema 组装的图没有 meta 行可供核证（`lib.rs:1968` 的注释原话），所以对注入的 collection 而言，Python 在宿主数据上定义了一份未被核证的图声明。
- `Collection::open(store, ns)`（`lib.rs:404`）本身没错——它读的是已存储的声明（ADR-0074 §5）——但它返回的句柄同样没有来源标记，来源是注入 store 时，它就继承了同一套开放的声明面。

`bindings/okm-steel/src/collection.rs` 携带同一张注入面，也暴露 `ensure_layout`（`:339`）与 `set_meta`（`:369`），所以门要加在共享接缝上，不只是 Python。

有一件应记在案的事：这条裁决作出时，独立使用这条例外只是内存会话——`Collection::new` 与 `Graph::new` 开的是 `EngineBox::Test(TestStore::slatedb_mem())`，独立 Python 宿主能声明 schema 却不能把 store 持久化。这个缺口已由 ADR-0089 定下：绑定打开 okm-core 自己的引擎（默认 `EphemeralStore`，经 `okm.Store` 可得 `FjallStore` 与 `RedbStore`），压在绑定创建的 store 上的每个句柄都是自有。

## 裁决

**声明权限跟随引擎来源。** 引擎由绑定创建（`Collection::new`、`Graph::new`）的句柄是声明写者，保留完整方法面。压在宿主自有引擎上的句柄（`with_store`），以及由它派生的句柄（`Collection::open`、`Graph.from_collection`），是借用句柄：可以读写行，不可以做声明。

1. **权限标记显式放在绑定外壳上。** 两个 pyclass 都携带来源——自有或借用——在构造时设好；`open` 与 `from_collection` 继承来源句柄的来源。来源不从 `EngineBox`（`Test` 对 `Injected`）推断：这个枚举说的是引擎怎么造出来的，不是谁拥有 store，未来自有的磁盘引擎不是 `Test`，而宿主也可能注入一个看起来像 `Test` 的内存引擎。
2. **借用 `Collection` 的动词以 `ValueError` 拒绝：** `add_func_index`、`add_partial_index`、`add_path_index`、`add_reduce`、`ensure_layout`、`set_meta`、`rebuild_faces`。错误信息点名所有者（「这张表的声明属于拥有 store 的宿主；脚本通过这个句柄读写行」）。读（`meta`、`faces_status`、`scan`、`scan_exact`、`reduce_get`、`scan_reduces`、`fetch`、`decode_stored`）与行写（`put`、`purge`、`plan_put`、`plan_delete`）在借用句柄上照常允许。注入 entry 自带的普通索引与预置 reduce 照常允许，因为它们是宿主声明并随 entry 传入的。
3. **`Graph.from_collection` 要求自有 `Collection`。** 两种写法——显式 `schema=` 与省略 `schema`——在借用 collection 上都拒绝，因为判定「这张表是一张图节点表、成员集是这个」本身就是声明。宿主想让脚本操作图，应通过 `Graph::with_store` 注入带自有 schema 的 `Graph`。`Graph::new`、`incorporate`、`retract`、各读法与遍历不变；`Graph::with_store` 仍是宿主侧的借用构造器。
4. **core 不动。** `DynamicCollection`/`DynGraph` 保持没有权限概念：Rust 调用方在它持有的任意 store 上组装声明是合法的。权限是绑定/宿主边界的性质，门就加在那个边界上，不加进 core。
5. **`okm-steel` 在注入 Collection 面上加同一道门**（`bindings/okm-steel/src/collection.rs` 的 `ensure_layout`、`set_meta`），因为那是同一条接缝、同一条规则。

## 落地内容

- `bindings/okm-python/src/lib.rs`：`Collection` 与 `Graph` 携带 `Provenance::{Owned, Borrowed}`；`new` 设为自有 / `with_store` 设为借用 / `open` 继承 `store` 的来源 / `from_collection` 继承 `collection` 的来源（组图之前先过门）；门位于七个 `Collection` 动词体的开头；docstring 写明规则。
- `bindings/okm-python/tests/injection.rs`：`borrowed_collection_refuses_its_declaration_verbs`（每个动词一次拒绝，`ValueError` 点名动词与所有者，读仍允许，宿主引擎无写入）、`graph_from_collection_requires_an_owned_collection`（两种写法都拒绝）、`owned_and_opened_handles_follow_the_stores_owner`（自有句柄照常声明；`open` 继承借用拒绝）；现有注入行写测试（`injected_collection_writes_to_the_host_engine`、`injected_reduce_preset_accums_in_the_host_engine`）保持绿。
- `bindings/okm-python/accept_embedded.py`：不变——独立路径是自有的，继续声明。
- `bindings/okm-steel/src/collection.rs`：`Bound` 携带 `owned`（每个 `inject` 构造的条目为 false）；`collection-ensure-layout!` 与 `collection-set-meta!` 经同一道门拒绝；`tests/injection.rs`——`injected_collection_refuses_the_declaration_verbs`（拒绝点名所有者，`collection-meta!` 仍答 void，宿主引擎无写入）。
- 文档：本记录；`docs/PLAN.md` 的 Open 行；`docs/adr/README.zh-CN.md` 条目。绑定 docstring 的句子与 §裁决 一致。

## 被否

- **从 `EngineBox::Test` 对 `EngineBox::Injected` 推断权限。** 这个枚举描述引擎的构造方式，不是谁拥有 store：宿主可以注入内存引擎，自有持久引擎是 okm-core 的臂（`Fjall`/`Redb`），但枚举的属性不会变成权限。来源是句柄携带的一位，由创建或接收它的构造器设置。
- **把门放进 `DynamicCollection`。** core 没有宿主所有权概念，Rust 调用方（宿主在 collection 旁建图、测试夹具、未来的包装层）在持有的任意 store 句柄上做声明都是合法的；这条规则说的是脚本面对宿主的 store，只存在于绑定边界。
- **只拒绝 callable 面（`add_func_index`/`add_partial_index`/`add_reduce`），放过 `set_meta`/`ensure_layout`/`rebuild_faces`。** 这些动词写声明记录以及声明指纹覆盖的面；放着它们，脚本就能给宿主拥有的表盖章或修复，那是同一权限的另一个动词。
- **允许在借用 collection 上省略 `schema` 的 `Graph.from_collection`。** 缺省是 collection 自己的 schema，而被定义的是图声明本身（成员集、图 ns），落在宿主的 store 上；宿主若想让脚本用图，注入 `Graph`。
- **在会话里放一个运行时「宿主模式」开关把门关掉。** 一个能关掉边界的开关就是带关闭键的规则；宿主控制它注入什么，那已经是权限面。
