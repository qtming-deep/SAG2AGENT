//! 检索请求/响应契约与检索领域枚举。
//!
//! 这些类型直接作为 MCP `query_docs` / `read_doc` 工具的结构化输出与输入模式，
//! 因此同时派生 `Serialize`、`Deserialize` 与 `JsonSchema`，由契约测试校验。
//! 面向调用方的字段说明（会进入 JSON Schema `description`）使用英文，
//! 与 MCP 工具描述保持一致；内部实现注释保持中文。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Retrieval mode that produced the evidence.
///
/// The mode reflects work that actually ran. BM25 is used directly when JEV is disabled
/// or as the explicit fallback when a SAG2/JEV request cannot complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetrievalMode {
    /// Basic BM25 retrieval, including disclosed fallback when SAG2/JEV is unavailable.
    Bm25,
    /// SAG2 multi-hop retrieval with evidence judged by the configured JEV provider.
    Sag2Jev,
}

impl RetrievalMode {
    /// 返回契约中使用的模式名称。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bm25 => "bm25",
            Self::Sag2Jev => "sag2_jev",
        }
    }
}

/// How the resolved version matches the requested version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VersionMatch {
    /// The requested exact version was found.
    Exact,
    /// The request omitted a version or asked for `latest`, and the latest indexed version was used.
    Latest,
    /// No version could be resolved (for example, no evidence was returned).
    #[serde(rename = "none")]
    NoVersion,
}

/// Freshness of the knowledge snapshot.
///
/// Automatic acquisition can verify a source within the revalidation interval or return
/// a stale snapshot after refresh failure. Manual local snapshots remain unverified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    /// The source was checked and matches the local snapshot.
    Verified,
    /// Source freshness was not verified during this query, for example for a manual local snapshot.
    Unverified,
    /// The source may have changed since the snapshot was captured.
    Stale,
}

/// Outcome status of a query or document read.
///
/// Business outcomes such as `no_evidence` and `ambiguous` are normal structured
/// results, not protocol errors. System-level failures use JSON-RPC errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QueryStatus {
    /// Evidence was returned.
    Success,
    /// Only partial evidence was returned, for example because a bounded SAG2 run stopped early.
    Partial,
    /// No sufficiently relevant evidence was found.
    NoEvidence,
    /// The request cannot be resolved without more information (for example a missing
    /// library or a library name present in multiple ecosystems).
    Ambiguous,
    /// Required knowledge or a remote service is currently unavailable.
    Unavailable,
    /// System error (protocol-level failures are reported as JSON-RPC errors instead).
    Error,
}

impl QueryStatus {
    /// 返回契约中使用的状态名称。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Partial => "partial",
            Self::NoEvidence => "no_evidence",
            Self::Ambiguous => "ambiguous",
            Self::Unavailable => "unavailable",
            Self::Error => "error",
        }
    }
}

/// Request parameters for the `query_docs` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueryRequest {
    /// Natural-language question or code symbol to search for.
    pub query: String,
    /// Technical library package name. Required for a direct library query; it may be
    /// omitted when `project_root` is supplied and automatic acquisition is enabled.
    #[serde(default)]
    pub library: Option<String>,
    /// Package ecosystem such as `crates.io`, `npm` or `pypi`. Optional; when omitted,
    /// a library name present in multiple ecosystems returns `status = "ambiguous"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ecosystem: Option<String>,
    /// Exact version such as `1.40.0`, or `latest`. Version ranges are rejected with
    /// JSON-RPC `-32602`. Defaults to `latest` when omitted.
    #[serde(default)]
    pub version: Option<String>,
    /// Optional root of an authorized Rust Cargo project. When automatic acquisition
    /// is enabled, `Cargo.toml` and `Cargo.lock` are resolved within this directory.
    #[serde(default)]
    pub project_root: Option<String>,
}

