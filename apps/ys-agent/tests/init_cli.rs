//! `ys-agent init` 的子进程端到端：生成模板 / 只补缺失键 / 绝不覆盖已有值 / 幂等 / `--config` 隔离 / 无凭证可跑。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// 子进程退出上限：init 是本地写盘 + 打印，秒级返回；60s 只防挂起。
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

/// 进程内唯一临时目录（原子序号 + `process::id()`，并行安全）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_init_cli_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 一套隔离根：`--config` 指向 `config_dir/config.toml`，`HOME` 隔离（`~/.yushan` 不该被碰）。
struct Roots {
    home: PathBuf,
    config_dir: PathBuf,
    workspace: PathBuf,
}

impl Roots {
    fn new(tag: &str) -> Self {
        let roots = Self {
            home: unique_dir(&format!("{tag}_home")),
            config_dir: unique_dir(&format!("{tag}_cfg")),
            workspace: unique_dir(&format!("{tag}_ws")),
        };
        assert!(
            !roots.home.join(".yushan").exists(),
            "隔离 HOME 下不应有 .yushan：{}",
            roots.home.display()
        );
        roots
    }

    fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.config_dir);
        let _ = std::fs::remove_dir_all(&self.workspace);
    }
}

/// 跑一次 `ys-agent <argv>`（套 timeout、per-child env 隔离）。
fn run(roots: &Roots, argv: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ys-agent"));
    cmd.current_dir(&roots.workspace)
        .env("HOME", &roots.home)
        .env_remove("USERPROFILE")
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

/// 列出一棵目录树下的全部文件（相对路径）；目录不存在 ⇒ 空。
fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(dir) {
                out.push(rel.display().to_string());
            }
        }
    }
    out.sort();
    out
}

/// 首次 `init`：写出模板（0600）、含 `[websearch]` 空 key 段、各段可选项都在，且 stderr 为空。
#[test]
fn init_creates_template_with_all_options() {
    let roots = Roots::new("create");
    let out = run(
        &roots,
        &["init", "--config", roots.config_file().to_str().unwrap()],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        out.status.success(),
        "init 应 exit 0：\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.is_empty(), "init 成功时 stderr 应为空：\n{stderr}");
    assert!(stdout.contains("wrote"), "应报写出路径：\n{stdout}");
    assert!(
        stdout.contains("yuanbao_key"),
        "创建报告应列出三键（含 yuanbao_key）：\n{stdout}"
    );

    let text = std::fs::read_to_string(roots.config_file()).unwrap();
    // [websearch] 的生效空 key：用户只补 value。
    assert!(text.contains("[websearch]"), "缺 [websearch] 段：\n{text}");
    assert!(
        text.contains("tavily_key = \"\""),
        "缺 tavily_key 占位：\n{text}"
    );
    assert!(
        text.contains("deepseek_key = \"\""),
        "缺 deepseek_key 占位：\n{text}"
    );
    assert!(
        text.contains("yuanbao_key = \"\""),
        "缺 yuanbao_key 占位：\n{text}"
    );
    // 各段与顶层键都以注释列出（可配置项全覆盖）。
    for anchor in [
        "sandbox",
        "reasoning_effort",
        "memory",
        "learn",
        "follow_up_on_commit",
        "max_rounds",
        "max_turn_duration_secs",
        "context_cap_tokens",
        "batch_nudge_at_tool_calls",
        "soft_round_advice_at",
        "stream_interrupt_retries",
        "[paths]",
        "logs",
        "sessions",
        "fetched",
        "worktrees",
        "[logging]",
        "debug_args",
        "[runtime]",
        "channel_capacity",
        "worker_threads",
        "result_budget_bytes",
        "max_processes",
        "[context_window]",
        "[compaction]",
        "trigger_ratio",
        "keep_ratio",
        "[model_retry]",
        "max_attempts",
        "base_delay_ms",
        "max_delay_ms",
        "[model_timeout]",
        "connect_secs",
        "idle_secs",
        "[providers.",
        "[weixin]",
        "state_dir",
    ] {
        assert!(
            text.contains(anchor),
            "模板缺可配置项锚点 {anchor:?}：\n{text}"
        );
    }

    // 0600（含密钥）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(roots.config_file())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "config.toml 应为 0600，实得 {mode:#o}");
    }

    // `--config` 隔离：`~/.yushan` 零写入。
    assert_eq!(files_under(&roots.home), Vec::<String>::new());
}

