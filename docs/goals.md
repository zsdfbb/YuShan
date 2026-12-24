# 能力目标与工作分解

> 性质：**目标台账**，与 `docs/TODO.md` 互补。
> `TODO.md` 收的是「ADR 已 accepted、设计已写完，代码里还没有」的条目 —— 它按**已有设计**组织。
> 本文收的是**反向**的东西：从「我要用它干什么活」出发，倒推还缺哪些能力，以及每项的**判定依据**。
> 两边交叉引用的条目保持指针一致；本文不重复 `TODO.md` 的现状描述。
>
> 目标用户不是单一角色：**本项目自维护** / **用户日常开发** / **投资分析**，三者共用同一套工具面。
> 日期：2026-11-05 ｜ **最近校准：2026-12-15**（逐条对代码核实，§0 与 §1 的缺口列已重写）

---

## 0. 五个目标场景与现状对照

| 场景 | 判定「能端到端」的标准 | 现状 | 缺口类别 |
|---|---|---|---|
| **G1 代码编写** | 给定一个真实仓库任务，agent 能改代码、跑测试、自我修正到绿 | ✅ **已闭环**：工具表 + `subagent_async` 派发 + 用户级 skill（`~/.yushan/skills/`） | 无结构性缺口 |
| **G2 网页制作** | 写完页面 → **自己看图验收** → 改到满意 | ✅ **已闭环**（2026-11-28 校准）：`~/.yushan/skills/html-screenshot` 提供「HTML/URL → PNG」（`scripts/shot.py`），产出交给 `view_image` 看（`~/.yushan/skills/html-screenshot/SKILL.md:100` 「截完用 `view_image` 看。**这是本 skill 的落点**」） | 无 |
| **G3 GitHub 项目维护** | 拉 issue → 改 → 测 → 提交 → 回写 issue/PR | 🟢 **能力齐备**：`gh` + `git` 走 `bash`；凭证用 `gh auth login`（不自建）；**跨回合推进已实现** | 无结构性缺口（仅「一键批量」未做） |
| **G4 连接飞书** | 收到事件 → 处理 → 回发消息 | ✅ **已闭环**（2026-11-28 校准）：出站 `bash`+`curl`；**入站已落** —— `--json` 从「人也能用」提升为「进程可编排」（`docs/design-final/headless-worker-contract.md:11-15`），消费方 `../YuShan-lark-agent-bridge` 每条消息 spawn 一个短命进程跑一个回合 | **不在本仓内**（入站由桥项目负责） |
| **G5 投资分析** | 取数据 → 算指标 → 出报告（图表 + 结论） | 🟡 **skill 层已可用**：`~/.yushan/skills/company-report`（巨潮年报/季报 → Markdown + CSV）+ `html-screenshot`（图表验收） | 缺「第一份真实报告」与 **etf 数据源**；`adapters/tools-finance` 仍不存在 |

一句话读法：**G1 / G2 / G4 已通；G3 能力齐备；G5 差数据源与第一份真实产出。**

> ⚠️ **本表 2026-11-28 前的版本把 G3/G4 归因为「缺跨回合推进」，那是错的** ——
> 该能力已于 2026-11-06 落地（`docs/arch/cross-turn-advance/design.md` 头部自标「✅ 已实现」；
> 代码：`crates/ys-protocol/src/goal.rs:16` `FollowUp` + `apps/ys-agent/src/turn_advance.rs:58` `advance`），
> 只是当时未回写到本台账。**不要再据旧版重做这一项**。

---

## 1. 核心判断：结构性欠账已从三处降到两处

原判断的三处欠账，**A 与 B 已经变化，C 仍成立**：

| 原欠账 | 2026-11-28 实测 | 结论 |
|---|---|---|
| **A 联网只有读，没有写** | `adapters/tools-web/src/fetch.rs` 仍无一处 `post` / `put` / `delete` | ✅ **仍然成立**，但**未到触发条件**（见下） |
| **B 系统不能推一个回合** | `FollowUp` + `advance` 已落；`/loop` 改纯时间驱动（ADR-0073） | ❌ **已不成立**，从欠账清单删除 |
| **C 外部资源没接入缝** | MCP 在 `crates/` / `adapters/` / `apps/` 仍**零命中** | ✅ **仍然成立**，但**优先级已降**（见下） |

