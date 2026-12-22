use std::path::PathBuf;
use std::sync::Arc;

use super::RunLimits;
use ys_event::EventSink;
use ys_model::Model;
use ys_protocol::BoundarySource;
use ys_session::Session;
use ys_tool::{ApprovalHandler, SubagentRunner, Summarizer, ToolRegistry};

#[non_exhaustive]
pub struct RuntimeContext<'a> {
    pub model: &'a dyn Model,
    pub registry: &'a ToolRegistry,
    pub session: &'a mut dyn Session,
    pub events: &'a mut dyn EventSink,
    pub limits: RunLimits,
    pub cwd: PathBuf,
    pub workspace_root: PathBuf,
    pub approval: Option<&'a dyn ApprovalHandler>,
    pub system_prompt: Option<String>,
    /// 轮边界控制源（steering + abort 的唯一入口）；`None` = 无边界控制（既无插话也无取消），收 `Arc` 因适配器需跨 `await` 持有同一份 abort 状态。
    pub boundary: Option<Arc<dyn BoundarySource>>,
    /// 一次性派发能力（可选），经 [`RuntimeContext::with_subagent`] 挂载；`None` = 本回合不支持派发。
    pub subagent: Option<&'a dyn SubagentRunner>,
    /// 一次性摘要能力（可选），经 [`RuntimeContext::with_summarizer`] 挂载；`None` = 循环回落到模型摘要器。
    pub summarizer: Option<&'a dyn Summarizer>,
}

impl<'a> RuntimeContext<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        model: &'a dyn Model,
        registry: &'a ToolRegistry,
        session: &'a mut dyn Session,
        events: &'a mut dyn EventSink,
        limits: RunLimits,
        cwd: PathBuf,
        workspace_root: PathBuf,
        approval: Option<&'a dyn ApprovalHandler>,
        system_prompt: Option<String>,
    ) -> Self {
        Self {
            model,
            registry,
            session,
            events,
            limits,
            cwd,
            workspace_root,
            approval,
            system_prompt,
            boundary: None,
            subagent: None,
            summarizer: None,
        }
    }

    /// 链式挂载轮边界控制源（收 `Arc` 因 loop 侧与适配器侧需看到同一份 abort 状态）；`None` 时行为不变。
    pub fn with_boundary(mut self, boundary: Arc<dyn BoundarySource>) -> Self {
        self.boundary = Some(boundary);
        self
    }

    /// 链式挂载派发能力。`None` 时行为不变。
    pub fn with_subagent(mut self, subagent: &'a dyn SubagentRunner) -> Self {
        self.subagent = Some(subagent);
        self
    }

    /// 链式挂载摘要能力。不挂载时循环按原有方式自建模型摘要器，行为不变。
    pub fn with_summarizer(mut self, summarizer: &'a dyn Summarizer) -> Self {
        self.summarizer = Some(summarizer);
        self
    }
}
