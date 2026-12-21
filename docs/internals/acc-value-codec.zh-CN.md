# acc 值编解码：schema、tag 与动态值

> **Languages:** [English](acc-value-codec.md) (primary) · [中文](acc-value-codec.zh-CN.md)

本文是机制与实现细节文档：一行 okm v2 文档如何编码成一个 acc 值——acc 的两套字节空间（值层 tag 与 schema kind 字节）、schema 树及其定义形态、schema 驱动路径上的 tag-free 单元格、经 `Spec::Dynamic` 暴露的通用值层，以及 okm 的字段名词汇表与已退役的动态段 nTLV 如何映射到它上面。决策记录：okm [ADR-0093](../adr/0093-value-encoding-v2-merged-acc-document.md)；acc ADR-0002 至 ADR-0011（`~/world/acc/docs/adr/`）。代码：`okm-core/src/v2/{types,codec,store}.rs`；格式本身是 acc v0.7.0，线上 `VERSION = 9`。

## 这一行坐在哪里

一行是主键下的一份 acc 值；`Collection::fetch` 解码它，`get_row` 在同一条解码路径上做 typed 投影（ADR-0093）。schema 不随行传输：元数据面 0x1F 有一个独立的 `acc_schema` 条目，装着序列化的 `SchemaVocab` 条目（作用域 `VocabId(1)`，条目 1 是根）；原有的 `schema` 条目仍是 `CollectionSchema` 的规范来源，供 PLAN 与导出使用。动态字段名词汇表走 okm 字段名词典面，作为 acc 的 map-key 作用域 `VocabId(2)`（schema 作用域加一），按 id 序加载。行走带外 spec API（`encode_value_with_spec` / `decode_value_with_spec`），货币是原生 `acc::Value`——存储路径上没有 `serde_json`、没有 base64（ADR-0018）。

okm 把声明字段映射成透明字节单元格：hot 字段是 `Spec::Bytes(Some(width))`，cold 字段是 `Spec::Bytes(None)`，struct 末尾加一个可选 `Spec::Dynamic` 格，名为 `__okm_dynamic__`（`schema_for`，`okm-core/src/v2/types.rs`）。没有声明 payload 字段的表根就是 `Spec::Dynamic`；它的文档就是动态 map 本身，没有包装 struct，也没有 presence bitmap。

## 两套字节空间

acc 有两套独立的一字节空间，不能混：通用值层的**值 tag**，以及 schema 值内部的 **schema kind 字节**。`TAG_SCHEMA = 0` 是值 tag；`KIND_NULL = 0`、`KIND_DYNAMIC = 6` 是 schema kind。

### 值 tag

| tag | 名称 | 载荷 |
|---|---|---|
| 0 | `TAG_SCHEMA` | 紧凑 schema 值（作为数据的 schema，用 `Spec` 解码） |
| 1 | `TAG_NULL` | 无 |
| 2 | `TAG_FALSE` | 无 |
| 3 | `TAG_TRUE` | 无 |
| 4 | `TAG_INT` | zigzag varint |
| 5 | `TAG_UINT` | 前缀单调 varint |
| 6 | `TAG_FLOAT` | f64 little-endian，8 字节 |
| 7 | `TAG_STR` | 长度 varint + UTF-8 |
| 8 | `TAG_BYTES` | 长度 varint + 原始字节（JSON 边界写作 `acc:bytes:<base64>`） |
| 9 | `TAG_ARRAY` | 元素数 varint + 带 tag 的值 |
| 10 | `TAG_MAP` | 元素数 varint + （字符串键, 带 tag 的值）对 |
| 11 | `TAG_MAP_VOCAB` | 元素数 varint + （键 id varint, 带 tag 的值）对 |

通用值解码器拒收 tag 0（"schema is a first-class acc value; decode it with Spec"）；未知 tag 直接报错，因为通用 tag 集合是封闭的。tag 随线上历史变过：v5 加了 `TAG_MAP_VOCAB`，v6 加了 `TAG_SCHEMA = 0` 并把通用 tag 整体后移一位，v8 加了 `TAG_BYTES`。

