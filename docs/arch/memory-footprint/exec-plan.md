# memory-footprint 执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 上下文引用：`docs/design-plans/2026-12-22-memory-footprint.md`
> 设计依据：`docs/arch/memory-footprint/design.md`（v2）+ `docs/adr/0089-memory-footprint-single-copy.md`

## 接口冻结（soft 依赖的前提）

- `ys_tool::truncate::read_head_tail(path: &Path, max_lines: usize, max_bytes: usize, head_bytes: usize) -> std::io::Result<HeadTail>`
  - 产出与 `head_tail(&fs::read_to_string(path)?, max_lines, max_bytes, head_bytes)` **逐字段相同**
  - 内存 O(1)（流式数行 + 只读头尾），IO 仍 O(文件大小)
- `ys_tui_coding::cache::RenderCache` 槽位 `lines` 改 `Arc<Vec<Line<'static>>>`；
  `Rendered.lines: &'a [Line<'static>]`（借用形态不变）＋ 新增 `lines_arc: Arc<Vec<Line<'static>>>`（或 `Rendered { lines: Arc<Vec<Line>>, stale: bool }`）
- `ys_tui_coding::layout::EntryMemo.lines` 改 `Arc<Vec<Line<'static>>>`
- `ys_protocol::request::SharedHistory(Arc<Vec<Message>>)`（手写 `Serialize`/`Deserialize`，照 `envelope.rs:8` 的 `Source`）
- `ys_wiring::Wiring::shared_messages(&self) -> Arc<Vec<Message>>`（新方法，转调 `self.session.shared_messages()`）
- `ys_loop::turn_budget::plan_elisions(messages: &[Message], turn_start: usize, budget: usize) -> Vec<usize>`（签名不变）
- `ys_tools_basic::bg_output::assemble` 签名不变（新的 `read_head_tail` 路径走新函数 `assemble_from_path`）

## 基线

- **基线 ref**: 由 `baseline.sh` 填写（Phase 3.0）
- **工作区快照**: 由 `baseline.sh` 填写

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | TUI 渲染产物只一份：`RenderCache` 槽位与 `EntryMemo` 共享同一 `Arc<Vec<Line>>`，`draw.rs:1150` 的每帧 `cloned()` 删除；`reset()` 后无孤儿 | `crates/ys-tui-coding/src/cache.rs`, `crates/ys-tui-coding/src/layout.rs`, `crates/ys-tui-coding/src/draw.rs` | — | L | deep |
| U2 | `plan_elisions` 不复制整表：只按已算出的 token 数扫描，输出下标集与今天逐位相同；`strong_count` 不增 | `crates/ys-loop/src/turn_budget.rs`, `crates/ys-loop/src/basic.rs` | — | M | deep |
| U3 | `read_head_tail` 与 `head_tail(整份读)` 逐字段相同（含无尾换行/超长单行/CJK/空文件），内存 O(1) | `crates/ys-tool/src/truncate.rs`, `crates/ys-tool/src/lib.rs` | — | M | deep |
| U4 | 后台输出改有界读（`bg_output.rs:130` 换 `read_head_tail`）；错误响应体两处 `response.text()` 换 `read_bounded_body` | `adapters/tools-basic/src/bg_output.rs`, `adapters/tools-basic/src/bg_tools.rs`, `adapters/model-openai-compatible/src/lib.rs` | U3(soft) | M | deep |
| U5 | `/resume` 历史共享：`SessionResumed.history` 即 `SharedHistory`，与 session 的 `Arc` 同分配（`Arc::ptr_eq`） | `crates/ys-protocol/src/request.rs`, `crates/ys-wiring/src/wiring.rs`, `apps/ys-agent/src/capabilities.rs`, `apps/ys-agent/src/main.rs`, `apps/ys-agent/src/app_loop.rs`, `crates/ys-tui-coding/src/app.rs` | — | M | deep |

**files 相交检查**：U1 只改 `cache.rs` / `layout.rs` / `draw.rs`；`crates/ys-tui-coding/src/app.rs` 划给 U5（它只在 `SessionResumed` 匹配臂与 `replay_lines` 实参处动）。
U1 的改动不需要碰 `app.rs`：`reset_for_replay` 里 `md_cache.reset()` 已存在（`app.rs:204`），`lines_for` 的调用方（`app.rs` 的测试）只按切片用，
`Rendered` 保留 `Deref<Target = [Line]>` 就不需改它们。若实现时发现必须改 `app.rs` ⇒ 停下并入 U5，不得并发。

## 单元详情

### U1 — TUI 渲染产物共享一份 `Arc<Vec<Line>>` [deep]

- **涉及文件**: `crates/ys-tui-coding/src/cache.rs`（修改）、`crates/ys-tui-coding/src/layout.rs`（修改）、
  `crates/ys-tui-coding/src/draw.rs`（修改）
