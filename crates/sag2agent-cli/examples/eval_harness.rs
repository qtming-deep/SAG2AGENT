//! 检索质量评测 harness（内部示例程序，不是 MCP 工具，也不是 CLI 子命令）。
//!
//! 读取 `tests/eval/build_corpus.py` 生成的语料清单与 `questions_*.json` 题集，
//! 在独立 SQLite 知识库中为每个库/版本建立快照，再按指定模式运行检索并输出逐题证据与
//! 汇总指标（Recall/Precision/MRR/NDCG、延迟、JEV 调用与 Token 用量）。
//!
//! 支持的模式：
//! - `bm25`：产品当前 BM25 路径（含受控中英术语表）；
//! - `bm25_plain`：消融对照，仅关闭受控术语表扩展，其余词项规则相同；
//! - `bm25_jev`：BM25 取前 `rerank_candidates` 个候选后由 JEV 重排；
//! - `sag2_jev`：完整 SAG2 多跳检索 + JEV。

// 评测统计需要把样本计数转换为 f64 或从百分位秩取下标；样本量远小于 2^52，转换在本程序范围内精确。
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use sag2agent_core::application::query::evidence_sufficient;
use sag2agent_core::domain::chunking::{ChunkingConfig, chunk_document};
use sag2agent_core::domain::document::{DocumentFormat, RawDocument};
use sag2agent_core::domain::library::{Ecosystem, ExactVersion, LibraryId};
use sag2agent_core::domain::text::plain_query_terms;
use sag2agent_core::ports::parser::DocumentProcessor;
use sag2agent_core::ports::repository::{
    BatchIngestCommand, Bm25Weights, KnowledgeRepository, PreparedDocument, SearchHit, SearchIndex,
    SearchRequest,
};
use sag2agent_core::ports::retrieval::{
    CandidateRetriever, DecisionCandidate, DecisionRequest, EvidenceJudge,
};
use sag2agent_infra::jev::SystemOneNoulJudge;
use sag2agent_infra::parser::DocumentParser;
use sag2agent_infra::sqlite::SqliteStore;
use sag2agent_retrieval::bm25::{Bm25Config, Bm25Retriever};
use sag2agent_retrieval::sag2::{Sag2Config, Sag2Retriever};
use serde::Deserialize;
use serde_json::{Map, Value, json};

type EvalResult<T> = Result<T, Box<dyn Error>>;

/// 评测命令行参数。
#[derive(Debug, Parser)]
#[command(name = "eval-harness", about = "SAG2Agent 检索质量评测 harness")]
struct Args {
    /// 语料清单路径（由 `build_corpus.py` 生成）。
    #[arg(long, default_value = "target/eval-corpus/manifest.json")]
    manifest: PathBuf,
    /// 题集 JSON 文件，可重复指定。
    #[arg(long = "questions", required = true)]
    questions: Vec<PathBuf>,
    /// 评测结果 JSON 输出路径。
    #[arg(long)]
    output: PathBuf,
    /// 评测模式，逗号分隔：`bm25`、`bm25_plain`、`bm25_jev`、`sag2_jev`。
    #[arg(long, default_value = "bm25")]
    modes: String,
    /// 只评测指定划分：dev、test 或 all。
    #[arg(long, default_value = "all")]
    split: String,
    /// 只评测指定题号（逗号分隔）。
    #[arg(long)]
    ids: Option<String>,
    /// 最多评测的题数，0 表示不限。
    #[arg(long, default_value_t = 0)]
    limit: usize,
    /// 最终返回的证据条数。
    #[arg(long, default_value_t = 10)]
    top_k: usize,
    /// `bm25_jev` 的候选深度；0 表示使用 SAG2 的 `candidate_limit`。
    #[arg(long, default_value_t = 0)]
    rerank_candidates: usize,
    /// 覆盖 SAG2 `candidate_limit`。
    #[arg(long)]
    candidate_limit: Option<usize>,
    /// 覆盖 SAG2 `seed_limit`。
    #[arg(long)]
    seed_limit: Option<usize>,
    /// 覆盖 SAG2 `term_limit`。
    #[arg(long)]
    term_limit: Option<usize>,
    /// 覆盖 SAG2 `protected_limit`。
    #[arg(long)]
    protected_limit: Option<usize>,
    /// 覆盖 SAG2 `expansion_rounds`。
    #[arg(long)]
    expansion_rounds: Option<usize>,
    /// 覆盖 SAG2 `per_term_limit`。
    #[arg(long)]
    per_term_limit: Option<usize>,
    /// 覆盖 SAG2 `final_incoming_limit`。
    #[arg(long)]
    final_incoming_limit: Option<usize>,
    /// 覆盖 SAG2 `judgment_budget`。
    #[arg(long)]
    judgment_budget: Option<usize>,
    /// 覆盖 SAG2 `model_batch_size`。
    #[arg(long)]
    model_batch_size: Option<usize>,
    /// SQLite 数据库文件路径。
    #[arg(long, default_value = "target/eval-corpus/eval.db")]
    db: PathBuf,
    /// 复用已有数据库（跳过语料摄取）。
    #[arg(long)]
    reuse_db: bool,
}

/// 语料清单。
#[derive(Debug, Deserialize)]
struct Manifest {
    libraries: Vec<ManifestLibrary>,
}

/// 语料清单中的一个库/版本。
#[derive(Debug, Deserialize)]
struct ManifestLibrary {
    ecosystem: String,
    library: String,
    version: String,
    source_url: String,
    #[serde(default)]
    fidelity: Option<String>,
    documents: Vec<ManifestDocument>,
}

/// 语料清单中的一份文档。
#[derive(Debug, Deserialize)]
struct ManifestDocument {
    source_url: String,
    format: String,
    path: String,
}

/// 题集文件。
#[derive(Debug, Deserialize)]
struct QuestionFile {
    questions: Vec<Question>,
}

/// 一道评测题。
#[derive(Debug, Clone, Deserialize)]
struct Question {
    id: String,
    ecosystem: String,
    library: String,
    version: String,
    language: String,
    category: String,
    answerable: bool,
    #[serde(rename = "question")]
    prompt: String,
    #[serde(default)]
    gold_docs: Vec<GoldDoc>,
    split: String,
}

/// 一条标准答案证据。
#[derive(Debug, Clone, Deserialize)]
struct GoldDoc {
    source_url: String,
    section_heading: String,
    must_contain: String,
}

