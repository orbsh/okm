# ADR-0024: reduce 钩子接收解码后的 key——fold(acc, key, item)

> **Languages:** [English](0024-reduce-hooks-receive-the-key.md)（主文档） · [中文](0024-reduce-hooks-receive-the-key.zh-CN.md)

**状态**：已接受（2026-09-22）；已实现——reduce 条目的键是 `[ns 2B][slot 2B][group 段]`，
group 字段由键或 payload 解析，所以钩子拿得到键是构造性的。key 侧量问题由本 ADR 解决；
ADR-0023 的预置组合子在其上按名聚合 key 字段。

## 背景

本 ADR 取代的 reduce 钩子契约是 `fold(acc: &mut Acc, item: &Self::Document)`——累加器只折叠 **payload 字段**，分组段（GROUP）同样由 payload 字段经 named-field walk 编码。主键（`Key`）对钩子不可见。

第一个生产消费者（aura 的 state 表，ADR-0018 step 2）正面撞上这个约束：被聚合的量——每 type 的 proxy-id watermark（id 分配用）——住在 **key** 里（`InstanceStateKey { type_id, instance_id }`）。fold 看不见 key，payload 只好带一个镜像字段（`instance_id` 写两处：key 一份、payload 一份），reduce 实际聚合的是镜像。三个代价：一个值两个真相源、冗余字节、一条读侧规则（「寻址走 key，payload 那份只是给钩子看的」）。

### key 本来就在手上，本来就是解码后的

钩子链路从不缺 key：

- 写侧每个调用点（`Collection::put` / `purge` / `upsert_with`）调的都是
  `R::__okm_apply_reduces(store, key, document, ns_prefix, add)`——生成钩子的签名里**本来就有** `_key: &Self::Key`，只是 derive 没有把它继续传给 fold。
- 那一刻的 key 是**调用方手上的解码后类型化引用**（`put(key: &K, ..)` 自己的入参），不是裸字节。`Key::decode` 只在 index 一侧使用（从 entry 尾字节还原 key）；reduce 写路径不在那条路上。

所以「把 key 传给 fold」= 把一个已有的对象引用多传一层——零序列化、零解码、零拷贝。item 本来就是未序列化对象的引用（`&Document`）；key 以同一形态加入（`&Key`）。

### group 字节引用 key 字段不需要新编码

`KvIndex` 已经定义了双源 named walk：`encode_named(key, document, names, buf)`——index 的 `fields()`/`includes()` 本来就可以引用 key **或** payload 字段，按来源各自编码。把 GROUP 放宽到 key 字段，等于把每个声明名路由到它来源的编码器——index 层的字节布局就是参照，dynamic 侧的 `BoundReduce::group_bytes`（`okm-core/src/model/byte_reduce.rs`）施加同一条规则。

## 决策

**`ReduceLogic` 的钩子接收解码后的 key 类型化引用：`fold(acc: &mut Acc, key: &Self::Key, item: &Self::Document)`，unfold 同。GROUP 声明可以引用 key 字段；每个 group 字段从自己的来源编码（key 走 `KeyEncode`，payload 走 payload walk）——即复用 `KvIndex::encode_named` 的双源规则。**

- **每个点都是引用，不是字节。** 写路径本就持有 `&Key` 与 `&Document`；钩子改动是一次参数传递，绝不是解码。（`Key::decode` 仍然只属于 index 扫描侧。）dynamic 孪生侧同样传解码形态：document 是 `&Dict`，key 是按 schema 解码出的 key 字段 map（`ByteReduce::fold(&self, acc, key: &Dict, document: &Dict)`）——绝不向宿主语言 callable 递交字节。
- **GROUP 名称解析是双源的，且 KEY 优先。** `#[ok_reduce(Logic { group(a, b) })]` 可命名 key 和 payload 字段。名字同时存在于两源时从 key 编码。这条规则是**消解**而不是编译错误，因为 key 结构体由另一次宏展开派生：DocumentEncode derive 在编译期看不到 key 字段名。解析落在生成的 `__okm_encode_group_named` walk（key 名按 FIELD_WIDTHS 偏移切 key 的完整编码；payload 名从 document 编码；两源都不认识的名字 panic），dynamic 侧的 `group_bytes` 施加同一规则。字节兼容性：group 段的布局规则不变——声明名按序、每字段定宽 BE 编码；唯一差别是每个名字的 ENCODER。
- **累加器形状零改动。** `ReduceCodec` 的 wire（定宽 BE、`Vec<u8>` 逃生口）不被本 ADR 触碰；ADR-0023 的预置组合子按名声明聚合字段，这个名字现在可以是 key 字段——标准形状下的镜像字段模式就此消失，无需组合子层面任何特例。
- **exactly-once 不变。** fold 仍在同一引擎锁内读-改-写里、由同一批调用点喂；多传一个已有的引用不改变原子性表面（ADR-0008 的不变量关于状态可见性，不是签名）。

## 诚实的语义代价

- **每个 `ReduceLogic` impl 的签名 breaking。** 仓库内：`reduce_test.rs`（`AuthorStats`）、`subscribe_common.rs`（`CounterTotals`）、aura 的 `MaxInstanceId`——机械地加一个 key 参数；迁移说明进 changelog。reduce 的仓外用户（该特性尚年轻）付同样的一次性改名。
- **dynamic 的 `ByteReduce` trait 同一形状**（`fold(&self, acc, key, document)`）：dynamic 的 key 形态是 schema 驱动解码出的 key 字段 map，不是裸字节，宿主语言 callable 看到的是统一的对象模型。Python `add_reduce` 的 callable 同版加 key 参数。
- **歧义确定性地消解到 key。** 备选（payload 静默获胜）会让 group 编码依赖被遮蔽的名字——与文档 get 路径对 declared/dynamic 冲突的记载同类陷阱。KEY 优先是两侧（typed walk 与 dynamic `group_bytes`）的一条规则，与 dynamic schema 已有的遮蔽方向一致。代价：被同名 key 字段遮蔽的 payload 字段不会按它的 payload 含义被聚合——声明处看到的是 key 的编码，schema 是这件事可见的地方。
- **`scan_reduces` 返回 group 段，不解码 key。** 由 key 字段构成的 group 段调用方可自行解码（字段宽度在 schema 里），但读侧助手不返还类型化 key——那个便利若需要，是独立后续，不夹带进签名变更。

## Consequences

- 镜像字段模式退役：被聚合的量住在它该在的地方（key），单一真相源，钩子可见的重复消失。
- ADR-0023 的组合子按名聚合 key 字段（`#[ok_reduce(HighWater(instance_id) { group(type_id) })]` 形状的用法）——aura 手写的 `MaxInstanceId` 收缩为一条预置声明。
- 钩子签名在 reduce 采用尚年轻时到达它的终态；再晚会倍增迁移成本。
- 实现：okm-core trait + derive 透传 + 双源 group walk（生成的 `__okm_encode_group_named`；schema.rs 不做仅 payload 的校验，因为 key 字段在那个展开点不可见）+ dynamic `ReduceSpec`/`BoundReduce` 与 Python callable 签名；测试扩展 `reduce_test.rs`（key 字段 group、key 字段 fold）与 dynamic 语义测试；文档过 INTEGRATION/MODELING。wire 格式、slot 分配、entry 布局零改动。
