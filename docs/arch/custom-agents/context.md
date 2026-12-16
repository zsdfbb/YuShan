# 自定义 Agent（预定义角色，可作主 agent 切换 / 可作 subagent 被调用）— 架构上下文

> 产出：`/arch-explore`。用途：为「**让 YuShan 框架支持自定义 agent（支持不同的预定义），可以作为主 agent 进行切换，或者作为 subagent 被调用**」界定现状、约束与范围，供后续 `arch-design` 使用。
> 证据均带 `文件:行号`，对应本工作区 `master`（HEAD `9106f01`）。

---

## 概述

一句话：**今天的「角色」只有硬编码的两个枚举值（`SubagentMode::{General, Explore}`），既不能由用户定义，也不能当主 agent 用；而把它变成「可定义、双用」的活，绝大部分不在新增机制上 —— 在把三处已经各自长出来的装配路径收敛成一份「agent 规格」。**

结论先行（四条，按承重程度排）：

1. **派发侧已经有「换一张表 = 换一个角色」的成型先例，且设计文档明确留了这个口子**：`SubagentMode::Explore` 与 `General` 的全部差别只有三处 —— 工具表过滤、系统提示串、预算覆盖（`crates/ys-tool/src/subagent.rs:6-14`；`apps/coding-agent/src/subagent.rs:1189-1198` 的 `child_tools`、`:1206-1209` 的 prompt 二选一、`:1124-1136` 的 `child_limits_for`）。`docs/arch/subagent/design.md:647` 原话是「**子 agent 的能力 = 创建时给它的工具表** …… 将来若要只读子 agent，**不需要新机制** —— 只是换一张表」。**故「自定义角色被派发」本质是把这条硬编码分叉改成数据。**

2. **「当主 agent 用」今天完全没有接缝，但主 agent 的重建路径已经存在**：`Agent` 是不可变的装配产物（`crates/ys-runtime/src/agent.rs:51-59`：`loop_impl / registry / limits / cwd / workspace_root / approval / system_prompt`），切换只能**整体重建**。全仓唯一的生产重建点是 `apply_resumed_workspace`（`apps/coding-agent/src/app_loop.rs:1403`，`:1439` 调 `factory.build(&target_path)`），它在 `/resume` 换工作区时正是同时替换 `agent` + `subagent`（`:1440-1441`）。**「切主 agent」需要的机械动作与它一一对应**，缺的只是「换角色」这个维度的输入与持久化。

3. **装配接缝只有一处，但它被三条路径共享，且带两个硬锚点**：工具表唯一装配接缝是 `toolset::build_tools(workspace, web)`（`apps/coding-agent/src/toolset.rs:78`），签名零策略参数；生产构建点只有 `assembly::AgentFactory::build`（`apps/coding-agent/src/assembly.rs:120`，装配父表 + 子表 + explore 表）与派发期 `child_tools`（`apps/coding-agent/src/subagent.rs:1189`，每次派发**重建**一次）。两个硬锚点：
   - **前缀指纹**：`prefix_fingerprint_is_anchored_and_stable`（`apps/coding-agent/src/toolset.rs:559`，锚值 `:648` / `:653`）；基础表恒 11 元（`:563`）。
   - **子表 JSON 必须是父表 JSON 的字节前缀**（`apps/coding-agent/src/toolset.rs:648-661` 的断言，`assembly.rs:156-184` 的追加顺序契约）。
   ⇒ 任何「按角色换工具表」都必须做成**装配期预建的多张表**，绝不能改成「每次派发动态裁表」（`docs/TODO.md:84-86` 已经把这条写成落地约束）。

4. **最贵的一处不是工具表，是「身份 / 归属」四处分散且互不相干**：模型侧拿到的身份只有系统提示串（`build_system_prompt` / `build_explore_prompt`，`apps/coding-agent/src/prompt.rs:8`、`:82`），事件侧的身份只有 `Source`（`crates/ys-protocol/src/envelope.rs:13`，且 `Source::agent()` 是唯一构造，`:13-16`），会话侧的身份只有 `SessionMeta.model / provider / effort`（`crates/ys-session/src/meta.rs:33-40`，**无角色字段**），UI 侧只有 `CodingView` 的显示串。⇒ **「当前是哪个 agent」今天没有任何单一真值**，这是本需求最需要在设计阶段定形的一块。

---

## 现有架构

### 模块边界

```text
ys-core / ys-event / ys-protocol        （零 tokio：纯数据 + 纯 trait）
   ↑
ys-model / ys-tool / ys-session / ys-component
   ↑
ys-loop                                  （BasicLoop）
   ↑
ys-runtime                               （AgentBuilder + 无状态 Agent + AgentPorts）
   ↑
apps/coding-agent                        （接线器：装配工厂 + 三信道 + 两线程）
   └── ys-tui-coding                      （独立 crate，不依赖 ys-runtime）
```

**对本需求的硬约束**：`ys-tool` 不能依赖 `ys-model`（反向成环，`crates/ys-tool/src/subagent.rs:1` 的开篇注释已写死这条），也不能依赖 `ys-runtime`。⇒ **「角色定义」的载体不能是 `ys-tool` 里的富类型**（不能带 Model / Session / 工具表本身），只能像 `SubagentMode` 一样是**纯数据枚举/标识**，真正的装配留在 app 层。

### 核心抽象（与本需求相关的全部）

