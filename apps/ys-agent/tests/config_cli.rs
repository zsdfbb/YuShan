//! `--config <path>` 的隔离契约（M5）+ 环境变量失效反证（M7）：配置落在哪、派生落点跟着走、`YUSHAN_*` 一律不参与。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// 子进程退出上限：失败路径是秒级的，60s 只是防挂起的兜底。
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

/// 进程内唯一临时目录：原子序号 + `process::id()`（`SystemTime::as_nanos()` 在 macOS 只到微秒级，并行会撞名互删）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_config_isolation_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 一套隔离根：`home` 必须**不带** `~/.yushan`（否则「零写入」会被既有文件掩盖）。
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

/// 列出目录树下的全部文件（相对路径，递归）；目录不存在 ⇒ 空。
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

/// 跑一次被测二进制（套 timeout）。
fn run_guarded(mut cmd: Command, argv: &[&str]) -> Output {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });
    match rx.recv_timeout(CHILD_TIMEOUT) {
        Ok(out) => out.expect("spawn ys-agent"),
        Err(_) => panic!("ys-agent {argv:?} 在 {CHILD_TIMEOUT:?} 内未退出 = 挂起"),
    }
}

/// 一条 `-p` 调用：隔离 HOME、无凭证（`--config` 指向空文件 ⇒ 缺 provider 早失败）。
fn run_p(roots: &Roots, extra_env: &[(&str, &str)], with_config: bool) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ys-agent"));
    cmd.current_dir(&roots.workspace)
        .env("HOME", &roots.home)
        .env_remove("USERPROFILE");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if with_config {
        cmd.arg("--config").arg(roots.config_file());
    }
    cmd.args(["-p", "hi"]);
    run_guarded(cmd, &["-p"])
}

/// M5：`--config /tmp/x/config.toml` 时 `~/.yushan` 下零写入；派生落点全在 `--config` 的父目录里。
#[test]
fn config_flag_derives_all_paths_and_never_writes_home() {
    let roots = Roots::new("m5");
    std::fs::write(roots.config_file(), "").unwrap();

    let out = run_p(&roots, &[], true);
    assert!(!out.status.success(), "空配置 ⇒ 缺 provider 应失败：{out:?}");

    assert_eq!(
        files_under(&roots.home),
        Vec::<String>::new(),
        "`--config` 下 `~/.yushan` 必须零写入（M5）：{}",
        roots.home.display()
    );
    // 空断言防线：日志/诊断确实落在了 `--config` 的父目录里。
    let derived = files_under(&roots.config_dir);
    assert!(
        derived
            .iter()
            .any(|f| f.starts_with("logs/") || f.starts_with("logs\\")),
        "日志落点应随 `--config` 父目录派生；实际：{derived:?}"
    );
}

/// M7：设了 `YUSHAN_*` 环境变量也不生效 —— 隔离 HOME 无配置时仍无凭证。
#[test]
fn yushan_env_vars_do_not_configure_anything() {
    let roots = Roots::new("m7");
    let envs = [
        ("YUSHAN_API_BASE", "https://env-only.example"),
        ("YUSHAN_API_KEY", "sk-env-only"),
        ("YUSHAN_MODEL", "env-model"),
    ];

    let out = run_p(&roots, &envs, false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "无配置 + 仅 env ⇒ 仍应失败：{stderr}");
    assert!(
        stderr.contains("No model configured") || stderr.contains("config.toml"),
        "env 凭证不得被读取 ⇒ 应报缺配置：{stderr}"
    );
    // 无 `--config` 时默认落点是 `~/.yushan`，所以这里**允许**在 HOME 落日志 —— 关键是它不该是「配置成功」的证据。
    let files = files_under(&roots.home);
    assert!(
        !files.iter().any(|f| f.ends_with("config.toml")),
        "失败的启动不得写 config.toml：{files:?}"
    );
}

/// M7 静态断言：源码里不再有 `env::var("YUSHAN_…")`（`YUSHAN_BENCH_*` 等基准专用前缀白名单除外）。
#[test]
fn sources_do_not_read_yushan_env_vars() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("仓库根");
    let mut hits = Vec::new();
    for dir in ["apps", "crates", "adapters"] {
        walk_rs(&root.join(dir), &mut |path, text| {
            for (no, line) in text.lines().enumerate() {
                let l = line.trim_start();
                // 只看真正的读取调用（注释与 `set_var` 不算）。
                if l.starts_with("//") || !l.contains("env::var") {
                    continue;
                }
                if l.contains("\"YUSHAN_") && !l.contains("YUSHAN_BENCH") && !l.contains("YUSHAN_BASELINE")
                {
                    hits.push(format!("{}:{}: {}", path.display(), no + 1, line.trim()));
                }
            }
        });
    }
    assert!(
        hits.is_empty(),
        "源码不得再读 YUSHAN_*（白名单 YUSHAN_BENCH_*）：\n{}",
        hits.join("\n")
    );
}

/// 递归扫描 `.rs` 并跳过 `tests/` 目录与 `target/`。
fn walk_rs(dir: &Path, f: &mut impl FnMut(&Path, &str)) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if name == "tests" || name == "target" || name == ".git" {
                continue;
            }
            walk_rs(&path, f);
        } else if name.ends_with(".rs")
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            f(&path, &text);
        }
    }
}
