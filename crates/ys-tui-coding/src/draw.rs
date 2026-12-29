//! 三 pane 渲染：Chat（可滚动）+ Input（多行）+ 状态行；滚动以 **wrap 后的视觉行**为单位（折行口径见 [`crate::wrap`]）。

use std::time::Instant;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Widget};

use ys_core::StopReason;

use crate::app::App;
use crate::completion::CompletionState;
use crate::input::InputBuffer;
use crate::selection::Highlight;
use crate::theme::Palette;
use crate::transcript::TranscriptLine;
use crate::view::{CodingView, GoalView, LoopView, PanelView, RowMark};

/// 输入区最多显示的内容行数（不含边框）。
const INPUT_MAX_LINES: usize = 5;
/// Chat 内区底与 Input 顶边框之间的**空白行数**（已计入 `chat_block` 的 padding，`chat_block().inner(area)` 自动扣掉）。
const INPUT_GAP_ROWS: u16 = 1;
/// 每条**非首条可见** `User` 条目之前的**空白行数**（问答边界；与外部留白的 [`INPUT_GAP_ROWS`] 正交）。
const USER_GAP_ROWS: usize = 2;
/// 条目「类别」（[`LineClass`]）变化时的**空白行数** —— 行动块 / 正文块之间留白，「思考 → 工具」同类不留。
const BLOCK_GAP_ROWS: usize = 1;
/// 行动块（思考 + 工具）整体的**缩进格数**（空格而非制表符：制表宽度随终端变）；不依赖任何特殊字形。
const ACTION_INDENT: usize = 2;
/// 工具行相对思考行的**额外缩进格数**（层次：思考 ⊂ 工具）。
const ACTION_TOOL_INDENT: usize = 2;
/// 一条工具调用（含参数摘要）最多占的**视觉行数**（失败时结果首行另占一行，合计仍 ≤ 2）。
const TOOL_MAX_ROWS: usize = 2;
/// 工具行正文与结尾 `✓` / `✗` 之间保留的空格数（含末行的整行右边距）。
const TOOL_MARK_GAP: usize = 2;
/// 窗口小于此尺寸直接不渲染（留给「终端太小」）。
const MIN_WIDTH: u16 = 10;
const MIN_HEIGHT: u16 = 5;

/// 侧栏宽度。30 列的**内区**约 28 列 ≈ 14 个汉字 —— 够放下 `☐ 重构 panel_view` 这类条目。
const SIDE_WIDTH: u16 = 30;

/// 侧栏第三格（Loop / Goal）的固定高度：2 行边框 + 2 行内容，恒定 4。
const LOOP_GOAL_SECTION_HEIGHT: u16 = 4;

/// 侧栏的**最小可用宽度**：低于它就干脆不画（12 列 = 内区 10 列 ≈ 5 个汉字；再窄内区归 0，只剩一根边框与 `…`）。
const SIDE_MIN_WIDTH: u16 = 12;

/// 侧栏**实际**宽度（余额不足时宁可收窄侧栏，也不夺 Chat 空间）：`total_width - MIN_WIDTH` 保 Chat 可用，[`SIDE_MIN_WIDTH`] 保侧栏可读；W < 22 时归 0。
fn side_width(total_width: u16) -> u16 {
    let budget = SIDE_WIDTH.min(total_width.saturating_sub(MIN_WIDTH));
    if budget < SIDE_MIN_WIDTH { 0 } else { budget }
}

/// 筛选无命中时占位的那行（有候选但都不匹配）。中文全角括号，与既有提示同风格。
const NO_MATCH: &str = "（无匹配）";

/// 状态行首段在**无回合在跑**时的文案（`⏸` 是「轮到你」，不是「可以开始」）。
const IDLE_MARKER: &str = "⏸ Ready";

/// 筛选框为空时的占位文案 —— **可筛选这件事在这里告诉用户**（塞进标题会把框撑到 60+ 列被窄终端裁掉）。
const FILTER_PLACEHOLDER: &str = "输入以筛选…";
/// 输入框空着时的占位文案（只在空输入时画，一敲字就消失）。
const INPUT_PLACEHOLDER: &str = "输入消息，或 / 看命令…";
/// Chat 顶线右侧的滚动注记：贴底（`scroll_offset == 0`）。
const SCROLL_NOTE_BOTTOM: &str = "↓ 最新";
/// 状态行 `[goal]` 段里目标文字的截断宽度（**显示列**，CJK 算 2；全文归 transcript 与 `/goal`）。
const GOAL_TEXT_MAX_WIDTH: usize = 24;
/// 补全浮层的最大宽度（再宽也只是空荡荡的一行）。
const COMPLETION_MAX_WIDTH: u16 = 64;
/// 模态浮层的宽度夹取区间。
const MODAL_MIN_WIDTH: u16 = 24;
const MODAL_MAX_WIDTH: u16 = 72;

/// 当前主题的色板 —— 本模块**唯一**取色入口（按值传下去，同一帧内所有 pane 必读到同一份色板）。
fn chrome(app: &App) -> Palette {
    app.theme.palette()
}

/// 渲染整屏（取色在 `&mut app` 借用**之前**完成 —— `ui_with` 内部要可变借用 `app`）。
pub fn ui(frame: &mut Frame, app: &mut App) {
    let palette = chrome(app);
    ui_with(frame, app, palette);
}

/// [`ui`] 的完整形态：显式传入色板（单测可渲染任意主题而不依赖全局状态）。
fn ui_with(frame: &mut Frame, app: &mut App, palette: Palette) {
    let area = frame.area();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        return;
    }

    // 整屏背景铺色：先铺满，再由各 pane 在上面画（必须在 early-return 之后）。
    frame.render_widget(
        Block::default().style(Style::default().bg(palette.bg)),
        frame.area(),
    );

    // 帧时钟：帧内**只有一处**取时刻（`layout` 同步），一路传下去。
    let now = Instant::now();

    // 同步布局并维护滚动状态；滚动数学与画面读**同一份**布局。
    let scroll = app.sync_scroll_state(area.width, area.height, now);

    let a = frame_areas(app, area);

    // 输入框宽度的**唯一写入处**（方向键「按视觉行上下」需要与屏幕相同的折行宽度，而缓冲层拿不到终端尺寸）。
    app.input.wrap_width = Some(input_inner_width(area.width));

    draw_transcript(frame, a.chat, app, scroll.top_row, palette);
    // 选区高亮**独立一层**（需 `&mut app`）；内区几何在整屏 `area` 上算好再传入，不得二次切分。
    if let Some(inner) = chat_inner(app, area) {
        draw_selection(frame, inner, scroll.top_row, app);
    }
    draw_input(frame, a.input, app, palette);
    draw_status(frame, a.status, app, palette);

    // 补全浮层**最后画**（`Clear` 后盖在 Chat 上）；开合时三个 pane 的位置不动。
    if let Some(state) = &app.completion {
        draw_completion(frame, a.chat, state, palette);
    }

    // 侧栏**最后画**（与补全浮层同规：不参与上面的布局计算）。
    if let Some(side) = a.side {
        draw_sidebar(frame, side, &app.view, palette);
    }
}

/// 输入区 pane 高度（**含**上下边框）：按**软换行后的视觉行**算（[`wrap_input`]，与渲染、光标同源），夹到 [`INPUT_MAX_LINES`]；行数只由内容决定，与光标位置无关。
pub fn input_height(app: &App, total_width: u16) -> u16 {
    let inner_w = input_inner_width(total_width);
    let rows = wrap_input(&app.input.text, app.input.cursor, inner_w).0;
    (rows.len().clamp(1, INPUT_MAX_LINES) + 2) as u16
}

/// 输入区内区宽度（总宽减左右两条边框）；不为 0。
fn input_inner_width(total_width: u16) -> usize {
    total_width.saturating_sub(2).max(1) as usize
}

/// 一帧的四个区域 —— **唯一来源**，不允许任何一处自己再 `Layout::vertical` 一遍。
struct FrameAreas {
    chat: Rect,
    input: Rect,
    status: Rect,
    /// 侧栏；宽度余额不足时为 `None`（整屏退化为改造前的三段切分）。
    side: Option<Rect>,
}

fn frame_areas(app: &App, total: Rect) -> FrameAreas {
    // **顺序不可反**：先整屏纵向切分，再只把 Chat 带横向让位给侧栏；反过来会让 `input_height` 拿到被压窄的宽度，形成反馈环。
    let v = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(input_height(app, total.width)),
        Constraint::Length(1),
    ])
    .split(total);

    let side_w = side_width(total.width);
    let (chat, side) = if side_w == 0 || !app.panel_visible {
        (v[0], None)
    } else {
        let h = Layout::horizontal([Constraint::Min(1), Constraint::Length(side_w)]).split(v[0]);
        (h[0], Some(h[1]))
    };
    // 内区奇数宽时让 1 列给侧栏：否则宽字符坐在最后一列，右半格画到侧栏左框上。
    let (chat, side) = match side {
        Some(side) if even_inner(chat).is_none() => (
            Rect {
                width: chat.width - 1,
                ..chat
            },
            Some(Rect {
                x: chat.x + chat.width - 1,
                width: side.width + 1,
                ..side
            }),
        ),
        other => (chat, other),
    };
    FrameAreas {
        chat,
        input: v[1],
        status: v[2],
        side,
    }
}

/// 内区宽偶数时原样返回，否则 `None`。
fn even_inner(area: Rect) -> Option<Rect> {
    (chat_block().inner(area).width.is_multiple_of(2)).then_some(area)
}

/// 输入区的几何 + 可视窗口：`(内区矩形, 折行宽度, 滚动偏移, 可视行数)`；**渲染与鼠标命中共用**，`offset` 取拖选期间冻结的值。
pub(crate) fn input_geom(
    app: &App,
    width: u16,
    height: u16,
) -> Option<(Rect, usize, usize, usize)> {
    if width < MIN_WIDTH || height < MIN_HEIGHT {
        return None;
    }
    let area = frame_areas(app, Rect::new(0, 0, width, height)).input;
    let inner = input_block(app, chrome(app)).inner(area);
    let inner_w = input_inner_width(width);
    let inner_h = inner.height as usize;
    let offset = app.input_drag.unwrap_or_else(|| {
        let (_, cursor_row, _) = wrap_input(&app.input.text, app.input.cursor, inner_w);
        cursor_row.saturating_sub(inner_h.saturating_sub(1))
    });
    Some((inner, inner_w, offset, inner_h))
}

/// Chat 区（含边框）—— 与 [`ui`] 的布局同源，供滚动算术复用。
fn chat_area(app: &App, area: Rect) -> Rect {
    frame_areas(app, area).chat
}

/// Chat 外框：**只留顶部标题线**；内区几何的唯一来源（宽高扣减只发生在这里，故绝不逐处手写减法）。
fn chat_block() -> Block<'static> {
    Block::new()
        .borders(Borders::TOP)
        .padding(Padding::bottom(INPUT_GAP_ROWS))
        .title(" Chat ")
}

/// Chat 内区几何的**唯一来源**（尺寸过小时 `None`）；[`chat_viewport`] 与 [`chat_inner_rect`] 都经它。
fn chat_inner(app: &App, area: Rect) -> Option<Rect> {
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        return None;
    }
    Some(chat_block().inner(chat_area(app, area)))
}

/// Chat 内区的（**宽、高**）—— 滚动数学与渲染共用同一份；尺寸太小（[`ui`] 不渲染）时 `(0, 0)`。
pub(crate) fn chat_viewport(app: &App, width: u16, height: u16) -> (u16, u16) {
    match chat_inner(app, Rect::new(0, 0, width, height)) {
        Some(inner) => (inner.width.max(1), inner.height),
        None => (0, 0),
    }
}

/// Chat 内区的**屏幕绝对坐标**（与 [`chat_viewport`] 同源，故不可能漂移）；消费方是鼠标分支与单测。
pub(crate) fn chat_inner_rect(app: &App, width: u16, height: u16) -> Option<Rect> {
    chat_inner(app, Rect::new(0, 0, width, height))
}

/// 选区反显层：无选区时也要走一次（让 `ensure_grid` 释放一屏字形缓存）；取 `&mut App` 以写 `app.selection.grid`。
fn draw_selection(frame: &mut Frame, inner: Rect, top_row: usize, app: &mut App) {
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let layout = app.layout.borrow();
    app.selection.ensure_grid(&layout, inner, top_row);
    if !app.selection.is_active() {
        return;
    }
    let rects = app.selection.rects(top_row, inner);
    drop(layout);
    frame.render_widget(Highlight { rects }, inner);
}

/// 允许的最大 `scroll_offset`（**视觉行**，0 = 贴底）—— **事件路径的入口**，故自取当前时刻。
pub fn max_scroll_offset(app: &mut App, width: u16, height: u16) -> usize {
    max_scroll_offset_at(app, width, height, Instant::now())
}

/// [`max_scroll_offset`] 的内部形态：显式传入 `now`，令单测能确定性注入时刻。
pub fn max_scroll_offset_at(app: &mut App, width: u16, height: u16, now: Instant) -> usize {
    app.sync_scroll_state(width, height, now).max_scroll
}

/// 开场 logo：四行岛屿剪影（中峰为玉山）；每行拆成**山体**与**水面**两段（`land` / `sea` 两色的唯一消费者），纯 ASCII、宽度全 1 列。
const LOGO: [(&str, &str); 4] = [
    ("          /\\", ""),
    ("     /\\  /  \\   /\\", ""),
    ("    /  \\/    \\_/  \\", ""),
    ("  ~~", "^~~~~~~~~~~~~~~^~"),
];

/// logo 整体占位宽度（最长行的显示宽度）—— 右侧信息从此列之后起排。
const LOGO_WIDTH: usize = 22;
/// logo 与右侧信息并排所需的最小内区宽度；窄于此值退回纯文字（`/\` 被裁一半的「山」比没有更难看）。
const INTRO_MIN_COLS: usize = 40;

/// 空 transcript 时 Chat 区显示的**引言**（纯文本逐行，第 0 块，用户输入后不消失）；宽度够时 logo 与信息并排，窄时退回纯文字；**仅测试用**参考路径（生产走 [`intro_lines`]）。
#[cfg(test)]
fn intro_text(app: &App, width: usize) -> Vec<String> {
    let info = intro_infos(app);
    if width < INTRO_MIN_COLS {
        let mut out = vec![format!("◈ YuShan  v{}", app.view.version)];
        out.extend(info);
        out.push(String::new());
        out.push(intro_tip(width));
        return out;
    }
    // 并排：logo 在左、信息在右，第 i 行配第 i 条信息；行数不等时空行补齐。
    let mut out: Vec<String> = (0..LOGO.len().max(info.len()))
        .map(|i| {
            let left = match LOGO.get(i) {
                Some((mountain, sea)) => format!("{mountain}{sea}"),
                None => String::new(),
            };
            // 按**显示宽度**补齐（logo 是 ASCII，右侧信息列是纯空格，按字节补齐即可）。
            let padded = format!("{left:<LOGO_WIDTH$}");
            let right = info.get(i).map(String::as_str).unwrap_or("");
            if right.is_empty() {
                padded.trim_end().to_string()
            } else {
                format!("{padded}  {right}")
            }
        })
        .collect();
    out.push(String::new());
    out.push(intro_tip(width));
    out
}

/// 并排形态右侧那几行信息（也是窄形态的全部正文）；首行品牌 + 版本号 —— **版本号只在这里出现**。
fn intro_infos(app: &App) -> Vec<String> {
    vec![
        format!("◈ YuShan  v{}", app.view.version),
        // 没模型时不得留白：那是用户最需要知道的事（否则只能靠状态行的 `model` 段）。
        match app.view.model.as_deref() {
            Some(model) => format!("model: {model}"),
            None => "model: (未配置) —— /login 或 /model".to_string(),
        },
        // 四个 `key:` 都对到 7 列（`key:` 后补空格），并排时信息列对齐。
        format!(
            "agent: {}",
            app.view.agent.current.as_deref().unwrap_or("general")
        ),
        format!("theme: {}", app.theme.label()),
        format!("cwd:   {}", app.view.cwd.display()),
    ]
}

/// 引言最后一行（两种形态共用）。
const INTRO_TIP: &str = "  /help 看命令与键位 · /resume 恢复历史会话";

/// 把引言提示行截到 `width` 列：宽字符正好坐在最后一列时终端会把它画出界（吃进邻区首列）。
fn intro_tip(width: usize) -> String {
    truncate_to_width(INTRO_TIP, width)
}

/// 引言的上色版本（TUI 路径）：山体 `land`、水面 `sea`，信息与提示行沿用 `accent` / `muted`；**不折行**（折了就把「开场面」变成碎行）。
pub(crate) fn intro_lines(app: &App, width: usize, palette: Palette) -> Vec<Line<'static>> {
    let info = intro_infos(app);
    let info_style = Style::default().fg(palette.muted);
    let brand_style = Style::default().fg(palette.accent);
    let land = Style::default().fg(palette.land);
    let sea = Style::default().fg(palette.sea);

    if width < INTRO_MIN_COLS {
        let mut out = vec![Line::from(Span::styled(info[0].clone(), brand_style))];
        out.extend(
            info[1..]
                .iter()
                .map(|s| Line::from(Span::styled(s.clone(), info_style))),
        );
        out.push(Line::from(""));
        out.push(Line::from(intro_tip(width)));
        return out;
    }

    let mut out: Vec<Line<'static>> = (0..LOGO.len().max(info.len()))
        .map(|i| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut left_w = 0usize;
            if let Some((mountain, water)) = LOGO.get(i) {
                // 山体是一段、水面是一段 —— 两段各自一个 `Span`，颜色互不影响。
                spans.push(Span::styled((*mountain).to_string(), land));
                spans.push(Span::styled((*water).to_string(), sea));
                left_w = mountain.len() + water.len();
            }
            let right = info.get(i);
            if let Some(right) = right {
                let pad = LOGO_WIDTH.saturating_sub(left_w) + 2;
                spans.push(Span::raw(" ".repeat(pad)));
                let style = if i == 0 { brand_style } else { info_style };
                spans.push(Span::styled(right.clone(), style));
            }
            Line::from(spans)
        })
        .collect();
    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        intro_tip(width),
        Style::default().fg(palette.fg),
    )));
    out
}

/// 当前视窗要画的行（[`draw_transcript`] 与判断占位行同源）；返回 `(lines, skip_rows)`，后者是窗口首行内部要跳过的视觉行数。
fn window_lines(app: &App, top_row: usize, inner_h: usize) -> (Vec<Line<'static>>, usize) {
    let window = app.layout.borrow().window(top_row, inner_h);
    (window.lines, window.skip_rows)
}

/// 画对话区 —— **只画视窗覆盖的那些行**；`top_row` 是全局视觉行号，与滚动数学读同一份布局。
fn draw_transcript(frame: &mut Frame, area: Rect, app: &App, top_row: usize, palette: Palette) {
    // 顶线取 `muted`（躺到背景层）而标题取 `fg`：视线先落正文，后落「这条线是哪块」。
    let mut block = chat_block()
        .border_style(Style::default().fg(palette.muted))
        .title_style(Style::default().fg(palette.fg));
    if let Some(note) = chat_scroll_note(app, area.width, palette) {
        block = block.title_top(note.right_aligned());
    }
    let block = block;
    let inner = block.inner(area);
    if inner.is_empty() {
        frame.render_widget(block, area);
        return;
    }
    let (lines, skip_rows) = window_lines(app, top_row, inner.height as usize);
    // 折行由 [`crate::wrap`] 完成（每行宽 ≤ 内区宽）；**不用 `Paragraph::wrap`**：`WordWrapper` 会把待定词拼到行尾而不查越界（折出行可超一列）。
    let visible = crate::wrap::window_rows(&lines, inner.width, skip_rows, inner.height as usize);

    // 先刷主题底色：`Buffer::empty` 的格子无背景，直接搬会把内区底色抹成终端默认。
    let mut scratch = Buffer::empty(Rect::new(0, 0, inner.width, inner.height));
    scratch.set_style(scratch.area, Style::default().bg(palette.bg));
    Paragraph::new(Text::from(visible)).render(scratch.area, &mut scratch);

    // 空 symbol 归一成空格，否则行尾会把旧字符留下。
    let buf = frame.buffer_mut();
    for y in 0..inner.height {
        for x in 0..inner.width {
            let mut cell = scratch[(x, y)].clone();
            if cell.symbol().is_empty() {
                cell.set_symbol(" ");
            }
            buf[(inner.x + x, inner.y + y)] = cell;
        }
    }

    // 外框最后画：它只盖边框与内边距，不碰内区正文。
    frame.render_widget(block, area);
}

/// Chat 顶线右侧的滚动位置注记：贴底 [`SCROLL_NOTE_BOTTOM`]，上翻写距底部行数（放不下返回 `None` —— 左右标题互不避让）。
fn chat_scroll_note(app: &App, area_width: u16, palette: Palette) -> Option<Line<'static>> {
    let text = if app.scroll_offset == 0 {
        SCROLL_NOTE_BOTTOM.to_string()
    } else {
        format!("↓ 还有 {} 行", app.scroll_offset)
    };
    // 尾空格让注记不贴屏幕右缘（贴边看着像被切断）。
    let note = Line::from(Span::styled(
        format!("{text} "),
        Style::default().fg(palette.muted),
    ));
    // 左标题 `" Chat "` 与注记之间至少留 1 列空隙。
    let left = display_width(" Chat ");
    (left + note.width() < area_width as usize).then_some(note)
}

/// Input 外框：**唯一构造处**（内区几何与边框配色共用一份，否则两处漂移会把光标画到框外）。
/// 边框整条上色（标题始终 `fg`）：回合中 `accent` 表示「模型在跑」，空闲落到 `muted`（不再抢正文的视线）。
fn input_block(app: &App, palette: Palette) -> Block<'static> {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(" Input ")
        .title_style(Style::default().fg(palette.fg));
    if app.is_turning {
        block.border_style(Style::default().fg(palette.accent))
    } else {
        block.border_style(Style::default().fg(palette.muted))
    }
}

fn draw_input(frame: &mut Frame, area: Rect, app: &App, palette: Palette) {
    let block = input_block(app, palette);
    let inner = block.inner(area);
    let inner_w = input_inner_width(area.width);
    let inner_h = inner.height as usize;

    // 软换行 + 光标定位**同源**（[`wrap_input`]）：长文本折到后续视觉行，而不是被 pane 裁掉尾部。
    let (rows, cursor_row, cursor_col) = wrap_input(&app.input.text, app.input.cursor, inner_w);

    // 视觉行超过 pane 时滚动露出光标行；**拖选期间冻结**（偏移与鼠标命中映射必须是同一份值）。
    let offset = app
        .input_drag
        .unwrap_or_else(|| cursor_row.saturating_sub(inner_h.saturating_sub(1)));

    // 选区高亮与光标**共用这一份折行结果**（重算一份就会「高亮框与文字错一位」）。
    let sel_cells = input_selection_cells(app, &rows, inner_w, inner_h, offset);

    // 空输入时画一行占位文案（光标仍落在内区左上，一敲字就被真实文本换掉）。
    let body: Text<'static> = if app.input.text.is_empty() {
        Text::from(Line::from(Span::styled(
            truncate_to_width(INPUT_PLACEHOLDER, inner_w),
            Style::default().fg(palette.muted),
        )))
    } else {
        Text::from(rows.join("\n"))
    };
    frame.render_widget(
        Paragraph::new(body)
            .block(block)
            .scroll((offset.min(u16::MAX as usize) as u16, 0)),
        area,
    );

    // 输入框选区反显：主题里没有「选区色」槽位，反显对任何前景色都可见。
    let x0 = inner.x;
    for (x, y) in sel_cells {
        let cell = &mut frame.buffer_mut()[(x0 + x, inner.y + y)];
        cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
    }

    let row = cursor_row - offset;
    if row < inner_h && cursor_col < inner_w {
        frame.set_cursor_position(ratatui::layout::Position::new(
            inner.x + cursor_col as u16,
            inner.y + row as u16,
        ));
    }
}

/// 输入框选区的**屏幕内相对**单元格 `(x, y)`；入参是已折好的 `rows`（不重算折行），只给当前可见窗口内的行产出格子。
fn input_selection_cells(
    app: &App,
    rows: &[String],
    inner_w: usize,
    inner_h: usize,
    offset: usize,
) -> Vec<(u16, u16)> {
    let Some((lo, hi)) = app.input.selection() else {
        return Vec::new();
    };
    // char 索引 → (视觉行, 行内显示列)：与 `wrap_input` **同一个**贪心折行口径（但不需要光标）。
    let pos_of = |target: usize| -> (usize, usize) {
        let mut row = 0usize;
        let mut col = 0usize;
        for (i, ch) in app.input.text.chars().enumerate() {
            if i == target {
                return (row, col);
            }
            if ch == '\n' {
                row += 1;
                col = 0;
                continue;
            }
            let cw = display_width(&ch.to_string()).max(1);
            if col + cw > inner_w.max(1) && col > 0 {
                row += 1;
                col = 0;
            }
            col += cw;
        }
        (row, col)
    };
    let (start_row, start_col) = pos_of(lo);
    let (end_row, end_col) = pos_of(hi);

    let mut cells = Vec::new();
    for (row, line) in rows
        .iter()
        .enumerate()
        .skip(start_row)
        .take(end_row + 1 - start_row)
    {
        let y = row as isize - offset as isize;
        if y < 0 || y as usize >= inner_h {
            continue;
        }
        // 本行的选区列区间：首行从 `start_col` 起、末行到 `end_col` 止，中间行满宽。
        let w = display_width(line);
        let from = if row == start_row {
            start_col.min(w)
        } else {
            0
        };
        let to = if row == end_row {
            end_col.min(w)
        } else {
            // 折行时末尾可能**正好**填满：`from..w` 已包含全部格子，不额外加 `inner_w`。
            w
        };
        for x in from..to {
            if x < inner_w {
                cells.push((x as u16, y as u16));
            }
        }
    }
    cells
}

fn draw_status(frame: &mut Frame, area: Rect, app: &App, palette: Palette) {
    let body = status_segments(app);
    let marker = status_marker(app);
    let (k, ellipsis) = status_fit(&body, display_width(&marker.0), area.width as usize);
    let sep = StatusTone::Muted.style(palette);
    let mut items: Vec<(&str, StatusTone)> = body[..k]
        .iter()
        .map(|(text, tone)| (text.as_str(), *tone))
        .collect();
    if ellipsis {
        items.push((STATUS_ELLIPSIS, StatusTone::Muted));
    }
    items.push((marker.0.as_str(), marker.1));
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(items.len() * 2);
    for (i, (text, tone)) in items.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(STATUS_SEP, sep));
        }
        spans.push(Span::styled((*text).to_string(), tone.style(palette)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// 段被剥掉时末尾的记号（让用户知道是「被裁」而不是「本来就没这些段」）。
const STATUS_ELLIPSIS: &str = "…";

/// 前 `k` 段的显示宽度（含段间分隔符）—— 剥段与「还能不能塞下省略号」共用同一份。
fn status_prefix_width(segs: &[(String, StatusTone)], k: usize) -> usize {
    segs[..k]
        .iter()
        .enumerate()
        .map(|(i, (text, _))| display_width(text) + usize::from(i > 0) * display_width(STATUS_SEP))
        .sum()
}

// ---- 右侧栏（todo 清单 / subagent 运行状态） ----

/// 右侧栏：上两格 `Percentage(50) × 2` 等分，第三格恒 [`LOOP_GOAL_SECTION_HEIGHT`] 行；三格高度和恒等于侧栏区高（奇数区高时上格多 1 行）⇒ **不需奇偶补偿**。
fn draw_sidebar(frame: &mut Frame, area: Rect, view: &CodingView, palette: Palette) {
    let rows = Layout::vertical([
        Constraint::Percentage(50),
        Constraint::Percentage(50),
        Constraint::Length(LOOP_GOAL_SECTION_HEIGHT),
    ])
    .split(area);
    draw_todo_section(frame, rows[0], &view.panel, palette);
    draw_running_section(frame, rows[1], &view.panel, palette);
    draw_loop_goal_section(
        frame,
        rows[2],
        view.loop_state.as_ref(),
        view.goal.as_ref(),
        palette,
    );
}

/// 侧栏一栏的**可视封顶**：算出「正文画几条 / 还有几条没显示」；**内容级裁断不滚动**，`+N` 行**必留**（`shown + (hidden > 0) <= budget`）。
fn sidebar_visible(total: usize, hidden_data: usize, budget: usize) -> (usize, usize) {
    if total < budget {
        (total, hidden_data)
    } else {
        // 末行留给 `+N`。
        let shown = budget.saturating_sub(1);
        (shown, total - shown + hidden_data)
    }
}

/// 侧栏一格的框：左标题 + 右侧注记；注记按**从宽到窄**给候选，取第一个放得下的，都放不下就整段不画
/// （ratatui 的左右标题**互不避让** —— 都画会把计数叠在标题上，故总宽必须自己算）。
fn sidebar_block(
    title: &str,
    notes: Vec<Line<'static>>,
    border: Color,
    title_fg: Color,
    area_width: u16,
) -> Block<'static> {
    let left = format!(" {title} ");
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border))
        .title_style(Style::default().fg(title_fg))
        .title(left.clone());
    // 内区宽 = 框宽 - 2 列边框；左右标题之间还要留 1 列空隙。
    let budget = (area_width as usize).saturating_sub(2);
    match notes
        .into_iter()
        .find(|n| display_width(&left) + n.width() < budget)
    {
        Some(mut note) => {
            // 有余量才加尾空格：右标题贴到右边框上会像「标题被切断」。
            if display_width(&left) + note.width() + 2 <= budget {
                note.spans.push(Span::raw(" "));
            }
            block.title_top(note.right_aligned())
        }
        None => block,
    }
}

/// 侧栏正文行的**引导字段**（字形 / handle）预算：内区宽扣掉 1 列缩进、1 列分隔空格与 ≥1 列的正文。
fn sidebar_lead_budget(inner_w: usize) -> usize {
    inner_w.saturating_sub(3)
}

/// 侧栏正文行的**正文**预算：内区宽扣掉 1 列缩进、引导字段实际占宽、1 列分隔空格 —— 唯一一处，调用方不再自己减。
fn sidebar_body_budget(inner_w: usize, lead_w: usize) -> usize {
    inner_w.saturating_sub(lead_w + 2)
}

/// todo 标题右侧的注记候选（从宽到窄）：进度条 + 计数 → 只有计数 → 光秃计数（最窄侧栏也装得下）。
fn todo_notes(done: usize, total: usize, palette: Palette) -> Vec<Line<'static>> {
    if total == 0 {
        return Vec::new();
    }
    const BAR: usize = 8;
    // 四舍五入到整格；`done <= total` 保证不超 `BAR`。
    let filled = (done * BAR + total / 2) / total;
    let muted = Style::default().fg(palette.muted);
    let bar = Line::from(vec![
        Span::styled("▰".repeat(filled), Style::default().fg(palette.ok)),
        Span::styled("▱".repeat(BAR - filled), muted),
        Span::raw(" "),
        Span::styled(format!("✓ {done}/{total} "), muted),
    ]);
    let count = Line::from(Span::styled(format!("✓ {done}/{total} "), muted));
    let bare = Line::from(Span::styled(format!("{done}/{total}"), muted));
    vec![bar, count, bare]
}

/// 侧栏上栏（todo）：只读 [`PanelView`]；每行按显示列截断，纵向按内区高裁断（不滚动），末行 `+N` 必留。
fn draw_todo_section(frame: &mut Frame, area: Rect, panel: &PanelView, palette: Palette) {
    let total = panel.todos.len();
    let done = panel
        .todos
        .iter()
        .filter(|t| t.mark == RowMark::Done)
        .count();
    let block = sidebar_block(
        "Todo",
        todo_notes(done, total, palette),
        palette.muted,
        palette.fg,
        area.width,
    );
    let inner = block.inner(area);
    let width = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(total + 2);

    if panel.todos.is_empty() {
        // 空态优先：只画占位行，此时不预留也不画 `+N`（没有条目可数）。
        lines.push(Line::from(Span::styled(
            "（无 todo）",
            Style::default().fg(palette.muted),
        )));
    } else {
        let (shown, hidden) = sidebar_visible(total, panel.todos_hidden, inner.height as usize);
        // 第 1 列缩进：让条目与左边框有呼吸，也是与标题对齐的缩进层次。
        let body_budget = sidebar_body_budget(width, 1);
        for todo in panel.todos.iter().take(shown) {
            let body = truncate_to_width(&todo.text, body_budget);
            // 进行中那一行整行铺底色块（`muted` 作底、`accent` 作字）：不用 `REVERSED` ——
            // 全局不变量：无选区时全屏不得有反显格。块铺到内区右缘（只盖到文字末尾像个逐字高亮）。
            if todo.mark == RowMark::Active {
                let block_style = Style::default().fg(palette.accent).bg(palette.muted);
                let pad = " ".repeat(width.saturating_sub(1 + 2 + display_width(&body)));
                lines.push(Line::from(vec![
                    Span::styled(" ", block_style),
                    Span::styled("▶", block_style),
                    Span::styled(" ", block_style),
                    Span::styled(body, block_style),
                    Span::styled(pad, block_style),
                ]));
                continue;
            }
            // 另两种状态只靠字形与颜色区分：完成变暗，未开始保持正文色。
            let (glyph, style) = match todo.mark {
                RowMark::Plain => ("☐", Style::default().fg(palette.fg)),
                RowMark::Done => (
                    "☑",
                    Style::default().fg(palette.ok).add_modifier(Modifier::DIM),
                ),
                RowMark::Active => unreachable!("Active 已在上面分支处理"),
            };
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(glyph, style),
                Span::raw(" "),
                // 缩进 1 + 字形 1 + 空格 1 = 3 列，正文的截断预算已扣掉。
                Span::styled(body, style),
            ]));
        }
        // 追加在正文**之后**且计入 `shown` 的同一份预算 ⇒ 恒在内区之内、恒为末行。
        if hidden > 0 {
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!("+{hidden} 项未显示"),
                    Style::default().fg(palette.muted),
                ),
            ]));
        }
    }

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(block)
            .style(Style::default().bg(palette.bg)),
        area,
    );
}

