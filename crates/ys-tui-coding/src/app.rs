//! [`App`] —— UI 交互状态；[`CodingView`] 是 app 线程推来的快照，二者互不越界（UI 不读 `Session`，app 不碰 `scroll_offset`）。

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use ys_core::{ContentBlock, ImageDetail, Message, Role, StopReason, ToolCallId, ToolResult};
use ys_event::AgentEvent;
use ys_protocol::{Envelope, Outbound, Request, SessionSummary};

use crate::commands::PromptKind;
use crate::completion::{self, CompletionState};
use crate::history::InputHistory;
use crate::input::InputBuffer;
use crate::theme::ThemeKind;
use crate::transcript::{TranscriptLine, replay_lines, summarize_tool_args};
use crate::view::CodingView;

/// Working 动画的点数（1..=3）。
const WORKING_DOTS: u8 = 3;

/// 状态行短暂提示的存活时长；上界受 `run.rs` 的 tick 频率约束（到期后最多再显示一个 tick）。
pub(crate) const STATUS_NOTE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// 复盘结果行的存活时长：比普通提示长一点 —— 它是一次后台动作的**结果**，一闪而逝看不见。
pub(crate) const STATUS_NOTE_HOLD: std::time::Duration = std::time::Duration::from_secs(3);

pub struct App {
    pub view: CodingView,
    pub transcript: Vec<TranscriptLine>,
    /// 距底部向上滚动的**视觉行数**（0 = 贴底）。
    pub scroll_offset: usize,
    /// 贴底跟随；**新内容到达不再强制置真**，只有「跳到底部」这类显式动作才回到跟随。
    pub follow: bool,
    /// 脱离底部期间**下方又来了新内容**（只由「追加到尾部」置真；原地改写不置真）。
    pub new_content_below: bool,
    /// 上一次同步布局时的总视觉行数（增量补偿的基准）；`None` = 还没同步过 ⇒ 首次不补偿。
    last_total_rows: Option<usize>,
    pub input: InputBuffer,
    /// 会话内输入历史（`↑` / `↓` 取回，不落盘）；**不随 `/resume` 回放重置**（它记的是本进程敲过什么）。
    pub history: InputHistory,
    pub completion: Option<CompletionState>,
    /// 上次算过自动补全的输入文本快照：文本没变就不重算（同一个文本不会被自己又弹回来）。
    completion_text: Option<String>,
    /// 命令要开模态浮层（`/login` / `/model` 无参）—— **由 `run.rs` 消费**（画屏需终端）。
    pub pending_prompt: Option<PromptKind>,
    /// 待写入**终端剪贴板**的文本（OSC 52）—— **由 `run.rs` 消费**（写剪贴板要 stdout）。
    pub pending_clipboard: Option<String>,
    /// 状态行上的**短暂提示**（如「已复制 N 字」）：复制刻意**不清高亮**，没这一行就无法区分「复制成功」与「右键被吞」；过期由 `run.rs` 的 tick 判定。
    pub status_note: Option<(String, Instant)>,
    /// 请求**读**系统剪贴板并插入输入框（`Ctrl+V`）—— **由 `run.rs` 消费**（读剪贴板要起子进程）；读不到就什么都不发生。
    pub pending_paste: bool,
    /// 请求**挂起本进程**（`Ctrl+Z`）—— **由 `run.rs` 消费**：置位后事件循环在**画完当前帧**之后挂起，回前台时重进 alt-screen 并重画。
    pub pending_suspend: bool,
    /// 请求**整屏重画**（`Ctrl+L`）—— **由 `run.rs` 消费**：清屏并作废差分缓冲，下帧全量重发。
    pub pending_redraw: bool,
    /// `/resume` 的候选会话（`Outbound::SessionList` 送来）；与 `pending_prompt` **同 take 同清**，浮层结束后即空。
    pub pending_sessions: Option<Vec<SessionSummary>>,
    /// 命令类请求**在飞**（只有非 [`Request::Prompt`] 的请求会置位）：它们不经过 `BasicLoop`，故 Esc 要投 `Abort` 让 `app_loop` 中断；清位口径 = **任意一条出站消息**。
    pub(crate) command_in_flight: bool,
    pub is_turning: bool,
    /// 本回合是否已按过一次 Ctrl-C；生命周期与 turn 对齐（进入回合与 `finish_turn` 都清零，否则上一回合的按键会让下一回合第一次 Ctrl-C 直接退出）。
    pub(crate) abort_requested: bool,
    /// `/thinking` 开关（默认隐藏思考内容）。
    pub thinking_visible: bool,
    /// 当前配色主题（运行期真值）：启动时从快照消费一次，此后**不被 `Outbound::View` 覆盖**，也**不随 `/resume` 重置**；改动**只能**经 [`Self::set_theme`]（它一并作废 markdown 缓存与布局记忆）。
    pub(crate) theme: ThemeKind,
    /// 右侧栏（todo + subagent 运行状态）是否可见 —— 纯 UI 本地开关（同 `view.panel` 方向相反：那是数据，这是显示意愿）。
    pub(crate) panel_visible: bool,
    /// 测试专用：是否把引言作为布局的第 0 块（生产恒为真）；关掉后既有用例断言的 transcript 几何不整体平移。
    #[cfg(test)]
    pub(crate) show_intro: bool,
    pub should_quit: bool,
    pub turn_started_at: Option<Instant>,
    /// Working 动画相位（0..WORKING_DOTS）。
    pub working_dot: u8,
    /// 本回合**已开始的最新轮号**；生命周期与 turn 对齐（进入回合与 `finish_turn` 都清零，否则轮号会漏进下一回合的状态行）。
    pub current_round: Option<u32>,
    /// 本轮正文（`TranscriptLine::Assistant`）落在 transcript 的哪一槽 —— **按轮边界归并**（provider 可能在正文中途插 `reasoning_content`，按末尾类型归并会把一条消息画成两段）；`RoundStarted` / `ToolCall` / 回合结算 / 重放都清成 `None`。
    pub(crate) live_text_slot: Option<usize>,
    /// assistant 渲染产物缓存 + 流式节流状态；`RefCell` 因 `layout.rs` 走 `&App`（单线程单借用，清空只损失 CPU 不改输出）。
    pub(crate) md_cache: std::cell::RefCell<crate::cache::RenderCache>,
    /// transcript 的**视窗化布局**记忆（逐条目记折行行数，`RefCell` 因帧路径走 `&App`）。
    pub(crate) layout: std::cell::RefCell<crate::layout::TranscriptLayout>,
    /// 当前拖选状态；**帧路径不得清它**（拖动期间每帧走 [`App::sync_scroll_state`]，在那里清会自我取消）。
    pub(crate) selection: crate::selection::Selection,
    /// 输入框拖选中**冻结**的滚动偏移（`None` = 没在拖选）：冻结后拖选期间输入区不自动滚，坐标与画面同一套。
    pub(crate) input_drag: Option<usize>,
    /// `ToolCallId` → transcript 下标 —— 工具结果据此回填到对应的 Tool 行。
    pub(crate) tool_index: HashMap<ToolCallId, usize>,
    /// 本地回显抑制计数：提交时已本地 push 的那条 `UserMessage` 不应被随后的 `AgentEvent::UserMessage` 重复推入。
    pub(crate) suppress_user_echo: usize,
    /// 插话是本地回显的（不是排队提交）⇒ 被抑制的回声要补一行「已进入上下文」。
    pending_steer_echo: bool,
    /// 「本地已渲染、但 `UserMessage` 回声尚未出现」的提交文本（FIFO）；凭**提交文本**认领而非回合号（完工复核回合会占号，推定的号会撞上它）。
    pending_echo_texts: VecDeque<String>,
    /// 已投出、尚未被 `Outbound::View` 确认的 Shift-Tab 轮转次数 —— 连按时按它叠加起点（视图未更新前不原地打转）。
    pub(crate) pending_rotate_steps: usize,
}

impl App {
    pub fn new(view: CodingView) -> Self {
        // 启动时消费一次视图初值；运行期真值是 `App.thinking_visible` 自身，不随快照覆盖。
        let thinking_visible = view.thinking_visible;
        // 同一条纪律：主题也只在启动时消费一次，运行期真值是 `App.theme` 自身。
        let theme = view.theme;
        Self {
            view,
            transcript: Vec::new(),
            scroll_offset: 0,
            follow: true,
            new_content_below: false,
            last_total_rows: None,
            input: InputBuffer::new(),
            history: InputHistory::new(),
            completion: None,
            completion_text: None,
            pending_prompt: None,
            pending_clipboard: None,
            status_note: None,
            pending_paste: false,
            pending_suspend: false,
            pending_redraw: false,
            pending_sessions: None,
            command_in_flight: false,
            is_turning: false,
            abort_requested: false,
            thinking_visible,
            theme,
            panel_visible: true,
            should_quit: false,
            turn_started_at: None,
            working_dot: 0,
            current_round: None,
            live_text_slot: None,
            md_cache: std::cell::RefCell::new(crate::cache::RenderCache::default()),
            layout: std::cell::RefCell::new(crate::layout::TranscriptLayout::default()),
            selection: crate::selection::Selection::default(),
            input_drag: None,
            tool_index: HashMap::new(),
            suppress_user_echo: 0,
            pending_steer_echo: false,
            pending_echo_texts: VecDeque::new(),
            pending_rotate_steps: 0,
            // 生产路径恒为真；用例按需关掉（`show_intro` 的文档说明了理由）。
            #[cfg(test)]
            show_intro: true,
        }
    }

    /// 处理一条 app → UI 的出站消息。
    pub fn apply_outbound(&mut self, out: Outbound<CodingView>) {
        // 任何出站消息都意味着「在飞的那条请求已收场」—— 除了 `RequestStarted`，它说的正好相反。
        if !matches!(&out, Outbound::RequestStarted) {
            self.command_in_flight = false;
        }
        match out {
            Outbound::Event(env) => self.apply_event(env),
            Outbound::View(view) => {
                self.view = view;
                self.pending_rotate_steps = 0;
            }
            Outbound::Output(text) => {
                // 状态行瞬时提示（复盘开始 / 结果行）：**不进 transcript、也不动新内容位**。
                if ys_protocol::is_status_note(&text) {
                    self.note_status_for(text, crate::app::STATUS_NOTE_HOLD);
                } else {
                    // 命令期间的输出（如 `/login` 的 "✓ Logged in"）进 transcript（设计 §5）
                    self.transcript.push(TranscriptLine::System(text));
                    // 内容追加在**尾部** ⇒ 脱离底部时视窗原地不动（只置提示位）。
                    self.note_appended_below();
                }
            }
            // 请求真正开跑 —— 排队期间在飞位已被回合自己的出站消息清掉，这里重亮它。
            Outbound::RequestStarted => self.command_in_flight = true,
            Outbound::Quit => self.should_quit = true,
            // 会话列表（`/resume` 无参的响应）；**空列表不弹空浮层**，只提示。
            Outbound::SessionList(items) => {
                if items.is_empty() {
                    // 空列表连**既有候选**一并清掉：否则同一轮 drain 内先到的非空候选会残留，主循环随后的检查点弹**过期**列表。
                    self.pending_sessions = None;
                    self.pending_prompt = None;
                    self.transcript
                        .push(TranscriptLine::System("没有可恢复的会话".into()));
                    self.follow = true;
                } else {
                    // 由 `pending_prompt` 驱动浮层；候选数据挂在 `pending_sessions`。
                    self.pending_sessions = Some(items);
                    self.pending_prompt = Some(PromptKind::PickSession);
                }
            }
            // 会话已恢复：清屏 + 回放（设计 §3.3 第 6 步）。
            Outbound::SessionResumed {
                summary: _,
                thinking_visible,
                history,
            } => {
                self.reset_for_replay();
                self.transcript = replay_lines(&history);
                // **对「UI 运行期真值」的一次有意破例**：`/resume` **不是** `/new`，thinking 跟随目标会话的 meta。
                self.thinking_visible = thinking_visible;
                self.follow = true;
            }
            // 上下文已清空（`/clear`）：只清屏、**保持空**；会话文件本身不动（留给 `/resume` 与事后分析）。
            Outbound::SessionCleared => self.reset_for_replay(),
        }
    }

    /// 切主题 —— **唯一的失效入口**：更新真值、作废 markdown 缓存（槽位里存的是**已上色**的行，键 `(len, width)` 不含主题）、作废布局记忆，三件事必须绑在一起做。
    // 消费方是 `commands.rs` 的 `apply_local` 与 `run.rs` 的浮层预览；接线前只有本模块用例调它。
    #[allow(dead_code)]
    pub(crate) fn set_theme(&mut self, kind: ThemeKind) {
        self.theme = kind;
        self.md_cache.borrow_mut().set_theme(kind.palette());
        self.layout.borrow_mut().reset();
    }

