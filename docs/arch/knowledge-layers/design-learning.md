# 自学习回路（复盘）— 架构设计

> 产出：`/arch-design`（2026-12-26）。输入：[`context.md`](./context.md)（arch-explore）、
> [`design.md`](./design.md)（顶层设计，proposed，定五层知识与判据）。
> 同类软件调研：Hermes Agent（见 `tmp/hermes-agent-knowledge-and-self-learning.md`）、Letta sleep-time agents、
> Mem0 / Zep 的生产记忆架构。**本文所有 token 数字均为量级估算**（算式见 §5），基线 `master` @ 7399195。
> 决策记录：[ADR-0098](../../adr/0098-self-learning-reflection-loop.md)。

**一句话结论**：回合结束后，**用父 agent 自己**（同 system prompt 字节、同模型、同工具表）再跑一个回合，
输入是「父会话历史 + 一条『回顾一下』指令」；工具限制在**运行期**做（不裁剪工具表，否则前缀作废）；
结果**不回灌**主会话。攒下的东西落进三处：用户画像、项目记忆、技能文件。

---

## 1. 做成什么样子

**做完之后新增三件东西**：一个磁盘文件 `~/.yushan/USER.md`；一个 `remember` 工具的必填 `scope` 参数；
一个只在回合之后跑一次的「复盘回合」（用户看不见它，但它会往记忆里写字）。

### 1.1 产物一：`~/.yushan/USER.md`

放在用户级顶层（与 `~/.yushan/AGENTS.md` 同级），**不是** `~/.yushan/memory/USER.md`。

```text
- 用户偏好中文回复，代码标识符用英文 (lang-zh)
- 回复先给结论再给理由，不要开场白 (concise)
- 用户在 macOS 上用 zsh，构建入口是 ./scripts/cargo-build.sh (build-entry)
```

一行一条，格式与 `MEMORY.md` 逐字相同：`- {text} ({id})`。坏行静默丢弃（同 `MEMORY.md`）。
条数上限 24、单条 160 字节 —— **与项目级记忆同一套常量**，不新造配额体系。
不设「整个渲染块 4 KB」这道闸：24 × 160 = 3,840 B，**永远触发不了**（review S1）。

**为什么单独一份文件**：它进**稳定前缀**（常驻、命中缓存），而记忆进**会话尾部**（每会话注入一次、全价）。
两种待遇不能塞进同一个文件（顶层设计 §6.1）。

### 1.2 产物二：注入到上下文里的两段

**用户画像** —— 常驻稳定前缀，作为 `<project_context>` 之后独立的一段（进 `build_base_blocks`）：

```
<user_profile>
- 用户偏好中文回复，代码标识符用英文 (lang-zh)
- 回复先给结论再给理由，不要开场白 (concise)
</user_profile>
```

约 200 字节 / 60 est token，**常驻**；按缓存命中计价（0.1×），每轮增量约 6 token。

**画像为空时这一段一字不加**：不渲染 `<user_profile>` 标签、不渲染空行 —— 同既有
「空 `catalogue` 的输出是任何非空输出的逐字节前缀」的不变量（M8）。

**它只在装配时构建**：`build_base_blocks` 的产物进 `Agent` 的 `system_prompt`，会话中途不再重建。
⇒ **写 `USER.md` 的生效时机是下一次装配**（下次启动 / `/resume` / 切换角色），**不是下一轮**。

**记忆索引** —— 原有的那段不变（`<memory_index v1 fnv1a:…>`），每会话注入一次到尾部；
写 `MEMORY.md` 之后**哈希变了**，下一个回合自动重注一份新的（`memory_inject::should_inject` 已实现，零改动）。
**两个落点的生效时机不同**：`MEMORY.md` 下一轮，`USER.md` 下一次装配 —— 这是它们待遇不同的直接后果（顶层设计 §6.1）。

### 1.3 产物三：`remember` 的请求与回显

**请求**（`scope` 必填，新增字段）：

```json
{
  "action": "add",
  "scope": "user",
  "id": "concise",
  "text": "回复先给结论再给理由，不要开场白"
}
```

**成功回显**：

```
已记下 (concise)：- 回复先给结论再给理由，不要开场白 (concise)
已用 3/24
```

**失败回显**（全部拒绝写入，不静默降级）：

| 情形 | 回显 |
|---|---|
| 缺 `scope` | `缺少 scope（user / project 之一）：user 写 ~/.yushan/USER.md（用户画像），project 写本仓库记忆` |
| `scope` 非法值 | `未知 scope (global)；合法值只有两个：user、project` |
| `scope=user` 但上限满 | `已满 24/24，先 retire 一条再写；当前索引：<user_profile …>` |
| 超 160 字节 | `这条 213 B 超过 160 B，请压成一句` |

被拒时**回喂当前内容**（同 `MemoryReject::Full` 的既有形状），不回喂就没法腾地方。

### 1.4 用户看到的一次会话

**普通回合（自动回路）**

1. 用户启动 `ys-agent`（自学习**默认开**，无需任何配置）。
2. 用户问一个任务，agent 干完，回合结束。**用户看不到任何额外动作** —— 计数 +1，未到阈（10）⇒ 什么都不跑。
3. 这样过了一个星期、攒够 10 个用户回合。第 10 个回合结束时阈值到了：
   **TUI 状态行**短暂出现一段 `⟳ 复盘中…`（最多 2 秒，跟那次同步 await 同生共死）；
   **评测完**变成 `✓ 学到 1 条` 持 3 秒，然后消失。没学到就只闪 `⟳ 复盘中…` 不报结果。
   （侧栏「在跑」栏也可以一行 `复盘`，与子 agent 的 handle 并列 —— 但它只在跑的那一瞬在，不常驻。）
