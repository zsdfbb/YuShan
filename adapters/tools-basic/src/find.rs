//! `find` —— 按 glob 找文件：`fd`（`--glob`）优先，否则降级 `find`；直接 spawn 二进制、argv 总带路径、上限判 stdout 长度。

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use ys_core::ToolResult;
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec, append_notices};

use crate::exec::{Bounded, SearchBackends, Stop, run_bounded};
use crate::launch::Exec;
use crate::search::{BYTE_CAP, DEADLINE, EXCLUDED_DIRS, relativize};
use crate::workspace_path::{absolute_notice, attach_notice};

/// 一次调用返回的**结果条数**上限。
const DEFAULT_LIMIT: usize = 1000;

pub struct FindTool {
    workspace: PathBuf,
    /// **注入**的探测结果（不在工具内部调 `detect()`）。
    backends: SearchBackends,
    /// 执行器（`unsandboxed` 默认 = 直通路径）；沙箱探测结果由装配处经 [`FindTool::with_exec`] 注入。
    exec: Exec,
}

impl FindTool {
    pub fn new(workspace: PathBuf, backends: SearchBackends) -> Self {
        Self {
            workspace,
            backends,
            exec: Exec::unsandboxed(),
        }
    }

    /// 注入执行器 —— 沙箱可用时每条搜索命令走沙箱，否则与默认的直通路径等价。
    pub fn with_exec(mut self, exec: Exec) -> Self {
        self.exec = exec;
        self
    }

    /// 工具描述里的后端句（「遵不遵守 `.gitignore`」取决于当下探测到的后端，不得写死）。
    fn backend_note(&self) -> &'static str {
        if self.backends.fd.is_some() {
            "有 fd 时遵从 .gitignore"
        } else if self.backends.where_exe.is_some() {
            "Windows 回退（where /r）不遵从 .gitignore，且只支持 basename 通配（不含 `/`）"
        } else {
            "POSIX 回退（find）不遵从"
        }
    }
}

#[async_trait::async_trait]
impl Tool for FindTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "find",
            format!(
                "按 glob 模式搜文件。返回相对搜索目录的匹配路径。\
                 {}。\
                 它跳过 .git、target、node_modules 与 .venv 等目录。\
                 最多返回 `limit` 条（默认 1000）。\
                 上限 2000 行 / 50KB。",
                self.backend_note()
            ),
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "匹配文件的 glob 模式。例如 '*.ts'、'**/*.json' 或 'src/**/*.spec.ts'" },
                    "path": { "type": "string", "description": "要搜索的目录（默认是 workspace 根）。相对路径相对 workspace 根解析。" },
                    "limit": { "type": "number", "description": "最多返回多少条（默认 1000）" }
                },
                "required": ["pattern"]
            }),
        )
    }

    /// 只读工具：同批内可与其它只读工具并发（批内**每一个**都为 `true` 才走并行）。
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("缺少 'pattern'".into()))?;
        let path = input["path"].as_str().unwrap_or(".");
        let path_notice = absolute_notice("find", path, &self.workspace);
        // `limit` 至少为 1：0 会让「已截断」判定恒真、并产出 `Use limit=0 for more` 这类废话。
        let limit = (input["limit"].as_u64().unwrap_or(DEFAULT_LIMIT as u64) as usize).max(1);

        let search_root = self.workspace.join(path);

        let (label, prog, argv) = match &self.backends.fd {
            Some(fd) => ("fd", fd.clone(), fd_argv(pattern, &search_root, limit)),
            // 没有 fd ⇒ 先看 Windows 自带的 `where /r`（比 POSIX 候选更可能真的存在）。
            None => match &self.backends.where_exe {
                Some(where_exe) => {
                    // `where /r` 只按 basename 通配匹配，带 `/` 的深度 glob 它不认（实测直接 rc=1）。
                    if pattern.contains('/') {
                        return Ok(attach_notice(
                            ToolResult::text(
                                format!(
                                    "pattern '{pattern}' contains '/' which `where /r` (the Windows \
                                     fallback) cannot express — it matches basenames only. Retry with a \
                                     basename glob (e.g. '*.rs'), or install fd for path-aware globs."
                                ),
                                true,
                            ),
                            path_notice.as_deref(),
                        ));
                    }
                    (
                        "where",
                        where_exe.clone(),
                        where_argv(pattern, &search_root),
                    )
                }
                None => (
                    "find",
                    PathBuf::from("find"),
                    find_argv(pattern, &search_root),
                ),
            },
        };

        let bounded = run_bounded(
            &prog,
            &argv,
            &self.workspace,
            BYTE_CAP,
            DEADLINE,
            ctx.boundary,
            &self.exec,
        )
        .await?;

        Ok(attach_notice(
            build_result(&bounded, &search_root, limit, label, &prog),
            path_notice.as_deref(),
        ))
    }
}

