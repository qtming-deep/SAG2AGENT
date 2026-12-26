//! 核心错误类型。
//!
//! 所有错误都使用明确的枚举表达失败原因，不依赖具体基础设施的错误类型，
//! 由各适配器负责把底层错误映射为核心错误。

use thiserror::Error;

/// 领域值对象校验失败。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DomainError {
    /// 技术生态标识无效。
    #[error("invalid ecosystem '{0}': expected a non-empty lowercase identifier")]
    InvalidEcosystem(String),
    /// 技术库名称无效。
    #[error("invalid library name '{0}': {1}")]
    InvalidLibraryName(String, &'static str),
    /// 版本号无效（MVP 不支持版本范围）。
    #[error("invalid version '{0}': {1}")]
    InvalidVersion(String, &'static str),
    /// 文档格式不受支持。
    #[error("unsupported document format '{0}': expected markdown or html")]
    UnsupportedFormat(String),
}

/// 文档解析失败。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProcessingError {
    /// 文档内容为空。
    #[error("document content is empty")]
    EmptyContent,
    /// 文档内容无效或无法解析。
    #[error("invalid document content: {0}")]
    InvalidContent(String),
}

/// 持久化层错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StoreError {
    /// `SQLite` 操作失败。
    #[error("sqlite error: {0}")]
    Sqlite(String),
    /// 文件系统操作失败。
    #[error("io error: {0}")]
    Io(String),
    /// 数据库迁移失败。
    #[error("migration error: {0}")]
    Migration(String),
    /// 存储数据违反领域不变量。
    #[error("data integrity error: {0}")]
    Integrity(String),
}

/// 检索执行失败。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RetrievalError {
    /// 查询中没有可检索的词项。
    #[error("query has no searchable terms")]
    InvalidQuery,
    /// 检索索引访问失败。
    #[error("retrieval index error: {0}")]
    Index(String),
}

/// 远程或本地决策模型失败。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DecisionError {
    /// 模型服务不可用或请求超时。
    #[error("decision model unavailable: {0}")]
    Unavailable(String),
    /// 模型响应不符合所请求的结构或分值约束。
    #[error("invalid decision model response: {0}")]
    InvalidResponse(String),
    /// 检索预算不足以完成更多判断。
    #[error("decision budget exhausted")]
    BudgetExceeded,
}

/// 文档摄取失败。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IngestError {
    /// 文档内容为空。
    #[error("document content is empty")]
    EmptyDocument,
    /// 文档超过大小上限。
    #[error("document exceeds the maximum size of {max_bytes} bytes (actual: {actual_bytes})")]
    DocumentTooLarge {
        /// 允许的最大字节数。
        max_bytes: usize,
        /// 实际字节数。
        actual_bytes: usize,
    },
    /// 领域值对象校验失败。
    #[error(transparent)]
    Domain(#[from] DomainError),
    /// 文档解析失败。
    #[error(transparent)]
    Processing(#[from] ProcessingError),
    /// 持久化失败。
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// 查询用例的系统级失败。
///
/// 注意：`no_evidence`、`ambiguous` 等属于正常业务结果，通过响应中的 `status`
/// 字段表达，而不是通过本错误返回。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum QueryError {
    /// 查询文本为空。
    #[error("query must not be empty")]
    EmptyQuery,
    /// 查询请求中的库名非法。
    #[error(transparent)]
    InvalidLibrary(#[from] DomainError),
    /// 版本参数非法（例如传入版本范围而非精确版本）。
    #[error(transparent)]
    InvalidVersion(DomainError),
    /// 检索失败。
    #[error(transparent)]
    Retrieval(#[from] RetrievalError),
    /// 持久化失败。
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// 文档读取用例的系统级失败。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReadDocError {
    /// 文档 ID 为空。
    #[error("document_id must not be empty")]
    EmptyDocumentId,
    /// 持久化失败。
    #[error(transparent)]
    Store(#[from] StoreError),
}
