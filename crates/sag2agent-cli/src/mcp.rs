//! MCP `stdio` server exposing `query_docs` and `read_doc`.
//!
//! Queries can acquire official exact-version Rust documentation. SAG2/JEV runs only after explicit
//! System One opt-in; unavailable or invalid model decisions remain visibly labeled as BM25 fallback.

use std::borrow::Cow;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ErrorData, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ResultType,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::stdio;
use rmcp::{RoleServer, ServerHandler, ServiceExt};
use sag2agent_core::application::query::{QueryDocs, QueryPreparation};
use sag2agent_core::application::read::ReadDoc;
use sag2agent_core::domain::retrieval::{
    Freshness, QueryRequest, QueryResponse, QueryStatus, ReadDocRequest, ReadDocResponse,
    VersionMatch,
};
use sag2agent_core::error::{QueryError, ReadDocError, RetrievalError};
use sag2agent_core::ports::repository::{KnowledgeRepository, LibraryLookup};
use sag2agent_core::ports::retrieval::{CandidateRetriever, RetrievalExecution};
use sag2agent_infra::acquisition::{
    AcquisitionError, AutomaticKnowledgeAcquirer, resolve_project_package,
};
use sag2agent_infra::jev::SystemOneNoulJudge;
use sag2agent_infra::runtime::{SystemClock, UuidIdGenerator};
use sag2agent_infra::sqlite::SqliteStore;
use sag2agent_retrieval::bm25::{Bm25Config, Bm25Retriever};
use sag2agent_retrieval::sag2::{Sag2Config, Sag2Retriever};

use crate::cli::CliError;

/// 服务器名称。
const SERVER_NAME: &str = "sag2agent";

/// 服务器说明：明确检索模式与工具使用方式。
const SERVER_INSTRUCTIONS: &str = "Local-first technical knowledge retrieval backed by SQLite FTS5. \
query_docs supports crates.io (Rust), pypi (Python) and npm (JavaScript/TypeScript) exact-version \
official documentation. Pass project_root to resolve the dependency version from Cargo.toml/Cargo.lock \
(Rust), pyproject.toml/requirements.txt (Python), or package.json/package-lock.json (npm); otherwise provide \
library, ecosystem and an exact version or 'latest'. query_docs reuses or automatically acquires official \
exact-version documentation; no API key is required. Optional local or remote JEV can be enabled in \
environment configuration; when disabled, BM25 is used and reported honestly. Use read_doc with \
document_id and snapshot_id to read the original evidence.";

/// `query_docs` 工具描述。
const QUERY_DOCS_DESCRIPTION: &str = "Search technical documentation for a specific library and version, \
returning traceable evidence (document_id, snapshot_id, section, source_url, content). Supply project_root \
to resolve the exact version from the project's lockfile/manifest (Cargo.lock, requirements.txt/pyproject.toml, \
package.json/package-lock.json), or supply library, ecosystem (crates.io/pypi/npm) and an exact version or \
'latest'. Official documentation is reused or automatically acquired without any API key; responses report \
Freshness, version_match and retrieval_mode honestly. Use read_doc to read the full original document or section.";

/// `read_doc` 工具描述。
const READ_DOC_DESCRIPTION: &str = "Read the original indexed document or a specific section by document_id \
(from evidence.document_id, optionally bound to snapshot_id) from the local knowledge base.";

/// MCP 服务器状态：共享知识库存储与静态工具定义。
#[derive(Clone)]
pub struct KnowledgeServer {
    store: Arc<SqliteStore>,
    // 所有请求和服务克隆共用同一组后台重验名额及来源去重记录。
    acquirer: AutomaticKnowledgeAcquirer,
    judge: Option<Arc<SystemOneNoulJudge>>,
    tools: Arc<[Tool]>,
}

impl KnowledgeServer {
    /// 创建 MCP 服务器。
    #[must_use]
    pub fn new(store: Arc<SqliteStore>, judge: Option<Arc<SystemOneNoulJudge>>) -> Self {
        Self {
            store,
            acquirer: AutomaticKnowledgeAcquirer::default(),
            judge,
            tools: vec![
                build_tool::<QueryRequest, QueryResponse>("query_docs", QUERY_DOCS_DESCRIPTION),
                build_tool::<ReadDocRequest, ReadDocResponse>("read_doc", READ_DOC_DESCRIPTION),
            ]
            .into(),
        }
    }

