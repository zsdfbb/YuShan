# memory-footprint — 架构上下文

## 概述

梳理 `ys-agent` 常驻内存（RSS）可以从哪里优化：找出随会话增长而无上限的驻留数据、热路径上不必要的历史整表深拷贝、以及「读了一整份却只交付几十 KiB」的浪费读。

## 现有架构

### 模块边界

一份「会话历史」在生产路径上只有 **1 份**权威副本：

| 持有者 | 形态 | 位置 |
|--------|------|------|
| session | `Arc<Vec<Message>>` | `crates/ys-session/src/memory.rs:9`、`jsonl.rs:18` |
| 模型请求 | 同一 `Arc`（`shared_messages()`） | `crates/ys-loop/src/basic.rs:532` |
| `ModelRequest::clone()` | 两个 `Arc` 引用计数 | `crates/ys-model/src/request.rs:12` |
| TUI | 不持 `Message`，只持渲染后的 `Vec<TranscriptLine>` | `crates/ys-tui-coding/src/app.rs:26` |
| `-p` / `--json` | 不持历史 | `apps/ys-agent/src/main.rs` |

所以「TUI 一份、session 一份」的推测不成立 —— TUI 那一份是**渲染产物**，与历史内容同量级但不共享结构。

### 核心抽象

- `MemorySession` / `JsonlSession`：`Arc<Vec<Message>>`，写路径走 `Arc::make_mut`（`crates/ys-session/src/memory.rs:37`）。
- `Session::shared_messages()`：trait 默认实现是 `Arc::new(self.messages().to_vec())`（`crates/ys-session/src/lib.rs:43`），生产实现覆写为 O(1) 的 `Arc::clone`。
- `RenderCache`（`crates/ys-tui-coding/src/cache.rs:49`）：每槽 `Slot { len, width, lines: Vec<Line<'static>>, rendered_at, forced }`，键 `(槽下标, src.len(), width)`。
- `TranscriptLayout::EntryMemo`（`crates/ys-tui-coding/src/layout.rs:13`）：`{ sig, render_sig, rev, lines: Vec<Line<'static>>, row_starts }`。
- `ChannelSink`（`crates/ys-wiring/src/channel.rs:77`）：有界 `mpsc` + `overflow: VecDeque<Envelope>`。

### 关键数据流

1. **每轮请求**：`session.shared_messages()` → `Arc::clone`（零拷贝）→ 只有本轮要注入提醒时才 `Arc::make_mut(...).push(...)` ⇒ 该轮整表深拷一次（`crates/ys-loop/src/basic.rs:504`）。
2. **回合末闸门**：`apply_turn_tool_budget` → `plan_elisions(session.messages(), …)` → 触发时 `to_vec()` + 逐条替换 + `replace_all` 写回（`crates/ys-loop/src/basic.rs:1212`）。
3. **模型调用**：`translate_request` 把历史翻成 `ChatCompletionRequest`（`adapters/model-openai-compatible/src/lib.rs:430`）→ 序列化结果进 `body_cache: Option<Arc<Vec<u8>>>` → 发送前 `(*body).clone()`（`:302`）。
4. **TUI 渲染**：`TranscriptLayout::sync` 逐条目 `render_entry`（`layout.rs:481`）→ assistant 走 `RenderCache::lines_for` → `draw.rs:1150` 对缓存行 `cloned()` 进 `EntryMemo.lines`；视窗切片时从 `EntryMemo.lines` 再 `clone()` 一轮（`layout.rs:324`）。
5. **`/resume`**：`wiring.session_messages().to_vec()` → `Outbound::SessionResumed { history: Vec<Message> }`（`crates/ys-protocol/src/request.rs:86`）跨信道 → UI 转 transcript。
6. **后台命令输出**：`bg_output.rs:130` 把整份输出文件 `read_to_string`，再交 `head_tail`（结果上限 50 KiB / 2000 行）。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|------|------|------|------|
| ratatui / ratatui-core | TUI `Line`/`Span`/`Paragraph` | | `Line { spans: Vec<Span> }`、`Span { style, content: Cow<'static, str> }` ⇒ `Line::clone()` 是深拷 |
| tokio | 运行时、`mpsc` | 1 | `worker_threads` 默认 `min(核数, 8)`，下限 1（`apps/ys-agent/src/main.rs:666-673`） |
| reqwest | HTTP | 0.12 | |

