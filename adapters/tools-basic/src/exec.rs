//! 搜索后端探测与有界子进程原语：`run_bounded` 持续排空双管道，达上限/中止/超时则杀掉**整个进程组**。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use ys_protocol::BoundarySource;
use ys_tool::ToolError;

use crate::launch::{Exec, SpawnSpec, StdioTarget};

#[cfg(unix)]
use crate::proc_group::kill_group_async;

/// 中止 / 上限轮询间隔 —— 与 `bash.rs::ABORT_POLL_INTERVAL` 一致：中止的感知延迟上界。
const ABORT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 每次轮询睡的时长取它与「距 deadline 剩余时间」的较小值，否则超时感知会晚一个整间隔。
fn poll_nap(deadline: Duration, elapsed: Duration) -> Duration {
    ABORT_POLL_INTERVAL.min(deadline.saturating_sub(elapsed))
}

/// 每次 `read` 的缓冲区大小（同时是 stdout 累积的粒度）。
const STREAM_CHUNK: usize = 8 * 1024;

/// stderr 保留上限：只留前 4 KiB，其余读到即丢但仍读到 EOF（见 [`run_bounded`]）。
pub const STDERR_KEEP: usize = 4 * 1024;

/// `rg` 的候选可执行名。
const RG_NAMES: &[&str] = &["rg"];

/// `fd` 的候选可执行名 —— Debian/Ubuntu 打包成 `fdfind`（与 `fd` 冲突）。
const FD_NAMES: &[&str] = &["fd", "fdfind"];

/// Windows 自带的搜索程序名（`grep` 的 `findstr`、`find` 的 `where`）；只按名查 `PATH`，不猜安装路径。
#[cfg(windows)]
const FINDDTR_NAMES: &[&str] = &["findstr"];
#[cfg(windows)]
const WHERE_NAMES: &[&str] = &["where"];

/// 探测到的搜索后端（值，可注入）；字段为 `None` 表示该后端这一档没有可用的程序。`findstr` / `where` 只在 Windows 上可能有值（其它平台恒为 `None`：POSIX 的 `grep` / `find` 由降级路径直接按名调用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchBackends {
    pub rg: Option<PathBuf>,
    pub fd: Option<PathBuf>,
    /// Windows：`grep` 的最后兜底（`findstr`）。
    pub findstr: Option<PathBuf>,
    /// Windows：`find` 的最后兜底（`where /r`）。
    pub where_exe: Option<PathBuf>,
}

impl SearchBackends {
    /// 按**进程 `PATH`** 探测（生产路径；`toolset` 启动期调用一次）。
    pub fn detect() -> Self {
        Self::detect_from(&std::env::var("PATH").unwrap_or_default())
    }

    /// 按给定 `PATH` 字符串探测（注入式、不读进程 env）：目录顺序即优先级，命中文件+可执行位即返回。
    pub fn detect_from(path: &str) -> Self {
        let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
        Self {
            rg: find_in_path(&dirs, RG_NAMES),
            fd: find_in_path(&dirs, FD_NAMES),
            #[cfg(windows)]
            findstr: find_in_path(&dirs, FINDDTR_NAMES),
            #[cfg(windows)]
            where_exe: find_in_path(&dirs, WHERE_NAMES),
            #[cfg(not(windows))]
            findstr: None,
            #[cfg(not(windows))]
            where_exe: None,
        }
    }

    /// 全部后端皆 `None`（测试 / 强制降级到平台自带的最后一个候选）。
    pub fn posix_only() -> Self {
        Self {
            rg: None,
            fd: None,
            findstr: None,
            where_exe: None,
        }
    }

    /// 缺任一后端时返回一行启动期提示（缺什么 + 「不读 `.gitignore`」的后果）；只产出文案、**不 print**。Windows 上 rg / fd 缺失不算缺陷（`findstr` / `where` 兜底，两者都不读 `.gitignore`）⇒ 只在三档全缺时才提示。
    pub fn degraded_hint(&self) -> Option<String> {
        let mut missing: Vec<&str> = Vec::new();
        if self.rg.is_none() {
            missing.push("rg (ripgrep)");
        }
        if self.fd.is_none() {
            missing.push("fd (fd-find)");
        }
        if missing.is_empty() {
            return None;
        }
        #[cfg(windows)]
        {
            let last_resort = self.findstr.is_some() && self.where_exe.is_some();
            if last_resort {
                return Some(format!(
                    "[yushan] not found on PATH: {} — grep/find fall back to Windows built-ins \
                     (findstr / where) and will NOT honor .gitignore; install ripgrep and fd-find \
                     for better results.",
                    missing.join(", ")
                ));
            }
        }
        Some(format!(
            "[yushan] not found on PATH: {} — grep/find fall back to POSIX tools and will NOT \
             honor .gitignore; install ripgrep and fd-find for better results.",
            missing.join(", ")
        ))
    }
}

