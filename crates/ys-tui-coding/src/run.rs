//! [`run`] —— UI 线程的同步阻塞事件循环：用 `blocking_send` 投请求 ⇒ **必须在非 async 线程调用**，且**不认识 `Agent`**（agent 在另一线程，二者只经三条信道说话）。

use std::fmt;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
    PopKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    DisableLineWrap, EnableLineWrap, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{Receiver, Sender};
use ys_protocol::{Boundary, Outbound, Request};

use crate::app::App;
use crate::commands::{PROMPT_PAGE_SIZE, PromptKind};
use crate::input::InputBuffer;
use crate::prompter::{PromptError, PromptOutcome, Prompter, resolve_prompt, resolve_session_pick};
use crate::theme::ThemeKind;
use crate::transcript::TranscriptLine;
use crate::view::CodingView;
use crate::{draw, events, selection};

/// 等输入的上限。主循环只在帧到期时画；模态浮层仍按此周期重绘。
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// 拖选贴边时的轮询周期 —— 自动滚动要跟手，故比空闲节拍短。
const DRAG_TICK: Duration = Duration::from_millis(16);
/// Working 动画节拍。
const TICK_INTERVAL: Duration = Duration::from_millis(300);

/// 按需重绘的帧调度：只有「该画了」才让 [`event_loop`] 画一帧（状态行含 `HH:MM` 与会话时长 ⇒ **秒数变化本身就是帧到期的理由**）。
struct FrameSchedule {
    dirty: bool,
    last_status_second: u64,
}

impl FrameSchedule {
    /// 新建即脏 —— 保证启动后第一帧必定画出。
    fn new(now_secs: u64) -> Self {
        Self {
            dirty: true,
            last_status_second: now_secs,
        }
    }

    /// 标记「有一处状态变了，下一轮必须重画」。
    fn mark(&mut self) {
        self.dirty = true;
    }

    /// 是否到期该画一帧（状态行 1 Hz 足够，秒数变化本身也让帧到期）。
    fn frame_due(&mut self, now_secs: u64) -> bool {
        if now_secs != self.last_status_second {
            self.last_status_second = now_secs;
            self.dirty = true;
        }
        let due = self.dirty;
        self.dirty = false;
        due
    }
}

/// 当前墙钟秒数 —— 状态行 `HH:MM` / 会话时长的刷新判据。
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 本轮的等输入时长：拖到内区边缘时用 [`DRAG_TICK`]（16 ms，否则按住不动时视窗每 50 ms 才爬一次），否则用 [`POLL_INTERVAL`]。
fn poll_interval(dragging_with_edge: bool) -> Duration {
    if dragging_with_edge {
        DRAG_TICK
    } else {
        POLL_INTERVAL
    }
}

/// TUI 初始化 / 渲染过程中的 IO 失败。
#[derive(Debug)]
pub enum TuiError {
    Io(std::io::Error),
}

impl fmt::Display for TuiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TuiError::Io(e) => write!(f, "terminal io error: {e}"),
        }
    }
}

impl std::error::Error for TuiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TuiError::Io(e) => Some(e),
        }
    }
}

impl From<std::io::Error> for TuiError {
    fn from(e: std::io::Error) -> Self {
        TuiError::Io(e)
    }
}

/// 跑 TUI 主循环，直到用户退出或 app 线程消失；**不得在 async 运行时线程上调用**（内部用 `blocking_send`，tokio 会 panic）。
pub fn run(
    view: CodingView,
    outbound: Receiver<Outbound<CodingView>>,
    requests: Sender<Request>,
    boundaries: Sender<Boundary>,
) -> Result<(), TuiError> {
    // panic hook 必须在 `setup_terminal` **之前**装好：`enable_raw_mode()` 之后到 `restore_terminal` 之间的 panic 都不会再经过那条正常恢复路径。
    install_panic_hook();
    let mut terminal = setup_terminal()?;
    spawn_tty_hangup_watchdog();
    let mut app = App::new(view);

    let result = event_loop(&mut terminal, &mut app, outbound, &requests, &boundaries);

    // 恢复**无条件**发生（best-effort：恢复自身的 IO 失败不再向上传播，避免掩盖原始错误）。
    restore_terminal(&mut terminal, &app);
    result
}

type Term = Terminal<CrosstermBackend<std::io::Stdout>>;

/// 终端初始化的**鼠标模式部分**（抽成常量才可测：`setup_terminal` 会改真实 termios）。
const MOUSE_MODE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";

/// 应用内接管鼠标：拖选 + 右键复制 + 滚轮；关闭走 crossterm 的 [`DisableMouseCapture`]（它是 1006/1003/1002/1000/1015 的超集，对只开过三条无害）。
struct EnableMouseReporting;

impl crossterm::Command for EnableMouseReporting {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str(MOUSE_MODE_ON)
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        Ok(())
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        true
    }
}

/// 终端初始化的字节序列：进 alt-screen / 关换行 / 开括号粘贴 / 接管鼠标（与 [`restore_sequence`] 对称，序列本身可断言）。
fn setup_sequence() -> String {
    let mut init: Vec<u8> = Vec::new();
    let _ = crossterm::queue!(
        init,
        EnterAlternateScreen,
        DisableLineWrap,
        EnableBracketedPaste,
        EnableMouseReporting
    );
    String::from_utf8_lossy(&init).into_owned()
}

fn setup_terminal() -> Result<Term, TuiError> {
    let terminal = Terminal::new(CrosstermBackend::new(enter_terminal()?))?;
    Ok(terminal)
}

/// 把终端切进「本应用占用它」的状态（raw mode + alt-screen + 鼠标…）；与 [`setup_terminal`] 拆开因挂起后回前台只要**这一半**（模式位）。
fn enter_terminal() -> Result<std::io::Stdout, TuiError> {
    enable_raw_mode()?;
    let mut out = std::io::stdout();
    // **接管鼠标**：交给终端的话，滚轮要么滚 alt-screen 里不存在的 scrollback，要么被译成 `↑`/`↓` 落到**输入历史**上。
    if let Err(e) = write!(out, "{}", setup_sequence()) {
        // 半途失败别把终端留在 raw mode
        let _ = disable_raw_mode();
        return Err(e.into());
    }
    // 键盘增强协议：Shift/Alt+Enter 能区分出来。失败就降级（老终端不支持），不 panic。
    let _ = execute!(
        out,
        crossterm::event::PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        )
    );
    // **必须 flush**：不写满一行时字节会滞在用户态缓冲里 ⇒ 终端停在主屏，而重画全画进了主屏。
    out.flush()?;
    Ok(out)
}

/// 消费**一个**事件，并在同一个轮次里收口剪贴板的两条路（先写、后读）：键盘路（1）必须在两者之前，否则复制/粘贴晚一个事件才生效；读（2）必须在写（3）之前 —— 两者同轮非空说明上一轮刚复制过，先写后读会把**刚复制的文本**读回来插进输入框。
#[allow(clippy::too_many_arguments)]
fn handle_round(
    app: &mut App,
    event: Event,
    requests: &Sender<Request>,
    boundaries: &Sender<Boundary>,
    width: u16,
    height: u16,
    clip: &mut impl FnMut(&str),
    read: &mut impl FnMut() -> Option<String>,
) {
    events::handle_event(event, app, requests, boundaries, width, height);
    if std::mem::take(&mut app.pending_paste)
        && let Some(text) = read()
    {
        // `insert_str` 先消费选区（有选区时粘贴即替换，与 GUI 输入框同语义）。
        app.input.insert_str(&text);
        // 粘贴也是改输入：自动补全要跟上。
        app.sync_completion();
    }
    if let Some(text) = app.pending_clipboard.take() {
        clip(&text);
    }
}

/// 一批连续到达的滚轮事件折叠成的净量上限 —— **内存护栏**：让排空循环在任何事件源下都有界（真实突发只 8–30 个）。
const MAX_WHEEL_BATCH: usize = 4096;

/// 排空紧跟 `first` 的一串滚轮事件，返回**全部事件的批次**与被推迟的首个非滚轮事件（归约成净量在 [`events::fold_wheel`]：滚轮是**增量**语义）。
fn coalesce_wheel(
    first: MouseEvent,
    next: impl FnMut() -> Option<Event>,
) -> (Vec<MouseEvent>, Option<Event>) {
    let mut batch = vec![first];
    let mut deferred = None;

    let mut next = next;
    while batch.len() < MAX_WHEEL_BATCH {
        match next() {
            Some(Event::Mouse(m))
                if matches!(
                    m.kind,
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                ) =>
            {
                batch.push(m);
            }
            Some(other) => {
                deferred = Some(other);
                break;
            }
            None => break,
        }
    }
    (batch, deferred)
}

/// 排空紧跟 `first` 的一串 `Drag(Left)`，**只留最后一个**（拖拽是**绝对位置**语义，中间位置无可观察效果，全画一帧纯属浪费）；首个非拖拽事件**不丢**，否则松手那一拍会被吞。
fn coalesce_drag(
    first: MouseEvent,
    next: impl FnMut() -> Option<Event>,
) -> (MouseEvent, Option<Event>) {
    let mut latest = first;
    let mut seen = 1usize;
    let mut next = next;

    while seen < MAX_WHEEL_BATCH {
        match next() {
            Some(Event::Mouse(m)) if m.kind == MouseEventKind::Drag(MouseButton::Left) => {
                latest = m;
                seen += 1;
            }
            Some(other) => return (latest, Some(other)),
            None => break,
        }
    }
    (latest, None)
}

