# 基线基准

> **Languages:** [English](benchmarks.md) (primary) · [中文](benchmarks.zh-CN.md)

核心路径的基线数字（PLAN Phase 7「Benchmarks」），2026-09-12 记录于最初的 criterion 基线（`--save-baseline initial`）。用途：跨引擎/codec 变更的相对比较——**不是**绝对真理。共享跑分的机器方差 ±5%；在专用跑分机出现之前不设 CI 回归门。按形状而变的尺寸（动态段在字段数与值体大小变化时的行为）不是基线，见[动态段](dynamic-segment.zh-CN.md)。

重跑：`cargo bench -p okm-core --bench core_paths`（加 `-- --baseline initial`与本表对比）。引擎专属的 bench（fjall/slatedb/远程 round trip）在接线完成后作为独立的bench 文件落地。

## 环境

- dev profile（criterion 默认以 release 构建 bench——数字是 release 级），本机跑分
- MockStore 已移除；基线引擎 = TestStore 默认（slatedb 内存态）——代表内存局部性，
不代表磁盘引擎

## 被测声明

- `BenchKey { org_id: u32, user_id: u64, tag: [u8; 4] }`——16 字节键
- `BenchRow { level: u32, score: Reverse<u64>, visits: VarInt<u64>, name: String }`
——热段 6B + 两个冷 TLV 帧，一个字段索引（by_level）+ 一个 reduce（按 level 的 count+sum）

## key / payload 编码

| 路径 | 均值 |
|---|---|
| key encode（16B，3 字段） | 5.5 ns |
| key decode | 3.0 ns |
| encode_prefix_named（完整 3 字段） | 7.7 ns |
| encode_prefix_named（前 2 个） | 7.0 ns |
| payload encode（热段 6B + 2 个冷帧） | 92.4 ns |
| payload decode | 11.8 ns |
| Reverse\<u64\> 位翻转 | 4.9 ns |

读法：纯指针切片的 decode 比 encode 快约 2 倍（不分配）。payload encode 由两个 TLV 帧和String 的堆拷贝主导；热段的算术在亚纳秒级。

## 索引扫描 + 回表（每个前缀值）

2026-09-12 记录：

| fanout | scan_index + 回表 | scan_covered |
|---|---|---|
| 1 | 124 ns | 85 ns |
| 100 | 11.1 µs（约 111 ns/行） | — |
| 10,000 | 1.29 ms（约 129 ns/行） | — |

随 fanout 线性（约 110–130 ns/行：每次命中一次 key decode + payload 点读）。fanout 1 时scan_covered 省掉了回表的那次读（约 30%）。

2026-10-24 重跑，此时 `includes` 有了读侧，两扇门在每个 fanout 上都可比（bench 索引改为`by_level { fields(level), includes(score) }`，所以覆盖扫描真的解一个 8 字节字段，而不是空段）：

| fanout | scan（回表） | scan_covered | 比值 |
|---|---|---|---|
| 1 | 11.0 µs | 6.4 µs | 1.7× |
| 100 | 515 µs（5.2 µs/行） | 104 µs（1.0 µs/行） | 4.9× |
| 10,000 | 60.8 ms（6.1 µs/行） | 10.7 ms（1.1 µs/行） | 5.7× |

绝对值与 2026-09-12 那块对不上（跑分机和引擎版本都动过），所以只在同一块内比比值，绝不跨块比。比值说明的是：一次回表命中比一次覆盖命中贵约 5 µs，于是高 fanout 的读走覆盖门约快 5 倍——这个差距就是 `includes` 存在的全部理由，也是它必须显式开启的理由（每一次行写都要为那份拷贝的字节付账）。

## 写路径（内存引擎）

| 路径 | 均值 |
|---|---|
| put（行 + 索引条目 + reduce fold） | 1.31 µs |
| 点查 | 42 ns |
| 批提交（100 个操作） | 4.1 µs（约 41 ns/操作） |

完整语义的 put（主表 + 索引 + reduce 的读改写）在内存表上约 1.3 µs——主导项是 reduce 的读改写和索引条目，不是主表那次写。裸批操作提交约 41 ns/操作；与语义 put 的差距就是索引/reduce的维护。

## 同一批行的四个落点：OKM+fjall、裸 fjall、Redis、Parquet

`cargo run -p okm-core --release --example engine_paths --features fjall`——一台机器、单线程、**1,000,000 行**，形状与本文其余各节相同（`BenchKey` + `BenchRow`：一个索引、一个 reduce）。

写是一次计时通过：第二遍就是覆盖写，而 LSM 里的覆盖是墓碑加 reduce 的 unfold，比插入慢好几倍——三轮取中间值量到的会是那件事，不是写。读与扫描是三轮的中间值。扫描探针是一个索引值后面挂表的百分之一（`level = i % 100`），即一万行。

**裸 fjall** 这一臂是这一节的关键：同一个索引值、同一批文档，分成两个 keyspace，用 fjall 自己的迭代器遍历，中间没有 okm——没有键结构、没有文档解码、没有 reduce、没有 `VirtualStorage` 那一跳。它回答的问题不是"okm 快不快"，而是"LSM 到底能不能做批量扫描"，以及 okm 的扫描贵在哪儿。

Redis 臂连的是 valkey 9.1.2，走 loopback，用的是写进 example 的 RESP 客户端——没有为这件事往 `okm-core` 加 crate；`REDIS_URL` 可以指向别处，连不上就自己跳过。

映射关系决定了这些列能不能比：OKM 的一次 **put** 是行、索引条目、reduce fold 一次调用完成；裸 fjall 的 put 是文档与索引条目两次写，没有 reduce。Redis 里是 `MULTI`/`EXEC` 中的 `SET` + `SADD` + 两次 `HINCRBY`。一次 **batch** 是一次 `Batch::commit` 对一次 `MULTI`+`EXEC`。一次 **scan** 是一个索引值后面一万行，带取回行与不取回行（`scan_covered` / 只 `SMEMBERS`、分数编在 member 里）。Parquet 没有任何点操作的对应物，那几格是空的。

| 臂 | put | get | batch（100 行） | scan（10,000 行） | covered | 磁盘/服务内 |
|---|---|---|---|---|---|---|
| okm + fjall（Buffer 模式） | 4.8 µs | 1.2 µs | 0.97 µs/行 | 10.1 ms（1.01 µs/行） | 5.0 ms（0.50 µs/行） | 208 MB |
| 裸 fjall（无 okm） | 1.7 µs | 782 ns | — | 4.4 ms（0.44 µs/行） | 1.2 ms（0.12 µs/行） | 208 MB |
| parquet（zstd 1） | 0.12 µs | — | — | 25.4 ms，全量一遍（25 ns/行） | — | 3.3 MB |
| redis / valkey（loopback） | 22 µs | 8.4 µs | 3.1 µs/行 | 4.4 ms（0.44 µs/行） | 1.2 ms（0.12 µs/行） | 171 MB |

怎么读：