/// 在目录序列里找第一个可执行候选（目录顺序优先，其次候选名顺序）；`ocr/engine.rs` 复用本函数。
pub(crate) fn find_in_path(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    for dir in dirs {
        for name in names {
            for cand in candidate_paths(dir, name) {
                if is_executable_file(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// Windows 上可执行文件带后缀（`rg.exe`），`PATH` 上只存本体名 ⇒ 两种都试；其它平台就是本体。
#[cfg(windows)]
fn candidate_paths(dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for ext in ["exe", "cmd", "bat", "com"] {
        out.push(dir.join(format!("{name}.{ext}")));
    }
    out.push(dir.join(name));
    out
}

#[cfg(not(windows))]
fn candidate_paths(dir: &Path, name: &str) -> Vec<PathBuf> {
    vec![dir.join(name)]
}

/// 「是文件且带可执行位」。unix 上看 `mode & 0o111`；非 unix 退化为 `is_file()`。
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// 子进程以何种方式结束 —— **`stop != Eof` 恒表示「是我们杀的」**。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// 正常跑到 EOF（进程自然退出）；此时 `code` 才有意义。
    Eof,
    /// stdout 累积达到 `byte_cap` → 我们杀掉了它（防刷爆内存 / CPU）。
    Cap,
    /// `boundary.is_aborted()` → 我们杀掉了它。
    Aborted,
    /// `boundary.has_pending_steer()` → 我们杀掉了它（让轮边界尽快把插话交给模型）。
    Steered,
    /// 超过 `deadline` → 我们杀掉了它。
    TimedOut,
}

/// 一次有界子进程运行的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bounded {
    /// stdout（`stop == Cap` 时已被截到 `byte_cap`）。
    pub stdout: Vec<u8>,
    /// stderr 的**前 4 KiB**（[`STDERR_KEEP`]），其余已丢弃。
    pub stderr: Vec<u8>,
    /// 退出码（被信号杀死时为 `None`）；**`stop != Eof` 时本字段不承载语义**（那多半是我们杀的）。
    pub code: Option<i32>,
    /// 结束方式（见 [`Stop`]）。
    pub stop: Stop,
}

/// spawn 外部二进制并有界收集输出，达上限/中止/超时则杀掉整个进程组；两个管道必须持续排空到 EOF 否则双向死锁。
pub async fn run_bounded(
    prog: &Path,
    args: &[String],
    cwd: &Path,
    byte_cap: usize,
    deadline: Duration,
    boundary: Option<&dyn BoundarySource>,
    exec: &Exec,
) -> Result<Bounded, ToolError> {
    let program = prog.to_str().ok_or_else(|| {
        ToolError::Execution(format!(
            "程序路径不是合法 UTF-8：{}",
            prog.display()
        ))
    })?;
    let mut child = exec
        .spawn(SpawnSpec {
            program,
            args,
            cwd,
            stdio: StdioTarget::Piped,
        })
        .await?;

    let mut stdout = child.take_stdout().ok_or_else(|| {
        ToolError::Execution(format!("捕获 {} 的 stdout 失败", prog.display()))
    })?;
    let mut stderr = child.take_stderr().ok_or_else(|| {
        ToolError::Execution(format!("捕获 {} 的 stderr 失败", prog.display()))
    })?;

    // ── 排空 stdout：累积到 byte_cap，之后**继续读并丢弃**，只置标志 ──
    let capped = Arc::new(AtomicBool::new(false));
    let capped_out = Arc::clone(&capped);
    let out_task =
        tokio::spawn(async move { collect_stdout(&mut stdout, byte_cap, &capped_out).await });

    // ── 排空 stderr：**只保留前 4 KiB，但必须读到 EOF**（读满就停手 = 子进程卡死） ──
    let err_task = tokio::spawn(async move { collect_stderr(&mut stderr).await });

    // ── 轮询：自然退出 / 达上限 / 被中止 / 超时 ──
    let started = Instant::now();
    let mut code: Option<i32> = None;

    let stop = poll_child(
        &mut child, prog, &capped, boundary, deadline, started, &mut code,
    )
    .await?;

    if stop != Stop::Eof {
        // 是我们杀的：先杀整个进程组（含孙进程），再 `kill()` 兜底、`wait()` 收尸；顺序不可颠倒（收尸后 pid 可被复用）。
        #[cfg(unix)]
        if matches!(child, crate::launch::Child::Plain(_)) {
            let pid = child.id();
            if pid != 0 {
                kill_group_async(pid).await;
            }
        }
        let _ = child.kill();
        if let Ok(status) = child.wait().await {
            code = status.code();
        }
    }

    // 子进程已终止（或被 kill），管道已关闭 → 排空任务必然收束。
    let stdout = out_task.await.unwrap_or_default();
    let stderr = err_task.await.unwrap_or_default();

    Ok(Bounded {
        stdout,
        stderr,
        code,
        stop,
    })
}

/// 排空 stdout：累积到 `byte_cap`，之后继续读并丢弃，只置 `capped` 标志（不提前返回，写入方不会因管道关闭被杀）。
async fn collect_stdout(
    stdout: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
    byte_cap: usize,
    capped: &AtomicBool,
) -> Vec<u8> {
    let mut kept: Vec<u8> = Vec::new();
    let mut buf = [0u8; STREAM_CHUNK];
    loop {
        match stdout.read(&mut buf).await {
            // EOF / 读错误：管道已无内容，任务收束（错误也当作 EOF，保底不挂起）。
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if kept.len() < byte_cap {
                    let take = (byte_cap - kept.len()).min(n);
                    kept.extend_from_slice(&buf[..take]);
                }
                if kept.len() >= byte_cap {
                    capped.store(true, Ordering::Relaxed);
                }
            }
        }
    }
    kept
}

/// 排空 stderr：只保留前 [`STDERR_KEEP`] 字节，但必须读到 EOF。
async fn collect_stderr(stderr: &mut (dyn tokio::io::AsyncRead + Unpin + Send)) -> Vec<u8> {
    let mut kept: Vec<u8> = Vec::new();
    let mut buf = [0u8; STREAM_CHUNK];
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if kept.len() < STDERR_KEEP {
                    let take = (STDERR_KEEP - kept.len()).min(n);
                    kept.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    kept
}

/// 轮询子进程：自然退出 / stdout 达上限 / 被中止 / 超时；`try_wait` 报错时杀进程并上报。
async fn poll_child(
    child: &mut crate::launch::Child,
    prog: &Path,
    capped: &AtomicBool,
    boundary: Option<&dyn BoundarySource>,
    deadline: Duration,
    started: Instant,
    code: &mut Option<i32>,
) -> Result<Stop, ToolError> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // `try_wait` 已收尸，此处拿到的 code 是权威的。
                *code = status.code();
                return Ok(Stop::Eof);
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait().await;
                return Err(ToolError::Execution(format!(
                    "等 {} 结束失败：{e}",
                    prog.display()
                )));
            }
        }

        if capped.load(Ordering::Relaxed) {
            return Ok(Stop::Cap);
        }
        if boundary.is_some_and(|b| b.is_aborted()) {
            return Ok(Stop::Aborted);
        }
        if boundary.is_some_and(|b| b.has_pending_steer()) {
            return Ok(Stop::Steered);
        }
        if started.elapsed() >= deadline {
            return Ok(Stop::TimedOut);
        }

        // 按剩余时间收敛，避免超时被轮询间隔拉长
        let nap = poll_nap(deadline, started.elapsed());
        tokio::time::sleep(nap).await;
    }
}

