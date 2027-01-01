//! `ys-agent session [list]` 的子进程端到端：清单走 stdout（`<id>\t<标题>`，mtime 倒序）、说明走 stderr、
//! 空目录 exit 0、无凭证可跑、未知动词硬失败、帮助可打印、列出的 id 能直接喂给 `--resume`。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// 子进程退出上限。正常路径秒级返回；超时 = 挂起 = panic。
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

/// 进程内唯一临时目录：原子序号 + `process::id()`（并行安全）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_session_list_cli_{tag}_{}_{seq}",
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
        Self {
            workspace: unique_dir(&format!("{tag}_ws")),
            home: unique_dir(&format!("{tag}_home")),
            sessions_dir: unique_dir(&format!("{tag}_sessions")),
            logs_dir: unique_dir(&format!("{tag}_logs")),
        }
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        for dir in [
            &self.workspace,
            &self.home,
            &self.sessions_dir,
            &self.logs_dir,
        ] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// TOML 基本字符串字面量（转义反斜杠与引号）：Windows 路径带反斜杠，直接拼进 `"…"` 里的 `\U` / `\T` 不是合法 TOML 转义（整份配置会被丢弃）。
fn toml_str(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// 写隔离 `~/.yushan/config.toml`：`[paths]` 钉死会话 / 日志目录，**不写任何 provider ⇒ 无凭证**。
fn write_config(roots: &Roots) {
    let dir = roots.home.join(".yushan");
    std::fs::create_dir_all(&dir).unwrap();
    let body = format!(
        "[paths]\nlogs = {}\nsessions = {}\n\n[logging]\ndebug = false\n",
        toml_str(&roots.logs_dir.to_string_lossy()),
        toml_str(&roots.sessions_dir.to_string_lossy()),
    );
    std::fs::write(dir.join("config.toml"), body).unwrap();
}

/// 跑一次被测二进制（套 timeout），不碰父进程 env。
fn run_guarded(argv: &[&str], roots: &Roots) -> Output {
    write_config(roots);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ys-agent"));
    cmd.current_dir(&roots.workspace)
        .env("HOME", &roots.home)
        .env_remove("USERPROFILE")
        .env_remove("OPENAI_API_BASE")
        .env_remove("OPENAI_API_KEY")
        .args(argv);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });
    match rx.recv_timeout(CHILD_TIMEOUT) {
        Ok(out) => out.expect("spawn ys-agent"),
        Err(_) => panic!("ys-agent {argv:?} 在 {CHILD_TIMEOUT:?} 内未退出 = 挂起"),
    }
}