- **点查是这个存储的全部意义，而在这个尺度上 fjall 比 Redis 快一个数量级**：裸 fjall 777 ns，走 okm 1.1 µs，Redis 8.3 µs。差的不是"内存对磁盘"（按 wiki 的存储器层级一节，这两者真实差距只有一个数量级上下，而且工作集在 page cache 里时根本不读盘），差的是一个往返——Redis 的每一次读都要过协议。
- **批量扫描不是核心场景，它本来该走 Parquet**：okm 能导出 Parquet，导出目录之上还有一层表格式（Delta 日志），3.4 字节一行、全量一遍 25 ns/行。把"扫一百行、一万行"当成存储的考核项，是把分析负载塞进 OLTP 引擎。
- **而在 Redis 本该赢的那个场景——一个集合、一次往返取回全部成员——它也没有赢多少**。对比裸 fjall（把 okm 的模型层拿掉，只留 LSM 迭代器）：fanout 100 时裸 fjall 109 ns/行、Redis 192 ns/行；1,000 行时 102 对 121；10,000 行时 132 对 116；100,000 行时 196 对 136。也就是说 Redis 的优势要到一万行以上才出现，最好也只有 1.4 倍，而在一千行以下是裸 fjall 更快。
- **okm 自己的扫描比两者都慢**（fanout 100 时 490 ns/行，是裸 fjall 的 4.6 倍）：这部分是模型层的成本，不是引擎的。钱花在哪是量过的——一处多余的拷贝（每条条目把后缀再分配一份，只为去掉前缀）单独测值 26 ns/行（同样一万条：151 ns 对 125 ns），现在改成 drain 前缀、不再拷贝；其余是 `ScanIter` 每行交还一对 owned `(Vec, Vec)` 加上类型化解码。要把这两处去掉得动 `VirtualStorage` 的 trait，对一个真实归宿是 Parquet 的场景不值。把它算在"磁盘慢"头上，就是 wiki 里批判的那个错误归因。
- **写：裸 fjall 1.7 µs，Redis 22 µs，差的是 13 倍**。Redis 那 22 µs 里没有一件事是数据结构本身的开销，全是往返与协议解析。
- **持久化旋钮值 76 倍**：同一个 fjall、同一个 put，缓冲 4.8 µs，每次写都 fsync 是 0.37 ms。
- **占用**：fjall 的 LSM 文件在这个尺度上 208 MB（218 B/行，两次运行在 130–208 MB 之间，取决于 compaction 停在哪）；Redis 171 MB 是服务器的 `used_memory`；Parquet 3.3 MB。这些都不能和日志的 56 B/记录相比——带索引和 reduce 的 KV 存储是另一件事。

### 一个索引值、不回表：okm 扫描、裸 fjall、Redis 三方对照

| fanout | okm 扫描 | 裸 fjall | redis | 裸 fjall ÷ redis |
|---|---|---|---|---|
| 1 | 7.0 µs | 842 ns | 7.8 µs | 0.1x |
| 10 | 1.1 µs | 144 ns | 879 ns | 0.2x |
| 100 | 490 ns | 107 ns | 197 ns | 0.5x |
| 1,000 | 452 ns | 102 ns | 128 ns | 0.8x |
| 10,000 | 495 ns | 124 ns | 177 ns | 0.7x |
| 100,000 | 356 ns | 188 ns | 142 ns | 1.3x |

每行成本，不回表，同一次运行。

- **Redis 的"批量优势"只在拿它跟 okm 的模型层比时才成立**。跟裸 LSM 比，它在一千行以下更慢，最好也只是十万行时的 1.3 倍——这是它最擅长的形态（一个集合、一次 `SMEMBERS`、零解码），结果只值这么点。
- **裸 fjall 每行 100–190 ns，而且几乎是平的**；okm 那 356–495 ns 里约 4 倍是模型层（引擎迭代器每行给一对 owned、类型化解码、结果向量），不是引擎。
- **fanout 为 1 时三条路都不便宜**（6.7 µs / 952 ns / 8.0 µs）：开一个范围、解一条条目、造一个结果集是固定成本。要一行就该按主键取——那正是点查那一列，okm 1.1 µs、裸 fjall 777 ns、Redis 8.3 µs。
- **覆盖读一行不到半个点查**：okm 上 500 ns 对 1.2 µs，裸 fjall 更是只有一个零头；索引那一半从来不是贵的那一半，贵的是回表，而回表在批量场景里本来就该被避免或外包出去。
- **结论**：点查场景 Redis 输一个数量级，批量场景它只赢 1.1–1.4 倍，而那个场景的正确出口是 Parquet 而不是任何 KV。这就是 wiki 里那份批判的实测版本——Redis 的问题不是"内存库不好"，是它在两个方向都不占优，剩下只有多一跳网络的成本与一份要单独运维的进程。

## 同一批行进一个 SQLite 文件：okm 对 rusqlite，1 万到 10 万行

`cargo bench -p okm-core --features fjall --bench vs_sqlite`

SQLite 是 README 自己点名的进程内基线（「如有嵌入式的需求，rusqlite 是更稳妥的选择」），也是本文唯一一次同类型对照：一个跑在调用方进程里的库、同一个磁盘上的一个文件、中间没有网络。语料沿用上文的形状（`CmpKey` = `u32` 租户 + `u64` 行号，`CmpRow` = 租户、状态、金额、标签），90% 的行落在 1 号租户、其余交错分布在二十个租户上，规模取 1 万、5 万、10 万行——嵌入式存储真正当表用、而两边都还整个待在页缓存里的那一段。

公平性钉在装置里，不在这里论证：SQLite 用 `WITHOUT ROWID` 表按 `(org_id, row_id)` 聚簇（主键顺序与 okm 的主条目一致），并带 okm 声明的同样三个二级索引（`by_org`、`by_org_status`、携带 `amount` 的 `by_org_covered`）——不是堆表外加第二棵主键 B 树；fjall 用默认的缓冲写，SQLite 用 `journal_mode=WAL, synchronous=NORMAL`——WAL 下不在每次提交时同步的那一档——装置会把读回的两个值打出来，配置是可查的而不是声明的；单连接、预编译语句复用、每个规模只播种一次、fjall 的 memtable 先封盘并等 compaction 静止、每页都预热；声明上不挂 `#[ok_reduce]`，SQLite 没有对应物，reduce 的账在上文单独记。

### 点查与索引读

每组对照旁边还有两条 arm：同一语料上的裸 fjall 与裸 redb——同一个 store，直接取原始条目字节，没有键结构体、没有文档解码、没有回表。它们是唯一能把「模型层的成本」与「引擎的成本」分开的东西，而分开的结果按问题、按引擎都不同。

| 行数 | 裸 fjall `get` | okm 点查 `get` | 裸 redb `get` | SQLite 按主键 `SELECT` |
|---|---|---|---|---|
| 1 万 | 490 ns | 1.61 µs | 348 ns | 1.81 µs |
| 5 万 | 496 ns | 1.78 µs | 353 ns | 1.93 µs |
| 10 万 | 481 ns | 1.78 µs | 463 ns | 1.95 µs |

一个索引值，探针取 2 号租户（身后分别是 50、250、500 行）。裸引擎只走索引条目，所以和覆盖读那几列并排：

