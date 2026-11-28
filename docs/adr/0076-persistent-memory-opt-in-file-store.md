# 0076 — 跨会话长期记忆：opt-in 的单文件 store + 一个 `remember` 工具 + 每会话注入一次索引

给 coding agent 加**跨会话长期记忆**：一个 adapter（`adapters/tools-memory`）+ **一个** `remember` 工具（`add` / `revise` / `retire` 闭集）+ **每会话注入一次**的索引块（`Role::Harness`，标记带**内容哈希** ⇒ `/resume` 按内容变没变决定重注）+ 两层位置键（`<cwd>/.yushan/memory` 优先 `<home>/.yushan/memory`）+ 五道结构护栏。
**默认关闭**；不改 `prompt.rs`、不新增业务 crate、零新依赖、零新 trait；
**唯一动到 `crates/` 的是把 `SessionSlot` 从 `tools-basic` 提到 `ys-tool`**（避免 adapter → adapter 的生产依赖）。

## Status

accepted（2026-11-28）· 上游：`docs/arch/persistent-memory/context.md`（需求/约束/Q1–Q9）、
[`design.md`](../arch/persistent-memory/design.md)（三候选融合 + 全部实测成本）、
[`research.md`](../arch/persistent-memory/research.md)（Codex / Claude Code 2.1.183 / CodeWhale 源码直读）。
**未实现** —— 本 ADR 记录设计裁决，落地另起 exec plan。

## 背景

- **缺口**：agent 在会话里学到的东西**没有落点也没有入口**。仓库已有三层形似记忆的东西，
  但都不补这一格：`AGENTS.md` 只读（模型没有机制被促使去写）、skill 目录只在启动期扫一次
  （会话中途新写看不见）、会话 JSONL 是孤岛（本机 94 个会话 / 18 MB 无召回路径）。
- **靠「已有东西够用」不成立**：三者的共同缺口是**没有召回路径**，不是没有存储。
- **最硬的约束是前缀缓存**（`docs/arch/prompt-delivery/notes.md:22-38`）：注入到 `messages`
  尾部不命中缓存、比常驻稳定前缀贵约 10×。三家同类实现都证实这条 —— 它们常驻的永远是
  上界明确的小块（Codex ≤2 500 token / CC ≤200 行索引 / CW 32 条 12 KB）。
- **Q9 比 Q1 更承重**：记忆写歪会**跨会话放大**，且失败是**静默**的 —— 下个会话它读起来
  与别的事实没有区别。这是本需求唯一天然不可逆的风险。
- **前提**：`docs/design.md:32` 把「记忆」列为**可选组件** ⇒ 不进 `crates/ys-*`。

## Considered Options

三个候选由三个独立 subagent 在**互不可见**的条件下产出（同一 `context.md` + `research.md` +
同 8 条硬约束），完整内容内嵌在 [`design.md`](../arch/persistent-memory/design.md) §3。

| 候选 | 形态 | 采纳情况 |
|---|---|---|
| **甲 最小复杂度** | 单文件 + 一个 `remember` + 每会话注一次 | **骨架，采纳** |
| **乙 可扩展优先** | 一条一 `.md` + 4 工具 + 3 trait + `JOURNAL.md` | 否决；采纳它的一条警告（`retarget` 不可照抄） |
| **丙 成本优先** | 常驻索引（进 system prompt）+ 零新工具（复用 `write`/`edit`） | 否决主形态；采纳两条纪律（写拒绝/读截断、有界性与不变量写法） |

逐项：

- **召回形态**：常驻段 / 每会话一次 / 每轮注入 / 系统预取。**选每会话一次**。
  否决常驻段（丙）的**决定性是正确性**：`build_system_prompt` 在进程内只构建一次
  （`assembly.rs:253`，`main.rs` 只 `factory.build()` 一次）⇒ 常驻索引在 `/new` 之后必陈旧，
  而「刚让它记住一件事，新会话读不到」正是最常见工作流。否决系统预取（CC）：每条新用户消息
  2 次模型调用，而它的索引 200 行 / 25 KB 才**需要**先挑，我们 ≤24 条不需要。
  否决每轮注入：`notes.md:38`「内容不变却注入 = 纯浪费」。
- **写入路径**：收件箱（Codex）/ 直写 / 回合后抽取 subagent（CC）/ 显式命令。**选直写一个工具**。
  否决收件箱：它的价值前提是「模型碰不到正文」（后台 agent 的隔离手段），交互式 agent 里
  没有第二消费者 ⇒ ADR-0014 判据否掉。否决抽取 subagent：每回合一次额外派发，而实测一次
  工具往返 ≈14.3k 当量（`input=139 757 / cache_read=139 392`）。
