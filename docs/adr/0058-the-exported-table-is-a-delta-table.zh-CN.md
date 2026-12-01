# ADR-0058：导出的表是一张 Delta 表，variant 列只有一种形态

**状态**：已接受（2026-11-10）——已落地：`okm_lake::delta`（抽干 crate 的一个模块）取代 core 的 `bridge::iceberg`；导出是一张变更表，删除就是一行；开放字段列是规范的 `struct<metadata, value>`；Iceberg 元数据编码器（含手写的 Avro 容器）被删除而不是保留。
**日期**：2026-11-10
**中文**：[0058-the-exported-table-is-a-delta-table.zh-CN.md](0058-the-exported-table-is-a-delta-table.zh-CN.md)
**依赖**：ADR-0034（表有名字，导出有表的形状）、ADR-0045（日志：捕获、段、抽干）、ADR-0056（段就是迁移通路）
**取代**：ADR-0056 §8 的 Iceberg 视图——取代的是导出目录的元数据格式，不是「目录即表」这个裁决。

## 背景

ADR-0056 §8 定下「每表一个目录」，sink 在其上写 Iceberg v2 元数据：`v1.metadata.json`、manifest list、Avro manifest、`version-hint.text`。编码器是手写的（为了让 core 保持零依赖，共 708 行，其中相当一部分是 Avro 容器格式）。关于它有两件事成立：

1. **每个窗口都重写整个视图。** snapshot append（每文件一个 snapshot）一直是延后的写入侧工作，所以读方看到的是一份列出「迄今写过的所有文件」的 snapshot，而不是一串追加。追加是 O(表)，不是 O(变化)。
2. **路径必须是绝对 `file://` URI。** 最初的设计是相对路径加 `location: "."`，理论是读方按 `location` 解析。事实不是这样：DuckDB 把 snapshot 的 `manifest-list` 按**进程工作目录**解析，于是表只在读方恰好站进表目录时才打得开。绝对 URI 修好了读，代价是搬家要重写元数据。

第三件事与格式无关：variant 列当初写成**一个扁平 `Binary`**，内容是 `[metadata][value]`，扩展名标记 `parquet.variant`。用真读方一测，这种列「任何引擎都能读成字节，没有任何引擎能解出语义」：`variant_extract(variant, 'note')` 对每一行都答 NULL，而同样的 metadata 与 value 字节放进 `struct<metadata: binary, value: binary>` 就解出了 `first`。规范的 Arrow 扩展名是 `arrow.parquet.variant`，挂在正是这个 struct 上，而 Delta 与 Iceberg v3 对 variant 列的写法都是这一种。

## 裁决

**导出目录就是一张 Delta 表。** `_delta_log/NNNNNNNNNNNNNNNNNNNN.json` 每行一个 JSON action：第一个版本声明 `protocol` 与 `metaData`，之后每个版本就是一次提交，只含窗口写出的文件对应的 `add`。表就是目录：没有 catalog、不需要注册、没有绝对路径（规范规定 `add.path` 相对表目录）。

**它住在 `okm-lake`，不在核心。** 日志是变更日志的一次投影，比窗口再往外一层：核心产出段、合成窗口，而表**格式**拿这个窗口做什么——Parquet 文件、日志提交、回放——是抽干 crate 的活。把编码器放进核心，等于让核心拥有一张湖的布局决定权，这正是 ADR-0045 §7 与 ADR-0056「搬出去的只有格式」所禁止的。（ADR-0034 的 typed 导出路径——`to_record_batch`、图的边表、`parquet_io`——也搬了过去：core 现在完全不依赖 Arrow 与 Parquet，于是投影和被投影的类型分处两侧，由 `ToRecordBatch` / `EdgeTable` / `EdgeRestore` 三个 trait 接上。）

**variant 列声明为 `variant`**，配 `minReaderVersion 3` / `minWriterVersion 7` 与 `readerFeatures/writerFeatures = ["variantType"]`，物理形态是 `struct<metadata: binary, value: binary>` 并带 `arrow.parquet.variant` 扩展名。这个特性是表级的：不认它的读方必须拒绝整张表，而不是猜这一列是什么意思。

**这张表是变更表，删除就是一行。** 列式追加没有「这行没了」的位置，而只为**部分**窗口发明一个墓碑列，会让一张表有两套 schema。但导出的表不是当前状态表，也从来不是——窗口是历史（ADR-0056 §5）——所以解法是把一行**意味着什么**说清楚，表级、一次：

- `okm_op`（`Utf8`，非空）：`put`、`put_open`（只动了声明里没有的名字的变更——声明列全 NULL，`variant` 携带那个段）或 `del`。
- `okm_slot`（`UInt16`，可空）：对 `del`，它删掉的那个面——`0` 是整行。
- `okm_seq`（`UInt32`，非空）：op 在窗口内的位置，于是「一次 put 紧跟删掉它的那次 purge」保持有序，不需要 sink 自己发明规则。

顺序来自核心：`Window` 携带 `ops: Vec<WindowOp>`（`window.rs`），因为日志的 op 顺序是日志说过的话的一部分。有两种 op 只计数、不写行——派生状态的删除（一条索引条目、一条账本行）没有这张表形状的键，它从行重建，与同一批面的 put 完全一样。

## 为什么是 Delta 而不是 Iceberg

