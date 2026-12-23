# Python 超大整数放进 acc Bytes：需要 Python 侧的类型标记

2026-12-21 记下。acc 主线 v0.6.0（wire v8）支持透明 Bytes 之后，Python 的任意精度整数（超出 acc `Int`/`Uint` 的 i64/u64 范围）可以放进 Bytes 格。本文件只记录结论与依据，不设计、不排期；是否用得上等 okm 这边 v2 值编码实验的测试结果决定是否整体迁移到 acc 再说。

## 结论

需要一条 in-band 类型标记，不能靠猜。acc 的 Bytes 是透明字节、不解释内容（acc ADR-0008），动态格里 Bytes 只有「不透明二进制」这一个身份，用户存真正的 bytes 也是合法输入；没有标记时 Python 把 bigint 读回来是 `bytes`，int 身份丢失，往返不再相等。

声明字段不需要标记：okm schema 已经带外说明它是哪个类型（像 `U64`/`Quant` 映到定宽 Bytes 格那样）。需要标记的只是动态格——那里没有 schema 说明类型。

## 前缀形态

只给 bigint 加固定魔术前缀而不管原始 bytes 会误判：用户 bytes 正好以该前缀开头时被读成 int 或变成不可用。两种干净做法：

- 统一 1 字节 tag：Python codec 产出的所有 Bytes 载荷前加一字节，`0` = 原始 bytes，`1` = bigint。零歧义、解码简单，代价是每个 bytes 值多 1 字节。
- 转义：bigint 以 `0x01` 开头，原始 bytes 若首字节是 `0x00`/`0x01` 则前置一个 `0x00`。常见 bytes 零开销，多一条转义规则。

倾向前者（规则最少）。acc 自己在字符串边界对 `acc:bytes:` 用的是「保留前缀、不转义」，那对文本够用，对任意二进制不适合照搬。

## 载荷编码

要钉一种规范形式，不能留给实现：最小补码大端（Python `int.to_bytes(..., signed=True)` 去冗余符号扩展，stdlib 直接做）或任意长度 zigzag varint（与 acc 自己的 int 编码同形，只是不封顶 u64）。

## 归属与边界

- 这是调用方约定，不是 acc 的扩展：ADR-0008 明确 acc 不解释 Bytes 内容。标记归 Python binding（okm-py 的动态格路径 / reflux 的 acc-py），或上收到 okm 的约定里。
- 只有 Python 认这个 tag 的话，Rust 及其他语言读这些 Bytes 只看到不透明字节；若 Rust 侧也要读 bigint，约定就该归 okm，不属于某个 binding。
- 范围内整数（i64/u64）仍走 acc `Int`/`Uint`，只对超范围的 int 用 Bytes；解码时只有带 tag 的 Bytes 还原成 int。
- JSON 边界：okm v2 的动态值是 `acc::Value`，JSON 交换形态的 `Number` 收不下超过 u64 的数，而 Bytes 在 JSON 边界走 `acc:bytes:<base64>` 字符串。bigint 必须先变成带 tag 的字节再进 base64，JSON 数字这条路走不通。
