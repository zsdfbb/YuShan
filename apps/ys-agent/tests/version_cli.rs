//! `--version` 子进程端到端：exit 0 / stdout 恰一行 `<bin> <version>` / stderr 逐字节为空，且早退在 debug sink 与 runtime 之前（早退后移只体现为日志文件里多出配置诊断行）。

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// 子进程退出上限。`--version` 是**毫秒级纯打印**，60s 只是防挂起的兜底。
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

/// 子进程的 debug 档：`Off` 写 `[logging].debug = false`，`Unset` 不写该键（默认开启）。
#[derive(Clone, Copy)]
enum DebugEnv {
    Off,
    Unset,
}

/// `--version` 输出的固定前缀：`<bin> <version>`，版本来自 `CARGO_PKG_VERSION`。
const VERSION_PREFIX: &str = "ys-agent ";

/// 进程内唯一临时目录：原子序号 + `process::id()`（`SystemTime::as_nanos()` 在 macOS 只到微秒级，并行会撞名互删）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_version_cli_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 每个用例一套隔离根：临时 workspace / HOME / 会话目录 / 日志目录，`Drop` 时清理。
struct Roots {
    workspace: PathBuf,
    home: PathBuf,
    sessions_dir: PathBuf,
    logs_dir: PathBuf,
}

impl Roots {
    fn new(tag: &str) -> Self {
        let roots = Self {
            workspace: unique_dir(&format!("{tag}_ws")),
            home: unique_dir(&format!("{tag}_home")),
            sessions_dir: unique_dir(&format!("{tag}_sessions")),
            logs_dir: unique_dir(&format!("{tag}_logs")),
        };
        // 隔离 HOME 必须真的是空的，否则漏进来的 config.toml 会让「无凭证也能跑」失去意义。
        assert!(
            !roots.home.join(".yushan").join("config.toml").exists(),
            "隔离 HOME 下不应有 config.toml（会破坏「无凭证」前提）：{}",
            roots.home.display()
        );
        roots
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.workspace);
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.sessions_dir);
        let _ = std::fs::remove_dir_all(&self.logs_dir);
    }
}

/// 写隔离 `~/.yushan/config.toml`：`[paths]` 钉死日志 / 会话目录，`Off` 额外写 `[logging].debug = false`。
fn write_config(roots: &Roots, debug_env: DebugEnv) {
    let dir = roots.home.join(".yushan");
    std::fs::create_dir_all(&dir).unwrap();
    let logging = match debug_env {
        DebugEnv::Off => "[logging]\ndebug = false\n",
        DebugEnv::Unset => "",
    };
    let body = format!(
        "[paths]\nlogs = \"{}\"\nsessions = \"{}\"\n\n{logging}",
        roots.logs_dir.display(),
        roots.sessions_dir.display(),
    );
    std::fs::write(dir.join("config.toml"), body).unwrap();
}

/// 已套好隔离的被测二进制命令（per-child env，不碰父进程）。
fn isolated_command_with_debug(roots: &Roots, debug_env: DebugEnv) -> Command {
    write_config(roots, debug_env);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ys-agent"));
    cmd.current_dir(&roots.workspace)
        .env("HOME", &roots.home)
        .env_remove("USERPROFILE")
        .env_remove("OPENAI_API_BASE")
        .env_remove("OPENAI_API_KEY");
    cmd
}

/// 跑一次被测二进制（**套 timeout**），不做退出码断言。
fn run_guarded_output(argv: &[&str], roots: &Roots, debug_env: DebugEnv) -> Output {
    let mut cmd = isolated_command_with_debug(roots, debug_env);
    cmd.args(argv);
    run_guarded_cmd(cmd, argv)
}

fn run_guarded_cmd(mut cmd: Command, argv: &[&str]) -> Output {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });
    match rx.recv_timeout(CHILD_TIMEOUT) {
        Ok(out) => out.expect("spawn ys-agent"),
        Err(_) => panic!(
            "ys-agent {argv:?} 在 {CHILD_TIMEOUT:?} 内未退出 = 挂起\
             （必须表现为失败，而非测试挂死）"
        ),
    }
}

