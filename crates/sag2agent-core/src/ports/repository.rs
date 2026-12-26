//! 知识库持久化与全文索引端口。

use crate::domain::chunking::ChunkDraft;
use crate::domain::document::DocumentFormat;
use crate::domain::library::{ExactVersion, LibraryId};
use crate::domain::retrieval::{QueryStatus, RetrievalMode};
use crate::error::StoreError;

/// 摄取一份文档的完整命令（解析与分块已完成）。
#[derive(Debug, Clone)]
pub struct IngestCommand {
    /// 技术库规范身份。
    pub library: LibraryId,
    /// 精确版本号。
    pub version: ExactVersion,
    /// 文档来源地址。
    pub source_url: String,
    /// 原始文档格式。
    pub format: DocumentFormat,
    /// 原始文档内容。
    pub raw_content: String,
    /// 解析得到的文档标题。
    pub title: String,
    /// 规范化后的完整文档内容。
    pub normalized_content: String,
    /// 已切分好的证据块。
    pub chunks: Vec<ChunkDraft>,
    /// 解析与分块策略指纹，参与文档身份计算以避免复用过期索引。
    pub processing_fingerprint: String,
    /// 摄取时间（RFC 3339 UTC）。
    pub ingested_at: String,
}

/// 已解析并完成分块、等待批量发布的一份来源文档。
#[derive(Debug, Clone)]
pub struct PreparedDocument {
    /// 文档来源地址（用于证据溯源）。
    pub source_url: String,
    /// 原始文档格式。
    pub format: DocumentFormat,
    /// 原始内容。
    pub raw_content: String,
    /// 解析得到的标题。
    pub title: String,
    /// 规范化后的完整内容。
    pub normalized_content: String,
    /// 已切分好的证据块。
    pub chunks: Vec<ChunkDraft>,
    /// 解析与分块策略指纹。
    pub processing_fingerprint: String,
}

/// 完整采集来源的一组文档；仓储必须在一个事务中发布全部文档与单一快照。
#[derive(Debug, Clone)]
pub struct BatchIngestCommand {
    /// 技术库规范身份。
    pub library: LibraryId,
    /// 精确版本。
    pub version: ExactVersion,
    /// 稳定的采集入口 URL（不是单个 HTML 页面 URL）。
    pub source_url: String,
    /// 完整解析结果；为空时拒绝发布。
    pub documents: Vec<PreparedDocument>,
    /// HTTP `ETag` 验证器。
    pub etag: Option<String>,
    /// HTTP Last-Modified 验证器。
    pub last_modified: Option<String>,
    /// 来源最后检查时间（RFC 3339 UTC）。
    pub checked_at: String,
    /// 写入时间（RFC 3339 UTC）。
    pub ingested_at: String,
}

/// 批量采集原子发布结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchIngestRecord {
    /// 发布（或复用）的快照 ID。
    pub snapshot_id: String,
    /// 快照中的文档数。
    pub document_count: usize,
    /// 快照中的块数。
    pub chunk_count: usize,
    /// 是否建立了新快照。
    pub outcome: IngestOutcome,
}

/// 来源校验器与最新状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceState {
    /// `ETag` 验证器。
    pub etag: Option<String>,
    /// Last-Modified 验证器。
    pub last_modified: Option<String>,
    /// 最近一次校验时间。
    pub last_checked_at: Option<String>,
    /// 最近一次 HTTP 校验状态。
    pub last_status: Option<String>,
    /// 最近一次失败原因（已去除敏感头信息）。
    pub last_error: Option<String>,
    /// 当前版本是否存在该来源的已发布文档。
    pub indexed: bool,
}

/// 单次来源验证或同步操作要写入的状态。
#[derive(Debug, Clone)]
pub struct SourceStateUpdate {
    /// 技术库身份。
    pub library: LibraryId,
    /// 精确版本。
    pub version: ExactVersion,
    /// 稳定的来源入口 URL。
    pub source_url: String,
    /// 新的 `ETag` 验证器；`None` 会保留已有值，空字符串表示清除。
    pub etag: Option<String>,
    /// 新的 Last-Modified 验证器；`None` 会保留已有值，空字符串表示清除。
    pub last_modified: Option<String>,
    /// 最近检查时间（RFC 3339 UTC）。
    pub checked_at: String,
    /// 结果状态标签。
    pub status: String,
    /// 已净化的错误说明。
    pub error: Option<String>,
}

/// 摄取是发布了新快照还是复用了未变化的内容。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    /// 文档内容或结构发生变化，已发布新快照。
    Published,
    /// 当前快照已包含内容完全一致的文档，未重新索引。
    Unchanged,
}

