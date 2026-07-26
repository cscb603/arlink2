//! 断点续传 meta 读写（§2.6）。
//!
//! `tmp/{msg_id}/meta.json` 持久化已接收分片，传输中断 / 进程重启后
//! 扫描续传，仅恢复缺失分片，不重传全部。

use crate::error::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// 单个未完成传输的持久化元信息。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ResumeMeta {
    /// 传输 msg_id。
    pub msg_id: String,
    /// 清洗后文件名。
    pub filename: String,
    /// 文件总字节数。
    pub size: u64,
    /// 总分片数。
    pub total_chunks: u32,
    /// 文件 BLAKE3 哈希（hex），用于跨重启关联续传。
    pub blake3: String,
    /// 发送端设备标识（本机作为接收端时回溯对端）。
    pub from_device: String,
    /// 已成功接收的分片索引。
    pub received_chunks: Vec<u32>,
    /// 创建 Unix 秒（用于过期清理）。
    pub created_at: i64,
}

impl ResumeMeta {
    /// 缺失的分片索引（升序）。
    pub fn missing(&self) -> Vec<u32> {
        let got: HashSet<u32> = self.received_chunks.iter().cloned().collect();
        (0..self.total_chunks)
            .filter(|i| !got.contains(i))
            .collect()
    }

    /// 是否已全部接收。
    pub fn is_complete(&self) -> bool {
        self.received_chunks.len() as u32 >= self.total_chunks
    }

    /// 同步原子写 meta.json（非 async 上下文）。
    pub fn save(&self, tmp_dir: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self)?;
        let tmp = tmp_dir.join("meta.json.tmp");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, tmp_dir.join("meta.json"))?;
        Ok(())
    }

    /// 异步原子写（async 上下文使用）。
    pub async fn save_async(&self, tmp_dir: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self)?;
        let tmp = tmp_dir.join("meta.json.tmp");
        tokio::fs::write(&tmp, &bytes).await?;
        tokio::fs::rename(&tmp, tmp_dir.join("meta.json")).await?;
        Ok(())
    }
}

/// 读取某 tmp 子目录的 meta（损坏 / 缺失返回 None）。
pub fn load_meta(tmp_dir: &Path) -> Option<ResumeMeta> {
    let p = tmp_dir.join("meta.json");
    std::fs::read(&p)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// 扫描 tmp 根，返回所有未完成的续传任务。
pub fn scan_incomplete(tmp_root: &Path) -> Vec<ResumeMeta> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(tmp_root) {
        for e in rd.flatten() {
            if let Some(m) = load_meta(&e.path())
                && !m.is_complete()
            {
                out.push(m);
            }
        }
    }
    out
}

/// 按 BLAKE3 哈希在 tmp 根查找续传 meta（跨重启关联续传）。
pub fn find_meta_by_blake3(tmp_root: &Path, hash: &str) -> Option<ResumeMeta> {
    if let Ok(rd) = std::fs::read_dir(tmp_root) {
        for e in rd.flatten() {
            if let Some(m) = load_meta(&e.path())
                && m.blake3 == hash
            {
                return Some(m);
            }
        }
    }
    None
}

/// 清理创建超过 `max_age_secs` 的 tmp 目录（兜底，§2.6）。
pub fn cleanup_stale(tmp_root: &Path, max_age_secs: u64) -> usize {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut cleaned = 0;
    if let Ok(rd) = std::fs::read_dir(tmp_root) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            if let Some(m) = load_meta(&p)
                && now.saturating_sub(m.created_at as u64) > max_age_secs
            {
                let _ = std::fs::remove_dir_all(&p);
                cleaned += 1;
            }
        }
    }
    cleaned
}
