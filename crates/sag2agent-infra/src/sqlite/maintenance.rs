//! 知识库维护：索引目标枚举、运行诊断与带保护条件的缓存清理。
//!
//! 清理操作遵循领域不变量：当前有效快照（`library_versions.current_snapshot_id`）与
//! 被检索证据引用的快照永远不会被删除，避免破坏最后有效快照及证据可追溯性。

use std::path::Path;

use chrono::Utc;
use rusqlite::{Connection, TransactionBehavior, params};
use sag2agent_core::error::StoreError;
use serde::Serialize;

use super::{SqliteStore, integrity, map_sqlite};

/// 已索引的库版本及其当前快照状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexedTarget {
    /// 所属生态（例如 `crates.io`、`npm`、`pypi`）。
    pub ecosystem: String,
    /// 技术库名称。
    pub library: String,
    /// 精确版本号。
    pub version: String,
    /// 当前有效快照 ID；尚未发布快照时为 `None`。
    pub snapshot_id: Option<String>,
    /// 当前快照状态（`ready`、`building` 或 `failed`）。
    pub snapshot_status: Option<String>,
    /// 当前快照包含的文档数量。
    pub document_count: i64,
}

/// 缓存清理范围选项。
#[allow(clippy::struct_excessive_bools)] // 清理范围选项是一组独立开关，直接映射 CLI 参数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanOptions {
    /// 清理非当前且未被证据引用的 `ready` 历史快照。
    pub superseded_snapshots: bool,
    /// 清理非当前的 `failed`/`building` 残留快照。
    pub failed_snapshots: bool,
    /// 清理未被任何快照引用的孤儿文档及其块与全文索引。
    pub orphan_documents: bool,
    /// 清理已过期的同步租约。
    pub expired_leases: bool,
    /// 清理完成后执行 `VACUUM` 回收磁盘空间。
    pub vacuum: bool,
}

impl CleanOptions {
    /// 是否启用了任意一项清理范围。
    #[must_use]
    pub const fn any_scope(&self) -> bool {
        self.superseded_snapshots
            || self.failed_snapshots
            || self.orphan_documents
            || self.expired_leases
    }

    /// 返回启用全部安全清理范围的选项（不包含 `VACUUM`）。
    #[must_use]
    pub const fn all_safe() -> Self {
        Self {
            superseded_snapshots: true,
            failed_snapshots: true,
            orphan_documents: true,
            expired_leases: true,
            vacuum: false,
        }
    }
}

/// 缓存清理结果或预览。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CleanReport {
    /// 是否为预览（未执行任何写入）。
    pub dry_run: bool,
    /// 将被/已被清理的 `failed`/`building` 残留快照数量。
    pub failed_snapshots: usize,
    /// 将被/已被清理的历史 `ready` 快照数量。
    pub superseded_snapshots: usize,
    /// 将被/已被清理的孤儿文档数量。
    pub orphan_documents: usize,
    /// 将被/已被清理的孤儿块数量。
    pub orphan_chunks: usize,
    /// 将被/已被清理的孤立文档内容数量。
    pub orphan_document_contents: usize,
    /// 将被/已被清理的过期同步租约数量。
    pub expired_leases: usize,
    /// 被保护而跳过的快照数量（当前快照与证据引用快照）。
    pub protected_snapshots: usize,
    /// 是否实际执行了 `VACUUM`。
    pub vacuumed: bool,
    /// 操作前数据库文件（含 WAL）字节数。
    pub database_bytes_before: u64,
    /// 操作后数据库文件（含 WAL）字节数。
    pub database_bytes_after: u64,
}

