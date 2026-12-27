# 知识分层剩下的两层 — 架构上下文

> 性质：**现状与约束的探索文档**（arch-explore 产物），不是设计。
> 上游顶层设计：`docs/arch/knowledge-layers/design.md`（五层模型 / 写入门槛 / 触发 / 存储）。
> 本层设计：`docs/arch/knowledge-layers/design-learning.md` + `docs/adr/0098`（已落地：`USER.md` 画像 / `remember` 必填 `scope` / 回合末自学习回路）。
> as-built：`docs/design-final/self-learning-loop.md`。
> 对应台账：`docs/TODO.md`「知识分层剩下的两层」。
> 日期：2026-12-27 ｜ 基线：`master`（`f709c04`）。

## 概述

顶层设计 `design.md` §10 列了五个缺口，其中三个已落地（`USER.md` 画像层、`remember` 必填 `scope`、
回合末自学习回路）。**还剩两件**：① 技能层（L3）只在启动时扫一次 —— 会话中途写的技能自己看不见；
② 人的约定文件（L1，`AGENTS*.md`）**无字节上限**，写多长就注入多长。

另有第三件跟这两件并列（文案层已实施）：**自学习不得把个人习惯写进用户的 git 仓** ——
默认落点是用户自己的目录（`~/.yushan/`），只有本仓事实才写 `<cwd>/.yushan/memory/`。
见下方「落点取向」。

## 现有架构

### 模块边界

| 关注点 | 落点 | 现状 |
|---|---|---|
| 技能扫描 | `apps/ys-agent/src/skills.rs:92 scan` | 纯函数，`roots[0]` = 项目级、`roots[1..]` = 用户级（位置即优先级） |
| 技能归一 | `skills.rs:243 catalogue` | 去重（project 胜）+ 按 `command` 升序 + `Budget` 收束 → `Catalogue { lines, bytes, omitted, entries }` |
| 技能正文 | `skills.rs:326 load_body` / `:362 expand_invocation` | 按需读、`BODY_CAP_BYTES = 64 KiB` 截断；`/skill` 展开成 `<skill>` 信封 |
| 技能快照持有 | `apps/ys-agent/src/config.rs:318 Config.skills` / `:320 skills_omitted` | **启动期写一次**，之后只读 |
| 技能快照冻结 | `apps/ys-agent/src/assembly.rs:69 AgentFactory.catalogue` | 工厂字段，**不可变**；`/cd` 与 `/resume` 都不重扫（`docs/arch/session-cwd-switch/design.md` D6） |
| 技能进提示 | `apps/ys-agent/src/prompt.rs:123 build_base_blocks`（第 5 段） | 目录段放在**最末**（严格前缀不变量）；有 `read` 且目录非空才加 |
| 人的约定加载 | `prompt.rs:345 load_project_context` | 名单封闭：`AGENTS.override.md` / `AGENTS.md` / `YUSHAN.md` + `~/.yushan/AGENTS.md`；从 cwd **逐级全收**，**无任何字节上限** |
| 人的约定读入 | `prompt.rs:375 try_load` | 直接 `fs::read_to_string` 全量读入，无 `take()` 无截断 |
| 记忆落点 | `apps/ys-agent/src/config.rs:792 memory_roots` | `[<cwd>/.yushan/memory, <home>/.yushan/memory]` |
| 记忆写入 | `adapters/tools-memory/src/{store,tool}.rs` | `scope=project` 写 `<cwd>/.yushan/memory/MEMORY.md`（**在工作区里**）；`scope=user` 写 `~/.yushan/USER.md` |

### 落点取向（自学习不往项目 git 里写个人习惯）

两个落点的差别是硬事实，不是风格偏好：

| 落点 | 文件 | 在 git 里？ | 跨项目？ |
|---|---|---|---|
| `user` | `~/.yushan/USER.md` | 否 | 是（每个仓都常驻稳定前缀） |
| `project` | `<cwd>/.yushan/memory/MEMORY.md` | **是** —— `.yushan/` 不在任何 `.gitignore`（`docs/arch/persistent-memory/design.md:395` 已核实） | 否 |

⇒ **默认 `user`**；`project` 只留给「换个仓库就不成立」的本仓事实（构建入口、目录约定、那个仓的坑）。
拿不准则 `user`。

| 该写哪里 | 例子 |
|---|---|
| `user` | 回复风格、语言、常用工具链、长期偏好与习惯 |
| `project` | 本仓构建入口、本仓目录约定、本仓特有的坑 |

现已在文案层落地（本轮改的，待提交）：复盘指令 `reflect::INSTRUCTION`、
`remember` 指引 `tool_prompts.rs`、工具 spec `adapters/tools-memory/src/tool.rs`（描述 + `scope` 字段）、
TUI `/remember` 描述与用法提示；锁死用例 `reflection_instruction_defaults_to_the_user_layer`。

### 核心抽象

