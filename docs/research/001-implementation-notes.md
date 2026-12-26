# 技术选型与实现核对记录

以下是按版本保留的历史依据。依赖或服务升级后须重新核实，现行产品行为见 [MCP 契约](../contracts/001-mcp-tools.md)。

核实日期：2026-12-24。适用工具链：rustc / cargo 1.99.1（edition 2024）。

## 1. SQLite FTS5 与 BM25

- `Cargo.lock` 实际锁定 `rusqlite` 0.44.0 与 `libsqlite3-sys` 0.41.0。
- `rusqlite` 0.44.0 默认特性包含 `cache` 与 `ffi-sqlite-wasm-rs`，不包含 `bundled`；本项目使用 `features = ["bundled"]` 编译内嵌 SQLite。
- `libsqlite3-sys` 0.41.0 的 `build.rs`（第 205–207 行）在 bundled 编译时传入 `-DSQLITE_ENABLE_FTS3`、`-DSQLITE_ENABLE_FTS3_PARENTHESIS`、`-DSQLITE_ENABLE_FTS5`，因此内嵌 SQLite 原生支持 FTS5 与 `bm25()` 辅助函数。
- FTS5 使用 `unicode61 remove_diacritics 2` 分词器；`bm25()` 返回值越小越相关，本实现将分数记录为其相反数（越大越相关）并通过测试验证结果按分数降序排列。
- `chunks_fts` 是独立的 FTS5 虚拟表（非 external content 表），包含 `heading_path`、`section_title`、`search_text` 三列文本副本，通过显式 `rowid = chunks.rowid` 与内容表 `chunks` 关联。索引列顺序与 `bm25(chunks_fts, 2.0, 3.0, 1.0)` 权重顺序一致。`chunks` 行只在不可变文档首次插入时写入，因此 `chunks` 与 `chunks_fts` 不会失配。

## 2. MCP SDK（rmcp 3.17.0）

- 依赖特性：`default-features = false, features = ["server", "macros", "transport-io"]`；`transport-io` 提供 `rmcp::transport::stdio()`。
- 服务端实现：直接为 `KnowledgeServer` 实现 `ServerHandler`（`get_info`、`call_tool`、`list_tools`、`get_tool`），未使用 `#[tool_router]` / `#[tool_handler]` 宏生成代码；工具列表在 `KnowledgeServer::new` 中由 `schemars::schema_for!` 静态构建。
- 已验证客户端协议版本 `2025-11-25` 的初始化握手与换行分隔 stdio 帧。
- **为什么不使用 `#[tool]` + `Parameters<T>` 宏默认行为**：在 rmcp 3.17 中，`router/tool.rs` 的 `into_tool_argument_error` 会把以 `"failed to deserialize parameters:"` 开头的参数反序列化错误转换为 `isError = true` 的工具结果，而不是 JSON-RPC 错误。为使“参数缺失、类型错误、版本范围非法”统一返回 JSON-RPC `-32602 invalid_params`（与契约 §5 一致），`call_tool` 手动通过 `serde_json::from_value` 解析参数并返回 `ErrorData::invalid_params`。业务状态（`no_evidence`、`ambiguous`）通过 `CallToolResult::structured` 返回结构化 JSON（同时附带文本副本）。
- 使用 `Tool` 直接构造工具定义：`Tool` 标记了 `#[non_exhaustive]`，需通过 `Tool::default()` 构造后字段赋值；`#[tool_handler]` 的 `name`/`version` 字面量限制也因此不再适用（自定义 `get_info` 显式设置 `Implementation` 与 `instructions`）。

## 3. 文档解析与安全防护

- `pulldown-cmark` 0.13.6：`into_offset_iter()` 对 `Event::Start` / `Event::End` 给出的范围是完整块（含 Markdown 标题标记与围栏），因此按范围切片即可逐字保留代码块、表格与行内标记；`HeadingLevel` 是可穷举枚举 H1..H6。
- `scraper` 0.29 + `htmd` 0.8.1：优先提取 `main, article, [role="main"]`；`HtmlToMarkdownBuilder::skip_tags` 按标签名跳过元素及子树。必须同时跳过 `head`，否则 `<title>` 会泄漏到正文 Markdown；无主内容区域时显式选择 `body`。
- HTML 解析深度防护：`htmd` 的 DOM 遍历器按元素深度递归，实测约 1,000 层嵌套 `<div>` 会导致栈溢出并中止进程。`html_to_markdown` 在转换前先用非递归显式栈计算 DOM 元素嵌套深度，超过 200 层返回 `ProcessingError::InvalidContent`，进程不崩溃且不写入部分数据。

