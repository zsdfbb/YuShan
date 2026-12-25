# LLM 自主选择压缩上下文：调研与对 YuShan 的收益评估

> 日期：2026-12-24。缘起：检索「是否存在由模型自主决定压缩上下文的开源项目与研究」，
> 并判断对 YuShan 是否有益。
>
> **状态：调研记录，未做实现决策。** 本文只陈述外部工作的事实与基于当前代码的评估，
> 不作为设计变更依据；若要落地，需另走 `arch-explore → arch-design → arch-validate`。

---

## 1. 结论先行

1. **有，且是 2025–2026 的活跃方向**：从 rubric 门控、双工具自主管理，到把压缩做成可调用工具，
   均有论文与开源实现；生产 CLI（Claude Code / Codex / OpenCode）默认仍是**阈值派**。
2. **对 YuShan 有明确收益，但强依赖模型能力，不宜默认开启**：收益主要在**压缩时机**
   （语义边界而非 85% 阈值）与**用户原话硬保留**，不在立刻引入「模型自写摘要工具」。
3. **最大的确定性收益不需要改架构**：把「用户发言逐字 + 所指锚 + 常驻约束」由 harness 用代码注入
   保留段，不交给摘要模型自觉。外部实测显示这条从 ≈0% 提到 78–100%。

---

## 2. 外部工作清单

### 2.1 研究：模型自主决定何时 / 如何压缩

