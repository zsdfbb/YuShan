# 知识分层剩下的两层 — 架构设计

## 1. 做成什么样子

**会话中途写到盘上的 `SKILL.md`（编辑器 / 另一个终端 / `bash` 工具）下一回合就能用上**（不必重启），
**`AGENTS*.md` 有了机制性字节上限**（超限整份不进提示词 + 一条看得见的诊断），
**往项目记忆写的那条会告诉模型「这条会进 git」**。

**做完之后新增三件东西**：一段「扫盘 → 字节比对 → 变了才换」的回合边界步骤、
一个 `PROJECT_CONTEXT_BUDGET_BYTES` 常量与它的一条诊断、`remember(scope=project)` 结果里的一句话。
下面就是它们的实际样子；后面各节都是它的论证。

### 1.1 产物一：`~/.yushan/skills/` 里多出一个 skill（外部写盘）后，下一回合的提示词

```
<available_skills>
你可以加载的 skill。每项形如 `- <command>: <description> (location: <绝对路径>)`。
...
- arch-design: 多方案架构设计与选择。… (location: /home/zs/.yushan/skills/arch-design/SKILL.md)
- caveman: 超精简沟通模式。… (location: /home/zs/.yushan/skills/caveman/SKILL.md)
- my-new-skill: 本仓发布流程。 (location: /home/zs/Develop/YuShan/.yushan/skills/my-new-skill/SKILL.md)
</available_skills>
```

新增的这一行（估算 ~110 B）出现在**目录段内**，该段**在 `<role>` 段之前**、不在提示词末尾
（`prompt.rs:48` 的拼装序：base → role → agents → **skills** → channel）。
所以「技能段最末」只对 `build_base_blocks` 的两元组成立，对整个 system prompt 不成立 ——
这一点决定了下面的 D1。

### 1.2 产物二：`<project_context>` 超限时的样子

`~/.yushan/AGENTS.md`（人写的全局约定）与 `<cwd>/AGENTS.md` 合计 ≤ 16 KiB 时，照旧注入。
一旦某一份放不下（按「全局 → 远祖先 → 近祖先 → cwd」顺序累加，`prompt.rs:345` 的
`reverse` 顺序需修正，见 D4b）：

- **那一份整份不进提示词**（不截断一个字节），其余放得下的照常注入；
- 产出一条诊断，**绝不进提示词**（否则自造一次前缀失效），走既有文本通道：

```
[yushan] AGENTS.md 共 27432 B，超过 project_context 总量上限 16384 B（已跳过 1 份，未注入）。
        拆小那份文件，或把细节移到 docs/ 里让它按需读。
```

- 启动期：并入 `startup_hints`（`main.rs:1429`，`skill_diags` 走的就是这条路）；
- 运行期（`/cd` 换仓 / 重扫后重算）：一行 `Outbound::Output` 文本，**不新增协议变体**。

实测本仓今天**零触发**：`AGENTS.md` = 13735 B，`~/.yushan/AGENTS.md` 不存在（`ls` 实测），
合计 13735 B < 16384 B。`docs/architecture.md`（54674 B）**不在封闭名单**（`prompt.rs:344`：
`AGENTS.override.md` / `AGENTS.md` / `YUSHAN.md`），现在根本没被注入。

### 1.3 产物三：`remember(scope=project)` 的结果文本

**请求**（不变，仍是两个 `scope`）：

```json
{"action": "add", "scope": "project", "id": "build-entry", "text": "构建入口是 ./scripts/cargo-build.sh"}
```

**成功回显**（尾部多一句，其余逐字不变）：

```
已记下 build-entry：构建入口是 ./scripts/cargo-build.sh
已用 1/24
（写在 .yushan/memory/MEMORY.md，在工作区内、会进 git）
```

`scope=user` 的结果**一字不改**（`~/.yushan/USER.md` 在仓库外，没有这条提示）。

**失败回显**（沿用既有，不变）：

| 情形 | 回显 |
|---|---|
| `scope` 缺失或不在 `{user, project}` | `未知 scope (...)；合法值只有两个：user、project` |
| 24 条满 | `内存已满 24/24` + 当前索引（既有回灌，`tool.rs` 的 `MemoryReject::message`） |

### 1.4 用户看到的一次会话

