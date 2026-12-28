//! 「杀整棵进程树」的共享内核 —— 本 crate 内只有这一份实现。

use std::process::{Command, Stdio};

/// 测试可见：每次杀进程树的执行线程 —— 用来钉住「异步路径真的把 fork 挪出了调用线程」。
#[cfg(test)]
pub(crate) static KILL_THREADS: std::sync::Mutex<Vec<std::thread::ThreadId>> =
    std::sync::Mutex::new(Vec::new());

/// 尽力终止 `pid` 及其子孙：unix 杀整组（`pid` 是新会话组长），Windows 用 `taskkill /T`；**必须在 `wait()` 收尸之前调用**（收尸后 pid 可被复用）。
#[cfg(unix)]
pub(crate) fn kill_group(pid: u32) {
    record_thread();
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(format!("kill -9 -{pid}"));
    let _ = quiet(cmd);
}

#[cfg(windows)]
pub(crate) fn kill_group(pid: u32) {
    record_thread();
    let mut cmd = Command::new("taskkill");
    cmd.args(["/T", "/F", "/PID", &pid.to_string()]);
    let _ = quiet(cmd);
}

/// 其它平台没有可用的进程树终止手段（调用方本来就只在 unix / Windows 上走这条路）。
#[cfg(not(any(unix, windows)))]
pub(crate) fn kill_group(_pid: u32) {}

/// [`kill_group`] 的异步外壳：同一份内核，把同步等待挪进阻塞线程池。
pub(crate) async fn kill_group_async(pid: u32) {
    let _ = tokio::task::spawn_blocking(move || kill_group(pid)).await;
}

/// 杀掉一棵进程树不需要看到它的输出。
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
