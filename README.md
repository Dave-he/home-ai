# home-ai

**给家庭用的实时 AI：事件流进，判断出，只在该吵的时候吵。**

![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange)
![Rattle](https://img.shields.io/badge/Rattle-research%20preview-blueviolet)
![License](https://img.shields.io/badge/license-Apache--2.0-blue)

家庭里每天有几百条信号——门窗、烟感、水浸、手环、体温、冰箱、喂食器、路由器、银行流水——
真正需要当天处理的通常不超过 3 件。市面上的两条路都不够用：纯规则写不全、写了会吵；
定时轮询 LLM 又慢又贵。这个项目试的是第三条路：

```text
事件流驱动 → 分层流处理 → AI 增量分析 → 分级实时通知 → 低频批量复盘
```

- **实时性**来自事件流（毫秒级热路径），不来自模型。
- **智力**来自模型，但只让它看增量，不让它看全量历史。
- **克制**来自分级：P0 才打电话，P2 攒着说，P3 只进复盘。

## 架构

```mermaid
flowchart LR
    A[接入<br/>HA / MQTT / Webhook / 银行] --> N[归一化 Event]
    N --> H[热路径<br/>单事件规则]
    N --> W[温窗口<br/>滚动聚合]
    N --> D[增量窗口<br/>按关注主题]
    H --> S[Signal]
    W --> S
    S --> AI[增量分析<br/>LLM / 本地兜底]
    D --> AI
    AI --> F[Finding<br/>带证据链]
    F --> R[分级通知<br/>去重 · 静默 · 升级]
    F --> B[日/周复盘]
    R --> U((人))
    B --> U
```

| 层 | 延迟 | 成本 | 干什么 |
|---|---|---|---|
| 热路径 | ms | 0 | 烟雾、水浸、燃气、跌倒、门磁布防 |
| 温窗口 | s | 0 | 夜间起夜次数、冰箱开门时长、24h 消费 |
| 增量分析 | 秒 | token | 趋势、异常、说人话、给建议 |
| 分级通知 | ms | 0 | 去重 / 静默 / 通道 / 升级 |
| 批量复盘 | 分钟 | 一次大调用 | 日报、趋势、明天可以做的一件事 |

细节见 [docs/architecture.md](docs/architecture.md)。

## 60 秒上手

```sh
git clone https://github.com/Dave-he/home-ai && cd home-ai
cargo run -- demo
```

`demo` 回放一个普通工作日（22 条事件），两轮增量分析、一次升级、一份日报。节选：

```text
── 回合 1 · 15 条事件 ──
  · 03:50 motion bathroom
    ⚡ 热路径 [high] grandma 夜间起夜 3 次
  · 05:55 water_leak bathroom
    ⚡ 热路径 [critical] 地面/管道漏水
  ...
  [P0] 地面/管道漏水  ·  safety  ·  conf 0.75
        证据：e05
  [P1] grandma 夜间起夜 3 次  ·  health  ·  conf 0.75
  [P2] 冰箱门未关 6 分钟  ·  ops  ·  conf 0.75
  ↳ P2 宠物粮仓余量偏低 · buffered（静默时段，转入摘要）
  ⇧ 升级 P0：体温达到发热线（P1 在 30 分钟内未确认）

──────── 日复盘 ────────
# 家庭日报 · 2026-12-26
**一句话**：今天共 22 条事件，AI 记下 11 条结论（紧急 1 / 值得看 10 / 小事 0），打扰 10 次、攒下 1 条。
```

回放自己的事件流：

```sh
cargo run -- replay examples/scenarios/day-in-home.jsonl
```

事件格式（每行一个 JSON）见 [examples/scenarios](examples/scenarios/day-in-home.jsonl)。

## 仓库结构

```text
crates/
  core/       领域模型：Event / Signal / Concern / Finding / Notification
  ingest/     接入：Webhook、Home Assistant、银行流水、JSONL 回放
  pipeline/   热路径规则 + 温窗口聚合
  analyser/   增量分析：checkpoint、prompt 预算、隐私裁剪、降级
  notify/     分级通知：四档、去重、静默、升级
  review/     日/周复盘（Markdown）
  app/        CLI：demo / replay
rattle/       决策核心的契约化实现（Rattle，研究预览，见下）
docs/         架构、数据模型、通知策略、路线图、Rattle 轨道
config/       关注主题配置（7 个主题）
```

## 四个设计要点

1. **增量，不是全量**：每个关注主题各有一个游标（`Checkpoint`），每轮只把新事件 + 热路径命中送进模型。
   prompt 有字符预算，超了丢最旧的，但会明说“更早的 N 条已省略”——否则模型会把“没看到”当成“没发生”。
2. **结论必须可追溯**：`Finding.evidence` 装的是真实事件 id，用户点开能看到“AI 凭什么这么说”。
3. **隐私在出网前处理**：`LocalOnly` 事件在拼 prompt 之前就被替换成计数，影像与金额永不出内网。
4. **失败不装死**：模型超时或返回非法 JSON 时降级到本地启发式，并在结论里写明“模型不可用”。

## Rattle 轨道

判断部分（分级、置信度降级、静默、冷却）用 [Rattle](https://github.com/anthropics/rattle) 写成了带
`requires`/`ensures` 契约的版本：[`rattle/src/lib.rt`](rattle/src/lib.rt)。

需要说明的现实：Rattle 目前是研究预览，只支持 x86-64 Linux、无包注册表、工具链自举需要 4–6 小时，
**不接受外部贡献**。所以它承担“可信核心”的表达，Rust 承担“真的能跑”。
取舍与推进门槛见 [docs/rattle-track.md](docs/rattle-track.md)。

## 路线图

M0 最小闭环已完成；M1 持久化与真实通道；M2 规则 DSL 与阈值自学习；M3 本地模型与多模态。
详见 [docs/roadmap.md](docs/roadmap.md)。

## 参与

Issue / PR 都欢迎。改 `crates/notify` 的判定逻辑时，请同步更新 `rattle/src/lib.rt` 的契约——
两边共用同一张真值表（[rattle/README.md](rattle/README.md)）。

## License

Apache-2.0
