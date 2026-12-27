# 0098 — 自学习回路：用父 agent 原样再跑一回合复盘

## Status

accepted（2026-12-26；上下文见 [`arch/knowledge-layers/context.md`](../arch/knowledge-layers/context.md)、
顶层设计 [`arch/knowledge-layers/design.md`](../arch/knowledge-layers/design.md)、
设计 [`arch/knowledge-layers/design-learning.md`](../arch/knowledge-layers/design-learning.md)）

## 背景

`docs/arch/knowledge-layers/design.md` §10 列出五个缺口：`~/.yushan/USER.md` 落点不存在、
技能只读且只扫一次、人的约定文件无字节上限、记忆写入不可撤销、学习回路本身未实现。

前四个是落点与护栏；真正决定「能不能学」的是第五个：**什么时候、在哪里、以什么代价复盘**。
同类实现（Hermes Agent）是每轮之后 fork 一个 `AIAgent` 在后台线程重放会话快照，
继承父的 provider / model / 凭证 / **cached system prompt**，跑在 dispatch-side 工具白名单下，
写入直达 memory + skill store，主会话与 prompt cache 永不被触碰。

本仓的现状是：回合边界注入（`memory_inject::should_inject`）、记忆配额与拒绝回喂
（`MemoryStore`）、跨回合推进（`turn_advance::advance`）都在，但**没有任何「复盘」触发**。

## 决策

1. **复盘 = 父 agent 原样再跑一个回合**：`system_prompt` 字节、工具表 spec JSON、model id
   三者与父回合**完全相同**；输入是「父会话历史快照 + 一条 `Role::Harness` 复盘指令」。
   依据是缓存按字节前缀匹配（`compact.rs:121` 的同一条约束）。
   ⚠️ 不要把 `compact` 当**先例**：它传的是 `tools: Arc::new(vec![])`（`compact.rs:247`），
   只复用了 system 那一段、没跨过工具表 —— 引的是约束本身，不是那个实现。
   ⚠️ 真实的收益不是「省一倍」（估算差约 1.1–1.3×），而是**不新造一份要跟着工具表漂移的提示文本**。
2. **工具限制在运行期做**：复用已存在的 `ApprovalHandler`（`needs_approval` → `request_approval` →
   `Denied{reason}` ⇒ 该次调用变成一条错误结果回给模型）。**不裁剪工具表** —— 裁了就不命中缓存。
   `Denied{reason}` 必须**列出自名单并说「别重试」**（否则轮数烧在被拒的调用上）。
3. **结果不回灌主会话**：进 `MemorySession`（内存会话，可 `replace_all`），事件丢 `NoopEventSink`，
   不写 jsonl、不起父回合。
   学到的内容分两种生效时机（**不是同一回事**）：写 `~/.yushan/memory/MEMORY.md` 靠**已有的**哈希判据
   在**下一回合**自动重注；写 `~/.yushan/USER.md` 进的是**稳定前缀**，而前缀只在装配时构建 ⇒
   要等到**下一次装配**（下次启动 / `/resume` / 切换角色）。
4. **不新增 crate**：复盘需要的四样东西（父的 system prompt 字节、模型、同源重建的工具表、换掉的审批器）
   只在 app 层同时可得；拆 crate 要把四样各穿一遍边界，且只有 app 这一个消费者。
   **连带改动**：`crates/ys-runtime/src/agent.rs` 要加 `specs()` 与 `limits()` 两个访问器 ——
   现在只暴露 `tool_names()` / `context_window()` / `fixed_prompt_tokens()` / `system_prompt()`，
   拿不到 spec JSON（M1 断言靠它）也拿不到 `RunLimits`。
5. **`remember` 加必填 `scope`（`user` / `project`）**，落点由参数决定而不是工具名；
   `user` 写 `~/.yushan/USER.md`（用户画像，独立配额、常驻稳定前缀），`project` 写现有两层记忆。
   缺 `scope` **拒绝**，不设缺省 —— 否则模型永远不填，画像这层永远空着（就是今天的状态）。
   破坏性变更要一并改：工具 spec 描述、`tool_prompts.rs` 的 snippet/guideline、**12 处测试夹具**。
   **落点取向：默认 `user`** —— `project` 落在 `<cwd>/.yushan/memory/`，在用户仓库工作区里且
   `.yushan/` 不入 `.gitignore` ⇒ 写 `project` 等于把这条写进 git。所以文案把 `user` 定成缺省，
   `project` 只留给「换个仓库就不成立」的本仓事实，并明说它会进 git（个人习惯不进项目仓库）。
6. **自学习默认开，记忆随之默认开**（用户口径：「自学习默认开，这是用户的使用价值」）。
   配套：可关（一个开关）、可撤（`retire` 归档）、有界（24 条 / 160 B）、
   看得见（下一轮或下次装配生效；文件是普通 Markdown）。
