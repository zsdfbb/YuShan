# subagent_await（声明式等待后台子 agent）— 架构设计

## 1. 做成什么样子

父 agent 派发后台子 agent 后，若自己已无事可做，调用一个无参工具 `subagent_await()` 声明「我在等它们」；工具结果带 `end_turn` 信号，`BasicLoop` 在本批结果回喂后**立即收场**，追问链暂停，直到所等句柄的结果全部送达或用户再发言。它**不阻塞、不轮询、不新建唤醒通路**。

**做完之后新增四件东西**：父表第四条 `subagent_*` 工具 `subagent_await`、`PendingResults` 上的会话级等待集合、`turn_advance::Advance::Parked` 闸门、`ToolResult.end_turn` 回合收场信号。下面就是它们的实际样子。

### 1.1 产物一：工具声明与回显

父表追加段（`apps/ys-agent/src/subagent_plugin.rs`）在 `ORDER_SUBAGENT_SEND = 14` 之后新增 `ORDER_SUBAGENT_AWAIT = 15`：

```rust
pub const ORDER_SUBAGENT_AWAIT: u16 = 15;
ToolPlugin::new(ORDER_SUBAGENT_AWAIT, vec![Box::new(SubagentAwaitTool::new(results))])
```

**请求**（无参）：

```json
{"name": "subagent_await", "arguments": {}}
```

**成功回显**（进 transcript 的 `ToolResult` 正文）：

```
已等待 3 个子 agent：sa6.1、sa6.2、sa6.3。本回合已结束、追问链已暂停；结果全部送达后自动继续，也可直接发消息打断等待。
```

**失败回显**（每类失败都拒绝置位，不静默降级）：

| 情形 | 回显 |
|---|---|
| 当前没有在跑的子 agent | `当前没有在跑的子 agent，无需等待。` |
| 本回合未挂载 subagent 能力 | `本回合未挂载 subagent 能力` |

### 1.2 产物二：等待状态（进程内，不落盘）

`PendingResults::PendingInner`（`apps/ys-agent/src/subagent.rs:213-220`）在既有 `Mutex` 内加一个字段：

```rust
parked: Option<ParkState>,
struct ParkState {
    session: String,
    handles: BTreeSet<String>,
}
```

`park` 时从 `SubagentRunner::session_id()` 读真实会话 id，快照 `live()` 的升序集合；会话 id 与 `deliver` / `is_parked` / `clear_park` 必须同源，否则等待集合永不被核销；每收到一条 `Boundary::Deferred { handle, .. }` 就从集合核销对应 handle；集合空 ⇒ 清 `parked` 并锁外 `wake.notify_one()`。状态随 `SubagentSetup` 跨 `/resume` 共享，切换会话时按 `session` 隔离。

### 1.3 产物三：追问判据的新出口

`apps/ys-agent/src/turn_advance.rs:71-79`：

```rust
pub(crate) enum Advance {
    Push,
    Stop(StopCause),
    FinalReport,
    Parked, // 等待后台子 agent 结果：退出追问链，不发推进句
}
```

`advance(..., parked: bool)` 在 `goal::decide` 返回 `Push` 且 `parked == true` 时返回 `Advance::Parked`；取消（`Cancelled`）、不可续收场、全终态、预算耗尽**全部优先于 Parked**。`ys-protocol::FollowUp` 与 `StopCause` 不动。

### 1.4 用户看到的一次会话

