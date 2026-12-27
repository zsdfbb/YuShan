# 自学习回路设计 — 质量分析（arch-validate）

> 对象：[`design-learning.md`](./design-learning.md)（351 行）+ [`../adr/0097`](../../adr/0097-self-learning-reflection-loop.md)
> 维度：全量（可行性 / 可维护性 / 可理解性 / 简洁性与反过度设计 / 性能与可靠性）
> 日期：2026-12-26 ｜ 基线 `master` @ 7399195

## 结论

**总体：黄（可推进，但有 2 条必须先改、1 条必须补）**。方向对：不新增 crate、不改工具表、
复用已有 `ApprovalHandler` 与哈希判据、结果不回灌 —— 这几条是本仓既有机制的正用，不是新造。

必须先处理的不是「缺什么」，而是**文档自己前后矛盾**：

| # | 问题 | 严重度 |
|---|---|---|
| **F1** | 走查 §1.4 第 3→4 步自相矛盾：写 `USER.md` 不会触发下一轮重注 | 🔴 必改 |
| **F2** | 缺三个访问器（`Agent` 拿不到 `specs`/`limits`），M1 断言写不出来，§2 落点表漏了这项 | 🔴 必补 |
| **F3** | D8 说两个计数器，正文只用 `rounds` 一个；计数器放哪没写 | 🟡 必改 |

---

## 各维度

### 可行性 — 🟡 绿三黄二

| 检查项 | 判 | 依据 |
|---|---|---|
| 机制有已知实现路径 | 🟢 | 复盘 = 一次 `Agent::run_turn`；会话用现成的 `MemorySession::replace_all`（`ys-session/src/lib.rs:66`）；事件丢 `NoopEventSink`；限制用现成的 `ApprovalHandler`（`ys-loop/src/basic.rs:990`） |
| 依赖的底层能力可用 | 🟢 | 全部在本仓，无新依赖 |
| 不依赖未验证假设 | 🟡 | **缓存收益是估算，且文档自己已把口径改小到 1.1–1.3×**（§5 注）。真正站得住的是「不必新造一份会漂移的提示文本」 |
| 增量实现路径清晰 | 🟡 | **缺三项能力**：见 F2 |
| 里程碑可独立验证 | 🟢 | M1–M7 可测 |

**F2 展开** —— §3 数据流要求「`tools` 与父逐字节同表 + `limits` 用父的」，
但 `Agent` 现在只暴露 `tool_names()` / `context_window()` / `fixed_prompt_tokens()` / `system_prompt()`
（`crates/ys-runtime/src/agent.rs:122-146`），**没有 `specs()`、没有 `limits()`**。所以：

- M1 的「两者 spec JSON 相等」断言**现在写不出来**（拿不到 spec JSON，只有名字）；
- §3 的「limits = 父的 limits（max_rounds 压到 6）」**拿不到父 limits**，只能从 `Config` 重算一份。

必须补进 §2 落点表：`crates/ys-runtime/src/agent.rs` 加 `pub fn specs(&self) -> &[ToolSpec]`（或
`shared_specs()`）与 `pub fn limits(&self) -> &RunLimits`。这是**设计文档漏写的改动**，不是实现细节。

另一个被漏掉的可行性问题：**「后台起」拿不到借用**。`SubagentSetup::make_runner` 借
`&'a Config`（`subagent.rs:1183`），而 `tokio::spawn` 要 `'static`。复盘如果真「后台」跑，
`model: Arc<dyn Model>`、`Arc<MemoryStore>`、`Arc<Vec<ToolSpec>>`、system prompt `String` 都得先 owned 化；
如果不 spawn、就在回合边界同步 await，那用户会被复盘拖住（1 轮模型往返）。
**文档只写了「后台起」，没写这两条路选哪条** —— 这是 §6 风险表里缺的一行。

### 可维护性 — 🟡

