//! 热路径：单事件毫秒级判定。
//!
//! 这里放的是“不需要 AI 也能定性”的事情 —— 烟雾、水浸、燃气、跌倒、门磁布防。
//! 家庭安全类信号的延迟要求在秒级，任何 LLM 调用都在关键路径之外。
//!
//! 规则写在 `classify` 的一张表里，故意不做 DSL：规则少的时候，代码即配置最省事；
//! 规则超过 50 条再抽 DSL（见 docs/roadmap.md M2）。

use crate::Cooldown;
use home_ai_core::{Event, Severity, Signal};

pub struct HotRules {
    cooldown: Cooldown,
}

impl std::fmt::Debug for HotRules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotRules").finish_non_exhaustive()
    }
}

impl HotRules {
    pub fn new(cooldown_min: i64) -> Self {
        Self {
            cooldown: Cooldown::new(cooldown_min),
        }
    }

    pub fn evaluate(&mut self, event: &Event) -> Vec<Signal> {
        let Some(hit) = classify(event) else {
            return Vec::new();
        };
        let dedupe_key = format!("hot:{}:{}", hit.rule_id, event.subject_id);
        if !self.cooldown.allow(&dedupe_key, event.ts) {
            return Vec::new();
        }
        vec![Signal {
            rule_id: hit.rule_id.to_string(),
            concern_id: hit.concern_id.to_string(),
            severity: hit.severity,
            title: hit.title.to_string(),
            dedupe_key,
            evidence: vec![event.id.clone()],
            ts: event.ts,
        }]
    }
}

struct Hit {
    rule_id: &'static str,
    concern_id: &'static str,
    severity: Severity,
    title: &'static str,
}

fn hit(
    rule_id: &'static str,
    concern_id: &'static str,
    severity: Severity,
    title: &'static str,
) -> Option<Hit> {
    Some(Hit {
        rule_id,
        concern_id,
        severity,
        title,
    })
}

/// 单事件规则表。`active` 表示“正在发生”的状态量。
fn classify(event: &Event) -> Option<Hit> {
    let active = event.attr_bool("active");
    match event.kind.as_str() {
        "smoke" if active == Some(true) => hit(
            "smoke.detected",
            "safety",
            Severity::Critical,
            "烟雾报警",
        ),
        "water_leak" if active == Some(true) => {
            hit("leak.wet", "safety", Severity::Critical, "地面/管道漏水")
        }
        "gas" if active == Some(true) => {
            hit("gas.detected", "safety", Severity::Critical, "燃气浓度超限")
        }
        "fall" if active == Some(true) => {
            hit("fall.detected", "safety", Severity::Critical, "检测到跌倒")
        }
        "door" if active == Some(true) && event.attr_bool("armed") == Some(true) => hit(
            "door.open_while_armed",
            "security",
            Severity::High,
            "布防状态下门窗被打开",
        ),
        "medication" if event.attr_bool("taken") == Some(false) => hit(
            "medication.missed",
            "health",
            Severity::High,
            "用药未按时服用",
        ),
        "device_status" if event.attr_bool("online") == Some(false) => {
            hit("device.offline", "ops", Severity::Medium, "设备离线")
        }
        "pet_feeder" => {
            let level = event.attr_f64("level_pct")?;
            if level < 15.0 {
                return hit("pet_feeder.low", "pet", Severity::Medium, "宠物粮仓余量偏低");
            }
            None
        }
        "temperature" => {
            let celsius = event.attr_f64("celsius")?;
            if celsius >= 38.0 {
                return hit("temperature.fever", "child", Severity::High, "体温达到发热线");
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use home_ai_core::{SourceKind, SubjectKind};

    fn at(hour: u32) -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 26, hour, 0, 0).unwrap()
    }

    fn ev(kind: &str, id: &str) -> Event {
        Event::new(id, at(8), SourceKind::Sensor, SubjectKind::Room, "kitchen", kind)
    }

    #[test]
    fn smoke_is_critical_and_dedupes() {
        let mut rules = HotRules::new(60);
        let smoke = ev("smoke", "e1").with_attr("active", true);
        let first = rules.evaluate(&smoke);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].severity, Severity::Critical);
        // 冷却期内不重复
        assert!(rules.evaluate(&smoke).is_empty());
    }

    #[test]
    fn inactive_sensor_is_quiet() {
        let mut rules = HotRules::new(60);
        assert!(rules
            .evaluate(&ev("smoke", "e2").with_attr("active", false))
            .is_empty());
        assert!(rules.evaluate(&ev("motion", "e3")).is_empty());
    }

    #[test]
    fn medication_missed_is_high() {
        let mut rules = HotRules::new(60);
        let e = ev("medication", "e4").with_attr("taken", false);
        let signals = rules.evaluate(&e);
        assert_eq!(signals[0].concern_id, "health");
        assert_eq!(signals[0].severity, Severity::High);
    }
}