| 行数 | fanout | 裸 fjall | okm 覆盖读 | 裸 redb | okm+redb 覆盖读 | SQLite 覆盖读 | okm 回表 | SQLite 行 |
|---|---|---|---|---|---|---|---|---|
| 1 万 | 50 | 483 ns/条 | 491 ns/条 | 205 ns/条 | 248 ns/条 | 108 ns/条 | 2.08 µs/行 | 226 ns/行 |
| 5 万 | 250 | 390 ns/条 | 453 ns/条 | 180 ns/条 | 226 ns/条 | 83 ns/条 | 2.10 µs/行 | 200 ns/行 |
| 10 万 | 500 | 374 ns/条 | 431 ns/条 | 178 ns/条 | 222 ns/条 | 80 ns/条 | 2.20 µs/行 | 194 ns/行 |

一页 1 000 行、按主键顺序——okm 走 `CmpKey::prefix().org_id(1)` 上的 `scan_keys`，SQLite 走 `WHERE org_id = 1 ORDER BY row_id LIMIT 1000`。裸引擎把同一段窗口作为原始 `(key, value)` 对走一遍，连值一起取：

| 行数 | 裸 fjall（成对） | okm 键 | okm 行（取键＋回表） | okm 行（主键连行） | 裸 redb（成对） | okm+redb 行（取键＋回表） | okm+redb 行（主键连行） | SQLite 键 | SQLite 行 |
|---|---|---|---|---|---|---|---|---|---|
| 1 万 | 470 µs | 380 µs | 1.92 ms | 484 µs | 183 µs | 1.30 ms | 237 µs | 80.8 µs | 191 µs |
| 5 万 | 472 µs | 376 µs | 1.99 ms | 486 µs | 183 µs | 1.31 ms | 238 µs | 79.7 µs | 192 µs |
| 10 万 | 448 µs | 376 µs | 2.07 ms | 481 µs | 183 µs | 1.39 ms | 235 µs | 80.0 µs | 195 µs |

- **点查与 SQLite 打平，而两个 LSM 数字都是引擎的。** 裸 fjall 按主键取回 0.48–0.50 µs，裸 redb 1.06–1.16 µs；解出一篇文档在 fjall 侧要 1.61–1.78 µs，也就是说键编码、payload 解码和值的一次 owned 拷贝，是引擎读之上约 1.3 µs。SQLite 的行组装落在 1.81–1.95 µs，所以这个平局在问题自身的量级上为真；但它是 okm 的模型层对 SQLite 的引擎，不是两个引擎之间。redb 现在是三家最快——348–463 ns，低于裸 fjall 的 0.48–0.50 µs，是 SQLite 1.81–1.95 µs 的四分之一——因为 store 留着一个读句柄，而不是每次调用开一个事务加一个表句柄（ADR-0084）。修之前同一条臂是 1.06–1.16 µs，差别全在手续上。
- **覆盖走查按引擎干净地分成两档。** SQLite 的覆盖索引每条 80–108 ns；裸 redb 178–205 ns，裸 fjall 374–483 ns；模型层在 fjall 上多 15%（10 万行时 431 ns）、在 redb 上多 25%（222 ns）。所以 LSM 对 SQLite 的那约 4.7 倍是 LSM 的成本——每条目一对 owned `(key, value)`，加上迭代器每取一条都要在 memtable 与 SST 之间做合并、比一次 MVCC 键（fjall 默认策略下 L0/L1 不开块压缩，所以不是 codec 的账）——而写时复制的 B 树把它砍掉一半。拷贝的价可以单算：同一段走查改读 fjall 自己的 `Slice` 引用计视图、不拷成 `Vec`（`fjall/index_scan_nocopy`）是每条 331 ns，拷的时候 363 ns——9%，再往上模型自己的 `RawHit` 拷贝约占 15%。所以借用切片大约只能换回这段差距的六分之一；剩下 4 倍在迭代器本身，而要够到 SQLite 的 80 ns 还得让「键与值同处一条记录」，那是 B 树的属性，不是模型层的。
- **行那一页现在是一次解码，不再是一次读。**「取键＋回表」那两列是 ADR-0083 §1 之前类型化主键动词的回答：一次取键走查加每行一次点查——1 000 行在 fjall 上 2.07 ms、在 redb 上 1.39 ms，而裸引擎连值走同样 1 000 条只要 448 µs 与 183 µs。「主键连行」那两列是同一页改由 `Primary<R>` 来问——它的条目值就是载荷：fjall 上 484 / 486 / 481 µs、redb 上 237 / 238 / 235 µs，不随 store 规模变化。这比裸 fjall 的成对走查高 7%、比裸 redb 高 29%，差的就是载荷解码——每行 33 ns 与 52 ns。对 SQLite 的 191–195 µs，这一页在 fjall 上是 2.5 倍、在 redb 上是 1.2 倍，而原来是 10 倍与 7 倍。
- **折叠可以不拷，而省下来的是引擎的钱。** `scan_range_visit`（ADR-0083 §3）把引擎自己的字节递给回调，而不是每条分配一个 `(Vec, Vec)`。同样 1 000 条主键窗口、10 万行：`fjall/range_1000` 走迭代器 401 µs，`fjall/range_visit_1000` 337 µs——每条 401 → 336 ns，16%。redb 上量不出差别，这一点它自己的探针早就说了：从页缓存拷出来本来是免费的（带拷贝 135.4 ns，不带 136.4）。类型化的那几条臂不动——两边都是 455–481 µs——因为它们的 item 按定义就是 owned 的，这正是那道决定划下的界。
- **两边的取键列在行数上都是平的**（376–380 µs、80 µs），因为这一页被 LIMIT 钉住，量到的是走查的每行成本，不是规模效应。

### redb 那两个数字从哪来

两个都不是引擎的，所以用一支独立探针（10 万条目、30 字节键、4 字节值、一次写事务、热缓存）把它们拆开：

| 步骤 | 代价 |
|---|---|
| `begin_read()` | 363 ns |
| `open_table()` | 397 ns |
| 已打开的表上 `get()` | 297 ns |
| 区间走查，只取 guard、不拷贝 | 每条 136 ns |
| 同一走查，两半都 `to_vec()` | 每条 135 ns |
| 同一走查，不与区间边界逐步比较（`iter()`） | 每条 113 ns |
| 同一走查，键从 30 字节换成 8 字节 | 每条 127 ns |
| 10 万行在一次写事务里导入 | 每行 1.8 µs |

所以点查是「0.30 µs 的查找按 1.16 µs 卖」：trait 的 `get(&self, key)` 持不住读视图，于是每次调用都要开一个事务加一个表句柄——0.76 µs 的手续。而 178 ns 的覆盖走查是 136 ns 引擎加约 42 ns 适配器（两次 `to_vec`，外加 `RedbScan::set_pos` 为回答 `seek` 再把键拷一次）加覆盖解码；在 redb 上拷贝本身是免费的（135 对 136），不像 fjall 的 32 ns。

引擎地板仍是 SQLite 那条 80 ns 的 1.7 倍，里面可量的有三件：区间边界每条重比一次（23 ns）、比的是 30 字节字节串而不是 4 字节 varint（9 ns）、每条一个引用计 guard，而 SQLite 是每页钉一次然后在页内走指针。两边都是 B 树；差的是一步的工作单位——两个各自独立的字节串外面套一层 guard，对上一页钉住之后页内的游标。

