# 092 — 声明字段是类型化的列；撤销无面 replace 跳过旧行

**状态：** Accepted（2026-12-21）——已落地；取代 ADR-0090 的决定 2 与「被否」第三条

## 背景

ADR-0090 决定 2 加了一条按表形状的快捷路径：替换 map 带声明名、且该表没有声明访问方法、也没有 reduce 时，`DynamicCollection::replace_map` 不读旧行。它服务的是 reflux 的 `OkmStore`：一个声明的 cold `Str` 字段 `value` 装 JSON 串，无面、无 reduce。同一 ADR 的「被否」节以两条理由把 JSON 挡在动态段之外：动态路径 put 测得较慢（改前 ephemeral 预构值 6.17 对 5.45 µs），以及 `Variant` 没有 `u64`/`i64` 之外的 Python 整数的臂。

问题在建模前提。MODELING 已经写明规则：payload 字段装类型稳定、会被查询过滤/排序/分组的列；形态逐条变化的值住动态段。一个声明的 `Str` 包着任意 JSON，声明列的性质一样都没有——没有探针、没有索引、没有 reduce，声明的类型也不描述内容——它只是把模型归给动态段的数据套进 schema 的形状。对动态段的两条反对也不成立：微观基准上 0.7 µs 的差，对比结构化、紧凑的表示不值一提（名字在整表字段名词汇表中只 intern 一次、嵌套 map 共用同一词汇表；`entry = id varint | head u8 | body`，整数是最小大端、F64 八字节、字符串只带长度与字节；okm-py 的 `py_dynamic_value` 已覆盖 null/bool/int/float/str/list/dict，`value_to_py` 每个臂直接转回，所以 Python 宿主不再需要 JSON 编解码）；而可互操作的 JSON 数字域是 double（`|n| ≤ 2^53 − 1`），`u64`/`i64`/`f64` 已超出，只有 Python 的 >64 位整数在外面，可以用类型化错误拒绝，bigint 表示留作独立决定。

这条快捷路径单独看是正确的——没有面、没有 reduce 时，`plan_replace` 里的旧行确实没有消费者——但建模改正之后，这张 store 的文档根本不含声明名，`!declared.is_empty()` 为假，它永不触发。留下来的只是写路径上一个按表形状的分支，而它唯一照顾的形状是 MODELING 说不该存在的。

## 裁决

1. **撤销 ADR-0090 决定 2。** `replace_map` 无条件读 `stored_document`。旧 dynamic 段仍以 `has_path_index()` 为闸（没有 path 索引就没有旧 path 条目要扫；段条目按 map 整段覆盖写，空 map 计划删除它）。`put_value`/`fetch_value` 与有符号整数的修复保留——它们是「恰好声明一个 payload 字段」的表的通用动词，不依赖被撤销的形状。
2. **动态段是无 schema 值的存储形态。** 声明 payload 字段是带查询或探针语义的类型化列；形态逐条变化的值进动态段。MODELING 写明这条规则，连同动态段的两项代价：字段名词汇表只增不减（见过的不同嵌套键名都会累积），以及文档是 map，顶层标量或数组必须挂在某个名字下。`u64`/`i64` 之外的整数以类型化错误拒绝，bigint 臂是另一次扩展。
3. **reflux 的 `OkmStore` 把值移进动态段。** 只有 key 字段的 schema（两个 `u64` key 字段，无 payload 字段），`put(pkey, {"value": …}, replace=True)` 与 `fetch`；JSON 编解码（`json.dumps`/`json.loads`）去掉。

## 落地内容

- `okm-core/src/model/dynamic_collection.rs`：`replace_map` 无条件读 `stored_document`；`faceless` 分支及其文档段删除。
- `okm-core/tests/dynamic_table_test.rs`：`a_faceless_replace_skips_the_old_row_and_one_field_verbs_run_it` 改为 `a_whole_document_replace_reads_the_old_row_and_one_field_verbs_run_it`（断言旧行被读、无 path 索引时不读动态段；保留单字段动词往返与多字段拒绝）。
- `docs/MODELING.md` + `docs/MODELING.zh-CN.md`：「动态字段：document API」节写明声明列与动态段的分工规则，连同词汇表增长、顶层必须是 map 两项代价与 64 位整数边界。
- `reflux/stores.py`：`OkmStore` 改用只有 key 字段的 schema 与动态段；两侧都没有 JSON 文本。测试：reflux 全量 688 例通过；按改动后的 core 重建的 okm-py 轮子在 fjall 与 redb 上测通嵌套 dict/list/bool/null/float/负数/顶层标量往返、覆盖写、关闭重开、`2**100` 与 `set` 的拒绝。
- 验证：okm-core 套件在 `--features schema-serde,fjall,redb` 下全绿（78 个 test-result 目标 ok）；改动源文件 `rustfmt --check` 通过。

## 被否

- **因为证明成立就保留跳过。** 证明成立（无面、无 reduce 时旧行没有消费者），但建模改正后树里没有任何 store 触发它，而写路径上按形状的快捷方式是下一位读者会照抄的东西。typed 路径也是每次写都读上一行（reduce unfold 与面差异，ADR-0086）；统一读是更简单的规则。
- **把读闸设成「schema 没有声明 payload 字段」。** 还是同一个按形状的推理，只窄了一步：只有动态段的 replace 读那一行只是一次点查落空，不值得再立一条规则省它。
- **为任意 JSON 保留声明 `Str` 字段，或现在就加 bigint 的 `Variant` 臂。** 可互操作的 JSON 数字是 double，>64 位整数是任何可互操作读方都不携带的扩展；真正的值需要时再加 bigint 表示。

## 相关记录

ADR-0035（整文档 API）、ADR-0057（动态段布局）、ADR-0076（机制下沉到声明之下）、ADR-0090（决定 1、3 保留；决定 2 与「被否」第三条由本 ADR 撤销）。
