//! `--help` 的子进程端到端：三种触发形态 exit 0 / stdout 非空且逐字节一致 / stderr 为空 / 无凭证可跑，以及「不该打印帮助」的两条回归护栏。

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// 子进程退出上限：help 是秒级纯打印，但 T6 / T7 走正常启动路径（扫工具 / 提示词 / 校验 worktree 名），故取 60s。
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

/// 子进程的 debug 档：`Off` 写 `[logging].debug = false`，`Unset` 不写该键（默认开启）。
#[derive(Clone, Copy)]
enum DebugEnv {
    Off,
    Unset,
}

/// 三种触发形态 → 子进程 argv（`src/main.rs::parse_args` 的**首位置**判定）。
const TRIGGERS: [(&str, &[&str]); 3] = [
    ("--help", &["--help"]),
    ("-h", &["-h"]),
    ("help", &["help"]),
];

/// 「确实打印了帮助」的特征串，每一条都只出现在 help 文案里。
const HELP_MARKERS: [&str; 4] = [
    "斜杠命令",
    "轻量、组件化的 Agent 运行时",
    "/effort",
    "TUI 斜杠命令",
];

/// 进程内唯一临时目录：原子序号 + `process::id()`（`SystemTime::as_nanos()` 在 macOS 只到微秒级，并行会撞名互删）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_help_cli_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 每个用例一套隔离根：临时 workspace / HOME / 会话目录，`Drop` 时清理。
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

/// 已套好隔离的被测二进制命令（per-child env，不碰父进程）；隔离 HOME 无凭证，否则 T6 / T7 会走真实网络。
fn isolated_command(roots: &Roots) -> Command {
    isolated_command_with_debug(roots, DebugEnv::Off)
}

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

/// 跑一次被测二进制（**套 timeout**）。挂起 → panic（带已捕获输出），而非测试挂死。
fn run_guarded(argv: &[&str], roots: &Roots) -> String {
    let out = run_guarded_output(argv, roots);
    let name = argv.join(" ");
    let (stdout, stderr) = streams(&out);
    assert!(
        out.status.success(),
        "ys-agent {name:?} 应 exit 0\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    stdout
}

/// 跑一次被测二进制（套 timeout），不断言退出码 —— 供 T6 / T7 用（正常启动路径本就不返回 0）。
fn run_guarded_output(argv: &[&str], roots: &Roots) -> Output {
    let mut cmd = isolated_command(roots);
    cmd.args(argv);
    run_guarded_cmd(cmd, argv)
}

fn run_guarded_output_with_debug(argv: &[&str], roots: &Roots, debug_env: DebugEnv) -> Output {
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

/// 命中的帮助特征串列表（空 = 没有打印帮助）。
fn hits_help_markers(text: &str) -> Vec<&'static str> {
    HELP_MARKERS
        .iter()
        .filter(|m| text.contains(**m))
        .copied()
        .collect()
}

fn debug_jsonl_files(dir: &std::path::Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("debug-") && name.ends_with(".jsonl"))
        })
        .collect()
}

/// T3：三种触发形态都 exit 0 + stdout 非空 + stderr 空（输出走 stdout，stderr 一字节不打）。
#[test]
fn three_trigger_shapes_exit_zero_with_stderr_empty() {
    for (name, argv) in TRIGGERS {
        let roots = Roots::new(&format!("t3_{name}"));
        let out = run_guarded_output(argv, &roots);
        let (stdout, stderr) = streams(&out);
        assert!(
            out.status.success(),
            "{name:?} 应 exit 0\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
        );
        assert!(
            !stdout.trim().is_empty(),
            "{name:?} 的 stdout 应非空\n--- stdout ---\n{stdout}"
        );
        assert!(
            stderr.is_empty(),
            "{name:?} 的 stderr 应为空（帮助走 stdout），实际：\n{stderr}"
        );
    }
}

