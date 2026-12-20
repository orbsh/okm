# okm-py — OKM 的 Python 绑定

[English](README.md)

`okm-py` 让你在 Python 里直接使用 OKM：用普通的类注解声明表结构，然后在进程内读写文档。编码、排序、索引、聚合和存储由 Rust 的 `okm-core` 完成，Python 只负责收集声明和发起调用，所以同一个模型在 Python 和 Rust 里生成的是同一份 schema、同一套字节布局。

它适合两类用法：脚本或服务需要一个小而快的嵌入式文档存储（不需要另起数据库进程），或者你已经有 OKM 的 Rust 侧存储，希望用 Python 读写其中的表。

## 安装

发行版轮子只放在 okm 的 GitHub Releases，不发布到 PyPI。下载对应 CPython 版本的 `.whl` 后安装即可：

```bash
pip install okm-0.3.0-cp314-cp314-manylinux_2_34_x86_64.whl
```

当前的发布工作流按 Python 3.14 构建轮子。如果你使用其他 Python 版本，或者想改绑定代码，可以直接从源码构建：

```bash
cd bindings/okm-py
maturin build --release          # 产物在 target/wheels/
# 或者开发时原地安装
maturin develop
```

装好后：

```python
import okm
from okm.okm_schema import (
    KeyEncode, DocumentEncode, ok_ref, ok_ns, ok_layout, ok_index, assemble,
)
```

源码目录里如果残留手工拷进去的 `okm/*.so`，它会遮住已安装的轮子。验证轮子本身时用 `python -P` 运行，或先把这个 `.so` 移走。

## 五分钟上手

```python
import json
import okm
from okm.okm_schema import KeyEncode, DocumentEncode, ok_ref, ok_ns, assemble

@KeyEncode
class UserKey:
    org_id: "u32"
    user_id: "u64"

@DocumentEncode
@ok_ref(UserKey)
@ok_ns(42)
class User:
    level: "u32"
    score: "u16"
    name: "str"

entry = assemble(User)
schema = okm.Schema(json.dumps(entry["schema"]))

store = okm.Store.fjall("data/users", "app")
users = okm.Collection(store, schema, 42)
users.ensure_layout()

key = schema.encode_key({"org_id": 1, "user_id": 10})
users.put(key, {"level": 4, "score": 100, "name": "alice"})
print(users.fetch(key))

users.put(key, {"score": 120})                 # merge：只更新给出的字段
users.put(key, {"level": 9, "score": 1, "name": "bob"}, replace=True)
print(users.fetch(key))

users.purge(key)                               # 删除整行，返回是否存在
```

几个直接相关的点：

- `assemble(User)` 返回表条目：一定有 `schema`，如果声明了 `ok_ns` 或 `ok_index`，还会有 `ns` 和 `indexes`。`okm.Schema` 接收 `schema` 的 JSON 文本。
- `schema.encode_key({...})` 把 key 字段按声明顺序编成定宽、大端、无分隔符的字节串。你也可以自己用 `struct` 拼，但没必要。
- `put` 默认是**合并**：只覆盖传入的字段，其余字段（包括未声明的动态字段）保持原样。`replace=True` 是**整份替换**：没点名的声明字段回到默认值，没点名的动态字段被删掉。
- `Collection(store, schema, 42)` 把表建在显式传入的 `Store` 上；不带 `store` 的 `okm.Collection(schema, 42)` 会自己开一个进程内临时引擎，适合测试和临时数据。
- `ensure_layout()` 第一次会把 schema 版本和 faces 指纹记到 store 里，之后重复调用只做校验。`meta()` 是只读查询。

三种存储引擎：

```python
mem   = okm.Store.ephemeral()                 # 不持久的进程内引擎
fjall = okm.Store.fjall("data/app", "app")    # 目录 + keyspace，LSM 引擎，适合写多
redb  = okm.Store.redb("data/app.redb")       # 单文件数据库，读路径快
```

同一个路径只开一次 `Store`，在多个 `Collection`/`Graph` 之间共享这个句柄（句柄是同一个 keyspace，不是拷贝）。

## 建模速览

这一节把 [`docs/MODELING.zh-CN.md`](../../docs/MODELING.zh-CN.md) 里的核心原则压缩成 Python 用户会用到的最小集合。先记住三件事：**一张表由 key、document 和一个 ns 组成；key 是定宽有序的身份，document 是载荷；索引和动态字段都是写在声明上的路径。**

