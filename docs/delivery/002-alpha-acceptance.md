# ALPHA-02 验收记录（v0.1.0-alpha Windows x64 便携包）

> 日期：2026-12-26。所有结果均对应本文所列最终 ZIP 与 SHA-256，验收对象为从 ZIP 解压到仓库外带空格目录的程序。未修改用户真实全局配置，未读取私有 `.env`，未提交、推送或发布远端。

## 1. 最终发行包

- 路径：`target/dist/SAG2Agent-MCP-v0.1.0-alpha-win-x64.zip`
- ZIP 大小：6,584,551 bytes；SHA-256：`6886ad5189e404280f2985adc3f69b0400cd1e2578204ec2a56b1022120275e3`
- `sag2agent.exe` 大小：16,399,872 bytes；SHA-256：`e5a1a0147d50876f97255320aa75e79f5157755f83b4131e15a6e89511d9c621`
- 严格白名单（5 个文件）：`sag2agent.exe`、`QUICKSTART.md`、`VERSION.txt`、`THIRD-PARTY-NOTICES.md`、`PORTABLE.txt`；校验清单见 `target/dist/SHA256SUMS.txt`。
- 复现：`cargo build --release -p sag2agent-cli --locked`，将 `target/release/sag2agent.exe` 与 `target/dist/` 下四份文本文件按上表打包为 ZIP，哈希与 `SHA256SUMS.txt` 核对。
- **状态**：本地可复现构建与内部验收完成；GitHub Release 尚未发布，不存在公开下载地址。

## 2. 最短安装与使用流程

1. 解压 ZIP 到任意目录（路径允许空格；包含 `PORTABLE.txt` 时为便携模式）。
2. `.\sag2agent.exe init --host claude --scope project` 生成项目 `.mcp.json`（幂等；冲突需 `--force` 并写 `.bak`）。Codex 用户执行 `codex mcp add sag2agent -- .\sag2agent.exe serve` 或按 `QUICKSTART.md` 配置 `[mcp_servers.sag2agent]`。
3. 在项目中启动 Claude Code / Codex，让 Agent 调用 `query_docs` / `read_doc`。无需 Rust、API Key、手动导入知识库或下载模型；首次查询自动从官方来源按锁定版本采集。

当前源码复核发现，便携模式下 `init` 会强制写入程序同级数据目录，忽略显式路径。需要自定义目录时请在宿主配置中显式指定 `--data-dir <目录> serve`。常规命令的数据目录优先级：`--data-dir` > `SAG2AGENT_DATA_DIR` > 便携模式（exe 同级 `.sag2agent-data`）> 普通安装（`~/.sag2agent`）。便携模式不读取 `HOME`/`USERPROFILE`；普通安装不会因 exe 位置静默切换知识库；不静默迁移、覆盖或删除已有数据。

## 3. 真实宿主开发闭环（最终 ZIP，隔离宿主）

解压目录：`target/alpha02-final`。宿主配置、知识库与密钥环境变量全部隔离；未使用 Mock 模型，未提前提供标准答案，未针对验收问题写特例。两个宿主共用同一空知识库 `target\alpha02-final\.sag2agent-data\knowledge.db`（自动采集 483 篇 tokio 1.40.0 官方文档、9 次检索运行并复用缓存）。

### Claude Code：完整编码闭环通过

- 项目：`target/alpha02-final/claude-clean-task`（`Cargo.toml` 锁定 `tokio = { version = "=1.40.0", features = ["rt-multi-thread", "macros"] }`，有效 `Cargo.lock`）。
- 隔离配置：`CLAUDE_CONFIG_DIR=target/alpha02-final/claude-home-clean`，仅复制真实登录凭据与设置，并移除用户全局 `settings.json` 中的 `hooks`/`enabledPlugins`/`extraKnownMarketplaces`/`statusLine`（用户环境的 rtk/orca/context-mode 钩子会截断工具输出并注入外部上下文）。
- 命令：`claude -p <task> --permission-mode bypassPermissions --mcp-config <project/.mcp.json> --strict-mcp-config --allowedTools mcp__sag2agent__query_docs,mcp__sag2agent__read_doc,Edit,Write,Read,Bash --output-format json --max-turns 24`。
- 结果：RC=0，`subtype=success`，12 turns，$0.419433，`is_error=false`。真实调用 `query_docs(project_root, library="tokio")` 与 `read_doc`，确认版本 `1.40.0`、`version_match=exact`，读取官方 `https://docs.rs/tokio/1.40.0/tokio/task/struct.JoinHandle.html` 与 `task/index.html`；改写 `src/main.rs` 为 `#[tokio::main]` + `tokio::spawn` + `handle.await.expect(...)`；`cargo check --locked` exit 0。原始输出：`target/alpha02-final/claude-clean-coding.json`。

### Codex：完整编码闭环通过