这道手续可以去掉，而且同一天就去掉了（ADR-0084）：`ReadOnlyTable` 自己持有 `Arc<TransactionGuard>`、不带生命周期参数（`redb/src/table.rs:857`），所以 store 缓存一个表句柄、在每次写之前丢掉它。点查那条臂现在是三档 348–463 ns——297 ns 的查找加一次拷贝，快过裸 fjall 的 0.48。两个代价跟着来：必须在每次写之前丢掉，否则读再也看不见写；它活着的期间钉住它碰过的页——与一次扫描本来持有的时间一样长。fjall 不需要这一套：`Keyspace::get` 就是 `tree.get(key, SeqNo::MAX)`，没有事务对象可开，而它 3.1 的 `Snapshot` 只暴露 `seqno()` 与 `range()`，没有句柄可缓存。本节走查那一半没有变：136 ns 引擎、经适配器 178。

导入那一列是故事的另一半：`Collection::put` 逐行提交，而 redb 默认持久性是 `Immediate`，所以那一列每条付一次 fsync、不付别的；同样 10 万行放进一个写事务是每行 1.8 µs，快过 SQLite 同一形状下的每行 3.07。

### 写与空间

| 行数 | okm 覆盖写 | SQLite `UPDATE` | okm 导入，每行一 put | SQLite 导入，每行一 INSERT | okm 导入，1 000 行一提交 | SQLite 导入，1 000 行一事务 |
|---|---|---|---|---|---|---|
| 1 万 | 5.62 µs | 11.1 µs | 62.3 ms（6.2 µs/行） | 970 ms（97 µs/行；0.54–1.36 s） | 55 ms（5.5 µs/行） | 28.1 ms（2.8 µs/行） |
| 5 万 | 5.72 µs | 11.4 µs | 334 ms（6.7 µs/行） | 8.72 s（174 µs/行；3.0–16.0 s） | 295 ms（5.9 µs/行） | 184 ms（3.7 µs/行） |
| 10 万 | 2.97 µs | 11.5 µs | 718 ms（7.2 µs/行） | 15.5 s（155 µs/行；7.8–25.9 s） | 601 ms（6.0 µs/行） | 850 ms（8.5 µs/行） |

| 行数 | okm 数据文件 | okm journal | SQLite db | SQLite wal |
|---|---|---|---|---|
| 1 万 | 0.7 MiB（73 B/行） | 64.0 MiB | 0.7 MiB（73 B/行） | 0.7 MiB |
| 5 万 | 3.6 MiB（76 B/行） | 64.0 MiB | 3.4 MiB（71 B/行） | 3.4 MiB |
| 10 万 | 7.2 MiB（76 B/行） | 64.0 MiB | 13.9 MiB（146 B/行） | 7.0 MiB |

- **覆盖写是 okm 的，快约 4 倍，而这个比较只有在两边都省掉能省的东西之后才公平。** ADR-0086 之前 `put` 不管被索引的值变没变都重写三个索引条目与主条目，5.6–5.9 µs；现在它先推导出被替换那一行的面，只写字节不同的——只读 `org_id`/`status` 的那两个索引被跳过，`includes` 里带 `amount` 的那条覆盖索引照写——**2.97 µs**。SQLite 改两个非索引列，为页重写与提交付 11.1–11.5 µs，那是它自己版本的同一种不对称：它也为改过的行重写一整页。插入那两行没有变（每行 7.2 µs，原 7.0）。
- **每行一次提交，okm 快 15–25 倍，而两边付的都不是「这一行」的钱。** 6.2–7.0 µs 每 put 对 97–174 µs 每 autocommit INSERT：两边写的是同一行、同样三个索引条目。差别在提交路径——LSM 往 memtable 追加并顺序写 journal，SQLite 则要把每个事务的脏页写进 WAL 并更新它的索引；这也正是 SQLite 那一列逐次运行会移动 2–3 倍（括号里是 10 个样本的置信区间）而 okm 那一列不动的原因。
- **成批现在是便宜的那一列，而走到这里花的是两次修，不是一次。** okm 按 1 000 行一提交原本是每行 14.1 µs——**比它自己的逐行路径还慢**。`save_with_prev_into(prev = None)` 经由 `BatchStore` 读上一行，而 `BatchStore::get` 靠倒扫批的 op 列表作答：1 000 行一批约 4 000 个 op，每行的读最多走查 4 000 个。给 `Batch` 加上键索引（ADR-0083 §2）之后降到 10.8–11.0——而这并不是终点：索引只答它认识的键，不认识的退回走查，而导入里每个键都是不认识的（每行都是新的），于是那次读通读仍要每行 5.4 µs，而引擎点读只要 0.25。未命中就是 `None` 之后，这一列落到 **10k/50k/100k 每行 5.5 / 5.9 / 6.0 µs**——低于逐行 `put`（6.2–7.2），这才叫成批。剩下的是引擎的每 op 价格：一次提交无论装 100 个还是 4 000 个 op 都是每 op 约 1.08 µs，所以每行约 4.3 µs 落在 `commit_batch` 里，批只省掉每次提交的常数。
- **文档本身一样大，文件不是。** 两边都是每行 73–76 B，编码兑现了自己的话——okm 在这些字节里放了每行四个条目（主条目加三个索引）。SQLite 的 db 文件按装载态引用，没有 `VACUUM`：5 万行 71 B/行、10 万行 146 B/行，是聚簇 B 树接收交错插入后的页填充；所以空间问题在上文五百万行那一节正经回答，这里只给个轮廓。fjall 的 journal 与本文各处相同，是固定的 64 MiB 预分配，不计入数据列，只列在旁边。
- **本文没说的事。** 一台机器、单线程、热缓存；SQLite 的 autocommit 那一列逐次运行移动 2–3 倍，读它时按「每行几百微秒」看，okm 那一列才是稳定的。reduce、捕获与变更日志都不在这些表里，Parquet 也不在：这是同类型物的对照，不是对一个 store 的整案判断。

## 图：一百万条边，k 跳

10 万节点、平均出度 10，从 1 000 个种子出发。两边都把边钥成 `(src, dst)`，一跳只读键——SQLite 是 `WITHOUT ROWID` 表、主键即这个二元组，okm 是主键形如这个二元组的条目——所以一跳花的是一跳的钱，不是组装一行的钱。两边都对 `(节点, 深度)` 去重，也就是两条臂回答的是同一个可达性问题；这一点在计时之前先断言过。

| 跳数 | okm（fjall） | sqlite | 每条边读取的 ns |
|---|---|---|---|
| 1 | **9.82 ms** | 14.17 ms | 982 对 1 417 |
| 2 | **128.8 ms** | 158.0 ms | 1 171 对 1 436 |
| 4 | 2.161 s | **1.867 s** | 1 024 对 885 |

- **次序随深度翻转，而两边各自翻转的原因不同。** 一跳两跳是 okm 快 1.4 倍与 1.2 倍，四跳是 SQLite 快 1.16 倍。okm 的成本按**源**计、不按跳计：一个十条边的节点 10 µs，从第一跳到第四跳不变，因为那是每源开一次前缀扫的代价（是启动，不是它返回的那十个字节）。SQLite 的成本按**查询**计——递归 CTE 的机器，一跳时约 13 ms——而它的每行边际比 okm 便宜（覆盖走查 80 ns 对 400），所以一跳读的边越多，SQLite 越好看。深遍历是本文档里行存唯一赢的地方，赢在算术上，不在结构上。
- **这说明了该做什么。** 深走的杠杆不是更快的点读，是「一次扫代替 N 次」：前 frontier 是排好序的源集合，相邻的 N 个源就是一段区间。okm 今天表达不了——每个源都是自己的 `scan_keys`——SQLite 也表达不了，所以这个修法落在 okm 这一侧，做成多源一跳（已记进 PLAN.md）。
- **本文没说的事。** 一台机器、单线程、热缓存，SQLite 那侧跑在 13.9 MiB 的文件上、WAL 已排空。出度取 10、后继是散的：如果图里相邻节点在键序上也相邻，那就是另一种形状，两条臂都没有利用它。