/// 单个 gold 文档在已索引语料中的覆盖情况。
#[derive(Debug, Clone)]
struct GoldCoverage {
    question_id: String,
    source_url: String,
    section_heading: String,
    doc_present: bool,
    in_document: bool,
    in_chunks: bool,
}

/// 一次检索的元数据。
#[derive(Debug, Clone, Default)]
struct ExecutionMeta {
    mode: String,
    complete: bool,
    rounds: usize,
    judgments: usize,
    model_requests: usize,
    message: Option<String>,
    usage_model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

/// 单题运行结果。
#[derive(Debug, Clone)]
struct QuestionRun {
    question: Question,
    snapshot_id: String,
    hits: Vec<SearchHit>,
    latency_ms: f64,
    execution: ExecutionMeta,
    error: Option<String>,
}

/// 单题相关性指标。
#[derive(Debug, Clone, Default)]
struct HitMetrics {
    relevant_flags: Vec<bool>,
    recall_at_5: Option<f64>,
    recall_at_10: Option<f64>,
    precision_at_5: Option<f64>,
    mrr: Option<f64>,
    ndcg_at_5: Option<f64>,
    ndcg_at_10: Option<f64>,
    returned_evidence: bool,
    version_match: bool,
    traceability: bool,
}

#[tokio::main]
async fn main() -> EvalResult<()> {
    let args = Args::parse();
    let modes = parse_modes(&args.modes)?;
    let manifest_path = &args.manifest;
    let manifest = read_json::<Manifest>(manifest_path)?;
    let manifest_dir = manifest_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let all_questions = load_questions(&args.questions)?;
    let selected = select_questions(&all_questions, &args)?;
    let sag2_config = build_sag2_config(&args);
    let rerank_candidates = if args.rerank_candidates > 0 {
        args.rerank_candidates
    } else {
        sag2_config.candidate_limit
    };

    let (store, corpus, coverage) =
        prepare_store(&args, &manifest, &manifest_dir, &all_questions).await?;
    let judge = if modes
        .iter()
        .any(|mode| matches!(mode.as_str(), "bm25_jev" | "sag2_jev"))
    {
        Some(load_judge().await?)
    } else {
        None
    };

    let mut modes_output = Map::new();
    for mode in &modes {
        let runs = run_mode(
            mode,
            &args,
            &store,
            judge.as_ref(),
            &selected,
            &corpus.snapshots,
            sag2_config,
            rerank_candidates,
        )
        .await?;
        let summary = summarize_mode(mode, &runs, &args, rerank_candidates, sag2_config);
        print_summary(mode, &summary);
        modes_output.insert(
            mode.clone(),
            json!({
                "summary": summary,
                "questions": runs.iter().map(question_run_json).collect::<Vec<_>>(),
            }),
        );
    }

    let output = json!({
        "generated_at": now_rfc3339(),
        "config": {
            "manifest": args.manifest.display().to_string(),
            "question_files": args.questions.iter().map(|path| path.display().to_string()).collect::<Vec<_>>(),
            "split": args.split,
            "ids": args.ids,
            "limit": args.limit,
            "top_k": args.top_k,
            "rerank_candidates": rerank_candidates,
            "sag2": {
                "candidate_limit": sag2_config.candidate_limit,
                "seed_limit": sag2_config.seed_limit,
                "term_limit": sag2_config.term_limit,
                "protected_limit": sag2_config.protected_limit,
                "expansion_rounds": sag2_config.expansion_rounds,
                "per_term_limit": sag2_config.per_term_limit,
                "final_incoming_limit": sag2_config.final_incoming_limit,
                "judgment_budget": sag2_config.judgment_budget,
                "model_batch_size": sag2_config.model_batch_size,
            },
            "jev_usage_pricing": "输入 Token 按 jevmodel.org 3M 包 $3.90 折算（$1.30 / 1M input tokens），输出 Token 免费",
        },
        "corpus": corpus.summary,
        "gold_coverage": coverage_summary(&coverage),
        "gold_coverage_details": coverage.iter().map(|item| json!({
            "question_id": item.question_id,
            "source_url": item.source_url,
            "section_heading": item.section_heading,
            "doc_present": item.doc_present,
            "in_document": item.in_document,
            "in_chunks": item.in_chunks,
        })).collect::<Vec<_>>(),
        "modes": Value::Object(modes_output),
    });
    if let Some(parent) = args
        .output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&args.output, serde_json::to_string_pretty(&output)?)?;
    println!("wrote {}", args.output.display());
    Ok(())
}

/// 已摄取语料的结果。
struct CorpusState {
    summary: Value,
    snapshots: BTreeMap<(String, String, String), String>,
}

/// 摄取语料并计算 gold 覆盖情况。
async fn prepare_store(
    args: &Args,
    manifest: &Manifest,
    manifest_dir: &Path,
    all_questions: &[Question],
) -> EvalResult<(SqliteStore, CorpusState, Vec<GoldCoverage>)> {
    if !args.reuse_db {
        for suffix in ["", "-wal", "-shm"] {
            let path = PathBuf::from(format!("{}{suffix}", args.db.display()));
            if path.exists() {
                fs::remove_file(&path)?;
            }
        }
    }
    let store = SqliteStore::open(&args.db)?;
    let mut snapshots = BTreeMap::new();
    let mut libraries_summary = Vec::new();
    let mut coverage = Vec::new();
    let mut total_documents = 0_usize;
    let mut total_chunks = 0_usize;

    for library in &manifest.libraries {
        let ecosystem = Ecosystem::parse(&library.ecosystem)?;
        let library_id = LibraryId::parse(ecosystem.clone(), &library.library)?;
        let version = ExactVersion::parse(&library.version)?;
        let key = (
            ecosystem.as_str().to_string(),
            library_id.name.clone(),
            library.version.clone(),
        );

        if args.reuse_db
            && let Some(snapshot_id) =
                lookup_snapshot(&store, &ecosystem, &library_id, &library.version)?
        {
            snapshots.insert(key, snapshot_id);
            continue;
        }

        let prepared = load_prepared_documents(library, manifest_dir)?;
        let parse_failures = prepared.failed;
        let documents = prepared.documents;
        let document_count = documents.len();
        let library_coverage = compute_coverage(
            all_questions,
            ecosystem.as_str(),
            &library_id.name,
            &library.version,
            &documents,
        );
        coverage.extend(library_coverage);

        let started = Instant::now();
        let command = BatchIngestCommand {
            library: library_id.clone(),
            version,
            source_url: library.source_url.clone(),
            documents,
            etag: None,
            last_modified: None,
            checked_at: now_rfc3339(),
            ingested_at: now_rfc3339(),
        };
        let ingest_store = store.clone();
        let record = tokio::task::spawn_blocking(move || ingest_store.ingest_batch(&command))
            .await
            .map_err(|error| format!("ingest task failed: {error}"))??;
        let ingest_ms = elapsed_ms(started);
        total_documents += record.document_count;
        total_chunks += record.chunk_count;
        snapshots.insert(key, record.snapshot_id.clone());
        libraries_summary.push(json!({
            "ecosystem": ecosystem.as_str(),
            "library": library_id.name,
            "version": library.version,
            "source_url": library.source_url,
            "fidelity": library.fidelity,
            "manifest_documents": library.documents.len(),
            "parsed_documents": document_count,
            "parse_failures": parse_failures,
            "snapshot_id": record.snapshot_id,
            "snapshot_documents": record.document_count,
            "snapshot_chunks": record.chunk_count,
            "ingest_ms": ingest_ms,
        }));
    }

    let summary = json!({
        "libraries": libraries_summary,
        "total_snapshot_documents": total_documents,
        "total_snapshot_chunks": total_chunks,
    });
    Ok((store, CorpusState { summary, snapshots }, coverage))
}

