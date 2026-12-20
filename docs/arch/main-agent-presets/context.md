# 预定义主 agent — 架构上下文

> 产出：`/arch-explore`。用途：为「**提供几个预定义的主 agent，其中 `plan` 是负责思考与做计划的主 agent，默认仍是 `general`**」界定现状、约束与范围，供后续 `arch-design` 使用。
> 证据均带 `文件:行号`，对应当前工作区 `master`（基线 `6618127`，核实于 2026-12-20）。

---

## 概述

一句话：**「主 agent 可切换」这件事已经由自定义角色机制建成（`/agent <name>` / `--agent <name>` / 空输入 Tab），但可切换的角色全部来自磁盘 `.yushan/agents/<name>/AGENT.md`；内置的只有 `general` 与 `explore` 两个保留名（后者只作 subagent）。本轮要在不改机制的前提下补上「随发行预置」的主 agent 集合，`plan` 为首个，默认仍为 `general`。**

---

## 现有架构

### 模块边界

```text
crates/ys-tool/src/subagent.rs       SubagentMode { General, Explore, Custom(String) }
crates/ys-protocol/src/request.rs    Request::SetAgent { name: Option<String> }（UI → app）
crates/ys-session/src/meta.rs        SessionMeta.agent（会话记录的当前角色）
crates/ys-tui-coding/src/            命令表 `/agent`、PickAgent 浮层、AgentView{current, order}、Tab 轮转

apps/ys-agent/src/
  roles.rs        角色定义（RoleDef）、两层根扫描 scan、唯一取名口 find、可选清单 available
  assembly.rs     AgentFactory::build_role(ws, Option<&RoleDef>)：唯一装配接缝，主表 + 子表
  prompt.rs       尾插段 <role> / <available_agents>（build_system_prompt_with_tail）
  subagent.rs     plan_for() / child_tools() / child_limits_for()：按角色派生派发面
  app_loop.rs     apply_agent_switch()（Request::SetAgent 臂，整体重建 agent）
  config.rs       current_agent / meta_agent、effective_model()、role_model / role_effort
  view.rs         agent_view() → AgentView
  main.rs         --agent 参数、scan_startup() 里的 roles::scan、resolve_start_role()
```

### 核心抽象

| 抽象 | 位置 | 要点 |
|---|---|---|
| `RoleDef` | `apps/ys-agent/src/roles.rs:16` | `name / label / description / tools(Option<Vec<String>>) / model / effort / prompt / path / scope` |
| `RESERVED_NAMES` | `roles.rs:12` | `["general", "explore"]` —— 由代码保证语义，磁盘目录不得覆盖（`roles.rs:142` 直接拒绝 + 诊断） |
| `roles::scan` | `roles.rs:38` | 两层根 `[<cwd>/.yushan/agents, <home>/.yushan/agents]`，项目级同名胜、按名升序、有界读 |
| `roles::find` | `roles.rs:72` | **唯一取名口**；`"general"` / `""` / 未知名一律 `Err`（调用方按「回 general」处理） |
| `roles::available` | `roles.rs:86` | 返回 `["general", <自定义名升序>]` —— 主切换 / Tab / `/agent` 浮层的候选源 |
| `AgentFactory::build_role` | `assembly.rs:208` | 一次装配：子表（基础 11 元按 `tools` 过滤）+ 父表（恒有追加段）+ 尾插提示 |
| `SubagentMode` | `crates/ys-tool/src/subagent.rs:8` | `General \| Explore \| Custom(String)`；`Clone` 非 `Copy`；**跨边界只传名字** |
| `current_agent` / `meta_agent` | `config.rs:281-283` | 前者生效、后者会话 meta 应写值（`--agent` 只改前者，D14） |
| `effective_model` | `config.rs:340` | `user_model > role_model > model`；`effort` 同源 |
| `AgentView` | `crates/ys-tui-coding/src/view.rs:67` | `{ current: Option<String>, order: Vec<String> }`；`general` 不参与 Tab 轮转（`:74`） |

### 关键数据流

