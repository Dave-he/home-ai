//! `home-ai-notify` — 分级实时通知。
//!
//! 通知系统的目标不是“把消息发出去”，而是**在正确的时间用正确的强度打扰人**。
//! 家庭场景里打扰的代价极高：一次误报就会让人关掉全部推送。
//!
//! 四道闸门，从硬到软：
//!
//! 1. 分级：P0 立即多通道，P1 单通道实时，P2 攒着一起发，P3 只进复盘。
//! 2. 去重：同一件事在冷却期内只发一次（家庭里“设备离线”往往连报十条）。
//! 3. 静默：P0 之外不穿透 22:30–07:00；穿透的只有“会伤到人”的事。
//! 4. 升级：P1 在 `escalate_after_min` 内没被确认 → 升 P0（见 `Router::escalate`）。

use chrono::{DateTime, Timelike, Utc};
use home_ai_core::{Notification, Tier};
use std::collections::HashMap;

/// 静默时段（本地小时，左闭右开；跨零点用 `start > end` 表示）。
#[derive(Debug, Clone, Copy)]
pub struct QuietHours {
    pub start_hour: u32,
    pub end_hour: u32,
    pub tz_offset_hours: i32,
}

impl Default for QuietHours {
    fn default() -> Self {
        Self {
            start_hour: 22,
            end_hour: 7,
            tz_offset_hours: 8,
        }
    }
}

impl QuietHours {
    pub fn contains(&self, ts: DateTime<Utc>) -> bool {
        let local = ((ts.hour() as i32 + self.tz_offset_hours) % 24 + 24) % 24;
        let local = local as u32;
        if self.start_hour <= self.end_hour {
            local >= self.start_hour && local < self.end_hour
        } else {
            local >= self.start_hour || local < self.end_hour
        }
    }
}

/// 投递结果。复盘和调试都靠它：为什么发了、为什么没发。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Sent,
    /// 静默时段或不满足条件，攒到下一轮摘要。
    Buffered,
    /// 明确不发（重复、置信度不足等）。
    Dropped,
    Failed,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Sent => "sent",
            Status::Buffered => "buffered",
            Status::Dropped => "dropped",
            Status::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Delivery {
    pub title: String,
    pub concern_id: String,
    pub tier: Tier,
    pub channel: String,
    pub status: Status,
    pub reason: String,
}

/// 通道。新接一个通道（飞书、企业微信、短信、电话、HomePod TTS）只需实现它。
pub trait Channel {
    fn name(&self) -> &'static str;
    fn accepts(&self, tier: Tier) -> bool;
    fn send(&self, notification: &Notification) -> Result<(), String>;
}

/// 空通道：接受全部级别但不做任何投递。
///
/// 用于单测、“只看统计不发消息”的演练模式（`--dry-run`）。
#[derive(Debug, Default)]
pub struct NullChannel;

impl Channel for NullChannel {
    fn name(&self) -> &'static str {
        "null"
    }

    fn accepts(&self, _tier: Tier) -> bool {
        true
    }

    fn send(&self, _notification: &Notification) -> Result<(), String> {
        Ok(())
    }
}

/// 控制台通道：把通知打到 stdout，演示与本地调试用。
#[derive(Debug, Default)]
pub struct ConsoleChannel;

impl Channel for ConsoleChannel {
    fn name(&self) -> &'static str {
        "console"
    }

    fn accepts(&self, tier: Tier) -> bool {
        tier <= Tier::P2
    }

    fn send(&self, notification: &Notification) -> Result<(), String> {
        let finding = &notification.finding;
        println!(
            "\n  [{}] {}  ·  {}  ·  conf {:.2}",
            notification.tier.code(),
            finding.title,
            finding.concern_id,
            finding.confidence
        );
        if !finding.detail.is_empty() {
            println!("        {}", finding.detail);
        }
        if let Some(action) = &finding.action {
            println!("        建议：{action}");
        }
        if !finding.evidence.is_empty() {
            println!("        证据：{}", finding.evidence.join(", "));
        }
        Ok(())
    }
}

/// 飞书机器人通道（骨架）。
///
/// 刻意不在这里发 HTTP：网络调用要带重试、限流和签名校验，属于 M1 的任务。
/// 当前实现打印将要发送的 payload，`dry_run=false` 时会返回错误提示未接线，
/// 保证“看起来发了但其实没发”不会静默发生。
#[derive(Debug, Clone)]
pub struct FeishuChannel {
    pub webhook_url: String,
    pub dry_run: bool,
}

