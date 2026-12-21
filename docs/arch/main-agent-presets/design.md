# 预定义主 agent（内置 `plan`）— 架构设计

> 输入：[`context.md`](./context.md)（现状、约束、Q1–Q8 已澄清答复）。
> 三路候选：A 最小复杂度、B 可扩展（`RoleCatalog` + 角色能力数据化）、C 前缀缓存优先。采纳与否决见 §8。
> 前提：已裁定走 **agent（预定义角色）** 方案，不做 `docs/arch/plan-mode/` 那套 `Plan | Yolo` 模式（`ADR-0063` 仍为 proposed）。

---

## 1. 做成什么样子

一句话：**代码里多一个写死的主 agent `plan` —— 用 `/agent plan`（或 `--agent plan`）切过去后，这个会话不能改工作区文件、`bash` 也写不出东西；默认仍是 `general`，状态行与 `/status` 从此总是显示当前主 agent 是谁。**

**做完之后新增三件东西**：① 一张代码内置的角色表（本轮只有 `plan` 一条）；② `plan` 生效时注入系统提示的一段 `<role>`（以及它拿到的那张 11 元工具表、一个 `ro` 沙箱执行器）；③ 状态行与 `/status` 的「恒显示主 agent」一段。下面就是它们的样子。

### 1.1 产物一：代码里的内置角色表

在 `apps/ys-agent/src/roles.rs` 里加一张 `const` 表（磁盘 `AGENT.md` 仍然是另一个来源，两者不混）：

```rust
/// 内置主 agent 的唯一来源：不进磁盘扫描结果，也不被磁盘同名角色覆盖。
struct BuiltinRole {
    name: &'static str,        // "plan"
    description: &'static str, // "Read-only planner: investigate and produce a plan without changing files"
    /// 允许集（基础 11 元里挑）；`None` 不在本轮出现。
    tools: &'static [&'static str],
    /// 装配期强制档位（`"ro"`）。
    sandbox: &'static str,
    prompt: &'static str,
}

const BUILTIN_ROLES: &[BuiltinRole] = &[BuiltinRole {
    name: "plan",
    description: "Read-only planner: investigate and produce a plan without changing files",
    tools: &["read", "bash", "grep", "find", "ls", "ocr", "view_image", "websearch", "webfetch"],
    sandbox: "ro",
    prompt: PLAN_PROMPT,
}];
```

`PLAN_PROMPT` 是 `plan` 的 `<role>` 正文（约 12 行、≈ 700 B ≈ 180 token，**估算**）：

```text
You are the `plan` agent: you investigate and produce a plan, you do not execute it.

Constraints of this role:
- You cannot modify files in the workspace: `write` and `edit` are not available, and every
  shell command runs inside a read-only sandbox over the workspace (`/tmp` is writable).
- A denied write means the sandbox is working, not that a tool is broken.
- You cannot dispatch subagents (`subagent_async` is not available), and `remember` is not
  available either — its target file lives inside the workspace.

How to work:
1. Read the relevant code, `git diff`, `git log` to understand the current state.
2. State the plan as text: ordered steps, each naming the file or symbol it touches.
3. End by telling the user to run `/agent general` (or press Tab) when they are ready
   for the plan to be executed.
```

格式约束与例外：内置表没有 `label` / `model` / `effort`（前者显示用、后两者继承 —— 用户 `/model` > 配置）；合成出的 `RoleDef.path` 是 `builtin:plan` 这个**非磁盘 locator**（只用于 `<role source="…">` 与诊断），`scope` 取 `Scope::Project`（不参与 `scan` 去重，只被诊断/展示读）。

### 1.2 产物二：`plan` 生效时模型看到的工具面与提示尾段

`plan` 父表 = 基础 11 元去掉 `write` / `edit`（9 元）+ 追加段**按角色过滤**：保留 `bash_bg`（仅 interactive）与 `todo`，**移除 `remember` 与三个 `subagent_*`** ⇒ interactive 下 11 元、`-p` / `--json` 下 10 元（`general` 是 17 / 15 元）。顺序不变、追加段仍在末位 ⇒ 子表仍是父表 JSON 的字节前缀。

被移除的四项各有原因（不是拍脑袋）：

