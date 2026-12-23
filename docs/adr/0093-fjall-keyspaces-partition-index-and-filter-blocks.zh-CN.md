# 093 — fjall keyspace 在所有层都分区索引块与过滤块

**状态：** Accepted（2026-12-23）——已落地于 `okm-core/src/engine/fjall_backend.rs`

## 背景

一个 118 MB 的 fjall store（skiff，单 keyspace，5 535 条活键 / 0.9 MB payload）上，存在键的点读平均约 0.37 ms，而不存在键的点读只要 0.6 µs。对 426 个存在键逐个计时得到 p50 = 4 µs、p90 = 900 µs、max = 2.6 ms——快的占多数、慢的是尾巴，并不是一个均匀成本。对这个循环做 `strace` 看到了原因：426 次 get 里有 192 次在同一个偏移上做了一次 6 306 064 字节的 `pread64`（文件头写着 `type=Index`、`data_len=6 306 031`），是那张 65.7 MB 表的索引块；另有 1 次读的是 44.2 MB 表 15 079 957 字节的索引块。426 次 get 一共读了 1.27 GB。`major_compact` 之后同一批键是 2.2 µs（1 张表、5 533 条、348 KB）。

store 里存了约 243 000 条条目（5 535 条活键，其余是迁移导入、History 表清退和反复重建面留下的墓碑与旧版本）；表里还留着已退役 History 表的千字节级 URL 键，索引块才到 MB 级。但体积本身不是缺陷——排过序带块索引的表，点读本来就是 O(log blocks)。缺陷在于它读的是哪一块、以及谁把它留住：

- lsm-tree 3.1.10 默认：`index_block_pinning_policy [true, true, false]` 只对 L0/L1 pin 索引块；`index_block_partitioning_policy [false, false, false, true]` 只从 L3 起分区。L2 恰好是既不 pin 又不分区的那一层，它的表走 volatile 全量索引块：每次 lookup 都要重新过一遍整个索引块，块缓存未命中就是整块 pread 加校验和。
- `filter_block_pinning_policy [true, false]` 与 `filter_block_partitioning_policy [false, false, false, true]` 是同一个形状：L1/L2 的过滤块既不 pin 又不分区，随键数增长（10 bits/key 约 1.25 B/key），表一大同样出事。
- fjall 的 `CreateOptions::default()` 逐字照抄了这四条策略；okm 的 `FjallStore::open` / `from_db` 用的就是它。

分区的表则把顶层索引（TLI）留在内存，索引本身存成约 4 KiB 的分区块；一次 lookup 查 TLI、读一个分区块、读一个数据块，与表大小和键长无关。

## 决定

`fjall_backend::keyspace_create_options()` 成为 okm 创建 keyspace 时唯一的选项来源，索引块与过滤块在所有层都分区：

```rust
KeyspaceCreateOptions::default()
    .index_block_partitioning_policy(PartitioningPolicy::all(true))
    .filter_block_partitioning_policy(PartitioningPolicy::all(true))
```

其余都是 fjall 默认（4 KiB 数据块、restart interval [10, 16]、bloom [FPR 1e-4, 10 bits/key]、hash ratio 0、压缩 [None, None, Lz4]、Leveled 比 10 且表目标 64 MiB、memtable 64 MiB）。pin 策略不动——分区之后 TLI 在表打开时读一次进内存，不再有「未分区的索引块要不要 pin」这件事。

fjall 把 create options 烘进 keyspace 创建那一刻（存进 meta keyspace，恢复时由 `CreateOptions::from_kvs` 读回；`Database::keyspace` 对已存在的 keyspace 直接忽略 options 参数）。所以这条策略只对改动之后新建的 keyspace 生效：消费方已有的 store 要把行复制进一个新 keyspace。布局的其它什么都没有变——编码、键、表都不变。这条选项函数留在 crate 内部：需要 keyspace 句柄的维护操作以 `FjallStore::major_compact()` 暴露，fjall 的 `KeyspaceCreateOptions` 不出现在 okm 的公共面上。

## 为什么 fjall 的默认不是 `all(true)`

pin 与分区回答的是同一个问题——「lookup 怎样拿到那张把键映射到数据块的块，又不读太多」——只是对应不同的表尺寸，而浅层的表本来就 pin 在内存里：索引块小、整张表生命周期内常驻内存，分区只会多出 TLI 分配、一层间接和分区元数据，没有收益。深层的表块数一多就没法划算地 pin，分区才是有界做法——所以是「pin L0/L1、L3+ 分区」。两条策略本意是覆盖中间各层；错位在 L2：pin 那个数组只有三项（`[true, true, false]`），分区那个数组的第一个 `true` 在第 3 位（`[false, false, false, true]`），两边对 `get(2)` 都是 false。对 okm 创建的 keyspace 来说 L0–L2 也分区代价可以忽略（小表的分区就一块），所以直接全开，不去追这个缝。反过来把大的 L2 索引块 pin 进内存会让内存随每张表的数据量增长，不是解法。

## 其它引擎

- **redb**（`redb_backend.rs`）：没有对应的旋钮，也没有这种失败方式。COW B-tree 不存在另存的 per-table 索引块：每个节点（含内部页）都被 page size 限制死在 4 KiB（默认），lookup 就是沿 `depth` 个页下降，由字节预算的页缓存承载（redb 5.0.1 默认 1 GiB 上限）。没有 MB 级大块可供 pin 或分区。`RedbStore::open` 保持 `Database::create(path)` 默认，不用改。
- **EphemeralStore**：没有磁盘块。
- **slatedb**：只作一致性夹具（ADR-0073），不是部署引擎。