7. **触发 = 两个跨回合计数器 + 写后清零**（照 Hermes：`nudge_interval: 10`、
   `creation_nudge_interval: 15`）：`turns_since_memory` 数用户回合（阈 10）、
   `iters_since_skill` 数工具调用迭代（阈 15）；任一过阈就跑一次，跑完两个都归零。
   **写后清零**：本回合模型自己调过 `remember` ⇒ 两个计数也归零（「刚学过就不马上再学」）。
   **否决上一稿的 `rounds >= 3`**：那是回合**内**轮数，几乎每个干活的回合都够 ⇒ 等于每回合都跑。
   计数器放 `AppState` 进程内（不进 `state.toml`），`/new` 归零；阈值当常量不立配置。
8. **用户可显式让它学**：会话里说「记住 X」/「以后都这样」⇒ **当回合直接跑一次复盘**（不等计数）；
   `/remember <文本>` ⇒ 直接写一条。自动回路只是**兜底**，不是唯一路径 —— 否则用户想教它时
   得等 10 个回合，把价值画在了「用户价值」上。
9. **同步 await + 2s 硬超时，不 `tokio::spawn`**：`AgentFactory` / `SubagentSetup` 借 `&Config`
   （`subagent.rs:1183`），`'static` 任务拿不到；要么 owns 化四样数据，要么同步等。
   选同步等：最坏多等 2 秒，代码量与风险低一个量级，且三条入口（TUI / `-p` / `--json`）行为一致。
10. **复盘要看得见**：`Outbound::Output` 发两段纯文本 —— 开始行 `⟳ 复盘中…`、结果行
    `✓ 学到 N 条` / `✓ 学完，没值得记的`，后者持 3 秒后消失（复用 `status_note` 的 TTL 机制）。
    **不新增 `AgentEvent` / `Outbound` 变体、不改 TUI 协议**（同 `/compact` 的两条 `Outbound::Output` 手法）。
    不跑复盘时**一条都不发**（M11）。
    **`-p` / `--json` 下走 stderr、绝不进 stdout**（同启动期提示的先例，`main.rs:1393`）：
    stdout 是给脚本的结果，不得被瞬时状态行弄脏。

## Considered Options

- **A · 父 agent 原样再跑一回合（采纳）**：命中缓存、零新造提示文本、结果不回灌。
- **B · 另建一个复盘专用 system prompt 的 agent**：否决 —— 前缀作废（1.0× 全价）；
  还要维护一份会跟着工具表漂移的文本。
- **C · 让子 agent 读会话 jsonl 复盘**：否决 —— 子表无 `remember`（追加段永不进子表），写完还得回流主会话
  并起一个父回合；且本仓 TODO 已排期给内置文件工具加路径边界检查，这条路会立刻断；读长 jsonl 要翻好几轮。
- **D · 把复盘做成 follow-up 回合写进主会话**：否决 —— 复盘的工具调用与结果永久留在 jsonl，
  且复盘回合有父表全表工具，模型可能顺手改文件。
- **E · 改 `ys-plugin` 内核加运行期挂载点**：否决 —— `plugin-kernel/context.md` §7 已定「自改进回路不是插件」；
  要让 `App` 生命周期延到运行期、`EventBus` 有真实消费点，是另一个大工程。

## Consequences

- 五处缺口里，本次落地 `USER.md` + `scope` + 复盘本体（设计文档 §1 的三件产物）；
  技能重扫、约定文件字节上限、撤销留作后续单元（`docs/TODO.md` 条目按完成度更新）。
- 两条硬约束必须守住：**前缀逐字节一致**（否则成本退回 1.0× 且不可观测）、**画像为空则零字节**
  （不渲染空的 `<user_profile>` 标签，否则所有用户的前缀被永久改变）。
  设计文档 §4 给了 M1–M9（含 M5′ / M5″）九条可测不变量与各自的变异靶。
- **避免过度学习的三道闸**：两个跨回合计数器（10 / 15）+ 写后清零 + 「本回合调过 `remember` 就跳过」。
  每会话的复盘次数从「每回合 1 次」降到**约每 10 个用户回合 1 次**（稀疏一个量级）。
- **用户主动教它的两个入口**（说「记住 X」/ `/remember`）：当回合就学，**不被计数拦**。
- **可见性**：状态行两段文案（`⟳ 复盘中…` → `✓ 学到 N 条`），走 `Outbound::Output` 不改协议；
  不跑时不发任何输出；不做历史列表（真正的历史就是磁盘上的两个 md）。
- **成本上限必须在入口判据里**：**父历史估算 > 窗口 60% 就 Skip**（防复盘回合自身触发压缩）。
- 默认开的代价是「会写用户磁盘」。处置是可关 + 可撤 + 有界 + 看得见；若将来要把用户级写入改成「先待批」，
  接口在 `remember` 的 `scope` 分支上，不需要改 `MemoryStore`。
- **已知薄弱点（review 指出）**：`基于不可信文件内容写盘` 的护栏目前**只有提示词**。
  条目已存 `source`，将来可加标记让用户一眼可分；本次不做。

## 相关

- [`arch/knowledge-layers/design-learning.md`](../arch/knowledge-layers/design-learning.md)
- [`arch/knowledge-layers/design.md`](../arch/knowledge-layers/design.md)
- [ADR-0076](0076-persistent-memory-opt-in-file-store.md)（跨会话记忆，两层位置键与项目级胜的遮蔽规则保留）
- [ADR-0082](0082-plugin-kernel-minimal-cordis.md)（插件内核；本 ADR 不动它的生命周期）
