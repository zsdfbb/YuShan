# persistent-memory — 架构上下文

> 日期：2026-11-27。性质：**arch-explore 产出**（现状 + 约束 + 需求澄清）。
> 同类实现对照见本目录 [`research.md`](./research.md)（Codex / Claude Code 2.1.183 / CodeWhale，源码直读）。
> **状态：已进入 arch-design** —— 裁决与三候选对比见 [`design.md`](./design.md)，
> 决策记录 [`ADR-0076`](../../adr/0076-persistent-memory-opt-in-file-store.md)。
> 本文件保持为探索时点的原样，只把 Q1/Q2/Q3/Q9 的裁决结果回填到 §后续建议。

---

## 概述

让 YuShan 拥有**跨会话的长期记忆**：本会话之外的事实（用户偏好、项目约定、踩过的坑、做过的决定）
能在后续会话里被回忆起来，而不是每次都从零推导或靠用户重复交代。

一句话判据：**它解决的问题是「上个月花两小时定位的坑，这个月又花两小时」。**

---

## 现状

### 已有的三层「记得」

先把仓库里**已经存在**的、形似记忆的东西列清，避免把已有能力当缺口重新设计：

| 层 | 载体 | 生命周期 | 谁能写 | 指不到的地方 |
|---|---|---|---|---|
| **项目约定** | `AGENTS.md` / `YUSHAN.md` / `AGENTS.override.md`，含全局 `~/.yushan/AGENTS.md` | 用户维护，**每轮常驻** | **只有用户** | agent 自己学到的东西无处可写（见下「缺口」）；内容多了每轮都付钱 |
| **skill** | `<cwd>/.yushan/skills` / `~/.yushan/skills` 的 `SKILL.md` | 文件常驻，**正文按需载入** | 用户（安装脚本铺） | 扫目录是**启动期一次**，agent 运行期写不进模型视野 |
| **会话历史** | `~/.yushan/sessions/<id>.jsonl`（append-only） | 会话内，可 `--resume` | agent（对话本身） | **只属于那一个会话**；换会话即不可见 |

三层之间**没有桥**：

- `AGENTS.md` 是**只读**的 —— agent 没有工具能往里写（`edit` / `write` 在用户同意下技术上可以改，
  但没有任何机制**促使**它去写，也没有结构告诉它「这条值得记」）。
- skill 目录只在启动期扫描一次（`AGENTS.md`「常用命令」明写「重启 agent 后生效」）⇒ 会话中途
  新写一个 skill，**本会话自己看不见**。
- 会话历史是**孤岛**：94 个会话文件、18 MB 里的事实，除非用户记得 id 去 `--resume`，否则永远沉底。

### 缺口（本需求要补的那一格）

> **agent 在会话里学到的东西，没有任何落点，也没有任何入口。**

三个具体形态（都是真实会发生的）：

1. **用户偏好**：「这个项目我不喜欢 `unwrap`」「提交信息别写英文」—— 用户说过一次，
   下个会话要再说一次。
2. **环境事实**：「这台机器的 `cargo test` 要加 `--jobs 1` 否则 OOM」「这个仓库的构建入口是
   `./scripts/cargo-build.sh`」—— 记在本会话里，换会话就没了。
3. **踩过的坑**：「`tmp/codewhale` 是 vendored 副本，别改」—— 这类结论常常是花了几轮才搞清的。

三者都不是**丢掉**了 —— 都在某个 `.jsonl` 里 —— 是**没有召回路径**。

### 现有可复用的部件（不改核心即可用）

