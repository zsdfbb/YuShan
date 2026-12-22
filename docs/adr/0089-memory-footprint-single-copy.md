# ADR-0089: 常驻内存优化 —— 渲染产物与历史只留一份，其余位置拿句柄

## 状态

提议（2026-12-22）→ **v2 修订（同日，审核后）** → **已实现（2026-12-22）**

> 修订内容：撤销初版决策 2（`MAX_CACHED_BYTES` 总量上限 + 逐出）；`Arc<[Line]>` 改 `Arc<Vec<Line>>`。
> 依据：`docs/arch/memory-footprint/review.md` 的发现 1（逐出与共享 `Arc` 互相拆台）与发现 2（`Arc::from(Vec)` 多一次全量拷贝，实测 40 MB ≈ 2.1 ms）。
> 实现报告：`docs/reports/2026-12-22-memory-footprint-report.md`。

## 上下文

进程启动基线很小（`ys-agent --help` 峰值 RSS 实测 **7 MiB**，macOS `/usr/bin/time -l`），
所以「启动慢/占内存」不是问题。问题在**长会话**：

1. **TUI 渲染产物存两份**。`RenderCache` 的槽位自持一份
   `lines: Vec<Line<'static>>`（`crates/ys-tui-coding/src/cache.rs:24`），
   `TranscriptLayout::EntryMemo` 又自持一份（`crates/ys-tui-coding/src/layout.rs:21`），
   两者靠 `draw.rs:1150` 的 `out.extend(rendered.lines.iter().cloned())` 搬。
   `Line` 是 `Vec<Span>` + `Cow<'static, str>`（ratatui-core 0.1.2）⇒ clone 是深拷。
   唯一护栏 `MAX_CACHED_SRC = 256 KiB`（`cache.rs:15`）**只挡单条**。
2. **每回合的一次整表 `to_vec()`**（罕见路径）。`turn_budget.rs:99` 为逐步判定复制整条历史；
   真降级时 `basic.rs:1212` 再 `to_vec()` 一次 + `replace_all`。触发前提是
   `tool_result_tokens(...) > budget`（早退在 `:90`/`:94`），不是每回合必付。
3. **`/resume` 时整份历史多一份**：`capabilities.rs:632` / `main.rs:2705` 的
   `session_messages().to_vec()` 进 `Outbound::SessionResumed { history: Vec<Message> }`。
4. **「读整份交一小截」**：`bg_output.rs:130` 整份 `read_to_string` 再 `head_tail`
   （交付上限 50 KiB / 2000 行，`crates/ys-tool/src/truncate.rs:6-8`）；后台输出文件
   本身已被限制在 2 MiB（`adapters/tools-basic/src/background.rs:224`），所以这不是
   无上限风险，是纯浪费。另有两处 `response.text()`（`lib.rs:762`、`:933`）读整个错误响应体，
   而同文件 `:858` 已有 `read_bounded_body`（上限 8 KiB 在 `:839`）没用上。

已防护项（本次不动）：bash 每路 2 MiB 环形 `TailCapture`、`run_bounded` 的 stderr 4 KiB、
web 逐 chunk 读到 5 MiB、`debug_log` 有界队列、TUI 输入历史 200 条、SSE 逐行流式解析、
`ModelRequest::clone()` 已 O(1)（ADR-0071）。

## 方案对比

| 方案 | 描述 | 优点 | 代价 |
|---|---|---|---|
| A 共享 `Arc` 一份（**选中**） | `RenderCache` 槽位与 `EntryMemo` 共享同一个 `Arc<Vec<Line>>`；预算模拟只扫 token；有界读 | 内容只有一份就不可能不一致；退化路径今天已存在，不新增机制；新类型 0 个 | `EntryMemo` 也持所有权 ⇒ 清缓存必须同步（唯一新增正确性义务） |
| B 两份 + LRU + 策略抽象 | 保留两份，加 `RenderBudget` / `EvictPolicy` trait / 配置驱动 | 扩展性好，将来可换淘汰策略 | **淘汰后两层分行**：`EntryMemo` 仍留旧行，`window()` 照旧画它，而 cache 已重算新行 ⇒ render_sig 与行内容静默分叉；新增 3 个抽象 |
| C 不缓存，每帧现算（Codex 形态） | 学 Codex TUI（`tmp/codex/codex-rs/tui/src/app.rs:582`）：cell 存 `Arc<dyn HistoryCell>`，每帧 `display_lines(width)` 现算 | 内存最省（无渲染产物常驻） | 长 assistant 条每帧整段 md 重解析 ⇒ 流式帧率退化；本仓 `RENDER_THROTTLE`（M14）就是为这个存在的 |

## 决策

