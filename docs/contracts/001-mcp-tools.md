# MCP 工具契约（M2 自动采集与 M3 SAG2/JEV）

本契约描述当前可运行版本的两个 MCP 工具，基于 `rmcp` 的 stdio 传输。
`docs/contracts/*.schema.json` 由领域类型通过
`cargo run -p sag2agent-cli --example generate_schemas` 生成；本文档是手写的行为契约，
由 `crates/sag2agent-cli/tests/mcp_contract.rs`、`crates/sag2agent-cli/tests/review_regressions.rs`
及真实 release MCP 演示验证。

## 1. 传输与生命周期

- 传输：MCP stdio，换行分隔 JSON-RPC 2.0 消息；stdout 仅输出协议消息，日志写入 stderr。
- 支持 `initialize`、`notifications/initialized`、`tools/list`、`tools/call`。
- 已验证客户端协议版本：`2025-11-25`（服务端 `serverInfo.name = "sag2agent"`，`version = "0.1.0"`）。
- `tools/list` 仅暴露 `query_docs` 和 `read_doc` 两个工具，符合 MVP 范围约束；`tools/list` 不支持分页游标，传入 `cursor` 返回 `-32602`。

## 2. 检索能力声明（重要）

默认路径使用 BM25，可选本地或远程 JEV。

- 结合 `status` 和 `retrieval_mode` 判断结果。未执行 JEV 的 BM25 回退不得标记为完整 SAG2。已有 JEV 排序时后续失败可返回 `partial` 与 `sag2_jev`，并在 `message` 中说明。
- `freshness` 由来源校验结果决定：近期成功校验或 HTTP 304 可标记 `"verified"`；来源更新失败而使用旧快照时标记 `"stale"`；手动导入或未能核实来源时标记 `"unverified"`。
- 对 Rust Cargo 查询，`project_root` 可解析项目清单及锁文件，并只在授权根目录内读取。未指定 `project_root` 时，可通过 `library` 查询 crates.io crate。
- 按需自动采集默认开启；设置 `SAG2AGENT_AUTO_ACQUIRE_ENABLED=false` 可显式使用离线/手动导入模式。
- Cargo 锁文件与版本范围只用于解析出一个精确包版本；系统不会把版本范围当作已解析版本，也不会在多个候选版本间静默猜测。
- `status = "no_evidence"`、`"ambiguous"`、`"unavailable"` 属于正常业务结果，不是 JSON-RPC 协议错误。

## 3. `query_docs`

输入模式见 `query-request.schema.json`：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `query` | string | 是 | 自然语言问题或代码符号（非空） |
| `library` | string | 否 | 技术库包名，可配合项目上下文解析 |
| `ecosystem` | string | 否 | 生态限定，自动采集支持 crates.io、npm、pypi |
| `version` | string | 否 | 精确版本、`latest` 或 Cargo 项目上下文中的版本筛选；默认 `latest` |
| `project_root` | string | 否 | 授权项目根目录，依赖声明与锁文件的读取受此目录约束 |

版本解析规则：

- 提供 `project_root` 时，从项目清单和锁文件解析依赖，最终绑定一个锁定的精确版本，响应 `version_match = "exact"`；多个匹配版本或库名不明确时返回 `ambiguous`。
- Cargo 未提供 `project_root` 且 `version` 省略、为空或为 `"latest"` 时，查询 crates.io 当前稳定版本；本地已有近期成功校验的最新版本快照时可复用。
- 未提供 `project_root` 时提供精确版本，会检索/采集该精确版本；该版本不存在或官方文档不可用且无本地快照时返回业务状态。
- 不带 Cargo 项目上下文的版本范围不能证明实际锁定版本，返回 `status = "ambiguous"` 并提示传入 `project_root`。

技术库解析规则：

- 指定 `project_root` 后，解析器优先使用锁文件中的包名与精确版本；Cargo 别名按 `package` 名解析。多个同名包版本无法唯一确定时不猜测。
- 未指定 `project_root` 时，`library` 应提供所选生态的包名；未指定 `library` 且无法从项目上下文唯一解析时返回 `ambiguous`。
- 本地知识库仍按 `(ecosystem, library, version)` 隔离。

