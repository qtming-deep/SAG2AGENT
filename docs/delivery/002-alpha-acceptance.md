# ALPHA-01 验收记录（v0.1.0-alpha Windows x64 便携包）

> 日期：2026-12-26。所有结果均对应本文所列最终 ZIP 与 SHA-256；仅在开发机隔离目录完成，不代表干净机器验收。

## 1. 最终发行包

- 路径：`D:\Code\qinhuijian\SAG2Agent\target\dist\SAG2Agent-MCP-v0.1.0-alpha-win-x64.zip`
- SHA-256：`14aa681891600df109a38e896f032c1c41f3a83e5c796eac2fe374ce78785206`
- 二进制：`sag2agent.exe`（16,380,416 bytes），SHA-256 `d05fc024a337e9555a900c847a648555c238d015f7979fe823a22db5070b539e`
- 文件清单：`sag2agent.exe`、`QUICKSTART.md`、`VERSION.txt`、`THIRD-PARTY-NOTICES.md`
- 复现：`cargo build --release -p sag2agent-cli --locked`，将 `target/release/sag2agent.exe` 与 `target/dist/` 下三份文本文件按上表打包为 ZIP，`sha256sum` 与 `target/dist/SHA256SUMS.txt` 核对。

## 2. 最快试用（按包内 QUICKSTART.md）

解压到任意目录（允许空格），在解压目录执行：

```powershell
.\sag2agent.exe init --host claude --scope project
```

Claude Code 在该目录启动后即可调用 `query_docs`/`read_doc`。Codex 用户运行 `codex mcp add sag2agent -- ./sag2agent.exe serve` 或按 `QUICKSTART.md` 手动配置。默认无需 Rust、API Key 或手动导入知识库；首次查询自动从官方来源采集。

## 3. 真实宿主验收（最终 ZIP，仓库外带空格目录）

解压目录：`C:\Users\qtm\AlphaAcceptance\SAG2 Agent Release v0.1.0-alpha`。宿主配置与知识库全部隔离，环境变量剔除了 `SAG2AGENT_*` 与密钥类变量；未修改用户真实全局配置，未读取私有 `.env`。

### Codex：完整编码闭环通过

- 项目：`C:\Users\qtm\AlphaAcceptance\SAG2 Agent Release v0.1.0-alpha\alpha-codex-task`（Cargo.lock 锁定 tokio 1.40.0）。
- 隔离配置：`CODEX_HOME=C:\Users\qtm\AlphaAcceptance\alpha-final-codex-home`，知识库 `C:\Users\qtm\AlphaAcceptance\alpha-final-codex-db`。
- 命令：`codex exec --json --skip-git-repo-check -c approval_policy='never' -c sandbox_mode='danger-full-access' -c mcp_servers.sag2agent.command=... -c mcp_servers.sag2agent.args=[...]`，原始事件 `target/final-codex-acceptance.jsonl`。
- 结果：RC=0，82.7s。真实调用 `query_docs` 与 `read_doc`，确认版本 `1.40.0`，官方来源 `https://docs.rs/tokio/1.40.0/tokio/task/fn.spawn.html`；将 `src/main.rs` 改为 `#[tokio::main]` + `tokio::spawn` + `task.await`；`cargo check --locked` 通过（exit 0）。

### Claude Code：真实 MCP 调用与自动采集通过，编码闭环未通过

- 项目：`C:\Users\qtm\AlphaAcceptance\SAG2 Agent Release v0.1.0-alpha\alpha-claude-task`（有效 Cargo.lock）。
- 知识库：`C:\Users\qtm\AlphaAcceptance\alpha-claude-final-db`，首次查询从空库自动采集 tokio 1.40.0 的 483 篇官方文档、9489 chunks。
- 结果：`claude -p --permission-mode bypassPermissions --mcp-config <.mcp.json> --strict-mcp-config --allowedTools mcp__sag2agent__query_docs --model claude-haiku-4-5 --max-turns 30`，RC=0，`subtype=success`，29 turns，$0.2482；真实调用 `query_docs`，`status=success, version_match=exact, freshness=verified`，证据 URL 含 `https://docs.rs/tokio/1.40.0/tokio/task/index.html`（原始输出 `target/final-claude-query.json`）。
- 受阻：同环境继续编码与 `read_doc` 任务多次返回 `subtype=error_max_turns` 且 `result=None`（宿主输出 `unrecognized_model` 告警与 context-mode 钩子截断输出），`src/main.rs` 未修改。证据 `target/final-claude-acceptance.json`、`target/final-claude-read.json`。因此不宣称最终 ZIP 已通过 Claude Code 完整编码验收。