### Schema kind

| kind | 名称 | 说明 |
|---|---|---|
| 0 | null | |
| 1 | bool | |
| 2 | int | zigzag varint 单元格 |
| 3 | uint | 前缀单调 varint 单元格 |
| 4 | float | f64 LE 单元格 |
| 5 | str | 长度 varint + UTF-8 单元格 |
| 6 | dyn | 通用值层：该格写一个带 tag 的值 |
| 7 | list | 后跟一个嵌套 schema |
| 8 | map | 后跟一个嵌套 schema（字符串键） |
| 9 | struct | 字段数 varint，然后逐字段：名字长度 + UTF-8、kind 字节（bit 7 = 可选）、compound kind 跟嵌套 schema |
| 10 | ref | varint id，指向调用方持有的 schema 词表（ADR-0007） |
| 11 | bytes | 宽度码 varint：`0` = 变长（单元格带长度前缀），`n+1` = 定宽 `n` 个原始字节 |

schema 树上强制执行的限制：嵌套深度 64（`MAX_DEPTH`）、同一 struct 内重复字段名拒收、每个 struct 最多 64 个可选字段（presence bitmap 是 `u64`）。嵌套 schema 是有限树，不是引用图——递归类型不可表达；kind 10 的 ref 展开后是有限树。

### varint

整个格式共用一种无符号 varint（ADR-0011，也是 okm 的 `VarInt<T>` 布局）：宽度 `w` 为 1..=9 字节，由首字节的前导 1 给出（`w-1` 个 1 后接 0 终止；`w = 9` 是 `0xFF` 后接完整 8 字节大端 `u64`）。载荷在宽度内为大端；到 `w = 8` 为止与 LEB128 的范围一致，`w = 9` 覆盖全部 64 位。`128 = [0x80, 0x80]`、`1000 = [0x83, 0xE8]`、`u64::MAX` 是 `0xFF` 开头的 9 字节。非最小宽度拒收（`Error::OverlongVarint`）。ZigZag 先把有符号值映射为无符号，再走同一布局。

## schema 树与定义形态

`Spec` 永远是一棵自包含的树。线上类型不出现名字：根 schema 内联写出，嵌套的 `Spec::Struct` 可以直接作为字段类型（kind 9）、放在 list（kind 7）或 map（kind 8）里面，或作为可选字段——普通嵌套 struct 不需要套一层 list/map。`TypedRecords` 另外要求顶层 schema 是 `struct`；带外 spec API 接受任意根，包括 `Spec::Dynamic`。

"事先定义好"是调用方一侧的行为，不是线上特性：调用方在代码里构造一次 `Spec`，或存到带外位置，在 encode/decode 时传入——okm 把根按表存一次在元数据面 `acc_schema` 里。同一棵树内复用，可以用调用方声明的 `SchemaVocab` 把 varint id 映射到 compound `Spec` 树：`Spec::encode_with_schema_vocab` 根保持内联，只把匹配表项的嵌套 compound 节点替换成 2 字节 ref（`0x0a + varint id`，可选是 `0x8a + varint id`）；解码器在任意位置解析 ref，并接受外来生产者写的根 ref（ADR-0007）。ref 需要已声明的作用域；schema 词表与 map 键词表是两个命名空间。全内联仍是完全自描述的形态，两种形态都表达不了递归。

形状可变的场景，不是靠"在某个字段上临时内联一个 struct 定义"来表达的：根 schema 对整批或整张表固定。逐行变化用 `Spec::Dynamic` 格（schema 记录 `dyn`，每个值自带 tag）。逐表变化则是每张表各有自己的根 `Spec`。

## schema 驱动路径上的 tag-free 单元格

schema 声明了类型之后，单元格不带逐格类型 tag；定宽单元格连长度也不带。