    async fn call_query_docs(&self, value: serde_json::Value) -> Result<CallToolResult, ErrorData> {
        let mut request: QueryRequest = serde_json::from_value(value).map_err(|error| {
            ErrorData::invalid_params(format!("invalid query_docs parameters: {error}"), None)
        })?;
        if let Some(response) = validate_query_request(self, &request).await? {
            return structured_response(response);
        }
        let metadata = match self.acquire_query(&mut request).await? {
            AcquisitionOutcome::Continue(metadata) => metadata,
            AcquisitionOutcome::Finished(response) => return structured_response(response),
        };
        let plan = match prepare_query(Arc::clone(&self.store), request.clone()).await? {
            QueryPreparation::Ready(plan) => plan,
            QueryPreparation::Finished(response) => return structured_response(response),
        };
        // BM25 路径在一次阻塞任务中完成检索、证据组装与审计记录，
        // prepare 仍独立执行，检索与 complete 之间无需再切换任务。
        let mut response = if self.judge.is_none() {
            complete_bm25_query(Arc::clone(&self.store), plan).await?
        } else {
            let execution = match Sag2Retriever::new(
                self.store.as_ref(),
                self.judge.as_deref().expect("judge present"),
                Sag2Config::from_env(),
            )
            .retrieve(&plan.snapshot_id, &plan.query)
            .await
            {
                Ok(execution) => execution,
                Err(RetrievalError::InvalidQuery) => {
                    let response = create_business_response(
                        Arc::clone(&self.store),
                        request,
                        QueryStatus::NoEvidence,
                        "query contains no searchable terms".to_string(),
                    )
                    .await?;
                    return structured_response(response);
                }
                Err(error) => return Err(retrieval_error(&error)),
            };
            complete_query(Arc::clone(&self.store), plan, execution).await?
        };
        metadata.apply(&mut response);
        structured_response(response)
    }

    async fn acquire_query(
        &self,
        request: &mut QueryRequest,
    ) -> Result<AcquisitionOutcome, ErrorData> {
        if !should_auto_acquire(request) {
            return Ok(AcquisitionOutcome::Continue(AcquisitionMetadata::default()));
        }
        if !auto_acquire_enabled() {
            return offline_project_root_resolution(Arc::clone(&self.store), request).await;
        }
        let result = self
            .acquirer
            .acquire_library(
                self.store.as_ref(),
                request.project_root.as_deref().map(Path::new),
                request.ecosystem.as_deref(),
                request.library.as_deref(),
                request.version.as_deref(),
                &request.query,
            )
            .await;
        match result {
            Ok(acquired) => {
                request.library = Some(acquired.library.name.clone());
                request.ecosystem = Some(acquired.library.ecosystem.as_str().to_string());
                request.version = Some(acquired.version.as_str().to_string());
                Ok(AcquisitionOutcome::Continue(AcquisitionMetadata {
                    freshness: Some(acquired.freshness),
                    version_match: Some(acquired.version_match),
                    message: acquired.message,
                }))
            }
            Err(AcquisitionError::Ambiguous(message)) => {
                self.business_response(request.clone(), QueryStatus::Ambiguous, message)
                    .await
            }
            Err(AcquisitionError::InvalidRequest(message)) => {
                Err(ErrorData::invalid_params(message, None))
            }
            Err(AcquisitionError::NotFound(message)) => {
                if has_local_snapshot(Arc::clone(&self.store), request.clone()).await? {
                    prepare_offline_target(
                        Arc::clone(&self.store),
                        request,
                        &format!(
                            "official documentation was not found; using the local snapshot: {message}"
                        ),
                        true,
                    )
                    .await
                } else {
                    self.business_response(request.clone(), QueryStatus::NoEvidence, message)
                        .await
                }
            }
            Err(AcquisitionError::Unavailable(message)) => {
                if has_local_snapshot(Arc::clone(&self.store), request.clone()).await? {
                    prepare_offline_target(
                        Arc::clone(&self.store),
                        request,
                        &format!(
                            "automatic knowledge refresh was unavailable; using the local snapshot: {message}"
                        ),
                        true,
                    )
                    .await
                } else {
                    self.business_response(request.clone(), QueryStatus::Unavailable, message)
                        .await
                }
            }
            Err(AcquisitionError::Store(error)) => {
                Err(ErrorData::internal_error(error.to_string(), None))
            }
        }
    }