| 检查项 | 判 | 说明 |
|---|---|---|
| 模块边界清晰 | 🟢 | `reflect` 落 app 层是对的（D4 论证成立：四样输入只在 app 层同时可得） |
| 依赖方向稳定 | 🟢 | `tools-memory` 仍不认识 `ys-loop`/`ys-runtime`（模块头既有约束不动） |
| 核心逻辑可单测 | 🟢 | 判据是纯函数，照 `post_turn.rs` 的形状 |
| 错误路径有机 | 🟢 | §3 失败分支四条都覆盖了，均静默降级到「这次不学」 |
| 并发安全 | 🟢 | 「共享同一个 `Arc<MemoryStore>`」这条**核实为真**：`apply` 的 `write_gate` 串行化 + 每次从镜像重算候选（`store.rs:315` 起） |
| 资源/生命周期 | 🟡 | 复盘的 `MemorySession` / `Agent` / 临时 `App`（`fold_plugin_tools` 建的）生命周期没写谁 drop 谁；`-p` 模式靠 2 秒 join 兜住 |

**一处已核实为「非问题」，别再加护栏**：`build_role_with_plugins` 会调 `memory.reopen(...)`
（`assembly.rs:254`）—— 看起来会覆盖镜像，实际 `reopen` 在 `roots == inner.roots` 时**早退**
（`store.rs:222`），所以复盘走同一条装配路径不会把在途写入冲掉。**不需要为它加锁或加开关。**

### 可理解性 — 🟡

| 检查项 | 判 | 说明 |
|---|---|---|
| 术语一致 | 🟡 | 「复盘」「自学习」「学习回路」三种叫法混用（`design.md` 用「学习」，本文用「复盘」），建议定一个并落 CONTEXT.md |
| 概念不 overload | 🟢 | `scope` 只指落点；`rounds` 只指模型轮数 |
| 与顶层设计对齐 | 🟡 | **F3**：顶层设计 §4.2 明确「两条独立的计数：记忆数用户回合、技能数工具轮次」，本文只用 `rounds` 一条，且没记为偏差 |
| 文档完整度 | 🟢 | §1 产物样例够真（三个样例都能照着敲出来） |
| 「秘密知识」 | 🟢 | 「指令必须作末尾一条消息而不是写进 system」这条坑写出来了（§5 注） |

### 简洁性与反过度设计 — 🟡（有 3 个可删/可改项）

删掉不会坏的，按收益排序：

| # | 机制 | 删除依据 | 删除风险 | 建议 |
|---|---|---|---|---|
| **S1** | `USER.md` 的 4 KB 块上限（§1.1 / M7） | **永远触发不了**：24 条 × 160 B = 3,840 B < 4,096 B，加上 `<user_profile>` 标签仍不一定超 | 无 | **删**，或写明它约束的是「含标签与自验句的整段」并给算式 |
| **S2** | M5「复盘不递归」（§4） | **近似恒真**：复盘跑的是一次 `run_turn`，没有任何路径会回到「回合结束」那个触发点。变异靶「去掉排除 ⇒ 跑出 3 次以上」构造不出来 | 无（真要做的是「每会话 ≤2 次」的计数，那已在 D8） | **删掉 M5**，把「每会话 ≤ 2 次」并进 M6 或单列 M5′ |
| **S3** | 风险表「敏感内容二次外发」（§6 第 4 行） | 外发面**零新增**：发的是同一个模型、同一段它已经见过的历史 | 无 | 降级为一行说明；真正该写的是「**基于不可信文件内容写盘 = 持久化放大**」，且它现在的护栏**只有提示词** |

**保留是对的（不要删）**：

- 「不新增 crate」（D4）—— 唯一调用方，拆了要穿四样边界。
- 「工具限制走运行期拒绝」（D2）—— 与「前缀字节一致」是一体两面，删任一条另一条就不成立。
- 「`scope` 必填不设缺省」（D6）—— 缺省就是今天的状态（画像层永远空）。

### 性能与可靠性 — 🟡

| 检查项 | 判 | 说明 |
|---|---|---|
| 成本模型有算式 | 🟢 | §5 给了对照形态；口径已从「2.5×」改成「1.1–1.3×」，诚实 |
| 缓存策略有效性 | 🟡 | **D1 引 `compact` 作「已验证先例」偏弱**：`compact::generate_summary` 传的是 `tools: Arc::new(vec![])`（`compact.rs:247`），而缓存前缀是 `tools → system → messages` ⇒ 它其实**没有**跨过工具表那一段。我们两头都一样，比它更强 —— 措辞要改，别拿它当证据 |
| 故障模式 | 🟡 | **父历史接近窗口 ⇒ 复盘回合自己触发压缩**（多一次模型调用，且会改写它自己的会话）。文档没写这条 | 
| 降级行为明确 | 🟢 | 四条失败分支都降级到「这次不学」 |
| 可观测性 | 🔴 | **只有「落一行日志」**。默认开的机制，学没学、花了多少 token、失败没有，用户与开发者都看不见（§9 明确不做可视化面板 —— 但至少要有一个计数落点，例如复用 `debug` 日志的 run 记录） |