| 部件 | 位置 | 对本需求的意义 |
|---|---|---|
| `TodoStore` + `todo` 工具 | `adapters/tools-todo/src/store.rs:126` | **已有「独立 crate + 落盘 + 唯一写工具」的完整形状**，记忆的写入面可照它做 |
| `todo_inject` 的注入判据 | `apps/coding-agent/src/todo_inject.rs:29` | **已有「内容变了才注、看不到标记就补」的判据**，正是记忆召回需要的「不重复计费」性质 |
| `Role::Harness` | `crates/ys-core/src/message.rs:11` | 注入消息的现成角色：本地不当作你说的话，出站映射成 user |
| `skills::catalogue` 的预算 + 归一 | `apps/coding-agent/src/skills.rs:366` | **按字节封顶 + 确定性排序**的现成范式（`DEFAULT_BUDGET_BYTES = 32 KiB`） |
| `SkillEntry` / `Scope` | `apps/coding-agent/src/skills.rs:69`、`:99` | **`Project > User` 的遮蔽模型**与「顺序即优先级」，记忆若分作用域应复用同一套语义 |
| `prompt::build_system_prompt` | `apps/coding-agent/src/prompt.rs:33` | 唯一的提示装配点；**段序已定死**（cwd → 角色 → 工具 → Guidelines → `<project_context>` → skill 段最末），新段插哪里是决策 |
| `SessionMeta`（首行） | `crates/ys-session/src/meta.rs:26` | 若记忆要不要跨会话归因，`cwd` / `created_at` 已在那 |

### 明确**不该**复用的三处

- **`MemorySession`**（`crates/ys-session/src/`）：名字像记忆，实际是**内存会话**，与长期记忆无关
  （`docs/architecture.md:913`）。
- **压缩（`ys-loop::compact`）**：压缩是**丢信息的**动作（`docs/design-final/compaction.md`：
  触发 85%、保留 1~10%），不能当记忆的写入源 —— 它的产物是给**同一个会话**续命的摘要，
  且刻意「不描述压缩机器」。把压缩产物当长期记忆 = 把有损摘要反复摘要。
- **会话 JSONL 本身**（`~/.yushan/sessions/`）：它是 append-only 且可分文件，但
  (a) **每次会话一份、无跨会话索引**；(b) 单文件可达数 MB（甚至单行数百 KB）——
  grep 能搜到，但把命中行直接投给模型的开销不可控。
  三家的做法都是**另建一份上层抽象**：Codex 抽 rollout 摘要、CC 抽 `relevant_facts`（≤7 条/1–2 句）、
  CodeWhale 靠 FTS5 截断到 12 KB。**抄它们的召回层，不抄它们的源。**

---

## 约束

- **技术**
  - `ys-core` / `ys-event` / `ys-protocol` **不含 tokio**；记忆若要进核心，只能进**纯数据 + trait**。
  - `docs/design.md:32`：**「记忆」被明确列为可选组件**，不进最小核心 ⇒ 实现落 `adapters/` 或 `apps/`，
    不进 `crates/ys-*`（除非需要新 trait 缝）。
  - **零 sqlite 依赖**：全仓（除 `tmp/` 下 vendored 副本）无 `rusqlite`。Codex 的双轨（sqlite
    作业表 + 文件）与 CodeWhale 的 FTS5 索引若要照搬，都是**新增重依赖**。
    ✅ **但两家都把 sqlite 当可重建缓存**（CW 原话：*Markdown is the durable source of truth;
    `index.sqlite3` is a disposable full-text cache*）⇒ 现阶段可用 `grep` 顶替 FTS5，不改结构。
  - 工具表**进程级、`/new` 不重建**（`docs/arch/execution-efficiency/context.md:212`）⇒
    放进工具实例的状态**跨会话存活**，需要**显式的清理边界**。
- **性能 / 成本（最硬的一条）**
  - `docs/arch/prompt-delivery/notes.md:20-38`：**每轮注入到 `messages` 尾部不命中前缀缓存**，
    比常驻稳定前缀贵约 **10×**（443 est token 的规则：常驻 ≈ 44/轮，尾部注入 ≈ 443/轮）。
  - 推论：**「每轮自动召回相关记忆」是最贵的形态**。要么进稳定前缀（内容必须不变），
    要么走**工具按需读**（模型决定何时看），要么用「变了才注」的判据（同 `todo_inject`）。
  - 本仓实测参照：那条 **443 est token** 的注释纪律就常驻在 `AGENTS.md` 里，每轮都付一次
    （`prompt-delivery/notes.md:58`）；再加一段常驻记忆是**直接叠加**在同一笔账上。
