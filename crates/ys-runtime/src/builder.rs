use super::{Agent, BuildError};
use std::path::PathBuf;
use ys_component::RunLimits;
use ys_loop::{AgentLoop, BasicLoop};
use ys_tool::{ApprovalHandler, Summarizer, Tool, ToolRegistry};

/// Agent 的静态组合器；会话、事件出口、模型与边界控制源均由调用方经端口传入。
pub struct AgentBuilder {
    tools: Vec<Box<dyn Tool>>,
    loop_impl: Option<Box<dyn AgentLoop>>,
    limits: RunLimits,
    cwd: Option<PathBuf>,
    workspace_root: Option<PathBuf>,
    approval: Option<Box<dyn ApprovalHandler>>,
    summarizer: Option<Box<dyn Summarizer>>,
    system_prompt: Option<String>,
}

impl AgentBuilder {
    pub fn new() -> Self {
        Self {
            tools: Vec::new(),
            loop_impl: None,
            limits: RunLimits::default(),
            cwd: None,
            workspace_root: None,
            approval: None,
            summarizer: None,
            system_prompt: None,
        }
    }

    pub fn tool(mut self, tool: impl Tool + 'static) -> Self {
        self.tools.push(Box::new(tool));
        self
    }

    /// 批量追加工具，按传入顺序注册；重名由 `build()` 时的 `ToolRegistry` 报错。
    pub fn tools(mut self, tools: Vec<Box<dyn Tool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    pub fn limits(mut self, limits: RunLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn working_dir(mut self, cwd: PathBuf, workspace_root: PathBuf) -> Self {
        self.cwd = Some(cwd);
        self.workspace_root = Some(workspace_root);
        self
    }

    pub fn approval(mut self, handler: impl ApprovalHandler + 'static) -> Self {
        self.approval = Some(Box::new(handler));
        self
    }

    /// 替换执行策略；不设则用 [`BasicLoop`]。
    pub fn agent_loop(mut self, loop_impl: impl AgentLoop + 'static) -> Self {
        self.loop_impl = Some(Box::new(loop_impl));
        self
    }

    /// 提供工具摘要器；不设则循环用模型摘要器。
    pub fn summarizer(mut self, summarizer: impl Summarizer + 'static) -> Self {
        self.summarizer = Some(Box::new(summarizer));
        self
    }

    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    pub fn build(self) -> Result<Agent, BuildError> {
        let registry =
            ToolRegistry::build(self.tools).map_err(|e| BuildError::ToolRegistry(e.to_string()))?;

        let loop_impl = self.loop_impl.unwrap_or_else(|| Box::new(BasicLoop));

        let cwd = self
            .cwd
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        let workspace_root = self.workspace_root.unwrap_or_else(|| cwd.clone());

        Ok(Agent::new(
            loop_impl,
            registry,
            self.limits,
            cwd,
            workspace_root,
            self.approval,
            self.summarizer,
            self.system_prompt,
        ))
    }
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self::new()
    }
}
