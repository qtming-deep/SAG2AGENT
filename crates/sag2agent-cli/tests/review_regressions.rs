//! 独立审查发现问题的回归测试。
//!
//! 覆盖：同一来源更新后新快照不混入旧修订、跨格式内容哈希隔离、同名章节不合并、
//! Unicode 大小写章节匹配、跨生态同名库消歧、HTML 嵌套深度防护以及 MCP 参数校验语义。

mod common;
use common::McpProcess;

use sag2agent_core::application::ingest::{IngestDocument, IngestRequest};
use sag2agent_core::application::query::QueryDocs;
use sag2agent_core::application::read::ReadDoc;
use sag2agent_core::domain::chunking::ChunkingConfig;
use sag2agent_core::domain::document::DocumentFormat;
use sag2agent_core::domain::library::{Ecosystem, ExactVersion, LibraryId};
use sag2agent_core::domain::retrieval::{
    QueryRequest, QueryResponse, QueryStatus, ReadDocRequest, RetrievalMode,
};
use sag2agent_core::error::{IngestError, QueryError, StoreError};
use sag2agent_core::ports::repository::{
    EvidenceRecord, IngestOutcome, KnowledgeRepository, RetrievalRecord, SectionLookup,
};
use sag2agent_core::ports::retrieval::CandidateRetriever;
use sag2agent_infra::parser::DocumentParser;
use sag2agent_infra::runtime::{SystemClock, UuidIdGenerator};
use sag2agent_infra::sqlite::SqliteStore;
use sag2agent_retrieval::bm25::{Bm25Config, Bm25Retriever};
use serde_json::json;

fn ingest_raw(
    store: &SqliteStore,
    ecosystem: &str,
    name: &str,
    version: &str,
    source_url: &str,
    format: DocumentFormat,
    raw: &str,
) -> (String, String, IngestOutcome) {
    let library = LibraryId::parse(Ecosystem::parse(ecosystem).unwrap(), name).unwrap();
    let version = ExactVersion::parse(version).unwrap();
    let result = IngestDocument::new(
        &DocumentParser,
        store,
        &SystemClock,
        ChunkingConfig::default(),
    )
    .execute(IngestRequest {
        library,
        version,
        source_url: source_url.to_string(),
        format,
        raw_content: raw.to_string(),
        title_hint: None,
        fallback_title: "doc".to_string(),
    })
    .expect("ingest must succeed");
    (result.document_id, result.snapshot_id, result.outcome)
}

fn run_query(store: &SqliteStore, request: &QueryRequest) -> Result<QueryResponse, QueryError> {
    let retriever = Bm25Retriever::new(store, Bm25Config::default());
    QueryDocs::new(store, &retriever, &SystemClock, &UuidIdGenerator).execute(request)
}

fn base_query(query: &str, library: &str) -> QueryRequest {
    QueryRequest {
        query: query.to_string(),
        library: Some(library.to_string()),
        ecosystem: None,
        version: None,
        project_root: None,
    }
}