fn event_loop<B: Backend<Error = std::io::Error> + Write + Send>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    mut outbound: Receiver<Outbound<CodingView>>,
    requests: &Sender<Request>,
    boundaries: &Sender<Boundary>,
) -> Result<(), TuiError> {
    let mut outbound_open = true;
    let mut last_tick = Instant::now();
    let mut frames = FrameSchedule::new(now_secs());

    loop {
        // 尺寸每轮重取：事件命中测试与滚动夹取都用它；窗口缩放后 wrap 行数会变。
        let size = terminal.size()?;

        // 1) 排空 Outbound（非阻塞）—— 单一出站写者，事件/视图/输出保序
        if outbound_open {
            loop {
                match outbound.try_recv() {
                    Ok(out) => {
                        app.apply_outbound(out);
                        frames.mark();
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        outbound_open = false;
                        break;
                    }
                }
            }
        }

        // 1b) 排空 Outbound **之后**立刻检查浮层意图 —— `apply_outbound` 可能刚设上 `pending_prompt`。
        if let Some(kind) = app.pending_prompt.take() {
            run_prompt(
                kind,
                terminal,
                app,
                &mut outbound,
                &mut outbound_open,
                requests,
            );
            // 浮层关闭后底衬要回到主界面。
            frames.mark();
        }

        // 2) 状态行提示过期 / Working 动画节拍：提示过期是屏幕上**唯一**的时间驱动文字，**不在 turn 中也必须跑**（`已复制` 几乎总在空闲时发生）。
        tick_status_and_animation(app, &mut last_tick, &mut frames);

        // 贴边拖选靠「每轮醒来推自动滚动」驱动：先 mark 再结算，保证本轮 `frame_due` 一定为真。
        let edge_dragging = app.selection.is_dragging() && app.selection.edge() != 0;
        if edge_dragging {
            frames.mark();
        }

        // 3) 到期才夹取滚动并画：`drag_tick` 重算 `top_row`、`compute_max_scroll` 依赖它，两者都必须在 draw **之前**。
        if frames.frame_due(now_secs()) {
            selection::drag_tick(app, size.width, size.height, Instant::now());
            app.compute_max_scroll(size.width, size.height);
            terminal.draw(|frame| draw::ui(frame, app))?;
        }

        // 4) 等输入，最多 poll 周期（拖选贴边时缩短周期 —— 自动滚动靠它驱动）；事件只置脏，下一轮开头立刻画。
        if crossterm::event::poll(poll_interval(edge_dragging))? {
            let event = crossterm::event::read()?;
            handle_input_event(
                event,
                terminal,
                app,
                &mut outbound,
                &mut outbound_open,
                requests,
                boundaries,
                size.width,
                size.height,
                &mut frames,
            )?;
        }

        // 5) 退出判据
        if app.should_quit {
            break;
        }
        // app 线程消失且没有在跑的 turn → 没有对话对象了
        if !outbound_open && !app.is_turning {
            break;
        }
    }
    Ok(())
}

/// 状态行提示过期与 Working 动画节拍（两者都是时间驱动的，回合外也要跑）。
fn tick_status_and_animation(app: &mut App, last_tick: &mut Instant, frames: &mut FrameSchedule) {
    let had_status_note = app.status_note.is_some();
    app.expire_status_note();
    if had_status_note && app.status_note.is_none() {
        frames.mark();
    }
    if app.is_turning && last_tick.elapsed() >= TICK_INTERVAL {
        app.tick_working();
        *last_tick = Instant::now();
        frames.mark();
    }
}

/// 消费一个 crossterm 事件（含滚轮 / 拖拽合批与推迟事件）并收口挂起与浮层意图。
#[allow(clippy::too_many_arguments)]
fn handle_input_event<B: Backend<Error = std::io::Error> + Write + Send>(
    event: Event,
    terminal: &mut Terminal<B>,
    app: &mut App,
    outbound: &mut Receiver<Outbound<CodingView>>,
    outbound_open: &mut bool,
    requests: &Sender<Request>,
    boundaries: &Sender<Boundary>,
    width: u16,
    height: u16,
    frames: &mut FrameSchedule,
) -> Result<(), TuiError> {
    // 两类高频事件各自合批：**滚轮**批内累加净位移（增量语义）；**拖拽**只留最后落点（绝对位置语义）。两者都必须把碰到的首个异类事件**推迟**到本轮尾部消费，否则松手 / 按键会被吞一拍。
    let next_event = || {
        if !crossterm::event::poll(Duration::ZERO).ok()? {
            return None;
        }
        crossterm::event::read().ok()
    };
    match event {
        Event::Mouse(m)
            if matches!(
                m.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) =>
        {
            let (batch, deferred) = coalesce_wheel(m, next_event);
            // 批内只施加**一次**净位移 ⇒ 一次 `layout.sync`；与逐事件累加等价。
            events::scroll_wheel_batch(app, width, height, events::fold_wheel(&batch));
            if let Some(other) = deferred {
                handle_round(
                    app,
                    other,
                    requests,
                    boundaries,
                    width,
                    height,
                    &mut write_clipboard,
                    &mut read_system_clipboard,
                );
            }
        }
        Event::Mouse(m) if m.kind == MouseEventKind::Drag(MouseButton::Left) => {
            let (latest, deferred) = coalesce_drag(m, next_event);
            handle_round(
                app,
                Event::Mouse(latest),
                requests,
                boundaries,
                width,
                height,
                &mut write_clipboard,
                &mut read_system_clipboard,
            );
            if let Some(other) = deferred {
                handle_round(
                    app,
                    other,
                    requests,
                    boundaries,
                    width,
                    height,
                    &mut write_clipboard,
                    &mut read_system_clipboard,
                );
            }
        }
        other => handle_round(
            app,
            other,
            requests,
            boundaries,
            width,
            height,
            &mut write_clipboard,
            &mut read_system_clipboard,
        ),
    }
    // 任何 crossterm 事件（含被推迟消费的异类事件）都可能改状态 ⇒ 必须重画。
    frames.mark();
    // `Ctrl+L`：清屏并作废差分缓冲 ⇒ 下一帧全量重发（外部写入把画面冲乱时的兜底）。
    if std::mem::take(&mut app.pending_redraw) {
        force_full_redraw(terminal)?;
        frames.mark();
    }
    // `Ctrl+Z`：**先画完当前帧再挂起**，否则回前台重画的还是挂起前的旧画面。
    if std::mem::take(&mut app.pending_suspend) {
        if frames.frame_due(now_secs()) {
            app.compute_max_scroll(width, height);
            terminal.draw(|frame| draw::ui(frame, app))?;
        }
        suspend_and_resume(terminal)?;
        frames.mark();
    }
    // `/login`、`/model` 无参、`/resume` 要开模态浮层 —— 画屏需要 Terminal，而 `events.rs` 没有，于是它只留意图。
    if let Some(kind) = app.pending_prompt.take() {
        run_prompt(kind, terminal, app, outbound, outbound_open, requests);
        frames.mark();
    }
    Ok(())
}

// ---- 模态浮层（`Prompter` 的 TUI 实现） ----

/// 跑一条 `Action::Prompt` 命令：模态问答 → 一条 [`Request`]（或回填输入框）；**取消不改任何状态**（`Err(Cancelled)` 直接吞掉）。
fn run_prompt<B: Backend<Error = std::io::Error> + Write + Send>(
    kind: PromptKind,
    terminal: &mut Terminal<B>,
    app: &mut App,
    outbound: &mut Receiver<Outbound<CodingView>>,
    outbound_open: &mut bool,
    requests: &Sender<Request>,
) {
    // `/theme` 无参：**实时预览**浮层，在 [`resolve_prompt`] **之前**分流 —— 后者的 `Prompter::select` 只回传最终选中项，结构上做不了逐键预览。
    if matches!(kind, PromptKind::PickTheme) {
        let outcome = {
            let prompter = TuiPrompter::new(
                &mut *terminal,
                &mut *app,
                &mut *outbound,
                &mut *outbound_open,
            );
            prompter.lock().apply_theme_modal()
        };
        match outcome {
            Ok(close) => {
                // 确认：预览已把主题设成 `kind` ⇒ 只补本地回显 + 单向同步；Esc：已还原且 `request()` 为 `None`。
                if let Some(kind) = close.confirmed() {
                    app.transcript
                        .push(TranscriptLine::System(format!("theme: {}", kind.name())));
                    app.follow = true;
                }
                if let Some(req) = close.request() {
                    apply_prompt_outcome(app, requests, Ok(PromptOutcome::Request(req)));
                }
            }
            Err(e) => apply_prompt_outcome(app, requests, Err(e)),
        }
        return;
    }

    // 视图快照必须在把 `app` 借给 prompter **之前**取走（CodingView 是 Clone）
    let view = app.view.clone();
    // `take()` 同时清空 `pending_sessions`：浮层结束时不再残留旧列表。
    let sessions = app.pending_sessions.take().unwrap_or_default();
    let current_path = app.view.session_path.clone();

    let outcome = {
        let prompter = TuiPrompter::new(
            &mut *terminal,
            &mut *app,
            &mut *outbound,
            &mut *outbound_open,
        );
        match kind {
            // 会话候选来自 `App.pending_sessions`（与 `&CodingView` 不同源）⇒ 独立解析器。
            PromptKind::PickSession => {
                resolve_session_pick(&prompter, &sessions, current_path.as_deref())
            }
            _ => resolve_prompt(kind, &prompter, &view),
        }
    };

    apply_prompt_outcome(app, requests, outcome);
}

/// 把一条模态问答的**结局**落进 `App` / 请求信道（抽成自由函数是为了能钉住「取消不改任何状态」这条契约）。
fn apply_prompt_outcome(
    app: &mut App,
    requests: &Sender<Request>,
    outcome: Result<PromptOutcome, PromptError>,
) {
    match outcome {
        Ok(PromptOutcome::Request(req)) => {
            app.note_request_sent(&req);
            if requests.blocking_send(req).is_err() {
                app.should_quit = true;
            }
        }
        // `/skills` 选中：**只回填输入框，不发送**（光标留在末尾，用户补参数后自行回车）；此时输入框必空 ⇒ `insert_str` 即「从头写入」。
        Ok(PromptOutcome::Prefill(text)) => app.input.insert_str(&text),
        // 有意义的无操作（`/resume` 选中当前会话）：不发请求，但**不静默**。
        Ok(PromptOutcome::NoOp(hint)) => {
            app.transcript.push(TranscriptLine::System(hint));
            app.follow = true;
        }
        Err(PromptError::Cancelled) => {}
        // 浮层里的 Ctrl-C = **关程序**（与空闲时同义）：只关浮层会把用户退回聊天界面，是另一种「没生效」。
        Err(PromptError::Quit) => app.should_quit = true,
        Err(PromptError::Other(msg)) => {
            app.transcript
                .push(TranscriptLine::System(format!("命令失败：{msg}")));
            app.follow = true;
        }
    }
}

/// 模态浮层的绘制后端：三份借用打包在一起；`Mutex` 只因 [`Prompter`] 要 `&self` 而画屏要 `&mut Terminal`（UI 线程单线程，锁无人争用）；**禁止在 `Prompter` 实现内部重入 `select` / `text`** —— 不可重入，重入即自锁死锁。
struct ModalHost<'a, B: Backend<Error = std::io::Error> + Write> {
    terminal: &'a mut Terminal<B>,
    app: &'a mut App,
    outbound: &'a mut Receiver<Outbound<CodingView>>,
    outbound_open: &'a mut bool,
}

