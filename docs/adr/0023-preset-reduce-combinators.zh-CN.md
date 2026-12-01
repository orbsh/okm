# ADR-0023: 预置 reduce 组合子——`Count`、`Sum`、`HighWater`、`LowWater` 作为库声明

> **Languages:** [English](0023-preset-reduce-combinators.md)（主文档） · [中文](0023-preset-reduce-combinators.zh-CN.md)

**状态**：已接受（2026-09-22）；已实现——最终集合为 `Count`、`Sum`、`HighWater`、`LowWater`，落在 `okm-core/src/model/presets.rs`，derive 解析它们与解析用户写的 logic 类型完全一样。

## 背景

reduce 是 okm 的跨文档预计算面（ADR-0008）：用户实现 `ReduceLogic`（Acc + fold/unfold），由 `#[ok_reduce(Logic { group(..) })]` 声明驱动，fold 钩子活在写路径的引擎锁内读-改-写里。机制刻意做成声明式——语义用户给、机制框架给——写路径成本只由声明了 reduce 的表支付。

契约成立，但每个真实使用都以同样的方式开始：用户手写一个 `ReduceLogic` impl，其 fold/unfold 无非是几种标准形状之一——数行数、维护 watermark、对一个字段求和。第一个生产消费者（aura 的 state 表，其 id 分配骑在一个最大值 watermark reduce 上）给出四点观察：

1. **样板占了大头。** 一个 `MaxInstanceId` 需要：一个 unit struct、一个 `impl ReduceLogic`（Document/Acc/fold/unfold）、一个 payload 镜像字段让 reduce 钩子看到被聚合的值、以及通过 `reduce_get` 读 watermark。聚合语义是两个字符（`max`）；仪式是十五行。
2. **常见形状本就受限。** 对单个字段做 Count、Sum 与 watermark 极值，恰好是 reduce 契约可逆性条款点名安全的聚合（「count、sum、min/max 合格；median/distinct 不合格」）。这里没有框架需要保留的用户自由度——只有重复。
3. **极值有一个值得一次性编码的微妙点。** 当被聚合的量是分配出的标识符时（id 永不复用、watermark 不可回落），max 的 `unfold` 必须是 no-op；但当它是可缩小的值时（删除行之后最大值**应该**回落），必须是真正的 un-max。两者都正确；用哪个取决于**字段的含义**，不是每个用户都该从 fold/unfold 契约里重新推理一遍的东西。
4. **bindings 也会需要。** ADR-0022 赋予宿主语言 callable 实现 `ReduceLogic` 的能力。预置库为标准累加器（`u64` BE 等）提供字节级精确的参照——动态侧可以声明式地用 `count()`，不必重新推导 codec。

## 决策

**okm-core 在 `ReduceLogic` 旁边提供预置组合子库：标准累加器一行声明、零样板、同样的写路径机制。**

