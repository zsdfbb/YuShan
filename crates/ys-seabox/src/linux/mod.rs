//! 基于 Landlock + seccomp BPF 的 Linux 沙箱实现。
//!
//! 提供实现了 [`SandboxImpl`] trait 的 [`LinuxSandbox`]：
//! 通过 Landlock ACL 做文件系统访问控制，通过手写的 seccomp BPF 黑名单
//! 做系统调用过滤。
//!
//! ## 执行流程
//!
//! 1. **父进程** [`LinuxSandbox::spawn`] 构建 Landlock 规则集、seccomp BPF filter、
//!    namespace 配置，并在 fork **前**预计算全部 raw 指针参数。
//! 2. **父进程** 需要时（`has_deny || ns.pid`）创建
//!    `socketpair(AF_UNIX, SOCK_SEQPACKET)`，并在父端设 `SO_PASSCRED`。
//! 3. **父进程** `libc::fork()` 创建子进程。
//! 4. **子进程** 依次执行（`child_setup::enter_child`）：
//!    - `unshare(namespace_flags)`（创建 user/ipc/net/uts/cgroup 命名空间）
//!    - mount namespace 初始化 + `unshare(CLONE_NEWPID)` + double-fork（PID ns）
//!    - `setsid()` + `dup2()` stdio（seccomp 之前）
//!    - `fchdir()` / `prctl(PR_SET_NO_NEW_PRIVS)` / uid·gid map / loopback / hostname
//!    - `landlock_restrict_self(ruleset_fd, 0)`
//!    - `seccomp(SECCOMP_SET_MODE_FILTER, NEW_LISTENER, &fprog)` → listener fd
//!    - `send_hello`：一次 sendmsg 交付 SCM_RIGHTS(listener 或 -1) + 内核经
//!      `SO_PASSCRED` 自动附 SCM_CREDENTIALS(business 宿主 pid)（D-A3 合并单消息）
//!    - 外部 plain BPF + `execve(...)`
//! 5. **父进程** `recv_hello`（poll ≤2s，有界阻塞）原子解析
//!    `(listener_fd, business_pid)` → `has_deny` 时按值收 listener fd 并
//!    spawn USER_NOTIF worker 线程：
//!    - 循环 `ioctl(SECCOMP_IOCTL_NOTIF_RECV)` 阻塞读拦截通知
//!    - 捕获 `seccomp_notif.data.{nr,arch}` 写入共享 `blocked`
//!    - 用 `ioctl(SECCOMP_IOCTL_NOTIF_SEND)` 回复 `error = EPERM`
//! 6. **父进程** 组装 [`LinuxChild`]（实现 [`SandboxChildImpl`]）：`wait_pid` 收割
//!    （pid-ns 下是中间进程 P，阻塞至整树退出）、`kill_pid` = business 宿主 pid
//!    （SCM_CREDENTIALS；无 pid-ns 时 = fork pid）。
//! 7. **关键**：USER_NOTIF 下子进程通常**不会**被信号杀死，进程收到
//!    EPERM 后继续运行并以正常 exit_code 退出（多数 syscall_probe 会
//!    自行返回 0）。worker 线程把 `(nr, arch)` 写入共享
//!    `Arc<Mutex<Option<(nr, arch)>>>`，`execute` 返回后 `classify_exit`
//!    读取该值，在 exit_code=0 的情况下仍然把命令归类为 `Denied { Seccomp }`。

pub mod caps;
pub mod child_setup;
pub mod landlock;
pub mod mount;
pub mod namespaces;
pub mod net;
pub mod seccomp;

use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::fd::FromRawFd;
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;

use crate::config::{MountConfig, SandboxConfig};
use crate::{
    CommandOutput, CommandSpec, ExitReason, SandboxChild, SandboxChildImpl, SandboxImpl,
    StdioConfig,
};

// ---------------------------------------------------------------------------
// 常量（不依赖 libc 版本）
// ---------------------------------------------------------------------------

/// `socket(2)` 地址族：本地（Unix 域）。libc 0.2 各平台都暴露 `AF_UNIX`。
const AF_UNIX: libc::c_int = libc::AF_UNIX;

/// `socketpair(2)` 类型：有序可靠 datagram。选 SOCK_SEQPACKET 让
/// `sendmsg` 一次交付完整消息边界（便于父端只 `recv` 一次就拿到完整
/// 控制字）。
const SOCK_SEQPACKET: libc::c_int = libc::SOCK_SEQPACKET;

/// `setsockopt(SO_PASSCRED)` / cmsg 类型：传递文件描述符。libc 在
/// linux_like 平台暴露 `SCM_RIGHTS = 0x01`。
const SCM_RIGHTS: libc::c_int = libc::SCM_RIGHTS;

// ---------------------------------------------------------------------------
// LinuxSandbox
// ---------------------------------------------------------------------------

/// 使用 Landlock ACL 与 seccomp BPF filter 强制施加文件系统与系统调用限制
/// 的沙箱。
#[derive(Debug)]
pub struct LinuxSandbox {
    pub config: SandboxConfig,
}

// ---------------------------------------------------------------------------
// SandboxImpl trait 实现
// ---------------------------------------------------------------------------

impl SandboxImpl for LinuxSandbox {
    /// 在沙箱内启动一条命令并返回活句柄（非阻塞）。
    ///
    /// 在**父进程**中构建 Landlock 规则集与 seccomp BPF filter，然后在
    /// `fork()` 后的**子进程**中依次施加命名空间隔离、Landlock ACL、
    /// seccomp BPF filter，并通过 `SECCOMP_RET_USER_NOTIF` 将拦截事件转发到
    /// listener fd，由父进程 worker 线程处理后写入共享 `blocked` 变量。
    ///
    /// spawn 是**有界阻塞**（设计 D-A4）：`need_sock` 时 `recv_hello` poll ≤2s
    /// 等子进程 pre-exec 完成，换取 `kill_pid` 确定性（无 kill 竞态）。
    fn spawn(&self, spec: &CommandSpec, stdio: StdioConfig) -> anyhow::Result<SandboxChild> {
        self.spawn_with_pid(spec, stdio, None)
    }