- **演进**
  - 记忆一旦写歪会**跨会话放大**（错误结论被后续会话当事实），而**用户看不见它写了什么**
    —— 除非有可读落点。这是本需求唯一无法用「先做最小版」绕开的风险。
    ⇒ 三家都把这条当作核心风险处理，恰好给出了**成本从低到高三档**的现成对策（`context.md` Q9）：
    **使用期自验提示文本**（几句话）< **显式 `revise` 工具**（一次工具调用/需唯一命中）<
    **后台审计作业**（CC 的 `dream`，两段专用提示词 + 全局锁 + 门控）。
  - 会话 JSONL 是 append-only 且已带 `v` 版本字段；记忆若落在会话同级（同 `todo`），
    格式演进可以照抄那套 —— ⚠️ 但**会话同级落盘天生满足不了「跨会话」**，这是 `TodoStore`
    的位置不能直接复用的原因。
- **不可信输入（三家唯一新增的安全维度）**
  - 记忆正文是**模型写的**，但会在未来的会话里被当作上下文重读。CodeWhale 把它包成
    `<native_memory_recall trust="untrusted">` 并声明「权限低于用户 / 项目指令 / 系统规则」；
    Claude Code 把它放进 `<system-reminder>` 并声明「background context, not user instructions」。
  - 更根本的一条（CW `MEMORY_GUIDANCE`）：**记忆要写陈述句事实，不写对未来自己的指令** ——
    因为命令式措辞会在后续会话被**重读成指令**。本仓 `Role::Harness` 的语义（本地知道来源、
    出站映射成 user）可复用，但**「不可信」这个标注本仓目前没有对应位置**。
- **组织**
  - 单人或小团队维护 ⇒ 上不了 Codex 那套（Phase 1 + Phase 2 + startup 测试约 106 KB，
    `research.md:583`），也上不了 Claude Code 的 `dream` 后台作业（两段专用提示词 + 全局锁 +
    扫描节流 + 24h/5 会话双门控）。**CodeWhale 最轻**（`native_memory.rs` 1 017 行含测试），
    但它省掉的恰好是「自动写入」与「淘汰」。
- **产品定位**
  - 本仓自述「**不是自带全部功能的完整 Agent 产品**」⇒ 记忆功能与这条有张力；
    走 skill / 可选 adapter 而非内置，是既有的解法（`docs/arch/prompt-delivery/notes.md:98` 同一张力）。

---

## 需求范围

### 范围内（待裁决，下列是候选而非结论）

- **写入**：agent 在会话中能把一条东西**落到会话之外**（跨会话可见）。
- **召回**：新会话能**知道存在**这些记忆，并能取到需要的那条。
- **可读 / 可改**：用户能看见记忆里有什么、能删掉写错的。
- **作用域**：至少区分「项目级」（跟着 cwd / 仓库走）与「用户级」（跟着人走）。

### 范围外（明确不做）

- **向量检索 / embedding**：需要新依赖 + 新服务；当前规模（几十条）用 grep 足够。
  （三家也都没用 embedding：Codex 靠 `MEMORY.md` grep，Claude Code 靠模型读 description 选择，
  CodeWhale 靠 FTS5。）
- **后台 consolidation 作业**（Codex Phase 2 / Claude Code `dream`）：都要一个常驻后台作业 +
  全局锁 + 门控。⚠️ 但**两家的结论正好相反，所以不能简单判「过度工程」**：
  CodeWhale 完全不做，而其 `revise` 注释直指后果 —— *Append-only memory rots: contradictions
  accumulate, corrected facts keep resurfacing, and the injected prompt block grows into noise*
  ⇒ 不做后台合并，就**必须**有别的纠错口（见 Q9）。