- **`Count`**——每组行数。Acc `u64`；fold +1；unfold −1。唯一精确可逆的预置：空组读回是真零。
- **`Sum<S>`**——每组一个字段的总和；fold 相加、unfold 相减。**累加器类型跟字段走**：无符号 payload 字段按 `u64` 累加，有符号 payload 字段（i8–i64）按 `i64`，`Quant<f64, P>` 在其精确的定点 `i64` wire 域内累加——绝不用裸浮点（次序无关性）。有符号与定点求和精确且可逆；wire 与无符号同宽同 BE（two's complement 即 BE 编码——不新增 FieldType kind）。
- **`HighWater<S>`**——每组一个字段的滚动最大值；**unfold 是 NO-OP**（watermark 契约：被聚合的量永不回落——分配出的 id、高水位）。Acc `u64`。
- **`LowWater<S>`**——滚动最小值；同一份 no-op-unfold 契约的镜像。累加器是 **`LowAcc`**：一个 newtype，其 `Default` 即单位元 `u64::MAX`——typed 读-改-写以 `Default::default()` 播种 acc，单位元必须住在类型里，而非 fold 时的特判。
- 声明骑在既有属性上：`#[ok_reduce(Count { group(user_id) })]`、`#[ok_reduce(Sum(views) { group(forum) })]`、`#[ok_reduce(HighWater(seq) { group(list) })]`。**省略 group 块**（`#[ok_reduce(Count)]`、`#[ok_reduce(HighWater(score))]`）即声明全表单一组，entry key 为 `[ns 2B][slot 2B]`、无 group 段。derive 把组合子解析到它的 Reduce impl，与解析用户写的 logic 类型完全一样：一个本地零尺寸转发 marker，其 `ReduceLogic` impl 转发到 core 预置（外来泛型类型拿不到本地 trait impl——coherence），累加器语义留在 core：一次编写、一次评审、一次测试。无新属性、无新 wire 格式、无新 slot 规则（slot 继续按声明顺序计数器，ADR-0016）。
- **字段来源是一个生成的 marker。** 基于字段的预置得到一个零尺寸 marker 类型，其 `ReduceFieldSource` impl 按 ADR-0024 的双源规则解析声明字段，**KEY 优先**：名字同时存在于 key 与 payload 时从 key 编码。watermark 预置另要求值以 `u64` 给出（`reduce_field_u64`）：watermark 契约住在无符号域——`KeyEncode` 的 wire 不携带符号，derive 不为有符号或 `Quant` 字段实现该方法，所以在这类字段上声明 `HighWater`/`LowWater` 编译失败。
- **裸 `Max<F>`/`Min<F>`（真正可逆的 un-extreme unfold）刻意不提供**：`u64` 累加器内真正的 un-max 需要第二结构恢复前一个极值——这正是预置组合子要消灭的仪式。HighWater/LowWater 名字即真实语义；unfold 的歧义在声明处用**名字**解决，schema 里可见，而不是埋在类型参数里的布尔。
- 组合子住在 `okm_core::model::presets`——是库代码，遵守与 `ReduceLogic` 本身相同的无 `VirtualStorage`、引擎无关纪律。

### 这里不裁决的

- **不做内置表统计。** 行数、每表 max/min 不进引擎：那会让所有表的写路径为一个多数表从不读取的能力交税，而且「要哪个聚合」是用户的决策，框架无权代做。分界线：定义上必然存在的机制（今天没有——连行数都是一种选择）不内置；用户选择的语义经声明到来。
- **`row_count()` 便捷读取离一个 reduce 声明的距离。** 想要行数的表声明一行 `Count`。若某天读取频率足以证成零声明计数，那是另一条裁决、有它自己的写路径定价——本 ADR 不预设它。

## 诚实的语义代价

- **`Sum` 按契约只收整数**（`u64`、`i64`、`Quant` 定点 `i64`）。浮点求和在覆盖写下不满足顺序无关；浮点求和仍是用户手写 `ReduceLogic`（用户可以在那里选补偿策略），不做静默有损的预置。十进制形状是 `Quant`，不是 `f64`。
- **watermark 的 unfold 本性有损**（删除当前极值无法在不引入第二结构的情况下恢复前一个）。对可合法缩小的值，删除后组里存的最大值可能**高于**（最小值可能**低于**）剩余行的真实极值——这是契约既有有损极值条款的具体化，在声明处的**名字**里可见。需要精确的消费者用手写 logic 配一个 `Count` 检测过期。一个接受的角落：`LowWater` 真实最小值恰为 `u64::MAX` 时，读回与空组不可区分——是接受的角落，不是静默的零。
- **key 侧量的镜像字段问题由 ADR-0024 解决**（reduce 钩子接收解码后的 key；GROUP 可引用 key 字段）——记录在该 ADR，因为那是钩子契约变更，不是组合子关切。`HighWater<F>` 按名聚合 key 字段，镜像模式退役。

## Consequences

- 标准聚合缩到一行声明；常见形状的 fold/unfold 仪式消失。
- 标准形状的可逆性与溢出语义被一次性编码、一次性评审、一次性测试（okm-core 的 reduce 测试矩阵与 `okm-lake/tests/preset_reduce_test.rs` 承载预置用例），不再每个用户重新推导。
- bindings（ADR-0022）拿到一组固定、字节级成文的累加器，可以声明式地暴露。
- 实现：组合子是泛型 `ReduceLogic` impl + derive 按名接受；文档过一遍 INTEGRATION/MODELING。wire 格式、slot 分配、引擎契约零改动。
