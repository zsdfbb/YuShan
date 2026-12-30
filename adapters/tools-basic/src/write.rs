use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use ys_core::ToolResult;
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec};

use crate::fsop::{FsRunner, InProcessFsRunner};
use crate::workspace_path::{absolute_notice, attach_notice};

pub struct WriteTool {
    workspace: PathBuf,
    /// 文件操作执行者（默认进程内直通；装配处注入沙箱版）。
    fs: Arc<dyn FsRunner>,
}

impl WriteTool {
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            workspace,
            fs: Arc::new(InProcessFsRunner),
        }
    }

    /// 注入执行者 —— 沙箱可用时写文件走子进程，由内核裁决权限。
    pub fn with_fs_runner(mut self, fs: Arc<dyn FsRunner>) -> Self {
        self.fs = fs;
        self
    }
}

#[async_trait::async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "write",
            "新建或覆盖文件。需要时创建父目录。",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "要写的文件路径。相对路径相对 workspace 根解析。只有文件在 workspace 外时才用绝对路径。" },
                    "content": { "type": "string", "description": "要写入文件的内容" }
                },
                "required": ["path", "content"]
            }),
        )
    }

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("缺少 'path'".into()))?;
        let content = input["content"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("缺少 'content'".into()))?;
        let path_notice = absolute_notice("write", path, &self.workspace);

        let abs_path = self.workspace.join(path);

        // 创建父目录与写文件同走一次 runner（子进程里做，沙箱才管得着父目录）。
        self.fs
            .write(&abs_path, content.as_bytes(), ctx.boundary)
            .await
            .map_err(|e| match e {
                crate::fsop::FsError::Denied(msg) => ToolError::PermissionDenied(msg),
                crate::fsop::FsError::Aborted => ToolError::Execution("被用户中止".into()),
                crate::fsop::FsError::NotFound(msg) | crate::fsop::FsError::Other(msg) => {
                    ToolError::Execution(format!("写入 {path} 失败：{msg}"))
                }
            })?;

        Ok(attach_notice(
            ToolResult::text(format!("已成功写入 {path}"), false),
            path_notice.as_deref(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ctx() -> ToolContext<'static> {
        ToolContext::new(None, PathBuf::from("."), PathBuf::from("."))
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
            "agent_tools_basic_write_test_{id}_{}_{seq}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn test_write_new_file() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("new.txt");

        let tool = WriteTool::new(dir.clone());
        let ctx = make_ctx();
        let input = json!({ "path": "new.txt", "content": "hello world" });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(result.content.contains("已成功写入 new.txt"));

        let written = tokio::fs::read_to_string(&file).await.unwrap();
        assert_eq!(written, "hello world");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 绝对路径写入成功后追加相对路径事实；相对路径不追加。
    #[tokio::test]
    async fn absolute_workspace_path_adds_relative_hint() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("absolute.txt");
        let tool = WriteTool::new(dir.clone());

        let result = tool
            .call(
                json!({ "path": file.to_string_lossy(), "content": "x" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert!(
            result
                .content
                .contains("write：这个路径就在 workspace 根内"),
            "content = {}",
            result.content
        );
        assert!(
            result.content.contains("`absolute.txt`"),
            "注记应给出可替代的相对路径；content = {}",
            result.content
        );

        let relative = tool
            .call(
                json!({ "path": "relative.txt", "content": "x" }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert!(!relative.content.contains("这个路径就在 workspace 根内"));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn test_write_overwrite() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("overwrite.txt");
        tokio::fs::write(&file, "old content").await.unwrap();

        let tool = WriteTool::new(dir.clone());
        let ctx = make_ctx();
        let input = json!({ "path": "overwrite.txt", "content": "new content" });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        let written = tokio::fs::read_to_string(&file).await.unwrap();
        assert_eq!(written, "new content");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn test_write_creates_parent_dirs() {
        let dir = test_dir();
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("sub/nested/file.txt");

        let tool = WriteTool::new(dir.clone());
        let ctx = make_ctx();
        let input = json!({ "path": "sub/nested/file.txt", "content": "nested" });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        let written = tokio::fs::read_to_string(&file).await.unwrap();
        assert_eq!(written, "nested");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
