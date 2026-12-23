# 右侧栏第三格（Loop + Goal）— 架构设计

> 需求与澄清见 [`context.md`](context.md)。本轮用户已定：三格，问「你建议什么」后按 §1.5 采纳。
> 术语按 `docs/CONTEXT.md`：**轮**（round，一次模型调用）⊂ **回合**（turn，一次 `run_turn_chain`）。
> 决策记录：[`docs/adr/0092-tui-right-panel-third-section.md`](../../adr/0092-tui-right-panel-third-section.md)。

---

## 1. 做成什么样子

右侧栏从**两个框**变成**三个框**：`Todo`（上）、`Running`（中）、**`Loop / Goal`**（下、固定 4 行）。
第三格读 `CodingView` 上**已有**的 `loop_state`（`view.rs:188`）与 `goal`（`view.rs:190`）；
本次唯一新增的数据是**把 `goal` 真的填上**（今天生产路径上它恒为 `None`，见 `app_loop.rs:735`）。

**做完之后三件东西变了**：① 侧栏多一格、第三格固定 4 行；② `GoalState::view()` 这个投影 +
`app_loop.rs:735` 的 `None` 换成真值；③ `draw_sidebar` 的形参从 `&PanelView` 换成 `&CodingView`。
**类型零新增、`PanelView` 零改字段、`frame_areas` 零改。**

### 1.1 产物一：屏幕上 40 行终端里，三格的真实样子

终端宽 80、**高 40** ⇒ 侧栏区高 = **36**（整屏纵向先切出 Input 3 行 + 状态行 1 行，
`draw.rs:147-152`，侧栏只拿 Chat 带）。侧栏宽 30（内区 28 列 ≈ 14 个汉字）。
三格高度 **`16 / 16 / 4`** ⇒ Todo 内区 14 行、Running 内区 14 行、第三格内区 2 行：

```text
┌ Todo ────────────────────────┐
│☐ 读 TUI 侧栏的既有实现       │
│▶ 加第三格                    │
│☑ 核对几何实测                │
│☐ 跑 lint-fn-length           │
└──────────────────────────────┘
┌ Running ─────────────────────┐
│sa3.1 候选方案：可扩展优先    │
│sa3.2 候选方案：性能优先      │
└──────────────────────────────┘
┌ Loop / Goal ─────────────────┐
│loop 5m · 下次 14 分后        │
│goal 3/200 修好 flaky 测试    │
└──────────────────────────────┘
```

`loop` 与 `goal` 都没有时（同样大小的框，不塌）：

```text
┌ Loop / Goal ─────────────────┐
│（无 loop / 目标）            │
│                              │
└──────────────────────────────┘
```

- 框**常驻**（沿用既有决定 Q6b：空态不塌框）。
- 三格高度 = `Percentage(50) / Percentage(50) / Length(4)`；**侧栏区高 36 时是 `16 / 16 / 4`**（实测，§3.1 表）。
  第三格**固定 4 行** = 2 行边框 + 2 行内容（第 1 行放 loop、第 2 行放 goal），不随数据有无伸缩。
- 超宽走既有 `truncate_to_width`：`goal 3/200 修好 flaky …`；`loop` 行的 `正在跑` / `下次 X` 复用语
  状态行那套文案（`draw.rs:936-939`）。
- 宽度不足（`total_width < 22`）时侧栏整块不画 —— 与今天逐字节相同。

### 1.2 产物二：`GoalState::view()` 与它的唯一实参

```rust
// apps/ys-agent/src/goal_state.rs（impl GoalState 内）
pub(crate) fn view(&self) -> ys_tui_coding::GoalView {
    ys_tui_coding::GoalView {
        text: self.text.clone(),
        turns: self.turns,
        cap: GOAL_TURN_CAP,
    }
}
```

```rust
// apps/ys-agent/src/app_loop.rs:725-739（push_view 内）
let view = build_view_with_loop(
    …,
    loop_view,
    self.goal.as_ref().map(|g| g.view()),   // ← 原来是 None
    panel_view(&self.todo_store, self.subagent.as_ref()),
    …
);
```

`text` 是**用户原话**，不在这里截断（显示列截断由 UI 侧 `truncate_to_width` 做）。
`GoalState` 的 `text` 字段今天没有访问器（只有 `marker_text` / `wrap_up_text` 用它），`view()` 是第一个读者。

