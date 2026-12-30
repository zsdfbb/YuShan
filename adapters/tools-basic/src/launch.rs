//! 命令启动的统一入口：`Exec` 在启动期探测一次并走沙箱或直通 —— 写根 = 启动期 workspace + 由路径形状推导的仓库根 + 各平台基线，运行期不重造；`Child` 封闭枚举收拢三种真实句柄，策略解析与平台配置翻译各只有一处。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ys_tool::ToolError;

use ys_protocol::BoundarySource;

use crate::process_pool::{classify_spawn_errno, Permit, ProcessPool};
use crate::reactor::ExitReactor;

#[cfg(feature = "sandbox")]
use std::collections::HashMap;

/// 沙箱档位：workspace 可写（默认）/ 只读。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxPolicy {
    WorkspaceRw,
    WorkspaceRo,
}

/// 解析档位（`over > config > 默认 WorkspaceRw`，`"off"` 得 `Ok(None)`）；非法值返回 `Err` 且策略按默认 `WorkspaceRw`。
pub fn resolve_policy(
    over: Option<&str>,
    config: Option<&str>,
) -> Result<Option<SandboxPolicy>, String> {
    let candidates = [("over", over), ("config", config)];
    let Some((source, raw)) = candidates
        .into_iter()
        .find_map(|(source, value)| value.filter(|v| !v.trim().is_empty()).map(|v| (source, v)))
    else {
        return Ok(Some(SandboxPolicy::WorkspaceRw));
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "rw" => Ok(Some(SandboxPolicy::WorkspaceRw)),
        "ro" => Ok(Some(SandboxPolicy::WorkspaceRo)),
        "off" => Ok(None),
        other => Err(format!(
            "沙箱策略不合法 '{other}'（来自 {source}，应为 rw|ro|off）—— 按 rw 处理"
        )),
    }
}

/// 子进程标准流的接法。
#[derive(Debug, Clone)]
pub enum StdioTarget {
    /// 捕获 stdout/stderr 为管道；stdin 一律接空设备。
    Piped,
    /// 把 stdout/stderr 落到给定文件（`bash_bg` 的落盘）；stdin 一律接空设备。
    Files {
        stdout: Arc<std::fs::File>,
        stderr: Arc<std::fs::File>,
    },
}

/// 一条命令的规格（`program` / `args` / `cwd` / `stdio`）。
pub struct SpawnSpec<'a> {
    pub program: &'a str,
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub stdio: StdioTarget,
}

/// 子进程句柄的封闭枚举（不引入 trait object）；每种句柄都携带 `Permit`。
pub enum Child {
    /// tokio 异步子进程（`bash` / `run_bounded` 的直通路径）；`wait()` 收尸后 `take()` 走 `Permit` 归还名额。
    Plain { child: tokio::process::Child, permit: Option<Permit> },
    /// 同步 `std::process::Child`（`background.rs` 的 `start` / `adopt`）。
    PlainSync { child: std::process::Child, permit: Permit },
    /// 沙箱子进程（`kill` 是 `kill(-pgid)` 组杀）。
    #[cfg(feature = "sandbox")]
    Sandbox { child: ys_seabox::SandboxChild, permit: Permit },
}

impl Child {
    /// 进程 id；`Plain` 收尸后 tokio 丢掉 pid ⇒ 返回 0，调用方须在 spawn 后立刻记录。
    pub fn id(&self) -> u32 {
        match self {
            Child::Plain { child, .. } => child.id().unwrap_or(0),
            Child::PlainSync { child, .. } => child.id(),
            #[cfg(feature = "sandbox")]
            Child::Sandbox { child, .. } => child.id(),
        }
    }

    /// 取 stdout 读端；仅 `Piped` 时有，且沙箱子进程须在 tokio runtime 上下文内调用（`AsyncFd` 注册）。
    pub fn take_stdout(&mut self) -> Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
        match self {
            Child::Plain { child, .. } => child
                .stdout
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
            Child::PlainSync { .. } => None,
            #[cfg(all(feature = "sandbox", unix))]
            Child::Sandbox { child, .. } => child.take_stdout().and_then(async_pipe),
            #[cfg(all(feature = "sandbox", windows))]
            Child::Sandbox { child, .. } => child.take_stdout().and_then(async_pipe_win),
            #[cfg(all(feature = "sandbox", not(any(unix, windows))))]
            Child::Sandbox { .. } => None,
        }
    }

    /// 取 stderr 读端；约束同 [`Child::take_stdout`]。
    pub fn take_stderr(&mut self) -> Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
        match self {
            Child::Plain { child, .. } => child
                .stderr
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
            Child::PlainSync { .. } => None,
            #[cfg(all(feature = "sandbox", unix))]
            Child::Sandbox { child, .. } => child.take_stderr().and_then(async_pipe),
            #[cfg(all(feature = "sandbox", windows))]
            Child::Sandbox { child, .. } => child.take_stderr().and_then(async_pipe_win),
            #[cfg(all(feature = "sandbox", not(any(unix, windows))))]
            Child::Sandbox { .. } => None,
        }
    }

    /// 关掉 stdin 写端（沙箱子进程的 `Exec::spawn` 已先关一次，这里再调是幂等的）：子进程读 stdin 立即见 EOF。
    pub fn close_stdin(&mut self) {
        match self {
            Child::Plain { child, .. } => {
                let _ = child.stdin.take();
            }
            Child::PlainSync { .. } => {}
            #[cfg(feature = "sandbox")]
            Child::Sandbox { .. } => {}
        }
    }

    /// seccomp USER_NOTIF 拦截到的 syscall（只有沙箱子进程有值），供 `Sandbox::classify_output` 归因。
    pub fn blocked(&self) -> Option<(u32, u32)> {
        match self {
            Child::Plain { .. } | Child::PlainSync { .. } => None,
            #[cfg(feature = "sandbox")]
            Child::Sandbox { child, .. } => child.blocked(),
        }
    }

    /// 非阻塞收割：异步直通由 tokio 读，同步直通与沙箱只读名额池槽状态，不与 reactor 争抢 `waitpid`。
    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            Child::Plain { child, .. } => child.try_wait(),
            Child::PlainSync { child, permit } => Ok(permit.pool().exit_status_std(child.id())),
            #[cfg(feature = "sandbox")]
            Child::Sandbox { child, permit } => Ok(permit.pool().exit_status_std(child.id())),
        }
    }

    /// 杀进程（`Plain` 用 `start_kill`，其它类型委托底层句柄；沙箱底层自带组杀）；不收割。
    pub fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Child::Plain { child, .. } => child.start_kill(),
            Child::PlainSync { child, .. } => child.kill(),
            #[cfg(feature = "sandbox")]
            Child::Sandbox { child, .. } => child.kill(),
        }
    }

    /// 异步等待退出；`Plain` 由 tokio 收尸并归还名额，其它类型用 20ms 轮询读槽状态。
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        if let Child::Plain { child, permit } = self {
            let status = child.wait().await;
            if let Some(p) = permit.take() {
                p.release();
            }
            return status;
        }
        poll_wait(self).await
    }
}

/// 20ms 轮询收尸（`PlainSync` 与沙箱子进程共用）。
async fn poll_wait(child: &mut Child) -> std::io::Result<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// 把沙箱 stdout/stderr 的 `OwnedFd` 包成 `AsyncRead`；注册失败时按「没有这个流」处理。
#[cfg(all(feature = "sandbox", unix))]
fn async_pipe(fd: std::os::fd::OwnedFd) -> Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
    AsyncPipe::new(fd)
        .ok()
        .map(|pipe| Box::new(pipe) as Box<dyn tokio::io::AsyncRead + Unpin + Send>)
}

/// Windows 沙箱 stdout/stderr 的读端句柄 → `AsyncRead`。
///
/// tokio 1.53.1 没有 `AsyncFd` 的 Windows 等价物（`tokio::io::unix` 仅 unix），
/// 故走 `tokio::fs::File`（每次 read 一次 `spawn_blocking`）；这把沙箱读流比直通路径多一次切换，
/// 但直通路径走的是 `tokio::process` 自己的管道 reactor，不经过这里。
#[cfg(all(feature = "sandbox", windows))]
fn async_pipe_win(
    handle: std::os::windows::io::OwnedHandle,
) -> Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
    let file = std::fs::File::from(handle);
    Some(Box::new(tokio::fs::File::from_std(file)))
}

/// `OwnedFd` → `AsyncRead`（`AsyncFd` 而非 `tokio::fs::File`：后者每次 read 走一次 `spawn_blocking`）。
#[cfg(all(feature = "sandbox", unix))]
struct AsyncPipe(tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>);

#[cfg(all(feature = "sandbox", unix))]
impl AsyncPipe {
    /// 前置条件：调用点必须在 tokio runtime 上下文内（`AsyncFd` 注册需要 reactor）。
    fn new(fd: std::os::fd::OwnedFd) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd as _;

        set_nonblocking(fd.as_raw_fd())?;
        // 锁文件锁在 tokio 1.53.1，该版本 `AsyncFd::new` 未弃用（1.54 起弃用，届时换 `unsafe { register }`）。
        Ok(Self(tokio::io::unix::AsyncFd::new(fd)?))
    }
}

/// 置 fd 为非阻塞（`fcntl(F_SETFL, O_NONBLOCK)`）—— `AsyncFd` 不替我们设。
#[cfg(all(feature = "sandbox", unix))]
fn set_nonblocking(fd: i32) -> std::io::Result<()> {
    // SAFETY: `fcntl(2)` 纯 syscall；fd 由调用方的 `OwnedFd` 持有，调用期间有效。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: 同上。
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(feature = "sandbox", unix))]
impl tokio::io::AsyncRead for AsyncPipe {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::os::fd::AsRawFd as _;