- **作用域键**：只全局 / 位置 / `sha256(git origin url)`。**选位置**。
  否决 origin hash（乙 / 丙）：要 spawn `git`（还须抄 `post_turn.rs:40` 的 `env_remove("GIT_DIR")`），
  且用户认不出 hash 目录名 ⇒ 丙自己认领「换个目录就失忆，且用户无从发现」。
  本仓对稳定哈希的既有教义是手写 FNV-1a（`adapters/tools-web/src/store.rs:243`）——
  **本设计不用任何哈希**，作用域就是路径。
- **纠错**：`revise`+journal（CW）/ `dream` 后台作业（CC）/ usage 衰减（Codex）/ 零成本提示文本。
  **选「四道结构护栏 + 一句自验」**。否决 `dream`：调度器 + 模型调用 + 双门控，三个新概念；
  否决 usage 衰减：它的前提是「每轮只注 top-N 需要排序」，我们全量 + 硬上限没有排序；
  否决 journal 层：乙自己认领「两处多余状态 + 退役但仍在注入的 bug 面」。
- **复用既有 `write`/`edit` 写记忆**（丙）：技术上成立 —— 已核实 `write` 接受工作区外绝对路径
  （`Path::join` 遇绝对路径直接替换，`write.rs:44`；`absolute_notice` 只提示不拒绝，
  `tools-basic/src/lib.rs:45-49`）。**但结构上给不出护栏**：单条长度、撞 id、唯一命中、
  总量上限、自动带 `source` 全都得靠模型自觉，而 Q9 承重。

## 决策

### 1. 召回：每会话注入一次索引，判据是「标记的哈希是否等于当前内容」

```
注入 ⟺ 索引非空 ∧ 历史里不存在「哈希 == 当前内容哈希」的标记
```

块首行：`<memory_index v1 fnv1a:9a3c1f07 trust="untrusted">`。
哈希是渲染正文的 FNV-1a 前 4 字节，**手写**（`DefaultHasher` 跨 Rust 版本不稳定，
先例 `adapters/tools-web/src/store.rs:243`）—— 它要与**别的进程、别的版本**写进会话文件的旧标记比较。

与 `todo_inject.rs:29` 的第二条分支同形（`contains_marker`，`todo_inject.rs:109`），
但判据从「有没有标记」升级成「标记是不是当前这一份」。**四种情形同时正确**：

| 情形 | 「有没有标记」 | 「哈希是否等于当前」 |
|---|---|---|
| 新会话（`/new`，历史空） | 无标记 ⇒ 注 ✓ | 无标记 ⇒ 注 ✓ |
| 压缩吃掉块（`compact.rs:85`） | 无标记 ⇒ 注 ✓ | 无标记 ⇒ 注 ✓ |
| **`/resume` 含旧块的会话** | **有标记 ⇒ 不注 ✗ 陈旧** | 哈希不等 ⇒ **重注 ✓** |
| 同一会话内第 n 回合 | 有标记 ⇒ 不注 ✓ | 哈希相等 ⇒ 不注 ✓ |

- **为什么不落盘 `revision`**：`TodoStore` 的 revision 有意不落盘（`store.rs:118-124`）。
  而哪里需要 `revision`，哪里就冒出「`/resume` 把旧历史原样读回、进程内状态却是新的」这类分叉。
  本设计让**标记自己带内容指纹** ⇒ 判据所需信息全在历史里，不需要任何进程内或落盘状态。
- **为什么不用进程内 `last_injected_rev`**（`todo_inject.rs:29` 的形态）：那要在 `/resume` /
  `/new` / `/compact` 三处清零，**漏一个就回到同一个 bug 且无测试会红**。哈希判据没有清零动作。
- 注入消息 `role: Role::Harness`、**直接 append 不发事件**（UI 不显示），出站映射 `user`，
  TUI 画成 System 行（`prompt.rs` 一行不改）。
- **压缩后自愈是必需项**：`compact::plan` 按 token 预算尾扫（`compact.rs:85`），
  索引块作为普通历史消息会被摘要掉 ⇒ 历史里不再有标记，哈希判据自然重注。
  同一条性质还覆盖了手敲 `/compact`（`todo_inject.rs:5`）。

### 2. 写入：一个 `remember` 工具，三个动作闭集

```rust
enum MemoryOp { Add { id, text }, Revise { id, text }, Retire { id } }
```

**不设 `kind` 闭集**：它在本设计里没有任何消费点（不进渲染、不参与召回、不参与校验），
渲染的确定性只需 `(id)` 就是全序。ADR-0014 的判据（没有第二个消费者不建机制）过不去。

