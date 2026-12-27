use std::path::PathBuf;
use std::sync::Arc;

use ys_component::{RunLimits, RuntimeContext};
use ys_event::{AgentEvent, EventSink};
use ys_loop::{AgentInput, AgentLoop, LoopError, RunResult};
use ys_model::Model;
use ys_protocol::BoundarySource;
use ys_session::Session;
use ys_tool::{ApprovalHandler, SubagentRunner, Summarizer, ToolRegistry};

/// 一次 `run_turn` 所需的外部端口；会话与配置归接线器，Agent 只借用不持有。
pub struct AgentPorts<'a> {
    /// 当前模型；`None` = 未配置（`run_turn` 先发 `RunFailed` 再返回 `ConfigError`）。
    pub model: Option<&'a dyn Model>,
    /// 会话（消息历史），归接线器所有。
    pub session: &'a mut dyn Session,
    /// 事件出口，归接线器所有。
    pub events: &'a mut dyn EventSink,
    /// 轮边界控制源；`None` = 无边界控制。模型适配器需在 `await` 期间共享同一份 abort 状态 ⇒ `Arc`。
    pub boundary: Option<Arc<dyn BoundarySource>>,
    /// 一次性派发能力；`None` = 本回合不支持 `subagent` 派发工具。
    pub subagent: Option<&'a dyn SubagentRunner>,
}

impl<'a> AgentPorts<'a> {
    /// 便捷构造：顺序 `model, session, events, boundary`。
    pub fn new(
        model: Option<&'a dyn Model>,
        session: &'a mut dyn Session,
        events: &'a mut dyn EventSink,
        boundary: Option<Arc<dyn BoundarySource>>,
    ) -> Self {
        Self {
            model,
            session,
            events,
            boundary,
            subagent: None,
        }
    }

    /// 链式挂载派发能力。
    pub fn with_subagent(mut self, subagent: &'a dyn SubagentRunner) -> Self {
        self.subagent = Some(subagent);
        self
    }
}

/// **无状态**执行器：只持有工具、限制、系统提示与工作目录，不持有会话态。
pub struct Agent {
    loop_impl: Box<dyn AgentLoop>,
    registry: ToolRegistry,
    limits: RunLimits,
    cwd: PathBuf,
    workspace_root: PathBuf,
    approval: Option<Box<dyn ApprovalHandler>>,
    summarizer: Option<Box<dyn Summarizer>>,
    system_prompt: Option<String>,
}

