//! BLAKE3 内容去重表（§2.7）。
//!
//! Phase 1 提供数据结构与持久化；Phase 3 接入探询去重协议与流式哈希调度。

use crate::error::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// 去重表 LRU 上限（§2.7）。
pub const DEDUP_MAX: usize = 10000;

/// 去重表条目值。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DedupRecord {
    /// 文件大小。
    pub size: u64,
    /// 首次记录时间（Unix 秒）。
    pub first_seen: i64,
}

/// BLAKE3 内容去重表（LRU 淘汰，最大 10000 条）。
#[derive(Debug, Default)]
pub struct DedupTable {
    map: HashMap<String, DedupRecord>,
    /// 访问顺序（队尾最新）。
    order: VecDeque<String>,
    path: Option<PathBuf>,
    dirty: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct DedupDisk {
    entries: Vec<(String, DedupRecord)>,
}

impl DedupTable {
    /// 空表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 从 `cache/dedup.json` 加载；损坏则清空重建（§2.7 / 坑 21）。
    pub fn load(path: &Path) -> Self {
        let mut table = DedupTable {
            path: Some(path.to_path_buf()),
            ..Default::default()
        };
        if let Ok(bytes) = std::fs::read(path) {
            match serde_json::from_slice::<DedupDisk>(&bytes) {
                Ok(disk) => {
                    for (k, v) in disk.entries {
                        table.order.push_back(k.clone());
                        table.map.insert(k, v);
                    }
                }
                Err(e) => {
                    tracing::warn!("去重表损坏，清空重建: {e}");
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        table
    }

    /// 是否已存在该内容哈希。
    pub fn contains(&self, hash: &str) -> bool {
        self.map.contains_key(hash)
    }

    /// 记录一个内容哈希（LRU 淘汰）。
    pub fn insert(&mut self, hash: &str, size: u64) {
        if self.map.contains_key(hash) {
            // 提升为最近使用
            self.order.retain(|k| k != hash);
            self.order.push_back(hash.to_string());
            return;
        }
        self.map.insert(
            hash.to_string(),
            DedupRecord {
                size,
                first_seen: chrono::Utc::now().timestamp(),
            },
        );
        self.order.push_back(hash.to_string());
        while self.map.len() > DEDUP_MAX {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            } else {
                break;
            }
        }
        self.dirty = true;
    }

    /// 条目数。
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// 持久化到磁盘（仅在有变更时写）。
    pub fn persist(&mut self) -> Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        if !self.dirty {
            return Ok(());
        }
        let disk = DedupDisk {
            entries: self
                .map
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        };
        let bytes = serde_json::to_vec(&disk)?;
        // 原子写：先写临时文件再 rename
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, &path)?;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_contains() {
        let mut t = DedupTable::new();
        assert!(!t.contains("abc"));
        t.insert("abc", 100);
        assert!(t.contains("abc"));
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn lru_eviction() {
        let mut t = DedupTable::new();
        for i in 0..(DEDUP_MAX + 5) {
            t.insert(&format!("h{i}"), 1);
        }
        assert_eq!(t.len(), DEDUP_MAX);
        // 最早插入的应被淘汰
        assert!(!t.contains("h0"));
        assert!(t.contains(&format!("h{}", DEDUP_MAX + 4)));
    }
}