/// 幂等：第二次 `init` 不改一个字节。
#[test]
fn init_is_idempotent() {
    let roots = Roots::new("idem");
    let cfg = roots.config_file();
    let first = run(&roots, &["init", "--config", cfg.to_str().unwrap()]);
    assert!(first.status.success());
    let before = std::fs::read_to_string(&cfg).unwrap();

    let second = run(&roots, &["init", "--config", cfg.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(second.status.success(), "第二次 init 应成功：\n{stdout}");
    assert!(
        stdout.contains("未做任何改动"),
        "第二次应报已齐全：\n{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(&cfg).unwrap(),
        before,
        "幂等：文件必须逐字不变"
    );
}

/// 已有配置：只补缺失键（[websearch] 三键），**不覆盖**用户已写的值与未知段，也不动注释。
#[test]
fn init_adds_missing_keys_without_overwriting() {
    let roots = Roots::new("merge");
    let cfg = roots.config_file();
    std::fs::write(
        &cfg,
        "# 我的配置\nsandbox = \"ro\"\nunknown_key = 7\n\n[websearch]\ntavily_key = \"tvly-keep\"\n\n[mcpServers.tavily]\nurl = \"https://example\"\n",
    )
    .unwrap();

    let out = run(&roots, &["init", "--config", cfg.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "init 应成功：\n{stdout}");
    assert!(
        stdout.contains("deepseek_key"),
        "应报告补了缺失键：\n{stdout}"
    );
    assert!(
        stdout.contains("yuanbao_key"),
        "应报告补了 yuanbao_key：\n{stdout}"
    );

    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(text.contains("# 我的配置"), "注释必须保留：\n{text}");
    assert!(
        text.contains("sandbox = \"ro\""),
        "已有值不得被覆盖：\n{text}"
    );
    assert!(text.contains("unknown_key = 7"), "未知键必须保留：\n{text}");
    assert!(
        text.contains("tavily_key = \"tvly-keep\""),
        "已有 key 不得被空串覆盖：\n{text}"
    );
    assert!(
        text.contains("deepseek_key = \"\""),
        "缺失键应被补上：\n{text}"
    );
    assert!(
        text.contains("yuanbao_key = \"\""),
        "缺失键应被补上：\n{text}"
    );
    assert!(
        text.contains("[mcpServers.tavily]"),
        "未知段必须保留：\n{text}"
    );

    // 已存在的不再列为可选项注释（避免同一个键既有生效值又有注释副本）。
    assert!(
        !text.lines().any(|l| l.starts_with("# sandbox =")),
        "已配置的顶层键不该再出现在可选项注释里：\n{text}"
    );
}

/// 已有且已含全部可配置项 ⇒ 不改写文件（一次 `save` 都不发生）。
#[test]
fn init_leaves_complete_config_untouched() {
    let roots = Roots::new("complete");
    let cfg = roots.config_file();
    let first = run(&roots, &["init", "--config", cfg.to_str().unwrap()]);
    assert!(first.status.success());
    let before = std::fs::read_to_string(&cfg).unwrap();

    // 用户把注释块删了但键都在：`[websearch]` 三键已存在，其余是注释 ⇒ 仍会重写注释块。
    let again = run(&roots, &["init", "--config", cfg.to_str().unwrap()]);
    assert!(again.status.success());
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);
}

/// 现有文件非法 TOML ⇒ 报错、非零退出、文件一字不改。
#[test]
fn init_refuses_to_touch_invalid_toml() {
    let roots = Roots::new("broken");
    let cfg = roots.config_file();
    let broken = "this is not toml = = =\n";
    std::fs::write(&cfg, broken).unwrap();

    let out = run(&roots, &["init", "--config", cfg.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "非法 TOML 应非零退出");
    assert!(stderr.contains("init failed"), "应报出原因：\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(&cfg).unwrap(),
        broken,
        "非法文件不得被改写"
    );
}

/// 无凭证环境也能跑。
#[test]
fn init_runs_without_credentials() {
    let roots = Roots::new("nocred");
    let out = run(
        &roots,
        &["init", "--config", roots.config_file().to_str().unwrap()],
    );
    assert!(
        out.status.success(),
        "无凭证应仍 exit 0：\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 默认启动**不**执行 init：普通 `--json` 启动不会造出 config.toml。
#[test]
fn default_startup_does_not_generate_config() {
    let roots = Roots::new("noauto");
    let cfg = roots.config_file();
    let out = run(&roots, &["--config", cfg.to_str().unwrap(), "--json", "hi"]);
    assert!(!out.status.success(), "无凭证应早退失败");
    assert!(!cfg.exists(), "默认启动不得生成 config.toml");
}

/// `init` 传入多余参数 ⇒ 报错且不写盘。
#[test]
fn init_rejects_extra_args() {
    let roots = Roots::new("extra");
    let out = run(&roots, &["init", "extra"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stderr.contains("init 不接受参数"),
        "应说明不接受参数：\n{stderr}"
    );
    assert_eq!(files_under(&roots.home), Vec::<String>::new());
}
