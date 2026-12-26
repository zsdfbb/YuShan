# custom-agents — As-built

> 性质：**实际建成记录**。设计与决策：`docs/arch/custom-agents/design.md` + `ADR-0079`
> （accepted）。计划归档于 `docs/design-plans/completed/2026-12-16-custom-agents.md` /
> `docs/exec-plans/completed/2026-12-16-custom-agents.md`。日期：2026-12-16。

## 一句话

用户在工作区 `.yushan/agents/<name>/AGENT.md`（或 `~/.yushan/agents/<name>/AGENT.md`）
放入一份角色定义后，得到一个「角色」：它既能用 `/agent <name>` 切成主 agent，
也能被 `subagent_async{…, agent:"<name>"}` 派发。一份定义，两个视图（主 / 子），
差异由运行位置决定。

## 落点

```text
apps/ys-agent/src/roles.rs           RoleDef / scan / find / available（新建）
apps/ys-agent/src/skills.rs          frontmatter 加 tools/model/effort；解析助手 pub(crate)
apps/ys-agent/src/toolset.rs         APPENDED_TOOL_NAMES、build_tools_with、builtin_tool_names
apps/ys-agent/src/prompt.rs          RoleTail、build_system_prompt_with_tail
apps/ys-agent/src/config.rs          user_model / role_model / role_effort / current_agent / meta_agent、
                                         effective_model()、default_agent_roots()
apps/ys-agent/src/assembly.rs        AgentFactory::roles()、build_role()、append_parent_tools()
apps/ys-agent/src/subagent.rs        plan_for()、resolve_model(model, effort)、child_tools()、
                                         parse_subagent_mode（agent 优先，mode 别名）
apps/ys-agent/src/app_loop.rs        Request::SetAgent 臂、apply_agent_switch()、
                                         apply_resumed_workspace（工作区变或角色变判据）
apps/ys-agent/src/view.rs            agent_view()、build_view(_with_loop) 带 AgentView
apps/ys-agent/src/main.rs            --agent 参数、启动期 roles::scan、finalize_turn_meta 的 agent 三态
apps/ys-agent/src/capabilities.rs    /model /login 写 user_model、/logout 清、/resume 恢复、ResumedSession.agent
crates/ys-tool/src/subagent.rs           SubagentMode::Custom(String)（Clone，非 Copy）
crates/ys-protocol/src/request.rs        Request::SetAgent { name: Option<String> }
crates/ys-session/src/meta.rs            SessionMeta.agent: Option<String>
crates/ys-tui-coding/src/{view,commands,prompter,events,draw,lib}.rs
                                         AgentView、/agent 命令（无参打印清单）、Shift+Tab 轮转、状态行角色段
```

## 与设计的偏差（as-built 记录）

- `Config` 额外有 `current_agent`（当前生效角色）与 `meta_agent`（会话 meta 的应写值）两个
  字段：`--agent` 只改 `current_agent` 不改 `meta_agent` ⇒ 下一回合末 `finalize_turn_meta`
  不写回 meta（D14）；`/resume` 把目标 meta 的角色落入两者。
- `AgentFactory::roles()` 访问器为 U4 的 `app_loop` 切换 / 投影读同一份角色表而加。
- `ys-tui-coding` 的 `lib.rs` 导出 `AgentView`（原设计未列，但 U3/U4 调用需要）。
- `toolset.rs` 的父表指纹锚 `fp_parent` 随 `subagent_async` schema 由 `mode` 改 `agent`
  重算为 `0x7699afda29b6db80`（`fp_tools` 不变：`0xf017256b30c9d6f7`）。

## 不变量 / 测试锚

- **N1 零漂移**：`build_tools_filtered(ws, web, None)` 逐字节 == `build_tools`；
  `build_role(ws, None)` == `build(ws)`；`tail = None` 提示逐字节不变。
