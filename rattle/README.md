# Rattle 轨道：可验证的决策核心

这个目录用 [Rattle](https://github.com/anthropics/rattle)（Anthropic 2026-12 开源的研究预览语言）重写了家庭 AI 的**判断部分**：
分级映射、置信度降级、静默时段、冷却窗口。全部是纯函数，带 `requires` / `ensures` 契约。

> ⚠️ 现状：**未经机器校验的草稿**。本仓库 CI 不构建它，因为 Rattle 工具链需要自举
> （4–6 小时 / 12 核 / 32 GiB 内存 / x86-64 + AVX2）。契约按 Rattle 与 AnTT 语法编写，
> 语义与 `crates/notify`、`crates/core` 中的 Rust 实现一一对应。

## 为什么只重写判断，不重写 IO

| 部分 | 适合 Rattle？ | 原因 |
|---|---|---|
| 分级 / 降级 / 静默 / 冷却 | ✅ | 纯函数，几行布尔逻辑，错了就是“该吵不吵、不该吵乱吵” |
| 事件接入、HTTP、模型调用 | ❌ | Rattle 无网络/JSON 生态，且不做 IO 才谈得上可验证 |
| 存储与调度 | ❌ | 属于工程问题，不是正确性问题 |

## 真值表（Rust 实现与 `.rt` 契约共用）

严重度 → 分级：

| severity | info | low | medium | high | critical |
|---|---|---|---|---|---|
| tier | P3 | P3 | P2 | P1 | P0 |

置信度降级（`apply_confidence`）：

| 输入 tier | confidence ≥ min | confidence < min |
|---|---|---|
| P0 | P0 | P1 |
| P1 | P1 | P2 |
| P2 | P2 | P3 |
| P3 | P3 | P3 |

静默判定（`in_quiet_hours`，`start=22, end=7`）：

| 本地小时 | 22 | 23 | 0 | 6 | 7 | 12 |
|---|---|---|---|---|---|---|
| 判定 | true | true | true | true | false | false |

穿透（`may_pierce_quiet`）：P0 ✅ / P1 ✅ / P2 ❌ / P3 ❌。

投递（`should_deliver`）= 冷却已过 **且**（可穿透 **或** 不在静默时段）。

## 怎么校验

```sh
# 1) 自举 Rattle 工具链（一次性的，4–6 小时）
git clone https://github.com/anthropics/rattle
cd rattle && (cd antt && rustup target add x86_64-unknown-linux-musl) && ./bootstrap.sh

# 2) 回到本仓库
bazel build //rattle:policy
```

构建通过即表示 `src/lib.rt` 里的契约全部成立；任何一条 `ensures` 被违反都会让 build 失败。

## 待补

- `specs/`：把 `tier_rank`、`quiet_window`、`cooldown_ok` 写成 AnTT 定义，供更强的契约引用
- 证明 `Router::dispatch` 的闸门顺序：静默内 P2 永不 `sent`、冷却内永不重复投递
- 用 `#[test]` 把上表固化成可执行向量