| 抽象 | 位置 | 形状 | 对本需求的意义 |
|---|---|---|---|
| `SubagentMode` | `crates/ys-tool/src/subagent.rs:6-14` | `enum { General, Explore }`，`Copy`、`Default = General` | **今天的「角色」就是它**；闭集、编译期固定、只在 `ys-tool` 层 |
| `SubagentRunner` trait | `crates/ys-tool/src/subagent.rs:32-54` | `spawn(prompt, label, model, mode, boundary) -> handle`；`send` / `live` | object-safe 窄接口；**`mode` 已是入参**，扩成「角色名」只改参数类型 |
| `SubagentOutcome` | `crates/ys-tool/src/subagent.rs:18-29` | `summary / artifact / stop_reason / diagnostic / usage` | 结果回传唯一通道 |
| `ToolContext` | `crates/ys-tool/src/context.rs:8-20` | `boundary / cwd / workspace_root / summarizer / subagent / tool_budget` | 派发能力的挂载点（`with_subagent`，`:45`） |
| `AgentPorts` | `crates/ys-runtime/src/agent.rs:13-31` | `model / session / events / boundary / subagent` | 一次 `run_turn` 的全部外部端口 |
| `Agent`（无状态不可变） | `crates/ys-runtime/src/agent.rs:51-59` | `loop_impl / registry / limits / cwd / workspace_root / approval / system_prompt` | **不可热改** ⇒ 换角色 = 重建 |
| `AgentFactory` | `apps/coding-agent/src/assembly.rs:22-47`、`:120` | 持有工作区无关的量，`build(&workspace) -> BuiltAgent` | **唯一装配接缝**；已持 `catalogue` / `limits` / `child_budget` / `subagents_dir` 等 |
| `BuiltAgent` | `apps/coding-agent/src/assembly.rs:50-65` | `agent / subagent / limits / hint / tool_specs` | 返回值即「一次完整装配」 |
| `SubagentSetup` | `apps/coding-agent/src/subagent.rs:804-823` | `child_prompt / explore_prompt / child_limits / child_budget / workspace / web / dir / model_cache / results / live / turn / handles` | 装配期冻结的派发输入 ⇒ **目前只够装两个角色** |
| `AppSubagentRunner` | `apps/coding-agent/src/subagent.rs:717-744` | 每回合构造一份（`make_runner`，`:889`） | 派发计数器天然 per-turn |
| `ChildTask` | `apps/coding-agent/src/subagent.rs:1169-1188` | 一次子执行的全部 owned 输入 | 角色选择在此折进 `child_tools` / prompt / budget 三处 |
| `Source` / `Envelope` | `crates/ys-protocol/src/envelope.rs:13-16`、`:47-52` | `Source(Arc<str>)`，唯一构造 `Source::agent()` | **身份缝**；子事件不进父流（ADR-0022），故今天只有单值 |
| `SessionMeta` | `crates/ys-session/src/meta.rs:22-52` | `provider / model / effort / workspace / …` | **无角色字段**；`workspace` 是「会话绑定可重建量」的现成先例（`:49-51`） |
| `Request`（UI→app） | `crates/ys-protocol/src/request.rs:10` | `SetModel / SetEffort / SetTheme / ResumeSession / …` 穷尽 `match`（`app_loop.rs:584`） | 主 agent 切换的请求通道；加变体是**编译期穷尽**，不会漏实现 |
| `Config.skills` / `Catalogue` | `apps/coding-agent/src/config.rs:214-219`、`skills.rs:80-89` | 启动期扫描一次、去重、按 command 升序 | **「用户自定义条目的发现 + 诊断 + 预算」已有完整先例** |
| `StateStore` / `AppState` | `apps/coding-agent/src/state.rs:7-14` | `last_active_provider / last_active_model / theme` | 跨会话「上次选的什么」的落点 |

### 关键数据流：今天的一次装配

```text
main.rs:2986  AgentFactory::new(web, catalogue, limits, child_budget, subagents_dir, todo, memory)
        │
        └─ factory.build(&workspace)                       assembly.rs:120
              ├─ toolset::build_tools(workspace, web)      → 基础 11 元表（子表）
              ├─ 子表 specs → build_system_prompt(…)       → child_prompt          (:129)
              ├─ 子表去 write/edit → build_explore_prompt(…) → explore_prompt      (:132-138)
              ├─ child_limits.fixed_prompt_tokens = 探索表值                        (:140-142)
              ├─ SubagentSetup::shared(child_prompt, …)                            (:143-154)
              ├─ 父表 = 基础表 + bash_bg + subagent_* + todo + remember             (:157-184)
              ├─ 父 specs → build_system_prompt(…)          → system_prompt         (:198)
              └─ build_agent(system_prompt, workspace, tools, limits)              (:204)
```

**观察**：一次 `build` 已经在**同时**产出三个角色的全部装配输入（父、general 子、explore 子），只是它们被写成了三处硬编码分支。**自定义 agent 在这条流水线上不是新阶段，而是把这三份「参数化」。**

### 关键数据流：今天的一次派发

```text
模型 → subagent_async{tool, prompt, description, model?, mode?}   subagent.rs:1715-1798
   → parse_subagent_mode(input)                                    subagent.rs:1688（闭集校验，非法值 fail-closed）
   → ctx.subagent?.spawn(prompt, label, model, mode, ctx.boundary)  ys-tool/src/subagent.rs:34
   → AppSubagentRunner::spawn                                      subagent.rs:929
        ├─ resolve_model(model)                                    :1075（按名 + 档位缓存）
        ├─ take_dispatch_slot() / subagent_handle(turn, n)          :1038
        ├─ child_limits_for(model, mode)                            :1124
        └─ child_task(...) → tokio::spawn { ChildTask::execute }    :956
             └─ child_tools(mode, …) + prompt 二选一 + AgentBuilder  :1189、:1206-1209
```

### 外部依赖

无新增依赖需求。「角色定义」若走文件（照 `SKILL.md` 先例）只需 `serde` / 现有 frontmatter 解析器（`apps/coding-agent/src/skills.rs:493` 的 `parse_frontmatter`，已能解析 `disable-model-invocation` / `user-invocable` 这类布尔键，`:402-413`）。

---

## 差距：今天缺哪几块

> 拆成 D1–D8，每条都要在设计阶段给取舍。★ = 不做决定就写不出代码。

### ★ D1 「角色」是什么形状，定义从哪来

候选（供 design 阶段评估，不下结论）：

