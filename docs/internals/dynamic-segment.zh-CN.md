# 动态段已退役

行值现在是每条目一份 acc 合并文档：声明字段与开放字段在同一份文档里，经同一读路径（`Collection::fetch`，ADR-0093）解码。没有 slot `0x01`、没有块表值区、也没有 `parts::Value` 半门。见 [ADR-0093](../adr/0093-value-encoding-v2-merged-acc-document.md) 与 [建模指南：动态字段](../MODELING.zh-CN.md#动态字段与合并文档adr-0093)。