    fn spawn_with_pid(
        &self,
        spec: &CommandSpec,
        stdio: StdioConfig,
        on_pid: Option<&dyn Fn(u32) -> bool>,
    ) -> anyhow::Result<SandboxChild> {
        let prep = self.prepare_fork(spec)?;
        let has_deny = prep.bpf_filter.is_some();

        // ── 步骤 4：创建 socketpair（need_sock = has_deny || ns.pid）──
        let need_sock = has_deny || prep.ns_plan.need_pid_reaper;
        let (parent_stream, child_sock) = open_hello_socket(need_sock)?;
        let child_fd_raw = child_sock.as_ref().map(|fd| fd.as_raw_fd()).unwrap_or(-1);
        let parent_fd_raw_for_child = parent_stream
            .as_ref()
            .map(|fd| fd.as_raw_fd())
            .unwrap_or(-1);

        // ── 步骤 5：stdio（Piped → pipe2(O_CLOEXEC)×3；Fd → 调用方 fd；Inherit → -1）──
        let report_pid: i32 = if need_sock { 1 } else { 0 };
        let mut pipes = StdioPipes::new(stdio)?;
        let child_io = child_setup::ChildIo {
            stdin_fd: pipes.child_stdin_fd,
            stdout_fd: pipes.child_stdout_fd,
            stderr_fd: pipes.child_stderr_fd,
            setsid: 1,  // D-A6：business 恒 setsid()（在 seccomp 之前）
            report_pid, // need_sock 时经 send_hello 单发 listener/pid
        };

        // ── 步骤 6：raw fork + 手动 setup ──────────────────────
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| fork_error_message(&spec.program));
        }
        if pid == 0 {
            // SAFETY: backing storage（CString、Vec 等）都是本函数局部变量，child 中只调 execve / _exit，不会被 drop。
            unsafe {
                self.enter_child_in_fork(&prep, child_io, child_fd_raw, parent_fd_raw_for_child)
            };
        }

        // ── 步骤 6.5：早于 recv_hello 把直接 fork 的 pid 交给收尸器（只交 pid，fd 归对方）──
        if let Some(callback) = on_pid {
            if !callback(pid as u32) {
                reap_child(pid);
                return Err(anyhow::anyhow!("spawn: failed to register pid for '{}'", spec.program));
            }
        }

        // ── 父进程：关子进程侧的 socket 端 + pipe 端 ─────────────
        drop(child_sock);
        pipes.close_child_side();

        // ── 步骤 7：recv_hello（有界阻塞 ≤2s）→ (listener_fd, business_host_pid) ──
        let (listener_fd_opt, business_host_pid) = match parent_stream.as_ref() {
            Some(stream) => match recv_hello(stream.as_raw_fd()) {
                Ok(hello) => (hello.listener_fd, hello.business_pid),
                Err(e) => {
                    reap_child(pid);
                    return Err(anyhow::Error::new(e))
                        .with_context(|| format!("child '{}' failed during setup", spec.program));
                }
            },
            None => (None, pid as i32),
        };

        // kill_pid：business 宿主 pid（SCM_CREDENTIALS / 无 pid-ns 时 = fork pid）
        let kill_pid = if prep.ns_plan.need_pid_reaper {
            business_host_pid
        } else {
            pid as i32
        };

        // ── 步骤 8：has_deny 时 spawn USER_NOTIF worker（按值收 listener fd）──
        let blocked = Arc::new(Mutex::new(None::<(u32, u32)>));
        let notif_worker = if has_deny {
            let listener = listener_fd_opt.ok_or_else(|| {
                anyhow::anyhow!("spawn: has_deny but no listener fd received in hello")
            })?;
            match spawn_user_notif_worker(listener, &blocked) {
                Ok(h) => Some(h),
                Err(e) => {
                    reap_child(pid);
                    return Err(e).context("spawn: failed to start seccomp worker thread");
                }
            }
        } else {
            None
        };

        // parent_stream 使命完成（worker 已按值收 listener fd），RAII 关闭。
        drop(parent_stream);

        // ── 步骤 9：组装 LinuxChild ─────────────────────────────
        let lc = LinuxChild {
            wait_pid: pid as i32, // pid-ns 下是中间进程 P，阻塞至整树退出
            kill_pid,
            stdout: pipes.parent_stdout.take(),
            stderr: pipes.parent_stderr.take(),
            stdin: pipes.parent_stdin.take(),
            blocked,
            notif_worker, // Some ⟺ has_deny
            reaped: None,
            timed_out: false,
            process_group: self.config.process_group,
        };
        Ok(SandboxChild {
            inner: Box::new(lc),
        })
    }

    /// 带 stderr 的归因：`classify_exit` 只看退出码，而真实 `sh`/`touch` 被 Landlock 拒时退 1/2（非 126），
    /// 只能靠 stderr 的 EACCES/EPERM 文案（随 locale 本地化）补判。
    fn classify_output(&self, output: &CommandOutput) -> ExitReason {
        match self.classify_exit(output.exit_code, output.blocked_syscall) {
            ExitReason::Ok | ExitReason::Program(_) if stderr_has_denied_marker(&output.stderr) => {
                ExitReason::Denied {
                    mechanism: crate::DenyMechanism::Landlock,
                    message: format!(
                        "Sandbox denial (Landlock): {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ),
                }
            }
            other => other,
        }
    }

    /// 将已完成命令的退出码与可选的 `(nr, arch)` 归类为一个 [`ExitReason`]，
    /// 区分沙箱拒绝（Landlock、seccomp 等）与正常程序退出。
    ///
    /// 检测依据（按优先级）：
    ///
    /// 1. **`blocked` Option** → USER_NOTIF 命中黑名单（由 `execute`
    ///    从 worker 上报的 `(nr, arch)`）。即使 `exit_code == 0`
    ///    （黑名单 syscall 返回 EPERM，进程继续并正常退出）也能正确归类为
    ///    `Denied { Seccomp, rich_message }`。
    /// 2. **退出码 126** → Landlock 拒绝（EPERM/EACCES 无法访问文件系统）。
    /// 3. **退出码 0** → 正常退出。
    /// 4. **退出码 31 或 159** → SIGSYS（传统 BPF KILL 路径）。
    /// 5. **其他情况** → 普通程序退出。
    fn classify_exit(&self, exit_code: i32, blocked: Option<(u32, u32)>) -> ExitReason {
        use crate::DenyMechanism;
        use crate::ExitReason::*;

        // ── 优先级 1：结构化 blocked (nr, arch) ─────────────────────
        // 首选来源。直接查表生成富诊断消息。即便 exit_code == 0 也命中 Denied。
        if let Some((nr, arch)) = blocked {
            let name = seccomp::syscall_name(nr).unwrap_or("unknown");
            return Denied {
                mechanism: DenyMechanism::Seccomp,
                message: format!(
                    "Blocked by seccomp filter (SIGSYS): \
                     syscall='{name}' nr={nr} \
                     arch=0x{arch:x} reason=blacklist signal=SIGSYS"
                ),
            };
        }

        // ── 优先级 2：退出码 126 → Denied(Landlock) ────────────────
        // Landlock 拒绝会导致 EACCES/EPERM，某些程序在被拒绝后以 126 退出。
        if exit_code == 126 {
            return Denied {
                mechanism: DenyMechanism::Landlock,
                message: "Sandbox denial (Landlock): blocked by Landlock ruleset".into(),
            };
        }

        // ── 优先级 3：退出码 0 → 成功 ───────────────────────────────
        if exit_code == 0 {
            return Ok;
        }

        // ── 优先级 4：SIGSYS 退出码 → Denied(Seccomp) ──────────────
        // 退出码 31（直接）或 159（128 + SIGSYS，Unix shell 习惯）
        // → seccomp 杀死了进程。当 seccomp filter 返回 KILL_PROCESS
        // （如架构不匹配分支）时，内核会投递 SIGSYS。
        if exit_code == 31 || exit_code == 159 {
            return Denied {
                mechanism: DenyMechanism::Seccomp,
                message: "Blocked by seccomp filter (SIGSYS)".into(),
            };
        }

        // ── 正常的程序退出（非零） ─────────────────────────────────
        Program(exit_code)
    }
}

// ---------------------------------------------------------------------------
// LinuxChild：平台无关 SandboxChildImpl 的 Linux 实现
// ---------------------------------------------------------------------------

/// Linux 沙箱子进程的活句柄（实现 [`SandboxChildImpl`]）。
///
/// # 字段语义（设计 §4.2 / §5.0）
///
/// - `wait_pid`：外层 `waitpid` 目标。pid-ns 下是中间进程 P，阻塞至整树退出。
/// - `kill_pid`：business 进程宿主 pid（SCM_CREDENTIALS 回传；无 pid-ns 时 = fork pid）。
/// - `notif_worker`：`Some` ⟺ `has_deny`（无 deny 不 spawn worker，省线程）。
/// - `reaped`：`None` = 未收割；`Some` = `try_wait`/`wait`/`wait_timeout` 幂等缓存。
pub struct LinuxChild {
    wait_pid: i32,
    kill_pid: i32,
    stdout: Option<OwnedFd>,
    stderr: Option<OwnedFd>,
    stdin: Option<OwnedFd>,
    blocked: Arc<Mutex<Option<(u32, u32)>>>,
    notif_worker: Option<UserNotifHandle>,
    reaped: Option<ExitStatus>,
    timed_out: bool,
    process_group: bool,
}

// ---------------------------------------------------------------------------
// 拒绝判据（stderr）
// ---------------------------------------------------------------------------

unsafe extern "C" {
    fn strerror_l(errnum: libc::c_int, locale: libc::locale_t) -> *mut libc::c_char;
}

