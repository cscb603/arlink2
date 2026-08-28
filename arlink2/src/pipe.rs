//! 三级流量隔离管道 + 队列软硬水位熔断 + 自适应并发信号量（§2.1 / §2.2）。
//!
//! - 0 级控制管道：永久优先，走独立 TCP 帧，不排队，不受此处并发限制。
//! - 1 级发送管道：本模块的任务队列 + 信号量并发控制 + 软/硬水位熔断。
//! - 2 级接收管道：由 peer 接收端的分片落盘 + 64MB 内存兜底实现。
//!
//! 并发模型（§2.2）：信号量总容量固定 8，初始有效并发 4；
//! 「自适应」通过 park/unpark 许可实现——收缩时借走许可停放，扩张时归还，
//! 全程不改变信号量总容量。

use crate::error::ArError;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc};

/// 信号量总容量（最大并发上限，§2.2）。
pub const MAX_CONCURRENT: usize = 8;
/// 初始有效并发。
pub const INITIAL_CONCURRENT: usize = 4;
/// 发送管道软水位（超过仅告警）。
pub const SOFT_LIMIT: usize = 20;
/// 发送管道硬水位（超过拒绝新任务）。
pub const HARD_LIMIT: usize = 50;

/// 一个待发送文件任务（1 级管道）。
#[derive(Debug, Clone)]
pub struct TransferTask {
    /// 待发送文件绝对路径。
    pub path: PathBuf,
    /// 目标设备标识（如 "win"）；为空表示发给当前唯一在线对端。
    pub to: String,
    /// 复用的 msg_id（None 则发送时新建）。
    pub msg_id: Option<String>,
    /// 手动压缩开关覆盖（None 走自适应）。
    pub compress_force: Option<bool>,
    /// 发送成功后是否删除源文件（watcher outbox 用）。
    pub delete_after: bool,
    /// 显式发送（用户拖放/浏览器上传）：绕过内容去重，强制把文件送达对端。
    /// 自动场景（文件夹监控 watcher、AI MCP）保持 false，继续享受去重跳过。
    pub force_send: bool,
}

/// 发送管道队列统计（对外 SSE `queue` 事件）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct QueueStats {
    /// 排队中任务数。
    pub pending: usize,
    /// 传输中任务数。
    pub active: usize,
    /// 已完成任务数。
    pub completed: usize,
}

/// 流量管道管理器。
#[derive(Clone)]
pub struct Pipes {
    /// 1 级发送任务入队端。
    pub task_tx: mpsc::Sender<TransferTask>,
    pending: Arc<AtomicUsize>,
    active: Arc<AtomicUsize>,
    completed: Arc<AtomicUsize>,
    sem: Arc<Semaphore>,
    parked: Arc<Mutex<Vec<OwnedSemaphorePermit>>>,
    shutdown_flag: Arc<AtomicBool>,
}

impl Pipes {
    /// 创建管道管理器，返回 `(Pipes, task_rx)`；task_rx 交给发送调度器消费。
    pub fn new() -> (Self, mpsc::Receiver<TransferTask>) {
        let (task_tx, task_rx) = mpsc::channel::<TransferTask>(1024);
        let pipes = Pipes {
            task_tx,
            pending: Arc::new(AtomicUsize::new(0)),
            active: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(AtomicUsize::new(0)),
            sem: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            parked: Arc::new(Mutex::new(Vec::new())),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
        };
        (pipes, task_rx)
    }

    /// 入队一个发送任务，执行软/硬水位熔断（§2.1）。
    pub async fn enqueue(&self, task: TransferTask) -> Result<(), ArError> {
        if self.shutdown_flag.load(Ordering::Relaxed) {
            return Err(ArError::Other("服务正在关闭".into()));
        }
        let pending = self.pending.load(Ordering::Relaxed);
        if pending >= HARD_LIMIT {
            return Err(ArError::PipeSaturated);
        }
        if pending >= SOFT_LIMIT {
            tracing::warn!("发送管道达到软水位 {pending}/{SOFT_LIMIT}，仍接受但需减速");
        }
        self.pending.fetch_add(1, Ordering::Relaxed);
        if self.task_tx.send(task).await.is_err() {
            self.pending.fetch_sub(1, Ordering::Relaxed);
            return Err(ArError::Other("发送队列已关闭".into()));
        }
        Ok(())
    }

    /// 获取一个并发许可（发送调度器每任务调用一次）。
    pub async fn acquire(&self) -> OwnedSemaphorePermit {
        // 出队 -> 由 pending 转为 active
        self.pending
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            })
            .ok();
        self.active.fetch_add(1, Ordering::Relaxed);
        self.sem
            .clone()
            .acquire_owned()
            .await
            .expect("信号量不应被关闭")
    }

    /// 一个传输任务完成（成功或失败均调用）。
    pub fn finish(&self) {
        self.active
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            })
            .ok();
        self.completed.fetch_add(1, Ordering::Relaxed);
    }

    /// 动态调整有效并发（§2.2）：total 不变，通过停放许可收缩、归还许可扩张。
    pub async fn set_limit(&self, target: usize) {
        let target = target.clamp(1, MAX_CONCURRENT);
        let want_parked = MAX_CONCURRENT - target;
        let mut parked = self.parked.lock().await;
        // 需要更多停放：借走许可（非阻塞，借不到就下次再说）
        while parked.len() < want_parked {
            match self.sem.clone().try_acquire_owned() {
                Ok(p) => parked.push(p),
                Err(_) => break,
            }
        }
        // 需要更少停放：归还许可（drop 即释放）
        while parked.len() > want_parked {
            parked.pop();
        }
    }

    /// 当前队列统计。
    pub fn stats(&self) -> QueueStats {
        QueueStats {
            pending: self.pending.load(Ordering::Relaxed),
            active: self.active.load(Ordering::Relaxed),
            completed: self.completed.load(Ordering::Relaxed),
        }
    }

    /// 关闭管道：停止接受新任务（§2.9）。
    pub fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Relaxed);
    }

    /// 管道是否已关闭。
    pub fn is_shutdown(&self) -> bool {
        self.shutdown_flag.load(Ordering::Relaxed)
    }

    /// 队列中待处理任务数。
    pub fn pending_count(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hard_watermark_rejects() {
        let (pipes, _rx) = Pipes::new();
        // 手动灌满到硬水位
        for _ in 0..HARD_LIMIT {
            let t = TransferTask {
                path: PathBuf::from("/tmp/x"),
                to: String::new(),
                msg_id: None,
                compress_force: None,
                delete_after: false,
                force_send: false,
            };
            pipes.enqueue(t).await.unwrap();
        }
        let t = TransferTask {
                path: PathBuf::from("/tmp/y"),
                to: String::new(),
                msg_id: None,
                compress_force: None,
                delete_after: false,
                force_send: false,
            };
        let r = pipes.enqueue(t).await;
        assert!(matches!(r, Err(ArError::PipeSaturated)));
    }

    #[tokio::test]
    async fn set_limit_parks_permits() {
        let (pipes, _rx) = Pipes::new();
        pipes.set_limit(2).await; // 停放 6 个
        // 应还能取到 2 个许可
        let p1 = pipes.sem.clone().try_acquire_owned();
        let p2 = pipes.sem.clone().try_acquire_owned();
        let p3 = pipes.sem.clone().try_acquire_owned();
        assert!(p1.is_ok() && p2.is_ok());
        assert!(p3.is_err());
        drop((p1, p2));
        pipes.set_limit(8).await; // 归还
        assert!(pipes.sem.clone().try_acquire_owned().is_ok());
    }
}