4. 复盘判断这次学到一条「回复别啰嗦」：调 `remember(scope=user, …)` 写进 `USER.md`。**两个计数归零**。
5. **同一会话内还没有变化**：`USER.md` 进的是稳定前缀，而前缀只在装配时构建 ⇒
   它要等到**下一次装配**（下次启动 / `/resume` / 切换角色）才进系统提示。
   （对比：若它写的是 `scope=project` 的 `MEMORY.md`，**下一轮**就会因索引哈希变化自动重注 —— 两个落点的生效时机不同，见 §1.2。）
6. 下一次启动后：`<user_profile>` 段出现在稳定前缀里（前缀命中缓存），用户发现回答变短了。

**用户主动教它（D9）**

7. 用户在会话里说「以后都这么干」⇒ **当回合就跑一次复盘**（不等计数）；
   或敲 `/remember 回复先给结论` ⇒ 直接写一条（不过模型）。
8. 纠错路径：用户直接编辑 `~/.yushan/USER.md`（它是普通 Markdown），或在会话里让 agent `remember(action=retire, scope=user, id=…)`。
9. 绕过兜底路径：任何一个开关都关得掉；关掉之后 `remember` 仍可手工调用，真值仍在磁盘的那个文件里。

### 1.5 `Outbound` 里那段可见性

复盘跑的时候，TUI 上能看到两段：

**状态行**（`status_segments` 里插一段，排在 token 段之前）：

```
⏳ Working…  第 3 轮  本回合 12s  ↑12.4k ↓3.1k  缓存 87%  ⟳ 复盘中…
```

跑完之后（结果已知时）：

```
✓ 学到 1 条  general  ·  deepseek-chat  第 3 轮  本回合 14s  ...
```

**只有两种形态，不做历史**：`⟳ 复盘中…`（在跑）→ `✓ 学到 N 条` / `✓ 学完，没值得记的`
（3 秒后消失，复用 `App.status_note` 的 TTL 机制：`crates/ys-tui-coding/src/app.rs:46`）。

**数据从哪来**：`Outbound::Output` 自带的一条纯文本（不是新事件类型）—— 同 `/compact` 的
两条 `Outbound::Output`（先开始行、再收场行，`crates/ys-protocol/src/request.rs:81`）；
**不新增 `AgentEvent` 变体、不新增 `Outbound` 变体、不碰 TUI 协议**。
若状态行挤不下（窄终端），它按现有 `status_fit` 规则先被剥（排 token 段之后）。

**两条入口的分流**（`-p` 的 stdout 不能脏）：

| 入口 | 去向 |
|---|---|
| TUI | 状态行（`status_note`） |
| `-p` / `--json` | **stderr**：**绝不进 stdout** |

先例就是启动期提示（`apps/ys-agent/src/main.rs:1393`）：TUI 下它是 `Outbound::Output`，
`-p` / `--json` 下是 stderr 若干行。同一手法、同一拦截点。
结果行的数量从哪来：复盘回合结束后数**本回合成功写入的条数**（`remember` 的 `Ok` 结果计数），
写入 0 条（或复盘没到就超时）⇒ `✓ 学完，没值得记的`。

### 1.6 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 复盘 = **父 agent 原样再跑一回合** | 只有前缀逐字节一致才命中缓存（0.1×）；另建 system 或裁工具表都会废掉前缀 |
| **D2** | 工具限制走 **`ApprovalHandler` 运行期拒绝** | 已存在的 trait（`ys-loop/src/basic.rs:990`），不改工具表、不改提示字节 |
| **D3** | 结果**不回灌**主会话 | 不进 jsonl、不起父回合；学到的通过下一回合的索引重注可见 |
| **D4** | 复盘**不新增 crate**，落在 `apps/ys-agent` | 它需要父的 system prompt、工具表、审批器、模型，这些只有 app 层有；拆成 crate 要把四样穿一遍边界 |
| **D5** | 三处落点：`USER.md` 独立一份 + 项目记忆 + 技能 | 变化频率决定待遇：画像常驻前缀、记忆尾部注入、技能目录一行 |
| **D6** | `remember` 加**必填** `scope` | 落点由参数决定而不是工具名：模型知道主题，工具表不知道 |
| **D7** | 自学习**默认开**，记忆随之默认开 | 用户价值；默认关等于没有。可关，且关掉后行为回到今天 |
| **D8** | 触发 = **两个跨回合计数器**（用户回合 10 / 工具轮次 15）+ **写后清零**；同步 await + 2s 硬超时 | 照 Hermes 的频次口径。回合内 `rounds>=3` 几乎每个干活回合都够 ⇒ 稀疏一个量级 |
| **D9** | **用户可显式让它学**：会话里说「记住 X」/ `/remember` 两类入口 → **当回合直接跑一次复盘或直接写** | 自动回路是兜底，不是唯一路径；用户知道什么时候该学 |
| **D10** | 可见性走 **`Outbound::Output` 状态行**：`⟳ 复盘中…` → `✓ 学到 N 条` | 不新增事件/协议变体；复用 `status_note` 的 TTL 机制（`app.rs:46`） |

---

## 2. 模块划分与落点