/// 侧栏下栏（subagent）：handle 是标识（暗色）、label 是工作主题（正文色），纵向裁断同 [`draw_todo_section`]。
fn draw_running_section(frame: &mut Frame, area: Rect, panel: &PanelView, palette: Palette) {
    // 有子任务在跑 ⇒ 边框用 `accent`：侧栏三格同色时看不出哪一格在动。
    let border = if panel.running.is_empty() {
        palette.muted
    } else {
        palette.accent
    };
    let n = panel.running.len();
    let notes = if n == 0 {
        Vec::new()
    } else {
        let style = Style::default().fg(palette.accent);
        let muted = Style::default().fg(palette.muted);
        vec![
            Line::from(Span::styled(format!("{n} 在跑"), style)),
            Line::from(Span::styled(format!("●{n}"), style)),
            Line::from(Span::styled(format!("{n}"), muted)),
        ]
    };
    let block = sidebar_block("Running", notes, border, palette.fg, area.width);
    let inner = block.inner(area);
    let width = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(n + 2);

    if panel.running.is_empty() {
        lines.push(Line::from(vec![
            Span::raw(" "),
            Span::styled("（无在跑的子任务）", Style::default().fg(palette.muted)),
        ]));
    } else {
        let (shown, hidden) = sidebar_visible(n, panel.running_hidden, inner.height as usize);
        // 缩进 1 列 + 分隔空格 1 列；handle 再封顶到 `内区宽 - 3`，否则 handle 吃满时 label 预算归 0。
        let lead_max = sidebar_lead_budget(width);
        for running in panel.running.iter().take(shown) {
            let handle = truncate_to_width(&running.handle, lead_max);
            let label = truncate_to_width(
                &running.label,
                sidebar_body_budget(width, display_width(&handle)),
            );
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(handle, Style::default().fg(palette.code)),
                Span::raw(" "),
                Span::styled(label, Style::default().fg(palette.fg)),
            ]));
        }
        // 与 todo 侧同形：`+N` 追加在正文之后，共享同一份行预算。
        if hidden > 0 {
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!("+{hidden} 个未显示"),
                    Style::default().fg(palette.muted),
                ),
            ]));
        }
    }

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(block)
            .style(Style::default().bg(palette.bg)),
        area,
    );
}

/// 第三格（Loop / Goal）：固定两行内容，第 1 行 loop、第 2 行 goal；直接 `take(2)`，不接 `sidebar_visible`（结构上不溢出）。
fn draw_loop_goal_section(
    frame: &mut Frame,
    area: Rect,
    loop_state: Option<&LoopView>,
    goal: Option<&GoalView>,
    palette: Palette,
) {
    let active = loop_state.is_some_and(|s| s.next_label.is_none());
    let live = usize::from(loop_state.is_some()) + usize::from(goal.is_some());
    let notes = if live == 0 {
        Vec::new()
    } else {
        let style = if active {
            Style::default().fg(palette.accent)
        } else {
            Style::default().fg(palette.muted)
        };
        vec![
            Line::from(Span::styled(format!("{live} 项生效"), style)),
            Line::from(Span::styled(format!("●{live}"), style)),
        ]
    };
    let block = sidebar_block("Loop / Goal", notes, palette.muted, palette.fg, area.width);
    let inner = block.inner(area);
    let width = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(2);

    if loop_state.is_none() && goal.is_none() {
        lines.push(Line::from(Span::styled(
            truncate_to_width("（无 loop / 目标）", width),
            Style::default().fg(palette.muted),
        )));
    } else {
        // 不加引导图标：两行本就以 `loop` / `goal` 开头，再占 2 列会把最窄侧栏的正文挤没。
        let body_w = width.saturating_sub(1);
        if let Some(state) = loop_state {
            let (body, style) = match &state.next_label {
                Some(at) => (
                    format!("loop {} · 下次 {at}", state.interval),
                    Style::default().fg(palette.fg),
                ),
                None => (
                    format!("loop {} · 正在跑", state.interval),
                    Style::default().fg(palette.accent),
                ),
            };
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(truncate_to_width(&body, body_w), style),
            ]));
        }
        if let Some(goal) = goal {
            let style = Style::default().fg(palette.fg);
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    truncate_to_width(
                        &format!("goal {}/{} {}", goal.turns, goal.cap, goal.text),
                        body_w,
                    ),
                    style,
                ),
            ]));
        }
    }

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(block)
            .style(Style::default().bg(palette.bg)),
        area,
    );
}

// ---- 浮层（补全 / 模态选择器）—— 都是 `Clear` 后盖上去，**不参与布局高度** ----

/// 浮层边框：与主题同一语言的 `accent` 边框（`Clear` 后在主界面上盖的那块不再是默认灰框）。
fn overlay_block(title: String, palette: Palette) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.accent))
        .title_style(Style::default().fg(palette.fg))
        .title(title)
}

/// 补全浮层：贴 Chat 区底部、盖在对话内容上；只画 `visible` 条（保证 `selected` 一定可见）。
fn draw_completion(frame: &mut Frame, chat: Rect, state: &CompletionState, palette: Palette) {
    if state.items.is_empty() || chat.height < 3 || chat.width < 8 {
        return;
    }
    let visible = state.items.len().min((chat.height - 2) as usize);
    let start = window_start(state.selected, state.items.len(), visible);
    let w = chat.width.min(COMPLETION_MAX_WIDTH);
    let h = visible as u16 + 2;
    let rect = Rect::new(chat.x, chat.bottom() - h, w, h);

    frame.render_widget(Clear, rect);
    // `Clear` 把区域重置为终端默认底色 ⇒ 立即用主题 `bg` 补铺，否则这块是视觉黑洞。
    frame.render_widget(
        Block::default().style(Style::default().bg(palette.bg)),
        rect,
    );
    let inner_w = (w - 2) as usize;
    let lines: Vec<Line<'static>> = state.items[start..start + visible]
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let style = if start + i == state.selected {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            Line::from(Span::styled(
                truncate_to_width(&item.display, inner_w),
                style,
            ))
        })
        .collect();
    frame.render_widget(
        Paragraph::new(Text::from(lines)).block(overlay_block(" Commands ".to_string(), palette)),
        rect,
    );
}

/// 一帧里要额外盖上去的模态浮层。
pub(crate) enum Modal<'a> {
    /// 选项选择器（`/login` 选 provider、`/model` 无参选模型、`/skills`、`/resume`）。
    Select {
        prompt: &'a str,
        /// 全量候选（`filtered` 里的下标指向它）。
        options: &'a [String],
        /// 经筛选后**保序**的下标。空查询时即 `0..options.len()`。
        filtered: &'a [usize],
        /// 在 **`filtered`** 内的下标（不是 `options` 的下标；高亮/滚动/计数都用这一个）。
        selected: usize,
        /// 常驻筛选输入框（内容 + 光标）。
        query: &'a InputBuffer,
        page_size: usize,
    },
    /// 单行文本输入（`/login` 问 api_key）。
    Text {
        prompt: &'a str,
        help: Option<&'a str>,
        input: &'a InputBuffer,
    },
}

/// 画「**完整界面 + 盖在上面的模态浮层**」：ratatui 每次从空缓冲起画，只画浮层会得到一屏空白，故浮层必须与 [`ui`] 同一帧（`Clear` 只擦它自己那块）。
pub(crate) fn ui_with_modal(frame: &mut Frame, app: &mut App, modal: Modal<'_>) {
    let palette = chrome(app);
    ui_with(frame, app, palette);
    match modal {
        Modal::Select {
            prompt,
            options,
            filtered,
            selected,
            query,
            page_size,
        } => prompt_select(
            frame, prompt, options, filtered, selected, query, page_size, palette,
        ),
        Modal::Text {
            prompt,
            help,
            input,
        } => prompt_text(frame, prompt, help, input, palette),
    }
}

/// 模态选择器：`Clear` 后居中盖在整屏上（同一套 alt-screen）；首行是常驻筛选输入框，其下是过滤后的候选。
#[allow(clippy::too_many_arguments)]
fn prompt_select(
    frame: &mut Frame,
    prompt: &str,
    options: &[String],
    filtered: &[usize],
    selected: usize,
    query: &InputBuffer,
    page_size: usize,
    palette: Palette,
) {
    let area = frame.area();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT || options.is_empty() {
        return;
    }
    // 比原来少留一行：筛选行也要占一格。
    let rows = area.height.saturating_sub(3) as usize;
    let visible = filtered.len().min(page_size.max(1)).min(rows).max(1);
    let start = window_start(selected, filtered.len(), visible);

    // 键位提示放**底边框**：它自己很长，塞标题会把 prompt 挤到被裁（宽终端才看得见 header）。
    let hint = "↑↓ 选择 · Enter 确认 · Esc 取消";
    let title = format!(" {prompt} ");
    // 空查询时显示占位文案（光标仍落在 `> ` 之后）。
    let (query_row, query_style) = if query.text.is_empty() {
        (
            format!("> {FILTER_PLACEHOLDER}"),
            Style::default().fg(palette.muted),
        )
    } else {
        (
            format!("> {}", query.text),
            Style::default().fg(palette.code),
        )
    };
    // 宽度按「标题 / 筛选行 / 最长候选」里更宽的那个算 —— 否则标题会被边框裁掉。
    let content = filtered
        .iter()
        .map(|i| display_width(&options[*i]))
        .max()
        .unwrap_or(0)
        .max(display_width(&query_row))
        .max(display_width(&title))
        .max(display_width(NO_MATCH));
    let w = modal_width(area, content);
    let h = (visible + 3) as u16; // 边框 2 + 筛选行 1 + 候选
    let rect = centered_rect(area, w, h);

    frame.render_widget(Clear, rect);
    // `Clear` 后补铺主题 `bg`（同 [`draw_completion`]）。
    frame.render_widget(
        Block::default().style(Style::default().bg(palette.bg)),
        rect,
    );
    let inner_w = (w.saturating_sub(2)) as usize;

    let mut lines: Vec<Line<'static>> = vec![Line::from(Span::styled(
        truncate_to_width(&query_row, inner_w),
        query_style,
    ))];
    if filtered.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_to_width(NO_MATCH, inner_w),
            Style::default().fg(palette.muted),
        )));
    } else {
        lines.extend(
            filtered[start..start + visible]
                .iter()
                .enumerate()
                .map(|(i, idx)| {
                    let style = if start + i == selected {
                        Style::default().add_modifier(Modifier::REVERSED)
                    } else {
                        Style::default()
                    };
                    Line::from(Span::styled(
                        truncate_to_width(&options[*idx], inner_w),
                        style,
                    ))
                }),
        );
        if filtered.len() > visible {
            lines.push(Line::from(Span::styled(
                format!("… {}/{}", selected + 1, filtered.len()),
                Style::default().fg(palette.muted),
            )));
        }
    }

    let block = overlay_block(title, palette).title_bottom(Line::from(hint).right_aligned());
    let inner = block.inner(rect);
    frame.render_widget(Paragraph::new(Text::from(lines)).block(block), rect);

    // 光标落在筛选行（按**显示宽度**定位，CJK 占 2 列；与 `>` 前缀两列相加）。
    let col = 2 + display_width(query.text_before_cursor().rsplit('\n').next().unwrap_or(""));
    if col < inner.width as usize {
        frame.set_cursor_position(ratatui::layout::Position::new(
            inner.x + col as u16,
            inner.y,
        ));
    }
}

/// 模态单行输入（`/login` 问 api_key）：光标**由本函数直接落好**，调用方不必再管。
fn prompt_text(
    frame: &mut Frame,
    prompt: &str,
    help: Option<&str>,
    input: &InputBuffer,
    palette: Palette,
) {
    let area = frame.area();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        return;
    }
    let title = match help {
        Some(help) => format!(" {prompt} — {help} "),
        None => format!(" {prompt} "),
    };
    let w = modal_width(area, display_width(&title).max(24));
    let rect = centered_rect(area, w, 3);

    frame.render_widget(Clear, rect);
    // `Clear` 后补铺主题 `bg`（同 [`draw_completion`]）。
    frame.render_widget(
        Block::default().style(Style::default().bg(palette.bg)),
        rect,
    );
    let block = overlay_block(title, palette);
    let inner = block.inner(rect);
    frame.render_widget(Paragraph::new(input.text.clone()).block(block), rect);

    // 光标按**显示宽度**定位（CJK 占 2 列），且取的是当前行的前缀
    let row = input.text_before_cursor().rsplit('\n').next().unwrap_or("");
    let col = display_width(row);
    if col < inner.width as usize {
        frame.set_cursor_position(ratatui::layout::Position::new(
            inner.x + col as u16,
            inner.y,
        ));
    }
}

/// 滚动窗口起点：让 `selected` 一定落在 `[start, start + visible)` 内，优先摆在**窗口底部**。
fn window_start(selected: usize, total: usize, visible: usize) -> usize {
    if visible == 0 || total <= visible {
        return 0;
    }
    selected
        .saturating_sub(visible - 1)
        .min(total.saturating_sub(visible))
}

/// 按内容宽度求模态框宽度（夹取区间 + 不超屏）。
fn modal_width(area: Rect, content_width: usize) -> u16 {
    (content_width as u16 + 4)
        .clamp(MODAL_MIN_WIDTH, MODAL_MAX_WIDTH)
        .min(area.width)
}

/// 在 `area` 内居中的矩形。
fn centered_rect(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

/// 状态行一段的语义色调（→ `Palette` 槽位）；分段上色的唯一映射。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StatusTone {
    Muted,
    Fg,
    Accent,
    User,
    Ok,
    Warn,
    Info,
}

impl StatusTone {
    fn style(self, palette: Palette) -> Style {
        Style::default().fg(match self {
            StatusTone::Muted => palette.muted,
            StatusTone::Fg => palette.fg,
            StatusTone::Accent => palette.accent,
            StatusTone::User => palette.user,
            StatusTone::Ok => palette.ok,
            StatusTone::Warn => palette.warn,
            StatusTone::Info => palette.info,
        })
    }
}

/// 状态行段间分隔符。
const STATUS_SEP: &str = " · ";

/// 缓存命中率到这个百分比算「好」（→ `ok`），否则 `warn`。
const CACHE_OK_PCT: u8 = 80;

/// 状态行纯文本（**仅测试用**：生产路径走 [`draw_status`] 的逐段上色）；它与上色路径共用 [`status_fit`] / [`status_segments`] / [`status_marker`]，故两者文案恒相等。
#[cfg(test)]
fn status_text(app: &App, width: usize) -> String {
    let body = status_segments(app);
    let marker = status_marker(app);
    let (k, ellipsis) = status_fit(&body, display_width(&marker.0), width);
    let mut parts: Vec<&str> = body[..k].iter().map(|(text, _)| text.as_str()).collect();
    if ellipsis {
        parts.push(STATUS_ELLIPSIS);
    }
    parts.push(&marker.0);
    parts.join(STATUS_SEP)
}

/// 状态行末尾的状态标记段（`⏳ Working…` / `⏸ Ready`）—— 恒在末尾、任何宽度都留得住。
fn status_marker(app: &App) -> (String, StatusTone) {
    if app.is_turning {
        (format!("⏳ {}", app.working_text()), StatusTone::Accent)
    } else {
        (IDLE_MARKER.to_string(), StatusTone::Muted)
    }
}

/// 状态行**主体**各段 `(文案, 色调)`（不含末尾标记段，见 [`status_marker`]）：分段上色的**唯一构造处**（文案与颜色不得各算一份）。
fn status_segments(app: &App) -> Vec<(String, StatusTone)> {
    let mut segs: Vec<(String, StatusTone)> = Vec::new();
    // 短暂提示排主体之首 ⇒ 剥尾时它最后掉（仅早于永远留下的标记段）。
    // 已自带 `✓` / `⟳` 图标的（复盘的行）不再重复前置。
    if let Some((note, _)) = &app.status_note {
        let icon = if note.starts_with('✓') || note.starts_with('⟳') {
            ""
        } else {
            "✓ "
        };
        segs.push((format!("{icon}{note}"), StatusTone::Ok));
    }
    // 角色段与 model 段**紧跟提示段**：回合中看不到「在跑哪个模型」是纯损失，故它们比 goal/loop 晚被剥。
    let agent = app.view.agent.current.as_deref().unwrap_or("general");
    segs.push((agent.to_string(), StatusTone::User));
    segs.push((app.view.model_label(), StatusTone::Fg));
    // 无沙箱段：只在真的被关掉时出现，放在 model 之后（窄终端下比 loop/goal 晚被剥）。
    if app.view.sandbox_off {
        segs.push(("沙箱关".to_string(), StatusTone::Warn));
    }
    // 定时循环段：goal/loop 在 transcript 与 `/goal` 里能回看，故排在这两段之后（先被剥）。
    if let Some(loop_state) = &app.view.loop_state {
        let phase = match &loop_state.next_label {
            Some(at) => format!("下次 {at}"),
            None => "正在跑".to_string(),
        };
        segs.push((
            format!("[loop] {} · {phase}", loop_state.interval),
            StatusTone::Info,
        ));
    }
    // 目标文字按**字符**截断，绝不按字节切。
    if let Some(goal) = &app.view.goal {
        segs.push((
            format!(
                "[goal] {}/{} {}",
                goal.turns,
                goal.cap,
                truncate_to_width(&goal.text, GOAL_TEXT_MAX_WIDTH),
            ),
            StatusTone::Info,
        ));
    }
    // 「下方有新内容」提示：脱离底部时才有 —— 排在 model 之后，窄终端下先被剥的是常驻读数。
    if app.new_content_below {
        segs.push(("↓ 有新内容".to_string(), StatusTone::Warn));
    }
    if app.is_turning {
        if let Some(round) = app.current_round {
            segs.push((format!("第 {round} 轮"), StatusTone::Muted));
        }
        // 标 `本回合`：下方还有一段未标的总时长，两个裸数字并排时看不出谁是谁。
        segs.push((
            format!("本回合 {:.0}s", app.turn_elapsed_secs()),
            StatusTone::Muted,
        ));
    }
    // token 段：隐藏条件 = **完全无读数**（既无 token 总量、也无缓存读数、也无压缩消耗）；「总量为 0」不是隐藏条件。
    let has_reading = app.view.cache_tokens.is_some()
        || app.view.compaction_tokens.is_some()
        || app.view.total_input_tokens > 0
        || app.view.total_output_tokens > 0;
    if has_reading {
        segs.push((
            format!(
                "↑{} ↓{}",
                crate::format::format_tokens_or_dash(app.view.total_input_tokens),
                crate::format::format_tokens_or_dash(app.view.total_output_tokens),
            ),
            StatusTone::Fg,
        ));
        // 缓存子段：无读数不追加（`↑X ↓Y` 已足够）；有读数但算不出百分比 ⇒ `-`。
        if app.view.cache_tokens.is_some() {
            segs.push(match app.view.cache_hit_pct {
                Some(pct) => (
                    format!("缓存 {pct}%"),
                    if pct >= CACHE_OK_PCT {
                        StatusTone::Ok
                    } else {
                        StatusTone::Warn
                    },
                ),
                None => ("缓存 -".to_string(), StatusTone::Muted),
            });
        }
        // 压缩与主对话轮**并列**，单独成段；全零（没压过 / 压失败）时省略。
        if let Some((input, output)) = app.view.compaction_tokens {
            segs.push((
                format!(
                    "压缩 {}",
                    crate::format::format_tokens(input.saturating_add(output))
                ),
                StatusTone::Muted,
            ));
        }
    }
    segs.push((app.view.session_duration_str(), StatusTone::Muted));
    segs
}

/// 可见状态行的取舍：主体段取最长前 `k` 段（末尾标记段恒在，先为它留位）+ 是否补省略号（有余量才补）——
/// 「从尾部剥」的唯一实现，纯文本与上色渲染共用。
fn status_fit(body: &[(String, StatusTone)], marker_w: usize, width: usize) -> (usize, bool) {
    let sep = display_width(STATUS_SEP);
    // 标记段恒在末尾：先为它与其前的分隔符留位，剩下才是主体段（+ 可选省略号）的预算。
    let avail = width.saturating_sub(marker_w + sep);
    let ellipsis_w = display_width(STATUS_ELLIPSIS);
    let head = |k: usize, ellipsis: bool| {
        status_prefix_width(body, k)
            + usize::from(ellipsis) * (sep * usize::from(k > 0) + ellipsis_w)
    };
    let k = (0..=body.len())
        .rev()
        .find(|&k| head(k, false) <= avail)
        .unwrap_or(0);
    let truncated = k < body.len();
    (k, truncated && head(k, true) <= avail)
}

/// transcript → 完整带样式的文本（**不做 wrap**）—— **仅测试用**：视窗化渲染的等价性用例拿它当参考路径。
#[cfg(test)]
pub(crate) fn build_text(app: &App, width: usize, now: Instant) -> Text<'static> {
    build_text_with(app, width, app.thinking_visible, now)
}

/// `build_text` 的完整形态：显式传入 thinking 可见性（TUI 与测试对照路径共用同一个开关值）。
#[cfg(test)]
fn build_text_with(app: &App, width: usize, thinking_visible: bool, now: Instant) -> Text<'static> {
    let palette = chrome(app);
    // 引言是布局的**第 0 块**（参考渲染也必须从它开头，否则两边行数对不上）。
    let mut lines: Vec<Line<'static>> = app.intro_lines(width as u16);

    // 「上一条的类别」与「已有可见行」共同决定本条之前的留白（`gap_rows` 算，两条路径共用）。
    let mut prev_class: Option<LineClass> = None;
    let mut has_visible = false;
    let mut cache = app.md_cache.borrow_mut();
    cache.sync_len(app.transcript.len());
    for (idx, item) in app.transcript.iter().enumerate() {
        let gap = gap_rows(item, prev_class, has_visible, thinking_visible);
        // 先算再借：`gap_rows` 要读 `lines` 的当前长度，而紧接着要可变借它。
        lines.extend((0..gap).map(|_| Line::from("")));
        // 对照路径把 assistant 的共享 `Arc` 拷进整段 `Vec`（只此一处保留拷，布局路径已零拷贝）。
        let shared = push_transcript_line(
            &mut lines,
            item,
            width,
            thinking_visible,
            palette,
            &mut cache,
            idx,
            now,
        );
        if let Some(shared) = shared {
            lines.extend(shared.iter().cloned());
        }
        // 不可见的条目（隐藏的思考、空 assistant）不推进状态 —— 它们在屏上不存在，不该切块边界。
        if is_visible(item, thinking_visible) {
            has_visible = true;
            prev_class = Some(LineClass::of(item));
        }
    }
    Text::from(lines)
}

/// 本条之前的**留白行数** = 问答边界 + 块边界（两条规则正交、可叠加）；条目自己不可见时取 0 且**不推进**上一条类别。
pub(crate) fn gap_rows(
    item: &TranscriptLine,
    prev_class: Option<LineClass>,
    has_visible_before: bool,
    thinking_visible: bool,
) -> usize {
    if !is_visible(item, thinking_visible) {
        return 0;
    }
    user_gap_rows(item, has_visible_before) + block_gap_rows(item, prev_class, has_visible_before)
}

/// `User` 条目之前的空白行数；**以「已有可见行」而非「下标 > 0」为判据**（`/thinking off` 时首条 `Thinking` 不产出行）。
fn user_gap_rows(item: &TranscriptLine, has_visible_before: bool) -> usize {
    if has_visible_before && matches!(item, TranscriptLine::User(_)) {
        USER_GAP_ROWS
    } else {
        0
    }
}

/// transcript 条目的**块类别** —— 决定缩进、降色与块边界留白；思考与工具**同属** `Action`（拆开会把一串调用切碎）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineClass {
    Prompt,
    Action,
    Content,
}

impl LineClass {
    /// 条目 → 类别：`Summary` / `Error` / `System` 归 `Content`（它们是产物或提示，不该带行动块缩进）。
    pub(crate) fn of(item: &TranscriptLine) -> Self {
        match item {
            TranscriptLine::User(_) => Self::Prompt,
            TranscriptLine::Thinking(_) | TranscriptLine::Tool { .. } => Self::Action,
            TranscriptLine::Assistant(_)
            | TranscriptLine::Summary { .. }
            | TranscriptLine::Error(_)
            | TranscriptLine::System(_) => Self::Content,
        }
    }

    /// 缩进格数（行动块内再分两级：思考 ⊂ 工具）。
    fn indent(self, item: &TranscriptLine) -> usize {
        match (self, item) {
            (Self::Action, TranscriptLine::Tool { .. }) => ACTION_INDENT + ACTION_TOOL_INDENT,
            (Self::Action, _) => ACTION_INDENT,
            _ => 0,
        }
    }
}

/// 本条目是否产出**可见行**（两条渲染路径共有判据）：看「内容是否可见」而非「产出了几行」—— 空 assistant 在两条路径的行数不同。
pub(crate) fn is_visible(item: &TranscriptLine, thinking_visible: bool) -> bool {
    match item {
        TranscriptLine::Thinking(s) => thinking_visible && !s.is_empty(),
        TranscriptLine::Assistant(s) => !s.is_empty(),
        _ => true,
    }
}

/// 块类别变化时的空白行数；判据与 [`user_gap_rows`] 同源，且「上一条的类别」取**上一条可见条目**。
fn block_gap_rows(
    item: &TranscriptLine,
    prev: Option<LineClass>,
    has_visible_before: bool,
) -> usize {
    if !has_visible_before {
        return 0;
    }
    let Some(prev) = prev else {
        return 0;
    };
    if LineClass::of(item) == prev {
        0
    } else {
        BLOCK_GAP_ROWS
    }
}

/// 一个 transcript 条目 → 渲染行（不含前置留白）；`palette` 按值传入（颜色已烘进 `Line`，不得在此重取默认色板）；`Some` = assistant 走缓存路径，行在那块 `Arc` 里（与槽位同分配、`out` 未被写），`None` = 行已推进 `out`。
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_transcript_line(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptLine,
    width: usize,
    thinking_visible: bool,
    palette: Palette,
    cache: &mut crate::cache::RenderCache,
    idx: usize,
    now: Instant,
) -> Option<std::sync::Arc<Vec<Line<'static>>>> {
    if let TranscriptLine::Assistant(s) = item {
        // 样式表从**入参色板**构造（换成默认主题会让「切了主题 markdown 还是旧配色」）。
        let styles = crate::styles::AssistantStyles::new(palette);
        // 不写 `out`：调用方拿 `Arc` 自己去用，写进 `out` 就多一份全量拷贝。
        return Some(cache.lines_for(idx, s, width, styles, now).lines);
    }
    let from = out.len();
    push_non_assistant(out, item, width, thinking_visible, palette);
    // CJK 断点**只在这一条出口**加：`push_non_assistant` 同时被对照路径复用（那里再 `wrap_plain` 硬折，不该看到零宽字符），集中在出口则新增变体自动被覆盖。
    add_cjk_breakpoints(&mut out[from..]);
    None
}

/// 给行的每个 span 加 CJK 断点（原地改写）；只接**本条目刚产出的行**（避免重复复制早先条目）。
fn add_cjk_breakpoints(lines: &mut [Line<'static>]) {
    for line in lines.iter_mut() {
        for span in line.spans.iter_mut() {
            match crate::breakpoints::with_cjk_breakpoints(&span.content) {
                std::borrow::Cow::Borrowed(_) => {}
                std::borrow::Cow::Owned(text) => span.content = text.into(),
            }
        }
    }
}

/// 非 `Assistant` 变体 → 行；`palette` 按值传入（颜色已烘进 `Line`，在此重取默认色板会让切主题后这些行保持旧配色）。
pub(crate) fn push_non_assistant(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptLine,
    width: usize,
    thinking_visible: bool,
    palette: Palette,
) {
    match item {
        TranscriptLine::User(s) => push_user_lines(out, s, palette),
        // Assistant 正常不会到此处；但本函数在绘制路径上 —— **不得 panic**（会把终端留在 raw mode），故命中时降级为 raw + `debug_assert!`。
        TranscriptLine::Assistant(s) => {
            debug_assert!(
                false,
                "Assistant 应由 push_transcript_line 提前分流（走缓存），不应到达 push_non_assistant"
            );
            for part in s.split('\n') {
                out.push(Line::from(part.to_string()));
            }
        }
        TranscriptLine::Thinking(s) => push_thinking_lines(out, item, s, thinking_visible, palette),
        TranscriptLine::Tool {
            name,
            summary,
            result,
            success,
            ..
        } => push_tool_lines(out, item, name, summary, result, *success, width, palette),
        TranscriptLine::Summary {
            rounds,
            stop,
            elapsed_secs,
        } => {
            // 符号随 `stop` 取语义色（与工具行的 `✓` / `✗` 同一语言），正文降为 `muted`。
            let (sym_style, tail_style) = summary_styles(stop, palette);
            out.push(Line::from(vec![
                Span::styled(stop_symbol(stop), sym_style),
                Span::styled(
                    format!(
                        " {} · {rounds} rounds · {elapsed_secs:.1}s",
                        stop_label(stop)
                    ),
                    tail_style,
                ),
            ]));
        }
        TranscriptLine::Error(s) => push_error_lines(out, s, palette),
        TranscriptLine::System(s) => {
            for part in s.split('\n') {
                out.push(Line::from(Span::styled(
                    part.to_string(),
                    Style::default().fg(palette.muted),
                )));
            }
        }
    }
}

/// `User` 变体：`> ` 行首 + `fg` 正文，续行对齐。
fn push_user_lines(out: &mut Vec<Line<'static>>, s: &str, palette: Palette) {
    for (i, part) in s.split('\n').enumerate() {
        let prefix = if i == 0 { "> " } else { "  " };
        out.push(Line::from(vec![
            Span::styled(prefix, Style::default().fg(palette.user)),
            Span::styled(part.to_string(), Style::default().fg(palette.fg)),
        ]));
    }
}

/// `Thinking` 变体：`/thinking off` 时不占行；缩进由 [`LineClass`] 决定。
fn push_thinking_lines(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptLine,
    s: &str,
    thinking_visible: bool,
    palette: Palette,
) {
    if !thinking_visible {
        return;
    }
    let style = Style::default()
        .fg(palette.muted)
        .add_modifier(Modifier::ITALIC);
    // 缩进由 `LineClass` 决定（唯一真相源）—— 工具在行动块内**多缩进**一级。
    let indent = " ".repeat(LineClass::of(item).indent(item));
    for (i, part) in s.split('\n').enumerate() {
        let prefix = if i == 0 {
            format!("{indent}⌁ ")
        } else {
            format!("{indent}  ")
        };
        out.push(Line::from(vec![
            Span::styled(prefix, style),
            Span::styled(part.to_string(), style),
        ]));
    }
}

/// `Tool` 变体：行动块行（含 `✓` / `✗` 末行标记）+ 失败时的结果首行。
#[allow(clippy::too_many_arguments)]
fn push_tool_lines(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptLine,
    name: &str,
    summary: &str,
    result: &Option<String>,
    success: bool,
    width: usize,
    palette: Palette,
) {
    let (mark, mark_style) = if success {
        ("✓", Style::default().fg(palette.ok))
    } else {
        ("✗", Style::default().fg(palette.fail))
    };
    // 行动块整体降色（`muted`），但 `✓` / `✗` 保留 `ok` / `fail` —— 那是语义信号，不属类别色。
    let action_style = Style::default().fg(palette.muted);
    let indent = " ".repeat(LineClass::of(item).indent(item));
    // 失败时要另起一行给结果首行 ⇒ 正文只准占 1 行（合计仍 ≤ [`TOOL_MAX_ROWS`]）。
    let show_result = !success && result.is_some();
    let max_rows = if show_result { 1 } else { TOOL_MAX_ROWS };
    // 行首与续行对齐位按**实际显示宽度**算：`⏺` 的宽度随 unicode-width 版本变化，硬编码列数会错位。
    let head_cols = display_width("⏺ ");
    let budget = width
        .saturating_sub(display_width(&indent) + head_cols + TOOL_MARK_GAP + display_width(mark))
        .max(1);
    // 工具名恒在首行，摘要跟随 —— 二者之间一个空格即可（末尾不留）。
    let text = if summary.is_empty() {
        name.to_string()
    } else {
        format!("{name} {summary}")
    };
    // 工具行**自己折行**⇒ 断点必须在折行**之前**插入；其余变体交给 `Paragraph`，断点在出口处统一补。
    let text = crate::breakpoints::with_cjk_breakpoints(&text);
    let rows = wrap_limited(&text, budget, max_rows);
    let last = rows.len().saturating_sub(1);
    // 工具名用 `code`（与行内码同色）区分层次；摘要与 `✓` / `✗` 的分色不变。
    let name_style = Style::default().fg(palette.code);
    let mut ni = 0usize;
    let name_chars: Vec<char> = name.chars().collect();
    for (i, row) in rows.into_iter().enumerate() {
        // 首行 `⏺ `，续行用等宽空白对齐 —— 缩进与续行对齐都不依赖制表符。
        let prefix = if i == 0 {
            format!("{indent}⏺ ")
        } else {
            format!("{indent}{}", " ".repeat(head_cols))
        };
        let mut spans = vec![Span::styled(prefix, action_style)];
        // 工具名是正文前缀，按字符序对齐消耗（折行会抽掉断点处空白，不能改用列号直接切）。
        let (head, tail) = split_name_prefix(&row, &name_chars, &mut ni);
        if !head.is_empty() {
            spans.push(Span::styled(head, name_style));
        }
        if !tail.is_empty() {
            spans.push(Span::styled(tail, action_style));
        }
        // 标记落在**末行**行尾：两行时它也跟着走，不会停在半截内容后。
        if i == last {
            spans.push(Span::raw(" ".repeat(TOOL_MARK_GAP)));
            spans.push(Span::styled(mark, mark_style));
        }
        out.push(Line::from(spans));
    }
    // 成功只给 ✓（结果默认不展开）；**失败**才显示结果首行 —— 「看不到任何结果」是真损失
    if show_result && let Some(body) = result {
        let first = body.lines().next().unwrap_or("");
        let prefix = format!("{indent}  └ ");
        let budget = width.saturating_sub(display_width(&prefix)).max(1);
        let note = tool_result_annotation(body);
        // 尾注放得下才画：宁可只丢尾注，也不挤掉结果首行。
        let text = if note.is_empty() || display_width(first) + display_width(&note) > budget {
            truncate_to_width(first, budget)
        } else {
            format!("{first}{note}")
        };
        out.push(Line::from(Span::styled(
            format!("{prefix}{text}"),
            Style::default().fg(palette.fail),
        )));
    }
}

/// 把一行正文拆成「工具名部分 / 其余」：`ni` 是已消耗的名字字符游标（跨行累计）；
/// 零宽断点不推进游标（它不占字符位）。名字用完后整行归后者。
fn split_name_prefix(row: &str, name_chars: &[char], ni: &mut usize) -> (String, String) {
    let mut head = String::new();
    let mut tail = String::new();
    for ch in row.chars() {
        if *ni < name_chars.len() && (name_chars[*ni] == ch || ch == '\u{200B}') {
            if name_chars[*ni] == ch {
                *ni += 1;
            }
            head.push(ch);
        } else {
            tail.push(ch);
        }
    }
    (head, tail)
}

/// 失败的工具结果行后注「共 N 行」（屏上只留首行时知道还有多少；`/copy` 只取 assistant 回复，故不引它）。
fn tool_result_annotation(body: &str) -> String {
    let n = body.lines().count();
    if n > 1 {
        format!(" …（共 {n} 行）")
    } else {
        String::new()
    }
}

/// `Error` 变体：`▌` 竖线（每行都有，续行才看得出哪块是报错）+ `Error: ` 行首 + `fg` 正文。
fn push_error_lines(out: &mut Vec<Line<'static>>, s: &str, palette: Palette) {
    let bar = Style::default().fg(palette.fail);
    for (i, part) in s.split('\n').enumerate() {
        let prefix = if i == 0 { "Error: " } else { "  " };
        out.push(Line::from(vec![
            Span::styled("▌", bar),
            Span::styled(prefix, bar),
            Span::styled(part.to_string(), Style::default().fg(palette.fg)),
        ]));
    }
}

/// `Summary` 行的两色：符号随 `stop` 取语义槽位，其余文字恒 `muted`。
///
/// 成功用 `ok`、取消与故障用 `fail`、到顶截止用 `warn`，与工具行的 `✓` / `✗` 同一套语言。
fn summary_styles(stop: &StopReason, palette: Palette) -> (Style, Style) {
    let sym = match stop {
        StopReason::Completed => palette.ok,
        StopReason::Cancelled | StopReason::Failed | StopReason::Truncated => palette.fail,
        StopReason::MaxRounds | StopReason::NoOutput => palette.warn,
        _ => palette.muted,
    };
    (Style::default().fg(sym), Style::default().fg(palette.muted))
}

/// `StopReason` → 摘要符号（`#[non_exhaustive]`，必须有 `_` 兜底）。
fn stop_symbol(stop: &StopReason) -> &'static str {
    match stop {
        StopReason::Completed => "✓",
        StopReason::MaxRounds => "⚠",
        StopReason::Cancelled => "✗",
        StopReason::Truncated => "✂",
        // 「空产出」不是错误也不是完成：用 ∅ 表示「回合结束了，但模型什么也没给出」。
        StopReason::NoOutput => "∅",
        // 故障（provider 侧）：与 ✗（取消）刻意区分 —— 取消是意图，故障要追查。
        StopReason::Failed => "!",
        _ => "?",
    }
}

