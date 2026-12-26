# SAG2Agent-MCP MVP 交付报告

> 2026-12-26 交接说明。下文记录上一阶段的开发与验证。新任务 [ALPHA-01](../../tasks/001-alpha-release.md) 将从解压后的候选包验证实际开发流程，本报告不代表该包已通过验收。

## 1. 本地真实 JEV 模型实测结论（Ollama `tev1:0.8b`）

按用户要求直接使用本机已下载模型，实测事实：

- `GET http://localhost:11434/api/tags`：`tev1:0.8b`（833,606,657 bytes，Q8_0，qwen35 family，772.85M 参数，context 262,144，capabilities `["decision"]`）。
- `POST http://localhost:11434/v1/systemone` 使用精确模型名 `tev1:0.8b` 返回 HTTP 200，`"model":"tev1:0.8b"`，`answers` 为 `{"<key>":{"type":"noul","noul":<0..1>}}`，`usage` 为 `{"input_tokens":N,"output_tokens":0}`；`model:"tev1"` 返回 404 `model 'tev1' not found`。请求体 >64KiB 返回 HTTP 413。
- 无 API key、无 Authorization 头。适配器新增 `SystemOneNoulJudge::new_local(endpoint, model)`（允许 http/localhost、pin 到 127.0.0.1 端口、no_proxy、无重定向）和 `SAG2AGENT_JEV_LOCAL_ENDPOINT` 环境变量；本地模式无需 `SAG2AGENT_JEV_ENABLED=true`，远程调用成本为 **0**。
- 真实 prompt 实验：候选正文必须逐条放入 `instructions.candidate_passage`；把候选只放入 `state` 会让 0.8B 模型给多候选几乎相同分数。官方长 `criterion` 判别力明显优于短 prompt。单批 4–8 候选约 2.2–2.5s（与 context 大小关系不大）。
- 能力边界实测：对 `httpx 0.27.0` 中并不存在的 `httpx.Client(retry=...)` 参数，正确 `Client.__init__` 签名得 0.091，而错误 `HTTPTransport(retries=0)` 得 0.327、`Client(retry=0)` 得 0.313。**0.8B 不能独立承担无答案拒答**，产品必须保留显式实体充分性门槛或要求更高能力模型。
- **真实 E2E 场景 F**：`tests/e2e/e2e_scenarios.py` 优先探测本机 `tev1:0.8b`，本地可用时设置 local endpoint，通过 Release 二进制 + stdio MCP 实测 `status=success, complete=true, retrieval_mode=sag2_jev, judgments=8, model_requests=1, input_tokens=3798, 1940.0ms`；BM25 对照 31.0ms，top URL 共享（`docs/test/e2e_results.json`）。

## 2. 质量门禁与关键工程修复

- 最终门禁：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（**139 passed / 1 ignored**，11 suites）、`cargo build --release --locked` 全部通过。
- 该阶段修复的主要问题如下。
  - **SAG2 核心算法偏差**：`retrieve_terms` 原先对同一 OR 表达式重复执行 N 次，现按论文/官方实现为每个扩展词单独 `({ranking}) AND "{term}"` 查询、排除已访问块后 rank-interleave；修复多词项 `tf=0`；同轮标题缓存复用；Noul 请求对齐官方 `state` 字符串与结构化 `instructions`/`criteria`；后续轮失败保留 `partial_sag2` 而非丢弃 JEV 进展；`model_requests` 计入适配器内部分批。
  - **JEV 适配器**：8 题/批、64KiB/12k token 估算双预算动态拆批、重试与幂等键、移除逐候选 URL DNS 校验（`validate_request_shape` 保留同步校验）；修复 `fit_question_to_service_limit` 误清空 passage、单超大候选拖垮整批、`build_state` 超预算整体失败。
  - **解析与分块质量**：修复 rustdoc `<details class="toggle top-doc">` 整块正文被误删导致 22/67 gold 缺失的严重回归；修复 YAML frontmatter 污染标题、多个 `<main>`/`<article>` 仅取首个；分块器升级至 `chunker-v3`，gold 覆盖从 45/67 提升到 67/67（chunk 全覆盖 100%）。
  - **跨生态采集**：npm/PyPI 精确版本元数据与 README/描述采集、条件请求 304 正确识别为 `outcome=unchanged, freshness=verified`；MCP 自动采集不再硬编码 crates.io。
  - **维护与安全**：`clean` 预览/删除孤儿条件统一；`query.rs` freshness 与跨生态库名标准化修复；输出 JSON Schema 移除宿主不识别的 `uint`/`uint64` format；E2E 脚本隔离宿主配置目录并剔除含密钥环境变量，已删除曾落在 `target/e2e-run/` 的真实凭据副本。