1. 用户在会话里说「这仓发布先跑 `./scripts/release.sh`，以后都这样」。
2. 回合末复盘（既定机制）跑完，写出一条；用户看到既有状态行 `✓ 学到 1 条`。
   - 若写的是 `scope=project`，工具结果里多了上面那句「会进 git」——模型与用户都看得见。
3. 用户在另一个终端（或编辑器）建了 `.yushan/skills/release/SKILL.md`，**同一个会话**里问
   「按 release 流程发布」。下一回合边界扫盘发现目录段字节变了 ⇒ 换快照 + 重建 agent ⇒
   这一回合的提示词里已经列出 `release`，`/release` 也能展开。
   > **谁能在会话中写 skill 文件**：目前只有**外部写盘**（编辑器 / 另一个终端 / `bash` 工具）。
   > 复盘回合的工具白名单是 `["remember","read","grep","find","ls"]`（`reflect.rs:26`），
   > **没有 `write`** ⇒ 复盘写不了 `SKILL.md`。本设计不放开这个白名单（见 §9）。
4. 下一次会话（或 `/resume`）：无差别（快照就是从这个盘的目录扫出来的）。
5. 纠错：把那份 `SKILL.md` 改错或删掉 ⇒ 下一回合边界字节比对又发现变化 ⇒ 回到上一版形态。
   人被 `AGENTS.md` 的上限挡住时，按诊断的提示拆小文件；想看原文就在磁盘上直接读那份文件。
6. **绕过新能力的兜底路径**：真值永远是磁盘上的 `SKILL.md` / `AGENTS.md` / `MEMORY.md`。
   扫描或预算只是「这一回合看见什么」，文件本身不受影响；`/resume`、`/cd` 会强制重走一遍。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 技能重扫 = **每回合边界扫盘 + 字节比对，变了才换** | 扫盘是纯本地 IO（实测 35 条、目录段 5984 B），**0 token**；真变了才付前缀重算的代价 —— 「没变就不重建」是唯一必须做的事 |
| **D2** | 换快照走共用的 `rebuild_agent(.., reason)`（`/cd`、`/resume`、技能重扫三方），**不**直接调 `install_agent` | `fixed_prompt_tokens` 由装配期算出（`assembly.rs:323`），不重算会让压缩触发点漂移；`install_agent` 会写 `config.cwd`、错误文案也是 `/cd` 专用的 |
| **D3** | `AgentFactory.catalogue` 换成 `CatalogueCell`（`Mutex<Arc<Catalogue>>`），`snapshot() -> Arc<Catalogue>`；**不**给 `Agent` 加 setter | 工厂是 `&self` 借用（`app_loop.rs:1858`），要能换快照只能内部可变；返回 `Arc` 则 4 处读者改 `&cell.snapshot()` 即零签名变化 |
| **D4** | 人的约定文件：**总量 16 KiB**（单文件不另设限）、**整份跳过 + 可见诊断** | 16 KiB = 技能预算 32 KiB 的 1/2（位置更靠前的段不该比靠后的贵）；实测本仓 13735 B 正好在限内 ⇒ 这条本身**零字节变化** |
| **D4b** | 顺手修正全局/祖先的注入顺序（全局从最后 → 最前） | `prompt.rs:344` 的文档说「全局排在最前」而代码把它 reverse 到了最后；修它**会改一次提示词字节**（升级后首轮全价，一次性） |
| **D5** | `project` 写入的结果文本加一句「会进 git」；**不改工具 spec** | spec 是请求第一段，改它全员缓存作废（`design-learning.md:362` 已有先例）；`.gitignore` 不加（`project` 的语义就是同仓共享） |
| **D6** | **不做**文件监听、不新增依赖 | 监听要引入 `notify`（破「零新依赖」）；扫盘成本可接受（§5 第一行） |

## 2. 模块划分与落点

