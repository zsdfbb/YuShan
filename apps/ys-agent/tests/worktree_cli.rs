//! `worktree` 子命令的子进程端到端（N1–N9 / A1 / U3 / U5 / U6）；`PATH` 必须继承（要 spawn `git`），`GIT_DIR` / `GIT_WORK_TREE` 必须剥掉（它们盖过 `-C`，`git init` 会落到调用者自己的仓）。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// 子进程退出上限。worktree 动作秒级返回；`-p` 回合走回环 mock 也是秒级。
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

/// 子进程的 debug 档位。所有命令都写 `[logging].debug`，由用例显式选择。
#[derive(Clone, Copy)]
enum DebugEnv {
    Off,
    Unset,
}

/// 进程内唯一临时目录：**原子序号 + `process::id()`**（并行安全，项目硬约定）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_worktree_cli_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 每个用例一套隔离根：临时 HOME / worktrees 根 / 会话目录 / git 仓 / 非 git 目录；仓放在 `<home>/Develop/YuShan` 以走 `path_for` 的主路径。
struct Sandbox {
    base: PathBuf,
    home: PathBuf,
    trees: PathBuf,
    sessions: PathBuf,
    logs: PathBuf,
    /// 临时 git 仓（`<home>/Develop/YuShan`）。
    repo: PathBuf,
    /// 临时**非 git** 目录。
    plain: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        // base 必须 canonical（`/var` → `/private/var`）：已删除的路径不再解析符号链接，两侧字面不等会让 `is_stale_registration` 误判为「非陈旧」。
        let base = canonical(&unique_dir(tag));
        let home = base.join("home");
        let trees = base.join("trees");
        let sessions = base.join("sessions");
        let logs = base.join("logs");
        let repo = home.join("Develop").join("YuShan");
        let plain = base.join("plain");
        for d in [&home, &trees, &sessions, &logs, &plain] {
            std::fs::create_dir_all(d).unwrap();
        }
        Self {
            base,
            home,
            trees,
            sessions,
            logs,
            repo,
            plain,
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // best-effort 清理（含 git 建出的树与仓内元数据）。
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// TOML 基本字符串字面量（转义反斜杠与引号）。
fn toml_str(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// 写隔离 HOME 的 `~/.yushan/config.toml`：`[paths]` 落点 + `[logging].debug`；`凭证` 可选。
fn write_config(sb: &Sandbox, debug: DebugEnv, creds: Option<&str>) {
    let dir = sb.home.join(".yushan");
    std::fs::create_dir_all(&dir).unwrap();
    let debug_line = match debug {
        // `[logging].debug` 缺省即开 ⇒ 不写键。
        DebugEnv::Unset => String::new(),
        DebugEnv::Off => "[logging]\ndebug = false\n".to_string(),
    };
    let provider = creds
        .map(|base| {
            format!(
                "[providers.custom]\napi_base = \"{base}\"\napi_key = \"sk-test\"\nmodel = \"mock-model\"\n\n"
            )
        })
        .unwrap_or_default();
    let toml = format!(
        "{provider}[paths]\nworktrees = {}\nsessions = {}\nlogs = {}\n\n{debug_line}",
        toml_str(&sb.trees.to_string_lossy()),
        toml_str(&sb.sessions.to_string_lossy()),
        toml_str(&sb.logs.to_string_lossy()),
    );
    std::fs::write(dir.join("config.toml"), toml).unwrap();
}

/// 已套好隔离的被测二进制命令（per-child env，刻意不设 `PATH` —— 被测二进制要 spawn `git`）。
fn command(sb: &Sandbox, cwd: &Path) -> Command {
    command_with_debug(sb, cwd, DebugEnv::Off)
}

fn command_with_debug(sb: &Sandbox, cwd: &Path, debug: DebugEnv) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ys-agent"));
    write_config(sb, debug, None);
    cmd.current_dir(cwd)
        .env("HOME", &sb.home)
        .env_remove("USERPROFILE")
        // 模型侧：清干净，使 N8 的「无凭证早退」与 N9 的 mock 凭证都确定。
        .env_remove("OPENAI_API_BASE")
        .env_remove("OPENAI_API_KEY")
        // 子进程的 `git` 只认 `current_dir`：继承来的 `GIT_DIR` / `GIT_WORK_TREE` 会让它在别处的仓上动手。
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        // 回环 mock：绕过可能存在的代理。
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy");
    assert!(
        !cmd.get_envs()
            .any(|(k, v)| v.is_some() && k.to_str().is_some_and(|k| k.starts_with("YUSHAN_"))),
        "前提自查：注入的命令不得带任何 `YUSHAN_*` 值（配置只认 config.toml 与旗标）"
    );
    cmd
}

/// 在 `cwd` 下跑一次被测二进制（**套 timeout**）。挂起 → panic（带已捕获输出）。
fn run(sb: &Sandbox, cwd: &Path, argv: &[&str]) -> Output {
    let mut cmd = command(sb, cwd);
    cmd.args(argv);
    run_cmd(cmd, argv)
}

fn run_cmd(mut cmd: Command, argv: &[&str]) -> Output {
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

/// 会话目录下的 `*.jsonl`，按路径排序（文件名即会话 id）：非 TTY 下没有 `session: <id>` 提示行，id 只能从这取。
fn session_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    out.sort();
    out
}

fn debug_jsonl_files(dir: &Path) -> Vec<PathBuf> {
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

/// 取以某个前缀开头的行（去前缀）。用于从 stderr 抓 `worktree: <name>` / `路径：<path>`。
fn line_after<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.strip_prefix(prefix))
}

/// `create` 成功时打印的树名（`worktree: <name>`）。
fn created_name(stderr: &str) -> String {
    line_after(stderr, "worktree: ")
        .expect("create 成功应打印 `worktree: <name>`")
        .trim()
        .to_string()
}

/// `create` 成功时打印的树路径（`路径：<path>`）。
fn created_path(stderr: &str) -> PathBuf {
    PathBuf::from(
        line_after(stderr, "路径：")
            .expect("create 成功应打印 `路径：<path>`")
            .trim(),
    )
}

/// 真调 `git`：`-C <dir>` + 身份 `-c`（否则 commit 因缺身份失败）；`-c` 对所有子命令生效，优于 `Command::env`。
fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=ys-test",
            "-c",
            "user.email=ys-test@example.com",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("spawn git（测试环境应装有 git）")
}

