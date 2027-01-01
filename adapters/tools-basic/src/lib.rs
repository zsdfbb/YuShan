pub mod background;
pub mod bash;
pub mod bg_output;
pub mod bg_tools;
pub mod decode;
pub mod edit;
pub mod exec;
pub mod find;
pub mod fsop;
pub mod grep;
pub mod launch;
pub mod ls;
pub mod ocr;
pub mod plugin;
pub mod proc_group;
pub mod proc_state;
pub mod read;
pub mod shell;
pub mod view_image;
pub mod write;

pub use background::{
    BackgroundTasks, BgCompletion, BgError, BgHandle, BgLimits, BgSnapshot, BgState,
};
pub use bash::BashTool;
pub use bg_output::render_completion;
pub use bg_tools::BashBgTool;
pub use decode::decode_output;
pub use edit::EditTool;
pub use find::FindTool;
pub use fsop::{DeniedFsRunner, FsError, FsRunner, InProcessFsRunner, SandboxFsRunner};
pub use grep::GrepTool;
pub use launch::{Child, Exec, SandboxPolicy, SpawnSpec, StdioTarget, resolve_policy, sandbox_applicable};
#[cfg(feature = "sandbox")]
pub use launch::{build_config, default_credential_paths};
pub use ls::LsTool;
pub use ocr::OcrTool;
pub use plugin::{
    BasicPluginInputs, BasicPluginInputsOwned, BasicToolsPlugin, ORDER_BASH, ORDER_BASH_BG,
    ORDER_EDIT, ORDER_FIND, ORDER_GREP, ORDER_LS, ORDER_OCR, ORDER_READ, ORDER_VIEW_IMAGE,
    ORDER_WRITE, basic_tool_plugins,
};
pub use read::ReadTool;
pub use view_image::ViewImageTool;
pub use write::WriteTool;
pub use ys_tool::SessionSlot;

/// `read` / `write` / `edit` / `grep` / `find` / `ls` 共用：workspace 内的绝对路径追加一条「可用相对路径」事实，workspace 外不提示。
pub(crate) mod workspace_path {
    use std::path::{Component, Path};

    use ys_core::ToolResult;

    /// 判断 `path` 是否为 workspace 内的绝对路径并给出可追加的事实；任一侧 `canonicalize` 失败只可能少提示，不影响执行。
    pub fn absolute_notice(tool: &str, path: &str, workspace: &Path) -> Option<String> {
        let path = Path::new(path);
        if !path.is_absolute() {
            return None;
        }

        let workspace_canonical = workspace.canonicalize().ok();
        let relative = match path.canonicalize() {
            // 存在的路径按真实路径比较：符号链接指向 workspace 外时不误报。
            Ok(resolved) => {
                let base = workspace_canonical.as_deref().unwrap_or(workspace);
                resolved.strip_prefix(base).ok()?.to_path_buf()
            }
            // 不存在的路径只能字面比较；含 `..` 时可能逃出 workspace，宁可少提示也不误报。
            Err(_) => {
                let relative = if let Ok(relative) = path.strip_prefix(workspace) {
                    relative
                } else {
                    let base = workspace_canonical.as_deref()?;
                    path.strip_prefix(base).ok()?
                };
                if relative
                    .components()
                    .any(|component| component == Component::ParentDir)
                {
                    return None;
                }
                relative.to_path_buf()
            }
        };
        let relative = if relative.as_os_str().is_empty() {
            "."
        } else {
            relative.to_str()?
        };

        Some(format!(
            "{tool}：这个路径就在 workspace 根内；`{relative}` 解析到同一个位置"
        ))
    }

