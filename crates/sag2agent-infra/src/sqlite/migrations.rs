//! 数据库模式迁移。
//!
//! 迁移在 `BEGIN IMMEDIATE` 事务内应用，并在事务中重新读取已应用版本，
//! 以保证多个进程同时启动时不会重复执行同一迁移。

use rusqlite::{Connection, TransactionBehavior, params};
use sag2agent_core::domain::text::expand_identifiers;
use sag2agent_core::error::StoreError;

use super::map_sqlite;

const MIGRATION_001: &str = r"
CREATE TABLE libraries (
    id TEXT PRIMARY KEY,
    ecosystem TEXT NOT NULL,
    name TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE (ecosystem, name)
) STRICT;

CREATE TABLE library_versions (
    id TEXT PRIMARY KEY,
    library_id TEXT NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    version TEXT NOT NULL,
    current_snapshot_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (library_id, version)
) STRICT;

CREATE TABLE sources (
    id TEXT PRIMARY KEY,
    library_version_id TEXT NOT NULL REFERENCES library_versions(id) ON DELETE CASCADE,
    url TEXT NOT NULL,
    format TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (library_version_id, url)
) STRICT;

CREATE TABLE snapshots (
    id TEXT PRIMARY KEY,
    library_version_id TEXT NOT NULL REFERENCES library_versions(id) ON DELETE CASCADE,
    status TEXT NOT NULL CHECK (status IN ('building', 'ready', 'failed')),
    created_at TEXT NOT NULL,
    published_at TEXT,
    document_count INTEGER NOT NULL
) STRICT;

CREATE TABLE document_contents (
    content_hash TEXT PRIMARY KEY,
    raw_content TEXT NOT NULL,
    normalized_content TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    created_at TEXT NOT NULL
) STRICT;

CREATE TABLE documents (
    id TEXT PRIMARY KEY,
    library_version_id TEXT NOT NULL REFERENCES library_versions(id) ON DELETE CASCADE,
    source_url TEXT NOT NULL,
    title TEXT NOT NULL,
    format TEXT NOT NULL,
    content_hash TEXT NOT NULL REFERENCES document_contents(content_hash),
    created_at TEXT NOT NULL
) STRICT;

CREATE TABLE snapshot_documents (
    snapshot_id TEXT NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    document_id TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
    PRIMARY KEY (snapshot_id, document_id)
) STRICT;

CREATE TABLE chunks (
    id TEXT PRIMARY KEY,
    document_id TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    heading_path TEXT NOT NULL,
    section_title TEXT NOT NULL,
    content TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    char_len INTEGER NOT NULL,
    UNIQUE (document_id, ordinal)
) STRICT;