---

## 风险排序（影响 × 概率）

| # | 风险 | 影响 | 概率 | 现在有处置吗 |
|---|---|---|---|---|
| **F1** | 走查声称「写 `USER.md` ⇒ 下一轮模型就变」 | 用户按文档验收会失败 | **必然**（文档自述） | ❌ 无 |
| **R1** | 前缀不一致（前缀从 0.1× 退回 1.0×） | 成本涨，且**不可观测** | 中 | ✅ M1 + 装配处 Skip |
| **R2** | 复盘拿不到 owned 数据（无法真后台） | 要么阻塞用户，要么代码写不出来 | 中 | ❌ 无（见 F2 展开） |
| **R3** | 父历史接近窗口 ⇒ 复盘自身压缩 | 多一次调用、可能改写它的会话 | 中 | ❌ 无 |
| **R4** | 基于不可信文件内容写盘（持久化放大） | 错误事实跨会话 | 低–中 | ⚠️ 只有提示词 + 配额 + retire |
| **R5** | 复盘与用户下一回合并发写记忆 | — | 低 | ✅ 已核实安全 |
| **R6** | 复盘拿到父的 `AutoApprove` | 工具限制失效 | 低 | ✅ 装配处显式构造 + 测试断言 |
| **R7** | `-p` / `--json` 早退截断 | 半途而废 | 低 | ✅ 2 秒 join + 原子落盘 |

**动手前必须先验证的仍是 R1**（文档已标）。**新增一条必须先定的：R2**（后台 vs 同步，二选一）。

---

## 改进建议

### 易修复（改文档即可）

1. **F1**：把 §1.4 第 3–4 步改成 —— 写 `USER.md` 的生效时机是**下一次装配**（下次启动 / `/resume` / 切换角色），
   **不是下一轮**；只有写 `MEMORY.md` 才靠哈希变化在下一轮重注。参照 Hermes 的口径：`USER.md` 是
   「会话开始时的冻结快照」，学到的习惯到达下一个会话。删掉「记忆索引因哈希变化……用户看到模型这次回答变短了」
   这句（那是 `MEMORY.md` 的机制，不是 `USER.md` 的）。
2. **F2**：§2 落点表补两行：`crates/ys-runtime/src/agent.rs` 加 `specs()` / `limits()` 访问器。
3. **F3**：D8 删掉「用户回合」那半个计数，或明确：**本次只做 `rounds` 一条**，并写明为什么偏离顶层设计 §4.2
   （两条计数是为「记忆 vs 技能」两个不同频次；本次技能写入还没做，所以只有一条）。
4. **S1 / S2 / S3**：按上表删或改。
5. **补一条不变量（缺）**：**`USER.md` 为空时系统提示逐字节不变**（同既有「空 `catalogue` 的输出是
   任意非空输出的逐字节前缀」）。不写这条，实现时一个空标签就会永久改变所有用户的前缀。
6. **Denied 文案要列白名单**：`ApprovalGate` 的 `Denied{reason}` 里点名「允许的工具是……，别重试」——
   Hermes 就是这么写的（`background_review.py:1493` 的 deny 文案带 “Do not retry {tool_name}”）。
   否则复盘会把轮数烧在被拒的调用上（`max_rounds=6`）。
7. 计数器**放哪**要写：`state.toml`（顶层设计 §4 的 `AppState` 已有位置）还是 `AppState` 内存？
   以及**什么时候清零**（`/new`？进程启动？）。

### 需讨论（有取舍，需要你拍）

8. **R2 后台 vs 同步**：建议**同步 await 但加 2 秒硬超时**（`tokio::time::timeout`）——
   比 owned 化四样数据简单得多，代价是最坏多等 2 秒。`-p` / `--json` 本来就要等它，一致。