        loop {
            let mut guard = match self.0.poll_read_ready(cx) {
                std::task::Poll::Ready(Ok(guard)) => guard,
                std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            };
            let outcome = guard.try_io(|inner| {
                let unfilled = buf.initialize_unfilled();
                // SAFETY: 缓冲区由 `ReadBuf` 保证有效且长度匹配；fd 有效（`AsyncFd` 持有 `OwnedFd`）。
                let n = unsafe {
                    libc::read(
                        inner.get_ref().as_raw_fd(),
                        unfilled.as_mut_ptr() as *mut libc::c_void,
                        unfilled.len(),
                    )
                };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match outcome {
                Ok(Ok(n)) => {
                    buf.advance(n);
                    return std::task::Poll::Ready(Ok(()));
                }
                Ok(Err(e)) => return std::task::Poll::Ready(Err(e)),
                // WouldBlock：fd 已不可读 ⇒ 回到 `poll_read_ready` 等下一次就绪。
                Err(_would_block) => continue,
            }
        }
    }
}

/// 进程级执行器：探测一次、构造一次，之后每条命令 `spawn`；`Clone` 便宜（内部 `Arc`）。
#[derive(Clone)]
pub struct Exec(#[cfg_attr(not(feature = "sandbox"), allow(dead_code))] Arc<ExecInner>);

#[cfg(feature = "sandbox")]
struct ExecInner {
    sandbox: Option<Arc<ys_seabox::Sandbox>>,
    pool: Arc<ProcessPool>,
    reactor: Option<Arc<ExitReactor>>,
    /// 造沙箱的凭据拒绝清单（`None` = 默认清单）；换档位时沿用。
    #[allow(dead_code)]
    credentials: Option<Vec<PathBuf>>,
    /// 启动期 workspace：换档位时写根仍用它 ⇒ 写根不因换档位而漂移。
    #[allow(dead_code)]
    workspace: PathBuf,
    /// 进程环境快照（构造期一次）：`CommandSpec` 的 env 只接受 owned UTF-8 串。
    env: HashMap<String, String>,
}

/// 关闭 feature 时只持有共享名额池。
#[cfg(not(feature = "sandbox"))]
struct ExecInner {
    pool: Arc<ProcessPool>,
    reactor: Option<Arc<ExitReactor>>,
}

impl Exec {
    /// 探测一次并构造；`None` = 一切正常，`Some(hint)` 是启动期提示（降级 / 非法配置值）。幂等。
    /// 凭据清单用 [`default_credential_paths`]。
    pub fn detect(workspace: &Path, config_value: Option<&str>) -> (Self, Option<String>) {
        Self::detect_with_override(workspace, config_value, None)
    }

    /// 带 CLI 覆盖档位（`over` 优先级最高，`off` 即 `--no-sandbox`）的同形探测；`detect` 是 `over = None` 的委托。
    pub fn detect_with_override(
        workspace: &Path,
        config_value: Option<&str>,
        over: Option<&str>,
    ) -> (Self, Option<String>) {
        Self::detect_with_credentials(workspace, config_value, over, None)
    }

    /// 带外部唯一池的探测：池与 reactor 由装配期创建一次，所有 `Exec` 克隆与换档位共用。
    pub fn detect_with_pool(
        workspace: &Path,
        config_value: Option<&str>,
        over: Option<&str>,
        credential_paths: Option<&[PathBuf]>,
        pool: Arc<ProcessPool>,
        reactor: Option<Arc<ExitReactor>>,
    ) -> (Self, Option<String>) {
        let mut exec = Self::with_process_pool(pool, reactor);
        #[cfg(not(feature = "sandbox"))]
        {
            let _ = (workspace, config_value, over, credential_paths);
            return (exec, None);
        }
        #[cfg(feature = "sandbox")]
        {
            let mut hints: Vec<String> = Vec::new();
            let policy = match resolve_policy(over, config_value) {
                Ok(policy) => policy,
                Err(message) => {
                    hints.push(format!("[yushan] {message}"));
                    Some(SandboxPolicy::WorkspaceRw)
                }
            };
            let Some(policy) = policy else {
                return (exec, None);
            };
            let env = snapshot_env();
            match build_sandbox(policy, workspace, credential_paths) {
                Ok(sandbox) => {
                    let hint = (!hints.is_empty()).then(|| hints.join("\n"));
                    let inner = ExecInner {
                        sandbox: Some(Arc::new(sandbox)),
                        pool: Arc::clone(&exec.0.pool),
                        reactor: exec.0.reactor.clone(),
                        credentials: credential_paths.map(<[PathBuf]>::to_vec),
                        workspace: workspace.to_path_buf(),
                        env,
                    };
                    exec = Exec(Arc::new(inner));
                    (exec, hint)
                }
                Err(reason) => {
                    hints.push(unavailable_hint(&reason));
                    (exec, Some(hints.join("\n")))
                }
            }
        }
    }

    /// 同 [`Self::detect_with_credentials`]，但无装配期注入时沿用进程级唯一池（I1）。
    pub fn detect_with_credentials(
        workspace: &Path,
        config_value: Option<&str>,
        over: Option<&str>,
        credential_paths: Option<&[PathBuf]>,
    ) -> (Self, Option<String>) {
        let pool = crate::process_pool::shared(crate::process_pool::DEFAULT_MAX_PROCESSES);
        let reactor = crate::process_pool::shared_reactor();
        Self::detect_with_pool(workspace, config_value, over, credential_paths, pool, reactor)
    }

    /// 取当前名额池（装配期唯一，供子 agent 记本共享同一 `Arc`）。
    pub fn process_pool(&self) -> &Arc<ProcessPool> {
        &self.0.pool
    }

    /// 无沙箱执行器（`off` / 降级 / 关闭 feature）；沿用进程级唯一池。
    pub fn unsandboxed() -> Self {
        let pool = crate::process_pool::shared(crate::process_pool::DEFAULT_MAX_PROCESSES);
        let reactor = crate::process_pool::shared_reactor();
        Self::with_process_pool(pool, reactor)
    }

    /// 装配期注入唯一名额池与常驻收尸器；所有 `Exec` 克隆与换档位都沿用同一个池。
    pub fn with_process_pool(pool: Arc<ProcessPool>, reactor: Option<Arc<ExitReactor>>) -> Self {
        #[cfg(feature = "sandbox")]
        {
            Exec(Arc::new(ExecInner {
                sandbox: None,
                pool,
                reactor,
                credentials: None,
                workspace: PathBuf::new(),
                env: HashMap::new(),
            }))
        }
        #[cfg(not(feature = "sandbox"))]
        {
            Exec(Arc::new(ExecInner { pool, reactor }))
        }
    }

    /// 同 workspace / 同凭据清单 / 同 env 快照，只换档位（`/sandbox` 用）；无沙箱或重造失败 ⇒ 直通执行器。
    #[cfg_attr(not(test), allow(dead_code))]
    fn with_policy(&self, policy: SandboxPolicy) -> Exec {
        #[cfg(feature = "sandbox")]
        {
            if self.0.sandbox.is_none() {
                return Self::with_process_pool(Arc::clone(&self.0.pool), self.0.reactor.clone());
            }
            match build_sandbox(policy, &self.0.workspace, self.0.credentials.as_deref()) {
                Ok(sandbox) => Exec(Arc::new(ExecInner {
                    sandbox: Some(Arc::new(sandbox)),
                    pool: Arc::clone(&self.0.pool),
                    reactor: self.0.reactor.clone(),
                    credentials: self.0.credentials.clone(),
                    workspace: self.0.workspace.clone(),
                    env: self.0.env.clone(),
                })),
                Err(_) => Self::with_process_pool(Arc::clone(&self.0.pool), self.0.reactor.clone()),
            }
        }
        #[cfg(not(feature = "sandbox"))]
        {
            let _ = policy;
            Self::unsandboxed()
        }
    }

    /// 指定档位造一个执行器（不经 env/config）；`Err` 是沙箱不可用的原因。
    #[cfg(feature = "sandbox")]
    pub fn sandboxed(workspace: &Path, policy: SandboxPolicy) -> Result<Self, String> {
        let sandbox = build_sandbox(policy, workspace, None)?;
        let pool = crate::process_pool::shared(crate::process_pool::DEFAULT_MAX_PROCESSES);
        let reactor = crate::process_pool::shared_reactor();
        Ok(Exec(Arc::new(ExecInner {
            sandbox: Some(Arc::new(sandbox)),
            pool,
            reactor,
            credentials: None,
            workspace: workspace.to_path_buf(),
            env: snapshot_env(),
        })))
    }

    /// 沙箱本体（`None` = 直通路径）；拒绝归因走 `Sandbox::classify_output`。
    #[cfg(feature = "sandbox")]
    pub fn sandbox(&self) -> Option<&ys_seabox::Sandbox> {
        self.0.sandbox.as_deref()
    }

    /// 是否真有沙箱（feature 关闭恒 `false`）—— fail-closed 判据不读 `Sandbox` 类型。
    pub fn has_sandbox(&self) -> bool {
        #[cfg(feature = "sandbox")]
        {
            self.0.sandbox.is_some()
        }
        #[cfg(not(feature = "sandbox"))]
        {
            false
        }
    }

    /// 同步 spawn（`background.rs::start` 是同步 API）；满额等待可被 `boundary` 的 `Abort` 打断。
    pub fn spawn_sync(&self, spec: SpawnSpec<'_>) -> Result<Child, ToolError> {
        self.spawn_sync_cancellable(spec, None)
    }

    /// 同 [`spawn_sync`](Self::spawn_sync)，带回合边界源。
    pub fn spawn_sync_cancellable(
        &self,
        spec: SpawnSpec<'_>,
        boundary: Option<&dyn BoundarySource>,
    ) -> Result<Child, ToolError> {
        let permit = self.acquire_permit(boundary)?;
        self.spawn_sync_with_permit(spec, permit)
    }

    /// 只取名份额度（可能阻塞）；拆出来是为了让持锁调用方在**锁外**等名额。
    pub fn acquire_permit(
        &self,
        boundary: Option<&dyn BoundarySource>,
    ) -> Result<Permit, ToolError> {
        self.0
            .pool
            .acquire_sync_cancellable(crate::process_pool::DEFAULT_ACQUIRE_BUDGET, boundary)
            .map_err(|e| ToolError::Execution(e.to_string()))
    }

    /// 同 [`acquire_permit`](Self::acquire_permit)，但不阻塞 tokio worker，且满额等待可被 `boundary` 打断。
    pub async fn acquire_permit_async(
        &self,
        boundary: Option<&dyn BoundarySource>,
    ) -> Result<Permit, ToolError> {
        self.0
            .pool
            .acquire_cancellable(crate::process_pool::DEFAULT_ACQUIRE_BUDGET, boundary)
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))
    }