| 移除 | 原因 |
|---|---|
| `remember` | 它写的 `MEMORY.md` 就在 **`<workspace>/.yushan/memory/`**（`config.rs:684-699` 的 `roots[0]`、`store.rs:583`、`:627`）—— 那是**工作区内**文件，留着就破了只读承诺 |
| `subagent_async` / `subagent_list` / `subagent_send` | 派发出去的子 agent 表 `allow = None`（`subagent.rs:1382`）含 `write` / `edit`，而写工具直走 `tokio::fs` **不经沙箱**（`write.rs:53`、`edit.rs:944`）⇒ 父 `Exec` 的 `ro` 挡不住子 agent 写工作区（opencode #29811 同类洞） |
| （保留）`todo` | 写 `[sessions]` 下的 `<stem>.todo.json`（`store.rs:12`、`:102`）—— 工作区外，是 harness 自己的会话状态 |
| （保留）`bash_bg` | 与 `bash` 同一份 `Exec`（`ro`），只是在 `[paths].bg` 落输出文件（默认工作区外） |

系统提示**只在尾部多一段**（前面所有段逐字节相同；因 `subagent_async` 不在工具表，`<available_agents>` 也不渲染）：

```
<role name="plan" source="builtin:plan">
This session runs as the `plan` agent. The instructions below take precedence over the
generic guidance above; where they conflict, follow this block.
Tools available to this role: read, bash, grep, find, ls, ocr, view_image, websearch, webfetch. Calls outside this set are rejected by the runtime, not by you — do not attempt them.

<PLAN_PROMPT 正文>
</role>
```

执行器：`plan` 的 `Exec` 用 `SandboxPolicy::WorkspaceRo`（`--no-sandbox` / `sandbox="off"` 下不构造，见 §3 失败分支）：
- `bash` / `bash_bg` 在 Linux 上是 Landlock `/:ro` + `/tmp:rw` + `<workspace>:ro`；写工作区一律 `sandbox denied:`（**例外**：工作区本身落在 `/tmp` 下时，`/tmp:rw` 会放开写 —— 实测见 §6）。
- 派发能力被摘除 ⇒ 不存在可写子 agent 通道；`webfetch` 仍可落盘到 `[paths].fetched`（工作区外）。

### 1.3 产物三：接口的请求与回显

**请求**（UI → app，沿用现有 `Request`）：

```json
{"SetAgent":{"name":"plan"}}
```

**成功回显**（一行 `Outbound::Output`，且状态行/`/status` 随之变化）：

```
agent: plan
```

状态行（`general` 时也显示 —— 本次同时改这一条）：

```
⏸ Ready · agent general · deepseek-chat
⏸ Ready · agent plan · deepseek-chat
```

`/status` 输出（新增恒有的一行，位置与既有 `general` 时缺省相反）：

```
provider   deepseek
model      deepseek-chat
...
cwd        /home/zs/Develop/YuShan
agent      general
```

**失败回显**（全部保持当前角色不变，不写任何状态）：

| 情形 | 回显 |
|---|---|
| 沙箱不可用（feature 关闭 / seabox 不可用 / `--no-sandbox` / `sandbox="off"`） | `沙箱不可用 —— 不能切到 plan（plan 依赖只读沙箱保证不写工作区）；当前仍是 <general\|name>` |
| 未知名字 / 保留名（`general` 除外） | 既有文案：`未知角色 \`x\`；可用：general, plan, reviewer…` |
| 已是 `plan` | 既有文案：`agent: plan（未变）` |
| `--agent plan` 启动期且沙箱不可用 | stderr 一行原因 + 退出码 1（不进回合），与 `--agent <未知名>` 同形 |
| `/resume` 到一个 meta 记着 `plan` 的会话且沙箱不可用 | 一行 `沙箱不可用……以 general 恢复`，`meta.agent` 原值保留（与「已删角色」同规） |
| `subagent_async{agent:"plan"}` | `未知角色 \`plan\``；可用清单**只列磁盘角色**（`available`），不列 `plan` ⇒ 不诱导模型去猜 |

### 1.4 用户看到的一次会话