/// 解析一份语料库的全部文档。
struct PreparedBatch {
    documents: Vec<PreparedDocument>,
    failed: usize,
}

/// 解析并分块一份库/版本下的全部文档；单份文档解析失败时跳过并计数。
fn load_prepared_documents(
    library: &ManifestLibrary,
    manifest_dir: &Path,
) -> EvalResult<PreparedBatch> {
    let parser = DocumentParser;
    let chunking = ChunkingConfig::default();
    let mut documents = Vec::new();
    let mut failed = 0_usize;
    for document in &library.documents {
        let path = manifest_dir.join(&document.path);
        let bytes = fs::read(&path)?;
        let content = String::from_utf8_lossy(&bytes).into_owned();
        let format = match document.format.as_str() {
            "html" => DocumentFormat::Html,
            _ => DocumentFormat::Markdown,
        };
        let raw = RawDocument {
            source_url: document.source_url.clone(),
            format,
            content,
            title_hint: None,
            fallback_title: fallback_title(&document.source_url, &document.path),
        };
        let Ok(parsed) = parser.process(&raw) else {
            failed += 1;
            continue;
        };
        let chunks = chunk_document(&parsed, &chunking);
        if chunks.is_empty() {
            failed += 1;
            continue;
        }
        documents.push(PreparedDocument {
            source_url: raw.source_url,
            format: raw.format,
            raw_content: raw.content,
            title: parsed.title,
            normalized_content: parsed.normalized_content,
            chunks,
            processing_fingerprint: chunking.fingerprint(),
        });
    }
    Ok(PreparedBatch { documents, failed })
}

/// 计算所有 gold 文档在已解析语料中的覆盖情况。
fn compute_coverage(
    questions: &[Question],
    ecosystem: &str,
    library: &str,
    version: &str,
    documents: &[PreparedDocument],
) -> Vec<GoldCoverage> {
    let mut coverage = Vec::new();
    for question in questions {
        if question.ecosystem != ecosystem
            || !question.library.eq_ignore_ascii_case(library)
            || question.version != version
        {
            continue;
        }
        for gold in &question.gold_docs {
            let snippet = normalize_markdown(&gold.must_contain);
            let matching: Vec<&PreparedDocument> = documents
                .iter()
                .filter(|document| urls_match(&document.source_url, &gold.source_url))
                .collect();
            let doc_present = !matching.is_empty();
            let in_document = matching.iter().any(|document| {
                normalize_markdown(&document.normalized_content).contains(&snippet)
            });
            let in_chunks = matching.iter().any(|document| {
                document
                    .chunks
                    .iter()
                    .any(|chunk| normalize_markdown(&chunk.content).contains(&snippet))
            });
            coverage.push(GoldCoverage {
                question_id: question.id.clone(),
                source_url: gold.source_url.clone(),
                section_heading: gold.section_heading.clone(),
                doc_present,
                in_document,
                in_chunks,
            });
        }
    }
    coverage
}

/// 汇总 gold 覆盖统计。
fn coverage_summary(coverage: &[GoldCoverage]) -> Value {
    let total = coverage.len();
    let doc_present = coverage.iter().filter(|item| item.doc_present).count();
    let in_document = coverage.iter().filter(|item| item.in_document).count();
    let in_chunks = coverage.iter().filter(|item| item.in_chunks).count();
    json!({
        "gold_total": total,
        "doc_present": doc_present,
        "in_document": in_document,
        "in_chunks": in_chunks,
        "chunk_coverage_rate": rate(in_chunks, total),
        "missing": coverage.iter().filter(|item| !item.in_chunks).map(|item| json!({
            "question_id": item.question_id,
            "source_url": item.source_url,
            "section_heading": item.section_heading,
            "doc_present": item.doc_present,
            "in_document": item.in_document,
        })).collect::<Vec<_>>(),
    })
}

/// 按快照查询本地已存在的版本快照 ID。
fn lookup_snapshot(
    store: &SqliteStore,
    ecosystem: &Ecosystem,
    library: &LibraryId,
    version: &str,
) -> EvalResult<Option<String>> {
    let lookup = store.list_versions(Some(ecosystem.as_str()), &library.name)?;
    if let sag2agent_core::ports::repository::LibraryLookup::Found { versions, .. } = lookup {
        return Ok(versions
            .into_iter()
            .find(|entry| entry.version == version)
            .map(|entry| entry.snapshot_id));
    }
    Ok(None)
}

