//! 运行时端口：时钟与 ID 生成器。

/// 时钟端口。
pub trait Clock: Send + Sync {
    /// 返回当前时间的 RFC 3339 字符串（UTC）。
    fn now(&self) -> String;
}

/// ID 生成器端口。
pub trait IdGenerator: Send + Sync {
    /// 生成带前缀的唯一 ID，例如 `run_...`、`ev_...`。
    fn generate(&self, prefix: &str) -> String;
}
