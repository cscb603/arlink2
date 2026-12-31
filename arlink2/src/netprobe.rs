//! WiFi 双向测速探针 + 滑动带宽窗口 + 自适应并发（§2.0 / §2.2）。
//!
//! 说明：白皮书 §4 原列 `statrs` 仅用于求均值，属重依赖低收益，本实现以
//! 标准库 `VecDeque` 手写滑动窗口替代（遵循「抓大头 / 低依赖」原则）。

use serde::Serialize;
use std::collections::VecDeque;

/// 滑动窗口容量：最近 10 次测速（§2.0）。
const WINDOW: usize = 10;

/// 单次传输参数（由当前带宽推导）。
#[derive(Debug, Clone, Copy)]
pub struct TransferCfg {
    /// 单次从信号量获取的并发许可数。
    pub permits: usize,
    /// 分片发送间隔（毫秒），低速拉长。
    pub chunk_interval_ms: u64,
    /// 是否强制文本压缩。
    pub force_compress: bool,
}

/// 对外测速快照（`GET /api/network/speed`）。
#[derive(Debug, Clone, Serialize)]
pub struct SpeedSnapshot {
    /// 平均上行 MB/s。
    pub up_mbps: f64,
    /// 平均下行 MB/s。
    pub down_mbps: f64,
    /// 平均 RTT 毫秒。
    pub rtt_ms: f64,
    /// 推荐并发数。
    pub recommended_concurrency: usize,
    /// 是否建议强制压缩。
    pub force_compress: bool,
    /// 当前样本数。
    pub samples: usize,
}

/// 滑动带宽窗口。
#[derive(Debug, Default)]
pub struct SpeedWindow {
    up: VecDeque<f64>,
    down: VecDeque<f64>,
    rtt: VecDeque<f64>,
    /// 连续下跌次数（较上一次采样下跌 ≥ 50%）。
    drop_streak: u32,
    /// 连续上涨次数。
    rise_streak: u32,
    /// 上一次原始上行采样（用于逐次对比，避免窗口均值平滑掉突降）。
    last_raw_up: f64,
}

impl SpeedWindow {
    /// 新建空窗口。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一次测速采样（MB/s + RTT ms）。
    pub fn record(&mut self, up_mbps: f64, down_mbps: f64, rtt_ms: f64) {
        push_cap(&mut self.up, up_mbps);
        push_cap(&mut self.down, down_mbps);
        push_cap(&mut self.rtt, rtt_ms);

        // 逐次原始采样对比（§2.0：连续 N 次带宽下跌 50%）
        if self.last_raw_up > 0.0 {
            if up_mbps <= self.last_raw_up * 0.5 {
                self.drop_streak += 1;
                self.rise_streak = 0;
            } else if up_mbps >= self.last_raw_up * 1.2 {
                self.rise_streak += 1;
                self.drop_streak = 0;
            } else {
                self.drop_streak = 0;
                self.rise_streak = 0;
            }
        }
        self.last_raw_up = up_mbps;
    }

    /// 平均上行 MB/s。
    pub fn up_avg(&self) -> f64 {
        avg(&self.up)
    }

    /// 平均下行 MB/s。
    pub fn down_avg(&self) -> f64 {
        avg(&self.down)
    }

    /// 平均 RTT 毫秒。
    pub fn rtt_avg(&self) -> f64 {
        avg(&self.rtt)
    }

    /// 连续 3 次带宽下跌 50%：需暂停接收新任务。
    pub fn should_pause_intake(&self) -> bool {
        self.drop_streak >= 3
    }

    /// 依据带宽档位推荐并发（§2.0 表）+ 趋势微调（§2.2）。
    pub fn recommended_concurrency(&self) -> usize {
        let up = self.up_avg();
        let base: usize = if up <= 0.0 {
            4 // 冷启动：默认 4 路
        } else if up < 10.0 {
            2
        } else if up <= 30.0 {
            4
        } else {
            8
        };
        // 连续下跌收缩，连续上涨拉满（不改信号量总容量，只调单次许可）
        if self.drop_streak >= 3 {
            base.saturating_sub(2).max(1)
        } else if self.rise_streak >= 3 {
            8
        } else {
            base
        }
    }

    /// 低速网络强制文本压缩（< 10 MB/s）。
    pub fn force_compress(&self) -> bool {
        let up = self.up_avg();
        up > 0.0 && up < 10.0
    }

    /// 生成对外快照。
    pub fn snapshot(&self) -> SpeedSnapshot {
        SpeedSnapshot {
            up_mbps: round2(self.up_avg()),
            down_mbps: round2(self.down_avg()),
            rtt_ms: round2(self.rtt_avg()),
            recommended_concurrency: self.recommended_concurrency(),
            force_compress: self.force_compress(),
            samples: self.up.len(),
        }
    }

    /// 依据当前窗口推导传输参数。
    pub fn transfer_cfg(&self) -> TransferCfg {
        let permits = self.recommended_concurrency();
        let up = self.up_avg();
        let chunk_interval_ms = if up > 0.0 && up < 10.0 { 20 } else { 0 };
        TransferCfg {
            permits,
            chunk_interval_ms,
            force_compress: self.force_compress(),
        }
    }
}

fn push_cap(q: &mut VecDeque<f64>, v: f64) {
    if q.len() >= WINDOW {
        q.pop_front();
    }
    q.push_back(v);
}

fn avg(q: &VecDeque<f64>) -> f64 {
    if q.is_empty() {
        0.0
    } else {
        q.iter().sum::<f64>() / q.len() as f64
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// 由一次分片传输的字节数与耗时换算 MB/s。
pub fn mbps_from(bytes: u64, elapsed_secs: f64) -> f64 {
    if elapsed_secs <= 0.0 {
        return 0.0;
    }
    (bytes as f64 / (1024.0 * 1024.0)) / elapsed_secs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_caps_at_ten() {
        let mut w = SpeedWindow::new();
        for i in 0..20 {
            w.record(i as f64, i as f64, 1.0);
        }
        assert_eq!(w.snapshot().samples, WINDOW);
    }

    #[test]
    fn concurrency_bands() {
        let mut w = SpeedWindow::new();
        w.record(5.0, 5.0, 3.0);
        assert_eq!(w.recommended_concurrency(), 2);
        assert!(w.force_compress());

        let mut w2 = SpeedWindow::new();
        w2.record(20.0, 20.0, 3.0);
        assert_eq!(w2.recommended_concurrency(), 4);

        let mut w3 = SpeedWindow::new();
        w3.record(50.0, 50.0, 3.0);
        assert_eq!(w3.recommended_concurrency(), 8);
        assert!(!w3.force_compress());
    }

    #[test]
    fn drop_streak_pauses() {
        let mut w = SpeedWindow::new();
        w.record(40.0, 40.0, 3.0);
        w.record(10.0, 10.0, 3.0);
        w.record(4.0, 4.0, 3.0);
        w.record(1.0, 1.0, 3.0);
        assert!(w.should_pause_intake());
    }
}