/// 运行一种评测模式。
#[allow(clippy::too_many_arguments)]
async fn run_mode(
    mode: &str,
    args: &Args,
    store: &SqliteStore,
    judge: Option<&SystemOneNoulJudge>,
    questions: &[Question],
    snapshots: &BTreeMap<(String, String, String), String>,
    sag2_config: Sag2Config,
    rerank_candidates: usize,
) -> EvalResult<Vec<QuestionRun>> {
    let mut runs = Vec::with_capacity(questions.len());
    for question in questions {
        let key = (
            canonical_ecosystem(&question.ecosystem),
            question.library.to_lowercase(),
            question.version.clone(),
        );
        let snapshot_id = snapshots
            .get(&key)
            .ok_or_else(|| format!("no snapshot for {key:?}"))?
            .clone();
        let run = match mode {
            "bm25" => run_bm25(store, question, &snapshot_id, args.top_k),
            "bm25_plain" => run_bm25_plain(store, question, &snapshot_id, args.top_k),
            "bm25_jev" => {
                let judge = judge.ok_or("bm25_jev requires a configured JEV judge")?;
                run_bm25_jev(
                    store,
                    judge,
                    question,
                    &snapshot_id,
                    rerank_candidates,
                    args.top_k,
                )
                .await
            }
            "sag2_jev" => {
                let judge = judge.ok_or("sag2_jev requires a configured JEV judge")?;
                let mut run = run_sag2(
                    store,
                    judge,
                    question,
                    &snapshot_id,
                    sag2_config,
                    args.top_k,
                )
                .await;
                // 与产品 `QueryDocs::finish_resolved` 同源：经过真实 JEV 判断的
                // 结果不再用 BM25 词面覆盖否决模型评分排序。
                if run.execution.judgments == 0 {
                    run.hits = apply_focus_gate(&question.prompt, run.hits);
                }
                run
            }
            other => return Err(format!("unknown mode: {other}").into()),
        };
        runs.push(run);
    }
    Ok(runs)
}

/// 运行产品 BM25 路径；若问题显式点名的 API/选项未出现在证据中则返回空证据。
fn run_bm25(
    store: &SqliteStore,
    question: &Question,
    snapshot_id: &str,
    top_k: usize,
) -> QuestionRun {
    let started = Instant::now();
    let retriever = Bm25Retriever::new(store, Bm25Config::default());
    let result = retriever.retrieve(snapshot_id, &question.prompt, top_k);
    let latency_ms = elapsed_ms(started);
    match result {
        Ok(hits) => QuestionRun {
            question: question.clone(),
            snapshot_id: snapshot_id.to_string(),
            hits: apply_focus_gate(&question.prompt, hits),
            latency_ms,
            execution: ExecutionMeta {
                mode: "bm25".to_string(),
                complete: true,
                ..ExecutionMeta::default()
            },
            error: None,
        },
        Err(error) => failed_run(question, snapshot_id, "bm25", latency_ms, error.to_string()),
    }
}

fn apply_focus_gate(query: &str, hits: Vec<SearchHit>) -> Vec<SearchHit> {
    if evidence_sufficient(query, &hits) {
        hits
    } else {
        Vec::new()
    }
}

/// 运行关闭受控术语表的 BM25 消融路径。
fn run_bm25_plain(
    store: &SqliteStore,
    question: &Question,
    snapshot_id: &str,
    top_k: usize,
) -> QuestionRun {
    let started = Instant::now();
    let terms = plain_query_terms(&question.prompt, 16);
    let result = if terms.is_empty() {
        Err("no searchable terms".to_string())
    } else {
        let expression = terms
            .iter()
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        store
            .search(&SearchRequest {
                snapshot_id: snapshot_id.to_string(),
                match_expression: expression,
                weights: Bm25Weights::default(),
                limit: top_k,
            })
            .map_err(|error| error.to_string())
    };
    let latency_ms = elapsed_ms(started);
    match result {
        Ok(hits) => QuestionRun {
            question: question.clone(),
            snapshot_id: snapshot_id.to_string(),
            hits,
            latency_ms,
            execution: ExecutionMeta {
                mode: "bm25_plain".to_string(),
                complete: true,
                ..ExecutionMeta::default()
            },
            error: None,
        },
        Err(error) => failed_run(question, snapshot_id, "bm25_plain", latency_ms, error),
    }
}

/// 运行 BM25 + JEV 重排基线。
async fn run_bm25_jev(
    store: &SqliteStore,
    judge: &SystemOneNoulJudge,
    question: &Question,
    snapshot_id: &str,
    candidates: usize,
    top_k: usize,
) -> QuestionRun {
    let started = Instant::now();
    let retriever = Bm25Retriever::new(store, Bm25Config::default());
    let hits = match retriever.retrieve(snapshot_id, &question.prompt, candidates) {
        Ok(hits) => apply_focus_gate(&question.prompt, hits),
        Err(error) => {
            return failed_run(
                question,
                snapshot_id,
                "bm25_jev",
                elapsed_ms(started),
                error.to_string(),
            );
        }
    };
    if hits.is_empty() {
        return QuestionRun {
            question: question.clone(),
            snapshot_id: snapshot_id.to_string(),
            hits,
            latency_ms: elapsed_ms(started),
            execution: ExecutionMeta {
                mode: "bm25_jev".to_string(),
                complete: true,
                ..ExecutionMeta::default()
            },
            error: None,
        };
    }
    let request = DecisionRequest {
        question: question.prompt.clone(),
        context: Vec::new(),
        candidates: hits
            .iter()
            .map(|hit| DecisionCandidate {
                id: hit.chunk_id.clone(),
                source_url: hit.source_url.clone(),
                heading_path: hit.heading_path.clone(),
                content: hit.content.clone(),
            })
            .collect(),
    };
    match judge.judge(request).await {
        Ok((scores, usage)) => {
            let latency_ms = elapsed_ms(started);
            let score_by_id: BTreeMap<&str, f64> = scores
                .iter()
                .map(|score| (score.candidate_id.as_str(), score.probability))
                .collect();
            let mut ranked: Vec<(usize, f64)> = hits
                .iter()
                .enumerate()
                .map(|(index, hit)| {
                    let jev_score = score_by_id
                        .get(hit.chunk_id.as_str())
                        .copied()
                        .unwrap_or(0.0);
                    (index, jev_score)
                })
                .collect();
            ranked.sort_by(|left, right| {
                right
                    .1
                    .total_cmp(&left.1)
                    .then_with(|| left.0.cmp(&right.0))
            });
            let reordered = ranked
                .into_iter()
                .take(top_k)
                .map(|(index, _)| hits[index].clone())
                .collect();
            QuestionRun {
                question: question.clone(),
                snapshot_id: snapshot_id.to_string(),
                hits: reordered,
                latency_ms,
                execution: ExecutionMeta {
                    mode: "bm25_jev".to_string(),
                    complete: true,
                    rounds: 1,
                    judgments: hits.len(),
                    model_requests: usage.requests,
                    message: None,
                    usage_model: Some(usage.model),
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                },
                error: None,
            }
        }
        Err(error) => failed_run(
            question,
            snapshot_id,
            "bm25_jev",
            elapsed_ms(started),
            error.to_string(),
        ),
    }
}

