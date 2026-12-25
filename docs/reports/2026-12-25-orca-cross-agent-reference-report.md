# Orca 跨 agent 机制调研与对 YuShan 的参考 — 调研报告

> 日期：2026-12-25 ｜ 性质：**外部参照调研**（不是本仓 as-built，结论只在 `docs/reports/`）
> 参照对象：`tmp/orca`（`stablyai/orca` 参考副本，HEAD `63b09aa1`，已被 `.gitignore` 忽略，不入库）
> 用途：判断 Orca 的做法里哪些值得 YuShan 借鉴（子 agent 状态、bot / 群聊、多 agent 协同），哪些不可照抄。

## 0. 一句话结论

Orca 的价值是**把一堆各家的 CLI 编程 agent 变成可被编排、可观察、可远程指挥的劳动力池** —— 它自己不是更聪明的
agent，而是中间那层调度与观测；它为此付出了极高的「适配密度」（40+ 家 CLI，每家一个 hook 安装器 + 翻译器）。
YuShan 自己就是 agent，**学它的判断力，不抄它的适配层**。

## 1. Orca 的跨 agent 机制（事实，带落点）

跨 agent 靠四层，全部在 orca 仓内、与 agent 品牌解耦：

| 层 | 机制 | 落点（相对 `tmp/orca/`） |
|---|---|---|
| ① 启动 | 一张按 `TuiAgent` 名的声明式配置表：`promptInjectionMode`（`argv` / `flag-prompt` / `flag-interactive` / `stdin-after-start` / `hermes-query`）、`argvPromptSeparator`、`draftPromptFlag`、`draftPromptEnvVar`、`preflightTrust`、`draftPasteReadySignal`、`submitRetryBudgetMs`、按键编码等 | `src/shared/agent-launch/catalog/tui-agent.ts`、`tui-agent-config.ts`、`tui-agent-config-types.ts`；消费点 `src/shared/agent-launch/startup/tui-agent-startup.ts` |
| ② 状态观测 | 两路、hooks 优先：受管 hook / 插件 / 扩展 POST 到 loopback hook 服务；`OSC 7501` 程序状态协议从 PTY 输出读（无集成或被关时的兜底）。统一翻译 | `src/main/agent-hooks/README.md`（总说明）、`installation/managed-agent-hook-registry.ts`（安装器登记）、`src/shared/agent-hook-listener/provider-dispatch.ts`（按 source 分发）、`providers/{claude,codex,pi-family,…}/`、`src/shared/program-status/{protocol,osc-scanner,records,agent-status-projector}.ts` |
| ③ 结构化会话 | 每家一根进程专线，对外同一 `StructuredAgentSessionAdapter` 接口并按 `capabilities` 校验：Claude `stream-json`；Codex `app-server` JSON-RPC；Pi `pi --mode rpc` JSONL RPC | `src/main/native-chat/agent-session-wire/providers/structured-agent-{definition,registry}.ts`、`src/main/claude/structured/`、`src/main/codex/app-server/`、`src/main/pi/rpc/`、注册点 `src/main/runtime/agent-session/installation/structured-agent-runtime-registrations.ts` |
| ④ 跨 agent 编排 | 不看 agent 类型，只按 Run/Task/Dispatch/mailbox 模型；`worker-start --agent <id>` 起 worker，注入 dispatch preamble（task ID / dispatch ID / coordinator 地址），worker 调 `worker_done` / `ask` / `reply` 回信，协调器消费 `worker_done` / `escalation` / `decision_gate` 推进 DAG；说明书经受管 skill 下发；另支持同会话换 harness（`AgentSessionProviderHandoff`） | `src/cli/orchestration/workers/worker-launch-handler.ts`、`src/main/runtime/orchestration/workers/launch/worker-dispatch-preamble.ts`、`src/main/runtime/orchestration/coordinator/coordinator.ts`、`src/cli/skills/guides/orchestration.md`、`src/shared/agent-session/lifecycle/provider-switch/agent-session-provider-switch.ts` |

### 1.1 Pi 的四条通道（对照样本）