/// `where /r <搜索根> <basename 通配>`。两个与 `fd` 不同的语义（实测）：只支持 basename 通配（含 `/` 的深度 glob 返回 rc=1）；会走遍整棵树（包括 `.git` / `target`）⇒ 输出由 [`exclude_dirs`] 在解析层剔除。
#[cfg_attr(unix, allow(dead_code))]
fn where_argv(pattern: &str, search_root: &Path) -> Vec<String> {
    vec![
        "/r".into(),
        search_root.to_string_lossy().into_owned(),
        pattern.into(),
    ]
}

/// 按路径分量剔除 [`EXCLUDED_DIRS`]（`where /r` 默认走遍全树，不排除会搜进 `.git` 与 `target`）。
#[cfg_attr(unix, allow(dead_code))]
fn exclude_dirs(lines: &mut Vec<String>) {
    lines.retain(|l| {
        !l.split(['/', '\\'])
            .any(|seg| EXCLUDED_DIRS.contains(&seg))
    });
}

/// `fd --glob --color=never [--full-path] --max-results N -- PATTERN PATH`；含 `/` 的模式必须 `--full-path` 并补 `**/` 前缀，否则 `fd` 只匹配 basename 会静默返回空。
fn fd_argv(pattern: &str, path: &Path, limit: usize) -> Vec<String> {
    let mut argv: Vec<String> = vec!["--glob".into(), "--color=never".into()];
    let mut effective = pattern.to_string();
    if pattern.contains('/') {
        argv.push("--full-path".into());
        if !pattern.starts_with('/') && !pattern.starts_with("**/") && pattern != "**" {
            effective = format!("**/{pattern}");
        }
    }
    argv.push("--max-results".into());
    argv.push(limit.to_string());
    argv.push("--".into());
    argv.push(effective);
    argv.push(path.to_string_lossy().into_owned());
    argv
}

/// `find PATH \( -name <每个排除目录> -o … \) -prune -o [-name|-path] PAT -print`；排除目录只作用于降级路径，含 `/` 的模式必须走 `-path` 并补 `*/` 前缀。
fn find_argv(pattern: &str, path: &Path) -> Vec<String> {
    let mut argv: Vec<String> = vec![path.to_string_lossy().into_owned(), "(".into()];
    for (i, dir) in EXCLUDED_DIRS.iter().enumerate() {
        if i > 0 {
            argv.push("-o".into());
        }
        argv.push("-name".into());
        argv.push((*dir).into());
    }
    // 受管树在仓内：只按精确路径剪枝（`-name worktree` 会误伤同名目录）。
    argv.push("-o".into());
    argv.push("-path".into());
    argv.push("*/.yushan/worktree".into());
    argv.push(")".into());
    argv.push("-prune".into());
    argv.push("-o".into());
    if pattern.contains('/') {
        let effective = if pattern.starts_with('*') || pattern.starts_with('/') {
            pattern.to_string()
        } else {
            format!("*/{pattern}")
        };
        argv.push("-path".into());
        argv.push(effective);
    } else {
        argv.push("-name".into());
        argv.push(pattern.to_string());
    }
    argv.push("-print".into());
    argv
}