/// 建一个带**一次提交**的临时 git 仓（`worktree add ... HEAD` 需要 HEAD 存在）。
fn init_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let init = git(dir, &["init", "-q"]);
    assert!(
        init.status.success(),
        "git init 应成功：{}",
        String::from_utf8_lossy(&init.stderr)
    );
    std::fs::write(dir.join("README.md"), "init\n").unwrap();
    let add = git(dir, &["add", "-A"]);
    assert!(add.status.success(), "git add 应成功");
    let commit = git(dir, &["commit", "-q", "-m", "init"]);
    assert!(
        commit.status.success(),
        "git commit 应成功：{}",
        String::from_utf8_lossy(&commit.stderr)
    );
}

/// 被测二进制在 `cwd` 里跑 `worktree create <name>` 并返回（树路径，stderr）。
fn create(sb: &Sandbox, name: &str) -> (PathBuf, String) {
    let out = run(sb, &sb.repo, &["worktree", "create", name]);
    let (_, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "create {name} 应成功；stderr:\n{stderr}"
    );
    (created_path(&stderr), stderr)
}

/// 路径在 **JSON 文本**里的形态（反斜杠双写）—— 断言比对未解析的 JSON 行时用它；unix 路径无 `\` ⇒ 不变。
fn json_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "\\\\")
}

/// `canonicalize` 但去掉 Windows 的 `\\?\` 逐字前缀（git 不认它，两边字面也合不上）。
fn canonical(p: &Path) -> PathBuf {
    let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    #[cfg(windows)]
    {
        if let Some(rest) = p.to_string_lossy().strip_prefix(r"\\?\") {
            let rest = rest.strip_prefix(r"UNC\").map_or_else(
                || rest.to_string(),
                |unc| format!(r"\\{unc}"),
            );
            return PathBuf::from(rest);
        }
    }
    p
}

// N1 —— create <name> 建树 + 建分支

/// N1：临时 git 仓内 `worktree create feat`（非 TTY ⇒ 不启 TUI）—— 建树、`worktree-feat` 分支、告知行走 stderr。
#[test]
fn n1_create_makes_worktree_and_branch() {
    let sb = Sandbox::new("n1");
    init_repo(&sb.repo);

    let out = run(&sb, &sb.repo, &["worktree", "create", "feat"]);
    let (stdout, stderr) = streams(&out);

    assert_eq!(
        out.status.code(),
        Some(0),
        "create 应 exit(0)；stderr:\n{stderr}"
    );
    assert!(
        stdout.is_empty(),
        "create 的输出属于诊断，应全走 stderr；stdout:\n{stdout:?}"
    );
    // 纯建树分支仍要打告知行 —— 它本身就是「未启动 TUI」这条降级说明的一部分。
    assert!(
        stderr.contains("worktree: feat"),
        "非终端纯建树仍应告知树名：\n{stderr}"
    );
    assert!(
        stderr.contains("未启动 TUI"),
        "非终端环境应明说未启 TUI（降级为纯建树）：\n{stderr}"
    );

    let tree = created_path(&stderr);
    assert!(tree.is_dir(), "打印的树路径应是目录：{tree:?}");
    assert_eq!(
        canonical(&tree),
        canonical(&sb.repo.join(".yushan").join("worktree").join("feat")),
        "树应落在 `<仓库根>/.yushan/worktree/<名>`：{tree:?}"
    );
    assert!(
        !tree.starts_with(&sb.trees),
        "树不得再落在 `[paths].worktrees` 下：{tree:?}"
    );

    // `git worktree list` 含新路径（按 canonical 比对，避免 temp 路径的符号链接差异）。
    let list = git(&sb.repo, &["worktree", "list", "--porcelain"]);
    let listed = String::from_utf8_lossy(&list.stdout).into_owned();
    let want = canonical(&tree);
    let found = listed
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .any(|p| canonical(Path::new(p.trim())) == want);
    assert!(
        found,
        "git worktree list 应含新树路径 {want:?}；实际：\n{listed}"
    );

    let branch = git(&sb.repo, &["branch", "--list", "worktree-feat"]);
    assert!(
        String::from_utf8_lossy(&branch.stdout).contains("worktree-feat"),
        "应建出分支 worktree-feat"
    );
}

// N2 —— create 免起名（自动命名唯一）

/// N2：连跑两次不带名的 `worktree create` ⇒ 两次都 exit 0 且树名不同。
#[test]
fn n2_create_without_name_autonames_uniquely() {
    let sb = Sandbox::new("n2");
    init_repo(&sb.repo);

    let mut names = Vec::new();
    let mut paths = Vec::new();
    for _ in 0..2 {
        let out = run(&sb, &sb.repo, &["worktree", "create"]);
        let (_, stderr) = streams(&out);
        assert_eq!(
            out.status.code(),
            Some(0),
            "自动命名 create 应成功；stderr:\n{stderr}"
        );
        let name = created_name(&stderr);
        assert!(!name.is_empty(), "自动命名不应为空：\n{stderr}");
        let path = created_path(&stderr);
        assert!(path.is_dir(), "自动命名的树目录应存在：{path:?}");
        names.push(name);
        paths.push(path);
    }

    assert_ne!(names[0], names[1], "两次自动命名不应相同：{names:?}");
    assert_ne!(paths[0], paths[1], "两次落点不应相同：{paths:?}");
}

// N3 —— 非 git 目录硬失败

