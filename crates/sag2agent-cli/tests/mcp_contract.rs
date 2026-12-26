//! 集成契约测试：真实技术文档 → 解析 → SQLite FTS5 → BM25 → MCP 工具响应。

mod common;
use common::McpProcess;
use std::path::{Path, PathBuf};

use jsonschema::validator_for;
use sag2agent_core::application::ingest::{IngestDocument, IngestRequest};
use sag2agent_core::application::query::QueryDocs;
use sag2agent_core::application::read::ReadDoc;
use sag2agent_core::domain::document::{DocumentFormat, MAX_DOCUMENT_BYTES};
use sag2agent_core::domain::library::{Ecosystem, ExactVersion, LibraryId};
use sag2agent_core::domain::retrieval::{
    QueryRequest, QueryResponse, ReadDocRequest, ReadDocResponse, RetrievalMetrics,
};
use sag2agent_core::ports::repository::KnowledgeRepository;
use sag2agent_infra::parser::DocumentParser;
use sag2agent_infra::runtime::{SystemClock, UuidIdGenerator};
use sag2agent_infra::sqlite::SqliteStore;
use sag2agent_retrieval::bm25::{Bm25Config, Bm25Retriever};
use serde_json::{Value, json};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/docs")
        .join(name)
}

fn schema(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/contracts")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read schema {}: {error}", path.display()));
    serde_json::from_str(&text).expect("schema must be valid JSON")
}

fn ingest_fixture(store: &SqliteStore, name: &str, library: &str, version: &str) -> String {
    let path = fixture(name);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read fixture {}: {error}", path.display()));
    let format = DocumentFormat::from_path(&path).expect("fixture format must be recognized");
    let library_id = LibraryId::parse(Ecosystem::parse(Ecosystem::CRATES_IO).unwrap(), library)
        .expect("library name must be valid");
    let version = ExactVersion::parse(version).expect("version must be exact");
    let source_url = format!("file://{}", path.to_string_lossy().replace('\\', "/"));
    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled");

    let result = IngestDocument::new(
        &DocumentParser,
        store,
        &SystemClock,
        sag2agent_core::domain::chunking::ChunkingConfig::default(),
    )
    .execute(IngestRequest {
        library: library_id,
        version,
        source_url,
        format,
        raw_content: raw,
        title_hint: None,
        fallback_title: fallback_title.to_owned(),
    })
    .expect("ingest must succeed");
    result.document_id
}

fn query(store: &SqliteStore, request: &QueryRequest) -> QueryResponse {
    let retriever = Bm25Retriever::new(store, Bm25Config::default());
    QueryDocs::new(store, &retriever, &SystemClock, &UuidIdGenerator)
        .execute(request)
        .expect("query must not fail")
}

