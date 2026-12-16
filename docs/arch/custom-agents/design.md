# 自定义 Agent（预定义角色，可作主 agent / 可作 subagent）— 架构设计

> 输入：[`context.md`](./context.md)（现状、约束、6 条已澄清答复、3 项附加裁定）。
> 三路候选：A 最小复杂度、B 可扩展优先（**预算耗尽未完成**，300 s 到点）、D 性能/前缀缓存优先。
> 下文 §8 记录采纳与否决；正文只写**选中的形态**。
> 审阅：[`review.md`](./review.md)（G1–G11 已全部折进本版：G1 短路裁定、G2 早退判据、G3 真值载体、G4 追加段常量、G5 `--agent`、G6 meta 写点）。
> ⚠️ 文中行号锚点基于 `9106f01`，当前 HEAD 已偏移 20+ commit：**以符号名为准**，行号只作线索。

---

## 1. 做成什么样子

一句话：**用户在工作区里放一个目录，就得到一个既能 `/agent` 切过去当主 agent、又能被 `subagent_async{agent:"…"}` 派发出去干活的角色；两份视图共用同一份定义，能力完全由定义里那张工具表决定。**

**做完之后新增四件东西**：① 一个定义目录约定（`.yushan/agents/<name>/AGENT.md`）；② 一个模块 `roles.rs`（扫描 + 解析 + 唯一的取名字口）；③ 系统提示里的两个尾插段（`<role>` 与 `<available_agents>`）；④ 三条入口（`/agent`、空输入 Tab、`subagent_async` 的 `agent` 字段）。

### 1.1 产物一：磁盘上的角色定义

`~/.yushan/agents/reviewer/AGENT.md`（项目级同名目录放 `<cwd>/.yushan/agents/reviewer/AGENT.md`，项目级胜）：

```markdown
---
name: Code Reviewer
description: Code review specialist for quality and security analysis
tools: read, grep, find, ls, bash
model: glm-5
effort: high
---

You are a senior code reviewer. Analyze code for quality, security, and maintainability.

Bash is for read-only commands only: `git diff`, `git log`, `git show`.
Do NOT modify files or run builds.

Strategy:
1. Run `git diff` to see recent changes (if applicable)
2. Read the modified files
3. Check for bugs, security issues, code smells

Output format:

## Files Reviewed
- `path/to/file.rs` (lines X-Y)

## Critical (must fix)
- `file.rs:42` — issue description

## Warnings (should fix)
- `file.rs:100` — issue description

## Summary
Overall assessment in 2-3 sentences. Be specific with file paths and line numbers.
```

格式约束（每一条都有对应诊断，见 §1.3）：

| 规则 | 行为 |
|---|---|
| **目录名 = 角色名** | `/agent reviewer`、`agent:"reviewer"`、Tab 轮转都用它。frontmatter 的 `name` **仅显示**（照 `skills.rs:47-51` 的 `command` / `label` 分工） |
| 必填 `description` | 缺失或空 ⇒ 整条不加载（不产诊断，与 skill 同规） |
| `tools` **只接受逗号分隔字符串** | `tools: read, grep, ls`。**`tools: [read, grep]` 不支持** —— 现有 frontmatter 解析器把裸 `[` 判为 YAML 流集合并丢弃（`skills.rs:583-587` 的 `Scalar::Flow` + `:443-447` 的丢弃分支），改它会影响 skill 的既有诊断契约 |
| `tools` 缺省 | 基础 11 元全给（= 今天 `General` 子表） |
| `tools` 里出现追加段名字 | `bash_bg` / `subagent_async` / `subagent_list` / `subagent_send` / `todo` / `remember` **一律拒绝 + 诊断** —— 这是「不可能递归」的结构保证；清单读生产常量 `toolset::APPENDED_TOOL_NAMES`（D16，今天只在 `assembly.rs` 的 push 序列与测试字面量里） |
| `model` 缺省 | 继承当前模型（派发侧还可用工具参数临时覆盖） |
| `effort` 缺省 | 继承会话 `/effort`，再回落配置 |
| 保留名 `general` / `explore` | 定义目录存在即**拒绝 + 诊断**：这两个语义由代码保证（`child_tools` 的过滤、`build_explore_prompt` 的逐字契约、`child_limits_for` 的 16 轮/300 s），不允许被配置关掉 |
| 正文 | frontmatter 之后，**有界读**（`BODY_CAP_BYTES = 64 KiB`，复用 `skills.rs:323` 的 `load_body`） |
| 正文里提到某个工具但 `tools` 里没有 | 诊断（不阻断）—— 最常见的坏定义是「说了要改文件，却把 `edit` 排除了」 |

### 1.2 产物二：注入到上下文的两个段

主 agent（`reviewer`）的系统提示**尾部**（前 10.6k token 与 `general` 逐字节相同，见 §6）：

```
<role name="reviewer" source="/Users/zs/.yushan/agents/reviewer/AGENT.md">
This session runs as the `reviewer` agent. The instructions below take precedence over the
generic guidance above; where they conflict, follow this block.
Tools available to this role: read, grep, find, ls, bash. Calls outside this set are rejected
by the runtime, not by you — do not attempt them.

You are a senior code reviewer. Analyze code for quality, security, and maintainability.
...（正文原样）
</role>
```

`subagent_async` 可派发的角色清单（同一个系统提示里，紧接 `<role>` 之后、`<available_skills>` 之前）：

```
<available_agents>
The following agents are defined and can be dispatched via the `agent` field of the
`subagent_async` tool. Each entry is `- <name>: <description>`.
- reviewer: Code review specialist for quality and security analysis
- scout: Fast codebase recon that returns compressed context for handoff
</available_agents>
```

量级（全部**实测**，来源 `docs/arch/task-latency-optimization/design.md:39-42`）：固定前缀 ≈ 11.9 k token，其中工具表 2.55 k、`AGENTS.md` 6.78 k、skill 目录 1.3 k、基础提示 1.2 k。两个新段：`<role>` ≈ 10 token（壳）+ 正文（1 KB 正文 ≈ 250 token，**估算**）；`<available_agents>` ≈ 40 B/角色 ≈ 10 token/角色（**估算**）。

**门控**：`<role>` 只在主 agent 视图渲染；`<available_agents>` 只在**面里有 `subagent_async`** 时渲染 ⇒ **所有子 agent 的提示字节不变**（子 agent 不能派发，看到清单就是谎报，与 `prompt.rs:131-136` 的能力声明同源判据）。`general` 且无自定义角色时两段都不渲染 ⇒ 输出与今天逐字节相同。**有自定义角色而当前是 `general`** 时 `<available_agents>` 照常渲染（否则模型不知道能派发）。

**自定义 prompt（`.yushan/SYSTEM.md`）短路时尾段仍在（D12）**：`build_base_prompt` 命中 SYSTEM.md 时只短路**通用正文（head）与 skill 段**，`<role>` / `<available_agents>` 照常追加在它之后 —— 它们是角色契约而非通用正文；缺了它模型拿到「5 元工具表 + 一段无关命令」互相矛盾。`<role>` 段内已有的「takes precedence over the generic guidance above」声明在两种路径下都成立。

### 1.3 产物三：三个入口的请求与回显

**`/agent reviewer`**（命令）与**空输入 Tab**（轮转）走同一条路径：

```json
{ "SetAgent": { "name": "reviewer" } }
```

`name: None` = 回到 `general`（轮转回到 `general` 时发 `None`；无参 `/agent` 只开浮层、**不发请求**；浮层选中 = `PromptOutcome::Request(Request::SetAgent{ name: Some(..) })`，**不是** `Prefill` —— 选完立即切，不要求再碰一次回车）。

**成功回显**：

```
agent: reviewer (model: glm-5, effort: high; tools: read, grep, find, ls, bash)
```

