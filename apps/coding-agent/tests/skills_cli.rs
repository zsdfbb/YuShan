//! T14：skill 启动期诊断的 CLI 级去向 —— 无凭证、零成本、可离线（`ensure_configured` 在打 `No model configured` 后 `exit(1)`，故 stdout 上任何字节都只能是诊断漏到了错误的流）。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// 子进程退出上限。正常路径毫秒级返回；超时 = 挂起 = panic。
const CHILD_TIMEOUT: Duration = Duration::from_secs(30);

/// 进程内唯一临时目录：原子序号 + `process::id()`（`SystemTime::as_nanos()` 在 macOS 只到微秒级，并行会撞名互删）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_skills_cli_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 在 `<root>/<command>/SKILL.md` 落一份 skill（`root` 即某个 `.yushan/skills`）。
fn write_skill(root: &Path, command: &str, content: &str) {
    let dir = root.join(command);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), content).unwrap();
}

/// 三条 root：项目级 `<ws>/.yushan/skills`、用户级 `<home>/.yushan/skills`，以及一个空 PATH 目录（把 toolset 降级提示钉成常量）。
struct Roots {
    workspace: PathBuf,
    home: PathBuf,
    path_dir: PathBuf,
}

impl Roots {
    fn new(tag: &str) -> Self {
        Self {
            workspace: unique_dir(&format!("{tag}_ws")),
            home: unique_dir(&format!("{tag}_home")),
            path_dir: unique_dir(&format!("{tag}_path")),
        }
    }

    fn project_skills(&self) -> PathBuf {
        self.workspace.join(".yushan").join("skills")
    }

    fn user_skills(&self) -> PathBuf {
        self.home.join(".yushan").join("skills")
    }

    fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.workspace);
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.path_dir);
    }
}

/// 所有用例共用的隔离（全部 per-child，不碰父进程 env）：清模型侧 `YUSHAN_*` 以保住早退断言，清 web 侧与 PATH 只为让 stderr 内容完全由被测变量决定。
fn isolate(cmd: &mut Command, roots: &Roots) {
    cmd.current_dir(&roots.workspace)
        .env_remove("YUSHAN_LOG_DIR")
        .env("YUSHAN_DEBUG", "0")
        .env("HOME", &roots.home)
        .env("PATH", &roots.path_dir)
        .env_remove("USERPROFILE")
        // ③ 模型侧
        .env_remove("YUSHAN_API_BASE")
        .env_remove("YUSHAN_API_KEY")
        .env_remove("YUSHAN_MODEL")
        .env_remove("YUSHAN_SESSIONS_DIR")
        .env_remove("YUSHAN_CHANNEL_CAPACITY")
        // ④ web 侧
        .env_remove("YUSHAN_SEARCH_SEARXNG_URL")
        .env_remove("YUSHAN_SEARCH_TAVILY_KEY")
        // Tavily 的生态通用名：产品会作为回退读取，不清则随开发机 shell 漂移。
        .env_remove("TAVILY_API_KEY")
        .env_remove("YUSHAN_SEARCH_DEEPSEEK_KEY")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("YUSHAN_SEARCH_BOCHA_KEY")
        .env_remove("YUSHAN_SEARCH_FIRECRAWL_KEY")
        .env_remove("YUSHAN_FETCHED_DIR");
}

