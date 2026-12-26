//! M2 snapshot, HTTP validator and synchronization lease integration tests.

use sag2agent_core::domain::chunking::ChunkDraft;
use sag2agent_core::domain::document::DocumentFormat;
use sag2agent_core::domain::library::{Ecosystem, ExactVersion, LibraryId};
use sag2agent_core::ports::repository::{
    BatchIngestCommand, IngestOutcome, KnowledgeRepository, PreparedDocument, SearchRequest,
};
use sag2agent_core::ports::retrieval::AsyncSearchIndex;
use sag2agent_infra::sqlite::SqliteStore;

const ARCHIVE_URL: &str = "https://docs.rs/crate/example-crate/1.0.0/download";

fn document(path: &str, title: &str, content: &str) -> PreparedDocument {
    PreparedDocument {
        source_url: format!("https://docs.rs/example-crate/1.0.0/example_crate/{path}"),
        format: DocumentFormat::Html,
        raw_content: format!("<main><h1>{title}</h1><p>{content}</p></main>"),
        title: title.to_string(),
        normalized_content: format!("# {title}\n\n{content}"),
        chunks: vec![ChunkDraft {
            ordinal: 0,
            heading_path: title.to_string(),
            section_title: title.to_string(),
            content: content.to_string(),
        }],
        processing_fingerprint: "test-v1".to_string(),
    }
}

fn command(documents: Vec<PreparedDocument>, checked_at: &str) -> BatchIngestCommand {
    command_from_source(ARCHIVE_URL, documents, checked_at)
}

fn command_from_source(
    source_url: &str,
    documents: Vec<PreparedDocument>,
    checked_at: &str,
) -> BatchIngestCommand {
    BatchIngestCommand {
        library: LibraryId::parse(Ecosystem::parse("crates.io").unwrap(), "example-crate").unwrap(),
        version: ExactVersion::parse("1.0.0").unwrap(),
        source_url: source_url.to_string(),
        documents,
        etag: Some("\"archive-v1\"".to_string()),
        last_modified: Some("Wed, 24 Dec 2026 00:00:00 GMT".to_string()),
        checked_at: checked_at.to_string(),
        ingested_at: checked_at.to_string(),
    }
}

#[tokio::test]
async fn batch_publish_is_atomic_and_keeps_historical_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("knowledge.db")).unwrap();

    let mut invalid = document("first/index.html", "First", "firstbodytoken");
    let invalid_second = PreparedDocument {
        chunks: Vec::new(),
        ..document("second/index.html", "Second", "secondbodytoken")
    };
    assert!(
        store
            .ingest_batch(&command(
                vec![invalid.clone(), invalid_second],
                "2026-12-24T00:00:00Z"
            ))
            .is_err()
    );
    assert_eq!(store.status().unwrap().snapshots, 0);

    let initial = store
        .ingest_batch(&command(
            vec![
                invalid.clone(),
                document("second/index.html", "Second", "secondbodytoken"),
            ],
            "2026-12-24T00:01:00Z",
        ))
        .unwrap();
    assert_eq!(initial.outcome, IngestOutcome::Published);
    assert_eq!(initial.document_count, 2);
    assert_eq!(initial.chunk_count, 2);
    let old_hits = store
        .search(SearchRequest {
            snapshot_id: initial.snapshot_id.clone(),
            match_expression: "\"firstbodytoken\"".to_string(),
            weights: sag2agent_core::ports::repository::Bm25Weights::default(),
            limit: 1,
        })
        .await
        .unwrap();
    let old_first = store
        .get_document(&old_hits[0].document_id, Some(&initial.snapshot_id))
        .unwrap()
        .unwrap();

    invalid = document("first/index.html", "First", "updatedbodytoken");
    let updated = store
        .ingest_batch(&command(
            vec![
                invalid,
                document("second/index.html", "Second", "secondbodytoken"),
            ],
            "2026-12-24T00:02:00Z",
        ))
        .unwrap();
    assert_ne!(updated.snapshot_id, initial.snapshot_id);
    assert_eq!(updated.document_count, 2);
    assert_eq!(store.status().unwrap().snapshots, 2);
    assert!(old_first.normalized_content.contains("firstbodytoken"));

    let lookup = store
        .list_versions(Some("crates.io"), "example-crate")
        .unwrap();
    let sag2agent_core::ports::repository::LibraryLookup::Found { versions, .. } = lookup else {
        panic!("expected an indexed crate version");
    };
    assert_eq!(versions[0].snapshot_id, updated.snapshot_id);
}