**失败回显**（每一类都**状态一字不改**，不静默降级）：

| 情形 | 回显 |
|---|---|
| 未知角色 | `未知角色 `nope`；可用：general, reviewer, scout` |
| 忙碌期（回回合中）敲 `/agent` | `已请求切换，将在本回合结束后生效…`（排队，不当场改） |
| 忙碌期按空输入 Tab | 同上；**不轮转视图**（否则 UI 说切了、app 还在旧角色上跑 = 双真值） |
| `tools` 写成数组 | 启动期：`agent reviewer: `tools` 只接受逗号分隔字符串（如 `tools: read, grep`），`[a, b]` 形式不支持 —— 已跳过该角色` |
| `effort` 非法 | 启动期：`agent reviewer: `effort` 只能是 off/minimal/low/medium/high/xhigh/max，收到 "very-high" —— 已跳过该角色` |
| 允许集里的工具全不存在 | 启动期：`agent reviewer: 过滤后工具表为空（允许集 read, wite 都不存在）—— 已跳过该角色`（`wite` 拼错会被单独点名） |
| 用了保留名 | 启动期：`agent general: `general` / `explore` 是保留名，不能被覆盖 —— 已跳过 <path>` |
| 派发时未知角色 | `tool_result(is_error)`：`未知角色 `nope`；可用：reviewer, scout`（父回合不失败，照既有纪律） |
| 恢复会话时角色已被删 | `记录的角色 `reviewer` 已不存在（可用：general, scout），已回退 general` |
| `--agent nope` 启动期 | `未知角色 `nope`；可用：…` 并**退出**（显式参数非法 ⇒ fail-closed，不静默回退） |
| 空输入 Tab 且无下一个可轮转角色 | 只一个角色时不发请求、不出回显（否则破 M1 的「输出逐字节相同」） |

**派发**：

```json
{ "description": "review the diff", "prompt": "……", "agent": "reviewer" }
```

成功回显（模型侧原文）：`Started sub-agent in the background.\nhandle: sa7.1\n…`；结果由 `Boundary::Deferred` 自动送达。

### 1.4 用户看到的一次会话

1. 用户把 `reviewer/AGENT.md` 放进 `.yushan/agents/`，重启 TUI。启动提示里多一行：`agent reviewer: tools 里 `wite` 不存在，已忽略`.
2. 用户问「看看这个仓的架构」→ `general` 照旧工作（前缀与今天逐字节相同，缓存命中率不变）。
3. 用户敲 `/agent reviewer` → 立刻看到 `agent: reviewer (model: glm-5, effort: high; tools: read, grep, find, ls, bash)`，状态行在 model 之前多出一段 `reviewer`。**下一个回合**起，模型看到的是 reviewer 的提示，工具表里没有 `write` / `edit`。
4. 用户按下 Tab（输入框为空）→ 角色轮转到下一个（按名升序），同样一行回显。**再按一次**继续往下，到末尾回到 `general`。
5. 用户 `/resume` 一个昨天用 reviewer 跑过的会话 → 角色自动恢复成 reviewer；若那个定义已删，则一行提示并回退 `general`（不阻断恢复）。
6. 模型自己派发：`subagent_async{description:"review the diff", prompt:"…", agent:"reviewer"}` → 子 agent 用 reviewer 的提示与工具表跑，父上下文只拿到摘要 + 产物路径 + `StopReason`。
7. **纠错路径**：`/agent general` 立刻回默认；定义改错时启动期诊断点名文件与字段，且**只有那一条角色失效**（其余照常）。
8. **兜底路径（真值在哪）**：`/status` 显示 `agent general` 与当前 tools 数；`/agent` 无参浮层列出全部可用角色；`~/.yushan/agents/` 与 `<cwd>/.yushan/agents/` 是唯二来源（`general` / `explore` 不出现在文件系统里，它们是代码里的保留名）。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 定义 = 目录 + `AGENT.md`，两层根、项目级胜 | 与 `SKILL.md` 同构，复用 `parse_frontmatter` / `Scope` / `load_body`；不造第二份解析器 |
| **D2** | 跨边界标识 = `SubagentMode::Custom(String)` | `ys-tool` 不得依赖 `ys-model` ⇒ 核心层只能收名字；`spawn` 签名一字不改 |
| **D3** | 工具表 = 基础 11 元的**保序子序列**，现算不驻留 | `Vec<Box<dyn Tool>>` 不可 `Clone` 而 `Agent` 要所有权；派发期本来每次重建（`subagent.rs:1189`）⇒ 零新增成本 |
| **D4** | 角色正文**尾插**，head 首句不动 | 切换时保住 ≈10.6 k token 共享前缀；替换首句会让整个 system 失效 |
| **D5** | 角色清单进 `<available_agents>` 段，**绝不进 `ToolSpec`** | 进 schema 会让每加一个角色都平移 `fp_parent` 锚；进尾段只在角色集合变化时漂移 ≈1.4 k token |
| **D6** | 切换 = 现算一份 `build_role` 并整体换 `agent` + `subagent` | 与 `/resume` 换树同一机械动作（`app_loop.rs:1440-1441`），零新机制 |
| **D7** | `role_model` / `role_effort` **与用户设置分格**，`/model` `/effort` 恒优先 | 同格会让「切角色悄悄改掉用户选的模型且不还原」，本仓纪律反对静默 |
| **D8** | `tools` 为**允许集**（缺省 = 全给）；`disallow-tools` 也是允许集的写法风格 | 与「能力 = 创建时给的表」一致；受限角色新增工具不会自动获得 |
| **D9** | 未知角色在**唯一一个** `roles::find` 处 fail-closed | 主切换与派发共用；`Err` 正文自带可用清单 |
| **D10** | `general` / `explore` 是**保留名，不可覆盖** | 允许覆盖等于允许关掉「explore 不能写」 |
| **D11** | Tab **仅在输入框为空且不在回合中**时轮转 | 空输入时补全本就 no-op（`events.rs:474-478`）⇒ 占的是死键，9 条既有测试断言不必改 |
| **D12** | `SYSTEM.md` 短路只吃通用正文与 skill 段，`<role>` / `<available_agents>` 照常尾插 | 角色段是契约，短路它等于让模型看到「工具表 5 元 + 一段无关指令」的矛盾 |
| **D13** | 用户显式 model 用独立字段 `Config.user_model: Option<String>` 承载（`/model` `/login` 写、`/logout` 清、`/resume` 从 meta 恢复）；`effort` 用既有 `Config.effort: Option<EffortLevel>` | `Config.model: String` 没有「未设」态 ⇒ 分不出「用户选过」与「配置默认」；`/effort` 已是三态分格先例 |
| **D14** | `--agent <name>` 是启动期入口（三模式共用），**压过** `--resume` meta 且**不写回** meta | 无头路径（`-p` / `--json`）没有交互面，没有它就落空需求② |
| **D15** | `/new` / `/clear` **保留当前角色**（与今天不清模型同规） | `/new` 只换会话上下文；清角色是 `/agent general` 的事，不该有两条清法 |
| **D16** | 追加段名清单是**生产常量** `toolset::APPENDED_TOOL_NAMES`，角色校验读它 | 今天清单只在 `assembly.rs` 的 push 序列与测试字面量里，`roles.rs` 不新增常量就无处可读 |

---

## 2. 模块划分与落点

