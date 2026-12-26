//! SQLite 知识库存储：模式迁移、知识仓储与 `FTS5` 检索索引。

mod index;
mod maintenance;
mod migrations;
mod repository;

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sag2agent_core::error::StoreError;
use sha2::{Digest, Sha256};

pub use maintenance::{CleanOptions, CleanReport, IndexedTarget, StoreDiagnostics};

/// 基于本地 SQLite 文件的知识库存储。
///
/// 只保存数据库文件路径，每次操作创建独立连接，因此可跨线程共享并支持多进程并发访问。
#[derive(Debug, Clone)]
pub struct SqliteStore {
    path: PathBuf,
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
        let store = Self { path };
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
                 PRAGMA busy_timeout = 5000;",
            )
            .map_err(|error| map_sqlite(&error))?;
        Ok(connection)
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
