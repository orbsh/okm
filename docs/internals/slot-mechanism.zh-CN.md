# Slot 机制：派生条目的命名空间内分派

> **Languages:** [English](slot-mechanism.md) (primary) · [中文](slot-mechanism.zh-CN.md)

本文是机制与实现细节文档：slot 如何把派生条目分派进 2 字节命名空间、约束是什么、为什么这样设计。建模纪律见[建模指南](../MODELING.zh-CN.md)；决策记录见 [ADR-0005](../adr/0005-secondary-index-slots.md)、[ADR-0016](../adr/0016-four-byte-head-and-slot-segments.zh-CN.md)（条目头加宽，其固定面部分已被取代）、[ADR-0030](../adr/0030-slot-fixed-faces-and-counting-families.zh-CN.md)（现行分配：固定面一字节、不带计数位，只有计数族携带 2 字节 slot）。

## 条目布局

每张集合的条目有两种形态，由 slot 的首字节决定：

```text
固定面    [ ns 2B BE ][ slot 0x00–0x1F ]                             value = TLV payload（主表）
计数族    [ ns 2B BE ][ slot 0x4nnn ][ 索引字段 ][ 主键前缀 ]         value = includes TLV（声明索引）
```

判别符 = 2 字节命名空间 + slot：ns 段划整个集合，而 slot 的首字节要么界定 slot（小于 `0x20`——固定面，一张面一个号），要么在高半字节携带族号、其余位是 12 位计数。全层级 key 布局见[key 布局](key-layout.zh-CN.md)；本篇只展开 slot 这一级。`#[ok_ns]` 回归"一个集合一个号"的最清洁语义——集合的 ns 分配与派生条目数量彻底无关（ADR-0005）。

## slot 分配

`SLOT` 是编译期常量。固定面的 slot 就是它的那一个字节（主表 = `0x00`，`PRIMARY_SLOT`；动态段 `0x01`；字段名词汇表两个方向 `0x02`/`0x03`；谓词词汇表 `0x04`/`0x05`；图与簇的各面 `0x06`–`0x0F`；句柄登记册 `0x10`/`0x11`；节点-簇面 `0x12`/`0x13`；`0x1E` 是 Extension、`0x1F` 是表元信息——整条带子的号码在 `okm-core/src/model/layout.rs`，机制见[key 布局](key-layout.zh-CN.md)）。计数族的 slot 是族号加上按**声明序**分配的计数——声明索引族的族号是 `0x4`，所以第 1 条 `#[ok_index]` 是 `0x4001`，第 2 条是 `0x4002`，……

计数族按声明序从族空间底部往上排：词汇表占 `0x2`（label → id）与 `0x3`（id → label），每本词表共用一个计数；声明索引 `0x4`；reduce `0x5`；前导面 `0x6`。编号是布局里的位置，不是兼容偏移：布局变更是按表迁移（ADR-0075），所以任何族都不需要绕开旧编号。

```text
#[ok_ns(9)]
struct User { ... }
#[ok_index(by_a ...)]   →  SLOT=0x4001，entry 头 = [0,9,0x40,0x01]
#[ok_index(by_b ...)]   →  SLOT=0x4002，entry 头 = [0,9,0x40,0x02]
```

reduce 走族 0x5、前导面走族 0x6，各自独立的计数器（ADR-0016 取消了 reduce 续接索引计数器的旧耦合）。表间隔离由 ns 词汇表（ADR-0002）手动分配保证；slot 只负责**集合内**隔离。单集合上限是 4095 条索引、4095 条 reduce、4095 张前导面（12 位计数，0 号保留）——超限是编译期事实（序号溢出），不是运行期风险。

## 编译期锁定的东西

泛型参数 `I: KvIndex` 在编译期给扫描路径带来三样静态信息，运行期零查找：

- `SLOT`：计数族是扫描前缀的第 3–4 字节（`[ns 2B][slot 2B]` 头）；固定面只占第 3 字节；
- 索引字段段宽度：`encode_named` 按声明序把 payload 字段编码成 BE 字节，宽度由 `KeyEncode`/字段类型算术决定；
- 主键前缀宽度：`key_prefix_width()`——`KEY_PREFIX` 为空时取 `KEY_LEN`（全长主键），截断时取命名子集的累计宽度。

运行期只做三件事：拼前缀（`entry_prefix`）、引擎范围扫（`scan_suffix`）、按已知宽度从条目 key 尾段切出主键编码并解码。

## Append-only 纪律

SLOT 依赖声明序意味着**索引声明序列是持久化契约**：

- 只能尾部追加。中途插入会让其后所有索引的 slot 漂移；已落库条目留在旧 slot 位，`scan::<I>` 换了前缀后返回空结果——静默错误。
- **不允许直接删除声明**——位置编号下删除中间声明会让其后所有 slot 前移，新写入落到前一位声明的存量条目上（静默损坏，与被否决的加法推导同类）。下线一条索引的正确路径是 `deprecated` 标记：`#[ok_index(by_old { … }, deprecated)]` 保留 slot 占位、不生成任何写入/扫描面；历史存量条目由 `Collection::prune_deprecated_slots()` 显式清除（按 `[ns][deprecated slot]` 前缀扫删，幂等，返回删除数）。
- 回填是显式的：尾部追加的新索引只对之后写入的文档生效；存量文档只有 `Collection::rebuild_faces` 扫过并重新推导时才补条目。

重排等价于换布局：按表迁移（ADR-0075），没有原地改序的路径。

## 否决

- **加法推导**（`index_ns = table_ns + SLOT`，省掉 slot 字节）。表的 ns 分配会不再自洽：分配一个 ns 必须为未来会加的索引预留余量，加索引可能撞进下一张表的段——而且静默，因为两张表的段重叠后 scan 照常返回，只是读到对方条目。slot 独占一个字节，正是为了让 ns 分配保持「一张表一个号」（ADR-0005）。
- **把 slot 塞进 ns 字节**（位拼接，或 `ns << 4 | slot`）。它把索引上限锁死在 15、ns 空间砍半，并带着与加法推导同样的「撞进下一张表」失败。