    /// 把路径事实附到非空结果后；空结果保持为空（`read` 空文件的 `NoOutput` 语义不变）。
    pub fn attach_notice(mut result: ToolResult, notice: Option<&str>) -> ToolResult {
        if let Some(notice) = notice
            && !result.content.is_empty()
        {
            ys_tool::append_notices(&mut result.content, &[notice.to_string()]);
        }
        result
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::test_support::test_dir;

        #[test]
        fn relative_paths_are_not_reported() {
            let dir = test_dir("workspace_path_relative");
            assert!(absolute_notice("read", "docs/TODO.md", &dir).is_none());
        }

        #[test]
        fn absolute_inside_path_reports_relative_form() {
            let dir = test_dir("workspace_path_inside");
            std::fs::create_dir_all(dir.join("docs")).unwrap();
            let file = dir.join("docs/TODO.md");
            std::fs::write(&file, "x").unwrap();

            let notice = absolute_notice("read", &file.to_string_lossy(), &dir).unwrap();
            assert!(notice.contains("read：这个路径就在 workspace 根内"));
            let expected = format!("`docs{}TODO.md`", std::path::MAIN_SEPARATOR);
            assert!(notice.contains(&expected), "{notice}");

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn absolute_outside_path_is_not_reported() {
            let dir = test_dir("workspace_path_outside");
            let outside = std::env::temp_dir().join("workspace_path_outside_file");
            assert!(absolute_notice("read", &outside.to_string_lossy(), &dir).is_none());
        }

        #[test]
        fn workspace_root_is_reported_as_dot() {
            let dir = test_dir("workspace_path_root");
            let notice = absolute_notice("ls", &dir.to_string_lossy(), &dir).unwrap();
            assert!(notice.contains("`.` 解析到同一个位置"));
        }

        #[test]
        fn nonexistent_inside_path_is_still_reported() {
            let dir = test_dir("workspace_path_new_file");
            let file = dir.join("new.txt");
            let notice = absolute_notice("write", &file.to_string_lossy(), &dir).unwrap();
            assert!(notice.contains("`new.txt`"));
        }

        #[test]
        fn nonexistent_parent_path_is_not_reported() {
            let dir = test_dir("workspace_path_parent");
            let file = dir.join("../outside.txt");
            assert!(absolute_notice("write", &file.to_string_lossy(), &dir).is_none());
        }

        #[test]
        fn sibling_with_shared_prefix_is_not_inside() {
            let dir = test_dir("workspace_path_sibling");
            let sibling = dir.with_file_name(format!(
                "{}-sibling",
                dir.file_name().unwrap().to_string_lossy()
            ));
            std::fs::create_dir_all(&sibling).unwrap();
            let file = sibling.join("x.txt");

            assert!(absolute_notice("read", &file.to_string_lossy(), &dir).is_none());
            let _ = std::fs::remove_dir_all(&sibling);
        }

        #[test]
        fn attach_notice_preserves_empty_content() {
            let result = attach_notice(ToolResult::text(String::new(), false), Some("read: note"));
            assert_eq!(result.content, "");
        }

        #[test]
        fn attach_notice_appends_fact_to_nonempty_content() {
            let result = attach_notice(ToolResult::text("body", false), Some("read: note"));
            assert_eq!(result.content, "body\n\n[read: note]");
        }
    }
}

/// `grep` / `find` / `ls` 共用的上限与路径归一（三处各写一份必然漂移）。
pub(crate) mod search {
    use std::path::Path;
    use std::time::Duration;

    /// 一次搜索的兜底 deadline：`-p` / `--json` 下 `ctx.boundary` 恒为 `None`，这是唯一刹车。
    pub const DEADLINE: Duration = Duration::from_secs(60);

    /// stdout 读入上限（1 MiB），达上限即杀子进程；判据必须用 `stdout.len() >= BYTE_CAP` 而不是 `stop == Stop::Cap`（越限后子进程可能先自然退出）。
    pub const BYTE_CAP: usize = 1024 * 1024;

    /// 降级（POSIX）路径的排除目录：`rg`/`fd` 自带 `.gitignore`，`grep -r`/`find` 没有，不排除会搜进 `.git/` 与依赖树。
    pub const EXCLUDED_DIRS: &[&str] =
        &[".git", "target", "node_modules", "dist", "build", ".venv"];

    /// 把子进程回显的路径剥成相对搜索根（再剥 `./`）；搜索根本身是文件时退化成文件名，否则整条绝对路径进上下文。Windows 的 `findstr` / `where` 回显反斜杠绝对路径 ⇒ 先统一成 `/` 再比前缀（unix 下不做替换：文件名里的 `\` 是合法字符）。
    pub fn relativize(raw: &str, search_root: &Path) -> String {
        #[cfg(windows)]
        let raw_owned = raw.replace('\\', "/");
        #[cfg(windows)]
        let raw_norm: &str = &raw_owned;
        #[cfg(not(windows))]
        let raw_norm: &str = raw;

        #[cfg(windows)]
        let root_owned = search_root.to_string_lossy().replace('\\', "/");
        #[cfg(windows)]
        let root_str: &str = &root_owned;
        #[cfg(not(windows))]
        let root_str: &str = &search_root.to_string_lossy();

        // 根可能形如 `/w/.`（`path` 参数默认 `.`）：去掉尾部 `/.` 才能与 `/w/src/...` 对上。
        let root = root_str.trim_end_matches('/');
        let root = root.strip_suffix("/.").unwrap_or(root);
        if !root.is_empty()
            && let Some(rest) = raw_norm.strip_prefix(root)
        {
            let rest = rest.trim_start_matches('/');
            if !rest.is_empty() {
                return rest.trim_start_matches("./").to_string();
            }
            if let Some(name) = Path::new(raw).file_name() {
                return name.to_string_lossy().into_owned();
            }
        }
        raw_norm.trim_start_matches("./").to_string()
    }
}

/// `grep` / `find` / `ls` 的测试专用助手（三个模块共用同一套临时目录/假二进制/挂起护栏约定）。
#[cfg(test)]
pub(crate) mod test_support {
    #![cfg_attr(not(unix), allow(dead_code))]

    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use ys_protocol::BoundarySource;
    use ys_tool::ToolContext;