/// 运行完整 SAG2 + JEV 检索。
async fn run_sag2(
    store: &SqliteStore,
    judge: &SystemOneNoulJudge,
    question: &Question,
    snapshot_id: &str,
    config: Sag2Config,
    top_k: usize,
) -> QuestionRun {
    let started = Instant::now();
    let retriever = Sag2Retriever::new(store, judge, config);
    match retriever.retrieve(snapshot_id, &question.prompt).await {
        Ok(execution) => {
            let latency_ms = elapsed_ms(started);
            let mut hits = execution.hits;
            hits.truncate(top_k);
            QuestionRun {
                question: question.clone(),
                snapshot_id: snapshot_id.to_string(),
                hits,
                latency_ms,
                execution: ExecutionMeta {
                    mode: format!("{:?}", execution.mode),
                    complete: execution.complete,
                    rounds: execution.rounds,
                    judgments: execution.judgments,
                    model_requests: execution.model_requests,
                    message: execution.message,
                    usage_model: execution.usage.as_ref().map(|usage| usage.model.clone()),
                    input_tokens: execution
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.input_tokens),
                    output_tokens: execution
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.output_tokens),
                },
                error: None,
            }
        }
        Err(error) => failed_run(
            question,
            snapshot_id,
            "sag2_jev",
            elapsed_ms(started),
            error.to_string(),
        ),
    }
}

/// 构造失败的运行结果。
fn failed_run(
    question: &Question,
    snapshot_id: &str,
    mode: &str,
    latency_ms: f64,
    error: String,
) -> QuestionRun {
    QuestionRun {
        question: question.clone(),
        snapshot_id: snapshot_id.to_string(),
        hits: Vec::new(),
        latency_ms,
        execution: ExecutionMeta {
            mode: mode.to_string(),
            complete: false,
            ..ExecutionMeta::default()
        },
        error: Some(error),
    }
}

/// 判定一次运行中每条证据的相关性。
fn judge_hits(run: &QuestionRun, top_k: usize) -> HitMetrics {
    let hits = &run.hits[..run.hits.len().min(top_k)];
    let gold_docs = &run.question.gold_docs;
    let mut relevant_flags = Vec::with_capacity(hits.len());
    for hit in hits {
        let mut relevant = false;
        for gold in gold_docs {
            if hit_matches_gold(hit, gold) {
                relevant = true;
            }
        }
        relevant_flags.push(relevant);
    }
    let version_match = hits.iter().all(|hit| hit.snapshot_id == run.snapshot_id);
    let traceability = hits
        .iter()
        .all(|hit| !hit.chunk_id.is_empty() && !hit.source_url.is_empty());
    let returned_evidence = !hits.is_empty();
    if gold_docs.is_empty() {
        return HitMetrics {
            relevant_flags,
            returned_evidence,
            version_match,
            traceability,
            ..HitMetrics::default()
        };
    }
    let gold_count = gold_docs.len();
    let recall_at = |depth: usize| {
        let matched = hits
            .iter()
            .take(depth)
            .enumerate()
            .filter(|(_, hit)| gold_docs.iter().any(|gold| hit_matches_gold(hit, gold)))
            .flat_map(|(index, _)| {
                gold_docs
                    .iter()
                    .enumerate()
                    .filter(|(_, gold)| hit_matches_gold(&hits[index], gold))
                    .map(|(gold_index, _)| gold_index)
                    .collect::<Vec<_>>()
            })
            .collect::<BTreeSet<_>>();
        rate(matched.len(), gold_count)
    };
    // 固定分母 5，与任务定义的 Precision@5 一致；不足 5 条证据时未返回的位置按不相关计。
    let precision_at_5 = rate(
        relevant_flags.iter().take(5).filter(|flag| **flag).count(),
        5,
    );
    let mrr = relevant_flags
        .iter()
        .position(|flag| *flag)
        .map_or(0.0, |index| 1.0 / (index as f64 + 1.0));
    HitMetrics {
        recall_at_5: recall_at(5),
        recall_at_10: recall_at(10),
        precision_at_5,
        mrr: Some(mrr),
        ndcg_at_5: Some(ndcg(&relevant_flags, 5, gold_count)),
        ndcg_at_10: Some(ndcg(&relevant_flags, 10, gold_count)),
        relevant_flags,
        returned_evidence,
        version_match,
        traceability,
    }
}

/// 计算二值相关性下的 NDCG@k。
fn ndcg(relevant_flags: &[bool], depth: usize, gold_count: usize) -> f64 {
    let dcg: f64 = relevant_flags
        .iter()
        .take(depth)
        .enumerate()
        .filter(|(_, flag)| **flag)
        .map(|(index, _)| 1.0 / ((index as f64 + 2.0).log2()))
        .sum();
    let ideal_hits = gold_count.min(depth);
    let idcg: f64 = (0..ideal_hits)
        .map(|index| 1.0 / ((index as f64 + 2.0).log2()))
        .sum();
    if idcg == 0.0 { 0.0 } else { dcg / idcg }
}

/// 判定证据是否匹配一条 gold 文档：URL 相同且内容包含校验片段。
fn hit_matches_gold(hit: &SearchHit, gold: &GoldDoc) -> bool {
    urls_match(&hit.source_url, &gold.source_url)
        && normalize_markdown(&hit.content).contains(&normalize_markdown(&gold.must_contain))
}

/// 比较两个 URL（忽略末尾斜杠）。
fn urls_match(left: &str, right: &str) -> bool {
    left.trim_end_matches('/') == right.trim_end_matches('/')
}

