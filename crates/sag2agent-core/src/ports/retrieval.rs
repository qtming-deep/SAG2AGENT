//! 候选证据检索端口。

use std::future::Future;
use std::pin::Pin;

use crate::domain::retrieval::RetrievalMode;
use crate::error::{DecisionError, RetrievalError, StoreError};
use crate::ports::repository::{SearchHit, SearchRequest};

/// Future 对象别名，让核心端口可以表达异步 I/O 而不绑定 Tokio。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 候选证据检索端口：在单个知识快照内按查询返回候选块。
pub trait CandidateRetriever: Send + Sync {
    /// 在指定快照内检索候选块，按相关性从高到低返回。
    ///
    /// # Errors
    ///
    /// 查询中没有可检索词项时返回 [`RetrievalError::InvalidQuery`]；
    /// 索引访问失败时返回 [`RetrievalError::Index`]。
    fn retrieve(
        &self,
        snapshot_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, RetrievalError>;
}

/// 单个词项在当前知识快照中的正文统计。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermStatistics {
    /// 规范化词项。
    pub term: String,
    /// 至少出现一次该词项的不同证据块数。
    pub document_frequency: usize,
    /// 当前快照中的证据块总数。
    pub document_count: usize,
}

/// 异步词法索引端口，供多跳检索使用。
pub trait AsyncSearchIndex: Send + Sync {
    /// 执行一个受快照约束的 FTS 搜索。
    fn search(&self, request: SearchRequest) -> BoxFuture<'_, Result<Vec<SearchHit>, StoreError>>;

    /// 返回一组词项在指定快照正文中的文档频率。
    fn term_statistics(
        &self,
        snapshot_id: String,
        terms: Vec<String>,
    ) -> BoxFuture<'_, Result<Vec<TermStatistics>, StoreError>>;

    /// 返回指定快照中可用于 SAG2 名称别名修复的语料标题。
    fn corpus_titles(
        &self,
        snapshot_id: String,
    ) -> BoxFuture<'_, Result<Vec<CorpusTitle>, StoreError>>;
}

/// 语料中一个标题的词形，用于论文 Appendix D 的名称别名修复。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusTitle {
    /// 标题文本（例如 `TaskTracker` 或 `Graceful shutdown`）。
    pub title: String,
    /// 该标题在快照正文中出现的不同证据块数。
    pub document_frequency: usize,
    /// 当前快照中的证据块总数。
    pub document_count: usize,
}

/// 决策模型上下文中的支持证据。
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionContextPassage {
    /// 证据块 ID。
    pub id: String,
    /// 来源 URL，用于限制远程 JEV 只处理公开技术文档。
    pub source_url: String,
    /// 标题路径。
    pub heading_path: String,
    /// 原始证据内容。
    pub content: String,
    /// 前一轮的暂定分数（仅最终重评分上下文使用）。
    pub prior_score: Option<f64>,
}

/// 单个待判断候选。
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionCandidate {
    /// 证据块 ID。
    pub id: String,
    /// 来源 URL，用于限制远程 JEV 只处理公开技术文档。
    pub source_url: String,
    /// 标题路径。
    pub heading_path: String,
    /// 候选原始内容。
    pub content: String,
}

/// 一批共享问题与上下文的证据判断请求。
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionRequest {
    /// 用户原始问题。
    pub question: String,
    /// 同一批候选共享的已检索上下文。
    pub context: Vec<DecisionContextPassage>,
    /// 独立打分的候选证据块。
    pub candidates: Vec<DecisionCandidate>,
}

/// 一个候选的相关概率分值。
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionScore {
    /// 被评分候选的证据块 ID。
    pub candidate_id: String,
    /// 证据链支持概率，范围为 0 到 1。
    pub probability: f64,
}

/// 一批决策模型评分及用量。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionUsage {
    /// 服务端实际返回的模型标识。
    pub model: String,
    /// 请求数。
    pub requests: usize,
    /// 服务端报告的输入 Token 数（未提供时为 `None`）。
    pub input_tokens: Option<u64>,
    /// 服务端报告的输出 Token 数（未提供时为 `None`）。
    pub output_tokens: Option<u64>,
    /// 因单题或请求预算限制而未发送给服务端的候选数；这些候选不计入 judgments。
    pub skipped_candidates: usize,
}

/// 决策模型端口：只返回候选分数，不生成或修改证据内容。
pub trait EvidenceJudge: Send + Sync {
    /// 对候选进行共享上下文下的概率判断。
    fn judge(
        &self,
        request: DecisionRequest,
    ) -> BoxFuture<'_, Result<(Vec<DecisionScore>, DecisionUsage), DecisionError>>;
}

/// 一次检索的实际执行结果。
#[derive(Debug, Clone, PartialEq)]
pub struct RetrievalExecution {
    /// 检索到的原始证据块。
    pub hits: Vec<SearchHit>,
    /// 实际执行的检索模式。
    pub mode: RetrievalMode,
    /// 所请求的检索流程是否完整完成。
    pub complete: bool,
    /// 实际完成的评分轮数。
    pub rounds: usize,
    /// 实际完成的候选判断数。
    pub judgments: usize,
    /// 实际发出的决策模型请求数。
    pub model_requests: usize,
    /// 降级或不完整结果说明。
    pub message: Option<String>,
    /// 实际模型调用统计；纯 BM25 时为 `None`。
    pub usage: Option<DecisionUsage>,
}

impl RetrievalExecution {
    /// 构造完整 BM25 执行结果。
    #[must_use]
    pub fn bm25(hits: Vec<SearchHit>) -> Self {
        Self {
            hits,
            mode: RetrievalMode::Bm25,
            complete: true,
            rounds: 0,
            judgments: 0,
            model_requests: 0,
            message: None,
            usage: None,
        }
    }
}
