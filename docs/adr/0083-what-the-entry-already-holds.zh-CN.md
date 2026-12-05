# ADR-0083：条目自己带着的东西就是答案

**Status：** 2026-12-05 裁决，暂无代码——工作就是本记录开出的那条 PLAN 项。数字取自 `docs/internals/benchmarks.md` 的跨存储对照（「同一批行进一个 SQLite 文件」），10 万行，一台机器。

三笔成本，按值得做的顺序排：只答键、然后把每一行再读一遍的类型化主键扫描；一个按「倒扫自己的 op 列表」作答的批；一次拷贝引擎还持有着的字节的走查。三笔都不是引擎的、也不是 SQLite 的。10 万行时，第一笔是 2.07 ms 那一页里的 1.6 ms（SQLite 每行 195 ns 的 11 倍），第二笔是每行 14.1 µs，而逐行 put 只要 6.2–7.0——成批路径比不成批还慢，SQLite 那一侧同一件事是每行 2.8–8.5 µs——第三笔是覆盖走查每条 32 ns（363 对 331）。

## Context

**那一页。** `scan_keys(&PrefixProbe<K>)` 走表的主条目，从每条里解出 `K`。主条目是 `[header][slot 0][key] → payload`：迭代器把两半都交回来，`scan_keys` 留下键、丢掉值（`let (full, _value) = item?`）。于是想要行的调用方要逐键再走一次 `get_row`，这一页的代价是一次主表走查（每 1 000 行 0.38 ms）加 1 000 次点读（每次 1.84 µs）。裸 fjall 把同样 1 000 条**连值**走完只要 448 µs，裸 redb 183 µs——redb 已经等于 SQLite 自己的每行 195 µs。第二次读占了那一页的 75–80%，而它不是存储的账。

**那个批。** `Batch` 是一段字节缓冲加 `ops: Vec<OpSpan>`，`BatchStore::get` 靠倒着扫 `ops` 找键。对一行的批这是对的形状，对一千行的批就是二次的：每一行的 `save_with_prev_into(prev = None)` 都要经这个视图读上一行，于是 1 000 行的一批（约 4 000 个 op：每行主条目加三个索引条目）每次提交要做约 200 万次 op 比较。实测：10k、50k、100k 三档都是成批每行 14 µs 对逐行 6.2–7.0——这个比值不随规模变化，正说明它是那次扫描，不是引擎。

**主键为什么没法说「把行给我」。** `parts` 存在，命名的正是这件事：`Parts<I: KvIndex>` 与 `Fields`、`Key`、`Row`、`Include`，而 `Row` 的注释就是「唯一会读 store 的 part」。但 `I` 是索引：derive 每个 `#[ok_index]` 发一个 marker，主键槽位（`PRIMARY_SLOT = 0x00`）不是其中之一。于是唯一一种「值本身就是 payload」的条目，恰好是那个没法点名 `Row` 的条目——而在二级索引上点名 `Row` 是一次回表、不是捷径，因为那种条目的值是 `includes` 字节。

**那些拷贝。** 每条目以 `(Vec<u8>, Vec<u8>)` 越过引擎边界：fjall 适配器的 `guard_item` 把两半从引擎已经持有的视图里拷出来（`k.to_vec()`、`v.to_vec()`，`fjall_backend.rs:220`），扫描再把键拷一次进 `RawHit` 的 segment 与 tail。引擎本身不是障碍——fjall 的 `Slice` 是块里的引用计视图，redb 的 `OwnedRange` 直接给页缓存里的切片。同一段走查实测：带拷贝每条 363 ns，不带 331（`fjall/index_scan_nocopy`）。

## Decision

**1. 主键是一个零字段的访问方法，`Row` 读它已经拿到的那条条目。**