## 4. JSON Schema 契约

- `schemars` 1.2.3 原生解析 `#[serde(...)]` 属性，无需额外特性；`schema_for!` 返回 `Schema`，序列化后直接得到 JSON Schema 对象。
- 四个契约 Schema 由 `crates/sag2agent-cli/examples/generate_schemas.rs` 从领域类型生成。集成测试用 `jsonschema` 0.67 校验工具输入输出与真实响应。

**核对日期：** 2026-12-25

## 5. Cargo 依赖身份与版本

Cargo manifest 中的版本字段通常表达依赖约束；Cargo.lock 记录解析后的 package、version、source 和 checksum，以支持可复现构建。`package = "real-name"` 可为 manifest 中的依赖使用别名，workspace 依赖继承则从 `[workspace.dependencies]` 取定义。因此解析器按 package identity 而不是用户可见 alias 查询锁文件，并要求项目根目录范围内的唯一精确版本。

本实现不把 `Cargo.toml` 中的 SemVer 范围直接当作当前项目版本；有 Cargo 根目录时通过 lock entries 解析。没有项目根目录时，显式精确版本按该版本采集，省略/`latest` 走 crates.io 稳定版本发现。当前只实现 Rust/Cargo 与 crates.io。

参考：

- [Cargo.toml 与 Cargo.lock](https://doc.rust-lang.org/cargo/guide/cargo-toml-vs-cargo-lock.html)
- [Cargo 依赖声明、重命名与 workspace 继承](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html)
- [Cargo 依赖解析器](https://doc.rust-lang.org/cargo/reference/resolver.html)
- [Cargo Registry Index](https://doc.rust-lang.org/cargo/reference/registry-index.html)

## 6. 官方文档归档与新鲜度

docs.rs 自动为 crates.io crate 构建文档。本实现为一个精确 crate/version 使用 `https://docs.rs/crate/{package}/{version}/download`，并解析归档中的 HTML 文档；真实 release MCP 演示已从 docs.rs 获取 Tokio `1.55.0` 的证据。此验证证明了该 crate/version 的下载路径可用，不证明所有 crate 都能成功生成 docs.rs 文档或归档内容质量相同。

HTTP freshness 按 validator 状态解释：ETag/Last-Modified 条件请求收到 304 表示已表示的内容未变；只有成功校验或新内容发布后才更新来源校验时间。HTTP 200 本身不等于内容哈希变化，也不会强制重建索引。失败保留旧 snapshot，并通过 `stale`、`unverified` 与消息反映校验状态。

参考：

- [docs.rs Builds](https://docs.rs/about/builds)
- [RFC 9111: HTTP Caching](https://www.rfc-editor.org/rfc/rfc9111)

## 7. SAG2 依据

实现依据仓库内的只读来源 `docs/paper/SAG2论文.pdf`，按 Algorithm 1 和 Appendix D 对齐。实现预算为 `B=100`、`K=10`、`L=20`、`F=5`、`H=2`，有限轮数和候选数；每个 Noul 请求最多 32 个问题。初始检索用 BM25；扩展按词项激活，逐词检索后轮询合并候选，再用上下文及候选重评分和最终重排。JEV 只评分候选、不会改写原文或来源。


## 8. System One Noul HTTP 契约

截至核对日，System One 官方 API 文档给出的默认 HTTP endpoint 为 `POST https://system-one.dev/v1/systemone`，使用 `Authorization: Bearer ...` 与 JSON。请求包含 `model`、共享 `state` 和按问题 ID 索引的 `questions`；Noul 问题以 `type: "noul"` 和非空 `instructions` 表达。响应在 `answers` 中按相同 ID 返回 `type: "noul"` 和 `noul` 数值。

Noul 数值是 P(true)，范围为 0–1；不是模型整体置信度，也不是事实确认。官方 Jev 模型当前文档限制每请求最多 32 个问题、文本请求最多 64 KB；模型目录和限制可能变化。实现发送前限制问题数量与 UTF-8 JSON body 大小，拒绝缺失/重复/额外候选答案和非有限或越界概率。请求不自动重试；提供方说明重复提交可能产生新的评估/费用。


参考：

- [System One API](https://system-one.dev/zh-CN/api)
- [System One API 详细 HTTP 契约](https://docs.system-one.dev/zh-CN/docs/api)
- [Noul/Boolean 原语语义](https://docs.system-one.dev/zh-CN/docs/primitives)
