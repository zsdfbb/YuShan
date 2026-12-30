# 0085 — 内置只读主 agent `plan`；TUI 恒显示当前主 agent

代码里多一个**写死的主 agent 角色 `plan`**：`/agent plan`（或 `--agent plan`）切过去后，
工具表去掉 `write` / `edit`，且 `bash` / `bash_bg`、以及派发出去的子 agent 都跑在
`WorkspaceRo` 沙箱里 —— **不改工作区文件**。没有沙箱就拒绝切（fail-closed）。
默认仍是 `general`；TUI 状态行与 `/status` 从此**总是**显示当前主 agent（含 `general`）。
不新增模式、不新增命令、不改任何既有字节锚点。

## Status

accepted（2026-12-20，已实现：`roles::builtin("plan")`）· 原 proposed（设计见 [`docs/arch/main-agent-presets/design.md`](../arch/main-agent-presets/design.md)，
需求见 [`context.md`](../arch/main-agent-presets/context.md)）

## 背景

用户诉求：「提供几个预定义的主 agent，plan 是思考和做计划的主 agent，默认仍是 general」，
「内置角色默认写死」，「plan 只是不改文件，bash 也不能写，需要 sandbox 保证」，
「TUI 也需要展示当前的主 agent 是谁」（原话见 `context.md` §已澄清）。

约束与现成机制（已核实，见 `context.md`）：

- 主 agent 切换**已建成**（`ADR-0079`）：`/agent <name>` / `--agent` / Tab / `PickAgent` →
  `Request::SetAgent` → `apply_agent_switch`（`app_loop.rs:1659`）→
  `factory.build_role(ws, Option<&RoleDef>)`（`assembly.rs:208`）整体重建。
- 可切换的**全部来自磁盘** `.yushan/agents/<name>/AGENT.md`（`roles::scan`）；保留名只有
  `general` / `explore`（`roles.rs:12`），`find` 对它们返回 `Err`（`roles.rs:72`）。
- `write` / `edit` 走 `tokio::fs` **不经沙箱**（`write.rs:48-53`、`edit.rs:944`）⇒ 只读必须
  「工具表去写工具 + 装配期 `Exec` 固定 ro 档」两件同时成立。
- 追加段工具（`APPENDED_TOOL_NAMES`：`bash_bg` / `subagent_*` / `todo` / `remember`）恒在父表尾，
  子表是其字节前缀（`assembly.rs:798`、`fp_parent` 锚）⇒ 不能为某个角色删追加段。
- 三处字节锚：`fp_tools = 0xfcd519950bd8fa90`、`fp_parent = 0x3df9a5cad459c9cd`、
  提示主体哈希 `0x2fd268573e284877`（`prompt.rs:1643`）。
- `ADR-0063`（已被本 ADR 取代，未见落地）是另一条线：会话级 `Plan | Yolo`
  只读**模式**（工具表恒定 + 调用期门禁 + 新应答信道给 `ExitPlanMode`）。

## 方案对比

| 方案 | 描述 | 优点 | 代价 |
|------|------|------|------|
| **A 内置角色表（采纳）** | `roles.rs` 加 `const BUILTIN_ROLES`；`find_main`（内置→磁盘）供主面，`find`（磁盘）供派发面；`available` 只列磁盘，新 `agent_order` 给 UI 清单；`build_role` 为只读内置角色把 `Exec` 置 `ro`（`off` 不覆盖）；`append_parent_tools` 为它**减 4 个追加段**（`remember` + 三个 `subagent_*`）；三处 `has_sandbox` fail-closed；TUI 恒显示 | 零新模块、零新字段（`RoleDef.path` 复用 `builtin:plan`）、不碰任何字节锚；`remember` / 派发通道被结构性摘除，不依赖沙箱拦子 agent | `RoleDef.path` 语义变成「locator」；内置名不可覆盖需诊断提示 |
| B 模式方案（`ADR-0063`） | 会话级 `Plan | Yolo`：工具表恒定 + `write`/`edit` 调用期门禁 + 第四应答信道 + `SetPlanMode` / `EnterPlanMode` / `ExitPlanMode` | 模型可自行进入、回合内切换、无前缀冷启 | 全无落地；`Exec` 已冻结进工具表，改档位要新开可变挂载点；新增请求变体与 UI 应答信道；用户诉求（主 agent 字符串 + 沙箱保证）本就在装配期 |
| C 角色能力数据化（`RoleCatalog` + frontmatter `sandbox` 键） | 建 `RoleCatalog`、`RoleDef` 加 `sandbox` / `surface` 字段、磁盘角色也能声明 `sandbox: ro`、`resolve_policy` 扩参 | 将来加内置/磁盘角色更一致 | 只有一个消费者；扩 `resolve_policy` 波及 `tools-basic` 约 20 处测试；`dispatch_out` 位本轮自认不启用 = 无用预留 |