#[test]
#[allow(clippy::too_many_lines)]
fn end_to_end_vertical_slice_with_version_isolation_and_provenance() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");

    let doc_140 = ingest_fixture(
        &store,
        "tokio-1.40.0-graceful-shutdown.md",
        "tokio",
        "1.40.0",
    );
    let doc_141 = ingest_fixture(
        &store,
        "tokio-1.41.0-graceful-shutdown.md",
        "tokio",
        "1.41.0",
    );
    let doc_axum = ingest_fixture(&store, "axum-0.8.0-graceful-shutdown.html", "axum", "0.8.0");
    assert_ne!(doc_140, doc_141);

    // 1. 精确版本检索：1.40.0 不应包含 1.41.0 独有描述。
    let r140 = query(
        &store,
        &QueryRequest {
            query: "CancellationToken TaskTracker child_token JoinSet".to_owned(),
            ecosystem: None,
            library: Some("tokio".to_owned()),
            version: Some("1.40.0".to_owned()),
            project_root: None,
        },
    );
    assert_eq!(r140.status.as_str(), "success");
    assert_eq!(r140.resolved_version.as_deref(), Some("1.40.0"));
    assert_eq!(serde_json::to_value(r140.version_match).unwrap(), "exact");
    assert_eq!(serde_json::to_value(r140.freshness).unwrap(), "unverified");
    assert_eq!(r140.retrieval_mode.as_str(), "bm25");
    assert_ne!(r140.evidence.len(), 0);
    let scores: Vec<f64> = r140.evidence.iter().map(|e| e.score).collect();
    let mut sorted = scores.clone();
    sorted.sort_by(|a, b| b.total_cmp(a));
    assert_eq!(
        scores, sorted,
        "evidence must be ordered by descending score"
    );
    let first_snapshot = r140.evidence[0].snapshot_id.clone();
    assert!(
        r140.evidence
            .iter()
            .all(|e| e.document_id == doc_140 && e.snapshot_id == first_snapshot)
    );
    assert!(
        r140.evidence
            .iter()
            .all(|e| !e.content.contains("In this documentation snapshot"))
    );
    assert!(r140.evidence.iter().any(|e| e.score > 0.0));

    // 2. 默认 latest 检索：应解析到 1.41.0 并包含独有描述。
    let r_latest = query(
        &store,
        &QueryRequest {
            query: "shutdown helpers prefer TaskTracker over JoinSet".to_owned(),
            ecosystem: None,
            library: Some("tokio".to_owned()),
            version: None,
            project_root: None,
        },
    );
    assert_eq!(r_latest.status.as_str(), "success");
    assert_eq!(r_latest.resolved_version.as_deref(), Some("1.41.0"));
    assert_eq!(
        serde_json::to_value(r_latest.version_match).unwrap(),
        "latest"
    );
    assert!(r_latest.evidence.iter().all(|e| e.document_id == doc_141));
    let full_141 = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: doc_141.clone(),
            section: None,
            snapshot_id: None,
        })
        .expect("read 1.41 document");
    assert!(
        full_141
            .content
            .as_deref()
            .unwrap()
            .contains("1.41 documentation snapshot")
    );

    // 3. HTML 解析：main 内容被索引，导航、页脚与脚本未进入证据。
    let r_axum = query(
        &store,
        &QueryRequest {
            query: "with_graceful_shutdown shutdown_signal SIGTERM".to_owned(),
            ecosystem: None,
            library: Some("axum".to_owned()),
            version: Some("0.8.0".to_owned()),
            project_root: None,
        },
    );
    assert_eq!(r_axum.status.as_str(), "success");
    assert_eq!(r_axum.resolved_version.as_deref(), Some("0.8.0"));
    assert!(r_axum.evidence.iter().all(|e| e.document_id == doc_axum));
    assert!(
        r_axum
            .evidence
            .iter()
            .any(|e| e.content.contains("with_graceful_shutdown"))
    );
    assert!(
        r_axum
            .evidence
            .iter()
            .all(|e| !e.content.contains("__docs_analytics")
                && !e.content.contains("Footer links that must not appear")
                && !e.content.contains("Changelog"))
    );

    // 4. read_doc 读取原始文档及指定章节，且保留快照绑定。
    let evidence = &r140.evidence[0];
    let read = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: evidence.document_id.clone(),
            section: None,
            snapshot_id: Some(evidence.snapshot_id.clone()),
        })
        .expect("read_doc must succeed");
    assert_eq!(read.status.as_str(), "success");
    assert_eq!(
        read.snapshot_id.as_deref(),
        Some(evidence.snapshot_id.as_str())
    );
    assert_eq!(
        read.source_url.as_deref(),
        Some(evidence.source_url.as_str())
    );
    assert!(
        read.content
            .as_deref()
            .unwrap()
            .contains("Graceful Shutdown in Tokio")
    );
    assert!(
        read.sections
            .iter()
            .any(|s| s.ends_with(" > CancellationToken and TaskTracker"))
    );

    let section = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: evidence.document_id.clone(),
            section: Some(evidence.section.clone()),
            snapshot_id: Some(evidence.snapshot_id.clone()),
        })
        .expect("read_doc section must succeed");
    assert_eq!(section.status.as_str(), "success");
    assert!(
        section
            .content
            .as_deref()
            .unwrap()
            .contains(evidence.content.as_str())
    );

    // 5. 契约 JSON Schema 校验。
    let q_schema = schema("query-response.schema.json");
    let validator = validator_for(&q_schema).expect("query schema must compile");
    assert!(
        validator.is_valid(&serde_json::to_value(&r140).expect("serialize query response")),
        "query response must match JSON Schema"
    );
    let mut response_with_metrics = r140.clone();
    response_with_metrics.retrieval_metrics = Some(RetrievalMetrics {
        rounds: 2,
        judgments: 12,
        model_requests: 2,
        model: Some("system-one-test".to_string()),
        input_tokens: Some(24),
        output_tokens: Some(6),
    });
    assert!(
        validator.is_valid(
            &serde_json::to_value(response_with_metrics).expect("serialize metrics response")
        ),
        "optional retrieval metrics must match JSON Schema"
    );
    let r_schema = schema("read-doc-response.schema.json");
    let validator = validator_for(&r_schema).expect("read schema must compile");
    assert!(
        validator.is_valid(&serde_json::to_value(&read).expect("serialize read response")),
        "read response must match JSON Schema"
    );

    // 6. 内容未变化不得重复构建索引；变更后发布新快照并保留旧快照。
    let before = store.status().expect("status");
    let first_snapshot = r140.evidence[0].snapshot_id.clone();
    let r140_again = ingest_fixture(
        &store,
        "tokio-1.40.0-graceful-shutdown.md",
        "tokio",
        "1.40.0",
    );
    assert_eq!(r140_again, doc_140);
    let after_unchanged = store.status().expect("status");
    assert_eq!(before.chunks, after_unchanged.chunks);
    assert_eq!(before.snapshots, after_unchanged.snapshots);

    // 修改文档内容后重新 ingest 同一源 URL。
    let path = fixture("tokio-1.40.0-graceful-shutdown.md");
    let mut updated = std::fs::read_to_string(&path).expect("read fixture");
    updated.push_str("\n## Updated Recovery Details\n\nRe-ingesting an updated document publishes a new snapshot.\n");
    let new_doc = IngestDocument::new(
        &DocumentParser,
        &store,
        &SystemClock,
        sag2agent_core::domain::chunking::ChunkingConfig::default(),
    )
    .execute(IngestRequest {
        library: LibraryId::parse(Ecosystem::parse(Ecosystem::CRATES_IO).unwrap(), "tokio")
            .unwrap(),
        version: ExactVersion::parse("1.40.0").unwrap(),
        source_url: format!("file://{}", path.to_string_lossy().replace('\\', "/")),
        format: DocumentFormat::Markdown,
        raw_content: updated,
        title_hint: None,
        fallback_title: "tokio-1.40.0-graceful-shutdown".to_owned(),
    })
    .expect("re-ingest must succeed");
    assert_ne!(new_doc.document_id, doc_140);
    assert_ne!(new_doc.snapshot_id, first_snapshot);
    let after_update = store.status().expect("status");
    assert!(after_update.chunks > after_unchanged.chunks);
    assert!(after_update.snapshots > after_unchanged.snapshots);

    // 旧快照仍然可读取（更新失败不破坏最后有效快照的设计前提）。
    let old_read = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: doc_140.clone(),
            section: None,
            snapshot_id: Some(first_snapshot.clone()),
        })
        .expect("old snapshot read must succeed");
    assert_eq!(old_read.status.as_str(), "success");
    assert_eq!(
        old_read.snapshot_id.as_deref(),
        Some(first_snapshot.as_str())
    );
}

