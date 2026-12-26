//! `/shell` 执行器：独立进程组、整组超时、原样回传 stdout+stderr。

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;

use crate::config::MAX_GRAPHEMES;
use crate::render::clip_tail;

/// 承载命令的 shell：unix `sh`，Windows `cmd`。
pub const SHELL_PROGRAM: &str = if cfg!(windows) { "cmd" } else { "sh" };

/// 把命令行文本变成 `-c <cmd>` / `/C <cmd>` 两个参数。
pub fn shell_args(command: &str) -> [String; 2] {
    let flag = if cfg!(windows) { "/C" } else { "-c" };
    [flag.to_string(), command.to_string()]
}

pub const SHELL_TIMEOUT: Duration = Duration::from_secs(30);

/// 单条流最多保留的字节数；`yes` 这类命令在超时前就能写满内存。
const MAX_CAPTURE_BYTES: usize = 256 * 1024;

const REPLY_EMPTY: &str = "（无输出）";
const REPLY_USAGE: &str = "用法：/shell <命令>";

/// 空 cwd 落到进程自身目录，与 `/pwd` 的展示一致。
pub fn resolve_cwd(cwd: &str) -> String {
    let cwd = cwd.trim();
    if !cwd.is_empty() {
        return cwd.to_string();
    }
    std::env::current_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default()
}

pub async fn run_shell(command: &str, cwd: &str, limit: Duration) -> String {
    let command = command.trim();
    if command.is_empty() {
        return REPLY_USAGE.to_string();
    }
    let mut cmd = tokio::process::Command::new(SHELL_PROGRAM);
    let [flag, script] = shell_args(command);
    cmd.arg(flag)
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    detach_command(&mut cmd);
    let cwd = resolve_cwd(cwd);
    if !cwd.is_empty() {
        cmd.current_dir(&cwd);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return format!("启动失败：{err}"),
    };
    let group = child.id().unwrap_or(0) as i32;
    let mut out_task = tokio::spawn(drain(child.stdout.take()));
    let mut err_task = tokio::spawn(drain(child.stderr.take()));

    let (status, timed_out) = wait_and_kill_group(&mut child, group, limit).await;
    let (stdout, stderr) = match capture(&mut out_task, &mut err_task, limit).await {
        Some(pair) => pair,
        None => {
            kill_group(group);
            capture(&mut out_task, &mut err_task, Duration::from_millis(500))
                .await
                .unwrap_or_default()
        }
    };
    compose(&stdout, &stderr, status.as_ref(), timed_out, limit)
}

