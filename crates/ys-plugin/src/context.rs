//! 上下文与服务容器：`App`（共享运行时）、`Context`（服务容器句柄）、

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::effect::Disposer;
pub(crate) use crate::effect::lock;
use crate::events::EventBus;
use crate::fiber::{Fiber, FiberInner, FiberState};
use crate::plugin::Plugin;
use crate::{Error, Result};

/// 作用域键（本次恒 [`ROOT_SCOPE`]；M3 的 `isolate` 在此生效）。
pub(crate) type ScopeKey = u32;

/// 根作用域。
pub(crate) const ROOT_SCOPE: ScopeKey = 0;

/// 存储的服务实例：`Arc<dyn Any + Send + Sync>` + 注册类型名（诊断用）。
pub(crate) type AnyService = Arc<dyn Any + Send + Sync>;

/// 服务表条目。
pub(crate) struct ServiceEntry {
    pub(crate) value: AnyService,
    pub(crate) type_name: &'static str,
    pub(crate) provider: Weak<FiberInner>,
}

/// 共享运行时：全树唯一。
pub(crate) struct AppInner {
    /// 服务表：`(作用域键, 名字)` → 条目。
    pub(crate) services: Mutex<HashMap<(ScopeKey, String), ServiceEntry>>,
    /// 存活 fiber 表：uid → Weak（`App::root_fiber` 是根的唯一强锚点）。
    pub(crate) fibers: Mutex<HashMap<u64, Weak<FiberInner>>>,
    /// 事件总线。
    pub(crate) bus: EventBus,
    /// 下一个 fiber uid。
    pub(crate) next_uid: AtomicU64,
    /// 在途销毁任务（`shutdown` 等待）。
    pub(crate) pending_disposals: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// 应用：插件内核的根句柄。
pub struct App {
    pub(crate) inner: Arc<AppInner>,
    pub(crate) root_fiber: Arc<FiberInner>,
}

impl App {
    /// 创建应用：空服务表、空 fiber 表、**根 fiber（uid 0，`Active`）**与根上下文。
    pub fn new() -> Result<Self> {
        let inner = Arc::new(AppInner {
            services: Mutex::new(HashMap::new()),
            fibers: Mutex::new(HashMap::new()),
            bus: EventBus::new(),
            next_uid: AtomicU64::new(1),
            pending_disposals: Mutex::new(Vec::new()),
        });
        let root_ctx = Context::bare(Arc::clone(&inner));
        let root_fiber = FiberInner::root(Arc::downgrade(&inner));
        root_ctx.bind_fiber(Arc::downgrade(&root_fiber));
        root_fiber.set_ctx(root_ctx);
        {
            let mut fibers = lock!(inner.fibers);
            fibers.insert(0, Arc::downgrade(&root_fiber));
        }
        Ok(Self { inner, root_fiber })
    }

    /// 根上下文。
    #[must_use]
    pub fn root(&self) -> Context {
        self.root_fiber.ctx()
    }

    /// 根 fiber 句柄。
    #[must_use]
    pub fn root_fiber(&self) -> Fiber {
        Fiber(Arc::clone(&self.root_fiber))
    }

    /// 全部存活 fiber 的 `(名字, 状态)` 快照（诊断）。
    #[must_use]
    pub fn fiber_states(&self) -> Vec<(String, FiberState)> {
        self.inner
            .fiber_snapshot()
            .into_iter()
            .map(|fiber| (fiber.display_name().to_string(), fiber.state()))
            .collect()
    }

    /// 全部插件展示名（诊断）。
    #[must_use]
    pub fn plugin_names(&self) -> Vec<String> {
        self.inner
            .fiber_snapshot()
            .into_iter()
            .map(|fiber| fiber.display_name().to_string())
            .collect()
    }

    /// 优雅停机：销毁根 fiber 并等待全部销毁任务收尾。
    pub async fn shutdown(&self) {
        self.root_fiber.begin_dispose();
        loop {
            let tasks: Vec<tokio::task::JoinHandle<()>> = {
                let mut pending = lock!(self.inner.pending_disposals);
                std::mem::take(&mut *pending)
            };
            if tasks.is_empty() {
                break;
            }
            for task in tasks {
                let _ = task.await;
            }
        }
    }
}

/// 上下文：服务容器的克隆句柄，代表某个 fiber 的视角。
#[derive(Clone)]
pub struct Context {
    pub(crate) inner: Arc<ContextInner>,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = self.inner.fiber.get().and_then(Weak::upgrade).map_or_else(
            || "<unbound>".to_string(),
            |fiber| fiber.display_name().to_string(),
        );
        write!(f, "Context <{name}>")
    }
}

pub(crate) struct ContextInner {
    pub(crate) app: Arc<AppInner>,
    pub(crate) fiber: OnceLock<Weak<FiberInner>>,
}

