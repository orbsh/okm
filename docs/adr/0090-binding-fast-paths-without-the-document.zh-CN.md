# 090 — 绑定的快路径：一个声明字段，无面替换

**状态：** Proposed（2026-12-20）——未落地

## 背景

reflux 的具名后端已经换到 okm-py（`OkmStore`）：一张表，16 字节 key（两个 `u64` key 字段），一个声明的 cold 字段 `value` 存 JSON 串，没有声明访问方法也没有 reduce。同机、Python 3.14.10、值 `{"n": 42, "label": "counter"}`、10k 次中位数、含 JSON 编解码的实测：

- pyfjall，fjall keyspace：save 5.55 µs，load 4.59 µs
- okm-py，`OkmStore` 配 fjall：save 10.90 µs，load 6.03 µs
- okm-py，`OkmStore` 配 redb：save 248.1 µs（每次 put 一次已提交的 redb 写事务），load 2.30 µs
- 绑定地板（预构 key/document、ephemeral 引擎）：pyfjall set 1.82 µs、get 0.60 µs；okm-py `put` 3.34 µs、`fetch` 2.40 µs（document 只含声明的 `value` 字段）

源码里两条事实界定了能拿回什么、拿不回什么：

1. **编译后的 entry layout 已经在用，`TablePlan` 不在热路。** `DynamicCollection::new` 在声明时把 schema 编译成 `EntryLayout` 一次（`dynamic_collection.rs:167`），`plan_put` 通过 `entry_layout.produce_encoded` 产面（`dynamic_plan.rs:143`）。`Option<TablePlan>` 只由 `DynamicCollection::open` 从存储的 meta 行编译，整棵树只有 `plan()` 访问器和测试读它，`put`/`fetch` 都不碰。所以把 okm-py 改走 `open()` 没有可省的成本，`Collection(schema, ns)` 本就已经用编译好的布局。
2. **每次调用剩下的是绑定转换和 document 对象。** 写侧 `py_values_to_map_any`（`bindings/okm-py/src/lib.rs:1137`）遍历 Python dict，按名字扫 `key_fields`/`hot_fields`/`cold_fields`，逐值 coerce 成 okm `Dict`；随后 `DynamicCollection` 的 merge/replace 用 `stored_document` 读旧行来合并声明字段、扫面/扫 reduce，然后才 `encode_payload`、计划、一次批提交。读侧 `fetch` 先把 row 解成 `Dict`，再 `map_to_dict` 造 Python dict。期间量到一个调用方错误：把 key 字段写进 document（`k0`、`k1`）不是 payload 声明——merge 把它们路由到 dynamic segment，每次写都付字段名词汇表（reflux 的 document 改成 `{"value": …}` 后 save 16.80 → 10.90 µs、load 8.64 → 6.03 µs）。key 字段属于 `pkey` 参数，不属于 document。

跨界的是 document 对象，不是旧行：`put` 只进一次 pyo3，在调用内 `py_values_to_map_any` 把 Python dict 编组成 okm `Dict`；旧行读（`stored_document`）、merge、扫面/扫 reduce、读 dynamic segment、计划回放全都在同一次调用的 Rust 里、持 collection 锁执行。`fetch` 整个读都在 Rust 里，只在外出时由 `map_to_dict` 把返回的 `Dict` 一次性编组成 Python dict。没有旧行操作越过边界；进去的是一个 document 对象，出来的也是一个。Python 层只在那两个调用外面加自己的应用组合（reflux 的 key 哈希与 JSON 编解码）。

redb 的写成本（约 250 µs）是引擎每次事务提交的持久化，不是绑定缺陷；这里的不涉及它。

## 裁决（方向，提案，未落地）

