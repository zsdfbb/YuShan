# wait（显式等待后台结果）— 架构上下文

## 概述

给父 agent 一个显式的「我已无事可做，在等后台子 agent 结果」声明，让回合结束后追问链安静停下，直到后台结果自动送达或用户再发言；避免 harness 每回合补发「继续推进清单里的未完成项」把模型反复推起来轮询。

## 现有架构

### 模块边界

| 模块 | 职责 | 关键位置 |
|---|---|---|
| `ys-protocol` | `FollowUp` / `StopCause` 词汇 | `crates/ys-protocol/src/goal.rs:5-25` |
| `ys-tool` | `SubagentRunner` trait（`spawn` / `send` / `live`）与 `ToolContext` | `crates/ys-tool/src/subagent.rs:41-63`、`crates/ys-tool/src/context.rs:9-20` |
| `ys-loop` | 轮边界 `drain_boundary`：`Steer` / `Deferred` 当用户输入 append | `crates/ys-loop/src/basic.rs:132-169` |
| `apps/ys-agent::goal` | 回合结束后「要不要再来一轮」纯函数判据 | `apps/ys-agent/src/goal.rs:10-52` |
| `apps/ys-agent::turn_advance` | 合并 `goal::decide` 与预算 / git 兜底 | `apps/ys-agent/src/turn_advance.rs:28-68` |
| `apps/ys-agent::todo_inject` | 追问回合的占位输入（三分支） | `apps/ys-agent/src/todo_inject.rs:34-53` |
| `apps/ys-agent::app_loop` | TUI 追问链 `follow_up_chain`、后台结果自动起回合 | `apps/ys-agent/src/app_loop.rs:1396-1491`、`:535-552` |
| `apps/ys-agent::main` | `-p` / `--json` 的追问链（与 TUI 共用判据） | `apps/ys-agent/src/main.rs:2179-2198`、`:2457-2480` |
| `apps/ys-agent::subagent` | `PendingResults`（跨回合投递表）、`SubagentHandles`（在跑集合）、`SubagentSetup` | `apps/ys-agent/src/subagent.rs:206-338`、`:342-425`、`:885-916` |
| `apps/ys-agent::subagent_plugin` | 父表 `subagent_*` 三条工具声明 | `apps/ys-agent/src/subagent_plugin.rs:7-22` |

扩展点归类（[`docs/extension-points.md`](../../extension-points.md)）：**Tool**（模型决定何时声明等待）+ **Follow-up**（回合结束后由系统决定是否再起一轮），与 `todo` 工具同构；不需要 Hook（[ADR-0014](../../adr/0014-follow-up-without-hook-system.md)）。

### 核心抽象

- `StopCause`：`NoPlan` / `AllDone` / `GoalReached` / `Aborted` / `NotContinuable`，每个变体配一句 UI 文案（`crates/ys-protocol/src/goal.rs:27-36`）。
- `goal::decide(store, used, last_stop, goal) -> FollowUp`：闸门按序短路 —— `Cancelled` > 不可续收场 > 清单全终态 > 空清单 > `Push`（`apps/ys-agent/src/goal.rs:18-51`）。
- `PendingResults`：`Mutex<PendingInner>` + `tokio::sync::Notify`，`bind` 用代数守卫防晚 drop 抹掉新落点，`deliver` 在绑定时 `push(Boundary::Deferred)`、未绑定时入表唤醒（`apps/ys-agent/src/subagent.rs:206-281`）。与 `live` / `handles` 一起由 `SubagentSetup` 跨 `/resume` 共享（`:896-905`）。
- `SubagentHandles`：handle → `Weak<QueueBoundarySource>`，`live_handles()` / `live_labels()` 以 `Weak` 能否 upgrade 判生死，是「谁在跑」的唯一真值（`:342-425`）。
- `SubagentRunner`：`spawn` / `send` / `live` 三个方法，工具经 `ToolContext::subagent` 拿到（每回合由 `AppSubagentRunner` 实现挂载，`app_loop.rs:2314-2329`）。

### 关键数据流

**当前问题路径**（会话 `1798117067_862054242.jsonl` 行 226–229 / 482–485）：

```
用户「耐心等待」
  → Boundary::Steer（打断正在跑的 bash，作为 User 消息 append 进会话）
  → 本回合 StopReason::Completed，todo 仍有 open 项
  → goal::decide ⇒ FollowUp::Push（goal.rs:51）
  → follow_up_chain 起下一回合，todo_inject::follow_up_text 注入
    「继续推进清单里的未完成项；全部完成后收尾。」（todo_inject.rs:47）
  → 模型又调 subagent_list / git status 轮询
```

**已存在的自动唤醒通路**（[ADR-0065](../../adr/0065-subagent-send-and-auto-turn.md)）：

```
子 agent 收场 → PendingResults::deliver
  ├─ 本回合绑定 ⇒ Boundary::Deferred → drain_boundary append → 本回合下一轮
  └─ 回合已结束 ⇒ 入表 + notify_one
       ├─ TUI: next_wake 的 Wake::SubagentReturned → handle_subagent_returned
       │       → subagent_placeholder() 起新回合（app_loop.rs:486,535-552）
       └─ -p/--json: run_single_turn 内 bind_results（main.rs:2015）
```

