//! 类型化事件总线：按**名字**绑定契约（`DispatchMode` + 负载 `TypeId`），

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use crate::context::Context;
use crate::effect::lock;
use crate::{Error, Result};

use crate::plugin::BoxFuture;

/// 分发模式（事件的模式是公开契约的一部分）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DispatchMode {
    /// 触发即忘：不等待监听器。
    Emit,
    /// 瀑布：监听器层层包装，必须调用 `next()` 委托，否则短路。
    Waterfall,
    /// 并发扇出（M3，未实现）。
    Parallel,
    /// 串行决策（M3，未实现）。
    Serial,
}

impl DispatchMode {
    /// 模式名（诊断用）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Emit => "emit",
            Self::Waterfall => "waterfall",
            Self::Parallel => "parallel",
            Self::Serial => "serial",
        }
    }
}

/// 事件契约：名字首次注册即固定模式与负载类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Contract {
    mode: DispatchMode,
    payload: TypeId,
}

impl Contract {
    fn observe<T: Send + Sync + 'static>() -> Self {
        Self {
            mode: DispatchMode::Emit,
            payload: TypeId::of::<T>(),
        }
    }

    fn waterfall<T: Send + Sync + 'static>() -> Self {
        Self {
            mode: DispatchMode::Waterfall,
            payload: TypeId::of::<T>(),
        }
    }
}

fn contract_mismatch(event: &str, actual: Contract, expected: Contract) -> Error {
    if actual.mode == expected.mode {
        Error::EventPayloadMismatch {
            event: event.to_string(),
        }
    } else {
        Error::EventModeMismatch {
            event: event.to_string(),
        }
    }
}

/// 观察型监听器（类型擦除）：负载为 `Arc<dyn Any + Send + Sync>`。
type ObserveErased = Arc<
    dyn Fn(Context, Arc<dyn Any + Send + Sync>) -> BoxFuture<'static, Result<()>> + Send + Sync,
>;

/// 瀑布型监听器（类型擦除）：值为 `Box<dyn Any + Send>`（`Send` 不含 `Sync`）。
type WaterfallErased = Arc<
    dyn Fn(
            Context,
            Box<dyn Any + Send>,
            NextErased,
        ) -> BoxFuture<'static, Result<Box<dyn Any + Send>>>
        + Send
        + Sync,
>;

enum ListenerKind {
    Observe(ObserveErased),
    Waterfall(WaterfallErased),
}

struct EventRecord {
    contract: Contract,
    hooks: Vec<(u64, ListenerKind)>,
}

impl EventRecord {
    fn as_observe(&self) -> Vec<ObserveErased> {
        self.hooks
            .iter()
            .filter_map(|(_, kind)| match kind {
                ListenerKind::Observe(f) => Some(Arc::clone(f)),
                ListenerKind::Waterfall(_) => None,
            })
            .collect()
    }

    fn as_waterfall(&self) -> Vec<WaterfallErased> {
        self.hooks
            .iter()
            .filter_map(|(_, kind)| match kind {
                ListenerKind::Waterfall(f) => Some(Arc::clone(f)),
                ListenerKind::Observe(_) => None,
            })
            .collect()
    }
}

struct BusInner {
    records: Mutex<HashMap<String, EventRecord>>,
    next_id: std::sync::atomic::AtomicU64,
}

/// 事件总线（由 `App` 持有；用户侧 API 在 [`Context`] 上）。
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<BusInner>,
}

impl std::fmt::Debug for EventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventBus").finish_non_exhaustive()
    }
}

