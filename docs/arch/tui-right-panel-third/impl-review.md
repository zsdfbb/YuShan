# 右侧栏第三格 — 实现评审（deep review）

**评审对象**：本次实现的两单元（U1 `crates/ys-tui-coding/src/draw.rs`、U2 `apps/ys-agent/src/{goal_state,app_loop}.rs`）
**基线**：`1f754e93be17959b135584ae79f9a72c3a387775`（备份分支 `sw-backup/tui-right-panel-third`）
**设计/TDR**：[`design.md`](design.md) · [`review.md`](review.md)（设计评审）· `docs/exec-plans/completed/2026-12-24-tui-right-panel-third.md`
**复核方式**：strata 本地模型（`strata/qwen4-35b-a3b-compact`）派独立 agent 复核 + orchestrator 补核 3 项
**日期**：2026-12-24

---

## 结论

**PASS**（无 P0；1 条 P1 是**计划文档**里的错误验证命令，不是代码；其余 P2）

| 项 | 结果 |
|---|---|
| 构建 `cargo-build.sh -p ys-tui-coding` / `-p ys-agent` | rc=0，无 warning |
| 全量 `./scripts/par-test.sh`（73 个测试二进制） | rc=0，全部通过；`ys_tui_coding` 679 passed / 0 failed / 4 ignored（4 条为既有 perf 基准） |
| 两条 lint（函数长度 / 函数名） | rc=0 |
| 变异复跑 3 条 | 全部变红，全部已还原；`git diff --stat` 回到 4 文件 / 500 insertions / 58 deletions |
| `Length(4)` → `Min(4)` 等价性 | **确认等价**（probe 扫 H=1..80 逐值无差异）—— 该变异靶不成立，见 P2-1 |

---

## 问题清单

### P0

无。

### P1

- **P1-1 `docs/design-plans` 与 `docs/exec-plans` 里的验证命令是假绿**
  （`docs/design-plans/completed/2026-12-24-tui-right-panel-third.md:40,82`、
  `docs/exec-plans/completed/2026-12-24-tui-right-panel-third.md:42`）：
  `./scripts/par-test.sh -p ys-tui-coding` 的 `-p` 落进 `par-test.sh` 的 `*)` 分支
  （`scripts/par-test.sh:72`），把第一个位置参数当并行度。实测 `xargs -P "ys-tui-coding"`
  报「数值无效」⇒ **一个测试二进制都没跑**，`$FAILED` 为空 ⇒ 脚本照样打印
  「par-test: 全部通过」并 exit 0。
  - 这是我（orchestrator）写计划时的错，不是实现缺陷。
  - 正确写法：`./scripts/par-test.sh`（全量，默认 8 路）或 `./scripts/par-test.sh 8 -- <过滤名>`。
  - 既存 `docs/exec-plans/completed/*.md` 里有 5 处同样写法（旧账），本轮不追改。

### P2

- **P2-1 变异靶 `Length(4) → Min(4)` 不成立（等价变异）**：
  `design.md:301` 与 exec-plan U1 的变异要求写了它，但 ratatui 0.30 下
  `Layout::vertical([P50, P50, Length(4)])` 与 `…[P50, P50, Min(4)]` 在 H=1..80 上逐值相同
  （probe 实测 0 处 DIFF）。等效靶已由实现方与复核方各自验证：`Length(4)` → `Length(6)`
  会让 `sidebar_third_section_shares_height_exactly` 红（`[2,2,6]` vs 期望 `[?,?,4]`）。
  ⇒ 应把 `design.md:301` 与 exec-plan U1 的变异靶文字改成 `Length(6)`（或在 `Length(4)` 的取值上做变异）。
- **P2-2 `sidebar_third_section_shares_height_exactly` 的尺寸表少了 `7`**
  （实现 `draw.rs:4733` 用 `[10,12,20,25,36,41]`，`design.md:285` 写 `7/10/12/20/25/36/41`）：
  少 H=7 不会漏掉任何断言的语义（H=10 与 H=12 已覆盖奇/偶、`7` 与 `41` 同理），
  属于「照设计抄尺寸表时少抄一格」。修法二选一：把 `7` 补回尺寸表，或把 `design.md:285` 改成实际尺寸表。
- **P2-3 `sidebar_loop_goal_section_survives_zero_inner_height` 的断言弱**
  （`draw.rs:4936-4953`）：`assert_eq!(buf.area().width, W)` / `height` 是恒真断言
  （`TestBackend::new(W, h)` 的缓冲区尺寸恒等于给定尺寸），真正有效的是「不 panic」与
  前半段的 `sidebar_rows(...) == [0|1, 0, 4]`。可接受（该用例的主要主张是「不 panic、不越界」），
  但两条 buf 尺寸断言是噪声，可删。
- **P2-4 `view.rs:221` 的 `PANEL_RUNNING_MAX` 注释口径未改**：
  仍写「40 行屏每栏约 19 行」，实际三格下 40 行终端（侧栏区 36）内区 14 行（见 `design.md` R5）。
  值 8 不变、仍成立（8+1 ≤ 14）。属 Phase 4 待办。
- **P2-5 `docs/design-final/coding-agent-tui.md` §21 的 as-built 未更新**（Phase 4 待办）。

---

## 判据 ↔ 断言映射