- **测试场景**:
  - `EntryMemo.lines` 与 `RenderCache` 槽位 `Arc::ptr_eq`（M1）
  - `RenderCache::reset()` 后 `layout.entries` 全空（M2）
  - `lines_for` 返回的 `Arc` 与槽位 `ptr_eq`，且渲染前后缓冲地址不变（M6，变异靶：改 `Arc::from(vec)` ⇒ 红）
  - `test_windowed_render_matches_full_render` 仍绿（等价性守卫）
  - 流式节流：窗口内同键复用（`render_calls` 计数不变）、跨窗口重算
- **验证命令**:
  - `./scripts/cargo-build.sh --tests -p ys-tui-coding` — 编译通过
  - `cargo test -p ys-tui-coding --lib cache` — 全过
  - `cargo test -p ys-tui-coding --lib layout` — 全过
  - `cargo test -p ys-tui-coding --lib draw` — 全过
  - `python3 scripts/lint-fn-length.py` — 全部 ≤ 100 行
- **变异要求**（实现与 review 必做）：
  - M1：把 `EntryMemo` 的 `lines` 换回独立 `Vec`（即 `cloned()`）→ `ptr_eq` 用例红
  - M2：`reset` 只清 slots 不清 `entries` → 孤儿用例红
  - M6：把 `Arc::new(v)` 写成 `Arc::from(v)`（`Arc<[Line]>`）→ 缓冲位址变化用例红
  - 渲染产物键/节流：删掉 `RENDER_THROTTLE` 判断 → 窗口内复用用例红
- **说明**: `Rendered` 的返回形态要兼顾「调用方按切片用」与「layout 拿 `Arc`」：
  把 `Rendered { lines: Arc<Vec<Line<'static>>>, stale: bool }`，`Deref<Target = [Line<'static>]>` 读 `&self.lines[..]`；
  `lines_for` 的签名不变（只换内部返回类型）。`scratch: Vec<Line>` 也改 `Arc<Vec<Line>>`（退化路径）；
  超长条（> `MAX_CACHED_SRC`）仍不写 slot、每次重算 —— 保持今天语义。
  `layout.rs:324` 的 `lines.push(memo.lines[k].clone())` 保持（`Window` 仍 `Vec<Line>`，视口有界，设计 §1.1 已定）。
  `layout.rs:468` 的 `EntryMemo::locate` 读 `self.lines.len()` —— `Arc<Vec<Line>>` 的 `.len()` 照样可用。
  **不要改 `RENDER_THROTTLE` / 键 / `forced` 语义**（M14 不变量）。
- **MANUAL_ACK_REQUIRED**: 无

### U2 — `plan_elisions` 不复制整表 [deep]

- **涉及文件**: `crates/ys-loop/src/turn_budget.rs`（修改）、`crates/ys-loop/src/basic.rs`（修改）
- **测试场景**:
  - `plan_elisions` 输出与今天实现**逐位相同**（黄金用例：同一输入 ⇒ 同一 `Vec<usize>`）
  - 调用前后 `Arc::strong_count` 不增（无整表复制）
  - 早退：`budget == 0` / `turn_start >= len` / `tool_result_tokens <= budget` ⇒ 空计划，零分配
  - `apply_turn_tool_budget`（`basic.rs:1212`）仍能正确写回（`replace_all`），且只对受影响下标做 `elide_message`
- **验证命令**:
  - `./scripts/cargo-build.sh --tests -p ys-loop` — 编译通过
  - `cargo test -p ys-loop --lib turn_budget` — 全过
  - `cargo test -p ys-loop --lib basic` — 全过
  - `python3 scripts/lint-fn-length.py` — 全部 ≤ 100 行
- **变异要求**：
  - M4：把降级判定的累加方向或阈值改错一条 → 黄金用例（当时叫 N11 那批）红
  - M4b：让 `plan_elisions` 在早退分支返回非空 → 早退用例红
- **说明**: 今天的算法是「逐条试算，直到残量 ≤ budget」。改成：
  先算 `total = tool_result_tokens(&messages[turn_start..])`；再逐条 `idx` 从 `turn_start` 开始，
  若 `total <= budget` 或 `idx == last` ⇒ break；否则 `if let Some(elided) = elide_message(&messages[idx])`，
  `total = total - before + after`（`before`/`after` 用同一 `estimate_text_tokens`），`plan.push(idx)`。
  **不需要 `sim: Vec<Message>`**，只需要一个 `usize` 残量。
  **重要**：`elide_message` 返回的产物要用来算 `after`，但那个产物**不必保存**（今天 `sim[idx] = elided` 是为了后续 `tool_result_tokens(&sim[..])` 重新求和 —— 改成增量后不需要）。
  注意 `elide_message` 对「多条 ToolResult 在同一 `Message`」返回一个 `Message`，`after` 要把该消息所有块的 token 重新算一遍。
  验证等价性的方式：把今天的实现保留为 `plan_elisions_old`（`#[cfg(test)]`），用一批随机/边界用例对比两者输出。