## 决策

1. **内置角色是第二来源，不进磁盘扫描**：`roles::scan` 仍只返回磁盘角色；
   `roles::builtin(name)` 给内置定义；`find_main` = 内置优先、再磁盘（磁盘同名被 `scan` 拒收 + 诊断）。
2. **只读 = 工作区**：三件同时成立 —— 工具表走既有 `def.tools` 允许集（去 `write` / `edit`）；
   `Exec` 档位由 `build_role` 固定 `"ro"`（`sandbox_override` 或 `sandbox_config` 为 `off` 时都不
   覆盖）；父表**减 4 个追加段**（`remember` 写 `<workspace>/.yushan/memory/MEMORY.md`；三个
   `subagent_*` 会把可写子 agent 放出去，而 `write`/`edit` 直走 `tokio::fs` 不经沙箱）。
3. **fail-closed 三处**（判据唯一 `只读内置角色 && !built.exec.has_sandbox()`）：`/agent` 切换
   （一行原因、状态不变）、启动（`--agent plan` / 恢复 meta ⇒ 退出 1）、`/resume` 换工作区/角色
   （回 `general` + 一行原因，`meta.agent` 保留原值）。
4. **派发面不含 `plan`**：`plan_for` 继续走 `roles::find`（只看磁盘）⇒ `subagent_async{agent:"plan"}`
   是 `Err`；`<available_agents>` 也只看磁盘 ⇒ 渲染字节不变。
5. **TUI 恒显示主 agent**：状态行 `agent <name>` 段与 `/status` 的 `agent` 行改为**恒渲染**
   （`current: None` 时填 `general`）；同步反转测试锚 `draw.rs:2922`、`commands.rs:2682` 与
   `docs/arch/custom-agents/final.md` N9。
6. **`plan` 的 model / effort 继承**（`user > role > config`），不钉住。
7. **不做**：~~`/plan` 命令~~（**2026-12-22 已补，见 [ADR-0090](0090-slash-plan.md)**）、模式方案
   （`ADR-0063` 仍 proposed）、磁盘角色 `sandbox` 键、`RoleCatalog`、收紧 `remember` / `todo` / `fetched` 落盘。

## 后果

- 正面：`general` 路径的提示 / 工具表 / 两个指纹锚**逐字节不变**；`plan` 的只读有真实执行面
  （Landlock `workspace:ro`）而不是靠提示；`subagent_async` 派发子 agent 的只读逃逸被沙箱继承关闭。
- 负面（**2026-12-21 修订后已作废**）：曾规定 `--no-sandbox` / 无 seabox / 关 feature 时 `plan` 不可用。
- 负面：`plan` 不能派发子 agent（并行调研能力没了）也不能用 `remember`（它写工作区内文件）——
  这是只读承诺的代价；`todo`（会话目录）与 `bash_bg`（同一份 `ro` `Exec`）保留；`webfetch` 仍可
  落盘到 `[paths].fetched`（工作区外，不在承诺内）。
- 负面（实测边界）：工作区本身在 `/tmp` 下时 `WorkspaceRo` 的 `/tmp:rw` 会放开写 —— 承诺限
  「非 `/tmp` 下的工作区」；改沙箱规则不属本轮。