1. 默认启动（`general`）：提示、工具表、指纹与今天**逐字节相同**；状态行多了 `agent general`，`/status` 多一行 `agent      general`。
2. 用户敲 `/agent plan` → 回显 `agent: plan`，状态行变成 `… · agent plan · …`。
3. 用户问「帮我规划重构 X」→ 模型 `read` / `grep` / `bash git log` 调研，产出计划文本；若它试 `write` 会拿到「工具不存在」，若它试 `bash -c 'echo > f'` 会拿到沙箱拒绝（`sandbox denied:`）；它按提示在结尾让用户 `/agent general`。
4. 用户在 `plan` 里敲 `/agent general` → 工具表回到 17 元（`remember` 与三个 `subagent_*` 回来）、`write` / `edit` 回来、沙箱回 `rw`/配置档、提示去掉 `<role>`，从下一回合起按计划执行。
5. 下一次会话：`--agent plan` 或 `/agent plan` 启动/切换均记住角色（`meta.agent` 写 `plan`）；`/resume` 恢复回 `plan`（同一工作区也判「角色变」，走既有 `apply_resumed_workspace`）。
6. 纠错路径：用户在 `sandbox = "off"`（无论来自 `config.toml` 还是 `--no-sandbox`）或关闭 `sandbox` feature 的构建里切 `plan` → 一行原因、角色不变；`play` 拼错 → 既有「未知角色 + 可用清单」。
7. 兜底路径（真值在哪）：当前主 agent 的**唯一真值**仍是 `Config.current_agent`（`None` = general），UI 的 `AgentView.current` 是它的投影；`plan` 的只读保证的唯一执行点是装配期产出的 `Exec`（`BuiltAgent.exec`），不是提示文案。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 内置角色放 `roles.rs` 的 `const` 表，**不注入**磁盘扫描结果 | 扫描结果继续只代表磁盘；派发面（只看 `roles::find`）因此天然不含 `plan`，不用额外闸门 |
| **D2** | 主面解析 `find_main`（内置 → 磁盘），派发面继续 `roles::find`（磁盘） | 两个面各有唯一入口，不是两个都可以混用的 `find` |
| **D3** | 只读 = 不改**工作区**：工具表去 `write`/`edit` + `Exec` 固定 `ro` 档 + **角色专属地减 4 个追加段**（`remember` + 三个 `subagent_*`） | `remember` 写 `<workspace>/.yushan/memory/MEMORY.md`（工作区内）；子 agent 的 `write`/`edit` 不经沙箱 ⇒ 留着就是假只读 |
| **D4** | ~~`sandbox = "off"` 不被 `plan` 覆盖~~ → **2026-12-21 修订：`plan` 的 `ro` 压过 `off`**（`config.toml` 与 `--no-sandbox` 同） | 用户裁定：无沙箱环境里 `plan` 没有意义；其余角色仍遵守 off |
| **D5** | ~~fail-closed 三处~~ → **2026-12-21 修订：三处 fail-closed 删除** | `plan` 恒 `ro`；真拿不到沙箱时由提示文案说明「`bash` 可写、别写」 |
| **D6** | `plan` 不进 `<available_agents>`；进 `AgentView.order` | 只读子 agent 已有 `explore`；列出 `plan` 会诱导派发一个残缺角色（子表无追加段） |
| **D7** | TUI 状态行与 `/status` **恒显示**主 agent（`general` 也显示） | 用户明确要求「也需要展示当前的主agent是谁」；同改两个测试锚与 N9 |
| **D8** | `RoleDef.path` 复用为非磁盘 locator `builtin:plan`，**不加新字段** | `<role source="…">` 零改动；不为一个角色动 `RoleDef` 的所有构造点 |

## 2. 模块划分与落点

