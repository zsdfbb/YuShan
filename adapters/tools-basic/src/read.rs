use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use ys_core::ToolResult;
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec};

use crate::fsop::{FsRunner, InProcessFsRunner};
use crate::workspace_path::{absolute_notice, attach_notice};

pub struct ReadTool {
    workspace: PathBuf,
    /// 单次结果字节预算（构造时钳制在 `[512, MAX_BYTES]`）；由装配处注入，工具自身不读任何环境。
    budget: usize,
    /// 文件操作执行者（默认进程内直通；装配处注入沙箱版）。
    fs: Arc<dyn FsRunner>,
}

impl ReadTool {
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            workspace,
            budget: ys_tool::READ_RESULT_BUDGET_BYTES,
            fs: Arc::new(InProcessFsRunner),
        }
    }

    /// 注入结果字节预算（越界值钳到 `[512, MAX_BYTES]`）。
    pub fn with_result_budget(mut self, budget: usize) -> Self {
        self.budget = budget.clamp(512, ys_tool::MAX_BYTES);
        self
    }

    /// 注入执行者 —— 沙箱可用时读文件走子进程，由内核裁决权限。
    pub fn with_fs_runner(mut self, fs: Arc<dyn FsRunner>) -> Self {
        self.fs = fs;
        self
    }
}

#[async_trait::async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "read",
            "读取文本文件。\
             用 `offset`（从 1 开始）和 `limit` 读长文件的行区间。\
             不要跑 cat 或 sed。",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "要读的文件路径。相对路径相对 workspace 根解析。只有文件在 workspace 外时才用绝对路径。" },
                    "offset": { "type": "number", "description": "起始行号（从 1 开始）" },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "一次调用读多个文件（如 [\"Cargo.toml\", \"README.md\"]）。相对路径相对 workspace 根解析。优先于 `path`。比你通过 bash 一个个拼 `cat a && cat b` 更好。"
                    },
                    "limit": { "type": "number", "description": "最多读多少行" }
                }
                // 不设 `required`：`path` 与 `paths` 二选一（整键省略即「无必填属性」），二者都缺时由 `call` 报错。
            }),
        )
    }

    /// 只读工具：同批内可与其它只读工具并发（批内**每一个**都为 `true` 才走并行）。
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let offset = input["offset"].as_u64().map(|v| v as usize);
        let limit = input["limit"].as_u64().map(|v| v as usize);

        // `paths` 给 >=2 个目标时一次读完；单文件（含只给 `path`）走下面路径，输出逐字节不变。
        let targets: Vec<String> = input
            .get("paths")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if targets.len() >= 2 {
            return self.read_many(&targets, offset, limit, ctx.boundary).await;
        }

        let path = input["path"]
            .as_str()
            .or_else(|| targets.first().map(String::as_str))
            .ok_or_else(|| ToolError::InvalidInput("缺少 'path'".into()))?;
        let path_notice = absolute_notice("read", path, &self.workspace);

        let abs_path = self.workspace.join(path);

        let content = self
            .fs
            .read(&abs_path, ctx.boundary)
            .await
            .map_err(|e| match e {
                crate::fsop::FsError::Denied(msg) => ToolError::PermissionDenied(msg),
                crate::fsop::FsError::Aborted => ToolError::Execution("被用户中止".into()),
                crate::fsop::FsError::NotFound(msg) | crate::fsop::FsError::Other(msg) => {
                    ToolError::Execution(format!("读取 {path} 失败：{msg}"))
                }
            })?;
        let content = String::from_utf8(content)
            .map_err(|e| ToolError::Execution(format!("读取 {path} 失败：{e}")))?;

        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();

        if total_lines == 0 {
            return Ok(attach_notice(
                ToolResult::text(String::new(), false),
                path_notice.as_deref(),
            ));
        }

        // `offset` 越界必须报错、不能钳到末尾返回空：空结果会谎称「文件就这么多」。
        let start = match offset.unwrap_or(1) {
            0 => 0,
            o if o > total_lines => {
                return Ok(attach_notice(
                    ToolResult::text(
                        format!("偏移 {o} 超出文件末尾（共 {total_lines} 行）"),
                        true,
                    ),
                    path_notice.as_deref(),
                ));
            }
            o => o - 1,
        };
        let end = limit
            .map(|l| (start + l).min(total_lines))
            .unwrap_or(total_lines);

        let selected = &lines[start..end];
        // 先把待格式化区间裁到 `MAX_LINES` 再渲染，否则无 `limit` 的大文件会物化全文件行数。
        let cap = selected.len().min(ys_tool::MAX_LINES);
        let formatted: Vec<String> = selected[..cap]
            .iter()
            .enumerate()
            .map(|(i, line)| format!("{:>6}\t{line}", start + i + 1))
            .collect();

        let budget = self.budget;
        let truncated = ys_tool::head_lines(&formatted, ys_tool::MAX_LINES, budget);

        // 软阈值只在未硬截断时出现，与下方「Showing lines …」互斥。
        let rendered_bytes: usize = formatted.iter().map(|l| l.len()).sum();
        let mut output = truncated.content;
        let shown_end = start + truncated.shown_lines;

        if shown_end < total_lines {
            let next_offset = shown_end + 1;
            output.push_str(&format!(
                "\n\n[已显示第 {}-{} 行，共 {} 行。用 offset={} 继续。]",
                start + 1,
                shown_end,
                total_lines,
                next_offset
            ));
        } else if rendered_bytes >= ys_tool::SOFT_RESULT_BYTES {
            ys_tool::append_notices(&mut output, &[ys_tool::size_notice(rendered_bytes, None)]);
        }

        Ok(attach_notice(
            ToolResult::text(output, false),
            path_notice.as_deref(),
        ))
    }
}