| 候选 | 形状 | 先例 / 代价 |
|---|---|---|
| **a. 配置驱动（`config.json`）** | `agents: { name: { tools, prompt, model, limits } }` | 最小落点；但 `config.json` 今天是**扁平覆盖项**（`apps/coding-agent/src/config.rs:143-163` 的 `UserConfig`），且无多条目结构 |
| **b. 目录扫（`.yushan/agents/<name>/AGENT.md`）** | 照 `SKILL.md`：两层根、项目级胜、frontmatter + 正文 | **先例最完整**（`skills.rs:92-105` 的 `scan`、`config.rs:473` 的 `default_skill_roots`）；代价是多一套扫描 + 诊断 + 预算 + 测试 |
| **c. 纯内置（保持枚举，只加值）** | `enum { General, Explore, Plan, … }` | 零机制成本；但「自定义」这条用户诉求直接落空 |
| **d. 代码内注册（`AgentFactory` 构造时给闭集）** | `Vec<AgentSpec>` 由 app 组装 | 对第三方不可见；但**是 a/b 的实现形态**，不是替代 |

**关键约束**：`ys-tool` 里**不能**出现带工具表 / Model 的角色类型（依赖方向），故「角色」在核心层只能是一个**名字**（`Arc<str>` 或 interned id），富定义留在 app 层。`SubagentMode` 是否被「角色名」取代、还是保留为「内置别名」，是本需求的第一处设计分叉。

### ★ D2 主 agent 怎么切（切换的机械动作与生命周期）

今天的既有机制：

- `Agent` 不可变 ⇒ **整体重建**；唯一生产重建点 `apply_resumed_workspace`（`app_loop.rs:1403-1450`），它已演示「同时换 `agent` + `subagent` + `config.cwd` + `handle.record(…)`」的完整序列。
- 重建是**同步阻塞**的（`factory.build(&target_path)`），而它跑在回合边界（`app_loop.rs:1207-1220` 的 `Request::ResumeSession` 分支）。
- **重启期的重建粒度已经存在**：每次 `/new` / `/resume` 都会重走 `Wiring` + `factory.build`。

未定项：

1. 切换**何时生效** —— 只能在回合边界（与 `/model` 的「下一回合生效」同规，`capabilities::set_model` `apps/coding-agent/src/capabilities.rs:156`）。
2. 回合**中途**切（TUI 忙碌期 `/agent xxx`）是拒绝、排队、还是 `Steer`。
3. 切换后**历史怎么办** —— 同一 `Session` 继续追加（消息历史是角色无关的 `Message`，可行），还是新会话（Claude Code 的 subagent 语义是隔离）。
4. **切换是否持久化** —— 落到 `SessionMeta`（照 `workspace` 先例 `meta.rs:49-51`；`app_loop.rs:1298` 的写入点）还是 `AppState`（`state.rs:7-14`，跨会话「上次选的谁」）。**两者语义不同**：会话级 = 恢复时还原；用户级 = 新会话默认。
5. **`/resume` 与角色切换的正交性** —— `apply_resumed_workspace` 已经会整体重建 agent；若 meta 里带角色，同一函数就要同时装「工作区 + 角色」两个维度（`factory.build(workspace)` 的签名要带角色）。

### ★ D3 「一个角色影响哪些东西」—— 影响面的完备清单

今天 `Explore` 与 `General` 的差异只有 3 处，但真正的自定义角色会影响更多。按今天的代码逐项列出：

| 维度 | 今天怎么定 | 自定义时需要什么 |
|---|---|---|
| **工具表** | 基础 11 元；explore 去掉 `write`/`edit`（`subagent.rs:1189-1198`）；父表再追加（`assembly.rs:157-184`） | 按角色名给一张**预建表**；`build_tools` 需要策略参数（今天零参数，`toolset.rs:78`） |
| **系统提示** | `build_system_prompt`（父/子）与 `build_explore_prompt`（探索） | 第三份提示；`prompt.rs` 的两个函数是第一处要收敛的重复（`render_guidelines` 已被两者共用，`:195`） |
| **是否加载 `<project_context>`** | 父：加载（`prompt.rs:38-52`）；explore：**显式不加载**（`:82` 的文档注释 + `:207` 的 `load_project_context`） | 变成角色参数（约 6.8k token 的开关） |
| **skill 目录段** | 有 `read` 且目录非空才追加（`prompt.rs:47`、`:99`） | 随工具表自动派生 ⇒ 零额外工作 |
| **能力边界声明** | 按「表里有没有 `subagent_async`」派生（`prompt.rs:131-136`） | **同上，自动**；但注意 `apps/coding-agent/tests/e2e_skills.rs:32` 逐字钉住了子表的说法 |
| **模型** | 子：`model` 参数按名构造（`subagent.rs:1075`）；父：`config.model` | 父侧角色带默认模型 ⇒ 与 `/model` 的优先级要定 |
| **预算** | `child_limits_for`（`subagent.rs:1124-1136`）：explore 压到 16 轮 + 300s + 60s 宽限 | 父侧角色带 `max_rounds` / 墙钟 ⇒ 与 `resolve_limits`（`main.rs:1112`）的合并规则 |
| **自定义 prompt 短路** | `.yushan/SYSTEM.md` 存在即整体替换（`prompt.rs:254`） | 与「角色自带提示」冲突：谁优先 |
| **是否可再派发** | 结构上不可能（子表无派发工具） | **必须继续成立**：自定义角色若进子表，也不能带派发工具 |

### ★ D4 身份与归属（「当前是哪个 agent」的真值）

今天四处分散、且**没有一处是权威**：

| 位置 | 今天的内容 | 若加角色 |
|---|---|---|
| 模型看到 | 系统提示串 | 天然带上（提示里写明角色名） |
| 事件流 | `Source::agent()` 恒定（`envelope.rs:13`） | 子事件不进父流（ADR-0022），故**只在主 agent 切换时才有意义** |
| 会话 | `SessionMeta.model/provider/effort`（`meta.rs:33-40`） | 需要新键（`#[serde(default)]` ⇒ 向后兼容，照 `workspace` 先例 `:49-51`） |
| UI | `CodingView.model_label()` 等显示串 | 状态行显示当前角色 |
| 诊断日志 | `run_start` 的工具元数据（`assembly.rs:57-58`、`main.rs:3060` 附近） | 建议同源 |

**这是本需求最容易做成「五处各写一份、然后漂移」的地方** —— `prompt.rs:131-136` 的 `has_subagent` 派生与 `toolset.rs:563` 的「基础 11 元」断言都是前车之鉴（漂移已被测试逐字钉住才没出事）。