    /// **清屏**：一次性重置全部与 transcript 同源的状态（两个调用方：`/resume` 回放清完紧跟回放，`/clear` 清完保持空）；**不重置 `thinking_visible`、`theme`、回合态**。
    fn reset_for_replay(&mut self) {
        // transcript 整体替换 ⇒ 按槽下标记忆的渲染产物已失效（`cache.rs` 的等长碰撞陷阱：必须显式 reset，不能指望 `sync_len`）。
        self.transcript.clear();
        self.md_cache.borrow_mut().reset();
        // 布局记忆（逐条目折行行数）同样作废 —— transcript 整体被替换。
        self.layout.borrow_mut().reset();
        self.last_total_rows = None;
        self.tool_index.clear();
        self.live_text_slot = None;
        self.suppress_user_echo = 0;
        self.pending_steer_echo = false;
        self.pending_echo_texts.clear();
        // 回放整体替换 transcript ⇒ 全局视觉行号空间作废，旧选区的行号已无意义。
        self.selection.clear();
        self.follow = true;
        self.scroll_offset = 0;
    }

    /// 记一条「已投出的请求」：`Prompt` / `SetGoal` 之外的请求进入**在飞态**（后者投出即生效、没有等待回报的窗口，计入反而让 Esc 去取消一个不存在的操作）。
    pub(crate) fn note_request_sent(&mut self, req: &Request) {
        if !matches!(req, Request::Prompt(_) | Request::SetGoal { .. }) {
            self.command_in_flight = true;
        }
    }

    /// 把一个 agent 事件应用到 transcript / 状态。
    pub fn apply_event(&mut self, env: Envelope) {
        match env.event {
            AgentEvent::UserMessage { message } => self.apply_user_message(message),
            // 轮开始：回合进行中唯一的「进度刻度」，**不产生任何显示行**。
            AgentEvent::RoundStarted { round } => {
                // 新一轮 ⇒ 下一条正文属于新的一条消息，不得接进上一轮那一条。
                self.live_text_slot = None;
                self.current_round = Some(round);
            }
            AgentEvent::ModelTextDelta { text } => self.append_stream(text, StreamKind::Assistant),
            AgentEvent::ModelThinkingDelta { text } => {
                self.append_stream(text, StreamKind::Thinking)
            }
            AgentEvent::ModelStreamDiscarded { reason: _ } => {
                // 循环丢弃了**整次**模型尝试并用同一请求重发 ⇒ 已渲染的正文 / 思考 / 工具行全部作废，按「本轮」边界弹掉；不显示 `reason`（归因看 debug 的 `model_stream_discarded`），也**不调** `finish_turn`。
                self.discard_stream_attempt();
            }
            AgentEvent::ToolCall { call } => {
                let idx = self.transcript.len();
                self.transcript.push(TranscriptLine::Tool {
                    id: call.id.clone(),
                    summary: summarize_tool_args(&call.name, &call.arguments),
                    name: call.name,
                    result: None,
                    success: true,
                });
                // **已知取舍**：同一 `ToolCallId` 重复出现（模型重放同一 call）时后写覆盖先写，前面那条 Tool 行永远拿不到结果。
                self.tool_index.insert(call.id, idx);
                // 内容追加在**尾部** ⇒ 脱离底部时视窗原地不动（只置提示位）。
                self.note_appended_below();
            }
            AgentEvent::ToolResult { id, result } => self.apply_tool_result(&id, &result),
            AgentEvent::RunFinished {
                stop_reason,
                rounds,
                ..
            } => {
                // 「空产出」要给**可见**说明：单靠 Summary 行的 ∅ 符号用户看不懂（实测会继续追问）。
                if stop_reason == StopReason::NoOutput {
                    self.transcript.push(TranscriptLine::System(
                        "模型本轮没有返回可见内容（可能只输出了思考）。已自动重试；若已停止，请重试或换个说法。"
                            .into(),
                    ));
                }
                self.transcript.push(TranscriptLine::Summary {
                    rounds,
                    stop: stop_reason,
                    elapsed_secs: self.turn_elapsed_secs(),
                });
                self.finish_turn();
            }
            AgentEvent::RunFailed { error } => {
                self.transcript.push(TranscriptLine::Error(error));
                self.finish_turn();
            }
            AgentEvent::ContextCompacted {
                estimated_tokens_before,
                estimated_tokens_after,
                summarized,
                kept,
            } => {
                // `~` 前缀是有意的：这两个数是启发式**估算**（不是 provider 真实 usage），文案不得暗示精确。
                self.transcript.push(TranscriptLine::System(format!(
                    "context compacted: ~{estimated_tokens_before} → ~{estimated_tokens_after} tokens ({summarized} summarized, {kept} kept)"
                )));
                self.note_appended_below();
            }
            AgentEvent::ContextCompactionFailed { reason } => {
                // 压缩失败不终止回合（session 未改动，本轮照常继续）⇒ 只推一条 Error 行，**不调** `finish_turn`。
                self.transcript.push(TranscriptLine::Error(format!(
                    "context compaction failed: {reason}"
                )));
                self.note_appended_below();
            }
            AgentEvent::DeferredResult { handle, message } => {
                // 后台子 agent 的结果注入会话；**这不是终局事件**（回合仍在跑），故只推一行系统提示。
                let text = message_text(&message);
                let head = text
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("(empty)")
                    .trim();
                self.transcript.push(TranscriptLine::System(format!(
                    "↓ {handle} 结果已注入会话: {head}"
                )));
                self.note_appended_below();
            }
            AgentEvent::ResponseTruncated { dropped_tool_calls } => {
                self.apply_response_truncated(dropped_tool_calls)
            }
            _ => {} // AgentEvent 是 #[non_exhaustive]
        }
    }

    /// `UserMessage`：harness 行 / 回显抑制 / 迟到回声 / 用户行四条路径。
    fn apply_user_message(&mut self, message: Message) {
        // ⓘ harness 自己发起的输入（后台命令 / 子 agent 结果）：画成 System 行，且**不参与**回显抑制（消耗计数会让真正的用户回声被画第二遍）。
        if message.role == Role::Harness {
            self.transcript.push(harness_line(&message));
            // 它标志着**一个回合的开始**（后台结果自动起的回合），故点亮 Working。
            self.begin_working();
            self.note_appended_below();
            return;
        }
        // ① 既有回显抑制：提交时已本地 push 过那条 User 行，这条事件就是它的回声 —— 递减计数并跳过。
        if self.suppress_user_echo > 0 {
            self.suppress_user_echo -= 1;
            // 插话的回声到达 = 它真的进上下文了：当场补一行「已进入上下文」。
            if self.pending_steer_echo {
                self.pending_steer_echo = false;
                self.transcript
                    .push(TranscriptLine::System("已插话：已进入上下文".to_string()));
                self.note_appended_below();
            }
            return;
        }
        let text = message_text(&message);
        // ② 迟到的回声（排队提交）：`suppress_user_echo` 已被上一回合清零，凭**提交文本**认领；该回合此刻才真正开始，故点亮 Working。以 `!is_turning` 为闸（`is_turning == true` 时的 `UserMessage` 归 ③ 的用户行）。
        if !self.is_turning
            && let Some(pos) = self.pending_echo_texts.iter().position(|t| t == &text)
        {
            self.pending_echo_texts.remove(pos);
            self.begin_working();
            return;
        }
        // ③④ 仅以 `is_turning` 的**真假**区分，绝不按内容匹配：真 ⇒ 轮边界 steering 插话（用户行）；假 ⇒ 回合**刚落幕**时到达的那条（`RunFinished` 已复位，事件还在信道里排队），渲染成 System 行并点亮 Working。
        if self.is_turning {
            self.transcript.push(TranscriptLine::User(text));
        } else {
            self.transcript.push(TranscriptLine::System(text));
            self.begin_working();
        }
        // 内容追加在**尾部** ⇒ 脱离底部时视窗原地不动（只置提示位）。
        self.note_appended_below();
    }

    /// 点亮 Working：回合开始时的四个状态位复位。
    fn begin_working(&mut self) {
        self.is_turning = true;
        self.abort_requested = false;
        self.turn_started_at = Some(Instant::now());
        self.current_round = None;
    }

    /// `ToolResult`：按 `ToolCallId` 回填对应 Tool 行；找不到则静默忽略（事件与 transcript 不同源也无所谓）。
    fn apply_tool_result(&mut self, id: &ToolCallId, result: &ToolResult) {
        if let Some(&idx) = self.tool_index.get(id)
            && let Some(TranscriptLine::Tool {
                result: slot,
                success,
                ..
            }) = self.transcript.get_mut(idx)
        {
            *slot = Some(result.content.clone());
            *success = !result.is_error;
        }
    }

    /// `ResponseTruncated`：非终局事件，只推一行警告（有工具调用时循环会**继续**）。
    fn apply_response_truncated(&mut self, dropped_tool_calls: usize) {
        let msg = if dropped_tool_calls == 0 {
            "model response was truncated (output limit reached)".to_string()
        } else {
            format!(
                "model response was truncated (output limit reached): \
                 {dropped_tool_calls} tool call(s) were NOT executed"
            )
        };
        self.transcript.push(TranscriptLine::System(msg));
        self.note_appended_below();
    }

    /// 本地提交一条输入：回显 + 进入 turn 态；返回被提交的文本（调用方负责包成 `Request::Prompt`）。
    pub fn begin_local_turn(&mut self, text: String) {
        // 仅**回合进行中**的提交需要登记待回声（它被排到后续回合，回声晚于本回合 `finish_turn`）；空闲提交的回声在其自身 `finish_turn` 之前到达。
        if self.is_turning {
            self.pending_echo_texts.push_back(text.clone());
        }
        self.transcript.push(TranscriptLine::User(text));
        // 下一条 UserMessage 事件就是这条 —— 抑制掉，避免出现两遍
        self.suppress_user_echo += 1;
        self.is_turning = true;
        self.abort_requested = false;
        self.turn_started_at = Some(Instant::now());
        self.current_round = None;
        self.working_dot = 0;
        self.follow = true;
        self.scroll_offset = 0;
    }

    /// 回显一条「稍后才会起回合」的用户输入（`/plan <任务>`）：只回显用户行 + 登记待回声，**不动回合态** —— 回合真开跑时由 `UserMessage` 回声认领（同排队提交的 ② 路径）；切换失败时也就不会把界面卡在 Working。
    pub fn note_queued_task(&mut self, text: String) {
        self.transcript.push(TranscriptLine::User(text.clone()));
        self.pending_echo_texts.push_back(text);
        self.follow = true;
    }

    /// 本地回显一条**回合中插话**（steering）：只回显，**不动回合态**（插话是本回合内的额外输入，重置时钟 / 轮号 / Ctrl-C 会让用户以为回合重开了），并靠 `suppress_user_echo` 抑制其回声。
    pub fn note_steered(&mut self, text: String) {
        self.transcript.push(TranscriptLine::User(text));
        self.transcript.push(TranscriptLine::System(
            "已插话：正在打断当前工具…".to_string(),
        ));
        self.suppress_user_echo += 1;
        // 插话真进上下文时（事件到达）补一行「已进入上下文」—— 那条被 suppress 的回声就是它。
        self.pending_steer_echo = true;
        // **提交即回到底部跟随**（与 `begin_local_turn` 同口径）：否则上翻过再插话的用户会被永久留在旧位置。
        self.follow = true;
        self.scroll_offset = 0;
    }

    /// 推进 Working 动画相位。
    pub fn tick_working(&mut self) {
        self.working_dot = (self.working_dot + 1) % WORKING_DOTS;
    }

    /// 输入变了就重算自动补全；文本与上次相同则**什么都不做**（Esc 关掉后不会因同一段文本又弹回来）。
    pub(crate) fn sync_completion(&mut self) {
        let text = self.input.text.clone();
        if self.completion_text.as_deref() == Some(text.as_str()) {
            return;
        }
        self.completion_text = Some(text);
        let auto = completion::auto_open_with_skills(
            &self.input.text,
            self.input.cursor,
            &self.view.skills,
            &self.view.agent.agents,
        );
        self.completion = auto;
    }

    /// 在状态行上挂一条短暂提示；同一时刻只有**一条**（后来的覆盖前面的，不排队：状态行只有一行）。
    pub fn note_status(&mut self, text: impl Into<String>) {
        self.note_status_for(text.into(), crate::app::STATUS_NOTE_TTL);
    }

    /// 同 [`note_status`](Self::note_status)，但存活时长由调用方给（复盘结果行持 3 秒）。
    pub fn note_status_for(&mut self, text: String, hold: std::time::Duration) {
        self.status_note = Some((text, Instant::now() + hold));
    }