```text
启动
  └─ main.rs:3462  roles::scan(roots) → Arc<Vec<RoleDef>>
       └─ resolve_start_role(roles, resume_meta, --agent)  → current_agent / meta_agent / role_model / role_effort
            └─ AgentFactory::build_role(ws, Option<&RoleDef>)

切换（回合边界，Request 只在回合之间被消费）
  `/agent <name>` / `--agent <name>` / Tab / PickAgent
    └─ Request::SetAgent { name }
         └─ app_loop.rs:1659 apply_agent_switch()
              ├─ name ∈ { None, "", "general" } → 回 general
              ├─ roles::find() 未知名 → 一行提示、状态不变
              └─ factory.build_role(ws, target) 整体替换 agent + subagent + exec

派发（子视图）
  subagent_async{ agent: "<name>" }
    └─ subagent.rs:1206 plan_for() → General/Explore 走内置路径，Custom(name) 查 roles::find
         └─ child_tools() / 提示 / child_limits_for() 三处派生

系统提示（尾插）
  cwd → head → <project_context> → <role> → <available_agents> → <available_skills>
    （roles = 已扫描到的角色清单；空表 ⇒ 不渲染段）
```

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| 无新增 | —— | —— | 本需求不引入新 crate |

---

## 约束

### 技术约束

1. **前缀缓存锚点**：`toolset.rs` 的 `prefix_fingerprint_is_anchored_and_stable` 钉住 `fp_tools = 0xfcd519950bd8fa90`、`fp_parent = 0x3df9a5cad459c9cd`；`prompt.rs:1643` 钉住主 agent 提示主体 `0x2fd268573e284877`。**`general`（默认路径）必须逐字节不变** —— 新增内置角色的任何注入都不得改动这两处输入。
2. **`general` / `explore` 保留名**（`roles.rs:12`）：磁盘不可覆盖；新增内置角色要回答「是否同样不可覆盖」，以及清单里要不要出现（`available()` 尾部追加 vs 独立内置表）。
3. **主表/子表关系**（`assembly.rs:234-236` + `toolset.rs` 断言）：子表 = 基础 11 元按 `tools` 过滤；父表 = 子表 + 追加段（`bash_bg` / `subagent_async` / `subagent_list` / `subagent_send` / `todo` / `remember`，`APPENDED_TOOL_NAMES`）。**过滤只作用于基础 11 元**，追加段恒在 —— 所以即便 `plan` 只给只读工具，它的主 agent 视图仍会带 `todo` / `subagent_async` / `remember`。
4. **`ys-tool` 不得依赖 `ys-model` / `ys-runtime`**：跨边界只能传名字（`SubagentMode::Custom(String)` 已是这个形状）。
5. **`Agent` 不可变**：切主 agent = `build_role` 整体重建（与 `/resume` 换工作区同一机械动作），**不是**热改工具表。
6. **工具面恒定**（`toolset.rs:96` 的既有裁定）：模型侧不因模式切换而看到「工具消失」。
7. **系统提示是回合级字段**，回合内不可更换。
8. **`capabilities.rs` / `roles.rs` 绝不 print**，诊断作为返回值 / `Outbound::Output`。

### 与既有 `plan-mode` 设计的关系（重要分叉）

`docs/arch/plan-mode/` + `ADR-0063`（status: **proposed，未落地**）设计的是**另一条线**：会话级 `Plan | Yolo` 只读模式 —— 工具表不变 + `write`/`edit` 在 `call()` 开头门禁拒绝 + 新开 UI→app 应答信道给 `ExitPlanMode`。代码里当前 **没有** `SetPlanMode` / `EnterPlanMode` / `ExitPlanMode`，且 `prompt.rs:246` 仍对模型声明「this runtime … has no plan mode」。

本需求（`plan` 作为**预定义主 agent**，靠角色机制切换、走 `build_role` 重建）与 ADR-0063（**模式**，工具表恒定 + 调用期门禁、不重建）是两种不同的实现路径，**设计前必须裁定：替代 / 并存 / 先做哪个**。已知张力：

| | ADR-0063 模式方案 | 本需求角色方案 |
|---|---|---|
| 工具表 | 不变（门禁在 `call()` 开头） | 按 `tools` 过滤基础 11 元（工具面会变） |
| 切换动作 | 原地生效，无重建 | 整体重建 agent（有冷启，但无害） |
| 触发 | `/plan` `/yolo` + 模型可 `EnterPlanMode` | `/agent plan` / `--agent plan`（纯用户选择） |
| 是否只要「只读」 | 只读由门禁+只读沙箱两层保证 | 只读只能靠不给 `write`/`edit`（**`bash` 仍可写**，除非配 sandbox `ro`） |
| 缓存 | 命中（提示末尾追加段） | 换角色 ⇒ 全新提示 ⇒ 前缀缓存冷启 |

> 事实性指针：`docs/arch/plan-mode/context.md:132` 明确把「agent 切换 / 多主 agent」列为当时**范围外**，理由是同一条 ADR-0024 D6（只有主 agent 有 todo，靠子表是父表字节前缀保证）—— 而那个理由后来被自定义角色机制（`custom-agents` + ADR-0079）解决了：`general`/`explore` 保留名 + `build_role(ws, Option<&RoleDef>)` 已经落地。**因此「多主 agent」不再是范围外的技术障碍。**