### ★ D5 派发接口怎么带角色

今天的入参形态（`subagent.rs:1722-1740`）：

```json
{ "description": …, "prompt": …, "model": …, "mode": "general" | "explore" }
```

**硬约束（已写在 `docs/TODO.md:84-86`）**：给 `subagent` 的 `ToolSpec` 加字段/改 enum 会**动前缀指纹锚**（`toolset.rs:648`）并改变 `subagent_async` 的 schema 字节。**但注意**：`subagent_async` 属**追加段**（`assembly.rs:173-175`，排在基础 11 元之后），它的 schema 变化**只动 `fp_parent`**（`toolset.rs:653`），不影响「子表是父表字节前缀」这条（前缀只覆盖基础表）。⇒ 改派发工具的 schema 是**允许的**，代价是一次显式的锚点更新 + 全部用户首轮缓存失效一轮。

未定项：

1. `mode` 扩成 `agent`（角色名）还是保留 `mode` 加 `agent`。
   - **风险（已知反例）**：`docs/arch/subagent/design.md:643` 记了 Kimi 的教训 —— **「靠配置 allowlist 裁剪工具表」不如「靠结构保证」可靠**（Kimi TS 侧改配置化后立刻漏成无界树，issue #3128）。⇒ 自定义角色若**默认带派发工具**就是同一个洞。
2. 模型怎么知道有哪些角色可用：进 `subagent_async` 的 description（静态）、还是新增一个 `agent_list` 只读工具（照 `subagent_list` 先例 `subagent.rs:979`，`ADR-0077`）、还是进系统提示。
3. **未知角色名必须 fail-closed**（照 `parse_subagent_mode` 的纪律 `subagent.rs:1688-1698`：静默回退会让调用方以为拿到了只读 agent、实际却有写权限）。

### ★ D6 装配工厂的签名与多表预建

`AgentFactory::build(&workspace)`（`assembly.rs:120`）今天返回 `BuiltAgent { agent, subagent, … }`，其中 `subagent` 内**已经冻结了两份** prompt 与一份 limits。要支持 N 个角色：

- `build` 需不需要带角色（`build(&workspace, agent_name)`）？
- `SubagentSetup`（`subagent.rs:804-823`）今天 `child_prompt` / `explore_prompt` 两个字段 → 改成一张按名字索引的表；
- `ChildTask`（`subagent.rs:1169-1188`）的 prompt / tools / limits 三处二选一 → 一次查表。
- **缓存影响**：`AgentFactory` 已持 `catalogue`（`assembly.rs:26`，工作区无关、启动期扫一次）；若角色定义也启动期扫一次，则与工作区切换（`/resume` 换树）**不冲突** —— 但**工具表**仍是按工作区建的（`build_tools(workspace, …)`），故角色 × 工作区 = 表数 × 树数。需要定是**每次 build 重建全部角色表**（简单、成本 = N × 11 元的构造）还是**缓存**（复杂、要处理工作区失效）。

### D7 UI 面（成本最低、但决定可发现性）

- 命令表集中在 `crates/ys-tui-coding/src/commands.rs`（`parse` `:206`，`command_list_text` `:726`，帮助段落由命令表生成 `apps/coding-agent/src/help.rs:60-73`）。加 `/agent` 需同步：命令表、`Action`、`Request` 变体、`app_loop` 的穷尽 `match`（`app_loop.rs:584`）。
- **`ys-tui-coding` 不依赖 `ys-runtime`（编译器强制）** ⇒ 角色列表只能经 `Outbound` / `CodingView` 送给 UI，不能在 UI 侧读配置文件。
- 状态行（`status.rs`、`commands.rs:836-844` 的 `/status`）是否显示当前角色。

### D8 与既有机制的交叉

| 交叉项 | 现状 | 需要裁定 |
|---|---|---|
| `/effort` / `/model` | 会话级覆盖，随 `meta` 持久化（`meta.rs:38-40`）；`/effort` **只重建主模型**（`subagent.rs:713` 的注释） | 角色自带 model/effort 时，会话级覆盖谁优先 |
| 压缩 | 每角色一份 `fixed_prompt_tokens`（`assembly.rs:140-142` 已为 explore 单独算） | N 个角色 ⇒ N 份；`RunLimits` 是 `#[non_exhaustive]`，字段只能逐个赋值（`main.rs:1112`） |
| usage 上卷 | 子 usage 累进 `TurnStats`（`subagent.rs:134-188` 的 `UsageTotals`） | 角色维度归因是否需要（照 `/model` 的 `model_changed` 先例 `app_loop.rs:1204`） |
| `subagent_list` / `subagent_send` 的 label | handle `sa{turn}.{n}` + 模型给的主题（`subagent.rs:1038`、`:949-950`） | 是否在 label 里带角色名 |
| 后台子 agent 跨重建 | `PendingResults` / `LiveSubagents` / `SubagentHandles` **进程级**共享（`assembly.rs:33-38`） | 主 agent 切换 ≠ 进程重启 ⇒ 在跑的子 agent 必须继续送达（现机制已满足，但**要加测试**） |
| 会话恢复 | `apply_resumed_workspace`（`app_loop.rs:1403`）四情形 | 加角色后变成「工作区 × 角色」九情形（含角色已不存在） |

---

## 约束

- **技术**
  - 依赖方向单向且 `ys-core` / `ys-event` / `ys-protocol` 零 tokio；`ys-tool` 不得依赖 `ys-model`（成环）或 `ys-runtime`。⇒ **角色定义的核心层类型只能是纯数据标识**。
  - **前缀指纹两个锚点**（`toolset.rs:648` / `:653`）+ **子表是父表字节前缀**（`toolset.rs:648-661`）⇒ 角色化必须是「装配期多张预建表」，不能动态裁表。
  - `Agent` 不可变 ⇒ 切主 agent = 整体重建；唯一现成重建点是 `apply_resumed_workspace`。
  - 注释一行上限、禁历史叙事；设计理由落 `docs/adr/`。