```mermaid
graph TD
  B[roles.rs 内置表 + find_main/agent_order] --> A[assembly.rs build_role / role_tail]
  A --> P[prompt.rs role_section 不变]
  A --> L[adapters/tools-basic launch.rs Exec ro + has_sandbox]
  A --> E[app_loop.rs 切换/恢复 fail-closed]
  B --> M[main.rs 启动角色解析 + 启动 fail-closed]
  B --> V[view.rs agent_view]
  V --> T[ys-tui-coding draw/commands 恒显示]
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `roles.rs` | 内置表 `BUILTIN_ROLES` + `builtin(name) -> Option<RoleDef>` + `is_readonly_builtin(name) -> bool` + `find_main`（内置→磁盘）；**`agent_order`（UI 清单 = general + 内置 + 磁盘）新增**，`available`（磁盘清单，`find` 错误文案用）保持原样 | 改 | `apps/ys-agent/src/roles.rs:12`（`RESERVED_NAMES`）、`:38`（`scan` 不动）、`:72`（`find` 保留为派发面）、`:86`（`available` + 新 `agent_order`） |
| `assembly.rs` | `build_role` 为内置只读角色算 `ro` 档（`sandbox_config` 或 `sandbox_override` 为 `off` 时不覆写）、`role_roster` 继续只读磁盘角色；**`append_parent_tools` 按角色减去 `remember` / 三个 `subagent_*`** | 改 | `apps/ys-agent/src/assembly.rs:208`、`:315`、`:329` |
| `prompt.rs` | 不改（`<role>` / `<available_agents>` 段序与文案零改动） | 不改 | `apps/ys-agent/src/prompt.rs:79` |
| `subagent.rs` | 不改（`plan_for` 继续 `roles::find` ⇒ `plan` 不可派发；`plan` 父表已无 `subagent_*` ⇒ 模型连入口都没有） | 不改 | `apps/ys-agent/src/subagent.rs:1206` |
| `app_loop.rs` | `apply_agent_switch` / `apply_resumed_workspace`：切到只读内置角色后 `!has_sandbox` ⇒ 一行提示 + 状态不变 / 回 general；两处取角色改 `find_main` | 改 | `apps/ys-agent/src/app_loop.rs:1570`、`:1659` |
| `main.rs` | `resolve_start_role` 三处 `find` → `find_main`；`assemble_startup` 后 `plan` 且无沙箱 ⇒ `Err`（退出 1） | 改 | `apps/ys-agent/src/main.rs:3192`、`:3644` |
| `adapters/tools-basic/src/launch.rs` | 新增 `Exec::has_sandbox(&self) -> bool`（`feature` 关闭恒 `false`） | 改 | `adapters/tools-basic/src/launch.rs:338` 旁 |
| `crates/ys-tui-coding/src/draw.rs` | 状态行 `agent` 段恒渲染（缺值 `general`） | 改 | `crates/ys-tui-coding/src/draw.rs:952` |
| `crates/ys-tui-coding/src/commands.rs` | `/status` 的 `agent` 行恒出现（缺值 `general`） | 改 | `crates/ys-tui-coding/src/commands.rs:940` |
| `apps/ys-agent/src/view.rs` | `agent_view` 的 `order` 改调 `agent_order`（含 `plan`） | 改 | `apps/ys-agent/src/view.rs:227` |

依赖方向：**`roles.rs` 不得认识 `Exec` / `SandboxPolicy`**（内置表里 `sandbox` 是 `&'static str` 档位名，翻译成策略只在 `assembly.rs` 调 `build_tools_filtered_with_budget` 的 `sandbox_override` 形参处发生）。`ys-tool` / `ys-protocol` 零改动。

## 3. 关键数据流

**切换（回合边界）**

```
Request::SetAgent { name: Some("plan") }
  └─ apply_agent_switch            (app_loop.rs:1659)
       ├─ name ∈ {None, "", "general"} → 回 general
       ├─ roles::find_main(roles, name)          ← 内置表优先，再磁盘
       │    └─ Err ⇒ 一行「未知角色…」，状态一字不改
       ├─ built = factory.build_role(ws, Some(def))
       │    ├─ 档位：sandbox_config 或 sandbox_override 是 "off" ⇒ 不钉 ro（保持 off）
       │    │        否则 builtin 只读角色 ⇒ "ro"；再否则原值
       │    ├─ 工具表：build_tools_filtered_with_budget(allow = def.tools)
       │    ├─ 父表：append_parent_tools 后，只读内置角色减去 remember / subagent_*
       │    └─ 提示：build_system_prompt_with_tail(tail = <role name="plan" source="builtin:plan">)
       ├─ if 只读内置角色 && !built.exec.has_sandbox()
       │    └─ 一行「沙箱不可用……当前仍是 X」；不写任何状态 ✗
       └─ 整体替换 agent / subagent / exec，写回 current_agent / meta_agent / role_model / role_effort
```

**启动**

```
scan_startup → roles::scan(roots)                    （磁盘角色，不含 plan）
  └─ resolve_start_role(--agent | resume.meta)
       ├─ --agent plan → find_main 命中内置 RoleDef
       └─ assemble_startup → factory.build_role(ws, Some(plan))
            └─ Err（或 has_sandbox 为假）⇒ main 返回 Err：stderr 一行 + 退出 1（不进回合）
```

**派发（子面，不变）**

```
subagent_async{agent:"plan"} → plan_for → roles::find(roles, "plan") → Err
                                （plan 不在磁盘角色集 ⇒ 未知角色；父回合只回一行）
plan 下：父表根本没有 subagent_async / subagent_list / subagent_send
         ⇒ 模型看不到也调不到派发面（无需依赖“子 agent 继承 ro”这件事）
```

**TUI 投影**

```
Config.current_agent (None = general)
  └─ view.rs:227 agent_view → AgentView{ current, order: agent_order(roles) = ["general", "plan", ...disk] }
       ├─ draw.rs:952  status_text ⇒ 恒有 "agent {current | general}"
       └─ commands.rs:940 /status ⇒ 恒有 "agent      {current | general}"
```

## 4. 有界性与可测不变量

