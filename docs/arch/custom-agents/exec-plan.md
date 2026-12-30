# 执行计划 — custom-agents（自定义 Agent）

- 权威设计：[`docs/arch/custom-agents/design.md`](../arch/custom-agents/design.md)（v2，G1–G11 已闭环）
- 设计计划：[`docs/design-plans/2026-12-16-custom-agents.md`](../design-plans/2026-12-16-custom-agents.md)
- 决策：[ADR-0079](../adr/0079-custom-agents-role-views-and-prefix-tail.md)
- 编排方案：`full`
- 构建/测试入口：`./scripts/cargo-build.sh` / `./scripts/par-test.sh`（**不用**裸 `cargo`）

> **本文件是调度图。** 单元 = 一个可独立验证的不变量 / 契约，不是「一个目录」。

## 上下文引用

- 设计：[`../arch/custom-agents/design.md`](../arch/custom-agents/design.md)（§1 产物、§2 落点、§3 数据流、§4 不变量 M1–M15、§7 测试矩阵、§8 决策 D1–D16）
- 前置已落（`ae0190a`）：`docs/arch/custom-agents/{context,design,review}.md`、`docs/adr/0079-*.md`

## 接口冻结（soft 依赖的前提）

> Phase 3 期间**不再变更** —— 下游可据此开工。

1. `crates/ys-tool/src/subagent.rs`
   ```rust
   #[derive(Debug, Clone, PartialEq, Eq, Default)]   // 去掉 Copy
   pub enum SubagentMode { General, Explore, Custom(String) }
   impl SubagentMode { pub fn custom(name: &str) -> Self }
   ```
   `SubagentRunner::spawn` 签名**不变**（仍收 `SubagentMode`）。
2. `crates/ys-protocol/src/request.rs`（末位变体）：
   ```rust
   /// 切主 agent；`None` = 回到 general。
   SetAgent { name: Option<String> },
   ```
3. `crates/ys-session/src/meta.rs`：`SessionMeta` 末尾
   ```rust
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub agent: Option<String>,
   ```
4. `apps/coding-agent/src/roles.rs`（新建）公开面：
   ```rust
   #[derive(Debug, Clone, PartialEq, Eq)]
   pub struct RoleDef {
       pub name: String,               // 目录名 = 角色名
       pub label: String,              // frontmatter name（仅显示）
       pub description: String,
       pub tools: Option<Vec<String>>, // 允许集；None = 基础 11 元全给
       pub model: Option<String>,
       pub effort: Option<String>,     // 原始串（解析在 build 期）
       pub prompt: String,             // 正文（有界读）
       pub path: PathBuf,              // AGENT.md 路径
       pub scope: crate::skills::Scope,
   }
   pub fn scan(roots: &[PathBuf]) -> (Vec<RoleDef>, Vec<String>);
   pub fn find<'a>(defs: &'a [RoleDef], name: &str) -> Result<&'a RoleDef, String>;
   pub fn available(defs: &[RoleDef]) -> Vec<String>; // ["general", <按名升序自定义名>]
   ```
   `find("general")` / `find("")` ⇒ `Err`（调用方按「回 general」处理）；未知名 `Err` 正文自含可用清单。
5. `apps/coding-agent/src/toolset.rs`
   ```rust
   pub const APPENDED_TOOL_NAMES: &[&str] =
       &["bash_bg", "subagent_async", "subagent_list", "subagent_send", "todo", "remember"];
   pub fn build_tools_filtered(workspace: &Path, web: WebConfig, allow: Option<&[String]>)
       -> (Vec<Box<dyn Tool>>, Option<String>);
   ```
   `build_tools(ws, web)` 委托 `build_tools_filtered(ws, web, None)`。
