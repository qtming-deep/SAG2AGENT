//! Autonomous exact-version acquisition from Cargo.lock, crates.io, and docs.rs.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use reqwest::Url;
use sag2agent_core::domain::chunking::ChunkingConfig;
use sag2agent_core::domain::library::{Ecosystem, ExactVersion, LibraryId, select_latest_version};
use sag2agent_core::domain::retrieval::{Freshness, VersionMatch};
use sag2agent_core::error::{DomainError, StoreError};
use sag2agent_core::ports::repository::{
    BatchIngestCommand, BatchIngestRecord, KnowledgeRepository, LibraryLookup, PreparedDocument,
    SourceState, SourceStateUpdate,
};
use uuid::Uuid;

use super::docs_rs::{parse_docs_archive, validate_archive_filename};
use super::http::{HttpError, HttpResponse, SafeHttpClient};
use super::registry::{CratesIndexClient, CratesIndexError};
use super::registry_docs::{
    NPM_REGISTRY_HOST, PYPI_HOST, parse_npm_metadata, parse_npm_tarball, parse_pypi_description,
    parse_pypi_metadata,
};
use crate::sqlite::SqliteStore;

const ARCHIVE_MAX_BYTES: usize = 64 * 1024 * 1024;
const REGISTRY_METADATA_MAX_BYTES: usize = 8 * 1024 * 1024;
const NPM_TARBALL_MAX_BYTES: usize = 32 * 1024 * 1024;
const LEASE_DURATION: ChronoDuration = ChronoDuration::minutes(5);
const LEASE_WAIT: Duration = Duration::from_millis(100);
const MAX_LEASE_WAIT_ATTEMPTS: usize = 150;
const ARCHIVE_HOST: &str = "docs.rs";
const SUCCESS_REVALIDATION_INTERVAL: ChronoDuration = ChronoDuration::minutes(15);
const FAILURE_RETRY_INTERVAL: ChronoDuration = ChronoDuration::seconds(30);
/// 已索引快照超过 15 分钟重验证周期后，允许后台刷新的软宽限窗口。
/// 前台查询在此窗口内仍同步重验证，避免刚过边界的查询返回未验证结果；
/// 超过宽限窗口后前台立即返回本地快照并标 `Unverified`，由后台完成条件重验证。
const STALE_WHILE_REVALIDATE_GRACE: ChronoDuration = ChronoDuration::seconds(30);
/// 进程内允许的并发后台条件重验证上限。
const MAX_BACKGROUND_REFRESHES: usize = 3;

/// 自动采集支持的官方文档来源类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    DocsRs,
    Npm,
    Pypi,
}

impl SourceKind {
    fn from_ecosystem(ecosystem: &Ecosystem) -> Result<Self, AcquisitionError> {
        match ecosystem.as_str() {
            Ecosystem::CRATES_IO => Ok(Self::DocsRs),
            "npm" => Ok(Self::Npm),
            "pypi" => Ok(Self::Pypi),
            other => Err(AcquisitionError::InvalidRequest(format!(
                "automatic acquisition supports crates.io, npm, and pypi; ecosystem '{other}' is not supported"
            ))),
        }
    }

    const fn primary_host(self) -> &'static str {
        match self {
            Self::DocsRs => ARCHIVE_HOST,
            Self::Npm => NPM_REGISTRY_HOST,
            Self::Pypi => PYPI_HOST,
        }
    }

    const fn primary_limit(self) -> usize {
        match self {
            Self::DocsRs => ARCHIVE_MAX_BYTES,
            Self::Npm | Self::Pypi => REGISTRY_METADATA_MAX_BYTES,
        }
    }

    const fn not_found_message(self) -> &'static str {
        match self {
            Self::DocsRs => "official documentation archive returned HTTP 404",
            Self::Npm | Self::Pypi => "official registry returned HTTP 404 for this exact version",
        }
    }
}

/// 构造官方精确版本文档来源 URL（crates.io→docs.rs、npm→registry.npmjs.org、PyPI→pypi.org）。
///
/// # Errors
///
/// 生态不受支持或包名/版本无法构成合法 URL 时返回 [`AcquisitionError::InvalidRequest`]。
pub fn source_url_for(
    ecosystem: &Ecosystem,
    package: &str,
    version: &str,
) -> Result<Url, AcquisitionError> {
    let raw = match SourceKind::from_ecosystem(ecosystem)? {
        SourceKind::DocsRs => docs_rs_archive_url(package, version),
        SourceKind::Npm => format!("https://{NPM_REGISTRY_HOST}/{package}/{version}"),
        SourceKind::Pypi => format!("https://{PYPI_HOST}/pypi/{package}/{version}/json"),
    };
    Url::parse(&raw).map_err(|_| {
        AcquisitionError::InvalidRequest("cannot construct official documentation URL".to_string())
    })
}

/// A resolved, checked knowledge snapshot ready for local retrieval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcquisitionResult {
    /// Canonical package identity.
    pub library: LibraryId,
    /// Exact version selected from Cargo.lock or the sparse index.
    pub version: ExactVersion,
    /// Version-match semantics returned to the caller.
    pub version_match: VersionMatch,
    /// Current immutable knowledge snapshot.
    pub snapshot_id: String,
    /// Whether the remote source was verified during this query.
    pub freshness: Freshness,
    /// Explanation for stale cache or synchronization state.
    pub message: Option<String>,
}

/// Automatic acquisition failure with business-level ambiguity and outage distinctions.
#[derive(Debug, thiserror::Error)]
pub enum AcquisitionError {
    /// Project or version input cannot be resolved without guessing.
    #[error("{0}")]
    Ambiguous(String),
    /// Request or project path is invalid.
    #[error("{0}")]
    InvalidRequest(String),
    /// 官方精确版本文档归档不存在。
    #[error("{0}")]
    NotFound(String),
    /// No usable remote documentation is available and no prior snapshot can serve the query.
    #[error("{0}")]
    Unavailable(String),
    /// Local knowledge storage failed.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Acquires exact-version Rust crate documentation on demand and reuses immutable local snapshots.
#[derive(Debug, Clone)]
pub struct AutomaticKnowledgeAcquirer {
    chunking: ChunkingConfig,
    in_flight: Arc<Mutex<std::collections::HashSet<String>>>,
}

impl Default for AutomaticKnowledgeAcquirer {
    fn default() -> Self {
        Self::new(ChunkingConfig::default())
    }
}

// 任务被取消或提前退出时也必须归还名额，否则常驻 MCP 服务会永久停止刷新。
struct RefreshSlot {
    in_flight: Arc<Mutex<std::collections::HashSet<String>>>,
    key: String,
}

impl Drop for RefreshSlot {
    fn drop(&mut self) {
        if let Ok(mut active) = self.in_flight.lock() {
            active.remove(&self.key);
        }
    }
}

impl AutomaticKnowledgeAcquirer {
    /// Create an acquirer with the project chunking policy.
    #[must_use]
    pub fn new(chunking: ChunkingConfig) -> Self {
        Self {
            chunking,
            in_flight: Arc::new(Mutex::new(std::collections::HashSet::new())),
        }
    }

