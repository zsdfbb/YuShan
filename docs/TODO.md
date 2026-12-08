# 未完成工作清单

> 性质：**跨轮次的工作台账**，不是设计文档。每条只回答「还差什么」+「凭什么说它还没做」，**不复述设计**。
>
> 收录判据：ADR 已 accepted 或设计已写完，但**代码 / 文档里确实还没有**的部分。每条必须带指针 ——
> 断言「X 还没做」时引 ADR / design 的**待办标注**，或引一次可复现的**全仓 grep**。
>
> 维护约定：**完成即删条目**（不写「已完成」），对应设计计划归档到 `docs/design-plans/completed/`
> 或 `docs/exec-plans/completed/`。新增条目前先问一句：这是**真的待办**，还是**有意不做**？
> 后者属于设计决策，该进 ADR，不进本清单。
>
> 基线：`master` @ `296dcc8`（核实于 2026-11-05）。A / B / C / D 各段在此基线重核过，
> 指针与全仓 grep 均按此基线修正。

---

## A. 已设计、按阶段主动推迟（离得最近）

### A1. `--debug` 结构化日志 P1 / P2 的收尾项

P0 已落地；P1、P2 是**设计文档自己排的阶段**，`docs/arch/agent-observability/design.md:299-300`
的阶段表自标 ⏳。

| 阶段 | 缺什么 | 状态依据 |
|---|---|---|
| P1 | **适配器自检**（检测旁路静默退化的缓解措施） | `design.md:101` 定的是「P1 上线时加一条启动期自检」；全仓 `自检` / `self_check` 只命中测试注释，app 与适配器侧**零生产命中** |
| P2 | `state_change` 记录 | 全仓源码 grep `state_change` **零命中** |

> P1 的 `model_attempt` 已落（`apps/coding-agent/src/debug_log.rs:563`），
> `context_compacted` / `context_compaction_failed` / `response_truncated` 已落
> （`apps/coding-agent/src/main.rs:826`、`:830`、`:834`）；P2 的启动期 sweep 已落
> （默认目录 7 天清理、Override 不清理，`design.md:300`）。三者都不在本清单内。
>
> P2 的 jq 配方**已落进设计**（`design.md:282`），不再算待办。

### A2. subagent 成本数字回填（N8 / 刀 7）—— 只剩文档，不含代码

`docs/design-plans/completed/2026-10-09-subagent-landing.md:74-77` 的 N8：需真实凭证跑一次派发，把读数写回
`docs/arch/subagent-rebaseline/design.md` §6.4（`:354` 起）。标 `MANUAL_ACK_REQUIRED`。

> **这条的产品价值已被别的手段满足**：§6.4 自己要的是「让成本从估算变读数」，而该文件已把 P0 指纹
> 做成**字节锚而非 token 数**（`design.md:360`）—— 字节锚不需要成本数字。剩下来只剩一件事：
> **把 §6.4 那段作废说明里缺失的真实数字填上**。低优先级，不该阻塞任何工作。
>
> **回填前必须先改一处过时设计**：`design.md:333` 写的是
> `prompt_cache_hit_tokens: u32`，as-built 是 `Option<u32>`（`crates/ys-core/src/usage.rs:16`）——
> 照现在的 §6.1 抄字段类型会写成错的。
>
> 该计划的刀 0–6 **已落地**（`subagent_handle` 在 `apps/coding-agent/src/subagent.rs:1223`；
> 父表锚断言 `prefix_fingerprint_is_anchored_and_stable` 在 `apps/coding-agent/src/toolset.rs:635`）。

### A2b. ADR-0054 —— 只落了决策 ⑤（且 ⑥ 部分落地）

`docs/adr/0054-subagent-progress-board.md`（proposed）共 9 条决策，**只落了决策 ⑤**；决策 ⑥ 的
「增量落盘」有一个**形态不同**的既存实现。其余仍未做。

| 决策 | 缺什么 | 状态依据 |
|---|---|---|
| ① 进程级状态板 | `SubagentBoard`（与 `PendingResults` 并置，后者在 `apps/coding-agent/src/subagent.rs:268`） | 全仓源码 grep `SubagentBoard` **零命中** |
| ② 四态状态机（完成 ≠ 送达） | 无状态机 | 无 `SubagentState` 类类型 |
| ③ `ProgressTap` 采集点 | 包装 `EventSink` 的采集层 | 全仓源码 grep `ProgressTap` **零命中** |
| ④ `AgentEvent::SubagentProgress` 通道 | 事件变体 | 全仓源码 grep `SubagentProgress` **零命中** |
| ⑤ 句柄全局唯一 | — | ✅ **已落**：`subagent_handle`（`apps/coding-agent/src/subagent.rs:1223`）与 `SubagentHandles`（`:420`） |
| ⑥ 路径先分配 + 按轮 append | `SubagentsDir::allocate() -> Artifact` / `append_round` | ⚠️ **增量落盘已有，形态不同**：`JournalingSink`（`apps/coding-agent/src/subagent.rs:721`，`EventSink` 实现在 `:822`）把结构性事件逐行写 `<pid>_<seq>.live.jsonl`（路径 `:702`），收尾时 `finish_transcript`（`:688`）删掉 journal。**缺的是**：路径未在 `spawn` 前分配（`seq` 在 `execute` 内取，`:1487`、`:1521`）、无 `Artifact` / `append_round` 两个类型、路径未进状态板（板本身未做） |
| ⑦ 只读工具 `subagent_status` | 工具本体 | 全仓源码 grep `subagent_status` **零命中**（`apps/coding-agent/src/toolset.rs:42` 的 `EXPECTED_ORDER` 里没有它）；当前观察子 agent 只能读子会话与转录文件 |
| ⑧ TUI 状态行 | 状态行 + 三种转换行 | 无对应 `TranscriptLine` 产出 |
| ⑨ 模型侧结构化头 | 头 + 两条 guideline | 无 |