/// 退出码判定 + 渲染（**先看 `stop` 再看 `code`**）。`where /r` 走遍全树且无排除选项 ⇒ 它的结果先过 [`exclude_dirs`]（`fd` / `find` 自带排除）。
fn build_result(
    bounded: &Bounded,
    search_root: &Path,
    limit: usize,
    label: &str,
    prog: &Path,
) -> ToolResult {
    let killed_by_us = bounded.stop != Stop::Eof;
    let is_where = prog
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("where"));

    let mut lines: Vec<String> = crate::decode::decode_output_borrowed(&bounded.stdout)
        .lines()
        .map(|line| line.trim_end_matches('\r').trim())
        .filter(|line| !line.is_empty())
        .map(|line| relativize(line, search_root))
        .collect();
    if is_where {
        exclude_dirs(&mut lines);
    }

    if !killed_by_us
        && let Some(code) = bounded.code
        && code != 0
    {
        // 有结果就照给（并说明可能不全）；一条都没有才算失败。
        if lines.is_empty() {
            return exit_error(label, bounded);
        }
    }

    // `fd --max-results N` 到 N 就停，无法区分「恰好 N」与「多于 N」⇒ 按 `>= limit` 判定（宁可误报，绝不漏报截断）。
    let limit_reached = lines.len() >= limit;
    lines.truncate(limit);

    let truncated = ys_tool::head_lines(&lines, ys_tool::MAX_LINES, ys_tool::MAX_BYTES);

    let mut notices: Vec<String> = Vec::new();
    if limit_reached {
        notices.push(format!(
            "已达 {limit} 条结果上限。用 limit={} 看更多，或收窄 pattern",
            limit.saturating_mul(2)
        ));
    }
    // ★ F1：用 stdout 长度判定，不看 `stop == Cap`。
    if bounded.stdout.len() >= BYTE_CAP {
        notices.push(format!(
            "{}MB 输出上限已达，结果可能不完整",
            BYTE_CAP / (1024 * 1024)
        ));
    }
    if truncated.hit.is_some() {
        notices.push(format!(
            "已截断 {} 行，只显示前 {}",
            truncated.total_lines - truncated.shown_lines,
            truncated.shown_lines
        ));
    }
    match bounded.stop {
        Stop::Aborted => notices.push("搜索被中止".into()),
        Stop::Steered => notices.push("搜索被插话打断".into()),
        Stop::TimedOut => notices.push(format!(
            "搜索在 {}s 后超时，结果可能不完整",
            DEADLINE.as_secs()
        )),
        Stop::Eof | Stop::Cap => {}
    }
    if !killed_by_us
        && let Some(code) = bounded.code
        && code != 0
    {
        notices.push(format!(
            "{label} 以退出码 {code} 结束，结果可能不完整"
        ));
    }

    let mut content = truncated.content;
    if content.is_empty() && !killed_by_us {
        content = "没有文件匹配该模式".into();
    }
    append_notices(&mut content, &notices);

    ToolResult::text(content, false)
}

/// 非零退码且无结果 → 模型可见的错误结果，附 stderr 前 4 KiB。
fn exit_error(label: &str, bounded: &Bounded) -> ToolResult {
    let stderr = crate::decode::decode_output_borrowed(&bounded.stderr);
    let stderr = stderr.trim();
    let content = if stderr.is_empty() {
        match bounded.code {
            Some(code) => format!("{label} 以退出码 {code} 结束"),
            None => format!("{label} 被信号终止"),
        }
    } else {
        stderr.to_string()
    };
    ToolResult::text(content, true)
}

/// 这些用例靠 POSIX shell（`sh` / `fake_bin` 脚本）造夹具，故只在 unix 上编译。
#[cfg(test)]
mod tests {
    #![cfg(unix)]

    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use ys_protocol::{Boundary, QueueBoundarySource};

    use crate::test_support::{brief, ctx, ctx_with, fake_bin, guarded, test_dir};

    /// **注入假 `fd`** 的工具 —— 输出与退出码完全受控，不依赖开发机是否装了真 fd。
    #[cfg(unix)]
    fn fd_tool(fd: &Path, workspace: &Path) -> FindTool {
        FindTool::new(
            workspace.to_path_buf(),
            SearchBackends {
                rg: None,
                fd: Some(fd.to_path_buf()),
                findstr: None,
                where_exe: None,
            },
        )
    }

    /// 走**降级路径**（真 `find`）的工具。
    fn posix_tool(workspace: &Path) -> FindTool {
        FindTool::new(workspace.to_path_buf(), SearchBackends::posix_only())
    }

