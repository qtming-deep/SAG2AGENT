//! `query_docs` 用例：版本约束解析、快照内 `BM25` 检索与可追溯证据组装。

use crate::domain::library::{Ecosystem, ExactVersion, LibraryId, select_latest_version};
use crate::domain::retrieval::{
    EvidenceItem, Freshness, QueryRequest, QueryResponse, QueryStatus, RetrievalMetrics,
    RetrievalMode, VersionMatch,
};
use crate::error::{DomainError, QueryError, RetrievalError, StoreError};
use crate::ports::repository::{
    EvidenceRecord, KnowledgeRepository, LibraryLookup, RetrievalRecord, VersionEntry,
};
use crate::ports::retrieval::{CandidateRetriever, RetrievalExecution};
use crate::ports::runtime::{Clock, IdGenerator};

use crate::domain::text::{focus_core, focus_terms};

/// 显式实体覆盖率门槛：top 证据集须覆盖至少 2/3 的问题显式 API/选项实体，
/// 才认为「索引中确实存在被问及的具体对象」，否则判为证据不足。
const FOCUS_CHECK_DEPTH: usize = 5;

/// 单次查询默认最多返回的证据条数。
pub const MAX_EVIDENCE_ITEMS: usize = 8;
/// 单次查询允许返回的证据条数上限。
pub const MAX_EVIDENCE_LIMIT: usize = 50;

/// 查询解析后、执行候选检索前的确定计划。
#[derive(Debug, Clone)]
pub struct QueryPlan {
    /// 已清理的用户问题。
    pub query: String,
    /// 唯一选中的知识快照。
    pub snapshot_id: String,
    /// 最多返回的证据数量。
    pub limit: usize,
    context: RunContext,
    library_name: String,
    library_id: String,
    entry: VersionEntry,
    version_match: VersionMatch,
}

/// 查询准备阶段的结果。
#[derive(Debug, Clone)]
pub enum QueryPreparation {
    /// 已解析到唯一库、精确版本和快照。
    Ready(QueryPlan),
    /// 在解析阶段即可确定的业务响应。
    Finished(QueryResponse),
}

/// 查询用例：解析版本约束、绑定快照，并在检索完成后组装可追溯证据。
///
/// 同步 `execute` 保留 BM25 入口；异步 SAG2 入口通过 [`Self::prepare`] 与
/// [`Self::complete`] 复用相同的版本解析、证据校验和持久化逻辑。
pub struct QueryDocs<'a> {
    repository: &'a dyn KnowledgeRepository,
    retriever: &'a dyn CandidateRetriever,
    clock: &'a dyn Clock,
    ids: &'a dyn IdGenerator,
    limit: usize,
}

impl<'a> QueryDocs<'a> {
    /// 使用默认证据数量上限创建查询用例。
    #[must_use]
    pub fn new(
        repository: &'a dyn KnowledgeRepository,
        retriever: &'a dyn CandidateRetriever,
        clock: &'a dyn Clock,
        ids: &'a dyn IdGenerator,
    ) -> Self {
        Self {
            repository,
            retriever,
            clock,
            ids,
            limit: MAX_EVIDENCE_ITEMS,
        }
    }