### 欠账 A：联网只有读，没有写

`webfetch` 只发 GET（`adapters/tools-web/src/fetch.rs:320` 的 `client.get(...)`；
全仓 `tools-web` 内唯一的 `post` 是搜索后端专用，不是通用出口）。
⇒ 部署、调外部 API、回写飞书/Jira，全部退回 `bash` + `curl`。

**这不必然是缺陷**：`bash` + `curl` 能覆盖大部分场景，且不必在工具层重建鉴权/重试/分页抽象。
**判定何时该建**：同一份「多步鉴权 + 重试 + 分页」逻辑在 skill 里被抄第三遍时。
**当前计数：1 遍**（`~/.yushan/skills/company-report/scripts/fetch-report.py`）⇒ **未达阀值**。

### 欠账 C：外部资源没有接入缝（已降级）

MCP 与 `ToolPlugin` 都已有结论：后者**已实现**（`crates/ys-tool/src/plugin.rs:27`），
前者仍零命中。

**为什么降级**：`ToolPlugin` 落地后，「接一个外部服务」不必专写 adapter —— 用它做装配缝即可；
MCP 买的是「一次接 N 个」，而当前已接的外部服务是 **1 个**（巨潮）。
⇒ 照欠账 A 的同一个判据：**第三遍再说**。

---

## 2. 工作分解

按「先测量、再修地基、再加能力」排序。每项给**判定依据**与**规模**（S ≤ 半天 / M ≤ 2 天 / L > 2 天）。

### 第 0 步 · 四个基准任务，先跑一遍（M）—— **前置，不产出代码**

用**现有**工具面把 G2–G5 各做一个真实任务：一个落地页、一个 GitHub issue 修复、
一条飞书消息、一份 ETF 对比报告。记录卡点。

- **判定依据**：四份「卡点记录」，每份至少一条可复现的失败（或「零卡点」结论）。
- **为什么先做**：`docs/TODO.md` §C 那批「待裁决」的需求，共同病因是**没有真实任务数据**。
  这一步同时把 §E 的裁决题从「凭感觉选」变成「有据可判」。
- **2026-11-28 补记**：这四条的**能力**现在都已就位（见 §0）⇒ 本步只剩「跑一遍」。
  它仍是优先级第一，因为下面两步的排序都欠缺它提供的证据。

### 第 1 步 · `bash` 有界收集（S，无契约变更）—— ✅ **已完成（2026-12-15）**

`adapters/tools-basic/src/bash.rs` 已改为 2 MiB 尾部收集（`OUTPUT_CAP_BYTES` / `TailCapture` / `drain_tail`，
落点见 `adapters/tools-basic/src/bash.rs:23`、`:131`、`:208`），as-built 见
`docs/design-final/bash-output-cap.md`。

- **判定依据**：一次 `yes | head -c 500M` 类的输出不把内存/上下文吃穿；已有用例全绿（`bash::tests` 49 个）。
- **落地形态**：每路（stdout / stderr 各自）只留最后 2 MiB；达上限也不杀进程、继续读到 EOF；
  未触及上限时文案与落盘行为逐字节不变。

### 第 2 步 · 投资分析（S–M）—— **先用 skill，不建 crate**

`~/.yushan/skills/company-report` 已能把巨潮年报/季报拉成 Markdown + CSV；`~/.yushan/skills/html-screenshot`
能把报告页渲成 PNG 供 `view_image` 验收。**取数 + 算指标 + 出图三段都已各有一块。**
仍缺的是：① 一份真实报告跑通到底；② **etf 数据源**（`docs/arch/etf-display-tool/` 只有 `context.md`）。

