//! 真实官方注册表多生态采集集成测试（需要网络，默认忽略）。

use sag2agent_core::ports::repository::{
    Bm25Weights, KnowledgeRepository, LibraryLookup, SearchIndex, SearchRequest,
};
use sag2agent_infra::acquisition::AutomaticKnowledgeAcquirer;
use sag2agent_infra::sqlite::SqliteStore;

#[tokio::test]
#[ignore = "network integration test against official npm and PyPI registries"]
async fn npm_and_pypi_exact_version_snapshots_are_retrievable_and_reused() {
    let directory = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(directory.path().join("knowledge.db")).unwrap();
    let acquirer = AutomaticKnowledgeAcquirer::default();

    let npm = acquirer
        .acquire_library(
            &store,
            None,
            Some("npm"),
            Some("zod"),
            Some("3.23.8"),
            "zod schema validation",
        )
        .await
        .expect("npm zod@3.23.8 acquisition should succeed");
    assert_eq!(npm.library.ecosystem.as_str(), "npm");
    assert_eq!(npm.version.as_str(), "3.23.8");
    assert_eq!(
        npm.freshness,
        sag2agent_core::domain::retrieval::Freshness::Verified
    );
    let lookup = store.list_versions(Some("npm"), "zod").unwrap();
    let LibraryLookup::Found { versions, .. } = lookup else {
        panic!("npm zod versions must be indexed");
    };
    assert!(
        versions
            .iter()
            .any(|entry| { entry.version == "3.23.8" && entry.snapshot_id == npm.snapshot_id })
    );

    let search = SearchIndex::search(
        &store,
        &SearchRequest {
            snapshot_id: npm.snapshot_id.clone(),
            match_expression: "validation".to_string(),
            weights: Bm25Weights::default(),
            limit: 10,
        },
    );
    let hits = search.unwrap();
    assert!(!hits.is_empty(), "indexed npm README must be searchable");

    // 同一来源重复获取必须复用同一不可变快照。
    let cached = acquirer
        .acquire_library(
            &store,
            None,
            Some("npm"),
            Some("zod"),
            Some("3.23.8"),
            "zod schema validation",
        )
        .await
        .expect("cached npm snapshot");
    assert_eq!(cached.snapshot_id, npm.snapshot_id);

    let pypi = acquirer
        .acquire_library(
            &store,
            None,
            Some("pypi"),
            Some("fastapi"),
            Some("0.115.0"),
            "fastapi dependency injection",
        )
        .await
        .expect("pypi fastapi@0.115.0 acquisition should succeed");
    assert_eq!(pypi.library.ecosystem.as_str(), "pypi");
    assert_eq!(pypi.version.as_str(), "0.115.0");
    let pypi_hits = SearchIndex::search(
        &store,
        &SearchRequest {
            snapshot_id: pypi.snapshot_id.clone(),
            match_expression: "FastAPI".to_string(),
            weights: Bm25Weights::default(),
            limit: 10,
        },
    )
    .unwrap();
    assert!(
        !pypi_hits.is_empty(),
        "indexed PyPI description must be searchable"
    );

    // 不同生态与版本的快照必须相互隔离。
    let cross_eco_hits = SearchIndex::search(
        &store,
        &SearchRequest {
            snapshot_id: npm.snapshot_id.clone(),
            match_expression: "FastAPI".to_string(),
            weights: Bm25Weights::default(),
            limit: 10,
        },
    )
    .unwrap();
    assert!(
        cross_eco_hits.is_empty(),
        "npm snapshot must not leak PyPI documents"
    );
}
