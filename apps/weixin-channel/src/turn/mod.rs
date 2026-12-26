//! 回合执行：spawn agent 子进程、逐行归约 stdout、收尾复判。

pub mod argv;
pub mod reduce;

use std::path::Path;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::config::MAX_TURN_BUFFER_BYTES;
use crate::turn::argv::TurnRequest;
use crate::turn::reduce::Reducer;

#[allow(unused_imports)]
pub use reduce::{TurnOutcome, TurnStop, Usage};

/// stderr 只留尾部这么多字节。
const STDERR_TAIL_BYTES: usize = 4 * 1024;

/// `user → 正在跑的子进程 pid`：`/stop` 靠它寻址，无锁旁路因此不必拿回合锁。
fn pid_table() -> &'static Mutex<std::collections::HashMap<String, u32>> {
    static TABLE: OnceLock<Mutex<std::collections::HashMap<String, u32>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// 登记当前回合的子进程 pid；`None` = 拿不到 pid（子进程已退出）。
pub fn register_turn_pid(user: &str, pid: Option<u32>) {
    let mut table = pid_table().lock().unwrap_or_else(|e| e.into_inner());
    match pid {
        Some(pid) => {
            table.insert(user.to_string(), pid);
        }
        None => {
            table.remove(user);
        }
    }
}

/// 回合收尾必须调，否则 `/stop` 会朝一个可能已被复用的 pid 发信号。
pub fn unregister_turn_pid(user: &str) {
    pid_table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(user);
}

/// 有无活在跑（仅测试与日志用）。
pub fn running_pid(user: &str) -> Option<u32> {
    pid_table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(user)
        .copied()
}

pub struct TurnResult {
    pub outcome: TurnOutcome,
    pub session_id: Option<String>,
    pub bad_lines: u32,
}

/// spawn 子进程，逐行读 stdout 喂 Reducer，同时读 stderr 留尾部 4KB。
#[cfg_attr(any(not(test), not(unix)), allow(dead_code))]
pub async fn run_turn(
    req: &TurnRequest,
    binary: &Path,
    envs: &[(String, String)],
) -> Result<TurnResult, std::io::Error> {
    run_turn_with_timeout(req, binary, envs, None).await
}

/// 同 [`run_turn`]，可注入超时；到点杀子进程并按「无终局事件」判定。
#[cfg_attr(any(not(test), not(unix)), allow(dead_code))]
pub async fn run_turn_with_timeout(
    req: &TurnRequest,
    binary: &Path,
    envs: &[(String, String)],
    limit: Option<Duration>,
) -> Result<TurnResult, std::io::Error> {
    run_turn_with_hook::<fn(Option<u32>)>(req, binary, envs, limit, None).await
}

/// 带 spawn 钩子的版本：`on_spawn` 拿到子进程 pid，供 `/stop` 寻址。
pub async fn run_turn_with_hook<F>(
    req: &TurnRequest,
    binary: &Path,
    envs: &[(String, String)],
    limit: Option<Duration>,
    on_spawn: Option<&F>,
) -> Result<TurnResult, std::io::Error>
where
    F: Fn(Option<u32>) + Send + Sync,
{
    let argv =
        argv::build(req).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut cmd = Command::new(binary);
    cmd.args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    if let Some(dir) = &req.cwd {
        cmd.current_dir(dir);
    }
    // `--model` 已进 argv（[`argv::build`]）；模型不再经环境变量注入子进程。
    let mut child = cmd.spawn()?;
    // 登记 pid 供 `/stop` 寻址；`None` = 不带登记钩子（测试路径）。
    if let Some(on_spawn) = on_spawn {
        on_spawn(child.id());
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("子进程 stdout 不可读"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("子进程 stderr 不可读"))?;

    let stderr_task = tokio::spawn(read_stderr_tail(stderr));
    let mut reducer = Reducer::new();
    let collect = async {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line).await?;
            if read == 0 {
                break;
            }
            if line.len() > MAX_TURN_BUFFER_BYTES {
                line.truncate(MAX_TURN_BUFFER_BYTES);
            }
            reducer.push_line(&String::from_utf8_lossy(&line));
        }
        // 必须 reap：kill_on_drop 只保证清理，退出状态仍得自己收。
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(status)
    };

    let status = match limit {
        None => collect.await?,
        Some(duration) => match tokio::time::timeout(duration, collect).await {
            Ok(status) => status?,
            Err(_) => {
                child.kill().await.ok();
                child.wait().await?;
                let stderr_tail = stderr_task.await.unwrap_or_default();
                let session_id = reducer.session_id().map(str::to_string);
                let bad_lines = reducer.bad_lines();
                return Ok(TurnResult {
                    outcome: reducer.finish(None, &stderr_tail),
                    session_id,
                    bad_lines,
                });
            }
        },
    };
    let stderr_tail = stderr_task.await.unwrap_or_default();
    let session_id = reducer.session_id().map(str::to_string);
    let bad_lines = reducer.bad_lines();
    Ok(TurnResult {
        outcome: reducer.finish(status.code(), &stderr_tail),
        session_id,
        bad_lines,
    })
}