- **M1 · general 零漂移**：`build_role(ws, None)` 的父/子表 JSON、`fixed_prompt_tokens`、`hint`、`tool_specs` 与今天逐字节相同；`build_system_prompt` 主体哈希 `0x2fd268573e284877`（`prompt.rs:1643`）与 `fp_tools` / `fp_parent` 两锚不变。变异靶：把内置表注入 `roles::scan` 或让 `role_roster` 指向含 `plan` 的清单 ⇒ `<available_agents>` 出现 `plan`、`general` 提示哈希变红。
- **M2 · 内置不可覆盖**：磁盘放一个 `plan/AGENT.md` ⇒ 扫描丢弃 + 一行诊断，`find_main("plan")` 仍是内置定义（`source = builtin:plan`）。变异靶：让 `load_role` 不拒内置名 ⇒ 磁盘 `plan` 的 `prompt` 出现在 `<role>` 里。
- **M3 · 只读的沙箱真值**：`plan` 装配出的 `exec` 的沙箱档位是 `WorkspaceRo`（Linux：`workspace:ro`）；`build_role(plan)` 下 `exec.has_sandbox()` 为真（有 `sandbox` feature 的构建）。变异靶：`assembly.rs` 传 `"rw"` 或 `None` ⇒ 沙箱档位断言 / `bash` 能写工作区的用例变红。
- **M4 · `off` 不被覆盖**：`sandbox_config = Some("off")` **或** `sandbox_override = Some("off")` 且角色是 `plan` ⇒ `has_sandbox()` 为假、`apply_agent_switch` 返回一行原因且 `current_agent` 不变。变异靶：把 `off` 也覆成 `"ro"` ⇒ 该用例红（会切成功）。
- **M5 · 派发面不含 `plan`**：`roles::find(roles, "plan")` ⇒ `Err`；`subagent_async{"agent":"plan"}` ⇒ 父回合得一行错误、不产生子 agent。`<available_agents>` 渲染的每一行都不含 `plan`。变异靶：把 `find_main` 错用到 `plan_for` ⇒ 该用例红。
- **M6 · 无派发通道**：`build_role(plan)` 的父表**不含** `subagent_async` / `subagent_list` / `subagent_send`（含 interactive 有 `backgrounds` 时）；交互配置下仍需保留 `bash_bg`。变异靶：把追加段过滤写成无条件全留 ⇒ 该用例红。
- **M7 · 工具表形状**：`plan` 父表 = 基础 9 元（无 `write` / `edit`）+ 保留追加段（`todo` 恒有；`bash_bg` 仅 interactive），**不含 `remember`**；父表 JSON 以子表 JSON 为前缀。变异靶：① 把 `plan` 的 `tools` 改成 `None` ⇒ 基础 11 元、用例红；② 不减 `remember` ⇒ 用例红（`<workspace>/.yushan/memory` 会被写）。
- **M8 · TUI 恒显示**：`/status` 与状态行在 `current: None` 时也含 `agent general`；`Some("plan")` 时是 `agent plan`；窄屏剥段顺序仍先掉 model。变异靶：改回 `if let Some` ⇒ 两个新断言红。
- **M9 · 无沙箱时 `plan` 不可用**：`--no-sandbox` / `sandbox="off"`（或 feature 关闭）下 `roles::find_main` 仍命中 `plan`，但 `apply_agent_switch` 返回一行含「沙箱」原因的消息且 `current_agent` 不变；`assemble_startup` 同样失败。变异靶：去掉 `has_sandbox` 门 ⇒ 该用例红。

## 5. 成本基线

| 形态 | 每会话 | 每轮 | 依据 |
|---|---|---|---|
| 默认 `general`（不变） | 0（字节不变） | 0 | `prompt.rs:1643` / `toolset.rs:878,883` 三锚 |
| `plan` 选中 | 提示尾段 ≈ 180 token（正文 ≈ 700 B）+ 工具表少 2 元（≈ −60 token） | 0（常驻尾段复用） | 正文按字节估算（**估算**）；工具表缩减按每元 schema ≈ 250 B 粗估（**估算**） |
| 切 `plan` 的那一次 | 前缀缓存冷启 1 次（提示尾不同 ⇒ 自 `<role>` 起不命中） | — | 与 `/agent <磁盘角色>` 同机制（`ADR-0079` D4） |