```mermaid
graph TD
  A[app_loop / main 三处回合结束] --> B[reflect::maybe_run 判据]
  B -->|Run| C[reflect::run 复盘回合]
  C --> D[ApprovalGate 运行期白名单]
  C --> E[memory_session 快照 + 指令]
  C --> F[remember 工具 → MemoryStore]
  F --> G[(~/.yushan/USER.md)]
  F --> H[(<cwd>/.yushan/memory/MEMORY.md)]
  I[prompt::build_base_blocks] --> J[<user_profile> 常驻段]
  G --> I
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `reflect` | 判据纯函数、复盘回合装配与执行、白名单审批器 | 新 | `apps/ys-agent/src/reflect.rs` |
| `UserProfile` 层 | `USER.md` 的读/写/渲染 + 配额 | 改 | `adapters/tools-memory/src/store.rs:142`（`Layer` 加第三变体） |
| `scope` 参数 | `remember` 的落点选择、文案与校验 | 改 | `adapters/tools-memory/src/tool.rs:110`（`parse`）+ `:34`（spec 描述） |
| 画像渲染 | `user_profile_block()` 纯函数（空则空串） | 新 | `adapters/tools-memory/src/render.rs`（同 `index_block` 形状） |
| 常驻段 | 把画像块拼进稳定前缀 | 改 | `apps/ys-agent/src/prompt.rs:120`（`build_base_blocks`） |
| **`Agent` 访问器** | **暴露 `specs()` 与 `limits()`**（M1 断言与「limits 用父的」都靠它） | **改** | `crates/ys-runtime/src/agent.rs:122`（`tool_names` 旁） |
| 开关 | `learn` 顶层布尔键，缺省 `true` | 改 | `apps/ys-agent/src/config.rs:537`（`memory_enabled` 旁） |
| **计数器** | **两个**：用户回合 / 工具轮次；写后清零 | 新 | `apps/ys-agent/src/reflect.rs`（`ReflectState`） |
| **清零挂钩** | 模型自己调了 `remember` ⇒ 两个计数都清零 | 改 | `apps/ys-agent/src/app_loop.rs`（回合末扫 `remember` 的 `ToolUse`，同 `memory_inject.rs:118` 的扫法） |
| **用户显式入口** | 会话内说「记住…」/ `/remember` | 改 | `apps/ys-agent/src/capabilities.rs`（命令）+ 触发点附近（关键词） |
| **可见性** | `⟳ 复盘中…` / `✓ 学到 N 条` 两段状态行文案 | 改 | `apps/ys-agent/src/reflect.rs` 产 `Outbound::Output`；`crates/ys-tui-coding/src/draw.rs:1269`（`status_segments`）加一段 |
| 触发点 | 三处回合结束后各一行 | 改 | `app_loop.rs:779`（TUI `handle_prompt` 内）、`main.rs:2493`（`-p`）、`main.rs:2519`（`--json`） |
| 工具提示 | `remember` 的 snippet/guideline 加 `scope` 说明 | 改 | `apps/ys-agent/src/tool_prompts.rs:397` |
| **测试夹具** | **12 处 `json!({"action": "add", …})` 补 `scope`**（破坏性变更的连带成本） | 改 | `adapters/tools-memory/src/tool.rs` 多处 + `apps/ys-agent/src/memory_inject.rs:184` |

**依赖方向**：`reflect` 在 app 层（最右），可以用 `ys-runtime` / `ys-tools-memory` / `ys-loop`；
`tools-memory` 不认识 `ys-loop` / `ys-runtime`（模块头既有约束，不动）。
**不新增 crate**：理由见 D4。

**两个新访问器为何必需**：`Agent` 现在只暴露 `tool_names()` / `context_window()` /
`fixed_prompt_tokens()` / `system_prompt()`（`crates/ys-runtime/src/agent.rs:122-146`）——
拿不到工具表的 spec JSON（M1 的断言靠它），也拿不到 `RunLimits`（§3 的「limits 用父的」靠它）。
不补这两个，复盘只能从 `Config` 重算一份 limits，那就无法断言「与父一致」。

## 3. 关键数据流

```
回合结束（TUI / -p / --json 三处之一）
  ↓ 取本回合：RunResult { rounds, stop_reason, final_message } + 历史快照
  ↓ 先复位：本回合模型自己调过 `remember` ⇒ 两个计数都清零（写后清零）
判据 should_reflect(learn 开关, 两个计数是否过阈, 历史估算 token, 收场是否 Completed)
  ├─ false → 返回（零成本）
  └─ true  → 取父的 system prompt 字节 / model Arc / specs / limits / cwd + 快照会话历史
              ↓
             装配一个 Agent（与父同源）：
               system_prompt = 父的 system_prompt() 原样拷贝
               approval      = ApprovalGate{allow: ["remember","read","grep","find","ls"]}
               tools         = 同源重建（同 workspace / 同 probes / 同 allow 规则）⇒ spec JSON 逐字节等
               limits        = 父的 limits（max_rounds 压到 6，wall_clock 压到 30s；复盘轮数不递归）
              ↓
             会话 = MemorySession::new() + replace_all(父历史快照)
                    + push 一条 Role::Harness「回顾上面，有什么该记的」
              ↓
             run_turn（事件 → NoopEventSink；不写 jsonl；不碰 wiring 的 session）
              ├─ 模型调非白名单工具 → ApprovalGate 返回 Denied → 该调用变成一条错误结果回给模型
              │                       → 模型在同一个回合内改走白名单路径
              ├─ 模型调 remember → 与主会话**同一个 Arc<MemoryStore>** → 镜像与磁盘一致
              └─ 回合结束 → 整个 MemorySession 丢弃
  ↓
