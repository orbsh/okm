# 091 — schema 装配器归 Rust，绑定只收集元数据

**状态：** Accepted（2026-12-20）——已落地

## 背景

`bindings/okm-py/okm/okm_schema.py` 是留在宿主语言里的最后一块实质声明逻辑：它遍历 Python 注解类，自己算 key/payload 偏移、hot/cold 划分、cold tag、`payload_header_len`、slot 映射与 index slot 分配，校验变长字段位置，再手工拼出 `CollectionSchema` JSON。它重复了 okm-core 与 okm-derive 里的规则，违反 `okm-entry` 写明的 single-source 纪律（bindings 不应重复实现 entry 语义，正如不应重复字节布局）。它的输出已经和 `CollectionSchema::of` 漂移：多发出 struct 早已没有的 `payload_header_len`，漏掉 `name`/`ns_prefix`/`members`/`member_widths`/`indexes`/`faces`/`redacted`；`tests/test_schema_dsl.py` 对 derive 的字节相等检查因此本来就是红的。

DSL 还被以文本（`OKM_SCHEMA_PY`）注入到没有 okm 扩展模块的宿主里：effector 的 Python carrier 把它 exec 进 operation 命名空间再调用 `assemble_module(globals())`。装配器搬到 Rust 时必须给这类宿主一个钩子，不能假设 `import okm` 可用。

## 裁决

**一个装配器，在 Rust：`okm_entry::assemble_entry` / `assemble_entry_json`。绑定只收集注记与装饰器戳记。**

1. **`okm-entry` 从纯声明数据构建并校验 schema。** 输入：key 与 document 字段对 `[name, ty]`、可选 `layout`、`ns` 和按源顺序的 plain `indexes`。它直接构造 `okm-core` 自己的 `CollectionSchema`/`FieldSchema`/`IndexSchema`/`SlotMap::standard()` 值——不抄任何数字——由 `ns` 设 `ns_prefix`，用 `fingerprint_specs` 对导出的 index 列表算 faces 指纹，输出 storage entry `{schema, ns?, indexes?}`。同一段声明，其输出与 Rust derive 的 `CollectionSchema::of` 导出相等（Python DSL 测试现在真正过了字节相等检查）。错误信息保留 derive 的措辞（DSL 测试点名的 `must be the last field`、`payload-only`、`unsupported type`）。
2. **Python 模块只做元数据。** `okm_schema.py` 保留注解读取与装饰器（`@KeyEncode`、`@DocumentEncode`、`@ok_ref`、`@ok_ns`、`@ok_layout`、`@ok_index`），收集成 JSON 声明后调用原生钩子：先找模块全局里的 `_okm_assemble_entry`（嵌入宿主形态），否则用扩展模块的 `okm.assemble_entry`。Python 里不再留任何 slot 常量、偏移、header 长度或 index 校验。
3. **每个宿主都提供钩子。** `okm-py` 在扩展里注册 `assemble_entry`（包 `assemble_entry_json` 的 pyfunction）；`pyo3_impl` 重新导出 `assemble_entry_json` 作纯 Rust 入口。effector 的 Python carrier 在 exec DSL 文本后把 `_okm_assemble_entry` 绑进 operation 全局，于是裸 CPython 宿主也走同一个 Rust 装配器。Steel 经 `schema-from-json!` 收 schema JSON，不受影响。

## 落地内容

- `bindings/okm-entry/src/lib.rs`：`assemble_entry` 与 `assemble_entry_json`；单测 `a_declaration_assembles_the_core_schema_and_its_indexes`、`an_assembled_declaration_refuses_what_the_derive_refuses`（okm-entry 5 测试通过）。
- `bindings/okm-py/src/lib.rs`：模块注册 `assemble_entry` pyfunction；`pyo3_impl::assemble_entry_json` 重新导出。
- `bindings/okm-py/okm/okm_schema.py`：改写为元数据收集 + 原生钩子；`tests/test_schema_dsl.py` 改为从装配出的 schema 取 index base（7 passed，含对 Rust derive 的字节相等）。
- `effector/crates/runtime/src/carrier/python.rs`：exec `OKM_SCHEMA_PY` 后绑定 `_okm_assemble_entry`。
- 验证：重建轮子（`okm-0.3.0-cp314`），`accept_embedded.py` ALL PASS；effector-runtime `cargo check` 通过。

## 被否

- **没钩子时保留 Python 装配器兜底。** 两份装配器会漂移（本记录正因此而生）；缺钩子的宿主应把钩子绑上，而不是复活副本。
- **装配器只放在 `okm-py`。** effector 没有扩展模块也嵌入 DSL；放到 `okm_entry` 让每个宿主和绑定只有一个目标。
- **把原始布局常量导出给 Python、继续在那边装配。** 调用方仍要算偏移、tag 和 index slot——那些规则必须和 derive、core 在一起。
- **让 Python 继续发旧的九字段 schema 对象。** core serde 虽已按默认处理缺失的导出字段，但对 derive 的字节相等检查才是让 DSL 不漂的锁；Rust 出规范序列化把它恢复。
