//! `home-ai` 命令行入口。
//!
//! 两个子命令，覆盖“看得懂”和“跑得通”：
//!
//! - `home-ai demo`：回放一天的家庭事件，打印每个回合的分级投递与日复盘。
//! - `home-ai replay <events.jsonl>`：回放你自己的事件流，格式见 examples/scenarios。
//!
//! 这里刻意不引入 async runtime 和 Web 框架：最小闭环只需要证明
//! “事件进 → 判断出 → 打扰分级 → 复盘沉淀”这条链路成立，接入层是 M1 的事。

use chrono::{DateTime, Duration, Utc};
use home_ai_analyser::llm::LlmRequest;
use home_ai_analyser::{heuristic::HeuristicAnalyser, prompt, Analyser, Checkpoint};
use home_ai_core::{
    Concern, Event, Finding, Notification, Privacy, Signal, SourceKind, SubjectKind,
};
use home_ai_ingest::{local_time, parse_jsonl};
use home_ai_notify::{ConsoleChannel, Delivery, QuietHours, Router};
use home_ai_pipeline::{local_hour, DeltaWindow, Pipeline};
use home_ai_review::{daily, DigestInput};
use serde::Deserialize;
use std::collections::HashMap;

const EXAMPLE_CONFIG: &str = include_str!("../../../config/home.example.json");

#[derive(Debug, Clone, Deserialize)]
struct QuietConfig {
    start_hour: u32,
    end_hour: u32,
}

#[derive(Debug, Clone, Deserialize)]
struct Config {
    tz_offset_hours: i32,
    quiet_hours: QuietConfig,
    concerns: Vec<Concern>,
}

impl Config {
    fn example() -> Self {
        serde_json::from_str(EXAMPLE_CONFIG).expect("内置示例配置必须可解析")
    }

    fn load(path: Option<&str>) -> Result<Self, String> {
        match path {
            Some(path) => {
                let text = std::fs::read_to_string(path)
                    .map_err(|e| format!("读取配置 {path} 失败: {e}"))?;
                serde_json::from_str(&text).map_err(|e| format!("配置 {path} 不是合法 JSON: {e}"))
            }
            None => Ok(Self::example()),
        }
    }

