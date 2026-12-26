//! `read_doc` 用例：按文档 ID 与可选章节读取原始快照中的文档内容。

use crate::domain::retrieval::{QueryStatus, ReadDocRequest, ReadDocResponse};
use crate::error::ReadDocError;
use crate::ports::repository::{KnowledgeRepository, SectionLookup, StoredDocument};

/// 文档读取用例。
pub struct ReadDoc<'a> {
    repository: &'a dyn KnowledgeRepository,
}

impl<'a> ReadDoc<'a> {
    /// 创建文档读取用例。
    #[must_use]
    pub fn new(repository: &'a dyn KnowledgeRepository) -> Self {
        Self { repository }
    }

    /// 读取文档或指定章节。
    ///
    /// 指定 `snapshot_id` 时只读取该快照绑定的文档，避免证据与原文版本错位。
    ///
    /// # Errors
    ///
    /// 文档 ID 为空或持久化失败时返回 [`ReadDocError`]。
    /// 文档或章节不存在属于正常业务结果，通过响应状态 `no_evidence` 表达。
    pub fn execute(&self, request: &ReadDocRequest) -> Result<ReadDocResponse, ReadDocError> {
        let document_id = request.document_id.trim();
        if document_id.is_empty() {
            return Err(ReadDocError::EmptyDocumentId);
        }
        let snapshot_id = request
            .snapshot_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let Some(document) = self.repository.get_document(document_id, snapshot_id)? else {
            let message = match snapshot_id {
                Some(snapshot) => {
                    format!("document '{document_id}' was not found in snapshot '{snapshot}'")
                }
                None => format!("document '{document_id}' was not found"),
            };
            return Ok(not_found_response(
                document_id,
                snapshot_id.map(ToString::to_string),
                message,
            ));
        };

        let section = request
            .section
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        match section {
            None => Ok(success_response(
                &document,
                None,
                document.normalized_content.clone(),
            )),
            Some(section) => match self.repository.find_section_chunks(document_id, section)? {
                SectionLookup::Found(chunks) if !chunks.is_empty() => {
                    let heading_path = chunks[0].heading_path.clone();
                    let content = chunks
                        .iter()
                        .map(|chunk| chunk.content.as_str())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    Ok(success_response(&document, Some(heading_path), content))
                }
                SectionLookup::Found(_) | SectionLookup::NotFound => Ok(ReadDocResponse {
                    status: QueryStatus::NoEvidence,
                    document_id: document.document_id.clone(),
                    snapshot_id: Some(document.snapshot_id.clone()),
                    library: Some(document.library.clone()),
                    version: Some(document.version.clone()),
                    title: Some(document.title.clone()),
                    source_url: Some(document.source_url.clone()),
                    section: None,
                    content: None,
                    sections: document.sections.clone(),
                    message: Some(format!(
                        "section '{section}' was not found in document '{document_id}'; available sections: {available}",
                        available = available_sections(&document),
                    )),
                }),
                SectionLookup::Ambiguous(paths) => Ok(ReadDocResponse {
                    status: QueryStatus::Ambiguous,
                    document_id: document.document_id.clone(),
                    snapshot_id: Some(document.snapshot_id.clone()),
                    library: Some(document.library.clone()),
                    version: Some(document.version.clone()),
                    title: Some(document.title.clone()),
                    source_url: Some(document.source_url.clone()),
                    section: None,
                    content: None,
                    sections: document.sections.clone(),
                    message: Some(format!(
                        "section '{section}' matches multiple heading paths; pass the full heading path from: {}",
                        paths.join(", ")
                    )),
                }),
            },
        }
    }
}

/// 构造成功响应。
fn success_response(
    document: &StoredDocument,
    section: Option<String>,
    content: String,
) -> ReadDocResponse {
    ReadDocResponse {
        status: QueryStatus::Success,
        document_id: document.document_id.clone(),
        snapshot_id: Some(document.snapshot_id.clone()),
        library: Some(document.library.clone()),
        version: Some(document.version.clone()),
        title: Some(document.title.clone()),
        source_url: Some(document.source_url.clone()),
        section,
        content: Some(content),
        sections: document.sections.clone(),
        message: None,
    }
}

/// 返回文档的可用章节列表文本。
fn available_sections(document: &StoredDocument) -> String {
    if document.sections.is_empty() {
        "(none)".to_string()
    } else {
        document.sections.join("; ")
    }
}

/// 构造未找到文档时的响应。
fn not_found_response(
    document_id: &str,
    snapshot_id: Option<String>,
    message: String,
) -> ReadDocResponse {
    ReadDocResponse {
        status: QueryStatus::NoEvidence,
        document_id: document_id.to_string(),
        snapshot_id,
        library: None,
        version: None,
        title: None,
        source_url: None,
        section: None,
        content: None,
        sections: Vec::new(),
        message: Some(message),
    }
}
