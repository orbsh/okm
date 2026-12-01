# ADR-0035：整文档只有一个接口面——一个 `put`、`purge`、按部件读

**状态**：Accepted。本记录拥有整文档接口面：**一个**写动词 `put`，由载荷的**类型**选臂；`purge` 是唯一的删除；点读点名部件（`get<P>`）。map 类型归 ADR-0063（`Dict`）；写动词错误面归 ADR-0037；事件规则归 ADR-0047；动态载体住在 okm-core（ADR-0076）。
**日期**：2026-10-22
**英文**：[0035-whole-document-api.md](0035-whole-document-api.md)

## 背景

document API 是按**存储布局**切的，不是按调用方的意图切的：槽 0 是 `put` / `get` / `delete`，槽 1 是 `get_fields` / `put_fields` / `delete_fields`，整文档写 `put_document` 靠名字在两槽之间路由。由此三个后果。

1. **调用方必须知道布局。** 一个名字落在声明结构体还是动态段，是存储事实。手里拿着外部 map 的调用方，得先知道自己的 schema 才知道该用哪个入口。
2. **整文档写要两次提交。** `put_document` = `put` + `put_fields`，即两次引擎提交，两槽在崩溃点会撕开 —— 这个操作对自己都不原子。
3. **`put_document` 的名字在说谎。** 它叫 put，行为是 merge：map 没点名的声明字段保持库里的值。API 里从来没有一处说"这张 map 就是文档"。

实现时还有一条观察：typed 侧根本没有单字段 setter（derive 不生成），所以"改静态段一个字段"本来就已经是整结构体的读-改-写。整结构体替换是唯一的 typed 写。

## 决定

接口面按**值的形状**切，而不是按槽切——而值的**类型**就是这个形状的声明：一个写动词 `put`，载荷选臂。调用方不必先把数据翻译成动词名。

| 操作 | 覆盖 | 提交 |
|---|---|---|
| `get_row(&key)` / `get::<P>(&key)` | 按部件点读：`parts::Row`（结构体）、`parts::Value`（动态段，`Variant::Map` 形态），或它们的元组；缺席按部件计 | — |
| `put(&key, &R)` | 类型化行：主条目 + 面 + 账本；新行快路径 | 1 |
| `put(&key, &Variant::Map(map))` | merge 臂：声明名 → 行 RMW；其余名字 → 槽 1 里对应的那一个名字 | 1 |
| `put(&key, (&Variant::Map(map),))` | replace 臂：由 map 重建行；槽 1 = map 里非声明名的集合 | 1 |
| `purge(&key) -> bool` | 两槽一起清除 | 1 |

单元素元组是 replace 的标记；标量或数组载荷不是文档，被拒绝（`Error::NotADocument`）。typed 臂不分配 map——统一动词名对快路径零成本，这正是单动词值得的原因。`DynamicCollection` 带同一形状：`put<W: DictWrite>`（`&Dict` 是 merge，`(&Dict,)` 是 replace，另有 `&Variant` 拼法）、`fetch` 读组装好的文档、`purge`。

