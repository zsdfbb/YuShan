# ADR-0079：自定义 Agent —— 一份定义、两个视图、前缀尾插

- 状态：proposed
- 日期：2026-11-05
- 设计：[`docs/arch/custom-agents/design.md`](../arch/custom-agents/design.md)
- 上下文：[`docs/arch/custom-agents/context.md`](../arch/custom-agents/context.md)

## 背景

用户要「让 YuShan 支持自定义 agent（不同的预定义），可以作为主 agent 切换，或者作为 subagent 被调用」。

今天只有两个硬编码角色：`SubagentMode::{General, Explore}`（`crates/ys-tool/src/subagent.rs:6-14`）。它们的全部差异是三处硬编码分支 —— 工具表过滤（`apps/coding-agent/src/subagent.rs:1189`）、提示串二选一（`:1206-1209`）、预算覆盖（`:1124-1136`）。主 agent 侧**没有任何角色概念**，且 `Agent` 不可变（`crates/ys-runtime/src/agent.rs:51-59`）⇒ 换角色只能整体重建。

## 决策

1. **定义 = 目录 + `AGENT.md`**（`.yushan/agents/<name>/AGENT.md`），两层根、项目级同名胜，frontmatter 复用 skill 的解析器。字段：`name`（仅显示）/ `description`（必填）/ `tools`（允许集，逗号分隔字符串）/ `model` / `effort` + 正文。
2. **一份定义、两个视图**：主 agent 视图 = 基础 11 元按允许集过滤 + 追加段恒在；子 agent 视图 = 基础 11 元按允许集过滤 + **永无追加段**（结构性不可递归）。`<project_context>` 与 `<available_agents>` 均由运行位置决定，不进定义。
3. **跨边界只传名字**：`SubagentMode::Custom(String)`；`SubagentRunner::spawn` 签名不变（`ys-tool` 不得依赖 `ys-model`）。
4. **切换 = 现算一份并整体换**：`factory.build_role(ws, Option<&RoleDef>)`，与 `/resume` 换树同一机械动作。
5. **角色正文尾插**：`cwd → head → <project_context> → <role> → <available_agents> → <available_skills>`，head 首句不动。
6. **角色清单进系统提示，绝不进 `ToolSpec`**。
7. **`role_model` / `role_effort` 与用户设置分格**：用户 `/model` `/effort` > 角色 > 配置。
8. **`general` / `explore` 是保留名，不可覆盖**。
9. **Tab 仅在输入框为空且不在回合中时轮转**（空输入时补全本就 no-op ⇒ 死键）。
10. **`SYSTEM.md` 短路只吃通用正文与 skill 段，`<role>` / `<available_agents>` 照常尾插**（否则角色指令整段消失，只剩 5 元工具表与一段无关指令 —— 静默矛盾）。
11. **用户显式 model 独立成格**：新增 `Config.user_model: Option<String>`（`/model` / `/login` 写、`/logout` 清、`/resume` 从 meta 恢复）⇒ 优先级真值可判：`user_model > role_model > config.model`。`effort` 用既有 `Option<EffortLevel>` 同规；`effective_effort_level` / `disable_thinking` 两份读者同源改。
12. **`--agent <name>` 是启动期入口**（三模式共用），压过 `--resume` meta 且不写回；未知角色启动期报错退出。无头路径（`-p` / `--json`）没有交互面，没有它就落空「可作主 agent」。
13. **`/new` · `/clear` 保留当前角色**（这两个分支今天就不调 `factory.build`）；要回 `general` 就 `/agent general`。
14. **追加段名清单是生产常量** `toolset::APPENDED_TOOL_NAMES`，`assembly.rs` 的 push 序列与角色校验同源读它。

## 理由

### 为什么一份定义两个视图（而非两份定义）

`docs/arch/subagent/design.md:647` 已裁定「**子 agent 的能力 = 创建时给它的工具表**」，并把「加第二个内置角色」判为「纯配置、不需要新机制」。⇒ 角色的身份就是那张表；主/子的差异（有无追加段、是否加载 project context、是否渲染 `<available_agents>`）全部由**运行位置**给出，定义里写不住也不需要写。若定义里分两段写，同一字段会出现两个真值且必然漂移。