/// A single traceable piece of technical evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceItem {
    /// Evidence identifier for auditing and correlation.
    pub id: String,
    /// Source document identifier; pass it to `read_doc` to read the original content.
    pub document_id: String,
    /// Knowledge snapshot identifier the evidence belongs to.
    pub snapshot_id: String,
    /// Heading title of the section containing the evidence.
    pub title: String,
    /// Heading path of the section (for example `Guide > Install`).
    pub section: String,
    /// Original source URL of the document.
    pub source_url: String,
    /// Verbatim technical content of the evidence.
    pub content: String,
    /// Relevance score (higher is more relevant; the negated SQLite FTS5 BM25 score).
    pub score: f64,
}

/// 返回非负整数的标准 JSON Schema（不携带非标准的 `uint`/`uint64` format 注解，
/// 避免宿主 JSON Schema 校验器产生无意义告警）。
fn non_negative_integer_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut map = serde_json::Map::new();
    map.insert(
        "type".to_string(),
        serde_json::Value::String("integer".to_string()),
    );
    map.insert("minimum".to_string(), serde_json::Value::from(0));
    schemars::Schema::from(map)
}

/// Measured work for a JEV-enabled retrieval run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RetrievalMetrics {
    /// Number of scoring rounds actually completed.
    #[schemars(schema_with = "non_negative_integer_schema")]
    pub rounds: usize,
    /// Number of candidate judgments actually completed.
    #[schemars(schema_with = "non_negative_integer_schema")]
    pub judgments: usize,
    /// Number of remote decision requests actually sent.
    #[schemars(schema_with = "non_negative_integer_schema")]
    pub model_requests: usize,
    /// Model identifier reported by the decision service, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Input token count reported by the service, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "non_negative_integer_schema")]
    pub input_tokens: Option<u64>,
    /// Output token count reported by the service, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "non_negative_integer_schema")]
    pub output_tokens: Option<u64>,
}

/// Response of the `query_docs` tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QueryResponse {
    /// Outcome status of the query.
    pub status: QueryStatus,
    /// Identifier of this retrieval run.
    pub retrieval_id: String,
    /// Technical library package name that was queried.
    pub library: Option<String>,
    /// Exact knowledge version the evidence was retrieved from.
    pub resolved_version: Option<String>,
    /// How the resolved version matches the request.
    pub version_match: VersionMatch,
    /// Freshness of the knowledge snapshot.
    pub freshness: Freshness,
    /// Retrieval mode reported by the completed query; `sag2_jev` includes successful judging.
    pub retrieval_mode: RetrievalMode,
    /// Evidence ordered by descending relevance.
    pub evidence: Vec<EvidenceItem>,
    /// Actual SAG2/JEV work counts and remote model usage, when judging ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval_metrics: Option<RetrievalMetrics>,
    /// Optional explanation for the caller (for example why `no_evidence` was returned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Request parameters for the `read_doc` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadDocRequest {
    /// Document identifier from an evidence item's `document_id`.
    pub document_id: String,
    /// Optional section heading path or heading title; omit to read the whole document.
    #[serde(default)]
    pub section: Option<String>,
    /// Optional knowledge snapshot identifier; when provided, the document is only read
    /// from that snapshot.
    #[serde(default)]
    pub snapshot_id: Option<String>,
}

/// Response of the `read_doc` tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReadDocResponse {
    /// Outcome status of the read.
    pub status: QueryStatus,
    /// The requested document identifier.
    pub document_id: String,
    /// Knowledge snapshot the content was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    /// Technical library package name the document belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// Exact version the document belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Document title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Original source URL of the document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Heading path of the returned section (`None` when the whole document is returned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// Returned document or section content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Heading paths available in this document.
    #[serde(default)]
    pub sections: Vec<String>,
    /// Optional explanation for the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_mode_names_match_contract() {
        assert_eq!(QueryStatus::NoEvidence.as_str(), "no_evidence");
        assert_eq!(RetrievalMode::Bm25.as_str(), "bm25");
        let json = serde_json::to_value(VersionMatch::NoVersion).unwrap();
        assert_eq!(json, "none");
        let status = serde_json::to_value(QueryStatus::Ambiguous).unwrap();
        assert_eq!(status, "ambiguous");
    }
}