/// `StopReason` → 稳定的数值键（供条目内容签名用；无 `Hash` 派生，故手工映射，未知变体一律落同一个键）。
pub(crate) fn stop_key(stop: &StopReason) -> u64 {
    match stop {
        StopReason::Completed => 1,
        StopReason::MaxRounds => 2,
        StopReason::Cancelled => 3,
        StopReason::Truncated => 4,
        StopReason::NoOutput => 5,
        StopReason::Failed => 6,
        _ => 0,
    }
}

/// `StopReason` → 摘要中的可读短标签（`#[non_exhaustive]` 的通配分支让新增变体显示为 `unknown`）。
fn stop_label(stop: &StopReason) -> &'static str {
    match stop {
        StopReason::Completed => "completed",
        StopReason::Cancelled => "cancelled",
        StopReason::MaxRounds => "max rounds",
        StopReason::Truncated => "truncated",
        StopReason::NoOutput => "no output",
        StopReason::Failed => "failed",
        _ => "unknown",
    }
}

/// 退出时写回主屏 scrollback 的**退出摘要**：**不打印对话内容**（回放会刷满主屏，重新看内容用 `--resume`），只给一行元信息 `model: … · ↑12.3k ↓4.5k · 3 轮 · 5m2s`（用量段仅在有读数时追加，`session: <id>` 由 `main` 写 stderr）。
pub(crate) fn exit_summary_lines(app: &App) -> Vec<String> {
    let view = &app.view;
    let mut segs = vec![view.model_label()];
    let has_reading = view.cache_tokens.is_some()
        || view.compaction_tokens.is_some()
        || view.total_input_tokens > 0
        || view.total_output_tokens > 0;
    if has_reading {
        segs.push(format!(
            "↑{} ↓{}",
            crate::format::format_tokens_or_dash(view.total_input_tokens),
            crate::format::format_tokens_or_dash(view.total_output_tokens),
        ));
    }
    if view.turn_count > 0 {
        segs.push(format!("{} 轮", view.turn_count));
    }
    segs.push(view.session_duration_str());
    vec![format!("model: {}", segs.join(" · "))]
}

/// transcript → **纯文本**逐行（按显示宽度 wrap）；**仅测试用**：视窗化渲染的等价性用例拿它比对留白行数。
#[cfg(test)]
pub(crate) fn transcript_plain_lines(app: &App, width: usize) -> Vec<String> {
    let width = width.max(1);
    // 与 TUI 路径同序：引言（第 0 块）在前，之后才是 transcript；测试开关对参考路径同样生效。
    let mut out: Vec<String> = if app.intro_lines(width as u16).is_empty() {
        Vec::new()
    } else {
        intro_text(app, width)
    };
    // 与 TUI 路径**同一套**留白规则（同一个 `gap_rows`），`prev_class` / `has_visible` 的推进方式也一致。
    let mut prev_class: Option<LineClass> = None;
    let mut has_visible = false;
    for item in &app.transcript {
        let gap = gap_rows(item, prev_class, has_visible, app.thinking_visible);
        if let TranscriptLine::Assistant(s) = item {
            // assistant 走 raw 路径（不经 md 渲染，退出后主屏留原始 markdown 源）；留白与缩进仍与 TUI 一致，故**先**落留白行、再落内容。
            out.extend(std::iter::repeat_n(String::new(), gap));
            out.extend(s.split('\n').map(str::to_string));
        } else {
            // 空白行必须在 `wrap_plain` **之前**落到 `out` 上（顺序必须是「先空行、后内容」）。
            out.extend(std::iter::repeat_n(String::new(), gap));
            let mut lines: Vec<Line<'static>> = Vec::new();
            push_non_assistant(&mut lines, item, width, app.thinking_visible, chrome(app));
            for line in &lines {
                out.extend(wrap_plain(&line.to_string(), width));
            }
        }
        // 与 TUI 路径**同一个**可见性判据 ⇒ 留白在两边必然一致。
        if is_visible(item, app.thinking_visible) {
            has_visible = true;
            prev_class = Some(LineClass::of(item));
        }
    }
    out
}

// ---- 显示宽度工具 ----

/// 一个字符串的**显示宽度**（CJK = 2 列，直接借 ratatui 的 unicode-width 口径）；`input.rs` 的视觉行移动必须用**同一个**口径。
pub(crate) fn display_width(s: &str) -> usize {
    Span::raw(s).width()
}

/// 按显示宽度截断到 `max` 列（超长补 `…`）；**契约**：`display_width(&result) <= max` 恒成立（含 `max == 0` 返回空串与「恰好等宽」不补省略号）。
fn truncate_to_width(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if display_width(s) <= max {
        return s.to_string();
    }
    let mut out = take_width(s, max.saturating_sub(1));
    out.push('…');
    out
}

