//! Prompt 构建：把“主题 + 增量事件 + 热路径命中”压成一次低成本调用。
//!
//! 三个细节决定成本与稳定性：
//! 1. 只送增量，不送全量历史（历史结论由 checkpoint 承载）。
//! 2. 事件压成一行（`Event::summary`），预算按字符算，超了就从最旧的开始丢，
//!    但会明确告诉模型“更早的 N 条已省略”，避免模型以为家里没动静。
//! 3. `LocalOnly` 事件只计数、不进正文，隐私边界在拼 prompt 之前就生效。

use crate::llm::LlmRequest;
use chrono::DateTime;
use home_ai_core::{Concern, Event, Privacy, Signal};

/// 输出契约，单独抽出来便于版本管理与回归测试。
pub const OUTPUT_CONTRACT: &str = r#"只输出一个 JSON 对象，不要 Markdown、不要解释：
{"findings":[{"severity":"critical|high|medium|low|info","title":"不超过 20 字","detail":"两三句，说明依据与变化趋势","evidence":["事件id"],"confidence":0.0,"action":"建议动作，可留空"}]}
没有值得说的事就输出 {"findings":[]}。"#;

const SYSTEM_PROMPT: &str = "你是家庭 AI 分析器，服务于一个普通三口之家加一位老人。\
你只根据给定的事件做增量判断：找异常、找趋势变化、找被忽略的小事。\
规则：\n\
1. 不做医疗诊断，不给用药剂量建议，只描述现象并建议“去问医生/带去医院”。\n\
2. 单条事件通常不值得报警；要么有明确危险，要么有趋势变化。\n\
3. 结论必须能追溯到 evidence 里的 event id，禁止编造事件。\n\
4. 语气像家里人说话，简短、具体、可执行。";

/// 生成一次调用的请求。
pub fn build(
    concern: &Concern,
    delta: &[Event],
    signals: &[Signal],
    budget_chars: usize,
) -> LlmRequest {
    let now = delta
        .last()
        .map(|e| e.ts)
        .or_else(|| signals.last().map(|s| s.ts))
        .unwrap_or_else(chrono::Utc::now);

    let mut sections: Vec<String> = Vec::new();
    sections.push(format!("【现在】{}", now.format("%Y-%m-%d %H:%M UTC")));
    sections.push(format!("【关注主题】{}", concern.title));
    sections.push(format!("【目标】{}", concern.goal));
    sections.push(format!("【责任人】{}", concern.owner));

    if !signals.is_empty() {
        let mut lines = Vec::new();
        for signal in signals {
            lines.push(format!(
                "- [{}] {} {} (evidence: {})",
                signal.severity.code(),
                signal.rule_id,
                signal.title,
                signal.evidence.join(",")
            ));
        }
        sections.push(format!(
            "【热路径命中 {} 条】\n{}",
            signals.len(),
            lines.join("\n")
        ));
    }

    let (event_lines, local_only, truncated) = render_events(delta, budget_chars);
    if local_only > 0 {
        sections.push(format!(
            "【隐私】另有 {local_only} 条仅本地事件未上传，只参与计数：不要假设内容"
        ));
    }
    if truncated > 0 {
        sections.push(format!("【省略】更早的 {truncated} 条事件已省略"));
    }
    sections.push(format!(
        "【新增事件 {} 条】\n{}",
        delta.len(),
        if event_lines.is_empty() {
            "（无）".to_string()
        } else {
            event_lines.join("\n")
        }
    ));
    sections.push(OUTPUT_CONTRACT.to_string());

    LlmRequest {
        system: SYSTEM_PROMPT.to_string(),
        user: sections.join("\n\n"),
    }
}

/// 从最新往前填，直到预算用尽。返回（正文行、仅本地事件数、被省略数）。
fn render_events(delta: &[Event], budget_chars: usize) -> (Vec<String>, usize, usize) {
    let mut local_only = 0usize;
    let mut used = 0usize;
    let mut lines: Vec<String> = Vec::new();
    let mut dropped = 0usize;

    for event in delta.iter().rev() {
        if event.privacy == Privacy::LocalOnly {
            local_only += 1;
            continue;
        }
        let line = format!("- {} (id={})", event.summary(), event.id);
        let cost = line.chars().count();
        if used + cost > budget_chars && !lines.is_empty() {
            dropped += 1;
            continue;
        }
        used += cost;
        lines.push(line);
    }

    lines.reverse();
    (lines, local_only, dropped)
}

/// 把时间转成可读时间戳（保留原样，便于人工核对）。
pub fn stamp(ts: DateTime<chrono::Utc>) -> String {
    ts.format("%Y-%m-%d %H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use home_ai_core::{Severity, SourceKind, SubjectKind};

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 26, hour, 0, 0).unwrap()
    }

    fn concern() -> Concern {
        Concern::new("health", "老人健康", "盯住夜间起夜与用药", "me")
    }

    fn motion(id: &str, hour: u32) -> Event {
        Event::new(
            id,
            at(hour),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "motion",
        )
        .with_attr("member", "grandma")
    }

    #[test]
    fn prompt_carries_goal_and_events() {
        let req = build(&concern(), &[motion("e1", 2)], &[], 1000);
        assert!(req.user.contains("盯住夜间起夜与用药"));
        assert!(req.user.contains("id=e1"));
        assert!(req.system.contains("不做医疗诊断"));
    }

    #[test]
    fn local_only_events_are_counted_not_uploaded() {
        let secret = motion("e2", 3).with_privacy(Privacy::LocalOnly);
        let req = build(&concern(), &[secret], &[], 1000);
        assert!(!req.user.contains("id=e2"));
        assert!(req.user.contains("仅本地事件"));
    }

    #[test]
    fn budget_drops_oldest_first() {
        let events: Vec<Event> = (0..50)
            .map(|i| motion(&format!("e{i}"), (i % 20) as u32))
            .collect();
        let req = build(&concern(), &events, &[], 200);
        assert!(req.user.contains("已省略"));
        assert!(req.user.contains("id=e49"));
    }

    #[test]
    fn signals_are_rendered_with_evidence() {
        let signal = Signal {
            rule_id: "agg.night_wake".into(),
            concern_id: "health".into(),
            severity: Severity::High,
            title: "grandma 夜间起夜 3 次".into(),
            dedupe_key: "k".into(),
            evidence: vec!["e1".into()],
            ts: at(4),
        };
        let req = build(&concern(), &[], &[signal], 1000);
        assert!(req.user.contains("热路径命中 1 条"));
        assert!(req.user.contains("agg.night_wake"));
    }
}