- `SkillEntry`（`skills.rs:46`）：`command`（目录名，即 `/` 命令名与去重键）/ `label` / `description` / `path` / `scope` / `model_visible` / `user_invocable`。
- `Catalogue`（`skills.rs:80`）：`lines`（进提示的文本）、`bytes`、`omitted`、`entries`（全量，供 `/` 浮层）。
- `Budget`（`skills.rs:65`）：只一个字段 `total_bytes`，默认 `DEFAULT_BUDGET_BYTES = 32 KiB` —— **整表的字节安全阀**（按字节不按字符）。
- `HEAD_BYTES = 4096`（`skills.rs:9`）：扫描期每份 `SKILL.md` 只读前缀，正文不进启动期内存。
- `ContextFile`（`prompt.rs:339`）：`{ path, content }` —— `content` 现在是无界的整文件字符串。
- `Config.skills` / `Config.skills_omitted`（`config.rs:318`）：扫描结果的唯一可变镜像；`load_skills`（`:805`）是唯一写它的人。

### 关键数据流

1. **启动扫描**：`main.rs:3652 scan_startup` → `config.load_skills(&skill_roots)` → `skills::catalogue(...)` → 写 `config.skills` / `skills_omitted` → 诊断进启动期提示通道。
2. **冻结装配**：`main.rs:3428 AgentFactory::new(.., catalogue, ..)` → `assembly.rs:313 build_system_prompt_with_tail(..., &self.catalogue, ..)` —— 提示词里的 skill 段来自工厂持有的那份快照。
3. **`/skill` 展开**：`app_loop.rs:777` → `expand_skill_invocation`（`:2820`）→ `skills::expand_invocation`（读 `config.skills`）→ 正文靠 `read` 加载。
4. **人的约定进提示**：`prompt.rs:345 load_project_context` → 拼 `<project_context>`（第 3 段，在画像段之前）。
5. **装配重建点**：`/cd`、`/resume`、`/agent` 走 `install_agent`（`app_loop.rs:1857`）/ `build_role_with_plugins` —— 每次按 workspace 重算工具表、重读记忆根、**但 `catalogue` 不变**。

### 外部依赖

| 依赖 | 用途 | 备注 |
|---|---|---|
| 无新增第三方依赖 | `skills.rs` 模块头明写「零新依赖、有界读、不 print」 | 约束 |
| `std::fs` | 扫描 / 正文读 | 有界读靠 `HEAD_BYTES` 与 `BODY_CAP_BYTES` |
| 协议 | `ys-protocol` 的 `Outbound` / `AgentEvent` 变体集合 | **不新增变体**（M10 口径） |

## 约束

- **技术**：`ys-core` / `ys-event` / `ys-protocol` 不含 tokio；`ys-tui-coding` 不依赖 `ys-runtime`；
  `tools-memory` 不认识 `ys-loop` / `ys-runtime` / `ys-component`；**绝不 `print`**（去处由调用方定）。
- **缓存**：`design.md` §2.3「越靠后越不稳」—— 技能段已在**最末**；改它只废它后面那一点。
  反过来：**人的约定段（第 3 段）在前面**，它一变整段前缀作废。
- **不变量**（`design.md` §8）：① 系统提示字节、工具名与顺序运行期永不改；② 人的约定文件 agent 不得自动改写；
  ③ **任何可写层必须有界，且上限是机制不是配置项**；④ 所有者按层固定；⑤ 学习不删东西。
- **测试**：`./scripts/par-test.sh` 是唯一入口；函数 ≤100 代码行、函数名 ≤32 字符（测试豁免）；
  `scripts/mutation.py` 注入 bug 验证用例能抓。
- **注释**：最多一行，只写读代码读不出来的；文档 / commit 用中文。
- **演进**：不推翻既有裁决（技能渐进式披露 = 目录常驻 + 正文按需；技能同名 project 胜）。
- **组织**：单人维护，改动走定向替换、可审查。

## 需求范围

### 范围内

- **技能层不再「只扫一次」** —— 会话中途新建 / 改动的技能要能被后续使用看见（含 `Catalogue` 与提示词段）。
- **人的约定文件有字节上限** —— `load_project_context` 不再无界全量读入；超限要给可见诊断（不静默）。
- **个人习惯不进项目 git**（用户口径：「在进行自学习时，避免把个人的习惯带到项目的 git repo 中，
  优先还是以用户自己的目录作为记录地点」）—— 自学习与 `remember` 的默认落点是**用户自己的目录**
  （`~/.yushan/USER.md` / `~/.yushan/memory/MEMORY.md`）；「本仓事实」才写 `<cwd>/.yushan/memory/`，
  且那一处**在工作区里、`.yushan/` 不入 `.gitignore`** ⇒ 写它等于写进 git。判据：
  **换个仓库就不成立的事实才归 `project`，拿不准则 `user`**。

### 范围外（明确不做的）

- agent 自动改写人的约定文件（`design.md` §9：那是静默篡改）。
- 技能正文的自动改写、技能自动删除（只 append 或新建；最大动作是归档）。
- 新增 `AgentEvent` / `Outbound` 变体、改 TUI 协议。
- 把 `AGENTS*.md` 做成可写层。
- 记忆撤销（`revise` 版本历史）—— §10 五缺口里的另一条，已明确不在本次。

