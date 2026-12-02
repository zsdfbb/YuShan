//! `/shell` 执行器：独立进程组、整组超时、原样回传 stdout+stderr。

use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;
use unicode_segmentation::UnicodeSegmentation;

use crate::config::MAX_GRAPHEMES;

pub const SHELL_TIMEOUT: Duration = Duration::from_secs(30);

/// 单条流最多保留的字节数；`yes` 这类命令在超时前就能写满内存。
const MAX_CAPTURE_BYTES: usize = 256 * 1024;

const REPLY_EMPTY: &str = "（无输出）";
const REPLY_USAGE: &str = "用法：/shell <命令>";
const REPLY_TRUNCATED: &str = "（已截断，仅保留最后";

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
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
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

    let (status, timed_out) = match tokio::time::timeout(limit, child.wait()).await {
        Ok(Ok(status)) => (Some(status), false),
        Ok(Err(err)) => return format!("等待进程失败：{err}"),
        Err(_) => {
            kill_group(group);
            match child.wait().await {
                Ok(status) => (Some(status), true),
                Err(err) => return format!("终止进程失败：{err}"),
            }
        }
    };
    // leader 退出不代表组空了：`cmd &` 的残留会握着管道让 drain 等下去。
    kill_group(group);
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

/// 子进程自成一个进程组（`process_group(0)`），负号即整组。
fn kill_group(group: i32) {
    if group <= 0 {
        return;
    }
    // SAFETY: 只传信号与进程组号，无内存访问。
    unsafe {
        libc::kill(-group, libc::SIGKILL);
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
    outbound_safe(&reply)
}

fn exit_note(status: Option<&ExitStatus>) -> Option<String> {
    let status = status?;
    if status.success() {
        return None;
    }
    match status.code() {
        Some(code) => Some(format!("（退出码 {code}）")),
        None => Some(format!("（被信号 {} 终止）", status.signal().unwrap_or(0))),
    }
}

/// 留尾部而非头部：报错与结论都在最后；标注本身也占额度，不能溢出到第二段。
fn clip_tail(text: &str, max: usize) -> String {
    let graphemes: Vec<&str> = text.graphemes(true).collect();
    if graphemes.len() <= max {
        return text.to_string();
    }
    let mut budget = max;
    loop {
        let tail: String = graphemes[graphemes.len() - budget..].concat();
        let notice = format!("{REPLY_TRUNCATED} {} 字节）\n", tail.len());
        let total = notice.graphemes(true).count() + budget;
        if total <= max || budget <= 1 {
            return format!("{notice}{tail}");
        }
        budget = budget.saturating_sub(total - max).max(1);
    }
}

/// `deliver` 会做 markdown 降级，降级会改写 `[文字](链接)` 甚至删掉 `![图](链接)`；
/// 输出会被降级改动时套一层围栏，围栏内 `degrade_markdown` 原样透传。
fn outbound_safe(reply: &str) -> String {
    if crate::render::degrade_markdown(reply) == reply {
        return reply.to_string();
    }
    format!("```\n{reply}\n```")
}

#[cfg(test)]
mod tests {
    use super::*;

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
            // SAFETY: signal 0 只探测信号可达性，不投递任何信号。
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            assert!(!alive, "超时后 pid {pid} 仍存活，进程组没被杀掉");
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
            // SAFETY: signal 0 只探测信号可达性，不投递任何信号。
            let alive = unsafe { libc::kill(*pid, 0) } == 0;
            assert!(!alive, "超时后 pid {pid} 仍存活（层：{pids:?}）");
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

    #[tokio::test]
    async fn keeps_tail_of_long_output_with_notice() {
        let command = "i=0; while [ $i -lt 3000 ]; do echo \"line-$i\"; i=$((i+1)); done";
        let reply = run_shell(command, "", LIMIT).await;
        assert!(reply.contains(REPLY_TRUNCATED), "缺截断标注：{reply:.80}");
        assert!(reply.contains("line-2999"), "应保留尾部：{reply:.80}");
        assert!(
            reply.graphemes(true).count() <= MAX_GRAPHEMES,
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

    /// 降级会改写链接与图片语法，这类输出必须靠围栏保住原文。
    #[test]
    fn output_is_not_degraded_by_outbound() {
        let plain = "total 8\n-rw-r--r-- 1 zs staff 0 Dec 2 19:34 a.txt\n";
        assert_eq!(outbound_safe(plain), plain, "普通输出不该加围栏");

        let link = "see [doc](http://x/y) here";
        let wrapped = outbound_safe(link);
        assert_eq!(
            crate::render::degrade_markdown(&wrapped),
            wrapped,
            "围栏内仍被降级"
        );
        assert!(wrapped.contains(link), "原文被改写：{wrapped}");
    }
}
