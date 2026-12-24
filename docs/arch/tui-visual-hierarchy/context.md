# TUI 视觉层次（第一批改进） — 架构上下文

## 概述

`ys-tui-coding` 的渲染层已能正确表达所有状态，但**所有段同色同重**：状态行整条 `muted`、工具行的
工具名与摘要同为 `muted`、Input 与侧栏边框同权重、错误行只有 3 个字符是红色。本需求只做「一分钱
的观感」——让既有信息靠颜色与字形分出层次，**不动布局几何、不改色板槽位、不新增状态**。

## 现有架构

### 模块边界

| 符号 | 位置 | 职责 |
|---|---|---|
| `draw::ui` / `ui_with(frame, app, palette)` | `draw.rs:79` / `:87` | 整屏入口；`palette` 由 `chrome(app)`（`draw.rs:74`）给出 |
| `draw::frame_areas` | `draw.rs:148` | 三 pane + 侧栏的**几何唯一来源** |
| `draw::status_text(app, width)` | `draw.rs:983` | 状态行文案：构造段 → **从尾部剥** → `String` |
| `draw::draw_status` | `draw.rs:532` | 把状态行渲染成一条 `Paragraph`（**整段 `fg(muted)`**） |
| `draw::draw_input` | `draw.rs:423` | 输入框：`Block::bordered().title(" Input ")`，**无 `border_style`**（继承终端默认前景） |
| `draw::draw_running_section` | `draw.rs:622` | 侧栏 Running 格；边框恒 `muted` |
| `draw::push_tool_lines` | `draw.rs:1327` | 工具行：`⏺ ` + `name summary`（**整段 `muted`**）+ 末尾 `✓/✗` |
| `draw::push_error_lines` | `draw.rs:1394` | 错误行：`Error: `（`fail`）+ 正文（`fg`） |
| `theme::Palette` | `theme.rs:108` | 12 槽位色板（`bg fg accent code muted user ok warn fail info land sea`），**编译期常量** |

### 关键数据流

```
App（is_turning / transcript / view）
  → draw::ui_with(palette = chrome(app))
      → status_text(app, area.width)      // 纯文本，50 处测试读它
      → push_non_assistant(palette)       // 每条 transcript → Line<'static>
      → Block::bordered() …               // 边框样式就地决定
```

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| `ratatui` | `Span` / `Line` / `Block` / `Style` / `TestBackend` | 0.30（`default-features = false`） | 无 `Scrollbar` 使用；本批不引入 |

## 约束

- **技术**
  - 渲染层只准从 `Palette` 的 12 个槽位取色（`theme.rs:1`），**不得出现具名色**，也不得新增槽位（5 套色板 + 紫色守卫测试会连带改）。
  - `draw.rs:4408` 的全局不变量：**无选区时全屏不得有 `REVERSED` 格** ⇒ 高亮不得用反显。
  - `Palette` 是 `Copy`、按值传参；`chrome(app)` 是唯一取色入口。
- **性能**：状态行每帧重建（1 Hz 刷钟 + 事件驱动）；`Vec<Span>` 与字符串拼接同阶，无新增分配级别。
- **演进**：`status_text(app, width) -> String` 被 50 处测试当纯文本读（`.contains("deepseek-chat")`、精确 `assert_eq!`）⇒ 其**返回文本不得变**。
- **组织**：`scripts/lint-fn-length.py`（`fn` ≤ 100 代码行）与 `lint-fn-name.py`（非测试 `fn` 名 ≤ 32 字符）是硬门禁。
- **测试**：`docs/design-final/coding-agent-tui.md` §5 状态行段序、§14.9 槽位-元素映射表必须与本批改动同步（「静态状态断言必须带指针」）。

## 需求范围

### 范围内（6 条，均为单函数级改动）

1. **状态行分段上色** —— 抽出 `status_segments` + `StatusTone`，`status_text` 保持纯文本（行为不变），`draw_status` 改成逐段 `Span`。
2. **Input 边框按回合态区分** —— `is_turning` ⇒ 边框 `accent`；空闲 ⇒ 维持现状（终端默认前景 = 焦点态）。
3. **Running 格边框** —— 有子任务在跑 ⇒ `accent`，空 ⇒ `muted`（第二、三格不动）。
4. **工具行分层** —— 工具名 `code`、摘要 `muted`、`✓/✗` 仍 `ok/fail`、前缀 `⏺ ` 仍 `muted`。
5. **状态行段序** —— `agent` / `model` 前移到 `[loop]` / `[goal]` 之前（窄屏保住「在跑哪个模型」）。
6. **错误行加左侧竖线** —— `▌ Error: ` 前缀，正文仍是 `fg`。

### 范围外（明确不做）

- 右侧滚动条 / `3/120` 行号（要动 `chat_inner` 几何与 `n6` 断言）。
- 侧栏宽度可控、`/panel` 宽度、拖拽（分隔线目前不存在）。
- `[theme]` 自定义配色（改「编译期常量色板」性质，跨 `ys-config`）。
- 模态浮层重绘（`REVERSED` 被 :4408 不变量禁止；底色块需要新槽位）。
- 开场页动画（`intro_lines` 每帧重建，动画要引入空闲重绘计时器）。
- 两行状态栏（要改 `frame_areas` 的三段约束与全部几何守恒断言）。
- 状态行 token / 缓存的「按比例」阈值（**缺基准**，见未澄清问题）。

### 关键场景

- **场景 1（宽终端，回合中）**：状态行 `⏳ Working…` 为 `accent`、`agent general` 为 `user`、model 为 `fg`、`↑↓` 读数为 `fg`、`缓存 90%` 为 `ok`、`[goal]` 为 `info`；Input 边框 `accent`。
- **场景 2（宽终端，空闲）**：首段 `⏸ Ready` 为 `muted`；Input 边框回落终端默认前景。
- **场景 3（窄终端）**：剥到只剩首段；`agent` / `model` 比 `[loop]` / `[goal]` **晚**被剥。
- **场景 4（工具行两色）**：`⏺ bash ls -la ✓` 中 `bash` 青、`ls -la` 灰、`✓` 绿。
- **场景 5（错误行）**：多行错误每行都有 `▌`，正文仍是 `fg`，`Error: ` 仍 `fail`。

## 未澄清问题（待用户确认）

- [ ] **缓存命中率的「按比例」阈值**：本批取 `≥ 80% ⇒ ok`、否则 `warn`（`CACHE_OK_PCT`）。80 是否合意？
- [ ] **token 读数的「按比例」**：状态行只有**累计** `↑/↓`，没有任何「上限」基准（`context_window` 是单请求窗口，与累计量不可比）。⇒ 本批令牌段用 `fg`（比 `muted` 亮，不上比例色）。若要做，需要新增一个可比的基准（如 context 占用率），那是新数据源。
- [ ] **段序取舍**：把 `agent` / `model` 前移、`[loop]` / `[goal]` 后移，等于让 `[goal]` **更早**被剥（与其「transcript 里能回看」的既有理由一致，但与「别让 goal 掉」的直觉相反）。若要两者都留，只能走两行状态栏（已划到范围外）。
- [ ] **`⏸ Ready` 的颜色**：本批取 `muted`（不抢眼）；若希望空闲态也醒目，改成 `accent` 是一行。

## 后续建议

- 本批完成后用 `arch-validate` 复核「状态行 Span 化是否引入逐帧多余分配」。
- 滚动条 / 两行状态栏 / `[theme]` 三者各自动布局几何，建议各自单独立项（`arch-design`）。
