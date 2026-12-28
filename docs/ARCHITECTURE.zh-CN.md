# ARCHITECTURE — 双层声明机器

OKM 是 KV 对标 ORM 的范式。本文解释它的中心机制：一个 Rust struct 声明如何变成 KV 字节，以及实现为什么拆成现在这样。规范性建模指南见[建模指南](MODELING.zh-CN.md)；设计决策见 [docs/adr/](adr/)。（英文版为主文档：[ARCHITECTURE.md](ARCHITECTURE.md)。）

## 双层：编译期展开 + 常量表

OKM 的每个特性都跨两层，这个拆分是刻意的：

**第一层——derive 展开（热路径）**。derive 宏（`KeyEncode`、`DocumentEncode`、`GraphEncode`）把 struct 声明展开成**直接的字节操作代码**——key 编码、访问方法字段编解码、`to_map`/`try_from_map` 桥。行值本身是每条目一份 acc wire 11 文档：声明字段投影到 acc 原生 schema kind，动态半是 struct 的开放根 variant segment，wire 编码由 acc 自己拥有（ADR-0093；acc `docs/internals/wire-format.md`）。

**第二层——常量表（其余一切）**。与编码代码一起，derive 向类型上发射**关联常量**——`PAYLOAD_FIELDS`（每字段的名字与宽度）、`FIELDS`（带类型的字段描述符）、`HOT_WIDTH`、`NS_PREFIX`、每个访问方法的 `SLOT`、`DEFAULTS`、`FIELD_CONTRACTS`。这些常量是**反射面**：一切非热路径的东西读它们，而不是重新推导声明。

```text
#[derive(DocumentEncode)]
#[ok_ns(9)]
#[ok_index(by_a { fields(x) })]
struct User { x: u32, name: String }
        │ derive
        ▼
第一层（代码）                      第二层（常量）
payload map + acc wire 11 编码         FIELDS: [FieldDesc(..), ..]
decode_payload()                   FIELDS: [FieldDesc; 2]
index_entries()                    HOT_WIDTH: 4
__okm_encode_named()               NS_PREFIX: [0,9]
        │                          by_a::SLOT: 0x4001
        ▼                          DEFAULTS / FIELD_CONTRACTS
Collection::put/get/scan ───────── 两层在此汇合
        │
VirtualStorage (ephemeral / Fjall / redb / slatedb)
```

**为什么这个拆分重要**：声明的消费者——schema 导出（`CollectionSchema::of`）、动态 reader（在 core 里）、Arrow/Parquet 桥、快照工具——需要的是 schema 的**知识**，不是它的**代码**。它们读常量。加一个消费者永远不需要碰 derive；加一个字段只需要 derive 知道多发射一条常量项。两层独立扩展，仅由 `Document` trait 的关联项耦合。

这也是动态模式能存在的原因：`CollectionSchema`（从常量组装而来）是 schema 的完整、可序列化描述——Python 与 Steel 绑定从它构建 collection，全程不出现任何 Rust 类型。

## 模块布局

```text
okm-core/src/
├── model/      面向声明的核心——key 编解码、Document trait 与 Collection、
│               Graph、索引、前导面、reduce、schema 导出、acc schema 投影、
│               包装类型（wrappers/）
├── engine/     KV 引擎边界——VirtualStorage 及其适配器：ephemeral（默认）、
│               Fjall、redb、远程嵌套。引擎专属的东西全部在此模块之后；
│               model 层只见 trait。
├── changelog/  捕获与导出——每表日志、迁移、owner 租约
├── testing.rs  TestStore——引擎矩阵（ephemeral / fjall / redb）
└── subscribe   写路径事件发射（跨切面，留顶层）

okm-async/src/  异步镜像——SlatedbStore / SlatedbSync、WireClient，
                以及加上 slatedb 臂的 TestStore
okm-lake/src/   对外导出——Arrow/Parquet 列式桥（bridge.rs）与快照工具；
                只读第二层常量
```

依赖方向单向：`model` 永远不点名引擎；湖桥（`okm-lake`）永远不计算模型——它读第二层常量并格式化。

## key 语法

所有 key 共享一套头部纪律：

```text
[ (0xFF part 1B) ][ ns 2B BE ][ slot 1B（固定面） | 2B（计数族） ][ 身份 / 字段 ... ]
```

- **ns**（u16 BE）：集合的身份，在 document 上声明一次（`#[ok_ns]`），16 位全空间由所有条目种类共享。
- **slot**：首字节决定它自己的宽度。高半字节为 0 → 一字节，一个固定面，动态槽退役后从 0x00 紧凑排列：主表 0x00、字段名词汇表 0x01/0x02、谓词词汇表 0x03/0x04、图面 0x05–0x08、簇类型词汇表 0x09/0x0A、簇面 0x0B–0x0E、句柄登记册 0x0F/0x10、点簇面 0x11/0x12、簇游标 0x13、保留 0x14–0x1D、Extension 0x1E、表元信息 0x1F。否则 → 两字节：高半字节是族号，其余是 12 位计数（词表 0x2nnn/0x3nnn、声明索引 0x4nnn、reduce 0x5nnn、前导面 0x6nnn）。定界是关于字节自身的事实、不是查表——这正是按族拼前缀扫描仍然精确的原因（ADR-0030；取代 ADR-0016 的段表）。
- **身份尾段**：永远是主键编码（全长或声明的截断），所以每条派生条目都可逆回它的源文档。

前导面是唯一条段不取自载荷的条目种类：`0x6nnn`，段从**键自己的编码**里切出（ADR-0054），所以身份顺序不可能与它所排序的键漂移，重建也不需要解码。多对多关系不需要独立载体——它就是以那对身份为键的行，每个读方向一张面（ADR-0051）。

## wire 纪律

所有变长框架使用同一套编解码——前缀单调 varint（`wrappers/wire.rs`，P1/P2）：字节比较等于数值比较，所以 `VarInt<T>` 合法进入索引段。行值是每条目一份 acc wire 11 文档：声明字段使用 acc 原生 schema kind（整数、字符串、字节、wrapper），动态名字在开放根 variant segment 上以字段名词汇表作为 acc map-key scope。

## derive 不做什么

- 无 I/O。每个生成的函数都是纯字节进字节出。
- 无引擎知识。`Collection<S, K, R>` 在拼装点绑定引擎；derive 无法命名一个引擎。
- 无运行期注册表。"声明即注册表"——索引 slot、合同、默认值都是常量，编译期读取或一次性组装进 `CollectionSchema`。

## 后续方向

PLAN 追踪开放工作——每条 deferred 项都写明了什么条件会重新打开它。ADR 系列记录了上述每个决策为什么如此——ADR-0002（ns 词汇表）、ADR-0005（索引 slot）、ADR-0012（对象模型 + 词汇表）、ADR-0015/0016（关系 + 条目头）、ADR-0030（slot 的两种形态：固定面 / 计数族）。
