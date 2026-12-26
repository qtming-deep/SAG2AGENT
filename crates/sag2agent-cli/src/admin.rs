//! 产品化管理命令：`init`、`sync`、`clean`、`doctor` 与宿主 MCP 配置集成。
//!
//! 所有会修改用户文件的操作都遵循最小授权原则：
//!
//! - `init` 默认只写项目级配置（`<project>/.mcp.json`），不触碰用户全局配置；
//! - 修改用户全局配置（Claude Code user scope、Codex `config.toml`）必须显式传入 `--yes`；
//! - 已存在且内容不同的 `sag2agent` 条目不会被覆盖，除非显式传入 `--force`；
//! - `--dry-run` 只输出计划，不写入任何文件；
//! - `clean` 默认只预览，实际删除需要 `--yes`，且当前快照与证据引用快照永远受保护。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use sag2agent_core::domain::retrieval::Freshness;
use sag2agent_infra::acquisition::{AcquisitionError, AutomaticKnowledgeAcquirer};
use sag2agent_infra::sqlite::{CleanOptions, SqliteStore, StoreDiagnostics};

use crate::cli::{CliError, DATABASE_FILE_NAME, PORTABLE_DATA_DIR_NAME, PORTABLE_MARKER_FILE};

/// MCP 配置中的服务名称。
const SERVER_NAME: &str = "sag2agent";
/// `init --scope user` 需要用户显式确认。
const USER_SCOPE_CONFIRMATION: &str =
    "--scope user modifies global host configuration; pass --yes to confirm";
/// `init` 子命令的宿主目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HostArg {
    /// 自动检测 PATH 上已安装的 Claude Code 与 Codex
    Auto,
    /// Claude Code
    Claude,
    /// Codex
    Codex,
    /// 不注册任何宿主
    None,
}

/// `init` 子命令的配置作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ScopeArg {
    /// 只写当前项目的 `.mcp.json`（不修改用户全局配置）
    Project,
    /// 修改用户全局配置（必须配合 `--yes`）
    User,
}

/// `init` 子命令参数。
#[derive(Debug, Args)]
pub struct InitArgs {
    /// 要集成的 MCP 宿主
    #[arg(long, value_enum, default_value_t = HostArg::Auto)]
    pub host: HostArg,
    /// 配置作用域
    #[arg(long, value_enum, default_value_t = ScopeArg::Project)]
    pub scope: ScopeArg,
    /// 项目根目录（project 作用域写入 `<root>/.mcp.json`）
    #[arg(long, default_value = ".")]
    pub project_root: PathBuf,
    /// 只输出计划，不写入任何配置
    #[arg(long)]
    pub dry_run: bool,
    /// 确认修改用户全局配置
    #[arg(long)]
    pub yes: bool,
    /// 覆盖已存在且内容不同的 `sag2agent` 配置
    #[arg(long)]
    pub force: bool,
    /// 注册到宿主配置的可执行文件路径（默认当前可执行文件）
    #[arg(long)]
    pub binary: Option<PathBuf>,
}

/// `sync` 子命令参数。
#[derive(Debug, Args)]
pub struct SyncArgs {
    /// 只同步指定技术库（缺省同步全部已索引库版本）
    #[arg(long)]
    pub library: Option<String>,
    /// 限定生态（与 `--library` 配合消歧，例如 crates.io、npm、pypi）
    #[arg(long)]
    pub ecosystem: Option<String>,
    /// 只同步指定精确版本（必须与 `--library` 配合）
    #[arg(long)]
    pub version: Option<String>,
    /// 只列出将同步的目标，不发起网络请求
    #[arg(long)]
    pub dry_run: bool,
}

/// `clean` 子命令参数。
#[allow(clippy::struct_excessive_bools)] // 清理范围与确认开关直接映射 CLI 参数。
#[derive(Debug, Args)]
pub struct CleanArgs {
    /// 清理非当前且未被证据引用的历史 `ready` 快照
    #[arg(long)]
    pub superseded_snapshots: bool,
    /// 清理非当前的 `failed`/`building` 残留快照
    #[arg(long)]
    pub failed_snapshots: bool,
    /// 清理未被任何快照引用的孤儿文档、块及全文索引
    #[arg(long)]
    pub orphan_documents: bool,
    /// 清理已过期的同步租约
    #[arg(long)]
    pub expired_leases: bool,
    /// 清理全部安全类别（等价于同时传入四个范围开关）
    #[arg(long)]
    pub all: bool,
    /// 清理后执行 `VACUUM` 回收磁盘空间
    #[arg(long)]
    pub vacuum: bool,
    /// 只预览，不删除
    #[arg(long)]
    pub dry_run: bool,
    /// 确认执行删除（未提供时只预览）
    #[arg(long)]
    pub yes: bool,
}

/// `doctor` 子命令参数。
#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// 项目根目录（用于检查 Claude Code 项目级 `.mcp.json`）
    #[arg(long, default_value = ".")]
    pub project_root: PathBuf,
    /// 存在 error 级问题时以非零退出码结束
    #[arg(long)]
    pub strict: bool,
}

/// 单条诊断结果。
#[derive(Debug, Clone)]
pub struct DiagnosticCheck {
    /// 检查项名称。
    pub name: &'static str,
    /// `ok`、`warn` 或 `error`。
    pub status: &'static str,
    /// 人类可读的说明。
    pub detail: String,
}