/// T4：三种形态的 stdout 逐字节一致（直接比字节，换行差异会现形）。
#[test]
fn three_trigger_shapes_emit_byte_identical_stdout() {
    let mut captured: Vec<(&'static str, Vec<u8>)> = Vec::new();
    for (name, argv) in TRIGGERS {
        let roots = Roots::new(&format!("t4_{name}"));
        let out = run_guarded_output(argv, &roots);
        assert!(
            out.status.success(),
            "{name:?} 应 exit 0\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        captured.push((name, out.stdout.clone()));
    }
    let ((first, first_bytes), rest) = captured.split_first().expect("TRIGGERS 非空");
    assert!(
        first_bytes.ends_with(b"\n"),
        "{first:?} 的 stdout 应以一个换行结尾"
    );
    assert!(
        !first_bytes.ends_with(b"\r\n"),
        "{first:?} 的 stdout 不得以 CRLF 结尾"
    );
    assert!(
        !first_bytes.ends_with(b"\n\n"),
        "{first:?} 的 stdout 不得以双换行结尾"
    );
    for (name, bytes) in rest {
        assert!(
            bytes.ends_with(b"\n") && !bytes.ends_with(b"\n\n"),
            "{name:?} 的 stdout 应恰以一个换行结尾"
        );
        assert!(
            !bytes.ends_with(b"\r\n"),
            "{name:?} 的 stdout 不得以 CRLF 结尾"
        );
        assert_eq!(
            first_bytes, bytes,
            "{first:?} 与 {name:?} 的 stdout 应逐字节一致（帮助是纯文本常量，无形态差异）"
        );
    }
}

/// help 在 sink 建立前早退：默认 debug 开启时也不得创建任何 debug 文件。
#[test]
fn help_early_exit_creates_no_debug_files_with_default_debug_on() {
    let roots = Roots::new("help_default_debug");
    let out = run_guarded_output_with_debug(&["--help"], &roots, DebugEnv::Unset);
    let (stdout, stderr) = streams(&out);
    assert!(
        out.status.success(),
        "`--help` 应 exit 0\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert!(
        stderr.is_empty(),
        "`--help` 的 stderr 应为空，实际：\n{stderr}"
    );

    let debug_files = debug_jsonl_files(&roots.logs_dir);
    assert!(
        debug_files.is_empty(),
        "help 早退不得建立 debug 文件：{debug_files:?}"
    );
    let home_debug_files = debug_jsonl_files(&roots.home.join(".yushan").join("logs"));
    assert!(
        home_debug_files.is_empty(),
        "help 早退不得绕过 Override 写进 HOME：{home_debug_files:?}"
    );
}

/// T5：无凭证环境下仍 exit 0 —— 早退点在读取 `config.toml` 之前，无凭证也必须打出完整帮助。
#[test]
fn runs_without_any_credentials() {
    let roots = Roots::new("t5");
    let out = run_guarded_output(&["--help"], &roots);
    let (stdout, stderr) = streams(&out);
    assert!(
        out.status.success(),
        "无凭证时 `--help` 仍应 exit 0\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "无凭证时 stdout 应非空\n--- stdout ---\n{stdout}"
    );
    assert!(
        stderr.is_empty(),
        "无凭证时 stderr 应为空（早退在配置读取之前），实际：\n{stderr}"
    );
    assert!(
        hits_help_markers(&stdout).len() == HELP_MARKERS.len(),
        "无凭证时 stdout 应仍是完整帮助（未被凭证缺失的报错顶替），\
         实际只命中 {:?}",
        hits_help_markers(&stdout)
    );
    // 前提自查：注入的命令不带任何有值环境变量，隔离 `config.toml` 也不带凭证。
    let probe = isolated_command(&roots);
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
}

/// T6：`-p --help me` 不得打印帮助 —— `--help` 只在首个参数位置判定模式 flag，跟在 `-p` 之后只是任务文本；不断言退出码。
#[test]
fn print_mode_task_text_named_help_does_not_print_help() {
    let roots = Roots::new("t6");
    let out = run_guarded_output(&["-p", "--help", "me"], &roots);
    let (stdout, stderr) = streams(&out);

    let hits_out = hits_help_markers(&stdout);
    let hits_err = hits_help_markers(&stderr);
    assert!(
        hits_out.is_empty() && hits_err.is_empty(),
        "`-p --help me` 把 `--help` 当任务文本，不得打印帮助文档。\n\
         stdout 命中特征串：{hits_out:?}\n\
         stderr 命中特征串：{hits_err:?}\n\
         --- stdout ---\n{stdout}\n\
         --- stderr ---\n{stderr}"
    );
    // 确保本用例真的走正常启动路径，而不是悄悄 help 早退了。
    assert!(
        !out.status.success(),
        "无凭证下 `-p --help me` 应以非 0 退出（模型未配置）；\
         若它 exit 0，说明 `--help` 被误判成模式 flag 提前早退了。\n\
         --- stdout ---\n{stdout}\n\
         --- stderr ---\n{stderr}"
    );
}

/// T7：`worktree --help` 是子命令级帮助（exit 0 / stdout 帮助 / stderr 为空 / 不读凭证）。
#[test]
fn worktree_subcommand_help() {
    let roots = Roots::new("t7");
    for argv in [
        vec!["worktree", "--help"],
        vec!["wt", "-h"],
        vec!["worktree", "help"],
        vec!["wt", "create", "--help"],
        vec!["worktree", "attach", "-h"],
        vec!["worktree", "list", "help"],
        vec!["worktree", "remove", "--help"],
        vec!["worktree", "create", "feat", "--debug", "--help"],
    ] {
        let out = run_guarded_output(&argv, &roots);
        let (stdout, stderr) = streams(&out);
        assert!(
            out.status.success(),
            "ys-agent {} 应 exit 0\n--- stderr ---\n{stderr}",
            argv.join(" ")
        );
        assert!(
            stderr.trim().is_empty(),
            "ys-agent {} 的 stderr 应为空，实际：\n{stderr}",
            argv.join(" ")
        );
        for needle in [
            "ys-agent worktree ——",
            "create [name]",
            "attach [name]",
            "list",
            "remove <name>",
            "公共 flag：",
            "--config <path>",
        ] {
            assert!(
                stdout.contains(needle),
                "ys-agent {} 的帮助缺 {needle:?}\n--- stdout ---\n{stdout}",
                argv.join(" ")
            );
        }
        assert!(
            hits_help_markers(&stdout).is_empty(),
            "子命令帮助不应打印顶层帮助段，argv = {argv:?}"
        );
    }
}

/// T7b：`init --help` 也是子命令级帮助。
#[test]
fn init_subcommand_help() {
    let roots = Roots::new("t7b");
    for argv in [
        vec!["init", "--help"],
        vec!["init", "-h"],
        vec!["init", "help"],
    ] {
        let out = run_guarded_output(&argv, &roots);
        let (stdout, stderr) = streams(&out);
        assert!(
            out.status.success(),
            "ys-agent {} 应 exit 0\n--- stderr ---\n{stderr}",
            argv.join(" ")
        );
        assert!(stderr.trim().is_empty(), "stderr 应为空，实际：\n{stderr}");
        assert!(
            stdout.contains("ys-agent init ——") && stdout.contains("公共 flag："),
            "init 帮助内容不符：\n{stdout}"
        );
        assert!(
            hits_help_markers(&stdout).is_empty(),
            "init 帮助不应打印顶层帮助段"
        );
    }
    assert!(
        !roots.home.join(".yushan").join("config.toml").exists()
            || std::fs::read_to_string(roots.home.join(".yushan").join("config.toml"))
                .unwrap()
                .contains("[paths]"),
        "init --help 不应写出 init 模板"
    );
}

/// T8：输出内容的关键锚点（用法 / flag / worktree 动词 / 配置段 / 斜杠命令）—— 文案是手写常量，删改任何一段都会变红。
#[test]
fn help_output_contains_the_documented_anchors() {
    let roots = Roots::new("t8");
    let stdout = run_guarded(&["--help"], &roots);

    // 三种触发形态的字样 + 用法段
    for needle in [
        "--help",
        "-h",
        "help",
        "用法：",
        "公共 flag：",
        "配置：",
        "TUI 斜杠命令：",
    ] {
        assert!(
            stdout.contains(needle),
            "帮助应包含 {needle:?}\n--- stdout ---\n{stdout}"
        );
    }
    // worktree 的四个动词
    for verb in ["create", "attach", "list", "remove"] {
        assert!(
            stdout.contains(verb),
            "帮助应列出 worktree 动词 {verb:?}\n--- stdout ---\n{stdout}"
        );
    }
    // 公共 flag
    for flag in [
        "--config <path>",
        "--channel <name>",
        "--model <name>",
        "--debug",
        "--no-sandbox",
        "--stats",
        "--resume",
        "--version",
        "init",
    ] {
        assert!(
            stdout.contains(flag),
            "帮助应记录公共 flag {flag:?}\n--- stdout ---\n{stdout}"
        );
    }
    // `--` 终止符：文案里必须有它自己的说明（`--` 本身太短，只能配语义锚点一起查）
    assert!(
        stdout.contains("终止 flag 解析"),
        "帮助应说明 `--` 的作用\n--- stdout ---\n{stdout}"
    );
    // 配置段与配置文件路径
    for needle in [
        "config.toml",
        "[providers.<name>]",
        "[websearch]",
        "[paths]",
        "[logging]",
        "[runtime]",
        "yuanbao_key",
    ] {
        assert!(
            stdout.contains(needle),
            "帮助应记录配置锚点 {needle:?}\n--- stdout ---\n{stdout}"
        );
    }
    assert!(
        !stdout.contains("YUSHAN_"),
        "帮助不得再提已删的 YUSHAN_* 环境变量\n--- stdout ---\n{stdout}"
    );
    // 斜杠命令（取 `src/help.rs` 里实有的那几条）
    for cmd in ["/help", "/status", "/model", "/login"] {
        assert!(
            stdout.contains(cmd),
            "帮助应列出斜杠命令 {cmd:?}\n--- stdout ---\n{stdout}"
        );
    }
}