## 4. 本地真实模型、降级与无答案

- 本地模型：真实调用 `tev1:0.8b`（`GET http://localhost:11434/api/tags` 确认 `tev1:0.8b`，Q8_0，772.85M；`POST http://localhost:11434/v1/systemone` 需精确模型名 `tev1:0.8b`，`model:"tev1"` 返回 404）。最终 ZIP 在 Codex 中以 `SAG2AGENT_JEV_LOCAL_ENDPOINT=http://localhost:11434/v1/systemone` 与 `SAG2AGENT_JEV_MODEL=tev1:0.8b` 运行，得到 `retrieval_mode=sag2_jev, judgments=339`，官方 `fn.spawn.html` 在结果中，`cargo check --locked` 通过（原始事件 `target/final-codex-jev-acceptance.jsonl`）。
- 降级：未配置 JEV 时 `status` 显示 `jev.enabled=false, retrieval_mode=bm25`；同一宿主中无效模型配置会在会话内降级为 BM25 并如实报告，未伪造完整 SAG2。
- 无答案与 0.8B 边界：60 题评测中 BM25 与带产品实体门槛的 SAG2+JEV 无答案假召回均为 1/12；实测 `tev1:0.8b` 对 `httpx.Client(retry=...)`（不存在）会给错误候选更高分（0.327/0.313 vs 正确签名 0.091），因此保留显式实体门槛，不宣称 0.8B 可独立拒答。评测结果见 `docs/test/eval/results_final_3way.json` 与 `results_final_sag2_gated.json`。

## 5. 安装、卸载与故障修复

- 安装：`init --host claude --scope project` 幂等创建 `.mcp.json`，重复执行为 `unchanged`，冲突需 `--force` 并写 `.bak`；路径含空格时 `command`/`args` 正确指向解压目录 exe 与 `.sag2agent-data`。
- 卸载：删除解压目录、项目 `.mcp.json` 中的 `sag2agent` 条目及 `.sag2agent-data`；`clean` 默认 dry-run 预览，保护当前与证据引用快照。
- 交付阻断修复：首次 Codex 自动采集 docs.rs 11MB ZIP 时发生流式读取中断（HTTPS request failed）；`crates/sag2agent-infra/src/acquisition/http.rs` 将超时 30s→60s 并对响应体读取传输错误增加一次重试，随后重新构建、重新打包并对最终 ZIP 复验通过。

## 6. 质量门禁与尚存限制

- 全量门禁通过：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（139 passed / 1 ignored）。
- **限制与阻塞**：
  1. Claude Code 在最终 ZIP 上未能完成自动改为 Tokio 代码并 `cargo check` 的闭环，宿主侧出现 `error_max_turns`/`unrecognized_model`；已完成真实 `query_docs` 与空库自动采集，但完整编码链仅 Codex 在最终 ZIP 上证明。
  2. `init --host codex --scope project` 不受支持，仅支持 `--scope user --yes` 或手动配置；`sync` 仅刷新已索引版本，首次使用前需先查询。
  3. 0.8B JEV 判别力有限，SAG2+JEV 在 60 题上 P95 5.64s、2.39M 输入 tokens，默认推荐 BM25 / BM25+JEV；不宣称 SAG2+JEV 全面优于 BM25。
  4. 多生态采集以 Cargo/npm/PyPI 精确版本元数据及官方站点为主，llms.txt/sitemap/Git 版本化文档源、pnpm/yarn/uv/poetry 锁文件完整解析仍属部分完成。
  5. 未验证干净机器（仅在开发机隔离目录与宿主配置下验收）。

## 7. 内部试用结论

**可供内部试用（Codex 路径完整通过，Claude Code 路径部分受阻）**。最终 ZIP 已实现零 Rust、零 API Key、解压即用、空库自动采集官方版本证据，并帮助 Codex 在真实项目中写出可编译的 Tokio 代码；Claude Code 的真实 MCP 调用与采集可用，但本次宿主自动编码未收敛，需在正式对外发布前解决宿主侧稳定性与上述限制。