### 为什么尾插而不是替换 head 首句

本仓**不发 `cache_control`** —— 缓存命中完全由 provider 按最长公共前缀自动匹配，适配器只**读回**读数（`adapters/model-openai-compatible/src/response.rs:39-52`）。system 在请求序列最前，所以：

| 位置 | 切换时保住的共享前缀 | 需重 prefill |
|---|---|---|
| 替换 head 首句 | ≈0.1 k token（只有 cwd 段） | 整个 system ≈11.8 k + 全历史 |
| **尾插（选中）** | ≈10.6 k token | system 尾段 ≈1.3 k + 全历史 |

差 ≈10.6 k token / 次切换。固定前缀分项见 `docs/arch/task-latency-optimization/design.md:39-42`（**实测**：工具表 2.55 k、`AGENTS.md` 6.78 k、skill 1.3 k、基础提示 1.2 k）。

⚠️ **必须坦白的边界**：尾插只省 system 自身那 10.6 k，**不省历史**。一次切换的真实成本仍是「尾段 + 全历史」。这正是「只在回合边界生效」+「Tab 是低频操作」这两条约束的成本正当性 —— **切换本身不便宜，便宜的是「每回合发送的前缀只有一份」**。

外部先例：`tmp/deepseek-harness` 把子专属指令走 runtime-context 贡献而非 system 段，注释原话是 *"so the deployment's system prompt stays uniform across parents and children"*（`docs/arch/subagent/design.md:93` 引用）—— 同一个结论，不同落点：它选择把差异移出 system，我们选择把差异移到 system 的尾部。

### 为什么角色清单不进 `ToolSpec`

| 方案 | 加一个角色时漂移的字节区间 | 是否动指纹锚 |
|---|---|---|
| **`<available_agents>` 尾段（选中）** | 尾段 ≈10.6 k 之后，只影响 roster + skills ≈1.4 k，且只在角色集合变化时 | 否 |
| `subagent_async` 的 `mode` 加 `enum` 角色名 | 该 spec 在追加段第 2 位（`toolset.rs:607`），前面 13 条工具 JSON ≈7.2 KB，**每次加角色都变** | **是，每次都变** ⇒ `fp_parent` 锚（`toolset.rs:653`）失去意义 |

### 为什么工具表现算不驻留（否决候选 D 的「面/计划二级预建」）

`Vec<Box<dyn Tool>>` 不可 `Clone`，而 `Agent` 要独占所有权。候选 D 主张预建 K 张面并缓存，但：

1. 切换时**仍需按面重建工具实例**（同一条不可 `Clone` 约束）⇒ 预建只省了 spec 序列化，没省构造（D 自己的 §5 第 1 条承认）。
2. 净收益 = 「11 次 `Box::new` + 1 次 `SearchBackends::detect`」。`detect` 只对 PATH 做 stat、不 spawn（`adapters/tools-basic/src/exec.rs:84-94`）⇒ **微秒级**。
3. 代价是新增两个类型（`FaceParts` / `RoleTable`）+ 一套按 fp 去重的面缓存，且 N 个角色面全不同时内存正比于 N。

⇒ 多两个类型 + 一套缓存换微秒级收益，否决。**但采纳 D 的两条子结论**：① 「同一份允许集构造两次逐字节相同」是现算可行的凭据（`toolset.rs:617-625` 已有此断言）；② 单次 `build_role` 内 `load_project_context` 只调一次，绝不按角色循环读 N 次。

### 为什么 role_model / role_effort 分格（否决候选 A 的同格写法）

候选 A 让角色直接写 `config.model` / `config.effort`，其 §5 自认代价「切角色会覆盖用户手设档位；切回 default 不自动还原」。这违反本仓纪律：状态行是**给用户看的真值**，静默覆盖用户显式选择属于「静默说谎」（与引入 `StopReason::Truncated` 拒绝把截断伪装成 `Completed` 同一条纪律）。⇒ 新增 `role_model` / `role_effort` 两字段，优先级 **用户 > 角色 > 配置**。

### 为什么 `tools` 用允许集（而非排除集）

