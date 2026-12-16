# custom-agents（自定义 Agent）设计计划

> 权威设计：[`docs/arch/custom-agents/design.md`](../arch/custom-agents/design.md)（v2）
> 决策：[ADR-0079](../adr/0079-custom-agents-role-views-and-prefix-tail.md)
> 上下文：[`docs/arch/custom-agents/context.md`](../arch/custom-agents/context.md) · 审核：[`review.md`](../arch/custom-agents/review.md)
> 执行计划：[`docs/exec-plans/2026-12-16-custom-agents.md`](../exec-plans/2026-12-16-custom-agents.md)

## 背景

今天「角色」只有硬编码的 `SubagentMode::{General, Explore}`（`crates/ys-tool/src/subagent.rs:8`），且主 agent 侧**没有任何角色概念**（`Agent` 无 role 字段、`factory.build(&ws)` 即主 agent）。用户要的是：

1. 在工作区放一个目录（`.yushan/agents/<name>/AGENT.md`）就得到一个预定义角色；
2. 既能 `/agent <name>` 切过去当主 agent，也能被 `subagent_async{agent:"…"}` 派发；
3. **一份定义、两个视图** —— 主/子差异由**运行位置**给出，定义里不写。

设计评估过三路候选（A 最小复杂度 / B 可扩展优先未完成 / D 性能优先），采 D 的两条子结论（尾插、清单不进 `ToolSpec`），否决「预建 N 份表 + 缓存」与「角色清单进 schema」。

## 设计

- **定义**：目录 + `AGENT.md`，两层根 `<cwd>/.yushan/agents` → `<home>/.yushan/agents`（项目级胜）。frontmatter：`name`（仅显示）/ `description`（必填）/ `tools`（允许集，逗号串，缺省 = 基础 11 元全给）/ `model` / `effort`；正文有界读 64 KiB。保留名 `general` / `explore` 不可覆盖。`tools` 出现追加段名（`bash_bg` / `subagent_*` / `todo` / `remember`）一律拒绝。
- **两个视图**：
  - 主 agent = 基础 11 元按允许集过滤 **+ 追加段恒在**；提示 = 通用正文 + `<project_context>` + `<role>` + `<available_agents>` + skill 段。
  - 子 agent = 基础 11 元按允许集过滤，**永无追加段**（结构性不可递归）；提示不含 `<available_agents>`（子表无 `subagent_async`）。
- **尾插而非替换 head**：保住 ≈10.6 k token 共享前缀；`SYSTEM.md` 短路只吃通用正文，`<role>` / `<available_agents>` 仍在（D12）。
- **切换**：`Request::SetAgent { name: Option<String> }`（`None` = 回 `general`），回合边界生效；现算一份 `build_role` 并整体换 `agent` + `subagent`（与 `/resume` 同形）。`/new` / `/clear` 保留角色（D15）。
- **跨边界只传名字**：`SubagentMode::Custom(String)`；`spawn` 签名不变。
- **三格优先级**：`Config.user_model`（用户显式）> `role_model` > `Config.model`；effort 同规（`role_effort` + 既有 `Option<EffortLevel>` 的 `effort`）；`effective_reasoning_effort` / `effective_effort_level` / `disable_thinking` 三读者同源（D13 / R9）。
- **启动期入口**：`--agent <name>`（三模式共用，压过 `--resume` meta、不写回）（D14）。
- **追加段常量**：`toolset::APPENDED_TOOL_NAMES`，`assembly` 的 push 序列与 `roles.rs` 校验同源（D16）。
- **有界读 / 诊断**：不阻断启动；只让那一条角色失效。

### 数据流

```
启动: roles::scan([项目, 用户]) → 诊断返回值
      → AgentFactory::new(…, roles)
      → build_role(&ws, --agent 或 meta.agent 或 None)
切换: /agent | 空输入 Tab → Request::SetAgent{name}
      → roles::find → build_role → 换 agent + subagent + role_model/role_effort
派发: subagent_async{agent:"reviewer"} → SubagentMode::Custom → plan_for → ChildTask
恢复: /resume → apply_resumed_workspace（工作区变 或 角色变 才重建；已删角色回退 general，meta 保留）
```

## 涉及文件

- **新增**: `apps/coding-agent/src/roles.rs`
- **修改**: `crates/ys-tool/src/subagent.rs`、`crates/ys-protocol/src/request.rs`、`crates/ys-session/src/meta.rs`、`crates/ys-tui-coding/src/{view,commands,prompter,events,draw}.rs`、`apps/coding-agent/src/{skills,toolset,prompt,config,assembly,subagent,app_loop,view,main,capabilities}.rs`

## 测试策略

### 测试合同（Phase 3 审查依据）

> 逐条从设计 §7 测试矩阵与不变量 M1–M15 派生。`[A]` 可自动化验收。

