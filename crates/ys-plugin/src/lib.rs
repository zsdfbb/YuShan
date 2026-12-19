//! ys-plugin: 最小 cordis 插件内核（M1）

mod context;
mod effect;
mod events;
mod fiber;
mod plugin;

pub use context::{App, Context};
pub use effect::{Cleanup, Disposer};
pub use events::{DispatchMode, EventBus, Next};
pub use fiber::{Fiber, FiberState};
pub use plugin::{BoxFuture, FnPlugin, Inject, Plugin, Service, fn_plugin, service_plugin};

use thiserror::Error;

/// 内核错误层。
#[derive(Debug, Error)]
pub enum Error {
    /// 服务未被提供，或提供方尚未 `Active`。
    #[error("service {0:?} is not available")]
    Missing(String),
    /// 服务存在但类型不符。
    #[error("service {name:?} has type {actual}, expected {expected}")]
    TypeMismatch {
        /// 服务名。
        name: String,
        /// 注册时的类型名。
        actual: &'static str,
        /// 请求的类型名。
        expected: &'static str,
    },
    /// 同名服务已被占用。
    #[error("service {name:?} is already provided by {owner:?}")]
    Duplicate {
        /// 服务名。
        name: String,
        /// 现有提供方展示名。
        owner: String,
    },
    /// 同名事件的负载类型不同。
    #[error("event {event:?} payload type mismatch")]
    EventPayloadMismatch {
        /// 事件名。
        event: String,
    },
    /// 同名事件的模式不同（emit vs waterfall）。
    #[error("event {event:?} mode mismatch")]
    EventModeMismatch {
        /// 事件名。
        event: String,
    },
    /// 当前上下文所属 fiber 已失活。
    #[error("inactive context")]
    InactiveContext,
    /// 插件 `apply` 失败，或生命周期任务 panic。
    #[error("plugin {plugin:?} failed: {source}")]
    PluginFailed {
        /// 插件展示名。
        plugin: String,
        /// 失败来源。
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

/// 内核结果别名。
pub type Result<T> = std::result::Result<T, Error>;
