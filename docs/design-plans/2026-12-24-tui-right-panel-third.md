# 右侧栏第三格（Loop + Goal）设计计划

## 背景

- 当前状态：右侧栏是**两个框**（`Todo` 上 50% / `Running` 下 50%），切分在
  `crates/ys-tui-coding/src/draw.rs:540` 的 `draw_sidebar`，数据来自 `PanelView`。
- 问题：`/loop` 与 `/goal` 的状态只出现在底部状态行（`draw.rs:935-950`），窄终端会被末尾剥掉，
  且「`/goal` 设了之后什么也看不到」——`CodingView.goal` 在生产路径上**恒为 `None`**
  （唯一调用链 `apps/ys-agent/src/app_loop.rs:735` 传的是字面量 `None`）。
- 需要：侧栏加**第三格**展示 loop 与 goal；以及把 `goal` 的投影真的填上。

## 设计

依据 `docs/arch/tui-right-panel-third/design.md`（评审后已回写）：

- **三格切分**：`Layout::vertical([Percentage(50), Percentage(50), Length(4)])`；
  侧栏区高 36（= 终端 40）时 `16 / 16 / 4`。
- **数据通道**：第三格读 `CodingView.loop_state` / `CodingView.goal`（已在 `view.rs:188` / `:190`），
  **不进 `PanelView`**（保持 `PanelView: Eq`，避免倒计时串污染变更检测）。
- **形参**：`draw_sidebar` 的 `&PanelView` 换成 `&CodingView`；`draw_loop_goal_section`
  收两个窄形参 `Option<&LoopView>` / `Option<&GoalView>`，直接 `take(2)`，不接 `sidebar_visible`。
- **投影补齐**：新增 `GoalState::view() -> GoalView`；`app_loop.rs:735` 的 `None` →
  `self.goal.as_ref().map(|g| g.view())`。
- **不改**：`frame_areas`、`ys-protocol`、`push_panel_if_changed`、`panel_view` 签名。

关键取舍与否决理由见 `docs/arch/tui-right-panel-third/design.md` §8 与 `docs/adr/0091-tui-right-panel-third-section.md`。

## 涉及文件

- 修改: `crates/ys-tui-coding/src/draw.rs`（`draw_sidebar` 三格 + 新增 `draw_loop_goal_section` + 常量
  + 受影响的 5 条既有用例与 `sidebar_buffer` 辅助）
- 修改: `apps/ys-agent/src/goal_state.rs`（新增 `GoalState::view()`）
- 修改: `apps/ys-agent/src/app_loop.rs`（`push_view` 的 `goal` 实参）

## 测试策略

### 测试合同（Phase 3 审查依据）

#### N1: 三格高度分布正确
- **验收方法**: `./scripts/par-test.sh -p ys-tui-coding sidebar_third_section_shares_height_exactly` —
  期望 1 passed；断言：任意侧栏区高 H，三格高度和 == H、第三格恒 == 4、前两格差 ≤ 1。
- **优先级**: 必测
- **验收人**: review subagent

#### N2: 第三格两行内容按 loop/goal 各自渲染
- **验收方法**: `sidebar_loop_goal_section_renders_two_lines` — 期望 1 passed；`loop 5m · 下次 14 分后`
  与 `goal 3/200 …` 各占一行。
- **优先级**: 必测
- **验收人**: review subagent

#### N3: 空态不塌框
- **验收方法**: `sidebar_loop_goal_section_empty_state` — 期望 1 passed；两者皆 `None` ⇒
  4 行框仍在、第 1 行 `（无 loop / 目标）`、第 2 行空白。
- **优先级**: 必测
- **验收人**: review subagent

#### N4: 超宽 CJK 不 panic、行宽不越界
- **验收方法**: `sidebar_loop_goal_section_truncates_cjk` — 期望 1 passed；`字`×200 的目标原文在
  `SIDE_MIN_WIDTH`（12 列）下每行显示宽 ≤ 12、无 `\u{FFFD}`。
- **优先级**: 必测
- **验收人**: review subagent

#### N5: 零内区高不 panic、不越界写
- **验收方法**: `sidebar_loop_goal_section_survives_zero_inner_height` — 期望 1 passed；
  侧栏区高 4 与 5（实测 `[0,0,4]` / `[1,0,4]`）。
- **优先级**: 必测
- **验收人**: review subagent

#### N6: `GoalState::view()` 投影
- **验收方法**: `cargo test -p ys-agent view_projects_text_turns_cap` — 期望 1 passed；
  `turns` 随 `consume()` 变、`cap == GOAL_TURN_CAP == 200`。
- **优先级**: 必测
- **验收人**: review subagent

#### N7: `push_view` 真的把 goal 填进 `CodingView`
- **验收方法**: `push_view_fills_goal_from_state`（`apps/ys-agent/src/app_loop.rs`） — 期望 1 passed；
  `Request::SetGoal` 后收到的 `Outbound::View` 里 `goal` 是 `Some`，`turns/cap` 对得上。
- **优先级**: 必测
- **验收人**: review subagent

#### 护栏 G: 既有几何合同不变
- **验收方法**: `./scripts/par-test.sh -p ys-tui-coding` — 期望全绿；重点是 6 条既有用例不改就绿：
  `frame_areas_is_idempotent_within_a_frame` / `frame_areas_degrades_cleanly_on_narrow_screens` /
  `side_width_clamps_and_respects_minimum` / `chat_inner_width_stays_even_when_sidebar_is_open` /
  `input_geometry_is_independent_of_panel_visibility` / `completion_overlay_stays_within_chat_area_when_panel_open`。
- **优先级**: 必测
- **验收人**: review subagent

#### 护栏 G2: 5 条既有侧栏用例改写后仍断言同一语义
- **验收方法**: `sidebar_halves_share_height_exactly`、`sidebar_renders_empty_state_boxes`、
  `sidebar_truncates_todos_to_visible_height_and_keeps_hint`、`sidebar_truncates_running_to_visible_height`、
  `sidebar_keeps_overflow_hint_when_height_is_tight` —— 逐条改断言（框数 2→3、按三格重算内区行数），
  不许删。
- **优先级**: 必测
- **验收人**: review subagent

#### 护栏 G3: 全仓 lint 与我加入的测试全部通过
- **验收方法**: `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py` — 期望退出 0；
  `./scripts/par-test.sh` 全绿。
- **优先级**: 必测
- **验收人**: review subagent

### 测试框架与命令

- 单元/集成：`./scripts/par-test.sh`（**唯一入口**，不得直接 `cargo test --workspace`）
- 构建检查：`./scripts/cargo-build.sh`
- lint：`python3 scripts/lint-fn-length.py`、`python3 scripts/lint-fn-name.py`

## 波及文档

- `docs/design-final/coding-agent-tui.md` §21（as-built：侧栏形态表与 `draw_sidebar` 描述要改）
- `crates/ys-tui-coding/src/view.rs:220` 的 `PANEL_RUNNING_MAX` 注释口径
- `docs/arch/tui-right-panel-third/`（已产出，不再改）

## 风险与注意事项

- **R2（接受）**：追问链里 `st.goal` 被 `take()`（`app_loop.rs:1353`），`goal.turns` 涨了不推；
  长链中第三格停在本请求收尾前的值。本轮不补。
- **R7（接受）**：`/new`、`/clear` 只清 `loop_state` 不清 `goal`（`app_loop.rs:1153`），旧目标会显示。
- **R5**：`PANEL_RUNNING_MAX` 注释口径需改（值不变）。
- 侧栏区高 ≤ 5 时中间格归 0（实测），`draw_loop_goal_section` 不得越界写。