两个计数清零（刚学过就不马上再学）；下一回合的 inject_turn_boundary 发现索引哈希变了 → 自动重注
```

**两个跨回合计数**（照 Hermes 的频次口径，不是「回合内轮数」）：

| 计数 | 何时 +1 | 阈值 | 对应什么知识 |
|---|---|---|---|
| `turns_since_memory` | 每个**用户回合**结束 | **10** | 用户画像 + 项目记忆（「与人打交道的频次」） |
| `iters_since_skill` | 每次**工具调用迭代** | **15** | 技能（「做完一件复杂事的频次」） |

两者任一过阈就触发一次复盘；**复盘后两个计数都清零**。
**写后清零（更重要的一半）**：本回合模型自己调过 `remember` ⇒ 两个计数也清零（Hermes `tool_executor.py:729-731`）——
模型已经自觉在学了，就不必再催。

**用户显式入口（D9）** —— 自动回路是兜底，不是唯一路径：

| 入口 | 行为 |
|---|---|
| 会话里说「记住 X」「以后都这样」 | 关键词命中 ⇒ **当回合直接跑一次复盘**（不等计数） |
| `/remember <文本>` | 直接写一条（跳过模型，落哪个 `scope` 由用户输或默认问一句） |

（两个入口都**不要求**计数到阈；它们是用户主动要的，不是系统猜的。）

**同步 await，不 spawn**：外层用 `tokio::time::timeout(2s, …)` 硬截。
理由见 D8：后台 spawn 要 `'static`，而 `AgentFactory` / `SubagentSetup` 均借 `&Config`
（`subagent.rs:1183`）⇒ 要么 owns 化四样数据（model `Arc` / store `Arc` / specs `Arc` / prompt `String`），
要么同步等。**选同步等**：最坏多等 2 秒，但代码量与风险低一个量级；
且 `-p` / `--json` 本来就要等它，三条入口行为一致。

**失败分支**（全部静默，不重试、不报错、不打扰用户）：

| 失败 | 处理 |
|---|---|
| 复盘回合 `Err`（provider 报错） | 落一行日志，丢弃 |
| 撞 `max_rounds` / `wall_clock` | 已写进去的留在磁盘（`MemoryStore` 每次写都是原子落盘），丢弃剩余 |
| 外层 2 秒硬超时 | `timeout` 返回 `Err` ⇒ 同上，丢弃（drop future 即取消） |
| 配额满（`MemoryReject::Full`） | 错误结果回给复盘模型，它有机会在同一回合内 `retire` 再写 |
| 父历史过长（估算 > 窗口 60%） | **不进复盘**（否则复盘回合自身会触发压缩，多一次调用还改写自己的会话） |

**可观测性**：默认开的机制必须能回答「这次会话学了吗」。两层答案：
- **用户看**：状态行两段（§1.5）—— 在跑时 `⟳ 复盘中…`、学完 `✓ 学到 N 条`；
- **开发者看**：`debug` 日志里一行 `reflect: ran(wrote=1, tokens=…)` / `reflect: skipped(counter=3/10)`。

## 4. 有界性与可测不变量

- **M1 · 前缀逐字节一致**：复盘回合的 `system_prompt` 字节、`tools` 的 spec JSON、模型 id 三者与父回合**完全相同**。
  变异靶：在复盘里改 `system_prompt`（加一句「你是复盘者」）或给工具表 `retain` 一个子集 ⇒
  「两者 spec JSON 相等」的断言变红。
- **M2 · 工具限制在运行期**：复盘回合的注册工具数与父**相等**；但调用非白名单工具得到 `is_error` 结果。
  变异靶：改成装配期 `retain` ⇒ M1 的 spec 相等断言变红。
- **M3 · 结果不回灌**：复盘前后 `wiring.session_messages().len()` **不变**、jsonl 行数不变、`Outbox` 无新事件。
  变异靶：把复盘的历史写进真 session ⇒ 长度断言变红。
- **M4 · 记忆镜像不分叉**：复盘写入后，父进程 `store.snapshot()` 立即含新条目（共享同一个 `Arc`）。
  变异靶：复盘另建一个 `MemoryStore::open` ⇒ 父 store 的 `snapshot()` 看不到 ⇒ 红。
- **M5′ · 计数器门控（两个独立，写后清零）**：攒够 10 个用户回合或 15 次工具迭代才跑一次；
  未到阈时一次也不跑；跑完两个计数都归零。
  变异靶：去掉计数（退回「每回合都跑」）⇒ 「10 个回合只跑 1 次」的断言变 10 次 ⇒ 红。
  （「复盘不递归」不单列为不变量：复盘跑的是一次 `run_turn`，没有路径回到触发点，
  构造不出让它变红的变异靶 —— review S2。）
- **M5″ · 写后清零**：本回合模型自己调过 `remember` ⇒ 两个计数归零、本回合不跑自动复盘。
  变异靶：去掉清零 ⇒ 「调了 remember 的回合不该再触发」用例变红。
- **M9 · 用户显式入口不被计数拦**：说「记住 X」/ `/remember` ⇒ 当回合就学，**不看计数**。
  变异靶：把显式入口也塞进计数闸 ⇒ 「计数为 0 时仍应学」用例变红。