/// 让子进程自成进程组（组杀能覆盖孙进程）：unix 靠 `setsid`；Windows 上没有进程组，杀树靠 `taskkill /T`。
#[cfg(unix)]
fn detach_command(cmd: &mut tokio::process::Command) {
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

#[cfg(windows)]
fn detach_command(cmd: &mut tokio::process::Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// 子进程自成一个会话 + 进程组（`setsid`），负号即整组；Windows 上是杀整棵进程树。
#[cfg(unix)]
fn kill_group(group: i32) {
    if group <= 0 {
        return;
    }
    // SAFETY: 只传信号与进程组号，无内存访问。
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_group(group: i32) {
    if group <= 0 {
        return;
    }
    let _ = std::process::Command::new("taskkill")
        .args(["/T", "/F", "/PID", &group.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// 等 leader 结束，在它**仍占着 pid** 时杀整组，然后才收尸。
///
/// 不能用 `wait()` 等：它返回时 leader 已被回收，pgid 可能被系统复用，
/// 此后的 `kill(-pgid)` 就会误中无关进程。改用 `waitid(WNOWAIT)` ——
/// 它报告子进程已停止但不回收它，僵尸期间 pid 与 pgid 都不会被复用。
///
/// `waitid` 是阻塞系统调用，放 blocking 线程池里跑，避免轮询延迟与 CPU 空转。
/// 超时提前返回时那个任务不取消：`kill_group` 一杀 leader 就会让它自然返回。
///
/// 返回 `(status, timed_out)`；`status` 为 `None` 仅当收尸本身失败。
async fn wait_and_kill_group(
    child: &mut tokio::process::Child,
    group: i32,
    limit: Duration,
) -> (Option<ExitStatus>, bool) {
    #[cfg(unix)]
    {
        let waited = tokio::task::spawn_blocking(move || wait_until_stopped(group));
        let timed_out = tokio::time::timeout(limit, waited).await.is_err();
        // 此刻 leader 必定未被回收（自己退出或是被杀前都是），杀组安全。
        kill_group(group);
        return (child.wait().await.ok(), timed_out);
    }
    // Windows 没有 waitid（不能「只探测不收尸」）：等它退出或到点，到点后按 pid 杀树。
    #[cfg(not(unix))]
    {
        match tokio::time::timeout(limit, child.wait()).await {
            Ok(status) => {
                kill_group(group);
                (status.ok(), false)
            }
            Err(_) => {
                kill_group(group);
                (child.wait().await.ok(), true)
            }
        }
    }
}

/// 阻塞到 leader 停止但**不回收它**；已无可等子进程时直接返回。
#[cfg(unix)]
fn wait_until_stopped(pid: i32) {
    if pid <= 0 {
        return;
    }
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `info` 是零初始化的栈上值；WNOWAIT 下只写不释放子进程。
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 {
            if (unsafe { info.si_pid() }) != 0 {
                return;
            }
            continue;
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        // ECHILD（已被别人收走）等：不再等下去。
        return;
    }
}

async fn capture(
    out: &mut JoinHandle<Vec<u8>>,
    err: &mut JoinHandle<Vec<u8>>,
    limit: Duration,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let joined = tokio::time::timeout(limit, async {
        let (out, err) = tokio::join!(&mut *out, &mut *err);
        (out.unwrap_or_default(), err.unwrap_or_default())
    })
    .await;
    joined.ok()
}

/// 读到 EOF 但只留尾部；读空会让子进程阻塞在管道上。
async fn drain<R: AsyncRead + Unpin>(pipe: Option<R>) -> Vec<u8> {
    let Some(mut pipe) = pipe else {
        return Vec::new();
    };
    let mut keep: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => return keep,
            Ok(n) => {
                keep.extend_from_slice(&chunk[..n]);
                if keep.len() > MAX_CAPTURE_BYTES {
                    let cut = keep.len() - MAX_CAPTURE_BYTES;
                    keep.drain(..cut);
                }
            }
        }
    }
}

fn compose(
    stdout: &[u8],
    stderr: &[u8],
    status: Option<&ExitStatus>,
    timed_out: bool,
    limit: Duration,
) -> String {
    let mut body = String::from_utf8_lossy(stdout).to_string();
    body.push_str(&String::from_utf8_lossy(stderr));
    let body = body.trim_end();
    let mut reply = clip_tail(body, MAX_GRAPHEMES);
    if reply.trim().is_empty() {
        reply = REPLY_EMPTY.to_string();
    }
    if timed_out {
        reply.push_str(&format!("\n（超时 {limit:?}，已终止进程组）"));
    } else if let Some(note) = exit_note(status) {
        reply.push('\n');
        reply.push_str(&note);
    }
    reply
}

fn exit_note(status: Option<&ExitStatus>) -> Option<String> {
    let status = status?;
    if status.success() {
        return None;
    }
    match status.code() {
        Some(code) => Some(format!("（退出码 {code}）")),
        #[cfg(unix)]
        None => {
            use std::os::unix::process::ExitStatusExt;
            Some(format!("（被信号 {} 终止）", status.signal().unwrap_or(0)))
        }
        #[cfg(not(unix))]
        None => Some("（被终止）".to_string()),
    }
}

/// 这些用例靠 POSIX shell（`sh` 脚本）与 `libc::kill` 观测进程，故只在 unix 上编译。
#[cfg(test)]
mod tests {
    #![cfg(unix)]

    use super::*;

    /// 僵尸也算已结束：`kill(pid, 0)` 对已被杀但未被回收的进程仍返回 0。
    fn alive(pid: i32) -> bool {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        !matches!(stat.rsplit_once(") "), Some((_, rest)) if rest.starts_with('Z'))
    }

    /// 信号送达与观测有竞争：轮询到截止，别用一次瞬时读卡结果。
    fn wait_dead(pid: i32) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if !alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    const LIMIT: Duration = Duration::from_secs(10);

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wx-shell-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[tokio::test]
    async fn returns_stdout_verbatim() {
        let reply = run_shell("echo hi", "", LIMIT).await;
        assert!(reply.contains("hi"), "{reply}");
    }

    #[tokio::test]
    async fn keeps_arguments_containing_spaces() {
        let reply = run_shell("echo a b", "", LIMIT).await;
        assert!(reply.contains("a b"), "参数被切碎：{reply}");
    }

    #[tokio::test]
    async fn runs_in_given_cwd() {
        let dir = tmp_dir("cwd");
        std::fs::write(dir.join("marker.txt"), b"x").expect("写标记");
        let reply = run_shell("ls", &dir.to_string_lossy(), LIMIT).await;
        assert!(reply.contains("marker.txt"), "{reply}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 超时必须连整组一起杀：只杀 `sh` 自己，`sleep` 之类的孙进程会继续挂在机器上。
    #[tokio::test]
    async fn timeout_kills_the_whole_group() {
        let dir = tmp_dir("timeout");
        let pid_file = dir.join("pid");
        let command = format!(
            "echo $$ > {p}; sleep 5 & echo $! >> {p}; wait",
            p = pid_file.display()
        );
        let started = std::time::Instant::now();
        let reply = run_shell(&command, "", Duration::from_millis(300)).await;
        assert!(reply.contains("超时"), "{reply}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "超时没生效，用了 {:?}",
            started.elapsed()
        );
        let pids: Vec<i32> = std::fs::read_to_string(&pid_file)
            .expect("脚本应留下 pid")
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect();
        assert_eq!(pids.len(), 2, "应留下 shell 与后台子进程两个 pid：{pids:?}");
        for pid in pids {
            assert!(wait_dead(pid), "超时后 pid {pid} 仍存活，进程组没被杀掉");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 三层嵌套：leader → 子 sh → 孙 sleep。整组杀必须把孙进程也带走。
    #[tokio::test]
    async fn timeout_kills_grandchildren_too() {
        let dir = tmp_dir("grandchild");
        let pid_file = dir.join("pids");
        let script = dir.join("nest.sh");
        std::fs::write(
            &script,
            format!(
                "echo $$ >> {p}\nsh -c 'sleep 5 & echo $! >> {p}; wait' &\necho $! >> {p}\nwait\n",
                p = pid_file.display()
            ),
        )
        .expect("写脚本");
        let command = format!("sh {}", script.display());
        let reply = run_shell(&command, "", Duration::from_millis(400)).await;
        assert!(reply.contains("超时"), "{reply}");
        let pids: Vec<i32> = std::fs::read_to_string(&pid_file)
            .expect("应留下 pid")
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect();
        assert!(pids.len() >= 3, "应留下三层 pid，实得 {pids:?}");
        for pid in &pids {
            assert!(wait_dead(*pid), "超时后 pid {pid} 仍存活（层：{pids:?}）");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 命令正常退出但留了后台进程：这种也得收掉，否则 /shell 会攒孤儿。
    #[tokio::test]
    async fn normal_exit_still_kills_background_children() {
        let dir = tmp_dir("orphan");
        let pid_file = dir.join("pid");
        let command = format!("sleep 5 & echo $! > {}; echo done", pid_file.display());
        let started = std::time::Instant::now();
        let reply = run_shell(&command, "", LIMIT).await;
        assert!(reply.contains("done"), "{reply}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "后台进程拖住了返回，用了 {:?}",
            started.elapsed()
        );
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("应留下 pid")
            .trim()
            .parse()
            .expect("pid 应是整数");
        // 给收尾一点时间
        tokio::time::sleep(Duration::from_millis(200)).await;
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "正常退出后后台 pid {pid} 仍存活");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 收尾 kill 不能吃掉已正常结束命令的输出。
    #[tokio::test]
    async fn normal_command_output_survives_cleanup() {
        let reply = run_shell("echo one; echo two >&2; exit 0", "", LIMIT).await;
        assert!(reply.contains("one"), "stdout 丢了：{reply}");
        assert!(reply.contains("two"), "stderr 丢了：{reply}");
        assert!(!reply.contains("退出码"), "退出码 0 不该附注：{reply}");
    }

    /// `wait_until_stopped` 必须“只探测、不收尸”：它返回后 leader 仍是僵尸，
    /// pid 仍被占用。收尸过早会让 pgid 可被复用，杀组就会误中无关进程。
    #[tokio::test]
    async fn wait_until_stopped_keeps_zombie_unreaped() {
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .process_group(0)
            .spawn()
            .expect("spawn");
        let pid = child.id().expect("pid") as i32;
        tokio::task::spawn_blocking(move || wait_until_stopped(pid))
            .await
            .expect("join");
        // 仍是僵尸：signal 0 成功说明 pid 未被回收
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(alive, "leader 被提前收尸了，pgid 复用窗口重新出现");
        let _ = child.wait().await;
    }

    #[tokio::test]
    async fn keeps_tail_of_long_output_with_notice() {
        use unicode_segmentation::UnicodeSegmentation;
        let command = "i=0; while [ $i -lt 3000 ]; do echo \"line-$i\"; i=$((i+1)); done";
        let reply = run_shell(command, "", LIMIT).await;
        assert!(
            reply.contains(crate::render::REPLY_TRUNCATED),
            "缺截断标注：{reply:.80}"
        );
        assert!(reply.contains("line-2999"), "应保留尾部：{reply:.80}");
        // 额度管正文；标注另算（它本身几十个字素）
        assert!(
            reply.graphemes(true).count() <= MAX_GRAPHEMES + 64,
            "截断后仍越界：{}",
            reply.graphemes(true).count()
        );
    }

    #[tokio::test]
    async fn reports_stderr_and_exit_code() {
        let reply = run_shell("echo e >&2; exit 3", "", LIMIT).await;
        assert!(reply.contains('e'), "缺 stderr：{reply}");
        assert!(reply.contains("退出码 3"), "缺退出码：{reply}");
    }

    #[tokio::test]
    async fn empty_output_says_so() {
        let reply = run_shell("true", "", LIMIT).await;
        assert_eq!(reply, REPLY_EMPTY);
        let blank = run_shell("   ", "", LIMIT).await;
        assert_eq!(blank, REPLY_USAGE);
    }

    /// 输出原样返回，不在本层做任何 markdown 包装。
    #[tokio::test]
    async fn output_is_returned_verbatim() {
        let link = "see [doc](http://x/y) here";
        let reply = run_shell(&format!("echo '{link}'"), "", LIMIT).await;
        assert_eq!(reply, link, "输出被改写：{reply}");
    }
}