## 空间：同一批行在 OKM、Parquet、PostgreSQL 18 与 InnoDB 里

`cargo run -p okm-core --release --example size_vs_parquet --features fjall`

五百万行订单，中等宽度：`u32`+`u64` 的主键、1 字节分类值、3 字节货币码、两个 `i64` 时间戳、两个 `u64` 标识、一个 `u16` 计数、约 20 字节邮箱、约 53 字节备注——写成 CSV 文本是 127.5 B/行。生成器带固定种子，所以每个 arm 看到的字节相同；`--emit-csv <path>` 把这批行导出，供本 crate 链不进去的引擎使用，下面的 PostgreSQL 与 InnoDB 数字就是这么量出来的。

各列统计的是什么：

- **okm** — 写入突发在重开后回放完、压缩（compaction）跑干净之后，store 自己的数据文件（`disk_space` 减去 journal）。journal 单列：它是一个有界的段，装着尚未落盘的尾巴，不是表的两份拷贝。
- **PostgreSQL 18.7** — heap + 主键 btree + 一个二级索引（`pg_relation_size`），`VACUUM ANALYZE` 之后。"压实"版本再加两棵 btree 的 `REINDEX`。
- **MariaDB 11.4（InnoDB，`DYNAMIC`，16 KiB 页）** — 聚簇索引 + 一个二级索引（`data_length`、`index_length`），`ANALYZE` 之后。"压实"版本再加 `OPTIMIZE TABLE`。
- **Parquet** — 单文件，arrow-rs 60，十万行一个 row group，两个 arm 都开字典编码。
- **三家的 WAL 都不计入**，因为数据库的日志不是它的表：本次装载 PostgreSQL 的 `pg_wal` 涨到 1.0 GB，InnoDB 的 `ib_logfile` 是预分配的 100 MB。只有 fjall 的 journal 必须列出来，因为它就躺在 store 目录里。

| 存储 | B/行 | 总量 | 是什么 |
|---|---|---|---|
| okm，仅文档 | 112.2 | 560.9 MB | 条目，无索引（逻辑 121.4 B/行） |
| okm，+ 一个二级索引 | 128.5 | 642.4 MB | 条目 + 索引（逻辑 153.4 B/行；旁边还有 50.9 MB 活 journal） |
| PostgreSQL 18.7，压实 | 220.8 | 1,104.0 MB | heap 788.7 + 主键 btree 157.7 + 索引 157.5 |
| PostgreSQL 18.7，装载态 | 231.2 | 1,156.1 MB | `REINDEX` 前，主键 btree 只填到 50% |
| MariaDB/InnoDB，压实 | 182.8 | 914.2 MB | 聚簇 740.3 + 二级 173.9 |
| MariaDB/InnoDB，装载态 | 188.1 | 940.5 MB | `OPTIMIZE` 前 |
| Parquet，zstd(1) | 33.0 | 165.1 MB | 字典 + RLE + zstd |
| Parquet，不压缩 | 115.6 | 577.9 MB | 只有字典 + RLE |
| 装载用的那份 CSV | 127.5 | 637.7 MB | 纯文本，作尺度参照 |

怎么读：

- **三家行存是一族，列存是另一族**。okm 128.5、InnoDB 182.8、PostgreSQL 220.8——都能答点查的引擎之间只差 1.7 倍；Parquet 比 okm 小 **3.9 倍**，却根本答不了点查。哪个重要是工作负载问题，不是格式排名。
- **okm 的字节去哪了**：逻辑 153.4 = 文档条目 121.4（键 15 + 值 106）+ 索引条目 32.0。落盘是 128.5 而不是 186：块内前缀共享在文档上值约 8%（121.4 → 112.2），在索引条目上则直接对折——逻辑 32 字节的条目落盘只花 16 字节，因为同一块里每个条目都从同一段命名空间与主键前缀开头。
- **PostgreSQL 的去哪了**：heap 每行花 157.7 B 装 119 B 的列数据。差的 38.7 B 是 24 字节元组头（23 + 对齐台阶）、4 字节行指针、按属性类型的对齐填充（四个 `int8` 逼得旁边的 `int4` 补空）以及页头。另外每行 63.1 B 是 btree——而主键 btree 是键的第二份拷贝，因为 PostgreSQL 的 heap 本身没有序。
- **InnoDB 的去哪了**：聚簇在主键上，省掉那份第二拷贝，代价换成每行 18 B 隐藏列（5 字节记录头、6 字节 `DB_TRX_ID`、7 字节 `DB_ROLL_PTR`）加 15/16 页填充。二级索引要把主键再带一遍，所以 16 字节的行它要花 34.8 B/行。
- **Parquet 在做什么**：115.6 那个 arm 里没有任何压缩器——只靠字典编码与 RLE，单个文件就比灌进去的 CSV 小，因为重复的分类值和邮箱域名塌成 id。剩下的 3.5 倍由 zstd 完成，吃的是那些熵不来自结构本身的列（备注文本、标识）。
- **压缩是一个开关，不是属性**：fjall 默认 keyspace 选项里块压缩是关的，PostgreSQL 只压 TOAST 得了的值（≥ 约 2 KB），InnoDB 要 page compression 或 `ROW_FORMAT=COMPRESSED`。给 fjall 开块压缩，okm 会明显低于两个 SQL 引擎，但离列存仍差得远——那段差距是编码，不是压缩器。
- **LSM 的数字取决于压缩跑到哪一步**：同一张表一百万行时带索引的 arm 读到 142.9 B/行，因为那次量到的是第一代 flush；五百万行的层已经合并过。引用形状（远低于两个 SQL 引擎），不要引用最后一位数。
- **索引在这个宽度上确实便宜**：声明一个二级索引，逻辑条目 32 B，落盘只多 16.3 B/行——而这正是 `includes(amount)` 每次写行都要付的那份。

按实测线性外推（单副本、不算副本）：同样一亿行，okm **12.9 GB**、PostgreSQL 22.1 GB、InnoDB 18.3 GB、Parquet 3.3 GB。

复现两个 SQL arm——同一份 CSV，各自用自己最窄的自然类型（PG 的 enum 是 4 字节 OID，InnoDB 的 `ENUM` 是 1 字节，这也是差距的一部分）：