6. `apps/coding-agent/src/prompt.rs`
   ```rust
   pub struct RoleTail<'a> {
       pub name: &'a str,
       pub source: &'a Path,
       pub tools: &'a [String],
       pub body: &'a str,
       pub agents: Option<&'a [(String, String)]>, // Some ⇒ 渲染 <available_agents>
   }
   pub fn build_system_prompt_with_tail(cwd: &Path, tools: &[ToolSpec], catalogue: &Catalogue,
       tail: Option<&RoleTail<'_>>, channel: Option<&str>) -> String;
   ```
7. `apps/coding-agent/src/config.rs`
   ```rust
   pub user_model: Option<String>,   // /model /login 写、/logout 清、resume 恢复
   pub role_model: Option<String>,
   pub role_effort: Option<EffortLevel>,
   pub fn effective_model(&self) -> String;                    // user_model > role_model > model
   pub fn effective_reasoning_effort(&self) -> Option<String>; // effort > role_effort > 配置
   pub fn effective_effort_level(&self) -> Option<EffortLevel>;
   pub fn build_model_for(&self, name: &str, effort: Option<&str>) -> Option<Box<dyn Model>>;
   ```
8. `apps/coding-agent/src/assembly.rs`
   ```rust
   pub fn new(..., roles: Arc<Vec<crate::roles::RoleDef>>) -> Self;   // 第 8 参数
   pub fn build_role(&self, workspace: &Path, role: Option<&crate::roles::RoleDef>)
       -> Result<BuiltAgent, BuildError>;
   pub fn build(&self, workspace: &Path) -> Result<BuiltAgent, BuildError>; // == build_role(ws, None)
   ```
9. `crates/ys-tui-coding/src/view.rs`
   ```rust
   #[derive(Clone, Debug, PartialEq, Eq, Default)]
   pub struct AgentView { pub current: Option<String>, pub order: Vec<String> }
   // CodingView 加 `pub agent: AgentView`
   ```
10. `apps/coding-agent/src/main.rs`
    ```rust
    pub(crate) async fn finalize_turn_meta(..., agent: Option<Option<&str>>, ...) -> Result<(), SessionError>;
    //   Some(Some(n)) 写入 / Some(None) 清除 / None 不动（照 effort 三态）
    ```

## 文件集冲突处置

`apps/coding-agent/src/main.rs` 被 **U2**（仅加一行 `mod roles;`）与 **U5**（其余全部）先后改。
**串行**：U5 `deps = U4(hard)`，而 U4 → U3 → U2 全 hard ⇒ U2 早已落地，二者不并行。
U2 不得改 `main.rs` 的任何其它行（白名单见 U2 详情）。

其余单元的文件集**互不相交**（`check-dag.sh` 机械校验）。

## 基线