- **M6 · `scope` 必填且落点唯一**：缺 `scope` 一定拒绝；`scope=user` 只写 `USER.md`，不碰 `MEMORY.md`。
  变异靶：缺省 `scope` 落到 `project` ⇒ 「缺 scope 必须拒绝」用例变红。
- **M7 · `USER.md` 有界**：超 24 条 / 单条 160 B 一定**拒绝**（回喂现状），不截断。
  变异靶：满时静默截断 ⇒ 「满时被拒且文案含当前条数」用例变红。
  （不再设「整块 4 KB」那道闸：24 × 160 = 3,840 B，**永远触发不了** —— review S1。）
- **M8 · 画像为空则零字节**：`USER.md` 不存在 / 空 ⇒ 系统提示与今天**逐字节相同**（不渲染 `<user_profile>` 标签与空行）。
  变异靶：空也渲染一个空标签 ⇒ 既有「空 catalogue 的输出是任意非空输出的逐字节前缀」锚变红。
- **M10 · 复盘可见**：复盘跑时，`Outbound` 里**恰好**有一条 `⟳ 复盘中…`（开始）+ 一条结果行
  （`✓ 学到 N 条` / `✓ 学完，没值得记的`）；**不新增 `AgentEvent` 变体、不新增 `Outbound` 变体**；
  `-p` / `--json` 下这两行**不在 stdout 里**（在 stderr）。
  变异靶：改成新增 `AgentEvent::ReflectStarted` ⇒ 「协议变体集合不变」的断言变红；
  把开始行拧到 stdout ⇒ 「`-p` 输出不含 `⟳`」用例变红。
- **M11 · 没跑复盘时零输出**：计数未到阈 ⇒ 一条 `Outbound::Output` 也不发（不打扰用户）。
  变异靶：未到阈也发一条 `⟳` ⇒ 「未到阈的回合 `Outbound` 集合为空」用例变红。

## 5. 成本基线

**符号**：`F` = 每轮固定开销（system prompt + 工具表 JSON）。**实测锚**（9 工具时，`docs/arch/hooks-and-plugins/design.md` §4.2）：
工具表 1,629 + system 455 = **2,084 est token / 8,340 字节**；当前工具面更大（11 元 + 追加段），
本文按 **`F ≈ 3,000` est token（估算）** 推算，动手前须实测；
`H` = 会话历史 token；缓存命中 ≈ 0.1×、输出 ≈ 4×（`prompt-delivery/notes.md` §2.1）。

**按新阈值重算**（10 个用户回合跑 1 次）：一个会话平均 10 个用户回合 ⇒ 约 1 次/会话；
但如果会话很长（30 回合）就是 3 次。下面表里的「每会话」按「一次复盘」计。

| 形态 | 一次复盘代价 | 依据 |
|---|---|---|
| **本设计**（前缀复用 + 尾部指令） | `0.1×F + 1.0×H + 输出`，例：`0.1×3000 + 1.0×6000 + 500×4 ≈ 8.3k` 等效 token | 估算 |
| 另建 system 的复盘 agent | `1.0×F + 1.0×H + 输出 ≈ 11k` | 估算，**约 1.3×** |
| 把复盘做成 follow-up 回合写进主会话 | 同上 + 污染 jsonl + 后续每回合都带它 ⇒ **不可逆** | 估算 |
| **每回合都复盘**（上一稿的 `rounds>=3` 退到这一步） | `回合数 ×` 上一行；30 回合就是 ~240k | 估算，**当前设计的 ~10×** |

> ⚠️ 前缀复用的真正收益随**历史长度**放大（`H` 占大头，`F` 只占三分之一）：会话越长，
> 「另建 system」那一档的 `1.0×F` 相对越小，但**尾部指令与历史的位置关系**才是关键 ——
> 指令必须作**末尾一条消息**而不是写进 system，否则序列化前缀断（同 `compact.rs:228` 的注释）。
> 小会话（`H` 小）时差异约 1.3×，长会话（`H ≈ 50k`）时约 1.1× —— **两个档位都仍在同一数量级**，
> 所以真正的理由不是省钱，而是**零新造一份要跟着工具表漂移的提示文本**（见 §8 D1）。

**触发阈值**（直径覆盖 Hermes，但阈值留作常量而非配置）：
1. **正常收场**：`StopReason::Completed`（取消 / 失败 / 被拦的回合不跑 —— 同 `post_turn.rs:39-43` 的取向）；
2. **两个计数任一过阈**：`turns_since_memory >= 10` 或 `iters_since_skill >= 15`；
3. **本回合模型自己没写过**：本回合调过 `remember` ⇒ 清零并跳过（写后清零）；
4. **父历史估算 token ≤ 窗口 60%** —— 否则复盘回合自身会触发压缩；
5. **不递归**：复盘回合里不再触发（复盘跑的是 `run_turn`，没有回路搏到触发点）。

**为何从 `rounds>=3` 改成跨回合计数**：`rounds>=3` 是**回合内**轮数 —— 几乎每个干活的回合都够，
等于「每回合都跑」。Hermes 的两个计数是**跨回合累积**：攒 10 个用户回合或 15 次工具调用才跑一次，
**稀疏约一个量级**；而且「真干了活的回合」恰恰是最容易学到东西的回合。

**为何阈值是 10 / 15**：照 Hermes 的默认（`nudge_interval: 10`、`creation_nudge_interval: 15`）。
本次当成**常量**不立配置项（review 的「配置必要性」）：没人改就不该是可配置的。

