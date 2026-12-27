# 0094 — `subagent_await`：声明式暂停追问链，等后台子 agent 结果

## Status

accepted（2026-12-24；设计见 [`arch/wait-pause/design.md`](../arch/wait-pause/design.md)）

## 背景

会话 `1798117067_862054242.jsonl` 中，用户两次说「耐心等待」，模型也答「不再轮询」，但 harness 每回合末仍注入「继续推进清单里的未完成项；全部完成后收尾。」（`apps/ys-agent/src/todo_inject.rs:47`），把模型反复推起来查 `subagent_list` / `git status`。

根因不是模型不听话，而是 `goal::decide`（`apps/ys-agent/src/goal.rs:10-52`）只有「取消 / 不可续 / 清单全终态 / Push」四种出口，模型**没有合法的停下方式**。与此同时，子 agent 结果自动起回合的机制已经存在（[ADR-0065](0065-subagent-send-and-auto-turn.md)、`apps/ys-agent/src/app_loop.rs:535-552`），缺的只是「该等的时候不要启动追问链」。

扩展点归类（[`docs/extension-points.md`](../extension-points.md)）：**Tool**（模型决定何时声明等待）+ **Follow-up**（回合结束后系统决定是否再起一轮），与 `todo` 同构，不需要 Hook（[ADR-0014](0014-follow-up-without-hook-system.md)）。

## 决策

1. **新增无参工具 `subagent_await`**，挂在父表 `subagent_plugin.rs` 的 `ORDER_SUBAGENT_AWAIT = 15`（子表不挂）。不阻塞线程；调用时从 `SubagentRunner::session_id()` 读真实会话 id、快照 `live()` 句柄，空集返回「无需等待」且不置位。工具结果带 `ToolResult.end_turn`，`BasicLoop` 回喂结果后立即 `StopReason::Completed` 收场，模型不再获得下一轮；确认文本进 transcript，不改 `PanelView`。
2. **状态挂在 `PendingResults`**：`PendingInner` 在既有 `Mutex` 内加 `parked: Option<ParkState { session, handles: BTreeSet<String> }>`，与 `queue` 共锁。`deliver` 的直投与入表两路统一核销对应 handle；集合空才清 `parked` 并锁外 `notify_one()`。按 `session` 隔离。
3. **`turn_advance::advance` 增 `parked: bool` 与 `Advance::Parked`**：只在 `goal::decide` 返回 `Push` 且 `parked == true` 时返回 `Parked`；取消、不可续、全终态、预算耗尽全部优先。`ys-protocol::FollowUp` 与 `StopCause` 不动。
4. **三入口共用判据**：TUI `follow_up_chain` 收 `Parked` 即 break；既有 `Wake::SubagentReturned` 与 `handle_subagent_returned` 不变。`-p` / `--json` 在 `advance_after_turn` 返回 `Parked` 时单等待者等集合释放，然后继续追问循环（结果由同回合 `bind_results` 投递）。
5. **不做自然语言识别**：「耐心等待」是插话，模型看到后应主动调 `subagent_await`；关键词匹配措辞无穷且语义歧义。
6. **`subagent_await` 免于重复调用批闸**：`ys-loop::basic::repeat_signature` 对含 `subagent_await` 的批返回 `None` —— 无参等待签名恒定，到 `repeat_nudge_at` 会被跳过并回喂「工具调用已跳过」，反而把模型带偏。

## Considered Options

三份候选架构（见 `design.md` §8）：

- **候选 A（`FollowUp::Park` + `WaitKey`）**：改 `ys-protocol` 公共枚举，让 `goal::decide` 认识等待语义。**否决** —— 破坏 `decide` 只依赖 `TodoStore` + `StopReason` 的纯函数边界；`StopCause` 不该把「等后台」伪装成「回合收场」。
- **候选 B（`Advance::Parked` + headless 直接收场）**：判据落点正确，但 headless 收到 `Parked` 就退出进程。**否决** —— `-p` / `--json` 派发子 agent 后结果无人接收，正是 ADR-0065 要解决的病。
- **候选 C（`Advance::Parked` + 零占位回合）**：性能分析最好，但要改 `handle_subagent_returned` 的既有占位回合契约。**否决** —— 会波及后台命令与自动回合测试，收益仅省一条极小的 `Role::Harness` 消息。
- **采纳**：以候选 C 的判据落点与单 `Notify` 核销为主，保留候选 B 的既有自动回合通路，headless 改为等待释放后继续追问。

## Consequences

- 模型有了合法的「我暂时不推进」出口；清单真值不被篡改（不必把未完成项标完成来骗停）。
- 追问回合数从「轮询次数」降为「结果到齐后的必要汇报次数」；成本估算见 `design.md` §5。
- 死 handle 永不返回结果时会持续 park，由子 agent `child_budget` watchdog（`apps/ys-agent/src/subagent.rs:1333-1335`）、闸门前 `live_handles()` 剔除与用户 Esc 三层兜底。
- 首版 UI 无暂停态指示，仅靠工具确认文本进 transcript；后续可在 `PanelView` 加等待行（接口见 `design.md` §10）。

## 相关

- [ADR-0065](0065-subagent-send-and-auto-turn.md) — 后台结果自动起回合（本决策复用其唤醒通路）
- [ADR-0014](0014-follow-up-without-hook-system.md) — 只做 follow-up，不建 hook 系统
- [`docs/design-final/todo.md`](../design-final/todo.md) — 追问判据与三入口共用契约
- [`arch/wait-pause/context.md`](../arch/wait-pause/context.md) — 架构上下文