impl Channel for FeishuChannel {
    fn name(&self) -> &'static str {
        "feishu"
    }

    fn accepts(&self, tier: Tier) -> bool {
        tier <= Tier::P1
    }

    fn send(&self, notification: &Notification) -> Result<(), String> {
        let payload = serde_json::json!({
            "msg_type": "text",
            "content": { "text": format!(
                "【{}】{}\n{}\n证据：{}",
                notification.tier.code(),
                notification.finding.title,
                notification.finding.detail,
                notification.finding.evidence.join(", ")
            )},
        });
        if self.dry_run {
            println!("  [feishu:dry-run] {}", payload);
            Ok(())
        } else {
            Err(format!(
                "feishu 通道尚未接线（webhook={}），见 docs/roadmap.md M1",
                self.webhook_url
            ))
        }
    }
}

/// 通知路由器。
pub struct Router {
    pub quiet: QuietHours,
    channels: Vec<Box<dyn Channel>>,
    cooldown: HashMap<String, DateTime<Utc>>,
    /// 待升级的 P1：（标题，首次投递时间，通知本体）。
    pending: Vec<(String, DateTime<Utc>, Notification)>,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router")
            .field("quiet", &self.quiet)
            .field(
                "channels",
                &self.channels.iter().map(|c| c.name()).collect::<Vec<_>>(),
            )
            .field("pending", &self.pending.len())
            .finish()
    }
}

impl Router {
    pub fn new(quiet: QuietHours) -> Self {
        Self {
            quiet,
            channels: Vec::new(),
            cooldown: HashMap::new(),
            pending: Vec::new(),
        }
    }

    pub fn with_channel(mut self, channel: Box<dyn Channel>) -> Self {
        self.channels.push(channel);
        self
    }

    /// 主入口：过四道闸门，返回投递结果。
    pub fn dispatch(&mut self, notification: &Notification, cooldown_min: u32) -> Delivery {
        let finding = &notification.finding;
        let key = format!("{}:{}", finding.concern_id, finding.title);

        if let Some(last) = self.cooldown.get(&key) {
            let elapsed = notification.created_at - *last;
            if elapsed < chrono::Duration::minutes(cooldown_min as i64) {
                return Delivery {
                    title: finding.title.clone(),
                    concern_id: finding.concern_id.clone(),
                    tier: notification.tier,
                    channel: "-".into(),
                    status: Status::Dropped,
                    reason: format!("冷却中（{cooldown_min} 分钟内已提醒过）"),
                };
            }
        }

        if notification.tier > Tier::P1 && self.quiet.contains(notification.created_at) {
            return Delivery {
                title: finding.title.clone(),
                concern_id: finding.concern_id.clone(),
                tier: notification.tier,
                channel: "-".into(),
                status: Status::Buffered,
                reason: "静默时段，转入摘要".into(),
            };
        }

        // P0 走全通道，其余走第一个接受的通道。
        let targets: Vec<&Box<dyn Channel>> = self
            .channels
            .iter()
            .filter(|c| c.accepts(notification.tier))
            .collect();
        if targets.is_empty() {
            return Delivery {
                title: finding.title.clone(),
                concern_id: finding.concern_id.clone(),
                tier: notification.tier,
                channel: "-".into(),
                status: Status::Failed,
                reason: "没有可用通道".into(),
            };
        }

        let mut last = Delivery {
            title: finding.title.clone(),
            concern_id: finding.concern_id.clone(),
            tier: notification.tier,
            channel: targets[0].name().to_string(),
            status: Status::Sent,
            reason: notification.why.clone(),
        };

        for channel in targets {
            if let Err(err) = channel.send(notification) {
                last = Delivery {
                    status: Status::Failed,
                    channel: channel.name().to_string(),
                    reason: err,
                    ..last
                };
                return last;
            }
            if notification.tier != Tier::P0 {
                break;
            }
        }

        self.cooldown.insert(key, notification.created_at);

        if notification.tier == Tier::P1 {
            self.pending.push((
                finding.title.clone(),
                notification.created_at,
                notification.clone(),
            ));
        }
        last
    }

    /// 批量投递，返回（已发送，未发送）。
    pub fn dispatch_all(
        &mut self,
        items: Vec<(Notification, u32)>,
    ) -> (Vec<Delivery>, Vec<Delivery>) {
        let mut sent = Vec::new();
        let mut buffered = Vec::new();
        for (notification, cooldown_min) in items {
            let delivery = self.dispatch(&notification, cooldown_min);
            match delivery.status {
                Status::Sent => sent.push(delivery),
                _ => buffered.push(delivery),
            }
        }
        (sent, buffered)
    }