- **判定依据**：一份含图表与结论的 HTML 报告，数据来源可复现。
- **前置未决**（`docs/arch/etf-display-tool/context.md:99`）：报告目录可配 / ECharts CDN 降级 /
  ToolSpec 是否内联 JSON schema 示例 —— 这三条**放进 skill 就绕开了**，不必等立项。

### 第 3 步 · MCP 客户端（L）—— **已降级，先不定**

**降级理由（2026-11-28）**：`ToolPlugin` 已实现（`crates/ys-tool/src/plugin.rs:27`）⇒
接一个外部服务不必专写 adapter；MCP 买的是「一次接 N 个」，而当前已接的外部服务是 **1 个**。
照欠账 A 的同一判据：**第三遍再说**。

若将来重启，前置决策仍是：**外部工具表是否进子表前缀锚**
（`apps/ys-agent/src/toolset.rs:822` 的字节前缀契约）。
- 不进：改动小，但子 agent 拿不到外部工具。
- 进：要保持「基础段在前、追加段在后」的相对顺序不变。

---

### 已完成归档（2026-11-28 校准）—— **勿重做**

以下三项在本台账的旧版里仍列作「未做」，**实际均已落地**。条目从§2 正文移出，
保留一行形态 + 代码落点，以免下一次误判。

| 原步骤 | 实际落地形态 | 证据 |
|---|---|---|
| **页面截图**（旧「第 2 步」） | 装成 `~/.yushan/skills/html-screenshot`（`scripts/shot.py`）；**未建 `apps/yushan-shot/`**，符合「不进核心」决议。剩余只有「屏幕捕获」，归 `TODO.md` §C（两条需求不可合并） | `~/.yushan/skills/html-screenshot/SKILL.md:100`「截完用 `view_image` 看。**这是本 skill 的落点**」 |
| **跨回合推进**（旧「第 4 步」/ 欠账 B） | 不走 `Boundary` 新格 —— `advance` 在**回合结束的那一刻**问「要不要再来一轮」，要就顺序调下一个回合 | `docs/arch/cross-turn-advance/design.md:4`（自标「✅ 已实现」）；`crates/ys-protocol/src/goal.rs:16`（`FollowUp`）、`apps/ys-agent/src/goal.rs:49`（`decide`）、`apps/ys-agent/src/turn_advance.rs:58`（`advance`） |
| **长任务状态：todo + follow-up**（旧「第 5 步」） | `ToolPlugin` 装配缝 + todo store + 注入判据均已落 | `crates/ys-tool/src/plugin.rs:27`、`adapters/tools-todo/src/store.rs:264`、`apps/ys-agent/src/todo_inject.rs:29`；as-built 见 `docs/design-final/todo.md` |

**两条遗留断言的最新状态**（已核销，但字面仍真，防止被当成缺口重查）：

- `Boundary` 仍只有四格（`crates/ys-protocol/src/boundary.rs:12`）—— **不需要改**：推进不走它。
- `DeliveryTarget` 仍零命中 —— 它是**另一个**需求（回合中的输入去向），不是 follow-up 的前置。

### 旁支 · 工具能力的编译期 cfg 门控（M）—— **仅在出现分发需求时做**

结论已核（可行性、边界、成本）：

- **能做**，但 `vec![...]` 的元素位**写不了 `#[cfg]`**（实测 `error[E0658]: attributes on expressions
  are experimental`）；`const &[&str]` 的元素位**可以**。⇒ 工具表要改 `push` 序列。
- **粒度只到"整块能力"**（`web`、`ocr-vision`），不做每工具一个 feature —— 否则 `EXPECTED_ORDER_FOR_TESTS`
  会拆成 2^n 种形态，而它是"顺序即语义"的唯一真值，被 15 处引用
  （`apps/ys-agent/src/toolset.rs:221` 定义；`assembly.rs:425` 与 `toolset.rs:822` 两处断言都依赖它）。