### 关键场景

- **S1 会话中学到新做法**：复盘回合写出一份新 `SKILL.md`（或改旧的）→ 后续同一个会话里
  目录段应能列出它、`/skill` 能展开它、模型能用 `read` 打开它。
- **S2 `/cd` 换到另一个仓库**：新仓的 `.yushan/skills` 目前「不可见」（`session-cwd-switch` D6 的已知副作用）。
- **S3 约定文件失控**：`AGENTS.md` 被写成几十 KB（现在 `docs/architecture.md` 就 54 KB）→
  注入的 `<project_context>` 不该无界膨胀；要么截断要么拒绝，且必须让用户看得见。
- **S4 逐级全收叠加**：祖先目录多个 `AGENTS.md` 全收 ⇒ 总量是**各级之和**，上限要按总量算。
- **S5 个人习惯要跨项目活着**：「回复先给结论」、「用中文」、「别先打招呼」这类跨仓成立的偏好，
  一旦写到 `project` 就只活在一个仓，而且会被 `git status` 带到用户仓库里；写 `user` 则跨仓常驻、
  只有本人看得见。反向：仓库特有的构建入口 / 目录约定 / 那个仓的坑，写 `user` 会跑到其他项目去错 →
  两者必须分得清楚。
- **S6 `project` 确实该写的时候**：一个只对这个仓成立的硬约束（如「这仓的入口是 ./scripts/cargo-build.sh,
  不要裸跑 cargo」）写进项目记忆；它会进 git，这是对的 —— 团队里其他人也该看到。

## 未澄清问题

- [ ] **Q1 技能重扫的触发时机**：每回合边界都扫（目录很小 ⇒ 便宜，但 `Catalogue` 变则提示词变 ⇒
  缓存失效）；还是只在「本轮写过文件」后扫；还是显式 `/skills reload`？
  另有一个更便宜的可能：只在**写路径**（复盘写入 / `write` 工具命中 `.yushan/skills`）后失效缓存。
- [ ] **Q2 重扫的代价边界**：重扫要连带更新 `config.skills` / `skills_omitted` / `AgentFactory.catalogue`
  （现在是不可变字段）⇒ 改成 `Arc<Mutex<..>>` / `RwLock` 还是「重扫即重建工厂」？
  注意 `/cd`、`/resume` 走的是 `install_agent` 重建路径，可复用。
- [ ] **Q3 前缀失效怎么算**：技能段在最末 ⇒ 它变只废它后面（即没有后面），这是**已论证的便宜**；
  但 `AgentFactory` 的 `limits.fixed_prompt_tokens` 是装配期按提示词算的，重扫后要不要重算？
- [ ] **Q4 人的约定文件上限取值**：单文件上限？总量上限？还是两者都要？
  参考值：技能整表 `32 KiB`、单条记忆 `160 B`、画像 `4 KiB` 块。`docs/architecture.md` 已 54 KB。
- [ ] **Q5 超限的形态**：截断（并给诊断）还是**拒绝注入**（并给诊断）？
  顶层设计 §5.4 对可写层的口径是「超了就拒绝写入、不静默截断」；
  但 L1 是**人写**的，agent 不能拒写 ⇒ 只能读侧处理。截断会静默丢内容（危险），
  「整段不注入 + 一条可见诊断」更贴合 §5.4 的精神。
- [ ] **Q6 诊断去处**：`load_project_context` 现在是纯函数、返回 `Vec<ContextFile>`；
  诊断要么改签名返回 `(files, diags)`（调用方 `build_base_blocks` 是纯函数，无处 print），
  要么走启动期提示通道（`skill_diags` 那条路）。
- [ ] **Q7 落点默认值之外的连带项**：默认 `user` 已定（三处写入文案：复盘指令 `reflect::INSTRUCTION`、
  `remember` 指引 `tool_prompts.rs`、工具 spec `tool.rs`，并由 `reflection_instruction_defaults_to_the_user_layer` 锁住）。
  剩下两个要不要做：① 把 `.yushan/memory/` 加进仓的 `.gitignore`（现在**没有**，`persistent-memory/design.md:395` 已明说）；
  ② `project` 写入时要不要回一句「这条会进 git」给模型 / 用户（工具结果里）？

## 后续建议

- 建议用 `arch-design` 产出下层设计：模块落点（技能重扫的持有形态）、数据流、测试矩阵、落地步骤；
  目录用本目录 `docs/arch/knowledge-layers-gaps/`，不覆盖既有 `knowledge-layers/`。
- 建议先定 **Q1 / Q5** 两条（其余都是它们的推论）：Q1 定重扫触发面，Q5 定超限形态。
- 落点取向已在文案层落地，只剩 **Q7** 两个连带项（`.gitignore` / 写 `project` 时的提示）待定。
- 落地后按既有惯例补 `docs/design-final/` 与 ADR（若新增决策）。