async fn read_stderr_tail(mut stderr: tokio::process::ChildStderr) -> String {
    let mut tail: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > STDERR_TAIL_BYTES {
                    tail.drain(..tail.len() - STDERR_TAIL_BYTES);
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&tail).into_owned();
    text.trim_start_matches('\u{FFFD}').to_string()
}

/// 终止结果：区分「没任务」「已干净退出」「需强杀」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    NoTask,
    Terminated,
    Killed,
}

/// 向该用户的在飞子进程发 SIGTERM，`grace` 内未退出再 SIGKILL。
/// SIGTERM 在本 runtime 内等价于 TUI 的 Esc：ys-agent 收到后只投 `Abort`，轮边界收手、退 75。
pub async fn terminate_turn(user: &str, grace: Duration) -> StopOutcome {
    let Some(pid) = running_pid(user) else {
        return StopOutcome::NoTask;
    };
    if !signal(pid, TERM) {
        return StopOutcome::NoTask;
    }
    if wait_gone(pid, grace).await {
        return StopOutcome::Terminated;
    }
    signal(pid, KILL);
    StopOutcome::Killed
}

#[cfg(unix)]
const TERM: i32 = libc::SIGTERM;
#[cfg(unix)]
const KILL: i32 = libc::SIGKILL;

#[cfg(unix)]
fn signal(pid: u32, sig: i32) -> bool {
    // 负返回值 = 进程已不在（ESRCH 等），按「没有在飞任务」处理。
    unsafe { libc::kill(pid as libc::pid_t, sig) == 0 }
}

#[cfg(windows)]
const TERM: i32 = 15;
#[cfg(windows)]
const KILL: i32 = 9;

