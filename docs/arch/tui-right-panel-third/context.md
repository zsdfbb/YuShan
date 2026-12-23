# 右侧栏扩展到 3 栏（Todo / Running / Loop+Goal）— 架构上下文

> 产出：`/arch-explore`。**需求原话**：
> 「改进 pannel 的展示, 我希望改成 3 栏, 第三栏展示 loop 和 goal 的情况」
> 「可以将 Runing 栏一分为 2」
>
> 前置需求（已落地）：[`docs/arch/tui-right-panel/`](../tui-right-panel/context.md)（右侧双栏 = Todo / Running，ADR-0075）。
> 本目录**不修改**既有那份上下文 —— 那是另一份独立记录。
>
> ⚠️ 本轮**没有**拿到用户对下列澄清问题的回答，问题原样留在「未澄清问题」并标「待用户确认」。

---

## 概述

在既有右侧栏（2 栏：Todo / Running）里再加一格，让 `/loop`、`/goal` 的运行情况在**常驻可见**的侧栏里出现，而不是只挤在底部状态行那一段会被窄终端剥掉的文字里。

---

## 现有架构

### 模块边界

```text
adapters/tools-todo   TodoStore（todo 真值）
apps/ys-agent
  ├── subagent.rs      SubagentHandles.live_labels()（谁在跑 + 主题）
  ├── goal_state.rs    GoalState { text, turns, plan_reminders }（目标真值）
  ├── app_loop.rs      LoopState（/loop 真值，run() 局部量）+ push_view / push_panel_if_changed
  └── view.rs          panel_view() / build_view_with_loop() —— CodingView 的唯一生产者
crates/ys-tui-coding
  ├── view.rs          CodingView { loop_state, goal, panel } / PanelView / LoopView / GoalView
  └── draw.rs          frame_areas（几何单源）/ draw_sidebar / draw_todo_section / draw_running_section
```

**两条既有边界不变**：

- `ys-tui-coding` 不依赖 `ys-runtime` / `ys-tools-todo` / `ys-model`；侧栏数据一律在 app 侧拍平成 owned `String`。
- 侧栏只切 Chat 带（不动 Input / Status 的纵向切分），几何唯一来源是 `draw.rs:145` 的 `frame_areas`。

### 核心抽象（当前 as-built）

| 类型 | 位置 | 现有字段 |
|---|---|---|
| `PanelView` | `crates/ys-tui-coding/src/view.rs:225` | `todos: Vec<TodoLine>` + `todos_hidden` + `running: Vec<RunningLine>` + `running_hidden` |
| `TodoLine` / `RunningLine` / `RowMark` | `view.rs:250` / `:259` / `:268` | 纯显示投影 |
| `LoopView` | `view.rs:199` | `interval: String` + `next_label: Option<String>`（`None` = 正在跑） |
| `GoalView` | `view.rs:208` | `text: String` + `turns: u32` + `cap: u32` |
| `CodingView` | `view.rs:138` | `loop_state: Option<LoopView>`(:188) + `goal: Option<GoalView>`(:190) + `panel: PanelView`(:192) |
| `PanelView` 条数上限 | `view.rs:218` / `:221` | `PANEL_TODO_MAX = 24`（todo 最多几条）/ `PANEL_RUNNING_MAX = 8` |

### 关键数据流

```text
TodoStore.apply ↗
SubagentHandles.live_labels() ↗ → panel_view()  (apps/ys-agent/src/view.rs:152)
                                   ↘ PanelView → build_view_with_loop(…, panel, …) (view.rs:197)
                                                 → Outbound::View(CodingView) → App.apply_outbound → draw_sidebar
LoopState.view(turning)  ──→ CodingView.loop_state  （只在 push_view 里现算：app_loop.rs:541/560/577/581/594/660）
GoalState.turns()        ──→ CodingView.goal        （**生产路径没填**，见下）
```

### 现状里与本需求直接相关的 5 个事实

