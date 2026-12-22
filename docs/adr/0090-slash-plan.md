# 0090 — `/plan [<任务>]`：切换与派活合成一条 `Request`

`/plan` 既是「切到只读主 agent `plan`」的快捷方式，也能带上一条任务：`/plan 调研下 X 的实现`
= 切过去 + 立刻用新角色起一个回合。切换与派活**必须是同一条 `Request::Plan { task }`** ——
若拆成 `SetAgent` + `Prompt` 两条，切失败（未知名 / 装配失败）时 TUI 已经无从拦下任务，
它会以 `general`（可写）跑掉，正好与用户敲 `/plan` 的意图相反。

## Status

accepted（2026-12-22）

## 背景

`/agent plan` 早已能用（[ADR-0085](0085-builtin-plan-agent.md)），但用户每次都要敲两下：
先 `/agent plan`，等它生效，再把任务打一遍。需求是「**plan 之后可以跟随需要做的事情**」。

两条现成路径都不合适：

- **`/plan` = `/agent plan` 的别名**（TUI 侧发一条 `SetAgent`）：带不了任务。用户还是得敲两下。
- **TUI 依次发 `SetAgent` + `Prompt` 两条**：`request_rx` 只在回合之间被读，两条会按序被处理，
  但 `SetAgent` 的**成败 TUI 看不见** —— 它只发不等回执。切失败时第二条照发，任务以可写的
  `general` 跑掉。这不是理论风险：`plan` 的切换在装配失败时会走 `Err` 分支
  （`app_loop.rs:1747`「无法切换到角色（{e}），保持当前角色不变」）。

## 决策

1. **`Request::Plan { task: Option<Message> }` —— 一条请求同时表意。**
   切换与派活同属一个 `match` 臂（`app_loop.rs::handle_plan`），成功与否在**同一处**判定。
   `task` 复用 `Message`（不是 `String`）⇒ 走的就是 `Request::Prompt` 的同一条路
   （`handle_prompt`），skill 展开 / harness 注入 / 记账全部不必重复实现。

2. **切换失败就不派活**（`plan_task_to_dispatch(task, sw.ok)`）。
   判据抽成纯函数：`ok == false` ⇒ 返回 `None`，只留那行「警告：无法切换到角色…」。
   这条是 `/plan` 存在的**理由**，也是变异测试的靶子（`scripts/mutation.py` 的 `plan` 组 ①）。

3. **`apply_agent_switch` 改返回 `AgentSwitch { lines, ok }`。**
   `ok` 只在三处为假：未知名、`build_role_with_plugins` 失败、`fold_plugins` 失败。
   **「已在目标角色」算成功**（`ok: true`）—— 否则重复敲 `/plan <任务>` 会因为
   「agent: plan（未变）」的早退分支而永远不派活，那是明显的 bug。
   `/agent <name>` 只看 `lines`，行为一字不变。

4. **提示行必须先于回合落地。** `RequestEffects.lines` 要等整个回合跑完才随
   `emit_request_effects` 发出；`handle_plan` 因此在派活**之前**自己 `send_or_flush` 那行
   `agent: plan`。否则用户会先看见一整回合输出、再见「已切到 plan」。
   测试锚：`plan_with_task_switches_then_runs_the_task` 断言 `Output` 的位置早于首个 `Event`。

5. **TUI 侧有任务时回显用户行，但绝不置 `is_turning`。**
   走 `App::note_queued_task`（新增）——只 `push(User)` + 记进 `pending_echo_texts`，
   不碰回合态。理由：**切换未必成功**，若本地先 `begin_local_turn`，失败时那个
   `is_turning == true` 永远等不到 `RunFinished`（没起回合），界面就卡在 Working，Esc 也回不来。
   挂 `pending_echo_texts` 而非 `suppress_user_echo`：回合真开跑时由 `UserMessage` 回声
   走既有的 ② 路径认领（与「排队提交」同一机制，不新增判别式）。
   测试锚：`plan_with_task_sends_one_request_and_does_not_light_working`。

6. **任务原文从原始输入切片取**（`text[1 + name.len()..].trim()`），不经 `split_whitespace` 重拼
   —— 与 `/goal` 同规（`commands.rs:284`）：用户怎么敲，模型就怎么看到。变异靶子是 `plan` 组 ④。

7. **`/plan` 无参只切角色，不本地写任何行。** 那行 `agent: plan` 由 app 侧发出；
   本地先写会让幂等情况（「未变」）出现两遍。