⇒ 「等子 agent 结果自动送达」的唤醒机制**已经存在**，`wait` 不需要新建唤醒通路，只需让追问链在该等的时候**不启动**。

### 外部依赖

| 依赖 | 用途 | 备注 |
|---|---|---|
| `ys-protocol` | `StopCause` 新增变体 | 需同步 `text()` 穷尽 `match` 与测试 |
| `ys-tool` | `SubagentRunner` 若加默认方法 | 默认 `Err` 保持其它实现不变 |
| `ys-tools-todo` | 只读 `has_open_items()` / `revision()` | 与 `todo` 共用追问判据，不改其真值 |
| `tokio` | `PendingResults` 的 `Mutex` / `Notify` | 仅 `apps/ys-agent` 层 |

## 约束

- **技术**：依赖方向单向；`ys-core` / `ys-event` / `ys-protocol` 不含 tokio；追问判据必须是纯函数，三入口（TUI / `-p` / `--json`）共用同一份（`docs/design-final/todo.md:266`）。
- **性能**：追问回合按次计费；`wait` 的目的正是消除「无意义轮询回合」的 token 成本。注入块靠 `TODO_MARKER` 自愈，不重复堆清单（`todo_inject.rs:21`）。
- **演进**：不建通用 hook 系统（ADR-0014）；`StopCause` 是穷尽枚举，新增变体需给唯一文案；`tool_prompts.rs` 的 FNV 指纹锚覆盖父表工具名与 guideline，新增工具须同步锚（`toolset.rs:914`）。
- **组织**：文档、注释、commit message 用中文；关键逻辑配单元测试 + 变异测试；函数长度 ≤100 代码行、非测试函数名 ≤32 字符。

## 需求范围

### 范围内

- 父 agent 可显式声明「等待后台结果」，由工具触发，不靠自然语言关键词识别。
- 声明后本回合正常收尾，追问链停止注入推进句，不发无意义轮询回合。
- 后台结果到达或用户下一条真实输入时自动恢复；子 agent 自身硬预算提供等待上界。
- TUI 与 `-p` / `--json` 三入口判据一致。

### 范围外（明确不做的）

- 自然语言关键词匹配「耐心等待 / 等一下」—— 措辞无穷且语义歧义（「等我看下日志」≠「等子 agent」）。
- 让模型自己判断「要不要停」的隐式控制 —— Event 只观察、Hook 控制流推迟，推进规则归 harness 纯函数。
- 阻塞当前回合 `await` 子 agent —— 已被 [ADR-0065](../../adr/0065-subagent-send-and-auto-turn.md) 明确否决（黑箱 + 不可干预）。
- 新建唤醒信道 / 计时器 —— `PendingResults` + `Wake::SubagentReturned` 已存在。
- 子 agent 工具表挂载 `wait` —— 子表无派发工具，不能让父停。
- 首版不做「等指定 handle」或「等用户回复」的参数化变体。

### 关键场景

1. **成功路径**：父派发 3 个 `subagent_async` → 无事可做 → 调 `wait` → 本回合 `Completed` → `goal::decide` 返回 `Stop(Waiting)` → 追问链退出；第一个子 agent 结果落地 ⇒ `handle_subagent_returned` 自动起新回合处理。
2. **用户插话**：等待期间用户敲「先别等了，改做 X」⇒ `Request::Prompt` 起新回合并解除等待状态。
3. **无活可等**：无在跑子 agent 时调 `wait` ⇒ 工具返回明确错误，不置位，避免静默挂死。
4. **用户取消**：等待期间按 Esc ⇒ `Boundary::Abort` 仍排第一，`goal.rs:19` 返回 `Stop(Aborted)`。
5. **子 agent 全部超时**：`child_budget` watchdog 投递失败结果 ⇒ `PendingResults` 收到 ⇒ 解除等待并起新回合汇报。

## 未澄清问题

- [ ] **命名**：工具叫 `wait` 还是 `pause_follow_up` / `await_subagents`？`wait` 简短，但语义上容易被误读为「阻塞等待」。
- [ ] **触发方式**：只靠模型主动调工具，还是同时让「耐心等待」这类用户插话也能置位？（后者需要区分 steer 意图，属于新增判据）
- [ ] **状态载体**：挂在 `PendingResults`（复用同一把锁，零新跨层 `Arc`）还是独立的 `WaitState`？前者与结果到达天然同锁，后者语义更纯。
- [ ] **解除粒度**：布尔暂停（任一 `Deferred` 即解除）还是记录派发时的 handle 集合（核销完才解除）？后者更精确但需与 `SubagentHandles` 对账。
- [ ] **可见性**：等待状态要不要进 transcript / 侧栏（让用户知道「agent 在等后台」而非卡死）？
- [ ] **headless 等价性**：`-p` / `--json` 是否同样支持 `wait`？其回合循环在 `main.rs`，且 `-p` 不接收卷回合；若支持，需把等待判据接进 `advance_after_turn` 与结果投递。

## 后续建议

- 建议用 `arch-design` 对「状态载体 + 解除粒度 + 三入口接线」做方案对比与选择。
- 落地前先补一条失败测试复现「用户说耐心等待后仍被推进句推起轮询」（对应 `docs/design.md` §12 测试矩阵）。