impl Context {
    /// 构造尚未绑定 fiber 的裸上下文（仅 `App::new` 使用）。
    pub(crate) fn bare(app: Arc<AppInner>) -> Self {
        Self {
            inner: Arc::new(ContextInner {
                app,
                fiber: OnceLock::new(),
            }),
        }
    }

    /// 绑定 fiber（仅根上下文在构造后补写）。
    pub(crate) fn bind_fiber(&self, fiber: Weak<FiberInner>) {
        let _ = self.inner.fiber.set(fiber);
    }

    /// 在父上下文之上派生 fiber 上下文（挂载插件时框架调用）。
    pub(crate) fn for_fiber(parent: &Context, fiber: &Arc<FiberInner>) -> Self {
        Self {
            inner: Arc::new(ContextInner {
                app: Arc::clone(&parent.inner.app),
                fiber: OnceLock::from(Arc::downgrade(fiber)),
            }),
        }
    }

    pub(crate) fn app(&self) -> &Arc<AppInner> {
        &self.inner.app
    }

    /// 当前上下文归属的 fiber 句柄；已释放时返回 [`Error::InactiveContext`]。
    pub fn fiber(&self) -> Result<Fiber> {
        self.inner
            .fiber
            .get()
            .and_then(Weak::upgrade)
            .map(Fiber)
            .ok_or(Error::InactiveContext)
    }

    // —— 服务容器 ——