| kind | 单元格编码 |
|---|---|
| null | 不写字节 |
| bool | 1 字节 |
| int | zigzag varint |
| uint | 前缀单调 varint |
| float | 8 字节 f64 LE |
| str | 长度 varint + UTF-8 |
| bytes 定宽 `Some(n)` | 恰好 `n` 个原始字节，无长度、无 tag |
| bytes 变长 `None` | 长度 varint + 原始字节 |
| list | 元素数 varint + 各元素单元格（按元素 schema 递归） |
| map | 元素数 varint + （字符串键编码, 值单元格）对 |
| struct | 有可选字段时先写 presence bitmap，然后按声明序写必填格和有值的可选格 |
| dynamic | 一个通用带 tag 值 |

presence bitmap 占 `ceil(optional_fields / 8)` 字节，LSB 在前，只覆盖该 struct 的可选字段；缺席的可选字段不写字节。存在性就是键存在性：可选字段存在当且仅当对象里有这个键；键存在而值为 `null` 是一个值，只有 `null`/`dyn` spec 允许。嵌套 struct 每一层各有自己的 presence bitmap。未知键、缺必填键、类型不符的格都是编码期错误。

okm 的声明字段全是 `Spec::Bytes` 格，所以线上每个声明格要么是无 tag 无长度的裸字节（定宽），要么只有长度前缀（cold 字段）。这些格的具体字节语义是 okm 的扩展：`okm-core/src/v2/types.rs` 把 `u32` 编码成 4 字节 BE、`String` 编码成 UTF-8 等等；acc 从不解释 `Bytes` 载荷。okm 混合表的 schema 总是含可选的 `__okm_dynamic__` 字段，所以这类行开头是 1 字节 presence bitmap（随后是必填声明格，最后在位的动态格）；dynamic-only 根没有 bitmap，直接从动态 map 开始，首字节是 `TAG_MAP_VOCAB`（`0x0B`）。

## 通用值层与 Dynamic

`Spec::Dynamic` 是 schema kind 6——schema 节点，不是值 tag。它的含义是"这个位置放一个通用带 tag 值"；格里没有内嵌 schema（而且 `decode_value` 拒收 `TAG_SCHEMA`，schema 值不能出现在通用值的位置）。`Dynamic` 是普通节点：可作 struct 字段（必填或可选）、list/map 元素、或根（okm 的 dynamic-only 表）。在 `Dynamic` map 里，每一层嵌套 map 共用调用方的 `Vocab` 作用域：键在 `TAG_MAP_VOCAB` 下写成 varint id（id 从 1 起，0 非法），而内联名字的 map（`TAG_MAP`）在同一个值里仍然合法；嵌套 list 和 map 在同一作用域下递归（ADR-0003、ADR-0010）。未知 id 和缺作用域都是错误；作用域配对是调用方的契约。

okm 适配器（`okm-core/src/v2/codec.rs`）把 `Variant` 映射到 acc 原生值：无符号变体变 `Value::Uint`（读回是 `U64`），有符号变 `Value::Int`/`I64`，`Bytes` 保持原始字节，`Map` 变成按插入序的 acc map，`Array` 变成 `Value::List`，非有限浮点拒收。在 acc 原生模型里动态 map 的键是字符串；在 okm 的 `Vocab` 作用域下，它们在线上解析为 id。

## 旧 nTLV（"map 就是一条 nTLV 列表"）还剩下什么

退役的 okm 动态段（slot `0x01`）在 layout v3 定型为块表（ADR-0057、ADR-0060）：

```text
value = toc_len u16 BE | blocks | values
block = count varint | entry*
entry = id varint | head u8 | body        (leaf；body 跟在 head 后)
      | id varint | head u8               (composite：bit 7 置位，拥有下一个 block)
head  = bit 7 composite | bits 6..4 len (0..6 内联，7 = varint 转义) | bits 3..0 type
type  = 0 UInt, 1 F64, 2 Str, 3 Bytes, 4 Bool, 5 Null, 6 Array, 7 Obj, 8 Int
```

