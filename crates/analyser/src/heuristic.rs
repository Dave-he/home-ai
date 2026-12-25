//! 本地启发式分析器 —— 模型不可用时的最小可用判断。
//!
//! 它**不是** AI 的替代品，只是兜底：阈值 + 计数，能在断网、超时、限流时
//! 仍然把“明确有危险/明确有变化”的事说出来。所有结论都会标
//! `confidence <= 0.75` 并注明来源，避免用户误以为是模型判断。

use crate::Analyser;
use chrono::{DateTime, Timelike, Utc};
use home_ai_core::{Concern, Event, Finding, Severity, Signal};

pub struct HeuristicAnalyser;

impl Default for HeuristicAnalyser {
    fn default() -> Self {
        Self::new()
    }
}

impl HeuristicAnalyser {
    pub fn new() -> Self {
        Self
    }
}

impl Analyser for HeuristicAnalyser {
    fn analyse(
        &mut self,
        concern: &Concern,
        delta: &[Event],
        signals: &[Signal],
        now: DateTime<Utc>,
    ) -> Vec<Finding> {
        // 一次最多两条：热路径已经点出具体问题，就不再补一条同主题的统计结论，
        // 否则一个主题一个回合能刷出三条互相重复的提醒。
        let mut findings: Vec<Finding> = signals
            .iter()
            .take(2)
            .map(|signal| {
                Finding::new(
                    format!("{}-{}-signal", concern.id, signal.rule_id),
                    &concern.id,
                    signal.severity,
                    &signal.title,
                    format!("规则 {} 命中，未经模型复核，请人工确认。", signal.rule_id),
                    now,
                )
                .with_evidence(signal.evidence.clone())
                .with_confidence(0.75)
            })
            .collect();

        if signals.is_empty() {
            if let Some(finding) = by_concern(&concern.id, delta, now) {
                findings.push(finding);
            }
        }
        findings
    }
}

fn by_concern(concern_id: &str, delta: &[Event], now: DateTime<Utc>) -> Option<Finding> {
    match concern_id {
        "health" => night_activity(delta, now),
        "money" => spend_spike(delta, now),
        "child" => late_sleep(delta, now),
        _ => None,
    }
}

/// 夜间活动次数（00:00–06:00 之间的 motion）。
fn night_activity(delta: &[Event], now: DateTime<Utc>) -> Option<Finding> {
    let night: Vec<&Event> = delta
        .iter()
        .filter(|e| e.kind == "motion" && e.ts.hour() < 6)
        .collect();
    if night.len() < 3 {
        return None;
    }
    let evidence: Vec<String> = night.iter().map(|e| e.id.clone()).collect();
    let member = night
        .last()
        .and_then(|e| e.attr_str("member"))
        .unwrap_or("家人")
        .to_string();
    Some(
        Finding::new(
            "health-night-activity",
            "health",
            Severity::High,
            format!("{member} 夜间起夜 {} 次", night.len()),
            format!(
                "本轮新增 {} 次夜间活动，集中在 {}。连续多夜如此建议问一下有无头晕、夜尿增多。",
                night.len(),
                night
                    .iter()
                    .map(|e| e.ts.format("%H:%M").to_string())
                    .collect::<Vec<_>>()
                    .join("、")
            ),
            now,
        )
        .with_evidence(evidence)
        .with_confidence(0.72)
        .with_action("明早顺口问一句，连续 3 天就去医院查一下"),
    )
}

/// 24 小时内消费突增。
fn spend_spike(delta: &[Event], now: DateTime<Utc>) -> Option<Finding> {
    let spends: Vec<&Event> = delta.iter().filter(|e| e.kind == "spend").collect();
    let total: f64 = spends.iter().filter_map(|e| e.attr_f64("amount")).sum();
    if total < 1000.0 {
        return None;
    }
    let evidence: Vec<String> = spends.iter().map(|e| e.id.clone()).collect();
    Some(
        Finding::new(
            "money-spend-spike",
            "money",
            Severity::High,
            format!("本轮新增支出 ¥{total:.0}"),
            format!(
                "共 {} 笔，其中最大一笔 ¥{:.0}。若含计划外大额支出，建议当天核对。",
                spends.len(),
                spends
                    .iter()
                    .filter_map(|e| e.attr_f64("amount"))
                    .fold(0.0_f64, f64::max)
            ),
            now,
        )
        .with_evidence(evidence)
        .with_confidence(0.7),
    )
}

/// 入睡时间偏晚（按东八区换算本地小时）。
fn late_sleep(delta: &[Event], now: DateTime<Utc>) -> Option<Finding> {
    let late: Vec<&Event> = delta
        .iter()
        .filter(|e| {
            let hour = (e.ts.hour() + 8) % 24;
            e.kind == "sleep_start" && !(5..23).contains(&hour)
        })
        .collect();
    if late.is_empty() {
        return None;
    }
    let evidence: Vec<String> = late.iter().map(|e| e.id.clone()).collect();
    Some(
        Finding::new(
            "child-late-sleep",
            "child",
            Severity::Low,
            "入睡时间偏晚".to_string(),
            "本轮记录到的入睡时间晚于 23:00，长期会影响第二天情绪与专注。".to_string(),
            now,
        )
        .with_evidence(evidence)
        .with_confidence(0.65),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use home_ai_core::{SourceKind, SubjectKind};

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 26, hour, 0, 0).unwrap()
    }

    #[test]
    fn three_night_motions_produce_health_finding() {
        let mut analyser = HeuristicAnalyser::new();
        let delta: Vec<Event> = (0..3)
            .map(|i| {
                Event::new(
                    format!("e{i}"),
                    at(i),
                    SourceKind::Sensor,
                    SubjectKind::Room,
                    "bathroom",
                    "motion",
                )
                .with_attr("member", "grandma")
            })
            .collect();
        let concern = Concern::new("health", "老人健康", "盯住起夜", "me");
        let findings = analyser.analyse(&concern, &delta, &[], at(6));
        assert_eq!(findings.len(), 1);
        assert!(findings[0].title.contains("3 次"));
        assert_eq!(findings[0].evidence.len(), 3);
    }

    #[test]
    fn quiet_day_produces_nothing() {
        let mut analyser = HeuristicAnalyser::new();
        let concern = Concern::new("health", "老人健康", "盯住起夜", "me");
        assert!(analyser.analyse(&concern, &[], &[], at(23)).is_empty());
    }
}
