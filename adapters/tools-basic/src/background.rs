//! 后台命令注册表：注册表随进程存活、条目随会话失效；句柄单调递增不复用 + 查询核对 session 是两道防线；全部同步实现，清扫锁内只标记（绝不在锁内 fork/exec/读输出文件）。

use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::{Arc, Mutex, MutexGuard};
#[cfg(unix)]
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ys_core::Message;
use ys_protocol::{Boundary, QueueBoundarySource};

use crate::launch::{Child, Exec, SpawnSpec, StdioTarget};

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

/// 启动包装脚本（unix）：先设写盘上限再 `exec` 用户命令（用户命令接管同一 pid ⇒ 「杀进程组」语义不变）；命令经位置参数传入，不拼进脚本体。
#[cfg(unix)]
const FILE_LIMIT_SCRIPT: &str = "ulimit -f \"$1\" 2>/dev/null || true; shift; exec sh \"$@\"";

/// `ulimit -f` 的块大小（字节）；探测走进程级唯一池（I1），不自己建池或 runtime。
#[cfg(unix)]
fn ulimit_block_bytes() -> u64 {
    static BLOCK: OnceLock<u64> = OnceLock::new();
    *BLOCK.get_or_init(|| {
        let pool = crate::process_pool::shared(crate::process_pool::DEFAULT_MAX_PROCESSES);
        let reactor = crate::process_pool::shared_reactor();
        let exec = crate::launch::Exec::with_process_pool(pool, reactor);
        probe_ulimit_block(&exec)
    })
}

/// 探测 `ulimit -f` 的块大小：失败退回 512；同步路径无管道句柄，故 stdout 落临时文件再读。
#[cfg(unix)]
fn probe_ulimit_block(exec: &crate::launch::Exec) -> u64 {
    /// 探测用的写入块大小：必须大于任何真实块大小，否则「限额没生效」与「块本身很大」分不开。
    const PROBE_BLOCK: u64 = 64 * 1024;
    /// POSIX 规定的块大小（探测失败时的兜底）。
    const POSIX_BLOCK: u64 = 512;

    let tag = format!("{}", std::process::id());
    let dir = std::env::temp_dir();
    let path = dir.join(format!("yushan_ulimit_probe_{tag}"));
    let out_path = dir.join(format!("yushan_ulimit_probe_{tag}.out"));
    let script = concat!(
        "ulimit -f 1 2>/dev/null; ",
        "dd if=/dev/zero of=\"$1\" bs=65536 count=1 2>/dev/null; ",
        "wc -c < \"$1\" 2>/dev/null"
    );
    let args: Vec<String> = vec![
        "-c".into(),
        script.into(),
        "sh".into(),
        path.to_string_lossy().into_owned(),
    ];
    let out = match std::fs::File::create(&out_path) {
        Ok(file) => file,
        Err(_) => return POSIX_BLOCK,
    };
    let err = match out.try_clone() {
        Ok(file) => file,
        Err(_) => {
            let _ = fs::remove_file(&out_path);
            return POSIX_BLOCK;
        }
    };
    let spec = crate::launch::SpawnSpec {
        program: crate::shell::SHELL_PROGRAM,
        args: &args,
        cwd: &dir,
        stdio: crate::launch::StdioTarget::Files {
            stdout: Arc::new(out),
            stderr: Arc::new(err),
        },
    };
    // 同步上下文拿不到 `Child::wait`（异步） ⇒ 轮询 `try_wait` 等它退出，否则探测文件可能在读完前还未写完。
    let result = exec.spawn_sync(spec).map(|mut child| {
        while matches!(child.try_wait(), Ok(None)) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    let _ = fs::remove_file(&path);
    if result.is_err() {
        let _ = fs::remove_file(&out_path);
        return POSIX_BLOCK;
    }
    let bytes = fs::read(&out_path).unwrap_or_default();
    let _ = fs::remove_file(&out_path);
    match crate::decode::decode_output_borrowed(&bytes)
        .trim()
        .parse::<u64>()
    {
        // 探到的大小必须**小于**探测用的写入块 ⇒ 限额确实生效了。
        Ok(size) if size > 0 && size < PROBE_BLOCK => size,
        _ => POSIX_BLOCK,
    }
}

/// 内核侧写盘兜底（`RLIMIT_FSIZE`，进程级且被子孙继承）下限取 `max(输出上限, 8 GiB)`：正常写盘（构建/打包，实测 65–134 MiB 到数 GiB）不得被 `SIGXFSZ` 杀掉，失控灌盘仍被兜住。
pub const KERNEL_WRITE_BACKSTOP_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// 内核侧写盘兜底（粗闸门）的**生效**字节数 —— 取 `max(输出上限, 8 GiB)`。
pub fn kernel_write_backstop_bytes(max_output_bytes: u64) -> u64 {
    max_output_bytes.max(KERNEL_WRITE_BACKSTOP_BYTES)
}

/// 兜底字节数换算成 `ulimit -f` 的块数，至少 1 块（`0` 意为「不许写任何文件」）。
#[cfg(unix)]
fn kernel_write_backstop_blocks(max_output_bytes: u64) -> u64 {
    kernel_write_backstop_bytes(max_output_bytes)
        .div_ceil(ulimit_block_bytes())
        .max(1)
}

/// `SIGXFSZ`：文件大小限额触发时内核送的信号，Linux/macOS/BSD 编号一致（25）⇒ 硬编码免引 `libc`。
pub const KERNEL_FSIZE_SIGNAL: i32 = 25;

/// 模型可见的后台命令句柄：进程内单调递增、永不复用，且启动成功时才落账 ⇒ 句柄号严格连续。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BgHandle(pub u32);

impl BgHandle {
    /// 模型可见的句柄名（`bg1` / `bg2` …）。
    pub fn label(&self) -> String {
        format!("bg{}", self.0)
    }
}

/// 后台命令的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BgState {
    /// 仍在跑。
    Running,
    /// 已退出；`None` = 被信号杀死（不是 harness 主动杀的）。
    Exited(Option<i32>),
    /// 被 harness 主动杀掉（会话结束 / abort / 超时 / 输出超限）。
    Killed,
}

/// 结果的投递状态，与 [`BgState`] 正交；用三态而非一位两用：把窗口压成「可能重复、绝不丢失」（重复对模型可见，丢失不可见）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivery {
    /// 还没投出去 —— 每个 tick / 每个回合开头都会重试。
    Pending,
    /// 已取得候选、正在锁外渲染与投递；只有清扫路径会设它，且必定离开（成功 ⇒ `Delivered`，否则回 `Pending`）。
    InFlight,
    /// 已投出，或被**有意丢弃**（abort / `/new`）。此后不再尝试。
    Delivered,
}

/// 一条已终态的后台命令（投递的输入，不含正文 —— 正文在锁外读文件渲染）。
#[derive(Clone, Debug)]
pub struct BgCompletion {
    pub handle: BgHandle,
    pub state: BgState,
    pub elapsed: Duration,
    pub command: String,
    pub cwd: PathBuf,
    /// 这条命令的输出文件 —— 可能已被 `/new` 或淘汰删掉 ⇒ 渲染方须给「不可读」形态。
    pub output_path: PathBuf,
}

/// 完成正文的渲染回调（`bg_output::render_completion`）：注册表不渲染正文；未装载回调时清扫回 `Pending`，绝不投空正文。
pub type CompletionRenderer = fn(&BgCompletion) -> Message;

/// 一条待杀条目：锁内标记并交出 `Child`，锁外才真正杀 —— 这样锁外那段时间没有线程能收尸，pid 不会被复用。
struct Doomed {
    handle: BgHandle,
    pid: u32,
    child: Option<Child>,
}

impl Doomed {
    /// 真正动手：先杀进程组再收尸（顺序不可反）；返回 `Some(child)` = 还没退，必须交回注册表，丢掉会留成僵尸。
    fn kill_blocking(self) -> Option<(BgHandle, Child)> {
        let _ = kill_group(self.pid);
        self.reap()
    }

    /// [`kill_blocking`](Self::kill_blocking) 的异步外壳：杀进程挪进阻塞线程池，不占 runtime 工作线程（`sweep` 走这条）。
    async fn kill(self) -> Option<(BgHandle, Child)> {
        let _ = kill_group_async(self.pid).await;
        self.reap()
    }

    /// 收尸：已退出就返回 `None`，还没退则交回句柄。
    fn reap(self) -> Option<(BgHandle, Child)> {
        let mut child = self.child?;
        match child.try_wait() {
            Ok(Some(_)) => None,
            _ => Some((self.handle, child)),
        }
    }
}

/// 后台命令条目 —— **会话级内容**（注册表对象是进程级，条目随会话失效）。
struct BgEntry {
    /// 启动时的会话标识 —— 查询时必须核对（句柄不复用是第一道防线，这是第二道）。
    session: String,
    handle: BgHandle,
    pid: u32,
    command: String,
    cwd: PathBuf,
    state: BgState,
    /// 进程被信号杀死时的信号号（`None` = 正常退出或尚未收尸），用来区分 `SIGXFSZ` 与别的信号。
    signal: Option<i32>,
    /// 结果的投递状态（与 `state` 正交）。
    delivery: Delivery,
    /// 进入 `InFlight` 的时刻 —— 超过 2 个 tick 仍未落状态 ⇒ 那次投递被中断。
    inflight_since: Option<Instant>,
    output_path: PathBuf,
    started_at: Instant,
    /// 本条命令的寿命上限 —— 到点由清扫路径杀进程组。
    timeout: Duration,
    /// 子进程句柄；`None` = 已收尸（不再需要持有）。
    child: Option<Child>,
}