/// 执行 `init`：初始化本地数据目录并生成宿主 MCP 配置。
///
/// # Errors
///
/// 数据目录不可写、数据库迁移失败、宿主命令执行失败或参数组合不合法时返回 [`CliError`]。
pub fn run_init(data_dir: &Path, args: &InitArgs) -> Result<(), CliError> {
    if args.scope == ScopeArg::User && !args.yes && !args.dry_run {
        return Err(CliError::InvalidInput(USER_SCOPE_CONFIRMATION.to_string()));
    }
    let project_root = absolutize(&args.project_root)?;
    let binary = resolve_binary(args.binary.as_deref())?;
    // 便携发行包中 `init` 默认数据目录已由 `resolve_data_dir()` 解析为程序同级 `.sag2agent-data`；
    // 宿主配置显式传入该路径，避免宿主服务进程在缺少 HOME/USERPROFILE 时切到主目录或空库。
    let data_dir = if binary
        .parent()
        .is_some_and(|dir| dir.join(PORTABLE_MARKER_FILE).is_file())
    {
        // 便携发行包：宿主配置必须显式指向程序同级 `.sag2agent-data`，
        // 否则宿主服务进程在缺少 HOME/USERPROFILE 时会切到不同数据目录。
        absolutize(
            &binary
                .parent()
                .unwrap_or(Path::new("."))
                .join(PORTABLE_DATA_DIR_NAME),
        )?
    } else {
        absolutize(data_dir)?
    };
    let data_dir = data_dir.as_path();
    let database_path = data_dir.join(DATABASE_FILE_NAME);
    let database_existed = database_path.exists();
    if !args.dry_run {
        SqliteStore::open(&database_path)?;
    }
    let hosts = detect_hosts();
    let selected = selected_hosts(args.host, &hosts);
    let mut actions = Vec::new();
    for host in selected {
        match (host, args.scope) {
            (HostKind::Claude, ScopeArg::Project) => {
                actions.push(init_claude_project(&project_root, &binary, data_dir, args)?);
            }
            (HostKind::Claude, ScopeArg::User) => {
                actions.push(init_claude_user(&hosts, &binary, data_dir, args)?);
            }
            (HostKind::Codex, ScopeArg::Project) => {
                actions.push(host_action(
                    HostKind::Codex,
                    ScopeArg::Project,
                    "unsupported",
                    "Codex MCP servers are configured in the user-global config.toml; re-run with --scope user --yes or run `codex mcp add`",
                    None,
                ));
            }
            (HostKind::Codex, ScopeArg::User) => {
                actions.push(init_codex_user(&hosts, &binary, data_dir, args)?);
            }
        }
    }
    let output = serde_json::json!({
        "status": "ok",
        "data_dir": path_text(data_dir),
        "database_path": path_text(&database_path),
        "database_initialized": !args.dry_run || database_existed,
        "dry_run": args.dry_run,
        "binary": path_text(&binary),
        "project_root": path_text(&project_root),
        "hosts": {
            "claude": host_presence(hosts.claude.as_deref()),
            "codex": host_presence(hosts.codex.as_deref()),
        },
        "jev": jev_status(),
        "actions": actions,
    });
    print_json(&output)?;
    Ok(())
}

/// 执行 `sync`：对已索引的库版本主动执行来源校验与增量更新。
///
/// # Errors
///
/// 本地知识库不存在、参数不合法或存储访问失败时返回 [`CliError`]；
/// 部分目标同步失败时输出结果后返回 [`CliError::PartialFailure`]。
pub async fn run_sync(data_dir: &Path, args: SyncArgs) -> Result<(), CliError> {
    if args.version.is_some() && args.library.is_none() {
        return Err(CliError::InvalidInput(
            "--version requires --library".to_string(),
        ));
    }
    let database_path = data_dir.join(DATABASE_FILE_NAME);
    if !database_path.exists() {
        return Err(CliError::InvalidInput(format!(
            "knowledge base {} does not exist; run `sag2agent init` or a query first",
            database_path.display()
        )));
    }
    let store = SqliteStore::open(&database_path)?;
    let targets = select_sync_targets(&store, &args)?;
    let acquirer = AutomaticKnowledgeAcquirer::default();
    let mut results = Vec::with_capacity(targets.len());
    let mut counts = SyncCounts::default();
    for target in &targets {
        let entry = sync_target(&acquirer, &store, target, args.dry_run).await;
        counts.record(entry["outcome"].as_str().unwrap_or("failed"));
        results.push(entry);
    }
    let status = if counts.failed == 0 {
        "ok"
    } else if counts.updated + counts.unchanged + counts.stale > 0 {
        "partial"
    } else {
        "failed"
    };
    let output = serde_json::json!({
        "status": status,
        "dry_run": args.dry_run,
        "synced": results,
        "summary": {
            "total": targets.len(),
            "updated": counts.updated,
            "unchanged": counts.unchanged,
            "stale": counts.stale,
            "failed": counts.failed,
            "skipped": counts.skipped,
        },
    });
    print_json(&output)?;
    if counts.failed > 0 {
        return Err(CliError::PartialFailure(format!(
            "{} of {} sync targets failed",
            counts.failed,
            targets.len()
        )));
    }
    Ok(())
}

/// 同步单个已索引目标，返回其 JSON 结果条目。
async fn sync_target(
    acquirer: &AutomaticKnowledgeAcquirer,
    store: &SqliteStore,
    target: &sag2agent_infra::sqlite::IndexedTarget,
    dry_run: bool,
) -> serde_json::Value {
    if dry_run {
        return serde_json::json!({
            "ecosystem": target.ecosystem,
            "library": target.library,
            "version": target.version,
            "before_snapshot": target.snapshot_id,
            "outcome": "would_sync",
        });
    }
    let started = Instant::now();
    let result = acquirer
        .acquire_without_background_refresh(
            store,
            None,
            Some(&target.ecosystem),
            Some(&target.library),
            Some(&target.version),
            "",
        )
        .await;
    let elapsed = elapsed_ms(started.elapsed());
    match result {
        Ok(synced) => {
            let before = target.snapshot_id.clone().unwrap_or_default();
            let outcome = if synced.freshness == Freshness::Stale {
                "stale"
            } else if synced.snapshot_id != before {
                "updated"
            } else {
                "unchanged"
            };
            serde_json::json!({
                "ecosystem": target.ecosystem,
                "library": target.library,
                "version": target.version,
                "before_snapshot": target.snapshot_id,
                "snapshot_id": synced.snapshot_id,
                "outcome": outcome,
                "freshness": freshness_label(synced.freshness),
                "message": synced.message,
                "duration_ms": elapsed,
            })
        }
        Err(error) => serde_json::json!({
            "ecosystem": target.ecosystem,
            "library": target.library,
            "version": target.version,
            "before_snapshot": target.snapshot_id,
            "outcome": "failed",
            "error_kind": acquisition_error_kind(&error),
            "message": error.to_string(),
            "duration_ms": elapsed,
        }),
    }
}