9. **R3 历史过长**：建议加一条判据 —— 父会话估算 token 超过窗口 60% 就 `Skip`（不进压缩路径）。
   阈值可以后调，但要有个闸门。
10. **可观测性**：默认开的机制至少要能回答「这次会话学了吗」。最小做法：复用 `debug` 日志写一条
    `reflect: skipped(rounds=2) / ran(wrote=1, tokens=…)`，不新造 UI。
11. **「基于不可信内容写盘」**：护栏现在只有提示词。可考虑（不阻塞本次）：
    条目 `source` 已存（`MemoryEntry.source`），可加「复盘写入的条目标 mark，用户一眼可分」。

### 架构级（本次不做，但要留指针）

12. **技能写入 + 重扫**仍是缺口（顶层设计 §10 第二项）：本次 `scope` 是闭集 `user`/`project`，
    加第三个值（`skill`）走同一条路 —— §10 已写明，OK。
13. **两条计数（记忆数用户回合 / 技能数工具轮次）**的完整形态留给做技能写入那一轮。

---

## 与既有不变量的一致性核对

| 既有约束 | 本文是否守住 |
|---|---|
| `ys-core` / `ys-event` / `ys-protocol` 零 tokio | 🟢 不碰这些 crate |
| `ys-tui-coding` 不依赖 `ys-runtime` | 🟢 不碰 |
| `tools-memory` 不认识 loop/runtime/component | 🟢 只加 `Layer` 与 `scope` |
| 工具面恒定、前缀字节稳定 | 🟢 正是 D2 的理由；但**改 `remember` 的 spec 描述会一次性作废所有缓存前缀**（可接受，文档未提，补一句） |
| 事件只观察、Hook 才控制 | 🟢 复盘不引 Hook |
| 每回合必须新建 `BoundarySource` | 🟢 复盘回合不传 boundary（`Noop` / `None`）⇒ 不参与取消 |
| 注释 ≤1 行、文档中文 | 🟢 |
| 测试必须有变异靶 | 🟡 M5 的靶构造不出来（S2） |
| `docs/design.md` §12 条目对应 | 🟡 §7 说「对应 §12」但没列条目编号 |

**一处「顺带」提醒**：`remember` 加必填 `scope` 是**破坏性变更**，现有 12 处测试夹具
（`adapters/tools-memory/src/tool.rs` 多处 + `apps/ys-agent/src/memory_inject.rs:184`）都要补上 `scope`。
文档 §2 只写了「工具提示」一行，没提这批夹具 —— 实现时别漏（漏了会一片红）。

---

## 一句话

**方向对、落点对、机制对；先把 F1（走查自相矛盾）、F2（缺两个访问器）、F3（计数器口径）改掉，再砍 S1–S3 三处冗余，然后开工。**

---

## 修订记录（2026-12-26 第二轮）

review 的 13 条已全部处置：

