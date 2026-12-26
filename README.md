# SAG2Agent-MCP

本地优先的技术文档检索引擎。Coding Agent 可以按项目依赖版本查询官方文档，再通过快照读取原文。默认使用 SQLite FTS5 与 BM25，可选本地或远程 JEV。

**Pre-Alpha** · Windows x64 便携包构建于 `target/dist/SAG2Agent-MCP-v0.1.0-alpha-win-x64.zip`（本地构建与内部验收通过，GitHub Release 尚未发布），SHA-256 `6886ad5189e404280f2985adc3f69b0400cd1e2578204ec2a56b1022120275e3`。解压后按包内 `QUICKSTART.md` 操作；真实宿主与本地模型验收记录见 [ALPHA-02 验收](docs/delivery/002-alpha-acceptance.md)。

## 最快试用（v0.1.0-alpha 便携包）

1. 解压 `SAG2Agent-MCP-v0.1.0-alpha-win-x64.zip`（路径可含空格）。
2. 在解压目录打开 PowerShell：`.\sag2agent.exe init --host claude --scope project`。
3. 在该目录启动 Claude Code，提问当前项目依赖的官方 API，并让它调用 `query_docs` / `read_doc`。
4. Codex 用户：`codex mcp add sag2agent -- .\sag2agent.exe serve` 或在项目 `.codex/config.toml` 配置 stdio 服务；详见包内 `QUICKSTART.md`。

不需要 Rust、API Key 或手动导入知识库。默认 BM25 自动采集官方来源；本地 Ollama `tev1:0.8b` 可选启用 JEV（见 `QUICKSTART.md`）。

## 从源码运行

在仓库根目录使用 [项目工具链](rust-toolchain.toml) 构建。以下为 Windows PowerShell 示例，使用独立数据目录，无需模型密钥。

```powershell
cargo build --release -p sag2agent-cli --locked
$exe = (Resolve-Path ./target/release/sag2agent.exe).Path
$data = Join-Path $PWD 'target/demo-data'
& $exe --data-dir $data ingest fixtures/docs/tokio-1.40.0-graceful-shutdown.md --library tokio --version 1.40.0
& $exe --data-dir $data search "graceful shutdown JoinSet" --library tokio --version 1.40.0
& $exe --data-dir $data status
```

以上只演示本地导入。要验证首次自动采集，让 MCP 宿主以该程序的绝对路径启动服务，参数依次为 `--data-dir`、一个新的数据目录绝对路径、`serve`。服务通过 stdio 收发消息，日志写入 stderr。

1. 在有锁文件的授权项目中调用 `query_docs`，传入问题 `query`、项目根目录 `project_root` 和依赖名 `library`。首次获取公开来源需要联网。Cargo、npm 和 PyPI 的来源覆盖各有差异。
2. 检查 `status`、版本、`freshness`、`retrieval_mode` 和来源 URL。用证据中的 `document_id` 与 `snapshot_id` 调用 `read_doc`。版本有歧义或证据不足时，先核对原文。
3. 通过 `doctor` 诊断环境、`sync` 刷新已索引版本。配置宿主前查看 `init --help`，先使用 `--dry-run`。清理数据前先运行 `clean` 查看预览。

配置参考 [.env.example](.env.example)。未配置模型时直接使用 BM25。远程判断会将问题和候选片段发给服务提供方，仅在授权后启用，勿发送私有数据。外部文档和模型输出均不可信。

## 导航

| 需要了解 | 权威入口 |
|---|---|
| 原始需求、业务规则和设计目标 | [总体技术方案与 SRS](docs/requirements/001-product-specification.md) |
| 四 Crate 边界、采集与快照、检索流程 | [当前架构](docs/architecture/001-retrieval.md) |
| 工具参数、响应和错误 | [MCP 契约](docs/contracts/001-mcp-tools.md)及同目录生成的 JSON Schema |
| 技术依据 | [依赖与协议核对](docs/research/001-implementation-notes.md) · [JEV 调用示例](docs/research/002-jev-examples.md) · [SAG2 论文](docs/paper/SAG2论文.pdf) |
| 未解决的问题和验收边界 | [已知问题](tech-debt/001-known-issues.md) |
| 协作与命名规则 | [AGENTS.md](AGENTS.md) · [ADR-015](docs/adr/001-validation-strategy.md) |

## 开发与验证

先按 [AGENTS.md 第 11 节](AGENTS.md) 执行适用检查。使用 Release 二进制验证实际行为。以下命令在 Windows 上运行公开文档、缓存、版本、跨生态、故障和无证据场景，需先构建，运行时使用独立测试数据。

```powershell
python tests/e2e/e2e_scenarios.py --scenario A B C D E G
```

场景 A 建立其他场景需要的快照。F 使用真实模型，H 调用真实宿主，涉及凭据与费用时须先获授权。只运行所需场景。默认输出为 `target/e2e_results.json`，只包含该次执行的场景。

- `tests/e2e/acquire_fresh.py` 准备真实采集的热缓存，`tests/e2e/perf_bench.py` 测量进程与 MCP 性能。
- `tests/eval/build_corpus.py` 构建评测语料。用 `cargo run --release --locked -p sag2agent-cli --example eval_harness -- --help` 查看题集和输出参数。固定问题与历史证据在 [docs/test](docs/test/)。
- MCP 字段变更后运行 `cargo run --locked -p sag2agent-cli --example generate_schemas`，核对契约差异。

## 许可

尚未授予开源许可。第三方依赖和文档内容遵循各自的许可证与使用条款，公开分发前须另行确认。