**复位时机**：两个计数在「复盘跑完」与「模型自己调了 `remember`」两个点上清零；`/new` 时归零（不跟历史恢复）。

**常驻成本**（`USER.md`）：约 200 B / 60 est token，进稳定前缀 ⇒ 每轮约 6 token（0.1×）。

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| **前缀不一致**（最大的一条） | 成本从 0.1× 前缀退回 1.0×（约 1.1–1.3×）；**且**从此无法断言「复用是成立的」 | 复盘装配与父装配走了不同的 workspace / probes / 角色过滤 / 候选 skill 目录 | **动手前必须先验证**：写一条断言测试，比对两者 spec JSON 与 system prompt 字节；不等就在装配处 `Skip` + 告警，**不静默全价跑** |
| 复盘与用户下一回合**并发写记忆** | 有限状态覆盖（两边都从同一镜像算候选状态） | 复盘还在跑，用户已输入下一句 | `MemoryStore::apply` 已有 `write_gate` 串行化 + 从镜像克隆候选；**共享同一个 `Arc`** 即安全（M4）。另需确认复盘写入不会让父回合的候选状态过期（`apply` 每次从镜像重算，天然如此）。`reopen` 在 `roots` 未变时早退（`store.rs:222`）⇒ 同源装配不冲掉在途写入，**不需要额外锁** |
| 记忆污染持久化 | 错误事实跨会话生效、占 24 条配额 | 模型复盘时推断过度 | **护栏目前只能靠提示词**：复盘指令里写死「只记指得出来的」+ 禁令（顶层设计 §3.1 / §3.4）；配额满拒绝 + 回喂；`retire` 可撤（归档到 `MEMORY.retired.md`）。**基于不可信文件内容写盘 = 持久化放大**，这才是真正的风险面（review S3）；条目已存 `source`，将来可加标记让用户一眼可分 |
| 复盘回合**自身触发压缩** | 多一次模型调用，且会改写它自己的会话 | 父历史已接近窗口 | 入口判据：估算 token > 窗口 60% 就 `Skip`（阈值可调，但必须有闸） |
| 同步 await 拖住用户 | 最坏多等 2 秒 | 模型慢 / 复盘写多了 | 外层 `timeout(2s)`；`max_rounds` 压到 6、`wall_clock` 30s |
| 复盘把轮数烧在被拒的调用上 | `max_rounds=6` 被几发无效调用吃光 | `Denied` 的 `reason` 不够具体 | `Denied{reason}` 必须**列出自名单并说「别重试」**：`复盘回合只允许 remember/read/grep/find/ls；不要重试 bash` |
| 改 `remember` 的 spec 描述**一次性作废所有缓存前缀** | 每个用户升级后第一轮全价 | 加 `scope` 必然改描述 | 接受（一次性，且模型得知道新参数） |
| `remember` 加必填 `scope` 打红 12 处夹具 | 编译/测试一片红 | 忘了改夹具 | §2 落点表已列；实现时一次改完 |
| 复盘拿到父的 `AutoApprove` | 工具限制形同虚设，模型可能改文件 | 装配处没换审批器 | 装配处**显式构造 `ApprovalGate`**；测试断言复盘 agent 的审批器不是 `AutoApprove` |

## 7. 测试矩阵

对应 `docs/design.md` §12。

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（判据） | 计数未到阈 / 开关关 / 非 Completed / 历史过长 ⇒ 不跑；全满足 ⇒ 跑 | M5′ |
| 单元（计数） | 10 个用户回合跑 1 次；15 次工具迭代跑 1 次；两个独立计 | M5′ |
| 单元（写后清零） | 本回合调过 `remember` ⇒ 计数归零且不跑 | M5″ |
| 单元（显式入口） | 计数为 0 时说「记住 X」⇒ 仍当回合学 | M9 |
| 单元（`scope`） | 缺 `scope` 拒绝并给出合法值；`user` 写 `USER.md`、`project` 写 `MEMORY.md`；非法值拒绝 | M6 |
| 单元（画像配额） | 满 24 条 / 超 160 B ⇒ 拒绝并回喂现状，不截断 | M7 |
| 单元（空画像） | `USER.md` 空 / 不存在 ⇒ 系统提示与今天逐字节相同 | M8 |
| 装配 | 复盘 agent 的 `system_prompt` 字节与 spec JSON 与父**相等** | M1 |
| 装配 | 复盘 agent 工具数 == 父表工具数；非白名单调用得 `is_error` | M2 |
| 集成（假模型） | 复盘跑完后真 session 长度不变、无新事件 | M3 |
| 集成 | 复盘写入后父 `store.snapshot()` 立即可见；注入块哈希变 | M4 |
| 集成 | 一次 30 回合会话复盘次数 ≤ 3（而今天的稿会跑 ~10 次） | M5′ |
| 单元（可见性） | 复盘跑了 ⇒ `Outbound` 里恰好一条 `⟳` + 一条结果行；协议变体集合不变；`-p` / `--json` 下这两行在 stderr 不在 stdout | M10 |
| 单元（静默） | 计数未到阈 ⇒ 一条 `Outbound::Output` 都不发 | M11 |
| 端到端 | 复盘写 `USER.md` ⇒ 下一次装配的系统提示含 `<user_profile>` | M1 / M7 |
| 端到端（TUI） | 状态行真的印出 `⟳ 复盘中…`，3 秒后掉 | M10 |

## 8. 决策与否决理由