    /// Resolve a Cargo project or explicit crate, validate the docs.rs archive, and publish it.
    ///
    /// The source is `https://docs.rs/crate/{name}/{version}/download`. The archive is fetched
    /// conditionally when validators exist, parsed off the async runtime, and committed as one
    /// source snapshot. A failed refresh can return the prior local snapshot with `Stale` status.
    ///
    /// # Errors
    ///
    /// Returns [`AcquisitionError`] for ambiguity, invalid input, storage failures, or when no
    /// usable source and no prior local snapshot exist.
    pub async fn acquire(
        &self,
        store: &SqliteStore,
        project_root: Option<&Path>,
        requested_library: Option<&str>,
        requested_version: Option<&str>,
        query: &str,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        self.acquire_library(
            store,
            project_root,
            None,
            requested_library,
            requested_version,
            query,
        )
        .await
    }

    /// 按生态解析项目或显式库身份，并采集精确版本的官方文档。
    ///
    /// `requested_ecosystem` 为空时按 `crates.io` 处理；支持 `crates.io`、`npm`、`pypi`。
    ///
    /// # Errors
    ///
    /// 返回 [`AcquisitionError`] 表示解析歧义、非法输入、存储失败或来源不可用。
    pub async fn acquire_library(
        &self,
        store: &SqliteStore,
        project_root: Option<&Path>,
        requested_ecosystem: Option<&str>,
        requested_library: Option<&str>,
        requested_version: Option<&str>,
        query: &str,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        self.acquire_with_refresh_mode(
            store,
            project_root,
            requested_ecosystem,
            requested_library,
            requested_version,
            query,
            true,
        )
        .await
    }

    /// 显式同步入口：禁用后台重验证，确保命令返回时来源状态已完成校验。
    ///
    /// # Errors
    ///
    /// 返回 [`AcquisitionError`] 表示解析歧义、非法输入、存储失败或来源不可用。
    pub async fn acquire_without_background_refresh(
        &self,
        store: &SqliteStore,
        project_root: Option<&Path>,
        requested_ecosystem: Option<&str>,
        requested_library: Option<&str>,
        requested_version: Option<&str>,
        query: &str,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        self.acquire_with_refresh_mode(
            store,
            project_root,
            requested_ecosystem,
            requested_library,
            requested_version,
            query,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn acquire_with_refresh_mode(
        &self,
        store: &SqliteStore,
        project_root: Option<&Path>,
        requested_ecosystem: Option<&str>,
        requested_library: Option<&str>,
        requested_version: Option<&str>,
        query: &str,
        allow_background_refresh: bool,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        if project_root.is_none()
            && requested_version
                .map(str::trim)
                .is_none_or(|value| value.is_empty() || value.eq_ignore_ascii_case("latest"))
            && let Some(cached) = self
                .cached_latest_snapshot(store, requested_ecosystem, requested_library)
                .await?
        {
            return Ok(cached);
        }
        let target = self
            .resolve_target(
                project_root,
                requested_ecosystem,
                requested_library,
                requested_version,
                query,
            )
            .await?;
        self.acquire_resolved(store, target, allow_background_refresh)
            .await
    }

    async fn acquire_resolved(
        &self,
        store: &SqliteStore,
        target: ResolvedTarget,
        allow_background_refresh: bool,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        let source = source_url_for(
            &target.library.ecosystem,
            &target.library.name,
            target.version.as_str(),
        )?;
        let source_url = source.to_string();
        let source_library = target.library.clone();
        let source_version = target.version.clone();
        let source_text = source_url.clone();
        let state = blocking_store(store, move |store| {
            store.source_state(&source_library, &source_version, &source_text)
        })
        .await?
        .unwrap_or(SourceState {
            etag: None,
            last_modified: None,
            last_checked_at: None,
            last_status: None,
            last_error: None,
            indexed: false,
        });
        if let Some(cached) = self.cached_source_result(store, &target, &state).await? {
            return Ok(cached);
        }
        if allow_background_refresh
            && state.indexed
            && state.last_status.as_deref() != Some("error")
            && state.last_checked_at.as_deref().is_some_and(|checked_at| {
                chrono::DateTime::parse_from_rfc3339(checked_at).is_ok_and(|parsed| {
                    let age = Utc::now().signed_duration_since(parsed.with_timezone(&Utc));
                    age > SUCCESS_REVALIDATION_INTERVAL + STALE_WHILE_REVALIDATE_GRACE
                })
            })
        {
            return self
                .refresh_in_background(store, target, &source_url, &source, &state)
                .await;
        }
        self.with_sync_lease(store, target, &source_url, &source, &state)
            .await
    }

    /// 过期本地快照先返回给前台，并由后台唯一任务执行条件重验证。
    async fn refresh_in_background(
        &self,
        store: &SqliteStore,
        target: ResolvedTarget,
        source_url: &str,
        source: &Url,
        state: &SourceState,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        let key = format!(
            "refresh_{}",
            crate::sqlite::stable_id(
                "src",
                &[
                    target.library.ecosystem.as_str(),
                    &target.library.name,
                    target.version.as_str(),
                    source_url,
                ],
            )
        );
        let (slot, message) = self.reserve_refresh(key);
        if let Some(slot) = slot {
            let acquirer = self.clone();
            let store = store.clone();
            let refresh_target = target.clone();
            let refresh_url = source_url.to_string();
            let refresh_source = source.clone();
            let refresh_state = state.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let result = acquirer
                    .with_sync_lease(
                        &store,
                        refresh_target,
                        &refresh_url,
                        &refresh_source,
                        &refresh_state,
                    )
                    .await;
                if let Err(error) = result {
                    tracing::warn!("background documentation revalidation failed: {error}");
                }
            });
        }
        self.existing_snapshot(
            store,
            target,
            Freshness::Unverified,
            Some(message.to_string()),
        )
        .await
    }

