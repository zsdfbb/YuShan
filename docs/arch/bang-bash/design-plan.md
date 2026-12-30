# `! command` 直接执行 shell —— 设计计划

> 参考 Claude Code 的 bang 模式：在输入框里以 `!` 开头提交一行，**不经过模型**，直接在本机
> shell 里执行，输出落进 transcript，并作为 harness 输入进入下一回合的上下文。

## 1. 需求

| 编号 | 需求 | 验收 |
|---|---|---|
| R1 | 输入 `!<命令>` 回车后**直接执行**，不调用模型 | 无 `RoundStarted` 事件（不烧 token） |
| R2 | 输出进 transcript（`System` 行），命令与退出状态可见 | 屏上出现 `! cmd` 与命令输出 |
| R3 | 输出进入**下一回合的上下文**（模型能看见），但**不被记成用户发言** | 会话里是 `Role::Harness` 消息 |
| R4 | 长命令可被 Esc 取消，且取消后**不留孤儿进程**（孙进程也要死） | 取消投进工具自己的边界源 ⇒ 走「杀整个进程组」 |
| R5 | 工作区、超时、进程组清理与模型侧的 `bash` 工具**同源** | 复用 `BashTool::call`，挂 `tool_budget`（缺省 300s）与本地 `BoundarySource` |
| R6 | 不破坏既有命令解析：`/`、普通文本、空串行为逐字节不变 | 既有单测全绿 |

## 2. 现状（已核实）

| 断言 | 证据 |
|---|---|
| 提交的唯一解析入口是 `parse_with_skills` | `crates/ys-tui-coding/src/commands.rs:274` |
| 非 `/` 开头一律产出 `Request::Prompt` | `commands.rs:280` |
| `Request` 是 UI→app 的唯一契约，app 侧穷尽匹配 | `crates/ys-protocol/src/request.rs:14`、`apps/coding-agent/src/app_loop.rs:807` |
| 已有可复用的 shell 执行器 | `adapters/tools-basic/src/bash.rs:400` (`impl Tool for BashTool`) |
| 命令期间 Esc 取消的既有机制 | `apps/coding-agent/src/app_loop.rs:1629` (`cancel_on_abort`) |
| `Role::Harness` = harness 产生、用户没说过的输入 | `crates/ys-core/src/message.rs:11` |
| 会话追加入口 | `apps/coding-agent/src/wiring.rs:304` (`append_message`) |
| `command_in_flight` 由任何出站消息清除 | `crates/ys-tui-coding/src/app.rs:277` |

## 3. 设计

### 3.1 数据流

```
输入 "!git status"
  └─ commands::parse_with_skills
       └─ Action::Request(Request::RunShell { command: "git status" })
            └─ events::dispatch
                 ├─ app.command_in_flight = true   （Esc 因此可取消）
                 └─ requests.send(RunShell)
                      └─ app_loop: Request::RunShell
                           ├─ run_shell_wait(BashTool::call(...))：Abort ⇒ 投进本地边界源
                           │    （工具自己 terminate ⇒ 杀整个进程组；不是 drop future）
                           ├─ wiring.append_message(Role::Harness, "! cmd\n<output>")
                           └─ Outbound::Output(<output>)
                                └─ TUI: TranscriptLine::System(output)
```

### 3.2 关键决策

**D1：新增协议变体，不复用 `Request::Prompt`。**
理由：`Prompt` 会起回合（`turns += 1`、模型调用）。需求 R1 要求**不调用模型**，复用即违背。
新变体是纯追加（`Request` 无 `#[serde(default)]` 需求，见 `SetGoal` 先例）。

**D2：复用 `BashTool` 而不是新写一个执行器。**
`bash.rs` 已处理：工作区校验、进程组、超时/中止轮询、输出尾截断、UTF-8 字节级缓冲。
第二个实现必然漂移（`proc_group` 模块头已就此立过规矩）。

**D3：不新增 `TranscriptLine` 变体。**
`TranscriptLine` 在 `draw.rs` / `layout.rs` / `selection.rs` / `transcript.rs` 有 8 处穷尽
`match`，加变体是无收益的大面积改动。命令与输出走既有 `System` 行（muted 样式），
与 `Outbound::Output` 的既有语义一致（命令期间的输出 → transcript）。

**D4：`Role::Harness`，不是 `Role::User`。**
用户没说过这段输出是「对话」；`Harness` 在出站时仍映射成 user 角色（模型可见），
但落盘/回放/统计能区分来源。与后台命令结果、todo 注入同规。

**D5：始终发一条 `Output`。**
`command_in_flight` 的清除依赖出站消息（`app.rs:277`）。空输出也必须发 —— 否则 Esc
之后 `command_in_flight` 永真，`Esc` 会永远走「取消命令」分支（与
`app_loop.rs:1141` 全空串 `Vec` 会发一条 `Output("")` 的既有处置同规）。

**D6：`!` 只在**整行首字符**生效（不做行内解析）。**
`!` 后为空 ⇒ 本地提示，不发请求（与光秃秃 `/` 的 `Action::None` 同规）。

### 3.3 不做

- 不做 shell 选择（恒 `sh -c`，与 `bash` 工具一致）。
- 不做 `!!` 历史展开（本仓无此先例，且属于 shell 语义而非 harness 语义）。
- 不进 `-p` / `--json`（无 TUI 输入，无从产生该请求）。

## 4. 测试合同

| 编号 | 用例 | 优先级 |
|---|---|---|
| T1 | `parse("!ls")` ⇒ `Request::RunShell { command: "ls" }` | 必测 |
| T2 | `parse("!")` / `parse("!   ")` ⇒ 本地提示，不产请求 | 必测 |
| T3 | `parse("hello")` / `parse("/help")` 行为不变 | 必测 |
| T4 | `dispatch(RunShell)` ⇒ 命令进入在飞态（Esc 可取消）且不发 `Prompt` | 必测 |
| T5 | app 侧 `RunShell` 执行成功 ⇒ 一条 `Output` + 一条 `Role::Harness` 会话消息 | 必测 |
| T6 | 命令失败（非零退出）⇒ `Output` 含退出码/错误，`Harness` 消息仍追加 | 必测 |
| T7 | 空输出 ⇒ 仍发一条 `Output`（`command_in_flight` 可清除） | 必测 |
| T8 | 协议序列化往返（`RunShell`） | 必测 |
| T9 | 变异：删 `!` 分支 ⇒ T1 红；删会话追加 ⇒ T5 红；边界源改回 `None` ⇒ 孤儿断言红；删 `(no output)` ⇒ T7 红 | 必测 |

无 `MANUAL_ACK_REQUIRED` 项。