    /// 调用 + **挂起护栏**（不返回 = panic，而非测试挂死）。
    async fn call(tool: &FindTool, input: Value) -> ToolResult {
        guarded("find::call", tool.call(input, ctx()))
            .await
            .expect("工具调用不应返回 Err（错误一律走 is_error 结果）")
    }

    /// 造一份 **>1 MiB** 的路径清单（给 F1 用例当假 fd 的输出）。
    #[cfg(unix)]
    fn write_big_path_list(path: &Path) -> usize {
        let mut buf = String::with_capacity(BYTE_CAP + 128);
        let mut i = 0u64;
        while buf.len() <= BYTE_CAP {
            buf.push_str(&format!(
                "big/deep/nested/dir/file_with_a_long_name_{i:06}.txt\n"
            ));
            i += 1;
        }
        std::fs::write(path, &buf).unwrap();
        buf.len()
    }

    // ── ① 降级（POSIX `find`）路径 ───────────────────────────────────────

    /// 降级 find 命中 + 路径相对搜索根归一（剥掉绝对前缀与 `./`）。
    #[tokio::test]
    async fn test_find_posix_finds_matching_files() {
        let dir = test_dir("find_posix_hit");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "").unwrap();
        std::fs::write(dir.join("src/b.txt"), "").unwrap();