### 性能约束

- 切换 = 一次 `build_role`（同步装配 + 读磁盘定义），无网络往返；无缓存冷启之外的额外成本。
- 新增内置角色不得让 `general` 的提示 / 工具表字节数变化（前缀缓存是全局共享前缀）。

### 演进约束

- 角色定义字段（`name / description / tools / model / effort` + 正文）已经定型（ADR-0079），本需求应尽量**复用**而不是新增字段。
- `AgentView.order` 已经是「`general` 在首位 + 其余按名升序」的契约（`roles.rs:85`、`prompt.rs:1767`）；内置角色的插入位置会影响状态行与轮转顺序。

### 组织约束

- 「不做安全」是定位：`plan` 若声称「只读」，必须说明**只读的保证强度**（只是少给工具 ≠ `bash` 不能写），不得暗示沙箱级隔离（沙箱是 seabox、配置项 `sandbox = ro`）。
- 文档 / 注释 / 提交信息用中文；注释一行上限；函数 ≤100 代码行（`scripts/lint-fn-length.py`）。

---

## 需求范围

### 范围内（初步，待确认）

- 一套**随发行预置**的主 agent 集合，至少含 `plan`（思考与规划）与默认的 `general`。
- 内置角色如何被发现：注入到 `roles` 扫描结果 / 独立内置表 / 随发行安装的默认 `AGENT.md` 文件 —— 三选一，待设计。
- 复用既有入口：`/agent plan`、`--agent plan`、Tab 轮转、`/resume` 恢复、会话 meta 记录（`meta.agent`）。
- `plan` 的提示正文（尾插 `<role>`）与工具面（**是否只读、只读到什么程度**）。
- `general` 默认路径逐字节不变（指纹锚不动）。

### 范围外（明确不做的）

- 新造一套「模式 / 状态机」机制（若采用角色方案）。
- 沙箱内部实现（只消费 seabox 的 `sandbox = ro` 配置）。
- 动态插件（ADR-0021 只留装配缝）。
- 改动前缀缓存契约。

### 关键场景（初步）

- 场景 1：用户敲 `/agent plan` → 状态行显示 `plan` → 模型以只读约束调研并产出计划文本 → 用户 `/agent general` 回到可写状态（或反之）。
- 场景 2：`--agent plan` 启动 → 会话 meta 记 `plan` → `/resume` 恢复回 `plan`（策略 `resolve_start_role` 已实现，需验证内置角色走同一路）。
- 场景 3：默认 `general` 启动 → 提示 / 工具表逐字节与今天相同（指纹锚绿）。
- 场景 4：`plan` 作为 subagent 被派发？—— 待定。
- 场景 5：模型想自己进入规划 —— 不在本需求（那是 ADR-0063 的 `EnterPlanMode`）。

---

## 已澄清（2026-12-20 用户答复）

- **Q1 形态**：内置角色**默认写死**（代码内置，不靠磁盘 `AGENT.md`）。
- **Q2 `plan` 的能力边界**：**不改文件，`bash` 也不能写，需要 sandbox 保证**。
  核实：`write` / `edit` 直接走 `tokio::fs`（`adapters/tools-basic/src/write.rs:48-53`、`edit.rs:944`），**不经沙箱** ⇒ 只读必须拆成两件：① 工具表去掉 `write` / `edit`（角色 `tools` 字段天然表达）；② 装配期把沙箱档位设成 `ro`（`Exec::detect_with_override` 的 `over` 优先，`launch.rs:272`；`sandbox_policy` → `SandboxPolicy::WorkspaceRo`，`launch.rs:32`），覆盖 `bash` / `bash_bg` / `grep` / `find` 的子进程。
- **Q3 形态抉择**：采纳 **agent（预定义角色）**，不做独立模式 —— 理由见下。

### Q3 建议与理由