**成功回显**：`Outbound::View` 的 `goal` 从 `None` 变 `Some(GoalView { text, turns, cap: 200 })`，
第三格第 2 行出现。**失败/退化回显**（不设新错误路径）：

| 情形 | 第三格 |
|---|---|
| `goal` 未设（`None`） | 第 2 行空白 |
| `loop_state` 未设（`None`） | 第 1 行空白 |
| 两者皆未设 | 第 1 行 `（无 loop / 目标）`，第 2 行空白 |
| `total_width < 22` | 整栏不画（与今天相同） |

### 1.3 产物三：`draw_sidebar` 的新形参

```rust
// crates/ys-tui-coding/src/draw.rs:120（生产唯一调用点；测试里另有两处直调，见 §2 表）
if let Some(side) = a.side {
    draw_sidebar(frame, side, &app.view, palette);
}

// crates/ys-tui-coding/src/draw.rs:540
fn draw_sidebar(frame: &mut Frame, area: Rect, view: &CodingView, palette: Palette) {
    let rows = Layout::vertical([
        Constraint::Percentage(50),
        Constraint::Percentage(50),
        Constraint::Length(LOOP_GOAL_SECTION_HEIGHT),   // 4
    ])
    .split(area);
    draw_todo_section(frame, rows[0], &view.panel, palette);
    draw_running_section(frame, rows[1], &view.panel, palette);
    draw_loop_goal_section(frame, rows[2], view.loop_state.as_ref(), view.goal.as_ref(), palette);
}
```

**`draw_loop_goal_section` 收两个窄形参（两个 `Option<&…>`），不收整份 `&CodingView`** ——
与另两段对齐（`draw_todo_section` / `draw_running_section` 也只收自己那份数据，`draw.rs:559` / `:614`），
测试不必造整份 `CodingView` 就能覆盖它。

第三格**直接 `take(2)`、不接 `sidebar_visible`**：它固定 4 行 ⇒ 内区恒 2 行、最多 2 条
（一个 loop、一个 goal），**结构上没有溢出**（无 `+N` 行）。
`LOOP_GOAL_SECTION_HEIGHT: u16 = 4` 放在 `SIDE_WIDTH`（`draw.rs:43`）旁。前两个 section 的签名与体
**零改动**。`draw_loop_goal_section` 只做三件事：空态占位、拼两行、`truncate_to_width`。

### 1.4 用户看到的一次会话

1. 敲 `/panel` → 三个框出现；只有 Todo 有内容，另两格是空态占位。
2. 敲 `/goal 修好 flaky 测试` → 底部状态行照旧回显「目标已设 …」；**本次顺带**让底部状态行的
   `[goal] 0/200 修好 flaky 测试` 第一次真的出现（今天它永不出现，同因）；第三格第 2 行同时出现
   `goal 0/200 修好 flaky 测试`。
3. 用户接着说「开始」，模型干活：回合内 todo 勾项、派 subagent → 前两格经既有 300ms 节流刷新；
   第三格**不动**（本轮不给它加回合中刷新，见 §6 风险 R2）。
4. 这个请求收尾 → `finish_request` → `push_view` → 第三格的 `goal 1/200` 跟上。
5. 敲 `/loop 5m 看日志` → 第三格第 1 行出现 `loop 5m · 下次 5 分后`；到点起回合那一刻变
   `loop 5m · 正在跑`（既有的 `turning_view` 推送点，`app_loop.rs:577-578`）；回合收尾回到 `下次 …`。
6. 敲 `/goal clear` / `/loop off` → 对应行消失；都没了时回占位行。
7. **绕过第三格的兜底路径**：`/goal`（无参）与 `/loop`（无参）打的正文；底部状态行 `[loop]` / `[goal]`
   段**照旧保留**（`draw.rs:935-950`），两者不互斥。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 三格 = `Percentage(50) / Percentage(50) / Length(4)` | Todo 守住 50%（清单是最该看的）；第三格只有两行信息，固定 4 行 |