- **MANUAL_ACK_REQUIRED**: 无

### U3 — `ys-tool::read_head_tail`（有界读） [deep]

- **涉及文件**: `crates/ys-tool/src/truncate.rs`（修改）、`crates/ys-tool/src/lib.rs`（修改：re-export）
- **测试场景**:
  - `read_head_tail(path, …)` 逐字段等于 `head_tail(&read_to_string(path)?, …)`：
    普通长文件、无尾换行、超长单行、CJK、空文件、单行、全放得下（快路径）
  - 内存 O(1)：用 `std::io::BufReader` 分块读，不把整个文件读进 `String`
  - 读失败（文件不存在）⇒ `Err`（调用方走「不可读」文案）
- **验证命令**:
  - `./scripts/cargo-build.sh --tests -p ys-tool` — 编译通过
  - `cargo test -p ys-tool --lib truncate` — 全过
  - `python3 scripts/lint-fn-length.py` — 全部 ≤ 100 行
- **变异要求**：
  - M3：尾读多读/少读一个字节，或行界切错 → 等价性用例红
  - M3b：`omitted_bytes` 不减去头尾长度 → 逐字段对比红
- **说明**: 实现要点（**必须有，不能自己发明规则**）：
  - 行数与 `String::lines()` 的语义对齐：`str::lines()` 在 `\r\n` 上只去掉 `\r`；行尾 `\n` 不计入「行」；
    末尾无换行时最后一个片段算一行。必须逐字节照 `head_tail` 的比较口径（`lines[i].len() + 1` 含换行）
  - `total_lines` 必须知道 ⇒ 流式数一遍 `\n`（**IO O(文件大小)，内存 O(1)**）；末尾非 `\n` 结尾时 `+1`
  - 头：从文件头读到 `head_budget + 一行`（行界切齐），按 `head_lines` 的规则取
  - 尾：`seek(len - tail_budget - 一行)` 起读，行界切齐，按 `tail()` 的规则取
  - `head_is_prefix` 分支：首行放不进头部预算 ⇒ 照 `prefix_within_budget` 给出字符边界安全前缀
  - `omitted_bytes = len - (head.len() + tail.len())`
  - **复用** `head_lines` / `tail` 的纯逻辑（它们吃 `&[&str]` / `&str`）：可以把读到的头/尾段先拼成小 `String`（≤ head_budget / tail_budget），再交给现有函数 —— 这是**唯一**被允许的「整段」读取（受预算约束）
  - `pub fn read_head_tail(path: &Path, max_lines: usize, max_bytes: usize, head_bytes: usize) -> std::io::Result<HeadTail>`
- **MANUAL_ACK_REQUIRED**: 无

### U4 — 后台输出 + 错误响应体改有界读 [deep]

- **涉及文件**: `adapters/tools-basic/src/bg_output.rs`（修改）、`adapters/tools-basic/src/bg_tools.rs`（修改）、
  `adapters/model-openai-compatible/src/lib.rs`（修改）
- **测试场景**:
  - `bg_output::assemble` 现有全部用例仍绿（`skipped_bytes` / `skipped_lines` / 文案逐字不变）
  - 新路径：超大后台输出文件（> 2 MiB）走 `read_head_tail`，结果与 `assemble(&整份读)` **逐字节相同**
  - `bg_output.rs:130` 的调用点换 `read_head_tail` 后，「不可读」文案不变
  - `model-openai-compatible` 的 400 错误路径（`fallback_without_stream_options`）：响应体 > 8 KiB 时也正确判定 `is_stream_options_unsupported`（关键字在前 8 KiB 内）
  - 错误分类路径（`classify_error_response`）改用有界读后，既有用例全绿
- **验证命令**:
  - `./scripts/cargo-build.sh --tests -p ys-tools-basic -p ys-model-openai-compat` — 编译通过
  - `cargo test -p ys-tools-basic --lib bg_output` — 全过
  - `cargo test -p ys-tools-basic --lib background` — 全过
  - `cargo test -p ys-model-openai-compat --lib` — 全过
  - `python3 scripts/lint-fn-length.py` — 全部 ≤ 100 行
- **变异要求**：
  - M3：`bg_output` 的 `read_head_tail` 调用换成 `read_to_string` 后判据不变 ⇒ 变异应「不红」（这是等价改动），
    故变异靶取「把 `MAX_LINES`/`MAX_BYTES` 传错」→ 用例红
  - M3b：`lib.rs:762` / `:933` 把 `read_bounded_body` 的 `limit` 改成 0 → 用例红