fn streams(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// 落一个会话文件：首行 meta（带标题）+ 一条历史 user 消息，并把 mtime 拨到指定时刻。
fn write_session(dir: &Path, id: &str, title: &str, mtime: SystemTime) -> PathBuf {
    let meta = serde_json::json!({
        "type": "meta",
        "v": 1,
        "title": title,
        "provider": null,
        "model": null,
        "thinking_visible": false,
        "input_tokens": 0,
        "output_tokens": 0,
        "turns": 0,
        "created_at": 0,
    });
    let message = serde_json::json!({
        "role": "User",
        "content": [{ "Text": { "text": "历史消息" } }],
    });
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{id}.jsonl"));
    std::fs::write(&path, format!("{meta}\n{message}\n")).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    path
}

/// stdout 的每行拆成 `(id, 标题)` 两列（制表符分隔，恰两列）。
fn rows(stdout: &str) -> Vec<(String, String)> {
    stdout
        .lines()
        .map(|line| {
            let (id, title) = line
                .split_once('\t')
                .unwrap_or_else(|| panic!("每行必须是 `<id>\\t<标题>` 两列：{line:?}"));
            (id.to_string(), title.to_string())
        })
        .collect()
}

/// N1：多个会话 ⇒ stdout 按 mtime 倒序、每行 `id\t标题`，说明走 stderr 不脏数据流。
#[test]
fn lists_sessions_newest_first_on_stdout() {
    let roots = Roots::new("order");
    let base = SystemTime::now();
    write_session(
        &roots.sessions_dir,
        "2026-01-01-old",
        "旧会话",
        base - Duration::from_secs(300),
    );
    write_session(
        &roots.sessions_dir,
        "2026-01-02-mid",
        "中间那个",
        base - Duration::from_secs(100),
    );
    write_session(&roots.sessions_dir, "2026-01-03-new", "最新的", base);

    let out = run_guarded(&["session", "list"], &roots);
    let (stdout, stderr) = streams(&out);
    assert!(out.status.success(), "应 exit 0\nstderr: {stderr}");
    assert_eq!(
        rows(&stdout),
        vec![
            ("2026-01-03-new".to_string(), "最新的".to_string()),
            ("2026-01-02-mid".to_string(), "中间那个".to_string()),
            ("2026-01-01-old".to_string(), "旧会话".to_string()),
        ],
        "应按 mtime 倒序且只放 id + 标题：\n{stdout}"
    );
    assert!(
        stderr.contains(&roots.sessions_dir.display().to_string()),
        "stderr 应说明会话目录：{stderr}"
    );
    // 动词可省略：裸 `session` 与 `session list` 同一份清单。
    let bare = run_guarded(&["session"], &roots);
    assert_eq!(
        streams(&bare).0,
        stdout,
        "裸 `session` 应与 `session list` 逐字节同输出"
    );
    // 短名 `s` 与长形态逐字等价（裸 / `list` / 带 flag 三种形态）。
    for (short, long) in [
        (&["s"][..], &["session"][..]),
        (&["s", "list"][..], &["session", "list"][..]),
        (&["s", "--help"][..], &["session", "--help"][..]),
        (&["s", "list", "-h"][..], &["session", "list", "--help"][..]),
    ] {
        let a = run_guarded(short, &roots);
        let b = run_guarded(long, &roots);
        assert_eq!(
            streams(&a),
            streams(&b),
            "短名 {short:?} 应与长形态 {long:?} 逐字节同输出"
        );
        assert_eq!(a.status.code(), b.status.code(), "退出码也应一致");
    }
}

/// N2：空目录 ⇒ exit 0、stdout 为空、stderr 有说明（不报错）。
#[test]
fn empty_session_dir_exits_zero_with_empty_stdout() {
    let roots = Roots::new("empty");
    let out = run_guarded(&["session", "list"], &roots);
    let (stdout, stderr) = streams(&out);
    assert!(out.status.success(), "空目录不该失败\nstderr: {stderr}");
    assert!(stdout.is_empty(), "stdout 应为空：{stdout:?}");
    assert!(stderr.contains("没有会话"), "stderr 应说明没有会话：{stderr}");
}

/// N3：既不读凭证也不建 runtime —— 隔离 HOME 下没有任何 provider，命令仍成功。
#[test]
fn runs_without_any_credentials() {
    let roots = Roots::new("nocreds");
    write_session(
        &roots.sessions_dir,
        "2026-01-01-a",
        "无凭证也能列",
        SystemTime::now(),
    );
    let out = run_guarded(&["session", "list"], &roots);
    let (stdout, stderr) = streams(&out);
    assert!(out.status.success(), "无凭证应照常成功\nstderr: {stderr}");
    assert_eq!(
        rows(&stdout),
        vec![("2026-01-01-a".to_string(), "无凭证也能列".to_string())]
    );
    // 启动路径才会打的两行：出现即证明没进模型解析 / 没进 TUI 启动。
    for marker in ["No model configured", "未配置"] {
        assert!(
            !stderr.contains(marker),
            "不得进入模型解析 / 启动流程（命中 {marker:?}）：{stderr}"
        );
    }
}

/// N4：未知动词 / 多余参数 ⇒ 非零退出、指出问题，不静默降级成 TUI 或其他模式。
#[test]
fn unknown_verb_or_extra_args_fail_loudly() {
    let roots = Roots::new("bad");
    for argv in [
        &["session", "explode"][..],
        &["session", "list", "extra"][..],
        &["session", "list", "--nope"][..],
    ] {
        let out = run_guarded(argv, &roots);
        let (stdout, stderr) = streams(&out);
        assert!(
            !out.status.success(),
            "ys-agent {argv:?} 必须失败，实得 stdout={stdout:?} stderr={stderr:?}"
        );
        assert!(
            stderr.contains("explode") || stderr.contains("extra") || stderr.contains("--nope"),
            "报错应点名出问题的参数：{stderr}"
        );
        assert!(stdout.is_empty(), "失败路径不得写 stdout：{stdout:?}");
    }
}

/// N5：`session --help` exit 0 打印子命令帮助；顶层 `--help` 提到该子命令。
#[test]
fn help_covers_the_session_subcommand() {
    let roots = Roots::new("help");
    for argv in [
        &["session", "--help"][..],
        &["session", "-h"][..],
        &["session", "help"][..],
        &["session", "list", "--help"][..],
    ] {
        let out = run_guarded(argv, &roots);
        let (stdout, stderr) = streams(&out);
        assert!(out.status.success(), "{argv:?} 应 exit 0\nstderr: {stderr}");
        assert!(stderr.is_empty(), "帮助不往 stderr 写：{stderr}");
        // 子命令帮助**独有**的串：`subcommand_help_text` 回落 `help_text()` 时这些串不出现。
        assert!(
            stdout.contains("ys-agent session ——") && stdout.contains("只读列出会话"),
            "{argv:?} 应是 session 子命令帮助而非顶层帮助：{stdout}"
        );
        assert!(
            stdout.contains("短名") || stdout.contains("可简写为 `s`"),
            "帮助要提短名 `s`（否则用户不知道有这个别名）：{stdout}"
        );
        assert!(
            stdout.contains("--resume"),
            "子命令帮助要提退路：{stdout}"
        );
    }
    let top = run_guarded(&["--help"], &roots);
    let (top_out, _) = streams(&top);
    assert!(
        top_out.contains("ys-agent session [list]"),
        "顶层帮助应列出该子命令：{top_out}"
    );
    assert!(
        top_out.contains("短名：s"),
        "顶层帮助要提短名 `s`：{top_out}"
    );
    let sub = streams(&run_guarded(&["session", "--help"], &roots)).0;
    assert!(sub != top_out, "子命令帮助不得与顶层帮助逐字节相同");
}

/// N6：清单里的 id 直接能喂给 `--resume <id>`（不报「找不到会话」）。
#[test]
fn listed_id_is_accepted_by_resume() {
    let roots = Roots::new("resume");
    write_session(
        &roots.sessions_dir,
        "2026-01-01-abc",
        "可恢复",
        SystemTime::now(),
    );
    let listed = run_guarded(&["session", "list"], &roots);
    let id = rows(&streams(&listed).0)
        .first()
        .map(|(id, _)| id.clone())
        .expect("清单应有至少一行");

    let out = run_guarded(&["--resume", &id, "-p", "任务"], &roots);
    let (_, stderr) = streams(&out);
    assert!(
        !stderr.contains("找不到会话"),
        "清单给出的 id 必须能被 --resume 解析：{stderr}"
    );

    // 反向对照：不存在的 id 确实报「找不到会话」（证明上一条不是空断言）。
    let missing = run_guarded(&["--resume", "no-such-session", "-p", "任务"], &roots);
    let (_, stderr) = streams(&missing);
    assert!(
        stderr.contains("找不到会话"),
        "不存在的 id 应报找不到会话：{stderr}"
    );
}

/// N7：`--config <path>` 派生与 `[paths].sessions` 覆盖都生效（清单跟着配置走，不认死 `~/.yushan`）。
#[test]
fn config_path_and_sessions_override_are_honored() {
    let roots = Roots::new("paths");
    write_config(&roots);
    // 1) 默认（`$HOME/.yushan`）目录下放一个会话。
    write_session(
        &roots.sessions_dir,
        "2026-01-01-home",
        "HOME 下的",
        SystemTime::now(),
    );
    let out = run_guarded(&["session", "list"], &roots);
    assert_eq!(
        rows(&streams(&out).0),
        vec![("2026-01-01-home".to_string(), "HOME 下的".to_string())]
    );

    // 2) `--config <path>` 把落点迁到另一套目录：**只写 [logging]、不写 [paths].sessions** ⇒
    //    会话目录只能由父目录派生得出（否则这条断言会被 `apply_overrides` 掩盖）。
    let alt_root = unique_dir("paths_alt");
    let alt_config = alt_root.join("config.toml");
    std::fs::write(&alt_config, "[logging]\ndebug = false\n").unwrap();
    write_session(
        &alt_root.join("sessions"),
        "2026-01-02-alt",
        "父目录派生的",
        SystemTime::now(),
    );
    let cfg = alt_config.to_str().unwrap();
    for argv in [
        vec!["--config", cfg, "session", "list"],
        vec!["session", "list", "--config", cfg],
        vec!["session", "--config", cfg],
    ] {
        let out = run_guarded(&argv, &roots);
        let (stdout, stderr) = streams(&out);
        assert!(out.status.success(), "{argv:?} 应成功\nstderr: {stderr}");
        assert_eq!(
            rows(&stdout),
            vec![("2026-01-02-alt".to_string(), "父目录派生的".to_string())],
            "{argv:?} 应读 `--config` 父目录派生的 sessions：{stdout}"
        );
    }

    // 3) 显式 `[paths].sessions` 覆盖优先于父目录派生。
    let override_dir = alt_root.join("override");
    std::fs::write(
        &alt_config,
        format!("[paths]\nsessions = {}\n", toml_str(&override_dir.to_string_lossy())),
    )
    .unwrap();
    write_session(
        &override_dir,
        "2026-01-03-ovr",
        "覆盖后的",
        SystemTime::now(),
    );
    let out = run_guarded(&["--config", cfg, "session", "list"], &roots);
    let (stdout, stderr) = streams(&out);
    assert!(
        out.status.success(),
        "--config 形态应成功\nstderr: {stderr}"
    );
    assert_eq!(
        rows(&stdout),
        vec![("2026-01-03-ovr".to_string(), "覆盖后的".to_string())],
        "应读 `[paths].sessions` 指到的那份目录：{stdout}"
    );
    let _ = std::fs::remove_dir_all(&alt_root);
}