    fn quiet_hours(&self) -> QuietHours {
        QuietHours {
            start_hour: self.quiet_hours.start_hour,
            end_hour: self.quiet_hours.end_hour,
            tz_offset_hours: self.tz_offset_hours,
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config_arg = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str);

    match args.first().map(String::as_str) {
        None | Some("demo") => {
            let config = Config::load(config_arg).unwrap_or_else(|err| die(&err));
            let events = day_scenario();
            println!("家庭 AI · 事件流 → 分层处理 → 增量分析 → 分级通知 → 批量复盘");
            println!(
                "配置：{} 个关注主题 / 静默 {}:00–{}:00 / UTC+{}",
                config.concerns.len(),
                config.quiet_hours.start_hour,
                config.quiet_hours.end_hour,
                config.tz_offset_hours
            );
            simulate(&config, events, true);
        }
        Some("replay") => {
            let Some(path) = args.get(1).filter(|p| !p.starts_with("--")) else {
                die("用法：home-ai replay <events.jsonl> [--config config/home.json]");
            };
            let config = Config::load(config_arg).unwrap_or_else(|err| die(&err));
            let text = std::fs::read_to_string(path)
                .unwrap_or_else(|err| die(&format!("读取 {path} 失败: {err}")));
            let events = parse_jsonl(&text).unwrap_or_else(|err| die(&err));
            println!("回放 {} 条事件 · {}", events.len(), path);
            simulate(&config, events, false);
        }
        Some("--help") | Some("-h") | Some("help") => print_help(),
        Some(other) => die(&format!("未知命令 {other}，试试 home-ai --help")),
    }
}

fn print_help() {
    println!(
        "home-ai — 家庭实时 AI\n\n\
         用法：\n\
           home-ai demo                              回放内置的一天\n\
           home-ai replay <events.jsonl>             回放自己的事件流\n\
           home-ai replay <events.jsonl> --config c  指定关注主题配置\n\n\
         事件格式（每行一个 JSON）：\n\
           {{\"id\":\"e1\",\"ts\":\"2026-12-26T05:55:00+08:00\",\"source\":\"sensor\",\n\
             \"subject_kind\":\"room\",\"subject_id\":\"bathroom\",\"kind\":\"water_leak\",\n\
             \"privacy\":\"redacted\",\"attrs\":{{\"active\":true}}}}"
    );
}

fn die(message: &str) -> ! {
    eprintln!("错误：{message}");
    std::process::exit(1)
}

/// 一次回放的结果，供后续（M2 的指标、回归测试）复用。
#[allow(dead_code)]
struct RunReport {
    findings: Vec<Finding>,
    deliveries: Vec<Delivery>,
}

fn simulate(config: &Config, events: Vec<Event>, verbose: bool) -> RunReport {
    let mut pipeline = Pipeline::new(config.tz_offset_hours);
    let mut window = DeltaWindow::new();
    let mut pending_signals: HashMap<String, Vec<Signal>> = HashMap::new();
    let mut analyser = HeuristicAnalyser::new();
    let mut checkpoints: HashMap<String, Checkpoint> = config
        .concerns
        .iter()
        .map(|concern| (concern.id.clone(), Checkpoint::new(&concern.id)))
        .collect();
    let mut router = Router::new(config.quiet_hours()).with_channel(Box::new(ConsoleChannel));

    let mut findings: Vec<Finding> = Vec::new();
    let mut deliveries: Vec<Delivery> = Vec::new();

    if events.is_empty() {
        println!("（没有事件）");
        return RunReport {
            findings,
            deliveries,
        };
    }

    // 以本地 12:00 为界分成两轮，用来演示“增量”而不是“全量重算”。
    let mid = events
        .iter()
        .position(|e| local_hour(e.ts, config.tz_offset_hours) >= 12)
        .unwrap_or(events.len());
    let rounds = [mid, events.len()];
    let mut start = 0usize;

    for (round_idx, end) in rounds.iter().enumerate() {
        if *end <= start {
            continue;
        }
        println!("\n── 回合 {} · {} 条事件 ──", round_idx + 1, end - start);

        for event in &events[start..*end] {
            let signals = pipeline.observe(event);
            window.route(event, &config.concerns);
            println!(
                "  · {} {} {}",
                local_hm(event.ts, config.tz_offset_hours),
                event.kind,
                event.subject_id
            );
            for signal in &signals {
                println!("    ⚡ 热路径 [{}] {}", signal.severity.code(), signal.title);
                pending_signals
                    .entry(signal.concern_id.clone())
                    .or_default()
                    .push(signal.clone());
            }
        }

        // 增量分析：每个主题只看自己的游标之后的新事件。
        println!("  ── 分析 ──");
        for concern in &config.concerns {
            let signals = pending_signals.remove(&concern.id).unwrap_or_default();
            let delta = window.take(&concern.id);
            if delta.is_empty() && signals.is_empty() {
                continue;
            }
            let checkpoint = checkpoints
                .entry(concern.id.clone())
                .or_insert_with(|| Checkpoint::new(&concern.id));
            let delta = checkpoint.take_delta(&delta);
            let now = delta
                .last()
                .map(|e| e.ts)
                .or_else(|| signals.last().map(|s| s.ts))
                .unwrap_or_else(Utc::now);

            if verbose && round_idx == 0 && concern.id == "health" {
                print_prompt_preview(&prompt::build(concern, &delta, &signals, 1200));
            }

            let new_findings = analyser.analyse(concern, &delta, &signals, now);
            for finding in new_findings {
                let notification = Notification::new(finding.clone(), concern, now);
                let delivery = router.dispatch(&notification, concern.policy.cooldown_min);
                println!(
                    "  ↳ {} {} · {}（{}）",
                    delivery.tier.code(),
                    delivery.title,
                    delivery.status.as_str(),
                    delivery.reason
                );
                deliveries.push(delivery);
                findings.push(finding);
            }
        }

        // P1 没被确认 → 下一轮之前升级。
        if let Some(next_event) = events.get(*end) {
            for escalated in router.escalate(next_event.ts, 30) {
                println!(
                    "  ⇧ 升级 P0：{}（{}）",
                    escalated.finding.title, escalated.why
                );
            }
        }
        start = *end;
    }

    let date = events
        .last()
        .map(|e| {
            (e.ts + Duration::hours(config.tz_offset_hours as i64))
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_default();
    let digest = daily(&DigestInput {
        date: &date,
        findings: &findings,
        deliveries: &deliveries,
        event_count: events.len(),
    });
    println!("\n──────── 日复盘 ────────\n{digest}");

    RunReport {
        findings,
        deliveries,
    }
}

fn local_hm(ts: DateTime<Utc>, tz_offset_hours: i32) -> String {
    (ts + Duration::hours(tz_offset_hours as i64))
        .format("%H:%M")
        .to_string()
}

fn print_prompt_preview(request: &LlmRequest) {
    println!("  ── 送给模型的增量 prompt（节选）──");
    for line in request.user.lines().take(12) {
        println!("  │ {line}");
    }
}

/// 内置演示：一个普通工作日的 22 条事件。
///
/// 覆盖六类主题：安全、老人健康、孩子、账务、设备运维、宠物。
fn day_scenario() -> Vec<Event> {
    let d = |h: u32, m: u32| local_time(2026, 12, 26, h, m);
    vec![
        Event::new(
            "e01",
            d(0, 42),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "motion",
        )
        .with_attr("member", "grandma"),
        Event::new(
            "e02",
            d(2, 15),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "motion",
        )
        .with_attr("member", "grandma"),
        Event::new(
            "e03",
            d(3, 50),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "motion",
        )
        .with_attr("member", "grandma"),
        Event::new(
            "e04",
            d(5, 30),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "motion",
        )
        .with_attr("member", "grandma"),
        Event::new(
            "e05",
            d(5, 55),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "water_leak",
        )
        .with_attr("active", true),
        Event::new(
            "e06",
            d(6, 20),
            SourceKind::Sensor,
            SubjectKind::Room,
            "bathroom",
            "water_leak",
        )
        .with_attr("active", false),
        Event::new(
            "e07",
            d(7, 10),
            SourceKind::Device,
            SubjectKind::Device,
            "router",
            "device_status",
        )
        .with_attr("online", false)
        .with_attr("last_seen_min", 12.0),
        Event::new(
            "e08",
            d(7, 40),
            SourceKind::App,
            SubjectKind::Member,
            "grandma",
            "medication",
        )
        .with_attr("taken", false)
        .with_attr("drug", "降压药"),
        Event::new(
            "e09",
            d(8, 5),
            SourceKind::Bank,
            SubjectKind::Account,
            "cmb-8821",
            "spend",
        )
        .with_attr("amount", 68.0)
        .with_attr("merchant", "菜市场"),
        Event::new(
            "e10",
            d(8, 30),
            SourceKind::Device,
            SubjectKind::Device,
            "fridge",
            "fridge",
        )
        .with_attr("open", true),
        Event::new(
            "e11",
            d(8, 36),
            SourceKind::Device,
            SubjectKind::Device,
            "fridge",
            "fridge",
        )
        .with_attr("open", false),
        Event::new(
            "e12",
            d(9, 0),
            SourceKind::Device,
            SubjectKind::Device,
            "pet_feeder",
            "pet_feeder",
        )
        .with_attr("level_pct", 8.0)
        .with_attr("pet", "momo"),
        Event::new(
            "e13",
            d(10, 0),
            SourceKind::Bank,
            SubjectKind::Account,
            "cmb-8821",
            "spend",
        )
        .with_attr("amount", 398.0)
        .with_attr("merchant", "药房"),
        Event::new(
            "e14",
            d(10, 40),
            SourceKind::Wearable,
            SubjectKind::Member,
            "baobao",
            "temperature",
        )
        .with_attr("celsius", 38.4),
        Event::new(
            "e15",
            d(11, 30),
            SourceKind::Bank,
            SubjectKind::Account,
            "cmb-8821",
            "spend",
        )
        .with_attr("amount", 42.0)
        .with_attr("merchant", "水果店"),
        Event::new(
            "e16",
            d(13, 10),
            SourceKind::Bank,
            SubjectKind::Account,
            "cmb-8821",
            "spend",
        )
        .with_attr("amount", 2400.0)
        .with_attr("merchant", "家电"),
        Event::new(
            "e17",
            d(15, 0),
            SourceKind::Sensor,
            SubjectKind::Room,
            "living_room",
            "motion",
        )
        .with_attr("member", "baobao"),
        Event::new(
            "e18",
            d(16, 20),
            SourceKind::Sensor,
            SubjectKind::Room,
            "front_door",
            "door",
        )
        .with_attr("active", true)
        .with_attr("armed", false),
        Event::new(
            "e19",
            d(18, 0),
            SourceKind::Bank,
            SubjectKind::Account,
            "cmb-8821",
            "spend",
        )
        .with_attr("amount", 5200.0)
        .with_attr("merchant", "体检套餐"),
        Event::new(
            "e20",
            d(21, 10),
            SourceKind::Camera,
            SubjectKind::Device,
            "camera_living",
            "device_status",
        )
        .with_attr("online", false)
        .with_privacy(Privacy::LocalOnly),
        Event::new(
            "e21",
            d(22, 40),
            SourceKind::App,
            SubjectKind::Member,
            "baobao",
            "sleep_start",
        )
        .with_attr("via", "bed_sensor"),
        Event::new(
            "e22",
            d(23, 5),
            SourceKind::Device,
            SubjectKind::Device,
            "pet_feeder",
            "pet_feeder",
        )
        .with_attr("level_pct", 4.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_loads_and_covers_six_concerns() {
        let config = Config::example();
        assert!(config.concerns.len() >= 6);
        assert!(config.concerns.iter().any(|c| c.id == "safety"));
        assert!(config.concerns.iter().any(|c| c.id == "health"));
    }

    #[test]
    fn demo_scenario_is_sorted_in_time() {
        let events = day_scenario();
        assert_eq!(events.len(), 22);
        assert!(events.windows(2).all(|w| w[0].ts <= w[1].ts));
    }
}
