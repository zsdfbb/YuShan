//! 当前会话 id 的进程级共享槽。

use std::sync::{Arc, RwLock};

/// 当前会话 id 的**共享槽**。
///
/// 工具表是**建表期产物**（进程级冻结）⇒ 会话 id 不能冻在工具里：
/// `/new`、`/resume` 之后当前会话会变 ⇒ 只能运行时读这个槽。
/// 槽是**进程级**的（`Arc` 共享）⇒ 一次切换对所有持有者同时可见。
#[derive(Clone, Debug)]
pub struct SessionSlot {
    inner: Arc<RwLock<String>>,
}

impl SessionSlot {
    /// 构造槽 —— 初值即当前会话 id。
    pub fn new(session: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(session.into())),
        }
    }

    /// 当前会话 id。
    pub fn get(&self) -> String {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 切换当前会话 —— `/new`、`/resume` 之后由 app 层调用。
    pub fn set(&self, session: impl Into<String>) {
        *self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = session.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_slot_switch_visible_to_clones() {
        let slot = SessionSlot::new("session-a");
        let clone = slot.clone();
        assert_eq!(clone.get(), "session-a");
        slot.set("session-b");
        assert_eq!(clone.get(), "session-b", "克隆共享同一槽 ⇒ 切换立即可见");
    }
}