/// 摄取结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestRecord {
    /// 发布（或复用）的快照 ID。
    pub snapshot_id: String,
    /// 文档 ID。
    pub document_id: String,
    /// 文档当前的块数量。
    pub chunk_count: usize,
    /// 摄取结果类型。
    pub outcome: IngestOutcome,
}

/// 已发布快照的版本条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionEntry {
    /// 精确版本号。
    pub version: String,
    /// 该版本当前发布的快照 ID。
    pub snapshot_id: String,
}

/// 按包名查找技术库的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryLookup {
    /// 唯一匹配到一个技术库。
    Found {
        /// 技术库内部 ID。
        library_id: String,
        /// 所属生态。
        ecosystem: String,
        /// 已发布的版本列表。
        versions: Vec<VersionEntry>,
    },
    /// 本地知识库中不存在该技术库。
    NotFound,
    /// 同名技术库存在于多个生态，需要调用方指定生态。
    Ambiguous {
        /// 出现同名库的生态列表。
        ecosystems: Vec<String>,
    },
}

/// 一条检索运行的记录。
#[derive(Debug, Clone)]
pub struct RetrievalRecord {
    /// 检索运行 ID。
    pub id: String,
    /// 用户查询文本。
    pub query: String,
    /// 请求的库名（原始输入）。
    pub library_name: Option<String>,
    /// 请求的版本（原始输入）。
    pub requested_version: Option<String>,
    /// 解析到的技术库内部 ID。
    pub resolved_library: Option<String>,
    /// 解析到的版本。
    pub resolved_version: Option<String>,
    /// 解析到的知识快照 ID。
    pub resolved_snapshot_id: Option<String>,
    /// 检索模式。
    pub retrieval_mode: RetrievalMode,
    /// 查询结果状态。
    pub status: QueryStatus,
    /// 证据引用列表。
    pub evidence: Vec<EvidenceRecord>,
    /// 创建时间（RFC 3339 UTC）。
    pub created_at: String,
}

/// 证据引用记录，指向具体知识快照中的块。
#[derive(Debug, Clone)]
pub struct EvidenceRecord {
    /// 证据 ID。
    pub id: String,
    /// 知识快照 ID。
    pub snapshot_id: String,
    /// 文档 ID。
    pub document_id: String,
    /// 块 ID。
    pub chunk_id: String,
    /// 相关性排名，从 0 开始。
    pub rank: usize,
    /// 相关性分数。
    pub score: f64,
}

/// 读取到的文档元数据与内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredDocument {
    /// 文档 ID。
    pub document_id: String,
    /// 文档被读取时绑定的知识快照 ID。
    pub snapshot_id: String,
    /// 技术库包名。
    pub library: String,
    /// 精确版本号。
    pub version: String,
    /// 文档标题。
    pub title: String,
    /// 来源地址。
    pub source_url: String,
    /// 规范化后的完整文档内容。
    pub normalized_content: String,
    /// 文档内按顺序去重的章节标题路径列表。
    pub sections: Vec<String>,
}

/// 读取到的章节块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredChunk {
    /// 标题路径。
    pub heading_path: String,
    /// 章节标题。
    pub section_title: String,
    /// 块内容。
    pub content: String,
}

/// 知识库统计信息。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnowledgeStatus {
    /// 技术库数量。
    pub libraries: usize,
    /// 版本数量。
    pub versions: usize,
    /// 快照数量。
    pub snapshots: usize,
    /// 文档数量。
    pub documents: usize,
    /// 块数量。
    pub chunks: usize,
    /// 检索运行数量。
    pub retrieval_runs: usize,
}

/// 按标题查找章节块的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SectionLookup {
    /// 唯一定位到一个标题路径的块（按原始顺序排列）。
    Found(Vec<StoredChunk>),
    /// 未匹配到任何标题路径或标题。
    NotFound,
    /// 同名标题出现在多个不同标题路径下，候选完整标题路径如下。
    Ambiguous(Vec<String>),
}

/// 知识库持久化端口。
pub trait KnowledgeRepository: Send + Sync {
    /// 摄取文档：创建或复用库与版本、按内容哈希去重、写入文档与块，并按需原子发布新快照。
    ///
    /// 未变化的内容不得重新写入索引；失败时不得破坏当前有效快照。
    ///
    /// # Errors
    ///
    /// 存储操作失败或数据违反不变量时返回 [`StoreError`]。
    fn ingest(&self, command: &IngestCommand) -> Result<IngestRecord, StoreError>;

    /// 批量摄取并在单个事务中原子发布完整来源快照。
    ///
    /// # Errors
    ///
    /// 解析结果为空、存储失败或数据违反不变量时返回 [`StoreError`]。
    fn ingest_batch(&self, command: &BatchIngestCommand) -> Result<BatchIngestRecord, StoreError>;