/// 生效的消息 locale：`LC_ALL > LC_MESSAGES > LANG`，空串视为未设；未设返回 `None`（= C locale）。
fn effective_message_locale() -> Option<String> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// 全类别掩码：glibc 要带 `LC_CTYPE` 才能把译文按 UTF-8 解码（只给 `LC_MESSAGES` 得 `????`）；`LC_ALL_MASK` 在 musl 未定义，故逐项拼。
fn all_locale_mask() -> libc::c_int {
    libc::LC_CTYPE_MASK
        | libc::LC_NUMERIC_MASK
        | libc::LC_TIME_MASK
        | libc::LC_COLLATE_MASK
        | libc::LC_MONETARY_MASK
        | libc::LC_MESSAGES_MASK
}

/// 指定 locale 下 `errnum` 的 strerror 文案；locale 不可装载或调用失败返回 `None`。
fn localized_strerror(locale: &str, errnum: libc::c_int) -> Option<String> {
    let name = std::ffi::CString::new(locale).ok()?;
    // SAFETY: `newlocale` 的 `name` 为 NUL 结尾串，失败返回 NULL；成功后配对 `freelocale`。
    unsafe {
        let loc = libc::newlocale(all_locale_mask(), name.as_ptr(), std::ptr::null_mut());
        if loc.is_null() {
            return None;
        }
        let msg = strerror_l(errnum, loc);
        let text = if msg.is_null() {
            None
        } else {
            Some(std::ffi::CStr::from_ptr(msg).to_string_lossy().into_owned())
        };
        libc::freelocale(loc);
        text
    }
}

/// stderr 里出现 EACCES/EPERM 的文案即视作 Landlock 拒绝。
/// C locale 两条固定匹配；生效 locale 能装载时再补它的译文（中文环境是「权限不够」）。
fn stderr_has_denied_marker(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr);
    if text.contains("Permission denied") || text.contains("Operation not permitted") {
        return true;
    }
    let Some(locale) = effective_message_locale() else {
        return false;
    };
    [libc::EACCES, libc::EPERM].into_iter().any(|err| {
        localized_strerror(&locale, err).is_some_and(|msg| !msg.is_empty() && text.contains(&msg))
    })
}

impl SandboxChildImpl for LinuxChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(es) = self.reaped {
            return Ok(Some(es)); // 幂等：reaped 后返回缓存
        }
        let mut status: i32 = 0;
        // SAFETY: waitpid(2) 纯 syscall；WNOHANG 不阻塞。
        let r = unsafe { libc::waitpid(self.wait_pid, &mut status, libc::WNOHANG) };
        if r == 0 {
            return Ok(None); // 仍在运行
        }
        if r < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // 原始 wait status → std ExitStatus（稳定 API，安全）。
        let es = ExitStatusExt::from_raw(status);
        self.reaped = Some(es);
        Ok(Some(es))
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(es) = self.reaped {
            return Ok(es); // 幂等：wait 两次返回相同 ExitStatus（防 ECHILD）
        }
        let mut status: i32 = 0;
        // SAFETY: waitpid(2) 阻塞收割 wait_pid；pid-ns 下阻塞至 P 退出 = 整树退出。
        let r = unsafe { libc::waitpid(self.wait_pid, &mut status, 0) };
        if r < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // 原始 wait status → std ExitStatus（稳定 API，安全）。
        let es = ExitStatusExt::from_raw(status);
        self.reaped = Some(es);
        Ok(es)
    }

    fn wait_timeout(&mut self, d: Duration) -> io::Result<ExitStatus> {
        let deadline = std::time::Instant::now() + d;
        loop {
            if let Some(es) = self.try_wait()? {
                return Ok(es);
            }
            if std::time::Instant::now() >= deadline {
                // D-A10 / 评审 R6：到期必杀 + reap，恒有已退出状态（返回 ExitStatus 非 Option）。
                self.kill()?;
                let es = self.wait()?;
                self.timed_out = true;
                return Ok(es);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill(&mut self) -> io::Result<()> {
        let target = if self.process_group {
            -self.kill_pid // 组杀：B + 子孙（B setsid 过，组 = B 及其后代）
        } else {
            self.kill_pid
        };
        // SAFETY: kill(2) 纯 syscall；SIGKILL 组杀或单杀。
        let r = unsafe { libc::kill(target, libc::SIGKILL) };
        if r != 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ESRCH) {
                return Ok(()); // 组已空 / 进程已死
            }
            return Err(e);
        }
        Ok(())
    }

    fn id(&self) -> u32 {
        self.kill_pid as u32
    }

    #[cfg(unix)]
    fn take_stdout(&mut self) -> Option<OwnedFd> {
        self.stdout.take()
    }

    #[cfg(unix)]
    fn take_stderr(&mut self) -> Option<OwnedFd> {
        self.stderr.take()
    }

    #[cfg(unix)]
    fn take_stdin(&mut self) -> Option<OwnedFd> {
        self.stdin.take()
    }

    fn blocked(&self) -> Option<(u32, u32)> {
        self.blocked.lock().ok().and_then(|g| *g)
    }

    fn timed_out(&self) -> bool {
        self.timed_out
    }
}

impl Drop for LinuxChild {
    /// 零泄漏清理（设计 §6.4）：
    /// - `has_deny && !reaped`：kill + 阻塞收割（必须 kill：不 kill 只关 listener，
    ///   子进程在下次命中 deny syscall 时永久阻塞）。
    /// - `!has_deny && !reaped`：`try_wait` 机会收割；仍在跑则放生（std 语义）。
    /// - 然后 join worker（子死 → listener POLLHUP → 确定性退出，无需超时 detach）。
    /// - stdout/stderr/stdin `OwnedFd` RAII 自动关。
    fn drop(&mut self) {
        let has_deny = self.notif_worker.is_some();
        if has_deny && self.reaped.is_none() {
            let _ = self.kill();
            let _ = self.wait(); // 阻塞收割
        } else if !has_deny && self.reaped.is_none() {
            let _ = self.try_wait(); // 机会收割；仍在跑则放生
        }
        if let Some(worker) = self.notif_worker.take() {
            worker.join();
        }
    }
}

// ---------------------------------------------------------------------------
// 内部辅助函数
// ---------------------------------------------------------------------------

impl LinuxSandbox {
    /// 构建 Landlock 规则集并返回其可选的文件描述符。
    ///
    /// 空规则 → 返回 `None`（不施加 Landlock 限制）。
    fn prepare_ruleset_fd(&self) -> anyhow::Result<Option<OwnedFd>> {
        let created = landlock::build_ruleset(&self.config.landlock, &std::env::current_dir()?)?;

        // 取出可选的 fd —— 这会消费 RulesetCreated。
        // `From<RulesetCreated> for Option<OwnedFd>` 在 landlock crate
        // 中定义（ruleset.rs 第 985 行附近）。
        Ok(match created {
            Some(ruleset) => {
                let fd: Option<OwnedFd> = ruleset.into();
                fd
            }
            None => None,
        })
    }

    /// 构建 seccomp BPF 黑名单 filter。
    ///
    /// 当 `config.seccomp_deny_nrs` 非空时返回 `Some(filter)`，
    /// 否则返回 `None`（不装 seccomp filter）。
    fn build_bpf_filter(&self) -> Option<Vec<seccomp::sock_filter>> {
        if self.config.seccomp_deny_nrs.is_empty() {
            None
        } else {
            Some(seccomp::build_deny_filter(&self.config.seccomp_deny_nrs))
        }
    }