/// 归一化 Markdown 文本以便比较：去行内标记与转义、链接目标、折叠空白。
///
/// 链接 `[text](url)` 只保留可见文本 `text`，因为文档正文经 HTML→Markdown 转换后，
/// 原文中跨 `<a>` 的句子会带上链接语法，直接比较会误判为未命中。
/// 只有 `]` 后紧跟 `(` 或 `[` 的方括号才按链接处理；代码里的数组/切片语法
/// （如 `"path": [ "confirm" ]`）必须原样保留，否则会把 gold 片段改坏。
fn normalize_markdown(text: &str) -> String {
    let without_links = strip_markdown_links(text);
    let mut stripped = String::with_capacity(without_links.len());
    let mut chars = without_links.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(next) = chars.next() {
                    stripped.push(next);
                }
            }
            '`' | '*' => {}
            _ => stripped.push(ch),
        }
    }
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 去掉 Markdown 链接/图片语法，只保留可见标签文本（递归处理标签内的嵌套链接）。
fn strip_markdown_links(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::with_capacity(text.len());
    let mut index = 0_usize;
    while index < chars.len() {
        if chars[index] == '!'
            && chars.get(index + 1) == Some(&'[')
            && let Some((label_end, end)) = parse_markdown_link_bounds(&chars, index + 1)
        {
            let label: String = chars[index + 2..label_end].iter().collect();
            output.push_str(&strip_markdown_links(&label));
            index = end;
            continue;
        }
        if chars[index] == '['
            && let Some((label_end, end)) = parse_markdown_link_bounds(&chars, index)
        {
            let label: String = chars[index + 1..label_end].iter().collect();
            output.push_str(&strip_markdown_links(&label));
            index = end;
            continue;
        }
        output.push(chars[index]);
        index += 1;
    }
    output
}

/// 若 `start` 处的 `[` 开始一个链接，返回（标签结束下标，链接结束下标）。
fn parse_markdown_link_bounds(chars: &[char], start: usize) -> Option<(usize, usize)> {
    let label_end = matching_delimiter(chars, start, '[', ']')?;
    match chars.get(label_end + 1) {
        Some('(') => {
            let end = matching_delimiter(chars, label_end + 1, '(', ')')?;
            Some((label_end, end + 1))
        }
        Some('[') => {
            let end = matching_delimiter(chars, label_end + 1, '[', ']')?;
            Some((label_end, end + 1))
        }
        _ => None,
    }
}

/// 从开括号出发找到匹配闭括号的下标（支持嵌套）。
fn matching_delimiter(chars: &[char], start: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0_usize;
    for (offset, character) in chars[start..].iter().enumerate() {
        if *character == open {
            depth += 1;
        } else if *character == close {
            depth -= 1;
            if depth == 0 {
                return Some(start + offset);
            }
        }
    }
    None
}

/// 构造单题汇总 JSON（供 `summarize_mode` 输出逐题明细）。
fn question_summary_json(run: &QuestionRun, metrics: &HitMetrics) -> Value {
    json!({
        "id": run.question.id,
        "language": run.question.language,
        "category": run.question.category,
        "answerable": run.question.answerable,
        "latency_ms": run.latency_ms,
        "mode": run.execution.mode,
        "complete": run.execution.complete,
        "rounds": run.execution.rounds,
        "judgments": run.execution.judgments,
        "model_requests": run.execution.model_requests,
        "input_tokens": run.execution.input_tokens,
        "output_tokens": run.execution.output_tokens,
        "message": run.execution.message,
        "error": run.error,
        "hits": run.hits.iter().enumerate().map(|(index, hit)| json!({
            "rank": index + 1,
            "chunk_id": hit.chunk_id,
            "source_url": hit.source_url,
            "heading_path": hit.heading_path,
            "score": hit.score,
            "relevant": metrics.relevant_flags.get(index).copied().unwrap_or(false),
        })).collect::<Vec<_>>(),
    })
}

/// 一种模式在全部题目上的聚合中间结果。
#[derive(Default)]
struct ModeStats {
    answerable: Vec<HitMetrics>,
    unanswerable: Vec<HitMetrics>,
    latencies: Vec<f64>,
    per_question: Vec<Value>,
    errors: usize,
    fallback: usize,
    total_requests: usize,
    total_judgments: usize,
    total_input_tokens: u64,
    total_output_tokens: u64,
    rounds_sum: usize,
    version_ok: usize,
    traceability_ok: usize,
}

/// 逐题收集聚合所需的指标与计数。
fn collect_mode_stats(mode: &str, runs: &[QuestionRun], top_k: usize) -> ModeStats {
    let mut stats = ModeStats::default();
    for run in runs {
        let metrics = judge_hits(run, top_k);
        stats.latencies.push(run.latency_ms);
        if run.error.is_some() {
            stats.errors += 1;
        }
        if !run.execution.complete
            || !run
                .execution
                .mode
                .to_lowercase()
                .contains(&mode_expected(mode))
        {
            stats.fallback += 1;
        }
        stats.total_requests += run.execution.model_requests;
        stats.total_judgments += run.execution.judgments;
        stats.total_input_tokens += run.execution.input_tokens.unwrap_or(0);
        stats.total_output_tokens += run.execution.output_tokens.unwrap_or(0);
        stats.rounds_sum += run.execution.rounds;
        if metrics.version_match {
            stats.version_ok += 1;
        }
        if metrics.traceability {
            stats.traceability_ok += 1;
        }
        if run.question.gold_docs.is_empty() {
            stats.unanswerable.push(metrics.clone());
        } else {
            stats.answerable.push(metrics.clone());
        }
        stats
            .per_question
            .push(question_summary_json(run, &metrics));
    }
    stats.latencies.sort_by(f64::total_cmp);
    stats
}

