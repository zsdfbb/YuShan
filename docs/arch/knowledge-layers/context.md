# 知识分层与自学习 — 架构上下文

> 性质：**现状与约束的探索文档**（arch-explore 产物），不是设计。
> 上游设计：同目录 [`design.md`](design.md)（proposed，顶层设计，覆盖五层模型 / 写入门槛 / 触发 / 存储 / 用法）。
> 对应台账：`docs/TODO.md`「自学习回路（知识分层）」。
> 日期：2026-12-25 ｜ 基线：`master`（核实于 7399195）。

## 概述

`design.md` 已定五层知识（L0 产品层 / L1 人写约定 / L2 记忆 / L3 技能 / L4 会话状态）的坐标系，
但按该文 §10，三个可写落点里只有**项目级记忆**通了。本次开发要补齐该文列出的**五处缺口**，
并在最小闭环上落地（已定先做 `USER.md` 一个 `Layer` 变体 + `remember` 必填 `scope` 参数，不动既有语义）。

## 现有架构

### 模块边界

| 关注点 | 落点 | 现状 |
|---|---|---|
| 记忆真值与写入 | `adapters/tools-memory/`（`store.rs` / `tool.rs` / `render.rs` / `entry.rs` / `plugin.rs`） | 两层（项目级 + 用户级）都是 `<root>/MEMORY.md`，共用一套行格式与配额 |
| 记忆注入 | `apps/ys-agent/src/memory_inject.rs` + `app_loop.rs:830`（TUI）+ `main.rs:759`（`-p` / `--json`） | 回合边界判据纯函数，`Role::Harness` 追加到 `messages` 尾部 |
| 人的约定（L1） | `apps/ys-agent/src/prompt.rs:331 load_project_context` | 名单封闭：`AGENTS.override.md` / `AGENTS.md` / `YUSHAN.md`，逐级全收 + `~/.yushan/AGENTS.md` 置首 |
| 系统提示装配 | `apps/ys-agent/src/prompt.rs:120 build_base_blocks` / `:45 build_system_prompt_with_tail` | 段序 `cwd → head → <project_context> → <role> → <available_agents> → <available_skills>` |
| 技能（L3） | `apps/ys-agent/src/skills.rs`（`scan` / `catalogue` / `load_body` / `expand_invocation`） | 只读；`main.rs:3600` 启动时扫一次，写入 `Config.skills` |
| 装配 | `apps/ys-agent/src/assembly.rs:249 build_role_with_plugins` | 每次按 workspace 重算工具表、重读记忆根（`memory.reopen`）、重建系统提示 |
| 会话状态（L4） | `apps/ys-agent/src/todo_inject.rs` + `ys-tools-todo` | 已在；不在本次范围 |
| 跨回合推进 | `apps/ys-agent/src/turn_advance.rs` / `post_turn.rs` / `app_loop.rs:1390 follow_up_chain` | 已有「回合之外再起一个回合」的机制（goal / git HEAD 变化触发） |

### 核心抽象

- `MemoryStore`（`adapters/tools-memory/src/store.rs:181`）：磁盘为真值、内存镜像；`write_gate` → `inner` 两把锁；
  六道护栏（`is_valid_id` / `MAX_TEXT_BYTES = 160` / `MAX_ENTRIES = 24` / `MAX_BLOCK_BYTES = 4096` / 原子重写 / 拒绝而非截断）。
- `Layer`（同文件 `:142`）：**只有两个变体** `Project`（`roots[0]`）与 `User`（`roots[1]`），索引即层号。
- `MemoryReject`（`:29`）：每一条都是模型可见文案，`message()` 逐字表。
- `RememberTool`（`tool.rs:13`）：三个动作闭集 `add` / `revise` / `retire`；入参 `{action, id, text}`。
- `index_block_with_path`（`render.rs:25`）：≤4 KB 派生块，首行带 `fnv1a:xxxxxxxx` 哈希，供 `should_inject` 判稳态。
- `Config::memory_roots`（`apps/ys-agent/src/config.rs:752`）：`[<cwd>/.yushan/memory, <home>/.yushan/memory]`。
- `Config::default_skill_roots`（`:726`）：`[<cwd>/.yushan/skills, <home>/.yushan/skills]`，`roots[0]` = 项目级。
- `Catalogue`（`skills.rs:80`）：`lines`（进系统提示的那段文本）+ `entries`（全量，供 `/` 浮层）。
- 开关：`Config::memory_enabled()`（`config.rs:537`）只认 `config.toml` 的 `memory`，**默认 `false`**（opt-in）。