| 维度 | agent（预定义角色） | 模式（ADR-0063） |
|---|---|---|
| 机制现状 | **已有**（ADR-0079 accepted）：`build_role(ws, Option<&RoleDef>)` 一次装配工具表 + 沙箱 + 提示 | **未落地**（proposed）：`SetPlanMode` / `EnterPlanMode` / `ExitPlanMode` 全无 |
| sandbox 档位 | 装配期决定：切角色即重建 `Exec`（`toolset.rs:176`）+ 工具表 | ADR-0063 立了「工具表恒定」⇒ 改档位要新开内部可变挂载点；`Exec` 已 `Arc` 冻结进工具（`subagent.rs:1341` M8） |
| 只读实现 | 两件同时可表达：`tools` 过滤去掉 `write`/`edit` + `sandbox = ro` | 要靠门禁拒绝 `write`/`edit` 调用 + 只读沙箱，两套新面 |
| 入口 / 状态 | `/agent plan`、`--agent plan`、Tab、状态行、`meta.agent`、`/resume` 恢复**全部现成** | 新命令 `/plan` `/yolo`、新请求变体、新应答信道（第四通道） |
| 唯一成本 | 切角色触发提示变化 ⇒ 该次前缀缓存冷启 | 无冷启（但需门禁/信道） |

结论：**用 agent**。用户的诉求（主 agent 字符串、默认 `general`、`plan` 只读且需沙箱保证）正落在装配期，而角色机制是唯一已有装配期的位置；模式方案的价值在「模型自行进入 / 回合内切换」，本需求并未要求。

设计要处理的三处硬点（现有不变量造成）：

1. **内置定义进不了 `roles::find`**：`RESERVED_NAMES = ["general", "explore"]`，`find()` 对保留名返回 `Err`（`roles.rs:72-83`）⇒ 内置 `plan` 要么在 `scan` 之后注入一条 `RoleDef`，要么让 `find` 认识内置表；磁盘目录不得覆盖它。
2. **`<role source="…">` 属性需要值**：`role_section` 用 `tail.source.display()`（`prompt.rs:70`）；内置角色无磁盘路径 ⇒ 需要一个内置来源标识。
3. **沙箱档位目前不是 `RoleDef` 的字段**：`build_role` 只用 `sandbox_override`（`assembly.rs:225`）；内置 `plan` 绑定 `ro` 的落点待设计（内置角色硬编码策略 / 定义字段）。
4. **零漂移锚点**：`general` 路径的 `fp_tools = 0xfcd519950bd8fa90`、`fp_parent = 0x3df9a5cad459c9cd`、提示主体 `0x2fd268573e284877` 必须不变（内置角色只在被选中时生效）。

## 未澄清问题

- [x] **Q1 形态**：内置角色默认写死。（已答）
- [x] **Q2 `plan` 能力边界**：不改文件 + `bash` 也不能写 + sandbox 保证。（已答）
- [x] **Q3 与 ADR-0063 的关系**：用 agent 方案（预定义角色），不做独立模式。（已答）
- [x] **Q4 集合规模**：本轮只加 `plan`（`general` 默认、`explore` 只作 subagent）。（2026-12-20 用户确认「写进去」）
- [x] **Q5 是否可派发**：`plan` 进 UI 清单（新函数 `agent_order`），不进 `<available_agents>` / `available`、不参与 `subagent_async` —— 所以两处清单要拆开（`role_roster` 与 `available` 今天读同一份）。（同上）
- [x] **Q6 入口**：只用 `/agent plan` / `--agent plan`，不新增 `/plan`。（同上）
- [x] **Q7 model / effort**：不钉住，沿用 `user > role > config`。（同上）
- [x] **Q8 沙箱降级**：fail-closed，拿不到沙箱拒切 + 一行原因；`--agent plan` 启动期退出。（同上）

### Q4–Q8 建议（已采纳）

| 项 | 建议 | 理由 |
|---|---|---|
| **Q4 集合** | 本轮只加 `plan`；`general` 仍是默认；`explore` 维持只作 subagent | 用户只点名了 `plan`；每多一个角色都让 `<available_agents>` / `order` / Tab 轮转多一项，而其余角色用磁盘 `AGENT.md` 已经能写 |
| **Q5 可派发** | `plan` 进 UI 清单（`AgentView.order`，可 `/agent plan` / Tab / 浮层），**不进** `<available_agents>`、不参与 `subagent_async` | 派发出去的子 agent 没有追加段（无 `todo` / `subagent_*`），只读子 agent 已经有 `explore`；把 `plan` 写进提示清单只会诱导模型派发一个残缺角色。现状两处共用同一份清单（`assembly.rs:315` `role_roster` 与 `view.rs:228` `available`），**需拆成两个面** |
| **Q6 入口** | 只用既有 `/agent plan` 与 `--agent plan`，**不新增 `/plan`** | `/plan` 已被 ADR-0063（proposed）占名（`/plan` 进模式 / `/yolo` 退出）；它也容易让用户误以为有回合内切换。若将来再上模式，名字不撞 |
| **Q7 model / effort** | 不钉住：`plan` 不设 `model` / `effort`，沿用 `user > role > config`（`config.rs:340`/`504`），默认 effort 就是 `high` | 钉模型会出新用户无凭证就失败 / 账单意外；想调就用既有 `/model` / `/effort` |
| **Q8 沙箱降级** | **fail-closed：偷不到沙箱就拒绝切到 `plan`**，一行提示说明原因（feature 关闭 / seabox 不可用 / `--no-sandbox`），当前角色不变；`--agent plan` 启动期同样退出 | 用户明确要求「`bash` 也不能写」——没有沙箱就做不到，静默降级 = 假承诺。搬运已有 fail-closed 纪律：未知名 `--agent` 退出（`main.rs:3209`）、按名指模型拿不到凭证报错（`subagent.rs:1225`）。**判据现成**：`BuiltAgent.exec.sandbox().is_none()`（`launch.rs:338`，已在测试里用，`assembly.rs:685`）⇒ `apply_agent_switch` 在 `build_role` 后检查就够，不新增探测 |