/// 知识库运行诊断数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoreDiagnostics {
    /// `PRAGMA integrity_check` 结果；`ok` 表示通过。
    pub integrity: String,
    /// `PRAGMA foreign_key_check` 报告的违规行数。
    pub foreign_key_violations: usize,
    /// 已应用的最高模式迁移版本。
    pub schema_version: usize,
    /// 技术库数量。
    pub libraries: usize,
    /// 库版本数量。
    pub versions: usize,
    /// 快照数量。
    pub snapshots: usize,
    /// 文档数量。
    pub documents: usize,
    /// 块数量。
    pub chunks: usize,
    /// 检索运行数量。
    pub retrieval_runs: usize,
    /// 证据引用数量。
    pub evidence: usize,
    /// `chunks_fts` 行数。
    pub chunks_fts: usize,
    /// `chunks_body_fts` 行数。
    pub chunks_body_fts: usize,
    /// `corpus_titles_fts` 行数。
    pub corpus_titles_fts: usize,
    /// 缺少全文索引行的块数量。
    pub chunks_missing_fts: usize,
    /// 指向不存在块的全文索引行数量。
    pub fts_rows_without_chunks: usize,
    /// 当前快照缺失或状态不是 `ready` 的库版本数量。
    pub versions_without_ready_snapshot: usize,
    /// 非当前的 `failed`/`building` 残留快照数量。
    pub non_current_incomplete_snapshots: usize,
    /// 非当前且未被证据引用的历史 `ready` 快照数量。
    pub superseded_snapshots: usize,
    /// 未被任何快照引用的孤儿文档数量。
    pub orphan_documents: usize,
    /// 已过期的同步租约数量。
    pub expired_leases: usize,
}

impl SqliteStore {
    /// 枚举所有已登记的库版本及其当前快照状态。
    ///
    /// # Errors
    ///
    /// 数据库读取失败时返回 [`StoreError`]。
    pub fn indexed_targets(&self) -> Result<Vec<IndexedTarget>, StoreError> {
        let connection = self.connect()?;
        let mut statement = connection
            .prepare(
                "SELECT l.ecosystem, l.name, lv.version, lv.current_snapshot_id, s.status,
                        COALESCE(s.document_count, 0)
                 FROM library_versions lv
                 JOIN libraries l ON l.id = lv.library_id
                 LEFT JOIN snapshots s ON s.id = lv.current_snapshot_id
                 ORDER BY l.ecosystem ASC, l.name ASC, lv.version ASC",
            )
            .map_err(|error| map_sqlite(&error))?;
        let rows = statement
            .query_map([], |row| {
                Ok(IndexedTarget {
                    ecosystem: row.get(0)?,
                    library: row.get(1)?,
                    version: row.get(2)?,
                    snapshot_id: row.get(3)?,
                    snapshot_status: row.get(4)?,
                    document_count: row.get(5)?,
                })
            })
            .map_err(|error| map_sqlite(&error))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| map_sqlite(&error))
    }

    /// 收集知识库一致性、全文索引与快照健康状况。
    ///
    /// # Errors
    ///
    /// 数据库读取失败时返回 [`StoreError`]。
    pub fn diagnose(&self) -> Result<StoreDiagnostics, StoreError> {
        let connection = self.connect()?;
        let integrity = read_integrity(&connection)?;
        let foreign_key_violations = count_rows(&connection, "PRAGMA foreign_key_check")?;
        let now = Utc::now().to_rfc3339();
        Ok(StoreDiagnostics {
            integrity,
            foreign_key_violations,
            schema_version: scalar(
                &connection,
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
            )?,
            libraries: count(&connection, "libraries")?,
            versions: count(&connection, "library_versions")?,
            snapshots: count(&connection, "snapshots")?,
            documents: count(&connection, "documents")?,
            chunks: count(&connection, "chunks")?,
            retrieval_runs: count(&connection, "retrieval_runs")?,
            evidence: count(&connection, "evidence")?,
            chunks_fts: count(&connection, "chunks_fts")?,
            chunks_body_fts: count(&connection, "chunks_body_fts")?,
            corpus_titles_fts: count(&connection, "corpus_titles_fts")?,
            chunks_missing_fts: scalar(
                &connection,
                "SELECT COUNT(*) FROM chunks c
                 LEFT JOIN chunks_fts f ON f.rowid = c.rowid
                 WHERE f.rowid IS NULL",
                [],
            )?,
            fts_rows_without_chunks: scalar(
                &connection,
                "SELECT COUNT(*) FROM chunks_fts f
                 LEFT JOIN chunks c ON c.rowid = f.rowid
                 WHERE c.rowid IS NULL",
                [],
            )?,
            versions_without_ready_snapshot: scalar(
                &connection,
                "SELECT COUNT(*) FROM library_versions lv
                 LEFT JOIN snapshots s ON s.id = lv.current_snapshot_id
                 WHERE s.id IS NULL OR s.status != 'ready'",
                [],
            )?,
            non_current_incomplete_snapshots: scalar(
                &connection,
                "SELECT COUNT(*) FROM snapshots s
                 WHERE s.status IN ('failed', 'building')
                   AND NOT EXISTS (
                       SELECT 1 FROM library_versions lv WHERE lv.current_snapshot_id = s.id
                   )",
                [],
            )?,
            superseded_snapshots: superseded_snapshot_count(&connection)?,
            orphan_documents: orphan_document_count(&connection)?,
            expired_leases: scalar(
                &connection,
                "SELECT COUNT(*) FROM sync_leases WHERE expires_at <= ?1",
                params![now],
            )?,
        })
    }

    /// 按给定范围清理缓存；`dry_run` 为真时只统计不写入。
    ///
    /// 当前有效快照和被证据引用的快照永远不会被删除。删除快照后失去引用的文档、
    /// 块及全文索引行会一并清理，保持全文索引与块表一致。
    ///
    /// # Errors
    ///
    /// 数据库读写失败或清理结果违反一致性时返回 [`StoreError`]。
    pub fn clean_cache(
        &self,
        options: &CleanOptions,
        dry_run: bool,
    ) -> Result<CleanReport, StoreError> {
        let database_bytes_before = database_bytes(self.path());
        let mut connection = self.connect()?;
        let report = if dry_run {
            preview_clean(&connection, *options, database_bytes_before)?
        } else {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|error| map_sqlite(&error))?;
            let mut report = apply_clean(&transaction, *options, database_bytes_before)?;
            transaction.commit().map_err(|error| map_sqlite(&error))?;
            if options.vacuum {
                connection
                    .execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")
                    .map_err(|error| map_sqlite(&error))?;
                report.vacuumed = true;
            }
            report
        };
        let mut report = report;
        report.database_bytes_after = database_bytes(self.path());
        Ok(report)
    }
}