    /// fork 前的全部预计算：规则集、BPF、ns/uid/hostname、argv/envp、cwd fd、mount ops、caps。
    fn prepare_fork(&self, spec: &CommandSpec) -> anyhow::Result<ForkPrep> {
        // ── 步骤 1：构建 Landlock 规则集并取出其 fd ────────────────────
        let ruleset_fd: Option<OwnedFd> = self.prepare_ruleset_fd()?;

        // ── 步骤 2：构建 seccomp BPF filter ───────────────────────────
        let bpf_filter = self.build_bpf_filter();
        // ── 预对齐外部 BPF filter（修复 from_raw_parts 对齐 UB）──
        let aligned_ext_filters = align_ext_filters(&self.config.seccomp_filter_bytes);

        // ── 预对齐外部 BPF filter 描述（child 可见的指针 + 长度数组）──
        let ext_filters_desc: Vec<child_setup::ExtFilterDesc> = aligned_ext_filters
            .iter()
            .map(|v| child_setup::ExtFilterDesc {
                data: v.as_ptr(),
                len: v.len(),
            })
            .collect();

        // ── 步骤 3：必要时在 cwd 中展开 ~ ─────────────────────────────
        let cwd = match spec.cwd.to_str() {
            Some(s) => PathBuf::from(crate::config::expand_tilde(s)),
            None => spec.cwd.clone(),
        };

        let ns_plan = self.plan_namespaces();

        // ── 预计算 envp（"KEY=val\0" NULL-terminated 数组）──
        let envp_cstrings: Vec<CString> = spec
            .env
            .iter()
            .map(|(k, v)| CString::new(format!("{}={}", k, v)).unwrap_or_default())
            .collect();
        let mut envp: Vec<*const libc::c_char> = envp_cstrings.iter().map(|s| s.as_ptr()).collect();
        envp.push(std::ptr::null());

        // ── 预计算 argv（program + args, NULL-terminated）──
        let argv_cstrings: Vec<CString> = std::iter::once(spec.program.clone())
            .chain(spec.args.clone())
            .map(|a| CString::new(a).unwrap_or_default())
            .collect();
        let mut argv: Vec<*const libc::c_char> = argv_cstrings.iter().map(|a| a.as_ptr()).collect();
        argv.push(std::ptr::null());

        // ── 预计算 cwd 目录 fd（fork 前打开，子进程 fchdir 用）──
        // O_PATH：只需目录引用。避免 userns 内 uid（如 root 进 userns 后失去
        // 宿主 DAC_OVERRIDE）无法遍历宿主路径（如 750 家目录）导致 chdir EACCES。
        let cwd_c = CString::new(cwd.to_str().unwrap_or("/")).unwrap_or_default();
        // SAFETY: cwd_c 以 NUL 结尾；打开失败返回 Err。
        let cwd_raw = unsafe {
            libc::open(
                cwd_c.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if cwd_raw < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to open cwd '{}'", cwd.display()));
        }
        // SAFETY: cwd_raw 是刚打开的有效 fd；交给 OwnedFd 由 RAII 在 spawn 结束时关闭（父进程侧）。
        let cwd_fd = unsafe { OwnedFd::from_raw_fd(cwd_raw) };

        // ── 解析程序路径（execve 不搜 PATH，需提前解析）──
        let exec_path = resolve_exec_path(&spec.program, &spec.env);

        // ── 预计算 mount 操作 ──────────────────────────────────
        let mount_config = &self.config.mount;
        let has_mounts = !mount_config.specs.is_empty() || mount_config.enabled;
        let (mount_ops, mount_ops_cstrings) =
            prepare_mount_ops(mount_config).with_context(|| "failed to prepare mount ops")?;
        let do_private = has_mounts;

        // ── 预计算 capability 计划（fork 前、父进程侧解析）──
        let is_root = unsafe { libc::geteuid() } == 0;
        // ns_root：userns 内子进程映射后的 uid 是否为 0（= sandbox_uid，
        // 与下方 uid_map 内容 `{sandbox_uid} {real_uid} 1` 一致，见
        // child_setup::enter_child 的 map 写入）。必须按 sandbox_uid 判定，
        // 而不是宿主 euid：host-root 显式 `--uid <非0>` 时子进程在 ns 内
        // 是非 root（sandbox_uid 非 0），跨 exec 需 ambient 保留 cap；
        // `is_root` 只表示宿主 euid，不能单独用于判定 ns 内 uid。
        let ns_root = ns_root_active(
            ns_plan.effective_user,
            self.config.namespaces.uid,
            ns_plan.real_uid,
        );
        let caps_plan = caps::resolve_caps(
            &self.config.capabilities,
            is_root,
            ns_plan.effective_user,
            ns_root,
        );

        Ok(ForkPrep {
            ruleset_fd,
            bpf_filter,
            _aligned_ext_filters: aligned_ext_filters,
            ext_filters_desc,
            exec_path,
            _argv_cstrings: argv_cstrings,
            argv,
            _envp_cstrings: envp_cstrings,
            envp,
            cwd_fd,
            mount_ops,
            _mount_ops_cstrings: mount_ops_cstrings,
            do_private,
            caps_plan,
            ns_plan,
        })
    }

    /// 子进程侧：委托给 `child_setup::enter_child`（只传 raw 类型，零堆操作）；仅在 `fork()` 后的子进程中调用。
    unsafe fn enter_child_in_fork(
        &self,
        prep: &ForkPrep,
        child_io: child_setup::ChildIo,
        child_sock_fd: i32,
        parent_sock_fd: i32,
    ) {
        let raw_ruleset_fd: i32 = prep
            .ruleset_fd
            .as_ref()
            .map(|fd| fd.as_raw_fd())
            .unwrap_or(-1);
        let (bpf_ptr, bpf_len) = match prep.bpf_filter.as_ref() {
            Some(f) => (f.as_ptr(), f.len()),
            None => (std::ptr::null(), 0),
        };
        let (hostname_ptr, hostname_len) = match prep.ns_plan.hostname_bytes.as_ref() {
            Some(h) => (h.as_ptr(), h.len()),
            None => (std::ptr::null(), 0),
        };
        child_setup::enter_child(
            prep.exec_path.as_ptr(),
            prep.argv.as_ptr(),
            prep.envp.as_ptr(),
            prep.cwd_fd.as_raw_fd(),
            raw_ruleset_fd,
            bpf_ptr,
            bpf_len,
            child_sock_fd,
            parent_sock_fd,
            prep.ext_filters_desc.as_ptr(),
            prep.ext_filters_desc.len(),
            prep.ns_plan.ns_ops.as_ptr(),
            prep.ns_plan.ns_ops.len(),
            prep.ns_plan.need_pid_reaper,
            prep.ns_plan.effective_user,
            prep.ns_plan.uid_map_content.as_ptr(),
            prep.ns_plan.uid_map_content.len(),
            prep.ns_plan.gid_map_content.as_ptr(),
            prep.ns_plan.gid_map_content.len(),
            hostname_ptr,
            hostname_len,
            prep.ns_plan.configure_lo,
            prep.mount_ops.as_ptr(),
            prep.mount_ops.len(),
            prep.do_private,
            prep.caps_plan.requested,
            prep.caps_plan.flags,
            child_io,
        );
    }

    /// 计算 namespace 参数与 uid/gid map、hostname 内容（fork 前，父进程侧）。
    fn plan_namespaces(&self) -> NsPlan {
        let ns = &self.config.namespaces;

        // PID ns 在非 root 下需要 user ns 来获取 CAP_SYS_ADMIN。
        // 这里规范化 so 无论 CLI 还是 crate API 路径都覆盖。
        let euid = unsafe { libc::geteuid() };
        // --cap-add 需要在 userns 内保留/获取 caps，自动叠加 user ns（root 也触发，D2）。
        // 仅 cap-add 触发：cap-drop 无回灌宿主命名空间风险，单独使用不强制 userns。
        let has_cap_add = has_cap_add(&self.config.capabilities.ops);
        let effective_user = ns.user || (ns.pid && euid != 0) || has_cap_add;

        // 常规 namespace（不含 PID，PID 通过 double-fork 单独处理）
        let ns_ops: Vec<child_setup::NsOp> = {
            let mut v = Vec::new();
            if effective_user {
                v.push(child_setup::NsOp {
                    flag: libc::CLONE_NEWUSER,
                    try_mode: ns.user_try as i32,
                });
            }
            if ns.mnt {
                v.push(child_setup::NsOp {
                    flag: libc::CLONE_NEWNS,
                    try_mode: 0,
                });
            }
            if ns.ipc {
                v.push(child_setup::NsOp {
                    flag: libc::CLONE_NEWIPC,
                    try_mode: 0,
                });
            }
            if ns.net {
                v.push(child_setup::NsOp {
                    flag: libc::CLONE_NEWNET,
                    try_mode: 0,
                });
            }
            if ns.uts {
                v.push(child_setup::NsOp {
                    flag: libc::CLONE_NEWUTS,
                    try_mode: 0,
                });
            }
            if ns.cgroup {
                v.push(child_setup::NsOp {
                    flag: libc::CLONE_NEWCGROUP,
                    try_mode: ns.cgroup_try as i32,
                });
            }
            v
        };

        // ── 预计算 uid_map/gid_map 内容（如果 user ns）─────────────
        let real_uid: u32 = unsafe { libc::getuid() };
        let real_gid: u32 = unsafe { libc::getgid() };
        let sandbox_uid = ns.uid.unwrap_or(real_uid);
        let sandbox_gid = ns.gid.unwrap_or(real_gid);
        let uid_map_content: Vec<u8> = format!("{sandbox_uid} {real_uid} 1\n").into_bytes();
        let gid_map_content: Vec<u8> = format!("{sandbox_gid} {real_gid} 1\n").into_bytes();

        // ── 预计算 hostname bytes ────────────────────────────
        let hostname_bytes: Option<Vec<u8>> = ns.hostname.as_ref().map(|h| h.as_bytes().to_vec());

        NsPlan {
            effective_user,
            ns_ops,
            need_pid_reaper: ns.pid,
            real_uid,
            uid_map_content,
            gid_map_content,
            hostname_bytes,
            configure_lo: ns.net && self.config.network.loopback,
        }
    }
}

// fork 前预计算：类型与辅助

/// fork 前算好的 namespace / uid·gid map / hostname 参数（子进程侧只需取指针）。
struct NsPlan {
    effective_user: bool,
    ns_ops: Vec<child_setup::NsOp>,
    need_pid_reaper: bool,
    real_uid: u32,
    uid_map_content: Vec<u8>,
    gid_map_content: Vec<u8>,
    hostname_bytes: Option<Vec<u8>>,
    configure_lo: bool,
}

/// fork 前的全部预计算产物；其指针的 backing storage 必须在 `enter_child` 期间存活。
struct ForkPrep {
    ruleset_fd: Option<OwnedFd>,
    bpf_filter: Option<Vec<seccomp::sock_filter>>,
    _aligned_ext_filters: Vec<Vec<seccomp::sock_filter>>,
    ext_filters_desc: Vec<child_setup::ExtFilterDesc>,
    exec_path: CString,
    _argv_cstrings: Vec<CString>,
    argv: Vec<*const libc::c_char>,
    _envp_cstrings: Vec<CString>,
    envp: Vec<*const libc::c_char>,
    cwd_fd: OwnedFd,
    mount_ops: Vec<mount::RawMountOp>,
    _mount_ops_cstrings: Vec<CString>,
    do_private: bool,
    caps_plan: caps::ResolvedCaps,
    ns_plan: NsPlan,
}

/// stdio 两端的 fd 集合：child 侧（dup2 目标）与 parent 侧（OwnedFd）。
struct StdioPipes {
    child_stdin_fd: i32,
    child_stdout_fd: i32,
    child_stderr_fd: i32,
    parent_stdin: Option<OwnedFd>,
    parent_stdout: Option<OwnedFd>,
    parent_stderr: Option<OwnedFd>,
    // child 侧 pipe fd（fork 后父进程要关掉自己的副本，否则 stdout 读端永不 EOF）。
    child_pipe_fds: [RawFd; 3],
}

impl StdioPipes {
    /// 按 `stdio` 配置建立 pipe（Piped → pipe2(O_CLOEXEC)×3；Fd → 调用方 fd；Inherit → -1）。
    fn new(stdio: StdioConfig) -> std::io::Result<Self> {
        let mut child_stdin_fd: i32 = -1;
        let mut child_stdout_fd: i32 = -1;
        let mut child_stderr_fd: i32 = -1;
        let mut parent_stdin: Option<OwnedFd> = None;
        let mut parent_stdout: Option<OwnedFd> = None;
        let mut parent_stderr: Option<OwnedFd> = None;
        let mut child_pipe_fds: [RawFd; 3] = [-1, -1, -1];

        match stdio {
            StdioConfig::Inherit => {}
            StdioConfig::Piped => {
                let mut p = [0 as RawFd; 2];
                pipe2(&mut p, libc::O_CLOEXEC)?; // stdin: child read = p[0], parent write = p[1]
                child_stdin_fd = p[0];
                // SAFETY: p[1] 是 pipe2 刚创建的有效写端。
                parent_stdin = Some(unsafe { OwnedFd::from_raw_fd(p[1]) });
                pipe2(&mut p, libc::O_CLOEXEC)?; // stdout: parent read = p[0], child write = p[1]
                                                 // SAFETY: p[0] 是 pipe2 刚创建的有效读端。
                parent_stdout = Some(unsafe { OwnedFd::from_raw_fd(p[0]) });
                child_stdout_fd = p[1];
                pipe2(&mut p, libc::O_CLOEXEC)?; // stderr
                                                 // SAFETY: p[0] 是 pipe2 刚创建的有效读端。
                parent_stderr = Some(unsafe { OwnedFd::from_raw_fd(p[0]) });
                child_stderr_fd = p[1];
                child_pipe_fds = [child_stdin_fd, child_stdout_fd, child_stderr_fd];
            }
            StdioConfig::Fd {
                stdin,
                stdout,
                stderr,
            } => {
                child_stdin_fd = stdin;
                child_stdout_fd = stdout;
                child_stderr_fd = stderr;
            }
        }

        Ok(Self {
            child_stdin_fd,
            child_stdout_fd,
            child_stderr_fd,
            parent_stdin,
            parent_stdout,
            parent_stderr,
            child_pipe_fds,
        })
    }