```mermaid
graph TD
  A[roles.rs<br/>扫描 + 解析 + find] --> B[AgentFactory<br/>持 Arc&lt;Vec&lt;RoleDef&gt;&gt;]
  B --> C[build_role<br/>表 + 提示 + limits]
  C --> D[Agent / SubagentSetup]
  D --> E[TUI: /agent · Tab · 状态行]
  B --> F[roles::find]
  F --> C
  F --> G[AppSubagentRunner<br/>派发期查同一份定义]
  H[Request::SetAgent] --> E
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `roles.rs`（新，~220 行） | 两层根扫描、frontmatter → `RoleDef`、允许集校验、`find` 唯一取名字口、诊断 | **新** | `apps/coding-agent/src/roles.rs` |
| frontmatter 复用 | 加 3 个 key（`tools` / `model` / `effort`）+ 三处 `pub(crate)` | 改 | `apps/coding-agent/src/skills.rs:468`（`Frontmatter`）、`:492`（`parse_frontmatter`）、`:180`（`read_head`）、`:186`（`read_prefix`）、`:646`（`non_empty`）、`Scope` 已 `pub`（`:20-44`） |
| 扫描根 | `agent_roots(cwd)`，照 `default_skill_roots` 形状（含「两路径相等只返回一条」） | 改 | `apps/coding-agent/src/config.rs:473` 之后 |
| 工具表接缝 | `build_tools` 签名不变、委托新兄弟 `build_tools_filtered(ws, web, allow)`；过滤在 `builtin_plugins_from` 折平**之前**按名 retain；**降级 `hint` 按过滤后剩下的工具名派生**（无搜索类工具不报搜索降级、无 web 类不报 web） | 改 | `apps/coding-agent/src/toolset.rs:78`、`:30-42` |
| 提示尾插段 | `build_system_prompt` 不变、委托 `build_system_prompt_with_tail(cwd, tools, catalogue, tail: Option<&RoleTail>)` | 改 | `apps/coding-agent/src/prompt.rs:8`、新函数在 `:113` 后 |
| 装配 | `AgentFactory::new` 第 8 参数 `roles: Arc<Vec<RoleDef>>`；`build` → `build_role(ws, None)`；新增 `build_role(ws, Option<&RoleDef>)`（**只重算父表 + 父提示 + 父 `fixed_prompt_tokens`**，不重建子/explore） | 改 | `apps/coding-agent/src/assembly.rs:129`、`:73-96` |
| 跨边界标识 | `SubagentMode::Custom(String)`（`Copy` → `Clone`） | 改 | `crates/ys-tool/src/subagent.rs:8-14` |
| 派发期 | `plan_for(mode)` → `Option<&RoleDef>`；`child_tools` / `ChildTask` / `child_limits_for` 接受 `&SubagentMode` + `Option<&RoleDef>` | 改 | `apps/coding-agent/src/subagent.rs`（`child_limits_for` / `child_tools` / `ChildTask` / `plan_for` / `resolve_model`） |
| 主切换 | `apply_agent_switch(…)`，与 `apply_resumed_workspace` 同形同邻；`match req` 新臂 | **新** | `apps/coding-agent/src/app_loop.rs`（`match req` 在 `:582`；`apply_resumed_workspace` 后邻） |
| 会话落盘 | `SessionMeta.agent: Option<String>`，`#[serde(default)]`；**经 `finalize_turn_meta` 新形参写**（非 `app_loop.rs:1298`） | 改 | `crates/ys-session/src/meta.rs`（`cwd` 之后）、`apps/coding-agent/src/main.rs:1276`（`finalize_turn_meta`）+ `app_loop.rs` 调用点 |
| 恢复/启动 | `restore_agent_from_meta` 与 `resolve_resume` / `ResumedSession` 并排；`--agent <name>` 参数在 `Args::parse` | 改 | `apps/coding-agent/src/main.rs`（`resolve_resume` / `restore_effort_from_meta` 邻）、`apps/coding-agent/src/capabilities.rs:527`（`ResumedSession` 加 `agent`） |
| 协议 | `Request::SetAgent { name: Option<String> }`（末位变体；`None` = 回 `general`） | 改 | `crates/ys-protocol/src/request.rs:10` |
| model/effort 通道 | 新增 `Config.role_model: Option<String>` / `role_effort: Option<EffortLevel>` 与 **`Config.user_model: Option<String>`**；`effective_model()` / `effective_reasoning_effort()` / `effective_effort_level()` / `disable_thinking()` / `context_window*` 全改读优先级；`build_model_for(name, effort)`；`ModelFactoryFor` 类型别名 + `set_model_factory_for` + `main.rs:2925` 注册闭包同改 | 改 | `apps/coding-agent/src/config.rs`（`Config` 字段、`:40-43`、`:451-465`、`:613-630`、`:618`）、`apps/coding-agent/src/capabilities.rs`（`set_model` / `set_effort` / `resume_session`）、`main.rs` |
| 命令 | `/agent [name]`：无参 → 浮层，有参 → 直发；`PromptKind::PickAgent`（回 `PromptOutcome::Request`） | 改 | `crates/ys-tui-coding/src/commands.rs:40`（`COMMANDS` 21→22）、`:202-212`（`PromptKind`）、`:221`（`parse_with_skills`）、`:1211`（`all_commands_len_is_21` 断言改 22） |
| 浮层 | `PickAgent` 走 `Prompter::select`（真值在 `CodingView.agents`）⇒ `resolve_prompt` 回 `PromptOutcome::Request(Request::SetAgent{…})` | 改 | `crates/ys-tui-coding/src/prompter.rs:73`（`resolve_prompt`） |
| Tab | 空输入 + 非回合中 ⇒ 轮转；否则原补全行为逐字不变 | 改 | `crates/ys-tui-coding/src/events.rs:475-478`（`KeyCode::Tab` 分支） |
| 视图/状态行 | `CodingView.agent: AgentView`（`current` + `order`）；状态行插在 `[goal]` 后、`model` 前 | 改 | `crates/ys-tui-coding/src/view.rs:57-106`（+ `:190` `impl Default`、`:347` `for_test`）、`apps/coding-agent/src/view.rs`（`build_view` + `:7728` 测试构造）；`crates/ys-tui-coding/src/draw.rs:924-975`（`status_text`） |
| 追加段常量 | 新增 `toolset::APPENDED_TOOL_NAMES: &[&str]`，`assembly.rs` 的 push 序列与 `roles.rs` 校验同源读它 | **新** | `apps/coding-agent/src/toolset.rs`（`build_tools` 旁）+ `assembly.rs` |
| `/help` 命令段 | 由命令表生成，自动出现 | **不改** | `apps/coding-agent/src/help.rs:60-73` |

**依赖方向说明**：`ys-tui-coding` 不依赖 `ys-runtime`（编译器强制）⇒ 角色清单要从 app 侧的 `RoleDef` **投影**成 TUI 自己的类型（照 `apps/coding-agent/src/view.rs:92-103` 转 `SkillEntry` 的先例）。`ys-tool` 不得依赖 `ys-model` ⇒ 跨边界只能传名字，不能传 `RoleDef`。

---

## 3. 关键数据流

**A. 启动**

```
main → roles::scan([<cwd>/.yushan/agents, <home>/.yushan/agents])
   ├ 坏 frontmatter / 保留名 / effort 非法 / 允许集全空 → 诊断行 + 跳过该角色（不阻断启动）
   └ 未知工具名 → 丢弃该名 + 一行诊断
→ -p / --json / TUI 三种模式都走同一条 agent_roots，scan 一次、`Arc<Vec<RoleDef>>` 跨重建共享
→ --agent <name>：启动期 `roles::find` fail-closed（未知名 ⇒ 报错退出）；**压过 --resume meta，不写回 meta**
→ AgentFactory::new(…, roles)
→ factory.build_role(&ws, role_from_meta_or_flag)   // None ⇒ 与今天逐字节相同
```

**B. 切换主 agent（回合边界生效）**