- **硬规则**：cfg 只允许在**段尾追加**，不允许插队 —— 否则子表字节前缀契约断裂。
- **成本在测试不在代码**：`apps/ys-agent/src/toolset.rs:819`（`specs.len(), 11`）、
  `:838`（`parent_specs.len(), 15`）把**基础表元数 / 父表元数**写成了字面量，
  要改成由 `expected_order_for_tests()` 推；`./scripts/par-test.sh` 只跑默认组合
  ⇒ 非默认组合会静默腐烂，除非 CI 加 `--no-default-features` 矩阵。
- **不变量不能动**：`apps/ys-agent/src/toolset.rs:822` 与 `apps/ys-agent/src/assembly.rs:425` 两处
  都断言「父表 JSON 是子表 JSON 的字节前缀」（后者在生产侧），
  cfg 唯一允许的形态是**段尾追加**，插队即破。反过来说：只要守住这条，
  feature 开关就**不需要**改这条断言。
- **现状**：全仓 **0 个 `[features]`、0 处 `cfg(feature)`**，干净起步。
- **判定该不该做**：出现"要给某类用户发一个不带联网能力的二进制"的真实需求。
  在此之前它是**分发形态**问题，不是**能力**问题，不阻塞 G1–G5 任何一项。

---

### 待评 · 会话检索（session search）—— 只记一句，先不动手

**是什么**：用全文检索查**过去的会话**（「上周是不是聊过 X」），而不是只能靠记忆那 24 条 / 4 KB。
Hermes 有这个独立工具
（`tmp/hermes-agent/apps/docs/content/en/user-guide/features/memory.md:254-263`）；它与**学习回路无关** ——
那一轮复盘只重放**本次**会话的快照，不扫历史。两者的分工也写得清楚：
记忆 = 永远在上下文的要点；会话检索 = 按需查具体过去。

**为什么记一笔**：本仓有 253 个会话 / 41 MB（`~/.yushan/sessions/`）但**没有读取路径** ——
只有 `Request::ListSessions`（列目录供 `/resume` 挑），没有按内容检索。
这是个真缺口，但**优先级不高也不阻塞 G1–G5**。

**先记下的边界**：它只能是**只读工具**（模型主动查），不得用于自动提取经验 ——
历史里的事件取证与当下相邻上下文不同，且会重复提取（详见
`docs/arch/knowledge-layers/design.md` §3.1/§3.3）。

---

## 3. 明确不做

| 不做 | 理由 |
|---|---|
| 通用 `http_request` 写侧工具 | `bash` + `curl` 覆盖 90%；只在出现"多步鉴权/重试/分页"真实需求时建（欠账 A 的判据）。**当前计数 1 遍** |
| MCP 客户端（现阶段） | `ToolPlugin` 已能当装配缝；已接外部服务只有 1 个，不到「一次接 N 个」的回本点（§2 第 3 步） |
| 逐工具的编译期 feature | 见旁支：会把唯一真值拆成矩阵，收益只是体积 |
| `tools-finance` crate（现阶段） | 无需求证据；skill 先跑通再说 |
| `apps/yushan-shot/`（屏幕捕获） | 页面渲染已由 skill 解决；屏幕捕获是另一条需求，无真实需求 |
| DE / notebook 类工具 | 无需求证据 |
| ADR-0054 状态板全做 | `docs/TODO.md` §E 第 1 条待裁决；第 2 步（新）之后答案可能变 |

---

## 4. 与现有文档的关系

| 文档 | 关系 |
|---|---|
| `docs/TODO.md` | 互补：它按**已有设计**组织（还差什么），本文按**目标场景**组织（为了干什么）。交叉处已互指 |
| `docs/architecture.md` | 分层与数据流的**全貌**；本文不重复 |
| `docs/extension-points.md` | 新需求的**归类判据**（Event / Tool / Follow-up / 真 Hook）；动手前先过一遍 |
| `docs/architecture.md` §13 与 `docs/design-final/todo.md` | 已落地项的 **as-built**：follow-up / todo / 跨回合推进的当前形态在那里，本文不重复描述 |
