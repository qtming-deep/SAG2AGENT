//! 运行时端口实现：系统时钟与 UUID 标识生成器。

use chrono::{SecondsFormat, Utc};
use sag2agent_core::ports::runtime::{Clock, IdGenerator};
use uuid::Uuid;

/// 基于系统 UTC 时钟的实现。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> String {
        Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
    }
}

/// 基于 UUID v4 的标识生成器。
#[derive(Debug, Clone, Copy, Default)]
pub struct UuidIdGenerator;

impl IdGenerator for UuidIdGenerator {
    fn generate(&self, prefix: &str) -> String {
        format!("{prefix}_{}", Uuid::new_v4().simple())
    }
}