- **性能**
  - 每个角色的系统提示是**独立的每轮固定开销**（父表 ≈ 9k 当量已有 `fixed_cost_note` 提示；AGENTS.md ≈ 6.8k）。⇒ 角色数量直接乘前缀成本，且各自独立参与压缩。
  - 一次 `build` 的成本 = 每个角色一张表 + 一份提示 + 一份 `fixed_prompt_tokens` 估算 ⇒ 角色多时启动/重建变慢（今天的 `build` 已在同步路径上，见 `app_loop.rs:1439`）。
  - 缓存命中依赖前缀稳定 ⇒ **角色表必须构造期确定、逐字节稳定**（`toolset.rs:617-624` 的「两次构造必须逐字节相同」断言是模板）。
- **演进**
  - `SessionMeta` / `Request` / `Config` 都是**加法式**（`#[serde(default)]`、穷尽 `match` 会在编译期提醒）。
  - 旧会话（无角色键）必须可恢复 ⇒ 默认角色 = 今天的行为，逐字节不变。
  - `docs/TODO.md:72-88` 的 A3 条目正是本需求的前身，其落地约束（`build_tools` 要策略参数、不可做成动态裁表）必须继承。
- **组织**
  - 单仓、单人主导，测试入口固定（`./scripts/par-test.sh`）；每次动 prompt / toolset 都要同步：锚点、`EXPECTED_ORDER_FOR_TESTS`（`toolset.rs:119`）、`e2e_skills.rs:32` 的逐字断言、`prompt.rs:986` 的能力边界测试。

---

## 已澄清（本轮问答）

| # | 问题 | 答复 | 设计后果 |
|---|---|---|---|
| **①** | 定义载体 | **文件** | **D1 定**：照 `.yushan/agents/` 两层根（`<cwd>/.yushan/agents` 项目级 → `<home>/.yushan/agents` 用户级，同名项目级胜），frontmatter 解析复用 [`parse_frontmatter`](`apps/coding-agent/src/skills.rs:493`) 的先例。启动期**扫一次**（与 `catalogue` 同寿命，`assembly.rs:26`），诊断不阻断启动（照 `load_skills`，`config.rs:499`） |
| **②** | 能力维度 | **最小 + `model` + `effort`** | 「最小」= 名字 + 一句话描述 + 系统提示正文 + 工具表（含过滤名单）。**不带**轮数 / 墙钟预算（`child_limits_for` 的 explore 分支 `subagent.rs:1124` 保持内置专用）；**不带** `<project_context>` 开关（由运行位置决定，见 Q7）。`model` / `effort` 各新增一条通道 —— 见下文 **B** |
| **③** | 主 agent 切换的生效点 | **只在回合边界生效** | 与 `/model` 同规。这条**不需要新机制**：`request_rx` 本来就只在回合之间被读（`app_loop.rs:303` 的 `select!` 位于回合之间的循环里）。要定的只剩「忙碌期按下的动作怎么处置」—— 见 **Q3b** |
| **④** | 定义的文件形态 | **目录形态** | `.yushan/agents/<name>/AGENT.md`，两层根、项目级同名胜。判据与 [`skills.rs:145-149`](`apps/coding-agent/src/skills.rs:145`) 同构（「含 `AGENT.md` 的目录才是角色」⇒ 未来可带 `references/`，`.md` 散文件天然被忽略） |
| **⑤** | 切换时的历史 | **沿用当前会话** | 消息历史是角色无关的 `Message`；不换 `Session` ⇒ 不碰 `Wiring` / `SessionResumed` / 回放，切换代价只剩一次 `factory.build` |
| **⑥** | 切换入口 | **Tab 键切换 + 一条命令切换，已定方案 A** | `/agent [name]` 是唯一真入口（无参开 `PromptKind::PickAgent` 浮层、有参直发）；**Tab 仅在输入框为空时轮转到下一个角色**（空输入时补全本就 no-op，`events.rs:474-478` 处是死键，占它零语义损失；既有 9 条 Tab 测试断言不必改）。三条配套硬要求：状态行必须显示当前角色（`draw.rs:924-975`，紧跟 `[goal]` 后、`model` 前）、`is_turning` 时不轮转只排队、`CodingView` 加 `agent: Option<String>`（6 处构造点，`view.rs:256`） |

### 由 ①② 直接推出的两条形状约束

1. **角色定义只能由 app 层解析**：`ys-tool` 不得依赖 `ys-model` / `ys-runtime`（`crates/ys-tool/src/subagent.rs:1`），故核心层跨边界的「角色」只能是一个**名字**；富定义（提示正文 / 工具名单 / model / effort）留在 `apps/coding-agent`。`SubagentMode` 是保留还是被名字取代，是 design 阶段的第一处分叉。
2. **`effort` 是唯一需要新增机制的一项**（①②③ 的其余部分都是参数化）。详见下文 **B**。

---

## 需求范围

### 范围内（按用户原话 + 本轮答复）

- **可定义多个 agent（预定义）** —— 文件形态，字段 = 名字 + 描述 + 系统提示正文 + 工具表 + `model` + `effort`。
- **可作主 agent 切换** —— 交互期可切，**回合边界生效**，切完后续回合用新角色；会话可恢复。
- **可作 subagent 被调用** —— 派发时按名字指定角色；未知名字 fail-closed。

### 范围外（明确不做的，除非澄清推翻）

- 角色自嵌套 / 深度 > 1（结构上仍不可能：子表无派发工具）。
- 沙箱 / 权限 / 审批（本仓不做安全，见 `AGENTS.md`）。
- 动态插件式热加载（第一版不支持热插拔）。
- `per-turn-model-switch` 的「声明式形态」（B1/B2/B3）不随本需求做。
- 按任务类型**动态**裁剪工具表（`docs/arch/subagent/design.md:835` 判为 R > 5 才回本，且破前缀）。

### 关键场景