### 关键数据流

1. **记忆写入**：`remember` 工具 → `RememberTool::call` → `MemoryStore::add/revise/retire` → `apply`（护栏 → 候选状态 → `persist` 落盘 → 提交镜像）。
2. **记忆注入**：回合边界 `inject_turn_boundary`（`app_loop.rs:795`）→ `store.index_block()` + `store.index_hash()` → `should_inject` → 追加 `Role::Harness` 消息。
3. **提示词**：`build_base_blocks` 读 `AGENTS*.md` → 拼 `<project_context>`；skill 目录段由 `catalogue.lines` 追加在最末（严格前缀不变量）。
4. **装配**：`assembly::build_role_with_plugins` → `memory.reopen(memory_roots(workspace))` → 建工具表 → `build_system_prompt_with_tail`。

### 外部依赖

| 依赖 | 用途 | 备注 |
|---|---|---|
| `serde_json` / `serde` | 工具入参、`state.toml` | 已有 |
| `ys-plugin` / `ys-tool` | 插件贡献工具声明（`plugin.rs`）、`SessionSlot` | 已有 |
| `ys-config` | `state.toml` / `config.toml` 读写 | 已有 |
| 无新增第三方依赖 | `skills.rs` 模块头明确「零新依赖、有界读、不 print」 | 约束 |

## 约束

- **技术**：`ys-core` / `ys-event` / `ys-protocol` 不含 tokio；`ys-tui-coding` 不依赖 `ys-runtime`；
  本 crate（`tools-memory`）不认识 `ys-loop` / `ys-runtime` / `ys-component`；**绝不 `print`**（去处由接线器决定）。
- **注释与文档**：注释最多一行、只写读代码读不出来的；文档/commit 用中文。
- **测试**：`./scripts/par-test.sh` 为唯一入口；函数长度 ≤100 代码行、函数名 ≤32 字符（测试豁免）；
  临时目录名含原子序号 + `process::id()`；测试产物落 `./tmp`；关键逻辑做变异测试（`scripts/mutation.py`）。
- **性能**：稳定前缀**逐字节稳定**是缓存命中前提 —— 新增段落必须落点确定、无时刻量（现有 `index_hash` 手写 FNV-1a 即为此）。
- **演进**：不推翻既有裁决（两层位置键 / 项目级胜遮蔽 / 技能渐进式披露）；
  `remember` 新增 `scope` 为**必填**参数 ⇒ 这是对既有工具契约的破坏性变更，需一并处理既有调用点与测试。
- **组织**：单人维护，改动需可审查（改动走定向替换，不整篇重写）。

## 需求范围

### 范围内（design.md §10 的五处缺口）

1. **`~/.yushan/USER.md` 落点**：在 `tools-memory` 里加第三个 `Layer` 变体（`UserProfile`），
   独立配额；`remember` 必填 `scope`（`user` / `project`），`user` ⇒ `~/.yushan/USER.md`（只存画像），
   `project` ⇒ 现有两层记忆。落点**用户级顶层**（与 `~/.yushan/AGENTS.md` 同级）**不是** `memory/USER.md`。
2. **`USER.md` 的注入待遇**：作为**独立一段进 `build_base_blocks`（稳定前缀常驻）**，
   不进每会话注入的记忆索引块（`design.md` §6.1）。
3. **技能不再只扫一次**：会话中途写入的东西自己（及后续回合）能看见 —— 需要定「何时重扫」。
4. **人的约定文件有字节上限**：`load_project_context` 目前无上限全量读入。
5. **记忆写入可撤销**：`revise` 覆盖旧值后无从回头（`retire` 已有 `MEMORY.retired.md` 归档）；
   再加「改之前先记下旧值」。
6. **学习回路本身**：`design.md` §4 —— 学在**回合之外**（另一个视角复盘）、
   由计数器触发（记忆数用户回合 / 技能数工具调用轮次）、配额满时回喂现状让模型自己腾。