/// Windows 没有信号：`TERM` 走 `taskkill`（温和），`KILL` 加 `/F`（强杀）；返回 `false` = 进程已不在。
#[cfg(windows)]
fn signal(pid: u32, sig: i32) -> bool {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new("taskkill");
    if sig == KILL {
        cmd.args(["/F", "/PID", &pid.to_string()]);
    } else {
        cmd.args(["/PID", &pid.to_string()]);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// 其它非 unix 平台：没有可用的进程终止手段。
#[cfg(not(any(unix, windows)))]
const TERM: i32 = 15;
#[cfg(not(any(unix, windows)))]
const KILL: i32 = 9;

#[cfg(not(any(unix, windows)))]
fn signal(_pid: u32, _sig: i32) -> bool {
    false
}

/// 进程是否已消失。`kill(pid, 0)` 只看存在性；已退出但未被 reap 的僵尸也算消失。
#[cfg(unix)]
async fn wait_gone(pid: u32, grace: Duration) -> bool {
    let deadline = std::time::Instant::now() + grace;
    loop {
        if is_gone(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(unix)]
fn is_gone(pid: u32) -> bool {
    // 只有 ESRCH 才是真没了；EPERM 表示进程还在，只是不归我们管。
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if ret != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return true;
    }
    is_zombie(pid)
}

/// 僵尸仍占 pid 但已不执行；读不到不能当已结束（否则会误升级成 SIGKILL）。
#[cfg(target_os = "macos")]
fn is_zombie(pid: u32) -> bool {
    let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdshortinfo as *mut libc::c_void,
            size,
        )
    };
    if n == size {
        return info.pbsi_status == libc::SZOMB;
    }
    // 僵尸没有 task 可查：`proc_pidinfo` 返回 0 + ESRCH，而 `kill(pid,0)` 仍成功。
    n == 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Linux 走 `/proc`：僵尸进程的 stat 第 3 列是 `Z`。
#[cfg(target_os = "linux")]
fn is_zombie(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => matches!(stat.rsplit_once(") "), Some((_, rest)) if rest.starts_with('Z')),
        Err(_) => false,
    }
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn is_zombie(_pid: u32) -> bool {
    false
}

/// Windows：等句柄可信令（进程退出）即算消失；`OpenProcess` 失败按「已不在」处理。
#[cfg(windows)]
async fn wait_gone(pid: u32, grace: Duration) -> bool {
    let deadline = std::time::Instant::now() + grace;
    loop {
        if is_gone(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Windows 的存活探测：`SYNCHRONIZE` 句柄 + 零等待（`WAIT_OBJECT_0` = 已退出）。
#[cfg(windows)]
fn is_gone(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    // SAFETY: 纯 syscall；句柄由本函数在返回前关闭。
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return true;
    }
    // SAFETY: `handle` 刚由 `OpenProcess` 取得且非空；等待 0ms。
    let waited = unsafe { WaitForSingleObject(handle, 0) };
    // SAFETY: 同上，句柄只关一次。
    unsafe { CloseHandle(handle) };
    waited == WAIT_OBJECT_0
}

/// 其它非 unix 平台：无存活探测手段，按「已消失」处理（不阻塞 `terminate_turn`）。
#[cfg(not(any(unix, windows)))]
async fn wait_gone(_pid: u32, _grace: Duration) -> bool {
    true
}

/// 测试用的终止宽限：真实值在 bridge 侧（10s），这里只验证「宽限后升级 SIGKILL」。
#[cfg(all(test, unix))]
const STOP_TEST_GRACE: Duration = Duration::from_millis(300);

// 信号与 `sh` 造夹具的用例只在 unix 上编译，其余助手在 Windows 上会空悬。
#[cfg(test)]
mod tests {
    #![cfg_attr(not(unix), allow(dead_code, unused_imports))]

    use super::*;
    use crate::turn::argv::TurnRequest;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wx-turn-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, body: &str) -> std::path::PathBuf {
        use std::io::Write as _;
        let path = dir.join("fake-agent.sh");
        // 由子进程写并 chmod：本进程全程不持目标文件的写 fd。
        // 否则其他线程同时 fork 时会把那个 fd 继承给新子进程，exec 自己就撞 ETXTBSY。
        let mut child = std::process::Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("起写文件进程");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(body.as_bytes())
            .expect("写脚本");
        assert!(child.wait().expect("等写文件进程").success(), "写脚本失败");
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_turn_reads_lines_and_reaps_child() {
        let dir = tmp_dir("ok");
        let script = write_script(
            &dir,
            "#!/bin/sh\n\
             printf '%s\\n' '{\"id\":\"1796033672_107300000\",\"type\":\"session\"}'\n\
             printf '%s\\n' '{\"source\":\"agent\",\"turn\":1,\"event\":{\"RoundUsage\":{\"purpose\":\"turn\",\"round\":1,\"usage\":{\"input_tokens\":100,\"output_tokens\":2}}}}'\n\
             printf '%s\\n' '{\"source\":\"agent\",\"turn\":1,\"event\":{\"ModelTextDelta\":{\"text\":\"OK\"}}}'\n\
             printf '%s\\n' '{\"source\":\"agent\",\"turn\":1,\"event\":{\"RunFinished\":{\"stop_reason\":\"Completed\",\"usage\":{\"input_tokens\":7,\"output_tokens\":3},\"rounds\":1}}}'\n\
             printf '%s\\n' 'garbage'\n",
        );
        let req = TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: None,
            cwd: None,
            config: None,
            channel: None,
        };
        let result = run_turn(&req, &script, &[]).await.expect("回合跑通");
        assert_eq!(result.session_id.as_deref(), Some("1796033672_107300000"));
        assert_eq!(result.bad_lines, 1);
        assert_eq!(result.outcome.text, "OK");
        assert_eq!(
            result.outcome.usage,
            Usage {
                input_tokens: 7,
                output_tokens: 3
            }
        );
        assert_eq!(result.outcome.stop, TurnStop::Completed);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_turn_reports_startup_failure_on_empty_stdout() {
        let dir = tmp_dir("startup");
        let script = write_script(
            &dir,
            "#!/bin/sh\necho '启动失败：未配置模型' >&2\nexit 1\n",
        );
        let req = TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: None,
            cwd: None,
            config: None,
            channel: None,
        };
        let result = run_turn(&req, &script, &[]).await.expect("回合跑通");
        assert_eq!(
            result.outcome.stop,
            TurnStop::StartupFailed("启动失败：未配置模型".to_string())
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 变异：去掉 `current_dir` ⇒ 子进程看到的 cwd 不是 req.cwd。
    #[cfg(unix)]
    #[tokio::test]
    async fn run_turn_spawns_child_in_requested_cwd() {
        let dir = tmp_dir("cwd");
        let elsewhere = tmp_dir("cwd-target");
        let script = write_script(&dir, "#!/bin/sh\npwd -P >&2\nexit 1\n");
        let req = TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: None,
            cwd: Some(elsewhere.clone()),
            config: None,
            channel: None,
        };
        let result = run_turn(&req, &script, &[]).await.expect("回合跑通");
        let expected = std::fs::canonicalize(&elsewhere).expect("canonicalize");
        assert_eq!(
            result.outcome.stop,
            TurnStop::StartupFailed(expected.display().to_string()),
            "子进程必须在 req.cwd 下启动"
        );

        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&elsewhere).ok();
    }

    /// 登记钩子必须拿到真 pid，且收尾后注销干净（否则 `/stop` 会朝已复用的 pid 发信号）。
    #[cfg(unix)]
    #[tokio::test]
    async fn hook_registers_and_unregisters_pid() {
        let dir = tmp_dir("hook");
        let script = write_script(&dir, "#!/bin/sh\necho done\n");
        let req = TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: None,
            cwd: None,
            config: None,
            channel: None,
        };
        let user = format!("wxid-hook-{}", std::process::id());
        let seen = std::sync::Arc::new(Mutex::new(None));
        let seen2 = std::sync::Arc::clone(&seen);
        let hook = move |pid: Option<u32>| {
            *seen2.lock().unwrap_or_else(|e| e.into_inner()) = pid;
        };
        let result = run_turn_with_hook(&req, &script, &[], None, Some(&hook))
            .await
            .expect("回合跑通");
        let _ = result;
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_some(),
            "钩子应拿到 pid"
        );
        // 本用例只验证钩子传达，注销由 bridge 侧调；此处直接验证两个函数对称。
        register_turn_pid(&user, Some(4242));
        assert_eq!(running_pid(&user), Some(4242));
        unregister_turn_pid(&user);
        assert_eq!(running_pid(&user), None);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// SIGTERM 能停住一个正在跑的回合；无任务时返回 NoTask。
    #[cfg(unix)]
    #[tokio::test]
    async fn terminate_stops_a_running_child() {
        let user = format!("wxid-term-{}", std::process::id());
        assert_eq!(
            terminate_turn(&user, Duration::from_millis(50)).await,
            StopOutcome::NoTask
        );

        let mut child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .spawn()
            .expect("起子进程");
        let pid = child.id().expect("pid");
        register_turn_pid(&user, Some(pid));

        let outcome = terminate_turn(&user, STOP_TEST_GRACE).await;
        assert_eq!(outcome, StopOutcome::Terminated, "SIGTERM 应能停住 sleep");
        let exited = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        assert!(exited.is_ok(), "子进程应在终止后退位");
        unregister_turn_pid(&user);
    }

    /// `kill(pid,0)` 因 EPERM 失败时进程其实还活着：不能当已退出。
    #[cfg(unix)]
    #[test]
    fn is_gone_distinguishes_esrch_from_others() {
        assert!(!is_gone(std::process::id()), "自己肯定还活着");
        assert!(is_gone(4_000_000), "不存在的 pid（ESRCH）应判已退出");
        // pid 1 存在但探测回 EPERM（非 root 运行）：绝不能判成已退出，否则 10s 后误发 SIGKILL。
        if std::env::var("USER").as_deref() != Ok("root") {
            assert!(!is_gone(1), "EPERM 应判为仍在跑");
        }
    }

    /// 忽略 SIGTERM 的进程在宽限后被 SIGKILL —— 早杀会留半写会话文件。
    #[cfg(unix)]
    #[tokio::test]
    async fn terminate_kills_a_child_that_ignores_sigterm() {
        let user = format!("wxid-term2-{}", std::process::id());
        // 必须用纯内建循环：dash 在执行外部命令期间会把 trap 恢复默认，那样测不到「忽略 SIGTERM」。
        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; while :; do :; done"])
            .stdout(Stdio::null())
            .spawn()
            .expect("起子进程");
        let pid = child.id().expect("pid");
        register_turn_pid(&user, Some(pid));
        // 等 `trap` 生效：spawn 返回时 sh 还没跑到那一行，此时发 TERM 会被默认动作杀掉。
        tokio::time::sleep(Duration::from_millis(200)).await;

        let outcome = terminate_turn(&user, Duration::from_millis(300)).await;
        assert_eq!(outcome, StopOutcome::Killed, "宽限后仍活 => SIGKILL");
        let _ = child.wait().await;
        unregister_turn_pid(&user);
    }
}