> 可观察性的现实路径：**子 agent 自己的 session / 转录文件**（ADR-0054 背景里定的载体）。
> 缺的是「不读文件也能看到」的推送式状态，不是「完全不可观察」。

### A3. 子 agent 只读角色（多角色定义）

`docs/arch/subagent/design.md:827` 的 **P3（条件触发，本轮不做）** 表列出「多角色 agent 定义
（frontmatter / 配置，含只读角色）」，触发条件 = 出现**第二个**内置角色的真实需求（`:834`）。
设计已留口子：**子 agent 能力完全由创建时给它的工具表决定，不需要新机制**（`:647` D14 裁定；
ADR-0022（accepted）`:132-133` 同文）。

| 缺什么 | 状态依据（核实于 `296dcc8`） |
|---|---|
| 多角色定义（frontmatter / 配置） | 全仓源码 grep `AgentDefinition` / `agent_role` **零命中**。**但「角色概念」本身已部分落地**：`SubagentMode { General, Explore }` 已是公开类型（`crates/ys-tool/src/subagent.rs:16`），`Explore` 由工具表过滤实现（`apps/coding-agent/src/subagent.rs:1409-1413` 的 `child_tools` 按名字去掉 `write` / `edit`）。缺的是**第三个角色**与**配置驱动**，不是「只读」这件事 |
| `build_tools` 无法按角色换表 | 签名零策略参数（`apps/coding-agent/src/toolset.rs:92`）；生产路径全仓**仅两处**构建工具表：装配期 `apps/coding-agent/src/assembly.rs:149`（子表）与派发期 `apps/coding-agent/src/subagent.rs:1410` 的 `child_tools`（每次派发重建） |

> ⚠️ **落地约束**：不可把角色做成 `subagent` 工具入参 —— 那会改 `ToolSpec`，动
> `apps/coding-agent/src/toolset.rs:635` 的**前缀指纹锚**，且破掉「子表 JSON 是父表字节前缀」
> 这条缓存优化（`apps/coding-agent/src/toolset.rs:648-661` 的断言即为此）。
> 宜做成**装配期多张预建表**（指纹只增不改）。
>
> **边界**：同表 `:835`「按任务类型动态裁剪子工具表」是**另一项**（R > 5 才回本，且破前缀），
> 不随本项一起做。见 §D「`session-latency` 的 D2」。
>
> 是否继续挂在本清单，见 §E 第 2 条。

### A4. 「按调用类型分档强度」（`reasoning_effort`）—— 通道已通，无调用面

开关那一维（主轮思考 on/off）已随 ADR-0060 落地；**强度**这一维只做了一半。

| 缺什么 | 状态依据 |
|---|---|
| 有调用面去设置 `ThinkingOverride.effort` | 请求级强度通道已打通：`ThinkingOverride` 带 `effort` 字段（`crates/ys-core/src/effort.rs:75`），适配层已在消费它（`adapters/model-openai-compatible/src/lib.rs:1632` 把 `request.thinking.effort` 翻成 `reasoning_effort`）。但 `crates/ys-loop/` 全仓**没有一处**给 `effort` 赋值：主轮（`basic.rs:822`）、压缩（`compact.rs:366`）、摘要（`summarize.rs:95` 恒 `ThinkingOverride::off()`）都只用开关，强度仍由 model 实例上的 `reasoning_effort` 决定（`adapters/model-openai-compatible/src/lib.rs:50`） |

> 触发条件（写成 ADR 的是开关那一维，这一维没写）：出现「同一会话里主轮要低档、压缩/摘要要高档」的真实需求。
> 没有该需求前，多接一层只会让三处调用面各自分叉。

## B. ADR 已 accepted，代码零落地

**2026-11-28 校准：本组唯一的行（Follow-up）已落地，本组现为空。**

| 项 | ADR（accepted） | 全仓源码证据 | 计划 |
|---|---|---|---|
| ~~**Follow-up（追问）**~~ | ADR-0014 | ✅ **已实现**（2026-11-06）：`FollowUp` 枚举 + `advance` 在回合结束时顺序再跑一个回合 | as-built 见 `docs/design-final/todo.md`、`docs/arch/cross-turn-advance/design.md` |

**为什么当初会认为它缺**：ADR-0013 删掉了旧 `Inbox` 的 `follow_up` 路，
而 `Boundary` 至今仍是四格（`crates/ys-protocol/src/boundary.rs:12`）—— 于是看起来「无处可去」。
**实际解法绕过了 `Boundary`**：`advance` 在**回合结束的那一刻**（不在回合中间）问一句
「要不要再来一轮」，要就顺序调下一个回合。不需要协议新格，也不需要跨回合输入队列。

