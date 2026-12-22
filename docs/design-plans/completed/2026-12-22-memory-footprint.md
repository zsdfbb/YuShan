# memory-footprint 设计计划

> 日期：2026-12-22 ｜ 上游：`docs/arch/memory-footprint/design.md`（v2，+ `context.md` / `review.md`）｜
> 决策：`docs/adr/0089-memory-footprint-single-copy.md`
> 本文件只记「要建什么、怎么验」；设计论证见 `design.md` §8。

## 背景

- 目标：**长会话的常驻内存**。进程基线很小（`ys-agent --help` 峰值 RSS 实测 7 MiB），要治的是
  「随会话增长而无上限的驻留」与「热路径上不必要的整表深拷贝」。
- 现状四条：① TUI 渲染产物存两份（`cache.rs:24` + `layout.rs:21`，靠 `draw.rs:1150` 每帧 `cloned()` 搬）；
  ② `turn_budget.rs:99` 为估算复制整条历史（真降级时 `basic.rs:1212` 再拷一次）；
  ③ `/resume` 整份历史多一份（`capabilities.rs:632`、`main.rs:2705` → `SessionResumed.history: Vec<Message>`）；
  ④ 「读整份交一小截」（`bg_output.rs:130` 整份读再 `head_tail` 成 50 KiB；`lib.rs:762/:933` 的 `response.text()`）。
- 不做的（已写进 design §9）：渲染产物总量上限（逐出在共享 `Arc` 下不放内存）；
  `channel.rs:81` 的 overflow 上限；transcript 水位折叠；`read.rs` 整文件读；新分配器；config 新键。

## 设计

- **D1 渲染产物一份**：`RenderCache` 槽位 `lines` 与 `EntryMemo.lines` 都改 `Arc<Vec<Line<'static>>>`，
  两处共享同一分配；删掉 `draw.rs:1150` 的 `out.extend(rendered.lines.iter().cloned())`。
  **必须是 `Arc<Vec<Line>>` 不是 `Arc<[Line]>`**（后者 `Arc::from(Vec)` 要 memcpy，实测 40 MB ≈ 2.1 ms）。
  键 `(槽下标, src.len(), width)`、`RENDER_THROTTLE = 100ms`、`forced` 语义全部不动（M14）。
  `Window` 仍 `Vec<Line>`（只克隆视口那几十行，本来就有界）。
- **D2 不加总量上限**（初版有 `MAX_CACHED_BYTES`，已撤）：逐出只把 `Arc` 引用计数 2→1（`EntryMemo` 还持着），
  内存不释放却把命中退化成每帧重算。真上限是 transcript 长度。
- **D3 `plan_elisions` 只扫 token 数**：`turn_budget.rs:99` 的 `sim: Vec<Message> = messages.to_vec()` 去掉，
  改成增量维护一个 `usize` 残量；输出下标集与今天逐位相同。
- **D4 `/resume` 历史共享**：`Outbound::SessionResumed.history` 改 `SharedHistory(Arc<Vec<Message>>)`，
  手写 serde（照 `envelope.rs:8` 的 `Source(Arc<str>)`），wire 形状不变、不动 `Cargo.toml`；
  `Wiring` 新增 `shared_messages()` 转调 `self.session.shared_messages()`。
- **D5 有界读**：`ys-tool::truncate` 新增 `read_head_tail(path, max_lines, max_bytes, head_bytes)`，
  产出与 `head_tail(&read_to_string(path)?, …)` **逐字段相同**，内存 O(1)、IO 仍 O(文件大小)；
  `bg_output.rs:130` 换它；`lib.rs:762` / `:933` 的 `response.text()` 换已有的 `read_bounded_body`（`:858`，8 KiB）。
- **D6 不动**：压缩与 `translate_request` 的瞬时峰值（不常驻、需先实测）。

## 涉及文件