| 工作 | 机制 | 结果 | 边界条件 |
|---|---|---|---|
| **SelfCompact**（[arXiv:2606.23525](https://www.alphaxiv.org/abs/2606.23525v1)，JHU + Apple，NeurIPS 2026） | 压缩工具 + 轻量 rubric：每若干步让模型输出 `COMPRESS`/`CONTINUE` 并给逐字证据；子任务解决或收敛时压，推导中途/卡住时抑制 | 6 个基准 7 个模型：数学 +18.1 分、agentic search +5~9 分，单题成本降 30–70% | **消融表明只给工具不够**：去掉 rubric 后退化到固定间隔摘要水平；探测本身有额外调用开销 |
| **Focus / Active Context Compression**（[arXiv:2601.07190](https://arxiv.org/html/2601.07190v1)） | `start_focus` / `complete_focus` + 持久 Knowledge block：子任务结束把学习固化进块，删掉区间内原始消息，上下文呈锯齿形 | N=5 SWE-bench Lite（Haiku 4.5）：token -22.7%（14.9M→11.5M），准确率持平 3/5，平均 6.0 次自主压缩 | **被动提示只压 2 次、省 6% 且掉准确率**；靠「每 10–15 次工具调用必须压」的强提示 + 系统提醒才拿到上述收益；1/5 实例反而 +110%（压缩丢了上下文导致重复探索） |
| **CTXAgent**（[arXiv:2610.34425](https://ar5iv.labs.arxiv.org/html/2610.34425)，[开源](https://github.com/MatthiasHBusch/CTXAgent)） | `compact_context(summary, keep_from, keep_ids)` + `curate_context(drop=[{id,note}])`；**模型自己在工具参数里写交接摘要**，无额外摘要调用；一段系统提示 + 每 25 批工具的 review 提示 + 阈值兜底 | 7 个前沿模型、35–212 轮混合会话：Opus 5.5 比 Claude Code 省 34–49% 且成功率持平；多数模型分数不降 | **收益强依赖模型**：Haiku / Muse Wonder 从不调用压缩；Sonnet 3 次里只压 1 次；Sol 摘要过长，输出 token 涨 2.4–5×，反比 Codex 贵 16% |
| **CAT / Context as a Tool**（[arXiv:2512.22087](https://www.alphaxiv.org/abs/2512.22087)） | 把压缩提升为可调用工具，固定段 Q + 长期记忆 M(t) + 高保真近期交互；用离线轨迹重构 + SFT 训练 `SWE-Compressor` | SWE-bench Verified 57.6%；150→500 轮预算下仍 +8.5% | 需要训练数据与微调，不适合轻量 harness |

工程侧对照：[Compaction in CC, Codex, and OpenCode](https://lexifina.com/blog/compaction-in-cc-codex-and-opencode)、
[CTXAgent §1/§2](https://ar5iv.labs.arxiv.org/html/2610.34425) 记录：Claude Code 先裁旧工具输出、近窗口再摘要；
Codex 在窗口减约 13k 处服务端压缩并保留最近用户消息；OpenCode 到配置窗口才压。
Anthropic 另提供 compaction-on-demand 原语，可由应用/模型决定触发点。
索引集：[Awesome-Agent-Context-Compression](https://github.com/YerbaPage/Awesome-Agent-Context-Compression)。

### 2.2 实测反例：压缩丢的是什么

[xinye87v5/ctx-compression](https://github.com/xinye87v5/ctx-compression)（方法论仓库，含被撤回结论，
样本量普遍 n=2–10，需按条件解读）给出三条对 harness 设计最要紧的发现：

1. **「人说过什么」最不可再生**：官方压缩指令要求「逐字引用用户原话」，实测逐字存活率仅 **7%**；
   短发言（「同意」「可以」）在摘要里几乎不留痕，其指向完全丢失。
2. **召回通道形同虚设**：19 次压缩事务中 recall 类工具调用 **0 次** —— 压缩近似不可逆。
3. **harness 代码注入可解**：把「用户发言逐字 + 所指锚」改由代码注入，主指标从 ≈0% 提到 **78–100%**。

其组织性原则：区分**工作台型历史**（上下文即工作台，丢段要重新抠）与**进度型历史**（磁盘有，丢了无所谓）；
压缩的第一性决策不是「保留多少」而是「这段历史是哪一类」；**可逆性优先于任何打分技巧**。
理论依据为 arXiv:2607.08032（Rate–Distortion 视角：可达到的压缩比 ∝ 1/I*(Q)，query-agnostic 要付 H(Q) 的代价）。

---

## 3. YuShan 现状（带指针）

| 事实 | 指针 |
|---|---|
| 自动压缩是**纯阈值**、内容无关：Step 4b 判 `estimated + fixed > policy.trigger_at(window)` | `crates/ys-loop/src/basic.rs:508-525` |
| `CompactPolicy` 默认 `trigger_ratio = 0.85`、`keep_ratio = 0.10`，窗口经 `[context_window]` / 有效窗口 cap 派生 | `crates/ys-component/src/compact.rs:9-57`、`docs/design-final/compaction.md:11-15` |
| `plan()` 按 token 从尾部机械切分，带 B-1 两段非空、P1-2 保留段首条不得含 `ToolResult` 两条硬不变量 | `crates/ys-loop/src/compact.rs:26-73`、`docs/design-final/compaction.md:76-90` |
| `execute()` 校验 `plan` 完整覆盖 `0..len`，调一次模型生成摘要；请求复用活对话 system + 前缀以命中 KV cache；失败零副作用 | `crates/ys-loop/src/compact.rs:122-205`、`crates/ys-loop/src/compact.rs:229-275`、`crates/ys-loop/src/basic.rs:180-248` |
| 摘要 prompt 要求逐字引用路径/命令/错误文本，无「用户原话逐字」与常驻约束的硬保证 | `crates/ys-component/src/compact.rs:60-94` |
| `/compact` 与自动触发共用 `plan()`/`execute()`；事件 `ContextCompacted` / `ContextCompactionFailed` 与 `RoundUsage{purpose:"compaction"}` 已齐备 | `docs/design-final/compaction.md:19-23`、`docs/architecture.md:745-751` |
| 压缩归 `Compaction（回合内）` 桶，已有 | `docs/extension-points.md:35`、`docs/extension-points.md:51` |
| 无 recall 通道：JSONL 在盘上，但压缩后模型看不到 | `docs/design-final/compaction.md:107-113`、`docs/architecture.md:683` |

---

## 4. 收益评估

### 4.1 可能的收益

1. **时机**：在子任务完成 / 收敛点压缩，而非撞到 85% 才压。SelfCompact 的核心结论是「何时压比压多少更重要」；
   当前切点完全不看语义，可能在推导或连续试错中途腰斩。
2. **成本**：CTXAgent 式「模型自写交接摘要」可省掉每次压缩的一次 `complete` 调用，并把长会话稳定在远低于阈值的水平。
   YuShan 支持 resume、单会话承载多任务，正是混合会话场景。
3. **架构契合**：自主压缩本质是**工具调用**（模型决策），不是 Event，也不引入 Hook 系统，与 ADR-0014 不冲突；
   落在已有 Compaction 桶内，事件与 usage 记账可复用 `run_compaction`（`crates/ys-loop/src/basic.rs:180-248`）。

### 4.2 风险与代价

1. **模型依赖是硬约束**：CTXAgent 7 个模型仅 2 个稳定受益。YuShan 面向多种本地/远端模型
   （GLM、MiMo、Strata 等），默认开启很可能是负收益（不用、过度压缩、或摘要过长）。
2. **不可逆丢失**：摘要 prompt 对用户原话和常驻约束无硬保证，且无 recall 通道；
   外部实测「交给模型自觉」的逐字存活率只有 7%。
3. **缓存经济学**：CTXAgent 指出每次改写从切点起失效 prompt cache；YuShan 现有 `generate_summary`
   特意复用活对话前缀保缓存（`crates/ys-loop/src/compact.rs:228-252`），高频小改（curate）会抵消收益。
4. **实现面**：工具要能改 session，需控制类工具或 registry 例外；模型自定 `keep_from` 必须复用
   `plan()` 的 B-1 / P1-2 不变量与 `execute()` 的覆盖性校验，否则会压出孤立 `ToolResult` ⇒
   之后每轮 provider 400，会话锁死到 `/new`（`docs/design-final/compaction.md:83-90`）。
5. **证据门槛**：收益需真实模型 A/B 才能证伪，mock 测试只能验不变量。

---

## 5. 建议路径（按风险递增）

1. **先测量**：用 `--json` + usage 统计记录压缩次数、前后 token、压缩后是否重复读文件/重复工具调用；
   按 ctx-compression 口径补「用户原话逐字保留率」「所指有痕」「常驻约束存活」三项。
2. **零结构改动**：把「用户发言逐字 + 所指锚 + 常驻约束」由 harness 用代码注入保留段，
   不交给摘要模型自觉；必要时调整 `CompactPolicy.summary_system_prompt`。收益最确定、风险最低。
3. **可选实验**：默认关闭的 `compact_context` 工具原型 —— 模型自写摘要 + 显式 `keep_from` 锚，
   复用 `run_compaction` 的事件/usage 记账，保留 85% 阈值作兜底；仅在实测受益的模型上开启。
4. **不建议**：rubric 探测（每 N 轮多一次模型调用，成本与延迟都高）与训练型 CAT（需 SFT，超出本仓定位）。

---

## 6. 未决项

- 用户原话逐字保留段放在哪一条消息、如何避免每次压缩重复累积（与 `merge_summary_into` 的交互）。
- 若做自主压缩工具，它与 `Boundary::Compact`（`/compact` 回合中投递）如何区分与记账。
- 是否值得为「工作台型 vs 进度型历史」引入显式分类，还是只靠保留用户发言即可覆盖多数场景。

---

## 7. 来源

- SelfCompact — https://www.alphaxiv.org/abs/2606.23525v1 （arXiv:2606.23525）
- Active Context Compression (Focus) — https://arxiv.org/html/2601.07190v1 （arXiv:2601.07190）
- CTXAgent — https://ar5iv.labs.arxiv.org/html/2610.34425 （arXiv:2610.34425），代码 https://github.com/MatthiasHBusch/CTXAgent
- Context as a Tool (CAT) — https://www.alphaxiv.org/abs/2512.22087 （arXiv:2512.22087）
- ctx-compression — https://github.com/xinye87v5/ctx-compression
- Awesome-Agent-Context-Compression — https://github.com/YerbaPage/Awesome-Agent-Context-Compression
- Compaction in CC, Codex, and OpenCode — https://lexifina.com/blog/compaction-in-cc-codex-and-opencode