### 表 = 身份（Key）+ 文档（Document）+ ns

- `KeyEncode` 类描述身份。每个字段都必须定宽（`u8`/`u16`/`u32`/`u64`），按声明顺序大端编码，无分隔符；声明顺序就是字节序也是排序顺序。`UserKey(7, 101)` 的物理布局是 `[org_id: 4 字节][user_id: 8 字节]`，共 12 字节。
- `DocumentEncode` 类描述一行里的业务字段（payload）。`@ok_ref(UserKey)` 把文档钉在 key 类型上；`@ok_ns(42)` 给这张表在 store 里的编号（ns）。
- key 字段不要重复写进 document 字典。身份只存在于 key 字节里；document 里同名的名字会被当成动态字段存到另一边，不会改变身份。
- 一个 ns 对应一张表。同一个 store 里放多张表就给不同的 ns；`Collection(..., ns)` 传入的 ns 要与 `@ok_ns` 一致。省略 `@ok_ns` 时 schema 不带 `ns_prefix`，由宿主或构造时的 ns 决定。
- 声明写法和 `assemble` 输出与 Rust derive 的 `CollectionSchema::of` 完全一致（`tests/test_schema_dsl.py` 逐字节锁住）。所以 Python 建的表可以由 Rust 宿主直接打开，反过来也一样。

### 字段类型

| 注解 | 编码 | 说明 |
|---|---|---|
| `"u8"` / `"u16"` / `"u32"` / `"u64"` | 定宽大端整数 | Python 传 int，按字段宽度检查范围 |
| `"int"` | 同 `u64` | 只是别名，不是有符号类型 |
| `"str"` | 变长 UTF-8（带长度帧） | Python 传 `str` |
| `"bytes"` | 变长原始字节（带长度帧） | Python 传 `bytes`，适合哈希、密文、CBOR 等 |

- 定宽字段按声明顺序紧凑排列；`str`/`bytes` 是变长字段，放在文档的冷段里用长度帧定界。
- key 里不能使用 `str`/`bytes`（key 必须定宽）。需要把可变数据当身份时，先哈希成定宽字节或自定固定宽度。
- `@ok_layout(version=2)` 声明布局代次，默认是 1。改了字段布局要升版本号；旧数据不会自动迁移，需要按新 schema 重建或走导出/导入迁移。

### ns 与表元数据

- ns 是表在键空间里的 16 位编号，同一个 store 的不同表用不同 ns。
- `@ok_ns(N)` 会把 N 写进 schema 的 `ns_prefix`；`Collection(store, schema, N)` 使用同一个 N 计算表地址。
- `ensure_layout()` 在 store 里写入或核对这张表的元数据（布局版本和 faces 指纹），返回 `{"version": bytes, "faces": bytes, "schema": bytes}`。`meta()` 只读，没写过时返回 `None`。
- `set_meta(name, bytes)` 记录应用自己的附加信息；运行时的版本戳不会被它覆盖。

### 索引（访问方法 / faces）

索引不是另建一张表，而是文档声明上的一个面：每次写文档时同步维护条目，查询时按前缀扫描条目。完整概念见[建模文档](../../docs/MODELING.zh-CN.md)，这里只列实际用法。

声明式索引写在文档类上：

```python
@DocumentEncode
@ok_ref(UserKey)
@ok_ns(42)
@ok_index("by_level", fields=("level",), includes=("name",))
@ok_index("by_level_name", fields=("level", "name"))
class User:
    level: "u32"
    score: "u16"
    name: "str"
```

- `fields` 是索引条目的排序/分组维度，顺序很重要：`fields(level, name)` 表示先按 `level` 分组，再按 `name` 排序（变长的 `name` 必须放最后）；如果载荷里有 `org_id` 和 `created_at`，`fields(org_id, created_at)` 就是“某个组织下最近创建的用户”。
- `includes` 把指定 payload 字段复制进索引条目的值里，避免回表读取主行；它不是排序键，不要放进 `fields`。
- `fields`/`includes` 里只能出现声明的 payload 字段；如果包含变长字段（`str`/`bytes`），最多一个，且必须放在最后。
- 索引槽位按源码声明顺序分配；索引声明是**只追加**的：已有数据时不要在中间插入或重排，否则槽位会漂移，旧条目只留在旧槽位上。