- 项目：`target/alpha02-final/codex-evidence`（相同 tokio 精确版本锁定）。
- 隔离配置：`CODEX_HOME=target/alpha02-final/codex-home-clean`，在 `config.toml` 中注册 `[mcp_servers.sag2agent]` 指向最终 ZIP 的 exe 与 `--data-dir <共享库> serve`。
- 命令：`codex exec --json --skip-git-repo-check -c approval_policy="never" -c sandbox_mode="danger-full-access"`。
- 结果：RC=0，50 行 JSONL，4 次真实 `mcp_tool_call`（`query_docs` + `read_doc`），确认 `1.40.0` 与 `https://docs.rs/tokio/1.40.0/tokio/task/fn.spawn.html`；改写 `src/main.rs` 为 `#[tokio::main]` + `tokio::spawn` + `handle.await?`；`cargo check --locked` exit 0。原始输出：`target/alpha02-final/codex-coding.jsonl`。

## 4. 无模型模式、本地真实模型与无答案

- 基础模式：无 API Key、无 JEV、无本地模型时 `status` 显示 `jev.enabled=false, retrieval_mode=bm25`，两个宿主均在该模式下完成上述闭环。
- 本地真实模型：真实 `tev1:0.8b`（Ollama `http://localhost:11434/v1/systemone`，模型名必须精确为 `tev1:0.8b`）在 ALPHA-01 Codex 最终 ZIP 上以 `SAG2AGENT_JEV_LOCAL_ENDPOINT` 运行，得到 `retrieval_mode=sag2_jev, judgments=339`，官方 `fn.spawn.html` 在结果中且 `cargo check --locked` 通过（原始事件 `target/final-codex-jev-acceptance.jsonl`）。
- 无答案边界：60 题评测中 BM25 与带产品实体门槛的 SAG2+JEV 在 12 道无答案题上假召回均为 1/12；`tev1:0.8b` 对不存在的 `httpx.Client(retry=...)` 会给错误候选更高分（0.327/0.313 vs 正确签名 0.091），因此保留实体门槛，不宣称 0.8B 可独立拒答。详见 `docs/test/eval/results_final_3way.json` 与 `results_final_sag2_gated.json`。
- 语义隔离：TD-02 已修复。`Freshness::Verified` 只来源于显式来源校验/采集元数据，模型检索成功（`sag2_jev`）不会污染时效性；`query.rs::finish_resolved` 恒为 `Unverified`，由 acquisition metadata 覆写。手动导入、自动采集、304 条件复用、刷新失败和 JEV 路径均按此语义执行。

## 5. 本轮修复的根因与证据

1. **便携数据目录（P1）**：`resolve_data_dir` 改为显式参数 > 环境变量 > 便携标记 `PORTABLE.txt` > 普通安装；便携模式不依赖 `HOME`/`USERPROFILE`；`init` 在便携模式下把 `.sag2agent-data` 显式写入宿主配置；新增纯函数与 3 个单测。无 HOME/USERPROFILE 从带空格目录解压运行 `init`/`status` 通过。
2. **HTTP 响应与重试（P1）**：`acquisition/http.rs` 区分 `Timeout` 与一般传输错误，超时首次立即重试（不空等），响应体读取超时与 `TooLarge` 不重试，避免大归档重复下载；保留 304、重定向拒绝、SSRF/DNS 固定、公开地址校验与 64MB 上限；7 个单测通过。真实 docs.rs 11MB ZIP 条件请求返回 304、`outcome=unchanged, freshness=verified, duration_ms=360`。
3. **Cargo workspace 解析**：`acquisition/cargo.rs` 支持省略 `members` 的 `[workspace]`；新增回归 `resolves_virtual_workspace_without_explicit_members`。
4. **Claude Code 失败根因（P1）**：真实证据表明失败来自用户全局 `settings.json` 的钩子/插件注入（rtk/orca/context-mode 截断工具输出、指向外层仓库的 CodeGraph、上下文膨胀导致 `error_max_turns`/`result=None`），并非 MCP 契约或检索缺陷；隔离宿主去掉这些钩子后，同一最终 ZIP 一次收敛。未改用户真实全局配置。
5. **Freshness 语义污染**：修复 TD-02 并同步 `tech-debt/001-known-issues.md`。

## 6. 质量门禁与已知限制

- 全量门禁通过：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（142 passed / 1 ignored）、`cargo build --release --locked -p sag2agent-cli`。
- **限制**：
  1. `init --host codex --scope project` 不受支持（Codex 仅用户级 `config.toml`）；`sync` 只刷新已索引版本。
  2. 0.8B JEV 判别力有限，SAG2+JEV 在 60 题上 P95 5.64s、2.39M 输入 tokens，默认推荐 BM25 / BM25+JEV；不宣称 SAG2+JEV 全面优于 BM25。
  3. 多生态采集覆盖 Cargo/npm/PyPI 精确版本元数据与官方站点；llms.txt/sitemap/Git 版本化文档源、pnpm/yarn/uv/poetry 锁文件完整解析仍属部分完成。
  4. 未在干净物理机验证；所有验收在开发机隔离目录与宿主配置下完成。
  5. 尚未授予开源许可，公开分发前须确认第三方依赖与文档的许可合规。

## 7. 内部试用与公开发行判断

**达到内部 Alpha 试用条件**：最终 ZIP 在真实 Claude Code 与 Codex 上均完成从自动采集官方版本证据到改写代码并 `cargo check --locked` 成功的闭环；无 Rust、无 API Key、解压即用。**尚不具备公开 Pre-release 条件**：需先完成远端同步、许可确认、GitHub Release 与干净机器验收。