- **基线 ref**: `<Phase 3.0 由 scripts/baseline.sh 填写>`
- **快照**: `<baseline.sh 输出>`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | 核心加法式类型 + TUI crate 全套：`SubagentMode::Custom`、`Request::SetAgent`、`SessionMeta.agent` 旧数据可反序列化；`/agent` 命令、`PickAgent` 浮层、`AgentView` 投影、空输入 Tab 轮转、状态行角色段、`general` 时不出现角色段 | `crates/ys-tool/src/subagent.rs`, `crates/ys-protocol/src/request.rs`, `crates/ys-session/src/meta.rs`, `crates/ys-tui-coding/src/view.rs`, `crates/ys-tui-coding/src/commands.rs`, `crates/ys-tui-coding/src/prompter.rs`, `crates/ys-tui-coding/src/events.rs`, `crates/ys-tui-coding/src/draw.rs` | — | L | deep |
| U2 | `roles.rs` 扫描/解析/唯一 `find`（fail-closed、保留名拒绝、`[a,b]` 拒）；`APPENDED_TOOL_NAMES` 生产常量 + `build_tools_filtered` 保序子序列 + hint 收敛；`build_system_prompt_with_tail` 尾插且 `SYSTEM.md` 短路时尾段仍在、零漂移 | `apps/coding-agent/src/roles.rs`, `apps/coding-agent/src/skills.rs`, `apps/coding-agent/src/toolset.rs`, `apps/coding-agent/src/prompt.rs`, `apps/coding-agent/src/main.rs`(仅一行) | U1(soft) | L | deep |
| U3 | 三格优先级同源（`user_model` > `role_model` > `model`；effort 三读者同源）；`build_role(ws, None)` == `build(ws)` 逐字节；自定义角色父表以自己的子表为前缀、子表永无追加段；未知角色派发 `Err` 且父回合不失败 | `apps/coding-agent/src/config.rs`, `apps/coding-agent/src/assembly.rs`, `apps/coding-agent/src/subagent.rs` | U2(hard) | L | deep |
| U4 | `SetAgent` 回合边界生效、未知名四处全不变、历史不动；同工作区不同角色的 `--resume` 也重建；已删角色回退 general 且 meta 保留原值；`build_view` 带角色投影 | `apps/coding-agent/src/app_loop.rs`, `apps/coding-agent/src/view.rs` | U3(hard) | L | deep |
| U5 | `--agent` 三模式 fail-closed 且不写回 meta；`/model` 写 `user_model`、`/logout` 清、`/resume` 恢复；`finalize_turn_meta` 的 agent 三态；`/new` 不清角色 | `apps/coding-agent/src/main.rs`(其余), `apps/coding-agent/src/capabilities.rs` | U4(hard) | M | deep |

## 拓扑序与并发安排

```
U1 ─→ U2 ─→ U3 ─→ U4 ─→ U5
```

单链：该需求的类型改动是**串行**的（`SubagentMode::Custom` → `plan_for` → `build_role` → `SetAgent` → `--agent`）。
U1 独立可并行于任何候选（`crates/` 侧自成闭环），但 U2–U5 都依赖前者的类型。

> **U3–U5 之间工作区会短暂不编译**（签名变更的必然结果，接口冻结已定稿签名）：
> U4 写 `finalize_turn_meta(…, Some(role))` 调用，U5 落定义；第一个全绿点在 **U5 之后**。

## 单元详情

### U1 — 核心类型 + TUI crate 全套 [deep]

- **不变量**：三个核心 crate 的加法式类型就位，旧 JSONL / 旧 `Request` JSON 可反序列化；`general` 时状态行不出现角色段；空输入 + 非回合中按 Tab 轮转（回合中不轮转、只排队）；既有 9 条补全测试逐字通过。
- **涉及文件**：
  - `crates/ys-tool/src/subagent.rs`：`SubagentMode::Custom(String)`（去 `Copy`，留 `Clone/Default`）；`custom(name)`；既有 6 形参测试改为 `Clone`/`&`。
  - `crates/ys-protocol/src/request.rs`：末位 `SetAgent { name: Option<String> }`。
  - `crates/ys-session/src/meta.rs`：`SessionMeta.agent` + 向后兼容测试。
  - `crates/ys-tui-coding/src/view.rs`：`AgentView`；`CodingView.agent`；`Default` / `for_test` / 字面量补字段。
  - `crates/ys-tui-coding/src/commands.rs`：`COMMANDS` 21→22（`/agent`，`arg_hint: Some("[name]")`）；`all_commands_len_is_21` → `is_22`；`PromptKind::PickAgent`；`parse_with_skills` 的 `"agent"` 臂（有参 ⇒ `Request::SetAgent{Some}`、无参 ⇒ `Prompt(PickAgent)`）；`status_text(view)` 在 model 前显示 `agent <name>`，`current == None` 时不出现。
  - `crates/ys-tui-coding/src/prompter.rs`：`resolve_prompt` 的 `PickAgent` 臂 ⇒ `PromptOutcome::Request(Request::SetAgent{ Some })`（**不是** `Prefill`）；候选来自 `view.agent.order`；空候选 ⇒ `Err(PromptError::Cancelled)`。
  - `crates/ys-tui-coding/src/events.rs`：`KeyCode::Tab` 前置判据（`input.text.is_empty() && !is_turning` ⇒ 轮转发 `SetAgent`；`is_turning` ⇒ 一行「已排队」不轮转）；其余原补全路径逐字不变。
  - `crates/ys-tui-coding/src/draw.rs`：`status_text(app, width)` 在 `[goal]` 后、`model` 前插角色段（`general` 不出现）。