- **写入器是日志，不是编码器。** 追加一个窗口是一行；没有 manifest、manifest list、snapshot、Avro 容器或版本提示，元数据从 Parquet footer 读回来，不由调用方复述。ADR-0045 延后的那件「snapshot append」在这里不是被实现，而是不再成为问题。
- **路径是相对的。** ADR-0056 §8 的搬家代价消失，连带那类曾经让该 ADR 修一轮的 bug。
- **没有东西要注册。** 读方指向目录就行。Iceberg 也能这么读，但它的元数据是一层间接（目录 → metadata.json → manifest-list → manifest），路径读方必须被告知。
- **两种格式在路径层面都不需要 catalog**——这一条是查过而不是假设的：`iceberg_scan(<dir>)` 与 `delta_scan(<dir>)` 今天都能读。促成这次讨论的「catalog」论据只对仓库引擎（Trino/Athena/BigQuery）成立，而且不是决定性论据；决定性的是写入侧。

## 放弃了什么

- **行级删除仍然欠着。** 删除是一行（`okm_op = 'del'`），`okm-lake condense` 以整文件替换把变更文件折叠成当前状态。在未被触碰的文件上打 deletion vector 需要一个 key→file 索引；它与 Iceberg 式 delete file 都没有用上。Iceberg v2 的 positional/equality delete 是成熟件，DuckDB、Trino、Spark 今天都读；Delta 的 deletion vector 是弱的那一侧（Spark 3.4+，delta-rs 与 DuckDB 部分支持），而这个格式选的就是这一侧。这是开放项，不是脚注。
- **仓库广度。** Snowflake、BigQuery 原生读 Iceberg（Delta 要靠外部表 / BigLake 注册）；Athena 两边都行。对这张路是为之而建的那批读方（DuckDB、Polars、Spark）来说，什么都没变。

## 后果

- `bridge::iceberg` 删除，连带 `stamp_batch`：Delta 按**名字**认列，Parquet 的 field id 会变成没人读的第二重身份。`okm_lake::delta` 约 350 行，没有 Avro 编码器，`parquet_io` 原样写批次。
- `Report::metadata` 数的是 Delta 提交，每表每窗口一条。
- **无符号列会显式变宽。** Delta 没有无符号整数类型，所以 `u8/u16` 变成 `short/integer`、`u32` 变成 `long`、`u64` 变成 `decimal(20,0)`。读方在 okm 的 `u64` 处看到的是 `decimal(20,0)`；替代方案要么是根本写不出的列，要么是会丢数据的窄化转换。
- **日志携带逐文件统计**：`numRecords`，以及对「Parquet 统计能表述声明类型边界」的列给出 `minValues` / `maxValues` / `nullCount`（有符号整数、浮点、截到 32 字符的字符串、布尔）。无符号列不给边界：它们的物理统计是按有符号类型算的，据此推出的边界恰好在溢出的那些行上是错的——编造边界比不做跳过更糟。
- **统计按路径读，不按 Arrow 下标读**（`leaf_of`）：struct 列是一个 Arrow 字段、多个 Parquet 叶子，按下标读会把错误叶子的边界记到 `variant` 之后那些列头上——真读方（DuckDB 1.5.5）于是对 `where okm_op = 'put'` 答零行，因为它信的边界是胡说。由 `statistics_name_the_right_column_when_a_struct_sits_before_it` 钉住。
- **每个窗口都可表达。** 删除不再挡住它旁边的行，读方自己决定删除意味着什么：过滤 `okm_op`、按键保留最后一个 `okm_seq`、或压实。
- **Delta 的另一半用「替换」而不是「打补丁」。** `okm-lake condense` 把一张表的变更文件折叠成一份当前状态文件，为每个被替换的文件提交一条 `remove` 加一条 `add`（copy-on-write）。这需要读路径——它存在（`read::current_state`，身份取自 `okm.key` 元数据）——但不需要 key→file 索引，因为折叠替换的是整文件。折叠一份「两半由不同窗口写成」的文档之所以成立，是因为行按列组逐组装配：声明列取自最后一次 `put`，开放字段从该键写过的每个 `variant` 单元格解码、按字段求并、重新编码。折叠按键增量：只有与别的文件共享键（或持有删除）的文件被替换，表里没动过的历史留在原地。回收被替换文件的字节是另一个动词，保留窗口按**版本**数（`okm-lake vacuum --keep-versions`），因为 `remove` action 指向的是表，不是文件系统。
- **分区是 sink 的选择，不是声明的。** sink 点名一个 KEY 列，表就落在 `data/<列>=<值>/` 下，action 里带 `partitionValues`。声明不变：分区关乎湖为读方怎么摆，声明若点名它，就是为读方的方便升一次布局版本。变更行两样都不需要，而那正是 CDC 消费者要的。
- **schema 按表恒定。** `okm_op` / `okm_slot` / `okm_seq` 出现在每张表的每个窗口上，没有别的事发生时携带 `put` / null / 0：只在恰好有删除的窗口上出现的 schema，是读方没法依赖的 schema。缺这几列的导出从头重抽（一个新的 out 目录，或一个没有位置的 consumer 名），而不是把两种形状混进一张表。
- ADR-0045 与 PLAN 里点名的 `okm-iceberg` crate 对「追加」不再需要；如果将来要做带分区、delete file/vector、文件大小目标的写入器，它仍是独立 crate——那条理由从来不是针对格式的。
- 用真读方验过，工作目录在表目录之外：DuckDB 1.5.5 `delta_scan(<dir>)` 列出各列，其中 `variant variant`；`variant_extract(variant, 'note')` 对有开放字段的那行返回 `first`，对没有的行返回 NULL。
- 由 `okm-lake/tests/drain_test.rs` 压着：一个窗口里一次 put 紧跟删掉它的那次 purge，写出两行（`put` 在 `okm_seq` 0，`del` 在 1、声明列全 NULL、`okm_slot` 0），Delta 日志多一条 `add`、没有 `remove`/`deletionVector`；只有开放字段段、没有行的窗口变成 `put_open`，而不是让抽干停下。
