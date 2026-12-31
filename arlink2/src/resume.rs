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

/// 清理超过 `max_age_secs` 未活动的 tmp 残留（兜底，§2.6 + v2.5.1 韧性加固）。
///
/// 覆盖范围：
/// 1. `tmp/{msg_id}/meta.json` 续传目录（按 meta.created_at 判定，保留未完成续传）；
/// 2. `tmp/arlink_upload/*` 流式上传中断后的孤儿目录（按文件 mtime 判定，不误删活跃上传）；
/// 3. `tmp/arlink_dirsend_*` 文件夹归档中断后的孤儿目录；
/// 4. `tmp/.box_*.tmp` 离线信箱下载中断后的半成品。
///
/// 所有清理都是「过期才删 + 原子删除」，失败仅记录不 panic，保证进程可自愈。
pub fn cleanup_stale(tmp_root: &Path, max_age_secs: u64) -> usize {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut cleaned = 0usize;

    let Ok(rd) = std::fs::read_dir(tmp_root) else {
        return 0;
    };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        let is_dir = p.is_dir();

        // 1) 断点续传目录
        if is_dir
            && let Some(m) = load_meta(&p)
            && now.saturating_sub(m.created_at as u64) > max_age_secs
        {
            if std::fs::remove_dir_all(&p).is_ok() {
                cleaned += 1;
            }
            continue;
        }

        // 2a) 流式上传孤儿子目录：逐个按 mtime 判定，避免活跃上传被连坐
        if is_dir && name == "arlink_upload" {
            if let Ok(sub) = std::fs::read_dir(&p) {
                for s in sub.flatten() {
                    let sp = s.path();
                    if sp.is_dir()
                        && dir_last_activity(&sp)
                            .is_some_and(|t| now.saturating_sub(t) > max_age_secs)
                        && std::fs::remove_dir_all(&sp).is_ok()
                    {
                        cleaned += 1;
                    }
                }
            }
            continue;
        }

        // 2b) 文件夹归档孤儿目录（tar 打包中断）
        if is_dir
            && name.starts_with("arlink_dirsend_")
            && dir_last_activity(&p).is_some_and(|t| now.saturating_sub(t) > max_age_secs)
        {
            if std::fs::remove_dir_all(&p).is_ok() {
                cleaned += 1;
            }
            continue;
        }

        // 3) 离线信箱下载半成品 .box_*.tmp
        if !is_dir
            && name.starts_with(".box_")
            && name.ends_with(".tmp")
            && file_mtime(&p).is_some_and(|t| now.saturating_sub(t) > max_age_secs)
            && std::fs::remove_file(&p).is_ok()
        {
            cleaned += 1;
        }
    }
    cleaned
}

fn file_mtime(p: &Path) -> Option<u64> {
    std::fs::metadata(p)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// 取目录内最近一次文件/子目录修改时间（用于判定活跃上传，不误删正在写的临时文件）。
fn dir_last_activity(dir: &Path) -> Option<u64> {
    let mut newest = file_mtime(dir)?;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let t = if p.is_dir() {
                dir_last_activity(&p)
            } else {
                file_mtime(&p)
            };
            if let Some(t) = t {
                newest = newest.max(t);
            }
        }
    }
    Some(newest)
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn set_old(p: &std::path::Path, secs: u64) {
        let t = UNIX_EPOCH
            + Duration::from_secs(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    - secs,
            );
        let f = fs::File::open(p).unwrap();
        f.set_modified(t).unwrap();
    }

    #[test]
    fn cleanup_stale_covers_upload_dir_tar_and_box_tmp_without_touching_active() {
        let root =
            std::env::temp_dir().join(format!("arlink_cleanup_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("arlink_upload/old")).unwrap();
        fs::create_dir_all(root.join("arlink_upload/active")).unwrap();
        fs::create_dir_all(root.join("arlink_dirsend_old")).unwrap();
        fs::write(root.join(".box_0123456789abcdef.tmp"), b"partial").unwrap();
        fs::write(root.join("arlink_upload/old/a.bin"), b"x").unwrap();
        fs::write(root.join("arlink_upload/active/b.bin"), b"y").unwrap();
        fs::write(root.join("arlink_dirsend_old/f.tar"), b"z").unwrap();

        set_old(&root.join("arlink_upload/old/a.bin"), 7200);
        set_old(&root.join("arlink_upload/old"), 7200);
        set_old(&root.join(".box_0123456789abcdef.tmp"), 7200);
        set_old(&root.join("arlink_dirsend_old/f.tar"), 7200);
        set_old(&root.join("arlink_dirsend_old"), 7200);

        let n = cleanup_stale(&root, 3600);
        assert_eq!(n, 3, "应清理 3 个过期残留");
        assert!(!root.join("arlink_upload/old").exists());
        assert!(!root.join("arlink_dirsend_old").exists());
        assert!(!root.join(".box_0123456789abcdef.tmp").exists());
        assert!(
            root.join("arlink_upload/active/b.bin").exists(),
            "活跃上传不得误删"
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