impl Agent {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        loop_impl: Box<dyn AgentLoop>,
        registry: ToolRegistry,
        limits: RunLimits,
        cwd: PathBuf,
        workspace_root: PathBuf,
        approval: Option<Box<dyn ApprovalHandler>>,
        summarizer: Option<Box<dyn Summarizer>>,
        system_prompt: Option<String>,
    ) -> Self {
        Self {
            loop_impl,
            registry,
            limits,
            cwd,
            workspace_root,
            approval,
            summarizer,
            system_prompt,
        }
    }

    /// 运行单个 turn；取 `&mut self` 保证同时只跑一次，未配模型则先发 `RunFailed` 再返回 `ConfigError`。
    pub async fn run_turn(
        &mut self,
        input: AgentInput,
        ports: AgentPorts<'_>,
    ) -> Result<RunResult, LoopError> {
        let (approval, limits) = (None, self.limits.clone());
        self.run_turn_with(input, ports, approval, limits).await
    }

    /// 同 [`run_turn`](Self::run_turn)，但本次调用临时换审批器与 limits（复盘靠它复用父前缀）。
    pub async fn run_turn_with(
        &mut self,
        input: AgentInput,
        ports: AgentPorts<'_>,
        approval_override: Option<&dyn ApprovalHandler>,
        limits_override: ys_component::RunLimits,
    ) -> Result<RunResult, LoopError> {
        let Some(model) = ports.model else {
            let message = "No model configured. Use /login to configure an API provider.";
            // 投递失败不覆盖原始配置错误：消费者消失时「没配模型」仍是最有说明力的原因。
            let _ = ys_event::emit(
                ports.events,
                AgentEvent::RunFailed {
                    error: message.to_string(),
                },
            )
            .await;
            return Err(LoopError::ConfigError(message.to_string()));
        };
        let mut ctx = RuntimeContext::new(
            model,
            &self.registry,
            ports.session,
            ports.events,
            limits_override,
            self.cwd.clone(),
            self.workspace_root.clone(),
            approval_override.or(self.approval.as_deref()),
            self.system_prompt.clone(),
        );
        ctx.boundary = ports.boundary;
        ctx.subagent = ports.subagent;
        ctx.summarizer = self.summarizer.as_deref();
        self.loop_impl.run_turn(input, &mut ctx).await
    }

    /// 返回工具名称，供 banner/footer 展示可用工具。
    pub fn tool_names(&self) -> Vec<String> {
        self.registry
            .names()
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// 返回以 token 计的 model context window 大小。
    pub fn context_window(&self) -> usize {
        self.limits.context_window
    }

    /// 返回每轮固定开销（system prompt + 工具表 spec）的 token 估算；压缩后的真实占用 = 会话估算 + 本值。
    pub fn fixed_prompt_tokens(&self) -> usize {
        self.limits.fixed_prompt_tokens
    }

    /// 返回活对话的 system prompt（`None` = 未设置）；压缩摘要调用必须逐字复用它才能命中 KV cache。
    pub fn system_prompt(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    /// 返回本次装配的工具表 spec（按注册顺序）；M1 的「前缀一致」断言靠它。
    pub fn specs(&self) -> &[ys_tool::ToolSpec] {
        self.registry.specs()
    }

    /// 返回本次装配的 limits（复盘回合在此基础上只压轮数与墙钟）。
    pub fn limits(&self) -> &RunLimits {
        &self.limits
    }

    /// 设置 model 的 context window（运行期刷新：`/login`、`/model` 可换到差 16 倍的窗口）。
    pub fn set_context_window(&mut self, window: usize) {
        self.limits.context_window = window;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentBuilder;
    use ys_core::StopReason;
    use ys_event::CollectingSink;
    use ys_model::MockModel;
    use ys_protocol::{Boundary, QueueBoundarySource};
    use ys_session::MemorySession;
    use ys_tool::{Tool, ToolContext, ToolResult, ToolSpec};

    struct MockTool(&'static str);

    #[async_trait::async_trait]
    impl Tool for MockTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(self.0, "desc", serde_json::json!({}))
        }

        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<ToolResult, ys_tool::ToolError> {
            unimplemented!()
        }
    }

    fn test_agent() -> Agent {
        AgentBuilder::new().build().unwrap()
    }

    #[test]
    fn test_tool_names_empty_by_default() {
        let agent = test_agent();
        // 默认 builder 不注册任何工具。
        assert_eq!(agent.tool_names().len(), 0);
    }

    #[test]
    fn test_tool_names_returns_registered_tools() {
        let agent = AgentBuilder::new()
            .tool(MockTool("read"))
            .tool(MockTool("write"))
            .build()
            .unwrap();
        let names = agent.tool_names();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"read".to_string()));
        assert!(names.contains(&"write".to_string()));
    }

    #[test]
    fn test_context_window_default() {
        let agent = test_agent();
        // RunLimits::default() 的 context_window = 1_000_000
        assert_eq!(agent.context_window(), 1_000_000);
    }

    #[test]
    fn test_set_context_window_overrides_default() {
        let mut agent = test_agent();
        agent.set_context_window(1_000_000);
        assert_eq!(agent.context_window(), 1_000_000);
        // 再改一次也应生效（运行期可反复刷新）。
        agent.set_context_window(32_000);
        assert_eq!(agent.context_window(), 32_000);
    }

    /// 入口即中止：预置 `Abort` → `run_turn` 返回 `Cancelled`。
    #[tokio::test]
    async fn test_abort_boundary_triggers_cancellation() {
        let model = MockModel::new("test");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let mut agent = test_agent();
        let boundary = QueueBoundarySource::new();
        boundary.push(Boundary::Abort); // 运行前已中止

        let result = agent
            .run_turn(
                ys_loop::AgentInput::text("go"),
                AgentPorts::new(
                    Some(&model),
                    &mut session,
                    &mut events,
                    Some(Arc::new(boundary)),
                ),
            )
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Cancelled);
    }
}