#### N1: 零漂移（M1）
- **验收方法**: `cargo test -p ys-coding-agent toolset` — `build_tools_filtered(ws, web, None)` 逐字节 == `build_tools(ws, web)`；`build_role(ws, None) == build(ws)`（含 `fixed_prompt_tokens`）；`tail=None` 提示逐字节 == 今天
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N2: 子面提示与工具表不变（M2）
- **验收方法**: `cargo test -p ys-coding-agent prompt subagent` — `explore` 9 元表与 `build_explore_prompt` 逐字节不变；`<available_agents>` 仅在面含 `subagent_async` 且角色表非空时渲染
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N3: 不可能递归（M3 / M5 / D16）
- **验收方法**: `cargo test -p ys-coding-agent roles subagent assembly` — 遍历全部 `RoleDef` 子表不含 6 个追加段名；`APPENDED_TOOL_NAMES` 与 `assembly` 真实 push 序列逐项一致；`build_tools_filtered(..., Some(&["read","ls"]))` == 基础表保序子序列；角色父表 JSON 以自己的子表 JSON 为前缀
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N4: 角色定义解析与诊断
- **验收方法**: `cargo test -p ys-coding-agent roles` — 两层根扫描 + 项目级胜；`tools: [read, grep]` 被拒 + 诊断；`effort: very-high` 跳过；保留名目录拒绝；允许集全空跳过；`find` 未知名 `Err` 正文含可用清单
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N5: 用户设置优先（M8 / M13 / R9）
- **验收方法**: `cargo test -p ys-coding-agent config` — `/effort max` 后切 `effort: low` 角色仍发 `max`；`/model x` 后切 `model: y` 角色再回 `general` 仍为 `x`；`effective_effort_level` / `disable_thinking` 与 `effective_reasoning_effort` 同源
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N6: 切换不动历史（M9）与未知名 fail-closed（M6）
- **验收方法**: `cargo test -p ys-coding-agent app_loop` — `SetAgent` 成功后四处一致（agent / subagent / 状态行 / meta）；未知名 ⇒ 一行提示且四处全不变；`session_messages()` 不变
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N7: 恢复判据（M12）
- **验收方法**: `cargo test -p ys-coding-agent app_loop` — 同工作区、不同角色的 `--resume` 重建（工具表变）；已删角色 ⇒ 提示 + 回退 general + meta 保留原值
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N8: 派发（M3 / M6 / 双真值）
- **验收方法**: `cargo test -p ys-coding-agent subagent` — `agent:"reviewer"` 子表 == 基础表按允许集过滤且无追加段；`agent:"nope"` ⇒ `tool_result(is_error)` 父回合不失败；工具 `model` 与 `def.model` 冲突 ⇒ `Err`
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N9: TUI 命令 / 浮层 / Tab / 状态行（M10 / G7）
- **验收方法**: `cargo test -p ys-tui-coding` — `/agent reviewer` ⇒ `SetAgent{Some}`、`/agent` ⇒ `PickAgent`、`all_commands().len() == 22`；`PickAgent` 回 `PromptOutcome::Request`（非 `Prefill`）；空输入 + 非回合中 Tab 轮转；回合中空输入 Tab 不轮转只排队；既有 9 条补全测试逐字通过；`general` 状态行无角色段
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N10: SYSTEM.md 短路不吃角色（M11）
- **验收方法**: `cargo test -p ys-coding-agent prompt` — 同时存在 `.yushan/SYSTEM.md` 与一个角色时输出仍含 `<role>` / `<available_agents>` 且在自定义正文之后
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N11: `--agent` 与 meta 不污染（M14）· `/new` 不清角色（M15）
- **验收方法**: `cargo test -p ys-coding-agent main app_loop` — `--agent nope` 启动期报错退出；`--agent reviewer --resume <id>` 后 `finalize_turn_meta` 不写回 meta；`/new` 后工具表与 `view.agent.current` 不变
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N12: 降级 hint 收敛（R10）
- **验收方法**: `cargo test -p ys-coding-agent toolset` — 允许集不含搜索/抓取工具时 `build_tools_filtered` 的 hint 不含搜索后端降级
- **优先级**: 必测 `[A]` · **验收人**: review subagent

#### N13: 端到端（`#[ignore]`）
- **验收方法**: `cargo test -p ys-coding-agent --test e2e_skills -- --ignored --nocapture`（需凭证）—— 一个真实角色被派发一轮，`--json` 能看到句柄与 `StopReason`
- **优先级**: 可推迟 `[A]` · **验收人**: review subagent

### 测试框架与命令

- 构建/检查：`./scripts/cargo-build.sh check -p <crate>` 与 `./scripts/cargo-build.sh check -p ys-coding-agent`
- 单元/集成：`./scripts/par-test.sh`（全量唯一入口）；单 crate 过滤：`cargo test -p ys-coding-agent <filter>`
- 变异：每单元至少 1 条（见 exec-plan「变异要求」）；收尾跑 `python3 scripts/mutation.py`（如适用）

## 波及文档

- `docs/design-final/` — 新增 `custom-agents.md`（as-built）
- `docs/arch/custom-agents/{design,review}.md` — 已在 `ae0190a` 定稿，实施后如有实现偏差需回写
- `docs/adr/0079-*.md` — 状态 `proposed` → `accepted`（Phase 4）
- `docs/TODO.md` — 若「角色全链」已落地则无需条目
- `AGENTS.md` — 如需补「角色无 env」一句（`skills` 的同规声明）

## 风险与注意事项

- **R1 尾插与前文锚定冲突**：动手前拿一个只读角色跑 3 次统计无效工具调用（可在 Phase 5 之后实测）。
- **R5 自定义角色作 subagent 无收卷预算**：记录为已知缺口。
- **构建规则**：改 `ys-core`/`ys-tool` 会触发全仓重编；用 `./scripts/cargo-build.sh`。
- **接口冻结**：exec-plan 的「接口冻结」节是 U2–U5 的共同前提，Phase 3 不得改签名。