#[test]
fn updated_source_replaces_old_revision_in_new_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    let url = "file:///docs/guide.md";
    let v1 =
        "# Guide\n\n## Alpha\n\nLEGACYONLYXYZ only in revision one.\n\n## Shared\n\nCommon body.\n";
    let v2 = "# Guide\n\n## Beta\n\nFRESHONLYXYZ only in revision two.\n\n## Shared\n\nCommon body updated.\n";

    let (doc_v1, snap_v1, outcome1) = ingest_raw(
        &store,
        "crates.io",
        "pkg",
        "1.0.0",
        url,
        DocumentFormat::Markdown,
        v1,
    );
    assert_eq!(outcome1, IngestOutcome::Published);

    let (doc_v2, snap_v2, outcome2) = ingest_raw(
        &store,
        "crates.io",
        "pkg",
        "1.0.0",
        url,
        DocumentFormat::Markdown,
        v2,
    );
    assert_eq!(outcome2, IngestOutcome::Published);
    assert_ne!(doc_v1, doc_v2);
    assert_ne!(snap_v1, snap_v2);

    // 再次摄取相同内容必须复用当前快照与文档，不得重复发布。
    let (_, snap_again, outcome_again) = ingest_raw(
        &store,
        "crates.io",
        "pkg",
        "1.0.0",
        url,
        DocumentFormat::Markdown,
        v2,
    );
    assert_eq!(outcome_again, IngestOutcome::Unchanged);
    assert_eq!(snap_again, snap_v2);

    let latest = run_query(&store, &base_query("LEGACYONLYXYZ", "pkg")).expect("query latest");
    assert_eq!(latest.status.as_str(), "no_evidence");
    assert!(
        latest
            .evidence
            .iter()
            .all(|item| item.document_id != doc_v1 && item.snapshot_id != snap_v1)
    );

    let current = run_query(&store, &base_query("FRESHONLYXYZ", "pkg")).expect("query v2");
    assert_eq!(current.status.as_str(), "success");
    assert!(
        current
            .evidence
            .iter()
            .all(|item| item.document_id == doc_v2 && item.snapshot_id == snap_v2)
    );

    // 历史快照绑定读取仍可回溯到旧内容。
    let old_doc = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: doc_v1.clone(),
            section: None,
            snapshot_id: Some(snap_v1.clone()),
        })
        .expect("read old snapshot");
    assert_eq!(old_doc.status.as_str(), "success");
    assert!(
        old_doc
            .content
            .as_deref()
            .unwrap()
            .contains("LEGACYONLYXYZ")
    );

    // 未显式绑定快照读取旧文档 ID 时，不得错误绑定到不包含它的新快照。
    let unbound_old = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: doc_v1,
            section: None,
            snapshot_id: None,
        })
        .expect("read unbound old");
    assert_eq!(unbound_old.status.as_str(), "success");
    assert_eq!(unbound_old.snapshot_id.as_deref(), Some(snap_v1.as_str()));
}

#[test]
fn processing_fingerprint_reindexes_documents_when_chunking_changes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    let raw = "# Guide\n\nThis paragraph contains enough words to produce several chunks at a short limit.";
    let request = || IngestRequest {
        library: LibraryId::parse(Ecosystem::parse("crates.io").unwrap(), "chunking").unwrap(),
        version: ExactVersion::parse("1.0.0").unwrap(),
        source_url: "file:///guide.md".to_string(),
        format: DocumentFormat::Markdown,
        raw_content: raw.to_string(),
        title_hint: None,
        fallback_title: "guide".to_string(),
    };
    let first = IngestDocument::new(
        &DocumentParser,
        &store,
        &SystemClock,
        ChunkingConfig {
            target_chars: 24,
            max_chars: 24,
        },
    )
    .execute(request())
    .expect("first ingest");
    let second = IngestDocument::new(
        &DocumentParser,
        &store,
        &SystemClock,
        ChunkingConfig {
            target_chars: 180,
            max_chars: 180,
        },
    )
    .execute(request())
    .expect("rechunked ingest");

    assert_eq!(first.outcome, IngestOutcome::Published);
    assert_eq!(second.outcome, IngestOutcome::Published);
    assert_ne!(first.document_id, second.document_id);
    assert_ne!(first.snapshot_id, second.snapshot_id);
}

#[test]
fn camel_case_and_cjk_queries_match_normalized_document_terms() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    ingest_raw(
        &store,
        "crates.io",
        "symbols",
        "1.0.0",
        "file:///symbols.md",
        DocumentFormat::Markdown,
        "# Guide\n\n## Cancellation Token\n\nUse a cancellation token to stop tasks.\n\n## 中文检索\n\n优雅关闭服务时等待任务退出。",
    );

    let camel_case =
        run_query(&store, &base_query("CancellationToken", "symbols")).expect("camel case query");
    assert_eq!(camel_case.status.as_str(), "success");
    assert!(
        camel_case.evidence[0]
            .content
            .contains("cancellation token")
    );

    let cjk = run_query(&store, &base_query("优雅关闭", "symbols")).expect("CJK query");
    assert_eq!(cjk.status.as_str(), "success");
    assert!(cjk.evidence[0].content.contains("优雅关闭"));
}