    async fn business_response(
        &self,
        request: QueryRequest,
        status: QueryStatus,
        message: String,
    ) -> Result<AcquisitionOutcome, ErrorData> {
        create_business_response(Arc::clone(&self.store), request, status, message)
            .await
            .map(AcquisitionOutcome::Finished)
    }

    async fn call_read_doc(&self, value: serde_json::Value) -> Result<CallToolResult, ErrorData> {
        let request: ReadDocRequest = serde_json::from_value(value).map_err(|error| {
            ErrorData::invalid_params(format!("invalid read_doc parameters: {error}"), None)
        })?;
        let store = Arc::clone(&self.store);
        let response =
            tokio::task::spawn_blocking(move || ReadDoc::new(store.as_ref()).execute(&request))
                .await
                .map_err(|error| {
                    ErrorData::internal_error(format!("read_doc task failed: {error}"), None)
                })?
                .map_err(|error| read_doc_error(&error))?;
        Ok(CallToolResult::structured(
            serde_json::to_value(response).map_err(|error| {
                ErrorData::internal_error(
                    format!("failed to serialize read_doc response: {error}"),
                    None,
                )
            })?,
        ))
    }
}

enum AcquisitionOutcome {
    Continue(AcquisitionMetadata),
    Finished(QueryResponse),
}

#[derive(Default)]
struct AcquisitionMetadata {
    freshness: Option<Freshness>,
    version_match: Option<VersionMatch>,
    message: Option<String>,
}

impl AcquisitionMetadata {
    fn apply(self, response: &mut QueryResponse) {
        if let Some(freshness) = self.freshness {
            response.freshness = freshness;
        }
        if let Some(version_match) = self.version_match {
            response.version_match = version_match;
        }
        if let Some(message) = self.message {
            response.message = Some(match response.message.take() {
                Some(existing) => format!("{message}; {existing}"),
                None => message,
            });
        }
    }
}

impl ServerHandler for KnowledgeServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION")))
            .with_instructions(SERVER_INSTRUCTIONS)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        race_request_cancellation(
            async {
                let value = serde_json::Value::Object(request.arguments.unwrap_or_default());
                match request.name.as_ref() {
                    "query_docs" => self.call_query_docs(value).await.map(Into::into),
                    "read_doc" => self.call_read_doc(value).await.map(Into::into),
                    other => Err(ErrorData::invalid_params(
                        format!("unknown tool: {other}"),
                        None,
                    )),
                }
            },
            context.ct.cancelled(),
        )
        .await
    }

    fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, ErrorData>> + Send {
        let result = list_tools_sync(request.as_ref(), &context, &self.tools);
        std::future::ready(result)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|tool| tool.name == name).cloned()
    }
}

async fn race_request_cancellation<T, Operation, Cancellation>(
    operation: Operation,
    cancellation: Cancellation,
) -> Result<T, ErrorData>
where
    T: Send,
    Operation: Future<Output = Result<T, ErrorData>> + Send,
    Cancellation: Future<Output = ()> + Send,
{
    tokio::select! {
        result = operation => result,
        () = cancellation => Err(ErrorData::new(
            rmcp::model::ErrorCode(-32800),
            Cow::Borrowed("request cancelled"),
            None,
        )),
    }
}