#[test]
fn query_business_error_outcomes_and_limits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    ingest_fixture(
        &store,
        "tokio-1.40.0-graceful-shutdown.md",
        "tokio",
        "1.40.0",
    );

    let missing_library = query(
        &store,
        &QueryRequest {
            query: "shutdown".to_owned(),
            ecosystem: None,
            library: None,
            version: None,
            project_root: None,
        },
    );
    assert_eq!(missing_library.status.as_str(), "ambiguous");
    assert_eq!(missing_library.retrieval_mode.as_str(), "bm25");
    assert!(
        missing_library
            .message
            .as_deref()
            .unwrap()
            .contains("automatic project resolution"),
        "missing-library message must describe the unavailable or disabled resolution path"
    );

    let range_version = QueryDocs::new(
        &store,
        &Bm25Retriever::new(&store, Bm25Config::default()),
        &SystemClock,
        &UuidIdGenerator,
    )
    .execute(&QueryRequest {
        query: "shutdown".to_owned(),
        ecosystem: None,
        library: Some("tokio".to_owned()),
        version: Some("^1.40".to_owned()),
        project_root: None,
    });
    assert!(
        matches!(
            range_version,
            Err(sag2agent_core::error::QueryError::InvalidVersion(_))
        ),
        "version ranges must be rejected as invalid parameters, got {range_version:?}"
    );

    let unknown_version = query(
        &store,
        &QueryRequest {
            query: "shutdown".to_owned(),
            ecosystem: None,
            library: Some("tokio".to_owned()),
            version: Some("9.9.9".to_owned()),
            project_root: None,
        },
    );
    assert_eq!(unknown_version.status.as_str(), "no_evidence");
    assert_eq!(
        serde_json::to_value(unknown_version.version_match).unwrap(),
        "none"
    );

    let no_terms = query(
        &store,
        &QueryRequest {
            query: "the and of".to_owned(),
            ecosystem: None,
            library: Some("tokio".to_owned()),
            version: None,
            project_root: None,
        },
    );
    assert_eq!(no_terms.status.as_str(), "no_evidence");

    let not_found = ReadDoc::new(&store)
        .execute(&ReadDocRequest {
            document_id: "doc_unknown".to_owned(),
            section: None,
            snapshot_id: None,
        })
        .expect("read_doc business result");
    assert_eq!(not_found.status.as_str(), "no_evidence");

    assert_eq!(MAX_DOCUMENT_BYTES, 5 * 1024 * 1024);
}

