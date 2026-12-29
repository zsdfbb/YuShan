# 重复工具调用批的跳过与提醒（repeat-nudge）— As-built

> 性质：**实际建成记录**。日期：2026-12-22 ｜ 基线 `bed64de`（本轮改动在其上）。
> 上游：无独立 arch 目录（quick 流程，设计直接定稿于接口契约）；同族提醒通道见
> `docs/design-final/task-latency-levers.md`（A4 / A6）与 `docs/design-final/turn-budget-and-retry.md`（空响应重试）。

## 一句话

低量化本地模型常见的死循环是「一轮又一轮发同一个工具调用」。本项在循环侧加一道：
**同一回合内连续同形（工具名 + 参数）的工具调用批达到阈值后，该批跳过不执行，并在下一轮请求末尾补一条提醒**，
让模型换做法或汇报，而不是把同一调用烧到 `max_rounds`。

## 落点

```text
crates/ys-loop/src/repeat.rs        新增：batch_signature 纯函数 + RepeatTracker 状态机 + 单测
crates/ys-loop/src/lib.rs           pub mod repeat
crates/ys-loop/src/basic.rs         REPEAT_NUDGE_PROMPT / REPEAT_TOOL_NOTICE、repeat_signature、
                                    TurnScratch.repeat、build_round_request 注入分支、
                                    approve_or_skip_repeated（Step 9a）、5 条端到端测试
crates/ys-component/src/limits.rs   RunLimits.repeat_nudge_at（默认 0）+ DEFAULT_REPEAT_NUDGE_AT = 3
crates/ys-event/src/event.rs        AdviceKind::Repeat（serde "repeat"）+ 字面量钩子测试
apps/ys-agent/src/config.rs         config.toml 顶层键 repeat_nudge_at（sanitize_uint 下限 0）+ 访问器
apps/ys-agent/src/main.rs           resolve_limits 接 repeat_nudge_at + 测试
apps/ys-agent/src/init.rs           init 模板顶层键行
apps/ys-agent/src/subagent.rs       advice_kind_label 补 Repeat => "repeat" + 转录测试
```

## 关键行为（实现期定死，勿凭直觉改）

**① 库面默认 `0` = 关闭，app 侧显式给 `3`。** `RunLimits::repeat_nudge_at` 的库面默认必须是 `0`
（老调用方逐字节不变，同 A4 / A6 的承重默认）；app 侧 `resolve_limits` 从 `config.repeat_nudge_at()`
取值（缺省 `DEFAULT_REPEAT_NUDGE_AT = 3`）。`0` 时 `RepeatTracker::observe` 恒返回 `false`，
不跳过、不发提醒、不产生 `AdviceInjected`。

**② 签名只看「工具名 + 规范化参数 JSON」，不看正文。** `batch_signature`（`crates/ys-loop/src/repeat.rs`）
按序拼接 `name + 分隔符 + args.to_string()`；`serde_json::Map` 键序确定（BTreeMap），
故同参不同键序 ⇒ 同签名，同名不同参 / 不同名 ⇒ 不同签名。空批（本轮无工具调用）
返回 `None` ⇒ 清零连续计数（不会把不相邻的同形批拼成连串）。

**③ 命中后跳过执行、但保持配对完整。** `approve_or_skip_repeated`（`basic.rs:960`）在 `observe` 命中时
把整批 `outcomes` 置为 `REPEAT_TOOL_NOTICE` 的 `is_error` 结果、返回空 `pending` ⇒
**不进执行段、不发 `ToolCall` 事件**（同审批被拒的先例），但每个 `ToolUse` 仍有配对 `ToolResult`
（回喂消息按 `tool_call_id` 配对，不放宽 ADR-0001）。跳过**不消耗**工具超时、无副作用。

**④ 同一连串只提醒一次；换签名、空批或截断批都会重新起算。** `RepeatTracker` 记 `last` / `consecutive` / `nudged`；
到阈值置 `nudge`（下一轮取走），同一连串后续轮继续跳过但不再重复提醒（避免每轮刷屏）。
换签名调 `reset_streak`（连同 `nudged` 归零）。**接线层**：`run_round` 的 `tool_calls.is_empty()` 分支与
截断批分支都调 `turn.repeat.reset()` —— 否则中间夹一轮无工具调用（空响应重试 / 轮边界插话拉回）时
`observe` 根本不会被调到，隔轮同形会被拼成一个连串（deep review P1 修）。阈值不翻倍（同 narration，不是 A4/A6 的 ×2 语义）。