/// 同步实现 `tools/list`（工具列表是静态的，不需要异步等待）。
fn list_tools_sync(
    request: Option<&PaginatedRequestParams>,
    context: &RequestContext<RoleServer>,
    tools: &[Tool],
) -> Result<ListToolsResult, ErrorData> {
    if request
        .and_then(|request| request.cursor.as_ref())
        .is_some()
    {
        return Err(ErrorData::invalid_params(
            "tools/list is not paginated; do not pass a cursor",
            None,
        ));
    }
    let supports_cache_hints = context
        .protocol_version()
        .is_some_and(|version| version >= ProtocolVersion::V_2026_07_28);
    Ok(ListToolsResult {
        result_type: Some(ResultType::COMPLETE),
        tools: tools.to_vec(),
        meta: None,
        next_cursor: None,
        ttl_ms: supports_cache_hints.then_some(0),
        cache_scope: supports_cache_hints.then_some(CacheScope::Public),
    })
}

/// 默认启用按需采集；`SAG2AGENT_AUTO_ACQUIRE_ENABLED=false` 可用于显式离线运行。
pub(crate) fn auto_acquire_enabled() -> bool {
    auto_acquire_enabled_value(
        std::env::var("SAG2AGENT_AUTO_ACQUIRE_ENABLED")
            .ok()
            .as_deref(),
    )
}

fn auto_acquire_enabled_value(value: Option<&str>) -> bool {
    value.is_none_or(|value| !matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no"))
}

/// 判定解析错误是否属于依赖解析歧义（应返回业务结果），而非无效路径或本地 I/O 故障。
fn is_resolution_ambiguity(message: &str) -> bool {
    message.contains("ambiguous")
        || message.contains("no locked crates.io package matched")
        || message.contains("Cargo.lock must exist inside the authorized project root")
        || message.contains("no npm lockfile found")
        || message.contains("no locked npm dependency")
        || message.contains("multiple locked npm versions")
        || message.contains("multiple npm dependencies match")
        || message.contains("cannot uniquely resolve a locked Python version")
        || message.contains("no uv.lock, poetry.lock, or pinned requirements.txt")
        || message.contains("is not a valid semver requirement")
        || message.contains("no locked npm dependency")
        || message.contains("multiple npm dependencies match")
        || message.contains("multiple locked versions")
        || message.contains("no npm lockfile found")
        || message.contains("cannot uniquely resolve a locked Python version")
        || message.contains("no uv.lock, poetry.lock, or pinned requirements.txt")
        || message.contains("is not a valid semver requirement")
        || message.contains("no locked npm dependency")
        || message.contains("multiple npm dependencies match")
        || message.contains("multiple locked versions")
        || message.contains("no npm lockfile found")
        || message.contains("cannot uniquely resolve a locked Python version")
        || message.contains("no uv.lock, poetry.lock, or pinned requirements.txt")
        || message.contains("not a valid semver requirement")
}

/// 判定是否应为本次查询自动获取官方知识（支持 crates.io、npm、PyPI 与项目根目录解析）。
fn should_auto_acquire(request: &QueryRequest) -> bool {
    let supported_ecosystem = request.ecosystem.as_deref().is_none_or(|ecosystem| {
        sag2agent_core::domain::library::Ecosystem::parse(ecosystem)
            .is_ok_and(|canonical| matches!(canonical.as_str(), "crates.io" | "npm" | "pypi"))
    });
    supported_ecosystem && (request.project_root.is_some() || request.library.is_some())
}

/// 拒绝非法参数；不带项目上下文的版本范围属于版本解析歧义，返回业务状态而非协议错误。
async fn validate_query_request(
    server: &KnowledgeServer,
    request: &QueryRequest,
) -> Result<Option<QueryResponse>, ErrorData> {
    if request.query.trim().is_empty() {
        return Err(ErrorData::invalid_params("query must not be empty", None));
    }
    let ecosystem = request.ecosystem.as_deref().unwrap_or("crates.io");
    if let Some(library) = request.library.as_deref() {
        sag2agent_core::domain::library::LibraryId::parse(
            sag2agent_core::domain::library::Ecosystem::parse(ecosystem)
                .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?,
            library,
        )
        .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
    } else if request.ecosystem.is_some() {
        sag2agent_core::domain::library::Ecosystem::parse(ecosystem)
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
    }
    // 带 project_root 时版本范围会作为锁文件过滤条件交给项目解析器处理，不在此提前拒绝。
    if request.project_root.is_none()
        && let Some(version) = request
            .version
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty() && !version.eq_ignore_ascii_case("latest"))
        && sag2agent_core::domain::library::ExactVersion::parse(version).is_err()
    {
        let response = create_business_response(
            Arc::clone(&server.store),
            request.clone(),
            QueryStatus::Ambiguous,
            format!(
                "version '{version}' is a range and cannot identify an exact version; pass project_root or an exact published version"
            ),
        )
        .await?;
        return Ok(Some(response));
    }
    Ok(None)
}