- **deps 理由**: `U3(soft)` — 可先改 `lib.rs` 那两处（独立），`bg_output.rs` 换 `read_head_tail` 需 U3 落地
- **说明**: `bg_output.rs:130` 今天是 `match std::fs::read_to_string(&c.output_path)`，
  换成 `ys_tool::read_head_tail(&c.output_path, MAX_LINES, MAX_BYTES, HEAD_BYTES)` 后要新增
  `assemble_from_head_tail(ht: HeadTail, handle, path, pending_note) -> BgOutput`（`assemble` 保留，供测试与整份文本路径）。
  `lib.rs:762` 的 `fallback_without_stream_options` 需要 `idle`：它已有 `&self`，用 `Duration::from_secs(self.timeouts.idle_secs)`；
  `:933` 的 `classify_error_response` 是**自由函数**（无 `self`）⇒ 需加一个 `idle: Duration` 参数或改成方法，
  注意其调用点（`grep -n classify_error_response`）。
- **MANUAL_ACK_REQUIRED**: 无

### U5 — `/resume` 历史共享（`SharedHistory`） [deep]

- **涉及文件**: `crates/ys-protocol/src/request.rs`（修改）、`crates/ys-wiring/src/wiring.rs`（修改）、
  `apps/ys-agent/src/capabilities.rs`（修改）、`apps/ys-agent/src/main.rs`（修改）、
  `apps/ys-agent/src/app_loop.rs`（修改）、`crates/ys-tui-coding/src/app.rs`（修改）
- **测试场景**:
  - `SessionResumed.history` 与 `wiring.shared_messages()` 同 `Arc`（`Arc::ptr_eq`）
  - `SharedHistory` 的 serde 往返与今天 `Vec<Message>` 形状**逐字节相同**（`request.rs:400` roundtrip + `:467` JSON 值断言仍绿）
  - `/resume` 端到端（`resume_cli` / `app_loop` 的 SessionResumed 用例）全绿
  - `Wiring::shared_messages()` 两次调用返回同一 `Arc`（照 `ys-session/src/lib.rs:280` 的既有用例形态）
- **验证命令**:
  - `./scripts/cargo-build.sh --tests` — 整个 workspace 编译通过（跨 crate 字段变更波及面大）
  - `cargo test -p ys-protocol --lib` — 全过
  - `cargo test -p ys-wiring --lib` — 全过
  - `cargo test -p ys-tui-coding --lib app` — 全过
  - `cargo test -p ys-agent --lib` — 全过
  - `python3 scripts/lint-fn-length.py` — 全部 ≤ 100 行
- **变异要求**：
  - M5：把构造处换回 `to_vec()` → `ptr_eq` 用例红
  - M5b：`Deserialize` 改成不还原 `Arc`（例如 `Arc::new(vec![])`）→ roundtrip 用例红
- **说明**: 
  - `SharedHistory` 定义在 `crates/ys-protocol/src/request.rs`（与 `Outbound` 同文件），
    `#[derive(Clone, Debug, PartialEq)]`，`Serialize` 用 `serializer.collect_seq(self.0.iter())`，
    `Deserialize` 用 `Vec::<Message>::deserialize(d).map(|v| Self(Arc::new(v)))`
  - 需要 `use std::sync::Arc;`；`ys-protocol` 无 tokio，`Arc` 是 std ✓
  - `Wiring::shared_messages()` 加到 `wiring.rs:182` 附近（`session_messages` 旁）
  - 5 个构造点：`capabilities.rs:632`、`main.rs:2702`、`main.rs:7374`、`main.rs:7450`、`app_loop.rs:1308`；
    2 个测试构造点（`app.rs:2095`、`app.rs:2454`，以及 `app_loop.rs:5481` 等 `Outbound::SessionResumed { .. }` 模式匹配 —— 模式匹配不受影响）
  - `app.rs:181` 的 `replay_lines(&history)` 需 `&history.0` 或 `Deref`（给 `SharedHistory` 加 `Deref<Target = [Message]>` 最省改动）
  - `request.rs:467` 的 JSON 值断言是 `serde_json::to_value(...)` ⇒ 手写 serde 必须产出数组形状
- **MANUAL_ACK_REQUIRED**: 无

## 验证清单

- [ ] 每个不变量都有对应用例，且能被破坏后变红（M1–M6）
- [ ] `bash /Users/zs/.yushan/skills/sequential-workflow/scripts/check-dag.sh docs/exec-plans/2026-12-22-memory-footprint.md` — PASS
- [ ] `./scripts/par-test.sh` 全绿
- [ ] `python3 scripts/lint-fn-length.py` 全部 ≤ 100 行
- [ ] `cargo clippy --all-targets` 无新警告
