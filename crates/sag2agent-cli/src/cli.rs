//! 命令行参数解析与子命令实现。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Args, Parser, Subcommand, ValueEnum};
use sag2agent_core::application::ingest::{IngestDocument, IngestRequest};
use sag2agent_core::application::query::{MAX_EVIDENCE_LIMIT, QueryDocs};
use sag2agent_core::domain::chunking::ChunkingConfig;
use sag2agent_core::domain::document::{DocumentFormat, MAX_DOCUMENT_BYTES};
use sag2agent_core::domain::library::{Ecosystem, ExactVersion, LibraryId};
use sag2agent_core::domain::retrieval::QueryRequest;
use sag2agent_core::error::{DomainError, IngestError, QueryError, StoreError};
use sag2agent_core::ports::repository::{IngestOutcome, KnowledgeRepository};
use sag2agent_infra::parser::DocumentParser;
use sag2agent_infra::runtime::{SystemClock, UuidIdGenerator};
use sag2agent_infra::sqlite::SqliteStore;
use sag2agent_retrieval::bm25::{Bm25Config, Bm25Retriever};

use crate::{admin, mcp};

/// 便携发行包标记文件；存在时表示程序位于便携目录，知识库应位于程序同级的 `.sag2agent-data`。
pub(crate) const PORTABLE_MARKER_FILE: &str = "PORTABLE.txt";
/// 默认数据目录名（位于用户主目录下）。
pub(crate) const DEFAULT_DATA_DIR_NAME: &str = ".sag2agent";
pub(crate) const PORTABLE_DATA_DIR_NAME: &str = ".sag2agent-data";
/// 知识库数据库文件名。
pub(crate) const DATABASE_FILE_NAME: &str = "knowledge.db";

/// 命令行入口。
#[derive(Debug, Parser)]
#[command(
    name = "sag2agent",
    version,
    about = "SAG2Agent-MCP：本地优先的技术知识检索引擎（自动采集、可选 SAG2/JEV）"
)]
pub struct Cli {
    /// 知识库数据目录（优先级：--data-dir > `SAG2AGENT_DATA_DIR` > 便携模式 `.sag2agent-data` > `~/.sag2agent`）
    #[arg(long, global = true, env = "SAG2AGENT_DATA_DIR", value_name = "DIR")]
    pub data_dir: Option<PathBuf>,
    /// 子命令。
    #[command(subcommand)]
    pub command: Command,
}

/// 支持的子命令。
#[derive(Debug, Subcommand)]
pub enum Command {
    /// 摄取本地 Markdown/HTML 技术文档并建立 BM25 索引
    Ingest(IngestArgs),
    /// 以 MCP `stdio` 服务方式运行（仅暴露 `query_docs` 与 `read_doc`）
    Serve,
    /// 使用基础 BM25 检索知识库并输出 JSON（调试与演示入口）
    Search(SearchArgs),
    /// 显示本地知识库统计信息
    Status,
    /// 初始化本地数据目录并生成宿主 MCP 配置（默认只写项目级 `.mcp.json`）
    Init(admin::InitArgs),
    /// 对已索引的库版本主动执行来源校验与增量同步
    Sync(admin::SyncArgs),
    /// 预览或清理历史快照、孤儿文档与过期租约
    Clean(admin::CleanArgs),
    /// 检查数据目录、数据库一致性、JEV 配置与宿主集成状态
    Doctor(admin::DoctorArgs),
}

/// `ingest` 子命令参数。
#[derive(Debug, Args)]
pub struct IngestArgs {
    /// 待摄取的本地文档路径（支持 .md/.markdown/.html/.htm）
    pub path: PathBuf,
    /// 技术库名称（例如 tokio）
    #[arg(long)]
    pub library: String,
    /// 精确版本号（例如 1.40.0；不接受版本范围）
    #[arg(long)]
    pub version: String,
    /// 所属生态（默认 crates.io）
    #[arg(long, default_value = "crates.io")]
    pub ecosystem: String,
    /// 文档来源 URL（默认使用 file://<绝对路径>）
    #[arg(long)]
    pub source_url: Option<String>,
    /// 文档标题（默认取第一个 H1、HTML <title> 或文件名）
    #[arg(long)]
    pub title: Option<String>,
    /// 文档格式（auto 按扩展名判断）
    #[arg(long, value_enum, default_value_t = FormatArg::Auto)]
    pub format: FormatArg,
}

/// `ingest --format` 参数取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FormatArg {
    /// 按文件扩展名判断
    Auto,
    /// Markdown 文档
    Markdown,
    /// HTML 文档
    Html,
}

/// `search` 子命令参数。
#[derive(Debug, Args)]
pub struct SearchArgs {
    /// 查询文本
    pub query: String,
    /// 技术库名称
    #[arg(long)]
    pub library: String,
    /// 所属生态（同名包存在于多个生态时用于消歧，例如 crates.io、npm）
    #[arg(long)]
    pub ecosystem: Option<String>,
    /// 精确版本号或 latest（缺省时取最新已索引版本）
    #[arg(long)]
    pub version: Option<String>,
    /// 最多返回的证据条数
    #[arg(long, default_value_t = 8)]
    pub limit: usize,
}