/// 构造"将被清理的快照"判定条件（引用快照别名 `s`）。
fn doomed_snapshot_predicate(options: CleanOptions) -> Option<String> {
    let mut parts = Vec::new();
    if options.failed_snapshots {
        parts.push(
            "(s.status IN ('failed', 'building') AND NOT EXISTS (\
                 SELECT 1 FROM library_versions lv WHERE lv.current_snapshot_id = s.id))"
                .to_string(),
        );
    }
    if options.superseded_snapshots {
        parts.push(
            "(s.status = 'ready' AND NOT EXISTS (\
                 SELECT 1 FROM library_versions lv WHERE lv.current_snapshot_id = s.id) \
                 AND NOT EXISTS (SELECT 1 FROM evidence e WHERE e.snapshot_id = s.id))"
                .to_string(),
        );
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("({})", parts.join(" OR ")))
    }
}

/// 预览清理：统计删除所选快照后会失去引用的文档、块与文档内容。
fn preview_clean(
    connection: &Connection,
    options: CleanOptions,
    database_bytes_before: u64,
) -> Result<CleanReport, StoreError> {
    let now = Utc::now().to_rfc3339();
    let failed_snapshots = if options.failed_snapshots {
        scalar(
            connection,
            "SELECT COUNT(*) FROM snapshots s
             WHERE s.status IN ('failed', 'building')
               AND NOT EXISTS (
                   SELECT 1 FROM library_versions lv WHERE lv.current_snapshot_id = s.id
               )",
            [],
        )?
    } else {
        0
    };
    let superseded_snapshots = if options.superseded_snapshots {
        superseded_snapshot_count(connection)?
    } else {
        0
    };
    let cleanup_documents =
        options.orphan_documents || failed_snapshots > 0 || superseded_snapshots > 0;
    let (orphan_documents, orphan_chunks, orphan_document_contents) = if cleanup_documents {
        let doomed = doomed_snapshot_predicate(options).unwrap_or_else(|| "0".to_string());
        let orphan_document = format!(
            "NOT EXISTS (
                 SELECT 1 FROM snapshot_documents sd
                 JOIN snapshots s ON s.id = sd.snapshot_id
                 WHERE sd.document_id = d.id AND NOT {doomed}
             )"
        );
        let orphan_documents = scalar(
            connection,
            &format!("SELECT COUNT(*) FROM documents d WHERE {orphan_document}"),
            [],
        )?;
        let orphan_chunks = scalar(
            connection,
            &format!(
                "SELECT COUNT(*) FROM chunks c
                 WHERE EXISTS (
                     SELECT 1 FROM documents d WHERE d.id = c.document_id AND {orphan_document}
                 )"
            ),
            [],
        )?;
        let orphan_document_contents = scalar(
            connection,
            &format!(
                "SELECT COUNT(*) FROM document_contents dc
                 WHERE NOT EXISTS (
                     SELECT 1 FROM documents d
                     WHERE d.content_hash = dc.content_hash AND NOT ({orphan_document})
                 )"
            ),
            [],
        )?;
        (orphan_documents, orphan_chunks, orphan_document_contents)
    } else {
        (0, 0, 0)
    };
    let expired_leases = if options.expired_leases {
        scalar(
            connection,
            "SELECT COUNT(*) FROM sync_leases WHERE expires_at <= ?1",
            params![now],
        )?
    } else {
        0
    };
    let protected_snapshots = protected_snapshot_count(connection)?;
    Ok(CleanReport {
        dry_run: true,
        failed_snapshots,
        superseded_snapshots,
        orphan_documents,
        orphan_chunks,
        orphan_document_contents,
        expired_leases,
        protected_snapshots,
        vacuumed: false,
        database_bytes_before,
        database_bytes_after: database_bytes_before,
    })
}