### 范围外（明确不做）

- 把学习回路做进插件内核（`design.md` §9）。
- 让 agent 自动改写人的约定文件（`AGENTS*.md`）。
- 自动删除记忆或技能（最大破坏动作是移动/归档）。
- 每回合都跑一次学习（贵且在热路径上）。
- 合并整理（`design.md` §7.1，默认关）、用户级写入待批（§5.5，属后续）。
- L0 产品层可写、L4 会话状态改造。

### 关键场景

- **S1 用户纠正风格**（「以后别写这么长」）→ 复盘时写入 `~/.yushan/USER.md`，下次会话稳定前缀常驻可见。
- **S2 环境事实**（「构建入口是 ./scripts/cargo-build.sh」）→ 写项目级记忆，回合边界注入。
- **S3 配额满**：`remember` 被拒并回喂「已满 n/24 + 当前索引」，模型自己 `retire` 一条再写。
- **S4 复盘回合**：会话结束（或计数器到阈值）后另起一个视角重读会话，先读目标文件再决定加/改。

## 未澄清问题

- [ ] **Q1 学习回路的载体**：复盘是「同进程再起一个回合（复用 `follow_up_chain` 那套 `Role::Harness` 注入）」，
  还是「会话结束后独立跑一次」？触发点落在 `handle_prompt` 之后、`main.rs` 的 `-p` / `--json` 退出前，还是 TUI 的会话结束事件上？
- [ ] **Q2 计数器落点**：两个计数器（用户回合数 / 工具调用轮次数）存哪 —— `state.toml`（全局，不分项目）还是
  会话 meta（随会话）？阈值默认取多少？「刚写过就清零」的作用域是全局还是按会话？
- [ ] **Q3 开关与默认值**：学习回路是复用既有 `memory` 开关，还是新增独立开关（如 `learning`）？**默认关还是开**？
- [ ] **Q4 `remember` 加必填 `scope` 的兼容**：既有测试/调用点（含 `tool_prompts.rs` 的片段与 guideline、
  `memory_inject.rs` 的测试夹具）是否一并改；`scope` 缺省是否允许（如缺省 ⇒ `project`）？
- [ ] **Q5 `USER.md` 的字节/条数上限取值**：与 `MAX_ENTRIES = 24` / `MAX_TEXT_BYTES = 160` 一致还是独立？
  `USER.md` 是否参与 `index_block` 的 4 KB 预算（按 §6.1 它只进前缀、不进索引块 ⇒ 应独立渲染函数）？
- [ ] **Q6 `USER.md` 的渲染形态**：进提示词时是否也要 `<user_profile>` 标签 + 「与眼前所见冲突时信所见」自验句？
- [ ] **Q7 人的约定文件上限取值**：`load_project_context` 的单文件/总字节上限取多少（有界读是否截断并给诊断）？
- [ ] **Q8 撤销的形态**：`revise` 前记旧值 —— 落 `MEMORY.retired.md` 同类的归档文件，还是同文件行尾带 `{rev}` 的版本行？
  撤销是「新的工具动作 `undo`」还是只保留可恢复的归档（不暴露工具面）？
- [ ] **Q9 技能重扫的时机与代价**：每次回合边界重扫（目录很小 ⇒ 便宜），还是仅在学到新技能后重扫？
  `Config.skills` 是 `&mut` 持有在 `AppState`，重扫要不要连带重算 `Catalogue` 与系统提示（前缀会变 ⇒ 缓存失效）？
- [ ] **Q10 本次是否要一次做完五件事**，还是先按 `design.md` §10 的「最小一步」只做 `USER.md` + `scope`？

## 后续建议

- 建议用 `arch-design` 产出该需求的下层设计（模块落点 / 数据流 / 测试矩阵 / 落地步骤），
  目录复用 `docs/arch/knowledge-layers/`（如 `design-impl.md`），不覆盖既有 `design.md`。
- 建议用 `prototype` 或先写最小用例验证 Q2 / Q9 的判定（计数器与技能重扫的代价）。
- 落地后按既有惯例补 `docs/design-final/` 的 as-built 与 ADR（若新增决策）。
