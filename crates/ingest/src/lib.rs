//! `home-ai-ingest` — 接入层：把家庭里五花八门的信号归一化成 `Event`。
//!
//! 三个原则：
//! 1. 适配器只做“翻译”，不做判断。判断属于 pipeline / analyser。
//! 2. 缺字段就用保守默认值（隐私默认 `Redacted`），不猜业务含义。
//! 3. 解析失败返回错误字符串，不 panic —— 一条脏数据不能拖垮整条流。

use chrono::{DateTime, TimeZone, Utc};
use home_ai_core::{Event, EventId, Privacy, SourceKind, SubjectKind};
use serde_json::Value;

/// 适配器接口。
pub trait Adapter {
    fn name(&self) -> &'static str;
    /// 一条原始输入可能展开成多条事件（例如一条银行短信里既有消费又有余额）。
    fn adapt(&self, raw: &Value) -> Result<Vec<Event>, String>;
}

/// 通用 Webhook 适配器：期望字段与 `Event` 一致，供自建脚本、快捷指令直接推。
#[derive(Debug, Default, Clone, Copy)]
pub struct WebhookAdapter;

impl Adapter for WebhookAdapter {
    fn name(&self) -> &'static str {
        "webhook"
    }

    fn adapt(&self, raw: &Value) -> Result<Vec<Event>, String> {
        let event: Event = serde_json::from_value(raw.clone())
            .map_err(|e| format!("webhook payload 不符合 Event 结构: {e}"))?;
        Ok(vec![event])
    }
}

/// Home Assistant 事件适配器（`/api/events/{event_type}` 的推送体）。
///
/// 把 `entity_id` 拆成主体，把 `new_state` 里的关键字段搬进 `attrs`。
/// 真实部署时建议再加一层 entity → kind 的映射表，示例里用后缀启发式代替。
#[derive(Debug, Default, Clone)]
pub struct HomeAssistantAdapter {
    pub entity_alias: Vec<(String, String)>,
}

impl HomeAssistantAdapter {
    pub fn new() -> Self {
        Self {
            entity_alias: Vec::new(),
        }
    }

    /// `binary_sensor.kitchen_smoke` → `smoke`
    fn kind_from_entity(entity_id: &str) -> String {
        let bare = entity_id.split('.').nth(1).unwrap_or(entity_id);
        let mut parts: Vec<&str> = bare.split('_').collect();
        if parts.len() > 1 {
            parts.remove(0);
        }
        parts.join("_")
    }

    fn subject_from_entity(entity_id: &str) -> (SubjectKind, String) {
        let domain = entity_id.split('.').next().unwrap_or("sensor");
        let room = entity_id
            .split('.')
            .nth(1)
            .and_then(|bare| bare.split('_').next())
            .unwrap_or("household")
            .to_string();
        match domain {
            "device_tracker" | "person" => (SubjectKind::Member, room),
            "sensor" | "binary_sensor" => (SubjectKind::Room, room),
            _ => (SubjectKind::Device, entity_id.to_string()),
        }
    }
}

impl Adapter for HomeAssistantAdapter {
    fn name(&self) -> &'static str {
        "home_assistant"
    }

    fn adapt(&self, raw: &Value) -> Result<Vec<Event>, String> {
        let entity_id = raw
            .get("entity_id")
            .and_then(Value::as_str)
            .or_else(|| {
                raw.get("data")
                    .and_then(|d| d.get("entity_id"))
                    .and_then(Value::as_str)
            })
            .ok_or_else(|| "home_assistant payload 缺少 entity_id".to_string())?;

        let ts = raw
            .get("time_fired")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);

        let id: EventId = raw
            .get("id")
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("ha-{}-{}", entity_id, ts.timestamp_millis()));

        let (subject_kind, subject_id) = Self::subject_from_entity(entity_id);
        let kind = Self::kind_from_entity(entity_id);

        let mut event = Event::new(id, ts, SourceKind::Sensor, subject_kind, subject_id, kind);
        event = event.with_attr("entity_id", entity_id.to_string());

        if let Some(state) = raw
            .get("new_state")
            .and_then(|s| s.get("state"))
            .and_then(Value::as_str)
        {
            event = event.with_attr("state", state.to_string());
            match state {
                "on" | "open" | "wet" | "detected" | "unlocked" => {
                    event = event.with_attr("active", true)
                }
                "off" | "closed" | "dry" | "clear" | "locked" => {
                    event = event.with_attr("active", false)
                }
                _ => {}
            }
        }

        // 摄像头与影像一律标记为本地处理，避免原图出门。
        if entity_id.starts_with("camera.") {
            event = event.with_privacy(Privacy::LocalOnly);
        }

        Ok(vec![event])
    }
}

