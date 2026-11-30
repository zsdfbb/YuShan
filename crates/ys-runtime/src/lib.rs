//! ys-runtime: 组装 facade，锁定外部导入路径

mod agent;
mod builder;
mod error;
pub mod prelude;

pub use agent::*;
pub use builder::*;
pub use error::*;

#[cfg(test)]
mod tests {
    use super::prelude::*;
    use ys_event::CollectingSink;
    use ys_model::MockModel;
    use ys_session::{MemorySession, Session};

    struct EchoTool;

    #[async_trait::async_trait]
    impl ys_tool::Tool for EchoTool {
        fn spec(&self) -> ys_tool::ToolSpec {
            ys_tool::ToolSpec::new("echo", "echoes input", serde_json::json!({}))
        }
        async fn call(
            &self,
            input: serde_json::Value,
            _ctx: ys_tool::ToolContext<'_>,
        ) -> Result<ys_tool::ToolResult, ys_tool::ToolError> {
            Ok(ys_tool::ToolResult::text(input.to_string(), false))
        }
    }

    #[tokio::test]
    async fn test_agent_builder_and_run() {
        let model = MockModel::new("test");
        model.push_text("hello");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let mut agent = AgentBuilder::new().build().unwrap();
        let result = agent
            .run_turn(
                AgentInput::text("hi"),
                AgentPorts::new(Some(&model), &mut session, &mut events, None),
            )
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Completed);
    }

    /// 空 builder（无工具、无 model/session/events 端口）能成功构建。
    #[test]
    fn test_empty_builder_builds_successfully() {
        let agent = AgentBuilder::new().build().expect("空 builder 应能构建");
        assert!(agent.tool_names().is_empty(), "默认不注册工具");
    }

    #[tokio::test]
    async fn test_run_without_model_fails() {
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut agent = AgentBuilder::new().build().unwrap();

        let result = agent
            .run_turn(
                AgentInput::text("hi"),
                AgentPorts::new(None, &mut session, &mut events, None),
            )
            .await;
        assert!(result.is_err());
        let msg = result.err().unwrap().to_string();
        assert!(
            msg.contains("No model configured"),
            "error should mention no model: {msg}"
        );

        // 终止事件不变量：开跑前失败也要发 `RunFailed`，否则 UI 收到零事件。
        assert!(
            events.events().iter().any(|e| matches!(
                e,
                AgentEvent::RunFailed { error } if error.contains("No model configured")
            )),
            "无模型时必须在返回 Err 前发 RunFailed，实际事件：{:?}",
            events.events()
        );
    }

    #[tokio::test]
    async fn test_agent_run_with_limits() {
        let model = MockModel::new("test");
        model.push_tool_call("echo", serde_json::json!({}));
        model.push_tool_call("echo", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let mut agent = AgentBuilder::new()
            .tool(EchoTool)
            .limits(RunLimits::new(2))
            .build()
            .unwrap();
        let result = agent
            .run_turn(
                AgentInput::text("go"),
                AgentPorts::new(Some(&model), &mut session, &mut events, None),
            )
            .await
            .unwrap();
        // 两轮后应命中最大 round 数
        assert_eq!(result.stop_reason, StopReason::MaxRounds);
        assert_eq!(result.rounds, 2);
    }

    /// 入口即中止：预置 `Abort` → `run_turn` 返回 `Cancelled`。
    #[tokio::test]
    async fn test_abort_boundary_cancels_turn() {
        let model = MockModel::new("test");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let boundary = QueueBoundarySource::new();
        boundary.push(Boundary::Abort); // 运行前已中止

        let mut agent = AgentBuilder::new().build().unwrap();
        let result = agent
            .run_turn(
                AgentInput::text("go"),
                AgentPorts::new(
                    Some(&model),
                    &mut session,
                    &mut events,
                    Some(std::sync::Arc::new(boundary)),
                ),
            )
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Cancelled);
    }

    /// agent 无状态：同一 `Agent` 配不同 [`AgentPorts`] 能分别跑，互不串会话。
    #[tokio::test]
    async fn same_agent_instance_runs_with_different_ports() {
        let m1 = MockModel::new("m1");
        m1.push_text("one");
        let m2 = MockModel::new("m2");
        m2.push_text("two");

        let mut s1 = MemorySession::new();
        let mut e1 = CollectingSink::new();
        let mut s2 = MemorySession::new();
        let mut e2 = CollectingSink::new();

        let mut agent = AgentBuilder::new().build().unwrap();

        agent
            .run_turn(
                AgentInput::text("a"),
                AgentPorts::new(Some(&m1), &mut s1, &mut e1, None),
            )
            .await
            .unwrap();
        agent
            .run_turn(
                AgentInput::text("b"),
                AgentPorts::new(Some(&m2), &mut s2, &mut e2, None),
            )
            .await
            .unwrap();

        assert_eq!(s1.messages().len(), 2, "会话 1 应独立记录");
        assert_eq!(s2.messages().len(), 2, "会话 2 应独立记录");
    }
}