> ✅ **两条遗留断言已核销**（2026-11-28）：
> - 「`Boundary` 仍无下一回合格」—— **事实仍真，但已不是缺口**：推进不走 `Boundary`。
> - 「ADR-0047 的 `DeliveryTarget` / `Delivery` 零命中」—— **仍零命中**（2026-11-28 重核），
>   但它是**另一个**需求（回合中的输入去向），不是 follow-up 的前置。

## B补. 有意不做 —— 已有触发条件，不进本清单

以下各项曾被列成待办，但它们都已有「明确不做 + 何时重开」的决策，按本文档头部判据属
**设计决策**，不是待办。留此一行供检索，**不要**再当成待开工项：

| 项 | 决策 | 重开条件 |
|---|---|---|
| PTC（程序化工具调用） | ADR-0048 决策；`docs/arch/session-latency/design.md` §4.3 决策点 1 | 上层项目给出执行边界，或轮数差距成为主要瓶颈 |
| `explore-speed` 三条非目标 | `docs/arch/explore-speed/design.md:41` | 需单独论证才重开 |
| bg-notify R1（把 `Delivery` 三态抽成 `ys-protocol` 的 `DeferredSink`） | `docs/arch/bg-notify/adr-bg-notify.md` | 出现**第二个**后台任务类型（MCP 长任务 / 后台 LSP / 另一种 subagent 形态） |
| 主轮**默认**关思考 | ADR-0060；`crates/ys-component/src/limits.rs:116` 的字段注释 | `fact/1` 连 5 次 `Q+`（现为 4 次里 1 次 `Q~`，编造引用），或换一个能覆盖改代码类任务的判据 |

## C. 卡在「待用户裁决」（arch-explore 已完成，方案设计未启动）

以下目录**只有 `context.md`**，末尾均带一份未答的「未澄清问题」：