`assemble(User)` 的结果会在 `entry["indexes"]` 里带着每个声明的 `slot`，这和 Rust 宿主装载 interface schema 用的是同一份数据。直接在 Python 脚本里建表时，`Collection(store, schema, ns)` 只接收 schema 对象，运行时索引用下面的方法声明：

```python
c = okm.Collection(schema, 42)       # 用上面带索引声明的 User schema 开一张临时表
c.ensure_layout()

# 函数索引：函数返回一组编码后的值，每个值一条条目（多值扇出）
c.add_func_index(0x4001, lambda doc: [doc["name"].lower().encode()])

# 部分索引：谓词为 True 的行才产生条目
c.add_partial_index(0x4002, ["level"], lambda doc: doc["name"] != "")

# 路径索引：索引动态字段（未声明字段），适合嵌套对象和数组
c.add_path_index(0x4003, "note", "str")

k = schema.encode_key({"org_id": 1, "user_id": 10})
c.put(k, {"level": 4, "score": 100, "name": "Alice", "note": "hot"})

hits = c.scan(0x4001, b"alice")      # 返回匹配主键的解码结果
row = c.fetch(schema.encode_key(hits[0]))
print(c.scan(0x4003, b"hot"))        # 路径索引同样返回主键字典
```

- `scan(slot, prefix)` 返回**主键字段的字典列表**，不是完整文档；拿到 key 字典后可以用 `schema.encode_key` 还原字节再 `fetch`。
- `scan_exact(slot, prefix)` 要求探针恰好覆盖整个数据段，用来做全字段等值匹配；`scan` 是前缀/分组扫描。
- 索引要在写入之前注册；如果写完再加，旧文档不会自动有索引条目，需要调用 `faces_status()` 查看（`stale` 表示声明和存储的指纹不一致），再调用 `rebuild_faces()` 从现有文档重建所有面。
- `add_func_index` / `add_partial_index` 接收 Python 可调用对象，调用方函数必须是纯函数：删除和重建时会按当前文档重新计算条目，依赖时钟/随机数/外部状态会留下悬挂条目。函数改动后用 `version=...` 参数告诉绑定指纹变了。
- `add_path_index(slot, path, value_ty="str")` 的 `value_ty` 可选 `u8`/`u16`/`u32`/`u64`/`str`/`fixed`；路径支持 `a.b` 嵌套对象、`tags` 数组扇出和 `tags[1]` 固定位置。

### 动态字段（未声明字段）

声明类之外的字段不需要改 schema，直接写进文档字典，它们落在**动态段**里：

```python
k = schema.encode_key({"org_id": 1, "user_id": 11})
users.put(k, {"level": 4, "score": 120, "name": "alice", "note": "prefers tea", "tags": ["a", "b"]})
print(users.fetch(k))
# {'level': 4, 'score': 120, 'name': 'alice', 'note': 'prefers tea', 'tags': ['a', 'b']}
```

- 未声明字段支持 `None`、`bool`、`int`（`i64`/`u64` 范围）、`float`、`str`、`bytes`、`list`、`dict`，可以嵌套。
- `put` 只改你传入的名字；`put(..., replace=True)` 会把整个文档替换掉，未点名的动态字段消失；`purge(key)` 删除整行（主行、索引条目、动态段一起删）。
- 动态字段也可以被 `add_path_index` 索引，这是路径索引存在的主要理由（声明字段直接写普通索引更省事）。
- 身份永远来自 key 字节，动态字段再多也改变不了一行的身份。

### 单字段表：`put_value` / `fetch_value`

只有恰好一个声明 payload 字段的表（例如单个计数器）可以用标量存写，省掉字典往返：

```python
@KeyEncode
class CounterKey:
    id: "u64"

@DocumentEncode
@ok_ref(CounterKey)
@ok_ns(7)
class Counter:
    value: "u64"

schema = okm.Schema(json.dumps(assemble(Counter)["schema"]))
counters = okm.Collection(okm.Store.ephemeral(), schema, 7)
counters.ensure_layout()

k = schema.encode_key({"id": 5})
counters.put_value(k, 41)
print(counters.fetch_value(k))   # 41
print(counters.fetch(k))         # {'value': 41}
```