async fn create_business_response(
    store: Arc<SqliteStore>,
    request: QueryRequest,
    status: QueryStatus,
    message: String,
) -> Result<QueryResponse, ErrorData> {
    tokio::task::spawn_blocking(move || {
        let retriever = Bm25Retriever::new(store.as_ref(), Bm25Config::default());
        let clock = SystemClock;
        let ids = UuidIdGenerator;
        QueryDocs::new(store.as_ref(), &retriever, &clock, &ids)
            .business_outcome(&request, status, message)
    })
    .await
    .map_err(|error| {
        ErrorData::internal_error(format!("query outcome task failed: {error}"), None)
    })?
    .map_err(|error| query_error(&error))
}

async fn prepare_query(
    store: Arc<SqliteStore>,
    request: QueryRequest,
) -> Result<QueryPreparation, ErrorData> {
    tokio::task::spawn_blocking(move || {
        let retriever = Bm25Retriever::new(store.as_ref(), Bm25Config::default());
        let clock = SystemClock;
        let ids = UuidIdGenerator;
        QueryDocs::new(store.as_ref(), &retriever, &clock, &ids).prepare(&request)
    })
    .await
    .map_err(|error| {
        ErrorData::internal_error(format!("query preparation task failed: {error}"), None)
    })?
    .map_err(|error| query_error(&error))
}

async fn complete_query(
    store: Arc<SqliteStore>,
    plan: sag2agent_core::application::query::QueryPlan,
    execution: RetrievalExecution,
) -> Result<QueryResponse, ErrorData> {
    tokio::task::spawn_blocking(move || {
        let retriever = Bm25Retriever::new(store.as_ref(), Bm25Config::default());
        let clock = SystemClock;
        let ids = UuidIdGenerator;
        QueryDocs::new(store.as_ref(), &retriever, &clock, &ids).complete(plan, execution)
    })
    .await
    .map_err(|error| {
        ErrorData::internal_error(format!("query completion task failed: {error}"), None)
    })?
    .map_err(|error| query_error(&error))
}

/// 在单个阻塞任务内完成纯 BM25 检索与响应组装。
async fn complete_bm25_query(
    store: Arc<SqliteStore>,
    plan: sag2agent_core::application::query::QueryPlan,
) -> Result<sag2agent_core::domain::retrieval::QueryResponse, ErrorData> {
    tokio::task::spawn_blocking(move || {
        let retriever = Bm25Retriever::new(store.as_ref(), Bm25Config::default());
        let clock = SystemClock;
        let ids = UuidIdGenerator;
        let use_case = QueryDocs::new(store.as_ref(), &retriever, &clock, &ids);
        let execution = match retriever.retrieve(&plan.snapshot_id, &plan.query, plan.limit) {
            Ok(hits) => RetrievalExecution::bm25(hits),
            Err(RetrievalError::InvalidQuery) => RetrievalExecution {
                message: Some("query contains no searchable terms".to_string()),
                ..RetrievalExecution::bm25(Vec::new())
            },
            Err(error) => return Err(retrieval_error(&error)),
        };
        use_case
            .complete(plan, execution)
            .map_err(|error| query_error(&error))
    })
    .await
    .map_err(|error| ErrorData::internal_error(format!("BM25 query task failed: {error}"), None))?
}

fn retrieval_error(error: &RetrievalError) -> ErrorData {
    match error {
        RetrievalError::InvalidQuery => ErrorData::invalid_params(error.to_string(), None),
        RetrievalError::Index(_) => ErrorData::internal_error(error.to_string(), None),
    }
}

