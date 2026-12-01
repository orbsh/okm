# ADR-0028: 浏览器内的 VirtualStorage——异步线协议客户端；同步 localStorage 引擎已撤除

> **Languages:** [English](0028-in-browser-virtualstorage.md)（主文档） · [中文](0028-in-browser-virtualstorage.zh-CN.md)

**状态：** 分裂。线协议客户端那一半已实现：`WireClient` + `WireTransport` 在 `okm-async`，即 ADR-0059 搬出 core 的异步面。同步浏览器引擎（`LocalStorageStore`、`localstorage` feature、okm-core 里的 `web-sys`）已**撤除**——下面「撤除」一节说明它是什么、什么杀死了它、什么能正当地替代它。

## 背景

mudra R3（mudra `PLAN.md` §11）在浏览器里放了两个存储角色：

1. **面板本地 UI 态**（树展开、排序偏好、草稿）——几十字节、尽力而为、缺席时用默认值。类型层（`Collection`/`Graph`）绑同步 `VirtualStorage`，而有持久性的浏览器存储没有一个是同步的：localStorage 的 API 同步（`getItem`/`setItem`/`removeItem`）但物理上只装字符串；IndexedDB 天生异步，与同步 trait 结构不合。面板直接持有 `web_sys::Storage`（约 30 行、base64 跨界）——两个 blob 的缓存不是实现一个完整引擎的理由。
2. **远端业务数据**——面板曾手写一个 RemoteStore-over-WS（mudra `crates/mudra-panel/src/remote.rs`）：一条 WS 消息 = 一个 `okm-wire` 帧，帧与响应 FIFO 配对。接收方对每个良构帧恰好回答一次——写的答案是空 ack，拒绝是 `fault`（ADR-0021）——共享客户端因此**每帧都配对**，写也不例外：等 ack 才使被拒的提交成为 `Err`，而不是一笔看起来成功的丢失写（ADR-0039）。这个手写面板客户端已退役；它曾是补齐后异步面（ADR-0027）的第一个生产消费者；R3 的问题是：把这个模式上收成 okm 的共享线协议客户端。

trait 分裂是结构逼出来的，不是选型：`RemoteStore`（同步，ADR-0010）阻塞在 `mpsc::recv()`——浏览器里没有可阻塞的 runtime（即便 native，重入 `block_on` 也 panic，见异步模块头注释），同步 WS 发送者结构性不可行。所以浏览器的远端路径说**异步** trait，本地路径根本不是引擎。

## 决策

1. **`WireClient<T: WireTransport>`，okm-async，实现 `VirtualStorageAsync`**（ADR-0059 把异步面整体搬出 core；trait 与发送端同住一个 crate）——面板 RemoteStore 的通用形态：
   - 传输**注入**（`fn post(bytes) -> Result`），不 import 平台：客户端永远不知道自己骑 WS 消息、UDS 数据报还是进程内 pump。接收侧 intake 早已传输无关（`NestStorage::apply`）；这一条把发送侧做成对称。
   - 调用方把入站响应喂给 `deliver(bytes)`；客户端**按 FIFO 序唤醒 waiter**——合法性来自接收端对单连接帧的顺序 apply（收序=发序）。**每个**帧恰好挂一个 waiter，写也不例外：写等它的空 ack，宿主拒绝以 `fault` 到达、被客户端转成 `Err`（ADR-0021、ADR-0039）——被拒的提交绝不能看起来像成功。
   - waiter 手写纯 std oneshot cell（waker 注册），不引 tokio——该 feature 单独开启时 crate 必须可 wasm 构建。
   - 传输失败对未决 waiter 显式 `Err`（绝不静默悬挂）——mudra 面板的断线规则，上收为通用。
2. **`VirtualStorageAsync` 住在 `okm-async/src/storage.rs`**——补齐后的对齐面是引擎契约（ADR-0027），不是 slatedb 的属性，而异步面是一个 crate（ADR-0059）。trait 无 feature 依赖（AFIT，`#[allow(async_fn_in_trait)]` 的理由随迁）。
3. **类型层不动**——`Collection`/`Graph` 仍绑同步 `VirtualStorage`；浏览器本地 UI 态由面板直接持有，远端访问经 `WireClient` 说裸字节。类型语义留节点侧（ADR-0010 为远端后端划的同一条边界）。

## 考虑过的替代方案