**⑤ 提醒只进当轮请求、不落 session。** 走既有 `inject_advice` 通道（`AdviceInjected { kind: Repeat, round, threshold }`），
在 `build_round_request` 的优先级链中位于 `final_report > repeat > narration > A4 > A6`：
收卷轮指令优先（`if let Some(cause) = final_report` 分支先行，该轮不取重复提醒标志），每条请求至多一条提醒。
提醒文本 `REPEAT_NUDGE_PROMPT` 点名「同参重复、本批未执行、换做法或汇报」。

**⑥ `AdviceKind::Repeat` 的 serde 字面量是 `"repeat"`。** 经 `--json` 输出 ⇒ 对外契约；
`advice_kind_label`（转录 `## Advice` 节）必须同步补分支（穷举 match，编译器守）。

## 测试与验证

- **ys-component**：`reminder_thresholds_default_to_zero` 补 `repeat_nudge_at` 库默认 0 与 `DEFAULT_REPEAT_NUDGE_AT == 3`。
- **ys-loop 单元（repeat.rs）**：签名键序不敏感 / 参数敏感；阈值 3 命中并持续跳过、同连串只提醒一次、换签名重新起算；
  空批清零；阈值 0 关闭；`clear_nudge` 只作废提醒不影响跳过。
- **ys-loop 端到端（basic.rs）**：N1 默认 0 关闭（同形照常执行、无提醒）；N2 阈值 3 恰一条提醒（round 4、threshold 3、不落 session）；
  N3 命中跳过（执行 1 次、3 个 ToolUse 都配对、2 条 is_error 用 `REPEAT_TOOL_NOTICE`）；
  N4 不同参数不命中；N5 收卷轮优先（同轮只收卷指令）+ 对照组证明去掉收卷提示词时 Repeat 会注入；
  N6 空批重置 clause：经空响应重试的中间无工具轮后，同形批不接上一连串（阈值 3 下不命中）。
- **ys-event**：`advice_kind_repeat_serializes_as_snake_case`（`"repeat"` + roundtrip）。
- **ys-agent**：config 标量解析（含 `0` 与非法值逐条丢弃）、缺省回落；`resolve_limits` 接线与显式 `0` 关闭；
  转录标签 `kind=repeat`。
- **变异验证（已实测）**：把 `RepeatTracker::observe` 命中返回改 `false` ⇒ 4 条用例红；
  删 `build_round_request` 的 repeat 注入分支 ⇒ N2 红；删 `run_round` 空批分支的 `turn.repeat.reset()` ⇒ N6 红。
- **全量回归**：`./scripts/par-test.sh` 通过（含函数长度 lint）；`cargo clippy` 对改动文件无新告警；
  新增代码 `cargo fmt --check` 干净（仓库既有无关 fmt 漂移未触碰）。

## 同错自停（错误通道，与批通道两条并列）

同一回合内**连续同形的工具错误**达到同一阈值后，**只提醒不跳过**（两通道共享 `Streak` 与
`take_nudge`/`nudge`，但语义不同：批通道跳过执行，错误通道照常执行）。

- `error_signature`（`repeat.rs:121`）：每份错误结果拼 `工具名 + 归一化错文`，全部失败才算一批错；
  任一份成功 ⇒ `None`（清零）。
- `normalize_error`（`:137`）：四类 `sandbox_denied` / `invalid_input` / `nonzero_exit`（带 stderr 首行）
  / `other` —— 同错不同参归为一类，同参不同错不归。
- `observe_error`（`:90`）：阈值 `0` 时恒不提醒；命中只置 `nudge`，**不**给 `pending` 置空
  （与 `observe` 的跳过相对）。
- 接线：`collapse_tool_results` 多收一个 `&mut RepeatTracker`（`basic.rs:1233`）。

## 明确未做

- 流式生成中途打断（第二层，需适配器流解码层配合）；新 `StopReason` 收场变体；改写已 append 的重复正文；
  采样参数透传（`temperature` 等仍硬编码 0.7）。
