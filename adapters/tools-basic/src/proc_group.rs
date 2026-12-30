//! 「杀整棵进程树」的共享内核 —— 本 crate 内只有这一份实现。

use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::sync::Mutex;
#[cfg(windows)]
use std::process::{Command, Stdio};

/// 杀进程组失败的 errno（Windows 为 `taskkill` 的退出码）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KillError {
    pub(crate) errno: i32,
}

impl KillError {
    /// 与 `std::io::Error::raw_os_error` 对齐的原始错误码。
    #[cfg(test)]
    pub(crate) fn raw_os_error(&self) -> i32 {
        self.errno
    }
}

/// 杀进程组失败次数探针。
static CLEANUP_FAILURES: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(crate) fn cleanup_failures() -> u64 {
    CLEANUP_FAILURES.load(Ordering::Relaxed)
}

/// 探针是进程级全局：并行用例彼此干扰，故测试拍一个下去串行。
#[cfg(test)]
pub(crate) static PROBE_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) static KILL_THREADS: Mutex<Vec<std::thread::ThreadId>> = Mutex::new(Vec::new());

/// errno 的符号名（日志里人能直接认出的那半）；未知值给 `?`。
fn errno_name(errno: i32) -> &'static str {
    match errno {
        #[cfg(unix)]
        e if e == libc::EPERM => "EPERM",
        #[cfg(unix)]
        e if e == libc::ESRCH => "ESRCH",
        #[cfg(unix)]
        e if e == libc::EINVAL => "EINVAL",
        _ => "?",
    }
}

/// 记录一次失败（stderr 结构化日志，本 crate 无日志出口）+ 探针计数。
fn report_failure(pid: u32, errno: i32) -> KillError {
    CLEANUP_FAILURES.fetch_add(1, Ordering::Relaxed);
    eprintln!(
        "kill_group failed: pid={pid} errno={errno} ({})",
        errno_name(errno)
    );
    KillError { errno }
}

/// 尽力终止 `pid` 及其子孙：unix 直接 `killpg`（`pid` 是新会话组长），Windows 用 `taskkill /T`；**必须在 `wait()` 收尸之前调用**（收尸后 pid 可被复用）。
#[cfg(unix)]
pub(crate) fn kill_group(pid: u32) -> Result<(), KillError> {
    record_thread();
    // SAFETY: `killpg` 只向给定进程组发信号；pid 在 wait 前由调用方持有。
    let ret = unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
    if ret == 0 {
        Ok(())
    } else {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        Err(report_failure(pid, errno))
    }
}

#[cfg(windows)]
pub(crate) fn kill_group(pid: u32) -> Result<(), KillError> {
    record_thread();
    let mut cmd = Command::new("taskkill");
    cmd.args(["/T", "/F", "/PID", &pid.to_string()]);
    match quiet(cmd) {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(report_failure(pid, status.code().unwrap_or(-1))),
        Err(e) => Err(report_failure(pid, e.raw_os_error().unwrap_or(-1))),
    }
}

/// 其它平台没有可用的进程树终止手段（调用方本来就只在 unix / Windows 上走这条路）。
#[cfg(not(any(unix, windows)))]
pub(crate) fn kill_group(_pid: u32) -> Result<(), KillError> {
    Ok(())
}

/// [`kill_group`] 的异步外壳：同一份内核，把同步等待挪进阻塞线程池。
pub(crate) async fn kill_group_async(pid: u32) -> Result<(), KillError> {
    match tokio::task::spawn_blocking(move || kill_group(pid)).await {
        Ok(result) => result,
        Err(_) => Err(report_failure(pid, 0)),
    }
}

/// 杀掉一棵进程树不需要看到它的输出。
#[cfg(windows)]
fn quiet(mut cmd: Command) -> std::io::Result<std::process::ExitStatus> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

/// 只有测试需要知道是哪个线程在杀。
#[cfg(test)]
fn record_thread() {
    KILL_THREADS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(std::thread::current().id());
}

#[cfg(not(test))]
fn record_thread() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// 取一个不存在的进程组号：当前无进程、且不会被内核复用。
    fn missing_pgid() -> u32 {
        let pid = std::process::id() + 100_000;
        assert_eq!(unsafe { libc::killpg(pid as i32, 0) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        pid
    }

    #[test]
    fn kill_group_reports_esrch_and_increments_failure_probe() {
        let _guard = PROBE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = cleanup_failures();
        let err = kill_group(missing_pgid()).unwrap_err();
        assert_eq!(err.raw_os_error(), libc::ESRCH);
        assert_eq!(cleanup_failures(), before + 1);
    }

    // 探针是进程级全局：整段持锁是测试隔离要求，`#[tokio::test]` 默认单线程运行时，guard 不跨线程发送。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn kill_group_async_reports_esrch() {
        let _guard = PROBE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = cleanup_failures();
        let err = kill_group_async(missing_pgid()).await.unwrap_err();
        assert_eq!(err.raw_os_error(), libc::ESRCH);
        assert_eq!(cleanup_failures(), before + 1);
    }
}