```
UI: /agent <name>（有参直发；无参浮层 ⇒ PromptOutcome::Request）
    或空输入 + 非回合中按 Tab（轮转下一角色；回到 general 时发 None）
 → app_loop 的 match req（只在回合之间被读 = 天然回合边界）
 → Request::SetAgent{name}                      // None = 回 general
    ├ name 未知 ─────────────→ 一行「未知角色 …；可用：…」，**状态一字不改**；meta 不动
    └ roles::find(name)? → def
       → factory.build_role(&ws, Some(def))     // 只算父表 + 父提示 + 父 fixed_prompt_tokens
          ├ 失败（过滤后工具表全空 / 模型构造不出）→ 一行 + 保持原 agent（不落地半成品）
          └ Ok → *agent = built.agent
                 *subagent = Some(built.subagent)   // 子配置整份换，与 /resume 同形
                 config.role_model = def.model; config.role_effort = def.effort
                 if def.model.is_some() || def.effort.is_some() {
                     wiring.set_model(config.build_model())   // 与 /effort 同规：任一改变都要重建
                 }
                 lines.push("agent: <name> (…) // 带将在下一回合生效的字样只在忙碌期")
※ Session 历史一个字节不动；`Request::SetAgent` 在**回合之间**消费 ⇒ 写回只靠下一回合末的 finalize_turn_meta
```

**C. 派发子 agent（同一份定义的另一半）**

```
模型: subagent_async{description, prompt, agent:"reviewer"}
 → parse_agent_field：`agent` 优先，`mode` 作兼容别名 ⇒ SubagentMode::Custom("reviewer")
 → runner.spawn(prompt, label, model, mode, boundary)   // 签名不变
 → AppSubagentRunner::spawn
    ├ plan_for(&mode)?
    │    ├ Custom(n) 且 unknown ──→ Err("未知角色 …") ⇒ tool_result(is_error)，父回合不失败
    │    ├ Custom(n) 且 known  ──→ Some(def)
    │    └ General / Explore   ──→ None（走今天的路径，逐字节不变）
    ├ 工具 model 参数与 def.model 同时给出且不同 ⇒ Err（两个真值只留一个）
    ├ resolve_model：键含 (模型名, 档位) —— def.effort 进键（已有 `SubagentModelCache` 就是这个名字）
    ├ child_limits_for(&mode)：只对 Explore 压 16 轮/300 s；自定义角色不加预算
    └ ChildTask::execute
         ├ child_tools = build_tools_filtered(ws, web, def.tools.as_deref())   // 不参与追加段
         ├ system_prompt = build_system_prompt_with_tail(…, Some(&RoleTail{def, agents: None}))
         │                  // 子面**永不含** <available_agents>（子表无 subagent_async）
         └ journal / watchdog / 边界源 完全不变
```

**D. 换工作区 / 恢复角色（`/resume`）**

```
apply_resumed_workspace(…, recorded_ws, recorded_agent)
   重建判据 = 「工作区变 **或** 角色变」（**不是单一的 same_dir 早退**）：
   ├ recorded_workspace 与当前相同 且 recorded_agent == 当前角色 → return None（今天的行为）
   ├ recorded_agent 指向的角色已不存在 → 用 general 装 + 一行显式提示；**meta 保留原值**
   │     （用户把定义放回去再 /resume 即恢复；不静默改写落盘）
   └ factory.build_role(&target, role) → *agent / *subagent / config.role_model / role_effort 整体替换
         + 按同上规则重建 model（用户 /model /effort 优先于角色）
```

**E. `/new` · `/clear`（D15）**

```
Request::NewSession / ClearSession → 只换会话 + `role_model`/`role_effort` 不动
   ⇒ 新会话仍用当前角色（工具表 / 提示 / 模型都来自同一次 build_role，无需重建）
   ⇒ 要回 general 就敲 `/agent general`（唯一清角色的口子）
```

---

## 4. 有界性与可测不变量

- **M1 · 零漂移**：`general` 且无自定义角色时，系统提示与工具表 JSON 与今天**逐字节相同**。变异靶：把 `<role>` 段无条件渲染 ⇒ `prefix_fingerprint_is_anchored_and_stable`（`toolset.rs:559`）的 `fp_tools = 0xf017256b30c9d6f7` 或 `e2e_skills.rs:32` 的逐字断言变红。
- **M2 · 子面提示不变**：`explore` 的提示与工具表（9 元）逐字节不变。变异靶：让 `<available_agents>` 不按 `subagent_async` 门控 ⇒ `subagent.rs:2265-2281` 的 9 元断言或 `build_explore_prompt` 的指纹测试变红。
- **M3 · 不可能递归**：任何角色的**子表**里都不含 6 个追加段名字。变异靶：允许 `tools: subagent_async` 通过校验 ⇒ 新断言（遍历全部 `RoleDef`）变红。
- **M4 · 允许集是保序子序列**：角色表的名字序列必须是 `EXPECTED_ORDER_FOR_TESTS`（`toolset.rs:119`）的子序列。变异靶：把过滤写成排序 ⇒ 顺序断言变红。
- **M5 · 角色父表以自己子表为前缀**：对每个 `RoleDef`，`build_role` 的 `parent_specs` JSON 必须以该角色 `child_specs` JSON（去末尾 `]`）为前缀。变异靶：把追加段也参与过滤 ⇒ 前缀断言变红。
- **M6 · 未知角色 fail-closed**：主切换与派发两条路径对未知名都返回 `Err`/错误行，**绝不**回退 `general`。变异靶：`find` 的 `Err` 分支改成 `Ok(general)` ⇒ 两条测试同时变红。
- **M7 · 保留名不可覆盖**：`~/.yushan/agents/explore/AGENT.md` 存在时，`explore` 仍是代码里那个只读 9 元的探索 agent。变异靶：让定义覆盖保留名 ⇒ 9 元断言变红。
- **M8 · 用户设置优先**：设了 `/effort max` 后切到 `effort: low` 的角色，请求仍发 `max`。变异靶：让 `effective_reasoning_effort` 先读 `role_effort` ⇒ 新测试变红。
- **M9 · 切换不动历史**：切换后 `session_messages().len()` 与内容不变。变异靶：切换时顺手 `append_message` ⇒ 断言变红。
- **M10 · Tab 只在空输入时截胡**：输入 `/mo` 后按 Tab 仍开补全浮层（`events.rs:2662-2799` 原样通过）。变异靶：去掉 `input.text.is_empty()` 判据 ⇒ 既有 9 条补丁测试变红。
- **M11 · SYSTEM.md 短路不吃角色（D12）**：同时存在 `.yushan/SYSTEM.md` 与一个角色时，输出仍含 `<role>` / `<available_agents>`（且在自定义正文之后）。变异靶：把尾段拼在 `build_base_prompt` 短路 return 之前 ⇒ 新测试红。
- **M12 · 同工作区换角色仍重建（G2）**：`/resume` 到同工作区、不同角色的会话 ⇒ 角色真的换过来（工具表变）。变异靶：把早退判据写回单一 `same_dir` ⇒ 新测试红。
- **M13 · 角色模型不得吞掉用户显式选择（D13）**：`/model x` 后切到 `model: y` 的角色再切回 `general`，模型仍是 `x`。变异靶：让 `effective_model` 先读 `role_model` 或让 `/model` 不写 `user_model` ⇒ 新测试红。
- **M14 · `--agent` 不污染 meta（D14）**：`--agent reviewer --resume <id>` 只本次生效；不写回 `meta.agent`（用户下次不传 `--agent` 就回到 meta 的角色）。变异靶：在 `finalize_turn_meta` 里写 `--agent` 的值 ⇒ 新测试红。
- **M15 · `/new` 不清角色（D15）**：`/new` 后 `agent.tool_names()` 与 `view.agent.current` 都不变。变异靶：在 `NewSession` 分支顺手回 `general` ⇒ 新测试红（也防两种语义各做一半）。

---

## 5. 成本基线