## 3. 检索质量实测（60 题独立标注集，本地 `tev1:0.8b`）

语料：`tests/eval/build_corpus.py` 生成的 9 个版本固定官方库、1,141 文档、28,350 chunks（`target/eval-corpus/manifest.json`）；gold 67 条全部在对应快照 chunk 中出现（`chunk_coverage_rate=1.0`）。题目分布：Rust 18 / Python 18 / JS/TS 24；可答 48 / 不可答 12；dev 37 / test 23。相关性判定：`source_url` 规范化匹配且 chunk 正文（去 markdown 标记/链接目标、折叠空白）包含 `must_contain`。三法同库同题、0 错误，完整明细见 `docs/test/eval/results_final_3way.json`。

| 模式 | Recall@5 | Recall@10 | P@5 | MRR | NDCG@5 | NDCG@10 | 无答案假召回 | 版本匹配/可追溯 | fallback | P50/P95 延迟 | JEV 判断 / HTTP 请求 / 输入 tokens |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| A BM25（默认，含显式实体门槛） | 0.8125 | 0.8750 | 0.2167 | 0.6229 | 0.6393 | 0.6699 | 0.0833 | 1.0 / 1.0 | 0.0 | 23.0 / 54.0ms | 0 / 0 / 0 |
| A' BM25（关闭中文术语表消融） | 0.7708 | 0.8125 | 0.2125 | 0.6238 | — | 0.6360 | 0.0833 | 1.0 / 1.0 | 0.0 | — / 49.3ms | 0 / 0 / 0 |
| B BM25+JEV 重排（8 候选） | **0.8542** | 0.8750 | **0.2333** | **0.7344** | **0.7434** | **0.7520** | 0.0833 | 1.0 / 1.0 | 0.0 | 283.6 / 347.0ms | 384 / 48 / 188,747 |
| C SAG2+JEV（12 候选 / 36 判断 / 1 轮扩展，无实体门槛） | 0.8021 | **0.9063** | 0.2083 | 0.7089 | 0.6830 | 0.7240 | 1.0000 | 1.0 / 1.0 | 0.0167 | 2242.4 / 3540.0ms | 1761 / 294 / 2,391,995 |
| C' SAG2+JEV + 产品实体门槛（`results_final_sag2_gated.json`） | 0.8125 | 0.9167 | 0.2125 | 0.7056 | 0.6860 | 0.7271 | 0.0833 | 1.0 / 1.0 | 0.0167 | 2679.4 / 5644.4ms | 1764 / 295 / 2,394,683 |

- **数据事实**：B 相对 A 的 MRR +0.1115、NDCG@10 +0.0821、Recall@5 +0.0417，延迟从 54ms 增至 347ms；C' 相对 A 的 Recall@10 +0.0417、中文 R@10 1.0000 vs 0.8333 / 中文 MRR 0.7611 vs 0.5694，但需 295 次本地模型请求、约 2.39M 输入 tokens、P95 5.64s；B 在英文与混合题上更稳，C 在中文召回上更强。按远程等价 $1.30/1M 输入 tokens 折算，C' 约 $3.11/60 题（本地 `tev1:0.8b` 实际 $0），远程商业模型成本与此量级相当或更高。
- **0.8B 局限**：C 无实体门槛时无答案假召回 12/12（0.8B 把近似 API 误判为相关）；保留产品门槛后降至 1/12，但唯一剩余误判仍是 `py-httpx-006`。因此**不宣称 0.8B SAG2+JEV 全面优于 BM25**；推荐 BM25 作为默认热路径，BM25+JEV 用于精准排序，SAG2+JEV 用于中文/多跳深度检索并受预算约束。
- 中文消融（同一快照）：ZH Recall@10 由 0.7333 提升到 0.9000、MRR 由 0.5389 提升到 0.6360（BM25 路径）；EN Recall@10 0.8846 与消融持平；mixed Recall@10 0.9286。术语表仅对含中文提问生效。
- dev/test 无异常回流：dev（37 题）R@10 0.8636 / MRR 0.5753；test（23 题）R@10 0.9667 / MRR 0.7944。