| 目录 | 卡点 | 指针 |
|---|---|---|
| `docs/arch/input-history/` | ⚠️ **会话内部分已解**：**仅进程内、不落盘、不跨会话** —— 输入框空时 `↑` 取回、`↓` 还原草稿（`crates/ys-tui-coding/src/history.rs:27` 的 `InputHistory`）。<br>· ✅ Q4（键位）已裁决：输入框为空/浏览态归历史，否则归聊天滚动；<br>· ⬜ Q2 / Q3 / Q5–Q8 未做：跨会话持久化、按 cwd 分片、去重上限以外的规则、隐私过滤、落盘时机、归属层 | `context.md:139` |
| `docs/arch/bash-cwd-contract/` | Q7（短路路径是否补 cwd，会改「用户全权接管提示词」契约）、Q8（头部信息块收哪几项） | `context.md:747` |
| `docs/arch/llm-api-unavailable/` | ✅ **两大缺口已关，仅剩一项**：<br>· ✅ **超时**已落 —— `TimeoutConfig { connect_secs: 15, idle_secs: 120 }`（`adapters/model-openai-compatible/src/lib.rs:92-104`）+ 流空闲超时（`:767`），覆盖原「黑洞」场景；<br>· ✅ **流中断可区分** —— `ModelError::StreamInterrupted`（`crates/ys-model/src/error.rs:20`），覆盖原「半截当完整」场景；<br>· ❌ **仍缺**：200 + 非 SSE 错误体（网关登录页 / 502 页）仍产出 `Ok(空)`，只是从「静默 Completed」变成了 `StopReason::NoOutput`（`crates/ys-loop/src/basic.rs:1091-1099`、`:1153` —— 可见但**判定仍不是故障**）；<br>· ⬜ 其余未决：错误文案形态、超时后会话状态、Ctrl-C 语义 | `context.md:161` |
| `docs/arch/per-turn-model-switch/` | ⚠️ **已落地大半**：<br>· ✅ **跨 provider 切换**已落 —— `Request::SetModel` 有 `provider: Option<String>`（`crates/ys-protocol/src/request.rs:31`），`capabilities::set_model`（`apps/coding-agent/src/capabilities.rs:227`）有三条归属来源与优先级；<br>· ✅ **回合归因**已落 —— `record_model_change`（`apps/coding-agent/src/app_loop.rs:1204`）写 `model_changed`（`:1240`），三处调用点含 `Request::SetModel` 与 `SetEffort`（`:624`、`:634`）；<br>· ⬜ **只剩声明式形态**（B1 内联指令 / B2 workflow / B3 会话持久化）未决 —— 属**新特性**，不是缺实现 | `context.md:223` |
| `docs/arch/tool-call-efficiency/` | ⚠️ **Q2 已由实现作答**：`grep` 与 `read` 均已有 `paths` 多目标（`adapters/tools-basic/src/grep.rs:115`、`read.rs:30`，as-built 见 `docs/design-final/session-latency-phase1.md:115-116`）。<br>剩余未决：Q1（本轮范围）、Q3（布局快照）、Q4（验收口径）、Q5（措辞归属 —— 与 `prompt-delivery` 同一个未决题） | `context.md:199` |
| `docs/arch/etf-display-tool/` | 报告目录是否可配、ECharts CDN 降级；**`adapters/tools-finance` crate 不存在**（`Cargo.toml` 成员表无此项） | `context.md:99` |
| `docs/arch/prompt-delivery/notes.md` | 唯一未决项：**产品内置 vs 项目可配** | `notes.md:98`（文档头自标「状态：未决」） |
| `docs/arch/persistent-memory/` | ✅ **2026-11-28 已实现**（as-built 见 `docs/design-final/persistent-memory.md`）：`adapters/tools-memory`（71 测试）+ `remember` 工具 + `memory_inject` 回合边界注入 + 两层位置键 + 默认关（`YUSHAN_MEMORY`）。三候选并行产出 + 对比矩阵 + 实测成本 → `design.md`；裁决落 `docs/adr/0076-persistent-memory-opt-in-file-store.md`。**一句话形态**：一个 adapter（`adapters/tools-memory`）+ **一个** `remember` 工具（`add`/`revise`/`retire` 闭集）+ **每会话注入一次**索引（`Role::Harness`，标记自愈）+ 两层位置键（`<cwd>/.yushan/memory` 优先 `<home>/.yushan/memory`）+ 四条 store 硬规则；**默认关闭**；不改 `prompt.rs`、零新 trait。（实施时把 `SessionSlot` 上移到 `crates/ys-tool`，`tools-memory` 加 `async-trait` 一个依赖。）<br>· **否决的四条**：常驻索引（`build_system_prompt` 进程内只建一次，`/new` 后必陈旧 —— 正确性而非成本）、系统预取（每条用户消息 +2 次调用）、git-origin 作用域键（要 spawn `git`，且用户认不出 hash 目录名）、复用 `write`/`edit` 写记忆（技术可行但零护栏，而 Q9 承重）。<br>· **成本（本仓估算器实测）**：稳态 **≈6–12 est token/轮**（只有工具描述常驻）+ **每会话一次性 ≈1 258**（24 条满额索引）；相对「常驻」的绝对差恒为 ≈1 132 当量/会话、**不随轮数增长**；本机实测缓存命中 0.98。<br>· ❗ **动手前先做最小验证**：只加注入 + 说明（预置 1–2 条记忆），观察模型主动 `read` 率 —— 若模型不读，记忆功能上等于不存在（而用户已为「写」付过一次往返）。这条能否决整个形态。<br>· **不做**：embedding · sqlite · 后台抽取/审计/合并 · usage 衰减 · 独立检索工具 · `JOURNAL.md` · per-agent 目录 · 跨机器同步 | `design.md`（三候选 + 成本）、`adr/0076`、`context.md` §待裁决 |
| `docs/arch/subagent-budget/` | 🟡 **部分已决**（2026-10-31）：**`General` 不设硬上限**、`General` 软提醒 50 已定；`Explore` 软提醒 10 待定（修「继承 60」但硬上限 16（`apps/coding-agent/src/subagent.rs:37`、`:45`）的死角）。未澄清：低轮次竞速是否正常、不活工具与空心轮的区分依据 | `context.md:289` |
| `docs/arch/input-delivery-latency/` | ⚠️ **部分已解**：<br>· ✅ **G2**（F2）已修，见 `docs/adr/0049-final-answer-boundary-drain.md`；<br>· ✅ **G4**（F4）已解 —— 随 `8a08bd6` 落地；<br>· ⬜ **G1 / G3 / G5 / G6** 未做 —— app 侧 `Delivery` 队列、降级投递的触发机制、`origin` 是否外送、状态机载体（`docs/arch/input-delivery-latency/design.md:16-17` 自标）；<br>· ⬜ 设计 §7 仍有 **3 项「待用户确认」**（命令与消息谁先 / 回合中命令是否即时拒绝 / 投递状态显示落点） | `review.md` §7 闸门表、`docs/adr/0047-input-delivery-target-and-queue.md` |
| `docs/arch/headless-worker-api/` | ✅ **已实现**（2026-11-10，as-built 见 `docs/design-final/headless-worker-contract.md`）。消费方：`../YuShan-lark-agent-bridge`（飞书 ↔ 本地 agent 桥，已有 claude / codex 两套适配器）。三件已落地：<br>· ✅ **会话 id 上报** —— `--json` 首行 `{"type":"session","id":…}`（`main.rs:2646`）；**golden 未改，仍 4 行** —— 正确修法是扩展过滤器 `without_round_usage`（`debug_log.rs:591`），改 golden 等于伪造基线证据；<br>· ✅ **`SIGTERM` 收尾** —— tokio 加 `signal` feature，接进既有 `select!`（`main.rs:2211`），只投 `Abort`、不新增退出路径，走唯一退出落点 `exit_with_run_end`；<br>· ✅ **退出码分三档** —— `0` 正常 / `1` 故障 / **`75`** 可重试（`single_turn_exit_code`，`main.rs:2804`），`README.md:267` 已同步。<br>· ⚠️ 已明确不做：指定会话 id、饿汉落盘、退出码 `2`（让给 `goal-command`）、stdin 提示词、同 id 并发锁。<br>· ⏳ 待复访（不阻塞）：**无 5s 强制计时器**（有意 —— 强计时器会造出新退出路径；bridge 侧 `stopGraceMs` 默认 5000ms 后 `SIGKILL` 兜底）、信号监听器注册失败退化默认处置、`sigterm_aborts_turn_and_exits_75` 的 2s 余量 | `docs/design-final/headless-worker-contract.md`、`design.md`、`adr-001` |
| `docs/arch/screenshot-tool/` | ⚠️ **页面渲染那条已落地（`skills/html-screenshot`），只剩屏幕捕获**：<br>· ✅ 页面渲染已装成 `skills/html-screenshot`（`scripts/shot.py`；`SKILL.md:100` 明写「截完用 `view_image` 看」），**未建 `apps/yushan-shot/`** —— 符合「不进核心」决议（2026-11-28）<br>· 两条需求不可合并 —— **页面渲染截图**（G2，`goals.md:18`；两平台同一条命令，实测应为 **S** 而非 goals 里标的 M）与 **屏幕捕获**（三套工具 × 三套权限模型）；<br>· ❗ **决定性事实**：`CGPreflightScreenCaptureAccess() == false` 时 `screencapture` 仍 **exit 0 且写出假图**，写不进去时也 exit 0 且无图 ⇒ **必须自验后置条件**；<br>· `xcap`（唯一一份代码覆盖三平台）实测两个扣分项：**不是 CLI**（无 `[[bin]]`）、**全屏截图不做权限判定**（`impl_monitor.rs:205`，静默返回黑图），且 Linux 依赖锁在 **git `branch = \"main\"`、仓库无 `Cargo.lock`**；<br>· ⬜ 剩余未决（**仅**针对屏幕捕获：是否新增 `apps/yushan-shot/`、依赖取舍（纯 FFI vs `xcap`）、是否限定桌面环境） | `context.md:123`（§5 优先级依据）、`:172`（§7 未澄清问题） |