| 形态 | 每回合固定前缀 | 每次切换的重 prefill | 内存常驻 | 依据 |
|---|---|---|---|---|
| **选中：尾插 + 现算** | **1 份**（当前角色），与角色数无关 | ≈ `system 尾段(<role> + <agents>) + 全历史` | N×正文 + 1×提示 + 1×工具表 | 见下 |
| 否决：替换 head 首句 | 1 份 | ≈ `整个 system + 全历史`（差 ≈10.6 k token） | 同上 | 推导（缓存按最长公共前缀） |
| 否决：预建 N 份提示并驻留 | 1 份 | 同上（切换零卡顿） | **N×12 KB** | A 与 D 的分歧点，§8 D6 |
| 否决：角色清单进 `ToolSpec` | 1 份 | 每加一个角色都漂移 `fp_parent` 锚 | — | §8 D5 |

**固定前缀的分项实测**（`docs/arch/task-latency-optimization/design.md:39-42`，首请求 input 11,856–11,985）：工具表 10,216 B ≈ 2.55 k token、`AGENTS.md` 18,480 B ≈ 6.78 k token、skill 目录 ≈ 1.3 k token、基础提示 ≈ 1.2 k token。

**切换成本**（**估算**，动手前须实测，见 §6 第一条风险）：`build_role` = 1 次 `build_tools`（11 次 `Box::new` + 1 次 `SearchBackends::detect`，后者只对 PATH 做 stat 不 spawn，`adapters/tools-basic/src/exec.rs:84-94`）+ 拼提示（含 1 次 `load_project_context`：读 `AGENTS.md` 18,480 B）+ 1 次 `fixed_prompt_tokens`（≈12 µs）。合计**微秒级到毫秒级**，且只在用户敲 `/agent` 或按 Tab 时发生一次。

**为什么切换本身不便宜**（必须如实写明）：provider 的自动缓存按**最长公共前缀**匹配（本仓不发 `cache_control`，缓存命中完全由 provider 侧决定 —— `adapters/model-openai-compatible/src/response.rs:39-52` 只是**读回** `cached_tokens`）。system 在请求序列**最前**，所以换角色的那一回合其后的整段历史都会失效。尾插省的是 system 自身那 10.6 k，不是历史。这就是「只在回合边界生效」这条需求的成本正当性。

**角色清单的线性项**：`<available_agents>` 每角色 ≈ 40 B ≈ 10 token（**估算**）⇒ 10 个角色 ≈ 100 token。它是唯一随角色数线性增长的提示字节，但**只在尾段、只在主面、不进工具表**。

---

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| **R1 尾插与前文锚定冲突** | head 仍说「You are a coding agent…」，尾段才说「你是审查者、不改文件」；模型可能更信前文 | 只读角色频繁尝试被裁掉的工具 | `<role>` 段内显式写优先级声明（§1.2 已写）；定义期交叉校验（正文提到 `write`/`edit` 但允许集没有 ⇒ 诊断）。**动手前必须先验**：拿一个只读角色跑 3 次，统计无效工具调用次数 |
| **R2 `tools` 不支持 YAML 数组** | 用户按 pi 的习惯写 `tools: [read, grep]` ⇒ 整条角色被跳过 | 迁移自 pi 的定义 | 诊断点名字段与写法（§1.3）；**这是与 pi 的已知不兼容**，须写进 README |
| **R3 每次派发重建工具表依赖 `detect()` 稳定** | 运行期 `PATH` 变了 ⇒ 同一角色在不同回合拿到不同后端 | 用户在同一进程内改 `PATH` | 允许集冻结挡「给不给」，挡不住「后端降级」；记录为已知（与今天 explore 同性质） |
| **R4 N 条缓存行 × provider TTL** | 两角色来回切会让两条前缀链交替变冷 | 高频切换 | 缓存命中率已在状态行可见（`draw.rs` 的 `缓存 n%`）；不额外缓解，靠「低频」这一使用约束 |
| **R5 自定义角色作 subagent 没有收卷机制** | explore 的 16 轮/300 s 是内置专用（需求②明确不做每角色预算）⇒ 自定义角色一路烧到父预算 | 派发一个跑飞的角色 | 记录为已知缺口；派发工具的 description 引导「给一个收敛的任务」。**这是本轮最需要用户确认的取舍** |
| **R6 `CodingView` 加字段的编译期连锁** | 6 处构造点 + `for_test` 逐字段手写一次性报 `missing field` | 编译 | 机械补 `AgentView::default()`；照 `panel` / `effort` 的加法式先例 |
| **R7 窄终端状态行剥尾** | `[agent]` 段与 `[goal]` / `[loop]` 一起被剥掉（`draw.rs:924-975` 从尾部剥） | 终端很窄 | 宽屏成立、窄屏降级为「靠 `/status` 看」；如实记录 |
| **R8 角色 `model` 与 `/model` 争真值** | 用户 `/model` 后切角色，再切回来发现模型不是自己选的那个 | 频繁切角色 + 频繁 `/model` | 已由 D7 + D13 分格解决（`user_model` / `role_model` 两个 `Option`），`/status` 两者都显示 |
| **R9 角色 effort 只改 `effective_reasoning_effort` 而漏两个读者** | `effective_effort_level` / `disable_thinking` 仍读旧 `config.effort` ⇒ 一个请求里同时存在两个档位口径（`off` 反而不关思考） | 角色写 `effort: off` / 任何档位 | 二者改读同一个 `effective_effort_level()`（D13）；测试矩阵列三条 |
| **R10 过滤后的工具表与降级 `hint` 不一致** | 角色裁掉 `websearch` / `webfetch` 后，启动期仍报「搜索后端降级」 | 允许集不含网侧工具且机器缺后端 | `build_tools_filtered` 的 hint 按过滤后剩下的工具名派生（无 `grep`/`find` 不报搜索、无 `websearch`/`webfetch` 不报 web）；测一条 |

---

## 7. 测试矩阵

