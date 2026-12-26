//! 文档格式与解析后的结构化文档模型。

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::DomainError;

/// 单份文档允许的最大字节数（5 MiB），用于防止资源耗尽。
pub const MAX_DOCUMENT_BYTES: usize = 5 * 1024 * 1024;

/// 支持的原始文档格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentFormat {
    /// `Markdown` 文档。
    Markdown,
    /// HTML 文档。
    Html,
}

impl DocumentFormat {
    /// 返回契约中使用的格式名称。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Html => "html",
        }
    }

    /// 解析格式名称（`markdown`/`md`、`html`/`htm`，不区分大小写）。
    ///
    /// # Errors
    ///
    /// 当输入不是受支持的格式时返回 [`DomainError::UnsupportedFormat`]。
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "markdown" | "md" => Ok(Self::Markdown),
            "html" | "htm" => Ok(Self::Html),
            _ => Err(DomainError::UnsupportedFormat(raw.to_string())),
        }
    }

    /// 根据文件扩展名推断文档格式。
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "md" | "markdown" => Some(Self::Markdown),
            "html" | "htm" => Some(Self::Html),
            _ => None,
        }
    }
}

/// 待解析的原始文档。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDocument {
    /// 文档的来源地址（本地文件使用 `file://` URL）。
    pub source_url: String,
    /// 原始文档格式。
    pub format: DocumentFormat,
    /// 原始文档内容。
    pub content: String,
    /// 调用方显式指定的标题，优先级最高。
    pub title_hint: Option<String>,
    /// 无法从内容推断标题时使用的兜底标题（通常为文件名）。
    pub fallback_title: String,
}

/// 解析后的结构化文档。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDocument {
    /// 文档标题。
    pub title: String,
    /// 规范化后的完整文档内容（`Markdown`）。
    pub normalized_content: String,
    /// 按标题层级切分出的章节，按文档顺序排列。
    pub sections: Vec<ParsedSection>,
}

/// 按标题层级切分出的文档章节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSection {
    /// 从顶层标题到当前标题的路径，以 ` > ` 连接；前言部分为文档标题。
    pub heading_path: String,
    /// 当前章节的标题；前言部分为文档标题。
    pub section_title: String,
    /// 章节正文（规范化 `Markdown`，不含标题行）。
    pub content: String,
}