/// 状态快照 —— **不含输出正文**。
#[derive(Clone, Debug)]
pub struct BgSnapshot {
    pub handle: BgHandle,
    pub pid: u32,
    pub command: String,
    pub cwd: PathBuf,
    pub state: BgState,
    /// 进程被**信号**杀死时的信号号（`None` = 正常退出 / 被 harness 杀掉 / 尚未收尸）。
    pub signal: Option<i32>,
    pub elapsed: Duration,
    /// 本条命令的寿命上限 —— 到点由清扫路径杀进程组。
    pub timeout: Duration,
    pub output_path: PathBuf,
    pub output_bytes: u64,
    /// 进程是否已收尸（此后输出文件不再增长）：交付侧据此判定末行是否就是完整行，否则运行中的半行会被切掉。
    pub process_gone: bool,
}

/// 后台命令额度（进程级，构造时冻结）。
#[derive(Clone, Debug)]
pub struct BgLimits {
    /// 并发在跑的后台命令上限 —— 超限**同步报错**（不排队、不静默）。
    pub max_running: usize,
    /// 未投出的完成项上限，到上限淘汰最旧的一条；与在跑项分开计数，否则「启动构建 → 回合结束 → 下回合再启动」会挤掉上一回合的结果。
    pub max_entries: usize,
    /// 单命令输出的磁盘上限。
    pub max_output_bytes: u64,
    /// 模型不传寿命时的默认值。
    pub default_timeout: Duration,
    /// 寿命上限（模型传的值超过它时按它算）。
    pub max_timeout: Duration,
}

impl Default for BgLimits {
    fn default() -> Self {
        Self {
            max_running: 4,
            max_entries: 8,
            max_output_bytes: 2 * 1024 * 1024,
            default_timeout: Duration::from_secs(900),
            max_timeout: Duration::from_secs(3600),
        }
    }
}

/// 后台命令的失败原因。
#[derive(Debug)]
pub enum BgError {
    /// 落盘根目录不是绝对路径 —— 相对路径会把产物落进用户的工作区。
    RelativeRoot(PathBuf),
    /// 会话 id 不是单个路径片段 —— 含分隔符会让落盘目录逃出 `<root>/<session>/`。
    InvalidSession(String),
    /// 落盘目录创建 / 输出文件打开失败。
    Io { path: PathBuf, source: io::Error },
    /// 并发在跑的后台命令已达上限。
    TooManyRunning { limit: usize },
    /// 未投出的完成项已达上限，且没有可淘汰的条目（其余都在投递中）。
    TableFull { limit: usize },
    /// 子进程启动失败。
    Spawn { command: String, source: io::Error },
}

impl fmt::Display for BgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BgError::RelativeRoot(path) => write!(
                f,
                "后台输出根目录必须是绝对路径，实际是 {}",
                path.display()
            ),
            BgError::InvalidSession(session) => {
                write!(f, "后台命令的会话 id 不合法：{session}")
            }
            BgError::Io { path, source } => {
                write!(f, "后台 IO 错误，路径 {}：{source}", path.display())
            }
            // 措辞只指向调用方真能做的动作（模型面没有 kill 入口，`bash_bg` 只能 start）。
            BgError::TooManyRunning { limit } => write!(
                f,
                "在跑的后台命令已达上限（{limit}）—— \
                 等一条跑完再启另一条"
            ),
            BgError::TableFull { limit } => write!(
                f,
                "{limit} 条已完成的后台结果还在等投递 —— \
                 等它们投递完再启另一条命令"
            ),
            BgError::Spawn { command, source } => {
                write!(f, "启动命令失败：{command}：{source}")
            }
        }
    }
}

impl std::error::Error for BgError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            BgError::Io { source, .. } | BgError::Spawn { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// 清扫 tick 节奏，也是 `InFlight` 的超时基准：投递是同步短操作（读 ≤ 50 KiB + 一次 `push`），超时即视为被中断 ⇒ 回 `Pending` 重投。
const SWEEP_TICK: Duration = Duration::from_millis(100);

/// `InFlight` 超过这么多个 tick 仍未被落状态 ⇒ 视为那次投递被中断。
const INFLIGHT_TICKS: u32 = 2;

/// 注册表内部状态 —— 全部内容都在一把锁内。
struct Inner {
    /// 下一个句柄号（**只增不减** ⇒ 句柄永不复用）。
    next_handle: u32,
    /// 条目表 —— 按启动顺序排列 ⇒ 「最旧的已完成」= 第一个非 `Running` 的条目。
    entries: Vec<BgEntry>,
}

pub use ys_tool::SessionSlot;

/// 把本回合的投递落点绑定到注册表（工具表是进程级的而边界源每回合新建，故不能记在工具里）；解绑走 `Drop`，只断开后续投递的落点。
#[must_use = "守卫 drop 即解绑 ⇒ 立即丢弃等于什么都没绑"]
pub struct DeferredBinding {
    tasks: Arc<BackgroundTasks>,
    /// 绑定时那格的代数：`unbind` 只在代数仍相同时清空，避免晚 drop 的旧守卫抹掉新回合的落点。
    generation: u64,
}

impl Drop for DeferredBinding {
    fn drop(&mut self) {
        self.tasks.unbind(self.generation);
    }
}

/// 后台命令注册表 —— **进程级**；内容是**会话级**。
pub struct BackgroundTasks {
    /// 落盘根目录 —— **必须是绝对路径**。
    root: PathBuf,
    limits: BgLimits,
    inner: Mutex<Inner>,
    /// 本回合的投递落点（`None` = 未绑定 ⇒ 完成项留表等下回合补投）。
    deferred: Mutex<SinkSlot>,
    /// 完成正文的渲染回调（未装载 ⇒ 清扫不投递，回 `Pending`）。
    renderer: Mutex<Option<CompletionRenderer>>,
    /// 「有新完成项落地」的一次性唤醒：回合外没有读者，不唤醒用户会以为命令还在跑；只在首次推进到终态时播报，免得空闲态每 tick 忙转。
    wake: tokio::sync::Notify,
    /// 唯一名额池与收尸器（生产装配期注入；`None` = 兼容既有测试）。
    pool: Option<Arc<crate::process_pool::ProcessPool>>,
    reactor: Option<Arc<crate::reactor::ExitReactor>>,
}

/// 投递落点格。
struct SinkSlot {
    sink: Option<Arc<QueueBoundarySource>>,
    /// 绑定代数 —— 区分「同一回合重复绑定」与「跨回合换绑」。
    generation: u64,
}

impl BackgroundTasks {
    /// 构造注册表 —— 额度在此**冻结**；默认沿用进程级唯一池与收尸器（不另建，I1）。
    pub fn new(root: PathBuf, limits: BgLimits) -> Self {
        let pool = crate::process_pool::shared(crate::process_pool::DEFAULT_MAX_PROCESSES);
        let reactor = crate::process_pool::shared_reactor();
        Self::with_process_pool(root, limits, Some(pool), reactor)
    }

    /// 装配期注入唯一名额池与收尸器。
    pub fn with_process_pool(
        root: PathBuf,
        limits: BgLimits,
        pool: Option<Arc<crate::process_pool::ProcessPool>>,
        reactor: Option<Arc<crate::reactor::ExitReactor>>,
    ) -> Self {
        Self {
            root,
            limits,
            inner: Mutex::new(Inner {
                next_handle: 1,
                entries: Vec::new(),
            }),
            deferred: Mutex::new(SinkSlot {
                sink: None,
                generation: 0,
            }),
            renderer: Mutex::new(None),
            wake: tokio::sync::Notify::new(),
            pool,
            reactor,
        }
    }

    /// 某会话是否还有已终态但未投出的完成项；唤醒只是「可能有了」，醒来必须复核。
    pub fn has_pending(&self, session: &str) -> bool {
        let inner = self.lock();
        inner.entries.iter().any(|entry| {
            entry.session == session
                && entry.state != BgState::Running
                && entry.delivery == Delivery::Pending
        })
    }

    /// 等到「可能有新的完成项待投」—— 只报可能，消费端一律先用 `has_pending` 复核。
    pub async fn notified(&self) {
        self.wake.notified().await;
    }

    /// 装载完成正文的渲染回调（进程级只装一次）；未装载时清扫不投递 —— 宁可留到下回合，也不投空正文。
    pub fn set_completion_renderer(&self, renderer: CompletionRenderer) {
        *self
            .renderer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(renderer);
    }

    /// 绑定本回合的投递落点，守卫 drop 时解绑；后一次绑定替换前一次。
    pub fn bind_deferred(self: &Arc<Self>, sink: Arc<QueueBoundarySource>) -> DeferredBinding {
        let generation = {
            let mut slot = self
                .deferred
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.generation = slot.generation.wrapping_add(1);
            slot.sink = Some(sink);
            slot.generation
        };
        DeferredBinding {
            tasks: Arc::clone(self),
            generation,
        }
    }

    /// 解绑 —— 只在代数仍匹配时生效（晚 drop 的旧守卫不得抹掉新回合的落点）。
    fn unbind(&self, generation: u64) {
        let mut slot = self
            .deferred
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.generation == generation {
            slot.sink = None;
        }
    }

    /// 当前落点（`None` = 未绑定）。
    fn sink(&self) -> Option<Arc<QueueBoundarySource>> {
        self.deferred
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sink
            .clone()
    }