零个或多个 payload 字段的表会拒绝这两个方法，改用 `put`/`fetch`。单字段走同一套 schema 校验和编码，只是边界上只传一个标量。

### 关系怎么放

- **一对多**：不用建关系表。把“多”的一侧放进它自己的表，把父 id 作为索引 `fields` 的第一个字段（例如 `fields(org_id, created_at)`）；按父 id 做前缀扫描就得到子行。需要免回表的字段放进 `includes`。
- **多对多**：可以直接把两个身份放进 key：`[a_id][b_id]` 一行表示一条关系，行里只放关系自己的字段；反向查询在文档上声明一个以 `b_id` 开头的索引。也可以把关系作为图的边（下一节）。
- **两步读**：先算键集合，再按主键取行。Python 暴露了 `okm.KeySet`，支持 `&`、`|`、`-` 和 `.fetch(collection)`：

```python
a = okm.KeySet([key1, key2])
b = okm.KeySet([key2, key3])
rows = (a & b).fetch(users)      # [{'key': ..., 'value': {...}}, ...]
```

这里没有查询优化器：你想用哪个索引、按什么顺序组合，由代码直接决定。

### 图与聚合（进阶）

**图（Graph）**：当关系带类型（谓词）、属性、平行边，或者你需要按边遍历时，用 `okm.Graph`。边没有单独的数字 id，身份就是 `(src, predicate, dst)` 三元组，属性放在边上；一次 `incorporate` 把一个 fragment（边、簇等）作为一次引擎提交写入，`retract` 做反向删除。

```python
# graph_schema 是带 members/member_widths 声明的 Schema，通常由 Rust 声明或宿主导出
graph = okm.Graph(store, graph_schema, 0x0190)
graph.incorporate({
    "edges": [
        {"src": person_node, "dst": org_node, "predicate": "works_at", "attrs": {"since": 2024}},
    ],
})
for step in graph.out(person_node).by("works_at"):
    print(step["far"], step["head"])
```

节点是 `{"ns": 节点表地址, "key": 主键字节}`；图 schema 需要用 `members`/`member_widths` 声明允许的节点表和 key 宽度（通常来自 Rust 声明或宿主提供的 schema 导出）。`out`/`inn`/`walk` 返回惰性的 `EdgeStream`，`.by("predicate")` 把谓词下推到扫描前缀；簇（clusters）用来维护一组边或节点及其计数。完整语义见[建模文档的图边章节](../../docs/MODELING.zh-CN.md)。

**跨行聚合（reduce）**：需要“每个分组一个计数器/水位线”这类写时维护的值，用 `add_reduce(slot, group_fields, logic)`。`logic` 是一个带 `seed()`、`fold(acc, key, doc)`、`unfold(acc, key, doc)` 方法的对象；`put` 自动 fold，覆盖写先对旧行 unfold 再 fold 新行，`purge` 对旧行 unfold：

```python
class Count:
    def seed(self):
        return (0).to_bytes(8, "big")

    def fold(self, acc, key, doc):
        acc[:] = (int.from_bytes(bytes(acc), "big") + 1).to_bytes(8, "big")

    def unfold(self, acc, key, doc):
        acc[:] = (int.from_bytes(bytes(acc), "big") - 1).to_bytes(8, "big")

table.add_reduce(0x5001, ["level"], Count())
# put / overwrite / purge 之后：
n = int.from_bytes(table.reduce_get({"level": 4}), "big")
```

聚合值由写路径自动维护，不需要单独跑任务；累加器的字节格式是调用方自己的契约（这里用 8 字节大端计数）。`scan_reduces(slot)` 可以遍历某个聚合的所有分组。

## API 速查