1. **定义并派发**：用户在工作区放一个角色定义 → 主 agent 派发 `subagent_async{agent:"reviewer", prompt:…}` → 子 agent 用该角色的提示 / 工具 / model / effort 跑 → 回传摘要 + usage。
2. **切换主 agent**：TUI 里 `/agent reviewer`（或输入框为空时按 Tab 轮转）→ **本回合结束后的下一个回合**起用 reviewer 的提示 / 工具 / model / effort → 状态行显示 → 会话落盘 → `--resume` 后仍是 reviewer。
3. **切换后仍在跑的子 agent**：切主 agent 时后台有子 agent 在跑 → 它完成后结果仍送达新主 agent（跨重建共享表已具备，需补测试锚）。
4. **恢复到一个已删除的角色**：`--resume` 一个 meta 指向不存在角色的会话 → 明确提示并回退默认角色（不得静默）。
5. **忙碌期敲 `/agent`**：`is_turning == true` 时 → 排队 + 当场一行提示（见 Q3b 建议）。
6. **无头路径换角色**：`-p` / `--json` 没有交互面，只能 `--agent <name>` 启动（见 Q13）。
7. **切角色后继续同一会话**：历史里存在旧角色回合的 `tool_use` / `tool_result`（含新角色工具表里没有的工具）→ 下一回合仍能正常发出请求（历史只当上下文，不重放；需一条回归测试钉住）。

### 异常 / 边界场景

- 角色名的非法字符（照 skill 目录名的「不能当 `/` 命令名」处理，`skills.rs:107-110`）。
- 工具名写错（角色定义里的 `tools: [...]` 引用不存在的工具）—— 静默丢弃还是启动期报错？`skills.rs` 的先例是**产诊断不阻断**。
- 角色定义文件坏（frontmatter 非法 / 缺键）。
- 同名角色两层根冲突（照 `skills.rs:103` 的 `shadow_diagnostics`）。
- **TUI 侧的类型不能共用**：`ys-tui-coding` 不依赖 app crate，它已自带一份投影类型（`crates/ys-tui-coding/src/view.rs:15-27` 的 `SkillEntry`，字段是 command/label/description 的子集），由 `apps/coding-agent/src/view.rs:92-103` 逐字段转过去。角色清单必须照此**再开一份投影**（`AgentEntry` 之类），否则会破「`ys-tui-coding` 不认识 `ys-runtime`」这条编译器强制的边界。
- **`fixed_cost_note` 可直接复用**：`apps/coding-agent/src/main.rs:1135-1146` 的「每轮固定开销已达压缩触发点」判定对每个角色各算一份即可（它读的就是 `RunLimits.fixed_prompt_tokens`），不需要新机制。
- **文档同步点**：`apps/coding-agent/README.md:235-245`（环境变量表）、`:252-265`（`~/.yushan/` 目录树）；AGENTS.md 里「skills 没有任何环境变量」那条声明需要补一句角色是否同样无 env。
- 角色定义里出现派发工具 ⇒ 必须被拒（否则破「结构上不可递归」）。
- 正在跑回合时切换角色。
- 角色数量为 0 / 只有内置那一个 ⇒ 行为必须与今天逐字节一致。

---

## 待确认的建议（Q3b / Q4–Q8 / Q12 + 三项附加裁定）

> 以下是**我的建议 + 理由**，未答复即按建议推进。每条都标了「不定会怎样」，便于判断优先级。

### Q3b 忙碌期按下的 `/agent` 怎么处置 —— 建议「排队 + 当场一行提示」

照 `/clear` 的现成先例（`crates/ys-tui-coding/src/events.rs:628-634`：**照常投出**，不当场生效，当场补一行「已请求…将在本回合结束后执行…」）。理由：`send_request` 是阻塞投递（`events.rs:685`），排队零成本；直接拒绝会让用户重敲。

> 不定会怎样：`/agent` 落在「忙碌期静默丢弃」的分支里 —— 用户以为切了、实际没切，属于本仓明确拒绝的那类静默降级。

### Q4 当前角色的持久化 —— 建议只落 `SessionMeta`，`AppState` 不加

- `SessionMeta.agent: Option<String>`，`#[serde(default)]`，`None` = 默认角色（= 今天行为逐字节不变），照 `workspace` 的先例（`crates/ys-session/src/meta.rs:49-51`）。- 写入点与 `workspace` 同一处（`apps/coding-agent/src/app_loop.rs:1298` 附近），读取点复用 `apply_resumed_workspace`（`:1403`）—— 它已经是「按 meta 整体重建 agent」的唯一生产落点。
- **`AppState` 不加角色**（`state.rs:7-14`）：`last_active_model` 是「上次活动的模型」这种展示性记忆，再加一个角色会和 meta 形成**双真值**，而 `/resume` 的还原语义必须以会话为准。

> 不定会怎样：角色与工作区两套还原逻辑分家，`--resume` 后 agent 与 meta 不一致。

### Q5 派发接口 —— 建议 `agent` 字段（无 enum）+ 角色清单进系统提示，`mode` 留一版别名

三条判断：

1. **`enum` 必须放弃**。自定义角色名无法静态枚举进 JSON schema ⇒ `"type": "string"`。这本身要更新 `fp_parent` 锚（`toolset.rs:653`），但**不影响**「子表 JSON 是父表字节前缀」——`subagent_async` 属追加段（`assembly.rs:173-175`），前缀只覆盖基础 11 元。
2. **角色清单绝不能写进 `ToolSpec`**。`ToolSpec` 序列化进 tools JSON，是每轮请求的缓存前缀（`toolset.rs:576-615` 的父子前缀合同 + 两个指纹锚）。若把动态角色列表塞进 `subagent_async` 的 description，**每新增一个角色都会平移所有用户的 tools 前缀**并迫使改锚点。⇒ 清单放系统提示的 `<available_agents>` 段（照 `<available_skills>` 形态，`prompt.rs:131`），ToolSpec 只留静态文案「用 `agent` 字段按名字选，可用清单见系统提示」。
3. **`mode` 保留为兼容别名**（读一次、折算成 `agent`），因为旧提示 / 旧会话里模型仍会发 `mode`；`parse_subagent_mode`（`subagent.rs:1688`）的 fail-closed 纪律照旧（未知名 ⇒ `InvalidInput`，绝不静默回退 `general`）。

> 不定会怎样：清单进 ToolSpec 的话，本需求会变成「每加一个角色就让所有用户缓存失效一次」。