1. **栏数与几何写死在两处**：`draw_sidebar`（`draw.rs:540`）用 `Layout::vertical([Percentage(50), Percentage(50)])` 切两格，分别调 `draw_todo_section`(:559) / `draw_running_section`(:614)。加第三栏要改的几何只有这里（`frame_areas` 只管横向的 30 列，不随栏数变）。
2. **纵向裁断已有唯一算术**：`sidebar_visible(total, hidden_data, budget)`（`draw.rs:548`），不变量 `shown + (hidden > 0) <= budget`（末行 `+N` 必留）。新栏应沿用它，不另写一套。
3. **`loop_state` / `goal` 已在 `CodingView` 里，但侧栏拿不到**：`draw_sidebar(frame, side, &app.view.panel, palette)`（`draw.rs:120`）只收到 `panel`；这两个字段目前**唯一消费者是 `status_text`**（`draw.rs:935-950`）。所以「第三栏显示 loop 和 goal」有两条通道可选：直接读 `app.view.loop_state/goal`（不动 `PanelView`），或把它们并入 `PanelView`（进入同一条变更检测/节流路径）。
4. **`goal` 的生产投影是空的（重要缺口）**：`rg 'GoalView' apps/` 只有 `view.rs:207`（函数形参）与 `view.rs:1265`（测试构造）；生产调用点 `push_view`（`app_loop.rs:725-739`）给 `goal` 实参传的是 `None`。⇒ 今天状态行的 `[goal]` 段在生产中**永不出现**，第三栏要显示目标就必须先补 `GoalState → GoalView` 的投影与调用点实参。
5. **loop 的 `next_label` 是推送那一刻的相对时长**：`LoopState::view(turning)`（`app_loop.rs:224`）用 `Instant::now()` 现算「14 分后」；`push_panel_if_changed` 只重算 todo+subagent 的 `panel`。⇒ 侧栏若显示「下次 X 后」，会僵在最后一次 `Outbound::View` 的值上，直到下一个请求/事件把它刷新。既有状态行是同一行为。

### 外部依赖

| 依赖 | 用途 | 备注 |
|---|---|---|
| ratatui 0.30 | 渲染与 `Layout` | 已实测 `Percentage(50)×2` 之和恒等于高；三等分需另测（见约束） |
| `ys_core::EffortLevel` 等 | `CodingView` 已有字段 | 本次不涉及 |

---

## 约束

- **技术**：
  - 新增的第三栏数据必须是**纯显示投影**（owned `String`），不得把 `LoopState`/`GoalState`/`TodoStore` 泄漏进 `ys-tui-coding`。
  - 所有截断走 `truncate_to_width`（按显示列、落在字符边界），**绝不** `split_at`（CJK 会 panic）。
  - 条数/字符数双向封顶须在 app 侧 `panel_view` 入口完成；显示列由 UI 侧封顶。
  - 空态：栏框常驻（既有 Q6b），空栏只空内容、不塌框。
  - 侧栏仍是**纯观察者**：不加 hook、不加 `Outbound` 变体、不动 `ys-protocol`。
- **性能**：
  - 每帧新增渲染成本必须与数据量无关（有界：`SIDE_WIDTH=30` × 栏高）。
  - 不允许在事件热路径上重拍整份 `CodingView`（既有纪律：`push_panel_if_changed` 只替换 `panel` 一个字段、`PanelView: PartialEq` 变更检测 + 300ms 节流）。
- **演进**：
  - 既有 G1–G12 合同（尤其 G1 几何同源 / G11 输入框宽度不变 / G12 补全浮层不越界）必须继续成立。
  - 两条既有断言会因为框数从 2 变 3 而变红，需要显式更新而不是删掉：`sidebar_halves_share_height_exactly`（`draw.rs:4577`，断言 `tops.len() == 2`）、`sidebar_renders_empty_state_boxes`（`draw.rs:4770`，断言 `bottoms.len() == 2`）。
  - `PanelView` 是 `PartialEq` 变更检测的判据 ⇒ 加字段后「无变化零流量」这条不变量不能因为新字段恒变（例如每秒重算的倒计时）而失效。
- **组织**：单仓、单人维护的节奏；v1 属于既有静态组合，不引入新 crate / 新 trait / 注册表。

---

## 需求范围

### 范围内

- 右侧栏从 2 格变 3 格：新增展示 `/loop` 与 `/goal` 情况的第三栏。
- 该栏的空态、纵向裁断与横向截断规则同既有两栏。
- 补齐 `goal` 侧栏展示所需的生产投影（`GoalState → GoalView`）。

### 范围外（明确不做）