/// 执行 `clean`：按范围预览或删除可安全清理的缓存数据。
///
/// # Errors
///
/// 本地知识库不存在、参数冲突或存储访问失败时返回 [`CliError`]。
pub fn run_clean(data_dir: &Path, args: &CleanArgs) -> Result<(), CliError> {
    if args.dry_run && args.yes {
        return Err(CliError::InvalidInput(
            "--dry-run conflicts with --yes".to_string(),
        ));
    }
    let database_path = data_dir.join(DATABASE_FILE_NAME);
    if !database_path.exists() {
        return Err(CliError::InvalidInput(format!(
            "knowledge base {} does not exist; nothing to clean",
            database_path.display()
        )));
    }
    let store = SqliteStore::open(&database_path)?;
    let options = clean_options(args);
    let dry_run = args.dry_run || !args.yes;
    let report = store.clean_cache(&options, dry_run)?;
    let output = serde_json::json!({
        "status": if dry_run { "preview" } else { "cleaned" },
        "dry_run": dry_run,
        "database_path": path_text(&database_path),
        "report": report,
        "message": if dry_run {
            "preview only; no data was deleted (pass --yes to apply)"
        } else {
            "cache cleanup completed"
        },
    });
    print_json(&output)?;
    Ok(())
}

/// 执行 `doctor`：检查数据目录、数据库一致性、JEV 配置与宿主集成状态。
///
/// # Errors
///
/// 参数不合法、数据库无法打开或 `--strict` 下存在 error 级问题时返回 [`CliError`]。
pub fn run_doctor(data_dir: &Path, args: &DoctorArgs) -> Result<(), CliError> {
    let project_root = absolutize(&args.project_root)?;
    let database_path = data_dir.join(DATABASE_FILE_NAME);
    let hosts = detect_hosts();
    let checks = vec![
        check_data_dir(data_dir),
        check_database(&database_path),
        check_jev(),
        check_auto_acquisition(),
        check_host_binary("hosts.claude", hosts.claude.as_deref()),
        check_host_binary("hosts.codex", hosts.codex.as_deref()),
        check_claude_project_config(&project_root),
    ];
    let status = overall_status(&checks);
    let output = serde_json::json!({
        "status": status,
        "data_dir": path_text(data_dir),
        "database_path": path_text(&database_path),
        "project_root": path_text(&project_root),
        "checks": checks.iter().map(diagnostic_json).collect::<Vec<_>>(),
    });
    print_json(&output)?;
    if args.strict && status == "error" {
        return Err(CliError::PartialFailure(
            "doctor found blocking issues".to_string(),
        ));
    }
    Ok(())
}

/// 检查数据目录是否存在且可写。
fn check_data_dir(data_dir: &Path) -> DiagnosticCheck {
    if !data_dir.exists() {
        return DiagnosticCheck {
            name: "data_dir",
            status: "warn",
            detail: format!(
                "data directory {} does not exist; run `sag2agent init`",
                data_dir.display()
            ),
        };
    }
    if !data_dir.is_dir() {
        return DiagnosticCheck {
            name: "data_dir",
            status: "error",
            detail: format!("{} exists but is not a directory", data_dir.display()),
        };
    }
    let probe = data_dir.join(format!(".doctor-{}", std::process::id()));
    match std::fs::write(&probe, b"probe") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            DiagnosticCheck {
                name: "data_dir",
                status: "ok",
                detail: format!("{} exists and is writable", data_dir.display()),
            }
        }
        Err(error) => DiagnosticCheck {
            name: "data_dir",
            status: "error",
            detail: format!("{} is not writable: {error}", data_dir.display()),
        },
    }
}

/// 检查数据库完整性与全文索引一致性。
fn check_database(database_path: &Path) -> DiagnosticCheck {
    if !database_path.exists() {
        return DiagnosticCheck {
            name: "database",
            status: "warn",
            detail: format!(
                "knowledge base {} does not exist; run `sag2agent init`",
                database_path.display()
            ),
        };
    }
    let store = match SqliteStore::open(database_path) {
        Ok(store) => store,
        Err(error) => {
            return DiagnosticCheck {
                name: "database",
                status: "error",
                detail: format!("failed to open database: {error}"),
            };
        }
    };
    let diagnostics = match store.diagnose() {
        Ok(diagnostics) => diagnostics,
        Err(error) => {
            return DiagnosticCheck {
                name: "database",
                status: "error",
                detail: format!("diagnostics failed: {error}"),
            };
        }
    };
    let (problems, notes) = database_findings(&diagnostics);
    let summary = format!(
        "schema v{}, {} libraries, {} versions, {} snapshots, {} documents, {} chunks, {} retrieval runs",
        diagnostics.schema_version,
        diagnostics.libraries,
        diagnostics.versions,
        diagnostics.snapshots,
        diagnostics.documents,
        diagnostics.chunks,
        diagnostics.retrieval_runs
    );
    if !problems.is_empty() {
        DiagnosticCheck {
            name: "database",
            status: "error",
            detail: format!("{summary}; problems: {}", problems.join("; ")),
        }
    } else if notes.is_empty() {
        DiagnosticCheck {
            name: "database",
            status: "ok",
            detail: summary,
        }
    } else {
        DiagnosticCheck {
            name: "database",
            status: "warn",
            detail: format!("{summary}; notes: {}", notes.join("; ")),
        }
    }
}