fn apply_clean(
    connection: &Connection,
    options: CleanOptions,
    database_bytes_before: u64,
) -> Result<CleanReport, StoreError> {
    let now = Utc::now().to_rfc3339();
    let protected_snapshots = protected_snapshot_count(connection)?;
    let failed_snapshots = if options.failed_snapshots {
        execute_snapshot_delete(
            connection,
            "DELETE FROM snapshots
             WHERE status IN ('failed', 'building')
               AND NOT EXISTS (
                   SELECT 1 FROM library_versions lv WHERE lv.current_snapshot_id = snapshots.id
               )",
        )?
    } else {
        0
    };
    let superseded_snapshots = if options.superseded_snapshots {
        execute_snapshot_delete(
            connection,
            "DELETE FROM snapshots
             WHERE status = 'ready'
               AND NOT EXISTS (
                   SELECT 1 FROM library_versions lv WHERE lv.current_snapshot_id = snapshots.id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM evidence e WHERE e.snapshot_id = snapshots.id
               )",
        )?
    } else {
        0
    };
    let cleanup_documents =
        options.orphan_documents || failed_snapshots > 0 || superseded_snapshots > 0;
    let (orphan_documents, orphan_chunks, orphan_document_contents) = if cleanup_documents {
        let doomed = doomed_snapshot_predicate(options).unwrap_or_else(|| "0".to_string());
        delete_orphan_documents(connection, &doomed)?
    } else {
        (0, 0, 0)
    };
    let expired_leases = if options.expired_leases {
        connection
            .execute(
                "DELETE FROM sync_leases WHERE expires_at <= ?1",
                params![now],
            )
            .map_err(|error| map_sqlite(&error))?
    } else {
        0
    };
    Ok(CleanReport {
        dry_run: false,
        failed_snapshots,
        superseded_snapshots,
        orphan_documents,
        orphan_chunks,
        orphan_document_contents,
        expired_leases,
        protected_snapshots,
        vacuumed: false,
        database_bytes_before,
        database_bytes_after: database_bytes_before,
    })
}