/// [`Prompter`] 的 TUI 实现（`run.rs` 内，因为它握着 `Terminal`）。
pub(crate) struct TuiPrompter<'a, B: Backend<Error = std::io::Error> + Write>(
    Mutex<ModalHost<'a, B>>,
);

impl<'a, B: Backend<Error = std::io::Error> + Write> TuiPrompter<'a, B> {
    fn new(
        terminal: &'a mut Terminal<B>,
        app: &'a mut App,
        outbound: &'a mut Receiver<Outbound<CodingView>>,
        outbound_open: &'a mut bool,
    ) -> Self {
        Self(Mutex::new(ModalHost {
            terminal,
            app,
            outbound,
            outbound_open,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, ModalHost<'a, B>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<B: Backend<Error = std::io::Error> + Write + Send> Prompter for TuiPrompter<'_, B> {
    fn select(
        &self,
        prompt: &str,
        options: Vec<String>,
        page_size: usize,
    ) -> Result<String, PromptError> {
        self.lock().select_modal(prompt, &options, page_size)
    }

    fn text(&self, prompt: &str, help: Option<&str>) -> Result<String, PromptError> {
        self.lock().text_modal(prompt, help)
    }
}

impl<B: Backend<Error = std::io::Error> + Write> ModalHost<'_, B> {
    /// 模态打开期间继续排空 `Outbound`（否则 agent 吐事件会把有界信道灌满、把 app 线程堵在发送端）；**不在这里开嵌套浮层**（只存起来，主循环的检查点自会开）。
    fn drain_outbound(&mut self) {
        if !*self.outbound_open {
            return;
        }
        loop {
            match self.outbound.try_recv() {
                Ok(out) => self.app.apply_outbound(out),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    *self.outbound_open = false;
                    break;
                }
            }
        }
    }

    /// 选项选择器：**常驻筛选输入框**（大小写不敏感子串）+ ↑↓ 移动（回卷）、Enter 确认、Esc 取消；**Enter 在无匹配时不动作**（既不确认也不取消）。
    fn select_modal(
        &mut self,
        prompt: &str,
        options: &[String],
        page_size: usize,
    ) -> Result<String, PromptError> {
        if options.is_empty() {
            return Err(PromptError::Other(format!("{prompt}：没有可选项")));
        }
        let mut query = InputBuffer::new();
        let mut selected = 0usize;
        loop {
            self.drain_outbound();
            if !*self.outbound_open {
                // app 线程没了 —— 问谁都没意义
                return Err(PromptError::Cancelled);
            }
            // 每帧现算：查询变了、候选被 app 侧刷过都自动跟上；`selected` 记的是**过滤后**的下标，必须跟着收敛。
            let filtered = filter_indices(options, &query.text);
            selected = clamp_selection(selected, filtered.len());

            // 借位拆开：`terminal.draw(|f| …)` 的闭包要同时拿 app 与 terminal
            let app = &mut *self.app;
            let terminal = &mut *self.terminal;
            terminal.draw(|f| {
                draw::ui_with_modal(
                    f,
                    app,
                    draw::Modal::Select {
                        prompt,
                        options,
                        filtered: &filtered,
                        selected,
                        query: &query,
                        page_size,
                    },
                )
            })?;

            if !crossterm::event::poll(POLL_INTERVAL)? {
                continue;
            }
            match crossterm::event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                    // `Ctrl+Z` 在浮层里也生效：不接的话它会落到下面的通配臂（被当成筛选字符串）；浮层没有输入可丢。
                    KeyCode::Char('z') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        suspend_and_resume(self.terminal)?;
                    }
                    KeyCode::Up => selected = modal_move(selected, filtered.len(), true),
                    KeyCode::Down => selected = modal_move(selected, filtered.len(), false),
                    KeyCode::Enter if !filtered.is_empty() => {
                        return Ok(options[filtered[selected]].clone());
                    }
                    KeyCode::Enter => {}
                    KeyCode::Esc => return Err(PromptError::Cancelled),
                    // Ctrl-C 在浮层里也是「关程序」，不能被吞掉。
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Err(PromptError::Quit);
                    }
                    KeyCode::Backspace => query.backspace(),
                    KeyCode::Delete => query.delete_forward(),
                    KeyCode::Left => query.cursor_left(),
                    KeyCode::Right => query.cursor_right(),
                    KeyCode::Home => query.cursor_home(),
                    KeyCode::End => query.cursor_end(),
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        query.insert_char(c)
                    }
                    _ => {}
                },
                // 粘贴进来的多行也只是一段筛选串（与 `text_modal` 同规，不与 Enter 混淆）
                Event::Paste(text) => query.insert_str(&text),
                // 浮层吃滚轮：候选超一屏时不必逐项按键；窗口位置由 `selected` 推出，故滚轮只移高亮。
                Event::Mouse(m) => {
                    if let Some(up) = wheel_direction(m.kind) {
                        selected = modal_wheel(selected, filtered.len(), up);
                    }
                }
                _ => {}
            }
        }
    }

    /// 主题浮层：**每移一格立即预览**（`app.set_theme`），Enter 确认（发 `Request::SetTheme` 落盘）、Esc 还原、`Ctrl-C` 先还原再退（退出的 scrollback 用回原配色）。
    fn apply_theme_modal(&mut self) -> Result<ThemeModalClose, PromptError> {
        let labels: Vec<String> = ThemeKind::ALL
            .iter()
            .map(|k| k.label().to_string())
            .collect();
        let mut state = ThemeModalState {
            opened_with: self.app.theme,
            selected: self.app.theme,
        };
        // 无查询框：候选恒为全体（`theme_index` 给的高亮就是 `options` 的下标）。
        let filtered: Vec<usize> = (0..labels.len()).collect();
        let query = InputBuffer::new();
        loop {
            self.drain_outbound();
            if !*self.outbound_open {
                // app 线程没了 —— 问谁都没意义；**仍先还原主题**（否则「退出前最后一眼」与「落盘值」撕裂）。
                self.app.set_theme(state.opened_with);
                return Err(PromptError::Cancelled);
            }

            let selected = theme_index(state.selected);
            let app = &mut *self.app;
            let terminal = &mut *self.terminal;
            terminal.draw(|f| {
                draw::ui_with_modal(
                    f,
                    app,
                    draw::Modal::Select {
                        prompt: "主题（↑↓ 预览，Enter 确认，Esc 取消）",
                        options: &labels,
                        filtered: &filtered,
                        selected,
                        query: &query,
                        page_size: PROMPT_PAGE_SIZE,
                    },
                )
            })?;

            if !crossterm::event::poll(POLL_INTERVAL)? {
                continue;
            }
            let key = match crossterm::event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    // Ctrl-C 在浮层里也是「关程序」，不能被吞掉（同 `select_modal`）。
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        self.app.set_theme(state.opened_with);
                        return Err(PromptError::Quit);
                    }
                    // Ctrl-Z 在浮层里也挂起（同 `select_modal`）；主题预览是本地量，回前台后从当前选中项继续。
                    if key.code == KeyCode::Char('z')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        suspend_and_resume(self.terminal)?;
                        continue;
                    }
                    match key.code {
                        KeyCode::Up => ThemeKey::Up,
                        KeyCode::Down => ThemeKey::Down,
                        KeyCode::Enter => ThemeKey::Enter,
                        KeyCode::Esc => ThemeKey::Esc,
                        _ => ThemeKey::Other,
                    }
                }
                // 粘贴 / 鼠标 / 松开事件：无查询框，一律忽略。
                _ => ThemeKey::Other,
            };

            // 借位拆开：`apply` 要 `&mut self.app`，而 `state` 是本地量。
            let app = &mut *self.app;
            let mut apply = |kind: ThemeKind| app.set_theme(kind);
            if let Some(close) = apply_theme_step(&mut state, key, &mut apply) {
                return Ok(close);
            }
        }
    }

    /// 单行文本输入（`/login` 的 api_key）：Enter 确认、Esc 取消、Ctrl-C 关程序。
    fn text_modal(&mut self, prompt: &str, help: Option<&str>) -> Result<String, PromptError> {
        let mut buf = InputBuffer::new();
        loop {
            self.drain_outbound();
            if !*self.outbound_open {
                return Err(PromptError::Cancelled);
            }
            let app = &mut *self.app;
            let terminal = &mut *self.terminal;
            terminal.draw(|f| {
                draw::ui_with_modal(
                    f,
                    app,
                    draw::Modal::Text {
                        prompt,
                        help,
                        input: &buf,
                    },
                )
            })?;

            if !crossterm::event::poll(POLL_INTERVAL)? {
                continue;
            }
            match crossterm::event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                    KeyCode::Enter => return Ok(buf.take().trim().to_string()),
                    KeyCode::Esc => return Err(PromptError::Cancelled),
                    // Ctrl-C 在浮层里也是「关程序」（与 `select_modal` 同规）。
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Err(PromptError::Quit);
                    }
                    // Ctrl-Z 挂起：输入缓冲在栈上，回前台后照旧（不丢已敲的字）。
                    KeyCode::Char('z') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        suspend_and_resume(self.terminal)?;
                    }
                    KeyCode::Backspace => buf.backspace(),
                    KeyCode::Delete => buf.delete_forward(),
                    KeyCode::Left => buf.cursor_left(),
                    KeyCode::Right => buf.cursor_right(),
                    KeyCode::Home => buf.cursor_home(),
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        buf.insert_char(c)
                    }
                    _ => {}
                },
                // 粘贴进来的多行也只是一段文本（不与 Enter 混淆）
                Event::Paste(text) => buf.insert_str(&text),
                _ => {}
            }
        }
    }
}

/// 退出恢复：把**退出摘要**（session id / 模型 / 用量 / 时长）写回主屏 scrollback，再离开 alt-screen；**不回放对话内容**（要看用 `--resume`），也**不做绝对定位**（`CSI ?1049l` 已把光标放回启动输出的下一行）。
fn restore_terminal<B: Backend<Error = std::io::Error> + Write>(
    terminal: &mut Terminal<B>,
    app: &App,
) {
    let lines = draw::exit_summary_lines(app);

    let mut out = std::io::stdout();
    let _ = write!(out, "{}", exit_payload(&lines));
    let _ = out.flush();

    let _ = disable_raw_mode();
    let _ = terminal.show_cursor();
}

