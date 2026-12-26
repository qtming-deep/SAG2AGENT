//! 基础 `BM25` 检索：把查询转换为 `FTS5` 匹配表达式，并通过 [`SearchIndex`] 端口检索。
//!
//! 本模块不执行 JEV 判断与多跳扩展，因此结果只能标记为 `bm25` 检索模式。

use sag2agent_core::domain::text::{MAX_QUERY_TERMS, query_terms};
use sag2agent_core::error::RetrievalError;
use sag2agent_core::ports::repository::{Bm25Weights, SearchHit, SearchIndex, SearchRequest};
use sag2agent_core::ports::retrieval::CandidateRetriever;

/// `BM25` 检索配置。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bm25Config {
    /// 字段权重（标题路径、章节标题、正文检索文本）。
    pub weights: Bm25Weights,
    /// 查询中最多保留的词项数。
    pub max_query_terms: usize,
}

impl Default for Bm25Config {
    fn default() -> Self {
        Self {
            weights: Bm25Weights::default(),
            max_query_terms: MAX_QUERY_TERMS,
        }
    }
}

/// 基础 `BM25` 检索器。
pub struct Bm25Retriever<'a> {
    index: &'a dyn SearchIndex,
    config: Bm25Config,
}

impl<'a> Bm25Retriever<'a> {
    /// 创建检索器。
    #[must_use]
    pub fn new(index: &'a dyn SearchIndex, config: Bm25Config) -> Self {
        Self { index, config }
    }

    /// 将查询转换为 `FTS5` 匹配表达式（形如 `"term1" OR "term2"`）。
    ///
    /// 词项全部用双引号包裹，避免被解释为 `FTS5` 查询语法；没有任何可检索词项时返回 `None`。
    #[must_use]
    pub fn build_match_expression(&self, query: &str) -> Option<String> {
        let terms = query_terms(query, self.config.max_query_terms);
        if terms.is_empty() {
            return None;
        }
        let expression = terms
            .iter()
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        Some(expression)
    }
}

impl CandidateRetriever for Bm25Retriever<'_> {
    fn retrieve(
        &self,
        snapshot_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, RetrievalError> {
        let match_expression = self
            .build_match_expression(query)
            .ok_or(RetrievalError::InvalidQuery)?;
        let request = SearchRequest {
            snapshot_id: snapshot_id.to_string(),
            match_expression,
            weights: self.config.weights,
            limit,
        };
        self.index
            .search(&request)
            .map_err(|error| RetrievalError::Index(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use sag2agent_core::error::StoreError;
    use sag2agent_core::ports::repository::SearchRequest;

    use super::*;

    #[derive(Default)]
    struct FakeIndex {
        requests: Mutex<Vec<SearchRequest>>,
        fail: bool,
    }

    impl SearchIndex for FakeIndex {
        fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>, StoreError> {
            self.requests.lock().unwrap().push(request.clone());
            if self.fail {
                return Err(StoreError::Sqlite("index unavailable".to_string()));
            }
            Ok(Vec::new())
        }
    }

    #[test]
    fn builds_or_expression_from_meaningful_terms() {
        let index = FakeIndex::default();
        let retriever = Bm25Retriever::new(&index, Bm25Config::default());
        assert_eq!(
            retriever.build_match_expression("How to cancel a CancellationToken?"),
            Some(
                "\"cancel\" OR \"cancellationtoken\" OR \"cancellation\" OR \"token\"".to_string()
            )
        );
        assert_eq!(retriever.build_match_expression("the and of"), None);
    }

    #[test]
    fn forwards_snapshot_weights_and_limit_to_index() {
        let index = FakeIndex::default();
        let config = Bm25Config {
            weights: Bm25Weights {
                heading_path: 1.5,
                section_title: 2.5,
                search_text: 1.0,
            },
            max_query_terms: 4,
        };
        let retriever = Bm25Retriever::new(&index, config);
        let hits = retriever
            .retrieve("snap_1", "graceful shutdown", 5)
            .unwrap();
        assert!(hits.is_empty(), "fake index should return no hits");
        let requests = index.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.snapshot_id, "snap_1");
        assert_eq!(request.match_expression, "\"graceful\" OR \"shutdown\"");
        assert_eq!(request.weights, config.weights);
        assert_eq!(request.limit, 5);
    }

    #[test]
    fn rejects_query_without_searchable_terms() {
        let index = FakeIndex::default();
        let retriever = Bm25Retriever::new(&index, Bm25Config::default());
        assert_eq!(
            retriever.retrieve("snap_1", "the of", 5),
            Err(RetrievalError::InvalidQuery)
        );
        assert!(index.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn maps_index_failure_to_retrieval_error() {
        let index = FakeIndex {
            requests: Mutex::new(Vec::new()),
            fail: true,
        };
        let retriever = Bm25Retriever::new(&index, Bm25Config::default());
        let error = retriever.retrieve("snap_1", "shutdown", 5).unwrap_err();
        assert!(matches!(error, RetrievalError::Index(_)));
    }
}