## 约束

- 技术：`ys-core` / `ys-event` / `ys-protocol` 不含 tokio；`ys-tui-coding` 不依赖 `ys-runtime`；UI 线程无 runtime 上下文。
- 性能：进程基线很小（`ys-agent --help` 峰值 RSS 实测 7 MiB），要治的是**长会话**下的增长与峰值，不是启动。
- 演进：TUI 缓存的键 `(槽下标, src.len(), width)` 与「源文本只增不减」的前提是 `docs/design-final/coding-agent-tui.md:531`（M14）的不变量，改缓存形状须同步改文档与用例。
- 演进：事件信道的「满时内部缓冲、不丢」是 ADR-0009 / 0011 / 0013 的契约，`crates/ys-wiring/src/channel.rs:440` 有用例钉住「保留而非丢弃」。
- 演进：`read.rs` / `bg_output.rs` 的可见行为受 `docs/design-final/tool-result-recoverability.md` 约束（截断通知 + 续读指针）。
- 组织：注释最多一行、函数 ≤100 代码行（`scripts/lint-fn-length.py`）、关键逻辑要能被 `scripts/mutation.py` 抓到。

## 需求范围

### 范围内

- 找出**无上限常驻**的数据，并给出收敛办法。
- 找出热路径上不必要的**整表深拷贝**。
- 找出**读了一整份却只交付一小截**的浪费读。
- 记录已防护项，避免后续重复排查。

### 范围外（明确不做的）

- 不做启动期优化（基线 7 MiB，无意义）。
- 不引入新分配器（jemalloc / mimalloc）作为默认方案。
- 不改「事件不丢」的信道契约。
- 不动 `read.rs` 的模型可见语义（是否限制整文件读入列待确认）。

### 关键场景

- 场景 1：一个长会话（几十轮、正文累计数 MB）跑到底，RSS 不应随轮数线性膨胀到不可用。
- 场景 2：一个 500 MB 的后台命令输出，不该在「看输出」时整份进内存。
- 场景 3：`/resume` 一个长会话，历史不该出现两份。
- 场景 4：网关返回 10 MB HTML 错误页，错误路径不该整份读入。

## 优化方向（按收益排序）

### P1 — TUI 渲染产物存了两份且永不淘汰

- 证据：`crates/ys-tui-coding/src/cache.rs:24`（槽位 `lines`）、`crates/ys-tui-coding/src/layout.rs:21`（`EntryMemo.lines`）；两份之间的搬运在 `crates/ys-tui-coding/src/draw.rs:1150` 的 `out.extend(rendered.lines.iter().cloned())`，以及视窗切片的 `layout.rs:324` 再 `clone()` 一轮。
- 量级：每条 assistant 正文同时占 源文本×1 + `RenderCache`×1 + `EntryMemo`×1；无明显总量上限（唯一上限 `MAX_CACHED_SRC = 256 KiB` 只挡单条，`cache.rs:15`）。
- 方向：让 `EntryMemo` 不留行文本（只留 `row_starts` / `sig` / `rev`），行统一从 `RenderCache` 借；或两侧共享 `Rc<[Line]>`。
- 附带：`transcript: Vec<TranscriptLine>`（`crates/ys-tui-coding/src/app.rs:26`）无裁剪、无折叠，`/resume` 还会整份 `clone`。
- 注意：不得违反 `docs/design-final/coding-agent-tui.md:531`（M14）的键与节流不变量 —— 「给槽位加淘汰」会打破「事件路径与帧路径读到同一份产物」的前提，故首选「合并成一份」而非「加 LRU」。

