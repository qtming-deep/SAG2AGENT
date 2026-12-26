//! 文档摄取用例。

use crate::domain::chunking::{ChunkingConfig, chunk_document};
use crate::domain::document::{DocumentFormat, MAX_DOCUMENT_BYTES, RawDocument};
use crate::domain::library::{ExactVersion, LibraryId};
use crate::error::{IngestError, ProcessingError};
use crate::ports::parser::DocumentProcessor;
use crate::ports::repository::{IngestCommand, IngestOutcome, IngestRecord, KnowledgeRepository};
use crate::ports::runtime::Clock;

/// 摄取一份本地文档的请求。
#[derive(Debug, Clone)]
pub struct IngestRequest {
    /// 技术库规范身份。
    pub library: LibraryId,
    /// 精确版本号。
    pub version: ExactVersion,
    /// 文档来源地址。
    pub source_url: String,
    /// 文档格式。
    pub format: DocumentFormat,
    /// 原始文档内容。
    pub raw_content: String,
    /// 可选的显式标题。
    pub title_hint: Option<String>,
    /// 兜底标题（通常为文件名）。
    pub fallback_title: String,
}

/// 文档摄取结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestResult {
    /// 技术库包名。
    pub library: String,
    /// 所属生态。
    pub ecosystem: String,
    /// 精确版本号。
    pub version: String,
    /// 发布（或复用）的知识快照 ID。
    pub snapshot_id: String,
    /// 文档 ID。
    pub document_id: String,
    /// 文档的块数量。
    pub chunk_count: usize,
    /// 发布新快照或复用未变化内容。
    pub outcome: IngestOutcome,
}

/// 文档摄取用例：解析 → 结构感知分块 → 原子持久化与索引。
pub struct IngestDocument<'a> {
    processor: &'a dyn DocumentProcessor,
    repository: &'a dyn KnowledgeRepository,
    clock: &'a dyn Clock,
    chunking: ChunkingConfig,
}

impl<'a> IngestDocument<'a> {
    /// 创建文档摄取用例。
    #[must_use]
    pub fn new(
        processor: &'a dyn DocumentProcessor,
        repository: &'a dyn KnowledgeRepository,
        clock: &'a dyn Clock,
        chunking: ChunkingConfig,
    ) -> Self {
        Self {
            processor,
            repository,
            clock,
            chunking,
        }
    }

    /// 执行文档摄取。
    ///
    /// # Errors
    ///
    /// 当文档内容为空、超过 [`MAX_DOCUMENT_BYTES`]、解析失败或持久化失败时，
    /// 返回 [`IngestError`]。
    pub fn execute(&self, request: IngestRequest) -> Result<IngestResult, IngestError> {
        if request.raw_content.trim().is_empty() {
            return Err(IngestError::EmptyDocument);
        }
        let actual_bytes = request.raw_content.len();
        if actual_bytes > MAX_DOCUMENT_BYTES {
            return Err(IngestError::DocumentTooLarge {
                max_bytes: MAX_DOCUMENT_BYTES,
                actual_bytes,
            });
        }
        let raw_document = RawDocument {
            source_url: request.source_url.clone(),
            format: request.format,
            content: request.raw_content.clone(),
            title_hint: request.title_hint,
            fallback_title: request.fallback_title,
        };
        let parsed = self.processor.process(&raw_document)?;
        let chunks = chunk_document(&parsed, &self.chunking);
        if chunks.is_empty() {
            return Err(IngestError::Processing(ProcessingError::EmptyContent));
        }
        let command = IngestCommand {
            library: request.library.clone(),
            version: request.version.clone(),
            source_url: request.source_url,
            format: request.format,
            raw_content: request.raw_content,
            title: parsed.title,
            normalized_content: parsed.normalized_content,
            chunks,
            processing_fingerprint: self.chunking.fingerprint(),
            ingested_at: self.clock.now(),
        };
        let record: IngestRecord = self.repository.ingest(&command)?;
        Ok(IngestResult {
            library: request.library.name,
            ecosystem: request.library.ecosystem.as_str().to_string(),
            version: request.version.as_str().to_string(),
            snapshot_id: record.snapshot_id,
            document_id: record.document_id,
            chunk_count: record.chunk_count,
            outcome: record.outcome,
        })
    }
}