- **跨机器同步**：单机单用户。
- **把会话历史当语料自动挖掘**：先要「显式写入」这条路走通，自动挖掘是二期。
  ⚠️ Codex 与 Claude Code（`extract_memories`）都走**反过来**的路（后台扫会话，模型碰不到
  正文）—— 见 Q2。

### 关键场景

- **场景 1（偏好沉淀）**：用户在会话里说「这项目别用 `unwrap`」。agent 记下。**下一个会话**
  在写 `unwrap` 之前就知道这条。
- **场景 2（环境事实）**：agent 花了 3 轮才搞清「测试要用 `./scripts/par-test.sh` 而不是裸
  `cargo test`」。这个结论应当**只被学一次**。
- **场景 3（跨项目不串味）**：在 A 项目学到的「构建入口」不得出现在 B 项目的会话里。
- **场景 4（可撤销）**：agent 记错了一条（比如「这个仓库用 tabs」实际是 spaces）。用户能看见、
  能改；改完之后 agent 不再按错的那条走。

### 边界 / 异常场景

- **记忆文件写坏 / 手改坏**：必须**静默降级**（同 `skills::scan` 的契约：读不出就当没有，不报错、
  不阻塞启动）。
- **记忆为空**：**一字不加**到提示词（同 skill 段的门控：空目录不留空行）。
- **记忆过大**：需要**字节安全阀**（同 `Budget`），且超出后**确定性截断**（不能随机丢）。
- **子 agent**：子 agent 要不要继承父的记忆？要不要能写？（现有 `child_tools`
  每次派发重建，`apps/coding-agent/src/subagent.rs:1409`）
- **`/new` 之后**：记忆**必须**存活（那是它的全部意义）；但工具实例跨会话存活
  ⇒ 需显式决定「谁是真值」（磁盘还是内存）。

---

## 待裁决的问题（交给 `arch-design` 或用户）

> 按「影响架构形态」排序，前三条决定后面全部。
> 每条后附**三家各自的存在证明**，供设计时直接取证。

- [ ] **Q1 · 召回形态：常驻一段 / 工具按需 / 系统预取 / 变了才注？**
  成本差 10×（`prompt-delivery/notes.md:20-38`）。**三家各选了不同格**，正好构成四个候选：
  | 候选 | 存在证明 | 实测代价 / 风险 |
  |---|---|---|
  | 常驻一段（上界明确） | 三家都有 | 每家都压得很小：Codex ~2 500 token、CC ≤200 行、CW 32 条/12 KB |
  | 工具按需 | Codex（决策边界文本 + 4 工具）、CW（`memory_search`） | **零常驻**，但触发靠模型自觉；CW 没有自动召回也上线了 |
  | **系统预取** | Claude Code（`memory_recall_select` → `synthesize`） | **每条新用户消息两次模型调用**；它用 `MAX_SESSION_BYTES = 61 440` 封顶并跳过子 agent |
  | 变了才注 | 本仓 `todo_inject.rs:29` 已有形态 | 只覆盖「本会话内新写的东西」 |
  ⇒ Claude Code 证明了**系统预取可做**（本仓原先当作「最贵的形态」排除），但代价是每条消息两次调用。

- [ ] **Q2 · 写入路径：模型直写 / 收件箱 / 回合后抽取 subagent / 显式命令？**
  **四家四条路**（含本仓）都已落地，不是猜测：
  - **收件箱**：Codex（`research.md:179`）——**不用审批面就做到结构性隔离**，
    代价是**必须有个合并者**（人或一次额外调用）。
  - **模型直写**： Claude Code（写 `<topic>.md` + 索引行）、CodeWhale（`remember` 工具）。
    两者都加了缓解：CW 的 `revise` 要求**恰好命中一条**、CC 的 dream + 「信你看到的」。
  - **回合后抽取 subagent**：Claude Code `extract_memories`（`maxTurns: 5`），
    带两条去重判据：**已直写过就不抽**、**无新用户散文就不抽**。
  - **显式命令**：CC `/remember`、CW `#` 前缀与 `/memory native remember`。
  ⚠️ **它们并不互斥**：CC 同时跑「直写 + 抽取 + 显式」三条，靠**去重判据**防重复计费。