impl ReadTool {
    /// 一次读多个文件：逐文件渲染后拼接，共享一个字节预算（`MAX_BYTES` 是整批上限）；单文件失败不拖垮整批。
    async fn read_many(
        &self,
        targets: &[String],
        offset: Option<usize>,
        limit: Option<usize>,
        boundary: Option<&dyn ys_protocol::BoundarySource>,
    ) -> Result<ToolResult, ToolError> {
        let mut out = String::new();
        let mut budget = self.budget;
        let mut any_ok = false;

        for t in targets {
            let header = format!("=== {t} ===");
            out.push_str(&header);
            out.push('\n');

            let abs = self.workspace.join(t);
            let read = match self.fs.read(&abs, boundary).await {
                Ok(bytes) => String::from_utf8(bytes)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
                Err(crate::fsop::FsError::Denied(msg)) => {
                    return Err(ToolError::PermissionDenied(msg));
                }
                Err(crate::fsop::FsError::Aborted) => {
                    return Err(ToolError::Execution("被用户中止".into()));
                }
                Err(crate::fsop::FsError::NotFound(msg) | crate::fsop::FsError::Other(msg)) => {
                    Err(std::io::Error::other(msg))
                }
            };
            match read {
                Err(e) => {
                    out.push_str(&format!("[read 失败：{e}]\n\n"));
                    budget = budget.saturating_sub(header.len() + 2);
                    continue;
                }
                Ok(content) => {
                    any_ok = true;
                    let body = render_one(&content, offset, limit);
                    // 按剩余预算截断（`head_lines` 兜住行数上限）。
                    let lines: Vec<String> = body.lines().map(str::to_string).collect();
                    let truncated = ys_tool::head_lines(&lines, ys_tool::MAX_LINES, budget);
                    out.push_str(&truncated.content);
                    if truncated.shown_lines < lines.len() {
                        out.push_str(&format!(
                            "\n[truncated at {} bytes across the batch — read this file \
                             separately with offset/limit for more]\n",
                            self.budget
                        ));
                    }
                    out.push('\n');
                    budget = budget.saturating_sub(truncated.content.len() + 1);
                }
            }
        }

        if !any_ok {
            return Ok(ToolResult::text(out.trim_end().to_string(), true));
        }
        Ok(ToolResult::text(out.trim_end().to_string(), false))
    }
}