    /// 读取指定库版本和采集入口的 HTTP 校验器及本地索引状态。
    ///
    /// # Errors
    ///
    /// 存储操作失败时返回 [`StoreError`]。
    fn source_state(
        &self,
        library: &LibraryId,
        version: &ExactVersion,
        source_url: &str,
    ) -> Result<Option<SourceState>, StoreError>;

    /// 更新来源检查状态；304 响应应保留调用方传入的已有验证器。
    ///
    /// # Errors
    ///
    /// 存储操作失败时返回 [`StoreError`]。
    fn update_source_state(&self, update: &SourceStateUpdate) -> Result<(), StoreError>;

    /// 以数据库事务获取跨进程单飞同步租约。
    ///
    /// # Errors
    ///
    /// 数据库无法读取或写入租约时返回 [`StoreError`]。
    fn try_acquire_sync_lease(
        &self,
        key: &str,
        owner: &str,
        now: &str,
        expires_at: &str,
    ) -> Result<bool, StoreError>;

    /// 仅由租约所有者释放同步租约。
    ///
    /// # Errors
    ///
    /// 数据库无法删除租约时返回 [`StoreError`]。
    fn release_sync_lease(&self, key: &str, owner: &str) -> Result<(), StoreError>;

    /// 按包名查找技术库及其已发布版本；`ecosystem` 为 `Some` 时限定生态。
    ///
    /// # Errors
    ///
    /// 存储操作失败时返回 [`StoreError`]。
    fn list_versions(
        &self,
        ecosystem: Option<&str>,
        library_name: &str,
    ) -> Result<LibraryLookup, StoreError>;

    /// 记录一次检索运行及其证据引用。
    ///
    /// # Errors
    ///
    /// 存储操作失败时返回 [`StoreError`]。
    fn record_retrieval(&self, record: &RetrievalRecord) -> Result<(), StoreError>;

    /// 读取文档；`snapshot_id` 为 `Some` 时必须校验该快照绑定了此文档。
    ///
    /// # Errors
    ///
    /// 存储操作失败时返回 [`StoreError`]。
    fn get_document(
        &self,
        document_id: &str,
        snapshot_id: Option<&str>,
    ) -> Result<Option<StoredDocument>, StoreError>;

    /// 查找文档内匹配指定章节的块（先按完整标题路径、再按短标题匹配，均不区分 Unicode 大小写）。
    ///
    /// 若短标题命中多个不同标题路径，返回 [`SectionLookup::Ambiguous`] 而不是合并内容。
    ///
    /// # Errors
    ///
    /// 存储操作失败时返回 [`StoreError`]。
    fn find_section_chunks(
        &self,
        document_id: &str,
        section: &str,
    ) -> Result<SectionLookup, StoreError>;

    /// 返回知识库统计信息。
    ///
    /// # Errors
    ///
    /// 存储操作失败时返回 [`StoreError`]。
    fn status(&self) -> Result<KnowledgeStatus, StoreError>;
}

/// `BM25` 字段权重：标题路径、章节标题、正文检索文本。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bm25Weights {
    /// 标题路径列权重。
    pub heading_path: f64,
    /// 章节标题列权重。
    pub section_title: f64,
    /// 正文检索文本列权重。
    pub search_text: f64,
}

impl Default for Bm25Weights {
    fn default() -> Self {
        Self {
            heading_path: 2.0,
            section_title: 3.0,
            search_text: 1.0,
        }
    }
}

/// 全文索引检索请求。
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRequest {
    /// 限定检索的知识快照 ID。
    pub snapshot_id: String,
    /// `FTS5` 匹配表达式（由检索层构造）。
    pub match_expression: String,
    /// 字段权重。
    pub weights: Bm25Weights,
    /// 最多返回的命中数量。
    pub limit: usize,
}

/// 全文索引命中。
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// 块 ID。
    pub chunk_id: String,
    /// 文档 ID。
    pub document_id: String,
    /// 所属知识快照 ID。
    pub snapshot_id: String,
    /// 标题路径。
    pub heading_path: String,
    /// 章节标题。
    pub section_title: String,
    /// 来源地址。
    pub source_url: String,
    /// 块内容。
    pub content: String,
    /// 相关性分数（越大越相关）。
    pub score: f64,
}

/// 全文索引端口。
pub trait SearchIndex: Send + Sync {
    /// 在指定快照内执行全文检索，按相关性从高到低返回命中。
    ///
    /// # Errors
    ///
    /// 索引访问失败时返回 [`StoreError`]。
    fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>, StoreError>;
}
