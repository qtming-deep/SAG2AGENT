# 系统级性能优化实证（2026-12-26）

## 根因与实验方法

运行环境：Windows-11 10.0.26300-SP0，AMD64 16 核，rustc 1.99.1，release 二进制 `target/release/sag2agent.exe`，语料 `target/perf-data/knowledge.db`（208,789,504 字节，1,954 文档，50,332 分块，9 个精确版本快照），60 题查询池，120 次 MCP stdio `query_docs` 往返。

先用受控实验拆开问题：把 `sources.last_checked_at` 重置到当前 UTC，隔离 15 分钟重验证触发的真实 HTTPS 条件请求。结果显示早期观测到的 755.6ms P95 / 10141.5ms 最大值主要由前台网络重验证造成，而非 FTS5。SQL 层剖析（`EXPLAIN QUERY PLAN`）表明 `chunks_fts MATCH ?1 AND sd.snapshot_id=?2 ORDER BY bm25(...)` 会对全部匹配行计分并排序，匹配 12k–22k 行时单次 ~26ms；纯 FTS5 `bm25()` 排序 9.9ms，回表与快照过滤额外约 17ms。每查询新建 SQLite 连接 + PRAGMA 约 2–3ms，热连接复用可消除这部分开销。

尝试过但**拒绝**的方案：
- 按 snapshot 分区 FTS5 表：单次查询从 27.3ms 降到 16.3ms，但 FTS5 `bm25()` 的 IDF 分母随分区改变，排名不等价（同一查询 top3 完全不同），会破坏检索质量。
- 按文档频率硬删高频查询词：df<5000 可从 p50 15.7ms 降到 9.4ms，但会删除 `tokio`、`serde`、`axum` 等库名与关键术语，伤害召回。

## 已实施的系统级优化

1. **SQLite 热只读连接复用**（`crates/sag2agent-infra/src/sqlite/mod.rs`）：`SqliteStore` 增加 `reader: Arc<OnceLock<Mutex<Connection>>>` 与 `with_read_connection()`，只读查询复用共享连接，写路径仍独立连接，保持 WAL 跨进程安全。
2. **页缓存与 mmap PRAGMA**（同文件 `connect()` 与只读连接）：`PRAGMA mmap_size=268435456; PRAGMA cache_size=-8192; PRAGMA temp_store=MEMORY;`，减少重复读取。
3. **BM25 查询 CTE 延迟元数据读取**（`crates/sag2agent-infra/src/sqlite/index.rs`）：先在 `chunks_fts` 中排序并 LIMIT，再回表取标题、正文与 source_url；`term_statistics`/`corpus_titles` 同时切换到热只读连接。 内外层都按分数、稳定分块 ID 排序，避免同分候选在截断时变化。
4. **合并 MCP BM25 路径**（`crates/sag2agent-cli/src/mcp.rs`）：`complete_bm25_query()` 在单次 `spawn_blocking` 内完成检索、证据组装与审计记录。
5. **后台条件重验证（stale-while-revalidate）**（`crates/sag2agent-infra/src/acquisition/service.rs`）：已索引快照超过 15 分钟重验证周期 + 30 秒宽限后，前台立即返回本地快照并标 `Freshness::Unverified`，同一 MCP 服务按来源去重，最多同时重验三个来源，满载时延后至后续请求；未索引/首次采集与显式 `sync` 仍同步完成。

## 量化结果

### 新鲜来源

| 版本 | P50 | Mean | P95 | P99 | Max | 查询后 RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 优化前受控基线 | 56.66ms | 61.01ms | 98.66ms | 112.03ms | 120.74ms | 10.94MB |
| 仅 CTE + PRAGMA + 路径合并 | 56.68ms | 58.82ms | 94.60ms | 101.57ms | 129.52ms | 11.11MB |
| 修复后（热连接，8 MB 缓存） | 35.78ms | 37.38ms | 56.89ms | 62.88ms | 67.55ms | 39.79MB |

复测使用数据库副本，将检查时间设为一分钟前。相对受控基线，P95 降低约 42.3%。

### 过期来源

| 版本 | P50 | Mean | P95 | P99 | Max | 查询后 RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 原始未控基线（真实过期来源） | 41.31ms | 207.73ms | 755.63ms | 3593.29ms | 10141.53ms | 29.04MB |
| 修复后（SWR，检查时间设为一小时前） | 37.38ms | 38.74ms | 59.15ms | 65.89ms | 70.58ms | 48.37MB |

使用 tests/e2e/perf_bench.py 的 measure_mcp_queries 复测。两组各 120 次 BM25 查询，均为 96 次成功、24 次证据不足，另各执行 30 次 read_doc。原始过期基线受网络状态影响，仅供参考。

### BM25 排序一致性

按 rowid 打破平局曾导致 6 题顺序变化，其中 rust-axum-002 的前十条成员变化。恢复稳定 ID 后，[复测](eval/results_bm25_optimized.json)与[原始基线](eval/results_final_3way.json)的 60 题快照、命中列表、顺序与分数全部一致，零错误。R@5 0.8125，R@10 0.8750，MRR 0.6229，P@5 0.2167，NDCG@5 0.6393，NDCG@10 0.6699，无答案假召回 1/12。

### 工程门禁

`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（143 passed，另单独运行的联网测试通过）与 release 构建全部通过。

## 已知限制

- 两组 P95 仍超过 50ms 目标。过期组查询后 RSS 接近 50MB，扩大语料时需复测。
- 后台并发限制适用于单个 MCP 服务实例，跨进程仍依赖 SQLite 租约。
- 后台重验证失败时当前查询返回 `Unverified`，后续查询在 30 秒失败重试窗口内返回 `Stale`，符合既有新鲜度契约。
- 修复前的宿主场景 H 中 Codex 通过，Claude 隔离环境未登录。本轮未重新执行 H。