`KvIndex` 增加一个关联常量 `CARRIES_ROW: bool`（默认 `false`）：它说明条目的值**是**什么。每个声明出来的索引都答 `false`——它的值是 `includes` 段——而每张表恰好有一个访问方法答 `true`：`Primary<R>`，okm-core 里的一个泛型零字段 marker，`FIELDS = &[]`、`INCLUDES = &[]`、`KEY_PREFIX = &[]`、`Fields = ()`、`Covered = ()`、`SLOT = PRIMARY_SLOT`。它按文档泛型，而不是由 derive 每篇文档生成一个，因为它什么都没声明：没有字段表、没有自己的 slot、没有 schema 条目、没有写路径。它是对一个已经存在的布局的只读视图，所以每张表多一个生成的 marker 等于给一个没有声明的东西起名字——而生成的名字是调用方必须拼出来的名字。

`Part::Row` 于是在 `CARRIES_ROW` 时直接从已有的值作答，否则回表。解码不是只调 `R::decode_payload`：它走 `Collection::decode_row`，即 `get_row` 里不读库的那一半，于是内嵌引用与 vocab 标签的解引用与点查完全一致——扫描返回一份填法不同的文档，等于从后门长出第二种行形状。`Hit` 因此带两个闭包，`fetch`（键→行）与 `decode`（载荷→行）；`decode` 在索引扫描上是死重量，只占一个空指针。

探测的含义在这里略有不同，机制是一个分支：在索引上，探测命名的是**字段**前缀，必须落在条目的字段段内；主键没有字段段，所以探测命名的是**键**前缀，伸进尾段。`Scan::matched` 读 `CARRIES_ROW`，改问另一个问题——条目是否至少装得下探测命名的那些字节——而前导字节已经由区间边界钉住。

`scan_keys` 保留，且不是同一个问题的第二个动词：它还会过滤出**恰好完整**的键（`PrefixProbe::taken`），这是截断键前缀需要的。主键扫描则把前缀区间里的每一条连同完整键一起答出来，那才是一页行走需要的形状。`scan::<Primary<R>>(probe).parts::<(Key,)>()` 是一般形式；「要哪一份 payload」的轴是 parts 元组，仓库已经把这类问题都放在那里（ADR-0005、ADR-0035）。

**2. 批按键作答，不扫自己的 op。**

`Batch` 在 `ops` 旁边带一个哈希索引：`HashMap<u64, u32>`，从键的哈希到持有它的最新 op 下标。`BatchStore::get` 先哈希、再查、然后比那一位下标上的字节（哈希碰撞时从那里退回倒扫，也就是现在的代码在所有情况下都做的事）。`Batch::clear` 与 op 一起清它；`put`/`del` 覆盖自己哈希下的那一项（最新者胜，这正是今天倒扫实现的契约）。

这个索引每个 op 约 16 B，且只有用到它的写者才会构建——直接提交给 store 的批永远不碰它——所以一行的写路径（默认形状）不付任何代价。

**已测到什么，两半。** 批的键索引同日落地：成批导入在 10k / 50k / 100k 上是每行 10.8 / 10.9 / 11.0 µs（降 22%，不随 store 规模变化）。所以那次 op 扫描约占差距的三分之一，而原先那段推算（本段替换掉的）是错的：剩下的不是那次走查，而且成批那一列每行还要读它的前一行，逐行 `put` 那一列不读。

「主键成为访问方法」那半随后落地，且比推算更好：10 万行时一页 1 000 行，fjall 上 2.07 ms → 0.48 ms（4.3 倍）、redb 上 1.39 ms → 0.24 ms（5.9 倍）。裸引擎连值走同一段窗口是 448 µs 与 183 µs，所以余下高出的部分就是载荷解码——每行 33 ns 与 52 ns。对 SQLite 的 191–195 µs，这一页现在是 2.5 倍（fjall）与 1.2 倍（redb），而不是 10 倍与 7 倍。

**3. 零拷贝走查做成 visitor，架在引擎自己的字节上，且止步于集合算子。**

`VirtualStorage` 增加一个方法，带默认实现：

```rust
fn scan_range_visit(&self, begin: &[u8], end: Option<&[u8]>,
                    f: &mut dyn FnMut(&[u8], &[u8]) -> ControlFlow<()>) -> Result<()>;
```