## 4. 性能与可靠性实测

`docs/test/perf_results.json`（Release 二进制 16.3MB，98MB 数据库，813 文档 / 21,982 chunks，Windows-11 AMD64 16 核，rustc 1.99.1）：

| 指标 | 目标 | 实测 | 结论 |
|---|---:|---:|---|
| MCP `query_docs` 热 BM25 P95 | ≤50ms | 47.695ms（n=120，mean 32.62，p50 31.99，p99 51.75） | 达标（P99 略高） |
| MCP `read_doc` P95 | — | 3.289ms（n=30） | 实测 |
| `status` 冷启动 P95 | ≤200ms | 17.847ms（n=12） | 达标 |
| `serve` 初始化冷启动 P95 | ≤200ms | 102.146ms（n=8，median 24.551） | 达标 |
| 空闲 RSS | ≤50MB | 8.43MB（after_initialize / after_3s_idle） | 达标 |
| 证据可追溯率 | 100% | 1.0 | 达标 |
| SAG2+JEV 路径延迟 | — | 2.58s（8 判断）/ 175.8s（32 判断） | 实测，未设 NFR 门禁 |

故障工程：离线无缓存如实 NoEvidence、离线有缓存降级、陈旧同步/查询提示、缺失远端、并发与多进程锁竞争、条件请求 304、更新失败保留最后有效快照均有自动化/E2E 证据（`docs/test/e2e_results.json` A–H 全 ok）。

## 5. E2E A–H 真实闭环（Release 二进制 + stdio MCP）

证据文件：`docs/test/e2e_results.json`。八项场景全部 `ok=true`：

- **A 首次使用**：空数据目录启动后自动采集 tokio 1.40.0，返回版本正确证据；**B 重复查询**：复用快照且 `last_checked_at` 未变；**C 版本差异**：同项目不同版本（1.40.0 vs 1.38.x）证据快照严格隔离；**D 跨生态**：Python 与 JS/TS 自动采集并检索；**E 真实故障**：离线/陈旧/缺失/304 与 doctor 诊断；**F 真实 SAG2+JEV**：见 §1；**G 证据不足诚实反馈**：零命中/缺文档/错误快照/仅词汇重叠均不伪造完整证据；**H 真实宿主**：隔离 `CLAUDE_CONFIG_DIR` 与 `CODEX_HOME` 下，Claude Code（`bypassPermissions`, 10 turns, $0.31972, 30.3s, `retrieval_runs` 34→35）与 Codex（`approval_policy=never`, 41.2s, `retrieval_runs` 35→36, 4 个 MCP 事件）均通过真实 MCP 回答 `tokio 1.40.0` + `tokio::task::spawn` 与 `https://docs.rs/tokio/1.40.0/tokio/task/fn.spawn.html`，并区分父 workspace 1.55.0。

## 6. 阶段映射与证据

- **M1**（本地最小检索闭环）。真实二进制导入 Tokio 1.40.0、1.41.0 和 Axum 0.8.0，分别产生 9、9、6 块。重复导入返回 unchanged，快照不变。两个工具的原文读取与错误语义见 [MCP 契约](../contracts/001-mcp-tools.md)。
- **M2/M3**（自动采集与检索）。首次 Cargo.lock → docs.rs 演示解析 Tokio 1.55.0，首条 `doc_b0feb1d83c67f813e3ea2e11`，快照 `snap_255e12a63a323d635300601f`。读取 [JoinSet 原文](https://docs.rs/tokio/1.55.0/tokio/task/join_set/struct.JoinSet.html) 得到 85 个章节。该次演示仅使用 BM25。
- **MVP-COMPLETION**（跨生态与真实模型）。上文汇总任务和执行日志的结论。保留[三法逐题结果](../test/eval/results_final_3way.json)、[加实体门槛的 SAG2](../test/eval/results_final_sag2_gated.json)、[采集](../test/fresh_acquisition.json)、[性能](../test/perf_results.json)、[宿主与工具](../test/e2e_results.json)和[远程配额失败样本](../test/f_quota_exhaustion_run.json)。旧 BM25 全量与 dev/test 分拆是门槛调整前的消融记录，不能与当前三法直接混算。
- 遗留工作按原编号汇总在[技术债](../../tech-debt/001-known-issues.md)。验收遵循 [ADR-015](../adr/001-validation-strategy.md)。
