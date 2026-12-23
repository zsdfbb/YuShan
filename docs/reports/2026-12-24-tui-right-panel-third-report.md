# 右侧栏第三格（Loop / Goal）— 修改报告

> 日期：2026-12-24 ｜ 基线：`1f754e9`（备份分支 `sw-backup/tui-right-panel-third`）
> 编排方案：full（N=2 单元，2 个 impl 并行 + 1 次独立 deep review）
> as-built：`docs/design-final/coding-agent-tui.md` §21（21.1 / 21.4 / 新增 21.12）
> 设计：`docs/arch/tui-right-panel-third/{context,design,review,impl-review}.md` ·
> ADR：`docs/adr/0092-tui-right-panel-third-section.md`

## 验收合同（Phase 1 定稿）

| # | 项 | 验收 | 优先级 |
|---|---|---|---|
| N1 | 三格高度分布 | `sidebar_third_section_shares_height_exactly`：和 == H、第三格恒 4、前两格差 ≤ 1；H=36 ⇒ `16/16/4` | 必测 |
| N2 | 第三格两行归属 | `sidebar_loop_goal_section_renders_two_lines` | 必测 |
| N3 | 空态不塌框 | `sidebar_loop_goal_section_empty_state` | 必测 |
| N4 | CJK 截断不 panic | `sidebar_loop_goal_section_truncates_cjk` | 必测 |
| N5 | 零内区高不越界 | `sidebar_loop_goal_section_survives_zero_inner_height` | 必测 |
| N6 | `GoalState::view()` 投影 | `view_projects_text_turns_cap` | 必测 |
| N7 | `push_view` 填 goal | `push_view_fills_goal_from_state` | 必测 |
| G | 6 条既有几何合同不改即绿 | `frame_areas_*` / `side_width_*` / `chat_inner_width_*` / `input_geometry_*` / `completion_*` | 必测 |
| G2 | 5 条既有侧栏用例改写后仍断言同语义 | `sidebar_halves_*` / `sidebar_renders_empty_state_*` / `sidebar_truncates_todos_*` / `sidebar_truncates_running_*` / `sidebar_keeps_overflow_hint_*` | 必测 |
| G3 | lint + 全量测试 | `lint-fn-length.py`、`lint-fn-name.py`、`./scripts/par-test.sh` | 必测 |

## 变更摘要

| 操作 | 文件 | 说明 |
|---|---|---|
| M | `crates/ys-tui-coding/src/draw.rs` | `draw_sidebar` 切三格（`50/50/Length(4)`）、新增 `LOOP_GOAL_SECTION_HEIGHT`、新增 `draw_loop_goal_section`、导入 `CodingView/GoalView/LoopView`、`sidebar_buffer` 形参改 `&CodingView` + 两个测试辅助、5 条新用例、5 条既有用例改写 |
| M | `crates/ys-tui-coding/src/view.rs` | 仅 `PANEL_RUNNING_MAX` 注释口径（三格下 40 行终端内区 14 行），值不变 |
| M | `apps/ys-agent/src/goal_state.rs` | 新增 `GoalState::view() -> GoalView`（text 原文 / turns / cap=GOAL_TURN_CAP）+ 单测 |
| M | `apps/ys-agent/src/app_loop.rs` | `push_view` 的 `goal` 实参 `None` → `self.goal.as_ref().map(\|g\| g.view())`（仅一行）+ 集成用例 |
| M | `docs/design-final/coding-agent-tui.md` | §21 标题、21.1 形态表、21.4 三格切分、新增 §21.12 |
| M | `docs/arch/tui-right-panel-third/design.md` | 评审后修正（几何口径、恒等/尺寸表、变异靶） |

## 验证结果

| 命令 | 结果 |
|---|---|
| `./scripts/cargo-build.sh -p ys-tui-coding` / `-p ys-agent` | rc=0 |
| `./scripts/par-test.sh`（全量，73 个测试二进制，并行度 8） | **全部通过**；`ys_tui_coding` 679 passed / 0 failed / 4 ignored（既有 perf 基准） |
| `python3 scripts/lint-fn-length.py` | 退出 0 |
| `python3 scripts/lint-fn-name.py` | 退出 0 |
| `bash scripts/doc-consistency.sh` | OK |

**变异验证（3 条，均真做并还原）**：

| 注入 | 变红的用例 |
|---|---|
| `Length(4)` → `Length(6)` | `sidebar_third_section_shares_height_exactly`（`[2,2,6]`） |
| goal 行去掉 `truncate_to_width` | `sidebar_loop_goal_section_truncates_cjk`（w=12 无 `…`） |
| `app_loop.rs:735` 改回 `None` | `push_view_fills_goal_from_state` |

注：设计原定的变异靶 `Length(4) → Min(4)` **不成立**（实测 ratatui 0.30 下两者在 H=1..80
逐值相同 ⇒ 等价变异）；已改靶为 `Length(6)`（design.md 与 exec-plan 已同步）。

## 未完成 / 已知取舍（不在本轮范围）

- 追问链内 `goal.turns` 涨了不推（`push_panel_if_changed` 拿不到 `goal`，被 `take()`）⇒ 长链中第三格停在本请求收尾前的值。接口见 design §10。
- `LoopView.next_label` 是推送那一刻的相对串 ⇒ 侧栏倒计时不自己走字（与底部状态行同行为；ADR-0073 限制不加定时器）。
- `/new`、`/clear` 不清 `goal`（有意）⇒ 新会话第三格会显示旧目标；要改需单独决定。
- 旧 `docs/exec-plans/completed/*.md` 里另有 5 处 `./scripts/par-test.sh -p` 的假绿写法（旧账，本轮未追改）。

## 归档

- `docs/design-plans/completed/2026-12-24-tui-right-panel-third.md`
- `docs/exec-plans/completed/2026-12-24-tui-right-panel-third.md`
- 基线备份分支 `sw-backup/tui-right-panel-third`（可用 `git reset --soft <base>` 回退）