/// stderr / stdout 的 lossy 解码（子进程输出可能含非 UTF-8，绝不 panic）。
fn streams(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// 列出目录下的全部条目名（含子目录名）：早退后移时留下的是 `yushan.log`，只查 debug 文件会放过它。
fn all_entries(dir: &std::path::Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .collect()
}

/// T1：`--version` ⇒ exit 0 + stdout 一行 `<bin> <version>` + stderr 逐字节为空（直接比字节，不做解码后 trim）。
#[test]
fn version_exits_zero_with_exact_stdout_and_empty_stderr() {
    let roots = Roots::new("t1");
    let out = run_guarded_output(&["--version"], &roots, DebugEnv::Off);
    let (stdout, stderr) = streams(&out);

    assert!(
        out.status.success(),
        "`--version` 应 exit 0\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert!(
        stderr.is_empty(),
        "`--version` 的 stderr 应逐字节为空，实际：\n{stderr}"
    );
    assert!(!out.stdout.is_empty(), "`--version` 的 stdout 应非空");

    let text = stdout.strip_suffix('\n').unwrap_or_else(|| {
        panic!("`--version` 的 stdout 应以恰好一个换行结尾：{stdout:?}");
    });
    assert!(
        !text.ends_with('\n'),
        "`--version` 的 stdout 应恰好一行（不得有双换行）：{stdout:?}"
    );
    assert!(
        !text.ends_with('\r'),
        "`--version` 的 stdout 不得以 CRLF 结尾：{stdout:?}"
    );
    assert_eq!(
        text,
        format!("{VERSION_PREFIX}{}", env!("CARGO_PKG_VERSION")),
        "`--version` 应打印 `<bin> <version>`"
    );
}

/// T2：默认 debug 开启时 `--version` 早退不得在日志目录留任何条目 —— 早退后移的唯一可观测信号是配置诊断落的 `yushan.log`。
#[test]
fn version_early_exit_creates_no_debug_files_with_default_debug_on() {
    let roots = Roots::new("t2");
    let mut cmd = isolated_command_with_debug(&roots, DebugEnv::Unset);
    // 写一份含非法 `reasoning_effort` 的 config.toml：若早退后移，它会落一条诊断。
    let dir = roots.home.join(".yushan");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "reasoning_effort = \"bogus\"\n\n[paths]\nlogs = \"{}\"\nsessions = \"{}\"\n",
            roots.logs_dir.display(),
            roots.sessions_dir.display(),
        ),
    )
    .unwrap();
    cmd.arg("--version");
    let out = run_guarded_cmd(cmd, &["--version"]);
    let (stdout, stderr) = streams(&out);
    assert!(
        out.status.success(),
        "`--version` 应 exit 0\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert!(
        stderr.is_empty(),
        "`--version` 的 stderr 应为空，实际：\n{stderr}"
    );

    let entries = all_entries(&roots.logs_dir);
    assert!(
        entries.is_empty(),
        "`--version` 早退不得在日志目录下留下任何条目（含 yushan.log）：{entries:?}"
    );
    let home_entries = all_entries(&roots.home.join(".yushan").join("logs"));
    assert!(
        home_entries.is_empty(),
        "`--version` 早退不得绕过 Override 写进 HOME：{home_entries:?}"
    );
}

/// T1b：无凭证环境下仍 exit 0 —— 早退发生在 `ensure_configured` 之前（凭证报错出自后者）。
#[test]
fn version_runs_without_any_credentials() {
    let roots = Roots::new("t1b");
    // 前提自查：注入的命令不带任何有值 `YUSHAN_*`，隔离 config.toml 也不带凭证。
    let probe = isolated_command_with_debug(&roots, DebugEnv::Off);
    assert!(
        !probe.get_envs().any(|(k, v)| {
            v.is_some() && k.to_str().is_some_and(|k| k.starts_with("YUSHAN_"))
        }),
        "前提自查：注入的命令不得带值携带 YUSHAN_* 环境变量"
    );
    let config = std::fs::read_to_string(roots.home.join(".yushan").join("config.toml")).unwrap();
    assert!(
        !config.contains("[providers"),
        "前提自查：隔离 config.toml 不得带凭证：\n{config}"
    );

    let out = run_guarded_output(&["--version"], &roots, DebugEnv::Off);
    let (stdout, stderr) = streams(&out);
    assert!(
        out.status.success(),
        "无凭证时 `--version` 仍应 exit 0\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert!(
        stdout.starts_with(VERSION_PREFIX),
        "无凭证时 stdout 应仍是版本行（未被凭证缺失的报错顶替），实际：\n{stdout}"
    );
    assert!(
        stderr.is_empty(),
        "无凭证时 stderr 应为空（早退在配置读取之前），实际：\n{stderr}"
    );
}
