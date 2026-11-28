//! crossterm 事件 → [`App`] 状态迁移 + 对 app 线程的请求（`Request` / `Boundary`）。
//!
//! 键位集：**Enter 提交或填入补全（`Shift`/`Alt` + Enter 换行，`Ctrl-J` 亦可，见下）/
//! Ctrl-C 两段式（取消 → 退出）· Ctrl-D 退出 / **Ctrl-Z 退回后台** / Esc 取消或清空输入 /
//! `↑` 取会话内历史（`↓` 往新还原草稿）/ `PageUp`·`PageDown` 与 `Ctrl+↑`·`Ctrl+↓` 滚聊天 /
//! 左右与 Home·Delete 归输入光标（`Ctrl`·`⌥` + 左右 = 按词移动）/ `Home`·`End`·Ctrl-E
//! 输入行首·行尾 / **Ctrl-A 全选、Ctrl-V 粘贴** / Tab 开补全浮层**。
//!
//! # 为什么把行首让给全选（`Ctrl-A` 的改义）
//!
//! `Ctrl-A` 在 readline 里是 `beginning-of-line`，但**本仓的行首另有两个入口**：
//! `Home`（输入当前行行首）与 `Ctrl-A` 曾经同义。而「全选输入框」此前只有一个
//! `Ctrl+Shift+A` —— 多数终端把 `Ctrl+Shift+字母` 压成同一个控制字符，那个键**按不出来**
//! （ADR-0057 记的正是这个代价）。于是把全选放到裸 `Ctrl+A`：压不压得成都按得出，
//! 且行首仍有 `Home`，没有净损失。`Ctrl+E` 保留（与 `End` 同义），行尾因此仍是两个键。
//!
//! # `Ctrl+V`：为什么它在这里，而终端自己的粘贴键不是
//!
//! 终端的粘贴键（`Ctrl+Shift+V` / `⌘V`）由**终端**完成：它把剪贴板内容包进 bracketed
//! paste 交给应用（`Event::Paste`），应用只管插入。而裸 `Ctrl+V` 在 raw 模式下是控制字符
//! `0x16`，终端不解释它 —— 字节到得了应用，于是这里能给它一个应用内语义：**读系统剪贴板
//! 并插入**。读要起子进程，本模块不做 IO，故只置位 [`App::pending_paste`]，由 `run.rs`
//! 在本轮末尾读出来插进缓冲。读不到的场合（无本机剪贴板工具、SSH / 容器）什么都不发生
//! —— 那时用终端自己的粘贴键。
//!
//! # `Ctrl+Z`：为什么需要应用自己发信号
//!
//! raw mode 关掉了终端的 `ISIG`，`0x1a` 不再被译成 `SIGTSTP` —— 字节直接到应用，不接就
//! 是「按了没反应」。而一旦接了，就不能只把字节当成「退出」或「取消」：用户按 `Ctrl-Z`
//! 的预期是**回到 shell**。故这里只置位 [`App::pending_suspend`]，由 `run.rs` 恢复终端
//! 后向**整个进程组**发 `SIGTSTP`（`kill(0, …)`），回到前台时重进 alt-screen。
//!
//! # 换行键：为什么除了 `Shift`/`Alt` + Enter 还要 `Ctrl-J`
//!
//! 输入区多行编辑要一个「换行但不提交」的键。三个候选的**可移植性**不同：
//!
//! | 键 | 终端发出的字节 | 依赖 |
//! |---|---|---|
//! | `Enter` | `\r` | —（提交） |
//! | `Shift` + `Enter` | 支持键盘增强协议时是 `CSI 13;2u`；**不支持时与 `Enter` 同为 `\r`** | 终端 |
//! | `Alt` + `Enter` | `\x1b\r`（Alt = ESC 前缀） | 几乎所有终端 |
//! | `Ctrl-J` | `\x0a`（终止控制符；raw 下 crossterm 解成 `Char('j')+CONTROL`） | 无 |
//!
//! `Shift` + `Enter` **不是**可依赖的键：它要求终端实现 Kitty 键盘增强协议；Termux 等
//! 终端**根本不实现**（`KeyHandler` 把 `Shift+Enter` 与 `Enter` 都映射成 `\r`），应用拿到的
//! 字节一模一样，无从区分。故 `Alt` + `Enter` 是终端无关的换行键，`Ctrl-J` 是普适兜底
//! （终止控制符，任何终端都能发）。三者都插入换行、都不提交。
//!
//! # 命令分发（T10）
//!
//! Enter 时把输入交给 [`crate::commands::parse_with_skills`]（内置命令 + skill 名），
//! 按 [`crate::commands::Action`] 分派：
//! 本地动作当场执行（写 transcript），`Request` 投给 app 线程。**唯一需要模态浮层的
//! 是 [`Action::Prompt`]** —— 它要画屏，而画屏得握 `Terminal`，故这里只把意图记进
//! [`App::pending_prompt`]，由 `run.rs` 的事件循环取走并跑模态循环（设计 §3
//!「TUI 自己的浮层选择器」）。本地动作默认**不发请求**；两个例外，形态相同
//! （UI 先本地生效，再把运行期真值经请求**单向**同步给 app 作持久化镜像 —— 设计
//! §5.1 / §5.6）：`/thinking` → [`Request::SetThinking`]、`/theme <name>` →
//! [`Request::SetTheme`]。
//!
//! # 方向键的取舍：上下归历史、左右归输入、翻页归聊天
//!
//! 方向键只有 4 个，却要服务三个焦点（输入历史 + 输入光标 + 聊天滚动）。本模块的划分：
//!
//! | 键 | 归属 |
//! |---|---|
//! | `Up`（历史非空） | **取回会话内历史**（[`crate::history`]），一路往旧走 |
//! | `Up`（历史为空） | 回落成逐行滚动（新会话里不能没有滚动入口） |
//! | `Down`（浏览态内） | **往新翻，越过最新一条即还原草稿并退出浏览态** |
//! | `Down`（其余情形） | 逐行滚动（向下回到最新是高频操作，不依赖历史） |
//! | `PageUp` / `PageDown` | **聊天滚动（翻页）**：步长 = 视窗高度 − 1 |
//! | `Left` / `Right` / `Delete` / `Home` | **输入光标**（`InputBuffer`） |
//! | `Ctrl`·`⌥` + `Left` / `Right`（或 `⌥b` / `⌥f`） | **输入按词移动** |
//! | `Ctrl-A` | **全选输入框**（行首改走 `Home`） |
//! | `Ctrl-E` | **输入行尾**（与 `End` 同义） |
//! | `Ctrl-V` | **粘贴系统剪贴板**进输入框 |
//! | `End` / `Ctrl-End` / `Ctrl-Down` | **跳到最新消息**（`scroll_offset = 0`、`follow = true`） |
//! | `Ctrl-Home` / `Ctrl-Up` | **跳到最早消息** |
//! | 滚轮 / 触控板上下滑 | **逐视觉行滚动聊天**（与 `↑` 的「历史为空」回落同一语义） |
//!
//! 即：`↑↓` 归 readline 意义上的**输入历史**，聊天滚动主用 **`PageUp` / `PageDown`**
//! （逐页）与 **`Ctrl+↑` / `Ctrl+↓`**（跳到最早 / 最新）。`↑` 的取历史**不设前置条件**
//! —— 输入框里正写着字也照取，`InputHistory` 会把现有内容存成草稿，`↓` 越过最新一条
//! 就原样还回来。这样「刚发完一条、想拿回上一条改改再发」与「写到一半去翻旧提交」
//! 是同一个动作。唯一例外：**历史为空**时 `↑` 回落成逐行滚动，否则新会话里 `↑` 什么都
//! 不做。`↓` 更保守：**只在浏览态内**归历史，其余一律滚动 —— 向下回到最新内容不宜
//! 依赖历史是否为空。
//!
//! 多行输入框里**上下不再移动输入光标** —— 这是 `↑↓` 归历史的必然代价，且 `InputBuffer`
//! 本就只维护单个 char 索引（无「上下移动」的列位置概念）。要回到当前行的行首 / 行尾、
//! 跨行跳转或按词移动，用 `Home`（行首）、`Ctrl-A` / `Ctrl-E`（行首 / 行尾）、
//! `Left` / `Right`、`Ctrl`/`⌥` + 左右（按词）。
//!
//! `Home`/`End` 这一对**不做对称绑定** ——
//! `End` 早在 T5 就钉住了「跳回聊天底部」的语义（有测试），`Home` 之前空着，
//! 于是给输入行首。理由：聊天滚动已有 4 个键（且退回底部是高频操作），而输入
//! 行首此前**无键可用**（`Home` 是唯一自然的候选）。输入的「行尾」因此**不占 `End`**：
//! 走 `Ctrl-E`，行首走 `Ctrl-A` —— 成对且是 readline 约定。
//!
//! # 「跳到最新 / 最早」为什么用 `Ctrl+↑/↓` 与 `Ctrl+Home/End`
//!
//! - **不绑 `⌘` 组合**：macOS 的终端自己消费 `⌘`，字节**到不了应用**
//!   （`Terminal.app` / `iTerm2` 的出厂键映射把 `⌘+←/→` 映射成 `Ctrl-A/E`，
//!   正是这个道理）。`⌘+↓` 在应用里收不到。
//! - **不绑 `⌥+↓`**：Terminal.app 把 `⌥+↓` 发成 `ESC[B` —— 与普通 `↓` **同形**，
//!   终端之间还不一致（有的发 `ESC[1;3B`），无法可靠区分。
//! - **`Ctrl+↑/↓` 与 `Ctrl+Home/End` 终端无关**（`CSI 1;5A` / `CSI 1;5B` 一类），
//!   Mac / Linux 通用 ⇒ 取这一组。
//!
//! **`⌘` 组合到不了应用**：终端自己消费 `⌘`，从不把它交给程序，所以 ⌘←/⌘→ 只能靠
//! 终端把它们映射成别的字节。Terminal.app 与 iTerm2 的出厂映射恰好是 `Ctrl-A` /
//! `Ctrl-E` —— 绑这两个即等价于「⌘ + 左右」可用。按词移动另给 `Ctrl`/`⌥` + 左右
//! 与 `⌥b`/`⌥f`（后者是 Terminal.app 映射 ⌥← 的形态）。
//!
//! **补全浮层打开时上下归浮层**（设计 §2.4）—— 焦点在浮层上，历史的上下让位；
//! 浮层因其他键关闭时那一下会**交还给正常处理**，历史的上下随即生效。
//!
//! # 鼠标：拖选 + 松手即复制 + 滚轮
//!
//! 三条都归应用（ADR-0066）：
//!
//! - **滚轮 = 滚聊天**，每事件 [`WHEEL_ROWS`] 视觉行。终端把滚轮译成 `↑` / `↓` 时它
//!   会落到输入历史上（翻出的是上一条提交的文本，不是对话）—— 故必须由应用自己
//!   解释（ADR-0050）。
//! - **拖选 = 应用内选区**：`Down(Left)` / `Drag(Left)` / `Up(Left)` 三态，**松手即复制**
//!   （高亮保留）。故 `run.rs` 开 `?1000h` + `?1002h` + `?1006h`（按键 / 拖拽上报 +
//!   SGR 编码），**不开** `?1003h`（任意移动上报：对拖选无用，却让指针一动就持续
//!   产生 `Moved` 事件）。
//! - **复制不挂在右键上**：右键**不一定到得了应用** —— VS Code 的终端在 DOM 层截掉
//!   `contextmenu` 弹自己的菜单，应用发什么都改变不了它。挂右键就等于在那类终端里
//!   永远复制不了。右键保留为**补救**入口：高亮还在时再按一次可重写剪贴板。
//! - **代价**：鼠标追踪期间终端自己的拖选与右键菜单不生效。不要靠 `⇧` 退回终端 ——
//!   多数终端会在按住 `⇧` 时抢走手势（xterm.js 的 `shouldForceSelection`），于是
//!   选区归终端、应用看不到它（实测现象：「高亮两套、右键无反应」）。
//! - **水平滚动 / `Moved` 忽略**：对话是单列竖排，无水平语义；不绑悬停。
//! - **模态浮层不吃滚轮**：浮层自己读事件（`run.rs` 的 `Prompter` 实现），它 `_ => {}`
//!   掉鼠标 —— 浮层内容不滚动（见 `docs/TODO.md` §D）。

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::time::Instant;
use tokio::sync::mpsc::Sender;
use ys_core::Message;
use ys_protocol::{Boundary, Request};

use crate::app::{App, message_text};
use crate::commands::{self, Action};
use crate::completion;
use crate::transcript::TranscriptLine;

/// 处理一个 crossterm 事件。
pub fn handle_event(
    event: Event,
    app: &mut App,
    requests: &Sender<Request>,
    boundaries: &Sender<Boundary>,
    width: u16,
    height: u16,
) {
    match event {
        Event::Key(key) => handle_key(key, app, requests, boundaries, width, height),
        // bracketed paste：多行粘贴**不得**被当多次提交
        Event::Paste(text) => app.input.insert_str(&text),
        // 滚轮：**滚聊天**，与 `↑↓` 的历史语义无关（见模块文档）。
        Event::Mouse(m) => handle_mouse(m, app, width, height),
        // resize 后 wrap 行数全变 ⇒ 全局视觉行号空间作废，选区里的行号已无意义。
        // 不必重算位置：重算后的选区对用户而言已是「另一段文字」。
        Event::Resize(_, _) => {
            // resize 后 wrap 行数全变 ⇒ 全局视觉行号空间作废，选区里的行号已无意义。
            // 输入框的 char 索引选区**本身仍有效**（不依赖宽度），但滚动偏移冻结值
            // 是旧宽度算的 ⇒ 拖选中的状态一并作废，否则命中映射会错位。
            app.selection.clear();
            app.input_drag = None;
        }
        _ => {}
    }
}

/// 鼠标事件 —— 拖选 / 松手复制 / 滚轮。
///
/// 三态：
///
/// - `Down(Left)` / `Drag(Left)` / `Up(Left)` —— 应用内选区（锚点 → 拖动 → **复制**）；
/// - **右键的任一位** —— 高亮还在时再拷一次（[`refine_gesture`]）；
/// - 滚轮 —— 滚聊天，每事件 [`WHEEL_ROWS`] 视觉行；属**用户主动**滚动，故与批路径
///   共用 [`scroll_wheel_batch`] —— 位移折算只有一份。
///
/// 水平滚动与悬停不绑（对话是单列竖排；不做 hover）。
///
/// **拖选依赖终端上报 `Drag`** —— 即 `?1002h`，见 `run::MOUSE_MODE_ON`。不开它时
/// 本函数只会收到 `Down` / `Up`，选区会停在按下点（看起来就是「拖选失效」）。
///
/// **修饰键不参与**：`⇧` / `⌥` 按住时拖选与右键照常工作。`⇧` 交给终端做原生选区是
/// 更坏的取舍：终端自己做完选择后，本应用看不到那个手势，右键既不知道有选区、
/// 也收不到自己的按下 —— 表现就是「高亮两套、右键拷不了」。
pub fn handle_mouse(m: MouseEvent, app: &mut App, width: u16, height: u16) {
    if refine_gesture(m.kind, app) {
        return;
    }
    match m.kind {
        MouseEventKind::ScrollUp => scroll_wheel_batch(app, width, height, WheelDelta::one(true)),
        MouseEventKind::ScrollDown => {
            scroll_wheel_batch(app, width, height, WheelDelta::one(false))
        }
        MouseEventKind::Down(MouseButton::Left) => begin_selection(app, m, width, height),
        MouseEventKind::Drag(MouseButton::Left) => extend_selection(app, m, width, height),
        MouseEventKind::Up(MouseButton::Left) => finish_selection(app, m, width, height),
        // 水平滚动没有语义（对话是单列竖排）；悬停不绑（不做 hover）。
        // 右键已在上面的 `finish_gesture` 里处理 —— 它只认右键的两位（见下）。
        _ => {}
    }
}

/// 高亮还在 ⇒ 右键的**任一位**（按下 / 松开 / 拖动）再拷一次，返 `true` 表示
/// **本事件已消费**。
///
/// 复制本身已在松手时完成（[`finish_selection`]）—— 本函数是**补救**入口：剪贴板被
/// 别的程序抢占、或用户想再确认一次时用。因此它**不需要**「未复制过」这类资格：
/// 有高亮就允许重写。
///
/// 三个位全认是因为终端上报形态不统一：只发 `Down(Right)`、只发 `Up(Right)`、两者都
/// 不发（把右键留给原生菜单）、或都不少。**`Drag(Right)` 也算** —— SGR 编码里
/// 「松开」没有专属按键位，它就是「右键 + 移动位」（`btn=34`）：按住右键移动两格
/// 再松手，应用收到的就是一个 `Drag(Right)`。
///
/// **左键不是复制键** —— 它的语义是「清掉旧选区 + 开始新选区」，由 `begin_selection`
/// 自己处理。**滚轮不算**：它的语义是「滚动」，由 [`scroll_wheel_batch`] 清选区。
///
/// 复制**不清选区**：高亮留着，用户才看得见刚拷走的是哪一段；清除交给左键点击、
/// 用户主动滚动、resize。
fn refine_gesture(kind: MouseEventKind, app: &mut App) -> bool {
    let is_right = matches!(
        kind,
        MouseEventKind::Down(MouseButton::Right)
            | MouseEventKind::Up(MouseButton::Right)
            | MouseEventKind::Drag(MouseButton::Right)
    );
    if !is_right || !(app.selection.is_active() || app.input.selection().is_some()) {
        return false;
    }
    // 两个区各自有自己的选区，按「哪个有高亮就重拷哪个」补救：
    // 输入框优先 —— 它是更小的范围，用户刚在那拖完的可能性更大。
    if app.input.selection().is_some() {
        copy_input_selection(app);
    } else {
        copy_marked_selection(app);
    }
    true
}

/// 一个滚轮事件滚动的**视觉行数**。
///
/// 触控板一次滑动爆发 8–30 个事件（ADR-0050 决策 2），故单事件位移决定整次滑动的
/// 幅度：取 1 行 ⇒ 整次滑动不到一屏（用户观感「滑不动」）；取一页 ⇒ 一次轻滑就飞过
/// 整屏。3 行是两头之间的取值 —— 40 行终端上约 1/10 屏 / 事件。
///
/// 与 `PageUp` / `PageDown`（视窗高度 − 1）互不影响；`↑` / `↓` 的逐行滚动也不经过
/// 这个常量（它们是键盘的逐行语义）。
pub const WHEEL_ROWS: isize = 3;

/// 一批滚轮事件折叠成的**净滚动量**（视觉行）。
///
/// 触控板一次滑动会爆发 8–30 个 `ScrollUp` / `ScrollDown`（ADR-0050 决策 2：
/// 「触控板一次滑动会被终端合批成多个事件；按行累加才跟手」）。故批内**不能**
/// 只取最后一个（那样一次滑动只滚一行），而是**同向累加**。
///
/// `ScrollUp` 为正、`ScrollDown` 为负；两者抵消后即为净位移。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WheelDelta {
    /// 净向上滚动的行数（正）。
    pub up: usize,
    /// 净向下滚动的行数（正）。
    pub down: usize,
}

impl WheelDelta {
    /// 单方向**一格**（一次 `ScrollUp` / `ScrollDown` 折算来的滚动量）。
    ///
    /// 单事件路径（[`handle_mouse`]）与批路径因此共用同一份折算逻辑，
    /// 不会出现「批路径滚 3 行、单事件滚 1 行」这种只在一处生效的偏差。
    pub fn one(up: bool) -> Self {
        let mut delta = Self::default();
        delta.push(up);
        delta
    }

    /// 记一次滚轮事件的方向。
    pub fn push(&mut self, up: bool) {
        if up {
            self.up = self.up.saturating_add(1);
        } else {
            self.down = self.down.saturating_add(1);
        }
    }

    /// 净滚动量（**事件数**）：正 = 向上（远离底部），负 = 向下（回到贴底）。
    ///
    /// 同向抵消后取净值 —— 一次滑动里方向来回抖（触控板常见）时，
    /// 净位移才是用户真正想要的位移。
    pub fn net(self) -> isize {
        self.up as isize - self.down as isize
    }

    /// 折算成**视觉行**的净位移 —— 正 = 向上（远离底部）。
    ///
    /// 这里是 [`WHEEL_ROWS`] 的**唯一**乘算点：`net()` 只数事件，换算集中在 `rows()`，
    /// 单事件路径与批路径都读它。
    pub fn rows(self) -> isize {
        self.net().saturating_mul(WHEEL_ROWS)
    }
}