- **IndexedDB 后端**——否决：异步出身满足不了同步类型层，而对异步线协议客户端它只是无消费者的第二种形态。
- **`block_on` 实现同步 `VirtualStorage` over WS**——否决：结构性不可行（见背景），wasm 主线程永挂。
- **面板 RemoteStore 原样保留、不上收**——否决：FIFO 配对、断线显式 Err、写帧 ack 纪律，是第一个消费者发现的线协议**契约事实**；留在 mudra 等于下一个 wasm 消费者重新实现并重新发现一遍。R3 已定落点：okm，随其测试纪律。
- **客户端握手 / 线协议版本头**——否决：帧不携带语义，布局版本化是发送方进程内的事（既有复用契约决定；勿再提案）。

## 边界

- 浏览器本地态只是 UI 态，由面板直接持有。业务写保持单控制点：保形变更走拥有节点的界面（mudra：8899 动词），绝不经客户端直写。
- FIFO 配对的前提是**单连接 + 顺序 apply 的接收端**；多并发连接各自一个 `WireClient`。
- `WireClient` 的 `scan_range_iter` 是缓冲式翻页：一次 round trip 一个 `OP_SCAN_STREAM` 页，值骑在 chunk 里（无 N+1），发送方持有的游标作为下一页的 exclusive begin 原样重发（ADR-0021）。异步 trait 交回的是同步 `ScanIter`，所以页被物化——跨 await 边界的惰性在结构上不可能，直到线面长出异步迭代器。

## 消费者

mudra R3：面板 `remote.rs` 迁移到 `WireClient`（它手写的配对逻辑成为 crate 的测试基线——以 native 内存传输套件移植进 okm）；面板本地态（`filters`/`collapsed`/`sortNew`）直接持在 `web_sys::Storage` 上。受 mudra 离线判据门控：`cargo check --target wasm32-unknown-unknown` 绿。

## 撤除：同步浏览器引擎

**它是什么。** `LocalStorageStore` 在 okm-core 的 `localstorage` feature 后对 `web_sys::Storage` 实现完整的同步 `VirtualStorage`：`put`/`get`/`del` 即 `setItem`/`getItem`/`removeItem`，base64 跨界（ADR-0018 的「宿主只装字符串」例外条款）；`scan_range` 枚举全部 key、解码、**在 Rust 侧排序**（JS 字符串序是 UTF-16 码元序，不是 UTF-8 字节序）；`commit_batch` 走 trait 默认逐条重放（无引擎级原子性——UI 态容忍部分写）。

**杀死它的事实。** 它唯一的消费者只存两个键的 UI 态——`filters` 与 `collapsed`，几十字节、尽力而为——为一个两个 blob 的缓存实现完整引擎（扫遍该源下所有键、批量、远端句柄）是用错了工具；面板直接拿 `web_sys::Storage`，字节形状不变。而 core 的依赖闭包是一条被检查的边界：ADR-0059 把 tokio 与 slatedb 从里面拿走并加了 CI 检查，因为一个把异步运行时和对象存储带在身上的存储库，是每个消费者都要付账的存储库。`web-sys` 是同一类杂质，只是换了一层——而且与本地的那些引擎不同，这个后端在本仓里一个测试也跑不了：它唯一的目标是 `wasm32`，唯一可测的部分是 base64 那道跨界。同步 trait 本身是结构墙：IndexedDB 天生异步，有持久性的浏览器存储没有一个满足同步契约。

**保留的东西。** 这份 ADR 的另一半没有动：`WireClient` + `WireTransport` 仍是浏览器用来处理一切「非本地」的异步面，面板的远端路径仍然走它们。

**什么能替代它、在哪一层。** 一个浏览器内的**引擎**仍然是合理的需求——整个数据集就活在页面里的应用。那个引擎不可能是 `VirtualStorage`（core 是同步的，而有持久性的浏览器存储都不是），所以它归 `okm-async`，与 `SlatedbStore` 并列，实现 `VirtualStorageAsync`。纸上最合适的候选是 SurrealKV（点读与迭代同步、提交流水线异步、Apache-2.0、CI 里给 `wasm32` 建过），等真有这样的消费者出现时再评估，并带着它自己 README 写明的约束：`Tree` 必须挂在**专属 Web Worker** 上、文件放 OPFS，同一时刻只有一个 worker 持有某个数据库，wasm 只是 Tier 2（建过、没在本机跑过测试）。它的链接体积、Tokio 运行时的硬要求与其余实测记在 ADR-0064（那里把它定为暂缓）。UI 态缓存不是把一个 LSM 引擎塞进面板的理由。