    fn reserve_refresh(&self, key: String) -> (Option<RefreshSlot>, &'static str) {
        const ACTIVE: &str = "background source revalidation in progress";
        let Ok(mut active) = self.in_flight.lock() else {
            return (None, "background source revalidation unavailable");
        };
        if active.contains(&key) {
            return (None, ACTIVE);
        }
        if active.len() >= MAX_BACKGROUND_REFRESHES {
            return (
                None,
                "background source revalidation deferred: capacity reached",
            );
        }
        active.insert(key.clone());
        (
            Some(RefreshSlot {
                in_flight: Arc::clone(&self.in_flight),
                key,
            }),
            ACTIVE,
        )
    }

    async fn cached_source_result(
        &self,
        store: &SqliteStore,
        target: &ResolvedTarget,
        state: &SourceState,
    ) -> Result<Option<AcquisitionResult>, AcquisitionError> {
        if !state.indexed
            && state.last_status.as_deref() == Some("not_found")
            && within_interval(
                state.last_checked_at.as_deref(),
                Utc::now(),
                SUCCESS_REVALIDATION_INTERVAL,
            )
        {
            return Err(AcquisitionError::NotFound(format!(
                "no published documentation archive exists for {}@{}",
                target.library.name, target.version
            )));
        }
        if !state.indexed
            && state.last_status.as_deref() == Some("error")
            && within_interval(
                state.last_checked_at.as_deref(),
                Utc::now(),
                FAILURE_RETRY_INTERVAL,
            )
        {
            return Err(AcquisitionError::Unavailable(
                state
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "recent documentation acquisition failed".to_string()),
            ));
        }
        if state.indexed
            && state.last_status.as_deref() != Some("error")
            && within_interval(
                state.last_checked_at.as_deref(),
                Utc::now(),
                SUCCESS_REVALIDATION_INTERVAL,
            )
        {
            return self
                .existing_snapshot(store, target.clone(), Freshness::Verified, None)
                .await
                .map(Some);
        }
        if state.indexed
            && state.last_status.as_deref() == Some("error")
            && within_interval(
                state.last_checked_at.as_deref(),
                Utc::now(),
                FAILURE_RETRY_INTERVAL,
            )
        {
            return self
                .existing_snapshot(
                    store,
                    target.clone(),
                    Freshness::Stale,
                    state.last_error.clone(),
                )
                .await
                .map(Some);
        }
        Ok(None)
    }

    async fn with_sync_lease(
        &self,
        store: &SqliteStore,
        target: ResolvedTarget,
        source_url: &str,
        source: &Url,
        state: &SourceState,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        let lease_key = format!(
            "sync_{}",
            crate::sqlite::stable_id(
                "src",
                &[
                    target.library.ecosystem.as_str(),
                    &target.library.name,
                    target.version.as_str(),
                    source_url,
                ],
            )
        );
        let owner = Uuid::new_v4().simple().to_string();
        let now = Utc::now();
        let now_text = now.to_rfc3339();
        let expires_at = (now + LEASE_DURATION).to_rfc3339();
        let lease_key_for_store = lease_key.clone();
        let lease_owner = owner.clone();
        let acquired = blocking_store(store, move |store| {
            store.try_acquire_sync_lease(&lease_key_for_store, &lease_owner, &now_text, &expires_at)
        })
        .await?;
        if !acquired {
            return if state.indexed {
                self.existing_snapshot(
                    store,
                    target,
                    Freshness::Stale,
                    Some("another process is validating this documentation source".to_string()),
                )
                .await
            } else {
                self.wait_for_other_process(store, target, source_url).await
            };
        }

        let lease = SyncLeaseGuard::new(store.clone(), lease_key, owner);
        let result = self
            .sync_under_lease(store, target, source_url, source, state)
            .await;
        match result {
            Err(error) => Err(error),
            Ok(value) => lease.release().await.map(|()| value),
        }
    }

    async fn cached_latest_snapshot(
        &self,
        store: &SqliteStore,
        requested_ecosystem: Option<&str>,
        requested_library: Option<&str>,
    ) -> Result<Option<AcquisitionResult>, AcquisitionError> {
        let Some(requested_library) = requested_library
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let ecosystem = Ecosystem::parse(requested_ecosystem.unwrap_or(Ecosystem::CRATES_IO))
            .map_err(|error| invalid_domain(&error))?;
        SourceKind::from_ecosystem(&ecosystem)?;
        let library = LibraryId::parse(ecosystem.clone(), requested_library)
            .map_err(|error| invalid_domain(&error))?;
        let lookup_library = library.name.clone();
        let lookup = blocking_store(store, move |store| {
            store.list_versions(Some(ecosystem.as_str()), &lookup_library)
        })
        .await?;
        let LibraryLookup::Found { versions, .. } = lookup else {
            return Ok(None);
        };
        let Some(version_text) =
            select_latest_version(versions.iter().map(|entry| entry.version.as_str()))
        else {
            return Ok(None);
        };
        let Ok(version) = ExactVersion::parse(version_text) else {
            return Ok(None);
        };
        let target = ResolvedTarget {
            library,
            version,
            version_match: VersionMatch::Latest,
        };
        let source_url = source_url_for(
            &target.library.ecosystem,
            &target.library.name,
            target.version.as_str(),
        )?
        .to_string();
        let source_library = target.library.clone();
        let source_version = target.version.clone();
        let state = blocking_store(store, move |store| {
            store.source_state(&source_library, &source_version, &source_url)
        })
        .await?
        .unwrap_or(SourceState {
            etag: None,
            last_modified: None,
            last_checked_at: None,
            last_status: None,
            last_error: None,
            indexed: false,
        });
        if state.indexed {
            return self.cached_source_result(store, &target, &state).await;
        }
        Ok(None)
    }

