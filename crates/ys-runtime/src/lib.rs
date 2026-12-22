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

    /// `agent_loop` 替换执行策略：自定义 Loop 被 `run_turn` 真的调到（而非 `BasicLoop`）。
    #[tokio::test]
    async fn agent_loop_setter_replaces_execution_strategy() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct MarkLoop(Arc<AtomicBool>);

        #[async_trait::async_trait]
        impl AgentLoop for MarkLoop {
            async fn run_turn(
                &self,
                _input: AgentInput,
                _ctx: &mut RuntimeContext<'_>,
            ) -> Result<RunResult, LoopError> {
                self.0.store(true, Ordering::SeqCst);
                Ok(RunResult {
                    stop_reason: StopReason::Completed,
                    usage: ys_core::Usage::default(),
                    cache_reading: None,
                    compaction_usage: ys_core::Usage::default(),
                    rounds: 7,
                    final_message: None,
                })
            }
        }

        let called = Arc::new(AtomicBool::new(false));
        let model = MockModel::new("m");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut agent = AgentBuilder::new()
            .agent_loop(MarkLoop(called.clone()))
            .build()
            .unwrap();

        let result = agent
            .run_turn(
                AgentInput::text("go"),
                AgentPorts::new(Some(&model), &mut session, &mut events, None),
            )
            .await
            .unwrap();

        assert!(
            called.load(Ordering::SeqCst),
            "agent_loop 设置的 Loop 必须被调用"
        );
        assert_eq!(result.rounds, 7, "结果应来自自定义 Loop，而非 BasicLoop");
    }

    /// `summarizer` 设置后必须进 `RuntimeContext`（否则第三方摘要器不可达）。
    #[tokio::test]
    async fn summarizer_setter_reaches_runtime_context() {
        use std::sync::{Arc, Mutex};

        struct Probe;

        #[async_trait::async_trait]
        impl ys_tool::Summarizer for Probe {
            async fn summarize(&self, _c: &str, _p: &str) -> Result<String, String> {
                Ok("s".into())
            }
        }

        /// 记录 `ctx.summarizer` 是否在、以及调一下拿到的回值（行为断言，兼验原样转发）。
        struct InspectLoop(Arc<Mutex<Option<Option<String>>>>);

        #[async_trait::async_trait]
        impl AgentLoop for InspectLoop {
            async fn run_turn(
                &self,
                _input: AgentInput,
                ctx: &mut RuntimeContext<'_>,
            ) -> Result<RunResult, LoopError> {
                let observed = match ctx.summarizer {
                    Some(s) => Some(s.summarize("c", "p").await.unwrap_or_default()),
                    None => None,
                };
                *self.0.lock().unwrap() = Some(observed);
                Ok(RunResult {
                    stop_reason: StopReason::Completed,
                    usage: ys_core::Usage::default(),
                    cache_reading: None,
                    compaction_usage: ys_core::Usage::default(),
                    rounds: 0,
                    final_message: None,
                })
            }
        }

        let seen = Arc::new(Mutex::new(None));
        let model = MockModel::new("m");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let mut agent = AgentBuilder::new()
            .agent_loop(InspectLoop(seen.clone()))
            .summarizer(Probe)
            .build()
            .unwrap();
        agent
            .run_turn(
                AgentInput::text("go"),
                AgentPorts::new(Some(&model), &mut session, &mut events, None),
            )
            .await
            .unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            Some(Some("s".to_string())),
            "builder 设的 summarizer 必须出现在 RuntimeContext 上并可被真的调到"
        );

        // 不设时保持 None（循环回落到模型摘要器）。
        let seen2 = Arc::new(Mutex::new(None));
        let mut agent2 = AgentBuilder::new()
            .agent_loop(InspectLoop(seen2.clone()))
            .build()
            .unwrap();
        agent2
            .run_turn(
                AgentInput::text("go"),
                AgentPorts::new(Some(&model), &mut session, &mut events, None),
            )
            .await
            .unwrap();
        assert_eq!(*seen2.lock().unwrap(), Some(None));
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