### D1 复盘 = 父 agent 原样再跑一回合

**依据**：缓存是字节前缀（`tools → system → messages`）。

⚠️ **不要把 `compact` 当先例**：`compact::generate_summary` 传的是 `tools: Arc::new(vec![])`
（`crates/ys-loop/src/compact.rs:247`）—— 它只复用了 system 那一段，**没跨过工具表**。
它不能证明「整段前缀一致」。本文要更强：**工具表也逐字节相同**（M1），因为没有理由变。
但 `compact.rs:121` 那条约束本身是真的：「`live_system` 须逐字复用活对话 system 才能命中 KV cache」，
`Agent::system_prompt()` 的注释也是同一句（`crates/ys-runtime/src/agent.rs:140`）。
**真正可以引的是这两条约束本身，不是 `compact` 这个实现。**

**否决「另建一个复盘专用 system prompt」**：

| 若选它，会观察到 | 依据 |
|---|---|
| 每次复盘都按 1.0× 付整段前缀，且这个变贵**不可观测** | 缓存按字节前缀匹配；system 变了后面全废（`compact.rs:121` 的同一条约束） |
| 还要新造一段「你是复盘者」提示并维护它 | 多一份要跟着工具表漂移的文本 |

**否决「让子 agent 去读会话 jsonl 文件」**：

| 若选它，会观察到 | 依据 |
|---|---|
| 子表里没有 `remember`，写不进记忆 | 子表只有基础 11 元、**永远无追加段**（`assembly.rs:257`）；`remember` 在父表追加段（`assembly.rs:530`） |
| 子 agent 完成后会**回流**主会话并起一个父回合 | `results.deliver` → `Wake::SubagentReturned` → `run_chain`（`app_loop.rs:535-551`） |
| 内建文件工具一旦加上路径边界检查，这条路立刻断 | `docs/TODO.md` 沙箱缺口 ①（`read.rs:84` 等六处要加 `starts_with(workspace)`） |
| 读长 jsonl 要翻好几轮，每轮一次调用 | 16 KiB 读取预算 |

**否决「把复盘做成 follow-up 回合（追加一条消息到主会话）」**：

| 若选它，会观察到 | 依据 |
|---|---|
| 复盘的工具调用与结果永久留在 jsonl，`/resume` 还在 | 会话是 append-only |
| 复盘回合有父表全表工具，模型可能顺手改文件 | 无运行期拦阻 |

### D2 工具限制走 `ApprovalHandler` 运行期拒绝

**依据**：`ApprovalHandler` 已存在且被循环层消费（`crates/ys-loop/src/basic.rs:990-993`）：
`needs_approval` 返回 true 就 `request_approval`，返回 `Denied{reason}` 会让该次调用变成
`操作被拒：{reason}` 的错误结果回给模型。**它不改工具表、不改提示字节** ⇒ 前缀不受影响。

**否决「装配期 `retain` 一个子集工具表」**：M1 的 spec 相等断言立刻变红 —— 工具表 JSON 变了，前缀作废。

### D3 结果不回灌主会话

学到的内容通过**已有的**哈希判据自动可见：`memory_inject::should_inject` 发现「历史里没有当前哈希的标记」
就重注一份（`apps/ys-agent/src/memory_inject.rs:21`）⇒ 复盘写过之后，用户下一轮就看到新索引。零新机制。

### D4 不新增 crate，落在 `apps/ys-agent`

复盘需要四样东西：父的 system prompt 字节、父的模型、同源重建的工具表、换掉的审批器。
这四样**只在 app 层同时可得**（装配工厂、`Wiring`、`Config` 都在那里）。
拆成 crate 要把四样各穿一遍边界，且它只被 app 调用一次 —— 没有第二个消费者。

**否决「改 `ys-plugin` 内核加运行期挂载点」**：`docs/arch/plugin-kernel/context.md` §7 明确
「自改进回路 ❌ 不是插件」；且要让 `App` 生命周期从装配期延到运行期、`EventBus` 有真实消费点，
是另一个大工程。

### D5 三处落点

| 落点 | 待遇 | 为什么 |
|---|---|---|
| 用户画像 `~/.yushan/USER.md` | 常驻稳定前缀 | 几乎不变 ⇒ 常量 ⇒ 该常驻（顶层设计 §6.1） |
| 项目记忆 `<cwd>/.yushan/memory/MEMORY.md` | 尾部注入 | 允许会话中途改（`revise`/`retire`）⇒ 必须走尾部 |
| 技能 `**/SKILL.md` | 目录行常驻、正文按需 | 只在需要时才用得上 |

**为什么画像单独一份文件**：与记忆抢同一份配额 ⇒ 环境事实攒满后用户偏好写不进去，而后者恰恰最该长期活着。

### D6 `remember` 加必填 `scope`

**否决「缺省 `scope` 落到 `project`」**：模型会永远不填，画像这一层永远空着 —— 就是今天的状态。

**否决「新开一个 `remember_user` 工具」**：模型得先选叫哪个工具再选主题；且配额满、行格式、原子重写、
回喂拒绝这套机制要再写一遍。

### D7 自学习默认开，记忆随之默认开

用户口径：「自学习默认开，这是用户的使用价值」。默认关等于没有。

**代价**：默认会往用户磁盘写东西。**处置**：可关（一个开关）、可撤（`retire` 归档）、有界（24 条 / 160 B）、
看得见（下一轮/下次装配自动生效；文件是普通 Markdown）。