/// `Ctrl+Z`：退回后台直到 `SIGCONT`；**先把终端模式还回去**（raw mode + alt-screen 下 shell 收不到回显），再向**整个进程组**发 `SIGTSTP`（发给自身只会暂停本线程，shell 的 job control 认的是整个作业）。
#[cfg(unix)]
fn suspend_and_resume<B: Backend<Error = std::io::Error> + Write>(
    terminal: &mut Terminal<B>,
) -> Result<(), TuiError> {
    // 只把终端模式还回去：回放对话到主屏是**退出**的行为，挂起不需要。
    let mut out = std::io::stdout();
    let _ = write!(out, "{}", restore_sequence());
    let _ = out.flush();
    let _ = disable_raw_mode();
    let _ = terminal.show_cursor();

    // SAFETY: 无参数、无返回值；`kill(2)` 对进程组 0 = 本进程组，不碰内存。
    unsafe {
        libc::kill(0, libc::SIGTSTP);
    }
    // 回到这里 = 已收到 `SIGCONT`；必须重进 alt-screen（挂起时鼠标 / 括号粘贴 / 键盘增强全被关掉了）。
    let _ = enter_terminal()?;
    force_full_redraw(terminal)
}

/// 清掉终端画面并作废 ratatui 的差分缓冲 ⇒ 下一帧整屏重发；用 `resize` 而非 `Terminal::clear()`（后者靠向终端查光标位置，读 stdin 会与 crossterm 抢字节并在无应答时阻塞）。
fn force_full_redraw<B: Backend<Error = std::io::Error> + Write>(
    terminal: &mut Terminal<B>,
) -> Result<(), TuiError> {
    let size = terminal.size()?;
    terminal.resize(ratatui::layout::Rect::new(0, 0, size.width, size.height))?;
    Ok(())
}

/// 非 unix 平台没有作业控制（本仓只支持 Linux/macOS，保留空实现保证可编译）。
#[cfg(not(unix))]
fn suspend_and_resume<B: Backend<Error = std::io::Error> + Write>(
    _terminal: &mut Terminal<B>,
) -> Result<(), TuiError> {
    Ok(())
}

/// `/copy` 的载荷：OSC 52 剪贴板转义序列（`ESC ] 52 ; c ; <base64> BEL`），**唯一**能穿过 SSH / 容器 / tmux 的通道（那些环境里没有本机工具）。
fn clipboard_sequence(text: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4 + 8);
    out.push_str("\x1b]52;c;");

    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        // 每组的第几字节存在 ⇒ 输出几个字符（余 1 字节出 2 字符，余 2 出 3，整 3 出 4）。
        let keep = chunk.len() + 1;
        for i in 0..4 {
            if i < keep {
                let idx = ((n >> (18 - 6 * i)) & 0x3f) as usize;
                out.push(ALPHABET[idx] as char);
            } else {
                out.push('=');
            }
        }
    }

    out.push('\x07');
    out
}

/// 读系统剪贴板；取不到（无本机工具 / 非 0 退出 / 空内容）⇒ `None`；**不发 OSC 52 读请求** —— 它的**读**形态要求终端回写到 stdin，而那字节流正被 crossterm 占着（两路读会互相吞事件）。
fn read_system_clipboard() -> Option<String> {
    for (program, args) in clipboard_readers() {
        if let Some(text) = run_reader(program, &args) {
            // 空白剪贴板等同「没内容」：粘一段纯空格比什么都不做更意外。
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// 各平台的剪贴板**读取**命令（顺序与 [`clipboard_writers`] 一致：Wayland 优先）。
fn clipboard_readers() -> Vec<(&'static str, Vec<&'static str>)> {
    let mut v: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty()) {
        v.push(("wl-paste", vec!["--no-newline"]));
    }
    v.push(("xsel", vec!["--clipboard", "--output"]));
    v.push(("xclip", vec!["-selection", "clipboard", "-o"]));
    v.push(("pbpaste", vec![]));
    v.push(("wl-paste", vec!["--no-newline"]));
    v
}

/// 跑一个读取工具并取它的 stdout；命令缺失 / 非 0 退出 / 非 UTF-8 ⇒ `None`；工具带的尾随换行**按原样保留**（猜「哪个换行是工具加的」必然猜错一半）。
fn run_reader(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// 把文本写进**系统**剪贴板：**本机工具与 OSC 52 两条路都走**（失败都是静默的，无法探测终端是否支持）；工具那条先写，成功时 OSC 52 只作冗余。
fn write_clipboard(text: &str) {
    write_system_clipboard(text);
    let mut out = std::io::stdout();
    let _ = out.write_all(clipboard_sequence(text).as_bytes());
    let _ = out.flush();
}

/// 各平台的剪贴板写入命令（只选本机存在的一个，按序优先）；`WAYLAND_DISPLAY` 有值时 Wayland 工具优先（`xsel` 写进去的只有 X 客户端看得见）。
fn clipboard_writers() -> Vec<(&'static str, Vec<&'static str>)> {
    let mut v: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty()) {
        v.push(("wl-copy", vec![]));
    }
    v.push(("xsel", vec!["--clipboard", "--input"]));
    v.push(("xclip", vec!["-selection", "clipboard"]));
    v.push(("pbcopy", vec![]));
    v.push(("wl-copy", vec![]));
    v.push(("clip.exe", vec![]));
    v
}

/// 本机命令行剪贴板工具（不依赖任何 crate）；写入**全异步**，且 **stdin 写完就 drop** —— `xsel` / `xclip` 靠 EOF 判断「粘完了」，不关会永远挂着并占着 selection。
fn write_system_clipboard(text: &str) {
    for (program, args) in clipboard_writers() {
        if spawn_writer(program, &args, text) {
            return;
        }
    }
}

/// 启动一个写入工具并把 `text` 输到它的 stdin；`true` = 成功发出；返回后**不等子进程**。
fn spawn_writer(program: &str, args: &[&str], text: &str) -> bool {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        // 工具不存在 / 无权限：试下一个；**不打印** —— 复制失败时多一行无关报错比静默失败更吵。
        Err(_) => return false,
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
        // drop 即关闭 ⇒ 子进程读到 EOF，开始退出。
    }
    // `xsel` **写完后不会自己退**（X11 语义：selection 的拥有者必须是个活进程）⇒ 不 wait、不 kill；下次复制时新进程接管 selection，旧的自动退出。
    true
}

/// 终端状态恢复的字节序列：开换行 / 退 alt-screen / 关括号粘贴 / 弹键盘增强；正常退出与 panic hook **共用这一份**，且只含**字节序列**（`disable_raw_mode()` 是系统调用，由两个调用方各自发）。
fn restore_sequence() -> String {
    let mut restore: Vec<u8> = Vec::new();
    let _ = crossterm::queue!(
        restore,
        EnableLineWrap,
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableMouseCapture,
        PopKeyboardEnhancementFlags
    );
    String::from_utf8_lossy(&restore).into_owned()
}

/// 退出时写给终端的**全部字节**：前段是终端状态恢复（换行 / 退出 alt-screen / 关括号粘贴 / 弹键盘增强），后段是逐行 `\r\x1b[2K{line}\x1b[0m`、行间 `\r\n`、末尾一个 `\r\n`，且**不含任何光标定位转义**。
fn exit_payload(lines: &[String]) -> String {
    // 前段：终端状态恢复 —— 与 panic hook 共用同一份序列（改一处即两处都改）。
    let mut out = restore_sequence();

    // 后段：回放。**不含任何光标定位转义** —— 落点由 `?1049l` 恢复。
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str("\r\x1b[2K");
        out.push_str(line);
        out.push_str("\x1b[0m");
    }
    out.push_str("\r\n");
    out
}

// ---- panic 边界 ----

/// 装 panic hook，使**任何绘制路径的 panic** 都先恢复终端再交给上游默认 hook（`event_loop` panic 时 unwind 会跳过 [`restore_terminal`]）；hook 体**不** `process::exit`、**不** `catch_unwind` —— 失败即退出比带伤续跑安全。
fn install_panic_hook() {
    let delegate = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        panic_hook_body(restore_terminal_on_panic, &*delegate, info);
    }));
}

/// panic hook 的**体**：先跑注入的恢复动作，再把控制权交给上游 delegate；泛型 `T` 只为实现可单测（假 `T = ()` 即可断言顺序，无需触发真 panic）。
fn panic_hook_body<T>(restore: impl FnOnce(), delegate: &(dyn Fn(&T) + Sync), info: &T) {
    restore();
    delegate(info);
}

/// panic 路径上的**真**恢复动作：best-effort，每步吞 IO 错误、**绝不二次 panic**（顺序：恢复字节序列 → `disable_raw_mode()` → 显示光标）。
fn restore_terminal_on_panic() {
    let mut out = std::io::stdout();
    let _ = write!(out, "{}", restore_sequence());
    let _ = out.flush();
    let _ = disable_raw_mode();
    // 绘制中途 panic 时光标可能仍处于隐藏状态，恢复回显。
    let _ = execute!(out, Show);
}

/// 终端挂断判定：`POLLHUP` / `POLLERR` / `POLLNVAL` 任一置位即视为终端已消失。
#[cfg(unix)]
fn tty_hung_up(revents: libc::c_short) -> bool {
    (revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
}

/// 选一个与 crossterm 读取的终端等价的 fd 供看守线程 poll：优先 dup 已打开的 tty（0 → 1 → 2）—— Darwin 的 `poll(2)` 对**新打开**的 `/dev/tty` 恒报 `POLLNVAL`；三者都不是 tty 时返回 `None`（不启动线程）。
#[cfg(unix)]
fn hangup_watch_fd() -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd};

    for fd in [0, 1, 2] {
        // SAFETY: isatty 只读该 fd 的类型信息。
        if unsafe { libc::isatty(fd) } != 1 {
            continue;
        }
        // 用 `F_DUPFD_CLOEXEC` 而非 `dup`（看守 fd 活到进程结束，不带 CLOEXEC 会被子进程继承）；SAFETY: 成功时返回带 `FD_CLOEXEC` 的新 fd，所有权归 `OwnedFd`。
        let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if raw < 0 {
            return None;
        }
        return Some(unsafe { OwnedFd::from_raw_fd(raw) });
    }
    None
}