    /// 落盘根目录的兜底值（`<temp_dir>/yushan-bg`）：生产路径由装配处从配置传入 [`Self::new`]，此处只给无配置时的默认。
    pub fn default_root() -> PathBuf {
        std::env::temp_dir().join("yushan-bg")
    }

    /// 落盘根目录。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 额度（构造时冻结）—— 调用方据此判断「输出是否已到上限」等。
    pub fn limits(&self) -> &BgLimits {
        &self.limits
    }

    /// 内核侧写盘兜底（粗闸门）的**生效**字节数 —— 供归因措辞报出具体数值。
    pub fn kernel_write_backstop_bytes(&self) -> u64 {
        kernel_write_backstop_bytes(self.limits.max_output_bytes)
    }

    /// 条目数（在跑 + 已完成未取走）。
    pub fn entry_count(&self) -> usize {
        self.lock().entries.len()
    }

    /// 某会话里**仍在跑**的句柄（按启动顺序）—— 供「未知句柄」错误列出候选。
    pub fn running_handles(&self, session: &str) -> Vec<BgHandle> {
        let inner = self.lock();
        inner
            .entries
            .iter()
            .filter(|entry| entry.session == session && entry.state == BgState::Running)
            .map(|entry| entry.handle)
            .collect()
    }

    /// 启动一条后台命令并立刻返回句柄（直通路径）；失败同步返回 `Err` 且不产生条目（句柄号只在成功时落账）。
    pub fn start(
        &self,
        session: &str,
        command: &str,
        cwd: &Path,
        timeout: Option<Duration>,
    ) -> Result<BgHandle, BgError> {
        let exec = Exec::with_process_pool(
            self.pool
                .clone()
                .unwrap_or_else(|| crate::process_pool::shared(crate::process_pool::DEFAULT_MAX_PROCESSES)),
            self.reactor.clone(),
        );
        self.start_with_exec(session, command, cwd, timeout, &exec)
    }

    /// 同 [`start`](Self::start)，但子进程经 `exec` 启动（沙箱可用时后台命令也受约束）。
    pub fn start_with_exec(
        &self,
        session: &str,
        command: &str,
        cwd: &Path,
        timeout: Option<Duration>,
        exec: &Exec,
    ) -> Result<BgHandle, BgError> {
        let permit = match exec.acquire_permit(None) {
            Ok(permit) => permit,
            Err(error) => {
                return Err(BgError::Spawn {
                    command: command.to_string(),
                    source: io::Error::other(error.to_string()),
                });
            }
        };
        self.start_with_exec_permit(session, command, cwd, timeout, exec, permit)
    }

    /// 同 [`start_with_exec`](Self::start_with_exec)，但名额由调用方给：只在拿到名额后进同步段。
    pub fn start_with_exec_permit(
        &self,
        session: &str,
        command: &str,
        cwd: &Path,
        timeout: Option<Duration>,
        exec: &Exec,
        permit: crate::process_pool::Permit,
    ) -> Result<BgHandle, BgError> {
        if !self.root.is_absolute() {
            return Err(BgError::RelativeRoot(self.root.clone()));
        }
        if !is_safe_session(session) {
            return Err(BgError::InvalidSession(session.to_string()));
        }
        let timeout = timeout
            .unwrap_or(self.limits.default_timeout)
            .min(self.limits.max_timeout);

        // 整段在锁内完成 ⇒ 句柄分配、在跑计数、条目淘汰不会与并发 `start` 竞态；杀进程不在这段里。
        self.mark_and_kill_expired();
        let mut inner = self.lock();

        let running = inner
            .entries
            .iter()
            .filter(|entry| entry.state == BgState::Running)
            .count();
        if running >= self.limits.max_running {
            return Err(BgError::TooManyRunning {
                limit: self.limits.max_running,
            });
        }

        let session_dir = self.root.join(session);
        fs::create_dir_all(&session_dir).map_err(|source| BgError::Io {
            path: session_dir.clone(),
            source,
        })?;

        // 未投出的完成项到上限 ⇒ 淘汰最旧的一条（删文件）；与在跑项分开计数。
        while Self::pending_completions(&inner) >= self.limits.max_entries {
            if !Self::evict_oldest_completed(&mut inner) {
                return Err(BgError::TableFull {
                    limit: self.limits.max_entries,
                });
            }
        }

        let handle = BgHandle(inner.next_handle);
        let output_path = session_dir.join(format!("bg{}.log", handle.0));

        let file = File::create(&output_path).map_err(|source| BgError::Io {
            path: output_path.clone(),
            source,
        })?;
        let stderr_file = file.try_clone().map_err(|source| BgError::Io {
            path: output_path.clone(),
            source,
        })?;

        // 写盘兜底交给内核（`ulimit -f`，只管失控灌盘，不表达输出上限）；限额与命令都经位置参数传入，不拼进脚本体。
        #[cfg(unix)]
        let args = {
            let mut args = vec!["-c".to_string(), FILE_LIMIT_SCRIPT.to_string(), "sh".to_string()];
            args.push(kernel_write_backstop_blocks(self.limits.max_output_bytes).to_string());
            args.push("-c".to_string());
            args.push(command.to_string());
            args
        };
        // Windows 没有 `ulimit -f` 这种内核侧限额：直接交给 cmd，写盘兜底只靠输出上限闸门。
        #[cfg(not(unix))]
        let args = crate::shell::shell_args(command);
        let spec = SpawnSpec {
            program: crate::shell::SHELL_PROGRAM,
            args: &args,
            cwd,
            stdio: StdioTarget::Files {
                stdout: Arc::new(file),
                stderr: Arc::new(stderr_file),
            },
        };
        let child = match exec.spawn_sync_with_permit(spec, permit) {
            Ok(child) => child,
            Err(error) => {
                let _ = fs::remove_file(&output_path);
                return Err(BgError::Spawn {
                    command: command.to_string(),
                    source: io::Error::other(error.to_string()),
                });
            }
        };
        let pid = child.id();

        // 句柄号在启动成功后才落账 ⇒ 失败的启动不消耗句柄号。
        inner.next_handle = inner.next_handle.saturating_add(1);
        inner.entries.push(BgEntry {
            session: session.to_string(),
            handle,
            pid,
            command: command.to_string(),
            cwd: cwd.to_path_buf(),
            state: BgState::Running,
            signal: None,
            delivery: Delivery::Pending,
            inflight_since: None,
            output_path,
            started_at: Instant::now(),
            timeout,
            child: Some(child),
        });
        Ok(handle)
    }

    /// 状态快照，顺带执行输出上限闸门并回收已退出的子进程；`session` 不匹配 ⇒ `None`（对模型表现为「未知句柄」）。
    pub fn snapshot(&self, handle: BgHandle, session: &str) -> Option<BgSnapshot> {
        let (snapshot, to_kill) = {
            let mut inner = self.lock();
            // 闸门先标记后收尸：顺序不可颠倒（收尸后 pid 可被复用 ⇒ 会打到无关的进程组）。
            let mut to_kill = self.enforce_output_cap(&mut inner);
            to_kill.extend(self.reap(&mut inner));
            let snapshot = inner
                .entries
                .iter()
                .find(|entry| entry.handle == handle && entry.session == session)
                .map(|entry| BgSnapshot {
                    handle: entry.handle,
                    pid: entry.pid,
                    command: entry.command.clone(),
                    cwd: entry.cwd.clone(),
                    state: entry.state,
                    signal: entry.signal,
                    elapsed: entry.started_at.elapsed(),
                    timeout: entry.timeout,
                    output_path: entry.output_path.clone(),
                    output_bytes: output_bytes(&entry.output_path),
                    // 子进程句柄已丢弃 = 已收尸 = 进程真没了 ⇒ 输出文件不会再增长。
                    process_gone: entry.child.is_none(),
                });
            (snapshot, to_kill)
        };
        // 待杀条目已在锁内标记 `Killed` 并交出 `Child` ⇒ 锁外杀死它。
        self.kill_outside(to_kill);
        snapshot
    }

    /// 同步版清扫：给**不能 await 的收尾路径**用（`Drop` 与同步注册器收尾）。它与 [`sweep`](Self::sweep) 同形，只把杀进程换回同步内核。
    pub fn sweep_blocking(&self) {
        let (to_kill, claimed, newly_terminal) = self.begin_sweep();
        self.kill_outside(to_kill);
        self.end_sweep(claimed, newly_terminal);
    }

    /// 段 3：淘汰超额的完成项（只碰 `Pending` / `Delivered`）。
    fn evict_excess(&self) {
        let mut inner = self.lock();
        while Self::pending_completions(&inner) > self.limits.max_entries {
            if !Self::evict_oldest_completed(&mut inner) {
                break;
            }
        }
    }

    /// 清扫三段式：锁内推进状态并认领候选、锁外杀进程与渲染正文、再锁内落状态；锁内绝不 fork/exec/读输出文件，否则所有工具调用一起卡。
    /// 杀进程走 [`kill_group_async`]（阻塞线程池）—— 每 100ms 一次调用不得占住 runtime 工作线程。
    pub async fn sweep(&self) {
        // ── 段 1（持锁）：状态推进 + 认领，**不做 IO、不 fork** ──
        let (to_kill, claimed, newly_terminal) = self.begin_sweep();

        // ── 段 2（无锁）：重活 ──
        self.kill_outside_async(to_kill).await;

        // ── 段 3（持锁）：淘汰超额的完成项 ──
        self.end_sweep(claimed, newly_terminal);
    }

