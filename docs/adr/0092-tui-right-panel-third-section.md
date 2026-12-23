# ADR-0092：TUI 右侧栏加第三格（Loop / Goal）

**状态**：proposed（待实现：`/panel` 三格 + `GoalState::view()`）
**日期**：2026-11-10
**相关**：ADR-0075（右侧双栏 —— 本 ADR 的直属上游，本文只记与它分歧的新增点）、
ADR-0073（空闲期不引入周期工作）、ADR-0074（`/goal` 无 `update_goal` 工具）
**设计**：[`docs/arch/tui-right-panel-third/design.md`](../arch/tui-right-panel-third/design.md)

---

## 上下文

右侧栏今天（as-built）是**两个框**：`Todo`（上 50%）、`Running`（下 50%），来源是
`PanelView { todos, running }`（`crates/ys-tui-coding/src/view.rs:225`），切分在
`draw_sidebar`（`crates/ys-tui-coding/src/draw.rs:540`）的 `Percentage(50) × 2`。

需求：**改成三栏，第三栏展示 `/loop` 与 `/goal` 的情况**。三条已定边界（见 `context.md`）：
① 三格，顺序 `Todo / Running / Loop+Goal`；② 第三格数据复用 `CodingView` 上**已有**的
`loop_state`（`view.rs:188`）与 `goal`（`view.rs:190`）；③ 不改 `ys-protocol`、不加 hook、不新增
`Outbound` 变体、空闲期不加定时器。

**动手前发现的一个缺口**：`CodingView.goal` 在生产路径上**恒为 `None`** —— 唯一调用链
`push_view`（`apps/ys-agent/src/app_loop.rs:721`）在同一处对 `build_view_with_loop` 的 `goal` 实参
传的是字面量 `None`（`app_loop.rs:735`）；全仓 `GoalView` 字面量只出现在测试
（`apps/ys-agent/src/view.rs:1265`）。⇒ 第三格要显示目标，必须先把这条投影接上（这同时修掉
底部状态行 `[goal]` 段至今不显示的同一根因，`draw.rs:943-950`）。

---

## 方案对比

| 方案 | 描述 | 优点 | 代价 |
|---|---|---|---|
| **A（选中）固定 4 行第三格 + 读既有字段 + 补 `GoalState::view()`** | `Layout::vertical([P50, P50, Length(4)])`；`draw_sidebar` 形参 `&PanelView` → `&CodingView`；`app_loop.rs:735` 的 `None` → `self.goal.as_ref().map(\|g\| g.view())` | 类型零新增、`PanelView: Eq` 不受污染、既有 G1–G12 几何合同零风险 | 前两格少 2 行（侧栏区 36 时 Todo 内区 16 → 14）；倒计时陈旧 |
| B 三格均分 `Percentage(33)×3` | 同样读既有字段 | 三格等权 | 实测侧栏区 36 → `[12,12,12]`：Todo 内区 16 → 10 行（−38%），第三格空 10 行 |
| C loop/goal 并入 `PanelView`（加字段或 `sections: Vec<_>`） | `panel_view()` 产出全部三格 | 侧栏只有一条数据通道；将来加格只改数据 | `next_label` 是字符串 + `turns` 在变 ⇒ `panel_view()` 每次结果都不同 ⇒ `last_panel == next` 永假 ⇒ 每事件一条整份 `Outbound::View`（300ms 节流成唯一闸门）；`PanelView` 从 `Eq` 退化 |
| D 给 `CodingView` 加第三格专用字段 | 如 `panel.third` | 不碰 `PanelView` | 与 A 同源数据，却要给 42 处 `CodingView { .. }` 字面量补字段 |

---

## 决策

选择 **方案 A**。

理由：

1. **第三格只有两行信息**（一个循环一个目标）⇒ `Length(4)`（2 边框 + 2 内容）是它的自然形状；
   两行信息不值得与 24 条上限的 todo 表（`view.rs:218`）均分高度（否 B）。
2. **数据已经在 `CodingView` 上**（`view.rs:188/190`），复用即**零类型改动**；
   复制进 `PanelView` 会破坏「`PanelView: Eq` ⇒ 无变化零流量」这条既有推送合同（否 C/D）。