    /// 提供具名服务：插表 + 把清理压到调用方 fiber 的效果栈 + 唤醒下游。
    pub fn provide<T: Send + Sync + 'static>(&self, name: &str, value: T) -> Result<Disposer> {
        self.provide_arc(name, Arc::new(value))
    }

    /// [`Self::provide`] 的共享引用版本。
    pub fn provide_arc<T: Send + Sync + 'static>(
        &self,
        name: &str,
        value: Arc<T>,
    ) -> Result<Disposer> {
        let fiber = self.fiber()?;
        fiber.0.assert_active()?;
        let type_name = std::any::type_name::<T>();
        let app = Arc::clone(self.app());
        // 查重 + 插入在锁内一次完成；锁在唤醒之前释放（锁序硬规则）。
        {
            let mut services = lock!(app.services);
            let key = (ROOT_SCOPE, name.to_string());
            if let Some(existing) = services.get(&key) {
                let owner = existing.provider.upgrade().map_or_else(
                    || "<gone>".to_string(),
                    |fiber| fiber.display_name().to_string(),
                );
                return Err(Error::Duplicate {
                    name: name.to_string(),
                    owner,
                });
            }
            services.insert(
                key,
                ServiceEntry {
                    value: value as AnyService,
                    type_name,
                    provider: Arc::downgrade(&fiber.0),
                },
            );
        }
        // 撤销动作：删表 → 唤醒下游（可能在等的 fiber 因此失效或就绪）。
        let app_for_cleanup = Arc::clone(&app);
        let key_name = name.to_string();
        let cleanup = move || {
            {
                let mut services = lock!(app_for_cleanup.services);
                services.remove(&(ROOT_SCOPE, key_name));
            }
            app_for_cleanup.wake_all();
        };
        let label = format!("ctx.provide({name:?})");
        let disposer = match fiber.register_effect(label, Some(Box::new(cleanup))) {
            Ok(disposer) => disposer,
            Err(error) => {
                // 副作用登记失败（fiber 在间隙被销毁）：仅当表项仍属于本 fiber 时回滚。
                let me = Arc::downgrade(&fiber.0);
                let mut services = lock!(app.services);
                let key = (ROOT_SCOPE, name.to_string());
                let mine = services
                    .get(&key)
                    .is_some_and(|entry| Weak::ptr_eq(&entry.provider, &me));
                if mine {
                    services.remove(&key);
                }
                return Err(error);
            }
        };
        // 锁外唤醒：新服务可能使等待者就绪（Loading 期间提供时下游会等到
        app.wake_all();
        Ok(disposer)
    }

    /// 按名读取服务；只返回**提供方 `Active`** 的服务，类型不符或未提供返回 `None`。
    #[must_use]
    pub fn get<T: Send + Sync + 'static>(&self, name: &str) -> Option<Arc<T>> {
        let (value, _type_name) = self.resolve_service_typed(name).ok()?;
        value.downcast::<T>().ok()
    }

    /// 按名读取服务，类型不符或未提供时给出精确错误。
    pub fn expect<T: Send + Sync + 'static>(&self, name: &str) -> Result<Arc<T>> {
        let (value, type_name) = self.resolve_service_typed(name)?;
        value.downcast::<T>().map_err(|_| Error::TypeMismatch {
            name: name.to_string(),
            actual: type_name,
            expected: std::any::type_name::<T>(),
        })
    }

    /// 裸解析：只有提供方 `Active` 时可见。
    fn resolve_service_typed(&self, name: &str) -> Result<(AnyService, &'static str)> {
        let services = lock!(self.app().services);
        let key = (ROOT_SCOPE, name.to_string());
        let entry = services
            .get(&key)
            .ok_or_else(|| Error::Missing(name.to_string()))?;
        let active = entry
            .provider
            .upgrade()
            .is_some_and(|fiber| fiber.state() == FiberState::Active);
        if !active {
            return Err(Error::Missing(name.to_string()));
        }
        Ok((Arc::clone(&entry.value), entry.type_name))
    }

    // —— 插件挂载 ——

    /// 挂载一个插件（按值传入，配置在构造期捕获），返回其 fiber 句柄。
    pub fn plugin<P: Plugin>(&self, plugin: P) -> Result<Fiber> {
        self.plugin_dyn(&(Arc::new(plugin) as Arc<dyn Plugin>))
    }

    /// [`Self::plugin`] 的已装箱版本。
    pub fn plugin_dyn(&self, plugin: &Arc<dyn Plugin>) -> Result<Fiber> {
        let parent = self.fiber()?;
        parent.0.assert_active()?;
        let app = Arc::clone(self.app());
        let uid = app.next_uid.fetch_add(1, Ordering::Relaxed);
        let inject = plugin.inject().names().to_vec();
        let fiber_inner = FiberInner::plugin_fiber(
            Arc::downgrade(&app),
            Arc::clone(plugin),
            plugin.name().to_string(),
            inject,
            uid,
        );
        let fiber_ctx = Context::for_fiber(self, &fiber_inner);
        fiber_inner.set_ctx(fiber_ctx);
        {
            let mut fibers = lock!(app.fibers);
            fibers.insert(uid, Arc::downgrade(&fiber_inner));
        }
        // 子 fiber 的销毁登记为父 fiber 的副作用：父卸载时子一并卸载。
        let child = Fiber(Arc::clone(&fiber_inner));
        let label = format!("ctx.plugin({:?})", plugin.name());
        if let Err(error) = parent.register_effect(label, Some(Box::new(move || child.dispose()))) {
            // 父 fiber 已失活：把刚建的子 fiber 直接销毁，不留孤儿。
            fiber_inner.begin_dispose();
            return Err(error);
        }
        let fiber = Fiber(fiber_inner);
        fiber.refresh();
        Ok(fiber)
    }

    // —— 事件与副作用（转发到 EventBus / fiber）——

    /// 注册观察型监听器（`emit` 侧）：触发即忘，不等待。
    pub fn on<T, F, Fut>(&self, name: &str, listener: F) -> Result<Disposer>
    where
        T: Send + Sync + 'static,
        F: Fn(Context, Arc<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        let fiber = self.fiber()?;
        fiber.0.assert_active()?;
        let bus = self.app().bus.clone();
        let id = bus.add_observe::<T, F, Fut>(name, listener)?;
        self.wrap_listener(&fiber, format!("ctx.on({name:?})"), name, id, &bus)
    }

    /// 注册瀑布型监听器（`waterfall` 侧）：改写值后必须 `next.call(value)`
    pub fn on_waterfall<T, F, Fut>(&self, name: &str, listener: F) -> Result<Disposer>
    where
        T: Send + Sync + 'static,
        F: Fn(Context, T, crate::events::Next<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        let fiber = self.fiber()?;
        fiber.0.assert_active()?;
        let bus = self.app().bus.clone();
        let id = bus.add_waterfall::<T, F, Fut>(name, listener)?;
        self.wrap_listener(
            &fiber,
            format!("ctx.on_waterfall({name:?})"),
            name,
            id,
            &bus,
        )
    }

    /// 分发观察型事件（触发即忘，不等待监听器）。
    pub fn emit<T: Send + Sync + 'static>(&self, name: &str, payload: T) -> Result<()> {
        self.app().bus.emit(self, name, payload)
    }

    /// 分发瀑布事件：返回链条最终值（空链原样返回 `value`）。
    pub async fn waterfall<T: Send + Sync + 'static>(&self, name: &str, value: T) -> Result<T> {
        self.app().bus.waterfall(self, name, value).await
    }

    /// 把「从总线摘掉监听器」包成副作用并返回 `Disposer`。
    fn wrap_listener(
        &self,
        fiber: &Fiber,
        label: String,
        name: &str,
        id: u64,
        bus: &EventBus,
    ) -> Result<Disposer> {
        let bus = bus.clone();
        let name = name.to_string();
        fiber.register_effect(label, Some(Box::new(move || bus.remove(&name, id))))
    }
}