    /// 清扫段 1（**持锁**，不做 IO / 不 fork）：修复投递态、推终态并认领候选。
    fn begin_sweep(&self) -> (Vec<Doomed>, Vec<BgCompletion>, usize) {
        let mut inner = self.lock();
        Self::repair_inflight(&mut inner);
        // 输出上限闸门先标记后收尸（顺序不可颠倒）；状态写入都在同一把锁里。
        let running = Self::running_count(&inner);
        let mut to_kill = self.enforce_output_cap(&mut inner);
        to_kill.extend(self.reap(&mut inner));
        let newly_terminal = running - Self::running_count(&inner);
        // 认领任何会话的候选（清扫是进程级的）；未绑落点或不属当前会话的会停回 `Pending` 等下回合补投。
        let claimed = Self::claim_completions(&mut inner, None);
        (to_kill, claimed, newly_terminal)
    }

    /// 清扫段 3：投递已认领的完成项、淘汰超额项，并在有新终态时播报唤醒。
    fn end_sweep(&self, claimed: Vec<BgCompletion>, newly_terminal: usize) {
        self.deliver(claimed);
        self.evict_excess();
        // 唤醒在锁外（会调外部代码），且只在本次有新完成时播报，免得空闲态忙转。
        if newly_terminal > 0 {
            // 用 `notify_one`（存 permit）而非 `notify_waiters`：消费端多数时间没挂在 `notified()` 上，后者不存 permit 会让唤醒落空。
            self.wake.notify_one();
        }
    }

    /// 表中仍在跑（`Running`）的条目数。
    fn running_count(inner: &Inner) -> usize {
        inner
            .entries
            .iter()
            .filter(|entry| entry.state == BgState::Running)
            .count()
    }

    /// 取本回合已终态且 `Pending` 的完成项并置 `InFlight`；调用方渲染 + `push` 后调 `finish_delivery`，投不出去则 `requeue`。
    pub fn take_completions(&self, session: &str) -> Vec<BgCompletion> {
        let mut inner = self.lock();
        Self::claim_completions(&mut inner, Some(session))
    }

    /// 落投递结果（成功 ⇒ `Delivered`，失败 ⇒ 回 `Pending`），只对仍处 `InFlight` 的条目生效。
    pub fn finish_delivery(&self, handle: BgHandle, delivered: bool) {
        let mut inner = self.lock();
        let Some(entry) = inner
            .entries
            .iter_mut()
            .find(|entry| entry.handle == handle)
        else {
            return;
        };
        if entry.delivery != Delivery::InFlight {
            return;
        }
        entry.delivery = if delivered {
            Delivery::Delivered
        } else {
            Delivery::Pending
        };
        entry.inflight_since = None;
    }

    /// 投递失败时把 `InFlight` 退回 `Pending`（下回合重试）。
    pub fn requeue(&self, handle: BgHandle) {
        self.finish_delivery(handle, false);
    }

    /// 超时过继：登记一只已启动的 `tokio::process::Child`，与 `start` 的条目同构（同受名额/寿命/输出上限约束）；登记必定成功 —— 拒绝只会留下没人管的孤儿。
    pub fn adopt(&self, child: Child, session: &str, command: String, cwd: PathBuf) -> BgHandle {
        // 登记前先把上一轮的到期 / 超限条目处理掉 —— 这一步要 fork，故在锁外。
        self.mark_and_kill_expired();
        // 建会话目录也在锁外（mkdir 是文件系统调用）。
        let session_dir = self.root.join(session);
        let _ = fs::create_dir_all(&session_dir);

        let mut inner = self.lock();
        let handle = BgHandle(inner.next_handle);
        let pid = child.id();
        let output_path = session_dir.join(format!("bg{}.log", handle.0));

        inner.next_handle = inner.next_handle.saturating_add(1);
        inner.entries.push(BgEntry {
            session: session.to_string(),
            handle,
            pid,
            command,
            cwd,
            state: BgState::Running,
            signal: None,
            delivery: Delivery::Pending,
            inflight_since: None,
            output_path,
            started_at: Instant::now(),
            timeout: self.limits.default_timeout,
            child: Some(child),
        });
        handle
    }

    /// 过继一个已在跑的进程，只登记 `pid` 不持有 `Child`（tokio 的 `Child` 转不了 `std`）⇒ 收尸由调用方 watcher 负责，完成后调 `mark_finished`。
    pub fn adopt_pid(&self, pid: u32, session: &str, command: String, cwd: PathBuf) -> BgHandle {
        self.mark_and_kill_expired();
        let session_dir = self.root.join(session);
        let _ = fs::create_dir_all(&session_dir);

        let mut inner = self.lock();
        let handle = BgHandle(inner.next_handle);
        let output_path = session_dir.join(format!("bg{}.log", handle.0));

        inner.next_handle = inner.next_handle.saturating_add(1);
        inner.entries.push(BgEntry {
            session: session.to_string(),
            handle,
            pid,
            command,
            cwd,
            state: BgState::Running,
            signal: None,
            delivery: Delivery::Pending,
            inflight_since: None,
            output_path,
            started_at: Instant::now(),
            timeout: self.limits.default_timeout,
            // 没有 `Child` ⇒ `sweep` 观察不到退出，靠 watcher 的 `mark_finished`。
            child: None,
        });
        handle
    }

    /// 把一条仍在跑的条目推入终态，供过继侧 watcher 调；已终态的条目不重复改写。
    pub fn mark_finished(&self, handle: BgHandle, exit_code: Option<i32>) {
        let advanced = {
            let mut inner = self.lock();
            match inner.entries.iter_mut().find(|e| e.handle == handle) {
                Some(entry) if entry.state == BgState::Running => {
                    entry.state = BgState::Exited(exit_code);
                    true
                }
                _ => false,
            }
        };
        // 这也是一次「新完成」⇒ 同样要播报，否则过继的条目在空闲态永远等不到告知；唤醒在锁外。
        if advanced {
            self.wake.notify_one();
        }
    }

    /// 本条目的输出文件路径（`None` = 句柄不存在）。
    pub fn output_path_of(&self, handle: BgHandle) -> Option<PathBuf> {
        let inner = self.lock();
        inner
            .entries
            .iter()
            .find(|e| e.handle == handle)
            .map(|e| e.output_path.clone())
    }

    /// 把一段文本追加进句柄的输出文件（`adopt` 的进程写的是它自己的管道）；返回 `false` = 句柄不存在，且不在锁内写文件。
    pub fn append_output(&self, handle: BgHandle, text: &str) -> bool {
        use std::io::Write;

        let path = {
            let inner = self.lock();
            match inner.entries.iter().find(|entry| entry.handle == handle) {
                Some(entry) => entry.output_path.clone(),
                None => return false,
            }
        };
        // 文件打不开（已被淘汰删掉）就不追加也不报错；`create` 是必要的，过继条目登记时还没有输出文件。
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(text.as_bytes());
        }
        true
    }

    /// 杀掉某个后台命令的整个进程组（按会话过滤）；返回 `false` = 句柄不存在或不属于该会话；先杀后收。
    pub fn kill(&self, handle: BgHandle, session: &str) -> bool {
        let mut inner = self.lock();
        let Some(entry) = inner
            .entries
            .iter_mut()
            .find(|entry| entry.handle == handle && entry.session == session)
        else {
            return false;
        };
        Self::kill_entry(entry);
        true
    }

    /// 杀掉某会话的全部（abort / `/new` / `/resume` / 退出）；按会话过滤而非全局清空。
    pub fn kill_all(&self, session: &str) {
        let mut inner = self.lock();
        for entry in inner
            .entries
            .iter_mut()
            .filter(|entry| entry.session == session)
        {
            Self::kill_entry(entry);
        }
    }

