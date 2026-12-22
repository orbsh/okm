# 093 — 值编码 v2：一个合并的 acc 文档

**状态：** Accepted（2026-12-21）——已合入 `main`（`v0.5.x`）；`v0.6.0` 跟随 acc wire `VERSION = 10`（ADR-0014 存储优先值模型）：声明字段投影到 acc 原生 schema kind，动态半是 struct 的开放根 variant segment，wire 编码由 acc 拥有。见 [acc wire-format](https://github.com/orbsh/acc/blob/main/docs/internals/wire-format.md)。

## 背景

okm 的键空间编码保持 okm 自己的：`[ns][slot]...`、固定面、前缀/范围序和所有派生面都不动。值侧目前有两套编码：声明字段是槽 0 的 `[hot][cold TLV]`，动态段是槽 1 的块表。acc 后续的裁决（schema 是带 tag 的紧凑值、schema 词表引用、透明 bytes、保序 map）让单一 schema 驱动的值格式变得可行：一份文档 = 一个 acc 值，表 schema 存在元数据面，而不是每行一份。

用户定下的方向：值用 acc，元数据面不动并承载 acc schema 词表，PLAN 仍从 `CollectionSchema` 生成，静态段和动态段合并成一份文档 API（不要求语义兼容；性能不能明显退化）。不要在 acc 里加扩展类型——透明 bytes 由 okm 解释即可覆盖 okm 专用类型，acc 核心交换保持自描述。

原来的双槽拆分（槽 0 的 `[hot][cold TLV]` + 槽 1 的动态块表）是因为当时没有一个同时优化静态和动态数据的格式而走的歪路。**把一份文档的数据拆到多个 slot 是坑，必须作为规则拒绝：需要分离数据时用副表，不要用第二个 slot。** acc 有了透明 bytes、schema 词表、保序 map 和原生值编解码之后，合并文档已经可行，所以拆分布局直接退役、不往前带。`v2` 分支是确定的版本线：tag 直接从 0.3 跳到 `0.5.x`，旧代码在合并到 `main` 的过程中清除。

## 决定

1. **每份文档一个 acc 值。** acc schema 从 `CollectionSchema` 导出：声明字段投影到 acc v10 原生 schema kind（`U8..U64`、`Str`、`Bytes`、`FixedBytes`、`Vocab`、`Quant`、`Offset`、`Uuid4/7`、`Vint`；`Vector` 暂时是 okm 不透明 `Bytes` cell），动态半走开放 struct 的根 variant segment。两个旧存储槽合并：键仍是 `[ns][primary slot][okm key]`，整份文档住在主值里，不再写槽 0x01。
**帧位置。** 布局代际的奇偶不在值里：它是键地址第一个 ns 字节的高位（`[ns_with_parity][slot]...`，ADR-0075），表的 `version` 字节住在元数据面值 map 里。行值没有 okm 头、长度或版本字节，也没有 acc 帧版本字节（acc `VERSION = 8` 只起于带帧消息的首字节）；存储值直接从 acc 行编码开始。

2. **元数据面承载 acc schema 词表。** 面 `0x1F` 保留自己的 `name → bytes` map 和已有名字（`version`、`faces`、`table`、`schema`），新增 `acc_schema` 条目放序列化的 acc schema 词表（`SchemaVocab` 条目）；`schema` 仍是 PLAN/导出的规范 `CollectionSchema` 来源。行里不带 schema 字节（`decode_with_spec` / `encode_with_spec` 带外 API）。
3. **原生 acc kind；编码归 acc。** okm 把声明的 `FieldType` 映射到 acc 原生 `Spec` kind，并把逻辑 `Variant` 转成/转出 `acc::Value`；定宽大端整数、vint、Quant/Offset 算术、UTF-8 和字节帧由 acc 负责。okm 保留 acc 不建模的语义（`Vector` 帧、字段名词汇表、索引、reduce、PLAN）。
4. **动态半边走 acc。** 动态格是 acc 的 `Dynamic` 值；名字把 okm 字段名词典当作 acc 的 map 键词表作用域；值通过原生 `acc::Value` 编解码用 acc 核心类型（Bool/Int/Uint/Float/Str/Bytes/Null/List/Map），正常路径不经 JSON、不用 base64（`acc:bytes:<base64>` 只属于 JSON 交换边界）。map 保持插入顺序。旧块表布局不进入 v2。
5. **合并后的 API 语义。** `v2::encode_document` / `decode_document` 收发一个扁平 `Dict`：声明字段按 schema 顺序，随后动态字段按插入顺序。缺失的冷字段编码前取 okm 默认值。单门就是目的：两个门（`get_row` 对动态段）是给使用者的负担，真正混合的工作负载用副表解决。整值重写被接受；门槛是静态-only、动态-only、混合路径都保持高效。
6. **动态-only 表用根级词表 map。** 没有声明 payload 字段的表，acc 根 schema 导出为 `Spec::Dynamic`（没有包装 struct、没有 presence bitmap）；整份文档就是一个 acc 动态 map，键直接用 okm 字段名词典（面 0x02/0x03 映射到 acc map 键作用域）。混合表保留 struct + 一个可选动态格，静态-only 行可以省略该格。okm 专用的精确宽度值用透明 `Bytes`（acc 是骨架，okm 解释自己的格）；动态无符号/有符号整数读时展宽为 `U64`/`I64`，和旧动态段 reader 完全一致。
7. **部分字段操作作为扩展层。** acc 自己的编解码对序列化是整体操作；okm 的字段级/切片访问（hot 固定偏移、部分读写）放在 acc 之上的扩展 crate/层，用 acc 暴露的字段 span，不进入核心值语义；这是后续步骤，不是合并文档切换的前提。
8. **槽 0x01 填上，固定面从 0x00 连续排满。** 动态段移除后 `0x01` 空出来，不保留退役空洞，整个带向前补一位：字段名词典 `0x01`/`0x02`，谓词词典 `0x03`/`0x04`，图面 `0x05`–`0x08`，簇类型词典 `0x09`/`0x0A`，簇面 `0x0B`–`0x0E`，句柄登记册 `0x0F`/`0x10`，节点-簇面 `0x11`/`0x12`，簇游标 `0x13`，保留区 `0x14`–`0x1D`，扩展 `0x1E`，meta `0x1F`。新代际内位置仍是身份；没有退役槽，带从 `0x00` 连续排满。
9. **版本线、清理与合并。** v2 的 tag 从 0.3 线直接跳到 `0.5.x`。旧双槽代码（槽 0x01 动态块表、hot/cold 载荷编解码、双门读写路径及其测试）随消费方（索引面、path 索引、reduce、事件、簇/图、变更日志/重放、绑定）迁移到合并文档逐步删除；这包括删除 `okm-derive` 里的载荷生成部分（`emit_payload_encode`/`emit_payload_decode`、生成的 `Document::encode_payload`/`decode_payload`，以及 hot/cold 的 `HOT_WIDTH`/`PAYLOAD_FIELDS` 形态）；derive 保留 schema/键/索引元数据（`FIELDS`、`DEFAULTS`、`NS_PREFIX`、`LAYOUT_VERSION`、`FACES`、键 `FIELDS`、索引/词表钩子）；清完确认后 `v2` 直接合并到 `main`，不保留永久双布局分支。
10. **okm 侧的类型扩展独立成模块。** `okm-core/src/v2/` 拆为 `types.rs`（okm `FieldType`/`CollectionSchema` ↔ acc `Spec::Bytes`、字段精确字节编解码、元数据面 `acc_schema` 词表）、`access.rs`（基于 acc 随机访问 API 的声明字段部分读写：`read_declared_field`、`write_declared_field`、`write_declared_field_in_place`）、`codec.rs`（通用 `Variant` ↔ `acc::Value`、文档编解码、字段名词表）和 `store.rs`（元数据条目、主键、`V2Collection`）。acc 核心只知道通用的 `Spec`/`Value`/`Bytes`，所以 acc 的更新落在 acc 内，okm 类型更新落在 `v2/types.rs`，两边独立演进。暂不单独拆 crate，因为类型模块需要 okm-core 的 `CollectionSchema`/`FieldSchema`；拆 crate 要么把这两个类型下移，要么复制一份。

## 落地状态

- acc wire `VERSION = 10`（ADR-0014 存储优先值模型）：schema kind、variant 头字节、struct 文档区域与开放根 variant、逐 entry 的 map 键词表形式、typed collection；acc `Spec` 携带原生 kind。
- okm `v0.5.x` 线把单文档模型接到 acc v9；`v0.6.0` 跟随 acc v10：声明字段映射到 acc 原生 kind，动态半是开放根 variant segment，字段名词典提供 acc map-key scope。
- `okm-core/src/v2/` 只保留 okm 投影（`types.rs`）、随机访问的声明字段操作（`access.rs`）、`Variant` ↔ `acc::Value` 文档编解码（`codec.rs`）与存储接线（`store.rs`）；旧两槽 codec 已删除，wire 规则参考在 acc（`docs/internals/wire-format.md`）。
- 测试：v2 value/collection/declared-type 与 workspace 全绿；描述字节编解码的文档在 acc。

## 原型结果（2026-12-21）

`TestStore` ephemeral 上 100 份文档（3 个声明字段 + 8 个动态名字，含 bytes、整数/浮点/null/数组和嵌套 map），总存储字节（键+值，两边 meta 行都算）：旧双槽编码 11 095 B，v2 合并 acc 值 9 386 B（−15.4%）。release 计时（预热后 5 轮 × 100 行，3 次运行中位数）：put 旧 6 890 µs 对 4 750 µs（−31.1%），fetch 旧 4 676 µs 对 4 728 µs（+1.1%，持平）。原生 `acc::Value` 编解码把 JSON/base64 移出正常路径（base64 只留作边界转换测试），同时保住了有符号零/正值。往返测试在 `TestStore::matrix()` 启用的每种引擎（ephemeral、fjall、redb）都通过。静态-only 模式（100 行）：3 156 → 3 189 B（+1.0%），put 2 070 → 919 µs（−55.6%），fetch 440 → 422 µs（−4.1%）。动态-only 模式（100 行，根 `Spec::Dynamic` + 根级词表 map）：9 707 → 9 467 B（−2.5%），put 4 966 → 3 110 µs（−37.4%），fetch 2 185 → 2 225 µs（+1.8%）。动态无符号/有符号宽度和旧动态 reader 一样展宽为 `U64`/`I64`；声明字段保留精确 `Bytes`；需要保留精确线上的 okm 专用值走透明 `Bytes`。

## 否决

- **把旧动态块表包进不透明字节当合并动态格。** 那只是给两槽拆分改名；acc 本来该拥有混合文档编码（保序 map + 词表 + variant）。
- **把旧动态块表包在不透明 bytes 里当合并后的动态格。** 那只是给双槽分工换个名字；合并就是要让 acc 负责混合文档编码（保序 map + 词表 + bytes）。
- **保留旧 API 语义（`get_row` 缺失与默认值之分、动态部分写）。** 合并的目的就是一份文档 API；用户明确放弃语义兼容，性能才是门槛。
- **每行带根 schema。** fluxen 的声明层证明 schema 可以在代码/元数据里；okm 把它放在元数据面词表里。根内联只留给 acc 的自描述 `TypedRecords` 批。

## 仍开放

- 把 `v2` 接到 `Collection`/`DynamicCollection`（分支/layout generation 开关），对照旧编码量字节和热路径延迟。
- 真实词典适配已在 `load_name_vocab`（字段面 0x02/0x03 按 id 排序 → acc `Vocab` 作用域）；还需接到现有高层 collection 写路径。
- 索引/include 路径（include 字段字节现在来自 acc 值编码）、合并文档的事件/部分写语义、旧库迁移/replay。
- 开始发版时，分支 `v2` 与 `main` 按单双数同时打 tag。
