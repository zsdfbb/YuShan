# 沙箱与工具调用的动态授权（UI 手动确认）— 架构上下文

> 日期：2026-12-26
> 状态：**需求已澄清，待方案设计**（下一步 `arch-design`）。

## 概述

让用户在 TUI 里**手动确认**工具调用与沙箱边界的动态放宽：既支持「单项权限」（一次/本会话/持久化某条命令或工具），
也支持「整体 bypass」（临时放弃沙箱或审批），且所有放宽都必须由 UI 人工确认，不允许模型自行提权。

## 现有架构

### 模块边界

| 层 | 现状 | 关键位置 |
|---|---|---|
| 审批缝（已存在） | `ys_tool::ApprovalHandler`：`needs_approval(tool_name, &Value) -> bool` + `async request_approval(...) -> ApprovalDecision { Approved, Denied { reason } }`；`ApprovalChain` 串联多个审批器（`needs_approval` 取任一，`request_approval` 首个 `Denied` 一票否决并短路） | `crates/ys-tool/src/approval.rs:5-40`、`crates/ys-tool/src/approval.rs:43-72` |
| 循环接线（已存在） | `BasicLoop::approve_tool_calls` 在工具执行前**串行**问审批；`needs_approval == false` 与 `Approved` 等价；`Denied` 不进 `pending`、不发 `ToolCall`/`RunResult` 事件，只在回喂消息里留 `is_error` | `crates/ys-loop/src/basic.rs:981-1010`；`approve_or_skip_repeated` 在重复批跳过时先于审批返回（`:970-978`），`truncation-guard` 分支内不读 `ctx.approval` |
| 装配（已存在但未启用） | `AgentBuilder::approval(impl ApprovalHandler + 'static)`，`Agent` 在 build 期持有 `Option<Box<dyn ApprovalHandler>>`，`RuntimeContext.approval` 只是借用；两个生产装配点都装 `AutoApprove`（恒放行） | `crates/ys-runtime/src/builder.rs:55-56`、`crates/ys-runtime/src/agent.rs:57,112`、`apps/ys-agent/src/toolset.rs:496`、`apps/ys-agent/src/main.rs:1311` |
| OS 沙箱（已存在，启动期静态） | `ys-seabox`（独立 crate，Linux Landlock+seccomp / macOS Seatbelt）；`adapters/tools-basic` 用 `Exec` 持有 `Option<Arc<ys_seabox::Sandbox>>`；`Sandbox` 是 `Send + Sync`，`Sandbox::from_config(SandboxConfig)` 可重复构造 | `crates/ys-seabox/src/lib.rs:826-862`、`adapters/tools-basic/src/launch.rs:251-363`、`docs/design-final/sandbox.md` |
| 沙箱策略（启动期静态） | `resolve_policy(over, config)`：`over > config.toml 的 sandbox 键 > 默认 WorkspaceRw`，档位 `rw` / `ro` / `off`；`--no-sandbox` 传 `over = Some("off")`；只读内置角色 `plan` 恒 `ro`（压过 `--no-sandbox`）；每 workspace 装配期探测一次，之后 `Exec` 在 `app_loop` / 子 agent / `! command` 间共享 | `adapters/tools-basic/src/launch.rs:19-38,268-323`、`apps/ys-agent/src/assembly.rs:350-363`、`apps/ys-agent/src/roles.rs:40,96-100` |
| 沙箱拒绝归因 | `bash.rs::with_denied_notice` 在 `classify_output` 判为 `Denied` 时向结果追加 `sandbox denied: …` 并提示用户改 `config.toml` 的 `sandbox = "rw"`（**当前唯一的「放宽」路径是改配置 + 重启**） | `adapters/tools-basic/src/bash.rs:262-280`、`docs/design-final/sandbox.md:93-96` |
| 协议信道（三条） | ① `Request`（UI → app，回合边界消费）/ ② `Boundary`（UI → `BasicLoop`，轮边界：`Steer` / `Abort`）/ ③ `Outbound<CodingView>`（app → UI）；`ys-protocol` 零 tokio | `crates/ys-protocol/src/request.rs:47-133`、`crates/ys-protocol/src/boundary.rs:8`、`crates/ys-tui-coding/src/lib.rs:10-30` |
| TUI 线程模型 | `ys_tui_coding::run` 同步阻塞在**非 async 主线程**（内部用 `blocking_send`）；`app_loop::run` 在 tokio 线程上，回合内 `tokio::select!` 同时 poll `turn` / `sink_rx` / `boundary_rx` / 预算计时器；UI 已有 `ModalHost` 模态浮层（`Select` / `Text`）与 `Prompter` 抽象 | `apps/ys-agent/src/main.rs:2926-2969`、`apps/ys-agent/src/app_loop.rs:2340-2385`、`crates/ys-tui-coding/src/run.rs:588-860`、`crates/ys-tui-coding/src/draw.rs:995-1040` |

### 核心抽象