fn execute_snapshot_delete(connection: &Connection, sql: &str) -> Result<usize, StoreError> {
    let deleted = connection
        .execute(sql, [])
        .map_err(|error| map_sqlite(&error))?;
    Ok(deleted)
}

/// 删除与 `doomed_snapshot_predicate` 标记的快照（失败/构建中或被替换且无证据引用）
/// 相关的文档及其块与全文索引，以保持预览与实际删除一致，不删除历史孤儿文档。
fn delete_orphan_documents(
    connection: &Connection,
    doomed: &str,
) -> Result<(usize, usize, usize), StoreError> {
    // 预览与实际删除必须统一：仅统计/删除因 doomed 快照而新变孤儿的文档。
    let orphan_document = format!(
        "NOT EXISTS (
             SELECT 1 FROM snapshot_documents sd
             JOIN snapshots s ON s.id = sd.snapshot_id
             WHERE sd.document_id = d.id AND NOT ({doomed})
         )"
    );
    let orphan_documents = scalar(
        connection,
        &format!("SELECT COUNT(*) FROM documents d WHERE {orphan_document}"),
        [],
    )?;
    let orphan_chunks = scalar(
        connection,
        &format!(
            "SELECT COUNT(*) FROM chunks c
             WHERE EXISTS (
                 SELECT 1 FROM documents d WHERE d.id = c.document_id AND {orphan_document}
             )"
        ),
        [],
    )?;
    connection
        .execute_batch(&format!(
            "DELETE FROM chunks_fts WHERE rowid IN (
                     SELECT c.rowid FROM chunks c
                     WHERE c.document_id IN (
                         SELECT d.id FROM documents d WHERE {orphan_document}
                     )
                 );
                 DELETE FROM chunks_body_fts WHERE rowid IN (
                     SELECT c.rowid FROM chunks c
                     WHERE c.document_id IN (
                         SELECT d.id FROM documents d WHERE {orphan_document}
                     )
                 );
                 DELETE FROM corpus_titles_fts WHERE chunk_rowid IN (
                     SELECT c.rowid FROM chunks c
                     WHERE c.document_id IN (
                         SELECT d.id FROM documents d WHERE {orphan_document}
                     )
                 );
                 DELETE FROM chunks WHERE document_id IN (
                     SELECT d.id FROM documents d WHERE {orphan_document}
                 );
                 DELETE FROM documents WHERE id IN (
                     SELECT d.id FROM documents d WHERE {orphan_document}
                 );"
        ))
        .map_err(|error| map_sqlite(&error))?;
    let orphan_document_contents = connection
        .execute(
            "DELETE FROM document_contents
             WHERE NOT EXISTS (
                 SELECT 1 FROM documents d WHERE d.content_hash = document_contents.content_hash
             )",
            [],
        )
        .map_err(|error| map_sqlite(&error))?;
    Ok((orphan_documents, orphan_chunks, orphan_document_contents))
}

fn read_integrity(connection: &Connection) -> Result<String, StoreError> {
    let mut statement = connection
        .prepare("PRAGMA integrity_check")
        .map_err(|error| map_sqlite(&error))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| map_sqlite(&error))?;
    let messages = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| map_sqlite(&error))?;
    if messages.len() == 1 && messages[0].eq_ignore_ascii_case("ok") {
        Ok("ok".to_string())
    } else {
        Ok(messages.join("; "))
    }
}