1. 用户：「按第一批清单开工」；模型派发 `subagent_async` 三个单元，拿到 `sa6.1` / `sa6.2` / `sa6.3`。
2. 模型无事可做，调 `subagent_await()` → 工具结果带 `end_turn` 信号，看到「已等待 3 个子 agent…本回合已结束、追问链已暂停」，`BasicLoop` 直接收场，模型不再获得下一轮。
3. 用户敲「耐心等待」→ 插话进会话，模型答「明白，我等结果」，**再调 `subagent_await()`**（若仍在等）；追问链不再注入「继续推进清单里的未完成项」，不产生轮询回合。
4. `sa6.1` 完成 → `PendingResults` 核销 `sa6.1`，集合还剩 2 个 ⇒ 继续 park，不唤醒追问链。
5. `sa6.3` 完成 → 集合空 ⇒ 清 park + `notify_one()`；TUI 的 `Wake::SubagentReturned` 起新回合，把三次结果一次补投给模型；模型做独立 review。
6. 用户中途按 Esc ⇒ `Boundary::Abort` 优先，立即收场并清 park。
7. 绕过路径：用户直接发新任务 ⇒ `Request::Prompt` 起新回合并清 park；真值始终在 `PendingResults` 与 `SubagentHandles`，不在消息里。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 工具名 `subagent_await`，无参、不阻塞 | 与 `subagent_async` / `subagent_list` / `subagent_send` 同族，语义精确 |
| **D2** | 状态挂在 `PendingResults`，与队列共锁 | 结果到达与核销原子完成，零新跨层 `Arc` |
| **D3** | `Advance::Parked` 放在 `turn_advance`，不动 `ys-protocol` | 取消/不可续/预算仍优先；`StopCause` 语义不被污染 |
| **D4** | 句柄集合核销，`session` 隔离 | 避免第一个结果回来就重启轮询 |
| **D5** | 三入口共用判据；TUI 走既有 `notify_one`，headless 等释放 | 保持 `docs/design-final/todo.md:266` 的判据一致性 |

## 2. 模块划分与落点

```mermaid
graph TD
  T[SubagentAwaitTool] --> P[PendingResults::park]
  H[SubagentHandles::live_handles] --> T
  D[PendingResults::deliver] --> R[redeem]
  R --> W[Notify::notify_one]
  A[turn_advance::advance] --> G[goal::decide]
  A --> AP[Advance::Parked]
  W --> FC[follow_up_chain / headless 等待]
  AP --> FC
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `apps/ys-agent::subagent` | `ParkState`、`park` / `redeem` / `park_released`、`deliver` 双路核销、`SubagentAwaitTool` | 改/新 | `apps/ys-agent/src/subagent.rs:206-283`、`:1140` 附近 |
| `apps/ys-agent::subagent_plugin` | `ORDER_SUBAGENT_AWAIT = 15` 与第四条 `ToolPlugin` | 改 | `apps/ys-agent/src/subagent_plugin.rs:7-22` |
| `apps/ys-agent::toolset` / `tool_prompts` | 父表 17→18 元锚、FNV 指纹锚、工具 guideline | 改 | `apps/ys-agent/src/toolset.rs:850,914`、`apps/ys-agent/src/tool_prompts.rs:37-58` |
| `apps/ys-agent::turn_advance` | `Advance::Parked` 与 `parked: bool` 入参 | 改 | `apps/ys-agent/src/turn_advance.rs:28-79` |
| `apps/ys-agent::app_loop` | `follow_up_chain` 收 `Parked` 即 break；`handle_subagent_returned` 与 `next_wake` 不变 | 改 | `apps/ys-agent/src/app_loop.rs:1396-1491`、`:486,535-552` |
| `apps/ys-agent::main` | `-p` / `--json` 的 `advance_after_turn` 传 parked；park 未释放时等待释放 | 改 | `apps/ys-agent/src/main.rs:2179-2198`、`:2457-2480`、`:2586` |

依赖方向不变：`ys-protocol` / `ys-tool` 不认识 `PendingResults`；`ys-tui-coding` 不认识 `ys-runtime`。`SubagentAwaitTool` 用构造注入拿 `Arc<PendingResults>`，会话 id 与在跑句柄都从 `ToolContext.subagent` 读，不改 `ToolContext` 形状。

## 3. 关键数据流

```
模型调 subagent_await()
  → 取 live_handles()（先放锁，不嵌套）
  ├─ 空 ⇒ 返回「没有在跑的子 agent」，不置位
  └─ 非空 ⇒ park(session, handles) 写 ParkState，返回确认文本
                    │
