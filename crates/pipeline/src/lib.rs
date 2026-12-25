//! `home-ai-pipeline` — 分层流处理。
//!
//! 分三层，代价从低到高，能在便宜的地方解决就不要往贵的地方送：
//!
//! | 层 | 触发延迟 | 手段 | 典型任务 |
//! |-----|---------|------|---------|
//! | 热路径 | 毫秒 | 单事件匹配 | 烟雾、水浸、门磁 |
//! | 温窗口 | 秒~分钟 | 滚动窗口聚合 | 夜间起夜次数、冰箱开门时长、24h 消费 |
//! | 冷批 | 小时~天 | 全量重算 | 日/周复盘、阈值自学习 |
//!
//! 热路径和温窗口都只产出 `Signal`（可疑点），不直接打扰人；
//! 结论交给 `home-ai-analyser`，这样“判断”只有一处，好调试、好回放。

use chrono::{DateTime, Datelike, Timelike, Utc};
use home_ai_core::{Event, Signal};
use std::collections::{HashMap, VecDeque};

pub mod aggregate;
pub mod hot;

/// 时间窗口。
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub mins: i64,
}

impl Window {
    pub fn minutes(mins: i64) -> Self {
        Self { mins }
    }

    pub fn start_from(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        now - chrono::Duration::minutes(self.mins)
    }
}

/// 本地小时（用固定偏移换算，家庭场景不需要 tz 数据库）。
pub fn local_hour(ts: DateTime<Utc>, tz_offset_hours: i32) -> u32 {
    let shifted = ts + chrono::Duration::hours(tz_offset_hours as i64);
    shifted.hour()
}

/// 本地日期（用于日复盘的分桶）。
pub fn local_date(ts: DateTime<Utc>, tz_offset_hours: i32) -> (i32, u32, u32) {
    let shifted = ts + chrono::Duration::hours(tz_offset_hours as i64);
    (shifted.year(), shifted.month(), shifted.day())
}

/// 冷却器：同一个 dedupe_key 在冷却期内不重复报警。
#[derive(Debug, Default)]
pub struct Cooldown {
    seen: HashMap<String, DateTime<Utc>>,
    default_min: i64,
}

impl Cooldown {
    pub fn new(default_min: i64) -> Self {
        Self {
            seen: HashMap::new(),
            default_min,
        }
    }

    /// 通过则记录并返回 true；冷却中返回 false。
    pub fn allow(&mut self, key: &str, now: DateTime<Utc>) -> bool {
        self.allow_for(key, now, self.default_min)
    }

    pub fn allow_for(&mut self, key: &str, now: DateTime<Utc>, cooldown_min: i64) -> bool {
        if let Some(last) = self.seen.get(key) {
            if now - *last < chrono::Duration::minutes(cooldown_min) {
                return false;
            }
        }
        self.seen.insert(key.to_string(), now);
        true
    }
}

/// 一整条流水线的门面：喂事件，拿可疑点。
#[derive(Debug)]
pub struct Pipeline {
    pub hot: hot::HotRules,
    pub aggregator: aggregate::Aggregator,
    pub tz_offset_hours: i32,
}

impl Pipeline {
    pub fn new(tz_offset_hours: i32) -> Self {
        Self {
            hot: hot::HotRules::new(60),
            aggregator: aggregate::Aggregator::new(tz_offset_hours),
            tz_offset_hours,
        }
    }

    /// 返回该事件触发的所有可疑点（可能为空）。
    pub fn observe(&mut self, event: &Event) -> Vec<Signal> {
        let mut signals = self.hot.evaluate(event);
        signals.extend(self.aggregator.observe(event));
        signals
    }
}

/// 增量窗口：某个主题在一段时间内、按 watch_kinds 过滤后的事件。
#[derive(Debug, Default)]
pub struct DeltaWindow {
    buckets: HashMap<String, Vec<Event>>,
}

impl DeltaWindow {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, concern_id: &str, event: &Event) {
        self.buckets
            .entry(concern_id.to_string())
            .or_default()
            .push(event.clone());
    }

    pub fn take(&mut self, concern_id: &str) -> Vec<Event> {
        let mut events = self.buckets.remove(concern_id).unwrap_or_default();
        events.sort_by_key(|e| e.ts);
        events
    }

    pub fn is_empty(&self) -> bool {
        self.buckets.values().all(|v| v.is_empty())
    }

    /// 给每个主题分配事件：命中 watch_kinds 的进对应主题的增量窗口。
    pub fn route(&mut self, event: &Event, concerns: &[home_ai_core::Concern]) {
        for concern in concerns {
            if concern.watch_kinds.iter().any(|k| event_kind_matches(k, &event.kind)) {
                self.push(&concern.id, event);
            }
        }
    }
}

/// `motion` 精确匹配 `motion`；`sleep_*` 前缀匹配所有 `sleep_` 开头的事件类型。
fn event_kind_matches(pattern: &str, kind: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        kind.starts_with(prefix)
    } else {
        pattern == kind
    }
}

/// 简单的滑动计数窗口，热路径与温窗口共用。
#[derive(Debug, Default)]
pub struct CountWindow {
    points: VecDeque<DateTime<Utc>>,
}

impl CountWindow {
    pub fn push(&mut self, ts: DateTime<Utc>) {
        self.points.push_back(ts);
    }

    pub fn count_within(&mut self, now: DateTime<Utc>, window: Window) -> usize {
        let start = window.start_from(now);
        while let Some(front) = self.points.front() {
            if *front < start {
                self.points.pop_front();
            } else {
                break;
            }
        }
        self.points.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use home_ai_core::{Concern, SourceKind, SubjectKind};

    fn utc(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 26, hour, minute, 0).unwrap()
    }

    #[test]
    fn watch_kind_supports_prefix() {
        assert!(event_kind_matches("sleep_*", "sleep_start"));
        assert!(!event_kind_matches("sleep_*", "wake_up"));
        assert!(event_kind_matches("spend", "spend"));
    }

    #[test]
    fn delta_window_routes_by_concern() {
        let concerns = vec![
            Concern::new("health", "老人健康", "盯住起夜", "me").watch(&["motion"]),
            Concern::new("money", "家庭账务", "盯住异常支出", "me").watch(&["spend"]),
        ];
        let mut win = DeltaWindow::new();
        let motion = Event::new(
            "e1",
            utc(2, 30),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "motion",
        );
        let spend = Event::new(
            "e2",
            utc(9, 0),
            SourceKind::Bank,
            SubjectKind::Account,
            "cmb",
            "spend",
        );
        win.route(&motion, &concerns);
        win.route(&spend, &concerns);
        assert_eq!(win.take("health").len(), 1);
        assert_eq!(win.take("money").len(), 1);
        assert!(win.take("health").is_empty());
    }

    #[test]
    fn count_window_prunes_old_points() {
        let mut w = CountWindow::default();
        for m in [0, 10, 30, 50] {
            w.push(utc(2, 0) + chrono::Duration::minutes(m));
        }
        let now = utc(2, 50);
        assert_eq!(w.count_within(now, Window::minutes(60)), 4);
        assert_eq!(w.count_within(now, Window::minutes(25)), 2);
    }

    #[test]
    fn local_hour_handles_offset() {
        // UTC 22:00 是东八区次日 06:00
        assert_eq!(local_hour(utc(22, 0), 8), 6);
        assert_eq!(local_date(utc(22, 0), 8), (2026, 12, 27));
    }
}
