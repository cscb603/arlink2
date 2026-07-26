//! 系统环境快照采集（§5 Phase 3），走 0 级高优管道。
//!
//! 仅在 `snapshot` feature 下编译（依赖 sysinfo）。

use serde_json::{Value, json};

/// 采集本机硬件 / 系统快照。
#[cfg(feature = "snapshot")]
pub fn collect() -> Value {
    use sysinfo::System;
    let mut sys = System::new_all();
    sys.refresh_all();
    json!({
        "hostname": System::host_name().unwrap_or_default(),
        "os_name": System::name().unwrap_or_default(),
        "os_version": System::os_version().unwrap_or_default(),
        "kernel": System::kernel_version().unwrap_or_default(),
        "cpu_count": sys.cpus().len(),
        "cpu_brand": sys.cpus().first().map(|c| c.brand().to_string()).unwrap_or_default(),
        "total_memory_mb": sys.total_memory() / 1024 / 1024,
        "used_memory_mb": sys.used_memory() / 1024 / 1024,
        "arch": std::env::consts::ARCH,
        "timestamp": chrono::Utc::now().timestamp(),
    })
}

/// 无 snapshot feature 时的降级实现。
#[cfg(not(feature = "snapshot"))]
pub fn collect() -> Value {
    json!({
        "os_name": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "note": "snapshot feature 未启用",
        "timestamp": chrono::Utc::now().timestamp(),
    })
}