/// 将存储诊断分类为阻塞性问题（error）与可清理提示（warn）。
fn database_findings(diagnostics: &StoreDiagnostics) -> (Vec<String>, Vec<String>) {
    let mut problems = Vec::new();
    if diagnostics.integrity != "ok" {
        problems.push(format!("integrity_check: {}", diagnostics.integrity));
    }
    if diagnostics.foreign_key_violations > 0 {
        problems.push(format!(
            "{} foreign key violations",
            diagnostics.foreign_key_violations
        ));
    }
    if diagnostics.chunks_missing_fts > 0 || diagnostics.fts_rows_without_chunks > 0 {
        problems.push(format!(
            "full-text index drift: {} chunks missing FTS rows, {} FTS rows without chunks",
            diagnostics.chunks_missing_fts, diagnostics.fts_rows_without_chunks
        ));
    }
    if diagnostics.versions_without_ready_snapshot > 0 {
        problems.push(format!(
            "{} library versions have no ready current snapshot",
            diagnostics.versions_without_ready_snapshot
        ));
    }
    let mut notes = Vec::new();
    if diagnostics.non_current_incomplete_snapshots > 0 {
        notes.push(format!(
            "{} incomplete non-current snapshots",
            diagnostics.non_current_incomplete_snapshots
        ));
    }
    if diagnostics.superseded_snapshots > 0 {
        notes.push(format!(
            "{} superseded snapshots (run `sag2agent clean --yes` to reclaim)",
            diagnostics.superseded_snapshots
        ));
    }
    if diagnostics.orphan_documents > 0 {
        notes.push(format!(
            "{} orphan documents (run `sag2agent clean --yes`)",
            diagnostics.orphan_documents
        ));
    }
    if diagnostics.expired_leases > 0 {
        notes.push(format!(
            "{} expired sync leases",
            diagnostics.expired_leases
        ));
    }
    (problems, notes)
}

/// 检查 JEV 环境变量配置（不发起网络请求，不输出密钥内容）。
fn check_jev() -> DiagnosticCheck {
    let status = jev_status();
    let state = status["status"].as_str().unwrap_or("invalid");
    let detail = status["detail"].as_str().unwrap_or_default().to_string();
    let level = match state {
        "configured" | "disabled" => "ok",
        _ => "warn",
    };
    DiagnosticCheck {
        name: "jev",
        status: level,
        detail,
    }
}

/// 检查自动采集开关状态。
fn check_auto_acquisition() -> DiagnosticCheck {
    let enabled = crate::mcp::auto_acquire_enabled();
    DiagnosticCheck {
        name: "automatic_acquisition",
        status: "ok",
        detail: if enabled {
            "enabled (default); set SAG2AGENT_AUTO_ACQUIRE_ENABLED=false to run offline".to_string()
        } else {
            "disabled via SAG2AGENT_AUTO_ACQUIRE_ENABLED; query_docs only uses local snapshots"
                .to_string()
        },
    }
}

/// 检查宿主可执行文件是否位于 PATH。
fn check_host_binary(name: &'static str, binary: Option<&Path>) -> DiagnosticCheck {
    match binary {
        Some(path) => DiagnosticCheck {
            name,
            status: "ok",
            detail: format!("found {}", path.display()),
        },
        None => DiagnosticCheck {
            name,
            status: "warn",
            detail: "CLI not found on PATH".to_string(),
        },
    }
}

/// 检查项目级 Claude Code `.mcp.json` 是否注册了当前 `sag2agent`。
fn check_claude_project_config(project_root: &Path) -> DiagnosticCheck {
    let path = project_root.join(".mcp.json");
    let value = match read_json_file(&path) {
        Ok(Some(value)) => value,
        Ok(None) => {
            return DiagnosticCheck {
                name: "hosts.claude_project_config",
                status: "warn",
                detail: format!(
                    "{} not found; run `sag2agent init --host claude` in the project",
                    path.display()
                ),
            };
        }
        Err(error) => {
            return DiagnosticCheck {
                name: "hosts.claude_project_config",
                status: "error",
                detail: format!("{} is not valid JSON: {error}", path.display()),
            };
        }
    };
    let Some(entry) = value
        .get("mcpServers")
        .and_then(|servers| servers.get(SERVER_NAME))
    else {
        return DiagnosticCheck {
            name: "hosts.claude_project_config",
            status: "warn",
            detail: format!("{} has no `{SERVER_NAME}` MCP server entry", path.display()),
        };
    };
    let command = entry.get("command").and_then(serde_json::Value::as_str);
    let args = entry
        .get("args")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        });
    DiagnosticCheck {
        name: "hosts.claude_project_config",
        status: "ok",
        detail: format!(
            "{} registers `{SERVER_NAME}`: {} {}",
            path.display(),
            command.unwrap_or("<missing command>"),
            args.unwrap_or_default()
        )
        .trim_end()
        .to_string(),
    }
}

fn overall_status(checks: &[DiagnosticCheck]) -> &'static str {
    if checks.iter().any(|check| check.status == "error") {
        "error"
    } else if checks.iter().any(|check| check.status == "warn") {
        "warn"
    } else {
        "ok"
    }
}

