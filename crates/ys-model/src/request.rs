use std::sync::Arc;

use serde::{Deserialize, Serialize};
use ys_core::{Message, ThinkingOverride};
use ys_protocol::BoundarySource;
use ys_tool::ToolSpec;

/// 进程内调用契约（非线格式）：不派生 serde，线格式在适配器的 `ChatCompletionRequest`。
#[derive(Debug, Clone, Default)]
pub struct ModelRequest {
    /// 消息历史快照；`Arc` 使重试循环每轮的 `clone()` 为 O(1)，不深拷贝整段历史。
    pub messages: Arc<Vec<Message>>,
    /// 工具 schema 表；同样用 `Arc`，避免每轮重拷固定开销（实测 10 工具 ≈ 9 KB）。
    pub tools: Arc<Vec<ToolSpec>>,
    pub system: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// 思考覆盖；`None` 与 `Some(off)` 语义不同（随既有决定 vs 确定关闭），故用 `Option`。
    pub thinking: Option<ThinkingOverride>,
    /// 轮边界控制源；`Arc` 语义使 loop 侧与 model 侧看到同一个 abort 状态。
    pub boundary: Option<Arc<dyn BoundarySource>>,
}

/// provider 的 finish_reason 归一化后的形态；归一化在适配器完成，ys-loop 不必认识方言。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FinishReason {
    /// 正常收尾
    Stop,
    /// 有工具调用
    ToolCalls,
    /// 输出预算耗尽 —— **截断**
    Length,
    ContentFilter,
    /// 未识别 / provider 未给
    Other(String),
}

impl FinishReason {
    pub fn is_truncated(&self) -> bool {
        matches!(self, Self::Length)
    }
}

impl Default for FinishReason {
    fn default() -> Self {
        Self::Other(String::new())
    }
}

/// 从 model 收到的响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelResponse {
    pub message: Message,
    pub usage: ys_core::Usage,
    #[serde(default)]
    pub finish_reason: FinishReason,
}