/// 取前缀，直取到再加一个字符就超 `budget` 列为止（不补省略号）。
fn take_width(s: &str, budget: usize) -> String {
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = display_width(&ch.to_string());
        if w + cw > budget {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out
}

/// 按显示宽度贪心折行，**最多** `max_rows` 行，溢出部分在末行以 `…` 收尾（工具行用；优先在空格断行，单词超宽才硬断）。
fn wrap_limited(s: &str, width: usize, max_rows: usize) -> Vec<String> {
    let width = width.max(1);
    let max_rows = max_rows.max(1);
    let mut rows = wrap_words(s, width);
    if rows.len() <= max_rows {
        return rows;
    }
    rows.truncate(max_rows);
    if let Some(last) = rows.last_mut() {
        let mut kept = take_width(last, width.saturating_sub(1));
        kept.push('…');
        *last = kept;
    }
    rows
}

/// 按显示宽度折行：贪心装词，在**空格或零宽断点**处断，词本身超宽则按列硬断；**不**自行插断点（那是 [`crate::breakpoints::with_cjk_breakpoints`] 的职责）。
fn wrap_words(s: &str, width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for token in split_at_breaks(s) {
        let tw = display_width(token);
        if cur_w + tw <= width {
            cur.push_str(token);
            cur_w += tw;
            continue;
        }
        if !cur.is_empty() {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0;
            // 断行处的空格不带到下一行行首（行首空白既无信息又占列）。
            if token.trim_end().is_empty() {
                continue;
            }
        }
        if tw <= width {
            cur.push_str(token);
            cur_w = tw;
            continue;
        }
        // 词本身放不下一行：先把它硬断到当前行，剩下的继续累积。
        for ch in token.chars() {
            let cw = display_width(&ch.to_string());
            if cur_w + cw > width && !cur.is_empty() {
                rows.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            cur.push(ch);
            cur_w += cw;
        }
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

/// 按「空格或零宽断点」切词，分隔符跟随其前的片段（同 `split_inclusive`）；零宽断点留在片段尾部（宽 0，留在行首多余）。
fn split_at_breaks(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        if ch == ' ' || ch == '\u{200B}' {
            let end = i + ch.len_utf8();
            out.push(&s[start..end]);
            start = end;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// 按显示宽度贪心硬 wrap（仅供测试对照路径；不做断词）。
#[cfg(test)]
fn wrap_plain(s: &str, width: usize) -> Vec<String> {
    if s.is_empty() {
        return vec![String::new()];
    }
    let mut rows: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for ch in s.chars() {
        let cw = display_width(&ch.to_string());
        if cur_w + cw > width && !cur.is_empty() {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += cw;
    }
    rows.push(cur);
    rows
}

/// 输入区软换行：按显示宽度折成视觉行（`\n` 强制换行）并给出光标位置；渲染、高度与光标定位**共用**本函数（否则「画在一行、光标在另一行」）；末行正好填满时多折一个空行摆光标（看**内容**不看光标 ⇒ 行数稳定）。
fn wrap_input(text: &str, cursor: usize, width: usize) -> (Vec<String>, usize, usize) {
    let width = width.max(1);
    let mut rows: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    let mut cursor_pos: Option<(usize, usize)> = None;

    for (i, ch) in text.chars().enumerate() {
        if i == cursor {
            cursor_pos = Some((rows.len(), cur_w));
        }
        if ch == '\n' {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0;
            continue;
        }
        let cw = display_width(&ch.to_string());
        if cur_w + cw > width && !cur.is_empty() {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0;
            if i == cursor {
                cursor_pos = Some((rows.len(), 0));
            }
        }
        cur.push(ch);
        cur_w += cw;
    }

    // 光标在缓冲末尾时循环没机会记 —— 补记到当前行尾（下一行即待 push 的 `cur`）。
    let (mut row, mut col) = cursor_pos.unwrap_or((rows.len(), cur_w));
    let last_w = cur_w;
    rows.push(cur);

    // 末行正好填满 ⇒ 内容就多占一个空行给光标（**与光标在哪无关**，否则高度会随光标跳、整屏被顶一下）。
    if last_w >= width {
        rows.push(String::new());
    }
    // 光标落在「填满一行的行尾」：它坐在那个空行的行首，列不越界。
    if col >= width {
        row += 1;
        col = 0;
    }
    (rows, row, col)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeKind;
    use crate::view::{CodingView, GoalView, TodoLine};
    use ratatui::Terminal;
    use ratatui::backend::Backend;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::{Buffer, CellWidth};
    use std::time::Duration;
    use ys_core::ToolCallId;
    use ys_event::AgentEvent;
    use ys_protocol::{Envelope, Source};

    /// 测试辅助：把一个 agent 事件包成信封（`draw` 侧不关心来源与序号）。
    fn ev(event: AgentEvent) -> Envelope {
        Envelope::new(Source::agent(), 1, event)
    }

    /// 测试用 `App`：**关掉引言**（它会把「首条贴顶 / 留白行数」等断言整体平移）。
    fn app_with(view: CodingView) -> App {
        let mut app = App::new(view);
        // 状态行不再有钟点段 ⇒ 剥段断言不依赖「跑测试时机器的时区与时刻」。
        app.show_intro = false;
        // 默认开着会让位 30 列，与下文「内区宽 == 终端宽」的断言冲突：开态用例走 `app_with_panel`。
        app.panel_visible = false;
        app
    }

    /// 带引言的 `App`（生产形态）—— 只给 `intro_*` 系列用例用。
    fn app_with_intro(view: CodingView) -> App {
        let mut app = app_with(view);
        app.show_intro = true;
        app
    }

    // ── CJK 断点（`breakpoints.rs` 的渲染层守卫） ──────────────────────────

    /// 渲染出的字符行里，`buf` 每行**实际占用**的列数（末个非空白格的位置 + 其宽度）。
    fn row_used_cols(row: &[ratatui::buffer::Cell]) -> usize {
        let mut last = 0;
        for (i, c) in row.iter().enumerate() {
            if c.symbol().trim().is_empty() {
                continue;
            }
            last = i + display_width(c.symbol());
        }
        last
    }

    /// Chat 区内**内容行**的实际占用列数（跳过标题行、下方空白、Input 边框）。
    fn content_row_widths(app: &mut App, w: u16) -> Vec<usize> {
        let backend = TestBackend::new(w, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let bw = buf.area().width as usize;
        let mut out = Vec::new();
        for (i, row) in buf.content().chunks(bw).enumerate() {
            if i == 0 {
                continue; // Chat 标题行
            }
            let text: String = row.iter().map(|c| c.symbol()).collect();
            let text = text.trim_end();
            if text.starts_with('╭') || text.starts_with('│') || text.starts_with('╰') {
                break; // Input 边框：Chat 区到此为止
            }
            if text.is_empty() {
                continue;
            }
            out.push(row_used_cols(row));
        }
        out
    }

    /// 一段足够长的中文（无空格 ⇒ 断词器找不到断点）。
    const CJK_LONG: &str = "这个函数的职责是把事件发到信道里它先试同步快路径满了就把事件缓冲进溢出区然后再继续补充一些内容以便跨行";

    /// **非 assistant 变体也要能断行**（断言口径是首行必须占到足够宽，而非行数等于某个数）。
    #[test]
    fn every_variant_breaks_cjk_without_orphan_prefix() {
        let variants: Vec<(&str, TranscriptLine)> = vec![
            ("User", TranscriptLine::User(CJK_LONG.into())),
            ("Thinking", TranscriptLine::Thinking(CJK_LONG.into())),
            ("Error", TranscriptLine::Error(CJK_LONG.into())),
            (
                "Tool",
                TranscriptLine::Tool {
                    id: ToolCallId("c1".into()),
                    name: "bash".into(),
                    summary: CJK_LONG.into(),
                    result: None,
                    success: true,
                },
            ),
        ];
        for w in [60u16, 80, 100] {
            for (label, item) in &variants {
                let mut app = app_with(CodingView::for_test());
                app.thinking_visible = true;
                app.transcript.push(item.clone());
                let widths = content_row_widths(&mut app, w);
                assert!(
                    widths.len() >= 2,
                    "{label} @ w={w}：前提是这段中文要跨行，实际只有 {} 行",
                    widths.len()
                );
                let first = widths[0];
                // 门槛取满宽的 60%：够宽以排除「只剩前缀」，又不要求恰好填满（末字是宽字符时可能留 1 列）。
                assert!(
                    first * 10 >= (w as usize) * 6,
                    "{label} @ w={w}：首行只占 {first} 列就换行了（满 {w}）——\
                     中文被当成一个词、整体被推到下一行。各行占用 {widths:?}"
                );
            }
        }
    }

    /// 断点**不进入屏幕内容**、**不改变可见字形**：去掉空白后屏幕上的可见字符必须**恰好等于**源文本（比只查 U+200B 更强）。
    #[test]
    fn breakpoints_never_reach_the_screen() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User(CJK_LONG.into()));
        let rows = rows_of(&mut app, 60, 30);
        let joined = rows.join("\n");
        assert!(
            !joined.contains('\u{200B}'),
            "零宽断点不得出现在屏幕上：{joined:?}"
        );

        // 只看 Chat 区，去掉全部空白后比对（`rows_of` 按字符拼接，宽字符的续格是空格）。
        let body: String = rows
            .iter()
            .skip(1)
            .take_while(|r| !r.starts_with('╭'))
            .flat_map(|r| r.chars())
            .filter(|c| !c.is_whitespace())
            .collect();
        // 用户行带 `> ` 前缀，去掉它再比。
        let visible = body.trim_start_matches('>');
        assert_eq!(
            visible, CJK_LONG,
            "屏幕上的可见字符必须恰好等于源文本（断点只能是零宽且不落屏）"
        );
    }

    /// 纯 ASCII 内容**逐字不变** —— 断点是加法，不得改写原有文本。
    #[test]
    fn ascii_content_is_untouched() {
        let src = "bash cargo test --workspace --all-features";
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "bash".into(),
            summary: src.into(),
            result: None,
            success: true,
        });
        let rows = rows_of(&mut app, 100, 30);
        let joined = rows.join("\n");
        assert!(joined.contains(src), "ASCII 摘要必须原样出现：{joined}");
        assert!(!joined.contains('\u{200B}'), "ASCII 不该产生断点");
    }

    /// 断点后**折行仍与滚动数学一致**：`layout.rs` 的视窗切片依赖「整段折行 == 逐行折行之和」，断点改变了折行位置就必须重验。
    #[test]
    fn cjk_breakpoints_keep_line_count_consistent() {
        let src = CJK_LONG;
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User(src.into()));
        for w in [40u16, 60, 80, 100] {
            let rows = rows_of(&mut app, w, 30);
            let inner_w = crate::draw::chat_viewport(&app, w, 30).0;
            let total = crate::wrap::total_rows(
                &build_text(&app, inner_w as usize, Instant::now()).lines,
                inner_w,
            );
            // 实际画出来的非空行数不得超过 line_count（超出即说明两者口径分叉）。
            let painted = rows
                .iter()
                .skip(1)
                .take_while(|r| !r.starts_with('╭'))
                .filter(|r| !r.trim().is_empty())
                .count();
            assert!(
                painted <= total,
                "w={w}：画了 {painted} 行，但 line_count 只报 {total} —— 折行口径分叉，滚动会错位"
            );
        }
    }

    /// 渲染成「按行」的字符画（行尾裁剪便于断言）。
    fn rows_of(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let width = buffer.area().width as usize;
        buffer
            .content()
            .chunks(width)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect()
    }

    fn flat(app: &mut App, w: u16, h: u16) -> String {
        rows_of(app, w, h).concat()
    }

    /// **视窗化渲染 ≡ 整段渲染**（逐行相同，含多宽度、多滚动位置、thinking 开关、空 transcript）。
    #[test]
    fn test_windowed_render_matches_full_render() {
        for (w, h) in [(40u16, 20u16), (80, 30), (120, 40)] {
            for thinking_visible in [false, true] {
                let mut app = app_with(CodingView::for_test());
                app.thinking_visible = thinking_visible;
                app.transcript
                    .push(TranscriptLine::User("问题：这段代码怎么读？".into()));
                app.transcript.push(TranscriptLine::Assistant(
                    "# 标题\n\n这是 **粗体** 与 `code` 的一段中文正文。\n\n- 要点一\n- 要点二\n\n```rust\nfn main() { println!(\"hi\"); }\n```\n".into(),
                ));
                app.transcript
                    .push(TranscriptLine::Thinking("先想想再答。".into()));
                app.transcript.push(TranscriptLine::User("继续".into()));
                app.transcript.push(TranscriptLine::Assistant(
                    "| 名称 | 值 |\n| -- | -- |\n| 中文 | 数字 |\n".into(),
                ));

                let chat = chat_area(&app, Rect::new(0, 0, w, h));
                let inner = chat_block().inner(chat);
                let inner_w = inner.width.max(1);
                let inner_h = inner.height as usize;
                let total = crate::wrap::total_rows(
                    &build_text(&app, inner_w as usize, Instant::now()).lines,
                    inner_w,
                );
                let max_scroll = total.saturating_sub(inner_h);

                // 逐个滚动位置比对（贴底 + 中间 + 顶）。
                let offsets: Vec<usize> = (0..=max_scroll.min(6))
                    .chain([max_scroll / 2, max_scroll])
                    .filter(|&o| o <= max_scroll)
                    .collect();
                for offset in offsets {
                    app.follow = false;
                    app.scroll_offset = offset;
                    let windowed = chat_inner_rows(&rows_of(&mut app, w, h), &app, w, h);
                    let full = chat_rows_full(&app, w, h, total.saturating_sub(inner_h + offset));
                    assert_eq!(
                        windowed, full,
                        "w={w} h={h} thinking={thinking_visible} offset={offset}：视窗渲染与整段渲染必须逐行相同"
                    );
                }
            }
        }
    }

    /// 视窗**有界**：送进 `Paragraph` 的行数 ≤ 视窗高度 + 1（不依赖计时的结构性断言）。
    #[test]
    fn test_window_is_bounded_by_viewport() {
        let mut app = app_with(CodingView::for_test());
        for i in 0..500 {
            app.transcript.push(TranscriptLine::Assistant(
                format!("第 {i} 条回答。").repeat(20),
            ));
        }
        let (w, h) = (100u16, 40u16);
        let now = Instant::now();
        let state = app.sync_scroll_state(w, h, now);
        assert!(state.max_scroll > 100, "前置：内容远长于一屏");

        // 取若干个滚动位置，每次视窗的行数都必须有界。
        for offset in [0usize, 1, 50, state.max_scroll / 2, state.max_scroll] {
            app.follow = false;
            app.scroll_offset = offset;
            let inner_h = chat_block()
                .inner(chat_area(&app, Rect::new(0, 0, w, h)))
                .height as usize;
            let window = app
                .layout
                .borrow()
                .window(state.max_scroll.saturating_sub(offset), inner_h);
            assert!(
                window.lines.len() <= inner_h + 1,
                "offset={offset}：视窗行数 {} 超过视窗高度 {inner_h} + 1",
                window.lines.len()
            );
        }
    }

    /// Chat 内区的行（从整屏字符画里裁出来）。
    fn chat_inner_rows(rows: &[String], app: &App, w: u16, h: u16) -> Vec<String> {
        let chat = chat_area(app, Rect::new(0, 0, w, h));
        let inner = chat_block().inner(chat);
        (inner.y..inner.bottom())
            .map(|y| rows[y as usize].clone())
            .collect()
    }

    /// **整段渲染**参考路径：整份 transcript 折一遍再按 `top_row` 滚（只渲 Chat 内区）。
    fn chat_rows_full(app: &App, w: u16, h: u16, top_row: usize) -> Vec<String> {
        let chat = chat_area(app, Rect::new(0, 0, w, h));
        let inner = chat_block().inner(chat);
        let inner_w = inner.width.max(1);
        let text = build_text(app, inner_w as usize, Instant::now());
        let backend = TestBackend::new(inner.width, inner.height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let rows = crate::wrap::window_rows(
                    &text.lines,
                    inner.width.max(1),
                    top_row,
                    inner.height as usize,
                );
                let para = Paragraph::new(Text::from(rows));
                f.render_widget(para, f.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let width = buffer.area().width as usize;
        buffer
            .content()
            .chunks(width)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect()
    }

    /// 把 `Text` 整幅画到 `height` 高（不 scroll），返回逐行字符串。
    fn render_rows(text: Text<'static>, width: u16, height: usize) -> Vec<String> {
        let backend = TestBackend::new(width, height.max(1).min(u16::MAX as usize) as u16);
        let mut terminal = Terminal::new(backend).unwrap();
        let rows = crate::wrap::window_rows(&text.lines, width, 0, height);
        terminal
            .draw(|f| f.render_widget(Paragraph::new(Text::from(rows)), f.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect())
            .collect()
    }

    /// 每行**实际占用列数**（末个非空白格的位置 + 其宽度）—— 与具体文案无关。
    fn row_used_widths(rows: &[String]) -> Vec<usize> {
        rows.iter()
            .map(|r| {
                let mut last = 0;
                for (i, ch) in r.chars().enumerate() {
                    if ch.is_whitespace() {
                        continue;
                    }
                    last = i + if (ch as u32) >= 0x1100 { 2 } else { 1 };
                }
                last
            })
            .collect()
    }

    /// **折行必须填满，且滚动不得让它错位**（按「每行占用列数」比对，因此与文案无关）。
    #[test]
    fn wrapped_rows_stay_full_and_stable_across_scroll() {
        // 长中英混排、段内无空格 —— 断点缺失时首行只剩几个字的典型形态。
        let body = "这个函数的实现位于 crates/ys-tool/src/lib.rs 里，它是 Tool trait 上的默认方法，\
                    返回 false 表示该工具不具备并发安全性，需要串行执行才能保证正确性。\
                    另外它还会在参数校验失败时提前返回，调用方必须检查返回值。";
        for (w, h) in [(80u16, 24u16), (100, 24)] {
            let chat = chat_block().inner(chat_area(
                &app_with(CodingView::for_test()),
                Rect::new(0, 0, w, h),
            ));
            let inner_w = chat.width.max(1);
            let inner_h = chat.height as usize;

            let mut app = app_with(CodingView::for_test());
            app.transcript
                .push(TranscriptLine::User("读一下这个工具".into()));
            app.transcript.push(TranscriptLine::Assistant(body.into()));
            app.transcript.push(TranscriptLine::Assistant(body.into()));

            // 参考：整幅画到自然高度（不 scroll）。
            let text = build_text(&app, inner_w as usize, Instant::now());
            let total = crate::wrap::total_rows(&text.lines, inner_w);
            let full = render_rows(text, inner_w, total);
            let full_widths = row_used_widths(&full);

            // ① 折出来的行必须填满九成宽；「本行不满但后面还有内容」才是症状（用「同一文本单独作为仅一条 assistant 渲染」定位）。
            let solo = {
                let mut a = app_with(CodingView::for_test());
                a.transcript.push(TranscriptLine::Assistant(body.into()));
                let t = build_text(&a, inner_w as usize, Instant::now());
                let n = crate::wrap::total_rows(&t.lines, inner_w);
                render_rows(t, inner_w, n)
            };
            let solo_widths = row_used_widths(&solo);
            for (k, used) in solo_widths.iter().enumerate().take(solo_widths.len() - 1) {
                assert!(
                    used * 10 >= inner_w as usize * 9,
                    "w={w} 单条正文第 {k} 行只有 {used} 列 / {inner_w} 列，\
                     折行未填满（CJK 断点缺失的症状）：{:?}",
                    solo[k]
                );
            }

            // ② 每个滚动位置：视窗的行宽分布 == 整段对应区间。
            let max_scroll = total.saturating_sub(inner_h);
            for top in 0..=max_scroll {
                app.follow = false;
                app.scroll_offset = max_scroll - top;
                let got = chat_inner_rows(&rows_of(&mut app, w, h), &app, w, h);
                let got_widths = row_used_widths(&got);
                let mut want: Vec<usize> = full_widths
                    .iter()
                    .skip(top)
                    .take(inner_h)
                    .cloned()
                    .collect();
                // 内容不足一屏时，视窗下方是空白行。
                want.resize(inner_h, 0);
                assert_eq!(
                    got_widths, want,
                    "w={w} h={h} top={top}：行宽分布漂移 ⇒ 滚动后文字错位。\
                     视窗 {got_widths:?} vs 整段 {want:?}"
                );
            }
        }
    }

    #[test]
    fn test_three_panes_present_with_status_at_bottom() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("hello".into()));
        app.transcript
            .push(TranscriptLine::Assistant("hi there".into()));

        let rows = rows_of(&mut app, 120, 40);
        assert_eq!(rows.len(), 40);
        assert!(rows[0].contains(" Chat "), "Chat 标题应在最顶：{}", rows[0]);
        // 1 行输入 → 输入区高 3，位于 y=36..39，状态行占 y=39
        assert!(
            rows[36].contains(" Input "),
            "Input 标题应在 y=36：{}",
            rows[36]
        );
        assert!(
            rows[39].contains("deepseek-chat"),
            "Status 必须在最底一行：{}",
            rows[39]
        );
    }

    #[test]
    fn test_status_stays_at_bottom_when_transcript_scrolls() {
        let mut app = app_with(CodingView::for_test());
        for i in 0..50 {
            app.transcript
                .push(TranscriptLine::User(format!("msg-{i}")));
        }
        app.follow = false;
        app.scroll_offset = 3;
        let rows = rows_of(&mut app, 120, 40);
        assert!(
            rows[39].contains("deepseek-chat"),
            "Status 不随 Chat 滚动移动：{}",
            rows[39]
        );
    }

    /// 核心回归：assistant 长文本**真 wrap**，尾部内容不被截断。
    #[test]
    fn test_long_assistant_text_wraps_and_tail_is_visible() {
        let mut app = app_with(CodingView::for_test());
        let long = format!("{}TAILMARK", "lorem ipsum ".repeat(40));
        app.transcript.push(TranscriptLine::Assistant(long));

        let text = flat(&mut app, 120, 40);
        assert!(
            text.contains("TAILMARK"),
            "长文本 wrap 后尾部必须可见（follow 贴底）"
        );
    }

    /// wrap 行数必须参与滚动，且滚动单位是**视觉行**（不是 transcript 条数）；几何从 `chat_block().inner(chat_area(...))` 推导，不写硬编码魔法数字。
    #[test]
    fn test_scroll_uses_wrapped_rows_not_transcript_entries() {
        const W: u16 = 40;
        const H: u16 = 40;

        let probe = app_with(CodingView::for_test());
        assert_eq!(input_height(&probe, W), 3, "推导前提：空输入占 3 行");

        // 从布局推：避免硬编码「h-3-1-1」这类随 spacing / 边框策略变化的魔法数字。
        let chat = chat_area(&probe, Rect::new(0, 0, W, H));
        let inner = chat_block().inner(chat);
        let inner_w = inner.width as usize;
        let inner_h = inner.height as usize;
        assert_eq!(inner_w, 40, "推导前提：无左右竖线 ⇒ w=40");
        // 内区高 = Chat 区高 − 顶边框 − 输入间距（**不是**终端总高减常数）。
        assert_eq!(
            inner_h,
            chat.height as usize - 1 - INPUT_GAP_ROWS as usize,
            "内区高 = Chat 区高({}) − 顶边框 − 间距({INPUT_GAP_ROWS})",
            chat.height
        );
        assert_eq!(
            inner_h, 34,
            "H=40 时 = 40 − 3(输入) − 1(状态) − 1(顶边框) − 1(间距)"
        );

        // 3 个数据点：恰好铺满（不可滚）、多 1 行、多 6 行
        for (n, expected) in [
            (inner_w * inner_h, 0usize),
            (inner_w * inner_h + 1, 1),
            (inner_w * (inner_h + 6), 6),
        ] {
            let mut a = app_with(CodingView::for_test());
            a.transcript.push(TranscriptLine::Assistant("x".repeat(n)));
            let got = max_scroll_offset(&mut a, W, H);
            assert_eq!(
                got,
                n.div_ceil(inner_w) - inner_h,
                "N={n}：{} 视觉行 - {inner_h} 可见行",
                n.div_ceil(inner_w)
            );
            assert_eq!(got, expected, "N={n}");
        }

        // 滚动真的改变可见内容，且 Status 行不随 Chat 滚动移动
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Assistant(
            "x".repeat(inner_w * (inner_h + 6)),
        ));
        let max = max_scroll_offset(&mut app, W, H);
        assert_eq!(max, 6);
        app.follow = false;
        app.scroll_offset = max;
        let top = rows_of(&mut app, W, H);
        assert!(
            top[H as usize - 1].contains("deepseek-chat"),
            "Status 行仍在（Chat 滚动不影响布局）"
        );
    }

    /// Chat 末行与 Input 顶边框之间必须有 [`INPUT_GAP_ROWS`] 行**空行**（不是横线：Input 自带边框，且横线会被拷进复制内容）。
    #[test]
    fn test_chat_has_one_row_gap_before_input() {
        const W: u16 = 40;
        const H: u16 = 40;
        // 铺满一屏以上：`follow` 靠滚动实现，内容不足一屏时末行反而是空的。
        let mut app = full_chat_app();

        let chat = chat_area(&app, Rect::new(0, 0, W, H));
        let inner = chat_block().inner(chat);
        // Chat 内区末行 = inner.y + inner.height - 1；其下 INPUT_GAP_ROWS 行是间距
        let chat_inner_bottom = inner.y as usize + inner.height as usize - 1;
        let gap_first = inner.y as usize + inner.height as usize;
        let input_top = gap_first + INPUT_GAP_ROWS as usize;

        let rows = rows_of(&mut app, W, H);
        // 末行内容必须可见 —— 间距不得把 Chat 的最后一行吃成空行
        assert!(
            rows[chat_inner_bottom].contains("CHATMARK-39"),
            "Chat 末行应显示最后一条记录（贴底）：{:?}",
            rows[chat_inner_bottom]
        );
        // 间距行必须是空白：既不是内容，也不是横线
        for (i, row) in rows[gap_first..input_top].iter().enumerate() {
            assert!(
                row.trim().is_empty(),
                "间距行 y={} 必须为空：{row:?}",
                gap_first + i
            );
        }
        // 间距之下才是 Input 顶边框（带 `Input` 标题）
        assert!(
            rows[input_top].contains("Input"),
            "Input 顶边框应在间距之后：{:?}",
            rows[input_top]
        );
    }

    /// 留白契约：问答边界（`User` 之前）与块边界（类别变化时）**叠加**，相邻两条 `User` 之间同样留白。
    #[test]
    fn test_user_gap_rows_before_each_user_but_not_the_first() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("q1".into()));
        app.transcript.push(TranscriptLine::Assistant("a1".into()));
        app.transcript.push(TranscriptLine::User("q2".into()));
        app.transcript.push(TranscriptLine::User("q3".into()));

        let lines = transcript_plain_lines(&app, 80);
        assert_eq!(
            lines,
            vec!["> q1", "", "a1", "", "", "", "> q2", "", "", "> q3"],
            "q1 首条不留白；q2 前 3 行（块边界 1 + 问答 2）；q3 前 2 行（同类，仅问答边界）"
        );
    }

    /// 空白行必须计入**滚动数学**：20 条用户行 + 19 处 × [`USER_GAP_ROWS`] = 58 视觉行。
    #[test]
    fn test_user_gap_is_counted_in_scroll_math() {
        const W: u16 = 40;
        const H: u16 = 40;
        let mut app = app_with(CodingView::for_test());
        for i in 0..20 {
            app.transcript
                .push(TranscriptLine::User(format!("m{i:02}")));
        }

        let chat = chat_area(&app, Rect::new(0, 0, W, H));
        let inner = chat_block().inner(chat);
        assert_eq!(inner.height as usize, 34, "推导前提：内区高");

        // 20 条用户行 + 19 处 × 2 行空白 = 58 视觉行。**写死 58**（算式会跟着常量一起变成 0 = 0）。
        assert_eq!(
            max_scroll_offset(&mut app, W, H),
            58 - inner.height as usize,
            "滚动上限必须含空白行（不含则为 0：20 − 34）"
        );
    }

    /// 屏上形状：第 2 条用户行上方空 3 行（= 块边界 1 + 问答边界 2，两规则叠加）。
    #[test]
    fn test_rendered_screen_shows_blank_rows_above_second_user_line() {
        const W: u16 = 40;
        // 内容高 7 行 + Chat 边框与底部留白 ⇒ 内区需 ≥ 7 行，否则 `follow` 贴底会把 `> q1` 滚出视野。
        const H: u16 = 16;
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("q1".into()));
        app.transcript.push(TranscriptLine::Assistant("a1".into()));
        app.transcript.push(TranscriptLine::User("q2".into()));

        let chat = chat_area(&app, Rect::new(0, 0, W, H));
        let inner = chat_block().inner(chat);
        let rows = rows_of(&mut app, W, H);

        assert!(
            rows[inner.y as usize].contains("> q1"),
            "首条贴顶不留白：{:?}",
            rows[inner.y as usize]
        );
        // 从 `a1` 所在行往下数：紧邻 3 行必须空白（块边界 + 问答边界），第 4 行才是新的用户行。
        let a1 = rows
            .iter()
            .position(|r| r.contains("a1"))
            .expect("assistant 行应可见");
        let gap = USER_GAP_ROWS + BLOCK_GAP_ROWS;
        for (i, row) in rows[a1 + 1..a1 + 1 + gap].iter().enumerate() {
            assert!(row.trim().is_empty(), "第 {} 行空白被占：{row:?}", i + 1);
        }
        assert!(
            rows[a1 + 1 + gap].contains("> q2"),
            "第 2 条用户行应在 {gap} 行空白之后：{:?}",
            rows[a1 + 1 + gap]
        );
    }

    /// 短摘要：一行搞定，结果不展开（成功只给 ✓）。
    #[test]
    fn test_tool_call_renders_one_line_and_hides_success_result() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "read".into(),
            summary: "src/x.rs".into(),
            result: Some("SECRET_BODY".into()),
            success: true,
        });
        let rows = rows_of(&mut app, 120, 40);
        let joined = rows.join("\n");
        assert!(joined.contains("⏺ read src/x.rs"), "{joined}");
        assert!(joined.contains("✓"), "成功给 ✓");
        assert!(
            !joined.contains("SECRET_BODY"),
            "成功时结果默认不展开：{joined}"
        );
    }

    /// 工具行**占满可用宽度**：宽屏下看到远多于摘要护栏的内容，仍是一行。
    #[test]
    fn test_tool_call_uses_available_width() {
        let mut app = app_with(CodingView::for_test());
        let long = "src/very/long/path/to/some/deeply/nested/module/file.rs";
        assert!(long.chars().count() > 40, "前提：长于旧的硬上限");
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "read".into(),
            summary: long.into(),
            result: None,
            success: true,
        });
        let rows = rows_of(&mut app, 120, 40);
        let tool: Vec<&String> = rows.iter().filter(|r| r.contains('⏺')).collect();
        assert_eq!(tool.len(), 1, "短于宽度时只占一行：{rows:?}");
        assert!(
            tool[0].contains(long),
            "宽屏下应完整显示摘要：{:?}",
            tool[0]
        );
        assert!(display_width(tool[0]) <= 120, "不得超出行宽：{:?}", tool[0]);
    }

    /// 超长摘要：**最多两行**，第二行以 `…` 收尾，`✓` 跟着落在末行。
    #[test]
    fn test_tool_call_wraps_to_at_most_two_lines() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "bash".into(),
            summary: "cargo test --workspace --all-features --no-fail-fast -- --nocapture "
                .repeat(6),
            result: None,
            success: true,
        });
        let rows = rows_of(&mut app, 60, 40);
        let tool: Vec<&String> = rows
            .iter()
            .filter(|r| r.contains('⏺') || r.contains('✓'))
            .collect();
        assert_eq!(tool.len(), TOOL_MAX_ROWS, "最多两行：{rows:?}");
        let last = tool.last().unwrap();
        assert!(last.contains('✓'), "标记落在末行：{last:?}");
        assert!(last.contains('…'), "被截断的末行补省略号：{last:?}");
        for row in &tool {
            assert!(display_width(row) <= 60, "折行后每行仍不超宽：{row:?}");
        }
    }

    /// 失败时：正文只占 1 行（给结果首行留位），合计仍 ≤ [`TOOL_MAX_ROWS`]。
    #[test]
    fn test_failed_tool_wraps_to_one_line_plus_result() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "bash".into(),
            summary: "cargo test --workspace --all-features --no-fail-fast ".repeat(4),
            result: Some("error: could not compile".into()),
            success: false,
        });
        let rows = rows_of(&mut app, 60, 40);
        // 只数**内容行**：`└` 也出现在 Input 边框上，故按行首缩进分辨。
        let tool: Vec<&String> = rows
            .iter()
            .filter(|r| r.contains('⏺') || r.trim_start().starts_with("└ "))
            .collect();
        assert_eq!(tool.len(), TOOL_MAX_ROWS, "摘要 1 行 + 结果 1 行：{rows:?}");
        assert!(tool[0].contains('✗'), "标记在摘要行：{:?}", tool[0]);
        assert!(
            tool[1].contains("└ error: could not compile"),
            "结果首行：{:?}",
            tool[1]
        );
    }

    /// 摘要里的换行被抹平 —— 一条工具调用不能占掉多行。
    #[test]
    fn test_tool_summary_has_no_embedded_newlines() {
        let s = crate::transcript::summarize_tool_args(
            "bash",
            &serde_json::json!({ "command": "line1\nline2\tline3" }),
        );
        assert_eq!(s, "line1 line2 line3");
    }

    #[test]
    fn test_failed_tool_shows_first_result_line() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "bash".into(),
            summary: "ls".into(),
            result: Some("line1\nline2-should-not-show".into()),
            success: false,
        });
        let joined = rows_of(&mut app, 120, 40).join("\n");
        assert!(joined.contains("✗"), "失败给 ✗：{joined}");
        assert!(joined.contains("└ line1"), "失败显示结果首行：{joined}");
        assert!(
            !joined.contains("line2-should-not-show"),
            "只显示首行：{joined}"
        );
    }

    /// 行动块与正文块的**块边界**留白：类变 ⇒ 1 行，`Action` → `Action`（思考 → 工具）同类 ⇒ 0 行。
    #[test]
    fn test_block_gap_only_between_different_classes() {
        let mut app = app_with(CodingView::for_test());
        // `for_test` 默认隐藏思考（ADR-0025）⇒ 本用例需显式开启，否则看不到思考行。
        app.thinking_visible = true;
        app.transcript.push(TranscriptLine::User("q1".into()));
        app.transcript.push(TranscriptLine::Thinking("思考".into()));
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "read".into(),
            summary: "src/x.rs".into(),
            result: None,
            success: true,
        });
        app.transcript.push(TranscriptLine::Assistant("a1".into()));

        let lines = transcript_plain_lines(&app, 80);
        // 思考与工具**之间无空行**（同一行动块）。
        let think = lines
            .iter()
            .position(|l| l.contains("思考"))
            .expect("思考行应可见");
        let tool = lines
            .iter()
            .position(|l| l.contains("⏺ read"))
            .expect("工具行应可见");
        assert_eq!(tool, think + 1, "思考与工具同属行动块，不留白：{lines:?}");
        // 工具与正文**之间**留 1 行块边界。
        let body = lines
            .iter()
            .position(|l| l.contains("a1"))
            .expect("正文行应可见");
        assert_eq!(body, tool + 2, "工具 → 正文：1 行块边界：{lines:?}");
    }

    /// 行动块的**缩进**：思考缩进 2 格、工具 4 格（用**空格**而非制表符）。
    #[test]
    fn test_action_block_indent_levels() {
        let mut app = app_with(CodingView::for_test());
        app.thinking_visible = true;
        app.transcript.push(TranscriptLine::Thinking("思考".into()));
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "read".into(),
            summary: "src/x.rs".into(),
            result: None,
            success: true,
        });

        let lines = transcript_plain_lines(&app, 80);
        let think = &lines[0];
        let tool = &lines[1];
        assert!(
            think.starts_with(&" ".repeat(ACTION_INDENT)),
            "思考缩进 {ACTION_INDENT} 格：{think:?}"
        );
        assert!(
            tool.starts_with(&" ".repeat(ACTION_INDENT + ACTION_TOOL_INDENT)),
            "工具缩进 {} 格：{tool:?}",
            ACTION_INDENT + ACTION_TOOL_INDENT
        );
        // 缩进用空格 —— 断言不含制表符。
        assert!(
            !think.contains('\t') && !tool.contains('\t'),
            "缩进不得用制表符"
        );
    }

    /// 两条渲染路径的**留白行数必须一致**（不比较内容：assistant 在对照路径走 raw、TUI 走 md 渲染）。
    #[test]
    fn test_both_render_paths_agree_on_gap_rows() {
        let mut app = app_with(CodingView::for_test());
        app.thinking_visible = true;
        app.transcript.push(TranscriptLine::User("q1".into()));
        app.transcript.push(TranscriptLine::Thinking("思考".into()));
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "read".into(),
            summary: "src/x.rs".into(),
            result: None,
            success: true,
        });
        app.transcript.push(TranscriptLine::Assistant("a1".into()));
        app.transcript.push(TranscriptLine::User("q2".into()));

        let plain = transcript_plain_lines(&app, 80);
        let tui = build_text_with(&app, 80, true, Instant::now());
        // `build_text_with` 的行**已是** wrap 后的视觉行，**不得**再乘一次折行系数。
        assert_eq!(
            plain.len(),
            tui.lines.len(),
            "两条路径行数应一致：plain={} tui={}",
            plain.len(),
            tui.lines.len()
        );
    }

    /// 隐藏的思考**不推进**块边界、也**不留下孤立空行**：形状为 `> q1` / 空（块边界 1）/ `a1`。
    #[test]
    fn test_hidden_thinking_does_not_shift_block_boundary() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("q1".into()));
        app.transcript.push(TranscriptLine::Thinking("思考".into()));
        app.transcript.push(TranscriptLine::Assistant("a1".into()));

        let hidden = transcript_plain_lines(&app, 80);
        assert!(
            !hidden.iter().any(|l| l.contains("思考")),
            "思考隐藏时不应产出：{hidden:?}"
        );
        // `User` →（隐藏）→ `Assistant`：不同类 ⇒ 恰好 1 行块边界；隐藏的思考不额外制造块边界，也不留下自己的空行。
        assert_eq!(
            hidden,
            vec!["> q1", "", "a1"],
            "隐藏思考不应留下孤立空行、也不应多切一块：{hidden:?}"
        );
    }

    /// `Summary` 行套主题色：符号随 `stop` 取语义槽位，正文取 `muted` —— 不得落入终端默认色。
    #[test]
    fn summary_line_uses_theme_slots() {
        let p = ThemeKind::default().palette();
        let cases = [
            (StopReason::Completed, p.ok),
            (StopReason::Cancelled, p.fail),
            (StopReason::Failed, p.fail),
            (StopReason::MaxRounds, p.warn),
        ];
        for (stop, want) in cases {
            let mut out = Vec::new();
            push_non_assistant(
                &mut out,
                &TranscriptLine::Summary {
                    rounds: 2,
                    stop: stop.clone(),
                    elapsed_secs: 1.3,
                },
                80,
                false,
                p,
            );
            let spans = &out[0].spans;
            assert_eq!(spans[0].style.fg, Some(want), "{stop:?} 的符号应取语义槽位");
            assert_eq!(spans[1].style.fg, Some(p.muted), "正文取 muted");
        }
    }

    #[test]
    fn test_summary_symbols_per_stop_reason() {
        for (reason, sym, label) in [
            (StopReason::Completed, "✓", "completed"),
            (StopReason::MaxRounds, "⚠", "max rounds"),
            (StopReason::Cancelled, "✗", "cancelled"),
            (StopReason::Truncated, "✂", "truncated"),
            (StopReason::NoOutput, "∅", "no output"),
        ] {
            let mut app = app_with(CodingView::for_test());
            app.transcript.push(TranscriptLine::Summary {
                rounds: 2,
                stop: reason.clone(),
                elapsed_secs: 1.3,
            });
            let joined = rows_of(&mut app, 120, 40).join("\n");
            assert!(
                joined.contains(&format!("{sym} {label} · 2 rounds · 1.3s")),
                "{reason:?} 应渲染符号 {sym} 与标签 {label}：{joined}"
            );
        }
    }

    /// 退出摘要只给元信息，**不回放对话内容**。
    #[test]
    fn exit_summary_has_no_transcript_content() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("机密提问".into()));
        app.transcript
            .push(TranscriptLine::Assistant("机密回答".into()));
        app.view.total_input_tokens = 1_200;
        app.view.total_output_tokens = 345;
        app.view.turn_count = 2;

        let lines = exit_summary_lines(&app);
        let joined = lines.join("\n");
        assert!(!joined.contains("机密"), "退出不得回放对话内容：{lines:?}");
        assert_eq!(lines.len(), 1, "摘要恒为一行：{lines:?}");
        assert!(lines[0].starts_with("model: "), "{lines:?}");
        assert!(
            joined.contains("↑1.2k ↓345") && joined.contains("2 轮"),
            "有读数时带用量与轮数：{lines:?}"
        );
        assert!(!joined.contains('>'), "不得出现对话前缀 `> `：{lines:?}");
        assert!(
            !joined.contains("session:"),
            "session 行归 main 的 stderr，摘要不得重复：{lines:?}"
        );
    }

    /// 无读数时**不编造** `↑0 ↓0`（与状态行同一判据：零 = 没测到）。
    #[test]
    fn exit_summary_omits_usage_without_reading() {
        let app = app_with(CodingView::for_test());
        let line = exit_summary_lines(&app).join("\n");
        assert!(!line.contains('↑'), "无读数不得显示用量：{line:?}");
        assert!(!line.contains("0 轮"), "零轮不显式标出：{line:?}");
    }

    #[test]
    fn test_summary_render_matches_plain_transcript() {
        let expected = "✗ cancelled · 2 rounds · 1.3s";
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Summary {
            rounds: 2,
            stop: StopReason::Cancelled,
            elapsed_secs: 1.3,
        });

        let tui = rows_of(&mut app, 120, 40).join("\n");
        let plain = transcript_plain_lines(&app, 120);
        assert!(tui.contains(expected), "TUI Summary 应含完整标签：{tui}");
        assert_eq!(plain, vec![expected], "对照路径应与 TUI 使用同一格式");
    }

    #[test]
    fn test_summary_wraps_without_overlap_at_min_width() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("q".into()));
        app.transcript.push(TranscriptLine::Summary {
            rounds: 2,
            stop: StopReason::Cancelled,
            elapsed_secs: 1.3,
        });

        let rows = rows_of(&mut app, MIN_WIDTH, 20);
        let input_row = rows
            .iter()
            .position(|row| row.contains("Input"))
            .expect("窄宽度下仍应渲染输入区");
        let chat = rows[..input_row].join("\n");
        assert!(chat.contains('✗'), "Summary 符号应可见：{rows:#?}");
        assert!(
            chat.contains("rounds"),
            "Summary 应在窄宽度下自动换行：{rows:#?}"
        );
        assert!(chat.contains("1.3s"), "Summary 耗时应可见：{rows:#?}");
        assert!(
            !rows[input_row..]
                .iter()
                .any(|row| row.contains('✗') || row.contains("rounds") || row.contains("1.3s")),
            "Summary 不得与本条之后的输入区或状态行重叠：{rows:#?}"
        );
    }

    #[test]
    fn test_error_line_and_system_line_render() {
        let mut app = app_with(CodingView::for_test());
        app.transcript
            .push(TranscriptLine::Error("401 unauthorized".into()));
        app.transcript
            .push(TranscriptLine::System("✓ Logged in".into()));
        let joined = rows_of(&mut app, 120, 40).join("\n");
        assert!(joined.contains("Error: 401 unauthorized"), "{joined}");
        assert!(joined.contains("✓ Logged in"), "{joined}");
    }

    #[test]
    fn test_empty_transcript_shows_intro() {
        let mut app = app_with_intro(CodingView::for_test());
        let joined = rows_of(&mut app, 120, 40).join("\n");
        assert!(joined.contains("YuShan"), "空会话显示引言：{joined}");
        assert!(joined.contains("deepseek-chat"), "引言带当前模型：{joined}");
        assert!(joined.contains("/resume"), "引言提示可发现性入口：{joined}");
        assert!(joined.contains('v'), "引言带版本号：{joined}");
    }

    #[test]
    fn test_thinking_hidden_by_default_then_shown() {
        let mut app = app_with(CodingView::for_test());
        app.transcript
            .push(TranscriptLine::Thinking("inner monologue".into()));

        let hidden = rows_of(&mut app, 120, 40).join("\n");
        assert!(!hidden.contains("inner monologue"), "默认隐藏 thinking");

        // /thinking on（T10 接线；这里直接改状态）
        let mut app = app_with(CodingView::for_test());
        app.thinking_visible = true;
        app.transcript
            .push(TranscriptLine::Thinking("inner monologue".into()));
        let shown = rows_of(&mut app, 120, 40).join("\n");
        assert!(shown.contains("inner monologue"), "开启后可见：{shown}");
        assert!(shown.contains("⌁"), "带 ⌁ 前缀：{shown}");
    }

    /// turn 中：输入区照常显示输入缓冲与光标，`Working` 心跳只在状态行出现一次。
    #[test]
    fn test_turn_shows_input_text_and_working_only_in_status() {
        let mut app = app_with(CodingView::for_test());
        app.input.insert_str("queued message");
        app.is_turning = true;
        app.working_dot = 1; // Working..
        let rows = rows_of(&mut app, 120, 40);
        // 内容仍是 1 行 → 布局与既有推导一致：输入区 36..39，状态行 39
        let input_pane = rows[36..39].join("\n");
        assert!(input_pane.contains("queued message"), "{input_pane}");
        assert!(
            !input_pane.contains("Working"),
            "输入区不再重复 Working：{input_pane}"
        );
        // 状态行（最底）首段是 Working（⏳ 是宽字符，占两格），model 紧随其后
        assert!(
            rows[39].contains("Working.."),
            "状态行也应显示 Working：{}",
            rows[39]
        );
        assert!(rows[39].contains('⏳'), "带 ⏳ 前缀：{}", rows[39]);
        assert!(
            rows[39].contains("deepseek-chat"),
            "turn 中 model 紧随首段、不被替换：{}",
            rows[39]
        );
        assert_eq!(
            rows.join("\n").matches("Working..").count(),
            1,
            "Working 全屏只出现一次（状态行）"
        );
    }

    #[test]
    fn test_idle_does_not_render_working() {
        let mut app = app_with(CodingView::for_test());
        app.is_turning = false;
        let joined = rows_of(&mut app, 120, 40).join("\n");
        assert!(!joined.contains("Working"), "{joined}");
    }

    /// 组合边界：**turn 中 + 极窄**。标记在末尾且恒在，model 与其余主体段全被剥掉。
    #[test]
    fn test_turning_status_at_extreme_narrow_keeps_working_marker() {
        let view = || CodingView {
            total_input_tokens: 1_200,
            total_output_tokens: 345,
            turn_count: 2,
            ..CodingView::for_test()
        };

        let mut app = app_with(view());
        app.is_turning = true;
        app.working_dot = 0; // Working.

        // 宽屏：marker 在末尾，model 等主体段在前
        let full = status_text(&app, 120);
        assert!(full.ends_with("⏳ Working."), "{full}");
        assert!(full.contains("deepseek-chat"), "model 不被替换：{full}");

        // 极窄：宽度恰好只够 `⏳ Working.`（主体段全部剥掉）
        let narrow_w = display_width("⏳ Working.");
        let narrow = status_text(&app, narrow_w);
        assert_eq!(narrow, "⏳ Working.", "极窄只剩 Working 段");
        assert!(!narrow.contains("deepseek-chat"), "不泄漏 model：{narrow}");
        assert!(!narrow.contains("1.2k"), "tokens 段已剥掉：{narrow}");
        assert!(!narrow.contains("轮"), "回合数不常驻状态行：{narrow}");
    }

    /// 暂停态：`⏸ Ready` 在末尾，任何宽度下都保得住；极窄时主体段先被剥。
    #[test]
    fn test_idle_status_at_extreme_narrow_keeps_ready_marker() {
        let view = || CodingView {
            total_input_tokens: 1_200,
            total_output_tokens: 345,
            turn_count: 2,
            ..CodingView::for_test()
        };
        let app = app_with(view());

        let full = status_text(&app, 120);
        assert!(full.ends_with(IDLE_MARKER), "{full}");
        assert!(full.contains("deepseek-chat"), "model 在主体段：{full}");
        assert!(!full.contains("Working"), "暂停态不显示 Working：{full}");

        let narrow_w = display_width(IDLE_MARKER);
        assert_eq!(status_text(&app, narrow_w), IDLE_MARKER, "极窄只剩状态段");
    }

    /// 标记段恒在状态行**末尾**（上屏也如此）：上色路径与纯文本路径同序。
    #[test]
    fn status_marker_sits_at_the_end_on_screen() {
        let mut app = app_with(CodingView::for_test());
        app.is_turning = true;
        app.working_dot = 0;
        let buf = buffer_of(&mut app, 120, 24);
        // `buffer_rows` 已跳过宽字形（`⏳`）的续格 ⇒ 与 `status_text` 逐字可比。
        let rows = buffer_rows(&buf);
        let status = rows.last().expect("状态行");
        assert!(
            status.trim_end().ends_with("⏳ Working."),
            "标记段逐字在末尾（含其中空格）：{status:?}"
        );
        assert_eq!(
            status.trim_end(),
            status_text(&app, 120),
            "上色路径与纯文本路径必须逐字同序"
        );
    }

    /// 标记段永不被剥：任意宽度下都以它为末段（宽 1 列时只剩它）。
    #[test]
    fn status_marker_never_stripped_at_any_width() {
        let mut app = app_with(CodingView::for_test());
        app.is_turning = true;
        app.working_dot = 2;
        let marker = format!("⏳ {}", app.working_text());
        for w in 0..=200usize {
            let text = status_text(&app, w);
            assert!(text.ends_with(&marker), "w={w} 时标记段仍是末段：{text}");
        }
    }

    /// 同上但走**上屏路径**（`draw_status`）：从「恰好能放下标记段」起的各宽度，标记段都得在末尾。
    #[test]
    fn status_marker_on_screen_survives_every_width() {
        for extra in [0u16, 1, 9, 19, 49, 109] {
            let mut app = app_with(CodingView {
                total_input_tokens: 1_200,
                total_output_tokens: 345,
                turn_count: 2,
                ..CodingView::for_test()
            });
            app.is_turning = true;
            app.working_dot = 2;
            let marker = format!("⏳ {}", app.working_text());
            let w = display_width(&marker) as u16 + extra;
            let buf = buffer_of(&mut app, w, 24);
            let rows = buffer_rows(&buf);
            let status = rows.last().expect("状态行");
            assert!(
                status.trim_end().ends_with(&marker),
                "w={w}：上屏状态行末段应是标记段：{status:?}"
            );
            assert_eq!(
                status.trim_end(),
                status_text(&app, w as usize),
                "w={w}：上屏与纯文本投影逐字相等"
            );
        }
    }

    /// 剥除顺序：**会话时长 → tokens → model → agent**；末尾标记段永不剥。
    #[test]
    fn test_status_narrowing_drops_from_tail() {
        let view = CodingView {
            total_input_tokens: 1_200,
            total_output_tokens: 345,
            turn_count: 2,
            ..CodingView::for_test()
        };
        let app = app_with(view);
        let full = status_text(&app, 160);
        assert!(full.contains("deepseek-chat"), "{full}");
        assert!(full.contains("↑1.2k ↓345"), "{full}");
        assert!(
            !full.contains("2 轮"),
            "回合数不常驻状态行（与 `第 N 轮` 同名不同层，且 /status 已有）：{full}"
        );
        assert!(
            full.ends_with(&format!("0s · {IDLE_MARKER}")),
            "会话时长在末段之前：{full}"
        );

        // 宽度恰好不含会话时长 ⇒ 只剩到 tokens。
        let without_duration =
            format!("general · deepseek-chat · ↑1.2k ↓345 · {IDLE_MARKER}");
        assert_eq!(
            status_text(&app, display_width(&without_duration)),
            without_duration,
            "会话时长最先被剥"
        );

        let mid_s = format!("general · deepseek-chat · {IDLE_MARKER}");
        assert_eq!(
            status_text(&app, display_width(&mid_s)),
            mid_s,
            "中屏再去 tokens"
        );

        let narrow_s = format!("general · {IDLE_MARKER}");
        assert_eq!(status_text(&app, display_width(&narrow_s)), narrow_s);

        let tiny = status_text(&app, 1);
        assert_eq!(tiny, IDLE_MARKER, "极窄只剩状态段");
    }

    /// 状态行不展示钟点（时刻不进常驻读数）。
    #[test]
    fn test_status_has_no_clock_segment() {
        let app = app_with(CodingView::for_test());
        let full = status_text(&app, 160);
        assert!(
            !full.contains(":"),
            "状态行不得有时刻段（`:MM`）：{full}"
        );
        let segs: Vec<&str> = full.split(" · ").collect();
        assert_eq!(segs[segs.len() - 1], IDLE_MARKER, "末段是状态标记：{full}");
        assert_eq!(segs[segs.len() - 2], "0s", "时长紧跟标记段：{full}");
    }

    /// 复制提示进状态行，且**夹在主体段最前**：窄屏剥尾时它最后丢（仅早于永不剥的标记段）。
    #[test]
    fn status_shows_copy_note_right_after_first_segment() {
        let mut app = app_with(CodingView::for_test());
        app.note_status("已复制 12 字");

        let full = status_text(&app, 120);
        assert!(
            full.starts_with("✓ 已复制 12 字"),
            "提示在主体段最前：{full}"
        );
        assert!(full.contains("deepseek-chat"), "model 仍在提示之后：{full}");

        // 宽度只够「提示 + 标记」时，提示留得住、model 被剥掉。
        let note_only = format!("✓ 已复制 12 字 · {IDLE_MARKER}");
        assert_eq!(status_text(&app, display_width(&note_only)), note_only);

        // 再窄：提示被剥，标记留下 ——「等输入」永远不可被剥。
        let ultra = status_text(&app, display_width(IDLE_MARKER));
        assert_eq!(ultra, IDLE_MARKER, "窄屏先丢提示，不丢状态段：{ultra}");
    }

    /// 没有提示时状态行**不**凭空多一段（不得出现空的 `✓ `）。
    #[test]
    fn status_without_note_has_no_marker() {
        let app = app_with(CodingView::for_test());
        let text = status_text(&app, 120);
        assert!(!text.contains('✓'), "无提示时不得画勾：{text}");
    }

    // ── `[goal]` 段 ────────────────────────────────────────────────────────

    /// 没有目标时状态行**完全不出现** `[goal]`（不得 push 空串留个悬空的段号）。
    #[test]
    fn goal_segment_absent_without_goal() {
        let app = app_with(CodingView::for_test());
        let text = status_text(&app, 200);
        assert!(!text.contains("[goal]"), "无目标时不得有 [goal] 段：{text}");
        // 分隔符也不得多出一个（无条件 push 空串会留下 ` · ` 尾巴）。
        assert!(!text.contains(" ·  · "), "不得留下空段：{text}");
        assert!(!text.ends_with(" · "), "不得留下空尾段：{text}");
    }

    /// 有目标时显示 `[goal] 已用/上限 文字`，且位置在 agent / model 之后。
    #[test]
    fn goal_segment_shows_progress() {
        let view = CodingView {
            goal: Some(GoalView {
                text: "修好 flaky 测试".to_string(),
                turns: 3,
                cap: 200,
            }),
            ..CodingView::for_test()
        };
        let app = app_with(view);
        let text = status_text(&app, 200);
        assert!(text.contains("[goal] 3/200"), "要显示已用/上限：{text}");
        assert!(text.contains("修好 flaky 测试"), "要显示目标文字：{text}");
        // 剥尾顺序：goal 排在 agent / model 之后 ⇒ 窄屏先丢 goal，agent 还留着。
        let agent_only = format!("general · {IDLE_MARKER}");
        let narrow = status_text(&app, display_width(&agent_only));
        assert_eq!(narrow, agent_only, "agent 比 goal 晚被剥：{narrow}");
        let model_only = format!("general · deepseek-chat · {IDLE_MARKER}");
        assert_eq!(
            status_text(&app, display_width(&model_only)),
            model_only,
            "model 也比 goal 晚被剥"
        );
    }

    /// 超长多字节中文目标按**显示列**（字符边界）截断并补 `…`；样本用 `1 个 ASCII 前缀 + 中文`，让「第 24 个字节」落在汉字中间（纯中文样本恰好是 char 边界，那种变异会悄悄漏过）。
    #[test]
    fn goal_segment_truncates_by_chars() {
        let long = format!(
            "x{}",
            "修复这个总是间歇性失败而且很难复现的端到端集成测试并找到根本原因".repeat(2)
        );
        assert!(long.chars().count() > 40, "样本要够长：{long}");
        let view = CodingView {
            goal: Some(GoalView {
                text: long.clone(),
                turns: 1,
                cap: 50,
            }),
            ..CodingView::for_test()
        };
        let app = app_with(view);
        // 不 panic 本身就是断言（按字节切会在这里炸）。
        let text = status_text(&app, 300);
        assert!(text.contains("[goal] 1/50"), "{text}");
        let shown = text.split("[goal] 1/50 ").nth(1).unwrap_or_default();
        let shown = shown.split(" · ").next().unwrap_or_default();
        assert!(shown.ends_with('…'), "截断要补省略号：{shown}");
        assert!(
            display_width(shown) <= GOAL_TEXT_MAX_WIDTH,
            "截断后不超宽：{} 列 {shown}",
            display_width(shown)
        );
        // 按 char 计数（不是 `len()`）：`…` 占 1 个 char、2 列，故 char 数比列数小。
        assert!(
            shown.chars().count() <= GOAL_TEXT_MAX_WIDTH,
            "按字符数同样受控：{} 个字符 {shown}",
            shown.chars().count()
        );
        assert!(!shown.contains('\u{FFFD}'), "不得出现替换字符：{shown}");
    }

    // ── `agent` 段 ────────────────────────────────────────────────────────

    /// `general`（`current: None`）时状态行**仍显示** `general`（本次变更）。
    #[test]
    fn agent_segment_shows_general_by_default() {
        let app = app_with(CodingView::for_test());
        assert_eq!(app.view.agent.current, None, "for_test 默认 general");
        let text = status_text(&app, 200);
        assert!(text.contains("general"), "general 也必须有角色段：{text}");
        assert!(!text.contains(" ·  · "), "不得留下空段：{text}");
        // 角色段只给名，不带 `agent ` 前缀。
        assert!(text.starts_with("general · "), "角色段在首：{text}");
        assert!(!text.contains("agent "), "不得带 `agent ` 前缀：{text}");
    }

    /// 角色段紧跟首段、在 model 前；窄屏先丢 model，角色段还留着。
    #[test]
    fn agent_segment_sits_between_goal_and_model() {
        let view = CodingView {
            goal: Some(GoalView {
                text: "修好 flaky 测试".to_string(),
                turns: 3,
                cap: 200,
            }),
            agent: crate::view::AgentView {
                current: Some("reviewer".into()),
                agents: vec![
                    crate::view::AgentEntry {
                        name: "general".into(),
                        description: "General".into(),
                    },
                    crate::view::AgentEntry {
                        name: "reviewer".into(),
                        description: "Review".into(),
                    },
                ],
            },
            ..CodingView::for_test()
        };
        let app = app_with(view);
        let text = status_text(&app, 200);
        let goal_at = text.find("[goal] 3/200").expect("应有 goal 段");
        let agent_at = text.find("reviewer").expect("应有角色段");
        let model_at = text.find("deepseek-chat").expect("应有 model 段");
        assert!(agent_at < model_at, "角色段在 model 前：{text}");
        assert!(model_at < goal_at, "goal 在 agent / model 之后：{text}");

        // 角色段在 model 之前 ⇒ 只到 agent 的宽度下 model 已被剥掉、agent 还在。
        let up_to_agent = format!("reviewer · {IDLE_MARKER}");
        let narrow = status_text(&app, display_width(&up_to_agent));
        assert_eq!(narrow, up_to_agent, "角色段比 model 晚被剥：{narrow}");
    }

    /// 回合进行中：`⏳ Working…` 与 model 之后补两个**进度段**（本回合轮号、已用秒数），它是回合内唯一的进度刻度。
    #[test]
    fn test_status_shows_round_and_elapsed_during_turn() {
        let mut app = app_with(CodingView::for_test());
        app.begin_local_turn("q".into());
        app.current_round = Some(3);

        let full = status_text(&app, 200);
        assert!(full.contains("Working"), "回合中要显示 Working：{full}");
        assert!(
            full.ends_with(&format!("⏳ {}", app.working_text())),
            "标记在末尾：{full}"
        );
        assert!(full.contains("第 3 轮"), "回合中要报轮号：{full}");
        assert!(
            full.contains("deepseek-chat"),
            "回合中 model 仍可见（不再被 Working 替换）：{full}"
        );
        assert!(
            full.contains("本回合 0s"),
            "回合内的秒数要带标签，否则与会话总时长混淆：{full}"
        );

        // 剥除顺序：秒数先于轮号被剥掉 ⇒ 宽度只够前几段时，「跑到第几轮」这条信息保得住。
        let prefix = format!(
            "general · deepseek-chat · 第 3 轮 · ⏳ {}",
            app.working_text()
        );
        assert_eq!(
            status_text(&app, display_width(&prefix)),
            prefix,
            "秒数先被剥、轮号留住"
        );
    }

    /// 回合结束后状态行不残留轮号 / 秒数（权威形态是 transcript 的 Summary 行）。
    #[test]
    fn test_status_has_no_progress_segments_outside_turn() {
        let mut app = app_with(CodingView::for_test());
        app.current_round = Some(5);

        let txt = status_text(&app, 200);
        assert!(!txt.contains("第 5 轮"), "回合外不得显示轮号：{txt}");
        assert!(txt.contains("deepseek-chat"), "{txt}");
    }

    /// 状态栏的沙箱段：只在无沙箱（`sandbox_off`）时出现，位置在 model 之后；有沙箱时整段不出现。
    #[test]
    fn test_status_shows_sandbox_off_segment_only_when_off() {
        let on = app_with(CodingView::for_test());
        let txt = status_text(&on, 200);
        assert!(!txt.contains("沙箱关"), "有沙箱时不得出现该段：{txt}");

        let off = app_with(CodingView {
            sandbox_off: true,
            ..CodingView::for_test()
        });
        let txt = status_text(&off, 200);
        let model_at = txt.find("deepseek-chat").expect("应有 model 段");
        let sandbox_at = txt.find("沙箱关").expect("无沙箱时应有沙箱段");
        assert!(model_at < sandbox_at, "沙箱段排在 model 之后：{txt}");
    }

    /// 没压过 / 没缓存读数 / 没 token 总量 ⇒ token 段**整段不出现**。
    #[test]
    fn test_status_hides_token_segment_when_no_reading_at_all() {
        let app = app_with(CodingView::for_test());
        let txt = status_text(&app, 200);
        assert!(!txt.contains('↑'), "无任何读数 ⇒ 不显示 token 段：{txt}");
    }

    /// **无 token 总量但有缓存读数** ⇒ 状态行不得整段隐藏，两侧显示 `-`（没有可信数字时不数）。
    #[test]
    fn test_status_shows_token_segment_when_there_is_any_reading() {
        let app = app_with(CodingView {
            cache_tokens: Some((900, 100)),
            cache_hit_pct: Some(90),
            ..CodingView::for_test()
        });
        let txt = status_text(&app, 200);
        assert!(txt.contains("↑- ↓-"), "无总量时两侧写 -：{txt}");
        assert!(txt.contains("缓存 90%"), "命中率子段：{txt}");
        assert!(!txt.contains("压缩"), "没压过不追加压缩段：{txt}");
    }

    /// 有缓存读数但算不出百分比（分母全零）⇒ `缓存 -`，**不是** `0%`、也不是「不追加」。
    #[test]
    fn test_status_cache_segment_without_pct_renders_dash() {
        let app = app_with(CodingView {
            cache_tokens: Some((0, 0)),
            cache_hit_pct: None,
            ..CodingView::for_test()
        });
        let txt = status_text(&app, 200);
        assert!(txt.contains("缓存 -"), "算不出百分比 ⇒ `缓存 -`：{txt}");
    }

    /// 压缩消耗与主对话轮**并列**成段，数值取 `input + output`。
    #[test]
    fn test_status_shows_compaction_segment() {
        let app = app_with(CodingView {
            total_input_tokens: 100,
            total_output_tokens: 10,
            compaction_tokens: Some((4_000, 600)),
            ..CodingView::for_test()
        });
        let txt = status_text(&app, 200);
        assert!(txt.contains("↑100 ↓10"), "主轮 token 段：{txt}");
        assert!(txt.contains("压缩 4.6k"), "压缩段取 input+output：{txt}");
    }

    #[test]
    fn test_no_model_label_shown() {
        let app = app_with(CodingView {
            model: None,
            ..CodingView::for_test()
        });
        assert!(
            status_text(&app, 200).contains("(no model)"),
            "无模型时状态行的 model 段写 (no model)"
        );
    }

    #[test]
    fn test_too_small_terminal_renders_nothing() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("hello".into()));
        let joined = flat(&mut app, 8, 4);
        assert!(
            !joined.contains("hello") && !joined.contains(" Chat "),
            "窗口过小不渲染：{joined}"
        );
    }

    /// 输入区高度只由**内容**决定，不得随光标位置抖动（否则上下移动光标会把整屏布局顶一下）。
    #[test]
    fn test_input_height_ignores_cursor_position() {
        let text = "同一个「沙箱起不来」的情况，库里拒跑、上层照跑。";
        let n = text.chars().count();
        for w in [14u16, 18, 26, 50] {
            let mut heights = std::collections::BTreeSet::new();
            for cur in 0..=n {
                let mut app = app_with(CodingView::for_test());
                app.input.insert_str(text);
                app.input.cursor = cur;
                heights.insert(input_height(&app, w));
            }
            assert_eq!(
                heights.len(),
                1,
                "总宽 {w}：同一内容的高度必须唯一，与光标位置无关（实际 {heights:?}）"
            );
        }
    }

    #[test]
    fn test_input_height_grows_with_lines_and_caps() {
        let mut app = app_with(CodingView::for_test());
        assert_eq!(input_height(&app, 120), 3, "1 行内容 + 2 边框");

        app.input.insert_str("a\nb\nc");
        assert_eq!(input_height(&app, 120), 5, "3 行内容 + 2 边框");

        app.input.insert_str(&"\n".repeat(20));
        assert_eq!(
            input_height(&app, 120),
            (INPUT_MAX_LINES + 2) as u16,
            "上限 5 行内容"
        );
    }

    /// Shift+Enter 走的 `insert_char('\n')`（逐步插入）同样撑高输入区（与 `insert_str` 路径互为对照）。
    #[test]
    fn test_input_height_grows_with_shift_enter_newlines() {
        let mut app = app_with(CodingView::for_test());
        assert_eq!(input_height(&app, 120), 3);

        for (n, expect) in [(1usize, 4u16), (2, 5), (3, 6), (10, 7)] {
            app.input = crate::input::InputBuffer::new();
            app.input.insert_str("x");
            for _ in 0..n {
                app.input.insert_char('\n');
            }
            assert_eq!(
                input_height(&app, 120),
                expect,
                "{n} 个换行 → {} 行内容 + 2",
                n + 1
            );
        }
    }

    /// 状态行分段上色的影子：各段 fg 取自对应槽位（与 `status_text` 共用同一份 `status_segments`）。
    #[test]
    fn test_draw_status_colors_segments_by_tone() {
        let mut app = app_with(CodingView {
            cache_tokens: Some((900, 100)),
            cache_hit_pct: Some(90),
            total_input_tokens: 1_200,
            total_output_tokens: 345,
            goal: Some(GoalView {
                text: "修好测试".to_string(),
                turns: 1,
                cap: 10,
            }),
            ..CodingView::for_test()
        });
        app.is_turning = true;
        app.working_dot = 0;
        let palette = chrome(&app);
        let buf = {
            let backend = TestBackend::new(200, 20);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| ui(f, &mut app)).unwrap();
            terminal.backend().buffer().clone()
        };
        let y = buf.area().height - 1;
        let rows = buffer_rows(&buf);
        let row = rows[y as usize].clone();
        let colors: Vec<Option<ratatui::style::Color>> = (0..buf.area().width)
            .map(|x| buf[(x, y)].style().fg)
            .collect();
        let distinct: std::collections::HashSet<String> =
            colors.iter().map(|c| format!("{c:?}")).collect();
        assert!(
            distinct.len() >= 3,
            "状态行必须分段上色（至少 3 种前景）：{distinct:?}\n{row}"
        );
        let col_of = |needle: &str| display_width(&row[..row.find(needle).expect(needle)]);
        assert_eq!(
            colors[col_of("⏳")],
            Some(palette.accent),
            "Working 段取 accent：{row}"
        );
        assert_eq!(
            colors[col_of("general")],
            Some(palette.user),
            "角色段取 user：{row}"
        );
        assert_eq!(
            colors[col_of("缓存 90%")],
            Some(palette.ok),
            "高命中率缓存段取 ok：{row}"
        );
        assert_eq!(
            colors[col_of("[goal]")],
            Some(palette.info),
            "goal 段取 info：{row}"
        );
    }

    /// 低命中率缓存段取 `warn`；空闲态首段回落 `muted`。
    #[test]
    fn test_draw_status_cache_warn_and_idle_muted() {
        let app = app_with(CodingView {
            cache_tokens: Some((100, 900)),
            cache_hit_pct: Some(10),
            total_input_tokens: 10,
            total_output_tokens: 5,
            ..CodingView::for_test()
        });
        let palette = chrome(&app);
        let segs = status_segments(&app);
        let tone_of = |needle: &str| {
            segs.iter()
                .find(|(t, _)| t.contains(needle))
                .map(|(_, tone)| tone.style(palette).fg)
                .unwrap_or(None)
        };
        assert_eq!(
            status_marker(&app).1.style(palette).fg,
            Some(palette.muted),
            "空闲标记段取 muted"
        );
        assert_eq!(tone_of("缓存"), Some(palette.warn), "低命中率取 warn");
        assert_eq!(tone_of("压缩"), None, "无该段时取不到");
    }

    /// 回合中 Input 边框上 `accent`，空闲时不上（回到终端默认前景）。
    #[test]
    fn test_input_border_accent_only_while_turning() {
        let palette = ThemeKind::default().palette();
        let mut app = app_with(CodingView::for_test());
        let border_fg = |app: &mut App| {
            let buf = {
                let backend = TestBackend::new(80, 20);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal.draw(|f| ui(f, app)).unwrap();
                terminal.backend().buffer().clone()
            };
            let rows = buffer_rows(&buf);
            let y = rows
                .iter()
                .position(|r| r.contains(" Input "))
                .expect("Input 标题行");
            buf[(0, y as u16)].style().fg
        };
        // 时间空隙不够画箱框时上 `muted`（不再用终端默认亮色抢正文视线）。
        assert_eq!(border_fg(&mut app), Some(palette.muted));
        app.is_turning = true;
        assert_eq!(
            border_fg(&mut app),
            Some(palette.accent),
            "回合中边框上 accent"
        );
    }

    /// 有子任务在跑时 Running 框边框上 `accent`；空态回到 `muted`。
    #[test]
    fn test_running_section_border_accent_when_active() {
        let palette = ThemeKind::default().palette();
        let border_fg = |panel: PanelView| {
            let view = sidebar_view(panel);
            let buf = sidebar_buffer(30, 20, Rect::new(0, 0, 30, 20), &view, palette);
            let rows = buffer_rows(&buf);
            let y = rows
                .iter()
                .position(|r| r.contains(" Running "))
                .expect("Running 标题行");
            buf[(0, y as u16)].style().fg
        };
        assert_eq!(border_fg(PanelView::default()), Some(palette.muted));
        assert_eq!(
            border_fg(PanelView {
                running: vec![crate::view::RunningLine {
                    handle: "sa1".into(),
                    label: "review".into(),
                }],
                running_hidden: 0,
                ..PanelView::default()
            }),
            Some(palette.accent),
            "有子任务在跑 ⇒ 边框 accent"
        );
    }

    /// 工具行分层：工具名 `code`、摘要 `muted`、`✓` 仍 `ok`。
    #[test]
    fn test_tool_name_uses_code_and_summary_uses_muted() {
        let palette = ThemeKind::default().palette();
        let mut out: Vec<Line<'static>> = Vec::new();
        push_non_assistant(
            &mut out,
            &TranscriptLine::Tool {
                id: ToolCallId("c1".into()),
                name: "bash".into(),
                summary: "ls -la".into(),
                result: None,
                success: true,
            },
            80,
            true,
            palette,
        );
        let name: Vec<_> = out[0]
            .spans
            .iter()
            .filter(|s| s.content == "bash")
            .collect();
        assert_eq!(name.len(), 1, "工具名应单独成 span：{:?}", out[0].spans);
        assert_eq!(name[0].style.fg, Some(palette.code), "工具名取 code");
        let summary: Vec<_> = out[0]
            .spans
            .iter()
            .filter(|s| s.content.contains("ls -la"))
            .collect();
        assert!(!summary.is_empty(), "摘要应在：{:?}", out[0].spans);
        assert!(
            summary.iter().all(|s| s.style.fg == Some(palette.muted)),
            "摘要取 muted：{summary:?}"
        );
        let mark: Vec<_> = out[0].spans.iter().filter(|s| s.content == "✓").collect();
        assert_eq!(mark[0].style.fg, Some(palette.ok), "✓ 仍取 ok");
    }

    /// 错行每行都有 `▌` 竖线（续行才能看出报错块范围），正文仍 `fg`。
    #[test]
    fn test_error_lines_have_left_bar() {
        let palette = ThemeKind::default().palette();
        let mut out: Vec<Line<'static>> = Vec::new();
        push_non_assistant(
            &mut out,
            &TranscriptLine::Error("第一行\n第二行".into()),
            80,
            true,
            palette,
        );
        assert_eq!(out.len(), 2);
        for (i, line) in out.iter().enumerate() {
            assert_eq!(line.spans[0].content, "▌", "第 {i} 行缺竖线");
            assert_eq!(line.spans[0].style.fg, Some(palette.fail));
            assert_eq!(
                line.spans.last().unwrap().style.fg,
                Some(palette.fg),
                "第 {i} 行正文仍取 fg"
            );
        }
        assert_eq!(out[1].spans[1].content, "  ", "续行对箐前缀不变");
    }

    // ---- 输入区光标定位（T9） ----

    /// 渲染一帧并取回后端记录的光标位置。
    fn cursor_pos(app: &mut App, w: u16, h: u16) -> ratatui::layout::Position {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        terminal.backend_mut().get_cursor_position().unwrap()
    }

    /// 逐光标位置渲染：光标恒落在输入区内区（不越界、不被隐藏），且所在格正好是待输入的下一个字。
    #[test]
    fn test_input_cursor_stays_inside_pane_for_all_positions() {
        let text = "同一个「沙箱起不来」的情况，库里拒跑、上层照跑。";
        let chars: Vec<char> = text.chars().collect();
        for (w, h) in [(50u16, 30u16), (80, 24), (120, 40)] {
            let inner_w = input_inner_width(w) as u16;
            for cur in 0..=chars.len() {
                let mut app = app_with(CodingView::for_test());
                app.input.insert_str(text);
                app.input.cursor = cur;
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal.draw(|f| ui(f, &mut app)).unwrap();
                assert!(terminal.backend().cursor_visible(), "w={w} cur={cur}");
                let pos = terminal.backend_mut().get_cursor_position().unwrap();
                assert!(
                    pos.x >= 1 && pos.x < 1 + inner_w,
                    "w={w} cur={cur} 光标列越界：{pos:?}"
                );
                let geom = input_geom(&app, w, h).unwrap();
                assert!(
                    pos.y >= geom.0.y && pos.y < geom.0.y + geom.0.height,
                    "w={w} cur={cur} 光标行越界：{pos:?}"
                );
                if cur < chars.len() {
                    let sym = terminal.backend().buffer()[(pos.x, pos.y)].symbol().to_string();
                    assert_eq!(sym, chars[cur].to_string(), "w={w} cur={cur}");
                }
            }
        }
    }

    /// 光标**列**按显示宽度算（CJK 占 2 列）：120×40 下 `"中文"` 末尾光标 x = 1 + 4 = 5（按 char 数或字节算都会被抓住）。
    #[test]
    fn test_input_cursor_column_uses_display_width_for_cjk() {
        let mut app = app_with(CodingView::for_test());
        app.input.insert_str("中文");
        assert_eq!(app.input.cursor, 2);

        assert_eq!(
            cursor_pos(&mut app, 120, 40),
            ratatui::layout::Position::new(5, 37),
            "CJK 光标列 = 1（边框）+ 4（显示宽），不是 char 数 2 也不是字节 6"
        );
    }

    /// 光标**行**按 `cursor_row_col` 的 char 语义（`\n` 计数）走。
    #[test]
    fn test_input_cursor_row_follows_logical_lines() {
        let mut app = app_with(CodingView::for_test());
        app.input.insert_str("ab\ncd");
        assert_eq!(input_height(&app, 120), 4, "2 行内容 + 2 边框");

        // 第 1 行中间：cursor = 1（"a|b"）
        app.input.cursor = 1;
        assert_eq!(
            cursor_pos(&mut app, 120, 40),
            ratatui::layout::Position::new(2, 36)
        );

        // 第 2 行行首：cursor = 3（"ab\n|cd"）
        app.input.cursor = 3;
        assert_eq!(
            cursor_pos(&mut app, 120, 40),
            ratatui::layout::Position::new(1, 37)
        );

        // 第 2 行行尾：cursor = 5
        app.input.cursor = 5;
        assert_eq!(
            cursor_pos(&mut app, 120, 40),
            ratatui::layout::Position::new(3, 37)
        );

        // `cursor_home` 与渲染一致：回到第 2 行行首
        app.input.cursor_home();
        assert_eq!(app.input.cursor, 3);
        assert_eq!(
            cursor_pos(&mut app, 120, 40),
            ratatui::layout::Position::new(1, 37),
            "home 后渲染出的光标必须在行首"
        );
    }

    /// 超宽单行**软换行**：折到后续视觉行，尾部内容可见、输入区随之撑高。
    #[test]
    fn test_long_single_line_soft_wraps_and_tail_is_visible() {
        let mut app = app_with(CodingView::for_test());
        // 120 列下内区宽 118：写 3 行多一点，第三行留在末尾。
        app.input.insert_str(&"a".repeat(118 * 2 + 10));
        assert_eq!(input_height(&app, 120), 5, "3 视觉行（118×2 + 10）+ 2 边框");

        let rows = rows_of(&mut app, 120, 40);
        // 输入区 = 3 内容行 + 上下边框，紧邻状态行之上：内容在 y=35/36/37。
        for y in [35usize, 36, 37] {
            assert!(rows[y].contains('a'), "第 {y} 行应有折行内容：{}", rows[y]);
        }
        assert!(!rows[38].contains('a'), "y=38 是输入区底边框：{}", rows[38]);
    }

    /// 光标跟随软换行：长单行的光标落在**被折出的视觉行**上，而不是只停在首行。
    #[test]
    fn test_cursor_follows_soft_wrap_on_long_line() {
        let mut app = app_with(CodingView::for_test());
        // 118 列内区：写满一整行 + 5 个字符 ⇒ 光标应在第 2 视觉行、第 5 列。
        app.input.insert_str(&"a".repeat(118 + 5));
        // 内区 x=1、y=36；第 2 视觉行 y=37、列 5 → x=6。
        assert_eq!(
            cursor_pos(&mut app, 120, 40),
            ratatui::layout::Position::new(6, 37),
            "光标落在折出的第 2 视觉行行内第 5 列"
        );
    }

    /// 视觉行超过上限时**滚动**，光标所在行始终可见（贴住窗口底部）。
    #[test]
    fn test_input_scrolls_to_keep_cursor_visible_past_cap() {
        let mut app = app_with(CodingView::for_test());
        // 10 个逻辑行、每行都短 ⇒ 10 视觉行 > 上限 5。
        let text: Vec<String> = (0..10).map(|i| format!("L{i}")).collect();
        app.input.insert_str(&text.join("\n"));
        assert_eq!(input_height(&app, 120), (INPUT_MAX_LINES + 2) as u16);

        let rows = rows_of(&mut app, 120, 40);
        let joined = rows.join("\n");
        assert!(joined.contains("L9"), "光标所在末行必须可见：{joined}");
        assert!(!joined.contains("L0"), "顶部行应滚出窗口：{joined}");

        // 光标落在窗口底行（内区 y=33..37 的第 5 行 = y=37），行内列 2 → x=3。
        assert_eq!(
            cursor_pos(&mut app, 120, 40),
            ratatui::layout::Position::new(3, 37)
        );
    }

    /// turn 中光标照常显示：输入区定位与 idle 同一套（CJK 按显示宽度算列）。
    #[test]
    fn test_input_cursor_visible_while_turning() {
        let mut app = app_with(CodingView::for_test());
        app.input.insert_str("中文");
        app.is_turning = true;
        assert_eq!(
            cursor_pos(&mut app, 120, 40),
            ratatui::layout::Position::new(5, 37)
        );
    }

    /// 回放与 transcript 同源：`User` 仍按宽度 wrap，`Assistant` 走 **raw**（原样、不预折行）。
    #[test]
    fn test_plain_lines_mirror_transcript_and_assistant_raw() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("hello".into()));
        app.transcript
            .push(TranscriptLine::Assistant("x".repeat(25)));
        let lines = transcript_plain_lines(&app, 10);
        assert!(lines.contains(&"> hello".to_string()), "{lines:?}");
        assert!(
            lines.contains(&"x".repeat(25)),
            "Assistant 回放不预折行（原样一条）：{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.chars().count() == 10),
            "Assistant 行不得被折成 10 列：{lines:?}"
        );
    }

    #[test]
    fn test_plain_lines_thinking_follows_visibility_toggle() {
        let mut app = app_with(CodingView::for_test());
        app.transcript
            .push(TranscriptLine::Thinking("inner monologue".into()));

        app.thinking_visible = false;
        let hidden = transcript_plain_lines(&app, 40);
        assert!(
            !hidden.iter().any(|l| l.contains("inner monologue")),
            "thinking_visible=false 时退出回放不应含思考：{hidden:?}"
        );

        app.thinking_visible = true;
        let shown = transcript_plain_lines(&app, 40);
        assert!(
            shown.iter().any(|l| l.contains("inner monologue")),
            "thinking_visible=true 时退出回放应含思考：{shown:?}"
        );
    }

    /// 非 `Assistant` 变体的回放仍按显示宽度 wrap（`Assistant` 改走 raw，见上）。
    #[test]
    fn test_plain_lines_cjk_wrap_by_display_width() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("中".repeat(12)));
        // 每字 2 列；`> ` 前缀 2 列 → 10 列的宽度只能再放 4 个汉字（首行）
        let lines = transcript_plain_lines(&app, 10);
        for l in &lines {
            assert!(
                display_width(l) <= 10,
                "CJK 按显示宽度 wrap（每行 <= 10 列）：{l:?} = {}",
                display_width(l)
            );
        }
        assert!(lines.iter().any(|l| l.chars().count() == 5));
    }

    #[test]
    fn test_wrap_plain_empty_line_preserved() {
        assert_eq!(wrap_plain("", 10), vec![String::new()]);
    }

    /// `wrap_input`：空串 → 一行空、光标 (0,0)。
    #[test]
    fn test_wrap_input_empty() {
        assert_eq!(wrap_input("", 0, 10), (vec![String::new()], 0, 0));
    }

    /// `\n` 强制换行；光标按逻辑行定位（这里是 `c|d` 之间）。
    #[test]
    fn test_wrap_input_newlines_split_rows() {
        assert_eq!(
            wrap_input("ab\ncd", 4, 10),
            (vec!["ab".to_string(), "cd".to_string()], 1, 1)
        );
    }

    /// 超宽按**显示宽度**折行（CJK 每字 2 列），光标跟随折行。
    #[test]
    fn test_wrap_input_wraps_cjk_by_display_width() {
        // 宽 4 ⇒ 每行 2 个汉字（每个 2 列）。
        let (rows, row, col) = wrap_input("中文中文中", 5, 4);
        assert_eq!(
            rows,
            vec!["中文".to_string(), "中文".to_string(), "中".to_string()]
        );
        assert_eq!((row, col), (2, 2), "光标在末行「中」之后 = 第 2 列");
    }

    /// 光标恰好停在「填满一行的行尾」：折出一个空行放它，列不越界。
    #[test]
    fn test_wrap_input_cursor_at_full_row_end_gets_virtual_row() {
        assert_eq!(
            wrap_input("abcd", 4, 4),
            (vec!["abcd".to_string(), String::new()], 1, 0),
            "光标落到下一（虚拟）空行行首"
        );
    }

    /// 折行边界上的光标往返：`wrap_input` 给出的 (行, 列) 经 `index_at` 必须回到同一个 char 索引（否则↑↓与鼠标命中都差一位）。
    #[test]
    fn test_wrap_input_and_index_at_round_trip() {
        let text = "同一个「沙箱起不来」的情况，库里拒跑、上层照跑。";
        let n = text.chars().count();
        for width in [8usize, 16, 24, 48] {
            for k in 0..=n {
                let (_rows, row, col) = wrap_input(text, k, width);
                let mut b = crate::input::InputBuffer::new();
                b.insert_str(text);
                assert_eq!(
                    b.index_at(width, row, col),
                    k,
                    "宽 {width} 光标 {k}（wrap 给出 ({row},{col})）往返掉了"
                );
            }
        }
    }

    // ---- md 渲染接线（U2）：几何改道 / 回放 raw / line_count 一致 / 节流 ----

    /// N8：退出回放保留**原始 markdown 源**（不套样式、不去标记）。
    #[test]
    fn n8_plain_lines_contain_raw_markdown() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Assistant(
            "# 标题\n\n**粗体** 与 `code`".into(),
        ));
        let lines = transcript_plain_lines(&app, 80);
        let joined = lines.join("\n");
        assert!(joined.contains('#'), "回放应保留原始 `#`：{lines:?}");
        assert!(joined.contains("**"), "回放应保留原始 `**`：{lines:?}");
        assert!(joined.contains("`code`"), "回放应保留反引号码：{lines:?}");
        assert!(
            lines.iter().any(|l| l == "# 标题"),
            "按 \\n 原样成行：{lines:?}"
        );
    }

    /// N4：任意宽度下，**整段** `Paragraph::line_count(w)` 应等于**逐行累计**折行 —— 滚动数学赖以成立的一致性前提。
    #[test]
    fn n4_line_count_equals_per_line_accumulation() {
        let sources = [
            // 含 CJK 表格
            "| 名称 | 值 |\n| -- | -- |\n| 中文 | 数字 |\n",
            // 不含表格（标题 / 粗体 / 行内码 / 中文正文 / 列表）
            "# 标题\n\n这是 **粗体** 与 `code` 的一段中文正文\n\n- 一\n- 二\n",
        ];
        for src in sources {
            for w in 1..=80u16 {
                let mut app = app_with(CodingView::for_test());
                app.transcript
                    .push(TranscriptLine::Assistant(src.to_string()));
                let text = build_text_with(&app, w as usize, false, Instant::now());
                // 两条**不同路径**的行数：逐行计数 vs 整段切片（`window_rows` 是渲染实际用的那份）。
                let per_line: usize = text
                    .lines
                    .iter()
                    .map(|line| crate::wrap::row_count(line, w))
                    .sum();
                let whole = crate::wrap::window_rows(&text.lines, w, 0, usize::MAX).len();
                assert_eq!(
                    per_line, whole,
                    "w={w}：整段折行应等于逐行累计（src={src:?}）"
                );
                // 第三种通道：逐 `off` 取行直到取不到 —— 行号空间必须与上面相等。
                let by_offset: usize = text
                    .lines
                    .iter()
                    .map(|line| {
                        let mut n = 0usize;
                        while crate::wrap::line_row(line, w, n).is_some() {
                            n += 1;
                        }
                        n
                    })
                    .sum();
                assert_eq!(by_offset, whole, "w={w}：逐行取出的行号空间应等于整段");
            }
        }
    }

    /// N6 集成版：渲染**非表格** md 后，Chat 内区各行不含 `│`（表格框线是有意例外）。
    #[test]
    fn n6_chat_inner_has_no_vertical_border_for_non_table_md() {
        let mut app = app_with(CodingView::for_test());
        let src = "# 标题\n\n段落 **粗体**\n\n> 引用\n\n- 项\n\n```\ncode\n```\n";
        app.transcript.push(TranscriptLine::Assistant(src.into()));

        let rows = rows_of(&mut app, 120, 40);
        let chat = chat_area(&app, Rect::new(0, 0, 120, 40));
        let inner = chat_block().inner(chat);
        for y in inner.y..inner.bottom() {
            let row = &rows[y as usize];
            assert!(
                !row.contains('│'),
                "Chat 内区（row {y}）不应含 `│`：{row:?}"
            );
        }
    }

    /// `Borders::TOP` + 底部 [`INPUT_GAP_ROWS`] padding ⇒ 内区宽 `w`、内区高 `h − 1（顶边框） − INPUT_GAP_ROWS`。
    #[test]
    fn geometry_inner_keeps_w_and_drops_border_and_gap() {
        let area = Rect::new(0, 0, 40, 36);
        let inner = chat_block().inner(area);
        assert_eq!(inner.width, 40, "无左右竖线 ⇒ 内区宽 = w");
        assert_eq!(
            inner.height,
            36 - 1 - INPUT_GAP_ROWS,
            "内区高 = h − 顶边框 − 间距"
        );
        assert_eq!(inner.height, 34, "h=36 时");
    }

    /// 矮终端的边界：内区还要再扣掉 [`INPUT_GAP_ROWS`]，Chat 区可能被压到只剩边框 —— `inner.height` 夹到 0，**不得**回绕成巨大的 `usize`。
    #[test]
    fn geometry_survives_tiny_heights() {
        for h in MIN_HEIGHT..=8 {
            let mut app = full_chat_app();
            let chat = chat_area(&app, Rect::new(0, 0, 40, h));
            let inner = chat_block().inner(chat);
            assert!(
                inner.height <= chat.height,
                "h={h}：内区不得高于 Chat 区（chat={}，inner={}）",
                chat.height,
                inner.height
            );
            let _ = rows_of(&mut app, 40, h);
            let _ = max_scroll_offset(&mut app, 40, h);
        }
    }

    /// 几何改道的核心：贴底时最后一行必须可见，且 `max_scroll_offset` 与 `line_count` 一致。
    #[test]
    fn geometry_follow_keeps_last_line_and_scroll_matches_line_count() {
        const W: u16 = 40;
        const H: u16 = 40;
        let mut app = app_with(CodingView::for_test());
        // 50 条各占一行的 User 行：总视觉行 = 50，远超可见行
        for i in 0..50 {
            app.transcript
                .push(TranscriptLine::User(format!("m{i:02}")));
        }
        assert!(app.follow, "默认贴底");

        let chat = chat_area(&app, Rect::new(0, 0, W, H));
        let inner = chat_block().inner(chat);
        let inner_w = inner.width;
        let inner_h = inner.height as usize;
        // 40 − 3（输入区）− 1（状态行）− 1（顶边框）− 1（间距）= 34，与 `chat_block().inner(...)` 同一份几何。
        assert_eq!(inner_h, 34, "内区高 = Chat 区高 − 顶边框 − INPUT_GAP_ROWS");

        // 滚动上限应与同一 now 下的 line_count 一致
        let now = Instant::now();
        let text = build_text(&app, inner_w as usize, now);
        let total = crate::wrap::total_rows(&text.lines, inner_w);
        assert_eq!(
            max_scroll_offset_at(&mut app, W, H, Instant::now()),
            total.saturating_sub(inner_h),
            "滚动上限 = 总视觉行 - 可见行（35）"
        );

        // 贴底：内容最后一行（m49）必须落在 Chat 内区最后一行上
        let rows = rows_of(&mut app, W, H);
        let last_inner_row = (inner.y + inner.height - 1) as usize;
        assert!(
            rows[last_inner_row].contains("m49"),
            "贴底时最后一行必须可见：row {last_inner_row} = {:?}",
            rows[last_inner_row]
        );
        // 内区首行也应是内容（少算 inner_h 会在底部留空）
        let first_inner_row = inner.y as usize;
        assert!(
            rows[first_inner_row].contains('m'),
            "内区首行应是内容而非空白：row {first_inner_row} = {:?}",
            rows[first_inner_row]
        );
    }

    /// 节流一致性：同一帧内该条已增长但节流窗口未到时，画面与滚动上限必须基于**同一份**上次产物（不得「滚动按新、画面按旧」）。
    #[test]
    fn throttle_consistency_scroll_and_draw_share_product() {
        crate::md::reset_render_calls();
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Assistant("OLD".into()));

        let t0 = Instant::now();
        // 首次取产物，填充缓存（streaming 槽位 = 0）
        let _ = build_text_with(&app, 40, false, t0);
        assert_eq!(crate::md::render_calls(), 1, "首次必算一次");

        // 同帧内该条继续增长（模拟 delta），但仍在节流窗口内
        if let Some(TranscriptLine::Assistant(s)) = app.transcript.last_mut() {
            s.push_str(" NEWTAIL");
        }
        let t1 = t0 + Duration::from_millis(50); // < RENDER_THROTTLE(100ms)

        // 画面：build_text_with；滚动：max_scroll_offset_at —— 共用同一个 now
        let text = build_text_with(&app, 40, false, t1);
        let shown: String = text.lines.iter().map(|l| l.to_string()).collect();
        assert!(
            !shown.contains("NEWTAIL"),
            "节流窗口内画面应沿用旧产物：{shown:?}"
        );
        let inner_h = chat_block()
            .inner(chat_area(&app, Rect::new(0, 0, 40, 40)))
            .height as usize;
        let expected = crate::wrap::total_rows(&text.lines, 40).saturating_sub(inner_h);
        assert_eq!(
            max_scroll_offset_at(&mut app, 40, 40, t1),
            expected,
            "滚动上限必须按同一份（旧）产物算"
        );
        assert_eq!(
            crate::md::render_calls(),
            1,
            "窗口内两处取产物共享缓存、均不重算"
        );
    }

    // ---- 补全浮层（T10 / T11） ----

    /// 渲染成「行 + 该行是否含反显单元格」—— 反显 = 浮层的高亮行。
    fn rows_with_reverse(app: &mut App, w: u16, h: u16) -> Vec<(String, bool)> {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let width = buffer.area().width as usize;
        buffer
            .content()
            .chunks(width)
            .map(|row| {
                let text: String = row.iter().map(|c| c.symbol()).collect();
                let reversed = row.iter().any(|c| c.modifier.contains(Modifier::REVERSED));
                (text, reversed)
            })
            .collect()
    }

    /// 铺满一屏聊天内容，便于观察「浮层盖在上面」。
    fn full_chat_app() -> App {
        let mut app = app_with(CodingView::for_test());
        for i in 0..40 {
            app.transcript
                .push(TranscriptLine::User(format!("CHATMARK-{i}")));
        }
        app
    }

    /// 浮层可见、**盖在 Chat 区域上**（改动只发生在 Chat 内），且不改变布局高度。
    #[test]
    fn test_completion_overlay_covers_chat_without_changing_layout() {
        const W: u16 = 120;
        const H: u16 = 40;
        // 空输入 → 输入区 3 行 + 状态行 1 行 → Chat 外框占 y = 0..36
        const CHAT_BOTTOM: usize = (H - 3 - 1) as usize;

        let mut app = full_chat_app();
        let before = rows_of(&mut app, W, H);

        // 只开浮层，**不动输入框** —— 否则分不清「画面变了」是浮层还是输入造成的。
        app.completion = Some(crate::completion::open("/").unwrap());
        let after = rows_with_reverse(&mut app, W, H);

        let changed: Vec<usize> = before
            .iter()
            .zip(&after)
            .enumerate()
            .filter(|(_, (b, a))| *b != &a.0)
            .map(|(i, _)| i)
            .collect();
        assert!(!changed.is_empty(), "浮层必须真的画出来了");
        assert!(
            changed.iter().all(|&y| y < CHAT_BOTTOM),
            "浮层只允许盖在 Chat 区（y < {CHAT_BOTTOM}），实际改动行 {changed:?}"
        );

        // 三个 pane 的相对位置不变：输入区标题行与状态行**逐字符相同**
        assert_eq!(before[CHAT_BOTTOM], after[CHAT_BOTTOM].0, "输入区未被挤动");
        assert_eq!(
            before[H as usize - 1],
            after[H as usize - 1].0,
            "状态行未被挤动"
        );

        // 浮层内容确实可见，且**盖住了**原本的聊天内容
        let joined: String = after.iter().map(|(t, _)| t.as_str()).collect();
        assert!(joined.contains("/help"), "浮层应列出命令：{joined}");
        assert!(joined.contains("/model"), "浮层应列出 /model");
        let covered = &after[CHAT_BOTTOM - 1].0;
        assert!(
            !covered.contains("CHATMARK"),
            "浮层压在最底部一行之上：{covered}"
        );
    }

    /// 高亮行跟着 `selected` 走（↑↓ 有可见反馈）。
    #[test]
    fn test_completion_highlight_follows_selection() {
        let mut app = full_chat_app();
        app.input.insert_str("/");
        let mut state = crate::completion::open("/").unwrap();
        app.completion = Some(state.clone());

        let first = rows_with_reverse(&mut app, 120, 40);
        let (row0, _) = first.iter().find(|(_, rev)| *rev).expect("应有一行高亮");
        assert!(row0.contains("/help"), "初始高亮第 0 项：{row0}");

        // 下移到 /status（按**名字**定位：命令表增删不该让本用例变红）。
        let items = state.items.clone();
        let target = items
            .iter()
            .position(|i| i.replacement == "/status ")
            .expect("命令表里应有 /status");
        assert!(target > 0, "前置：/status 不是第 0 项");
        for _ in 0..target {
            state.move_down();
        }
        app.completion = Some(state.clone());
        let second = rows_with_reverse(&mut app, 120, 40);
        let (row1, _) = second.iter().find(|(_, rev)| *rev).expect("应有一行高亮");
        assert!(row1.contains("/status"), "下移后高亮 /status：{row1}");
        assert_ne!(row0, row1, "高亮行必须换了一行");

        // 只应有一行高亮
        assert_eq!(
            second.iter().filter(|(_, rev)| *rev).count(),
            1,
            "同时只能高亮一项"
        );
    }

    /// Esc 关浮层后画面回到原样（被盖住的聊天内容重新露出来）。
    #[test]
    fn test_completion_overlay_disappears_on_close() {
        let mut app = full_chat_app();
        let before = rows_of(&mut app, 120, 40);

        app.completion = Some(crate::completion::open("/").unwrap());
        let open = rows_of(&mut app, 120, 40);
        assert_ne!(before, open, "开着浮层时画面不同");

        app.completion = None;
        let closed = rows_of(&mut app, 120, 40);
        assert_eq!(before, closed, "关了浮层画面完全复原");
    }

    /// 条目比 Chat 区还多时也不能画出界（仍留在 Chat 内、行数不变）。
    #[test]
    fn test_completion_overlay_clamps_to_chat_height() {
        const W: u16 = 120;
        const H: u16 = 8;
        // 8 行终端：Chat 占 0..4（4 行）、Input 占 4..7、Status 占 7
        const CHAT_BOTTOM: usize = (H as usize) - 3 - 1;

        let mut app = full_chat_app();
        let before = rows_of(&mut app, W, H);
        app.completion = Some(crate::completion::open("/").unwrap());
        let after = rows_of(&mut app, W, H);

        assert_eq!(after.len(), H as usize, "行数由终端定，浮层不改变布局");
        assert_eq!(after[CHAT_BOTTOM], before[CHAT_BOTTOM], "输入区未被挤动");
        assert_eq!(
            after[H as usize - 1],
            before[H as usize - 1],
            "状态行未被挤动"
        );
        assert!(
            after[..CHAT_BOTTOM].join("\n").contains("/help"),
            "放不下的条目被窗口裁掉，但仍画在 Chat 内：{after:?}"
        );
    }

    // ---- 模态浮层（Prompter 的 TUI 形态）——渲染层单测（循环在 run.rs，不可单测） ----

    fn render<F: FnOnce(&mut Frame)>(w: u16, h: u16, f: F) -> (Vec<String>, Vec<bool>) {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(f).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let width = buffer.area().width as usize;
        let rows: Vec<(String, bool)> = buffer
            .content()
            .chunks(width)
            .map(|row| {
                let text: String = row.iter().map(|c| c.symbol()).collect();
                let reversed = row.iter().any(|c| c.modifier.contains(Modifier::REVERSED));
                (text, reversed)
            })
            .collect();
        (
            rows.iter().map(|(t, _)| t.clone()).collect(),
            rows.iter().map(|(_, r)| *r).collect(),
        )
    }

    #[test]
    fn test_prompt_select_renders_options_and_highlight() {
        let options = vec!["deepseek".to_string(), "openai".to_string()];
        let filtered = vec![0usize, 1];
        let query = InputBuffer::new();
        let (rows, reversed) = render(60, 20, |f| {
            prompt_select(
                f,
                "Select provider",
                &options,
                &filtered,
                1,
                &query,
                8,
                ThemeKind::default().palette(),
            )
        });
        let joined = rows.join("\n");
        assert!(joined.contains("Select provider"), "{joined}");
        assert!(joined.contains("deepseek"), "{joined}");
        assert!(joined.contains("openai"), "{joined}");
        assert!(joined.contains("Esc"), "应有取消提示：{joined}");
        // CJK 占两格 ⇒ 逐格拼出来是「输 入 以…」；断言中文前先去掉空格（ASCII 断言不受影响）。
        assert!(
            joined.replace(' ', "").contains("输入以筛选"),
            "空查询时应显示占位文案（可筛选这件事在这里告诉用户）：{joined}"
        );

        let highlighted: Vec<&String> = rows
            .iter()
            .zip(&reversed)
            .filter(|(_, rev)| **rev)
            .map(|(t, _)| t)
            .collect();
        assert_eq!(highlighted.len(), 1, "只高亮一项");
        assert!(
            highlighted[0].contains("openai"),
            "selected=1 → {highlighted:?}"
        );
    }

    /// 只有**过滤后**的候选被画出来，且高亮按 `filtered` 内的下标算（「高亮在 A、Enter 选中 B」错位的唯一防线）。
    #[test]
    fn test_prompt_select_draws_only_filtered_rows() {
        let options = vec![
            "deepseek/deepseek-chat".to_string(),
            "opencode-go/deepseek-flash".to_string(),
            "minimax/MiniMax-M3".to_string(),
        ];
        let filtered = vec![2usize]; // 只筛中 minimax 那条
        let query = InputBuffer::new();
        let (rows, reversed) = render(60, 20, |f| {
            prompt_select(
                f,
                "Select model",
                &options,
                &filtered,
                0,
                &query,
                8,
                ThemeKind::default().palette(),
            )
        });
        let joined = rows.join("\n");
        assert!(joined.contains("minimax/MiniMax-M3"), "{joined}");
        assert!(
            !joined.contains("deepseek/deepseek-chat"),
            "未筛中的不该画：{joined}"
        );
        assert!(!joined.contains("opencode-go"), "未筛中的不该画：{joined}");

        let highlighted: Vec<&String> = rows
            .iter()
            .zip(&reversed)
            .filter(|(_, rev)| **rev)
            .map(|(t, _)| t)
            .collect();
        assert_eq!(highlighted.len(), 1, "只高亮一项");
        assert!(highlighted[0].contains("minimax"), "{highlighted:?}");
    }

    /// 筛选行画出查询串；**无匹配时画「无匹配」而不是空框**（否则用户看不到自己敲了什么）。
    #[test]
    fn test_prompt_select_shows_query_and_no_match_line() {
        let options = vec!["deepseek".to_string()];

        let mut query = InputBuffer::new();
        query.insert_str("mini");
        let (rows, _) = render(60, 20, |f| {
            prompt_select(
                f,
                "Select model",
                &options,
                &[],
                0,
                &query,
                8,
                ThemeKind::default().palette(),
            )
        });
        let joined = rows.join("\n");
        // CJK 宽字符的空格问题同上一个用例。
        let dense = joined.replace(' ', "");
        assert!(joined.contains("> mini"), "筛选行应显示查询串：{joined}");
        assert!(dense.contains("无匹配"), "{joined}");
        assert!(
            !dense.contains("输入以筛选"),
            "有查询串时不该再显示占位：{joined}"
        );
    }

    #[test]
    fn test_prompt_text_renders_buffer_and_cursor() {
        let mut buf = crate::input::InputBuffer::new();
        buf.insert_str("sk-中文");
        let (rows, pos) = {
            let backend = TestBackend::new(60, 20);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| {
                    prompt_text(
                        f,
                        "API key",
                        Some("deepseek"),
                        &buf,
                        ThemeKind::default().palette(),
                    )
                })
                .unwrap();
            let rows: Vec<String> = {
                let buffer = terminal.backend().buffer().clone();
                let width = buffer.area().width as usize;
                buffer
                    .content()
                    .chunks(width)
                    .map(|row| row.iter().map(|c| c.symbol()).collect())
                    .collect()
            };
            let pos = terminal.backend_mut().get_cursor_position().unwrap();
            (rows, pos)
        };
        let joined = rows.join("\n");
        assert!(joined.contains("API key"), "{joined}");
        assert!(joined.contains("deepseek"), "help 出现在标题里：{joined}");
        // CJK 每个字占两格，第二格是空白衬垫，故不能整串搜 "sk-中文"
        assert!(joined.contains("sk-") && joined.contains('中') && joined.contains('文'));

        // 光标落在输入那一行、列按**显示宽度**算：3 (`sk-`) + 4（两个汉字）= 7；CJK 在 `TestBackend` 里占**两个单元格**，不能数 char。
        let row_idx = rows
            .iter()
            .position(|r| r.contains("sk-"))
            .expect("应能定位输入行");
        let byte = rows[row_idx].find("sk-").unwrap();
        let text_col = display_width(&rows[row_idx][..byte]);
        assert_eq!(pos.y as usize, row_idx, "光标应在输入行上：{pos:?}");
        assert_eq!(
            pos.x as usize,
            text_col + 7,
            "CJK 按显示宽度占两列（不是 char 数）：{pos:?}"
        );
    }

    /// 模态浮层必须**盖在完整界面之上**：其余 pane 一个都不能消失。
    #[test]
    fn test_ui_with_modal_keeps_panes_and_overlays_on_top() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("hello".into()));
        let options = vec!["deepseek".to_string(), "openai".to_string()];
        let filtered = vec![0usize, 1];
        let query = InputBuffer::new();

        let rows = {
            let backend = TestBackend::new(80, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| {
                    ui_with_modal(
                        f,
                        &mut app,
                        Modal::Select {
                            prompt: "Select provider",
                            options: &options,
                            filtered: &filtered,
                            selected: 0,
                            query: &query,
                            page_size: 8,
                        },
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            let width = buffer.area().width as usize;
            buffer
                .content()
                .chunks(width)
                .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let joined = rows.join("\n");
        assert!(joined.contains(" Chat "), "Chat 仍在：{joined}");
        assert!(joined.contains(" Input "), "Input 仍在：{joined}");
        assert!(joined.contains("deepseek-chat"), "状态行仍在：{joined}");
        assert!(joined.contains("Select provider"), "浮层在：{joined}");
        assert!(joined.contains("openai"), "选项在：{joined}");
    }

    /// 文本模态同样不许擦掉底下的界面。
    #[test]
    fn test_ui_with_text_modal_keeps_panes() {
        let mut app = app_with(CodingView::for_test());
        let buf = crate::input::InputBuffer::new();
        let rows = {
            let backend = TestBackend::new(80, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| {
                    ui_with_modal(
                        f,
                        &mut app,
                        Modal::Text {
                            prompt: "API key",
                            help: None,
                            input: &buf,
                        },
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            let width = buffer.area().width as usize;
            buffer
                .content()
                .chunks(width)
                .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let joined = rows.join("\n");
        assert!(joined.contains(" Chat "), "{joined}");
        assert!(joined.contains("deepseek-chat"), "{joined}");
        assert!(joined.contains("API key"), "{joined}");
    }

    #[test]
    fn test_window_start_keeps_selection_visible() {
        assert_eq!(window_start(0, 3, 5), 0, "全放得下 → 从头开始");
        assert_eq!(window_start(1, 10, 4), 0, "选中项还在窗口内");
        assert_eq!(window_start(4, 10, 4), 1, "选中项贴窗口底");
        assert_eq!(window_start(9, 10, 4), 6, "到头夹住，不越尾");
        assert_eq!(window_start(0, 0, 0), 0, "空列表不 panic");
    }

    // ---- 主题：整屏背景铺色与 `Clear` 之后的补铺（T5b） ----

    /// 渲染一帧 `draw::ui`，返回**整块**缓冲（含每个格子的样式）。
    fn buffer_of(app: &mut App, w: u16, h: u16) -> Buffer {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    /// 该格子是否是**宽字符的尾随列**（ratatui 把它 `reset()` 成 `Color::Reset`，无法补铺，故逐格断言时跳过）。
    fn is_wide_trailing(buf: &Buffer, i: usize) -> bool {
        let width = buf.area().width as usize;
        if width == 0 || i.is_multiple_of(width) {
            return false;
        }
        Span::raw(buf.content()[i - 1].symbol()).width() > 1
    }

    /// 缓冲的每个格子都必须铺上主题 `bg`（宽字符尾随列除外）；逐格比对而非抽查，漏掉的恰好总是边角。
    fn assert_screen_bg(buf: &Buffer, palette: Palette, ctx: &str) {
        for (i, cell) in buf.content().iter().enumerate() {
            if is_wide_trailing(buf, i) {
                continue;
            }
            let (x, y) = buf.pos_of(i);
            assert_eq!(
                cell.bg, palette.bg,
                "{ctx}：格子 ({x},{y}) 的 bg 不是主题 bg（{:?}）",
                palette.bg
            );
        }
    }

    /// **整屏背景铺色**：含顶边框行、输入框内区、状态行在内的**每个**格子都是 `bg`。
    #[test]
    fn test_ui_paints_theme_bg_everywhere() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("hello".into()));
        app.transcript
            .push(TranscriptLine::Assistant("hi there **bold**".into()));
        let palette = ThemeKind::default().palette();

        // 多尺寸：小（刚过 MIN_*）、常规、宽 —— 边角与输入框内区都覆盖到。
        for (w, h) in [(MIN_WIDTH, MIN_HEIGHT), (80, 24), (120, 40)] {
            let buf = buffer_of(&mut app, w, h);
            assert_screen_bg(&buf, palette, &format!("ui {w}x{h}"));
        }
    }

    /// **`Clear` 之后必须补铺背景**：模态浮层区域内仍是主题 `bg`（否则屏上一个与主题不一致的矩形）。
    #[test]
    fn test_modal_overlay_uses_theme_bg_not_default() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("hello".into()));
        let palette = ThemeKind::default().palette();
        let options: Vec<String> = (0..6).map(|i| format!("option-{i}")).collect();
        let filtered: Vec<usize> = (0..options.len()).collect();
        let query = crate::input::InputBuffer::new();

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                ui_with_modal(
                    f,
                    &mut app,
                    Modal::Select {
                        prompt: "模型",
                        options: &options,
                        filtered: &filtered,
                        selected: 0,
                        query: &query,
                        page_size: 5,
                    },
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();

        // 整屏仍是主题 bg（浮层区域也包括在内 —— 这就是「不黑洞」的判据）。
        assert_screen_bg(&buf, palette, "ui_with_modal Select");
        // 前置：浮层真的画出来了（否则上面的断言对“没有浮层”也成立）。
        let joined: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(joined.contains("option-0"), "浮层应列出候选：{joined}");
    }

    /// **切主题整屏换色**：同一个 `App` 走 `set_theme` 后整屏 `bg` 跟着换（走生产路径，钉住 `ui` 从 `App.theme` 取色）。
    #[test]
    fn test_theme_switch_repaints_whole_screen_bg() {
        let palette_a = ThemeKind::default().palette();
        let palette_b = ThemeKind::Nord.palette();
        assert_ne!(palette_a.bg, palette_b.bg, "前置：两套主题的 bg 必须不同");

        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("hello".into()));

        let buf_a = buffer_of(&mut app, 80, 24);
        assert_screen_bg(&buf_a, palette_a, "主题 A");

        app.set_theme(ThemeKind::Nord);
        let buf_b = buffer_of(&mut app, 80, 24);
        assert_screen_bg(&buf_b, palette_b, "主题 B");

        assert_ne!(
            buf_a.content()[0].bg,
            buf_b.content()[0].bg,
            "换主题必须整屏换色"
        );
    }

    /// **chrome 槽位正确**：各类 transcript 条目的 fg 取自对应槽位（直接产出行再逐 span 取样式，比在字符画里找格子更稳）。
    #[test]
    fn test_push_non_assistant_uses_chrome_slots() {
        let palette = ThemeKind::default().palette();
        let width = 80;
        let lines = |item: &TranscriptLine| {
            let mut out: Vec<Line<'static>> = Vec::new();
            push_non_assistant(&mut out, item, width, true, palette);
            out
        };
        // 首行首 span 的 fg。
        let first_fg = |lines: &[Line<'static>]| lines[0].spans[0].style.fg;

        // 用户消息前缀 `> ` → `user`
        let user = lines(&TranscriptLine::User("hello".into()));
        assert_eq!(user[0].spans[0].content, "> ");
        assert_eq!(first_fg(&user), Some(palette.user), "用户前缀应取 `user`");

        // 思考 → `muted` + ITALIC
        let thinking = lines(&TranscriptLine::Thinking("想一下".into()));
        assert_eq!(
            first_fg(&thinking),
            Some(palette.muted),
            "思考行应取 `muted`"
        );
        assert!(
            thinking[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::ITALIC),
            "思考行必须保持斜体"
        );

        // 工具成功 `✓` → `ok`；行动块本身仍是 `muted`
        let ok_line = lines(&TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "read".into(),
            summary: "a.rs".into(),
            result: None,
            success: true,
        });
        let ok_marks: Vec<_> = ok_line[0]
            .spans
            .iter()
            .filter(|s| s.content == "✓")
            .collect();
        assert_eq!(ok_marks.len(), 1, "成功工具行应有一个 ✓");
        assert_eq!(ok_marks[0].style.fg, Some(palette.ok), "✓ 应取 `ok`");
        assert_eq!(
            ok_line[0].spans[0].style.fg,
            Some(palette.muted),
            "行动块前缀应取 `muted`"
        );

        // 工具失败 `✗` → `fail`；失败结果首行也是 `fail`
        let fail_line = lines(&TranscriptLine::Tool {
            id: ToolCallId("c2".into()),
            name: "bash".into(),
            summary: "false".into(),
            result: Some("boom".into()),
            success: false,
        });
        let fail_marks: Vec<_> = fail_line[0]
            .spans
            .iter()
            .filter(|s| s.content == "✗")
            .collect();
        assert_eq!(fail_marks.len(), 1, "失败工具行应有一个 ✗");
        assert_eq!(fail_marks[0].style.fg, Some(palette.fail), "✗ 应取 `fail`");
        assert_eq!(
            fail_line[1].spans[0].style.fg,
            Some(palette.fail),
            "失败结果首行应取 `fail`"
        );

        // `Error: ` 前缀 → `fail`（行首还多一根 `fail` 色竖线）
        let err = lines(&TranscriptLine::Error("坏了".into()));
        assert_eq!(err[0].spans[0].content, "▌");
        assert_eq!(err[0].spans[1].content, "Error: ");
        assert_eq!(
            err[0].spans[1].style.fg,
            Some(palette.fail),
            "`Error: ` 前缀应取 `fail`"
        );

        // System 行 → `muted`
        let sys = lines(&TranscriptLine::System("提示".into()));
        assert_eq!(first_fg(&sys), Some(palette.muted), "System 行应取 `muted`");
    }

    // ---- T14：选区接线 ----

    /// **`chat_inner_rect` 的原点与尺寸**：`Borders::TOP` ⇒ 无左右竖线 ⇒ `x == 0`；顶板标题线占第 0 行 ⇒ `y == 1`；宽 == 终端宽。
    #[test]
    fn chat_inner_rect_origin_is_title_line_plus_one() {
        let app = app_with(CodingView::for_test());
        let (w, h) = (80u16, 24u16);
        let rect = chat_inner_rect(&app, w, h).expect("正常尺寸应有内区");
        assert_eq!(rect.x, 0, "无左右竖线 ⇒ 内区 x 从 0 起");
        assert_eq!(rect.y, 1, "标题线占第 0 行 ⇒ 内区 y == 1");
        assert_eq!(rect.width, w, "内区宽 == 终端宽");
    }

    /// **与 `chat_viewport` 同源**（两者都经 `chat_inner`，不得各写一条链）。
    #[test]
    fn chat_inner_rect_agrees_with_viewport() {
        let app = app_with(CodingView::for_test());
        for (w, h) in [(MIN_WIDTH, MIN_HEIGHT), (80, 24), (120, 40), (200, 60)] {
            let (vw, vh) = chat_viewport(&app, w, h);
            let rect = chat_inner_rect(&app, w, h).expect("该尺寸应有内区");
            assert_eq!(rect.width.max(1), vw, "({w},{h}) 宽不同源");
            assert_eq!(rect.height, vh, "({w},{h}) 高不同源");
        }
        // 低于 MIN ⇒ 两侧都对 None / (0,0)。
        assert!(chat_inner_rect(&app, MIN_WIDTH - 1, 20).is_none());
        assert_eq!(chat_viewport(&app, MIN_WIDTH - 1, 20), (0, 0));
        assert!(chat_inner_rect(&app, 80, MIN_HEIGHT - 1).is_none());
        assert_eq!(chat_viewport(&app, 80, MIN_HEIGHT - 1), (0, 0));
    }

    /// **空 transcript ⇒ 引言**（引言是布局的第 0 块，`window_lines` 与 `draw_transcript` 同源）。
    #[test]
    fn window_lines_yields_intro_when_empty() {
        let mut app = app_with_intro(CodingView::for_test());
        app.sync_scroll_state(80, 24, Instant::now());
        let (lines, _) = window_lines(&app, 0, 10);
        // 4 行 logo、5 行信息取大 ⇒ 5 行正文 + 1 空行 + 1 提示行。
        assert_eq!(lines.len(), 7, "引言的固定行数：{lines:?}");
        let text =
            |i: usize| -> String { lines[i].spans.iter().map(|s| s.content.as_ref()).collect() };
        assert!(text(0).contains("YuShan"), "首行带品牌：{}", text(0));
        assert!(text(0).contains('v'), "首行带版本号：{}", text(0));

        // 实际渲染也应出现同一句。
        let rows = rows_of(&mut app, 80, 24);
        assert!(rows.iter().any(|r| r.contains("YuShan")), "渲染应包含引言");
    }

    /// **引言不随输入消失**：首条消息进来后，引言仍是滚动内容的第 0 块（被顶出视窗但能滚回来）。
    #[test]
    fn intro_stays_in_scroll_content_after_first_message() {
        let mut app = app_with_intro(CodingView::for_test());
        for i in 0..40 {
            app.transcript.push(TranscriptLine::User(format!("问 {i}")));
        }
        let state = app.sync_scroll_state(80, 24, Instant::now());
        assert!(state.max_scroll > 0, "前置：内容超过一屏");

        // 贴底（跟着输出）：引言已被顶出视窗。
        let bottom = rows_of(&mut app, 80, 24);
        assert!(
            !bottom.iter().any(|r| r.contains("YuShan")),
            "贴底时引言不该还占着视窗：{bottom:?}"
        );

        // 滚到顶：引言回来了，且是**最顶上那几行**。
        app.follow = false;
        app.scroll_offset = state.max_scroll;
        let top = rows_of(&mut app, 80, 24);
        let joined = top.join("\n");
        assert!(joined.contains("YuShan"), "滚到顶必须能看见引言：{joined}");
        assert!(
            joined.contains("cwd:"),
            "引言的信息也随它一起回来：{joined}"
        );
    }

    /// **山绿、海蓝**：logo 的水波行必须**两段两个颜色** —— 山体 `land`、水面 `sea`。
    #[test]
    fn intro_logo_paints_land_green_and_sea_blue() {
        let app = app_with_intro(CodingView::for_test());
        let p = ThemeKind::default().palette();
        let lines = intro_lines(&app, 80, p);
        // 最后一行 logo（水波行）：首段是山体、次段是水面。
        let sea_row = &lines[LOGO.len() - 1];
        let fgs: Vec<Option<ratatui::style::Color>> =
            sea_row.spans.iter().map(|s| s.style.fg).collect();
        assert_eq!(fgs[0], Some(p.land), "山体用 land");
        assert_eq!(fgs[1], Some(p.sea), "水面用 sea");
        assert_ne!(p.land, p.sea, "绿与蓝必须是两个色位");

        // 纯山峰行：山体段在最前（水面段为空但仍在位，不制造额外颜色）。
        assert_eq!(lines[0].spans[0].style.fg, Some(p.land), "山体在最前");
        assert_eq!(lines[0].spans[1].content.as_ref(), "", "首行无水面");
    }

    /// 窄于 [`INTRO_MIN_COLS`] ⇒ 退回纯文字（无 logo），且**信息一条不少**。
    #[test]
    fn intro_falls_back_to_text_on_narrow_terminal() {
        let app = app_with_intro(CodingView::for_test());
        let p = ThemeKind::default().palette();
        let narrow = intro_lines(&app, INTRO_MIN_COLS - 1, p);
        let wide = intro_lines(&app, 80, p);
        // 窄屏没有 logo ⇒ 行数更少（5 信息 + 空行 + 提示 = 7）；宽屏 = max(4 行 logo, 5 信息) + 空 + 提示 = 7。
        assert!(
            narrow.len() <= wide.len(),
            "窄屏不得比宽屏更长（没有 logo）：{} vs {}",
            narrow.len(),
            wide.len()
        );
        assert!(
            !narrow
                .iter()
                .any(|l| l.spans.iter().any(|s| s.content.contains("  /\\"))),
            "窄屏不得出现 logo 山形：{narrow:?}"
        );
        for lines in [&narrow, &wide] {
            let joined: String = lines
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(joined.contains("YuShan"), "品牌不得丢：{joined}");
            assert!(joined.contains("model:"), "模型行不得丢：{joined}");
            assert!(joined.contains("cwd:"), "目录行不得丢：{joined}");
            assert!(joined.contains("/resume"), "可发现性入口不得丢：{joined}");
        }
    }

    /// 引言提示行按内区宽截断：宽于 `width` 时不得原样输出（否则宽字形坐到最后一列 ⇒ 右半格画进侧栏左框）。
    #[test]
    fn intro_tip_never_exceeds_inner_width() {
        for w in 8usize..=80 {
            let tip = intro_tip(w);
            assert!(
                display_width(&tip) <= w,
                "w={w}：提示行宽 {} 超过内区宽（{tip:?}）",
                display_width(&tip)
            );
        }
        // 宽度够时一个字节也不删（截断不得成为默认形态）。
        assert_eq!(intro_tip(display_width(INTRO_TIP)), INTRO_TIP);
        assert_eq!(intro_tip(80), INTRO_TIP);
    }

    /// 输入框选区高亮必须落在**它自己的字上**（与 Chat 选区同一口径）；断言用**列区间**（宽字符续格在 `Buffer` 里是空格，找子串必然找不到）。
    #[test]
    fn input_selection_highlights_exactly_the_selected_glyphs() {
        const W: u16 = 40;
        const H: u16 = 20;
        let mut app = app_with(CodingView::for_test());
        app.input.insert_str("中文abc");
        app.input.select_all();
        let buf = {
            let backend = TestBackend::new(W, H);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| ui(f, &mut app)).unwrap();
            terminal.backend().buffer().clone()
        };

        // 输入框内区首行：找画了文字的那一行（反显前先确认有内容）。
        let mut hits: Vec<(u16, u16)> = Vec::new();
        for y in 0..H {
            for x in 0..W {
                if buf[(x, y)].modifier.contains(Modifier::REVERSED) {
                    hits.push((x, y));
                }
            }
        }
        assert!(!hits.is_empty(), "全选后必须有高亮格");
        let y = hits[0].1;
        assert!(hits.iter().all(|h| h.1 == y), "单行输入应只高亮一行");

        // 「中文」= 4 列 + 「abc」= 3 列 ⇒ 内区 0..7；只列首格与半角格（续格不被 diff-writer 写出，不承载样式）。
        let cols: Vec<u16> = hits.iter().map(|h| h.0).collect();
        assert_eq!(cols, vec![1, 3, 5, 6, 7], "高亮列区间不对：{cols:?}");
    }

    /// 无选区时 **一格**都不反显（否则“全选框”会永久挂在输入框上）。
    #[test]
    fn input_without_selection_has_no_highlight() {
        const W: u16 = 40;
        const H: u16 = 20;
        let mut app = app_with(CodingView::for_test());
        app.input.insert_str("abc");
        let backend = TestBackend::new(W, H);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let count = buf
            .content()
            .iter()
            .filter(|c| c.modifier.contains(Modifier::REVERSED))
            .count();
        assert_eq!(count, 0, "无选区时全屏不得有 REVERSED 格");
    }

    /// 渲染一帧就会把折行宽度写回缓冲 —— 方向键的视觉行移动靠它。
    #[test]
    fn render_records_input_wrap_width() {
        const W: u16 = 40;
        const H: u16 = 20;
        let mut app = app_with(CodingView::for_test());
        assert_eq!(app.input.wrap_width, None, "初始未知");
        let _ = rows_of(&mut app, W, H);
        assert_eq!(
            app.input.wrap_width,
            Some(W as usize - 2),
            "内区宽 = 总宽 − 边框"
        );
    }
    /// 同一轮内「正文 → 思考 → 正文」必须画成**一条**正文：provider 可在正文中途插入 `reasoning_content`，按「末尾同类型」归并会让后半截新起一条、从新行开始排版（断言取行宽分布）。
    #[test]
    fn interleaved_thinking_does_not_split_assistant_text() {
        // 单段长正文：段内没有任何换行，折出来的非末行必须填满。
        let head = "长段落被切成两行的原因我已在代码里定位到，直接给结论：TUI 里长段落被切成两行，\
                    是因为 assistant 正文不做预折行，而交给 ratatui 的 Paragraph 按 Chat 内区宽度";
        let tail = "软折行；一段内容超过这个宽度时，就会折成两个视觉行。";
        let (w, h) = (120u16, 30u16);
        let mut app = app_with(CodingView::for_test());
        app.apply_event(ev(AgentEvent::ModelTextDelta { text: head.into() }));
        app.apply_event(ev(AgentEvent::ModelThinkingDelta {
            text: "先想一下怎么解释。".into(),
        }));
        app.apply_event(ev(AgentEvent::ModelTextDelta { text: tail.into() }));

        // 归并的形态：一条正文（思考条目不参与正文归并）。
        let assistants: Vec<&String> = app
            .transcript
            .iter()
            .filter_map(|l| match l {
                TranscriptLine::Assistant(s) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(
            assistants.len(),
            1,
            "同一条消息的正文不得被思考增量切成两条"
        );
        assert_eq!(assistants[0], &format!("{head}{tail}"));

        // 渲染形态：正文折出的非末行必须填满。
        let inner_w = chat_block()
            .inner(chat_area(&app, Rect::new(0, 0, w, h)))
            .width as usize;
        let rows = rows_of(&mut app, w, h);
        let body_rows: Vec<&String> = rows
            .iter()
            .skip(1) // Chat 标题行
            .filter(|r| !r.trim().is_empty())
            .take_while(|r| !r.trim_start().starts_with('✓') && !r.trim_start().starts_with('╭'))
            .collect();
        assert!(body_rows.len() >= 2, "长正文必须折行：{body_rows:?}");
        for row in &body_rows[..body_rows.len() - 1] {
            let used = row.trim_end().chars().count();
            assert!(
                used >= inner_w * 9 / 10,
                "折出的行必须填满（内宽 {inner_w}，实际 {used}）：{row:?}"
            );
        }
    }

    // ── 右侧栏几何（`frame_areas` / `side_width` / 侧栏两栏对半） ─────────────

    /// 测试用 `App`：`panel_visible` 指定开关态（复用 [`app_with`] 的构造）。
    fn app_with_panel(panel_visible: bool) -> App {
        let mut app = app_with(CodingView::for_test());
        app.panel_visible = panel_visible;
        app
    }

    /// 同一帧内两次 [`frame_areas`] 必须逐字段相同（防「滚动按 A、画面按 B」），故它必须是**纯函数**。
    #[test]
    fn frame_areas_is_idempotent_within_a_frame() {
        for visible in [false, true] {
            for (w, h) in [(80u16, 40u16), (30, 25), (22, 10)] {
                let app = app_with_panel(visible);
                let total = Rect::new(0, 0, w, h);
                let a = frame_areas(&app, total);
                let b = frame_areas(&app, total);
                assert_eq!(a.chat, b.chat, "chat 漂移（w={w} h={h}）");
                assert_eq!(a.input, b.input, "input 漂移（w={w} h={h}）");
                assert_eq!(a.status, b.status, "status 漂移（w={w} h={h}）");
                assert_eq!(a.side, b.side, "side 漂移（w={w} h={h}）");
            }
        }
    }

    /// 窄屏下几何**退化但不破**：宽度守恒、Chat 不低于 [`MIN_WIDTH`]、侧栏要么不画要么不低于 [`SIDE_MIN_WIDTH`]、三段高度合起来仍是整屏高。
    #[test]
    fn frame_areas_degrades_cleanly_on_narrow_screens() {
        const H: u16 = 40;
        for w in [10u16, 11, 20, 21, 22, 31, 40, 80] {
            for visible in [false, true] {
                let app = app_with_panel(visible);
                let a = frame_areas(&app, Rect::new(0, 0, w, H));
                let side_w = a.side.map_or(0, |r| r.width);
                assert_eq!(
                    a.chat.width + side_w,
                    w,
                    "宽度必须守恒（w={w} visible={visible}）：chat {} + side {side_w}",
                    a.chat.width
                );
                assert!(
                    a.chat.width >= MIN_WIDTH,
                    "Chat 不得低于最小宽 {MIN_WIDTH}（w={w} visible={visible}）：{}",
                    a.chat.width
                );
                if let Some(side) = a.side {
                    assert!(
                        side.width >= SIDE_MIN_WIDTH,
                        "不许出现 1–{SIDE_MIN_WIDTH} 列的碎条（w={w} visible={visible}）：{}",
                        side.width
                    );
                }
                assert_eq!(
                    a.chat.height + a.input.height + a.status.height,
                    H,
                    "三段高度必须铺满整屏（w={w} visible={visible}）"
                );
                // 侧栏只在**显式打开**时出现；关态即便宽度够也必须是 `None`。
                assert_eq!(
                    a.side.is_some(),
                    visible && w >= 22,
                    "开合与窄屏两条判据（w={w}）"
                );
            }
        }
        // 低于 `MIN_WIDTH` 的整屏宽（`ui_with` 本就不渲染）：`saturating_sub` 必须夹到 0，普通减法会下溢 panic。
        for w in [0u16, 4, 9] {
            let app = app_with_panel(true);
            let a = frame_areas(&app, Rect::new(0, 0, w, H));
            assert_eq!(a.side, None, "w={w} 低于 MIN_WIDTH ⇒ 不得有侧栏");
        }
    }

    /// 侧栏开着时 Chat 内区宽恒为偶数（奇数宽下宽字符会跨进侧栏左框列）。
    #[test]
    fn chat_inner_width_stays_even_when_sidebar_is_open() {
        const H: u16 = 40;
        for w in 22u16..=140 {
            let app = app_with_panel(true);
            let a = frame_areas(&app, Rect::new(0, 0, w, H));
            let inner_w = chat_block().inner(a.chat).width;
            assert_eq!(
                inner_w % 2,
                0,
                "w={w}：Chat 内区必须偶数宽（实得 {inner_w}），否则宽字符跨进侧栏"
            );
            assert_eq!(
                a.chat.x + a.chat.width,
                a.side.expect("w={w} 应有侧栏").x,
                "w={w}：Chat 与侧栏必须紧邻无缝隙"
            );
        }
        // 侧栏关着时**不动** Chat 宽度（无侧栏可挡，保持整宽）。
        for w in [23u16, 41, 55] {
            let app = app_with_panel(false);
            let a = frame_areas(&app, Rect::new(0, 0, w, H));
            assert_eq!(a.chat.width, w, "w={w}：关态不得收窄 Chat");
        }
    }

    /// 真渲染：CJK 长行不得在侧栏左框列写出任何字节。
    #[test]
    fn cjk_transcript_never_paints_into_sidebar_border_column() {
        // 只用侧栏取满 30 列（Chat 不被压窄）的宽度：退化档另有用例覆盖。
        for w in [55u16, 57, 79, 81, 101] {
            let mut app = app_with_panel(true);
            app.transcript.push(TranscriptLine::User("字".repeat(60)));
            app.view.panel = PanelView {
                todos: vec![crate::view::TodoLine {
                    mark: crate::view::RowMark::Plain,
                    text: "t".into(),
                }],
                ..PanelView::default()
            };
            let backend = TestBackend::new(w, 14);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| ui(f, &mut app)).unwrap();
            let buf = terminal.backend().buffer().clone();
            let side = frame_areas(&app, Rect::new(0, 0, w, 14))
                .side
                .expect("应有侧栏");
            let border_x = side.x;
            for y in side.y..side.bottom() {
                let sym = buf[(border_x, y)].symbol();
                // 侧栏自己的边框字符（含上下框转角）总是允许的。
                if matches!(sym, "│" | "╭" | "╰" | "╮" | "╯" | "─") {
                    continue;
                }
                panic!("w={w} y={y}：侧栏左框列被正文盖成 {sym:?}");
            }
        }
    }

    /// 侧栏左框列的**左邻列**（Chat 内区最后一列）不得坐宽字形：终端会把它右半格画进边框列，而 `Buffer::diff`
    /// 又按宽度跳过续格 ⇒ 那列的 `│` 永不下发（用户看到的「文字挡住边框」）。覆盖中英混排与引言。
    #[test]
    fn chat_last_column_never_holds_a_wide_glyph() {
        let mixed = "abc 中文 def 中文 ghi 中文 jkl 中文 mno 中文 pqr 中文 stu 中文";
        let mut cases: Vec<(&str, Option<TranscriptLine>)> = vec![
            ("intro", None),
            ("user", Some(TranscriptLine::User(mixed.into()))),
            ("assistant", Some(TranscriptLine::Assistant(mixed.into()))),
            ("error", Some(TranscriptLine::Error(mixed.into()))),
            ("system", Some(TranscriptLine::System(mixed.into()))),
            (
                "tool",
                Some(TranscriptLine::Tool {
                    id: ToolCallId("c1".into()),
                    name: "bash".into(),
                    summary: mixed.into(),
                    result: None,
                    success: true,
                }),
            ),
        ];
        cases.push((
            "markdown",
            Some(TranscriptLine::Assistant(format!(
                "### {mixed}\n\n{mixed}\n\n- {mixed}"
            ))),
        ));
        let mut hits: Vec<String> = Vec::new();
        for (label, item) in &cases {
            for w in 22u16..=140 {
                let mut app = app_with_panel(true);
                match item {
                    Some(line) => app.transcript.push(line.clone()),
                    None => app.show_intro = true,
                }
                let buf = buffer_of(&mut app, w, 24);
                let a = frame_areas(&app, Rect::new(0, 0, w, 24));
                let Some(side) = a.side else { continue };
                for y in side.top()..side.bottom() {
                    let cell = &buf[(side.x - 1, y)];
                    if cell.cell_width() > 1 {
                        hits.push(format!("{label} w={w} y={y} sym={:?}", cell.symbol()));
                        break;
                    }
                }
            }
        }
        assert!(
            hits.is_empty(),
            "Chat 最后一列坐着宽字形（会盖掉侧栏左框）共 {} 例：\n{}",
            hits.len(),
            hits.join("\n")
        );
    }

    /// [`side_width`] 的**单元级**对照：把边界值逐点钉死（集成口径见 [`frame_areas_degrades_cleanly_on_narrow_screens`]）。
    #[test]
    fn side_width_clamps_and_respects_minimum() {
        // 余额充足 ⇒ 封顶在 SIDE_WIDTH。
        assert_eq!(side_width(80), 30);
        assert_eq!(side_width(40), 30);
        // 余额不足 ⇒ 收窄侧栏、保住 Chat 的 MIN_WIDTH。
        assert_eq!(side_width(35), 25);
        assert_eq!(side_width(30), 20);
        // 恰好落在 SIDE_MIN_WIDTH 上 ⇒ 保留。
        assert_eq!(side_width(22), 12);
        // 再窄 1 列就低于可读下限 ⇒ 归 0（整屏让给 Chat）。
        assert_eq!(side_width(21), 0);
        assert_eq!(side_width(20), 0);
        assert_eq!(side_width(11), 0);
        assert_eq!(side_width(10), 0);
        // 低于 `MIN_WIDTH` ⇒ 必须由 `saturating_sub` 夹到 0（普通减法会下溢）。
        assert_eq!(side_width(9), 0);
        assert_eq!(side_width(0), 0);
    }

    /// 侧栏三格 `50/50/Length(4)`：高度和恒等于侧栏区高、第三格恒 4 行、前两格差 ≤ 1 —— 「不需奇偶补偿」的证据；两层断言（`Layout` 性质 + 生产路径回读边框行）。
    #[test]
    fn sidebar_halves_share_height_exactly() {
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let view = sidebar_view(crate::view::PanelView::default());
        for h in [7u16, 10, 12, 20, 25, 36, 41] {
            // ① `Layout` 自身的性质。
            let v = Layout::vertical([
                Constraint::Percentage(50),
                Constraint::Percentage(50),
                Constraint::Length(LOOP_GOAL_SECTION_HEIGHT),
            ])
            .split(Rect::new(0, 0, 30, h));
            assert_eq!(
                v[0].height + v[1].height + v[2].height,
                h,
                "三格高度和必须等于侧栏区高（h={h}）：{} + {} + {}",
                v[0].height,
                v[1].height,
                v[2].height
            );
            assert_eq!(
                v[2].height, LOOP_GOAL_SECTION_HEIGHT,
                "第三格恒 4 行（h={h}）"
            );
            assert!(
                v[0].height >= v[1].height,
                "上栏不得少于下栏（h={h}）：{} vs {}",
                v[0].height,
                v[1].height
            );
            assert!(
                v[0].height - v[1].height <= 1,
                "前两格高度差不得超过 1 行（h={h}）：{} vs {}",
                v[0].height,
                v[1].height
            );
        }

        // ② 生产路径：三个框的顶边框行号即三格的 `top`（只取每格都 ≥ 3 行的尺寸）。
        for h in [10u16, 12, 20, 25, 36, 41] {
            let backend = TestBackend::new(30, h);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| draw_sidebar(f, f.area(), &view, palette))
                .unwrap();
            let buf = terminal.backend().buffer().clone();
            let tops: Vec<usize> = buf
                .content()
                .chunks(30)
                .enumerate()
                .filter(|(_, row)| row[0].symbol() == "╭")
                .map(|(y, _)| y)
                .collect();
            assert_eq!(tops.len(), 3, "应恰好三个框（h={h}）：{tops:?}");
            let first = |y: usize| buf.content()[y * 30].symbol().to_string();
            assert_eq!(
                first(tops[1] - 1),
                "╰",
                "上框必须在次框之前闭合（h={h}）：第 {} 行是 {:?}",
                tops[1] - 1,
                first(tops[1] - 1)
            );
            assert_eq!(
                first(tops[2] - 1),
                "╰",
                "次框必须在末框之前闭合（h={h}）：第 {} 行是 {:?}",
                tops[2] - 1,
                first(tops[2] - 1)
            );
            assert_eq!(
                first(h as usize - 1),
                "╰",
                "末框底边框必须落在最后一行（h={h}）—— 三格合起来正好铺满"
            );
            assert_eq!(
                h as usize - tops[2],
                LOOP_GOAL_SECTION_HEIGHT as usize,
                "末框高必须恒为 4 行（h={h}）"
            );
            let (upper, lower) = (tops[1] - tops[0], tops[2] - tops[1]);
            assert!(
                upper >= lower,
                "上栏不得少于下栏（h={h}）：{upper} vs {lower}"
            );
            assert!(
                upper - lower <= 1,
                "前两格高度差不得超过 1 行（h={h}）：{upper} vs {lower}"
            );
        }
    }

    /// M1：三格高度和 == 侧栏区高、第三格恒 4、前两格差 ≤ 1；侧栏区 36（终端 40）⇒ `[16,16,4]`。不断言「前两格各 ≥ 1」（侧栏区 5 实测给 `[1,0,4]`）。
    #[test]
    fn sidebar_third_section_shares_height_exactly() {
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let view = sidebar_view(PanelView::default());
        for h in [10u16, 12, 20, 25, 36, 41] {
            // ① 生产路径：从缓冲区回读三个框的顶 / 底边框行，得到三格实高。
            let buf = sidebar_buffer(30, h, Rect::new(0, 0, 30, h), &view, palette);
            let rows = buffer_rows(&buf);
            let tops: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.starts_with('╭'))
                .map(|(y, _)| y)
                .collect();
            let bottoms: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.starts_with('╰'))
                .map(|(y, _)| y)
                .collect();
            assert_eq!(tops.len(), 3, "应恰好三个框（H={h}）：{tops:?}");
            assert_eq!(bottoms.len(), 3, "应恰好三个底边框（H={h}）：{bottoms:?}");
            let heights: Vec<usize> = tops
                .iter()
                .zip(bottoms.iter())
                .map(|(t, b)| b + 1 - t)
                .collect();
            assert_eq!(
                heights.iter().sum::<usize>(),
                h as usize,
                "三格高度和必须等于侧栏区高（H={h}）：{heights:?}"
            );
            assert_eq!(
                heights[2], LOOP_GOAL_SECTION_HEIGHT as usize,
                "第三格恒为 4 行（H={h}）：{heights:?}"
            );
            assert!(
                heights[0].abs_diff(heights[1]) <= 1,
                "前两格高度差不得超过 1 行（H={h}）：{heights:?}"
            );
            assert_eq!(
                heights[0] + heights[1],
                h as usize - LOOP_GOAL_SECTION_HEIGHT as usize,
                "前两格只能是侧栏区高减去第三格 4 行（H={h}）：{heights:?}"
            );
            if h == 36 {
                assert_eq!(
                    heights,
                    vec![16, 16, 4],
                    "侧栏区 36（终端 40）⇒ 三格 16/16/4"
                );
            }
            // ② `Layout` 自身口径同源（第三格高度约束 + 前两格等分）。
            let rects = sidebar_rows(Rect::new(0, 0, 30, h));
            let got: Vec<usize> = rects.iter().map(|r| r.height as usize).collect();
            assert_eq!(got, heights, "Layout 口径与屏上实高必须一致（H={h}）");
        }
    }

    /// M3/N2：第三格两行各归其位 —— 第 1 行 loop、第 2 行 goal。
    #[test]
    fn sidebar_loop_goal_section_renders_two_lines() {
        const W: u16 = 40;
        const H: u16 = 20;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let mut view = sidebar_view(PanelView::default());
        view.loop_state = Some(LoopView {
            interval: "5m".to_string(),
            next_label: Some("14 分后".to_string()),
        });
        view.goal = Some(GoalView {
            text: "修好 flaky 测试".to_string(),
            turns: 3,
            cap: 200,
        });

        let buf = sidebar_buffer(W, H, Rect::new(0, 0, W, H), &view, palette);
        let rows = buffer_rows(&buf);
        let text = rows.join("\n");

        let top = rows
            .iter()
            .position(|r| r.contains(" Loop / Goal "))
            .expect("第三格标题必须画出来");
        assert!(
            rows[top + 1].contains("loop 5m · 下次 14 分后"),
            "第 1 行应为 loop：{:?}",
            rows[top + 1]
        );
        assert!(
            rows[top + 2].contains("goal 3/200 修好 flaky 测试"),
            "第 2 行应为 goal：{:?}",
            rows[top + 2]
        );
        assert!(
            !text.contains("（无 loop / 目标）"),
            "有数据时不得出占位行：\n{text}"
        );
    }

    /// M3/N3：皆 `None` ⇒ 第三格框仍在（标题 + 完整四角）、第 1 行占位、第 2 行空白。
    #[test]
    fn sidebar_loop_goal_section_empty_state() {
        const W: u16 = 40;
        const H: u16 = 20;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let view = sidebar_view(PanelView::default());
        assert!(
            view.loop_state.is_none() && view.goal.is_none(),
            "本例专测两者皆空的空态"
        );

        let buf = sidebar_buffer(W, H, Rect::new(0, 0, W, H), &view, palette);
        let rows = buffer_rows(&buf);
        let text = rows.join("\n");

        assert!(text.contains(" Loop / Goal "), "第三格标题不得丢：\n{text}");
        let corners = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.contains("╭") && r.contains("╮"))
            .count();
        assert_eq!(corners, 3, "三个框的顶边框（含第三格）应在：\n{text}");
        let top = rows
            .iter()
            .position(|r| r.contains(" Loop / Goal "))
            .expect("第三格标题必须画出来");
        assert!(
            rows[top + 1].contains("（无 loop / 目标）"),
            "第 1 行应为占位文字：{:?}",
            rows[top + 1]
        );
        assert!(
            rows[top + 2].trim().trim_matches('│').trim().is_empty(),
            "第 2 行应空白：{:?}",
            rows[top + 2]
        );
        let bottom = &rows[top + 3];
        assert!(
            bottom.starts_with('╰') && bottom.ends_with('╯'),
            "第三格底边框应在第 4 行（固定 4 行）：{bottom:?}"
        );
    }

    /// M5/N4：超宽 CJK（200 字 goal、100 字 interval）在两档宽下每行显示宽 ≤ 侧栏宽、无替换字符、不 panic。
    #[test]
    fn sidebar_loop_goal_section_truncates_cjk() {
        const H: u16 = 20;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let mut view = sidebar_view(PanelView::default());
        view.loop_state = Some(LoopView {
            interval: "字".repeat(100),
            next_label: Some("字".repeat(100)),
        });
        view.goal = Some(GoalView {
            text: "字".repeat(200),
            turns: 0,
            cap: 200,
        });

        for w in [SIDE_MIN_WIDTH, 41] {
            let buf = sidebar_buffer(w, H, Rect::new(0, 0, w, H), &view, palette);
            let rows = buffer_rows(&buf);
            let text = rows.join("\n");
            assert!(
                text.contains("loop 字") && text.contains("goal 0/"),
                "w={w}：第三格两行都得画出来：\n{text}"
            );
            assert!(
                !text.contains('\u{FFFD}'),
                "w={w}：不得出现替换字符（UTF-8 被切坏）：\n{text}"
            );
            for (y, line) in rows.iter().enumerate() {
                assert!(
                    display_width(line) <= w as usize,
                    "w={w} 第 {y} 行占用 {} 列，超过侧栏宽：{line:?}",
                    display_width(line)
                );
            }
            // 第三格两行必须真的被截断（带省略号），不是原文溢出；最窄宽下标题本身也会被裁，故以内容行定位。
            let line1 = rows
                .iter()
                .position(|r| r.contains("loop 字"))
                .expect("loop 行必须画出来");
            let line2 = rows
                .iter()
                .position(|r| r.contains("goal 0/"))
                .expect("goal 行必须画出来");
            assert_eq!(line2, line1 + 1, "w={w}：goal 行紧跟在 loop 行下");
            for (label, y) in [("loop", line1), ("goal", line2)] {
                assert!(
                    rows[y].contains('…'),
                    "w={w} {label} 行必须带省略号：{:?}",
                    rows[y]
                );
            }
        }
    }

    /// M5/R4：侧栏区高 4 与 5（实测 `[0,0,4]` / `[1,0,4]`，中间格内区 0）不得 panic、不得越界写。
    #[test]
    fn sidebar_loop_goal_section_survives_zero_inner_height() {
        const W: u16 = 30;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let panel = panel_full_of_todos(24);
        for h in [4u16, 5] {
            let rows = sidebar_rows(Rect::new(0, 0, W, h));
            assert_eq!(
                rows.iter().map(|r| r.height).collect::<Vec<_>>(),
                vec![if h == 4 { 0 } else { 1 }, 0, 4],
                "h={h}：实测三格高应是 [0|1, 0, 4]"
            );
            // 不 panic 即第一个断言；缓冲宽仍恒为 W。
            let buf = sidebar_buffer(
                W,
                h,
                Rect::new(0, 0, W, h),
                &sidebar_view(panel.clone()),
                palette,
            );
            assert_eq!(buf.area().width, W, "h={h}：缓冲宽不得被写变形");
            assert_eq!(buf.area().height, h, "h={h}：缓冲高不得被写变形");
        }
    }

    /// [`chat_area`] / [`input_geom`] 与 [`frame_areas`] 三处**同源不漂移**（侧栏开启态）。
    #[test]
    fn chat_geometry_agrees_with_frame_areas_when_panel_open() {
        const W: u16 = 80;
        const H: u16 = 40;
        let total = Rect::new(0, 0, W, H);
        for visible in [false, true] {
            let app = app_with_panel(visible);
            let a = frame_areas(&app, total);
            assert_eq!(
                chat_area(&app, total),
                a.chat,
                "chat_area 必须与 frame_areas 逐字段相同（visible={visible}）"
            );
            // 输入区内区（`Block::bordered` 扣边框）必须由同一个 `a.input` 推出。
            let inner = Block::bordered().title(" Input ").inner(a.input);
            let (geom, _, _, _) = input_geom(&app, W, H).expect("尺寸足够 ⇒ 必有几何");
            assert_eq!(
                (geom.x, geom.y),
                (inner.x, inner.y),
                "输入区内区的 x/y 必须与 frame_areas 推出的内区一致（visible={visible}）"
            );
            assert_eq!(
                (geom.width, geom.height),
                (inner.width, inner.height),
                "输入区内区的宽/高也必须一致（visible={visible}）"
            );
        }
    }

    /// **输入框几何只取决于整屏尺寸**，与侧栏开关无关（只切 Chat 带的核心断言）；输入取 100 个 ASCII 字符，使行数随内区宽变化（否则空输入折 1 行、测不到入参）。
    #[test]
    fn input_geometry_is_independent_of_panel_visibility() {
        const LONG: &str = "0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789";
        for w in [20u16, 30, 40, 80] {
            for h in [10u16, 25, 40] {
                let mut off = app_with_panel(false);
                off.input.insert_str(LONG);
                let mut on = app_with_panel(true);
                on.input.insert_str(LONG);
                assert_eq!(
                    input_height(&off, w),
                    input_height(&on, w),
                    "输入框高度不得随侧栏开关变化（w={w}）"
                );
                let g_off = input_geom(&off, w, h);
                let g_on = input_geom(&on, w, h);
                match (g_off, g_on) {
                    (Some(a), Some(b)) => {
                        assert_eq!(a.0, b.0, "输入区内区矩形必须逐字段相同（w={w} h={h}）");
                        assert_eq!(
                            (a.1, a.2, a.3),
                            (b.1, b.2, b.3),
                            "(内宽, offset, 内高) 必须相同（w={w} h={h}）"
                        );
                    }
                    (None, None) => {}
                    (a, b) => panic!("开关两态的一端无几何、另一端有（w={w} h={h}）：{a:?}/{b:?}"),
                }
            }
        }
    }

    /// 补全浮层即使侧栏开着，也只能落在 **Chat 带内**（不压到侧栏）。
    #[test]
    fn completion_overlay_stays_within_chat_area_when_panel_open() {
        const W: u16 = 80;
        const H: u16 = 40;
        let mut app = app_with_panel(true);
        app.completion = Some(crate::completion::open("/").expect("`/` 必有候选"));
        let total = Rect::new(0, 0, W, H);
        let a = frame_areas(&app, total);
        let side = a.side.expect("W=80 且已打开 ⇒ 侧栏必须存在");
        assert!(
            a.chat.right() <= side.left(),
            "Chat 带右边界（{}）不得超过侧栏左边界（{}）",
            a.chat.right(),
            side.left()
        );
        // 浮层与 Chat 带同宽同 x ⇒ 右边界天然 ≤ chat.right()。
        assert_eq!(a.chat.x + a.chat.width, side.x, "Chat 带与侧栏必须紧邻无缝");
        // 真渲染一帧，确认开关两态都能画出来（不 panic、不越界写缓冲）。
        let _ = rows_of(&mut app, W, H);
    }

    // ── 侧栏内容（设计 §8：G5 截断 / G6 空态） ────────────────────────────────

    /// 测试辅助：把 [`draw_sidebar`] 画到 `area` 上并回读**整块**缓冲区（后端可比 `area` 宽，故能断言「有没有东西画出侧栏」）。
    fn sidebar_buffer(
        backend_w: u16,
        backend_h: u16,
        area: Rect,
        view: &CodingView,
        palette: Palette,
    ) -> Buffer {
        let backend = TestBackend::new(backend_w, backend_h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_sidebar(f, area, view, palette))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    /// 测试辅助：侧栏三格的行矩形（与 [`draw_sidebar`] 同一份 `Layout` 口径）。
    fn sidebar_rows(area: Rect) -> Vec<Rect> {
        Layout::vertical([
            Constraint::Percentage(50),
            Constraint::Percentage(50),
            Constraint::Length(LOOP_GOAL_SECTION_HEIGHT),
        ])
        .split(area)
        .to_vec()
    }

    /// 测试辅助：把一份 [`PanelView`] 包进默认 `CodingView`（`loop_state` / `goal` 皆 `None`）。
    fn sidebar_view(panel: PanelView) -> CodingView {
        let mut v = CodingView::for_test();
        v.panel = panel;
        v
    }

    /// 测试辅助：把缓冲区逐行拼成**屏上看到的字符序列**；得跳过宽字符续格（逐格直拼会得到 `（ 无  todo）` 这种插了空位的假文本）。
    fn buffer_rows(buf: &Buffer) -> Vec<String> {
        let width = buf.area().width as usize;
        buf.content()
            .chunks(width)
            .map(|row| {
                let mut out = String::new();
                let mut skip = 0usize;
                for cell in row {
                    if skip == 0 {
                        out.push_str(cell.symbol());
                    }
                    skip = display_width(cell.symbol()).max(skip).saturating_sub(1);
                }
                out
            })
            .collect()
    }

    /// 空态**不塌**：两栏都空时，两个带标题与完整边框的框仍要画出来，内区给占位文字（否则用户分不清「没有 todo」与「侧栏坏了」）。
    #[test]
    fn sidebar_renders_empty_state_boxes() {
        const H: u16 = 20;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        const W: u16 = 40;
        let panel = crate::view::PanelView::default();
        assert!(
            panel.todos.is_empty() && panel.running.is_empty(),
            "本例专测空态"
        );

        let buf = sidebar_buffer(W, H, Rect::new(0, 0, W, H), &sidebar_view(panel), palette);
        let rows = buffer_rows(&buf);
        let text = rows.join("\n");

        // ① 三个标题都在（框还在，不是整块消失）。
        assert!(text.contains(" Todo "), "todo 栏标题不得丢：\n{text}");
        assert!(text.contains(" Running "), "running 栏标题不得丢：\n{text}");
        assert!(text.contains(" Loop / Goal "), "第三格标题不得丢：\n{text}");

        // ② 三个框各有一整圈边框：顶 `╭ ╮`、底 `╰ ╯` 各三次。
        let count = |s: &str| rows.iter().filter(|r| r.contains(s)).count();
        for corner in ["╭", "╮", "╰", "╯"] {
            assert_eq!(
                count(corner),
                3,
                "应恰好三个带边框的框（缺 {corner}）：\n{text}"
            );
        }

        // ③ 空态占位文字落在各自内区首行。
        let tops: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.starts_with('╭'))
            .map(|(y, _)| y)
            .collect();
        assert_eq!(tops.len(), 3, "三个框的顶边框行：{tops:?}");
        assert!(
            rows[tops[0] + 1].contains("（无 todo）"),
            "todo 空态占位文字：{:?}",
            rows[tops[0] + 1]
        );
        assert!(
            rows[tops[1] + 1].contains("（无在跑的子任务）"),
            "running 空态占位文字：{:?}",
            rows[tops[1] + 1]
        );
        assert!(
            rows[tops[2] + 1].contains("（无 loop / 目标）"),
            "第三格空态占位文字：{:?}",
            rows[tops[2] + 1]
        );
        assert!(
            rows[tops[2] + 2].trim().trim_matches('│').trim().is_empty(),
            "第三格第 2 行应空白：{:?}",
            rows[tops[2] + 2]
        );

        // ④ 占位行之外的内区保持空白（不是画了别的东西撑起来的）。
        let bottoms: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.starts_with('╰'))
            .map(|(y, _)| y)
            .collect();
        assert_eq!(bottoms.len(), 3, "三个框的底边框行：{bottoms:?}");
        for (top, bottom) in tops.iter().zip(bottoms.iter()) {
            // 内区必须全空 —— 空态下除占位行外不得有任何内容（含错位的 `+N`）。
            for (y, row) in rows
                .iter()
                .enumerate()
                .skip(top + 2)
                .take(bottom.saturating_sub(top + 2))
            {
                let inner_text = row.trim().trim_matches('│').trim();
                assert!(inner_text.is_empty(), "空态内区第 {y} 行应为空白：{row:?}");
            }
            // 每行都占满侧栏宽（框不得缩成半根边）。
            assert_eq!(
                row_used_cols(
                    &buf.content()
                        [top * buf.area().width as usize..(top + 1) * buf.area().width as usize]
                ),
                W as usize,
                "第 {top} 行的框宽必须铺满侧栏：{:?}",
                rows[*top]
            );
        }
    }

    /// 超长 CJK（200 字 todo / 120 字 running label）**不得 panic**、不得产出损坏字符（防按字节截断切在多字节序列中间）。
    #[test]
    fn sidebar_truncates_cjk_without_panicking() {
        const H: u16 = 20;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let panel = crate::view::PanelView {
            todos: vec![crate::view::TodoLine {
                text: "字".repeat(200),
                mark: crate::view::RowMark::Plain,
            }],
            todos_hidden: 0,
            running: vec![crate::view::RunningLine {
                handle: "a".to_string(),
                label: "字".repeat(120),
            }],
            running_hidden: 0,
        };

        // 两档宽度：40（预算 36，3 字节汉字的整倍数）与 41（预算 37，落在多字节序列中间）—— 后者才能把「按字节截断」逼成 panic。
        for w in [40u16, 41] {
            let buf = sidebar_buffer(
                w,
                H,
                Rect::new(0, 0, w, H),
                &sidebar_view(panel.clone()),
                palette,
            );
            let rows = buffer_rows(&buf);
            let text = rows.join("\n");

            // 能跑到这里即证明**没 panic**；再确认内容真的画出来了、且没被切坏。
            assert!(
                text.contains(" Todo ") && text.contains(" Running "),
                "w={w}：两栏都得画出来：\n{text}"
            );
            assert!(text.contains('☐'), "w={w}：todo 行必须出现：\n{text}");
            assert!(
                !text.contains('\u{FFFD}'),
                "w={w}：不得出现替换字符（UTF-8 被切坏）：\n{text}"
            );
        }
    }

    /// 最窄侧栏（[`SIDE_MIN_WIDTH`]）下每条渲染行的**显示宽度 ≤ 侧栏宽**（预算漏算「1 列字形 + 1 列空格」就会挤出内区、盖掉右边框）。
    #[test]
    fn sidebar_lines_fit_within_inner_width() {
        const H: u16 = 20;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let panel = crate::view::PanelView {
            todos: vec![crate::view::TodoLine {
                text: "字".repeat(200),
                mark: crate::view::RowMark::Active,
            }],
            todos_hidden: 0,
            running: Vec::new(),
            running_hidden: 0,
        };

        // 最窄可用侧栏：内区仅 `SIDE_MIN_WIDTH - 2` 列，截断预算最紧张。
        let w = SIDE_MIN_WIDTH;
        let buf = sidebar_buffer(
            w,
            H,
            Rect::new(0, 0, w, H),
            &sidebar_view(panel.clone()),
            palette,
        );
        let rows = buffer_rows(&buf);

        // ① 每行的显示宽度不得超过侧栏宽 —— 正是「预算算错就挤出右边框」的护栏。
        for (y, line) in rows.iter().enumerate() {
            assert!(
                display_width(line) <= w as usize,
                "第 {y} 行占用 {} 列，超过侧栏宽 {w}：{line:?}",
                display_width(line)
            );
        }

        // ② 字形 `▶` 必须真画出来（否则本用例测的不是那条预算路径）。
        let text = rows.join("\n");
        assert!(text.contains('▶'), "todo 行必须出现进行中字形：\n{text}");

        // ③ 截断标记必须留在屏上：缓冲区行宽恒等于侧栏宽，只断言「行宽 ≤ 侧栏宽」看不出 `…` 被裁（必须断言它仍在）。
        assert!(
            text.contains('…'),
            "todo 行缺省略号 —— 正文预算多占了「字形 + 空格」两列：\n{text}"
        );
    }

    /// 进行中的 todo 行整行铺底色块（`muted` 作底、`accent` 作字），且**不用** `REVERSED`。
    #[test]
    fn sidebar_active_todo_paints_full_width_block() {
        const W: u16 = 30;
        const H: u16 = 20;
        let palette = ThemeKind::default().palette();
        let panel = crate::view::PanelView {
            todos: vec![crate::view::TodoLine {
                text: "改浮层".to_string(),
                mark: crate::view::RowMark::Active,
            }],
            todos_hidden: 0,
            running: Vec::new(),
            running_hidden: 0,
        };
        let buf = sidebar_buffer(W, H, Rect::new(0, 0, W, H), &sidebar_view(panel), palette);
        let rows = buffer_rows(&buf);
        let y = rows
            .iter()
            .position(|r| r.contains('▶'))
            .expect("进行中 todo 行");
        let upper = sidebar_rows(Rect::new(0, 0, W, H))[0];
        let inner = Block::bordered().title(" Todo ").inner(upper);
        // 整行（内区全宽）都是 `muted` 底（宽字符尾随格不承载样式，跳过）。
        for x in inner.x..inner.x + inner.width {
            if display_width(buf[(x - 1, y as u16)].symbol()) > 1 {
                continue;
            }
            assert_eq!(
                buf[(x, y as u16)].bg,
                palette.muted,
                "内区第 {x} 列未铺满底色块（行 {y}）"
            );
        }
        // 字形取 `accent`，且全屏无 `REVERSED`（全局不变量）。
        let glyph_x = (inner.x..inner.x + inner.width)
            .find(|x| buf[(*x, y as u16)].symbol() == "▶")
            .expect("▶ 必须在内区");
        assert_eq!(buf[(glyph_x, y as u16)].fg, palette.accent);
        assert!(
            !buf.content()
                .iter()
                .any(|c| c.modifier.contains(Modifier::REVERSED)),
            "不得用 REVERSED（无选区时全屏不得反显）"
        );
    }

    /// 模态 / 补全浮层的边框取 `accent`（与主题同一语言，而非终端默认灰）。
    #[test]
    fn modal_and_completion_borders_use_accent() {
        let palette = ThemeKind::default().palette();
        let options = vec!["a".to_string(), "b".to_string()];
        let filtered = vec![0usize, 1];
        let query = crate::input::InputBuffer::new();
        let buf = {
            let backend = TestBackend::new(60, 20);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| prompt_select(f, "Select", &options, &filtered, 0, &query, 8, palette))
                .unwrap();
            terminal.backend().buffer().clone()
        };
        let rows = buffer_rows(&buf);
        let y = rows
            .iter()
            .position(|r| r.contains("Select"))
            .expect("标题行");
        // 浮层是**居中**的 ⇒ 边框列得从屏上找（x=0 在框外）。
        let bx = (0..60u16)
            .find(|x| buf[(*x, y as u16)].symbol() == "╭")
            .expect("模态左上角");
        assert_eq!(
            buf[(bx, y as u16)].style().fg,
            Some(palette.accent),
            "模态边框取 accent"
        );
    }

    /// 引言带 agent 与 theme 两行（与 model / cwd 一样属启动时的可发现信息）。
    #[test]
    fn intro_shows_agent_and_theme() {
        let app = app_with_intro(CodingView {
            agent: crate::view::AgentView {
                current: Some("reviewer".into()),
                agents: Vec::new(),
            },
            theme: crate::theme::ThemeKind::Nord,
            ..CodingView::for_test()
        });
        let p = ThemeKind::default().palette();
        let joined: String = intro_lines(&app, 80, p)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("agent: reviewer"),
            "引言带当前角色：{joined}"
        );
        assert!(joined.contains("theme:"), "引言带当前主题：{joined}");
    }

    /// 测试辅助：造一个满是 todo 的 `PanelView`（短文本，只占 1 行）。
    fn panel_full_of_todos(n: usize) -> PanelView {
        crate::view::PanelView {
            todos: (0..n)
                .map(|i| crate::view::TodoLine {
                    text: format!("项{i}"),
                    mark: crate::view::RowMark::Plain,
                })
                .collect(),
            todos_hidden: 0,
            running: Vec::new(),
            running_hidden: 0,
        }
    }

    /// **按内区高截断 todo**，且末行的 `+N` 必须留在屏上（几何按真值算：上栏 = `Percentage(50)` 向上取整，`Block::bordered` 再扣 2 行边框）。
    #[test]
    fn sidebar_truncates_todos_to_visible_height_and_keeps_hint() {
        const W: u16 = 30;
        // 侧栏区高 36（= 终端 40）⇒ 三格 16/16/4；上格 16 - 2 行边框 ⇒ 内区 14 行。
        const H: u16 = 36;
        const BUDGET: usize = 14;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let panel = panel_full_of_todos(24);

        let buf = sidebar_buffer(
            W,
            H,
            Rect::new(0, 0, W, H),
            &sidebar_view(panel.clone()),
            palette,
        );
        let rows = buffer_rows(&buf);
        let text = rows.join("\n");

        // ① 几何前提：内区真的只有 `BUDGET` 行（算错了下面就测不出真行为）。
        let upper = sidebar_rows(Rect::new(0, 0, W, H))[0];
        let inner = Block::bordered().title(" Todo ").inner(upper);
        assert_eq!(inner.height as usize, BUDGET, "上栏内区行数：{inner:?}");

        // ② `+N` 的 N = 总条数 - 可显示条数 = 24 - 13。
        assert!(
            text.contains("+11 项未显示"),
            "截断提示的数字与正文条数必须对得上：\n{text}"
        );
        // ③ `+N` 那行确实在屏上（不是被正文挤掉、只存于 `lines` 里）。
        assert!(
            rows.iter().any(|r| r.contains("项未显示")),
            "`+N` 行必须落在缓冲区里：\n{text}"
        );
        // ④ 屏上的 todo 条数 == 可显示条数，不是 24 —— 本条是「按高度截断」的直接证据。
        let shown = rows.iter().filter(|r| r.contains('☐')).count();
        assert_eq!(shown, BUDGET - 1, "正文只能画满 `内区高 - 1` 行：\n{text}");
    }

    /// 高度**极矮**时 `+N` 仍必须可见（优先级高于正文：内区只剩 1 行时正文 0 条、整行给 `+N`）。
    #[test]
    fn sidebar_keeps_overflow_hint_when_height_is_tight() {
        const W: u16 = 30;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let panel = panel_full_of_todos(24);

        // 三格 3/3/4（H=10）- 2 行边框 ⇒ 上格内区 1 行。
        const TINY_H: u16 = 10;
        let upper = sidebar_rows(Rect::new(0, 0, W, TINY_H))[0];
        let inner = Block::bordered().title(" Todo ").inner(upper);
        assert_eq!(inner.height, 1, "本例要求内区只剩 1 行：{inner:?}");

        // 不 panic 就是第一个断言（`saturating_sub` / `take(0)` 都不能越界）。
        let buf = sidebar_buffer(
            W,
            TINY_H,
            Rect::new(0, 0, W, TINY_H),
            &sidebar_view(panel.clone()),
            palette,
        );
        let rows = buffer_rows(&buf);
        let text = rows.join("\n");

        assert!(
            rows.iter().any(|r| r.contains("项未显示")),
            "内区只剩 1 行时 `+N` 也必须可见：\n{text}"
        );
        assert!(
            !text.contains('☐'),
            "这一行让给了 `+N`，不得再画正文：\n{text}"
        );
    }

    /// running 侧与 todo 侧**同构**：同样按内区高截断，`+N` 同样必留（防只修好一边）。
    #[test]
    fn sidebar_truncates_running_to_visible_height() {
        const W: u16 = 30;
        // 侧栏区高 36 ⇒ 三格 16/16/4；中格 16 - 2 行边框 ⇒ 内区 14 行。
        const H: u16 = 36;
        const BUDGET: usize = 14;
        // 20 条、内区 14 行 ⇒ 13 条正文 + `+7 个未显示`。
        const TOTAL: usize = 20;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let panel = crate::view::PanelView {
            todos: Vec::new(),
            todos_hidden: 0,
            running: (0..TOTAL)
                .map(|i| crate::view::RunningLine {
                    handle: format!("h{i}"),
                    label: format!("任务{i}"),
                })
                .collect(),
            running_hidden: 0,
        };

        let buf = sidebar_buffer(
            W,
            H,
            Rect::new(0, 0, W, H),
            &sidebar_view(panel.clone()),
            palette,
        );
        let rows = buffer_rows(&buf);
        let text = rows.join("\n");

        // 下栏在第二格（rows[1]），与上栏同高同内区。
        let lower = sidebar_rows(Rect::new(0, 0, W, H))[1];
        let inner = Block::bordered().title(" Running ").inner(lower);
        assert_eq!(inner.height as usize, BUDGET, "下栏内区行数：{inner:?}");

        assert!(
            text.contains("+7 个未显示"),
            "running 侧的截断提示必须算对：\n{text}"
        );
        assert!(
            rows.iter().any(|r| r.contains("个未显示")),
            "running 的 `+N` 行必须落在缓冲区里：\n{text}"
        );
        let shown = rows.iter().filter(|r| r.contains("任务")).count();
        assert_eq!(
            shown,
            BUDGET - 1,
            "running 正文只能画满 `内区高 - 1` 行：\n{text}"
        );
    }

    /// [`truncate_to_width`] 的契约：返回值显示宽度**恒 ≤ `max`**（含 `max == 0` 返回空串，否则拼出的行会超出预算）。
    #[test]
    fn truncate_to_width_respects_contract_at_zero_budget() {
        // 零预算 ⇒ 空串，与输入是否为空、是否为宽字符无关。
        assert!(truncate_to_width("abc", 0).is_empty());
        assert!(truncate_to_width("", 0).is_empty());
        assert!(truncate_to_width("字字字", 0).is_empty());

        // 契约的通用形式：任意预算 × 任意输入，返回值都不超预算。
        for s in ["abc", "字字字", "a字b"] {
            for max in [0usize, 1, 2, 3, 10] {
                let out = truncate_to_width(s, max);
                let got = display_width(&out);
                assert!(
                    got <= max,
                    "truncate_to_width({s:?}, {max}) = {out:?} 宽 {got}，超出预算"
                );
            }
        }
    }

    /// handle 吃满行预算时，label 仍须分到 ≥ 1 列，拼出的行不得挤出内区、盖掉右边框。
    #[test]
    fn sidebar_running_line_fits_when_handle_is_wide() {
        const H: u16 = 20;
        let app = app_with_panel(true);
        let palette = chrome(&app);
        let panel = crate::view::PanelView {
            todos: Vec::new(),
            todos_hidden: 0,
            running: vec![crate::view::RunningLine {
                handle: "h".repeat(40),
                label: "字".repeat(50),
            }],
            running_hidden: 0,
        };

        let w = SIDE_MIN_WIDTH;
        let buf = sidebar_buffer(
            w,
            H,
            Rect::new(0, 0, w, H),
            &sidebar_view(panel.clone()),
            palette,
        );
        let rows = buffer_rows(&buf);

        // ① 每行的显示宽度不得超过侧栏宽 —— 「预算算错就挤出内区」的护栏。
        for (y, line) in rows.iter().enumerate() {
            assert!(
                display_width(line) <= w as usize,
                "第 {y} 行占用 {} 列，超过侧栏宽 {w}：{line:?}",
                display_width(line)
            );
        }

        // ② 右边框列必须仍是边框字符 —— 正文不得盖上去。
        const BORDER: [&str; 14] = [
            "│", "┃", "╭", "╮", "╰", "╯", "┌", "┐", "└", "┘", "┏", "┓", "┗", "┛",
        ];
        for y in 0..H {
            let sym = buf[(w - 1, y)].symbol();
            assert!(BORDER.contains(&sym), "第 {y} 行右边框被盖掉：{sym:?}");
        }

        // ③ running 行必须同时留下「1 列分隔空格 + 至少 1 列 label」；缓冲区行宽恒等于侧栏宽，只断言 ① 看不出 label 被整段裁掉，必须看行内容。
        let line = rows
            .iter()
            .find(|r| r.contains('h'))
            .expect("running 行必须画出来");
        assert!(
            line.contains(" …"),
            "handle 吃满预算、label 一列都没分到：{line:?}"
        );
    }

    /// 测试辅助：三个 todo（1 完成 / 1 进行中 / 1 未开始）+ 1 在跑子任务 + loop/goal 都齐的侧栏。
    fn panel_sample() -> PanelView {
        PanelView {
            todos: vec![
                TodoLine {
                    text: "读现状".into(),
                    mark: RowMark::Done,
                },
                TodoLine {
                    text: "改侧栏标题".into(),
                    mark: RowMark::Active,
                },
                TodoLine {
                    text: "补断言".into(),
                    mark: RowMark::Plain,
                },
            ],
            todos_hidden: 0,
            running: vec![crate::view::RunningLine {
                handle: "sa1.1".into(),
                label: "查日志".into(),
            }],
            running_hidden: 0,
        }
    }

    /// 侧栏标题右侧注记按**内区宽**降级：宽 ⇒ 进度条 + 计数；中 ⇒ 只计数；最窄 ⇒ 光秃 `1/3`。
    #[test]
    fn sidebar_title_note_degrades_with_width() {
        let palette = ThemeKind::default().palette();
        let view = sidebar_view(panel_sample());
        let texts = |w: u16| -> Vec<String> {
            let buf = sidebar_buffer(w, 24, Rect::new(0, 0, w, 24), &view, palette);
            buffer_rows(&buf)
        };
        // 宽（内区 28）：进度条与计数都在，且都在标题行上。
        let wide = texts(30).join("\n");
        assert!(wide.contains("▰"), "宽屏该画进度条：\n{wide}");
        assert!(wide.contains("▱"), "进度条未填格也应在：\n{wide}");
        assert!(wide.contains("✓ 1/3"), "计数与标题同行：\n{wide}");
        // 中（内区 18）：进度条放不下 ⇒ 只剩计数，仍不叠到标题上。
        let mid = texts(20).join("\n");
        assert!(!mid.contains("▰"), "中宽不该还挤进度条：\n{mid}");
        assert!(mid.contains("✓ 1/3"), "中宽仍要有计数：\n{mid}");
        // 最窄（内区 10）：连 `✓ ` 都放不下 ⇒ 退到 `1/3`。
        let narrow = texts(12).join("\n");
        assert!(narrow.contains("1/3"), "最窄也要留计数：\n{narrow}");
        assert!(
            !narrow.contains("✓ 1/3"),
            "最窄不该画带前缀的计数（放不下就叠了）：\n{narrow}"
        );
        // 任一宽度下：标题与注记**不得叠字** —— 标题行上 `Todo` 之后要么是 `─` 要么是注记，不会出现 `Todo✓`。
        for w in [12u16, 20, 30] {
            let rows = texts(w);
            let title = rows
                .iter()
                .find(|r| r.contains(" Todo "))
                .unwrap_or_else(|| panic!("w={w} 标题行缺失"));
            assert!(
                !title.contains("Todo✓") && !title.contains("Todo▰"),
                "w={w}：注记叠在标题上了：{title:?}"
            );
        }
    }

    /// 空 todo 栏不画进度/计数（没有东西可数）；running 空则不画「0 在跑」。
    #[test]
    fn sidebar_title_note_absent_when_empty() {
        let palette = ThemeKind::default().palette();
        let view = sidebar_view(PanelView::default());
        let rows = buffer_rows(&sidebar_buffer(
            30,
            24,
            Rect::new(0, 0, 30, 24),
            &view,
            palette,
        ));
        let text = rows.join("\n");
        for bad in ["0/0", "✓ 0", "▰", "0 在跑", "●0", "0 项生效"] {
            assert!(!text.contains(bad), "空态不该出现 {bad:?}：\n{text}");
        }
    }

    /// 行内分层：todo 每行 = 1 列缩进 + 字形 + 空格 + 正文；running 行的 handle 取 `code` 色、label 取 `fg`。
    #[test]
    fn sidebar_rows_are_indented_and_role_colored() {
        let palette = ThemeKind::default().palette();
        let view = sidebar_view(panel_sample());
        const W: u16 = 30;
        let buf = sidebar_buffer(W, 24, Rect::new(0, 0, W, 24), &view, palette);
        let rows = buffer_rows(&buf);

        // ① 缩进：正文列（内区 x=1）是 1 列空格，字形在第 2 列。
        let y = rows
            .iter()
            .position(|r| r.contains("☐ 补断言"))
            .unwrap_or_else(|| panic!("todo 行缺失：\n{}", rows.join("\n")));
        assert_eq!(buf[(1, y as u16)].symbol(), " ", "todo 行首列应缩进");
        assert_eq!(buf[(2, y as u16)].symbol(), "☐", "字形在第 2 列");
        assert_eq!(buf[(4, y as u16)].symbol(), "补", "正文从第 4 列起");

        // ② Done 行带 DIM、取 ok；Plain 行取 fg 且不带 DIM。
        let done_y = y - 2;
        assert!(
            buf[(2, done_y as u16)].modifier.contains(Modifier::DIM),
            "已完成行应带 DIM"
        );
        assert_eq!(buf[(2, done_y as u16)].style().fg, Some(palette.ok));
        assert!(!buf[(2, y as u16)].modifier.contains(Modifier::DIM));
        assert_eq!(buf[(2, y as u16)].style().fg, Some(palette.fg));

        // ③ running 行：handle 取 `code`、label 取 `fg`，中间 1 列空格，行首同样缩进。
        let ry = rows
            .iter()
            .position(|r| r.contains("sa1.1"))
            .expect("running 行缺失");
        let rx = (0..W)
            .find(|x| buf[(*x, ry as u16)].symbol() == "s")
            .expect("handle 起点");
        assert_eq!(buf[(rx - 1, ry as u16)].symbol(), " ", "running 行首列缩进");
        assert_eq!(buf[(rx, ry as u16)].style().fg, Some(palette.code));
        let lx = (0..W)
            .find(|x| buf[(*x, ry as u16)].symbol() == "查")
            .expect("label 起点");
        assert_eq!(
            buf[(lx - 1, ry as u16)].symbol(),
            " ",
            "handle 与 label 间 1 列"
        );
        assert_eq!(buf[(lx, ry as u16)].style().fg, Some(palette.fg));
    }

    /// 三格同一套标题注记：Running 有在跑 ⇒ `N 在跑`；Loop/Goal 有条目 ⇒ `N 项生效`；loop 正在跑时文案取 accent。
    #[test]
    fn sidebar_notes_for_running_and_loop_goal() {
        let palette = ThemeKind::default().palette();
        let mut view = sidebar_view(panel_sample());
        view.loop_state = Some(LoopView {
            interval: "5m".into(),
            next_label: None,
        });
        let buf = sidebar_buffer(30, 24, Rect::new(0, 0, 30, 24), &view, palette);
        let rows = buffer_rows(&buf);
        let text = rows.join("\n");
        assert!(text.contains("1 在跑"), "running 标题带在跑数：\n{text}");
        assert!(
            text.contains("1 项生效"),
            "loop/goal 标题带生效数：\n{text}"
        );

        // loop 正在跑（`next_label == None`）⇒ 文案取 accent；空闲回 fg。
        let ly = rows
            .iter()
            .position(|r| r.contains("loop 5m"))
            .expect("loop 行");
        let (x, _) = (0..30u16)
            .map(|x| (x, buf[(x, ly as u16)].symbol().to_string()))
            .find(|(_, s)| s == "l")
            .expect("loop 文案起点");
        assert_eq!(
            buf[(x, ly as u16)].style().fg,
            Some(palette.accent),
            "loop 正在跑时文案取 accent"
        );
        view.loop_state = Some(LoopView {
            interval: "5m".into(),
            next_label: Some("14 分后".into()),
        });
        let buf = sidebar_buffer(30, 24, Rect::new(0, 0, 30, 24), &view, palette);
        let rows = buffer_rows(&buf);
        let ly = rows
            .iter()
            .position(|r| r.contains("loop 5m"))
            .expect("loop 行");
        let x = (0..30u16)
            .find(|x| buf[(*x, ly as u16)].symbol() == "l")
            .expect("loop 文案起点");
        assert_eq!(
            buf[(x, ly as u16)].style().fg,
            Some(palette.fg),
            "有下次时刻（空闲）时文案回 fg"
        );
    }

    // ── 边框配色 / 圆角 / 占位 / 滚动注记 / 截断记号 ─────────────────────────

    /// Chat 顶线取 `muted`（躺到背景层），标题文字取 `fg`（视线先落这里）。
    #[test]
    fn chat_top_border_is_muted_and_title_fg() {
        let palette = ThemeKind::default().palette();
        let mut app = app_with(CodingView::for_test());
        let rows = rows_of(&mut app, 80, 20);
        assert!(rows[0].contains(" Chat "), "标题行：{}", rows[0]);
        let buf = {
            let backend = TestBackend::new(80, 20);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| ui(f, &mut app)).unwrap();
            terminal.backend().buffer().clone()
        };
        // 顶线的 `─`（标题之外的那段）取 `muted`；标题文字取 `fg`。
        let border_x = (0..80u16)
            .find(|x| buf[(*x, 0)].symbol() == "─")
            .expect("顶线应有 `─`");
        assert_eq!(
            buf[(border_x, 0)].style().fg,
            Some(palette.muted),
            "Chat 顶线取 muted"
        );
        // 标题文字所在列取 `fg`：找到 `C` 的列再读。
        let col = rows[0]
            .chars()
            .enumerate()
            .find_map(|(i, c)| (c == 'C').then_some(i as u16))
            .expect("标题文字 `Chat` 应在顶行");
        assert_eq!(
            buf[(col, 0)].style().fg,
            Some(palette.fg),
            "Chat 标题文字取 fg"
        );
    }

    /// 非表格边框一律圆角：Input / 侧栏 / 浮层不得出现直角四角；md 表格框线不在其内。
    #[test]
    fn non_table_borders_have_no_square_corners() {
        let mut app = app_with_panel(true);
        app.transcript.push(TranscriptLine::User("hello".into()));
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let seen: Vec<&str> = buf.content().iter().map(|c| c.symbol()).collect::<Vec<_>>();
        // Chat 顶线只用 `─`；左下 / 右下分别是 Input 与侧栏的圆角。
        for sym in ["╭", "╮", "╰", "╯"] {
            assert!(seen.contains(&sym), "渲染里应有圆角 {sym}");
        }
        for sym in ["┌", "┐", "└", "┘"] {
            assert!(!seen.contains(&sym), "非表格边框不得出现直角 {sym}");
        }
    }

    /// 空输入显示占位文案，一敲字就消失。
    #[test]
    fn input_placeholder_only_when_empty() {
        let mut app = app_with(CodingView::for_test());
        let rows = rows_of(&mut app, 80, 20);
        assert!(
            rows.iter()
                .any(|r| r.replace(' ', "").contains("输入消息，或/看命令")),
            "空输入应显示占位文案：{rows:?}"
        );
        app.input.insert_str("实际内容");
        let rows = rows_of(&mut app, 80, 20);
        assert!(
            !rows.iter().any(|r| r.replace(' ', "").contains("输入消息")),
            "有输入后不得再显示占位：{rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.replace(' ', "").contains("实际内容")),
            "{rows:?}"
        );
    }

    /// Chat 顶线右侧的滚动注记：贴底 `↓ 最新`，上翻后写距底部行数；窄终端整段不画。
    #[test]
    fn chat_title_shows_distance_from_bottom() {
        let mut app = app_with(CodingView::for_test());
        for i in 0..60 {
            app.transcript
                .push(TranscriptLine::User(format!("line-{i}")));
        }
        let rows = rows_of(&mut app, 120, 20);
        let top = rows[0].replace(' ', "");
        assert!(top.contains("↓最新"), "贴底应写最新：{}", rows[0]);

        app.scroll_offset = 7;
        app.follow = false;
        let rows = rows_of(&mut app, 120, 20);
        let top = rows[0].replace(' ', "");
        assert!(!top.contains("↓最新"), "{}", rows[0]);
        assert!(top.contains("↓还有7行"), "上翻后写行数：{}", rows[0]);

        // 极窄：标题与注记放不下 ⇒ 注记整段不画（不得与标题叠字）。
        let rows = rows_of(&mut app, 12, 20);
        let top = rows[0].replace(' ', "");
        assert!(!top.contains("↓"), "{}", rows[0]);
        assert!(!top.contains("还有"), "{}", rows[0]);
    }

    /// 状态行被剥段时末尾补 `…`；不剥时不补。
    #[test]
    fn status_line_marks_truncation_with_ellipsis() {
        let app = app_with(CodingView {
            total_input_tokens: 1_200,
            total_output_tokens: 345,
            turn_count: 2,
            ..CodingView::for_test()
        });
        let full = status_text(&app, 200);
        assert!(!full.contains(STATUS_ELLIPSIS), "宽屏不补省略号：{full}");
        // 宽度只够 `… · 标记段`：主体段全被剥，省略号与新标记段同时上屏。
        let narrow_w =
            display_width(IDLE_MARKER) + display_width(STATUS_SEP) + display_width(STATUS_ELLIPSIS);
        let narrow = status_text(&app, narrow_w);
        assert_eq!(
            narrow,
            format!("{STATUS_ELLIPSIS} · {IDLE_MARKER}"),
            "窄屏补省略号：{narrow}"
        );
        // 再窄 1 列：省略号也放不下，只剩标记段。
        assert_eq!(status_text(&app, narrow_w - 1), IDLE_MARKER);
    }

    /// 失败的工具结果多于 1 行时，在首行后标出共几行。
    #[test]
    fn failed_tool_result_line_shows_total_rows() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "bash".into(),
            summary: "ls".into(),
            result: Some("line1\nline2\nline3".into()),
            success: false,
        });
        let joined = rows_of(&mut app, 120, 40).join("\n").replace(' ', "");
        assert!(joined.contains("└line1"), "{joined}");
        assert!(joined.contains("共3行"), "应标出总行数：{joined}");
        assert!(joined.contains("…"), "{joined}");
    }

    /// 单行结果不标行数；成功不显示结果行。
    #[test]
    fn single_line_result_has_no_row_annotation() {
        let mut app = app_with(CodingView::for_test());
        app.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "bash".into(),
            summary: "ls".into(),
            result: Some("boom".into()),
            success: false,
        });
        let joined = rows_of(&mut app, 120, 40).join("\n");
        assert!(joined.contains("└ boom"), "{joined}");
        assert!(!joined.contains("共 1 行"), "单行不标行数：{joined}");
    }

    /// 模态选择器的键位提示在底边框，标题只留 prompt 本身。
    #[test]
    fn modal_select_hint_is_on_bottom_border() {
        let options = vec!["deepseek".to_string(), "openai".to_string()];
        let filtered = vec![0usize, 1];
        let query = InputBuffer::new();
        let backend = TestBackend::new(60, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                prompt_select(
                    f,
                    "Select provider",
                    &options,
                    &filtered,
                    0,
                    &query,
                    8,
                    ThemeKind::default().palette(),
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let rows = buffer_rows(&buf);
        let title_row = rows
            .iter()
            .position(|r| r.contains("Select provider"))
            .expect("标题行");
        assert!(
            !rows[title_row].contains("Enter"),
            "键位提示不得进标题行：{}",
            rows[title_row]
        );
        let hint_row = rows
            .iter()
            .position(|r| r.contains("Enter 确认"))
            .expect("键位提示应画在底边框");
        assert!(
            hint_row > title_row,
            "提示在标题之下：{hint_row} vs {title_row}"
        );
    }
}