/// 汇总一种模式的指标。
fn summarize_mode(
    mode: &str,
    runs: &[QuestionRun],
    args: &Args,
    rerank_candidates: usize,
    sag2_config: Sag2Config,
) -> Value {
    let stats = collect_mode_stats(mode, runs, args.top_k);
    let answerable = &stats.answerable;
    let unanswerable = &stats.unanswerable;
    let answerable_count = answerable.len();
    let unanswerable_count = unanswerable.len();
    let false_recall = unanswerable
        .iter()
        .filter(|metrics| metrics.returned_evidence)
        .count();
    let presence_correct = answerable
        .iter()
        .filter(|metrics| metrics.returned_evidence)
        .count()
        + unanswerable
            .iter()
            .filter(|metrics| !metrics.returned_evidence)
            .count();
    let estimated_cost_usd = (stats.total_input_tokens as f64) * 3.90 / 3_000_000.0;

    json!({
        "mode": mode,
        "questions": runs.len(),
        "answerable_questions": answerable_count,
        "unanswerable_questions": unanswerable_count,
        "errors": stats.errors,
        "fallback_or_incomplete": stats.fallback,
        "fallback_rate": rate(stats.fallback, runs.len()),
        "recall_at_5": mean_option(answerable, |metrics| metrics.recall_at_5),
        "recall_at_10": mean_option(answerable, |metrics| metrics.recall_at_10),
        "precision_at_5": mean_option(answerable, |metrics| metrics.precision_at_5),
        "mrr": mean_option(answerable, |metrics| metrics.mrr),
        "ndcg_at_5": mean_option(answerable, |metrics| metrics.ndcg_at_5),
        "ndcg_at_10": mean_option(answerable, |metrics| metrics.ndcg_at_10),
        "false_recall_rate": rate(false_recall, unanswerable_count),
        "evidence_presence_accuracy": rate(presence_correct, runs.len()),
        "version_match_rate": rate(stats.version_ok, runs.len()),
        "traceability_rate": rate(stats.traceability_ok, runs.len()),
        "latency_ms": {
            "mean": mean(&stats.latencies),
            "p50": percentile(&stats.latencies, 50.0),
            "p95": percentile(&stats.latencies, 95.0),
            "p99": percentile(&stats.latencies, 99.0),
            "max": stats.latencies.last().copied().unwrap_or(0.0),
        },
        "jev": {
            "model_requests": stats.total_requests,
            "judgments": stats.total_judgments,
            "input_tokens": stats.total_input_tokens,
            "output_tokens": stats.total_output_tokens,
            "mean_rounds": rate(stats.rounds_sum, runs.len()),
            "estimated_cost_usd": estimated_cost_usd,
        },
        "by_language": breakdown(runs, |run| run.question.language.clone()),
        "by_ecosystem": breakdown(runs, |run| canonical_ecosystem(&run.question.ecosystem)),
        "by_category": breakdown(runs, |run| run.question.category.clone()),
        "per_question": stats.per_question,
        "config": {
            "top_k": args.top_k,
            "rerank_candidates": rerank_candidates,
            "candidate_limit": sag2_config.candidate_limit,
            "seed_limit": sag2_config.seed_limit,
            "term_limit": sag2_config.term_limit,
            "protected_limit": sag2_config.protected_limit,
            "expansion_rounds": sag2_config.expansion_rounds,
            "per_term_limit": sag2_config.per_term_limit,
            "final_incoming_limit": sag2_config.final_incoming_limit,
            "judgment_budget": sag2_config.judgment_budget,
            "model_batch_size": sag2_config.model_batch_size,
        },
    })
}

/// 模式名称在 `RetrievalExecution.mode` 中对应的子串。
fn mode_expected(mode: &str) -> String {
    match mode {
        "sag2_jev" => "sag2".to_string(),
        _ => "bm25".to_string(),
    }
}

/// 按维度分组汇总指标。
fn breakdown(runs: &[QuestionRun], key: impl Fn(&QuestionRun) -> String) -> Value {
    let mut groups: BTreeMap<String, Vec<&QuestionRun>> = BTreeMap::new();
    for run in runs {
        groups.entry(key(run)).or_default().push(run);
    }
    let mut result = Map::new();
    for (group, members) in groups {
        let answerable: Vec<&QuestionRun> = members
            .iter()
            .copied()
            .filter(|run| !run.question.gold_docs.is_empty())
            .collect();
        let metrics: Vec<HitMetrics> = answerable.iter().map(|run| judge_hits(run, 10)).collect();
        result.insert(
            group,
            json!({
                "questions": members.len(),
                "answerable_questions": answerable.len(),
                "recall_at_5": mean_option(&metrics, |item| item.recall_at_5),
                "recall_at_10": mean_option(&metrics, |item| item.recall_at_10),
                "mrr": mean_option(&metrics, |item| item.mrr),
                "ndcg_at_10": mean_option(&metrics, |item| item.ndcg_at_10),
            }),
        );
    }
    Value::Object(result)
}

/// 对 `Option<f64>` 指标求均值；没有样本时返回 `None` 而不是 0。
fn mean_option<T>(items: &[T], value: impl Fn(&T) -> Option<f64>) -> Option<f64> {
    let values: Vec<f64> = items.iter().filter_map(value).collect();
    if values.is_empty() {
        None
    } else {
        Some(values.iter().sum::<f64>() / values.len() as f64)
    }
}

/// 计算平均值。
fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