---

## D. 其他尾巴

- **子 agent 异步的已知边界（ADR-0065 之后留下的 5 条）**，均未定是否本轮修：
  1. **消息最大延迟 = 当前工具跑完** —— `subagent_send` 的 `Steer` 只在子的轮边界被消费，
     子 agent 正卡在一次长工具调用里时消息要等那次调用返回（与 ADR-0064 同一口径）。
  2. **广播语义未做** —— `handle` 是单个字符串，一次只投一个子 agent，没有「发给所有在跑的」。
  3. **`PendingResults` 是进程级、会话无关** —— 别的会话遗留的结果会投给当前会话。
     外部参考（`docs/arch/superagent-reference/design.md` §2.2）：同构问题按
     「送达 / 读到 / 处理」三段可判事实拆开，未投递的结果**退回上游并永不过期**。
  4. **`-p` / `--json` 不自动起回合** —— 单回合模式里结果绑在本回合的边界源上
     （`apps/coding-agent/src/main.rs:2090` 的 `bind_results`），回合结束后才完成的结果留表即失效。
     同上 §2.2：对价是「先落盘再投递」。
  5. **`LiveSubagents` 降为纯计数** —— 等待链拆除后无控制流消费者，`count()` 现为 `#[cfg(test)]`
     （`apps/coding-agent/src/subagent.rs:508`、`:523-528`）。删不删属设计决策，未定
     （与下条 Termux R1 的「准入闸」同一块代码，宜一并裁）。

- **`BoundarySource::has_pending_steer()` 无生产消费者**：唯一消费者是
  `adapters/tools-basic/src/bash.rs:1650` 起的**测试**（`is_aborted()` 的变异对照）；
  `crates/ys-tool/src/context.rs:12` 的注释已自标「可选能力，生产代码无消费者」。
  公共 API，删属破坏性变更 —— 需先核外部实现方。

- **Termux / Android 下 subagent 派发会把整个会话拖死（Android 12 phantom process killer）**：
  排查记录见 `docs/reports/2026-10-27-termux-restart-under-subagent-report.md`。
  **代码侧四条放大因素**（均已核实）：每回合最多 16 次派发（`apps/coding-agent/src/subagent.rs:37`）
  且两个派发工具都声明并发安全（`:2027`、`:2093`）；`LiveSubagents` **只有计数器没有准入闸**
  （`apps/coding-agent/src/subagent.rs:508`、`:512`，全仓 `Semaphore` **零命中**）；`bash` 输出
  `read_to_end` **无界累积**（`adapters/tools-basic/src/bash.rs:507`、`:512`，截断在 `:207` 才做）；
  子 agent 的 `CollectingSink` / `MemorySession` / 转录字符串**全量留内存**
  （`crates/ys-event/src/collecting.rs:8`、`crates/ys-session/src/memory.rs:11`、`subagent.rs:1521`）。
  ⬜ **待办**：R2（`bash` 有界收集，照 `adapters/tools-basic/src/exec.rs` 的 `run_bounded` 语义）
  无契约变更，可直接做；R1（子 agent 并发闸）改 ADR-0022 决策 15 的语义边界 ⇒
  **须先走 `arch-design`**。
  外部参考（`docs/arch/superagent-reference/notes.md` §1「槽满 ≠ 失败」）：做闸时要区分**准入拒绝与运行失败**
  （槽满不得计进健康统计），且**人发起的操作不被同一道闸挡住**。
  ⚠️ 主因归属**尚未确认**：本机读不到 cgroup / `dmesg`，需用户侧提供「Termux 是否打出 `signal 9`」
  与进程数峰值（报告 §5）。**确认前不要把 R1 当已定方案落地**。