- 负面：状态行恒多一段 `agent general`，窄终端更早剥掉 `model` 段；两个既有测试锚需反向重写，
  TUI 契约文档 N9 同改。
- 需实测：`WorkspaceRo` 在本机 Linux 的可用性（`bash -c 'echo x > f'` 被拒）；不可用时 fail-closed
  拦在切换前，不会静默可写。

## 关联

- 设计：[`docs/arch/main-agent-presets/design.md`](../arch/main-agent-presets/design.md)
- 上下文：[`docs/arch/main-agent-presets/context.md`](../arch/main-agent-presets/context.md)
- 前序：[`0079-custom-agents-role-views-and-prefix-tail.md`](0079-custom-agents-role-views-and-prefix-tail.md)（角色机制建成的形状）
- 被否的另一条线：[`0063-plan-mode.md`](0063-plan-mode.md)（`Plan | Yolo` 模式，已被本 ADR 取代）


## 修订（2026-12-21）：`plan` 的 `ro` 压过 `--no-sandbox`，取消 fail-closed

用户裁定：`plan` 的只读优先级高于 `--no-sandbox`（`config.toml` 的 `sandbox = "off"` 同），
否则 `plan` 在无沙箱环境里没有意义。据此推翻上面的决策 3 与 D4/D5：

- **`build_role` 对只读内置角色恒取 `Some("ro")`**（`assembly.rs`），`--no-sandbox` 与
  `config.sandbox="off"` 都不再覆写它；其余角色照旧遵守 off（`--no-sandbox` 对它们仍生效）。
- **三处 fail-closed 删除**：启动期 `ensure_readonly_role_has_sandbox`（`main.rs`）、
  `/agent` 切换的 `!has_sandbox()` 拒绝（`app_loop.rs::apply_agent_switch`）、
  `/resume` 的降级为 general（`app_loop.rs::apply_resumed_workspace`）。
- **`plan` 的提示按真实沙箱状态写**：`PLAN_PROMPT` 不再断言「shell 跑在只读沙箱里」；
  `roles::prompt_body(def, has_sandbox)` 在装配期按 `exec.has_sandbox()` 追加一句
  （有沙箱 ⇒ `ro` 语义；无沙箱 ⇒ 明说 `bash` 能改工作区、不要写）。
- 仍成立：`write` / `edit` 不在表内、`remember` 与三个 `subagent_*` 被摘、`Exec` 有沙箱时为 `ro`。

副作用：若本机没有 seabox / 关 `sandbox` feature，`plan` 仍可切，只读保证退化为「工具表 + 提示」，
`bash` 不再被拦（提示里已明说）。


## 修订（2026-12-26）：`plan` 恢复派发子 agent，只读子表继承父允许集

用户指出：`plan` 不能派发子 agent 让「并行调研」能力白丢。据此推翻上面的
「`append_parent_tools` 为只读内置角色减三个 `subagent_*`」：

- **父表恢复 `subagent_async` / `subagent_list` / `subagent_send`**（`remember` 仍摘）。
- **只读不再靠「不挂派发面」，而靠子表继承父允许集**：`build_role` 把
  `role.tools`（`plan` 的 9 元，无 `write` / `edit`）经 `SubagentSetup::with_parent_allow`
  传到 `child_tools`：`General` 与 `Custom` 都以它收窄（与角色自己的 `tools` 取交集），
  `Explore` 仍是「子表去写工具」。`Exec` 是同一份装配期 `ro`，子 agent 的 `bash` 也受限。
- **不可递归仍成立**：子表无追加段，`roles::find` 只查磁盘 ⇒ `agent:"plan"` 仍 `Err`。
- **提示同步**：`PLAN_PROMPT` 写「可派子 agent、它们同样无写工具」；`<role>` 段的工具
  清单改取追加后的父表（原先只列基础表，与实际表不符）；skill 段的
  「没有 plan 模式」改为「只读规划交给内置主 agent `plan`（`/plan [<任务>]` 或 `/agent plan`）」。