- **N2 子面不变**：`explore` 9 元表与 `build_explore_prompt` 不变；`<available_agents>`
  仅在面含 `subagent_async` 且角色表非空时渲染；`<role>` 段的工具清单取**追加后的父表**
  （不再只列基础表）。
- **N3 不可能递归**：角色子表不含 6 个追加段名；`APPENDED_TOOL_NAMES` 与
  `assembly` 真实 push 序列一致；角色父表 JSON 以自己的子表 JSON 为前缀。
- **N3b 只读可派发且仍只读（ADR-0085 修订）**：`plan` 父表含 `subagent_*`；
  派出的子表继承父允许集（`build_role` → `SubagentSetup::with_parent_allow` →
  `make_runner` → `ChildTask` → `child_tools`），故子 agent 同样无 `write` / `edit`，
  `bash` 也在同一份 `ro` `Exec` 里。
- **N5 用户设置优先**：`effective_model()` = `user_model > role_model > model`；
  `effective_reasoning_effort` / `effective_effort_level` / `disable_thinking` 同源。
- **N6 切换不动历史**：`SetAgent` 未知名 ⇒ 一行提示且状态一字不变；
  `Some("general")` / `""` / `None` 归一为回 general。
- **N7 恢复判据（M12）**：同工作区、不同角色的 `/resume` 也重建；已删角色 ⇒
  提示 + 回退 general + meta 保留原值。
- **N8 派发**：`agent:"reviewer"` 子表 == 基础表过滤 ∧ 父允许集交集（父为只读内置时
  不再能拿到写工具）、无追加段；未知角色 ⇒ `Err`；
  工具 `model` 与 `def.model` 冲突 ⇒ `Err`；`model`（工具参数或角色 `model:`）可写 `provider/model` 限定名，
  或在已登录 provider 目录里唯一反查（歧义 ⇒ `Err`，未登录 ⇒ `Err`）—— 端点/方言/窗口都按归属 provider。
- **N9 TUI**：`/agent` 命令（无参打印 `name + description + [current]` 清单，切角色靠 `/agent <name>`）、
  `Shift+Tab` 轮转（不再要求输入框为空；Tab 只管补全）、状态行与 `/status` 的角色名**恒显示**
  （`current: None` 时填 `general`；ADR-0085 改；状态行只给名、不带 `agent ` 前缀）。
  回合中按 Shift+Tab **照样投出 `Request::SetAgent`**（同 `/clear`：`request_rx` 在回合边界被读），
  当场补一行「已请求切换到 agent <名>，将在本回合结束后生效…」；连按按未确认步数累加（`Outbound::View` 到达才归零），不原地打转。
  追问链（`follow_up_chain`）每轮边界消费 `request_rx`：`SetAgent` 当场切角色，其余 `Request` 原序入队给 `next_wake`，不丢。
  工具表的 PATH / 沙箱 / OCR 探测按 `(workspace, 沙箱策略, 凭据清单)` 缓存，切角色只重建工具表、不重跑探测。
  `/plan [<任务>]` 一个词切到内置只读主 agent，带任务就当场派活（ADR-0090）——
  切换与派活是**同一条** `Request::Plan { task }`，切失败则不派活；TUI 有任务时只回显用户行、
  **不置 `is_turning`**（切失败不得把界面卡在 Working）。
- **N10 `SYSTEM.md` 短路不吃尾段（D12）**：短路时 `<role>` / `<available_agents>` 仍在。
- **N11/M14/M15**：`--agent` 不写回 meta；`/new` 保留当前角色。
- **N12 降级 hint 收敛（R10）**：hint 按过滤后工具名派生。

## 验证

- `./scripts/par-test.sh` 全部通过（46 个测试二进制）。
- 变异验证（改坏 → 红 → 改回 → 绿）：M12 恢复判据、M13 `effective_model` 优先级、
  M15 `/new` 清角色，另 U1/U2 各有 3–4 条（见归档 exec-plan）。