/// 把一批滚轮事件折叠成一个**净滚动量**。
///
/// 批内的滚轮事件**只累加方向**（不带坐标）—— 滚轮与坐标无关。
///
/// **修饰键不参与**：`⇧` / `⌥` 按住时滚轮照常滚。
///
/// 变异：把「同向累加」改成「只取最后一个」⇒ 一次滑动只滚一行的用例红。
pub fn fold_wheel(events: &[MouseEvent]) -> WheelDelta {
    let mut delta = WheelDelta::default();
    for m in events {
        match m.kind {
            MouseEventKind::ScrollUp => delta.push(true),
            MouseEventKind::ScrollDown => delta.push(false),
            _ => {}
        }
    }
    delta
}

/// 一批滚轮事件的滚动入口：按**净量 × [`WHEEL_ROWS`]** 滚一次。
///
/// **为什么批内只滚一次**：`scroll` 内部要 `compute_max_scroll` ⇒ 走
/// `layout.sync`（O(条目数)）。批内逐事件调 `scroll` 就是 8–30 次全量同步。
/// 净量一次性施加 ⇒ **一次同步**，且位移与逐事件累加**完全等价**（夹取是单调的）。
///
/// 净量为 0（方向来回抵消）⇒ **不动视窗**。单事件路径也走本函数
/// （[`WheelDelta::one`]）—— 位移折算只有一份。
pub(crate) fn scroll_wheel_batch(app: &mut App, width: u16, height: u16, delta: WheelDelta) {
    // 用户主动滚动了 ⇒ 选区里的全局行号已对不上屏幕内容。
    // 输入框选区不受滚动影响（它是 char 索引，不是行号）⇒ **不清**，
    // 只丢弃拖选中的冻结偏移（否则下一次拖选的命中映射会沿用旧值）。
    app.selection.clear();
    app.input_drag = None;
    let net = delta.rows();
    if net == 0 {
        return;
    }
    scroll(app, width, height, net);
}

/// 左键按下：**先清旧选区**，再按落点分派到聊天区或输入框。
///
/// 左键是**清除键**：不论旧选区是「已标记待拷」还是「已复制、高亮仍在」，一次左键
/// 按下就把它清掉（用户看到的「点击一下高亮消失」）。两区都清 —— 切区就是换一个
/// 选，不能让旧高亮留在另一边。
///
/// **分派依据是落点，不是「哪边有内容」**：两个区各自的坐标空间不同（聊天区是全局
/// 视觉行，输入区是内区局部行 + 显示列），混用会错位。落点在两个区之外时都不建选区。
fn begin_selection(app: &mut App, m: MouseEvent, width: u16, height: u16) {
    app.selection.clear();
    // 切到聊天区：输入框的拖选态一并作废（否则高亮留在输入框里）。
    app.input_drag = None;
    app.input.begin_move(false);
    app.input.settle();

    if begin_input_drag(app, m, width, height) {
        return;
    }

    let Some(inner) = crate::draw::chat_inner_rect(app, width, height) else {
        return;
    };
    if m.column < inner.x
        || m.column >= inner.x + inner.width
        || m.row < inner.y
        || m.row >= inner.y + inner.height
    {
        return;
    }
    let rel_x = m.column - inner.x;
    let rel_y = (m.row - inner.y) as usize;
    // `top_row` 从 `sync_scroll_state` 取：`compute_max_scroll` **不回**它。
    let top_row = app.sync_scroll_state(width, height, Instant::now()).top_row;
    app.selection.begin(top_row + rel_y, rel_x, Instant::now());
    // **不在这里脱离跟随**：按下只是记下锚点，一次「点一下」（无拖动）不该冻结视窗。
    // 真正冻结视窗的是 [`extend_selection`] 里「指针确实离开了按下点」那一刻。
}

/// 按下点在输入框内区 ⇒ 在那里建拖选锚点并冻结滚动偏移，返回 `true`。
///
/// 坐标换算（屏幕 → 视觉行 / 显示列）全部经 [`crate::draw::input_geom`]，与渲染
/// 同源 —— 这是「高亮与文字不错位」的唯一保证。
///
/// 越出内区时**钳到边界**（而不是像聊天区那样拒绝）：输入框只有几行，用户很容易
/// 拖出去一点，钳制符合「拖到哪选到哪」的直觉。
fn begin_input_drag(app: &mut App, m: MouseEvent, width: u16, height: u16) -> bool {
    let Some((inner, inner_w, offset, inner_h)) = crate::draw::input_geom(app, width, height)
    else {
        return false;
    };
    if m.column < inner.x
        || m.column >= inner.x + inner.width
        || m.row < inner.y
        || m.row >= inner.y + inner.height
    {
        return false;
    }
    app.input_drag = Some(offset);
    let row = (m.row - inner.y) as usize + offset;
    let col = (m.column - inner.x) as usize;
    let _ = inner_h;
    app.input.begin_drag_at(inner_w, row, col);
    true
}

/// 拖动 / 松开时把屏幕坐标钳进内区，并据钳制方向定 `edge`（触发自动滚动）。
///
/// **输入框拖选中优先**：它有自己的坐标空间（内区局部行 + 显示列），不经过
/// 聊天区的全局视觉行号，故在 `is_dragging()` 之前分派。
fn extend_selection(app: &mut App, m: MouseEvent, width: u16, height: u16) {
    if extend_input_drag(app, m, width, height) {
        return;
    }
    if !app.selection.is_dragging() {
        return;
    }
    let Some(inner) = crate::draw::chat_inner_rect(app, width, height) else {
        return;
    };
    let row = m
        .row
        .clamp(inner.y, inner.y + inner.height.saturating_sub(1));
    let col = m
        .column
        .clamp(inner.x, inner.x + inner.width.saturating_sub(1));
    // `1` = 上沿（看更早的行），`-1` = 下沿。与 `scroll` 的 `delta > 0` 同向。
    let edge: i8 = if m.row < inner.y {
        1
    } else if m.row >= inner.y + inner.height {
        -1
    } else {
        0
    };
    let top_row = app.sync_scroll_state(width, height, Instant::now()).top_row;
    app.selection.extend(
        top_row + (row - inner.y) as usize,
        col - inner.x,
        edge,
        Instant::now(),
    );
    // **真的开始拖了才冻结视窗**：拖动期间视窗若继续跟着流式输出下移，已选中的
    // 屏幕坐标就会指向别的内容。
    //
    // 判据是「指针离开了按下点」而不是「收到一个 Drag 事件」—— 触控板 / 高精度
    // 鼠标在单击时也会补发一个坐标相同的 `Drag`，按事件判会把单击重新变成冻结。
    let (anchor, cursor) = app.selection.bounds();
    if anchor != cursor {
        app.follow = false;
    }
}

/// 输入框拖选的伸端点：`app.input_drag` 已置位才生效，返回 `true` 表示本事件已消费。
///
/// 坐标钳到输入框内区：拖出去（常见于选到行尾）按边界算，不丢选区。
/// 行号加冻结的 `offset` —— 与按下时的坐标同一套，否则拖选期间一旦重算偏移
/// （光标移动会触发）选区就会跳。
fn extend_input_drag(app: &mut App, m: MouseEvent, width: u16, height: u16) -> bool {
    let Some(offset) = app.input_drag else {
        return false;
    };
    let Some((inner, inner_w, _, _)) = crate::draw::input_geom(app, width, height) else {
        return false;
    };
    let row = m
        .row
        .clamp(inner.y, inner.y + inner.height.saturating_sub(1));
    let col = m
        .column
        .clamp(inner.x, inner.x + inner.width.saturating_sub(1));
    let row = (row - inner.y) as usize + offset;
    let col = (col - inner.x) as usize;
    app.input.drag_to(inner_w, row, col);
    true
}

/// 松开左键：先把选区转为「已标记」，**随即复制**。
///
/// 复制由松手触发而不是右键（见模块文档）：右键在 VS Code 等终端里被 DOM 拦走，
/// 挂右键就等于那类终端永远复制不了。两端点重合（按下未拖动）⇒ `mark()` 直接清选区，
/// 此时 `is_active()` 为假，[`copy_marked_selection`] 自然什么都不做。
fn finish_selection(app: &mut App, m: MouseEvent, width: u16, height: u16) {
    // 输入框拖选：松手就是复制（与聊天区同一语义）。
    // 复制**不清**选区 —— 高亮留着，用户才看得见刚拷走哪段；清除交给下一次按下。
    if app.input_drag.is_some() {
        extend_input_drag(app, m, width, height);
        app.input_drag = None;
        copy_input_selection(app);
        return;
    }
    if !app.selection.is_dragging() {
        return;
    }
    extend_selection(app, m, width, height);
    app.selection.mark();
    copy_marked_selection(app);
}

/// 把输入框选区写进剪贴板，**保留**选区（高亮不消失）。
///
/// 空选区（按下未拖动）⇒ 什么都不做：`selection()` 自己就返回 `None`，不会白写一次
/// 「已复制 0 字」。
fn copy_input_selection(app: &mut App) {
    let Some(text) = app.input.selection_text().map(str::to_owned) else {
        return;
    };
    let chars = text.chars().count();
    app.note_status(format!("已复制 {chars} 字"));
    app.pending_clipboard = Some(text);
}

/// 把选区写进剪贴板，**保留**选区（高亮不消失，用户看得见刚拷走哪段）。
///
/// 两个调用方：松手（主路径）与右键（补救）。高亮要等到左键点击、用户主动滚动或
/// resize 才清。
///
/// 无选区时什么也不做 —— 不弹菜单、不粘贴。
fn copy_marked_selection(app: &mut App) {
    if !app.selection.is_active() {
        return;
    }
    let (anchor, cursor) = app.selection.bounds();
    let outcome = crate::selection::extract(&app.layout.borrow(), anchor, cursor);
    match outcome {
        crate::selection::ExtractOutcome::Copied(text) => {
            // 文案带字数：高亮不清时，这是用户**唯一**能看到「真的拷了东西」的地方，
            // 且字数能让他判断这一段是不是自己想要的。
            let chars = text.chars().count();
            app.note_status(format!("已复制 {chars} 字"));
            app.pending_clipboard = Some(text);
        }
        crate::selection::ExtractOutcome::TooLarge(bytes) => {
            app.transcript.push(TranscriptLine::System(format!(
                "选区 {} KB，超过复制上限 256 KB；请分段选择或用 /copy",
                bytes.div_ceil(1024)
            )))
        }
        crate::selection::ExtractOutcome::Empty => {}
    }
}