| 名称 | 作用 |
|---|---|
| `okm_schema.KeyEncode` / `DocumentEncode` | 标记 key 类和文档类 |
| `okm_schema.ok_ref(KeyClass)` / `ok_ns(N)` / `ok_layout(version=N)` / `ok_index(name, fields=..., includes=...)` | 声明绑定、表号、布局版本、普通索引 |
| `okm_schema.assemble(DocClass)` | 装配一张表，返回 `{"schema": ..., "ns"?: ..., "indexes"?: [...]}` |
| `okm_schema.assemble_module(globals())` | 装配命名空间里所有文档类，返回 `{"collections": {...}}`（宿主嵌入用） |
| `okm.Schema(json_text)` | 解析 schema；`layout_version`、`encode_key`、`decode_key`、`encode_payload`、`decode_payload` |
| `okm.Store.ephemeral()` / `Store.fjall(path, name="okm")` / `Store.redb(path)` | 三种存储引擎 |
| `okm.Collection(store, schema, ns)` / `Collection(schema, ns)` | 在显式 store 或临时引擎上打开一张表 |
| `Collection.open(source, ns)` | 从 store 里已有的表元数据打开一张表，不必再传 schema |
| `ensure_layout()` / `meta()` / `set_meta(name, bytes)` | 表元数据的校验、读取和附加记录 |
| `put(pkey, document, replace=False)` / `fetch(pkey)` / `purge(pkey)` | 写、读、删文档；`fetch` 合并声明字段和动态字段 |
| `put_value(pkey, value)` / `fetch_value(pkey)` | 单 payload 字段表的标量快捷读写 |
| `scan(slot, prefix)` / `scan_exact(slot, prefix)` | 按索引前缀/精确匹配扫描，返回主键字典列表 |
| `add_func_index` / `add_partial_index` / `add_path_index` / `add_reduce` | 运行时声明函数/部分/路径索引和聚合 |
| `faces_status()` / `rebuild_faces(chunk=None)` | 查看索引指纹是否与声明一致，必要时重建 |
| `reduce_get(group)` / `scan_reduces(slot)` | 读取单个聚合值 / 遍历某聚合的所有分组 |
| `plan_put` / `plan_delete` / `decode_stored` | 远程模式下的计划接口（生成写入帧，不在本地写引擎） |
| `okm.Graph` | 动态图：`incorporate` / `retract` / `edge` / `out` / `inn` / `walk` / 簇读取 |
| `okm.EdgeStream` | 惰性图遍历迭代器，产出 `{"far", "key", "head"}` |
| `okm.KeySet` | 有序去重的键集合，支持 `&`、`\|`、`-`、`fetch(collection)` |

## 与 Rust 版本的关系

- Python 侧的 `okm_schema.py` 只收集注解和装饰器信息，然后把纯数据交给 Rust 的 `okm-entry::assemble_entry` 装配；字段偏移、热/冷段划分、cold tag、slot 编号、faces 指纹这些规则都只有 Rust 一份实现（ADR-0091）。`tests/test_schema_dsl.py` 会拿 Rust derive 导出的 schema 做逐字节比较。
- 这个绑定是 OKM 的 **schema-as-data** 面：支持基础声明类型、动态字段、运行时 callable 索引、`KeySet` 和动态图。Rust 侧还有包装类型、嵌入文档、typed graph 等更完整的类型系统特性，Python 不重复实现这些包装，需要时由 Rust 宿主或类型化声明提供。
- 宿主可以内嵌 `OKM_SCHEMA_PY`（`okm_schema.py` 的文本）并把 `_okm_assemble_entry` 绑定到 `okm::pyo3_impl::assemble_entry_json`，让没有扩展模块的 CPython 宿主也能装配同一份 schema；`assemble_module(globals())` 的输出就是 interface schema 的 `storage` 块。宿主注入的 `Collection` 句柄是借用的：可以读写行，但声明类操作（`add_*`、`ensure_layout`、`set_meta`）被拒绝，声明权属于拥有 store 的宿主。

## 自测

仓库里带了两层验证脚本（都不依赖 pytest）：

```bash
# DSL 与 Rust derive 的 schema 逐字节对比 + 声明规则
python tests/test_schema_dsl.py

# 建好轮子并安装后，针对已安装的轮子跑端到端语义验收
python -P accept_embedded.py
```

`accept_embedded.py` 覆盖了表元数据、函数/部分/路径索引、reduce 的写入/覆盖/删除、`Collection.open` 和 `faces_status`/`rebuild_faces`。更完整的建模原则（一对多、多对多的键布局、覆盖索引、布局代次、图与时序、集合代数等）在 [`docs/MODELING.zh-CN.md`](../../docs/MODELING.zh-CN.md)。

API 尚未承诺稳定，当前阶段适合评估和实验。