**五道结构护栏在 store 侧，不靠提示词自觉**（照 `TodoStore::apply` 的先例，`store.rs:184-192`）：

1. `add` 撞已有 id ⇒ **报错**，要求改用 `revise`；`revise` 未精确命中一条 ⇒ **报错**并回喂索引。
   （CW：*「silently editing the wrong note, or the first of three lookalikes, is worse than refusing.」*）
2. 单条 ≤160 B 且强制单行（`normalize_text` 折行 / 去控制字符）。
3. 总量 ≤24 条 / ≤4 KB，**超限拒绝写入**并回喂当前索引 —— 把淘汰变成**一次显式取舍**。
4. 每条自动带 `source: <session stem>`（`MemoryTool` 持 `Arc<SessionSlot>`；工具表进程级
   ⇒ 会话 id 只能运行时读槽）。**`source` 只存不渲** —— 渲进块会撞 M4（会话 id 是
   `1792932063_603511477`，`wiring.rs:361-366` 的 unix 秒 + 纳秒）。
5. 注入块用 `trust="untrusted"` **结构包裹**（开闭标签包住整个块，自验句在闭合之后）。
   这是**结构**护栏，不是提示词自愿遵守 —— 它把「这是数据不是指令」从内容层提到结构层。

`retire` = 追加到同目录 `MEMORY.retired.md` 再从主文件移除（可恢复 + 有审计，只一份文件）。

**落盘失败 ⇒ 返回 `Err`**（磁盘才是真值）。**不照抄** `TodoStore::save` 的静默语义
（`store.rs:335-357`：无返回值、IO 错误全丢）—— 那边「内存是本次进程的真值」，
记忆相反。且**先落盘、后改内存**，落盘失败时内存不动。
这一条与 D6 的立意同源：既然为「静默数据损坏」立了护栏，就不能在最后一步静默丢真值。

**工具排在父表追加段末位**（15 → 16 元，紧跟 `todo`）。`assembly.rs:238` 原话：
「位置本身不影响前缀：追加段里怎么排都不动子表那 11 项」⇒ 只一次性失效，
量级对照 `todo` 的 +1433 B（`toolset.rs:912`）。

### 3. 作用域：两层位置键，project 胜

```
<workspace>/.yushan/memory/MEMORY.md   # 项目级
<home>/.yushan/memory/MEMORY.md        # 用户级
```

与 `Config::default_skill_roots`（`config.rs:608`）**同锚点、同顺序语义**。
同 id 时 Project **整条替换** User，不做字段级合并（照 `skills.rs:69-83`）。

**`/new` 不清空、不 retarget** —— 磁盘上的 `MEMORY.md` 恒为真值，store 只是内存镜像。
⚠ 这与 `TodoStore::retarget`（`store.rs:264`，`/new` 时清空 + 删旧文件）是**有意的语义分歧**：
清单属于会话，记忆不属于。文档必须写明，否则后来者会「顺手统一」。

### 4. 纠错：五道结构护栏 + 一句自验

护栏（§2 的五条）+ 注入块自带一句自验（≈82 est token / 会话）：

> 记忆是过去某次会话的记录，不是当前事实。与眼前所见冲突时信所见，并考虑 `retire` 那条。
> **`AGENTS.md` 优先于记忆。**

**这条自验把 CC 的三分支对账规则压成一句**：配置（人写的）压倒观察（模型写的），没有第二分支。

**不做后台合并，替代品是硬上限**：CW 的注释直指 append-only 的后果（*append-only memory rots*）。
没有调度器，就用「满了拒绝写」把合并变成当场的一次取舍。

### 5. 写路径拒绝、读路径截断

| 产物 | 上界 | 超了 |
|---|---|---|
| 单条 / 条目总数 | 160 B / 24 条 | **拒绝写入并回错** |
| 注入块 | 4 KB | 按确定序累加，放不下的收起 + 末行 `- (+N more; grep <path>)`（照 `skills.rs:386`） |
| `MEMORY.retired.md` | 无上界 | 读路径不碰 |

索引截断可 `grep` 恢复；写入静默截断是**不可恢复的静默数据损坏**，且跨会话放大。

### 6. opt-in，默认关闭

默认 `remember` **不进工具表**。工具表进程级（`docs/arch/execution-efficiency/context.md:212`）
⇒ 打开需重启。理由：写歪的记忆跨会话**静默**放大是本需求唯一天然不可逆的风险，先让人选择。
成本是「用户不知道有这功能」⇒ 启动期一条提示（走 `toolset::build_tools` 的降级提示通道，
`toolset.rs:160-167`，`crux`：模块自己不 print）。

