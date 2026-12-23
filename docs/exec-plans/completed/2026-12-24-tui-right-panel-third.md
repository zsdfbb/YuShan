# 右侧栏第三格（Loop + Goal）执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 单元 = 一个可独立验证的不变量 / 契约，不是「一个目录」。

## 上下文引用
参考设计计划：`docs/design-plans/completed/2026-12-24-tui-right-panel-third.md`
设计：`docs/arch/tui-right-panel-third/design.md` · 评审：`docs/arch/tui-right-panel-third/review.md`

## 接口冻结（soft 依赖的前提）
- `ys_tui_coding::GoalView { text: String, turns: u32, cap: u32 }` — 已存在（`crates/ys-tui-coding/src/view.rs:208`），本轮不改。
- `ys_tui_coding::LoopView { interval: String, next_label: Option<String> }` — 已存在（`:199`），本轮不改。
- `ys_tui_coding::CodingView { loop_state, goal, panel, .. }` — 已存在（`:188/:190/:192`），本轮不改。
- `GoalState::view(&self) -> ys_tui_coding::GoalView` — 本轮新定稿（U2 内部）。
- `draw_loop_goal_section(frame, area, loop_state: Option<&LoopView>, goal: Option<&GoalView>, palette)` — 本轮新定稿（U1 内部，非 pub）。

## 基线
- **基线 ref**: `1f754e93be17959b135584ae79f9a72c3a387775`（备份分支 `sw-backup/tui-right-panel-third`）
- **工作区快照**: `/home/zs/Develop/YuShan/.git/worktrees/1797870363_081399724/sw-snapshot-tui-right-panel-third.txt`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | 侧栏三格：`draw_sidebar` 收 `&CodingView` 并按 `50/50/Length(4)` 切三格；第三格读既有 `loop_state`/`goal` 各一行，空态不塌框、不越界 | `crates/ys-tui-coding/src/draw.rs` | — | L | deep |
| U2 | `CodingView.goal` 在生产路径不再恒为 `None`：`GoalState::view()` 投影出来并作为 `push_view` 的实参 | `apps/ys-agent/src/goal_state.rs`, `apps/ys-agent/src/app_loop.rs` | — | M | shallow |

## 单元详情

### U1 — 侧栏三格（Todo / Running / Loop+Goal）  [deep]

- **涉及文件**: `crates/ys-tui-coding/src/draw.rs`（改 `draw_sidebar` `:540`、`draw.rs:120` 调用点、
  新增常量与 `draw_loop_goal_section`、改 5 条既有用例 + `sidebar_buffer` `:4734`）
- **不变量**:
  - M1：任意侧栏区高 H ≥ 4，三格高度和 == H、第三格恒 == 4、前两格差 ≤ 1（实测 H=36 → `16/16/4`）。
  - M2：前两格各只减 2 行（H=36 时 Todo 内区 16 → 14），`frame_areas` 不动。
  - M3：`loop_state` / `goal` 皆 `None` ⇒ 第三格 4 行框仍在、第 1 行 `（无 loop / 目标）`、第 2 行空白。
  - M5：第三格两行在 `SIDE_MIN_WIDTH = 12` 下显示宽 ≤ 12、无 `\u{FFFD}`、不 panic；内区 0 高时不越界。
  - 既有 6 条几何合同（`draw.rs:4431/4448/4496/4556/4678/4711`）**一条不改就绿**。
- **测试场景**: 正常两行 / 仅 loop / 仅 goal / 皆空 / CJK 超宽 × 2 档宽 / 侧栏区高 4 与 5 / 厚度尺寸表
- **验证命令**:
  - `./scripts/par-test.sh 8 -- ys-tui-coding` — 期望全绿（含既有 6 条几何护栏）
  - `./scripts/cargo-build.sh -p ys-tui-coding` — 期望退出 0
  - `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py` — 期望退出 0
- **变异要求**（实现与 review 必做）:
  - `Length(4)` → `Min(4)`：`sidebar_third_section_shares_height_exactly` 必须红。
  - 空态跳过 `render_widget`：`sidebar_loop_goal_section_empty_state` 必须红。
  - `truncate_to_width` 换成 `split_at`（或省掉截断）：`sidebar_loop_goal_section_truncates_cjk` 必须红。
- **MANUAL_ACK_REQUIRED**: [ ] 无

### U2 — `GoalState::view()` + `push_view` 传实参  [shallow]

- **涉及文件**: `apps/ys-agent/src/goal_state.rs`（新增 `pub(crate) fn view`）,
  `apps/ys-agent/src/app_loop.rs`（`:735` 的 `None` → `self.goal.as_ref().map(|g| g.view())`，加集成用例）
- **不变量**:
  - M4：`Request::SetGoal` 后收到的 `Outbound::View` 里 `goal` 是 `Some`，`turns` 与 `cap == GOAL_TURN_CAP` 对得上。
  - `GoalState::view()` 的 `text` 是原文（不截断），`turns` 随 `consume()` 单调增。
- **测试场景**: 设目标后的下一份视图 / 无目标时 `goal == None` / `view()` 的字段投影
- **验证命令**:
  - `cargo test -p ys-agent view_projects_text_turns_cap` — 期望 1 passed
  - `cargo test -p ys-agent push_view_fills_goal_from_state` — 期望 1 passed
  - `./scripts/cargo-build.sh -p ys-agent` — 期望退出 0
- **变异要求**（实现与 review 必做）:
  - `app_loop.rs:735` 改回 `None`：`push_view_fills_goal_from_state` 必须红。
- **MANUAL_ACK_REQUIRED**: [ ] 无

## 验证清单
- [x] 每个不变量都有对应用例，且能被破坏后变红
- [x] `bash scripts/check-dag.sh docs/exec-plans/completed/2026-12-24-tui-right-panel-third.md` — PASS
- [x] `python3 scripts/lint-fn-length.py` / `lint-fn-name.py` — 退出 0
- [x] `./scripts/par-test.sh` — 全绿