/// 解析项目根目录或显式 library/version 对应的规范 `(ecosystem, package, version)`。
///
/// 返回值中 `version` 为 `None` 表示调用方未提供精确版本或项目解析未给出精确版本
/// （例如禁用自动采集时显式传入的 library 且无版本）。
fn resolve_query_target(
    request: &QueryRequest,
) -> Result<Option<(String, String, Option<String>)>, ErrorData> {
    if let Some(project_root) = request.project_root.as_deref() {
        let eco = request.ecosystem.clone();
        let library = request.library.clone();
        let version = request.version.clone();
        let query = request.query.clone();
        let root = Path::new(project_root).to_path_buf();
        return resolve_project_package(
            eco.as_deref(),
            &root,
            library.as_deref(),
            version.as_deref(),
            &query,
        )
        .map(|(eco, package, resolved_version)| Some((eco, package, Some(resolved_version))))
        .map_err(resolution_error);
    }
    let Some(library) = request
        .library
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let ecosystem = sag2agent_core::domain::library::Ecosystem::parse(
        request.ecosystem.as_deref().unwrap_or("crates.io"),
    )
    .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
    let library_id = sag2agent_core::domain::library::LibraryId::parse(ecosystem.clone(), library)
        .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
    let version = request
        .version
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("latest"))
        .map(ToString::to_string);
    Ok(Some((
        ecosystem.as_str().to_string(),
        library_id.name,
        version,
    )))
}

fn resolution_error(message: String) -> ErrorData {
    if is_resolution_ambiguity(&message) {
        ErrorData::invalid_params(message, None)
    } else {
        ErrorData::internal_error(message, None)
    }
}

/// 在自动采集关闭或远端失败时，从本地知识库解析项目/显式依赖并填充请求身份。
async fn prepare_offline_target(
    store: Arc<SqliteStore>,
    request: &mut QueryRequest,
    reason: &str,
    allow_missing: bool,
) -> Result<AcquisitionOutcome, ErrorData> {
    let target = tokio::task::spawn_blocking({
        let request = request.clone();
        move || resolve_query_target(&request)
    })
    .await
    .map_err(|error| {
        ErrorData::internal_error(
            format!("project dependency resolution failed: {error}"),
            None,
        )
    })?;
    let target = match target.map_err(|error| error.message) {
        Ok(target) => target,
        // 依赖解析歧义是业务结果：如实告知无法唯一定位精确版本。
        Err(message) if is_resolution_ambiguity(&message) => {
            return create_business_response(
                Arc::clone(&store),
                request.clone(),
                QueryStatus::Ambiguous,
                format!("{reason}; {message}"),
            )
            .await
            .map(AcquisitionOutcome::Finished);
        }
        Err(message) => return Err(ErrorData::internal_error(message, None)),
    };
    let Some((ecosystem, package_name, version)) = target else {
        return Ok(AcquisitionOutcome::Continue(AcquisitionMetadata {
            freshness: Some(Freshness::Unverified),
            version_match: None,
            message: Some(reason.to_string()),
        }));
    };
    let lookup = tokio::task::spawn_blocking({
        let store = Arc::clone(&store);
        let ecosystem = ecosystem.clone();
        let package_name = package_name.clone();
        move || store.list_versions(Some(&ecosystem), &package_name)
    })
    .await
    .map_err(|error| {
        ErrorData::internal_error(format!("local knowledge check failed: {error}"), None)
    })?
    .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    let versions = match lookup {
        LibraryLookup::Found { versions, .. } => versions,
        LibraryLookup::NotFound | LibraryLookup::Ambiguous { .. } => Vec::new(),
    };
    let local_exact = match version.as_deref() {
        Some(version) => versions.iter().any(|entry| entry.version == version),
        None => !versions.is_empty(),
    };
    if !local_exact && !allow_missing {
        return create_business_response(
            Arc::clone(&store),
            request.clone(),
            QueryStatus::NoEvidence,
            format!(
                "{reason}; no local exact-version snapshot is indexed for {ecosystem}:{package_name}{}",
                version
                    .as_deref()
                    .map(|version| format!("@{version}"))
                    .unwrap_or_default()
            ),
        )
        .await
        .map(AcquisitionOutcome::Finished);
    }
    request.library = Some(package_name.clone());
    request.ecosystem = Some(ecosystem.clone());
    if version.is_some() {
        request.version = version;
    }
    let (version_match, message) = if local_exact {
        (Some(VersionMatch::Exact), None)
    } else {
        (
            Some(VersionMatch::NoVersion),
            Some(format!(
                "{reason}; the resolved version is not indexed locally"
            )),
        )
    };
    Ok(AcquisitionOutcome::Continue(AcquisitionMetadata {
        freshness: Some(Freshness::Unverified),
        version_match,
        message,
    }))
}

