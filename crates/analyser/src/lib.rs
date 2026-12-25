//! `home-ai-analyser` — AI 增量分析层。
//!
//! 关键取舍：**不做全量重算**。
//!
//! ```text
//! 上一次分析点 ──delta（只看新增事件）──► LLM ──► 结构化 findings
//!        ▲                                          │
//!        └────────── checkpoint 前移 ◄───────────────┘
//! ```
//!
//! 家庭事件流的平均信息密度很低（一天几百条，真正有用的个位数），
//! 每条都单独问一次模型既贵又吵。所以按“关注主题”切增量窗口：
//! 每个主题各自记住自己读到哪儿，下一轮只把新事件 + 热路径命中一起送进去。
//!
//! 两条硬约束写在这一层：
//! 1. 隐私：`LocalOnly` 事件不出网，进 prompt 前替换成计数，不进正文。
//! 2. 可用性：LLM 超时/返回非法 JSON 时，自动降级到本地启发式，
//!    并**不**把“模型挂了”包装成“家里没事”。

use chrono::{DateTime, Utc};
use home_ai_core::{Concern, Event, Finding, Signal};

pub mod heuristic;
pub mod llm;
pub mod prompt;

pub use llm::{LlmClient, LlmRequest};
use heuristic::HeuristicAnalyser;
use prompt::build as build_prompt;

/// 分析器接口。实现方可以是云端 LLM、本地小模型，或纯规则。
pub trait Analyser {
    fn analyse(
        &mut self,
        concern: &Concern,
        delta: &[Event],
        signals: &[Signal],
        now: DateTime<Utc>,
    ) -> Vec<Finding>;
}

/// 每个主题的增量游标。生产实现应落盘（见 docs/roadmap.md M1）。
#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub concern_id: String,
    pub last_seen: Option<DateTime<Utc>>,
    pub rounds: u64,
}

impl Checkpoint {
    pub fn new(concern_id: &str) -> Self {
        Self {
            concern_id: concern_id.to_string(),
            last_seen: None,
            rounds: 0,
        }
    }

    /// 从增量窗口里切出“游标之后”的事件；游标随之前移。
    pub fn take_delta(&mut self, window: &[Event]) -> Vec<Event> {
        let mut delta: Vec<Event> = match self.last_seen {
            Some(cursor) => window.iter().filter(|e| e.ts > cursor).cloned().collect(),
            None => window.to_vec(),
        };
        delta.sort_by_key(|e| e.ts);
        if let Some(last) = delta.last() {
            self.last_seen = Some(last.ts);
        }
        self.rounds += 1;
        delta
    }
}

/// 云端/本地 LLM 分析器：构建增量 prompt、解析结构化输出，失败即降级。
pub struct LlmAnalyser<C: LlmClient> {
    client: C,
    fallback: HeuristicAnalyser,
    /// prompt 的字符预算，控制单次成本。
    budget_chars: usize,
    /// 最近一次使用的 prompt，便于调试与回放。
    pub last_prompt: Option<LlmRequest>,
}

impl<C: LlmClient> LlmAnalyser<C> {
    pub fn new(client: C) -> Self {
        Self {
            client,
            fallback: HeuristicAnalyser::new(),
            budget_chars: 1800,
            last_prompt: None,
        }
    }

    pub fn with_budget(mut self, budget_chars: usize) -> Self {
        self.budget_chars = budget_chars;
        self
    }
}

impl<C: LlmClient> Analyser for LlmAnalyser<C> {
    fn analyse(
        &mut self,
        concern: &Concern,
        delta: &[Event],
        signals: &[Signal],
        now: DateTime<Utc>,
    ) -> Vec<Finding> {
        if delta.is_empty() && signals.is_empty() {
            return Vec::new();
        }
        let request = build_prompt(concern, delta, signals, self.budget_chars);
        let reply = match self.client.complete(&request) {
            Ok(reply) => reply,
            Err(err) => {
                return self.fallback_with_reason(concern, delta, signals, now, &err);
            }
        };
        self.last_prompt = Some(request);
        match llm::parse_findings(&reply, &concern.id, now) {
            Ok(findings) => findings,
            Err(err) => self.fallback_with_reason(concern, delta, signals, now, &err),
        }
    }
}

impl<C: LlmClient> LlmAnalyser<C> {
    fn fallback_with_reason(
        &mut self,
        concern: &Concern,
        delta: &[Event],
        signals: &[Signal],
        now: DateTime<Utc>,
        reason: &str,
    ) -> Vec<Finding> {
        let mut findings = self.fallback.analyse(concern, delta, signals, now);
        for finding in &mut findings {
            finding.detail = format!("{}（模型不可用，本地启发式判定：{reason}）", finding.detail);
            finding.confidence = (finding.confidence * 0.85).min(0.85);
        }
        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use home_ai_core::{Severity, SourceKind, SubjectKind};
    use llm::MockLlm;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 26, 23, 0, 0).unwrap()
    }

    fn concern() -> Concern {
        Concern::new("health", "老人健康", "盯住夜间起夜频次变化", "me").watch(&["motion"])
    }

    fn motion(id: &str, hour: u32) -> Event {
        Event::new(
            id,
            Utc.with_ymd_and_hms(2026, 12, 26, hour, 0, 0).unwrap(),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "motion",
        )
        .with_attr("member", "grandma")
    }

    #[test]
    fn checkpoint_only_returns_new_events() {
        let mut cp = Checkpoint::new("health");
        let delta = cp.take_delta(&[motion("a", 1), motion("b", 3)]);
        assert_eq!(delta.len(), 2);
        let delta2 = cp.take_delta(&[motion("a", 1), motion("b", 3), motion("c", 5)]);
        assert_eq!(delta2.len(), 1);
        assert_eq!(delta2[0].id, "c");
    }

    #[test]
    fn llm_json_output_becomes_findings() {
        let reply = r#"```json
{\"findings\":[{\"severity\":\"high\",\"title\":\"夜间起夜 4 次\",\"detail\":\"较近 7 日均值 1.3 次明显上升\",\"evidence\":[\"a\",\"b\"],\"confidence\":0.82,\"action\":\"明早问一下有没有头晕\"}]}
```"#;
        let mut analyser = LlmAnalyser::new(MockLlm::new(reply));
        let findings = analyser.analyse(&concern(), &[motion("a", 1), motion("b", 4)], &[], now());
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::High);
        assert_eq!(findings[0].evidence, vec!["a", "b"]);
        assert!(analyser.last_prompt.as_ref().unwrap().user.contains("bathroom"));
    }

    #[test]
    fn broken_llm_falls_back_to_heuristic() {
        let mut analyser = LlmAnalyser::new(MockLlm::always_failing());
        let delta = vec![motion("a", 1), motion("b", 2), motion("c", 4)];
        let findings = analyser.analyse(&concern(), &delta, &[], now());
        assert!(!findings.is_empty(), "降级路径必须给出结论");
        assert!(findings[0].detail.contains("本地启发式"));
        assert!(findings[0].confidence <= 0.85);
    }
}