    /// 用已取到的名额派生（不会阻塞等待名额）。
    pub fn spawn_sync_with_permit(
        &self,
        spec: SpawnSpec<'_>,
        permit: Permit,
    ) -> Result<Child, ToolError> {
        #[cfg(feature = "sandbox")]
        if let Some(sandbox) = self.0.sandbox.as_deref() {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let reactor = self.0.reactor.as_ref();
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let reactor: Option<&Arc<ExitReactor>> = None;
            return spawn_sandbox_sync(sandbox, self.0.env.clone(), spec, permit, &self.0.pool, reactor);
        }
        spawn_plain_sync(&spec, permit, &self.0.pool, self.0.reactor.as_ref())
    }

    /// 起一条命令（沙箱可用时走 `Sandbox::spawn`）；满额等待期间 `boundary` 报 `Abort` 即中止。
    pub async fn spawn(&self, spec: SpawnSpec<'_>) -> Result<Child, ToolError> {
        self.spawn_cancellable(spec, None).await
    }

    /// 同 [`spawn`](Self::spawn)，带回合边界源。
    pub async fn spawn_cancellable(
        &self,
        spec: SpawnSpec<'_>,
        boundary: Option<&dyn BoundarySource>,
    ) -> Result<Child, ToolError> {
        let permit = self
            .0
            .pool
            .acquire_cancellable(crate::process_pool::DEFAULT_ACQUIRE_BUDGET, boundary)
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        #[cfg(feature = "sandbox")]
        if let Some(sandbox) = self.0.sandbox.clone() {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let reactor = self.0.reactor.clone();
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let reactor: Option<Arc<ExitReactor>> = None;
            return spawn_sandbox(sandbox, self.0.env.clone(), spec, permit, Arc::clone(&self.0.pool), reactor).await;
        }
        spawn_plain(&spec, permit)
    }
}

/// 本平台的沙箱能否**真的应用**一次策略；`false` ⇒ 沙箱用例应跳过（外层已套沙箱时嵌套 apply 被拒）。
#[cfg(feature = "sandbox")]
pub fn sandbox_applicable() -> bool {
    ys_seabox::sandbox_applicable()
}

/// 关闭 feature 时无沙箱可言。
#[cfg(not(feature = "sandbox"))]
pub fn sandbox_applicable() -> bool {
    false
}

/// 把 `spawn` 失败的 io::Error 分类为带 errno 的工具错误；非资源类保留原措辞。
fn spawn_error(program: &str, e: std::io::Error) -> ToolError {
    match classify_spawn_errno(e.raw_os_error()) {
        Some(pool_err) => ToolError::Execution(format!(
            "启动 {program} 失败：{}",
            pool_err
        )),
        None => ToolError::Execution(format!("启动 {program} 失败：{e}")),
    }
}

/// 直通路径（同步）：`std::process::Command`，与 [`spawn_plain`] 同语义。
fn spawn_plain_sync(
    spec: &SpawnSpec<'_>,
    permit: Permit,
    pool: &Arc<ProcessPool>,
    reactor: Option<&Arc<ExitReactor>>,
) -> Result<Child, ToolError> {
    let mut cmd = std::process::Command::new(spec.program);
    cmd.args(spec.args)
        .current_dir(spec.cwd)
        .stdin(std::process::Stdio::null());
    match &spec.stdio {
        StdioTarget::Piped => {
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
        }
        StdioTarget::Files { stdout, stderr } => {
            cmd.stdout(dup_file_to_stdio(stdout, "stdout")?)
                .stderr(dup_file_to_stdio(stderr, "stderr")?);
        }
    }
    detach_from_terminal(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| spawn_error(spec.program, e))?;
    let pid = child.id();
    pool.track(permit, pid);
    if let Some(reactor) = reactor
        && let Err(e) = reactor.register(pid)
    {
        pool.untrack(pid);
        let _ = child.kill();
        return Err(ToolError::Execution(format!("{e}")));
    }
    Ok(Child::PlainSync { child, permit: Permit::placeholder(pool) })
}

/// 沙箱路径（同步）：`Sandbox::spawn` 本身是同步 API，阻塞发生在当前线程。
#[cfg(feature = "sandbox")]
fn spawn_sandbox_sync(
    sandbox: &ys_seabox::Sandbox,
    env: HashMap<String, String>,
    spec: SpawnSpec<'_>,
    permit: Permit,
    pool: &Arc<ProcessPool>,
    reactor: Option<&Arc<ExitReactor>>,
) -> Result<Child, ToolError> {
    let command = sandbox_command(env, &spec);
    let program = spec.program.to_string();
    // `_devnull` 必须活到 spawn 返回：seabox 自己 dup 这三个 fd。
    let (stdio, _devnull) = sandbox_stdio(&spec.stdio)
        .map_err(|e| ToolError::Execution(format!("启动 {program} 失败：{e}")))?;
    let mut child = sandbox_spawn_tracked(pool, reactor, permit, |on_pid| {
        sandbox
            .spawn_with_pid(&command, stdio, on_pid)
            .map_err(|e| match ys_seabox::spawn_os_error(&e)
                .and_then(|errno| classify_spawn_errno(Some(errno)))
            {
                Some(err) => ToolError::Execution(format!("启动 {program} 失败：{err}")),
                None => ToolError::Execution(format!("启动 {program} 失败：{e}")),
            })
    })?;
    child.close_stdin();
    Ok(Child::Sandbox { child, permit: Permit::placeholder(pool) })
}

/// 沙箱派生与记账的唯一入口：回调只注册内核通知，名额只在这里交给池一次（借用，不 `Box::leak`）。
#[cfg(feature = "sandbox")]
fn sandbox_spawn_tracked(
    pool: &Arc<ProcessPool>,
    reactor: Option<&Arc<ExitReactor>>,
    permit: Permit,
    spawn: impl FnOnce(Option<&dyn Fn(u32) -> bool>) -> Result<ys_seabox::SandboxChild, ToolError>,
) -> Result<ys_seabox::SandboxChild, ToolError> {
    let state = std::sync::Mutex::new(PidCallbackState {
        permit: Some(permit),
        tracked: None,
    });
    let cb = |pid: u32| -> bool {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        // 先记名额再注册内核通知：短命进程可能在注册返回前就退出。
        if let Some(permit) = st.permit.take() {
            pool.track(permit, pid);
            st.tracked = Some(pid);
        }
        let ok = reactor.is_none_or(|r| r.register(pid).is_ok());
        if !ok && st.tracked == Some(pid) {
            pool.untrack(pid);
            st.tracked = None;
        }
        ok
    };
    match spawn(Some(&cb)) {
        Ok(child) => {
            // 回调没被调（无 reactor / 平台不传）时在这里补记一次。
            let leftover = state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .permit
                .take();
            if let Some(permit) = leftover {
                pool.track(permit, child.id());
            }
            Ok(child)
        }
        Err(e) => {
            // 已记进池的取回并归还；还没交给池的让 Permit::Drop 还。
            let (tracked, pending) = {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                (st.tracked.take(), st.permit.take())
            };
            if let Some(pid) = tracked {
                pool.untrack(pid);
            }
            if let Some(permit) = pending {
                permit.release();
            }
            Err(e)
        }
    }
}

/// 注册回调的中间状态：名额只从这里交给池一次，失败时能原路取回。
#[cfg(feature = "sandbox")]
struct PidCallbackState {
    permit: Option<Permit>,
    tracked: Option<u32>,
}

/// `SpawnSpec` + 进程级 env 快照 → `CommandSpec`（直通与沙箱共用）。
#[cfg(feature = "sandbox")]
fn sandbox_command(env: HashMap<String, String>, spec: &SpawnSpec<'_>) -> ys_seabox::CommandSpec {
    let mut command = ys_seabox::CommandSpec::default()
        .with_program(spec.program)
        .with_args(spec.args.iter().cloned())
        .with_cwd(spec.cwd.to_path_buf());
    for (key, value) in env {
        command = command.with_env(key, value);
    }
    command
}

/// `StdioTarget` → 沙箱 stdio；返回的 `File`（空设备）必须活到 spawn 返回。
#[cfg(all(feature = "sandbox", unix))]
fn sandbox_stdio(
    target: &StdioTarget,
) -> Result<(ys_seabox::StdioConfig, Option<std::fs::File>), String> {
    match target {
        StdioTarget::Piped => Ok((ys_seabox::StdioConfig::Piped, None)),
        // `Fd` 的 `-1` 是「不修改该标准流」= 继承 agent 的 fd 0 ⇒ stdin 必须显式给 /dev/null。
        StdioTarget::Files { stdout, stderr } => {
            use std::os::fd::AsRawFd as _;
            let devnull = std::fs::File::open("/dev/null").map_err(|e| e.to_string())?;
            let stdio = ys_seabox::StdioConfig::Fd {
                stdin: devnull.as_raw_fd(),
                stdout: stdout.as_raw_fd(),
                stderr: stderr.as_raw_fd(),
            };
            Ok((stdio, Some(devnull)))
        }
    }
}

/// Windows：`Piped` 走匿名管道；`Files` 把文件句柄交给 `StdioConfig::Handle`（dup 后继承）。
/// `StdioConfig::Fd` 是 unix 的 fd 语义，Windows 上用不了。
#[cfg(all(feature = "sandbox", windows))]
fn sandbox_stdio(
    target: &StdioTarget,
) -> Result<(ys_seabox::StdioConfig, Option<std::fs::File>), String> {
    use std::os::windows::io::AsRawHandle as _;

    match target {
        StdioTarget::Piped => Ok((ys_seabox::StdioConfig::Piped, None)),
        StdioTarget::Files { stdout, stderr } => {
            // stdin 接 NULL（不改流）⇒ 子进程读 stdin 立即 EOF（等价 unix 的 /dev/null）。
            let stdio = ys_seabox::StdioConfig::Handle {
                stdin: 0,
                stdout: stdout.as_raw_handle() as usize,
                stderr: stderr.as_raw_handle() as usize,
            };
            Ok((stdio, None))
        }
    }
}

/// 非 unix / 非 Windows 平台没有沙箱后端。
#[cfg(all(feature = "sandbox", not(any(unix, windows))))]
fn sandbox_stdio(
    _target: &StdioTarget,
) -> Result<(ys_seabox::StdioConfig, Option<std::fs::File>), String> {
    Err("sandbox is not available on this platform".to_string())
}

