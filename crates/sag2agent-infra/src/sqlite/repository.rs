//! [`KnowledgeRepository`] 的 SQLite 实现。

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sag2agent_core::domain::chunking::ChunkDraft;
use sag2agent_core::domain::document::DocumentFormat;
use sag2agent_core::domain::library::{ExactVersion, LibraryId};
use sag2agent_core::domain::text::expand_identifiers;
use sag2agent_core::error::StoreError;
use sag2agent_core::ports::repository::{
    BatchIngestCommand, BatchIngestRecord, IngestCommand, IngestOutcome, IngestRecord,
    KnowledgeRepository, KnowledgeStatus, LibraryLookup, RetrievalRecord, SectionLookup,
    SourceState, SourceStateUpdate, StoredChunk, StoredDocument, VersionEntry,
};

use super::{SqliteStore, integrity, map_sqlite, sha256_hex, stable_id};

const DOCS_RS_ARCHIVE_SOURCE_FORMAT: &str = "docs.rs-archive";

impl KnowledgeRepository for SqliteStore {
    fn ingest(&self, command: &IngestCommand) -> Result<IngestRecord, StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| map_sqlite(&error))?;
        let record = ingest_in_transaction(&transaction, command)?;
        transaction.commit().map_err(|error| map_sqlite(&error))?;
        Ok(record)
    }

    fn ingest_batch(&self, command: &BatchIngestCommand) -> Result<BatchIngestRecord, StoreError> {
        if command.documents.is_empty() {
            return Err(integrity("cannot publish an empty source snapshot"));
        }
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| map_sqlite(&error))?;
        let record = ingest_batch_in_transaction(&transaction, command)?;
        transaction.commit().map_err(|error| map_sqlite(&error))?;
        Ok(record)
    }

    fn source_state(
        &self,
        library: &LibraryId,
        version: &ExactVersion,
        source_url: &str,
    ) -> Result<Option<SourceState>, StoreError> {
        let connection = self.connect()?;
        connection
            .query_row(
                "SELECT s.etag, s.last_modified, s.last_checked_at, s.last_status, s.last_error,
                        EXISTS (
                            SELECT 1 FROM library_versions current_version
                            JOIN snapshot_documents sd
                              ON sd.snapshot_id = current_version.current_snapshot_id
                            JOIN documents d ON d.id = sd.document_id
                            WHERE current_version.id = s.library_version_id
                              AND d.source_id = s.id
                        )
                 FROM libraries l
                 JOIN library_versions v ON v.library_id = l.id
                 JOIN sources s ON s.library_version_id = v.id
                 WHERE l.ecosystem = ?1 AND l.name = ?2 AND v.version = ?3 AND s.url = ?4",
                params![
                    library.ecosystem.as_str(),
                    &library.name,
                    version.as_str(),
                    source_url
                ],
                |row| {
                    Ok(SourceState {
                        etag: row.get(0)?,
                        last_modified: row.get(1)?,
                        last_checked_at: row.get(2)?,
                        last_status: row.get(3)?,
                        last_error: row.get(4)?,
                        indexed: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(|error| map_sqlite(&error))
    }

    fn update_source_state(&self, update: &SourceStateUpdate) -> Result<(), StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| map_sqlite(&error))?;
        let library_id = ensure_library_for(&transaction, &update.library, &update.checked_at)?;
        let (version_id, _) = ensure_version_for(
            &transaction,
            &library_id,
            &update.version,
            &update.checked_at,
        )?;
        let source_id = ensure_source_for_state(
            &transaction,
            &version_id,
            &update.source_url,
            &update.checked_at,
        )?;
        transaction
            .execute(
                "UPDATE sources SET etag = COALESCE(?1, etag), last_modified = COALESCE(?2, last_modified),
                last_checked_at = ?3, last_status = ?4, last_error = ?5, updated_at = ?3 WHERE id = ?6",
                params![
                    update.etag,
                    update.last_modified,
                    update.checked_at,
                    update.status,
                    update.error,
                    source_id
                ],
            )
            .map_err(|error| map_sqlite(&error))?;
        transaction.commit().map_err(|error| map_sqlite(&error))
    }

    fn try_acquire_sync_lease(
        &self,
        key: &str,
        owner: &str,
        now: &str,
        expires_at: &str,
    ) -> Result<bool, StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| map_sqlite(&error))?;
        transaction
            .execute(
                "DELETE FROM sync_leases WHERE expires_at <= ?1",
                params![now],
            )
            .map_err(|error| map_sqlite(&error))?;
        let changed = transaction
            .execute(
                "INSERT INTO sync_leases (lease_key, owner, expires_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (lease_key) DO UPDATE SET
                    owner = excluded.owner, expires_at = excluded.expires_at,
                    updated_at = excluded.updated_at
                 WHERE sync_leases.owner = excluded.owner OR sync_leases.expires_at <= excluded.updated_at",
                params![key, owner, expires_at, now],
            )
            .map_err(|error| map_sqlite(&error))?;
        transaction.commit().map_err(|error| map_sqlite(&error))?;
        Ok(changed == 1)
    }

    fn release_sync_lease(&self, key: &str, owner: &str) -> Result<(), StoreError> {
        self.connect()?
            .execute(
                "DELETE FROM sync_leases WHERE lease_key = ?1 AND owner = ?2",
                params![key, owner],
            )
            .map_err(|error| map_sqlite(&error))?;
        Ok(())
    }

    fn list_versions(
        &self,
        ecosystem: Option<&str>,
        library_name: &str,
    ) -> Result<LibraryLookup, StoreError> {
        let connection = self.connect()?;
        let mut statement = connection
            .prepare(
                "SELECT id, ecosystem FROM libraries
                 WHERE name = ?1 AND (?2 IS NULL OR ecosystem = ?2)
                 ORDER BY ecosystem",
            )
            .map_err(|error| map_sqlite(&error))?;
        let rows = statement
            .query_map(params![library_name, ecosystem], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| map_sqlite(&error))?;
        let libraries = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| map_sqlite(&error))?;

        let mut iter = libraries.into_iter();
        match (iter.next(), iter.next()) {
            (None, _) => Ok(LibraryLookup::NotFound),
            (Some((library_id, ecosystem)), None) => {
                let versions = version_entries(&connection, &library_id)?;
                Ok(LibraryLookup::Found {
                    library_id,
                    ecosystem,
                    versions,
                })
            }
            (Some((_, first)), Some((_, second))) => {
                let mut ecosystems = vec![first, second];
                ecosystems.extend(iter.map(|(_, ecosystem)| ecosystem));
                Ok(LibraryLookup::Ambiguous { ecosystems })
            }
        }
    }

    fn record_retrieval(&self, record: &RetrievalRecord) -> Result<(), StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| map_sqlite(&error))?;
        transaction
            .execute(
                "INSERT INTO retrieval_runs (
                    id, query, library_name, requested_version, resolved_library_id,
                    resolved_version, resolved_snapshot_id, retrieval_mode, status,
                    evidence_count, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    &record.id,
                    &record.query,
                    record.library_name.as_deref(),
                    record.requested_version.as_deref(),
                    record.resolved_library.as_deref(),
                    record.resolved_version.as_deref(),
                    record.resolved_snapshot_id.as_deref(),
                    record.retrieval_mode.as_str(),
                    record.status.as_str(),
                    i64::try_from(record.evidence.len())
                        .map_err(|_| integrity("evidence count out of range"))?,
                    &record.created_at,
                ],
            )
            .map_err(|error| map_sqlite(&error))?;
        {
            let mut statement = transaction
                .prepare(
                    "INSERT INTO evidence (
                        id, retrieval_run_id, snapshot_id, document_id, chunk_id,
                        rank, score, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(|error| map_sqlite(&error))?;
            for evidence in &record.evidence {
                let evidence_matches_run: bool = transaction
                    .query_row(
                        "SELECT EXISTS (
                            SELECT 1 FROM retrieval_runs rr
                            JOIN snapshot_documents sd ON sd.snapshot_id = rr.resolved_snapshot_id
                            JOIN chunks c ON c.document_id = sd.document_id
                            WHERE rr.id = ?1 AND rr.resolved_snapshot_id = ?2
                              AND sd.document_id = ?3 AND c.id = ?4
                        )",
                        params![
                            &record.id,
                            &evidence.snapshot_id,
                            &evidence.document_id,
                            &evidence.chunk_id,
                        ],
                        |row| row.get(0),
                    )
                    .map_err(|error| map_sqlite(&error))?;
                if !evidence_matches_run {
                    return Err(integrity(
                        "evidence must reference a document and chunk in the retrieval snapshot",
                    ));
                }
                statement
                    .execute(params![
                        &evidence.id,
                        &record.id,
                        &evidence.snapshot_id,
                        &evidence.document_id,
                        &evidence.chunk_id,
                        i64::try_from(evidence.rank)
                            .map_err(|_| integrity("evidence rank out of range"))?,
                        evidence.score,
                        &record.created_at,
                    ])
                    .map_err(|error| map_sqlite(&error))?;
            }
        }
        transaction.commit().map_err(|error| map_sqlite(&error))?;
        Ok(())
    }

    fn get_document(
        &self,
        document_id: &str,
        snapshot_id: Option<&str>,
    ) -> Result<Option<StoredDocument>, StoreError> {
        let connection = self.connect()?;
        let row = connection
            .query_row(
                "SELECT d.id, d.title, d.source_url, dc.normalized_content,
                        v.version, l.name, v.current_snapshot_id
                 FROM documents d
                 JOIN document_contents dc ON dc.content_hash = d.content_hash
                 JOIN library_versions v ON v.id = d.library_version_id
                 JOIN libraries l ON l.id = v.library_id
                 WHERE d.id = ?1",
                params![document_id],
                |row| {
                    Ok(DocumentRow {
                        document_id: row.get(0)?,
                        title: row.get(1)?,
                        source_url: row.get(2)?,
                        normalized_content: row.get(3)?,
                        version: row.get(4)?,
                        library: row.get(5)?,
                        current_snapshot: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(|error| map_sqlite(&error))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(resolved_snapshot) = resolve_snapshot(
            &connection,
            &row.document_id,
            row.current_snapshot.as_deref(),
            snapshot_id,
        )?
        else {
            return Ok(None);
        };
        let sections = document_sections(&connection, &row.document_id)?;
        Ok(Some(StoredDocument {
            document_id: row.document_id,
            snapshot_id: resolved_snapshot,
            library: row.library,
            version: row.version,
            title: row.title,
            source_url: row.source_url,
            normalized_content: row.normalized_content,
            sections,
        }))
    }

    fn find_section_chunks(
        &self,
        document_id: &str,
        section: &str,
    ) -> Result<SectionLookup, StoreError> {
        let connection = self.connect()?;
        let chunks = load_chunks(&connection, document_id)?;
        let needle = section.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(SectionLookup::NotFound);
        }
        let mut paths: Vec<String> = Vec::new();
        for by_path in [true, false] {
            for chunk in &chunks {
                let candidate = if by_path {
                    &chunk.heading_path
                } else {
                    &chunk.section_title
                };
                if candidate.to_lowercase() == needle && !paths.contains(&chunk.heading_path) {
                    paths.push(chunk.heading_path.clone());
                }
            }
            if !paths.is_empty() {
                break;
            }
        }
        match paths.len() {
            0 => Ok(SectionLookup::NotFound),
            1 => {
                let path = &paths[0];
                Ok(SectionLookup::Found(
                    chunks
                        .into_iter()
                        .filter(|chunk| &chunk.heading_path == path)
                        .collect(),
                ))
            }
            _ => Ok(SectionLookup::Ambiguous(paths)),
        }
    }

    fn status(&self) -> Result<KnowledgeStatus, StoreError> {
        let connection = self.connect()?;
        Ok(KnowledgeStatus {
            libraries: count_rows(&connection, "libraries")?,
            versions: count_rows(&connection, "library_versions")?,
            snapshots: count_rows(&connection, "snapshots")?,
            documents: count_rows(&connection, "documents")?,
            chunks: count_rows(&connection, "chunks")?,
            retrieval_runs: count_rows(&connection, "retrieval_runs")?,
        })
    }
}

struct DocumentRow {
    document_id: String,
    title: String,
    source_url: String,
    normalized_content: String,
    version: String,
    library: String,
    current_snapshot: Option<String>,
}

fn ingest_in_transaction(
    connection: &Connection,
    command: &IngestCommand,
) -> Result<IngestRecord, StoreError> {
    let library_id = ensure_library_for(connection, &command.library, &command.ingested_at)?;
    let (version_id, current_snapshot_id) = ensure_version_for(
        connection,
        &library_id,
        &command.version,
        &command.ingested_at,
    )?;
    let source_id = ensure_source_for(
        connection,
        &version_id,
        &command.source_url,
        command.format.as_str(),
        &command.ingested_at,
    )?;

    let content_hash = document_content_hash(command.format, &command.raw_content);
    let document_id = stable_id(
        "doc",
        &[
            &version_id,
            &source_id,
            &command.source_url,
            &content_hash,
            &command.title,
            command.format.as_str(),
            &command.processing_fingerprint,
        ],
    );
    let current_document = current_document_for_source(
        connection,
        current_snapshot_id.as_deref(),
        &command.source_url,
    )?;
    if let Some(snapshot_id) = &current_snapshot_id
        && current_document.as_deref() == Some(document_id.as_str())
    {
        return Ok(IngestRecord {
            snapshot_id: snapshot_id.clone(),
            document_id: document_id.clone(),
            chunk_count: count_chunks(connection, &document_id)?,
            outcome: IngestOutcome::Unchanged,
        });
    }

    store_document(
        connection,
        &DocumentWrite {
            version_id: &version_id,
            source_id: &source_id,
            document_id: &document_id,
            content_hash: &content_hash,
            source_url: &command.source_url,
            format: command.format,
            raw_content: &command.raw_content,
            title: &command.title,
            normalized_content: &command.normalized_content,
            chunks: &command.chunks,
            ingested_at: &command.ingested_at,
        },
    )?;
    let snapshot_id = publish_snapshot(
        connection,
        &version_id,
        current_snapshot_id.as_deref(),
        &document_id,
        &source_id,
        &command.ingested_at,
    )?;
    Ok(IngestRecord {
        snapshot_id,
        document_id: document_id.clone(),
        chunk_count: count_chunks(connection, &document_id)?,
        outcome: IngestOutcome::Published,
    })
}

fn ingest_batch_in_transaction(
    connection: &Connection,
    command: &BatchIngestCommand,
) -> Result<BatchIngestRecord, StoreError> {
    let library_id = ensure_library_for(connection, &command.library, &command.ingested_at)?;
    let (version_id, current_snapshot_id) = ensure_version_for(
        connection,
        &library_id,
        &command.version,
        &command.ingested_at,
    )?;
    let source_id = ensure_source_for(
        connection,
        &version_id,
        &command.source_url,
        DOCS_RS_ARCHIVE_SOURCE_FORMAT,
        &command.ingested_at,
    )?;
    let mut document_ids = Vec::with_capacity(command.documents.len());
    for document in &command.documents {
        if document.chunks.is_empty() {
            return Err(integrity("cannot publish a document without chunks"));
        }
        let content_hash = document_content_hash(document.format, &document.raw_content);
        let document_id = stable_id(
            "doc",
            &[
                &version_id,
                &source_id,
                &document.source_url,
                &content_hash,
                &document.title,
                document.format.as_str(),
                &document.processing_fingerprint,
            ],
        );
        store_document(
            connection,
            &DocumentWrite {
                version_id: &version_id,
                source_id: &source_id,
                document_id: &document_id,
                content_hash: &content_hash,
                source_url: &document.source_url,
                format: document.format,
                raw_content: &document.raw_content,
                title: &document.title,
                normalized_content: &document.normalized_content,
                chunks: &document.chunks,
                ingested_at: &command.ingested_at,
            },
        )?;
        document_ids.push(document_id);
    }
    document_ids.sort();
    document_ids.dedup();
    let snapshot_id = publish_snapshot_documents(
        connection,
        &version_id,
        current_snapshot_id.as_deref(),
        &source_id,
        &document_ids,
        &command.ingested_at,
    )?;
    connection
        .execute(
            "UPDATE sources SET etag = COALESCE(?1, etag),
                last_modified = COALESCE(?2, last_modified),
                last_checked_at = ?3, last_status = 'ok', last_error = NULL,
                updated_at = ?3 WHERE id = ?4",
            params![
                command.etag,
                command.last_modified,
                &command.checked_at,
                source_id
            ],
        )
        .map_err(|error| map_sqlite(&error))?;
    let (document_count, chunk_count) = snapshot_counts(connection, &snapshot_id)?;
    Ok(BatchIngestRecord {
        snapshot_id: snapshot_id.clone(),
        document_count,
        chunk_count,
        outcome: if current_snapshot_id.as_deref() == Some(snapshot_id.as_str()) {
            IngestOutcome::Unchanged
        } else {
            IngestOutcome::Published
        },
    })
}

fn snapshot_counts(
    connection: &Connection,
    snapshot_id: &str,
) -> Result<(usize, usize), StoreError> {
    let document_count = connection
        .query_row(
            "SELECT document_count FROM snapshots WHERE id = ?1",
            params![snapshot_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|error| map_sqlite(&error))?;
    let chunk_count = connection
        .query_row(
            "SELECT COUNT(*) FROM snapshot_documents sd
             JOIN chunks c ON c.document_id = sd.document_id
             WHERE sd.snapshot_id = ?1",
            params![snapshot_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|error| map_sqlite(&error))?;
    Ok((i64_to_usize(document_count)?, i64_to_usize(chunk_count)?))
}

fn i64_to_usize(value: i64) -> Result<usize, StoreError> {
    usize::try_from(value).map_err(|_| integrity("stored count is out of range"))
}

fn ensure_library_for(
    connection: &Connection,
    library: &LibraryId,
    now: &str,
) -> Result<String, StoreError> {
    let ecosystem = library.ecosystem.as_str();
    let name = library.name.as_str();
    let library_id = stable_id("lib", &[ecosystem, name]);
    connection
        .execute(
            "INSERT INTO libraries (id, ecosystem, name, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (ecosystem, name) DO NOTHING",
            params![&library_id, ecosystem, name, now],
        )
        .map_err(|error| map_sqlite(&error))?;
    connection
        .query_row(
            "SELECT id FROM libraries WHERE ecosystem = ?1 AND name = ?2",
            params![ecosystem, name],
            |row| row.get(0),
        )
        .map_err(|error| map_sqlite(&error))
}

fn ensure_version_for(
    connection: &Connection,
    library_id: &str,
    version: &ExactVersion,
    now: &str,
) -> Result<(String, Option<String>), StoreError> {
    let version_id = stable_id("ver", &[library_id, version.as_str()]);
    connection
        .execute(
            "INSERT INTO library_versions (id, library_id, version, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT (library_id, version) DO NOTHING",
            params![&version_id, library_id, version.as_str(), now],
        )
        .map_err(|error| map_sqlite(&error))?;
    connection
        .query_row(
            "SELECT id, current_snapshot_id FROM library_versions
             WHERE library_id = ?1 AND version = ?2",
            params![library_id, version.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| map_sqlite(&error))
}

fn ensure_source_for(
    connection: &Connection,
    version_id: &str,
    source_url: &str,
    format: &str,
    now: &str,
) -> Result<String, StoreError> {
    let source_id = stable_id("src", &[version_id, source_url]);
    connection
        .execute(
            "INSERT INTO sources (id, library_version_id, url, format, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT (library_version_id, url) DO UPDATE SET
                 format = excluded.format,
                 updated_at = excluded.updated_at",
            params![&source_id, version_id, source_url, format, now],
        )
        .map_err(|error| map_sqlite(&error))?;
    Ok(source_id)
}

fn ensure_source_for_state(
    connection: &Connection,
    version_id: &str,
    source_url: &str,
    now: &str,
) -> Result<String, StoreError> {
    let source_id = stable_id("src", &[version_id, source_url]);
    connection
        .execute(
            "INSERT INTO sources (id, library_version_id, url, format, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT (library_version_id, url) DO NOTHING",
            params![
                &source_id,
                version_id,
                source_url,
                DOCS_RS_ARCHIVE_SOURCE_FORMAT,
                now
            ],
        )
        .map_err(|error| map_sqlite(&error))?;
    Ok(source_id)
}

fn current_document_for_source(
    connection: &Connection,
    snapshot_id: Option<&str>,
    source_url: &str,
) -> Result<Option<String>, StoreError> {
    let Some(snapshot_id) = snapshot_id else {
        return Ok(None);
    };
    connection
        .query_row(
            "SELECT d.id FROM snapshot_documents sd
             JOIN documents d ON d.id = sd.document_id
             WHERE sd.snapshot_id = ?1 AND d.source_url = ?2
             LIMIT 1",
            params![snapshot_id, source_url],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| map_sqlite(&error))
}

struct DocumentWrite<'a> {
    version_id: &'a str,
    source_id: &'a str,
    document_id: &'a str,
    content_hash: &'a str,
    source_url: &'a str,
    format: DocumentFormat,
    raw_content: &'a str,
    title: &'a str,
    normalized_content: &'a str,
    chunks: &'a [ChunkDraft],
    ingested_at: &'a str,
}

fn store_document(connection: &Connection, document: &DocumentWrite<'_>) -> Result<(), StoreError> {
    let byte_len = i64::try_from(document.raw_content.len())
        .map_err(|_| integrity("document length out of range"))?;
    connection
        .execute(
            "INSERT INTO document_contents
                (content_hash, raw_content, normalized_content, byte_len, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (content_hash) DO NOTHING",
            params![
                document.content_hash,
                document.raw_content,
                document.normalized_content,
                byte_len,
                document.ingested_at
            ],
        )
        .map_err(|error| map_sqlite(&error))?;
    let inserted = connection
        .execute(
            "INSERT INTO documents
                (id, library_version_id, source_id, source_url, title, format, content_hash, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (id) DO NOTHING",
            params![
                document.document_id,
                document.version_id,
                document.source_id,
                document.source_url,
                document.title,
                document.format.as_str(),
                document.content_hash,
                document.ingested_at
            ],
        )
        .map_err(|error| map_sqlite(&error))?;
    if inserted > 0 {
        insert_chunks(connection, document.document_id, document.chunks)?;
    }
    Ok(())
}

fn insert_chunks(
    connection: &Connection,
    document_id: &str,
    chunks: &[ChunkDraft],
) -> Result<(), StoreError> {
    let mut insert_chunk = connection
        .prepare(
            "INSERT INTO chunks
                (id, document_id, ordinal, heading_path, section_title, content, content_hash, char_len)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(|error| map_sqlite(&error))?;
    let mut insert_fts = connection
        .prepare(
            "INSERT INTO chunks_fts (rowid, heading_path, section_title, search_text)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(|error| map_sqlite(&error))?;
    let mut insert_body_fts = connection
        .prepare("INSERT INTO chunks_body_fts (rowid, body_text) VALUES (?1, ?2)")
        .map_err(|error| map_sqlite(&error))?;
    let mut insert_title_fts = connection
        .prepare("INSERT INTO corpus_titles_fts (title_text, chunk_rowid) VALUES (?1, ?2)")
        .map_err(|error| map_sqlite(&error))?;
    for chunk in chunks {
        let content_hash = sha256_hex(chunk.content.as_bytes());
        let ordinal =
            i64::try_from(chunk.ordinal).map_err(|_| integrity("chunk ordinal out of range"))?;
        let char_len = i64::try_from(chunk.content.chars().count())
            .map_err(|_| integrity("chunk length out of range"))?;
        let chunk_id = stable_id("chk", &[document_id, &ordinal.to_string(), &content_hash]);
        insert_chunk
            .execute(params![
                &chunk_id,
                document_id,
                ordinal,
                &chunk.heading_path,
                &chunk.section_title,
                &chunk.content,
                &content_hash,
                char_len
            ])
            .map_err(|error| map_sqlite(&error))?;
        let rowid = connection.last_insert_rowid();
        let search_text = expand_identifiers(&format!(
            "{}\n{}\n{}",
            chunk.heading_path, chunk.section_title, chunk.content
        ));
        insert_fts
            .execute(params![
                rowid,
                &chunk.heading_path,
                &chunk.section_title,
                &search_text
            ])
            .map_err(|error| map_sqlite(&error))?;
        let body_text = expand_identifiers(&chunk.content);
        insert_body_fts
            .execute(params![rowid, body_text])
            .map_err(|error| map_sqlite(&error))?;
        let mut inserted_titles = std::collections::HashSet::new();
        for title in [&chunk.heading_path, &chunk.section_title] {
            for part in title.split(" > ") {
                let trimmed = part.trim();
                if !trimmed.is_empty() && inserted_titles.insert(trimmed.to_string()) {
                    insert_title_fts
                        .execute(params![expand_identifiers(trimmed), rowid])
                        .map_err(|error| map_sqlite(&error))?;
                }
            }
        }
    }
    Ok(())
}

fn publish_snapshot(
    connection: &Connection,
    version_id: &str,
    current_snapshot_id: Option<&str>,
    document_id: &str,
    source_id: &str,
    now: &str,
) -> Result<String, StoreError> {
    publish_snapshot_documents(
        connection,
        version_id,
        current_snapshot_id,
        source_id,
        &[document_id.to_string()],
        now,
    )
}

fn publish_snapshot_documents(
    connection: &Connection,
    version_id: &str,
    current_snapshot_id: Option<&str>,
    source_id: &str,
    new_document_ids: &[String],
    now: &str,
) -> Result<String, StoreError> {
    let mut document_ids =
        snapshot_document_ids_excluding_source(connection, current_snapshot_id, source_id)?;
    document_ids.extend(new_document_ids.iter().cloned());
    document_ids.sort();
    document_ids.dedup();

    let snapshot_id = compute_snapshot_id(connection, version_id, &document_ids)?;
    let exists: i64 = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM snapshots WHERE id = ?1)",
            params![&snapshot_id],
            |row| row.get(0),
        )
        .map_err(|error| map_sqlite(&error))?;
    if exists == 0 {
        let document_count = i64::try_from(document_ids.len())
            .map_err(|_| integrity("snapshot document count out of range"))?;
        connection
            .execute(
                "INSERT INTO snapshots
                    (id, library_version_id, status, created_at, published_at, document_count)
                 VALUES (?1, ?2, 'ready', ?3, ?3, ?4)",
                params![&snapshot_id, version_id, now, document_count],
            )
            .map_err(|error| map_sqlite(&error))?;
        let mut insert = connection
            .prepare("INSERT INTO snapshot_documents (snapshot_id, document_id) VALUES (?1, ?2)")
            .map_err(|error| map_sqlite(&error))?;
        for id in &document_ids {
            insert
                .execute(params![&snapshot_id, id])
                .map_err(|error| map_sqlite(&error))?;
        }
    }
    connection
        .execute(
            "UPDATE library_versions SET current_snapshot_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![&snapshot_id, now, version_id],
        )
        .map_err(|error| map_sqlite(&error))?;
    Ok(snapshot_id)
}

/// 计算文档内容哈希。
///
/// 哈希同时覆盖文档格式与原始内容，避免同一段字节以不同格式入库时在
/// `document_contents` 中发生键冲突而错误复用规范化结果。
fn document_content_hash(format: DocumentFormat, raw_content: &str) -> String {
    let mut bytes = Vec::with_capacity(format.as_str().len() + 1 + raw_content.len());
    bytes.extend_from_slice(format.as_str().as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(raw_content.as_bytes());
    sha256_hex(&bytes)
}

/// 读取当前快照中除指定来源之外的文档 ID。
///
/// 同一来源的新版本文档发布后，旧修订不应再出现在新快照中，否则最新快照会
/// 同时包含过期内容与当前内容。
fn snapshot_document_ids_excluding_source(
    connection: &Connection,
    snapshot_id: Option<&str>,
    source_id: &str,
) -> Result<Vec<String>, StoreError> {
    let Some(snapshot_id) = snapshot_id else {
        return Ok(Vec::new());
    };
    let mut statement = connection
        .prepare(
            "SELECT sd.document_id FROM snapshot_documents sd
             JOIN documents d ON d.id = sd.document_id
             WHERE sd.snapshot_id = ?1 AND (d.source_id IS NULL OR d.source_id <> ?2)",
        )
        .map_err(|error| map_sqlite(&error))?;
    let rows = statement
        .query_map(params![snapshot_id, source_id], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|error| map_sqlite(&error))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| map_sqlite(&error))
}

fn compute_snapshot_id(
    connection: &Connection,
    version_id: &str,
    document_ids: &[String],
) -> Result<String, StoreError> {
    let mut parts = Vec::with_capacity(document_ids.len() + 1);
    parts.push(version_id.to_string());
    let mut statement = connection
        .prepare("SELECT content_hash FROM documents WHERE id = ?1")
        .map_err(|error| map_sqlite(&error))?;
    for document_id in document_ids {
        let content_hash: String = statement
            .query_row(params![document_id], |row| row.get(0))
            .map_err(|error| map_sqlite(&error))?;
        parts.push(format!("{document_id}:{content_hash}"));
    }
    let refs = parts.iter().map(String::as_str).collect::<Vec<_>>();
    Ok(stable_id("snap", &refs))
}

fn count_chunks(connection: &Connection, document_id: &str) -> Result<usize, StoreError> {
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM chunks WHERE document_id = ?1",
            params![document_id],
            |row| row.get(0),
        )
        .map_err(|error| map_sqlite(&error))?;
    usize::try_from(count).map_err(|_| integrity("chunk count out of range"))
}

fn version_entries(
    connection: &Connection,
    library_id: &str,
) -> Result<Vec<VersionEntry>, StoreError> {
    let mut statement = connection
        .prepare(
            "SELECT version, current_snapshot_id FROM library_versions
             WHERE library_id = ?1 AND current_snapshot_id IS NOT NULL
             ORDER BY version",
        )
        .map_err(|error| map_sqlite(&error))?;
    let rows = statement
        .query_map(params![library_id], |row| {
            Ok(VersionEntry {
                version: row.get(0)?,
                snapshot_id: row.get(1)?,
            })
        })
        .map_err(|error| map_sqlite(&error))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| map_sqlite(&error))
}

fn resolve_snapshot(
    connection: &Connection,
    document_id: &str,
    current_snapshot: Option<&str>,
    requested: Option<&str>,
) -> Result<Option<String>, StoreError> {
    if let Some(snapshot_id) = requested {
        return if is_document_in_snapshot(connection, snapshot_id, document_id)? {
            Ok(Some(snapshot_id.to_string()))
        } else {
            Ok(None)
        };
    }
    if let Some(snapshot_id) = current_snapshot
        && is_document_in_snapshot(connection, snapshot_id, document_id)?
    {
        return Ok(Some(snapshot_id.to_string()));
    }
    connection
        .query_row(
            "SELECT sd.snapshot_id FROM snapshot_documents sd
             JOIN snapshots s ON s.id = sd.snapshot_id
             WHERE sd.document_id = ?1
             ORDER BY COALESCE(s.published_at, s.created_at) DESC, sd.snapshot_id DESC
             LIMIT 1",
            params![document_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| map_sqlite(&error))
}

fn is_document_in_snapshot(
    connection: &Connection,
    snapshot_id: &str,
    document_id: &str,
) -> Result<bool, StoreError> {
    let exists: i64 = connection
        .query_row(
            "SELECT EXISTS (
                SELECT 1 FROM snapshot_documents WHERE snapshot_id = ?1 AND document_id = ?2
             )",
            params![snapshot_id, document_id],
            |row| row.get(0),
        )
        .map_err(|error| map_sqlite(&error))?;
    Ok(exists != 0)
}

fn document_sections(
    connection: &Connection,
    document_id: &str,
) -> Result<Vec<String>, StoreError> {
    let chunks = load_chunks(connection, document_id)?;
    let mut sections: Vec<String> = Vec::new();
    for chunk in chunks {
        if sections.last() != Some(&chunk.heading_path) {
            sections.push(chunk.heading_path);
        }
    }
    Ok(sections)
}

fn load_chunks(connection: &Connection, document_id: &str) -> Result<Vec<StoredChunk>, StoreError> {
    let mut statement = connection
        .prepare(
            "SELECT heading_path, section_title, content FROM chunks
             WHERE document_id = ?1 ORDER BY ordinal",
        )
        .map_err(|error| map_sqlite(&error))?;
    let rows = statement
        .query_map(params![document_id], |row| {
            Ok(StoredChunk {
                heading_path: row.get(0)?,
                section_title: row.get(1)?,
                content: row.get(2)?,
            })
        })
        .map_err(|error| map_sqlite(&error))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| map_sqlite(&error))
}

fn count_rows(connection: &Connection, table: &str) -> Result<usize, StoreError> {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    let count: i64 = connection
        .query_row(&sql, [], |row| row.get(0))
        .map_err(|error| map_sqlite(&error))?;
    usize::try_from(count).map_err(|_| integrity("row count out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sag2agent_core::domain::chunking::ChunkDraft;
    use sag2agent_core::domain::library::Ecosystem;
    use sag2agent_core::ports::repository::{BatchIngestCommand, PreparedDocument};

    #[test]
    fn source_state_updates_preserve_archive_source_format() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(directory.path().join("knowledge.db")).unwrap();
        let library =
            LibraryId::parse(Ecosystem::parse(Ecosystem::CRATES_IO).unwrap(), "example").unwrap();
        let version = ExactVersion::parse("1.0.0").unwrap();
        let source_url = "https://docs.rs/crate/example/1.0.0/download";
        let timestamp = "2026-12-25T00:00:00Z";
        store
            .ingest_batch(&BatchIngestCommand {
                library: library.clone(),
                version: version.clone(),
                source_url: source_url.to_string(),
                documents: vec![PreparedDocument {
                    source_url: "https://docs.rs/example/1.0.0/example/index.html".to_string(),
                    format: DocumentFormat::Html,
                    raw_content: "<main><p>content</p></main>".to_string(),
                    title: "Example".to_string(),
                    normalized_content: "content".to_string(),
                    chunks: vec![ChunkDraft {
                        ordinal: 0,
                        heading_path: "Example".to_string(),
                        section_title: "Example".to_string(),
                        content: "content".to_string(),
                    }],
                    processing_fingerprint: "test-v1".to_string(),
                }],
                etag: Some("\"v1\"".to_string()),
                last_modified: None,
                checked_at: timestamp.to_string(),
                ingested_at: timestamp.to_string(),
            })
            .unwrap();

        store
            .update_source_state(&SourceStateUpdate {
                library,
                version,
                source_url: source_url.to_string(),
                etag: Some("\"v1\"".to_string()),
                last_modified: None,
                checked_at: timestamp.to_string(),
                status: "304".to_string(),
                error: None,
            })
            .unwrap();

        let connection = store.connect().unwrap();
        let format: String = connection
            .query_row(
                "SELECT format FROM sources WHERE url = ?1",
                params![source_url],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, DOCS_RS_ARCHIVE_SOURCE_FORMAT);
    }

    #[test]
    fn source_state_without_new_validators_retains_stored_etag_and_last_modified() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(directory.path().join("knowledge.db")).unwrap();
        let library =
            LibraryId::parse(Ecosystem::parse(Ecosystem::CRATES_IO).unwrap(), "example").unwrap();
        let version = ExactVersion::parse("1.0.0").unwrap();
        let source_url = "https://docs.rs/crate/example/1.0.0/download";
        let first = "2026-12-25T00:00:00Z";
        store
            .update_source_state(&SourceStateUpdate {
                library: library.clone(),
                version: version.clone(),
                source_url: source_url.to_string(),
                etag: Some("\"v1\"".to_string()),
                last_modified: Some("Mon, 25 Dec 2026 00:00:00 GMT".to_string()),
                checked_at: first.to_string(),
                status: "200".to_string(),
                error: None,
            })
            .unwrap();
        store
            .update_source_state(&SourceStateUpdate {
                library: library.clone(),
                version: version.clone(),
                source_url: source_url.to_string(),
                etag: None,
                last_modified: None,
                checked_at: "2026-12-25T00:15:00Z".to_string(),
                status: "200".to_string(),
                error: None,
            })
            .unwrap();
        let state = store
            .source_state(&library, &version, source_url)
            .unwrap()
            .unwrap();
        assert_eq!(state.etag.as_deref(), Some("\"v1\""));
        assert_eq!(
            state.last_modified.as_deref(),
            Some("Mon, 25 Dec 2026 00:00:00 GMT")
        );
    }
}
