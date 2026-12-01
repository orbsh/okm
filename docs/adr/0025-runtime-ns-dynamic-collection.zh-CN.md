# ADR-0025: 两个 schema 载体、一个键空间——静态代码生成与动态 schema 数据模式

> **Languages:** [English](0025-runtime-ns-dynamic-collection.md)（主文档）· [中文](0025-runtime-ns-dynamic-collection.zh-CN.md)

**状态：** 已接受（2026-09-24）——架构记录；机制先于本 ADR 存在。§1（一个引擎契约、一套键布局、两个 schema 载体）与 §3（消费形态）留在本篇。§2 的 crate 边界归 ADR-0076：动态模式住在 okm-core，okm-dynamic crate 已解散。§4 的存储裁决归 ADR-0043/ADR-0074：schema **是**落库的，在表的 meta 行与每个段头里。

> 文件名说明：本 ADR 初稿题为「运行时 ns 动态 collection」，提议在 okm-core 新增一种 collection 类型；初稿同日**撤回**——动态的 `DynamicCollection`（运行时 ns、schema 类型化 key，当时在 okm-dynamic crate）已覆盖该需求，而 okm-core 中的第二套保序 key wire 会破坏本 ADR 记录的字节相等契约。ADR 以双模式架构记录的形态保留。

## 背景

aura 的 ADR-0026（类型级 摊位 存储）引出一个问题：当 namespace 是**运行时值**时，宿主应使用 okm 的哪个接口面——每个注册的 摊位 类型从注册表分配一个真实 ns，应用在 upload 时携带 schema 声明自己的 collection。出现过两个候选答案：

1. 在 okm-core 新增一种 collection 类型，key 是运行时字段帧（保序 wire、解码时携带 `KeyKind` 清单）。
2. **既有的**动态 `DynamicCollection`：运行时 ns 构造器，key 按 `CollectionSchema` 值编码——与 derive 产出相同的定宽 BE 纪律。

方案 1 是重复造轮子且退化：动态模式早已存在（ADR-0022 谱系——schema 驱动编解码、bindings、共享 plan 执行核），而第二套 key wire 会使字节级契约分叉。这场混乱暴露的问题值得记录：动态模式住在哪里、两个 schema 载体如何关联。

## 决定

### 1. 一个引擎契约、一套键布局、两个 schema 载体

- **静态模式——代码生成。** Rust 类型 + okm-derive；编译器即 schema 校验器（键宽、偏移、索引声明是编译期事实）；组装点是 `Collection<S, K, R>`。面向 Rust 宿主与 Rust 源码编译的 wasm 摊位。
- **动态模式——schema 即数据。** 一个 `CollectionSchema` 值（静态侧经 `CollectionSchema::of` 导出，或以数据形式编写）。`DynamicCollection` 接受运行时 ns 与 schema 值（`new(store, ns, schema, indexes)`），或从已存的 meta 打开既有表（`open(store, ns)`）；编解码与 derive 逐字节一致。面向嵌入式语言 摊位（Python/Steel bindings）与运行时组装 collection 的宿主。

对同一声明，两个载体产生**完全相同的字节**：同一 header 纪律、同一键编码、同一 payload 帧、同一词汇表行为。一方写的数据另一方读得回来——**模式是写入方的属性，不是数据的属性**。外部 API 刻意对齐（一个 `put`、载荷选臂，`purge`，文档读——ADR-0035），应用代码形状不分叉。

### 2. 动态模式住在 okm-core，在声明之下

okm-core 宿主**整个运行时**：引擎契约（`VirtualStorage`）、编译期模式组装点（`Collection`）、document/动态段机制、reduce、subscribe——以及 schema 驱动编解码与 `DynamicCollection`/`DynGraph` 并列其中。ADR-0076 解散了 okm-dynamic crate：每个机制模块搬入 core（`encode`、`path`、`access_method`、`plan_fields`、`byte_reduce`、`dynamic_collection`、`dynamic_plan`、`dict_write`、`dynamic_graph`、`dynamic_cluster`），因为同一份声明无论哪个载体写的，都必须只有**一个**条目生产者与**一套**账本编排。okm-derive 是静态代码生成；okm-wire 是远程 wire 格式；okm-query/stream/graph/vector/ngram 是 core 之上的消费侧算子。两个载体是同一机制的两扇门，不是两个 crate。

### 3. aura 消费形态（ADR-0026）

- **python / steel 摊位**：`ctx.store.emit(op)` → realm 解析类型注册分配的 ns（`meta::ns_of`），经 `DynamicCollection`（okm-core，按 摊位 声明的 schema 构建）执行 op。
- **wasm（Rust 源码）摊位**：静态路径编译**进模块**——derive + `Collection`，脚本在宿主桥之上实现 `VirtualStorage`，引擎调用跨桥执行。完全体：索引、reduce、编译期校验；无 schema 数据绕行。
- 两者在同一 ns 写相同字节，数据跨载体语言可互操作。

### 4. schema 落库——meta 行与段头

表的声明随数据走。meta 行 `[ns][0x1F]` 承载该代际的 version、schema（`CollectionSchema` 字节）、capture 标志、faces 与表名（ADR-0043）；每个段头在名字与面指纹之外携带同一份 `CollectionSchema` 字节（ADR-0074 §2），所以在任何地方读到的文件——拷出目录、在另一台机器恢复——都能把载荷变成列。`DynamicCollection::open(store, ns)` 读 meta 行、编译 plan，手里没有编译期声明也能服务这张表。

早年「schema 不进键空间」裁决里的否决，作为对 schema **住在哪**的约束保留下来，而不是对**是否落库**的约束：

- **数据面保持无语义。** receiver 的职责是注入声明的 prefix 并执行字节（ADR-0010）；它从不解析 schema 记录。schema 由声明方在 attach 时写进表自己的 meta 行——receiver 把它当不透明字节托管，与任何别的行一样。
- **字节相等。** 同一声明在两个载体产出同一批字节（§1），meta 行是两个载体同样做的又一次写——attach 每 store 作证一次（ADR-0078），记录不可能在载体之间分叉。
- **名字词汇表仍是事实，不是声明。** field-name vocabulary（固定面 0x02/0x03，ADR-0012）与图的谓词词汇表（0x04/0x05，ADR-0017 §3）记录真的被写过的名字、first-seen 分配——它们不是 schema 记录，也不替代它。

参考落点是 aura 的形态：introspected schema 走摊位定义行的动态段——一个条目、原生帧、绝非 JSON 文本——与它所描述的行并列，类型的 ns 与 schema 一次读取同时解析（aura ADR-0025 meta-plane-fate + ADR-0040 段位）。

## 诚实的语义代价

- **两个载体、一个漂移面。** 字节相等是承重墙，由跨语言测试锁定；derive 改动不同步动态编解码（或反之）会无声分叉布局。bindings 的帧字节相等验收测试是防线。
- **动态模式的 schema 是运行时数据**——键宽、索引声明无编译期校验；畸形 schema 在执行时以编解码错误浮现，而非构建期。
- **键空间描述它的表，而描述有代价。** meta 行与段头使 store 自描述（ADR-0074）；代价是每次 attach、每个段多一笔写，且声明演进是一次按表迁往新代际的迁移（ADR-0075），不是对旧字节的静默重释。

## 后果

- 撤回的 okm-core 初稿已移除；动态模式的家园是 okm-core（ADR-0076），湖、日志与 bindings 直接写 core 的模块路径。README 在根文档记录双模式分工。
- aura 的 executor 工作在 core 的 `DynamicCollection` 之上推进；双载体字节契约是 ADR-0026 的依托。
