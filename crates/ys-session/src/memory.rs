use std::sync::Arc;

use ys_core::Message;

use super::{Session, SessionError};

/// 内存版 session：消息存为 `Arc<Vec<Message>>`，写路径走 `Arc::make_mut`（无外部持有时原地改）。
pub struct MemorySession {
    messages: Arc<Vec<Message>>,
}

impl MemorySession {
    pub fn new() -> Self {
        Self {
            messages: Arc::new(Vec::new()),
        }
    }
}

impl Default for MemorySession {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Session for MemorySession {
    fn messages(&self) -> &[Message] {
        &self.messages
    }

    fn shared_messages(&self) -> Arc<Vec<Message>> {
        Arc::clone(&self.messages)
    }

    async fn append(&mut self, message: Message) -> Result<(), SessionError> {
        Arc::make_mut(&mut self.messages).push(message);
        Ok(())
    }

    async fn clear(&mut self) -> Result<(), SessionError> {
        Arc::make_mut(&mut self.messages).clear();
        Ok(())
    }
}