- **不做**：不碰 `apps/` 下任何文件；不改 `ys-tui-coding` 的列宽/配色。
- **测试场景**：`/agent reviewer` ⇒ `SetAgent{Some}`；`/agent` ⇒ `PickAgent`；`PromptOutcome` 是 `Request`；空输入 Tab 轮转、回合中 Tab 排队、只有一个角色不发请求；`general` 状态行无角色段；`SessionMeta` 无 `agent` 键可反序列化；`Request::SetAgent{None}` 往返。
- **验证命令**：
  - `./scripts/cargo-build.sh check -p ys-tool -p ys-protocol -p ys-session -p ys-tui-coding`
  - `cargo test -p ys-tool -p ys-protocol -p ys-session`
  - `cargo test -p ys-tui-coding`
- **变异要求**：
  - `PickAgent` 改成 `PromptOutcome::Prefill` ⇒ prompter 新用例红。
  - `status_text` 把 `general` 也渲染 ⇒ 「不出现」断言红。
  - `Tab` 去掉 `input.text.is_empty()` 判据 ⇒ 既有 9 条补全测试红。

### U2 — roles.rs + 工具表过滤 + 提示尾插 [deep]

- **不变量**：`roles::find` 唯一取名字口且 fail-closed；`build_tools_filtered(ws, web, None)` 逐字节 == `build_tools(ws, web)`；允许集是 `EXPECTED_ORDER_FOR_TESTS` 的保序子序列；`tail = None` 提示逐字节不变；`SYSTEM.md` 短路时 `<role>` / `<available_agents>` 仍在。
- **涉及文件**：
  - `apps/coding-agent/src/roles.rs`（新建，~220 行）：`RoleDef` / `scan` / `find` / `available`；frontmatter 复用 `skills.rs`（加 `tools` / `model` / `effort` 三 key + 5 处 `pub(crate)`：`Frontmatter` / `parse_frontmatter` / `read_head` / `read_prefix` / `non_empty`）；保留名 `general` / `explore` 拒绝 + 诊断；`tools: [a, b]` ⇒ 诊断 + 跳过；追加段名（读 `APPENDED_TOOL_NAMES`）拒绝 + 诊断；`effort` 非法 ⇒ 跳过；允许集过滤后全空 ⇒ 跳过；正文 `load_body(..., BODY_CAP_BYTES)`；两层根、项目级同名胜（照 `skills::scan` 的 `shadow_diagnostics`）。
  - `apps/coding-agent/src/skills.rs`：见上（只在 frontmatter 层加，不改 skill 的既有诊断契约）。
  - `apps/coding-agent/src/toolset.rs`：`APPENDED_TOOL_NAMES`；`build_tools_filtered`；**hint 按过滤后剩下的工具名派生**（无 `grep`/`find` 不报搜索降级、无 `websearch`/`webfetch` 不报 web 降级）。
  - `apps/coding-agent/src/prompt.rs`：`RoleTail` + `build_system_prompt_with_tail`；尾段拼在 `build_base_prompt` **之外**（`SYSTEM.md` 短路时仍在）；段序 `cwd → head → <project_context> → <role> → <available_agents> → <available_skills>`；`<available_agents>` 仅当面含 `subagent_async` 且 `tail.agents` 非空时渲染。
  - `apps/coding-agent/src/main.rs`：**只加一行** `mod roles;`。
