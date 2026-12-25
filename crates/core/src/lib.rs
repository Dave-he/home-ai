//! `home-ai-core` — 家庭 AI 的领域模型。
//!
//! 这一层不做任何 IO，只定义四个核心概念及其关系：
//!
//! ```text
//! Event（事件）──hot rule──► Signal（命中）──┐
//!    │                                        ├─► Finding（AI 分析结论）──► Notification（分级通知）
//!    └──────────delta window──────────────────┘                                    │
//!                                                                        Digest（批量复盘）
//! ```
//!
//! 设计约束：
//! 1. `Event` 是最小事实，不可变；一切结论都能回溯到 `Finding.evidence` 里的 event id。
//! 2. 隐私等级挂在事件上，出家门之前就按等级裁剪，而不是靠下游自觉。
//! 3. 严重度五档 → 通知四档，映射集中在 `Tier::from_severity`，避免各处各写一套。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 事件 id。用调用方给的字符串，方便和上游系统（HA、银行流水、手环）对齐。
pub type EventId = String;

/// 事件来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// 物理传感器：门磁、烟感、水浸、人体存在。
    Sensor,
    /// 智能家电/设备状态：冰箱、喂食器、路由器。
    Device,
    /// 第三方 App / 家庭自建面板。
    App,
    /// 银行、支付流水。
    Bank,
    /// 手环、体脂秤、血压计。
    Wearable,
    /// 日程、校历、值班表。
    Calendar,
    /// 摄像头结构化事件（人形、哭声、跌倒）。
    Camera,
    /// 人工录入。
    Manual,
    /// 由其他事件推导出来的中间事件（例如窗口聚合结果）。
    Derived,
}

/// 事件主体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectKind {
    Member,
    Room,
    Device,
    Pet,
    Account,
    Household,
}

/// 隐私等级，决定这条事件能否离开家庭内网。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Privacy {
    /// 只允许本地规则与本地模型处理，任何情况下不出网。
    LocalOnly,
    /// 脱敏后（去掉人名、金额尾数、原始影像）可以交给云端模型。
    #[default]
    Redacted,
    /// 可以直接交给云端模型。
    CloudOk,
}

/// 严重度五档，越低越紧急。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub fn code(self) -> &'static str {
        match self {
            Severity::Critical => "critical",
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
            Severity::Info => "info",
        }
    }
}

/// 规范化后的事件。所有适配器（Webhook / MQTT / 银行短信解析）都收敛到这一种结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: EventId,
    pub ts: DateTime<Utc>,
    pub source: SourceKind,
    pub subject_kind: SubjectKind,
    pub subject_id: String,
    /// 归一化后的事件类型，例如 `smoke`、`motion`、`spend`、`medication`、`sleep_start`。
    pub kind: String,
    #[serde(default)]
    pub privacy: Privacy,
    #[serde(default)]
    pub attrs: Value,
}

impl Event {
    pub fn new(
        id: impl Into<EventId>,
        ts: DateTime<Utc>,
        source: SourceKind,
        subject_kind: SubjectKind,
        subject_id: impl Into<String>,
        kind: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            ts,
            source,
            subject_kind,
            subject_id: subject_id.into(),
            kind: kind.into(),
            privacy: Privacy::default(),
            attrs: Value::Null,
        }
    }

    pub fn with_attr(mut self, key: &str, value: impl Into<Value>) -> Self {
        if !self.attrs.is_object() {
            self.attrs = Value::Object(serde_json::Map::new());
        }
        if let Value::Object(map) = &mut self.attrs {
            map.insert(key.to_string(), value.into());
        }
        self
    }

    pub fn with_privacy(mut self, privacy: Privacy) -> Self {
        self.privacy = privacy;
        self
    }

    pub fn attr_str(&self, key: &str) -> Option<&str> {
        self.attrs.get(key).and_then(Value::as_str)
    }

    pub fn attr_f64(&self, key: &str) -> Option<f64> {
        self.attrs.get(key).and_then(Value::as_f64)
    }

    pub fn attr_bool(&self, key: &str) -> Option<bool> {
        self.attrs.get(key).and_then(Value::as_bool)
    }

    /// 压成一行紧凑文本，给 LLM prompt 用。家庭事件流里事件密度高，省 token 就是省钱。
    pub fn summary(&self) -> String {
        let mut line = format!(
            "{} [{}] {}:{} {}",
            self.ts.format("%m-%d %H:%M"),
            source_tag(self.source),
            subject_tag(self.subject_kind),
            self.subject_id,
            self.kind
        );
        if let Value::Object(map) = &self.attrs {
            let pairs: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{k}={}", compact_value(v)))
                .collect();
            if !pairs.is_empty() {
                line.push(' ');
                line.push_str(&pairs.join(" "));
            }
        }
        line
    }
}