/// 命令行错误类型。
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// 参数或输入文件不合法。
    #[error("{0}")]
    InvalidInput(String),
    /// 领域规则校验失败。
    #[error("{0}")]
    Domain(#[from] DomainError),
    /// 文档摄取失败。
    #[error("ingest failed: {0}")]
    Ingest(#[from] IngestError),
    /// 查询失败。
    #[error("query failed: {0}")]
    Query(#[from] QueryError),
    /// 存储访问失败。
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    /// MCP 服务运行失败。
    #[error("MCP server error: {0}")]
    Mcp(String),
    /// JSON 输出序列化失败。
    #[error("failed to serialize output: {0}")]
    Serialization(#[from] serde_json::Error),
    /// 批量操作部分失败（结果已输出）。
    #[error("{0}")]
    PartialFailure(String),
}

impl Cli {
    /// 执行解析后的命令。
    ///
    /// # Errors
    ///
    /// 输入不合法、摄取/查询失败、存储失败或 MCP 服务异常时返回 [`CliError`]。
    pub async fn run(self) -> Result<(), CliError> {
        let data_dir = resolve_data_dir(self.data_dir)?;
        match self.command {
            Command::Init(args) => admin::run_init(&data_dir, &args),
            Command::Sync(args) => admin::run_sync(&data_dir, args).await,
            Command::Clean(args) => admin::run_clean(&data_dir, &args),
            Command::Doctor(args) => admin::run_doctor(&data_dir, &args),
            command => {
                let store = SqliteStore::open(data_dir.join(DATABASE_FILE_NAME))?;
                match command {
                    Command::Ingest(args) => run_ingest(&store, args),
                    Command::Search(args) => run_search(&store, args),
                    Command::Status => run_status(&store, &data_dir),
                    Command::Serve => mcp::serve(Arc::new(store)).await,
                    Command::Init(_)
                    | Command::Sync(_)
                    | Command::Clean(_)
                    | Command::Doctor(_) => {
                        unreachable!("administrative commands are handled above")
                    }
                }
            }
        }
    }
}

/// 解析数据目录，优先级固定为：
/// 1. `--data-dir` 显式参数；
/// 2. `SAG2AGENT_DATA_DIR` 环境变量（clap `env` 注入到 `explicit`）；
/// 3. 便携发行包（程序目录存在 `PORTABLE.txt`）→ 程序目录下的 `.sag2agent-data`；
/// 4. 普通安装模式 → 主目录下的 `.sag2agent`。
///
/// 普通安装模式与便携模式严格区分：不会因二进制位于某个目录就静默切换知识库；
/// 便携模式不依赖 `HOME` 或 `USERPROFILE`。
fn resolve_data_dir(explicit: Option<PathBuf>) -> Result<PathBuf, CliError> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    resolve_data_dir_with(explicit, exe_dir.as_deref(), home.as_deref())
}

/// 纯函数形式的目录解析，便于在不修改进程环境的前提下验证优先级。
fn resolve_data_dir_with(
    explicit: Option<PathBuf>,
    exe_dir: Option<&Path>,
    home: Option<&Path>,
) -> Result<PathBuf, CliError> {
    if let Some(dir) = explicit {
        if dir.as_os_str().is_empty() {
            return Err(CliError::InvalidInput(
                "--data-dir must not be empty".to_string(),
            ));
        }
        return Ok(dir);
    }
    if let Some(dir) = exe_dir.filter(|dir| dir.join(PORTABLE_MARKER_FILE).is_file()) {
        return Ok(dir.join(PORTABLE_DATA_DIR_NAME));
    }
    let home = home.ok_or_else(|| {
        CliError::InvalidInput(
            "cannot determine home directory; pass --data-dir or set SAG2AGENT_DATA_DIR"
                .to_string(),
        )
    })?;
    Ok(home.join(DEFAULT_DATA_DIR_NAME))
}

fn run_ingest(store: &SqliteStore, args: IngestArgs) -> Result<(), CliError> {
    let library = LibraryId::parse(Ecosystem::parse(&args.ecosystem)?, &args.library)?;
    let version = ExactVersion::parse(&args.version)?;
    let metadata = std::fs::metadata(&args.path).map_err(|error| {
        CliError::InvalidInput(format!(
            "failed to read document {}: {error}",
            args.path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(CliError::InvalidInput(format!(
            "document {} is not a regular file",
            args.path.display()
        )));
    }
    let actual_bytes = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    if actual_bytes > MAX_DOCUMENT_BYTES {
        return Err(IngestError::DocumentTooLarge {
            max_bytes: MAX_DOCUMENT_BYTES,
            actual_bytes,
        }
        .into());
    }
    let content = std::fs::read_to_string(&args.path).map_err(|error| {
        CliError::InvalidInput(format!(
            "failed to read document {}: {error}",
            args.path.display()
        ))
    })?;
    let format = match args.format {
        FormatArg::Auto => DocumentFormat::from_path(&args.path).ok_or_else(|| {
            CliError::InvalidInput(format!(
                "cannot determine document format from {}; pass --format markdown or --format html",
                args.path.display()
            ))
        })?,
        FormatArg::Markdown => DocumentFormat::Markdown,
        FormatArg::Html => DocumentFormat::Html,
    };
    let source_url = args.source_url.unwrap_or_else(|| file_url(&args.path));
    let fallback_title = args
        .path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("Untitled")
        .to_string();

    let processor = DocumentParser;
    let clock = SystemClock;
    let usecase = IngestDocument::new(&processor, store, &clock, ChunkingConfig::default());
    let result = usecase.execute(IngestRequest {
        library,
        version,
        source_url,
        format,
        raw_content: content,
        title_hint: args.title,
        fallback_title,
    })?;

    let output = serde_json::json!({
        "status": "ok",
        "library": result.library,
        "ecosystem": result.ecosystem,
        "version": result.version,
        "snapshot_id": result.snapshot_id,
        "document_id": result.document_id,
        "chunk_count": result.chunk_count,
        "outcome": outcome_label(result.outcome),
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn run_search(store: &SqliteStore, args: SearchArgs) -> Result<(), CliError> {
    if args.limit == 0 || args.limit > MAX_EVIDENCE_LIMIT {
        return Err(CliError::InvalidInput(format!(
            "--limit must be between 1 and {MAX_EVIDENCE_LIMIT}"
        )));
    }
    let retriever = Bm25Retriever::new(store, Bm25Config::default());
    let clock = SystemClock;
    let ids = UuidIdGenerator;
    let usecase = QueryDocs::new(store, &retriever, &clock, &ids).with_limit(args.limit);
    let response = usecase.execute(&QueryRequest {
        query: args.query,
        library: Some(args.library),
        ecosystem: args.ecosystem,
        version: args.version,
        project_root: None,
    })?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}

fn run_status(store: &SqliteStore, data_dir: &Path) -> Result<(), CliError> {
    let status = store.status()?;
    let jev = admin::jev_status();
    let indexed_versions: Vec<serde_json::Value> = store
        .indexed_targets()?
        .into_iter()
        .map(|target| {
            serde_json::json!({
                "ecosystem": target.ecosystem,
                "library": target.library,
                "version": target.version,
                "snapshot_id": target.snapshot_id,
                "snapshot_status": target.snapshot_status,
                "document_count": target.document_count,
            })
        })
        .collect();
    let output = serde_json::json!({
        "data_dir": data_dir.display().to_string(),
        "database_path": store.path().display().to_string(),
        "retrieval_mode": if jev["status"] == "configured" { "sag2_jev_available" } else { "bm25" },
        "available_retrieval_modes": ["bm25", "sag2_jev"],
        "automatic_acquisition_enabled": crate::mcp::auto_acquire_enabled(),
        "remote_jev_opt_in": jev["enabled"],
        "jev": jev,
        "libraries": status.libraries,
        "versions": status.versions,
        "snapshots": status.snapshots,
        "documents": status.documents,
        "chunks": status.chunks,
        "retrieval_runs": status.retrieval_runs,
        "indexed_versions": indexed_versions,
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn outcome_label(outcome: IngestOutcome) -> &'static str {
    match outcome {
        IngestOutcome::Published => "published",
        IngestOutcome::Unchanged => "unchanged",
    }
}

/// 将本地文件路径转换为 `file://` 来源地址。
fn file_url(path: &Path) -> String {
    let absolute = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let normalized = absolute.to_string_lossy().replace('\\', "/");
    let trimmed = normalized.strip_prefix("//?/").unwrap_or(&normalized);
    if trimmed.starts_with('/') {
        format!("file://{trimmed}")
    } else {
        format!("file:///{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_explicit_data_dir_takes_priority_over_portable_and_home() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(PORTABLE_MARKER_FILE), "portable\n").unwrap();
        let explicit = tmp.path().join("explicit-db");
        assert_eq!(
            resolve_data_dir_with(
                Some(explicit.clone()),
                Some(tmp.path()),
                Some(Path::new("/home/user"))
            )
            .unwrap(),
            explicit
        );
        assert!(resolve_data_dir_with(Some(PathBuf::new()), Some(tmp.path()), None).is_err());
    }

    #[test]
    fn portable_mode_does_not_require_home_or_userprofile() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(PORTABLE_MARKER_FILE), "portable\n").unwrap();
        assert_eq!(
            resolve_data_dir_with(None, Some(tmp.path()), None).unwrap(),
            tmp.path().join(PORTABLE_DATA_DIR_NAME)
        );
    }

    #[test]
    fn non_portable_exe_uses_home_without_silently_switching() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_data_dir_with(None, Some(tmp.path()), Some(Path::new("/home/user"))).unwrap(),
            Path::new("/home/user").join(DEFAULT_DATA_DIR_NAME)
        );
        assert!(resolve_data_dir_with(None, Some(tmp.path()), None).is_err());
    }
}