### Q6 内置两角色 —— 建议变预定义，但**保留名不可被覆盖**

`general` / `explore` 出现在用户定义里 ⇒ 启动期诊断 + **跳过该定义**（不报错、不阻断）。理由：`explore` 的语义由三处共同保证 —— 工具表过滤（`subagent.rs:1189`）、提示的逐字契约（`prompt.rs:66-80`）、预算（`child_limits_for` `:1124`），且都有测试钉住。允许同名覆盖 = 允许关掉「explore 不能写」。`docs/arch/subagent/design.md:643` 记的 Kimi 反例（配置化 allowlist 立刻漏成无界树，issue #3128）正是这条的代价。

### Q7 一份定义双用 —— 建议「一份定义 + 运行位置决定差异」，定义里不写视图

| 定义字段 | 语义 |
|---|---|
| `name`（显示名）/ `description`（给模型的一句话） | 目录段与其他角色清单用 |
| 正文 | 系统提示主体（角色行 + 输出契约由它承担） |
| `disallow-tools` **或** `tools`（互斥） | 工具表过滤（见附加裁定 **A**） |
| `model` / `effort` | 可选；优先级见附加裁定 **B** |

两个「视图」由**运行位置**给出，定义里不写：

- **主 agent 视图** = 基础 11 元按定义过滤 + **追加段恒在**（`bash_bg` / `subagent_*` / `todo` / `remember`，`assembly.rs:157-184`）。
- **子 agent 视图** = 基础 11 元按定义过滤 + **永无追加段** ⇒ 结构性不可递归（`docs/TODO.md:84-86` 的约束照旧）。
- **`<project_context>`**：主 agent 加载、子 agent 不加载（今天的 explore 已如此，`prompt.rs:82`）。由位置决定，不进定义。
- 定义里出现 `subagent_async` / `todo` 等追加段名 ⇒ 启动期诊断并丢弃（守住结构性不可递归）。

> ⚠️ 记账：主 agent 的「追加段恒在」意味着自定义主 agent **卸不掉** `todo` / `remember`。若用户要收敛到这个粒度，那是另一个需求（`toolset.rs:78` 的 `build_tools` 零策略参数就是这条边界的现状）。

### Q8 落地顺序 —— 建议先「自定义派发」，后「切主 agent」

| | 改动面 |
|---|---|
| **先：自定义派发** | `SubagentSetup` 的两个 prompt 字段 → 一张表（`subagent.rs:804`）、`ChildTask` 三处二选一 → 查表（`:1169`）、`assembly::build` 产出 N 份（`assembly.rs:126-154`）、`subagent_async` schema + `parse_*` |
| **后：切主 agent** | `SessionMeta` 新键、`Request` 新变体 + 穷尽 `match`（`app_loop.rs:584`）、`apply_resumed_workspace` 四情形 → 含角色维度、TUI 命令表（`commands.rs:206`）+ `/help` 生成段（`help.rs:60`）+ 状态行 |

后者复用的正是前者建立起来的「角色 → 表 + 提示 + 预算」转换 ⇒ 顺序自然，且派发侧不碰会话协议与 TUI。

---

### Q12 切换入口 —— 已定方案 A（2026-11 用户裁定）

先说硬事实（三条，都已在代码里）：

1. **Tab 已被补全占用**：`KeyCode::Tab` 的唯一处理是「输入以 `/` 开头时开补全浮层」（`events.rs:474-478`），且**浮层内 Tab 是接受键**（`events.rs:504`）。键位表里的 Tab 也写着补全（`commands.rs:551-556`），`/help` 与 `/keybind` 都从这张表生成（`commands.rs:441-490`）。
2. **Tab 无法区分正／反**：crossterm 的普通终端只发出 `KeyCode::Tab`，`Shift+Tab` 要键盘增强协议才会成为 `BackTab`（本仓**未处理** `BackTab`：全仓零命中）。⇒ 单向轮转，两级以上就得连按。
3. **测试面不小**：Tab 现有行为有 9 条测试直接钉住（`events.rs:2662-2799`、`:3130`），改它等于改一批既有契约。

因此**已裁定方案 A**（下表保留以便追溯为何不选 B/C）：

| 方案 | 形态 | 代价 |
|---|---|---|
| **A（已选）** | `/agent [name]` 是唯一真入口（无参开 `PromptKind::PickAgent` 浮层，有参直发）；Tab 仅在**输入框为空**时**轮转到下一个角色** | 要在 `handle_key` 的 Tab 分支加一条前置判据（`input.text.is_empty() && !is_turning`），既有 9 条测试只需新增「空输入 Tab」用例，**不改它们的断言** |
| B | 只用命令，不占 Tab | 最安全，但没有你要的快捷键 |
| C | Tab 全局轮转，补全改成别的键 | 会动 `events.rs:2671-2684` 的「Tab 不该开时必须安静」契约 + 补全的直觉键 |

**A 的三条理由**：① 输入框空时补全本来就 **no-op**（`completion::open_with_skills` 要求 `/` 开头 ⇒ 空输入必无命中），故此处 Tab **当前是死键**，占它零语义损失；② 它天然满足「只在回合边界生效」（空输入 + 忙碌期就不轮转，或轮转只改 UI 侧待生效值）；③ 命令与快捷键共存，符合你要的两者都要。

⚠️ **两条 A 必须消掉的隐患**：

- **状态行必须显示当前角色**。Tab 是盲轮转，看不到「现在是哪个角色」就等于没切。落点：`status_text` 的段序固定（`draw.rs:924-975`），角色段建议紧跟 `[goal]` 之后、`model` 之前 —— 因为**角色自带 model 时它会改变 model 段**，两者相邻才读得通。
- **`is_turning` 时不能轮转**（否则 UI 显示已切、app 还在旧角色上跑一回合，成了双真值）。建议与 Q3b 一致：忙碌期按下 ⇒ transcript 一行「已排队，本回合结束后切换」，不轮转视图。
- **`CodingView` 要加字段** —— 它有 6 处构造点（`apps/coding-agent/src/view.rs`、`app_loop.rs`、`crates/ys-tui-coding/src/{view,commands,prompter,draw}.rs`），且 `for_test` 里逐字段手写（`view.rs:256`）；照 `panel` / `effort` 的加法式先例加一个 `agent: Option<String>` 即可（`None` = 默认角色）。