/// 跑一次被测二进制（**套 timeout**）。挂起 → panic（带已捕获输出），而非测试挂死。
fn run_guarded(argv: &[&str], roots: &Roots) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ys-coding-agent"));
    cmd.args(argv);
    isolate(&mut cmd, roots);

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });

    match rx.recv_timeout(CHILD_TIMEOUT) {
        Ok(out) => out.expect("spawn ys-coding-agent"),
        Err(_) => panic!(
            "ys-coding-agent {argv:?} 在 {CHILD_TIMEOUT:?} 内未退出 = 挂起\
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

/// skill 诊断的判别集：刻意不用裸 `skill` —— R5 窗口警告里有「或给部分 skill 标 `disable-model-invocation`」，会让「无 skills 目录」用例随机变红。
const SKILL_DIAG_MARKERS: [&str; 4] = ["skill /", "SKILL.md", "遮蔽", "frontmatter"];

/// 返回 stderr 里命中的 skill 诊断锚点（空 = 一条都没有）。
fn skill_markers_in(stderr: &str) -> Vec<&'static str> {
    SKILL_DIAG_MARKERS
        .iter()
        .copied()
        .filter(|m| stderr.contains(m))
        .collect()
}

/// 用例 1：`-p` 下两类 skill 诊断（同名遮蔽 + 非法值丢弃）都必须出现在 stderr，且 stdout 为空；无凭证下 `exit(1)` 一并证明诊断来自启动期。
#[test]
fn cli_skill_diagnostics_go_to_stderr_in_print_mode() {
    let roots = Roots::new("print");

    // ① 项目级 proj-x（合法）
    write_skill(
        &roots.project_skills(),
        "proj-x",
        "---\nname: proj-x\ndescription: 项目级描述\n---\n项目正文\n",
    );
    // ① 用户级同名 proj-x（合法）⇒ 触发遮蔽诊断
    write_skill(
        &roots.user_skills(),
        "proj-x",
        "---\nname: proj-x\ndescription: 用户级描述\n---\n用户正文\n",
    );
    // ② 项目级 broken-y（description 是流集合 ⇒ 字段被丢 ⇒ 诊断）
    write_skill(
        &roots.project_skills(),
        "broken-y",
        "---\nname: broken-y\ndescription: [bad\n---\n正文\n",
    );

    let out = run_guarded(&["-p", "hi"], &roots);
    let (stdout, stderr) = streams(&out);

    // 诊断**必须**在 stderr 上（两条路径各钉一条，且点名到 command）。
    assert!(
        stderr.contains("skill /proj-x"),
        "stderr 应含 proj-x 的遮蔽诊断（命令名 = 目录名）；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("级遮蔽"),
        "遮蔽诊断应说明谁遮蔽谁；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("SKILL.md"),
        "遮蔽诊断应给出胜者路径（保留 …/SKILL.md）；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("skill /broken-y"),
        "stderr 应含 broken-y 的非法值诊断；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("已丢弃"),
        "非法值诊断应说明字段已被丢弃；stderr:\n{stderr}"
    );

    // 诊断**不得**落在 stdout：`-p` 的 stdout 是给用户看的模型文本流。
    assert!(
        stdout.is_empty(),
        "启动期诊断不得写 stdout（--json 上是逐行 Envelope，-p 上是模型文本）；\
         stdout:\n{stdout:?}"
    );

    // 前端（无模型配置）应已正常走到早退 ⇒ 佐证诊断来自**启动期**。
    assert!(!out.status.success(), "无模型配置应非零退出");
    assert!(
        stderr.contains("No model configured"),
        "进程应走到「无模型配置」早退；stderr:\n{stderr}"
    );

    roots.cleanup();
}

/// 用例 2：`--json` 的 stdout 纯净性 —— 条件与用例 1 相同、只换模式，故任何非 JSON 的 stdout 行都只能是泄漏。
#[test]
fn cli_json_stdout_stays_pure_json_when_skill_diagnostics_fire() {
    let roots = Roots::new("json");
    write_skill(
        &roots.project_skills(),
        "proj-x",
        "---\nname: proj-x\ndescription: 项目级描述\n---\n项目正文\n",
    );
    write_skill(
        &roots.user_skills(),
        "proj-x",
        "---\nname: proj-x\ndescription: 用户级描述\n---\n用户正文\n",
    );
    write_skill(
        &roots.project_skills(),
        "broken-y",
        "---\nname: broken-y\ndescription: [bad\n---\n正文\n",
    );

    let out = run_guarded(&["--json", "hi"], &roots);
    let (stdout, stderr) = streams(&out);

    // 先证明本轮确实产出了 skill 诊断，否则下面的纯 JSON 断言会退化成空转。
    assert!(
        stderr.contains("skill /proj-x") && stderr.contains("skill /broken-y"),
        "本用例的前置：两个 skill 诊断必须已在 stderr 上出现（否则断言空转）；\
         stderr:\n{stderr}"
    );

    // 1. stdout 的每一非空行都必须是合法 JSON。
    for (index, line) in stdout.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if let Err(err) = serde_json::from_str::<serde_json::Value>(line) {
            panic!(
                "--json 的 stdout 第 {index} 行不是合法 JSON（诊断/日志泄漏进了事件流）：\
                 {err}\n该行原文：{line:?}\n完整 stdout:\n{stdout}"
            );
        }
    }

    // 2. 且 stdout 应当**一行都没有**（无模型 ⇒ 无 turn ⇒ 无事件）。
    assert!(
        stdout.is_empty(),
        "--json 的 stdout 必须是纯 Envelope 流，任何非 JSON 字节都是泄漏；stdout:\n{stdout:?}"
    );

    assert!(!out.status.success(), "无模型配置应非零退出");
    assert!(
        stderr.contains("No model configured"),
        "进程应走到「无模型配置」早退；stderr:\n{stderr}"
    );

    roots.cleanup();
}

/// 用例 3：没有 skills 目录（不存在或空）⇒ 零 skill 诊断、两次 stderr 逐字节相同。
#[test]
fn cli_no_skill_diagnostics_when_skills_dir_absent_or_empty() {
    let roots = Roots::new("noskills");

    // 跑 A：工作区里没有 `.yushan/skills`。
    assert!(
        !roots.project_skills().exists(),
        "前置：本用例**不得**替项目级建出 skills 目录"
    );
    let a = run_guarded(&["-p", "hi"], &roots);
    let (a_stdout, a_stderr) = streams(&a);

    // 跑 B：建一个**空**的 `.yushan/skills`，同一工作区、同一 HOME、同一 PATH。
    std::fs::create_dir_all(roots.project_skills()).unwrap();
    let b = run_guarded(&["-p", "hi"], &roots);
    let (b_stdout, b_stderr) = streams(&b);

    // 1. 两次都不该有 skill 诊断。
    assert!(
        skill_markers_in(&a_stderr).is_empty(),
        "没有 skills 目录时不得有 skill 诊断，命中 {:?}；stderr:\n{a_stderr}",
        skill_markers_in(&a_stderr)
    );
    assert!(
        skill_markers_in(&b_stderr).is_empty(),
        "空 skills 目录时不得有 skill 诊断，命中 {:?}；stderr:\n{b_stderr}",
        skill_markers_in(&b_stderr)
    );

    // 2. stdout 皆空（诊断同样不得改道）。
    assert!(a_stdout.is_empty(), "stdout 应为空；stdout:\n{a_stdout:?}");
    assert!(b_stdout.is_empty(), "stdout 应为空；stdout:\n{b_stdout:?}");

    // 3. 「行为不变」：两次 stderr 逐字节相同（早退提示也一并比对）。
    assert_eq!(
        a_stderr, b_stderr,
        "「空 skills 目录」必须与「没有 skills 目录」行为完全一致"
    );
    assert!(
        a_stderr.contains("No model configured"),
        "两次都应走到早退（否则比对的是别的东西）；stderr:\n{a_stderr}"
    );
    assert_eq!(a.status.success(), b.status.success(), "两次退出状态应一致");

    roots.cleanup();
}