```mermaid
graph TD
  A[skills::scan / catalogue] --> B[CatalogueCell.swap_if_changed]
  C[Config.skills / skills_omitted] --> B
  B -->|变了| D[rebuild_agent：共用 /cd /resume 重扫]
  D --> E[Agent + limits.fixed_prompt_tokens]
  D --> F[config.skills 同源更新]
  G[prompt::load_project_context] --> H[PROJECT_CONTEXT_BUDGET_BYTES]
  H -->|超限| I[诊断：startup_hints / Outbound::Output]
  J[RememberTool::report] --> K[project 追加「会进 git」]
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `CatalogueCell` | 持有 `Mutex<Arc<Catalogue>>`；`snapshot() -> Arc<Catalogue>`、`swap_if_changed(新) -> bool` | 新 | `apps/ys-agent/src/assembly.rs:69` 附近 |
| `skills::scan` / `catalogue` | 不变（纯函数，重扫直接复用） | 复用 | `apps/ys-agent/src/skills.rs:92,243` |
| `AgentFactory` | `catalogue: Catalogue` → `catalogue: CatalogueCell`；四处读者改 `&self.catalogue` → `&self.catalogue.snapshot()`（`assembly.rs:286,316,415,431`） | 改 | `apps/ys-agent/src/assembly.rs:69` |
| `rebuild_agent` | `/cd`、`/resume`、技能重扫**共用**：`fold_plugins` + `build_role_with_plugins`，**不改 `config.cwd`**，错误文案由调用方给 | 新 | `apps/ys-agent/src/app_loop.rs:1857` 旁（`install_agent` 变成它的一层薄包装） |
| 回合边界重扫 | `handle_prompt` 开头（`expand_skill_invocation` 之前）扫盘 → 变了就 `swap` + `rebuild_agent` | 新 | `apps/ys-agent/src/app_loop.rs:768` |
| `Config.skills` / `skills_omitted` | 与快照同源更新（`load_skills` 已是唯一写者） | 改 | `apps/ys-agent/src/config.rs:805` |
| `load_project_context` | 加总量预算与诊断；返回 `(Vec<ContextFile>, Vec<String>)`；修顺序 | 改 | `apps/ys-agent/src/prompt.rs:345` |
| `try_load` | 有界读（先 `metadata().len()`，超剩余额度整份跳过） | 改 | `apps/ys-agent/src/prompt.rs:375` |
| 诊断通道 | `startup_hints` 多一个 `Option<String>`；运行期走一行 `Outbound::Output` | 改 | `apps/ys-agent/src/main.rs:1429` |
| `RememberTool::report` | `Scope::Project` 分支追加一句 | 改 | `adapters/tools-memory/src/tool.rs:24` |

依赖方向不变：`tools-memory` 只拼字符串，不认识 `ys-loop` / `ys-runtime` / `ys-component`；
`ys-protocol` 的 `Outbound` / `AgentEvent` 变体集合**不变**。

## 3. 关键数据流

```
回合边界（handle_prompt 开头，expand_skill_invocation 之前）：
  roots = Config::default_skill_roots(config.cwd)          // 含 /cd 换仓后的新根
  (entries, diags) = skills::scan(roots)
  fresh = skills::catalogue(entries, Budget::default())
  if cell.swap_if_changed(fresh) == false:
      return                    // 字节没变 ⇒ 不重建 ⇒ 不付前缀代价（绝大多数回合走这里）
  rebuild = fold_plugins(&factory, todo, memory, config.cwd)  // 既有的插件折表
  built = factory.build_role_with_plugins(config.cwd, role, Some(rebuild))
      ↘ 失败：**不** swap、保留旧 agent + 旧快照，一行诊断进 lines（绝不半换）
  *agent = built.agent; *subagent = Some(built.subagent); *exec = built.exec
  config.skills = fresh.entries; config.skills_omitted = fresh.omitted
  // 注意：**不碰 config.cwd / 不写 meta** —— 那两个属于 /cd 与 /resume

装配期（build_base_blocks）：
  (files, diags) = load_project_context(cwd)     // 总量 16 KiB，超限整份跳过
  files 顺序 = [全局, 远祖先 … cwd]
  diags 非空 ⇒ 启动期并入 startup_hints / 运行期一行 Outbound::Output（不进提示词）

remember(scope=project)：
  store.add_in(..) → Ok(entry) ⇒ report() 追加「会进 git」那一行
                   ↘ Err(..)   ⇒ 既有 MemoryReject 文案不变