| # | 处置 | 落点 |
|---|---|---|
| **F1** | ✅ 改写 §1.4 走查：`USER.md` 进稳定前缀 ⇒ 生效时机是**下一次装配**（下次启动 / `/resume` / 切换角色），**不是下一轮**；并在 §1.2 与 ADR 里明写「两个落点的生效时机不同」 | `design-learning.md` §1.2 / §1.4、ADR 决策 3 |
| **F2** | ✅ §2 落点表补两行：`Agent` 加 `specs()` / `limits()`（含「为何必需」一段）；并把「limits 用父的」写进 §3 与 D8 的理由 | `design-learning.md` §2 / §3、ADR 决策 4 |
| **F3** | ✅ D8 改成「本次只做 `rounds` 一条」，并明写**偏离顶层设计 §4.2**及为何（技能写入还没做）；计数器落 `AppState` 进程内，`/new` 清零 | `design-learning.md` §8 D8、ADR 决策 7 |
| **S1** | ✅ 删掉「渲染块 4 KB」这道闸（24×160=3,840 B 永远触发不了）；§1.1 / M7 / D7 / ADR 四处同步 | 四处 |
| **S2** | ✅ 删掉 M5「复盘不递归」（构造不出变异靶），换成 M5′「每会话 ≤ 2 次」；测试矩阵同步 | `design-learning.md` §4 / §7 |
| **S3** | ✅ 删掉风险行「敏感内容二次外发」，改成「**基于不可信文件内容写盘 = 持久化放大**」（护栏目前只能靠提示词，已标记为薄弱点） | `design-learning.md` §6、ADR Consequences |
| **R2（后台 vs 同步）** | ✅ 选**同步 await + 2s 硬超时**，不 `tokio::spawn`；把理由（`&Config` 不能进 `'static`）写进 §3 与 D8，并新增风险行「同步 await 拖住用户」 | §3 / §6 / §8 D8、ADR 决策 8 |
| **R3（历史过长）** | ✅ 入口判据加第三条：历史估算 > 窗口 60% 就 `Skip`；写入 §3 / §5 / §6 | 同 |
| **可观测性** | 🟡 本次**不做**可视化面板（仍写在 §9 明确不做），但 §3 写明了最小做法（`debug` 日志一行 `reflect: skipped/ran`） | §3 / §9 |
| **证据偏弱（compact）** | ✅ 改写 D1：**不把 `compact` 当先例**（它传 `tools: Arc::new(vec![])`，没跨过工具表）；只引那条约束本身 | §8 D1、ADR 决策 1 |
| **补不变量** | ✅ 新增 **M8 · 画像为空则零字节**（不渲染空 `<user_profile>` 标签）；测试矩阵同步 | §4 / §7、ADR Consequences |
| **Denied 文案** | ✅ §6 新增风险行：`Denied{reason}` 必须**列出自名单并说「别重试」**；ADR 决策 2 同步 | §6、ADR 决策 2 |
| **12 处夹具** | ✅ §2 落点表新增一行（`tool.rs` 多处 + `memory_inject.rs:184`）；§6 新增风险行；ADR 决策 5 同步 | §2 / §6、ADR 决策 5 |

**顺带新增的两条**（review 里提到但不在原 13 条内）：

- §6 新增「改 `remember` 的 spec 描述一次性作废所有缓存前缀」（接受，但得记）。
- §9 新增「不把 `USER.md` 做成会话中途可见」（要中途生效就得改成尾部注入，丢掉常驻的好处）。

**仍未解决、需用户拍的两个取舍**（review §需讨论 8–11）：

- 4 秒 / 2 秒超时阈值是否合意（先写 2s，实测后可调）。
- 历史 60% 窗口阈值是否合意（先写 60%，同上）。

---

## 第三轮修订（2026-12-27，用户三问后）

用户三问按序：① Hermes 怎么做的 → ② 「参考 hermes 改进设计，避免过度学习」+「用户需要时，可以指明 agent 记住他的习惯和知识」→ ③ 「如果触发了自学习，我希望能有一个展示的 tui 或者状态之类的」。

| # | 用户诉求 | 落到设计 |
|---|---|---|
| R3-1 | 避免过度学习（Hermes 参考） | D8 改为**两个跨回合计数器**（用户回合 10 / 工具迭代 15，照 `nudge_interval` / `creation_nudge_interval`）+ **写后清零**（本回合调过 `remember` ⇒ 两计数归零，照 `tool_executor.py:729-731`）。**否决上一稿 `rounds >= 3`**：那是回合*内*轮数，几乎每个干活回合都够 ⇒ 等于每回合都跑。频次从「每回合 1 次」降到约每 10 个用户回合 1 次（稀疏一个量级）。M5 拆成 M5′（计数门控）/ M5″（写后清零）。 |
| R3-2 | 用户要能指定让 agent 记住 | 新增 **D9**：会话里说「记住 X」/「以后都这样」⇒ 当回合就学（不看计数）；`/remember <文本>` ⇒ 直接写。新增 **M9**（显式入口不被计数拦）。 |
| R3-3 | 触发时要有可见的 TUI / 状态 | 新增 **D10** + §1.5：`Outbound::Output` 发两段纯文本（`⟳ 复盘中…` → `✓ 学到 N 条` / `✓ 学完，没值得记的`，3 秒后消失，复用 `status_note` 的 TTL）。**不新增 `AgentEvent` / `Outbound` 变体、不改 TUI 协议**（同 `/compact` 的两条 `Outbound::Output` 手法）。新增 **M10**（可见）/ **M11**（没跑就零输出）。 |
| R3-6 | 用户拍板：`-p` / `--json` 下这两行怎么走 | 选 **stderr**（与启动期提示同先例，`main.rs:1393`），**绝不进 stdout**；M10 加「`-p` 输出不含 `⟳`」变异靶。 |
| R3-4 | 成本表随新阈值重算 | §5 表标题由「每会话代价」改为「一次复盘代价」，并加「每回合都复盘（上一稿）」对照行（30 回合 ≈ 240k，是现设计的 ~10×）。 |
| R3-5 | ADR 口径同步 | `0097` 决策 7 改为 10/15 两计数 + 写后清零、删掉「本次只做 `rounds` 一条 / 每会话 ≤2 次 / 偏离 §4.2」；新增决策 10（可见性）。 |