- [ ] **Q3 · 作用域键：位置 / git origin hash / 项目目录 / 只全局？**
  三家**三种键**，本仓 skill 现用第四种（位置）：
  - Codex：**只全局一层**（`research.md:549`）⇒ 丢「跨项目不串味」
  - **CodeWhale**：`workspace/<sha256(git remote.origin.url)>`（`native_memory.rs:145`）——
    换目录不改归属，**无 origin 则没有 workspace 作用域**
  - Claude Code：**项目目录**下的 private + `team/`，另加 per-agent 目录（`.claude/agent-memory/<type>/`）
  - 本仓 skill：`Project > User` **遮蔽**模型（`skills.rs:69`），但 project 的判定靠**位置**
  ⇒ 可直接回答「本仓项目级记忆该用什么键」，不必沿用位置即作用域。

- [ ] **Q4 · 存储格式与位置**
  三家两种格式：**一条一文件 + 索引**（CC，能带 frontmatter 的 `type`/`description` 供召回选择、
  能 `[[link]]`）vs **单文件一行一条**（CW，极简、grep/FTS 直接工作、但**没有类型与描述**，
  召回只能靠全文）。
  候选落点：`~/.yushan/memories/`（人可读、可 grep）；会话同级（同 `todo`，**但天生满足不了
  跨会话**）；追加进 `AGENTS.md`（零新落点但污染手写文件，且 CC 已证明两者会冲突、需成文对账规则）。
  ⚠️ 与 `state.json`（app 会覆盖，`config.rs:561` 明写「不要把手写配置放这里」）同理——
  **不要**把记忆放进 app 拥有的文件。

- [ ] **Q5 · 归属：`adapters/tools-memory` 新 crate / 塞进 `tools-basic` / app 层纯文本段**
  约束：进 `crates/ys-*` 需先有「第二个消费者」的论证（ADR-0014 / 0021 的判据）。
  规模参照：CodeWhale 的 `native_memory.rs` **1 017 行含测试**——一个 adapter crate 量级。

- [ ] **Q6 · 与 `AGENTS.md` 的分工（已被 Claude Code 成文化，可直接借）**
  CC 的三分支对账规则是现成答案（`research.md` §12.3）：
  - 记忆 stale ⇒ **手写文件（CLAUDE.md）是权威**，删或改写记忆
  - 手写文件可能 stale ⇒ **dream 里绝不改它**，只给记忆标注「与之矛盾」并列入摘要让用户改
  - 不算冲突（记忆补充了细节 / 带理由地收窄一条规则）⇒ 保留
  另有一条**防误判**：记忆里写「用户纠正过我」**不**构成它比 `AGENTS.md` 更新的证据。

- [ ] **Q7 · 淘汰 / 衰减依据**
  三种做法都已上线：
  - Codex：**真实使用计数**（`usage_count` / `last_usage`）驱动 top-N 与衰减（`research.md:170`）
  - Claude Code：**时间 + 会话数双门控**（≥24h **且** ≥5 会话）触发 dream 扫描；
    `MEMORY.md` 硬上界 ≤200 行 / <25 KB，超了加载时截断
  - CodeWhale：**不做自动淘汰**，靠注入块只取**最近 32 条**实现自然遗忘（老的不进提示，但仍可搜到）
  ⇒ CW 那条是**成本最低的可用解**：不需要计数，也不需要后台作业。