在那里 map **就是**一条 nTLV 列表：一串 `(id, type, len, value)` 条目，结构信息活在值里而不是每份文档的 schema 里；数组是 `id = 0` 的条目（id 从 1 起）；写出顺序是写者的队列顺序；composite 没有长度，由下一个 block 的 `count` 界定；head 的 bit 7 标记"拥有下一个 block"的条目，所以未知类型仍可跳过。okm v2 把整个 slot 退役了（ADR-0093）。

acc 不保留"map 是 nTLV 列表"这条类型规则。map 有自己的 tag（`TAG_MAP = 10` 字符串键，`TAG_MAP_VOCAB = 11` 键 id）并且带元素数；array 是 tag 9，带元素数但不带键；schema 路径上的 struct 是按位次的，完全没有 id。留下来的是字节层面：`TAG_MAP_VOCAB` 的条目是 `[key id varint][带 tag 的值]` 对，按列表走——也就是旧的带键条目列表，去掉了逐条目长度、composite 位和 `id = 0`。okm 的字段名词典仍是持有 id 的表，只是现在装进 acc 的 `Vocab` 作用域，而不是在段编解码器内部读取。

另一个 crate 保留了另一种 nTLV：`okm-series`（ADR-0046）的 body 是 `[tag varint][kind u8][payload]`，由记录长度定界，kind 为 `0 Bytes, 1 Str, 2 U64, 3 I64, 4 F64`，字符串字典分档用 kind `16 + k`；那既不是退役的动态段，也不是 acc。

## 两种设计的对比：嵌套方式与独立帧长

### 嵌套方式

退役的 okm 段把一个值分成两个区域：连续的块表（所有条目头）和值区。块按宽度优先排列：走块时遇到的第 j 个 composite 条目拥有第 j+1 块；一个块的值基址是它之前所有叶子长度的总和，所以不存偏移。读者按序走块；要到达嵌套块必须走过它之前的块，而每个条目都能在不理解类型的前提下自定界（叶子靠长度，composite 靠块 `count`）。深度上限用写读两侧共享的一个 `MAX_DEPTH` 常量（`TooDeep`）。

acc 没有第二个区域：嵌套是单条字节流里的深度优先。容器是 tag + 元素数，后面紧跟内联的子节点字节；子节点靠自己的 tag 自定界（它自己的载荷长度、varint、定宽或元素数），所以解码是以 `MAX_DEPTH = 64` 为界的、tag 驱动的递归遍历。不理解的东西无法跳过：未知 tag 是错误，而不是可跳过的跨度。acc 换来的是子树的局部性（嵌套值连续，可以作为 `acc::Value` 树自底向上构造）、所有 schema 与值共用一套读者，以及 schema 路径上的根级字段随机访问（`field_span` / `decode_field` / `replace_field`，ADR-0009）——它来自 schema 的声明序与单元格宽度，而不是线上的偏移。通用（`Dynamic`）值没有这种 span，走整值编解码。

| | okm 动态段 v3（已退役） | acc 通用值层 |
|---|---|---|
| 结构区域 | 块表 + 值区 | 一条流，无表 |
| 子节点顺序 | 宽度优先（composite 拥有下一块） | 深度优先（子字节内联在父里） |
| 到达嵌套值 | 走过前面的块、累加叶子长度 | 按元素数走过兄弟条目 |
| 跳过未知类型 | 可以（composite 位 + 长度） | 不可以——tag 封闭，未知 tag 是错误 |
| 数组与 map | 都是条目；数组 = `id 0` | tag 不同（9 与 10/11），各带元素数 |
| 随机访问 | 无；块表的收益是头部局部性 | schema 路径：顶层 struct 字段 span；通用值：无 |
| 深度上限 | `MAX_DEPTH`，写读共享 | `MAX_DEPTH = 64` |
| 读者 | 在 (表, 值) 上的块遍历器 | tag 驱动的递归读者 |

### 独立帧长

