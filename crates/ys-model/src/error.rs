use ys_core::{EventError, Message};

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("event sink error: {0}")]
    Sink(#[from] EventError),
    #[error("model provider error: {0}")]
    Provider(String),
    /// 流已开始后中断：可丢弃增量整次重发，故与 `Provider`（适配器已退避耗尽）分开。
    #[error("model provider error: {0}")]
    StreamInterrupted(String),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    /// 模型调用被中止：是用户意图而非故障，上层据此收 `Cancelled` 而非 `RunFailed`；`partial` 是已收到的可见文本，**不含工具调用**（残缺参数等于拿半个 payload 改状态）。
    #[error("model call cancelled")]
    Cancelled { partial: Option<Message> },
}
