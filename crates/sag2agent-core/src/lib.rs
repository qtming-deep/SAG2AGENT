//! SAG2Agent-MCP 核心领域模型、应用用例与端口定义。
//!
//! 本 crate 只包含与具体基础设施无关的业务逻辑：领域值对象、结构感知分块、
//! 检索结果契约、应用用例以及由基础设施实现的端口（trait）。
//! 它不依赖 HTTP、`SQLite` 或任何模型服务实现。

pub mod application;
pub mod domain;
pub mod error;
pub mod ports;