**仍然未做（有意）**：跨会话恢复计数器（`/new` 归零）、阈值做成配置、复盘历史列表 `/reflect log`、复盘结果自动回灌主会话。

---

## 第四轮：实现后的独立 deep review（2026-12-27）

设计定稿并落地后，按 sequential-workflow 派了一个独立 deep review（不通过），
报了 **3 个 P0 + 4 个 P1 + 6 个 P2**。全部已修并各自补了变异靶。

### P0（三条都直接违背不变量）

| # | 问题 | 根因 | 处置 | 变异靶 |
|---|---|---|---|---|
| P0-1 | **画像从不落盘**（`~/.yushan/USER.md` 这个交付物不存在） | `MemoryStore::open` 恒传 `profile_path: None`，`open_with_profile` 无人调用 | `main.rs` 造 store 时改调 `open_with_profile(roots, Config::user_profile_path())` | `profile_layer_persists_to_its_own_file`（连 `open_with_profile` 的 profile 参数一起挡掉 ⇒ 3 条用例红） |
| P0-2 | **写后清零看整条会话**（不是本回合）⇒ 写过一次就永久静音 | `called_remember(&history)` 扫整条历史 | `called_remember(messages, since)` 加「回合起始历史下标」；三处入口（TUI / `-p` / `--json`）都在 `run_chain` 之前记 `turn_start_len` | `remember_call_is_detected_for_write_after_reset`（含「上一回合写过不算」断言） |
| P0-3 | **`count_writes` 恒为 0**（结果行永远是「没值得记的」） | 它扫 `result.final_message`（最后一条 **assistant** 消息），而 `ToolResult` 在单独的 `Role::User` 消息里（`basic.rs:1207-1211`） | 改成 `count_writes(&[Message])`，`run_reflect` 扫**整份复盘会话** | `run_reflect_reports_the_real_write_count`（真写一条 ⇒ 必须数出 1） |

### P1

| # | 问题 | 处置 |
|---|---|---|
| P1-1 | 开始行在复盘 await **之后**才发；且 TUI 把两行 `join("\n")` 成一条 `Outbound::Output`（状态行里会被前置 `✓ ` 还会带换行） | 把 `maybe_reflect` 拆成 `plan_reflect`（同步判据）+ `finish_reflect`（跑 + 返回结果行）；开始行由调用方**在 await 之前**单独发一条 `Outbound::Output`；`draw.rs` 的 `status_segments` 对已带 `✓`/`⟳` 的 note 不再重复前置 |
| P1-2 | `-p` / `--json` 的 `explicit` 硬编码 `false`（M9 只对 TUI 成立） | 两个模式都算 `is_explicit_request(&raw_task)`（展开前的原文）并传下去 |
| P1-3 | 画像路径丢 `Ambiguous` 护栏（同层重复 id 静默改第一条） | `slot_of` 改成计数命中：0 ⇒ `NotFound`、1 ⇒ 命中、≥2 ⇒ `MemoryReject::Ambiguous` |
| P1-4 | M3 的关键用例是空断言（假绿） | 换成 `reflect_does_not_grow_the_parent_session`（父 `Wiring` 长度不变）+ 端到端 `reflect_does_not_leak_into_the_session_file`（10 回合触发复盘后，jsonl 里不含复盘指令；带「必须真触发过」前置断言） |

