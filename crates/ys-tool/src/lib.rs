//! ys-tool: 工具接口与注册表

mod approval;
mod context;
mod contribution;
mod error;
mod notice;
mod plugin;
mod registry;
pub mod slot;
mod spec;
mod subagent;
mod summarizer;
mod truncate;
mod worktree;

pub use approval::{ApprovalChain, ApprovalDecision, ApprovalHandler, AutoApprove};
pub use context::*;
pub use contribution::*;
pub use error::*;
pub use notice::*;
pub use plugin::*;
pub use registry::*;
pub use slot::SessionSlot;
pub use spec::*;
pub use subagent::*;
pub use summarizer::*;
pub use truncate::*;
pub use worktree::WorktreeResolver;

// 为方便起见从 ys-core 再导出
pub use ys_core::{ToolCallId, ToolResult};

use async_trait::async_trait;
use serde_json::Value;

/// Tool 接口 — 自描述 + 执行
#[async_trait]
pub trait Tool: Send + Sync {
    /// 返回 tool 的 spec（构建时调用一次，缓存）
    fn spec(&self) -> ToolSpec;

    /// 本工具单次 `call` 的墙钟上限；`None` = 未声明，由循环回落。声明值**优先于** `bash_timeout`（不取 min）。
    fn timeout(&self) -> Option<std::time::Duration> {
        None
    }

    /// 本工具是否可在**同一批**里与其他工具并发执行；只有每个工具都为 `true` 时循环才并行。
    fn is_concurrency_safe(&self) -> bool {
        false
    }

    /// 用给定输入执行 tool
    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use ys_protocol::{Boundary, QueueBoundarySource};

    struct DummyTool {
        spec: ToolSpec,
    }

    impl DummyTool {
        fn new(name: &str) -> Self {
            Self {
                spec: ToolSpec {
                    name: name.into(),
                    description: format!("dummy tool {name}"),
                    parameters: serde_json::json!({}),
                },
            }
        }
    }

    #[async_trait]
    impl Tool for DummyTool {
        fn spec(&self) -> ToolSpec {
            self.spec.clone()
        }

        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::text("ok", false))
        }
    }

    #[test]
    fn test_registry_build_and_lookup() {
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(DummyTool::new("bash")),
            Box::new(DummyTool::new("read")),
        ];
        let registry = ToolRegistry::build(tools).unwrap();
        assert!(registry.get("bash").is_some());
        assert!(registry.get("read").is_some());
        assert!(registry.get("missing").is_none());
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn test_registry_duplicate_name() {
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(DummyTool::new("bash")),
            Box::new(DummyTool::new("bash")),
        ];
        let err = ToolRegistry::build(tools).unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[test]
    fn test_tool_context_exposes_boundary_abort_probe() {
        let boundary = QueueBoundarySource::new();
        let ctx = ToolContext::new(Some(&boundary), PathBuf::from("."), PathBuf::from("."));
        assert!(!ctx.boundary.expect("boundary 已挂载").is_aborted());
        boundary.push(Boundary::Abort);
        assert!(
            ctx.boundary.expect("boundary 已挂载").is_aborted(),
            "Abort 入队后工具应能经 boundary 探针看到"
        );
    }

    #[test]
    fn test_tool_context_without_boundary() {
        let ctx = ToolContext::new(None, PathBuf::from("."), PathBuf::from("."));
        assert!(ctx.boundary.is_none(), "无边界控制时 boundary 为 None");
    }

    #[test]
    fn test_registry_specs() {
        let tools: Vec<Box<dyn Tool>> =
            vec![Box::new(DummyTool::new("a")), Box::new(DummyTool::new("b"))];
        let registry = ToolRegistry::build(tools).unwrap();
        let specs = registry.specs();
        assert_eq!(specs.len(), 2);
    }

    #[test]
    fn test_worktree_resolver_is_object_safe() {
        struct Stub;

        impl WorktreeResolver for Stub {
            fn resolve(&self, name: &str) -> Result<PathBuf, String> {
                Ok(PathBuf::from(name))
            }
        }

        let resolver: Box<dyn WorktreeResolver> = Box::new(Stub);
        assert_eq!(resolver.resolve("pr-42"), Ok(PathBuf::from("pr-42")));
    }
}