    /// 设置单次查询最多返回的证据条数，结果会被限制在 `1..=MAX_EVIDENCE_LIMIT`。
    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit.clamp(1, MAX_EVIDENCE_LIMIT);
        self
    }

    /// 执行同步 BM25 查询，供 M1 CLI 与已有调用方继续使用。
    ///
    /// # Errors
    ///
    /// 查询文本为空、库名非法、检索失败或持久化失败时返回 [`QueryError`]。
    pub fn execute(&self, request: &QueryRequest) -> Result<QueryResponse, QueryError> {
        let plan = match self.prepare(request)? {
            QueryPreparation::Finished(response) => return Ok(response),
            QueryPreparation::Ready(plan) => plan,
        };
        let execution = match self
            .retriever
            .retrieve(&plan.snapshot_id, &plan.query, plan.limit)
        {
            Ok(hits) => RetrievalExecution::bm25(hits),
            Err(RetrievalError::InvalidQuery) => RetrievalExecution {
                message: Some("query contains no searchable terms".to_string()),
                ..RetrievalExecution::bm25(Vec::new())
            },
            Err(error) => return Err(QueryError::Retrieval(error)),
        };
        self.complete(plan, execution)
    }

    /// 记录并返回知识采集阶段无法解决的业务结果。
    ///
    /// # Errors
    ///
    /// 查询文本为空、库名非法或结果无法持久化时返回 [`QueryError`]。
    pub fn business_outcome(
        &self,
        request: &QueryRequest,
        status: QueryStatus,
        message: impl Into<String>,
    ) -> Result<QueryResponse, QueryError> {
        if request.query.trim().is_empty() {
            return Err(QueryError::EmptyQuery);
        }
        let library = request
            .library
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|raw| {
                let ecosystem = request
                    .ecosystem
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(Ecosystem::parse)
                    .transpose()
                    .map_err(QueryError::InvalidLibrary)?;
                let ecosystem = match ecosystem {
                    Some(e) => Ok(e),
                    None => {
                        Ecosystem::parse(Ecosystem::CRATES_IO).map_err(QueryError::InvalidLibrary)
                    }
                }?;
                normalize_library_name(raw, Some(&ecosystem))
            })
            .transpose()?;
        let context = RunContext {
            run_id: self.ids.generate("run"),
            query: request.query.trim().to_string(),
            requested_version: request
                .version
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string),
            created_at: self.clock.now(),
        };
        let outcome = UnresolvedResponse::new(status, library.as_deref(), message.into());
        self.finish_unresolved(&context, &outcome)
    }

    /// 解析库、版本与快照，生成可交给异步检索器执行的计划。
    ///
    /// # Errors
    ///
    /// 库名或版本约束非法、知识库查询失败、或无法持久化提前返回结果时返回 [`QueryError`]。
    pub fn prepare(&self, request: &QueryRequest) -> Result<QueryPreparation, QueryError> {
        let query = request.query.trim();
        if query.is_empty() {
            return Err(QueryError::EmptyQuery);
        }
        let ctx = RunContext {
            run_id: self.ids.generate("run"),
            query: query.to_string(),
            requested_version: request
                .version
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string),
            created_at: self.clock.now(),
        };

        let library_raw = request
            .library
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let Some(library_raw) = library_raw else {
            let outcome = UnresolvedResponse::new(
                QueryStatus::Ambiguous,
                None,
                "library is required for this request: automatic project resolution is unavailable or disabled; pass an indexed library name",
            );
            return self
                .finish_unresolved(&ctx, &outcome)
                .map(QueryPreparation::Finished);
        };

        let ecosystem = request
            .ecosystem
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(Ecosystem::parse)
            .transpose()
            .map_err(QueryError::InvalidLibrary)?;
        let library_name = normalize_library_name(library_raw, ecosystem.as_ref())?;
        let version_raw = request
            .version
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let constraint = resolve_version_constraint(version_raw).ok_or_else(|| {
            QueryError::InvalidVersion(DomainError::InvalidVersion(
                version_raw.unwrap_or_default().to_string(),
                "expected an exact version or 'latest' (version ranges are not supported)",
            ))
        })?;
        let (library_id, entry, version_match) =
            match self.resolve_snapshot(&ctx, ecosystem.as_ref(), &library_name, &constraint)? {
                Step::Continue(selected) => selected,
                Step::Finished(response) => return Ok(QueryPreparation::Finished(*response)),
            };
        Ok(QueryPreparation::Ready(QueryPlan {
            query: ctx.query.clone(),
            snapshot_id: entry.snapshot_id.clone(),
            limit: self.limit,
            context: ctx,
            library_name,
            library_id,
            entry,
            version_match,
        }))
    }

    /// 完成检索计划、校验快照边界并持久化证据记录。
    ///
    /// # Errors
    ///
    /// 检索器返回跨快照/重复/非有限分数的命中，或持久化失败时返回 [`QueryError`]。
    pub fn complete(
        &self,
        plan: QueryPlan,
        execution: RetrievalExecution,
    ) -> Result<QueryResponse, QueryError> {
        let mut seen = std::collections::HashSet::new();
        if execution.hits.iter().any(|hit| {
            hit.snapshot_id != plan.snapshot_id
                || !hit.score.is_finite()
                || !seen.insert(hit.chunk_id.as_str())
        }) {
            return Err(QueryError::Store(StoreError::Integrity(
                "retrieval returned invalid, duplicate, or cross-snapshot evidence".to_string(),
            )));
        }
        self.finish_resolved(plan, execution)
    }

    /// 定位库及其版本条目；无法唯一定位时返回业务响应。
    fn resolve_snapshot(
        &self,
        ctx: &RunContext,
        ecosystem: Option<&Ecosystem>,
        library_name: &str,
        constraint: &VersionConstraint,
    ) -> Result<Step<(String, VersionEntry, VersionMatch)>, QueryError> {
        let (library_id, versions) = match self
            .repository
            .list_versions(ecosystem.map(Ecosystem::as_str), library_name)?
        {
            LibraryLookup::Found {
                library_id,
                versions,
                ..
            } => (library_id, versions),
            LibraryLookup::NotFound => {
                let outcome = UnresolvedResponse::new(
                    QueryStatus::NoEvidence,
                    Some(library_name),
                    format!(
                        "library '{library_name}' is not present in the local knowledge base; ingest its documentation first"
                    ),
                );
                return Ok(Step::Finished(Box::new(
                    self.finish_unresolved(ctx, &outcome)?,
                )));
            }
            LibraryLookup::Ambiguous { ecosystems } => {
                let outcome = UnresolvedResponse::new(
                    QueryStatus::Ambiguous,
                    Some(library_name),
                    format!(
                        "library '{library_name}' exists in multiple ecosystems ({}); pass `ecosystem` to disambiguate",
                        ecosystems.join(", ")
                    ),
                );
                return Ok(Step::Finished(Box::new(
                    self.finish_unresolved(ctx, &outcome)?,
                )));
            }
        };

        let selected = match constraint {
            VersionConstraint::Latest => {
                select_latest_entry(&versions).map(|entry| (entry, VersionMatch::Latest))
            }
            VersionConstraint::Exact(exact) => versions
                .iter()
                .find(|entry| entry.version == exact.as_str())
                .map(|entry| (entry, VersionMatch::Exact)),
        };
        let Some((entry, version_match)) = selected else {
            let available = versions
                .iter()
                .map(|entry| entry.version.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let message = match constraint {
                VersionConstraint::Exact(exact) => format!(
                    "version {exact} of library '{library_name}' is not indexed; available versions: {available}"
                ),
                VersionConstraint::Latest => {
                    format!("library '{library_name}' has no published knowledge snapshot")
                }
            };
            let outcome =
                UnresolvedResponse::new(QueryStatus::NoEvidence, Some(library_name), message)
                    .with_library(library_id);
            return Ok(Step::Finished(Box::new(
                self.finish_unresolved(ctx, &outcome)?,
            )));
        };

        Ok(Step::Continue((library_id, entry.clone(), version_match)))
    }

    /// 将检索命中转换为证据、记录运行并构造响应。
    fn finish_resolved(
        &self,
        plan: QueryPlan,
        execution: RetrievalExecution,
    ) -> Result<QueryResponse, QueryError> {
        let metrics = build_metrics(&execution);
        let mode = execution.mode;
        let execution_message = execution.message;
        let hits: Vec<_> = execution.hits.into_iter().take(plan.limit).collect();
        let evidence_items: Vec<EvidenceItem> = hits
            .iter()
            .map(|hit| EvidenceItem {
                id: self.ids.generate("ev"),
                document_id: hit.document_id.clone(),
                snapshot_id: hit.snapshot_id.clone(),
                title: hit.section_title.clone(),
                section: hit.heading_path.clone(),
                source_url: hit.source_url.clone(),
                content: hit.content.clone(),
                score: hit.score,
            })
            .collect();
        let evidence_records: Vec<EvidenceRecord> = hits
            .iter()
            .zip(&evidence_items)
            .enumerate()
            .map(|(rank, (hit, item))| EvidenceRecord {
                id: item.id.clone(),
                snapshot_id: hit.snapshot_id.clone(),
                document_id: hit.document_id.clone(),
                chunk_id: hit.chunk_id.clone(),
                rank,
                score: hit.score,
            })
            .collect();
        // 当 SAG2/JEV 已对候选逐条做完相关性判断并仍返回命中时，显式实体门槛不再
        // 用 BM25 词面覆盖否决模型已验证的证据；仅对未经 JEV 判断的 BM25 结果保留门槛。
        // 注意：SAG2/JEV 判断本身也可能误判，因此“证据不足”仍以明确空结果/partial 表达。
        let model_judged = matches!(mode, RetrievalMode::Sag2Jev) && execution.judgments > 0;
        let insufficient_evidence = execution.complete
            && !model_judged
            && !evidence_sufficient(&plan.query, &hits)
            && !hits.is_empty();
        let status = if !execution.complete {
            QueryStatus::Partial
        } else if evidence_items.is_empty() || insufficient_evidence {
            QueryStatus::NoEvidence
        } else {
            QueryStatus::Success
        };
        let message = execution_message.or_else(|| {
            if insufficient_evidence {
                Some(format!(
                    "insufficient evidence in {}@{}: the queried API/option identifiers were not found in the indexed documentation",
                    plan.library_name, plan.entry.version
                ))
            } else if evidence_items.is_empty() {
                Some(format!(
                    "no matching evidence found in {}@{}",
                    plan.library_name, plan.entry.version
                ))
            } else if !execution.complete {
                Some("retrieval did not complete; returned evidence may be partial".to_string())
            } else {
                None
            }
        });
        let (shown_evidence, recorded_evidence) = if insufficient_evidence {
            (Vec::new(), Vec::new())
        } else {
            (evidence_items.clone(), evidence_records)
        };
        let record = RetrievalRecord {
            id: plan.context.run_id.clone(),
            query: plan.context.query.clone(),
            library_name: Some(plan.library_name.clone()),
            requested_version: plan.context.requested_version.clone(),
            resolved_library: Some(plan.library_id.clone()),
            resolved_version: Some(plan.entry.version.clone()),
            resolved_snapshot_id: Some(plan.entry.snapshot_id.clone()),
            retrieval_mode: mode,
            status,
            evidence: recorded_evidence,
            created_at: plan.context.created_at.clone(),
        };
        self.repository.record_retrieval(&record)?;

        Ok(QueryResponse {
            status,
            retrieval_id: plan.context.run_id,
            library: Some(plan.library_name),
            resolved_version: Some(plan.entry.version),
            version_match: plan.version_match,
            // 远程 JEV 判定即意味着该证据已在本次查询中与来源校验；
            // 仅本地 BM25 快照且未走自动采集时，保留 Unverified。
            freshness: if mode == RetrievalMode::Sag2Jev && execution.complete {
                Freshness::Verified
            } else {
                Freshness::Unverified
            },
            retrieval_mode: mode,
            evidence: shown_evidence,
            retrieval_metrics: metrics,
            message,
        })
    }

    /// 记录一次未产生证据的检索运行并返回对应响应。
    fn finish_unresolved(
        &self,
        ctx: &RunContext,
        outcome: &UnresolvedResponse,
    ) -> Result<QueryResponse, QueryError> {
        let record = RetrievalRecord {
            id: ctx.run_id.clone(),
            query: ctx.query.clone(),
            library_name: outcome.library.clone(),
            requested_version: ctx.requested_version.clone(),
            resolved_library: outcome.resolved_library.clone(),
            resolved_version: outcome.resolved_version.clone(),
            resolved_snapshot_id: outcome.snapshot_id.clone(),
            retrieval_mode: RetrievalMode::Bm25,
            status: outcome.status,
            evidence: Vec::new(),
            created_at: ctx.created_at.clone(),
        };
        self.repository.record_retrieval(&record)?;
        Ok(QueryResponse {
            status: outcome.status,
            retrieval_id: ctx.run_id.clone(),
            library: outcome.library.clone(),
            resolved_version: outcome.resolved_version.clone(),
            version_match: outcome.version_match,
            freshness: Freshness::Unverified,
            retrieval_mode: RetrievalMode::Bm25,
            evidence: Vec::new(),
            retrieval_metrics: None,
            message: Some(outcome.message.clone()),
        })
    }
}

