/*
 * Copyright (c) 2026 星TAP实验室
 * Author: 星TAP实验室 <cscb603@qq.com>
 * Description: 通用 Rust 工业级核心库
 */

pub mod error;
#[cfg(feature = "hardware")]
pub mod hardware;
#[cfg(feature = "mcp")]
pub mod mcp;
#[cfg(feature = "io")]
pub mod io;
#[cfg(feature = "mmap")]
pub use io::mmap;
#[cfg(feature = "async")]
pub use io::async_io;
#[cfg(feature = "path")]
pub mod path;
#[cfg(feature = "process")]
pub mod process;
#[cfg(feature = "self_check")]
pub mod self_check;
pub mod shell;
#[cfg(feature = "ui")]
pub mod ui;

pub use error::{CoreError, Result};

/// 初始化全局日志系统
pub fn init_logger() {
    tracing_subscriber::fmt::init();
}