/// 处理一次按键（`KeyEventKind::Release` / `Repeat` 之外的都忽略）。
pub fn handle_key(
    key: KeyEvent,
    app: &mut App,
    requests: &Sender<Request>,
    boundaries: &Sender<Boundary>,
    width: u16,
    height: u16,
) {
    if key.kind != KeyEventKind::Press {
        return;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // 补全浮层优先：↑↓ 归浮层；Tab/Enter 填入；Esc 关闭。
    // **其他键只关闭浮层并把这一下交还给正常处理**（不吞键 —— 用户接着敲的字
    // 必须进输入框，否则「按错一个键就丢一次输入」）。
    if handle_completion_key(app, key.code) {
        return;
    }

    if ctrl {
        match key.code {
            KeyCode::Char('c') => {
                if app.input.selection().is_some() {
                    // 有选区时 Ctrl-C 是**复制**（GUI 输入框口径）：搜一下就把选区当命令撤了
                    // 太容易误伤 —— 而退出/取消两个动作另外都还有键（Ctrl-D / Esc / 再按一次
                    // Ctrl-C 仅限回合中）。
                    app.pending_clipboard = app.input.selection_text().map(str::to_owned);
                    app.input.begin_move(false);
                    app.input.settle();
                    return;
                }
                if app.is_turning {
                    // 两段式：第一次请求取消，第二次退出。
                    //
                    // 只做「取消」是不够的 —— `Boundary::Abort` 是消息，`BasicLoop` 只在
                    // 轮边界（与工具轮询）里读它，**模型调用期间无人读**。于是一次挂住的
                    // 模型请求背后，Ctrl-C 按下去毫无反应：UI 不动、进程不退，用户手里
                    // 就没有杀死本进程的键了（默认流空闲超时 120s × 有界重试，窗口以分钟计）。
                    // 第二段让「按到不动就再按一次」成为可靠的退出路径，且不夺走第一段的取消语义。
                    if app.abort_requested {
                        app.should_quit = true;
                    } else {
                        app.abort_requested = true;
                        request_abort(boundaries);
                        app.transcript
                            .push(crate::transcript::TranscriptLine::System(
                                "已请求取消当前回合；若长时间无响应，再按一次 Ctrl-C 退出".into(),
                            ));
                        app.follow = true;
                    }
                } else {
                    app.should_quit = true;
                }
                return;
            }
            KeyCode::Char('d') => {
                app.should_quit = true;
                return;
            }
            // `Ctrl+Z` = **退回后台**。raw 模式下终端不再解释 `0x1a`，这个键到得了应用；
            // 若不管它，按下去毫无反应（与 shell 里 Ctrl-Z 的肌肉记忆冲突）。
            // 这里只置位：恢复终端与发 `SIGTSTP` 都是 IO，本模块不做（见
            // `App::pending_suspend`）。**回合中也可以挂起** —— 回合由 app 线程推进，
            // 挂起期间照常跑，回前台时接上。
            KeyCode::Char('z') => {
                app.pending_suspend = true;
                return;
            }
            // `Ctrl+A` = **全选输入框**。行首 / 行尾完全交给 `Home` / `End`
            // （多行时是**当前行**的首尾，语义更窄也更好猜），因此这里让出 `Ctrl+A`
            // 不丢任何位置动作 —— `Ctrl+E` 仍然保留为行尾的第二个键。
            //
            // 全选此前只有 `Ctrl+Shift+A`，而多数终端把 `Ctrl+Shift+字母` 压成同一个
            // 控制字符（`Ctrl+A`）⇒ 那个键根本按不出来（ADR-0057 记的正是这个代价）。
            // 挪到裸 `Ctrl+A` 之后，**压不压得成都按得出全选**：能区分修饰键的终端
            // （`DISAMBIGUATE_ESCAPE_CODES` ⇒ `CSI 97;6u`）里两个键都是全选；
            // 区分不了的终端里 `Ctrl+Shift+A` 退化成 `Ctrl+A`，还是全选。
            KeyCode::Char('a') => app.input.select_all(),
            KeyCode::Char('e') => {
                app.input.begin_move(false);
                app.input.cursor_end();
                return;
            }
            // `Ctrl+V` = **粘贴系统剪贴板**。终端自己有粘贴键（`Ctrl+Shift+V` / `⌘V`），
            // 但那是终端把内容塞成 bracketed paste（`Event::Paste`）—— 用户实测
            // `Ctrl+V` 按了没反应，因为它在 raw 模式下就是控制字符 `0x16`，没人接。
            // 这里只置位：读剪贴板要起子进程，而本模块不做 IO（见 `App::pending_paste`）。
            KeyCode::Char('v') => {
                app.pending_paste = true;
                return;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Esc => {
            // Esc = **全局取消**：回合中取消回合，命令在飞时取消命令（`/login` 的网络
            // 往返最长 5s；不取消就只能 Ctrl-C 把整个进程关掉）；两者都不是才后退到
            // 「清空输入」这条 idle 语义。在飞期间**不动输入框**：用户可能在等的时候
            // 已经在敲下一条消息，丢掉它比保留更意外。
            if app.is_turning || app.command_in_flight {
                request_abort(boundaries);
                // **即时反馈**：abort 是消息，只在轮边界（或适配器的 100ms 轮询）被读到
                // ⇒ 投出去之后界面可能长时间纹丝不动，用户无从区分「Esc 没生效」与
                // 「正在取消」。故当场补一条系统行；文案说的是「**已请求**取消」——
                // 回合此刻**尚未**结束，真正的收场消息随后才到。
                app.transcript
                    .push(crate::transcript::TranscriptLine::System(
                        "已请求取消，正在停止…".into(),
                    ));
                // 贴底：这行反馈的意义就是「看得见」，用户往上翻着时它不能停在视窗外
                // （与 Ctrl-C 的取消反馈同口径）。
                app.follow = true;
            } else {
                app.input.clear();
                // 清空输入框 = 放弃这一轮翻找 ⇒ **退出浏览态**。不清的话游标会留在
                // 某个旧条目上：此后 `↓` 会把早已丢掉的草稿还回来，而新敲的内容
                // 也不会被当成草稿（进不了 `prev` 的存草稿分支）。
                app.history.reset_nav();
            }
        }
        // Shift/Alt+Enter 换行（Alt 是 macOS Terminal.app 的兜底，设计 §2.3）
        KeyCode::Enter if shift || alt => app.input.insert_char('\n'),
        KeyCode::Enter => submit(app, requests, boundaries),
        // Ctrl+J 换行。不支持键盘增强协议的终端（Termux 等）里 `Shift+Enter` 与 `Enter`
        // 发**同一个字节** `\r`，无法区分 —— 故补一个通用的「不提交换行」键。raw 模式下
        // crossterm 把终止控制符 0x0A 解成 `Char('j') + CONTROL`（实测，非 `Char('\n')`）。
        KeyCode::Char('j') if ctrl => app.input.insert_char('\n'),
        KeyCode::Backspace => app.input.backspace(),
        KeyCode::Delete => app.input.delete_forward(),
        // `Ctrl` + Home/End/↑/↓：**聊天**的首/末尾（与输入光标的一对 `Ctrl+A/E` 呼应）。
        // 不进入下面的输入层分支：这是对话导航，不应碰输入框的光标与选区。
        KeyCode::Home if ctrl => jump_to_start(app, width, height),
        KeyCode::End if ctrl => app.jump_to_end(),
        KeyCode::Up if ctrl => jump_to_start(app, width, height),
        KeyCode::Down if ctrl => app.jump_to_end(),
        // 方向键在**输入光标与选区**这一层的分工（readline / GUI 输入框同口径）：
        // - 裸键：移动光标、丢弃选区；`↑↓` **先给输入框**（多行时按视觉行上下），
        //   已到首/末行才回落历史与聊天滚动 —— 这跟「多行输入框里 ↑ 直接跳历史」
        //   互斥：有软换行的输入框里 ↑ 是编辑操作，不是导航操作。
        // - `Shift`：扩选（锚点钉在移动前的位置）；`Ctrl` / `Alt`：按词移动。
        // - `Ctrl+Shift+←/→`：按词扩选（终端发的是 `CSI 1;6D` 这类，修饰键两个都有）。
        KeyCode::Left
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::Up
        | KeyCode::Down => {
            let extend = shift;
            app.input.begin_move(extend);
            match key.code {
                KeyCode::Left if ctrl || alt => app.input.cursor_word_left(),
                KeyCode::Right if ctrl || alt => app.input.cursor_word_right(),
                KeyCode::Left => app.input.cursor_left(),
                KeyCode::Right => app.input.cursor_right(),
                KeyCode::Home => app.input.cursor_home(),
                KeyCode::End => app.input.cursor_end(),
                KeyCode::Up if shift => {
                    // Shift+↑：没得扩就**不建空选区**（已到首行，什么都不该发生）。
                    if !app.input.up() {
                        app.input.anchor = None;
                    }
                }
                KeyCode::Down if shift => {
                    if !app.input.down() {
                        app.input.anchor = None;
                    }
                }
                // 裸 `↑`：先给输入框（多行 / 软换行时按视觉行上移），到顶才回落历史。
                KeyCode::Up => {
                    app.input.anchor = None;
                    if !app.input.up() {
                        if let Some(text) = app.history.prev(&app.input.text) {
                            set_input(app, &text);
                        } else {
                            scroll(app, width, height, 1);
                        }
                    }
                }
                // 裸 `↓`：只在**浏览态**里归历史；否则先给输入框，到底才聊天滚动。
                KeyCode::Down => {
                    app.input.anchor = None;
                    let browsing = app.history.is_browsing();
                    if !browsing {
                        if !app.input.down() {
                            scroll(app, width, height, -1);
                        }
                        app.input.settle();
                        return;
                    }
                    if let Some(text) = app.history.next_entry() {
                        set_input(app, &text);
                    }
                }
                _ => {}
            }
            app.input.settle();
        }
        KeyCode::PageUp => {
            app.selection.clear();
            scroll(app, width, height, page_rows(app, width, height))
        }
        KeyCode::PageDown => {
            app.selection.clear();
            scroll(app, width, height, -page_rows(app, width, height))
        }
        // Tab：输入 `/` 开头时按前缀开补全浮层（无命中 / 不以 `/` 开头 = no-op）。
        // 候选含 skill（与 `submit` 的解析同源，见模块文档）。
        KeyCode::Tab => {
            if let Some(state) = completion::open_with_skills(&app.input.text, &app.view.skills) {
                app.completion = Some(state);
            }
        }
        // ⌥b / ⌥f：readline 的词移动别名。macOS Terminal.app 若把 ⌥← 映射成
        // `ESC b`，到这里就是 `Char('b') + ALT` —— 与上面的 `Left + ALT` 同源但不同形。
        KeyCode::Char('b') if alt => app.input.cursor_word_left(),
        KeyCode::Char('f') if alt => app.input.cursor_word_right(),
        // 字符输入（Ctrl-* 已在上面 return）
        KeyCode::Char(c) if !ctrl => app.input.insert_char(c),
        _ => {}
    }
}

/// 补全浮层打开时的键位（设计 §2.4）。
///
/// 返回 `true` = 这一下已被浮层消费；`false` = 浮层在本次按键里被关掉，
/// 调用方应**继续按正常键处理**（含浮层本来就关着的情况）。
fn handle_completion_key(app: &mut App, code: KeyCode) -> bool {
    if app.completion.is_none() {
        return false;
    }
    match code {
        KeyCode::Up => {
            app.completion.as_mut().expect("已断言非 None").move_up();
            true
        }
        KeyCode::Down => {
            app.completion.as_mut().expect("已断言非 None").move_down();
            true
        }
        // Tab/Enter 都「接受当前项」—— Tab 是补全的直觉键，Enter 是选择器的直觉键
        KeyCode::Tab | KeyCode::Enter => {
            let replacement = app
                .completion
                .as_ref()
                .and_then(|s| s.current())
                .map(|item| item.replacement.clone());
            if let Some(text) = replacement {
                // 只替换**开头那个命令词**，保留其后正文（正文往往是 skill 的参数）。
                app.input.complete_leading_token(&text);
            }
            app.completion = None;
            true
        }
        KeyCode::Esc => {
            app.completion = None;
            true
        }
        _ => {
            app.completion = None;
            false
        }
    }
}

/// `PageUp` / `PageDown` 的步长 —— **视窗高度 − 1** 行（留一行重叠，便于对位）。
///
/// 与终端尺寸相关：视窗越高，翻页越多。
fn page_rows(app: &App, width: u16, height: u16) -> isize {
    let (_, inner_h) = crate::draw::chat_viewport(app, width, height);
    (inner_h as isize).saturating_sub(1).max(1)
}

/// 跳到对话的**最早**内容（顶部）—— 脱离跟随。
fn jump_to_start(app: &mut App, width: u16, height: u16) {
    let max = app.compute_max_scroll(width, height);
    app.jump_to_start(max);
}

/// 滚动：`delta > 0` 向上（远离底部），`delta < 0` 向下（回到贴底）。
pub(crate) fn scroll(app: &mut App, width: u16, height: u16, delta: isize) {
    let max = app.compute_max_scroll(width, height);
    scroll_with_max(app, max, delta);
}

/// [`scroll`] 的夹取部分：调用方**已经持有** `max_scroll` 时用它，省一次全量布局同步。
///
/// `compute_max_scroll` 内部会走 `layout.sync`（O(条目数)），而拖动期间内容不变 ⇒
/// `max` 每拍相同。`selection::drag_tick` 已经算过一次，不该再算一次。
pub(crate) fn scroll_with_max(app: &mut App, max: usize, delta: isize) {
    let next = if delta >= 0 {
        app.scroll_offset.saturating_add(delta as usize).min(max)
    } else {
        app.scroll_offset.saturating_sub(delta.unsigned_abs())
    };
    app.scroll_offset = next;
    // 回到底部即恢复跟随（`↓` / `PageDown` / `End` 共用这一条）
    app.follow = next == 0;
}

/// 提交输入：记历史 + 命令分发（[`commands::parse_with_skills`]，含 skill 名）或普通消息。
fn submit(app: &mut App, requests: &Sender<Request>, boundaries: &Sender<Boundary>) {
    let text = app.input.take();
    app.completion = None;
    if text.trim().is_empty() {
        // 空提交也把输入框清空了 ⇒ 浏览态一并结束（见 Esc 分支的同一条理由）。
        // 注意不能靠 `record` 办这事：它只在非空时被调。
        app.history.reset_nav();
        return;
    }
    // 记的是**用户原样提交的文本**（`/` 命令、多行原文都不改写）。
    app.history.record(&text);
    // 先把 `Action` 算出来（只读借 `app.view.skills`）再 dispatch（可变借 `app`）
    let action = commands::parse_with_skills(&text, &app.view.skills);
    dispatch(app, requests, boundaries, action);
}

/// 把一段历史文本回填进输入框（光标落到末尾）。
///
/// 走 [`InputBuffer::clear`] + [`InputBuffer::insert_str`]：`cursor` 是 char 索引，
/// 直接改 `text` 会让光标与多字节内容错位。
fn set_input(app: &mut App, text: &str) {
    app.input.clear();
    app.input.insert_str(text);
}

/// 分派一个**已解析**的 [`Action`]。
///
/// 从 [`submit`] 里抽出来，是为了让 `parse` 目前**不产出**的动作（如
/// [`Action::Abort`]）也能被直接构造并测到其处理路径 —— 否则那一支天然是
/// 不可达代码，既没有测试，也说不清它还对不对。
fn dispatch(
    app: &mut App,
    requests: &Sender<Request>,
    boundaries: &Sender<Boundary>,
    action: Action,
) {
    match action {
        Action::None => {}
        Action::Request(req) => {
            // `!cmd` 是**直执行**：不产生回合，但真执行要等 app 侧拿到请求才发生。
            // 当场回显一行，让用户看到已受理。
            if let Request::RunShell { command } = &req {
                app.transcript
                    .push(crate::transcript::TranscriptLine::System(format!(
                        "! {command}"
                    )));
                app.follow = true;
            }
            // **回合进行中的普通消息 ⇒ steering 插话**（不排到下一回合）。
            //
            // 通路两端本来就是齐的：`BasicLoop` 在**轮边界**取 `Boundary::Steer(msg)` 后
            // append 进会话并 emit `UserMessage`；TUI 的 `apply_event` 在
            // `is_turning == true` 时把这条 `UserMessage` 渲染成**用户行**。
            // 缺的只是生产者 —— 就是这里。
            //
            // **为什么不是「排到下一回合」**：那要等本回合彻底结束（可能是一个 965 秒的
            // 工具调用）才轮到，用户的追问在这段时间里完全无效。
            //
            // 只对 `Request::Prompt` 生效：`/new` / `/model` 这类**控制操作**仍走
            // `Request`（它们改的是接线器状态，不能当「插话」塞进对话）。
            if let Request::Prompt(msg) = &req {
                if app.is_turning {
                    app.note_steered(message_text(msg));
                    send_steer(boundaries, msg.clone());
                    return;
                }
                app.begin_local_turn(message_text(msg));
            }
            // **回合中的 `/compact` 走轮边界**（信道 ②），不排进 `request_rx`。
            //
            // `request_rx` 只在**回合之间**被消费 ⇒ 回合中投的 `Request::Compact`
            // 要等整个回合跑完（可能几分钟）。压缩本就是轮边界动作（自动压缩就在
            // `BasicLoop` 的轮边界）⇒ 回合中改投 `Boundary::Compact`，下一轮边界
            // 立即执行。
            //
            // 当场补一行反馈：事件要等压缩真跑完才到，而用户此刻需要知道「敲进去了」。
            if matches!(req, Request::Compact) && app.is_turning {
                app.transcript
                    .push(crate::transcript::TranscriptLine::System(
                        "已请求压缩，将在下一轮边界执行…".into(),
                    ));
                app.follow = true;
                send_boundary(boundaries, Boundary::Compact);
                return;
            }
            // `/goal clear` 是**双信道**动作：两条都**无条件**投，不看是否在回合中。
            //
            // 目标状态只在 `request_rx` 上被消费，而它在**回合之间**才被读 ⇒ 回合中
            // 投出的作废请求要等整个回合跑完（可能上百轮）才生效，这期间追问会按旧目标
            // 一直继续。故同时投一条 `Boundary::Abort`：它在**轮边界**被消费，当回合立刻
            // 收尾。倒过来，回合之间投 `Abort` 是无害的（新回合开头的残留 `Abort` 会被
            // 排空丢弃），回合中投 `Request` 也是无害的（排队，等到回合之间再清状态）。
            //
            // **顺序固定：先边界、后请求。** 边界立刻打断，请求随后排队等回合之间被读；
            // 反过来则边界可能先于请求被读到 —— 状态机看到「还在跑但没有目标」，收卷
            // 逻辑会读到半截状态。
            if matches!(req, Request::SetGoal { text: None }) {
                // 当场反馈：两条消息都要等各自的消费点，用户此刻需要知道「敲进去了」。
                app.transcript
                    .push(crate::transcript::TranscriptLine::System(
                        "已请求作废目标：当前回合将收尾，目标随后清空…".into(),
                    ));
                app.follow = true;
                send_boundary(boundaries, Boundary::Abort);
                send_request(app, requests, req);
                return;
            }
            // **回合中的 `/clear` 请求照常投出**，但不当场清屏。
            //
            // 不静默丢弃：`request_rx` 只在**回合之间**被消费 ⇒ 请求天然排到下一回合
            // 边界执行（那时清屏是安全的）。
            // 不当场清屏：否则正在跑的回合的输出会被抹掉，用户看到一片空白而回合
            // 仍在写屏。
            if matches!(req, Request::ClearSession) && app.is_turning {
                app.transcript
                    .push(crate::transcript::TranscriptLine::System(
                        "已请求清空，将在本回合结束后执行…".into(),
                    ));
                app.follow = true;
            }
            // 同上：`RunShell` 不走 steering（那是给 `Prompt` 的），回合中投出只会排队，
            // 故当场说明它何时执行。
            if matches!(req, Request::RunShell { .. }) && app.is_turning {
                app.transcript
                    .push(crate::transcript::TranscriptLine::System(
                        "已排队：本回合结束后执行该 shell 命令…".into(),
                    ));
                app.follow = true;
            }
            send_request(app, requests, req);
        }
        Action::Quit => app.should_quit = true,
        Action::Abort => request_abort(boundaries),
        Action::Local(local) => {
            // 需要发请求的本地动作要先**析出载荷**（`apply_local` 会消费掉 `local`）。
            // 两者的共同点：UI 先本地生效，再把真值单向同步给 app 持久化。
            let is_thinking = matches!(local, commands::LocalAction::Thinking(_));
            let theme = match &local {
                commands::LocalAction::Theme(kind) => Some(*kind),
                _ => None,
            };
            commands::apply_local(app, local);
            // `/thinking`：`apply_local` 已改写 `app.thinking_visible`，这里把改写后
            // 的真值回传。
            if is_thinking {
                send_request(
                    app,
                    requests,
                    Request::SetThinking {
                        visible: app.thinking_visible,
                    },
                );
            }
            // `/theme <name>`：`apply_local` 已调 `app.set_theme`，这里只把**已解析
            // 出的规范名**（kebab-case）交给 app 落盘。协议只承载名字而不承载
            // `ThemeKind` —— 解析归 owner crate（见 `Request::SetTheme`）。
            if let Some(kind) = theme {
                send_request(
                    app,
                    requests,
                    Request::SetTheme {
                        theme: kind.name().to_string(),
                    },
                );
            }
        }
        // 需要终端的模态浮层：交给 run.rs 的事件循环（它握着 Terminal）
        Action::Prompt(kind) => app.pending_prompt = Some(kind),
    }
}

/// 投一条请求给 app 线程（信道 ①）。
fn send_request(app: &mut App, requests: &Sender<Request>, req: Request) {
    app.note_request_sent(&req);
    if requests.blocking_send(req).is_err() {
        // app 线程已消失 —— 没有对话对象了，收摊（恢复仍由 run 无条件执行）
        app.should_quit = true;
    }
}

/// 回合中插话：投 `Boundary::Steer` 给 `BasicLoop` 的**轮边界**。
///
/// 与 [`request_abort`] 同一形态（`try_send` + 满则 `blocking_send`）：
/// 队列满时**绝不静默丢掉用户输入** —— 消费者只在轮边界拉，短期内必满。
fn send_steer(boundaries: &Sender<Boundary>, message: Message) {
    send_boundary(boundaries, Boundary::Steer(message));
}

/// 投一条边界消息（轮边界信道 ②）。
///
/// `try_send` + 满则 `blocking_send`：队列满时**绝不静默丢掉** —— 消费者只在
/// 轮边界拉，短期内必满。`Disconnected` 时阻塞版立即返回 `Err`，不会挂住 UI 线程。
fn send_boundary(boundaries: &Sender<Boundary>, boundary: Boundary) {
    if let Err(err) = boundaries.try_send(boundary) {
        let _ = boundaries.blocking_send(err.into_inner());
    }
}

/// 中途取消：投 `Boundary::Abort` 给 `BasicLoop` 的**轮边界**。
fn request_abort(boundaries: &Sender<Boundary>) {
    if let Err(err) = boundaries.try_send(Boundary::Abort) {
        // 队列满（消费者只在轮边界拉）：退化为阻塞投递，绝不静默丢掉取消。
        // Disconnected 时阻塞版立即返回 Err，不会挂住 UI 线程。
        let _ = boundaries.blocking_send(err.into_inner());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::input_height;
    use crate::transcript::TranscriptLine;
    use crate::view::{CodingView, SkillEntry};
    use crossterm::event::MouseButton;
    use tokio::sync::mpsc;
    use ys_core::{ContentBlock, EffortLevel, Role};
    use ys_protocol::Outbound;

    /// 四条端点都留着 —— 两端都活着才是「信道通了」的语义，
    /// 只留发送端会让 `try_send` 直接 Disconnected，测试会测出假象。
    ///
    /// 接收端用 `RefCell` 包起来，好让 `&self` 就能取（否则每个测试都要
    /// `let mut ch`，而多数测试根本不取消息 → `unused_mut` 警告）。
    struct TestChannels {
        req_tx: Sender<Request>,
        req_rx: std::cell::RefCell<mpsc::Receiver<Request>>,
        bnd_tx: Sender<Boundary>,
        bnd_rx: std::cell::RefCell<mpsc::Receiver<Boundary>>,
    }

    impl TestChannels {
        fn next_request(&self) -> Option<Request> {
            self.req_rx.borrow_mut().try_recv().ok()
        }

        fn next_boundary(&self) -> Option<Boundary> {
            self.bnd_rx.borrow_mut().try_recv().ok()
        }
    }

    fn channels() -> TestChannels {
        let (req_tx, req_rx) = mpsc::channel(8);
        let (bnd_tx, bnd_rx) = mpsc::channel(8);
        TestChannels {
            req_tx,
            req_rx: std::cell::RefCell::new(req_rx),
            bnd_tx,
            bnd_rx: std::cell::RefCell::new(bnd_rx),
        }
    }

    fn app() -> App {
        App::new(CodingView::for_test())
    }

    /// 造一个可滚动的 App（80 条消息 ⇒ 超过任何测试视窗）。
    fn app_scrollable() -> App {
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        a
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn with_mod(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    #[test]
    fn test_enter_submits_prompt_with_local_echo() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("你好");

        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );

        assert!(a.is_turning, "提交即进入 turn 态");
        assert_eq!(a.suppress_user_echo, 1, "本地已回显，事件那条要抑制");
        assert!(a.input.text.is_empty(), "提交后输入框清空");
        assert!(matches!(&a.transcript[0], TranscriptLine::User(s) if s == "你好"));

        let req = ch.next_request().expect("应发出 Request::Prompt");
        match req {
            Request::Prompt(msg) => {
                assert_eq!(msg.role, Role::User);
                assert!(matches!(&msg.content[0], ContentBlock::Text { text } if text == "你好"));
            }
            other => panic!("expected Prompt, got {other:?}"),
        }
    }

    #[test]
    fn test_enter_on_blank_input_does_nothing() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("   ");
        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(!a.is_turning);
        assert!(ch.next_request().is_none(), "空白输入不提交");
    }

    #[test]
    fn test_shift_enter_inserts_newline_not_submit() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("a");
        handle_key(
            with_mod(KeyCode::Enter, KeyModifiers::SHIFT),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "a\n");
        assert_eq!(a.input.lines(), 2);
        assert!(!a.is_turning);
        assert!(ch.next_request().is_none());
    }

    #[test]
    fn test_alt_enter_is_macos_fallback_for_newline() {
        let ch = channels();
        let mut a = app();
        handle_key(
            with_mod(KeyCode::Enter, KeyModifiers::ALT),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "\n");
    }

    /// Ctrl+J（终止控制符 0x0A）：raw 模式下 crossterm 解成 `Char('j') + CONTROL`
    /// （实测，**不是** `Char('\n')`）。这是**不支持键盘增强协议的终端**（如 Termux）
    /// 里唯一可用的「不提交换行」键 —— 那些终端的 `Shift+Enter` 与 `Enter` 发同一个
    /// 字节 `\r`，无法区分（见模块文档的键位说明）。
    ///
    /// 变异：删掉处理里的 `KeyCode::Char('j') if ctrl` 臂 ⇒ Ctrl+J 变 no-op ⇒ 本用例红。
    #[test]
    fn test_ctrl_j_inserts_newline_not_submit() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("a");
        handle_key(
            with_mod(KeyCode::Char('j'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "a\n");
        assert_eq!(a.input.lines(), 2);
        assert!(!a.is_turning);
        assert!(ch.next_request().is_none());
    }

    /// 中文退格：走 `InputBuffer` 的 char 边界实现，绝不 panic。
    #[test]
    fn test_backspace_cjk_via_key_event() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("中文");
        handle_key(
            press(KeyCode::Backspace),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "中");
        handle_key(
            press(KeyCode::Backspace),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "");
        handle_key(
            press(KeyCode::Backspace),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "", "空缓冲退格是 no-op");
    }

    #[test]
    fn test_char_input() {
        let ch = channels();
        let mut a = app();
        for c in ['你', 'h', 'i'] {
            handle_key(
                press(KeyCode::Char(c)),
                &mut a,
                &ch.req_tx,
                &ch.bnd_tx,
                120,
                40,
            );
        }
        assert_eq!(a.input.text, "你hi");
        assert_eq!(a.input.cursor, 3);
    }

    #[test]
    fn test_ctrl_c_quits_when_idle() {
        let ch = channels();
        let mut a = app();
        handle_key(
            with_mod(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.should_quit);
    }

    #[test]
    fn test_ctrl_c_aborts_when_turning() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;
        handle_key(
            with_mod(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(!a.should_quit, "turn 中 Ctrl-C 是取消，不是退出");
        assert_eq!(ch.next_boundary().unwrap(), Boundary::Abort);
    }

    /// **回归（每次都必须能杀死进程）**：turn 中 **第二次** Ctrl-C 必须退出。
    ///
    /// 取消是**消息**（`Boundary::Abort` 只在轮边界 / 工具轮询里被读到），而一次
    /// 模型调用期间无人读它 —— 于是「turn 中 Ctrl-C 只取消」在真实终端里表现为
    /// **按了毫无反应**：UI 不动、进程不退，用户唯一的手动退出键失效。
    /// 本用例钉住第二段语义：第一次请求取消，第二次直接退出（Ctrl-C 永远能杀死本进程）。
    #[test]
    fn test_ctrl_c_second_press_quits_while_turning() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;
        let ctrl_c = || with_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);

        handle_key(ctrl_c(), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert!(!a.should_quit, "第一次仍是取消请求");
        assert_eq!(ch.next_boundary().unwrap(), Boundary::Abort);

        handle_key(ctrl_c(), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert!(
            a.should_quit,
            "第二次 Ctrl-C 必须退出 —— 否则没有杀死进程的手段"
        );
    }

    #[test]
    fn test_esc_aborts_when_turning_and_clears_input_when_idle() {
        let ch = channels();

        let mut a = app();
        a.is_turning = true;
        handle_key(press(KeyCode::Esc), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(ch.next_boundary().unwrap(), Boundary::Abort);

        let mut a = app();
        a.input.insert_str("/mo");
        handle_key(press(KeyCode::Esc), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert!(a.input.text.is_empty(), "idle Esc 清空输入");
    }

    /// **N7：回合中按 Esc ⇒ transcript 立即多出一条系统行**（即时反馈）。
    ///
    /// `Boundary::Abort` 是消息，只在轮边界（或适配器的 100ms 轮询）被读到 ⇒
    /// 投出去之后界面可能长时间纹丝不动，用户无从区分「Esc 没生效」与「正在取消」。
    /// 故 Esc 投 abort 的**同一次按键处理内**必须落一条系统行。
    ///
    /// 变异：把 Esc 分支里的系统行去掉 ⇒ 本测试变红。
    #[test]
    fn test_esc_while_turning_appends_system_line() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;

        handle_key(press(KeyCode::Esc), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);

        assert_eq!(ch.next_boundary().unwrap(), Boundary::Abort);
        assert_eq!(a.transcript.len(), 1, "只追加一条：{:?}", a.transcript);
        let Some(TranscriptLine::System(text)) = a.transcript.last() else {
            panic!("Esc 后末行必须是系统行：{:?}", a.transcript);
        };
        assert!(
            text.contains("已请求取消"),
            "系统行必须说「已请求取消」：{text}"
        );
        assert!(
            !text.contains("已取消"),
            "回合此刻尚未结束，文案不得说成「已取消」：{text}"
        );
    }

    /// **回归（回合外按 Esc 不多出系统行）**：idle 时 Esc 的语义是「清空输入」，
    /// 没有 abort 可投 ⇒ **不得**追加系统行（否则每次清输入都像取消了一次）。
    ///
    /// 变异：把系统行移到 `if` 之外（idle 也写）⇒ 本测试变红。
    #[test]
    fn test_esc_when_idle_appends_no_system_line() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/mo");

        handle_key(press(KeyCode::Esc), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);

        assert!(a.input.text.is_empty(), "idle Esc 清空输入");
        assert!(
            a.transcript.is_empty(),
            "回合外按 Esc 不该多出系统行：{:?}",
            a.transcript
        );
        assert!(ch.next_boundary().is_none(), "回合外不投 Abort");
    }

    /// **回归（Esc 不是两段式）**：Ctrl-C 是「取消 → 再按退出」的两段式，
    /// Esc 只是取消。两段式是 **Ctrl-C 专属**的退出保障；若 Esc 也置
    /// `abort_requested`，用户按完 Esc 再按 Ctrl-C 就会**直接退出进程**，
    /// 跳过了「先取消、等它停」这一步。
    ///
    /// 变异：把 Esc 分支也置 `abort_requested = true` ⇒ 本测试变红。
    #[test]
    fn test_esc_does_not_set_abort_requested() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;

        handle_key(press(KeyCode::Esc), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);

        assert_eq!(ch.next_boundary().unwrap(), Boundary::Abort);
        assert!(!a.abort_requested, "Esc 不是两段式，不得置 abort_requested");
    }

    /// **回归（命令在飞时 Esc 要能取消）**：`/login` 这类命令会做一次网络往返
    /// （`/v1/models`，最长 5s，TCP 挂起时更久），而命令不经过 `BasicLoop` —— 没有任何
    /// 人会去读 `Boundary`。若 Esc 只认 `is_turning`，这段时间里按 Esc 就毫无反应，
    /// 用户只能 Ctrl-C 关掉整个进程。本用例钉住：在飞态的 Esc 也要投 `Abort`。
    ///
    /// 变异：把 Esc 的判断改回只看 `is_turning` ⇒ 第一个断言变红。
    #[test]
    fn test_esc_sends_abort_while_command_in_flight() {
        let ch = channels();
        let mut a = app();

        a.input.insert_str("/model deepseek/chat");
        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(!a.is_turning, "命令请求不开回合态");
        assert!(a.command_in_flight, "命令请求投出去即进入在飞态");
        assert!(matches!(ch.next_request(), Some(Request::SetModel { .. })));

        // 等的时候用户已经开始敲下一条：Esc 只取消命令，不该把它清掉。
        a.input.insert_str("第二条");
        handle_key(press(KeyCode::Esc), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(
            ch.next_boundary().unwrap(),
            Boundary::Abort,
            "在飞态的 Esc 必须投 Abort，否则命令无法取消"
        );
        assert_eq!(a.input.text, "第二条", "取消命令不该清掉用户新敲的字");
    }

    /// 在飞态由**任意一条出站消息**清除：`app_loop` 处理完每个请求都会刷一条
    /// `Outbound::View`，故命令收场后 Esc 必须退回「清空输入」的 idle 语义。
    ///
    /// 变异：漏掉 `apply_outbound` 里的清位 ⇒ 完成后 Esc 仍投 Abort（且不再清输入）。
    #[test]
    fn test_command_in_flight_cleared_by_any_outbound() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/logout");
        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.command_in_flight);

        a.apply_outbound(Outbound::View(CodingView::for_test()));
        assert!(!a.command_in_flight, "出站消息即视为命令收场");

        a.input.insert_str("/mo");
        handle_key(press(KeyCode::Esc), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert!(ch.next_boundary().is_none(), "收场后的 Esc 不再投 Abort");
        assert!(a.input.text.is_empty(), "收场后的 Esc 回到清空输入");
    }

    /// **排队路径的 Esc 取消**：`!cmd` 在回合中投出后会排队很久，期间的回合事件经由
    /// `apply_outbound` 把在飞位清掉 ⇒ 它真正开跑时必须靠 `Outbound::RequestStarted`
    /// 重亮，否则 Esc 退回 idle 语义、取消不了一条可能跑满 300s 的命令。
    ///
    /// 变异：把 `apply_outbound` 的例外去掉（恢复无条件清位）⇒ 第二个断言变红。
    #[test]
    fn test_request_started_restores_command_in_flight() {
        let ch = channels();
        let mut a = app();
        a.note_request_sent(&Request::RunShell {
            command: "sleep 300".into(),
        });
        assert!(a.command_in_flight);

        // 排队期间：回合自己的出站消息到达 ⇒ 在飞位被清（既有语义，不改）。
        a.apply_outbound(Outbound::View(CodingView::for_test()));
        assert!(!a.command_in_flight, "回合出站消息仍会清在飞位");

        // 命令真正开跑 ⇒ 重新点亮。
        a.apply_outbound(Outbound::RequestStarted);
        assert!(
            a.command_in_flight,
            "RequestStarted 必须重亮在飞位，否则排队过的 `!cmd` 无法取消"
        );
        assert!(!a.is_turning, "RequestStarted 不得把 UI 推进回合态");
        assert!(
            a.transcript.is_empty(),
            "RequestStarted 是控制信号，不得产生 transcript 行：{:?}",
            a.transcript
        );

        a.input.insert_str("草稿");
        handle_key(press(KeyCode::Esc), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(
            ch.next_boundary(),
            Some(Boundary::Abort),
            "排队后开始执行的命令必须能被 Esc 取消"
        );
        assert_eq!(a.input.text, "草稿", "取消命令不该清掉用户新敲的字");
    }

    /// **回合中提交普通消息 ⇒ 走 `Boundary::Steer`，不走 `Request::Prompt`**。
    ///
    /// 承重的三点：
    ///  1. 边界信道收到 `Steer`，且正文就是用户敲的那句；
    ///  2. **请求信道一条都没有** —— 否则它会排到本回合之后才生效（可能是一个 965 秒
    ///     的工具调用），追问在这段时间里完全无效；
    ///  3. 本地**立即回显**用户行（否则工具跑 16 分钟就 16 分钟看不到自己刚发的消息），
    ///     并登记一次回声抑制（底下 `BasicLoop` 在轮边界 emit 的 `UserMessage` 是它的回声）。
    ///
    /// 变异：把 `if app.is_turning` 删掉（恒走 `begin_local_turn` + `Request::Prompt`）
    /// ⇒ 断言 1、2 变红。
    #[test]
    fn submit_while_turning_is_steered_not_queued() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;
        a.input.insert_str("还有个小问题");

        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );

        match ch.next_boundary().expect("回合中提交必须投边界消息") {
            Boundary::Steer(msg) => {
                assert_eq!(message_text(&msg), "还有个小问题", "正文必须原样带过去");
            }
            other => panic!("应是 Steer，得到 {other:?}"),
        }
        assert!(
            ch.next_request().is_none(),
            "插话**不得**同时发 `Request::Prompt`（那会排到本回合之后才生效）"
        );
        assert!(a.is_turning, "插话不改回合态");
        assert_eq!(a.suppress_user_echo, 1, "必须抑制那条回声，避免画两遍");
        assert_eq!(
            a.transcript
                .last()
                .map(|l| matches!(l, TranscriptLine::System(s) if s.contains("已插话"))),
            Some(true),
            "用户行之后须紧跟一条系统行：区分「已送达」与「模型尚未看到」"
        );
        assert!(
            a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::User(t) if t.contains("还有个小问题"))),
            "必须本地立即回显（否则要等到下一个轮边界才可见）"
        );
    }

    /// **回合中提交插话不得重置回合态**（时钟 / 轮号 / 已按下的 Ctrl-C）。
    ///
    /// 变异：把 `note_steered` 换成 `begin_local_turn` ⇒ 三条断言全红。
    #[test]
    fn steered_message_does_not_reset_turn_state() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;
        a.abort_requested = true;
        a.current_round = Some(7);
        let started = a.turn_started_at;
        a.input.insert_str("插一句");

        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );

        assert_eq!(a.turn_started_at, started, "回合时钟不得重置");
        assert_eq!(a.current_round, Some(7), "轮号不得清空");
        assert!(a.abort_requested, "已按下的 Ctrl-C 不得被插话清除");
    }

    /// **回合中提交插话 ⇒ 回到底部跟随**（用户显式敲了回车，期望看到回应）。
    ///
    /// 回归：`note_steered` 曾不碰 `follow`，于是先上翻看过历史再插话的用户会被
    /// 永久留在旧位置 —— 自己那条回显与模型后续输出全落在视窗之下。
    ///
    /// 变异：删掉 `note_steered` 里的 `follow = true` / `scroll_offset = 0` ⇒ 两条断言红。
    #[test]
    fn note_steered_returns_to_following() {
        let mut a = app_scrollable();
        a.is_turning = true;
        a.follow = false;
        a.scroll_offset = 12;
        a.new_content_below = true;

        a.note_steered("插一句".into());

        assert!(a.follow, "插话提交后必须回到底部跟随");
        assert_eq!(a.scroll_offset, 0, "跟随 ⇒ 偏移归零");
    }

    /// **回合中 `/compact` ⇒ 走 `Boundary::Compact`，不走 `Request::Compact`**。
    ///
    /// 承重的三点：
    ///  1. 边界信道收到 `Compact` —— 它在下一个轮边界立即执行；
    ///  2. **请求信道一条都没有** —— 否则要等整个回合跑完（可能几分钟）；
    ///  3. 本地**立即出反馈行** —— 压缩事件要等真跑完才到，用户此刻需要知道敲进去了。
    ///
    /// 变异：把 `dispatch` 里那个 `matches!(req, Request::Compact) && app.is_turning`
    /// 分支删掉 ⇒ 断言 1、2 变红（退回排队路径）。
    #[test]
    fn compact_while_turning_goes_to_boundary() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;
        a.input.insert_str("/compact");

        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );

        assert_eq!(
            ch.next_boundary().expect("回合中 /compact 必须投边界消息"),
            Boundary::Compact,
        );
        assert!(
            ch.next_request().is_none(),
            "回合中 /compact **不得**发 `Request::Compact`（那要等整个回合结束）"
        );
        assert!(
            a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("已请求压缩"))),
            "必须当场给一行反馈：压缩事件要等真跑完才到"
        );
        assert!(a.is_turning, "请求压缩不改回合态");
    }

    /// **空闲时 `/compact` 仍走 `Request::Compact`**（外层循环立即处理，无需等轮边界）。
    ///
    /// 变异：把 `app.is_turning` 守卫去掉（恒走边界）⇒ 本用例红。
    #[test]
    fn compact_while_idle_stays_a_request() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/compact");

        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );

        assert_eq!(
            ch.next_request().expect("空闲 /compact 应发请求"),
            Request::Compact
        );
        assert!(
            ch.next_boundary().is_none(),
            "空闲路径不该投边界消息（没有轮边界可等）"
        );
    }

    /// **回合中 `/clear` ⇒ 照常发 `Request::ClearSession`，并当场给一行提示**。
    ///
    /// 承重三点：
    ///  1. 请求信道收到 `ClearSession` —— 不静默丢弃（`request_rx` 只在回合之间被消费，
    ///     请求天然排到下一回合边界）；
    ///  2. **不当场清屏** —— 否则正在跑的回合输出会被抹掉；
    ///  3. 本地**立即出反馈行** —— 清屏要等回合结束才发生，用户此刻需要知道敲进去了。
    ///
    /// 变异：删掉 `dispatch` 里 `is_turning` 分支的提示行 ⇒ 本用例的断言 3 变红。
    #[test]
    fn clear_while_turning_defers_screen_but_reports() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;
        a.transcript.push(TranscriptLine::System("回合输出".into()));
        a.input.insert_str("/clear");

        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(
            ch.next_request().expect("回合中 /clear 必须照常投请求"),
            Request::ClearSession
        );
        assert!(
            ch.next_boundary().is_none(),
            "清空不是轮边界动作，不得投 Boundary"
        );
        assert_eq!(
            a.transcript.len(),
            2,
            "当场只多一条提示行：{:?}",
            a.transcript
        );
        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s.contains("已请求清空")),
            "必须当场给一行反馈：{:?}",
            a.transcript
        );
        assert!(a.follow, "提示行落下后贴底");
        assert!(a.is_turning, "请求清空不改回合态");
    }

    /// **空闲时 `/clear` 不发提示行** —— 请求立即执行，清屏由随后的
    /// `Outbound::SessionCleared` 做，本地不需要先行占位。
    ///
    /// 变异：把 `is_turning` 守卫去掉（恒推提示行）⇒ 本用例红。
    #[test]
    fn clear_while_idle_sends_request_without_hint_line() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/clear");

        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(ch.next_request().unwrap(), Request::ClearSession);
        assert!(
            a.transcript.is_empty(),
            "空闲 /clear 不写本地提示（清屏由 SessionCleared 做）：{:?}",
            a.transcript
        );
        assert!(!a.is_turning, "命令不是回合");
    }

    /// `!cmd` 空闲提交：**当场回显一行 + 投 `RunShell` + 进在飞态**，但不产生回合。
    ///
    /// 变异：删掉 `dispatch` 里的 `RunShell` 回显段 ⇒ 断言 2 变红。
    #[test]
    fn test_dispatch_run_shell_sends_request_and_echoes() {
        let ch = channels();
        let mut a = app();

        dispatch(
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            Action::Request(Request::RunShell {
                command: "echo hi".into(),
            }),
        );

        assert_eq!(
            ch.next_request().expect("必须投出 RunShell"),
            Request::RunShell {
                command: "echo hi".into()
            }
        );
        assert!(
            a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("! echo hi"))),
            "必须当场回显已受理：{:?}",
            a.transcript
        );
        assert!(a.command_in_flight, "shell 等待有在飞阶段，Esc 靠它取消");
        assert!(!a.is_turning, "`!cmd` 不产生回合");
    }

    /// **回合中 `!cmd` ⇒ 排队（等本回合结束执行），并当场说明**。
    ///
    /// 变异：删掉 `is_turning` 分支的排队提示 ⇒ 断言 1 变红。
    #[test]
    fn test_dispatch_run_shell_while_turning_queues() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;

        dispatch(
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            Action::Request(Request::RunShell {
                command: "echo hi".into(),
            }),
        );

        assert!(
            a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("已排队"))),
            "回合中必须说明何时执行：{:?}",
            a.transcript
        );
        assert_eq!(
            ch.next_request().expect("仍要投出请求，等回合之间消费"),
            Request::RunShell {
                command: "echo hi".into()
            }
        );
        assert!(
            ch.next_boundary().is_none(),
            "`!cmd` 不得走 steering 或轮边界"
        );
        assert!(a.is_turning, "回合状态不被 shell 命令打断");
    }

    /// `/goal clear` 是**双信道**动作：边界（回合内立刻收尾）+ 请求（回合之间清目标）。
    ///
    /// 承重的三点：
    ///  1. 边界信道收到 `Boundary::Abort` —— 回合内下一个轮边界立即打断；
    ///  2. 请求信道收到 `SetGoal { text: None }` —— 回合之间把目标状态清掉；
    ///  3. **各恰好一条**，不多不少。
    ///
    /// 两条**无条件**投（不看 `is_turning`），故本用例把「空闲」与「回合中」两种状态
    /// 各验一遍。
    ///
    /// 变异：
    /// - 把 `matches!(req, Request::SetGoal { text: None })` 那一支加回
    ///   `&& app.is_turning` 守卫（照搬 `/compact` 的形状）⇒ 空闲那一段变红（只剩请求）；
    /// - 删掉整支、让它走普通投递 ⇒ 两段的边界断言都红。
    ///
    /// ⓘ 投递**先后**（先边界、后请求）本用例抓不到：两条是独立信道，接收端天然
    /// 观测不到跳信道的先后。那条契约由 `dispatch` 里的注释与回合内的实际行为守着。
    #[test]
    fn goal_clear_sends_both_channels_boundary_first() {
        let ch = channels();
        let mut a = app();

        // ① 空闲（回合之间）：仍要投两条。
        a.input.insert_str("/goal clear");
        key(&mut a, &ch, KeyCode::Enter);
        assert_eq!(
            ch.next_boundary().expect("空闲时 /goal clear 也要投 Abort"),
            Boundary::Abort,
            "边界信道必须先拿到 Abort"
        );
        assert_eq!(
            ch.next_request().expect("必须投 SetGoal 清目标状态"),
            Request::SetGoal { text: None }
        );
        assert!(ch.next_boundary().is_none(), "边界恰好一条");
        assert!(ch.next_request().is_none(), "请求恰好一条");

        // ② 回合中：同样两条，一条不少。
        a.is_turning = true;
        a.input.insert_str("/goal clear");
        key(&mut a, &ch, KeyCode::Enter);
        assert_eq!(
            ch.next_boundary().expect("回合中 /goal clear 必须投 Abort"),
            Boundary::Abort,
            "回合内靠轮边界立刻打断"
        );
        assert_eq!(
            ch.next_request().expect("请求照样排队，等回合之间清目标"),
            Request::SetGoal { text: None }
        );
        assert!(ch.next_boundary().is_none(), "边界恰好一条");
        assert!(ch.next_request().is_none(), "请求恰好一条");
    }

    /// `SetGoal { text: Some(_) }`（设定目标）只走命令信道：目标是回合之间的状态，
    /// 定目标**不该**打断正在跑的回合。
    ///
    /// 变异：把 `matches!` 写成 `Request::SetGoal { .. }`（不看 `text`）⇒ 本用例红
    /// （边界信道会多出一条 `Abort`，正在跑的回合被误杀）。
    #[test]
    fn goal_set_sends_request_only() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;
        a.input.insert_str("/goal 修好 flaky test");

        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(
            ch.next_request().expect("设定目标要投请求"),
            Request::SetGoal {
                text: Some("修好 flaky test".into()),
            }
        );
        assert!(
            ch.next_boundary().is_none(),
            "设目标不是打断动作，不得投 Boundary"
        );
    }

    /// `/goal clear` 投出去就当场给一行反馈：两条消息都要等各自的消费点（轮边界 /
    /// 回合之间），用户此刻需要知道「敲进去了」。文案说「作废」（目标作废），
    /// 不是「取消」（那会被读成取消回合）。
    ///
    /// 变异：删掉 `dispatch` 里那一行 `transcript.push` ⇒ 本用例红。
    #[test]
    fn goal_clear_shows_feedback() {
        let ch = channels();
        let mut a = app();
        a.transcript.push(TranscriptLine::System("回合输出".into()));
        a.input.insert_str("/goal clear");

        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(a.transcript.len(), 2, "当场只多一条提示行");
        let Some(TranscriptLine::System(text)) = a.transcript.last() else {
            panic!("末行应是 System 提示：{:?}", a.transcript);
        };
        assert!(
            text.contains("作废"),
            "文案要说清是「作废」而不是「取消」：{text}"
        );
        assert!(a.follow, "提示行落下后贴底");
    }

    /// 空闲时提交**仍是** `Request::Prompt`（既有行为逐字节不变）。
    ///
    /// 变异：把 `app.is_turning` 判成恒真 ⇒ 变红。
    #[test]
    fn submit_while_idle_still_sends_a_prompt_request() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("正常提问");

        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );

        match ch.next_request().expect("空闲提交应发请求") {
            Request::Prompt(msg) => assert_eq!(message_text(&msg), "正常提问"),
            other => panic!("应是 Prompt，得到 {other:?}"),
        }
        assert!(ch.next_boundary().is_none(), "空闲提交不该投边界消息");
    }

    /// `Request::Prompt` **不**进入在飞态：回合有自己的取消路径（`is_turning`）。
    #[test]
    fn test_prompt_request_does_not_enter_command_in_flight() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("你好");
        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.is_turning);
        assert!(!a.command_in_flight, "回合请求归 is_turning 管");
    }

    #[test]
    fn test_ctrl_d_quits() {
        let ch = channels();
        let mut a = app();
        handle_key(
            with_mod(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.should_quit);
    }

    /// `Ctrl+Z` = **退回后台**：只置位挂起意图（恢复终端与发 `SIGTSTP` 是 IO，归
    /// `run.rs`），既不退出也不取消回合。
    ///
    /// 变异：
    /// - 删 `Char('z')` 那一臂 ⇒ 本用例红（`Ctrl+Z` 变 no-op）；
    /// - 写成 `should_quit = true` ⇒ 第二个断言红（挂起不是退出）；
    /// - 写成 `request_abort` ⇒ 第三个断言红（回合中挂起不该丢掉这一回合）。
    #[test]
    fn test_ctrl_z_requests_suspend_not_quit() {
        let ch = channels();
        let mut a = app();
        a.is_turning = true;
        handle_key(
            with_mod(KeyCode::Char('z'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.pending_suspend, "必须置位挂起意图");
        assert!(!a.should_quit, "挂起不是退出");
        assert!(ch.next_boundary().is_none(), "挂起不是取消回合");
        assert!(a.is_turning, "回合照旧跑，回前台接上");
    }

    /// 挂起意图只能消费一次：`run.rs` 用 `take()` 取它，取完即清 —— 否则一次 `Ctrl+Z`
    /// 会让每一轮都重新挂起。
    #[test]
    fn test_ctrl_z_intent_is_one_shot() {
        let ch = channels();
        let mut a = app();
        handle_key(
            with_mod(KeyCode::Char('z'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(std::mem::take(&mut a.pending_suspend));
        assert!(!a.pending_suspend, "take 之后必须为假");
    }

    /// **滚轮滚的是聊天，不是输入历史** —— 这正是接管滚轮的理由（ADR-0050）。
    ///
    /// 关键前提：`history` **非空**（否则 `ScrollUp` 与「`↑` 回落滚动」看起来一样，
    /// 反而抓不到「滚轮误入历史」这个 bug）。
    ///
    /// 变异：
    /// - 把 `handle_mouse` 的 `ScrollUp` 改成 `app.history.prev(..)` ⇒ 输入框断言红；
    /// - 把步长改成 `page_rows(..)` ⇒ 精确的 +1 / -1 断言红；
    /// - 把 `ScrollDown` 也接到历史 ⇒ 贴底断言红。
    #[test]
    fn test_wheel_scrolls_chat_and_never_input_history() {
        let mut a = app_scrollable();
        a.history.record("旧的一次提交");
        assert_eq!(a.scroll_offset, 0);

        // 向上滑：一事件 = [`WHEEL_ROWS`] 视觉行，输入框与历史浏览态都不动。
        handle_mouse(mouse(MouseEventKind::ScrollUp), &mut a, 120, 40);
        assert_eq!(
            a.scroll_offset, WHEEL_ROWS as usize,
            "滚轮步长 = WHEEL_ROWS 视觉行"
        );
        assert!(!a.follow, "向上滑即脱离跟随");
        assert!(a.input.text.is_empty(), "滚轮不得把历史填进输入框");
        assert!(!a.history.is_browsing(), "滚轮不进入历史浏览态");

        // 再向上：按事件数线性累加，幅度仍远小于一页。
        handle_mouse(mouse(MouseEventKind::ScrollUp), &mut a, 120, 40);
        assert_eq!(a.scroll_offset, (WHEEL_ROWS * 2) as usize);

        // 向下：回到贴底即恢复跟随。
        for _ in 0..2 {
            handle_mouse(mouse(MouseEventKind::ScrollDown), &mut a, 120, 40);
        }
        assert_eq!(a.scroll_offset, 0, "向下滑回到贴底");
        assert!(a.follow, "贴底即恢复跟随");
        assert!(a.input.text.is_empty(), "向下滑也不碰输入框");
    }

    /// 一批滚轮事件**同向累加**、反向抵消 —— 一次触控板滑动不能只滚一行。
    ///
    /// 变异：把 `fold_wheel` 改成「只取最后一个」/ 把同向累加改成覆盖 ⇒ 红。
    #[test]
    fn test_fold_wheel_accumulates_and_cancels() {
        let up = mouse(MouseEventKind::ScrollUp);
        let down = mouse(MouseEventKind::ScrollDown);

        assert_eq!(fold_wheel(&[up, up, up]).net(), 3, "同向全累加");
        assert_eq!(fold_wheel(&[up, down]).net(), 0, "一上一下抵消");
        assert_eq!(fold_wheel(&[up, down, up, up]).net(), 2);
        // 步长折算集中在 `rows()`：一次事件 = `WHEEL_ROWS` 行。
        assert_eq!(fold_wheel(&[up, up]).rows(), WHEEL_ROWS * 2);
        assert_eq!(fold_wheel(&[up, down]).rows(), 0, "净量为零 ⇒ 不动视窗");
    }

    /// **净量为零的一批不动视窗**（方向来回抵消时不该“闪一下”）。
    #[test]
    fn test_null_wheel_batch_leaves_offset_untouched() {
        let mut a = app_scrollable();
        scroll_wheel_batch(&mut a, 120, 40, WheelDelta::one(true));
        let before = a.scroll_offset;
        assert!(before > 0);

        let delta = fold_wheel(&[
            mouse(MouseEventKind::ScrollUp),
            mouse(MouseEventKind::ScrollDown),
        ]);
        scroll_wheel_batch(&mut a, 120, 40, delta);
        assert_eq!(a.scroll_offset, before, "净量为零 ⇒ 位移不变");
    }

    /// 其余鼠标事件**一律不滚动**：水平方向无意义、悬停未绑。
    ///
    /// 变异：把 `handle_mouse` 的 `_ => {}` 改成滚动 ⇒ 本用例红。
    #[test]
    fn test_other_mouse_events_are_ignored() {
        let mut a = app_scrollable();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Down(MouseButton::Right),
            MouseEventKind::ScrollLeft,
            MouseEventKind::ScrollRight,
            MouseEventKind::Moved,
        ] {
            handle_mouse(mouse(kind), &mut a, 120, 40);
        }
        assert_eq!(
            a.scroll_offset, 0,
            "非滚轮事件不得滚动（scroll_offset 须为 0）"
        );
        assert!(a.follow);
    }

    /// `handle_event` 把 `Event::Mouse` 路由到滚轮处理（不是丢在 `_ => {}` 里）。
    #[test]
    fn test_handle_event_routes_mouse_to_scroll() {
        let ch = channels();
        let mut a = app_scrollable();
        handle_event(
            Event::Mouse(mouse(MouseEventKind::ScrollUp)),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, WHEEL_ROWS as usize);
    }

    /// 造一个滚轮事件（坐标对滚轮无意义，取任意值）。
    fn mouse(kind: MouseEventKind) -> MouseEvent {
        mouse_at(kind, 10, 5)
    }

    fn mouse_at(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// 走完整手势：按下 → 拖到目标点 → 松手（松手**即复制**）。
    fn drag_select(a: &mut App, w: u16, h: u16, from: (u16, u16), to: (u16, u16)) {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let (col, row) = if kind == MouseEventKind::Down(MouseButton::Left) {
                from
            } else {
                to
            };
            handle_mouse(mouse_at(kind, col, row), a, w, h);
        }
        assert!(a.selection.is_marked(), "前置：松手后应转为已标记");
        assert!(a.pending_clipboard.is_some(), "前置：松手即复制");
    }

    // -----------------------------------------------------------------------
    // 输入框拖选
    // -----------------------------------------------------------------------

    /// 输入区内区的屏幕坐标（`input_geom` 的唯一来源，测试不自己推几何）。
    fn input_inner(a: &App, w: u16, h: u16) -> ratatui::layout::Rect {
        crate::draw::input_geom(a, w, h)
            .expect("前置：尺寸足够渲染")
            .0
    }

    /// 在输入框内按显示列拖选（同一条视觉行）。
    fn drag_input(a: &mut App, w: u16, h: u16, from_col: u16, to_col: u16) {
        let inner = input_inner(a, w, h);
        let y = inner.y;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let x = if kind == MouseEventKind::Down(MouseButton::Left) {
                from_col
            } else {
                to_col
            };
            handle_mouse(mouse_at(kind, inner.x + x, y), a, w, h);
        }
    }

    /// **在输入框里拖选 ⇒ 选中那段文字并复制**。
    ///
    /// 变异：
    /// - `begin_selection` 不调 `begin_input_drag`（退回「只认聊天区」）⇒ 无选区、
    ///   复制断言全红；
    /// - `finish_selection` 不调 `copy_input_selection` ⇒ `pending_clipboard` 红；
    /// - `input_geom` 的 `offset` 不冻结（拖选期间跟着光标滚）⇒ 多行用例的
    ///   行号断言红。
    #[test]
    fn test_drag_selects_input_and_copies() {
        let (w, h) = (120u16, 40u16);
        let mut a = app();
        a.input.insert_str("hello world");
        a.input.cursor = 0;
        a.input.anchor = None;
        a.pending_clipboard = None;

        // 从列 0 拖到列 5（"hello" 之后）。
        drag_input(&mut a, w, h, 0, 5);

        assert_eq!(
            a.input.selection_text(),
            Some("hello"),
            "应选中按下点到松开点之间的文字"
        );
        assert_eq!(
            a.pending_clipboard.as_deref(),
            Some("hello"),
            "松手即复制到剪贴板"
        );
        assert!(
            !a.selection.is_active(),
            "聊天区选区不得被同时建出来（两区坐标空间不同）"
        );
    }

    /// 反向拖（从右往左）也得到同一段 —— 选区按两端点归一化，与方向无关。
    #[test]
    fn test_drag_input_backwards_selects_same_text() {
        let (w, h) = (120u16, 40u16);
        let mut a = app();
        a.input.insert_str("hello world");
        a.input.cursor = 0;
        a.input.anchor = None;

        drag_input(&mut a, w, h, 5, 0);
        assert_eq!(a.input.selection_text(), Some("hello"));
        assert_eq!(a.pending_clipboard.as_deref(), Some("hello"));
    }

    /// 按下但**不拖动**（两端点重合）⇒ 无选区、不写剪贴板。
    ///
    /// 这条防的是「点一下输入框就报『已复制 0 字』」那类噪声。
    #[test]
    fn test_click_input_without_drag_copies_nothing() {
        let (w, h) = (120u16, 40u16);
        let mut a = app();
        a.input.insert_str("hello");
        a.input.cursor = 0;
        a.input.anchor = None;
        a.pending_clipboard = None;

        drag_input(&mut a, w, h, 2, 2);

        assert_eq!(a.input.selection(), None, "两端点重合即无选区");
        assert!(a.pending_clipboard.is_none(), "不得白写一次剪贴板");
    }

    /// **宽字符按显示列命中**：拖到 `你` 的第二列仍算选中 `你`。
    ///
    /// 变异：`index_at` 改成按 char 索引当列用 ⇒ 命中偏到后一个字，断言红。
    #[test]
    fn test_drag_input_hits_wide_chars_by_display_column() {
        let (w, h) = (120u16, 40u16);
        let mut a = app();
        a.input.insert_str("你好世界");
        a.input.cursor = 0;
        a.input.anchor = None;

        // `你` 占显示列 0-1，`好` 占 2-3：拖到列 3 应选中「你好」。
        drag_input(&mut a, w, h, 0, 3);
        assert_eq!(a.input.selection_text(), Some("你好"));
    }

    /// 拖出输入框下边界 ⇒ 钳到内区末行（不丢选区、不 panic）。
    #[test]
    fn test_drag_input_below_bounds_clamps() {
        let (w, h) = (120u16, 40u16);
        let mut a = app();
        a.input.insert_str("hello");
        a.input.cursor = 0;
        a.input.anchor = None;
        let inner = input_inner(&a, w, h);

        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), inner.x, inner.y),
            &mut a,
            w,
            h,
        );
        // 拖到输入区下方很远（状态行之外）。
        handle_mouse(
            mouse_at(MouseEventKind::Drag(MouseButton::Left), inner.x + 5, h - 1),
            &mut a,
            w,
            h,
        );
        handle_mouse(
            mouse_at(MouseEventKind::Up(MouseButton::Left), inner.x + 5, h - 1),
            &mut a,
            w,
            h,
        );
        assert_eq!(
            a.input.selection_text(),
            Some("hello"),
            "拖出下边界应钳到行尾，仍是整段"
        );
    }

    /// **端到端**：鼠标拖选 → 渲染一帧 → 反显落在选中的那几个字上。
    ///
    /// 前面几条用例断言的是「选中了哪些 char」，本用例断言「画出来的就是那几个字」——
    /// 命中映射（`index_at`）与渲染映射（`input_selection_cells`）是两段独立代码，
    /// 各自测通不代表拼起来对。这条把它们钉在一起。
    ///
    /// 变异：让 `begin_input_drag` 的 `col` 少减 `inner.x`（坐标原点错位）⇒ 高亮整体
    /// 偏移一列，列区间断言红。
    #[test]
    fn test_drag_input_highlight_lands_on_selected_glyphs() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::style::Modifier;

        const W: u16 = 60;
        const H: u16 = 20;
        let mut a = app();
        a.input.insert_str("abcdef");
        a.input.cursor = 0;
        a.input.anchor = None;

        // 选 "bcd"：命中列是**左闭右开**（`index_at` 落在该列起第一个 char 之前），
        // 故右端点要给到 4 才能把 `d` 包进来。
        drag_input(&mut a, W, H, 1, 4);
        assert_eq!(a.input.selection_text(), Some("bcd"), "前置：选中 bcd");

        let buf = {
            let backend = TestBackend::new(W, H);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| crate::draw::ui(f, &mut a)).unwrap();
            terminal.backend().buffer().clone()
        };
        let mut cols: Vec<u16> = Vec::new();
        for y in 0..H {
            for x in 0..W {
                if buf[(x, y)].modifier.contains(Modifier::REVERSED) {
                    cols.push(x);
                }
            }
        }
        // 内区左边框占 1 列 ⇒ 缓冲里的 "bcd" 在列 2..=4。
        assert_eq!(cols, vec![2, 3, 4], "高亮应正好盖住 bcd：{cols:?}");
    }

    /// **多行输入 + 视窗滚动时，命中行号要加上冻结的 offset**。
    ///
    /// 输入区最多 [`crate::draw::INPUT_MAX_LINES`] 行（含边框），超出则跟着光标滚。
    /// 拖选期间若 offset 每帧重算，命中映射与画面会同时移动 ⇒ 选区追不上指针。
    ///
    /// 变异：`input_geom` 的 `offset` 不用 `app.input_drag`（退回「永远跟光标滚」）
    /// ⇒ 行号断言红。
    #[test]
    fn test_drag_input_multiline_uses_frozen_offset() {
        let (w, h) = (120u16, 40u16);
        let mut a = app();
        // 8 行 ⇒ 内区装不下（`INPUT_MAX_LINES = 5`），光标在末行 ⇒ offset > 0。
        a.input.insert_str("L0\nL1\nL2\nL3\nL4\nL5\nL6\nL7");
        a.input.anchor = None;

        let (inner, inner_w, offset, inner_h) =
            crate::draw::input_geom(&a, w, h).expect("前置：尺寸足够");
        assert!(offset > 0, "前置：多行应触发滚动（offset={offset}）");
        let _ = inner_w;
        let _ = inner_h;

        // 在**屏幕上可见的第一行**按下 —— 它对应缓冲里的第 `offset` 个视觉行。
        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), inner.x, inner.y),
            &mut a,
            w,
            h,
        );
        // 按下时两端点重合 ⇒ `selection()` 返回 `None`（空选区），故直接读锚点。
        // `L0..L7` 每行 3 个 char（"Lx\n"）⇒ 第 n 行首的 char 索引是 3n。
        assert_eq!(
            a.input.anchor,
            Some(offset * 3),
            "按下的可见行应映射到缓冲的第 {offset} 行（offset={offset}）"
        );

        // **拖动期间光标移到缓冲开头** —— 若 offset 每帧重算，它会从 3 掉回 0，
        // 于是同一个屏幕行会被映射到缓冲第 0 行，选区整段错位。
        // 冻结的 offset 必须让命中映射保持在按下时那一套。
        a.input.cursor = 0;
        let (_, _, offset_after, _) = crate::draw::input_geom(&a, w, h).expect("前置：尺寸足够");
        assert_eq!(
            offset_after, offset,
            "拖选期间 offset 必须冻结，不得随光标移动重算"
        );
        handle_mouse(
            mouse_at(
                MouseEventKind::Drag(MouseButton::Left),
                inner.x + 1,
                inner.y,
            ),
            &mut a,
            w,
            h,
        );
        assert_eq!(
            a.input.anchor,
            Some(offset * 3),
            "锚点不得因拖动期间光标移动而漂移"
        );
    }

    /// 按下聊天区后拖到输入框：**仍在聊天选区里**（分派看按下点，不看拖动点）。
    ///
    /// 这条钉住「两区坐标空间不可混用」：若拖动路径按当前落点重新分派，
    /// 选区会被从聊天区搬到输入框，用户看到的是「拖着拖着选区跑了」。
    #[test]
    fn test_drag_from_chat_into_input_stays_in_chat() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        a.input.insert_str("hello");
        let chat = crate::draw::chat_inner_rect(&a, w, h).expect("前置：尺寸足够");
        let input = input_inner(&a, w, h);

        handle_mouse(
            mouse_at(
                MouseEventKind::Down(MouseButton::Left),
                chat.x + 2,
                chat.y + 2,
            ),
            &mut a,
            w,
            h,
        );
        handle_mouse(
            mouse_at(
                MouseEventKind::Drag(MouseButton::Left),
                input.x + 3,
                input.y,
            ),
            &mut a,
            w,
            h,
        );
        assert!(
            a.selection.is_dragging(),
            "聊天区拖选应仍在进行（未被输入框接管）"
        );
        assert_eq!(a.input.selection(), None, "输入框不应被建出选区");
    }

    #[test]
    fn test_scroll_keys_move_offset_and_toggle_follow() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        assert!(a.follow);

        // 空输入框：`↑` 无处可去 ⇔ 回落成逐行滚动（多行 / 软折行时它先给输入光标）。
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.scroll_offset, 1);
        assert!(!a.follow, "向上滚即脱离跟随");

        // 翻页步长 = **视窗高度 − 1** 行（120×40 下 Chat 内区 34 行 ⇒ 33）。
        // 与视窗相关（不是写死的常数）：窗口越大翻得越多。
        const PAGE: usize = 33;
        handle_key(
            press(KeyCode::PageUp),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 1 + PAGE);

        handle_key(
            press(KeyCode::PageDown),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 1);

        handle_key(press(KeyCode::End), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        handle_key(
            with_mod(KeyCode::End, KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 0);
        assert!(a.follow);
    }

    /// `Ctrl+↓` / `Ctrl+End` 跳到最新内容；`Ctrl+↑` / `Ctrl+Home` 跳到最早内容。
    ///
    /// 这组键与终端无关（`CSI 1;5B` 一类），Mac / Linux 通用 ——
    /// `⌘` 组合到不了应用（终端自己消费），故不绑。
    #[test]
    fn test_ctrl_arrows_and_home_end_jump_to_ends() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        let max = a.compute_max_scroll(120, 40);
        assert!(max > 10, "前置：内容长于一屏");

        // 跳到底部
        handle_key(
            with_mod(KeyCode::Down, KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 0, "Ctrl+↓ ⇒ 跳到底部");
        assert!(a.follow, "Ctrl+↓ ⇒ 恢复贴底");

        // 跳到顶部
        handle_key(
            with_mod(KeyCode::Up, KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, max, "Ctrl+↑ ⇒ 跳到顶部");
        assert!(!a.follow, "跳到顶部 ⇒ 脱离跟随");

        // `Ctrl+End` / `Ctrl+Home` 是同一组动作的别名
        handle_key(
            with_mod(KeyCode::End, KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 0, "Ctrl+End ⇒ 跳到底部");
        assert!(a.follow);

        handle_key(
            with_mod(KeyCode::Home, KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, max, "Ctrl+Home ⇒ 跳到顶部");
        assert!(!a.follow);
    }

    /// `End` 跳到底部；**裸** `Home` 仍归输入光标（行首）—— 两者刻意不对称。
    #[test]
    fn test_end_jumps_to_latest_but_bare_home_stays_in_input() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        a.input.insert_str("abc");
        a.input.cursor_home();
        a.input.cursor_right();
        assert_eq!(a.input.cursor, 1, "前置：光标在中间");

        handle_key(
            press(KeyCode::Home),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, 0, "裸 Home ⇒ 输入行首（不动聊天滚动）");

        handle_key(press(KeyCode::End), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.scroll_offset, 0, "End ⇒ 跳到最新消息");
        assert!(a.follow);
    }

    #[test]
    fn test_scroll_clamps_at_max() {
        let ch = channels();
        let mut a = app();
        a.transcript.push(TranscriptLine::User("only one".into()));
        // 内容远少于一屏：max scroll = 0，滚动是 no-op
        handle_key(
            press(KeyCode::PageUp),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 0);
    }

    #[test]
    fn test_paste_inserts_multiline_at_once() {
        let ch = channels();
        let mut a = app();
        assert_eq!(input_height(&a, 120), 3, "空输入：1 行内容 + 2 边框");
        handle_event(
            Event::Paste("line1\nline2\nline3".into()),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "line1\nline2\nline3");
        assert_eq!(a.input.lines(), 3);
        assert!(!a.is_turning, "粘贴不得被当提交");
        assert_eq!(input_height(&a, 120), 5, "粘贴 3 行 → 输入区撑高到 5");
        assert_eq!(a.input.cursor, a.input.text.chars().count(), "光标在末尾");
    }

    // -----------------------------------------------------------------------
    // 输入光标键（T9）
    // -----------------------------------------------------------------------

    /// `Left`/`Right` 经 `handle_key` 落到输入缓冲（不是聊天滚动）。
    #[test]
    fn test_left_right_move_input_cursor_not_scroll() {
        let ch = channels();
        let mut a = app();
        a.transcript.push(TranscriptLine::User("x".into()));
        a.input.insert_str("中文");
        assert_eq!(a.input.cursor, 2);

        handle_key(
            press(KeyCode::Left),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, 1, "左移一个 char");
        assert_eq!(a.scroll_offset, 0, "左右键不动聊天滚动");
        assert!(a.follow, "左右键不脱离跟随");

        handle_key(
            press(KeyCode::Right),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, 2, "右移回来");

        // 边界：行首左移 / 行尾右移都是 no-op
        a.input.cursor = 0;
        handle_key(
            press(KeyCode::Left),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, 0);
        a.input.cursor = a.input.text.chars().count();
        handle_key(
            press(KeyCode::Right),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, a.input.text.chars().count());
    }

    /// Ctrl/⌥ + 左右 = **按词**移动；Ctrl-A / Ctrl-E = 输入行首 / 行尾。
    ///
    /// **变异**：把 `Left`/`Right` 的 `if ctrl || alt` 守卫删掉（回到只看键码）
    /// ⇒ 下面的按词断言全变红（光标只在原地动一个 char）。
    #[test]
    fn test_word_and_line_motion_keys() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("foo bar");
        assert_eq!(a.input.cursor, 7, "insert_str 后光标在末尾");

        // 按词左移的三个来源：⌥← / Ctrl+← / ⌥b（Terminal.app 把 ⌥← 发成 `ESC b`）。
        // 每个来源都从同一位置起步 —— 「按词移动」不幂等（已在词首时会走到上一个词）。
        for key in [
            KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT),
        ] {
            a.input.cursor = 7;
            handle_key(key, &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
            assert_eq!(a.input.cursor, 4, "按词左移：越过 bar，停在空格之后");
        }
        // 按词右移：⌥→ / Ctrl+→ / ⌥f
        for key in [
            KeyEvent::new(KeyCode::Right, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT),
        ] {
            a.input.cursor = 4;
            handle_key(key, &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
            assert_eq!(a.input.cursor, 7, "按词右移：越过 bar 到行尾");
        }

        // Ctrl-E：行尾。**行首不再是 Ctrl-A**（它已让给全选），走 `Home`。
        a.input.cursor = 2;
        handle_key(
            with_mod(KeyCode::Char('e'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, 7, "Ctrl-E 到行尾");
        key(&mut a, &ch, KeyCode::Home);
        assert_eq!(a.input.cursor, 0, "Home 到行首");
        assert_eq!(a.input.text, "foo bar", "移动不修改文本");

        // `End` 的语义**变了**：裸 `End` 归输入行尾（与 `Home` 对称），
        // 「回到最新消息」走 `Ctrl+End` / `Ctrl+↓`。
        a.follow = false;
        a.scroll_offset = 5;
        handle_key(press(KeyCode::End), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.cursor, 7, "裸 End = 输入行尾");
        assert_eq!(a.scroll_offset, 5, "裸 End 不再回聊天底部");
        handle_key(
            with_mod(KeyCode::End, KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 0, "Ctrl+End 回聊天底部");
        assert!(a.follow);
    }

    /// 多行输入下 `Home` / `End` / `Ctrl-E` 只到**本行**首尾（与
    /// `cursor_home`/`cursor_end` 同语义，不是缓冲首尾）。
    #[test]
    fn test_home_end_are_line_scoped_in_multiline_input() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("aa\nbbbb\ncc");
        a.input.cursor = 9; // 第三行「cc」的第二个字符之后

        key(&mut a, &ch, KeyCode::Home);
        assert_eq!(a.input.cursor, 8, "Home 到本行行首，不是缓冲开头");

        handle_key(
            with_mod(KeyCode::Char('e'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, 10, "Ctrl-E 到本行行尾（末行即缓冲末尾）");
    }

    /// `Delete` 删光标**后**一个 char。
    #[test]
    fn test_delete_key_deletes_forward() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("中文");
        a.input.cursor = 0;

        handle_key(
            press(KeyCode::Delete),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "文", "删掉光标后的「中」");
        assert_eq!(a.input.cursor, 0);

        handle_key(
            press(KeyCode::Delete),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "", "再删一个");
        handle_key(
            press(KeyCode::Delete),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "", "末尾 Delete 是 no-op");
    }

    /// `Home` 移到**输入行首**，`End` 到**输入行尾**；聊天导航走带 `Ctrl` 的那一组。
    #[test]
    fn test_home_and_end_are_input_line_scoped() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        a.input.insert_str("ab\ncd");
        assert_eq!(a.input.cursor, 5);

        // Home：输入行首（第 2 行行首 = 3），聊天滚动纹丝不动
        handle_key(
            press(KeyCode::Home),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, 3, "Home = 输入当前行行首");
        assert_eq!(a.scroll_offset, 0);
        assert!(a.follow);

        // End：输入行尾（与 Home 对称）—— 这是本轮的反转点。聊天导航改用 Ctrl+End。
        a.follow = false;
        a.scroll_offset = 7;
        handle_key(press(KeyCode::End), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.cursor, 5, "End = 输入当前行行尾");
        assert_eq!(a.scroll_offset, 7, "End 不滚聊天");
    }

    /// `Ctrl+End` / `Ctrl+↓` 才是「跳回最新」；裸 `End` 现在归**输入行尾**。
    #[test]
    fn test_ctrl_end_scrolls_while_bare_end_is_input_line_end() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        a.input.insert_str("ab\ncd");
        a.input.cursor = 3;

        a.follow = false;
        a.scroll_offset = 7;
        handle_key(
            with_mod(KeyCode::End, KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 0, "Ctrl+End = 跳回最新");
        assert_eq!(a.input.cursor, 3, "Ctrl+End 不动输入光标");

        a.follow = false;
        a.scroll_offset = 7;
        handle_key(press(KeyCode::End), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.cursor, 5, "裸 End = 输入当前行行尾");
        assert_eq!(a.scroll_offset, 7, "裸 End 不滚聊天");
    }

    /// 多行输入：光标上下移动**不属于**输入（那是聊天滚动/历史），
    /// 因此输入区只能靠 Home/Left 回到行首 —— 行为必须自洽。
    ///
    /// 本用例的历史为空，故 `↑` 回落成滚动，输入框不受影响。
    #[test]
    fn test_up_down_do_not_touch_input_cursor() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        a.input.insert_str("ab\ncd");
        let before = a.input.cursor;

        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        handle_key(
            press(KeyCode::Down),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, before, "上下键不动输入光标");
    }

    /// `↑` / `↓` **取历史**：输入框空时 `↑` 拿回上一条提交，`↓` 一路上回到
    /// 「进入浏览前的草稿」并退出浏览态；之后上下键又回到聊天滚动。
    ///
    /// 变异：① `prev` 的 `None` 分支不存草稿 ⇒ 草稿断言红；
    /// ② 去掉 `next()` 的草稿还原 ⇒ 草稿断言红；③ `record` 不退出浏览态 ⇒ 重取断言红。
    #[test]
    fn test_up_down_recall_submitted_history_then_restore_draft() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }

        // 提交两条（回车路径）。第二条提交后输入框为空。
        for text in ["第一条", "第二条"] {
            a.input.insert_str(text);
            handle_key(
                press(KeyCode::Enter),
                &mut a,
                &ch.req_tx,
                &ch.bnd_tx,
                120,
                40,
            );
            a.is_turning = false; // 本用例只关心历史，不模拟回合结束事件
        }
        assert!(a.input.text.is_empty());
        assert_eq!(a.scroll_offset, 0);

        // 输入框空 ⇒ ↑ 取最新一条，**不滚聊天**。
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "第二条");
        assert_eq!(a.input.cursor, 3, "光标到末尾");
        assert_eq!(a.scroll_offset, 0, "取历史不带动聊天");

        // 继续 ↑ ⇒ 更旧一条（输入框此刻非空，照样归历史）。
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "第一条");
        // 到头部再 ↑：停在原地，仍不滚动。
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "第一条");
        assert_eq!(a.scroll_offset, 0);

        // ↓ 往新翻：回到「第二条」，再 ↓ 越过最新 ⇒ 退出浏览态、输入框清回草稿。
        handle_key(
            press(KeyCode::Down),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "第二条");
        handle_key(
            press(KeyCode::Down),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.input.text.is_empty(), "草稿是空串 ⇒ 回到空输入框");
        assert!(!a.history.is_browsing());

        // 退出浏览态后 ↓ 又归聊天滚动。
        handle_key(
            press(KeyCode::Down),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 0, "已在底部，↓ 不再往下");
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "第二条", "历史非空 ⇒ ↑ 又取历史（先于滚动）");
    }

    /// 输入框里有字时 `↑` **照样取历史**（readline 语义）：首次按下先把输入框现有
    /// 内容存成草稿，`↓` 越过最新一条即把它还回来。
    ///
    /// 变异：恢复「输入框非空则 `↑` 只滚聊天」的闸门 ⇒ 前两条断言红
    /// （输入框仍是「正在写」、`scroll_offset` 变成 1）。
    #[test]
    fn test_up_recalls_history_even_when_input_has_text() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        a.input.insert_str("正在写");
        a.history.record("旧的一次提交");

        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "旧的一次提交", "输入框有字也取历史");
        assert_eq!(a.input.cursor, 6, "回填后光标落到末尾");
        assert_eq!(a.scroll_offset, 0, "取历史不带动聊天");
        assert!(a.history.is_browsing());

        handle_key(
            press(KeyCode::Down),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.text, "正在写", "越过最新一条 ⇒ 还原草稿");
        assert_eq!(a.input.cursor, 3);
        assert!(!a.history.is_browsing(), "还原草稿同时退出浏览态");
        assert_eq!(a.scroll_offset, 0, "还原草稿那一下不再多滚一次");
    }

    #[test]
    fn test_page_up_down_still_scroll_when_history_takes_arrows() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        a.history.record("旧的一次提交");
        assert_eq!(a.scroll_offset, 0);

        handle_key(
            press(KeyCode::PageUp),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.scroll_offset > 0, "PageUp 仍归聊天滚动");
        assert!(!a.follow, "向上滚即脱离跟随");
        assert!(a.input.text.is_empty(), "PageUp 不碰输入框");
        assert!(!a.history.is_browsing(), "PageUp 不进入浏览态");

        handle_key(
            press(KeyCode::PageDown),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.scroll_offset, 0, "PageDown 回到贴底");
        assert!(a.follow);
    }

    /// 历史为空时 `↑` 仍是聊天滚动（新会话、什么都没发过的场景）。
    #[test]
    fn test_up_scrolls_when_history_empty() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        assert!(a.history.is_empty());
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.scroll_offset, 1);
        assert!(a.input.text.is_empty());
    }

    /// Esc 清空输入框时**必须退出浏览态** —— 否则游标停在半路上，下一次 `↑`
    /// 会接着往更旧走，而不是从最新一条重新开始。
    ///
    /// 变异：删掉 Esc idle 分支里的 `reset_nav()` ⇒ 最后一条断言红（拿到 "one"）。
    #[test]
    fn test_esc_clearing_input_leaves_history_browsing() {
        let ch = channels();
        let mut a = app();
        for t in ["one", "two", "three"] {
            a.history.record(t);
        }

        // 输入框空着 ⇒ ↑ 从最新一条开始，连按往旧走。
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "three");
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "two");
        assert!(a.history.is_browsing());

        // Esc 清空 ⇒ 同时退出浏览态。
        handle_key(press(KeyCode::Esc), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert!(a.input.text.is_empty());
        assert!(!a.history.is_browsing(), "Esc 清空后不得再处于浏览态");

        // 再按 ↑：必须从**最新**一条重新开始，而不是接着往旧走。
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "three", "Esc 后 ↑ 应回到最新一条");
    }

    /// 空白提交也清空了输入框 ⇒ 同样要退出浏览态（`record` 不会被调用）。
    ///
    /// 变异：删掉 `submit` 空白分支里的 `reset_nav()` ⇒ 最后一条断言红。
    #[test]
    fn test_blank_submit_leaves_history_browsing() {
        let ch = channels();
        let mut a = app();
        for t in ["one", "two"] {
            a.history.record(t);
        }

        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "two");
        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "one");
        assert!(a.history.is_browsing());

        // 改成空白再提交：不产请求，但要退出浏览态。
        a.input.clear();
        a.input.insert_str("   ");
        handle_key(
            press(KeyCode::Enter),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.input.text.is_empty());
        assert!(ch.next_request().is_none(), "空白不提交");
        assert!(!a.history.is_browsing(), "空白提交后不得再处于浏览态");

        handle_key(press(KeyCode::Up), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.text, "two", "空白提交后 ↑ 应回到最新一条");
    }

    #[test]
    fn test_end_then_left_keeps_input_cursor_semantics() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("xy");
        handle_key(press(KeyCode::End), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.cursor, 2, "End 不重置输入光标");
        handle_key(
            press(KeyCode::Left),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, 1);
    }

    #[test]
    fn test_release_events_ignored() {
        let ch = channels();
        let mut a = app();
        let mut key = press(KeyCode::Enter);
        key.kind = KeyEventKind::Release;
        a.input.insert_str("x");
        handle_key(key, &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert!(!a.is_turning, "Release 不触发提交");
        assert!(ch.next_request().is_none());
    }

    // -----------------------------------------------------------------------
    // 补全浮层（T10 / T11）
    // -----------------------------------------------------------------------

    fn key(a: &mut App, ch: &TestChannels, code: KeyCode) {
        handle_key(press(code), a, &ch.req_tx, &ch.bnd_tx, 120, 40);
    }

    #[test]
    fn test_tab_opens_completion_for_slash_input() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/mo");
        key(&mut a, &ch, KeyCode::Tab);

        let state = a.completion.as_ref().expect("Tab 必须开浮层");
        assert_eq!(state.items.len(), 1, "只有 /model 命中");
        assert_eq!(state.items[0].replacement, "/model ");
        assert_eq!(state.selected, 0);
        assert!(ch.next_request().is_none(), "开浮层不发请求");
    }

    /// Tab 在**不该开**的两种情况下必须安静（非 `/` 开头、无命中）。
    #[test]
    fn test_tab_is_noop_without_slash_or_without_match() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("hello");
        key(&mut a, &ch, KeyCode::Tab);
        assert!(a.completion.is_none(), "普通输入不补全");

        a.input.clear();
        a.input.insert_str("/zzz");
        key(&mut a, &ch, KeyCode::Tab);
        assert!(a.completion.is_none(), "无命中不开空浮层");
        assert_eq!(a.input.text, "/zzz", "Tab 不改输入内容");
    }

    #[test]
    fn test_completion_arrows_move_highlight_and_wrap() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/");
        key(&mut a, &ch, KeyCode::Tab);
        let n = a.completion.as_ref().unwrap().items.len();

        key(&mut a, &ch, KeyCode::Down);
        assert_eq!(a.completion.as_ref().unwrap().selected, 1);
        key(&mut a, &ch, KeyCode::Up);
        assert_eq!(a.completion.as_ref().unwrap().selected, 0);
        key(&mut a, &ch, KeyCode::Up);
        assert_eq!(a.completion.as_ref().unwrap().selected, n - 1, "到头回卷");
    }

    /// 浮层里的 `Up`/`Down` **不得**穿透去滚聊天（设计 §2.4：焦点在浮层）。
    #[test]
    fn test_completion_arrows_do_not_scroll_chat() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        a.input.insert_str("/");
        key(&mut a, &ch, KeyCode::Tab);
        key(&mut a, &ch, KeyCode::Up);
        assert_eq!(a.scroll_offset, 0, "上下键被浮层吃掉，聊天不动");
        assert!(a.follow);
    }

    /// Tab/Enter 都「接受当前项」：填入 `/{name} ` 并关闭浮层，**绝不提交**。
    #[test]
    fn test_completion_enter_and_tab_fill_replacement_without_submitting() {
        for accept in [KeyCode::Tab, KeyCode::Enter] {
            let ch = channels();
            let mut a = app();
            a.input.insert_str("/mo");
            key(&mut a, &ch, KeyCode::Tab);
            key(&mut a, &ch, accept);

            assert_eq!(a.input.text, "/model ", "{accept:?} 填入 replacement");
            assert_eq!(a.input.cursor, 7, "光标到填入文本末尾");
            assert!(a.completion.is_none(), "{accept:?} 填完即关浮层");
            assert!(!a.is_turning, "填入不是提交");
            assert!(ch.next_request().is_none());
        }
    }

    /// 移动高亮后填入的必须是**高亮那一项**（不是第 0 项）。
    ///
    /// 按名字断言而不是「按两下到 status」：命令表会增删条目，写死下标会让
    /// 「表里插一条」变成一个无关测试变红的理由。
    #[test]
    fn test_completion_fills_the_highlighted_item() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/");
        key(&mut a, &ch, KeyCode::Tab);
        let items = a.completion.as_ref().expect("应开浮层").items.clone();
        let target = items
            .iter()
            .position(|i| i.replacement == "/status ")
            .expect("命令表里应有 /status");
        assert!(target > 0, "前置：/status 不是第 0 项");
        for _ in 0..target {
            key(&mut a, &ch, KeyCode::Down);
        }
        assert_eq!(a.completion.as_ref().unwrap().selected, target);
        key(&mut a, &ch, KeyCode::Enter);
        assert_eq!(a.input.text, "/status ");
    }

    /// 回归：先把正文敲好、再跳到行首补命令前缀，**接受补全不得吃掉正文**。
    ///
    /// 用户的正文既是 skill 的参数（`/commit 看看代码`），也可能只是命令后的任意
    /// 文本。补全只该替换**开头那个命令词**，其余原样保留。
    ///
    /// 变异：把接受分支改回整段覆写（`app.input.text = replacement`）⇒ 正文丢失，
    /// 本测试变红。
    #[test]
    fn test_completion_accept_keeps_text_after_command() {
        let ch = channels();
        let mut a = app();
        // 先敲正文
        a.input.insert_str("看看代码");
        // 跳到行首补 skill 前缀 + 空格（光标停在「前缀 + 空格」之后、正文之前）
        a.input.cursor = 0;
        a.input.insert_str("/comm ");
        assert_eq!(a.input.text, "/comm 看看代码");
        assert_eq!(a.input.cursor, 6);

        key(&mut a, &ch, KeyCode::Tab);
        assert!(a.completion.is_some(), "skill 前缀命中即开浮层");
        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(a.input.text, "/commit 看看代码", "正文必须原样保留");
        assert_eq!(a.input.cursor, 8, "光标停在命令词与正文之间");
        assert!(a.completion.is_none(), "接受后关浮层");
        assert!(!a.is_turning, "接受补全不是提交");
        assert!(ch.next_request().is_none());
    }

    #[test]
    fn test_completion_esc_closes_and_keeps_input() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/mo");
        key(&mut a, &ch, KeyCode::Tab);
        key(&mut a, &ch, KeyCode::Esc);
        assert!(a.completion.is_none(), "Esc 关浮层");
        assert_eq!(a.input.text, "/mo", "输入内容原样保留（Esc 不吞键入）");
        assert!(ch.next_request().is_none());
    }

    /// **其他键只关浮层、不吞键**：这一下必须继续按正常键处理（进输入框）。
    ///
    /// 变异：让 `_` 分支也 `return true`（吞掉按键）→ 本测试变红。
    #[test]
    fn test_completion_other_key_closes_overlay_and_still_types() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/");
        key(&mut a, &ch, KeyCode::Tab);
        key(&mut a, &ch, KeyCode::Char('x'));

        assert!(a.completion.is_none(), "其他键关闭浮层");
        assert_eq!(a.input.text, "/x", "这一下仍然进了输入框（没被吞）");
    }

    // -----------------------------------------------------------------------
    // 命令分发（T10 / T11）
    // -----------------------------------------------------------------------

    /// `/help` 等本地动作：push 一条 System，**一个字节都不发给 app**。
    #[test]
    fn test_local_commands_write_transcript_and_send_nothing() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/help");
        key(&mut a, &ch, KeyCode::Enter);

        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s.contains("可用命令")),
            "{:?}",
            a.transcript
        );
        assert!(!a.is_turning, "本地命令不进 turn 态");
        assert_eq!(a.suppress_user_echo, 0, "本地命令没有消息要抑制回显");
        assert!(ch.next_request().is_none());
        assert!(a.input.text.is_empty(), "提交后清空输入框");
    }

    #[test]
    fn test_quit_command_sets_should_quit() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/quit");
        key(&mut a, &ch, KeyCode::Enter);
        assert!(a.should_quit);
        assert!(ch.next_request().is_none());
    }

    /// `/model gpt-4o` → 直发 `SetModel`（**不进浮层**）。
    #[test]
    fn test_model_with_argument_sends_set_model() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/model gpt-4o");
        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(
            ch.next_request().unwrap(),
            Request::SetModel {
                model: "gpt-4o".into(),
                provider: None,
            }
        );
        assert!(a.pending_prompt.is_none(), "有参不走浮层");
        assert!(!a.is_turning, "命令不是回合");
        assert!(a.transcript.is_empty(), "命令不改 transcript");
    }

    /// `/model` 无参 → **记下意图交给 run.rs**，此刻不发任何请求。
    #[test]
    fn test_model_without_argument_defers_to_modal_prompt() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/model");
        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(
            a.pending_prompt,
            Some(crate::commands::PromptKind::PickModel)
        );
        assert!(ch.next_request().is_none(), "浮层结果出来前不发请求");
        assert!(a.input.text.is_empty());
    }

    #[test]
    fn test_login_defers_to_modal_prompt() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/login");
        key(&mut a, &ch, KeyCode::Enter);
        assert_eq!(a.pending_prompt, Some(crate::commands::PromptKind::Login));
        assert!(ch.next_request().is_none());
    }

    /// `/skills` 无参 → **记下意图交给 run.rs**（开选择器），此刻不发任何请求。
    /// 选中后是**回填输入框**而非发 `Request` —— 故这条路径上永远不该有请求。
    #[test]
    fn test_skills_defers_to_modal_prompt_without_request() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/skills");
        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(
            a.pending_prompt,
            Some(crate::commands::PromptKind::PickSkill)
        );
        assert!(ch.next_request().is_none(), "浮层结果出来前不发请求");
        assert!(a.input.text.is_empty());
    }

    /// `/logout` `/new` `/compact` `/export` 直发对应变体。
    /// `/export` 无参必须发 `path: None`（**默认落点由 app 侧决定**，
    /// TUI 不替 app 猜路径）。
    #[test]
    fn test_direct_request_commands_send_expected_variants() {
        for (input, expected) in [
            ("/logout", Request::Logout),
            ("/new", Request::NewSession),
            ("/compact", Request::Compact),
            ("/export", Request::Export { path: None }),
            (
                "/export a.jsonl",
                Request::Export {
                    path: Some(std::path::PathBuf::from("a.jsonl")),
                },
            ),
        ] {
            let ch = channels();
            let mut a = app();
            a.input.insert_str(input);
            key(&mut a, &ch, KeyCode::Enter);
            assert_eq!(ch.next_request().unwrap(), expected, "输入 `{input}`");
            assert!(a.pending_prompt.is_none());
        }
    }

    /// [`Action::Abort`] 是**保留**变体：`parse` 目前不产出它（Ctrl-C/Esc 在
    /// `handle_key` 里直接投 `Boundary::Abort`），但「命令层可请求中止」这条
    /// 路径必须仍然通畅。这里**直接构造**该动作，断言分派确实投出
    /// `Boundary::Abort` —— 让它即使没有生产者也不再是死代码。
    ///
    /// 变异：把 `Action::Abort` 分支改成 `{}`（吞掉）→ 本测试变红。
    #[test]
    fn test_abort_action_still_routes_to_boundary() {
        let ch = channels();
        let mut a = app();
        dispatch(&mut a, &ch.req_tx, &ch.bnd_tx, Action::Abort);

        assert_eq!(ch.next_boundary().unwrap(), Boundary::Abort);
        assert!(ch.next_request().is_none(), "Abort 不发 Request");
        assert!(!a.should_quit, "Abort 是取消，不是退出");
        assert!(a.transcript.is_empty(), "Abort 不动 transcript");
    }

    /// `/theme nord`：本地立即生效（`App.theme` 改掉）+ 恰好一条 `Request::SetTheme`
    /// （单向同步给 app 落盘）。无参 `/theme` 则**不发请求**，只留浮层意图。
    ///
    /// 变异：删 `if let Some(kind) = theme` 整块 ⇒ 第一条断言变红；把载荷改成
    /// `kind.label()`（如 `"Nord"`）⇒ 名字断言变红（协议只收 kebab-case）。
    #[test]
    fn test_theme_command_applies_locally_and_syncs_once() {
        use crate::theme::ThemeKind;

        let ch = channels();
        let mut a = app();
        assert_eq!(a.theme, ThemeKind::default(), "初始为主题默认值");
        a.input.insert_str("/theme nord");
        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(a.theme, ThemeKind::Nord, "本地立即生效");
        assert_eq!(
            ch.next_request().unwrap(),
            Request::SetTheme {
                theme: "nord".into()
            },
            "本地生效后回传一份给 app 落盘"
        );
        assert!(ch.next_request().is_none(), "只回传一条 SetTheme");
        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s == "theme: nord"),
            "{:?}",
            a.transcript
        );

        // 无参：走实时预览浮层（run.rs 处理），这里只留意图，**不发请求**。
        a.input.insert_str("/theme");
        key(&mut a, &ch, KeyCode::Enter);
        assert_eq!(
            a.pending_prompt,
            Some(crate::commands::PromptKind::PickTheme)
        );
        assert!(ch.next_request().is_none(), "开浮层不发请求");
        assert_eq!(
            a.theme,
            ThemeKind::Nord,
            "开浮层不改主题（预览由 run.rs 做）"
        );
    }

    /// `/theme NORD`（大小写）与 `/theme gruvbox_dark`（下划线）同步的都是
    /// **规范 kebab-case 名** —— 协议层不做归一，归一只能发生在这一层。
    ///
    /// 变异：直接把用户输入原文当载荷发出去 ⇒ 本用例变红（`state.json` 会存下
    /// `NORD` / `gruvbox_dark`，下次启动解析反而依赖 `from_str` 的宽容度）。
    #[test]
    fn test_theme_command_syncs_normalized_name() {
        for (input, expected) in [
            ("/theme NORD", "nord"),
            ("/theme gruvbox_dark", "gruvbox-dark"),
        ] {
            let ch = channels();
            let mut a = app();
            a.input.insert_str(input);
            key(&mut a, &ch, KeyCode::Enter);
            assert_eq!(
                ch.next_request().unwrap(),
                Request::SetTheme {
                    theme: expected.into()
                },
                "输入 `{input}` 应归一为 {expected}"
            );
        }
    }

    /// `/thinking on` 当场改状态（本地动作），并把改写后的真值经
    /// `SetThinking` **单向**同步给 app —— 只发这一条，不发别的请求。
    #[test]
    fn test_thinking_command_toggles_local_state() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/thinking on");
        key(&mut a, &ch, KeyCode::Enter);
        assert!(a.thinking_visible);
        assert_eq!(
            ch.next_request().unwrap(),
            Request::SetThinking { visible: true },
            "本地立即生效后回传一份给 app"
        );
        assert!(ch.next_request().is_none(), "只回传一条 SetThinking");

        a.input.insert_str("/thinking");
        key(&mut a, &ch, KeyCode::Enter);
        assert!(!a.thinking_visible, "无参 = toggle");
        assert_eq!(
            ch.next_request().unwrap(),
            Request::SetThinking { visible: false }
        );
        assert!(ch.next_request().is_none());
    }

    /// `/effort <level>` → 直发 `SetEffort`；`default` → `effort: None`。
    /// **不进 transcript**（档位真值由 app 侧快照推回来，命令本身没有本地回显）。
    ///
    /// 变异：把 `/effort` 接进 `/thinking` 那条「本地写一行 + 镜像请求」的路径
    /// ⇒ 下面的 `transcript.is_empty` 与「只发一条」断言变红。
    #[test]
    fn test_effort_with_argument_sends_set_effort_only() {
        for (input, expected) in [
            (
                "/effort high",
                Request::SetEffort {
                    effort: Some(EffortLevel::High),
                },
            ),
            ("/effort default", Request::SetEffort { effort: None }),
        ] {
            let ch = channels();
            let mut a = app();
            a.input.insert_str(input);
            key(&mut a, &ch, KeyCode::Enter);

            assert_eq!(ch.next_request().unwrap(), expected, "输入 `{input}`");
            assert!(ch.next_request().is_none(), "只发一条 SetEffort：`{input}`");
            assert!(a.transcript.is_empty(), "命令不改 transcript：`{input}`");
            assert!(!a.is_turning, "命令不是回合：`{input}`");
            assert!(a.pending_prompt.is_none(), "`{input}` 不走浮层");
        }
    }

    /// 无参 `/effort` 是**纯本地**动作：恰好一条 System 行（当前档位 + 用法），
    /// 一个请求都不发。
    ///
    /// 变异：让 `Action::Local` 下也替 `Effort` 镜像一条 Request ⇒ 本测试变红。
    #[test]
    fn test_bare_effort_writes_one_local_line_and_sends_nothing() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/effort");
        key(&mut a, &ch, KeyCode::Enter);

        assert_eq!(a.transcript.len(), 1, "只写一条：{:?}", a.transcript);
        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s.starts_with("effort: default")),
            "{:?}",
            a.transcript
        );
        assert!(ch.next_request().is_none(), "无参 /effort 不发任何请求");
        assert!(!a.is_turning);
    }

    /// 未知命令：本地提示 + **不发请求** + 不误当普通消息提交。
    #[test]
    fn test_unknown_command_is_hinted_not_submitted() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/nope");
        key(&mut a, &ch, KeyCode::Enter);

        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s.contains("未知命令：/nope")),
            "{:?}",
            a.transcript
        );
        assert!(!a.is_turning);
        assert!(ch.next_request().is_none(), "未知命令绝不发给模型");
    }

    // -----------------------------------------------------------------------
    // skill 通路（`/skill-name` → 原文直发 app，展开归 app 侧）
    // -----------------------------------------------------------------------

    /// 命中 skill ⇒ **原文（含参数）**作为 `Request::Prompt` 发出，回显的也是原文。
    ///
    /// 变异：`submit` 改回 `commands::parse(&text)`（不传 skills）⇒ 本测试变红
    /// （会退化成「未知命令」本地提示，一个请求都不发）。
    #[test]
    fn test_skill_name_submits_original_text_as_prompt() {
        let ch = channels();
        let mut a = app(); // `for_test` 视图带 commit / review 两条 skill
        a.input.insert_str("/commit 帮我写一条");
        key(&mut a, &ch, KeyCode::Enter);

        match ch.next_request().expect("skill 命中应发 Prompt") {
            Request::Prompt(msg) => assert!(
                matches!(&msg.content[0], ContentBlock::Text { text } if text == "/commit 帮我写一条"),
                "{msg:?}"
            ),
            other => panic!("expected Prompt, got {other:?}"),
        }
        assert!(a.is_turning, "skill 调用是一个回合");
        assert!(
            matches!(&a.transcript[0], TranscriptLine::User(s) if s == "/commit 帮我写一条"),
            "transcript 回显原文（展开在 app 侧）：{:?}",
            a.transcript
        );
    }

    /// **内置命令 > skill 穿过整个事件层**：视图里塞一条同名 skill，`/status` 仍走本地。
    ///
    /// 变异：把 skill 判定提到内置表之前 ⇒ 本测试变红（`/status` 会被当 skill 发出去）。
    #[test]
    fn test_builtin_still_wins_when_view_has_same_named_skill() {
        let ch = channels();
        let mut a = app();
        a.view.skills.push(SkillEntry {
            command: "status".into(),
            label: "Fake Status".into(),
            description: "想遮蔽 /status".into(),
        });
        a.input.insert_str("/status");
        key(&mut a, &ch, KeyCode::Enter);

        assert!(ch.next_request().is_none(), "内置命令不得被 skill 顶掉");
        assert!(!a.is_turning);
        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s.contains("provider")),
            "{:?}",
            a.transcript
        );
    }

    /// Tab 补全的候选含 skill（生产接线是 `open_with_skills`）。
    ///
    /// 变异：把 Tab 分支改回 `completion::open(..)` ⇒ 浮层开不出来 → 本测试变红。
    #[test]
    fn test_tab_completion_includes_skills() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("/comm"); // 内置表里没有 /comm* —— 只有 skill `commit` 命中
        key(&mut a, &ch, KeyCode::Tab);

        let state = a.completion.as_ref().expect("skill 命中即开浮层");
        assert_eq!(state.items.len(), 1, "{:?}", state.items);
        assert_eq!(state.items[0].replacement, "/commit ");
        assert!(ch.next_request().is_none(), "开浮层不发请求");
    }

    // -----------------------------------------------------------------------
    // 输入框选区与按视觉行移动（Ctrl+A 全选 → 退格清空；Shift+方向 扩选）
    // -----------------------------------------------------------------------

    /// **用户报的需求**：一个键选中全部输入，然后一下删掉。
    ///
    /// 变异：把 `Char('a')` 那一支改回 `cursor_home()` ⇒ 全选不会发生 ⇒ 退格只删一个字 ⇒ 红。
    #[test]
    fn test_ctrl_a_then_backspace_clears_input() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("一段很长的草稿\n还有第二行");

        handle_key(
            with_mod(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.input.selection().is_some(), "Ctrl+A 应建立选区");
        assert_eq!(a.input.cursor, a.input.text.chars().count());

        key(&mut a, &ch, KeyCode::Backspace);
        assert!(a.input.text.is_empty(), "一下退格清空全部输入");
        assert_eq!(a.input.cursor, 0);
        assert_eq!(a.input.anchor, None, "选区被消费掉");
        assert!(ch.next_request().is_none(), "编辑不发请求");
    }

    /// 能区分修饰键的终端会发 `Ctrl+Shift+A` —— 它**也是**全选（压不成裸键时
    /// 退化成的就是 `Ctrl+A`，两者同义，不丢行为）。
    #[test]
    fn test_ctrl_shift_a_is_also_select_all() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("aa\nbb");

        handle_key(
            with_mod(
                KeyCode::Char('a'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.selection(), Some((0, 5)), "整段选中");
    }

    /// 行首 / 行尾由 `Home` / `End` 与 `Ctrl+E` 承担（`Ctrl+A` 已让给全选）。
    #[test]
    fn test_home_end_and_ctrl_e_move_within_line() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("aa\nbb");

        key(&mut a, &ch, KeyCode::End);
        assert_eq!(a.input.cursor, 5, "End = 末行行尾");
        key(&mut a, &ch, KeyCode::Home);
        assert_eq!(a.input.cursor, 3, "Home = 本行行首");
        handle_key(
            with_mod(KeyCode::Char('e'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.cursor, 5, "Ctrl+E 与 End 同义");
        assert_eq!(a.input.anchor, None, "移动不建选区");
    }

    /// `Ctrl+V` 只**置位读请求**，不碰输入框也不碰终端 —— 读剪贴板在 `run.rs` 那一侧。
    ///
    /// 变异：把那一支写成 `insert_str` / 直接返回而不置位 ⇒ 红（`pending_paste` 为假）。
    #[test]
    fn test_ctrl_v_requests_paste_without_touching_input() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("草稿");

        handle_key(
            with_mod(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.pending_paste, "必须置位读请求");
        assert_eq!(a.input.text, "草稿", "事件层不自己插内容");
        assert!(a.pending_clipboard.is_none(), "读不是写");
        assert!(!a.should_quit && !a.abort_requested, "粘贴与退出/取消无关");
    }

    /// `Shift+←` 扩选，`Shift+→` 缩回去，端点重合即无选区。
    #[test]
    fn test_shift_arrows_extend_then_collapse() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("abcdef");

        let shift_left = || KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT);
        handle_key(shift_left(), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        handle_key(shift_left(), &mut a, &ch.req_tx, &ch.bnd_tx, 120, 40);
        assert_eq!(a.input.selection(), Some((4, 6)), "左移两次选中最后两个字");

        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.selection(), Some((5, 6)));
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.input.selection(), None, "端点重合 ⇒ 折叠成无选区");
        // `settle()` 不只是「让 `selection()` 返回 None」：它把 `anchor` 本身清掉。
        // 留着 `Some(cursor)` 也能被 `selection()` 归一化，但状态会变成「有锚点却没
        // 选区」—— 下一次 `begin_move(true)` 就不再重钉锚点，选区会从旧位置长出来。
        assert_eq!(
            a.input.anchor, None,
            "折叠时锚点必须清掉，不只是查询时归一化"
        );
    }

    /// 有选区时 `Ctrl+C` 是**复制**（不退出、不取消回合），并把文本交给剪贴板通道。
    ///
    /// 变异：把那一段换成无条件取消/退出 ⇒ 本用例红（`should_quit` 或 `abort_requested`）。
    #[test]
    fn test_ctrl_c_copies_when_input_has_selection() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("待复制的草稿");
        a.input.select_all();

        handle_key(
            with_mod(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert_eq!(a.pending_clipboard.as_deref(), Some("待复制的草稿"));
        assert!(!a.should_quit, "有选区时 Ctrl-C 不退出");
        assert!(!a.abort_requested, "也不当作取消");
        assert_eq!(a.input.selection(), None, "复制后选区收起");
        assert_eq!(a.input.text, "待复制的草稿", "复制不修改文本");
    }

    /// 回合中、**无选区**时 `Ctrl+C` 仍是两段式取消/退出（不被复制分支抢走）。
    #[test]
    fn test_ctrl_c_without_selection_still_cancels_or_quits() {
        let ch = channels();
        let mut a = app();
        a.input.insert_str("abc");

        handle_key(
            with_mod(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut a,
            &ch.req_tx,
            &ch.bnd_tx,
            120,
            40,
        );
        assert!(a.should_quit, "idle 下 Ctrl-C 退出");
        assert!(a.pending_clipboard.is_none());
    }

    /// 多行输入里裸 `↑` **动输入光标**，不跳历史、不滚聊天。
    ///
    /// 变异：把 `↑` 改回无条件先问历史 ⇒ 光标不动、历史被填入 ⇒ 红。
    #[test]
    fn test_bare_up_moves_input_cursor_in_multiline_input() {
        let ch = channels();
        let mut a = app();
        for i in 0..80 {
            a.transcript.push(TranscriptLine::User(format!("msg-{i}")));
        }
        a.history.record("上一条命令");
        a.input.insert_str("第一行\n第二行");
        // 渲染层每帧写入的折行宽度：这里直接给（不经 draw 也能测到编辑语义）。
        a.input.wrap_width = Some(100);
        assert_eq!(a.input.cursor, 7);

        key(&mut a, &ch, KeyCode::Up);
        assert_eq!(a.input.cursor, 3, "移到第一行同列");
        assert_eq!(a.input.text, "第一行\n第二行", "不拿历史覆盖草稿");
        assert_eq!(a.scroll_offset, 0, "不滚聊天");

        // 已在首行 ⇒ 才回落历史（readline 语义不变）。
        key(&mut a, &ch, KeyCode::Up);
        assert_eq!(a.input.text, "上一条命令");
    }

    /// 软折行（无 `\n` 但超宽）同样先归输入光标。
    #[test]
    fn test_bare_up_follows_soft_wrap_before_history() {
        let ch = channels();
        let mut a = app();
        a.history.record("上一条命令");
        a.input.insert_str("abcdefgh");
        a.input.wrap_width = Some(4);

        key(&mut a, &ch, KeyCode::Up);
        assert_eq!(a.input.cursor, 4, "按视觉行上移，不跳历史");
        assert_eq!(a.input.text, "abcdefgh");
    }

    // -----------------------------------------------------------------------
    // T18：左键三态迁移（ADR-0051）
    // -----------------------------------------------------------------------

    /// **V6：按下未拖动即松开 ⇒ 不复制**（防误触覆盖剪贴板）。
    #[test]
    fn v6_click_without_drag_does_not_copy() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), col, row),
            &mut a,
            w,
            h,
        );
        assert!(a.selection.is_active(), "按下应建立选区");

        handle_mouse(
            mouse_at(MouseEventKind::Up(MouseButton::Left), col, row),
            &mut a,
            w,
            h,
        );
        assert!(a.pending_clipboard.is_none(), "未拖动不得复制");
        assert!(!a.selection.is_active(), "松手后选区应清");
    }

    /// **单击不得冻结视窗**（回归：一次点一下会让后续输出永久不可见）。
    ///
    /// 触发链：`begin_selection` 无条件 `follow = false` ⇒ 用户回合中点一下聊天区
    /// （换焦点、误触）之后，`sync_scroll_state` 的增量补偿把 `scroll_offset` 与内容
    /// 同步加 Δ ⇒ `top_row` 恒等于单击那一刻的值 ⇒ 此后所有输出都堆在视窗下方。
    ///
    /// 变异：把 `follow = false` 放回 `begin_selection` ⇒ 本用例变红；
    /// 把 `extend_selection` 的「真的移动了才冻结」改回无条件冻结 ⇒ 也变红
    /// （单击时指针没动，不该冻结）。
    #[test]
    fn v6b_bare_click_does_not_stop_following() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        assert!(a.follow, "前置：默认贴底跟随");
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), col, row),
            &mut a,
            w,
            h,
        );
        assert!(a.follow, "按下本身不得脱离跟随");

        // 触控板 / 高精度鼠标在单击时也会补发一个**坐标相同**的 `Drag`。
        handle_mouse(
            mouse_at(MouseEventKind::Drag(MouseButton::Left), col, row),
            &mut a,
            w,
            h,
        );
        assert!(a.follow, "指针未移动的 Drag 不得脱离跟随");

        handle_mouse(
            mouse_at(MouseEventKind::Up(MouseButton::Left), col, row),
            &mut a,
            w,
            h,
        );
        assert!(a.follow, "单击松手后仍须继续跟随");
        assert_eq!(a.scroll_offset, 0, "贴底跟随 ⇒ 偏移归零");
    }

    /// **真的拖动必须冻结视窗**（守住 ADR-0051 决策 8 的契约）。
    ///
    /// 拖动期间若视窗继续跟着流式输出下移，已选中的屏幕坐标就会指向别的内容。
    ///
    /// 变异：删掉 `extend_selection` 里的 `app.follow = false` ⇒ 本用例变红。
    #[test]
    fn v6c_real_drag_freezes_view() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        assert!(a.follow, "前置：默认贴底跟随");
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), col, row),
            &mut a,
            w,
            h,
        );
        handle_mouse(
            mouse_at(MouseEventKind::Drag(MouseButton::Left), col + 3, row + 2),
            &mut a,
            w,
            h,
        );
        assert!(!a.follow, "拖动已开始 ⇒ 必须冻结视窗");
    }

    /// **`Down` → `Drag` → `Up` ⇒ 复制**（松手就是复制，不等右键）。
    #[test]
    fn drag_then_release_copies_text() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), col, row),
            &mut a,
            w,
            h,
        );
        handle_mouse(
            mouse_at(MouseEventKind::Drag(MouseButton::Left), col + 3, row + 2),
            &mut a,
            w,
            h,
        );
        assert!(a.selection.is_active(), "拖动期选区应存在");
        assert!(a.pending_clipboard.is_none(), "拖动中不得复制");

        handle_mouse(
            mouse_at(MouseEventKind::Up(MouseButton::Left), col + 3, row + 2),
            &mut a,
            w,
            h,
        );
        // **松手即复制**：剪贴板拿到文字，高亮**留着**（用户看得见刚拷走哪段）。
        let copied = a.pending_clipboard.take().expect("松手就必须复制");
        assert!(!copied.is_empty(), "复制的文本不得为空");
        assert!(a.selection.is_marked(), "松手后应转为已标记");
        assert!(a.selection.is_active(), "复制后高亮必须保留");

        // **复制必须留下可见痕迹**：高亮不清时，状态行是用户唯一能确认「真的拷了」的地方。
        // 变异：把 `note_status` 去掉 ⇒ 本段红。
        let (note, _) = a.status_note.clone().expect("复制后必须挂一条状态行提示");
        assert!(note.contains("已复制"), "提示应说明复制完成：{note}");
        assert!(
            note.contains(&copied.chars().count().to_string()),
            "提示应带字数（用户据此判断选段对不对）：{note}"
        );

        // **右键是补救入口**：高亮还在时再按一次可重写剪贴板（如被别的程序抢占）。
        // 变异：把 `refine_gesture` 里 `is_active()` 改成 `is_dragging()` ⇒ 本段红。
        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Right), col + 3, row + 2),
            &mut a,
            w,
            h,
        );
        assert!(a.pending_clipboard.is_some(), "高亮还在 ⇒ 右键可再拷一次");
        assert!(a.selection.is_active(), "右键不得清高亮");
        a.pending_clipboard.take();

        // **左键点击才清**高亮。
        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), col, row + 1),
            &mut a,
            w,
            h,
        );
        // 单击（未拖动）松手 ⇒ 回 Idle，高亮消失。
        handle_mouse(
            mouse_at(MouseEventKind::Up(MouseButton::Left), col, row + 1),
            &mut a,
            w,
            h,
        );
        assert!(!a.selection.is_active(), "左键点击后高亮应清");
        assert!(a.pending_clipboard.is_none(), "清高亮不得再复制");
    }

    /// **复制提示只活在状态行，不得入 transcript**。
    ///
    /// transcript 是对话内容：往里面推一行会把 Chat 区往下推一行，而此刻用户正盯着
    /// 刚选中的那几行看。
    #[test]
    fn copy_note_never_pushes_transcript() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let before = a.transcript.len();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        drag_select(&mut a, w, h, (col, row), (col + 3, row + 2));
        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Right), col + 3, row + 2),
            &mut a,
            w,
            h,
        );

        assert!(a.status_note.is_some(), "前置：应有提示");
        assert_eq!(a.transcript.len(), before, "复制提示不得进 transcript");
    }

    /// **到期的提示会被清掉**（否则一句「已复制」会永久占着状态行）。
    ///
    /// 变异：`expire_status_note` 去掉清空那句 ⇒ 本用例红。
    #[test]
    fn expired_status_note_is_cleared() {
        let mut a = app();
        a.note_status("已复制 3 字");
        assert!(a.status_note.is_some(), "前置：刚挂上应存在");

        a.expire_status_note();
        assert!(a.status_note.is_some(), "未到期不得清");

        // 手改到期时刻到过去 —— 不 sleep，避免拖慢测试。
        if let Some((_, until)) = a.status_note.as_mut() {
            *until = std::time::Instant::now() - std::time::Duration::from_millis(1);
        }
        a.expire_status_note();
        assert!(a.status_note.is_none(), "到期必须清掉");
    }

    /// 连按两次复制只留**最后一条**提示，不排队。
    #[test]
    fn second_copy_note_replaces_the_first() {
        let mut a = app();
        a.note_status("已复制 3 字");
        a.note_status("已复制 9 字");
        let (note, _) = a.status_note.clone().expect("应有一条提示");
        assert_eq!(note, "已复制 9 字", "后来的覆盖前面的");
    }

    /// **V7：`⇧` 拖选与裸拖选同效** —— 两者都必须建选区、松手都必须复制。
    ///
    /// 变异：把 `handle_mouse` 开头的 `⇧` 提前返回加回去 ⇒ 本用例红。
    #[test]
    fn v7_shift_selects_and_copies_like_plain_drag() {
        let (w, h) = (120u16, 40u16);

        // 裸拖选与 `⇧` 拖选走完全相同的三态，应得到相同结局。
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            let mut a = app_scrollable();
            a.follow = false;
            a.scroll_offset = 5;
            let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
            let (col, row) = (inner.x + 2, inner.y + 1);

            let mut ev = mouse_at(MouseEventKind::Down(MouseButton::Left), col, row);
            ev.modifiers = modifiers;
            handle_mouse(ev, &mut a, w, h);
            assert!(
                a.selection.is_active(),
                "按下必须建选区（modifiers={modifiers:?}）"
            );

            let mut ev = mouse_at(MouseEventKind::Drag(MouseButton::Left), col + 20, row + 3);
            ev.modifiers = modifiers;
            handle_mouse(ev, &mut a, w, h);
            let (anchor, cursor) = a.selection.bounds();
            assert_ne!(
                anchor, cursor,
                "拖动必须扩展选区（modifiers={modifiers:?}）"
            );

            let mut ev = mouse_at(MouseEventKind::Up(MouseButton::Left), col + 20, row + 3);
            ev.modifiers = modifiers;
            handle_mouse(ev, &mut a, w, h);
            assert!(a.selection.is_marked(), "松手后应转为已标记");
            assert!(
                a.pending_clipboard.is_some(),
                "松手即复制（modifiers={modifiers:?}）"
            );
            assert!(
                a.selection.is_active(),
                "复制后高亮保留（modifiers={modifiers:?}）"
            );
            assert_eq!(a.scroll_offset, 5, "拖选不得改滚动位置");
            assert!(!a.follow, "拖选脱离跟随");
        }
    }

    /// 窗外拖动 ⇒ 钳进内区并置 `edge`（触发自动滚动）。
    #[test]
    fn drag_outside_clamps_and_sets_edge() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");

        handle_mouse(
            mouse_at(
                MouseEventKind::Down(MouseButton::Left),
                inner.x + 2,
                inner.y + 1,
            ),
            &mut a,
            w,
            h,
        );
        // 拖到内区上方。
        handle_mouse(
            mouse_at(MouseEventKind::Drag(MouseButton::Left), inner.x + 2, 0),
            &mut a,
            w,
            h,
        );
        assert_eq!(a.selection.edge(), 1, "拖过上沿 ⇒ edge = 1");
        assert_eq!(
            a.selection.bounds().1.0,
            a.sync_scroll_state(w, h, std::time::Instant::now()).top_row,
            "光标应钳到视窗顶行"
        );

        // 拖到内区下方。
        handle_mouse(
            mouse_at(MouseEventKind::Drag(MouseButton::Left), inner.x + 2, h - 1),
            &mut a,
            w,
            h,
        );
        assert_eq!(a.selection.edge(), -1, "拖过下沿 ⇒ edge = -1");
    }

    /// 按在内区外（如 Chat 顶边框）⇒ **不开始选区**。
    #[test]
    fn press_outside_chat_does_not_start_selection() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), 5, 0),
            &mut a,
            w,
            h,
        );
        assert!(!a.selection.is_active(), "边框上按下不得建选区");
    }

    /// **`Drag(Right)` 也算一次右键** —— SGR 编码里「右键 + 按住移动」与「右键松开」同为
    /// `button=34`：按住右键移动几格再松手，应用收到的就是一个 `Drag(Right)`。
    ///
    /// 变异：把 `Drag(MouseButton::Right)` 从 `refine_gesture` 的集合里删掉 ⇒ 本用例红。
    #[test]
    fn right_drag_also_recopies_marked_selection() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        drag_select(&mut a, w, h, (col, row), (col + 3, row + 4));
        a.pending_clipboard.take();

        handle_mouse(
            mouse_at(MouseEventKind::Drag(MouseButton::Right), col + 4, row + 4),
            &mut a,
            w,
            h,
        );
        assert!(
            a.pending_clipboard.is_some(),
            "按住右键移动（= 松开）也必须再拷一次"
        );
        assert!(a.selection.is_active(), "右键后高亮保留");
    }

    /// **右键的任一位都能再拷** —— 终端上报形态不统一：只发 `Up(Right)`、只发
    /// `Down(Right)`、两者都给。缺一位的终端不得变成「按了没反应」。
    ///
    /// 变异：把 `refine_gesture` 改回「只认 `Down(Right)`」⇒ 本用例红。
    #[test]
    fn right_release_alone_recopies_marked_selection() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        drag_select(&mut a, w, h, (col, row), (col + 3, row + 4));
        a.pending_clipboard.take();

        // 只发 `Up(Right)`（该终端不发 `Down(Right)`）。
        handle_mouse(
            mouse_at(MouseEventKind::Up(MouseButton::Right), col + 3, row + 4),
            &mut a,
            w,
            h,
        );
        assert!(a.pending_clipboard.is_some(), "右键松开也必须再拷一次");
        assert!(a.selection.is_active(), "右键后高亮保留");
    }

    /// **左键按下清掉旧选区的高亮**，并开始新选区（不复制旧选区）。
    ///
    /// 变异：`begin_selection` 去掉 `selection.clear()` ⇒ 第二段断言红；
    /// 把左键当复制键 ⇒ 第一段断言红（成了「点一下就复制」）。
    #[test]
    fn left_down_clears_finished_selection_without_copying() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        drag_select(&mut a, w, h, (col, row), (col + 3, row + 4));
        a.pending_clipboard.take();

        // 左键按下：不许再复制旧选区，且开始新选区。
        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), col, row + 2),
            &mut a,
            w,
            h,
        );
        assert!(a.pending_clipboard.is_none(), "左键不是复制键");
        assert!(a.selection.is_dragging(), "左键按下应开始新选区");
        assert_eq!(a.selection.bounds().0, a.selection.bounds().1);
    }

    /// 左键落在 **Chat 内区之外**也要清掉旧选区的高亮。
    ///
    /// 内区外的按下不建新选区（意图不是选 Chat），所以它只能靠显式的 `clear()` ——
    /// 内区内的按下会被 `Selection::begin` 覆盖，测不出区别。
    ///
    /// 变异：`begin_selection` 去掉开头那句 `selection.clear()` ⇒ 本用例红。
    #[test]
    fn left_down_outside_inner_clears_finished_selection() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        drag_select(&mut a, w, h, (col, row), (col + 3, row + 4));
        a.pending_clipboard.take();
        assert!(a.selection.is_active(), "前置：高亮仍在");

        // 点到 Chat 内区右上角之外（y = 0 是边框行）—— 不建选区，但必须清高亮。
        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), 5, 0),
            &mut a,
            w,
            h,
        );
        assert!(
            !a.selection.is_active(),
            "内区外的左键也必须清掉已复制的高亮"
        );
    }

    /// 滚轮**不是**复制触发：它清选区（用户主动滚动），不得把旧选区写进剪贴板。
    ///
    /// 变异：把 `ScrollUp` / `ScrollDown` 也算进 `refine_gesture` 的按键集合 ⇒ 本用例红。
    #[test]
    fn wheel_after_mark_clears_without_copying() {
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        let (col, row) = (inner.x + 2, inner.y + 1);

        drag_select(&mut a, w, h, (col, row), (col + 3, row + 4));
        a.pending_clipboard.take();
        assert!(a.selection.is_active(), "前置：拖选已标记");
        handle_mouse(mouse_at(MouseEventKind::ScrollUp, col, row), &mut a, w, h);
        assert!(a.pending_clipboard.is_none(), "滚动不得触发复制");
        assert!(!a.selection.is_active(), "滚动应清选区");
    }

    /// **V9：resize 清选区**（变异注入 #6 的锚点）。
    #[test]
    fn v9_resize_clears_selection() {
        let ch = channels();
        let (w, h) = (120u16, 40u16);
        let mut a = app_scrollable();
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
        handle_mouse(
            mouse_at(
                MouseEventKind::Down(MouseButton::Left),
                inner.x + 2,
                inner.y + 1,
            ),
            &mut a,
            w,
            h,
        );
        assert!(a.selection.is_active(), "前置：选区存在");

        handle_event(Event::Resize(80, 24), &mut a, &ch.req_tx, &ch.bnd_tx, w, h);
        assert!(
            !a.selection.is_active(),
            "resize 必须清选区（行号空间作废）"
        );
    }

    /// resize 也必须作废**输入框拖选中**的状态（`input_drag`）。
    ///
    /// 与上面那条分开的原因：它们恰是两套坐标空间。输入框的 char 索引选区不依赖宽度，
    /// 但 [`App::input_drag`] 存的是**旧宽度**算出的滚动偏移冻结值，resize 后与新的
    /// 命中映射对不上 ⇒ 错位。只清 `selection` 不够。
    ///
    /// 变异：`Event::Resize` 分支删掉 `app.input_drag = None;`（只清 `selection`）⇒ 本用例红。
    #[test]
    fn v9_resize_clears_input_drag_too() {
        let ch = channels();
        let (w, h) = (120u16, 40u16);
        let mut a = app();
        a.input.insert_str("abcdef");
        a.input.cursor = 0;
        a.input.anchor = None;

        // 只按下 + 拖，**不松手** —— 留在拖选中，`input_drag` 仍置位。
        let inner = input_inner(&a, w, h);
        let y = inner.y;
        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), inner.x, y),
            &mut a,
            w,
            h,
        );
        handle_mouse(
            mouse_at(MouseEventKind::Drag(MouseButton::Left), inner.x + 3, y),
            &mut a,
            w,
            h,
        );
        assert!(a.input_drag.is_some(), "前置：拖选中应冻结滚动偏移");

        handle_event(Event::Resize(80, 24), &mut a, &ch.req_tx, &ch.bnd_tx, w, h);
        assert!(
            a.input_drag.is_none(),
            "resize 必须作废拖选冻结的偏移（旧宽度算的，与新的命中映射对不上）"
        );
    }

    /// 用户主动滚动清选区：`ScrollUp` / `PageUp` 都要清。
    ///
    /// 与 `drag_tick` 的自动滚动形成对照（后者**不得**清，否则拖到边缘自我取消）。
    #[test]
    fn user_scroll_clears_selection() {
        let ch = channels();
        let (w, h) = (120u16, 40u16);
        for kind in ["scroll", "pageup"] {
            let mut a = app_scrollable();
            let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");
            handle_mouse(
                mouse_at(
                    MouseEventKind::Down(MouseButton::Left),
                    inner.x + 2,
                    inner.y + 1,
                ),
                &mut a,
                w,
                h,
            );
            handle_mouse(
                mouse_at(
                    MouseEventKind::Drag(MouseButton::Left),
                    inner.x + 6,
                    inner.y + 3,
                ),
                &mut a,
                w,
                h,
            );
            assert!(a.selection.is_active(), "前置：选区存在");

            if kind == "scroll" {
                handle_mouse(mouse_at(MouseEventKind::ScrollUp, 10, 5), &mut a, w, h);
            } else {
                handle_key(press(KeyCode::PageUp), &mut a, &ch.req_tx, &ch.bnd_tx, w, h);
            }
            assert!(!a.selection.is_active(), "{kind} 应清选区（用户主动滚动）");
        }
    }

    /// **V10：超限 ⇒ 不复制，transcript 回一行提示**。
    #[test]
    fn v10_oversized_selection_reports_instead_of_copying() {
        // 一屏最多装 `inner_h × w` 格，故要越过 256 KB 需要**很高的终端**：
        // 1200 行 × 200 列 = 240000 格，仍不满，故取 1500 行。
        let (w, h) = (200u16, 1500u16);
        let mut a = app();
        a.transcript
            .push(TranscriptLine::User("x".repeat(400 * 1024)));
        let inner = crate::draw::chat_inner_rect(&a, w, h).expect("正常尺寸应有内区");

        handle_mouse(
            mouse_at(MouseEventKind::Down(MouseButton::Left), inner.x, inner.y),
            &mut a,
            w,
            h,
        );
        handle_mouse(
            mouse_at(
                MouseEventKind::Drag(MouseButton::Left),
                inner.x + inner.width - 1,
                inner.y + inner.height - 1,
            ),
            &mut a,
            w,
            h,
        );
        handle_mouse(
            mouse_at(
                MouseEventKind::Up(MouseButton::Left),
                inner.x + inner.width - 1,
                inner.y + inner.height - 1,
            ),
            &mut a,
            w,
            h,
        );
        // 松手只标记；超限提示在**右键复制**时才产生。
        handle_mouse(
            mouse_at(
                MouseEventKind::Down(MouseButton::Right),
                inner.x + inner.width - 1,
                inner.y + inner.height - 1,
            ),
            &mut a,
            w,
            h,
        );
        assert!(a.pending_clipboard.is_none(), "超限不得写剪贴板");
        let last = a.transcript.last().expect("应有提示行");
        let text = match last {
            TranscriptLine::System(t) => t.clone(),
            other => panic!("期望 System 提示，实际 {other:?}"),
        };
        assert!(text.contains("256"), "提示应说明上限：{text}");
    }
}