- 不新增 `Outbound` 变体、不改 `ys-protocol`、不加 hook/插件。
- 不引入第三个数据源（不加 background tasks 栏、不加 usage 栏）。
- 不做侧栏内的滚动 / 交互 / 点击（右列纯静态，仍是非滚动区）。
- 不改栏宽算法与 `frame_areas` 的纵向三段切分（只切 Chat 带的既有决定不变）。
- 不改底部状态行现有的 `[loop]` / `[goal]` 段（是否去重留给设计阶段判断，默认保留）。

### 关键场景

- **场景 1**：`/loop 5m "看日志"` 后打开 `/panel` ⇒ 第三栏出现循环状态（间隔 + 正在跑 / 下次多久后）。
- **场景 2**：`/goal 修好 flaky 测试` 后 ⇒ 第三栏出现目标文字与 `已用/上限` 回合数，随回合推进变化。
- **场景 3**：两者都没设 ⇒ 三个框都在，第三栏只显示空态占位，不塌、不挤占另两栏。
- **场景 4**：窄终端（宽 22–30、高 ≈ 40）下三栏都装得下（每栏至少标题 + 1 行内容 + 溢出提示）。

### 异常/边界场景

- 终端很矮（如 H=5）：三等分后每栏内区高可能归 0；`sidebar_visible` 的 `shown + (hidden>0) <= budget` 必须仍然闭合。
- 目标文字很长（`GoalView.text` 是用户原话，可能整段）：栏内按显示列截断，不换行溢出。
- 回合进行中：`goal.turns` 上涨、`running` 列表变化 ⇒ 第三栏必须能在回合中刷新（既有 `push_panel_if_changed` 路径）。
- `LoopView.next_label` 随时间推移变得陈旧（无周期重推）。

---

## 未澄清问题

- [ ] **Q1 三栏的切分几何（待用户确认）**：`Percentage(33)×3` 均分，还是 Todo 占一半、下方两只各 1/4（`50/25/25`）？等分会让 Todo 从 21 行掉到 14 行，40 行屏下 todo 可见条数明显变少。
- [ ] **Q2 「Running 一分为 2」的所指（待用户确认）**：本上下文按「把原来占下半屏的 Running 那一格一分为二 —— 一半仍是 Running，一半是 loop+goal」理解（⇒ 总 3 格：Todo / Running / Loop+Goal）。另一种读法是「Running 那一格内部再上下切成两半，各放 loop 与 goal」（⇒ 总 4 格）。请确认是哪一个。
- [ ] **Q3 loop 与 goal 同栏时的排布（待用户确认）**：同一格内上下两段（每段各自一行标题）还是合成几行（如「loop: 5m · 下次 14 分后」/「goal: 3/200 修好 flaky 测试」）？合成行在 30 列宽里更省行。
- [ ] **Q4 loop 的倒计时陈旧（待用户确认）**：接受「只在下次 View 推送时更新」，还是要求侧栏里的倒计时持续刷新（需新增节流的定时重推，会打破既有「无定时器」纪律）？
- [ ] **Q5 goal 生产投影补齐（待用户确认）**：`CodingView.goal` 目前恒为 `None`，第三栏要显示目标必须补 `GoalState → GoalView` 投影（含在 `push_view` 与回合中推送处传参）。是否一并补上？（这也是底部状态行 `[goal]` 段至今不显示的根因。）
- [ ] **Q6 与状态行去重（待用户确认）**：侧栏已有 `[loop]`/`[goal]` 时，底部状态行的对应段是否保留？
- [ ] **Q7 第三栏的空态文案（待用户确认）**：如「（无 loop）」「（无目标）」，还是单行合并成「（无 loop / 目标）」？
- [ ] **Q8 顺序（待用户确认）**：从上到下是 Todo → Running → Loop+Goal（按本需求「第三栏」字面），还是 Todo → Loop+Goal → Running？

---

## 后续建议

- 建议用 `arch-design` 做方案设计：三栏几何（Q1）、同栏排布（Q3）、刷新通道（Q4/Q5 与 `push_panel_if_changed` 的接法）是三个真正的分岔。
- 建议用 `prototype` 先在 `draw.rs` 里验三栏几何（含 H=5/7/25/40 与 W=22/30/80 的框数、内区高与 `+N` 闭合），再定常量。
- 若采纳 Q5，先补 `GoalState → GoalView` 投影并在 `app_loop.rs:735` 的 `None` 处传实参 —— 这一步独立可测（现有 `panel_view` 系列用例可照抄）。