    async fn resolve_target(
        &self,
        project_root: Option<&Path>,
        requested_ecosystem: Option<&str>,
        requested_library: Option<&str>,
        requested_version: Option<&str>,
        query: &str,
    ) -> Result<ResolvedTarget, AcquisitionError> {
        let ecosystem_name = crate::acquisition::project::detect_ecosystem(
            requested_ecosystem,
            project_root.unwrap_or_else(|| Path::new("")),
        )
        .map_err(AcquisitionError::Ambiguous)?;
        let ecosystem =
            Ecosystem::parse(&ecosystem_name).map_err(|error| invalid_domain(&error))?;
        let kind = SourceKind::from_ecosystem(&ecosystem)?;
        if let Some(project_root) = project_root {
            let root = project_root.to_path_buf();
            let eco_for_resolve = Some(ecosystem.as_str().to_string());
            let library_arg = requested_library.map(ToString::to_string);
            let version_arg = requested_version.map(ToString::to_string);
            let query_arg = query.to_string();
            let resolved = tokio::task::spawn_blocking(move || {
                crate::acquisition::project::resolve_project_package(
                    eco_for_resolve.as_deref(),
                    &root,
                    library_arg.as_deref(),
                    version_arg.as_deref(),
                    &query_arg,
                )
            })
            .await
            .map_err(|_| {
                AcquisitionError::Unavailable(
                    "project dependency resolution was cancelled".to_string(),
                )
            })?
            .map_err(classify_resolution_error)?;
            // 统一解析结果按 `(ecosystem, package_name, version)` 返回；忽略生态字段会
            // 把生态名当成包名，构造出 `docs.rs/crate/crates.io/tokio/download` 这类 400 URL。
            let (_resolved_ecosystem, package_name, version_text) = resolved;
            let library = LibraryId::parse(ecosystem, &package_name)
                .map_err(|error| invalid_domain(&error))?;
            let version =
                ExactVersion::parse(&version_text).map_err(|error| invalid_domain(&error))?;
            return Ok(ResolvedTarget {
                library,
                version,
                version_match: VersionMatch::Exact,
            });
        }

        let Some(requested_library) = requested_library
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Err(AcquisitionError::Ambiguous(
                "provide a project root or an explicit library name".to_string(),
            ));
        };
        let library = LibraryId::parse(ecosystem, requested_library)
            .map_err(|error| invalid_domain(&error))?;
        let version_value = requested_version
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let (version, version_match) = match version_value {
            None => (
                self.latest_registry_version(kind, &library).await?,
                VersionMatch::Latest,
            ),
            Some(value) if value.eq_ignore_ascii_case("latest") => (
                self.latest_registry_version(kind, &library).await?,
                VersionMatch::Latest,
            ),
            Some(value) => {
                validate_exact_version_for_kind(kind, value)?;
                (
                    ExactVersion::parse(value).map_err(|error| invalid_domain(&error))?,
                    VersionMatch::Exact,
                )
            }
        };
        Ok(ResolvedTarget {
            library,
            version,
            version_match,
        })
    }

    async fn latest_registry_version(
        &self,
        kind: SourceKind,
        library: &LibraryId,
    ) -> Result<ExactVersion, AcquisitionError> {
        if kind == SourceKind::DocsRs {
            return self.latest_stable_version(&library.name).await;
        }
        let url_text = match kind {
            SourceKind::Npm => format!("https://{NPM_REGISTRY_HOST}/{}/latest", library.name),
            SourceKind::Pypi => format!("https://{PYPI_HOST}/pypi/{}/json", library.name),
            SourceKind::DocsRs => unreachable!("handled above"),
        };
        let url = Url::parse(&url_text).map_err(|_| {
            AcquisitionError::InvalidRequest("cannot construct registry metadata URL".to_string())
        })?;
        let response = SafeHttpClient
            .get(
                &url,
                kind.primary_host(),
                None,
                None,
                REGISTRY_METADATA_MAX_BYTES,
            )
            .await
            .map_err(|error| registry_http_error(error, &library.name))?;
        let version = match kind {
            SourceKind::Npm => {
                parse_npm_metadata(&response.body)
                    .map_err(|error| AcquisitionError::Unavailable(error.to_string()))?
                    .version
            }
            SourceKind::Pypi => {
                parse_pypi_metadata(&response.body)
                    .map_err(|error| AcquisitionError::Unavailable(error.to_string()))?
                    .0
            }
            SourceKind::DocsRs => unreachable!("handled above"),
        };
        ExactVersion::parse(&version).map_err(|error| invalid_domain(&error))
    }

    async fn latest_stable_version(
        &self,
        package_name: &str,
    ) -> Result<ExactVersion, AcquisitionError> {
        CratesIndexClient
            .latest_stable_version(package_name)
            .await
            .map_err(|error| match error {
                CratesIndexError::NotFound(message) => AcquisitionError::NotFound(message),
                CratesIndexError::InvalidRequest(message) => {
                    AcquisitionError::InvalidRequest(message)
                }
                CratesIndexError::Unavailable(message) => AcquisitionError::Unavailable(message),
            })
    }

    async fn sync_under_lease(
        &self,
        store: &SqliteStore,
        target: ResolvedTarget,
        source_url: &str,
        source: &Url,
        state: &SourceState,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        let kind = SourceKind::from_ecosystem(&target.library.ecosystem)?;
        let response = match SafeHttpClient
            .get(
                source,
                kind.primary_host(),
                state.etag.as_deref(),
                state.last_modified.as_deref(),
                kind.primary_limit(),
            )
            .await
        {
            Ok(response) => response,
            Err(HttpError::Status(reqwest::StatusCode::NOT_FOUND)) if !state.indexed => {
                self.mark_not_found(store, &target, source_url, kind)
                    .await?;
                return Err(AcquisitionError::NotFound(format!(
                    "no published documentation exists for {}@{}",
                    target.library.name, target.version
                )));
            }
            Err(error) => {
                return self
                    .fail_or_use_stale(store, target, source_url, state, error.to_string())
                    .await;
            }
        };
        if response.status == reqwest::StatusCode::NOT_MODIFIED {
            return self
                .handle_not_modified(store, target, source_url, state, response)
                .await;
        }
        let etag = response.etag.clone();
        let last_modified = response.last_modified.clone();
        let documents = match self
            .extract_documents(kind, &target, source, response)
            .await
        {
            Ok(documents) => documents,
            Err(error) => {
                return self
                    .fail_or_use_stale(store, target, source_url, state, error)
                    .await;
            }
        };
        let record = match self
            .publish_documents(store, &target, source_url, documents, etag, last_modified)
            .await
        {
            Ok(record) => record,
            Err(error) => {
                return self
                    .fail_or_use_stale(store, target, source_url, state, error.to_string())
                    .await;
            }
        };
        Ok(AcquisitionResult {
            library: target.library,
            version: target.version,
            version_match: target.version_match,
            snapshot_id: record.snapshot_id,
            freshness: Freshness::Verified,
            message: None,
        })
    }

    async fn extract_documents(
        &self,
        kind: SourceKind,
        target: &ResolvedTarget,
        source: &Url,
        response: HttpResponse,
    ) -> Result<Vec<PreparedDocument>, String> {
        let package = target.library.name.clone();
        let version = target.version.as_str().to_string();
        let chunking = self.chunking;
        match kind {
            SourceKind::DocsRs => {
                validate_archive_response(&response, &package, &version)?;
                tokio::task::spawn_blocking(move || {
                    parse_docs_archive(&response.body, &package, &version, &chunking)
                })
                .await
                .map_err(|_| "documentation processing was cancelled".to_string())?
                .map_err(|error| error.to_string())
            }
            SourceKind::Npm => {
                let metadata =
                    parse_npm_metadata(&response.body).map_err(|error| error.to_string())?;
                if metadata.version != version {
                    return Err(format!(
                        "npm metadata version '{}' does not match requested version '{version}'",
                        metadata.version
                    ));
                }
                let tarball_url = Url::parse(&metadata.tarball)
                    .map_err(|_| "npm metadata tarball URL is invalid".to_string())?;
                validate_tarball_url(&tarball_url)?;
                let tarball = SafeHttpClient
                    .get(
                        &tarball_url,
                        NPM_REGISTRY_HOST,
                        None,
                        None,
                        NPM_TARBALL_MAX_BYTES,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                let tarball_text = tarball_url.to_string();
                tokio::task::spawn_blocking(move || {
                    parse_npm_tarball(&tarball.body, &package, &version, &tarball_text, &chunking)
                })
                .await
                .map_err(|_| "npm documentation processing was cancelled".to_string())?
                .map_err(|error| error.to_string())
            }
            SourceKind::Pypi => {
                let (metadata_version, description) =
                    parse_pypi_metadata(&response.body).map_err(|error| error.to_string())?;
                if metadata_version != version {
                    return Err(format!(
                        "PyPI metadata version '{metadata_version}' does not match requested version '{version}'"
                    ));
                }
                let _ = source;
                tokio::task::spawn_blocking(move || {
                    parse_pypi_description(&description, &package, &version, &chunking)
                })
                .await
                .map_err(|_| "PyPI documentation processing was cancelled".to_string())?
                .map_err(|error| error.to_string())
            }
        }
    }

    async fn mark_not_found(
        &self,
        store: &SqliteStore,
        target: &ResolvedTarget,
        source_url: &str,
        kind: SourceKind,
    ) -> Result<(), AcquisitionError> {
        let update = SourceStateUpdate {
            library: target.library.clone(),
            version: target.version.clone(),
            source_url: source_url.to_string(),
            etag: None,
            last_modified: None,
            checked_at: Utc::now().to_rfc3339(),
            status: "not_found".to_string(),
            error: Some(kind.not_found_message().to_string()),
        };
        blocking_store(store, move |store| store.update_source_state(&update)).await
    }

    async fn handle_not_modified(
        &self,
        store: &SqliteStore,
        target: ResolvedTarget,
        source_url: &str,
        state: &SourceState,
        response: HttpResponse,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        if !state.indexed {
            return self
                .fail_or_use_stale(
                    store,
                    target,
                    source_url,
                    state,
                    "remote source returned 304 without an indexed snapshot".to_string(),
                )
                .await;
        }
        let update = SourceStateUpdate {
            library: target.library.clone(),
            version: target.version.clone(),
            source_url: source_url.to_string(),
            etag: response.etag.or_else(|| state.etag.clone()),
            last_modified: response
                .last_modified
                .or_else(|| state.last_modified.clone()),
            checked_at: Utc::now().to_rfc3339(),
            status: "304".to_string(),
            error: None,
        };
        blocking_store(store, move |store| store.update_source_state(&update)).await?;
        self.existing_snapshot(store, target, Freshness::Verified, None)
            .await
    }

    async fn publish_documents(
        &self,
        store: &SqliteStore,
        target: &ResolvedTarget,
        source_url: &str,
        documents: Vec<PreparedDocument>,
        etag: Option<String>,
        last_modified: Option<String>,
    ) -> Result<BatchIngestRecord, AcquisitionError> {
        let checked_at = Utc::now().to_rfc3339();
        let command = BatchIngestCommand {
            library: target.library.clone(),
            version: target.version.clone(),
            source_url: source_url.to_string(),
            documents,
            etag,
            last_modified,
            checked_at: checked_at.clone(),
            ingested_at: checked_at,
        };
        blocking_store(store, move |store| store.ingest_batch(&command)).await
    }

    async fn fail_or_use_stale(
        &self,
        store: &SqliteStore,
        target: ResolvedTarget,
        source_url: &str,
        state: &SourceState,
        message: String,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        let update = SourceStateUpdate {
            library: target.library.clone(),
            version: target.version.clone(),
            source_url: source_url.to_string(),
            etag: state.etag.clone(),
            last_modified: state.last_modified.clone(),
            checked_at: Utc::now().to_rfc3339(),
            status: "error".to_string(),
            error: Some(message.chars().take(256).collect::<String>()),
        };
        blocking_store(store, move |store| store.update_source_state(&update)).await?;
        if state.indexed {
            return self
                .existing_snapshot(store, target, Freshness::Stale, Some(message))
                .await;
        }
        Err(AcquisitionError::Unavailable(format!(
            "no documentation snapshot is available: {message}"
        )))
    }

    async fn existing_snapshot(
        &self,
        store: &SqliteStore,
        target: ResolvedTarget,
        freshness: Freshness,
        message: Option<String>,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        let library = target.library.clone();
        let version = target.version.clone();
        let entry = blocking_store(store, move |store| {
            match store.list_versions(Some(library.ecosystem.as_str()), &library.name)? {
                LibraryLookup::Found { versions, .. } => Ok(versions
                    .into_iter()
                    .find(|entry| entry.version == version.as_str())),
                LibraryLookup::NotFound | LibraryLookup::Ambiguous { .. } => Ok(None),
            }
        })
        .await?;
        let entry = entry.ok_or_else(|| {
            AcquisitionError::Unavailable(
                "the indexed version has no published snapshot".to_string(),
            )
        })?;
        Ok(AcquisitionResult {
            library: target.library,
            version: target.version,
            version_match: target.version_match,
            snapshot_id: entry.snapshot_id,
            freshness,
            message,
        })
    }

    async fn wait_for_other_process(
        &self,
        store: &SqliteStore,
        target: ResolvedTarget,
        source_url: &str,
    ) -> Result<AcquisitionResult, AcquisitionError> {
        for _ in 0..MAX_LEASE_WAIT_ATTEMPTS {
            tokio::time::sleep(LEASE_WAIT).await;
            let current = target.clone();
            let url = source_url.to_string();
            let state = blocking_store(store, move |store| {
                store.source_state(&current.library, &current.version, &url)
            })
            .await?;
            let Some(state) = state else {
                continue;
            };
            if let Some(cached) = self.cached_source_result(store, &target, &state).await? {
                return Ok(cached);
            }
            if state.indexed {
                return self
                    .existing_snapshot(
                        store,
                        target,
                        Freshness::Stale,
                        Some("reused the previous snapshot while another process is refreshing this documentation source".to_string()),
                    )
                    .await;
            }
        }
        Err(AcquisitionError::Unavailable(
            "another process is still acquiring this documentation source".to_string(),
        ))
    }
}