**每个数字要么实测（给出处），要么显式标「估算」**：上表除「三锚」外均为估算；落地后用 `e2e_skills` 那类 run_start 读数校准。

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| ~~`--no-sandbox` / `sandbox="off"` / 无沙箱环境下 `plan` 不可用~~ → **已作废**（2026-12-21）：`plan` 的 `ro` 压过 off，三处 fail-closed 删除 | — | — | 无沙箱时 `bash` 不再被拦，提示正文改说「不要写」 |
| `plan` 仍能 `webfetch` 落盘到 `[paths].fetched` | 用户误读「只读 = 一切不写」 | 模型用 `webfetch` | 工作区外（`[paths]` 可被用户配到工作区内 ⇒ 文档写清该例外）；`plan` 正文与文档明写范围 = 工作区文件 |
| `plan` 正文说「Tools available to this role … Calls outside this set are rejected」而实际还有 `bash_bg` / `todo` | 文案与工具面小不一致 | 模型用 `todo` | 与既有磁盘角色同形态（既存问题，非本轮引入）；`todo` 写会话目录（工作区外） |
| 窄终端状态行恒多 `agent general` 一段 | 更早剥掉 `model` 段 | 宽度 < 全部段之和 | 段序在 `[goal]` 后、`model` 前，剥尾仍先掉 model；更新宽度单测 |
| 工作区本身落在 `/tmp` 下 | `ro` 档挡不住写工作区 | 用户把项目放在 `/tmp` 下 | **实测已知边界**：`WorkspaceRo` 的 Landlock 规则恒放 `/tmp:rw`（`launch.rs:593`），`/tmp` 下的工作区写会成功；`plan` 正文与文档明写该例外（改规则属既有沙箱行为，不在本轮改） |
| 用户已有磁盘 `plan` 角色目录 | 升级后该角色被内置遮蔽（一行诊断） | 磁盘同名 | 诊断文案点名；`agent_order` 只列一次 |

动手前必须先验证：**`plan` 的 `Exec` `ro` 档真能挡住 `bash` 写工作区**（Linux Landlock 可用性在本机未实测过 `ro` 档；若不可用则由 fail-closed 拦在切换前，不会静默变可写）。建议先跑一条最小验证：`build_role(plan)` 后 `bash -c 'echo x > f'` 必须失败。

## 7. 测试矩阵

对应 `docs/design.md` §12。

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元 `roles.rs` | 磁盘同名 `plan` 被拒 + 诊断；`find_main("plan")` 返回 `source=builtin:plan`；`find(roles,"plan")` 是 `Err` 且其错误文案 **不含** `plan`；`agent_order` 含 `plan` 一次 | M2 / M5 |
| 单元 `assembly.rs` | `build_role(plan)`：基础 9 元 + 无 `remember` / 无 `subagent_*`、`todo` 恒有、`bash_bg` 仅 interactive；子表前缀成立；`has_sandbox()` 与档位；`off`（两个入口）时不覆写 | M3 / M4 / M6 / M7 |
| 单元 `roles/assembly` | `build_role(ws, None)` 与 `build(ws)` 逐字节相等（既有 M1 用例不放宽）；`role_roster` 在只有 `plan` 时是 `None` | M1 |
| 单元 `subagent.rs` | `plan_for(Custom("plan"))` ⇒ `Err` | M5 |
| 单元 `app_loop.rs` | `view.agent.order` 含 `plan`（既有 `vec!["general","reviewer"]` 断言改为含 `plan`） | D6 |
| 单元 `main.rs` | `--agent plan` 解析（`find_main`）；`assemble_startup` 无沙箱时 `Err` | D5 |
| 单元 `ys-tui-coding` | `agent_segment_shows_general_by_default`（原 `agent_segment_absent_for_general` 反转）；`/status` 恒有 `agent` 行；**5 条精确宽度断言**（`draw.rs:2777` / `:2786-2794` / `:2809` / `:2980` / `:2955`）的期望串插入 `· agent general`；窄屏剥序仍先掉 model | M8 |
| e2e（沙箱环境的 `--ignored`） | `ys-agent --json --agent plan "…"`：模型能读、`write` 不可用、`bash` 写工作区被拒 | M3 |

## 8. 决策与否决理由

### 候选三形态（收编，不单独存档）