    /// fork 后父进程关掉自己持有的 child 侧 pipe fd 副本（不关则 stdout 读端永不 EOF）。
    fn close_child_side(&self) {
        for &fd in &self.child_pipe_fds {
            if fd >= 0 {
                // SAFETY: fd 是本进程 fork 前 pipe2 创建、fork 后不再需要的副本。
                unsafe { libc::close(fd) };
            }
        }
    }
}

/// `need_sock` 时建 socketpair 并在父端置 `SO_PASSCRED`（供 `recv_hello` 拿宿主 pid）。
fn open_hello_socket(need_sock: bool) -> anyhow::Result<(Option<OwnedFd>, Option<OwnedFd>)> {
    if !need_sock {
        return Ok((None, None));
    }
    let (p, c) = create_socketpair()?;
    // 父端 SO_PASSCRED：内核在每次 recvmsg 时自动附 SCM_CREDENTIALS，
    // 其 pid 按接收者 pid-ns 解释 → 父进程拿到 business 的宿主 pid（D-A2）。
    let val: libc::c_int = 1;
    // SAFETY: p 是刚创建的有效 socket fd；setsockopt 为纯 syscall。
    let r = unsafe {
        libc::setsockopt(
            p.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            &val as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error())
            .context("setsockopt(SO_PASSCRED) failed in spawn");
    }
    Ok((Some(p), Some(c)))
}

/// 将外部 cBPF 字节按 `sock_filter` 尺寸切块并预对齐（避免 `from_raw_parts` 对齐 UB）。
fn align_ext_filters(bytes_list: &[Vec<u8>]) -> Vec<Vec<seccomp::sock_filter>> {
    bytes_list
        .iter()
        .map(|bytes| {
            assert!(
                bytes.len() % mem::size_of::<seccomp::sock_filter>() == 0,
                "external BPF bytes length {} is not a multiple of sock_filter size {}",
                bytes.len(),
                mem::size_of::<seccomp::sock_filter>()
            );
            bytes
                .chunks(mem::size_of::<seccomp::sock_filter>())
                .map(|chunk| unsafe {
                    std::ptr::read_unaligned(chunk.as_ptr() as *const seccomp::sock_filter)
                })
                .collect()
        })
        .collect()
}

/// 尽力收割已 fork 的子进程（防僵尸/孤儿泄漏）：hello 未到即失败时 fork 已产生子进程，必须 kill + waitpid。
fn reap_child(pid: libc::pid_t) {
    // SAFETY: kill/waitpid 为 async-signal-safe 纯 syscall。
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let mut status: i32 = 0;
    unsafe { libc::waitpid(pid, &mut status, 0) };
}

/// `fork()` 失败的上下文文案（提醒不解释 shell 元字符）。
fn fork_error_message(program: &str) -> String {
    format!(
        "fork() failed for '{}'. \
             Note: ys-seabox does NOT interpret shell metacharacters \
             (>, >>, |, *, &&, etc.) — it runs the program directly via execve. \
             To use shell syntax, invoke 'sh -c' explicitly, e.g. \
             `-- sh -c \"your shell command here\"`. \
             Or split the command into separate args without shell metacharacters.",
        program
    )
}

// ── fork-safe 辅助函数 ────────────────────────────────────────────────

/// fork 前解析程序路径。含 '/' 直接返回原始路径；否则搜索 PATH。
/// 优先检查 spec.env 中的 PATH 覆盖，fallback 到父进程环境变量。
fn resolve_exec_path(program: &str, spec_env: &HashMap<String, String>) -> CString {
    if program.contains('/') {
        return CString::new(program).unwrap_or_default();
    }
    // 先检查 spec.env，fallback 到父进程环境变量。
    // PATH 字符串必须绑定到局部变量，否则 as_deref 引用的临时变量被 drop。
    let parent_path = std::env::var("PATH").ok();
    let path: &str = spec_env
        .get("PATH")
        .map(|s| s.as_str())
        .or(parent_path.as_deref())
        .unwrap_or("/usr/bin:/bin");
    for dir in std::env::split_paths(&path) {
        let full = dir.join(program);
        if full.is_file() {
            if let Some(s) = full.to_str() {
                return CString::new(s).unwrap_or_default();
            }
        }
    }
    CString::new(program).unwrap_or_default()
}

/// 判断 capability ops 中是否存在 cap-add（`--cap-add` / `--cap-add ALL`）。
///
/// 仅 cap-add 需要自动叠加 user namespace（D2：防 cap 回灌宿主命名空间）；
/// cap-drop 无回灌风险，单独使用不应强制 userns。空 ops 也不触发。
fn has_cap_add(ops: &[crate::config::CapOp]) -> bool {
    ops.iter().any(|op| {
        matches!(
            op,
            crate::config::CapOp::Add(_) | crate::config::CapOp::AddAll
        )
    })
}

/// 判定 userns 内子进程映射后的 uid 是否为 0（ns-root）。
///
/// 决定跨 exec 是否需 ambient 保留 cap：ns 内非 root 时 `resolve_caps`
/// 会置 `CAP_F_NEED_AMBIENT`。判定依据是 **sandbox uid**（`ns.uid.unwrap_or(real_uid)`，
/// 与 uid_map 内容 `{sandbox_uid} {real_uid} 1` 一致），而不是宿主 euid——
/// host-root 显式 `--uid <非0>` 时子进程在 ns 内是非 root，宿主 root 状态
/// 不改变这一点。`effective_user` 为 false（无 userns）时恒为 false。
fn ns_root_active(effective_user: bool, ns_uid: Option<u32>, real_uid: u32) -> bool {
    effective_user && ns_uid.unwrap_or(real_uid) == 0
}

/// fork 前将 [`MountConfig`] 中的规格预编码为子进程可见的
/// `mount::RawMountOp` 数组。
///
/// 为每条 ops.`fstype` 对应的 CString 都存入 `cstrings` Vec 以防止提前 drop，
/// 所有 `RawMountOp` 的指针指向 `cstrings` 中的稳定存储。
///
/// # CString 生命周期
///
/// 调用方必须保证返回的 `cstrings` Vec 在 `enter_child` 调用期间存活。
/// `prepare_mount_ops` 预分配了足够容量避免后续 reallocation，
/// 因此返回的 ops 指针在 `cstrings` 生命周期内稳定有效。
/// 解析 `/proc/self/mountinfo` 的 opts 字段（如 `rw,nosuid,nodev,relatime`）为
/// `mount(2)` 的 MS_* flags。无法识别的选项忽略。
///
/// 只映射 userns 里会被内核**锁定**的 flags（NOSUID/NODEV/NOEXEC/RO/ATIME 模式）。
/// `--ro-bind` 的只读 remount 必须保留源挂载的锁定 flags，否则非 root 下
/// remount 返回 EPERM（见 docs/learned.md 与 docs/arch/mount-namespace/design.md §8.5）。
fn parse_mount_opts_flags(opts: &str) -> u64 {
    use mount::{
        MS_NOATIME, MS_NODEV, MS_NODIRATIME, MS_NOEXEC, MS_NOSUID, MS_RDONLY, MS_RELATIME,
        MS_STRICTATIME,
    };
    let mut flags: u64 = 0;
    for opt in opts.split(',') {
        match opt {
            "ro" => flags |= MS_RDONLY,
            "nosuid" => flags |= MS_NOSUID,
            "nodev" => flags |= MS_NODEV,
            "noexec" => flags |= MS_NOEXEC,
            "noatime" => flags |= MS_NOATIME,
            "nodiratime" => flags |= MS_NODIRATIME,
            "relatime" => flags |= MS_RELATIME,
            "strictatime" => flags |= MS_STRICTATIME,
            _ => {}
        }
    }
    flags
}

/// 从 `/proc/self/mountinfo` 找出 `path` 所在挂载的 MS_* flags。
///
/// 取 mountpoint 是 path 的路径前缀（且边界正确）的**最深**挂载行，解析其 opts。
/// 找不到时返回 0（保持旧行为，root 场景仍可用）。
fn source_mount_flags(path: &std::path::Path) -> u64 {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let target = canonical.to_string_lossy();
    let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return 0;
    };
    let mut best_len: usize = 0;
    let mut best_opts: &str = "";
    for line in info.lines() {
        let mut it = line.split_whitespace();
        it.next(); // id
        it.next(); // parent
        it.next(); // maj:min
        it.next(); // root
        let Some(mp) = it.next() else { continue };
        let Some(opts) = it.next() else { continue };
        let is_prefix = if mp == "/" {
            true
        } else if let Some(rest) = target.strip_prefix(mp) {
            rest.starts_with('/')
        } else {
            false
        };
        if is_prefix && mp.len() > best_len {
            best_len = mp.len();
            best_opts = opts;
        }
    }
    parse_mount_opts_flags(best_opts)
}

