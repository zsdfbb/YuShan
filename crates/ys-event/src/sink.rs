use std::future::Future;
use std::pin::Pin;

use super::AgentEvent;
use ys_core::EventError;

/// 基于 push 的 event sink，提供同步 / 异步双路径投递（同步快路径保住 `ModelEventSink` 的最小 ABI 面）。
pub trait EventSink: Send {
    /// 快速路径：同步尝试投递，**不阻塞、不丢事件**；`Err(event)` 仅表示「消费者已消失」，信道满时实现**必须内部缓冲**。
    fn try_emit(&mut self, event: AgentEvent) -> Result<(), AgentEvent>;

    /// 慢速路径：异步投递（背压点）；`Err` 也是「消费者已消失 / 不可恢复的投递失败」，而非瞬时背压。
    fn emit<'a>(
        &'a mut self,
        event: AgentEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), EventError>> + Send + 'a>>;

    /// 回合边界告知（默认 no-op）。由 `Agent::run` 在每个回合开始时调用。
    fn begin_turn(&mut self, _turn: u32) {}
}

/// 循环内唯一出口：**总是**走异步慢路径（先试同步快路径会把终局事件滞留在 overflow、背压失效）。
#[inline]
pub async fn emit(sink: &mut dyn EventSink, event: AgentEvent) -> Result<(), EventError> {
    sink.emit(event).await
}