### D8 触发 = 两个跨回合计数器（10 用户回合 / 15 工具迭代）+ 写后清零

**照 Hermes 的频次口径**（`agent_init.py:1118`、`:1192-1194`；`nudge_interval: 10`、
`creation_nudge_interval: 15`）：两个独立计数，单位不同 —— 「与人打交道的频次」与「做完一件复杂事的频次」
本来就是两件事。任一个过阈就触发一次复盘。

**写后清零**（Hermes `tool_executor.py:729-731`）：本回合模型自己调过 `remember` ⇒ 两个计数归零、不再触发。
「刚学过就不马上再学」—— 这是比阈值本身更有效的一半。

**计数器放哪**：`AppState` 进程内字段（与 `AdvanceState` 同级），**不进 `state.toml`**；`/new` 归零。
（Hermes 会从历史恢复计数器 —— `turn_context.py:925-926`；本次不做，因为恢复依赖扫历史，
而阈值 10/15 下「新会话从零开始」的代价只是一个会话第一次晚一点学。）

**否决「按回合内 `rounds >= 3` 触发」**（上一稿的写法）：
`rounds` 是**回合内**轮数 —— 几乎每个干活的回合都够，等于「每回合都跑」；
Hermes 的两个计数是**跨回合累积**，稀疏约一个量级。

**否决「每回合都跑」**：热路径上的浪费，且多数回合没有可学的东西。

**否决「只靠 git HEAD 变化触发」**：`post_turn::should_follow_up` 是现成的，但它只覆盖「提交了代码」这一种
信号 —— 「用户纠正了风格」不会改 HEAD，而那是顶层设计 §3.2 里的一等信号。

**否决「后台 `tokio::spawn`」**：`AgentFactory` / `SubagentSetup` 均借 `&Config`（`subagent.rs:1183`），
`'static` 任务拿不到；要么 owns 化四样数据，要么同步等。**选同步等**（见 §3）。

### D9 用户可显式让它学（自动回路只是兜底）

**两个入口**：会话里说「记住 X」/「以后都这样」⇒ **当回合直接跑一次复盘**（不等计数）；
`/remember <文本>` ⇒ 直接写一条（不过模型）。

**为何必需**：自动回路是**猜**「这轮可能有可学的」；用户知道。
没有显式入口的话，阈值 10/15 会让用户想教它时必须等——那等于把画在「用户价值」上。

**否决「显式入口也走计数门」**：用户主动要的，不是系统猜的 ⇒ 不该被阈值拦（M9）。

## 9. 明确不做

- 不把复盘做进插件内核 —— 内核只给挂载点，回路是编排层（顶层设计 §9）。
- 不让 agent 自动改写人的约定文件（`AGENTS*.md`）—— 那是静默篡改。
- 不自动删除记忆或技能 —— 最大破坏动作是归档（`retire` 已归档到 `MEMORY.retired.md`）。
- 不在复盘里合并整理（顶层设计 §7.1，默认关）。
- 不做用户级写入「先待批」—— 与「默认开」矛盾；改走「可撤 + 看得见」。
- 不做跨进程共享配额（`state.toml` 最多留一个时间戳）。
- 不做模型自评分筛选、不做复盘结果可视化面板。
- **不新增 `AgentEvent` / `Outbound` 变体、不改 TUI 协议** —— 可见性走 `Outbound::Output` 状态行（D10）。
- **不做复盘历史列表 / `/reflect log`**：只有「在跑」与「刚学完」两个瞬时形态，3 秒后消失。
  真正的历史就是 `USER.md` / `MEMORY.md` 文件本身。
- **不做「跨会话恢复计数器」**（Hermes 会从历史恢复；本次阈值下不值得）：`/new` 后归零。
- **不把阈值做成可配置项**（10 / 15 是常量）：没人改就不该是可配置的（review 的「配置必要性」）。
- **不做「自动复盘前置的语义判断」**：识别「用户纠正了风格」需要一次模型调用 —— 循环依赖。
  语义信号只能作为复盘回合内的内容，不能当触发器。
- 不做技能正文的自动改写（只 append 或新建）。
- 不把 `USER.md` 做成「会话中途可见」：它进稳定前缀，而前缀只在装配时构建。
  要让它中途生效就得改成尾部注入，那就丢掉了「常驻、命中缓存」这个好处（顶层设计 §6.1 的取舍）。

## 10. 若将来要动，接口在哪

- **复盘判据**是个纯函数（`should_reflect` 形态），换判据只改它。
- **白名单**是一个 `&'static [&'static str]` 常量，加工具只改表。
- **落点**的第三个（技能）留了壳：`remember` 的 `scope` 是闭集，加第三个值就走同一条路。
- **`Layer` 是枚举**：加第四层（例如团队级）只加一个变体，位置键与遮蔽规则同形。
- **复盘 agent 的装配**收在一个函数里，换成「独立进程 / 独立模型」只改那一个函数。

## 11. 相关文档

- [`context.md`](./context.md) — 上下文与约束（arch-explore）
- [`design.md`](./design.md) — 顶层设计：五层知识、写入门槛、触发与存储（proposed）
- [ADR-0098](../../adr/0098-self-learning-reflection-loop.md) — 决策记录
- [`../persistent-memory/design.md`](../persistent-memory/design.md) — 记忆的既有设计（两层、配额、注入）
- [`../plugin-kernel/context.md`](../plugin-kernel/context.md) §7 — 「自改进回路不是插件」的边界