```sql
-- PostgreSQL 18
CREATE TYPE order_status AS ENUM ('pending','paid','shipped','refunded','cancelled');
CREATE TABLE orders (
  org_id int4 NOT NULL, order_id int8 NOT NULL, status order_status NOT NULL,
  currency char(3) NOT NULL, amount int8 NOT NULL, created_at int8 NOT NULL,
  customer_id int8 NOT NULL, items int2 NOT NULL, email text NOT NULL, note text NOT NULL,
  PRIMARY KEY (org_id, order_id)
);
CREATE INDEX by_created ON orders (created_at) INCLUDE (amount);
\copy orders FROM 'orders.csv' WITH (FORMAT csv)
VACUUM ANALYZE orders;
SELECT pg_relation_size('orders'), pg_relation_size('orders_pkey'), pg_relation_size('by_created');

-- MariaDB 11.4
CREATE TABLE orders (
  org_id INT UNSIGNED NOT NULL, order_id BIGINT UNSIGNED NOT NULL,
  status ENUM('pending','paid','shipped','refunded','cancelled') NOT NULL,
  currency VARCHAR(3) NOT NULL, amount BIGINT UNSIGNED NOT NULL,
  created_at BIGINT NOT NULL, customer_id BIGINT UNSIGNED NOT NULL,
  items SMALLINT UNSIGNED NOT NULL, email VARCHAR(64) NOT NULL, note VARCHAR(128) NOT NULL,
  PRIMARY KEY (org_id, order_id), KEY by_created (created_at, amount)
) ENGINE=InnoDB;
LOAD DATA LOCAL INFILE 'orders.csv' INTO TABLE orders FIELDS TERMINATED BY ',';
ANALYZE TABLE orders;
SELECT data_length, index_length FROM information_schema.tables WHERE table_name = 'orders';
```

## 空间：变更日志要花多少，湖又还回来多少

开了 capture 的表付两笔账：它追加的帧，以及压实写出的基线——后者存在的唯一理由是「让读者有个起点」。两笔都携带**真相半边**连同 payload（ADR-0056）；索引、reduce、图面都是派生的，从不入日志。由 `changelog_size` 探针在空间表那同一批 1M 行上测得（经 `ChangelogStore` 写入，再调 `compact(0)`）：

| 项 | B/行 | 落盘 | 注 |
|---|---|---|---|
| 日志，增量段 | 130.0 | 130.0 MB | 2 个封好的段，64 MiB 旋转 |
| 日志，`compact(0)` 后的基线 | 125.4 | 125.4 MB | 把真相半边整扫一遍再写成段 |
| 库，带一个二级索引 | 142.9 | 142.9 MB | 上表中的带索引分支 |
| 湖的导出，按今天的写法 | 36.3 | 36.3 MB | parquet zstd(1) + `okm_op`/`okm_slot`/`okm_seq`；ADR-0071 §5 之前是 120.2 |
| parquet zstd(1)，同一批行 | 33.0 | 33.0 MB | 无变更列 |
| lance v2，默认编码 | 39.5 | 39.5 MB | 4 个文件，写入 0.2 s |

三件事值得读出来：

- **每写的帧开销是 8.6 字节**（4 字节帧长、1 字节 op 计数、3 字节 op 头，落在 15 字节的键与 106 字节的值上）：实测 130.0 对逻辑 121.4，约 7%。它是固定的，所以 20 字节的行要付 40%。
- **日志是唯一没有前缀共享的拷贝。** 对库的文档半边（112.2 B/行）它更大；对带索引的库是 0.91×。
- **基线是一次全状态拷贝**，所以稳态是 `1 × 表 + ≤ 1 GiB`，而 1 GiB 这个默认值比一张不到 1 GB 的表还大：5M 行时那个窗口单独就是 214.7 B/行。于是开了 capture 的整机口径约为表的 2 倍——5M 行时 253.9 B/行，而库本身是 128.5。

一个写入速率会把它变成什么（130 B/写、64 MiB 段、1 GiB 压实触发）：

| 写/秒 | 字节/秒 | 每天 | 段多久封一个 | 压实多久触发一次 |
|---|---|---|---|---|
| 1 000 | 0.13 MB | 11.2 GB | 8.6 分钟 | 2.3 小时 |
| 10 000 | 1.3 MB | 112.3 GB | 52 秒 | 14 分钟 |
| 100 000 | 13 MB | 1.12 TB | 5.2 秒 | 1.4 分钟 |

日志是提示，不是 WAL：帧是 at-most-once、不逐条 fsync，所以迁移最后仍然以对旧库的一次 reconcile 扫描收尾。

同一批行在湖那边的开销现在是 **36.3 B/行**：`snapshot::parquet_io` 用 zstd level 1 写（ADR-0071 §5），同一个文件在设上 codec 之前是 120.2，多出来的差额是那三个变更列（同批行不带变更列的 parquet 是 33.0）。

## 动态 codec 的税（动态形态对 Rust derive，同一份声明）

| 路径 | dynamic | derive | 税 |
|---|---|---|---|
| key encode | 40.0 ns | 5.1 ns | 约 7.8× |
| payload encode | 84.2 ns | 107.7 ns | 约 0.8×（这里 dynamic 更快） |

key 上的解释器税真实存在，但绝对尺度极小（40 ns 对 5 ns——都远低于任何一次引擎操作）。payload 的反转（dynamic 比 derive 快）说明 derive 的 String TLV 路径分配得比走一遍 schema更多——值得以后查，不是阻塞项。dynamic 的 decode 基准随 PyO3 绑定工作一起落地。

### 条目生产：按名字读文档 vs 按字节切 payload（2026-11-21）

一行、两个已声明的面——一个 hot 字段、一个 covered 字段、一个 cold `Str` 尾段：

| 路径 | 均值 |
|---|---|
| `dynamic-tax/index_entries/plain_from_names` | 187.7 ns |
| `dynamic-tax/entry_layout/plain_from_bytes` | 27.1 ns |

前者按名字读文档：每条条目的每个字段一次 map 查表，每个键、每个 includes 段各一个新 `Vec`。后者是编译后的 walk，直接切写路径已经编好的键字节与即将落库的 payload 字节（ADR-0076 §1）；两者产出的条目逐字节相同（`okm-core/tests/entry_layout_test.rs`）。动态写路径现在跑的就是这个差，它也是「在声明到来时编译 `Plain` 面」的理由。

## 变更日志的捕获税

`cargo run --release --example changelog_tax -p okm-core --features fjall`（9 轮配对 × 5,000 次 put，每轮翻转顺序，取各轮比值的中间值——两个 fjall store 各自按自己的节奏做 compaction，所以不成对的中位数会漂）：

| 路径 | 均值 |
|---|---|
| put，无日志 | 1.32–1.55 µs |
| put，被捕获 | 1.37–1.71 µs |
| 捕获税 | **+84 到 +99 ns/次写，+6.9% 到 +8.5%**（一次离群：+54 ns，+5.4%） |

本机六次运行：+54/+5.4%、+84/+7.2%、+95/+8.5%、+99/+6.9%、+132/+4.7%，以及一次早期未配对的运行打印出负税（配对轮次修的正是这个）。读作 **约 +50 到 +135 ns/次写、5% 到 8%**，取约 90 ns。

这份税是帧的编码加一次 memcpy 进段缓冲：16 B 的键和约 45 B 的 payload 下，它远不到一次持久化put 的十分之一，也不碰 store 自己的成本。散布来自机器而不是代码——两条臂是两个各自按自己节奏compaction 的 fjall store，这就是数字取自逐轮翻转顺序的配对轮次的原因。