impl EventBus {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(BusInner {
                records: Mutex::new(HashMap::new()),
                next_id: std::sync::atomic::AtomicU64::new(1),
            }),
        }
    }

    fn insert(&self, name: &str, contract: Contract, listener: ListenerKind) -> Result<u64> {
        let mut records = lock!(self.inner.records);
        let id = self
            .inner
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match records.get_mut(name) {
            Some(record) => {
                if record.contract != contract {
                    return Err(contract_mismatch(name, record.contract, contract));
                }
                record.hooks.push((id, listener));
            }
            None => {
                records.insert(
                    name.to_string(),
                    EventRecord {
                        contract,
                        hooks: vec![(id, listener)],
                    },
                );
            }
        }
        Ok(id)
    }

    /// 移除一条监听器（fiber 卸载 / `Disposer` 提前撤销时调用）。
    pub(crate) fn remove(&self, name: &str, id: u64) {
        let mut records = lock!(self.inner.records);
        if let Some(record) = records.get_mut(name) {
            record.hooks.retain(|(hook_id, _)| *hook_id != id);
        }
    }

    pub(crate) fn add_observe<T, F, Fut>(&self, name: &str, listener: F) -> Result<u64>
    where
        T: Send + Sync + 'static,
        F: Fn(Context, Arc<T>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let erased: ObserveErased = Arc::new(move |ctx, payload| {
            let Ok(typed) = Arc::downcast::<T>(payload) else {
                return Box::pin(async {
                    Err(Error::EventPayloadMismatch {
                        event: "<observe>".into(),
                    })
                });
            };
            Box::pin(listener(ctx, typed))
        });
        self.insert(
            name,
            Contract::observe::<T>(),
            ListenerKind::Observe(erased),
        )
    }

    pub(crate) fn add_waterfall<T, F, Fut>(&self, name: &str, listener: F) -> Result<u64>
    where
        T: Send + Sync + 'static,
        F: Fn(Context, T, Next<T>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let erased: WaterfallErased = Arc::new(move |ctx, value, next_erased| {
            let Ok(typed) = value.downcast::<T>().map(|boxed| *boxed) else {
                return Box::pin(async {
                    Err(Error::EventPayloadMismatch {
                        event: "<waterfall>".into(),
                    })
                });
            };
            let next = Next::from_erased(&ctx, next_erased);
            let fut = listener(ctx, typed, next);
            Box::pin(async move {
                let out = fut.await?;
                Ok(Box::new(out) as Box<dyn Any + Send>)
            })
        });
        self.insert(
            name,
            Contract::waterfall::<T>(),
            ListenerKind::Waterfall(erased),
        )
    }

    /// 分发观察型事件（触发即忘，不等待监听器）。
    pub(crate) fn emit<T: Send + Sync + 'static>(
        &self,
        ctx: &Context,
        name: &str,
        payload: T,
    ) -> Result<()> {
        let listeners = {
            let records = lock!(self.inner.records);
            match records.get(name) {
                Some(record) => {
                    if record.contract != Contract::observe::<T>() {
                        return Err(contract_mismatch(
                            name,
                            record.contract,
                            Contract::observe::<T>(),
                        ));
                    }
                    record.as_observe()
                }
                None => Vec::new(),
            }
        };
        if listeners.is_empty() {
            return Ok(());
        }
        let payload: Arc<dyn Any + Send + Sync> = Arc::new(payload);
        for listener in listeners {
            let payload = Arc::clone(&payload);
            let ctx = ctx.clone();
            tokio::spawn(async move {
                let _ = listener(ctx, payload).await;
            });
        }
        Ok(())
    }

    /// 分发瀑布事件：返回链条最终值。
    pub(crate) async fn waterfall<T: Send + Sync + 'static>(
        &self,
        ctx: &Context,
        name: &str,
        value: T,
    ) -> Result<T> {
        let chain = {
            let records = lock!(self.inner.records);
            match records.get(name) {
                Some(record) => {
                    if record.contract != Contract::waterfall::<T>() {
                        return Err(contract_mismatch(
                            name,
                            record.contract,
                            Contract::waterfall::<T>(),
                        ));
                    }
                    record.as_waterfall()
                }
                None => Vec::new(),
            }
        };
        let next = Next {
            ctx: ctx.clone(),
            cursor: Cursor {
                chain: Arc::new(chain),
                idx: 0,
            },
            _marker: PhantomData,
        };
        next.call(value).await
    }
}

/// 瀑布链游标：分发开始时的监听器快照 + 当前下标。
struct Cursor {
    chain: Arc<Vec<WaterfallErased>>,
    idx: usize,
}

impl Cursor {
    fn next(&self) -> Self {
        Self {
            chain: Arc::clone(&self.chain),
            idx: self.idx + 1,
        }
    }
}

/// 类型擦除的续体（具体结构体而非 boxed 闭包，避免每层一次堆分配）。
pub(crate) struct NextErased {
    ctx: Context,
    cursor: Cursor,
}

impl NextErased {
    async fn call(self, value: Box<dyn Any + Send>) -> Result<Box<dyn Any + Send>> {
        let Some(listener) = self.cursor.chain.get(self.cursor.idx).cloned() else {
            return Ok(value);
        };
        let next = Self {
            ctx: self.ctx.clone(),
            cursor: self.cursor.next(),
        };
        listener(self.ctx, value, next).await
    }
}

/// 瀑布事件的续体（`next`）。
pub struct Next<T> {
    ctx: Context,
    cursor: Cursor,
    _marker: PhantomData<fn() -> T>,
}

impl<T: Send + Sync + 'static> Next<T> {
    fn from_erased(ctx: &Context, erased: NextErased) -> Self {
        Self {
            ctx: ctx.clone(),
            cursor: erased.cursor,
            _marker: PhantomData,
        }
    }

    /// 把值委托给下游监听器，返回链条最终值。
    pub async fn call(self, value: T) -> Result<T> {
        let erased = NextErased {
            ctx: self.ctx,
            cursor: self.cursor,
        };
        let boxed = erased.call(Box::new(value)).await?;
        boxed
            .downcast::<T>()
            .map(|value| *value)
            .map_err(|_| Error::PluginFailed {
                plugin: "waterfall".into(),
                source: "chain value type drift".into(),
            })
    }
}
