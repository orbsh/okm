# ADR-0007: DataFrame 桥 — Arrow RecordBatch 作为唯一接触面

日期：2026-09-07
状态：已实现——即时桥是 `okm-lake/src/bridge.rs` 的 `ToRecordBatch::to_record_batch`（每次调用一个 `RecordBatch`），Parquet 导出/导入在 `okm-lake/src/snapshot.rs`（`parquet_io`）；惰性下推仍按负载验证后再定。
英文版：[0007-arrow-dataframe-bridge.md](0007-arrow-dataframe-bridge.md)

## 背景

OKM 的查询面是 KV 极端：访问路径在键设计期定死，没有优化器、没有查询语言。分析类负载（多维聚合、对物化行的即席过滤）不适合这个面——它们正是 DataFrame 语义（可组合方法链、进程内惰性计算图）存在的原因。两者是载荷分工而非竞争层：KV 提供持久化 + 行级访问（OLTP），DataFrame 提供内存分析层。缺的是两者之间的接口。

Apache Arrow 是天然接触面，理由有三：它是 Arrow 原生 DataFrame 生态（OKM 导出服务的消费方）的原生内存格式，是 Parquet（快照路径）的物理基底，也是 OKM 指针切片式解码在列存世界的最近似物（固定偏移、零解析）。一个格式对齐三者，任何位置都不出现中间转换税。OKM 自身不带任何 DataFrame 依赖——桥产出批次，任何 Arrow 原生引擎消费它们。

## 决策

**桥是只读路径，建立在 Arrow `RecordBatch` 之上。** `Collection` 经 `ToRecordBatch` trait 把行流式产出为一个 `RecordBatch`；`Graph` 的边集经配套 trait 导出为一张表。具体分两期：

### 第一期 — eager 导出：`to_record_batch()`

- 经现有 `VirtualStorage` 扫描面扫描表的文档，解码每条记录（键字段 + TLV payload），把列产进一个 `RecordBatch`。`to_record_batch_with_variant` 追加开放半边为 Parquet Variant 列，带动态字段的文档因此整份导出。
- **Schema 由声明生成，不做运行时推断**：字段名来自行声明，类型映射固定在 `okm-lake/src/columns.rs`（`arrow_type`：`u32`→`UInt32`、`u64`→`UInt64`、`[u8; N]`→`Binary`，wrapper 按各自读路径——`Vocab<N>` 导出**标签**（`Utf8`），且该列可为空（ADR-0032：id 是 store 自己的编号，词表叫不出名字的 id 导出为 NULL），`Offset<T>`/`Quant<T>` 以还原后的逻辑值出现，`Reverse<T>` 在产出前反转，`String` 为 `Utf8`）。这延续 "code as DDL"：一个 struct 是键编码、payload 编码、索引槽、快照列、Arrow schema 的单一来源——五个目的地，零漂移面。
- **定长二进制列按 schema 的宽度构造**：`Uuid4`/`Uuid7` 映射为 `FixedSizeBinary(16)`，批次构造器按 `DataType::FixedSizeBinary(n)` 匹配，宽度取自 `arrow_type` 产出的同一个字段，不再重写 16——列与其声明不可能漂移，更宽或更窄的定长类型也不需要新分支。值原样拷贝（uuid 的字节序就是它的序），NULL 单元格（只有段的文档）仍是 NULL，`import_parquet` 经 `FixedSizeBinaryArray` 读回，所以导出 → Parquet → 导入拿回同样的字节。由 `uuid_field_exports_as_fixed_size_binary` 与 `uuid_field_survives_a_parquet_round_trip` 锁定（`okm-lake/tests/arrow_bridge_test.rs`）。
- 行→列转换是 O(N) 且不可避免的一次布局转换（行存→列存）；eager 档按每次查询付这笔代价，换的是最高新鲜度。
- **门是 crate，不是 feature**：桥住在 `okm-lake`，由它携带 `arrow`/`parquet` 依赖；`okm-core` 两者都不带，不碰分析路径的构建不为此付任何代价。

### 第二期 — 惰性下推（推迟，负载验证后决定）

自定义惰性 source，让宿主 DataFrame 引擎的优化器把 filter/投影下推进 OKM 扫描（谓词命中某个 `#[ok_index]` 左最前缀 → 索引扫描 + 回表；否则全段扫描）。这是可组合性的完整兑现——方法链的分叉/合并在消费方 DAG 里发生，数据源保持嵌入式零 RTT——但它依赖消费方优化器的内部接口，且只有当分析谓词真的命中已声明索引维度时才有收益。等 eager 档揭示真实负载形状后再做。

### 第三期 — 规模化仍走快照路径（ADR-0006 已定）

数据超出内存或分析变成重复热路径时，按查询的行→列转换不再划算：用快照导出（rows → Parquet），分析引擎自己的 Parquet 扫描器直读。KV 仍是 source of truth，Parquet 是转换一次、容忍陈旧的分析快照。两档互补：进程内桥 = 每查询付转换、买新鲜度；快照 = 一次付转换、买吞吐。

## 边界

- **只读。** 所有写入走 `Collection::put`——主键 + 索引条目一个批次的写契约不能从 DataFrame 侧绕过。需要持久化的分析产物是显式的新行类型，走正常写路径落回。这保证 KV 侧是唯一 source of truth，杜绝双写漂移。
- **接受单机天花板，不与之对抗。** 桥面向进程内、中规模数据（组合阶梯中的 KV + DF 档）。超过之后答案是快照/湖仓路径，不是在 OKM 内长出分布式下推——OKM 不长出 Spark。
- **索引不经桥导出**（与快照同理）：派生状态，确定性重建；DataFrame 只看到行。

## 后果

- 桥模块是 `okm-lake/src/bridge.rs`，字段→列映射在 `okm-lake/src/columns.rs`。方法经 trait（`ToRecordBatch`，以及图的边表导出 trait）扩展 `Collection`/`Graph`，因为 Rust 禁止跨 crate 的固有 impl——调用方加一个 import，其余不变。
- **导出由 crate 门控**：`okm-lake` 及其依赖（`arrow`、`parquet`）是依赖图中的可选成员——不碰分析路径的构建（嵌入式 OLTP、CI、嵌入式设备）不为此付编译时间与二进制体积；核心 API 面零增量。
- **表名绝不以 ns 字节泄漏**：批次需要知道来源表，名字来自声明与 store 的 meta 行（ADR-0043），而不是键里的 `[ns 2B]` 头。图导出接收一个 `name_of` ns→名字映射；它不认识的 ns 产出 null 单元格，绝不造名。与 ADR-0006 快照的自描述输出是同一条纪律：二进制 ns 头不得泄漏进消费侧。
- `DocumentEncode` 多一个编译期产物：列构造器读取的 `FieldDesc` 表，与载荷编解码器同源派生。宏复杂度有界：一个 item、一份字段表、多一个输出。
- 变长 payload 字段天然映射 Arrow `Utf8`（`String` 已落地；映射在 `arrow_type` 里）。
- Wiki 文档（query-language-design.md 的 KV + DF 段）加一句：接触面是 Arrow RecordBatch，规模化出口是 Parquet 快照。不展开设计论述——本 ADR 管设计。