    /// 清掉已到期的状态行提示（**由 `run.rs` 的每轮 tick 调**：渲染必须是时间的纯函数，否则逐帧断言无从写起）。
    pub fn expire_status_note(&mut self) {
        if self
            .status_note
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until)
        {
            self.status_note = None;
        }
    }

    /// Working 文案：`Working` + 1..=3 个点（状态行用）。
    pub fn working_text(&self) -> String {
        format!("Working{}", ".".repeat(1 + self.working_dot as usize))
    }

    /// 滚动上限（视觉行数）；顺带把滚动状态夹到有效范围（resize 后行号空间变了）。
    pub fn compute_max_scroll(&mut self, width: u16, height: u16) -> usize {
        crate::draw::max_scroll_offset(self, width, height)
    }

    /// 引言的行（布局的第 0 块）：布局同步与整段参考路径都经它取行；它属于对话内容（有行高、占滚动空间），极窄终端退回纯文字。
    pub(crate) fn intro_lines(&self, width: u16) -> Vec<ratatui::text::Line<'static>> {
        #[cfg(test)]
        if !self.show_intro {
            return Vec::new();
        }
        crate::draw::intro_lines(self, width as usize, self.theme.palette())
    }

    /// 同步布局并维护滚动状态，返回视窗顶部的**全局视觉行号**与滚动上限（帧路径与事件路径读**同一份**布局）；脱离底部时把 `scroll_offset` 加上尾部增量 Δ ⇒ 视窗原地不动。
    pub(crate) fn sync_scroll_state(
        &mut self,
        width: u16,
        height: u16,
        now: Instant,
    ) -> crate::layout::ScrollState {
        let (inner_w, inner_h) = crate::draw::chat_viewport(self, width, height);
        if inner_h == 0 {
            return crate::layout::ScrollState::default();
        }
        let (total_rows, width_changed) = {
            // 引言是布局的第 0 块（参与滚动）：按当前色板与内区宽现算。
            let intro = self.intro_lines(inner_w);
            let mut cache = self.md_cache.borrow_mut();
            let mut layout = self.layout.borrow_mut();
            let result = layout.sync(
                &self.transcript,
                &intro,
                &mut cache,
                self.thinking_visible,
                self.theme.palette(),
                inner_w,
                now,
            );
            (result.total_rows, result.width_changed)
        };

        // 增量补偿：内容在尾部增长 ⇒ 视窗原地不动；首次同步不补偿（没有上一帧的行号空间可对）。
        if let Some(previous) = self.last_total_rows
            && !self.follow
            && !width_changed
            && total_rows > previous
        {
            self.scroll_offset += total_rows - previous;
        }
        self.last_total_rows = Some(total_rows);

        let max_scroll = total_rows.saturating_sub(inner_h as usize);
        if self.follow {
            self.scroll_offset = 0;
            self.new_content_below = false;
        } else {
            self.scroll_offset = self.scroll_offset.min(max_scroll);
        }
        let top_row = max_scroll.saturating_sub(self.scroll_offset);
        crate::layout::ScrollState {
            max_scroll,
            top_row,
        }
    }

    /// 记「有新内容追加到**下方**」；只在**尾部追加**时调用，原地改写（工具结果回填）不算。
    fn note_appended_below(&mut self) {
        if !self.follow {
            self.new_content_below = true;
        }
    }

    /// 跳到**最新内容**（末尾）—— 恢复贴底跟随，并清掉「有新内容」提示。
    pub fn jump_to_end(&mut self) {
        // 跳转会改 `scroll_offset` ⇒ 旧选区的全局行号已对不上屏幕内容。
        self.selection.clear();
        self.scroll_offset = 0;
        self.follow = true;
        self.new_content_below = false;
    }

    /// 跳到**最早内容**（顶部）—— 脱离跟随。
    pub fn jump_to_start(&mut self, max_scroll: usize) {
        self.selection.clear();
        self.scroll_offset = max_scroll;
        self.follow = false;
    }

    /// 本回合已用秒数（回合未开始时为 0）。`draw.rs` 的状态行要用 ⇒ `pub(crate)`。
    pub(crate) fn turn_elapsed_secs(&self) -> f32 {
        self.turn_started_at
            .map(|t| t.elapsed().as_secs_f32())
            .unwrap_or(0.0)
    }

    /// 回合结束后的共同复位；**清空 `tool_index`**（同回合内 `ToolResult` 必先于 `RunFinished` 到达，留着只会跨回合单调增长）。
    fn finish_turn(&mut self) {
        // 该回合最后一条 assistant 到此定型：标记其缓存槽位「结束」，令下一次取用忽略节流、做一次完整渲染 —— 否则节流窗口内最后一段增量会永久不显示；**只在回合结算调一次**（每帧调等于缓存完全失效）。
        if let Some(idx) = self
            .transcript
            .iter()
            .rposition(|l| matches!(l, TranscriptLine::Assistant(_)))
        {
            self.md_cache.borrow_mut().finish(idx);
        }
        self.is_turning = false;
        self.abort_requested = false;
        self.turn_started_at = None;
        self.current_round = None;
        self.live_text_slot = None;
        self.suppress_user_echo = 0;
        self.pending_steer_echo = false;
        self.tool_index.clear();
        // **不**强制贴底：结算行已按「尾部追加」记过提示位，`follow` 自己管跟随。
    }

    /// 从 transcript 尾部弹掉**本次尝试**产生的 `Assistant` / `Thinking` / `Tool` 行（遇其他变体即停）；`Tool` 行必属**已提交**的轮次（`ToolCall` 只在响应完整收敛后发出），弹掉会让已执行的调用凭空消失；同时清 `tool_index`（残留映射指向已弹掉的下标）。
    fn discard_stream_attempt(&mut self) {
        let keep = self
            .transcript
            .iter()
            .rposition(|line| {
                !matches!(
                    line,
                    TranscriptLine::Assistant(_) | TranscriptLine::Thinking(_)
                )
            })
            .map_or(0, |pos| pos + 1);
        if keep == self.transcript.len() {
            return; // 尾部没有本次尝试的行：无扫描代价之外的副作用
        }
        // 两套缓存**互不知晓**，必须都显式作废：`md_cache` 按槽下标 + `(len, width)` 记忆；`layout` 的 `entry_sig` 对正文/思考只哈希**长度** ⇒ 等长重放会命中旧 memo。
        self.md_cache.borrow_mut().reset_from(keep);
        self.layout.borrow_mut().reset();
        self.transcript.truncate(keep);
        // 重放会把同一条消息的正文重新流一遍 ⇒ 上一游标指向的行已不存在（或即将被新行取代）。
        self.live_text_slot = None;
    }

    /// 流式增量：**按轮边界归并** —— `Thinking` 末尾同类型则追加（思考段天然是本轮的一段）；`Assistant` 本轮已有正文槽位就追加到**那一槽**（即使末尾是 `Thinking`）。
    fn append_stream(&mut self, text: String, kind: StreamKind) {
        match kind {
            StreamKind::Thinking => {
                if let Some(TranscriptLine::Thinking(buf)) = self.transcript.last_mut() {
                    buf.push_str(&text);
                } else {
                    self.transcript.push(TranscriptLine::Thinking(text));
                }
            }
            StreamKind::Assistant => {
                if let Some(slot) = self.live_text_slot {
                    if let Some(TranscriptLine::Assistant(buf)) = self.transcript.get_mut(slot) {
                        buf.push_str(&text);
                        self.note_appended_below();
                        return;
                    }
                    // 槽位已被弹掉（丢弃重放 / 整体替换）⇒ 退化为新起一条。
                    self.live_text_slot = None;
                }
                self.live_text_slot = Some(self.transcript.len());
                self.transcript.push(TranscriptLine::Assistant(text));
            }
        }
        // 流式增量追加在**尾部** ⇒ 脱离底部时视窗原地不动（只置提示位）。
        self.note_appended_below();
    }
}

#[derive(Clone, Copy)]
enum StreamKind {
    Assistant,
    Thinking,
}

/// 从 `Message` 里抽出可显示的文本（多个 Text 块用换行拼接）；`events.rs` 回显也用它，两边必须**同源**；`Image` 块渲染成一行 [`image_marker`]，绝不渲染字节。
pub(crate) fn message_text(message: &Message) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => parts.push(text.clone()),
            ContentBlock::Image { path, detail } => parts.push(image_marker(path, *detail)),
            // `ToolUse` / `ToolResult` 不显示（工具行由 `TranscriptLine::Tool` 承载）；`ContentBlock` 是 `#[non_exhaustive]` ⇒ 新变体须在此表态。
            _ => {}
        }
    }
    parts.join("\n")
}

/// 图片标记里路径的**字符**上限（不是显示宽度，只是防一条超长路径撑爆 transcript）。
const IMAGE_PATH_MAX_CHARS: usize = 120;

/// 一个 `Image` 块在文本里的唯一表示：`[image: /tmp/a.png (high)]`；**只显示路径与档位**，超长时从**尾部**保留并补 `…`。
pub(crate) fn image_marker(path: &str, detail: Option<ImageDetail>) -> String {
    let path = elide_middle(path, IMAGE_PATH_MAX_CHARS);
    match detail {
        Some(detail) => format!("[image: {path} ({})]", detail_label(detail)),
        None => format!("[image: {path}]"),
    }
}

/// 档位的文本形态：小写，与 [`ImageDetail`] 的 serde 形态一致（落盘为 `"high"`）。
fn detail_label(detail: ImageDetail) -> &'static str {
    match detail {
        ImageDetail::Low => "low",
        ImageDetail::High => "high",
        ImageDetail::Original => "original",
        ImageDetail::Auto => "auto",
    }
}

/// 按 **char 边界**保留尾部：超长时切掉开头并补 `…`（文件名在最末，切掉它等于让两条路径看起来一样）。
fn elide_middle(s: &str, max_chars: usize) -> String {
    let len = s.chars().count();
    if len <= max_chars {
        return s.to_string();
    }
    let tail: String = s.chars().skip(len - (max_chars - 1)).collect();
    format!("…{tail}")
}

/// 把一条 `Role::Harness` 消息渲染成一行 System 摘要（实时路径与 `/resume` 回放**共用**，两边必须画成同一行）；只取**首个非空行**。
pub(crate) fn harness_line(message: &Message) -> TranscriptLine {
    let text = message_text(message);
    let head = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("(empty)")
        .trim();
    TranscriptLine::System(format!("↓ {head}"))
}