- **文件白名单**：`main.rs` 仅允许这一行。
- **验证命令**：
  - `./scripts/cargo-build.sh check -p ys-coding-agent`
  - `cargo test -p ys-coding-agent roles toolset prompt`
- **变异要求**：
  - `build_tools_filtered(…, None)` 改成排序 ⇒ 保序断言红。
  - 尾段拼在 `build_base_prompt` 短路 return 之前 ⇒ `SYSTEM.md` 短路用例红。
  - `find` 的 `Err` 分支返回第一个角色 ⇒ `Err` 正文断言红。
  - hint 不按过滤派生 ⇒ 无搜索工具角色的 hint 断言红。

### U3 — 角色装配 + 派发 + 模型/effort 分格 [deep]

- **不变量**：`effective_model = user_model > role_model > model`；`effective_reasoning_effort` / `effective_effort_level` / `disable_thinking` 三读者同源；`build_role(ws, None)` == `build(ws)`；角色父表以自己的子表为前缀；子表永无追加段；未知角色派发 `Err` 且父回合不失败。
- **涉及文件**：
  - `apps/coding-agent/src/config.rs`：`user_model` / `role_model` / `role_effort`；`effective_model()`；三读者改读三格；`accepts_reasoning_effort` / `context_window*` / `effective_context_window*` 改读 `effective_model()`；`build_model_for(name, effort)` + `ModelFactoryFor` 别名 + `set_model_factory_for`。
  - `apps/coding-agent/src/assembly.rs`：`AgentFactory::new` 第 8 参数 `roles: Arc<Vec<RoleDef>>`；`build_role(ws, Option<&RoleDef>)`（**只重算父表 + 父提示 + 父 `fixed_prompt_tokens`**，`load_project_context` 只调一次）；`build` 委托 `build_role(ws, None)`；`APPENDED_TOOL_NAMES` 与真实 push 序列同源；`factory()` / `factory_with_memory()` 传 `Arc::new(Vec::new())`；新增「父表 JSON 以角色子表 JSON 为前缀」断言。
  - `apps/coding-agent/src/subagent.rs`：`SubagentSetup` 持 `roles`；`plan_for(&mode) -> Option<&RoleDef>`；`child_tools(&mode, …)` 支持 `Custom`（`build_tools_filtered`）；`ChildTask.mode` 改 `Clone` 使用；`resolve_model` 键含 `(model, effort)`；`parse_subagent_mode` 认 `agent`（`mode` 为兼容别名）⇒ `SubagentMode::Custom`；`child_limits_for` 对 `Custom` 不加预算；`subagent_async` schema 用 `agent` 字段（**静态**描述，不含角色清单）；父表追加段与 `APPENDED_TOOL_NAMES` 同源。
- **验证命令**：
  - `./scripts/cargo-build.sh check -p ys-coding-agent`
  - `cargo test -p ys-coding-agent config assembly subagent`
- **变异要求**：
  - `effective_model` 先读 `role_model` ⇒ M13 用例红。
  - `disable_thinking` 不读 `role_effort` ⇒ R9 用例红。
  - `build_role(ws, None)` 多渲染 `<role>` ⇒ M1 逐字节断言红。
  - `child_tools` 对 `Custom` 放行追加段 ⇒ M3 断言红。

### U4 — `SetAgent` 主切换 + 恢复判据 + 角色投影 [deep]

