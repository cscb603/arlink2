use thiserror::Error;

#[derive(Error, Debug)]
pub enum CoreError {
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),

    #[error("路径不存在: {0}")]
    PathNotFound(String),

    #[error("权限不足: {0}")]
    PermissionDenied(String),

    #[error("系统错误: {0}")]
    SystemError(String),

    #[error("未知错误")]
    Unknown,
}

pub type Result<T> = std::result::Result<T, anyhow::Error>;