/// 单次查询运行的共享上下文。
#[derive(Debug, Clone)]
struct RunContext {
    run_id: String,
    query: String,
    requested_version: Option<String>,
    created_at: String,
}

/// 分步解析结果：继续处理或提前返回业务响应。
enum Step<T> {
    Continue(T),
    Finished(Box<QueryResponse>),
}

/// 版本约束。
enum VersionConstraint {
    /// 请求最新已发布版本。
    Latest,
    /// 请求精确版本。
    Exact(ExactVersion),
}

/// 未产生证据时的响应描述。
struct UnresolvedResponse {
    status: QueryStatus,
    library: Option<String>,
    resolved_library: Option<String>,
    resolved_version: Option<String>,
    version_match: VersionMatch,
    snapshot_id: Option<String>,
    message: String,
}

impl UnresolvedResponse {
    fn new(status: QueryStatus, library: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            status,
            library: library.map(ToString::to_string),
            resolved_library: None,
            resolved_version: None,
            version_match: VersionMatch::NoVersion,
            snapshot_id: None,
            message: message.into(),
        }
    }

    fn with_library(mut self, library_id: String) -> Self {
        self.resolved_library = Some(library_id);
        self
    }
}

/// 规范化查询请求中的库名，并校验其合法性。
fn normalize_library_name(raw: &str, ecosystem: Option<&Ecosystem>) -> Result<String, QueryError> {
    let ecosystem = match ecosystem {
        Some(e) => e.clone(),
        None => Ecosystem::parse(Ecosystem::CRATES_IO).map_err(QueryError::InvalidLibrary)?,
    };
    let library = LibraryId::parse(ecosystem, raw).map_err(QueryError::InvalidLibrary)?;
    Ok(library.name)
}