    /// 临时目录名含进程内原子序号 + `process::id()`（`as_nanos()` 在 macOS 只到微秒级，单靠它会撞名）。
    pub fn test_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "agent_tools_basic_search_test_{tag}_{}_{seq}",
            std::process::id()
        ))
    }

    /// 沙箱「可写区之外」的探针路径：在仓库 `./tmp/outside`（TMPDIR 与 workspace 之外）。
    pub fn outside_tmpdir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tmp/outside");
        let _ = std::fs::create_dir_all(&root);
        root.join(format!(
            "yushan_{tag}_{}_{seq}.txt",
            std::process::id()
        ))
    }

    /// 无边界控制的 ctx（三个搜索工具都不看 `cwd` / `workspace_root`）。
    pub fn ctx() -> ToolContext<'static> {
        ToolContext::new(None, PathBuf::from("."), PathBuf::from("."))
    }

    /// 挂了 `boundary` 的 ctx（`Abort` / 中止相关用例）。
    pub fn ctx_with(boundary: &dyn BoundarySource) -> ToolContext<'_> {
        ToolContext::new(Some(boundary), PathBuf::from("."), PathBuf::from("."))
    }

    /// 写一个带 shebang 的假二进制（`chmod 0o755`）冒充 `rg`/`fd`；文件必须由子进程写 —— 主进程写过它会让别的线程 fork 出的子进程继承写 fd，从而 `ETXTBSY`。
    #[cfg(unix)]
    pub fn fake_bin(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let path = dir.join(name);
        // 内容含 `$` / 反引号 / 单引号，不能拼进 shell 命令行 ⇒ 走 stdin；`chmod` 在同一子进程内做完。
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(r#"cat > "$1" && chmod 755 "$1""#)
            .arg("sh")
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn sh 写假二进制");
        child
            .stdin
            .as_mut()
            .expect("stdin 已给 piped")
            .write_all(format!("#!/bin/sh\n{body}").as_bytes())
            .expect("写假二进制内容");
        // 必须显式 drop：否则 `wait` 等不到 EOF（子进程的 `cat` 还在等 stdin）。
        drop(child.stdin.take());
        let status = child.wait().expect("等 sh 退出");
        assert!(status.success(), "写假二进制失败：{path:?}");
        path
    }

    /// 把整次工具调用套进 `timeout`：本模块的风险形态都是「不返回」，没有这层护栏时 CI 只看到挂死且无定位信息。
    pub async fn guarded<F, T>(label: &str, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        match tokio::time::timeout(Duration::from_secs(30), fut).await {
            Ok(value) => value,
            Err(_) => panic!("{label} 未在 30s 内返回 = 挂起（死锁 / 收尸失败）"),
        }
    }

    /// 一行合法的 `rg --json` 事件；`path` 原样进 JSON，用例自行决定给绝对还是相对路径。
    pub fn rg_event_json(kind: &str, path: &str, line: u64, text: &str) -> String {
        format!(
            "{{\"type\":\"{kind}\",\"data\":{{\"path\":{{\"text\":\"{path}\"}},\
             \"line_number\":{line},\"lines\":{{\"text\":\"{text}\"}}}}}}"
        )
    }

    /// 一行合法的 `rg --json` **命中**事件（最常用形态）。
    pub fn rg_match_jsonl(path: &str, line: u64, text: &str) -> String {
        rg_event_json("match", path, line, text)
    }

    /// 把工具返回内容截短到 200 字符 —— 只用于 panic 消息，避免刷屏。
    pub fn brief(s: &str) -> String {
        let taken: String = s.chars().take(200).collect();
        if taken.len() < s.len() {
            format!("{taken}…")
        } else {
            taken
        }
    }
}
