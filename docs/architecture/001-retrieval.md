# 检索架构与数据流

M1 的本地文档索引与快照是 M2 自动采集和 M3 多跳检索的共同基础。CLI 组装应用，核心层定义用例和端口，检索与基础设施分别依赖核心层。调用方可观察的字段和错误见 [MCP 契约](../contracts/001-mcp-tools.md)。

## 入口与来源

- 手动导入经 `IngestDocument` 解析和分块，离线查询直接进入本地快照。
- 自动采集由 `sag2agent-infra/src/acquisition/` 实现。项目解析见 `project.rs` 与 `cargo.rs`，缓存、同步租约和快照发布见 `service.rs`。
- Cargo 从 docs.rs 精确版本 ZIP 解析 HTML。npm 从包归档提取 README，PyPI 从发行元数据提取描述。后两者见 `registry_docs.rs`，不能假设包含完整 API 参考。离线评测语料与产品自动采集语料分开。

### Cargo 解析

- 提供 `project_root` 时，解析器先规范化项目根路径，并拒绝越过根目录的 manifest、lockfile 与 symlink 目标；Cargo 解析在 `spawn_blocking` 中执行。
- `Cargo.toml` 表示依赖约束；`Cargo.lock` 给出本次项目解析出的 package/version/source/checksum。依赖别名按 `package = "..."` 还原，workspace 继承依赖通过 workspace 定义解析。
- 工作区或传递依赖存在多个可能版本时，必须由显式包名/版本筛选得到唯一锁定版本；不能把 `^1.2`、`~1.2` 等范围当作精确版本，也不能静默选择。
- 没有 Cargo 根目录时，调用者可以提供 crates.io 包名与精确版本；省略版本或传 `latest` 会查询最新稳定版本。

## 快照与索引

- 来源状态保存 ETag、Last-Modified、最近校验时间、HTTP 状态和错误。304 保留原内容并标记校验成功；内容变化才创建新文档/快照。
- 同步租约用于多进程抑制重复抓取。最近成功校验的本地快照可直接复用；最近失败有短暂退避，失败后仍保留最后有效快照。
- 一批文档的内容、来源关联及 snapshot membership 在事务中发布。新快照保留其他来源的现行文档；同一来源替换时不会将旧 revision 混入新快照。历史快照保持只读，可由 `read_doc` 按 `snapshot_id` 读取。
- `freshness = verified` 表示来源刚完成成功校验或复用了仍在成功校验窗口内的状态；已有旧快照因 refresh 失败而继续服务时为 `stale`；手动导入、无法证明远端状态或部分本地回退时会明确使用 `unverified`。

- 索引文本为 `heading_path + section_title + expand_identifiers(content)`；`expand_identifiers` 对 camelCase 与缩写连写补充拆分词（如 `TaskTracker` → `Task Tracker`），改善技术符号召回。
- 查询词按非字母数字切分、小写化、过滤英文停用词、去重并限制最多 16 项，构造 `"t1" OR "t2"` 的 FTS5 MATCH 表达式。
- `bm25(chunks_fts, 2.0, 3.0, 1.0)` 对标题路径、章节标题与正文加权；结果限定在解析出的单一快照内，保证版本隔离。

查询词项、驼峰拆分与 CJK 范围在 `core/src/domain/text.rs` 统一维护。评测中 `bm25_plain` 仅关闭术语表扩展。需要检查显式实体时，产品和评测共用 `evidence_sufficient`，检查前五条命中的标题和正文。是否启用该检查取决于检索路径。

## 隔离与资源限制

- `SqliteStore` 仅持有数据库路径，每次操作建立独立连接，避免跨线程共享 `Connection`；连接启用 WAL、`synchronous=NORMAL`、`foreign_keys=ON`、`busy_timeout=5000`。
- MCP 工具处理器通过 `tokio::task::spawn_blocking` 执行 SQLite 操作，不阻塞异步运行时工作线程。
- 单文档上限 `MAX_DOCUMENT_BYTES = 5 MiB`：CLI 在读取文件内容前先检查 `metadata` 文件大小并拒绝非普通文件，超限时在读入内存前失败；应用用例层再次校验字节数。
- HTML 解析前用非递归遍历检查 DOM 嵌套深度，超过 200 层返回解析错误，防止 `htmd` 递归遍历导致栈溢出。
- 分块围栏识别遵循 CommonMark 前导空格（≤3 空格）与反引号信息串规则，避免缩进代码或行内三反引号把后续正文吞成代码块。
- 单次查询词项最多 16 个；查询用例的证据条数上限限制在 `1..=50`（默认 8）；CLI `search --limit` 超出 `1..=50` 直接报错。

- 文档采集与远程 JEV endpoint 均限定 HTTPS；HTTP 客户端禁用代理和重定向，解析并固定公开 DNS 地址，拒绝 loopback、私网、link-local、CGNAT 及云 metadata 等非公开地址。
- 连接、DNS、整体请求、响应体、归档大小、页面数量和解压后条目大小均有边界；重复抓取有并发上限、有限重试和同步 lease。
- docs.rs ZIP 文件名与 MIME、归档路径、解压条目和页面类型均需验证；网页正文作为不可信文档内容解析，不执行其中指令。
- JEV adapter 只接受公开 HTTPS 文档来源，拒绝本地文件、私网地址和非 HTTPS 来源。远程 JEV 默认关闭。显式启用后，会把当前问题与选中的公开文档证据发送给配置的 provider；不要在问题中放入不应离开本机的内容。

## 证据判断

检索过程是首轮 BM25、词项激活与扩展、逐词候选检索、轮询合并、上下文与候选重评分、最终重排。命中来源和 snapshot identity 不变；JEV 分数只影响候选排序，不覆盖原始文档内容。分块目标为 1000 字符、上限 1200 字符，并在普通正文分块间重叠一个完整句子。

`EvidenceJudge` 由 `SystemOneNoulJudge` 适配。远程模式显式开启，使用授权的 API key。本地模式通过 `SAG2AGENT_JEV_LOCAL_ENDPOINT` 指向回环地址，不使用远程凭据。检索轮数、候选和判断预算见 `sag2agent-retrieval/src/sag2.rs` 的 `Sag2Config`。已取得 JEV 排序后中断可保留部分结果，须结合状态判别。模型评分不能替代来源校验。

算法依据见 [SAG2 论文](../paper/SAG2论文.pdf) 和[实现核对记录](../research/001-implementation-notes.md)。