fn source_tag(source: SourceKind) -> &'static str {
    match source {
        SourceKind::Sensor => "sensor",
        SourceKind::Device => "device",
        SourceKind::App => "app",
        SourceKind::Bank => "bank",
        SourceKind::Wearable => "wearable",
        SourceKind::Calendar => "calendar",
        SourceKind::Camera => "camera",
        SourceKind::Manual => "manual",
        SourceKind::Derived => "derived",
    }
}

fn subject_tag(kind: SubjectKind) -> &'static str {
    match kind {
        SubjectKind::Member => "member",
        SubjectKind::Room => "room",
        SubjectKind::Device => "device",
        SubjectKind::Pet => "pet",
        SubjectKind::Account => "account",
        SubjectKind::Household => "household",
    }
}

fn compact_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 热路径规则的命中结果：还没到“结论”的程度，只是一个可疑点。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Signal {
    pub rule_id: String,
    pub concern_id: String,
    pub severity: Severity,
    pub title: String,
    /// 去重键：同一件事在冷却期内只提醒一次。
    pub dedupe_key: String,
    pub evidence: Vec<EventId>,
    pub ts: DateTime<Utc>,
}

/// 单个关注主题的打扰策略。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConcernPolicy {
    /// 置信度低于这个值的结论不主动推送，只进复盘。
    pub min_confidence: f32,
    /// 是否允许穿透静默时段（只有 P0/P1 有意义）。
    pub quiet_hours_bypass: bool,
    /// P1 多久没有确认就升级为 P0（分钟），0 表示不升级。
    pub escalate_after_min: u32,
    /// 同一 dedupe_key 的冷却时间（分钟）。
    pub cooldown_min: u32,
}

impl Default for ConcernPolicy {
    fn default() -> Self {
        Self {
            min_confidence: 0.6,
            quiet_hours_bypass: true,
            escalate_after_min: 30,
            cooldown_min: 120,
        }
    }
}

/// 关注主题：一个“你希望 AI 替你盯住的事”。
///
/// 主题是家庭 AI 的配置单元 —— 加一个主题，等于给系统加一段长期记忆和一小组触发条件。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Concern {
    pub id: String,
    pub title: String,
    /// 自然语言目标，直接进 prompt。写得越具体，AI 的判断越稳。
    pub goal: String,
    /// 关心的事件类型，用于增量窗口的过滤。
    pub watch_kinds: Vec<String>,
    /// 责任人：结论默认推给谁。
    pub owner: String,
    #[serde(default)]
    pub policy: ConcernPolicy,
}

impl Concern {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        goal: impl Into<String>,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            goal: goal.into(),
            watch_kinds: Vec::new(),
            owner: owner.into(),
            policy: ConcernPolicy::default(),
        }
    }

    pub fn watch(mut self, kinds: &[&str]) -> Self {
        self.watch_kinds = kinds.iter().map(|k| k.to_string()).collect();
        self
    }

    pub fn with_policy(mut self, policy: ConcernPolicy) -> Self {
        self.policy = policy;
        self
    }
}

/// 通知分级。P0 打断人，P3 只进复盘。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Tier {
    /// 立即多通道触达 + 电话，例如漏水、烟雾、老人跌倒。
    P0,
    /// 实时单通道推送，例如夜间起夜异常、儿童发烧。
    P1,
    /// 聚合推送，例如“今天有 3 件小事”。
    P2,
    /// 只进日/周复盘，不推送。
    P3,
}