/// 测试辅助：构造一条用户文本消息。
#[cfg(test)]
pub(crate) fn user_message(text: &str) -> Message {
    Message {
        role: ys_core::Role::User,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use ratatui::style::Color;
    use ys_core::{StopReason, ToolCall, ToolResult, Usage};
    use ys_protocol::Source;

    fn app() -> App {
        App::new(CodingView::for_test())
    }

    /// `App::new` 消费一次视图初值：`CodingView.thinking_visible = true` ⇒ App 为真。
    #[test]
    fn test_app_new_consumes_view_thinking_initial() {
        let mut view = CodingView::for_test();
        assert!(!view.thinking_visible, "for_test 默认隐藏");
        view.thinking_visible = true;
        let a = App::new(view);
        assert!(a.thinking_visible, "启动初值应进 App");
    }

    /// `App::new` 消费一次 `CodingView.theme` 作为运行期初值（持久化闭环在 UI 侧的最后一米）。
    #[test]
    fn test_app_new_consumes_view_theme_initial() {
        let mut view = CodingView::for_test();
        assert_eq!(view.theme, ThemeKind::default(), "for_test 默认主题");
        view.theme = ThemeKind::Nord;
        let a = App::new(view);
        assert_eq!(a.theme, ThemeKind::Nord, "启动初值应进 App");
    }

    /// 运行期 `Outbound::View` 快照**不覆盖** `theme` —— 与 `thinking_visible` 同一纪律。
    #[test]
    fn test_view_snapshot_does_not_override_theme() {
        let mut a = app();
        a.set_theme(ThemeKind::Nord);
        let mut snapshot = CodingView::for_test();
        snapshot.theme = ThemeKind::EverforestDark;
        a.apply_outbound(ys_protocol::Outbound::View(snapshot));
        assert_eq!(a.theme, ThemeKind::Nord, "快照不得覆盖运行期真值");
    }

    /// 运行期 `Outbound::View` 快照**不覆盖** `thinking_visible` —— UI 自身才是真值。
    #[test]
    fn test_view_snapshot_does_not_override_thinking() {
        let mut a = app();
        a.thinking_visible = true;
        let mut snapshot = CodingView::for_test();
        snapshot.thinking_visible = false;
        a.apply_outbound(Outbound::View(snapshot));
        assert!(a.thinking_visible, "快照不得覆盖运行期真值");
    }

    /// **异步子 agent 的结果到达**：渲染一行系统提示（含句柄与摘要首行），且**不结束回合**（非终局事件）。
    #[test]
    fn deferred_result_renders_one_line_and_keeps_turn_running() {
        let mut a = app();
        // 模拟「回合进行中」：`RoundStarted` 只设轮号、不置 `is_turning`。
        a.begin_local_turn("先问一句".into());
        assert!(a.is_turning, "先确认处于回合内");

        let long = format!("首行摘要\n{}", "填充内容".repeat(500));
        a.apply_event(env(AgentEvent::DeferredResult {
            handle: "sa1".into(),
            message: Message {
                role: Role::User,
                content: vec![ContentBlock::Text { text: long }],
            },
        }));

        let last = a.transcript.last().expect("应有新行");
        match last {
            TranscriptLine::System(s) => {
                assert!(s.contains("sa1"), "必须标明是哪个后台任务：{s}");
                assert!(s.contains("首行摘要"), "应带上摘要首行：{s}");
                assert!(
                    !s.contains("填充内容"),
                    "只显示首行（摘要有 8 KiB 上限，整段会刷屏）：{s}"
                );
                assert!(s.lines().count() <= 1, "必须压成一行：{s}");
            }
            other => panic!("应是 System 行，得到 {other:?}"),
        }
        assert!(a.is_turning, "非终局事件不得结束回合");
    }

    fn env(event: AgentEvent) -> Envelope {
        Envelope::new(Source::agent(), 1, event)
    }

    /// 测试辅助：构造一条 `Role::Harness` 文本消息（后台命令 / 子 agent 的结果）。
    fn harness_message(text: &str) -> Message {
        Message {
            role: Role::Harness,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// `Role::Harness` 的 `UserMessage` **一律**画成 System 行，且标志着一个回合的开始（点亮 Working）。
    #[test]
    fn harness_user_message_renders_system_line_not_user() {
        let mut a = app();
        let message = harness_message("后台命令完成：cargo test\n第二行输出，不追进 transcript");

        a.apply_event(env(AgentEvent::UserMessage {
            message: message.clone(),
        }));
        match a.transcript.last().expect("应有新行") {
            TranscriptLine::System(s) => {
                assert_eq!(s, "↓ 后台命令完成：cargo test", "带 ↓ 前缀 + 只取首行");
            }
            other => panic!("应是 System 行，得到 {other:?}"),
        }
        assert!(
            !a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::User(_))),
            "不得出现用户行：{:?}",
            a.transcript
        );
        assert!(a.is_turning, "harness 消息标志一个回合开始 ⇒ 点亮 Working");

        // 回合进行中：不得被归进 steering 的用户行分支。
        let mut b = app();
        b.begin_local_turn("first".into());
        let before = b.transcript.len();
        b.apply_event(env(AgentEvent::UserMessage { message }));
        assert_eq!(b.transcript.len(), before + 1, "回合内也得产出一行");
        match b.transcript.last().expect("应有新行") {
            TranscriptLine::System(s) => assert!(s.starts_with("↓ "), "got {s}"),
            other => panic!("应是 System 行，得到 {other:?}"),
        }
    }

    /// **`Harness` 不参与回显抑制**：它是个回合的开始，不是用户提交的回声 —— 否则会白白吃掉一次抑制额度，紧接着的用户回声被画**第二遍**。
    #[test]
    fn harness_message_does_not_consume_echo_suppression() {
        let mut a = app();
        a.begin_local_turn("你好".into());
        assert_eq!(a.suppress_user_echo, 1);
        let before = a.transcript.len();

        a.apply_event(env(AgentEvent::UserMessage {
            message: harness_message("子 agent 结果回来了"),
        }));
        assert_eq!(a.transcript.len(), before + 1, "Harness 必须照常渲染");
        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(_))),
            "应是 System 行：{:?}",
            a.transcript
        );
        assert_eq!(a.suppress_user_echo, 1, "Harness 不得消耗抑制额度");

        // 紧随其后的用户回声仍被抑制 —— 额度还在。
        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("你好"),
        }));
        assert_eq!(a.transcript.len(), before + 1, "用户回声被抑制，不重复画");
        assert_eq!(a.suppress_user_echo, 0);
    }

    /// **两条路径一致**：同一条 `Harness` 消息，`apply_event` 的尾行与 `replay_lines` 的唯一一行必须**相等**。
    #[test]
    fn live_and_replay_render_harness_identically() {
        let message = harness_message("\n  \n  后台命令 sa7 完成  \n第二行\n");

        let mut a = app();
        a.apply_event(env(AgentEvent::UserMessage {
            message: message.clone(),
        }));
        let live = a.transcript.last().expect("应有新行").clone();

        let replayed = replay_lines(&[message]);
        assert_eq!(replayed.len(), 1, "回放恰好一行：{replayed:?}");
        assert_eq!(live, replayed[0], "两条路径必须画成同一行");
    }

    /// 指定回合号的信封 —— 用于构造跨回合的序列（回声关联凭 `Envelope.turn`）。
    fn env_at(turn: u32, event: AgentEvent) -> Envelope {
        Envelope::new(Source::agent(), turn, event)
    }

    fn run_finished(turn: u32) -> Envelope {
        env_at(
            turn,
            AgentEvent::RunFinished {
                stop_reason: StopReason::Completed,
                usage: Usage::default(),
                rounds: 1,
            },
        )
    }

    fn text_delta(text: &str) -> Envelope {
        env(AgentEvent::ModelTextDelta { text: text.into() })
    }

    fn tool_call(id: &str, name: &str, args: serde_json::Value) -> Envelope {
        env(AgentEvent::ToolCall {
            call: ToolCall {
                id: ToolCallId(id.into()),
                name: name.into(),
                arguments: args,
            },
        })
    }

    fn tool_result(id: &str, content: &str, is_error: bool) -> Envelope {
        env(AgentEvent::ToolResult {
            id: ToolCallId(id.into()),
            result: ToolResult::text(content, is_error),
        })
    }

    #[test]
    fn test_text_deltas_append_into_one_assistant_line() {
        let mut a = app();
        for t in ["Hel", "lo ", "world"] {
            a.apply_event(text_delta(t));
        }
        assert_eq!(a.transcript.len(), 1, "多个 delta 合成一条");
        match &a.transcript[0] {
            TranscriptLine::Assistant(s) => assert_eq!(s, "Hello world"),
            other => panic!("expected Assistant, got {other:?}"),
        }
    }

    #[test]
    fn test_thinking_deltas_append_into_one_thinking_line() {
        let mut a = app();
        a.apply_event(env(AgentEvent::ModelThinkingDelta { text: "嗯".into() }));
        a.apply_event(env(AgentEvent::ModelThinkingDelta { text: "…".into() }));
        assert_eq!(a.transcript.len(), 1);
        match &a.transcript[0] {
            TranscriptLine::Thinking(s) => assert_eq!(s, "嗯…"),
            other => panic!("expected Thinking, got {other:?}"),
        }
    }

    /// assistant 与 thinking 交替时，**思考段**必须单独成条，而**正文**仍归并成一条（与回放同口径）。
    #[test]
    fn test_assistant_and_thinking_do_not_merge() {
        let mut a = app();
        a.apply_event(text_delta("answer"));
        a.apply_event(env(AgentEvent::ModelThinkingDelta { text: "hmm".into() }));
        a.apply_event(text_delta("more"));
        assert_eq!(a.transcript.len(), 2, "正文归并成一条，思考单独成条");
        assert!(matches!(&a.transcript[0], TranscriptLine::Assistant(s) if s == "answermore"));
        assert!(matches!(&a.transcript[1], TranscriptLine::Thinking(s) if s == "hmm"));
    }

    /// 正文归并的**边界**：`RoundStarted` 之后到达的正文必须新起一条（否则下一轮正文接进上一轮，与回放不一致）。
    #[test]
    fn test_round_boundary_starts_new_assistant_line() {
        let mut a = app();
        a.apply_event(text_delta("第一轮"));
        a.apply_event(env(AgentEvent::RoundStarted { round: 2 }));
        a.apply_event(text_delta("第二轮"));
        let texts: Vec<&str> = a
            .transcript
            .iter()
            .filter_map(|l| match l {
                TranscriptLine::Assistant(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["第一轮", "第二轮"], "跨轮不得归并");
    }

    /// 丢弃重放后，重放的正文不得接进**已被弹掉**的那条（槽位已不存在）；也不得回退到上一条 `Assistant`。
    #[test]
    fn test_discard_then_replay_starts_fresh_assistant_line() {
        let mut a = app();
        a.apply_event(text_delta("上一轮正文"));
        a.apply_event(env(AgentEvent::RunFinished {
            stop_reason: StopReason::Completed,
            usage: Usage::default(),
            rounds: 1,
        }));
        a.apply_event(text_delta("本次尝试"));
        a.apply_event(env(AgentEvent::ModelStreamDiscarded {
            reason: "retry".into(),
        }));
        a.apply_event(text_delta("重放正文"));
        let texts: Vec<&str> = a
            .transcript
            .iter()
            .filter_map(|l| match l {
                TranscriptLine::Assistant(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["上一轮正文", "重放正文"], "重放不得接进上一轮");
    }

    /// `ModelStreamDiscarded`：本轮 `Thinking` / `Assistant` / `Tool` 行**全部弹掉**，边界外行不动，`tool_index` 清空，且 `is_turning` 仍为真。
    #[test]
    fn test_stream_discarded_pops_current_attempt_lines() {
        let mut a = app();
        // 上一回合留下的一行 —— 作废不得跨过它。
        a.apply_event(text_delta("上一回合"));
        a.apply_event(env(AgentEvent::RunFinished {
            stop_reason: StopReason::Completed,
            rounds: 1,
            usage: Usage::default(),
        }));
        a.begin_local_turn("再来一次".into());
        let baseline = a.transcript.clone();

        a.apply_event(env(AgentEvent::ModelThinkingDelta {
            text: "先想".into(),
        }));
        a.apply_event(text_delta("半句"));
        assert_eq!(a.transcript.len(), baseline.len() + 2, "本轮两条已渲染");

        a.apply_event(env(AgentEvent::ModelStreamDiscarded {
            reason: "provider stream error".into(),
        }));

        assert_eq!(
            a.transcript.len(),
            baseline.len(),
            "本轮的 Thinking / Assistant 行全部消失：{:?}",
            a.transcript
        );
        assert_eq!(a.transcript, baseline, "边界外的行必须丝毫不动");
        assert!(a.is_turning, "非终局事件不得结束回合");
    }

    /// **已提交轮次的工具行不得被弹掉** —— `ToolCall` 只在该轮响应**完整收敛**后才发出，而 discard 发生在下一次尝试之前。
    #[test]
    fn test_stream_discarded_keeps_committed_tool_lines() {
        let mut a = app();
        a.begin_local_turn("问".into());

        // 已提交的一轮：工具调用 + 结果。
        a.apply_event(tool_call(
            "c1",
            "read",
            serde_json::json!({"path": "src/x.rs"}),
        ));
        a.apply_event(tool_result("c1", "file body", false));
        let committed = a.transcript.clone();
        assert_eq!(a.tool_index.len(), 1);

        // 下一轮开始流式，随后断流。
        a.apply_event(env(AgentEvent::ModelThinkingDelta {
            text: "先想".into(),
        }));
        a.apply_event(text_delta("半句"));
        a.apply_event(env(AgentEvent::ModelStreamDiscarded {
            reason: "provider stream error".into(),
        }));

        assert_eq!(a.transcript, committed, "已提交的工具行必须原样保留");
        assert_eq!(a.tool_index.len(), 1, "映射也不得清空");
        match a.transcript.last() {
            Some(TranscriptLine::Tool { result, .. }) => {
                assert_eq!(result.as_deref(), Some("file body"))
            }
            other => panic!("expected committed Tool line, got {other:?}"),
        }
    }

    /// 作废时必须同时作废**布局记忆** —— `entry_sig` 只哈希**长度**，等长重放会在旧 memo 上命中（本用例用同长度不同文本砸中这条路径）。
    #[test]
    fn test_stream_discard_resets_layout_memo() {
        let mut a = app();
        a.begin_local_turn("问".into());

        // 先渲染一次：把带“旧作”的条目写进 layout 的 memo。
        a.apply_event(env(AgentEvent::ModelThinkingDelta {
            text: "旧思".into(),
        }));
        a.apply_event(text_delta("旧作"));
        let _ = rendered_fgs(&mut a);

        // 断流后重放同长度文本。
        a.apply_event(env(AgentEvent::ModelStreamDiscarded {
            reason: "provider stream error".into(),
        }));
        a.apply_event(env(AgentEvent::ModelThinkingDelta {
            text: "新思".into(),
        }));
        a.apply_event(text_delta("新作"));

        a.sync_scroll_state(80, 40, Instant::now());
        let layout = a.layout.borrow();
        let total = layout.total_rows();
        let window = layout.window(0, total.max(1));
        let screen: String = window.lines.iter().map(|line| line.to_string()).collect();
        // 渲染路径在行内插入零宽空格（换行保护），比较前去掉。
        let screen = screen.replace('\u{200b}', "");
        assert!(
            screen.contains("新作") && !screen.contains("旧作"),
            "布局记忆未作废 ⇒ 屏上仍是旧文本；screen = {screen:?}"
        );
    }

    /// 作废后重放：屏幕上**只剩重放的那一份**，且 `ToolResult` 仍能按同一 `ToolCallId` 回填到**重放后**的新行。
    #[test]
    fn test_replay_after_discard_leaves_only_one_copy() {
        let mut a = app();
        a.begin_local_turn("问".into());

        a.apply_event(env(AgentEvent::ModelThinkingDelta {
            text: "旧思考".into(),
        }));
        a.apply_event(text_delta("作品"));
        a.apply_event(env(AgentEvent::ModelStreamDiscarded {
            reason: "provider stream error".into(),
        }));

        a.apply_event(env(AgentEvent::ModelThinkingDelta {
            text: "新思考".into(),
        }));
        a.apply_event(text_delta("完成"));
        a.apply_event(tool_call(
            "c1",
            "read",
            serde_json::json!({"path": "src/x.rs"}),
        ));
        a.apply_event(tool_result("c1", "file body", false));

        let rendered: Vec<String> = a
            .transcript
            .iter()
            .map(|line| match line {
                TranscriptLine::User(s)
                | TranscriptLine::Assistant(s)
                | TranscriptLine::Thinking(s)
                | TranscriptLine::System(s)
                | TranscriptLine::Error(s) => s.clone(),
                TranscriptLine::Tool { summary, .. } => format!("[tool] {summary}"),
                TranscriptLine::Summary { .. } => "[summary]".into(),
            })
            .collect();
        assert_eq!(
            rendered,
            vec![
                "问".to_string(),
                "新思考".into(),
                "完成".into(),
                "[tool] src/x.rs".into(),
            ],
            "旧尝试的思考 / 正文一行不得留在屏上；重放后的工具行正常渲染"
        );
        match &a.transcript[1] {
            TranscriptLine::Thinking(t) => assert_eq!(t, "新思考"),
            other => panic!("expected Thinking, got {other:?}"),
        }
        match &a.transcript[3] {
            TranscriptLine::Tool { result, .. } => {
                assert_eq!(result.as_deref(), Some("file body"), "工具结果应回填到该行")
            }
            other => panic!("expected Tool, got {other:?}"),
        }
    }

    #[test]
    fn test_tool_call_then_result_backfills_by_id() {
        let mut a = app();
        a.apply_event(tool_call(
            "c1",
            "read",
            serde_json::json!({"path": "src/x.rs"}),
        ));
        a.apply_event(tool_call(
            "c2",
            "bash",
            serde_json::json!({"command": "ls"}),
        ));
        a.apply_event(tool_result("c1", "file body", false));

        assert_eq!(a.transcript.len(), 2, "两条 Tool 行");
        match &a.transcript[0] {
            TranscriptLine::Tool {
                id,
                name,
                summary,
                result,
                success,
            } => {
                assert_eq!(id, &ToolCallId("c1".into()));
                assert_eq!(name, "read");
                assert_eq!(summary, "src/x.rs");
                assert_eq!(result.as_deref(), Some("file body"));
                assert!(*success);
            }
            other => panic!("expected Tool, got {other:?}"),
        }
        // 未回填的那条保持 None
        match &a.transcript[1] {
            TranscriptLine::Tool { result, .. } => assert!(result.is_none()),
            other => panic!("expected Tool, got {other:?}"),
        }
    }

    /// 乱序回填（结果先于/晚于其它工具）不得串行 —— 靠 `tool_index`，不靠「末尾」。
    #[test]
    fn test_tool_result_backfills_correct_index_regardless_of_order() {
        let mut a = app();
        a.apply_event(tool_call("a", "read", serde_json::json!({"path": "A"})));
        a.apply_event(tool_call("b", "read", serde_json::json!({"path": "B"})));
        a.apply_event(tool_result("b", "B-body", false));
        a.apply_event(tool_result("a", "A-body", true));

        let a_path = match &a.transcript[0] {
            TranscriptLine::Tool {
                summary,
                result,
                success,
                ..
            } => (summary.clone(), result.clone(), *success),
            other => panic!("expected Tool, got {other:?}"),
        };
        let b_path = match &a.transcript[1] {
            TranscriptLine::Tool {
                summary,
                result,
                success,
                ..
            } => (summary.clone(), result.clone(), *success),
            other => panic!("expected Tool, got {other:?}"),
        };
        assert_eq!(a_path, ("A".into(), Some("A-body".into()), false));
        assert_eq!(b_path, ("B".into(), Some("B-body".into()), true));
    }

    #[test]
    fn test_tool_result_for_unknown_id_is_ignored() {
        let mut a = app();
        a.apply_event(tool_result("nope", "body", false));
        assert!(a.transcript.is_empty(), "无处回填 → 静默忽略");
    }

    /// 同一 `ToolCallId` 重复（模型重放）—— **钉住已知取舍**：映射被后一条覆盖，首条 Tool 行永远拿不到结果。
    #[test]
    fn test_duplicate_tool_call_id_overwrites_mapping() {
        let mut a = app();
        a.apply_event(tool_call(
            "dup",
            "read",
            serde_json::json!({"path": "first"}),
        ));
        a.apply_event(tool_call(
            "dup",
            "read",
            serde_json::json!({"path": "second"}),
        ));
        assert_eq!(a.transcript.len(), 2, "两条 Tool 行都在");
        assert_eq!(
            a.tool_index.get(&ToolCallId("dup".into())),
            Some(&1),
            "映射指向后出现的那条"
        );

        a.apply_event(tool_result("dup", "body", false));
        match &a.transcript[0] {
            TranscriptLine::Tool { result, .. } => {
                assert!(result.is_none(), "首条被覆盖后拿不到结果")
            }
            other => panic!("expected Tool, got {other:?}"),
        }
        match &a.transcript[1] {
            TranscriptLine::Tool {
                summary,
                result,
                success,
                ..
            } => {
                assert_eq!(summary, "second", "回填的是第二条");
                assert_eq!(result.as_deref(), Some("body"));
                assert!(*success, "is_error=false → success");
            }
            other => panic!("expected Tool, got {other:?}"),
        }
    }

    /// 回合结束必须清空 `tool_index`（否则跨回合单调增长）。
    #[test]
    fn test_tool_index_cleared_at_turn_end() {
        let mut a = app();
        a.begin_local_turn("q".into());
        a.apply_event(tool_call("c1", "read", serde_json::json!({"path": "x"})));
        a.apply_event(tool_result("c1", "body", false));
        assert_eq!(a.tool_index.len(), 1);
        a.apply_event(env(AgentEvent::RunFinished {
            stop_reason: StopReason::Completed,
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Default::default()
            },
            rounds: 1,
        }));
        assert!(a.tool_index.is_empty(), "RunFinished 清空 tool_index");
        // Tool 行本身保留，回填已生效
        assert!(matches!(
            a.transcript
                .iter()
                .find(|l| matches!(l, TranscriptLine::Tool { .. })),
            Some(TranscriptLine::Tool {
                result: Some(_),
                ..
            })
        ));

        // 失败路径同样清空
        a.begin_local_turn("q2".into());
        a.apply_event(tool_call("c2", "read", serde_json::json!({"path": "y"})));
        a.apply_event(env(AgentEvent::RunFailed {
            error: "boom".into(),
        }));
        assert!(a.tool_index.is_empty(), "RunFailed 也清空");
    }

    /// **N7**：`RunFinished{NoOutput}` ⇒ transcript 出现一条**可见的 System 说明**，且回合正常收尾。
    #[test]
    fn test_no_output_turn_pushes_visible_system_note() {
        let mut a = app();
        a.begin_local_turn("q".into());
        a.apply_event(env(AgentEvent::RunFinished {
            stop_reason: StopReason::NoOutput,
            usage: Usage::default(),
            rounds: 1,
        }));
        assert!(!a.is_turning, "终局事件必须复位 turn 态");
        let note = a.transcript.iter().find_map(|l| match l {
            TranscriptLine::System(s) => Some(s.clone()),
            _ => None,
        });
        assert!(
            note.as_deref().is_some_and(|s| s.contains("可见内容")),
            "NoOutput 必须推一条可见 System 说明；transcript={:?}",
            a.transcript
        );
        assert!(
            a.transcript.iter().any(|l| matches!(
                l,
                TranscriptLine::Summary {
                    stop: StopReason::NoOutput,
                    ..
                }
            )),
            "Summary 行应记录 NoOutput"
        );
    }

    /// 反向：正常 `Completed` **不得**多出「空产出」提示。
    #[test]
    fn completed_turn_does_not_push_no_output_note() {
        let mut a = app();
        a.begin_local_turn("q".into());
        a.apply_event(env(AgentEvent::RunFinished {
            stop_reason: StopReason::Completed,
            usage: Usage::default(),
            rounds: 1,
        }));
        assert!(
            !a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("可见内容"))),
            "Completed 不得带空产出提示；transcript={:?}",
            a.transcript
        );
    }

    /// 清空之后迟到的（跨回合）`ToolResult` 只被静默忽略：不 panic、不写错行。
    #[test]
    fn test_late_tool_result_after_turn_end_is_ignored() {
        let mut a = app();
        a.begin_local_turn("q".into());
        a.apply_event(tool_call("c1", "read", serde_json::json!({"path": "x"})));
        a.apply_event(env(AgentEvent::RunFailed {
            error: "boom".into(),
        }));
        a.apply_event(tool_result("c1", "late", false));
        assert!(
            matches!(
                a.transcript
                    .iter()
                    .find(|l| matches!(l, TranscriptLine::Tool { .. })),
                Some(TranscriptLine::Tool { result: None, .. })
            ),
            "回合结束后的迟到结果不回填：{:?}",
            a.transcript
        );
    }

    /// 本地回显抑制：提交后进来的那条 `UserMessage` 不得再 push 一遍。
    #[test]
    fn test_suppress_user_echo_skips_exactly_one() {
        let mut a = app();
        a.begin_local_turn("你好".into());
        assert_eq!(a.suppress_user_echo, 1);

        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("你好"),
        }));
        assert_eq!(a.transcript.len(), 1, "事件里那条被抑制，不重复");
        assert_eq!(a.suppress_user_echo, 0);
        assert!(matches!(&a.transcript[0], TranscriptLine::User(s) if s == "你好"));
    }

    /// 抑制用尽后的 `UserMessage`（steering 插话）必须**正常显示**。
    #[test]
    fn test_steering_user_message_after_echo_is_shown() {
        let mut a = app();
        a.begin_local_turn("first".into());
        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("first"),
        }));
        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("插话"),
        }));
        assert_eq!(a.transcript.len(), 2);
        assert!(matches!(&a.transcript[1], TranscriptLine::User(s) if s == "插话"));
    }

    /// `is_turning == false` 时到达的非回显 `UserMessage` 渲染成 `System` 行，并**点亮 Working**；判别式只读 `is_turning`，绝不按内容匹配。
    #[test]
    fn test_non_echo_user_message_while_idle_is_review_system_line() {
        let mut a = app();
        a.follow = false;
        assert!(!a.is_turning, "前置：不在 turn 态（主回合已 RunFinished）");
        assert!(a.turn_started_at.is_none());

        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("复核：任务真的完成了吗？"),
        }));

        assert_eq!(a.transcript.len(), 1);
        match &a.transcript[0] {
            TranscriptLine::System(s) => assert_eq!(s, "复核：任务真的完成了吗？"),
            other => panic!("expected System, got {other:?}"),
        }
        assert!(a.is_turning, "复核回合同样是一个回合 ⇒ 点亮 Working");
        assert!(a.turn_started_at.is_some(), "复核回合 elapsed 从此刻起算");
        assert!(
            !a.follow,
            "新内容到达**不得**把视窗拽回底部（视窗原地不动）"
        );
        assert!(a.new_content_below, "脱离底部时提示「下方有新内容」");
    }

    /// **回归护栏**：`is_turning == true` 时到达的非回显 `UserMessage` 仍是**用户行**（轮边界 steering 插话），且回合态不被改动。
    #[test]
    fn test_steering_user_message_is_still_user_line_regardless() {
        let mut a = app();
        a.begin_local_turn("first".into());
        let started_before = a.turn_started_at;
        assert!(a.is_turning);

        // 显式造出「非回显」的情形：重置抑制计数，使这条 UserMessage 不走 echo 分支。
        a.suppress_user_echo = 0;
        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("插话：顺便改下这里"),
        }));

        assert_eq!(a.transcript.len(), 2, "User(first) + User(插话)");
        assert!(
            matches!(&a.transcript[1], TranscriptLine::User(s) if s == "插话：顺便改下这里"),
            "steering 插话仍是用户行：{:?}",
            a.transcript
        );
        assert!(a.is_turning, "steering 不改变 is_turning");
        assert_eq!(
            a.turn_started_at, started_before,
            "steering 不动 turn_started_at"
        );
    }

    /// 回显路径不受影响：抑制计数未耗尽时投 `UserMessage` ⇒ 仍被跳过，且**不**进入任何渲染分支。
    #[test]
    fn test_echo_suppression_path_unaffected_by_discriminant() {
        let mut a = app();
        a.begin_local_turn("你好".into());
        assert_eq!(a.suppress_user_echo, 1);
        let started_before = a.turn_started_at;

        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("你好"),
        }));

        assert_eq!(a.transcript.len(), 1, "事件里那条被抑制，不重复");
        assert_eq!(a.suppress_user_echo, 0);
        assert!(a.is_turning, "回显抑制不改 turn 态");
        assert_eq!(a.turn_started_at, started_before);
    }

    /// **回归护栏**：回合中提交的消息排到后续回合，其回声抵达时抑制计数已清零 —— 不凭**提交文本**认领就会把用户自己的话误标成 `System`。
    #[test]
    fn test_queued_submission_echo_is_not_mislabeled_as_system() {
        let mut a = app();

        // 回合 A：空闲提交 "A"（其回声由 suppress 抑制）
        a.begin_local_turn("A".into());
        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("A"),
        }));
        assert_eq!(a.suppress_user_echo, 0, "A 的回声已消耗抑制计数");

        // 回合 A 仍进行中：用户再提交 "B" —— 排队等下一回合
        a.begin_local_turn("B".into());
        assert_eq!(a.suppress_user_echo, 1);

        // 回合 A 收尾（turn 1）
        a.apply_event(run_finished(1));
        assert!(!a.is_turning, "A 的 RunFinished 复位 turn 态");
        assert_eq!(a.suppress_user_echo, 0, "finish_turn 清零抑制计数");

        // 回合 B 开始（turn 2）：其 UserMessage("B") 此刻才到
        a.apply_event(env_at(
            2,
            AgentEvent::UserMessage {
                message: user_message("B"),
            },
        ));

        assert!(
            !a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s == "B")),
            "用户自己的话不得被误标成 System：{:?}",
            a.transcript
        );
        assert_eq!(
            a.transcript
                .iter()
                .filter(|l| matches!(l, TranscriptLine::User(s) if s == "B"))
                .count(),
            1,
            "本地那条 User(B) 已在，回声不得再画一遍：{:?}",
            a.transcript
        );
        assert!(a.is_turning, "回声抵达即回合 B 开始 ⇒ 点亮 Working");
    }

    /// 连排两条：推定回合依次 +1、+2，两条回声都被各自认领 —— 均不重复画、不误标。
    #[test]
    fn test_consecutive_queued_submissions_are_both_claimed() {
        let mut a = app();
        a.begin_local_turn("A".into()); // 空闲提交：推定 turn 1
        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("A"),
        }));
        assert_eq!(a.suppress_user_echo, 0);

        // 回合 A 进行中连排两条
        a.begin_local_turn("B".into()); // 推定 turn 2
        a.begin_local_turn("C".into()); // 紧随其后：推定 turn 3
        assert_eq!(a.suppress_user_echo, 2);

        a.apply_event(run_finished(1)); // 回合 A 收尾
        a.apply_event(env_at(
            2,
            AgentEvent::UserMessage {
                message: user_message("B"),
            },
        ));
        a.apply_event(run_finished(2)); // 回合 B 收尾
        a.apply_event(env_at(
            3,
            AgentEvent::UserMessage {
                message: user_message("C"),
            },
        ));

        for text in ["B", "C"] {
            assert_eq!(
                a.transcript
                    .iter()
                    .filter(|l| matches!(l, TranscriptLine::User(s) if s == text))
                    .count(),
                1,
                "{text}：本地一条，回声不再画：{:?}",
                a.transcript
            );
            assert!(
                !a.transcript
                    .iter()
                    .any(|l| matches!(l, TranscriptLine::System(s) if s == text)),
                "{text}：不得被误标成 System：{:?}",
                a.transcript
            );
        }
    }

    /// 回声抵达即视为**该回合开始**（点亮 Working），于是该回合中再提交的消息仍被正确判为「排队提交」。
    #[test]
    fn test_queued_turn_stays_turning_so_further_submissions_are_claimed() {
        let mut a = app();
        // A：空闲提交 → turn 1
        a.begin_local_turn("A".into());
        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("A"),
        }));
        // B：A 进行中提交 → 排队，推定 turn 2
        a.begin_local_turn("B".into());
        // A 收尾
        a.apply_event(run_finished(1));
        // B 的回声（turn 2）：认领并点亮
        a.apply_event(env_at(
            2,
            AgentEvent::UserMessage {
                message: user_message("B"),
            },
        ));
        assert!(a.is_turning, "B 回合由此开始");
        assert!(
            a.turn_started_at.is_some(),
            "认领回声即点亮 turn_started_at（Working 计时的另一半）"
        );

        // B 进行中再提交 C → 推定 turn 3
        a.begin_local_turn("C".into());
        // B 收尾
        a.apply_event(run_finished(2));
        // C 的回声（turn 3）：应被认领，不误标
        a.apply_event(env_at(
            3,
            AgentEvent::UserMessage {
                message: user_message("C"),
            },
        ));

        assert!(
            !a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s == "C")),
            "C 不得被误标成 System：{:?}",
            a.transcript
        );
        assert_eq!(
            a.transcript
                .iter()
                .filter(|l| matches!(l, TranscriptLine::User(s) if s == "C"))
                .count(),
            1,
            "{:?}",
            a.transcript
        );
    }

    /// transcript 一行的「形状」签名：只区分变体与文本，忽略 `Summary` 的 `elapsed_secs`（不可逐字节 fixture）。
    fn line_shape(line: &TranscriptLine) -> String {
        match line {
            TranscriptLine::User(s) => format!("User({s})"),
            TranscriptLine::System(s) => format!("System({s})"),
            TranscriptLine::Summary { .. } => "Summary".to_string(),
            other => format!("{other:?}"),
        }
    }

    /// **回归护栏（碰撞场景）**：复核回合会占一个回合号、把排队提交的真实回合号挤后一格 ⇒ 凭**提交文本**（而非回合号）认领回声才能把二者分开。
    #[test]
    fn test_queued_submission_survives_colliding_review_turn() {
        const REVIEW: &str = "复核：原始需求真的都完成了吗？";
        let mut a = app();

        // turn 1：空闲提交 "A"（其回声由 suppress 抑制）
        a.begin_local_turn("A".into());
        a.apply_event(env_at(
            1,
            AgentEvent::UserMessage {
                message: user_message("A"),
            },
        ));
        assert_eq!(a.suppress_user_echo, 0, "A 的回声已消耗抑制计数");

        // turn 1 仍进行中：提交 "B" —— 排队等后续回合，登记其文本
        a.begin_local_turn("B".into());
        assert_eq!(a.suppress_user_echo, 1);

        // turn 1 收尾（StopReason::Completed + rounds >= 5 ⇒ app 侧触发复核）
        a.apply_event(env_at(
            1,
            AgentEvent::RunFinished {
                stop_reason: StopReason::Completed,
                usage: Usage::default(),
                rounds: 5,
            },
        ));
        assert!(!a.is_turning, "turn 1 收尾复位 turn 态");

        // turn 2：复核回合的 UserMessage（文案与 "B" 不等 ⇒ 不得被当回声认领）
        a.apply_event(env_at(
            2,
            AgentEvent::UserMessage {
                message: user_message(REVIEW),
            },
        ));
        // turn 2 收尾
        a.apply_event(run_finished(2));

        // turn 3："B" 的真实回声（回合号因复核后移一格）
        a.apply_event(env_at(
            3,
            AgentEvent::UserMessage {
                message: user_message("B"),
            },
        ));

        let shapes: Vec<String> = a.transcript.iter().map(line_shape).collect();
        assert_eq!(
            shapes,
            vec![
                "User(A)".to_string(),
                "User(B)".to_string(),
                "Summary".to_string(),
                format!("System({REVIEW})"),
                "Summary".to_string(),
            ],
            "逐行形状：{:?}",
            a.transcript
        );
        // 至少这三条显式钉住验收口径
        assert!(
            a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s == REVIEW)),
            "复核提示必须可见（不得被当迟到回声吞掉）：{:?}",
            a.transcript
        );
        assert!(
            !a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s == "B")),
            "用户自己的话不得被误标成 System：{:?}",
            a.transcript
        );
        assert_eq!(
            a.transcript
                .iter()
                .filter(|l| matches!(l, TranscriptLine::User(s) if s == "B"))
                .count(),
            1,
            "本地那条 User(B) 已在，回声不得再画一遍：{:?}",
            a.transcript
        );
    }

    #[test]
    fn test_run_finished_pushes_summary_and_resets_turn() {
        let mut a = app();
        a.begin_local_turn("q".into());
        assert!(a.is_turning);
        a.apply_event(env(AgentEvent::RunFinished {
            stop_reason: StopReason::Completed,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 20,
                ..Default::default()
            },
            rounds: 3,
        }));
        assert!(!a.is_turning, "RunFinished 必须复位 is_turning");
        assert!(a.turn_started_at.is_none());
        assert_eq!(a.suppress_user_echo, 0, "抑制计数随回合结束清空");
        match a.transcript.last() {
            Some(TranscriptLine::Summary { rounds, stop, .. }) => {
                assert_eq!(*rounds, 3);
                assert_eq!(*stop, StopReason::Completed);
            }
            other => panic!("expected Summary, got {other:?}"),
        }
    }

    /// **回归**：「取消已请求」标记必须随回合生命周期复位（两个入口：`finish_turn` 与进回合的路径）—— 否则下一回合的第一次 Ctrl-C 就落在「第二次」分支上直接退出。
    #[test]
    fn test_abort_request_resets_with_turn() {
        let mut a = app();
        a.begin_local_turn("q".into());
        a.abort_requested = true;
        a.apply_event(run_finished(1));
        assert!(!a.is_turning, "前置：回合已结束");
        assert!(!a.abort_requested, "回合结束必须复位");

        a.abort_requested = true;
        a.begin_local_turn("q2".into());
        assert!(!a.abort_requested, "新回合起始必须复位");
    }

    #[test]
    fn test_run_failed_pushes_error_and_resets_turn() {
        let mut a = app();
        a.begin_local_turn("q".into());
        a.apply_event(env(AgentEvent::RunFailed {
            error: "boom".into(),
        }));
        assert!(!a.is_turning);
        assert!(a.turn_started_at.is_none());
        assert_eq!(a.suppress_user_echo, 0);
        assert!(matches!(a.transcript.last(), Some(TranscriptLine::Error(e)) if e == "boom"));
    }

    /// **行为级**断言：`RunFailed` 必须复位抑制计数 —— 失败回合那条 `UserMessage` 从未到达，残留的 `1` 会吞掉**下一回合**真正的用户消息；核心不变量是它**不被误吞**。
    #[test]
    fn test_run_failed_resets_suppress_so_next_user_message_is_shown() {
        let mut a = app();
        a.begin_local_turn("first".into());
        assert_eq!(a.suppress_user_echo, 1, "提交后待抑制一条回显");

        // 失败：没有 UserMessage 事件来消耗这个计数
        a.apply_event(env(AgentEvent::RunFailed {
            error: "boom".into(),
        }));
        assert_eq!(a.suppress_user_echo, 0, "RunFailed 必须复位计数");

        // 其后到达的 UserMessage（未本地回显）必须正常显示，不被误吞
        a.apply_event(env(AgentEvent::UserMessage {
            message: user_message("next"),
        }));
        assert_eq!(
            a.transcript.len(),
            3,
            "User(first) + Error + System(next)：{:?}",
            a.transcript
        );
        assert!(matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s == "next"));
    }

    /// 压缩成功：推一条 `System` 行，文案带 `~` 估算前缀与四个计数。
    #[test]
    fn test_context_compacted_pushes_system_line() {
        let mut a = app();
        a.follow = false;
        a.apply_event(env(AgentEvent::ContextCompacted {
            estimated_tokens_before: 12_000,
            estimated_tokens_after: 3_500,
            summarized: 20,
            kept: 4,
        }));
        assert_eq!(a.transcript.len(), 1);
        match &a.transcript[0] {
            TranscriptLine::System(s) => {
                assert_eq!(
                    s,
                    "context compacted: ~12000 → ~3500 tokens (20 summarized, 4 kept)"
                );
                assert!(s.contains('~'), "估算值必须带 ~ 前缀，不得暗示精确：{s}");
            }
            other => panic!("expected System, got {other:?}"),
        }
        assert!(!a.follow, "新内容到达**不得**把视窗拽回底部");
        assert!(a.new_content_below, "脱离底部时提示「下方有新内容」");
    }

    /// 压缩失败：推一条 `Error` 行，且**不结束回合**（session 未改动，本轮继续）。
    #[test]
    fn test_context_compaction_failed_pushes_error_line_and_keeps_turn() {
        let mut a = app();
        a.begin_local_turn("q".into());
        a.apply_event(env(AgentEvent::ContextCompactionFailed {
            reason: "provider 挂了".into(),
        }));

        assert!(
            matches!(
                a.transcript.last(),
                Some(TranscriptLine::Error(e)) if e == "context compaction failed: provider 挂了"
            ),
            "transcript={:?}",
            a.transcript
        );
        assert!(a.is_turning, "压缩失败不终止回合");
        assert!(a.turn_started_at.is_some());
    }

    /// 截断且有工具调用被作废：推一条 `System` 警告行，且**不结束回合**（非终局事件）。
    #[test]
    fn test_response_truncated_with_dropped_tool_calls_keeps_turn() {
        let mut a = app();
        a.begin_local_turn("q".into());
        assert!(a.is_turning, "前置：回合进行中");

        a.apply_event(env(AgentEvent::ResponseTruncated {
            dropped_tool_calls: 2,
        }));

        match a.transcript.last() {
            Some(TranscriptLine::System(s)) => {
                assert!(s.contains("2 tool call(s)"), "要报出被作废的工具数：{s}");
                assert!(s.contains("NOT executed"), "要明说那批工具没执行：{s}");
            }
            other => panic!("expected System, got {other:?}"),
        }
        // **非终局**：回合可能还在继续，不得复位 turn 态
        assert!(a.is_turning, "ResponseTruncated 不得调 finish_turn");
        assert!(a.turn_started_at.is_some());
    }

    /// `RoundStarted` 是**非终局**事件：只更新状态行的轮号，**不产生显示行、不结束回合**。
    #[test]
    fn test_round_started_tracks_round_without_ending_turn() {
        let mut a = app();
        a.begin_local_turn("q".into());
        let before = a.transcript.len();
        assert_eq!(a.current_round, None, "前置：回合刚开始，还没有轮");

        a.apply_event(env(AgentEvent::RoundStarted { round: 1 }));
        assert_eq!(a.current_round, Some(1));

        a.apply_event(env(AgentEvent::RoundStarted { round: 3 }));
        assert_eq!(a.current_round, Some(3), "轮号取最新值，不累加");

        assert_eq!(a.transcript.len(), before, "轮事件不得产生显示行");
        // **非终局**：本轮还没跑完，不得复位 turn 态
        assert!(a.is_turning, "RoundStarted 不得调 finish_turn");
        assert!(a.turn_started_at.is_some());
    }

    /// 轮号随回合结束清零（`current_round` 与 `is_turning` / `turn_started_at` 同进退）。
    #[test]
    fn test_current_round_resets_at_turn_end() {
        let mut a = app();
        a.begin_local_turn("q".into());
        a.apply_event(env(AgentEvent::RoundStarted { round: 7 }));
        assert_eq!(a.current_round, Some(7));

        a.apply_event(run_finished(1));
        assert_eq!(a.current_round, None, "回合结束必须清零轮号");
    }

    /// 纯文本被截断（0 个工具调用）：文案同样警告，但**不**提工具调用。
    #[test]
    fn test_response_truncated_without_tool_calls_omits_tool_wording() {
        let mut a = app();
        a.follow = false;
        a.apply_event(env(AgentEvent::ResponseTruncated {
            dropped_tool_calls: 0,
        }));

        assert_eq!(a.transcript.len(), 1);
        match &a.transcript[0] {
            TranscriptLine::System(s) => {
                assert!(s.contains("truncated"), "要报出截断这一事实：{s}");
                assert!(!s.contains("tool call(s)"), "纯文本截断不该提工具调用：{s}");
            }
            other => panic!("expected System, got {other:?}"),
        }
        assert!(!a.follow, "新内容到达**不得**把视窗拽回底部");
        assert!(a.new_content_below, "脱离底部时提示「下方有新内容」");
    }

    #[test]
    fn test_apply_outbound_view_and_output_and_quit() {
        let mut a = app();
        let mut v = CodingView::for_test();
        v.model = Some("new-model".into());
        a.apply_outbound(Outbound::View(v));
        assert_eq!(a.view.model.as_deref(), Some("new-model"));

        a.apply_outbound(Outbound::Output("✓ Logged in".into()));
        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s.contains("Logged in"))
        );

        a.apply_outbound(Outbound::Quit);
        assert!(a.should_quit);
    }

    // ---- 复盘状态行（M10）：两段文案都挂状态行，**不进 transcript** --------------

    /// 开始行/结果行必须挂状态行而不进 transcript（否则会弄脏对话）。
    #[test]
    fn reflect_lines_go_to_status_note_not_transcript() {
        let mut a = app();
        let before = a.transcript.len();

        a.apply_outbound(Outbound::Output("⟳ 复盘中…".into()));
        assert_eq!(a.transcript.len(), before, "不得进 transcript");
        assert!(
            matches!(&a.status_note, Some((text, _)) if text == "⟳ 复盘中…"),
            "必须挂到状态行：{:?}",
            a.status_note
        );

        a.apply_outbound(Outbound::Output("✓ 学到 1 条".into()));
        assert_eq!(a.transcript.len(), before);
        assert!(
            matches!(&a.status_note, Some((text, _)) if text == "✓ 学到 1 条"),
            "结果行覆盖开始行（状态行只有一条）"
        );
    }

    /// 普通命令输出**不能**被当成状态行（否则 `/login` 的反馈一项也看不见）。
    #[test]
    fn plain_output_still_goes_to_transcript() {
        let mut a = app();
        let before = a.transcript.len();
        a.apply_outbound(Outbound::Output("✓ Logged in".into()));
        assert_eq!(a.transcript.len(), before + 1);
        assert!(a.status_note.is_none());
    }

    // ---- /resume：SessionList / SessionResumed / reset_for_replay（N8 / I4 / I8） ----

    fn summary(id: &str, title: &str) -> SessionSummary {
        use std::time::{Duration, UNIX_EPOCH};
        SessionSummary {
            id: id.into(),
            path: std::path::PathBuf::from(format!("/sessions/{id}.jsonl")),
            mtime: UNIX_EPOCH + Duration::from_secs(1_760_000_000),
            title: title.into(),
            input_tokens: 0,
            output_tokens: 0,
        }
    }

    fn assistant_message(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// **N8**：`reset_for_replay()` **逐项**清空与 transcript 同源的状态（每项单独断言：删任一行本用例即红）。
    #[test]
    fn test_reset_for_replay_clears_every_same_source_state() {
        use crate::styles::AssistantStyles;
        use crate::theme::ThemeKind;
        use std::time::Instant;

        let mut a = app();
        // 各项先填成「非默认」态。
        a.transcript.push(TranscriptLine::User("q".into()));
        a.transcript.push(TranscriptLine::Assistant("AAAA".into()));
        a.tool_index.insert(ToolCallId("c1".into()), 0);
        a.suppress_user_echo = 2;
        a.pending_echo_texts.push_back("pending".into());
        a.follow = false;
        a.scroll_offset = 5;
        // md_cache：先渲染 "AAAA" 占住槽位（长度 4、宽度 60）。
        crate::md::reset_render_calls();
        {
            let mut c = a.md_cache.borrow_mut();
            c.sync_len(a.transcript.len());
            c.lines_for(
                1,
                "AAAA",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                Instant::now(),
            );
        }
        assert_eq!(crate::md::render_calls(), 1, "前置：AAAA 已入缓存");

        a.reset_for_replay();

        assert!(a.transcript.is_empty(), "transcript 清空");
        assert!(a.tool_index.is_empty(), "tool_index 清空");
        assert_eq!(a.suppress_user_echo, 0, "回显抑制计数清零");
        assert!(a.pending_echo_texts.is_empty(), "待回声文本清空");
        assert!(a.follow, "回到贴底");
        assert_eq!(a.scroll_offset, 0, "滚动归零");

        // md_cache 已失效：**等长**的新内容必须重渲染（`lines_for` 的键 = 槽下标 + len + width，不清就会命中旧产物）。
        {
            let mut c = a.md_cache.borrow_mut();
            let lines = c.lines_for(
                1,
                "BBBB",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                Instant::now(),
            );
            let flattened: String = lines
                .iter()
                .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
                .collect();
            assert_eq!(flattened, "BBBB", "reset_for_replay 必须使 md_cache 失效");
        }
        assert_eq!(crate::md::render_calls(), 2, "reset 后等长内容必须重算");
    }

    /// `SessionList(非空)` ⇒ **同时**设 `pending_sessions` 与 `pending_prompt`（开浮层的是后者，候选取自前者）。
    #[test]
    fn test_apply_outbound_session_list_nonempty_sets_both_fields() {
        let mut a = app();
        let items = vec![summary("a", "会话 A"), summary("b", "会话 B")];
        a.apply_outbound(Outbound::SessionList(items.clone()));

        assert_eq!(
            a.pending_sessions.as_deref(),
            Some(items.as_slice()),
            "候选会话已设"
        );
        assert_eq!(
            a.pending_prompt,
            Some(PromptKind::PickSession),
            "由 pending_prompt 驱动浮层"
        );
    }

    /// **I4**：空列表 ⇒ 只往 transcript 推一条提示，**不**设候选、**不**开浮层。
    #[test]
    fn test_apply_outbound_empty_session_list_hints_without_modal() {
        let mut a = app();
        a.apply_outbound(Outbound::SessionList(vec![]));

        assert!(a.pending_sessions.is_none(), "空列表不设候选");
        assert!(a.pending_prompt.is_none(), "空列表不弹浮层（I4）");
        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s.contains("没有可恢复的会话")),
            "空列表要给一句提示：{:?}",
            a.transcript
        );
    }

    /// **P2-7**：同一轮 drain 内先到**非空**再到**空**的 `SessionList` ⇒ 旧候选必须被清掉（否则主循环会弹出过期列表）。
    #[test]
    fn test_empty_session_list_after_nonempty_clears_stale_candidates() {
        let mut a = app();
        a.apply_outbound(Outbound::SessionList(vec![summary("a", "会话 A")]));
        assert!(a.pending_sessions.is_some(), "前置：非空列表已设候选");
        assert_eq!(a.pending_prompt, Some(PromptKind::PickSession));

        a.apply_outbound(Outbound::SessionList(vec![]));

        assert!(
            a.pending_sessions.is_none(),
            "随后的空列表必须清掉旧候选：{:?}",
            a.pending_sessions
        );
        assert!(a.pending_prompt.is_none(), "也不得留下降层指令");
        assert!(
            matches!(a.transcript.last(), Some(TranscriptLine::System(s)) if s.contains("没有可恢复的会话")),
            "仍要给一句提示：{:?}",
            a.transcript
        );
    }

    /// `SessionResumed` ⇒ 清屏 + 回放目标历史、`thinking_visible` 跟随载荷、贴底。
    #[test]
    fn test_apply_outbound_session_resumed_replays_and_follows_thinking() {
        let mut a = app();
        a.transcript.push(TranscriptLine::User("旧的 Q".into()));
        a.follow = false;
        assert!(!a.thinking_visible, "前置：UI 真值为隐藏");

        let history = vec![user_message("hi"), assistant_message("hello")];
        a.apply_outbound(Outbound::SessionResumed {
            summary: summary("target", "目标会话"),
            thinking_visible: true,
            history: ys_protocol::SharedHistory::new(std::sync::Arc::new(history.clone())),
        });

        assert_eq!(
            a.transcript,
            replay_lines(&history),
            "transcript 必须变成回放内容"
        );
        assert!(
            !a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::User(s) if s == "旧的 Q")),
            "回放前必须清屏（旧会话的行不得残留）：{:?}",
            a.transcript
        );
        assert!(
            a.thinking_visible,
            "thinking 跟随目标会话的 meta（有意破例）"
        );
        assert!(a.follow, "回放后回到贴底");
    }

    /// `SessionCleared`（`/clear` 的响应）⇒ **只清屏**：transcript 变空且**保持空**、贴底、与 transcript 同源的渲染产物全部失效（用等长新内容探测）。
    #[test]
    fn test_apply_outbound_session_cleared_blanks_screen_without_replay() {
        use crate::styles::AssistantStyles;
        use crate::theme::ThemeKind;

        let mut a = app();
        a.transcript.push(TranscriptLine::User("旧的 Q".into()));
        a.transcript.push(TranscriptLine::Assistant("AAAA".into()));
        a.follow = false;
        a.scroll_offset = 7;
        a.last_total_rows = Some(3);
        // 先把 "AAAA" 渲染进槽位 1（键 = 槽下标 + len + width 全同于下一段的 "BBBB"）。
        crate::md::reset_render_calls();
        {
            let mut c = a.md_cache.borrow_mut();
            c.sync_len(a.transcript.len());
            c.lines_for(
                1,
                "AAAA",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                Instant::now(),
            );
        }
        assert_eq!(crate::md::render_calls(), 1, "前置：AAAA 已入缓存");

        a.apply_outbound(Outbound::SessionCleared);

        assert!(a.transcript.is_empty(), "清屏后 transcript 必须为空");
        assert!(a.follow, "清屏后回到贴底");
        assert_eq!(a.scroll_offset, 0, "滚动归零");
        assert!(a.last_total_rows.is_none(), "布局记忆清空");

        // md_cache 已失效：等长内容必须重算（若复用旧槽位就会拿到 "AAAA" 的产物）。
        {
            let mut c = a.md_cache.borrow_mut();
            let lines = c.lines_for(
                1,
                "BBBB",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                Instant::now(),
            );
            let flattened: String = lines
                .iter()
                .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
                .collect();
            assert_eq!(flattened, "BBBB", "SessionCleared 必须使 md_cache 失效");
        }
        assert_eq!(crate::md::render_calls(), 2, "清屏后等长内容必须重算");
    }

    /// **视窗原地不动**：往上翻之后新内容到达**不得**把视窗拽回底部（`top_row` 前后完全相同）。
    #[test]
    fn test_detached_view_stays_put_when_new_content_arrives() {
        let mut a = app();
        for i in 0..60 {
            a.transcript.push(TranscriptLine::User(format!("行 {i}")));
        }
        let now = Instant::now();
        let base = a.sync_scroll_state(120, 40, now);
        assert!(a.follow, "前置：默认贴底");

        // 脱离底部：向上滚 10 行。
        a.follow = false;
        a.scroll_offset = 10;
        let before = a.sync_scroll_state(120, 40, now);
        assert_eq!(
            before.top_row,
            base.max_scroll - 10,
            "视窗顶部 = 上限 − 偏移"
        );

        // 新内容到达（流式增量）⇒ 视窗原地不动。
        a.apply_event(env(AgentEvent::ModelTextDelta {
            text: "新的一行内容".into(),
        }));
        let after = a.sync_scroll_state(120, 40, now);
        assert_eq!(after.top_row, before.top_row, "新内容到达不得把视窗拽走");
        assert!(!a.follow, "不得脱离跟随地回到贴底");
        assert!(a.new_content_below, "脱离底部时提示「下方有新内容」");
    }

    /// 跳到最新内容 ⇒ 恢复贴底并清掉「有新内容」提示。
    #[test]
    fn test_jump_to_end_restores_follow_and_clears_hint() {
        let mut a = app();
        for i in 0..60 {
            a.transcript.push(TranscriptLine::User(format!("行 {i}")));
        }
        let now = Instant::now();
        a.sync_scroll_state(120, 40, now);
        a.follow = false;
        a.scroll_offset = 10;
        a.new_content_below = true;

        a.jump_to_end();

        assert!(a.follow, "跳到底部 ⇒ 恢复贴底");
        assert_eq!(a.scroll_offset, 0, "跳到底部 ⇒ 偏移归零");
        assert!(!a.new_content_below, "跳到底部 ⇒ 提示清零");
    }

    #[test]
    fn test_begin_local_turn_sets_follow_and_scroll() {
        let mut a = app();
        a.follow = false;
        a.scroll_offset = 7;
        a.begin_local_turn("hi".into());
        assert!(a.follow, "提交后回到贴底");
        assert_eq!(a.scroll_offset, 0);
        assert!(a.is_turning);
        assert_eq!(a.working_dot, 0);
    }

    #[test]
    fn test_working_text_cycles() {
        let mut a = app();
        a.is_turning = true;
        assert_eq!(a.working_text(), "Working.");
        a.tick_working();
        assert_eq!(a.working_text(), "Working..");
        a.tick_working();
        assert_eq!(a.working_text(), "Working...");
        a.tick_working();
        assert_eq!(a.working_text(), "Working.", "相位循环回 1 个点");
    }

    #[test]
    fn test_message_text_joins_text_blocks() {
        let msg = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text { text: "a".into() },
                ContentBlock::ToolUse {
                    id: ToolCallId("t".into()),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                },
                ContentBlock::Text { text: "b".into() },
            ],
        };
        assert_eq!(message_text(&msg), "a\nb", "只取 Text 块，非 Text 块跳过");
    }

    /// **Image 渲染的两种档位形态**：`detail: None` 表示「用默认档位」⇒ 不写括号；`Some` ⇒ 括号里是**小写**档位。
    #[test]
    fn u9_message_text_renders_image_marker_with_and_without_detail() {
        let with_detail = Message {
            role: Role::User,
            content: vec![ContentBlock::Image {
                path: "/tmp/a.png".into(),
                detail: Some(ImageDetail::High),
            }],
        };
        assert_eq!(
            message_text(&with_detail),
            "[image: /tmp/a.png (high)]",
            "档位用小写拼写（与 ImageDetail 的 serde 形态一致）"
        );

        let without_detail = Message {
            role: Role::User,
            content: vec![ContentBlock::Image {
                path: "/tmp/a.png".into(),
                detail: None,
            }],
        };
        assert_eq!(
            message_text(&without_detail),
            "[image: /tmp/a.png]",
            "detail: None ⇒ 不写档位括号"
        );
    }

    /// **图片字节绝不进 transcript**，且渲染文本长度有界（两者失败形态相同：整段抄进 transcript）。
    #[test]
    fn u9_image_marker_is_bounded_and_never_contains_bytes() {
        let long = format!("/tmp/{}/deep.png", "很长的目录/".repeat(300));
        assert!(long.chars().count() > 1000, "前提：路径确实超长");
        let marker = super::image_marker(&long, Some(ImageDetail::Low));

        assert!(
            marker.chars().count() < 200,
            "渲染文本必须长度有界，实际 {} 字符：{marker:?}",
            marker.chars().count()
        );
        assert!(
            marker.contains("deep.png"),
            "截断后仍须保留文件名（可辨识）：{marker:?}"
        );
        assert!(
            !marker.contains("base64") && !marker.contains("data:"),
            "图片字节绝不能出现在渲染文本里：{marker:?}"
        );
    }

    /// **U4 白名单**：`ContentBlock` 是 `#[non_exhaustive]` 且本函数用 `if let` 取块 ⇒ 新变体零编译错误地被静默丢弃；本用例把块集合钉成断言。
    #[test]
    fn u4_message_text_includes_image_marker() {
        let msg = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "看图".into(),
                },
                ContentBlock::Image {
                    path: "/tmp/a.png".into(),
                    detail: None,
                },
            ],
        };
        let text = message_text(&msg);
        assert!(
            text.contains("看图"),
            "前提：Text 块仍照旧取出（本用例只新增 Image 的诉求）。实际：{text:?}"
        );
        assert!(
            text.contains("/tmp/a.png"),
            "message_text 丢弃了 Image 块 —— 加变体后必须更新它。实际：{text:?}"
        );
    }

    // ---- 主题：切换必须真的重渲染（C7） ----

    /// 当前首帧渲染能看到的全部 `fg`（走**生产路径**：`sync_scroll_state` 同步布局后从 `layout.window` 取行）。
    fn rendered_fgs(app: &mut App) -> HashSet<Color> {
        let (w, h) = (80u16, 40u16);
        app.sync_scroll_state(w, h, Instant::now());
        let layout = app.layout.borrow();
        let total = layout.total_rows();
        let window = layout.window(0, total.max(1));
        let mut out = HashSet::new();
        for line in &window.lines {
            if let Some(fg) = line.style.fg {
                out.insert(fg);
            }
            for span in &line.spans {
                if let Some(fg) = span.style.fg {
                    out.insert(fg);
                }
            }
        }
        out
    }

    /// 该色板 12 个槽位的值集合（“产出色只准来自主题”这条的判据）。
    fn palette_colors(kind: ThemeKind) -> HashSet<Color> {
        let p = kind.palette();
        [
            p.bg, p.fg, p.accent, p.code, p.muted, p.user, p.ok, p.warn, p.fail, p.info, p.land,
            p.sea,
        ]
        .into_iter()
        .collect()
    }

    /// **C7：切主题必须真的重渲染** —— `fg` 集合变了（不是留着旧配色）且 ⊆ 新调色板；transcript 须同时含 markdown / 工具失败行 / 用户行，否则库可能不上色、缓存留着旧产物也看不出来。
    #[test]
    fn test_set_theme_recolors_rendered_transcript() {
        let mut a = app();
        a.transcript.push(TranscriptLine::User("问一句".into()));
        a.transcript.push(TranscriptLine::Assistant(
            "# 标题\n\n正文 **强调** 与 `inline_code`\n\n- 列表项".into(),
        ));
        a.transcript.push(TranscriptLine::Tool {
            id: ToolCallId("c1".into()),
            name: "bash".into(),
            summary: "false".into(),
            result: Some("boom".into()),
            success: false,
        });

        let kind_a = ThemeKind::AyuMirage;
        let kind_b = ThemeKind::Nord;
        assert_ne!(
            kind_a.palette().bg,
            kind_b.palette().bg,
            "前置：两套主题必须不同"
        );

        a.set_theme(kind_a);
        let fgs_a = rendered_fgs(&mut a);
        assert!(!fgs_a.is_empty(), "前置：渲染行里应取到颜色");
        assert!(
            fgs_a.is_subset(&palette_colors(kind_a)),
            "前置：主题 A 下产出色应来自 A 的调色板，实际 {fgs_a:?}"
        );

        a.set_theme(kind_b);
        let fgs_b = rendered_fgs(&mut a);

        assert_ne!(fgs_a, fgs_b, "换主题必须真的重渲染（fg 集合应不同）");
        assert!(
            fgs_b.is_subset(&palette_colors(kind_b)),
            "切到主题 B 后产出色必须全来自 B 的调色板（否则有路径用了旧色板）：{fgs_b:?}"
        );
    }

    /// `App::set_theme` 同时作废**两个**记忆：markdown 缓存与布局（C7 只证明「最终画面对了」，本条钉「怎么做到的」）。
    #[test]
    fn test_set_theme_invalidates_both_caches() {
        let mut a = app();
        a.transcript
            .push(TranscriptLine::Assistant("# 标题\n\n正文".into()));
        // 先渲染一次，把产物写进两个缓存。
        let _ = rendered_fgs(&mut a);
        assert!(
            !a.layout.borrow().window(0, 1).lines.is_empty(),
            "前置：布局里已有渲染行"
        );

        a.set_theme(ThemeKind::Nord);

        assert_eq!(
            a.layout.borrow().total_rows(),
            0,
            "换主题必须清空布局记忆（EntryMemo 里是已上色的行）"
        );
        // 缓存槽位没有公开读取口（故意如此）—— 用「首帧渲染次数必须 > 0」间接钉。
        crate::md::reset_render_calls();
        let _ = rendered_fgs(&mut a);
        assert!(
            crate::md::render_calls() > 0,
            "换主题后必须重新解析 markdown（缓存不得命中旧槽位）"
        );
    }

    /// 主题**不随** `/resume` 回放重置（D5：主题是全局偏好）。
    #[test]
    fn test_resume_keeps_current_theme() {
        let mut a = app();
        a.set_theme(ThemeKind::Nord);
        a.apply_outbound(Outbound::SessionResumed {
            summary: summary("target", "目标会话"),
            thinking_visible: false,
            history: ys_protocol::SharedHistory::new(std::sync::Arc::new(vec![user_message(
                "旧的 Q",
            )])),
        });
        assert_eq!(
            a.theme,
            ThemeKind::Nord,
            "换会话不得重置主题（`reset_for_replay` 只清 transcript 同源状态）"
        );
    }

    /// `/goal <text>` 只改 app 侧的目标状态，没有在飞阶段 ⇒ 不得进入在飞态。
    #[test]
    fn set_goal_does_not_mark_in_flight() {
        let mut a = app();
        a.note_request_sent(&Request::SetGoal {
            text: Some("x".into()),
        });
        assert!(!a.command_in_flight, "设目标不是在飞请求");
    }

    /// `/goal clear` 与 `/goal <text>` 同属一个变体（守卫用 `{ .. }` 同时覆盖两臂）。
    #[test]
    fn set_goal_clear_does_not_mark_in_flight() {
        let mut a = app();
        a.note_request_sent(&Request::SetGoal { text: None });
        assert!(!a.command_in_flight, "作废目标不是在飞请求");
    }

    /// 反向守护：守卫只是多排除了 `SetGoal`，别的直发命令照样进在飞态。
    #[test]
    fn compact_still_marks_in_flight() {
        let mut a = app();
        a.note_request_sent(&Request::Compact);
        assert!(
            a.command_in_flight,
            "压缩请求没有独立的在飞态，Esc 靠它取消"
        );
    }

    /// `!cmd` 有进程等待（可能跑很久）⇒ 必须计入在飞态。
    #[test]
    fn test_note_request_sent_run_shell_marks_in_flight() {
        let mut a = app();
        a.note_request_sent(&Request::RunShell {
            command: "ls".into(),
        });
        assert!(a.command_in_flight, "shell 命令必须能被 Esc 取消");
    }

    /// 插话的两句文案：提交时「正在打断…」，回声到达（真进上下文）时补「已进入上下文」。
    #[test]
    fn test_note_steered_says_interrupting_then_entered_context() {
        let mut a = app();
        a.is_turning = true;
        a.note_steered("先别跑测试".into());
        assert!(
            a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("正在打断当前工具"))),
            "提交时必须说「正在打断」而不是「将在…结束后生效」：{:?}",
            a.transcript
        );
        assert!(
            !a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("已进入上下文"))),
            "回声未到之前不得先说已生效"
        );

        // 回声（`UserMessage` 事件）到达 ⇒ 补一行「已进入上下文」
        a.apply_user_message(ys_core::Message {
            role: ys_core::Role::User,
            content: vec![ys_core::ContentBlock::Text {
                text: "先别跑测试".into(),
            }],
        });
        assert!(
            a.transcript
                .iter()
                .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("已进入上下文"))),
            "插话真进上下文时补一行：{:?}",
            a.transcript
        );
        assert_eq!(a.suppress_user_echo, 0, "回声已消耗");
    }
}