旧段给每个叶子条目存了长度（head 字节里 3 位，到 7 或以上转义成 varint；定宽的 `Bool`/`Null`/`F64` 不用，类型就是长度）。composite 没有长度：由块的 `count` 界定。存下来的长度换来三件事——未知类型可以跳过（`pos += len`）、逐条目可检测截断、读者能只靠头部算术到达第 k 个字段而不解码 body。代价是长度字段占的字节数（以及写侧的一次尺寸计算，或预留/回填字节）。

acc 在任何地方都不存独立帧长。每种 kind 按自己的规则自定界：`str`/`bytes` 带自己的载荷长度 varint，容器带元素数，varint 在首字节带宽度，定宽标量宽度已知，`null`/`bool` 没有载荷。这笔交易是明文的：逐值头部字节更少，没有可能与 body 不一致的长度；换来的是子树不遍历就无法跳过、未知 tag 必须拒绝而不是忽略、新增通用 kind 意味着新增 tag 并升线上版本（tag 集合封闭），截断由遍历读尽字节来报告（加上非最小 varint 拒收），而不是由存储的长度检查来报告。元素数仍要求写头部时知道元素个数——不知道个数的流式写者必须缓冲子节点，这与旧的存长度是同一个约束。

### 值 tag 为什么占一整字节

旧的 okm head 字节确实把 4 位 type 与 3 位 len 和一个 composite 位拼在一起（ADR-0060），所以原则上可以拼——但那是在 acc 不具备的约束下。acc 通用值层里，紧跟 tag 的载荷首字节对 `int`、`uint`、`str`、`bytes`、`array`、`map` 来说被前缀单调 varint 占着（宽度 1..9；`u64::MAX` 以 `0xFF` 开头，八位全是宽度），`float` 以原始尾数位开头，`null`/`bool` 根本没有载荷。4 位 tag 无法共用那个字节，除非把统一 varint 换成第二套长度编码（CBOR 式 head 字节）。tag 集合也已占用 16 个值中的 12 个，并且长过三次（v5、v6、v8）；带 tag 的格也不是热路径——schema 驱动的行按设计是 tag-free 的。整字节 tag 让规则保持统一：读一字节、分派、然后原样读载荷自己的编码。

## 字节示例

`struct { slot: str, price: uint }` 的 schema 值（共 16 字节；ADR-0006 之前作为通用 map 是 58 字节）：

```text
00            TAG_SCHEMA
09            struct
02            两个字段
04 "slot"     字段名
05            str
05 "price"    字段名
03            uint
```

单元格与条目：

```text
tag-free 声明 str 格          [len varint][UTF-8]                      (无 tag)
tag-free 定宽 bytes 格        [n 个原始字节]                            (无 tag、无长度)
dynamic str 格                [07][len varint][UTF-8]                  (tag + 长度 + 值)
dynamic map（一个 str 条目）   [0B][01][01][07][03]"abc"                (map tag、元素数 1、键 id 1、str "abc")
okm 混合表行                  [presence 1 字节][声明 Bytes 格...][可选 dyn 格]
```

最后一行里 presence 字节覆盖唯一的可选字段 `__okm_dynamic__`；bit 0 置位表示动态格跟在声明格后面，是一个 `TAG_MAP_VOCAB` map；清零表示这行只有静态数据，在声明格后结束。

## 层边界

acc 拥有 schema 语法、值 tag、tag-free 单元格、`Dynamic`、varint 与词表机制；okm 的类型扩展（`okm-core/src/v2/types.rs`）拥有所有 okm 专属映射（`FieldType` ↔ `Spec::Bytes` 宽度、`Variant` ↔ `acc::Value`）及自己的 schema 投影。新增一个 okm 字段类型停在 okm；改通用 schema/值格式停在 acc。JSON 形状的描述符树（`Spec::to_value`）与 JSON Schema（ADR-0004）只是交换形态，JSON/base64 货币只存在于这些边界上，从不在存储路径上（ADR-0018）。