1. **渲染产物唯一 owner 是 `RenderCache`**；槽位 `lines` 改 `Arc<Vec<Line<'static>>>`，
   `EntryMemo` 持同一 `Arc`（**不是**副本）。`draw.rs:1150` 的 `extend(...cloned())` 删除。
   键 `(槽下标, src.len(), width)`、`RENDER_THROTTLE = 100ms`、`forced` 语义**全部不动**
   （`docs/design-final/coding-agent-tui.md:531` 的 M14 不变量）。
   **必须是 `Arc<Vec<Line>>` 不是 `Arc<[Line]>`**：`Arc::from(Vec<T>)` 需重新分配并 memcpy
   （实测 40 MB ≈ 2.1 ms；`Arc::new(vec)` 为 0 ms）。
2. **不加渲染产物的总量上限**（初版有，已撤销）：在决策 1 下，逐出槽位只把 `Arc` 引用计数
   从 2 降到 1（`EntryMemo` 还持着它）⇒ **内存不释放**，却把命中退化成每帧重算 ⇒ 破坏
   `RENDER_THROTTLE`。真上限是 transcript 长度（`crates/ys-tui-coding/src/app.rs:26`），
   那是产品决策（见「不做」）。
3. **`plan_elisions` 只扫 token 数**，不 `to_vec()`；真降级时由 `basic.rs` 对 session 的
   `Arc` 做一次 `make_mut` 并只改受影响下标。
4. **`Outbound::SessionResumed.history` 改 `SharedHistory(Arc<Vec<Message>>)`**，手写 serde
   照 `crates/ys-protocol/src/envelope.rs:8` 的 `Source(Arc<str>)` 先例（`Outbound` 参与
   roundtrip：`crates/ys-protocol/src/request.rs:400`、`:467`），**不翻 serde 的 `rc` 特性**。
5. **有界读**：`ys-tool::truncate` 新增 `read_head_tail`（`bg_output.rs:130` 换它）；
   `lib.rs:762` / `:933` 换已有的 `read_bounded_body`。
6. **不做**：压缩与 `translate_request` 的瞬时峰值（不常驻、需先实测）；
   `channel.rs:81` 的 overflow 上限（改「事件不丢」契约，须先改 ADR-0009/0011/0013）；
   `transcript` 水位折叠（改 UI 可见行为）；渲染产物的总量上限（与决策 2 同因）；
   `layout.sync` 的每帧全量遍历 / `lines_hash`（要动 `render_sig` 语义，超本次边界）；
   `read.rs` 整文件读（改模型可见语义）；新分配器；`config.toml` 新键；启动期优化。

## 否决理由（可观察）

- **否决 B（两份 + LRU）**：同一帧内 `window()` 画的行与 `lines_hash` 算的行不是同一份
  （`layout.rs:322` / `:436`）。且内存只是被压到上限，没省掉那一份。
- **否决 C（每帧现算）**：流式期间每条 assistant 每帧整段 md 重解析 —— 那正是
  `RENDER_THROTTLE` 与 RenderCache 存在的理由（`coding-agent-tui.md:531`）。
- **撤销「总量上限 + 逐出」（初版）**：在共享 `Arc` 下落不下内存 —— 逐出只把引用计数从 2 降到 1
  （`EntryMemo` 按 transcript 等长增长，`layout.rs:138`），而行数据照旧常驻。结果是
  「内存没少 + 每帧重算」。
- **撤销「`Arc<[Line]>`」**：`Arc::from(Vec<T>)` 需重新分配 + memcpy（实测 40 MB ≈ 2.1 ms），
  而 `lines_for` 未命中时手里正是一份 `Vec<Line>`。
- **否决「`Message` 改 `Arc<Message>`」（D3 的替代）**：`crates/ys-core/src/message.rs:16`
  的每个字面量构造点、全部测试都要改，而 `ContentBlock` 里的 `String` 仍要深拷。
- **否决「resume 只传 session id」**：`ys-tui-coding` 不依赖 `ys-runtime`，拿不到 session ⇒
  要新增跨 crate 查询协议，比多传个句柄重。

## 后果

- `/clear` 与 `/resume` 必须**同时**清 `RenderCache` 与 `EntryMemo` —— 这是唯一新增的
  正确性义务，用 `Arc::ptr_eq` + 「reset 后 entries 为空」两个用例钉住。
- 上限不设 ⇒ 不再需要观测命中率（原来的 `md::render_calls()` 是 `#[cfg(test)]`，生产读不到）。
- 文件在两次读之间被外部改写时 `omitted_bytes` 可能偏差（仅超长后台输出），接受：
  真值仍在磁盘上、结果里照旧报出完整输出路径。
- **内存上限不变**：本次只省掉「每 MB 正文的 2 MB 重复」，不设总量上限；长会话的
  真上限仍是 transcript 长度。
- 每帧仍有、本次不动的成本：`layout.sync` 逐条遍历全部 transcript（`layout.rs:150-174`）、
  非 assistant 每帧重建行（`draw.rs:1174`）、`lines_hash` 逐字节哈希全产物（`layout.rs:436`）。
  它们比 `draw.rs:1150` 的 `cloned()` 更大，列入后续。