| 判据 | 用例 | 存在 | 断言有效 |
|---|---|---|---|
| M1 三格和 == H、第三格恒 4 | `sidebar_third_section_shares_height_exactly`（`draw.rs:4733`）+ 改写后的 `sidebar_halves_share_height_exactly`（`:4636`） | ✓ | ✓（回读缓冲区顶/底边框算实高、与 `Layout` 口径互校、H=36 断言 `[16,16,4]`） |
| M2 前两格各只减 2 | 同上（`heights[0]+heights[1] == H-4`） | ✓ | ✓ |
| M3 空态不塌 | `sidebar_loop_goal_section_empty_state`（`:4832`）+ `sidebar_renders_empty_state_boxes`（`:5097`） | ✓ | ✓（三个框的 4 个角各 3 次、三标题、占位行、第 2 行空白、内区余行空白） |
| M4 goal 生产上被填 | `push_view_fills_goal_from_state`（`apps/ys-agent/src/app_loop.rs`）、`view_projects_text_turns_cap`（`goal_state.rs`） | ✓ | ✓（变异 `:735` 改回 `None` 即红） |
| M5 行宽 ≤ 内区 / 不 panic | `sidebar_loop_goal_section_truncates_cjk`（`:4880`）+ `sidebar_loop_goal_section_survives_zero_inner_height`（`:4936`） | ✓ | ✓（两档宽 `SIDE_MIN_WIDTH` / 41，逐行 `display_width <= w`、无 `\u{FFFD}`、带 `…`）；M5 后半见 P2-3 |
| M6 既有几何合同不变 | `frame_areas_is_idempotent_within_a_frame` / `frame_areas_degrades_cleanly_on_narrow_screens` / `side_width_clamps_and_respects_minimum` / `chat_inner_width_stays_even_when_sidebar_is_open` / `input_geometry_is_independent_of_panel_visibility` / `completion_overlay_stays_within_chat_area_when_panel_open` | ✓ | ✓（这 6 条**未修改**且在 diff 之外；实现未触碰 `frame_areas`） |

**5 条被改写的既有用例**（逐条读过断言，语义仍在）：
`sidebar_halves_share_height_exactly`（二格 → 三格，仍从缓冲区回读边框行）、
`sidebar_renders_empty_state_boxes`（角计数 2 → 3，并补第三格标题/占位/第 2 行空白）、
`sidebar_truncates_todos_to_visible_height_and_keeps_hint`（`H` 20 → 36、`BUDGET` 8 → 14、
`+17` → `+11`，几何前提改用 `sidebar_rows(...)[0]` 而非 `H/2`）、
`sidebar_truncates_running_to_visible_height`（同上，下栏取 `sidebar_rows(...)[1]`）、
`sidebar_keeps_overflow_hint_when_height_is_tight`（`TINY_H` 6 → 10，实测该尺寸三格 `3/3/4` ⇒ 上格内区 1 行）。

**未改 5 条既有用例的遗漏**：无 —— 5 条改写全部保留了原断言语义（不是删弱）。

---

## 变异复跑

| # | 注入 | 期望红 | 实际 | 还原 |
|---|---|---|---|---|
| 1 | `Constraint::Length(LOOP_GOAL_SECTION_HEIGHT)` → `Length(6)` | `sidebar_third_section_shares_height_exactly` | 红（`draw.rs:4761`，`left=6 / right=4`） | ✓ |
| 2 | goal 行去掉 `truncate_to_width`（直接拼原文） | `sidebar_loop_goal_section_truncates_cjk` | 红（`draw.rs:4922`，`w=12` goal 行 `"│goal 0/200│"` 无省略号） | ✓ |
| 3 | `app_loop.rs:735` 改回 `None` | `push_view_fills_goal_from_state` | 红（`app_loop.rs:7913`，「生产路径上的 CodingView.goal 必须被填上」） | ✓ |
| （等价性判定） | `Length(4)` → `Min(4)` | — | **不红**：probe 扫 H=1..80 逐值无差异 ⇒ 等价变异（见 P2-1） | probe 已删 |

还原后 `git diff --stat` 回到 4 文件 / 500 insertions / 58 deletions。

---

## 实现方声称核对

| 声称 | 核对 |
|---|---|
| `draw.rs` 导入 / 常量 / 调用点 / `draw_sidebar` / `draw_loop_goal_section` / `sidebar_buffer` 形参 / 两个测试辅助 | 一致（`draw.rs:20,46,120,543,672,5043,5059,5070`） |
| 5 条新用例 + 5 条改写 + 6 条护栏未动 | 一致 |
| `view.rs` / `frame_areas` / `draw_todo_section` / `draw_running_section` / `sidebar_visible` / `push_view` 签名 / `build_view_with_loop` 签名**未改** | 一致（diff 里无这些符号） |
| 无 `#[ignore]` 新增 / 无考点被删 / 无 `#[allow(clippy::too_many_lines)]` | 一致 |
| 注释 ≤ 1 行（无连续多行 `//`/`///`） | 一致 |
| `goal_state.rs` 用 `GOAL_TURN_CAP` 而非字面量 200 | 一致 |
| `app_loop.rs` 只改那一行 + 测试；`build_view_with_loop` 第 9/10/11 个形参（loop_state/goal/panel）未串位 | 一致 |

---

## Phase 4 / 5 待办（本报告不代做）

1. 更新 `docs/design-final/coding-agent-tui.md` §21（形态表 + §21.4 三格切分 + 新增 §21.12 第三格）。
2. 改 `crates/ys-tui-coding/src/view.rs:221` 的 `PANEL_RUNNING_MAX` 注释口径（值不变）。
3. 修 `design.md:285` 的尺寸表（补 `7` 或写实）、`design.md:301` 的变异靶（`Length(6)`）、
   以及两份 plan 里 `par-test.sh -p` 的假绿命令（P1-1 / P2-1 / P2-2）。
4. 归档 exec-plan 到 `docs/exec-plans/completed/`。