8. **回合中敲 `/plan` 排队，不当场派活。** `Request` 排在回合之间，本地补一行
   「已请求切换，将在本回合结束后生效…」。与 `/clear` 同口径；**不走 steering**（那是给
   `Request::Prompt` 的 —— 插话是「在本回合里接着干」，而 `/plan` 是「下回合换个角色」）。

9. **`command_in_flight` 不动。** 带任务的 `Plan` 仍算命令类请求（`note_request_sent` 的
   排除名单只加 `Prompt` / `SetGoal`），因为它在切换那一小段确实可被 Esc 打断、且回合真开跑后
   会被任意出站消息清掉——与既有命令同一生命周期。

10. **不进系统提示、不动任何字节锚。** `/plan` 是纯 UI + 协议增量；`general` 路径的提示 /
    工具表 / 两个指纹锚逐字节不变。

## 后果

- 正面：一个词完成「只读角色 + 派活」；切失败时任务不会被静默拿去跑；TUI 不会卡在 Working。
- 正面：`/agent plan` 与 `/plan` 共享同一份切换实现（`switch_agent` + `apply_agent_switch`），
  两条路径不可能漂移。
- 负面：`Request` 多一个变体 ⇒ 全仓 `match` 臂加一处（编译器强制，漏改是编译错误）。
- 负面：`COMMANDS` 17 → 23 条（期间还补了 `/loop` `/goal` `/theme` `/keybind` `/context`
  `/panel`，本次一并回写文档计数）；`/help` 与补全浮层多一行。
- 负面（**已知、不在本轮范围**）：`rw` 档位的 Landlock 权限集没有 `Refer`
  （`crates/ys-seabox/src/config.rs:705`），跨目录 `rename` 返回 `EXDEV` ⇒ 在沙箱内跑
  `cargo build` 会失败。与本改动无关，单独立项。

## 备选方案与拒绝理由

| 方案 | 做法 | 拒绝理由 |
|---|---|---|
| `/plan` = `/agent plan` 的别名 | TUI 发 `SetAgent { plan }` | 带不了任务 —— 需求的核心就是「plan 之后跟着要做的事」 |
| TUI 发两条请求（`SetAgent` 然后 `Prompt`） | 复用既有两个变体，零协议改动 | 切换成败 TUI 看不见；切失败时任务以可写角色跑掉（见背景） |
| `Request::Plan { task: Option<String> }` | 用字符串更省一次构造 | `handle_prompt` 收 `Message`；字符串要在这里重建，且丢掉「任务就是一条用户消息」这个身份 |
| `/plan` 无参时本地也写一行 `agent: plan` | 反馈更即时 | 幂等情形（已在 plan）会写两遍；那行文案的真值在 app 侧（`apply_agent_switch` 的三条分支） |
| 切换失败时仍派活（退化成 `general`） | 「至少把活干了」 | 用户敲 `/plan` 就是要只读调研；用可写的 `general` 跑同一个任务正好相反 |
| 把「进 plan」做进系统提示 | 模型始终知道自己在哪档 | 系统提示会话内不变（前缀缓存），`/agent general` 后就是谎话 |

## 测试与变异

- 协议：`plan_roundtrips_through_json` / `plan_variants_differ`（`crates/ys-protocol/src/request.rs`）。
- 解析：`parse_plan_switches_and_optional_task`（含内部空白不折）、`plan_is_not_a_pair_of_requests`、
  `test_command_table_shape`（23 条）、`all_commands_len_is_23`。
- TUI：`plan_with_task_sends_one_request_and_does_not_light_working`、
  `plan_without_task_sends_only_switch_request`、`plan_while_turning_queues_instead_of_steering`。
- app：`plan_without_task_switches_and_runs_no_turn`、`plan_with_task_switches_then_runs_the_task`
  （含「提示行先于回合」的位置断言）、`plan_task_is_dropped_when_switch_failed`。
- 变异：`python3 scripts/mutation.py plan`（4 条，全被抓住）。

## 关联

- [ADR-0085](0085-builtin-plan-agent.md) — 内置只读主 agent `plan`（本 ADR 补上它明确不做的 `/plan`）
- [ADR-0079](0079-custom-agents-role-views-and-prefix-tail.md) — 主 agent 切换机制的既有形状
- [ADR-0063](0063-plan-mode.md) — 被否的模式方案（会话级 `Plan | Yolo`），本 ADR 仍不采纳它