| 候选 | 一句话形态 | 采纳/否决 |
|---|---|---|
| **A 最小复杂度** | `roles.rs` 加 `BUILTIN_MAINS` 常量表 + `find_main`/`find_dispatch` 两个解析面 + `agent_order` 与 `role_roster` 拆开；`RoleDef` 加 `origin` 字段；`plan` 追加段摘掉 `remember` / `subagent_*` | **采纳主体**：内置表 + 双面解析 + `off` 不覆盖 + 三处 fail-closed + **角色专属减追加段**。**否决一处**：加 `origin` 字段（改用合成 `path`，D8） |
| **B 可扩展（`RoleCatalog` + 角色能力数据化）** | 建 `RoleCatalog`（内置 + 磁盘合并）、`RoleDef` 加 `sandbox: RoleSandbox` / `surface {ui, dispatchable}` 字段、磁盘 frontmatter 新增 `sandbox` 键、`resolve_policy` 扩一参 | **否决**：本轮只有一个内置角色，`RoleCatalog` 与 frontmatter 新键都无第二个消费者；改 `resolve_policy` 签名波及 `adapters/tools-basic` 约 20 处测试；`dispatch_out` 位自认「本轮不启用」= 预留无用缝（自家 `docs/TODO.md` 的 M1.5/M2 还在等真实消费者） |
| **C 前缀缓存优先（`scan` 末尾注入合成 `RoleDef`）** | 不新建解析面，把 `plan` 当「扫描产物」注入既有 `Vec<RoleDef>`，`find`/`available` 零改动，靠 `role_roster` 滤掉 | **否决**：`scan` 语义从「磁盘扫描」变成「磁盘 + 内置」，`scan` 的多条精确断言（`roles.rs:345` `len()==1` 等）都要改，且派发面必须再补一道 `is_ro_builtin` 闸门才挡得住 `subagent_async{agent:"plan"}`；不做额外的表面一致，换来两个面要各自打补丁（D1/D2 反向） |

### D1 内置角色是「第二来源」，不进磁盘扫描结果

`roles::scan` 仍只返回磁盘角色；内置定义走 `roles::builtin(name)`。理由：让「派发面只看磁盘」是**结构性**成立，而不是靠后置过滤。**否决**「注入 `Vec<RoleDef>`」（候选 C）：`subagent.rs:1206` 的 `plan_for` 走 `roles::find`，注入后必须再加一道 `is_ro_builtin` 检查才能拒派发；且 `scan` 的既有精确断言全部要改。

### D2 两个解析面各有唯一入口

主面 `find_main`（内置 → 磁盘，返 **owned** `RoleDef`）；派发面继续 `roles::find`（磁盘）。UI 清单新函数 `agent_order`（含 `plan`）给 `agent_view`；`available`（磁盘清单）留给 `find` 的未知角色错误文案 —— **不让派发面的回显列出 `plan`**（列出等于诱导模型去派发它）。

### D3 只读承诺 = 工作区：工具表去 `write`/`edit` + `Exec` 固定 `ro` + 角色专属减 4 个追加段

三件同时成立才算承诺。**为何必须减追加段**（审核 R1/R2 纠正了初稿的「不动追加段」）：
- `remember` 写的 `roots[0]/MEMORY.md` 就是 `<workspace>/.yushan/memory/`（`config.rs:684-699`、`store.rs:583`）⇒ 留着就能改工作区文件。
- 派发出去的子 agent 表 `allow = None`（`subagent.rs:1382`）含 `write`/`edit`，而写工具直走 `tokio::fs` 不经 `Exec`（`write.rs:53`、`edit.rs:944`）⇒ 父 `Exec` 的 `ro` 挡不住子 agent，必须摘掉派发面。

**契约影响**：`fp_parent` 与「每个角色父表含追加段」（`assembly.rs:798`）测的是磁盘/合成角色，**不动**；`plan` 另行断言自己的父表形状。保留 `todo`（写会话目录，工作区外）与 `bash_bg`（同一份 `ro` `Exec`）。**否决「只靠提示约束」**：工具面无强制力。**否决「不动追加段」**（初稿）：如上也。

### D4 ~~`off` 不被 `plan` 覆盖~~ → **`plan` 的 `ro` 压过 `off`**（2026-12-21 修订）

用户显式关沙箱时 `plan` 必须 fail-closed 而不是偷偷替他开一个。**两个入口**：`sandbox_override`（`--no-sandbox`，`assembly.rs:225`）与 `sandbox_config`（`config.toml` 的 `sandbox`，`config.rs:489`）—— 后者走 `resolve_policy(over, config)` 的 `config` 位，而 `over` 优先（`launch.rs:19-39`），所以**只看 override 会被 `config=off` 绕过**。任一为 `off` ⇒ 不钉 `ro`。

### D5 fail-closed 三处，判据唯一

判据 = `只读内置角色 && !built.exec.has_sandbox()`。**否决**在 `build_role` 返回新 `BuildError` 变体：`BuildError` 在 `ys-runtime`（不该认识沙箱）；且 `build_role` 还被 `/resume` 内工作区恢复等路径调用，各路径的「失败后怎么办」不同（切换＝不动、恢复＝回 general、启动＝退出 1）。

### D6 `plan` 不进 `<available_agents>`