#### 附带发现（建议纳入设计）

- **只读承诺的范围是「工作区」**：父表恒有追加段（`APPENDED_TOOL_NAMES`：`bash_bg` / `subagent_async` / `subagent_list` / `subagent_send` / `todo` / `remember`），其中 `remember` 直写 `MEMORY.md`（`adapters/tools-memory/src/store.rs:627` `write_atomic`）、`todo` 写清单 —— **不经沙箱**。`webfetch` 也落盘到 `[paths].fetched`。建议 doc 里明说：「不改文件」指**工作区**；运行时自己的状态落点（memory / todo / fetched）不受拘束。
- **`bash` / `bash_bg` 保留但跑在 `ro` 沙箱**（`WorkspaceRo`，`launch.rs:32` ⇒ Linux Landlock `workspace:ro` `launch.rs:592`）；这样才能 `git diff` 类只读命令。`bash_bg` 也要看沙箱：它拿同一份 `Exec`（`bg_tools.rs:44`）。

---

### TUI 展示现状（本次补充要求）

**已有两处展示，但 `general` 时都不出现：**

| 位置 | 代码 | 现状 |
|---|---|---|
| 状态行顶部常驻段 | `crates/ys-tui-coding/src/draw.rs:951-954` | `if let Some(agent) = &app.view.agent.current { segs.push(format!("agent {agent}")) }` —— 段序在 `[goal]` 后、`model` 前；`current: None`（general）时**完全不出现** |
| `/status` 输出行 | `crates/ys-tui-coding/src/commands.rs:940-944`、`:983` | `agent_line = view.agent.current.map(\|name\| format!("agent      {name}"))` —— 同样仅非 general 时出现 |
| `/agent` 浮层 / Tab 轮转 | `commands.rs:2684`、`prompter.rs:155`、`view.rs:74` | 候选来自 `AgentView.order`，`general` **不参与 Tab 轮转**（只能靠循环回头） |

`AgentView { current: Option<String>, order: Vec<String> }`（`view.rs:67`）里 `current: None` 与「general」是同一个值，投影在 `apps/ys-agent/src/view.rs:228`（`current: cfg.current_agent.clone()`）。

既有测试锚：`draw.rs:2922` `agent_segment_absent_for_general`（**断言 `!text.contains("agent ")`**）、`commands.rs:2682` `status_text_shows_agent_only_when_not_general`、`design-final/custom-agents.md` N9「状态行角色段（`general` 时无）」。

**本次要求：TUI 要总是展示当前主 agent（含 `general`）** ⇒ 上述两个测试锚与 N9 需要同改（变成「`general` 恒显示」），且不能只改文案不改判据。

---

## 后续建议

- 先回答 Q4–Q8，然后用 `arch-design` 做方案设计。
- 若裁定走角色方案：设计重点是**内置角色从哪来、注入到哪**（`roles::scan` 之后 merge？`available()` 列表？`build_role` 收 `&RoleDef` 是否为无路径的合成定义留口），以及**零漂移锚点**（`general` 路径的 `fp_tools` / `fp_parent` / 提示主体哈希）。
- 若 `plan` 需要「只读」：建议做个小规模 `prototype` 验证「只少给工具」是否足以约束模型不去用 `bash` 写文件（对比 `sandbox = ro`）。
- TUI 展示：改 `status_text` 与 `status_text`(/status) 的判据为「总是渲染（缺值用 `general`）」，同步改 `agent_segment_absent_for_general` / `status_text_shows_agent_only_when_not_general` 两个测试与 `design-final/custom-agents.md` N9。
