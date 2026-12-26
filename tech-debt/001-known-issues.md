# 已知问题与后续验收

沿用 M1、M2/M3 与 MVP-COMPLETION 的原始编号。优先级描述各项风险，不自动扩大 [ALPHA-01](../tasks/001-alpha-release.md) 的范围。数据与复现条件见 [MVP 验收](../docs/delivery/001-mvp-acceptance.md)。

## 待处理

| 标识 | 风险及依据 | 下一步 |
|---|---|---|
| TD-M3-01 / 02 · P0 远程验收 | 远程服务第二轮返回 HTTP 402。60 题全量对照使用本地模型，无法证明远程质量和费用。 | 取得预算授权后小样本核对计费、限速和模型差异，再决定是否扩大。 |
| TD-02 · P0 来源时效 | 已修复：`application/query.rs` 不再因 JEV 成功而标记 `Freshness::Verified`；`Verified` 仅由自动采集的条件请求/成功发布结果驱动。 | 保持手动导入 (`Unverified`)、自动采集 (`Verified`)、刷新失败 (`Stale`)、快照复用 (`Verified`) 的回归验证。 |
| TD-01 / TD-M3-02 · P1 检索 | 中文术语扩展已有评测，仍有 `py-httpx-006` 中近似参数误召回。 | 用现有题集对比实体判断、中文混合查询与误拒率，保留有答案问题的召回。 |
| TD-03 / TD-04 / TD-M2-04 / 05 · P1 来源覆盖 | npm README 和 PyPI 发行描述可能缺正文。pnpm、Yarn、uv、Poetry 锁格式及版本化 Git、sitemap、llms.txt 等来源覆盖不完整。 | 在 acquisition 和 parser 中按真实失败案例补齐，不能把评测语料构建器当成产品采集实现。 |
| TD-07 / TD-M3-03 · P1 验收 | 已有基线，三法实验 BM25 P95 约 54 ms，高于 50 ms 目标。不同语料与计时口径不能混用。 | [热路径复测](../docs/test/001-retrieval-performance.md)仍超过目标，继续验证增量与并发成本。M5 尚需独立验收和同题竞品对照。 |
| FR-11 · P1 宿主 | Codex 初始化缺少项目作用域。直接修改用户配置有覆盖风险。 | 用隔离用户目录验证配置、冲突和卸载。 |
| TD-09 · P1 便携配置 | `admin.rs::run_init` 在存在 PORTABLE.txt 时覆盖显式数据目录，宿主可能打开另一知识库。 | 复用 CLI 已解析的目录，验证生成的宿主配置。 |
| TD-10 · P2 采集 | `acquisition/http.rs` 读取响应体后才校验状态，错误页可能造成额外等待或掩盖 HTTP 错误。 | 在读取正文前校验状态，保留 304 语义。 |
| TD-05 · P2 版本 | `domain/library.rs` 的版本排序需验证预发布、构建元数据与各生态差异。 | 优先使用精确锁定版本，按真实歧义补齐规则。 |
| TD-08 · P2 章节 | 同一完整标题路径重复时可能合并章节，读取结果只展示包名。 | 在 `find_section_chunks` 核实区间，保留文档和快照标识，契约变更另决。 |
| TD-M2-06 · P2 租约 | SQLite 租约比较依赖统一 UTC Z 格式，进程关闭可能延迟释放。 | 验证 `SyncLeaseGuard` 中断和 TTL 到期后的恢复。 |
| TD-M3-04 · P2 论文适配 | SAG2 的 FTS、词项和预算适配不等于复现论文实验。 | 变更算法时核对原论文与固定语料下的收益。 |

## 已处理的历史项

- TD-06 已纳入分块配置指纹。回归见 `processing_fingerprint_reindexes_documents_when_chunking_changes`。
- TD-M3-05 记录的候选正文截断、单候选超限、清理范围、生态名称、排序索引和上下文裁剪已处理。原记录中对时效标记的结论需按 TD-02 复核。