/// **N3**：在非 git 目录跑 `worktree create x` ⇒ 退出码非 0、stderr 含 `NotARepo`。
#[test]
fn n3_create_outside_repo_hard_fails() {
    let sb = Sandbox::new("n3");

    let out = run(&sb, &sb.plain, &["worktree", "create", "x"]);
    let (stdout, stderr) = streams(&out);

    assert_ne!(
        out.status.code(),
        Some(0),
        "非 git 目录应硬失败；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("NotARepo"),
        "stderr 应给出明确原因（NotARepo）：\n{stderr}"
    );
    assert!(stdout.is_empty(), "失败路径不写 stdout：{stdout:?}");
}

// N4 —— 非法名

/// N4：`create ../evil` / `create a/b` ⇒ 退出码非 0、stderr 含 `InvalidName`，且无新增目录（校验先于落点拼接）。
#[test]
fn n4_invalid_names_rejected_without_side_effects() {
    let sb = Sandbox::new("n4");
    init_repo(&sb.repo);

    for bad in ["../evil", "a/b"] {
        let out = run(&sb, &sb.repo, &["worktree", "create", bad]);
        let (_, stderr) = streams(&out);
        assert_ne!(
            out.status.code(),
            Some(0),
            "非法名 `{bad}` 应失败；stderr:\n{stderr}"
        );
        assert!(
            stderr.contains("InvalidName"),
            "非法名 `{bad}` 的 stderr 应含 `InvalidName`：\n{stderr}"
        );
    }

    let count = std::fs::read_dir(sb.repo.join(".yushan").join("worktree"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(count, 0, "非法名不得在 worktree 父目录下留下任何目录");
}

// N5 —— list

/// N5：空仓 `list` ⇒ 退出码 0 且 stdout 空；建两棵树后 `list` ⇒ stdout 含两个名字与两条 canonical 路径。
#[test]
fn n5_list_shows_names_and_paths_and_empty_repo_is_ok() {
    let sb = Sandbox::new("n5");
    init_repo(&sb.repo);

    // 空仓：退出码 0、stdout 为空（仓库头走 stderr）。
    let empty = run(&sb, &sb.repo, &["worktree", "list"]);
    let (empty_out, empty_err) = streams(&empty);
    assert_eq!(
        empty.status.code(),
        Some(0),
        "空仓 list 应 exit(0)；stderr:\n{empty_err}"
    );
    assert!(
        empty_out.is_empty(),
        "空仓 list 的 stdout 应为空：{empty_out:?}"
    );

    let (feat_path, _) = create(&sb, "feat");
    let (bug_path, _) = create(&sb, "bug");

    let out = run(&sb, &sb.repo, &["worktree", "list"]);
    let (stdout, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "list 应 exit(0)；stderr:\n{stderr}"
    );

    for name in ["feat", "bug"] {
        assert!(
            stdout.contains(&format!("{name}\t")),
            "list 的 stdout 应含名字 `{name}`（制表符分隔的首列）：\n{stdout}"
        );
    }
    for path in [&feat_path, &bug_path] {
        let want = canonical(path);
        let want = want.to_str().unwrap();
        assert!(
            stdout.contains(want),
            "list 的 stdout 应含路径 {want:?}：\n{stdout}"
        );
    }
}

/// `[logging].debug` 缺省即开时，`worktree list` 仍在 sink 建立前早退，不得创建 debug 文件。
#[test]
fn worktree_list_early_exit_creates_no_debug_files_with_default_debug_on() {
    let sb = Sandbox::new("list_default_debug");
    init_repo(&sb.repo);
    let mut cmd = command_with_debug(&sb, &sb.repo, DebugEnv::Unset);
    cmd.args(["worktree", "list"]);
    let out = run_cmd(cmd, &["worktree", "list"]);
    let (_, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "空仓 list 应 exit(0)；stderr:\n{stderr}"
    );

    let debug_files = debug_jsonl_files(&sb.logs);
    assert!(
        debug_files.is_empty(),
        "worktree list 早退不得建立 debug 文件：{debug_files:?}"
    );
    let home_debug_files = debug_jsonl_files(&sb.home.join(".yushan").join("logs"));
    assert!(
        home_debug_files.is_empty(),
        "worktree list 早退不得绕过 Override 写进 HOME：{home_debug_files:?}"
    );
}

// N6 —— remove 留分支、脏则拒删

/// N6：`remove` 默认强制（D6）—— 脏树也删、分支保留；提交后的树同样删。
#[test]
fn n6_remove_refuses_dirty_and_keeps_branch() {
    let sb = Sandbox::new("n6");
    init_repo(&sb.repo);

    let (tree, _) = create(&sb, "feat");

    // ① 未提交改动 ⇒ 默认就走强制删除（脏树不肯删就等于永远占盘）。
    std::fs::write(tree.join("README.md"), "modified\n").unwrap();
    let dirty = run(&sb, &sb.repo, &["worktree", "remove", "feat"]);
    let (_, dirty_err) = streams(&dirty);
    assert_eq!(
        dirty.status.code(),
        Some(0),
        "脏树默认 remove 应成功；stderr:\n{dirty_err}"
    );
    assert!(!tree.exists(), "remove 后树目录应消失：{tree:?}");

    let branch = git(&sb.repo, &["branch", "--list", "worktree-feat"]);
    assert!(
        String::from_utf8_lossy(&branch.stdout).contains("worktree-feat"),
        "remove 应**保留**分支 worktree-feat"
    );

    // ② 提交后的树同样删，分支也保留。
    let (tree2, _) = create(&sb, "feat2");
    std::fs::write(tree2.join("README.md"), "wip\n").unwrap();
    let add = git(&tree2, &["add", "-A"]);
    assert!(add.status.success(), "树内 git add 应成功");
    let commit = git(&tree2, &["commit", "-q", "-m", "wip"]);
    assert!(
        commit.status.success(),
        "树内 git commit 应成功：{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let clean = run(&sb, &sb.repo, &["worktree", "remove", "feat2"]);
    let (_, clean_err) = streams(&clean);
    assert_eq!(
        clean.status.code(),
        Some(0),
        "干净树 remove 应 exit(0)；stderr:\n{clean_err}"
    );
    assert!(!tree2.exists(), "remove 后树目录应消失：{tree2:?}");
}

// F1 —— 干净树直接 remove；真实改动仍拒删

/// F1：`create` 只做 `git worktree add`，树天然干净 ⇒ 无需强制选项即可 `remove`；树内有真实未提交改动则仍被拒。
#[test]
fn clean_tree_removes_plainly_but_real_changes_refuse() {
    let sb = Sandbox::new("f1");
    init_repo(&sb.repo);
    // 主仓有非空的 `.yushan/skills/x`（空目录 git 看不见）—— 证明项目级配置既不妨碍建树/删树，也不会被搬进树里。
    let project = sb.repo.join(".yushan").join("skills").join("x");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("SKILL.md"), "x\n").unwrap();

    // ① 建树后直接删：树天然干净 ⇒ 一次 `git worktree remove` 即成功。
    let (tree, _) = create(&sb, "feat");
    assert!(
        std::fs::symlink_metadata(tree.join(".yushan")).is_err(),
        "树内不应有 `.yushan`（不建软链）：{tree:?}"
    );
    let st = git(&tree, &["status", "--porcelain"]);
    assert!(
        String::from_utf8_lossy(&st.stdout).trim().is_empty(),
        "新树应天然干净；status:\n{}",
        String::from_utf8_lossy(&st.stdout)
    );

    let clean = run(&sb, &sb.repo, &["worktree", "remove", "feat"]);
    let (_, clean_err) = streams(&clean);
    assert_eq!(
        clean.status.code(),
        Some(0),
        "干净树 remove 应 exit(0)；stderr:\n{clean_err}"
    );
    assert!(!tree.exists(), "remove 后树目录应消失：{tree:?}");
    let branch = git(&sb.repo, &["branch", "--list", "worktree-feat"]);
    assert!(
        String::from_utf8_lossy(&branch.stdout).contains("worktree-feat"),
        "remove 应**保留**分支 worktree-feat"
    );

    // ② 真实未提交改动 ⇒ 默认也删（D6：脏树不肯删＝永远占盘），分支仍保留。
    let (tree2, _) = create(&sb, "bug");
    std::fs::write(tree2.join("README.md"), "modified\n").unwrap();
    let dirty = run(&sb, &sb.repo, &["worktree", "remove", "bug"]);
    let (_, dirty_err) = streams(&dirty);
    assert_eq!(
        dirty.status.code(),
        Some(0),
        "脏树默认 remove 应成功；stderr:\n{dirty_err}"
    );
    assert!(!tree2.exists(), "remove 后树目录应消失：{tree2:?}");
}

/// `remove` 默认强制（D6）：不带 `--force` 也删脏树；`--force` 同样删；分支一律保留。
#[test]
fn remove_force_deletes_dirty_tree_and_keeps_branch() {
    let sb = Sandbox::new("remove-force");
    init_repo(&sb.repo);
    let (tree, _) = create(&sb, "dirty");
    std::fs::write(tree.join("README.md"), "discard me\n").unwrap();

    let plain = run(&sb, &sb.repo, &["wt", "rm", "dirty"]);
    let (_, plain_err) = streams(&plain);
    assert_eq!(
        plain.status.code(),
        Some(0),
        "不带 --force 也应删掉脏树；stderr:\n{plain_err}"
    );
    assert!(!tree.exists(), "删除后树目录应消失");
    let branch = git(&sb.repo, &["branch", "--list", "worktree-dirty"]);
    assert!(
        String::from_utf8_lossy(&branch.stdout).contains("worktree-dirty"),
        "也应保留分支"
    );

    // 显式 `--force` 同样删。
    let (tree2, _) = create(&sb, "dirty2");
    std::fs::write(tree2.join("README.md"), "discard me\n").unwrap();
    let forced = run(&sb, &sb.repo, &["wt", "rm", "dirty2", "--force"]);
    let (_, forced_err) = streams(&forced);
    assert_eq!(
        forced.status.code(),
        Some(0),
        "显式 --force 应删掉脏树；stderr:\n{forced_err}"
    );
    assert!(!tree2.exists(), "强制删除后树目录应消失");
}

// N8 —— attach 降级（不 panic）

/// N8：树不存在 / 非 git 目录时 `attach ghost -p hi` 不 panic、stderr 含警告，且继续走到启动路径（以 `No model configured` 早退作证）。
#[test]
fn n8_attach_degrades_without_panicking() {
    let sb = Sandbox::new("n8");

    // 情形一：在 git 仓内 attach 一棵不存在的树。
    init_repo(&sb.repo);
    let missing = run(&sb, &sb.repo, &["worktree", "attach", "ghost", "-p", "hi"]);
    let (_, m_err) = streams(&missing);
    assert!(
        m_err.contains("无法绑定工作树"),
        "树不存在应打降级警告；stderr:\n{m_err}"
    );
    assert!(!m_err.contains("panicked"), "降级不得 panic：\n{m_err}");
    assert_ne!(
        missing.status.code(),
        Some(101),
        "降级不得以 panic 收场：\n{m_err}"
    );
    assert!(
        m_err.contains("No model configured"),
        "降级后应继续走到启动路径（无凭证 ⇒ 早退）；stderr:\n{m_err}"
    );
    assert_eq!(
        missing.status.code(),
        Some(1),
        "无凭证早退应为 exit(1)；stderr:\n{m_err}"
    );

    // 情形二：在**非 git** 目录 attach。
    let nongit = run(&sb, &sb.plain, &["worktree", "attach", "ghost", "-p", "hi"]);
    let (_, n_err) = streams(&nongit);
    assert!(
        n_err.contains("无法绑定工作树"),
        "非 git 目录应打降级警告；stderr:\n{n_err}"
    );
    assert!(!n_err.contains("panicked"), "降级不得 panic：\n{n_err}");
    assert_ne!(
        nongit.status.code(),
        Some(101),
        "降级不得以 panic 收场：\n{n_err}"
    );
    assert_eq!(
        nongit.status.code(),
        Some(1),
        "无凭证早退应为 exit(1)；stderr:\n{n_err}"
    );
}

// N9 —— 退出行（session: + worktree:）

/// 回环地址上的极简成功 mock（200 + SSE），并记录请求体以断言回合跑在哪棵树里（系统提示首段是 `当前工作目录：<path>`）。
struct SseServer {
    port: u16,
    requests: Arc<std::sync::Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SseServer {
    fn start() -> Self {
        let listener =
            TcpListener::bind("127.0.0.1:0").expect("bind 回环 SSE mock（沙箱可能禁止 bind）");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests_thread = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let sse = success_sse();
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve_sse_once(stream, &sse, &requests_thread);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    /// api_base（code 会在其后追加 `/chat/completions`）。
    fn api_base(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    /// 已捕获的请求体（不含头）。
    fn bodies(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for SseServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 一段最简成功 SSE（逐字照搬 `session_cli.rs::success_sse` 的帧形状）。
fn success_sse() -> String {
    let mut sse = String::new();
    sse.push_str(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
    );
    sse.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
    sse.push_str("data: [DONE]\n\n");
    sse
}

fn headers_content_length(header_bytes: &[u8]) -> usize {
    let text = String::from_utf8_lossy(header_bytes);
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.eq_ignore_ascii_case("content-length") {
            return value.trim().parse::<usize>().unwrap_or(0);
        }
    }
    0
}

/// 读一个请求（行 + 头 + body），记录 body，回 200 + SSE 后关闭。
fn serve_sse_once(
    mut stream: std::net::TcpStream,
    sse: &str,
    requests: &Arc<std::sync::Mutex<Vec<String>>>,
) -> std::io::Result<()> {
    // macOS/BSD 上 `accept()` 的连接会继承监听 socket 的 O_NONBLOCK，显式复位。
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let mut raw = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&tmp[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let content_length = headers_content_length(&raw[..header_end]);
    while raw.len() < header_end + content_length {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&tmp[..n]);
    }

    // 记录 body：U6 断言系统提示里的 cwd 就是新树。
    let body = String::from_utf8_lossy(&raw[header_end..]).into_owned();
    requests.lock().unwrap().push(body);

    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        sse.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(sse.as_bytes())?;
    stream.flush()
}

/// N9：`-p` 的 stderr 不含 `session:` / `worktree:` 收尾行（管道调用只要结果），而会话 meta 仍记录工作树。
#[test]
fn n9_exit_lines_report_worktree_only_when_attached() {
    let server = SseServer::start();
    let sb = Sandbox::new("n9");
    init_repo(&sb.repo);
    let _ = create(&sb, "feat");

    let api_base = server.api_base();

    // worktree 会话：attach 到树后跑 `-p`。
    let mut cmd = command(&sb, &sb.repo);
    cmd.args(["worktree", "attach", "feat", "-p", "hi"]);
    with_mock(&sb, &api_base);
    let out = run_cmd(cmd, &["worktree", "attach", "feat", "-p", "hi"]);
    let (stdout, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "成功回合应 exit(0)；stderr:\n{stderr}"
    );
    assert!(
        stdout.contains("hi"),
        "stdout 应为模型文本；stdout:\n{stdout:?}"
    );
    assert!(
        !stderr.contains("session: ") && !stderr.contains("worktree: "),
        "非 TTY 不得打收尾行：\n{stderr}"
    );

    // 落盘事实：唯一会话文件的 meta 记录了 attach 的树。
    let sessions = session_files(&sb.sessions);
    assert_eq!(sessions.len(), 1, "成功回合应落一个会话文件：{sessions:?}");
    let content = std::fs::read_to_string(&sessions[0]).unwrap();
    let first = content.lines().next().expect("首行应存在");
    assert!(
        first.contains("\"workspace\"") && first.contains("feat"),
        "attach 会话的 meta 应记录树：\n{first}"
    );

    // 非 worktree 会话：`-p` 直跑 ⇒ meta 不带 workspace。
    let mut cmd = command(&sb, &sb.repo);
    cmd.args(["-p", "hi"]);
    with_mock(&sb, &api_base);
    let out = run_cmd(cmd, &["-p", "hi"]);
    let (_, plain_err) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "成功回合应 exit(0)；stderr:\n{plain_err}"
    );
    assert!(
        !plain_err.contains("session: ") && !plain_err.contains("worktree: "),
        "非 TTY 不得打收尾行：\n{plain_err}"
    );
    let sessions = session_files(&sb.sessions);
    assert_eq!(sessions.len(), 2, "两个回合各一个会话文件：{sessions:?}");
    let plain = sessions
        .iter()
        .find(|p| !std::fs::read_to_string(p).unwrap().contains("feat"))
        .expect("应有一个未 attach 的会话文件");
    let first = std::fs::read_to_string(plain).unwrap();
    let first = first.lines().next().unwrap();
    // 键**恒存在**，只是值为 `null`（「未绑定树」与「没这个字段」在 meta 里同义）。
    assert!(
        first.contains("\"workspace\":null"),
        "非 worktree 会话的 meta 应显式无 workspace：\n{first}"
    );
}

// A1 —— attach 的项目配置缺失警告

/// A1：主仓有 `.yushan/` ⇒ attach 成功后向 stderr 打缺失警告（在注入后、模型装配前）；无 `.yushan/` ⇒ 不打任何警告。
#[test]
fn attach_warns_when_main_repo_has_project_config_only() {
    // 情形一：主仓有项目级配置（`.yushan/skills/x`）⇒ 打警告。
    let sb = Sandbox::new("attach_cfg_yes");
    init_repo(&sb.repo);
    let cfg = sb.repo.join(".yushan").join("skills").join("x");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("SKILL.md"), "x\n").unwrap();
    let _ = create(&sb, "feat");

    let out = run(&sb, &sb.repo, &["worktree", "attach", "feat", "-p", "hi"]);
    let (_, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "无凭证应早退 exit(1)；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("本会话中不可见"),
        "主仓有 `.yushan/` 时 attach 应打缺失警告；stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("panicked"),
        "警告路径不得 panic：\n{stderr}"
    );

    // 情形二：主仓无 `.yushan/` ⇒ 不打。
    let sb2 = Sandbox::new("attach_cfg_no");
    init_repo(&sb2.repo);
    let _ = create(&sb2, "feat");

    let out = run(&sb2, &sb2.repo, &["worktree", "attach", "feat", "-p", "hi"]);
    let (_, stderr2) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "无凭证应早退 exit(1)；stderr:\n{stderr2}"
    );
    assert!(
        !stderr2.contains("本会话中不可见"),
        "主仓无 `.yushan/` 时**不得**打缺失警告；stderr:\n{stderr2}"
    );
}

// U3 —— --resume 恢复到会话记录的工作树

/// 给 mock 回合注入回环凭证（成功回合才会走 `persist_single_turn`）。
fn with_mock(sb: &Sandbox, api_base: &str) {
    write_config(sb, DebugEnv::Off, Some(api_base));
}

/// 建树 → `worktree attach <name> -p hi` 跑一个成功回合 ⇒（会话 id，树路径）；成功回合是前提，meta 只在 `persist_single_turn` 里写。
fn attach_and_run(sb: &Sandbox, name: &str, api_base: &str) -> (String, PathBuf) {
    let (tree, _) = create(sb, name);
    let mut cmd = command(sb, &sb.repo);
    cmd.args(["worktree", "attach", name, "-p", "hi"]);
    with_mock(sb, api_base);
    let out = run_cmd(cmd, &["worktree", "attach", name, "-p", "hi"]);
    let (_, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "attach -p 成功回合应 exit(0)；stderr:\n{stderr}"
    );
    // 会话文件从落盘目录取：非 TTY 下不再有 `session: <id>` 提示行（ADR-0067）。
    let sessions = session_files(&sb.sessions);
    assert_eq!(sessions.len(), 1, "成功回合应落一个会话文件：{sessions:?}");
    let id = sessions[0]
        .file_stem()
        .and_then(|s| s.to_str())
        .expect("会话文件名即 id")
        .to_string();
    (id, tree)
}

/// U3-①②：attach 会话成功回合后 meta 记录了树路径；随后不带 attach 的 `--resume <id>` 回到该树并告知。
#[test]
fn u3_resume_restores_recorded_worktree() {
    let server = SseServer::start();
    let sb = Sandbox::new("u3_restore");
    init_repo(&sb.repo);
    let api_base = server.api_base();

    let (id, tree) = attach_and_run(&sb, "feat", &api_base);

    // ① meta 记录了该树路径。
    let meta_path = sb.sessions.join(format!("{id}.jsonl"));
    let content = std::fs::read_to_string(&meta_path).expect("会话文件应存在");
    let first = content.lines().next().expect("首行应存在");
    assert!(
        first.contains("\"workspace\""),
        "meta 应含 workspace 键：\n{first}"
    );
    assert!(
        first.contains(&json_path(&tree)),
        "meta 应记录树路径 {}：\n{first}",
        tree.display()
    );

    // ② 不带 attach 的 `--resume <id>` ⇒ 恢复回该树（cwd 从共享仓出发，证明是恢复而非沿用 cwd）。
    let mut cmd = command(&sb, &sb.repo);
    cmd.args(["-p", "--resume", &id, "hi"]);
    with_mock(&sb, &api_base);
    let out = run_cmd(cmd, &["-p", "--resume", &id, "hi"]);
    let (_, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "恢复回合应 exit(0)；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("已恢复到工作树：feat"),
        "应告知恢复到工作树：\n{stderr}"
    );
    assert!(
        !stderr.contains("worktree: feat"),
        "非 TTY 不得打退出行（ADR-0067），恢复事实由下面的 meta 与 cwd 取证：\n{stderr}"
    );
}

/// U3-③：记录的工作树被删除后 `--resume <id>` ⇒ 明确告知「已不存在」、不崩，并按共享工作区继续把回合跑完（退出码 0）。
#[test]
fn u3_resume_reports_missing_recorded_worktree() {
    let server = SseServer::start();
    let sb = Sandbox::new("u3_missing");
    init_repo(&sb.repo);
    let api_base = server.api_base();

    let (id, tree) = attach_and_run(&sb, "feat", &api_base);

    // 删掉整棵工作树后再 resume。
    std::fs::remove_dir_all(&tree).expect("删树应成功");
    assert!(!tree.is_dir(), "树应已删除：{tree:?}");

    let mut cmd = command(&sb, &sb.repo);
    cmd.args(["-p", "--resume", &id, "hi"]);
    with_mock(&sb, &api_base);
    let out = run_cmd(cmd, &["-p", "--resume", &id, "hi"]);
    let (_, stderr) = streams(&out);
    assert!(!stderr.contains("panicked"), "缺失树不得 panic：\n{stderr}");
    assert_ne!(
        out.status.code(),
        Some(101),
        "缺失树不得以 panic 收场：\n{stderr}"
    );
    assert!(
        stderr.contains("记录的工作树已不存在"),
        "应告知记录的工作树已不存在：\n{stderr}"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "回合仍应在共享工作区跑完（exit 0）；stderr:\n{stderr}"
    );
}

/// **U3-④**：显式 `attach` 与 meta 记录**冲突**时显式者优先，并说明二者不同。
#[test]
fn u3_explicit_attach_wins_over_recorded_worktree() {
    let server = SseServer::start();
    let sb = Sandbox::new("u3_conflict");
    init_repo(&sb.repo);
    let api_base = server.api_base();

    // 先在 `feat` 树里跑一个会话（记录工作树 = feat）。
    let (id, _feat) = attach_and_run(&sb, "feat", &api_base);

    // 再显式 attach 到另一棵树 `bug` 并 resume 同一会话。
    let _ = create(&sb, "bug");
    let mut cmd = command(&sb, &sb.repo);
    cmd.args(["worktree", "attach", "bug", "-p", "--resume", &id, "hi"]);
    with_mock(&sb, &api_base);
    let out = run_cmd(
        cmd,
        &["worktree", "attach", "bug", "-p", "--resume", &id, "hi"],
    );
    let (_, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "成功回合应 exit(0)；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("已按显式指定的工作树使用"),
        "显式指定与记录不同时应说明：\n{stderr}"
    );
    // 显式指定优先：落盘 meta 的 `workspace` 已改写为 `bug`（退出行在非 TTY 静默）；必须按字段判 —— `cwd` 是会话归属目录，整行本身就含 `feat`。
    let sessions = session_files(&sb.sessions);
    let content = std::fs::read_to_string(&sessions[0]).unwrap();
    let first = content.lines().next().expect("首行应存在");
    let meta: serde_json::Value = serde_json::from_str(first).expect("首行应是 meta JSON");
    let workspace = meta.get("workspace").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        workspace.contains("bug"),
        "显式 attach 的树应胜出并写进 meta.workspace：\n{first}"
    );
    let cwd = meta.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        cwd.contains("feat"),
        "cwd 是归属目录，首跑在 feat 树里 ⇒ 不应被这次 --resume 改写：\n{first}"
    );
    assert!(
        !stderr.contains("worktree: "),
        "非 TTY 不得打退出行：\n{stderr}"
    );
}

// U5-4a —— 陈旧登记的 prune（rm -rf 后同名 create 执行 prune）

/// U5-4a：建树后直接 `rm -rf` 树目录（git 仍持有陈旧登记），再 `create` 同名 —— 只钉 prune 副作用：陈旧登记被清、且错误提示落在「分支已存在」一侧。
#[test]
fn create_prunes_stale_registration_after_dir_removed() {
    let sb = Sandbox::new("u5_prune");
    init_repo(&sb.repo);

    let (tree, _) = create(&sb, "feat");
    assert!(tree.is_dir(), "树应建成：{tree:?}");

    // ② 直接删目录（不走 remove ⇒ git 仍登记该落点）。
    std::fs::remove_dir_all(&tree).unwrap();
    assert!(!tree.exists(), "树目录应已删除：{tree:?}");

    // ③ 再 create 同名 ⇒ 走 is_stale_registration 分支（prune 后重试，但分支仍在 ⇒ 仍失败）。
    let out = run(&sb, &sb.repo, &["worktree", "create", "feat"]);
    let (_, stderr) = streams(&out);
    assert_ne!(
        out.status.code(),
        Some(0),
        "同名分支仍在 ⇒ create 应失败；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("创建 worktree 失败"),
        "应给出失败提示：\n{stderr}"
    );
    assert!(
        stderr.contains("请换一个名字"),
        "失败原因应落在「分支已存在 ⇒ 换名」一侧：\n{stderr}"
    );

    // prune 生效：陈旧登记已从 git 清除（落点不再出现在 worktree list）。
    let list = git(&sb.repo, &["worktree", "list", "--porcelain"]);
    let listed = String::from_utf8_lossy(&list.stdout).into_owned();
    let want = canonical(&tree);
    let still_registered = listed
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .any(|p| canonical(Path::new(p.trim())) == want);
    assert!(
        !still_registered,
        "陈旧登记应已被 create 内部的 `git worktree prune` 清除：\n{listed}"
    );
}

// U5-4b —— 在 linked worktree 内取主仓根（--git-common-dir，非 --show-toplevel）

/// U5-4b：在树内跑 `worktree list` ⇒ 仓库头是主仓（关系名 `YuShan`、根 = 主仓），且能列到该树；树内 attach 同一棵树也不降级。
#[test]
fn main_repo_is_resolved_from_inside_linked_worktree() {
    let sb = Sandbox::new("u5_mainrepo");
    init_repo(&sb.repo);
    let (tree, _) = create(&sb, "feat");

    // 在树内跑 list。
    let out = run(&sb, &tree, &["worktree", "list"]);
    let (stdout, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "树内 list 应 exit(0)；stderr:\n{stderr}"
    );

    let main = canonical(&sb.repo);
    assert!(
        stderr.contains("仓库：YuShan（"),
        "仓库头应为主仓（名 YuShan），不是树根派生名：\n{stderr}"
    );
    assert!(
        stderr.contains(main.to_str().unwrap()),
        "仓库头应给出主仓根 {}：\n{stderr}",
        main.display()
    );
    assert!(
        stdout.contains("feat\t"),
        "树内 list 应列到该树（证明落点按主仓分量算）：\n{stdout}"
    );
    assert!(
        !stderr.contains("仓库：feat"),
        "仓库名不得是树根派生的 `feat`：\n{stderr}"
    );

    // 树内 attach 同一棵已存在的树：目标解析应成功（不降级）。
    let out = run(&sb, &tree, &["worktree", "attach", "feat", "-p", "hi"]);
    let (_, a_err) = streams(&out);
    assert!(
        !a_err.contains("无法绑定工作树"),
        "树内 attach 已存在的树不应降级：\n{a_err}"
    );
}

// U5-4c —— 无参 attach 的 0 棵 / 2 棵候选提示

/// U5-4c：无参 `attach` 在 0 棵时提示「先 create」、2 棵时逐行列出候选；两者都降级为共享工作区启动（不 panic、无凭证下 exit 1）。
#[test]
fn no_arg_attach_reports_zero_and_two_candidates() {
    let sb = Sandbox::new("u5_noarg");
    init_repo(&sb.repo);

    // 0 棵：提示先 create。
    let zero = run(&sb, &sb.repo, &["worktree", "attach", "-p", "hi"]);
    let (_, zero_err) = streams(&zero);
    assert!(
        zero_err.contains("无法绑定工作树"),
        "无参 attach 应降级告警：\n{zero_err}"
    );
    assert!(
        zero_err.contains("还没有工作树") && zero_err.contains("worktree create"),
        "0 棵时应提示先 `worktree create`：\n{zero_err}"
    );
    assert_eq!(
        zero.status.code(),
        Some(1),
        "无凭证应早退 exit(1)：\n{zero_err}"
    );

    // 2 棵：列出两个候选（名字 + 路径）。
    let (feat, _) = create(&sb, "feat");
    let (bug, _) = create(&sb, "bug");
    let two = run(&sb, &sb.repo, &["worktree", "attach", "-p", "hi"]);
    let (_, two_err) = streams(&two);
    assert!(
        two_err.contains("无法绑定工作树"),
        "无参 attach（2 棵）应降级告警：\n{two_err}"
    );
    assert!(
        two_err.contains("有 2 个工作树"),
        "应说明候选数量：\n{two_err}"
    );
    for (name, path) in [("feat", &feat), ("bug", &bug)] {
        assert!(two_err.contains(name), "候选应含名字 `{name}`：\n{two_err}");
        let p = canonical(path);
        assert!(
            two_err.contains(p.to_str().unwrap()),
            "候选应含路径 {}：\n{two_err}",
            p.display()
        );
    }
    assert_eq!(
        two.status.code(),
        Some(1),
        "无凭证应早退 exit(1)：\n{two_err}"
    );
}

// U6 —— create 即启动（建树后直接以新树为工作区跑，无需 attach）

/// U6：`worktree create feat -p hi` 建树并直接在新树里跑成功回合 —— 请求体的 `当前工作目录` 必须是新树。
#[test]
fn create_launches_session_in_the_new_tree() {
    let server = SseServer::start();
    let sb = Sandbox::new("u6_create_run");
    init_repo(&sb.repo);
    let api_base = server.api_base();

    let mut cmd = command(&sb, &sb.repo);
    cmd.args(["worktree", "create", "feat", "-p", "hi"]);
    with_mock(&sb, &api_base);
    let out = run_cmd(cmd, &["worktree", "create", "feat", "-p", "hi"]);
    let (stdout, stderr) = streams(&out);

    assert_eq!(
        out.status.code(),
        Some(0),
        "create -p 成功回合应 exit(0)；stderr:\n{stderr}"
    );
    assert!(
        stdout.contains("hi"),
        "stdout 应为模型文本；stdout:\n{stdout:?}"
    );
    // 建树告知不进 stderr（非 TTY 不吐面向人的告知行），但树确实建在受管目录下（`<仓库根>/.yushan/worktree/<名>`）。
    let tree = canonical(&sb.repo.join(".yushan").join("worktree").join("feat"));
    assert!(tree.is_dir(), "树应已建出：{tree:?}");
    assert!(
        !tree.starts_with(&sb.trees),
        "树不得再落在 `[paths].worktrees` 下：{tree:?}"
    );
    assert!(
        !stderr.contains("worktree: feat") && !stderr.contains("路径："),
        "非 TTY 不得打建树告知：\n{stderr}"
    );
    assert!(
        !stderr.contains("下一步："),
        "create 已直接启动，不该再提示 attach：\n{stderr}"
    );

    // 系统提示首段的 cwd 就是新树 ⇒ 回合确实跑在树里。
    let bodies = server.bodies();
    assert!(!bodies.is_empty(), "mock 应至少收到一个请求");
    let cwd_line = format!("当前工作目录：{}", json_path(&tree));
    assert!(
        bodies.iter().any(|b| b.contains(&cwd_line)),
        "请求体的系统提示应声明工作区为 {}；实际请求体：\n{}",
        tree.display(),
        bodies.join("\n---\n")
    );

    // meta 同样记录了新树（退出后 `--resume` 回到同一棵树）。\n    // 会话文件从落盘目录取：非 TTY 下不再有 `session: <id>` 提示行。
    let sessions = session_files(&sb.sessions);
    assert_eq!(sessions.len(), 1, "成功回合应落一个会话文件：{sessions:?}");
    let meta_path = &sessions[0];
    let content = std::fs::read_to_string(meta_path).expect("会话文件应存在");
    let first = content.lines().next().expect("首行应存在");
    assert!(
        first.contains(&json_path(&tree)),
        "meta 应记录新树路径 {}：\n{first}",
        tree.display()
    );
}

/// U6b：非终端环境下 `create` 不起 TUI，打印建树结果后 exit 0 —— CI / 脚本里 `create` 必须可用。
#[test]
fn create_without_tty_stays_headless() {
    let sb = Sandbox::new("u6_no_tty");
    init_repo(&sb.repo);

    let out = run(&sb, &sb.repo, &["worktree", "create", "feat"]);
    let (stdout, stderr) = streams(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "非终端环境 create 应 exit(0)；stderr:\n{stderr}"
    );
    assert!(stdout.is_empty(), "非终端 create 不写 stdout：{stdout:?}");
    assert!(
        stderr.contains("未启动 TUI"),
        "应说明非终端环境未启 TUI：\n{stderr}"
    );
    assert!(
        !stderr.contains("panicked"),
        "降级路径不得 panic：\n{stderr}"
    );
    assert!(
        !stderr.contains("No model configured"),
        "非终端 create 不应走到模型装配（纯建树后早退）：\n{stderr}"
    );
}
