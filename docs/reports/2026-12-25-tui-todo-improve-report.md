# TUI 两项 TODO 改进 — 修改报告

> 编排方案：quick（设计不需要独立存档）· 基线 ref：`bdf93d1376a93c9c0b01666a329e057b93565f95`
> 项目：`crates/ys-tui-coding`

## 验收合同（Phase 1 测试合同原样誊抄）

### U1 — 状态行状态标记移到末尾

#### N1: 回合中状态行末尾是 `⏳ Working<N 点>`，空闲是 `⏸ Ready`
- **验收方法**: `cargo test -p ys-tui-coding status_marker` — 期望全绿（含 `status_marker_sits_at_the_end_on_screen`）
- **优先级**: 必测
- **验收人**: review subagent

#### N2: 标记段在任何宽度下都不被剥（极窄只剩它）
- **验收方法**: `cargo test -p ys-tui-coding status_marker` — 期望 3 passed（`status_marker_never_stripped_at_any_width` 逐宽 `0..=200`；`status_marker_on_screen_survives_every_width` 走上屏路径；`status_marker_sits_at_the_end_on_screen`）
- **优先级**: 必测
- **验收人**: review subagent

#### N3（护栏）: 剥除顺序除标记段外不变（钟点→时长→轮数→tokens→model→agent→提示）
- **验收方法**: `cargo test -p ys-tui-coding test_status_narrowing_drops_from_tail` — 期望全绿
- **优先级**: 必测
- **验收人**: review subagent

#### N4（护栏）: 上色路径与纯文本路径同序、上色槽位不变
- **验收方法**: `cargo test -p ys-tui-coding test_draw_status_colors_segments_by_tone` / `test_draw_status_cache_warn_and_idle_muted` — 期望全绿
- **优先级**: 必测
- **验收人**: review subagent

#### N5（护栏）: 被剥段时仍在标记段之前补 `…`
- **验收方法**: `cargo test -p ys-tui-coding status_line_marks_truncation_with_ellipsis` — 期望全绿
- **优先级**: 必测
- **验收人**: review subagent

### U2 — 折行口径不再超宽，删掉兜底

#### N6: 折行层每行显示宽恒 ≤ width
- **验收方法**: `cargo test -p ys-tui-coding wrap::tests` — 期望 4 passed（含 `every_row_fits_the_width` / `no_row_exceeds_width_by_one`）
- **优先级**: 必测
- **验收人**: review subagent

#### N7: 删掉 `blank_wide_at_sidebar_edge` 后侧栏宽字形不变量仍成立
- **验收方法**: `cargo test -p ys-tui-coding chat_last_column_never_holds_a_wide_glyph` — 期望 `1 passed`
- **优先级**: 必测
- **验收人**: review subagent

#### N8（护栏）: 滚动等价性 / 视窗渲染 ≡ 整段渲染 / 选区栅格逐格一致不回归
- **验收方法**: `cargo test -p ys-tui-coding` — 期望 `729 passed; 0 failed; 4 ignored`
- **优先级**: 必测
- **验收人**: review subagent

#### N9（护栏）: 全仓 lint
- **验收方法**: `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py` — 期望两项都全过
- **优先级**: 必测
- **验收人**: review subagent

## 改动

| 文件 | 性质 | 说明 |
|---|---|---|
| `crates/ys-tui-coding/src/wrap.rs` | 新建 | 折行层：`wrap_lines` / `window_rows` / `line_row` / `row_count`，硬不变量「每行显示宽 ≤ width」 |
| `crates/ys-tui-coding/src/draw.rs` | 修改 | U1：`status_marker` 拆出、`status_fit(body, marker_w, width) -> (k, 省略号)`；U2：`draw_transcript` 改用 `wrap::window_rows`，删 `blank_wide_at_sidebar_edge`，测试参考路径换同口径 |
| `crates/ys-tui-coding/src/layout.rs` | 修改 | `line_row_starts` 改用 `wrap::row_count` |
| `crates/ys-tui-coding/src/selection.rs` | 修改 | `blit_row` / `load_window` 改用 `wrap::line_row` / `window_rows` |
| `crates/ys-tui-coding/src/md.rs` | 修改 | 测试辅助 `wrapped_row_widths` 改用 `wrap::wrap_lines` |
| `crates/ys-tui-coding/src/lib.rs` | 修改 | 注册 `mod wrap` |
| `docs/design-final/coding-agent-tui.md` | 修改 | §5 状态行段序 / §14.1 管线 / §14.9 槽位表 / §14.10 断点代价 / §18.2 视窗化 / §21.14 重写 |
| `docs/architecture.md` | 修改 | §状态行段序（标记在末尾） |
| `docs/TODO.md` | 修改 | 删除两条已完成条目 |

