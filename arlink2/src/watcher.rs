//! outbox 目录监听：新文件自动送入 1 级发送管道（§5 Phase 2）。
//!
//! 语义：`~/.arlink/outbox/` 是「投递即发送」的 spool 目录——放入文件后自动
//! 发往当前在线对端，发送成功（收到 ACK）后由 peer 层删除源文件。
//!
//! 稳定性处理：写入大文件期间 notify 会连续触发多次事件，这里做 800ms 防抖，
//! 且仅在文件大小连续两次采样不变时才判定「写完」再入队，避免发半截文件。

use crate::pipe::TransferTask;
use crate::state::AppState;
use notify::{RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 防抖静默期：最后一次变更后需静默这么久才判定写完。
const QUIET: Duration = Duration::from_millis(800);

struct Pending {
    last_size: u64,
    last_change: Instant,
}

/// 启动 outbox 监听循环（阻塞直到 shutdown）。
pub async fn run_watcher(state: Arc<AppState>) {
    let outbox = state.dirs.outbox.clone();
    let (tx, rx) = std::sync::mpsc::channel::<PathBuf>();

    // notify 回调在其自有线程执行，仅转发变更路径
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                for p in ev.paths {
                    let _ = tx.send(p);
                }
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("outbox 监听器创建失败: {e}");
                return;
            }
        };
    if let Err(e) = watcher.watch(&outbox, RecursiveMode::NonRecursive) {
        tracing::warn!("outbox 监听启动失败: {e}");
        return;
    }
    tracing::info!("outbox 监听已启动: {outbox:?}");

    let mut pending: HashMap<PathBuf, Pending> = HashMap::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(300));

    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => break,
            _ = ticker.tick() => {
                // 1) 排空 notify 事件，刷新 pending
                while let Ok(path) = rx.try_recv() {
                    if !path.is_file() {
                        continue;
                    }
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    pending
                        .entry(path)
                        .and_modify(|p| {
                            p.last_size = size;
                            p.last_change = Instant::now();
                        })
                        .or_insert(Pending {
                            last_size: size,
                            last_change: Instant::now(),
                        });
                }
                // 2) 检查已静默且大小稳定的文件，入队发送
                let now = Instant::now();
                let ready: Vec<PathBuf> = pending
                    .iter()
                    .filter(|(path, p)| {
                        now.duration_since(p.last_change) >= QUIET
                            && std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) == p.last_size
                    })
                    .map(|(path, _)| path.clone())
                    .collect();
                for path in ready {
                    pending.remove(&path);
                    if !path.is_file() {
                        continue;
                    }
                    let task = TransferTask {
                        path: path.clone(),
                        to: String::new(), // 发给当前在线对端
                        msg_id: None,
                        compress_force: None,
                        delete_after: true, // spool 语义：发送成功后删除
                        force_send: false,
                    };
                    match state.pipes.enqueue(task).await {
                        Ok(()) => tracing::info!("outbox 自动入队: {path:?}"),
                        Err(e) => tracing::warn!("outbox 入队失败: {e}"),
                    }
                }
            }
        }
    }
}
