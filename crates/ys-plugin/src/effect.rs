//! 可逆副作用与一次性清理句柄。

use std::sync::{Arc, Mutex};

use crate::{Context, Result};

/// 单次清理动作的底层闭包（同步）。
pub type Cleanup = Box<dyn FnOnce() + Send + 'static>;

/// 一次性清理槽：`take()` 保证清理只跑一次。
pub(crate) type CleanupSlot = Arc<Mutex<Option<Cleanup>>>;

macro_rules! lock {
    ($m:expr) => {
        $m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    };
}
pub(crate) use lock;

/// 注册副作用时返回的清理句柄。
pub struct Disposer {
    label: String,
    slot: CleanupSlot,
}

impl std::fmt::Debug for Disposer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Disposer")
            .field("label", &self.label)
            .finish()
    }
}

impl Disposer {
    /// 由框架内部创建（用户侧应通过 [`Context::effect`] 获得）。
    pub(crate) fn new(label: impl Into<String>, slot: CleanupSlot) -> Self {
        Self {
            label: label.into(),
            slot,
        }
    }

    /// 把清理闭包装入新槽，返回（fiber 侧槽，用户侧句柄）。
    pub(crate) fn from_cleanup(
        label: impl Into<String>,
        cleanup: Option<Cleanup>,
    ) -> (CleanupSlot, Self) {
        let slot: CleanupSlot = Arc::new(Mutex::new(cleanup));
        let disposer = Self::new(label, Arc::clone(&slot));
        (slot, disposer)
    }

    /// 副作用的诊断标签。
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// 立即执行清理；重复执行是空操作。
    pub fn dispose(self) {
        if let Some(cleanup) = self.take() {
            cleanup();
        }
    }

    fn take(&self) -> Option<Cleanup> {
        lock!(self.slot).take()
    }
}

/// 运行一条清理，隔离 panic（单个副作用清理 panic 不阻断其余清理）。
pub(crate) fn run_cleanup_isolated(cleanup: Cleanup) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cleanup));
}

/// 取出一条槽位里的清理并执行；已被消费则返回 `false`。
pub(crate) fn drain_slot(slot: &CleanupSlot) -> bool {
    let taken = lock!(slot).take();
    match taken {
        Some(cleanup) => {
            run_cleanup_isolated(cleanup);
            true
        }
        None => false,
    }
}

impl Context {
    /// 注册一条可逆副作用：返回的 [`Disposer`] 提前 `dispose` 即撤销，
    pub fn effect(&self, label: impl Into<String>, cleanup: Option<Cleanup>) -> Result<Disposer> {
        let fiber = self.fiber()?;
        fiber.register_effect(label.into(), cleanup)
    }
}