- **TUI 鼠标**（[ADR-0050](adr/0050-tui-mouse-wheel-scroll.md) 滚轮；拖选 / 右键已由
  [ADR-0066](adr/0066-restore-in-app-text-selection.md) 恢复，选区实现在 `crates/ys-tui-coding/src/selection.rs`）：
  - ⬜ **模态浮层里的滚轮**：浮层自己读事件（`crates/ys-tui-coding/src/run.rs:796` 的
    `select_modal`），键位匹配后**没有**滚动分支、末尾 `_ => {}`（`:865`）掉鼠标
    ⇒ 会话列表 / 模型列表超过一屏时**无法滚动**，只能靠方向键逐项移动（跨屏时会自动跟高亮）。
    补法：在 `select_modal` 的匹配里加 `Event::Mouse` 臂改 `top` / 高亮。
    依据：`crates/ys-tui-coding/src/events.rs:130` 的模块头自标「模态浮层不吃滚轮（见 `docs/TODO.md` §C）」，
    ADR-0050 风险表同一行标**未做**。

- **TUI 渲染有两份独立失效键 —— 已出过一次真 bug，建议合并**：
  `RenderCache`（`crates/ys-tui-coding/src/cache.rs`）按 `(槽, src.len(), width)` 缓存 md 产物、
  且对「增长中」的条目**有意节流**（100ms 内沿用旧产物）；`TranscriptLayout`
  （`crates/ys-tui-coding/src/layout.rs`）另按 `entry_sig`（`:658`，assistant 只哈希 `s.len()`）
  决定要不要重渲染。两者叠加时「源已更新 + 产物滞后」会被第二份键误判成「已是最新」
  ⇒ 该条**永久停在半句话**。
  已修（`cc26be3`：`lines_for` 返回 `stale`，滞后时写 `STALE_SIG` 哨兵，`layout.rs:715`），
  但**根因是两份键**。⬜ **建议**：让 `TranscriptLayout` 完全依赖 `RenderCache` 的命中判定，
  删掉 `entry_sig` —— 否则两份键迟早再次漂移（下次可能不再是「能看出来」的形态）。
  诊断与排除过程见 `docs/reports/2026-10-28-tui-stream-tail-diagnosis.md` §6。
  改动面：`layout.rs` 的 memo 结构 + `cache.rs` 暴露一个「这一槽位是否最新」的查询，
  生产路径只有 `draw.rs` 一处调用 ⇒ 不涉及对外契约。

- **`kill_group` 仍是同步 fork**：已从锁内挪到锁外（段 2 无锁，`adapters/tools-basic/src/background.rs:765`），
  但 `snapshot`（`:726`）与 `sweep`（`:771`）仍调**同步** `kill_group`
  （`Command::new("sh")...status()`；`:218`、`:1191` 两处收尸同）。`proc_group::kill_group_async`
  （`adapters/tools-basic/src/proc_group.rs:40`）已存在，`bash` 已用它（`bash.rs:381`），
  要彻底解决需把 `sweep` / `snapshot` 的签名改异步。

- **`docs/arch/session-latency/` 的 D2（subagent 工具表约束）**：与 **A3** 是同一件事的
  `session-latency` 表述（子 agent 拿到与父**完全相同的**基础工具表，
  `apps/coding-agent/src/subagent.rs:1409-1413` 的 `child_tools` 每次派发重建），落地时合并处理；
  另需满足 D15「提示词不可见 + 执行时拒绝」双实现。
  ⚠️ 同文件 `:200` 把 ADR-0017 决策 5（摘要调用复用活前缀 + `tool_choice: none`）记为「未落地」，
  而 as-built 是**有意绕开**（`crates/ys-loop/src/compact.rs:328-329`：不复用 `tools` ⇒ 不需要
  `tool_choice`，`ModelRequest` 无此字段）—— 这属设计偏离，该进 ADR，**不是本清单的待办**。

