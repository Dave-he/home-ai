//! 温窗口层：把一串事件压成一个统计量，再判断。
//!
//! 这一层解决“单看一条没问题、连起来才有问题”的场景：
//! 一次夜起正常，一晚上三次就值得看一眼；一笔消费正常，24 小时窗口叠加就要问一句。
//!
//! 窗口状态目前放在进程内存里（见 `Aggregator` 字段），M1 会换成可回放的
//! 事件时间窗口 + 本地快照，重启不丢状态（见 docs/roadmap.md）。

use crate::{local_hour, Cooldown, CountWindow, Window};
use chrono::{DateTime, Utc};
use home_ai_core::{Event, Severity, Signal};
use std::collections::{HashMap, VecDeque};

/// 一晚上起夜几次算“值得看一眼”。
const NIGHT_WAKE_LIMIT: usize = 3;
/// 冰箱门开着超过多久算异常（分钟）。
const FRIDGE_OPEN_LIMIT_MIN: i64 = 3;
/// 24 小时消费窗口阈值（元）。
const SPEND_DAILY_LIMIT: f64 = 1500.0;
/// 单笔大额阈值（元）。
const SPEND_SINGLE_LIMIT: f64 = 5000.0;
/// 这个点之后入睡算偏晚（本地小时）。
const LATE_SLEEP_HOUR: u32 = 23;

#[derive(Debug)]
pub struct Aggregator {
    tz_offset_hours: i32,
    night_wake: HashMap<String, CountWindow>,
    fridge_open_at: Option<DateTime<Utc>>,
    spend: HashMap<String, VecDeque<(DateTime<Utc>, f64)>>,
    cooldown: Cooldown,
}

impl Aggregator {
    pub fn new(tz_offset_hours: i32) -> Self {
        Self {
            tz_offset_hours,
            night_wake: HashMap::new(),
            fridge_open_at: None,
            spend: HashMap::new(),
            cooldown: Cooldown::new(180),
        }
    }

    pub fn observe(&mut self, event: &Event) -> Vec<Signal> {
        match event.kind.as_str() {
            "motion" => self.on_motion(event),
            "fridge" => self.on_fridge(event),
            "spend" => self.on_spend(event),
            "sleep_start" => self.on_sleep_start(event),
            _ => Vec::new(),
        }
    }

    /// 夜间人体感应：默认 00:00–06:00 之间、同一成员，6 小时窗口计数。
    fn on_motion(&mut self, event: &Event) -> Vec<Signal> {
        if local_hour(event.ts, self.tz_offset_hours) >= 6 {
            return Vec::new();
        }
        let member = event.attr_str("member").unwrap_or("household").to_string();
        let window = self.night_wake.entry(member.clone()).or_default();
        window.push(event.ts);
        let count = window.count_within(event.ts, Window::minutes(6 * 60));
        if count < NIGHT_WAKE_LIMIT {
            return Vec::new();
        }
        let day = event.ts.format("%Y-%m-%d").to_string();
        let key = format!("agg:night_wake:{member}:{day}");
        if !self.cooldown.allow_for(&key, event.ts, 12 * 60) {
            return Vec::new();
        }
        vec![Signal {
            rule_id: "agg.night_wake".into(),
            concern_id: "health".into(),
            severity: Severity::High,
            title: format!("{member} 夜间起夜 {count} 次"),
            dedupe_key: key,
            evidence: vec![event.id.clone()],
            ts: event.ts,
        }]
    }

    /// 冰箱门：开 → 记时间，关 → 算时长。
    fn on_fridge(&mut self, event: &Event) -> Vec<Signal> {
        match event.attr_bool("open") {
            Some(true) => {
                self.fridge_open_at = Some(event.ts);
                Vec::new()
            }
            Some(false) => {
                let Some(opened_at) = self.fridge_open_at.take() else {
                    return Vec::new();
                };
                let mins = (event.ts - opened_at).num_minutes();
                if mins < FRIDGE_OPEN_LIMIT_MIN {
                    return Vec::new();
                }
                let key = format!("agg:fridge_open:{}", opened_at.timestamp() / 600);
                if !self.cooldown.allow(&key, event.ts) {
                    return Vec::new();
                }
                vec![Signal {
                    rule_id: "agg.fridge_open".into(),
                    concern_id: "ops".into(),
                    severity: Severity::Medium,
                    title: format!("冰箱门未关 {mins} 分钟"),
                    dedupe_key: key,
                    evidence: vec![event.id.clone()],
                    ts: event.ts,
                }]
            }
            None => Vec::new(),
        }
    }