fn prepare_mount_ops(
    config: &MountConfig,
) -> anyhow::Result<(Vec<mount::RawMountOp>, Vec<CString>)> {
    // ── 预检：检查 source/target 路径存在性 ──────────────────────
    for (i, spec) in config.specs.iter().enumerate() {
        let target = std::path::Path::new(&spec.target);
        if !target.exists() {
            anyhow::bail!(
                "mount #{}: target path '{}' does not exist",
                i + 1,
                spec.target
            );
        }
        if spec.fstype == "none" {
            if let Some(ref src) = spec.source {
                if !std::path::Path::new(src).exists() {
                    anyhow::bail!("mount #{}: source path '{}' does not exist", i + 1, src);
                }
            }
        }
    }

    let mut cstrings: Vec<CString> = Vec::with_capacity(config.specs.len() * 2);
    let mut ops: Vec<mount::RawMountOp> = Vec::new();

    for spec in &config.specs {
        match spec.fstype.as_str() {
            "tmpfs" => {
                cstrings.push(CString::new(spec.target.as_str()).unwrap_or_default());
                cstrings.push(CString::new("tmpfs").unwrap_or_default());
                ops.push(mount::RawMountOp {
                    source: std::ptr::null(),
                    target: cstrings[cstrings.len() - 2].as_ptr(),
                    fstype: cstrings[cstrings.len() - 1].as_ptr(),
                    flags: spec.flags as libc::c_ulong,
                    data: std::ptr::null(),
                });
            }
            "none" => {
                let src = spec.source.as_deref().unwrap_or("");
                cstrings.push(CString::new(spec.target.as_str()).unwrap_or_default());

                if spec.readonly {
                    cstrings.push(CString::new(src).unwrap_or_default());
                    let target_ptr = cstrings[cstrings.len() - 2].as_ptr();
                    let src_ptr = cstrings[cstrings.len() - 1].as_ptr();

                    // 第一条: bind mount
                    ops.push(mount::RawMountOp {
                        source: src_ptr,
                        target: target_ptr,
                        fstype: std::ptr::null(),
                        flags: spec.flags as libc::c_ulong,
                        data: std::ptr::null(),
                    });
                    // 第二条: remount ro（bind + remount + rdonly + rec）
                    // 必须带上源挂载已有的 flags（nosuid/nodev/noexec/atime 等）：
                    // userns 里这些 flag 被内核锁定，remount 不带它们 = 尝试移除 → EPERM。
                    let existing_flags = source_mount_flags(std::path::Path::new(src));
                    ops.push(mount::RawMountOp {
                        source: std::ptr::null(),
                        target: target_ptr,
                        fstype: std::ptr::null(),
                        flags: (existing_flags
                            | mount::MS_BIND
                            | mount::MS_REMOUNT
                            | mount::MS_RDONLY
                            | mount::MS_REC) as libc::c_ulong,
                        data: std::ptr::null(),
                    });
                } else {
                    cstrings.push(CString::new(src).unwrap_or_default());
                    let target_ptr = cstrings[cstrings.len() - 2].as_ptr();
                    let src_ptr = cstrings[cstrings.len() - 1].as_ptr();

                    ops.push(mount::RawMountOp {
                        source: src_ptr,
                        target: target_ptr,
                        fstype: std::ptr::null(),
                        flags: spec.flags as libc::c_ulong,
                        data: std::ptr::null(),
                    });
                }
            }
            _ => {}
        }
    }

    Ok((ops, cstrings))
}