- ~~**会话级「信道」提示（weixin 长文本治理）**~~ —— ✅ **2026-12-07 已落地**（`8a95c76`）：
  架构为 `SessionMeta.channel` + `prompt::build_system_prompt_for_channel`（末尾追加、只在缺省时写一次），
  weixin 桥传 `YUSHAN_CHANNEL=weixin`，子 agent 明确不继承。以下保留为设计依据，不再是待办：
  weixin 桥把**整回合**正文一次性回发，长回合（实测一次 `rounds=55`、771 s）产出巨量文本且
  `ret=-2 prepare failed` 直接失败（`~/.ys-weixin-channel/bridge.log`）。用户裁决：**信道上限提示
  写进会话（一次性），不做每轮注入**。
  - ⬜ **凭什么说没做**：`SessionMeta` **无**信道字段（`crates/ys-session/src/meta.rs:22` 的字段表止于
    `provider` / `model` / `effort` / `workspace` / `cwd`）；`build_system_prompt` **无**追加能力
    （`apps/coding-agent/src/prompt.rs:8`）。
  - ⚠️ **不能用 `.yushan/SYSTEM.md` 实现** —— 它是**整体替换**（`prompt.rs:10-13` 命中即 `return`），
    会连带丢掉工具清单 / guidelines / skill 目录段（`main.rs:1148` 的启动期告警就是这个代价）。
  - 方案四步：① `SessionMeta` 加 `channel: Option<String>`（`#[serde(default)]`，照 `workspace` 的
    向后兼容先例 `meta.rs:75`）；② `build_system_prompt` 增一个**追加**段（段序固定，不参与短路）；
    ③ weixin 建会话时写 `channel: "weixin"`；④ **恢复时按需补齐** —— 存量会话（`1796613075_256444135`）
    没有该字段，而 weixin 复用同一 session id（`apps/weixin-channel/src/bridge.rs` 的 `should_resume`）
    ⇒ 只做「创建时写」覆盖不到已有会话。
  - 成本口径：system prompt **每进程只建一次**（`apps/coding-agent/src/assembly.rs:198`）⇒ 会话级写入的
    增量是 0/轮；对照方案「每轮拼前缀」的成本点在 `bridge.rs:491` 的 `compose_prompt`。
  - ❗ **提示词只减少浪费，不保证长度**：兜底须在回发边界**确定性截断**，即下面两条。

> **实施顺序（已定）**：先 W1 → W3 → W2，会话级信道提示放最后。
> 理由：W1/W2 共用 `deliver` 一处，宜相邻实现；W3 改 `dispatch` 结构，夹在中间不与两者冲突；
> 第四条跨 `ys-session` + `prompt.rs`，是本批唯一的跨 crate 改动。
>
> ✅ **2026-12-07：W1 / W2 / W3 已落地**（`1a7bd6e`，review 后的 P1 修复与并发 flaky 根治在 `a6b1786`）。
> 验收合同、变异证据与计划外改动见 `docs/reports/2026-12-07-weixin-guard-report.md`。
> **本段只剩会话级信道提示未做**；下面三条（W1/W2/W3）正文保留为设计依据，不再当待办读。

- **weixin 回发边界确定性截断（W1，已定优先级最高）**：
  正文长度现在只受 `MAX_TURN_BUFFER_BYTES = 4 MiB` 约束（`apps/weixin-channel/src/config.rs:17`），
  等价于无上限；能发出的实际粒度是 `MAX_GRAPHEMES = 4000`（`config.rs:13`）⇒ 超长正文被切成几十段陆续发，
  每多一段就多一次可失败的发送。
  - 改法：`TurnOutcome.text` 送出前截断 + 一句「已截断，完整内容见本地日志」；
    在 `apps/weixin-channel/src/turn/reduce.rs:118-123` 的产出处做。
  - 另在 `apps/weixin-channel/src/bridge.rs:501` 的 `send_text` 加**段数上限**，超出不再切分。
  - 不碰跨 crate 契约（纯函数 + 一处调用），可直接测。
  - ✅ **已裁决（口径按字素）**：截断上限就用 **`MAX_GRAPHEMES = 4000` 字素**，不另立字节数 ——
    8 KB 按中文 3 字节/字只有 ≈2700 汉字，比现有分段粒度还小，会先截断再分段（口径打两套）。

- **weixin 回发失败必须对用户可见（W2，已定第二优先级）**：
  失败目前只进 `~/.ys-weixin-channel/bridge.log`（`apps/weixin-channel/src/bridge.rs:509` 的 `record`）⇒ 用户侧表现为
  「等了 771 秒，什么都没收到」，无法区分「还在跑」/「发失败」/「桥死了」三种状态。
  - 实测证据：`ret=Some(-2) errcode=None：prepare failed` 两条连发失败。
  - 改法：失败时补发一条**短**提示说明失败原因；
    调用点在 `apps/weixin-channel/src/bridge.rs:500-510` 的 `deliver`。
  - ✅ **已裁决（形态）**：补发内容为**简短中文 + 错误码**（如「发送失败：prepare failed」）；
    **只试一次不递归**（否则失败→补发→再失败会成环）。
  - 前置：短提示本身也要走同一个 `send_text` ⇒ 与 W1 的段数上限同一处，宜合并实现。