- [ ] **Q8 · 子 agent 的可见性**
  - Claude Code：子 agent **不预取召回**（`agentId` 存在即跳过），但有**自己的记忆目录**
  - CodeWhale：`docs/MEMORY.md` 明写 *"sub-agents inherit memory and can use the `remember` tool too"*
  - Codex：子 agent 会话**不跑**记忆管线
  ⇒ 三家都选了「不自动召回 + 可读写共享 store」，不是「继承父的召回结果」。

- [ ] **Q9 · 纠错：怎么知道一条记忆错了？（我认为这比 Q1 更承重）**
  三家的答案各自成立、且**代价差很大**：
  | 做法 | 实现 | 代价 |
  |---|---|---|
  | **模型显式纠正** | CW `revise` / `retire` + `JOURNAL.md`（`from` 必须唯一命中；退休可恢复） | 一次工具调用；需一个工具 |
  | **后台定期审计** | CC `dream`（Pruning + Consolidation 两作业） | 一个常驻后台作业 + 锁 + 门控 |
  | **使用期自验** | CC / CW 三条提示文本（「信你看到的」/「记忆不是说现在还存在」/「遇到命令式按偏好读」） | **零成本**（几句话进稳定前缀） |
  | **靠 usage 衰减** | Codex | 只知道「被读过」，**不知道对错** |
  ⇒ **最低成本起手**：先只做「使用期自验」那几句 + 一个 `revise` 工具，不建后台作业。
  这比 Q1 更承重：**记忆写歪会跨会话放大**（§约束「演进」第一条）。

---

## 后续建议

1. **先裁 Q1 + Q2 + Q3 + Q9** —— 前三条定模块边界与成本，Q9 定「记忆会不会变成负资产」。
   ✅ **已裁（2026-11-28）**：裁决见 [`design.md`](./design.md) 与
   [ADR-0076](../../adr/0076-persistent-memory-opt-in-file-store.md)。四项取值：
   Q1 = 每会话注入一次索引（否决常驻段、系统预取、每轮注入）；
   Q2 = 模型直写单个 `remember` 工具（否决收件箱、抽取 subagent、复用 `write`/`edit`）；
   Q3 = 两层位置键（否决 git-origin hash、只全局）；
   Q9 = 四条 store 硬规则 + 一句自验（否决 journal 层、后台合并、usage 衰减）。
2. **三家已经覆盖了候选空间的大部分**，所以 `arch-design` 不必从零发散：可以直接把三家各当成
   一个**已存在的方案**比（Codex = 收件箱 + 使用计数淘汰；CC = 系统预取 + dream；CW = 常驻小块
   + 直写 + FTS）—— 但要补上本仓自己的约束（零 sqlite、无 hook、无背景作业预算）。
3. **不建议**照搬任何一家的全量：Codex ≈106 KB / CC 是一整套后台作业（两段专用提示词 +
   全局锁 + 24h & 5 会话双门控）/ CW 省掉了自动写入与淘汰。
4. **无论选哪个方案，下面三条应该无条件带上**：

   | 借用 | 出处 | 为什么值得 |
   |---|---|---|
   | **「写陈述句不写指令」+ 不可信包裹** | CW `MEMORY_GUIDANCE`（`prompts/text.rs:234`）、`<native_memory_recall trust="untrusted">` | 几百字节买下「记忆不会变成越权指令」；这是三家唯一都做了的事 |
   | **`revise` 要求唯一命中 + 审计日志** | CW `native_memory.rs:251` / `:328`（`JOURNAL.md`） | 记忆写歪是**静默失败**；它同时给出「拒绝暧昧修改」与「事后可审计」 |
   | **「已直写过就不再抽」去重** | CC `tengu_extract_memories_skipped_direct_write` / `_no_prose` | 若最终采用多条写入路共存（大概率要），这是防重复计费的现成判据 |

5. 若要验证「触发不可靠」这个假设，最小的实验仍然是 Codex / CW 的形态：
   只做一个 `memory_search` 工具 + 一段决策边界文本（不写任何存入逻辑），
   观察模型在多少次会话里主动去调它。