// ---------------------------------------------------------------------------
// socketpair + SCM_RIGHTS/SCM_CREDENTIALS helpers
// ---------------------------------------------------------------------------

/// `pipe2(2)` 辅助：创建一对 `O_CLOEXEC` 管道。
fn pipe2(fds: &mut [RawFd; 2], flags: libc::c_int) -> std::io::Result<()> {
    // SAFETY: pipe2(2) 纯 syscall；fds 长度为 2，flags 为 O_CLOEXEC。
    let ret = unsafe { libc::pipe2(fds.as_mut_ptr(), flags) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// 创建 `socketpair(AF_UNIX, SOCK_SEQPACKET, 0)` 并返回两端 `OwnedFd`。
///
/// 调用方在 fork 后需手动关闭子进程继承的父端（通过其 raw fd），
/// 子端在子进程完成 `send_hello` 后显式 `libc::close`。
///
/// # 错误
///
/// `socketpair` 失败时返回 `io::Error`。常见原因：fd 上限耗尽。
fn create_socketpair() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY：socketpair(2) 接受有效协议族与 type，flags=0 是默认；
    // 输出数组长度为 2，对应一个 read fd + 一个 write fd。
    let ret = unsafe { libc::socketpair(AF_UNIX, SOCK_SEQPACKET, 0, fds.as_mut_ptr()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY：两个 fd 都是 socketpair 刚创建的有效 fd；移交给 OwnedFd 后由 RAII 管理，
    // 超出作用域时自动 close。
    let parent = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let child = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((parent, child))
}

/// 一次 `recvmsg` 原子拿到的完整 hello（SOCK_SEQPACKET 保证消息边界）。
struct Hello {
    /// `has_deny` 时 `Some`（seccomp USER_NOTIF listener fd）；bare ping 时为 `None`。
    listener_fd: Option<OwnedFd>,
    /// business 进程在宿主命名空间的 pid（内核经 `SO_PASSCRED` 按接收者 pid-ns 翻译）。
    business_pid: i32,
}

/// 从 socketpair 父端收 hello（设计 §5.1）：`poll ≤2s` 有界等待，一次 `recvmsg`
/// 原子解析 SCM_RIGHTS(listener) + SCM_CREDENTIALS(business 宿主 pid)。
///
/// `POLLHUP` / EOF / poll 超时 → `Err`（由调用方走 R1 错误路径清理已 fork 的子进程）。
fn recv_hello(sock: RawFd) -> std::io::Result<Hello> {
    // ── poll ≤2s 有界等待（D-A4：spawn 有界阻塞，kill_pid 确定性）──
    let mut pollfd = libc::pollfd {
        fd: sock,
        events: libc::POLLIN,
        revents: 0,
    };
    let r = loop {
        // SAFETY: poll(2) 纯 syscall；timeout=2000ms。
        let r = unsafe { libc::poll(&mut pollfd, 1, 2000) };
        if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break r;
    };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if r == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "recv_hello: poll timeout waiting for child hello",
        ));
    }
    if pollfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 && pollfd.revents & libc::POLLIN == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "recv_hello: peer closed before sending hello",
        ));
    }

    // ── recvmsg：1 字节载荷 + cmsg（SCM_RIGHTS + SCM_CREDENTIALS）──
    // 缓冲需同时容纳 SCM_RIGHTS（CMSG_SPACE(4)=24B）+ SCM_CREDENTIALS
    // （CMSG_SPACE(12)=24B）= 48B；64B 足够。
    let mut payload = [0u8; 1];
    let iov = libc::iovec {
        iov_base: payload.as_mut_ptr() as *mut _,
        iov_len: payload.len(),
    };
    let mut cmsg_buf = [MaybeUninit::<u8>::uninit(); 64];

    let mut msghdr = libc::msghdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: &iov as *const _ as *mut _,
        msg_iovlen: 1,
        msg_control: cmsg_buf.as_mut_ptr() as *mut _,
        msg_controllen: cmsg_buf.len(),
        msg_flags: 0,
    };

    // SAFETY：msghdr 完整初始化，cmsg 缓冲区对齐且足够大。
    // MSG_CMSG_CLOEXEC：SCM_RIGHTS 收到的 listener fd 自动带 FD_CLOEXEC。
    // 父进程 worker 不 exec 无碍；ys-seabox 库嵌入会 fork 其他子进程的应用时，
    // 防 worker 持有的 listener fd 经 fork 泄漏到 fork 出的子进程。
    let n = unsafe { libc::recvmsg(sock, &mut msghdr, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if n == 0 {
        // 对端关闭 → 没有 hello。
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "recvmsg returned 0: peer closed without hello",
        ));
    }

    let mut listener_fd: Option<OwnedFd> = None;
    let mut business_pid: Option<i32> = None;

    // SAFETY：recvmsg 已写入 msghdr.msg_controllen；按 cmsg 链遍历。
    // 顺序无关——SCM_RIGHTS 与 SCM_CREDENTIALS 原子到达，一次解析。
    unsafe {
        let mut cmsg_ptr = libc::CMSG_FIRSTHDR(&msghdr);
        while !cmsg_ptr.is_null() {
            let cmsg = &*cmsg_ptr;
            if cmsg.cmsg_level == libc::SOL_SOCKET {
                match cmsg.cmsg_type {
                    SCM_RIGHTS => {
                        let data_ptr = libc::CMSG_DATA(cmsg_ptr) as *const RawFd;
                        let fd = std::ptr::read(data_ptr);
                        // fd >= 0 才有实际 listener（bare ping 传 -1）。
                        if fd >= 0 {
                            // SAFETY: fd 是内核刚打开的 listener 副本，移交给 OwnedFd。
                            listener_fd = Some(OwnedFd::from_raw_fd(fd));
                        }
                    }
                    libc::SCM_CREDENTIALS => {
                        let cred = libc::CMSG_DATA(cmsg_ptr) as *const libc::ucred;
                        business_pid = Some((*cred).pid as i32);
                    }
                    _ => {}
                }
            }
            cmsg_ptr = libc::CMSG_NXTHDR(&msghdr, cmsg_ptr);
        }
    }

    let business_pid = business_pid.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "recv_hello: no SCM_CREDENTIALS in hello (SO_PASSCRED missing?)",
        )
    })?;

    Ok(Hello {
        listener_fd,
        business_pid,
    })
}