    /// 删除某会话的落盘目录（`/new` 时旧会话整体作废）；只允许删 `<root>` 的直接子目录（拒空/`.`/`..`/含分隔符，并二次核对父目录），不存在时幂等返回 `Ok`。
    pub fn remove_session_dir(&self, session: &str) -> std::io::Result<()> {
        if !is_safe_session(session) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("不安全的会话 id：{session}"),
            ));
        }
        let dir = self.root.join(session);
        // 二次防护：只允许删 `<root>` 的直接子目录。
        if dir.parent() != Some(self.root.as_path()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("会话目录不在落盘根之下：{session}"),
            ));
        }
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// 执行一批已在锁内标记的待杀条目（必须在锁外调）：先杀进程组再收尸，锁内已把 `Child` 取走 ⇒ 这段时间没有别的线程能收尸。
    fn kill_outside(&self, doomed: Vec<Doomed>) {
        let leftovers: Vec<(BgHandle, Child)> = doomed
            .into_iter()
            .filter_map(Doomed::kill_blocking)
            .collect();
        self.reinstall(leftovers);
    }

    /// [`kill_outside`](Self::kill_outside) 的异步版：杀进程挪进阻塞线程池，不占 runtime 工作线程。
    async fn kill_outside_async(&self, doomed: Vec<Doomed>) {
        let mut leftovers: Vec<(BgHandle, Child)> = Vec::with_capacity(doomed.len());
        for entry in doomed {
            if let Some(kept) = entry.kill().await {
                leftovers.push(kept);
            }
        }
        self.reinstall(leftovers);
    }

    /// 把「杀完还没退」的句柄放回表里（丢掉会留成僵尸）。
    fn reinstall(&self, leftovers: Vec<(BgHandle, Child)>) {
        if leftovers.is_empty() {
            return;
        }
        let mut inner = self.lock();
        for (handle, child) in leftovers {
            if let Some(entry) = inner
                .entries
                .iter_mut()
                .find(|entry| entry.handle == handle)
                && entry.child.is_none()
            {
                entry.child = Some(child);
            }
        }
    }

    /// 「到期 / 输出超限 ⇒ 标记 + 锁外杀」的独立一遍，供 `start` / `adopt` 在取锁前调 ⇒ 登记路径的锁内只做登记。
    fn mark_and_kill_expired(&self) {
        let doomed = {
            let mut inner = self.lock();
            let mut doomed = self.enforce_output_cap(&mut inner);
            doomed.extend(self.reap(&mut inner));
            doomed
        };
        self.kill_outside(doomed);
    }
    /// 取候选并认领（已终态 + `Pending` ⇒ `InFlight`）；`session = None` 取所有会话，绝不取 `InFlight`（否则一个结果投两次）。
    fn claim_completions(inner: &mut Inner, session: Option<&str>) -> Vec<BgCompletion> {
        let now = Instant::now();
        let mut claimed = Vec::new();
        for entry in inner.entries.iter_mut() {
            if entry.state == BgState::Running || entry.delivery != Delivery::Pending {
                continue;
            }
            if session.is_some_and(|session| entry.session != session) {
                continue;
            }
            entry.delivery = Delivery::InFlight;
            entry.inflight_since = Some(now);
            claimed.push(BgCompletion {
                handle: entry.handle,
                state: entry.state,
                elapsed: entry.started_at.elapsed(),
                command: entry.command.clone(),
                cwd: entry.cwd.clone(),
                output_path: entry.output_path.clone(),
            });
        }
        claimed
    }

    /// tick 修复：`InFlight` 超时 ⇒ 回 `Pending` 重投（宁可重复，绝不丢失 —— 丢失对模型不可见）。
    fn repair_inflight(inner: &mut Inner) {
        let deadline = SWEEP_TICK * INFLIGHT_TICKS;
        let now = Instant::now();
        for entry in inner.entries.iter_mut() {
            if entry.delivery != Delivery::InFlight {
                continue;
            }
            let expired = entry
                .inflight_since
                .is_none_or(|since| now.duration_since(since) > deadline);
            if expired {
                entry.delivery = Delivery::Pending;
                entry.inflight_since = None;
            }
        }
    }

    /// 渲染 + 投递一批已认领的完成项并逐条落状态；无渲染回调或无落点 ⇒ 回 `Pending`，绝不投空正文、也不留在 `InFlight` 卡死。
    fn deliver(&self, claimed: Vec<BgCompletion>) {
        for candidate in claimed {
            let delivered = match (self.renderer(), self.sink()) {
                (Some(render), Some(sink)) => {
                    sink.push(Boundary::Deferred {
                        handle: candidate.handle.label(),
                        message: render(&candidate),
                    });
                    true
                }
                _ => false,
            };
            self.finish_delivery(candidate.handle, delivered);
        }
    }
    /// 完成正文的渲染回调（`None` = 未装载）。
    fn renderer(&self) -> Option<CompletionRenderer> {
        *self
            .renderer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 杀掉一条条目的进程组并收尸（**先杀后收**）。
    fn kill_entry(entry: &mut BgEntry) {
        // 已在终态的条目不动 —— 正常退出的命令不该被改写成「被 harness 杀掉」。
        if entry.state == BgState::Running {
            let _ = kill_group(entry.pid);
            entry.state = BgState::Killed;
        }
        // **有意丢弃**：被 harness 杀掉的命令不投递（模型已从 abort 得知结果）。
        entry.delivery = Delivery::Delivered;
        entry.inflight_since = None;
        // 收尸：被杀的进程可能还没退出 ⇒ 这轮拿不到就留着句柄，下轮再收。
        if let Some(mut child) = entry.child.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => entry.child = Some(child),
            }
        }
    }

    /// 输出上限闸门（精确闸门）：输出文件到上限 ⇒ 标记 `Killed` 并在锁外交出 `Child` 去杀；已退出的子进程不再杀。
    fn enforce_output_cap(&self, inner: &mut Inner) -> Vec<Doomed> {
        if self.limits.max_output_bytes == 0 {
            return Vec::new();
        }
        let mut doomed = Vec::new();
        for entry in inner.entries.iter_mut() {
            if entry.state != BgState::Running {
                continue;
            }
            if output_bytes(&entry.output_path) < self.limits.max_output_bytes {
                continue;
            }
            // leader 已经退出 ⇒ 它的 pid 可能已被复用 ⇒ 此时杀进程组会打到无关的组。
            if let Some(child) = entry.child.as_mut()
                && matches!(child.try_wait(), Ok(Some(_)))
            {
                continue;
            }
            entry.state = BgState::Killed;
            doomed.push(Doomed {
                handle: entry.handle,
                pid: entry.pid,
                child: entry.child.take(),
            });
        }
        doomed
    }

    /// 推进子进程状态到终态：到寿命上限 ⇒ `Killed`（锁外杀），已退出 ⇒ 收尸落 `Exited`；先杀后收的顺序不可反。
    fn reap(&self, inner: &mut Inner) -> Vec<Doomed> {
        let mut doomed = Vec::new();
        for entry in inner.entries.iter_mut() {
            if entry.state == BgState::Running && entry.started_at.elapsed() >= entry.timeout {
                entry.state = BgState::Killed;
                doomed.push(Doomed {
                    handle: entry.handle,
                    pid: entry.pid,
                    child: entry.child.take(),
                });
                continue;
            }
            if !matches!(entry.state, BgState::Running | BgState::Killed) {
                continue;
            }
            let Some(mut child) = entry.child.take() else {
                continue;
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    if entry.state == BgState::Running {
                        // 信号号只在「自己跑完 / 被信号打死」时有意义；被 harness 杀的归因是 harness。
                        entry.signal = exit_signal(&status);
                        entry.state = match status.code() {
                            Some(code) => BgState::Exited(Some(code)),
                            None => BgState::Exited(None),
                        };
                    }
                    // 已收尸 ⇒ 子进程句柄丢弃（`child` 保持 `None`）。
                }
                Ok(None) => entry.child = Some(child),
                Err(_) => entry.child = Some(child),
            }
        }
        doomed
    }

    /// 阻塞到子进程结束，并推进它的终态。生产路径不调它。
    /// 不轮询 `sweep`（并行满载时调度饥饿会让轮询超时）；也不把「条目还在表里」当作
    /// 前提 —— 后台 sweeper 可能已经收尸并淘汰它，那也是合法终结。
    pub fn wait_for_exit(&self, handle: BgHandle, session: &str) -> BgState {
        loop {
            let state = {
                let mut inner = self.lock();
                // 已不在表里（被其他人收尸/淘汰）⇒ 视为终结。
                let Some(entry) = inner
                    .entries
                    .iter_mut()
                    .find(|entry| entry.handle == handle && entry.session == session)
                else {
                    return BgState::Exited(Some(0));
                };
                if entry.state == BgState::Running
                    && let Some(child) = entry.child.as_mut()
                    && let Ok(Some(status)) = child.try_wait()
                {
                    entry.signal = exit_signal(&status);
                    entry.state = match status.code() {
                        Some(code) => BgState::Exited(Some(code)),
                        None => BgState::Exited(None),
                    };
                    entry.child = None;
                }
                entry.state
            };
            if state != BgState::Running {
                return state;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// 未投出完成项的数量（`Pending` + `InFlight`）；`Delivered` 不算，否则会跟新命令抢名额。
    fn pending_completions(inner: &Inner) -> usize {
        inner
            .entries
            .iter()
            .filter(|entry| {
                entry.state != BgState::Running && entry.delivery != Delivery::Delivered
            })
            .count()
    }

    /// 淘汰最旧的已完成条目（按启动顺序）并删其落盘文件；只淘汰 `Pending`/`Delivered`（`InFlight` 正在锁外投递）。
    fn evict_oldest_completed(inner: &mut Inner) -> bool {
        let Some(index) = inner.entries.iter().position(|entry| {
            entry.state != BgState::Running && entry.delivery != Delivery::InFlight
        }) else {
            return false;
        };
        let entry = inner.entries.remove(index);
        // 淘汰前再收一次尸 —— 避免留下僵尸（被杀的进程可能还没退）。
        if let Some(mut child) = entry.child {
            let _ = child.try_wait();
        }
        let _ = fs::remove_file(&entry.output_path);
        true
    }

    /// 取锁 —— 锁中毒时取回内部值继续：中毒只说明某次调用 panic 过，数据本身没坏。
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// panic/unwind 兜底：用同步内核杀掉全部后台进程组（`Drop` 里不能 await）；`std::process::exit` 不跑析构，那条路径由 app 层清理点负责。
impl Drop for BackgroundTasks {
    fn drop(&mut self) {
        let mut inner = self.lock();
        for entry in inner.entries.iter_mut() {
            Self::kill_entry(entry);
        }
    }
}

/// 会话 id 必须是**单个路径片段** —— 含分隔符会让落盘目录逃出 `<root>/<session>/`。
fn is_safe_session(session: &str) -> bool {
    !session.is_empty()
        && session != "."
        && session != ".."
        && !session.contains('/')
        && !session.contains('\\')
}

/// 落盘文件当前的字节数 —— 文件不存在时按 0 算。
fn output_bytes(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// 进程被**信号**杀死时的信号号 —— 非 unix 平台恒为 `None`（没有信号编号这回事）。
#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// 杀整个进程组 —— 与 `bash` / `exec` 共用同一份内核（本 crate 内只有这一份实现）。
fn kill_group(pid: u32) -> Result<(), crate::proc_group::KillError> {
    crate::proc_group::kill_group(pid)
}

/// [`kill_group`] 的异步外壳：杀进程挪进阻塞线程池，不占 runtime 工作线程。
async fn kill_group_async(pid: u32) -> Result<(), crate::proc_group::KillError> {
    crate::proc_group::kill_group_async(pid).await
}

/// 这些用例靠 POSIX shell（`sh` / `fake_bin` 脚本）造夹具，故只在 unix 上编译。
#[cfg(test)]
mod tests {
    #![cfg(unix)]

    use super::*;

    use ys_core::{ContentBlock, Role};
    use ys_protocol::BoundarySource;

    use crate::test_support::test_dir;

    /// 条目表上限可调的额度 —— 其余字段取默认值。
    fn limits(max_entries: usize) -> BgLimits {
        BgLimits {
            max_entries,
            ..BgLimits::default()
        }
    }

    /// 内核粗闸门不得误杀正常构建（本仓带符号测试二进制实测 65–134 MiB），故阈值须显著更高且不随输出上限联动。
    #[test]
    fn kernel_backstop_leaves_room_for_debug_builds() {
        // 实测最大产物 134 MiB；8 GiB 留给它 60× 余量。
        const LARGEST_MEASURED_ARTIFACT: u64 = 134 * 1024 * 1024;
        // 经 `max` 绕一道，免得在编译期被折叠成常量断言（clippy 会报 constant value）。
        let backstop = kernel_write_backstop_bytes(0);
        assert!(
            backstop >= LARGEST_MEASURED_ARTIFACT * 8,
            "粗闸门 {backstop} 对实测最大构建产物 \
             {LARGEST_MEASURED_ARTIFACT} 余量不足 8× ⇒ 重型构建会被 SIGXFSZ 误杀"
        );

        // 输出上限取默认值 2 MiB 时，粗闸门仍取 8 GiB（不被小值拖低）。
        assert_eq!(
            kernel_write_backstop_bytes(BgLimits::default().max_output_bytes),
            KERNEL_WRITE_BACKSTOP_BYTES,
            "粗闸门不得跟随输出上限缩小"
        );

        // 输出上限**反超**粗闸门时才跟随（两者量纲不同，取大者即可）。
        assert_eq!(
            kernel_write_backstop_bytes(16 * 1024 * 1024 * 1024),
            16 * 1024 * 1024 * 1024,
            "输出上限更大时应取其自身"
        );

        // 换算成块数后**不得为 0**（`ulimit -f 0` 的语义是「不许写任何文件」）。
        assert!(
            kernel_write_backstop_blocks(BgLimits::default().max_output_bytes) > 0,
            "块数不得为 0"
        );
    }

    /// 等一条目离开 `Running`：直接阻塞等子进程退出，不轮询（轮询在 8 路并行下会因调度饥饿超时）。
    fn wait_done(tasks: &BackgroundTasks, handle: BgHandle, session: &str) -> BgState {
        tasks.wait_for_exit(handle, session)
    }

    /// 句柄号单调递增、永不复用：连开两条得 `bg1`/`bg2`，淘汰后下一条是 `bg3`。
    #[test]
    fn handles_are_monotonic_and_never_reused() {
        let dir = test_dir("bg_handles");
        let tasks = BackgroundTasks::new(dir.clone(), limits(1));
        let cwd = std::env::temp_dir();

        let first = tasks.start("s", "true", &cwd, None).unwrap();
        wait_done(&tasks, first, "s");
        let second = tasks.start("s", "true", &cwd, None).unwrap();
        assert_eq!(first, BgHandle(1));
        assert_eq!(second, BgHandle(2));
        assert_eq!(first.label(), "bg1");
        assert_eq!(second.label(), "bg2");

        // 未投出的完成项到上限（1 条）⇒ 下一条必须淘汰**最旧的已完成**条目。
        wait_done(&tasks, second, "s");
        let third = tasks.start("s", "true", &cwd, None).unwrap();
        assert_eq!(third, BgHandle(3), "句柄号不得因淘汰而回退");
        assert!(
            tasks.snapshot(first, "s").is_none(),
            "被淘汰的条目应从注册表消失"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 会话核对：用会话 A 的句柄问会话 B ⇒ 未知句柄。
    #[test]
    fn snapshot_rejects_a_mismatched_session() {
        let dir = test_dir("bg_session");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        let handle = tasks.start("session-a", "true", &cwd, None).unwrap();
        assert!(tasks.snapshot(handle, "session-a").is_some());
        assert!(
            tasks.snapshot(handle, "session-b").is_none(),
            "会话不匹配 ⇒ 命中不到条目（对模型表现为未知句柄）"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 启动失败不产生条目：工作目录不存在 ⇒ `start` 返回 `Err` 且条目数不变。
    #[test]
    fn a_failed_start_leaves_no_entry() {
        let dir = test_dir("bg_failed_start");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        tasks.start("s", "true", &cwd, None).unwrap();
        let before = tasks.entry_count();

        let missing = dir.join("no-such-directory");
        let result = tasks.start("s", "true", &missing, None);
        assert_eq!(tasks.entry_count(), before, "启动失败不得留下条目");
        let error = result.expect_err("工作目录不存在 ⇒ 启动失败");
        assert!(matches!(error, BgError::Spawn { .. }), "got {error:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// 输出文件落在 `<bg_root>/<session>/bg<N>.log`。
    #[test]
    fn output_file_lands_in_the_session_directory() {
        let dir = test_dir("bg_output_path");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        let handle = tasks.start("sess-1", "echo hello-bg", &cwd, None).unwrap();
        let state = wait_done(&tasks, handle, "sess-1");
        assert_eq!(state, BgState::Exited(Some(0)));

        let expected = dir.join("sess-1").join("bg1.log");
        assert!(expected.exists(), "输出文件应落在 {expected:?}");
        let snapshot = tasks.snapshot(handle, "sess-1").unwrap();
        assert_eq!(snapshot.output_path, expected);
        assert!(snapshot.output_bytes > 0, "输出字节数应大于 0");
        let content = fs::read_to_string(&expected).unwrap();
        assert!(
            content.contains("hello-bg"),
            "stdout 与 stderr 合并进同一个文件，实际内容：{content:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 条目数到 `max_entries`（只算未投出的完成项）时淘汰最旧的一条；在跑项不参与计数。
    #[tokio::test]
    async fn a_full_table_evicts_the_oldest_completed_entry() {
        let dir = test_dir("bg_evict");
        let tasks = BackgroundTasks::new(dir.clone(), limits(1));
        let cwd = std::env::temp_dir();

        let finished = tasks.start("s", "true", &cwd, None).unwrap();
        let running = tasks.start("s", "sleep 30", &cwd, None).unwrap();
        wait_done(&tasks, finished, "s");

        // 未投出的完成项：1 条（`finished`）= 上限 ⇒ 下一条启动必须先淘汰它。
        let third = tasks.start("s", "true", &cwd, None).unwrap();
        assert_eq!(third, BgHandle(3));
        assert!(
            tasks.snapshot(finished, "s").is_none(),
            "最旧的已完成条目应被淘汰"
        );
        assert!(
            !dir.join("s").join("bg1.log").exists(),
            "被淘汰条目的落盘文件应一并删除"
        );
        assert!(
            tasks.snapshot(running, "s").is_some(),
            "在跑的条目不得被淘汰"
        );

        // 清理：杀掉还在跑的进程组并收尸，不留孤儿。
        let snapshot = tasks.snapshot(running, "s").unwrap();
        let _ = kill_group(snapshot.pid);
        tasks.sweep().await;

        let _ = fs::remove_dir_all(&dir);
    }

    /// 完成时恰好一条 `Deferred`，连续多次 `sweep` 不重发。
    #[tokio::test]
    async fn a_completion_is_delivered_exactly_once() {
        let dir = test_dir("bg_deliver_once");
        let tasks = Arc::new(BackgroundTasks::new(dir.clone(), BgLimits::default()));
        tasks.set_completion_renderer(|candidate| Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: format!("[{}] done", candidate.handle.label()),
            }],
        });
        let sink = Arc::new(QueueBoundarySource::new());
        let _binding = tasks.bind_deferred(Arc::clone(&sink));

        let handle = tasks
            .start("s", "true", &std::env::temp_dir(), None)
            .unwrap();
        wait_done(&tasks, handle, "s");

        // 再跑几轮：落 `Delivered` 后不得重发。
        for _ in 0..5 {
            tasks.sweep().await;
        }
        let mut delivered = 0;
        while let Some(boundary) = sink.take() {
            match boundary {
                Boundary::Deferred { handle, .. } => {
                    assert_eq!(handle, "bg1");
                    delivered += 1;
                }
                other => panic!("只应有 Deferred，得到 {other:?}"),
            }
        }
        assert_eq!(delivered, 1, "同一条结果只能投一次");

        let _ = fs::remove_dir_all(&dir);
    }

    /// 未绑落点时结果留表；绑定后补投只补一次。
    #[tokio::test]
    async fn an_unbound_completion_waits_for_the_next_turn() {
        let dir = test_dir("bg_unbound");
        let tasks = Arc::new(BackgroundTasks::new(dir.clone(), BgLimits::default()));
        tasks.set_completion_renderer(|candidate| Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: candidate.handle.label(),
            }],
        });

        let handle = tasks
            .start("s", "true", &std::env::temp_dir(), None)
            .unwrap();
        wait_done(&tasks, handle, "s");
        // 未绑定 ⇒ 清扫只把条目留在表里（`Pending`），不投。
        tasks.sweep().await;
        assert!(
            tasks.snapshot(handle, "s").is_some(),
            "未投出的完成项必须留在表里"
        );

        let sink = Arc::new(QueueBoundarySource::new());
        let _binding = tasks.bind_deferred(Arc::clone(&sink));
        tasks.sweep().await;
        assert!(sink.take().is_some(), "绑定后的第一轮清扫应补投");
        tasks.sweep().await;
        assert!(sink.take().is_none(), "已投出的结果不得重复补投");

        let _ = fs::remove_dir_all(&dir);
    }

    /// `take_completions` 只取本会话、只取 `Pending`，取出后同一 tick 不再取。
    #[test]
    fn take_completions_claims_once_and_filters_by_session() {
        let dir = test_dir("bg_take_completions");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        let mine = tasks.start("mine", "true", &cwd, None).unwrap();
        let other = tasks.start("other", "true", &cwd, None).unwrap();
        wait_done(&tasks, mine, "mine");
        wait_done(&tasks, other, "other");

        let claimed = tasks.take_completions("mine");
        assert_eq!(claimed.len(), 1, "只取本会话的完成项");
        assert_eq!(claimed[0].handle, mine);
        assert!(
            tasks.take_completions("mine").is_empty(),
            "已认领（InFlight）的条目不得被重复取出"
        );

        // 投不出去 ⇒ 退回 `Pending`，下轮可取。
        tasks.requeue(mine);
        assert_eq!(
            tasks.take_completions("mine").len(),
            1,
            "requeue 后应可重投"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 判据是可重入性而非计时：`Mutex` 不可重入，持锁渲染时探针再取注册表锁会死锁（独立线程限时 join ⇒ 确定性超时）；「锁内不读输出文件」本模块黑盒验不到。
    #[tokio::test]
    async fn the_renderer_runs_outside_the_registry_lock() {
        let dir = test_dir("bg_lock_render");
        let tasks = Arc::new(BackgroundTasks::new(dir.clone(), BgLimits::default()));
        *RENDERER_PROBE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&tasks));
        tasks.set_completion_renderer(probe_renderer);
        let sink = Arc::new(QueueBoundarySource::new());
        let _binding = tasks.bind_deferred(Arc::clone(&sink));

        let handle = tasks
            .start("s", "true", &std::env::temp_dir(), None)
            .unwrap();
        // 用 `snapshot` 收尸（不认领完成项）⇒ 条目落到 Exited + Pending，等下一次清扫投递。
        for _ in 0..200 {
            if tasks.snapshot(handle, "s").unwrap().state != BgState::Running {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(
            tasks.snapshot(handle, "s").unwrap().state,
            BgState::Running,
            "命令应先结束（否则下面量的是「没东西可投」）"
        );

        let sweep_tasks = Arc::clone(&tasks);
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // 同步入口：本用例要证的是「渲染不在锁内」，独立线程里不能 await。
            sweep_tasks.sweep_blocking();
            let _ = sender.send(());
        });
        receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("清扫在 10s 内没返回 —— 渲染回调被要求在锁内执行（自死锁）");

        let observed = RENDER_RECORD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(observed.len(), 1, "这一次清扫应恰好渲染一条完成项");
        assert!(
            observed[0] >= 1,
            "渲染期间应能读到注册表（读到的是 {}）",
            observed[0]
        );

        *RENDERER_PROBE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        let _ = fs::remove_dir_all(&dir);
    }

    /// 探针渲染器能拿到的注册表（只在本用例里设上）：`CompletionRenderer` 是 `fn` 指针，不能捕获环境。
    static RENDERER_PROBE: Mutex<Option<Arc<BackgroundTasks>>> = Mutex::new(None);

    /// 探针渲染器每次被调用时，在注册表里读到的条目数。
    static RENDER_RECORD: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    /// 探针渲染器 —— 回调体内**再取一次注册表锁**，证明它不在锁内被调。
    fn probe_renderer(candidate: &BgCompletion) -> Message {
        let tasks = RENDERER_PROBE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("探针未安装");
        let observed = tasks.entry_count();
        RENDER_RECORD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(observed);
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: format!("[{}] probe", candidate.handle.label()),
            }],
        }
    }

    /// `InFlight` 超 2 tick 未落状态 ⇒ 回 `Pending` 重投（宁可重复，绝不丢失）。
    #[tokio::test]
    async fn an_interrupted_delivery_is_repaired_by_the_next_ticks() {
        let dir = test_dir("bg_inflight_repair");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        let handle = tasks.start("s", "true", &cwd, None).unwrap();
        wait_done(&tasks, handle, "s");

        // 模拟「认领后那次投递被中断」：只取不落状态。
        assert_eq!(tasks.take_completions("s").len(), 1);
        assert!(
            tasks.take_completions("s").is_empty(),
            "InFlight 期间不可重取"
        );

        // 未超时前不得抢回（否则同一 tick 内会重投多次）。
        tasks.sweep().await;
        assert!(tasks.take_completions("s").is_empty(), "未超时就不该重取");

        // 超过 2 tick ⇒ 回 `Pending`，可重投。
        std::thread::sleep(SWEEP_TICK * INFLIGHT_TICKS + Duration::from_millis(50));
        tasks.sweep().await;
        assert_eq!(
            tasks.take_completions("s").len(),
            1,
            "超时未落的 InFlight 必须回归 Pending"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 在跑项（上限 4）与未投出完成项（上限 8）分开计数，互不挤占。
    #[tokio::test]
    async fn running_and_pending_are_counted_separately() {
        let dir = test_dir("bg_separate_quota");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        // 先把 2 条完成项堆起来（不投递）。
        let done: Vec<BgHandle> = (0..2)
            .map(|_| tasks.start("s", "true", &cwd, None).unwrap())
            .collect();
        for handle in &done {
            wait_done(&tasks, *handle, "s");
        }

        // 再开满在跑名额（4 条）—— 完成项不占名额 ⇒ 不得报错。
        let running: Vec<BgHandle> = (0..4)
            .map(|_| tasks.start("s", "sleep 30", &cwd, None).unwrap())
            .collect();
        for handle in &done {
            assert!(
                tasks.snapshot(*handle, "s").is_some(),
                "在跑项不得把未投出的完成项挤掉"
            );
        }

        // 清理：杀掉还在跑的进程组并收尸，不留孤儿。
        for handle in running {
            let snapshot = tasks.snapshot(handle, "s").unwrap();
            let _ = kill_group(snapshot.pid);
        }
        tasks.sweep().await;

        let _ = fs::remove_dir_all(&dir);
    }

    /// 投递中的条目既不得被淘汰也不得被投出：abort 掉的条目不投。
    #[tokio::test]
    async fn inflight_entries_are_neither_evicted_nor_killed_after_abort() {
        let dir = test_dir("bg_inflight_evict");
        let tasks = BackgroundTasks::new(dir.clone(), limits(1));
        let cwd = std::env::temp_dir();

        // ── ① `InFlight` 不参与淘汰（占了名额，但删不得）──
        let finished = tasks.start("s", "true", &cwd, None).unwrap();
        wait_done(&tasks, finished, "s");
        assert_eq!(tasks.take_completions("s").len(), 1);
        let error = tasks
            .start("s", "true", &cwd, None)
            .expect_err("投递中的条目不可淘汰 ⇒ 新启动必须报错，而不是删掉它");
        assert!(matches!(error, BgError::TableFull { .. }), "got {error:?}");
        // 投出去后它不再占名额 ⇒ 新启动才行。
        tasks.finish_delivery(finished, true);
        let third = tasks.start("s", "true", &cwd, None).unwrap();
        assert_eq!(third, BgHandle(2), "失败的启动不消耗句柄号");

        // ── ② abort 杀掉的条目不投递 ──
        let doomed = tasks.start("s", "sleep 30", &cwd, None).unwrap();
        assert!(tasks.kill(doomed, "s"));
        tasks.sweep().await;
        assert!(
            !tasks
                .take_completions("s")
                .iter()
                .any(|claimed| claimed.handle == doomed),
            "被 harness 杀掉的命令不得投递"
        );
        // 清理：收掉可能还没退的进程。
        tasks.sweep().await;

        let _ = fs::remove_dir_all(&dir);
    }

    /// `adopt` 的输出正文由调用方补录（`append_output` 负责创建文件），且必须在锁外写。
    #[tokio::test]
    async fn an_adopted_child_accepts_appended_output() {
        let dir = test_dir("bg_adopt_append");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());

        let child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let handle = tasks.adopt(
            Child::PlainSync {
                child,
                permit: crate::process_pool::Permit::placeholder(&std::sync::Arc::new(crate::process_pool::ProcessPool::new(2))),
            },
            "s",
            "sleep 30".to_string(),
            std::env::temp_dir(),
        );

        assert!(tasks.append_output(handle, "alpha\n"));
        let snapshot = tasks.snapshot(handle, "s").unwrap();
        assert_eq!(snapshot.output_bytes, 6, "补录的正文应落进输出文件");
        assert!(
            !tasks.append_output(BgHandle(9999), "beta\n"),
            "未知句柄不得凭空建出输出文件"
        );

        // 清理：杀掉收养的进程组并收尸，不留孤儿。
        let _ = kill_group(snapshot.pid);
        tasks.sweep().await;

        let _ = fs::remove_dir_all(&dir);
    }

    /// 过期的条目必须真的被杀掉 —— 「锁外杀」不是「不杀」。
    #[tokio::test]
    async fn an_expired_entry_is_actually_killed_outside_the_lock() {
        let dir = test_dir("bg_timeout_kill");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        // 寿命 0 ⇒ 第一次清扫就到期。
        let handle = tasks
            .start("s", "sleep 30", &cwd, Some(Duration::ZERO))
            .unwrap();
        tasks.sweep().await;
        let snapshot = tasks.snapshot(handle, "s").unwrap();
        assert_eq!(snapshot.state, BgState::Killed, "到期条目应标 Killed");

        // `kill` 是异步的，且死后要先收尸（僵尸仍占 pid，`kill -0` 对它照样成功）。
        let mut gone = false;
        for _ in 0..200 {
            tasks.sweep().await;
            if process_is_gone(snapshot.pid) {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "到期条目必须被杀掉（不是只改状态）");

        let _ = fs::remove_dir_all(&dir);
    }

    /// 进程是否真的不在（`kill -0` 报告没有这个 pid）。
    fn process_is_gone(pid: u32) -> bool {
        !Command::new("sh")
            .arg("-c")
            .arg(format!("kill -0 {pid}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    /// `adopt` 登记的条目与 `start` 的条目同构：被清扫收尸后即可投递。
    #[test]
    fn an_adopted_child_is_reaped_and_deliverable() {
        let dir = test_dir("bg_adopt");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());

        let child = Command::new("sh")
            .arg("-c")
            .arg("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let pool = Arc::new(crate::process_pool::ProcessPool::new(2));
        let permit = crate::process_pool::Permit::placeholder(&pool);
        let reactor = crate::reactor::ExitReactor::start(Arc::clone(&pool)).unwrap();
        pool.track(permit, pid);
        reactor.register(pid).unwrap();
        let handle = tasks.adopt(
            Child::PlainSync { child, permit: crate::process_pool::Permit::placeholder(&pool) },
            "s",
            "true".to_string(),
            std::env::temp_dir(),
        );

        wait_done(&tasks, handle, "s");
        let claimed = tasks.take_completions("s");
        assert_eq!(claimed.len(), 1, "过继的条目与自启的条目一样要投递");
        assert_eq!(claimed[0].handle, handle);

        let _ = fs::remove_dir_all(&dir);
    }

    /// 落盘根目录必须是绝对路径 —— 相对路径会把产物落进用户的工作区。
    #[test]
    fn a_relative_root_is_rejected() {
        let tasks = BackgroundTasks::new(PathBuf::from("relative/bg-root"), BgLimits::default());
        let error = tasks
            .start("s", "true", &std::env::temp_dir(), None)
            .expect_err("相对路径必须被拒绝");
        assert!(matches!(error, BgError::RelativeRoot(_)), "got {error:?}");
        assert_eq!(tasks.entry_count(), 0);
    }

    /// `remove_session_dir` 删掉整个会话目录，且拒绝路径穿越。
    #[test]
    fn remove_session_dir_deletes_the_directory_and_rejects_traversal() {
        let dir = test_dir("bg_remove_dir");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        tasks.start("sess-1", "true", &cwd, None).unwrap();
        let session_dir = dir.join("sess-1");
        assert!(session_dir.is_dir(), "会话目录应已建好");

        tasks.remove_session_dir("sess-1").expect("删除会话目录");
        assert!(
            !session_dir.exists(),
            "会话目录应被整体删除（其下的输出文件随之消失）"
        );
        // 幂等：目录已经不在了 ⇒ 不报错。
        tasks
            .remove_session_dir("sess-1")
            .expect("删除不存在的目录应幂等成功");

        // 路径穿越：会话 id 含分隔符 / 是 `..` ⇒ 一律拒绝，且**不删任何东西**。
        let outside = dir.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        for bad in ["../outside", "a/b", "..", "."] {
            let error = tasks
                .remove_session_dir(bad)
                .expect_err("路径穿越的会话 id 必须被拒绝");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::InvalidInput,
                "会话 id {bad:?} 应被拒绝"
            );
        }
        assert!(
            outside.join("keep.txt").exists(),
            "拒绝的会话 id 不得删掉落盘根之外的文件"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// `/new` 之后新会话收不到旧会话的完成项：老条目只等淘汰，不挤占新会话。
    #[test]
    fn after_new_session_the_old_completions_are_not_delivered() {
        let dir = test_dir("bg_new_session");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        let stale = tasks.start("old", "true", &cwd, None).unwrap();
        wait_done(&tasks, stale, "old");

        assert!(
            tasks.take_completions("new").is_empty(),
            "新会话不得收到旧会话的完成项"
        );

        // 旧会话已全部终态 ⇒ `kill_all` 无事可做，且不报错。
        tasks.kill_all("old");
        assert!(tasks.running_handles("old").is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    /// 会话 id 含路径分隔符时必须被拒绝 —— 落盘目录不得逃出 `<root>/<session>/`。
    #[test]
    fn a_session_with_a_separator_is_rejected() {
        let dir = test_dir("bg_bad_session");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let error = tasks
            .start("../escape", "true", &std::env::temp_dir(), None)
            .expect_err("含分隔符的会话 id 必须被拒绝");
        assert!(matches!(error, BgError::InvalidSession(_)), "got {error:?}");
        assert_eq!(tasks.entry_count(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    /// `has_pending` 只认「已终态且未投递」；`notify` 只在有新完成时播报，否则空闲态每 100ms 醒一次。
    #[tokio::test]
    async fn notify_only_on_new_completion() {
        let dir = test_dir("bg_notify");
        let tasks = Arc::new(BackgroundTasks::new(dir.clone(), BgLimits::default()));
        let cwd = std::env::temp_dir();

        // 还在跑：既不是待投，也不会播报。
        let _running = tasks.start("s", "sleep 0.4", &cwd, None).unwrap();
        assert!(
            !tasks.has_pending("s"),
            "还在跑的命令不算待投（`has_pending` 必须同时看进程状态）"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(150), tasks.notified())
                .await
                .is_err(),
            "没有新完成时不得播报（否则空闲态每 tick 醒一次）"
        );
        assert!(
            !tasks.has_pending("other"),
            "别的会话（以及不存在的会话）不得算待投"
        );

        // 等它自己跑完，再由**清扫**推进到终态 —— 这就是生产侧的那条路径。
        let mut announced = false;
        for _ in 0..200 {
            tasks.sweep().await;
            if tokio::time::timeout(Duration::from_millis(20), tasks.notified())
                .await
                .is_ok()
            {
                assert!(
                    tasks.has_pending("s"),
                    "播报时必须真的有新完成 —— 无条件播报会让空闲态每 tick 醒一次"
                );
                announced = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(announced, "命令跑完后清扫必须播报一次唤醒");
        assert!(tasks.has_pending("s"), "已终态且未投递 ⇒ 必须算待投");
        assert!(!tasks.has_pending("other"), "会话过滤不得失效");

        // 投出之后不再是待投（此时也不再有新完成 ⇒ 不再播报）。
        tasks.set_completion_renderer(|candidate| Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: candidate.handle.label(),
            }],
        });
        let sink = Arc::new(QueueBoundarySource::new());
        let _binding = tasks.bind_deferred(Arc::clone(&sink));
        tasks.sweep().await;
        assert!(sink.take().is_some(), "绑定后应投出那条完成项");
        assert!(!tasks.has_pending("s"), "已投出的不得再算待投");
        assert!(
            tokio::time::timeout(Duration::from_millis(150), tasks.notified())
                .await
                .is_err(),
            "已投出、且没有新完成 ⇒ 不得再播报"
        );

        // 清理：确认没有遗留进程（`running` 早已跑完）。
        tasks.kill_all("s");
        tasks.sweep().await;
        assert!(tasks.running_handles("s").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// **异步化可判定**：`sweep` 的杀进程必须在**别的线程**上跑（`spawn_blocking`），不能在调用线程同步 fork。
    /// 单线程运行时下「调用线程就是 runtime 线程」 ⇒ 同步实现在这里会记录到自己这个 id，断言变红。
    #[cfg(unix)]
    // 探针是进程级全局：整段持锁是测试隔离要求，`current_thread` 运行时下 guard 不跨线程发送。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn sweep_kills_on_a_blocking_thread_not_the_caller() {
        let _guard = crate::proc_group::PROBE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = test_dir("bg_async_kill");
        let tasks = BackgroundTasks::new(dir.clone(), BgLimits::default());
        let cwd = std::env::temp_dir();

        // 寿命 0 ⇒ 第一次清扫就到期，必然走到杀进程那条路径。
        tasks
            .start("s", "sleep 30", &cwd, Some(Duration::ZERO))
            .unwrap();

        crate::proc_group::KILL_THREADS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        tasks.sweep().await;

        let recorded = crate::proc_group::KILL_THREADS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        assert!(!recorded.is_empty(), "前提：这一趟必须真的杀了进程组");
        let me = std::thread::current().id();
        assert!(
            recorded.iter().all(|id| *id != me),
            "杀进程组必须在阻塞线程池上跑，不得占住调用线程（实际线程：{recorded:?}）"
        );

        tasks.kill_all("s");
        tasks.sweep().await;
        let _ = fs::remove_dir_all(&dir);
    }
}