async fn offline_project_root_resolution(
    store: Arc<SqliteStore>,
    request: &mut QueryRequest,
) -> Result<AcquisitionOutcome, ErrorData> {
    prepare_offline_target(store, request, "automatic acquisition is disabled", false).await
}

async fn has_local_snapshot(
    store: Arc<SqliteStore>,
    request: QueryRequest,
) -> Result<bool, ErrorData> {
    tokio::task::spawn_blocking(move || {
        let Some((ecosystem, library, version)) = resolve_query_target(&request)
            .map_err(|error| ErrorData::internal_error(error.message, None))?
        else {
            return Ok(false);
        };
        match store
            .list_versions(Some(&ecosystem), &library)
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?
        {
            LibraryLookup::Found { versions, .. } => Ok(versions.iter().any(|entry| {
                version
                    .as_deref()
                    .is_none_or(|version| entry.version == version)
            })),
            LibraryLookup::NotFound | LibraryLookup::Ambiguous { .. } => Ok(false),
        }
    })
    .await
    .map_err(|error| {
        ErrorData::internal_error(format!("local knowledge check failed: {error}"), None)
    })?
}

fn structured_response(response: QueryResponse) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::structured(
        serde_json::to_value(response).map_err(|error| {
            ErrorData::internal_error(
                format!("failed to serialize query_docs response: {error}"),
                None,
            )
        })?,
    ))
}

/// 根据契约类型构建 MCP 工具定义，确保输入模式根类型为 `object`。
fn build_tool<I, O>(name: &'static str, description: &'static str) -> Tool
where
    I: schemars::JsonSchema,
    O: schemars::JsonSchema,
{
    let mut tool = Tool::default();
    tool.name = Cow::Borrowed(name);
    tool.description = Some(Cow::Borrowed(description));
    tool.input_schema = schema_object::<I>();
    tool.output_schema = Some(schema_object::<O>());
    tool
}

/// 将 schemars 生成的 Schema 转换为 MCP 的 `JsonObject`。
fn schema_object<T: schemars::JsonSchema>() -> Arc<JsonObject> {
    let schema = serde_json::to_value(schemars::schema_for!(T)).unwrap_or_else(|error| {
        serde_json::json!({
            "type": "object",
            "description": format!("schema serialization fallback: {error}"),
        })
    });
    let object: JsonObject = match schema {
        serde_json::Value::Object(mut map) => {
            map.remove("title");
            map.remove("description");
            map
        }
        _ => JsonObject::new(),
    };
    Arc::new(object)
}

fn query_error(error: &QueryError) -> ErrorData {
    match error {
        QueryError::EmptyQuery | QueryError::InvalidLibrary(_) | QueryError::InvalidVersion(_) => {
            ErrorData::invalid_params(error.to_string(), None)
        }
        QueryError::Retrieval(_) | QueryError::Store(_) => {
            ErrorData::internal_error(error.to_string(), None)
        }
    }
}

fn read_doc_error(error: &ReadDocError) -> ErrorData {
    match error {
        ReadDocError::EmptyDocumentId => ErrorData::invalid_params(error.to_string(), None),
        ReadDocError::Store(_) => ErrorData::internal_error(error.to_string(), None),
    }
}

