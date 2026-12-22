//! 装配期 `agent-loop` 服务：默认提供 `BasicLoop`，第三方可用同名服务替换。

use std::sync::Arc;

use ys_loop::{AgentLoop, BasicLoop};
use ys_plugin::{Context, Service};

/// 执行循环工厂：每建一个 Agent 就产出一个新 `AgentLoop`（`AgentLoop` 不可 `clone`）。
pub trait AgentLoopFactory: Send + Sync + 'static {
    /// 造一个执行循环实例。
    fn build(&self) -> Box<dyn AgentLoop>;
}

/// 默认工厂：产出 [`BasicLoop`]。
pub struct DefaultAgentLoopFactory;

impl AgentLoopFactory for DefaultAgentLoopFactory {
    fn build(&self) -> Box<dyn AgentLoop> {
        Box::new(BasicLoop)
    }
}

/// 服务键：提供点与读取点共用同一个常量。
pub const AGENT_LOOP_SERVICE: &str = "agent-loop";

/// 「插件即服务」的载荷：`Context::get` 只能按具体类型取，故包一层（内部是 trait object）。
pub struct LoopService(pub Arc<dyn AgentLoopFactory>);

impl Service for LoopService {
    fn name(&self) -> &str {
        AGENT_LOOP_SERVICE
    }
}

impl LoopService {
    /// 默认装配用：提供 `BasicLoop`。
    #[must_use]
    pub fn basic() -> Self {
        Self(Arc::new(DefaultAgentLoopFactory))
    }
}

/// 装配期读取执行循环工厂；`None` ⇒ 调用方不调 `AgentBuilder::agent_loop`，回落 `BasicLoop`。
#[must_use]
pub fn take_loop_factory(ctx: &Context) -> Option<Arc<dyn AgentLoopFactory>> {
    ctx.get::<LoopService>(AGENT_LOOP_SERVICE)
        .map(|service| Arc::clone(&service.0))
}
