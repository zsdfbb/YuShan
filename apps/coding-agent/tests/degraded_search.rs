//! N11 降级路径：启动期把搜索后端侧与 web 侧两条降级提示合并成一段打到 stderr，绝不互相覆盖，也不得污染 `--json` 的 stdout 纯 JSON 流。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// 子进程退出上限。正常路径毫秒级返回；超时 = 挂起 = panic。
const CHILD_TIMEOUT: Duration = Duration::from_secs(30);

/// 进程内唯一临时目录：**原子序号 + `process::id()`**（并行安全）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_degraded_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 跑一次 `ys-coding-agent --json x`（`PATH` 只含 `path_dir`），套 timeout 且 env 全部 per-child 注入。
fn run_guarded(path_dir: &Path, home: &Path) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ys-coding-agent"));
    cmd.args(["--json", "x"]);
    isolate(&mut cmd, home);
    cmd.env("PATH", path_dir);

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });

    match rx.recv_timeout(CHILD_TIMEOUT) {
        Ok(out) => out.expect("spawn ys-coding-agent"),
        Err(_) => panic!(
            "ys-coding-agent 在 {CHILD_TIMEOUT:?} 内未退出 = 挂起（必须表现为失败，而非测试挂死）"
        ),
    }
}

/// 所有用例共用的隔离：`HOME` 指向空目录，并逐键清掉模型侧 `YUSHAN_*`（否则走不到「无模型配置」早退）与 web 侧（决定 web 降级提示出不出现，不清则随开发机 shell 漂移）。
fn isolate(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home)
        .env_remove("USERPROFILE")
        .env_remove("YUSHAN_LOG_DIR")
        .env("YUSHAN_DEBUG", "0")
        // ① 模型侧：不清则不走「无模型配置」早退。
        .env_remove("YUSHAN_API_BASE")
        .env_remove("YUSHAN_API_KEY")
        .env_remove("YUSHAN_MODEL")
        .env_remove("YUSHAN_SESSIONS_DIR")
        .env_remove("YUSHAN_CHANNEL_CAPACITY")
        // ② web 侧：不清则「未配置任何搜索后端」那句随开发机 env 有无而漂移。
        .env_remove("YUSHAN_SEARCH_SEARXNG_URL")
        .env_remove("YUSHAN_SEARCH_TAVILY_KEY")
        // Tavily 的生态通用名：产品会作为回退读取，不清则开发机 shell 里配过它就漂移。
        .env_remove("TAVILY_API_KEY")
        .env_remove("YUSHAN_SEARCH_DEEPSEEK_KEY")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("YUSHAN_SEARCH_BOCHA_KEY")
        .env_remove("YUSHAN_SEARCH_FIRECRAWL_KEY")
        .env_remove("YUSHAN_FETCHED_DIR");
}

/// 在 `dir` 里放一个「能被探测认出」的假后端：探测是纯路径扫描（不 spawn），故内容不必可执行。
#[cfg(unix)]
fn write_fake_backend(dir: &Path, name: &str) {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// 降级主用例：`PATH` 只剩空目录 ⇒ 两后端皆缺，stderr 必须同时含两条 hint，stdout 必须为空。
#[test]
fn cli_degraded_path_hints_to_stderr_not_stdout() {
    let path_dir = unique_dir("empty_path");
    let home = unique_dir("home");

    let out = run_guarded(&path_dir, &home);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    // 先断言 stdout 为空：提示混进 `--json` 的 JSON 流是这条独有的覆盖。
    assert!(
        stdout.is_empty(),
        "降级提示/任何诊断都不得写 stdout（--json 流是逐行 Envelope）；stdout:\n{stdout:?}"
    );

    // 2. stderr 有搜索后端侧降级提示（内容片段，逐字来自 `degraded_hint()`）。
    assert!(
        stderr.contains("rg"),
        "stderr 应点名缺 rg；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("fd"),
        "stderr 应点名缺 fd；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(".gitignore"),
        "stderr 应说明后果（POSIX 回退不读 .gitignore）；stderr:\n{stderr}"
    );

    // web 侧那句：后端 env 已清且 client 正常 ⇒ 这是 web 侧唯一会出现的 issue。
    assert!(
        stderr.contains("未配置任何搜索后端"),
        "stderr 应含 web 侧的「未配置任何搜索后端」（两条 hint 必须合并且都到 stderr）；\
         stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("YUSHAN_SEARCH_SEARXNG_URL"),
        "web 侧提示要能回答「下一步配什么」（点名 env）；stderr:\n{stderr}"
    );

    // 前端（无模型配置）应已正常走到早退：证明提示确实来自**启动期**而非别处。
    assert!(!out.status.success(), "无模型配置应非零退出");
    assert!(
        stderr.contains("No model configured"),
        "进程应走到「无模型配置」早退；stderr:\n{stderr}"
    );

    let _ = std::fs::remove_dir_all(&path_dir);
    let _ = std::fs::remove_dir_all(&home);
}

/// 对照：`PATH` 上放齐假 `rg` / `fd` ⇒ 搜索后端那条不出现，但 web 侧那条仍在（本用例没配搜索后端）—— 唯一被改的变量只有 `PATH`。
#[cfg(unix)]
#[test]
fn cli_no_search_hint_when_backends_present_but_web_hint_stays() {
    let bin_dir = unique_dir("with_backends");
    let home = unique_dir("home");
    write_fake_backend(&bin_dir, "rg");
    write_fake_backend(&bin_dir, "fd");

    let out = run_guarded(&bin_dir, &home);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    // rg / fd 都在 PATH 上 ⇒ `SearchBackends::degraded_hint()` 为 `None`。
    assert!(
        !stderr.contains("not found on PATH"),
        "搜索后端齐全时不得出现后端侧降级提示；stderr:\n{stderr}"
    );
    // web 侧状态与主用例完全相同 ⇒ 它是否出现不能被归因于 PATH。
    assert!(
        stderr.contains("未配置任何搜索后端"),
        "本用例未配任何搜索后端 → web 侧提示必须仍在（否则「对照」会退化成\
         「完全无提示」，断言就失去意义）；stderr:\n{stderr}"
    );
    assert!(
        stdout.is_empty(),
        "无模型配置的 --json 运行不得写 stdout；stdout:\n{stdout:?}"
    );
    assert!(
        stderr.contains("No model configured"),
        "对照用例同样应走到早退；stderr:\n{stderr}"
    );

    let _ = std::fs::remove_dir_all(&bin_dir);
    let _ = std::fs::remove_dir_all(&home);
}
