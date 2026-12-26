//! SQLite 知识库存储：模式迁移、知识仓储与 `FTS5` 检索索引。

mod index;
mod maintenance;
mod migrations;
mod repository;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::{Connection, OpenFlags};
use sag2agent_core::error::StoreError;
use sha2::{Digest, Sha256};

pub use maintenance::{CleanOptions, CleanReport, IndexedTarget, StoreDiagnostics};

/// 基于本地 SQLite 文件的知识库存储。
///
/// 写操作使用独立连接，只读查询共享一个受互斥锁保护的热连接，
/// 以复用 SQLite 页缓存与 FTS5 索引页；WAL 模式保证跨进程并发安全。
#[derive(Debug, Clone)]
pub struct SqliteStore {
    path: PathBuf,
    reader: Arc<OnceLock<Mutex<Connection>>>,
}

impl SqliteStore {
    /// 打开或创建知识库数据库，并执行尚未应用的迁移。
    ///
    /// # Errors
    ///
    /// 目录创建失败、数据库打开失败或迁移失败时返回 [`StoreError`]。
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let path = path.into();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                StoreError::Io(format!(
                    "failed to create data directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let store = Self {
            path,
            reader: Arc::new(OnceLock::new()),
        };
        let mut connection = store.connect()?;
        migrations::apply(&mut connection)?;
        Ok(store)
    }

    /// 返回数据库文件路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 创建配置了并发与一致性参数的连接。
    pub(crate) fn connect(&self) -> Result<Connection, StoreError> {
        let connection = Connection::open(&self.path).map_err(|error| map_sqlite(&error))?;
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;\n\
                 PRAGMA synchronous = NORMAL;\n\
                 PRAGMA foreign_keys = ON;\n\
                 PRAGMA busy_timeout = 5000;\n\
                 PRAGMA mmap_size = 268435456;\n\
                 PRAGMA cache_size = -8192;\n\
                 PRAGMA temp_store = MEMORY;",
            )
            .map_err(|error| map_sqlite(&error))?;
        Ok(connection)
    }

    /// 获取共享的只读热连接，复用页缓存与 FTS5 索引页。
    ///
    /// 只读连接由互斥锁串行化，避免并发使用同一 `Connection`；
    /// 写操作仍通过 [`Self::connect`] 获取独立连接，遵循 WAL 多进程语义。
    pub(crate) fn with_read_connection<T>(
        &self,
        action: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        if self.reader.get().is_none() {
            let connection = Connection::open_with_flags(
                &self.path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|error| map_sqlite(&error))?;
            connection
                .execute_batch(
                    "PRAGMA busy_timeout = 5000;\n\
                     PRAGMA mmap_size = 268435456;\n\
                     PRAGMA cache_size = -8192;\n\
                     PRAGMA temp_store = MEMORY;",
                )
                .map_err(|error| map_sqlite(&error))?;
            let _ = self.reader.set(Mutex::new(connection));
        }
        let reader = self.reader.get().expect("reader initialized");
        let guard = reader.lock().map_err(|error| {
            StoreError::Sqlite(format!("read connection lock poisoned: {error}"))
        })?;
        action(&guard)
    }
}

pub(crate) fn map_sqlite(error: &rusqlite::Error) -> StoreError {
    StoreError::Sqlite(error.to_string())
}

pub(crate) fn integrity(message: &str) -> StoreError {
    StoreError::Integrity(message.to_string())
}

/// 计算输入字节的 SHA-256 十六进制摘要。
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(64);
    for byte in &digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// 基于前缀与有序分段生成稳定短 ID（SHA-256 前 24 个十六进制字符）。
pub(crate) fn stable_id(prefix: &str, parts: &[&str]) -> String {
    let mut input = String::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            input.push('\0');
        }
        input.push_str(part);
    }
    let digest = sha256_hex(input.as_bytes());
    format!("{prefix}_{}", &digest[..24])
}