---

## 三项附加裁定（未问过，但不定写不出代码）

### A. 工具名单方向 —— 建议 `disallow-tools` 为默认形态

与现 explore 实现一致（`assembly.rs:131-136` 的注释：**排除集之外全进** ⇒ 新增工具默认进 explore）。理由是「新增工具自动获得」比「新增工具默认被所有角色排除」更符合预期。需要严格收敛的角色可写 `tools`（白名单）。两者同时写 ⇒ 诊断 + 只用 `tools`。派发工具名恒被拒。

### B. `effort` 的通道缺口 —— 本需求唯一需要新机制的一项

| 侧 | 现状 | 缺什么 |
|---|---|---|
| 子 | `Config::build_model_for(name)`（`config.rs:529`）**无 effort 入参**；`model_factory_for` 从全局 `effective_reasoning_effort()` 取（`main.rs:2912-2921`） | 「角色 effort」这条输入。**缓存形状已就位**：`SubagentModelCache` 的键就是 `(模型名, Option<String> 档位)`（`subagent.rs:714`），注释写明「结果含旧档位实例的风险由键承担」 |
| 主 | `Config::build_model()`（`config.rs:516`）同样无参；主模型的 effort 来自 `cfg.effective_reasoning_effort()` | 切角色 ⇒ 必须**重建 model**（照 `capabilities::set_effort` 的做法） |

建议：新增 `build_model_with(model, effort)`（或给 `build_model_for` 加一个 effort 参数），优先级 **会话 `/effort` > 角色 `effort` > `config.json` / env**。`/effort` 必须能压过角色，否则用户失去逃生口。`model` 同构：**会话 `/model` > 角色 `model` > 配置**。

### C. 切换主 agent 时正在跑的子 agent —— 机制已具备，缺测试锚

`PendingResults` / `LiveSubagents` / `SubagentHandles` 是**进程级**共享（`assembly.rs:33-38`），故切换不会丢结果；但 `SubagentSetup` 会被整体替换（`app_loop.rs:1440`）⇒ 需一条测试：切角色期间完成的子 agent 结果必须送达新 setup。

---

## 未澄清问题（待用户确认，仅有建议、无默认值）

- [ ] **Q9 角色的 `name` 从哪来**：目录名既是 `/agent` 的参数又是派发时的 `agent` 值（照 skill：`command` 来自目录名，`frontmatter.name` 仅显示，`skills.rs:47-51`）。要不要允许 frontmatter 里再起一个别名（不建议 —— 两个键会漂移）。
- [ ] **Q10 角色是否也进 `/` 命令面**：`/agent <name>` 之外，是否要像 skill 那样把角色做成可敲的 `/reviewer`？（不建议 —— 角色是「换谁在干活」，不是「展开一段正文」，混进 skill 命令面会让 `/` 浮层出现两类含义不同的条目）
- [ ] **Q13 `--agent` 启动参数是否需要**：现在 `-p` / `--json` 两种无头路径**没有交互式切换的可能**，它们要换角色只能靠启动参数或 `YUSHAN_AGENT` 环境变量。〔建议：加 `--agent <name>`（无头路径必需），交互式路径也可用（等价于开局先切一次）。注意它会与 `--resume` 的 meta 角色冲突，需定优先级 —— 建议 `--agent` 压过 meta，但**不写回** meta，只在本次进程内存生效〕
- [ ] **Q14 角色自带的 `model` 与 `/model` 的交互面**：切到自带 model 的角色后，`/status` 的 model 行、`/model` 无参浮层的「当前项」高亮、`AppState.last_active_model` 三者都要跟着变吗？〔建议：`/status` 显示角色自带值（后面标 `(from agent)`），`/model` 浮层高亮跟着变，`AppState` 不写（那是用户显式选择的历史）〕
- [ ] **Q11 主 agent 切换时的历史语义**：已定为「回合边界生效」，但**沿用当前会话历史**还是**开新会话**仍未定。〔建议：沿用 —— `Message` 历史与角色无关，且新会话会让用户丢掉上下文；风险是旧回合里含有与新角色工具表不匹配的 `tool_use` 记录，需确认 `BasicLoop` 是否会回放它们（我认为不会：历史里的工具调用不重放，只是上下文）〕

---

## 后续建议

- 建议用 `arch-design` 做方案设计：至少产出 **(a) 定义载体与解析**、**(b) 装配工厂多角色形态**、**(c) 主 agent 切换与身份真值** 三个决策点的候选对比。
- 建议用 `prototype` 验证一个假设：**「父表 + N 张角色子表」的预建成本与启动耗时**（角色数 × 11 元表的构造 + 提示构建 + token 估算），以及角色数量对 `fixed_cost_note` 的影响。
- 建议在动手前补一条**回归锚**：今天「只有内置两个角色」时，父表 / 子表 / 两份提示的指纹必须逐字节不变（照 `toolset.rs:648-661` 的写法），否则本需求会静默改掉所有既有用户的前缀缓存。
- 建议 `arch-design` 把三个决策点的候选写成对比矩阵：**(a)** 角色承载（`SubagentMode` 扩展 / 独立 `AgentSpec` / 二者并存）、**(b)** `SubagentSetup` 单表 vs 按名索引的 `HashMap<String, AgentPlan>`、**(c)** 主 agent 切换是「重建整个 `BuiltAgent`」还是「只换 `Agent` 里的三样（prompt / registry / limits）」（后者需要 `Agent` 可变或提供 `rebuild` 入口，而它今天是不可变的，`ys-runtime/src/agent.rs:51`）。
- 建议顺带确认一条**性能上限**：角色数 × 每角色一次 `build_tools` + 一次提示构建 + 一次 `fixed_prompt_tokens` 估算，全在 `factory.build` 的**同步**路径上（`app_loop.rs:1439` 在回合之间调它）。先量 5 / 10 / 20 个角色的启动与重建耗时，再定要不要缓存或惰性构建。