### P2

| # | 问题 | 处置 |
|---|---|---|
| P2-1 | `/new` 没把两计数归零（`/clear`、`/resume` 换会话也一样） | 三处都 `self.reflect.reset()` |
| P2-2 | `/remember` 撞 id 的文案不可操作 | 撞 id 时区分「同一句已记下」/「id 被不同内容占用」两种说法 |
| P2-3 | `is_status_note` 用宽泛中文前缀做协议层分流 | 改成精确形态：`⟳` 开头，或**恰好**是 `✓ 学完，没值得记的` / `✓ 学到 <纯数字> 条` |
| P2-4 | `config.rs` 同一函数上叠了两个 `#[test]` + 注释矛盾 | 合并成一条，注释改成「两个开关的缺省都是开」 |
| P2-5 | `reflect.rs` 里 `let expects = text == "记住";` 恒真断言 | 改成正反两组明确断言 |
| P2-6 | 新增的多行注释违反「注释 ≤1 行」 | 本次改动引入的 12 处多行注释全部收紧（审计违规数 788 → 774） |

### 复核结果

修复后：`./scripts/par-test.sh 8` 全绿（73 个测试二进制）、两条 lint 通过、`cargo-build.sh` 干净。
每个 P0 都做了变异复跑（把修好的地方退回 bug 形态 ⇒ 相应用例变红）。

---

## 第五轮：修复后的第二轮 deep review（2026-12-27）

第二轮复审确认：**第一轮的 13 项全部真修好了，无 P0**（含变异靶验证）。但报了 **3 条 P1 + 2 条 P2**，已全部处置：

| # | 问题 | 处置 |
|---|---|---|
| P1-1 | `-p` 的显式判据套在**整条任务正文**上（`contains`），长任务几乎必命中 ⇒ 每个 `-p` 回合都绕过计数烧一次复盘 | `is_explicit_request` 收窄成两种形态：**首行以 cue 开头**，或**整段 ≤40 字且含 cue**。用例 `long_task_text_does_not_trigger_explicit_entry`（长任务不命中 + 短祈使命中） |
| P1-2 | `maybe_reflect` / `ReflectCtx` 是死代码（生产走 `plan_reflect` + `finish_reflect`），而有 6 条不变量用例测的是它 ⇒ 改生产接线不会让这些用例变红 | 把 4 条用例改成走**生产路径**（`drive` = `plan_reflect` → 开始行 → `finish_reflect`），删掉 `maybe_reflect` 与 `ReflectCtx`（dead_code 警告归零） |
| P1-3 | `~/.yushan/USER.md` 不随 `--config <path>` 派生（其它落点都跟着走） | `ConfigPaths` 新增 `user_profile` 字段（跟 root）；`config::set_user_profile_path` 由 `main` 在 `from_paths` 后播种（同 `worktree::set_worktrees_root` 的进程级槽模式）；`config::user_profile_path()` 读它、未播种回落 `$HOME`。用例 `user_profile_path_follows_the_config_dir` + `paths.rs` 的落点全集断言 |
| P2-4 | 取消 / 失败的回合也 `tick()` 计数（只增不减，下一次好回合突然跳阈） | `plan_reflect` 先判 `completed`，非正常收场**不推进计数**。用例 `cancelled_turn_does_not_tick_the_counters` |
| P2-5 | 开始行发送失败时 `?` 短路 ⇒ 复盘不跑完、结果行不发 | 改成 `send_or_flush` 的 Err 不短路：复盘照跑（计数与归零不漏），只是不再把结果行进 `lines` |

复审同时指出 M10 缺一条「`-p` 的 stdout 不含 `⟳`」的集成断言 —— 已补 `print_stdout_has_no_reflect_status_line`（`tests/headless_contract.rs`）：以显式入口 `-p "记住我喜欢简洁的回复"` 跑真实二进制，先断 stderr 含 `⟳ 复盘中`（前置：真的触发过复盘），再断 stdout 不含 `⟳`/`✓`。变异验证：把开始行也 `println!` 到 stdout ⇒ 红。

修复后 `./scripts/par-test.sh 8` 全绿（73 个测试二进制）、两条 lint 通过、`cargo-build.sh` 零警告。