### P2 — 每回合的整表深拷贝

- `crates/ys-loop/src/turn_budget.rs:99`：`let mut sim: Vec<Message> = messages.to_vec()`，为逐步判定复制整条历史。触发前提是 `tool_result_tokens(turn_start..) > budget`（早退在 `:92`/`:96`），**不是每回合必付**；但本回合工具结果一多就付一次 O(历史)。
- `crates/ys-loop/src/basic.rs:1212`：真降级时再 `to_vec()` 一次 + `replace_all` 写回，同一回合同一数据拷两遍。
- 预算默认取 `effective_context_window() / 4`（`apps/ys-agent/src/main.rs:1335`），不为 0，故闸门是开着的。
- 方向：`plan_elisions` 只模拟残量（当前段总量 − 逐条降级省下的量），不必复制整表；`apply_turn_tool_budget` 只替换受影响下标。

### P3 — `/resume` 时历史多一份

- `apps/ys-agent/src/capabilities.rs:632`、`apps/ys-agent/src/main.rs:2705`：`wiring.session_messages().to_vec()` 整份深拷进 `ResumedSession.history`，再经 `Outbound::SessionResumed`（`crates/ys-protocol/src/request.rs:86`，字段 `history: Vec<Message>`）跨信道；`Outbound` derive 的 `Clone` 在任意 clone 时还会再拷一份。
- 方向：字段换 `Arc<Vec<Message>>`，或 UI 侧直接回放而不传消息本体。

### P4 — 「读了一整份，只交一小截」

- `adapters/tools-basic/src/bg_output.rs:130`：`std::fs::read_to_string` 读整份后台输出文件，再 `head_tail` 成 50 KiB（`bg_tools.rs:515` 同一模式，测试路径）。
- `adapters/model-openai-compatible/src/lib.rs:762` 与 `:933`：`response.text().await` 读整个响应体；同文件已有 `read_bounded_body(NON_SSE_BODY_LIMIT = 8 KiB)`（`:860`）未被这两条路径使用。
- 方向：后台输出按 `seek` 只读头尾有限字节；错误路径改用已有的有界读。
- 待确认（见下）：`adapters/tools-basic/src/read.rs:86` / `:173` 的整文件读入是否也治。

### P5 — 压缩/发请求时的瞬时三份

- `crates/ys-loop/src/compact.rs:163`（保留段 `.iter().cloned()`）、`:217`（摘要请求必须 `to_vec()`）、`crates/ys-loop/src/basic.rs:1218`（`replace_all` 写回）⇒ 压缩瞬间「新历史 + 旧 `Arc` + 摘要副本」并存。
- `adapters/model-openai-compatible/src/lib.rs:1335`（`translate_request` 生成与历史同量级的中间结构）+ `:334`（`body_cache` 再存一份 JSON 字节）+ `:302`（发送前 `(*body).clone()` 第三份）；带图场景叠加 `media.rs` 的 128 MiB 缓存。
- 方向：属于峰值优化，优先级低于 P1–P3；先量测再决定。

### P6 — 免改代码的一档

- `~/.yushan/config.toml` 的 `[runtime] worker_threads`：默认 `min(核数, 8)`（`apps/ys-agent/src/main.rs:666-673`），核多机器上降到 2–4 可省 MiB 级线程开销，代价是并发工具执行变慢。

## 已防护（不用治，避免重复排查）