输出模式见 `query-response.schema.json`：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `status` | enum | `success` / `partial` / `no_evidence` / `ambiguous` / `unavailable` / `error` |
| `retrieval_id` | string | 检索运行标识，写入 `retrieval_runs` 表 |
| `library` | string \| null | 请求的技术库包名 |
| `resolved_version` | string \| null | 命中的精确版本 |
| `version_match` | enum | `exact` / `latest` / `none` |
| `freshness` | enum | `verified` / `unverified` / `stale`，由来源检查及本地快照回退情况决定 |
| `retrieval_mode` | enum | `bm25` / `sag2_jev`，完整性须结合 `status` 判断 |
| `evidence` | array | 按本次检索执行的最终分数排序；BM25 回退使用 BM25 分数 |
| `retrieval_metrics` | object \| null | 仅 JEV 实际运行时包含轮数、判断数、请求数及服务报告的模型/Token 用量 |
| `message` | string \| null | 采集、回退、无证据或歧义时的解释（非 null 时序列化输出） |

每条 `EvidenceItem` 包含 `id`（证据记录 ID，`ev_...`）、`document_id`（文档 ID，`doc_...`）、`snapshot_id`、`title`（章节标题）、`section`（标题路径）、`source_url`、`content`、`score`。
调用 `read_doc` 时必须传 `evidence.document_id`（**不是** `evidence.id`），建议同时传 `evidence.snapshot_id` 以确保读取同一快照。`source_url` 指向原始来源；`content` 为逐字技术内容，不包含模型生成文本。

## 4. `read_doc`

输入模式见 `read-doc-request.schema.json`：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `document_id` | string | 是 | `query_docs` 证据中的 `document_id`（非空） |
| `section` | string | 否 | 完整标题路径或短标题；省略时读取整篇规范化文档 |
| `snapshot_id` | string | 否 | 指定读取的快照；提供时仅当该快照包含此文档时返回成功，否则 `no_evidence` |

输出模式见 `read-doc-response.schema.json`：包含 `status`、`document_id`、`snapshot_id`、`library`、`version`、`title`、`source_url`、`section`、`content`、`sections`（文档内可选章节标题路径列表）与 `message`。`section`、`content`、`message` 等可选字段在 `None` 时不序列化。

章节匹配规则：

- 按 Unicode 不区分大小写匹配：先按完整 `heading_path` 匹配，再按短 `section_title` 匹配。
- 若匹配唯一标题路径：返回该路径下按原始顺序排列的所有分块（用 `\n\n` 拼接），响应 `section` 为该完整标题路径。
- 若短标题命中多个不同标题路径（例如两个不同父章节下都有 `Examples`）：**不合并内容**，返回 `status = "ambiguous"`，`message` 列出候选完整标题路径，`sections` 列出文档全部章节。
- 若未匹配任何章节：返回 `status = "no_evidence"`，`sections` 列出可用章节，`message` 说明原因。
- 文档不存在或不在指定快照中：返回 `status = "no_evidence"`，`message` 说明原因。

## 5. 错误语义

- JSON-RPC `-32602 invalid_params`：
  - 必填字段缺失或类型错误（如缺少 `query` / `document_id`、`query` 为数字）；
  - `query`、`document_id` 或明确提供的库名为空/格式非法；
  - 未知工具名，或非分页的 `tools/list` 携带 `cursor`。
- 请求收到 `notifications/cancelled` 后尽快停止异步查询，并返回 JSON-RPC `-32800 request cancelled`；已经提交的 SQLite `spawn_blocking` 事务不保证中断，但同步租约会在任务释放时清理。
- 正常工具结果中的业务状态（同时写入 `retrieval_runs`）：
  - `query_docs`：`no_evidence`（没有本地证据且未找到官方文档、无检索命中）、`ambiguous`（依赖/版本无法唯一解析）或 `unavailable`（无可用快照且来源暂时不可用）；版本范围属于解析歧义，不是 JSON-RPC 参数错误。
  - 自动刷新失败但已有可用快照时继续返回本地证据，并以 `stale` / `unverified` 和 `message` 说明状态；不会伪造来源校验成功。
  - `read_doc`：`no_evidence`（文档不在库中或不在指定快照中、章节未找到）或 `ambiguous`（短标题对应多个标题路径）。
- 内部存储/索引异常 → JSON-RPC `-32603 internal_error`，不伪造证据。