struct SyncLeaseGuard {
    store: SqliteStore,
    key: String,
    owner: String,
    released: bool,
}

impl SyncLeaseGuard {
    fn new(store: SqliteStore, key: String, owner: String) -> Self {
        Self {
            store,
            key,
            owner,
            released: false,
        }
    }

    async fn release(mut self) -> Result<(), AcquisitionError> {
        let key = self.key.clone();
        let owner = self.owner.clone();
        let result = blocking_store(&self.store, move |store| {
            store.release_sync_lease(&key, &owner)
        })
        .await;
        if result.is_ok() {
            self.released = true;
        }
        result
    }
}

impl Drop for SyncLeaseGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let store = self.store.clone();
        let key = self.key.clone();
        let owner = self.owner.clone();
        let release = move || {
            if let Err(error) = store.release_sync_lease(&key, &owner) {
                tracing::warn!(%error, "failed to release documentation sync lease");
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(release);
        } else {
            std::thread::spawn(release);
        }
    }
}

#[derive(Debug, Clone)]
struct ResolvedTarget {
    library: LibraryId,
    version: ExactVersion,
    version_match: VersionMatch,
}

fn within_interval(
    checked_at: Option<&str>,
    now: chrono::DateTime<Utc>,
    interval: ChronoDuration,
) -> bool {
    checked_at
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| now.signed_duration_since(value.with_timezone(&Utc)))
        .is_some_and(|age| age >= ChronoDuration::zero() && age <= interval)
}