- 后台 bash 输出：每路 `OUTPUT_CAP_BYTES = 2 MiB` + 环形 `TailCapture`，不扩容，超限继续排空丢弃（`adapters/tools-basic/src/bash.rs:24,160,230`）。
- `run_bounded`：stdout 截到 `byte_cap`，stderr 只留 `STDERR_KEEP = 4 KiB`（`adapters/tools-basic/src/exec.rs:29,236`）。
- 后台命令落盘：`max_output_bytes = 2 MiB` + 内核 `RLIMIT_FSIZE` 兜底（`adapters/tools-basic/src/background.rs:67,224`）。
- 交付给模型的正文：`head_tail(2000 行 / 50 KiB, 头 12.5 KiB)`（`crates/ys-tool/src/truncate.rs:6-8`）。
- web 响应：逐 chunk 读到 `FETCH_MAX_BYTES = 5 MiB` 即停，预分配上限 256 KiB，非 2xx 不读体（`adapters/tools-web/src/net.rs:22,124,158`）。
- `debug_log`：有界 `sync_channel(1024)`，满则丢弃并计数；单文件 64 MiB（`apps/ys-agent/src/debug_log.rs:66-68`）。
- 事件信道：容量 1024、下限 clamp 16（`apps/ys-agent/src/main.rs:633,636`）；出站 1024。
- TUI 输入历史 200 条（`crates/ys-tui-coding/src/history.rs:6`）；选中文本复制上限 256 KiB（`selection.rs:465`）；工具参数摘要 240 字符（`transcript.rs:47`）。
- 模型响应：SSE 逐行流式解析，不整段读体（`adapters/model-openai-compatible/src/stream.rs:38`）。
- 会话写路径：`JsonlSession::append` 只序列化新增一条，不碰整表（`crates/ys-session/src/jsonl.rs:240`）。
- `ModelRequest::clone()` 已是 O(1)（`docs/design-final/model-request-arc.md`、ADR-0071）。

## 未澄清问题

- [ ] **overflow 要不要设上限**（`crates/ys-wiring/src/channel.rs:81`）：当前**无容量上限**且「保留而非丢弃」是 ADR-0009/0011/0013 的契约，`channel.rs:440` 有用例钉住。设上限 = 允许丢事件或合并 `ModelTextDelta` = 语义变更，需先改设计文档与 ADR，不能当顺手优化。**待用户确认**（本轮不做）。
- [ ] **`read.rs` 的整文件读入是否也治**（`adapters/tools-basic/src/read.rs:86,173`）：读的是用户自己的文件，读大日志吃大内存某种意义上是预期；限制会改模型可见语义（`docs/design-final/tool-result-recoverability.md`）。倾向只修 `bg_output.rs`。**待用户确认**。
- [ ] **P1 的落地形态**：合并成一份（共享 `Rc<[Line]>`、`EntryMemo` 只留 `row_starts`）vs 加容量淘汰 —— 后者会破 M14 不变量，倾向前者。**待用户确认**。
- [ ] **P5 是否值得做**：峰值优化收益要先量测（含图 vs 纯文本两种会话）。
- [ ] **`transcript` 是否要水位折叠**（`app.rs:26`）：折叠会改 UI 可见行为（历史行消失），需产品判断。**待用户确认**。
- [ ] **是否需要可测的内存基准**：`scripts/audit.py ram` 现在只在 Linux 采 `/proc`（`snapshot()` 读 `/proc/<pid>/status`），本机是 macOS，跑不了；要不要补一条长会话 RSS 回归用例。**待用户确认**。

## 后续建议

- 先用 `arch-design` 对 P1 出方案（合并渲染产物 vs 共享 `Rc<[Line]>`，两者对 M14 键与节流的影响不同）。
- P2 / P3 / P4 改动面小、语义不变，可直接进 `sequential-workflow` 实现，改完用 `scripts/mutation.py` 验证用例能抓到回归。
- P4 的 `bg_output` 与 `lib.rs` 有界读可先用 `prototype` / 单测验证「头尾读取 == 整份读取」的等价性（必须逐字节一致，否则模型可见输出变了）。
- P6 可以现在就改配置验证效果，不需要代码。
