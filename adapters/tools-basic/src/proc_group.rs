//! 「杀进程组」的共享内核 —— 本 crate 内只有这一份实现。

#[cfg(unix)]
use std::process::{Command, Stdio};

/// 测试可见：每次杀进程组的执行线程 —— 用来钉住「异步路径真的把 fork 挪出了调用线程」。
#[cfg(test)]
pub(crate) static KILL_THREADS: std::sync::Mutex<Vec<std::thread::ThreadId>> =
    std::sync::Mutex::new(Vec::new());

/// 尽力终止整个进程组；**必须在 `wait()` 收尸之前调用**（leader 被收尸后 pid 可被复用，会误杀无关进程组）。
#[cfg(unix)]
pub(crate) fn kill_group(pid: u32) {
    #[cfg(test)]
    KILL_THREADS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(std::thread::current().id());
    let _ = Command::new("sh")
        .arg("-c")
        .arg(format!("kill -9 -{pid}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// [`kill_group`] 的异步外壳：同一份内核，把同步 `sh` 等待挪进阻塞线程池。
#[cfg(unix)]
pub(crate) async fn kill_group_async(pid: u32) {
    let _ = tokio::task::spawn_blocking(move || kill_group(pid)).await;
}