- **weixin `/stop`：终止当前 Agent 执行（W3，用户提出，代码零落地）**：
  现状下**没有任何办法从手机停掉一个跑疯的回合** —— `run_turn` 传的 limit 是 `None`
  （`apps/weixin-channel/src/turn/mod.rs:35`）⇒ **根本没有超时封顶**；`Command` 枚举
  （`apps/weixin-channel/src/bridge.rs:66-77`）与 `parse_command`（`:560-570`）都没有 stop。
  - ❗ **第一道坑：命令会排在当前回合后面**。`dispatch`（`bridge.rs:815-825`）在路由**之前**就
    拿用户的串行锁（`acquire_turn`，`:761-776`，等 `QUEUE_WAIT_SECS = 180`）⇒ 直接加一条
    `Command::Stop` **永远在最需要它的时候失效**（等 180 s 超时后丑拒）。
    ⇒ `/stop` 必须**绕过 `acquire_turn`**：在 `dispatch` 里先做一次轻量解析，是 stop 就走无锁旁路。
  - 改法（三步）：① `Command` 加 `Stop`，`parse_command` 加 `"/stop"`；② `turn/mod.rs` 给每回合一个
    **signal 通道**（照本仓「取消即消息」范式，`run_turn` 内部 `select!` 它）；③ stop 旁路经该通道
    向 agent 发 **SIGTERM**。
  - ✅ **已裁决（不上全局 pid 表）**：用 signal 通道而非 `user → pid` 全局表 —— 与 `BoundarySource` /
    `Abort` 范式一致，且天然避开 pid 复用的坑；代价是 `run_turn` 签名要改、测试跟着改。
  - 选 SIGTERM 不选 SIGKILL：coding-agent 已把它接成「只投 `Abort` 让回合在轮边界收手」
    （`apps/coding-agent/src/main.rs:1793-1801`），退出码 `75`，不是硬杀；SIGKILL 会留孤儿工具进程。
  - 与 W2 的联动：被终止的回合没有终局事件 ⇒ 落到 `TurnStop::Crashed { exit_code: 75 }`，
    **正是需要 W2 把它说出来的那种情况**。
  - ⚠️ **已知边界**：只杀 agent 主进程，其已起的工具子进程（如 `bash`）不在同一进程组管理内
    —— 彻底解决需复用 `adapters/tools-basic/src/proc_group.rs` 的组杀语义，本条目先不包含。
  - ✅ **已裁决（语义）**：只停**当前回合**，**不清空**排队（排队的是用户自己后续的话，不该连带丢弃）；
    无活在跑时回「当前无任务」。

- **（已否决，仅存判据）weixin 「只回发最后一段正文」**：`reduce.rs:152` 的
  `last_text = Some(take(text_buf))` 已为追问回合服务，改成「只发最后一轮」会**改变所有现存会话的观感**
  （中间说明 / 确认 / 提问全消失）；而巨量文本属**异常输出**，不值得用日常行为去换。

- **`toolset.rs` 的 `PATH` 改写会波及不持锁的用例**：`apps/coding-agent/src/toolset.rs:205`
  的 `set_path` 把进程 `PATH` 指向空目录（它自己持 `env_lock` + RAII 还原，纪律是对的），
  但**别的**用例若要 `spawn` 一个按 `PATH` 解析的二进制（`sh` 等）而**不持同一把锁**，
  就会在窗口期内拿到 ENOENT ⇒ 表现为「命令静默启动失败、留下孤儿进程」。
  本仓后台命令用例已整段持 `env_lock` 绕开，**隐患本身仍在**（`AGENTS.md`「测试隔离」条）。

## E. 待裁决摘要

本段**不是待办**，是一张**需要用户表态的短清单**；裁决后各自转入上面 A / B / C 或 ADR。

| # | 题 | 已核实的现状 |
|---|---|---|
| 1 | **ADR-0054 的状态板还做不做？** | ADR 状态是 `proposed`（非 accepted），9 条决策只落 ⑤（§A2b）。期间 `JournalingSink` + debug 日志已回答了「事后能不能看出子 agent 干了什么」的大部分 —— 剩下的是**推送式**状态（②③④⑦⑧⑨，含新 `AgentEvent` 变体）。选项：做全 / 缩到「TUI 状态行一行」/ 标 superseded |
| 2 | **A3 多角色还做不做？** | 设计自标「P3 条件触发」，触发条件 = 出现第二个内置角色的真实需求 —— 至今未出现；`Explore` 已用工具表过滤实现只读（`subagent.rs:1409-1413`）。建议移出本清单，回归设计文档的条件项 |
| 3 | **Termux R1 并发闸？** | 主因归属仍未确认（需「是否 `signal 9`」与进程峰值）；且 `e13c1f0` 已把 worker 线程数封顶 8 ⇒ 进程数画像已变，旧结论需重算 |
| 4 | **TUI 两份失效键合不合并？** | `entry_sig`（`crates/ys-tui-coding/src/layout.rs:658`）仍在，`STALE_SIG`（`:715`）只是止痛。改动面在渲染层，无对外契约 |
| 5 | **TUI 模态浮层滚轮？** | `select_modal`（`crates/ys-tui-coding/src/run.rs:796`）仍无滚动分支、`_ => {}`（`:865`）吃掉鼠标；会话/模型列表超一屏时只能方向键逐项走 |
| 6 | **A4 按调用类型分档强度接不接？** | 通道已通（`lib.rs:1632` 消费 `thinking.effort`），但 `crates/ys-loop/` 无一处赋值；需求是否真实存在未定 |
| 7 | **屏幕捕获做不做、放哪？** | ~~页面渲染~~ **已落地**（`skills/html-screenshot`，2026-11-28）。仅剩**屏幕捕获**：它是**唯一静默失败源**（无权限时 `screencapture` 仍 exit 0 且出假图；`xcap` 全屏路径同样不判权限）。选项：`apps/yushan-shot/` workspace 成员（进得进 `par-test.sh` 与变异测试）/ `skills/*/scripts/` 自举（进不了测试体系）/ 不做（无真实需求） |