/// 计算最近秩百分位。
fn percentile(sorted: &[f64], percent: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((percent / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

/// 计算比率；分母为 0 时返回 `None`。
fn rate(numerator: usize, denominator: usize) -> Option<f64> {
    if denominator == 0 {
        None
    } else {
        Some(numerator as f64 / denominator as f64)
    }
}

/// 输出单题 JSON。
fn question_run_json(run: &QuestionRun) -> Value {
    json!({
        "id": run.question.id,
        "snapshot_id": run.snapshot_id,
        "latency_ms": run.latency_ms,
        "execution": {
            "mode": run.execution.mode,
            "complete": run.execution.complete,
            "rounds": run.execution.rounds,
            "judgments": run.execution.judgments,
            "model_requests": run.execution.model_requests,
            "message": run.execution.message,
            "usage_model": run.execution.usage_model,
            "input_tokens": run.execution.input_tokens,
            "output_tokens": run.execution.output_tokens,
        },
        "error": run.error,
        "hits": run.hits.iter().map(|hit| json!({
            "chunk_id": hit.chunk_id,
            "source_url": hit.source_url,
            "heading_path": hit.heading_path,
            "score": hit.score,
        })).collect::<Vec<_>>(),
    })
}

/// 向标准输出打印简明摘要。
fn print_summary(mode: &str, summary: &Value) {
    println!("== mode: {mode}");
    println!(
        "questions={} answerable={} unanswerable={} errors={}",
        summary["questions"],
        summary["answerable_questions"],
        summary["unanswerable_questions"],
        summary["errors"]
    );
    println!(
        "recall@5={:?} recall@10={:?} precision@5={:?} mrr={:?} ndcg@5={:?} ndcg@10={:?}",
        summary["recall_at_5"],
        summary["recall_at_10"],
        summary["precision_at_5"],
        summary["mrr"],
        summary["ndcg_at_5"],
        summary["ndcg_at_10"]
    );
    println!(
        "false_recall_rate={:?} evidence_presence_accuracy={:?} version_match_rate={:?} traceability_rate={:?}",
        summary["false_recall_rate"],
        summary["evidence_presence_accuracy"],
        summary["version_match_rate"],
        summary["traceability_rate"]
    );
    println!("latency_ms={}", summary["latency_ms"]);
    println!("jev={}", summary["jev"]);
    println!("by_language={}", summary["by_language"]);
}

/// 解析评测模式列表。
fn parse_modes(raw: &str) -> EvalResult<Vec<String>> {
    let modes: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
        .map(str::to_string)
        .collect();
    if modes.is_empty() {
        return Err("at least one mode is required".into());
    }
    for mode in &modes {
        if !matches!(
            mode.as_str(),
            "bm25" | "bm25_plain" | "bm25_jev" | "sag2_jev"
        ) {
            return Err(format!("unknown mode: {mode}").into());
        }
    }
    Ok(modes)
}

/// 读取题集文件。
fn load_questions(paths: &[PathBuf]) -> EvalResult<Vec<Question>> {
    let mut questions = Vec::new();
    for path in paths {
        let file: QuestionFile = read_json(path)?;
        questions.extend(file.questions);
    }
    Ok(questions)
}

/// 按 split / ids / limit 过滤题目。
fn select_questions(questions: &[Question], args: &Args) -> EvalResult<Vec<Question>> {
    let ids: Option<BTreeSet<String>> = args.ids.as_ref().map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect()
    });
    let mut selected: Vec<Question> = questions
        .iter()
        .filter(|question| match args.split.as_str() {
            "all" => true,
            split => question.split == split,
        })
        .filter(|question| ids.as_ref().is_none_or(|ids| ids.contains(&question.id)))
        .cloned()
        .collect();
    if args.limit > 0 {
        selected.truncate(args.limit);
    }
    if selected.is_empty() {
        return Err("no questions selected".into());
    }
    Ok(selected)
}

/// 读取 JSON 文件并反序列化。
fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> EvalResult<T> {
    let content = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&content)?)
}

/// 规范化生态名称（与 `Ecosystem::parse` 的别名一致）。
fn canonical_ecosystem(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cargo" | "crates" | "crates.io" => "crates.io".to_string(),
        "python" | "pip" | "pypi" => "pypi".to_string(),
        "js" | "javascript" | "node" | "npm" => "npm".to_string(),
        other => other.to_string(),
    }
}

/// 从环境变量构造 JEV 判断器；未启用或配置无效时报错。
async fn load_judge() -> EvalResult<SystemOneNoulJudge> {
    match SystemOneNoulJudge::from_env().await? {
        Some(judge) => Ok(judge),
        None => {
            Err("JEV is not enabled: set SAG2AGENT_JEV_LOCAL_ENDPOINT or enable remote JEV".into())
        }
    }
}

/// 从命令行覆盖项构造 SAG2 配置。
fn build_sag2_config(args: &Args) -> Sag2Config {
    let mut config = Sag2Config::from_env();
    if let Some(value) = args.candidate_limit {
        config.candidate_limit = value;
    }
    if let Some(value) = args.seed_limit {
        config.seed_limit = value;
    }
    if let Some(value) = args.term_limit {
        config.term_limit = value;
    }
    if let Some(value) = args.protected_limit {
        config.protected_limit = value;
    }
    if let Some(value) = args.expansion_rounds {
        config.expansion_rounds = value;
    }
    if let Some(value) = args.per_term_limit {
        config.per_term_limit = value;
    }
    if let Some(value) = args.final_incoming_limit {
        config.final_incoming_limit = value;
    }
    if let Some(value) = args.judgment_budget {
        config.judgment_budget = value;
    }
    if let Some(value) = args.model_batch_size {
        config.model_batch_size = value;
    }
    config
}

/// 生成文档兜底标题。
fn fallback_title(source_url: &str, path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            source_url
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
        })
        .unwrap_or("document")
        .to_string()
}

/// 计算耗时（毫秒）。
fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// 当前 UTC 时间的 RFC 3339 表示。
fn now_rfc3339() -> String {
    let _ = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs());
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use sag2agent_core::domain::text::query_terms;

    use super::*;

    #[test]
    fn plain_query_terms_matches_product_terms_for_english_questions() {
        for query in [
            "In tokio 1.40.0, what is the signature of `tokio::time::sleep`?",
            "How does CancellationToken cancel a task?",
            "What is the maximum duration for a sleep?",
        ] {
            assert_eq!(plain_query_terms(query, 16), query_terms(query, 16));
        }
    }

    #[test]
    fn markdown_normalization_ignores_inline_markers_and_whitespace() {
        assert_eq!(
            normalize_markdown("Call `shutdown`   with\n**timeout**"),
            "Call shutdown with timeout"
        );
        assert!(
            normalize_markdown("pub fn sleep(duration: Duration) -> Sleep").contains(
                &normalize_markdown("pub fn sleep(duration: Duration) -> Sleep")
            )
        );
    }

    #[test]
    fn markdown_normalization_keeps_code_brackets_and_unwraps_linked_code() {
        // 代码里的数组语法不能被当成链接目标删掉。
        assert_eq!(
            normalize_markdown("\"path\": [ \"confirm\" ],"),
            "\"path\": [ \"confirm\" ],"
        );
        // HTML→Markdown 后行内代码位于链接标签内，反引号与链接目标都要剥掉。
        assert_eq!(
            normalize_markdown("using [`createRoot()`](https://x) is not supported"),
            "using createRoot() is not supported"
        );
        assert_eq!(
            normalize_markdown("Used when a [`Serialize`](https://x) implementation"),
            "Used when a Serialize implementation"
        );
        assert_eq!(normalize_markdown("![Logo](logo.png) text"), "Logo text");
    }

    #[test]
    fn percentile_uses_nearest_rank() {
        let values = [1.0, 2.0, 3.0, 4.0, 100.0];
        assert_eq!(percentile(&values, 50.0), 3.0);
        assert_eq!(percentile(&values, 95.0), 100.0);
        assert_eq!(percentile(&[], 50.0), 0.0);
    }
}