#[test]
fn identical_raw_bytes_in_different_formats_do_not_share_normalized_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    let raw = "<h1>Title</h1><p>body text</p>";
    let (doc_html, _, _) = ingest_raw(
        &store,
        "crates.io",
        "pkg",
        "1.0.0",
        "file:///a.html",
        DocumentFormat::Html,
        raw,
    );
    let (doc_md, _, _) = ingest_raw(
        &store,
        "crates.io",
        "pkg",
        "1.0.0",
        "file:///b.md",
        DocumentFormat::Markdown,
        raw,
    );
    assert_ne!(doc_html, doc_md);

    let html_doc = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: doc_html,
            section: None,
            snapshot_id: None,
        })
        .unwrap();
    let md_doc = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: doc_md,
            section: None,
            snapshot_id: None,
        })
        .unwrap();
    assert!(
        html_doc.content.as_deref().unwrap().contains("# Title"),
        "HTML must be converted to Markdown, got {:?}",
        html_doc.content
    );
    assert_eq!(md_doc.content.as_deref(), Some(raw));
}

#[test]
fn ambiguous_section_title_and_unicode_case_matching() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    let raw = "# Guide\n\n## A\n\n### Examples\n\nALPHA_EXAMPLE_BODY.\n\n## B\n\n### Examples\n\nBETA_EXAMPLE_BODY.\n\n## Überblick\n\nOVERVIEW_BODY.\n";
    let (doc_id, _, _) = ingest_raw(
        &store,
        "crates.io",
        "pkg",
        "1.0.0",
        "file:///s.md",
        DocumentFormat::Markdown,
        raw,
    );

    // 短标题命中两个不同父路径时必须返回歧义，不得合并内容。
    let lookup = store.find_section_chunks(&doc_id, "Examples").unwrap();
    match lookup {
        SectionLookup::Ambiguous(paths) => assert_eq!(paths.len(), 2),
        other => panic!("expected ambiguous section lookup, got {other:?}"),
    }
    let ambiguous = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: doc_id.clone(),
            section: Some("Examples".to_string()),
            snapshot_id: None,
        })
        .unwrap();
    assert_eq!(ambiguous.status.as_str(), "ambiguous");
    assert!(ambiguous.content.is_none());

    // 完整标题路径精确选中单一章节。
    let specific = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: doc_id.clone(),
            section: Some("Guide > B > Examples".to_string()),
            snapshot_id: None,
        })
        .unwrap();
    assert_eq!(specific.status.as_str(), "success");
    let content = specific.content.unwrap();
    assert!(content.contains("BETA_EXAMPLE_BODY."));
    assert!(!content.contains("ALPHA_EXAMPLE_BODY."));
    assert_eq!(specific.section.as_deref(), Some("Guide > B > Examples"));

    // 非 ASCII 大小写折叠匹配。
    let unicode = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: doc_id,
            section: Some("überblick".to_string()),
            snapshot_id: None,
        })
        .unwrap();
    assert_eq!(unicode.status.as_str(), "success");
    assert!(
        unicode
            .content
            .as_deref()
            .unwrap()
            .contains("OVERVIEW_BODY.")
    );
}

#[test]
fn same_name_across_ecosystems_can_be_disambiguated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    ingest_raw(
        &store,
        "crates.io",
        "hex",
        "1.0.0",
        "https://crates.io/hex",
        DocumentFormat::Markdown,
        "# Hex Crate\n\nCRATES_HEX_CONTENT encode bytes.",
    );
    ingest_raw(
        &store,
        "npm",
        "hex",
        "2.0.0",
        "https://npmjs.com/hex",
        DocumentFormat::Markdown,
        "# Hex Npm\n\nNPM_HEX_CONTENT parse string.",
    );

    let ambiguous = run_query(&store, &base_query("hex", "hex")).expect("query without ecosystem");
    assert_eq!(ambiguous.status.as_str(), "ambiguous");
    assert!(ambiguous.message.as_deref().unwrap().contains("crates.io"));

    let mut crates_req = base_query("CRATES_HEX_CONTENT", "hex");
    crates_req.ecosystem = Some("crates.io".to_string());
    let crates_hit = run_query(&store, &crates_req).expect("query crates.io");
    assert_eq!(crates_hit.status.as_str(), "success");
    assert_eq!(crates_hit.resolved_version.as_deref(), Some("1.0.0"));
    assert!(
        crates_hit.evidence[0]
            .content
            .contains("CRATES_HEX_CONTENT")
    );

    let mut npm_req = base_query("NPM_HEX_CONTENT", "hex");
    npm_req.ecosystem = Some("npm".to_string());
    npm_req.version = Some("latest".to_string());
    let npm_hit = run_query(&store, &npm_req).expect("query npm");
    assert_eq!(npm_hit.status.as_str(), "success");
    assert_eq!(npm_hit.resolved_version.as_deref(), Some("2.0.0"));
    assert!(npm_hit.evidence[0].content.contains("NPM_HEX_CONTENT"));
}