### 7. 不开任何新 trait；`SessionSlot` 上提一层

`MemoryStore` 用**具体类型**，不开 trait：第二实现只有测试替身 ⇒ `#[cfg(test)]` 内存构造即可。
`ScopeResolver` 不开 trait：作用域就是两个路径，纯函数够。
`MemoryRecall` 随决策 1 一起消失（没有独立检索面）。
按 ADR-0014 / 0021 的判据：**没有第二个真实消费者不建机制**。

**但 `SessionSlot` 要从 `adapters/tools-basic/src/background.rs:404` 提到 `crates/ys-tool`**
（`tools-basic` re-export 保持兼容）。不这么做就只能让 `tools-memory` 生产依赖 `tools-basic` ——
而那会开一个坏先例：仓内**唯一**的 adapter → adapter 先例是**测试用**的
（`tools-web` 的 `[dev-dependencies]`，`Cargo.toml:26` 明写「依赖方向仍是单向」）。
`SessionSlot` 的语义（进程级共享槽、`/new` 后整体切换）与「后台命令」无关，
它当初在 `tools-basic` 只因为那是唯一的消费者；第二个消费者出现就是搬家的时点。

## Consequences

- **稳态每轮 ≈6–12 est token**（只有 `remember` 的工具描述常驻，0.1×）；
  **每会话一次性 ≈554 est token**（典型 24 条，含信任包裹与自验句；满额条目上界 ≈2 420）。
  相对「常驻」的绝对差恒为 ≈499 当量 / 会话、**不随轮数增长** ⇒ 买断一个必然缺陷。
- **触发不可靠的最小验证必须先做**：判定口径已定 —— 跑 10 个真实任务会话，
  凡索引里有相关条目的场景记一次应当读；**主动 `read` 率 <30% ⇒ 形态需改**（回到常驻段或加预取），
  ≥60% 则形态成立，30–60% 之间只调提示词。没有阈值的实验做了不会收敛。
- **工具表 15 → 16 元，一次性前缀失效**（量级 +1.4–3 KB），**所有用户一次**。
  与 `todo`（14 → 15，+1433 B）同类，属既有先例。
- **项目级记忆落进用户 git 工作区**（`.yushan/` 目前不在本仓 `.gitignore`，已核实）。
  与 `<cwd>/.yushan/skills` 同级；**可 `git diff` / 可 review 本身是一道防线**。
  **明确不做脱敏器** —— 防线是工具描述里一句「会进 git，别写密钥」。
- **最大的功能风险是触发不可靠**：召回 100% 靠模型看到索引后主动 `read`。
  若模型不读，记忆功能上等于不存在 —— 而用户已经为「写」付过一次往返。
  ⇒ **动手前先做最小验证**：只加注入 + 说明（预置一两条记忆），观察主动 `read` 率。
  这条验证能否决整个形态，且比任何实现都便宜。
- **同会话盲区**：刚写完的条目不在本会话索引里（只有工具结果回读的一行）。
  必须在工具描述与注入说明里写明「以工具回读为准」，否则这是第一个 bug 报告。
- **跨进程并发写最后一次胜**，照 `TodoStore` 的既有语义（原子重写、不引锁文件）；
  极端情况丢一条记忆，不是坏数据。**不引锁文件**是因为它要处理陈锁 / 超时 / 崩溃残留
  三个新失效模式；真正的硬约束是 **`Mutex` 只护内存镜像，`std::fs` 全在锁外**。
- **原子写的 tmp 名必须含 `process::id()`**：本设计照 `tools-web` 的
  `<stem>.<pid>.<seq>.tmp`（`store.rs:258-262`），**不照** `TodoStore` 的 `tmp{seq}`
  （`store.rs:349`，无 pid，同目录两进程会撞名）。
- **两层遮蔽需要诊断通道**：project 静默替换同名 user 记忆 ⇒「用户级记忆失效」不可观测。
  照 `skills.rs:322` 的 `shadow_diagnostics` 先例，走 `take_degraded_hint`（只报一次）。

## 明确不做

embedding / 语义检索 · 任何 sqlite · 后台抽取 / 审计 / 合并作业 · usage 计数与衰减 ·
系统预取 · 独立检索工具 · `JOURNAL.md` 层 · git-origin 作用域键 · per-agent 记忆目录 ·
层级作用域 · 时间衰减 · `/remember` UI 命令 · 迁移脚本 · 脱敏器 · 跨机器同步 ·
`kind` 分类字段 · 渲进注入块的 `source` / 时间戳 · 锁文件 · `crates/ys-*` 的新 trait / 新业务 crate。