/// 终端挂断看守线程：终端消失后 crossterm 0.29 的 `try_read` 不 break ⇒ `poll` 永不返回、主线程 100% CPU 自旋，故由本线程用 `libc::poll` 盯住同一 tty fd（见 [`hangup_watch_fd`]）并退出进程。
#[cfg(unix)]
fn spawn_tty_hangup_watchdog() {
    let Some(watch) = hangup_watch_fd() else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("yushan-tty-watchdog".into())
        .spawn(move || {
            loop {
                let fd = std::os::fd::AsRawFd::as_raw_fd(&watch);
                let mut pfd = libc::pollfd {
                    fd,
                    // 必须请求 `POLLIN`：Darwin 的 `poll(2)` 在未请求 `POLLIN` 时**不会**上报 `POLLHUP`。
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` 指向本栈上有效的 `pollfd`，`nfds = 1`，超时 1000ms。
                let n = unsafe { libc::poll(&mut pfd, 1, 1000) };
                if n < 0 {
                    // EINTR 直接重试；其余持续性错误限速，否则会退化成 100% 自旋。
                    if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    continue;
                }
                if n > 0 {
                    if tty_hung_up(pfd.revents) {
                        // 终端已消失：恢复是 best-effort（写向死 tty 无害），然后退出。
                        restore_terminal_on_panic();
                        std::process::exit(0);
                    }
                    // 普通输入醒来：本线程不读 stdin，故睡 50ms（把唤醒上限压到 20 次/秒）以免粘贴期间空转。
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });
}

/// 非 unix 平台没有这个故障模式（本仓只支持 Linux/macOS，保留空实现保证可编译）。
#[cfg(not(unix))]
fn spawn_tty_hangup_watchdog() {}

/// 模态选择器里 ↑↓ 的落点（回卷；空列表原地不动）。
/// 浮层滚轮：方向 `true` = 向上（前一页）。与 `modal_move` 的区别是不环绕 ——
/// 滚到两端就停，否则滚过头会突然跳回另一端。
fn modal_wheel(selected: usize, len: usize, up: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if up {
        selected.saturating_sub(1)
    } else {
        (selected + 1).min(len - 1)
    }
}

/// 滚轮事件的归一：只有垂直两个方向有语义（单列竖排）。
fn wheel_direction(kind: crossterm::event::MouseEventKind) -> Option<bool> {
    use crossterm::event::MouseEventKind as K;
    match kind {
        K::ScrollUp => Some(true),
        K::ScrollDown => Some(false),
        _ => None,
    }
}

fn modal_move(selected: usize, len: usize, up: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if up {
        if selected == 0 { len - 1 } else { selected - 1 }
    } else {
        (selected + 1) % len
    }
}

/// 模态选择器的**筛选**：返回匹配项在 `options` 里的下标（保序）；空 `query` ⇒ 全选；匹配对象是**整条候选串**、大小写不敏感、子串（`to_lowercase` / `contains` 都在 char 边界工作，CJK 不 panic）。
fn filter_indices(options: &[String], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..options.len()).collect();
    }
    let needle = query.to_lowercase();
    options
        .iter()
        .enumerate()
        .filter(|(_, o)| o.to_lowercase().contains(&needle))
        .map(|(i, _)| i)
        .collect()
}

/// 筛选结果变化后把高亮收敛进新范围 —— **防越界**（`selected` 从过滤前继承，不收敛下一帧 `filtered[selected]` 会 panic）；收敛到**最后一项**而非 0，删字符时高亮停在附近。
fn clamp_selection(selected: usize, filtered_len: usize) -> usize {
    if filtered_len == 0 {
        0
    } else {
        selected.min(filtered_len - 1)
    }
}

// ---- 主题浮层（实时预览） ----

/// 主题浮层的**状态**；`opened_with` 是打开那一刻的 `App.theme`，Esc / Ctrl-C 拿它还原。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThemeModalState {
    pub opened_with: ThemeKind,
    pub selected: ThemeKind,
}

/// 主题浮层关心的键；其余键一律 [`ThemeKey::Other`] —— 本浮层**无查询框**，不做过滤。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeKey {
    Up,
    Down,
    Enter,
    Esc,
    Other,
}

/// 一次按键的**纯决策结果**。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeModalStep {
    /// 高亮移到了新主题：调用方应**立即** `app.set_theme(kind)`（预览）。
    Preview(ThemeKind),
    /// 取消：调用方应 `app.set_theme(kind)` 还原并关掉浮层（**不落盘**）。
    Restore(ThemeKind),
    /// 确认：关掉浮层，`kind` 由调用方单向同步给 app 落盘。
    Confirm(ThemeKind),
    /// 无动作（本浮层不用的键）。
    Ignore,
}

/// 「按键 → 下一步」的**纯函数**，不碰 `App`、不画屏；**本函数不改 `ThemeModalState`** —— 推进 `selected` 的责任在调用方（否则预览与高亮会分叉）。
pub(crate) fn theme_modal_step(state: ThemeModalState, key: ThemeKey) -> ThemeModalStep {
    match key {
        ThemeKey::Down => ThemeModalStep::Preview(state.selected.next()),
        ThemeKey::Up => ThemeModalStep::Preview(state.selected.prev()),
        // 恒用 `opened_with`（而非 `selected`）—— 「取消」的语义是回到进来时的样子，不是后退一步。
        ThemeKey::Esc => ThemeModalStep::Restore(state.opened_with),
        ThemeKey::Enter => ThemeModalStep::Confirm(state.selected),
        ThemeKey::Other => ThemeModalStep::Ignore,
    }
}

/// 主题浮层的**结局** —— 决定要不要发 `Request::SetTheme`（= 要不要落盘）：**预览已本地生效，取消就不能留下痕迹**。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeModalClose {
    /// Enter：`kind` 是用户确认的主题。
    Confirmed(ThemeKind),
    /// Esc（以及 Ctrl-C 的**还原语义**）：主题已回到打开时的值，**不发请求、不落盘**。
    Cancelled,
}

impl ThemeModalClose {
    /// 本结局要发出的请求 —— [`Self::Cancelled`] 恒为 `None`（不落盘）。
    fn request(&self) -> Option<Request> {
        match self {
            ThemeModalClose::Confirmed(kind) => Some(Request::SetTheme {
                theme: kind.name().to_string(),
            }),
            ThemeModalClose::Cancelled => None,
        }
    }

    /// 确认时返回选中的主题（用于本地回显）；取消时为 `None`。
    fn confirmed(&self) -> Option<ThemeKind> {
        match self {
            ThemeModalClose::Confirmed(kind) => Some(*kind),
            ThemeModalClose::Cancelled => None,
        }
    }
}

/// 把一次按键**施加**到浮层状态与 app 上；`apply` 是可测的「设主题」回调；返回 `Some(close)` = 浮层该关；**`selected` 的推进就在这里**（先写 `state.selected = k` 再 `apply(k)`）。
fn apply_theme_step(
    state: &mut ThemeModalState,
    key: ThemeKey,
    apply: &mut dyn FnMut(ThemeKind),
) -> Option<ThemeModalClose> {
    match theme_modal_step(*state, key) {
        ThemeModalStep::Preview(kind) => {
            state.selected = kind;
            apply(kind);
            None
        }
        ThemeModalStep::Restore(kind) => {
            apply(kind);
            Some(ThemeModalClose::Cancelled)
        }
        ThemeModalStep::Confirm(kind) => Some(ThemeModalClose::Confirmed(kind)),
        ThemeModalStep::Ignore => None,
    }
}

/// 主题在 [`ThemeKind::ALL`] 里的下标 —— 浮层高亮用（`ALL` 顺序即展示顺序）。
fn theme_index(kind: ThemeKind) -> usize {
    ThemeKind::ALL
        .iter()
        .position(|k| *k == kind)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    // ---- `/copy` 的载荷：OSC 52 剪贴板序列（含内联 base64） ----

    /// OSC 52 的形状：`ESC ] 52 ; c ; <base64> BEL`。
    #[test]
    fn test_clipboard_sequence_shape() {
        let seq = clipboard_sequence("hi");
        assert!(seq.starts_with("\x1b]52;c;"), "前缀不对：{seq:?}");
        assert!(seq.ends_with('\x07'), "须以 BEL 终止：{seq:?}");
        assert_eq!(&seq[7..seq.len() - 1], "aGk=", "payload 应为 base64");
    }

    /// **一轮里排空剪贴板的顺序**：被推迟的键盘事件必须先处理，否则「按 `Ctrl+C` 复制」要等下一个事件才生效。
    #[test]
    fn test_round_writes_clipboard_from_deferred_key() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (bnd_tx, _bnd_rx) = mpsc::channel(8);
        let mut app = App::new(CodingView::for_test());
        app.input.insert_str("要复制的草稿");
        app.input.select_all();

        // 键盘事件走的是 `deferred`（鼠标合并时被推迟的那条路）。
        let key = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let mut written: Vec<String> = Vec::new();
        handle_round(
            &mut app,
            key,
            &req_tx,
            &bnd_tx,
            120,
            40,
            &mut |t: &str| written.push(t.to_string()),
            &mut || None,
        );
        assert_eq!(
            written,
            vec!["要复制的草稿".to_string()],
            "同一轮里就要写出"
        );
        assert!(app.pending_clipboard.is_none(), "写完即清");
    }

    /// 没有可写内容时**一届都不调**（不得凭空写空串 —— 那会清空用户的剪贴板）。
    #[test]
    fn test_round_without_clipboard_never_calls_writer() {
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (bnd_tx, _bnd_rx) = mpsc::channel(8);
        let mut app = App::new(CodingView::for_test());
        let mut calls = 0;
        handle_round(
            &mut app,
            Event::Resize(0, 0),
            &req_tx,
            &bnd_tx,
            120,
            40,
            &mut |_: &str| calls += 1,
            &mut || None,
        );
        assert_eq!(calls, 0);
    }

    /// `Ctrl+V` → 读剪贴板 → 插进输入框；读不到（`None`）⇒ **不动输入框**（「按了没反应」比「草稿被清空」好）。
    #[test]
    fn test_round_pastes_into_input() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (bnd_tx, _bnd_rx) = mpsc::channel(8);
        let mut app = App::new(CodingView::for_test());
        app.input.insert_str("草稿");

        let key = Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        let mut written: Vec<String> = Vec::new();
        handle_round(
            &mut app,
            key,
            &req_tx,
            &bnd_tx,
            120,
            40,
            &mut |t: &str| written.push(t.to_string()),
            &mut || Some("粘进来的".to_string()),
        );
        assert_eq!(app.input.text, "草稿粘进来的", "插在光标处");
        assert!(!app.pending_paste, "读完即清标志");
        assert!(written.is_empty(), "读不是写：不得碰写剪贴板的出口");

        // 读失败：输入框保持原样（连标志一起清掉，否则下一轮会莫名其妙读一次）。
        app.pending_paste = true;
        handle_round(
            &mut app,
            Event::Resize(0, 0),
            &req_tx,
            &bnd_tx,
            120,
            40,
            &mut |_: &str| {},
            &mut || None,
        );
        assert_eq!(app.input.text, "草稿粘进来的", "读不到时不动输入框");
        assert!(!app.pending_paste, "失败也要清标志");
    }

    /// 同一轮里**先读后写**：反过来会把自己刚复制的文本粘回输入框。
    #[test]
    fn test_round_reads_before_writing() {
        use std::cell::Cell;
        let (req_tx, _req_rx) = mpsc::channel(8);
        let (bnd_tx, _bnd_rx) = mpsc::channel(8);
        let mut app = App::new(CodingView::for_test());

        let wrote = Cell::new(false);
        let read_saw_write = Cell::new(false);
        handle_round(
            &mut app,
            Event::Resize(0, 0),
            &req_tx,
            &bnd_tx,
            120,
            40,
            &mut |_: &str| wrote.set(true),
            &mut || {
                read_saw_write.set(wrote.get());
                None
            },
        );
        // 这一轮两条都没内容（都空），单独构造：读在前、写在后。
        app.pending_paste = true;
        app.pending_clipboard = Some("刚复制的".to_string());
        handle_round(
            &mut app,
            Event::Resize(0, 0),
            &req_tx,
            &bnd_tx,
            120,
            40,
            &mut |_: &str| wrote.set(true),
            &mut || {
                read_saw_write.set(wrote.get());
                None
            },
        );
        assert!(
            !read_saw_write.get(),
            "读必须在写之前：否则会把自己刚复制的文本粘回输入框"
        );
    }

    /// 本机剪贴板工具链的**形态**：每个候选都带完整参数，且 `xsel` 必须指定 `--clipboard`（不带它写的是 PRIMARY selection，而粘贴读的是 CLIPBOARD）。
    #[test]
    fn test_clipboard_writers_are_well_formed() {
        let writers = clipboard_writers();
        let xsel = writers
            .iter()
            .find(|(p, _)| *p == "xsel")
            .expect("xsel 必须在候选链里");
        assert_eq!(
            xsel.1,
            vec!["--clipboard", "--input"],
            "xsel 必须写 CLIPBOARD"
        );
        let xclip = writers
            .iter()
            .find(|(p, _)| *p == "xclip")
            .expect("xclip 必须在候选链里");
        assert_eq!(xclip.1, vec!["-selection", "clipboard"]);
        // macOS / Windows 兜底：两个都不带参数（它们本来就只写剪贴板）。
        assert!(writers.iter().any(|(p, a)| *p == "pbcopy" && a.is_empty()));
        assert!(writers.iter().any(|(p, _)| *p == "clip.exe"));
    }

    /// 子进程**真的收到了字节**，且 stdin 被关（否则工具永远等 EOF）。
    #[test]
    fn test_spawn_writer_feeds_child_stdin_and_closes_it() {
        let dir = std::env::temp_dir().join(format!(
            "yushan-clip-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("got.txt");
        let ok = if cfg!(windows) {
            spawn_writer(
                "cmd",
                &["/C", &format!("more > {}", out.display())],
                "剪贴板内容 abc",
            )
        } else {
            spawn_writer("sh", &["-c", &format!("cat > {}", out.display())], "剪贴板内容 abc")
        };
        assert!(ok, "spawn 应成功");

        // 子进程是异步的：等文件写出内容（最多 2s），不 sleep 一个固定值。
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got = String::new();
        while Instant::now() < deadline {
            got = std::fs::read_to_string(&out).unwrap_or_default();
            if got == "剪贴板内容 abc" {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got, "剪贴板内容 abc", "子进程 stdin 内容应当是待复制文本");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 命令不存在时返回 `false`（让调用方试下一个），不 panic。
    #[test]
    fn test_spawn_writer_reports_missing_program() {
        assert!(!spawn_writer("yushan-no-such-clipboard-tool-xyz", &[], "x"));
    }

    /// Wayland 会话里 `wl-copy` 必须**排第一**：XWayland 上的 `xsel` / `xclip` 写得进去，但原生 Wayland 应用（含浏览器）粘不到。
    #[test]
    fn test_clipboard_writer_prefers_wayland_when_present() {
        // 进程级 env 改写：就地锁一把（引 apps 侧 `test_env` 方向不允许）。
        static LOCK: Mutex<()> = Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("WAYLAND_DISPLAY");
        // SAFETY: 已持锁，同一时刻只有一个测试改这个变量。
        unsafe { std::env::set_var("WAYLAND_DISPLAY", "wayland-9") };
        let first = clipboard_writers()[0].0;
        match prev {
            // SAFETY: 同上。
            Some(v) => unsafe { std::env::set_var("WAYLAND_DISPLAY", v) },
            None => unsafe { std::env::remove_var("WAYLAND_DISPLAY") },
        }
        assert_eq!(first, "wl-copy", "Wayland 会话里 wl-copy 必须优先");
    }

    /// base64 三种余数（0/1/2 字节）都要对（`""` / `"a"` → `"YQ=="` / `"ab"` → `"YWI="` / `"abc"` → `"YWJj"`）。
    #[test]
    fn test_clipboard_base64_covers_all_remainders() {
        let payload = |s: &str| {
            let seq = clipboard_sequence(s);
            seq[7..seq.len() - 1].to_string()
        };
        assert_eq!(payload(""), "");
        assert_eq!(payload("a"), "YQ==");
        assert_eq!(payload("ab"), "YWI=");
        assert_eq!(payload("abc"), "YWJj");
        assert_eq!(payload("abcd"), "YWJjZA==");
    }

    /// UTF-8 多字节必须按**字节**编码，不能按字符 —— 中文是这档的高发区。
    #[test]
    fn test_clipboard_base64_encodes_utf8_bytes() {
        let payload = |s: &str| {
            let seq = clipboard_sequence(s);
            seq[7..seq.len() - 1].to_string()
        };
        // "中" = E4 B8 AD
        assert_eq!(payload("中"), "5Lit");
        // "中文" = E4 B8 AD E6 96 87
        assert_eq!(payload("中文"), "5Lit5paH");
    }

    /// 正文里的控制字符（含 ESC）不得截断序列 —— 文本直接拼进 OSC 时正文里的 `\x07` 会提前终止它。
    #[test]
    fn test_clipboard_payload_never_leaks_control_chars() {
        let seq = clipboard_sequence("evil\x07\x1b]52;c;AAAA\x07");
        assert_eq!(
            seq.matches('\x07').count(),
            1,
            "正文里的 BEL 不得进入序列：{seq:?}"
        );
        let payload = &seq[7..seq.len() - 1];
        assert!(
            payload
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '='),
            "payload 只含 base64 字母表：{payload}"
        );
    }

    #[test]
    fn test_modal_move_wraps_both_ways() {
        assert_eq!(modal_move(0, 3, false), 1, "下移");
        assert_eq!(modal_move(2, 3, false), 0, "到尾回卷");
        assert_eq!(modal_move(0, 3, true), 2, "到头回卷");
        assert_eq!(modal_move(1, 3, true), 0);
    }

    #[test]
    fn test_modal_move_on_empty_list_is_noop() {
        assert_eq!(modal_move(0, 0, true), 0);
        assert_eq!(modal_move(0, 0, false), 0);
    }

    /// 单元素列表上下移动都必须留在原地（否则 `options[selected]` 越界）。
    #[test]
    fn test_modal_move_single_option_stays() {
        assert_eq!(modal_move(0, 1, true), 0);
        assert_eq!(modal_move(0, 1, false), 0);
    }

    /// 浮层滚轮**不环绕**：滚到两端就停，否则滚过头会突然跳回另一端。
    #[test]
    fn test_modal_wheel_stops_at_ends() {
        assert_eq!(modal_wheel(0, 3, true), 0, "已在顶 ⇒ 不动");
        assert_eq!(modal_wheel(2, 3, false), 2, "已在底 ⇒ 不动");
        assert_eq!(modal_wheel(1, 3, true), 0);
        assert_eq!(modal_wheel(1, 3, false), 2);
        assert_eq!(modal_wheel(0, 0, true), 0, "空列表不得 panic");
        assert_eq!(modal_wheel(0, 0, false), 0);
    }

    /// 只有垂直滚轮有语义；水平与按键都返回 `None`（不得被当成上下。
    #[test]
    fn test_wheel_direction_only_vertical() {
        use crossterm::event::MouseEventKind as K;
        assert_eq!(wheel_direction(K::ScrollUp), Some(true));
        assert_eq!(wheel_direction(K::ScrollDown), Some(false));
        assert_eq!(wheel_direction(K::ScrollLeft), None);
        assert_eq!(wheel_direction(K::ScrollRight), None);
        assert_eq!(wheel_direction(K::Moved), None);
    }

    fn opts(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// 筛选：**不区分大小写**的子串匹配，空查询 = 全选，无命中 = 空。
    #[test]
    fn test_filter_indices_case_insensitive_substring() {
        let o = opts(&[
            "deepseek/deepseek-chat",
            "opencode-go/FLASH",
            "minimax/MiniMax-M3",
        ]);

        assert_eq!(
            filter_indices(&o, ""),
            vec![0, 1, 2],
            "空查询 = 全选（保序）"
        );
        assert_eq!(filter_indices(&o, "opencode"), vec![1]);
        assert_eq!(filter_indices(&o, "CHAT"), vec![0], "大小写不敏感");
        assert_eq!(filter_indices(&o, "flash"), vec![1], "候选里是大写也命中");
        assert_eq!(filter_indices(&o, "mini"), vec![2], "子串而非前缀");
        assert_eq!(filter_indices(&o, "zzz"), Vec::<usize>::new(), "无命中");
    }

    /// **匹配对象是整条候选串** —— 输 `deepseek` 留下 provider 前缀与模型名的全部命中，再输 `deepseek/` 精确到官方那家。
    #[test]
    fn test_filter_indices_matches_provider_prefix() {
        let o = opts(&["deepseek/deepseek-chat", "opencode-go/deepseek-flash"]);

        assert_eq!(
            filter_indices(&o, "deepseek"),
            vec![0, 1],
            "provider 名与模型名一起筛"
        );
        assert_eq!(
            filter_indices(&o, "deepseek/"),
            vec![0],
            "加了斜杠即精确到官方"
        );
    }

    /// CJK / emoji 候选不 panic 且能命中（`to_lowercase` / `contains` 按 char 边界工作）。
    #[test]
    fn test_filter_indices_cjk_and_symbols() {
        let o = opts(&["/commit  — 生成一条提交信息", "🔧 tools"]);

        assert_eq!(filter_indices(&o, "提交"), vec![0]);
        assert_eq!(filter_indices(&o, "🔧"), vec![1]);
        assert_eq!(filter_indices(&o, "生成"), vec![0]);
    }

    /// 高亮收敛：查询收窄后 `selected` 必须落进新范围（否则 `filtered[selected]` 越界）。
    #[test]
    fn test_clamp_selection_converges() {
        assert_eq!(clamp_selection(5, 3), 2, "收窄到最后一顶");
        assert_eq!(clamp_selection(2, 5), 2, "范围内不动");
        assert_eq!(clamp_selection(0, 0), 0, "无命中不得 panic");
        assert_eq!(clamp_selection(9, 1), 0);
    }

    /// 退出回放：逐行 `\r\x1b[2K` 清行 + 行间 `\r\n` + 末尾一个 `\r\n`，且**不含任何光标定位**（落点靠 `?1049l` 恢复的光标位置）。
    #[test]
    fn exit_payload_replays_without_absolute_positioning() {
        let seq = exit_payload(&["first".to_string(), "second".to_string()]);

        // 前段是状态恢复，后段是回放（逐行 2K 清行、行间 \r\n、末尾一个 \r\n）。
        assert!(
            seq.ends_with("\r\x1b[2Kfirst\x1b[0m\r\n\r\x1b[2Ksecond\x1b[0m\r\n"),
            "回放段格式不对：{seq:?}"
        );
        // **不变量**：整段里不得出现任何以 `H` 结尾的 CSI（光标绝对定位）。
        assert!(
            !seq.contains("\x1b[1;1H"),
            "回放不得绝对定位到视口顶部：{seq:?}"
        );
        assert!(
            !seq.contains("H"),
            "退出载荷里不应有任何光标定位 CSI（以 H 结尾）：{seq:?}"
        );
    }

    /// 空行列表也要吐一个 `\r\n`（不能把光标留在原行上）。
    #[test]
    fn exit_payload_with_no_lines_still_breaks_the_line() {
        assert!(exit_payload(&[]).ends_with("\r\n"));
    }

    /// 状态恢复命令确实在载荷前段（`?1049l` 退出 alt-screen 是回放贴合光标的前提）。
    #[test]
    fn exit_payload_starts_with_terminal_restore() {
        let seq = exit_payload(&["x".to_string()]);
        assert!(
            seq.contains("\x1b[?1049l"),
            "必须先退出 alt-screen 再回放：{seq:?}"
        );
        assert!(
            seq.find("\x1b[?1049l").unwrap() < seq.find("\r\x1b[2K").unwrap(),
            "退出 alt-screen 必须排在回放之前：{seq:?}"
        );
    }

    /// N9 ①：恢复序列必须含退 alt-screen / 开换行 / 关括号粘贴 / 弹键盘增强，缺任一条时 panic 后终端会停在异常模式（用户只能 `reset`）。
    #[test]
    fn restore_sequence_contains_terminal_state_restore() {
        let seq = restore_sequence();
        assert!(seq.contains("\x1b[?1049l"), "须退出 alt-screen：{seq:?}");
        assert!(seq.contains("\x1b[?7h"), "须开启换行：{seq:?}");
        assert!(seq.contains("\x1b[?2004l"), "须关闭括号粘贴：{seq:?}");
        // 鼠标捕获 / 键盘增强在 Windows 上不是 ANSI（crossterm 走 winapi 路径）⇒ 只有 unix 用转义序列关。
        #[cfg(unix)]
        {
            assert!(
                seq.contains("\x1b[?1000l") && seq.contains("\x1b[?1006l"),
                "须关闭鼠标捕获（否则泄漏进 shell）：{seq:?}"
            );
            assert!(
                seq.contains("\x1b[<1u"),
                "须弹出键盘增强标志（否则泄漏进 shell）：{seq:?}"
            );
        }
    }

    /// 初始化序列必须包含 `?1000h`（按下 / 滚轮）、`?1002h`（按住拖动）、`?1006h`（SGR 编码），且不得包含 `?1003h`；缺 `?1002h` 时终端不产生 `Drag`，选区会停在按下点。
    #[test]
    fn setup_sequence_enables_drag_and_wheel() {
        let seq = setup_sequence();
        assert!(seq.contains("\x1b[?1000h"), "须开按键/滚轮上报：{seq:?}");
        assert!(
            seq.contains("\x1b[?1006h"),
            "须用 SGR 编码（列号 + 按键号）：{seq:?}"
        );
        assert!(
            seq.contains("\x1b[?1002h"),
            "须开按下拖动上报 —— 否则 `Drag` 不产生，拖选停在按下点：{seq:?}"
        );
        assert!(
            !seq.contains("\x1b[?1003h"),
            "不开任意移动上报 —— 指针一动就产生 `Moved` 风暴：{seq:?}"
        );
        assert!(seq.contains("\x1b[?1049h"), "须进 alt-screen：{seq:?}");
        assert!(seq.contains("\x1b[?2004h"), "须开括号粘贴：{seq:?}");
    }

    /// 拖拽合批：一串 `Drag(Left)` 只留**最后一个**，首个异类事件被推迟而不丢弃（否则松手事件丢失，选区卡在 `Dragging`）。
    #[test]
    fn coalesce_drag_keeps_last_and_defers_other() {
        let drag = |col: u16, row: u16| MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 99,
            row: 99,
            modifiers: KeyModifiers::NONE,
        };

        // 两个 Drag 后面跟着松手：只留第 2 个位置（(4,5)），松手被推迟。
        let mut queue = std::collections::VecDeque::from(vec![
            Event::Mouse(drag(2, 3)),
            Event::Mouse(drag(4, 5)),
            Event::Mouse(up),
        ]);
        let (latest, deferred) = coalesce_drag(drag(1, 1), || queue.pop_front());
        assert_eq!(
            (latest.column, latest.row),
            (4, 5),
            "须留批次里最后一个 Drag"
        );
        assert!(
            matches!(deferred, Some(Event::Mouse(m)) if m.kind == MouseEventKind::Up(MouseButton::Left)),
            "松手必须被推迟而不是丢弃：{deferred:?}"
        );

        // 队列立即空：只剩首事件本身。
        let (latest, deferred) = coalesce_drag(drag(7, 8), || None);
        assert_eq!((latest.column, latest.row), (7, 8));
        assert!(deferred.is_none(), "无后续事件时不产生推迟项");

        // 首个异类是滚轮：不被吞进拖拽批。
        let mut queue = std::collections::VecDeque::from(vec![Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })]);
        let (latest, deferred) = coalesce_drag(drag(1, 1), || queue.pop_front());
        assert_eq!((latest.column, latest.row), (1, 1), "滚轮不算拖拽批成员");
        assert!(
            matches!(deferred, Some(Event::Mouse(m)) if m.kind == MouseEventKind::ScrollUp),
            "滚轮须被推迟：{deferred:?}"
        );
    }

    /// `EnableMouseReporting` 命令自身只写三个序列（与 [`setup_sequence`] 同源）。
    #[test]
    fn wheel_reporting_command_is_minimal() {
        // 三条缺一不可：`?1000h` 给按下/滚轮，`?1002h` 给拖动（拖选的命根子），`?1006h` 给 SGR 列号与按键号。
        assert_eq!(MOUSE_MODE_ON, "\x1b[?1000h\x1b[?1002h\x1b[?1006h");
    }
    // ---- C11：主题浮层的预览 / 还原 / 确认三态 ----

    /// 纯函数的四个转移，对 `(state, key)` 穷举：5 个起始主题 × 5 个 `selected`。
    #[test]
    fn test_theme_modal_step_transitions() {
        for opened in ThemeKind::ALL {
            for selected in ThemeKind::ALL {
                let state = ThemeModalState {
                    opened_with: opened,
                    selected,
                };
                assert_eq!(
                    theme_modal_step(state, ThemeKey::Down),
                    ThemeModalStep::Preview(selected.next()),
                    "Down ⇒ next"
                );
                assert_eq!(
                    theme_modal_step(state, ThemeKey::Up),
                    ThemeModalStep::Preview(selected.prev()),
                    "Up ⇒ prev"
                );
                assert_eq!(
                    theme_modal_step(state, ThemeKey::Enter),
                    ThemeModalStep::Confirm(selected),
                    "Enter ⇒ 当前选中项"
                );
                assert_eq!(
                    theme_modal_step(state, ThemeKey::Other),
                    ThemeModalStep::Ignore,
                    "Other ⇒ Ignore"
                );
            }
        }
    }

    /// `Esc` 还原的是 **`opened_with`**，不是 `selected`，也不是「后退一步」。
    #[test]
    fn test_theme_modal_escape_restores_opened_with() {
        let opened = ThemeKind::AyuMirage;
        // 逐个试「已移开很多格」的选择：每一个都必须还原到 opened。
        for selected in ThemeKind::ALL {
            let state = ThemeModalState {
                opened_with: opened,
                selected,
            };
            assert_eq!(
                theme_modal_step(state, ThemeKey::Esc),
                ThemeModalStep::Restore(opened),
                "selected={} 时仍须还原到 opened",
                selected.name()
            );
        }
    }

    /// 环形闭合的两个具体端点（与 `theme.rs` 的互逆用例互补）。
    #[test]
    fn test_theme_modal_wraps_around() {
        assert_eq!(
            ThemeKind::SolarizedDark.next(),
            ThemeKind::AyuMirage,
            "最后一个的下一个是第一个"
        );
        assert_eq!(
            ThemeKind::AyuMirage.prev(),
            ThemeKind::SolarizedDark,
            "第一个的上一个是最后一个"
        );
    }

    /// 宿主层：「按键序列 → set_theme 调用序列」—— `Preview` 必须**每次都调** applier，`Esc` 后最终值是 `opened_with`。
    #[test]
    fn test_theme_modal_applies_every_preview_then_restores() {
        let opened = ThemeKind::Nord;
        let mut state = ThemeModalState {
            opened_with: opened,
            selected: opened,
        };
        let mut applied: Vec<ThemeKind> = Vec::new();

        // ↓↓↑：每格都预览一次（含回退到同值）。
        for key in [ThemeKey::Down, ThemeKey::Down, ThemeKey::Up] {
            assert!(
                apply_theme_step(&mut state, key, &mut |k| applied.push(k)).is_none(),
                "移动键不关浮层"
            );
        }
        assert_eq!(
            applied,
            vec![opened.next(), opened.next().next(), opened.next()],
            "每次 Preview 都要调 applier"
        );
        assert_eq!(state.selected, opened.next(), "selected 由调用方推进");

        // Esc：还原到 opened，且**不发请求**。
        let close = apply_theme_step(&mut state, ThemeKey::Esc, &mut |k| applied.push(k))
            .expect("Esc 必须关浮层");
        assert_eq!(close, ThemeModalClose::Cancelled);
        assert_eq!(
            applied.last().copied(),
            Some(opened),
            "Esc 后最终 applier 收到的是 opened_with"
        );
        assert!(
            close.request().is_none(),
            "Esc 不得发 Request::SetTheme（不落盘）"
        );
        assert!(close.confirmed().is_none(), "Esc 不写本地回显");
    }

    /// `Enter` ⇒ `Confirmed(selected)`，且它**是**唯一会产生 `Request::SetTheme` 的出口（名字用 kebab-case，协议只收这一种）。
    #[test]
    fn test_theme_modal_confirm_requests_set_theme() {
        let mut state = ThemeModalState {
            opened_with: ThemeKind::AyuMirage,
            selected: ThemeKind::AyuMirage,
        };
        let mut applied: Vec<ThemeKind> = Vec::new();

        // ↓ 到 Gruvbox，再 Enter —— 确认的是**预览到的那一个**。
        assert!(apply_theme_step(&mut state, ThemeKey::Down, &mut |k| applied.push(k)).is_none());
        let close = apply_theme_step(&mut state, ThemeKey::Enter, &mut |k| applied.push(k))
            .expect("Enter 必须关浮层");
        assert_eq!(close, ThemeModalClose::Confirmed(ThemeKind::GruvboxDark));
        assert_eq!(close.confirmed(), Some(ThemeKind::GruvboxDark));
        assert_eq!(
            close.request(),
            Some(Request::SetTheme {
                theme: "gruvbox-dark".into()
            }),
            "确认才落盘，且载荷是 kebab-case 名"
        );
        assert_eq!(
            applied,
            vec![ThemeKind::GruvboxDark],
            "Enter 本身不再调 applier（预览已设过）"
        );
    }

    /// 本浮层**不认的键**既不改状态也不关浮层（无查询框，不做过滤）。
    #[test]
    fn test_theme_modal_ignores_other_keys() {
        let mut state = ThemeModalState {
            opened_with: ThemeKind::Nord,
            selected: ThemeKind::EverforestDark,
        };
        let mut applied: Vec<ThemeKind> = Vec::new();
        assert!(apply_theme_step(&mut state, ThemeKey::Other, &mut |k| applied.push(k)).is_none());
        assert!(applied.is_empty(), "Ignore 不得碰 app");
        assert_eq!(state.selected, ThemeKind::EverforestDark, "state 原封不动");
    }

    /// 选题浮层高亮的下标与 `ThemeKind::ALL` 顺序一致（`selected` 是 `options` 下标，而 `options` 直接从 `ALL` 派生）。
    #[test]
    fn test_theme_index_mirrors_all_order() {
        for (i, kind) in ThemeKind::ALL.iter().enumerate() {
            assert_eq!(theme_index(*kind), i, "{}", kind.name());
        }
    }

    /// `apply_prompt_outcome(Err(Cancelled))` ⇒ **无副作用**：transcript / 输入框 / `pending_sessions` 全不变。
    #[test]
    fn test_apply_prompt_outcome_cancel_is_side_effect_free() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<Request>(4);
        let mut app = App::new(CodingView::for_test());
        app.transcript.push(TranscriptLine::User("keep".into()));
        app.input.insert_str("/resume");
        app.pending_sessions = Some(Vec::new());
        let before = app.transcript.clone();

        apply_prompt_outcome(&mut app, &tx, Err(PromptError::Cancelled));

        assert_eq!(app.transcript, before, "取消不改 transcript");
        assert_eq!(app.input.text, "/resume", "取消不改输入框");
        assert!(app.pending_sessions.is_some(), "取消不改 pending_sessions");
    }

    /// 浮层里的 Ctrl-C ⇒ `PromptError::Quit` ⇒ **关程序**（不落它，浮层里的 Ctrl-C 就只是静默无效）。
    #[test]
    fn test_apply_prompt_outcome_quit_closes_program() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<Request>(4);
        let mut app = App::new(CodingView::for_test());
        apply_prompt_outcome(&mut app, &tx, Err(PromptError::Quit));
        assert!(app.should_quit, "浮层里的 Ctrl-C 必须关程序");
    }

    /// 浮层选完产出的**命令请求**也要进入在飞态 —— 否则 `/login` 的网络往返期间 Esc 无人可投（这条路径不经 `events::send_request`）。
    #[test]
    fn test_apply_prompt_outcome_marks_command_in_flight() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<Request>(4);
        let mut app = App::new(CodingView::for_test());
        apply_prompt_outcome(&mut app, &tx, Ok(PromptOutcome::Request(Request::Logout)));
        assert!(app.command_in_flight, "浮层发出去的命令同样算在飞");
    }

    /// `NoOp` 结局 ⇒ 不发请求，但把提示写进 transcript 并贴底（不静默）。
    #[test]
    fn test_apply_prompt_outcome_noop_pushes_hint() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<Request>(4);
        let mut app = App::new(CodingView::for_test());
        apply_prompt_outcome(
            &mut app,
            &tx,
            Ok(PromptOutcome::NoOp("已在当前会话".into())),
        );
        assert!(
            matches!(app.transcript.last(), Some(TranscriptLine::System(s)) if s == "已在当前会话"),
            "{:?}",
            app.transcript
        );
        assert!(app.follow);
    }

    /// N9 ②：hook 体**先**跑注入的恢复动作，**再**调用 delegate（后者保留默认的 panic 打印与 unwind 语义）；用不接触真终端的探针断言。
    #[test]
    fn panic_hook_body_restores_then_delegates() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let restored = AtomicBool::new(false);
        let delegated = AtomicBool::new(false);
        // delegate 里回看一眼恢复探针：钉住「delegate 时恢复已经发生」。
        let restored_before_delegate = AtomicBool::new(false);

        let restore = || restored.store(true, Ordering::SeqCst);
        let delegate = |_: &()| {
            restored_before_delegate.store(restored.load(Ordering::SeqCst), Ordering::SeqCst);
            delegated.store(true, Ordering::SeqCst);
        };
        panic_hook_body(restore, &delegate, &());

        assert!(restored.load(Ordering::SeqCst), "恢复动作必须被调用");
        assert!(delegated.load(Ordering::SeqCst), "delegate 必须仍被调用");
        assert!(
            restored_before_delegate.load(Ordering::SeqCst),
            "恢复必须发生在 delegate 之前"
        );
    }

    // ---- 按需重绘：空闲时不得以 20 fps 无条件画帧 ----

    /// 新建后第一帧必定到期（否则启动后屏幕一片空白，直到用户按键）。
    #[test]
    fn test_frame_schedule_first_frame_is_due() {
        let mut sched = FrameSchedule::new(1000);
        assert!(sched.frame_due(1000), "启动后第一帧必须画");
    }

    /// **空闲不重绘的核心断言**：同一秒内没有 `mark` ⇒ 后续调用都不画帧。
    #[test]
    fn test_frame_schedule_idle_same_second_is_not_due() {
        let mut sched = FrameSchedule::new(1000);
        assert!(sched.frame_due(1000), "首帧");
        for _ in 0..20 {
            assert!(!sched.frame_due(1000), "同一秒内无状态变化时不得重绘");
        }
    }

    /// `mark` 后下一轮必须重画（输入 / 流式输出 / 滚动…都靠它）。
    #[test]
    fn test_frame_schedule_mark_forces_draw() {
        let mut sched = FrameSchedule::new(1000);
        assert!(sched.frame_due(1000), "首帧");
        assert!(!sched.frame_due(1000), "空闲");
        sched.mark();
        assert!(sched.frame_due(1000), "mark 后必须重画");
        assert!(!sched.frame_due(1000), "画完即清，回到空闲");
    }

    /// 秒数变化本身到期 —— 状态行的 `HH:MM` 与会话秒数靠它刷新。
    #[test]
    fn test_frame_schedule_second_change_is_due() {
        let mut sched = FrameSchedule::new(1000);
        assert!(sched.frame_due(1000), "首帧");
        assert!(!sched.frame_due(1000), "同一秒");
        assert!(sched.frame_due(1001), "秒数变化必须刷新");
        assert!(!sched.frame_due(1001), "新的一秒内回到空闲");
    }

    // ---- 终端挂断判定 ----

    /// `POLLHUP` / `POLLERR` / `POLLNVAL` 任一置位 ⇒ 终端已消失（三者缺一不可）。
    #[cfg(unix)]
    #[test]
    fn test_tty_hung_up_detects_hangup_flags() {
        assert!(tty_hung_up(libc::POLLHUP));
        assert!(tty_hung_up(libc::POLLERR));
        assert!(tty_hung_up(libc::POLLNVAL));
        assert!(
            tty_hung_up(libc::POLLHUP | libc::POLLIN),
            "挂断可与可读同时置位"
        );
    }

    /// 正常可读 / 无事件 ⇒ 不挂断（不得误杀仍在工作的终端）。
    #[cfg(unix)]
    #[test]
    fn test_tty_hung_up_ignores_normal_events() {
        assert!(!tty_hung_up(0), "无事件不是挂断");
        assert!(!tty_hung_up(libc::POLLIN), "可读不是挂断");
    }
}