#[test]
fn repository_rejects_evidence_with_mismatched_document_and_chunk() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    let (source_document_id, _, _) = ingest_raw(
        &store,
        "crates.io",
        "evidence-check",
        "1.0.0",
        "file:///evidence.md",
        DocumentFormat::Markdown,
        "# Evidence\n\n## Source\n\nUNIQUE_EVIDENCE_MARKER supports this claim.",
    );
    let (other_document_id, snapshot_id, _) = ingest_raw(
        &store,
        "crates.io",
        "evidence-check",
        "1.0.0",
        "file:///other.md",
        DocumentFormat::Markdown,
        "# Other\n\n## Text\n\nA different document in the same snapshot.",
    );
    let retriever = Bm25Retriever::new(&store, Bm25Config::default());
    let hit = retriever
        .retrieve(&snapshot_id, "UNIQUE_EVIDENCE_MARKER", 1)
        .unwrap()
        .remove(0);
    assert_eq!(hit.document_id, source_document_id);
    let record = RetrievalRecord {
        id: "run_wrong_document".to_string(),
        query: "UNIQUE_EVIDENCE_MARKER".to_string(),
        library_name: Some("evidence-check".to_string()),
        requested_version: Some("1.0.0".to_string()),
        resolved_library: Some("lib_evidence_check".to_string()),
        resolved_version: Some("1.0.0".to_string()),
        resolved_snapshot_id: Some(snapshot_id.clone()),
        retrieval_mode: RetrievalMode::Bm25,
        status: QueryStatus::Success,
        evidence: vec![EvidenceRecord {
            id: "ev_wrong_document".to_string(),
            snapshot_id,
            document_id: other_document_id,
            chunk_id: hit.chunk_id,
            rank: 0,
            score: hit.score,
        }],
        created_at: "2026-12-24T00:00:00Z".to_string(),
    };

    assert!(matches!(
        store.record_retrieval(&record),
        Err(StoreError::Integrity(_))
    ));
    assert_eq!(store.status().unwrap().retrieval_runs, 0);
}

#[test]
fn deeply_nested_html_is_rejected_without_stack_overflow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    let deep = format!(
        "<html><body><main>{}deep content{}</main></body></html>",
        "<div>".repeat(600),
        "</div>".repeat(600)
    );
    let library = LibraryId::parse(Ecosystem::parse("crates.io").unwrap(), "deep").unwrap();
    let error = IngestDocument::new(
        &DocumentParser,
        &store,
        &SystemClock,
        ChunkingConfig::default(),
    )
    .execute(IngestRequest {
        library,
        version: ExactVersion::parse("1.0.0").unwrap(),
        source_url: "file:///deep.html".to_string(),
        format: DocumentFormat::Html,
        raw_content: deep,
        title_hint: None,
        fallback_title: "deep".to_string(),
    })
    .expect_err("deeply nested HTML must fail cleanly");
    assert!(matches!(
        error,
        IngestError::Processing(sag2agent_core::error::ProcessingError::InvalidContent(_))
    ));
    // 失败不得破坏知识库既有状态。
    assert_eq!(store.status().unwrap().documents, 0);
}