/// 这些用例靠 POSIX shell（`sh` / `fake_bin` 脚本）造夹具，故只在 unix 上编译。
#[cfg(test)]
mod tests {
    #![cfg(unix)]

    use super::*;
    use ys_protocol::{Boundary, QueueBoundarySource};

    /// 临时目录名含进程内原子序号 + `process::id()`（`as_nanos()` 在 macOS 只到微秒级，会撞名）。
    fn test_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "agent_tools_basic_exec_test_{tag}_{}_{seq}",
            std::process::id()
        ))
    }

    /// 调用 [`run_bounded`] 并把整次等待套进 `tokio::time::timeout`：死锁形态是一直不返回，外套后挂起即 panic 变红。
    async fn run_guarded(
        prog: &str,
        args: &[&str],
        cwd: &Path,
        byte_cap: usize,
        deadline: Duration,
        boundary: Option<&dyn BoundarySource>,
        guard: Duration,
    ) -> (Result<Bounded, ToolError>, Duration) {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let started = Instant::now();
        let result = tokio::time::timeout(
            guard,
            run_bounded(
                Path::new(prog),
                &args,
                cwd,
                byte_cap,
                deadline,
                boundary,
                &Exec::unsandboxed(),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            panic!("run_bounded 在 {guard:?} 内未返回 = 挂起（双管道死锁必须表现为失败）")
        });
        (result, started.elapsed())
    }

    // ── ① N4 四态 ────────────────────────────────────────────────────────

    /// `Eof`：自然退出 → 收集输出、退出码为 `Some(0)`。
    #[tokio::test]
    async fn test_run_bounded_eof_collects_output() {
        let dir = test_dir("eof");
        std::fs::create_dir_all(&dir).unwrap();

        let (result, _) = run_guarded(
            "sh",
            &["-c", "printf hello"],
            &dir,
            1024 * 1024,
            Duration::from_secs(5),
            None,
            Duration::from_secs(10),
        )
        .await;

        let b = result.expect("正常退出必须是 Ok");
        assert_eq!(b.stop, Stop::Eof);
        assert_eq!(b.stdout, b"hello");
        assert_eq!(b.code, Some(0), "自然退出时退出码才有语义");
        assert!(b.stderr.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 子进程不得继承 agent 的 stdin；用「重新执行本测试二进制 + 永不关闭的管道」稳定复现。
    #[test]
    fn run_bounded_does_not_inherit_agent_stdin() {
        const INNER: &str = "YS_RUN_BOUNDED_STDIN_INNER";
        const MARKER: &str = "YS_RUN_BOUNDED_STDIN_MARKER";

        if std::env::var_os(INNER).is_some() {
            // 内层：留下 marker，防「过滤器没命中、0 个测试也退出 0」的假绿。
            if let Some(marker) = std::env::var_os(MARKER) {
                std::fs::write(marker, b"ran").expect("写 marker");
            }

            let rt = tokio::runtime::Runtime::new().expect("建 tokio runtime");
            rt.block_on(async {
                let dir = test_dir("stdin_null");
                std::fs::create_dir_all(&dir).unwrap();
                let args = vec!["-c".to_string(), "cat".to_string()];

                let started = Instant::now();
                let result = tokio::time::timeout(
                    Duration::from_secs(10),
                    run_bounded(
                        Path::new("sh"),
                        &args,
                        &dir,
                        1024 * 1024,
                        Duration::from_secs(2),
                        None,
                        &Exec::unsandboxed(),
                    ),
                )
                .await
                .expect("run_bounded 不应挂起（2s deadline 应有界）");
                let elapsed = started.elapsed();

                let b = result.expect("读 stdin 的命令必须正常返回，不是 ToolError");
                assert_eq!(
                    b.stop,
                    Stop::Eof,
                    "必须读到 EOF 正常退出，而不是被 deadline 杀掉"
                );
                assert_eq!(b.code, Some(0), "cat 应正常退出");
                assert!(b.stdout.is_empty(), "没有输入 ⇒ 输出为空");
                assert!(
                    elapsed < Duration::from_secs(1),
                    "应远小于 2s deadline；实际 {elapsed:?}（说明 stdin 未被接成 null）"
                );

                let _ = std::fs::remove_dir_all(&dir);
            });
            return;
        }

        // 外层：起一根永不关闭的管道作为内层测试进程的 stdin。
        let exe = std::env::current_exe().expect("取当前测试二进制");
        let marker = test_dir("stdin_null_marker").join("ran");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        let mut child = std::process::Command::new(exe)
            .arg("--exact")
            .arg("exec::tests::run_bounded_does_not_inherit_agent_stdin")
            .env(INNER, "1")
            .env(MARKER, &marker)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("重新执行测试二进制");
        // 把写端从 `Child` 里取出来自己持有：`Child::wait` 会 drop stdin，那样管道就 EOF 了。
        let stdin = child.stdin.take().expect("stdin 已 piped");
        let status = child.wait().expect("等内层测试退出");
        drop(stdin);

        assert!(
            marker.exists(),
            "内层用例没有被执行（过滤器未命中）—— 无法证明 stdin 契约"
        );
        assert!(
            status.success(),
            "内层用例失败（{status:?}）：子进程很可能继承了永不 EOF 的 stdin"
        );
        let _ = std::fs::remove_dir_all(marker.parent().unwrap());
    }

    /// `Eof`（非零退码）：**退出码 3 不是 `Err`** —— 原样 `Ok`，由调用方按退出码语义判定。
    #[tokio::test]
    async fn test_run_bounded_nonzero_exit_is_ok_not_err() {
        let dir = test_dir("nonzero");
        std::fs::create_dir_all(&dir).unwrap();

        let (result, _) = run_guarded(
            "sh",
            &["-c", "exit 3"],
            &dir,
            1024 * 1024,
            Duration::from_secs(5),
            None,
            Duration::from_secs(10),
        )
        .await;

        let b = result.expect("非零退出码不得是 Err");
        assert_eq!(b.stop, Stop::Eof);
        assert_eq!(b.code, Some(3));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Cap`：达 `byte_cap` 即被杀，且杀时进程仍存活（`head -c` 写满后 `exec sleep`，刻意不用 `yes`）。
    #[tokio::test]
    async fn test_run_bounded_cap_kills_writer_at_byte_cap() {
        let dir = test_dir("cap");
        std::fs::create_dir_all(&dir).unwrap();
        let byte_cap = 100_000;

        let (result, elapsed) = run_guarded(
            "sh",
            &["-c", "head -c 500000 /dev/zero; exec sleep 30"],
            &dir,
            byte_cap,
            Duration::from_secs(10),
            None,
            Duration::from_secs(15),
        )
        .await;

        let b = result.expect("达上限不是错误（是我们杀的）");
        assert_eq!(b.stop, Stop::Cap);
        assert_eq!(b.stdout.len(), byte_cap, "stdout 应恰好截到 byte_cap");
        #[cfg(unix)]
        assert_eq!(b.code, None, "被 SIGKILL 杀死时退出码为 None");
        assert!(
            elapsed < Duration::from_secs(5),
            "确认即杀，实际 {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `TimedOut`：返回耗时贴近 deadline；上界不能取太紧，否则并行跑测试时定时器调度延迟会制造假失败。
    #[tokio::test]
    async fn test_run_bounded_timeout_converges_to_small_deadline() {
        let dir = test_dir("timeout");
        std::fs::create_dir_all(&dir).unwrap();
        let deadline = Duration::from_millis(120);

        let (result, elapsed) = run_guarded(
            // 直接跑 `sleep`（经 PATH 解析），不经 `sh -c`：孙进程会让 deadline 失去硬上界语义。
            "sleep",
            &["30"],
            &dir,
            1024 * 1024,
            deadline,
            None,
            Duration::from_secs(10),
        )
        .await;

        let b = result.expect("超时不是错误（是我们杀的）");
        assert_eq!(b.stop, Stop::TimedOut);
        #[cfg(unix)]
        assert_eq!(b.code, None, "被杀死时退出码为 None");
        assert!(
            elapsed >= deadline,
            "不得早于 deadline 收场，实际 {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(400),
            "超时必须按剩余时间收敛到 deadline（{deadline:?}）；实际 {elapsed:?} —— \
             若远大于 deadline 说明收敛被轮询间隔拉长"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Aborted`：运行期间投递 `Boundary::Abort` → 被杀，不等 30 秒。
    #[tokio::test]
    async fn test_run_bounded_abort_mid_run_returns_aborted() {
        let dir = test_dir("abort");
        std::fs::create_dir_all(&dir).unwrap();

        let boundary = Arc::new(QueueBoundarySource::new());
        let producer = Arc::clone(&boundary);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            producer.push(Boundary::Abort);
        });
        let src: &dyn BoundarySource = &*boundary;

        let (result, elapsed) = run_guarded(
            "sleep",
            &["30"],
            &dir,
            1024 * 1024,
            Duration::from_secs(10),
            Some(src),
            Duration::from_secs(15),
        )
        .await;

        let b = result.expect("被中止不是错误（是我们杀的）");
        assert_eq!(b.stop, Stop::Aborted);
        #[cfg(unix)]
        assert_eq!(b.code, None, "被杀死时退出码为 None");
        assert!(
            elapsed < Duration::from_secs(5),
            "中止应在 200ms 后的下一次轮询内收场，实际 {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 运行期间用户插话 ⇒ 子进程被杀（`Stop::Steered`），且插话未被消费（仍排着等 `BasicLoop` 在轮边界 `take`）。
    #[tokio::test]
    async fn test_run_bounded_steer_mid_run_stops_it() {
        let dir = test_dir("steer");
        std::fs::create_dir_all(&dir).unwrap();

        let boundary = Arc::new(QueueBoundarySource::new());
        let steer = Boundary::Steer(ys_core::Message {
            role: ys_core::Role::User,
            content: vec![ys_core::ContentBlock::Text {
                text: "先别搜了".into(),
            }],
        });
        let producer = Arc::clone(&boundary);
        let steer_for_task = steer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            producer.push(steer_for_task);
        });
        let src: &dyn BoundarySource = &*boundary;

        let (result, elapsed) = run_guarded(
            "sh",
            &["-c", "printf started; sleep 30"],
            &dir,
            1024 * 1024,
            Duration::from_secs(10),
            Some(src),
            Duration::from_secs(15),
        )
        .await;

        let b = result.expect("被插话打断不是错误（是我们杀的）");
        assert_eq!(b.stop, Stop::Steered, "插话 ⇒ 杀子进程");
        assert_eq!(b.stdout, b"started", "已捕获的输出照旧交还");
        assert!(
            elapsed < Duration::from_secs(5),
            "插话应在 200ms 后的下一次轮询内收场，实际 {elapsed:?}"
        );
        assert_eq!(boundary.len(), 1, "工具不得消费用户的插话");
        assert_eq!(boundary.take(), Some(steer), "插话原样留在队列里");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Abort` 优先于 `Steer`：同时入队时走 `Stop::Aborted`。
    #[tokio::test]
    async fn test_run_bounded_abort_wins_over_steer() {
        let dir = test_dir("abort-steer");
        std::fs::create_dir_all(&dir).unwrap();

        let boundary = Arc::new(QueueBoundarySource::new());
        let producer = Arc::clone(&boundary);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            producer.push(Boundary::Steer(ys_core::Message {
                role: ys_core::Role::User,
                content: vec![ys_core::ContentBlock::Text {
                    text: "插一句".into(),
                }],
            }));
            producer.push(Boundary::Abort);
        });
        let src: &dyn BoundarySource = &*boundary;

        let (result, _elapsed) = run_guarded(
            "sleep",
            &["30"],
            &dir,
            1024 * 1024,
            Duration::from_secs(10),
            Some(src),
            Duration::from_secs(15),
        )
        .await;

        let b = result.expect("中止不是错误（是我们杀的）");
        assert_eq!(b.stop, Stop::Aborted, "Abort 优先于 Steer");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只推 `Compact` ⇒ 不打断：`Compact` 仍等工具跑完（ADR-0064 的边界保持）。
    #[tokio::test]
    async fn test_run_bounded_compact_does_not_stop_it() {
        let dir = test_dir("compact");
        std::fs::create_dir_all(&dir).unwrap();

        let boundary = Arc::new(QueueBoundarySource::new());
        let producer = Arc::clone(&boundary);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            producer.push(Boundary::Compact);
        });
        let src: &dyn BoundarySource = &*boundary;

        let (result, _elapsed) = run_guarded(
            "sh",
            &["-c", "printf done"],
            &dir,
            1024 * 1024,
            Duration::from_secs(10),
            Some(src),
            Duration::from_secs(15),
        )
        .await;

        let b = result.expect("拷缩不得杀子进程");
        assert_eq!(b.stop, Stop::Eof, "Compact 不打断工具");
        assert_eq!(b.stdout, b"done", "命令跑到自然结束");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ⑤ 杀的是整个进程组（孙进程不得漏网） ─────────────────────────────

    /// 越限被杀时整个进程组都必须死：`sh -c 'sleep 300 & wait'` 能返回即证孙进程已死（否则排空任务等不到 EOF）。
    #[tokio::test]
    async fn test_run_bounded_kill_reaps_descendants() {
        let dir = test_dir("descendants");
        std::fs::create_dir_all(&dir).unwrap();

        let (result, elapsed) = run_guarded(
            "sh",
            &["-c", "sleep 300 & wait"],
            &dir,
            1024 * 1024,
            Duration::from_millis(150),
            None,
            Duration::from_secs(10),
        )
        .await;

        let b = result.expect("超时不是错误（是我们杀的）");
        assert_eq!(b.stop, Stop::TimedOut);
        assert!(
            elapsed < Duration::from_secs(5),
            "孙进程存活则排空任务等不到 EOF，本函数只能挂到 guard 才返回；实际 {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ② stderr 狂写不挂起（死锁防护的正身） ─────────────────────────────

    /// 子进程往 stderr 狂写 ~4.7MB：必须在超时内正常返回，且只留前 [`STDERR_KEEP`]；循环在 `sh` 自身内跑，不 fork 孙进程。
    #[tokio::test]
    async fn test_run_bounded_stderr_flood_does_not_hang() {
        let dir = test_dir("stderr_flood");
        std::fs::create_dir_all(&dir).unwrap();
        let script = r#"i=0; while [ $i -lt 100000 ]; do \
echo "stderr padding padding padding padding padding" 1>&2; i=$((i+1)); done"#;

        let (result, elapsed) = run_guarded(
            "sh",
            &["-c", script],
            &dir,
            1024 * 1024,
            Duration::from_secs(10),
            None,
            Duration::from_secs(15),
        )
        .await;

        let b = result.expect("正常退出必须是 Ok");
        assert_eq!(
            b.stop,
            Stop::Eof,
            "stderr 不排空则读端不关、管道写满、子进程卡死在 write() 上 → 变 TimedOut"
        );
        assert_eq!(b.stdout.len(), 0, "本命令不写 stdout");
        assert_eq!(b.stderr.len(), STDERR_KEEP, "只保留前 4 KiB，其余丢弃");
        assert_eq!(
            b.code,
            Some(0),
            "子进程必须自然退出；若为 None 说明它被 SIGPIPE 打死（排空任务提前收手关了读端）"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "狂写 stderr 不应拖到 deadline，实际 {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ④ 护栏：越限后「同一 100ms 窗口内自然退出」→ stop 报 Eof ──────────

    /// 钉住事实：子进程越限后在下一次轮询前自然退出时 `stop` 报 `Eof` 而 stdout 已截到 `byte_cap`；故调用方**必须**用 `stdout.len()` 判截断。
    #[tokio::test]
    async fn test_run_bounded_cap_then_immediate_exit_reports_eof_with_capped_stdout() {
        let dir = test_dir("cap_race");
        std::fs::create_dir_all(&dir).unwrap();
        let byte_cap = 100_000;

        let (result, _) = run_guarded(
            "sh",
            &["-c", "head -c 300000 /dev/zero"],
            &dir,
            byte_cap,
            Duration::from_secs(10),
            None,
            Duration::from_secs(15),
        )
        .await;

        let b = result.expect("自然退出必须是 Ok");
        assert_eq!(
            b.stop,
            Stop::Eof,
            "越限后在同一轮询窗口内自然退出 → 先观察到的是 try_wait 的 Eof"
        );
        assert_eq!(b.code, Some(0));
        assert_eq!(
            b.stdout.len(),
            byte_cap,
            "输出仍已被截到 byte_cap —— 所以 T7 必须用 stdout.len() >= byte_cap 判定上限，\
             不能依赖 stop == Cap"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ③ N10 探测（纯路径扫描，不 spawn） ────────────────────────────────

    /// 空目录：两后端皆 `None`，且 `degraded_hint()` 有值（含缺什么）。
    #[cfg(unix)]
    #[test]
    fn test_detect_from_empty_dir_reports_both_missing_with_hint() {
        let dir = test_dir("detect_empty");
        std::fs::create_dir_all(&dir).unwrap();

        let backends = SearchBackends::detect_from(&dir.to_string_lossy());

        assert_eq!(backends.rg, None);
        assert_eq!(backends.fd, None);
        let hint = backends
            .degraded_hint()
            .expect("两后端皆缺 → 必须有降级提示");
        assert!(hint.contains("rg") && hint.contains("fd"), "提示：{hint}");
        assert!(hint.contains("gitignore"), "提示须点明后果：{hint}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_posix_only_has_no_backends_and_hint() {
        let backends = SearchBackends::posix_only();
        assert_eq!(backends.rg, None);
        assert_eq!(backends.fd, None);
        assert!(backends.degraded_hint().is_some());
    }

    /// 含可执行 `rg` → `rg.is_some()`，且探测**不 spawn**（假 `rg` 会 touch 哨兵文件）。
    #[cfg(unix)]
    #[test]
    fn test_detect_from_finds_executable_rg_without_spawning_it() {
        let dir = test_dir("detect_rg");
        std::fs::create_dir_all(&dir).unwrap();
        let sentinel = dir.join("spawned.txt");
        let fake_rg = dir.join("rg");
        std::fs::write(
            &fake_rg,
            format!("#!/bin/sh\ntouch {}\n", sentinel.display()),
        )
        .unwrap();
        set_mode(&fake_rg, 0o755);

        let backends = SearchBackends::detect_from(&dir.to_string_lossy());

        assert_eq!(backends.rg.as_deref(), Some(fake_rg.as_path()));
        assert_eq!(backends.fd, None, "目录里没有 fd/fdfind");
        assert!(
            !sentinel.exists(),
            "探测不得 spawn 目标二进制（哨兵 {} 被创建了）",
            sentinel.display()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 含非可执行 `fdfind` → 不认（`None`）：执行位判断不能简化为 `path.exists()`。
    #[cfg(unix)]
    #[test]
    fn test_detect_from_ignores_non_executable_fdfind() {
        let dir = test_dir("detect_noexec");
        std::fs::create_dir_all(&dir).unwrap();
        let fdfind = dir.join("fdfind");
        std::fs::write(&fdfind, "not executable\n").unwrap();
        set_mode(&fdfind, 0o644);

        let backends = SearchBackends::detect_from(&dir.to_string_lossy());

        assert_eq!(backends.fd, None, "没有可执行位 → 不算找到 fd");
        assert_eq!(backends.rg, None);
        assert!(backends.degraded_hint().is_some(), "两者皆缺 → 有提示");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两后端都命中 → `degraded_hint()` 为 `None`（无提示即无噪声）。
    #[cfg(unix)]
    #[test]
    fn test_detect_from_both_backends_present_yields_no_hint() {
        let dir = test_dir("detect_both");
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["rg", "fd"] {
            let p = dir.join(name);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            set_mode(&p, 0o755);
        }

        let backends = SearchBackends::detect_from(&dir.to_string_lossy());

        assert!(backends.rg.is_some());
        assert!(backends.fd.is_some());
        assert_eq!(backends.degraded_hint(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 设文件权限位（`std::os::unix::fs::PermissionsExt`，不引依赖）。
    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(mode);
        std::fs::set_permissions(path, perms).unwrap();
    }

    // ── `poll_nap`：收敛规则（确定性，不赌调度） ──

    /// 剩余时间**少于**一个轮询间隔时，必须只睡剩余那么多。
    #[test]
    fn poll_nap_converges_to_remaining_time() {
        let interval = ABORT_POLL_INTERVAL;
        let deadline = Duration::from_millis(120);

        // 已过 100ms，只剩 20ms：必须睡 20ms，而不是整 100ms。
        assert_eq!(
            poll_nap(deadline, Duration::from_millis(100)),
            Duration::from_millis(20),
            "剩余时间可惜时必须收敛到它，否则超时会晚一个整间隔"
        );

        // 剩得比间隔多：睡满间隔（不必提前醒）。
        assert_eq!(poll_nap(deadline, Duration::from_millis(0)), interval);

        // 已过 deadline：睡 0（调用方下一轮就会看到 `elapsed >= deadline` 并退出）。
        assert_eq!(poll_nap(deadline, deadline), Duration::ZERO);
        assert_eq!(
            poll_nap(deadline, Duration::from_millis(500)),
            Duration::ZERO,
            "超过 deadline 后 saturating_sub 必须归零，不能回绕成巨大的睡眠"
        );
    }
}