// ---------------------------------------------------------------------------
// 真实 MCP stdio 协议契约测试（启动目标二进制并驱动 JSON-RPC 生命周期）
// ---------------------------------------------------------------------------

fn tool_result(response: &Value) -> Value {
    assert!(
        response.get("error").is_none(),
        "unexpected protocol error: {response}"
    );
    let result = &response["result"];
    assert_ne!(result["isError"], true, "tool returned error: {result}");
    result["structuredContent"].clone()
}

#[test]
fn mcp_stdio_contract_exposes_only_two_tools_and_returns_traceable_evidence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("open store");
    let doc_id = ingest_fixture(&store, "axum-0.8.0-graceful-shutdown.html", "axum", "0.8.0");
    drop(store);

    let mut server = McpProcess::start(dir.path());
    let init = server.initialize();
    assert_eq!(init["result"]["serverInfo"]["name"], "sag2agent");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("BM25")
    );

    let list = server.rpc(2, "tools/list", &json!({}));
    let tools = list["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["query_docs", "read_doc"]);
    let request_schema = validator_for(&tools[0]["inputSchema"]).expect("query input schema");
    assert!(request_schema.is_valid(&json!({"query": "shutdown", "library": "axum"})));
    assert!(!request_schema.is_valid(&json!({"library": "axum"})));
    let read_schema = validator_for(&tools[1]["inputSchema"]).expect("read input schema");
    assert!(read_schema.is_valid(&json!({"document_id": doc_id})));
    assert!(!read_schema.is_valid(&json!({})));

    let query_value = tool_result(&server.call_tool(
        3,
        "query_docs",
        &json!({
            "query": "with_graceful_shutdown shutdown_signal SIGTERM",
            "library": "axum",
            "version": "0.8.0"
        }),
    ));
    assert!(
        validator_for(&schema("query-response.schema.json"))
            .unwrap()
            .is_valid(&query_value)
    );
    let response: QueryResponse = serde_json::from_value(query_value.clone()).unwrap();
    assert_eq!(response.status.as_str(), "success");
    assert_eq!(response.retrieval_mode.as_str(), "bm25");
    assert_eq!(response.resolved_version.as_deref(), Some("0.8.0"));
    assert_eq!(response.evidence[0].document_id, doc_id);
    assert!(
        response.evidence[0]
            .source_url
            .ends_with("axum-0.8.0-graceful-shutdown.html")
    );

    let read_value = tool_result(&server.call_tool(
        4,
        "read_doc",
        &json!({
            "document_id": doc_id,
            "section": response.evidence[0].section,
            "snapshot_id": response.evidence[0].snapshot_id
        }),
    ));
    assert!(
        validator_for(&schema("read-doc-response.schema.json"))
            .unwrap()
            .is_valid(&read_value)
    );
    let read: ReadDocResponse = serde_json::from_value(read_value).unwrap();
    assert_eq!(read.status.as_str(), "success");
    assert!(
        read.content
            .as_deref()
            .unwrap()
            .starts_with(response.evidence[0].content.as_str())
    );

    // 参数校验错误成为 JSON-RPC invalid_params；业务性无证据是正常结果。
    let invalid = server.call_tool(5, "query_docs", &json!({"query": "   "}));
    assert_eq!(invalid["error"]["code"], -32602);
    let empty = tool_result(&server.call_tool(
        6,
        "query_docs",
        &json!({
            "query": "nonexistent_xyzzy_symbol",
            "library": "axum"
        }),
    ));
    assert_eq!(empty["status"], "no_evidence");
    assert_eq!(empty["retrieval_mode"], "bm25");
    let response: QueryResponse = serde_json::from_value(empty).expect("decode no_evidence");
    assert_eq!(response.evidence, []);
}
