//! 基础设施适配器：文档解析、SQLite 存储与运行时实现。
//!
//! 本 crate 只实现 `sag2agent-core` 定义的端口，不包含业务规则。

pub mod acquisition;
pub mod jev;
pub mod parser;
pub mod runtime;
pub mod sqlite;