fn validate_exact_version_for_kind(kind: SourceKind, value: &str) -> Result<(), AcquisitionError> {
    let valid = match kind {
        SourceKind::DocsRs | SourceKind::Npm => semver::Version::parse(value).is_ok(),
        SourceKind::Pypi => {
            ExactVersion::parse(value).is_ok()
                && !value
                    .split(['.', '-', '_', '+'])
                    .any(|part| part.eq_ignore_ascii_case("x"))
        }
    };
    if valid {
        Ok(())
    } else {
        Err(AcquisitionError::Ambiguous(format!(
            "version '{value}' is not an exact version; pass a project root or an exact published version"
        )))
    }
}

fn registry_http_error(error: HttpError, package: &str) -> AcquisitionError {
    match error {
        HttpError::Status(reqwest::StatusCode::NOT_FOUND) => {
            AcquisitionError::NotFound(format!("official registry has no package '{package}'"))
        }
        other => AcquisitionError::Unavailable(other.to_string()),
    }
}

fn validate_tarball_url(url: &Url) -> Result<(), String> {
    let host_ok = url.host_str() == Some(NPM_REGISTRY_HOST);
    let scheme_ok = url.scheme() == "https";
    let no_userinfo = url.username().is_empty() && url.password().is_none();
    let port_ok = url.port().is_none();
    let path_ok = std::path::Path::new(url.path())
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("tgz"));
    if host_ok && scheme_ok && no_userinfo && port_ok && path_ok {
        Ok(())
    } else {
        Err("npm metadata returned an untrusted tarball URL".to_string())
    }
}

fn validate_archive_response(
    response: &HttpResponse,
    package: &str,
    version: &str,
) -> Result<(), String> {
    let is_zip = response
        .content_type
        .as_deref()
        .is_some_and(|content_type| content_type.to_ascii_lowercase().contains("zip"));
    if !is_zip {
        return Err("docs.rs returned a non-ZIP response for an archive request".to_string());
    }
    validate_archive_filename(response.content_disposition.as_deref(), package, version)
        .map_err(|error| error.to_string())
}

fn classify_resolution_error(error: String) -> AcquisitionError {
    if error.contains("ambiguous") || error.contains("no locked crates.io package") {
        AcquisitionError::Ambiguous(error)
    } else {
        AcquisitionError::InvalidRequest(error)
    }
}

fn invalid_domain(error: &DomainError) -> AcquisitionError {
    AcquisitionError::InvalidRequest(error.to_string())
}

async fn blocking_store<T, F>(store: &SqliteStore, operation: F) -> Result<T, AcquisitionError>
where
    T: Send + 'static,
    F: FnOnce(SqliteStore) -> Result<T, StoreError> + Send + 'static,
{
    let store = store.clone();
    tokio::task::spawn_blocking(move || operation(store))
        .await
        .map_err(|_| {
            AcquisitionError::Unavailable("local knowledge operation was cancelled".to_string())
        })?
        .map_err(AcquisitionError::Store)
}