1. **`Collection` 上加单声明字段动词：`put_value(pkey, value)` / `fetch_value(pkey)`。** 表有且只有一个声明 payload 字段（key 字段不计）时，绑定按该字段的声明类型（str/bytes/数值，走 `coerce`）把单个 Python 标量直接编码进 payload，不建 okm `Dict`、不扫字段名，读时也不把 `Dict` 转回 Python dict；`fetch_value` 返回值或 `None`。不绕过 schema：由 schema 选出该字段，其声明类型驱动 coerce 与 payload 编码器，写仍走 `plan_put`、`entry_layout.produce_encoded`、面、reduce 与 `commit_batch`；只去掉 Python dict 包装和字段名扫描，schema/面语义不分叉。payload 字段数不是一的表拒绝该动词、继续用 `put`/`fetch`。不提供裸 payload 字节（调用方给 bytes）的逃生口：那会让调用方绕过 okm 编码器和产面。该动词是 Rust 代码：schema 类型路径、单字段编解码与计划回放在一次调用内完成。绑定侧的组合若超出 okm-py 暴露的范围——复合 key 派生、多动词序列、value-store 门面——就放进给绑定用的 Rust crate（暂名 `okm-combo`），由各绑定共同消费，不写成 Python 侧组合，也不拆成多次过边界；`okm-query` 是分析层（join、分组、图遍历），不是这个家。范围是绑定的热路；core 只在单字段编解码需要时加辅助。
2. **无面的整文档替换不读旧行。** 旧行是当前存在 `pkey` 下的文档——主行加它的 dynamic segment——写前由 `stored_document` 解出。表没有声明访问方法、没有 reduce，替换覆盖全部声明 payload 字段且不含 dynamic 名字时，这次读不需要：现在读旧行只为扫面/扫 reduce 和知道旧 dynamic 字段。前两者没有，主 put 覆盖 payload，旧 dynamic segment 用 dynamic slot 上一条无条件 `del` 清掉（不解它的帧）。部分 merge 仍要读旧行来保留未指定字段；这只针对 `replace` 路径。有了它，总是写完整 document 的调用方（reflux 的 `{value}`）可以传 `replace=True` 而不付今天旧行的代价（改前 ephemeral 实测 replace 3.61 µs 对 merge 3.34 µs）。
3. **有符号动态整数是绑定的活，已修；超过 64 位的 JSON 不进 `Variant`。** segment 本来就带有符号整数（`Variant::I64`，`segment.rs:235`），`map_to_dict` 也把它返回为 Python int，但 `py_dynamic_value` 把所有 Python int 都按 `u64` 提取、拒绝负数。现在值能进 `u64` 就取 `U64`，否则回退 `I64`，只在两段范围之外拒绝（`okm-py/src/lib.rs`，测试 `dynamic_ints_take_u64_or_i64`）。任意 JSON 仍不能完全用 `Variant` 表示：超过 `u64`/`i64` 的 Python int（如 2^100）没有对应臂，所以存任意 JSON 的库继续保留一个字符串字段（reflux 的做法），除非加大整数表示；那是另一个决定，不属于这些方向。

## 落地内容（计划）

- `bindings/okm-py/src/lib.rs`：`Collection` 的 `put_value` 与 `fetch_value`（恰好一个声明 payload 字段，否则拒绝）；`bindings/okm-py/tests/` 覆盖 ephemeral、fjall、redb，含零个/两个 payload 字段的拒绝，以及面/声明行为与 `put` 一致。绑定侧若需要共享的组合家，是绑定旁的 Rust crate（`okm-combo`），okm-py/okm-steel 只做薄编组。
- `okm-core`：dynamic 字典写的 replace 快路径（`dict_write.rs` / `dynamic_collection.rs`），条件（无访问方法、无 reduce、覆盖全部声明字段、无 dynamic 名字）写成一个谓词，并有测试锁住带面/带 reduce/部分 merge 仍读旧行。
- `docs/internals/benchmarks.md`：reflux 形状的表（16 字节 key、一个 cold `Str`、无面）改前/改后在 fjall、redb、ephemeral 上的 put/fetch，拆成绑定转换、读旧行、引擎提交三段。
- 不在范围：put/fetch 走 `TablePlan`、bytes-only 的不透明存储 API、dynamic `Variant` 存 JSON、redb 的每写事务成本。

## 被否

- **把 `Collection(store, schema, ns)` 改走 `TablePlan` / `Collection.open`。** plan 只在 `open` 编译、只有 `plan()` 读；读写路已经走编译好的 `EntryLayout`，这么改只是增加对声明行的依赖，没去掉任何测得到的成本。
- **自有 store 的 Python API 改成裸键值 bytes。** 能贴到 pyfjall 的 1.82/0.60 µs 地板，但绕过 okm 的 payload 编码与产面，让调用方的序列化器变成 schema 类型表的真相源；单字段动词在保留编码器的前提下免掉同样的转换。
- **JSON 串作为 `Variant` 放进 dynamic segment。** 丢 `u64`/`i64` 范围外的整数（负数已由修好的 `I64` 回退覆盖，2^100 及更大的不是）；任意 JSON 会静默改型或失败；dynamic 路径在 put 上也测得比声明 cold 字段慢（改前 ephemeral 预构值 6.17 对 5.45 µs）。
- **merge 也不读旧行。** 部分文档的 merge 必须保留未指定的声明字段；只有无面/无 reduce 的完整替换才没有旧行的消费者。