- **启动**：`promptInjectionMode: 'argv'` + `argvPromptSeparator: '--'`（`argvPromptSeparatorDashPromptsOnly: true`：0.84.2 及以前把 `--` 当 flag 吞掉 prompt）；无 prefill 旗标 ⇒ `draftPromptEnvVar: 'ORCA_PI_PREFILL'`，由受管扩展读环境变量放进编辑框（不提交）；`submitRetryBudgetMs: 20_000`（启动未完成时提交会被 Pi 退回编辑框）；`windowsShiftEnterEncoding: 'csi-u'`（`tui-agent-config.ts:137`）。
- **状态扩展**：往 Pi 的 `agent/extensions/` 装三个受管扩展文件 `orca-titlebar-spinner.ts`、`orca-prefill.ts`、`orca-agent-status.ts`（`src/main/pi/managed-extensions/`、`installation/opencode-pi-plugin-hook-files.ts`）。上报走 `POST http://127.0.0.1:<port>/hook/pi`（OMP 是 `/hook/omp`），身份头 `X-Orca-Agent-Hook-Token`，端点坐标来自文件 `ORCA_AGENT_HOOK_ENDPOINT`（内含 `ORCA_AGENT_HOOK_PORT` / `_TOKEN` / `_ENV` / `_VERSION`），或进程环境 `ORCA_PANE_KEY` / `ORCA_TAB_ID` / `ORCA_WORKTREE_ID` / `ORCA_AGENT_LAUNCH_TOKEN`；异步发送、1s 超时、事件队列（关键事件保序，最多 64 条）、WSL 失败回落宿主 `curl.exe`。事件名：`session_start` / `agent_start` / `before_agent_start` / `message_end` / `agent_end` / `tool_approval_requested|resolved` / `ui_prompt_start|end` / `tool_execution_start|end` / `subagents_update` / `model_select`。
- **结构化 RPC**：`pi --mode rpc …` + JSONL 双向：发 `{type:'prompt', message, images, streamingBehavior:'steer'|'followUp'}`；查 `get_state`（`isStreaming` / `isCompacting` / `pendingMessageCount` / `sessionFile` / `model`）；`set_model`、`compact`；收 `message_start|update|end`（含 `usage`、`delta`）、`tool_execution_*`、`agent_end`、`compaction_end`（`src/main/pi/rpc/rpc-protocol.ts`、`rpc-session.ts`、`prompts/rpc-prompt.ts`、`launch/rpc-launch.ts`）。
- **协同**：worker 的初始任务（preamble）里写明任务号 / 上级 / 回报方式 + 受管 skill 说明书；干完调 `orca orchestration worker_done` 回信。

### 1.2 Orca 的产品价值与边界

- 解决的问题：① 各家 CLI 的黑盒启动差异被一张表收编；② 状态归一后才知道「谁忙谁卡」，才谈得上派活；
  ③ 用 git worktree + 并发槽 + 任务 DAG + 决策门 + 升级 + 去重 + `worker_done` 完成确认，把「多 agent 并行改同一仓库」做成可用流程；
  ④ 不在电脑前也能推进（Slack / Linear / GitHub / 手机 bots、SSH / WSL 远程主机、Chat UI 与原始 CLI 互切不丢上下文）。
- 自设边界：不做安全（沙箱 / 权限 / 审批 / 多租户交上层）；不拥有模型（带自己的 Claude Code / Codex / Pi）。
- 代价：极重的 agent 特化适配代码（每家一个安装器 / 翻译器 / 启动参数 / 扩展脚本 / 平台差异），这是护城河也是最重处。

## 2. 对 YuShan 的取舍

### 2.1 值得学的三样

1. **状态由源头主动发、归一成统一模型，而不是轮询猜。** Orca 为此不惜装 hook/插件，是因为外部 agent 是黑盒；
   YuShan 的子 agent 就在自己的循环里，直接发更准更省。
2. **协作协议要极窄**：送达 / 提问 / 完成 / 升级四类就够。可直接对照 Orca 的 `send` / `ask` / `reply` / `worker_done` / `escalation`。
3. **并行必须有隔离（worktree）与治理**：上限（超出排队，YuShan `LiveSubagents` 已有）、去重（YuShan `subagent_list` + 先查再派 guideline 已有，ADR-0077）、
   完成确认（一个任务一份 `worker_done`）。**防重复与写冲突是提示性手段，不是本仓硬锁** —— 硬锁属沙箱/权限，归上层。

### 2.2 不建议照抄的四样

- **插件 / hook 安装体系**：为「外部 CLI 不受控」而造；YuShan 子 agent 与 bot 都在自家代码里。
- **中心服务 + 每进程 HTTP 上报**：YuShan 目前是单进程内组件式组合，没有跨进程通信底座；真要跨进程（bot）时另议。
- **逐家的结构化专线（stream-json / app-server / rpc）**：那是为控制第三方 CLI 的每一轮而设，YuShan 自己就是 agent。
- **OSC 7501 终端协议**：只在「让 ys-agent 被别的终端管理器识别」时才需要（另见 §4）。