3. **刷新节奏沿用既有 6 个 `push_view` 点**：`push_panel_if_changed`
   （`app_loop.rs:2130`）**不动** —— 它读不到 `goal`（追问链 `app_loop.rs:1353` 把 `st.goal`
   `take()` 走了，链内 `st.goal == None`），塞进它的判据会让第三格在回合中被刷成空白。
4. **不动 `frame_areas`（`draw.rs:145`）**：横向 30 列 / `SIDE_MIN_WIDTH` / 只切 Chat 带三条
   全不变 ⇒ G1/G11/G12 等 6 条既有几何用例一条不改就绿（`draw.rs:4431/4448/4496/4556/4678/4711`）。

**否决 B（三等分）**：实测 `[Percentage(33), Percentage(33), Percentage(34)]` 在侧栏区 36（= 终端 40）
给 `[12,12,12]`（内区 10 / 10 / 10）⇒ Todo 只见 ~8 条，而第三格用 2 条、空 8 条。

**否决 C（并入 `PanelView`）**：`LoopView.next_label` 是 `Option<String>`（`view.rs:203`）且每次投影重算 ⇒
`panel_view()` 的结果恒变 ⇒ `app_loop.rs:2143` 的 `last_panel.as_ref() == Some(&next)` 永假，
「无变化零流量」退化为每事件一条整份视图；且 `PanelView` 目前是 `Eq`（`view.rs:225`）。

**否决 D（新增 `CodingView` 字段）**：`CodingView` 42 处字面量要逐个补字段，而所需数据已存在。

**否决「不动 `goal` 投影」**：`app_loop.rs:735` 今天传 `None` ⇒ 第三格第 2 行永空，比不做更易被当成 bug。

---

## 后果

**正面**：第三格两行信息常驻可见（`/loop` 间隔+阶段、`/goal` 回合数+原文）；
顺带修掉 `CodingView.goal` 生产上恒 `None`（底部 `[goal]` 段至今不显示的同根因）；
零新 crate / 零 `ys-protocol` 改动 / `PanelView` 零改。

**负面（接受的代价）**：
- 侧栏区 36（终端 40）下 Todo 与 Running 内区各少 2 行（**16 → 14**）；`PANEL_RUNNING_MAX = 8` 的推导
  注释口径要改（值不变）。
- `LoopView.next_label` 是推送那一刻的相对串（`app_loop.rs:224`），空闲期没有定时器重推 ⇒
  侧栏里「下次 X 分后」会陈旧到下一次 `push_view`（与底部状态行同行为）。
- 追问链内 `goal.turns` 涨了不推（`push_panel_if_changed` 拿不到 goal）⇒ 长链中第三格停在本请求收尾前的值。
- `goal.text` **无长度上限**（200 是回合数上限，`goal_state.rs:4`）：每次 `push_view` 都克隆一份用户原文。
- **`/new` / `/clear` 后旧目标仍显示**：`app_loop.rs:1153` 只清 `loop_state`、不清 `goal`（有意，
  `app_loop.rs:424`）；今天不可见（`goal` 恒 `None`），本设计把它变可见。**接受**；要改语义需单独决定。
- 要改 5 条既有侧栏用例 + 1 个测试辅助（`sidebar_buffer`，`draw.rs:4734`）的断言/形参
  （因框数 2 → 3 或上格内区 2 行被拿走），逐条改而非删：
  `sidebar_halves_share_height_exactly`（`draw.rs:4577`）、`sidebar_renders_empty_state_boxes`（`:4770`）、
  `sidebar_truncates_todos_to_visible_height_and_keeps_hint`（`:4946`）、
  `sidebar_truncates_running_to_visible_height`（`:5010`）、
  `sidebar_keeps_overflow_hint_when_height_is_tight`（`:4981`）。

---

## 关联

- [`docs/arch/tui-right-panel-third/design.md`](../arch/tui-right-panel-third/design.md)
- [`docs/arch/tui-right-panel-third/context.md`](../arch/tui-right-panel-third/context.md)
- [`docs/adr/0075-tui-right-panel.md`](0075-tui-right-panel.md)
- [`docs/adr/0073-loop-time-driven-without-criterion.md`](0073-loop-time-driven-without-criterion.md) —— 空闲期不加周期工作（本 ADR 沿用它，故接受倒计时陈旧）