#[tokio::test]
async fn identical_pages_from_distinct_sources_keep_source_identity() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("knowledge.db")).unwrap();
    let source_a = "https://mirror-a.example/archive.zip";
    let source_b = "https://mirror-b.example/archive.zip";

    let source_a_snapshot = store
        .ingest_batch(&command_from_source(
            source_a,
            vec![document("shared/index.html", "Shared", "oldbodytoken")],
            "2026-12-24T00:00:00Z",
        ))
        .unwrap();
    let source_a_hit = store
        .search(SearchRequest {
            snapshot_id: source_a_snapshot.snapshot_id,
            match_expression: "\"oldbodytoken\"".to_string(),
            weights: sag2agent_core::ports::repository::Bm25Weights::default(),
            limit: 10,
        })
        .await
        .unwrap()
        .remove(0);

    let both_sources = store
        .ingest_batch(&command_from_source(
            source_b,
            vec![document("shared/index.html", "Shared", "oldbodytoken")],
            "2026-12-24T00:01:00Z",
        ))
        .unwrap();
    assert_eq!(both_sources.document_count, 2);

    let library =
        LibraryId::parse(Ecosystem::parse("crates.io").unwrap(), "example-crate").unwrap();
    let version = ExactVersion::parse("1.0.0").unwrap();
    assert!(
        store
            .source_state(&library, &version, source_b)
            .unwrap()
            .unwrap()
            .indexed,
        "each source must be recognized as indexed even when its page content is identical"
    );

    let source_b_replacement = store
        .ingest_batch(&command_from_source(
            source_b,
            vec![document("shared/index.html", "Shared", "newbodytoken")],
            "2026-12-24T00:02:00Z",
        ))
        .unwrap();
    assert_eq!(source_b_replacement.document_count, 2);
    let old_hits = store
        .search(SearchRequest {
            snapshot_id: source_b_replacement.snapshot_id.clone(),
            match_expression: "\"oldbodytoken\"".to_string(),
            weights: sag2agent_core::ports::repository::Bm25Weights::default(),
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(old_hits.len(), 1);
    assert_eq!(old_hits[0].document_id, source_a_hit.document_id);
    let new_hits = store
        .search(SearchRequest {
            snapshot_id: source_b_replacement.snapshot_id,
            match_expression: "\"newbodytoken\"".to_string(),
            weights: sag2agent_core::ports::repository::Bm25Weights::default(),
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(new_hits.len(), 1);
    assert_ne!(new_hits[0].document_id, source_a_hit.document_id);
}

#[tokio::test]
async fn source_validators_body_statistics_and_cross_process_lease_are_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("knowledge.db")).unwrap();
    let result = store
        .ingest_batch(&command(
            vec![document(
                "runtime/index.html",
                "HeadingOnlyToken",
                "bodytoken appears in this body",
            )],
            "2026-12-24T00:00:00Z",
        ))
        .unwrap();

    let library =
        LibraryId::parse(Ecosystem::parse("crates.io").unwrap(), "example-crate").unwrap();
    let version = ExactVersion::parse("1.0.0").unwrap();
    let state = store
        .source_state(&library, &version, ARCHIVE_URL)
        .unwrap()
        .unwrap();
    assert!(state.indexed);
    assert_eq!(state.etag.as_deref(), Some("\"archive-v1\""));
    assert_eq!(state.last_status.as_deref(), Some("ok"));

    let term_stats = store
        .term_statistics(
            result.snapshot_id.clone(),
            vec!["headingonlytoken".to_string(), "bodytoken".to_string()],
        )
        .await
        .unwrap();
    assert_eq!(term_stats[0].document_frequency, 0);
    assert_eq!(term_stats[1].document_frequency, 1);
    assert_eq!(term_stats[1].document_count, 1);

    assert!(
        store
            .try_acquire_sync_lease(
                ARCHIVE_URL,
                "owner-a",
                "2026-12-24T00:00:00Z",
                "2026-12-24T00:05:00Z",
            )
            .unwrap()
    );
    assert!(
        !store
            .try_acquire_sync_lease(
                ARCHIVE_URL,
                "owner-b",
                "2026-12-24T00:01:00Z",
                "2026-12-24T00:06:00Z",
            )
            .unwrap()
    );
    store.release_sync_lease(ARCHIVE_URL, "owner-b").unwrap();
    assert!(
        !store
            .try_acquire_sync_lease(
                ARCHIVE_URL,
                "owner-b",
                "2026-12-24T00:02:00Z",
                "2026-12-24T00:07:00Z",
            )
            .unwrap()
    );
    store.release_sync_lease(ARCHIVE_URL, "owner-a").unwrap();
    assert!(
        store
            .try_acquire_sync_lease(
                ARCHIVE_URL,
                "owner-b",
                "2026-12-24T00:02:00Z",
                "2026-12-24T00:07:00Z",
            )
            .unwrap()
    );
}
