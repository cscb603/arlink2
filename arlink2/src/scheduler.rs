//! v2.2: 定时消息调度器。
//!
//! 内存存储 + schedules.json 持久化。每 30 秒检查到期任务，调 send_message 发送。
//! 支持一次性（发送后删除）和每日重复。
//!
//! ### API（由 api.rs 注册）
//! - `POST /api/schedule` — 创建定时任务
//! - `GET /api/schedule` — 列出所有任务
//! - `DELETE /api/schedule/:id` — 删除任务

use std::sync::Arc;
use tokio::sync::RwLock;
use serde::{Deserialize, Serialize};

/// 重复模式。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RepeatMode {
    Once,
    Daily,
}

/// 一个定时发送任务。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledTask {
    /// 唯一 ID（uuid v4）。
    pub id: String,
    /// 发送时间 "HH:MM" 格式（24h）。
    pub at: String,
    /// 目标设备 key。
    pub to: String,
    /// 消息文本。
    pub text: String,
    /// 重复模式。
    pub repeat: RepeatMode,
    /// 是否启用（已禁用的不执行、但保留在列表）。
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 创建时间 Unix 秒。
    pub created_at: i64,
    /// 上次发送日期（YYYY-MM-DD），用于每日重复防重发。
    #[serde(default)]
    pub last_sent_date: String,
}

fn default_enabled() -> bool { true }

/// 定时调度器。
pub struct Scheduler {
    tasks: RwLock<Vec<ScheduledTask>>,
    path: std::path::PathBuf,
}

impl Scheduler {
    /// 创建调度器，从持久化文件加载（若存在）。
    pub async fn new(root: &std::path::Path) -> Self {
        let path = root.join("schedules.json");
        let tasks = match tokio::fs::read_to_string(&path).await {
            Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        Scheduler {
            tasks: RwLock::new(tasks),
            path,
        }
    }

    /// 列出所有任务。
    pub async fn list(&self) -> Vec<ScheduledTask> {
        self.tasks.read().await.clone()
    }

    /// 添加新任务。
    pub async fn add(&self, task: ScheduledTask) {
        let mut w = self.tasks.write().await;
        w.push(task);
        self.persist(&w).await;
    }

    /// 按 ID 删除任务。
    pub async fn remove(&self, id: &str) -> bool {
        let mut w = self.tasks.write().await;
        let before = w.len();
        w.retain(|t| t.id != id);
        let removed = w.len() < before;
        if removed {
            self.persist(&w).await;
        }
        removed
    }

    /// 检查并执行到期任务，返回本次执行了多少条。
    pub async fn tick(&self, state: &Arc<crate::state::AppState>) -> usize {
        let now = chrono::Utc::now();
        let today = now.format("%Y-%m-%d").to_string();
        let hhmm = now.format("%H:%M").to_string();

        let mut to_execute = Vec::new();
        {
            let tasks = self.tasks.read().await;
            for task in tasks.iter() {
                if !task.enabled {
                    continue;
                }
                if task.at != hhmm {
                    continue;
                }
                // 每日重复：同一天已发送过则跳过
                if matches!(task.repeat, RepeatMode::Daily)
                    && task.last_sent_date == today
                {
                    continue;
                }
                to_execute.push(task.clone());
            }
        }

        let mut executed = 0usize;
        let mut to_delete = Vec::new();
        for task in &to_execute {
            if let Err(e) = crate::peer::send_message(state, &task.to, &task.text, None, None).await {
                tracing::warn!("定时消息发送失败 (to={}): {e}", task.to);
            } else {
                executed += 1;
                // 一次性任务发送成功后标记删除
                if matches!(task.repeat, RepeatMode::Once) {
                    to_delete.push(task.id.clone());
                }
                // 更新 last_sent_date
                if matches!(task.repeat, RepeatMode::Daily) {
                    let mut w = self.tasks.write().await;
                    if let Some(t) = w.iter_mut().find(|t| t.id == task.id) {
                        t.last_sent_date = today.clone();
                    }
                    self.persist(&w).await;
                }
            }
        }

        // 一次性任务发送成功后删除
        for id in &to_delete {
            self.remove(id).await;
        }

        executed
    }

    /// 持久化到 JSON 文件。
    async fn persist(&self, tasks: &[ScheduledTask]) {
        if let Ok(s) = serde_json::to_string_pretty(tasks) {
            let _ = tokio::fs::write(&self.path, s).await;
        }
    }

    /// 启动后台调度循环（每 30 秒 tick 一次）。
    pub async fn run_loop(self: Arc<Self>, state: Arc<crate::state::AppState>) {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        // 首次 tick 延迟 5 秒，让系统先完成初始化
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        loop {
            interval.tick().await;
            let count = self.tick(&state).await;
            if count > 0 {
                tracing::info!("定时调度: 本轮执行了 {count} 条消息");
            }
        }
    }
}