我在探索阶段曾建议 `disallow-tools` 为默认形态（与 explore 的「排除集之外全进」一致），此处**改判**：

`reviewer` 写 `disallow-tools: write, edit`，将来新增 `patch` 工具 ⇒ reviewer **自动获得写能力**。这正是 Kimi issue #3128 的形态（`docs/arch/subagent/design.md:643`：「靠配置裁剪不如靠结构保证」）。`explore` 之所以能用排除语义，是因为它是**代码常量**而非用户配置。⇒ 用户侧一律允许集；缺省 = 全给（通用角色不必写 `tools`）。

### 为什么保留名不可覆盖

`explore` 的语义由三处共同保证且都有测试逐字钉住：工具表过滤（`subagent.rs:1189`）、提示的逐字契约（`prompt.rs:66-80`）、16 轮/300 s（`child_limits_for:1124`）。允许同名覆盖 = 允许关掉「explore 不能写」。

## 后果

**正面**

- 加角色 = 加目录，核心 crate 零改动（只有 `ys-protocol` / `ys-session` / `ys-tool` 各加一个加法式字段/变体）。
- 今天的行为逐字节不变：`general` 且无自定义角色时，系统提示与工具表 JSON 一字不改 ⇒ `fp_tools` / `fp_parent` 两个锚都不动。
- 未知角色在唯一一个 `roles::find` 处 fail-closed，四条路径（主切换 / Tab / 派发 / 恢复）共用。

**负面（如实记）**

- **切换不便宜**：一次切换 = system 尾段 + 全历史重 prefill（见上）。高频切换会显著抬高 token 成本，且 N 条缓存行会互相挤掉。
- **`tools` 不支持 YAML 数组**：迁移自 pi 的定义（`tools: [read, grep]`）会被拒。这是复用现有 frontmatter 解析器的直接代价（`skills.rs:583-587` 判裸 `[` 为流集合并丢弃）。
- **`SubagentMode` 由 `Copy` 降为 `Clone`**：约 20 处按值使用要改成按引用。
- **自定义角色作 subagent 没有收卷机制**：explore 的 16 轮/300 s 是内置专用（需求明确不做每角色预算）⇒ 会一路烧到父预算。
- **`RoleDef` 需要往 TUI 投影**：`ys-tui-coding` 不依赖 `ys-runtime`（编译器强制），照 `view.rs:92-103` 转 `SkillEntry` 的先例再开一个投影类型。

## 若将来要动

见 `design.md` §10：每角色预算 → `RoleDef` 加字段 + `child_limits_for` 读它；project-context 开关 → `build_system_prompt_with_tail` 加一个 `bool`；提前拦错名 → `ToolContext` 加 `agents` 挂载点（照 `subagent` / `summarizer` 先例）。

### 为什么 `SYSTEM.md` 短路不能吃掉角色段

`build_base_prompt` 命中 `.yushan/SYSTEM.md` 时整体 `return custom`（`prompt.rs:37-40`）—— 尾段若拼在它之前就会被短路吃掉：模型拿到「5 元工具表 + 一段无关命令」而角色指令整段消失。两者不矛盾（用户写 SYSTEM.md 是为了自己的通用指令，不是为了关掉角色），故尾段拼在短路之外。

### 为什么 `--agent` 是启动期入口而不是环境变量

`-p` / `--json` 没有交互面，不能敲 `/agent`；不加 `--agent` 就落空需求②。环境变量是隐式继承、把真值押在看不见的地方；`--agent` 是显式参数且能 fail-closed。

### 为什么 `/new` 不清角色

`/new` 想的是「重新开始对话」，不是「换个谁干活」；清角色已有 `/agent general` 一个口子，不该再有第二条。

## 相关

- 候选方案：A（最小复杂度，完整）、B（可扩展优先，**预算耗尽未完成**）、D（性能/前缀缓存优先，完整）
- 采纳 D：尾插论证、清单不进 schema、零漂移清单、`load_project_context` 只读一次
- 否决 D：面/计划二级预建（微秒级收益换两个类型 + 一套缓存）
- 否决 A：角色正文替换 head（≈10.6 k token / 次切换）、`role_model` 同格（静默覆盖用户选择）