fn superseded_snapshot_count(connection: &Connection) -> Result<usize, StoreError> {
    scalar(
        connection,
        "SELECT COUNT(*) FROM snapshots s
         WHERE s.status = 'ready'
           AND NOT EXISTS (
               SELECT 1 FROM library_versions lv WHERE lv.current_snapshot_id = s.id
           )
           AND NOT EXISTS (
               SELECT 1 FROM evidence e WHERE e.snapshot_id = s.id
           )",
        [],
    )
}

fn protected_snapshot_count(connection: &Connection) -> Result<usize, StoreError> {
    scalar(
        connection,
        "SELECT COUNT(*) FROM snapshots s
         WHERE EXISTS (
               SELECT 1 FROM library_versions lv WHERE lv.current_snapshot_id = s.id
           )
           OR EXISTS (
               SELECT 1 FROM evidence e WHERE e.snapshot_id = s.id
           )",
        [],
    )
}

fn orphan_document_count(connection: &Connection) -> Result<usize, StoreError> {
    scalar(
        connection,
        "SELECT COUNT(*) FROM documents d
         WHERE NOT EXISTS (SELECT 1 FROM snapshot_documents sd WHERE sd.document_id = d.id)",
        [],
    )
}

fn count(connection: &Connection, table: &str) -> Result<usize, StoreError> {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    scalar(connection, &sql, [])
}

fn count_rows(connection: &Connection, pragma: &str) -> Result<usize, StoreError> {
    let mut statement = connection
        .prepare(pragma)
        .map_err(|error| map_sqlite(&error))?;
    let rows = statement
        .query_map([], |_row| Ok(()))
        .map_err(|error| map_sqlite(&error))?;
    let mut total = 0_usize;
    for row in rows {
        row.map_err(|error| map_sqlite(&error))?;
        total += 1;
    }
    Ok(total)
}

fn scalar<P: rusqlite::Params>(
    connection: &Connection,
    sql: &str,
    params: P,
) -> Result<usize, StoreError> {
    let value: i64 = connection
        .query_row(sql, params, |row| row.get(0))
        .map_err(|error| map_sqlite(&error))?;
    usize::try_from(value).map_err(|_| integrity("diagnostic count out of range"))
}