1. **静态段说结构体。** `put(&R)` 保持"不清旧面"——`index_test.rs` 有意锁着这条——而且没有任何东西能拿「手里的旧行」去清它：覆盖臂扫的是**存储的**那一行的面。typed 臂是「新行」快路径。
2. **整文档说一个名字键 map。** map 是 `Dict`（ADR-0063）。typed 侧的点读点名部件：`get::<(parts::Row, parts::Value)>` 回答两半，各是自己的 `Option`——只有动态段的文档回答 `(None, Some(object))`——两半按值合并（`Variant::merged`）；`get_row` 是单部件的糖。动态侧 `fetch` 把这一对读成一张 `Dict`；只有动态段的文档也能 fetch，因为文档是**两槽这一对**，不是主条目。读写说同一种形状。
3. **merge 臂只动点名的字段。** 声明名是一次行读-改-写，走语义路径（`save_with_prev_into`），所以旧值产生的面**会**被清掉、reduce 账本也会回折补偿。其余名字覆盖槽 1 里的同名项，别的名字不动。map 里没有声明名时完全不写行——也不读行：臂碰哪一段由 schema 按臂判定，判定不花一次读。字段名词汇表也属段那一臂：只有 map 带非声明名时才载入（只有声明名的 patch 在没有开放字段的表上，否则要为两次前缀扫描加一次 cursor 读白付账）。
4. **replace 臂把 map 当成整份文档。** 声明名重建行；map 没点名的声明字段取 `from_map` 的默认值（payload 是位置编码，半行编不出来）。槽 1 恰好是 map 里的非声明名，所以空 map 的 replace 就是 `purge`。map 里没有声明名时静态段缺席，原来有行就删掉。因此**存储行总是要读**——重建意味着要扫它的面，缺席意味着要删掉它，而哪一种只有存储行说了算。
5. **`purge` 清两槽**，一次提交，回答原来有没有东西，并把 Delete 事件带给 subscribe。同一规则覆盖 map 臂（ADR-0047）：它们发出留下的那一行（`Put`），不含声明字段的 replace 发出 Delete——那次写就是 `purge` 的写。`purge` 是唯一的删除动词：文档是两槽这一对，所以"删行、留段"没有正当用法。
6. **每次写一个引擎提交。** 行的全部 op 和槽 1 的条目攒进同一个 `Batch`，一次落到引擎，崩溃时要么都落要么都不落。
7. **旧名不留别名**（1.0 之前；消费方骑 git 依赖，同一会话内扫完）：按槽切分的旧动词与 `put_document` / `get_document` 已移除，`delete` 与 `delete_by_pkey` 同样不存在。merge 与 replace 路径作为 `put` 的分派臂存在（`merge_map` / `replace_map`）。
8. **`Graph` 的边属性面同样去掉按槽切分的词汇**：`attrs` 读边的开放属性，`replace_into` 整段替换——叫 `merge_into` 会描述一件它没做的事；边的 typed 半边是 payload 而不是 map，整文档读的名字同样超出事实。
9. **账本与枚举都跟着行。** 只有段的文档不折叠任何东西——`Count` / `Sum` / `HighWater` 由行臂写入——而一次 merge 臂写只折一次：折叠属于臂，不属于 map 里有几个名字，所以一次写两半的补丁不会被数两遍。枚举有两种模式，理由和文档有两种门一样：`scan_keys` 枚举行（一次前缀扫），`scan_document_keys` 枚举文档（同一次扫加上段槽的只取键扫描，在内存里归并，零点读）；物化是点读的事——`get` 取 `(parts::Row, parts::Value)`。Parquet 备份同样带两半——typed 列加上承载开放半边的 `variant` 列——于是只有段的文档恢复后仍然只有段，不会凭空多出一行默认值。
10. **写动词收 `&self`，独占性来自类型而不是可变借用。** 凑齐一次写入集本来就是 `&self` 的活：batch 载体是局部值，而 batch 已经是能穿透读的写入器（待落 ops 放在 `RefCell` 里），所以 `commit_batch` 也只收共享的 store 句柄——它背后的引擎 API 全是 `&self`（`fjall` 的 `db.batch()`、redb 的 `begin_write()`、slatedb 的 `write()`），远程引擎早把传输层放在 `Rc<RefCell<…>>` 后面。merge 臂的读-改-写真正需要的，是没有第二个写者插进来；这件事由集合 `!Sync` 承担——一次写唯一触碰的可变状态（epoch 计数器）是 `Cell`。每集合一个持有者，编译期检查，动词不再需要 `&mut` 绑定就能连续调用。

## 为什么不

- **新旧并存**。同一份文档两套写法，其中一套名字是错的（`put_document` 行为是 merge）、原子性只有一半。留下的代价是每个后来的读者都要先学会布局才能选。
- **为声明字段生成 setter**。一个字段一套接口面（1000 字段 = 1000 个方法），而每个 setter 本来就是整 payload 的读-改-写——和 merge 臂用一个名字做的事完全一样。结构体进、结构体出更小也更快。
- **让 merge 臂继承 typed 臂的面契约（把旧条目漏在库里）**。typed 臂是唯一不先读行的写，所以也只有它会留下陈旧的面；map 臂读存储行并扫掉它。两个臂不该有两套面生命周期——所以 typed 臂按它本来是什么命名（结构体门、新行快路径），不带整文档的声明。
- **在这里顺手拒绝「名字命中声明字段但值类型不符」**。`from_map` 不退化成默认值（`_ => #dflt`）——影响面独立是「分项做」的理由，不是「不做」的理由。判据是有没有这个名字，不是值本身：缺席的名字取声明默认（append-only 演进规则），而 map 带了这个名字却种类不符、或值放不进声明宽度的，以 `okm_core::Error` 返回——map 臂返回 `Result`，拒绝时什么都没写（ADR-0037）。

## 后果

- 一次语义写一次提交：崩溃不会再出现主条目已落、面与账本没落。`write_commit_test` 锁着 op 数——插入 3、覆写 4、需要删旧面时 +1、每个槽 1 条目 +1。
- 调用方不再选槽。外部 map（HTTP body、解出来的 Parquet 行、宿主语言 dict）用 `put` 写——map 载荷选 merge 臂，单元素元组选 replace 臂——用 `get` 部件或 `fetch` 读。
- 只有动态段的文档有答案：旧的 `get_document` 在主条目缺席时一律返回 `None`，把那段藏了；`get::<(parts::Row, parts::Value)>` 回答 `(None, Some(object))`，`fetch` 回答那张 map。
- 成本：两半都要的点读付两次点读（行 + 段），外加它那些动态名要查的词汇表；merge 臂只在点名了声明字段时多读一行，只在点名了非声明名时才载入词汇表。
- 动态侧按**臂**读，不是按动词读：只有动态名的 map 从不读行，只有声明名的 map 从不读段，两类都有才读两次。`scan` 保留——那是走访问方法的读，不是点读。
- `DynamicCollection`（okm-core，ADR-0076）保留自己的接口面（它不包 typed 装配点），并在整文档上带同样的单 `put` 形状，replay 一次提交一个 `Batch`。它的 plan 面对一份文档产出一张 op 列表（`plan_merge` / `plan_replace` / `plan_purge` → `PlannedWrite`：行的 op、动态段的 op、路径索引的清扫），远程 plan 仍然一次 replay。