/// 通过 `stdio` 运行 MCP 服务器，直到客户端关闭连接。
///
/// # Errors
///
/// 初始化或运行 MCP 服务失败时返回 [`CliError::Mcp`]。
pub async fn serve(store: Arc<SqliteStore>) -> Result<(), CliError> {
    let judge = match SystemOneNoulJudge::from_env().await {
        Ok(judge) => judge.map(Arc::new),
        Err(error) => {
            tracing::warn!(%error, "remote JEV is unavailable; using BM25 retrieval");
            None
        }
    };
    let jev_enabled = judge.is_some();
    let server = KnowledgeServer::new(store, judge);
    let running = server
        .serve(stdio())
        .await
        .map_err(|error| CliError::Mcp(error.to_string()))?;
    tracing::info!(
        server = SERVER_NAME,
        remote_jev_configured = jev_enabled,
        "MCP server listening on stdio; retrieval_mode is reported per query after actual execution"
    );
    running
        .waiting()
        .await
        .map_err(|error| CliError::Mcp(error.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_acquisition_is_default_on_and_scoped_to_supported_ecosystems() {
        assert!(auto_acquire_enabled_value(None));
        assert!(auto_acquire_enabled_value(Some("true")));
        assert!(!auto_acquire_enabled_value(Some("false")));
        assert!(!auto_acquire_enabled_value(Some("0")));

        let rust_request = QueryRequest {
            query: "async runtime".to_string(),
            library: Some("tokio".to_string()),
            ecosystem: None,
            version: None,
            project_root: None,
        };
        assert!(should_auto_acquire(&rust_request));
        for ecosystem in ["npm", "pypi", "python", "node"] {
            let supported = QueryRequest {
                ecosystem: Some(ecosystem.to_string()),
                ..rust_request.clone()
            };
            assert!(
                should_auto_acquire(&supported),
                "{ecosystem} should auto-acquire"
            );
        }
        let unsupported_ecosystem = QueryRequest {
            ecosystem: Some("maven".to_string()),
            ..rust_request.clone()
        };
        assert!(!should_auto_acquire(&unsupported_ecosystem));
        let project_request = QueryRequest {
            library: None,
            ecosystem: None,
            project_root: Some("C:/authorized/project".to_string()),
            ..rust_request
        };
        assert!(should_auto_acquire(&project_request));
    }

    #[tokio::test]
    async fn request_cancellation_drops_in_flight_tool_work() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropSignal(Arc<AtomicBool>);

        impl Drop for DropSignal {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let operation = {
            let dropped = Arc::clone(&dropped);
            async move {
                let _signal = DropSignal(dropped);
                let _ = started_tx.send(());
                std::future::pending::<Result<(), ErrorData>>().await
            }
        };
        let task = tokio::spawn(race_request_cancellation(operation, async move {
            let _ = cancel_rx.await;
        }));
        started_rx.await.expect("tool operation started");
        cancel_tx.send(()).expect("cancellation receiver exists");

        let error = task
            .await
            .expect("cancellation task completes")
            .unwrap_err();
        assert_eq!(error.code, rmcp::model::ErrorCode(-32800));
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn query_parameters_are_validated_before_network_or_project_reads() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(SqliteStore::open(dir.path().join("kb.db")).expect("open store"));
        let server = KnowledgeServer::new(store, None);
        let empty = QueryRequest {
            query: "  ".to_string(),
            library: Some("tokio".to_string()),
            ecosystem: None,
            version: None,
            project_root: None,
        };
        assert_eq!(
            validate_query_request(&server, &empty)
                .await
                .unwrap_err()
                .code,
            rmcp::model::ErrorCode(-32602)
        );
        let invalid_version = QueryRequest {
            query: "runtime".to_string(),
            version: Some("^1.0".to_string()),
            ..empty
        };
        assert!(
            validate_query_request(&server, &invalid_version)
                .await
                .is_ok()
        );
    }

    #[test]
    fn tool_definitions_have_object_schemas_and_two_tools() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(SqliteStore::open(dir.path().join("kb.db")).expect("open store"));
        let server = KnowledgeServer::new(store, None);
        assert_eq!(server.tools.len(), 2);
        for tool in server.tools.iter() {
            assert_eq!(
                tool.input_schema.get("type").and_then(|v| v.as_str()),
                Some("object")
            );
        }
        assert!(server.get_tool("query_docs").is_some());
        assert!(server.get_tool("read_doc").is_some());
        assert!(server.get_tool("unknown").is_none());
    }
}