对应 `docs/design.md` §12。每行都能指回 §4 的某条不变量。

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（`roles.rs`） | 两层根扫描：项目级同名胜 + 遮蔽诊断 | M7 的扫描侧 |
| 单元（`roles.rs`） | `tools: [read, grep]` 被拒 + 诊断点名写法 | R2 |
| 单元（`roles.rs`） | 允许集含 `subagent_async` / `todo` ⇒ 拒绝 + 诊断 | M3 |
| 单元（`roles.rs`） | `effort: very-high` ⇒ 整条不加载 + 诊断 | §1.3 表 |
| 单元（`roles.rs`） | `find` 对未知名返回 `Err` 且正文含可用清单 | M6 |
| 单元（`roles.rs`） | 保留名 `general` / `explore` 的定义目录 ⇒ 拒绝 + 诊断 | M7 |
| 单元（`toolset`） | `build_tools_filtered(ws, web, Some(&["read","ls"]))` == 基础表的保序子序列 | M4 |
| 单元（`toolset`） | `build_tools_filtered(ws, web, None)` 逐字节 == `build_tools(ws, web)` | M1 |
| 单元（`toolset`） | `APPENDED_TOOL_NAMES` 与 `assembly` 真正 push 的追加段名逐项一致（生产常量同源锚） | D16 |
| 单元（`toolset`） | 允许集不含任何搜索/抓取工具时，`build_tools_filtered` 的 hint 不含搜索后端降级 | R10 |
| 单元（`prompt`） | `tail = None` 输出逐字节 == 今天；`tail = Some` 只在末尾追加 | M1 / M2 |
| 单元（`prompt`） | `<available_agents>` 仅在面含 `subagent_async` **且角色表非空**时渲染（含「有角色但当前是 general」那半边） | M2 |
| 单元（`prompt`） | 命中 `SYSTEM.md` 短路时 `<role>` / `<available_agents>` 仍追加在自定义正文之后 | M11 |
| 单元（`config`） | `effective_reasoning_effort`：`/effort` > 角色 > 配置 | M8 |
| 单元（`config`） | `effective_effort_level` / `disable_thinking` 与 `effective_reasoning_effort` 同源（角色 `effort: off` ⇒ `disable_thinking() == true`） | R9 |
| 单元（`config`） | `effective_model`：用户 `user_model` > 角色 model > 配置；`/model` 写 `user_model`、`/logout` 清 | M13 |
| 装配（`assembly`） | 每个 `RoleDef` 的父表 JSON 以自己的子表 JSON 为前缀 | M5 |
| 装配（`assembly`） | `build_role(ws, None)` == `build(ws)`（逐字节，含 `fixed_prompt_tokens`） | M1 |
| 装配（`assembly`） | 角色各有一份正确的 `fixed_prompt_tokens`（≠ general 的值） | §5 |
| 集成（`app_loop`） | `SetAgent` 成功后 agent / subagent / 状态行 / `SessionMeta.agent` 四处一致 | D6 |
| 集成（`app_loop`） | `SetAgent` 未知名 ⇒ 一行提示且**四处全不变** | M6 |
| 集成（`app_loop`） | 切换后 `session_messages()` 完全不变 | M9 |
| 集成（`app_loop`） | 切换期间完成的子 agent 结果仍送达新 setup | context.md 附加裁定 C |
| 集成（`app_loop`） | 同工作区、不同角色的 `--resume` ⇒ 角色真的换过来（工具表变） | M12 |
| 集成（`app_loop`） | `--resume` 到已删除的角色 ⇒ 提示 + 回退 general + 会话正常恢复，且 meta 保留原值 | §1.3 表 |
| 集成（`app_loop`） | `--agent reviewer --resume <id>` ⇒ 本次是 reviewer，`finalize_turn_meta` 后的 `meta.agent` 仍为旧值 | M14 |
| 集成（`app_loop`） | `/new` 后 `agent.tool_names()` 与 `view.agent.current` 不变 | M15 |
| 集成（`main`） | `--agent nope` ⇒ 启动期报错退出（不进入回合） | §1.3 表 |
| 集成（`subagent`） | `agent:"reviewer"` 的子表 == 基础表按允许集过滤；无追加段 | M3 / M5 |
| 集成（`subagent`） | `agent:"nope"` ⇒ `tool_result(is_error)` 且父回合不失败 | M6 |
| 集成（`subagent`） | 工具 `model` 与 `def.model` 冲突 ⇒ `Err` | 双真值纪律 |
| TUI（`commands`） | `/agent reviewer` ⇒ `Request::SetAgent{Some("reviewer")}`；`/agent` ⇒ `PromptKind::PickAgent`；`all_commands().len() == 22` | §1.3 |
| TUI（`prompter`） | `PickAgent` 走 `select` 后回 `PromptOutcome::Request`（**不是** `Prefill`） | G7 |
| TUI（`events`） | 空输入 + 非回合中按 Tab ⇒ 轮转（发 `SetAgent`）；既有 9 条补全测试逐字通过 | M10 |
| TUI（`events`） | 回合中按空输入 Tab ⇒ **不轮转** + 一行「已排队」 | 双真值 |
| TUI（`events`） | 只有一个角色时空输入 Tab ⇒ 不发请求 | §1.3 表 |
| TUI（`draw`） | 状态行在 `[goal]` 后、`model` 前出现角色段；`general` 时**不出现** | §1.4 |
| 端到端（`#[ignore]`） | 一个真实角色被派发一轮，`--json` 里能看到句柄与 `StopReason` | — |

---

## 8. 决策与否决理由

### D1 定义 = 目录 + `AGENT.md`，两层根、项目级胜

复用 `Scope`（`skills.rs:20-44`）、`parse_frontmatter`（`:492`）、`read_head` / `read_prefix`（`:180`/`:186`）、`load_body`（`:323`）。加 3 个 key 而不是写第二份解析器。

**否决「`config.json` 新段」**：

| 若选它，会观察到 | 依据 |
|---|---|
| 定义正文（几百到几千字）与配置项混在一个扁平 JSON 里，`config.json` 从「几个覆盖项」长成文档；且改一个字也要整份重写 | `config.rs:143-163` 的 `UserConfig` 今天全是标量或小表 |
| 项目级定义无法随仓库一起提交（`config.json` 在 `$HOME`） | `config.rs:467` 的 `default_user_config_path` 只认 `$HOME` |

**否决「只扩内置枚举」**：用户明确要「自定义」，纯枚举直接落空。

### D2 跨边界标识 = `SubagentMode::Custom(String)`

`ys-tool` 不得依赖 `ys-model`（否则成环，`crates/ys-tool/src/subagent.rs:1` 的开篇契约）⇒ 核心层只能收**名字**。选 `Custom(String)` 而不是给 `spawn` 加第 6 个参数：

| 若加第 6 参数，会观察到 | 依据 |
|---|---|
| `spawn` 的既有 6 形参测试（`ys-tool/src/subagent.rs:66-80`）全部要改写成 7 形参，且每个实现方都要跟着改签名（`NoDispatch` / `FakeRunner` / 测试替身） | `:63`、`:76` |
| `mode` 与 `role` 两个参数在语义上互斥（既 `General` 又 `reviewer` 是非法组合），要靠运行时校验补，编译器不管 | — |

代价（如实记）：`SubagentMode` 由 `Copy` 降为 `Clone`，约 20 处按值使用要改成按引用。

### D3 工具表 = 保序子序列，现算不驻留

`Vec<Box<dyn Tool>>` 不可 `Clone`，而 `Agent` 要独占所有权（`ys-runtime/src/agent.rs:51-59` 不可变）。派发侧本来每次派发都重建（`subagent.rs:1189`）⇒ 主切换复用同一条路径，**零新增机制**。

**否决「装配期预建 N 份表并驻留」**（候选 D 的主张）：

| 若选它，会观察到 | 依据 |
|---|---|
| 要引入两个新类型（`FaceParts` / `RoleTable`）与一套按 fp 去重的面缓存，才能让 N 个角色共享 K 张表 | D 的 §3 |
| 切换时仍要按面**重建**工具实例（因为不可 `Clone`）⇒ 「预建」只省了 spec 序列化，没省构造 | D 的 §5 第 1 条自己承认 |
| N 个角色若面全不同 ⇒ K = N，内存正比于角色数 × 11 元表 | 推导 |
| 收益是切换时省下「11 次 `Box::new` + 1 次 PATH stat」，实测**微秒级** | `adapters/tools-basic/src/exec.rs:84-94` |

即：多两个类型 + 一套缓存换微秒级收益 ⇒ 否决。**但采纳 D 的一条子结论**：断言「同一份允许集构造两次逐字节相同」是现算可行的凭据（`toolset.rs:617-625` 已有此断言，直接复用）。

### D4 角色正文尾插，head 首句不动

新段序（`prompt.rs:58-62` 改造）：

```
cwd 段 → head（"You are a coding agent…" + 工具清单 + Guidelines）→ <project_context>
       → <role>正文</role> → <available_agents> → <available_skills>
```

**否决「角色正文替换 head 首句」**：

| 若选它，会观察到 | 依据 |
|---|---|
| 每次切换时 system 从头就不同 ⇒ 其后**全部历史**一并失效；本仓不发 `cache_control`，缓存命中完全由 provider 按最长前缀决定 | `adapters/model-openai-compatible/src/response.rs:39-52`（只读回读数，不控制） |
| 一次切换的重 prefill 从 ≈1.3 k 变成 ≈11.9 k（差 ≈10.6 k token） | §5 分项实测 + 推导 |
| 同一用户在 `general` 与 `reviewer` 间切 5 次 ⇒ 多烧 ≈5×10.6 k token 的一次性输入 | 推导 |

**代价（采纳它就必然要吞的）**：