/// 把文件内容渲染成 `{行号:>6}\t{内容}`；单文件与多文件路径共用本渲染，以免行号/区间语义漂移。
fn render_one(content: &str, offset: Option<usize>, limit: Option<usize>) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    if total == 0 {
        return String::new();
    }
    let start = match offset.unwrap_or(1) {
        0 => 0,
        o if o > total => {
            return format!("偏移 {o} 超出文件末尾（共 {total} 行）");
        }
        o => o - 1,
    };
    let end = limit.map(|l| (start + l).min(total)).unwrap_or(total);
    lines[start..end]
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{:>6}\t{line}", start + i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ctx() -> ToolContext<'static> {
        ToolContext::new(None, PathBuf::from("."), PathBuf::from("."))
    }

    /// 描述即契约：`description` 必须写明支持 `offset`/`limit` 读区间，否则模型会改用 `sed -n`。
    #[test]
    fn spec_description_points_at_offset_and_limit() {
        let tool = ReadTool::new(PathBuf::from("."));
        let d = tool.spec().description;
        assert!(
            d.contains("`offset`") && d.contains("`limit`") && d.contains("行区间"),
            "描述须提示用 offset/limit 读区间（替代 sed/cat）；description = {d}"
        );
    }

    /// workspace 内绝对路径只追加事实注记；相对路径保持原结果。
    #[tokio::test]
    async fn absolute_workspace_path_adds_relative_hint() {
        let dir = test_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, "body").unwrap();
        let tool = ReadTool::new(dir.clone());

        let absolute = tool
            .call(json!({ "path": file.to_string_lossy() }), make_ctx())
            .await
            .unwrap();
        assert!(
            absolute
                .content
                .contains("read：这个路径就在 workspace 根内"),
            "content = {}",
            absolute.content
        );
        assert!(
            absolute.content.contains("`note.txt`"),
            "注记应给出可替代的相对路径；content = {}",
            absolute.content
        );

        let relative = tool
            .call(json!({ "path": "note.txt" }), make_ctx())
            .await
            .unwrap();
        assert!(
            !relative.content.contains("这个路径就在 workspace 根内"),
            "相对路径不应触发注记；content = {}",
            relative.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空文件用绝对路径读取时仍返回空内容：路径注记不得把 `NoOutput` 变成有输出。
    #[tokio::test]
    async fn absolute_empty_file_keeps_empty_result() {
        let dir = test_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("empty.txt");
        std::fs::write(&file, "").unwrap();

        let result = ReadTool::new(dir.clone())
            .call(json!({ "path": file.to_string_lossy() }), make_ctx())
            .await
            .unwrap();

        assert!(!result.is_error);
        assert!(
            result.content.is_empty(),
            "空文件不得因路径注记变为有输出；content = {:?}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_dir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "agent_tools_basic_read_test_{id}_{}_{seq}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn test_read_file() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("test.txt");
        tokio::fs::write(&file, "line1\nline2\nline3\n")
            .await
            .unwrap();

        let tool = ReadTool::new(dir.clone());
        let ctx = make_ctx();
        let input = json!({ "path": "test.txt" });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(result.content.contains("line1"));
        assert!(result.content.contains("line2"));
        assert!(result.content.contains("line3"));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `paths` 一次读多个文件（C2）：都出现、每个前有 `=== <path> ===` 分隔头，且单文件失败不拖垮整批。
    #[tokio::test]
    async fn multi_file_reads_in_one_call_with_headers() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        tokio::fs::write(dir.join("a.txt"), "alpha\n")
            .await
            .unwrap();
        tokio::fs::write(dir.join("b.txt"), "beta\n").await.unwrap();

        let tool = ReadTool::new(dir.clone());
        let ctx = make_ctx();

        let result = tool
            .call(json!({ "paths": ["a.txt", "b.txt"] }), ctx)
            .await
            .unwrap();

        assert!(!result.is_error, "多文件读不应报错：{}", result.content);
        assert!(
            result.content.contains("alpha"),
            "缺 a.txt 内容：{}",
            result.content
        );
        assert!(
            result.content.contains("beta"),
            "缺 b.txt 内容：{}",
            result.content
        );
        assert!(
            result.content.contains("=== a.txt ===") && result.content.contains("=== b.txt ==="),
            "每个文件前必须有分隔头：{}",
            result.content
        );

        // 缺失的文件不拖垮整批。
        let ctx2 = make_ctx();
        let partial = tool
            .call(json!({ "paths": ["a.txt", "missing.txt", "b.txt"] }), ctx2)
            .await
            .unwrap();
        assert!(
            partial.content.contains("alpha") && partial.content.contains("beta"),
            "某个目标缺失时其余文件仍应被读出：{}",
            partial.content
        );
        assert!(
            !partial.is_error,
            "部分成功时不该标成整批失败：{}",
            partial.content
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `path` 与 `paths` 二选一 ⇒ schema 的 `required` 不得强制 `path`（整键省略即「无必填」）。
    #[test]
    fn spec_does_not_require_path() {
        let params = ReadTool::new(PathBuf::from(".")).spec().parameters;
        assert!(
            params.get("required").is_none(),
            "`path` 与 `paths` 二选一，schema 不得声明必填属性；parameters = {params}"
        );
        assert!(
            params["properties"].get("path").is_some()
                && params["properties"].get("paths").is_some(),
            "两个入口都必须保留在 properties 里：{params}"
        );
    }

    /// 只给 `paths`（>=2 项）即可成功，走 `read_many` 的分隔头形态（schema 允许 + 实现接受）。
    #[tokio::test]
    async fn paths_only_reads_multiple_files_with_headers() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        tokio::fs::write(dir.join("a.txt"), "alpha\n")
            .await
            .unwrap();
        tokio::fs::write(dir.join("b.txt"), "beta\n").await.unwrap();

        let result = ReadTool::new(dir.clone())
            .call(json!({ "paths": ["a.txt", "b.txt"] }), make_ctx())
            .await
            .unwrap();

        assert!(!result.is_error, "只给 paths 必须成功：{}", result.content);
        assert!(result.content.contains("=== a.txt ==="));
        assert!(result.content.contains("=== b.txt ==="));
        assert!(result.content.contains("alpha") && result.content.contains("beta"));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `path` 与 `paths` 都不给 ⇒ `InvalidInput("缺少 'path'")`：schema 不兜底，运行时必须兜底。
    #[tokio::test]
    async fn missing_path_and_paths_is_invalid_input() {
        let err = ReadTool::new(PathBuf::from("."))
            .call(json!({}), make_ctx())
            .await
            .unwrap_err();

        assert!(
            matches!(&err, ToolError::InvalidInput(msg) if msg.contains("缺少 'path'")),
            "空参数必须是 InvalidInput 且点名 缺少 'path'；err = {err:?}"
        );
    }

    /// `paths` 只有 1 项时回落单文件读（无分隔头、行号形态不变），钉住 `>= 2` 的阈值。
    #[tokio::test]
    async fn single_entry_paths_falls_back_to_single_file_read() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        tokio::fs::write(dir.join("one.txt"), "only\n")
            .await
            .unwrap();

        let result = ReadTool::new(dir.clone())
            .call(json!({ "paths": ["one.txt"] }), make_ctx())
            .await
            .unwrap();

        assert!(!result.is_error);
        assert!(
            !result.content.contains("=== "),
            "单元素 paths 应退化为单文件形态（无分隔头）：{}",
            result.content
        );
        assert!(
            result.content.starts_with("     1\t"),
            "单文件行号形态必须不变：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 单文件路径逐字节不变（不含分隔头、行号形态不变）。
    #[tokio::test]
    async fn single_file_read_has_no_header() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        tokio::fs::write(dir.join("one.txt"), "only\n")
            .await
            .unwrap();

        let tool = ReadTool::new(dir.clone());
        let result = tool
            .call(json!({ "path": "one.txt" }), make_ctx())
            .await
            .unwrap();

        assert!(
            !result.content.contains("=== "),
            "单文件不应有分隔头：{}",
            result.content
        );
        assert!(result.content.contains("only"));
        assert!(
            result.content.starts_with("     1\t"),
            "单文件行号形态必须不变：{}",
            result.content
        );

        // `paths` 只有一个元素时也必须退化为单文件形态（无分隔头）。
        let one = tool
            .call(json!({ "paths": ["one.txt"] }), make_ctx())
            .await
            .unwrap();
        assert!(
            !one.content.contains("=== "),
            "`paths` 单元素应退化为单文件形态（无分隔头）：{}",
            one.content
        );
        assert!(one.content.starts_with("     1\t"), "{}", one.content);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn test_read_with_offset_limit() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("offset.txt");
        tokio::fs::write(&file, "a\nb\nc\nd\ne\n").await.unwrap();

        let tool = ReadTool::new(dir.clone());
        let ctx = make_ctx();
        let input = json!({ "path": "offset.txt", "offset": 2, "limit": 2 });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(result.content.contains("b"));
        assert!(result.content.contains("c"));
        assert!(!result.content.contains("a"));
        assert!(!result.content.contains("d"));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `offset` 越界必须报错，不得静默返回空串（空结果谎称「文件就这么多」）。
    #[tokio::test]
    async fn test_read_offset_beyond_eof_is_an_error() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("short.txt");
        tokio::fs::write(&file, "a\nb\nc\n").await.unwrap();

        let tool = ReadTool::new(dir.clone());
        let result = tool
            .call(json!({ "path": "short.txt", "offset": 99 }), make_ctx())
            .await
            .unwrap();

        assert!(result.is_error, "越界 offset 必须是错误结果");
        assert!(
            result.content.contains("超出文件末尾"),
            "错误文案须说清原因；content = {}",
            result.content
        );
        assert!(
            result.content.contains("共 3 行"),
            "错误文案须给出真实行数供模型纠正；content = {}",
            result.content
        );

        // 边界：`offset` == total 是**合法**的（读最后一行），不得误报。
        let last = tool
            .call(json!({ "path": "short.txt", "offset": 3 }), make_ctx())
            .await
            .unwrap();
        assert!(
            !last.is_error,
            "offset == 总行数应合法；content = {}",
            last.content
        );
        assert!(last.content.contains('c'));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 多文件批次里单个目标越界：不拖垮整批，但错误必须在正文里可见。
    #[tokio::test]
    async fn test_read_many_offset_beyond_eof_is_visible_per_file() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        tokio::fs::write(dir.join("one.txt"), "a\nb\n")
            .await
            .unwrap();
        tokio::fs::write(dir.join("two.txt"), "x\ny\n")
            .await
            .unwrap();

        let tool = ReadTool::new(dir.clone());
        let result = tool
            .call(
                json!({ "path": "one.txt", "paths": ["one.txt", "two.txt"], "offset": 50 }),
                make_ctx(),
            )
            .await
            .unwrap();

        assert!(
            result.content.contains("超出文件末尾"),
            "越界必须逐文件可见；content = {}",
            result.content
        );
        // 两个文件都越界 ⇒ 整批仍有输出（不是空），且带分隔头。
        assert_eq!(result.content.matches("超出文件末尾").count(), 2);
        assert!(result.content.contains("=== one.txt ==="));
        assert!(result.content.contains("=== two.txt ==="));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn test_read_nonexistent_file() {
        let dir = test_dir();
        let tool = ReadTool::new(dir);
        let ctx = make_ctx();
        let input = json!({ "path": "no_such_file.txt" });
        let result = tool.call(input, ctx).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_read_truncation_hint() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("many.txt");
        let content: String = (1..=10).map(|i| format!("line{i}\n")).collect();
        tokio::fs::write(&file, &content).await.unwrap();

        let tool = ReadTool::new(dir.clone());
        let ctx = make_ctx();
        let input = json!({ "path": "many.txt", "limit": 3 });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(result.content.contains("offset="));
        assert!(result.content.contains("line1"));
        assert!(result.content.contains("line3"));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 钉住续读通知的完整形态与数字：10 行文件取前 3 行 ⇒ `1-3`、总数 `10`、`offset=4`。
    #[tokio::test]
    async fn test_read_hint_reports_exact_bounds_and_numbers() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("exact.txt");
        let content: String = (1..=10).map(|i| format!("line{i}\n")).collect();
        tokio::fs::write(&file, &content).await.unwrap();

        let tool = ReadTool::new(dir.clone());
        let ctx = make_ctx();
        let input = json!({ "path": "exact.txt", "limit": 3 });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(
            result
                .content
                .ends_with("\n\n[已显示第 1-3 行，共 10 行。用 offset=4 继续。]"),
            "通知形态与数字必须逐字精确；实际结尾：{:?}",
            result
                .content
                .chars()
                .rev()
                .take(60)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        );
        // 渲染形态：行号右对齐 6 宽 + 制表符（内容 3 行 + 空行 + 通知 1 行）。
        assert!(result.content.starts_with("     1\tline1\n"));
        assert!(result.content.contains("\n     3\tline3"));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// P1 陷阱回归网：取子区间且未触顶时，只要文件还有后续行就必须追加续读通知（判据是文件剩余行）。
    #[tokio::test]
    async fn test_read_subrange_without_truncation_still_hints() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("subrange.txt");
        let content: String = (1..=10).map(|i| format!("line{i}\n")).collect();
        tokio::fs::write(&file, &content).await.unwrap();

        let tool = ReadTool::new(dir.clone());
        let ctx = make_ctx();
        let input = json!({ "path": "subrange.txt", "offset": 5, "limit": 2 });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(result.content.contains("line5"));
        assert!(result.content.contains("line6"));
        assert!(!result.content.contains("line7"));
        assert!(
            result
                .content
                .ends_with("\n\n[已显示第 5-6 行，共 10 行。用 offset=7 继续。]"),
            "子区间未触顶但文件有剩余行时仍须通知；实际结尾：{:?}",
            result
                .content
                .chars()
                .rev()
                .take(60)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// N4：整段结果 ≥ 软阈值且未被硬截断 ⇒ 附软阈值提示（与续读通知互斥，不得两块并存）。
    #[tokio::test]
    async fn read_caps_result_at_narrower_budget_than_bash() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("wide.txt");
        // 100 行 × ~307 B ≈ 30 KiB ⇒ 超 16 KiB 预算、但远小于 50 KiB。
        tokio::fs::write(&file, format!("{}\n", "y".repeat(300)).repeat(100))
            .await
            .unwrap();

        let tool = ReadTool::new(dir.clone());
        let result = tool
            .call(json!({ "path": "wide.txt" }), make_ctx())
            .await
            .unwrap();

        assert!(!result.is_error);
        assert!(
            result.content.len() < ys_tool::MAX_BYTES,
            "结果应远小于 50 KiB 硬闸门（说明走的是 16 KiB 预算），实际 {} B",
            result.content.len()
        );
        assert!(
            result.content.contains("已显示第"),
            "截断后必须给续读通知（否则模型无从继续）：{}",
            result.content.chars().rev().take(160).collect::<String>()
        );
        assert!(
            result.content.contains("用 offset="),
            "续读通知必须带 offset：{}",
            result.content.chars().rev().take(160).collect::<String>()
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn test_read_large_range_gets_soft_size_notice() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("big.txt");
        // `read` 的硬闸门是 8 KiB ⇒ 内容必须落在 `[SOFT_RESULT_BYTES, 8 KiB)` 内：40 行 × ~307 B ≈ 12 KiB。
        let content = format!("{}\n", "x".repeat(300)).repeat(40);
        tokio::fs::write(&file, &content).await.unwrap();

        let tool = ReadTool::new(dir.clone());
        let result = tool
            .call(json!({ "path": "big.txt" }), make_ctx())
            .await
            .unwrap();

        assert!(!result.is_error);
        assert!(
            result.content.contains("结果很大"),
            "大结果应带软阈值提示：{}",
            result.content.chars().take(120).collect::<String>()
        );
        assert!(
            !result.content.contains("已显示第"),
            "未截断时不应出现续读通知：{}",
            result.content.chars().rev().take(120).collect::<String>()
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 注入的预算生效：同文件下 `with_result_budget(1024)` 的结果远小于默认预算的，且仍带续读通知。
    #[tokio::test]
    async fn with_result_budget_narrows_the_rendered_output() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("wide.txt");
        tokio::fs::write(&file, format!("{}\n", "y".repeat(300)).repeat(100))
            .await
            .unwrap();

        let input = json!({ "path": "wide.txt" });
        let default = ReadTool::new(dir.clone())
            .call(input.clone(), make_ctx())
            .await
            .unwrap();
        let narrow = ReadTool::new(dir.clone())
            .with_result_budget(1024)
            .call(input, make_ctx())
            .await
            .unwrap();

        assert!(!narrow.is_error);
        assert!(
            narrow.content.len() < default.content.len(),
            "注入更窄预算必须真收窄：narrow={} default={}",
            narrow.content.len(),
            default.content.len()
        );
        assert!(
            narrow.content.len() < 2048,
            "1024 B 预算的结果必须远小于默认预算，实际 {} B",
            narrow.content.len()
        );
        assert!(
            narrow.content.contains("用 offset="),
            "收窄后必须给续读通知：{}",
            narrow.content
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 预算构造期钳制在 `[512, MAX_BYTES]`；越界值不得把结果剪成空或宽过硬闸门。
    #[test]
    fn with_result_budget_clamps_to_sane_range() {
        let ws = PathBuf::from(".");
        assert_eq!(ReadTool::new(ws.clone()).budget, ys_tool::READ_RESULT_BUDGET_BYTES);
        assert_eq!(ReadTool::new(ws.clone()).with_result_budget(0).budget, 512);
        assert_eq!(
            ReadTool::new(ws.clone())
                .with_result_budget(usize::MAX)
                .budget,
            ys_tool::MAX_BYTES
        );
        assert_eq!(
            ReadTool::new(ws).with_result_budget(4096).budget,
            4096,
            "区间内的注入值必须原样保留"
        );
    }
}