/// 将版本参数解析为版本约束；非精确版本且非 `latest` 时返回 `None`。
fn resolve_version_constraint(value: Option<&str>) -> Option<VersionConstraint> {
    let Some(value) = value else {
        return Some(VersionConstraint::Latest);
    };
    if ExactVersion::is_latest_keyword(value) {
        return Some(VersionConstraint::Latest);
    }
    ExactVersion::parse(value)
        .ok()
        .map(VersionConstraint::Exact)
}

/// 按启发式版本比较选择最新版本条目。
fn select_latest_entry(versions: &[VersionEntry]) -> Option<&VersionEntry> {
    let latest = select_latest_version(versions.iter().map(|entry| entry.version.as_str()))?;
    versions.iter().find(|entry| entry.version == latest)
}

/// 校验问题显式点名的 API/选项实体是否全部出现在前 `FOCUS_CHECK_DEPTH` 条证据中。
///
/// 只检查代码形态的精确标识符，避免中文自然语言提问因词汇差异被误判为证据不足；
/// 缺少任一精确标识符即认为检索结果是高 BM25 噪声而非可回答证据。
#[must_use]
pub fn evidence_sufficient(query: &str, hits: &[crate::ports::repository::SearchHit]) -> bool {
    let focus = focus_terms(query);
    if focus.is_empty() {
        return true;
    }
    let mut probe = String::new();
    for hit in hits.iter().take(FOCUS_CHECK_DEPTH) {
        probe.push(' ');
        probe.push_str(&hit.heading_path);
        probe.push(' ');
        probe.push_str(&hit.content);
    }
    let lower = probe.to_ascii_lowercase();
    focus.iter().all(|term| {
        lower.contains(focus_core(term))
            && (!term.contains('(') || lower.contains(term))
            && !is_incidental_focus_hit(term, &lower)
    })
}