CREATE VIRTUAL TABLE chunks_fts USING fts5(
    heading_path,
    section_title,
    search_text,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TABLE retrieval_runs (
    id TEXT PRIMARY KEY,
    query TEXT NOT NULL,
    library_name TEXT,
    requested_version TEXT,
    resolved_library_id TEXT,
    resolved_version TEXT,
    resolved_snapshot_id TEXT,
    retrieval_mode TEXT NOT NULL,
    status TEXT NOT NULL,
    evidence_count INTEGER NOT NULL,
    created_at TEXT NOT NULL
) STRICT;

CREATE TABLE evidence (
    id TEXT PRIMARY KEY,
    retrieval_run_id TEXT NOT NULL REFERENCES retrieval_runs(id) ON DELETE CASCADE,
    snapshot_id TEXT NOT NULL,
    document_id TEXT NOT NULL,
    chunk_id TEXT NOT NULL,
    rank INTEGER NOT NULL,
    score REAL NOT NULL,
    created_at TEXT NOT NULL
) STRICT;

CREATE INDEX idx_library_versions_library ON library_versions(library_id);
CREATE INDEX idx_snapshots_version ON snapshots(library_version_id);
CREATE INDEX idx_documents_version ON documents(library_version_id);
CREATE INDEX idx_documents_source ON documents(library_version_id, source_url);
CREATE INDEX idx_chunks_document ON chunks(document_id, ordinal);
CREATE INDEX idx_snapshot_documents_document ON snapshot_documents(document_id);
CREATE INDEX idx_evidence_run ON evidence(retrieval_run_id);
";

const MIGRATION_002: &str = r"
ALTER TABLE sources ADD COLUMN etag TEXT;
ALTER TABLE sources ADD COLUMN last_modified TEXT;
ALTER TABLE sources ADD COLUMN last_checked_at TEXT;
ALTER TABLE sources ADD COLUMN last_status TEXT;
ALTER TABLE sources ADD COLUMN last_error TEXT;
ALTER TABLE documents ADD COLUMN source_id TEXT REFERENCES sources(id) ON DELETE CASCADE;

UPDATE documents
SET source_id = (
    SELECT sources.id
    FROM sources
    WHERE sources.library_version_id = documents.library_version_id
      AND sources.url = documents.source_url
    LIMIT 1
);

CREATE INDEX idx_documents_source_id ON documents(source_id);
CREATE TABLE sync_leases (
    lease_key TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;
CREATE VIRTUAL TABLE chunks_body_fts USING fts5(
    body_text,
    tokenize = 'unicode61 remove_diacritics 2'
);
CREATE VIRTUAL TABLE corpus_titles_fts USING fts5(
    title_text,
    chunk_rowid UNINDEXED,
    tokenize = 'unicode61 remove_diacritics 2'
);
";

const MIGRATIONS: &[(i64, &str)] = &[(1, MIGRATION_001), (2, MIGRATION_002)];

pub(crate) fn apply(connection: &mut Connection) -> Result<(), StoreError> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT NOT NULL
            );",
        )
        .map_err(|error| map_sqlite(&error))?;

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| map_sqlite(&error))?;
    let applied = {
        let mut statement = transaction
            .prepare("SELECT version FROM schema_migrations")
            .map_err(|error| map_sqlite(&error))?;
        let rows = statement
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(|error| map_sqlite(&error))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| map_sqlite(&error))?
    };
    for (version, sql) in MIGRATIONS {
        if applied.contains(version) {
            continue;
        }
        transaction
            .execute_batch(sql)
            .map_err(|error| map_sqlite(&error))?;
        if *version == 2 {
            backfill_search_indexes(&transaction)?;
        }
        transaction
            .execute(
                "INSERT INTO schema_migrations (version, applied_at) \
                 VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                params![version],
            )
            .map_err(|error| map_sqlite(&error))?;
    }
    transaction.commit().map_err(|error| map_sqlite(&error))?;
    Ok(())
}

fn backfill_search_indexes(connection: &Connection) -> Result<(), StoreError> {
    let mut statement = connection
        .prepare("SELECT rowid, heading_path, section_title, content FROM chunks ORDER BY rowid")
        .map_err(|error| map_sqlite(&error))?;
    let mut rows = statement.query([]).map_err(|error| map_sqlite(&error))?;
    let mut update_search = connection
        .prepare("UPDATE chunks_fts SET search_text = ?1 WHERE rowid = ?2")
        .map_err(|error| map_sqlite(&error))?;
    let mut insert_body = connection
        .prepare("INSERT INTO chunks_body_fts (rowid, body_text) VALUES (?1, ?2)")
        .map_err(|error| map_sqlite(&error))?;
    let mut insert_title = connection
        .prepare("INSERT INTO corpus_titles_fts (title_text, chunk_rowid) VALUES (?1, ?2)")
        .map_err(|error| map_sqlite(&error))?;

    while let Some(row) = rows.next().map_err(|error| map_sqlite(&error))? {
        let rowid = row.get::<_, i64>(0).map_err(|error| map_sqlite(&error))?;
        let heading = row
            .get::<_, String>(1)
            .map_err(|error| map_sqlite(&error))?;
        let title = row
            .get::<_, String>(2)
            .map_err(|error| map_sqlite(&error))?;
        let content = row
            .get::<_, String>(3)
            .map_err(|error| map_sqlite(&error))?;
        let search_text = expand_identifiers(&format!("{heading}\n{title}\n{content}"));
        let body_text = expand_identifiers(&content);
        update_search
            .execute(params![search_text, rowid])
            .map_err(|error| map_sqlite(&error))?;
        insert_body
            .execute(params![rowid, body_text])
            .map_err(|error| map_sqlite(&error))?;
        for title in [heading.as_str(), title.as_str()] {
            for part in title.split(" > ") {
                let trimmed = part.trim();
                if !trimmed.is_empty() {
                    insert_title
                        .execute(params![expand_identifiers(trimmed), rowid])
                        .map_err(|error| map_sqlite(&error))?;
                }
            }
        }
    }
    Ok(())
}