    /// 消费：24 小时滚动求和 + 单笔大额。
    fn on_spend(&mut self, event: &Event) -> Vec<Signal> {
        let Some(amount) = event.attr_f64("amount") else {
            return Vec::new();
        };
        let account = event.subject_id.clone();
        let ledger = self.spend.entry(account.clone()).or_default();
        ledger.push_back((event.ts, amount));

        let start = event.ts - chrono::Duration::hours(24);
        while let Some((ts, _)) = ledger.front() {
            if *ts < start {
                ledger.pop_front();
            } else {
                break;
            }
        }
        let total: f64 = ledger.iter().map(|(_, a)| a).sum();

        let mut signals = Vec::new();
        if amount >= SPEND_SINGLE_LIMIT {
            let key = format!("agg:spend_single:{}", event.id);
            if self.cooldown.allow(&key, event.ts) {
                signals.push(Signal {
                    rule_id: "agg.spend_single".into(),
                    concern_id: "money".into(),
                    severity: Severity::High,
                    title: format!("单笔大额支出 ¥{amount:.0}"),
                    dedupe_key: key,
                    evidence: vec![event.id.clone()],
                    ts: event.ts,
                });
            }
        }
        if total > SPEND_DAILY_LIMIT {
            let day = event.ts.format("%Y-%m-%d").to_string();
            let key = format!("agg:spend_daily:{account}:{day}");
            if self.cooldown.allow_for(&key, event.ts, 24 * 60) {
                signals.push(Signal {
                    rule_id: "agg.spend_daily".into(),
                    concern_id: "money".into(),
                    severity: Severity::High,
                    title: format!("24 小时支出 ¥{total:.0}，超过阈值 ¥{SPEND_DAILY_LIMIT:.0}"),
                    dedupe_key: key,
                    evidence: vec![event.id.clone()],
                    ts: event.ts,
                });
            }
        }
        signals
    }

    /// 入睡时间偏晚。
    fn on_sleep_start(&mut self, event: &Event) -> Vec<Signal> {
        let hour = local_hour(event.ts, self.tz_offset_hours);
        if (5..LATE_SLEEP_HOUR).contains(&hour) {
            return Vec::new();
        }
        let key = format!("agg:late_sleep:{}", event.subject_id);
        if !self.cooldown.allow_for(&key, event.ts, 12 * 60) {
            return Vec::new();
        }
        vec![Signal {
            rule_id: "agg.late_sleep".into(),
            concern_id: "child".into(),
            severity: Severity::Low,
            title: format!("{} 入睡偏晚（{} 点）", event.subject_id, hour),
            dedupe_key: key,
            evidence: vec![event.id.clone()],
            ts: event.ts,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use home_ai_core::{SourceKind, SubjectKind};

    fn utc(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 25, hour, minute, 0).unwrap()
    }

    #[test]
    fn three_night_wakes_trigger_once() {
        let mut agg = Aggregator::new(8);
        let mut signals = Vec::new();
        // 本地 01:00 / 02:30 / 04:00 = UTC 前一日 17/18/20 点
        for (i, (h, m)) in [(17, 0), (18, 30), (20, 0)].iter().enumerate() {
            let e = Event::new(
                format!("m{i}"),
                utc(*h, *m),
                SourceKind::Sensor,
                SubjectKind::Room,
                "bathroom",
                "motion",
            )
            .with_attr("member", "grandma");
            signals.extend(agg.observe(&e));
        }
        assert_eq!(signals.len(), 1);
        assert!(signals[0].title.contains("3 次"));
    }

    #[test]
    fn fridge_open_too_long_is_ops_issue() {
        let mut agg = Aggregator::new(8);
        let open = Event::new(
            "f1",
            utc(10, 0),
            SourceKind::Device,
            SubjectKind::Device,
            "fridge",
            "fridge",
        )
        .with_attr("open", true);
        let close = Event::new(
            "f2",
            utc(10, 8),
            SourceKind::Device,
            SubjectKind::Device,
            "fridge",
            "fridge",
        )
        .with_attr("open", false);
        assert!(agg.observe(&open).is_empty());
        let signals = agg.observe(&close);
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].concern_id, "ops");
    }

    #[test]
    fn daily_spend_accumulates() {
        let mut agg = Aggregator::new(8);
        let mut signals = Vec::new();
        for (i, amount) in [400.0, 500.0, 700.0].iter().enumerate() {
            let e = Event::new(
                format!("s{i}"),
                utc(9 + i as u32, 0),
                SourceKind::Bank,
                SubjectKind::Account,
                "cmb",
                "spend",
            )
            .with_attr("amount", *amount);
            signals.extend(agg.observe(&e));
        }
        assert_eq!(signals.len(), 1);
        assert!(signals[0].title.contains("1600"));
    }
}