        let result = call(&posix_tool(&dir), json!({ "pattern": "*.rs" })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("src/a.rs"),
            "命中路径必须相对搜索根；实际：{}",
            brief(&result.content)
        );
        assert!(
            !result.content.contains("b.txt"),
            "非 *.rs 不该出现；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// workspace 内绝对搜索路径追加相对路径事实；相对路径不追加。
    #[tokio::test]
    async fn absolute_workspace_path_adds_relative_hint() {
        let dir = test_dir("find_absolute_hint");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "").unwrap();
        let tool = posix_tool(&dir);

        let absolute = call(
            &tool,
            json!({
                "pattern": "*.rs",
                "path": dir.join("src").to_string_lossy()
            }),
        )
        .await;
        assert!(
            absolute
                .content
                .contains("find：这个路径就在 workspace 根内"),
            "content = {}",
            brief(&absolute.content)
        );
        assert!(absolute.content.contains("`src`"));

        let relative = call(&tool, json!({ "pattern": "*.rs", "path": "src" })).await;
        assert!(
            !relative.content.contains("就在 workspace 根内"),
            "相对路径不应触发注记；content = {}",
            brief(&relative.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 降级 find 无命中 → 不是错误（退出码 0 + 空输出）。
    #[tokio::test]
    async fn test_find_posix_no_match_is_not_error() {
        let dir = test_dir("find_posix_nomatch");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.txt"), "").unwrap();

        let result = call(&posix_tool(&dir), json!({ "pattern": "*.rs" })).await;

        assert!(
            !result.is_error,
            "无命中不是错误；实际：{}",
            brief(&result.content)
        );
        assert_eq!(result.content.trim(), "没有文件匹配该模式");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 含 `/` 的模式必须走 `-path`（`-name` 只匹配 basename，会静默空集）→ 真能命中且不过匹配兄弟目录。
    #[tokio::test]
    async fn test_find_posix_pattern_with_slash_matches_at_depth() {
        let dir = test_dir("find_posix_slash");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "").unwrap();
        std::fs::write(dir.join("other/c.rs"), "").unwrap();

        let result = call(&posix_tool(&dir), json!({ "pattern": "src/*.rs" })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("src/a.rs"),
            "含 '/' 的模式必须按路径匹配；实际：{}",
            brief(&result.content)
        );
        assert!(
            !result.content.contains("other/c.rs"),
            "不得过匹配；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 降级路径的排除目录生效（`find` 与 `grep` 各有一份 argv 构造，各钉一条）。
    #[tokio::test]
    async fn test_find_posix_excludes_node_modules() {
        let dir = test_dir("find_posix_exclude");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "").unwrap();
        std::fs::write(dir.join("node_modules/dep.rs"), "").unwrap();

        let result = call(&posix_tool(&dir), json!({ "pattern": "*.rs" })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("src/a.rs"),
            "{}",
            brief(&result.content)
        );
        assert!(
            !result.content.contains("node_modules"),
            "降级路径必须 prune node_modules；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ② 原生（`fd`）路径 ───────────────────────────────────────────────

    /// 原生 fd：每行一个路径 → 相对搜索根归一后逐行渲染。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_native_fd_renders_relativized_paths() {
        let dir = test_dir("find_native_ok");
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("src/a.rs");
        let fd = fake_bin(&dir, "fd", &format!("printf '%s\\n' '{}'\n", abs.display()));

        let result = call(&fd_tool(&fd, &dir), json!({ "pattern": "*.rs" })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert_eq!(
            result.content.trim(),
            "src/a.rs",
            "实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 恰好 N 条时也要报 notice 并截到 N：`fd` 一到 N 就停，无法区分「恰好 N」与「多于 N」，宁可误报也不漏报。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_native_fd_limit_reached_notices_at_exact_limit() {
        let dir = test_dir("find_native_limit");
        std::fs::create_dir_all(&dir).unwrap();
        let body: String = (1..=3)
            .map(|i| {
                format!(
                    "printf '%s\\n' '{}'\n",
                    dir.join(format!("src/a{i}.rs")).display()
                )
            })
            .collect();
        let fd = fake_bin(&dir, "fd", &body);

        let result = call(
            &fd_tool(&fd, &dir),
            json!({ "pattern": "*.rs", "limit": 3 }),
        )
        .await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert_eq!(
            result
                .content
                .lines()
                .filter(|l| l.ends_with(".rs"))
                .count(),
            3,
            "实际：{}",
            brief(&result.content)
        );
        assert!(
            result
                .content
                .contains("已达 3 条结果上限。用 limit=6 看更多"),
            "截断必须显式报出；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 含 `/` 的模式必须带 `--full-path` 且补 `**/` 前缀，否则 `fd --glob` 只匹配 basename、静默返回空。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_native_fd_pattern_with_slash_uses_full_path_and_double_star() {
        let dir = test_dir("find_native_fullpath");
        std::fs::create_dir_all(&dir).unwrap();
        let dump = dir.join("argv.txt");
        let fd = fake_bin(
            &dir,
            "fd",
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' '{}'\n",
                dump.display(),
                dir.join("src/a.rs").display()
            ),
        );

        let result = call(
            &fd_tool(&fd, &dir),
            json!({ "pattern": "src/*.rs", "limit": 10 }),
        )
        .await;

        let dump_text = std::fs::read_to_string(&dump).expect("假 fd 应把 argv 落到 dump");
        let args: Vec<&str> = dump_text.lines().collect();
        assert!(
            args.contains(&"--full-path"),
            "含 '/' 的模式必须带 --full-path；实际 argv：{args:?}"
        );
        let sep = args
            .iter()
            .position(|a| *a == "--")
            .expect("argv 必须带 `--` 分隔符");
        assert_eq!(
            args[sep + 1],
            "**/src/*.rs",
            "含 '/' 的模式必须补 `**/` 前缀；实际 argv：{args:?}"
        );
        assert!(!result.is_error, "{}", brief(&result.content));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 非零退码但有结果 → 照给结果并说明可能不全（不是错误）；非零退码且零结果 → 才是错误。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_native_fd_nonzero_exit_with_results_is_not_error() {
        let dir = test_dir("find_native_nonzero");
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("src/a.rs");

        let with_hits = fake_bin(
            &dir,
            "fd_hits",
            &format!("printf '%s\\n' '{}'\nexit 2\n", abs.display()),
        );
        let result = call(&fd_tool(&with_hits, &dir), json!({ "pattern": "*.rs" })).await;
        assert!(
            !result.is_error,
            "有结果就不是失败；实际：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("src/a.rs"),
            "{}",
            brief(&result.content)
        );
        assert!(
            result
                .content
                .contains("fd 以退出码 2 结束，结果可能不完整"),
            "退码异常必须显式报出（结果可能不全）；实际：{}",
            brief(&result.content)
        );

        let no_hits = fake_bin(
            &dir,
            "fd_empty",
            "echo 'boom: permission denied' >&2\nexit 2\n",
        );
        let result = call(&fd_tool(&no_hits, &dir), json!({ "pattern": "*.rs" })).await;
        assert!(
            result.is_error,
            "零结果 + 非零退码 = 失败；实际：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("boom: permission denied"),
            "stderr 是给模型的线索；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ③ F1：上限判定看 **`stdout` 长度**，不看 `stop == Cap` ─────────────

    /// 自然退出但 stdout 已截到 `BYTE_CAP` 时 byte_cap notice 仍必须报出（判据看长度，不看 `Stop`）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_byte_cap_notice_fires_even_when_stop_is_eof() {
        let dir = test_dir("find_bytecap");
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("paths.txt");
        let size = write_big_path_list(&big);
        assert!(
            size > BYTE_CAP,
            "前置条件：{size} 字节 > BYTE_CAP {BYTE_CAP}"
        );

        let fd = fake_bin(&dir, "fd", &format!("cat '{}'\n", big.display()));

        let bounded = guarded(
            "run_bounded",
            run_bounded(
                &fd,
                &[],
                &dir,
                BYTE_CAP,
                DEADLINE,
                None,
                &Exec::unsandboxed(),
            ),
        )
        .await
        .expect("自然退出必须是 Ok");
        assert_eq!(bounded.stop, Stop::Eof, "越限后自然退出 → stop 报 Eof");
        assert_eq!(bounded.stdout.len(), BYTE_CAP, "stdout 仍被截到上限");

        let result = call(
            &fd_tool(&fd, &dir),
            json!({ "pattern": "*.txt", "limit": 1_000_000u64 }),
        )
        .await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("1MB 输出上限已达"),
            "上限必须显式报出（判定依据是 stdout.len()）；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ④ 被我们自己杀掉时不得说「无命中」 ────────────────────────────────

    /// `stop != Eof` 且零输出 → 不得拼出 `No files found matching pattern`（搜索没跑完，那是误导）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_aborted_run_does_not_claim_no_files_found() {
        let dir = test_dir("find_aborted");
        std::fs::create_dir_all(&dir).unwrap();
        // 不吐任何东西就挂住；`exec` 让 sh 自身变成 sleep（不留攥着管道写端的孙进程）。
        let fd = fake_bin(&dir, "fd", "exec sleep 30\n");

        let boundary = Arc::new(QueueBoundarySource::new());
        let producer = Arc::clone(&boundary);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            producer.push(Boundary::Abort);
        });

        let tool = fd_tool(&fd, &dir);
        let result = guarded(
            "find::call(abort)",
            tool.call(json!({ "pattern": "*.rs" }), ctx_with(&*boundary)),
        )
        .await
        .expect("工具调用不应返回 Err");

        assert!(!result.is_error, "被我们自己杀掉不是错误");
        assert!(
            !result.content.contains("没有文件匹配"),
            "被中止时不得声称「没找到文件」；实际：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("搜索被中止"),
            "实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 降级 `find` 精确剪掉受管树（`.yushan/worktree`），同名 `worktree` 目录不受影响。
    #[tokio::test]
    async fn test_find_posix_excludes_managed_worktree_only() {
        let dir = test_dir("find_posix_worktree");
        std::fs::create_dir_all(dir.join(".yushan/worktree/pr-3")).unwrap();
        std::fs::create_dir_all(dir.join(".yushan/skills")).unwrap();
        std::fs::create_dir_all(dir.join("worktree")).unwrap();
        std::fs::write(dir.join(".yushan/worktree/pr-3/a.rs"), "").unwrap();
        std::fs::write(dir.join(".yushan/skills/b.rs"), "").unwrap();
        std::fs::write(dir.join("worktree/c.rs"), "").unwrap();

        let result = call(&posix_tool(&dir), json!({ "pattern": "*.rs" })).await;

        assert!(
            !result.content.contains(".yushan/worktree"),
            "受管树必须被剪掉：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains(".yushan/skills/b.rs"),
            "`.yushan/` 下非树目录不得连坐：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("worktree/c.rs"),
            "同名 `worktree` 目录不得误伤：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Windows 自带后端（`where /r`）的 argv / 解析层回归 —— 与上面那个 `#![cfg(unix)]` 测试模块分开（否则 Windows 上会被整体屏蔽）。
#[cfg(test)]
mod windows_backend_tests {
    use super::*;

    /// `where /r <根> <模式>` 只有这三个参数：`/r` 在前，根在中间，basename 通配在后。
    #[test]
    fn where_argv_is_flag_root_pattern() {
        let argv = where_argv("*.rs", Path::new("/w/src"));
        assert_eq!(argv.len(), 3, "argv = {argv:?}");
        assert_eq!(argv[0], "/r");
        assert!(argv[1].contains("src"), "argv = {argv:?}");
        assert_eq!(argv[2], "*.rs");
    }

    /// `where /r` 走遍全树（含 `.git` / `target`）且无排除选项 ⇒ 必须在解析层剔除。
    #[test]
    fn exclude_dirs_drops_whole_segments_only() {
        let mut lines = vec![
            "/w/target/debug/a.rs".to_string(),
            "/w/src/target_dir/b.rs".to_string(),
            "/w/.git/hooks/c.rs".to_string(),
            "/w/src/lib.rs".to_string(),
        ];
        exclude_dirs(&mut lines);
        assert_eq!(lines, ["/w/src/target_dir/b.rs", "/w/src/lib.rs"]);
    }

    /// 工具描述里的后端句必须随**当下**探测到的后端点明后果（不得写死 rg 那套）。
    #[test]
    fn where_backend_note_names_the_basename_limit() {
        let tool = FindTool::new(
            PathBuf::from("."),
            SearchBackends {
                rg: None,
                fd: None,
                findstr: None,
                where_exe: Some(PathBuf::from("where")),
            },
        );
        let note = tool.backend_note();
        assert!(note.contains("where"), "描述必须点明当下后端：{note}");
        assert!(note.contains("gitignore"), "后果必须写进描述：{note}");
        assert!(tool.spec().description.contains(note));
    }

    /// `where` 回显的是绝对路径（反斜杠）⇒ 必须能相对化；只在 Windows 上断言反斜杠形态：unix 下 `\` 是文件名的合法字符，不能被当分隔符改掉。
    #[test]
    fn relativize_strips_the_search_root() {
        let rel = relativize("/w/src/a/b.rs", Path::new("/w/src"));
        assert_eq!(rel, "a/b.rs");

        #[cfg(windows)]
        {
            let rel = relativize("\\w\\src\\a\\b.rs", Path::new("\\w\\src"));
            assert_eq!(rel, "a/b.rs", "反斜杠形态也得能相对化");
        }
    }

    /// 端到端：真 `where /r` 能列到匹配文件、能排除 `target`、对 `*` 通配能工作。「找不到 where 就返回」与既有 `fd` 用例同规。
    #[cfg(windows)]
    #[tokio::test]
    async fn where_backend_finds_files_in_a_real_workspace_end_to_end() {
        use crate::test_support::{brief, ctx, guarded, test_dir};

        let Some(where_exe) = SearchBackends::detect().where_exe else {
            return;
        };
        let dir = test_dir("where_e2e");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "").unwrap();
        std::fs::write(dir.join("src/b.txt"), "").unwrap();
        // `where /r` 走遍全树（含 `target`）⇒ 靠解析层剔除。
        std::fs::write(dir.join("target/gen.rs"), "").unwrap();

        let tool = FindTool::new(
            dir.clone(),
            SearchBackends {
                rg: None,
                fd: None,
                findstr: None,
                where_exe: Some(where_exe),
            },
        );
        let result = guarded("where find", tool.call(json!({ "pattern": "*.rs" }), ctx()))
            .await
            .expect("工具调用不应返回 Err");

        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("src/a.rs") || result.content.contains("src\\a.rs"),
            "应命中 src/a.rs：{}",
            brief(&result.content)
        );
        assert!(
            !result.content.contains("b.txt"),
            "非 *.rs 不得出现：{}",
            brief(&result.content)
        );
        assert!(
            !result.content.contains("target/gen.rs") && !result.content.contains("target\\gen.rs"),
            "target 下的命中必须被排除：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
