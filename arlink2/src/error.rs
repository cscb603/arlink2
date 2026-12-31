//! 统一错误枚举（§5）。
//!
//! 内部可失败函数统一使用 `anyhow::Result`（通过 `crate::Result` 别名）；
//! 需要结构化对外语义时使用 [`ArError`]。

use thiserror::Error;

/// ARLink 领域错误枚举。
#[derive(Error, Debug)]
pub enum ArError {
    /// IO 错误。
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),

    /// 帧解析错误。
    #[error("帧解析错误: {0}")]
    Frame(String),

    /// Token 鉴权失败。
    #[error("Token 鉴权失败")]
    Unauthorized,

    /// BLAKE3 完整性校验失败。
    #[error("完整性校验失败: 期望 {expected}, 实际 {actual}")]
    IntegrityMismatch {
        /// 期望哈希。
        expected: String,
        /// 实际哈希。
        actual: String,
    },

    /// 管道水位熔断，拒绝新任务。
    #[error("发送管道已满（硬水位熔断），拒绝新任务")]
    PipeSaturated,

    /// 未找到对等设备。
    #[error("未找到对等设备: {0}")]
    PeerNotFound(String),

    /// 序列化 / 反序列化错误。
    #[error("序列化错误: {0}")]
    Serde(#[from] serde_json::Error),

    /// 其他错误。
    #[error("{0}")]
    Other(String),
}

/// 内部统一 Result（anyhow）。
pub type Result<T> = anyhow::Result<T>;