量度对象是 `fjall_tmp`，一个持久化 store——捕获税只有对着它才诚实。内存引擎在此之前根本不能用于这件事：`SlatedbSync` 在每次 `put` 上 await `WriteHandle::await_durable`，而持久化要等下一次WAL flush，slatedb 的默认间隔是 **100 ms**——实测每次 put 101 ms，平的一条线，与 store 规模无关（300 次 put = 30.3 s），这就是 `cargo bench … write-changelog` 看起来像挂死的原因。内存引擎现在跳过这个等待（对象存储随进程一起消失：没有东西需要恢复），同一段循环跑 5 ms（**约 17 µs/put**，快 6,000 倍）。

## 参照：对照网络 KV 服务（Redis，公开数据）

公开的 redis-benchmark 数据（官方文档，同可用区的 r7g/c6i 测量）：一次 GET/SET 是**约 100–300 µs p50**（loopback 或同可用区 TCP；单核约 145K ops/s，流水线约 1.5–1.8M ops/s）。各篇公开分析的拆解是一致的：哈希表查找约 50–100 ns，其余全部——RESP 解析/序列化、内核系统调用、网络往返——占这次操作的约 97%。值的大小线性放大网络那一侧（1 MB 的值约 12 ms）。

OKM 是**进程内库**——与「进程内缓存」那类数字同属一类（31 ns 哈希查找 + 指针），不属于网络服务那类。上面基线的单次操作成本恰好落在一个进程内 store 该在的位置：

| 操作 | Redis（网络，公开数据） | OKM（进程内，基线） |
|---|---|---|
| 点查 | 约 100–300 µs | 42 ns（put+get 路径）/ 带索引回表约 130 ns |
| 点写 | 约 150–300 µs | 1.3 µs（语义：主表 + 索引条目 + reduce fold） |
| 裸批提交 | 流水线约 0.6 µs/操作（16 深） | 约 41 ns/操作 |
| 扫一个前缀值的条目 | N 次往返（或 SCAN 迭代） | 约 120 ns/行，一次调用 |

诚实地读这张表：

- 三到四个数量级的差距是**网络**，不是服务器质量——Redis 自己的哈希查找是 50–100 ns，与 OKM 的
表操作同类。拿 Redis 的*总*延迟比 OKM 的*核心*延迟，比的是栈里不同的段。
- OKM **输给** Redis 的东西——没有结构性的，因为这个比较单位本身是错的。Redis 永远是「缓存服务 +
在其上提供 API 的应用」；Krystallizer 这类服务正是那个应用，所以诚实的单位是**OKM+服务 对 Redis+服务**。「多客户端/共享状态/TTL」这张清单在两种情况下都活在服务层：并发访问是服务的连接面（WS handler，无论用哪种存储并发度都一样），跨实例的共享状态是部署问题（OKM 或以共享引擎承载、或分片实例，ADR-0010 §5 的 bare/hosted 两种形态就是这套词汇），TTL/过期本来就是应用逻辑，Redis 也从来没替你实现过。应用改用 OKM 建模而不是 Redis 模式，得到的是：语义写（一次 put = 主表 + 索引 + reduce，而不是 N 次往返 + 客户端记账）、有 schema 的字节（每一跳不用序列化/反序列化）、以及有序结构（前缀扫描）而不用 ZSET 的各种变通。
- 部署拓扑：Redis 的是固定的（网络服务器、它自己的持久化、它自己的淘汰策略）；OKM 的是自由组合
——进程内引擎（本基线）、分片的 bare host（一个分片一个引擎，由编排器路由）、承载式多租户段（一个引擎，多个 `NestStorage`（配合 `#[ok_ns]`）执行器）、或一个形如 Redis 的网络服务（服务连接面后面的 RemoteStore——WS-CHANNEL 集成）——每种形态都只隔一个构造函数调用，字节格式在所有形态下都一样。
- 吞吐：Redis 单核约 145K ops/s（受 I/O 限制）；OKM 单线程约 700K 语义 put/s（每次 1.3 µs）。
诚实的说法是：作为进程内 Booth 存储（OKM 的设计点），网络服务的延迟下限是一笔可以直接删掉的成本——若确实需要网络面，把 host 包进服务的连接面，就能重建 Redis 的形状而不带 Redis 的模式。

## 追加日志的写路径（`okm-series`）

`cargo run -p okm-series --release --example series_tax`——50,000 条记录写进一个 part，64 KiB 块，一个桶，三种体形状（前两种 256 个不同体，第三种每条一个）。字节数是确定的；时间是单次运行的数字，在负载高的机器上重跑会浮动到两倍（同一形状、同一份二进制，四次运行量到 872、1,083、1,494、1,826 ns/记录）。看列的顺序，不要看具体数字。每次 append 现在还要读一次日志的钟，因为调用方不能提供时间（ADR-0046 §2）。

| 工作负载 | 形态 | 字节 | B/记录 | 比裸数据小 | 写 ns/记录 | 读 M 记录/s |
| --- | --- | --- | --- | --- | --- | --- |
| 重复文本 | 不压缩，字典开 | 1,419,466 | 28.4 | 3.3x | 347 | 9.3 |
| 重复文本 | 不压缩，字典关 | 4,984,033 | 99.7 | 0.9x | 862 | 8.8 |
| 重复文本 | zstd 1，字典开 | 64,517 | 1.3 | 73x | 357 | 15.6 |
| 重复文本 | zstd 1，字典关 | 249,694 | 5.0 | 18.9x | 812 | 15.2 |
| 重复文本 | zstd 3，字典开 | 58,437 | 1.2 | 81x | 348 | 17.3 |
| identity 密集 | 不压缩，字典开 | 1,302,483 | 26.0 | 1.4x | 353 | 8.8 |
| identity 密集 | 不压缩，字典关 | 2,062,171 | 41.2 | 0.9x | 386 | 8.5 |
| identity 密集 | zstd 1，字典开 | 29,136 | 0.6 | 62x | 348 | 7.2 |
| identity 密集 | zstd 1，字典关 | 104,812 | 2.1 | 17.3x | 363 | 7.3 |
| identity 密集 | zstd 3，字典开 | 29,094 | 0.6 | 62x | 318 | 10.2 |
| 每条一个唯一 id | 不压缩，字典开 | 3,340,331 | 66.8 | 1.1x | 857 | 8.1 |
| 每条一个唯一 id | 不压缩，字典关 | 4,090,999 | 81.8 | 0.9x | 894 | 5.6 |
| 每条一个唯一 id | zstd 1，字典开 | 251,179 | 5.0 | 15.3x | 872 | 7.4 |
| 每条一个唯一 id | zstd 1，字典关 | 259,980 | 5.2 | 14.8x | 683 | 6.3 |
| 每条一个唯一 id | zstd 3，字典开 | 250,453 | 5.0 | 15.3x | 859 | 5.6 |

块大小，同样 50,000 条唯一 id 记录，zstd 1，字典开：

| 块 | 写 ns/记录 | 盘上块数 | 字节 |
| --- | --- | --- | --- |
| 16 KiB | 2,267 | 235 | 276,179 |
| 64 KiB | 942 | 59 | 251,179 |
| 256 KiB | 556 | 15 | 245,302 |

怎么读：