#[test]
fn invalid_versions_are_rejected_as_domain_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    ingest_raw(
        &store,
        "crates.io",
        "tokio",
        "1.40.0",
        "file:///t.md",
        DocumentFormat::Markdown,
        "# Tokio\n\ngraceful shutdown",
    );
    for bad in ["^1.40", "~1.40", ">=1.40.0", "*", "", "   "] {
        let mut req = base_query("shutdown", "tokio");
        req.version = Some(bad.to_string());
        if bad.trim().is_empty() {
            // 空字符串按未指定处理，不视为非法参数。
            assert!(run_query(&store, &req).is_ok());
            continue;
        }
        assert!(
            matches!(run_query(&store, &req), Err(QueryError::InvalidVersion(_))),
            "version {bad:?} must be rejected"
        );
    }
}

// ---------------------------------------------------------------------------
// MCP stdio 层参数与错误语义回归
// ---------------------------------------------------------------------------

#[test]
fn mcp_invalid_arguments_and_unknown_tools_return_json_rpc_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    let (doc_id, _, _) = ingest_raw(
        &store,
        "crates.io",
        "tokio",
        "1.40.0",
        "file:///t.md",
        DocumentFormat::Markdown,
        "# Tokio\n\n## Shutdown\n\ngraceful shutdown signal",
    );
    drop(store);

    let mut server = McpProcess::start(dir.path());
    server.initialize();

    // 缺失必填字段 / 字段类型错误 / 非法库名 / 未知工具 -> JSON-RPC -32602。
    let cases = [
        ("query_docs", json!({"library": "tokio"})),
        ("query_docs", json!({"query": 123, "library": "tokio"})),
        ("read_doc", json!({})),
        ("read_doc", json!({"document_id": "   "})),
        ("nonexistent_tool", json!({})),
    ];
    for (offset, (name, args)) in cases.into_iter().enumerate() {
        let id = 10 + u64::try_from(offset).unwrap();
        let response = server.call_tool(id, name, &args);
        assert_eq!(
            response["error"]["code"], -32602,
            "expected -32602 for {name} {args}, got {response}"
        );
    }

    // 不带 Cargo 项目上下文的版本范围属于解析歧义业务结果，而非 -32602。
    let range = server.call_tool(
        20,
        "query_docs",
        &json!({"query": "shutdown", "library": "tokio", "version": "^1.0"}),
    );
    assert!(range.get("error").is_none(), "{range}");
    assert_eq!(range["result"]["structuredContent"]["status"], "ambiguous");

    // 版本未收录是业务 no_evidence；正确参数返回结构化证据并可被 read_doc 回溯。
    let unknown_ver = server.call_tool(
        30,
        "query_docs",
        &json!({"query": "shutdown", "library": "tokio", "version": "9.9.9"}),
    );
    assert!(unknown_ver.get("error").is_none(), "{unknown_ver}");
    assert_eq!(
        unknown_ver["result"]["structuredContent"]["status"],
        "no_evidence"
    );

    let read = server.call_tool(
        31,
        "read_doc",
        &json!({"document_id": doc_id, "section": "Shutdown"}),
    );
    assert_eq!(read["result"]["structuredContent"]["status"], "success");
    assert!(
        read["result"]["structuredContent"]["content"]
            .as_str()
            .unwrap()
            .contains("graceful shutdown signal")
    );
}

// ---------------------------------------------------------------------------
// 多生态项目根目录解析：离线模式下按锁文件精确版本定位本地快照
// ---------------------------------------------------------------------------

fn write_project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("project tempdir");
    for (name, content) in files {
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create project dir");
        }
        std::fs::write(path, content).expect("write project file");
    }
    dir
}

/// 为离线锁文件解析测试写入 npm 与 `PyPI` 的本地快照。
fn ingest_lockfile_fixtures(store: &SqliteStore) {
    ingest_raw(
        store,
        "npm",
        "zod",
        "3.23.8",
        "file:///zod/README.md",
        DocumentFormat::Markdown,
        "# Zod\n\n## Parsing\n\nUse `z.string().parse(value)` to validate input at runtime.",
    );
    ingest_raw(
        store,
        "pypi",
        "fastapi",
        "0.115.0",
        "file:///fastapi/docs.md",
        DocumentFormat::Markdown,
        "# FastAPI\n\n## Path Parameters\n\nDeclare path parameters with typed function arguments.",
    );
}