## 变异验证（实现者自报，review 需复跑）

| # | 变异 | 期望结果 | 实测 |
|---|---|---|---|
| M1 | 把 marker 放回主体最前 | 相关用例红 | 5 条红 ✓（review 复跑时又加了上屏用例，现为 2 条上屏用例 + 3 条纯文本用例） |
| M2 | `status_fit` 不为 marker 留位（`width - marker_w`） | 省略号用例红 | 1 条红（实现者）；review 复跑得 9 条红 ✓ |
| M3 | `wrap_line` 的 limit 改 `width + 1` | 行宽不变量红 | 4 条红 ✓（review 复跑完全吻合） |
| M4 | 超长单词不硬折 | 行宽不变量红 | 6 条红 ✓ |

## 执行效率度量

- 单元数 N = 2 ；单元平均文件数 = 6 ；单元平均墙钟 ≈ 40 min
- subagent 调用总数 = 1 review（deep）；impl 由 orchestrator 直接做（N=1 串行链，不满足并行条件）
- 判据: N > 6 → 否；未触发「拆分过细」

## 独立 review（deep，subagent sa3.1）

**判定：通过**（附带 P1/P2 跟进，不阻断）。实跑确认（review 自己再跑一遍）：`cargo test -p ys-tui-coding`
729 passed / 0 failed / 4 ignored；clippy 只剩 `events.rs:678` 的既有 `collapsible_if`；
`lint-fn-length.py` / `lint-fn-name.py` 均 exit 0；`git diff bdf93d1 --stat` 确认无其它 crate 改动。

### review 发现的问题与处置

| 级别 | 问题 | 处置 |
|---|---|---|
| P1-1 | `n4_line_count_equals_per_line_accumulation` 变成恒真断言（`total_rows` 自比两次） | **已修**：现比三条不同入口 —— 逐行 `row_count` 之和 vs `window_rows(.., 0, usize::MAX).len()` vs 逐 `off` 取 `line_row` 直到取不到 |
| P1-2 | `status_marker_never_stripped_at_any_width` 只盖 `status_text`，**上屏路径（`draw_status`）无宽范围断言**；若 marker 追加位置被改坏，729 个用例无一红 | **已修**：新增 `status_marker_on_screen_survives_every_width`（从「恰好放得下 marker」起 6 个宽度，走上屏 buffer 逐字比对上屏串与 `status_text`）；变异①（marker 提前）现在被 2 条上屏用例抓到 |
| P2-3 | `status_marker_sits_at_the_end_on_screen` 剔除全部空白后比对，无法区分 `⏳ Working.` 与 `⏳Working.` | **已修**：改用 `buffer_rows`（只跳宽字形续格）做 `trim_end().ends_with("⏳ Working.")`，且与 `status_text` 逐字相等断言 |
| P2-4 | `empty_line_yields_one_row_and_text_is_preserved` 用 `replace(' ',"")` 比对 ⇒ 行尾空白规则无断言 | **已修**：新增 `trailing_whitespace_is_dropped_at_the_break`（首行不留尾空白 + 行首无空白），并在 `per_line_wrap_equals_whole_wrap` 补第三条入口（`window_rows`）比对 |
| P2-5 | 行尾 ZWSP 被当空白丢掉（与 ratatui 同口径）；文档未提 | **不改代码**（与 ratatui 一致，渲染无影响）；设计文档 §14.10 已记折行层口径 |
| P2-6/7 | `wrap_line` 自身不做 `max(1)`（入口做了）；旧 `WordWrapper` 与新型层在行尾空格上的折行位置可差 1 行 | **记录不改**：入口归一已覆盖；后者已由全量用例（含视窗≡整段逐行对比）验证无回归 |
| P2-8 | docs 改动超「两个单元」字面范围 | **确认正当**：`docs/TODO.md` 删条目、`design-final` as-built 回写都是 AGENTS.md 要求 |
| P3 | 空白也受 `w <= limit` 过滤（正确但注释未点明）；两处 rustfmt 换行 | 不改 |

### review 未验项（诚实清单）

变异①未复跑（只复跑 ②③，均与实现者声称吻合）；未跑 `./scripts/par-test.sh`（orchestrator 已另跑，见下）；
未在真终端目视确认；未验 ZWJ 组合字形在折行层里的宽度求和；未新增「选区字形栅格 vs 上屏渲染」跨层逐格对照。

## Phase 5 状态

- 全量测试（`./scripts/par-test.sh`）：**73 个测试二进制全部通过**；两项函数 lint 通过。
- 逐条验收合同：N1–N9 均通过（N2 改为 3 条用例后重跑 `status_marker` 全绿）。
- 计划外改动：无（`git status --porcelain` 与 SNAPSHOT 对比，只有本次 8 个源文件 + 2 个新文件）。