现有 `role_roster` 读磁盘角色 ⇒ 零改动即成立。**否决**让 `plan` 可派发：派发出去的子 agent 无追加段（`toolset.rs` 契约），`plan` 的提示承诺对子面不成立，只会诱导模型派一个残缺角色；只读子 agent 已有 `explore`。

### D7 TUI 恒显示当前主 agent

改判据而不是加开关（用户要求「始终看到当前是哪个主 agent」）。`AgentView.current` 仍是 `Option<String>`（`None` = general，协议不变），只在渲染侧补 `general`。**代价**：`draw.rs:2922` 的 `agent_segment_absent_for_general`、`commands.rs:2682` 的 `status_text_shows_agent_only_when_not_general` 反向重写；**5 条精确宽度断言**（`draw.rs:2777` / `:2786-2794` / `:2809` / `:2980` / `:2955`）的期望串要插 `· agent general`；`docs/design-final/custom-agents.md` N9 同步改。

### D8 `RoleDef.path` 复用为非磁盘 locator

内置 `plan` 的 `RoleDef.path = "builtin:plan"`。**否决**给 `RoleDef` 加 `origin: Origin` 字段（候选 A/B）：`RoleDef` 有 4 处手写构造 + 多处字段断言，为一个角色全改；`path` 目前的唯一消费者是 `<role source>` 与诊断文案（`assembly.rs:45`、`subagent.rs:1508`、`roles.rs:284`），没有 IO 用途。

**同类调研（Step 2）**：opencode 的 `plan` 是**内置主 agent**（权限栅栏的 `build`/`plan` 双主 agent），公开 issue #29811「Plan agent 能派发可写子 agent」与 #58537「MCP 工具绕过只读」说明「只 deny 原生 edit、不处理派生面」的漏洞 —— 本设计以「**摘掉派发面**（`plan` 父表无 `subagent_*`）+ `plan` 不进 `available`」正面关掉前者。Claude Code 的 plan-mode 是回合内模式（需门禁/应答信道），本项目不采用（`ADR-0063` 仍 proposed）。

## 9. 明确不做

- 不做 `Plan | Yolo` 模式、`SetPlanMode` / `EnterPlanMode` / `ExitPlanMode` / 第四应答信道 —— `ADR-0063` 保持 proposed，不因本设计实施。
- 不做 `/plan` 命令 —— 只用 `/agent plan`、`--agent plan`、Tab、`PickAgent` 浮层。
- 不给磁盘角色新增 `sandbox` frontmatter 键、不做 `RoleCatalog`、不做角色能力位（`dispatch_out` 等） —— 无第二消费者，候选 B 已否决。
- 不改 `plan` 的 `model` / `effort`（继承 `user > role > config`）。
- 不把 `plan` 变成可派发子 agent；不动 `explore` 内置语义。
- 不收紧 `todo` / `fetched` 的落盘（工作区外）；**但 `remember` 已从 `plan` 父表摘除**（D3）。

## 10. 若将来要动，接口在哪

- **第二个内置角色**：往 `BUILTIN_ROLES` 加一条即可（`tools` / `sandbox` / `prompt` 已是数据）；每个新角色只要进 `agent_order` 就自动可 `/agent` 切、进 Tab 轮转。
- **磁盘角色也能声明 `sandbox: ro`**：在 `roles.rs` 设 `sandbox_field()`（与 `effort_field` 同规）并把 `BuiltinRole.sandbox` 改成 `RoleDef` 上下文字段 —— 目前不开，因为无消费者且要动 `skills::Key`。
- **模式方案（ADR-0063）若将来仍要做**：`plan` 角色与 `Plan | Yolo` 模式可共存（角色管工具面/沙箱，模式管回合内门禁）；`/plan` 命令名未被本设计占用。
- **`plan` 若将来要能派只读子 agent**：先把 `child_tools` 改成「父是只读角色时子表也去 `write`/`edit`」，再接回 `subagent_async`（否则重现审核 R2 的逃逸）。
- **`plan` 若要去掉 `todo`**：同一处过滤再减一项（`todo` 写会话目录，已在工作区外，本轮保留）。

## 11. 相关文档

- [`context.md`](./context.md) — 上下文、约束与 Q1–Q8 已澄清答复
- [`../../adr/0085-builtin-plan-agent.md`](../../adr/0085-builtin-plan-agent.md) — 决策记录
- [`../../design-final/custom-agents.md`](../../design-final/custom-agents.md) — 角色机制 as-built（N9 随本设计改）
- [`../../../docs/adr/0063-plan-mode.md`](../../adr/0063-plan-mode.md) — 被否的另一条线（模式方案）