/// 读取 JEV 环境变量配置摘要（不输出密钥值）。
pub fn jev_status() -> serde_json::Value {
    let enabled = std::env::var("SAG2AGENT_JEV_REMOTE_ENABLED")
        .is_ok_and(|value| matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
    let provider = std::env::var("SAG2AGENT_JEV_PROVIDER").unwrap_or_default();
    let model = std::env::var("SAG2AGENT_JEV_MODEL").unwrap_or_default();
    let key_env = std::env::var("SAG2AGENT_JEV_API_KEY_ENV")
        .unwrap_or_else(|_| "SAG2AGENT_JEV_API_KEY".to_string());
    let key_env_valid = !key_env.is_empty()
        && key_env
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
    // 与 SystemOneNoulJudge::from_env 一致：既接受大写变量名，也接受直接写入的密钥字面量。
    let key_is_literal = !key_env_valid;
    let key_present = if key_is_literal {
        !key_env.trim().is_empty()
    } else {
        std::env::var(&key_env).is_ok_and(|value| !value.trim().is_empty())
    };
    let endpoint = std::env::var("SAG2AGENT_JEV_ENDPOINT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "https://system-one.dev/v1/systemone".to_string());
    let endpoint_host = endpoint_host(&endpoint);
    let auth_scheme = std::env::var("SAG2AGENT_JEV_AUTH_SCHEME")
        .map_or_else(|_| "bearer".to_string(), |value| value.to_ascii_lowercase());
    let auth_scheme_valid = matches!(auth_scheme.as_str(), "bearer" | "raw");
    let provider_supported = provider.eq_ignore_ascii_case("system-one");
    let (status, detail) = if !enabled {
        (
            "disabled",
            "remote JEV disabled (SAG2AGENT_JEV_REMOTE_ENABLED is not true); BM25 retrieval only"
                .to_string(),
        )
    } else if !provider_supported {
        (
            "invalid",
            format!("SAG2AGENT_JEV_PROVIDER={provider:?} is not supported; set it to system-one"),
        )
    } else if !key_present {
        (
            "invalid",
            "JEV API key is missing from SAG2AGENT_JEV_API_KEY_ENV or the named environment variable"
                .to_string(),
        )
    } else if !auth_scheme_valid {
        (
            "invalid",
            "SAG2AGENT_JEV_AUTH_SCHEME must be bearer or raw".to_string(),
        )
    } else {
        (
            "configured",
            format!(
                "remote JEV configured: provider=system-one model={model} endpoint_host={} auth={auth_scheme} key_source={}",
                endpoint_host.as_deref().unwrap_or("<invalid endpoint>"),
                if key_is_literal { "literal" } else { "env" }
            ),
        )
    };
    serde_json::json!({
        "status": status,
        "detail": detail,
        "enabled": enabled,
        "provider": provider,
        "provider_supported": provider_supported,
        "model": model,
        "endpoint_host": endpoint_host,
        "auth_scheme": auth_scheme,
        "key_env": key_env,
        "key_present": key_present,
    })
}

/// 从端点 URL 中提取主机名，忽略任何用户信息、路径与查询参数。
fn endpoint_host(endpoint: &str) -> Option<String> {
    let rest = endpoint.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host_port.split(':').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

/// 将诊断项转换为 JSON 对象。
fn diagnostic_json(check: &DiagnosticCheck) -> serde_json::Value {
    serde_json::json!({
        "name": check.name,
        "status": check.status,
        "detail": check.detail,
    })
}

fn select_sync_targets(
    store: &SqliteStore,
    args: &SyncArgs,
) -> Result<Vec<sag2agent_infra::sqlite::IndexedTarget>, CliError> {
    let mut targets: Vec<_> = store
        .indexed_targets()?
        .into_iter()
        .filter(|target| target.snapshot_id.is_some())
        .collect();
    if let Some(library) = args.library.as_deref() {
        let library = library.trim();
        if library.is_empty() {
            return Err(CliError::InvalidInput(
                "--library must not be empty".to_string(),
            ));
        }
        targets.retain(|target| target.library.eq_ignore_ascii_case(library));
        if let Some(ecosystem) = args.ecosystem.as_deref() {
            let ecosystem = normalize_ecosystem(ecosystem)?;
            targets.retain(|target| target.ecosystem == ecosystem);
        }
        if let Some(version) = args.version.as_deref() {
            let version = version.trim();
            targets.retain(|target| target.version == version);
        }
        if targets.is_empty() {
            return Err(CliError::InvalidInput(format!(
                "no indexed version matches --library {library:?}"
            )));
        }
    }
    Ok(targets)
}

fn normalize_ecosystem(value: &str) -> Result<String, CliError> {
    let parsed = sag2agent_core::domain::library::Ecosystem::parse(value)?;
    Ok(parsed.as_str().to_string())
}

#[derive(Debug, Default)]
struct SyncCounts {
    updated: usize,
    unchanged: usize,
    stale: usize,
    failed: usize,
    skipped: usize,
}

impl SyncCounts {
    fn record(&mut self, outcome: &str) {
        match outcome {
            "updated" => self.updated += 1,
            "unchanged" => self.unchanged += 1,
            "stale" => self.stale += 1,
            "would_sync" => self.skipped += 1,
            _ => self.failed += 1,
        }
    }
}

fn acquisition_error_kind(error: &AcquisitionError) -> &'static str {
    match error {
        AcquisitionError::Ambiguous(_) => "ambiguous",
        AcquisitionError::InvalidRequest(_) => "invalid_request",
        AcquisitionError::NotFound(_) => "not_found",
        AcquisitionError::Unavailable(_) => "unavailable",
        AcquisitionError::Store(_) => "store",
    }
}

fn freshness_label(freshness: Freshness) -> &'static str {
    match freshness {
        Freshness::Verified => "verified",
        Freshness::Unverified => "unverified",
        Freshness::Stale => "stale",
    }
}

fn clean_options(args: &CleanArgs) -> CleanOptions {
    let any_scope = args.superseded_snapshots
        || args.failed_snapshots
        || args.orphan_documents
        || args.expired_leases;
    if args.all || !any_scope {
        let mut options = CleanOptions::all_safe();
        options.vacuum = args.vacuum;
        options
    } else {
        CleanOptions {
            superseded_snapshots: args.superseded_snapshots,
            failed_snapshots: args.failed_snapshots,
            orphan_documents: args.orphan_documents,
            expired_leases: args.expired_leases,
            vacuum: args.vacuum,
        }
    }
}

fn elapsed_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// 已检测到的宿主 CLI。
struct Hosts {
    claude: Option<PathBuf>,
    codex: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostKind {
    Claude,
    Codex,
}

impl HostKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

fn detect_hosts() -> Hosts {
    Hosts {
        claude: find_on_path("claude"),
        codex: find_on_path("codex"),
    }
}

fn selected_hosts(host: HostArg, hosts: &Hosts) -> Vec<HostKind> {
    match host {
        HostArg::Auto => {
            let mut selected = Vec::new();
            if hosts.claude.is_some() {
                selected.push(HostKind::Claude);
            }
            if hosts.codex.is_some() {
                selected.push(HostKind::Codex);
            }
            selected
        }
        HostArg::Claude => vec![HostKind::Claude],
        HostArg::Codex => vec![HostKind::Codex],
        HostArg::None => Vec::new(),
    }
}

fn host_presence(binary: Option<&Path>) -> serde_json::Value {
    serde_json::json!({
        "installed": binary.is_some(),
        "path": binary.map(path_text),
    })
}

fn host_action(
    host: HostKind,
    scope: ScopeArg,
    action: &str,
    detail: impl Into<String>,
    target: Option<&Path>,
) -> serde_json::Value {
    serde_json::json!({
        "host": host.label(),
        "scope": match scope { ScopeArg::Project => "project", ScopeArg::User => "user" },
        "action": action,
        "target": target.map(path_text),
        "detail": detail.into(),
    })
}

/// 生成 `sag2agent` 在 Claude Code `.mcp.json` 中的 stdio 配置条目。
fn claude_mcp_entry(binary: &Path, data_dir: &Path) -> serde_json::Value {
    serde_json::json!({
        "type": "stdio",
        "command": path_text(binary),
        "args": ["serve", "--data-dir", path_text(data_dir)],
        "env": {},
    })
}

/// 处理 Claude Code 项目级 `.mcp.json`：创建、幂等、冲突检测与备份。
fn init_claude_project(
    project_root: &Path,
    binary: &Path,
    data_dir: &Path,
    args: &InitArgs,
) -> Result<serde_json::Value, CliError> {
    let path = project_root.join(".mcp.json");
    let desired = claude_mcp_entry(binary, data_dir);
    let mut document = match read_json_file(&path) {
        Ok(Some(value)) => value,
        Ok(None) => serde_json::json!({}),
        Err(error) => {
            return Ok(host_action(
                HostKind::Claude,
                ScopeArg::Project,
                "invalid",
                format!("{} is not valid JSON: {error}", path.display()),
                Some(&path),
            ));
        }
    };
    if !document.is_object() {
        return Ok(host_action(
            HostKind::Claude,
            ScopeArg::Project,
            "invalid",
            format!("{} must contain a JSON object", path.display()),
            Some(&path),
        ));
    }
    let servers = document
        .as_object_mut()
        .map(|object| {
            object
                .entry("mcpServers".to_string())
                .or_insert_with(|| serde_json::json!({}))
        })
        .and_then(serde_json::Value::as_object_mut);
    let Some(servers) = servers else {
        return Ok(host_action(
            HostKind::Claude,
            ScopeArg::Project,
            "invalid",
            format!("mcpServers in {} must be a JSON object", path.display()),
            Some(&path),
        ));
    };
    let action = match servers.get(SERVER_NAME) {
        Some(existing) if *existing == desired => "unchanged",
        Some(_) if !args.force => {
            return Ok(host_action(
                HostKind::Claude,
                ScopeArg::Project,
                "conflict",
                format!(
                    "{} already has a different `{SERVER_NAME}` entry; pass --force to replace it (a .bak backup is written first)",
                    path.display()
                ),
                Some(&path),
            ));
        }
        Some(_) => {
            servers.insert(SERVER_NAME.to_string(), desired);
            "updated"
        }
        None => {
            servers.insert(SERVER_NAME.to_string(), desired);
            if path.exists() { "updated" } else { "created" }
        }
    };
    if action == "unchanged" {
        return Ok(host_action(
            HostKind::Claude,
            ScopeArg::Project,
            "unchanged",
            format!("{} already registers `{SERVER_NAME}`", path.display()),
            Some(&path),
        ));
    }
    if args.dry_run {
        let planned = if action == "updated" {
            "would_update"
        } else {
            "would_create"
        };
        return Ok(host_action(
            HostKind::Claude,
            ScopeArg::Project,
            planned,
            format!("would write `{SERVER_NAME}` entry to {}", path.display()),
            Some(&path),
        ));
    }
    write_json_with_backup(&path, &document)?;
    Ok(host_action(
        HostKind::Claude,
        ScopeArg::Project,
        action,
        format!("wrote `{SERVER_NAME}` entry to {}", path.display()),
        Some(&path),
    ))
}

/// 通过官方 `claude mcp add` 命令注册用户级配置（不直接读写用户全局 JSON）。
fn init_claude_user(
    hosts: &Hosts,
    binary: &Path,
    data_dir: &Path,
    args: &InitArgs,
) -> Result<serde_json::Value, CliError> {
    let Some(claude) = hosts.claude.as_deref() else {
        return Ok(host_action(
            HostKind::Claude,
            ScopeArg::User,
            "unsupported",
            "claude CLI not found on PATH",
            None,
        ));
    };
    let binary_text = path_text(binary);
    let data_dir_text = path_text(data_dir);
    if args.dry_run {
        let action = if args.force {
            "would_update"
        } else {
            "would_create"
        };
        return Ok(host_action(
            HostKind::Claude,
            ScopeArg::User,
            action,
            format!(
                "would run: claude mcp add -s user {SERVER_NAME} -- {binary_text} serve --data-dir {data_dir_text}"
            ),
            None,
        ));
    }
    if args.force {
        let _ = run_host_command(claude, &["mcp", "remove", SERVER_NAME, "-s", "user"]);
    }
    let output = run_host_command(
        claude,
        &[
            "mcp",
            "add",
            "-s",
            "user",
            SERVER_NAME,
            "--",
            &binary_text,
            "serve",
            "--data-dir",
            &data_dir_text,
        ],
    )?;
    let combined = format!("{}{}", output.stdout, output.stderr);
    if combined.contains("already exists") {
        return Ok(host_action(
            HostKind::Claude,
            ScopeArg::User,
            "conflict",
            "a user-level `sag2agent` MCP server already exists and was not modified; pass --force to replace it",
            None,
        ));
    }
    if !output.success {
        return Ok(host_action(
            HostKind::Claude,
            ScopeArg::User,
            "failed",
            format!("claude mcp add failed: {}", combined.trim()),
            None,
        ));
    }
    let action = if args.force { "updated" } else { "created" };
    Ok(host_action(
        HostKind::Claude,
        ScopeArg::User,
        action,
        "registered user-level `sag2agent` MCP server through the official Claude Code CLI",
        None,
    ))
}

/// 通过官方 `codex mcp add` 命令注册用户级配置，并在覆盖前检测冲突。
fn init_codex_user(
    hosts: &Hosts,
    binary: &Path,
    data_dir: &Path,
    args: &InitArgs,
) -> Result<serde_json::Value, CliError> {
    let Some(codex) = hosts.codex.as_deref() else {
        return Ok(host_action(
            HostKind::Codex,
            ScopeArg::User,
            "unsupported",
            "codex CLI not found on PATH",
            None,
        ));
    };
    let desired = claude_mcp_entry(binary, data_dir);
    let existing = codex_server_entry(codex, SERVER_NAME);
    let matches = existing
        .as_ref()
        .is_some_and(|entry| codex_entry_matches(entry, &desired));
    if existing.is_some() && matches {
        return Ok(host_action(
            HostKind::Codex,
            ScopeArg::User,
            "unchanged",
            format!("Codex user config already registers `{SERVER_NAME}` with the same command"),
            None,
        ));
    }
    if existing.is_some() && !args.force {
        return Ok(host_action(
            HostKind::Codex,
            ScopeArg::User,
            "conflict",
            format!(
                "Codex user config already has a different `{SERVER_NAME}` server; pass --force to replace it"
            ),
            None,
        ));
    }
    let binary_text = path_text(binary);
    let data_dir_text = path_text(data_dir);
    if args.dry_run {
        let action = if existing.is_some() {
            "would_update"
        } else {
            "would_create"
        };
        return Ok(host_action(
            HostKind::Codex,
            ScopeArg::User,
            action,
            format!(
                "would run: codex mcp add {SERVER_NAME} -- {binary_text} serve --data-dir {data_dir_text}"
            ),
            None,
        ));
    }
    let output = run_host_command(
        codex,
        &[
            "mcp",
            "add",
            SERVER_NAME,
            "--",
            &binary_text,
            "serve",
            "--data-dir",
            &data_dir_text,
        ],
    )?;
    if !output.success {
        return Ok(host_action(
            HostKind::Codex,
            ScopeArg::User,
            "failed",
            format!(
                "codex mcp add failed: {}",
                format!("{}{}", output.stdout, output.stderr).trim()
            ),
            None,
        ));
    }
    let action = if existing.is_some() {
        "updated"
    } else {
        "created"
    };
    Ok(host_action(
        HostKind::Codex,
        ScopeArg::User,
        action,
        "registered user-level `sag2agent` MCP server through the official Codex CLI",
        None,
    ))
}

fn codex_server_entry(codex: &Path, name: &str) -> Option<serde_json::Value> {
    let output = run_host_command(codex, &["mcp", "list", "--json"]).ok()?;
    if !output.success {
        return None;
    }
    let servers: serde_json::Value = serde_json::from_str(&output.stdout).ok()?;
    servers
        .as_array()?
        .iter()
        .find(|server| server.get("name").and_then(serde_json::Value::as_str) == Some(name))
        .cloned()
}

fn codex_entry_matches(entry: &serde_json::Value, desired: &serde_json::Value) -> bool {
    let transport = entry.get("transport");
    let command_matches = transport
        .and_then(|value| value.get("command"))
        .and_then(serde_json::Value::as_str)
        == desired.get("command").and_then(serde_json::Value::as_str);
    let desired_args = desired
        .get("args")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let args_match = transport
        .and_then(|value| value.get("args"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|args| args == &desired_args);
    command_matches && args_match
}

struct HostCommandOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

/// 构造宿主 CLI 进程；Windows 上 `.cmd`/`.bat` 启动器需通过 `cmd.exe /C` 执行。
fn host_process(program: &Path, args: &[&str]) -> ProcessCommand {
    #[cfg(windows)]
    {
        let extension = program
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(extension.as_deref(), Some("cmd" | "bat")) {
            let mut command = ProcessCommand::new("cmd.exe");
            command.arg("/C").arg(program).args(args);
            return command;
        }
    }
    let mut command = ProcessCommand::new(program);
    command.args(args);
    command
}

fn run_host_command(program: &Path, args: &[&str]) -> Result<HostCommandOutput, CliError> {
    let output = host_process(program, args).output().map_err(|error| {
        CliError::InvalidInput(format!("failed to run {}: {error}", program.display()))
    })?;
    Ok(HostCommandOutput {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn resolve_binary(explicit: Option<&Path>) -> Result<PathBuf, CliError> {
    if let Some(path) = explicit {
        if path.as_os_str().is_empty() {
            return Err(CliError::InvalidInput(
                "--binary must not be empty".to_string(),
            ));
        }
        return absolutize(path);
    }
    std::env::current_exe().map_err(|error| {
        CliError::InvalidInput(format!(
            "cannot determine current executable path: {error}; pass --binary"
        ))
    })
}

fn absolutize(path: &Path) -> Result<PathBuf, CliError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let current = std::env::current_dir().map_err(|error| {
        CliError::InvalidInput(format!("cannot determine current directory: {error}"))
    })?;
    Ok(current.join(path))
}

fn read_json_file(path: &Path) -> Result<Option<serde_json::Value>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// 原子写入 JSON，并在覆盖已有文件前保留 `.bak` 备份。
fn write_json_with_backup(path: &Path, value: &serde_json::Value) -> Result<(), CliError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            CliError::InvalidInput(format!(
                "failed to create directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    if path.exists() {
        let mut backup = path.as_os_str().to_os_string();
        backup.push(".bak");
        std::fs::copy(path, PathBuf::from(&backup)).map_err(|error| {
            CliError::InvalidInput(format!(
                "failed to back up {} to {}: {error}",
                path.display(),
                PathBuf::from(&backup).display()
            ))
        })?;
    }
    let mut temp = path.as_os_str().to_os_string();
    temp.push(".tmp");
    let temp_path = PathBuf::from(temp);
    let text = serde_json::to_string_pretty(value)? + "\n";
    std::fs::write(&temp_path, text).map_err(|error| {
        CliError::InvalidInput(format!("failed to write {}: {error}", temp_path.display()))
    })?;
    std::fs::rename(&temp_path, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp_path);
        CliError::InvalidInput(format!("failed to replace {}: {error}", path.display()))
    })?;
    Ok(())
}

fn find_on_path(binary: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions = executable_extensions();
    for directory in std::env::split_paths(&path) {
        for extension in &extensions {
            let mut name = OsString::from(binary);
            name.push(extension);
            let candidate = directory.join(&name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn executable_extensions() -> Vec<OsString> {
    if !cfg!(windows) {
        return vec![OsString::new()];
    }
    std::env::var_os("PATHEXT")
        .map(|value| {
            value
                .to_string_lossy()
                .split(';')
                .filter(|item| !item.trim().is_empty())
                .map(|item| OsString::from(item.trim().to_ascii_lowercase()))
                .collect::<Vec<_>>()
        })
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| {
            [".exe", ".cmd", ".bat"]
                .into_iter()
                .map(OsString::from)
                .collect()
        })
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn print_json(value: &serde_json::Value) -> Result<(), CliError> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_mcp_entry_has_expected_stdio_shape() {
        let entry = claude_mcp_entry(Path::new("/usr/bin/sag2agent"), Path::new("/data"));
        assert_eq!(entry["type"], "stdio");
        assert_eq!(entry["command"], "/usr/bin/sag2agent");
        assert_eq!(entry["args"][0], "serve");
        assert_eq!(entry["args"][1], "--data-dir");
        assert_eq!(entry["args"][2], "/data");
    }

    #[test]
    fn clean_options_default_to_all_safe_categories() {
        let args = CleanArgs {
            superseded_snapshots: false,
            failed_snapshots: false,
            orphan_documents: false,
            expired_leases: false,
            all: false,
            vacuum: true,
            dry_run: false,
            yes: false,
        };
        let options = clean_options(&args);
        assert!(options.any_scope());
        assert!(options.superseded_snapshots);
        assert!(options.failed_snapshots);
        assert!(options.orphan_documents);
        assert!(options.expired_leases);
        assert!(options.vacuum);

        let narrow = CleanArgs {
            superseded_snapshots: true,
            vacuum: false,
            ..args
        };
        let options = clean_options(&narrow);
        assert!(options.superseded_snapshots);
        assert!(!options.failed_snapshots);
        assert!(!options.orphan_documents);
    }

    #[test]
    fn init_project_config_is_idempotent_and_detects_conflicts() {
        let project = tempfile::tempdir().expect("tempdir");
        let data_dir = tempfile::tempdir().expect("tempdir");
        let binary = Path::new("/opt/sag2agent");
        let args = InitArgs {
            host: HostArg::Claude,
            scope: ScopeArg::Project,
            project_root: project.path().to_path_buf(),
            dry_run: false,
            yes: false,
            force: false,
            binary: Some(binary.to_path_buf()),
        };
        let first = init_claude_project(project.path(), binary, data_dir.path(), &args)
            .expect("first init");
        assert_eq!(first["action"], "created");
        let config_path = project.path().join(".mcp.json");
        let written = read_json_file(&config_path).expect("read").expect("json");
        assert_eq!(
            written["mcpServers"]["sag2agent"],
            claude_mcp_entry(binary, data_dir.path())
        );
        // 幂等：再次执行不改变内容。
        let second = init_claude_project(project.path(), binary, data_dir.path(), &args)
            .expect("second init");
        assert_eq!(second["action"], "unchanged");
        // 冲突：不同参数不覆盖，除非 --force。
        let conflict = init_claude_project(
            project.path(),
            Path::new("/other/sag2agent"),
            data_dir.path(),
            &args,
        )
        .expect("conflict");
        assert_eq!(conflict["action"], "conflict");
        let forced = init_claude_project(
            project.path(),
            Path::new("/other/sag2agent"),
            data_dir.path(),
            &InitArgs {
                force: true,
                ..args
            },
        )
        .expect("forced");
        assert_eq!(forced["action"], "updated");
        assert!(project.path().join(".mcp.json.bak").exists());
        let updated = read_json_file(&config_path).expect("read").expect("json");
        assert_eq!(
            updated["mcpServers"]["sag2agent"]["command"],
            "/other/sag2agent"
        );
    }

    #[test]
    fn init_project_preserves_other_mcp_servers_and_dry_run_writes_nothing() {
        let project = tempfile::tempdir().expect("tempdir");
        let config_path = project.path().join(".mcp.json");
        std::fs::write(
            &config_path,
            r#"{"mcpServers":{"other":{"type":"stdio","command":"x","args":[]}},"extra":true}"#,
        )
        .expect("seed config");
        let args = InitArgs {
            host: HostArg::Claude,
            scope: ScopeArg::Project,
            project_root: project.path().to_path_buf(),
            dry_run: true,
            yes: false,
            force: false,
            binary: Some(PathBuf::from("/opt/sag2agent")),
        };
        let plan = init_claude_project(
            project.path(),
            Path::new("/opt/sag2agent"),
            Path::new("/data"),
            &args,
        )
        .expect("dry run");
        assert_eq!(plan["action"], "would_update");
        let unchanged = std::fs::read_to_string(&config_path).expect("read");
        assert!(unchanged.contains("\"other\""));
        assert!(!unchanged.contains("sag2agent"));
        let applied = init_claude_project(
            project.path(),
            Path::new("/opt/sag2agent"),
            Path::new("/data"),
            &InitArgs {
                dry_run: false,
                ..args
            },
        )
        .expect("apply");
        assert_eq!(applied["action"], "updated");
        let written = read_json_file(&config_path).expect("read").expect("json");
        assert!(written["mcpServers"]["other"].is_object());
        assert_eq!(written["extra"], true);
        assert_eq!(
            written["mcpServers"]["sag2agent"]["command"],
            "/opt/sag2agent"
        );
    }
}