- **ET0**：`SetAgent { name: Some("general") }` 必须归一为**回 general**（与 `None` 同义）—— `roles::find("general")` 是 `Err`（接口冻结 4），不归一就会走进「未知角色 general」。
- **不变量**：`SetAgent` 回合边界生效且**未知名四处全不变**；历史一字不动；同工作区、不同角色的 `--resume` 也重建；已删角色 ⇒ 提示 + 回退 general，meta 保留原值。
- **涉及文件**：
  - `apps/coding-agent/src/app_loop.rs`：`match req` 加 `Request::SetAgent { name }` 臂 + `apply_agent_switch`（与 `apply_resumed_workspace` 同形同邻）；`apply_resumed_workspace` 判据扩成「工作区变 **或** 角色变」（不是单一 `same_dir` 早退）；已删角色回退 general + meta 保留原值；`finalize_turn_meta` 调用点加 `Some(role_opt)`（按接口冻结签名写，U5 落定义）；`build_view_with_loop` 传角色投影；`/new` / `/clear` 不动角色（断言锚）。
  - `apps/coding-agent/src/view.rs`：`build_view` / `build_view_with_loop` 加 `agent: AgentView` 投影（`current` + `order`，`order` 按名升序含 `general`? —— 见下）；测试构造点补字段。
- **投影口径**：`order` = 全部可切换角色名（`general` + 自定义角色，按名升序），`current = None` 表示 `general`（§2 与 §1.3 的 `name: None` 同源）。
- **验证命令**：
  - `./scripts/cargo-build.sh check -p ys-coding-agent`
  - `cargo test -p ys-coding-agent app_loop view`
- **变异要求**：
  - 切换时顺手 `append_message` ⇒ M9 断言红。
  - `apply_resumed_workspace` 早退判据写回单一 `same_dir` ⇒ M12 红。
  - 未知名时顺手改 meta ⇒ M6 断言红。

### U5 — 启动期 `--agent` + 无头路径 + 窗口/effort 全链路 [deep]

- **不变量**：`--agent <name>` 三模式共用、未知角色报错退出、压过 `--resume` meta 且**不写回**；`finalize_turn_meta` 的 agent 三态；`/model` 写 `user_model`、`/logout` 清、`/resume` 恢复；`/new` 不清角色。
- **涉及文件**：
  - `apps/coding-agent/src/main.rs`：`Args::parse` 加 `--agent <name>`（`Resume` 邻）；启动期 `roles::scan(agent_roots)` 一次 + `--agent` fail-closed；`AgentFactory::new(…, roles)`；`build()` → `build_role(ws, role_from_flag_or_meta)`；`finalize_turn_meta` 定义加 `agent: Option<Option<&str>>`（+ 7 处测试调用点同步）；`set_model_factory_for` 闭包改 `(cfg, name, effort)`；`resolve_limits` 走 `effective_model()`；启动期 `agent_roots`。
  - `apps/coding-agent/src/capabilities.rs`：`set_model` 写 `user_model`；`/login` 写 `user_model`；`/logout` 清 `user_model`；`resume_session` 从 `meta.model` 恢复 `user_model`＋`ResumedSession.agent`。
- **不做**：不改 `app_loop.rs` / `view.rs`（U4 已改）。
- **验证命令**：
  - `./scripts/cargo-build.sh check -p ys-coding-agent`
  - `cargo test -p ys-coding-agent main capabilities`
- **变异要求**：
  - `--agent` 值写进 meta ⇒ M14 断言红。
  - `/model` 不写 `user_model` ⇒ M13 断言红。
  - `/new` 分支强制回 general ⇒ M15 断言红。

## 遗留（U2 review 的 P1，不阻断）

- [x] `roles.rs` 补「目录名含空白/控制字符 ⇒ 诊断 + 跳过」与 `find` 边界（空白裁剪）直接用例
- [x] `build_tools_filtered_none_is_byte_equal_to_build_tools`：断言 hint 两侧相等**且至少一侧非 None**（或加空 PATH 变体），否则宿主有 rg/fd 时断言退化恒真
- [ ] U4 调用点确认：`find` 对 `general`/空串的 `Err` 正文不原样展示给用户（归一为回 general 分支，不输出「不是自定义角色」）

## 验证清单

- [ ] 每个单元的不变量都有对应用例，且用例能因该不变量被破坏而变红
- [ ] `./scripts/par-test.sh` 通过
- [ ] `bash scripts/check-dag.sh docs/exec-plans/2026-12-16-custom-agents.md` — PASS
