# 建模指南

如何把领域映射到 OKM 键空间。顺序就是论证：先立立场（结构性决策在声明期落定，运行期只执行声明），再摆底层属性，再推它们逼出的约束，最后才是满足约束的形状——每实体四层、访问方法强制、覆盖索引克制、主键复合有边界。本指南是应用 schema 的规范性文档；机制细节见各 ADR 与 [README](../README.md)。

> **Languages:** [English](MODELING.md) (primary) · [中文](MODELING.zh-CN.md)

## 决策在声明期落定

本文档的全部纪律出自同一条立场：结构性决策在声明期一次性落定，运行期只执行声明。这条立场就是本文档反复回到"声明完就别再动"的原因。

- **运行期没有解释器。** okm 没有查询规划器：一次读取就是一次前缀扫描，一个问题能否被回答由声明期的数据段顺序决定（见上文最左前缀约束），不在查询时选路。说不出访问方法的维度，就是全表扫描。
- **一份声明展开成两份同步产物。** derive 一层产直接操作字节的代码——运行期跑的就是它，一层产常量表（`PAYLOAD_FIELDS`、`FIELDS`、`HOT_WIDTH`、`NS_PREFIX`、每个访问方法的 `SLOT`）。所有非热路径的消费者（schema 导出、动态读取器、Arrow/Parquet 桥、快照工具）读这些常量表，而不是重新推导声明：声明即注册，没有运行时注册表（见[架构总览](ARCHITECTURE.zh-CN.md)）。
- **位置即身份。** 访问方法的 slot 就是它在声明里的序位，字段的词汇表编号就是它首次出现的序次。两者都只增不复用（见上文）：布局里没有"只是个编号"、可以随手重排的东西。
- **非法形态在编译期不可表示。** 索引段里两个变长字段之间没有边界字节，derive 直接拒绝该声明；变长字段不在末位就破坏前缀语义。两条都是编译期拒绝，不是运行期校验：非法模型编译不过，不会在以后某个时刻才失败。
- **地址空间是预算。** ns 是 2 字节身份——一类实体一个 ns，永不复用；slot 空间是固定面一字节、计数族两字节（4 位族号加 12 位计数），退役的号永不重发（ADR-0030）；词汇表编号只增不减。分配它们是声明期的职责——多实例共用一个引擎时，ns 分配是部署期决策。
- **布局变更 = 按表迁移，不是重建。** 索引条目是派生状态——不进导出与快照，`rebuild_faces` 从行重新派生它们。改 key 布局或段序，是在表自己的地址上开一个新代次（ADR-0075）：代次是 ns 的一位，两代在同一个 store 里共存，`okm-log migrate` / `vacuum` 不停机地把表搬过去（见[布局代次](#布局代次段头说明这批字节属于谁)）。payload 能变的是**形状**——而且整形状一起变：新形状带自己的号，行只有在「用写它的那份声明解、用读它的那份声明写」时才跨越——跨库时是导出 → 导入（ADR-0042），那也是把标签重新铸进目标词表的路径。slot 与面号按位置分配、永不复用；退役的面通过 `deprecated` 标记保住它的 slot。
- **声明有两个时机档，运行期那一档只覆盖数据形状。** 类型路径（编译期 derive）与 schema 路径（运行期 `CollectionSchema`，Python 与 Steel 绑定据此建集合，全程不出现 Rust 类型）按契约产出同一份字节。两者之差只在 payload 形状；key 布局、段位与 slot 仍由声明决定。

## 底层：KV 给你什么，不给什么

本指南的每条规则，都是下面这些事实之一落在某个形状上，所以在这里一次说清。理由不放开头，纪律就会退化成下一位读者要跟它争论的惯例。

**它给你的。**

- **键序就是扫描序。** 前缀是一组，区间是一段范围读；`.rev()` 是倒过来的一页。没有事后能补的 ORDER BY——你能读到的顺序，就是你写进字节里的顺序。
- **一次提交覆盖任意多个键。** 原子性的单位是提交，不是行：副行、关系边、reduce 账本要么一起动，要么都不动（ADR-0003、ADR-0031）。
- **一张表就是一段键空间。** 没有目录要注册，也没有优化器要喂：一张表 = 一个命名空间 + 两份声明（ADR-0044），所以天花板按表算，从不按系统算。
- **值就是你的字节。** 没有文本容器、没有 base64、没有转义（ADR-0018）。

**它不给你的。** 每一条都是对模型的约束，不是等着绕开的缺口。

- **没有部分读。** `get` 回答整个值（owned 字节），也没有只读一个字段的投影门。所以同一个键下的东西是一起读的：8 字节计数器旁边的 2 KB embedding，每个读计数器的人都要付，唯一的出路是另一个键——副表（见下文）。`Ref` 不是出口，理由相同：它的自动解引用正好把那一次读加了回来。
- **没有部分写。** `put` 替换整个值，所以写任何一个字段，全部字段都要重编一遍。于是"什么可以共用一个键"由写频率决定，和体积一样硬：每次调用都变的小计数器，不能和几乎不动的大列同住一行。
- **没有自带的二级索引。** 没有东西替你维护；每条索引都是你自己写、并且要让它随行保持一致的键。所以访问方法是一笔你欠下的声明（第四层），也是一份带指纹、有重建故事的派生状态（ADR-0048 的 face、ADR-0029 的 path 索引）。
- **没有优化器，也没有字段级知识。** 引擎看到的是字节：没有谓词下推、没有列裁剪、没有统计。所以一次查询要么是你选好的键区间，要么是你自己跑的过滤，要么是全扫；一次聚合要么是维护出来的账本（预聚合），要么是一次扫描；而分析要离开存储、去列式形态（ADR-0058）。

**每条属性逼出什么，本指南把它放在哪。**

| 属性 | 逼出的约束 | 落在哪 |
|---|---|---|
| 键序就是扫描序 | 要排序、要分页的每个维度都编码进键，变长字段放最后（它没有终结符） | [四层建模法](#四层建模法) · [设计约束对性能的影响](#设计约束对性能的影响) · [主键复合的边界](#主键复合的边界) |
| 一次提交可覆盖任意键 | 成对的行和账本写进同一个 batch；语义层是单写者 | [行与索引](#行与索引documentencode) · [两种读-改-写](#两种读-改-写reduce-与-upsert_with) |
| 一张表就是一段键空间 | 第二张表用父表的键类型，而不是行内的溢出位置 | [字段太大，放进副表](#字段太大放进副表) |
| 读整个值 | 又大又冷的数据要自己的键；只想读一列的调用方会为所有列付钱 | [字段太大，放进副表](#字段太大放进副表) |
| 写整个值 | 按写频率拆，不只看体积；patch 动词存在，是因为读-改-写必须先读 | [什么时候拆](#什么时候拆) |
| 没有二级索引 | 访问方法是义务；每个 face 都是带指纹、可重建的派生状态 | [反向查询](#反向查询声明索引) · [声明基础](#声明基础) |
| 没有优化器 | 排序与过滤是键的活；聚合是账本；分析交给 Parquet/Arrow | [跨行预聚合](#跨行预聚合) · [读路径](#读路径键声明的面或者一个点) |
| 值是字节 | 不存序列化文本；字节从入口到落盘都是字节 | [Payload 字段类型与包装类型](#payload-字段类型与包装类型) |

先与做出同一笔交换的那两族对一次位置，本指南余下的部分是案例：四层建模法是前两行在声明上的形态，关系载体是第二行，副表是第三、第四行。

## 这套建模站在哪：SQL、宽列，以及这里

SQL 把布局交给数据库：你声明规范化的表，规划器去推导访问路径，二级索引是数据库对象，反范式是你必须给理由的例外。宽列家族（Cassandra 及其同类）做的是相反的交换，也是这里的近亲：一张表为一个查询而设计，分区键负责分组、聚簇键负责排序，第二条访问路径就是另一张表、扛着这一行的一份拷贝——因为没有 join，也没有免费的二级索引。OKM 在构造上就属于这一族：key 的顺序**就是**读的顺序，一个 face 是一张要跟着维护的表，四层建模法本身就是设计，而不是查询计划。

区别在于还有多少事留在你这边。宽列引擎仍然替你管压实、分区、墓碑和一层查询接口；OKM 只给 key 和提交，声明层就是全部模型。这就是那笔交换，不裹糖衣：**手动控制布局，能力更大，容错更小。** 形状错了不会有响亮的报错——它表现为一次你没打算做的扫描、一个没人维护对的索引，或者一份两个读方都在付费、而只有一个想要的取值。知道每种形状各自付多少，是经验而不是语法，这也是本指南存在的原因。

这笔交换的价码不是常数。它的两头分别是「改一次布局要多少人工」与「每一代查询都付的抽象税」；前者过去高到足以让后者划算——不是把布局交给库更正确，而是改不动。AI 挪动的是前者：给定声明与旧布局，迁移代码与面重建是推导出来的——落盘的字节就是声明本身，没有第二份元数据能与它不一致——验收门是编译器和类型系统（它不会漏掉忘记迁移的读方），贵剩下的只有数据搬迁本身的 I/O。另一头没有跟着挪——优化器怎么选路、哪条索引静默失效、参数嗅探假设了什么分布，都没有静态形状，人看不出、模型也只能猜。于是判据移到「这个访问模式是否真的该存在」，而「加一个面太贵」不再是理由。没有挪的是：数据仍要搬、回填仍要付 I/O，所以建模期的判断依旧是判断，只是执行的价码低了一截。

还有一笔算术能消掉一个常见顾虑。一个键空间会在每条记录里重复自己的前缀——ns、pkey、排序字段——第二个 face 再重复一遍。看上去像把 key 存了很多次，按字节算确实是；按成本算不是。这里的存储引擎是块结构的：条目装在压缩块里、块外有索引，多数还在块内做前缀压缩，点查通常前面还有一层布隆过滤器，所以一段共享前缀的代价是每条记录几个字节，而不是数据的一份拷贝。真正贵的是复制一个**值**，不是复制一个 key——这正是[副表](#字段太大放进副表)做的那刀切分。

## 四层建模法

每个实体按四层建模——首先要看出来的不是"约定"，而是每一层都是底层属性在声明上的一次落地：键序负责扫描，而没有任何东西替你维护索引。**命名空间 → 主键 → 主排序字段 → 访问方法**。

1. **命名空间（ns）**——实体活在哪个键空间。一类实体 = 一个 ns。2 字节 ns 已经区分了所有条目，不要把实体类型编码进 key。
2. **主键**——身份，且仅是**不会变**的身份。代理键（自增 id、UUID）是默认选择：属性是 payload，不是身份；扫描要按之排序的不可变维度属于第 3 层。
3. **主排序字段**——key 的第三段（`[ns][pkey...][order]`）。放 key 尾使同一 pkey 下条目物理相邻且有序，前缀扫描即时间线/区间读；其余排序维度不进 key，由声明的面来承载——负载列上是 `#[ok_index]`；维度本身就是键里已有的身份时，用 `#[ok_lead]`。物理决策与间接成本的关系见下文「设计约束对性能的影响」。
4. **访问方法**——声明的 `#[ok_index]` 条目。每一个都是对"这个实体被怎么查？"的常备回答。

说不出访问方法，模型就没建完——说不出的查询会变成全表扫描。

## 声明基础

四层建模法在代码里的落点就是三个派生宏。完整声明词汇：

### 端点 key：`KeyEncode`

```rust
use okm_core::KeyEncode;

/// org 内的用户。org_id 是"组织前缀"，user_id 才是身份终点。
#[derive(KeyEncode, Clone, PartialEq, Debug)]
pub struct UserKey {
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(KeyEncode, Clone, PartialEq, Debug)]
pub struct SessionKey {
    pub org_id: u32,
    pub session_id: u64,
}
```

`UserKey { org_id: 7, user_id: 101 }` 的物理布局：

```
[ org_id: 4B BE ][ user_id: 8B BE ]   = 12 字节，零填充
```

主键定宽：字段按声明序大端编码，`KEY_LEN` 编译期锁死。变长字段见下方「行与索引」——key 保持定宽，变长是索引条目的属性。

### 关系：键就是那对身份

多对多就是一张表（ADR-0051）。键是两个身份，行上只装关系自己拥有的东西：反向读靠**前导面**（ADR-0054）按身份排序，不靠它的副本。而这里的键是**地址**、不是唯一性约束，所以它可以装比两个身份更多的东西——见「键装的比主键多」。

```rust
use okm_core::{DocumentEncode, KeyEncode, Uuid7};

/// channel ↔ member：一次配对一行，键就是身份。
#[derive(KeyEncode)]
struct MembershipKey { channel_id: u64, member_id: Uuid7 }

#[derive(DocumentEncode)]
#[ok_ref(MembershipKey)]
#[ok_ns(110)]
#[ok_index(by_member { fields(member_id) })]
struct Membership {
    member_id: Uuid7,   // 反向方向扫描的那一列
    nickname: String,   // 关系自己知道的事
    since_ms: u64,
}
```

主键第一列是正向，声明索引是反向。`#[ok_head]` 不再存在：它把端点身份截断成更短的扫描前缀，而今这件事由键本身指名了哪些字段直接表达。

### 行与索引：`DocumentEncode`

```rust
use okm_core::DocumentEncode;

/// 行 struct 挂在 UserKey 上（#[ok_ref]）；payload 字段 TLV 编码。
/// 每个 #[ok_index] 声明一个对 PAYLOAD 字段的访问方法——
/// 身份归 key（代理 id），业务维度归行。
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_ns(1)] // 表的命名空间——声明在行上，不声明在 key 上
#[ok_index(by_reputation { fields(reputation) })]
#[ok_index(by_org { fields(org_id, created_at), includes(bio_len) })]
pub struct User {
    pub org_id: u32,
    pub created_at: u64,
    pub reputation: u32,
    pub bio_len: u16,
}
```

- `#[ok_ref(UserKey)]`——行挂到哪个主键上；身份归 key，业务维度归行。
- `#[ok_ns(1)]`——表的命名空间段，声明在**行上**（行是表的声明点：`#[ok_ref]`
已把 key 类型钉死，行完全决定 `Collection<S, K, R>`）。key 类型不带 ns——同一个key 形状可以合法服务多个行/表，各挂各的 ns 号。`Collection::open(store)` 不收 ns 参数，拼装点只选 engine。关系表自己声明 ns，和任何文档集合一样。它是**必需的**：不写就不编译，因为没有 ns 的表在键空间里没有自己的位置，它的键会落到别人写过的地方。而且**一个 ns 只对应一个行**：derive 为每个 ns 发出一个静态量——`__OKM_NS_{ns}_ENTRY: OnceLock<TablePlan>`，编译好的 plan 也住在那里——同模块里第二个行声明同一个 ns 就是编译错误（`the name __OKM_NS_7_ENTRY is defined multiple times`）。唯一的例外要写出来而不是默认，而且它是**测试**用的——在第二处声明上加 `#[ok_shared_ns_in_tests]`。生产代码里每张表都有自己的地址：布局变更是一次迁移（ADR-0075），不是对同一个地址的第二次声明。这项检查出不了模块，而表可以声明在另一个模块里，所以 store 也会查：首次触碰时在这个 ns 上记下表的 `#[ok_name]`，那里已经坐着另一个名字就点名拒绝（ADR-0043）。
- `fields(...)`——排序/分组的 payload 字段，按声明序，首位 = 分组维度。
- `includes(...)`——覆盖索引，复制 payload 字段进 entry value（上文「覆盖索引克制」）。
- `key(...)`——把 entry 尾部携带的主键截断到命名子集（默认取满）。截断改变的是行级唯一性，不是分组：`fields` 前缀驱动排序，key 尾段区分行；`key(user_id)` 仅在命名子集对每行唯一时才安全，否则行会互相覆盖 entry。
- `func(path)`——函数索引：数据段由 `path(&row)` 的返回值编码，代替 fields 字段。函数是普通 Rust fn（业务代码里实现），查询端探针调用**同一条声明的同一路径**归一化——编码与扫描共享一条定义，归一化逻辑（lowercase、编码变换）不可能在两侧漂移。一条声明驱动两侧，声明即注册。返回值必须可迭代出段值——单值写 `[v]`，多值写 `Vec`/切片/迭代器（ADR-0055）。
- `where(path)`——部分索引：`path(&row) -> bool` 为 false 的行在本索引里不存在（partial index）。谓词读整行，读哪些列不受限制（不必是索引字段）；常规字段索引与函数索引都可叠加。
- 原始字节字段：`Bytes`（`okm_core::Bytes`）——变长冷段 TLV 帧，与 `String` 同一编码、去掉 UTF-8 约束（hash、密文、序列化 blob）。退役拼写 `Vec<u8>` 在编译期被拒绝并指向本条：列表形状的名字错描述了字节串语义。
- 秘密字段：`Secret`（`okm_core::Secret`）——与 `Bytes` **同一线格式**、同一个 `FieldType::Bytes`，所以磁盘上一个字节都不动（ADR-0069）。这个拼写只为一组拒绝而存在：`Debug` 打 `Secret(<redacted>, N bytes)`；derive 拒绝 `#[ok_index(fields(...))]` 指向它，因为索引条目的**键**装着字段的编码值，而排好序的秘密就是秘密；键字段需要键编码器，`Secret` 不实现。字节是**应用**的密文——引擎不持密钥，行的 AAD 应绑 `ns ‖ pkey ‖ 字段名`，这样把密文搬到另一行会解不开。导出默认带值（密文是有用的默认），字段上的 `#[ok_redact]` 改为写 NULL，列与其类型都留在原位。口令在这里以 Argon2id 摘要存储，绝不是可逆密文。「凭出示来验证」的凭据反过来：应用对出示的 token 算一次 SHA-256（不加 salt、不做拉伸——输入是随机串，不是可猜的字符串），把 32 字节摘要存成 `[u8; 32]`（`FixedBytes`：定宽，放在 `fields(…)` 的哪个位置都能索引），并对摘要建索引。token 本身不存、不索引、不打印；摘要是验证键，那一列正常导出。

**基础用法一：单值函数索引（写侧预计算）。** 排序段 = 函数返回值的编码——一个元素一条 entry，entry 仍随行生灭。返回形态是 `IntoIterator`（ADR-0055），所以单值写成单元素数组，不是裸值：

```text
fn lower_name(row: &Doc) -> [String; 1] { [row.name.to_lowercase()] }

#[ok_index(by_name { func(lower_name) })]   // "Apple"/"APPLE" 归一化后同位
```

**基础用法二：多值函数索引（一行展开为 N 条 entry）。** 同一个声明，一个元素一条 entry：返回 `Vec`、切片或任意迭代器都行。两种用法共用一种形态——写入端只要一个迭代器，不关心它吐一个还是五十个（ADR-0055）。`V` 的范围很窄，且两种用法完全一致：`String`（裸 UTF-8）或 `u8`/`u16`/`u32`/`u64`（BE 定宽），别无可选——`&str`、`Option<T>`、`Uuid`、`[u8; N]`、`f32` 都不是函数索引的返回值类型（payload 字段可以是 `Uuid`/`f32`，条目段没有它们的保序编码）。空迭代器记 0 条。返回 `Vec<V>` 把一行扇出成 N 条 entry；token 是数据段（变长、紧贴主键前缀），读路径与普通索引完全相同（`scan::<I>`）：

```text
fn hour_bucket(row: &Post) -> Vec<u64> {
    vec![row.created_at / 3_600_000]          // 毫秒时间戳 → 小时桶
}

#[ok_index(by_hour { func(hour_bucket) })]   // scan 传桶号 = 该小时全部帖子
```

时间分桶是这个形状的最低成本用法——返回单元素 Vec，写入时把时间戳折叠成桶号（桶号定宽 BE，字节序 = 时间序），按小时的 rollup/时间线就是一次前缀扫。同一原语直接覆盖 tokenize 全文检索（切词返回 Vec<String>）、多值字段（tags 拆分）。\`okm-core\` 不内置分词器，切分/分桶逻辑归业务层；func 的契约是**纯函数**——purge 从存储行重新派生待删集合，函数不纯（时钟/随机/外部状态）会在删除时生成与写入时不同的集合，留下悬挂条目。空 `Vec` 也是一种行级过滤（该行不产生任何 entry），但行级条件写成声明上的 `where` 更清楚。

**基础用法三：部分索引（`where` 谓词）。** 只索引被谓词接纳的行——存量里绝大多数行用不到该访问方法时（例如工单 99% 已关闭，只索引未关闭的），条目量与维护成本按谓词后的子集计：

```text
fn is_open(row: &Ticket) -> bool { row.status == 0 }

#[ok_index(open_by_assignee {
    fields(assignee_id, created_at),
    includes(title_len),
    where(is_open),
})]
```

谓词与 `func` 同级，同受纯函数契约约束：purge 从存储行重新派生待删集合，谓词读时钟或外部状态会让删除生成与写入不同的集合，留下悬挂条目。谓词的保证到写入侧为止——条目按索引字段定址，谓词只决定"这次写不写"，所以 put 覆盖写不清理旧条目：行从被接纳入索引变为被拒绝时，旧条目悬挂（与「值变化留下悬挂条目」同一既有契约），清理要用**当时生成它的那一行**——这条路不存在：`purge` 从存储行派生待删集合，而存储行已经不是当初生成条目的那一行（ADR-0035）：覆盖写走 `put` 的整文档载荷，它先扫存储行的面。读侧没有谁替你校验完备性——部分索引只对"查询条件蕴含谓词"的查询是全的，okm 没有查询优化器，用哪个索引由调用方决定，这条纪律属于建模，不属于机制。

`func(path)` 与下文的 `#[ok_reduce]` 是两个外部扩展机制：func 是**单行派生**（写侧预计算，entry 仍随行生灭），reduce 是**跨行聚合**（可变 value 读-改-写）；集成的复杂形态（FTS/向量/图算法如何落在原语上）见[集成边界](integration/EXTENSION-TYPES.zh-CN.md)。实现细节（编码契约、entry_pairs 覆盖、探针归一化）见 internals 的[函数索引机制](internals/func-index-mechanism.zh-CN.md)。

索引条目物理布局（ADR-0005）：

```
[ ns 2B BE ][ slot 2B BE ][ 数据段（fields）BE ][ 主键前缀（默认取满） ]   value = includes 字段裸拼接（无 tag、无 length；无 includes 则为空）
```

判别符 = ns + slot：ns 段划整张表，slot 的段号区分表内条目类别（主表/索引/reduce，ADR-0016）；声明即注册，无运行时索引簿记。**索引声明是 append-only 的**：只能在尾部追加，不能在中途插入或重排——插入会让其后所有索引的 slot 漂移，已落库条目留在旧 slot 位，`scan` 换了前缀后读到空结果（静默错误，不是变慢）。删除中途的声明同样**不支持**；支持的退休路径是弃用标记——`#[ok_index(by_old { fields(legacy) }, deprecated)]` 保住 slot 预留（后续声明的 slot 不动），但不生成写路径、也不生成扫描面，`Collection::prune_deprecated_slots()` 清掉它名下留下的陈旧条目（ADR-0005）。尾部追加的新索引只看到之后写入的行，但存量行不会被晾着：`Collection::rebuild_faces(chunk)` 扫过每一条声明的面，按有界提交从主行重新派生（ADR-0048）——这就是回填路径。

数据段（fields 段）的语义结构是**有序的维度序列**：首位是分组/等值维度，其后是排序维度，它受两重约束——
- **解码约束**：数据段中至多一个变长字段，且必须紧贴主键前缀之前。主键定宽（`KEY_LEN`），从尾部反推切出；其后若还有定宽字段也依次从右往左切；剩下整块就是那个唯一的变长段——它的长度不需要存储，边界由右侧定宽段反推。两个变长段（如 `fields(token, name)`）之间没有边界字节，解码不可能，derive 在编译期拒绝。
- **查询约束（leftmost-prefix）**：前缀扫描按数据段声明序从左往右完整指定。变长段不在末位时前缀语义即破——`fields(city_name, status)` 里裸字节 `"beijing"` 无终结符，会同时命中 `"beijing"` 与 `"beijing2"`。变长段必须排最后，等值/定宽维度排前面。反向的一族——探针比值长、字节由主键尾段凑齐——不构成命中，扫描侧按剩余长度判掉（[索引机制](internals/index-mechanism.zh-CN.md)）；全字段等值语义用 `scan_exact`。

另注意 `includes` 不在数据段内——它在 entry value 里，不参与 key 结构与排序。想把"条目里多带点数据"表达成加 fields 段是建模误区，正确出口是 `includes`（免回表复制）或嵌套条目（存一起）。

**多级文本维度不违反这条约束，换形态即可。** 约束说的是"裸的变长段至多一个且排末位"，不是"一个实体只能有一个文本维度"。需要多个文本维度时，按这个次序选形态：

- **层级维度用代理 id（定宽）。** 省市区三级写成 `fields(province_id, city_id, district_id)`：三个定宽段，合法，且 `[省]`、`[省][市]`、`[省][市][区]` 各是一次前缀扫——分组到哪一级由声明序免费给出。名字走「开放词汇」那三件套（行 payload + `by_name` 面）。收益还不止合法性：改名不动键、键长不膨胀、没有终结符歧义。
- **每个文本维度一条自己的面**（`by_name`、`by_city`…）：一条面里只有那一个变长段，合法；代价是每行多几条 entry，每条面都付永久写成本。
- **文本之后再要定宽排序维度，就用主键尾段。** `fields(name)` + 尾段携带时间/身份，条目 = `[name][尾段]`，得到"(名字, 时间)"的复合序——变长段之后只有主键尾段可以跟随，那正是尾段的第三个职责（[索引机制「尾段的三个职责」](internals/index-mechanism.zh-CN.md)）。
- **两个文本维度都要参与字节序 → 合成一个段。** 用 `func` 让数据段是单个字符串，分隔符放在**值层**（例如 `last\x00first`）：仍然只有一个裸变长段，键层依旧没有终结符，前缀扫 `last\x00` 就是"某姓下的全部人"。分隔符的选择是这条 func 声明的契约（与探针归一化同一条"声明驱动两侧"）；它必须落在值域之外，否则就是经典的转义问题——只是这一层由值侧的函数承担，不由键布局承担。要另一个方向（按名查）就是另一条面（func 扇出）。
- **定宽优先于 VarInt。** 两个 `VarInt` 字段会撞上同一条限制；把宽度写出来（`u32`/`u64` BE）限制即消失——排序段里定宽是常态，VarInt 是省空间的手段。
- **真正的最后手段是自定界帧**：两个裸变长段相邻在结构上不可解，这条路可行但换掉零成本切片与编译期布局锁定（ADR-0005）。

代价结算在写侧：每多一条面，每次 put 就多维护一组条目。

### 写入、删除、查询

动词对是 `put` / `purge`，作用在那对键上——行与它的索引条目由同一个 batch 写出：

```rust
let members: Collection<_, MembershipKey, Membership> = Collection::open(store)?;

// 写一条成员关系：行与 by_member 条目一起落地
members.put(
    &MembershipKey { channel_id: 7, member_id: u },
    &Membership { member_id: u, nickname: "zhang".into(), since_ms: now },
)?;

// 正向：这个频道的成员，主键上的一次前缀扫描
let probe = PrefixProbe::<MembershipKey>::new(7u64.to_be_bytes().to_vec());
let rows = members.scan_keys(&probe);

// 反向：这个人在哪些频道，一次索引扫描 + 回表
let channels = members.scan::<__OkmIndex_Membership_by_member>(u.as_bytes())?;

// 删除：两个条目在同一个 batch 里离开
members.purge(&MembershipKey { channel_id: 7, member_id: u })?;
```

关系的身份就是这对端点：两个端点之间至多一行，由键本身保证，不需要别的东西。加一条是调用一次，删一条也是；身份永远不动。

### 反向查询：声明索引

不再有「截断身份」要解码（ADR-0051）。反向方向是一次索引扫描，每条命中都带回它的键，`scan` 还带回行本身：

```rust
// 这个成员在哪些频道？一次索引扫描，每条命中指向它的行。
for (key, row) in members.scan::<__OkmIndex_Membership_by_member>(member_id.as_bytes())? {
    let channel_id = key.decoded.channel_id;   // 那对身份，从条目尾段解出来
    let since = row.map(|r| r.since_ms);        // 回表；行已不在了就是 None
}
```

`KeyEncode` 同时派生前缀编码器，所以复合键的正向扫描不用手拼探针：`K::prefix().field(..).finish()` 造出的 `PrefixProbe` 只匹配你指名的前几个字段。

### 行的运行时用法（`Collection`）

`DocumentEncode` 声明的访问方法在查询侧具名为索引类型。索引声明的派生物在展开点（本文件）生成：`ok_index(by_org ...)` 生成索引类型 `__OkmIndex_User_by_org`（机械拼接，无大小写转换），`use` 别名后即可作泛型参数。名字是写出来的而不是藏起来的，因为调用方要写它——生成的 item 是「可猜的」，不带卫生性（ADR-0053）；卫生性用在生成函数体自己的局部变量上，所以名为 `b` 的字段不会弄坏解码器。`Document::collection` 构建装配点，调用处无需重复 key 类型：

```rust
use okm_core::TestStore;
use __OkmIndex_User_by_org as ByOrg; // 索引类型：ok_index(by_org) 的派生物

let t = <User as Document>::collection(TestStore::default());

t.put(&user, &User { org_id: 7, created_at: 30, reputation: 100, bio_len: 2 })?;

// 任意访问方法上的最左前缀扫描。访问方法后面的那个类型参数说「每条命中要读出什么」，
// 顺序由调用方给：(字段段, 主键, 行) 在这里——去掉 Row 就一次 payload 都不读，
// 那正是 join 做的（先对条目求交，再只给幸存者回表）。
let rows = t.scan::<ByOrg>(&7u32.to_be_bytes())
    .collect::<Result<Vec<_>>>()?;   // 扫描就是迭代器；这是它的急切镜子
for (fields, key, row) in rows {
    // fields: 索引字段解码后的值（这里是 org_id）——你按它扫描的那一列
    // key:    解码的 UserKey（PrefixKey：条目带全长时就是全长）
    // row:    payload 存在时为 Some(解码的 User)
}

let entries = t.scan::<ByOrg>(&7u32.to_be_bytes())
    .parts::<(parts::Fields, parts::Key)>()
    .collect::<Result<Vec<_>>>()?;

t.purge(&user)?; // 删除主键 + 所有已声明的索引 entry（+ 动态段；多值索引逐条清除，无悬挂条目）
```

多值函数索引的声明与查询（倒排索引形态——token 是数据段，主键前缀从尾部反推）。func 返回 `Vec` 是契约而非偷懒：put 收到返回值后立即逐条写入，惰性迭代器没有收益，一次 `collect` 换 trait 面最小：

```rust
fn tokens(row: &Doc) -> Vec<String> {
    row.text.split_ascii_whitespace().map(String::from).collect()
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(DocKey)]
#[ok_index(by_token { func(tokens) })]
pub struct Doc {
    pub text: String,
}

use __OkmIndex_Doc_by_token as ByToken;

// 写入：一行 "rust kv" 展开为两条 entry（rust → key，kv → key）
// 查询：token 前缀扫 → 回表，与普通索引无异
let hits = t.scan::<ByToken>(b"rust")?;
```

多值面同样是全文检索脚下的那块原语，而这个用法带着一条在声明之前就该知道的纪律——召回给你什么、频率从哪来：见*倒排索引：召回从索引来，频率从行来*。它产出的条目是一个 token 加一段主键尾的大小，不是一篇文档的大小——写成本随 token 数走、不随行大小走，原因就在这。

等值前缀之外，索引首字段上的比较谓词是一个物理 key 区间（ADR-0020）：`scan_range::<I>(begin, end)`——OKM 每种编码都保持字节序 == 值序，`1 < a < 100` 只读 `[1, 100)` 内的行。配方见[查询指南](query-recipes.zh-CN.md)「where 的形态」一节。

### 动态句柄：`new` 声明，`open` 读取

schema 也可以以数据形式到达，而不必是 Rust 类型：`DynamicCollection<S>`——各语言绑定所乘的那个门面——装配在 `CollectionSchema` 上而不是 `K`/`R` 上。它有两个构造函数，区别在于声明从哪来，不在便利：

| 构造函数 | 声明在哪里 | 句柄带什么 |
|---|---|---|
| `DynamicCollection::new(store, ns, schema, indexes)` | 调用方手里 | schema，加上调用方声明的 access method（`with_reduces` 再加 reduce 组） |
| `DynamicCollection::open(store, ns)` | 表 attach 时写下的 `[ns][0x1F]` 行（ADR-0043、ADR-0074 §5） | store 持有的那份声明——不含 access method |

`new` 不做任何 I/O：它是一次声明，那一行由第一次 `ensure_layout()` 写下。`open` 读那一行，拒绝 schema 写着别的 ns 的行（ns 与声明成对同行），并用那些字节编译路由——于是只知道 ns 的读者就能看到写者那一侧的视图，不必自己带一份可能漂移的副本。`open` 给不了的恰是 access method 与 reduce 组：它们只有声明、从不入档（ADR-0076），所以为探针建的表仍然用 `new` 加上它读到的那份 schema 组装。

### 引擎是装配点的选择

`Collection::open(store)` 收的是一个 store，任何类型上都没有东西说自己跑在哪个引擎上（ADR-0010——装配点选引擎，声明只拥有 ns）。所以这个自由属于每一张表，不只属于副表：同一个应用里的表不必共用一个引擎。热的表可以待在小而快的引擎上，payload 表待在为容量调的 LSM 上，只读的导出表随便找个落盘便宜的。关系型里同样的愿望要以 foreign server 或链接表的形式出现；在这里它是模型的免费推论——一张表本来就是一个独立的键空间、配一个自己的句柄，换地方不需要为它架桥。

自由度到一条线为止：**提交是按 store 的。** 同一个引擎上的两个 collection 写进一个 `Batch`、一次提交——父行与副表同时生效就靠这个；分在两个引擎上就是两次提交，所以必须同时生效的那一对要待在一个引擎里。按访问模式拆是免费的，按引擎拆是持久性和原子性的边界，而这条边界跟着 store 走、不跟着 ns 走：捕获与恢复同样是整 store 的，搬到别的引擎上的表由那个 store 的日志捕获。

### 一张表 = 一个键类型 + 一个行类型

两处声明，不是一处（ADR-0044）。键是地址——`KeyEncode`，定宽、有序字节。行是值——`DocumentEncode`——`#[ok_ref(ProfileKey)]` 把它**绑定**到键上，而不是把键嵌进去：行里没有任何键字节。

```rust
#[derive(KeyEncode, Clone, PartialEq, Debug)]
pub struct ProfileKey {
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(ProfileKey)]
#[ok_ns(41)]
pub struct Profile {
    pub user_id: u64, // 与键字段同名：但它是另一个字段，互不相关
    pub bio: String,
}
```

`Collection<S, K, R>` 同时携带两半，`R::Key = K` 在编译期把它们钉在一起；`Document::collection(store)` 从 `R` 读出 `K`，调用点因此从不重述键类型。三个后果，都是故意的：

- **一个键类型，多张表。** 因为读是整值、写是整值替换（开头那两条属性），"一个实体、两半"就长成"一个键类型、两张表"（ADR-0036）：以父表键类型为键的第二个行类型，住自己的 ns，键 payload 逐字节相同——`ProfileStats { views: u32 }` 挂在 `ProfileKey` 上，代价是多一次点读而不是第二套键空间，而且它的写永远不重编那一行。两张表其余部分互相独立，包括各自的提交。
- **上面那个 `user_id` 是两个字段，不是一个字段存了两遍。** 键里的 `user_id` 是地址；行里的  `user_id` 是数据，允许与之不同——为索引而反规范化的副本，或者为了让读者不必从键重新推导。不去重、不报错、读路径上也不比较。
- **名字由声明分类，不由键分类。** 整文档写入时，名字只要是已声明的载荷字段就更新行，其余的名字  落进动态段（ADR-0012）。键自己的字节从不出现在文档 map 里——那个 map 是载荷字段加动态段。

与 SQL 的分界是结构性的，就在这里。关系引擎把键藏在行里，一个被切出去放进溢出页的值只是引擎细节，用行 id 加一个追加在后的分块序号定位。okm 没有键之外的行——一张表**就是**一段键空间——所以同样的切分是一张**声明出来的副表**，它的 ns 坐在地址最前面，键 payload 逐字节不变。于是：副表仍然按父表的键前缀扫描、自己独立提交，而没有任何东西能把两半 join 回来——组合是应用自己的两次点读（ADR-0036）。

#### 案例：key 就是身份——prism 的改写，以及仍然留下的五处镜像

关系模型的习惯是"行自己拥有一个 id"：一个替代键占一列，一列之上建一个索引，每次读再把 id 从行里带出来。okm 没有键之外的行，于是这个习惯要付两笔账——地址存了第二份，以及一份只有写者靠自觉才维持得住的"键与载荷"状态。prism 的身份三张表被改写过，删掉的就是这两笔（`crates/prism/src/identity.rs`，2026-10-30）：

```rust
// 改前：u64 计数器在键里，再镜像进行里，好让一个 reduce 能在载荷上折叠
pub struct AccountKey { pub id: u64 }
#[ok_ref(AccountKey)]
#[ok_index(by_name { fields(username) })]
#[ok_reduce(HighWater(id) { group(global) })]   // 下一个 id = 载荷上的 MAX
pub struct Account { pub id: u64, pub username: String, pub nickname: String, pub password_hash: String, pub global: u32 }

// 改后：键就是 id，行只说自己说不出、键也说不出以外的东西
pub type UserId = Uuid7;
#[ok_ref(Uuid7)]
#[ok_index(by_name { fields(username) })]
pub struct Account { pub username: String, pub nickname: String, pub password_hash: String }
```

三张表（`Account` ns 50、`Device` ns 51、`Token` ns 53）现在都不带 id 字段。一起走的还有三件机器：镜像字段本身、发 u64 id 的那个 `HighWater` reduce，以及只为"reduce 需要一个组"而存在的常量列 `global`。`Uuid7` 自己就是自己的编号，没有东西需要计数。

键不是列的廉价替代品，它在四个方向上更强，而这四条都不是行内字段能提供的：

- **它是读路径，不只是地址。** "这个用户的全部设备"是键的组合，不是索引：`[org][user][device]` 之下，`scan_keys(&DeviceKey::prefix().org(7).user(11).finish())` 就是整个查询——对主表的一次前缀扫描，零声明，而且惰性（`.take(n)` 是 LIMIT，`.rev()` 是"最新在前"的一页）。这里正是本模型与 SQL 分岔的地方，原因在开头那两条属性（键序即扫描序、没有优化器）：那边的索引是数据的一份**副本**，用不用由优化器决定；这边的读所需顺序**就是**存储顺序，所以标识一行的那些字节同时也在给它分组。只有键排不出的维度才需要声明一个面（ADR-0049）。
- **它有序。** 键的字节就是所有扫描的排序（定宽大端、前缀单调的 VarInt）。键里放 `Uuid7`，创建顺序精确到毫秒，不用时间戳字段、不用索引就读得出来——同一毫秒内按随机尾部排序，而这对插入局部性已经够用，这也是 btree 的热页能一直热的原因。token 用 `Uuid4`，等于用类型声明"凭据没有值得保留的顺序"。
- **它不会漂。** 地址由写者一次构造，没有第二份要同步，也没有任何读路径能比较两个 id 然后发现不一致。
- **每次读它都已经在手上。** 点读用的就是调用方传进来的键；`scan` 在每条命中旁边返回 `PrefixKey<K>`（默认 parts 是 `(Fields, Key, Row)`）。镜像出来的 id 交给调用方的，是它本来就有的东西。

值**应该**携带的是别人的 id——`Device.user`、`Token.device`：键没有编码进去的外部关系。那是数据，它可能变化，而且没有任何读能从地址里把它推导出来。

把这一族每个声明过的行都过一遍（aura、prism、krystallizer、mudra、effector、gravity），找到五处镜像，每一处旁边都写着自己的理由：

| 位置 | 镜像的是 | 为什么在那 | 什么时候退休 |
|---|---|---|---|
| aura `meta.rs` `BoothName.id` | 发出的代理 id | `HighWater(id)` 这个 reduce 在载荷字段上折叠 | ADR-0024 的键字段组进到 derive 之后（aura 自己的注释这么写） |
| aura `mq.rs` `InstanceKeyRegistry.id` | 发出的代理 id | 同一个 reduce | 同上 |
| aura `mq.rs` `EventRoute.booth_id` | 一段键 | `ok_index` 的字段必须是载荷字段，而 `by_booth` 扫的是它 | 索引能指名键的一段之后 |
| aura `meta.rs` `CodeBlob.sha256` | 整个键 | 可观察性：裸扫描能看到自己的内容地址（这张表没有声明任何索引） | 随时——五处里最便宜的一处 |
| prism `nodes.rs` `Node.id` | 发出的节点 id | 又是 `HighWater(id)` | 节点 id 不再是本地计数器之后 |

五处都不是 SQL 习惯的残留，每一处都是对模型**目前还不允许**的东西的绕行，其中四处已经把退休条件写在了旁边。真正要提防的是第六种：一个永远等于它上面那个键、又没有任何退休条件的字段。那个字段就是"地址说了两遍"——删掉它，而不是加一处比较把两者对齐。

同一谱系的另一端是 aura 的 `MqData`，它的行类型是空的（`pub struct MqData {}`）：事件、实例键、序号就是键，深度与写头是两个 reduce，没有东西需要说第二遍。

### 动态字段：document API（ADR-0012）

一套编码同时服务声明行与外部数据。声明字段照常走热/冷段；其余落进**动态段**（固定面 0x01），以「值区 + 块表」存储——`toc_len u16 | blocks | values`，条目是 `[字段编号][头]`（一字节：长度、类型、复合位），嵌套按广度优先分块（ADR-0057；字节与尺寸区间见 [动态段](internals/dynamic-segment.zh-CN.md)）——名字在**字段名词汇表**（固定面 0x02/0x03）里首次出现时分配。`Collection` 上的读写**用局部（part）声明自己要看什么**：`get_row` 是**结构体门**（只有行——不载入词汇表、不碰动态段，编译期 schema 这条路），`get::<(parts::Row, parts::Value)>` 点名它要的那些半、就付那些的代价；而写只有一个动词，**载荷类型选门**——`put(&key, &R)` 是结构体门，`put(&key, &map)` 与 `put(&key, (&map,))` 是整文档门（ADR-0035，已修订）。

分类只按 payload 声明（热段或冷段），没有别的判据。与 key 字段同名的名字也不特殊：OKM本质上是 KV 存储，键与值是两件独立的东西，所以那个名字只是值里的一个字段，落进动态段。身份仍然来自键——任何 map 都移不动它，一个写着 `org_id` 的 map 也不会在 `org_id` 处造出任何行。这里不需要加检查，也不需要替使用者消除混淆：把键和值混为一谈的人，拿到的是他自己要的东西。

**声明字段是做什么的，动态段是做什么的。** 声明 payload 字段是一列类型化的列：类型在写入之前就固定，在行里占一个固定偏移，它换来的是按名字或按值寻址它的那些操作——类型化读、探针、声明的面、reduce。这些操作一样都不碰、装的值形态又逐条变化（任意 JSON）的字段，声明不带来任何东西：`Str` 不描述内容、不能被查询，只是把动态段数据搬进槽 0。这类数据住动态段，而动态段是结构化的存储而不是一袋文本：名字在整表共享的字段名词汇表里 intern 一次（嵌套 map 共用同一词汇表），编号是 varint，无符号与有符号整数是最小宽大端，`F64` 八字节，字符串只带字节和长度。两项代价跟着它：词汇表只增不减——见过的每个不同名字都为这张表累积——以及文档是 map，顶层标量或数组值必须挂在某个名字下。可互操作的 JSON 数字域是 double（`|n| ≤ 2^53 − 1`），`Variant`（`u64`/`i64`/`f64`）覆盖并超出它；64 位之外的整数以类型化错误拒绝——bigint 表示是另一次扩展。

写是一个动词，走哪条路由载荷类型决定。三条面的生命周期本来就推不出自动词名——它们推得出自载荷**是什么**：

| 载荷 | 路径 |
|---|---|
| `&R` | 行与它的面。新行快速路径：**不**清理旧值的面（那是 `purge` / `save_with_prev_into` 的事） |
| `&Variant::Map(map)`（动态侧是 `&Dict`） | 局部文档：声明名是一次行 RMW（旧面被扫掉、账本被补偿），其余名字各自覆盖动态段里的自己，map 没点到的名字保持库里的值 |
| `(&Variant::Map(map),)`（动态侧是 `(&Dict,)`） | 整份文档：map 就是文档——缺席的声明字段取默认，未点名的动态名被移除 |
| `purge` | 两槽、一次提交——唯一的删除动词 |

标量或数组载荷被拒绝（`Error::NotADocument`）：标量是字段的**值**，不是文档。载荷是调用方的数据，所以被拒绝的写什么都不写。

读是局部，拼装归调用方。这里**刻意不提供**拼装函数：行用 `Document::to_value` 转成一个值（它的名字 map 包成 `Variant::Map`），两个值用 `Variant::merge` / `merged` 合成——对象按名字逐个合并、嵌套对象递归，其余情况右侧替换左侧（数组是一个值，不是一串名字）。

```rust
// 点读按调用方的顺序点名局部，只解码被点到的那些：
// Row 是槽 0，Value 是槽 1（以 Variant::Map 呈递）。
let (row, dyn_) = t.get::<(parts::Row, parts::Value)>(&key)?;  // (Option<R>, Option<Variant>)
t.get_row(&key)?;                              // get::<(parts::Row,)> 的糖 —— Option<R>
t.get::<(parts::Value,)>(&key)?;               // 只要槽 1，行根本不解码

// 文档：行转成一个值，动态段叠在它上面。只有两个槽都空才是 None——
// 只有动态段的文档照样答得出来。
let doc = match (row, dyn_) {
    (None, None) => None,
    (row, dyn_) => Some(
        row.map(|r| r.to_value())   // Option<Variant::Map>
            .unwrap_or_default()    // 缺席的那一半不贡献名字
            .merged(dyn_.unwrap_or_default()),
    ),
};

// 局部写：命中声明的名字是一次行 RMW（走 typed 路径，旧面一并清理），
// 未知名字只覆盖动态段里对应的那些名字。
t.put(&key, &patch)?;                         // Dict / Variant::Map

// 整体替换：map 就是文档——缺席的声明字段取默认，未点名的动态名被移除。
// 单元素元组就是「整份文档」那个臂。
t.put(&key, (&doc.unwrap_or_default(),))?;

// 两槽一次提交——唯一的删除动词：行与动态段一起走（行不可能活过它的段）
t.purge(&key)?;                               // -> bool（原来有东西）
```

- `Variant` 是一份文档能持有的值种类的 tagged union（带标签联合）：`U8`/`U16`/`U32`/`U64`/`I64`/`F64`/`Str`/`Bytes`/`Bool`/`Null`/`Array`/`Map`——`Map` 就是按名字键控的对象（文档本身就是它），嵌套 `Map` 以原生帧递归（类型标签 7），共享所在表的词汇表；不依赖 CBOR。
- 那个对象是 `okm_value::Dict`，是类型而不是别名：一个按插入序的名字 → 值 map，表面是一份显式的方法清单（`get`、`insert`、`len`、`iter`……），每个都写在类型上并转发给底层 map。没有 `Deref`，所以底层容器的名字在 API 里一处都不出现，强制转换也无法把 `&Dict` 交给 `fn f(&<容器>)`，契约没列的底层方法也够不到；换容器只改那一个 impl 块。契约因此是这个类型给的：迭代是**插入序**（覆写保留名字原来的位置），相等忽略顺序，需要规范顺序的调用点自己排序。`Array` 保持朴素 `Vec`——向量只有一个规范实现；而有序 map 的实现（连带它暗含的顺序保证）是模型必须自己拥有的设计选择。
- `Bytes` 是词汇表中的**不透明成员**：存储层不解释任何东西——只有  tag 与总长度；内容及其含义属于应用。不透明说的是**内容**：帧的  `[len]` 前缀是 payload 定界（编码层的职责——多字段载荷靠它切分），  不是对内容的解释；`String` 带同样的头。它是扩展类型的标准逃生舱：  新编码先以 Bytes 形态落地，未来提升为一等类型是纯增量变更。  字段名承担 tag 刻意不承担的语义（`embed_v1`、`attrs_cbor`）。
- 未知名字在这里是**正常输入**（外部数据、MQ payload）；「未知字段拒绝」  纪律只适用于声明路径的 typed 解码器。
- 声明字段走自己声明的面（`0x4nnn` 索引族）可索引。动态字段可索引，方式是声明一条 path 索引（ADR-0029：每个解析出的值一条条目，值类型限有存储形态编码的那些——  U8/U16/U32/U64/FixedBytes/Str）——已在 schema 驱动的（`DynamicCollection`）写路径上落地；typed collection 自己的动态段还没有这套维护。动态**名字**永远不能当 key 材料：名字是运行期数据，动态路径只能靠它的声明被寻址，不能靠 key。
- 值形态过边界时用它自己，而不是调用方每个方向手写一遍 `match`：`Variant` 的 `Serialize`/`Deserialize` 挂在同一个 `schema-serde` feature 后面。反序列化走 `deserialize_any`，因此格式必须自描述（JSON、CBOR——不是 bincode）；JSON 下有两处避免不了的塌缩，已写进文档：`Bytes` 呈数字数组（CBOR 保留字节串），非负 `Int` 读回来成 `UInt`。存储编码不变：块表的条目 + 词汇表 id 仍是落盘表示（ADR-0057）。
- schema 导出（`CollectionSchema`，serde 在 `schema-serde` feature 后）驱动嵌入式语言读取器的动态 codec——Python（PyO3）与 Steel binding 在`bindings/`，与 Rust derive 字节一致（交叉测试锁定）。版本默认值迁移在动态读路径同样生效：字面量 `#[ok_default]` 随 schema 走。

### 动态段上的路径索引（ADR-0029）

访问方法可以命名一条指向无 schema 区的**路径**，而不只是声明字段：

```rust
use okm_core::model::access_method::AccessMethod;
use okm_core::field::FieldType;
use okm_core::model::path::Path;

// 嵌套对象字段
let by_author = AccessMethod::path(0x4001, Path::parse("author.name")?, FieldType::Str)?;
// 数组路径：每个元素一条条目（扇出）
let by_tag = AccessMethod::path(0x4002, Path::parse("tags")?, FieldType::Str)?;
// 钉住某个元素：恰好一条
let by_first_href = AccessMethod::path(0x4003, Path::parse("refs[0].href")?, FieldType::Str)?;
```

- **组件**：`Field(name)`——对象键，经该表字段名词汇表入典；`Index(u32)`——数组位次（数据：不入典，且不跨变更稳定）；`Key(bytes)`——字面键，不入典。前两者与 `Index` 是两个命名空间、两种 walker 操作（map 取值 vs 数组下标），不是一个被 niche 的整数。
- **解析**：数组之后的任何组件都会对每个元素扇出（通配**就是"没有`Index`"**）；路径止于数组时对其标量叶子扇出；`Index` 钉住恰好一个元素。名字缺失、下标越界、路径止于对象，都解析为空。
- **值类型由声明给出**（`FieldType`）：条目段是字节有序的，而路径没有 schema字段可查。无符号类型还接受动态读路径产生的加宽形态（写入的 `U32` 读回是`U64`）——这正是让"条目字节是存储值的函数"成立的东西：覆写清扫重算出的键与写入时构造的完全一致，值变更后不会留下旧条目。**维护挂在整文档写路径上**（`put` 的整文档载荷，或 `purge` 删除）。主文档路径按构造跳过路径声明：主文档上深度为 1 的路径恰恰就是普通索引；一个条目集合只有一个维护者。
- 变体与声明类型不符的值不产条目、也不报错——"属性缺失即空结果"同一条规则。
- **查询**就是普通的最左前缀扫描（`scan(slot, prefix)`），值的区间由 ADR-0020的范围扫描覆盖。路径的规范编码（自定界、不前置计数）是"路径作为数据"时的形态——声明载体与导出的 schema；条目键携带的是 slot，从不携带路径。

### 嵌入文档（`Ref<D, K>` 与 `Refs<D, K>`）

以 **key 引用**嵌入子文档：父文档的字段在 wire 上只携带子文档的 key（定宽、热段）；子文档是独立完整的 document，有自己的 ns/key 和自己的索引。内存形态是 `key` + `Option<value>`：

```rust
#[derive(KeyEncode)]
pub struct AddressKey { pub owner_id: u64, pub kind: u8 }

#[derive(DocumentEncode)]
#[ok_ref(AddressKey)]
#[ok_ns(42)]
pub struct Address {          // 独立完整的 document
    pub city: String,
    pub zip: u32,
}

#[derive(DocumentEncode)]
#[ok_ref(OwnerKey)]
#[ok_ns(41)]
pub struct User {
    pub level: u32,
    pub address: Ref<Address, AddressKey>,  // 无需 attribute
}
```

- **写入 `Some(value)`**（`Ref::own(key, value)`）：父文档的 `put` 同时写子文档 payload 与子文档自己的索引条目，同一 store batch（同一原子边界）。
- **写入 `None`**（`Ref::ref_key(key)`）：引用已存在的子文档——父文档只存 key，不碰子文档。这是共享、多对一的形态（多个 user 指向同一个 address）。
- **读取**：`get` 自动解引用——按存储的 key 取子文档并回填。子文档缺失（引用语义下被独立删除）读回 `value: None`——可见的缺失，不是 panic。查询直接返回嵌套结构体。
- **覆盖**：换 key 会释放旧引用——旧文档指向而新文档不指向的 key 被删除。不 cascade：共享的子文档存活；拥有式级联（`#[ok_embed(own)]`）是可能的后续扩展。
- 无需 attribute：derive 从字段类型识别 `Ref<D, K>` / `List<D, K>`，与 `Reverse<T>` / `Quant<P>` 同一纪律。
- **列表**：`Refs<D, K>` 嵌入多个子文档——wire 是冷段 TLV 帧 `[count][key × n]`；内存是 `keys` + 下标对齐的 `values: Vec<Option<D>>`（悬空引用保持可见）。子 key 必须自带列表内身份（`owner_id + seq`）——OKM 从不往 key 上追加位置序号。旧引用释放覆盖列表缩短：旧列表持有而新列表没有的 key 会被删除。`Refs` 就是上文一对多关系的声明式载体：子文档在独立 ns 范式化存储，父字段持有外键集合。
- **身份分界线**：元素有身份（要独立索引、共享、独立更新）→ `Ref`/`Refs`；纯值元素（`Vec<String>` 字段、动态 `Array` 帧）→ 不适用——标量没有 key，对它做 key 引用是范畴错误。
- map 视图（`to_map`）把嵌入字段 lift 为 `Bytes(子 key)`——wire 事实；子文档的值属于子 collection，不属于这个 map。

嵌入是字段跨文档关联的三种方式之一——`includes` 把值拷贝进索引条目（免回表）、动态帧把值嵌进单个 payload、嵌入引用一个独立文档（共享身份、独立索引、独立生命周期）。

### 布局代次：段头说明这批字节属于谁

payload 没有头。字节就是两段背靠背——`[hot segment][cold TLV]`——两段之间的界是声明的编译期事实（`HOT_WIDTH`），所以一行不重复读者已经知道的东西，空文档就是零字节。

代次在往外一层：**段**头里的 `layout_version`，而 `#[ok_layout(version = N)]`（默认 1）是声明这一侧的那个号——它是身份，永远不是兼容承诺（ADR-0042）。没有逐行比较，因为读一行必然伴随它的日志；字节不必为自己作证：

- **一个分段按它自己段头里带的声明来读**——`SegmentMeta::schema`，与 store 的 meta 行装的是同一段 `CollectionSchema` 字节，按文件写一次，而不是按目录写在旁边的 sidecar（ADR-0074 §2）。段头点名的字节本构建解不了就停下并点名那个号；绝不借旁边那份，因为借就是把一段载荷读成另一行。没有第二个读器，也没有「尽量读」。
- **目录是永久的，所以它会积累几代**。changelog 路径永不更换（ADR-0056 §5/§6）：升级把自己的段追加在老段旁边，每段都把声明写在自己的段头里，也不因为最新段是别的构建写的就拒绝一个目录。**一个窗口只属于一代**，因为它只用一份声明解码。
- **身份是按表的**：一个构建、一个库、一个进程；每张表的日志各自说明自己的形态，于是代次可以逐表迁移。
- **不换代就能吸收的只有 cold 半边**：cold TLV 帧缺席即该字段从未写过，取它的声明默认值：

  ```rust
  #[ok_default(100)]  pub reputation: u32,   // 任意表达式；缺席 → T::default()
  pub bio_len: u16,                          // 无注解 → T::default()（0）
  ```

  **hot** 侧追加会移动这个界，把它之后每个 cold 帧都挪位，所以那是一次形态变更——新代次，不是解码器能吸收的追加。`#[ok_default]` 讲的是「字段缺席」，不是「读者容忍一个自己没有的形态」。
- **形态（FORM）的改变就是形态变更，而字节说不出来。** 分类字段是咬人的那处：`Enum` 标记和 `Vocab` id 都是小整数，旧字节在新声明下解码不报错，却落进**另一个类别**。默认值和界都救不了它，护栏是段头那个号。
- **没有「读中升级」。** 碰巧解出来的旧 payload 是运气，不是迁移：行只有在「用写它的那份声明解、用读它的那份声明写」时才跨越。在同一个库里，这就是 `okm-log migrate`（ADR-0075）；跨库时是导出 → 导入，那也是唯一能把标签重新铸进目标词表的路径（ADR-0032 §7）。
- **原地换二进制恰好只在布局没变时免费**：号相同，没有东西要搬，停机就是重启。布局**变了**时，代际是表地址里的一位（ADR-0075），于是两代在同一个库里共存，不需要任何第二份：旧区间照旧服务所有读，`okm-log migrate` 按新声明把它拷过去，翻转是一条记录，`okm-log vacuum` 退役旧区间。峰值只是这一张表的行出现两次——从来不是整个库。
- attach 时的 `ensure_layout` 记录声明的布局版本与面指纹（ADR-0043、ADR-0048）并回答它读到的行——拒绝不属于这个代次的行：记着这个构建不认识的 `version`（`LayoutMismatch`），或者一个 `version` 都没记（`LayoutUnstamped`）。

### 表自己的记录（固定面 0x1F）

一张表可以描述自己。固定面 **0x1F** 每表一条——`[partition?][ns][0x1F]`，无尾缀——值是**名字 → 字节的映射**（ADR-0043）。`version` 是写入方所说的布局代次，一字节，就是声明自己的那个号（`Document::LAYOUT_VERSION`）；消费者想记录关于这个 store 的其它信息，就写在它旁边，不需要任何布局决定。

```text
[count u16 BE] ( [name_len varint][名字 UTF-8][value_len varint][字节] )*
```

有三个名字属于运行时。`version` 是写入方所说的布局代次——一字节，声明的 `LAYOUT_VERSION`——而且是承重的那个：布局变更是在这张表自己的地址上做一次迁移（ADR-0075），所以活跃记录写着本构建不认识的号的库，在挂载处就被拒绝（`LayoutMismatch { stored, current }`），而不是在一份从未写过它的声明下被逐行解码——而且这个拒绝会点名要迁移的那张表。这个名字是**必需**的，不是可选的：一个 `version` 都没记的行同样被拒绝（`LayoutUnstamped { current }`），因为这里没有更老的布局要容忍，本构建没盖过戳的库就不是这个布局的库。`faces` 是这份声明诸派生面的指纹——`#[ok_index]` 的槽住在它们自己的 ns 里，改动它们一个 payload 字节都不动（ADR-0048）——它从声明算出来，不是填出来的。`Collection::faces_status()` 比对它，答 `Match` / `Stale` / `Unknown`，而 `Collection::rebuild_faces(chunk)` / `Graph::reindex(chunk)` 是修复 `Stale` 的动词，提交按块切分；`ensure_layout` 绝不为**指纹**拒绝：在这个机制之前写的库会挂在一个它永远满足不了的检查上，而过期的面是可修复的漂移，不是读不懂的行。

`Collection::ensure_layout()` 是首次接触动词，写的是运行时的布局名字：行缺席就种下 `version`（这个构建的号）与 `faces`（这份声明派生面的指纹）；行已在就拒绝不属于这个代次的行——记着别的号（`LayoutMismatch { stored, current }`）或者一个号都没记（`LayoutUnstamped { current }`）——否则原样返回那一行，因为去「修」指纹就会抹掉维护动词要据此动作的 `Stale` 信号。只有行缺席才豁免：那里没有可以和它不一致的东西，于是种子化、永不被拒。`set_meta(name, value)` 记录调用方自己的名字、用这个构建的号重新盖上 `version`（所以形状戳记无法被改掉），并且宁可拒绝也不给一个盖着别的代次、或者根本没盖号的行重新贴标签。在挂载处调 `ensure_layout`：每张表在每个 store、每个进程各一次点读，绝不是每行的成本——同一张表在同一 store 上的第二次及以后每次 `Collection::open` 都是快查命中（ADR-0078）。`open` 是唯一构造函数（ADR-0074），已经没有需要保护的零 I/O `new`。

三条边界。它不是**行**：行扫描与导出按 slot 过滤，0x1F 要像 0x01/0x02 一样跳过。它**不进**导出与快照：它描述的是**写入方**的形状，导入方给自己的表盖自己的戳。而且它是**检测**装置，不是兼容承诺（ADR-0042）：把「形状不对的 store」变成挂载时的拒绝，而不是读到第一行才解码失败；它从不让旧形状变得可读。

dynamic codec（Python/Steel 的 schema 驱动编解码）从 `CollectionSchema` 镜像同一条规则——字段默认值随 schema 走，动态读取器执行同一套解码规则。

### Payload 字段类型与包装类型

每个声明字段都落在这几种 wire 形态里。下表是"结构体里的 Rust 类型 → hot/cold 段里的字节"的映射；derive 按类型名识别包装类型，所以拼写是契约。

| Rust 类型 | wire | 宽度 | 用于 |
|---|---|---|---|
| `u8` `u16` `u32` `u64`、`i8` … `i64` | 定宽 BE | 1/2/4/8 | 数字、id、计数器 |
| `[u8; N]` | 原样 N 字节 | N | 摘要、定长二进制 |
| `String` | UTF-8，TLV 帧 | 0（cold） | 文本、自由标签 |
| `Bytes` | 原始字节，TLV 帧 | 0（cold） | 不透明载荷 |
| `Vocab<N>` | 该字段数据词表里的 N 字节 id（`N` = `u8`…`u128`，默认 `u8`） | 1/2/4/8/16 | **标签由数据长出来**的分类值（导入的状态列、标签、事件名） |
| `VarInt<T>` | 前缀单调变长整数 | 0（cold），字节序 = 值序 | 需要进索引排序、但通常很小的整数 |
| `Quant<P>`（裸 `Quant` = P3） | 定点 `i64` | 8 | 需要精确存储的小数 |
| `Offset` + `#[ok_offset(base = N)]` | 相对 `base` 的 `u32` 位移 | 4 | 已知窗口内的时间戳或单调值 |
| `Reverse<T>` | 位翻转的 `T` | `T` 的宽度 | 不另开一列就能让索引降序 |
| `Vector<T>` | `[count u32 BE][元素]` | 0（cold） | 同质数值列表（嵌入向量） |
| `Ref<D, K>` / `Refs<D, K>` | 子文档的 key 字节 | key 宽度 / 0 | 进 payload 的文档关系（见「嵌入文档」） |

由这些形态推出三条规则：

- **以「标签」形式到达的分类值是 `Vocab<N>`，不是 Rust enum。** 标签↔id 的映射住在 collection 的数据词表里，
于是动态写入方能引入一个分类、动态读者能说出它。`N` 是 id 宽度，也是唯一可调的旋钮：`Vocab<u8>`（默认）每字段 256 个标签、每行一字节；`Vocab<u16>` 65536 个、两字节；依次到`u128`。每个字段拥有自己的词表，所以预算按字段算。id→label 那个方向就是该字段在 collection 句柄上的缓存：一个标签见过一次之后，在句柄活着期间只花一次探针，而不是每篇文档一次。它没有顺序——需要按语义排序的字段另声明一个 rank 列。消费侧的 enum 语义（match 分支、穷尽性检查）归消费方：自己包一层 enum，在边界处转换。
- **`Option<T>` 不是字段类型。** 缺失由每个字段自选的哨兵值表达，derive 没有 `Option` 分支
（见下一节）。
- **`Vocab` 字段在写路径上 intern。** `Collection::put` 与 `save_with_prev_into` 在编码前把
标签换成 id；`save_into` 只负责编码，因此要求文档已经通过 collection intern 过。一个字段的词表满了是写错误（`Error::VocabularyExhausted`），不是 panic——收窄值域，或者把这个值建成`String`。容量比宽度少一：分配需要"下一个 id"存在才能推进游标，所以 `Vocab<u8>` 放 255 个标签，不是 256 个。

#### 案例：日志表

高频只追加的日志，宽字段必须自己挣回成本。按上面那张表推出来的声明：

| 字段 | 类型 | 理由 |
|---|---|---|
| `ts` | `u64` | epoch 毫秒：不要包装类型、不要转换，而且普通索引就能排序 |
| `level` | `u8` | 0–5 是**编码**不是标签——映射归消费方，而且它只占一字节 |
| `event` | `Vocab<u16>` | 开放式标签集（`http.request`、`db.timeout`……），动态写入方能扩充、不用重新编译；用 `u16` 是因为 256 个事件类型很快就不够 |
| `module`、`path` | `Vocab<u16>` | 行里带来源模块或访问路径时同理；不带就整条字段省掉 |
| `note` | `String` | 自由文本，永远不做词表——这些值不可枚举 |
| 其余 | 动态段 | 形态随事件类型变化；声明的字段就是每条查询都会过滤或分组的那几个 |

背后的取舍：会被过滤、排序、分组、且类型稳定的字段进 payload；值是"还在增长的集合里的标签"就做成词汇表；形态逐条变化的留在动态段。词表必须是整表共享的，所以它不能住在动态段里（动态值是每行的）。

#### 案例：协议枚举是编码，不是词表——k10r 的 `role`

k10r 的 channel 日志存 `role: u8`（0 user / 1 assistant / 2 tool / 3 system）和 `kind: u8`，旁边是 `content: String`。四个稳定取值，正是上面那张表里最容易让人下手的形状——看着就是 `Vocab<u8>` 该用的地方——而它恰恰是包上词汇表会错的那种。

- **没有东西可 intern。** 词表存在的意义是把重复出现的**字符串**换成定宽 id。`role` 本来就是那个 id，而且线上宽度两种写法都是一字节（`Vocab::WIDTH` = `N::WIDTH`）——包一层，行里一个字节都不省。
- **两条路径都变贵。** `Vocab` 字段编码前要 intern（`okm_value::Vocabulary::id_of` 一次查找、首次见到的标签还要 `ensure` 分配，且没 intern 过的文档不可编码），解码后要 deref（`name_of`），而这个缓存是**每行每字段现造**的。每次投影读都会为一个 schema 早已知道的值付一次查找。
- **那个字节不再自解释。** 现在 `role == 3` 在任何库里都是 system，且在 hot 段的固定偏移上，所以任何在 Rust API 之外读行的人——iceberg 读方、可视化客户端、对导出文件 `grep`——不需要旁表就能解出来。词表 id 按首次写入顺序分配：同一个逻辑 role 在两个库里可能是不同字节。
- **分配标签就是策略。** 现在未知编码按「调用方的 bug」暴露（k10r 的投影回 `null` 而不去猜）；换成词表，`role: "assistent"` 会被铸成一个新 id，把错字吸收进表的域里。

所以判据不是「是不是分类」，而是**值从哪来**。标签来自**由数据生长**的集合（导入的状态列、标签、事件名）→ 需要 `Vocab<N>`：store 得学会这个标签、还得能说出它。编码由**契约**固定（协议枚举、0–5 的 level、kind 字节）→ 那是 schema 已经拥有的数字，包一层只会换回一次查找和第二个真相源。一句话判别：有没有任何写入方可能合法地送来一个 schema 不认识的标签？不会，就没有东西可 intern。

#### 案例：队列就是代际

队列的保留是一个边界，而它的设计通常忘掉这一点。aura 的 `MqData` 是现成的例子：键 `[event_id][instance_key_id][seq]`，序号由 `HighWater` reduce 发，投递是游标之后的范围扫描，深度是 `Count` reduce——而压缩调用 `delete_before`：扫该 slice 的前缀、逐行 `purge`。每一行都是独立提交，而且每次都要展开 `Count` reduce，所以丢弃已消费数据的代价是 O(n 次提交 × (主键 + reduce 读-改-写))，永久支付，而那张表可见的变化只是变小。

换个提法：队列的地址是 **(代, 序号)**，不是"一条我可能删掉的行"——一代是一个连续前缀，于是旧数据是一个数字。

| 表 | 键 | 值 |
|---|---|---|
| `MqData` | `[event][instance][gen u16][seq u64]` | payload |
| `MqSliceHead` | `[event][instance]` | `{ gen, floor, high_water }` |
| `MqCursor` | `[event][instance][booth]` | `{ gen, seq }` |

`gen` 放在 `seq` 前面就是整个机制：一个 slice 的一代是一个连续前缀。

- **转动** = 头部更新与新代的第一条记录写在**同一个批**里。一次提交，所以不存在"消息在、头不指它"的窗口。
- **读** = 从游标到它所在那代的末尾，再从下一代的 `floor` 起。跨代顺序读，没有归并。
- **深度** = `Σ over live gens (high_water - max(cursor, floor))`。`Count` reduce 消失，随它消失的是每次追加上的一次读-改-写。
- **丢弃** = 该 slice 的所有游标都越过第 G 代时，用一个批删掉前缀 `[event][instance][G]`（`Batch` + `commit_batch`；`prune_deprecated_slots` 就是先例）。

不需要新的注解，而这正是要点：`gen` 是普通键字段，头部是普通一行，游标多两个字段，转动搭在本来就有的批上。

换不来的东西：丢弃仍然每行写一个 tombstone。变的是**形状**——一次提交而不是 n 次、没有 reduce 展开、连续范围而不是穿插在追加之间的删除。真正零成本的丢弃需要引擎能一步忘掉一个前缀，而这里的引擎都做不到（fjall 3.1.10 没有 partition drop，slatedb 也没有），这正是 `okm-series` 的 part 建在文件上的原因：文件是唯一能在不需要引擎配合的前提下用一次系统调用丢掉的东西。

什么时候不要这么做：消费者少、积压小的时候，逐行 `purge` 更简单也更诚实。这个协议在每次读和每次写上都要付：多一个键字段、一次头部点读、带代的游标。

### 可空字段：哨兵值，而非 `Option<T>`（ADR-0027 审计）

声明的 `Option<T>` 字段**不受支持**——derive 识别的后续讨论已在未实现状态下关闭（PLAN.md Phase 9，2026-09-20 REJECTED：审计过的表没有一个需要它，定宽 presence 字节相比「普通字段 + 哨兵」什么也换不来）。替代惯用法是**从类型的单位元取哨兵值**：

- `String` / `Bytes` 清空 → 空值（长度 0——拼接的单位元）。清空 = 写入单位元，幂等，无需独立的 null 标记。
- 从未更新的时间戳（`updated_at` 类）→ `0`（「未发生」；mudra 的生命周期字段 `opened_at`/`closed_at`/`deleted_at` 全用它，rebinding 会把 `closed_at` 清回 0——哨兵同时承载「重新打开」的状态）。
- 「无父」id → `0`（真实 id 从 1 起）。
- 标志位 → `u8` 0/1，不用 `bool`（wire 上没有 payload `Option`；2..=255 留给未来状态）。

代价是语义过载：`""` 无法区分「显式清空」和「从未设置」。字段真的需要这个第三态时，答案**不是**可空包装而是显式 Enum（`Unset | Cleared | Set(v)`）——多一个 tag 字节，读取侧不再靠猜。动态段的 `Variant::Null` 已经是这个形态：Null 是开放词汇表的一个 variant，不是 `Option` 包装。

经验法则：字段的空态与类型单位元重合 → 用哨兵；「清空」和「从未设置」必须区分 → 声明状态 Enum——不要把状态编码进哨兵里。

### Schema 稳定性测试

用硬编码 hex 锁定物理字节——任何布局漂移都让 CI 失败。锁住在 `okm-core/tests/index_test.rs`（`entry_layout_hex_lock`）；关系表的两个方向在 `relation_table_test.rs` 里演练：

```rust
// User：ns 9，一条声明的面 by_reputation { fields(reputation) }。
let (k, r) = (UserKey { id: 101 }, User { reputation: 100 });
let e = ByReputation::entry_key(<User as Document>::NS_PREFIX, &k, &r);
assert_eq!(&e[..4], &[0x80, 9, 0x40, 0x01]); // ns 9 + 代次奇偶位（ADR-0075），索引 slot 0x4001
assert_eq!(&e[4..8], &100u32.to_be_bytes()); // 被索引的字段来自 payload
assert_eq!(&e[8..], &k.encode()[..]);        // key 尾段 = 完整主键
assert!(ByReputation::entry_value(&k, &r).is_empty()); // 无 includes → 空 value

// includes 以裸拼接进 value——无 tag、无 length：
// Post.by_timeline includes(title_len)，所以 value 就是 title_len 的 BE 字节。
assert_eq!(ByTimeline::entry_value(&pk, &pr), 42u32.to_be_bytes().to_vec());
```

## 一对多关系

访问方法不只是排序：**一对多关系也能落成前缀分组**。`[tenant_id][org_id][user_id]` 这样的布局，前缀取一个组织内的全部 user——这正是关系模型里"外键 + 列表"的物理化。

OKM 里它以独立 ns 加二级索引的形态出现。索引条目的布局是 `[ns 2B][slot][fields 段][主键前缀]`：`fields(org_id)` 是条目中部的分组/排序段（payload 字段按声明序编码，derive 生成、编译期布局锁定），提供分组前缀；`includes(...)` 是条目 value，复制常用字段免回表。注意这和主键布局无关：分组维度落在索引条目里，可组合、可下线，不存在"后缀无处解码"的问题。也可以直接把用户数据存进列表条目（嵌套式，SQL 里反范式化的"存一起"），存一起效率高，但用户与 org 从此锁定——跳槽要搬数据，与主键复合是同一陷阱。

对应 SQL 的范式化：独立 ns 是范式化的——parent_id、org_name 之类的组织属性只存组织行一份，用户行不带；存一起（反范式化）效率高但耦合，分开（范式化）多一次间接但身份单一。

## 多对多关系：一张表

`#[ok_index]` 声明的访问方法是**表内**的——数据源是行自己的载荷，`put` / `purge` 自动维护。跨表关系是两个独立实体之间的事实，载荷索引够不到。一对多由 `Refs` 承载（见「嵌入文档」）；多对多由**键为这对身份的表**承载——SQL 就是这个形状，因为 SQL 只有表，而这个模型也只有表：

```text
#[derive(KeyEncode)]
struct MembershipKey { channel_id: u64, member_id: Uuid7 }

#[derive(DocumentEncode)]
#[ok_ns(110)]
#[ok_lead(by_member { fields(member_id) })]
struct Membership {
    nickname: String,      // 关系自己知道的事（ADR-0051）
    since_ms: u64,
}
```

主键第一列是正向：一次前缀扫描列出某频道的成员，探针由键自己的 builder 造，拿到的是**解码后的键**而不是字节：

```rust
for key in memberships.scan_keys(&MembershipKey::prefix().channel_id(id).finish()) { … }
```

反向是一条声明的**前导面**（ADR-0054）：`by_member` 让同一批行按键里已有的那一段身份排序，于是 `by_member::prefix().member_id(id).finish()` 扫出「这个人在哪些频道」，`scan::<ByMember>(&probe)` 每次命中返回 `PrefixKey<MembershipKey>` 加上行。它的条目是 `[ns][slot][member_id][channel_id][member_id]`——段直接从键自己的字节里切，行上不需要那一列，两者也不可能不一致。尾巴是**完整主键**（`taken == 24`），所以 `decoded.channel_id` 与 `decoded.member_id` 都是真的，回表由 `scan` 自己完成（`None` 表示扫到读之间那一行消失了）。`put` 在一个 batch 里写行与每一张面；`purge` 一起带走；`rebuild_faces` 从行重建。没有手工维护的部分。

对关系表来说这是反查的**默认**形状，不是两个选项里的一个：身份本来就在键里，覆在它上面的面不占负载、也不会漂。复制成列只是例外，留给前导面拒绝的那些形状——下一小节列了清单。

关系是数据，而这个模型装数据的载体就是集合（ADR-0051）。关系需要的一切，`put` 与各张声明的面自动做：

- **关系上的属性**（`since_ms`、每频道的 `nickname`）就是普通字段，可以建索引、像任何字段一样导出；
- **反向方向是声明的**，不是手写的，而且可从行重建（`rebuild_faces`）；
- **只有一对写动词**（`put` / `purge`），行与每一张面在同一个 batch 里保持一致；
- **行随湖走**：像任何其他文档一样进变更流与湖。

关系的身份就是这对端点——两个端点之间至多一行——因为这对就是主键。加一条成员关系是 `put`，删一条是 `purge`，身份永远不动。

#### 键装的比主键多

在 SQL 里，一个字段进主键是一次**唯一性决定**：多放一个字段就改变了「重复」的含义，所以主键尽量窄，其余排序维度一律变成「列 + 索引」。这里的键是**地址**：它只需要保证一个地址上一行，身份上的唯一性是建模选择（把身份放在最前面即可），再往后加维度根本不涉及约束语义。

前导面把这个差别变成可用的设计空间：任何**不可变、身份形状**的排序维度——加入时间、序号、另一端、租户 id——都可以放进键里，然后让一张面按任意顺序重读同一批字节，一个字段都不用复制进负载。

```text
[channel_id][joined_ms][member_id]      一个频道的成员，按加入顺序
  forward:  前缀 (channel_id) 进入到 joined_ms —— 一次区间读，压根没有索引
  by_member: fields(member_id)        → 反查，行上没有 member_id 列
```

上面两个读读的是同一份事实——没有复制，没有东西需要对账。边界是不可变性，也就是身份一直以来的那条边界：键段不能改，所以写入方会更新它的维度（`status`、计数器、分数）根本不能进键——改了就是搬家。那类东西留成负载列加 `#[ok_index]`，这是可变性该付的代价。

宽键付的是字节与写入局部性，不是正确性：键会出现在主表条目里，也会作为每张面的尾巴再出现一次，所以一张面不需要整条键时用 `key(…)` 截断。因此这是一笔要主动做的取舍——**放进键的是你的扫描要 ORDER BY 的不可变维度**，不是恰好手上有的每一个字段。

规则：不可变的身份进键、用前导面排序；负载里算出来、派生出来、会被修改、要去覆盖的留成列；复制成列只留给前导面拒绝的形状。

### 什么时候反向顺序必须来自一列

前导面只能按身份排序，而身份是定宽、升序的：`KeyEncode` 拒绝 `Reverse`（降序）、`String`/`VarInt`（变长）以及各类包装编解码，前导面也没有 `includes` 和 `func`。反查一旦需要其中任何一样，端点就必须是普通的**负载列**，那张面就必须是普通的 `#[ok_index]`（ADR-0052）：

```text
#[ok_index(by_member { fields(member_id), includes(nickname) })]
struct Membership {
    member_id: Uuid7,      // 反向扫描的那一列
    nickname: String,
    since_ms: u64,
}
```

条目于是装那一列的字节（有 `includes` 时再带上覆盖字段）——`[ns][slot][member_id][nickname] [channel_id][member_id]`——而 `key(channel_id)` 把尾巴截到另一端（28 字节、只出键、用主键前缀续扫）。

代价就是这份副本。那一列是第二个事实源，模型里没有任何东西要求它等于它重复的那段键：走 `put` 的 map 写入可以在键不动的情况下把它改成别的值，反查从此回答的是「列匹配的那些行」，而不是「身份匹配的那些行」。查询需要身份表达不了的东西（降序、文本、派生值、覆盖字段）时取那一列；问的是「同一段关系，从另一端读」时取前导面。

### 另一种键：一个分配的 id 加两条排列索引

同一张表也可以不用这对端点做键，而是用一个分配的 `id`，两个方向各声明一条覆盖两列的索引：

```text
#[derive(KeyEncode)]
struct MembershipKey { id: u64 }          // 由调用方分配

#[derive(DocumentEncode)]
#[ok_ns(110)]
#[ok_index(by_channel { fields(channel_id, member_id) })]
#[ok_index(by_member  { fields(member_id, channel_id) })]
struct Membership {
    channel_id: u64,      // 端点，普通一列
    member_id: Uuid7,     // 端点，普通一列
    nickname: String,     // 关系自己知道的事
    since_ms: u64,
}
```

同一字段集的两种顺序是两条声明，不是一条声明用两次。每条按声明顺序各占一个槽位（这里是 `0x4001`、`0x4002`）、各占一套键空间、各有自己的类型化探针 builder——`by_channel::prefix().channel_id(id).finish()` 与 `by_member::prefix().member_id(id).finish()` 混不起来，两个方向也互不读对方的字节。第二条声明买到的正是共享一条索引给不出的东西：同一批行换一种物理顺序，于是「某频道的成员、按成员排序」和「某成员所在的频道、按频道排序」都是一次扫描。

逐条算这笔代价：

**唯一性：白拿的，还是调用方的规矩。** 以这对端点为键时，「同一对端点至多一行」是键本身的保证，`put` 在这对上是幂等的——不用先读后写，两个写者之间没有窗口。用代理键时这对端点是负载：两行可以携带同一组 `(channel_id, member_id)`，没有东西反对。OKM 没有唯一索引，也没有运行期唯一性检查（ADR-0005 把「声明这些字段唯一」列为一条逃生口，代价是静默丢行），于是去重变成调用方的先读后写，两个动作之间的窗口归应用所有。

**条目数：一行一条，还是两条，以及正向方向物理上住在哪。** 以对为键的行派生一条条目（反向那条）；它的正向是主键槽位上的一次前缀扫描，所以一个频道的成员在表自身的键序里是连续的，枚举它们完全不花索引。代理键的行派生两条条目，正向方向是另一套键空间，因此一次 `put` 写三条条目而不是两条，同一段关系的两个方向也不再落在同一个键区间里。上面那个例子里每行的派生字节从 44 B（`[ns 2][slot 2][member_id 16][尾巴 24]`）涨到 72 B（两条 `[ns 2][slot 2][24][尾巴 8]`）。

**负载：代理键每个端点只存一份。** 以对为键的形状里，被索引的那一端还必须同时是一列（ADR-0052：索引字段来自负载），于是 `member_id` 每行存在两份，靠写入方从同一个值取两份来保证不分叉。代理键的形状里两个端点都只是负载、键是八字节的 id，什么都没重复。这是代理键在「稳定的把手」之外唯一的结构性收益，相对唯一性的损失很小。

**真正值得选它的是那个把手。** `id` 是**关系行本身**的地址：别的表可以指向某一条成员关系（`Refs` 字段装 `MembershipKey { id }`），日志可以拿它做键，改 `channel_id` 不会让它移动。以对为键时，外部引用装的是这对端点，于是换一端就是一次删加一次插，所有指向旧地址的引用都变陈旧。关系的身分就是这对端点时（「同一条成员关系，换了频道」是另一条事实），这是对的语义；关系行本身是模型其他地方要指名的一个实体时，这就是错的语义。

**怎么选。** 除非关系之外有东西需要指名它的某一行，否则以对为键（ADR-0051）；那个需求就是代理键买到的东西，代价是去重纪律外加每行一条多余的条目。想同时要唯一性和稳定的把手，并不说明该用代理键：以对为键再加一个装这对端点的 `Refs` 字段就保住了唯一性，而代理键根本承载不了它。

**第二条声明继承的两条规矩。** 槽位按位置分配，声明顺序因此是持久契约，两条排列只能追加——以后加一条可以，删掉或重排任何一条都不支持（用 `deprecated` 标记退休一条排列，ADR-0005）。变长字段的规矩在这里比单字段索引更紧：以 `String`/`VarInt` 存的一端必须是每条命名它的声明里的**末位**字段，所以一端是文本时只有把它放末位的那个排列存在，两端都是文本时一对排列都不存在。身份端点按构造就是定宽的（`u64`、`Uuid7`、`[u8; 16]`），这正是这个形状对关系表安全、却不能普遍替代以对为键的原因。

### Refs 还是关系表：怎么选，以及答案变了怎么迁

两个载体回答的是不同的归属问题——先问哪一端需要集合形状的查询：

- **「这个用户持有哪些会话？」**——单向需求。
关系是用户行的属性：`Refs` 放在字段位置，用户行是唯一真相源，会话在自己的 ns 里、从不指回来。同步式变更（一次导入推整个列表、一次表单提交新集合）天然由 put diff 承担——字段就是状态，覆写再比对本来就是机制。
- **「而且：谁关注了这个会话？」**——两个方向都成了头等集合查询。
关系已经超出任何单独一行：用户侧字段无法不做全扫就回答会话侧的问题，所以这个事实需要自己的一张表、从两端都能读——一张关系集合，用 `put`/`purge` 当显式事件写。

第二个问题后到，是**一次 schema 迁移，不是原地改造**。把 `Refs` 字段提升为关系表：(a) 声明以这对身份为键的集合，并在新方向要扫的那一列上声明索引；(b) 回填——遍历父 collection，对每行的现行 key 集合逐条 `put`（新表只看到它存在之后的写入）；(c) 同一次 layout-version 递增中把字段从文档删掉——否则字段和表是争夺同一事实的两个真相源。反向迁移（关系表退回 `Refs`）适用于某一端的查询需求消失时——反查需求是事实当初离开行的唯一理由。

### 关系表还是图边：第二个问题

两者都承载关系，也都能从两端读。它们回答不同的问题，判据是关系**知道什么**。

| | 关系表 | 图边 |
|---|---|---|
| 端点 | 两个文档类型，编译期固定 | `NodeRef`——任意集合、任意混合，运行时解析 |
| 关系的名字 | 集合本身就是名字：一种关系一张表 | 每条边带 `predicate`，走图的词表解析 |
| 身份 | 端点对——两个节点之间该表至多一行 | `(src, predicate, dst)`——元组就是那一行，重述即改写该行 |
| 载荷 | 普通字段：默认值、codec 落位、可建索引 | 动态值，没有声明式 schema |
| 反向读 | 在被扫的那一列上声明的索引 | 图的 `0x06`/`0x07` 两个面，双向物化 |
| 成本 | 一张表：一个 ns、一个声明索引 | 一张图：四个面、谓词词表、引用解码 |

所以：**关系表是一种关系的表；边是图里的一条事实。** 端点类型封闭、关系本身就是事实（成员、归属、带起始时间的关注）时用表；节点类型开放、关系的名字是数据、同一对节点之间有多条不同关系、或者这些事实需要被遍历（出/入、链、时间线）时用边。一开始封闭、后来长出谓词或平行事实的关系，是迁移到边，不是加个开关。

两者不争同一块存储：一个是集合、一个是图，落在不同的命名空间里。

## 图边：第三种关系载体

关系表覆盖的多对多绑定在**编译期端点类型**上。知识图谱打破这个绑定：一个图连接多种类型的节点，边**谓词**是运行期数据，平行边是不同的事实，边还携带属性。图边是第三种关系载体（ADR-0017）——身份就是元组 `(src, predicate, dst)`（ADR-0067）、属性、平行边、开放端点，且声明**就是**这张图。

节点就是普通 document collection。类型集在编译期封闭时，节点的"类型"是它的 collection（ns 即类型标记）；kind 在运行期才到达时，kind 是一个 collection 内部带索引的字段（k10r 案例见下）。两种形态下，节点 kind / 属性过滤都走 collection 自己的声明索引和词汇表——与任何文档 collection 布局零差异。新增的东西都在边这一侧：

```rust
use okm_core::{Graph, GraphEncode, NodeRef, NodeKinds};

/// 图的边 collection——声明**就是**这张图（ADR-0017 §4）：一个 ns、边自己的
/// 载荷（就是一份普通文档载荷：热/冷段摆放、两个方向都生成的编解码）、它**显式
/// 声明**的属性面，以及它允许的节点集合。端点不逐个声明——引用是 `[ns 2B][pkey]`，
/// 宽度从成员表自己的声明里读——但"可以有哪些集合当节点"要声明。
#[derive(GraphEncode, Clone, Default)]
#[ok_ns(100)]
#[ok_nodes(User, Org)]                         // 成员集：节点**表**，按类型列出
#[ok_index(by_since { fields(since_year) })]   // 面是声明，不自动生成
struct Employment {
    since_year: u16,
    weight: u32,
}

// 由 derive **生成**——不手写，也不需要人跟着改：
//   enum EmploymentNode { User, Org }
//   impl NodeKinds for EmploymentNode { const NS_VALUES: &'static [u16] = &[10, 11]; }
// 枚举名单数（图名 + `Node`）：一个类型名命名一个值，一个值指名一个 COLLECTION
// （成员资格 = 该 ns 在不在集合里）；"这些 collection 是这张图的成员"归
// `NodeKinds::NS_VALUES`。每个 ns 取自那张表自己的 `#[ok_ns]`——加一个成员就是在边
// 声明里多写一个类型名。

let mut g: Graph<_, Employment> = Graph::open(store)?;
let mut x = Fragment::<Employment>::new([Decl::edge(EdgeHead {
    src: NodeRef::new(&10u16.to_be_bytes(), &1u64.to_be_bytes()),
    dst: NodeRef::new(&11u16.to_be_bytes(), &9u64.to_be_bytes()),
    predicate: "employs".into(),   // 边的类型：一个头部段 + 图自己的词汇表
})]);
x.on_edge_conflict(|_stored, _declared| Employment { since_year: 2020, weight: 7 });
let report = g.incorporate(x).unwrap();   // report.edges：每条声明一个 EdgeKey

g.typed_out("employs", &user1);   // 0x08 面：谓词过滤遍历
use __OkmIndex_Employment_by_since as BySince;   // 声明生成的那条面的类型
g.by_attr_face(<BySince as KvIndex>::SLOT, &2020u16.to_be_bytes());
```

- **端点引用**是 `[ns 2B][pkey]`——ns 标明集合，pkey 是那个集合自己的键编码，**前面没有长度**。宽度是声明里的事实：`#[ok_nodes(User, Org)]` 是一组闭合的成员表，`KeyEncode` 定死每张表的键宽，于是图只靠宽度解析 `[src][pred][dst]`、按值排序、每跳零开销。同节点 = 同字节（遍历面精确前缀命中），而想当成员的表必须有定宽键——变长身份在声明处就被拒。声明同时就是校验：端点 ns 不是成员，写入期即 `Error::ForeignEndpoint`；pkey 宽度不符即 `Error::Corrupt`。derive 从这份清单生成 `XxxNode` 枚举与 `NodeKinds` 实现，每个 ns 取自那张表自己的 `#[ok_ns]`。
- **面**：`0x06` **就是**边——`[ns][0x06][src][pred][dst] -> 载荷`——一次 `incorporate` 写它 + 三张派生的空面（0x07 入边、0x08/0x09 谓词限定）+ 每条**声明**的 `#[ok_index]` 一条条目（计数族 0x4nnn），一个 batch。不写 `0x00` 行：没有边号，主表也就没有元组之外的东西可放。每张面都带着**两端**与谓词（`[src][pred][dst]`，0x08/0x09 上谓词领衔），所以「这条事实在不在这里」是元组上的一次 seek，一跳也知道自己的谓词；**没有独立的谓词索引**——0x08 的裸 `[pred]` 前缀就是它。收回时读 0x06 那一行、按载荷重新生成声明面的条目再精确删掉（不做前缀清扫）；全动态形态把开放属性写进动态段（固定面 0x01，键是同一个元组）。谓词名走**图自己的谓词词汇表**（固定面 0x04/0x05，先见者得号）——与载荷的字段名词汇表（0x02/0x03）以及任何节点字段的词汇表都分开，所以"列出这张图的谓词"就是扫一次 0x04 前缀，永不靠走索引面反推。
- **句柄不声明任何东西。** `Graph<S, E>` 绑定一个引擎实例与每实例状态（谓词词汇表缓存）；ns 来自声明、成员集来自 `E::Nodes`——与 `Collection<S, K, R>` 同形，后者也只收引擎。
- **平行边**在谓词不同时是各自独立的边：同一对端点、不同谓词是两个元组，也就是两行。同一个元组写两次是**同一条**边——重述就是重断言那一行，由 `on_edge_conflict` 决定载荷，所以「创建」与「更新」是同一个动词。于是同一种关系的重复断言是载荷里的多值（`Variant` 装数组，整体替换），而不是第二行——k10r 的 functional 裁决与计数器回写都走这条路（ADR-0010 的 owed item）。
- **过滤**：先走选择度最高的面，id 在内存收敛——默认不建复合面（`(*)-[谓词]->(:节点 kind)` = 0x08 扫描与节点 kind 面的 pkey 集合求交）。

分界线：`Refs` = 一对多；关系表 = 多对多、固定端点、关系自有属性；**图边** = 身份即元组、属性、平行边、开放端点。

### 遍历：一次 `next()` 一跳

遍历是一条惰性的有序流，不是一份算好了的邻居清单。`graph.out(node)` 与 `graph.inn(node)` 给出的是**同一个类型**——在 0x06 / 0x07 面上的 `EdgeStream`，方向只是字段——每次 `next()` 读一条条目、产出一个 `EdgeStep { far, head }`，其中 `head` 是元组 `HopHead { src, dst, predicate }`，`.key()` 拼出 `EdgeKey`。两个方向是同一个类型，这一点本身就是要点：`chain`、`zip` 和 `flat_map` 跨方向直接可用，调用方不用对形状做 match。

- **远端端点来自条目，不来自行。** 每条遍历条目都带着两端（`[src][pred][dst]`），所以一跳的去处已经在键里：整条 walk 一次主表都不读。歧义都消掉了——`out_nodes` 那种「扫面、再逐条 `get_edge`」的形状，每一跳省掉一次读。
- **一步能说出什么，取决于条目说了什么。** 两端与谓词永远都有：谓词的 `u16` 词汇号在 0x06–0x09 四张面的键里都占两名，`predicate_vocab_name` 把它翻回名字。所以一跳既不读行、也不猜谓词。
- **谓词过滤是下推，不是事后筛。** `.by("employs")` 把**同一个**流类型重开到谓词限定面上——对这个节点扫该谓词自己的条目，而不是扫节点的整张面再丢弃。在一个出度以某一种谓词为主的枢纽上，这是「读你要的边」与「读全部边、扔掉大半」的差别。从未 intern 过的谓词直接给出空流、连扫描都不开：没有边能携带它。
- **短路是免费的**，因为什么都不收集：`find`、`take`、`take_while`、`try_fold` 只读到答案为止，丢下流即停止扫描。（游标把当前条目留在顶上——位置必须先存在才能被读——所以一条流最多比它已交出的多读一条。）
- **两个方向都在自己的条目键上实现 `Seekable`**，于是 `okm-query` 里的重定位算子原样可用：两条遍历流之间的 `intersect_seek`、`difference`、`union` 就是一次对齐，向前的 seek 跳过一段而不是逐条走过。
- **环的处理属于调用方。** 流刻意不认环：两条路径是否到了「同一个」节点，取决于调用方自己的过滤（租户？版本？kind？），所以流里放访问集等于回答一个它看不见的问题。多跳就是 `flat_map`——`graph.walk(node).flat_map(|step| graph.walk(&step.far))`——需要在重访处停下的调用方自己持有那个集合，内存代价摆在明处。这里没有 `bfs`：那会是这些流之上的另一个动词，而不是另一种流。

```rust
// 一跳，惰性；谓词是一张面，不是一个 filter
for step in graph.out(&user).by("employs")? {
    println!("{:?} -> {:?}", step.key(), step.far);
}
// 两跳：没有对应的 API，就是 flat_map
let colleagues = graph.walk(&user).flat_map(|step| graph.walk(&step.far));
```

### 谓词：边的类型

关系的名字住在边的**头部**、与端点并列——`EdgeHead { src, dst, predicate }`——而它是这三段里唯一没有编译期声明的东西。这正是关系表比不上的一环：关系表的类型是它的 Rust struct（`PageTag`），写代码时就定了；边的类型是**数据**。

- **在图自己的词汇表里 intern**：名字 → `u16` id，只追加、先见者得号、永不重排。谓词面与遍历面都以这个 id 为键，所以每一次"按关系过滤"的读都是对 id 的前缀扫，而不是载荷比较。
- **两个方向、一本词表**（`名字 → id` 与 `id → 名字`）："这张图到底有哪些关系"是一次前缀扫，于是谓词集合是可枚举的元数据，而不是从边反推出来的猜测。
- **加一条关系不是一次迁移。** 没有逐谓词的声明、没有代码改动、没有一关系一个 ns：一条边 collection 同时装着 `employs`、`reports_to`、`blocked_by`。id 空间按图划分，所以谓词永远撞不上节点 kind、字段名或另一张图的谓词。
- **谓词是关系，不是属性。** 把 `is_admin` 做成谓词、指向一个 `true` 字面量节点，是典型的失效形态；那个标志是行上的一个字段。谓词回答"这两个东西怎么相关"，"这个节点是什么"该由节点自己的声明回答。
- **节点的 KIND 是字段，不是谓词词汇表。** kind 是载荷里的分类值——`kind: Vocab<u16>`，由 `by_kind` 索引（ADR-0032）——标签集归那个字段、宽度就是声明，别的一点规则都不需要。谓词 = 边在**头部**的类型；kind = 节点在**载荷**里的类型。字段名是 `kind` 而不是 `kind_id`：`Vocab<N>` 下值就是标签、id 只是编码，`_id` 后缀会声称调用方在处理数字。
- **方向是断言的一部分。** 写入断言的是 src → dst；反向关系是另一个谓词（或同一个谓词、端点互换），库从不替你推导。同一对端点上的两条边只有在谓词不同时才是两条断言——谓词在键里，元组自然把它们分开；同一个谓词落在同一对端点上就是同一条事实，再断言一次就是对载荷的写入。

**为什么一个 `Vocab` 字段替代不了它。** `Vocab<N>` 字段 intern 一个标签，面只有你在 `#[ok_index]` 里声明的那几条；它住在**载荷**里，在载荷自己的帧之后。谓词挪不进去：遍历面以它为键（`[pred][src NodeRef][dst NodeRef]`、`[pred][dst …]`），而端点是**键**里的字节、不是载荷字段，任何载荷索引都产不出这些条目；谓词还必须在行被读出之前就可寻址，因为它是身份的一部分；而且每条边恰好一个谓词，正是这一点让它能直接进键、不需要存在性检查。两者共用的是底下那套机制——同一个 intern 式标签↔id 协议（只追加、先见者得号、两个面）——所以这是一个原语的两个位置，不是两套机制：词汇表归图的**键**所有，与词汇表归载荷**字段**所有。

### 簇：一组成员，几张成员表

同一个图里还有第三种组织方式：把若干东西声明成一个整体——一次事件的全部证据、一个社区、一段子图、一条权限边界。它就是簇：一行命名一个作用域，外加每个成员各自一行、落在自己的面上。面号归 `model::layout`，这一节只说这些行是什么意思。

簇有两种成员，地位相等：**边簇**编组断言（「这些事实属于一起」），**点簇**编组实体（「这些东西属于一起」）。成员类型由**面**承载，不由标记位、也不由 `kind` 承载——所以一个簇可以装边、装节点，或者都装，而簇的身份只有一个。调用方手里是一组事实时用边簇（社区检测的产出、一次事件的证据、一个任务的断言），手里是一份名单时用点簇（权限边界、技能包、顶点划分）——名单能容纳还没有任何边的实体，事实集合不能。真的两样都有的簇，是一个簇带两个声明的半边，不是两个要互相追赶的簇。

```text
簇行          [ns][kind][簇号]              → [parent_id u64 BE][载荷]
边成员        [ns][kind][簇号][边行]        → 空（权威）
节点成员      [ns][kind][簇号][句柄]        → 空（权威）
边 → 簇       [ns][边行][kind][簇号]        → 空（派生自边成员）
节点 → 簇     [ns][句柄][kind][簇号]        → 空（派生自节点成员）
子簇索引      [ns][kind][父簇号][簇号]      → 空（派生自 parent_id）
```

成员是边，而边就是它存下来的行身份，所以边成员行携带 `[src_h 8][pred 2][dst_h 8]`——任何图里都是固定的十八字节，没有宽度表、没有长度前缀。节点成员行携带节点的八字节句柄，这正是节点类型可以任意异质的原因：成员表的键宽根本到不了这两张面上的任何一张。后三张面归 Derived，可由持有真值的行重建（子簇索引来自簇行，两张镜像各自来自自己的成员面）。

**一个簇装边或者装节点，由声明它的那个构造函数说清是哪一种。**「谁在这个簇里」只有一份答案：边组是成员边的端点，实体组是声明的句柄——两者不在一份声明里汇合；只想要其中一半的读者按面去要（边的 `edge_members`、点的 `node_members`）。成员类型住在面号里——不写进 `kind`（那是调用方的词汇——用 `kind_id(label)` intern 一次，落在 `0x0A`/`0x0B` 两张面上——okm 两个方向都不对它赋予含义），也不写成簇行里的标记位（那要付一次值布局的戳，而且空簇依然答不了：没有行可读）。

**节点成员是声明的；边簇的参与者仍然是投影出来的**（ADR-0068）。点簇装的就是它点名的那些实体——包括一条边都碰不到的实体，这正是权限边界需要的、也是投影永远表达不了的。于是节点作为某条边的端点**或者**某个点簇的成员存在，而 `delete_node` 两条都要扫：关联的边，以及经节点 → 簇面一次扫描找到的、这个节点自己的成员行。簇行的值以定长 `parent_id` 开头，`0` 表示无父，所以嵌套不额外占面；一个簇的成员、某一类的簇、一个簇的子簇各是一个干净的前缀扫描：面前缀不同，不需要任何长度判断。声明的撤回是 `remove_nodes(cluster, nodes)`——声明的行走掉、实体留下，成员边仍然点名的实体留在并集里。

写入口不新增任何声明种类：

```rust
let mut x = Fragment::<G>::new([Decl::Node(G::Nodes::User, key), Decl::Edge(head)]);
x.cluster(Cluster::edges(event, payload))                // 成员 = 这个碎片的 EDGE 声明（上面那条 employs）；
                                                         // 同碎片里的 Decl::Node 是节点行，不是成员
 // Cluster::nodes(event, payload, [alice(), bob()])      // 只装实体——同碎片里的边进不来
 // .at(id)                                               // 并入已有簇（两半同一个 id = 一行）
 .on_node_conflict::<User>(|old, _declared| User { seen: old.seen + 1 })  // 按 collection：节点行各不同
 .on_edge_conflict(|_stored, declared| Employment { weight: declared.weight + 1 })  // 每图一个边载荷类型
 .on_edge_set_conflict(|_stored, declared| {            // 簇的载荷是动态的
     let mut row = declared.clone();
     row.insert("weight", …);
     row
 });
graph.incorporate(x);                           // 端点、边、成员行、三个钩子

// 只装实体：x.cluster(Cluster::nodes(pack, payload, [alice(), bob()]))——那是点簇，这个碎片的边进不来。
// 声明之后的一切都是可选的：只有声明的碎片只写节点与边。
graph.incorporate(Fragment::new([Decl::Node(G::Nodes::User, key)]));
```

`Decl` 只有两个变体，节点种类来自 `#[ok_nodes(..)]` 生成的枚举。`None` 创建并返回 id，`Some` 并入已有簇，成员加入幂等，冲突钩子在同一次提交里运行（`on_node_conflict` 按 collection、`on_edge_conflict` 对边行、`on_edge_set_conflict` / `on_node_set_conflict` 对两种簇拼写）——簇的成员数与权重就是这样维护的，没有第二次读-改-写。每个钩子拿到**已存**载荷与**声明**载荷，回答要写入的那一行，所以「保留旧值」「直接覆盖」「取更大的 stamp」各自是一个表达式，而不是去改一个回调看不见的新值。计数两个：`edge_count` 数边、`node_count` 数声明的实体，都在每次动到那张面的写入里按面重写。两半各从哪来，是唯一的不对称，而构造函数把它说清楚：`Cluster::edges` 收这个碎片写的断言（同一次提交里的 `Decl::Edge` 才是「有一行可以当成员」），`Cluster::nodes` 收调用方点名的实体、且一个边都不碰——节点不是写入的副产品，把碎片碰到的每个节点都拉进来会是另一个答案。两样都要，是两个声明：断言一组、实体一组，由业务自己的逻辑去关联——原语不提供装两样的簇。每个动词都写明自己说的是哪种成员：`edge_members`、`node_members`、`edge_member_rows`、`edge_member_of`、`node_member_of`、`edge_count`、`node_count`、`remove_edges`、`remove_nodes`，`edge_sets_of` / `node_sets_of` 各收自己的主语。其余操作复用同一行型：`incorporate(sources, into)`（断言组）与 `incorporate_nodes(sources, into)`（实体组）——求并、成员带过去、源组删除，一种拼写一个入口，调用方混不了两类；另有 `lookup` 与 `children`。替换一个形状是第三类写入，`replace(fragment)`：一个碎片可以既删又声明，两半一起规划——删除半边的条目作为写入半边的簇计划种子，所以每个被碰到的簇只读一次、只算一次，而不是从忽略另一半的基线各算一遍。它的两个构件是 `cut(NodeSet)` 与 `repoint(from, to)`：前者是拿调用方已有的**选择**去问它的切口——每条跨过边界的边给出一个半边（点名成员端，因为那才是要重接的一端，并带上远端），再加上随选择一起死的内部边（替换同样要换上它们，所以一并给出），后者把一条断言连同 payload 搬到另一个 head——边的 head 就是身份，换一端就是另一行，用「删掉再声明」的写法会落到类型默认值。删实体的替换必须把它的每条关联边说出来（repoint 或删除），级联不许替调用方回答这个问题，漏一条就拒绝。只换实体之间的边、实体不动，是同一个动词、没有节点删除的用法；边的删除从不碰它的端点，也是同一个道理。选择有两个来源，而它们在答案里落在同一处：一个是别人写好的簇，另一个是走出来的——`subgraph(seeds, hops, predicates)` 直接答一个 `Cut`（种子是一个选择，所以可以从一组实体出发；单个实体就是 `Selection::of([node])`），因为走的时候已经碰过那些边，再 cut 一次等于把同一批面读两遍。`hops` 数的是**在选择之内**的环数，不是扫描次数，所以边界是离开这些环的那些边：多走一环并把看到的节点加进来，边界永远是空的，因为 k 跳邻域自身的边界按构造就是空的。`cut` 两种来源都收，因为两者都作为 `Selection` 到达——一个落盘的划分，或一次读算出来的成员表。算出来的选择如果要反复被问到，`materialize(selection, kind, payload)` 是把它存下来的那一步：成员变成节点组的行，答案是这个组的身份——应用不必为了留住它而手写簇声明。它是写，一次批，记录的是存在的东西：图从没见过的成员仍然没有 handle，贡献不了行。处在链条末端的选择只有一条跨边、游离的选择一条也没有：两种都是普通情形——前者有一端要接，后者没有要接的地方——okm 唯一不会替调用方决定的，是拆分时那条唯一的跨边归哪一半。

两张成员面各有一张镜像，而它们之间的不对称来自基数，不是偏好。边侧镜像之所以存在，是因为节点的度无界：没有它，第二个问题只能靠扫该 kind 的全部成员行做后缀匹配——每次收回一次还好，每次遍历一跳都这么做就不行；而边行领衔让它的条目按遍历本来就有的顺序排（两边都以 `src` 起头），于是"这些节点指向的边中，哪些是 C 的成员"是两条有序流之间的一次求交（`graph.node_sets_of(&key)` 对一个成员游标），而不是调用方先攒一个集合。`edge_member_of(kind, 簇, &key)` 就是那张面的精确键、一次点读，这正是「成员判断」可以当遍历里的 `.filter` 用的原因（`&step.key()` 就是这一步刚交出的元组）。点侧镜像用一次扫描回答实体的同一个问题，而**没有**边 → 点簇的面：一条边的端点恰好两个，所以"这条边沾到哪些点簇"是两次前缀扫——常数，而按度提问的那一侧永远不是。代价写在付出的地方：每次写每个成员多一条条目，而 `node_sets_of(&node)` 答的是那张镜像的一次扫描，与度无关。

簇是断言，所以簇行与两张成员面在 changelog 里归 Truth，子簇索引与两张镜像归 Derived 且可整体重建。删一条边时它的成员行同批删除，而收留过它的每个簇都留下，`edge_count` 计数重写成诚实值；点簇不受影响，因为一条关于某个实体的断言消失，不等于这个实体离开组。删一个节点带走它的关联边，以及经节点 → 簇面一次扫描找到的、它自己的成员行。簇是**作用域**，不是成员的别名：它在声明时创建、只在显式删除时删除（`.delete(..)`），所以空簇和单成员簇都是合法的陈述——「这个主题敏感，别问」「这里曾经有东西，现在没了」「这个作用域此刻只装着一个东西」——唯一留下的写入前提是节点那条的放宽形态：节点作为某条边的端点、或某个点簇的成员存在。

### 声明是数据时，同一批簇

动态形态——`okm_core::model::dynamic_collection` 连同它的兄弟 `dynamic_cluster`、`dynamic_graph`、`dynamic_plan`——是「没有 Rust 声明类型」的存储用的那一形态：schema 以数据形式到达（`CollectionSchema`），端点是 `NodeRef`，载荷一律是 `Dict`。它带着**相同**的簇面——簇行（值以 `[parent_id u64 BE][载荷]` 开头）、边成员面（以边存下来的行做键）、节点成员面（以句柄做键）、派生子簇索引与两张镜像——因为键由同一批函数拼出，词汇也是同一套：一个簇仍然由 `(kind, cluster_id)` 命名。变的只是这一形态一贯变的那部分：没有 `#[ok_nodes]` 成员集要校验，没有声明类型，也没有节点声明——这一形态下节点就是端点或声明的成员，此外什么都不是，一个 `NodeRef`（ns + 裸键字节）就是它的全部地址。

```rust
let mut fragment = okm_core::model::dynamic_cluster::DynFragment::new([
    Decl::edge(DynEdge { src: alice(), dst: acme(), predicate: "works_at".into(), attrs }),
    Decl::edge(DynEdge { src: bob(), dst: acme(), predicate: "works_at".into(), attrs }),
]);
fragment
    .cluster(Cluster::edges(event, payload))        // `event` 是词；进来不带号，`.at(簇号)` 并入已有簇
    .on_edge_conflict(|stored: &Dict, declared: &Dict| { … })   // 进 Dict、出 Dict：没有声明类型
    .on_edge_set_conflict(|stored: &Dict, declared: &Dict| { … })   // 实体那一半是 on_node_set_conflict
graph.incorporate(fragment)?;                       // 边 + 簇 + 钩子，一个 batch
graph.retract(fragment)?;                           // delete_node / delete_edge / delete(簇)
```

两条删除规则与静态形态形状一致：删**节点**会带走所有以它为端点的边——遍历那一行、其余三张遍历面、动态段，以及那些边的成员行——再加上它自己的节点成员，经节点 → 簇面一次扫描找到；删**边**（`.delete_edge(head)`，head 就是身份）则不动两端，即便它们此后不连任何东西，也不动任何点簇，因为一条关于某个实体的断言消失，不等于这个实体离开组。两者都不动簇行：少了成员不等于少了作用域，簇留下来、计数改小（含零）。成员加入同样幂等（同一 `(kind, 簇, 边)` 写两次是一行，`(kind, 簇, 句柄)` 写两次也是一行）；重断言一条边只改它的帧——声明携带一份 `Dict`，reduce 在它上面折叠——live id 上折叠的是**已存**的那份 map，这正是让「更新」成为带 reduce 的 `incorporate`、而不是第五个动词的东西。

读的形状也相同，所以「声明是数据」的存储答同样的问题：`edge_member_of(kind, 簇, &key)` 是边侧镜像的精确键（一次点读，因此可以当遍历上的 `.filter`），`node_member_of(kind, 簇, 节点)` 是节点成员面的精确键（一次点读，也是「一个一条边都没有的实体属于哪里」的答案），`edge_members(kind, 簇)` 扫一次边成员面、`node_members(kind, 簇)` 扫一次节点成员面，`children(kind, 父簇)` 扫一次子簇索引，`lookup(kind, 簇号)` 点读那一行，`rebuild_derived(chunk)` 用簇行重建子簇索引、两张镜像各自只用自己的成员面重建。

遍历是同一股流，两个方向共用一个类型：`out` / `inn` / `walk` 给出 `DynEdgeStream`，产出 `EdgeStep { far, head }`，远端端点从条目的键里读（一跳不读任何行）；`.by("谓词")` 下推到 `0x08`/`0x09` 前缀而不是事后过滤；`find` / `take` / `take_while` 只读到答案为止。这条流在原始条目键上实现同一个 `Seekable` 契约，所以 `okm-query` 的 `intersect_seek`、`difference`、`union` 原样可用。对「声明是数据」的存储来说，要紧的一点是**查询形状不分叉**：「这个节点的哪些边在簇 C 里」永远是两条有序流的一次对齐——一条遍历、一份成员集——与载荷是声明类型还是 `Dict` 无关。

### 什么该进图

三条建模判断压在机制之上——开放端点让"什么都塞进图"变得容易，这三条是拦住它的线：

- **一张图 = 一个信任域 + 语义相关的关系统一收——能合不拆。** 图的
边界是 ns：一图一条 Edge collection（ADR-0017），**不是**全局隐式边池（SurrealDB 的 `RELATE` 形态——每次 `RELATE` 悄悄并入全库一张图）。PGQ 的"能合不拆"判据照搬：同信任域、关系语义相关 = 一张图；只有语义域彻底分离且从不相交查询才拆两张。图内谓词是运行期数据——一条边 collection 承载多种关系类型，即 PGQ "一图多关系"的立场，而无需它的 per-pair 声明开销。
- **型与态分置：高 churn 的实例态不进图。** 任务的模板、前置条件、
引用是图节点（慢变量，值得遍历）；实例行（items、claimed_at、短生命周期、精确枚举查询）是普通 document collection。近似遍历不是精确枚举的正确载体——"搜一条记忆"不能混进"数一条状态"。应用的聚合状态需要精确列出或计数时，那是带 access method 的 collection，不是节点。
- **跨图：经 NodeRef 组合，不走图语法。** NodeRef 自带 ns，同一
document collection 可以同时参与多张图（PGQ "一张表属于多个图"的性质——这里表现为多条 Edge collection 引用同一批节点）。真正分离的域互相到达：从一张图收集 NodeRef 集合去探另一张的面，或退回普通文档读取——没有跨图 match 语法，也不需要。

#### 案例：标签森林是行 + 关系表，不是图

mudra 的标签森林正是让人想上图的形状：多根、没有单一根、一个节点同时活在多棵树里。它由两个载体构成，两个都不是 Edge collection。

```rust
#[derive(DocumentEncode, Clone, PartialEq, Eq, Debug, Default)]
#[ok_ref(TagKey)]
#[ok_ns(1)]
#[ok_index(by_parent { fields(parent_id) })]   // 树：-1 = 根节点
#[ok_index(by_name { func(tag_name) })]        // 裸名寻址
struct Tag { parent_id: i32, name: String, rank: i32, deleted: u8, /* … */ }

/// 关系表（ADR-0051）：键是这对身份，行上是关系自有的列。
#[derive(KeyEncode, Clone, Debug)]
#[ok_ns(110)]
struct PageTagKey { page_id: Uuid7, tag_id: i32 }

#[derive(DocumentEncode, Clone, Debug)]
#[ok_ref(PageTagKey)]
#[ok_ns(110)]
#[ok_index(by_tag { fields(tag_id) })]
struct PageTag { tag_id: i32 }
```

**树是自引用行。** 一个 tag 带 `parent_id: i32`，`-1` 作根哨兵——"多根"不需要虚拟 super-root；一次 `by_parent` 上的 scan 就取出某节点的子节点。反向（"谁是我的子节点"）不需要任何边行，因为它**就是**那条索引。这也是树与多对多的分界线：父指针的反向就是那条索引本身，而多对多的反向需要另一张表上的索引。

两个值得照抄的后果：键保持代理形态（`TagKey { id }`），所以兄弟次序搭不上键序——它是 `rank` payload 字段，scan 之后在内存里排；也没有 path / closure表，路径靠向上走 parent 推出来。

**成员关系是一张关系表。** page↔tag 是端点编译期定型的多对多，于是它就是一张键为这对身份的集合：`put` 一个批写下行与索引，两个方向都是一等扫描（主键前缀 + `by_tag` 索引），行上还能挂关系自己的列。

**为什么不是图边。** 这里的边没有属性、没有自己的身份、没有平行边、端点在编译期封闭——ADR-0017 里让 Edge 成为第三种载体的四个性质一个都没用上。一个都用不上的森林就是"行指针 + 关系表"；硬上第三种载体，正是上一节划线拦的"什么都是图"那种失效。

顺带一个值得写明的收益：粗粒度的成员位（"收藏"/"星标"）因此没有新地方要安放——它就是对一条既有轴某个 rank 子节点的一条边，所以不需要自己的collection。

#### 案例：k10r 的事实图——真正用得上边载体的形状

k10r（记忆服务）把从对话中抽出的内容存成事实：一条事实 = 两个节点 + 一条边。实体是一个节点 collection（ns 36），用户是另一个（ns 42），事实是一条边 collection（ns 37）——三个声明，而标签森林一个都用不上的性质，在这里全部承重。

```rust
/// 节点：一个 collection，kind 是字段。
#[derive(KeyEncode, Clone, PartialEq, Debug)]
#[ok_ns(36)]
struct EntityKey { scope: u64, node_id: u64 }

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(EntityKey)]
#[ok_ns(36)]
#[ok_index(
    by_kind { fields(kind) },             // "某 kind 的全部节点"
    by_name { fields(name) },             // 精确入口
    by_community { fields(community_id) },// 桶读
)]
struct EntityRow {
    kind: Vocab<u16>,       // 分类字段：写入时 intern 它的标签
    literal_num: i64,       // 字面量的整数投影（否则 0）
    community_id: u64,      // 写侧的分桶结果
    name: String,           // 属性，永不充当键材料
    embedding: Vector<f32>, // 不声明面：向量没有键序
}

/// 用户：封闭类型的 collection——人是被登记的，不是被发现的。
#[derive(KeyEncode, Clone, PartialEq, Debug)]
#[ok_ns(42)]
struct MemberKey { channel_id: u64, member_id: u64 }

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(MemberKey)]
#[ok_ns(42)]
struct MemberRow { display_name: String, role: u8 }  // 没有 kind 字段，没有向量

/// 图 Facts：一份声明**就是**这张图。
#[derive(GraphEncode, Clone, Default)]
#[ok_ns(37)]
#[ok_nodes(EntityRow, MemberRow)]            // 成员集：节点**表**
#[ok_index(
    by_since { fields(since) },                // 时间入口
    by_scope_weight { fields(scope, weight) }, // 渐进读取入口
)]
struct Facts { /* scope、since、confidence、weight、三个计数、两个时钟、8 槽 recent 环 */ }

// 成员集由上面那份清单**生成**：`FactsNode { EntityRow, MemberRow }`——每个节点
// collection 一个变体（成员资格 = 该 ns 在不在集合里），每个 ns 取自那张表自己的
// `#[ok_ns]`（36、42）。枚举名单数（图名 + `Node`）：一个值指名一个 collection，
// "这组 collection 是成员"归 `NodeKinds::NS_VALUES`。成员关系是编译期事实，写入与解码
// 各校验一次；引用仍是 wire 数据。人与物住在不同 collection，同在一张图里。
```

**节点 kind 是运行期数据，所以 kind 是字段，不是 collection。** 摄入侧收的是开放类型词汇表：调用方的事实元组点名的 kind 没有任何人声明过——一个术语、一个概念、一个日期。而 collection 是编译期的 `#[ok_ns]` 加一个 derive。于是所有实体住在一个 collection 里，`kind: Vocab<u16>` 就是一个普通声明字段：写入时 intern 它的标签，`by_kind` 给它建索引，读方经该字段自己的词汇表把标签解回来——没有分配代码、没有保留面、没有自己的规则，宽度是唯一的旋钮（两字节 65536 个 kind）。字段名是 `kind` 而不是 `kind_id`：用了 `Vocab<N>`，值**就是**标签、id 只是它的编码，带 `_id` 后缀等于声称调用方在跟数字打交道。判据是：类型集封闭 → 每型一个 collection；kind 集开放 → 一个 collection、kind 作带索引的 `Vocab` 字段。

**域里的人也是节点——都不是抽出来的那种。** k10r 的用户是封闭类型，于是自成一个 collection（ns 42），而他们说明了成员集的用途：这张图不是"我抽到的那些东西的集合"。用户行是管理出来的（显示名、人或 agent），从不是抽出来的，也没有 `embedding`——落点索引只从实体 collection 建，所以查询永远不会落在一个人身上。检索落在知识上；人靠遍历进入，上下文头部就是其中一次 walk。一条画像事实是 `user -[PREFERS]-> iced_americano`：head 在 ns 42，tail 在 ns 36，同一张图。成员在 wire 上给自己命名（`member-{channel}-{member}`），核心把它解析成一条引用——这个字符串从不作为节点名存储，所以改名挪不动任何事实。两个节点 collection 之所以能相遇，是因为引用自带 ns——不把身份行复制进抽取出来的 collection，不做联合节点类型，改名也只动行上那个字段、不动任何边。

**关系就是边的谓词，所以加一条关系就是加一个名字。** 摄入时元组给出关系的名字（`PREFERS`、`RUNS`、`BLOCKED_BY`），图把它 intern 成谓词 id——没有字段、没有枚举、没有声明、没有迁移。于是一条边 collection 装着这段记忆能表达的全部关系，而"这份语料用了哪些关系"是对图的谓词词汇表扫一次，不是把边过一遍。节点那一侧的孪生是 `kind`：同样是标签、同样 intern，但它是节点载荷里的 `Vocab` 字段——它给**节点**定型，谓词给**断言**定型。

**属性是边存在的理由。** 一条事实带着它自己的断言语境：`since`（调用方的时钟）、`confidence`、以及权重系统折成 `weight` 的三个计数与两个访问时钟；关系的开放 props（cause、condition、strength、逐断言的 `functional` 标记）落在边的动态段。关系表没有逐断言的载荷，这些全都没有落脚处。

**近期访问住在一个定长环里，不在计数里。** 计数回答"多少次"、两个时钟回答"多近"，都答不了"这个分布长什么样"——而衰减的账单正是这个分布决定的。行尾因此多了一个 `recent: Vector<u32>`：8 槽、从 2026-01-01 起的秒偏移、升序、`0` 表示未用、写入时右移一格，旧版本行缺这一帧时按声明的默认补满 8 槽。为什么不是 `Offset`、不是 `Bytes`、不设游标、也不做成 wrapper，见「同质列表」一节的案例。

**平行边就是事实。** 同一对节点之间的两次断言是两条真相——来源不同、时钟不同、置信度不同。谓词不同时它们就是两条边，因为谓词在键里；谓词相同时它们是**同一条**边：多值住在载荷里（`Variant` 装数组，整体替换、原子追加），而一源一值的关系由**每一次断言**自己声明（`functional` prop），因为丢掉一条事实是净损失，多一条边是可以回收的。裁决就是冲突钩子：在位者与挑战者互相判定（`since >`，或 `confidence >=`），胜者的载荷在同一批里落到**同一个元组**上——提交点上那条边从未缺席，也没有任何身份被发出去或丢掉。计数器回写走同一条路。

**属性落在事实的哪一侧，由它描述谁决定。** 描述**关系**的 props 落边；描述**实体**的 props 落节点行的动态段并且合并——同名属性取较新的值，其余存活。于是一个实体被多条事实共享的属性只有一个家。

**租户不是图的边界。** `scope`（一个用户的语料）领节点 key——`[scope 8B][node_id 8B]`——而边的 key 完全不带 scope，因为边 collection 自己造键。scope 骑在**端点**上：实体的主键带着它，遍历从某个带 scope 的节点出发，就留在同一个 scope 内。边行保留一份冗余的 `scope` 字段，唯一理由是排序面只能按它编码的东西探。用户节点是唯一**不带** scope 的端点（一个 channel 属于一个 scope，所以成员行是 store 全局的），把这种事实留在写入时的那个 scope 里的，正是边行自己那份副本。一个语义域 = 一张图；域**内部**的分区是 key 前缀加端点，永远不是第二张图——按租户分 ns 会把声明、谓词词汇表和代码路径按用户复制一遍。

**不是每一种关系都是一条边。** 一条事实可以在 props 的 `ref` 里点名另一条事实——它的 `(src, predicate, dst)` 元组——一个元组，或一列——当那条事实不够中心、不值得坐到 head 里。没有任何校验：读的人自己决定跟不跟（`fact_in_scope`，一个元组），悬空链接是读方的 404。可被取用的指针，永远不是写方强塞的子树。

**派生的东西不进图。** `embedding` 是没有声明面的 `Vector<f32>`——向量没有键序——所以搜索是 okm-vector 的 `ExactIndex`：一个从向量自己的那张表重建的派生索引，写完即失效、失效即整块重建，从不逐条维护（它的家在副表里，见「字段太大，放进副表」，所以主表的写不使它失效）。面只在有读者时才声明：边上两条，`by_since` 与 `by_scope_weight`，各自报出自己的扫描方。没有扫描方的面，是每次触碰都白付的一次写。

标签森林省下来的性质在这里全部在用：逐断言的身份、断言上的属性、作为不同事实的平行边、以及自带 ns 的端点——一个人与一个物在同一张图里。这就是"伸手去拿第三种载体"与"用错它"之间的全部差别。

## 集合成员关系：按基数选倒排索引或 bloom

没有专门的 `Set` 类型——成员关系由两条应用层路径承担，按集合基数选择：

**低基数——多值函数索引就是倒排索引。** `#[ok_index(by_tag { func(tags) })]` 把一行 fan 成每元素一条 entry（`element -> pkey`），"哪些行含 X" 是一次前缀扫，"行 R 是否含 X" 是一次点查——精确、无假阳性，且倒排面靠 put 语义自动坍缩重复（同元素 + 同 pkey = 同 entry key）。真相源留在行上（func 从行重新生成 entry 集合），纯函数契约保证 delete 正确 unfold。写成本与集合大小成线性——集合几十个元素时付得起，上千就掂量。这张面能回答什么、不能回答什么，是下面独立的一节：*倒排索引：召回从索引来，频率从行来*。

**高基数——应用层 bloom filter，存为 `Bytes` 字段。** 每 put 的 fan-out 不可接受时（10 万元素的集合每次 put 写 10 万条 entry），改写成员位图：k 个哈希置位 m 比特，每 put O(1)，以假阳性为代价。存储层看到的只是不透明字节——哈希族、m/n 比例、误报预算全是应用参数；把它们扛进 codec 是把数据质量策略放错层。两条纪律让它不越界：

- **真相源纪律**：bloom 是有损派生物——delete 无法从它 unfold 成员。它必须伴随完整的成员表示（行上的 `Vector<T>`，或集合整体存行外），绝不能单独作为成员关系的唯一记录。
- **查询语义**："可能在集合中"（必要时经完整表示验证）vs 倒排路径的"必然在集合中"。两条路径是互补，不是替代。

**为什么不是位图索引。** 诱人的第三种形态是每个值一条 entry、值里装着携带它的那些行的位图，于是求交变成机器字 AND——精确，而且不需要建立任何顺序。这里不用它，理由和索引机制里同一种形状被否掉的理由相同：一条被多行写入的 entry 就是跨行读-改-写。每次 put、每次 purge 都要重新编码一个被该值全组成员共享的值，这就破掉了「条目的键与值都是产生它的那一行的纯函数」——删除集合由行重新派生，从不来自簿记。它还需要行序号来定位比特：一个稠密 id 空间，外加一条回到键的翻译——正是本文档花一节篇幅要删掉的那种代理 id。而它唯一独有的好处「求交不需要顺序」是真的（`intersect` 要求输入有序，位图 AND 不需要），但它是三条里最轻的一条，抵不过「一条 entry 被多行重写」这件事。bloom 留下，是因为它按行走——一个不透明值，由那一行自己的写者写——付的是召回，不是写放大。

## 倒排索引：召回从索引来，频率从行来

上面「低基数」那条路径就是全文检索的原料，而条目布局决定了唯一一件容易做错的事：**召回能给你什么，不能给你什么**。

条目给出的东西——全是结构，没有一条是特性：

- token `t` 的 posting list 就是前缀 `[ns][slot][t]`，一次范围扫返回所有含 `t` 的行，按主键有序；
- 同一个 token 的两条 posting list 都按主键序走（token 固定，尾段就是主键），所以求交正是 `intersect` 的形状：懒的、单趟、不用哈希表、不用逐行回查，而且不用付排序——序本来就在；
- 条目还能完全绕开 payload 来读（`scan_entries`），这才是那次求交便宜的来源：先键、后行，行只给幸存者；
- `df(t)` 就是这段区间的长度，免费；
- 「行 R 是否含 t」是一次点查。

拿不到的是 `tf`。同一行里一个 token 出现两次，生成的是同一个 entry key——同 token、同尾巴——`put` 覆盖，第二次不可见。让条目幂等、让删除纯净的正是同一个机制；集合语义不是遗漏。

于是纪律是：**召回从索引来，频率从行来。** posting list 决定候选集；排序阶段取每个候选的行（文档长度本来就要取），在文本里数出现次数。索引回答「谁可能匹配」，行回答「有多匹配」。代价落在排序这一步、每次查询一次，永远不在写路径上。唯一需要设上界的是候选集——按 `df` 取 top-k，或有界区间扫。

硬要存 `tf` 也行，代价和本文档其它地方「一份事实一个位置」的代价一样：

- **另立一张表** `(token, pkey) -> { tf }`，与行在同一个 `Batch` 里写：`tf` 变成 O(1)，换来一份要对账的表示——删除、重建、保持一致，正是声明的索引免费替你做的那份簿记。
- **计数编进段** `[token][tf u16][主键尾]`。机制上合法（变宽字段后面跟定宽字段，段边界仍可由尾宽反推），但它废掉 `scan_exact`——探针再也不可能等于整段，因为它不知道计数；而段本身也读不出来：`scan` 只返回 `(decoded key, taken)`，把条目值丢掉。那是核心要加的新读面，不是声明的扩展。

文本侧同样止步于 token。`okm-ngram` 提供的是「库该做的事」而不是「存储该做的事」：`ngrams(text, n)`（字符 n-gram，CJK 两个字一个 gram，不是字节噪声）与 `bm25_score`。归一化是调用方的，而且不是可选项：`"are you ok"` 取 `n = 2` 得到 `"ar" "re" "e " " y" "yo" "ou" "u " " o" "ok"`——跨词边界的 gram 正是真分词器存在的理由，也是为什么按词检索该用空白分词、按 CJK 检索才该用 n-gram。条目里不存位置，所以没有短语查询；n-gram 买到的是子串召回，不是短语匹配。写成本与行的 token 数成线性：几十个不算事，上千是一个建模决定。

## 同质列表：`Vector<T>`

复数建模分类学（ADR-0015 §4）在两个关系载体与异质 `Variant::Array` 之外有第四个成员：**类型化同质列表**。`Vector<f32>` 声明浮点列表，`Vector<String>` 声明字符串列表——元素类型是 schema，长度是数据。

存储是**冷段变长 TLV 帧**（与 String 同落位）：载荷 = `[count u32 BE]` + 元素。同质性是它的价值——定宽标量元素是**裸 V**（每元素零开销；384 维 f32 嵌入向量 1.5 KB，而异质 Array 每元素约 10 字节），动态宽度元素（`String`）逐元素 **LV**。

```rust
#[derive(DocumentEncode)]
#[ok_ref(DocKey)]
pub struct Doc {
    pub id: u64,
    pub embed: Vector<f32>,        // 冷段帧，任意长度
    pub tags: Vector<String>,      // 逐元素 LV
    pub score: u32,
}
```

长度是数据不是 schema：换嵌入模型（384 -> 768 维）只是不同的帧，无需 wire 迁移。应用确实知道预期长度时（合同约定的嵌入维度），`#[ok_len(384)]` 加一个编码期检查——写入边界即承诺执行处；解码不检查（绕过解码器是读取者自己的问题——原始帧字节与未渲染的图片同样不透明）。同一合同导出给动态 reader（`FieldSchema::expect_len`），Python 侧被一致地强制。它是应用合同，绝不是格式约束。

元素是**纯值**——身份分界线（上文多对多一节）把 Vector 挡在关系载体之外：标量没有 key，对它做 key 引用是范畴错误。一对多 → `Refs`；多对多 → 关系表；表达顺序的值列表 → `Vector`；异质动态列表 → `Variant::Array`（固定面 0x01）。`to_value` 时 Vector 提升为 `Variant::Array`——动态层没有 Vector 类型，Vector 是存储层格式。多维形状是应用层解释（扁平序列按行优先），wire 上什么都不存。

消费侧（okm-vector）在其上分层构建搜索：精确连续扫描（小规模路径，也是召回的参照系）、量化码上的内存 HNSW（int8 余弦或乘积量化码），以及按分片组织的句柄——每分片一份快照存在 Extension（固定面 0x1E，子类 0x01）下，是缓存、随时可丢。图给出的是码级距离，回存量的 f32 重打分由调用方做。存储保持字节不透明：语料仍然只是那些帧字节。

#### 案例：定长访问环住在 `Vector<u32>` 里，不住在计数里

k10r 的事实行要回答一个计数回答不了的问题：这 50 次读是挤在一周里，还是摊在两年里？权重系统的衰减正是按这个分布计账的，而 `read_count` 加「上次访问」只留下两个数字。它给出的形状是一行 8 槽的定长环：

```rust
pub struct Facts {
    // …热段：三个计数 + 两个访问时钟…
    #[ok_default(::okm_core::Vector::new(vec![0u32; RECENT_SLOTS]))]
    #[ok_len(8)]
    pub recent: Vector<u32>,   // 冷段帧：最近 8 次访问，最旧在前
}
```

每槽是从 `1_767_225_600`（2026-01-01T00:00:00Z）起的**秒**偏移；升序、`0` = 未用（那个瞬间永不是一次真实访问，天然可当哨兵）；写入时整体右移一格，队尾就是上次访问。窗口只覆盖最近 8 次，更早的量仍由计数概括——这是行宽与保真之间固定价码的交换，不是遗漏。

四条否定，每一条都是更省事的错答案：

- **不用 `Offset`。** 它是标量字段的拼写（`#[ok_offset(base)]` 把 i64 存成 u32 差值），而 `Vector` 的元素只认 `f32/u32/i32/u64/i64/String`——base 只能留在消费端的常量里，okm 看到的是普通 `u32`。
- **不用 `Bytes`。** `Vector<u32>` 已经给了定宽元素裸 V 的零开销布局、`FieldType::Vector` 的列类型，以及 `#[ok_len]` / `expect_len` 这条写边界契约；用不透明字节，这三样都要在应用层重写一遍，而且动态 reader 与 arrow bridge 都读不懂它。
- **不设游标。** 每次触碰 `weight` 都会变，整行本来就要重编码，8 个槽无论怎么摆都要写一遍——右移的成本是零；游标换来的只有读时必须旋转视图、`0` 哨兵位置不再固定。
- **不做成 wrapper。** 环没有新的 wire 形态（就是 `[count][u32 × 8]`），K、起点、秒级全是应用参数——抬进 codec 等于让每个消费者继承一个它没要求的时钟语义，与 bloom filter 那条纪律同构。

加这个字段本身不需要清库：旧行缺这个冷段帧就按 `#[ok_default]` 补 8 个 0，`#[ok_len(8)]` 只约束新写的行。清不清库由这张表有没有写下来的兼容主张决定（ADR-0042），不由 codec 的宽容度决定。唯一要记住的坑在应用侧：`Default` 必须手写，派生的 `Default` 会给一个空 `Vector`，第一次编码就在写边界 panic。

它也不是「让库替我数」的候选：reduce 是跨行 GROUP-BY（累加器的单位是「组里有几行」），subscribe 只把写当事件发出去、从不改字段。「每次访问 +1」只有调用方读-改-写，单写者纪律保证它不被交错。

## 字段太大，放进副表

一列的体量可以比这一行其余部分大几个数量级——一个 blob、一份渲染好的文档、一个 embedding。留在 payload 里，它同时付两笔底层约束（读整个值、写整个值）：读这一行必付，写这一行的**任何**字段都要把它重编一遍。答案不是往行 codec 里再加一个存储位置（ADR-0036），而是一张键类型为父表键类型的副表。

```rust
#[derive(KeyEncode, Clone, PartialEq, Debug)]
pub struct PostKey { pub id: u64 }

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(PostKey)]
#[ok_ns(1)]
#[ok_name("posts")]
pub struct Post { /* 只放热列：author_id、ts、title */ }

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(PostKey)]          // 同一个键类型：key payload 逐字节相同
#[ok_ns(44)]                // 自己占一个 ns——这就是全部代价
#[ok_name("post_payloads")]
pub struct PostPayload { pub mime: String, pub body: Bytes }
```

| 要做的事 | 做法 |
|---|---|
| 读一列 | `payloads.get_row(&key)`——一次点读，行根本不解码 |
| 写一列 | `payloads.put(&key, &payload)`——一次行写，热行根本不重编 |
| 成对写且原子 | 两张 collection 各 `save_with_prev_into` 进同一个 `Batch`，再一次 `commit_batch`（ADR-0003、ADR-0031） |
| 整文档 | 两次读，按需——拆分换来的就是这个 |
| 「有没有 payload」 | 副表的这一行是否在场；不需要 `Option` 字段，也不需要哨兵 |

删除归调用方：这个模型里没有级联（关系表也是同一个形状），所以这一对由调用方一起删。写的那一对是一次提交；删的那一对也是一次提交——`purge_into` 进同一个 batch。

### 什么时候拆

两个触发器，任一成立就拆：

- **大，且被单独访问。** 下载、缩略图、只重算一批 embedding——这些读者要那一列、不要行。
- **写频率不对称。** 一行是整文档写入的（ADR-0035），所以这一行**任何**字段的写都要把大列重编一遍。当同一行里还放着一个变得更快的小字段——计数器、时钟、状态——写得勤的那一方每次替大字段付钱，此时即使每次读都想要两者，拆也是值的。判据不是「它是否被单独访问」，而是「这一行里有没有别的东西比这一列变得更快」：k10r 的节点向量（384 维 1.5 KB，512 维 2 KB）与一个使用计数同行，就是这一条的例子（k10r ADR-0019）。

不拆：每次访问都连行一起读，**并且**没有任何东西比它写得更勤——那样只是白付一次点读，payload 才是更便宜的位置。

### 怎么拆

- **键类型复用父表的键类型。** key payload 因此逐字节相同，两张表的配对由编译器钉住，只有 ns 与表名不同——副表占一个自己的 ns，这就是全部代价。
- **存在性就是副行在场。** 不用 `Option` 字段，也不用零长哨兵：「有没有」是一个状态，不是一次缺席。
- **成对写进一个批**（两张 collection 各 `save_with_prev_into`，一次 `commit_batch`），成对删——这个模型里没有级联，删除归调用方；`purge_into` 同样让删成为一次提交。
- **父行保持完整。** `R` 仍是这份文档的全部声明字段，副表是它的第二张表，不是它的补丁——所以文档拼装（一次点读、`to_value`、`merge`）与 `put` 的语义一个字都不用改。
- **副表可以有一张表的一切**：自己的声明面、reduce 分组、自己的 `#[ok_layout]` 版本、自己的引擎（任何表都可以，见*引擎是装配点的选择*），导出导入按 `(K, R)` 免费——因为它是一张普通的表，不是行 codec 里的某一个位置。

### 不是这三种形态

- **行 codec 内的 off-row 注解**（`#[ok_offrow]`，ADR-0036）：值留在同一行的键下、只是换一个面，再配一个 per-document 的 tag enum 当字段级选择子。代价是第五个存储位置穿过 `FieldDesc`、`FieldSchema`、`split_names`、四个整文档动词与 derive 的各条 walk，而且**禁止**对这一列建索引或 reduce 分组——换来的只是整文档读最多省一次 round trip。
- **塞进动态段（槽 1）**：槽 1 与行一样整段重写，隔离不了任何东西；而且那是无 schema 区，不是声明过的、有类型的列该待的地方。
- **父行持一个 `Ref<D, K>`**：那个类型说的是「子文档属于父文档」——身份、生命周期、自动解引用绑在一起，而这里要的是「同一个身份的两部分，各有各的写者」。四笔代价：`get` 自动解引用，于是每次读父行都顺带读那个大列（读放大回来了）；`Ref::own` 让父行的写同时写子文档（写耦合回来了）；`purge` 只删主键条目、面与 reduce 账本，不碰子文档，所以父行删了、副行留下成孤儿；而覆盖写时那个释放不区分 `own` 与 `ref_key`，会删掉别的父行仍在引用的子文档。

### 索引与派生

一张表的索引条目由**整行**派生、随行生灭，所以写一行的路径把新行的条目集合整个重算并写入；`merge` / `replace` 再用旧行删掉不再产生的条目，`put` 把悬挂条目留给 `purge`。这里没有「哪个字段变了、该改哪几条面」的映射，因为没有一条写路径只写一个字段——off-row 形态要的正是那个映射。

副表的索引是它自己的：只从副表派生，于是副表的写不惊动父表的索引，父表的写也不惊动副表的。没有键序、因此没有声明面的列（向量）更彻底：它的检索索引是派生状态，从它所在的那张表整块重建、写完即失效，从不逐条维护。

## 跨行预聚合

索引的每个条目都是**随行生灭**的 append-only 派生视图——purge 用同一个函数重新生成待删集合，永不悬挂。有一类需求天然落在这个纪律之外：按作者统计发文数、按小时的 rollup、精确计数器。它们是**跨行**的——func 的签名 `fn(&Row)` 只看得见一行，答案落在 entry value 的**读-改-写**上，即第四个原语（可变聚合 entry）。

okm-core 对它的立场是两层拆分：核心不内置任何聚合语义（没有内建计数器类型，不解决分布式累加协议），但机械部分由辅助设施提供，声明方式与索引同款：

```text
#[ok_reduce(AuthorStats { group(author_id) })]
```

`group(...)` 从行字段取分组段（entry = `[ns][slot][group 段]`，slot 来自 reduce 族自己的计数器，与索引计数器各走各的，ADR-0030）；`AuthorStats` 是用户类型，实现 `ReduceLogic`——`Acc`（累计器类型，实现 `ReduceCodec` 定宽 BE 编码）+ `fold(acc, &row)`（put 时）+ `unfold(acc, &row)`（delete 时）。写入路径自动读-改-写：读到当前 acc，fold/unfold，写回。读侧 `reduce_get` 取单组、`scan_reduces` 扫全部组。机制细节（账本不变量、覆盖写的 unfold 补偿、写路径时序）见 internals 的[reduce 机制](internals/reduce-mechanism.zh-CN.md)。

两条使用纪律：

- **可逆性是契约**：`unfold(fold(a,x)) = a` 必须精确成立，count/sum 可以，median/distinct 不可以——不可逆聚合去旁边的 OLAP 系统。复合 acc（count+sum 求均值）直接实现 `ReduceCodec`，okm-core 只负责存取字节。
- **单写者边界**：hook 是读-改-写，单写者引擎下安全；多写者竞态与分布式累加协议不在此模型内（见集成文档）。

零值回收刻意不做：组空了 entry 仍在（acc 回到单位元），省掉墓碑逻辑；调用方按需跳过单位元组。

## 分组是维护出来的，不是查出来的

这里没有查询计划器，也没有运行时聚合。一次查询是你选好的键区间，引擎回答字节里写着的东西；读路径上没有谁在做分组、折叠或计数。于是聚合只有两种形态——写路径维护的账本，或一次扫描之后你自己折叠（[跨行预聚合](#跨行预聚合)）——集合算子不添第三种：`intersect` 与 `difference` 把**选择**放在读路径上、作用于已经有序的流，而聚合留在写路径。

分组属于被维护的那一半。`#[ok_reduce(AuthorStats { group(author_id) })]` 把分组写进条目的地址——entry 键是 `[ns][slot][group 段]`——`put` 执行那次读-改-写：读累计器、unfold 旧行的贡献、fold 新行的、写回；`purge` 走同一条路径的 unfold 分支。所以一个组是一个坐在已知键上的答案：`reduce_get` 取它，`scan_reduces` 扫全部组，读它的代价是一次点读，而不是遍历行。账本里没有的是成员清单——KV 里不存在「哪些行贡献过这个组」的记录——所以「哪些行属于组 X」始终是一个关于行的问题，由键布局回答（把分组字段放在索引 `fields` 的第一位，一个组就是一段连续的 run），或者由一次扫描回答。让账本与主表行集合恒等的不变量——主要是覆盖写时的 unfold——见 internals 的[reduce 机制](internals/reduce-mechanism.zh-CN.md)。

`okm-query` 的 `group_by` 是同名外衣下的另一件事：它折叠一条**已经在手**的迭代器上的连续 run，分组键由闭包给出，每个 run 交一个 `(group, acc)`——而且是迭代器，所以 `.take(n)` 只走它返回的那几个 run，`.collect::<Vec<_>>()` 才是急切镜像。它折叠的是已经被读出来的行——有序输入才让它成为单趟——所以它能塑造一个你刚产出的小结果（一次求交的幸存者、刚取回的一页），但它回答不了「哪些行属于组 X」，因为在那些行被读出来之前，它根本没有输入。它是已经付过费的那次读的尾段，不是维护视图的替代品。

## 读一个 reduce

写路径维护账本，读侧是两个函数，两者都收**类型 marker**、不收 slot 号——derive 为每条`#[ok_reduce]` 声明按声明序生成一个 marker，它带着该 reduce 的 slot、分组字段与分组编码器。marker 名为 `__OkmReduce_<Row>_<n>`：它所属的行类型，加上该声明的序位。

```text
reduce_get::<Store, __OkmReduce_Post_0>(store, ns_prefix, &key, &row) -> Result<Option<Acc>>
scan_reduces::<Store, __OkmReduce_Post_0>(store, ns_prefix)           -> Result<Vec<(group 段, Acc)>>
```

- **entry 键是 `[ns][slot][group 段]`**——group 就是身份，没有 key 尾段。末尾那两个参数
（`&key`、`&row`）只干一件事：编码 group 段的字节（分组字段名按声明序、各自从自己的来源编码——双源规则）。只是要读的时候，传一个带着这些分组字段的值即可。
- **`None` 是一个真实答案**：该组从未被创建。零状态不做垃圾回收——被清空的组把 entry
留在累计器的恒等值上——所以「不存在」与「空」怎么区分是调用方的策略，不是核心的。
- **slot 按族分配、只追加**：reduce 的 slot 来自 reduce 族（`0x5nnn`），与索引的计数器
无关、永不复用——所以一条声明的 slot 在这张表的生命周期内是稳定的，同一张表上的两个reduce 靠它区分。
- **`scan_reduces` 返回 group 段，不解成 key**（ADR-0024）：字段宽度在调用方手上，它能自己解；
读侧助手刻意不返还类型化 key。

## 两种读-改-写：reduce 与 upsert_with

reduce 之外，写路径还有命令式的一半——`Collection::upsert_with(key, f)`：读旧行、闭包算新值、走正常 put。两种 RMW 同一底层形态（read → compute → write），分工按「逻辑谁知道」切：

- **reduce（声明式）**：`#[ok_reduce(Logic { group(f) })]` 在编译期定死——哪些行进哪个组、fold/unfold 怎么算，都是类型声明的一部分，框架驱动。适合与行结构同步演化的聚合（计数、求和）。
- **upsert_with（命令式）**：`f(Option<R>) -> R` 在运行时收到旧行，任意逻辑。适合调用方才知道的更新（余额加减、条件修补）。`None` = key 不存在（插入路径）。

两者共用同一条写路径（put），所以索引维护、reduce 折叠、事件发射全部照常触发，无特例。也共用同一个正确性边界：**单写者**。OKM 是进程内库、每个集合一个持有者，动词取 `&self`，所以这条边界由类型承担：epoch 计数器是一次写唯一触碰的可变状态，它是 `Cell`，于是集合是 `!Sync`，第二个持有者在 get→f→put 进行中无从插手。无需 CAS，这也是 reduce 恰好一次的同一性质。多写者未来（乐观 CAS）是不同机制，不在此模型内。覆盖写的 unfold 补偿由 put 内部完成，upsert_with 不另平账（见 internals 的 reduce 机制）。

## 写路径事件：reduce、subscribe 与变更日志

一次提交之后，消费者可能来自三个方向。怎么选不是看"谁先跑"，而是看**消费者的代码写在哪**。

| | `reduce` | `subscribe` | 变更日志 |
|---|---|---|---|
| 消费者的代码 | 写路径内，`fold` 就是写的一部分 | 同进程，注册在一处 | 另一个进程，一个读循环 |
| 收到什么 | 每行一条事件，类型化的文档 | `op`、`epoch`、key、解码后的文档 | 盘上的字节：`op`、key、value |
| 为什么存在 | 跨行聚合 | 解耦——反应只写一次 | 重放、迁移、换一种格式 |
| 丢一条的代价 | 账本错（数据损坏） | 重同步一次 | 一次对账扫描 |
| 写的代价 | 写内一次读改写 | 一次 atomic load，没有 sink 时为零 | 一次 memcpy，加上文件与保留期 |

前两个是机制（ADR-0008）；变更日志是一个目录的文件加一套读法，不是第三个机制（ADR-0045 §10）。应用自己在 `put` 之后写的那一行是第四种做法，不需要任何声明面，放在本节末尾。

**`reduce`**（`#[ok_reduce]`）跑在写路径内部：`fold` 就是这次写自己的记账，所以累加器回答的是"按组累计出来是什么"。它的可逆契约（`unfold(fold(a,x)) = a`）只在恰好一次的前提下成立，这也是 reduce 永远不消费订阅的原因。

**`subscribe`**（`#[ok_subscribe]`）的价值在解耦，不在投递。没有这个接口，「数据变了之后执行某个操作」就得写在每个改数据的地方——改几处抄几份，漏一处就静默失效；或者让这段反应变成一个读变更日志的循环：打开段文件、按段头里的声明解码、维护水位，然后才能反应。声明点名话题，消费者注册一个 sink，反应只写一次；写数据的那段代码不知道谁在听。这就是观察者模式，名字也是这么来的：机制从 channel 改名 subscription，因为它是一个可以注册的接口，不是一条传输。投递语义和延迟与日志确实不同（best-effort 对 at-most-once、微秒对毫秒），但那一般不是重点：正常使用感知不到，丢了也能重来。

```rust
// 声明：bare——该行类型的写事件进入订阅；
// 事件 enum（variant = 行类型名，默认 `RowEvent`）由 build.rs 收集生成
#[derive(DocumentEncode, Clone, Debug)]
#[ok_ref(AccountKey)]
#[ok_subscribe]                        // Account 现在会发出 Put/Delete 事件
#[ok_ns(21)]
pub struct Account {
    pub balance: u64,
}

// 消费：装配期一次性注册 sink
// （tokio mpsc、crossbeam、no-op 均可——传输不是模型的事）
okm_subscribe::SINK_ROWEVENT.register(move |ev: okm_subscribe::RowEvent| {
    let okm_subscribe::RowEvent::Account(e) = ev else { return false };
    index_sync(e.op, &e.key, &e.document);   // 例如搜索索引同步：
    e.epoch == last_epoch(e.key)             //   会丢、可重同步
});
```

消费者收到的是：`op`（Put/Delete）、该行的 `epoch`（发出集合的单调写计数器——精确的同表顺序边界）、key、完整行快照。`register` 无返回值，投递是尽力而为：队列满会丢、没有 sink 会丢、写路径毫无察觉。这就是契约——容忍不了丢事件的消费者属于写内（reduce），不在这里。

哪些写会发：`put`、`upsert_with`、`merge`、`replace` 发出它们留下的那一行（`Put`）；`purge`，或者一个不含声明字段的 `replace`，发出它们拿走的那一行（`Delete`）。构造上静默的：只动动态段的 `merge` / `replace`（没有行可以交给事件），以及一切批量写（`save_with_prev_into` / `commit_batch`）——批量写的事件由调用方自己负责（ADR-0031 §5），它面向的持久面是变更日志（ADR-0047）。

事件流还有两条与消费者无关的性质：事件带单调递增的**写批次 epoch**（同表事件因此带精确的批次边界，组合子可以恰好折叠到边界为止，glitch-free 而不是靠去抖）；它只在进程内有意义——不持久化、重启归零、不提供跨表顺序（独立 put 之间不存在原子性的"两者都已更新"时刻，多表 fan-in 结构上就是最终一致）。

**变更日志**（ADR-0045）是相反的形状：一个目录下的文件，提交返回 `Ok` 之后才追加，由另一个进程读——湖用 `okm-drain`，迁移用重放工具。它没有注册点：那边的消费者自己养一个读循环，拿到的是字节（`op`、key、value），按每个段头自带的声明解码。消费者在另一个进程、或者这份记录要跨重启重放时，选它；批量写的事件也只能在这里看到，因为批量在进程内不发（ADR-0047）。

**第四种做法**是应用自己在写返回之后写的那几行——没有机制、没有声明面。它跑在调用方的写序列里，至多一次、无事务边界、无 undo：「已经通知过」「已经写了另一张表」撤不回来，失败既不回滚写入也不赢得重试。任何必须恰好一次的东西都不要挂在它上面。

```rust
// 调用方自己的 put 封装：行写入保持恰好一次，通知顺带发出、尽力而为、绝不重试
fn save_config(store: &mut impl VirtualStorage, cfg: &Config) -> Result<()> {
    let t = Collection::open(store.shared_handle())?;
    t.put(&cfg.key(), cfg)?;                       // 写：恰好一次
    let _ = METRICS_GAUGE.set(cfg.name(), cfg.ttl_secs()); // 旁路副作用：至多一次
    let _ = notifier.send(cfg.name());             // 旁路副作用：发后即忘
    Ok(())
}
```

它与 subscriber 的分界：前者跑在**调用方的写序列内**（耗时算在写上，panic 会传出来），后者跑在**写返回之后**。要在任何负载下都观察到每一次写，它得是带持久供给的 sink 消费者，而不是 `put` 旁边顺手的那几行。

**怎么选**就两个问题：消费者跟写者同进程吗，它需要解码后的文档吗？两个都是——subscribe；否则——变更日志。如果反应必须精确，两个都不对：它属于写内（reduce）。

两条使用纪律，都关于 subscribe：

- **正确性永不放上 subscribe。** 队列满会丢、没有 sink 会静默丢；必须恰好一次发生的事（如 reduce）属于写内。subscribe 的位置是容忍丢失、事后能对账的消费者。
- **纯度约束同样适用于事件载荷**：行快照按原样随事件走；消费时再派生额外上下文，等于重读一个事件已不再保证描述的存储。

传输是组装点决策（`SinkCell::register` 接受任意 sink——tokio mpsc、crossbeam 队列、no-op）；core 保持同步、不认识任何 executor。对 receiver 的组合子（map/filter/merge、折叠到 epoch 边界）属于 stream 层的职责，不属于模型层。

## 读路径：键、声明的面，或者一个点

查询只走三道门之一，走哪一道是建模决策，不是优化器的决策：`get`（单键点查）、`scan_keys(probe)`（主键前缀）、`scan::<I>`（具名的访问方法）。SQL 只给你一道门——查询——再由优化器在下面挑访问路径；这里访问路径**就是**声明：前缀读需要的顺序已经是存储顺序，所以长在键里的分组读起来不花额外代价，不长在键里的分组就必须声明成一个面。

这就是"访问方法强制"的准确含义：它对**不在键里**的维度强制。谓词落在一个前导键段上时，`scan_keys(&DeviceKey::prefix().org(7).finish())` 就是答案——一次前缀扫描、零声明，而且探针按声明序命名字段，插入一个字段会在调用点编译失败，而不是悄悄改绑到别的字节。其余维度必须声明 `#[ok_index]`，因为没有通用全表扫描的查询面：任何门都答不了的谓词，说明缺一条声明，而不是该补 `.filter()`。

索引侧与主键侧完全对称（ADR-0049）：`ByOrg::prefix().org_id(7).finish()` 按该访问方法声明的 `fields(...)` 顺序构造 `IndexProbe<ByOrg>`，任意深度 `finish()` 都是合法探针——深度就是前缀深度。索引的标记类型钉住这串字节属于哪条访问方法，所以一个 `org` 探针花不到 `by_label` 上。裸编码字节仍然收（`ProbeBytes`），留给"探针由数据拼出、而非由声明拼出"的场合。

### 这个模型放弃了什么

前缀读不如 SQL 谓词抽象，也不如它灵活。这一节的存在，是为了让读者不必在一次数据迁移里才发现这件事。

SQL 的抽象是：谓词只命名结果，路径由优化器去找。很多引擎并不兑现这份承诺，而且毁约的方式最没用——不报错，而是把物理布局变成查询的一部分。凡索引与键顺序相关之处（MySQL 的复合索引是典型），左前缀规则意味着 `INDEX(a, b, c)` 能不能服务 `WHERE b = 1`，取决于建表时选的字段顺序。开发者最终在声明式语言里维护一张 B+ 树的形状图，字段顺序由查询可用性而非语义决定。这是抽象泄漏，不是抽象，代价既在灵活性上，也在直觉上。

本模型走另一条分岔：没有优化器，所以没有会被打破的承诺。键的布局就是读路径，前缀探针就是 WHERE，代价是精确的——声明答不了的谓词不是"没被优化"，而是不存在；新增一个维度意味着改声明、重建面、迁移数据；访问模式在建模期定下来，而不是每条查询各定一次。

换来的是同一笔账的另一半：读路径可预测（没有优化器，也没有过期统计信息的意外）；代价可推理而非靠猜（前缀命中即区间命中，一次扫描的成本是区间大小乘以单条成本）；语义诚实（不会有一条查询读起来像过滤、跑起来像全表扫描）。

剩下的裸门 `scan_documents_raw` 是 snapshot 导出器与 Arrow bridge 的维护面，不是应用查询路径。

枚举有两种模式，因为文档是**两个槽**（ADR-0035）：`scan_keys` 枚举**行**（一次前缀扫——只有段的文档不在这里），`scan_document_keys` 枚举**文档**（行槽与段槽在内存里归并，一次不带声明名的 `put` 也因此在列）。物化不归任何一种模式管——key 变成文档是调用方点读一次再加自己的拼装；而归并不能做成适配器，适配器无法吐出一个从未被扫到的东西。

两个门都收前缀探针，全表扫描就是**空探针**——不再有单独的全表门（ADR-0049）。合成主键的前导段本身就是读路径，不只是地址：`scan_keys(&DeviceKey::prefix().org(7).user(11).finish())` 用一次前缀扫描回答"这个用户的全部设备"，不需要声明任何访问方法。探针有类型、有顺序——derive 按深度各发射一个 builder 方法，字段只能按声明序给出；在两者之间插入字段会让调用点编译失败，而不是悄悄改成约束另一段字节。任意深度调 `finish()` 都是合法探针，`PrefixProbe::empty()` 不约束任何字段。`scan_keys` 是惰性的——`.take(n)` 是 LIMIT，只为真正执行的读取付费；`.skip(m).take(n)` 是翻页；`.rev()` 对同一窗口反向走——而 `scan_document_keys` 保持急切，因为两槽归并需要两侧同时在手。索引侧的对偶是 `scan_prefix_iter::<I>(encoded)`，即 `scan` 的流式形态，条目与回表完全相同。

这道门只回答一种形状：按 key **前缀**读。不是主键前导段的维度不会因此可查——那是 key 布局问题（把维度挪到前面）或访问方法问题；如果一个段必须留在 key 里、又要按另一种形状读，那就是镜像 workaround，它的退休条件是 `#[ok_index]` 能命名 key 段。

## join 是集合代数：`merge`、`intersect`、`difference`

这里没有 join 算子，也没有 join 计划器。索引按 key 顺序回答一组键；join 是两次朴素读的组合——把索引给出的两条键流求交，再为每个存活的键回表取一行。求交那一步是一个 trait，而不是存储 API 新长出的动词：`okm-query` 的 `OrderedSets` 把 `merge`、`intersect`、`difference` 挂到任何产出键的东西上（`Vec`、数组、scan 迭代器），每一个都是对「已按 join 键有序」的流的适配器。

`merge` 是通用对齐：按 key 并行推进两条流，每个不同的键回答一个元组——`(Some, None)`、`(Some, Some)`、`(None, Some)`，按 key 顺序，永远不会出现 `(None, None)`，因为对齐只报告存在的键。这一趟就是 full outer join：两侧的三种答案，外加「各自有、对方没有」，不需要第二个算子。`intersect` 与 `difference` 是这条流的两个具名过滤器——它们被命名，是因为这两个问题比「三种情况都要」被问得多得多。

两者都是集合语义，不是多重集语义：任何一侧重复的键只回答一次，每侧给一个代表，多重性留给读行那一步。惰性、不分配、键不需要 `Clone`，`take(1)` 只消费一个答案所需的量。

链式调用就是组合，任意多边都成立，因为 item 始终是键：`a.intersect(b)`、`a.intersect(b).intersect(c)`、`a.intersect(b).difference(c)`。方向住在接收者里——`a.difference(b)` 就是 `a \ b`，与 `a − (a ∩ b)` 是同一个集合，但不必先把交集算出来。

**outer join 是组合，不是算子。** 只左 = `a.difference(b)`，只右 = `b.difference(a)`，两边同时在 = `merge`——或者两个差集并列，那是同一个答案的划分。N 边就先交一次、再逐边减。

**m×n 属于之后那一步。** 集合代数只在键层工作，所以重复的键只回答一次；展开发生在为存活键取行的时候，那里对某个键的条目循环，真的是 m 行对 n 行。旁边没有「展开成对」的算子，这是刻意的：`intersect` 回答键集合，每个存活键一次回表就够，除非几乎每个键都共享，否则比两侧都物化更划算。一趟走完的替代形态是 `merge`——每个不同的键一个元组，相遇的键就是 `(Some, Some)`——调用方在自己的循环里把它展开成对，回表也发生在那里。专门的 join 算子会是同一件事的第二套语义，而且它正是两条各长 k 的 run 背上 k² 次拷贝的那种形状。

**有序输入是契约，不是运行时检查。** 要验证它，就得把一条流读到尽头再拿来回答——恰恰是这些适配器存在的意义所要避开的那次物化。所以无序输入不会报错：它静默漏键。该免费的地方契约是免费的：索引扫描的顺序就是条目元组 `(fields…, key)`，投影到前导字段仍然有序，按第一个声明字段 join 不需要任何排序。join 维度不是前导字段时，显式排序，让排序留在调用方可见。

```rust
// a、b、c：已按 join 字段有序的键流——投影到该字段的索引扫描，
// 或者任何同键类型的 Vec/数组。
let shared: Vec<u32> = a.clone().intersect(b.clone()).collect();       // a ∩ b
let only_left: Vec<u32> = a.difference(b.clone()).collect();           // a \ b
let both_but_not_c: Vec<u32> = a.intersect(b).difference(c).collect(); // (a ∩ b) \ c
```

正因为 join 就是这两步、别无他物，它的结果是普通代码——一个还能继续折叠的 vector、它的一个前缀、一个在任何 payload 被读之前就数完的键集——而不是一种受限的 join 形式，也不是一条背后藏着计划器的查询字符串。唯一的限制是键布局，而键布局在声明期就已定下。配方形态（扫描写全、回表循环写开）见[查询指南](query-recipes.zh-CN.md)「JOIN 配方：求交键，再回表」。

### 两步语义：为什么这里没有 join

join 是**两个正交操作的复合原语**：匹配（哪些元组相关——集合层面，键集的交/差）与组合（把相关元组的字段拼成宽行——值层面，物化）。在磁盘时代这个捆绑是划算的：一次顺序扫描同时完成匹配和拼接，省一次 I/O。代价落在语义模型上——join 既是过滤器又是构造器，规划器得在两种身份之间换挡，谓词下推、半连接改写，做的都是拆解这个捆绑。

okm 把它显式拆开：**第一步是纯集合代数**（键集的交/差/并——merge 是 O(n+m)，gallop 求交每次追赶 O(log gap)——只碰索引条目，不取值），**第二步是纯按主键批量回表**（没有匹配逻辑）。这正是列存数据库的 late materialization 思路（C-Store / Vertica 验证过的价值）：选择率高时省掉大量无用回表，选择率低时第二步只读很少的行。

簇的每一种运算都落在第一步，回表永远是同一个原语：

```
取簇成员            {边元组}                → 回表
两簇求交            H₁.edges ∩ H₂.edges       → 回表
子簇闭包            键集合的并（沿 parent 展开）  → 回表
补集 / 残差         全边集 ∖ H.edges          → 回表
归属反查            0x0F 答出的键集合          → 回表
算法子图约化        参与集 → 键集合            → 回表
```

  关键观察：**簇的一切运算都发生在键集合这一层**，回表永远是一次批量取行。对比之下——关系库要用递归 CTE 加 join，每一层都物化成宽行，集合语义被 join 语义吞没；图数据库把集合操作当成遍历来模拟，等价的操作要沿边一跳一跳走。中间节点表示（“沿边跳”）永远走不了键集合这条快车道，所以簇不只是“适配”这套语义，它是唯一能让两步都跑到极限的表示法。

**键集合是中间表示，把它显式化还额外产生杠杆**：第一步的产出可以被命名、检索、组合：

```rust
let keys: KeySet = h1.edges() & h2.edges();   // 交集，只碰索引
let keys = keys | children_keys(h3);           // 再并入子簇闭包
let edges: Vec<Edge> = db.fetch(keys)?;        // 唯一一次回表
```

  传统系统里这个中间物住在优化器内部、用户碰不到；在这里它就是 API。簇的运算越复杂（层级 + 重叠 + 集合代数混合），这个杠杆越高——优化器要做的事，调用方直接做，而且可组合。

## 键的命名：朴素前缀 + 访问方法组合

键的命名就是三段：`[ns][pkey...][order]`。排序字段放 key 尾（u64 大端时间戳 = 时间序的字节序，天然时间线）：同一 pkey 下的条目物理相邻且按序排列，前缀扫描直接就是时间线/区间读——恢复会话、提取最近 N 条，都是一次 `scan`。主排序字段进 key 是物理决策；其余排序维度不进 key，放行 payload、经 `#[ok_index]` 暴露。

不建议花哨的前缀方案（路径式、语义分段式前缀）——前缀越长越难管理，每个前缀都是一条要维护的编码约定。宁可多声明访问方法：每个 `#[ok_index]` 是一条独立的、可组合、可扩展的读取路径；声明即注册，退休一条面是把它标成 `deprecated`（它的 slot 保持预留），不是删掉那一行。

**查询结果是复数的时候，才需要考虑排序键。** 排序键（`[order]` 段）的价值是把"一组相关条目"聚成物理相邻且有序的一段，一次前缀扫描整组取回；单条结果（点查）用 `get`，key 里攒排序段没有意义。

复合键里的排序段也要具体分析。先看排序键的物理性质：**time 这类排序键选择性极高，没有分组能力**——排序键取值几乎每条不同，落到它后面的字段已经"每条一组"，组内排序无从谈起。所以高选择性排序键之后再往 key 里加字段没有意义，它永远只能贡献扫描成本，贡献不了读取路径。

反模式：`[session_id][user_id][time]`（会话消息）。

- user_id 排在 time 前面，条目按"先按用户分组、组内再按时间"排列——一般不存在"在一个会话内按用户分组"的查询，user_id 这一段挤不出任何读取路径。
- 代价是确定的：即便取全部消息（最普通的会话恢复），返回顺序也不是时间序，读侧还要重新排序；提取最近 N 条更是要扫全组再排。
- 真有零星的按用户过滤需求，直接全扫过滤即可，不值得为它改键布局。

正确形态是 `[ns][session_id][time]`：pkey 后只带一个排序键，恢复会话、翻页、区间读，一次前缀扫描直达。

一般化：**`[pkey][排序字段][剩余标识]` 尾缀剩余标识也是反模式。** 把"还要按 X 查/分组"的维度塞进 key 尾，本质上是在 key 里手工维护一条访问方法。手工维护的键前缀在特定场景确实能换来更高性能，但：

- **依赖特定场景**：键布局刻死一种读取路径。业务复杂度上去之后，大部分的表都会需要多种访问方法，只针对其中一种优化意义不大。
- **依赖业务逻辑本身**：优化是否成立，取决于业务恰好支持这种读取模式，不是建模技巧能决定的。
- **成本收益不成比例**：开发成本高，性能收益也不大（量化分析见下节「设计约束对性能的影响」）。
- **后缀无处解码**：key 尾的自定义段需要配套的解码方法，这是 OKM 明确不支持的——`KeyEncode` 派生只解声明过的 key 全长（`KEY_LEN` 编译期锁死），`PrefixKey` 只解截断的身份前缀（前缀之外按契约是垃圾字节）。自己手写偏移算术去解后缀，复杂且易错，恰恰丢掉了 OKM 的意义：编译期布局锁定的零成本编解码。

这些维度一律划到访问方法/二级索引：`#[ok_index]` 声明即注册，可组合、可扩展、随业务增长追加，无需改动主键布局。

## 开放词汇：名字 → 代理 id

键段是定宽字节身份——`KeyEncode` 在编译期拒绝 `String`。一个从 schema 之外到来的名字（用户 id、租户标识、实体种类、路由值）没有定宽，基数是数据规模：既不能声明成 key 字段，也不可能为每个值准备一个编译期常量。三件套把它变成键：

```text
行      [ns][id u32]                     → name + payload
索引    by_name { fields(name) }         → name → id（字符串只住在这里）
reduce  HighWater(id) { group(global) }  → id 发号（点读水位、+1）
```

- **行以代理 id 为主键、名字作 payload 字段**。名字是唯一变长的部分，永不进 key。
- **`by_name` 索引是查名字的方向**（`name → id`）。索引文本段没有长度前缀也没有分隔符（ADR-0005），所以裸前缀扫描会命中更长的名字（"add" 命中 "add_to_cart"）——前缀语义如此，不是假命中。等值入口用 `scan_exact::<I>`：探针吃尽字段段即精确命中，不必回表核验；探针被主键尾段字节满足的那一族（见「索引机制」）由扫描侧按长度判掉。
- **`HighWater(id)` reduce 发号**：读水位、+1、写回。水位永不下降（unfold 是 no-op），所以撤回行不会让下一个 id 变小——账本唯一一处故意不等于行集合的地方，也正是这个 preset 能当发号器的原因。

两条纪律：

- **id 只增不复用**。复用代理 id = 把旧行读成新实体——与命名空间同一条规则。
- **发号器是单写者**。水位的读-改-写与本文档其他读-改-写受同一条单写者边界保护。

反向（`id → name`）是主表的一次 `get`——这正是词汇表胜过哈希的地方：把一个名字哈希进定宽段会碰撞（碰撞 = 静默寻址到别的实体的行），而且哈希不可反查，运维无法用人话列出这份词汇表。

封闭 vs 开放：**封闭**词汇——系统自己声明的那些种类——配真实 ns（`#[ok_ns]`）；**开放**词汇——作为数据到来的名字——配代理 id + 文本索引。okm 自己的命名空间词汇表与字段名词汇表都是这个形态。

## 两种尾段：索引尾可解，主键尾不可解

"key 尾部携带数据"有两种形态，可解性完全不同，容易混淆：

```text
索引条目  [ns 2B][slot][fields 段][主键前缀]   ← 尾段永远可解
主表条目  [ns][pkey...][自定义尾段?]       ← 自定义尾段无处解码
```

**索引尾段可解**：索引条目 key 的尾段就是主键编码——`#[ok_ref]` 声明过的结构体，`KeyEncode` 派生知道它的精确布局，从条目 key 末尾切出来即解回主键（`PrefixKey`，ADR-0005 的契约："the tail is always decodable from the last bytes of the entry key"）。`fields(...)` 段同理：payload 字段按声明序编码，编解码全是 derive 生成的编译期锁定代码。

**主键自定义尾段不可解**：主键 key 的布局由用户声明的 key 结构体决定，`decode` 只解声明的全长。key 尾塞一个结构体里不存在的"剩余标识"，任何生成代码都不知道它的偏移和宽度——`PrefixKey` 的契约还明确截断前缀之外是垃圾字节。

根源一句话：**尾段可解的前提是布局进了声明系统**。索引尾段（主键编码、`fields` 段）在声明系统内，所以可解；主键尾的"剩余标识"在声明系统外，所以无处解码——也不要塞，需求归 `fields(...)`。

术语约定：**"访问方法"（access method）是建模层的词**，指一条已声明的读取路径——建模指南用它；**"二级索引"（secondary index）是机制层的词**，指 `#[ok_index]` 生成的索引条目布局——ADR 与 README 用它。`#[ok_index]` 是两者的挂载点。本文档面向建模，正文一律用"访问方法"，提及机制布局时才落到"二级索引"。

## 设计约束对性能的影响

上述约束不是免费的，但代价有界，且换来的结构收益大于成本：

**key 里直接取 vs 访问方法取。** 剩余标识烧进 key，扫描时随条目免费带回（key 尾字节直接在手）；走访问方法，这个维度要经一次间接操作取回——`scan` 回表每条多一次主表点读加一次 `decode_payload` 解析，而覆盖读（`scan::<I>(&probe).parts::<(parts::Key, parts::Include)>()`）免点读，代价改解条目 value 里的 includes 段（一个 `Covered` 结构体）。单条仍然多付一次解析。

**单次成本不高，摊销了。** 那一次间接是常规 LSM 点查/一次 TLV 解析，不在热路径的量级上；换来的是键布局不用为每个"还要按 X 查"的维度变形，业务增长时加 `#[ok_index]` 而不是重新设计 key。

**批量场景反而更优（前提：leading 字段被等值前缀固定）。** 回表是每个命中一次点读；帮上忙的是这些命中**按主键序到达**。条目按 `[索引字段][主键前缀]` 聚簇，等值组内尾段就是主键字节本身，于是这一组的命中在主表上单调前进、而不是散开——读落在递增的块序上，这就是批量回表远低于逐条随机读的原因。这句话要读窄，这里最容易说过头：**索引扫描先按索引字段排，只有在一个固定的字段元组内部才按主键排。** 跨 leading 字段给区间就破掉（命中改按被区间的维度排，每个命中都是独立点读，局部性 ≈ 区间内不同 leading 值的个数）；探针只钉住部分 leading 字段，则是每组各有一份这样的序；`func` 索引把一行的主键在多个值下重复；`key(...)` 截断让尾段并列。这些都不会让结果**错**——前提是调用方自己排了序：键流算子收下一次它不检查的有序契约，所以喂给 `intersect` 一条没有按 join 键排序的流会静默少键——这是这里唯一会悄悄错掉的形状，所以配方要求在 join 列不是索引首位时显式排序。这些形状破坏的是这条局部性论证，排序在那里躲不开。需要区间读的维度请进主键 `[order]` 段（区间读就是主表自身顺序扫），或走 `scan_range` 提前停、只对幸存者回表。key 布局手工优化在批量场景并没有额外牌可打。

结论：访问方法的间接成本是一次可摊销的解析加一次可归并的有序读，用可控、有界的运行时开销，换掉键布局的不可控复杂度——这笔交换在业务复杂度上去之后只赚不赔。

## 覆盖索引克制

`includes(...)` 把 payload 字段复制进索引条目，于是覆盖读（`scan::<I>(&probe).parts::<(parts::Key, parts::Include)>()`）免回表，并直接返回解码后的覆盖字段（`I::Covered`，每个带 includes 的声明生成一个结构体）。这对高扇出读路径是真实收益——但每次 put/delete 都要付永久的写成本。

纪律：

- **默认只用 `fields`。** 先用排序字段建模。
- 测得回表路径是热点之后才加 `includes`。它是对已证实热点的读路径优化，不是建模时的默认动作。

## 主键复合的边界

主键可以复合（见四层建模法：`[ns][pkey...][order]`），但复合的成分必须是身份结构的一部分，而身份结构由业务回答，不由建模技巧决定。

典型是 SaaS 多租户：tenant → org → user 三级。tenant_id 和 org_id 绑定（org 属于唯一 tenant），user_id 则不与 org 绑定——用户可以跳槽，换 org 而身份不变。落到具体布局（方括号 = key 段，花括号 = row 字段；同一字段既在 key 又在 row 时两处都写）：

```text
组织（含层级，parent_id 表达树）
  [ns:org][tenant_id][org_id]{name}{parent_id}

用户
  [ns:user][user_id]{name}...{org_id}
```

- 组织主键是 `[tenant_id][org_id]` 复合：tenant_id 画数据归属的物理边界，org_id 是 tenant 内的身份，两者都是身份结构。
- 树形结构不跨 tenant：parent_id 引用的父组织与子组织同属一个 tenant，因此组织表内的 `{parent_id}` 就够表达层级，不需要单独的邻接表实体——逐层展开（BFS/DFS）在 `[ns:org][tenant_id]` 前缀内就是按 parent_id 逐层 `get`，一条访问方法即可覆盖。
- 用户主键只有 `[user_id]`。org_id 是 row 字段——把 `(org_id, user_id)` 拼进主键，跳槽即换 key，同一物理人被拆成多条身份。

org 维度的读取走索引：`#[ok_index(by_org { fields(org_id, ...) })]` 用一次前缀扫描回答按 org 的读取，身份保持单一。

"用户产生的数据属于公司还是属于个人"这类归属问题同理——它们是业务问题，答案变了（数据迁移、所有权变更）身份不该变。这就是行模型（ADR-0006）的 payload-not-identity 规则，落成建模纪律。

## 多值属于载荷，不属于并行边

同一对端点、同一个谓词出现很多次（一个人和一家公司之间的五份合同、一个链接上的五次点击），那些值放进边的载荷里，成为数组——**一条边、一份载荷、一个事件数组**，而不是两条、五条边。

这不是风格选择，而是键的性质推论：边的身份是 `(src, 谓词, dst)`，同一个 head 再写一次不是第二行，**就是同一行**。并行边写不出来，于是"一条边带数组"和"多条同 head 的边"这两种形态不可能同时存在于同一份数据里——审计问"这个人与这家公司有几份合同"时只有一种形状要处理，读代码的人也不必猜那个数字是数组长度还是边的条数。

代价对比也直白：每条平行边要占自己的一行；数组只付一次载荷，读取、替换、追加都是一个值上的原子动作。

```rust
#[derive(GraphEncode, Clone, Default)]
#[ok_ns(100)]
#[ok_nodes(Person, Company)]
pub struct Employment {
    pub since_year: u16,
    /// 同一对端点上的全部合同期，按开始年份升序
    pub terms: Vector<u16>,
}

// 追加由冲突钩子显式表达——钩子看得见新旧两侧
graph.incorporate(
    Fragment::<Employment>::new([Decl::edge(head).with(Employment { terms: Vector::new([2024]), .. })]),
)?;
```

**数组在哪里不再适用。** 事件本身是异构记录时——合同有当事人、金额、日期，而且各自要索引、要单独删除——正确模型是把事件实体化成节点，再用一条参与边连起来。边的载荷是单一声明类型，装不下异构记录；节点是文档，有自己的面、自己的索引。判据是：事件是否需要按自己的字段被查询。

## 案例：按社区召回，而不是沿着边遍历

一个具体的建模问题：向量召回给出 100 个节点，记忆层要返回的不是这 100 个点，而是它们所属的**话题**。常见做法是从这 100 个点出发沿边遍历几跳，把邻域取回来；这里记录另一种做法，以及它带来的建模决定。

**社区是簇，不是新的结构。** 一次社区发现（LPA 之类）跑完就把结果写成簇，成员是它归到一起的**节点**——顶点划分才是产物，所以存下来的就是它。“节点属于哪个社区”于是是节点 → 簇面的一次前缀扫，枢纽与叶子的代价一样；在节点成员面存在之前，它是每条关联边一次扫描。对断言做的运行（一次事件的证据、一条流的步骤）写的是边成员，两者可以共存于一个簇：同一个簇既装它归到一起的顶点，也装它们之间的边，“谁在里面”答并集。

**运行是父簇，社区是它的子簇。** 簇的载荷记这次运行的算法、参数、产出时间；父簇自己不装成员，只作为“这一次运行”的身份。这样多组算法与参数可以并存比较，而某个社区被收缩到没有成员时，运行记录仍然在。

**簇的成员数可以是零。** 簇是一个范围，范围本身就是信息：“这个问题很敏感，不要问”“这里曾经有东西，现在没有了”，都是只有簇、没有成员也成立的陈述。成员变化只删成员行，不级联删簇——少一条规则，也少一段永远走不到的代码。

**召回是一次数数。** 100 个点各自查到所属簇，按命中数排序取前几个（三十个同属 A、二十个属 B、十个属 C，其余散落两三个），再决定是展开成员还是只留采样点。全程没有跳数这个参数。

这个案例的建模意义在于它把两条路的分野说清楚了：**遍历把“邻域”表达成路径，按簇把“邻域”表达成集合。** 路径受跳数、方向、环支配，而图的密度不均匀，没有全局正确的跳数；集合只受社区发现的结果支配。代价的形状也不同——遍历是每层一点、点数按度数扩散，按簇是每簇一条连续区间。两条路都不回表（图内部全程在句柄上），真正的差别是扫描的形状与结果的稳定性。

诚实记下它的局限，以及局限指向的做法：簇来自上一次运行，追不上最后一秒的写入——**落到簇外的新节点单独走有限跳**，它们排除了稠密区，度数低，跳数因此可以取一个小常数；跨社区的桥接关系（一个人把两个圈子连起来）按簇看不见。而**结构化内容本来就用遍历**：任务图、结构化的 skill、依赖链，语义就是路径（第 3 步依赖第 2 步的输出），压成社区会丢掉顺序。于是召回策略按内容类型分派——集合回答“关于什么”，路径回答“然后呢”，一次召回里两类各自成型再合并。