回合结束 → advance(todo, state, outcome, ..., parked)
  ├─ Cancelled / 不可续 / 全终态 / 预算耗尽 ⇒ 原判据优先
  └─ decide == Push && parked ⇒ Advance::Parked（追问链 break，无推进句）
                    │
子 agent 收场 → deliver(session, handle, message)
  ├─ 绑定本回合 sink ⇒ push(Boundary::Deferred)
  └─ 未绑定 ⇒ queue.push + notify_one
  两路都 redeem(session, handle)
  ├─ 集合非空 ⇒ 继续 park
  └─ 集合空 ⇒ 清 parked，锁外 notify_one
                    │
TUI: next_wake(Wake::SubagentReturned) → handle_subagent_returned
  → seed_pending_deliveries 一次补投 → 起新回合
headless: 等待 park_released() → 继续追问循环（结果在同回合内由 bind_results 投递）
失败分支：死 handle 永不返回 ⇒ 闸门前按 live_handles() 剔除；
          Esc / 预算到点 ⇒ 清 park 收场。
```

## 4. 有界性与可测不变量

- **M1 · 空集合不 park**：`live_handles()` 为空时 `park` 返回 `false` 且不写 `parked`。变异靶：去掉空集判断 ⇒ 用例 `await_without_live_subagents_does_not_park` 变红。
- **M2 · 取消优先于等待**：`StopReason::Cancelled` + `parked == true` ⇒ `Advance::Stop(Aborted)`，且清 park。变异靶：把 parked 判据放到 `decide` 之前 ⇒ `cancelled_wins_over_park` 变红。
- **M3 · 全量核销才解除**：3 个 handle 中收到 1 条 `Deferred` 仍 `parked == true`，第 3 条到达才解除并 `notify_one`。变异靶：改为任一结果即清 ⇒ `park_releases_only_after_all_handles` 变红。
- **M4 · 双路核销**：`deliver` 的直投与入表两路都调用 `redeem`。变异靶：只在一路核销 ⇒ 对应用例变红。
- **M5 · 会话隔离**：会话 A 的 `Deferred` 不核销会话 B 的 park。变异靶：去掉 `session` 比对 ⇒ `park_is_session_scoped` 变红。
- **M6 · 三入口同判据**：TUI `follow_up_chain` 与 headless `advance_after_turn` 都经 `turn_advance::advance`；`Stop` 与 `Parked` 都不发 `follow_up_text`。变异靶：TUI 单独读 `parked` ⇒ 一致性用例变红。
- **M7 · 真会话 id**：`SubagentAwaitTool` 用 `runner.session_id()` 置位，与 `deliver` / `is_parked` 同源。变异靶：写空串 ⇒ `subagent_await_tool_parks_in_runner_session_and_ends_turn` 与 `await_ends_turn_and_parks_follow_up_until_all_handles_return` 变红。
- **M8 · `end_turn` 立即收场**：工具结果的 `end_turn` 信号在 `BasicLoop` 并行段与串行段都传播，回喂后直接 `StopReason::Completed` 收场。变异靶：并行段丢信号 ⇒ `await_ends_turn_and_parks_follow_up_until_all_handles_return` 变红。

## 5. 成本基线（估算）

| 形态 | 每会话额外模型回合 | 每回合额外 token | 依据 |
|---|---|---|---|
| 本方案（park + 核销） | **0**（仅结果到齐后的必要汇报回合） | 工具声明约 70 token（估算）；确认文本约 50–80 token/次（估算） | 只在调用 `subagent_await` 时产生 |
| 现状（轮询推进） | 10–36 回合（估算：4 个子任务跨 2–6 分钟、每 10 秒探一次） | 每回合含清单块 + 工具结果，按会话实测约 1–3k token | 会话 `1798117067_862054242.jsonl` 行 164–498 实测 21 次 harness 注入、约 170 个助手工具调用 |

`ParkState` 内存 < 1KB（N ≤ 8，估算）；唤醒延迟 < 10ms（`notify_one` 后仅一次锁检查，估算）。

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| 死 handle 永不返回结果 | 追问链持续 park | 子 agent 卡死且 watchdog 未覆盖 | 子 agent `child_budget` watchdog 必投失败结果（`subagent.rs:1333-1335`）；闸门前按 `live_handles()` 剔除已失效句柄；用户 Esc 永远可脱身 |
| `Deferred.handle` 与快照 handle 不一致 | 集合核销不掉 | 未来新增非子 agent 的 `Deferred` 复用同名 handle | `redeem` 只认 `ParkState.handles` 中的键；其它 handle 原样忽略；测试覆盖 |
| `notify_one` permit 残留/被盗 | 多一次空唤醒 | 跨回合残留或双消费者 | 单一消费者（TUI `next_wake` / headless 各自独立）；唤醒后复核 `has_pending` 与 `park_released` 谓词，不热循环 |
| 首版 UI 无暂停态 | 用户可能以为卡死 | 等待期间看侧栏 | 工具确认文本进 transcript；后续可在 `PanelView` 加等待行（§10） |

**动手前必须先验证**：`SubagentAwaitTool` 拿到的 `Arc<PendingResults>` 与 `app_loop` / `main` 判据读的是同一份实例（`/new` / `/resume` 后由 `factory.sync_session` 保证）。

## 7. 测试矩阵

对应 `docs/design.md` §12。

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（`subagent.rs`） | `await_without_live_subagents_does_not_park` | M1 |
| 单元（`subagent.rs`） | `park_releases_only_after_all_handles` / `deliver_direct_and_queued_both_redeem` | M3 / M4 |
| 单元（`subagent.rs`） | `park_is_session_scoped` | M5 |
| 单元（`turn_advance.rs`） | `cancelled_wins_over_park` / `parked_blocks_push_only` | M2 |
| 集成（`app_loop.rs`） | `await_pauses_follow_up_and_resumes_on_all_deferred` | M3 / M6 |
| 集成（`main.rs`） | headless `subagent_await` 不提前退出、结果到齐后继续 | M6 |
| 单元（`subagent.rs`） | `subagent_await_tool_parks_in_runner_session_and_ends_turn` | M7 |
| 单元（`ys-loop::basic`） | `end_turn_tool_result_finishes_turn_without_another_model_round` | M8 |
| 集成（`app_loop.rs`） | `await_ends_turn_and_parks_follow_up_until_all_handles_return` | M7 / M8 |

## 8. 决策与否决理由

### D1 工具名 `subagent_await`、无参、不阻塞

与 `subagent_async` / `subagent_list` / `subagent_send` 同族；参数为空是因为等待集合由 `live_handles()` 快照决定，模型不需要手抄句柄。

**否决 `wait`**：会被误读为阻塞 sleep，而本设计恰恰不阻塞线程；若叫 `wait`，description 首行必须写「不阻塞」，仍不如 `subagent_await` 自解释。
**否决 `wait { handles }`**：模型要手抄句柄，与「结果自动送达、不轮询」的既有约定相悖；将来要精确等待时再加法。

### D2 状态挂在 `PendingResults`，与队列共锁

`deliver` 本来就要拿这把锁，核销在同一临界区完成，无竞态窗口；`SubagentSetup` 已跨 `/resume` 共享 `Arc<PendingResults>`（`subagent.rs:896-897`），零新跨层 `Arc`。

**否决独立 `WaitState`**：结果到达时要跨两个锁同步「核销 + 解除」，且要再挂一条跨 `AppState` / `ToolContext` / `SubagentSetup` 的 `Arc`；无收益。

### D3 `Advance::Parked` 在 `turn_advance`，不动 `ys-protocol`

`goal::decide` 的闸门顺序（取消 > 不可续 > 全终态 > 空清单 > Push）是 `docs/design-final/todo.md` 的已实现契约；把等待判据放在 `advance` 的 `Push` 分支内，天然继承所有高优先闸门与预算上限。`StopCause` 继续只描述「为什么停」，「暂停等待」不是收场原因。

**否决 `FollowUp::Park`（候选 A）**：要改 `ys-protocol` 的公共枚举并让 `decide` 认识 `PendingResults` 语义，破坏 `goal::decide` 的纯函数边界（它只该读 `TodoStore` 与 `StopReason`）。
**否决 `StopCause::Waiting`**：会导致 UI 把「等后台」显示成「回合收场」，语义错位；且 `StopCause::text()` 是穷尽 match，多一个变体要同步所有消费者。

### D4 句柄集合核销 + `session` 隔离

3 个子 agent 时若用布尔「任一结果即恢复」，第一个结果回来就会起追问回合，模型又去轮询剩下两个 —— 正是会话 `1798117067_862054242.jsonl` 的重演。

**否决布尔暂停**：可观察后果同上，直接复现原 Bug。

### D5 三入口共用判据；TUI 走既有唤醒，headless 等释放

`docs/design-final/todo.md:266` 与 `main.rs:2200` 要求三入口判据一致。TUI 的 `next_wake` 已监听 `PendingResults::notified()`（`app_loop.rs:486`），零新增唤醒通路；`-p` / `--json` 无回合外监听，在 `advance_after_turn` 返回 `Parked` 时 `wait_release()` 单等待者等集合清空，然后继续追问循环（结果由同回合 `bind_results` 投递，`main.rs:2015`）。

**否决候选 B 的「headless Parked 直接收场」**：可观察后果是 `-p` / `--json` 派发子 agent 后 `subagent_await` 会立刻退出进程，子 agent 结果无人接收（ADR-0065 要解决的正是这个病）。
**否决候选 C 的「零占位回合」**：`handle_subagent_returned` 的占位回合是 ADR-0065 已实现的契约（`app_loop.rs:544-547`），改动它会波及后台命令与自动回合测试，收益仅是省一个极小的 `Role::Harness` 消息。

## 9. 明确不做

- 不做自然语言关键词识别「耐心等待」—— 措辞无穷且语义歧义；模型看到插话后应主动调 `subagent_await`。
- 不做阻塞式 `await` —— ADR-0065 已否决「父回合等子 agent」（黑箱 + 不可干预）。
- 不做 `/wait` 命令 —— 首版只有工具触发；若用户想直接停追问，Esc 已经是明确路径。
- 不改 `PanelView` / `CodingView` —— 确认文本进 transcript 已足够交代；改渲染层要动 `ys-tui-coding`。
- 不做 `wait { handles }` 或「等后台命令 / 等用户回复」—— 首版只等子 agent。

## 10. 若将来要动，接口在哪

- **等指定句柄**：给 `SubagentAwaitTool` 加可选 `handles` 参数，`park(session, handles)` 已接受 `Vec<String>`，无需改 `ParkState` 形状。
- **等后台命令 / 等用户回复**：把 `ParkState.handles: BTreeSet<String>` 换成 `BTreeSet<WaitKey>`（`Subagent(String)` / `Background(String)` / `User`），`Advance::Parked` 与三入口判据不动。
- **侧栏显示等待态**：`PanelView` 增 `waiting: Vec<String>`，由 `SubagentSetup::live_labels()` 与 `parked` 字段投影，不改工具与判据。
- **显式恢复**：`PendingResults::unpark(session)` 清集合并锁外 `notify_one()`，可挂到新命令 `/resume-wait`。

## 11. 相关文档

- `context.md` — 上下文与约束
- `../adr/0094-subagent-await-parked-follow-up.md` — 决策记录
- [ADR-0065](../../adr/0065-subagent-send-and-auto-turn.md) — 子 agent 结果自动起回合
- [ADR-0014](../../adr/0014-follow-up-without-hook-system.md) — 只做 follow-up，不建 hook 系统
- [`docs/design-final/todo.md`](../../design-final/todo.md) — 追问判据与三入口共用契约
