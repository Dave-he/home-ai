# 数据模型

一句话：**事件是事实，信号是可疑，结论要证据，通知要理由，复盘要趋势。**

```mermaid
stateDiagram-v2
    Event --> Signal: 热路径 / 温窗口命中
    Event --> DeltaWindow: 按关注主题分流
    DeltaWindow --> Finding: 增量分析
    Signal --> Finding: 增量分析（带证据）
    Finding --> Notification: 分级 + 判定
    Notification --> Sent: 通过四道闸门
    Notification --> Buffered: 静默/低置信
    Notification --> Dropped: 冷却中/重复
    Sent --> Digest: 日/周复盘
    Buffered --> Digest
```

## 1. 核心结构

| 概念 | 代码位置 | 一句话 | 关键字段 |
|---|---|---|---|
| `Event` | `crates/core` | 不可变的事实 | `id` `ts` `source` `subject` `kind` `privacy` `attrs` |
| `Signal` | `crates/core` | 规则命中的可疑点，不是结论 | `rule_id` `concern_id` `severity` `dedupe_key` `evidence` |
| `Concern` | `crates/core` | 一个“你希望 AI 替你盯住的事” | `goal` `watch_kinds` `owner` `policy` |
| `Finding` | `crates/core` | 分析结论 | `severity` `title` `detail` `evidence` `confidence` `action` |
| `Notification` | `crates/core` | 待投递的通知 | `tier` `why` |
| `Delivery` | `crates/notify` | 投递结果与原因 | `channel` `status` `reason` |
| `Digest` | `crates/review` | 日/周复盘 Markdown | 统计 + 结论 + 明日一件事 |

## 2. 枚举

`SourceKind`：`sensor` `device` `app` `bank` `wearable` `calendar` `camera` `manual` `derived`

`SubjectKind`：`member` `room` `device` `pet` `account` `household`

`Privacy`：`local_only` `redacted` `cloud_ok`（默认 `redacted`）

`Severity`：`info` `low` `medium` `high` `critical` → `Tier`：`P3` `P3` `P2` `P1` `P0`

## 3. 事件示例

```json
{
  "id": "e05",
  "ts": "2026-12-25T21:55:00Z",
  "source": "sensor",
  "subject_kind": "room",
  "subject_id": "bathroom",
  "kind": "water_leak",
  "privacy": "redacted",
  "attrs": { "active": true }
}
```

`attrs` 是开放字段，但**归一化键名**要稳定，否则规则和 prompt 都会碎：

| kind | 约定字段 |
|---|---|
| `motion` | `member`（可选）、`lux` |
| `water_leak` / `smoke` / `gas` | `active` |
| `door` | `active`、`armed` |
| `medication` | `taken`、`drug` |
| `temperature` | `celsius` |
| `sleep_start` | `via` |
| `fridge` | `open` |
| `pet_feeder` | `level_pct` |
| `spend` | `amount`、`merchant` |
| `device_status` | `online` |

## 4. 关注主题（配置）

主题是配置单元：加一个主题，等于加一段长期目标 + 一组触发条件 + 一套打扰策略。

```json
{
  "id": "health",
  "title": "老人健康",
  "goal": "盯住夜间起夜频次、用药是否按时、白天活动量骤降。变化比单次数值重要。",
  "watch_kinds": ["motion", "medication", "weight", "blood_pressure"],
  "owner": "me",
  "policy": {
    "min_confidence": 0.65,
    "quiet_hours_bypass": true,
    "escalate_after_min": 45,
    "cooldown_min": 240
  }
}
```

`watch_kinds` 支持前缀通配（`sleep_*`）。

## 5. 落盘建议（M1）

```sql
CREATE TABLE events (
  id           TEXT PRIMARY KEY,
  ts           TEXT NOT NULL,           -- RFC3339 UTC
  source       TEXT NOT NULL,
  subject_kind TEXT NOT NULL,
  subject_id   TEXT NOT NULL,
  kind         TEXT NOT NULL,
  privacy      TEXT NOT NULL,
  attrs        TEXT NOT NULL            -- JSON
);
CREATE INDEX idx_events_ts ON events(ts);

CREATE TABLE concerns (
  id     TEXT PRIMARY KEY,
  config TEXT NOT NULL                  -- JSON
);

CREATE TABLE checkpoints (
  concern_id TEXT PRIMARY KEY,
  last_seen  TEXT,
  rounds     INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE findings (
  id          TEXT PRIMARY KEY,
  concern_id  TEXT NOT NULL,
  severity    TEXT NOT NULL,
  title       TEXT NOT NULL,
  detail      TEXT NOT NULL,
  confidence  REAL NOT NULL,
  action      TEXT,
  evidence    TEXT NOT NULL,            -- JSON 数组
  created_at  TEXT NOT NULL
);

CREATE TABLE deliveries (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  finding_id TEXT NOT NULL,
  tier       TEXT NOT NULL,
  channel    TEXT NOT NULL,
  status     TEXT NOT NULL,             -- sent | buffered | dropped | failed
  reason     TEXT NOT NULL,
  created_at TEXT NOT NULL
);
```

三条设计原则：

- **事件只追加不改写**（append-only），复盘永远能重算。
- **结论与投递分表**：一条结论可能被多次投递（升级、改通道），审计要看全序列。
- **隐私标签随事件落盘**，不要等到出网前才判断——那时往往已经晚了。

## 6. 不变量（后续用 Rattle 证明）

1. `tier` 单调：`downgrade` 只会让它更不打扰。
2. 冷却期内同一 `dedupe_key` 不再投递。
3. 静默时段内，`tier > P1` 的结论一定进入 `buffered`，不会 `sent`。
4. `evidence` 非空才允许 `P0/P1`。

这四条正是 `rattle/src/lib.rt` 里的契约（见 [rattle-track.md](rattle-track.md)）。