| 会观察到 | 处置 |
|---|---|
| head 首句仍是「You are a coding agent」，与「你是审查者」可能冲突 | `<role>` 段显式写「takes precedence over the generic guidance above」+ 定义期交叉校验（R1） |
| 尾插段的**位置**依赖前面所有段的长度 ⇒ 前面的 `AGENTS.md` 一变，`<role>` 段就漂移 | 既有性质（`AGENTS.md` 变化本来就会让整个 system 失效），非本设计引入 |

**否决「把子专属指令放进首条 user message」**（`tmp/deepseek-harness` 的 runtime-context 做法，`docs/arch/subagent/design.md:93` 引用其原话 *"so the deployment's system prompt stays uniform across parents and children"*）：

| 若选它，会观察到 | 依据 |
|---|---|
| 每个会话的**每条**消息都要带一次角色正文（system 才是常驻区），或要额外注入一条 `Role::Harness` 消息 | 注入块每回合都在上下文里，成本随回合数线性增长 |
| 模型对 user 侧「能力清单」的服从度低于 system | 该先例自己的选择（它只为「保持 system 统一」，不为「角色」） |

### D5 角色清单进 `<available_agents>`，绝不进 `ToolSpec`

| 方案 | 加一个角色时漂移的字节区间 | 是否动指纹锚 |
|---|---|---|
| **选中：`<available_agents>` 尾段** | 尾段 ≈ 10.6 k token 之后，只影响 `roster + skills` ≈ 1.4 k，且只在角色集合变化时 | 否（工具表一字不动） |
| 否决：`subagent_async` 的 `mode` 改成带 `enum` 的角色名 | 该 spec 在追加段第 2 位（`toolset.rs:607`），前面有 13 条工具的 JSON ≈ 7.2 KB；**且每次加角色都变** | **是，每次都变** ⇒ `fp_parent` 锚失去意义 |

放 `<available_skills>` **之前**（而不是之后）的理由：`prompt.rs:7` 的既有描述是「skill 段纯追加且在最末」；保这个结构比省 1.3 k 的低频漂移更重要。代价如实记：加角色的那次会额外漂移 skill 段 ≈1.3 k token。

### D6 切换 = 现算 `build_role` 并整体换 `agent` + `subagent`

与 `/resume` 换树同一机械动作（`app_loop.rs:1440-1441` 已同时替换两者），零新机制。

**否决「预建 N 份提示并驻留」**：

| 若选它，会观察到 | 依据 |
|---|---|
| N×12 KB 常驻（N=50 ⇒ 0.6 MB），换来的只是「切换时省一次拼串 + 一次 `AGENTS.md` 读 + 一次 ≈12 µs 估算」 | 估算 |
| 角色的 `fixed_prompt_tokens` 需要在启动期就给「非当前角色」也算一遍，而 `fixed_cost_note`（`main.rs:1135-1146`）只关心当前角色 ⇒ 那些计算没有消费者 | `main.rs:1135` |
| 定义改了一个字要重启才能生效，而现算路径在 `/resume` 换树时天然重读 | 两者相同（都扫一次），但现算少一份状态 |

**采纳 D 的一条修正**：单次 `build_role` 内 `load_project_context` 必须**只调一次**（`prompt.rs:207` 读 18,480 B），不能按角色循环读 N 次。

### D7 `role_model` / `role_effort` 与用户设置分格

新增三字段（`config.rs`）：`role_model` / `role_effort` / `user_model`，优先级：**用户 `/model` `/effort` > 角色 > 配置默认**。

**分格载体（D13）**：

| 格 | 字段 | 谁写 | 谁清 |
|---|---|---|---|
| 用户显式 model | `Config.user_model: Option<String>`（**新**） | `/model`（`capabilities.rs` `set_model`）、`/login`、`/resume` 从 `meta.model` 恢复 | `/logout`、`/resume` 到 `meta.model == None` 的会话 |
| 角色 model | `Config.role_model: Option<String>`（**新**） | `apply_agent_switch` / `build_role` 入口写 | 切回 `general` 时置 `None` |
| 配置默认 | `Config.model: String` | 启动期（env / 目录首条） | 不改 |

`effective_model() = user_model.or(role_model).unwrap_or(&config.model)` —— **`Config.model` 本身不再被 `/model` / `/login` / `resume` 写**（否则分格失效）；`Config.model` 只剩「启动期默认」一职。**读 `self.model` 的地方全改成 `effective_model()`**（`build_configured_model` / `accepts_reasoning_effort` / `context_window*` / `effective_context_window*`）—— 这是改动的连带面。

**否决「照今天只靠 `Config.model: String`」**：

| 若选它，会观察到 | 依据 |
|---|---|
| `String` 没有「未设」态 ⇒ 分不出「用户 `/model` 过」与「配置默认」⇒ 无法实现「用户优先」 | `config.rs` 的 `Config.model: String` |

**effort 侧的遗漏（D13 的必改点）**：除 `effective_reasoning_effort` 外，还有两个读者得同源：`effective_effort_level` / `disable_thinking`（`config.rs:459-468`）。三者全改读 `self.effort.or(self.role_effort).or(配置解析)` —— 只改第一处会让角色写 `effort: off` 时 `disable_thinking()` 返 `false`（请求同时存在两个口径）。

**否决「让角色直接写 `config.model` / `config.effort`」**（候选 A 的做法）：

| 若选它，会观察到 | 依据 |
|---|---|
| 用户 `/model gpt-5` 后切到 `model: glm-5` 的角色，再切回 `general` ⇒ 模型仍是 `glm-5`，用户以为自己选的丢了 | A 的 §5 自己列为代价（「切回 default 不自动还原」） |
| `/effort` 与角色 effort 争同一格 ⇒ 用户无法把角色压到更低档 | 同左 |

本仓纪律：状态行是**给用户看的真值**，静默覆盖用户显式选择属于「静默说谎」一类（与 `StopReason::Truncated` 拒绝把截断伪装成 `Completed` 同一条纪律，`docs/design-final/usage-overview` 系列）。

### D8 `tools` 为允许集（缺省 = 全给）

与「子 agent 的能力 = 创建时给它的工具表」这条既有原则一致（`docs/arch/subagent/design.md:647`），也与 `tmp/pi/.../agents.ts` 的 `tools` 字段同形。

**否决「默认 `disallow-tools` 排除集」**（我在 `context.md` 里曾建议的方向，此处改判）：

| 若选它，会观察到 | 依据 |
|---|---|
| `reviewer` 写了 `disallow-tools: write, edit`，将来新增一个 `patch` 工具 ⇒ reviewer 自动获得写能力 | 排除集语义的定义 |
| `explore` 正是靠**允许集的反面**（固定排除 `write`/`edit`）实现的；但那是代码常量，不是用户配置 —— 配置化后「新增工具自动获得」正是 Kimi issue #3128 的形态（`docs/arch/subagent/design.md:643` 记录的「靠配置裁剪不如靠结构保证」） | 同处 |

代价：通用角色想「全给」时不用写 `tools`（缺省即全给），但受限角色要显式列全 —— 这是安全侧的取舍。

### D9 唯一 `find` 收口

主切换、Tab、派发、`/resume` 恢复**四条路径都经 `roles::find`**。`Err` 正文自带可用清单（照 pi 的 `Unknown agent: "x". Available agents: …`）。

**否决「在 `parse` 期就拦错名」**：`subagent_async` 的 `agent` 是自由字符串（因为自定义名无法静态枚举进 schema），要提前拦就得给 `ToolContext` 加一张名字表（`#[non_exhaustive]` 加字段 + 新的 `with_*` 挂载点）。代价是多一个挂载点，收益是省一轮 token。**本轮不做**，记录在 §10。

### D10 `general` / `explore` 保留名不可覆盖