- 新增: 无新文件（`read_head_tail` 加在 `crates/ys-tool/src/truncate.rs`）
- 修改（U1）: `crates/ys-tui-coding/src/{cache,layout,draw}.rs`
- 修改（U2）: `crates/ys-loop/src/{turn_budget,basic}.rs`
- 修改（U3）: `crates/ys-tool/src/{truncate,lib}.rs`
- 修改（U4）: `adapters/tools-basic/src/{bg_output,bg_tools}.rs`、`adapters/model-openai-compatible/src/lib.rs`
- 修改（U5）: `crates/ys-protocol/src/request.rs`、`crates/ys-wiring/src/wiring.rs`、
  `apps/ys-agent/src/{capabilities,main,app_loop}.rs`、`crates/ys-tui-coding/src/app.rs`
- 文档（Phase 4）: `docs/design-final/coding-agent-tui.md`（M14 段）、
  `docs/design-final/turn-budget-and-retry.md`、`docs/design-final/runtime-resume.md`、
  `docs/design-final/bash-output-cap.md`

## 测试策略

### 测试合同（Phase 3 审查依据）

#### N1: 产物只有一份（M1）
- **验收方法**: `cargo test -p ys-tui-coding --lib layout` — `EntryMemo` 的 `Arc` 与 `RenderCache` 槽位
  `Arc::ptr_eq`；`window()` 输出的行内容与整段渲染等价（既有 `test_windowed_render_matches_full_render` 仍绿）
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N2: 清缓存不留孤儿（M2）
- **验收方法**: `cargo test -p ys-tui-coding --lib layout` — `RenderCache::reset()` 后 `layout.entries` 全空
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N3: 共享不拷贝（M6）
- **验收方法**: `cargo test -p ys-tui-coding --lib cache` — `lines_for` 返回的 `Arc` 与槽位 `ptr_eq`，
  且渲染前后缓冲地址不变（变异靶：`Arc::from(vec)` ⇒ 红）
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N4: `plan_elisions` 输出与今天逐位相同（M4）
- **验收方法**: `cargo test -p ys-loop --lib turn_budget` — 旧实现留作 `#[cfg(test)]` 参考，
  对一批用例（含多 ToolResult 同消息、含 marker 幂等、空 turn、单条消息）比对输出；
  且调用前后 `Arc::strong_count` 不增
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N5: `read_head_tail` 与 `head_tail` 逐字段相同（M3）
- **验收方法**: `cargo test -p ys-tool --lib truncate` — 夹具含：普通长文件、无尾换行、超长单行、
  CJK、空文件、单行、全放得下（快路径）；逐字段比 `head`/`tail`/`omitted_lines`/`omitted_bytes`/`total_lines`/`shown_lines`
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N6: 后台输出契约不变
- **验收方法**: `cargo test -p ys-tools-basic --lib bg_output` — 既有用例全绿；
  大文件走 `read_head_tail` 的结果与 `assemble(&整份读)` 逐字节相同
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N7: `SessionResumed` 共享历史（M5）
- **验收方法**: `cargo test -p ys-agent --lib` — `SessionResumed.history` 与 `Wiring::shared_messages()` 同 `Arc`；
  `cargo test -p ys-protocol --lib` — roundtrip 与 JSON 值断言仍绿
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N8: 错误响应体有界读
- **验收方法**: `cargo test -p ys-model-openai-compat --lib` — 既有错误分类用例全绿；
  超 8 KiB 响应体的判定仍正确（关键字在前 8 KiB 内）
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N9: 变异验证
- **验收方法**: 每单元至少 1–2 条变异注入并确认对应用例变红（M1/M2/M6/M4/M3/M5）
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N10: 函数长度与格式
- **验收方法**: `python3 scripts/lint-fn-length.py`（≤ 100 代码行）、`cargo fmt`、
  `cargo clippy --all-targets` 无新警告
- **优先级**: 必测 ｜ **验收人**: orchestrator

### 全量回归

- `./scripts/par-test.sh` 全绿