| **D2** | 第三格读 `CodingView.loop_state` / `goal`，**不**复制进 `PanelView` | `PanelView: Eq` 变更检测不被倒计时串污染；零类型改动 |
| **D3** | 第三格沿用 `push_view` 的既有刷新点，不给它加回合中推送 | 只改 `draw_sidebar` 形参，不动 `push_panel_if_changed`（它拿不到 `goal`，已在追问链被 `take`） |
| **D4** | 补 `GoalState::view()` 并在 `app_loop.rs:735` 传实参 | 不补则第三格第 2 行永空（今天生产上 `goal` 恒 `None`） |
| **D5** | 不改 `frame_areas`、不改 `ys-protocol`、不加定时器、不加字段 | 既有 G1–G12 合同零风险；倒计时陈旧是已知代价 |

---

## 2. 模块划分与落点

```mermaid
graph LR
  G["GoalState (goal_state.rs)"] -->|"view()"| P["push_view (app_loop.rs:721)"]
  L["LoopState::view() (app_loop.rs:224)"] --> P
  P --> CV["CodingView { loop_state, goal, panel }"]
  P -->|"Outbound::View"| D["draw_sidebar (draw.rs:540)"]
  T["TodoStore / SubagentHandles"] -->|"panel_view()"| P
  D --> T3["draw_loop_goal_section (新)"]
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `crates/ys-tui-coding/src/view.rs` | **类型零改动**（`PanelView` / `LoopView` / `GoalView` 原样） | 不改 | `view.rs:199` / `:208` / `:225` |
| `crates/ys-tui-coding/src/draw.rs` | `LOOP_GOAL_SECTION_HEIGHT = 4` 常量 | 新 | `draw.rs:43` 旁 |
| `crates/ys-tui-coding/src/draw.rs` | `draw_sidebar` 三格切分 + 形参 `&PanelView` → `&CodingView` | 改 | `draw.rs:540` |
| `crates/ys-tui-coding/src/draw.rs` | `draw_loop_goal_section`（两行 + 空态 + 截断；形参是两个 `Option<&…>`、不接 `sidebar_visible`） | 新 | 紧邻 `draw_running_section`（`draw.rs:614`）之后 |
| `crates/ys-tui-coding/src/draw.rs` | 生产调用点改传 `&app.view` | 改 | `draw.rs:120` |
| `crates/ys-tui-coding/src/draw.rs` | 测试的 2 处直调：`sidebar_halves_share_height_exactly` 与测试辅助 `sidebar_buffer`（后者再转递 7 条用例）；后者形参跟着改 `&CodingView` | 改 | `draw.rs:4609` / `:4734`（其调用点 `:4781/:4871/:4906/:4955/:4994/:5028/:5092`） |
| `apps/ys-agent/src/goal_state.rs` | `GoalState::view() -> GoalView` | 新 | `goal_state.rs:21`（`impl GoalState` 内） |
| `apps/ys-agent/src/app_loop.rs` | `push_view` 的 `goal` 实参 `None` → `self.goal.as_ref().map(|g| g.view())` | 改 | `app_loop.rs:735` |

**依赖方向不变**：`ys-tui-coding` 仍不认识 `ys-tools-todo` / `ys-runtime` / `ys-model`；
`loop_state` / `goal` 是 `CodingView` 已有的纯显示投影。`build_view_with_loop` 签名不变
（`goal` 形参早已存在，`view.rs:207`）。`push_panel_if_changed`（`app_loop.rs:2130`）**零改动**。

---

## 3. 几何与关键数据流

### 3.1 三格切分（实测，非推断）

表头是**侧栏区高**（= Chat 带高，终端高 − Input − 状态行），不是终端总高（- 这一点在 §1.1 里踩过）。
ratatui 0.30，`Layout::vertical([Percentage(50), Percentage(50), Length(4)])` 在 `Rect::new(0,0,30,H)`：

| 侧栏区高 H | 三格高度 | 对比：今天两栏 `[50,50]` | 说明 |
|---|---|---|---|
| 4 | `[0, 0, 4]` | `[2, 2]` | 上两格内区归 0，只剩边框（不 panic，实测渲染成功） |
| 5 | `[1, 0, 4]` | `[3, 2]` | 中间格 0 行 |
| 7 | `[2, 1, 4]` | `[4, 3]` | 上格 2 行（含边框） |
| 10 | `[3, 3, 4]` | `[5, 5]` | 三格都画得出 |
| 12 | `[4, 4, 4]` | `[6, 6]` | 恰好相等 |
| 20 | `[8, 8, 4]` | `[10, 10]` | 前两格各少 2 行 |
| 25 | `[11, 10, 4]` | `[13, 12]` | 同上 |
| **36**（= 终端 40） | **`[16, 16, 4]`** | `[18, 18]` | **Todo 内区 16 → 14 行** |
| 41（= 终端 45） | `[19, 18, 4]` | `[21, 20]` | 奇数高上格多 1 行（同今天，不需奇偶补偿） |
| 56（= 终端 60） | `[26, 26, 4]` | `[28, 28]` | — |

**和恒等于 H**；`Percentage×2` 部分与今天逐值相同。`Length(4)` 恒定 ⇒ 前两格各只减 2 行：
侧栏区 36 时 Todo 内区 16 → **14** 行（`Block::bordered` 各扣 2 行边框）。
`PANEL_RUNNING_MAX = 8`（`view.rs:221`）的**值不变、仍成立**（8 + 1 行 `+N` ≤ 14 内区），
但它上方的注释写「40 行屏每栏约 19 行」得改成「内区 14 行」（口径漂移，非行为改动）。

矮屏：`Layout` 在 `H = 4` 时给 `[0, 0, 4]`、`H = 5` 时给 `[1, 0, 4]`（中间格 0 行）。
`Block::bordered().inner()` 对 0/1 高区给 0 行内区，`sidebar_visible(total, hidden, 0)` 返回
`(0, total + hidden)`，`take(0)` 不画正文 ⇒ **不 panic、也不溢出边框**
（实测 H=3/5 渲染成功；既有 `sidebar_keeps_overflow_hint_when_height_is_tight` 已盯这个形状）。

### 3.2 数据流（编号即顺序，含退化分支）

```
1. /goal <text> → AppState.goal = Some(GoalState::new(t))      (app_loop.rs:902)
2. 请求收尾 finish_request → push_view(loop_view)              (app_loop.rs:658-661)
3.   build_view_with_loop(…, loop_view, self.goal.as_ref().map(|g| g.view()), panel_view(…), …)
4.   → Outbound::View(CodingView { loop_state, goal, panel })
5. UI.apply_outbound 整表替换 → draw::ui → draw_sidebar(frame, side, &app.view, palette)
6.   draw_loop_goal_section：loop_state/goal 各取一行；都 None ⇒ 第 1 行占位
                      ↘ goal.turns 在追问链内涨（app_loop.rs:1425 g.consume()），
                         此时不发 View —— 要等下一次 push_view（§6 R2）
                      ↘ /loop 设、到点、收尾三个时刻的 loop_state 变化各由既有 push_view 覆盖