/// Construct the stable official exact-version docs.rs archive URL.
#[must_use]
pub fn docs_rs_archive_url(package: &str, version: &str) -> String {
    format!("https://docs.rs/crate/{package}/{version}/download")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sag2agent_core::domain::chunking::ChunkDraft;
    use sag2agent_core::domain::document::DocumentFormat;
    use sag2agent_core::ports::repository::PreparedDocument;

    fn indexed_fixture() -> (tempfile::TempDir, SqliteStore, ResolvedTarget) {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(directory.path().join("knowledge.db")).unwrap();
        let library =
            LibraryId::parse(Ecosystem::parse(Ecosystem::CRATES_IO).unwrap(), "example").unwrap();
        let version = ExactVersion::parse("1.0.0").unwrap();
        let target = ResolvedTarget {
            library: library.clone(),
            version: version.clone(),
            version_match: VersionMatch::Exact,
        };
        let source_url = docs_rs_archive_url("example", "1.0.0");
        let checked_at = Utc::now().to_rfc3339();
        let document = PreparedDocument {
            source_url: "https://docs.rs/example/1.0.0/example/index.html".to_string(),
            format: DocumentFormat::Markdown,
            raw_content: "# Overview\n\nbody token".to_string(),
            title: "Overview".to_string(),
            normalized_content: "# Overview\n\nbody token".to_string(),
            chunks: vec![ChunkDraft {
                ordinal: 0,
                heading_path: "Overview".to_string(),
                section_title: "Overview".to_string(),
                content: "body token".to_string(),
            }],
            processing_fingerprint: "test-v1".to_string(),
        };
        store
            .ingest_batch(&BatchIngestCommand {
                library,
                version,
                source_url,
                documents: vec![document],
                etag: Some("\"fixture-v1\"".to_string()),
                last_modified: None,
                checked_at: checked_at.clone(),
                ingested_at: checked_at,
            })
            .unwrap();
        (directory, store, target)
    }

    // 防止高并发过期查询穿透后台限额，以及任务取消后永久占用名额。
    #[test]
    fn refresh_slots_are_shared_deduplicated_and_released() {
        let service = AutomaticKnowledgeAcquirer::default();
        let other = service.clone();
        let first = service.reserve_refresh("tokio".into()).0.unwrap();
        assert!(other.reserve_refresh("tokio".into()).0.is_none());
        let _active: Vec<_> = (1..MAX_BACKGROUND_REFRESHES)
            .map(|n| other.reserve_refresh(n.to_string()).0.unwrap())
            .collect();
        assert!(service.reserve_refresh("serde".into()).0.is_none());
        drop(first);
        assert!(other.reserve_refresh("serde".into()).0.is_some());
    }

    #[test]
    fn cache_interval_rejects_malformed_and_future_timestamps() {
        let now = Utc::now();
        assert!(!within_interval(
            Some("not-a-timestamp"),
            now,
            SUCCESS_REVALIDATION_INTERVAL
        ));
        let future = (now + ChronoDuration::minutes(1)).to_rfc3339();
        assert!(!within_interval(
            Some(&future),
            now,
            SUCCESS_REVALIDATION_INTERVAL
        ));
    }

    #[tokio::test]
    async fn resolve_target_keeps_package_and_version_from_unified_project_resolution() {
        let acquirer = AutomaticKnowledgeAcquirer::default();

        let cargo = tempfile::tempdir().unwrap();
        std::fs::write(
            cargo.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"=1.40.0\"\n",
        )
        .unwrap();
        std::fs::write(
            cargo.path().join("Cargo.lock"),
            "version = 3\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\"tokio\"]\n\n[[package]]\nname = \"tokio\"\nversion = \"1.40.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        )
        .unwrap();
        let target = acquirer
            .resolve_target(Some(cargo.path()), None, None, None, "spawn task")
            .await
            .unwrap();
        assert_eq!(target.library.ecosystem.as_str(), "crates.io");
        assert_eq!(target.library.name, "tokio");
        assert_eq!(target.version.as_str(), "1.40.0");
        assert_eq!(
            source_url_for(
                &target.library.ecosystem,
                &target.library.name,
                target.version.as_str()
            )
            .unwrap()
            .as_str(),
            "https://docs.rs/crate/tokio/1.40.0/download"
        );

        let npm = tempfile::tempdir().unwrap();
        std::fs::write(
            npm.path().join("package.json"),
            r#"{"dependencies":{"zod":"^3.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(
            npm.path().join("package-lock.json"),
            r#"{"lockfileVersion":3,"packages":{"node_modules/zod":{"version":"3.23.8"}}}"#,
        )
        .unwrap();
        let target = acquirer
            .resolve_target(Some(npm.path()), None, None, None, "zod error path")
            .await
            .unwrap();
        assert_eq!(target.library.ecosystem.as_str(), "npm");
        assert_eq!(target.library.name, "zod");
        assert_eq!(target.version.as_str(), "3.23.8");

        let python = tempfile::tempdir().unwrap();
        std::fs::write(python.path().join("requirements.txt"), "fastapi==0.115.0\n").unwrap();
        std::fs::write(
            python.path().join("pyproject.toml"),
            "[project]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\"fastapi==0.115.0\"]\n",
        )
        .unwrap();
        let target = acquirer
            .resolve_target(
                Some(python.path()),
                None,
                None,
                None,
                "fastapi query params",
            )
            .await
            .unwrap();
        assert_eq!(target.library.ecosystem.as_str(), "pypi");
        assert_eq!(target.library.name, "fastapi");
        assert_eq!(target.version.as_str(), "0.115.0");
    }

    #[tokio::test]
    async fn successful_cache_reuses_snapshot_and_recent_failure_marks_it_stale() {
        let (_directory, store, target) = indexed_fixture();
        let checked_at = Utc::now().to_rfc3339();
        let acquirer = AutomaticKnowledgeAcquirer::default();
        let verified_source_state = SourceState {
            etag: Some("\"fixture-v1\"".to_string()),
            last_modified: None,
            last_checked_at: Some(checked_at),
            last_status: Some("ok".to_string()),
            last_error: None,
            indexed: true,
        };
        let verified = acquirer
            .cached_source_result(&store, &target, &verified_source_state)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verified.freshness, Freshness::Verified);

        let stale_snapshot_result = acquirer
            .cached_source_result(
                &store,
                &target,
                &SourceState {
                    last_status: Some("error".to_string()),
                    last_error: Some("temporary source failure".to_string()),
                    ..verified_source_state
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stale_snapshot_result.freshness, Freshness::Stale);
        assert_eq!(
            stale_snapshot_result.message.as_deref(),
            Some("temporary source failure")
        );
    }

    #[tokio::test]
    async fn failed_refresh_preserves_the_current_snapshot_and_records_error() {
        let (_directory, store, target) = indexed_fixture();
        let source_url = docs_rs_archive_url(&target.library.name, target.version.as_str());
        let state = store
            .source_state(&target.library, &target.version, &source_url)
            .unwrap()
            .unwrap();
        let old_snapshot = match store
            .list_versions(
                Some(target.library.ecosystem.as_str()),
                &target.library.name,
            )
            .unwrap()
        {
            LibraryLookup::Found { versions, .. } => {
                versions
                    .into_iter()
                    .find(|entry| entry.version == target.version.as_str())
                    .unwrap()
                    .snapshot_id
            }
            lookup => panic!("expected indexed fixture, got {lookup:?}"),
        };

        let result = AutomaticKnowledgeAcquirer::default()
            .fail_or_use_stale(
                &store,
                target.clone(),
                &source_url,
                &state,
                "HTTP 503 from documentation source".to_string(),
            )
            .await
            .unwrap();
        assert_eq!(result.snapshot_id, old_snapshot);
        assert_eq!(result.freshness, Freshness::Stale);
        let updated = store
            .source_state(&target.library, &target.version, &source_url)
            .unwrap()
            .unwrap();
        assert_eq!(updated.last_status.as_deref(), Some("error"));
        assert_eq!(
            updated.last_error.as_deref(),
            Some("HTTP 503 from documentation source")
        );
    }

    #[tokio::test]
    async fn not_modified_refresh_keeps_snapshot_and_updates_check_state() {
        let (_directory, store, target) = indexed_fixture();
        let source_url = docs_rs_archive_url(&target.library.name, target.version.as_str());
        let state = store
            .source_state(&target.library, &target.version, &source_url)
            .unwrap()
            .unwrap();
        let old_snapshot = match store
            .list_versions(
                Some(target.library.ecosystem.as_str()),
                &target.library.name,
            )
            .unwrap()
        {
            LibraryLookup::Found { versions, .. } => {
                versions
                    .into_iter()
                    .find(|entry| entry.version == target.version.as_str())
                    .unwrap()
                    .snapshot_id
            }
            lookup => panic!("expected indexed fixture, got {lookup:?}"),
        };
        let result = AutomaticKnowledgeAcquirer::default()
            .handle_not_modified(
                &store,
                target.clone(),
                &source_url,
                &state,
                HttpResponse {
                    status: reqwest::StatusCode::NOT_MODIFIED,
                    content_type: None,
                    etag: None,
                    last_modified: None,
                    content_disposition: None,
                    body: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(result.snapshot_id, old_snapshot);
        assert_eq!(result.freshness, Freshness::Verified);
        let updated = store
            .source_state(&target.library, &target.version, &source_url)
            .unwrap()
            .unwrap();
        assert_eq!(updated.last_status.as_deref(), Some("304"));
        assert!(updated.last_checked_at.is_some());
    }

    #[tokio::test]
    async fn recent_not_found_is_cached_as_a_business_outcome() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(directory.path().join("knowledge.db")).unwrap();
        let library =
            LibraryId::parse(Ecosystem::parse(Ecosystem::CRATES_IO).unwrap(), "example").unwrap();
        let target = ResolvedTarget {
            library,
            version: ExactVersion::parse("1.0.0").unwrap(),
            version_match: VersionMatch::Exact,
        };
        let state = SourceState {
            etag: None,
            last_modified: None,
            last_checked_at: Some(Utc::now().to_rfc3339()),
            last_status: Some("not_found".to_string()),
            last_error: Some("archive missing".to_string()),
            indexed: false,
        };
        let result = AutomaticKnowledgeAcquirer::default()
            .cached_source_result(&store, &target, &state)
            .await;
        assert!(
            matches!(result, Err(AcquisitionError::NotFound(_))),
            "a recent archive 404 should be reported without another fetch"
        );
    }

    #[tokio::test]
    async fn dropped_sync_lease_guard_releases_the_persistent_lease() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(directory.path().join("knowledge.db")).unwrap();
        let key = "cancelled-acquisition";
        let owner = "owner-a";
        let now = Utc::now();
        assert!(
            store
                .try_acquire_sync_lease(
                    key,
                    owner,
                    &now.to_rfc3339(),
                    &(now + LEASE_DURATION).to_rfc3339(),
                )
                .unwrap()
        );

        drop(SyncLeaseGuard::new(
            store.clone(),
            key.to_string(),
            owner.to_string(),
        ));

        let released = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let now = Utc::now();
                if store
                    .try_acquire_sync_lease(
                        key,
                        "owner-b",
                        &now.to_rfc3339(),
                        &(now + LEASE_DURATION).to_rfc3339(),
                    )
                    .unwrap()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            released.is_ok(),
            "drop should asynchronously release the lease"
        );
        store.release_sync_lease(key, "owner-b").unwrap();
    }

    #[tokio::test]
    async fn recent_unindexed_failure_is_cached_without_retrying() {
        let (_directory, store, target) = indexed_fixture();
        let state = SourceState {
            etag: None,
            last_modified: None,
            last_checked_at: Some(Utc::now().to_rfc3339()),
            last_status: Some("error".to_string()),
            last_error: Some("HTTP 503 from documentation source".to_string()),
            indexed: false,
        };

        let result = AutomaticKnowledgeAcquirer::default()
            .cached_source_result(&store, &target, &state)
            .await;

        assert!(
            matches!(result, Err(AcquisitionError::Unavailable(message)) if message.contains("HTTP 503")),
            "an unindexed recent failure must stop before another network attempt"
        );
    }

    #[test]
    fn archive_url_is_exact_versioned_and_not_a_html_crawl_root() {
        assert_eq!(
            docs_rs_archive_url("tokio", "1.40.0"),
            "https://docs.rs/crate/tokio/1.40.0/download"
        );
    }

    #[test]
    fn source_urls_are_exact_versioned_and_pinned_to_official_hosts() {
        let npm = Ecosystem::parse("npm").unwrap();
        assert_eq!(
            source_url_for(&npm, "zod", "3.23.8").unwrap().as_str(),
            "https://registry.npmjs.org/zod/3.23.8"
        );
        assert_eq!(
            source_url_for(&npm, "@types/node", "20.11.0")
                .unwrap()
                .path(),
            "/@types/node/20.11.0"
        );
        let pypi = Ecosystem::parse("pypi").unwrap();
        assert_eq!(
            source_url_for(&pypi, "fastapi", "0.115.0")
                .unwrap()
                .as_str(),
            "https://pypi.org/pypi/fastapi/0.115.0/json"
        );
        let cargo = Ecosystem::parse("cargo").unwrap();
        assert_eq!(
            source_url_for(&cargo, "tokio", "1.40.0").unwrap().as_str(),
            "https://docs.rs/crate/tokio/1.40.0/download"
        );
    }

    #[test]
    fn tarball_urls_and_exact_versions_reject_ranges_and_untrusted_hosts() {
        assert!(
            validate_tarball_url(
                &Url::parse("https://registry.npmjs.org/zod/-/zod-3.23.8.tgz").unwrap()
            )
            .is_ok()
        );
        assert!(
            validate_tarball_url(&Url::parse("https://evil.example/zod/-/zod-3.23.8.tgz").unwrap())
                .is_err()
        );
        assert!(
            validate_tarball_url(
                &Url::parse("http://registry.npmjs.org/zod/-/zod-3.23.8.tgz").unwrap()
            )
            .is_err()
        );
        assert!(
            validate_tarball_url(
                &Url::parse("https://registry.npmjs.org/zod/-/package.json").unwrap()
            )
            .is_err()
        );

        assert!(validate_exact_version_for_kind(SourceKind::Npm, "3.23.8").is_ok());
        assert!(validate_exact_version_for_kind(SourceKind::Npm, "^3.23.0").is_err());
        assert!(validate_exact_version_for_kind(SourceKind::Pypi, "0.115.0").is_ok());
        assert!(validate_exact_version_for_kind(SourceKind::Pypi, "0.115.*").is_err());
        assert!(validate_exact_version_for_kind(SourceKind::Pypi, "~=0.115").is_err());
    }
}