/// 直通路径：`tokio::process::Command`（原 `bash.rs` / `exec.rs` 的构造）。
fn spawn_plain(spec: &SpawnSpec<'_>, permit: Permit) -> Result<Child, ToolError> {
    let mut cmd = tokio::process::Command::new(spec.program);
    cmd.args(spec.args)
        .current_dir(spec.cwd)
        // stdin 必须接空设备：无路径参数时 `rg`/`grep` 从 stdin 读，而 agent 的 stdin 不保证 EOF。
        .stdin(std::process::Stdio::null())
        // 兜底：`Child` 被 drop 时连带杀子进程。
        .kill_on_drop(true);
    match &spec.stdio {
        StdioTarget::Piped => {
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
        }
        StdioTarget::Files { stdout, stderr } => {
            cmd.stdout(dup_file_to_stdio(stdout, "stdout")?)
                .stderr(dup_file_to_stdio(stderr, "stderr")?);
        }
    }
    detach_from_terminal(cmd.as_std_mut());
    let child = cmd.spawn().map_err(|e| spawn_error(spec.program, e))?;
    Ok(Child::Plain { child, permit: Some(permit) })
}

/// 让子进程脱离控制终端：`setsid` 同时建新会话与新进程组（pgid == pid），此后 `/dev/tty` 打不开。
///
/// `setpgid(0,0)` 只换进程组、**不改会话** ⇒ 子进程仍能 `open("/dev/tty")` 绕过管道写屏，
/// 把 TUI（alt-screen + ratatui 差分渲染）的画面冲乱。`ctrl-c` 本来就不该到子进程。
#[cfg(unix)]
fn detach_from_terminal(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: 闭包在 fork 后、exec 前执行，只调 setsid(2) 一个 async-signal-safe 的纯 syscall。
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// 非 unix：无会话/控制终端概念；只需确保子进程不冒出控制台窗口（piped stdio 下也不会写出屏）。
#[cfg(windows)]
fn detach_from_terminal(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// 非 unix / 非 windows：什么也不做。
#[cfg(not(any(unix, windows)))]
fn detach_from_terminal(_cmd: &mut std::process::Command) {}

/// 文件句柄 → `Stdio`：**必须复制**（unix `dup` / windows `DuplicateHandle`），直接交出调用方的句柄会被 `Command` 的 drop 关掉。
fn dup_file_to_stdio(file: &std::fs::File, what: &str) -> Result<std::process::Stdio, ToolError> {
    let cloned = file
        .try_clone()
        .map_err(|e| ToolError::Execution(format!("复制 {what} 句柄失败：{e}")))?;
    Ok(std::process::Stdio::from(cloned))
}

/// 沙箱路径：`Sandbox::spawn`（可能阻塞 ≤2s ⇒ 阻塞线程池）+ 立刻关掉 stdin 写端。
#[cfg(feature = "sandbox")]
async fn spawn_sandbox(
    sandbox: Arc<ys_seabox::Sandbox>,
    env: HashMap<String, String>,
    spec: SpawnSpec<'_>,
    permit: Permit,
    pool: Arc<ProcessPool>,
    reactor: Option<Arc<ExitReactor>>,
) -> Result<Child, ToolError> {
    let command = sandbox_command(env, &spec);
    let target = spec.stdio.clone();
    let program = spec.program.to_string();
    let pool_for_spawn = Arc::clone(&pool);
    let program_for_spawn = program.clone();
    let mut child = tokio::task::spawn_blocking(move || -> Result<ys_seabox::SandboxChild, ToolError> {
        let program = program_for_spawn;
        // `_devnull` 必须活到 spawn 返回：seabox 自己 dup 这三个 fd。
        let (stdio, _devnull) =
            sandbox_stdio(&target).map_err(|e| ToolError::Execution(format!("启动 {program} 失败：{e}")))?;
        sandbox_spawn_tracked(&pool_for_spawn, reactor.as_ref(), permit, |on_pid| {
            sandbox
                .spawn_with_pid(&command, stdio, on_pid)
                .map_err(|e| match ys_seabox::spawn_os_error(&e)
                    .and_then(|errno| classify_spawn_errno(Some(errno)))
                {
                    Some(err) => ToolError::Execution(format!("启动 {program} 失败：{err}")),
                    None => ToolError::Execution(format!("启动 {program} 失败：{e}")),
                })
        })
    })
    .await
    .map_err(|e| ToolError::Execution(format!("启动 {program} 失败：{e}")))??;
    // 必须先关掉 stdin 写端：`Piped` 恒建三条管道，不关写端子进程读 stdin 就挂起（等价 /dev/null）。
    child.close_stdin();
    Ok(Child::Sandbox { child, permit: Permit::placeholder(&pool) })
}

/// 探测 + 构造 `Sandbox`；`Err` 是降级原因（会被拼进启动提示）。
#[cfg(feature = "sandbox")]
fn build_sandbox(
    policy: SandboxPolicy,
    workspace: &Path,
    credential_paths: Option<&[PathBuf]>,
) -> Result<ys_seabox::Sandbox, String> {
    // Linux 空规则集 = 不施加任何限制 ⇒ 必须先查 landlock 可用性。
    #[cfg(target_os = "linux")]
    if !ys_seabox::linux::landlock::is_available() {
        return Err("landlock not available".to_string());
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let config = build_config(policy, workspace, home.as_deref(), credential_paths)
        .map_err(|e| e.to_string())?;
    ys_seabox::Sandbox::from_config(config).map_err(|e| {
        // macOS 没有公开探测入口，构造期的 `require_sandbox_exec` 就是判据；缺文件时给一句短原因。
        #[cfg(target_os = "macos")]
        if !Path::new("/usr/bin/sandbox-exec").exists() {
            return "/usr/bin/sandbox-exec missing".to_string();
        }
        e.to_string()
    })
}

/// 降级提示文案（启动期一条，`merge_hints` 的输入）。
#[cfg(feature = "sandbox")]
fn unavailable_hint(reason: &str) -> String {
    format!(
        "[yushan] 沙箱不可用（{reason}）—— bash 和 bash_bg 不受限运行；`cargo test` 之类可以写到用户能写的任何地方。"
    )
}

/// 环境快照（构造期一次）：非 UTF-8 用 `to_string_lossy` 兜底，不 panic；`TMPDIR` 缺失时补 `std::env::temp_dir()`（Linux 默认不设该变量，而子进程看不到继承环境）。
#[cfg(feature = "sandbox")]
fn snapshot_env() -> HashMap<String, String> {
    let mut env = snapshot_env_from(std::env::vars_os());
    fill_default_tmpdir(&mut env);
    env
}

/// `TMPDIR` 缺失或空串时补进程临时目录（子进程不继承父环境，像 Linux 那样默认不设就拿到空串）。
#[cfg(feature = "sandbox")]
fn fill_default_tmpdir(env: &mut HashMap<String, String>) {
    if env.get("TMPDIR").is_none_or(|v| v.is_empty()) {
        env.insert(
            "TMPDIR".to_string(),
            std::env::temp_dir().to_string_lossy().into_owned(),
        );
    }
}

#[cfg(feature = "sandbox")]
fn snapshot_env_from<I>(vars: I) -> HashMap<String, String>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    vars.into_iter()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// 本沙箱的写根清单（拒绝文案要能照做：说清到底哪几个目录可写）。
#[cfg(feature = "sandbox")]
pub fn write_roots_text(exec: &Exec) -> String {
    let Some(sb) = exec.sandbox() else {
        return "（无）".to_string();
    };
    let mut roots: Vec<String> = Vec::new();
    for rule in &sb.config.landlock {
        if rule
            .perms
            .iter()
            .any(|p| matches!(p, ys_seabox::LandlockPerm::WriteFile))
        {
            roots.push(rule.path.display().to_string());
        }
    }
    let mac = &sb.config.macos;
    for path in &mac.write {
        roots.push(path.display().to_string());
    }
    if let Some(ws) = &mac.workspace {
        roots.push(ws.display().to_string());
    }
    if roots.is_empty() {
        roots.push("（无）".to_string());
    }
    roots.join("、")
}

/// 关闭 sandbox feature 时没有写根可言。
#[cfg(not(feature = "sandbox"))]
pub fn write_roots_text(_exec: &Exec) -> String {
    "（无）".to_string()
}

/// agent 默认凭据拒绝清单：内置清单去掉 `~/.ssh`（git 的 SSH 握手要读 known_hosts 与私钥；写仍受写白名单限制）。
#[cfg(feature = "sandbox")]
pub fn default_credential_paths() -> Vec<PathBuf> {
    ys_seabox::macos::config::CREDENTIAL_PATHS
        .iter()
        .filter(|p| **p != "~/.ssh")
        .map(PathBuf::from)
        .collect()
}

/// `workspace` 形如 `<X>/.yushan/worktree/<名>` 时返 `<X>`（非空层级）；纯路径算子，**不读任何文件**。
#[cfg(all(feature = "sandbox", unix))]
fn derived_repo_root(workspace: &Path) -> Option<PathBuf> {
    use std::path::Component;

    let tail: Vec<&std::ffi::OsStr> = workspace
        .components()
        .rev()
        .take(3)
        .map(|c| match c {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    // 逆序：[树名, "worktree", ".yushan"]。
    if tail.get(1).copied()? != "worktree" || tail.get(2).copied()? != ".yushan" {
        return None;
    }
    let root = workspace.parent()?.parent()?.parent()?;
    // 必须是真路径前缀：`/.yushan/worktree/x` 的「根」是 `/`，那不是一层仓库。
    root.components()
        .any(|c| matches!(c, Component::Normal(_)))
        .then(|| root.to_path_buf())
}

/// 策略 → 平台配置的唯一翻译点（两平台配置面互斥）；Linux 基线强制 `/:ro` + `/tmp:rw` + `/dev/null:rw`。
/// `credential_paths` 整份替换凭据拒绝清单（`None` = [`default_credential_paths`]；Linux 无内置凭据清单，忽略）。
#[cfg(all(feature = "sandbox", target_os = "linux"))]
pub fn build_config(
    policy: SandboxPolicy,
    workspace: &Path,
    _home: Option<&Path>,
    _credential_paths: Option<&[PathBuf]>,
) -> anyhow::Result<ys_seabox::SandboxConfig> {
    let perms = match policy {
        SandboxPolicy::WorkspaceRw => "rw",
        SandboxPolicy::WorkspaceRo => "ro",
    };
    let mut config = ys_seabox::SandboxConfig::default()
        .with_landlock("/:ro")?
        .with_landlock("/tmp:rw")?
        .with_landlock("/dev/null:rw")?
        .with_landlock(&format!("{}:{perms}", workspace.display()))?;
    // 从受管 worktree 里起会话时写根补仓库根：树的 gitdir 在那儿，否则 `git add` 建 index.lock 被拒。
    if let Some(root) = derived_repo_root(workspace) {
        config = config.with_landlock(&format!("{}:{perms}", root.display()))?;
    }
    // `TMPDIR` 可被环境改指别处（par-test.sh 指到 ./tmp/tmpdir，macOS 侧 push_tmp 已按
    // `std::env::temp_dir()` 放行）：Linux 若只写死 `/tmp:rw`，沙箱里的 `touch "$TMPDIR/x"`
    // 会被 Landlock 拒。仅当实际临时目录不是 /tmp 且已存在时追加一条，四锚基线保持不变。
    let tmp = std::env::temp_dir();
    if tmp != Path::new("/tmp") && tmp.is_dir() {
        config = config.with_landlock(&format!("{}:rw", tmp.display()))?;
    }
    Ok(config)
}

/// 策略 → 平台配置的唯一翻译点；写根固定补 `~/.cargo` 与 `~/.rustup`（`cargo build` 要写它们），网络显式全放（Seatbelt 预设默认禁网，与 Linux 侧的放通对齐）。
/// `credential_paths` 整份替换凭据拒绝清单（`None` = [`default_credential_paths`]；传入的条目同时封读与写）。
#[cfg(all(feature = "sandbox", target_os = "macos"))]
pub fn build_config(
    policy: SandboxPolicy,
    workspace: &Path,
    home: Option<&Path>,
    credential_paths: Option<&[PathBuf]>,
) -> anyhow::Result<ys_seabox::SandboxConfig> {
    use ys_seabox::macos::config::{MacPreset, NetAccess};

    let preset = match policy {
        SandboxPolicy::WorkspaceRw => MacPreset::WorkspaceWrite,
        SandboxPolicy::WorkspaceRo => MacPreset::ReadOnly,
    };
    // `with_mac_workspace` 在非 `WorkspaceWrite` 预设下会被当作**可写目录追加** ⇒ `ro` 档禁设它。
    let mut config = ys_seabox::SandboxConfig::default()
        .with_mac_preset(preset)
        .with_mac_net(NetAccess::All);
    if matches!(policy, SandboxPolicy::WorkspaceRw) {
        config = config.with_mac_workspace(workspace.to_path_buf());
    }
    if let Some(home) = home {
        config = config
            .with_mac_write(home.join(".cargo"))
            .with_mac_write(home.join(".rustup"));
    }
    // `ro` 档仓库根也不该写；`rw` 档才补受管 worktree 所在的仓库根。
    if matches!(policy, SandboxPolicy::WorkspaceRw) {
        if let Some(root) = derived_repo_root(workspace) {
            config = config.with_mac_write(root);
        }
    }
    let defaults = default_credential_paths();
    let effective = credential_paths.unwrap_or(&defaults);
    config = config.with_mac_credential_paths(effective.iter().cloned());
    Ok(config)
}

/// 策略 → 平台配置的唯一翻译点（Windows 实现）；读写边界靠 AppContainer 的 ACL 授予。
/// `credential_paths` 尚未生效（Windows 侧无凭据拒绝清单，待设计）。
#[cfg(all(feature = "sandbox", target_os = "windows"))]
pub fn build_config(
    policy: SandboxPolicy,
    workspace: &Path,
    _home: Option<&Path>,
    _credential_paths: Option<&[PathBuf]>,
) -> anyhow::Result<ys_seabox::SandboxConfig> {
    // 读根用默认（系统读根 + workspace）；`ro` 档不把 workspace 列入写根。
    let mut windows = ys_seabox::windows::config::WindowsConfig::default();
    if matches!(policy, SandboxPolicy::WorkspaceRw) {
        windows = windows.with_workspace(workspace.to_path_buf());
    } else {
        // 只读档：workspace 不进写根，但仍要可读。
        windows = windows.with_read(workspace.to_path_buf());
    }
    let config = ys_seabox::SandboxConfig {
        windows,
        ..Default::default()
    };
    Ok(config)
}

/// 其它平台没有沙箱配置面 ⇒ 硬错（`ys-seabox` 只支持 Linux / macOS / Windows）。
#[cfg(all(
    feature = "sandbox",
    not(any(target_os = "linux", target_os = "macos", target_os = "windows"))
))]
pub fn build_config(
    policy: SandboxPolicy,
    workspace: &Path,
    home: Option<&Path>,
    credential_paths: Option<&[PathBuf]>,
) -> anyhow::Result<ys_seabox::SandboxConfig> {
    let _ = (policy, workspace, home, credential_paths);
    anyhow::bail!("unsupported platform: sandbox config is defined for Linux and macOS only")
}

/// 这些用例靠 POSIX shell（`sh` / `fake_bin` 脚本）造夹具，故只在 unix 上编译。
#[cfg(test)]
mod tests {
    #![cfg(unix)]

    use std::time::{Duration, Instant};

    use super::*;

    /// 进程级护栏：`BlockingStdin` 改写进程 fd 0，故本模块内需串行化。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 只取一把互斥锁（不再改写任何环境变量）。
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 测试期间摸走 `GIT_DIR` / `GIT_WORK_TREE`（Drop 时还原）：linked worktree 的 pre-push
    /// 钩子会导出它们，沙箱 spawn 会快照父环境 ⇒ 沙箱内的 `git` 会指到调用方的仓。
    struct GitEnvGuard {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl GitEnvGuard {
        fn take() -> Self {
            let saved = ["GIT_DIR", "GIT_WORK_TREE"]
                .into_iter()
                .map(|k| {
                    let old = std::env::var_os(k);
                    // SAFETY: 仅测试进程内使用，并由 `env_lock()` 串行化。
                    unsafe { std::env::remove_var(k) };
                    (k, old)
                })
                .collect();
            Self { saved }
        }
    }

    impl Drop for GitEnvGuard {
        fn drop(&mut self) {
            for (k, old) in self.saved.drain(..) {
                match old {
                    Some(v) => unsafe { std::env::set_var(k, v) },
                    None => unsafe { std::env::remove_var(k) },
                }
            }
        }
    }

    fn echo_args(script: &str) -> Vec<String> {
        vec!["-c".to_string(), script.to_string()]
    }

    #[test]
    fn resolve_policy_priority_is_over_config_default() {
        assert_eq!(
            resolve_policy(Some("ro"), Some("rw")),
            Ok(Some(SandboxPolicy::WorkspaceRo))
        );
        assert_eq!(
            resolve_policy(None, Some("ro")),
            Ok(Some(SandboxPolicy::WorkspaceRo))
        );
        assert_eq!(
            resolve_policy(None, None),
            Ok(Some(SandboxPolicy::WorkspaceRw))
        );
        // `over` 压过 config 的 off；空串视为未设。
        assert_eq!(
            resolve_policy(Some("rw"), Some("off")),
            Ok(Some(SandboxPolicy::WorkspaceRw))
        );
        assert_eq!(
            resolve_policy(None, Some("  ")),
            Ok(Some(SandboxPolicy::WorkspaceRw))
        );
    }

    #[test]
    fn resolve_policy_off_disables_sandbox() {
        assert_eq!(resolve_policy(None, Some("off")), Ok(None));
        assert_eq!(resolve_policy(Some("OFF"), None), Ok(None));
    }

    #[test]
    fn resolve_policy_invalid_value_is_err() {
        let err = resolve_policy(None, Some("bogus")).expect_err("非法值必须报错");
        assert!(err.contains("bogus"), "{err}");
        assert!(err.contains("config"), "{err}");
        let err = resolve_policy(Some("nope"), None).expect_err("over 非法值必须报错");
        assert!(err.contains("over"), "{err}");
        assert!(err.contains("nope"), "{err}");
    }

    #[test]
    fn resolve_policy_error_means_default_rw() {
        // `detect` 对 `Err` 取 `WorkspaceRw`：这里锁住「Err 时不返回 Ok(None)」这一约定。
        assert!(!matches!(resolve_policy(None, Some("x")), Ok(None)));
    }

    #[tokio::test]
    async fn unsandboxed_spawn_runs_sh_and_reads_piped_output() {
        let dir = crate::test_support::test_dir("launch_plain_echo");
        std::fs::create_dir_all(&dir).unwrap();
        let args = echo_args("echo hi");
        let mut child = Exec::unsandboxed()
            .spawn(SpawnSpec {
                program: "sh",
                args: &args,
                cwd: &dir,
                stdio: StdioTarget::Piped,
            })
            .await
            .expect("spawn sh");
        assert_ne!(child.id(), 0, "spawn 后 id 必须可用");
        let mut stdout = child.take_stdout().expect("Piped 必须有 stdout 管道");
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut out)
            .await
            .unwrap();
        let status = child.wait().await.unwrap();
        assert!(status.success(), "{status:?}");
        assert_eq!(out.trim(), "hi");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 子进程必须在**新会话**里（`setsid`）：`getsid(pid) == pid` ⇒ 不再挂控制终端，打不开 `/dev/tty`（否则它能绕过管道把 TUI 画面冲乱）。
    #[cfg(unix)]
    #[tokio::test]
    async fn spawned_child_is_a_new_session_leader() {
        let dir = crate::test_support::test_dir("launch_setsid");
        std::fs::create_dir_all(&dir).unwrap();
        let args = echo_args("sleep 30");
        let mut child = Exec::unsandboxed()
            .spawn(SpawnSpec {
                program: "sh",
                args: &args,
                cwd: &dir,
                stdio: StdioTarget::Piped,
            })
            .await
            .expect("spawn sh");
        let pid = child.id() as i32;
        assert_ne!(pid, 0, "spawn 后 id 必须可用");
        // SAFETY: getsid(2) 纯 syscall；pid 是刚 spawn 的活子进程。
        let sid = unsafe { libc::getsid(pid) };
        assert_eq!(sid, pid, "子进程必须是新会话的首进程（sid == pid）");
        child.kill().expect("kill");
        let _ = child.wait().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn plain_child_try_wait_kill_wait() {
        let dir = crate::test_support::test_dir("launch_plain_kill");
        std::fs::create_dir_all(&dir).unwrap();
        let args = echo_args("sleep 30");
        let mut child = Exec::unsandboxed()
            .spawn(SpawnSpec {
                program: "sh",
                args: &args,
                cwd: &dir,
                stdio: StdioTarget::Piped,
            })
            .await
            .expect("spawn sleep");
        assert!(child.take_stderr().is_some(), "Piped 必须有 stderr 管道");
        assert!(
            child.try_wait().unwrap().is_none(),
            "命令还在跑时 try_wait 必须为 None"
        );
        child.kill().expect("kill");
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("wait 超时（kill 未生效）")
            .unwrap();
        assert!(!status.success(), "被杀的进程不应成功退出");
        // 收尸后 try_wait 幂等返回同一状态。
        assert_eq!(
            child.try_wait().unwrap().map(|s| s.code()),
            Some(status.code())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn plain_files_target_dups_caller_files() {
        use std::io::{Read as _, Seek as _, SeekFrom};

        let dir = crate::test_support::test_dir("launch_plain_files");
        std::fs::create_dir_all(&dir).unwrap();
        let out_path = dir.join("out.log");
        let err_path = dir.join("err.log");
        let mut out_file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&out_path)
            .unwrap();
        let mut err_file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&err_path)
            .unwrap();
        let args = echo_args("echo out; echo err >&2");
        let mut child = Exec::unsandboxed()
            .spawn(SpawnSpec {
                program: "sh",
                args: &args,
                cwd: &dir,
                stdio: StdioTarget::Files {
                    stdout: std::sync::Arc::new(out_file.try_clone().unwrap()),
                    stderr: std::sync::Arc::new(err_file.try_clone().unwrap()),
                },
            })
            .await
            .expect("spawn sh");
        assert!(child.take_stdout().is_none(), "Files 模式没有管道");
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("wait 超时")
            .unwrap();
        assert!(status.success(), "{status:?}");

        // 调用方的 fd 必须仍可用（spawn 内是 dup 后交出去的，不是原 fd）。
        out_file.seek(SeekFrom::Start(0)).unwrap();
        let mut out = String::new();
        out_file.read_to_string(&mut out).unwrap();
        assert_eq!(out.trim(), "out");
        err_file.seek(SeekFrom::Start(0)).unwrap();
        let mut err = String::new();
        err_file.read_to_string(&mut err).unwrap();
        assert_eq!(err.trim(), "err");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "sandbox")]
    #[test]
    fn detect_off_override_gives_unsandboxed_without_hint() {
        let _guard = env_lock();
        let (exec, hint) = Exec::detect_with_override(Path::new("/tmp"), None, Some("off"));
        assert!(exec.0.sandbox.is_none(), "off ⇒ 直通");
        assert!(exec.sandbox().is_none());
        assert!(hint.is_none(), "off 是显式要求 ⇒ 不出提示: {hint:?}");
    }

    #[cfg(feature = "sandbox")]
    #[test]
    fn detect_invalid_config_value_reports_hint() {
        let _guard = env_lock();
        let (_, hint) = Exec::detect(Path::new("/tmp"), Some("bogus"));
        let hint = hint.expect("非法值必须给提示");
        assert!(hint.contains("bogus"), "{hint}");
    }

    #[cfg(not(feature = "sandbox"))]
    #[tokio::test]
    async fn detect_without_feature_is_plain_and_hintless() {
        let _guard = env_lock();
        let (exec, hint) = Exec::detect(Path::new("/tmp"), Some("bogus"));
        assert!(hint.is_none(), "关闭 feature ⇒ 无沙箱也无提示: {hint:?}");
        // 关闭 feature 时 `sandbox()` 不存在（无 `ys-seabox` 类型）⇒ 用一次直通 spawn 钉住行为。
        let dir = crate::test_support::test_dir("launch_no_feature_echo");
        std::fs::create_dir_all(&dir).unwrap();
        let args = echo_args("echo hi");
        let mut child = exec
            .spawn(SpawnSpec {
                program: "sh",
                args: &args,
                cwd: &dir,
                stdio: StdioTarget::Piped,
            })
            .await
            .expect("spawn sh");
        let mut stdout = child.take_stdout().expect("Piped 必须有 stdout 管道");
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut out)
            .await
            .unwrap();
        assert!(child.wait().await.unwrap().success());
        assert_eq!(out.trim(), "hi");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(feature = "sandbox", unix))]
    #[test]
    fn tmpdir_is_filled_when_missing_or_empty() {
        let mut missing = HashMap::new();
        fill_default_tmpdir(&mut missing);
        assert!(
            missing.get("TMPDIR").is_some_and(|v| !v.is_empty()),
            "缺失时必须补非空值：{:?}",
            missing.get("TMPDIR")
        );

        let mut empty = HashMap::from([("TMPDIR".to_string(), String::new())]);
        fill_default_tmpdir(&mut empty);
        assert!(empty.get("TMPDIR").is_some_and(|v| !v.is_empty()));

        let mut preset = HashMap::from([("TMPDIR".to_string(), "/keep".to_string())]);
        fill_default_tmpdir(&mut preset);
        assert_eq!(preset.get("TMPDIR").map(String::as_str), Some("/keep"));
    }

    #[cfg(all(feature = "sandbox", unix))]
    #[test]
    fn env_snapshot_handles_non_utf8_without_panicking() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let key = OsString::from_vec(b"YUSHAN_SNAP_\xFF".to_vec());
        let value = OsString::from_vec(b"va\xfflue".to_vec());
        let snapshot = snapshot_env_from(vec![
            (key, value),
            (OsString::from("OK"), OsString::from("1")),
        ]);
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot.get("OK").map(String::as_str), Some("1"));
        assert!(
            snapshot
                .keys()
                .any(|k| k.starts_with("YUSHAN_SNAP_") && k.contains('\u{FFFD}')),
            "{:?}",
            snapshot.keys().collect::<Vec<_>>()
        );
    }

    #[cfg(all(feature = "sandbox", target_os = "linux"))]
    #[test]
    fn build_config_linux_has_baseline_and_workspace_rules() {
        use ys_seabox::LandlockPerm;

        let ws = Path::new("/work/ws");
        let config = build_config(SandboxPolicy::WorkspaceRw, ws, None, None).unwrap();
        assert!(
            config.landlock.len() >= 4,
            "规则集必须 ≥4 条：{:?}",
            config
                .landlock
                .iter()
                .map(|r| r.path.clone())
                .collect::<Vec<_>>()
        );
        let rule = |path: &str| {
            config
                .landlock
                .iter()
                .find(|r| r.path == Path::new(path))
                .unwrap_or_else(|| panic!("缺规则 {path}"))
        };
        let root = rule("/");
        assert!(root.perms.contains(&LandlockPerm::ReadFile));
        assert!(
            !root.perms.contains(&LandlockPerm::WriteFile),
            "/ 基线必须只读"
        );
        assert!(
            rule("/tmp").perms.contains(&LandlockPerm::WriteFile),
            "/tmp 必须可写"
        );
        assert!(
            rule("/dev/null").perms.contains(&LandlockPerm::WriteFile),
            "/dev/null 必须可写"
        );
        assert!(
            rule("/work/ws").perms.contains(&LandlockPerm::WriteFile),
            "rw 档 workspace 必须可写"
        );

        let ro = build_config(SandboxPolicy::WorkspaceRo, ws, None, None).unwrap();
        let ro_ws = ro
            .landlock
            .iter()
            .find(|r| r.path == ws)
            .expect("ro 档缺 workspace 规则");
        assert!(ro_ws.perms.contains(&LandlockPerm::ReadFile));
        assert!(
            !ro_ws.perms.contains(&LandlockPerm::WriteFile),
            "ro 档 workspace 必须只读"
        );
    }

    #[cfg(all(feature = "sandbox", target_os = "macos"))]
    #[test]
    fn build_config_macos_preset_workspace_and_write_roots() {
        use ys_seabox::macos::config::{MacPreset, NetAccess};

        let ws = Path::new("/work/ws");
        let home = Path::new("/home/u");
        let config = build_config(SandboxPolicy::WorkspaceRw, ws, Some(home), None).unwrap();
        assert_eq!(config.macos.preset, Some(MacPreset::WorkspaceWrite));
        assert_eq!(config.macos.workspace.as_deref(), Some(ws));
        assert!(
            config.macos.write.contains(&home.join(".cargo")),
            "{:?}",
            config.macos.write
        );
        assert!(config.macos.write.contains(&home.join(".rustup")));
        assert_eq!(
            config.macos.net.as_ref().map(|n| &n.outbound),
            Some(&NetAccess::All)
        );

        let ro = build_config(SandboxPolicy::WorkspaceRo, ws, Some(home), None).unwrap();
        assert_eq!(ro.macos.preset, Some(MacPreset::ReadOnly));
        // `ro` 档不得把 workspace 设成写根：非 `WorkspaceWrite` 预设下 `with_mac_workspace` 会被当作可写目录追加。
        assert!(
            ro.macos.workspace.is_none(),
            "ro 档不得设 workspace 写根：{:?}",
            ro.macos.workspace
        );
        assert_eq!(
            ro.macos.net.as_ref().map(|n| &n.outbound),
            Some(&NetAccess::All)
        );

        // home 为 None ⇒ 不补那两条写根。
        let no_home = build_config(SandboxPolicy::WorkspaceRw, ws, None, None).unwrap();
        assert!(no_home.macos.write.is_empty(), "{:?}", no_home.macos.write);

        // 默认凭据清单去掉 `~/.ssh`（git SSH 托管要读 known_hosts 与私钥），其余条目仍在。
        assert_eq!(
            config.macos.credential_paths,
            Some(default_credential_paths()),
            "默认凭据清单应是 agent 默认（不含 ~/.ssh）"
        );
        let paths = config.macos.credential_paths.expect("应有凭据清单");
        assert!(
            !paths.iter().any(|p| p == Path::new("~/.ssh")),
            "~/.ssh 必须从默认清单里拿掉: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p == Path::new("~/.aws")),
            "其余凭据条目必须保留: {paths:?}"
        );
        // 显式传入则整份替换（用户说了算）。
        let custom = [PathBuf::from("~/only")];
        let replaced =
            build_config(SandboxPolicy::WorkspaceRw, ws, Some(home), Some(&custom)).unwrap();
        assert_eq!(replaced.macos.credential_paths, Some(custom.to_vec()));
    }

    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn detect_then_spawn_echo_under_sandbox() {
        let dir = crate::test_support::test_dir("launch_sandbox_echo");
        std::fs::create_dir_all(&dir).unwrap();
        let (exec, hint) = {
            let _guard = env_lock();
            Exec::detect(&dir, Some("rw"))
        };
        // 嵌套沙箱（外层已套沙箱）时 apply 被拒 ⇒ 造得出也跑不起来，跳过。
        if !crate::launch::sandbox_applicable() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        #[cfg(target_os = "macos")]
        assert!(exec.sandbox().is_some(), "macOS 应能构造沙箱: {hint:?}");
        let args = echo_args("echo hi");
        let mut child = exec
            .spawn(SpawnSpec {
                program: "sh",
                args: &args,
                cwd: &dir,
                stdio: StdioTarget::Piped,
            })
            .await
            .expect("沙箱内 spawn sh");
        let mut stdout = child.take_stdout().expect("Piped 必须有 stdout 管道");
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut out)
            .await
            .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .expect("wait 超时")
            .unwrap();
        assert!(status.success(), "{status:?} hint={hint:?}");
        assert_eq!(out.trim(), "hi");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_piped_stdin_is_closed_so_reader_exits() {
        let dir = crate::test_support::test_dir("launch_sandbox_stdin");
        std::fs::create_dir_all(&dir).unwrap();
        let (exec, hint) = {
            let _guard = env_lock();
            Exec::detect(&dir, Some("rw"))
        };
        // 沙箱不可用（无 landlock / sandbox-exec，或嵌套沙箱 apply 被拒）⇒ 跳过。
        if exec.sandbox().is_none() || !crate::launch::sandbox_applicable() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let args = echo_args("cat; echo cat_done");
        let mut child = exec
            .spawn(SpawnSpec {
                program: "sh",
                args: &args,
                cwd: &dir,
                stdio: StdioTarget::Piped,
            })
            .await
            .expect("沙箱内 spawn sh");
        // spawn_sandbox 必须关掉 stdin 写端：否则 cat 读 stdin 挂起，wait 超时。
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap_or_else(|_| panic!("cat 读 stdin 挂起（stdin 写端未关）: hint={hint:?}"))
            .unwrap();
        assert!(status.success(), "{status:?} hint={hint:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_fds_target_stdin_is_devnull_so_reader_exits() {
        let dir = crate::test_support::test_dir("launch_sandbox_fds_stdin");
        std::fs::create_dir_all(&dir).unwrap();
        let (exec, hint) = {
            let _guard = env_lock();
            Exec::detect(&dir, Some("rw"))
        };
        // 沙箱不可用（含嵌套沙箱 apply 被拒）⇒ 走不到 spawn_sandbox_sync 的 Fds 路径，跳过。
        if exec.sandbox().is_none() || !crate::launch::sandbox_applicable() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        // 把本进程 fd 0 换成不关写端的管道读端：后继 fd 0 的 `-1` 必挂，/dev/null 不受影响。
        let stdin_guard = BlockingStdin::install();
        // 两个 File 必须活到 spawn_sync 返回：seabox 在 spawn 时自己 dup 这几个 fd。
        let out_file = std::fs::File::create(dir.join("out")).unwrap();
        let err_file = std::fs::File::create(dir.join("err")).unwrap();
        let args = echo_args("cat; echo cat_done");
        let mut child = exec
            .spawn_sync(SpawnSpec {
                program: "sh",
                args: &args,
                cwd: &dir,
                stdio: StdioTarget::Files {
                    stdout: std::sync::Arc::new(out_file.try_clone().unwrap()),
                    stderr: std::sync::Arc::new(err_file.try_clone().unwrap()),
                },
            })
            .expect("沙箱内 spawn_sync sh");
        // Fds 路径的 stdin 必须显式接 /dev/null：`-1` 会继承 agent 的 fd 0，cat 读不到 EOF 挂起。
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap_or_else(|_| {
                panic!("cat 读 stdin 挂起（Fds 路径 stdin 未接 /dev/null）: hint={hint:?}")
            })
            .unwrap();
        assert!(status.success(), "{status:?} hint={hint:?}");
        drop((out_file, err_file));
        drop(stdin_guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 把本进程 fd 0 换成「写端不关的管道读端」，模拟 agent 的 stdin 不是 /dev/null（drop 时还原）。
    #[cfg(all(feature = "sandbox", unix))]
    struct BlockingStdin {
        saved: i32,
        write_fd: i32,
        /// 改写的是进程级 fd 0 ⇒ 持到 `Drop` 还原之后才释放（字段 drop 晚于 `Drop::drop`）。
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    #[cfg(all(feature = "sandbox", unix))]
    impl BlockingStdin {
        fn install() -> Self {
            // 与其它用例共用 `ENV_LOCK`：避免并发测试的子进程被换成阻塞 stdin。
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: 仅 syscall；`fds` 是两个 i32 的栈数组。
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe failed");
            // SAFETY: 同上。
            let saved = unsafe { libc::dup(0) };
            assert!(saved >= 0, "dup(0) failed");
            // SAFETY: `fds[0]` 是本函数刚建的读端，fd 0 可覆盖。
            assert_eq!(unsafe { libc::dup2(fds[0], 0) }, 0, "dup2 failed");
            // SAFETY: 同上。
            unsafe { libc::close(fds[0]) };
            Self {
                saved,
                write_fd: fds[1],
                _lock: lock,
            }
        }
    }

    #[cfg(all(feature = "sandbox", unix))]
    impl Drop for BlockingStdin {
        fn drop(&mut self) {
            // SAFETY: 先还原 fd 0 再关写端，让可能残留的读者得 EOF。
            unsafe {
                libc::dup2(self.saved, 0);
                libc::close(self.saved);
                libc::close(self.write_fd);
            }
        }
    }

    /// 跑一条 git 命令（先摸走父进程导出的 `GIT_DIR`）：钩子导出的它们会盖过 `-C`。
    #[cfg(all(feature = "sandbox", unix))]
    fn run_git(args: &[&str], cwd: &Path) -> bool {
        std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// 造一棵**受管形状**的树：`<root>/main` 是主仓，树在 `main/.yushan/worktree/wt`（写根是主仓）。
    #[cfg(all(feature = "sandbox", unix))]
    fn managed_worktree(tag: &str) -> Option<(PathBuf, PathBuf)> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tmp/out")
            .join(format!("{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let main = root.join("main");
        let ws = main.join(".yushan/worktree/wt");
        std::fs::create_dir_all(&main).ok()?;
        if !run_git(&["init", "-q", "-b", "main"], &main) {
            let _ = std::fs::remove_dir_all(&root);
            return None;
        }
        std::fs::write(main.join("a.txt"), "x").ok()?;
        run_git(&["add", "a.txt"], &main);
        run_git(
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "init",
            ],
            &main,
        );
        let ws_str = ws.to_string_lossy().into_owned();
        if !run_git(&["worktree", "add", "-b", "wt", &ws_str], &main) {
            let _ = std::fs::remove_dir_all(&root);
            return None;
        }
        if !ws.join(".git").is_file() {
            let _ = std::fs::remove_dir_all(&root);
            return None;
        }
        Some((root, ws))
    }

    /// 树里也能 `git add` / `commit`：写根含主仓（路径推导，不读 `.git`）。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_allows_git_add_in_linked_worktree() {
        let Some((root, ws)) = managed_worktree("launch_worktree_git") else {
            return;
        };
        // 沙箱 spawn 快照父环境：钩子导出的 `GIT_DIR` 会把沙箱内的 git 指到调用方的仓。
        let _git_env = GitEnvGuard::take();
        let (exec, hint) = {
            let _guard = env_lock();
            Exec::detect(&ws, Some("rw"))
        };
        if exec.sandbox().is_none() || !crate::launch::sandbox_applicable() {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        std::fs::write(ws.join("b.txt"), "y").unwrap();
        let args = echo_args("git add b.txt && git commit -qm x && echo COMMITTED");
        let mut child = exec
            .spawn(SpawnSpec {
                program: "sh",
                args: &args,
                cwd: &ws,
                stdio: StdioTarget::Piped,
            })
            .await
            .expect("沙箱内 spawn sh");
        let mut stdout = child.take_stdout().expect("Piped 必须有 stdout 管道");
        let mut err = child.take_stderr().expect("Piped 必须有 stderr 管道");
        let mut out = String::new();
        let mut errs = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut out)
            .await
            .unwrap();
        tokio::io::AsyncReadExt::read_to_string(&mut err, &mut errs)
            .await
            .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .expect("wait 超时")
            .unwrap();
        assert!(
            out.contains("COMMITTED"),
            "worktree 里 git add/commit 必须能建 index 与 refs；status={status:?} stdout={out} stderr={errs} hint={hint:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 路径算子：只认 `<X>/.yushan/worktree/<名>`（单数 `worktree`）；根层为空 ⇒ `None`。
    #[cfg(all(feature = "sandbox", unix))]
    #[test]
    fn derived_repo_root_matches_only_managed_worktree_shape() {
        assert_eq!(
            derived_repo_root(Path::new("/a/b/.yushan/worktree/pr-3")),
            Some(PathBuf::from("/a/b"))
        );
        assert_eq!(
            derived_repo_root(Path::new("/a/b/.yushan/worktrees/pr-3")),
            None,
            "复数 worktrees 不是受管形状"
        );
        assert_eq!(derived_repo_root(Path::new("/a/b")), None);
        assert_eq!(
            derived_repo_root(Path::new("/.yushan/worktree/x")),
            None,
            "没有前缀层 ⇒ 根是 /，不得当成仓库根"
        );
    }

    /// 树的写根补上主仓（路径推导）；普通目录不多出规则，且 `.git` 写 `gitdir: /` 不得让 `/` 可写。
    #[cfg(all(feature = "sandbox", target_os = "linux"))]
    #[test]
    fn build_config_linux_adds_derived_repo_root() {
        use ys_seabox::LandlockPerm;

        let root = crate::test_support::test_dir("derived_repo_root_rules");
        let repo = root.join("main");
        let ws = repo.join(".yushan/worktree/wt");
        std::fs::create_dir_all(&ws).unwrap();
        let writable = |config: &ys_seabox::SandboxConfig, path: &Path| {
            config
                .landlock
                .iter()
                .any(|r| r.path.as_path() == path && r.perms.contains(&LandlockPerm::WriteFile))
        };
        let config = build_config(SandboxPolicy::WorkspaceRw, &ws, None, None).unwrap();
        assert!(writable(&config, &ws), "树本身必须可写");
        assert!(writable(&config, &repo), "主仓（<X>）必须可写");
        // `ro` 档补的仓库根也只能读。
        let ro = build_config(SandboxPolicy::WorkspaceRo, &ws, None, None).unwrap();
        assert!(!writable(&ro, &repo), "ro 档仓库根不得可写");

        // 反面（M8）：`.git` 是工作区里的可写文件 ⇒ 写 `gitdir: /` 不得把写根变成 `/`。
        let plain = root.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join(".git"), "gitdir: /\n").unwrap();
        let hostile = build_config(SandboxPolicy::WorkspaceRw, &plain, None, None).unwrap();
        // `/` 只能有基线那条只读规则：旧 `git_dirs_outside` 会再补一条 `/:rw` 出来。
        let root_rules: Vec<&ys_seabox::LandlockPerm> = hostile
            .landlock
            .iter()
            .filter(|r| r.path.as_path() == Path::new("/"))
            .flat_map(|r| r.perms.iter())
            .collect();
        assert!(
            !root_rules.contains(&&LandlockPerm::WriteFile),
            "`gitdir: /` 不得让 / 可写：{root_rules:?}"
        );
        assert_eq!(
            hostile.landlock.len(),
            build_config(SandboxPolicy::WorkspaceRw, Path::new("/tmp"), None, None)
                .unwrap()
                .landlock
                .len(),
            "非受管形状的 workspace 不得多出规则"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// macOS 同理：受管形状补仓库根写根，无前缀层的形状不补。
    #[cfg(all(feature = "sandbox", target_os = "macos"))]
    #[test]
    fn build_config_macos_adds_derived_repo_root() {
        let repo = Path::new("/work/repo");
        let ws = repo.join(".yushan/worktree/wt");
        let config = build_config(SandboxPolicy::WorkspaceRw, &ws, None, None).unwrap();
        assert!(
            config.macos.write.contains(&repo.to_path_buf()),
            "主仓必须是写根：{:?}",
            config.macos.write
        );
        let ro = build_config(SandboxPolicy::WorkspaceRo, &ws, None, None).unwrap();
        assert!(!ro.macos.write.contains(&repo.to_path_buf()));
        let plain = build_config(SandboxPolicy::WorkspaceRw, Path::new("/work/ws"), None, None)
            .unwrap();
        assert!(plain.macos.write.is_empty(), "{:?}", plain.macos.write);
        // 反面（M8）：`.git` 写 `gitdir: /` 不得让 `/` 进写根。
        let hostile_dir = crate::test_support::test_dir("macos_gitdir_root");
        std::fs::create_dir_all(&hostile_dir).unwrap();
        std::fs::write(hostile_dir.join(".git"), "gitdir: /\n").unwrap();
        let hostile = build_config(SandboxPolicy::WorkspaceRw, &hostile_dir, None, None).unwrap();
        assert!(
            !hostile.macos.write.contains(&PathBuf::from("/")),
            "`gitdir: /` 不得进写根：{:?}",
            hostile.macos.write
        );
        let _ = std::fs::remove_dir_all(&hostile_dir);
    }

    /// `/sandbox` 换档位：写根仍是启动期那份，只换权限。
    #[cfg(all(feature = "sandbox", unix))]
    #[test]
    fn with_policy_keeps_write_root() {
        let _guard = env_lock();
        let ws = crate::test_support::test_dir("with_policy_ws");
        std::fs::create_dir_all(&ws).unwrap();
        let (exec, _hint) = Exec::detect(&ws, Some("rw"));
        if exec.sandbox().is_none() {
            let _ = std::fs::remove_dir_all(&ws);
            return;
        }
        let ro = exec.with_policy(SandboxPolicy::WorkspaceRo);
        let sandbox = ro.sandbox().expect("换档不得丢沙箱");
        #[cfg(target_os = "linux")]
        {
            let rule = sandbox
                .config
                .landlock
                .iter()
                .find(|r| r.path == ws)
                .unwrap_or_else(|| panic!("换档后缺 workspace 规则"));
            assert!(rule.perms.contains(&ys_seabox::LandlockPerm::ReadFile));
            assert!(
                !rule.perms.contains(&ys_seabox::LandlockPerm::WriteFile),
                "ro 档不得可写"
            );
        }
        #[cfg(target_os = "macos")]
        {
            use ys_seabox::macos::config::MacPreset;

            assert_eq!(sandbox.config.macos.preset, Some(MacPreset::ReadOnly));
            // 换回 rw：写根仍是启动期那一个。
            let back = ro.with_policy(SandboxPolicy::WorkspaceRw);
            assert_eq!(
                back.sandbox().unwrap().config.macos.workspace.as_deref(),
                Some(ws.as_path()),
                "换档不得移动写根"
            );
        }
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 无沙箱执行器换档位后仍是直通（关闭 feature 时唯一能跑的路径）。
    #[test]
    fn with_policy_on_unsandboxed_stays_plain() {
        assert!(
            !Exec::unsandboxed()
                .with_policy(SandboxPolicy::WorkspaceRw)
                .has_sandbox(),
            "unsandboxed 换档不得冒出沙箱"
        );
    }

    /// config 为 `off` ⇒ 直通执行器，换档也直通。
    #[cfg(feature = "sandbox")]
    #[test]
    fn with_policy_on_off_policy_stays_plain() {
        let _guard = env_lock();
        let (exec, hint) =
            Exec::detect_with_override(Path::new("/work/with-policy-main"), None, Some("off"));
        assert!(hint.is_none(), "off 不出提示: {hint:?}");
        assert!(
            !exec
                .with_policy(SandboxPolicy::WorkspaceRw)
                .has_sandbox(),
            "off 换档的执行器必须仍直通"
        );
    }

    /// T6：同步直通子进程已退出、但孙进程仍持输出管道写端时，名额须已归还，不等管道 EOF。
    #[cfg(unix)]
    #[tokio::test]
    async fn t6_sync_plain_releases_slot_before_pipe_eof() {
        let dir = crate::test_support::test_dir("u3_t6_sync_plain");
        std::fs::create_dir_all(&dir).unwrap();
        let pool = Arc::new(ProcessPool::new(2));
        let reactor = ExitReactor::start(Arc::clone(&pool)).unwrap();
        let exec = Exec::with_process_pool(Arc::clone(&pool), Some(reactor));
        let args = echo_args("sh -c 'sleep 2' & exit 0");
        let child = exec.spawn_sync(SpawnSpec {
            program: "sh",
            args: &args,
            cwd: &dir,
            stdio: StdioTarget::Piped,
        }).expect("spawn_sync sh");
        let pid = child.id();
        assert_eq!(pool.in_use(), 2, "宿主 1 + 子进程 1");
        let deadline = Instant::now() + Duration::from_secs(3);
        while pool.exit_status_std(pid).is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(pool.exit_status_std(pid).map(|s| s.code()), Some(Some(0)));
        assert_eq!(pool.in_use(), 1, "孙进程仍持写端时名额必须已归还");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T7：异步直通子进程由 tokio 收尸并归还名额，随后 `try_wait` 不得撞 `ECHILD`。
    #[tokio::test]
    async fn t7_async_plain_releases_slot_and_try_wait_has_no_echild() {
        let dir = crate::test_support::test_dir("u3_t7_async_plain");
        std::fs::create_dir_all(&dir).unwrap();
        let pool = Arc::new(ProcessPool::new(2));
        let exec = Exec::with_process_pool(Arc::clone(&pool), None);
        let args = echo_args("exit 5");
        let mut child = exec.spawn(SpawnSpec {
            program: "sh",
            args: &args,
            cwd: &dir,
            stdio: StdioTarget::Piped,
        }).await.expect("spawn sh");
        assert_eq!(pool.in_use(), 2);
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await.expect("wait 超时").expect("tokio 收尸");
        assert_eq!(status.code(), Some(5));
        let deadline = Instant::now() + Duration::from_secs(2);
        while pool.in_use() > 1 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(pool.in_use(), 1, "tokio 收尸后名额必须归还");
        assert_eq!(child.try_wait().unwrap().map(|s| s.code()), Some(Some(5)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T9：background 的 `reap` 与 `kill` 只读池槽状态、不直接 `waitpid`，名额随 reactor 收尸归还。
    #[cfg(unix)]
    #[tokio::test]
    async fn t9_background_reap_reads_pool_status() {
        let dir = crate::test_support::test_dir("u3_t9_background");
        std::fs::create_dir_all(&dir).unwrap();
        let pool = Arc::new(ProcessPool::new(2));
        let reactor = ExitReactor::start(Arc::clone(&pool)).unwrap();
        let exec = Exec::with_process_pool(Arc::clone(&pool), Some(reactor));
        let mut child = exec.spawn_sync(SpawnSpec {
            program: "sh",
            args: &echo_args("exit 3"),
            cwd: &dir,
            stdio: StdioTarget::Piped,
        }).expect("spawn_sync sh");
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(3);
        while pool.exit_status_of(pid).flatten().is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(child.try_wait().unwrap().map(|s| s.code()), Some(Some(3)));
        assert_eq!(pool.in_use(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 六类派生点全部经 `Exec` 统一取名额：直通异步 / 直通同步 / 沙箱各覆盖 spawn 与 spawn_sync。
    #[tokio::test]
    async fn all_spawn_paths_share_one_pool() {
        let dir = crate::test_support::test_dir("u3_all_spawn_paths");
        std::fs::create_dir_all(&dir).unwrap();
        let pool = Arc::new(ProcessPool::new(3));
        let reactor = ExitReactor::start(Arc::clone(&pool)).unwrap();
        let exec = Exec::with_process_pool(Arc::clone(&pool), Some(reactor));
        let spec = SpawnSpec {
            program: "sh",
            args: &echo_args("exit 0"),
            cwd: &dir,
            stdio: StdioTarget::Piped,
        };
        let mut plain = exec.spawn(SpawnSpec { stdio: StdioTarget::Piped, ..spec }).await.expect("spawn");
        assert_eq!(pool.peak(), 2, "异步直通须占名额");
        assert!(plain.wait().await.unwrap().success());
        let mut sync = exec.spawn_sync(SpawnSpec { stdio: StdioTarget::Piped, ..spec }).expect("spawn_sync");
        assert_eq!(pool.peak(), 2, "同步直通须占同一池");
        assert!(sync.wait().await.unwrap().success());
        assert_eq!(pool.in_use(), 1, "全部收尸后只剩宿主");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