### 2.3 子 agent 自报状态：建议做到什么程度

现状（本仓）：子 agent 只有 `live_labels()`（handle + label，`apps/ys-agent/src/subagent.rs`）与侧栏 `PanelView.running`（`crates/ys-tui-coding/src/view.rs`）；
模型侧只有 `subagent_list` 返回同一份清单（ADR-0077）；已有 `subagent_send`（ADR-0065）与 `subagent_await`（ADR-0094）。
缺：**子 agent 的阶段与一句说明**（在写代码 / 跑测试 / 卡在等批准 / 出错 / 完成了）。

建议（从小到大）：

1. **只加状态字段**：对齐 Orca 的枚举 `working / waiting / blocked / done / error` + 一句有长度上限的 `msg`（可再加 `progress`）；
   挂在 `SubagentHandles` 或 `ChildTask` 上，由子循环既有节点（轮开始、工具调用、工具结束、收尾）写入。
   **先只写表、经侧栏显示**，不新增事件、不碰 `--json` 的 `Envelope` 逐行契约（`crates/ys-protocol/src/envelope.rs` 的 `Source` 目前恒为 `"agent"`；要表示子需先设计）。
2. **让 `subagent_list` 顺带显示每条状态 + 结束原因**（`SubagentOutcome` 已有 `stop_reason` / `diagnostic`，非 `Completed` 要明确标出，避免父把「没干成」当「干成了」）。不做轮询型新工具（ADR-0077 的时序原则：信息要在动作之前）。
3. **子↔父的中途提问**要异步（进队列由父在下回合看到），**不能**让子阻塞等父、也不改 `Boundary` 语义。
4. **记账两个代价**：`PanelView` 加列要同步 `PartialEq` 敏感项、投影与上限常量（`crates/ys-tui-coding/src/view.rs`）；
   子 agent 状态只在进程内、会话存活时有效，会话结束后只剩 `SubagentOutcome` 与转录文件，**不得承诺持久状态**。

### 2.4 若做 bot / 群聊：建议顺序

1. 先稳「单 bot 多会话隔离」——`ys-weixin-channel` 已打通「微信消息 → 起 `ys-agent --json` → 收事件流 → 回消息」且零改 `crates/`
   （`docs/design-final/ys-weixin-channel.md`），缺口是同一 `state.json` 下多会话并发隔离（当前按发送者串行）。
2. 再定义「多个 ys-agent 之间怎么说话」：极窄的一组消息类型（投递 / 收件箱 / 待答问题 / 完成 / 升级），先父↔子，再兄弟横向。
3. 最后才是群聊外壳（本质是路由器）：谁处理、多份输出怎么合成回一条；**写冲突不进本仓**，靠 §2.1-3 的提示性可见性降低重复。

## 3. 与 Orca「接入 ys-agent」相关的事实（保留备查）

- Orca 认 agent 走封闭的 `TuiAgent` 联合类型 + `TUI_AGENT_CONFIG`（`tui-agent.ts` / `tui-agent-config.ts`），`configured-worker-agent-selector.ts` 只接受已在名单里的名字 —— 不改 Orca 就无法把它纳入 `worker-start --agent`。
- YuShan 已有程序化入口契约：`-p` / `--json`、首行会话记录、`--resume`、`SIGTERM` 收尾、`0/1/75` 三段退出码（`docs/design-final/headless-worker-contract.md`）。
- 若将来要让 Orca 把 ys-agent 当同级 agent：YuShan 侧需补「交互模式启动预填（不自动提交）」与「状态输出（OSC 7501 或 hook）」；Orca 侧需加名单项并把协同说明书送到 `<cwd>/.yushan/skills` 或 `~/.yushan/skills`（`apps/ys-agent/src/skills.rs` 的扫描根）。

## 4. 参考来源

- `tmp/orca/README.md`（产品定位与功能）与上述 §1 各落点。
- 本仓：`docs/design-final/{headless-worker-contract,ys-weixin-channel,subagent-async}.md`、`docs/adr/0077-…`、`docs/adr/0094-…`、
  `apps/ys-agent/src/{subagent.rs,prompt.rs,skills.rs}`、`crates/ys-tui-coding/src/view.rs`、`crates/ys-protocol/src/envelope.rs`。