默认实现循环现有 `scan_range` 再调 `f`，于是借不出字节的引擎得到正确行为、付出与今天完全相同的代价——这是一个可选能力，不是新义务。两个引擎 override。redb 本来就把字节握在手里：`RedbScan` 迭代的是 `OwnedRange<&'static [u8], &'static [u8]>`，`k.value()` 就是页缓存里的切片，所以它的 override 递给闭包的是真借用、每条不分配。fjall 从 `Guard::into_inner()` 拿到的是引用计的 `Slice` 视图，`as_ref()` 不是拷贝——那个 override 就是我们量到的 331 ns，带 `Vec` 拷贝是 363。

单流动词搬上去：`scan_keys`（于是那一页）、覆盖走查、`count`、导出、变更日志的追加。集合算子不搬：交集要两个流同步前进，回调拉不动，为迁就它去缓冲一侧会比它省下的拷贝更贵。`scan_range` 保留——给那些算子用，也作为 visitor 默认实现所对照的定义。

两条约束属于决定本身、不属于实现细节。切片只在这次调用内有效，调用方要留什么就拷什么（定宽主键、解出来的 include——16 字节，不是整条）；闭包不得在同一个快照上再开游标。第二个面必须与第一个面逐字节一致：默认实现让这份一致性免费，因为它**就是**迭代器，而每个 override 才是被测的东西。

**顺序，不是二选一。** visitor 在 363 ns 的走查里换回 32 ns（9%；把模型自己的 `RawHit` 拷贝也算上是约 15%），而决定 1 与 2 在各自路径上各换回 3–4 倍。它是第三步，排在两者之后。

## Rejected

**加第二个动词（`scan_rows`、`scan_documents_lazy`）。** 同一个问题换个名字：「你要哪一份 payload」已经是类型参数，而动词会把答案将来的每一部分（主键的 fields 是空的、includes 不存在）分叉成一套平行的 API。`parts` 才是这个答案该在的地方；主键缺席它是遗漏，不是设计。

**改 lending iterator，而不是 visitor。** `ScanIter` 是带「一个 arm 一台引擎」的 pub 枚举，把 item 从 `(Vec<u8>, Vec<u8>)` 换成借用，要重写全部九个 `scan_range` 实现（`fjall`、`redb`、`nest` 三处、`changelog`、`testing`、`okm-vector` 的夹具、默认实现），把每个消费者（`okm-query` 的集合算子、`graph`、`wire`、湖、wasm）从 `for` 循环改成对借出 `next` 的 `while let`，并动引擎契约本身（ADR-0010）——换回来的东西 visitor 一分不少、且这些一个都不用动。fjall 根本给不出借用条目：`Guard::key`、`Guard::value`、`Guard::into_inner` 全都消耗 guard 并答 owned 的 `Slice`，`lsm_tree::IterGuard` 同一形状，所以借出式契约还得先等一次上游改动，默认引擎才履行得了。

**每次 `get` 重建一个有序列索引。** 推入与读取交错时仍是每行 `O(n log n)`，而这正是 `save_with_prev_into` 的形状。

**给每一列都声明 `includes`，让扫描都能覆盖。** 那是本 ADR 问题的写侧镜像：把成本摊到每次写，而且只对调用方猜对的那几列有用。

## Consequences

`Hit::value()` 的含义随访问方法而变——主键上是 payload，索引上是 `includes` 字节——所以 `Hit` 要写明这一点，而读它的两个 `Part`（`Row`、`Include`）是唯一按 `CARRIES_ROW` 分叉的地方。主键上的 `Part::Include` 是编译期空选择（`INCLUDES = ()`），不是运行期判断。

主键 marker 按文档发出，于是手写 `KvIndex` 实现（测试、binding）不再是让一张表可扫的唯一办法——但组装路径不多一个参数：marker 是类型，不是值，`Collection` 不知道它存在。

`scan_documents_raw` 保留：它答的是两个槽位（ADR-0035），不是这个动词。

**这件事不修的东西。** 覆盖走查对 SQLite 覆盖索引的那 4.7 倍是引擎迭代器的账：visitor 把它里面的拷贝拿走（9%），而每条目在 memtable 与 SST 之间归并、做一次 MVCC 比较的那部分原地不动——要补上它得换引擎或让记录内联，而不是改读路径。点查、写与导入本来就在 okm 这边；那一页、成批导入与这些拷贝是对照找到的三个可量的洞，这个决定把它们补上。