允许覆盖等于允许用户关掉「explore 不能写」（`subagent.rs:1189` 的 `child_tools`）、「explore 不加载 project context」（`prompt.rs:82`）、「explore 16 轮/300 s」（`child_limits_for:1124`）—— 三者都有测试逐字钉住。

### D11 Tab 仅在输入框为空且不在回合中时轮转

空输入时 `completion::open_with_skills` 本就返回 `None`（它要求 `/` 开头，`events.rs:474-478`）⇒ **此处 Tab 今天是死键**，占它零语义损失；既有 9 条补全测试的断言一条都不用改（`events.rs:2662-2799`、`:3130`）。

**否决「Tab 全局轮转 + 补全改键」**：

| 若选它，会观察到 | 依据 |
|---|---|
| 「Tab 不该开时必须安静」的契约（`events.rs:2671-2684`）要改写，9 条测试跟着变 | 同处 |
| 用户失去补全的直觉键（Tab 在终端里是补全的通用约定） | 键位表 `commands.rs:551-556` |

**否决「Tab 只改「待生效角色」、不立即发请求」**（候选 D 的 §5 第 6 条）：需要 UI 侧新增一份暂存状态 + 状态行区分「当前 / 待生效」，而「回合边界生效」已由 `request_rx` 的消费时机保证，不需要再叠一层。代价：状态行立刻显示新角色，但真正生效是下一回合 —— 这一点靠回显文案（`agent: reviewer (…)` 后面跟 `将在下一回合生效` 只在忙碌期出现）区分。

### D12 `SYSTEM.md` 短路只吃通用正文，`<role>` / `<available_agents>` 照常尾插

`build_base_prompt` 命中 `.yushan/SYSTEM.md` 时整体 `return custom`（`prompt.rs:37-40`）—— 新段若拼在它之前就会被短路吃掉：模型拿到「5 元工具表 + 一段无关命令」而角色指令整段消失（review G1）。处置：尾段在 `build_base_prompt` 之外拼（`build_system_prompt_with_tail`）。

**否决「有 SYSTEM.md 时角色失效 + 启动诊断」**：用户写 SYSTEM.md 是为了自己的通用指令，不是为了关掉角色；两者不矛盾。

### D13 用户显式 model 用独立字段（见 D7）

### D14 `--agent <name>` 是启动期入口，压过 `--resume` meta 且不写回

`-p` / `--json` 两个无头路径没有交互面，不加它就落空需求②（review G5）。语义：

- `Args::parse` 新参数 `--agent <name>`，三种模式均可；`roles::find` fail-closed（未知角色 ⇒ 报错退出，不静默回退）。
- 与 `--resume` 共存时 **`--agent` 压过 meta.agent**；**不写回 meta** —— 后一回合的 `finalize_turn_meta` 仍写旧值（或 `None`），下次不传 `--agent` 即回到 meta 的角色。

**否决「`YUSHAN_AGENT` 环境变量」**：环境变量是隐式继承，会把角色的真值押在一个看不见的地方；与「每个参数都写出」一致。

### D15 `/new` · `/clear` 保留当前角色

`Request::NewSession` / `ClearSession`（`app_loop.rs:1058-1090` / `:1095`）只换会话，**不调 `factory.build`**；设计**不**把它改成重建 —— 角色是「换谁在干活」而非「会话上下文」，`/new` 想的是「重新开始对话」。要清角色就敲 `/agent general`（唯一口子）。

代价如实记：新会话的 meta 会从第一回合末写入当前角色（`finalize_turn_meta`）；与 `/resume` 对称（都是「会话带着自己的角色」）。

### D16 追加段名是生产常量

`toolset::APPENDED_TOOL_NAMES: &[&str]`（新），`assembly.rs` 的 push 序列与 `roles.rs` 的拒绝校验**同源读它**；测试断言它与父表真实尾段一致。今天清单只在 `assembly.rs` 与测试字面量里，`roles.rs` 无处可读。

**否决「在 `roles.rs` 再硬编码一份 6 项清单」**：那是第三份真值，加工具时必然漂移。

---

## 9. 明确不做

- **每角色轮数 / 墙钟预算** —— 需求②明确排除；explore 的 16 轮/300 s 是内置专用（R5 记为已知缺口）。
- **每角色「是否加载 `<project_context>`」开关** —— 由运行位置决定（主加载、子不加载），不进定义。
- **角色继承 / 组合（`extends`）** —— 一目录一角色，无继承。
- **热重载 `AGENT.md`** —— 与 skill 同规，启动扫一次。
- **角色级审批策略** —— 现在只有「工具在不在表里」一档；`AutoApprove` 的差异化不在本需求。
- **角色事件身份（`Source::agent(name)`）** —— 子事件不进父事件流（ADR-0022），主切换时 `Source` 仍是单值；等真的有 UI 需求再开。
- **按任务类型动态裁表** —— 每次裁都是一条新前缀，R>5 才回本（`docs/TODO.md:84-86`）。
- **角色不进 `/` 命令面**（不做 `/reviewer` 这种敲法）—— 角色是「换谁在干活」，不是「展开一段正文」。
- **`/agent` 与 `SYSTEM.md` 的互斥开关** —— 两者共存（D12），不置优先级开关。
- **新会话自动回首 `general`** —— `/new` 保留角色（D15）；要回就 `/agent general`。
- **预览角色正文（`/agent show` 之类）** —— 浮层与 `/status` 已给出名字 + model + effort + tools，正文全文可读盘。

## 10. 若将来要动，接口在哪

- **每角色预算**：`RoleDef` 加字段 → `child_limits_for`（`subagent.rs:1124`）读它；`RolePlan.limits` 已经是「基值 + 本角色 model 的窗口」，加两个字段即可。
- **每角色 project-context 开关**：`prompt.rs` 的 `build_system_prompt_with_tail` 已在同一个函数里做段序，加一个 `bool` 参数即可。
- **角色级 skill 过滤**：`Catalogue` 是启动期产物（`skills.rs:80-89`），`<available_skills>` 段已按 `read` 门控（`prompt.rs:47`）—— 加一个「角色 → skill 子集」映射即可，不影响工具表。
- **角色事件身份**：`Source` 已是 `Arc<str>`（`ys-protocol/src/envelope.rs:13-16`），加一个构造函数与三处消费者读取即可。
- **提前拦错名**：给 `ToolContext` 加 `agents: Option<&dyn AgentNamer>`（照 `subagent` / `summarizer` 的挂载点先例，`ys-tool/src/context.rs:45`）。
- **`tools` 支持 YAML 数组**：需要动 `skills.rs:583-587` 的 `Scalar::Flow` 判据与 `:443-447` 的丢弃分支 —— 那会改变 skill 的既有诊断契约，必须单独评审。
- **角色清单的展示顺序**：现定「按名升序」（Tab 轮转与 `<available_agents>` 同序）；若要权重序，在 `RoleDef` 加 `order` 并改 `roles::scan` 的排序一处。

## 11. 相关文档

- [`context.md`](./context.md) — 现状、约束、6 条已澄清答复、3 项附加裁定
- [`review.md`](./review.md) — 本设计（v2）的审核报告：G1–G11 与本版 D12–D16 的对应
- [`../adr/0079-custom-agents-role-views-and-prefix-tail.md`](../adr/0079-custom-agents-role-views-and-prefix-tail.md) — 决策记录（决策 1–9；本版补 D12–D16，ADR 待同步）
- [`../arch/subagent/design.md`](../arch/subagent/design.md) — 子 agent 的既有设计（D14「能力 = 工具表」是本设计 D8 的来源）
- [`../design-final/subagent-explore.md`](../design-final/subagent-explore.md) — explore 的 as-built（9 元表、16 轮/300 s）
- [`../arch/task-latency-optimization/design.md`](../arch/task-latency-optimization/design.md) — §5 固定前缀分项实测的出处
