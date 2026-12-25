//! LLM 客户端抽象与结构化输出解析。
//!
//! 仓库里只带一个 `MockLlm`，真实接云端（OpenAI 兼容 / 豆包 / 本地 vLLM）
//! 只需要实现 `LlmClient` 一个方法，见 docs/architecture.md 的示例。

use chrono::{DateTime, Utc};
use home_ai_core::{Finding, Severity};
use serde::Deserialize;

/// 一次模型调用的输入。
#[derive(Debug, Clone)]
pub struct LlmRequest {
    pub system: String,
    pub user: String,
}

impl LlmRequest {
    pub fn char_len(&self) -> usize {
        self.system.chars().count() + self.user.chars().count()
    }
}

/// 模型客户端。同步接口：家庭场景吞吐很低，不必为了并发把整条链路染成 async。
pub trait LlmClient {
    fn complete(&self, request: &LlmRequest) -> Result<String, String>;
}

/// 假模型：单测与离线演示用，不做任何推理，只按设定返回文本。
#[derive(Debug, Clone)]
pub struct MockLlm {
    reply: String,
    fail: bool,
}

impl MockLlm {
    pub fn new(reply: impl Into<String>) -> Self {
        Self {
            reply: reply.into(),
            fail: false,
        }
    }

    /// 模拟超时/限流，用于验证降级路径。
    pub fn always_failing() -> Self {
        Self {
            reply: String::new(),
            fail: true,
        }
    }
}

impl LlmClient for MockLlm {
    fn complete(&self, _request: &LlmRequest) -> Result<String, String> {
        if self.fail {
            Err("mock: upstream timeout".into())
        } else {
            Ok(self.reply.clone())
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawFinding {
    severity: String,
    title: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    evidence: Vec<String>,
    #[serde(default = "default_confidence")]
    confidence: f32,
    #[serde(default)]
    action: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawReply {
    #[serde(default)]
    findings: Vec<RawFinding>,
}

fn default_confidence() -> f32 {
    0.7
}

/// 解析模型输出。容忍 ```json 围栏和前后废话，只取第一个 `{` 到最后一个 `}`。
pub fn parse_findings(
    reply: &str,
    concern_id: &str,
    now: DateTime<Utc>,
) -> Result<Vec<Finding>, String> {
    let json = extract_json_object(reply).ok_or_else(|| "模型输出里找不到 JSON 对象".to_string())?;
    let parsed: RawReply =
        serde_json::from_str(&json).map_err(|e| format!("模型输出不是合法的 findings JSON: {e}"))?;

    Ok(parsed
        .findings
        .into_iter()
        .enumerate()
        .map(|(idx, raw)| {
            let mut finding = Finding::new(
                format!("{}-{}-{}", concern_id, now.timestamp(), idx),
                concern_id,
                parse_severity(&raw.severity),
                raw.title,
                raw.detail,
                now,
            )
            .with_evidence(raw.evidence)
            .with_confidence(raw.confidence.clamp(0.0, 1.0));
            if let Some(action) = raw.action {
                finding = finding.with_action(action);
            }
            finding
        })
        .collect())
}

fn parse_severity(raw: &str) -> Severity {
    match raw.trim().to_ascii_lowercase().as_str() {
        "critical" | "p0" => Severity::Critical,
        "high" | "p1" => Severity::High,
        "medium" | "p2" => Severity::Medium,
        "low" | "p3" => Severity::Low,
        _ => Severity::Info,
    }
}

fn extract_json_object(reply: &str) -> Option<String> {
    let start = reply.find('{')?;
    let end = reply.rfind('}')?;
    if end <= start {
        return None;
    }
    Some(reply[start..=end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn tolerates_code_fences_and_prose() {
        let reply = "这是分析结果：\n```json\n{\"findings\":[{\"severity\":\"medium\",\"title\":\"睡前刷了 40 分钟平板\"}]}\n```\n以上。";
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let findings = parse_findings(reply, "child", now).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::Medium);
        assert!((findings[0].confidence - 0.7).abs() < f32::EPSILON);
    }

    #[test]
    fn empty_findings_is_valid() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        assert!(parse_findings("{\"findings\":[]}", "ops", now).unwrap().is_empty());
    }

    #[test]
    fn garbage_is_an_error() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        assert!(parse_findings("没有结构化输出", "ops", now).is_err());
    }
}