/// 父进程 USER_NOTIF worker 的生命周期句柄。
///
/// 通过 [`spawn_user_notif_worker`] 创建。
///
/// worker 线程在子进程退出、listener fd 收到 POLLHUP 后自然退出。
/// [`UserNotifHandle::join`] 等待 worker 线程退出并清理资源；
/// 由 [`LinuxChild`] 的 `Drop` 在 kill + reap 后调用（子死 → POLLHUP → 确定性退出）。
struct UserNotifHandle {
    /// worker 线程句柄。`join()` 取走后置 None 防止重复 join。
    worker: Option<std::thread::JoinHandle<()>>,
}

impl UserNotifHandle {
    /// 等待 worker 线程退出。
    ///
    /// `self` by value：消费 `Option<JoinHandle>`，避免外部误用已
    /// join 的句柄二次 join。
    fn join(mut self) {
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// Spawn worker 线程，负责响应 seccomp USER_NOTIF 通知。
///
/// # 参数
///
/// * `listener` —— seccomp USER_NOTIF listener fd（`recv_hello` 已按值收下，
///   SCM_RIGHTS 送达）。worker 直接在 `poll(listener, -1)` 中等待
///   notification 或 POLLHUP。
/// * `blocked` —— 共享 `(nr, arch)` 状态；worker 把每次拦截的 syscall
///   信息写进去，主线程在 reap 后读。
///
/// worker 栈 256KB（设计 D-A13 资源基线）。子进程退出 → listener fd
/// POLLHUP → worker 自然退出。
fn spawn_user_notif_worker(
    listener: OwnedFd,
    blocked: &Arc<Mutex<Option<(u32, u32)>>>,
) -> std::io::Result<UserNotifHandle> {
    let blocked_for_worker = Arc::clone(blocked);

    let worker = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let listener_fd = listener;

            // 主循环：poll(listener_fd, -1)，等待 notification 或 POLLHUP。
            loop {
                let mut pollfd = libc::pollfd {
                    fd: listener_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY：timeout=-1 表示永久阻塞直到就绪或被信号打断。
                let r = unsafe { libc::poll(&mut pollfd, 1, -1) };
                if r < 0 {
                    break;
                }
                if pollfd.revents == 0 {
                    continue;
                }

                // listener_fd 可读 → 处理一条 notification。
                let mut notif: seccomp::seccomp_notif = unsafe { mem::zeroed() };
                let r = unsafe {
                    libc::ioctl(
                        listener_fd.as_raw_fd(),
                        seccomp::SECCOMP_IOCTL_NOTIF_RECV,
                        &mut notif,
                    )
                };
                if r != 0 {
                    break;
                }

                // 记录 (nr, arch) 到共享变量。
                if let Ok(mut g) = blocked_for_worker.lock() {
                    *g = Some((notif.data.nr as u32, notif.data.arch));
                }

                // 回复 EPERM（不调用 syscall 主体）。
                let resp = seccomp::seccomp_notif_resp {
                    id: notif.id,
                    val: 0,
                    error: libc::EPERM,
                    flags: 0,
                };
                let r = unsafe {
                    libc::ioctl(
                        listener_fd.as_raw_fd(),
                        seccomp::SECCOMP_IOCTL_NOTIF_SEND,
                        &resp,
                    )
                };
                if r != 0 {
                    break;
                }
            }
        })?;

    Ok(UserNotifHandle {
        worker: Some(worker),
    })
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::has_cap_add;
    use super::ns_root_active;
    use super::parse_mount_opts_flags;
    use super::stderr_has_denied_marker;
    use crate::linux::mount;

    /// stderr 判据：英文两条恒定命中；当前生效 locale 的 EACCES/EPERM 译文也命中；无关文案不误报。
    #[test]
    fn stderr_marker_matches_c_and_localized_wording() {
        for text in [
            "touch: cannot touch '/x': Permission denied\n",
            "sh: /x: Operation not permitted\n",
        ] {
            assert!(
                stderr_has_denied_marker(text.as_bytes()),
                "应命中: {text:?}"
            );
        }
        assert!(!stderr_has_denied_marker(b"sh: something went wrong\n"));
        assert!(!stderr_has_denied_marker(b""));

        // 本地化译文：用与实现同源的方式取得当前 locale 的 EACCES 文案再断言（不硬编码中文）。
        let locale = std::env::var("LC_ALL")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var("LC_MESSAGES").ok().filter(|v| !v.is_empty()))
            .or_else(|| std::env::var("LANG").ok().filter(|v| !v.is_empty()));
        if let Some(locale) = locale {
            if let Some(msg) = super::localized_strerror(&locale, libc::EACCES) {
                if msg != "Permission denied" {
                    assert!(
                        stderr_has_denied_marker(format!("touch: {msg}\n").as_bytes()),
                        "本地化译文也必须命中: {msg:?}"
                    );
                }
            }
        }
    }

    /// Bug 1 回归：has_cap_add 只认 cap-add，`--cap-drop`/`--cap-drop ALL` 单独使用
    /// 不应触发自动叠加 userns（D2：cap-drop 无回灌宿主命名空间风险）。
    #[test]
    fn has_cap_add_only_for_add_ops() {
        use crate::config::{CapOp, Capability};
        // 仅 Drop / 空 ops → 不触发 userns。
        assert!(!has_cap_add(&[]));
        assert!(!has_cap_add(&[CapOp::Drop(Capability::CHOWN)]));
        assert!(!has_cap_add(&[CapOp::DropAll]));
        assert!(!has_cap_add(&[
            CapOp::Drop(Capability::CHOWN),
            CapOp::Drop(Capability::NET_RAW),
        ]));
        // 含 Add → 触发。
        assert!(has_cap_add(&[CapOp::Add(Capability::CHOWN)]));
        assert!(has_cap_add(&[CapOp::AddAll]));
        assert!(has_cap_add(&[
            CapOp::Drop(Capability::CHOWN),
            CapOp::Add(Capability::NET_RAW),
        ]));
    }

    /// Bug 3 回归：ns_root 必须按 sandbox uid（`ns.uid.unwrap_or(real_uid)`）判定，
    /// 而不是宿主 euid（`is_root`）。host-root + `--uid <非0>` 时子进程在 userns 内
    /// 是非 root，跨 exec 需 ambient 保留 cap。
    #[test]
    fn ns_root_judged_by_sandbox_uid() {
        // host-root 无 --uid：sandbox_uid = real_uid = 0 → ns-root ✓
        assert!(ns_root_active(true, None, 0));
        // host-root --uid 1000：sandbox_uid = 1000 → 非 ns-root（需 ambient）✓
        assert!(!ns_root_active(true, Some(1000), 0));
        // 非 root --uid 0：sandbox_uid = 0 → ns-root ✓
        assert!(ns_root_active(true, Some(0), 1000));
        // 非 root 无 --uid：sandbox_uid = real_uid（非 0）→ 非 ns-root ✓
        assert!(!ns_root_active(true, None, 1000));
        // 无 userns（effective_user=false）→ 恒非 ns-root。
        assert!(!ns_root_active(false, None, 0));
        assert!(!ns_root_active(false, Some(0), 0));
        assert!(!ns_root_active(false, Some(1000), 1000));
    }

    #[test]
    fn parse_opts_flags_common() {
        let f = parse_mount_opts_flags("rw,nosuid,nodev,relatime");
        assert_ne!(f & mount::MS_NOSUID, 0, "nosuid mapped");
        assert_ne!(f & mount::MS_NODEV, 0, "nodev mapped");
        assert_ne!(f & mount::MS_RELATIME, 0, "relatime mapped");
        assert_eq!(f & mount::MS_RDONLY, 0, "rw not ro");
    }

    #[test]
    fn parse_opts_flags_ro_and_atime() {
        let f = parse_mount_opts_flags("ro,noexec,noatime,nodiratime");
        assert_ne!(f & mount::MS_RDONLY, 0);
        assert_ne!(f & mount::MS_NOEXEC, 0);
        assert_ne!(f & mount::MS_NOATIME, 0);
        assert_ne!(f & mount::MS_NODIRATIME, 0);
    }

    #[test]
    fn parse_opts_flags_unknown_ignored() {
        let f = parse_mount_opts_flags("rw,usrquota,grpquota");
        assert_eq!(f, 0);
    }
}