impl Tier {
    pub fn code(self) -> &'static str {
        match self {
            Tier::P0 => "P0",
            Tier::P1 => "P1",
            Tier::P2 => "P2",
            Tier::P3 => "P3",
        }
    }

    /// 严重度 → 分级的唯一映射点。
    pub fn from_severity(severity: Severity) -> Self {
        match severity {
            Severity::Critical => Tier::P0,
            Severity::High => Tier::P1,
            Severity::Medium => Tier::P2,
            Severity::Low | Severity::Info => Tier::P3,
        }
    }

    pub fn downgrade(self) -> Self {
        match self {
            Tier::P0 => Tier::P1,
            Tier::P1 => Tier::P2,
            Tier::P2 => Tier::P3,
            Tier::P3 => Tier::P3,
        }
    }
}

/// AI 分析产出的结论。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    pub concern_id: String,
    pub severity: Severity,
    pub title: String,
    pub detail: String,
    /// 证据链：引用原始事件 id，用户点开能看到“AI 凭什么这么说”。
    pub evidence: Vec<EventId>,
    pub confidence: f32,
    /// 建议动作，可空。家庭环境里“建议”比“告警”更可用。
    pub action: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl Finding {
    pub fn new(
        id: impl Into<String>,
        concern_id: impl Into<String>,
        severity: Severity,
        title: impl Into<String>,
        detail: impl Into<String>,
        created_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.into(),
            concern_id: concern_id.into(),
            severity,
            title: title.into(),
            detail: detail.into(),
            evidence: Vec::new(),
            confidence: 0.8,
            action: None,
            created_at,
        }
    }

    pub fn with_evidence(mut self, evidence: Vec<EventId>) -> Self {
        self.evidence = evidence;
        self
    }

    pub fn with_confidence(mut self, confidence: f32) -> Self {
        self.confidence = confidence;
        self
    }

    pub fn with_action(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }

    /// 分级的最终决定：先按严重度，再按置信度降级。
    ///
    /// 低置信度的结论不打扰人 —— 这是家庭场景里最容易翻车的地方（狼来了）。
    pub fn tier(&self, concern: &Concern) -> Tier {
        let base = Tier::from_severity(self.severity);
        if self.confidence < concern.policy.min_confidence {
            base.downgrade()
        } else {
            base
        }
    }
}

/// 一条待投递的通知。
#[derive(Debug, Clone)]
pub struct Notification {
    pub finding: Finding,
    pub tier: Tier,
    /// 为什么定到这个级别，投递日志里可解释。
    pub why: String,
    pub created_at: DateTime<Utc>,
}

impl Notification {
    pub fn new(finding: Finding, concern: &Concern, now: DateTime<Utc>) -> Self {
        let tier = finding.tier(concern);
        let why = format!(
            "severity={} confidence={:.2} policy.min={:.2}",
            finding.severity.code(),
            finding.confidence,
            concern.policy.min_confidence
        );
        Self {
            finding,
            tier,
            why,
            created_at: now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 26, hour, 0, 0).unwrap()
    }

    #[test]
    fn summary_is_compact_and_stable() {
        let ev = Event::new(
            "e1",
            t(8),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "motion",
        )
        .with_attr("lux", 12);
        assert_eq!(ev.summary(), "12-26 08:00 [sensor] room:bathroom motion lux=12");
    }

    #[test]
    fn low_confidence_gets_downgraded() {
        let concern = Concern::new("health", "老人健康", "盯住夜间起夜与用药", "me").with_policy(
            ConcernPolicy {
                min_confidence: 0.7,
                ..Default::default()
            },
        );
        let f = Finding::new("f1", "health", Severity::High, "起夜增多", "3 次", t(7))
            .with_confidence(0.5);
        assert_eq!(f.tier(&concern), Tier::P2);
        let f2 = f.with_confidence(0.9);
        assert_eq!(f2.tier(&concern), Tier::P1);
    }

    #[test]
    fn critical_maps_to_p0() {
        assert_eq!(Tier::from_severity(Severity::Critical), Tier::P0);
        assert_eq!(Tier::P2.downgrade(), Tier::P3);
    }

    #[test]
    fn event_round_trips_through_json() {
        let ev = Event::new(
            "e2",
            t(9),
            SourceKind::Bank,
            SubjectKind::Account,
            "cmb-8821",
            "spend",
        )
        .with_attr("amount", 128.5)
        .with_privacy(Privacy::LocalOnly);
        let raw = serde_json::to_string(&ev).unwrap();
        let back: Event = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.kind, "spend");
        assert_eq!(back.privacy, Privacy::LocalOnly);
        assert_eq!(back.attr_f64("amount"), Some(128.5));
    }
}