```

## 4. 有界性与可测不变量

- **M1 · 不变不重建**：盘上内容不变时 `swap_if_changed == false`，`agent.system_prompt()` 与
  `limits.fixed_prompt_tokens` 一字不改。变异靶：删掉字节比对（每回合无条件 rebuild）⇒ 断言红。
- **M2 · 重算固定开销**：交换后 `agent.fixed_prompt_tokens() == fixed_prompt_tokens(prompt, specs)`。
  变异靶：沿用旧 `limits` ⇒ 红。
- **M3 · 前缀不变**：重扫前后，`<available_skills>` 起点之前的字节逐字节相等（复用
  `prompt.rs:1680` 的 `fnv1a64` 锚思路）。变异靶：把可变内容挪进更前面的段 ⇒ 红。
- **M4 · `/skill` 与目录段同源**：交换后 `config.skills` 与 `cell.snapshot().entries` 相等。
  变异靶：只更新其中一处 ⇒ 红。
- **M4b · 重扫不碰 cwd**：重扫前后 `config.cwd`、`config.meta_agent`、会话 meta 一字不改。
  变异靶：改走 `install_agent`（它会写 `config.cwd`）⇒ 红。
- **M4c · `snapshot()` 不 clone 内容**：连续两次 `snapshot()` 得到同一个 `Arc`（`Arc::ptr_eq`）。
  变异靶：返回 `Catalogue` 的 clone ⇒ 红。
- **M5 · `/cd` 必换根**：切到有 `.yushan/skills` 的新仓后能看见它（关掉 `session-cwd-switch` D6 的已知副作用）。
  变异靶：`/cd` 不重扫 ⇒ 红。
- **M6 · 总量上限生效**：5 级各 8 KiB 的 `AGENTS.md` ⇒ 注入总字节 ≤ 16 KiB + 包装，诊断条数 == 被跳过份数。
  变异靶：按单文件算预算 ⇒ 红。
- **M7 · 不截断**：被跳过的文件内容**任何 64 字节窗口**都不出现在 prompt 里。
  变异靶：改成截断注入 ⇒ 红（这正对 Codex 被批评的那条）。
- **M8 · 不静默**：超限必有诊断且含文件名与字节数。变异靶：静默跳过 ⇒ 红。
- **M9 · 上限是机制不是配置项**：`PROJECT_CONTEXT_BUDGET_BYTES` 不出现在 `config.toml` 键表。
- **M10 · 注入顺序**：`load_project_context` 返回序 `[全局, 远祖先, …, cwd]`（全局最前、cwd 最后）。
  变异靶：保留现在的 `files.reverse()` ⇒ 红。
- **M11 · 工具面不变**：父/子表 spec 的 JSON 字节与顺序逐字节相等。
  变异靶：把「会进 git」写进 spec 描述 ⇒ `fp_parent` 锚红（`toolset.rs:923`）。
- **M12 · 落点提示只对 project**：`remember(scope=project)` 结果含「会进 git」，`scope=user` 不含。
- **M13 · 重扫失败不半换**：`build_role_with_plugins` 失败时快照与 agent 都是旧的（先 build 再 swap）。
  变异靶：先 swap 再 build ⇒ 红。

> 协议未扩（`Outbound` / `AgentEvent` 变体集合）不列为本设计的靶：本设计根本不碰协议层，
> `request.rs` 的既有 roundtrip 断言已经守住了。

## 5. 成本基线

| 形态 | 每回合 | 每会话（40 轮 / 60k 历史） | 依据 |
|---|---|---|---|
| **选中**：扫盘 + 字节比对，变了才换 | 扫 N 个 `SKILL.md` 前 4 KiB ⇒ 估算 ≤140 KiB 本地 IO、0.3–1.5 ms、**0 token**；未变 ⇒ **0** | 0 次失效 = 0；1 次失效 = 重算 **skills 段之后全部内容**（role + agents + channel）+ **全部历史** | 目录段 **5984 B / 1496 est token 实测**（按 `skills.rs:243`+`prompt.rs:250` 复算本机 35 条）；IO 是**估算**。**N = 两个扫描根的条目之和**（本机 39，项目根不存在），`scan_root` **只下一层** |
| 否①：每回合无条件 rebuild | 每轮一次前缀失效 | 40 次失效 | 估算（同上口径 × 40） |
| 否②：把技能目录改尾注入 | 1496 est token × 每轮全价 | ≈ 60k token-eq | 估算；且与 `knowledge-layers/design.md` §6.1 的既有裁决冲突（技能目录是常驻段） |
| 否③：`/skills reload` 手工命令 | 0 | 用户不敲就 0 | 定性：会话中写 skill 的主路径又看不见 |
| 限制前的 `<project_context>` | 13735 B ≈ **5650 est token**（本仓实测+复算） | — | 无上界（逐级全收，各级之和不可控） |
| 限制后 | ≤ 16 KiB ⇒ ≤ **4096 est token**（全 ASCII）/ ≤ 9556（全 CJK） | 同左 | 两个值按 `crates/ys-loop/src/token.rs:23` 的公式复算 |

**本仓今天零触发**：13735 B < 16384 B；`~/.yushan/AGENTS.md` 不存在（`ls` 实测）。
> 注：D4b（顺序修正）**会**改一次提示词字节 ⇒ 升级后第一轮全价（一次性，与预算本身无关）。

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| 技能段**不在提示词末尾**（后面还有 role/agents/channel） | 重扫不只废「技能段之后的一点点」，会废掉它后面全部内容 + 全部历史 | 技能目录真的变了 | 只做「字节变了才换」并接受那一次必然的代价（D1）；**动手前必须先验证**：确认 role/channel 段在常态下是否恒空（多数会话应是），若是则现实损失为 0 |
| 每回合扫盘 | 网络盘 / NFS 上的 cwd 放大到几十 ms | 工作区在网络文件系统 | 只读 `HEAD_BYTES` 前缀、只管两级根；扫盘在回合边界不在工具循环内 |
| `CatalogueCell` 是一个可变点 | 破了 §8 ①「提示词字节运行期永不改」的唯一豁免口，可能被后来的改动扩大 | 有人往 cell 里塞别的东西 | M1/M2/M3 三条不变量 + 既有 `main_system_prompt_body_is_byte_stable` 一起守；文档写死「cell 只放 catalogue」 |
| 16 KiB 会整份跳过一份 25 KiB 的 `AGENTS.md` | 用户以为约定生效了其实没生效 | 有人把 AGENTS.md 写很大 | 诊断必须显眼（启动期 hint + 运行期一行）；同时提示「拆小 / 移进 docs/ 按需读」 |
| 重扫触发 `rebuild_agent` 会重建工具表 + 重探测 | 有运行期状态可能丢；粗暴重建会打断正在进行的进程内句柄 | 每回合最多一次，且只在字节真变时 | `set_context_window` 每回合开头无条件重灌（`app_loop.rs:2468`，实测已在），所以窗口不丢；其余状态落地前逐个核对 |
| 重扫的错误文案 | 直接调 `install_agent` 会报「无法切换到工作区」（`app_loop.rs:1873`）——重扫时用户没切工作区 | 任何一次重扫失败 | 抽 `rebuild_agent(.., reason)`，错误文案由调用方给（D2） |
| TOCTOU：`metadata().len()` 之后文件被改大 | 读进超预算内容 | 有人在扫描瞬间编辑文件 | 接受（人写文件、不在热路径）；要堵得用 `take()`，代价是回到「读一半」形态 |

## 7. 测试矩阵

对应 `docs/design.md` §12。

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元 | `unchanged_catalogue_does_not_swap` | M1 |
| 单元 | `swap_recomputes_fixed_prompt_tokens` | M2 |
| 单元 | `swap_keeps_prompt_prefix_before_skills` | M3 |
| 单元 | `config_and_catalogue_same_truth` | M4 |
| 单元 | `rescan_does_not_touch_cwd_or_meta` | M4b |
| 单元 | `snapshot_reuses_the_same_arc`（`Arc::ptr_eq`） | M4c |
| 集成 | 造 `.yushan/skills/new/SKILL.md` ⇒ 下一回合目录段含它 | M1、M3、M4 |
| 集成 | `/cd` 到有 skills 的仓 ⇒ 新仓条目可见 | M5 |
| 集成 | 重扫失败（插件折表失败）⇒ 快照与 agent 都还是旧的 | M13 |
| 单元 | `project_context_never_exceeds_budget`（5×8 KiB） | M6 |
| 单元 | `over_budget_file_not_partially_injected` | M7 |
| 单元 | `over_budget_is_never_silent`（诊断含文件名与字节数） | M8 |
| 单元 | `budget_is_a_mechanism_not_a_config_key` | M9 |
| 单元 | `project_context_order_is_global_first_cwd_last` | M10 |
| 单元 | `tool_specs_bytes_unchanged`（`fp_parent` 锚） | M11 |
| 单元 | `remember_project_result_mentions_git` / `remember_user_result_does_not` | M12 |
| 既改用例 | `project_context_search_list_is_closed`（`prompt.rs:1129`）随签名改：`.iter()` → `.0.iter()` | M6 的回归面 |

## 8. 决策与否决理由

### 候选方案（三份，各一句话形态）

| 候选 | 一句话形态 | 采纳 | 它自己认领的代价 |
|---|---|---|---|
| **A 最小复杂度** | 不作字节比对：写路径后触发、复用 `install_agent` 重建；约定文件 32 KiB 总量 | **否决**它的触发判据、`install_agent` 直调与 32 KiB；采纳「重装配要重算 `fixed_prompt_tokens`」这个观察 | 重建会丢运行期状态（`set_context_window` 那条实测不成立）；无 `/skills reload` 时手工建 skill 看不见 |
| **B 可扩展优先** | `LayerSource` + `LayerStore` 抽象、`Arc<RwLock<Catalogue>>`、显式 `/skills reload` 新 `Request` 变体、64 KiB 总量 | **否决**其抽象与显式命令；借用「空快照不覆盖旧快照」 | 为「将来加记忆重扫」付今天的钱；`/skills reload` 与 `skill_fallback` 抢名字易错 |
| **C 前缀与成本优先** | 每回合扫盘 + 字节比对、`CatalogueCell`、16 KiB 总量、不改 spec 只改结果文本、补顺序 bug | **采纳为主**：D1/D3/D4/D5/D6 | 放弃 `/skills reload`、放弃单文件上限、接受一个 `Mutex` 可变点 |

### D1 技能重扫：每回合边界扫盘 + 字节比对，变了才换

候选 A 的「只在写过文件后重扫」的判据不成立：`reflect::count_writes` 只数 `remember` 的成功结果
（`reflect.rs:185`，判据是 `content.starts_with("已")`），不覆盖任何写文件工具。改用字节比对则判据与真相同源。

**否决 A/B 的「显式 `/skills reload` 命令」**（只在这里论证一次，§1.5 D6 与 §9 不再重说）：
会让「会话中学到新做法」的主路径又看不见。若选它，会观察到：

| 若选 `/skills reload`，会观察到 | 依据 |
|---|---|
| 会话里新建 `SKILL.md` 后，模型在同会话里仍找不到它，用户得自己敲一条命令 | `app_loop.rs:777` 的展开读 `config.skills`（启动期快照） |
| 新命令要走 `Request` 枚举 + TUI 命令表 + `parse` 优先级，且 `/skills` 已被 `skill_fallback` 共用（`commands.rs:57,281,542,1214`） | 一处顺序写错就静默降级成「未知命令」 |

**否决「每回合无条件重建」**：盘内容不变也会每回合付一次前缀重算（见 §5 否①）。

### D2 换快照走共用的 `rebuild_agent`，**不**直接调 `install_agent`

`limits.fixed_prompt_tokens` 由装配期算出（`assembly.rs:323`）并被压缩触发判据消费
（`main.rs:1403`），只换 `Catalogue` 不重算 ⇒ 触发点漂移。`Agent.system_prompt` 是构造期
固定字段（`crates/ys-runtime/src/agent.rs:59`）——**不给它加 setter**，那是「无状态执行器」的边界。

**否决「直接复用 `install_agent`」**（候选 A 的取法）：

| 若选 `install_agent`，会观察到 | 依据 |
|---|---|
| 重扫时也执行 `config.cwd = target_path`（现在是巧合相等） | `app_loop.rs:1878` |
| 重扫失败时报「无法切换到工作区（…）」——用户没切工作区 | `app_loop.rs:1873` |

⇒ 抽 `rebuild_agent(factory, .., cwd, role, reason)`，`install_agent` 变成它的薄包装（多写 cwd）。

### D3 `CatalogueCell`（`Mutex<Arc<Catalogue>>`），不给 `Agent` 加 setter

`install_agent` 取 `&AgentFactory`（`app_loop.rs:1858`）⇒ 要能换快照只能内部可变。
**否决 B 的 `Arc<RwLock<Catalogue>>`**：4 个读者（`assembly.rs:286,316,415,431`）各自处理锁；
一个 cell 只暴露 `snapshot()` / `swap_if_changed()`。**否决 B 的 `LayerSource` 抽象**：
为「将来加记忆重扫」付今天的钱，而记忆重扫今天不在需求内。

**`snapshot()` 返回 `Arc<Catalogue>`**（不是 clone）：返回 clone 时每读一次就复制 35 个条目里的
`String` + `PathBuf`；而 `&Arc<T>` 自动 deref 成 `&T` ⇒ 4 处读者改成 `&cell.snapshot()` 零签名变化。

### D4 人的约定文件：总量 16 KiB，整份跳过 + 可见诊断

**否决 32 KiB（A、且与 Codex 一致）**：位置更靠前的段（第 3 段）不该比靠后的（第 5 段 skill）
更贵；实测本仓 13735 B 在 16 KiB 内 ⇒ 零触发，不误伤。**否决 64 KiB（B）**：`docs/architecture.md`
54 KB 不在封闭名单，64 KiB 只会让真正的失控（多个祖先文件叠加）更晚被发现。

**否决截断**（Codex 的做法）：静默丢半篇比「整份不进 + 一条诊断」更坏；`knowledge-layers/design.md` §5.4
的口径是「超了就拒绝、不静默截断」，L1 是人写的（不能拒写）⇒ 读侧唯一等价的「拒绝」是整份不注入。

### D4b 修正注入顺序（独立一条：它**会**改提示词字节）

`prompt.rs:344` 的文档说「全局排在最前」，但代码先把全局 push 进 `files` 再走 cwd→根，
最后 `files.reverse()`（`:371`）⇒ 全局实际落在**最后**。按 §2.3「越靠后越不稳」，
现在最不稳的 cwd `AGENTS.md` 排在稳定的全局之前 ⇒ 改成 `[全局, 远祖先, …, cwd]`。

**知情地接受**：会改一次提示词字节 ⇒ 每个用户升级后第一轮全价（一次性，`design-learning.md:362` 有先例）。
**否决「只改文档不动顺序」**：那会把「文档与行为不一致」永久留下，而这正是本次发现它的原因。

### D5 落点提示只进结果文本，不改工具 spec

**否决「改 spec 描述」**：spec JSON 是请求第一段，改一次全员缓存作废（`design-learning.md:362`）。
`.gitignore` 不加 `.yushan/memory/` 的理由属既有口径（`persistent-memory/design.md:395` + context.md S6），
不重复论证：「换个仓库就不成立、但同仓其他人也该看到」就是 `project` 落点的全部语义。

### D6 不做文件监听、不新增依赖

`skills.rs` 模块头写死「零新依赖」；监听要引入 `notify`/`inotify`。扫盘成本可接受（§5 第一行）。

## 9. 明确不做

- 不做 `/skills reload` 命令（否决理由见 §8 D1）；要走时接口在 §10。
- 不做文件监听 / inotify —— 破「零新依赖」。
- **不把 `write` 加进复盘白名单**（`reflect.rs:26`）—— 那是扩大自学习权限的独立 ADR，
  与 `design-learning.md` §9「不做技能正文的自动改写」一致。
- 不截断 `AGENTS*.md` —— D4。
- 不把 `.yushan/memory/` 加进 `.gitignore`、不改 `remember` 的 spec —— D5。
- 不加单文件上限（总量才是承重的量）—— D4。
- 不把 16 KiB 做成配置项 —— §8 ③「上限是机制不是配置项」。
- 不给 `Agent` 加 `set_system_prompt` —— D2/D3。

## 10. 若将来要动，接口在哪

- **技能重扫的触发面**收在 `app_loop` 的一处调用里 —— 要加 `/skills reload` 只加一个 `Request` 变体 + 一次直调。
- **`CatalogueCell`** 是唯一可变点：要加第二个可变知识层（记忆）时在这里扩，**不要**再开一个 cell。
- **预算常量** `PROJECT_CONTEXT_BUDGET_BYTES` 是模块级常量 —— 将来要「按仓配」才动它（那会破 §8 ③，需先改设计）。
- **诊断通道**已统一到「启动期 `startup_hints` / 运行期一行 `Outbound::Output`」—— 新诊断照此走，不要 print。

## 11. 相关文档

- [`context.md`](./context.md) — 上下文与约束（arch-explore）
- [`../knowledge-layers/design.md`](../knowledge-layers/design.md) — 顶层五层模型（§2.3 段序、§5.4 有界、§8 不变量）
- [`../knowledge-layers/design-learning.md`](../knowledge-layers/design-learning.md) — 自学习回路设计（先例：改一处文案全员缓存作废）
- [`../../adr/0098-self-learning-reflection-loop.md`](../../adr/0098-self-learning-reflection-loop.md) — 自学习回路决策
- [`../../adr/0099-skill-rescan-and-context-budget.md`](../../adr/0099-skill-rescan-and-context-budget.md) — 本设计的决策记录