    /// 升级：P1 超时未确认 → 返回需要升为 P0 的通知。
    pub fn escalate(&mut self, now: DateTime<Utc>, after_min: u32) -> Vec<Notification> {
        if after_min == 0 {
            return Vec::new();
        }
        let mut upgraded = Vec::new();
        let mut keep = Vec::new();
        for (title, first_seen, notification) in self.pending.drain(..) {
            if now - first_seen >= chrono::Duration::minutes(after_min as i64) {
                let mut escalated = notification.clone();
                escalated.tier = Tier::P0;
                escalated.why = format!(
                    "P1 在 {} 分钟内未确认，升级为 P0（原时间 {}）",
                    after_min,
                    first_seen.format("%H:%M")
                );
                upgraded.push(escalated);
            } else {
                keep.push((title, first_seen, notification));
            }
        }
        self.pending = keep;
        upgraded
    }

    /// 确认一条 P1，避免被升级。
    pub fn acknowledge(&mut self, title: &str) -> bool {
        let before = self.pending.len();
        self.pending.retain(|(t, _, _)| t != title);
        self.pending.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use home_ai_core::{Concern, Finding, Severity};
    use std::cell::RefCell;

    struct Recorder {
        seen: std::rc::Rc<RefCell<Vec<String>>>,
    }

    impl Channel for Recorder {
        fn name(&self) -> &'static str {
            "recorder"
        }
        fn accepts(&self, _tier: Tier) -> bool {
            true
        }
        fn send(&self, n: &Notification) -> Result<(), String> {
            self.seen.borrow_mut().push(n.finding.title.clone());
            Ok(())
        }
    }

    fn at(hour: u32) -> DateTime<Utc> {
        // 本地 08:00 起算，避免正好落在静默时段
        Utc.with_ymd_and_hms(2026, 12, 26, hour, 0, 0).unwrap()
    }

    fn notification(severity: Severity, confidence: f32, ts: DateTime<Utc>) -> Notification {
        let concern = Concern::new("ops", "家庭运维", "盯住设备异常", "me");
        let finding = Finding::new("f1", "ops", severity, "路由器离线", "已离线 12 分钟", ts)
            .with_confidence(confidence);
        Notification::new(finding, &concern, ts)
    }

    #[test]
    fn duplicate_within_cooldown_is_dropped() {
        let mut router =
            Router::new(QuietHours::default()).with_channel(Box::new(NullChannel));
        let n = notification(Severity::Medium, 0.9, at(3));
        let first = router.dispatch(&n, 60);
        assert_eq!(first.status, Status::Sent);
        let second = router.dispatch(&n, 60);
        assert_eq!(second.status, Status::Dropped);
    }

    #[test]
    fn low_tier_is_buffered_during_quiet_hours() {
        let mut router =
            Router::new(QuietHours::default()).with_channel(Box::new(NullChannel));
        // UTC 15:00 = 本地 23:00，落在静默时段
        let n = notification(Severity::Medium, 0.9, at(15));
        assert_eq!(router.dispatch(&n, 0).status, Status::Buffered);
    }

    #[test]
    fn critical_pierces_quiet_hours() {
        let mut router =
            Router::new(QuietHours::default()).with_channel(Box::new(NullChannel));
        let n = notification(Severity::Critical, 0.95, at(15));
        assert_eq!(router.dispatch(&n, 0).status, Status::Sent);
    }

    #[test]
    fn p1_escalates_when_unacknowledged() {
        let mut router =
            Router::new(QuietHours::default()).with_channel(Box::new(NullChannel));
        let n = notification(Severity::High, 0.9, at(3));
        router.dispatch(&n, 0);
        let upgraded = router.escalate(at(4), 30);
        assert_eq!(upgraded.len(), 1);
        assert_eq!(upgraded[0].tier, Tier::P0);
        assert_eq!(router.escalate(at(5), 30).len(), 0);
    }

    #[test]
    fn recorder_channel_receives_all_tiers() {
        let seen = std::rc::Rc::new(RefCell::new(Vec::new()));
        let mut router = Router::new(QuietHours::default())
            .with_channel(Box::new(Recorder { seen: seen.clone() }));
        router.dispatch(&notification(Severity::Critical, 0.9, at(3)), 0);
        assert_eq!(seen.borrow().len(), 1);
    }
}
