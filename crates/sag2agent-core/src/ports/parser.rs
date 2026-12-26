//! 文档处理器端口。

use crate::domain::document::{ParsedDocument, RawDocument};
use crate::error::ProcessingError;

/// 文档处理器端口：将原始文档解析为带标题层级的结构化章节。
pub trait DocumentProcessor: Send + Sync {
    /// 解析原始文档。
    ///
    /// # Errors
    ///
    /// 当文档内容为空或无法解析时返回 [`ProcessingError`]。
    fn process(&self, document: &RawDocument) -> Result<ParsedDocument, ProcessingError>;
}