/// 银行/支付流水适配器：把一条短信或推送变成 `spend` 事件。
///
/// 真实环境里金额要脱敏成区间再上云；这里保留原值但标 `LocalOnly`。
#[derive(Debug, Default, Clone, Copy)]
pub struct BankSpendAdapter;

impl Adapter for BankSpendAdapter {
    fn name(&self) -> &'static str {
        "bank_spend"
    }

    fn adapt(&self, raw: &Value) -> Result<Vec<Event>, String> {
        let amount = raw
            .get("amount")
            .and_then(Value::as_f64)
            .ok_or_else(|| "bank payload 缺少 amount".to_string())?;
        let ts = raw
            .get("ts")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
        let account = raw.get("account").and_then(Value::as_str).unwrap_or("household");

        let event = Event::new(
            format!("bank-{}-{}", account, ts.timestamp_millis()),
            ts,
            SourceKind::Bank,
            SubjectKind::Account,
            account.to_string(),
            "spend",
        )
        .with_attr("amount", amount)
        .with_attr(
            "merchant",
            raw.get("merchant")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
        )
        .with_privacy(Privacy::LocalOnly);

        Ok(vec![event])
    }
}

/// 从 JSONL 文本批量解析（`replay` 命令用）。
pub fn parse_jsonl(text: &str) -> Result<Vec<Event>, String> {
    let mut events = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let event: Event =
            serde_json::from_str(line).map_err(|e| format!("第 {} 行解析失败: {e}", idx + 1))?;
        events.push(event);
    }
    events.sort_by_key(|e| e.ts);
    Ok(events)
}

/// 解析本地时间字符串（`2026-12-26T07:00:00+08:00`）为 UTC。
pub fn parse_local(ts: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(ts)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| format!("时间格式错误 {ts}: {e}"))
}

/// 构造一个指定本地小时的事件时间，示例与测试用。
pub fn local_time(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
    let offset = chrono::FixedOffset::east_opt(8 * 3600).expect("valid offset");
    offset
        .with_ymd_and_hms(year, month, day, hour, minute, 0)
        .single()
        .expect("valid local time")
        .with_timezone(&Utc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn home_assistant_event_is_normalized() {
        let raw = json!({
            "id": "ha-1",
            "time_fired": "2026-12-26T06:12:00+08:00",
            "entity_id": "binary_sensor.bathroom_motion",
            "new_state": { "state": "on" }
        });
        let events = HomeAssistantAdapter::new().adapt(&raw).unwrap();
        let ev = &events[0];
        assert_eq!(ev.kind, "motion");
        assert_eq!(ev.subject_id, "bathroom");
        assert_eq!(ev.attr_bool("active"), Some(true));
        assert_eq!(ev.privacy, Privacy::default());
    }

    #[test]
    fn bank_spend_is_local_only() {
        let raw = json!({ "amount": 268.0, "account": "cmb-8821", "merchant": "药店" });
        let ev = &BankSpendAdapter.adapt(&raw).unwrap()[0];
        assert_eq!(ev.kind, "spend");
        assert_eq!(ev.privacy, Privacy::LocalOnly);
        assert_eq!(ev.attr_f64("amount"), Some(268.0));
    }

    #[test]
    fn dirty_line_fails_softly() {
        let text = "{\"id\":\"a\",\"ts\":\"2026-12-26T07:00:00+08:00\",\"source\":\"sensor\",\"subject_kind\":\"room\",\"subject_id\":\"kitchen\",\"kind\":\"smoke\"}\nnot-json\n";
        assert!(parse_jsonl(text).is_err());
    }
}