#[test]
fn offline_project_root_resolves_npm_and_python_lockfiles_through_mcp() {
    let data_dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(data_dir.path().join("knowledge.db")).expect("open store");
    ingest_lockfile_fixtures(&store);
    drop(store);

    let npm_project = write_project(&[
        ("package.json", r#"{"dependencies":{"zod":"^3.0.0"}}"#),
        (
            "package-lock.json",
            r#"{"lockfileVersion":3,"packages":{"node_modules/zod":{"version":"3.23.8"}}}"#,
        ),
    ]);
    let python_project = write_project(&[
        (
            "pyproject.toml",
            "[project]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\"fastapi>=0.100\"]\n",
        ),
        (
            "uv.lock",
            "version = 1\n[[package]]\nname = \"fastapi\"\nversion = \"0.115.0\"\n",
        ),
    ]);

    let mut server = McpProcess::start(data_dir.path());
    server.initialize();

    let npm = server.call_tool(
        40,
        "query_docs",
        &json!({
            "query": "How does zod parse a string at runtime?",
            "project_root": npm_project.path().to_string_lossy(),
        }),
    );
    assert!(npm.get("error").is_none(), "{npm}");
    let content = &npm["result"]["structuredContent"];
    assert_eq!(content["status"], "success", "{npm}");
    assert_eq!(content["library"], "zod", "{npm}");
    assert_eq!(content["resolved_version"], "3.23.8", "{npm}");
    assert_eq!(content["version_match"], "exact", "{npm}");
    assert_eq!(content["freshness"], "unverified", "{npm}");

    let python = server.call_tool(
        41,
        "query_docs",
        &json!({
            "query": "How does fastapi declare path parameters?",
            "project_root": python_project.path().to_string_lossy(),
            "ecosystem": "pip",
        }),
    );
    assert!(python.get("error").is_none(), "{python}");
    let content = &python["result"]["structuredContent"];
    assert_eq!(content["status"], "success", "{python}");
    assert_eq!(content["library"], "fastapi", "{python}");
    assert_eq!(content["resolved_version"], "0.115.0", "{python}");
}

#[test]
fn offline_project_root_rejects_stale_and_unlocked_npm_projects() {
    let data_dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(data_dir.path().join("knowledge.db")).expect("open store");
    ingest_lockfile_fixtures(&store);
    drop(store);

    // 未锁定到本地快照版本的 npm 项目必须如实返回 no_evidence，而不是猜测版本。
    let stale_project = write_project(&[
        ("package.json", r#"{"dependencies":{"zod":"^3.0.0"}}"#),
        (
            "package-lock.json",
            r#"{"lockfileVersion":3,"packages":{"node_modules/zod":{"version":"3.22.4"}}}"#,
        ),
    ]);
    let mut server = McpProcess::start(data_dir.path());
    server.initialize();
    let stale = server.call_tool(
        42,
        "query_docs",
        &json!({
            "query": "How does zod parse a string at runtime?",
            "project_root": stale_project.path().to_string_lossy(),
        }),
    );
    assert!(stale.get("error").is_none(), "{stale}");
    assert_eq!(
        stale["result"]["structuredContent"]["status"], "no_evidence",
        "{stale}"
    );

    // 项目缺少锁文件属于依赖解析歧义，不是协议错误。
    let unlocked = write_project(&[("package.json", r#"{"dependencies":{"zod":"^3.0.0"}}"#)]);
    let ambiguous = server.call_tool(
        43,
        "query_docs",
        &json!({
            "query": "How does zod parse a string at runtime?",
            "project_root": unlocked.path().to_string_lossy(),
        }),
    );
    assert!(ambiguous.get("error").is_none(), "{ambiguous}");
    assert_eq!(
        ambiguous["result"]["structuredContent"]["status"], "ambiguous",
        "{ambiguous}"
    );
}