- **`ApprovalDecision` / `ApprovalHandler` / `ApprovalChain`**：工具级审批的唯一现有接缝，签名接受 `(tool_name, &serde_json::Value)`，因此能看到工具参数（如 `bash` 的 `cmd`），但**看不到 OS 沙箱的配置或执行器**（`ys-tool` 不依赖 `ys-seabox`）。
- **`Exec` / `SandboxPolicy`**：进程级沙箱执行器；`Exec::sandboxed(ws, policy)` 可按档位另造一个执行器，`Exec::unsandboxed()` 为直通路径。当前 `Exec` 在装配期冻结，运行期只随 `/resume` 与切角色整体替换。
- **`ys_seabox::config::SandboxConfig`**：沙箱配置（平台配置翻译在 `adapters/tools-basic/src/launch.rs::build_config`），可构造新的 `Sandbox` 实例；沙箱粒度是**每条外起进程**（`bash` / `bash_bg` / `grep` / `find` / `! command` / 子 agent 工具表），不是整个 agent 进程。
- **`Modal` / `Prompter`**：UI 侧已有模态问答机制，但当前只在**命令边界**（`resolve_prompt` 在 UI 线程同步跑）使用；工具审批发生在 `BasicLoop` 内的 async 上下文，**不能直接调用 `Prompter`**（UI 线程与 app 线程是两条线程，且 `blocking_send` 在 async 上下文会 panic）。

### 关键数据流

**今天（无审批）**：

```text
UI 输入 ─Request::Prompt─► app_loop ─► Agent::run_turn ─► BasicLoop
                                                        └─► approve_tool_calls(AutoApprove → needs_approval=false)
                                                        └─► Tool::call → Exec::spawn → ys_seabox::Sandbox
                                                        └─► 被拒时结果末段追加 "sandbox denied: …"
```

**目标（动态授权，待设计具体拓扑）**：

```text
BasicLoop 审批点 / Exec spawn 前
   └─► 请求 UI 确认（必须经既有三条信道之一或新增轮内问答信道）
         └─► UI 模态浮层显示：工具名 + 参数 + 沙箱越界原因 + 可选授权范围
               └─► 用户手动选择：拒绝 / 仅此一次 / 本会话 / 持久化规则 / 整体 bypass
                     └─► 决策回传 app/loop ⇒ 放行或 Denied，并更新会话内授权状态
```

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| `ys-tool` | `ApprovalHandler` 审批缝 | workspace | 已有，零新依赖 |
| `ys-loop` / `ys-runtime` | 审批调用点与 `AgentBuilder::approval` | workspace | 已有 |
| `ys-seabox` | OS 级沙箱配置与执行 | workspace | 已有，`Send + Sync` 可重建；`default-features = false` 引入 |
| `ys-protocol` / `ys-tui-coding` | UI ↔ app 问答信道与模态浮层 | workspace | 已有；`ys-protocol` 必须保持零 tokio |
| `ys-config` / `apps/ys-agent/src/config.rs` | 规则持久化（`config.toml` / `state.toml`） | workspace | 已有单键 TOML 编辑能力 |

## 约束

- **技术**：
  - 依赖方向单向；`ys-core` / `ys-event` / `ys-protocol` 不含 tokio；`ys-tui-coding` 不依赖 `ys-runtime`（编译器强制）。
  - **UI 线程必须无 runtime 上下文**（`blocking_send` 在 async 上下文会 panic）；`ys_tui_coding::run` 同步阻塞在主线程，app 循环在 tokio 线程。
  - 三条信道拓扑：`Request` 在**回合边界**消费（回合跑动时 app 线程阻塞在 `agent.run()` 里，不可能 `recv` `Request`）；`Boundary` 在**轮边界**被 `BasicLoop` 拉取；`Outbound` 是 app → UI。
  - `ApprovalHandler::request_approval` 是 `async fn`（ADR 决策，见 `docs/arch/coding-agent/adr-0005-infrastructure-approach.md`），且 `Agent` 无状态、审批器在 build 期持有。
  - 沙箱按进程生效、可重复构造；`--no-default-features` 下 `ys-seabox` 不在依赖图，`Exec` 是零字段 ZST，关闭态行为须逐字节不变。
  - `plan` 只读内置角色恒 `ro`，不能被动态 bypass 破坏（现有不变量，`assembly.rs:350-363` / `roles.rs:96-100`）。
- **性能**：审批弹窗阻塞该工具调用（进而阻塞本轮），但不得阻塞 UI 输入渲染；沙箱重建按「授权状态变化」触发，不每命令重建（M8 不变量，`docs/design-final/sandbox.md:129`）。
- **演进**：默认行为（不启用动态授权时）应与当前完全一致；`ApprovalChain` 的一票否决与短路语义不能破坏；`config.toml` 未知段/键与注释保留、非法值只丢该条并记日志。
- **组织**：`docs/design.md` §2「安全策略外置」与 `AGENTS.md`「不做安全」是硬约束；本需求属于**上层 `ys-agent` 的 UI/装配层能力**，核心库只提供接缝，不内置权限模型；新增代码须能对应 `docs/design.md` §12 测试矩阵，关键逻辑做变异测试。

