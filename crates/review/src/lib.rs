//! `home-ai-review` — 低频批量复盘。
//!
//! 实时推送只能解决“现在要不要管”，解决不了“这个月家里到底怎么了”。
//! 复盘层是唯一有权限看全量历史的地方，它做三件事：
//! 1. 把当天被打断的事、和被打断后没处理的事放在一起看。
//! 2. 给出跨天的趋势（同一主题这周第几次）。
//! 3. 每天只留一个“明天可以做的一件事”，避免变成任务清单。
//!
//! 复盘输出是 Markdown —— 能直接贴进飞书文档、也能被下一轮 prompt 当上下文。

use home_ai_core::{Finding, Severity};
use home_ai_notify::{Delivery, Status};

pub struct DigestInput<'a> {
    /// 例如 `2026-12-26`。
    pub date: &'a str,
    pub findings: &'a [Finding],
    pub deliveries: &'a [Delivery],
    pub event_count: usize,
}

/// 生成日复盘 Markdown。
pub fn daily(input: &DigestInput) -> String {
    let mut out = String::new();
    out.push_str(&format!("# 家庭日报 · {}\n\n", input.date));

    let critical = input
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Critical)
        .count();
    let notable: Vec<&Finding> = input
        .findings
        .iter()
        .filter(|f| matches!(f.severity, Severity::High | Severity::Medium))
        .collect();
    let minor: Vec<&Finding> = input
        .findings
        .iter()
        .filter(|f| matches!(f.severity, Severity::Low | Severity::Info))
        .collect();
    let dropped = input
        .deliveries
        .iter()
        .filter(|d| d.status == Status::Dropped)
        .count();
    let buffered = input
        .deliveries
        .iter()
        .filter(|d| d.status == Status::Buffered)
        .count();

    out.push_str(&format!(
        "**一句话**：今天共 {} 条事件，AI 记下 {} 条结论（紧急 {} / 值得看 {} / 小事 {}），打扰 {} 次、攒下 {} 条、去重 {} 条。\n\n",
        input.event_count,
        input.findings.len(),
        critical,
        notable.len(),
        minor.len(),
        input
            .deliveries
            .iter()
            .filter(|d| d.status == Status::Sent)
            .count(),
        buffered,
        dropped
    ));

    if !notable.is_empty() {
        out.push_str("## 值得看一眼\n\n");
        for finding in &notable {
            out.push_str(&format!(
                "- **{}**（{}，置信度 {:.2}）\n  {}\n",
                finding.title,
                finding.severity.code(),
                finding.confidence,
                finding.detail
            ));
            if let Some(action) = &finding.action {
                out.push_str(&format!("  - 建议：{action}\n"));
            }
            if !finding.evidence.is_empty() {
                out.push_str(&format!("  - 证据：`{}`\n", finding.evidence.join("`, `")));
            }
        }
        out.push('\n');
    }

    if !minor.is_empty() {
        out.push_str("## 只进复盘的小事\n\n");
        for finding in &minor {
            out.push_str(&format!("- {}（{}）\n", finding.title, finding.concern_id));
        }
        out.push('\n');
    }

    if let Some(action) = tomorrow_action(input.findings) {
        out.push_str(&format!("## 明天可以做的一件事\n\n{action}\n\n"));
    }

    out.push_str("---\n\n*由 home-ai 生成：事件流 → 规则 → 增量分析 → 分级通知 → 批量复盘。*\n");
    out
}

/// 从今天的结论里挑一件最值得动手的事。
fn tomorrow_action(findings: &[Finding]) -> Option<String> {
    let mut candidates: Vec<&Finding> = findings.iter().filter(|f| f.action.is_some()).collect();
    candidates.sort_by_key(|f| {
        std::cmp::Reverse(f.confidence as i32 * 100 + severity_weight(f.severity))
    });
    candidates
        .first()
        .and_then(|f| f.action.clone().map(|a| format!("{} —— {}", f.title, a)))
}

fn severity_weight(severity: Severity) -> i32 {
    match severity {
        Severity::Critical => 50,
        Severity::High => 30,
        Severity::Medium => 20,
        Severity::Low => 10,
        Severity::Info => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use home_ai_core::Tier;

    #[test]
    fn digest_counts_and_sections() {
        let findings = vec![
            Finding::new(
                "f1",
                "health",
                Severity::High,
                "夜间起夜 3 次",
                "较上周上升",
                Utc::now(),
            )
            .with_action("明早问一句"),
            Finding::new("f2", "child", Severity::Low, "入睡偏晚", "23:40", Utc::now()),
        ];
        let deliveries = vec![
            Delivery {
                title: "夜间起夜 3 次".into(),
                concern_id: "health".into(),
                tier: Tier::P1,
                channel: "console".into(),
                status: Status::Sent,
                reason: "severity=high".into(),
            },
            Delivery {
                title: "入睡偏晚".into(),
                concern_id: "child".into(),
                tier: Tier::P3,
                channel: "-".into(),
                status: Status::Buffered,
                reason: "静默时段".into(),
            },
        ];
        let md = daily(&DigestInput {
            date: "2026-12-26",
            findings: &findings,
            deliveries: &deliveries,
            event_count: 42,
        });
        assert!(md.contains("家庭日报 · 2026-12-26"));
        assert!(md.contains("打扰 1 次"));
        assert!(md.contains("明天可以做的一件事"));
        assert!(md.contains("明早问一句"));
    }

    #[test]
    fn quiet_day_still_renders() {
        let md = daily(&DigestInput {
            date: "2026-12-26",
            findings: &[],
            deliveries: &[],
            event_count: 0,
        });
        assert!(md.contains("AI 记下 0 条结论"));
    }
}