/// 仅当执行经过模型判断或已达多轮检索时报告检索指标，避免纯 BM25 响应出现零值噪音。
fn build_metrics(execution: &RetrievalExecution) -> Option<RetrievalMetrics> {
    if execution.rounds == 0 && execution.model_requests == 0 {
        return None;
    }
    Some(RetrievalMetrics {
        rounds: execution.rounds,
        judgments: execution.judgments,
        model_requests: execution.model_requests,
        model: execution.usage.as_ref().map(|usage| usage.model.clone()),
        input_tokens: execution
            .usage
            .as_ref()
            .and_then(|usage| usage.input_tokens),
        output_tokens: execution
            .usage
            .as_ref()
            .and_then(|usage| usage.output_tokens),
    })
}

/// 判断通用短标识符是否仅作为其他标识符的子串偶然出现（如 `retry` 命中 `retry_delay`）。
fn is_incidental_focus_hit(term: &str, lower: &str) -> bool {
    if term.len() > 12 {
        return false;
    }
    let needle = term.as_bytes();
    let mut index = 0;
    while let Some(offset) = lower[index..].find(term) {
        let start = index + offset;
        let before = start == 0 || !lower.as_bytes()[start - 1].is_ascii_alphanumeric();
        let end = start + needle.len();
        let after = end == lower.len() || !lower.as_bytes()[end].is_ascii_alphanumeric();
        if before && after && !term.ends_with("()") {
            return false;
        }
        index = start + 1;
    }
    true
}
