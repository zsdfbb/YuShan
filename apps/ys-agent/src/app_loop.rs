//! app 侧循环（设计 §7）：UI 只从 `Outbound<V>` 收一切 —— 单一出站写者，事件经此转发，故事件与 `Output` 的先后有保证；一次性 `BoundarySource` 每回合必须新建（`Abort` 永久置位）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use ys_core::{ContentBlock, Message, Role, StopReason};
use ys_event::AgentEvent;
use ys_loop::{AgentInput, LoopError, RunResult};
use ys_protocol::{Boundary, Envelope, Outbound, QueueBoundarySource, Request};
use ys_runtime::{Agent, AgentPorts};
use ys_tools_basic::{BackgroundTasks, render_completion};
use ys_tui_coding::{CodingView, PanelView, ThemeKind};

use crate::capabilities::{self, CompactOpening};
use crate::config::Config;
use crate::debug_log::{ArgsMode, DebugSink};
use crate::logging;
use crate::provider::{ApiModel, FetchModelsResult, ModelCache, ProviderRegistry};
use crate::state::StateStore;
use crate::status::TurnStats;
use crate::view::{agent_view, build_view_with_loop, panel_view};
use ys_wiring::Wiring;

/// 共享 sweeper 的 tick 间隔 —— 100ms。
const BG_SWEEPER_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// 节流不是省带宽，是把模型连续几次 todo `apply` 引起的连跳合并成一次快照重传。
const PANEL_THROTTLE: Duration = Duration::from_millis(300);

/// 共享 sweeper 的进程级条目 —— (注册表的弱引用, sweeper 任务句柄)。
type BgSweeperEntry = (Weak<BackgroundTasks>, tokio::task::JoinHandle<()>);

/// 每个后台注册表至多一个活着的 sweeper：sweeper 只盯启动时拿到的那个注册表，任务又随所在 tokio runtime 消失，故只记「当前是否有活着的任务」。
static BG_SWEEPERS: OnceLock<Mutex<Vec<BgSweeperEntry>>> = OnceLock::new();

/// 该注册表已有活着的 sweeper 就不重复启；任务随 tokio runtime 结束，注册表被丢弃后自行收摊（只持弱引用，不引入长期信道）。
fn ensure_background_sweeper(tasks: Arc<BackgroundTasks>) {
    let slot = BG_SWEEPERS.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // 注册表没了 ⇒ 它的 sweeper 也该收摊 ⇒ 条目一并清掉（否则这张表只增不减）。
    guard.retain(|(weak, _)| weak.strong_count() > 0);
    let key = Arc::as_ptr(&tasks) as usize;
    let alive = guard
        .iter()
        .any(|(weak, handle)| Weak::as_ptr(weak) as usize == key && !handle.is_finished());
    if alive {
        return; // 该注册表已有活着的 sweeper
    }
    let weak = Arc::downgrade(&tasks);
    let task_weak = weak.clone();
    let handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(BG_SWEEPER_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let Some(tasks) = task_weak.upgrade() else {
                return; // 注册表没了 ⇒ 收摊
            };
            tasks.sweep().await;
        }
    });
    guard.push((weak, handle));
}

/// 当前会话 id（后台注册表的会话键）—— `None` = 本接线器不带后台能力。
fn background_session_id(
    backgrounds: Option<&crate::backgrounds::BackgroundContext>,
) -> Option<String> {
    backgrounds.map(|context| context.session_id())
}

/// 用 `Some(..) = …` 接住：源为 `None` 时模式不匹配，tokio **禁用**该 `select!` 分支 ⇒ 既不忙转也不会被它抢先返回。
async fn optional_wake<F: std::future::Future>(source: Option<F>) -> Option<F::Output> {
    match source {
        Some(source) => Some(source.await),
        None => None,
    }
}

/// 不带后台上下文时静默跳过 —— 清理点不得因「没有后台能力」而 panic。
fn kill_background_session(
    backgrounds: Option<&crate::backgrounds::BackgroundContext>,
    session: &str,
) {
    if let Some(context) = backgrounds {
        context.tasks().kill_all(session);
    }
}

/// `/new` 用它；`/resume` 只杀进程组、**不删目录**（目标会话的产物要留着）。
fn discard_session_backgrounds(
    backgrounds: Option<&crate::backgrounds::BackgroundContext>,
    session: &str,
) {
    if let Some(context) = backgrounds {
        context.tasks().kill_all(session);
        // 目录删不掉（权限 / 并发占用）**不影响控制流**：残留只占磁盘。
        let _ = context.tasks().remove_session_dir(session);
    }
}

/// 会话路径的进程内快照：UI 退出**不等于** app 线程已收摊（长回合可能正卡在模型调用里），故不能在收摊后再取，最常见的情形恰好取不到。
#[derive(Clone, Debug, Default)]
pub struct SessionPathHandle {
    path: Arc<Mutex<Option<PathBuf>>>,
}

impl SessionPathHandle {
    /// 以当前会话路径播种（一次性会话给 `None`）。
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path: Arc::new(Mutex::new(path)),
        }
    }

    /// 刷新快照（换会话后调用）。
    fn record(&self, path: Option<&Path>) {
        if let Ok(mut slot) = self.path.lock() {
            *slot = path.map(Path::to_path_buf);
        }
    }

    /// 当前快照。
    pub fn get(&self) -> Option<PathBuf> {
        self.path.lock().ok().and_then(|slot| slot.clone())
    }
}

/// 名字与路径成对出现在同一次绑定里，故合成一个值：拆成两个 `Option` 会出现「有名字没路径」这类不可能状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeBinding {
    /// 树名（退出行 `worktree: <name>`）。
    pub name: String,
    /// 树绝对路径（回合末写 `SessionMeta.workspace`）。
    pub path: PathBuf,
}

impl WorktreeBinding {
    /// 由路径派生名字（`file_name`；无则退回整条路径的显示形态）。
    pub fn from_path(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        Self { name, path }
    }
}

/// 工作区在**运行期可变**（`/resume` 可切到另一棵树的会话）⇒ 退出行不能由启动期的固定局部量给出；`None` = 共享工作区。
#[derive(Clone, Debug, Default)]
pub struct WorktreeHandle {
    inner: Arc<Mutex<Option<WorktreeBinding>>>,
}

impl WorktreeHandle {
    /// 以当前绑定播种（共享工作区给 `None`）。
    pub fn new(binding: Option<WorktreeBinding>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(binding)),
        }
    }

    /// 刷新快照（切换工作区后调用）。
    pub(crate) fn record(&self, binding: Option<WorktreeBinding>) {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = binding;
        }
    }

    /// 当前绑定（`None` = 共享工作区）。
    pub fn get(&self) -> Option<WorktreeBinding> {
        self.inner.lock().ok().and_then(|slot| slot.clone())
    }
}

/// 只有「UI 侧已经收摊」算失败：模型 / 工具失败已由 `BasicLoop` 发 `RunFailed`，循环继续等下一条 `Request`。
pub type AppLoopError = Box<dyn std::error::Error + Send + Sync>;

/// 两个来源收成一个枚举，是为了在 `select!` 结束后**先释放对 `models_rx` 的借用**再改写它。
enum Wake {
    Request(Option<Request>),
    Models(Option<crate::provider::ModelCache>),
    /// 起一轮把子 agent 的结果交给模型 —— 无此分支时结果会**静默滞留**到用户下次敲字（表没有回合外读者）；起回合前先 `PendingResults::has_pending` 复核（permit 可能跨回合残留）。
    SubagentReturned,
    /// 起一轮把跑完的后台命令结果交给模型，起回合前**按会话**复核 `BackgroundTasks::has_pending`（清扫是进程级的）；`sweep` 只在新终态时 `notify` 且本回合 `take_completions` 一次取完 ⇒ 不会热循环。
    BackgroundReturned,
    /// 醒来即起一个回合：到点就做，不探外部状态、不设前置判据；停只走显式路径（`/loop off`、`/new`、`/clear`、`/resume`）。
    TimerFired,
}

/// 一个 session 至多一个循环（`/loop` 再敲即覆盖），存在主循环局部量里、**不进 `Wiring`**：它不属于任何组件，生命周期就是本 `run` 调用。
struct LoopState {
    /// 每次醒来都先推远（无论是否起回合）—— 否则 `select!` 立刻再次就绪，忙转占满 CPU。
    next_at: Instant,
    /// 间隔（`next_at` 由它推进）。
    interval: std::time::Duration,
    /// 给模型的提示词（原样作为 tick 消息正文）。
    prompt: String,
}

impl LoopState {
    /// 推到下一个周期，返回新的唤醒时刻。
    fn advance(&mut self) -> Instant {
        self.next_at = Instant::now() + self.interval;
        self.next_at
    }

    /// 间隔的显示串（`5m` / `90s` / `2h`）：状态行用它，渲染层不再算。
    fn interval_label(&self) -> String {
        let secs = self.interval.as_secs();
        if secs.is_multiple_of(3600) {
            format!("{}h", secs / 3600)
        } else if secs.is_multiple_of(60) {
            format!("{}m", secs / 60)
        } else {
            format!("{secs}s")
        }
    }

    /// 用**相对时长**而非钟点：“14 分后”与消息时区无关；本 crate 拿不到本地时区偏移，冒充一个 UTC 钟点会让用户按错的时间等待。
    fn view(&self, turning: bool) -> ys_tui_coding::LoopView {
        ys_tui_coding::LoopView {
            interval: self.interval_label(),
            next_label: (!turning)
                .then(|| relative_label(self.next_at.saturating_duration_since(Instant::now()))),
        }
    }
}

/// `run` 的可变状态：抽成结构体只为了把请求分支交给辅助函数（借用拆分），语义不变。
struct AppState {
    turns: u32,
    run_rounds: u32,
    debug_session_id: String,
    debug_run: u64,
    thinking_visible: bool,
    theme: ThemeKind,
    loop_state: Option<LoopState>,
    /// 描述「历史里那份注入对应哪个版本」，跨回合才有意义。
    last_injected_rev: Option<u64>,
    goal: Option<crate::goal_state::GoalState>,
    session_started: Instant,
    stats: TurnStats,
    /// 每次发出 `Outbound::View` 时都要同步写。
    last_view: Option<CodingView>,
    /// 上次推给 UI 的侧栏投影，必须与 `last_view` 同进。
    last_panel: Option<PanelView>,
    /// 上次推送的时刻（节流判据）。
    last_push: Instant,
    debug: Option<DebugSink>,
    agent: Agent,
    wiring: Wiring,
    config: Config,
    state_store: StateStore,
    subagent: Option<crate::subagent::SubagentSetup>,
    exec: ys_tools_basic::Exec,
    todo_store: Arc<ys_tools_todo::TodoStore>,
    memory_store: Option<Arc<ys_tools_memory::MemoryStore>>,
    factory: crate::assembly::AgentFactory,
    default_workspace: PathBuf,
    session_path: SessionPathHandle,
    worktree: WorktreeHandle,
    model_trace: Option<crate::debug_log::ModelTraceRouter>,
    debug_tools: Vec<(String, usize)>,
    backgrounds: Option<crate::backgrounds::BackgroundContext>,
    out_tx: mpsc::Sender<Outbound<CodingView>>,
    request_rx: mpsc::Receiver<Request>,
    boundary_rx: mpsc::Receiver<Boundary>,
    sink_rx: mpsc::Receiver<Envelope>,
    models_rx: Option<mpsc::Receiver<crate::provider::ModelCache>>,
    /// 回合边界没当场应用的请求（如追问链中排队的 `/plan <任务>`）—— 优先于 `request_rx` 被消费，保持先来后到。
    pending_requests: VecDeque<Request>,
    /// 自学习回路的两个跨回合计数器（进程内；`/new` 归零，不进 `state.toml`）。
    reflect: crate::reflect::ReflectState,
}

/// `run` 的启动参数（`run` 自己只管变量初始化，剩下的交给 [`AppState`] 与各分支辅助函数）。
struct RunInit {
    agent: Agent,
    wiring: Wiring,
    config: Config,
    state_store: StateStore,
    stats: TurnStats,
    session_started: Instant,
    view0: CodingView,
    request_rx: mpsc::Receiver<Request>,
    boundary_rx: mpsc::Receiver<Boundary>,
    out_tx: mpsc::Sender<Outbound<CodingView>>,
    sink_rx: mpsc::Receiver<Envelope>,
    models_rx: Option<mpsc::Receiver<crate::provider::ModelCache>>,
    subagent: Option<crate::subagent::SubagentSetup>,
    factory: crate::assembly::AgentFactory,
    exec: ys_tools_basic::Exec,
    default_workspace: PathBuf,
    session_path: SessionPathHandle,
    worktree: WorktreeHandle,
    debug: Option<DebugSink>,
    model_trace: Option<crate::debug_log::ModelTraceRouter>,
    debug_tools: Vec<(String, usize)>,
    backgrounds: Option<crate::backgrounds::BackgroundContext>,
}

/// 跑到 UI 侧把所有发送端 drop 掉（= 正常收摊）为止；`request_rx` / `boundary_rx` 是 UI → app，`out_tx` 是 app → UI，`sink_rx` 由 `ChannelSink` 进来再转成 `Outbound::Event`。
#[allow(clippy::too_many_arguments)]
pub async fn run(
    agent: Agent,
    wiring: Wiring,
    config: Config,
    state_store: StateStore,
    stats: TurnStats,
    session_started: Instant,
    // 启动期视图（`main` 起屏时交给 TUI 的那一份）即侧栏推送的起始基线：有了它，进程启动后的第一个回合内就能推侧栏。
    view0: CodingView,
    request_rx: mpsc::Receiver<Request>,
    boundary_rx: mpsc::Receiver<Boundary>,
    out_tx: mpsc::Sender<Outbound<CodingView>>,
    sink_rx: mpsc::Receiver<Envelope>,
    // 后台模型目录信道：起屏后并发拉 `/v1/models`，结果**一次性**投回；`None` = 无已登录 provider，无需拉取。
    models_rx: Option<mpsc::Receiver<crate::provider::ModelCache>>,
    subagent: Option<crate::subagent::SubagentSetup>,
    // 装配工厂：会话内 `/resume` 换工作区时按新工作区**重建** agent（工具表 + `working_dir` + system prompt 一起换）。
    factory: crate::assembly::AgentFactory,
    // 装配期探测**一次**的执行器：`! command` 复用它，不每命令重建沙箱（M8）。
    exec: ys_tools_basic::Exec,
    // 共享工作区（进程启动目录）：`/resume` 到**无工作区记录**的会话时切回它。
    default_workspace: PathBuf,
    session_path: SessionPathHandle,
    // 本会话当前绑定的工作树（`None` = 共享工作区），**运行期可变**（`/resume` 刷新）。
    worktree: WorktreeHandle,
    // 结构化执行日志（`--debug`）。`None` = 关闭（零文件、零线程）。
    debug: Option<DebugSink>,
    // 适配器尝试读数 → 当前 debug 文件；`/new` / `/resume` 后重新绑定。
    model_trace: Option<crate::debug_log::ModelTraceRouter>,
    // `run_start` 的工具元数据（启动装配期量好；工具表不随 `/new` / `/resume` 变）。
    debug_tools: Vec<(String, usize)>,
    // 后台命令上下文（`None` = 无后台能力）：会话 id 由 `wiring` 的槽同步。
    backgrounds: Option<crate::backgrounds::BackgroundContext>,
) -> Result<(), AppLoopError> {
    let init = RunInit {
        agent,
        wiring,
        config,
        state_store,
        stats,
        session_started,
        view0,
        request_rx,
        boundary_rx,
        out_tx,
        sink_rx,
        models_rx,
        subagent,
        factory,
        exec,
        default_workspace,
        session_path,
        worktree,
        debug,
        model_trace,
        debug_tools,
        backgrounds,
    };
    let mut st = AppState::new(init);
    loop {
        let wake = next_wake(&mut st).await;
        match handle_wake(&mut st, wake).await? {
            AfterWake::Continue => {}
            AfterWake::Proceed => finish_request(&mut st).await?,
            AfterWake::Exit => return Ok(()),
        }
    }
}

/// 沙箱反馈行：真值取实际执行器，不读覆盖档位。
fn sandbox_line(exec: &ys_tools_basic::Exec) -> String {
    if sandbox_off(exec) {
        "sandbox: off".to_string()
    } else {
        "sandbox: on".to_string()
    }
}

/// 当前执行器是否无沙箱（状态行与 `/status` 的真值）：取实际执行器，`plan` 压过 off 也能如实反映。
fn sandbox_off(exec: &ys_tools_basic::Exec) -> bool {
    !exec.has_sandbox()
}

impl AppState {
    /// 从 `run` 的启动参数建出运行期状态。
    fn new(init: RunInit) -> Self {
        let RunInit {
            agent,
            wiring,
            config,
            state_store,
            stats,
            session_started,
            view0,
            request_rx,
            boundary_rx,
            out_tx,
            sink_rx,
            models_rx,
            subagent,
            factory,
            exec,
            default_workspace,
            session_path,
            worktree,
            debug,
            model_trace,
            debug_tools,
            backgrounds,
        } = init;
        // 回合号从 1 起（`Envelope.turn` 靠 `begin_turn` 携带）。
        let turns: u32 = 0;
        // 本 run 累计模型轮数（`run_end.rounds`；失败回合取事件流累计）。
        let run_rounds: u32 = 0;
        // debug 记录的会话 id（`/new` / `/resume` 后刷新）与 run 序号（启动期 `main` 已写 run=0 的 `run_start`）。
        let debug_session_id = ys_wiring::session_id_for(wiring.session_path());
        let debug_run: u64 = 0;
        // **共享 sweeper**：全局 1 个 tokio 任务（100ms tick 调 `sweep()`）；不带后台能力时**不启**。
        if let Some(context) = &backgrounds {
            ensure_background_sweeper(context.tasks().clone());
        }
        // `/thinking` 的进程级持久化镜像：运行期真值在 UI 的 `App.thinking_visible`；**`/new` 不重置它**（展示偏好随进程）。
        let thinking_visible = wiring.meta().map(|m| m.thinking_visible).unwrap_or(false);
        // 主题的进程级镜像：`build_view` 从它取值而不读盘（那是每请求一次的 IO）；**不进 session meta** —— 全局偏好，`/new` / `/resume` 都不改它。
        let theme: ThemeKind = state_store
            .load()
            .theme
            .as_deref()
            .and_then(|s| ThemeKind::from_str(s).ok())
            .unwrap_or_default();
        // `None` = 没有循环在跑；**不落盘、不随 `--resume` 续跑** —— 否则用户以为只是接着读历史，回来却持续烧钱。
        let loop_state: Option<LoopState> = None;
        // **必须活过 `Request::Prompt` 臂**：臂每进一次都是新局部作用域，而这个量描述的是「历史里那份注入对应哪个版本」，跨回合才有意义。
        let last_injected_rev: Option<u64> = None;
        // **必须活过 `Request::Prompt` 臂**（追问循环在臂内）；`/new` / `/resume` 不重置它，作废走 `/goal clear`。
        let goal: Option<crate::goal_state::GoalState> = None;
        // 与 `todo` 工具持的是**同一个 `Arc`**；`/new` / `/resume` 改的是它内部的指向（`retarget`），这里不需要重新取。
        let todo_store = factory.todo();
        // 与 `remember` 工具持的是**同一个 `Arc`**；开关关时是 `None` ⇒ 回合边界不注入。
        let memory_store = factory.memory();
        // 侧栏复用基线：**每次发出 `Outbound::View` 时都要同步写**，否则回合中复用的是陈旧视图；以 `Some(view0)` 起步 ⇒ 启动后 / `/resume` 后的首个回合内也能推。
        let last_view: Option<CodingView> = Some(view0);
        // 上次推给 UI 的侧栏投影（`PanelView: PartialEq` 做变更检测，无变化零流量）；**必须与 `last_view` 同进**，否则首个回合里每条事件都会与 `None` 比不等。
        let last_panel: Option<PanelView> = last_view.as_ref().map(|v| v.panel.clone());
        // 上次推送的时刻（节流判据）：首次立即允许推送（否则开局 300ms 内的变化会被无谓吞掉）。
        let last_push = Instant::now() - PANEL_THROTTLE;
        Self {
            turns,
            run_rounds,
            debug_session_id,
            debug_run,
            thinking_visible,
            theme,
            loop_state,
            last_injected_rev,
            goal,
            session_started,
            stats,
            last_view,
            last_panel,
            last_push,
            debug,
            agent,
            wiring,
            config,
            state_store,
            subagent,
            exec,
            todo_store,
            memory_store,
            factory,
            default_workspace,
            session_path,
            worktree,
            model_trace,
            debug_tools,
            backgrounds,
            out_tx,
            request_rx,
            boundary_rx,
            sink_rx,
            models_rx,
            pending_requests: VecDeque::new(),
            reflect: crate::reflect::ReflectState::default(),
        }
    }
}
/// 等一条 UI 请求，后台模型目录 / 后台结果 / 定时器同时参与赛跑；源为 `None` 的分支被 tokio **禁用**。
async fn next_wake(st: &mut AppState) -> Wake {
    // 回合边界没当场应用的排队请求先于新到的 `request_rx` 消费（先来后到）。
    if let Some(req) = st.pending_requests.pop_front() {
        return Wake::Request(Some(req));
    }
    // 这两条分支只在挂了对应能力时存在：源为 `None` 时 `Some(..) = …` 模式不匹配，tokio **禁用**该分支，不会忙转。
    let pending = st.subagent.as_ref().map(|s| s.pending_results().notified());
    let background = st
        .backgrounds
        .as_ref()
        .map(|context| context.tasks().notified());
    // 定时唤醒：`None`（没设循环）时该分支被 tokio **禁用**，不忙转。
    let timer = st
        .loop_state
        .as_ref()
        .map(|state| tokio::time::sleep_until(state.next_at.into()));
    tokio::select! {
        req = st.request_rx.recv() => Wake::Request(req),
        Some(cache) = optional_wake(st.models_rx.as_mut().map(|rx| rx.recv())) => {
            Wake::Models(cache)
        }
        Some(()) = optional_wake(pending) => Wake::SubagentReturned,
        Some(()) = optional_wake(background) => Wake::BackgroundReturned,
        Some(()) = optional_wake(timer) => Wake::TimerFired,
    }
}

/// 唤醒后的去向：`Exit` = UI 已收摊（正常退出），`Proceed` = 处理了一个请求（还需收尾）。
enum AfterWake {
    Continue,
    Proceed,
    Exit,
}

/// 分派一次唤醒：自动回合类分支自带视图刷新，处理完一律 `Continue`。
async fn handle_wake(st: &mut AppState, wake: Wake) -> Result<AfterWake, AppLoopError> {
    match wake {
        Wake::Request(Some(req)) => {
            let effects = handle_request(st, req).await?;
            emit_request_effects(st, effects).await?;
            Ok(AfterWake::Proceed)
        }
        Wake::Request(None) => {
            // UI 侧 drop 了发送端 → 正常退出前排空 debug 队列并写 `run_end`。
            flush_debug(&mut st.debug, &st.stats, st.run_rounds, 0);
            Ok(AfterWake::Exit)
        }
        Wake::SubagentReturned => handle_subagent_returned(st).await,
        Wake::BackgroundReturned => handle_background_returned(st).await,
        Wake::TimerFired => handle_timer_fired(st).await,
        Wake::Models(cache) => handle_models_returned(st, cache).await,
    }
}

/// 子 agent 结果自动起一个回合。
async fn handle_subagent_returned(st: &mut AppState) -> Result<AfterWake, AppLoopError> {
    // 复核必须留：唤醒只说「可能有」；`has_pending` **只读不取** —— 真正取走结果的是本回合开头的补投，双取会重复送达。
    let has_pending = st
        .subagent
        .as_ref()
        .is_some_and(|s| s.has_pending_results());
    if !has_pending {
        return Ok(AfterWake::Continue);
    }
    // 占位输入**不是**用户说的话 ⇒ `Role::Harness`；真正的内容是随后经 `Boundary::Deferred` 注入的那几条结果。
    let message = subagent_placeholder();
    // HEAD 基准必须在回合**之前**取，否则本回合自己的提交会漏掉。
    let (enabled, workspace) = st.follow_up_anchor_basis();
    let anchor = (enabled, workspace.clone(), crate::post_turn::git_head_async(workspace).await);
    let outcome = st.run_chain(message, None).await?;
    // 自动回合也要过追问判据：清单还有未完成项就得接着推进，不等用户开口。
    let lines = st.drive_auto_turn_follow_ups(outcome, anchor).await?;
    st.emit_lines(lines).await?;
    // 本臂 `continue`，走不到循环尾部那次刷新，故回合收场后在此刷一次视图。
    let loop_view = st.loop_state.as_ref().map(|s| s.view(false));
    st.push_view(loop_view).await?;
    Ok(AfterWake::Continue)
}

/// 后台命令结果自动起一个回合。
async fn handle_background_returned(st: &mut AppState) -> Result<AfterWake, AppLoopError> {
    // 会话 id 在**唤醒时**从共享槽读（`/new` / `/resume` 会换槽）⇒ 只看本会话的完成项；复核必须留：唤醒只说「可能有」，清扫是进程级的。
    let has_pending = st.backgrounds.as_ref().is_some_and(|context| {
        should_start_background_turn(context.tasks(), &context.session_id())
    });
    if !has_pending {
        return Ok(AfterWake::Continue);
    }
    // 占位输入**不是**用户说的话 ⇒ `Role::Harness`；真正的内容是随后经 `Boundary::Deferred` 注入的那几条结果。
    let message = background_placeholder();
    let (enabled, workspace) = st.follow_up_anchor_basis();
    let anchor = (enabled, workspace.clone(), crate::post_turn::git_head_async(workspace).await);
    let outcome = st.run_chain(message, None).await?;
    // 与子 agent 自动回合同规：收尾后过一遍追问判据。
    let lines = st.drive_auto_turn_follow_ups(outcome, anchor).await?;
    st.emit_lines(lines).await?;
    // 本臂 `continue`，走不到循环尾部那次刷新 —— 否则状态行会停在自动回合**之前**的读数上。
    let loop_view = st.loop_state.as_ref().map(|s| s.view(false));
    st.push_view(loop_view).await?;
    Ok(AfterWake::Continue)
}

/// 定时器到点：先推远下次唤醒，再起一个回合。
async fn handle_timer_fired(st: &mut AppState) -> Result<AfterWake, AppLoopError> {
    // **先推远下次唤醒**：不推远就会立刻再次就绪 ⇒ 忙转。
    let prompt = match st.loop_state.as_mut() {
        Some(state) => {
            state.advance();
            state.prompt.clone()
        }
        // 定时器已在其它分支被清掉（`/loop off` 与本分支的竞争）⇒ 什么都不做。
        None => return Ok(AfterWake::Continue),
    };
    // 标记「正在跑」：状态行要能看到 `正在跑` 而不是一个过期的「几分钟后」。
    let turning_view = st.loop_state.as_ref().map(|s| s.view(true));
    st.push_view(turning_view).await?;
    let _ = st.run_chain(loop_placeholder(&prompt), None).await;
    // 回合收场后刷新：本臂 `continue`，走不到循环尾部那次刷新。
    let idle_view = st.loop_state.as_ref().map(|s| s.view(false));
    st.push_view(idle_view).await?;
    Ok(AfterWake::Continue)
}

/// 后台模型目录到达（一次性）：进缓存并刷视图。
async fn handle_models_returned(
    st: &mut AppState,
    cache: Option<crate::provider::ModelCache>,
) -> Result<AfterWake, AppLoopError> {
    st.models_rx = None; // 目录只投一次；此后不再参与 `select!`
    if let Some(cache) = cache {
        st.config.registry.apply_model_cache(cache);
        let loop_view = st.loop_state.as_ref().map(|s| s.view(false));
        st.push_view(loop_view).await?;
    }
    Ok(AfterWake::Continue)
}

/// 一个请求处理完要发出的东西：`lines` 拼成一条 `Output`；`session_event` 排在 `Output` 之前（I2）。
#[derive(Default)]
struct RequestEffects {
    lines: Vec<String>,
    session_event: Option<Outbound<CodingView>>,
}

impl RequestEffects {
    fn lines(lines: Vec<String>) -> Self {
        Self {
            lines,
            session_event: None,
        }
    }
}

/// 分派一个 UI 请求；每个臂只负责改状态与产出要发的行。
async fn handle_request(st: &mut AppState, req: Request) -> Result<RequestEffects, AppLoopError> {
    match req {
        Request::Prompt(message) => st.handle_prompt(message).await,
        // `! command`：**不经过模型**、不起回合，直接在本机 shell 跑；输出既进 transcript（用户看）也进会话（下一回合模型看）。
        Request::RunShell { command } => st.handle_run_shell(command).await,
        // 设在 `Request::Prompt` **之后**只为读起来顺着「发话 → 配置」：`SetGoal` 只改 app 侧的目标状态，不产生任何 `Message`，也不起回合。
        Request::SetGoal { text } => Ok(st.handle_set_goal(text)),
        Request::Loop {
            interval_secs,
            prompt,
            run_now,
        } => Ok(st.handle_loop(interval_secs, prompt, run_now)),
        Request::LoopOff => Ok(st.handle_loop_off()),
        Request::SetThinking { visible } => {
            // 单向更新进程级镜像；UI 侧已本地即时生效。无输出。
            st.thinking_visible = visible;
            Ok(RequestEffects::default())
        }
        Request::SetTheme { theme } => Ok(st.handle_set_theme(theme)),
        Request::SetAgent { name } => Ok(st.handle_set_agent(name).await),
        Request::Plan { task } => st.handle_plan(task).await,
        Request::SetEffort { effort } => Ok(st.handle_set_effort(effort)),
        Request::SetContextWindow { tokens } => Ok(st.handle_set_context_window(tokens)),
        Request::SetModel { model, provider } => Ok(st.handle_set_model(model, provider)),
        Request::Login {
            provider,
            api_key,
            api_base,
        } => Ok(st.handle_login(provider, api_key, api_base).await),
        Request::SetWebSearch { field, value } => Ok(st.handle_set_websearch(field, value)),
        Request::Logout => Ok(st.handle_logout()),
        Request::NewSession => Ok(st.handle_new_session().await),
        Request::ClearSession => Ok(st.handle_clear_session().await),
        Request::Compact => st.handle_compact().await,
        Request::Remember { scope, text } => Ok(st.handle_remember(&scope, text)),
        Request::Export { path } => Ok(st.handle_export(path)),
        Request::ListSessions => Ok(st.handle_list_sessions()),
        Request::ResumeSession { target } => Ok(st.handle_resume_session(target).await),
        Request::SetCwd { path } => Ok(st.handle_set_cwd(path).await),
        Request::SetSandbox { off } => Ok(st.handle_set_sandbox(off).await),
    }
}

/// 请求收尾：发掉 `session_event` → `Output` → 整份视图快照（顺序是 I2 契约）。
async fn finish_request(st: &mut AppState) -> Result<(), AppLoopError> {
    // 每个请求处理完刷新快照（状态行不滞后），且**必须走 `build_view_with_loop`** —— 裸 `build_view` 会把 `loop_state` 填回 `None`，`/loop` 刚设好就被自己下一帧抹掉。
    let loop_view = st.loop_state.as_ref().map(|s| s.view(false));
    st.push_view(loop_view).await
}

/// 发掉一个请求的会话事件与命令行（`session_event` 抢在 `Output` 之前：I2）。
async fn emit_request_effects(
    st: &mut AppState,
    effects: RequestEffects,
) -> Result<(), AppLoopError> {
    // 会话出站必须抢在 `Output` 之前（I2）—— `SessionResumed` 的清屏会吃掉其后紧跟的提示。
    if let Some(msg) = effects.session_event {
        send_or_flush(&st.out_tx, msg, &mut st.debug, &st.stats, st.run_rounds).await?;
    }
    // 命令输出走 transcript（设计 §5：命令期间的诊断 → `Outbound::Output`）。
    if !effects.lines.is_empty() {
        send_or_flush(
            &st.out_tx,
            Outbound::Output(effects.lines.join("\n")),
            &mut st.debug,
            &st.stats,
            st.run_rounds,
        )
        .await?;
    }
    Ok(())
}

impl AppState {
    /// 一次 [`run_turn_chain`] 调用：所有调用点共用同一份参数接线。
    async fn run_chain(
        &mut self,
        message: Message,
        raw_user_text: Option<String>,
    ) -> Result<TurnOutcome, AppLoopError> {
        run_turn_chain(
            &mut self.agent,
            &mut self.wiring,
            &self.config,
            &mut self.turns,
            &mut self.stats,
            self.thinking_visible,
            &mut self.run_rounds,
            &self.out_tx,
            &mut self.sink_rx,
            &mut self.boundary_rx,
            self.subagent.as_ref(),
            self.debug.as_mut(),
            &self.debug_session_id,
            &self.worktree,
            message,
            raw_user_text,
            &self.todo_store,
            &mut self.last_view,
            &mut self.last_panel,
            &mut self.last_push,
            self.backgrounds.as_ref(),
        )
        .await
    }

    /// 重算整份视图并推给 UI；`last_view` / `last_panel` 必须同进。
    async fn push_view(
        &mut self,
        loop_view: Option<ys_tui_coding::LoopView>,
    ) -> Result<(), AppLoopError> {
        let view = build_view_with_loop(
            &self.config,
            &self.agent,
            &self.wiring,
            &self.config.registry,
            &self.state_store,
            &self.stats,
            self.session_started,
            self.theme,
            loop_view,
            self.goal.as_ref().map(|g| g.view()),
            panel_view(&self.todo_store, self.subagent.as_ref()),
            agent_view(&self.config, &self.factory.roles()),
            self.factory.web(),
            sandbox_off(&self.exec),
        );
        self.last_view = Some(view.clone());
        self.last_panel = Some(view.panel.clone());
        send_or_flush(
            &self.out_tx,
            Outbound::View(view),
            &mut self.debug,
            &self.stats,
            self.run_rounds,
        )
        .await
    }
}

impl AppState {
    /// `Request::Prompt`：skill 展开 → 回合边界注入 → 主回合 → 追问链（含收卷回合）。
    async fn handle_prompt(&mut self, message: Message) -> Result<RequestEffects, AppLoopError> {
        // 回合边界重扫：盘上技能变了才换快照 + 重建 agent（M1/M2/M3/M4/M4b/M5/M13）。
        let mut lines = self.rescan_skills_if_changed().await;
        self.emit_project_context_diags().await;
        // **标题素材取 skill 展开之前的用户原文**（C3）—— 展开后的正文是 `<skill …>` 信封，不能当标题。
        let raw_user_text = ys_wiring::sessions::user_text(&message);
        // `explicit` 必须在 move 之前算：用户这回合是不是直接说了「记住 X」（M9）。
        let explicit = raw_user_text
            .as_deref()
            .is_some_and(crate::reflect::is_explicit_request);
        // **`/skill-name` 展开**（唯一的 skill 接线点）：复用 `Request::Prompt` 而**不加协议变体**；必须在 `run_turn_once` 之前（展开后的正文才是本回合真正的输入），且**只作用于用户原文**。
        let message = expand_skill_invocation(message, &self.config.skills, self.config.log_path());
        // 用户新发言即解除 `subagent_await` 的等待（追问链自身的推进回合不走这里）。
        if let Some(s) = &self.subagent {
            s.clear_park();
        }
        self.inject_turn_boundary().await?;
        // 回合**前**记 HEAD，取点用 `config.cwd`（回合真正的工作目录）而非 `worktree.get()`：后者在共享工作区下是 `None`（绝大多数启动形态）⇒ 用它会让本功能静默永不生效；开关关时**不 spawn 两次 git**。
        let enabled = self.config.follow_up_on_commit();
        let workspace = enabled.then(|| self.config.cwd.clone());
        let head_before = crate::post_turn::git_head_async(workspace.clone()).await;
        // 本回合的起始下标：写后清零只看**本回合新增**的消息（扫整条会话会永久静音）。
        let turn_start_len = self.wiring.session_messages().len();
        let outcome = self.run_chain(message, raw_user_text).await?;
        // 复盘判据要的两样（**在追问链拿走 outcome 之前**取）：收场形态 + 本回合轮数。
        let summary = crate::reflect::TurnSummary::of(&outcome);
        let mut final_plan_lines = drive_follow_ups(
            self,
            outcome,
            enabled,
            workspace.as_deref(),
            head_before,
            &mut lines,
        )
        .await?;
        // 达成时的清单快照必须**在追问循环之后**落到 transcript —— 那时清单已被 `apply` 的硬规则清空，只能在 `advance` 判定时当场取。
        lines.append(&mut final_plan_lines);
        // 自学习回路：回合结束后跑一次复盘（判据不满足则只推进计数、不发任何输出）。
        lines.extend(self.run_reflect_after_turn(summary, explicit, turn_start_len).await?);
        Ok(RequestEffects::lines(lines))
    }

    /// 自动回合的追问基准：`(开关, 工作区, 回合前的 HEAD)`；开关关时后两项全 `None`，不 spawn git。
    fn follow_up_anchor_basis(&self) -> (bool, Option<PathBuf>) {
        let enabled = self.config.follow_up_on_commit();
        (enabled, enabled.then(|| self.config.cwd.clone()))
    }

    /// 自动回合（子 agent / 后台命令结果）收尾后走**同一份**追问判据：清单还有未完成项就继续推进，不等用户开口。
    async fn drive_auto_turn_follow_ups(
        &mut self,
        outcome: TurnOutcome,
        anchor: (bool, Option<PathBuf>, Option<String>),
    ) -> Result<Vec<String>, AppLoopError> {
        let (enabled, workspace, head_before) = anchor;
        let mut lines = Vec::new();
        let mut final_plan_lines = drive_follow_ups(
            self,
            outcome,
            enabled,
            workspace.as_deref(),
            head_before,
            &mut lines,
        )
        .await?;
        lines.append(&mut final_plan_lines);
        Ok(lines)
    }

    /// 往 transcript 追加若干行；空集合不发，保持零流量。
    async fn emit_lines(&mut self, lines: Vec<String>) -> Result<(), AppLoopError> {
        if lines.is_empty() {
            return Ok(());
        }
        send_or_flush(
            &self.out_tx,
            Outbound::Output(lines.join("\n")),
            &mut self.debug,
            &self.stats,
            self.run_rounds,
        )
        .await
    }

    /// 回合边界重扫技能目录：盘上技能变了才重建 agent（M1/M2/M3/M4/M4b/M5/M13）。
    async fn rescan_skills_if_changed(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        let roots = self.factory.skill_roots(&self.config.cwd);
        let (entries, diags) = crate::skills::scan(&roots);
        let fresh = crate::skills::catalogue(entries, crate::skills::Budget::default());
        let current = self.factory.catalogue().snapshot();
        if fresh == *current {
            return lines;
        }
        let role = match current_role(&self.factory, self.config.current_agent.as_deref()) {
            Ok(role) => role,
            Err(_) => return lines,
        };
        // M13：先按新目录 build 成功，再 swap 快照与 config；失败则旧状态一字不改。
        let rebuilt = rebuild_agent_with_catalogue(
            &self.factory,
            &self.todo_store,
            self.memory_store.as_ref(),
            &mut self.agent,
            &mut self.subagent,
            &self.config.cwd,
            role.as_ref(),
            "技能目录重扫失败",
            &fresh,
        )
        .await;
        if let Err(e) = rebuilt {
            lines.push(format!("警告：{e}"));
            return lines;
        }
        self.factory.catalogue().swap_if_changed(fresh.clone());
        self.config.skills = fresh.entries;
        self.config.skills_omitted = fresh.omitted;
        let all = diags;
        if !all.is_empty() {
            let _ = send_or_flush(
                &self.out_tx,
                Outbound::Output(all.join("\n")),
                &mut self.debug,
                &self.stats,
                self.run_rounds,
            )
            .await;
        }
        lines
    }

    /// 每回合边界独立发一次项目上下文诊断：与技能目录是否变化解耦。
    async fn emit_project_context_diags(&mut self) {
        let diags = crate::prompt::project_context_diags(&self.config.cwd);
        if diags.is_empty() {
            return;
        }
        let _ = send_or_flush(
            &self.out_tx,
            Outbound::Output(diags.join("\n")),
            &mut self.debug,
            &mut self.stats,
            self.run_rounds,
        )
        .await;
    }

    /// 回合末自学习：判据同步跑，**开始行赶在 await 之前落地**，结果行进 `lines`。
    async fn run_reflect_after_turn(
        &mut self,
        summary: crate::reflect::TurnSummary,
        explicit: bool,
        turn_start_len: usize,
    ) -> Result<Vec<String>, AppLoopError> {
        let history = self.wiring.session_messages().to_vec();
        let wrote = crate::reflect::called_remember(&history, turn_start_len);
        let history_tokens = ys_loop::token::estimate_session_tokens(&history);
        let plan = crate::reflect::plan_reflect(crate::reflect::PlanCtx {
            state: &mut self.reflect,
            config: &self.config,
            agent: &self.agent,
            model: self.wiring.model_arc(),
            history_tokens,
            summary,
            explicit,
            wrote_this_turn: wrote,
        });
        if !plan.is_run() {
            return Ok(Vec::new());
        }
        // 开始行当场发（单独一条 `Outbound::Output`，由 TUI 挂状态行）；不跟结果行拼成一条。
        // 发送失败（消费者已消失）**不短路**：复盘照跑，否则计数与归零语义会漏。
        let sent = send_or_flush(
            &self.out_tx,
            Outbound::Output(crate::reflect::START_LINE.to_string()),
            &mut self.debug,
            &self.stats,
            self.run_rounds,
        )
        .await;
        let line = crate::reflect::finish_reflect(
            &mut self.reflect,
            &mut self.agent,
            plan,
            history,
        )
        .await;
        // 只有开始行真的发出去了才把结果行进 lines（否则屏上凭空多一条结果行）。
        if sent.is_err() {
            return Ok(Vec::new());
        }
        Ok(vec![line])
    }

    /// 回合边界的清单 / 目标块 / 记忆索引注入：`Role::Harness` + 直接 append（不发事件）。
    async fn inject_turn_boundary(&mut self) -> Result<(), AppLoopError> {
        // **回合边界 · 清单注入**：在回合之前把当前清单推进上下文，使本回合每一轮都看得见；`Role::Harness` + 直接 append 不发事件（UI 不显示）；判据是纯函数（见 [`crate::todo_inject`]）：状态变了 **或** 历史里找不到标记 ⇒ 注入（压缩后自愈）。
        if crate::todo_inject::should_inject(
            &self.todo_store,
            self.last_injected_rev,
            self.wiring.session_messages(),
        ) {
            let text = crate::todo_inject::injection_text(&self.todo_store);
            self.wiring
                .append_message(Message {
                    role: Role::Harness,
                    content: vec![ContentBlock::Text { text }],
                })
                .await?;
            self.last_injected_rev = Some(self.todo_store.revision());
        }
        // **回合边界 · 目标块注入**：与清单注入同规（`Role::Harness`、直接 append 不发事件、靠标记自愈）；目标块**字节恒定**（`marker_text()` 不含回合序号）⇒ 只要历史里找不到标记就补一份。
        if let Some(g) = &self.goal {
            let goal_text = g.marker_text();
            let already = self.wiring.session_messages().iter().any(|m| {
                m.content.iter().any(|b| match b {
                    ContentBlock::Text { text } => text.contains("<goal_brief"),
                    ContentBlock::ToolResult { content, .. } => content.contains("<goal_brief"),
                    _ => false,
                })
            });
            if !already {
                self.wiring
                    .append_message(Message {
                        role: Role::Harness,
                        content: vec![ContentBlock::Text { text: goal_text }],
                    })
                    .await?;
            }
        }
        // **回合边界 · 记忆索引注入**：与清单 / 目标块同规；判据是纯函数（见 [`crate::memory_inject`]）：索引非空 且 历史里没有当前哈希的标记 ⇒ 注入。
        if let Some(store) = &self.memory_store {
            let block = store.index_block();
            if crate::memory_inject::should_inject(
                store.index_hash(),
                &block,
                self.wiring.session_messages(),
            ) {
                self.wiring
                    .append_message(Message {
                        role: Role::Harness,
                        content: vec![ContentBlock::Text { text: block }],
                    })
                    .await?;
            }
        }
        Ok(())
    }

    /// `! command`：**不经过模型**、不起回合，直接在本机 shell 跑；输出既进 transcript（用户看）也进会话（下一回合模型看）。
    async fn handle_run_shell(&mut self, command: String) -> Result<RequestEffects, AppLoopError> {
        let Self {
            config,
            wiring,
            exec,
            out_tx,
            boundary_rx,
            debug,
            stats,
            run_rounds,
            ..
        } = self;
        let mut lines: Vec<String> = Vec::new();
        // 先告诉 UI「本条请求开始执行」：它在回合中排队时在飞位已被本回合自己的出站消息清掉 ⇒ 不重亮它，Esc 就取消不了下面这段可能跑满 300s 的命令。
        send_or_flush(out_tx, Outbound::RequestStarted, debug, stats, *run_rounds).await?;
        // 取消**只由工具自己**推动：drop future 只剩 `kill_on_drop`，它只杀直接子进程 ⇒ 孙进程成孤儿。
        let local = Arc::new(QueueBoundarySource::new());
        let tool = run_shell_tool(&config.cwd, exec);
        let ctx = run_shell_tool_context(local.as_ref(), &config.cwd);
        let call = async {
            use ys_tool::Tool as _;
            tool.call(serde_json::json!({ "command": command }), ctx)
                .await
        };

        let body = match run_shell_wait(call, boundary_rx, local.as_ref()).await {
            Ok(result) => {
                if result.content.trim().is_empty() {
                    lines.push("(no output)".to_string());
                } else {
                    lines.push(result.content.clone());
                }
                shell_harness_text(&command, &result.content)
            }
            Err(e) if is_user_abort(&e) => {
                lines.push(format!("已取消：! {command}"));
                format!("! {command}\n\n（命令被取消，无输出）")
            }
            Err(e) => {
                let text = run_shell_error_text(&e);
                lines.push(text.clone());
                shell_harness_text(&command, &text)
            }
        };

        let message = Message {
            role: Role::Harness,
            content: vec![ContentBlock::Text { text: body }],
        };
        if let Err(e) = wiring.append_message(message).await {
            // 命令已经跑完，会话写失败不该让整个 app 循环挂掉。
            lines.push(format!("会话追加失败：{e}"));
        }
        Ok(RequestEffects::lines(lines))
    }

    /// 设 / 作废目标：**不起回合**，只改 app 侧状态。
    fn handle_set_goal(&mut self, text: Option<String>) -> RequestEffects {
        let mut lines: Vec<String> = Vec::new();
        match text {
            Some(t) => {
                let note = format!(
                    "目标已设：{t}（上限 {} 回合；Esc 中断当前回合，/goal clear 作废）",
                    crate::goal_state::GOAL_TURN_CAP
                );
                self.goal = Some(crate::goal_state::GoalState::new(t));
                lines.push(note);
            }
            None => {
                self.goal = None;
                lines.push("目标已作废".to_string());
            }
        }
        // **不起回合**：设目标只是登记一个验收对象（D-A），什么时候开始干活由用户下一条输入决定；也**不动历史** —— 目标块由下个回合边界注入送达模型。
        RequestEffects::lines(lines)
    }

    /// 登记定时循环：**只登记，不起回合**；再敲一次即覆盖（不叠加、不排队）。
    fn handle_loop(&mut self, interval_secs: u64, prompt: String, run_now: bool) -> RequestEffects {
        // **只登记，不起回合**：跑回合的唯一入口是 `Wake::TimerFired`；`run_now` 把首次唤醒设成**现在** ⇒ 首个回合当场起来，缺省 `false` 则等满一个间隔；**再敲一次即覆盖**（不叠加、不排队）。
        let interval = std::time::Duration::from_secs(interval_secs);
        let first = if run_now {
            Instant::now()
        } else {
            Instant::now() + interval
        };
        self.loop_state = Some(LoopState {
            next_at: first,
            interval,
            prompt,
        });
        // **不在这里刷视图**：本臂末尾落到循环尾部的统一刷新（那里已用 `build_view_with_loop` 带上 `loop_state`）；多刷一次会让每个 `/loop` 产生两个 `View`。
        RequestEffects::default()
    }

    /// `/loop off`：停的是下一次唤醒，已在跑的回合不中断。
    fn handle_loop_off(&mut self) -> RequestEffects {
        let mut lines: Vec<String> = Vec::new();
        // **已在跑的回合不中断**：取消只影响「下一次唤醒」；没在跑就不发文案（`/loop off` 幂等），且**不得 `push("")`** —— 全空串的 `Vec` 是 non-empty，会落一条空白 System 行。
        if self.loop_state.take().is_some() {
            lines.push("Loop stopped.".to_string());
        }
        // 视图交给循环尾部的统一刷新（它按 `loop_state` 现算，此刻已是 `None`）。
        RequestEffects::lines(lines)
    }

    /// `/remember <scope> <文本>`：直接写一条（不过模型、不看计数，M9）。
    fn handle_remember(&mut self, scope: &str, text: String) -> RequestEffects {
        let Some(store) = &self.memory_store else {
            return RequestEffects::lines(vec![
                "记忆开关是关的（config.toml 的 memory）—— 打开后才能写记忆".to_string(),
            ]);
        };
        let Some(scope) = ys_tools_memory::Scope::parse(scope) else {
            return RequestEffects::lines(vec![format!(
                "未知 scope ({scope})；合法值只有两个：user、project"
            )]);
        };
        let id = crate::reflect::derive_id(&text);
        let session = ys_wiring::session_id_for(self.wiring.session_path());
        let source = Some(session.as_str()).filter(|id| !id.is_empty());
        let lines = match store.add_in(scope, &id, &text, source) {
            Ok(entry) => vec![format!("已记下 ({})：{}", entry.id, entry.text)],
            // 撞 id（同句重说）⇒ 给可操作的话，而不是让人去 `revise` 一个自己看不见的 id。
            Err(ys_tools_memory::MemoryReject::DuplicateId(found)) => {
                if store
                    .profile_snapshot()
                    .iter()
                    .any(|e| e.id == found && e.text == text)
                    || store
                        .snapshot()
                        .iter()
                        .any(|e| e.id == found && e.text == text)
                {
                    vec![format!("这句已经记下了 ({found})，无需重复")]
                } else {
                    vec![format!(
                        "已有不同内容占用了同一个 id ({found})；换一种说法再试"
                    )]
                }
            }
            Err(reject) => vec![reject.message()],
        };
        RequestEffects::lines(lines)
    }

    /// 切主题：合法名落盘，非法名只警告（不落盘）。
    fn handle_set_theme(&mut self, name: String) -> RequestEffects {
        let mut lines: Vec<String> = Vec::new();
        // 协议层只承载 kebab-case 名、不解析（`ThemeKind` 归 `ys-tui-coding`）：非法名只警告、**不落盘**；主题是全局偏好，不进 session meta。
        match ThemeKind::from_str(&name) {
            Ok(kind) => {
                self.theme = kind;
                // 读现有 state 再改自己的字段：直接构造字面量会清掉 provider/model。
                let mut st = self.state_store.load();
                st.theme = Some(kind.name().to_string());
                if let Err(e) = self.state_store.save(&st) {
                    lines.push(format!("Warning: Could not persist theme: {e}"));
                }
                // **不回显**：UI 侧已写了一条 `theme: <name>` —— 单向持久化同步不产生用户可见输出，否则每条命令打两遍。
            }
            Err(e) => lines.push(format!("Warning: {e}")),
        }
        RequestEffects::lines(lines)
    }

    /// 切主 agent（`None` / `general` ⇒ 回 general；未知名 ⇒ 一行提示且状态一字不改）。
    async fn handle_set_agent(&mut self, name: Option<String>) -> RequestEffects {
        let sw = self.switch_agent(name.as_deref()).await;
        RequestEffects::lines(sw.lines)
    }

    /// `/sandbox off|on`：会话级改沙箱覆盖档位并重建工具表 / 子表 / `!` 执行器；**不写盘**，`plan` 恒只读。
    async fn handle_set_sandbox(&mut self, off: bool) -> RequestEffects {
        let before = self.factory.sandbox_override();
        // `plan` 是只读内置角色，`ro` 恒压过 off：提前告知，不重建。
        let readonly = self
            .config
            .current_agent
            .as_deref()
            .is_some_and(crate::roles::is_readonly_builtin);
        if off && readonly {
            return RequestEffects::lines(vec![
                "警告：当前只读角色 plan 恒 ro，不受 /sandbox off 影响".to_string(),
            ]);
        }
        let target = if off { Some("off".to_string()) } else { None };
        // 已经是要的档位 ⇒ 不改但给一句反馈。
        if before == target {
            return RequestEffects::lines(vec![sandbox_line(&self.exec)]);
        }
        let role = match current_role(&self.factory, self.config.current_agent.as_deref()) {
            Ok(role) => role,
            Err(line) => return RequestEffects::lines(vec![line]),
        };
        self.factory.set_sandbox_override(target);
        // `/sandbox` 是人敲的命令（P1 允许换档）⇒ 只有这里采用重建出的执行器；写根仍是启动期那份。
        match rebuild_agent(
            &self.factory,
            &self.todo_store,
            self.memory_store.as_ref(),
            &mut self.agent,
            &mut self.subagent,
            &self.config.cwd,
            role.as_ref(),
            "无法切换沙箱档位",
        )
        .await
        {
            Ok(built_exec) => self.exec = built_exec,
            Err(e) => {
                self.factory.set_sandbox_override(before);
                return RequestEffects::lines(vec![format!("警告：{e}，保持当前沙箱不变")]);
            }
        }
        RequestEffects::lines(vec![sandbox_line(&self.exec)])
    }

    /// `/cd <dir>`：换工作区（工具表 / 提示词 / 沙箱写根 / 记忆作用域四者一起换）；校验全前置，失败一字不改。
    async fn handle_set_cwd(&mut self, path: String) -> RequestEffects {
        // 相对路径的基准是**当前工作区**（`config.cwd`），不是进程 cwd。
        let raw = Path::new(&path);
        let candidate = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.config.cwd.join(raw)
        };
        let target = match resolve_cd_target(&candidate) {
            Ok(target) => target,
            Err(line) => return RequestEffects::lines(vec![line]),
        };
        if crate::same_dir(&target, &self.config.cwd) {
            return RequestEffects::lines(vec![format!(
                "cwd: {}（未变）",
                self.config.cwd.display()
            )]);
        }
        let role = match current_role(&self.factory, self.config.current_agent.as_deref()) {
            Ok(role) => role,
            Err(line) => return RequestEffects::lines(vec![line]),
        };
        // 会话 meta 还没落盘也得先把**旧** cwd 钉住：`SessionMeta.cwd` 是启动归属目录，不能随 `/cd` 漂。
        let pin_cwd = self.wiring.meta().is_none_or(|m| m.cwd.is_none());
        let old_cwd = self.config.cwd.clone();
        if let Err(e) = install_agent(
            &self.factory,
            &self.todo_store,
            self.memory_store.as_ref(),
            &mut self.agent,
            &mut self.config,
            &mut self.subagent,
            &target,
            role.as_ref(),
        )
        .await
        {
            return RequestEffects::lines(vec![format!("警告：{e}，保持当前工作区不变")]);
        }
        let to_shared = crate::same_dir(&target, &self.default_workspace);
        let binding = if to_shared {
            None
        } else {
            Some(WorktreeBinding::from_path(target.clone()))
        };
        self.worktree.record(binding);
        // 两个 meta 字段都只在重建成功后写 ⇒ 失败时无副作用；`workspace` 回共享时清掉，否则 `/resume` 会回旧目录。
        let mut lines = vec![format!("cwd: {}", self.config.cwd.display())];
        lines.extend(crate::prompt::project_context_diags(&self.config.cwd));
        let pin = pin_cwd.then(|| old_cwd.clone());
        let touched = pin.is_some() || to_shared;
        if touched {
            let written = self
                .wiring
                .update_meta(|meta| {
                    if meta.cwd.is_none()
                        && let Some(old) = pin.clone()
                    {
                        meta.cwd = Some(old);
                    }
                    if to_shared {
                        meta.workspace = None;
                    }
                })
                .await;
            if let Err(e) = written {
                lines.push(format!("警告：会话 meta 写入失败（{e}）"));
            }
        }
        RequestEffects::lines(lines)
    }

    /// `/plan [<任务>]`：切只读主 agent；有任务就在新角色下起一个回合。**切换失败则不派活** —— 任务不能退回 `general`（可写）跑。
    async fn handle_plan(&mut self, task: Option<Message>) -> Result<RequestEffects, AppLoopError> {
        let sw = self.switch_agent(Some("plan")).await;
        // 提示行必须先于回合落地：`lines` 要等整个回合跑完才随 `emit_request_effects` 发出。
        if !sw.lines.is_empty() {
            send_or_flush(
                &self.out_tx,
                Outbound::Output(sw.lines.join("\n")),
                &mut self.debug,
                &self.stats,
                self.run_rounds,
            )
            .await?;
        }
        match plan_task_to_dispatch(task, sw.ok) {
            Some(task) => self.handle_prompt(task).await,
            None => Ok(RequestEffects::default()),
        }
    }

    /// 回合边界（追问链的每轮之间）：把已排队的 `request_rx` 里**当场能应用**的请求应用掉 —— `SetAgent`
    /// 立即换角色（下一追问回合即按新角色跑），其余原样入队给 `next_wake`（保序），不丢。
    async fn drain_turn_edge_requests(&mut self) -> Result<Vec<String>, AppLoopError> {
        let mut lines = Vec::new();
        while let Ok(req) = self.request_rx.try_recv() {
            match req {
                Request::SetAgent { name } => {
                    let sw = self.switch_agent(name.as_deref()).await;
                    lines.extend(sw.lines);
                }
                other => self.pending_requests.push_back(other),
            }
        }
        Ok(lines)
    }

    /// 切主 agent 的唯一实现（`/agent <name>` 与 `/plan` 共用）；`ok` 为假 ⇒ 新角色**没生效**。
    async fn switch_agent(&mut self, name: Option<&str>) -> AgentSwitch {
        // 回合边界消费（`request_rx` 只在回合之间被读）；切换不动历史、不写 meta（由下一回合末 `finalize_turn_meta` 落盘）。
        let before = model_snapshot(&self.config);
        let plugins = match fold_plugins(
            &self.factory,
            &self.todo_store,
            self.memory_store.as_ref(),
            &self.config.cwd,
        )
        .await
        {
            Ok(plugins) => plugins,
            Err(e) => return AgentSwitch::failed(vec![format!("警告：插件折表失败（{e}）")]),
        };
        let sw = apply_agent_switch(
            &self.factory,
            plugins,
            &mut self.agent,
            &mut self.config,
            &mut self.subagent,
            &self.worktree,
            &self.default_workspace,
            name,
        );
        record_model_change(
            &mut self.debug,
            &self.debug_session_id,
            &before,
            &self.config,
            "agent",
        );
        sw
    }

    /// 改思考档位（不支持时由能力函数给出 warning）。
    fn handle_set_effort(&mut self, effort: Option<ys_core::EffortLevel>) -> RequestEffects {
        // 设置照常保存 + 重建 model；不支持的 provider 由能力函数给出 warning。
        let before = model_snapshot(&self.config);
        let lines = capabilities::set_effort(&mut self.config, &mut self.wiring, effort);
        record_model_change(
            &mut self.debug,
            &self.debug_session_id,
            &before,
            &self.config,
            "effort",
        );
        RequestEffects::lines(lines)
    }

    /// 运行中覆盖当前模型的 context window。
    fn handle_set_context_window(&mut self, tokens: Option<usize>) -> RequestEffects {
        let before = model_snapshot(&self.config);
        let model = self.config.effective_model();
        let lines = capabilities::set_context_window(&mut self.config, &model, tokens);
        record_model_change(
            &mut self.debug,
            &self.debug_session_id,
            &before,
            &self.config,
            "context_window",
        );
        RequestEffects::lines(lines)
    }

    /// 切模型（provider 为 `None` 时由 app 侧反查）。
    /// `/login` 选搜索后端：写盘 + 更新内存 + 热生效（实现在 [`crate::capabilities::set_websearch`]）。
    fn handle_set_websearch(&mut self, field: String, value: String) -> RequestEffects {
        let lines =
            capabilities::set_websearch(&mut self.config, self.factory.web(), &field, &value);
        RequestEffects::lines(lines)
    }

    fn handle_set_model(&mut self, model: String, provider: Option<String>) -> RequestEffects {
        let before = model_snapshot(&self.config);
        let lines = capabilities::set_model(
            &mut self.config,
            &mut self.wiring,
            &self.state_store,
            &model,
            provider.as_deref(),
        );
        record_model_change(
            &mut self.debug,
            &self.debug_session_id,
            &before,
            &self.config,
            "model",
        );
        RequestEffects::lines(lines)
    }

    /// 登录一个 provider：目录先拉端点、拉不到回落内置种子。
    async fn handle_login(
        &mut self,
        provider: String,
        api_key: String,
        api_base: Option<String>,
    ) -> RequestEffects {
        // 目录的**第一手来源是端点本身**（`fetch_models` 自带 5s 超时）；拉不到（超时 / 401 / 空目录 / 该端点无此接口）时**回落到内置种子**（[`ProviderRegistry::seed_catalog`]）；两条路径的收尾一致：目录进 registry 缓存。
        let base =
            match capabilities::resolve_login_base(&self.config, &provider, api_base.as_deref()) {
                Err(msg) => return RequestEffects::lines(msg),
                Ok(base) => base,
            };
        // Esc 可打断这次拉取（命令不过 `BasicLoop`，没人读 `Boundary`）；取消 = **什么也不改**。
        let fetched = cancel_on_abort(
            ProviderRegistry::fetch_models(&base, &api_key),
            &mut self.boundary_rx,
        )
        .await;
        let Some(fetched) = fetched else {
            crate::log_line(
                self.config.log_path(),
                "Login cancelled by user (Esc) — nothing changed",
            );
            return RequestEffects::lines(vec![
                "Login cancelled. Nothing was changed.".to_string(),
            ]);
        };
        let mut catalog = login_catalog(&mut self.config, &base, fetched);
        // 过滤后可能**一条不剩** —— 那等同于「拉不到目录」⇒ 走种子回落。
        if catalog.as_ref().is_some_and(|c| c.is_empty()) {
            catalog = None;
        }
        // 目录拉不到时**回落到内置种子**：种子是模型名的兜底来源，不是主来源（构造时已进 `model_cache`，故不需再写一次）。
        if catalog.is_none() {
            catalog = seed_catalog(&self.config, &provider);
        }
        let lines = capabilities::login(
            &mut self.config,
            &mut self.wiring,
            &self.state_store,
            &provider,
            &api_key,
            api_base.as_deref(),
            catalog.as_deref(),
        );
        if let Some(models) = catalog {
            let mut cache = ModelCache::new();
            cache.insert(base.trim_end_matches('/').to_string(), models);
            self.config.registry.apply_model_cache(cache);
        }
        RequestEffects::lines(lines)
    }

    /// 登出当前 provider。
    fn handle_logout(&mut self) -> RequestEffects {
        RequestEffects::lines(capabilities::logout(
            &mut self.config,
            &mut self.wiring,
            &self.state_store,
        ))
    }

    /// `/new`：先清理旧会话的后台命令，再换会话与 debug 文件。
    async fn handle_new_session(&mut self) -> RequestEffects {
        // **清理点（`/new`）**：必须在换会话**之前**记住**旧**会话 id —— 注册表条目按**启动时**的槽值打标签，拿新 id 去清理会**打空**。
        let old_session = background_session_id(self.backgrounds.as_ref());
        // 旧会话整体作废 ⇒ 杀它的后台命令进程组 + 删它的落盘目录；落在换会话**之前**。
        if let Some(session) = old_session.as_deref() {
            discard_session_backgrounds(self.backgrounds.as_ref(), session);
        }
        let lines = capabilities::new_session(&mut self.wiring).await;
        // **定时循环随会话作废**：循环归 session，新会话没有定时器、旧的那条便无主语；不静默继承（`/new` 想的是「重新开始」）。
        self.loop_state = None;
        // 新会话 = 新的会话起点（状态行的时长据此重置）。
        self.session_started = Instant::now();
        // 换会话也换了文件 —— 刷新给 `main` 的退出提示快照。
        self.session_path.record(self.wiring.session_path());
        // 清单真值跟随会话文件：只换内部路径，`todo` 工具持有的 `Arc` 不变 ⇒ 不需要重建工具表。
        self.factory.todo().retarget(self.wiring.session_path());
        // 自学习回路的两个跨回合计数随会话归零（设计 §5：`/new` 归零，不跟历史恢复）。
        self.reflect.reset();
        // `/new` **切新 debug 文件**（旧文件自然结束），并开一个新的 run。
        self.rebind_debug_file(true);
        RequestEffects::lines(lines)
    }

    /// `/clear`：与 `/new` 完全一致，但只在成功时清屏。
    async fn handle_clear_session(&mut self) -> RequestEffects {
        // **清理点（`/clear`）**：与 `/new` 完全一致 —— 旧会话整体作废（进程组要杀、落盘目录要删），且必须在换会话**之前**取旧 id。
        let old_session = background_session_id(self.backgrounds.as_ref());
        if let Some(session) = old_session.as_deref() {
            discard_session_backgrounds(self.backgrounds.as_ref(), session);
        }
        let (out_lines, ok) = capabilities::clear_session(&mut self.wiring).await;
        // 与 `/new` 同理：循环归 session，清理即作废。
        self.loop_state = None;
        // 新会话 = 新的会话起点（状态行的时长据此重置）。
        self.session_started = Instant::now();
        // 换会话也换了文件 —— 刷新给 `main` 的退出提示快照。
        self.session_path.record(self.wiring.session_path());
        // `/clear` 同理：清理后的会话清单从空开始。
        self.factory.todo().retarget(self.wiring.session_path());
        // 同 `/new`：两个跨回合计数随会话归零。
        self.reflect.reset();
        // 与 `/new` 一样切新 debug 文件（旧文件自然结束）并开一个新的 run。
        self.rebind_debug_file(true);
        // **只在成功时清屏**：失败时清屏会出现「屏空了、历史其实还在」；`session_event` 排在 `Output` 之前（I2）。
        RequestEffects {
            lines: out_lines,
            session_event: ok.then_some(Outbound::SessionCleared),
        }
    }

    /// `/new` / `/clear` / `/resume` 之后重绑 debug 文件：新文件 + 新 run + 会话 id；`switch_file` 决定是否切到当前会话的文件。
    fn rebind_debug_file(&mut self, switch_file: bool) {
        if let Some(sink) = self.debug.as_mut() {
            if switch_file && let Some(path) = sink.path_for_session(self.wiring.session_path()) {
                sink.switch_file(&path);
            }
            self.debug_run += 1;
            sink.begin_run(self.debug_run, crate::unix_now_ms());
            self.debug_session_id = ys_wiring::session_id_for(self.wiring.session_path());
            if let Some(trace) = &self.model_trace {
                trace.attach(sink.handle(), self.debug_session_id.clone());
            }
            crate::emit_run_start(
                sink,
                &self.config,
                self.wiring.session_path(),
                &self.debug_session_id,
                &self.debug_tools,
            );
        }
    }

    /// 压缩上下文：先发开始行（压不了则只发受阻文案）。
    async fn handle_compact(&mut self) -> Result<RequestEffects, AppLoopError> {
        // 窗口与策略都取自 `config` —— 与 agent 每回合用的那份同源。
        let policy = self.config.compact_policy();
        // 固定开销取自 **agent 自己持有的** `limits` ⇒ 与自动压缩**同一口径**。
        let fixed = self.agent.fixed_prompt_tokens();
        // 活对话的 system（同理取自 agent）⇒ 摘要请求复用前缀、命中 KV cache。
        let live_system = self.agent.system_prompt().map(str::to_string);
        let window = self.config.effective_context_window();
        // **开始提示必须先于这次 `await` 落地**：摘要是独立模型调用（实测数十秒），攒到 `lines` 里与收场行一起发就等于压缩全程冻住屏幕；压不了的情形**不得**先打「正在压缩」。
        match capabilities::compact_opening(&self.wiring, &policy, window, fixed) {
            CompactOpening::Blocked(blocked) => Ok(RequestEffects::lines(blocked)),
            CompactOpening::Start(opening) => {
                send_or_flush(
                    &self.out_tx,
                    Outbound::Output(opening),
                    &mut self.debug,
                    &self.stats,
                    self.run_rounds,
                )
                .await?;
                let lines = capabilities::compact(
                    &mut self.wiring,
                    &policy,
                    window,
                    fixed,
                    live_system.as_deref(),
                )
                .await;
                Ok(RequestEffects::lines(lines))
            }
        }
    }

    /// 导出会话。
    fn handle_export(&mut self, path: Option<PathBuf>) -> RequestEffects {
        RequestEffects::lines(capabilities::export(&self.wiring, path))
    }

    /// 列出可恢复会话。
    fn handle_list_sessions(&mut self) -> RequestEffects {
        match self.wiring.sessions_dir_path() {
            // I13：内存会话不可恢复 —— **只**提示，不发列表（不弹浮层）。
            None => RequestEffects::lines(vec![
                "Cannot list sessions: this session is not persisted.".to_string(),
            ]),
            // I4：**空列表也要发** —— UI 据此提示「没有可恢复的会话」。
            Some(dir) => RequestEffects {
                lines: Vec::new(),
                session_event: Some(Outbound::SessionList(capabilities::list_sessions(dir))),
            },
        }
    }

    /// 恢复既有会话（`/resume`）：换会话、换工作区、换 debug 文件。
    async fn handle_resume_session(&mut self, target: String) -> RequestEffects {
        // `/resume` 前后的会话路径：相同 ⇒ 追加同一文件；不同 ⇒ 切文件。
        let path_before = self.wiring.session_path().map(Path::to_path_buf);
        // **清理点（`/resume`）**：记住**旧**会话 id —— 恢复成功后槽里就是新 id，旧会话的命令要按旧 id 才能命中。
        let old_session = background_session_id(self.backgrounds.as_ref());
        let (mut lines, resumed) = capabilities::resume_session(
            &mut self.config,
            &mut self.wiring,
            &self.state_store,
            &target,
        )
        .await;
        let Some(r) = resumed else {
            return RequestEffects::lines(lines);
        };
        // **`--resume` 不自动续跑**（`loop_state` 从不落盘）；但**同路径不是「换会话」**：批到同一文件时只开新 run，工作区未变、循环依旧有效 ⇒ **保留**。
        let switched = self.wiring.session_path().map(Path::to_path_buf) != path_before;
        if switched && self.loop_state.take().is_some() {
            lines.push("Loop stopped (session changed). Use /loop to restart.".to_string());
        }
        // 目标会话与当前会话**不同** ⇒ 旧会话的后台命令对新工作区无意义 ⇒ 杀掉；同一会话 ⇒ 不动，否则会杀掉本会话自己的命令。
        if let Some(old) = old_session.as_deref()
            && background_session_id(self.backgrounds.as_ref()).as_deref() != Some(old)
        {
            kill_background_session(self.backgrounds.as_ref(), old);
        }
        // **I9：thinking 三方真值必须一次对齐** —— `thinking_visible` **每回合末无条件写进 meta**，只改 UI 真值而漏了它 ⇒ 切换后第一个回合就把旧会话的值写进新会话 meta。
        self.thinking_visible = r.thinking_visible;
        // 决策 5：`TurnStats` 由目标 meta 重新播种；`turns` 是「本**进程**回合序」，**不归零** —— 两者语义不同，刻意分叉。
        self.stats = crate::seed_stats(&self.wiring);
        self.session_started = Instant::now();
        // **I3：会话路径快照必须刷新** —— 否则退出提示仍指向旧会话。
        self.session_path.record(self.wiring.session_path());
        // 清单真值跟随目标会话文件（`/resume` 把清单也一起恢复）。
        self.factory.todo().retarget(self.wiring.session_path());
        // 计数**不跟历史恢复**：换了会话（同路径不换）就归零。
        if switched {
            self.reflect.reset();
        }
        // 按目标 meta 记录重建 agent（工具表 + working_dir + system prompt 一起换）；折表与装配都由本函数按目标工作区一次完成。
        if let Some(msg) = apply_resumed_workspace(
            &self.factory,
            &self.todo_store,
            self.memory_store.as_ref(),
            &mut self.agent,
            &mut self.config,
            &mut self.subagent,
            &self.worktree,
            &self.default_workspace,
            r.workspace.as_deref(),
            r.agent.as_deref(),
        )
        .await
        {
            lines.push(msg);
        }
        // 同一 session ⇒ 追加同一文件；跨 session ⇒ 切到目标会话的 debug 文件。
        let switched_file = self.wiring.session_path().map(Path::to_path_buf) != path_before;
        self.rebind_debug_file(switched_file);
        RequestEffects {
            lines,
            session_event: Some(Outbound::SessionResumed {
                summary: r.summary,
                thinking_visible: r.thinking_visible,
                history: r.history,
            }),
        }
    }
}

/// 追问链：跑完首个回合后每轮问一次「要不要再来一轮」，并在这里当场取达成时的清单快照。
async fn drive_follow_ups(
    st: &mut AppState,
    outcome: TurnOutcome,
    enabled: bool,
    workspace: Option<&Path>,
    head_before: Option<String>,
    lines: &mut Vec<String>,
) -> Result<Vec<String>, AppLoopError> {
    // 目标必须本地持有：追问链里 `st.run_chain` 要 `&mut st`，收卷判据却要读它。
    let mut goal = st.goal.take();
    let result = follow_up_chain(
        st,
        &mut goal,
        outcome,
        enabled,
        workspace,
        head_before,
        lines,
    )
    .await;
    st.goal = goal;
    result
}

/// 追问循环本体（[`drive_follow_ups`] 的借用拆分）：`goal` 由调用方搬出再搬回。
async fn follow_up_chain(
    st: &mut AppState,
    goal: &mut Option<crate::goal_state::GoalState>,
    outcome: TurnOutcome,
    enabled: bool,
    workspace: Option<&Path>,
    head_before: Option<String>,
    lines: &mut Vec<String>,
) -> Result<Vec<String>, AppLoopError> {
    // 跨回合推进：跑完首个回合后每轮问一次「要不要再来一轮」（判据见 [`crate::turn_advance::advance`]）；每个追问回合**之前**重新注入清单，使追问回合的模型看得见本回合结束时的清单状态。
    let mut advance_state = crate::turn_advance::AdvanceState::new();
    let mut last_outcome = outcome;
    // 达成时留下的清单快照（R1）：必须在那里当场取（见下方 `lines.extend`）。
    let mut final_plan_lines: Vec<String> = Vec::new();
    let need_wrap_up: bool;
    loop {
        // 回合边界：追问链可能跑上百轮，排队的 `SetAgent` 在这里当场生效（否则要等整条链跑完）。
        lines.extend(st.drain_turn_edge_requests().await?);
        let head_after = crate::post_turn::git_head_async(workspace.map(Path::to_path_buf)).await;
        let step = crate::turn_advance::advance(
            &st.todo_store,
            &mut advance_state,
            &last_outcome,
            enabled,
            head_before.as_deref(),
            head_after,
            goal.as_ref(),
            st.subagent
                .as_ref()
                .is_some_and(|s| s.is_parked()),
        );
        match step {
            crate::turn_advance::Advance::Push => {}
            crate::turn_advance::Advance::Parked => break,
            crate::turn_advance::Advance::Stop(cause) => {
                // 达成时把最终清单快照留在 transcript（R1）：清单被 `apply` 清空后，用户再也看不到「完成了哪些项」。
                if cause == ys_protocol::StopCause::GoalReached {
                    final_plan_lines = final_plan_snapshot(&st.todo_store);
                }
                break;
            }
            crate::turn_advance::Advance::FinalReport => {
                need_wrap_up = true;
                // 收卷回合在**循环外**独立调用点：「不计入 200」由**结构**保证（它不经过 `consume()`）；工具表原样（D-N），收卷要能调工具讲清账。
                if let Some(g) = goal.as_ref().filter(|_| need_wrap_up) {
                    let wrap = Message {
                        role: Role::Harness,
                        content: vec![ContentBlock::Text {
                            text: g.wrap_up_text(),
                        }],
                    };
                    // 结果不参与任何判据（收卷之后不再推进）；`?` 仍守住「UI 已收摊」这一条。
                    let _settled = st.run_chain(wrap, None).await?;
                    // 这里的回合数就是**收卷之后**的计数：它若被 consume，这里会是 201。
                    lines.push(format!("目标未达成：已用 {} 回合，已请求收尾", g.turns()));
                }
                // **收卷后目标保留**：用户可能想 `/goal clear` 或接着干。清不清由用户决定。
                break;
            }
        }
        // 回合记账：只有**真正要起的回合**才计入预算（收卷回合不在循环内，故不计）。
        if let Some(g) = goal.as_mut() {
            g.consume();
        }
        // 无清单提醒（§5.2）：只在「有目标 且 清单从未写过」时取前缀 —— 它**不放行也不叫停**，只改输入文案。
        let plan_prefix = if let Some(g) = goal.as_mut() {
            if st.todo_store.snapshot().is_empty() {
                g.plan_remind()
            } else {
                None
            }
        } else {
            None
        };
        // 追问回合的占位输入，**与 `-p` / `--json` 共用同一份判据**（[`crate::todo_inject::follow_up_text`]）；不「先 append 一块、再另传一份占位输入」—— 那会让模型同时看到清单块与「git 历史变了」两句互相矛盾的话。
        // 上一回合无可见产出 ⇒ 换话术：不点名它会以为上一回合正常收场了。
        let empty_output = crate::turn_advance::was_empty(&last_outcome);
        let follow_up = Message {
            role: Role::Harness,
            content: vec![ContentBlock::Text {
                text: crate::todo_inject::follow_up_text(
                    &st.todo_store,
                    &mut st.last_injected_rev,
                    st.wiring.session_messages(),
                    plan_prefix,
                    empty_output,
                ),
            }],
        };
        // 每回合一条进展报账（D-B）：只走 transcript 的 `lines`，不直接发 `Outbound` —— 那个信道**有界**，而本处没有并发消费者。
        if let Some(g) = goal.as_ref() {
            lines.push(format!(
                "目标推进中：已用 {}/{} 回合",
                g.turns(),
                crate::goal_state::GOAL_TURN_CAP
            ));
        }
        // 占位输入没有用户原文 ⇒ 标题素材传 `None`（不能拿它当标题）。
        last_outcome = st.run_chain(follow_up, None).await?;
        advance_state.used = advance_state.used.saturating_add(1);
    }
    Ok(final_plan_lines)
}

/// 登录时从端点拉回的目录：过滤后仍为空 / 拉失败 ⇒ `None`（由调用方回落种子）。
fn login_catalog(
    config: &mut Config,
    base: &str,
    fetched: FetchModelsResult,
) -> Option<Vec<ApiModel>> {
    match fetched {
        FetchModelsResult::Success(models) if !models.is_empty() => {
            // **先过滤再选起始模型**：目录里可能有本仓用不了的模型（实测 MiMo 把语音模型排在最前，而在 chat 端点上必然 400）。
            Some(config.registry.filter_catalog(base, models))
        }
        FetchModelsResult::Success(_) => {
            crate::log_line(
                config.log_path(),
                &format!("login {base}: empty model list"),
            );
            None
        }
        FetchModelsResult::AuthError(e) => {
            crate::log_line(config.log_path(), &format!("login {base}: auth error: {e}"));
            None
        }
        FetchModelsResult::NetworkError(e) => {
            crate::log_line(
                config.log_path(),
                &format!("login {base}: network error: {e}"),
            );
            None
        }
    }
}

/// 内置种子目录（模型名的兜底来源）。
fn seed_catalog(config: &Config, provider: &str) -> Option<Vec<ApiModel>> {
    config.registry.seed_catalog(provider).map(|seed| {
        seed.iter()
            .map(|(id, window)| ApiModel {
                id: (*id).to_string(),
                owned_by: None,
                name: None,
                context_window: Some(*window),
                kind: None,
                api: None,
            })
            .collect()
    })
}

/// 把 `Esc` 的 `Boundary::Abort` 接到一条**不属于回合**的 future 上（命令不经 `BasicLoop`，没有轮边界读 `Boundary`）；`Abort` 先到 ⇒ `None` 且 **future 被 drop**（调用方必须遵守「取消不改任何状态」），`Steer` / `Deferred` 丢弃。
async fn cancel_on_abort<F: std::future::Future>(
    fut: F,
    boundary_rx: &mut mpsc::Receiver<Boundary>,
) -> Option<F::Output> {
    let mut fut = std::pin::pin!(fut);
    loop {
        tokio::select! {
            out = &mut fut => return Some(out),
            msg = boundary_rx.recv() => match msg {
                Some(Boundary::Abort) => return None,
                Some(Boundary::Deferred { .. }) => {
                    // 不该到这里（后台任务只活在回合内，本函数只在命令期间等待）—— debug 构建下直接暴露生命周期契约被破坏。
                    debug_assert!(
                        false,
                        "Deferred 在命令期间到达 = 后台任务的存活期跨过了回合边界"
                    );
                    continue;
                }
                Some(Boundary::Steer(_)) => continue,
                // 命令不是回合，没有轮边界可以消费压缩请求 ⇒ 丢弃（下一回合起点会排空残留）。
                Some(Boundary::Compact) => continue,
                None => return Some(fut.await),
            },
        }
    }
}

/// 取 `RunLimits.bash_timeout` 的**缺省兜底值**（本分支拿不到 `RunLimits`）—— 一旦给 `bash_timeout` 接上配置，本值会与模型侧**分岔**，改时两处一起改。
const RUN_SHELL_TOOL_BUDGET: Duration = Duration::from_secs(300);

/// 工具因**用户中止**收场时返回的消息（措辞由 `BashTool` 给出）。
const ABORTED_BY_USER: &str = "被用户中止";

/// `! command` 的执行器：复用装配期那份 `Exec`（每工作区只构造一次沙箱，M8）；提示已在启动期报过，这里不再重复。
fn run_shell_tool(cwd: &Path, exec: &ys_tools_basic::Exec) -> ys_tools_basic::BashTool {
    ys_tools_basic::BashTool::new(cwd.to_path_buf()).with_exec(exec.clone())
}

/// 未挂 `backgrounds` ⇒ 预算到点时工具走「杀进程组 + 报 Timeout」原路径，不会把命令转成后台。
fn run_shell_tool_context<'a>(
    local: &'a dyn ys_protocol::BoundarySource,
    cwd: &Path,
) -> ys_tool::ToolContext<'a> {
    ys_tool::ToolContext::new(Some(local), cwd.to_path_buf(), cwd.to_path_buf())
        .with_tool_budget(RUN_SHELL_TOOL_BUDGET)
}

/// 让工具自己感知中止并清理整个进程组（与 [`cancel_on_abort`] 的唯一差别：那里 drop future，只剩 `kill_on_drop`、覆盖不到孙进程）。
async fn run_shell_wait<F: std::future::Future>(
    fut: F,
    boundary_rx: &mut mpsc::Receiver<Boundary>,
    local: &QueueBoundarySource,
) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    loop {
        tokio::select! {
            out = &mut fut => return out,
            msg = boundary_rx.recv() => match msg {
                Some(Boundary::Abort) => local.push(Boundary::Abort),
                Some(Boundary::Deferred { .. }) => {
                    // 不该到这里（后台任务只活在回合内，本函数只在命令期间等待）。
                    debug_assert!(
                        false,
                        "Deferred 在命令期间到达 = 后台任务的存活期跨过了回合边界"
                    );
                }
                Some(Boundary::Steer(_)) | Some(Boundary::Compact) => {}
                None => return fut.await,
            },
        }
    }
}

/// 工具返回的错误是否就是「用户中止」——以**工具实际返回值**为准。
fn is_user_abort(e: &ys_tool::ToolError) -> bool {
    matches!(e, ys_tool::ToolError::Execution(msg) if msg == ABORTED_BY_USER)
}

/// 「被杀/超时」与「命令自己返回非零」必须不同措辞（同 `render_completion` 的规矩）：`ToolError` 的英文枚举前缀不进用户与模型可见的文案。
fn run_shell_error_text(e: &ys_tool::ToolError) -> String {
    match e {
        ys_tool::ToolError::Timeout(msg) => format!("工具超时（命令可能仍在跑）：{msg}"),
        ys_tool::ToolError::InvalidInput(msg) => format!("命令参数无效：{msg}"),
        ys_tool::ToolError::PermissionDenied(msg) => format!("权限不足：{msg}"),
        // `Execution` 覆盖「工作区不存在」「等待失败」等多种成因；`ToolError` 非穷尽。
        _ => format!("命令未能执行：{e}"),
    }
}

/// 首行命令原文、空行、输出 —— 让模型知道这段输出**为什么**在；空输出也保留空行分段。
fn shell_harness_text(command: &str, output: &str) -> String {
    format!("{command}\n\n{output}")
}

/// 达成时的清单快照：判据是**清单清空**（D-P），故模型写三行简陋清单就能宣告完成 ⇒ 把「它认为干完的是哪几件」落进 transcript；**只能在 `advance` 判定 `GoalReached` 的那一刻调用**，晚一步列表已被清空。
fn final_plan_snapshot(store: &ys_tools_todo::TodoStore) -> Vec<String> {
    let items = store.snapshot();
    if items.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!("目标达成，最终清单（共 {} 项）：", items.len())];
    for item in items {
        // 状态名用 `as_str()`（与落盘 / 渲染同源），不在本处另列一份映射。
        lines.push(format!("  - [{}] {}", item.status.as_str(), item.content));
    }
    lines
}

/// 装配期插件折表（`/resume` 与 `/agent` 切换重建 Agent 用；与启动路径同一份）。
async fn fold_plugins(
    factory: &crate::assembly::AgentFactory,
    todo: &Arc<ys_tools_todo::TodoStore>,
    memory: Option<&Arc<ys_tools_memory::MemoryStore>>,
    workspace: &Path,
) -> Result<crate::plugin_assembly::PluginTools, ys_runtime::BuildError> {
    let sandbox_config = crate::config::Config::configured_sandbox();
    let credential_paths = crate::config::Config::configured_credential_paths();
    let opts = factory.probe_opts(None, sandbox_config.as_deref(), credential_paths.as_deref());
    let probe = factory.probe_for(workspace, &opts);
    crate::plugin_assembly::fold_plugin_tools(crate::plugin_assembly::PluginInputs {
        workspace,
        probe: &probe,
        result_budget: factory.result_budget(),
        backgrounds: factory.backgrounds(),
        web: factory.web(),
        todo,
        subagent_results: &factory.subagent_results(),
        memory: memory.map(|m| (m, factory.session_slot())),
    })
    .await
}

/// 按目标工作区 + 角色整体重建 agent（`/cd`、`/resume`、技能重扫共用）：四者必须一起换，且失败在换字段之前；**不碰 cwd / meta**。
#[allow(clippy::too_many_arguments)]
async fn rebuild_agent(
    factory: &crate::assembly::AgentFactory,
    todo: &Arc<ys_tools_todo::TodoStore>,
    memory: Option<&Arc<ys_tools_memory::MemoryStore>>,
    agent: &mut Agent,
    subagent: &mut Option<crate::subagent::SubagentSetup>,
    target_path: &Path,
    role: Option<&crate::roles::RoleDef>,
    reason: &str,
) -> Result<ys_tools_basic::Exec, String> {
    let catalogue = factory.catalogue().snapshot();
    rebuild_agent_with_catalogue(
        factory,
        todo,
        memory,
        agent,
        subagent,
        target_path,
        role,
        reason,
        &catalogue,
    )
    .await
}

/// 显式目录快照版：M13 要求「先 build 成功再 swap」，故重扫把 `fresh` 传进来。
/// 返回重建出的执行器 —— 只有人敲的 `/sandbox` 换档位才采用它，其它调用方一律丢弃（写根启动期定死）。
#[allow(clippy::too_many_arguments)]
async fn rebuild_agent_with_catalogue(
    factory: &crate::assembly::AgentFactory,
    todo: &Arc<ys_tools_todo::TodoStore>,
    memory: Option<&Arc<ys_tools_memory::MemoryStore>>,
    agent: &mut Agent,
    subagent: &mut Option<crate::subagent::SubagentSetup>,
    target_path: &Path,
    role: Option<&crate::roles::RoleDef>,
    reason: &str,
    catalogue: &crate::skills::Catalogue,
) -> Result<ys_tools_basic::Exec, String> {
    let plugins = fold_plugins(factory, todo, memory, target_path)
        .await
        .map_err(|e| format!("插件折表失败（{e}）"))?;
    let built = factory
        .build_role_with_catalogue(target_path, role, Some(plugins), catalogue)
        .map_err(|e| format!("{reason}（{e}）"))?;
    *agent = built.agent;
    *subagent = Some(built.subagent);
    Ok(built.exec)
}

/// `/cd` 与 `/resume` 的薄包装：重建成功后再写 `config.cwd`。
#[allow(clippy::too_many_arguments)]
async fn install_agent(
    factory: &crate::assembly::AgentFactory,
    todo: &Arc<ys_tools_todo::TodoStore>,
    memory: Option<&Arc<ys_tools_memory::MemoryStore>>,
    agent: &mut Agent,
    config: &mut Config,
    subagent: &mut Option<crate::subagent::SubagentSetup>,
    target_path: &Path,
    role: Option<&crate::roles::RoleDef>,
) -> Result<(), String> {
    rebuild_agent(
        factory,
        todo,
        memory,
        agent,
        subagent,
        target_path,
        role,
        "无法切换到工作区",
    )
    .await?;
    config.cwd = target_path.to_path_buf();
    Ok(())
}

/// 校验 `/cd` 的目标：存在 + 是目录 + 可规范化；失败给一行文案（调用方据此**不改任何状态**）。
fn resolve_cd_target(candidate: &Path) -> Result<PathBuf, String> {
    let target = std::fs::canonicalize(candidate).map_err(|e| {
        format!(
            "无法切换到工作区：{}（{e}），保持当前工作区不变",
            candidate.display()
        )
    })?;
    if !target.is_dir() {
        return Err(format!(
            "不是目录：{}，保持当前工作区不变",
            target.display()
        ));
    }
    // Windows 的 `canonicalize` 带 `\\?\` 逐字前缀：回显与 meta 都会带上它（见 worktree.rs::strip_verbatim）。
    Ok(crate::worktree::strip_verbatim(target))
}

/// 按名字现查主角色（`None` / `general` ⇒ `None`）；已删角色 ⇒ 一行提示。
fn current_role(
    factory: &crate::assembly::AgentFactory,
    name: Option<&str>,
) -> Result<Option<crate::roles::RoleDef>, String> {
    match name.map(str::trim) {
        None | Some("") | Some("general") => Ok(None),
        Some(other) => crate::roles::find_main(&factory.roles(), other)
            .map(Some)
            .map_err(|_| format!("角色 `{other}` 已不存在")),
    }
}

/// 按目标 meta 的 `workspace` 决定是否**重建 agent** 切工作区，返回要附加到输出里的一行（`None` = 维持现状）；四情形：记录在且树在（不同才重建）/ 树已不在（告知 + 保持）/ 无记录且在工作树（切回共享）/ 无记录且已在共享（不动）—— **铁律：目标工作区只来自 meta 记录或共享工作区，绝不回退成调用方 cwd**（那会静默扩大可写根）。
#[allow(clippy::too_many_arguments)]
async fn apply_resumed_workspace(
    factory: &crate::assembly::AgentFactory,
    todo: &Arc<ys_tools_todo::TodoStore>,
    memory: Option<&Arc<ys_tools_memory::MemoryStore>>,
    agent: &mut Agent,
    config: &mut Config,
    subagent: &mut Option<crate::subagent::SubagentSetup>,
    handle: &WorktreeHandle,
    default_workspace: &Path,
    recorded: Option<&Path>,
    recorded_agent: Option<&str>,
) -> Option<String> {
    let current = handle.get();
    let current_path = current
        .as_ref()
        .map(|b| b.path.clone())
        .unwrap_or_else(|| default_workspace.to_path_buf());

    // 目标绑定：`Some` = 记录的工作树（须存在）；`None` = 共享工作区。
    let target: Option<WorktreeBinding> = match recorded {
        Some(p) if p.is_dir() => Some(WorktreeBinding::from_path(p.to_path_buf())),
        // 记录了但树已不在 ⇒ 告知并保持当前工作区，**不重建**。
        Some(p) => {
            return Some(format!(
                "记录的工作树已不存在（{}），保持当前工作区不变",
                p.display()
            ));
        }
        None => None,
    };
    let target_path = target
        .as_ref()
        .map(|b| b.path.clone())
        .unwrap_or_else(|| default_workspace.to_path_buf());

    // 判据 = 工作区变 **或** 角色变（不是单一 `same_dir` 早退；G2）。
    let same_workspace = crate::same_dir(&current_path, &target_path);
    let same_role = recorded_agent == config.current_agent.as_deref();
    if same_workspace && same_role {
        return None;
    }

    // 已删角色 ⇒ 回退 general + 提示；meta 保留原值（用户把定义放回去再 `/resume` 即恢复）。
    let mut lines: Vec<String> = Vec::new();
    let role = match recorded_agent {
        None | Some("general") => None,
        Some(name) => match crate::roles::find_main(&factory.roles(), name) {
            Ok(def) => Some(def),
            Err(_) => {
                lines.push(format!("记录的角色 `{name}` 已不存在，以 general 恢复"));
                None
            }
        },
    };

    if let Err(line) = install_agent(
        factory,
        todo,
        memory,
        agent,
        config,
        subagent,
        &target_path,
        role.as_ref(),
    )
    .await
    {
        lines.push(format!("警告：{line}，保持当前工作区不变"));
        return Some(lines.join("\n"));
    }
    lines.extend(crate::prompt::project_context_diags(&config.cwd));
    if !same_workspace {
        let message = match &target {
            Some(b) => format!("已恢复到工作树：{}（{}）", b.name, b.path.display()),
            None => format!("已切回共享工作区（{}）", default_workspace.display()),
        };
        lines.push(message);
        handle.record(target);
    }
    // 角色真值整体替换：`current_agent` 生效、`meta_agent` 是会话 meta 的应写值（已删角色保留原名，D14 不写回）。
    config.current_agent = role.as_ref().map(|def| def.name.clone());
    config.meta_agent = recorded_agent.map(str::to_string);
    config.role_model = role.as_ref().and_then(|def| def.model.clone());
    config.role_effort = role
        .as_ref()
        .and_then(|def| def.effort.as_deref())
        .and_then(|s| s.parse().ok());
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

/// 主 agent 切换（`Request::SetAgent` 臂）：`None` / `general` / 空串 ⇒ 回 `general`；未知名 ⇒ 一行提示且**状态一字不改**。
#[allow(clippy::too_many_arguments)]
/// `/plan <任务>` 的派活判据：**切换失败就不派** —— 否则任务会以 `general`（可写）跑，正好与用户敲 `/plan` 的意图相反。
fn plan_task_to_dispatch(task: Option<Message>, switched_ok: bool) -> Option<Message> {
    task.filter(|_| switched_ok)
}

/// 一次主 agent 切换的结果：`ok` = 新角色**真的生效了**（`/plan` 据此决定要不要派发任务）。
struct AgentSwitch {
    lines: Vec<String>,
    ok: bool,
}

impl AgentSwitch {
    fn failed(lines: Vec<String>) -> Self {
        Self { lines, ok: false }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_agent_switch(
    factory: &crate::assembly::AgentFactory,
    plugins: crate::plugin_assembly::PluginTools,
    agent: &mut Agent,
    config: &mut Config,
    subagent: &mut Option<crate::subagent::SubagentSetup>,
    handle: &WorktreeHandle,
    default_workspace: &Path,
    name: Option<&str>,
) -> AgentSwitch {
    // ET0 归一：`Some("general")` / `Some("")` / `None` 都是回 general（`roles::find` 对它们是 `Err`）。
    let target = match name.map(str::trim) {
        None | Some("") | Some("general") => None,
        Some(other) => match crate::roles::find_main(&factory.roles(), other) {
            Ok(def) => Some(def),
            Err(msg) => return AgentSwitch::failed(vec![msg]),
        },
    };
    if target.as_ref().map(|d| d.name.clone()) == config.current_agent {
        let shown = target
            .as_ref()
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "general".to_string());
        // 已在目标角色：对新角色而言算「已就位」 ⇒ `ok` 为真（幂等，重复 `/plan <任务>` 仍能派活）。
        return AgentSwitch {
            lines: vec![format!("agent: {shown}（未变）")],
            ok: true,
        };
    }
    let workspace = handle
        .get()
        .map(|b| b.path)
        .unwrap_or_else(|| default_workspace.to_path_buf());
    match factory.build_role_with_plugins(&workspace, target.as_ref(), Some(plugins)) {
        Ok(built) => {
            *agent = built.agent;
            *subagent = Some(built.subagent);
            // 换角色不换写根（P1）⇒ 重建出的执行器丢弃（缓存命中，本就不会重造沙箱）。
            let _ = built.exec;
            config.current_agent = target.as_ref().map(|d| d.name.clone());
            config.meta_agent = config.current_agent.clone();
            config.role_model = target.as_ref().and_then(|d| d.model.clone());
            config.role_effort = target
                .as_ref()
                .and_then(|d| d.effort.as_deref())
                .and_then(|s| s.parse().ok());
            let shown = target
                .as_ref()
                .map(|d| d.name.clone())
                .unwrap_or_else(|| "general".to_string());
            AgentSwitch {
                lines: vec![format!("agent: {shown}")],
                ok: true,
            }
        }
        Err(e) => AgentSwitch::failed(vec![format!(
            "警告：无法切换到角色（{e}），保持当前角色不变"
        )]),
    }
}

/// 跑一个回合所需的运行时句柄（一次 `Request::Prompt` 一份，跨该请求的回合链复用）；`wiring` / `turns` / `stats` 跨回合可变，其余只读。
struct TurnCtx<'a> {
    agent: &'a mut Agent,
    wiring: &'a mut Wiring,
    config: &'a Config,
    turns: &'a mut u32,
    stats: &'a mut TurnStats,
    thinking_visible: bool,
    /// 在 `Request::Prompt` 入口算**一次**，主回合与复核回合共享同一个值（`Instant` 是 `Copy`）；时长只来自 [`Config::max_turn_duration`]，**绝不写死**。
    deadline: Instant,
    /// 本请求的起始时刻（= 预算计时的原点）—— 供 §4.9 可观测行的 `elapsed` 用。
    request_started: Instant,
    /// 本请求**累计**的模型调用轮数（主回合 + 复核回合的 `RunResult.rounds` 之和）。
    cumulative_rounds: u32,
    /// 本**进程 run** 累计的模型轮数（跨请求；`run_end.rounds` 用）。
    run_rounds: &'a mut u32,
    out_tx: &'a mpsc::Sender<Outbound<CodingView>>,
    sink_rx: &'a mut mpsc::Receiver<Envelope>,
    boundary_rx: &'a mut mpsc::Receiver<Boundary>,
    /// subagent 派发能力（装配期冻结；`None` = 未启用）。
    subagent: Option<&'a crate::subagent::SubagentSetup>,
    /// 本请求累计的子 agent usage（回合末 drain 进 `RunResult.usage`）。
    subagent_totals: Arc<crate::subagent::UsageTotals>,
    /// debug sink（关闭时 `None`）：事件咽喉、回合边界与 Abort 记录共用。
    debug: Option<&'a mut DebugSink>,
    /// 当前会话 id（debug 记录的 `session_id`；`/new` / `/resume` 后由外层刷新）。
    debug_session_id: &'a str,
    /// **装配期冻结**：回合末要落两行读数，而回合的寿命可能跨越测试里别的 harness 改写日志槽的时间窗 ⇒ 路径取自 `Config` 而不是现读日志槽。
    log_path: Option<PathBuf>,
    /// 侧栏投影的输入（todo store 活在 `run()` 里，按引用传下来）。
    todo: &'a ys_tools_todo::TodoStore,
    /// **每次整份 `View` 发出后都要同步更新**；以 `Some(view0)` 起步 ⇒ 首个回合内即可推送，`None` 是「基线不可用」的防御表达。
    last_view: &'a mut Option<CodingView>,
    /// 上次推给 UI 的侧栏投影（`None` = 还没推过）。
    last_panel: &'a mut Option<PanelView>,
    /// 上次推送的时刻（节流判据）。
    last_push: &'a mut Instant,
    /// 后台命令上下文（`None` = 无后台能力）。
    backgrounds: Option<&'a crate::backgrounds::BackgroundContext>,
}

/// `Err` 是模型 / 工具失败（`BasicLoop` 已在返回前发 `RunFailed`），不是 [`AppLoopError`]（「UI 侧已收摊」才终止整个 app 循环）。
type TurnOutcome = Result<RunResult, LoopError>;

/// **只能取事件流**：`RunResult` 只在成功路径上被构造，失败回合会一律记成 0 轮（`RunFailed` 不带 rounds，`RunFinished` 只在成功时出现）。
fn count_round(env: &Envelope, observed: &mut u32) {
    if matches!(env.event, AgentEvent::RoundStarted { .. }) {
        *observed += 1;
    }
}

/// 承重的是「**前后两个快照都记**」—— 只记新的那份，就看不出「换过」。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelSnapshot {
    provider: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

/// 取 [`Config::effective_reasoning_effort`]（会话覆盖优先）而不是配置默认值，否则 `/effort` 改了档位看不出来；存**原始档位**而非 wire 值。
fn model_snapshot(config: &Config) -> ModelSnapshot {
    ModelSnapshot {
        provider: config.provider.clone(),
        model: Some(config.effective_model()),
        effort: config.effective_reasoning_effort(),
    }
}

/// 光看 `run_start`（启动快照）会误以为整个会话都跑在启动时那个 provider 上；**不重发 `run_start`**（那是 run 级事件，重发会破坏 run 划分与 `run_end` 配对）。
fn record_model_change(
    debug: &mut Option<DebugSink>,
    session_id: &str,
    before: &ModelSnapshot,
    config: &Config,
    cause: &str,
) {
    let Some(sink) = debug.as_mut() else {
        return;
    };
    let after = model_snapshot(config);
    // 没变就不记（避免 `/effort` 设成同值也刷一条）。
    if before == &after {
        return;
    }
    let mut fields = serde_json::Map::new();
    fields.insert("cause".into(), serde_json::json!(cause));
    fields.insert("from_provider".into(), serde_json::json!(before.provider));
    fields.insert("from_model".into(), serde_json::json!(before.model));
    fields.insert("to_provider".into(), serde_json::json!(after.provider));
    fields.insert("to_model".into(), serde_json::json!(after.model));
    // 记 **wire 值**而不是原始配置值：GLM 的 `xhigh` 实际发 `max`，id 解析不出代际的模型则完全不发 —— 原始值会让排障得出与真实请求相反的结论。
    fields.insert(
        "reasoning_effort".into(),
        serde_json::json!(config.current_compat().effort_for(
            &config.effective_model(),
            config.effective_reasoning_effort().as_deref()
        )),
    );
    crate::debug_record(sink, session_id, "model_changed", None, None, fields);
}

/// **成功取 `RunResult`，失败取事件流累计**；抽成纯函数只为可测（内联在 `run_turn_once` 里时那一步没有用例够得着）。
fn turn_rounds(outcome: &TurnOutcome, observed: u32) -> u32 {
    match outcome {
        Ok(result) => result.rounds,
        Err(_) => observed,
    }
}

/// 排空队列并写 `run_end`（best-effort，最多 2 s）；两者的事件名都可能是 `RunFinished`（TUI 没有 `RunFailed` 终局事件）。
fn flush_debug(debug: &mut Option<DebugSink>, stats: &TurnStats, rounds: u32, exit_code: i32) {
    if let Some(sink) = debug.as_mut() {
        let usage = stats.cumulative_usage();
        sink.flush_run(crate::debug_log::RunEndMeta {
            stop_reason: if exit_code == 0 {
                "RunFinished"
            } else {
                "RunFailed"
            },
            rounds,
            exit_code,
            usage: Some(&usage),
        });
    }
}

/// 出站失败（UI 已收摊）时先收尾 debug，再向上传播 —— 与 [`flush_debug`] 同一出口。
async fn send_or_flush(
    tx: &mpsc::Sender<Outbound<CodingView>>,
    out: Outbound<CodingView>,
    debug: &mut Option<DebugSink>,
    stats: &TurnStats,
    rounds: u32,
) -> Result<(), AppLoopError> {
    match send(tx, out).await {
        Ok(()) => Ok(()),
        Err(e) => {
            flush_debug(debug, stats, rounds, 1);
            Err(e)
        }
    }
}

/// 两个调用点共用它（用户发言 / 后台结果自动起回合），回合本身的推进 / 记账 / 写穿 meta 只有一份实现，否则两处必然漂移；**`raw_user_text` 由调用方传入**（标题素材必须取展开前的原文，harness 占位消息传 `None`）。
#[allow(clippy::too_many_arguments)]
async fn run_turn_chain(
    agent: &mut Agent,
    wiring: &mut Wiring,
    config: &Config,
    turns: &mut u32,
    stats: &mut TurnStats,
    thinking_visible: bool,
    run_rounds: &mut u32,
    out_tx: &mpsc::Sender<Outbound<CodingView>>,
    sink_rx: &mut mpsc::Receiver<Envelope>,
    boundary_rx: &mut mpsc::Receiver<Boundary>,
    subagent: Option<&crate::subagent::SubagentSetup>,
    debug: Option<&mut DebugSink>,
    debug_session_id: &str,
    worktree: &WorktreeHandle,
    message: Message,
    raw_user_text: Option<String>,
    todo: &ys_tools_todo::TodoStore,
    last_view: &mut Option<CodingView>,
    last_panel: &mut Option<PanelView>,
    last_push: &mut Instant,
    backgrounds: Option<&crate::backgrounds::BackgroundContext>,
) -> Result<TurnOutcome, AppLoopError> {
    let request_started = Instant::now();
    let deadline = request_started + config.max_turn_duration();
    let subagent_totals = Arc::new(crate::subagent::UsageTotals::default());
    let mut ctx = TurnCtx {
        agent,
        wiring,
        config,
        turns,
        stats,
        thinking_visible,
        deadline,
        request_started,
        cumulative_rounds: 0,
        run_rounds,
        out_tx,
        sink_rx,
        boundary_rx,
        subagent,
        subagent_totals,
        debug,
        debug_session_id,
        log_path: config.log_path().map(Path::to_path_buf),
        todo,
        last_view,
        last_panel,
        last_push,
        backgrounds,
    };
    // 外层 `Err` = UI 已收摊（出站失败）⇒ 退出；内层 `TurnOutcome` 的 `Err` 只是本回合模型/工具失败，app 继续；返回值交给调用方（追问判据需要 `StopReason`）。
    match run_turn_once(&mut ctx, AgentInput::new(message)).await {
        Ok(outcome) => {
            settle_turn_chain(&mut ctx, &outcome, raw_user_text.as_deref(), worktree).await;
            Ok(outcome)
        }
        Err(e) => {
            flush_turn_chain_failure(&mut ctx);
            Err(e)
        }
    }
}

/// 成功拿到 [`TurnOutcome`] 后的记账与写穿 meta；失败回合只落日志（UI 已看到 Error 行）。
async fn settle_turn_chain(
    ctx: &mut TurnCtx<'_>,
    outcome: &TurnOutcome,
    raw_user_text: Option<&str>,
    worktree: &WorktreeHandle,
) {
    // 用**引用**匹配：`outcome` 整个要交出去，不能在这里被消费。
    match outcome {
        Ok(result) => {
            ctx.stats.record_result(result);
            // 与上面的 usage 同一位置 ⇒ 两个统计覆盖同一批回合；**失败回合也计入**（模型跑过了就是占用了墙钟）。
            ctx.stats.record_elapsed(ctx.request_started.elapsed());
            // 回合末写穿 meta（title/model/tokens/thinking，三模式共用）。
            let model = ctx.wiring.model_id().map(str::to_string);
            // 工作区从**跨生命周期句柄**读（`/resume` 可改），不取启动期局部量。
            let ws = worktree.get();
            if let Err(e) = crate::finalize_turn_meta(
                ctx.wiring,
                raw_user_text,
                ctx.config.provider.as_deref(),
                model.as_deref(),
                Some(ctx.thinking_visible),
                // TUI 模式：档位随回合末写穿会话 meta。
                Some(ctx.config.effort),
                // 角色三态：写的是 `meta_agent`（`--agent` 只改 `current_agent` ⇒ 不写回 meta，D14）。
                Some(ctx.config.meta_agent.as_deref()),
                ws.as_ref().map(|b| b.path.as_path()),
                // 启动 cwd 三模式都写（与工作区绑定无关，仅供外部工具筛选会话）。
                Some(ctx.config.cwd.as_path()),
                ctx.stats,
            )
            .await
            {
                crate::log_line(
                    ctx.config.log_path(),
                    &format!("failed to persist session meta: {e}"),
                );
            }
        }
        // UI 已经看到 Error 行 ⇒ 这里不再往 transcript 重复刷一条，只落日志；回合失败**不向上传播**，但**时长要计入**。
        Err(e) => {
            ctx.stats.record_elapsed(ctx.request_started.elapsed());
            crate::log_line(
                ctx.config.log_path(),
                &format!("turn {} failed: {e}", ctx.turns),
            );
        }
    }
}

/// UI 已收摊（出站失败）时的 debug 收尾：与 [`flush_debug`] 同一组字段。
fn flush_turn_chain_failure(ctx: &mut TurnCtx<'_>) {
    let rounds = *ctx.run_rounds;
    let usage = ctx.stats.cumulative_usage();
    if let Some(sink) = ctx.debug.as_deref_mut() {
        sink.flush_run(crate::debug_log::RunEndMeta {
            stop_reason: "RunFailed",
            rounds,
            exit_code: 1,
            usage: Some(&usage),
        });
    }
}

/// 唤醒只说「**可能**有了」（清扫是进程级的，`notify` 不带会话信息）⇒ 起回合前必须复核：空则不起回合、不发文案。
fn should_start_background_turn(tasks: &BackgroundTasks, session: &str) -> bool {
    tasks.has_pending(session)
}

/// 它**不是用户说的话** ⇒ `Role::Harness`（同 [`background_placeholder`]）；正文用 `/loop` 给的提示词，但**前缀标出来源**，否则历史里看不出这轮是被定时器叫醒的。
fn loop_placeholder(prompt: &str) -> Message {
    Message {
        role: Role::Harness,
        content: vec![ContentBlock::Text {
            text: format!("[harness] 定时检查：{prompt}"),
        }],
    }
}

/// **给的是相对时长，不是钟点**：`Instant` 与系统钟点不可互推，本 crate 拿不到本地时区偏移 —— 冒充 UTC 钟点会让用户按错的时间预期下一轮。
fn relative_label(d: std::time::Duration) -> String {
    // **向上取整**：截断会把「还有 0.9 秒」显示成「0 秒后」，一个不存在的时刻。
    let secs = d.as_secs().saturating_add(u64::from(d.subsec_millis() > 0));
    if secs < 60 {
        format!("{secs} 秒后")
    } else if secs < 3600 {
        format!("{} 分后", secs / 60)
    } else {
        format!("{} 时 {} 分后", secs / 3600, (secs % 3600) / 60)
    }
}

/// 它**不是用户说的话** ⇒ `Role::Harness`；正文说清「这只是占位」，真正的内容是随后经 `Boundary::Deferred` 注入的那些结果。
fn background_placeholder() -> Message {
    Message {
        role: Role::Harness,
        content: vec![ContentBlock::Text {
            text: "[harness] 后台命令结果已送入上下文，请据此继续。".to_string(),
        }],
    }
}

/// 同 [`background_placeholder`]：**不是用户说的话** ⇒ `Role::Harness`；真正的内容是随后经 `Boundary::Deferred` 注入的那几条派发结果。
fn subagent_placeholder() -> Message {
    Message {
        role: Role::Harness,
        content: vec![ContentBlock::Text {
            text: "[harness] 子 agent 结果已送入上下文，请据此继续。".to_string(),
        }],
    }
}

/// 逐轮计时状态机 —— 定义在 [`crate::round_clock`]（两条入口共用同一套口径）。
use crate::round_clock::{RoundClock, turn_cache, turn_line};

/// 只在内容变了且过了节流窗口时发：**不调 `build_view_with_loop`**（它要 `&Agent`，此刻已被 `&mut` 借走）而只替换上次视图的 `panel` 一个字段，故**逐字段传入而不收 `&mut TurnCtx`**。
async fn push_panel_if_changed(
    todo: &ys_tools_todo::TodoStore,
    subagent: Option<&crate::subagent::SubagentSetup>,
    last_view: &mut Option<CodingView>,
    last_panel: &mut Option<PanelView>,
    last_push: &mut Instant,
    out_tx: &mpsc::Sender<Outbound<CodingView>>,
) -> Result<(), AppLoopError> {
    // 基线不可用 ⇒ 无从「只替换 `panel` 一个字段」。**防御性分支**：调用方以 `Some(view0)` 起步、此后只写回 `Some`，正常路径不会命中。
    let Some(base) = last_view.as_mut() else {
        return Ok(());
    };
    let next = panel_view(todo, subagent);
    if last_panel.as_ref() == Some(&next) || last_push.elapsed() < PANEL_THROTTLE {
        return Ok(());
    }
    base.panel = next.clone();
    *last_panel = Some(next);
    *last_push = Instant::now();
    let view = base.clone();
    send(out_tx, Outbound::View(view)).await
}

/// 跑**一个回合**（`begin_turn` → 新建边界源 → `run_turn` 与事件转发交错 → 排空事件信道）；记账 / 写穿 meta 由调用方拿到 [`TurnOutcome`] 后完成。
async fn run_turn_once(
    ctx: &mut TurnCtx<'_>,
    input: AgentInput,
) -> Result<TurnOutcome, AppLoopError> {
    // 排空上一回合残留的边界消息：**只丢 `Abort`，保留 `Steer` / `Deferred` / `Compact`** —— 前者永久置位，后三者是用户输入正文 / 已烧掉一次派发的内容 / 用户敲的压缩请求，丢了就是静默吃掉；保留的会被泵进本回合边界源。
    let mut carry_over: Vec<Boundary> = Vec::new();
    while let Ok(b) = ctx.boundary_rx.try_recv() {
        if !matches!(b, Boundary::Abort) {
            carry_over.push(b);
        }
    }

    // 回合号从 1 起（`begin_turn` 把它带进 `Envelope.turn`）。
    *ctx.turns += 1;
    // 同一编号写进子 agent 的共享回合号：句柄 `sa{turn}.{n}` 的回合段取自它，跨回合不重复 ⇒ `subagent_send` 不会寻到上一回合的同序号任务。
    if let Some(s) = ctx.subagent {
        s.set_turn(*ctx.turns);
    }
    // `turn_start` 必须在回合开跑前取输入规模（`input` 随后被移动进 `run_turn`）。
    if let Some(sink) = ctx.debug.as_deref_mut() {
        crate::record_turn_start(
            sink,
            ctx.debug_session_id,
            *ctx.turns,
            crate::message_bytes(&input.message),
            ctx.config.max_turn_duration(),
        );
    }
    // **每回合刷新 context window**（唯一调用点，结构上不可能漏）：`/login`、`/model` 运行中换模型时窗口差可达 16 倍（128k ↔ 1M），只在 `build_agent` 解析会让 1M 模型仍按旧窗口压缩。
    ctx.agent
        .set_context_window(ctx.config.effective_context_window());
    // 本回合**实际跑过的轮数**，从事件流累计（见 [`count_round`]）—— 成功与失败两条路径都从这里取。
    let mut observed_rounds: u32 = 0;
    // 逐轮读数（见 [`RoundClock`]），与轮数累计共用同一个事件咽喉。
    let args_mode = ctx
        .debug
        .as_ref()
        .map(|sink| sink.args_mode())
        .unwrap_or(ArgsMode::Head);
    let mut clock = RoundClock::new(args_mode);
    // 后台清理句柄**必须在借用 `wiring` 之前取出**：回合内 `ctx.wiring.ports()` 是可变借用，持有期间碰不到 `ctx.wiring`。
    let background = ctx
        .backgrounds
        .map(|context| (context.tasks().clone(), context.session_id()));
    let outcome = drive_turn(
        ctx,
        input,
        carry_over,
        &mut clock,
        &mut observed_rounds,
        background.as_ref(),
    )
    .await?;
    // 子 agent 的 usage **上卷**（预算独立、记账上卷）：追加进 `RunResult.usage` ⇒ 下游看到真实总消耗。
    let outcome = roll_up_subagent_usage(ctx, outcome);
    // **回合结束后必须排空事件信道**：`select!` 的分支选择是随机的，可能先选中 `turn` 分支而把 `RunFinished` 留在信道里（UI 的 `is_turning` 不复位、摘要不显示）；生产者已停，`try_recv` 排到 `Empty` 即止。
    drain_turn_events(ctx, &mut clock, &mut observed_rounds).await?;
    // 兜底：`RoundStarted` 已开轮、终局事件却没跟到时仍落一行 —— 排障时「跑了但没读数」比「读数为 0」更难查；落点取**装配期冻结**的路径（此时进程环境可能已被改写）。
    if let Some(path) = ctx.log_path.as_deref() {
        for line in clock.take_lines() {
            logging::log_to(path, &line);
        }
    }
    // 回合级读数**只进 debug / 日志**（供 bench 与事后分析），不占 transcript —— TUI 用户要的是对话。
    let reading = clock.summary_line(*ctx.turns);

    // §4.9 可观测性：每回合边界经日志落一行（对 TUI 不可见）；`elapsed` / `budget_remaining` 取**整数秒**便于 grep，后者走 `saturating_duration_since` ⇒ 到点后为 0、绝不为负。
    let rounds = turn_rounds(&outcome, observed_rounds);
    *ctx.run_rounds = ctx.run_rounds.saturating_add(rounds);
    ctx.cumulative_rounds = ctx.cumulative_rounds.saturating_add(rounds);
    let remaining = ctx.deadline.saturating_duration_since(Instant::now());
    let line = turn_line(
        *ctx.turns,
        rounds,
        ctx.request_started.elapsed(),
        ctx.cumulative_rounds,
        remaining,
        turn_cache(&outcome),
    );
    if let Some(path) = ctx.log_path.as_deref() {
        logging::log_to(path, &line);
    }
    // 回合末读数行**不经 `Outbound::Output`**：transcript 只装对话与命令输出。

    // debug 侧的回合收尾（只进文件）：以 `Cancelled` 收场 ⇒ 补一条 `observed` —— 与 `enqueued` 一起才能区分「Abort 已投递」与「回合真看到了」。
    record_turn_end_debug(
        ctx,
        &outcome,
        rounds,
        remaining,
        &reading,
        background.as_ref(),
    );

    Ok(outcome)
}

/// 起一个回合的 `run_turn` 并把事件流 / 边界消息 / 预算计时器交错泵完，返回该回合的原始结果。
async fn drive_turn(
    ctx: &mut TurnCtx<'_>,
    input: AgentInput,
    carry_over: Vec<Boundary>,
    clock: &mut RoundClock,
    observed_rounds: &mut u32,
    background: Option<&(Arc<BackgroundTasks>, String)>,
) -> Result<TurnOutcome, AppLoopError> {
    // 模型取**共享所有权**副本（异步派发的后台任务要 `'static`），且在 `ports()` 的可变借用之前取。
    let model_arc = ctx.wiring.model_arc();
    let ports = ctx.wiring.ports();
    ports.events.begin_turn(*ctx.turns);
    // 本回合专属的边界源：`Abort` 的标志位随回合作废。
    let boundary = Arc::new(QueueBoundarySource::new());
    // 把上回合末尾没取走的 `Steer` 交给本回合（用户输入不能丢 —— 见函数头的排空契约）。
    for b in carry_over {
        boundary.push(b);
    }
    // 绑定本回合的**后台结果投递落点**（RAII：函数体内多处 `?` 提前返回，手动解绑必漏）；守卫在本块末尾 drop，早于回合末事件排空 ⇒ 排空期间不再有新投递。
    let _bg_binding = background.map(|(tasks, _)| tasks.bind_deferred(boundary.clone()));
    // 上一回合（或落点未绑的那一瞬）落下的完成项**一次取完**：欠下的结果一次带完比再起几轮便宜，且限流会让「唤醒只在新终态时发」变成死角；取出的条目已被认领（`InFlight`）⇒ 每条都必须落状态。
    seed_pending_deliveries(&boundary, background, ctx.subagent);
    // subagent：每回合造一份 runner（派发计数器天然 per-turn）；父边界源与 `AgentPorts` 共用同一份 `Arc` ⇒ 子 agent 的中止状态透传；**守卫必须绑在具名变量上活到块末**，写 `_` 会立即 drop ⇒ 后半程的完成项只能白等一个回合。
    let _subagent_binding = ctx.subagent.map(|s| s.bind_results(boundary.clone()));
    let runner = ctx.subagent.map(|s| {
        s.make_runner(
            Some(ctx.config),
            model_arc.clone(),
            ctx.subagent_totals.clone(),
            Some(boundary.clone()),
        )
    });
    let mut agent_ports = AgentPorts::new(
        ports.model,
        ports.session,
        ports.events,
        Some(boundary.clone()),
    );
    if let Some(r) = &runner {
        agent_ports = agent_ports.with_subagent(r);
    }
    let turn = ctx.agent.run_turn(input, agent_ports);
    tokio::pin!(turn);
    // 预算计时器**只允许触发一次**：到点后置位，`select!` 的 `if` 前置条件随即禁用该分支（否则 `sleep_until` 持续 Ready ⇒ 忙等 + 重复发说明行）。
    let mut budget_exhausted = false;
    loop {
        tokio::select! {
            result = &mut turn => break Ok(result),
            // **必须用 `Some(..) = …` 模式形式**：信道关闭后 `recv()` 立即返回 `None`，裸分支会让 select 每次都立刻选中它 → 忙等；模式不匹配时 tokio **禁用**该分支。
            Some(env) = ctx.sink_rx.recv() => {
                count_round(&env, observed_rounds);
                crate::observe_event(
                    ctx.debug.as_deref_mut(),
                    clock,
                    &env,
                    ctx.debug_session_id,
                    ctx.log_path.as_deref(),
                );
                send(ctx.out_tx, Outbound::Event(env)).await?;
                push_panel_if_changed(
                    ctx.todo,
                    ctx.subagent,
                    &mut *ctx.last_view,
                    &mut *ctx.last_panel,
                    &mut *ctx.last_push,
                    ctx.out_tx,
                )
                .await?;
            }
            // 轮边界中途插话 / 中止：UI 写信道 ②，这里泵进 `BoundarySource`，由 `BasicLoop` 在轮边界拉取。
            Some(b) = ctx.boundary_rx.recv() => {
                pump_boundary(
                    background,
                    boundary.as_ref(),
                    ctx.debug.as_deref_mut(),
                    ctx.debug_session_id,
                    *ctx.turns,
                    b,
                );
            }
            // wall-clock 预算到点：**先**发说明行，**再**向本回合的边界源 push `Abort`；该回合以 `Cancelled` 收场。
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(ctx.deadline)),
                if !budget_exhausted => {
                budget_exhausted = true;
                exhaust_turn_budget(
                    ctx.out_tx,
                    ctx.config.max_turn_duration().as_secs(),
                    boundary.as_ref(),
                    background,
                    ctx.debug.as_deref_mut(),
                    ctx.debug_session_id,
                    *ctx.turns,
                )
                .await?;
            }
        }
    }
}

/// 把上一回合遗留的完成项一次性补投进本回合边界源（先后台命令、再子 agent，顺序即事件顺序）。
fn seed_pending_deliveries(
    boundary: &QueueBoundarySource,
    background: Option<&(Arc<BackgroundTasks>, String)>,
    subagent: Option<&crate::subagent::SubagentSetup>,
) {
    if let Some((tasks, session)) = background {
        for candidate in tasks.take_completions(session) {
            boundary.push(Boundary::Deferred {
                handle: candidate.handle.label(),
                message: render_completion(&candidate),
            });
            tasks.finish_delivery(candidate.handle, true);
        }
    }
    // **上一回合遗留的子 agent 结果一次性补投**：子 agent 是分离任务，回合结束后仍会继续跑（实测 2~6 分钟才落盘）⇒ 不补投那结果就永远沉底；与后台命令补投同形但**不限流**（数量由 `DEFAULT_MAX_DISPATCHES_PER_TURN` 封顶）。
    if let Some(s) = subagent {
        for (handle, message) in s.take_pending_results() {
            boundary.push(Boundary::Deferred { handle, message });
        }
    }
}

/// 预算到点：发说明行、向本回合边界源 push `Abort`、杀本会话后台进程组、记一条 debug。
async fn exhaust_turn_budget(
    out_tx: &mpsc::Sender<Outbound<CodingView>>,
    secs: u64,
    boundary: &QueueBoundarySource,
    background: Option<&(Arc<BackgroundTasks>, String)>,
    debug: Option<&mut DebugSink>,
    session_id: &str,
    turn: u32,
) -> Result<(), AppLoopError> {
    send(
        out_tx,
        Outbound::Output(format!(
            "budget exhausted: wall-clock budget of {secs}s elapsed — aborting this turn"
        )),
    )
    .await?;
    boundary.push(Boundary::Abort);
    // **清理点（回合预算到点）**：语义与 abort 一致 —— 本会话的后台命令进程组一律杀掉。
    if let Some((tasks, session)) = background {
        tasks.kill_all(session);
    }
    if let Some(sink) = debug {
        crate::record_boundary(
            sink,
            session_id,
            Some(turn),
            "enqueued",
            "abort",
            Some("budget"),
        );
    }
    Ok(())
}

/// 把子 agent 累计的 usage 与缓存读数上卷进 [`RunResult`]。
fn roll_up_subagent_usage(ctx: &mut TurnCtx<'_>, outcome: TurnOutcome) -> TurnOutcome {
    match outcome {
        Ok(mut r) => {
            let (subagent, subagent_cache) = ctx.subagent_totals.drain();
            // 缓存读数也要上卷：`subagent_cache` 是**逐次**累加出来的 `(hit, miss)`，不能从聚合 `Usage` 派生（那里的 `input` 对没上报的子调用也累加过，减法会把它们算成未命中）。
            if let Some((hit, miss)) = subagent_cache {
                r.cache_reading = Some(match r.cache_reading {
                    Some((h, m)) => (h.saturating_add(hit), m.saturating_add(miss)),
                    None => (hit, miss),
                });
            }
            r.usage = r.usage + subagent;
            Ok(r)
        }
        Err(e) => Err(e),
    }
}

/// 生产者已停：`try_recv` 排到 `Empty` 即止（`select!` 可能先选中 `turn` 分支，把终局事件留在信道里）。
async fn drain_turn_events(
    ctx: &mut TurnCtx<'_>,
    clock: &mut RoundClock,
    observed_rounds: &mut u32,
) -> Result<(), AppLoopError> {
    while let Ok(env) = ctx.sink_rx.try_recv() {
        count_round(&env, observed_rounds);
        crate::observe_event(
            ctx.debug.as_deref_mut(),
            clock,
            &env,
            ctx.debug_session_id,
            ctx.log_path.as_deref(),
        );
        send(ctx.out_tx, Outbound::Event(env)).await?;
        push_panel_if_changed(
            ctx.todo,
            ctx.subagent,
            &mut *ctx.last_view,
            &mut *ctx.last_panel,
            &mut *ctx.last_push,
            ctx.out_tx,
        )
        .await?;
    }
    Ok(())
}

/// 把 UI 侧的边界消息泵进本回合边界源；`Abort` 额外杀本会话后台进程组并记一条 debug。
fn pump_boundary(
    background: Option<&(Arc<BackgroundTasks>, String)>,
    boundary: &QueueBoundarySource,
    debug: Option<&mut DebugSink>,
    session_id: &str,
    turn: u32,
    b: Boundary,
) {
    if matches!(&b, Boundary::Abort) {
        // **清理点（abort）**：本会话的后台命令进程组一律杀掉（按会话过滤 ⇒ 别的会话不受影响）。
        if let Some((tasks, session)) = background {
            tasks.kill_all(session);
        }
        if let Some(sink) = debug {
            crate::record_boundary(
                sink,
                session_id,
                Some(turn),
                "enqueued",
                "abort",
                Some("ui"),
            );
        }
    }
    boundary.push(b);
}

/// 回合末 debug 落盘（只进文件，不进 transcript）。
fn record_turn_end_debug(
    ctx: &mut TurnCtx<'_>,
    outcome: &TurnOutcome,
    rounds: u32,
    remaining: Duration,
    reading: &str,
    background: Option<&(Arc<BackgroundTasks>, String)>,
) {
    if let Some(sink) = ctx.debug.as_deref_mut() {
        if matches!(outcome, Ok(r) if r.stop_reason == StopReason::Cancelled) {
            crate::record_boundary(
                sink,
                ctx.debug_session_id,
                Some(*ctx.turns),
                "observed",
                "abort",
                None,
            );
        }
        crate::record_turn_end(
            sink,
            ctx.debug_session_id,
            *ctx.turns,
            rounds,
            ctx.request_started.elapsed(),
            remaining,
            turn_cache(outcome),
        );
        // 空产出单独记一条：`turn_end` 里只有轮数，分不清是模型只想不说还是端点退化。
        if matches!(outcome, Ok(r) if r.stop_reason == StopReason::NoOutput) {
            crate::record_empty_output(sink, ctx.debug_session_id, *ctx.turns, rounds);
        }
        // 回合级读数行只落 debug（不进 transcript / stderr）。
        crate::record_run_reading(sink, ctx.debug_session_id, *ctx.turns, reading);
        // 回合末的后台命令计数**只进 debug 日志**：不进模型上下文、不进 transcript。
        let running = background
            .map(|(tasks, session)| tasks.running_handles(session).len())
            .unwrap_or(0);
        let mut bg_fields = serde_json::Map::new();
        bg_fields.insert("running".into(), serde_json::json!(running));
        crate::debug_record(
            sink,
            ctx.debug_session_id,
            "background_tasks",
            Some(*ctx.turns),
            None,
            bg_fields,
        );
    }
}

/// 命中已知 skill 时把消息**重写**为 `<skill name="…" location="…">正文</skill>` 信封，否则原样返回；**只替换首个 `Text` 块**（其余块原位保留 —— 重建消息会静默丢图），首块非 `Text` / 未知命令 / 正文读不出 ⇒ 整条不展开；**不缓存**正文（skill 目录可写，缓存会给出陈旧指令）。
fn expand_skill_invocation(
    message: Message,
    skills: &[crate::skills::SkillEntry],
    log_path: Option<&Path>,
) -> Message {
    // skill 调用是**用户输入**的概念：只有 `Role::User` 才展开 —— harness 注入的输入与用户原文可以长得一样，但它不是用户在敲命令。
    if message.role != Role::User {
        return message;
    }
    let Some(text) = first_text(&message) else {
        return message;
    };
    match crate::skills::expand_invocation(&text, skills) {
        Some(expanded) => {
            crate::log_line(
                log_path,
                &format!(
                    "skill invocation expanded ({} bytes) for this turn",
                    expanded.len()
                ),
            );
            let mut message = message;
            // 首个 `Text` 块换成展开结果，其余块**保持原位**；写成循环而非 `message.content[0] = …` 是为了不把「首块即 Text」变成隐式下标依赖。
            for block in &mut message.content {
                if let ContentBlock::Text { text } = block {
                    *text = expanded;
                    break;
                }
            }
            message
        }
        None => message,
    }
}

/// 首块是 `Text` 则取其文本（owned，避免与「移动 `message`」冲突）。
fn first_text(message: &Message) -> Option<String> {
    match message.content.first() {
        Some(ContentBlock::Text { text }) => Some(text.clone()),
        _ => None,
    }
}

/// 发送一条出站消息；UI 侧已收摊（信道关闭）时返回 `Err` 让循环退出。
async fn send(
    tx: &mpsc::Sender<Outbound<CodingView>>,
    out: Outbound<CodingView>,
) -> Result<(), AppLoopError> {
    tx.send(out)
        .await
        .map_err(|_| AppLoopError::from("outbound channel closed (UI exited)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use ys_core::{ContentBlock, Message, Role, StopReason, ToolCallId, Usage};
    use ys_event::AgentEvent;
    use ys_model::{
        FinishReason, MockModel, Model, ModelError, ModelEvent, ModelEventSink, ModelRequest,
        ModelResponse,
    };

    use ys_tools_web::{FetchedDir, WebConfig};
    use ys_wiring::ChannelSink;

    /// 所有跨任务 `await` 都套这个超时：死锁回归必须表现为**失败**，而不是把测试挂住；取 15s 是为了避免并行测试负载下的误报。
    const TIMEOUT: Duration = Duration::from_secs(15);

    /// 等「第 1 次 model 调用开始」的上限，**只影响失败有多快，不影响正确性**：超时后照样放行门控。
    const ENTRY_WAIT: Duration = Duration::from_millis(500);

    // ------------------------------------------------------------------ 测试台

    /// 临时目录（`Drop` 清理）；名字含**进程内原子序号 + `process::id()`**（并行安全）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "yushan_app_loop_{tag}_{}_{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 故意**不实现 `Drop`**：测试 7 要把各字段移出去（`drop(request_tx)` 模拟 UI 收摊），有 `Drop` 的类型不允许字段被部分移出。
    struct Harness {
        requests: mpsc::Sender<Request>,
        boundaries: mpsc::Sender<Boundary>,
        /// 后台模型目录信道（`main` 的角色）：投一条缓存 = 模拟拉取完成。
        models: mpsc::Sender<crate::provider::ModelCache>,
        outbound: mpsc::Receiver<Outbound<CodingView>>,
        handle: tokio::task::JoinHandle<Result<(), AppLoopError>>,
        /// 与 app 循环共享的会话路径快照（退出提示行的取数口）。
        session_path: SessionPathHandle,
        /// 与 app 循环共享的工作区绑定快照（退出行的取数口）。
        worktree: WorktreeHandle,
        tmp: TempDir,
        /// 后台命令上下文（`None` = 本轮没挂后台能力）；会话槽与接线器**共享同一份** ⇒ 清理点与工具看到的会话 id 必然一致。
        backgrounds: Option<(
            Arc<BackgroundTasks>,
            ys_tools_basic::SessionSlot,
            crate::backgrounds::BackgroundContext,
        )>,
        /// 与 app 循环**同一个 `Arc`** 的清单真值：用例可在回合进行中直接 `apply`，验证「回合中的侧栏推送真能到 UI」。
        todo: Arc<ys_tools_todo::TodoStore>,
    }

    impl Harness {
        fn temp_path(&self, name: &str) -> PathBuf {
            self.tmp.join(name)
        }
    }

    /// `persistent` = 会话落盘到临时 `sessions/`；`prefilled` = 在**循环开跑之前**就躺进边界信道的消息（复现「上一回合残留」）；绝不碰真实的 `~/.yushan`。
    async fn spawn_app_loop(
        model: Box<dyn Model>,
        persistent: bool,
        prefilled: Vec<Boundary>,
    ) -> Harness {
        spawn_app_loop_with(model, persistent, prefilled, |_, _| {}).await
    }

    /// 带角色定义的 harness（`SetAgent` / 角色投影用例用）。
    async fn spawn_app_loop_with_roles(
        model: Box<dyn Model>,
        roles: Vec<crate::roles::RoleDef>,
    ) -> Harness {
        spawn_app_loop_full(
            model,
            false,
            Vec::new(),
            |_, _| {},
            |b| b,
            |_| None,
            None,
            false,
            false,
            false,
            None,
            roles,
        )
        .await
    }

    /// 允许起循环前改写 `Config`（第二个参数是临时目录，可往里写 `config.toml`）—— 供「窗口每回合刷新」用。
    async fn spawn_app_loop_with(
        model: Box<dyn Model>,
        persistent: bool,
        prefilled: Vec<Boundary>,
        tweak: impl FnOnce(&mut Config, &PathBuf),
    ) -> Harness {
        spawn_app_loop_full(
            model,
            persistent,
            prefilled,
            tweak,
            |b| b,
            |_| None,
            None,
            false,
            false,
            false,
            None,
            Vec::new(),
        )
        .await
    }

    /// 打开 debug sink：调用方**整段持有** `env_lock`，并把日志槽指向临时目录。
    async fn spawn_app_loop_debug(
        model: Box<dyn Model>,
        persistent: bool,
        prefilled: Vec<Boundary>,
    ) -> Harness {
        spawn_app_loop_full(
            model,
            persistent,
            prefilled,
            |_, _| {},
            |b| b,
            |_| None,
            None,
            true,
            true,
            false,
            None,
            Vec::new(),
        )
        .await
    }

    /// 起跑前改写 [`Config`] —— 供「启动态就已登录某个 provider / 模型代际」的用例把现场摆好，而不是绕道 `Request::Login`（那会触发真实网络）。
    async fn spawn_app_loop_debug_with(
        model: Box<dyn Model>,
        persistent: bool,
        tweak: impl FnOnce(&mut Config, &PathBuf),
    ) -> Harness {
        spawn_app_loop_full(
            model,
            persistent,
            Vec::new(),
            tweak,
            |b| b,
            |_| None,
            None,
            true,
            true,
            false,
            None,
            Vec::new(),
        )
        .await
    }

    /// 挂上**后台命令上下文**（注册表 + 会话槽，两者都落在临时目录 / 与接线器共享同一份）；**调用方必须已持有 `env_lock`** ⇒ `env_prelocked` 传 `true`，否则同线程二次加锁死锁。
    async fn spawn_app_loop_backgrounds(model: Box<dyn Model>, persistent: bool) -> Harness {
        spawn_app_loop_backgrounds_with(model, persistent, |_, _| {}).await
    }

    /// 同上，但允许改写 `Config`（第二个参数是临时目录）。
    async fn spawn_app_loop_backgrounds_with(
        model: Box<dyn Model>,
        persistent: bool,
        tweak: impl FnOnce(&mut Config, &PathBuf),
    ) -> Harness {
        spawn_app_loop_full(
            model,
            persistent,
            Vec::new(),
            tweak,
            |b| b,
            |_| None,
            None,
            false,
            true,
            true,
            None,
            Vec::new(),
        )
        .await
    }

    /// 只挂记忆真值的 harness（`/remember` 与记忆注入用例用）：空 store ⇒ 不碰磁盘。
    async fn spawn_app_loop_with_memory(model: Box<dyn Model>) -> Harness {
        spawn_app_loop_full(
            model,
            false,
            Vec::new(),
            |_, _| {},
            |b| b,
            |_| None,
            None,
            false,
            false,
            false,
            Some(Vec::new()),
            Vec::new(),
        )
        .await
    }

    /// 同上，但**打开 debug sink**（调用方须整段持有 `env_lock`）。
    async fn spawn_app_loop_debug_backgrounds(model: Box<dyn Model>, persistent: bool) -> Harness {
        spawn_app_loop_full(
            model,
            persistent,
            Vec::new(),
            |_, _| {},
            |b| b,
            |_| None,
            None,
            true,
            true,
            true,
            None,
            Vec::new(),
        )
        .await
    }

    /// 除 `Config` 外还允许改写 [`ys_runtime::AgentBuilder`]（例如把 [`ys_component::RunLimits::max_rounds`] 调到产品默认的 `u32::MAX`）；最后一个参数是**启动期播种的工作区绑定**（`None` = 共享工作区）。
    #[allow(clippy::too_many_arguments)]
    async fn spawn_app_loop_full(
        model: Box<dyn Model>,
        persistent: bool,
        prefilled: Vec<Boundary>,
        tweak: impl FnOnce(&mut Config, &PathBuf),
        build_agent: impl FnOnce(ys_runtime::AgentBuilder) -> ys_runtime::AgentBuilder,
        subagent: impl FnOnce(&Path) -> Option<crate::subagent::SubagentSetup>,
        worktree: Option<WorktreeBinding>,
        debug_flag: bool,
        // 调用方**已持有** `env_lock`（debug 测试整段持有）；为 `true` 时不再自行加锁 —— 同线程重复加锁会死锁。
        env_prelocked: bool,
        // 挂上后台命令上下文（注册表 + 会话槽）。
        with_backgrounds: bool,
        // 记忆真值（`None` = 空 store + 开关关 ⇒ 父表 15 元、永不注入）。
        memory: Option<Vec<ys_tools_memory::MemoryEntry>>,
        // 角色定义（`SetAgent` / 角色投影用例注入）。
        roles: Vec<crate::roles::RoleDef>,
    ) -> Harness {
        let tmp = TempDir::new("harness");
        let subagent = subagent(&tmp.0);
        let (sink, sink_rx) =
            ChannelSink::new(64, ys_protocol::LifecyclePolicy::StopWhenConsumerGone);
        let agent = build_agent(ys_runtime::AgentBuilder::new())
            .build()
            .unwrap();
        let mut config = harness_config(&tmp, worktree.as_ref(), env_prelocked, tweak);

        let mut state_store = StateStore::new();
        state_store.set_override(tmp.join("state.toml"));

        let mut wiring = if persistent {
            Wiring::persistent_new(Some(model), Box::new(sink), tmp.join("sessions"))
                .await
                .unwrap()
        } else {
            Wiring::ephemeral(Some(model), Box::new(sink))
        };

        // `attach_backgrounds` 把会话槽同步到**当前**会话 ⇒ 工具、清理点、测试三方看到的会话 id 必然一致。
        let backgrounds = if with_backgrounds {
            Some(attach_harness_backgrounds(&mut wiring, &tmp))
        } else {
            None
        };

        let mut debug = open_harness_debug(&mut config, &wiring, &tmp, debug_flag, env_prelocked);
        if let Some(sink) = debug.as_mut() {
            let session_id = ys_wiring::session_id_for(wiring.session_path());
            crate::emit_run_start(sink, &config, wiring.session_path(), &session_id, &[]);
        }

        let (requests, request_rx) = mpsc::channel(8);
        let (boundaries, boundary_rx) = mpsc::channel(8);
        let (out_tx, outbound) = mpsc::channel(64);
        // 测试不投时该分支恒挂起，行为与「无后台拉取」一致。
        let (models, models_rx) = mpsc::channel(4);

        // 与生产侧同规播种；测试只扫 tmp skill 根，不碰真实 `~/.yushan/skills`。
        let _env_guard = (!env_prelocked).then(crate::test_env::env_lock);
        let session_path =
            SessionPathHandle::new(wiring.session_path().map(std::path::Path::to_path_buf));
        let app_session_path = session_path.clone();

        // 与生产侧同规：启动期由 `main` 播种工作区绑定；`/resume` 后由循环刷新。
        let worktree = WorktreeHandle::new(worktree);
        let app_worktree = worktree.clone();

        let todo = ys_tools_todo::TodoStore::open(None);

        // 确定性 offline web、空 skill 目录、临时产物目录 —— 绝不碰真实 `~/.yushan`。
        let factory = harness_factory(&tmp, todo.clone(), memory, roles);
        // 共享工作区 = harness 临时目录（生产侧是进程启动目录）。
        let default_workspace = tmp.0.clone();

        for b in prefilled {
            boundaries.try_send(b).unwrap();
        }

        let app_backgrounds = backgrounds.as_ref().map(|(_, _, c)| c.clone());
        drop(_env_guard);
        let handle = tokio::spawn(run(
            agent,
            wiring,
            config,
            state_store,
            TurnStats::default(),
            Instant::now(),
            // 生产侧由 `main` 构造并交给 TUI；harness 用默认值（「每回合才变」的字段一律为初始值）。
            CodingView::default(),
            request_rx,
            boundary_rx,
            out_tx,
            sink_rx,
            Some(models_rx),
            subagent,
            factory,
            // 测试不需真沙箱（`Exec::detect` 会读 env ⇒ 不持 `env_lock` 就调会互相踩）。
            ys_tools_basic::Exec::unsandboxed(),
            default_workspace,
            app_session_path,
            app_worktree,
            debug,
            None,
            Vec::new(),
            app_backgrounds,
        ));

        Harness {
            requests,
            boundaries,
            models,
            outbound,
            handle,
            session_path,
            worktree,
            tmp,
            backgrounds,
            todo,
        }
    }

    /// 便捷：一次性会话 + 单个 [`MockModel`]。
    async fn spawn_with_mock(model: MockModel) -> Harness {
        spawn_app_loop(Box::new(model), false, Vec::new()).await
    }

    fn user_message(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    fn prompt(text: &str) -> Request {
        Request::Prompt(user_message(text))
    }

    /// 收一条出站消息（带超时 —— 挂起即失败）。
    async fn recv_out(rx: &mut mpsc::Receiver<Outbound<CodingView>>) -> Outbound<CodingView> {
        tokio::time::timeout(TIMEOUT, rx.recv())
            .await
            .expect("收取 Outbound 超时（疑似死锁）")
            .expect("app 循环不应提前收摊")
    }

    /// 收出站消息直到一条 `View`（每个请求处理完必刷一次）。
    async fn collect_until_view(h: &mut Harness) -> Vec<Outbound<CodingView>> {
        let mut msgs = Vec::new();
        loop {
            let m = recv_out(&mut h.outbound).await;
            let is_view = matches!(m, Outbound::View(_));
            msgs.push(m);
            if is_view {
                return msgs;
            }
        }
    }

    /// 与 [`collect_until_view`] 的区别：首个回合内就会推侧栏，所以「碰到的第一条 `View`」不再是回合末那一份。
    async fn collect_until_turn_end_view(h: &mut Harness) -> Vec<Outbound<CodingView>> {
        let mut msgs = Vec::new();
        let mut seen_end = false;
        loop {
            let m = recv_out(&mut h.outbound).await;
            match &m {
                Outbound::Event(env)
                    if matches!(
                        env.event,
                        AgentEvent::RunFinished { .. } | AgentEvent::RunFailed { .. }
                    ) =>
                {
                    seen_end = true
                }
                // 信道上可能还有**本项目自己的**追问回合 ⇒ 只在**最后一回合**之后取。
                Outbound::Event(_) => {}
                Outbound::View(_) if seen_end => {
                    msgs.push(m);
                    return msgs;
                }
                _ => {}
            }
            msgs.push(m);
            assert!(
                msgs.len() < MAX_OUTBOUND,
                "一个请求已出站 {} 条仍未收场（疑似追问套娃/重试风暴）",
                msgs.len()
            );
        }
    }

    /// 取出末尾的 `View`（每个请求处理完必有），剩下的留给顺序断言。
    fn take_view(msgs: &mut Vec<Outbound<CodingView>>) -> CodingView {
        match msgs.pop() {
            Some(Outbound::View(view)) => view,
            other => panic!("最后一条出站消息应为 View，得到 {other:?}"),
        }
    }

    fn events_of(msgs: &[Outbound<CodingView>]) -> Vec<&Envelope> {
        msgs.iter()
            .filter_map(|m| match m {
                Outbound::Event(env) => Some(env),
                _ => None,
            })
            .collect()
    }

    /// 真实会话 `1791990139`：一个回合跑了 26 轮、342 秒后模型流中断，日志记的却是 `rounds=0`，因为 `RunResult` 只在成功路径上被构造。
    #[test]
    fn turn_rounds_prefers_result_then_observed() {
        let ok: TurnOutcome = Ok(ys_loop::RunResult {
            stop_reason: StopReason::Completed,
            usage: Usage::default(),
            cache_reading: None,
            compaction_usage: ys_core::Usage::default(),
            rounds: 4,
            final_message: None,
        });
        assert_eq!(turn_rounds(&ok, 9), 4, "成功时以 RunResult 为准");

        let failed: TurnOutcome = Err(ys_loop::LoopError::Tool("boom".into()));
        assert_eq!(turn_rounds(&failed, 26), 26, "失败时用事件流累计的轮数");
        assert_eq!(
            turn_rounds(&failed, 0),
            0,
            "首轮即失败 ⇒ 事件流一条都没收到，0 才是对的"
        );
    }

    /// 事件的**种类序列** —— 锁定顺序，而不只是集合。
    fn event_kinds(msgs: &[Outbound<CodingView>]) -> Vec<&'static str> {
        events_of(msgs)
            .iter()
            .map(|e| match &e.event {
                AgentEvent::UserMessage { .. } => "UserMessage",
                AgentEvent::RoundStarted { .. } => "RoundStarted",
                AgentEvent::ModelTextDelta { .. } => "ModelTextDelta",
                // Step 7 的逐轮 usage 上报（每轮一条，在终局事件之前）。
                AgentEvent::RoundUsage { .. } => "RoundUsage",
                AgentEvent::RunFinished { .. } => "RunFinished",
                AgentEvent::RunFailed { .. } => "RunFailed",
                _ => "Other",
            })
            .collect()
    }

    fn stop_reasons(events: &[&Envelope]) -> Vec<StopReason> {
        events
            .iter()
            .filter_map(|e| match &e.event {
                AgentEvent::RunFinished { stop_reason, .. } => Some(stop_reason.clone()),
                _ => None,
            })
            .collect()
    }

    // ------------------------------------- probe 型 model（供「回合进行中」注入边界）

    /// probe model 的行为计划。
    #[derive(Clone, Copy)]
    enum ProbePlan {
        /// 之前每轮回一个**不存在**的 tool call，把回合推过一轮又一轮的轮边界。
        UntilMarker(&'static str),
        /// 恒回不存在的 tool call：`Abort` 场景下，下一轮的 abort 探针先于 model 调用命中。
        AlwaysToolCall,
        /// **必须**跨过一个轮边界，泄漏的 `Abort` 才有机会被 `BasicLoop` 的探针看见（否则泄漏与不泄漏都产出 `Completed`，测试分不出红绿）。
        ToolCallThenFinal,
        /// 其余调用回**不存在**的 tool call —— 把回合推过若干轮。
        CompleteAtCalls(&'static [u32]),
    }

    struct ProbeInner {
        plan: ProbePlan,
        /// 第 1 次 `complete` 阻塞在此 —— 测试得以在「回合进行中」投递 `Boundary`。
        gate: tokio::sync::Notify,
        entered: mpsc::UnboundedSender<u32>,
        requests: Mutex<Vec<ModelRequest>>,
    }

    struct ProbeModel {
        inner: Arc<ProbeInner>,
    }

    struct ProbeHandle {
        entered: mpsc::UnboundedReceiver<u32>,
        inner: Arc<ProbeInner>,
    }

    fn probe_model(plan: ProbePlan) -> (ProbeModel, ProbeHandle) {
        let (entered_tx, entered) = mpsc::unbounded_channel();
        let inner = Arc::new(ProbeInner {
            plan,
            gate: tokio::sync::Notify::new(),
            entered: entered_tx,
            requests: Mutex::new(Vec::new()),
        });
        (
            ProbeModel {
                inner: Arc::clone(&inner),
            },
            ProbeHandle { entered, inner },
        )
    }

    impl ProbeHandle {
        /// 等到第 `n` 次 model 调用**已经开始**（此刻回合正卡在本轮 model 调用里）。
        async fn wait_entered(&mut self, n: u32) {
            loop {
                let call = tokio::time::timeout(TIMEOUT, self.entered.recv())
                    .await
                    .expect("model 未被调用：超时")
                    .expect("probe 通道不应关闭");
                if call == n {
                    return;
                }
            }
        }

        /// `notify_one` 会留存一个 permit，「先放行、后 await」也不会丢通知。
        fn release(&self) {
            self.inner.gate.notify_one();
        }

        /// 默认 `#[tokio::test]` 是 current-thread runtime ⇒ `yield_now` 会确定性地让给 app 任务，不是定时赌博。
        async fn let_app_task_pump(&self) {
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
        }

        fn requests(&self) -> Vec<ModelRequest> {
            self.inner.requests.lock().unwrap().clone()
        }
    }

    fn has_text(request: &ModelRequest, needle: &str) -> bool {
        request.messages.iter().any(|m| has_text_in(m, needle))
    }

    /// 单条消息里是否有包含 `needle` 的文本块。
    fn has_text_in(message: &Message, needle: &str) -> bool {
        message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text.contains(needle)))
    }

    /// 记录每次模型调用的请求 —— 供「后台结果是否自动起了回合」取证。
    #[derive(Default)]
    struct CallLog {
        calls: AtomicU32,
        requests: Mutex<Vec<ModelRequest>>,
    }

    impl CallLog {
        fn count(&self) -> u32 {
            self.calls.load(Ordering::Relaxed)
        }

        fn requests(&self) -> Vec<ModelRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    /// 每次调用都立刻收工的模型：回合数=1，便于精确断言「是否多起了回合」。
    struct CountingModel(Arc<CallLog>);

    #[async_trait::async_trait]
    impl Model for CountingModel {
        fn model_id(&self) -> &str {
            "counting"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            self.0.calls.fetch_add(1, Ordering::Relaxed);
            self.0.requests.lock().unwrap().push(request);
            Ok(text_response("ok"))
        }
    }

    /// 把本回合收到的 `DeferredResult` 按回合号归组。
    fn deferred_by_turn(
        msgs: &[Outbound<CodingView>],
        into: &mut std::collections::BTreeMap<u32, String>,
    ) {
        for m in msgs {
            let Outbound::Event(env) = m else { continue };
            let AgentEvent::DeferredResult { message, .. } = &env.event else {
                continue;
            };
            let text: String = message
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            into.entry(env.turn).or_default().push_str(&text);
        }
    }

    /// 后台结果只能经 `Boundary::Deferred` 进上下文 ⇒ 按回合归组就能判定「一次取完」，无需给模型塞探针。
    /// 在**回合号 > `after`** 的内容里等标记集齐：命令跑得快时第 1 回合的 deferred 就带上了标记，
    /// 那种情况下断言「空闲自动起回合」便无从谈起。
    async fn wait_for_one_turn_after(
        h: &mut Harness,
        already: Vec<Outbound<CodingView>>,
        needles: &[&str],
        limit: Duration,
        after: u32,
    ) -> (u32, String) {
        let mut by_turn = std::collections::BTreeMap::new();
        deferred_by_turn(&already, &mut by_turn);
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some((&turn, text)) = by_turn
                .iter()
                .filter(|(turn, _)| **turn > after)
                .find(|(_, text)| needles.iter().all(|n| text.contains(n)))
            {
                return (turn, text.clone());
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !left.is_zero(),
                "后台结果没有在**同一个回合**里集齐（每回合限流未拆除？已有：{by_turn:?}）"
            );
            let m = tokio::time::timeout(left, h.outbound.recv())
                .await
                .expect("等待 Outbound 超时")
                .expect("app 循环不应提前收摊");
            deferred_by_turn(&[m], &mut by_turn);
        }
    }

    fn text_response(text: &str) -> ModelResponse {
        ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text { text: text.into() }],
            },
            usage: Usage::default(),
            finish_reason: FinishReason::Stop,
        }
    }

    #[async_trait::async_trait]
    impl Model for ProbeModel {
        fn model_id(&self) -> &str {
            "probe"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            let call = {
                let mut reqs = self.inner.requests.lock().unwrap();
                reqs.push(request.clone());
                reqs.len() as u32
            };
            let _ = self.inner.entered.send(call);
            if call == 1 {
                self.inner.gate.notified().await;
            }

            // 截断计划单独走一条：收尾响应带 `FinishReason::Length`（⇒ `Truncated`）。
            let done = match self.inner.plan {
                ProbePlan::UntilMarker(marker) => has_text(&request, marker),
                ProbePlan::AlwaysToolCall => false,
                ProbePlan::ToolCallThenFinal => call > 1,
                // 列出的调用收尾；其后也收尾（阈值可给多段）。
                ProbePlan::CompleteAtCalls(calls) => {
                    calls.contains(&call) || calls.last().is_some_and(|&last| call > last)
                }
            };

            if done {
                sink.emit(ModelEvent::TextDelta {
                    text: "done".into(),
                })?;
                Ok(text_response("done"))
            } else {
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ToolCallId("probe-1".into()),
                            name: "no_such_tool".into(),
                            arguments: serde_json::Value::Null,
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                })
            }
        }
    }

    // -------------------------------------------------------------------- 测试

    /// 与不套本函数逐字等价（命令正常收场不能被取消口影响）。
    #[tokio::test]
    async fn cancel_on_abort_passes_through_completed_future() {
        let (_tx, mut rx) = mpsc::channel::<Boundary>(4);
        assert_eq!(cancel_on_abort(async { 7 }, &mut rx).await, Some(7));
    }

    /// **永不完成的 future 也必须立刻返回** —— 这正是 `/login` 挂住时 Esc 是唯一出口的场景。
    #[tokio::test]
    async fn cancel_on_abort_returns_none_when_abort_wins() {
        let (tx, mut rx) = mpsc::channel::<Boundary>(4);
        tx.send(Boundary::Abort).await.unwrap();
        let out = cancel_on_abort(std::future::pending::<u32>(), &mut rx).await;
        assert_eq!(out, None, "Abort 必须结束等待");
    }

    /// 不是丢到后台继续跑、把凭证改一半。
    #[tokio::test]
    async fn cancel_on_abort_drops_the_future() {
        use std::sync::atomic::AtomicBool;

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let flag = Arc::new(AtomicBool::new(false));
        let guard = DropFlag(Arc::clone(&flag));
        let (tx, mut rx) = mpsc::channel::<Boundary>(4);
        tx.send(Boundary::Abort).await.unwrap();

        let out = cancel_on_abort(
            async move {
                let _hold = &guard;
                std::future::pending::<u32>().await
            },
            &mut rx,
        )
        .await;

        assert_eq!(out, None);
        assert!(flag.load(Ordering::SeqCst), "future 必须被 drop");
    }

    /// 丢掉它并**继续等**：下一回合的起点本来就会排空残留边界消息，故丢弃不改变任何语义。
    #[tokio::test]
    async fn cancel_on_abort_ignores_steer() {
        let (tx, mut rx) = mpsc::channel::<Boundary>(4);
        tx.send(Boundary::Steer(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "插一句".into(),
            }],
        }))
        .await
        .unwrap();

        let out = cancel_on_abort(
            async {
                tokio::task::yield_now().await;
                7
            },
            &mut rx,
        )
        .await;
        assert_eq!(out, Some(7), "Steer 不算取消");
    }

    /// 事件按到达顺序、终局 `View` 落在最后、`Output` 绝不插到事件中间、`Envelope.turn` 随回合单调。
    #[tokio::test]
    async fn outbound_sequence_is_ordered_with_view_last() {
        let model = MockModel::new("mock");
        model.push_text("hello");
        model.push_text("again");
        let mut h = spawn_with_mock(model).await;

        // 回合 1：事件（种类顺序固定）→ View。读数**不经出站**（只落 debug）。
        h.requests.send(prompt("one")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.turn_count, 1);
        assert!(
            !msgs.iter().any(|m| matches!(m, Outbound::Output(_))),
            "回合结束时不得再有读数 `Output`（读数只落 debug）：{msgs:?}"
        );
        assert!(
            msgs.iter().all(|m| matches!(m, Outbound::Event(_))),
            "回合期间只应有事件与末尾 View：{msgs:?}"
        );
        assert_eq!(
            event_kinds(&msgs),
            vec![
                "UserMessage",
                "RoundStarted",
                "ModelTextDelta",
                // 每条模型轮新增一条 `RoundUsage`（Step 7），位于终局事件之前。
                "RoundUsage",
                "RunFinished"
            ],
            "事件顺序必须与循环产出顺序一致：{msgs:?}"
        );
        assert!(events_of(&msgs).iter().all(|e| e.turn == 1));

        // 回合 2：新事件全部排在**上一个 View 之后**（顺序整体单调，无交叉）。
        h.requests.send(prompt("two")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.turn_count, 2);
        assert!(
            events_of(&msgs).iter().all(|e| e.turn == 2),
            "第二个回合的信封 turn 应为 2：{msgs:?}"
        );

        // 命令：出站序列恰为 `[Output]` + 末尾 `View` —— 事件不得插队。
        h.requests.send(Request::NewSession).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.message_count, 0, "换会话后消息数归零");
        match msgs.as_slice() {
            [Outbound::Output(text)] => {
                assert!(text.contains("New conversation started"), "{text}")
            }
            other => panic!("命令的出站序列应恰为 [Output]：{other:?}"),
        }
    }

    /// 目录到手经 `models` 信道送回循环 ⇒ 并入 registry 并**自发**刷一次视图，**全程无任何 `Request`**（不阻塞起屏的关键）。
    #[tokio::test]
    async fn background_model_cache_refreshes_view_without_request() {
        // 一个有凭证的 provider：候选才走 `models_for_provider`（无凭证走静态全表）。
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop_with(Box::new(model), false, Vec::new(), |config, tmp| {
            config
                .registry
                .save_auth(
                    "deepseek",
                    &crate::provider::AuthEntry {
                        api_base: "https://fake.deepseek".into(),
                        api_key: "sk-x".into(),
                        model: "deepseek-chat".into(),
                    },
                )
                .unwrap();
            let _ = tmp;
        })
        .await;

        // 模型名只有目录一个来源、不再有静态回退；循环不在起跑时自发发视图，故用一条无输出的 `SetThinking` 逼一份当前视图。
        h.requests
            .send(Request::SetThinking { visible: true })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert!(
            !view
                .available_models
                .iter()
                .any(|c| c.model == "deepseek-v9"),
            "拉取前不应有目录模型：{:?}",
            view.available_models
        );

        // 模拟后台任务返回目录（键 = 该 provider 的 api_base）。
        let mut cache = crate::provider::ModelCache::new();
        cache.insert(
            "https://fake.deepseek".into(),
            vec![crate::provider::ApiModel {
                id: "deepseek-v9".into(),
                owned_by: None,
                name: None,
                context_window: None,
                kind: None,
                api: None,
            }],
        );
        h.models.send(cache).await.unwrap();

        // 目录到达 ⇒ **无请求**也刷一次视图，候选含拉到的模型。
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert!(
            view.available_models
                .iter()
                .any(|c| c.model == "deepseek-v9"),
            "后台目录应进入候选：{:?}",
            view.available_models
        );
    }

    /// 2. **回合驱动**：每来一条 `Prompt` 回合号 +1，且信封的 `turn` 与之同步。
    #[tokio::test]
    async fn each_prompt_advances_turn_count() {
        let model = MockModel::new("mock");
        model.push_text("a");
        model.push_text("b");
        let mut h = spawn_with_mock(model).await;

        for expected in 1..=2u32 {
            h.requests.send(prompt("hi")).await.unwrap();
            let mut msgs = collect_until_view(&mut h).await;
            let view = take_view(&mut msgs);
            assert_eq!(view.turn_count, expected, "回合数应从 1 起递增");
            let turns: Vec<u32> = events_of(&msgs).iter().map(|e| e.turn).collect();
            assert!(!turns.is_empty(), "应至少收到一个事件");
            assert!(
                turns.iter().all(|&t| t == expected),
                "Envelope.turn 应与回合号一致：{turns:?}"
            );
        }
    }

    /// ⚠️ **必须把日志槽指到临时目录**：默认档下并行测试的 `debug-<pid>-<ts>.jsonl` 会**撞名互相覆盖**（实测 2/3 次失败）。
    #[tokio::test]
    async fn model_switch_is_observable_in_debug_log() {
        let logs = TempDir::new("model_changed_logs");
        let _env = DebugEnv::set(&logs.0);

        let model = MockModel::new("mock");
        model.push_text("a");
        let mut h = spawn_app_loop_debug(Box::new(model), false, Vec::new()).await;

        h.requests
            .send(Request::SetModel {
                model: "another-model".into(),
                provider: Some("deepseek".into()),
            })
            .await
            .unwrap();
        // 换模型后会刷一次 view；收它以确保处理完。
        let _ = collect_until_view(&mut h).await;
        shutdown(h).await;

        // debug writer 是异步线程 ⇒ 轮询等文件出现。
        let mut found = false;
        for _ in 0..100 {
            for (_path, records) in debug_files(&logs.0) {
                if let Some(record) = records
                    .iter()
                    .find(|r| r.get("ev").and_then(|e| e.as_str()) == Some("model_changed"))
                {
                    found = true;
                    // 载荷必须带**前后**两份快照 + 实际下发的 effort。
                    let raw = serde_json::to_string(&records).unwrap();
                    assert!(raw.contains("from_provider"), "缺 from_provider");
                    assert!(raw.contains("to_model"), "缺 to_model");
                    assert!(
                        raw.contains("reasoning_effort"),
                        "缺 reasoning_effort（实际下发值）"
                    );
                    // 另记一个 provider 级能力位会与 wire 值互相矛盾（无法解析代际的模型上「支持=true」+「effort=null」）。
                    assert!(
                        record.get("supports_reasoning_effort").is_none(),
                        "不应再记录 provider 级能力位：{record}"
                    );
                    break;
                }
            }
            if found {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(found, "换模型后应有 model_changed 事件；目录：{:?}", logs.0);
    }

    /// 启动态把 **provider + 档位**摆好、模型名留占位值，再靠 `SetModel` 只改模型 ⇒ 恰好触发一条 `model_changed` 且不依赖开发机的环境变量；每个 case 用**独立日志目录**。
    async fn model_changed_wire_effort(
        tag: &str,
        provider: &str,
        model: &str,
        effort: ys_core::EffortLevel,
    ) -> serde_json::Value {
        let logs = TempDir::new(tag);
        // `DebugEnv` 整段持有 `env_lock`：必须在本次调用内 drop，不能跨 case 持有。
        let _env = DebugEnv::set(&logs.0);

        let mock = MockModel::new("mock");
        let mut h = spawn_app_loop_debug_with(Box::new(mock), false, |config, _tmp| {
            config.provider = Some(provider.to_string());
            config.effort = Some(effort);
            config.model = "before-switch".to_string();
        })
        .await;

        // ⇒ `set_model` 不走换 provider 的凭证分支、不触发任何网络，只有模型名变化。
        h.requests
            .send(Request::SetModel {
                model: model.to_string(),
                provider: Some(provider.to_string()),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;
        shutdown(h).await;

        for _ in 0..100 {
            for (_path, records) in debug_files(&logs.0) {
                if let Some(record) = records
                    .iter()
                    .find(|r| r.get("ev").and_then(|e| e.as_str()) == Some("model_changed"))
                {
                    return record["reasoning_effort"].clone();
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("换模型后应有 model_changed 事件；目录：{:?}", logs.0);
    }

    /// 承重的是「日志与真实请求一致」：GLM 的 `xhigh` 在 5.3 上实际发 `max`，更早代际原样发 `xhigh`，而 id 解析不出代际的模型则完全不发。
    #[tokio::test]
    async fn model_changed_records_wire_effort() {
        // GLM 5.3（≥ 5.3 的代际）把 `xhigh` 折叠成 `max`。
        let glm53 = model_changed_wire_effort(
            "wire_effort_glm53",
            "glm",
            "glm-5.3",
            ys_core::EffortLevel::XHigh,
        )
        .await;
        assert_eq!(
            glm53,
            serde_json::json!("max"),
            "glm-5.3 的 xhigh 在 wire 上是 max"
        );

        // 5.3 之前的代际（这里用 `glm-5`）原样透传 `xhigh`。
        let glm_old = model_changed_wire_effort(
            "wire_effort_glm_old",
            "glm",
            "glm-5",
            ys_core::EffortLevel::XHigh,
        )
        .await;
        assert_eq!(
            glm_old,
            serde_json::json!("xhigh"),
            "5.2 之前的代际原样透传 xhigh，得到 {glm_old}"
        );

        // id 解析不出 GLM 代际（provider 仍为 `glm`）⇒ 不发该字段 ⇒ 日志必须是 `null`。
        let unknown = model_changed_wire_effort(
            "wire_effort_glm_unknown",
            "glm",
            "some-unknown-id",
            ys_core::EffortLevel::XHigh,
        )
        .await;
        assert!(
            unknown.is_null(),
            "模型级门控 fail-closed 时不发该字段，日志应为 null，得到 {unknown}"
        );

        // 逐字方言不折叠：GLM 的折叠规则不得外溢到其它 provider。
        let opencode = model_changed_wire_effort(
            "wire_effort_opencode",
            "opencode-go",
            "deepseek-v4-pro",
            ys_core::EffortLevel::XHigh,
        )
        .await;
        assert_eq!(
            opencode,
            serde_json::json!("xhigh"),
            "opencode-go 原样透传 xhigh"
        );
    }

    /// 承重的是「累加点在回合末」—— 若漏掉（或只记成功不记失败），执行口径会**小于**真实占用 ⇒ `/status` 的两个口径失去意义。
    #[tokio::test]
    async fn executed_duration_grows_after_a_turn() {
        let model = MockModel::new("mock");
        model.push_text("a");
        let mut h = spawn_with_mock(model).await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);

        assert!(
            view.executed > std::time::Duration::ZERO,
            "跑完一个回合后执行时长必须大于零（实际 {:?}）",
            view.executed
        );
    }

    /// 用户在上回合**最后一个轮边界之后**才敲进来的话躺在 `boundary_rx` 里，排空若「见消息就丢」就**静默消失**；修法是排空**只丢 `Abort`**，`Steer` 带进本回合边界源，在第一个轮边界被取走。
    #[tokio::test]
    async fn leftover_steer_is_carried_into_the_next_turn() {
        const MARKER: &str = "CARRIED-OVER-STEER";
        let (model, mut probe) = probe_model(ProbePlan::CompleteAtCalls(&[1, 2]));
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        // **第 1 次 `complete` 恒阻塞在 gate 上**（probe 的约定）⇒ 必须显式放行，否则整个用例卡死在第 1 轮。
        h.requests.send(prompt("first")).await.unwrap();
        probe.wait_entered(1).await;
        probe.release();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        // 回合 1 已结束 ⇒ 现在投的 Steer 没有任何轮边界去取它。
        h.boundaries
            .send(Boundary::Steer(user_message(MARKER)))
            .await
            .unwrap();
        // 给 app 循环一个 poll 周期把它收进边界队列（它此刻不在回合内，只入队）。
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // 回合 2：排空时**必须**把上面那条 Steer 带进来。
        h.requests.send(prompt("second")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let requests = probe.requests();
        assert!(
            requests.len() >= 2,
            "应至少跑两轮（两个回合）：{}",
            requests.len()
        );
        assert!(
            has_text(&requests[1], MARKER),
            "回合 2 的第 1 轮请求里必须已经带上被携带过来的 Steer（不能丢用户输入）"
        );
    }

    /// 该消息出现在**后续轮**的 `ModelRequest` 里（第 1 轮请求发出时它还不在），并以 `UserMessage` 事件转发给 UI。
    #[tokio::test]
    async fn steer_is_injected_at_round_boundary() {
        const MARKER: &str = "STEER-MARKER";
        let (model, mut probe) = probe_model(ProbePlan::UntilMarker(MARKER));
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests.send(prompt("hi")).await.unwrap();
        probe.wait_entered(1).await;
        h.boundaries
            .send(Boundary::Steer(user_message(MARKER)))
            .await
            .unwrap();
        probe.let_app_task_pump().await;
        probe.release();

        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert_eq!(
            stop_reasons(&events_of(&msgs)),
            vec![StopReason::Completed],
            "steer 之后回合应正常收尾：{msgs:?}"
        );

        let requests = probe.requests();
        assert!(
            requests.len() >= 2,
            "steer 至少应让回合多跑一轮：{}",
            requests.len()
        );
        assert!(
            !has_text(&requests[0], MARKER),
            "第 1 轮请求发出时 steer 尚未投递"
        );
        assert!(
            has_text(&requests[1], MARKER),
            "steer 必须出现在后续轮的 ModelRequest 里"
        );
        assert!(
            events_of(&msgs).iter().any(|e| matches!(
                &e.event,
                AgentEvent::UserMessage { message } if message.content.iter().any(
                    |b| matches!(b, ContentBlock::Text { text } if text.contains(MARKER)))
            )),
            "steer 也应作为 UserMessage 事件转发给 UI：{msgs:?}"
        );
    }

    /// 终局 `RunFinished { Cancelled }`，且 `View` 仍然发出（UI 的 `is_turning` 才有复位依据）；下一回合不受上一回合 `Abort` 影响。
    #[tokio::test]
    async fn abort_yields_cancelled_and_view_still_emitted() {
        let (model, mut probe) = probe_model(ProbePlan::AlwaysToolCall);
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests.send(prompt("hi")).await.unwrap();
        probe.wait_entered(1).await;
        h.boundaries.send(Boundary::Abort).await.unwrap();
        probe.let_app_task_pump().await;
        probe.release();

        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(
            stop_reasons(&events_of(&msgs)),
            vec![StopReason::Cancelled],
            "中途 Abort 应以 Cancelled 收场：{msgs:?}"
        );
        assert_eq!(view.turn_count, 1, "被取消的回合仍计入回合数");

        // 新回合的 `QueueBoundarySource` 从干净状态起步 ⇒ 这一回合会一直跑到轮数上限，而不是立刻被取消。
        h.requests.send(prompt("again")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert_eq!(
            stop_reasons(&events_of(&msgs)),
            vec![StopReason::MaxRounds],
            "上一回合的 Abort 不得溢出到下一回合：{msgs:?}"
        );
    }

    /// 会话换新（`message_count == 0`）、快照刷新；旧文件保留，新会话**惰性**（不预建空文件，首次追加才落盘）。
    #[tokio::test]
    async fn new_session_swaps_session_and_refreshes_view() {
        let model = MockModel::new("mock");
        model.push_text("hello");
        model.push_text("again");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let before = take_view(&mut msgs);
        assert_eq!(before.message_count, 2, "user + assistant");
        let old_path = before.session_path.clone().expect("持久会话应有文件");
        assert!(old_path.exists(), "回合结束后会话文件应落盘");

        h.requests.send(Request::NewSession).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let after = take_view(&mut msgs);
        assert_eq!(after.message_count, 0, "换会话后消息数归零");
        let new_path = after.session_path.clone().expect("持久会话应有文件");
        assert_ne!(old_path, new_path, "应换到新会话文件");
        assert!(old_path.exists(), "旧会话文件保留");
        assert!(!new_path.exists(), "/new 惰性：未追加前不落盘空文件");
        assert_eq!(
            h.session_path.get().as_ref(),
            Some(&new_path),
            "/new 后退出提示快照应指向新会话文件"
        );

        // 追加后新文件才出现且不含旧内容。
        h.requests.send(prompt("next")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        assert!(new_path.exists(), "追加后新会话文件落盘");
        assert!(
            !std::fs::read_to_string(&new_path)
                .unwrap()
                .contains("hello"),
            "新文件不得含旧会话内容"
        );
    }

    /// 两条硬契约：`SessionCleared` **先于** `Output`（反了 UI 的清屏会把提示行一起吃掉）；换新文件而不是原地清空（`JsonlSession::append` 全量重写目标文件，原地清空后再发消息会把旧内容永久覆盖）。
    #[tokio::test]
    async fn clear_session_keeps_old_file_and_blanks_screen() {
        let model = MockModel::new("mock");
        model.push_text("hello");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let before = take_view(&mut msgs);
        assert_eq!(before.message_count, 2, "user + assistant");
        let old_path = before.session_path.clone().expect("持久会话应有文件");
        assert!(old_path.exists(), "回合结束后会话文件应落盘");

        h.requests.send(Request::ClearSession).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let after = take_view(&mut msgs);

        // ① 出站顺序：`SessionCleared` 在前，`Output` 在后（I2）。
        match msgs.as_slice() {
            [Outbound::SessionCleared, Outbound::Output(_)] => {}
            other => panic!("出站序列应为 [SessionCleared, Output]：{other:?}"),
        }
        // ② 屏空白。
        assert_eq!(after.message_count, 0, "/clear 后上下文归零");
        // ③ 旧文件仍在，且内容一字未丢。
        assert!(old_path.exists(), "/clear 必须保留旧会话文件");
        let reopened = ys_session::JsonlSession::open(&old_path).await.unwrap();
        use ys_session::Session as _;
        assert_eq!(
            reopened.messages().len(),
            2,
            "旧文件不得被重写：{old_path:?}"
        );
        // ④ 换到了新文件。
        let new_path = after.session_path.clone().expect("持久会话应有文件");
        assert_ne!(old_path, new_path, "/clear 应换新会话文件");
        assert_eq!(
            h.session_path.get().as_ref(),
            Some(&new_path),
            "/clear 后退出提示快照应指向新会话文件"
        );
    }

    /// **不发** `SessionCleared`：它会让 UI 清屏，而换会话失败时历史仍在 ⇒ 清了屏就是「屏空了、历史还在」的错位。
    #[tokio::test]
    async fn clear_session_failure_sends_no_session_cleared() {
        let model = MockModel::new("mock");
        model.push_text("hello");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let before = take_view(&mut msgs);
        assert_eq!(before.message_count, 2, "user + assistant");
        let old_path = before.session_path.clone().expect("持久会话应有文件");
        assert!(old_path.exists(), "回合结束后会话文件应落盘");

        // 让下一次换会话必然失败：把落盘目录换成一个普通文件。
        let dir = h.tmp.join("sessions");
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"not a dir").unwrap();

        h.requests.send(Request::ClearSession).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let after = take_view(&mut msgs);

        match msgs.as_slice() {
            [Outbound::Output(line)] => assert!(
                line.contains("Failed to clear context"),
                "失败应报一行错误：{line}"
            ),
            other => panic!("失败时出站序列应恰为 [Output]，不得发 SessionCleared：{other:?}"),
        }
        assert_eq!(after.message_count, 2, "失败后历史必须原样留着");
        assert_eq!(after.session_path, Some(old_path), "失败时不得换会话文件");
    }

    /// 启动态一播种就是首个会话文件；普通回合不动它；`/new` 之后指向新文件。
    #[tokio::test]
    async fn session_path_handle_follows_new_session() {
        let model = MockModel::new("mock");
        model.push_text("hello");
        model.push_text("again");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        let first = h.session_path.get().expect("持久会话应在启动时播种路径");
        assert!(!first.exists(), "惰性新会话：未追加前不落盘");

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.session_path.as_ref(), Some(&first));
        assert!(first.exists(), "回合结束后会话文件应落盘");
        assert_eq!(
            h.session_path.get().as_ref(),
            Some(&first),
            "普通回合不得换会话文件"
        );

        h.requests.send(Request::NewSession).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let second = h.session_path.get().expect("换会话后仍应有路径");
        assert_ne!(second, first, "/new 后快照应指向新会话文件");

        h.requests.send(prompt("next")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        assert_eq!(
            h.session_path.get().as_ref(),
            Some(&second),
            "快照只随 /new 变，不随回合变"
        );
    }

    /// U5：`Request::SetWebSearch` 走生产分派路径 ⇒ 写盘 + 回显 + 视图里的 `search_backends.configured` 跟着变。
    #[tokio::test]
    async fn set_web_search_request_writes_config_and_updates_view() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop_prelocked(Box::new(model), |config, tmp| {
            config.set_user_config_path(tmp.join("config.toml"));
        })
        .await;

        h.requests
            .send(Request::SetWebSearch {
                field: "tavily_key".into(),
                value: "tvly-abc".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert!(
            view.search_backend_configured("tavily_key"),
            "配置后视图应标已配置：{:?}",
            view.search_backends
        );
        let raw = std::fs::read_to_string(h.temp_path("config.toml")).expect("应写出 config.toml");
        assert!(raw.contains("tavily_key"), "config.toml 应含该键：{raw}");

        // 清空 ⇒ 删键，视图回落未配置。
        h.requests
            .send(Request::SetWebSearch {
                field: "tavily_key".into(),
                value: String::new(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert!(
            !view.search_backend_configured("tavily_key"),
            "删键后视图应标未配置：{:?}",
            view.search_backends
        );
    }

    /// 读会话文件首行 meta 的 `thinking_visible`（测试专用）。
    fn read_meta_thinking(path: &Path) -> bool {
        let content = std::fs::read_to_string(path).expect("会话文件应存在");
        let first = content.lines().next().expect("应有首行 meta");
        let meta: ys_session::SessionMeta = serde_json::from_str(first).expect("首行应为 meta");
        meta.thinking_visible
    }

    /// 读会话文件首行 meta 的 `effort`（测试专用）。
    fn read_meta_effort(path: &Path) -> Option<ys_core::EffortLevel> {
        let content = std::fs::read_to_string(path).expect("会话文件应存在");
        let first = content.lines().next().expect("应有首行 meta");
        let meta: ys_session::SessionMeta = serde_json::from_str(first).expect("首行应为 meta");
        meta.effort
    }

    /// 走**生产路径**（app 循环的 `SetTheme` 臂）而不是由测试自己写 state.toml —— 缺了它，把整个臂删成空操作也无人发现。
    #[tokio::test]
    async fn theme_request_persists_and_updates_mirror() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        // ① 合法名：落盘 + 镜像更新（镜像经下一份 View 快照可见）。
        h.requests
            .send(Request::SetTheme {
                theme: "nord".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.theme, ThemeKind::Nord, "镜像应更新，并经快照传出");

        let state_path = h.temp_path("state.toml");
        let raw = std::fs::read_to_string(&state_path).expect("应已写出 state.toml");
        assert!(raw.contains("theme"), "state.toml 应含 theme 键：{raw}");
        let saved = crate::state::StateStore::with_path(state_path.clone()).load();
        assert_eq!(saved.theme.as_deref(), Some("nord"));

        // ② 大小写 / 下划线归一化：落盘的是规范名。
        h.requests
            .send(Request::SetTheme {
                theme: "GRUVBOX_DARK".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.theme, ThemeKind::GruvboxDark);
        let raw = std::fs::read_to_string(&state_path).unwrap();
        assert!(raw.contains("\"gruvbox-dark\""), "落盘应为规范名：{raw}");

        // ③ 非法名：只警告、**不落盘**（文件保持上一次的合法值）。
        h.requests
            .send(Request::SetTheme {
                theme: "no-such-theme".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.theme, ThemeKind::GruvboxDark, "非法名不得改镜像");
        let raw = std::fs::read_to_string(&state_path).unwrap();
        assert!(
            raw.contains("\"gruvbox-dark\""),
            "非法名不得覆写 state.toml：{raw}"
        );

        shutdown(h).await;
    }

    /// 读会话文件首行 meta 的 `title`（测试专用）。
    fn read_meta_title(path: &Path) -> Option<String> {
        let content = std::fs::read_to_string(path).expect("会话文件应存在");
        let first = content.lines().next().expect("应有首行 meta");
        let meta: ys_session::SessionMeta = serde_json::from_str(first).expect("首行应为 meta");
        meta.title
    }

    /// 回合末写进 `meta.title` 的是 **skill 展开之前**的用户原文，不是 `<skill …>` 信封（否则可达 9k 的正文会被当成标题）。
    #[tokio::test]
    async fn title_uses_pre_expansion_user_text() {
        let model = MockModel::new("mock");
        model.push_text("done");
        let mut h = spawn_app_loop_with(Box::new(model), true, Vec::new(), |config, tmp| {
            let root = tmp.join("skills");
            let dir = root.join("git-status");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                "---\nname: git-status\ndescription: 仓库状态\n---\n正文第一行\n正文第二行\n",
            )
            .unwrap();
            let (entries, _diags) = crate::skills::scan(&[root]);
            config.skills = entries;
            assert_eq!(config.skills.len(), 1, "测试前提：恰好扫到一条 skill");
        })
        .await;

        h.requests
            .send(prompt("/git-status 现在改了什么"))
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let path = view.session_path.expect("持久会话应有文件");

        let title = read_meta_title(&path).expect("回合末应写入 title");
        assert_eq!(title, "/git-status 现在改了什么");
        assert!(!title.contains("<skill"), "标题不得含展开信封：{title}");
    }

    /// `/new` 换会话后下一回合写出的 meta 仍为 `thinking_visible = true` —— 展示偏好随进程（T7）。
    #[tokio::test]
    async fn thinking_cache_survives_new_session() {
        let model = MockModel::new("mock");
        model.push_text("a");
        model.push_text("b");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        h.requests
            .send(Request::SetThinking { visible: true })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(prompt("first")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let first_path = view.session_path.clone().expect("持久会话应有文件");
        assert!(
            read_meta_thinking(&first_path),
            "回合末应把 thinking 写进 meta"
        );

        h.requests.send(Request::NewSession).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(prompt("second")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let second_path = view.session_path.clone().expect("持久会话应有文件");
        assert_ne!(first_path, second_path, "应换到新会话");
        assert!(
            read_meta_thinking(&second_path),
            "/new 不得重置 thinking 缓存"
        );
    }

    /// **回合末把 `config.effort` 写进会话 meta**（TUI 路径）。
    #[tokio::test]
    async fn turn_end_persists_effort_to_meta() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop_with(Box::new(model), true, Vec::new(), |config, _tmp| {
            // `/effort` 会重建 model ⇒ factory 必须给出可响应的实例，否则接线器被置空后回合拿不到模型。
            config.set_model_factory(|_| {
                let m = MockModel::new("effort-model");
                m.push_text("done");
                Some(Box::new(m))
            });
        })
        .await;

        h.requests
            .send(Request::SetEffort {
                effort: Some(ys_core::EffortLevel::High),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let path = view.session_path.expect("持久会话应有文件");
        assert_eq!(
            read_meta_effort(&path),
            Some(ys_core::EffortLevel::High),
            "回合末应把当前档位写进 meta"
        );
    }

    /// `SetEffort(XHigh)` → 回合 → `/new` → 回合，新会话 meta 仍为 `Some(XHigh)`。
    #[tokio::test]
    async fn effort_survives_new_session() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop_with(Box::new(model), true, Vec::new(), |config, _tmp| {
            // `/effort` 会重建 model；两回合各需一条响应。
            config.set_model_factory(|_| {
                let m = MockModel::new("effort-model");
                m.push_text("a");
                m.push_text("b");
                Some(Box::new(m))
            });
        })
        .await;

        h.requests
            .send(Request::SetEffort {
                effort: Some(ys_core::EffortLevel::XHigh),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(prompt("first")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let first_path = view.session_path.clone().expect("持久会话应有文件");
        assert_eq!(
            read_meta_effort(&first_path),
            Some(ys_core::EffortLevel::XHigh),
            "回合末应把 effort 写进 meta"
        );

        h.requests.send(Request::NewSession).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(prompt("second")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let second_path = view.session_path.clone().expect("持久会话应有文件");
        assert_ne!(first_path, second_path, "应换到新会话");
        assert_eq!(
            read_meta_effort(&second_path),
            Some(ys_core::EffortLevel::XHigh),
            "/new 不得重置 effort"
        );
    }

    /// **变体覆盖**：13 个变体中本用例发 8 个，其余五个各另有用例（`ListSessions` / `ResumeSession` 需额外前置条件，`Compact` 产出两条输出，`ClearSession` 额外发一条 `SessionCleared`，`SetTheme` 只在主题名非法时警告一条）—— 每个变体都必须被处理并给出出站消息、不得 panic。
    #[tokio::test]
    async fn every_request_variant_is_handled() {
        let model = MockModel::new("mock");
        model.push_text("hi");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;
        let export_path = h.temp_path("exported.jsonl");

        // 下表 6 个恰好一条；`Compact` 两条；`ClearSession` 先 `SessionCleared` 再 `Output`；`ListSessions` / `ResumeSession` 需额外前置条件；`SetTheme` 只在主题名非法时警告一条。
        let cases = vec![
            Request::SetEffort {
                effort: Some(ys_core::EffortLevel::High),
            },
            Request::SetModel {
                model: "gpt-x".into(),
                provider: None,
            },
            Request::Login {
                provider: "custom".into(),
                api_key: "sk-test".into(),
                // `custom` 没有内置 base、harness 也未配 `api_base` ⇒ 在参数校验处直接收束，不触发网络（登录细节由 capabilities 的专门用例覆盖）。
                api_base: None,
            },
            Request::Logout,
            // `/new` 惰性换出的新文件尚未落盘，导出它会（正确地）失败。
            Request::Export {
                path: Some(export_path.clone()),
            },
            Request::NewSession,
            // ⚠️ `Compact`（两条 `Output`）与 `ClearSession`（`[SessionCleared, Output]`）都**不在**这个表里，各由专门用例钉住。
        ];
        assert_eq!(cases.len(), 6, "6 个恰好输出一条 Output 的能力变体");

        // `Prompt` 先跑：会话有内容，`/export` 才有东西可导。
        h.requests.send(prompt("hello")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        // 回合末不再有读数 `Output`；其余仍只有事件。
        assert!(
            !msgs.iter().any(|m| matches!(m, Outbound::Output(_))),
            "回合结束时不得再有读数 `Output`：{msgs:?}"
        );
        assert!(
            msgs.iter().all(|m| matches!(m, Outbound::Event(_))),
            "Prompt 期间只应有事件：{msgs:?}"
        );

        for req in cases {
            let label = format!("{req:?}");
            h.requests.send(req).await.unwrap();
            let mut msgs = collect_until_view(&mut h).await;
            let _ = take_view(&mut msgs);
            match msgs.as_slice() {
                [Outbound::Output(_)] => {}
                other => panic!("{label} 的出站序列应恰为 [Output]：{other:?}"),
            }
        }

        assert!(
            export_path.exists(),
            "/export 应真的把会话文件复制到目标：{}",
            export_path.display()
        );

        // `SetThinking` 无输出：出站序列恰为 `[View]`。
        h.requests
            .send(Request::SetThinking { visible: true })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert!(msgs.is_empty(), "SetThinking 不应产出 Output：{msgs:?}");
    }

    /// **空闲 `/compact` 产出两条 `Output`：先「正在压缩」，再收场行** —— 摘要是一次独立模型调用（可能数十秒），`capabilities::compact` 一进去就 `await`、中途没有出站口 ⇒ 攒到最后发就是压缩全程冻住屏幕。
    #[tokio::test]
    async fn compact_emits_an_opening_line_before_the_result() {
        let model = MockModel::new("mock");
        model.push_text("hi");
        // 摘要调用消费这一条（顺序固定：先回合，再压缩）。
        model.push_text("HANDOFF SUMMARY");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        // 构造足够长的正文：估算 token 低于自动触发点（85%）但远超保留预算（窗口的 10%）。
        // 按字面量与窗口无关 —— 窗口小了会让自动触发抢先，故取窗口的 1/8。
        let window = crate::config::DEFAULT_CONTEXT_CAP_TOKENS;
        h.requests
            .send(prompt(&"a".repeat(window / 8)))
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(Request::Compact).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        assert_eq!(msgs.len(), 2, "开始行 + 收场行，恰好两条：{msgs:?}");
        match &msgs[0] {
            Outbound::Output(line) => {
                assert!(
                    line.starts_with("Compacting context (~"),
                    "第一条必须是开始行：{line}"
                );
                assert!(
                    line.contains('~'),
                    "估算值必须带 ~ 前缀，不得暗示精确：{line}"
                );
            }
            other => panic!("第一条应为开始行：{other:?}"),
        }
        match &msgs[1] {
            Outbound::Output(line) => {
                assert!(
                    line.starts_with("Compacted: ~"),
                    "第二条必须是收场行：{line}"
                );
            }
            other => panic!("第二条应为收场行：{other:?}"),
        }
    }

    // ---- /remember（D9 / M9）：直接写、不过模型、不看计数 ---------------------

    /// `/new` 仍是一条可用的会话切换（计数归零的接线由 `ReflectState::reset` 的单测 +
    /// `handle_new_session` 里那一行锁住 —— AppState 不外露，这里只能端到端确认命令本身没坏）。
    #[tokio::test]
    async fn new_session_still_works_after_the_reflect_wiring() {
        let model = MockModel::new("mock");
        model.push_text("好了");
        let mut h = spawn_app_loop_with_memory(Box::new(model)).await;

        // 跑一回合 ⇒ 计数被推进。
        h.requests.send(prompt("随便问一句")).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(Request::NewSession).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Outbound::Output(t) if t.contains("Session cleared"))),
            "{msgs:?}"
        );
    }

    /// M3（端到端）：复盘跑完后，会话 jsonl 里**没有**复盘指令 —— 结果不回灌主会话。
    #[tokio::test]
    async fn reflect_does_not_leak_into_the_session_file() {
        // 10 个用户回合 ⇒ 第 10 个回合末触发复盘（阈值 10）。
        let model = MockModel::new("mock");
        for _ in 0..10 {
            model.push_text("好");
        }
        // 复盘回合那一发：模型只回一句（不调工具 ⇒ 0 条）。
        model.push_text("无需记录");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        let mut saw_reflect = false;
        for _ in 0..10 {
            h.requests.send(prompt("随便问一句")).await.unwrap();
            let msgs = collect_until_view(&mut h).await;
            if msgs
                .iter()
                .any(|m| matches!(m, Outbound::Output(t) if t.contains('⟳')))
            {
                saw_reflect = true;
            }
        }
        assert!(saw_reflect, "前置：10 个回合必须真的触发过一次复盘");

        let dir = h.tmp.join("sessions");
        let mut found_instruction = false;
        for entry in std::fs::read_dir(&dir).expect("应有 sessions 目录") {
            let path = entry.expect("目录项").path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            if body.contains("本轮任务已结束") {
                found_instruction = true;
            }
        }
        assert!(
            !found_instruction,
            "复盘指令不得出现在会话 jsonl 里（结果不回灌主会话）"
        );
    }

    /// M11：计数未到阈时，回合结束**一条 `Outbound::Output` 都不发**（不打扰用户）。
    #[tokio::test]
    async fn a_normal_turn_emits_no_reflect_output() {
        let model = MockModel::new("mock");
        model.push_text("好了");
        let mut h = spawn_app_loop_with_memory(Box::new(model)).await;

        h.requests.send(prompt("随便问一句")).await.unwrap();
        let msgs = collect_until_view(&mut h).await;

        assert!(
            !msgs.iter().any(|m| matches!(m, Outbound::Output(_))),
            "未到阈不得发任何输出：{msgs:?}"
        );
    }

    /// `/remember user <文本>` 直接写进画像 —— 模型队列**空着**（一调就 panic）⇒ 证明不过模型。
    #[tokio::test]
    async fn slash_remember_writes_profile_without_calling_the_model() {
        // 模型队列故意空着：若真起了回合，`MockModel` 会 panic。
        let mut h = spawn_app_loop_with_memory(Box::new(MockModel::new("mock"))).await;

        h.requests
            .send(Request::Remember {
                scope: "user".to_string(),
                text: "回复先给结论".to_string(),
            })
            .await
            .unwrap();

        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let text: String = msgs
            .iter()
            .filter_map(|m| match m {
                Outbound::Output(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("已记下"), "应回一句「已记下」：{text}");
    }

    /// 同一句重说一次 ⇒ 给「已经记下了」，而不是让它去 `revise` 一个自己看不见的 id。
    #[tokio::test]
    async fn slash_remember_twice_says_already_recorded() {
        let mut h = spawn_app_loop_with_memory(Box::new(MockModel::new("mock"))).await;
        for round in 0..2 {
            h.requests
                .send(Request::Remember {
                    scope: "user".to_string(),
                    text: "回复先给结论".to_string(),
                })
                .await
                .unwrap();
            let mut step = collect_until_view(&mut h).await;
            let _ = take_view(&mut step);
            if round == 0 {
                continue;
            }
            let text: String = step
                .iter()
                .filter_map(|m| match m {
                    Outbound::Output(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("已经记下"), "重说应说「已经记下」：{text}");
        }
    }

    /// 非法 scope / 空文本一律给一句可读的拒绝文案，不静默。
    #[tokio::test]
    async fn slash_remember_rejects_bad_scope() {
        let mut h = spawn_app_loop_with_memory(Box::new(MockModel::new("mock"))).await;

        h.requests
            .send(Request::Remember {
                scope: "global".to_string(),
                text: "一条".to_string(),
            })
            .await
            .unwrap();

        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        let text: String = msgs
            .iter()
            .filter_map(|m| match m {
                Outbound::Output(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("未知 scope"), "{text}");
        assert!(text.contains("user") && text.contains("project"), "{text}");
    }

    /// 否则用户会看到「正在压缩…」紧跟「Nothing to compact.」这种自相矛盾的输出；构造只能用**一条消息都没有**的新会话（两三条消息就能切出合法摘要段）。
    #[tokio::test]
    async fn compact_that_cannot_run_emits_no_opening_line() {
        // 模型队列**空着**：若真去压，`MockModel` 的 `remove(0)` 会 panic。
        let mut h = spawn_app_loop(Box::new(MockModel::new("mock")), true, Vec::new()).await;

        h.requests.send(Request::Compact).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        assert_eq!(msgs.len(), 1, "压不了时只应有收场提示：{msgs:?}");
        match &msgs[0] {
            Outbound::Output(line) => {
                assert!(line.starts_with("Nothing to compact."), "{line}");
                assert!(!line.contains("Compacting"), "不得先说「正在压缩」：{line}");
            }
            other => panic!("应为收场提示：{other:?}"),
        }
    }

    /// harness 未接真端点 ⇒ `fetch_models` 必然失败、正好走到回落分支：不用凭证/目录也能登录成功；起始模型取种子第一条；目录进缓存 ⇒ 同一次刷新的 `View` 里立刻有候选。
    #[tokio::test]
    async fn login_with_seed_catalog_skips_network_and_fills_candidates() {
        let mut h = spawn_app_loop(Box::new(MockModel::new("mock")), false, Vec::new()).await;

        let started = Instant::now();
        h.requests
            .send(Request::Login {
                provider: "glm".into(),
                api_key: "sk-glm".into(),
                // 不传 base：用该 provider 的内置 base（种子就按这个 base 预热）。
                api_base: None,
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let _ = started.elapsed();

        // 目录拉不到 ⇒ 回落种子；本次登录仍要能定出模型，而不是停在「只存凭证」。
        let [Outbound::Output(text)] = msgs.as_slice() else {
            panic!("登录应恰为 [Output] + View：{msgs:?}");
        };
        assert!(
            text.contains("Logged in to glm (glm-5.3)"),
            "起始模型取种子第一条：{text}"
        );
        assert_eq!(view.provider.as_deref(), Some("glm"));
        // ⇒ `login` 无法重建 model，接线器仍持有启动时那个 mock；快照中的 `model` 只反映接线器（实际在跑的），故不断言它。
        assert_eq!(view.logged_in_providers, vec!["glm".to_string()]);
        // 目录进了缓存 ⇒ 同一次刷新的 `View` 里就有两条候选（不需要重启、不需要拉取）。
        for id in ["glm-5.3", "glm-5.3-flash"] {
            assert!(
                view.available_models.iter().any(|c| c.model == id),
                "登录后候选应含种子模型 {id}：{:?}",
                view.available_models
            );
        }
    }

    /// `None` 清除回未设置（配置 → 视图的透传断掉会让第一条断言变红）。
    #[tokio::test]
    async fn set_effort_updates_view() {
        let mut h = spawn_app_loop(Box::new(MockModel::new("mock")), false, Vec::new()).await;

        h.requests
            .send(Request::SetEffort {
                effort: Some(ys_core::EffortLevel::XHigh),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert!(matches!(msgs.as_slice(), [Outbound::Output(_)]), "{msgs:?}");
        assert_eq!(view.effort, Some(ys_core::EffortLevel::XHigh));

        h.requests
            .send(Request::SetEffort { effort: None })
            .await
            .unwrap();
        let view = take_view(&mut collect_until_view(&mut h).await);
        assert_eq!(
            view.effort,
            Some(ys_core::EffortLevel::High),
            "None 清除会话覆盖后应回落到配置默认 high"
        );
    }

    /// 7. **UI 退出**：drop `request_tx` → app 循环在超时内**正常返回**（不挂起）。
    #[tokio::test]
    async fn dropping_request_sender_shuts_loop_down() {
        let model = MockModel::new("mock");
        model.push_text("bye");
        let mut h = spawn_with_mock(model).await;
        h.requests.send(prompt("hi")).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        // 拆包，好把发送端 drop 掉（`Harness` 故意没有 `Drop`）。
        let Harness {
            requests,
            boundaries,
            models: _,
            outbound,
            mut handle,
            session_path: _,
            worktree: _,
            tmp,
            backgrounds: _,
            todo: _,
        } = h;
        drop(requests);
        drop(boundaries);
        drop(outbound);

        let joined = tokio::time::timeout(TIMEOUT, &mut handle)
            .await
            .expect("请求信关闭后 app 循环应立即收摊（不得挂起）")
            .expect("app 循环任务不应 panic");
        assert!(joined.is_ok(), "正常收摊应为 Ok：{joined:?}");
        drop(tmp);
    }

    /// **窗口必须每回合刷新**（U6b）：观测手段是**自动压缩** —— 唯一可观测的后果；窗口压到 8000（触发点 2880）后，养到 ≈7000 token 的第 2 个回合**必须**发 `ContextCompacted`。
    #[tokio::test]
    async fn prompt_refreshes_context_window_each_turn() {
        let model = MockModel::new("mock");
        model.push_text("a".repeat(28_000)); // 回合 1 的回复：≈7000 token 的历史
        model.push_text("SUMMARY"); // 回合 2：压缩的摘要调用
        model.push_text("done"); // 回合 2：正式回复

        let mut h = spawn_app_loop_with(Box::new(model), false, Vec::new(), |config, tmp| {
            let path = tmp.join("config.toml");
            std::fs::write(&path, "[context_window]\nharness-model = 8000\n").unwrap();
            config.model = "harness-model".into();
            config.load_user_config(&path);
        })
        .await;

        // 回合 1：Step 4b 时 session 还只有本轮 user 消息（估算 0 token）⇒ 不压缩。
        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert!(
            !events_of(&msgs)
                .iter()
                .any(|e| matches!(e.event, AgentEvent::ContextCompacted { .. })),
            "第 1 回合的 session 还太小，不该压缩：{msgs:?}"
        );

        // 回合 2：窗口若已刷新为 8000 ⇒ 7000 > 2880 ⇒ 必须压缩；仍是默认 128_000（触发点 108_800）就不会压缩。
        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert!(
            events_of(&msgs)
                .iter()
                .any(|e| matches!(e.event, AgentEvent::ContextCompacted { .. })),
            "回合开头必须按 config 刷新窗口（8000）→ 触发自动压缩：{msgs:?}"
        );
    }

    /// **回合中的 `/compact` 在回合内执行**：`Compact` 走**边界信道**（轮边界）而不是请求信道（只在回合之间消费）—— 走后者会排到本回合结束之后。
    #[tokio::test]
    async fn compact_in_flight_runs_within_the_turn() {
        let model = MockModel::new("mock");
        // 回合 1：把历史养到远超触发点。
        model.push_text("a".repeat(28_000)); // ≈7000 token
        // 回合 2：摘要 + 正式回复；本用例窗口足够大、不自动触发 ⇒ 只有手动压缩一次。
        model.push_text("SUMMARY");
        model.push_text("done");

        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert!(
            !has_compaction(&msgs),
            "回合 1 太小（默认窗口 128k，触发点 108k），不该压缩：{msgs:?}"
        );

        // 回合 2 进行中投 Compact —— 边界信道，下一轮边界执行。
        h.requests.send(prompt("hi")).await.unwrap();
        h.boundaries.send(Boundary::Compact).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        assert!(
            has_compaction(&msgs),
            "回合中的 Compact 必须在本回合内执行（轮边界），不得排到回合之后：{msgs:?}"
        );
    }

    /// 出站序列里出现了自动压缩吗 —— `context_window` 唯一的可观测后果。
    fn has_compaction(msgs: &[Outbound<CodingView>]) -> bool {
        events_of(msgs)
            .iter()
            .any(|e| matches!(e.event, AgentEvent::ContextCompacted { .. }))
    }

    /// **窗口要每回合重算，不是只在第一回合设一次**：运行中换到窗口差 16 倍的另一个 model（回合 1 宽窗口不压缩、`SetModel` 换窄后回合 2 必须压缩）；断言**刻意双向**，只断后半截的话「永远压缩」的实现也能蒙混；同时钉住换模型后立刻取到的快照（effective 与 declared 都必须来自新模型）。
    #[tokio::test]
    async fn context_window_is_recomputed_after_model_switch() {
        let model = MockModel::new("mock");
        model.push_text("a".repeat(28_000)); // 回合 1 的回复：≈7000 token 的历史

        let mut h = spawn_app_loop_with(Box::new(model), false, Vec::new(), |config, tmp| {
            let path = tmp.join("config.toml");
            std::fs::write(
                &path,
                "[context_window]\nharness-wide = 128000\nharness-narrow = 8000\n",
            )
            .unwrap();
            config.model = "harness-wide".into();
            config.load_user_config(&path);
            // 换 model 时 `build_model()` 重建的后端：给回合 2 备好「摘要 + 正式回复」。
            config.set_model_factory(|_| {
                let m = MockModel::new("mock-narrow");
                m.push_text("SUMMARY");
                m.push_text("done");
                Some(Box::new(m))
            });
        })
        .await;

        // 回合 1：窗口 128_000，会话里只有本轮 user 消息 ⇒ 不压缩。
        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert!(
            !has_compaction(&msgs),
            "回合 1 的窗口是 128_000，≈0 token 的会话不该压缩：{msgs:?}"
        );

        // 运行中换到窗口小 16 倍的 model —— 设计意图里的核心场景。
        h.requests
            .send(Request::SetModel {
                model: "harness-narrow".into(),
                provider: None,
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);

        // **快照也必须是新模型的窗口**（`/status` 与 `/model` 同源）：agent 的窗口要到下一回合开头才刷新，取 `agent.context_window()` 会得到 effective > declared 却标 `(capped)`。
        assert_eq!(
            view.context_window,
            Some(8_000),
            "SetModel 后快照的 effective 窗口必须取自新模型（不得停留在上一回合的 128k）"
        );
        assert_eq!(
            view.context_window_declared,
            Some(8_000),
            "声明窗口同样应取自新模型"
        );
        assert!(
            view.context_window.unwrap() <= view.context_window_declared.unwrap(),
            "effective 不得大于 declared（否则 /status 显示自相矛盾的 capped）：{:?} / {:?}",
            view.context_window,
            view.context_window_declared
        );

        // 回合 2：窗口若**每回合**重算 ⇒ 8000（触发点 2880）⇒ 必须压缩；只设过一次则仍是 128_000（触发点 108_800）⇒ 不压缩。
        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert!(
            has_compaction(&msgs),
            "换 model 后回合 2 必须按新窗口（8000）重算 → 触发自动压缩：{msgs:?}"
        );
    }

    /// **空闲期丢弃残留边界消息**：循环开跑前就躺在边界信道里的 `Abort` 不得取消第一个回合；靠 gate 卡住第 1 次 `complete` 让 `turn` 首次 poll 必然 `Pending` ⇒ `select!` **必定**在同一趟 poll 评估 `boundary_rx`，不再赌调度顺序。
    #[tokio::test]
    async fn stale_abort_queued_before_first_turn_is_discarded() {
        let (model, mut probe) = probe_model(ProbePlan::ToolCallThenFinal);
        let mut h = spawn_app_loop(Box::new(model), false, vec![Boundary::Abort]).await;

        h.requests.send(prompt("hi")).await.unwrap();

        // 等第 1 次 model 调用开始，然后放行；**等不到也无妨** —— 残留 Abort 若在回合入口就被命中，model 永不被调用，照样放行（多余 permit 无害）。
        let _ = tokio::time::timeout(ENTRY_WAIT, probe.wait_entered(1)).await;
        probe.release();

        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        assert_eq!(
            stop_reasons(&events_of(&msgs)),
            vec![StopReason::Completed],
            "残留的 Abort 不该影响本回合：{msgs:?}"
        );
    }

    // ─────────────────── `/skill-name` 展开（T12，唯一接线点） ───────────────────

    /// **命中 `/<已知 skill>` ⇒ 正文进上下文**：首轮 `ModelRequest` 的 user 消息须含 SKILL.md 正文（`<skill …>` 信封）且**不含 frontmatter**；这条同时钉住**位置** —— 展开必须在 `turns += 1` / `run_turn` **之前**。
    #[tokio::test]
    async fn prompt_with_known_skill_is_expanded_into_the_turn_input() {
        let (model, mut probe) = probe_model(ProbePlan::ToolCallThenFinal);
        let mut h = spawn_app_loop_with(Box::new(model), false, Vec::new(), |config, tmp| {
            let root = tmp.join("skills");
            let dir = root.join("git-status");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                "---\nname: git-status\ndescription: 仓库状态\n---\n正文第一行\n正文第二行\n",
            )
            .unwrap();
            config.load_skills(&[root]);
            assert_eq!(config.skills.len(), 1, "测试前提：恰好扫到一条 skill");
        })
        .await;

        h.requests
            .send(prompt("/git-status 现在改了什么"))
            .await
            .unwrap();
        probe.wait_entered(1).await;
        probe.release();

        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let requests = probe.requests();
        assert!(!requests.is_empty(), "应至少有一次 model 调用");
        let first = &requests[0];
        assert!(
            has_text(first, "<skill name=\"git-status\""),
            "首轮请求必须已带上 skill 信封：{first:?}"
        );
        assert!(has_text(first, "正文第一行"), "{first:?}");
        assert!(has_text(first, "正文第二行"), "{first:?}");
        assert!(
            has_text(first, "现在改了什么"),
            "`/name` 之后的参数必须原样保留在尾部：{first:?}"
        );
        assert!(
            !has_text(first, "description:"),
            "正文已剥掉 frontmatter（`load_body` 的契约）：{first:?}"
        );
    }

    /// **负例逐字节不变**：非 skill 文本、未知命令、`/` 不在首位、无 skill 配置、首块不是文本 —— 五种情形下消息**一字不改**。
    #[test]
    fn non_skill_text_is_passed_through_verbatim() {
        use crate::skills::{Scope, SkillEntry};

        let root = temp_dir_for("expand");
        let dir = root.join("git-status");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\ndescription: 状态\n---\n正文\n").unwrap();
        let (skills, _) = crate::skills::scan(std::slice::from_ref(&root));
        assert_eq!(skills.len(), 1);

        for text in [
            "普通消息",
            "看看 /git-status 怎么用", // `/` 不在首位
            "/unknown-skill 参数",     // 不命中
            "git-status",              // 无前导 `/`
            "/",                       // 光一个斜杠
        ] {
            let msg = user_message(text);
            assert_eq!(
                expand_skill_invocation(msg.clone(), &skills, None),
                msg,
                "非 skill 调用必须逐字节不变：{text:?}"
            );
        }

        // 有 skill 表但**没有任何 skill**（启动期扫描为空）⇒ 同样不变。
        let msg = user_message("/git-status");
        assert_eq!(expand_skill_invocation(msg.clone(), &[], None), msg);

        // 首块不是 `Text` ⇒ 不展开（只认纯文本首块的 `/` 命名空间）。
        let tool_first = Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: ToolCallId("c1".into()),
                content: "/git-status".into(),
                is_error: false,
            }],
        };
        assert_eq!(
            expand_skill_invocation(tool_first.clone(), &skills, None),
            tool_first
        );

        // `user-invocable: false` 的 skill：`/` 不认（`expand_invocation` 的契约）。
        let model_only = SkillEntry {
            command: "model-only".into(),
            label: "model-only".into(),
            description: "只给模型".into(),
            path: root.join("model-only/SKILL.md"),
            scope: Scope::User,
            model_visible: true,
            user_invocable: false,
        };
        let msg = user_message("/model-only");
        assert_eq!(
            expand_skill_invocation(msg.clone(), &[model_only], None),
            msg
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **`Role::Harness` 的消息不展开**且角色不得被改写成 `User`：展开路径会重建 `Role::User` 消息 ⇒ 后台结果会被当成用户发言（落盘 / 回放 / 统计全部说错来源）。
    #[test]
    fn harness_role_is_not_rewritten_by_skill_expansion() {
        let root = temp_dir_for("expand_harness");
        let dir = root.join("foo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\ndescription: 演示\n---\n正文\n").unwrap();
        let (skills, _) = crate::skills::scan(std::slice::from_ref(&root));
        assert_eq!(skills.len(), 1, "测试前提：恰好扫到一条 skill");
        // 同一个调用形式用 `User` 是会展开的 —— 否则下面的断言分不出「角色门控」与「这个调用本来就没命中」。
        let as_user = user_message("/foo");
        assert_ne!(
            expand_skill_invocation(as_user.clone(), &skills, None),
            as_user,
            "测试前提：`/foo` 在 `Role::User` 下确实会被展开"
        );

        let harness = Message {
            role: Role::Harness,
            content: vec![ContentBlock::Text {
                text: "/foo".to_string(),
            }],
        };
        let out = expand_skill_invocation(harness.clone(), &skills, None);
        assert_eq!(out, harness, "harness 输入必须逐字节原样返回");
        assert_eq!(out.role, Role::Harness, "角色不得被改写成 `User`");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 建一份临时 skill 目录并扫描成表（恰好一条 `demo`）。
    fn demo_skill_table(tag: &str) -> (PathBuf, Vec<crate::skills::SkillEntry>) {
        let root = temp_dir_for(tag);
        let dir = root.join("demo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\ndescription: 演示技能\n---\n正文第一行\n正文第二行\n",
        )
        .unwrap();
        let (skills, _) = crate::skills::scan(std::slice::from_ref(&root));
        assert_eq!(skills.len(), 1, "测试前提：恰好扫到一条 skill");
        (root, skills)
    }

    /// **展开只换首个 `Text` 块，图片块原位保留**：重建消息会**静默消失**图片（无编译错误、无运行时告警）。
    #[test]
    fn skill_expansion_keeps_image_block() {
        let (root, skills) = demo_skill_table("expand_image");
        let image = ContentBlock::Image {
            path: "/tmp/shot.png".into(),
            detail: Some(ys_core::ImageDetail::High),
        };
        let msg = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "/demo 帮我看看".into(),
                },
                image.clone(),
            ],
        };

        let out = expand_skill_invocation(msg, &skills, None);
        assert_eq!(out.role, Role::User, "展开后仍是用户发言");
        assert_eq!(out.content.len(), 2, "块数不得变化：{:?}", out.content);
        match &out.content[0] {
            ContentBlock::Text { text } => {
                assert!(
                    text.contains("<skill name=\"demo\""),
                    "首块应为展开信封：{text}"
                );
                assert!(text.contains("正文第一行"), "信封里要有 skill 正文：{text}");
                assert!(text.contains("帮我看看"), "参数要在信封尾部：{text}");
            }
            other => panic!("首位应仍是 `Text` 块，实为 {other:?}"),
        }
        assert_eq!(out.content[1], image, "图片块必须逐字段原样保留");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **不回归**：不命中的普通消息逐字段不变（既不套信封、也不动块结构）。
    #[test]
    fn plain_message_is_untouched_by_expansion() {
        let (root, skills) = demo_skill_table("expand_plain");
        let msg = user_message("普通消息，不是命令");
        let out = expand_skill_invocation(msg.clone(), &skills, None);
        assert_eq!(out, msg, "不命中的消息必须逐字段不变");
        assert_eq!(out.content.len(), 1, "块数不得变化");

        // 未知命令同样不变。
        let unknown = user_message("/nope 参数");
        assert_eq!(
            expand_skill_invocation(unknown.clone(), &skills, None),
            unknown
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **多块保序**：`[Text(/demo), Image, Text(尾巴)]` ⇒ 只有首个 `Text` 被替换，图片与第二个 `Text` 仍在各自下标上（不得被吞、不得被前移）。
    #[test]
    fn skill_expansion_preserves_block_order() {
        let (root, skills) = demo_skill_table("expand_order");
        let image = ContentBlock::Image {
            path: "/tmp/a.png".into(),
            detail: None,
        };
        let tail = ContentBlock::Text {
            text: "尾巴".into(),
        };
        let msg = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "/demo".into(),
                },
                image.clone(),
                tail.clone(),
            ],
        };

        let out = expand_skill_invocation(msg, &skills, None);
        assert_eq!(out.content.len(), 3, "块数不得变化：{:?}", out.content);
        match &out.content[0] {
            ContentBlock::Text { text } => {
                assert!(
                    text.contains("<skill name=\"demo\""),
                    "首块应为展开信封：{text}"
                )
            }
            other => panic!("首位应仍是 `Text` 块，实为 {other:?}"),
        }
        assert_eq!(out.content[1], image, "图片必须留在下标 1");
        assert_eq!(
            out.content[2], tail,
            "第二个 `Text` 必须原样留在下标 2（不得被替换成展开结果）"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **首块非 `Text` ⇒ 整条不展开**：`/name` 只在「用户敲的第一段是命令」时成立，放宽到任意位置会把正文中途出现的 `/foo` 也当命令解析。
    #[test]
    fn non_text_first_block_is_not_expanded() {
        let (root, skills) = demo_skill_table("expand_nontext");
        // 前置：同样的调用在纯文本下确实会展开，否则本用例分不出「首块门控」与「这个命令本来就没命中」。
        assert_ne!(
            expand_skill_invocation(user_message("/demo"), &skills, None),
            user_message("/demo"),
            "测试前提：纯文本 `/demo` 会展开"
        );

        let image_first = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Image {
                    path: "/tmp/first.png".into(),
                    detail: Some(ys_core::ImageDetail::Low),
                },
                ContentBlock::Text {
                    text: "/demo".into(),
                },
            ],
        };
        let out = expand_skill_invocation(image_first.clone(), &skills, None);
        assert_eq!(out, image_first, "首块非 `Text` ⇒ 整条逐字段不变");
        assert!(
            matches!(out.content.first(), Some(ContentBlock::Image { .. })),
            "图片仍在首位：{:?}",
            out.content
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // ────────── wall-clock 预算 + §4.9 可观测性（ADR-0027 决策 6） ──────────

    /// **预算时长来自 config、到点即中止**：临时 `config.toml` 写 `max_turn_duration_secs = 1`；探针 + gate 让回合主动停留 > 1s，计时器得以在回合**进行中**到点（先发 `budget exhausted` 的 `Output`，再 push `Abort`）。
    #[tokio::test]
    async fn wall_clock_budget_exhaustion_aborts_turn_with_output() {
        let (model, mut probe) = probe_model(ProbePlan::AlwaysToolCall);
        let mut h = spawn_app_loop_with(Box::new(model), false, Vec::new(), |config, tmp| {
            let path = tmp.join("config.toml");
            std::fs::write(&path, "max_turn_duration_secs = 1\n").unwrap();
            config.load_user_config(&path);
            assert_eq!(
                config.max_turn_duration(),
                Duration::from_secs(1),
                "测试前提：预算时长来自 config.toml"
            );
        })
        .await;

        h.requests.send(prompt("hi")).await.unwrap();
        probe.wait_entered(1).await; // 回合此刻卡在第 1 次 model 调用上

        // 等预算到点：app 应在回合**仍进行中**发说明行（证明计时器与回合并发）；**有界等待**，收不到也**不 panic**，落到底部断言统一报红。
        let mut msgs = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let m = h.outbound.recv().await.expect("app 循环不应提前收摊");
                let hit = matches!(&m, Outbound::Output(t) if t.contains("budget exhausted"));
                msgs.push(m);
                if hit {
                    break;
                }
            }
        })
        .await;
        // 让 app 任务把 `Abort` push 进本回合边界源，再放行被 gate 卡住的调用。
        probe.let_app_task_pump().await;
        probe.release();
        msgs.extend(collect_until_view(&mut h).await);
        let _ = take_view(&mut msgs);

        assert_eq!(
            msgs.iter()
                .filter(|m| matches!(m, Outbound::Output(t) if t.contains("budget exhausted")))
                .count(),
            1,
            "预算到点应**恰有一条**说明行：{msgs:?}"
        );
        // 钉住说明行里的**时长值** = `config.max_turn_duration().as_secs()`（此处 1s）—— 写死成另一个「足够短但错误」的值也会在本条断言变红。
        let budget_line = msgs
            .iter()
            .find_map(|m| match m {
                Outbound::Output(t) if t.contains("budget exhausted") => Some(t.as_str()),
                _ => None,
            })
            .expect("应有一条 budget exhausted 说明行");
        assert!(
            budget_line.contains("of 1s"),
            "说明行须含配置的时长值 1s（来自 config.max_turn_duration()）：{budget_line:?}"
        );
        assert_eq!(
            stop_reasons(&events_of(&msgs)),
            vec![StopReason::Cancelled],
            "预算耗尽应以 Cancelled 收场：{msgs:?}"
        );
    }

    /// harness 的 `Config`（`Config::blank()` 不读盘也不读 env）；`env_prelocked = true` 表示调用方已持有这把不可重入的锁 ⇒ 直接取用。
    fn harness_config(
        tmp: &TempDir,
        worktree: Option<&WorktreeBinding>,
        env_prelocked: bool,
        tweak: impl FnOnce(&mut Config, &PathBuf),
    ) -> Config {
        let mut config = if env_prelocked {
            Config::blank()
        } else {
            let _guard = crate::test_env::env_lock();
            Config::blank()
        };
        config.registry.set_auth_override(tmp.join("config.toml"));
        config.api_base = None;
        config.api_key = None;
        config.provider = None;
        // 与生产侧同规：绑定到树时启动 cwd 就是树根；否则是共享工作区（`Config::blank()` 取 `current_dir()`，此处以临时目录顶替）。
        config.cwd = worktree
            .map(|b| b.path.clone())
            .unwrap_or_else(|| tmp.0.clone());
        tweak(&mut config, &tmp.0);
        config
    }

    /// 后台命令上下文（注册表 + 会话槽），并把会话槽同步进接线器。
    fn attach_harness_backgrounds(
        wiring: &mut Wiring,
        tmp: &TempDir,
    ) -> (
        Arc<BackgroundTasks>,
        ys_tools_basic::SessionSlot,
        crate::backgrounds::BackgroundContext,
    ) {
        let tasks = Arc::new(BackgroundTasks::new(
            tmp.join("bg-root"),
            ys_tools_basic::BgLimits::default(),
        ));
        // 完成正文的渲染回调：生产侧由 `main` 装载，未装载则清扫不投递。
        tasks.set_completion_renderer(ys_tools_basic::render_completion);
        let slot = ys_tools_basic::SessionSlot::new("pending");
        let context = crate::backgrounds::BackgroundContext::new(Arc::clone(&tasks), slot.clone());
        wiring.attach_session_slot(context.session().clone());
        (tasks, slot, context)
    }

    /// 两条路径都必须持锁（都读环境变量）；**诊断输出的落点不看调用方环境** —— 写时再 `getenv` 会把本用例的读数行落进开发机或别的用例的目录。
    fn open_harness_debug(
        config: &mut Config,
        wiring: &Wiring,
        tmp: &TempDir,
        debug_flag: bool,
        env_prelocked: bool,
    ) -> Option<DebugSink> {
        let log_path = if env_prelocked && debug_flag {
            crate::logging::log_dir().map(|dir| dir.join("yushan.log"))
        } else {
            Some(tmp.0.join("yushan.log"))
        };
        config.set_log_path(log_path);
        let harness_log_dir = crate::logging::LogDir {
            path: tmp.0.clone(),
            source: crate::logging::LogDirSource::Override,
        };
        if env_prelocked {
            let log_dir = if debug_flag {
                // debug 开 = 调用方已用日志槽占住目录：沿用（与文本行同处）。
                crate::logging::resolve_log_dir()
            } else {
                Some(harness_log_dir)
            };
            crate::debug_log::open_enabled(debug_flag, wiring.session_path(), log_dir.as_ref())
        } else {
            debug_assert!(!debug_flag, "debug-on 用例必须自行隔离日志槽");
            let _guard = crate::test_env::env_lock();
            let _cfg =
                crate::debug_log::DebugConfigGuard::set(false, crate::debug_log::ArgsMode::Head);
            crate::debug_log::open_enabled(false, wiring.session_path(), Some(&harness_log_dir))
        }
    }

    /// harness 的装配工厂：只扫自己的 skill 根，绝不碰真实 `~/.yushan`。
    fn harness_factory(
        tmp: &TempDir,
        todo: Arc<ys_tools_todo::TodoStore>,
        memory: Option<Vec<ys_tools_memory::MemoryEntry>>,
        roles: Vec<crate::roles::RoleDef>,
    ) -> crate::assembly::AgentFactory {
        // 与生产侧 `scan_startup` 同源播种；测试只扫自己的项目根，不碰真实 `~/.yushan/skills`。
        let roots = vec![tmp.join(".yushan").join("skills")];
        let (entries, _) = crate::skills::scan(&roots);
        let catalogue = crate::skills::catalogue(entries, crate::skills::Budget::default());
        let factory = crate::assembly::AgentFactory::new(
            WebConfig::offline(FetchedDir::Temp(tmp.join("fetched"))),
            catalogue,
            ys_component::RunLimits::default(),
            Duration::from_secs(30),
            Arc::new(crate::subagent::SubagentsDir::at(
                tmp.join("subagents"),
                false,
            )),
            todo,
            {
                // 纯内存 store：真实路径为空 ⇒ 不读盘；条目经 `add` 直接进镜像。
                memory.as_ref().map(|entries| {
                    let store = ys_tools_memory::MemoryStore::open(&[]);
                    for entry in entries.iter() {
                        store
                            .add(&entry.id, &entry.text, entry.source.as_deref())
                            .expect("纯内存 store 的 add 不会失败");
                    }
                    store
                })
            },
            Arc::new(roles),
            32,
        );
        factory.with_skill_roots_override(|cwd| vec![cwd.join(".yushan").join("skills")])
    }

    /// 派发后台子 agent 的 harness（三处用例共用）；`child_prompt` 是子 agent 的 system prompt，模型用它区分父 / 子调用。
    async fn spawn_with_async_subagent(model: Box<dyn Model>, child_prompt: &str) -> Harness {
        let results = Arc::new(crate::subagent::PendingResults::default());
        spawn_app_loop_full(
            model,
            false,
            Vec::new(),
            |_, _| {},
            |b| b.tools(vec![
                Box::new(crate::subagent::SubagentAsyncTool::new()),
                Box::new(crate::subagent::SubagentAwaitTool::new(Arc::clone(&results))),
            ]),
            |tmp| {
                Some(
                    crate::subagent::SubagentSetup::shared(
                        child_prompt.to_string(),
                        ys_component::RunLimits::new(3),
                        Duration::from_secs(30),
                        tmp.to_path_buf(),
                        WebConfig::offline(FetchedDir::Temp(tmp.join("fetched"))),
                        Arc::new(crate::subagent::SubagentsDir::at(
                            tmp.join("subagents"),
                            false,
                        )),
                        Arc::clone(&results),
                        Arc::new(crate::subagent::LiveSubagents::default()),
                    )
                    .with_session(ys_tool::SessionSlot::new(format!(
                        "ephemeral-{}",
                        std::process::id()
                    ))),
                )
            },
            None,
            false,
            false,
            true,
            None,
            Vec::new(),
        )
        .await
    }

    /// 子 agent 在**回合内**完成时，结果必须在**本回合**就送达（不能白等一个回合）：钉的是「落点绑定」这一半 —— 本回合没绑定落点，结果只能留表等下回合补投。
    #[tokio::test]
    async fn async_subagent_result_delivered_within_the_same_turn() {
        const CHILD_PROMPT: &str = "你是子 agent";
        const CHILD_OUTPUT: &str = "CHILD-SAME-TURN";

        struct Inner {
            parent_calls: AtomicU32,
            requests: Mutex<Vec<ModelRequest>>,
        }
        struct SameTurnModel(Arc<Inner>);

        #[async_trait::async_trait]
        impl Model for SameTurnModel {
            fn model_id(&self) -> &str {
                "same-turn"
            }

            async fn complete(
                &self,
                request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                // 子 agent **立刻**返回 ⇒ 结果在父回合还活着时就已就绪。
                if request.system.as_deref() == Some(CHILD_PROMPT) {
                    return Ok(text_response(CHILD_OUTPUT));
                }
                self.0.requests.lock().unwrap().push(request);
                let n = self.0.parent_calls.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    Ok(ModelResponse {
                        message: Message {
                            role: Role::Assistant,
                            content: vec![ContentBlock::ToolUse {
                                id: ToolCallId("call-1".into()),
                                name: "subagent_async".into(),
                                arguments: serde_json::json!({
                                    "description": "快活",
                                    "prompt": "干快活",
                                }),
                            }],
                        },
                        usage: Usage::default(),
                        finish_reason: FinishReason::ToolCalls,
                    })
                } else if n < 6 {
                    // 父继续做自己的事：给子 agent 足够时间在同一回合内完成。
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Ok(ModelResponse {
                        message: Message {
                            role: Role::Assistant,
                            content: vec![ContentBlock::ToolUse {
                                id: ToolCallId(format!("call-{n}")),
                                name: "no_such_tool".into(),
                                arguments: serde_json::Value::Null,
                            }],
                        },
                        usage: Usage::default(),
                        finish_reason: FinishReason::ToolCalls,
                    })
                } else {
                    Ok(text_response("parent done"))
                }
            }
        }

        let inner = Arc::new(Inner {
            parent_calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h =
            spawn_with_async_subagent(Box::new(SameTurnModel(Arc::clone(&inner))), CHILD_PROMPT)
                .await;

        // **只跑一个回合** —— 结果必须在这一个回合内进会话。
        h.requests.send(prompt("hi")).await.unwrap();
        // 收到**回合终局之后**的那份整快照：首个回合内就会推侧栏，碰到的第一条 `View` 不再是回合末那一份。
        let mut msgs = collect_until_turn_end_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let requests = inner.requests.lock().unwrap().clone();
        assert!(
            requests.iter().any(|r| has_text(r, CHILD_OUTPUT)),
            "子 agent 在回合内完成时，结果必须在**本回合**的后续轮次送达 \
             （否则白等一整个回合）；请求数 = {}",
            requests.len()
        );
        // 并且确实经 `DeferredResult` 事件（而非伪装成用户消息）。
        let deferred = events_of(&msgs)
            .iter()
            .filter(|e| matches!(e.event, AgentEvent::DeferredResult { .. }))
            .count();
        assert_eq!(deferred, 1, "应恰好一条 DeferredResult 事件");
    }

    const AWAIT_CHILD_PROMPT: &str = "你是慢子 agent";
    const AWAIT_CHILD_OUTPUT: &str = "CHILD-AWAIT-OUTPUT";

    struct AwaitInner {
        parent_calls: AtomicU32,
        child_calls: AtomicU32,
        requests: Mutex<Vec<ModelRequest>>,
        release: tokio::sync::Notify,
        child_started: tokio::sync::Notify,
    }
    struct AwaitModel(Arc<AwaitInner>);

    #[async_trait::async_trait]
    impl Model for AwaitModel {
        fn model_id(&self) -> &str {
            "await-parent"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            if request.system.as_deref() == Some(AWAIT_CHILD_PROMPT) {
                self.0.child_calls.fetch_add(1, Ordering::Relaxed);
                self.0.child_started.notify_one();
                self.0.release.notified().await;
                return Ok(text_response(AWAIT_CHILD_OUTPUT));
            }
            self.0.requests.lock().unwrap().push(request);
            let n = self.0.parent_calls.fetch_add(1, Ordering::Relaxed);
            if n == 0 {
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ToolCallId("call-1".into()),
                            name: "subagent_async".into(),
                            arguments: serde_json::json!({
                                "description": "慢活",
                                "prompt": "干慢活",
                            }),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ToolCalls,
                })
            } else if n == 1 {
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ToolCallId("call-2".into()),
                            name: "subagent_await".into(),
                            arguments: serde_json::json!({}),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ToolCalls,
                })
            } else {
                Ok(text_response("parent resumed"))
            }
        }
    }


    /// `subagent_await` 后本回合立即收场、追问链暂停，直到同会话所有句柄核销才自动起新回合。
    #[tokio::test]
    async fn await_ends_turn_and_parks_follow_up_until_all_handles_return() {
        let inner = Arc::new(AwaitInner {
            parent_calls: AtomicU32::new(0),
            child_calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
            release: tokio::sync::Notify::new(),
            child_started: tokio::sync::Notify::new(),
        });
        let mut h =
            spawn_with_async_subagent(Box::new(AwaitModel(Arc::clone(&inner))), AWAIT_CHILD_PROMPT)
                .await;
        h.requests.send(prompt("hi")).await.unwrap();
        // 子 agent 一进 complete 就停在 release 上；父的 await 回合收场后它仍在跑，park 不被核销。
        tokio::time::timeout(Duration::from_secs(2), inner.child_started.notified())
            .await
            .expect("子 agent 应已启动并阻塞在 release 上");
        let msgs = collect_until_turn_end_view(&mut h).await;
        let events = events_of(&msgs);
        assert!(
            events.iter().any(|e| matches!(
                e.event,
                AgentEvent::ToolResult { ref result, .. } if result.end_turn && result.content.contains("追问链已暂停")
            )),
            "await 结果必须带 end_turn 信号与暂停确认；实际事件：{:?}",
            events.iter().filter(|e| matches!(e.event, AgentEvent::ToolResult { .. })).collect::<Vec<_>>()
        );
        assert!(
            !events.iter().any(|e| matches!(e.event, AgentEvent::AdviceInjected { .. })),
            "park 期间不得注入追问推进句"
        );
        assert_eq!(
            events.iter().filter_map(|e| match e.event { AgentEvent::RoundStarted { round } => Some(round), _ => None }).collect::<Vec<_>>(),
            vec![1, 2],
            "await 结果回喂后本回合立即收场，不得再起第 3 轮"
        );
        // 子 agent 在父回合收场后才完成 ⇒ 结果核销 park 并自动起新回合。
        inner.release.notify_one();
        let resumed = collect_until_turn_end_view(&mut h).await;
        let requests = inner.requests.lock().unwrap().clone();
        assert_eq!(inner.parent_calls.load(Ordering::Relaxed), 3);
        assert!(
            requests.iter().skip(2).any(|r| has_text(r, AWAIT_CHILD_OUTPUT)),
            "句柄全部收场后应自动起新回合并补投子 agent 结果"
        );
        assert!(
            events_of(&resumed).iter().any(|e| matches!(e.event, AgentEvent::DeferredResult { .. })),
            "子结果须经 DeferredResult 进上下文"
        );
    }

    /// 自动回合用例的模型桩：派发一个慢子 agent、子 agent 返回时写下一条未完成项、追问回合再把它做完。
    struct AutoFollowInner {
        store: Arc<OnceLock<Arc<ys_tools_todo::TodoStore>>>,
        parent_calls: AtomicU32,
        requests: Mutex<Vec<ModelRequest>>,
    }

    struct AutoFollowModel(Arc<AutoFollowInner>);

    impl AutoFollowModel {
        /// 写清单：`Completed` ⇒ 清空（链路自然停）。
        fn set_plan(&self, status: ys_tools_todo::TodoStatus) {
            self.0
                .store
                .get()
                .expect("用例必须在起回合前注入清单句柄")
                .apply(vec![ys_tools_todo::TodoItem::new("收尾任务", status)])
                .expect("写清单必然被接受");
        }
    }

    #[async_trait::async_trait]
    impl Model for AutoFollowModel {
        fn model_id(&self) -> &str {
            "auto-follow"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            if request.system.as_deref() == Some(AUTO_FOLLOW_CHILD_PROMPT) {
                // 子 agent 慢于父回合：它返回时父回合已结束 ⇒ 走「自动起回合」那条路径。
                tokio::time::sleep(Duration::from_millis(300)).await;
                self.set_plan(ys_tools_todo::TodoStatus::Pending);
                return Ok(text_response("CHILD-AUTO-OUTPUT"));
            }
            self.0.requests.lock().unwrap().push(request);
            let n = self.0.parent_calls.fetch_add(1, Ordering::Relaxed);
            match n {
                0 => Ok(dispatch_subagent_response()),
                // 首回合收尾：此时清单还空 ⇒ 追问链停（NoPlan）。
                1 => Ok(text_response("first turn done")),
                // 子 agent 自动回合：清单有未完成项 ⇒ 必须继续追问（本用例的断言点）。
                2 => Ok(text_response("auto turn done")),
                // 追问回合把清单收尾，链路自然停。
                _ => {
                    self.set_plan(ys_tools_todo::TodoStatus::Completed);
                    Ok(text_response("follow up done"))
                }
            }
        }
    }

    const AUTO_FOLLOW_CHILD_PROMPT: &str = "你是子 agent";

    /// 派发后台子 agent 的一轮响应。
    fn dispatch_subagent_response() -> ModelResponse {
        ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: ToolCallId("call-1".into()),
                    name: "subagent_async".into(),
                    arguments: serde_json::json!({
                        "description": "慢活",
                        "prompt": "干慢活",
                    }),
                }],
            },
            usage: Usage::default(),
            finish_reason: FinishReason::ToolCalls,
        }
    }

    /// 自动回合（子 agent 返回）结束时清单还有未完成项 ⇒ 追问链必须自己接上一轮，不等用户再开口。
    /// 现场的 `✓ completed` 就是这一形态：回合正常收尾、清单还开着、链路却停了。
    #[tokio::test]
    async fn auto_turn_keeps_follow_up_while_plan_has_open_items() {
        let inner = Arc::new(AutoFollowInner {
            store: Arc::new(OnceLock::new()),
            parent_calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let h = spawn_with_async_subagent(
            Box::new(AutoFollowModel(Arc::clone(&inner))),
            AUTO_FOLLOW_CHILD_PROMPT,
        )
        .await;
        assert!(
            inner.store.set(Arc::clone(&h.todo)).is_ok(),
            "此处只注入一次"
        );
        let mut h = h;
        h.requests.send(prompt("hi")).await.unwrap();
        let _msgs = collect_until_turn_end_view(&mut h).await;

        // 直接看模型被叫了几次：自动回合之后必须还有一次追问回合。
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while inner.parent_calls.load(Ordering::Relaxed) < 4 {
            assert!(
                std::time::Instant::now() < deadline,
                "子 agent 自动回合后必须自己接一轮追问（清单还有未完成项）；实际只调了 {} 次模型",
                inner.parent_calls.load(Ordering::Relaxed)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let requests = inner.requests.lock().unwrap().clone();
        assert!(
            has_text(&requests[3], "未完成") || has_text(&requests[3], "<todo_list"),
            "追问回合的输入必须把未完成清单摆出来：{:?}",
            requests[3].messages.len()
        );
        shutdown(h).await;
    }

    /// **契约已变（ADR-0055）**：钉的是兼底保证「**结果一旦在表里，就不会丢**」（子 agent 是分离任务，回合结束不等于它死）—— 而不是第一版设想的「回合结束后完成」那条时序。
    #[tokio::test]
    async fn async_subagent_result_survives_turn_boundary() {
        /// 子 agent 的 system prompt —— 本用例用它区分父 / 子调用。
        const CHILD_PROMPT: &str = "你是子 agent";
        /// 子 agent 的产出正文 —— 断言只认这个标记。
        const CHILD_OUTPUT: &str = "CHILD-LATE-OUTPUT";

        struct Inner {
            parent_calls: AtomicU32,
            child_calls: AtomicU32,
            requests: Mutex<Vec<ModelRequest>>,
        }
        struct AsyncLateModel(Arc<Inner>);

        #[async_trait::async_trait]
        impl Model for AsyncLateModel {
            fn model_id(&self) -> &str {
                "async-late"
            }

            async fn complete(
                &self,
                request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                // 子 agent：慢于整个父回合 ⇒ 它必定在回合结束之后才完成。
                if request.system.as_deref() == Some(CHILD_PROMPT) {
                    self.0.child_calls.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    return Ok(text_response(CHILD_OUTPUT));
                }
                self.0.requests.lock().unwrap().push(request);
                let n = self.0.parent_calls.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    // 父第 1 轮：派发后台子 agent。
                    Ok(ModelResponse {
                        message: Message {
                            role: Role::Assistant,
                            content: vec![ContentBlock::ToolUse {
                                id: ToolCallId("call-1".into()),
                                name: "subagent_async".into(),
                                arguments: serde_json::json!({
                                    "description": "慢活",
                                    "prompt": "干慢活",
                                }),
                            }],
                        },
                        usage: Usage::default(),
                        finish_reason: FinishReason::ToolCalls,
                    })
                } else {
                    // 父第 2 轮起：立刻收尾（此刻子 agent 还在睡）。
                    Ok(text_response("parent done"))
                }
            }
        }

        let inner = Arc::new(Inner {
            parent_calls: AtomicU32::new(0),
            child_calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h =
            spawn_with_async_subagent(Box::new(AsyncLateModel(Arc::clone(&inner))), CHILD_PROMPT)
                .await;

        // 回合 1：派发后立刻收尾（子 agent 仍在后台跑）。
        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        // 等子 agent 真正跑完（300ms 睡眠 + 余量）—— 此后它的结果必须已在某个**跨回合**的落点上。
        tokio::time::sleep(Duration::from_millis(700)).await;
        // 结果落地会**自动起一个回合**（`Wake::SubagentReturned`）—— 先把它收尾的 `View` 收掉，否则会被误当成下个回合的。
        let mut auto = collect_until_view(&mut h).await;
        let _ = take_view(&mut auto);

        // 回合 2：模型必须能在请求里看到子 agent 的产出。
        h.requests.send(prompt("结果呢")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let requests = inner.requests.lock().unwrap().clone();
        // 区分性事实：子 agent **确实跑了**（不是被取消）。
        assert!(
            inner.child_calls.load(Ordering::Relaxed) >= 1,
            "子 agent 必须在回合结束后仍继续运行（tokio::spawn 分离任务）—— \
             若此处为 0，说明它被取消了，与生产日志（转录在回合结束后 2~6 分钟落盘）矛盾"
        );
        assert!(
            requests.len() >= 3,
            "父回合应至少发生 3 次 model 调用（派发 / 收尾 / 第二回合），实际 {}",
            requests.len()
        );
        let turn2 = requests.last().unwrap();
        assert!(
            has_text(turn2, CHILD_OUTPUT),
            "子 agent 在回合结束后完成时，结果必须进入下一回合的 ModelRequest \
             （否则「自动送达」失效，模型只会反复说「还在跑」）。\
             第二回合请求里没有 {CHILD_OUTPUT}；消息数 = {}",
            turn2.messages.len()
        );
    }

    /// 生产侧 `resolve_limits` 把 `config.max_rounds()`（app 默认 `u32::MAX`，= 不设）装进 `RunLimits.max_rounds`；探针要跑满 12 轮，限制仍是核心默认 10 就会在第 10 轮 `MaxRounds` 收场。
    #[tokio::test]
    async fn max_rounds_above_core_default_runs_to_completion() {
        let (model, mut probe) = probe_model(ProbePlan::CompleteAtCalls(&[12]));
        let mut h = spawn_app_loop_full(
            Box::new(model),
            false,
            Vec::new(),
            |_, _| {},
            |b| b.limits(ys_component::RunLimits::new(u32::MAX)),
            |_| None,
            None,
            false,
            false,
            false,
            None,
            Vec::new(),
        )
        .await;

        h.requests.send(prompt("hi")).await.unwrap();
        probe.wait_entered(1).await;
        probe.release();

        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let events = events_of(&msgs);
        // 主回合必须 `Completed`（而非被核心默认 10 截断的 `MaxRounds`）。
        assert_eq!(
            stop_reasons(&events).first(),
            Some(&StopReason::Completed),
            "max_rounds = u32::MAX 时主回合须 Completed，不得被核心默认截断：{msgs:?}"
        );
        assert!(
            !stop_reasons(&events).contains(&StopReason::MaxRounds),
            "不得出现 MaxRounds：{msgs:?}"
        );
        // 主回合实际跑到的轮数 > 10 —— 直接证明未被核心默认 10 截断。
        let main_rounds = events
            .iter()
            .find_map(|e| match &e.event {
                AgentEvent::RunFinished { rounds, .. } => Some(*rounds),
                _ => None,
            })
            .expect("应有 RunFinished");
        assert!(
            main_rounds > 10,
            "主回合应跑过 10 轮（证明未被核心默认 10 截断），实际 {main_rounds} 轮"
        );
    }

    /// 临时目录（含进程内原子序号 + pid；调用方负责删除）。
    fn temp_dir_for(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_app_loop_skill_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // ─────────────────────── 运行期 `/resume`（U5 / T12） ───────────────────────

    /// 持久 harness + 「可恢复」的配置（env 凭证齐备、factory 每次造全新 `MockModel`）；**初始 model 也预压一条 `"initial"` 文本** —— `MockModel` 无预写响应时 `complete` 的 `remove(0)` 会 panic。
    async fn spawn_resumable(replies: usize) -> Harness {
        let initial = MockModel::new("initial");
        initial.push_text("initial");
        spawn_app_loop_with(Box::new(initial), true, Vec::new(), move |config, _tmp| {
            config.api_base = Some("http://resume-base/v1".into());
            config.api_key = Some("sk-resume".into());
            config.set_model_factory(move |_| {
                let m = MockModel::new("resumed");
                for _ in 0..replies {
                    m.push_text("done");
                }
                Some(Box::new(m))
            });
        })
        .await
    }

    /// 同 [`spawn_resumable`]，但工作目录建在一个**真实 git 仓库**里 —— 只为让工作区形态与真实场景一致（定时循环本身不探工作区形态）。
    async fn spawn_resumable_in_git(replies: usize, tag: &str) -> Harness {
        let tmp = TempDir::new(tag);
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        // `tmp` 的 `Drop` 会删掉 repo，而 `Harness` 只持有自己的临时目录 ⇒ 显式泄漏：测试进程短命，路径带 pid + 原子序号，不会串台。
        std::mem::forget(tmp);
        let initial = MockModel::new("initial");
        initial.push_text("initial");
        spawn_app_loop_with(Box::new(initial), true, Vec::new(), move |config, _tmp| {
            config.cwd = repo;
            config.api_base = Some("http://resume-base/v1".into());
            config.api_key = Some("sk-resume".into());
            config.set_model_factory(move |_| {
                let m = MockModel::new("resumed");
                for _ in 0..replies {
                    m.push_text("done");
                }
                Some(Box::new(m))
            });
        })
        .await
    }

    /// 往 harness 的 `sessions/` 里落一个会话文件（首行 meta + 若干消息）。
    fn write_target_session(
        h: &Harness,
        id: &str,
        meta: &ys_session::SessionMeta,
        msgs: &[Message],
    ) -> PathBuf {
        let dir = h.tmp.join("sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        let mut content = format!("{}\n", serde_json::to_string(meta).unwrap());
        for m in msgs {
            content.push_str(&format!("{}\n", serde_json::to_string(m).unwrap()));
        }
        std::fs::write(&path, content).unwrap();
        path
    }

    /// **N3（I2）运行期出站顺序**：`SessionResumed` → `Output` → `View` —— 反了的话 UI 侧回放的清屏会把通知吃掉。
    #[tokio::test]
    async fn resume_emits_session_resumed_then_output_then_view() {
        let mut h = spawn_resumable(0).await;
        let mut meta = ys_session::SessionMeta::new(0);
        meta.title = Some("目标会话".into());
        let dangling = Message {
            role: ys_core::Role::Assistant,
            content: vec![ys_core::ContentBlock::ToolUse {
                id: ToolCallId("call-1".into()),
                name: "read".into(),
                arguments: serde_json::json!({"path": "src/lib.rs"}),
            }],
        };
        write_target_session(&h, "target-1", &meta, &[user_message("hello"), dangling]);

        h.requests
            .send(Request::ResumeSession {
                target: "target-1".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        assert_eq!(msgs.len(), 2, "应恰为 SessionResumed + Output：{msgs:?}");
        match &msgs[0] {
            Outbound::SessionResumed {
                summary,
                thinking_visible,
                history,
            } => {
                assert_eq!(summary.id, "target-1");
                assert_eq!(summary.title, "目标会话");
                assert!(!*thinking_visible, "目标 meta 未开 thinking");
                assert_eq!(history.len(), 3, "应带目标历史与合成结果");
                assert!(matches!(
                    &history[2].content[..],
                    [ys_core::ContentBlock::ToolResult {
                        tool_call_id,
                        is_error: true,
                        ..
                    }] if tool_call_id == &ToolCallId("call-1".into())
                ));
            }
            other => panic!("第一条出站必须是 SessionResumed（I2）：{other:?}"),
        }
        assert!(
            matches!(&msgs[1], Outbound::Output(t)
                if t.contains("Resumed session")
                    && t.contains("1 interrupted tool call")),
            "第二条应为成功提示 + 修复摘要 Output：{msgs:?}"
        );
    }

    /// **决策 5（成功路径）**：`/resume` 成功后进程级 `turns`（`Envelope.turn` 的驱动）**不归零**，而 `view.turn_count` 由目标 meta 重新播种 —— 两者**不同源**、刻意分叉；内存会话那条用例的 `if let Some(r) = resumed` 成功块从不执行，本用例走持久会话文件让成功块真正执行。
    #[tokio::test]
    async fn resume_success_keeps_process_turn_sequence_but_seeds_view_from_target_meta() {
        let mut h = spawn_resumable(1).await;

        // 回合 1：进程回合序 = 1。
        h.requests.send(prompt("one")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.turn_count, 1);
        let turns: Vec<u32> = events_of(&msgs).iter().map(|e| e.turn).collect();
        assert!(
            !turns.is_empty() && turns.iter().all(|&t| t == 1),
            "回合 1 的 Envelope.turn 应为 1：{turns:?}"
        );

        // 目标会话：meta.turns = 7（**刻意 ≠ 进程回合序**）⇒ 播种后 view.turn_count = 7。
        let mut meta = ys_session::SessionMeta::new(0);
        meta.turns = 7;
        write_target_session(&h, "target-meta", &meta, &[user_message("prior")]);

        // **成功** `/resume` ⇒ 必须发出 `SessionResumed`（证明走的是成功块）。
        h.requests
            .send(Request::ResumeSession {
                target: "target-meta".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert!(
            matches!(msgs.first(), Some(Outbound::SessionResumed { .. })),
            "成功 /resume 必须发 SessionResumed：{msgs:?}"
        );
        assert_eq!(
            view.turn_count, 7,
            "view.turn_count 应由目标 meta.turns 播种"
        );

        // 回合 2：`turns` 不归零 ⇒ Envelope.turn = 2；`stats` 在 7 上 +1 ⇒ 8。
        h.requests.send(prompt("two")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let turns: Vec<u32> = events_of(&msgs).iter().map(|e| e.turn).collect();
        assert!(
            !turns.is_empty() && turns.iter().all(|&t| t == 2),
            "进程回合序不因 /resume 归零：Envelope.turn 应为 2，得到 {turns:?}"
        );
        assert_eq!(
            view.turn_count, 8,
            "view.turn_count 走目标 meta(7) + 本回合 ⇒ 与 Envelope.turn(2) 不同源"
        );
    }

    /// **N7（I9）thinking 镜像变异**：切换后跑一个回合，断言**目标文件 meta** 的 `thinking_visible` 等于目标会话的值（漏更新镜像 ⇒ 下回合把旧值写进目标 meta）。
    #[tokio::test]
    async fn resume_resets_thinking_mirror_so_next_turn_writes_target_value() {
        let mut h = spawn_resumable(1).await;
        let mut meta = ys_session::SessionMeta::new(0);
        meta.thinking_visible = true; // T_target = true ≠ T_old（新会话默认 false）
        let path = write_target_session(&h, "target-think", &meta, &[]);

        h.requests
            .send(Request::ResumeSession {
                target: "target-think".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        // 切换后跑一个回合 —— 回合末无条件把进程级镜像写进**目标** meta。
        h.requests.send(prompt("hi")).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        assert!(
            read_meta_thinking(&path),
            "切换后第一回合必须把**目标**的 thinking(true) 写进目标 meta \
             —— 漏了镜像重设就会写回旧会话的 false"
        );
    }

    /// **I4**：空列表**照发** `SessionList(vec![])`（UI 据此提示，不弹空浮层）。
    #[tokio::test]
    async fn list_sessions_sends_empty_list_when_dir_empty() {
        let mut h = spawn_resumable(0).await;
        // 启动的新会话是**惰性**的：未追加前 sessions 目录为空。

        h.requests.send(Request::ListSessions).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        match msgs.as_slice() {
            [Outbound::SessionList(items)] => assert!(items.is_empty(), "空列表照发（I4）"),
            other => panic!("应发 SessionList(vec![])：{other:?}"),
        }
    }

    /// `/resume` 无参：目录里有会话时列出它（id + 标题）。
    #[tokio::test]
    async fn list_sessions_returns_existing_sessions() {
        let mut h = spawn_resumable(0).await;
        let mut meta = ys_session::SessionMeta::new(0);
        meta.title = Some("可恢复".into());
        write_target_session(&h, "listed-1", &meta, &[]);

        h.requests.send(Request::ListSessions).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        match msgs.as_slice() {
            [Outbound::SessionList(items)] => {
                assert_eq!(items.len(), 1, "{items:?}");
                assert_eq!(items[0].id, "listed-1");
                assert_eq!(items[0].title, "可恢复");
            }
            other => panic!("应发 SessionList：{other:?}"),
        }
    }

    /// **N11（I13 + 决策 5）**：内存会话（`sessions_dir == None`）⇒ `/resume` 与列表请求**只有** `Output`，且 `Envelope.turn` **不归零**。
    #[tokio::test]
    async fn resume_without_sessions_dir_prompts_and_turns_not_reset() {
        let model = MockModel::new("m");
        model.push_text("a");
        model.push_text("b");
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        // 回合 1（进程回合序 = 1）。
        h.requests.send(prompt("one")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let v = take_view(&mut msgs);
        assert_eq!(v.turn_count, 1);

        // 列表：内存会话 ⇒ 只有 Output，无 SessionList（I13）。
        h.requests.send(Request::ListSessions).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert!(
            matches!(msgs.as_slice(), [Outbound::Output(_)]),
            "内存会话不得发 SessionList：{msgs:?}"
        );

        // 恢复：内存会话 ⇒ 只有 Output，无 SessionResumed。
        h.requests
            .send(Request::ResumeSession {
                target: "whatever".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);
        assert!(
            matches!(msgs.as_slice(), [Outbound::Output(_)]),
            "内存会话不得发 SessionResumed：{msgs:?}"
        );

        // 回合 2：`turns` 不因上面的请求归零 —— 仍递增到 2。
        h.requests.send(prompt("two")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let v = take_view(&mut msgs);
        assert_eq!(v.turn_count, 2, "turns 是进程级回合序，不因切换归零");
        let turns: Vec<u32> = events_of(&msgs).iter().map(|e| e.turn).collect();
        assert!(turns.iter().all(|&t| t == 2), "{turns:?}");
    }

    // ─────────── 会话内 `/resume` 换工作区（U4）：工具 / 提示词 / meta / 退出行一致 ───────────

    /// 落一条带 `workspace` 记录的目标会话（首行 meta + 一条历史）。
    fn write_target_with_workspace(h: &Harness, id: &str, workspace: Option<PathBuf>) -> PathBuf {
        let mut meta = ys_session::SessionMeta::new(0);
        meta.workspace = workspace;
        write_target_session(h, id, &meta, &[user_message("prior")])
    }

    /// 读会话文件首行 meta 的 `workspace`（测试专用）。
    fn read_meta_workspace(path: &Path) -> Option<PathBuf> {
        let content = std::fs::read_to_string(path).expect("会话文件应存在");
        let first = content.lines().next().expect("应有首行 meta");
        let meta: ys_session::SessionMeta = serde_json::from_str(first).expect("首行应为 meta");
        meta.workspace
    }

    /// 把出站序列里的 `Output` 行拼起来（断言提示文案）。
    fn output_text(msgs: &[Outbound<CodingView>]) -> String {
        msgs.iter()
            .filter_map(|m| match m {
                Outbound::Output(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `/resume` 能重建 model 的 harness：env 凭证齐备 + 「每次造全新 `MockModel`」的 factory；`binding` = 启动期工作区绑定。
    async fn spawn_for_workspace(
        binding: Option<WorktreeBinding>,
        script: impl Fn(&MockModel) + Send + Sync + 'static,
    ) -> Harness {
        spawn_for_workspace_with_roles(binding, Vec::new(), script).await
    }

    /// 同 [`spawn_for_workspace`]，但注入角色定义（`/resume` 换角色的 M12 用例用）。
    async fn spawn_for_workspace_with_roles(
        binding: Option<WorktreeBinding>,
        roles: Vec<crate::roles::RoleDef>,
        script: impl Fn(&MockModel) + Send + Sync + 'static,
    ) -> Harness {
        spawn_app_loop_full(
            Box::new(MockModel::new("initial")),
            true,
            Vec::new(),
            move |config, _tmp| {
                config.api_base = Some("http://resume-base/v1".into());
                config.api_key = Some("sk-resume".into());
                config.set_model_factory(move |_| {
                    let m = MockModel::new("resumed");
                    script(&m);
                    Some(Box::new(m))
                });
            },
            |b| b,
            |_| None,
            binding,
            false,
            false,
            false,
            None,
            roles,
        )
        .await
    }

    /// **① 记录存在且在 ⇒ 切过去**，且**工具工作区 / `CodingView.cwd` / meta / 句柄**四者一致：切换后让模型发 `write` 相对路径调用，落点由**工具构造期捕获的工作区**决定。
    #[tokio::test]
    async fn resume_switches_to_recorded_workspace_consistently() {
        let mut h = spawn_for_workspace(None, |m| {
            m.push_tool_call(
                "write",
                serde_json::json!({"path": "probe.txt", "content": "hello"}),
            );
            m.push_text("done");
        })
        .await;

        let shared = h.tmp.0.clone();
        let tree = make_tree(&h, "tree-b");
        let target = write_target_with_workspace(&h, "target-b", Some(tree.clone()));

        h.requests
            .send(Request::ResumeSession {
                target: "target-b".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);

        // I2：SessionResumed 在最前；告知切树在 Output 里。
        assert!(
            matches!(msgs.first(), Some(Outbound::SessionResumed { .. })),
            "SessionResumed 必须排在最前（I2）：{msgs:?}"
        );
        let out = output_text(&msgs);
        assert!(
            out.contains("已恢复到工作树：tree-b"),
            "应告知恢复到工作树：{out}"
        );
        // system prompt 的 cwd（经视图透出）已是新树。
        assert_eq!(view.cwd, tree, "视图 cwd 应切到新工作树");
        // 工作区句柄刷成新树（退出行 / 回合末 meta 的取数口）。
        let binding = h.worktree.get().expect("应绑定到 tree-b");
        assert_eq!(binding.path, tree);
        assert_eq!(binding.name, "tree-b");

        // 工具的工作区：跑一个回合，`write` 相对落点只可能在新树里。
        h.requests.send(prompt("go")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        assert!(
            tree.join("probe.txt").is_file(),
            "write 应落在新工作区：{tree:?}"
        );
        assert!(
            !shared.join("probe.txt").exists(),
            "不得落在共享工作区：{shared:?}"
        );

        // meta 记录新工作区（与句柄同源）。
        assert_eq!(
            read_meta_workspace(&target).as_deref(),
            Some(tree.as_path()),
            "回合末 meta.workspace 应记录新工作树"
        );
    }

    /// **② 记录存在但树已不在 ⇒ 告知 + 保持当前工作区**（不重建）。
    #[tokio::test]
    async fn resume_missing_recorded_workspace_keeps_current() {
        let mut h = spawn_for_workspace(None, |m| m.push_text("done")).await;
        let shared = h.tmp.0.clone();
        // 记录一棵**不存在**的树。
        let ghost = h.tmp.join("gone-tree");
        let _ = write_target_with_workspace(&h, "target-ghost", Some(ghost.clone()));

        h.requests
            .send(Request::ResumeSession {
                target: "target-ghost".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);

        let out = output_text(&msgs);
        assert!(
            out.contains("记录的工作树已不存在"),
            "应明确告知记录的工作树不存在：{out}"
        );
        assert!(
            !out.contains("已恢复到工作树"),
            "缺失树不得声称已恢复：{out}"
        );
        assert_eq!(view.cwd, shared, "缺失树时保持当前（共享）工作区");
        assert!(h.worktree.get().is_none(), "缺失树时绑定不变（仍为共享）");
    }

    /// **③ 无记录 + 当前在工作树 ⇒ 切回共享工作区**并告知。
    #[tokio::test]
    async fn resume_without_recorded_workspace_returns_to_shared() {
        let tree_dir = TempDir::new("tree_a");
        let binding = WorktreeBinding {
            name: "tree-a".into(),
            path: tree_dir.0.clone(),
        };
        let mut h = spawn_for_workspace(Some(binding), |m| m.push_text("done")).await;
        // 目标会话**无**工作区记录。
        let _ = write_target_with_workspace(&h, "no-ws", None);

        h.requests
            .send(Request::ResumeSession {
                target: "no-ws".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);

        let out = output_text(&msgs);
        assert!(
            out.contains("已切回共享工作区"),
            "应告知切回共享工作区：{out}"
        );
        assert_eq!(view.cwd, h.tmp.0, "应切回共享工作区");
        assert!(
            h.worktree.get().is_none(),
            "共享工作区 ⇒ 绑定清空（退出行不再打 worktree:）"
        );
    }

    /// **④ 无记录 + 当前已在共享工作区 ⇒ 不动、不提示**（不制造噪声）。
    #[tokio::test]
    async fn resume_without_workspace_stays_in_shared_silently() {
        let mut h = spawn_for_workspace(None, |m| m.push_text("done")).await;
        let _ = write_target_with_workspace(&h, "no-ws", None);

        h.requests
            .send(Request::ResumeSession {
                target: "no-ws".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);

        let out = output_text(&msgs);
        assert!(
            !out.contains("工作树") && !out.contains("共享工作区"),
            "无记录且已在共享 ⇒ 不得打工作区切换提示：{out}"
        );
        assert_eq!(view.cwd, h.tmp.0);
        assert!(h.worktree.get().is_none());
    }

    /// **⑤ 记录与当前是同一棵树 ⇒ 不重建、不提示**（`/resume` 到同一棵树的会话）。
    #[tokio::test]
    async fn resume_same_recorded_workspace_is_a_noop() {
        let tree_dir = TempDir::new("tree_a_same");
        let binding = WorktreeBinding {
            name: "tree-a".into(),
            path: tree_dir.0.clone(),
        };
        let mut h = spawn_for_workspace(Some(binding), |m| m.push_text("done")).await;
        let _ = write_target_with_workspace(&h, "same-ws", Some(tree_dir.0.clone()));

        h.requests
            .send(Request::ResumeSession {
                target: "same-ws".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);

        let out = output_text(&msgs);
        assert!(
            !out.contains("已恢复到工作树"),
            "同一棵树不得重复提示：{out}"
        );
        assert_eq!(view.cwd, tree_dir.0, "cwd 保持在该树");
        assert_eq!(
            h.worktree.get().expect("绑定应保持").path,
            tree_dir.0,
            "绑定保持在该树"
        );
    }

    /// 建一个真实子目录当「工作树」（在 harness 临时目录之下）。
    fn make_tree(h: &Harness, name: &str) -> PathBuf {
        let dir = h.tmp.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // ─────────── 回合边界技能重扫 ───────────

    /// 往工作区写一份可被 `skills::scan` 识别的 `SKILL.md`。
    fn write_skill(cwd: &Path, name: &str, desc: &str) {
        let dir = cwd.join(".yushan").join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\n\n正文\n"),
        )
        .unwrap();
    }

    /// 重扫不改 `config.cwd` / `config.meta_agent` / 会话 meta（M4b；变异靶：改走 `install_agent`）。
    #[tokio::test]
    async fn rescan_does_not_touch_cwd_or_meta() {
        let log = Arc::new(CallLog::default());
        let model = CountingModel(Arc::clone(&log));
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;
        let cwd = h.tmp.0.clone();
        write_skill(&cwd, "rescan-probe", "重扫探针");
        h.requests.send(prompt("go")).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        let reqs = log.requests();
        let last = reqs.last().expect("应至少有一次模型调用");
        let system = last.system.as_deref().expect("应有 system prompt");
        assert!(
            system.contains("rescan-probe"),
            "新写的 skill 应进下一回合目录段"
        );
        let meta = h.session_path.get();
        assert!(meta.is_some(), "持久会话应有会话路径");
        let meta_before = std::fs::read_to_string(meta.as_ref().unwrap()).unwrap();
        let view = h.outbound.try_recv();
        assert!(
            !matches!(view, Ok(Outbound::Output(t)) if t.contains("cwd:")),
            "重扫不得产生 /cd 式的 cwd 回显"
        );
        assert_eq!(
            std::fs::read_to_string(meta.unwrap()).unwrap(),
            meta_before,
            "会话 meta 一字不改"
        );
    }

    /// 集成：会话中途外部写 `SKILL.md` ⇒ 下一回合目录段含它，`config.skills` 同步（M1/M3/M4/M5）。
    #[tokio::test]
    async fn rescan_picks_up_new_skill_file() {
        let log = Arc::new(CallLog::default());
        let model = CountingModel(Arc::clone(&log));
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;
        let cwd = h.tmp.0.clone();

        h.requests.send(prompt("first")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let first_system = log.requests()[0].system.clone().unwrap_or_default();
        assert!(
            !first_system.contains("newly-added"),
            "首回合不应有尚未写盘的 skill"
        );

        write_skill(&cwd, "newly-added", "会话中途新增");
        h.requests.send(prompt("second")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let reqs = log.requests();
        assert_eq!(reqs.len(), 2, "两次 prompt 应各起一次模型调用");
        assert!(
            reqs[1].system.as_deref().unwrap_or("").contains("newly-added"),
            "新写 skill 应出现在下一回合的目录段"
        );
    }

    /// `/cd` 到带 skills 的仓 ⇒ 下一回合可见新仓条目（M5）。
    #[tokio::test]
    async fn cd_sees_skills_of_new_repo() {
        let log = Arc::new(CallLog::default());
        let model = CountingModel(Arc::clone(&log));
        let mut h = spawn_app_loop_with(Box::new(model), true, Vec::new(), |config, _tmp| {
            config.api_base = Some("http://cd-base/v1".into());
            config.api_key = Some("sk-cd".into());
        })
        .await;
        let target = make_tree(&h, "skills-repo");
        write_skill(&target, "repo-only", "新仓专属");

        h.requests
            .send(Request::SetCwd {
                path: target.display().to_string(),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;
        h.requests.send(prompt("go")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let reqs = log.requests();
        assert!(
            reqs[0]
                .system
                .as_deref()
                .unwrap_or("")
                .contains("repo-only"),
            "/cd 后新仓的 skill 应出现在下一回合目录段"
        );
    }

    /// M1/M2/M3：盘不变 ⇒ 两回合 system 与 fixed_prompt_tokens 逐字节相等；盘变 ⇒ 目录段前缀不变。
    #[tokio::test]
    async fn rescan_unchanged_keeps_prompt_and_fixed_cost() {
        let log = Arc::new(CallLog::default());
        let model = CountingModel(Arc::clone(&log));
        let mut h = spawn_app_loop_with(Box::new(model), false, Vec::new(), |config, tmp| {
            write_skill(tmp, "stable-skill", "稳定条目");
            config.model = "harness-model".into();
        })
        .await;
        h.requests.send(prompt("one")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        h.requests.send(prompt("two")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let reqs = log.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            reqs[0].system, reqs[1].system,
            "盘上内容未变时不得重建 agent（M1）"
        );

        write_skill(&h.tmp.0, "added-skill", "新增条目");
        h.requests.send(prompt("three")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let reqs = log.requests();
        let a = reqs[1].system.as_deref().unwrap_or("");
        let b = reqs[2].system.as_deref().unwrap_or("");
        let prefix = a.split("<available_skills>").next().unwrap_or(a);
        assert!(
            b.starts_with(prefix),
            "重扫前后 `<available_skills>` 之前逐字节相等（M3）"
        );
        assert!(b.contains("added-skill"), "新增 skill 应进目录段");
        assert!(
            crate::fixed_prompt_tokens(b, &reqs[2].tools)
                > crate::fixed_prompt_tokens(a, &reqs[1].tools),
            "M2：新目录段变长后固定开销须随之增大"
        );
    }

    /// M13：重扫失败不半换——`current_role` 报错时旧快照、旧 agent、`config.skills` 全保留。
    #[tokio::test]
    async fn rescan_failure_keeps_old_snapshot_and_agent() {
        let log = Arc::new(CallLog::default());
        let model = CountingModel(Arc::clone(&log));
        let mut h = spawn_app_loop_with(Box::new(model), false, Vec::new(), |config, _| {
            config.current_agent = Some("no-such-role".into());
        })
        .await;
        let cwd = h.tmp.0.clone();
        write_skill(&cwd, "ghost", "不该生效");
        h.requests.send(prompt("go")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let reqs = log.requests();
        assert_eq!(reqs.len(), 1, "失败路径不应重建 agent 后重发");
        assert!(
            !reqs[0].system.as_deref().unwrap_or("").contains("ghost"),
            "失败不得半换：新 skill 不应进提示词"
        );
    }

    // ─────────── `/cd` 会话内切工作区 ───────────

    /// `/cd` 用例的 harness：初始模型带脚本（`/cd` 不换模型）+ 持久会话 + 无工作区绑定。
    async fn spawn_cd_harness(script: impl FnOnce(&MockModel) + Send + 'static) -> Harness {
        let initial = MockModel::new("initial");
        script(&initial);
        spawn_app_loop_with(Box::new(initial), true, Vec::new(), |config, _tmp| {
            config.api_base = Some("http://cd-base/v1".into());
            config.api_key = Some("sk-cd".into());
        })
        .await
    }

    /// **成功**：视图 cwd / 句柄 / 工具工作区三者一致，且模型的相对路径写进新目录。
    #[tokio::test]
    async fn cd_switches_workspace_consistently() {
        let mut h = spawn_cd_harness(|m| {
            m.push_tool_call(
                "write",
                serde_json::json!({"path": "probe.txt", "content": "hello"}),
            );
            m.push_text("done");
        })
        .await;
        let shared = h.tmp.0.clone();
        let target = make_tree(&h, "other-repo");

        h.requests
            .send(Request::SetCwd {
                path: target.display().to_string(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let out = output_text(&msgs);
        assert!(
            out.contains(&format!("cwd: {}", target.display())),
            "应回显新工作区：{out}"
        );
        assert_eq!(view.cwd, target, "视图 cwd 应切到新目录");
        assert_eq!(
            h.worktree.get().expect("应绑到新目录").path,
            target,
            "句柄应同步（退出行 / meta.workspace 的取数口）"
        );

        // 工具的工作区：跑一个回合，相对路径只可能落在新目录。
        h.requests.send(prompt("go")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        assert!(target.join("probe.txt").is_file(), "write 应落在新工作区");
        assert!(
            !shared.join("probe.txt").exists(),
            "不得落在旧（共享）工作区"
        );
    }

    /// **失败零副作用**：目录不存在 / 不是目录 ⇒ 一字不改（视图 cwd、句柄都不变）。
    #[tokio::test]
    async fn cd_invalid_target_keeps_state_untouched() {
        let mut h = spawn_cd_harness(|m| m.push_text("done")).await;
        let shared = h.tmp.0.clone();
        let file = h.tmp.join("a-file.txt");
        std::fs::write(&file, "x").unwrap();

        for bad in [
            h.tmp.join("no-such-dir").display().to_string(),
            file.display().to_string(),
        ] {
            h.requests
                .send(Request::SetCwd { path: bad.clone() })
                .await
                .unwrap();
            let mut msgs = collect_until_view(&mut h).await;
            let view = take_view(&mut msgs);
            let out = output_text(&msgs);
            assert!(
                out.contains("保持当前工作区不变"),
                "失败应明说保持原样（{bad}）：{out}"
            );
            assert_eq!(view.cwd, shared, "失败不得改视图 cwd（{bad}）");
            assert!(h.worktree.get().is_none(), "失败不得改句柄（{bad}）");
        }
    }

    /// **幂等**：目标等于当前工作区 ⇒ 回 `（未变）`，不重建。
    #[tokio::test]
    async fn cd_same_workspace_is_a_noop() {
        let mut h = spawn_cd_harness(|m| m.push_text("done")).await;
        let shared = h.tmp.0.clone();
        h.requests
            .send(Request::SetCwd {
                path: shared.display().to_string(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let out = output_text(&msgs);
        assert!(out.contains("（未变）"), "同一目录应报未变：{out}");
        assert_eq!(view.cwd, shared, "cwd 不变");
        // 出站形状钉住：恰一条 `Output`（无 `SessionCleared` / `SessionResumed` 之类）。
        assert!(
            matches!(msgs.as_slice(), [Outbound::Output(_)]),
            "SetCwd 的出站序列应为 [Output]（`take_view` 已取走 View）：{msgs:?}"
        );
    }

    /// **相对路径的基准是当前工作区**（不是进程 cwd）：`sibling` 相对当前工作区解析得到。
    #[tokio::test]
    async fn cd_relative_path_resolves_against_current_workspace() {
        let mut h = spawn_cd_harness(|m| m.push_text("done")).await;
        let target = make_tree(&h, "sibling");
        h.requests
            .send(Request::SetCwd {
                path: "sibling".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(
            view.cwd,
            fs_canonical(&target),
            "相对路径应相对当前工作区解析"
        );
    }

    /// **`meta.cwd` 仍是启动归属目录**：`/cd` 后的首个回合末不得把它写成新目录。
    #[tokio::test]
    async fn cd_does_not_overwrite_startup_cwd_in_meta() {
        let mut h = spawn_cd_harness(|m| m.push_text("done")).await;
        let shared = h.tmp.0.clone();
        let target = make_tree(&h, "elsewhere");

        h.requests
            .send(Request::SetCwd {
                path: target.display().to_string(),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(prompt("go")).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        let path = h.session_path.get().expect("持久会话应有路径");
        let meta = read_meta(&path);
        assert_eq!(
            meta.cwd.as_deref(),
            Some(fs_canonical(&shared).as_path()),
            "meta.cwd 应仍是启动目录（不是 /cd 后的新目录）"
        );
        assert_eq!(
            meta.workspace.as_deref(),
            Some(target.as_path()),
            "meta.workspace 才是当前工作区（与句柄同源）"
        );
    }

    /// **回到共享工作区**：`/cd` 回 `default_workspace` 时句柄记 `None`（与启动期无绑定同形）。
    #[tokio::test]
    async fn cd_back_to_default_clears_binding() {
        let mut h = spawn_cd_harness(|m| {
            m.push_text("done");
            m.push_text("done");
        })
        .await;
        let shared = h.tmp.0.clone();
        let target = make_tree(&h, "away");
        let session = h.session_path.get().expect("持久会话应有路径");

        // 先去别处，并**跑一个回合**把 `meta.workspace` 写成 away（否则下面的断言是平凡的）。
        h.requests
            .send(Request::SetCwd {
                path: target.display().to_string(),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;
        assert!(h.worktree.get().is_some(), "去别处应记绑定");
        h.requests.send(prompt("go")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        assert_eq!(
            read_meta(&session).workspace.as_deref(),
            Some(target.as_path()),
            "回合末 meta.workspace 应记 away"
        );

        h.requests
            .send(Request::SetCwd {
                path: shared.display().to_string(),
            })
            .await
            .unwrap();
        let view = take_view(&mut collect_until_view(&mut h).await);
        assert_eq!(view.cwd, fs_canonical(&shared), "视图 cwd 应回共享工作区");
        assert!(
            h.worktree.get().is_none(),
            "回共享工作区时句柄应记 None（同启动期无绑定）"
        );
        // 句柄只是运行期快照；`meta.workspace` 也得当场清掉 ⇒ 否则下次 `/resume` 会回旧目录。
        assert_eq!(
            read_meta(&session).workspace,
            None,
            "回共享工作区后 meta.workspace 应清掉"
        );
    }

    /// **`/cd` 失败（目录不存在 / 不是目录）⇒ 状态一字不改，且不改写 meta**。
    #[tokio::test]
    async fn cd_install_failure_keeps_everything() {
        let mut h = spawn_cd_harness(|m| m.push_text("done")).await;
        let shared = h.tmp.0.clone();
        let session = h.session_path.get().expect("持久会话应有路径");
        // 先把会话落盘（跑一个回合），再看「失败不改」是否真成立。
        h.requests.send(prompt("first")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let meta_before = read_meta(&session);

        h.requests
            .send(Request::SetCwd {
                path: h.tmp.join("missing").display().to_string(),
            })
            .await
            .unwrap();
        let view = take_view(&mut collect_until_view(&mut h).await);
        assert_eq!(view.cwd, shared, "失败不得换工作区");
        let meta_after = read_meta(&session);
        assert_eq!(meta_after.cwd, meta_before.cwd, "失败不得改写 meta.cwd");
        assert_eq!(
            meta_after.workspace, meta_before.workspace,
            "失败不得改写 meta.workspace"
        );
        assert!(h.worktree.get().is_none(), "失败不得改句柄");
    }

    /// **自定义角色不丢**：`/cd` 只换工作区，当前角色（含自定义）保持不变。
    #[tokio::test]
    async fn cd_keeps_current_role() {
        let initial = MockModel::new("initial");
        initial.push_text("done");
        let mut h = spawn_app_loop_full(
            Box::new(initial),
            true,
            Vec::new(),
            |_, _| {},
            |b| b,
            |_| None,
            None,
            false,
            false,
            false,
            None,
            vec![role_def_for_test("reviewer", Some(vec!["read", "ls"]))],
        )
        .await;

        h.requests
            .send(Request::SetAgent {
                name: Some("reviewer".into()),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;

        let target = make_tree(&h, "role-dir");
        h.requests
            .send(Request::SetCwd {
                path: target.display().to_string(),
            })
            .await
            .unwrap();
        let view = take_view(&mut collect_until_view(&mut h).await);
        assert_eq!(view.cwd, target, "工作区应已切");
        assert_eq!(
            view.agent.current.as_deref(),
            Some("reviewer"),
            "`/cd` 不得把角色改回 general"
        );
    }

    /// 读会话文件首行 meta（测试专用）。
    fn read_meta(path: &Path) -> ys_session::SessionMeta {
        let content = std::fs::read_to_string(path).expect("会话文件应存在");
        let first = content.lines().next().expect("应有首行 meta");
        serde_json::from_str(first).expect("首行应为 meta")
    }

    /// 规范化后比较（`canonicalize` 失败就原样返回）；去掉 Windows 的 `\\?\` 逐字前缀（见 `docs/arch/windows/final.md` §3.1）。
    fn fs_canonical(path: &Path) -> PathBuf {
        let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        crate::worktree::strip_verbatim(p)
    }

    // ───────────────────────── debug 接线（Task 16）─────────────────────────

    /// 测试期槽覆盖，**整段持有 `env_lock`** ⇒ harness 的 `env_prelocked` 必须传 `true`（`Mutex` 不可重入，同线程二次加锁死锁）。
    struct DebugEnv {
        _dir: crate::logging::LogDirGuard,
        _cfg: crate::debug_log::DebugConfigGuard,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl DebugEnv {
        fn set(log_dir: &Path) -> Self {
            let guard = crate::test_env::env_lock();
            let dir = crate::logging::LogDirGuard::set(
                log_dir.to_path_buf(),
                crate::logging::LogDirSource::Override,
            );
            let cfg =
                crate::debug_log::DebugConfigGuard::set(true, crate::debug_log::ArgsMode::Head);
            Self {
                _dir: dir,
                _cfg: cfg,
                _guard: guard,
            }
        }

        fn set_disabled(log_dir: &Path) -> Self {
            let guard = crate::test_env::env_lock();
            let dir = crate::logging::LogDirGuard::set(
                log_dir.to_path_buf(),
                crate::logging::LogDirSource::Override,
            );
            let cfg =
                crate::debug_log::DebugConfigGuard::set(false, crate::debug_log::ArgsMode::Head);
            Self {
                _dir: dir,
                _cfg: cfg,
                _guard: guard,
            }
        }
    }

    /// 目录里的 `debug-*.jsonl`：返回 `(路径, 解析后的记录)`，按路径排序。
    fn debug_files(dir: &Path) -> Vec<(PathBuf, Vec<serde_json::Value>)> {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .map(|name| {
                        let name = name.to_string_lossy();
                        name.starts_with("debug-") && name.ends_with(".jsonl")
                    })
                    .unwrap_or(false)
            })
            .collect();
        paths.sort();
        paths
            .into_iter()
            .map(|path| {
                let content = std::fs::read_to_string(&path).unwrap();
                let records = content
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                (path, records)
            })
            .collect()
    }

    fn record_evs(records: &[serde_json::Value]) -> Vec<&str> {
        records
            .iter()
            .map(|record| record["ev"].as_str().expect("每条记录都有 ev"))
            .collect()
    }

    /// 正常收摊：drop 请求发送端 → 等 app 循环返回（`flush` 在此路径上执行）。
    async fn shutdown(mut h: Harness) {
        drop(h.requests);
        let joined = tokio::time::timeout(TIMEOUT, &mut h.handle)
            .await
            .expect("drop requests 后 app 循环应立即收摊")
            .expect("app 循环任务不应 panic");
        assert!(joined.is_ok(), "正常收摊应为 Ok：{joined:?}");
    }

    /// TUI 层：debug 开时一个回合落齐 `turn_start / round_start / tool_call / round_end / turn_end`；`yushan.log` 的既有文本行形状不变。
    #[tokio::test]
    async fn debug_tui_records_turn_round_and_tool_events() {
        let logs = TempDir::new("debug_tui_logs");
        let _env = DebugEnv::set(&logs.0);

        let model = MockModel::new("m");
        model.push_tool_call("bash", serde_json::json!({"command": "echo hi"}));
        model.push_text("done");
        let mut h = spawn_app_loop_debug(Box::new(model), true, Vec::new()).await;
        h.requests.send(prompt("hi")).await.unwrap();
        let msgs = collect_until_view(&mut h).await;
        shutdown(h).await;

        // 读数**不进 transcript**：TUI 用户看不到 `turn=…` 这一类运行读数。
        let output = output_text(&msgs);
        assert!(
            !output.contains("turn=1 rounds=") && !output.contains("tpr_x100="),
            "TUI transcript 不得出现读数行：{output}"
        );

        let files = debug_files(&logs.0);
        assert_eq!(files.len(), 1, "一个会话一个 debug 文件：{files:?}");
        let records = &files[0].1;
        let evs = record_evs(records);
        for expected in [
            "run_start",
            "turn_start",
            "round_start",
            "tool_call",
            "round_end",
            "turn_end",
            "run_reading",
            "run_end",
        ] {
            assert!(evs.contains(&expected), "缺少 `{expected}` 记录：{evs:?}");
        }
        assert_eq!(
            evs.iter().filter(|ev| **ev == "turn_start").count(),
            1,
            "一个回合恰一条 `turn_start`"
        );
        assert_eq!(
            evs.iter().filter(|ev| **ev == "turn_end").count(),
            1,
            "一个回合恰一条 `turn_end`"
        );
        assert_eq!(
            evs.iter().filter(|ev| **ev == "run_reading").count(),
            1,
            "一个回合恰一条 `run_reading`"
        );

        // 既有文本行形状不变（逐字节口径由 `round_clock` 的单测钉住）。
        let text_log = std::fs::read_to_string(logs.0.join("yushan.log")).unwrap();
        assert!(
            text_log.lines().any(|line| line.contains(" round=1 ")),
            "逐轮文本行应照旧：{text_log}"
        );
        assert!(
            text_log
                .lines()
                .any(|line| line.contains(" turn=1 rounds=")),
            "回合文本行应照旧：{text_log}"
        );
    }

    /// `/new`：切到**新 debug 文件**，新文件以新 `run_start` 开头，旧文件不再收到新回合的记录。
    #[tokio::test]
    async fn new_session_switches_debug_file() {
        let logs = TempDir::new("debug_new_session_logs");
        let _env = DebugEnv::set(&logs.0);

        let model = MockModel::new("m");
        model.push_text("first");
        model.push_text("second");
        let mut h = spawn_app_loop_debug(Box::new(model), true, Vec::new()).await;

        h.requests.send(prompt("hi")).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(Request::NewSession).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests.send(prompt("again")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        shutdown(h).await;

        let files = debug_files(&logs.0);
        assert_eq!(files.len(), 2, "/new 后应有新旧两个 debug 文件：{files:?}");
        let (old_path, old_records) = &files[0];
        let (new_path, new_records) = &files[1];
        assert_ne!(old_path, new_path);

        assert!(
            !old_records
                .iter()
                .any(|record| record["turn"].as_u64() == Some(2)),
            "旧文件不得再收到新会话的记录：{old_path:?}"
        );
        assert!(
            new_records.iter().any(|record| record["ev"] == "run_start"),
            "新文件应以一条 `run_start` 开头"
        );
        assert!(
            new_records
                .iter()
                .any(|record| record["turn"].as_u64() == Some(2)),
            "新文件应包含新回合的记录"
        );
    }

    /// `/resume` 同一 session：**追加同一文件**，`run_start` 的 `run` 递增。
    #[tokio::test]
    async fn resume_same_session_appends_and_increments_run() {
        let logs = TempDir::new("debug_resume_logs");
        let _env = DebugEnv::set(&logs.0);

        let model = MockModel::new("m");
        model.push_text("hello");
        let mut h = spawn_app_loop_full(
            Box::new(model),
            true,
            Vec::new(),
            |config, _tmp| {
                config.api_base = Some("http://resume-base/v1".into());
                config.api_key = Some("sk-resume".into());
                config.set_model_factory(|_| Some(Box::new(MockModel::new("resumed"))));
            },
            |b| b,
            |_| None,
            None,
            true,
            true,
            false,
            None,
            Vec::new(),
        )
        .await;

        h.requests.send(prompt("hi")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let session = h.session_path.get().expect("持久会话应有路径");
        let id = session.file_stem().unwrap().to_string_lossy().into_owned();

        h.requests
            .send(Request::ResumeSession { target: id })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;
        shutdown(h).await;

        let files = debug_files(&logs.0);
        assert_eq!(files.len(), 1, "同一 session 的 `/resume` 应追加同一文件");
        let runs: Vec<u64> = files[0]
            .1
            .iter()
            .filter(|record| record["ev"] == "run_start")
            .map(|record| record["run"].as_u64().unwrap())
            .collect();
        assert_eq!(
            runs.len(),
            2,
            "启动 + `/resume` 各一条 `run_start`：{runs:?}"
        );
        assert!(runs[1] > runs[0], "`/resume` 的 run 必须递增：{runs:?}");
    }

    /// Abort：UI 投递的 `Boundary::Abort` 同时留下 `enqueued` 与 `observed` 两条记录 —— 一起才能区分「已投递」与「回合真看到了」。
    #[tokio::test]
    async fn abort_records_enqueued_and_observed() {
        let logs = TempDir::new("debug_abort_logs");
        let _env = DebugEnv::set(&logs.0);

        let (model, mut probe) = probe_model(ProbePlan::AlwaysToolCall);
        let mut h = spawn_app_loop_debug(Box::new(model), false, Vec::new()).await;
        h.requests.send(prompt("hi")).await.unwrap();
        probe.wait_entered(1).await;
        h.boundaries.send(Boundary::Abort).await.unwrap();
        probe.let_app_task_pump().await;
        probe.release();

        let _ = collect_until_view(&mut h).await;
        shutdown(h).await;

        let files = debug_files(&logs.0);
        assert_eq!(files.len(), 1);
        let boundaries: Vec<&serde_json::Value> = files[0]
            .1
            .iter()
            .filter(|record| record["ev"] == "boundary")
            .collect();
        assert!(
            boundaries.iter().any(|record| {
                record["phase"] == "enqueued"
                    && record["kind"] == "abort"
                    && record["origin"] == "ui"
            }),
            "缺少 UI Abort 的 enqueued 记录：{boundaries:?}"
        );
        assert!(
            boundaries
                .iter()
                .any(|record| record["phase"] == "observed" && record["kind"] == "abort"),
            "缺少回合收场时的 observed 记录：{boundaries:?}"
        );
    }

    /// TUI 层的 T1：debug 关时**零新文件**（`open_enabled` 早退）。
    #[tokio::test]
    async fn debug_off_tui_creates_no_files() {
        let logs = TempDir::new("debug_off_tui_logs");
        let _env = DebugEnv::set_disabled(&logs.0);

        let model = MockModel::new("m");
        model.push_text("hello");
        // debug 关，但本测试仍持有 env_lock（`DebugEnv`）⇒ `env_prelocked = true`。
        let mut h = spawn_app_loop_full(
            Box::new(model),
            false,
            Vec::new(),
            |_, _| {},
            |b| b,
            |_| None,
            None,
            false,
            true,
            false,
            None,
            Vec::new(),
        )
        .await;
        h.requests.send(prompt("hi")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        shutdown(h).await;

        assert!(
            debug_files(&logs.0).is_empty(),
            "debug 关时不得出现 debug 文件"
        );
    }

    // ───────────── 后台命令的清理点（设计 §4.5 的六个清理点之二） ─────────────

    /// 后台用例的**环境隔离**（整段持有 `env_lock`）：启动（`sh -c …`）与杀进程组都**按 `PATH` 解析 `sh`**，别的用例把 `PATH` 指向空目录时会双双静默失败；字段顺序即 drop 顺序：先恢复环境再释放锁。
    struct BgEnv {
        _dir: crate::logging::LogDirGuard,
        _cfg: crate::debug_log::DebugConfigGuard,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl BgEnv {
        fn set(log_dir: &Path) -> Self {
            let guard = crate::test_env::env_lock();
            let dir = crate::logging::LogDirGuard::set(
                log_dir.to_path_buf(),
                crate::logging::LogDirSource::Override,
            );
            let cfg =
                crate::debug_log::DebugConfigGuard::set(false, crate::debug_log::ArgsMode::Head);
            Self {
                _dir: dir,
                _cfg: cfg,
                _guard: guard,
            }
        }
    }

    /// 用例级收尾：结束时（**含 panic 展开**）杀掉本用例起的后台命令并**收尸**（被 SIGKILL 的进程不收尸就仍是僵尸，仍占 pid）。
    struct BgCleanup {
        tasks: Arc<BackgroundTasks>,
        sessions: Vec<String>,
        pids: Vec<u32>,
    }

    /// 平台的「挂住 N 秒」命令：Windows 没有 `sleep`，用 `ping -n`（每次约 1 秒）。
    fn sleep_command(secs: u32) -> String {
        if cfg!(windows) {
            format!("ping -n {} 127.0.0.1 > nul", secs + 1)
        } else {
            format!("sleep {secs}")
        }
    }

    impl BgCleanup {
        fn new(tasks: &Arc<BackgroundTasks>) -> Self {
            Self {
                tasks: Arc::clone(tasks),
                sessions: Vec::new(),
                pids: Vec::new(),
            }
        }

        /// 用真进程（而不是替身）才能断言「进程存在性」—— 替身只能证明「我们记的账变了」。
        fn start(&mut self, session: &str) -> (ys_tools_basic::BgHandle, u32) {
            let command = sleep_command(300);
            self.start_with(session, &command)
        }

        /// 起一条**真实**的后台命令（命令可定制）—— 返回 `(句柄, pid)`。
        fn start_with(&mut self, session: &str, command: &str) -> (ys_tools_basic::BgHandle, u32) {
            let handle = self
                .tasks
                .start(session, command, &std::env::temp_dir(), None)
                .expect("启动后台命令");
            let pid = self
                .tasks
                .snapshot(handle, session)
                .expect("刚启动的条目应有快照")
                .pid;
            self.track_session(session);
            self.pids.push(pid);
            (handle, pid)
        }

        /// 把一条**外部**启动的会话也纳入收尾（不经本结构体的 `start*` 起命令时用）。
        fn track_session(&mut self, session: &str) {
            if !self.sessions.iter().any(|known| known == session) {
                self.sessions.push(session.to_string());
            }
        }
    }

    impl Drop for BgCleanup {
        fn drop(&mut self) {
            for session in &self.sessions {
                self.tasks.kill_all(session);
            }
            for _ in 0..100 {
                self.tasks.sweep_blocking();
                if self.pids.iter().all(|pid| !process_alive(*pid)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// 问内核，不问注册表 —— 注册表的状态是「我们自己记的账」。
    fn process_alive(pid: u32) -> bool {
        use ys_tools_basic::proc_state::{ProcState, proc_state};
        // 僵尸仍占着 pid（要先收尸才算消失）；探测失败也保守当作活着。
        !matches!(proc_state(pid), ProcState::Gone)
    }

    /// 被 SIGKILL 的进程要先被**收尸**才从进程表消失（僵尸仍占着 pid，`kill -0` 对它照样成功）⇒ 每轮先让注册表收尸再探活。
    async fn wait_process_gone(tasks: &BackgroundTasks, pid: u32) {
        for _ in 0..500 {
            tasks.sweep().await;
            if !process_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("进程 {pid} 仍在：清理点没有把它杀掉");
    }

    /// 断言**进程存在性**（不看工具文案）—— 进程表里没有它才算数。
    #[tokio::test]
    async fn abort_kills_the_background_processes_of_the_current_session() {
        let logs = TempDir::new("bg_logs");
        let _env = BgEnv::set(&logs.0);
        let (model, mut probe) = probe_model(ProbePlan::AlwaysToolCall);
        let mut h = spawn_app_loop_backgrounds(Box::new(model), true).await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let mut cleanup = BgCleanup::new(&tasks);
        let (_handle, pid) = cleanup.start(&session);

        h.requests.send(prompt("hi")).await.unwrap();
        probe.wait_entered(1).await;
        h.boundaries.send(Boundary::Abort).await.unwrap();
        probe.let_app_task_pump().await;
        probe.release();
        let _ = collect_until_view(&mut h).await;

        wait_process_gone(&tasks, pid).await;
    }

    /// wall-clock 预算耗尽 ⇒ 与 abort 同一语义：本会话的后台命令进程组被杀。
    #[tokio::test]
    async fn budget_exhaustion_kills_the_background_processes_of_the_current_session() {
        let logs = TempDir::new("bg_logs");
        let _env = BgEnv::set(&logs.0);
        let (model, mut probe) = probe_model(ProbePlan::AlwaysToolCall);
        let mut h = spawn_app_loop_backgrounds_with(Box::new(model), true, |config, tmp| {
            let path = tmp.join("config.toml");
            std::fs::write(&path, "max_turn_duration_secs = 1\n").unwrap();
            config.load_user_config(&path);
        })
        .await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let mut cleanup = BgCleanup::new(&tasks);
        let (_handle, pid) = cleanup.start(&session);

        h.requests.send(prompt("hi")).await.unwrap();
        probe.wait_entered(1).await;

        // 等预算到点：app 在回合**仍进行中**发说明行（计时器与回合并发）。
        let mut msgs = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let m = h.outbound.recv().await.expect("app 循环不应提前收摊");
                let hit = matches!(&m, Outbound::Output(t) if t.contains("budget exhausted"));
                msgs.push(m);
                if hit {
                    break;
                }
            }
        })
        .await;
        probe.let_app_task_pump().await;
        probe.release();
        msgs.extend(collect_until_view(&mut h).await);

        wait_process_gone(&tasks, pid).await;
    }

    /// 换会话 ⇒ 旧会话的后台命令被杀 **+ 旧会话的输出目录被删**。
    #[tokio::test]
    async fn new_session_kills_background_processes_and_removes_the_output_directory() {
        let logs = TempDir::new("bg_logs");
        let _env = BgEnv::set(&logs.0);
        let model = MockModel::new("mock");
        model.push_text("hi");
        let mut h = spawn_app_loop_backgrounds(Box::new(model), true).await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let mut cleanup = BgCleanup::new(&tasks);
        let (_handle, pid) = cleanup.start(&session);
        let session_dir = tasks.root().join(&session);
        assert!(
            session_dir.is_dir(),
            "后台命令的会话目录应已建好：{}",
            session_dir.display()
        );

        h.requests.send(Request::NewSession).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        wait_process_gone(&tasks, pid).await;
        assert!(
            !session_dir.exists(),
            "/new 后旧会话的输出目录应被删除：{}",
            session_dir.display()
        );
        assert_ne!(
            slot.get(),
            session,
            "/new 后会话槽应指向新会话（旧 id 只会打空清理）"
        );
    }

    /// 切到别的会话 ⇒ 旧会话的后台命令被杀。
    #[tokio::test]
    async fn resume_session_kills_the_old_session_background_processes() {
        let logs = TempDir::new("bg_logs");
        let _env = BgEnv::set(&logs.0);
        let mut h = spawn_app_loop_backgrounds_with(
            Box::new(MockModel::new("mock")),
            true,
            |config, _tmp| {
                config.api_base = Some("http://resume-base/v1".into());
                config.api_key = Some("sk-resume".into());
                config.set_model_factory(move |_| Some(Box::new(MockModel::new("resumed"))));
            },
        )
        .await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let mut cleanup = BgCleanup::new(&tasks);
        let (_handle, pid) = cleanup.start(&session);

        let mut meta = ys_session::SessionMeta::new(0);
        meta.title = Some("目标会话".into());
        write_target_session(&h, "target-1", &meta, &[user_message("hello")]);

        h.requests
            .send(Request::ResumeSession {
                target: "target-1".into(),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;

        wait_process_gone(&tasks, pid).await;
        assert_ne!(slot.get(), session, "/resume 后会话槽应指向目标会话");
    }

    /// 清理本会话 ⇒ **别的会话**的后台命令不受影响 —— 漏掉的清理点、新增的清理路径都不得波及别的会话（设计 §4.5）。
    #[tokio::test]
    async fn cleaning_one_session_does_not_kill_another_session() {
        let logs = TempDir::new("bg_logs");
        let _env = BgEnv::set(&logs.0);
        let (model, mut probe) = probe_model(ProbePlan::AlwaysToolCall);
        let mut h = spawn_app_loop_backgrounds(Box::new(model), true).await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let mut cleanup = BgCleanup::new(&tasks);
        let (_own, own_pid) = cleanup.start(&session);
        // 另一个会话的条目：注册表按会话过滤 ⇒ 清理本会话不该碰它。
        let (_other, other_pid) = cleanup.start("other-session");

        h.requests.send(prompt("hi")).await.unwrap();
        probe.wait_entered(1).await;
        h.boundaries.send(Boundary::Abort).await.unwrap();
        probe.let_app_task_pump().await;
        probe.release();
        let _ = collect_until_view(&mut h).await;

        wait_process_gone(&tasks, own_pid).await;
        assert!(
            process_alive(other_pid),
            "别的会话的后台命令不该被误杀（清理必须按会话过滤）"
        );
    }

    /// 不经任何显式 `sweep()` 调用，进程也从进程表里消失（否则它一直是个僵尸：仍占着 pid、`kill -0` 照样成功）。
    #[tokio::test]
    async fn the_shared_sweeper_reaps_finished_commands() {
        let logs = TempDir::new("bg_logs");
        let _env = BgEnv::set(&logs.0);
        let model = MockModel::new("mock");
        let h = spawn_app_loop_backgrounds(Box::new(model), true).await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let mut cleanup = BgCleanup::new(&tasks);
        // 命令自己跑完 ⇒ 之后只剩「僵尸」与「被收尸」两种状态。
        let short = if cfg!(windows) {
            "ping -n 1 127.0.0.1 > nul".to_string()
        } else {
            "sleep 0.3".to_string()
        };
        let (_handle, pid) = cleanup.start_with(&session, &short);

        let mut reaped = false;
        for _ in 0..100 {
            if !process_alive(pid) {
                reaped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            reaped,
            "已退出的后台命令应被共享 sweeper 收尸（否则它一直占着 pid）"
        );
    }

    /// 走真实链路（`echo` 自己退出 ⇒ `sweep` 推终态 ⇒ 锁外 `notify` ⇒ 唤醒臂复核通过 ⇒ 起回合），三重断言：模型**多了一次调用**、该回合确有完成结果、占位消息角色是 `Harness` 而非 `User`。
    #[tokio::test]
    async fn late_background_result_starts_a_turn_while_idle() {
        const MARKER: &str = "BG-ONE-SHOT-MARKER";

        let logs = TempDir::new("bg_wake_logs");
        let go = logs.0.join("go.flag");
        let _env = BgEnv::set(&logs.0);
        let calls = Arc::new(CallLog::default());
        let mut h =
            spawn_app_loop_backgrounds(Box::new(CountingModel(Arc::clone(&calls))), true).await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let mut cleanup = BgCleanup::new(&tasks);
        // 闸门绝住命令：否则它可能在回合 1 前就退出，结果落进回合 1 的补投，回合 2 永远不会起。
        let gate = format!(
            "i=0; while [ ! -f '{}' ]; do i=$((i+1)); [ $i -gt 3000 ] && exit 99; sleep 0.01; done",
            go.display()
        );
        // marker 只进**工具输出**（渲染成 `Deferred` 正文）；占位消息里没有它。
        let (_handle, _pid) = cleanup.start_with(&session, &format!("{gate}; echo {MARKER} >&2"));

        // 回合 1：本用例唯一的一条用户请求。
        h.requests.send(prompt("起个后台命令")).await.unwrap();
        let first = collect_until_view(&mut h).await;
        assert_eq!(calls.count(), 1, "前提：第 1 个回合恰好一次模型调用");

        // **不再发任何请求**；放行命令：此刻回合 1 已收场 ⇒ 结果只能走空闲唤醒那条路。
        std::fs::write(&go, b"").expect("放行触发文件");
        // 靠进程内的全局 sweeper 推进（它每 100ms 一次），这里只等事件。
        let (background_turn, text) =
            wait_for_one_turn_after(&mut h, first, &[MARKER], Duration::from_secs(60), 0).await;
        assert!(
            text.contains(MARKER),
            "后台结果必须在无人发请求时自行送到（回合 {background_turn}）"
        );

        // `DeferredResult` 在下一轮模型调用**之前**发出 ⇒ 等那条请求真落地（有界），不得按事件到达即断言。
        let deadline = Instant::now() + Duration::from_secs(10);
        while !calls.requests().iter().any(|r| has_text(r, MARKER)) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(
            calls.count() >= 2,
            "空闲态必须再起一个回合（模型调用数应从 1 增至 ≥2），实际 {}",
            calls.count()
        );
        let last = calls.requests().pop().expect("应有模型调用记录");
        assert!(
            has_text(&last, MARKER),
            "自动起的回合必须已把命令结果注入模型上下文：{last:?}"
        );
        assert!(
            last.messages
                .iter()
                .any(|m| m.role == Role::Harness && has_text_in(m, "[harness]")),
            "占位输入必须是 `Role::Harness`（harness 产生的输入，非用户发言）：{last:?}"
        );
        assert!(
            !last
                .messages
                .iter()
                .any(|m| m.role == Role::User && has_text_in(m, "[harness]")),
            "占位输入不得落成用户消息（`expand_skill_invocation` 不得改角色）：{last:?}"
        );
    }

    /// 钉的是原缺陷：限流 2 条时「第三条留在 `Pending`、而唤醒只在**新终态**时发」会变成死角 —— 再也没人唤醒它；三条命令**卡在同一个文件上**、随后几乎同时退出 ⇒ 一次唤醒、一个回合（不用「各自 `sleep` 固定时长」：并行负载会把退出时刻拉开到跨 tick）。
    #[tokio::test]
    async fn all_pending_background_results_arrive_in_one_turn() {
        const MARKERS: [&str; 3] = ["BG-SWEEP-ALPHA", "BG-SWEEP-BETA", "BG-SWEEP-GAMMA"];

        let logs = TempDir::new("bg_sweep_logs");
        let go = logs.0.join("go.flag");
        let _env = BgEnv::set(&logs.0);
        let calls = Arc::new(CallLog::default());
        let mut h =
            spawn_app_loop_backgrounds(Box::new(CountingModel(Arc::clone(&calls))), true).await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let mut cleanup = BgCleanup::new(&tasks);
        // 最多等 30s（含负载极高的场景）：正常情形下三条脚本几毫秒内就位。
        let gate = format!(
            "i=0; while [ ! -f '{}' ]; do i=$((i+1)); [ $i -gt 3000 ] && exit 99; sleep 0.01; done",
            go.display()
        );
        let mut handles = Vec::new();
        for marker in MARKERS {
            let (handle, _) = cleanup.start_with(&session, &format!("{gate}; echo {marker} >&2"));
            handles.push(handle);
        }

        // 三条都已经卡在同一个门上 ⇒ 放行后它们同时退出，不会跨 tick 边界。
        std::fs::write(&go, b"").expect("放行触发文件");
        let _ = handles;

        // **不发任何请求** —— 唤醒必须自己起一轮，并在**同一个回合**里取完三条。
        let first = collect_until_view(&mut h).await;
        assert!(!first.is_empty(), "自动回合必须产生出站消息");

        // 三条结果**必须全部**在某个回合里到达（允许分几个回合：子进程退出时刻只保证「几乎」同时，不保证落在同一个 100ms tick 内）。
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut delivered = std::collections::HashSet::new();
        while Instant::now() < deadline && delivered.len() < MARKERS.len() {
            // 起回合与回复是异步，不能假定「收到一个 `View` 就齐了」，故超时 / 信道收摊也照样看一遍。
            let _ = tokio::time::timeout(Duration::from_secs(10), h.outbound.recv()).await;
            for request in calls.requests() {
                for marker in MARKERS {
                    if has_text(&request, marker) {
                        delivered.insert(marker);
                    }
                }
            }
            if delivered.len() == MARKERS.len() {
                break;
            }
        }
        let missing: Vec<&str> = MARKERS
            .iter()
            .copied()
            .filter(|m| !delivered.contains(m))
            .collect();
        assert!(
            missing.is_empty(),
            "三条结果必须在不让用户开口的前提下全部送入上下文，缺 {missing:?}"
        );
        // 取完之后不得再有 `Pending` —— 那正是原缺陷的死角：没人会再唤醒它。
        assert!(
            !tasks.has_pending(&session),
            "取完之后不得再有 `Pending`（否则没人会再唤醒它）"
        );
    }

    /// 唤醒是进程级的「可能有」：`sweep` 扫**所有**会话、`notify` 不携带会话信息 ⇒ 别的会话的命令跑完也会叫醒本会话的循环，此时必须原地 `continue`（不发文案、不花模型调用）；构造走真实链路，两条断言缺一不可：① 别的会话**确实**有待投结果（否则会因「根本没有唤醒」而假绿）；② 模型调用数为 0。
    #[tokio::test]
    async fn no_turn_starts_when_the_pending_set_is_empty() {
        const OTHER: &str = "other-session";

        let logs = TempDir::new("bg_empty_logs");
        let _env = BgEnv::set(&logs.0);
        let calls = Arc::new(CallLog::default());
        let h = spawn_app_loop_backgrounds(Box::new(CountingModel(Arc::clone(&calls))), true).await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let cwd = h.temp_path("bg-cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut cleanup = BgCleanup::new(&tasks);
        // 本会话在起跑时是干净的 ⇒ 「零调用」断言的唯一输入只会来自下面那条别的会话的命令。
        assert!(
            !tasks.has_pending(&session),
            "前提：起跑时本会话没有待投结果"
        );

        // 直接经注册表起（不经 `cleanup.start_with` —— 那会用本会话 id），但要纳入收尾，免得用例失败时留下进程。
        cleanup.track_session(OTHER);
        let _handle = tasks
            .start(OTHER, "true", &cwd, None)
            .expect("起一条即刻退出的命令");

        // 第一拍让它进终态并播报唤醒，第二拍兜住「唤醒之后又顺手起了回合」的迟到调用；全程不发 `Request`。
        tokio::time::sleep(Duration::from_millis(400)).await;

        assert!(
            tasks.has_pending(OTHER),
            "前提：别的会话确实有待投结果（否则本用例会因为根本没有唤醒而假绿）"
        );
        assert_eq!(
            calls.count(),
            0,
            "唤醒来自别的会话 ⇒ 本会话不得起回合（模型调用数必须为 0）"
        );
    }

    /// 三种情形：空表、别的会话有完成项、本会话有完成项（唯一起回合的那一种）—— 唤醒臂用的就是 [`should_start_background_turn`]。
    #[tokio::test]
    async fn background_turn_predicate_only_starts_for_own_pending() {
        let root = temp_dir_for("bg_empty");
        let tasks = Arc::new(BackgroundTasks::new(
            root.clone(),
            ys_tools_basic::BgLimits::default(),
        ));

        // 空表：没有待投结果 ⇒ 不得起回合。
        assert!(
            !should_start_background_turn(&tasks, "s1"),
            "空表必须否决起回合"
        );

        // 别的会话有完成项、本会话没有 ⇒ 同样不得起回合（复核只按会话过滤）。
        let handle = tasks
            .start("other", "true", &root, None)
            .expect("起一条即刻退出的命令");
        tasks.mark_finished(handle, Some(0));
        assert!(tasks.has_pending("other"), "前提：别的会话确实有待投结果");
        assert!(
            !should_start_background_turn(&tasks, "s1"),
            "只按**本会话**复核 ⇒ 别的会话的结果不得起本会话的回合"
        );
        assert!(
            should_start_background_turn(&tasks, "other"),
            "本会话有待投结果 ⇒ 必须起回合"
        );
        tasks.kill_all("other");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 断言两件事：① debug 文件里有 `background_tasks` 记录且 `running` = 1；② 出站里**没有**任何提到后台计数的 `Output`（不进模型上下文、不进 transcript）。
    #[tokio::test]
    async fn turn_end_records_the_running_background_count_in_debug_only() {
        let logs = TempDir::new("bg_debug_logs");
        let _env = DebugEnv::set(&logs.0);

        let model = MockModel::new("m");
        model.push_text("done");
        let mut h = spawn_app_loop_debug_backgrounds(Box::new(model), true).await;
        let (tasks, slot) = {
            let (tasks, slot, _) = h.backgrounds.as_ref().expect("本用例挂了后台上下文");
            (tasks.clone(), slot.clone())
        };
        let session = slot.get();
        let mut cleanup = BgCleanup::new(&tasks);
        let (_handle, _pid) = cleanup.start(&session);

        h.requests.send(prompt("hi")).await.unwrap();
        let msgs = collect_until_view(&mut h).await;
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(m, Outbound::Output(t) if t.contains("background"))),
            "后台计数不得进模型上下文：{msgs:?}"
        );
        shutdown(h).await;

        let files = debug_files(&logs.0);
        assert_eq!(files.len(), 1, "一个会话一个 debug 文件：{files:?}");
        let records = &files[0].1;
        let counts: Vec<&serde_json::Value> = records
            .iter()
            .filter(|record| record["ev"].as_str() == Some("background_tasks"))
            .collect();
        assert_eq!(
            counts.len(),
            1,
            "一个回合恰一条 `background_tasks` 记录：{records:?}"
        );
        assert_eq!(
            counts[0]["running"].as_u64(),
            Some(1),
            "回合末应记下「还有 1 个后台命令在跑」：{counts:?}"
        );
    }

    /// 模型直接给最终答复那条路不经过下一轮 ⇒ 插话必须被**收场前**的轮边界拉取接住，否则它随本回合的边界源一起销毁。
    #[tokio::test]
    async fn steer_during_final_answer_reaches_the_model() {
        const MARKER: &str = "STEER-DURING-FINAL";
        let (model, mut probe) = probe_model(ProbePlan::CompleteAtCalls(&[1]));
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests.send(prompt("hi")).await.unwrap();
        // 等第 1 次 model 调用开始（此刻卡在 gate 上）。
        probe.wait_entered(1).await;
        // 模型正在生成最终答复时，用户插话。
        h.boundaries
            .send(Boundary::Steer(user_message(MARKER)))
            .await
            .unwrap();
        probe.let_app_task_pump().await;
        probe.release();

        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let reqs = probe.requests();
        assert!(
            reqs.iter().any(|r| has_text(r, MARKER)),
            "插话必须被模型看到（不能随边界源销毁）：{reqs:?}"
        );
    }

    // ───────────── 提交后追问的 app_loop 层接线（一期「跨回合推进」）─────────────

    /// 只持锁（`follow_up_on_commit` 已不读 env）；持锁 ⇒ 起 harness 必须传 `env_prelocked = true`。
    struct FollowUpEnv {
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl FollowUpEnv {
        fn unset() -> Self {
            Self {
                _guard: crate::test_env::env_lock(),
            }
        }
    }

    /// [`spawn_app_loop_with`] 会自己去抢同一把锁 ⇒ 同线程二次加锁死锁。
    async fn spawn_app_loop_prelocked(
        model: Box<dyn Model>,
        tweak: impl FnOnce(&mut Config, &PathBuf),
    ) -> Harness {
        spawn_app_loop_prelocked_with_roles(model, tweak, Vec::new()).await
    }

    /// 同 [`spawn_app_loop_prelocked`]，可注入角色定义（回合边界切换用例用）。
    async fn spawn_app_loop_prelocked_with_roles(
        model: Box<dyn Model>,
        tweak: impl FnOnce(&mut Config, &PathBuf),
        roles: Vec<crate::roles::RoleDef>,
    ) -> Harness {
        spawn_app_loop_full(
            model,
            false,
            Vec::new(),
            tweak,
            |b| b,
            |_| None,
            None,
            false,
            true,
            false,
            None,
            roles,
        )
        .await
    }

    /// 作者 / 提交者身份**每个变量都显式给**（不依赖全局 git 配置），并清掉 `GIT_DIR` / `GIT_WORK_TREE`（父进程若导出它们，`-C` 的定位会被覆盖）；spawn 失败 ⇒ `None`。
    fn git_in(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "yushan-test")
            .env("GIT_AUTHOR_EMAIL", "yushan-test@example.invalid")
            .env("GIT_COMMITTER_NAME", "yushan-test")
            .env("GIT_COMMITTER_EMAIL", "yushan-test@example.invalid")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .ok()
    }

    /// 一次空提交（不碰工作区文件）。成功返回 `true`。
    fn commit_in(dir: &Path, message: &str) -> bool {
        git_in(dir, &["commit", "--allow-empty", "-q", "-m", message])
            .is_some_and(|out| out.status.success())
    }

    /// 未装 git / 初始化失败 ⇒ `None`：那种机器上判据恒为假，用例无事可验（不把「环境缺 git」报成失败）。
    fn init_git_repo(dir: &Path) -> Option<()> {
        let init = git_in(dir, &["init", "-q"])?;
        if !init.status.success() {
            return None;
        }
        commit_in(dir, "init").then_some(())
    }

    // ---- 定时循环的端到端接线（`Wake::TimerFired`）----

    /// 必须与 [`FollowUpEnv`] 同规独占 `env_lock`：`spawn_app_loop_prelocked` 据此**不再隔离**日志槽，不持锁的用例每跑一次就往开发机写一批 `debug-*.jsonl`。
    struct LoopEnv {
        _dir: TempDir,
        _restore: crate::logging::LogDirGuard,
        _cfg: crate::debug_log::DebugConfigGuard,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl LoopEnv {
        fn new(tag: &str) -> Self {
            let guard = crate::test_env::env_lock();
            let dir = TempDir::new(tag);
            let restore = crate::logging::LogDirGuard::set(
                dir.join("logs"),
                crate::logging::LogDirSource::Override,
            );
            let cfg =
                crate::debug_log::DebugConfigGuard::set(false, crate::debug_log::ArgsMode::Head);
            Self {
                _dir: dir,
                _restore: restore,
                _cfg: cfg,
                _guard: guard,
            }
        }
    }

    /// **锁只圈住 spawn**（槽写入都在 spawn 期间完成，此后不再读 env）—— 留到用例结束会让 8 条用例整段串行（实测 2.6s → 9s）。
    async fn loop_harness(model: Box<dyn Model>, repo: &Path) -> Harness {
        let env = LoopEnv::new("loop-env");
        let repo = repo.to_path_buf();
        let h = spawn_app_loop_prelocked(model, move |config, _tmp| {
            config.cwd = repo;
        })
        .await;
        drop(env);
        h
    }

    /// 工作区是**普通目录**（不是 git 仓库）：定时循环只认时间；用 1s 间隔（协议层不钳制，钳制是 UI 的输入校验），断言调用数 == 1 同时钉住「到点就起」与「只起一个」。
    #[tokio::test]
    async fn loop_timer_fires_one_turn_in_non_git_dir() {
        let dir = TempDir::new("loop-fires");
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &plain).await;

        h.requests
            .send(Request::Loop {
                interval_secs: 1,
                prompt: "查 CI".into(),
                run_now: false,
            })
            .await
            .expect("投 /loop");
        collect_until_view(&mut h).await; // 登记本身刷一次视图

        // 定时器到点 ⇒ 起一个回合。等它的终局视图（模型每次调用都收工）。
        let msgs = collect_until_view(&mut h).await;
        // 不能拿 `sessions::user_text` 找正文 —— 它对非 `User` 角色恒返回 `None`（标题素材只取用户原话）。
        let harness_seen = log
            .requests()
            .iter()
            .any(|req| req.messages.iter().any(|m| m.role == Role::Harness));
        assert!(
            harness_seen,
            "定时回合必须以 Role::Harness 的输入进入历史（否则 TUI 画成用户自己敲的）"
        );
        assert_eq!(log.count(), 1, "到点 ⇒ 恰好一次模型调用");

        // 状态行必须出现 `[loop]` 段：`/loop` 生效后用户要能看到它在跑。
        let mut saw_loop_status = false;
        for m in &msgs {
            if let Outbound::View(v) = m
                && v.loop_state.is_some()
            {
                saw_loop_status = true;
            }
        }
        assert!(saw_loop_status, "起过定时回合后状态行必须有 loop 段");
        let _ = h.requests.send(Request::LoopOff).await;
    }

    /// 间隔取 3600s（远大于用例窗口）⇒ 首个回合若仍在等间隔，1s 窗口内调用数恒为 0（大间隔同时排除了「间隔太短所以看起来像立刻到点」）；结尾 `loop_state` 仍是 `Some` —— `run_now` 只把**首次**唤醒提前。
    #[tokio::test]
    async fn loop_run_now_fires_immediately() {
        let dir = TempDir::new("loop-now");
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &plain).await;

        h.requests
            .send(Request::Loop {
                interval_secs: 3600,
                prompt: "查 CI".into(),
                run_now: true,
            })
            .await
            .expect("投 /loop now");
        collect_until_view(&mut h).await; // 登记本身刷一次视图

        // 1s 窗口 ≈ 间隔的 1/3600：窗口内落地就只能是「登记后立刻跑」。
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(
            log.count() >= 1,
            "`/loop now` 必须在登记后立刻起首回合（间隔 3600s，1s 内零调用 ⇒ 仍在等间隔）"
        );

        // 定时回合会发两帧视图（「正在跑」→「空闲」），直接再投请求会把它们误当成自己的应答。
        while let Ok(Some(_)) =
            tokio::time::timeout(Duration::from_millis(50), h.outbound.recv()).await
        {}
        h.requests
            .send(Request::SetThinking { visible: false })
            .await
            .expect("投一个无副作用请求以取一帧视图");
        let msgs = collect_until_view(&mut h).await;
        let state = msgs.iter().rev().find_map(|m| match m {
            Outbound::View(v) => Some(v.loop_state.clone()),
            _ => None,
        });
        assert!(
            matches!(state, Some(Some(_))),
            "`/loop now` 之后循环必须仍处于登记状态（提前首回合 ≠ 一次性执行）：{state:?}"
        );
        let _ = h.requests.send(Request::LoopOff).await;
    }

    /// 前提是**不再有任何外部判据**：普通目录、不提交、无外部信号，调用数仍必须 ≥ 1 —— 若为零，说明循环又在等外部信号才动。
    #[tokio::test]
    async fn loop_tick_fires_without_workspace_changes() {
        let dir = TempDir::new("loop-idle");
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &plain).await;

        h.requests
            .send(Request::Loop {
                interval_secs: 1,
                prompt: "查 CI".into(),
                run_now: false,
            })
            .await
            .expect("投 /loop");
        collect_until_view(&mut h).await;

        // 只断言下界：上界（不忙转）由 `loop_tick_does_not_busy_spin` 负责。
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(
            log.count() >= 1,
            "到点必须起回合（不存在任何外部判据，工作区没变也照样跑）"
        );
        let _ = h.requests.send(Request::LoopOff).await;
    }

    /// 1s 间隔、2.5s 窗口内正确实现只落地 2 个 tick（留调度余量取上界 3）；缺 `advance()` 时 `sleep_until` 的截止时刻仍指向过去 ⇒ `select!` 立刻再次就绪。
    #[tokio::test]
    async fn loop_tick_does_not_busy_spin() {
        let dir = TempDir::new("loop-spin");
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &plain).await;

        h.requests
            .send(Request::Loop {
                interval_secs: 1,
                prompt: "查 CI".into(),
                run_now: false,
            })
            .await
            .expect("投 /loop");
        collect_until_view(&mut h).await;

        // 等 2.5 个间隔：正确实现落地 1～2 个回合（调度抖动允许第 3 个落地）。
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let calls = log.count();
        assert!(
            (1..=3).contains(&calls),
            "1s 间隔下 2.5s 内调用数应有界（1~3），实得 {calls}：\
             >3 说明缺 advance ⇒ 忙转；0 说明到点没起回合"
        );

        // 缺 `advance()` 时 `next_at` 永远停在过去 ⇒ 状态行的「还有多久」恒为 `0 秒后`；先排空积压（定时回合会发两帧视图，`collect_until_view` 只取到第一帧）。
        while let Ok(Some(_)) =
            tokio::time::timeout(Duration::from_millis(50), h.outbound.recv()).await
        {}
        h.requests
            .send(Request::SetThinking { visible: false })
            .await
            .expect("投一个无副作用请求以取一帧视图");
        let msgs = collect_until_view(&mut h).await;
        let state = msgs.iter().rev().find_map(|m| match m {
            Outbound::View(v) => v.loop_state.clone(),
            _ => None,
        });
        let label = state.expect("循环在跑 ⇒ 视图必须有 loop 段").next_label;
        // 缺 `advance()` 时它是过去时刻 ⇒ `relative_label` 的向上取整给出 `0 秒后`（`saturating_duration_since` 对过去时刻返回 0）。
        assert!(
            !label.as_deref().unwrap_or("0 秒后").starts_with("0 秒"),
            "下次唤醒不得是过去时刻（`0 秒后` ⇒ 缺 advance ⇒ 忙转）：{label:?}"
        );
        let _ = h.requests.send(Request::LoopOff).await;
    }

    /// 已在跑的回合不中断，但后续不再唤醒；`loop_state` 没被清就到点仍会起回合 ⇒ 此断言无需额外前置条件。
    #[tokio::test]
    async fn loop_off_stops_further_ticks() {
        let dir = TempDir::new("loop-off");
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &plain).await;

        h.requests
            .send(Request::Loop {
                interval_secs: 1,
                prompt: "查 CI".into(),
                run_now: false,
            })
            .await
            .expect("投 /loop");
        collect_until_view(&mut h).await;

        h.requests
            .send(Request::LoopOff)
            .await
            .expect("投 /loop off");
        let msgs = collect_until_view(&mut h).await;
        // 关闭会回显一行（有循环在跑时才发）。
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Outbound::Output(t) if t.contains("Loop stopped"))),
            "有循环在跑时 /loop off 必须回显确认"
        );

        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(
            log.count(),
            0,
            "/loop off 之后不得再起回合（定时器必须真的停了）"
        );
    }

    /// 必须真的会起回合 —— 否则状态行显示一个永不触发的循环，用户以为在自动推进、实际一个回合都没起。
    #[tokio::test]
    async fn loop_registers_in_non_git_workspace() {
        let dir = TempDir::new("loop-nongit");
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &plain).await;

        h.requests
            .send(Request::Loop {
                interval_secs: 1,
                prompt: "查 CI".into(),
                run_now: false,
            })
            .await
            .expect("投 /loop");
        let msgs = collect_until_view(&mut h).await;

        assert!(
            !msgs.iter().any(|m| matches!(
                m,
                Outbound::Output(t) if t.contains("git")
            )),
            "非 git 工作区不得有任何关于 git 的提示：{msgs:?}"
        );
        let state = msgs.iter().rev().find_map(|m| match m {
            Outbound::View(v) => Some(v.loop_state.clone()),
            _ => None,
        });
        assert!(
            matches!(state, Some(Some(_))),
            "非 git 工作区也必须登记成功：{state:?}"
        );
        // 并且真的会起回合。
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(
            log.count() >= 1,
            "登记过的循环到点必须起回合（否则状态行谎报在跑）"
        );
        // 收掉循环，避免用例返回后它继续跑。
        let _ = h.requests.send(Request::LoopOff).await;
    }

    /// **`/loop off` 幂等**：没在跑时静默成功，不发任何文案。
    #[tokio::test]
    async fn loop_off_without_loop_is_silent() {
        let dir = TempDir::new("loop-off-idle");
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &dir.join("x")).await;
        h.requests
            .send(Request::LoopOff)
            .await
            .expect("投 /loop off");
        let msgs = collect_until_view(&mut h).await;
        // 空 `Vec` 判非空会发一条空 `Output` ⇒ transcript 里落一条空白 System 行，所以「不含某个字符串」这种断言不够。
        assert!(
            !msgs.iter().any(|m| matches!(m, Outbound::Output(_))),
            "没在跑时 /loop off 必须完全静默（连空行都不能发）：{msgs:?}"
        );
    }

    /// **`/new` 作废循环**：换会话后定时器不得再唤醒（否则旧定时器烧新会话的钱）。
    #[tokio::test]
    async fn new_session_clears_loop() {
        let dir = TempDir::new("loop-new");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        if init_git_repo(&repo).is_none() {
            return;
        }
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &repo).await;

        h.requests
            .send(Request::Loop {
                interval_secs: 1,
                prompt: "查 CI".into(),
                run_now: false,
            })
            .await
            .expect("投 /loop");
        collect_until_view(&mut h).await;

        h.requests.send(Request::NewSession).await.expect("投 /new");
        collect_until_view(&mut h).await;

        assert!(commit_in(&repo, "after-new"), "外部提交失败");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(log.count(), 0, "/new 之后旧循环必须失效");
    }

    /// 与 `/new` 同规（循环归 session）：新会话没有定时器，旧的那条便无主语。
    #[tokio::test]
    async fn clear_session_clears_loop() {
        let dir = TempDir::new("loop-clear");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        if init_git_repo(&repo).is_none() {
            return;
        }
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &repo).await;

        h.requests
            .send(Request::Loop {
                interval_secs: 1,
                prompt: "查 CI".into(),
                run_now: false,
            })
            .await
            .expect("投 /loop");
        collect_until_view(&mut h).await;

        h.requests
            .send(Request::ClearSession)
            .await
            .expect("投 /clear");
        collect_until_view(&mut h).await;

        assert!(commit_in(&repo, "after-clear"), "外部提交失败");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(log.count(), 0, "/clear 之后旧循环必须失效");
    }

    /// 设计 §8 矩阵 #18；环循不静默继承，用户换会话后还在持续烧钱更糟。
    #[tokio::test]
    async fn resume_to_other_session_stops_loop_with_notice() {
        let mut h = spawn_resumable_in_git(0, "resume-notice").await;
        let mut meta = ys_session::SessionMeta::new(0);
        meta.title = Some("目标会话".into());
        write_target_session(&h, "target-1", &meta, &[user_message("hello")]);

        // `spawn_resumable` 不保证工作区是 git 仓库 ⇒ 不依赖定时触发，本用例只验「换会话时被作废并告知」。
        let repo = h.temp_path("resume-repo");
        std::fs::create_dir_all(&repo).unwrap();
        let _ = init_git_repo(&repo);
        h.requests
            .send(Request::Loop {
                interval_secs: 3600,
                prompt: "查 CI".into(),
                run_now: false,
            })
            .await
            .expect("投 /loop");
        let reg = collect_until_view(&mut h).await;
        assert!(
            reg.iter()
                .any(|m| matches!(m, Outbound::View(v) if v.loop_state.is_some())),
            "前置：循环必须真的登记成功（工作区是 git 仓库）：{reg:?}"
        );

        h.requests
            .send(Request::ResumeSession {
                target: "target-1".into(),
            })
            .await
            .expect("投 /resume");
        let msgs = collect_until_view(&mut h).await;

        assert!(
            msgs.iter().any(|m| matches!(
                m,
                Outbound::Output(t) if t.contains("Loop stopped (session changed)")
            )),
            "换会话时必须显式告知循环已停（否则用户毫不知情地失去定时器）：{msgs:?}"
        );
        // 循环确实没了：后续任何请求的视图里都不该再有 loop 段。
        h.requests
            .send(Request::SetThinking { visible: false })
            .await
            .expect("取一帧视图");
        let msgs = collect_until_view(&mut h).await;
        let still = msgs.iter().rev().find_map(|m| match m {
            Outbound::View(v) => Some(v.loop_state.clone()),
            _ => None,
        });
        assert_eq!(still, Some(None), "换会话后视图不得再有 loop 段");
    }

    /// 没换会话就不该说 session changed，更不该丢掉刚设的定时器。
    #[tokio::test]
    async fn resume_to_same_session_keeps_loop() {
        let mut h = spawn_resumable_in_git(0, "resume-same").await;
        // 让当前会话有落盘路径，才能「恢复自己」。
        h.requests
            .send(Request::Prompt(user_message("hi")))
            .await
            .expect("先跑一个回合把会话落盘");
        let _ = collect_until_view(&mut h).await;
        let path = h.session_path.get().expect("落盘后应有会话路径");
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("会话 id")
            .to_string();

        h.requests
            .send(Request::Loop {
                interval_secs: 3600,
                prompt: "查 CI".into(),
                run_now: false,
            })
            .await
            .expect("投 /loop");
        collect_until_view(&mut h).await;

        h.requests
            .send(Request::ResumeSession { target: id })
            .await
            .expect("投 /resume（同一会话）");
        let msgs = collect_until_view(&mut h).await;

        assert!(
            !msgs.iter().any(|m| matches!(
                m,
                Outbound::Output(t) if t.contains("Loop stopped")
            )),
            "恢复**同一**会话没换 session，不得误报循环已停：{msgs:?}"
        );
        let kept = msgs.iter().rev().find_map(|m| match m {
            Outbound::View(v) => Some(v.loop_state.clone()),
            _ => None,
        });
        assert!(
            matches!(kept, Some(Some(_))),
            "同一会话恢复后循环必须保留：{kept:?}"
        );
    }

    /// 再敲一次替换前一条（只有一个定时器）；若实现成累加，1s 间隔下调用数会翻倍。
    #[tokio::test]
    async fn loop_overwrites_instead_of_stacking() {
        let dir = TempDir::new("loop-overwrite");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        if init_git_repo(&repo).is_none() {
            return;
        }
        let log = Arc::new(CallLog {
            calls: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
        });
        let mut h = loop_harness(Box::new(CountingModel(Arc::clone(&log))), &repo).await;

        // 只要没被覆盖，两条都会在 60s 后各醒一次；本用例只验「状态是单条」—— 用视图读出 interval。
        h.requests
            .send(Request::Loop {
                interval_secs: 60,
                prompt: "第一条".into(),
                run_now: false,
            })
            .await
            .expect("投第一条");
        collect_until_view(&mut h).await;
        h.requests
            .send(Request::Loop {
                interval_secs: 120,
                prompt: "第二条".into(),
                run_now: false,
            })
            .await
            .expect("投第二条");
        let msgs = collect_until_view(&mut h).await;

        let mut last: Option<ys_tui_coding::LoopView> = None;
        for m in msgs {
            if let Outbound::View(v) = m {
                last = v.loop_state.clone();
            }
        }
        let last = last.expect("视图里必须有 loop 段");
        assert_eq!(
            last.interval, "2m",
            "再敲 /loop 必须覆盖前一条（单条队列），实得 {:?}",
            last.interval
        );
        let _ = h.requests.send(Request::LoopOff).await;
    }

    // ---- 定时循环（`/loop`）的状态 ----

    /// 不推远 ⇒ `sleep_until` 立刻就绪 ⇒ 忙转。
    #[test]
    fn loop_state_advance_pushes_deadline_forward() {
        let interval = std::time::Duration::from_secs(300);
        let mut state = LoopState {
            next_at: Instant::now(),
            interval,
            prompt: "查 CI".into(),
        };
        let before = Instant::now();
        let next = state.advance();
        assert!(
            next > before,
            "advance 必须把截止时刻推到未来（否则 select! 立刻再次就绪）"
        );
        assert_eq!(state.next_at, next, "advance 的返回值就是新截止时刻");
        assert_eq!(state.interval, interval, "interval 不被 advance 改写");
    }

    /// 间隔的显示串：整小时 / 整分 / 秒三种形态。
    #[test]
    fn loop_state_interval_label() {
        let mk = |secs: u64| LoopState {
            next_at: Instant::now(),
            interval: std::time::Duration::from_secs(secs),
            prompt: String::new(),
        };
        assert_eq!(mk(7200).interval_label(), "2h");
        assert_eq!(mk(300).interval_label(), "5m");
        assert_eq!(mk(90).interval_label(), "90s");
        // 3661 不是整分也不是整时 ⇒ 落到秒（不丢精度，也不假装是 1h）。
        assert_eq!(mk(3661).interval_label(), "3661s");
    }

    /// 状态行的「还有多久」：秒 / 分 / 时+分三档。
    #[test]
    fn relative_label_formats_three_ranges() {
        use std::time::Duration;
        assert_eq!(relative_label(Duration::from_secs(0)), "0 秒后");
        assert_eq!(relative_label(Duration::from_secs(45)), "45 秒后");
        assert_eq!(relative_label(Duration::from_secs(300)), "5 分后");
        // 向上取整：0.9 秒是「1 秒后」，不是「0 秒后」（后者是个不存在的时刻）。
        assert_eq!(relative_label(Duration::from_millis(900)), "1 秒后");
        assert_eq!(relative_label(Duration::from_secs(7200)), "2 时 0 分后");
        // 不足一分钟按秒显示（59 秒不该被显示成「0 分后」）。
        assert_eq!(relative_label(Duration::from_secs(59)), "59 秒后");
    }

    /// 角色错了会带来两个可见后果：TUI 画成用户行（历史像是用户自己每隔 5 分钟敲一句），且提示词正文的来源无从区分。
    #[test]
    fn loop_placeholder_is_harness_role() {
        let msg = loop_placeholder("检查 CI");
        assert_eq!(msg.role, Role::Harness, "定时消息不是用户输入");
        let text = match &msg.content[0] {
            ContentBlock::Text { text } => text.as_str(),
            other => panic!("期望文本块，实得 {other:?}"),
        };
        // 正文带前缀标出来源，并原样带上用户给的提示词。
        assert!(text.contains("[harness]"), "必须标出不是用户说的：{text}");
        assert!(text.contains("检查 CI"), "必须带上用户提示词：{text}");
    }

    /// 提交必须是**模型调用的副作用**：判据在 `run_turn_chain` 返回后的同一段同步代码里取 `head_after`；「每次」而非「仅首次」—— 追问回合也会推进 `HEAD`，任何「追问问完再判一次」的实现都会冒出第 3 次调用。
    struct CommitOnEveryCall {
        repo: PathBuf,
        log: Arc<CallLog>,
    }

    #[async_trait::async_trait]
    impl Model for CommitOnEveryCall {
        fn model_id(&self) -> &str {
            "git-committer"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            let n = self.log.calls.fetch_add(1, Ordering::Relaxed);
            self.log.requests.lock().unwrap().push(request);
            assert!(
                commit_in(&self.repo, &format!("turn-{n}")),
                "回合计内的提交必须成功（git 不可用时用例应在开头就跳过）"
            );
            Ok(text_response("done"))
        }
    }

    /// git 不可用时返回 `None`（调用方直接跳过）。
    fn follow_up_fixture(tag: &str) -> Option<(TempDir, Arc<CallLog>)> {
        let repo = TempDir::new(tag);
        init_git_repo(&repo.0)?;
        Some((repo, Arc::new(CallLog::default())))
    }

    /// `config.toml` 里打开追问开关，并把回合工作目录指向真实仓库；`cwd` 是判据的取点 —— `worktree.get()` 在共享工作区下是 `None`，会让判据恒为假。
    fn enable_follow_up(config: &mut Config, tmp: &Path, repo: &Path) {
        let path = tmp.join("config.toml");
        std::fs::write(&path, "follow_up_on_commit = true\n").unwrap();
        config.load_user_config(&path);
        config.cwd = repo.to_path_buf();
        assert!(config.follow_up_on_commit(), "开关必须真的读到 true");
    }

    /// 某次请求里是否带了 `Role::Harness` 的文本消息。
    fn has_harness_message(request: &ModelRequest) -> bool {
        request
            .messages
            .iter()
            .any(|m| m.role == Role::Harness && has_text_in(m, "[harness]"))
    }

    /// 追问用例的出站条数上限：追问若退化成**无界循环**，单条 `recv_out` 的超时永远不触发（消息一直有）⇒ 测试挂住；设上限后同一缺陷表现为**失败**。
    const MAX_OUTBOUND: usize = 200;

    /// [`collect_until_view`] 的有界版本：超过 [`MAX_OUTBOUND`] 条即失败。
    async fn collect_until_view_bounded(h: &mut Harness) -> Vec<Outbound<CodingView>> {
        let mut msgs = Vec::new();
        loop {
            let m = recv_out(&mut h.outbound).await;
            let is_view = matches!(m, Outbound::View(_));
            msgs.push(m);
            if is_view {
                return msgs;
            }
            assert!(
                msgs.len() < MAX_OUTBOUND,
                "一个请求已出站 {} 条仍未收场（疑似追问套娃/重试风暴）",
                msgs.len()
            );
        }
    }

    /// 提交后追问在 app_loop 层的**正面**接线：开关开 + 回合内产生提交 ⇒ 模型被调用**恰好 2 次**（同时钉住取点走 `config.cwd`、以及「追问问完不再判一次」的防套娃）；提交发生在**回合进行中**，不是回合结束后由测试补。
    #[tokio::test]
    async fn app_loop_follow_up_appends_exactly_one_turn() {
        let _env = FollowUpEnv::unset();
        let Some((repo, log)) = follow_up_fixture("follow_up_on") else {
            // 未装 git：判据恒为假，本用例无事可验。
            return;
        };
        let repo_path = repo.0.clone();

        let model = CommitOnEveryCall {
            repo: repo_path.clone(),
            log: Arc::clone(&log),
        };
        let mut h = spawn_app_loop_prelocked(Box::new(model), move |config, tmp| {
            enable_follow_up(config, tmp, &repo_path);
        })
        .await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view_bounded(&mut h).await;
        let _ = take_view(&mut msgs);

        assert_eq!(
            log.count(),
            2,
            "主回合 1 次 + 追问回合 1 次，绝不能套娃：{msgs:?}"
        );

        // 追问确实发生了：第二个回合的输入是 harness 占位消息。
        let harness_events = events_of(&msgs)
            .iter()
            .filter(|env| {
                matches!(&env.event, AgentEvent::UserMessage { message } if message.role == Role::Harness)
            })
            .count();
        assert_eq!(harness_events, 1, "恰好一条追问输入：{msgs:?}");

        shutdown(h).await;
    }

    /// 开关**关**（默认）时同样有提交 ⇒ 模型只被调用 **1 次**（开关关时不取 `HEAD`，判据无从为真）。
    #[tokio::test]
    async fn app_loop_follow_up_disabled_spawns_no_second_turn() {
        let _env = FollowUpEnv::unset();
        let Some((repo, log)) = follow_up_fixture("follow_up_off") else {
            return;
        };
        let repo_path = repo.0.clone();

        let model = CommitOnEveryCall {
            repo: repo_path.clone(),
            log: Arc::clone(&log),
        };
        // **不写 config.toml**：开关保持默认关，`cwd` 仍指向真实仓库 —— 证明「有提交」本身不触发追加回合。
        let mut h = spawn_app_loop_prelocked(Box::new(model), move |config, _tmp| {
            config.cwd = repo_path;
            assert!(!config.follow_up_on_commit(), "默认必须关");
        })
        .await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view_bounded(&mut h).await;
        let _ = take_view(&mut msgs);

        assert_eq!(log.count(), 1, "开关关时只跑主回合：{msgs:?}");
        assert!(
            !events_of(&msgs).iter().any(|env| matches!(
                &env.event,
                AgentEvent::UserMessage { message } if message.role == Role::Harness
            )),
            "开关关时不得出现追问输入：{msgs:?}"
        );

        shutdown(h).await;
    }

    /// 追问回合的消息必须是 `Role::Harness` —— 两条独立证据：事件流的 `UserMessage.role`（TUI 画成 System 行）与模型实际收到的请求里的角色（模型看到的内容）。
    #[tokio::test]
    async fn app_loop_follow_up_uses_harness_role() {
        let _env = FollowUpEnv::unset();
        let Some((repo, log)) = follow_up_fixture("follow_up_role") else {
            return;
        };
        let repo_path = repo.0.clone();

        let model = CommitOnEveryCall {
            repo: repo_path.clone(),
            log: Arc::clone(&log),
        };
        let mut h = spawn_app_loop_prelocked(Box::new(model), move |config, tmp| {
            enable_follow_up(config, tmp, &repo_path);
        })
        .await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view_bounded(&mut h).await;
        let _ = take_view(&mut msgs);

        assert_eq!(
            log.count(),
            2,
            "追问必须真的发生（否则本用例测空）：{msgs:?}"
        );

        // 证据 ①：事件流。主回合是用户行（`User`），追问是 System 行（`Harness`）。
        let roles: Vec<Role> = events_of(&msgs)
            .iter()
            .filter_map(|env| match &env.event {
                AgentEvent::UserMessage { message } => Some(message.role.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            roles,
            vec![Role::User, Role::Harness],
            "追问回合的输入必须是 Harness 角色：{msgs:?}"
        );

        // 证据 ②：模型侧。首次请求里没有 harness 消息，追问那次请求里恰好有。
        let requests = log.requests();
        assert_eq!(requests.len(), 2, "应有两次模型调用：{requests:?}");
        assert!(
            !has_harness_message(&requests[0]),
            "主回合不该带 harness 消息：{requests:?}"
        );
        assert!(
            has_harness_message(&requests[1]),
            "追问回合必须把 harness 占位消息交给模型：{requests:?}"
        );

        shutdown(h).await;
    }

    /// 追问链的回合边界（`run_chain` 与下一追问回合之间）消费排队的 `SetAgent` —— 否则排在 `request_rx` 里要等整条链跑完（最多 200 回合）。证据：第二个回合的 system prompt 已带 `<role name="reviewer">`。
    #[tokio::test]
    async fn follow_up_turn_edge_applies_queued_set_agent() {
        let _env = FollowUpEnv::unset();
        let Some((repo, log)) = follow_up_fixture("turn_edge_agent") else {
            return;
        };
        let repo_path = repo.0.clone();

        let model = CommitOnEveryCall {
            repo: repo_path.clone(),
            log: Arc::clone(&log),
        };
        let mut h = spawn_app_loop_prelocked_with_roles(
            Box::new(model),
            move |config, tmp| enable_follow_up(config, tmp, &repo_path),
            vec![role_def_for_test("reviewer", Some(vec!["read", "ls"]))],
        )
        .await;

        h.requests.send(prompt("hi")).await.unwrap();
        // 主回合进行中排队切角色：只能在回合边界（下一追问回合之前）生效。
        h.requests
            .send(Request::SetAgent {
                name: Some("reviewer".into()),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view_bounded(&mut h).await;
        let _ = take_view(&mut msgs);

        let requests = log.requests();
        assert_eq!(requests.len(), 2, "主回合 + 追问回合：{requests:?}");
        let first = requests[0].system.as_deref().unwrap_or_default();
        let second = requests[1].system.as_deref().unwrap_or_default();
        assert!(
            !first.contains("<role name=\"reviewer\""),
            "主回合开始时还没切：{first}"
        );
        assert!(
            second.contains("<role name=\"reviewer\""),
            "追问回合的回合边界必须已应用排队的 SetAgent：{second}"
        );

        shutdown(h).await;
    }

    // ------------------------------------------------- 目标（`/goal`）的集成用例

    /// 收卷块的特征串 —— 只可能来自 [`crate::goal_state::GoalState::wrap_up_text`]。
    const WRAP_UP_NEEDLE: &str = "本任务的回合预算已耗尽，现在收尾";

    /// 一条消息是否是带某段文本的 harness 消息。
    fn harness_block(message: &Message, needle: &str) -> bool {
        message.role == Role::Harness && has_text_in(message, needle)
    }

    /// 记下每次模型调用的**请求**并按脚本回包：「问模型要的是哪一次请求」比看出站事件更直接 —— 目标块、追问文案、报账行都是**输入**，事件流看不见（注入走 `append_message`、不发事件）。
    struct ScriptedModel {
        /// `plans[i]` = 第 i 次调用的 `todos` 数组；超出范围 ⇒ 回结束文本。
        plans: Mutex<Vec<serde_json::Value>>,
        log: Arc<CallLog>,
    }

    impl ScriptedModel {
        fn new(plans: Vec<serde_json::Value>, log: Arc<CallLog>) -> Self {
            Self {
                plans: Mutex::new(plans),
                log,
            }
        }
    }

    #[async_trait::async_trait]
    impl Model for ScriptedModel {
        fn model_id(&self) -> &str {
            "scripted"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            self.log.calls.fetch_add(1, Ordering::Relaxed);
            self.log.requests.lock().unwrap().push(request);
            let next = {
                let mut plans = self.plans.lock().unwrap();
                if plans.is_empty() {
                    None
                } else {
                    Some(plans.remove(0))
                }
            };
            match next {
                Some(arguments) => Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ToolCallId("plan".into()),
                            name: "todo".into(),
                            arguments,
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ToolCalls,
                }),
                None => Ok(text_response("ok")),
            }
        }
    }

    /// 把目标推到预算耗尽 —— 200 次 `consume` 是纯内存操作，直接推即可。
    fn exhaust_goal(text: &str) -> crate::goal_state::GoalState {
        let mut g = crate::goal_state::GoalState::new(text.to_string());
        while !g.exhausted() {
            g.consume();
        }
        g
    }

    /// 变异：`push_view` 给 `goal` 传回 `None` ⇒ 设目标后那份 `View.goal` 不是 `Some`。
    #[tokio::test]
    async fn push_view_fills_goal_from_state() {
        let log = Arc::new(CallLog::default());
        let model = MockModel::new("m");
        model.push_text("不该被用到");
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests
            .send(Request::SetGoal {
                text: Some("把测试跑绿".into()),
            })
            .await
            .unwrap();
        let msgs = collect_until_view(&mut h).await;
        let view = msgs
            .iter()
            .find_map(|m| match m {
                Outbound::View(view) => Some(view),
                _ => None,
            })
            .expect("设目标至少应推一份视图");

        let goal = view
            .goal
            .as_ref()
            .expect("生产路径上的 CodingView.goal 必须被填上");
        assert_eq!(goal.text, "把测试跑绿", "goal.text 是目标原文");
        assert_eq!(goal.turns, 0, "新设的目标还没消耗回合");
        assert_eq!(goal.cap, 200, "cap 是唯一上限常量的值");
        let _ = &log;

        shutdown(h).await;
    }

    /// `SetGoal` **不起回合**：它只登记一个验收对象（D-A）。
    #[tokio::test]
    async fn set_goal_does_not_start_turn() {
        let log = Arc::new(CallLog::default());
        let model = MockModel::new("m");
        model.push_text("不该被用到");
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests
            .send(Request::SetGoal {
                text: Some("把测试跑绿".into()),
            })
            .await
            .unwrap();
        let msgs = collect_until_view(&mut h).await;

        // ① 唯一一条出站是确认行（第二条是本请求末尾的 `View`）。
        let [Outbound::Output(note), Outbound::View(_)] = msgs.as_slice() else {
            panic!("设目标只应产出一条确认行，得到 {msgs:?}");
        };
        assert!(
            note.contains("目标已设") && note.contains("200 回合"),
            "确认行必须说明上限：{note}"
        );
        // ② 不得有任何事件信封（有信封 = 回合真的起了）。
        assert!(
            !msgs.iter().any(|m| matches!(m, Outbound::Event(_))),
            "设目标不得起回合：{msgs:?}"
        );
        let _ = &log;

        shutdown(h).await;
    }

    /// 目标块在**回合边界**注入：`Role::Harness`、含 `<goal_brief`、且不重复堆叠。
    #[tokio::test]
    async fn goal_marker_injected_before_prompt_turn() {
        let log = Arc::new(CallLog::default());
        let model = ScriptedModel::new(Vec::new(), Arc::clone(&log));
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests
            .send(Request::SetGoal {
                text: Some("把测试跑绿".into()),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;
        h.requests.send(prompt("开始")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        h.requests.send(prompt("再来")).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        let requests = log.requests();
        // 有目标 + 清单**从未写过** ⇒ `goal::decide` 判据 4 一路 `Push`，这条 `Prompt` 会追到回合预算耗尽 —— 故只断言前两次请求。
        assert!(
            requests.len() >= 2,
            "两条 `Prompt` 至少各起一个回合：{} 次调用",
            requests.len()
        );
        for (i, request) in requests.iter().take(2).enumerate() {
            let hits = request
                .messages
                .iter()
                .filter(|m| harness_block(m, "<goal_brief"))
                .count();
            assert_eq!(
                hits,
                1,
                "第 {} 次请求应恰好带一份目标块（`Role::Harness`）：{:?}",
                i + 1,
                request.messages
            );
        }

        shutdown(h).await;
    }

    /// 记忆索引块在**回合边界**注入：`Role::Harness`、含 `<memory_index`、且**不重复堆叠** —— 第二个 `Prompt` 进来时历史里已有同一份块 ⇒ 哈希判据命中、不再注第二份。
    #[tokio::test]
    async fn memory_index_injected_at_turn_boundary_and_not_stacked() {
        let log = Arc::new(CallLog::default());
        let model = ScriptedModel::new(Vec::new(), Arc::clone(&log));
        let mut h = spawn_app_loop_full(
            Box::new(model),
            false,
            Vec::new(),
            |_, _| {},
            |b| b,
            |_| None,
            None,
            false,
            false,
            false,
            Some(vec![ys_tools_memory::MemoryEntry::new(
                "build-rule",
                "构建用 ./scripts/cargo-build.sh，别用裸 cargo",
            )]),
            Vec::new(),
        )
        .await;

        h.requests.send(prompt("开始")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        h.requests.send(prompt("再来")).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        let requests = log.requests();
        assert!(requests.len() >= 2, "两条 `Prompt` 至少各起一个回合");
        for (i, request) in requests.iter().take(2).enumerate() {
            let hits = request
                .messages
                .iter()
                .filter(|m| harness_block(m, "<memory_index"))
                .count();
            assert_eq!(
                hits,
                1,
                "第 {} 次请求应恰好带一份记忆索引块（`Role::Harness`）：{:?}",
                i + 1,
                request.messages
            );
        }
        assert!(
            has_text(&requests[0], "build-rule"),
            "索引块里必须有那条记忆的 id：{:?}",
            requests[0].messages
        );

        shutdown(h).await;
    }

    /// 开关关（空 store + `memory_enabled = false`）⇒ 回合边界永不注入记忆块。
    #[tokio::test]
    async fn memory_disabled_never_injects() {
        let log = Arc::new(CallLog::default());
        let model = ScriptedModel::new(Vec::new(), Arc::clone(&log));
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests.send(prompt("开始")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let requests = log.requests();
        assert!(!requests.is_empty());
        assert!(!has_text(&requests[0], "<memory_index"));

        shutdown(h).await;
    }

    /// `/goal clear` ⇒ 此后起回合**不再**注入目标块。
    #[tokio::test]
    async fn goal_cleared_removes_marker() {
        let log = Arc::new(CallLog::default());
        let model = ScriptedModel::new(Vec::new(), Arc::clone(&log));
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests
            .send(Request::SetGoal {
                text: Some("把测试跑绿".into()),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;
        h.requests
            .send(Request::SetGoal { text: None })
            .await
            .unwrap();
        let cleared = collect_until_view(&mut h).await;
        assert!(
            matches!(cleared.as_slice(), [Outbound::Output(t), ..] if t.contains("目标已作废")),
            "作废必须回一句确认：{cleared:?}"
        );

        h.requests.send(prompt("继续")).await.unwrap();
        let _ = collect_until_view(&mut h).await;

        let requests = log.requests();
        assert_eq!(requests.len(), 1, "只有 `Prompt` 起回合");
        assert!(
            !requests[0]
                .messages
                .iter()
                .any(|m| has_text_in(m, "<goal_brief")),
            "作废之后不得再注入目标块：{:?}",
            requests[0].messages
        );

        shutdown(h).await;
    }

    /// 预算耗尽 ⇒ **再跑一个收卷回合，且不再计数**（端到端，走真实预算路径跑到 `GOAL_TURN_CAP`）：收卷块真的进了模型请求、它之前的最后一次报账是「已用 200/200」（绝不出现 201/200）、收卷之后就停。
    #[tokio::test]
    async fn wrap_up_turn_runs_and_does_not_consume() {
        const CAP: u32 = crate::goal_state::GOAL_TURN_CAP;
        // 前提：探测串确实来自收卷块，且它不带任何预算读数。
        let probe = exhaust_goal("把测试跑绿");
        assert!(probe.wrap_up_text().contains(WRAP_UP_NEEDLE));
        assert_eq!(probe.turns(), CAP, "前提：预算已耗尽");

        let log = Arc::new(CallLog::default());
        let model = ScriptedModel::new(Vec::new(), Arc::clone(&log));
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests
            .send(Request::SetGoal {
                text: Some("把测试跑绿".into()),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;
        // 报账（D-B）走 `lines` ⇒ `Outbound::Output`，**不进 `ModelRequest`** ⇒ 观察面必须是出站流。
        h.requests.send(prompt("开始")).await.unwrap();
        let turn = collect_until_view(&mut h).await;
        // 收卷之后目标仍保留 ⇒ 再问一句就会起**新**任务（又跑满一整轮），故用 `/goal clear` 结束追踪。
        h.requests
            .send(Request::SetGoal { text: None })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;

        let requests = log.requests();
        let wrap_at = requests
            .iter()
            .position(|r| has_text(r, WRAP_UP_NEEDLE))
            .expect("收卷回合必须真的作为输入发出（请求里应有收卷块）");
        // ① 收卷在最末：它之后不得再有调用。
        assert_eq!(
            wrap_at,
            requests.len() - 1,
            "收卷回合之后不得再起回合：共 {} 次调用",
            requests.len()
        );
        // ② 首回合 + 200 个追问回合 + 1 个收卷回合。
        assert_eq!(
            requests.len() as u32,
            CAP + 2,
            "应为 1 首回合 + {CAP} 追问 + 1 收卷"
        );
        // ③ 报账只在 `Outbound::Output` 里：收卷后的报账是「目标未达成」形态，**不得**出现 201（那意味着收卷回合也 `consume()` 了一次）。
        let outputs: Vec<&str> = turn
            .iter()
            .filter_map(|m| match m {
                Outbound::Output(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            outputs
                .iter()
                .any(|t| t.contains(&format!("已用 {CAP}/{CAP} 回合"))),
            "追问回合必须逐回合报账到 {CAP}/{CAP}：{outputs:?}"
        );
        assert!(
            outputs
                .iter()
                .any(|t| t.contains(&format!("已用 {CAP} 回合，已请求收尾"))),
            "收卷回合收场时必须报一次「已请求收尾」：{outputs:?}"
        );
        assert!(
            !outputs.iter().any(|t| t.contains("已用 201")),
            "收卷回合不得计入预算：{outputs:?}"
        );

        shutdown(h).await;
    }

    /// 预算耗尽时收卷回合的**输入形态**：带目标原文、带独立标记、不含任何预算读数。
    #[test]
    fn wrap_up_input_shape() {
        let goal = exhaust_goal("把测试跑绿");
        let text = goal.wrap_up_text();

        assert!(
            text.contains("把测试跑绿"),
            "收卷块必须逐字引用目标原文：{text}"
        );
        assert!(
            !text.contains("<goal_brief"),
            "收卷块不得冒用目标块的标记（注入判据靠它判『历史里已经有』）：{text}"
        );
        assert!(
            !text.chars().any(|c| c.is_ascii_digit()),
            "收卷块不得含数字（回合序号 / 剩余预算）：{text}"
        );
        assert_eq!(goal.turns(), 200, "生成收卷块不得改变计数");
    }

    /// 预算耗尽 + 清单仍有 open 项 ⇒ 请求收卷；用户取消 ⇒ **不**请求收卷。
    #[test]
    fn exhausted_goal_asks_for_wrap_up_only_on_push() {
        let store = ys_tools_todo::TodoStore::open(None);
        store
            .apply(vec![ys_tools_todo::TodoItem::new(
                "还在做",
                ys_tools_todo::TodoStatus::InProgress,
            )])
            .unwrap();
        let goal = exhaust_goal("把测试跑绿");
        let result = |stop_reason| {
            Ok(ys_loop::RunResult {
                stop_reason,
                usage: ys_core::Usage::default(),
                cache_reading: None,
                compaction_usage: ys_core::Usage::default(),
                rounds: 1,
                final_message: None,
            })
        };

        let mut state = crate::turn_advance::AdvanceState::new();
        assert_eq!(
            crate::turn_advance::advance(
                &store,
                &mut state,
                &result(StopReason::Completed),
                false,
                None,
                None,
                Some(&goal),
                false,
            ),
            crate::turn_advance::Advance::FinalReport,
            "预算耗尽 + 清单仍有 open 项 ⇒ 先收卷"
        );

        let mut state = crate::turn_advance::AdvanceState::new();
        assert!(
            matches!(
                crate::turn_advance::advance(
                    &store,
                    &mut state,
                    &result(StopReason::Cancelled),
                    false,
                    None,
                    None,
                    Some(&goal),
                    false,
                ),
                crate::turn_advance::Advance::Stop(ys_protocol::StopCause::Aborted)
            ),
            "用户取消直接收场，不得改写成收卷"
        );
    }

    /// 达成时的清单快照：**在清单被清空之前**落到 transcript，让用户看得见「干完的是哪几件」（R1 的缓解 —— 达成判据就是清单清空，模型写三行简陋清单也能宣告完成）；`TodoStore::apply` 在全终态时清空列表，故快照必须在判定成立**之前**取。
    #[test]
    fn final_plan_snapshot_lists_items_with_status() {
        let store = ys_tools_todo::TodoStore::open(None);
        store
            .apply(vec![
                ys_tools_todo::TodoItem::new(
                    "改掉 flaky 断言",
                    ys_tools_todo::TodoStatus::Completed,
                ),
                ys_tools_todo::TodoItem::new("补回归用例", ys_tools_todo::TodoStatus::Pending),
            ])
            .expect("测试用的清单应被接受");

        let lines = final_plan_snapshot(&store);

        assert_eq!(lines.len(), 3, "标题 + 两项：{lines:?}");
        assert!(
            lines[0].contains("共 2 项"),
            "首行要报总数（用户一眼看得出退化程度）：{lines:?}"
        );
        assert!(
            lines[1].contains("改掉 flaky 断言")
                && lines[1].contains(ys_tools_todo::TodoStatus::Completed.as_str()),
            "每项要带状态名（与落盘同源）：{lines:?}"
        );
        assert!(
            lines[2].contains("补回归用例")
                && lines[2].contains(ys_tools_todo::TodoStatus::Pending.as_str()),
            "未完成的项同样落进快照 —— 它是「还剩什么」的交代：{lines:?}"
        );
    }

    /// 空清单不凭空多一行标题（调用方直接 `extend`，无内容就不该有输出）。
    #[test]
    fn final_plan_snapshot_empty_leaves_no_trace() {
        let store = ys_tools_todo::TodoStore::open(None);
        assert!(
            final_plan_snapshot(&store).is_empty(),
            "没有清单就不该凭空多一行标题"
        );
    }

    // 这一组是**单元**测试：直接调函数、不起循环 —— 起循环能验证的是「回合内推了几条」，这里验证的是**三条判据本身**（基线 / 变更 / 节流）。

    /// 造一个纯内存清单（`open(None)` ⇒ 不落盘）：全 `Pending` 项满足 `apply` 的两条硬规则，灌进去的顺序就是 `snapshot()` 的顺序。
    fn panel_todo_store(
        items: Vec<ys_tools_todo::TodoItem>,
    ) -> std::sync::Arc<ys_tools_todo::TodoStore> {
        let store = ys_tools_todo::TodoStore::open(None);
        store.apply(items).expect("纯 `Pending` 清单必然被接受");
        store
    }

    /// 一条待办 —— 保证 `panel_view` 的投影与「空清单」逐字不同。
    fn panel_one_todo() -> Vec<ys_tools_todo::TodoItem> {
        vec![ys_tools_todo::TodoItem::new(
            "改掉 flaky 断言",
            ys_tools_todo::TodoStatus::Pending,
        )]
    }

    /// 侧栏测试的基线视图：「每回合才变」的字段取独特值（`turn_count == 7`），用来证明推送是「替换已发视图的一个字段」而非重拍整份快照。
    fn panel_base_view() -> CodingView {
        CodingView {
            turn_count: 7,
            executed: Duration::from_secs(42),
            message_count: 7,
            ..CodingView::default()
        }
    }

    /// 断言信道当前**零推送**（`Empty`）。
    fn assert_no_push(rx: &mut mpsc::Receiver<Outbound<CodingView>>) {
        match rx.try_recv() {
            Err(mpsc::error::TryRecvError::Empty) => {}
            other => panic!("此处不应推送，得到 {other:?}"),
        }
    }

    /// 取回唯一那条被推的 `Outbound::View`。
    fn take_pushed_view(rx: &mut mpsc::Receiver<Outbound<CodingView>>) -> CodingView {
        match rx.try_recv() {
            Ok(Outbound::View(view)) => view,
            other => panic!("应推出一条 View，得到 {other:?}"),
        }
    }

    /// 防的是「没有基线也硬推」：硬推出来的是**没有 Chat / 输入框上下文**的残次视图 —— 那份基线只能由 `build_view` 产出，而回合中不调它。
    #[tokio::test]
    async fn push_panel_if_changed_sends_nothing_without_baseline() {
        let store = panel_todo_store(panel_one_todo());
        let (tx, mut rx) = mpsc::channel::<Outbound<CodingView>>(8);

        let mut last_view: Option<CodingView> = None;
        let mut last_panel: Option<PanelView> = None;
        // 节流窗口已过 ⇒ 唯一能挡住推送的只剩「没有基线」这一条。
        let mut last_push = Instant::now() - PANEL_THROTTLE;

        push_panel_if_changed(
            &store,
            None,
            &mut last_view,
            &mut last_panel,
            &mut last_push,
            &tx,
        )
        .await
        .expect("UI 未收摊，不应失败");

        assert_no_push(&mut rx);
        assert!(
            last_panel.is_none(),
            "没推送就不得写基线（写了下次会拿它当「已发内容」而静默丢弃）"
        );
    }

    /// 防的是「回合中调 `build_view_with_loop` 重拍整份快照」：重拍会把 `turn_count` / `executed` 变成当前真实值（0 / 0）而不是基线里的 7 / 42s。
    #[tokio::test]
    async fn push_panel_if_changed_matches_snapshot_without_rebuilding() {
        let store = panel_todo_store(panel_one_todo());
        let (tx, mut rx) = mpsc::channel::<Outbound<CodingView>>(8);

        let base = panel_base_view();
        let mut last_view = Some(base.clone());
        let mut last_panel: Option<PanelView> = None;
        let mut last_push = Instant::now() - PANEL_THROTTLE;

        push_panel_if_changed(
            &store,
            None,
            &mut last_view,
            &mut last_panel,
            &mut last_push,
            &tx,
        )
        .await
        .expect("UI 未收摊，不应失败");

        let view = take_pushed_view(&mut rx);
        assert_eq!(view.panel.todos.len(), 1, "侧栏必须反映新增的那条 todo");
        assert_eq!(view.turn_count, 7, "推送不得重跑快照构建（回合数会归零）");
        assert_eq!(view.executed, base.executed, "执行时长必须与基线逐字相同");
        assert_eq!(view.message_count, base.message_count, "历史条数同理");
    }

    /// 防的是「无变化也推」：一次批量 todo apply 连跳多次 `revision`，每次都推整份快照会淹没 UI 信道。
    #[tokio::test]
    async fn push_panel_if_changed_is_silent_when_panel_unchanged() {
        // 空清单 ⇒ 投影恒为空 panel，两次调用逐字相同。
        let store = panel_todo_store(Vec::new());
        let (tx, mut rx) = mpsc::channel::<Outbound<CodingView>>(8);

        let base = panel_base_view();
        let mut last_view = Some(base);
        let mut last_panel: Option<PanelView> = None;
        let mut last_push = Instant::now() - PANEL_THROTTLE;

        // 第一次：`last_panel` 从 `None` 变 `Some(空 panel)` ⇒ 应当推一条。
        push_panel_if_changed(
            &store,
            None,
            &mut last_view,
            &mut last_panel,
            &mut last_push,
            &tx,
        )
        .await
        .expect("UI 未收摊，不应失败");
        let first = take_pushed_view(&mut rx);
        assert!(first.panel.todos.is_empty(), "空清单的首次推送仍是空侧栏");
        assert!(last_panel.is_some(), "推过之后基线必须建立");

        // **手工推进 `last_push`**：否则两条判据都会挡住推送，删掉变更检测那半边也照样绿。
        last_push = Instant::now() - PANEL_THROTTLE;
        push_panel_if_changed(
            &store,
            None,
            &mut last_view,
            &mut last_panel,
            &mut last_push,
            &tx,
        )
        .await
        .expect("UI 未收摊，不应失败");

        assert_no_push(&mut rx);
    }

    /// 防的是「节流窗口内也推」，以及更隐蔽的一条：**被节流时顺手更新 `last_panel`** —— 那样这次变化再也不会被推。
    #[tokio::test]
    async fn push_panel_if_changed_respects_throttle() {
        let store = panel_todo_store(panel_one_todo());
        let (tx, mut rx) = mpsc::channel::<Outbound<CodingView>>(8);

        let base = panel_base_view();
        let mut last_view = Some(base);
        let mut last_panel: Option<PanelView> = None;
        // 刚推过整份视图 ⇒ 落在节流窗口内。
        let mut last_push = Instant::now();

        push_panel_if_changed(
            &store,
            None,
            &mut last_view,
            &mut last_panel,
            &mut last_push,
            &tx,
        )
        .await
        .expect("UI 未收摊，不应失败");

        assert_no_push(&mut rx);
        assert!(
            last_panel.is_none(),
            "被节流时不得更新基线 —— 否则这次变化永久丢失"
        );

        // 节流只是**丢弃**、不安排下一次 ⇒ 手**工**把时刻推回窗口外（`sleep` 300ms 会让用例又慢又不稳）。
        last_push = Instant::now() - PANEL_THROTTLE;
        push_panel_if_changed(
            &store,
            None,
            &mut last_view,
            &mut last_panel,
            &mut last_push,
            &tx,
        )
        .await
        .expect("UI 未收摊，不应失败");

        let view = take_pushed_view(&mut rx);
        assert_eq!(view.panel.todos.len(), 1, "窗口过后必须补推这次变化");
    }

    // G7（设计 `tui-right-panel` §8）：本节是这一组里**唯一走真实 run loop** 的用例 —— 单测证明不了 `run_turn_once` 里的两处调用点还挂着（把调用点整段删掉，那些单测照样全绿）。

    /// 一个**脏工具**：唯一作用是 `TodoStore::apply` 改清单，模拟模型在回合中调 `todo`（不经真实工具：它还要解析 JSON、渲染回喂文本，与本用例无关）。
    struct TodoWritingTool {
        store: Arc<OnceLock<Arc<ys_tools_todo::TodoStore>>>,
    }

    #[async_trait::async_trait]
    impl ys_tool::Tool for TodoWritingTool {
        fn spec(&self) -> ys_tool::ToolSpec {
            ys_tool::ToolSpec::new(
                "write_todo",
                "测试用：写一份清单",
                serde_json::json!({"type": "object", "properties": {}}),
            )
        }

        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ys_tool::ToolContext<'_>,
        ) -> Result<ys_core::ToolResult, ys_tool::ToolError> {
            let store = self.store.get().expect("测试必须在起回合之前注入清单句柄");
            store
                .apply(panel_one_todo())
                .expect("纯 `Pending` 清单必然被接受");
            Ok(ys_core::ToolResult::text("清单已写", false))
        }
    }

    /// 两轮模型：第 1 轮回一个调 `write_todo` 的 tool call，第 2 轮**等门**再回文本 —— 门控让「回合进行中」这个窗口攥在测试手里；门只等一次（`gate` 取走即 `None`），否则追问回合会排队等。
    struct ToolThenGatedModel {
        calls: Mutex<u32>,
        gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[async_trait::async_trait]
    impl Model for ToolThenGatedModel {
        fn model_id(&self) -> &str {
            "tool-then-gated"
        }

        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            let n = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if n == 1 {
                return Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ToolCallId("call-write-todo".into()),
                            name: "write_todo".into(),
                            arguments: serde_json::json!({}),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ToolCalls,
                });
            }
            // 后续轮（含第 2 轮与任何补跑轮）：取一次门，然后收尾。
            let gate = self.gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            Ok(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    /// G7：**回合中**改清单 ⇒ 至少一条带新 `panel` 的 `View` 抵达 UI，且它的 `turn_count` 仍是推送**前**的基线值（不重拍快照）、比该回合的 `RunFinished` **更早**抵达；清单由模型在第一轮真调工具改出来，不是测试线程直接调函数。
    #[tokio::test]
    async fn app_loop_pushes_panel_during_turn_when_todos_change() {
        let store_slot = Arc::new(OnceLock::new());
        let tool = TodoWritingTool {
            store: Arc::clone(&store_slot),
        };

        // 带一个门控的模型：第 1 轮调工具（改清单），第 2 轮**等测试发话**才收尾 —— 不必靠时序赌博。
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        let model = ToolThenGatedModel {
            calls: Mutex::new(0),
            gate: Mutex::new(Some(gate_rx)),
        };

        let mut h = spawn_app_loop_full(
            Box::new(model),
            false,
            Vec::new(),
            |_, _| {},
            |b| b.tools(vec![Box::new(tool)]),
            |_| None,
            None,
            false,
            false,
            false,
            None,
            Vec::new(),
        )
        .await;

        // 清单与 app 循环是**同一个 `Arc`** ⇒ 工具写进去的条目就是 `push_panel_if_changed` 读的那一份。
        assert!(
            store_slot.set(Arc::clone(&h.todo)).is_ok(),
            "此处只注入一次"
        );

        h.requests.send(prompt("hi")).await.unwrap();

        // 守住「回合仍在进行」这个窗口（模型正卡在门控上），收集这期间抵达的 `View`。
        let mut during_turn = Vec::new();
        loop {
            let m = tokio::time::timeout(TIMEOUT, h.outbound.recv())
                .await
                .expect(
                    "首个回合内没收到带 todo 的 View（且回合仍卡在门控上）：\
                     回合中的侧栏推送缺失 —— 两种原因会造成它：\
                     ① 事件臂里那处 push_panel_if_changed 不在了；\
                     ② 基线不是以 Some(view0) 起步（首个回合内无处可推）",
                )
                .expect("app 循环不应提前收摊");
            match &m {
                Outbound::View(v) if !v.panel.todos.is_empty() => {
                    during_turn.push(v.clone());
                    break;
                }
                Outbound::View(_) => {}
                // 回合已终局 —— 不能放过：那就不是「回合中可见」了。
                Outbound::Event(env)
                    if matches!(
                        env.event,
                        AgentEvent::RunFinished { .. } | AgentEvent::RunFailed { .. }
                    ) =>
                {
                    panic!("终局事件已到，期间的出站里仍没有带 todo 的 View：回合中推送缺失")
                }
                _ => {}
            }
        }

        let pushed = during_turn.pop().expect("上方循环已保证有一条");
        assert_eq!(pushed.panel.todos.len(), 1, "侧栏必须反映回合中新写的清单");
        assert_eq!(
            pushed.turn_count, 0,
            "回合中推送只替换 `panel`，不得重拍快照（重拍会带上本回合的 1）"
        );

        // 放行模型收尾。**先清清单**：`decide` 的判据 5 是「还有 open 项 ⇒ 再起一轮」，留着那条 open 项会让追问循环一直跑下去。
        h.todo
            .apply(vec![ys_tools_todo::TodoItem::new(
                "改掉 flaky 断言",
                ys_tools_todo::TodoStatus::Completed,
            )])
            .expect("把既有项标为完成必然被接受");
        gate_tx.send(()).ok();
        let rest = collect_until_view(&mut h).await;
        assert!(
            rest.iter().any(|m| matches!(
                m,
                Outbound::Event(env) if matches!(env.event, AgentEvent::RunFinished { .. })
            )),
            "放行后本回合必须以 `RunFinished` 收场"
        );
        shutdown(h).await;
    }

    // ─────────────────────────── `! command`（RunShell） ───────────────────────────

    /// `! command` 进会话的正文形状：首行命令原文、空行、输出。
    #[test]
    fn shell_harness_text_keeps_command_and_blank_line() {
        let text = shell_harness_text("ls", "a\nb");
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("ls"), "首行必须是命令原文：{text:?}");
        assert_eq!(lines.next(), Some(""), "命令与输出之间必须空行：{text:?}");
        assert!(
            text.ends_with("a\nb"),
            "输出必须原样出现在空行之后：{text:?}"
        );
    }

    /// 空输出也不得塌成一行 —— 模型要能看出「命令跑过但没输出」。
    #[test]
    fn shell_harness_text_keeps_blank_line_for_empty_output() {
        let text = shell_harness_text("ls", "");
        assert_eq!(text, "ls\n\n", "空输出必须保留分隔空行：{text:?}");
    }

    /// `! command` 真能通过 `BashTool` 执行（复用既有执行器）；与生产分支同规：挂本地边界源与预算。
    #[tokio::test]
    async fn bash_tool_runs_shell_command_in_workspace() {
        let tmp = TempDir::new("run_shell");
        let boundary = QueueBoundarySource::new();
        let tool = run_shell_tool(&tmp.0, &ys_tools_basic::Exec::unsandboxed());
        let ctx = run_shell_tool_context(&boundary, &tmp.0);
        use ys_tool::Tool as _;
        let result = tool
            .call(serde_json::json!({ "command": "echo hi" }), ctx)
            .await
            .unwrap();
        assert!(
            result.content.contains("hi"),
            "输出应含 hi：{:?}",
            result.content
        );
    }

    /// 生产分支的上下文必须挂上**预算**（挡「不取消但命令卡住」）与**边界源**（让取消能走到「杀整个进程组」）。
    #[test]
    fn run_shell_tool_context_mounts_budget_and_boundary() {
        let boundary = QueueBoundarySource::new();
        let ctx = run_shell_tool_context(&boundary, Path::new("."));
        assert_eq!(
            ctx.tool_budget,
            Some(Duration::from_secs(300)),
            "预算须与模型侧 `bash_timeout` 缺省 300s 同源"
        );
        assert!(
            ctx.boundary.is_some(),
            "必须挂本地边界源，否则取消只能靠 drop future（孙进程成孤儿）"
        );
    }

    /// `! command` 的执行器必须拿到沙箱：`ro` 档写 workspace 与临时目录之外必须报 `sandbox denied:`。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn run_shell_tool_runs_under_sandbox() {
        use crate::test_env::env_lock;

        let tmp = TempDir::new("run_shell_sandbox");
        let ws = tmp.0.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // 锁只圈住 env 改写与构建（不跨 await，`MutexGuard` 非 `Send`）。
        let (tool, outside) = {
            let _guard = env_lock();
            let (probe, _) = ys_tools_basic::Exec::detect(&ws, Some("ro"));
            if probe.sandbox().is_none() {
                // macOS 上 `sandbox-exec` 缺失即真失败，不得静默跳过。
                if cfg!(target_os = "macos") {
                    panic!("macOS 必须能构造沙箱（/usr/bin/sandbox-exec 缺失？）");
                }
                return;
            }
            // 目标必须落 workspace 与 TMPDIR 之外（两平台都把 TMPDIR 列为可写）。
            let outside = crate::test_env::outside_tmpdir("run_shell_sandbox_probe");
            let _ = std::fs::remove_file(&outside);
            (run_shell_tool(&ws, &probe), outside)
        };

        let boundary = QueueBoundarySource::new();
        let ctx = run_shell_tool_context(&boundary, &ws);
        use ys_tool::Tool as _;
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            tool.call(
                serde_json::json!({ "command": format!("echo x > '{}'", outside.display()) }),
                ctx,
            ),
        )
        .await
        .expect("沙箱内命令不得挂起")
        .expect("沙箱拒绝走结果，不是 ToolError");
        assert!(
            result.content.contains("沙箱拒绝："),
            "`! command` 的执行器必须挂上沙箱（否则直通、静默写出 workspace）；实际：{}",
            result.content
        );

        let _ = std::fs::remove_file(&outside);
    }

    /// 端到端：`RunShell` 不起回合，出站有输出，会话末尾多一条 `Role::Harness`；模型**没有**预写响应 ⇒ 本分支若意外起回合，`MockModel` 会 panic。
    #[tokio::test]
    async fn run_shell_executes_without_a_turn() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        h.requests
            .send(Request::RunShell {
                command: "echo hi".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        assert!(
            events_of(&msgs).is_empty(),
            "RunShell 不得产生任何回合事件（尤其是 RoundStarted）：{msgs:?}"
        );
        let out = output_text(&msgs);
        assert!(out.contains("hi"), "出站输出应含命令结果：{out:?}");

        let text = last_session_text(&h);
        assert!(
            text.starts_with("echo hi\n\n"),
            "首行应是命令原文：{text:?}"
        );
        assert!(text.contains("hi"), "会话消息应含命令输出：{text:?}");
    }

    /// `RequestStarted` 必须在**命令输出之前**出现在出站流里：它让 UI 在命令执行期间处于在飞态，Esc 才取消得了可能跑满 300s 的命令。
    #[tokio::test]
    async fn run_shell_emits_request_started_before_output() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        h.requests
            .send(Request::RunShell {
                command: "echo hi".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let started = msgs
            .iter()
            .position(|m| matches!(m, Outbound::RequestStarted))
            .unwrap_or_else(|| panic!("RunShell 必须先发 RequestStarted：{msgs:?}"));
        let output = msgs
            .iter()
            .position(|m| matches!(m, Outbound::Output(_)))
            .unwrap_or_else(|| panic!("RunShell 仍须发输出：{msgs:?}"));
        assert!(
            started < output,
            "RequestStarted 必须在输出之前（先亮在飞位、再跑命令）：started={started} output={output} {msgs:?}"
        );
    }

    /// 非零退出：`BashTool` 把它包成 `Ok(is_error: true)`，正文末行是退码行 —— 这类「命令自己失败」必须与「工具故障」（`Err` ⇒ `run_shell_error_text`）措辞区分，否则模型会把前者误报成「工具挂了」。
    /// 退出码 3 的命令：unix `sh -c 'exit 3'`，Windows `cmd /C "exit /b 3"`（同一个 shell 语义）。
    fn nonzero_command() -> &'static str {
        if cfg!(windows) { "exit /b 3" } else { "sh -c 'exit 3'" }
    }

    /// 成功且无输出的命令。
    fn silent_command() -> &'static str {
        if cfg!(windows) { "rem" } else { "true" }
    }

    #[tokio::test]
    async fn run_shell_nonzero_exit_still_records_output() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        h.requests
            .send(Request::RunShell {
                command: nonzero_command().into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let out = output_text(&msgs);
        assert!(
            out.contains("命令以退出码 3 结束"),
            "非零退出应给出退码行：{out:?}"
        );
        let text = last_session_text(&h);
        assert!(
            text.contains("命令以退出码 3 结束"),
            "会话消息也应含退码行（模型才能知道命令失败）：{text:?}"
        );
    }

    /// 空输出也必须**发一条** `Output`（内容就是 `(no output)`）—— 否则用户敲完 `!true` 屏幕上什么都不动。
    #[tokio::test]
    async fn run_shell_empty_output_still_emits_output() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        h.requests
            .send(Request::RunShell {
                command: silent_command().into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let out = output_text(&msgs);
        assert!(
            out.contains("(no output)"),
            "空输出仍须发一条 Output：{out:?}"
        );
        let text = last_session_text(&h);
        assert_eq!(
            text,
            format!("{}\n\n", silent_command()),
            "会话消息应保留空输出分段（命令跑过但没输出）：{text:?}"
        );
    }

    /// 命令先报出孙进程 pid 再挂住，让测试能按 pid 判活 —— 只看文案的话，「孤儿进程」这个 bug 修与不修逐字相同；取消必须走「杀整个进程组」而不是 drop future（`kill_on_drop` 只杀直接子进程）。
    #[cfg(unix)]
    #[tokio::test]
    async fn run_shell_abort_cancels_and_still_records_a_message() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop(Box::new(model), true, Vec::new()).await;

        let pid_file = h.temp_path("grandchild.pid");
        let secs = 30;
        let marker = format!("sleep {secs}");
        // panic 路径也不留孤儿
        let _guard = OrphanGuard::new(&pid_file, &marker);

        h.requests
            .send(Request::RunShell {
                command: format!("sleep {secs} & echo $! > '{}'; wait", pid_file.display()),
            })
            .await
            .unwrap();

        // 等命令真的起来（pid 落盘）再按 Esc —— 否则可能取消在一个还没 fork 的 shell 上
        let pid = read_pid_file(&pid_file).await;
        h.boundaries.send(Boundary::Abort).await.unwrap();

        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        let out = output_text(&msgs);
        assert!(out.contains("已取消"), "应给出取消文案：{out:?}");

        let text = last_session_text(&h);
        assert!(text.contains("取消"), "正文应说明命令被取消：{text:?}");

        // 工具走的是「杀进程组」而非 `kill_on_drop`，正常应秒级消失；没消失则先 `kill -9` 清场（不留垃圾进程）再断言失败。
        let gone = wait_pid_gone(pid, &marker, Duration::from_secs(2)).await;
        if !gone {
            kill_if_alive(pid, &marker);
            panic!("取消后孙进程（pid {pid}）仍存活 ⇒ 取消没走到「杀整个进程组」");
        }
    }

    /// 按 pid 判活：`None` = 无法判定（**不可**当成已死）。
    #[cfg(unix)]
    fn pid_alive(pid: u32, marker: &str) -> Option<bool> {
        use ys_tools_basic::proc_state::{ProcState, proc_cmdline, proc_state};
        match proc_state(pid) {
            ProcState::Gone | ProcState::Zombie => Some(false),
            ProcState::Unknown => None,
            ProcState::Running => Some(
                proc_cmdline(pid)
                    .map(|cmd| cmd.contains(marker))
                    .unwrap_or(false),
            ),
        }
    }

    /// 只在按标记确认过身份时才 `kill -9`（不误伤 pid 已复用的无关进程）。
    #[cfg(unix)]
    fn kill_if_alive(pid: u32, marker: &str) {
        if pid_alive(pid, marker) != Some(true) {
            return;
        }
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }

    /// 轮询等进程消失（僵尸算消失：[`pid_alive`] 已把它归零）。
    #[cfg(unix)]
    async fn wait_pid_gone(pid: u32, marker: &str, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            match pid_alive(pid, marker) {
                Some(false) => return true,
                Some(true) => {}
                None => return false,
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// 等 pid 文件出现并读出 pid（上限 3s）。
    #[cfg(unix)]
    async fn read_pid_file(path: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(text) = tokio::fs::read_to_string(path).await
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "孙进程 pid 文件始终没出现：{}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 测试结束（含 panic）时清掉残留孙进程。
    #[cfg(unix)]
    struct OrphanGuard {
        pid_file: PathBuf,
        marker: String,
    }

    #[cfg(unix)]
    impl OrphanGuard {
        fn new(pid_file: &Path, marker: &str) -> Self {
            Self {
                pid_file: pid_file.to_path_buf(),
                marker: marker.to_string(),
            }
        }
    }

    #[cfg(unix)]
    impl Drop for OrphanGuard {
        fn drop(&mut self) {
            // panic 展开时不能再 await ⇒ 同步清理
            let Ok(text) = std::fs::read_to_string(&self.pid_file) else {
                return;
            };
            let Ok(pid) = text.trim().parse::<u32>() else {
                return;
            };
            kill_if_alive(pid, &self.marker);
        }
    }

    /// 会话文件末尾那条消息的正文，并断言它是 `Role::Harness`。
    fn last_session_text(h: &Harness) -> String {
        let path = h.session_path.get().expect("持久 harness 应有会话文件");
        let content = std::fs::read_to_string(&path).unwrap();
        let last = content
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .expect("会话文件应有内容");
        let msg: Message = serde_json::from_str(last).unwrap();
        assert_eq!(
            msg.role,
            Role::Harness,
            "末尾消息必须是 harness 输入：{msg:?}"
        );
        match msg.content.first() {
            Some(ContentBlock::Text { text }) => text.clone(),
            other => panic!("应为文本块，得到 {other:?}"),
        }
    }

    /// 合成角色定义（不落盘）：`SetAgent` / 角色投影用例用。
    fn role_def_for_test(name: &str, tools: Option<Vec<&str>>) -> crate::roles::RoleDef {
        crate::roles::RoleDef {
            name: name.to_string(),
            label: name.to_string(),
            description: format!("{name} role"),
            tools: tools.map(|list| list.into_iter().map(str::to_string).collect()),
            model: None,
            effort: None,
            prompt: format!("You are the {name}."),
            path: PathBuf::from(format!("/tmp/roles/{name}/AGENT.md")),
            scope: crate::skills::Scope::Project,
        }
    }

    /// **M6**：`/agent nope` 未知角色 ⇒ 一行提示，状态（角色 / 视图 / 历史）**一字不动**；ET0：`Some("general")` 归一（不报未知）。
    #[tokio::test]
    async fn set_agent_unknown_is_reported_without_state_change() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop_with_roles(
            Box::new(model),
            vec![role_def_for_test("reviewer", Some(vec!["read", "ls"]))],
        )
        .await;

        // 首个请求就发未知名：`Output` + 刷新后的 `View` 一并回来。
        h.requests
            .send(Request::SetAgent {
                name: Some("nope".into()),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let out = msgs
            .iter()
            .find_map(|m| match m {
                Outbound::Output(text) => Some(text.clone()),
                _ => None,
            })
            .expect("未知角色必须有一行提示");
        assert!(out.contains("未知角色") && out.contains("nope"), "{out}");
        let view = take_view(&mut msgs);
        assert_eq!(view.agent.current, None, "未知名不得改当前角色");
        assert_eq!(
            view.agent
                .agents
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            vec!["general", "plan", "reviewer"],
            "UI 角色清单：general + 内置 plan + 自定义按名升序"
        );

        // ET0：`Some("general")` 归一为回 general（不该报「未知角色 general」）。
        h.requests
            .send(Request::SetAgent {
                name: Some("general".into()),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let out = msgs
            .iter()
            .find_map(|m| match m {
                Outbound::Output(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        assert!(
            !out.contains("未知角色"),
            "general 必须归一，不得报未知：{out}"
        );
        let view = take_view(&mut msgs);
        assert_eq!(view.agent.current, None);
    }

    /// 切到内置 `plan`：必成功（不再有沙箱 fail-closed），且不得报「未知角色」。
    #[tokio::test]
    async fn set_agent_builtin_plan_switches() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop_with_roles(Box::new(model), Vec::new()).await;

        h.requests
            .send(Request::SetAgent {
                name: Some("plan".into()),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let out = msgs
            .iter()
            .find_map(|m| match m {
                Outbound::Output(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let view = take_view(&mut msgs);
        assert!(
            !out.contains("未知角色"),
            "plan 是内置角色，不得报未知：{out}"
        );
        assert_eq!(
            view.agent.current.as_deref(),
            Some("plan"),
            "plan 必须切得过去（out={out}）"
        );
    }

    /// `/plan` 无参：只切角色，**不起回合**（无任何事件，也没有用户消息进历史）。
    #[tokio::test]
    async fn plan_without_task_switches_and_runs_no_turn() {
        let model = MockModel::new("mock");
        model.push_text("不应该被用掉");
        let mut h = spawn_app_loop_with_roles(Box::new(model), Vec::new()).await;

        h.requests.send(Request::Plan { task: None }).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.agent.current.as_deref(), Some("plan"));
        assert_eq!(view.turn_count, 0, "无参不得起回合");
        assert!(
            events_of(&msgs).is_empty(),
            "无参不得发任何事件：{:?}",
            events_of(&msgs)
        );
        assert_eq!(view.message_count, 0, "历史不得变");
    }

    /// `/plan <任务>`：**先把 `agent: plan` 发出**，再在新角色下起一个回合（历史只多这一轮）。
    #[tokio::test]
    async fn plan_with_task_switches_then_runs_the_task() {
        let model = MockModel::new("mock");
        model.push_text("计划如下…");
        let mut h = spawn_app_loop_with_roles(Box::new(model), Vec::new()).await;

        h.requests
            .send(Request::Plan {
                task: Some(user_message("调研 X 的实现")),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(
            view.agent.current.as_deref(),
            Some("plan"),
            "派活前必须已在 plan 角色下"
        );
        assert_eq!(view.turn_count, 1, "带任务要起一个回合");
        assert_eq!(view.message_count, 2, "user + assistant");
        // 切换提示行必须先于回合的事件（否则它要等整回合跑完才出现）。
        let out_pos = msgs
            .iter()
            .position(|m| matches!(m, Outbound::Output(t) if t.contains("agent: plan")))
            .expect("必须发出 `agent: plan` 提示行");
        let first_event = msgs
            .iter()
            .position(|m| matches!(m, Outbound::Event(_)))
            .expect("应发事件");
        assert!(out_pos < first_event, "提示行要抢在回合事件之前：{msgs:?}");
        assert_eq!(
            event_kinds(&msgs),
            vec![
                "UserMessage",
                "RoundStarted",
                "ModelTextDelta",
                "RoundUsage",
                "RunFinished"
            ],
            "带任务走的就是普通回合：{msgs:?}"
        );
    }

    /// **承重不变量**：切换没生效就不派任务 —— 否则任务会以 `general`（可写）跑，正好与敲 `/plan` 的意图相反。
    #[test]
    fn plan_task_is_dropped_when_switch_failed() {
        let task = user_message("调研 X");
        assert!(
            plan_task_to_dispatch(Some(task.clone()), false).is_none(),
            "切失败必须不派活"
        );
        assert!(
            plan_task_to_dispatch(None, false).is_none(),
            "无任务当然不派"
        );
        assert!(
            plan_task_to_dispatch(None, true).is_none(),
            "无参 `/plan` 不起回合"
        );
        assert_eq!(
            plan_task_to_dispatch(Some(task.clone()), true),
            Some(task),
            "切成功且有任务才派"
        );
    }

    /// **M9 / M6**：`SetAgent` 成功 ⇒ 角色投影切换到新角色，历史一字不动（不得 `append_message`）。
    #[tokio::test]
    async fn set_agent_switches_projection_and_keeps_history() {
        let model = MockModel::new("mock");
        model.push_text("ok");
        let mut h = spawn_app_loop_with_roles(
            Box::new(model),
            vec![role_def_for_test("reviewer", Some(vec!["read", "ls"]))],
        )
        .await;

        h.requests.send(prompt("hi")).await.unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let _ = take_view(&mut msgs);

        h.requests
            .send(Request::SetAgent {
                name: Some("reviewer".into()),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        assert_eq!(view.agent.current.as_deref(), Some("reviewer"));
        // 历史仍在：回合 1 的 user+assistant 没被切换清掉。
        let history_len = view.message_count;
        assert!(
            history_len >= 2,
            "切换不得动历史：message_count={history_len}"
        );

        // 回 general 亦归零角色投影。
        h.requests
            .send(Request::SetAgent {
                name: Some("general".into()),
            })
            .await
            .unwrap();
        let view = take_view(&mut collect_until_view(&mut h).await);
        assert_eq!(view.agent.current, None, "回 general 后无角色段");
        assert_eq!(view.message_count, history_len, "回 general 也不得动历史");
    }

    /// **M15**：`/new` 保留当前角色（工具表与视图投影都不变）。
    #[tokio::test]
    async fn new_session_keeps_current_agent() {
        let model = MockModel::new("mock");
        model.push_text("ok");
        let mut h = spawn_app_loop_with_roles(
            Box::new(model),
            vec![role_def_for_test("reviewer", Some(vec!["read", "ls"]))],
        )
        .await;

        h.requests
            .send(Request::SetAgent {
                name: Some("reviewer".into()),
            })
            .await
            .unwrap();
        let view = take_view(&mut collect_until_view(&mut h).await);
        assert_eq!(view.agent.current.as_deref(), Some("reviewer"));

        h.requests.send(Request::NewSession).await.unwrap();
        let view = take_view(&mut collect_until_view(&mut h).await);
        assert_eq!(
            view.agent.current.as_deref(),
            Some("reviewer"),
            "`/new` 只换会话，不清角色（D15）"
        );
    }

    /// **M12**：同工作区、不同角色的 `/resume` 也必须重建 —— 角色真的换过来（视图投影与工具表变）。
    #[tokio::test]
    async fn resume_same_workspace_different_agent_switches_role() {
        let roles = vec![
            role_def_for_test("reviewer", Some(vec!["read", "ls"])),
            role_def_for_test("planner", Some(vec!["read", "todo"])),
        ];
        let mut h = spawn_for_workspace_with_roles(None, roles, |m| m.push_text("done")).await;

        // 目标会话：与当前共用同一工作区（`meta.workspace = None` = 共享）但角色是 `reviewer`。
        let mut meta = ys_session::SessionMeta::new(0);
        meta.agent = Some("reviewer".into());
        write_target_session(&h, "same-ws-other-role", &meta, &[user_message("prior")]);

        h.requests
            .send(Request::ResumeSession {
                target: "same-ws-other-role".into(),
            })
            .await
            .unwrap();
        let view = take_view(&mut collect_until_view(&mut h).await);
        assert_eq!(
            view.agent.current.as_deref(),
            Some("reviewer"),
            "同工作区但角色不同 ⇒ /resume 必须重建并换角色（M12 变异靶：早退写回单一 same_dir ⇒ 此断言红）"
        );
    }

    /// **N7 已删角色**：目标会话记录的角色已不存在 ⇒ 提示 + 回退 general，会话正常恢复，**meta 保留原值**（不得被清成 None）。
    #[tokio::test]
    async fn resume_deleted_agent_falls_back_to_general_keeping_meta() {
        let roles = vec![role_def_for_test("planner", Some(vec!["read"]))];
        let mut h = spawn_for_workspace_with_roles(None, roles, |m| m.push_text("done")).await;

        let mut meta = ys_session::SessionMeta::new(0);
        meta.agent = Some("ghost".into());
        let target = write_target_session(&h, "deleted-role", &meta, &[user_message("prior")]);

        h.requests
            .send(Request::ResumeSession {
                target: "deleted-role".into(),
            })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let out = output_text(&msgs);
        assert!(
            out.contains("ghost") && out.contains("general"),
            "已删角色必须提示并回退 general：{out}"
        );
        assert_eq!(view.agent.current, None, "回退 general ⇒ 无角色段");

        // meta 保留原值：`/resume` 后第一回合末 `finalize_turn_meta` 仍写 `ghost`（不写回 general，不然用户把定义放回去就再也恢复不到）。
        h.requests.send(prompt("next")).await.unwrap();
        let _ = collect_until_view(&mut h).await;
        let content = std::fs::read_to_string(&target).unwrap_or_default();
        let first = content.lines().next().unwrap_or("");
        let saved: ys_session::SessionMeta = serde_json::from_str(first)
            .unwrap_or_else(|e| panic!("会话首行应为 meta：{e}；content = {content}"));
        assert_eq!(
            saved.agent.as_deref(),
            Some("ghost"),
            "已删角色 meta 必须保留原值（不得清成 None）"
        );
    }

    /// `/sandbox off|on` 端到端：切完后执行器真的无沙箱 / 恢复；视图里的 `sandbox_off` 跟着变（状态栏与 `/status` 的输入）。
    #[tokio::test]
    async fn set_sandbox_off_then_on_toggles_exec_and_view() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop(Box::new(model), false, Vec::new()).await;

        h.requests
            .send(Request::SetSandbox { off: true })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let out = output_text(&msgs);
        assert!(out.contains("sandbox: off"), "反馈行说明已关：{out}");
        assert!(
            view.sandbox_off,
            "视图的 sandbox_off 必须为 true ⇒ 状态栏出现该段"
        );

        h.requests
            .send(Request::SetSandbox { off: false })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let view = take_view(&mut msgs);
        let out = output_text(&msgs);
        assert!(out.contains("sandbox: on"), "反馈行说明已开：{out}");
        // 恢复后是否真能拿到沙箱取决于本机内核（无 Landlock 时降级直通）—— 只在能建沙箱时断言。
        if ys_tools_basic::sandbox_applicable() {
            assert!(
                !view.sandbox_off,
                "恢复后视图的 sandbox_off 必须为 false ⇒ 状态栏不再展示该段"
            );
        }
    }

    /// `plan` 是只读内置角色：`/sandbox off` 必须被拒（`ro` 恒压过 off），不重建也不改写覆盖档位。
    #[tokio::test]
    async fn plan_refuses_sandbox_off() {
        let model = MockModel::new("mock");
        let mut h = spawn_app_loop_with_roles(Box::new(model), Vec::new()).await;
        // 先切到 plan。
        h.requests
            .send(Request::SetAgent {
                name: Some("plan".into()),
            })
            .await
            .unwrap();
        let _ = collect_until_view(&mut h).await;

        h.requests
            .send(Request::SetSandbox { off: true })
            .await
            .unwrap();
        let mut msgs = collect_until_view(&mut h).await;
        let out = output_text(&msgs);
        assert!(
            out.contains("plan") && out.contains("ro"),
            "应告知 plan 恒 ro、不受 /sandbox off 影响：{out}"
        );
        let _ = take_view(&mut msgs);
    }
}