## 需求范围

### 范围内

- 用户在 TUI 中**手动确认**工具调用与沙箱边界放宽，确认前不得执行。
- 支持**单项权限**：按「工具 + 参数特征 / 命令模式 / 目标路径」授权，至少覆盖「仅此一次」与「本会话」两种时效（持久化见未澄清问题）。
- 支持**整体 bypass**：用户显式确认后临时关闭沙箱或跳过后续审批（时效与范围待澄清）。
- 模型无法自行绕过或伪造确认；被拒调用按现有 `ApprovalDecision::Denied` 语义回喂 `is_error`，不产生 `ToolCall` 事件。
- 授权状态变化后，后续命令使用新策略执行（包括 `! command`、子 agent 工具表等共享 `Exec` 的路径）。

### 范围外（明确不做的）

- 多租户、跨进程隔离、远程审批、审批审计合规系统（`AGENTS.md`「不做安全」）。
- 在 `ys-core` / `ys-event` / `ys-protocol` 中引入 tokio 或权限策略模型。
- 替换或改造 `ys-seabox` 的内核沙箱机制本身（Landlock / Seatbelt）。
- `-p` / `--json` / `ys-weixin-channel` 等非交互模式的动态 UI 确认（无 UI 可确认时须明确降级策略，见未澄清问题）。

### 关键场景

1. **沙箱越界 → 单项放行**：`plan`（`ro`）或 `rw` 沙箱下 `bash` 写工作区外被拒，结果给出 `sandbox denied`；用户确认后，仅该命令（或该路径）以放宽后的沙箱策略重跑，不重启会话。
2. **工具调用审批**：某工具调用触发 `needs_approval`，UI 浮层显示工具名与参数；用户选「拒绝」⇒ 回喂 `操作被拒：{reason}`；选「仅此一次 / 始终允许」⇒ 执行并更新会话授权表。
3. **整体 bypass**：用户在浮层或命令里显式选择「关闭沙箱 / 全部放行」，经确认后本会话内后续工具调用不再弹框、命令直通；`plan` 角色例外仍保持 `ro`。
4. **授权状态可见与撤销**：用户能看到当前生效的授权项与 bypass 状态，并可撤销（具体入口待澄清）。

## 未澄清问题

- [ ] **授权粒度与匹配规则**：单项权限按什么匹配？工具名 / 参数精确匹配 / 命令前缀或 glob / 文件路径白名单？是否需要「写路径」与「读路径」分开？（待用户确认）
- [ ] **时效与持久化**：「仅此一次 / 本会话 / 跨会话持久化」三档是否都要？持久化落在 `config.toml` 还是 `state.toml`，是否允许模型建议写入但必须由用户确认？（待用户确认）
- [ ] **整体 bypass 的确切语义**：是「关闭 OS 沙箱（`off` 直通）」还是「跳过 `ApprovalHandler`」还是两者独立开关？bypass 时效是本次工具调用 / 本回合 / 本会话 / 直到手动关闭？（待用户确认）
- [ ] **UI 确认入口与呈现**：在工具调用发生时弹模态浮层（阻塞该工具），还是像 `! command` 那样走 transcript 里的确认卡片？选项如何排列（拒绝 / 一次 / 会话 / 持久化 / bypass）？（待用户确认）
- [ ] **信道与并发拓扑**：轮内问答走哪条路？复用 `Outbound` + `Request`（但 `Request` 仅在回合边界消费，回合内 app 线程在 `agent.run()` 里）？还是新增一条轮内问答信道（类似 `Boundary` 的双向配对），由 `ApprovalHandler` 实现通过它向 UI 发问并 await 回答？（待方案设计）
- [ ] **非交互模式降级**：`-p` / `--json` / 微信通道下触发需确认的操作时，是默认拒绝、默认放行还是启动期报错？（待用户确认）
- [ ] **与 `plan` 角色的关系**：`plan` 恒 `ro` 的不变量是否绝对不可动态绕过？若允许「用户手动确认后临时放行」，是否破坏 `/plan` 的只读承诺？（待用户确认）
- [ ] **沙箱重建时机与范围**：单项放行是「为该命令另建一个放宽策略的 `Sandbox` 执行器」还是「提升整个 `Exec` 的策略」？前者需改工具调用路径的 `exec` 传递，后者需运行期替换 `Exec` 并覆盖 `! command` / 子 agent / `/resume` 多处。（待方案设计）

## 后续建议

- 建议先用 `arch-design` 定拓扑：重点比较「`ApprovalHandler` + 轮内问答信道」与「`Exec` 层策略 + 拒绝后重跑」两种切法，以及单项权限与 OS 沙箱策略如何对齐。
- 若需确认 UI 交互形态，可用 `prototype` 验证模态浮层在工具调用期间的按键与渲染。
