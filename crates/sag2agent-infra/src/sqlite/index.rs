//! [`SearchIndex`] 的 SQLite `FTS5` 实现。
//!
//! 检索始终按快照过滤，只返回绑定到指定快照的文档分块；`bm25()` 返回值越小越相关，
//! 对外统一转换为越大越相关的得分。

use rusqlite::params;
use sag2agent_core::error::StoreError;
use sag2agent_core::ports::repository::{Bm25Weights, SearchHit, SearchIndex, SearchRequest};
use sag2agent_core::ports::retrieval::{AsyncSearchIndex, BoxFuture, CorpusTitle, TermStatistics};

use super::{SqliteStore, integrity, map_sqlite};

impl SearchIndex for SqliteStore {
    fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>, StoreError> {
        if request.limit == 0 {
            return Ok(Vec::new());
        }
        let (heading_weight, title_weight, body_weight) = validated_weights(request.weights)?;
        let limit =
            i64::try_from(request.limit).map_err(|_| integrity("search limit out of range"))?;
        // LIMIT 边界和最终输出都按稳定分块 ID 打破平局，避免插入顺序改变证据。
        let sql = format!(
            "WITH ranked AS (
                 SELECT c.rowid AS chunk_rowid,
                        bm25(chunks_fts, {heading_weight:.6}, {title_weight:.6}, {body_weight:.6}) AS rank_score
                 FROM chunks_fts
                 JOIN chunks c ON c.rowid = chunks_fts.rowid
                 JOIN snapshot_documents sd ON sd.document_id = c.document_id
                 WHERE chunks_fts MATCH ?1 AND sd.snapshot_id = ?2
                 ORDER BY rank_score ASC, c.id ASC
                 LIMIT ?3
             )
             SELECT c.id, c.document_id, c.heading_path, c.section_title, c.content,
                    d.source_url, ranked.rank_score
             FROM ranked
             JOIN chunks c ON c.rowid = ranked.chunk_rowid
             JOIN documents d ON d.id = c.document_id
             ORDER BY ranked.rank_score ASC, c.id ASC"
        );
        self.with_read_connection(|connection| {
            let mut statement = connection
                .prepare(&sql)
                .map_err(|error| map_sqlite(&error))?;
            let rows = statement
                .query_map(
                    params![&request.match_expression, &request.snapshot_id, limit],
                    |row| {
                        let rank_score: f64 = row.get(6)?;
                        Ok(SearchHit {
                            chunk_id: row.get(0)?,
                            document_id: row.get(1)?,
                            snapshot_id: request.snapshot_id.clone(),
                            heading_path: row.get(2)?,
                            section_title: row.get(3)?,
                            content: row.get(4)?,
                            source_url: row.get(5)?,
                            score: -rank_score,
                        })
                    },
                )
                .map_err(|error| map_sqlite(&error))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| map_sqlite(&error))
        })
    }
}

impl AsyncSearchIndex for SqliteStore {
    fn search(&self, request: SearchRequest) -> BoxFuture<'_, Result<Vec<SearchHit>, StoreError>> {
        let store = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || SearchIndex::search(&store, &request))
                .await
                .map_err(|error| StoreError::Sqlite(format!("search worker failed: {error}")))?
        })
    }

    fn term_statistics(
        &self,
        snapshot_id: String,
        terms: Vec<String>,
    ) -> BoxFuture<'_, Result<Vec<TermStatistics>, StoreError>> {
        let store = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                store.with_read_connection(|connection| {
                    let document_count: i64 = connection
                        .query_row(
                            "SELECT COUNT(*) FROM snapshot_documents sd
                         JOIN chunks c ON c.document_id = sd.document_id
                         WHERE sd.snapshot_id = ?1",
                            params![&snapshot_id],
                            |row| row.get(0),
                        )
                        .map_err(|error| map_sqlite(&error))?;
                    let mut statement = connection
                        .prepare(
                            "SELECT COUNT(DISTINCT c.rowid)
                         FROM chunks_body_fts
                         JOIN chunks c ON c.rowid = chunks_body_fts.rowid
                         JOIN snapshot_documents sd ON sd.document_id = c.document_id
                         WHERE chunks_body_fts MATCH ?1 AND sd.snapshot_id = ?2",
                        )
                        .map_err(|error| map_sqlite(&error))?;
                    terms
                        .into_iter()
                        .map(|term| {
                            let escaped = term.replace('"', "\"\"");
                            let expression = format!("\"{escaped}\"");
                            let document_frequency: i64 = statement
                                .query_row(params![expression, &snapshot_id], |row| row.get(0))
                                .map_err(|error| map_sqlite(&error))?;
                            Ok(TermStatistics {
                                term,
                                document_frequency: usize::try_from(document_frequency).map_err(
                                    |_| integrity("term document frequency out of range"),
                                )?,
                                document_count: usize::try_from(document_count)
                                    .map_err(|_| integrity("document count out of range"))?,
                            })
                        })
                        .collect()
                })
            })
            .await
            .map_err(|error| {
                StoreError::Sqlite(format!("term statistics worker failed: {error}"))
            })?
        })
    }

    fn corpus_titles(
        &self,
        snapshot_id: String,
    ) -> BoxFuture<'_, Result<Vec<CorpusTitle>, StoreError>> {
        let store = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                store.with_read_connection(|connection| {
                    let document_count: i64 = connection
                        .query_row(
                            "SELECT COUNT(*) FROM snapshot_documents sd
                         JOIN chunks c ON c.document_id = sd.document_id
                         WHERE sd.snapshot_id = ?1",
                            params![&snapshot_id],
                            |row| row.get(0),
                        )
                        .map_err(|error| map_sqlite(&error))?;
                    let mut statement = connection
                        .prepare(
                            "SELECT ct.title_text, COUNT(DISTINCT c.rowid)
                         FROM corpus_titles_fts ct
                         JOIN chunks c ON c.rowid = ct.chunk_rowid
                         JOIN snapshot_documents sd ON sd.document_id = c.document_id
                         WHERE sd.snapshot_id = ?1
                         GROUP BY ct.title_text",
                        )
                        .map_err(|error| map_sqlite(&error))?;
                    let rows = statement
                        .query_map(params![&snapshot_id], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                        })
                        .map_err(|error| map_sqlite(&error))?;
                    rows.map(|row| {
                        let (title, frequency) = row.map_err(|error| map_sqlite(&error))?;
                        Ok(CorpusTitle {
                            title,
                            document_frequency: usize::try_from(frequency).map_err(|_| {
                                integrity("corpus title document frequency out of range")
                            })?,
                            document_count: usize::try_from(document_count)
                                .map_err(|_| integrity("document count out of range"))?,
                        })
                    })
                    .collect()
                })
            })
            .await
            .map_err(|error| StoreError::Sqlite(format!("corpus title worker failed: {error}")))?
        })
    }
}

fn validated_weights(weights: Bm25Weights) -> Result<(f64, f64, f64), StoreError> {
    let values = [
        weights.heading_path,
        weights.section_title,
        weights.search_text,
    ];
    if values
        .iter()
        .any(|value| !value.is_finite() || *value < 0.0)
    {
        return Err(StoreError::Integrity(
            "BM25 weights must be finite and non-negative".to_string(),
        ));
    }
    Ok((values[0], values[1], values[2]))
}