fn database_bytes(path: &Path) -> u64 {
    let main = std::fs::metadata(path).map_or(0, |metadata| metadata.len());
    let mut wal_path = path.as_os_str().to_os_string();
    wal_path.push("-wal");
    let wal = std::fs::metadata(Path::new(&wal_path)).map_or(0, |metadata| metadata.len());
    main.saturating_add(wal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sag2agent_core::domain::chunking::{ChunkDraft, ChunkingConfig};
    use sag2agent_core::domain::document::DocumentFormat;
    use sag2agent_core::domain::library::{Ecosystem, ExactVersion, LibraryId};
    use sag2agent_core::ports::repository::{
        BatchIngestCommand, KnowledgeRepository, PreparedDocument,
    };

    fn prepare(source_url: &str, content: &str) -> PreparedDocument {
        let draft = ChunkDraft {
            ordinal: 0,
            heading_path: "Guide".to_string(),
            section_title: "Guide".to_string(),
            content: content.to_string(),
        };
        let config = ChunkingConfig::default();
        PreparedDocument {
            source_url: source_url.to_string(),
            format: DocumentFormat::Markdown,
            raw_content: content.to_string(),
            title: "Guide".to_string(),
            normalized_content: content.to_string(),
            chunks: vec![draft],
            processing_fingerprint: config.fingerprint(),
        }
    }

    fn ingest(store: &SqliteStore, content: &str) -> String {
        let command = BatchIngestCommand {
            library: LibraryId::parse(Ecosystem::parse("crates.io").expect("ecosystem"), "demo")
                .expect("library"),
            version: ExactVersion::parse("1.0.0").expect("version"),
            source_url: "https://docs.rs/crate/demo/1.0.0/download".to_string(),
            documents: vec![prepare(
                "https://docs.rs/demo/1.0.0/demo/index.html",
                content,
            )],
            etag: None,
            last_modified: None,
            checked_at: "2026-01-01T00:00:00Z".to_string(),
            ingested_at: "2026-01-01T00:00:00Z".to_string(),
        };
        store
            .ingest_batch(&command)
            .expect("ingest batch")
            .snapshot_id
    }

    #[test]
    fn clean_preview_does_not_modify_and_protects_current_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("store");
        let first = ingest(&store, "first revision content");
        let second = ingest(&store, "second revision content");
        assert_ne!(first, second);

        let targets = store.indexed_targets().expect("targets");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].snapshot_id.as_deref(), Some(second.as_str()));
        assert_eq!(targets[0].document_count, 1);

        let before = store.diagnose().expect("diagnose");
        assert_eq!(before.integrity, "ok");
        assert_eq!(before.superseded_snapshots, 1);
        assert_eq!(before.orphan_documents, 0);
        assert_eq!(before.chunks_missing_fts, 0);

        let options = CleanOptions::all_safe();
        let preview = store.clean_cache(&options, true).expect("preview");
        assert!(preview.dry_run);
        assert_eq!(preview.superseded_snapshots, 1);
        assert_eq!(preview.orphan_documents, 1);
        assert_eq!(preview.orphan_chunks, 1);
        assert_eq!(preview.protected_snapshots, 1);
        assert_eq!(store.diagnose().expect("diagnose").snapshots, 2);

        let applied = store.clean_cache(&options, false).expect("clean");
        assert!(!applied.dry_run);
        assert_eq!(applied.superseded_snapshots, 1);
        assert_eq!(applied.orphan_documents, 1);
        assert_eq!(applied.orphan_chunks, 1);
        assert_eq!(applied.orphan_document_contents, 1);

        let after = store.diagnose().expect("diagnose");
        assert_eq!(after.snapshots, 1);
        assert_eq!(after.documents, 1);
        assert_eq!(after.chunks, 1);
        assert_eq!(after.chunks_fts, 1);
        assert_eq!(after.chunks_body_fts, 1);
        assert_eq!(after.superseded_snapshots, 0);
        assert_eq!(after.orphan_documents, 0);
        assert_eq!(after.chunks_missing_fts, 0);
        assert_eq!(after.fts_rows_without_chunks, 0);
        assert_eq!(after.versions_without_ready_snapshot, 0);
    }

    #[test]
    fn evidence_referenced_snapshot_is_never_cleaned() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SqliteStore::open(dir.path().join("knowledge.db")).expect("store");
        let first = ingest(&store, "first revision content");
        let _second = ingest(&store, "second revision content");
        store
            .record_retrieval(&sag2agent_core::ports::repository::RetrievalRecord {
                id: "run_1".to_string(),
                query: "q".to_string(),
                library_name: Some("demo".to_string()),
                requested_version: Some("1.0.0".to_string()),
                resolved_library: Some("demo".to_string()),
                resolved_version: Some("1.0.0".to_string()),
                resolved_snapshot_id: Some(first.clone()),
                retrieval_mode: sag2agent_core::domain::retrieval::RetrievalMode::Bm25,
                status: sag2agent_core::domain::retrieval::QueryStatus::Success,
                evidence: Vec::new(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
            })
            .expect("record retrieval");
        // 直接写入证据引用，模拟历史检索指向旧快照。
        let connection = store.connect().expect("connect");
        connection
            .execute(
                "INSERT INTO evidence
                    (id, retrieval_run_id, snapshot_id, document_id, chunk_id, rank, score, created_at)
                 VALUES ('ev_1', 'run_1', ?1, 'doc', 'chk', 0, 1.0, '2026-01-01T00:00:00Z')",
                params![first],
            )
            .expect("insert evidence");

        let options = CleanOptions::all_safe();
        let report = store.clean_cache(&options, false).expect("clean");
        assert_eq!(report.superseded_snapshots, 0);
        assert_eq!(report.protected_snapshots, 2);
        assert_eq!(store.diagnose().expect("diagnose").snapshots, 2);
    }
}