```

**不新增出站节奏**：所有第三格的变化都落在既有 6 个 `push_view` 调用点（`app_loop.rs` 的
`:542/:561/:578/:582/:595/:661`）与既有 `push_panel_if_changed` 路径内，没有新的 `send`。

---

## 4. 有界性与可测不变量

- **M1 · 三格和恒等于总高、第三格恒 4 行**：任意侧栏区高 H ≥ 4，
  `rows[0].height + rows[1].height + rows[2].height == H` 且 `rows[2].height == 4`；
  侧栏区 36（终端 40）⇒ `16/16/4`，侧栏区 41 ⇒ `19/18/4`。
  变异靶：`Length(4)` 改 `Length(6)` ⇒ 侧栏区 36 下第三格不再是 4 ⇒ 用例红。（`Length(4)` → `Min(4)` **不是**有效靶：实测 ratatui 0.30 下两者切分逐值相同。）
- **M2 · 前两格高度只减 2**：侧栏区 36 时 Todo 内区 **14** 行（今天 16）—— 即 `Percentage(50)` 部分未被
  `Length(4)` 改动。（若改成 `Percentage(50)/25/25`，Running 内区会掉到 3，用例红）。
- **M3 · 空态不塌**：`loop_state = None && goal = None` ⇒ 第三格 4 行框仍在、第 1 行列 `（无 loop / 目标）`、
  第 2 行空白。变异靶：空态跳过 `render_widget` ⇒ 少 4 个角 ⇒ 用例红。
- **M4 · goal 生产上真的被填**：`AppState.goal = Some(…); push_view(...)` ⇒ `Outbound::View` 的
  `goal` 是 `Some(GoalView { text, turns, cap: GOAL_TURN_CAP })`。变异靶：`app_loop.rs:735` 改回 `None` ⇒ 红。
- **M5 · 行宽恒 ≤ 内区**：第三格两行（含 `字`×200 的目标原文、含长 `interval`）在 `SIDE_MIN_WIDTH = 12`
  下每行 `display_width ≤ w`、无 `\u{FFFD}`、不 panic。变异靶：用 `split_at` 或省掉 `truncate_to_width` ⇒ 红。
- **M6 · 既有几何合同逐字节不变**：`frame_areas_is_idempotent_within_a_frame`（`draw.rs:4431`）/
  `frame_areas_degrades_cleanly_on_narrow_screens`（`:4448`）/ `side_width_clamps_and_respects_minimum`（`:4556`）/
  `chat_inner_width_stays_even_when_sidebar_is_open`（`:4496`）/
  `input_geometry_is_independent_of_panel_visibility`（`:4678`）/
  `completion_overlay_stays_within_chat_area_when_panel_open`（`:4711`）一条都不改就应绿
  （因为 `frame_areas` 未动）。变异靶：把 `Length(4)` 改成进 `frame_areas` 的横向切分 ⇒ 这些用例红。

---

## 5. 成本基线

| 形态 | 每帧 | 每回合 | 依据 |
|---|---|---|---|
| **选中形态**（第三格固定 4 行、读既有字段） | +2 行文本（+2 次 `truncate_to_width`，≤ 28 列输入）；无新分配路径（既有 `Vec<Line>` 同一形状） | 0 条额外 `Outbound::View`；每份快照多 `GoalView` 一个 `String`（`text` 是**用户原文、无长度上限**：`/goal` 参数不回显，每次 `push_view` 都克隆一份原文） | 本项在既有每帧成本里的占比可忽略（量级 < 0.01 ms，估算）；既有成本锚点：跨 200 行选区提取实测 ≈5.2 ms（`selection.rs:475`） |
| 被否：把倒计时串并进 `PanelView` | 同左 | **每个事件一条 `Outbound::View`**（`next_label` 是字符串、每次投影都不同 ⇒ `last_panel == next` 永假 ⇒ 300ms 节流成唯一闸门）；每条是整份 `CodingView` clone（含 `available_models` / `skills` / `tools`，量级 1–10 KB，估算） | `view.rs:203`（`next_label: Option<String>`）、`app_loop.rs:2143`（判据） |
| 被否：`Percentage(33)×3` 三等分 | +2 行 | 0 | 实测侧栏区 36 → `[12,12,12]`（今天两格 `[18,18]`）⇒ Todo 内区 16 → 10 行 |

---

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| **R1 · 倒计时陈旧**：`LoopView.next_label` 是**推送那一刻**算出的相对串（`app_loop.rs:224`，`view.rs:198` 明确「不含时刻真值」） | 侧栏里「下次 14 分后」会停在旧值 | 空闲等下一轮 | **接受**（与底部状态行同一行为）；若日后要活，见 §10 |
| **R2 · 回合中 goal.turns 不跳** | 追问链里第三格停在 `0/200`，要等本请求收尾 | 一次 `/goal` 驱动的长追问链（`app_loop.rs:1353` 把 `st.goal` `take()` 出去，链内拿不到） | **接受**（`/goal` 正文与底部状态行都有读数）；接口见 §10 |
| **R3 · 前两格各少 2 行** | 40 行终端（侧栏区 36）下 Todo 可见条数 14 → 12、内区 16 → 14 | 开侧栏 | 接受：`Length(4)` 是两行信息的最小装法 |
| **R4 · 侧栏区高 ≤ 5 时中间格归 0** | 只剩边框，看不到内容（实测侧栏区 4 ⇒ `[0,0,4]`、5 ⇒ `[1,0,4]`） | 极矮终端 | 不是回归（今天两格同高时也有此现象）；实测渲染不 panic |
| **R5 · `PANEL_RUNNING_MAX` 注释口径** | 注释说「每栏约 19 行」已不成立 | 读代码时 | 改注释（值 8 不变、仍 ≤ 内区 − 1） |
| **R6 · `goal.text` 无长度上限** | 每次 `push_view` 都克隆一份用户原文（用户可粘贴长段） | 用户粘长文本当目标 | 接受（`/goal` 无参打全文，不能用投影截断代替）；量级随用户输入线性 |
| **R7 · `/new`、`/clear` 后旧目标仍显示** | 新会话的侧栏第三格挂着上一会话的目标 | 设过 `/goal` 后开新会话 | `/new` （`app_loop.rs:1153`）只清 `loop_state`，**不改** `goal`（有意：`app_loop.rs:424`）；今天不可见（`goal` 恒 `None`）。本设计把它变可见，**接受**；若要改语义需单独决定 |

**动手前必须先验证的一条**：`draw_loop_goal_section` 在 `inner.height == 0` 下**不得写越界**
—— 直接 `take(2)` 也要安全，要有一条用例把「不 panic + 不越界」钉住（`sidebar_loop_goal_section_survives_zero_inner_height`）。

---

## 7. 测试矩阵

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（`draw.rs`） | `sidebar_third_section_shares_height_exactly`（侧栏区高 10/12/20/25/36/41：三格和 == H、第三格恒 4、前两格差 ≤ 1；**不断言「各 ≥ 1」** —— 实测侧栏区 5 ⇒ `[1,0,4]`、4 ⇒ `[0,0,4]`，中间格会归 0） | M1 / M2 |
| 单元（`draw.rs`） | `sidebar_loop_goal_section_renders_two_lines`（`loop 5m · 下次 14 分后` 与 `goal 3/200 修好…` 各占一行） | M3 |
| 单元（`draw.rs`） | `sidebar_loop_goal_section_empty_state`（皆 `None` ⇒ 占位一行 + 第 2 行空白 + 框完整） | M3 |
| 单元（`draw.rs`） | `sidebar_loop_goal_section_truncates_cjk`（`text` 200 字 `字`、宽 `SIDE_MIN_WIDTH` 与 41） | M5 |
| 单元（`draw.rs`） | `sidebar_loop_goal_section_survives_zero_inner_height`（侧栏区 4 与 5：不 panic、无越界写） | M5 / R4 |
| 单元（`draw.rs`） | 改既有 `sidebar_halves_share_height_exactly` → 三格断言（原断言 `tops.len() == 2` 必须改，不许删） | M1 |
| 单元（`draw.rs`） | 改既有 `sidebar_renders_empty_state_boxes` → 角计数 2 → 3，补第三格标题与占位断言 | M3 |
| 单元（`draw.rs`） | 改既有 `sidebar_truncates_todos_to_visible_height_and_keeps_hint`（原按 `H/2` 算上格内区 8 行 ⇒ 现在按侧栏区 36 → `[16,16,4]` 重算）与 `sidebar_truncates_running_to_visible_height` 同上；`sidebar_keeps_overflow_hint_when_height_is_tight`（`H=6` 的 `H/2`）同上 | M2 |
| 单元（`apps/ys-agent/goal_state.rs`） | `view_projects_text_turns_cap`（`turns` 随 `consume()` 变、`cap == GOAL_TURN_CAP`） | M4 |
| 集成（`apps/ys-agent/app_loop.rs`） | `push_view_fills_goal_from_state`（`/goal` 后 `Outbound::View.goal` 是 `Some`，`turns/cap` 对得上） | M4 |

**既有合同必须不改就绿**：`frame_areas_is_idempotent_within_a_frame`、
`frame_areas_degrades_cleanly_on_narrow_screens`、`side_width_clamps_and_respects_minimum`、
`chat_inner_width_stays_even_when_sidebar_is_open`、`input_geometry_is_independent_of_panel_visibility`、
`completion_overlay_stays_within_chat_area_when_panel_open`。

**要改的测试共 5 条用例 + 1 个测试辅助**（前者因「框数 2 → 3」或「上格内区 2 行被拿走」而失效，逐条改而不是删）：
`sidebar_halves_share_height_exactly`、`sidebar_renders_empty_state_boxes`、
`sidebar_truncates_todos_to_visible_height_and_keeps_hint`、`sidebar_truncates_running_to_visible_height`、
`sidebar_keeps_overflow_hint_when_height_is_tight`；以及辅助 `sidebar_buffer`（`draw.rs:4734`，
形参跟改 `&CodingView`，其下一层的 7 条用例调用点随之改）。

---

## 8. 决策与否决理由

### D1 三格高度：`Percentage(50) / Percentage(50) / Length(4)`

第三格只有**两行信息**（一个 loop、一个 goal），钉死 4 行（2 边框 + 2 内容）；上两格仍 50/50，
与今天**逐值相同**（侧栏区 36 时 `16/16`，今天 `18/18`）。

**否决 `Percentage(33) × 3`**：若选它，侧栏区 36 时会观察到 `[12,12,12]` ⇒ Todo 内区从 16 掉到 10 行
（−38%），而第三格空着 12 行里的 10 行。Todo 是 24 条上限的长表（`view.rs:218`），压缩它换两行信息不划算。

**否决 `Percentage(50) / 25 / 25`**：若选它，侧栏区 36 → `[18,9,9]` ⇒ Running 内区从 16 掉到 7 行，
而需求场景要看的正是「谁在跑」，且第三格浪费 7 行。

**否决「第三格高度随内容变（有数据 4 行、无数据 2 行）」**：若选它，同一终端尺寸下开/关 `/panel`
或 `/goal` 前后 Todo 高度会跳（`frame_areas` 的入参得从 `total` 扩成 `(total, view)`），
既有「几何只看总尺寸与开关」这条单源性质被打破，M1/M2 也无法写成常数断言。

### D2 数据通道：第三格读 `CodingView.loop_state` / `goal`，不进 `PanelView`

`PanelView`（`view.rs:225`）保持 `Eq`、只含 todo + running；`draw_sidebar` 多收一份 `&CodingView`。

**否决「把 loop/goal 行并进 `PanelView`（加字段或换成 `sections: Vec<…>`）」**：若选它，会观察到
① `panel_view()` 每次产出的 `PanelView` 都不同（`LoopView.next_label` 是字符串类型，且 goal 的
`turns` 也在变）⇒ `app_loop.rs:2143` 的 `last_panel.as_ref() == Some(&next)` 永假 ⇒ 本该「无变化零流量」
的推送退化成每事件一条整份 `Outbound::View`（300ms 节流成唯一闸门）；
② `PanelView` 从 `Eq` 退化，`view.rs` 里「`PanelView` 参与 `PartialEq` 变更检测」那组断言要放宽。
两条都是可观察的退化。

**否决「新增第三个 `CodingView` 字段（如 `loop_goal_view`）」**：若选它，`CodingView { .. }` 的 42 处
字面量与 `Default` 都要补一个字段（编译错驱动的机械改动），而 `loop_state` / `goal` 已经在
`CodingView` 里（`view.rs:188` / `:190`），复用就是**零类型改动**。

### D3 刷新节奏：沿用既有 6 个 `push_view` 点，**不改** `push_panel_if_changed`

`push_panel_if_changed`（`app_loop.rs:2130`）只收 `todo` / `subagent`，且判据是单字段
`last_panel == next`；它**拿不到** `goal`（追问链 `app_loop.rs:1353` 把 `st.goal` `take()` 走了，
链内 `st.goal` 是 `None`）。所以它保持不动，第三格的变化只在 `push_view` 那 6 个点上路。

**否决「把 loop/goal 也塞进 `push_panel_if_changed` 的判据」**：若选它，链内拿到的 `goal` 是 `None`
⇒ 第三格会在回合中被**刷成空白**（旧值是 `Some`，新算的是 `None`），比不刷更糟；要在链内读真值就得
改 `drive_follow_ups` 的借用结构（`st.goal` 的 take/restore 是为 `&mut st` 与 `&mut goal` 借用拆分
而存在的，见 `app_loop.rs:1352` 注释），那是另一笔改动。

**已知代价见 §6 R2**（长追问链里 `turns` 停在本请求收尾前的值）。

### D4 补 `GoalState::view()`，并把 `app_loop.rs:735` 的 `None` 换成真值

**否决「只做 loop、goal 留到以后」**：在 `app_loop.rs:735` 传的 `None` 下，`CodingView.goal` 在生产上
**恒为 `None`**（全仓 `GoalView` 字面量只出现在测试：`apps/ys-agent/src/view.rs:1265`）。
若只做 loop，用户敲完 `/goal` 会在第三格看到一片空白（而且底部 `[goal]` 段同样不显示 —— 今天就是
这样，是同一个缺口），「设置了目标却什么都没有」比不做更容易被当成 bug。

### D5 不动 `frame_areas`、不加定时器、不动 `ys-protocol`

**否决「让 loop 倒计时在侧栏里走字」**：若选它，唯一办法是把时刻真值（`next_at: Instant`）塞进
`CodingView` 或加周期性重推 ⇒ 前者让 `CodingView: PartialEq` 每帧都不同（同 D2 的后果），后者违反
「空闲期不引入周期工作」（ADR-0073，`docs/design-final/coding-agent-tui.md` 的红线）。**接受 R1**。

---

## 9. 明确不做

- 不做侧栏滚动 / 点击 / 折叠 —— 右列是纯静态区（`lib.rs:24`「唯一可滚动是 Chat」）。
- 不做「侧栏开着就把底部 `[loop]` / `[goal]` 段隐身」—— `App.panel_visible` 是 UI 本地状态
  （`app.rs:63`），app 侧不知道开关，要做得把开关搬进 `CodingView`（另一笔）。
- 不做循环 prompt 原文显示 —— 第三格一行放不下（`LoopView` 也没有这个字段）。
- 不做目标达成/失败的状态显示 —— `GoalState` 只有 `text` / `turns`，达成由清单裁决（`goal.rs:31-43`）。
- 不加第四格（background tasks / usage / memory）—— 这回只做用户点名的第三格。
- 不改 `/goal`、`/loop` 的命令行文案与状态行段序（既有断言照旧绿）。

## 10. 若将来要动，接口在哪

- **要加第四格**：`draw_sidebar` 的 `Layout::vertical` 数组加一条 `Constraint`（`draw.rs:541`）+ 一个
  `draw_*_section`；数据若已在 `CodingView` 上，`draw_sidebar` 的 `&CodingView` 形参**不用再改**（这是 D2 的主要收益）。
- **要让 goal.turns 在追问链中实时跳**：把 `goal: Option<&GoalState>` 作为新的形参沿
  `drive_follow_ups → follow_up_chain → run_chain → run_turn_chain → TurnCtx` 传下去（现有借用拆分已把
  `goal` 作为 `&mut Option<GoalState>` 存在，只需多传一次只读借用）,再在 `push_panel_if_changed` 的判据里加一项。
- **要让 loop 倒计时走字**：把 `LoopState.next_at` 投影成一个 `Instant`（`CodingView` 上就已有 `Instant`
  字段的先例：`session_started`），并让 UI 每帧自己算差值 —— 但那会打破 `next_label` 现在的「不含时刻真值」
  契约（`view.rs:198`），需先改那条注释与 `view.rs` 的 `PartialEq` 用例。
- **要把第三格改成 3+ 行（4 行 → 6 行）：两处一起改** —— `LOOP_GOAL_SECTION_HEIGHT`（`draw.rs:43` 旁）
  与 `draw_loop_goal_section` 内拼的行数；两处必须同改，否则内区多出来的行是空的（不是错误，但会忘）。
- **要让 `/new` / `/clear` 清掉目标**（见 R7）：在 `app_loop.rs:1153`（与已清 `loop_state` 同处）加一行
  `self.goal = None`。**本轮不做**：那是语义改动（`app_loop.rs:424` 明确不改）。

## 11. 相关文档

- [`context.md`](context.md) — 上下文、约束与未澄清问题（本轮 Q1–Q8 的答案见 §1.5 与 §8）
- [`docs/adr/0092-tui-right-panel-third-section.md`](../../adr/0092-tui-right-panel-third-section.md) — 决策记录
- [`docs/arch/tui-right-panel/design.md`](../tui-right-panel/design.md) — 前一轮（两栏）的设计
- [`docs/design-final/coding-agent-tui.md`](../../design-final/coding-agent-tui.md) §21 — 两栏 as-built