- **在 64 KiB 块下压缩是免费的，这就是它默认开着的原因。** 一个块约每 1,000 条记录才压缩一次，
codec 的成本落在运行间的噪声里；在两种压得动的形状上，压缩路径甚至比不压缩更快，因为写系统调用搬的字节少了 20–70 倍。
- **块大小比压缩级别更值钱。** 每块的工作（压缩、写、fsync、索引行）压过每条记录的工作：16 KiB
块每条记录 2.3 µs，256 KiB 块 0.56 µs。级别 3 在高度重复的数据上买回 9% 的字节，别处量不出来。
- **索引故意不逐块 fsync**——它是派生数据，adoption 会重建它。去掉第二次 sync 让写路径在 64 KiB
块下从 1,345 降到 882 ns/记录。
- **字典和 codec 不可互换。** 在闭环值上，interning 在 codec 看到之前就去掉了重复：在压缩之上
再少 4 倍的字节，且没有写时成本（872 对 683 ns/记录是反例）。每条一个唯一 id 时，它为 3% 的字节花掉约 15% 的写时间——那个形状就是 `Config::dict = None` 的用途。
- **读是 5–17 M 记录/s**，一次解一个块，调用之间不缓存任何东西；散布反映的是每个块解压要多少
工作，不是它装了多少条记录。
- 单线程，NVMe 上的 XFS（本机 `/tmp` 不是 tmpfs，所以逐块 fsync 是真的），无并发读者，每次运行
59 个块。

## 一百万条日志记录：okm-series 对 Parquet

`cargo run -p okm-series --release --example log_vs_parquet`——同样的百万条记录写两遍，一遍写进日志，一遍写进 Parquet 文件（arrow 60，ZSTD 级别 1，字典编码开，两边都是默认值）。记录是一个真实的日志行：level、service、host、一条 message（里面带 id 和延迟）、一个 32 位十六进制的 trace id、一个 latency、一个 status、一个 tenant。八个字段里有两个每条唯一，三个是5/8/16 个值的闭环集。

测试先打印基线——生成一条记录 195 ns，构造完 `Body` 302 ns——所以两边都不为测试自己的运算付账。

| 写入方 | 字节 | B/记录 | MB/s | 写 ns/记录 |
|---|---|---|---|---|
| okm-series，zstd 1，字典 | 56,087,068 | 56.1 | 28.4 | 1,881 |
| okm-series，zstd 1，无字典 | 60,123,961 | 60.1 | 33.7 | 1,703 |
| okm-series，不压缩（无 codec、无字典） | 165,774,882 | 165.8 | 66.6 | 2,374 |
| parquet，65,536 行/组 | 44,819,259 | 44.8 | 65.8 | 650 |
| parquet，4,096 行/组 | 48,393,042 | 48.4 | 68.3 | 676 |

| 读取方 | 全量扫描 | 单条 |
|---|---|---|
| okm-series | 2.64 M 记录/s | 52 µs（`read(offset, 1)`） |
| parquet，65,536 行/组 | 9.84 M 记录/s | 6,618 µs |
| parquet，4,096 行/组 | 8.39 M 记录/s | 887 µs |

怎么读：

- **Parquet 小 20%，写快约 3 倍。** 列式编码加按列的字典编码，在字节上就是比交错记录更好的答案；
而且写入方一次攒一个 row group，而不是每 64 KiB 压一次。
- **只有日志能按地址取一条记录。** 52 µs 对 887 µs 不是调优差距：Parquet 没有钩子能到第 *n* 行
而不解它所在 row group 的列，所以 4,096 行/组是它在这个用途上**最便宜**的形态，65,536 行/组要6.3 ms。日志按偏移 seek，解一个块，然后停。
- **全量扫描的数字不可当同类比。** Parquet 的扫描交回 Arrow 数组；日志把每条记录物化成带八个值、
五个自有字符串的 `Body`。只要一列的调用方应该去读 Parquet。
- **一次点读就是一次解压，外面套一次 open。** 示例把各段分别量了，加起来就是上面那个数：

| 每调用一段 | µs |
|---|---|
| `read_from(one offset)` —— 解压并扫描一个 64 KiB 块 | 43.2 |
| 扫目录、每个 part 读一次头、排序（`parts_by_offset`） | ~8 |
| `PartReader::open` —— 头、footer、字典、70 KB 索引 | 11.3，**现在每个 part 只付一次** |
| `File::open` | 0.6 |

  所以块大小才是旋钮：64 KiB 块意味着一次点读要解压 64 KiB，256 KiB 块会压低写成本、放大这一点读。
  索引**不再**被解析两次——排序 parts 以前要打开每个 part 读它的索引，那在 68 µs 里占 5 µs（头里就有
  同一个答案，0.6 µs 拿下）；之所以占比这么小，是因为索引早就改成读一次再切片，不再逐行读。`Log` 现在
  按 part 缓存解析好的 reader，键是文件长度——这成立是因为 part 只追加、只会变长（封存时改名，路径就是新
  键，所以封存后的 part 自然是一次新查找）。同一个调用因此从 62 µs 降到 **51.5 µs**，`parts()` 从 18.4
  降到 8.0；剩下的是解压，那是格式问题。

- **字典在这个形状下几乎不赚钱，而在下面那处修复之后也不再赔钱。** 7% 的字节换 8% 的写时间：
八个字段里有两个每条唯一，分档把它们留在内联，字典只去掉了 29 个不同字符串。真正吃字典红利的是闭环集形状，上一节的表说明了这点。

### 这个测试抓到的两个缺陷

两个在 50,000 条量级都看不见，都在产出上面数字的那一轮里修掉了。

1. **part 索引是一行一次 `read` 系统调用读的。** 无缓冲的 `File` 每次调用约 200 ns，与大小无关；
一百万条记录的 part 有 2,214 个块，于是每次点读在碰到记录之前先付 429 µs 的系统调用。整份索引读一次再切片，把 `read(offset, 1)` 从 472 µs 降到 67 µs（`parts()` 从 429 µs 降到 23 µs）。排序 parts 现在根本不打开 part——头里就带着第一个偏移——2026-10-31 那次运行里同一个调用是 62 µs，同一天加上 reader 缓存后是 51.5 µs。
2. **词表的频率表以自有 `String` 为键。** 每个还没被 intern 的字符串都为计数分配了一份拷贝，于是
「每条唯一」的字段——比如 trace id——把表塞满永远到不了分档所要求的第二次出现的字符串。在这个形状下，那是两百万个活着的 `String` 和每条 1,077 ns（把表改成以字符串的 64 位散列为键、并给表加上 2^20 个跟踪字符串的上限之后，2,859 → 1,862 ns）。散列碰撞只可能让一个实际只出现一次的字符串被提升；它无法解析成错的文本，因为块和 `promoted` 表都以字符串本身为键。

## 尚未 bench

- fjall / slatedb 引擎路径（feature bench）
- 远程 round trip（经 okm-wire + NestStorage 泵的带帧 put）——卡在 WS/传输集成落地
- 大 group cardinality 下的 reduce fold（当前表：单 group）
## 一条查询的时间去哪了

在 memtable 已封存的 fjall 上，一次带回表的 1000 条索引查询耗时 943.8 µs：引擎读索引项 157.7 ns/条（16.7 %），回表点读 758.7 ns/条（80.4 %），物化 20 ns（2.1 %）。其中真正属于"查找"的部分——块索引里的一次下降——是 2.76 µs，占整条查询的 0.3 %。完整表格、语料与归因见 `query-cost-attribution.md`，harness 为 `okm-core/benches/query_cost.rs`。
