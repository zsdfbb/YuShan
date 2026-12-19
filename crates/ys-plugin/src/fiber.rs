//! Fiber：插件的运行实例与六态生命周期状态机。

use std::sync::{Arc, Mutex, OnceLock, Weak};

use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::context::{AppInner, Context, lock};
use crate::effect::{CleanupSlot, Disposer, drain_slot};
use crate::plugin::Plugin;
use crate::{Error, Result};

/// fiber 生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FiberState {
    /// 等待注入的服务就绪。
    Pending,
    /// 插件 `apply` 正在运行。
    Loading,
    /// 已加载且其提供的服务可见。
    Active,
    /// `apply` 失败（副作用已撤销；依赖再次变化时可被重新拉起）。
    Failed,
    /// 副作用正在逆序执行。
    Unloading,
    /// 已被移除，终态。
    Disposed,
}

impl FiberState {
    /// 状态名（诊断用）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Loading => "loading",
            Self::Active => "active",
            Self::Failed => "failed",
            Self::Unloading => "unloading",
            Self::Disposed => "disposed",
        }
    }
}

/// 上下文槽：fiber 与 `Context` 互相引用，构造后由框架立即写入。
#[derive(Default)]
pub(crate) struct OnceLockContext(OnceLock<Context>);

pub(crate) struct FiberInner {
    app: Weak<AppInner>,
    plugin: Option<Arc<dyn Plugin>>,
    name: String,
    inject: Vec<Arc<str>>,
    ctx: OnceLockContext,
    uid: Mutex<Option<u64>>,
    state: Mutex<FiberState>,
    /// 副作用槽按注册顺序排列；卸载时逆序 drain。
    disposables: Mutex<Vec<(String, CleanupSlot)>>,
    error: Mutex<Option<String>>,
    inertia: Mutex<Inertia>,
    /// 生命周期转换完成计数（每次 run 收尾 +1）；广播等待者用。
    done_tx: watch::Sender<u64>,
    is_root: bool,
}

/// 在途转换槽：`busy` 互斥 + 持有任务句柄（仅框架自己持有，等待者不抢）。
struct Inertia {
    busy: bool,
    handle: Option<JoinHandle<()>>,
}

impl FiberInner {
    pub(crate) fn root(app: Weak<AppInner>) -> Arc<Self> {
        Arc::new(Self {
            app,
            plugin: None,
            name: "root".into(),
            inject: Vec::new(),
            ctx: OnceLockContext::default(),
            uid: Mutex::new(Some(0)),
            state: Mutex::new(FiberState::Active),
            disposables: Mutex::new(Vec::new()),
            error: Mutex::new(None),
            inertia: Mutex::new(Inertia {
                busy: false,
                handle: None,
            }),
            done_tx: watch::channel(0u64).0,
            is_root: true,
        })
    }

    pub(crate) fn plugin_fiber(
        app: Weak<AppInner>,
        plugin: Arc<dyn Plugin>,
        name: String,
        inject: Vec<Arc<str>>,
        uid: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            app,
            plugin: Some(plugin),
            name,
            inject,
            ctx: OnceLockContext::default(),
            uid: Mutex::new(Some(uid)),
            state: Mutex::new(FiberState::Pending),
            disposables: Mutex::new(Vec::new()),
            error: Mutex::new(None),
            inertia: Mutex::new(Inertia {
                busy: false,
                handle: None,
            }),
            done_tx: watch::channel(0u64).0,
            is_root: false,
        })
    }

    pub(crate) fn ctx(&self) -> Context {
        self.ctx.0.get().expect("fiber ctx 构造后立即写入").clone()
    }

    pub(crate) fn set_ctx(&self, ctx: Context) {
        let _ = self.ctx.0.set(ctx);
    }

    pub(crate) fn display_name(&self) -> &str {
        &self.name
    }

    pub(crate) fn uid(&self) -> Option<u64> {
        *lock!(self.uid)
    }

    pub(crate) fn state(&self) -> FiberState {
        *lock!(self.state)
    }

    fn app(&self) -> Option<Arc<AppInner>> {
        self.app.upgrade()
    }

    /// 是否允许注册新副作用（`Unloading`/`Disposed` 或 uid 已清不允许）。
    pub(crate) fn assert_active(&self) -> Result<()> {
        let state = self.state();
        match (self.uid().is_some(), state) {
            (true, FiberState::Unloading | FiberState::Disposed) | (false, _) => {
                Err(Error::InactiveContext)
            }
            (true, _) => Ok(()),
        }
    }

    /// 依赖是否全部就绪：每个 `inject` 名在表内、提供方 `Active`。
    fn deps_satisfied(&self) -> bool {
        if self.inject.is_empty() {
            return true;
        }
        let Some(app) = self.app() else {
            return false;
        };
        let services = lock!(app.services);
        self.inject.iter().all(|name| {
            services
                .get(&(crate::context::ROOT_SCOPE, name.to_string()))
                .and_then(|entry| entry.provider.upgrade())
                .is_some_and(|provider| provider.state() == FiberState::Active)
        })
    }

    /// 依赖变化后重估：需要转换且当前空闲时驱动一次。
    pub(crate) fn refresh(self: &Arc<Self>) {
        if self.is_root {
            return;
        }
        let mut inertia = lock!(self.inertia);
        if inertia.busy {
            return;
        }
        let satisfied = self.deps_satisfied();
        let state = self.state();
        let needs = match state {
            FiberState::Pending | FiberState::Failed => satisfied,
            FiberState::Active => !satisfied,
            _ => false,
        };
        if needs {
            let fiber = Arc::clone(self);
            let inner = tokio::spawn(Self::run(Arc::clone(&fiber)));
            let task = tokio::spawn(async move {
                if let Err(join) = inner.await {
                    *lock!(fiber.error) = Some(format!("lifecycle task panic: {join}"));
                }
                fiber.mark_idle();
            });
            inertia.busy = true;
            inertia.handle = Some(task);
        }
    }

    /// 本轮转换收尾：置空闲并广播完成（等待者据此醒来）。
    fn mark_idle(&self) {
        {
            let mut inertia = lock!(self.inertia);
            inertia.busy = false;
            inertia.handle.take();
        }
        self.done_tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// 等到没有在途转换（可多个等待者并发等待；不等待自身销毁）。
    pub(crate) async fn wait_idle(&self) {
        let mut rx = self.done_tx.subscribe();
        loop {
            if !lock!(self.inertia).busy {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// 外部等待：无在途转换，且若已开始销毁则等到 `Disposed`。
    pub(crate) async fn wait_settled(&self) {
        let mut rx = self.done_tx.subscribe();
        loop {
            let settled = {
                let busy = lock!(self.inertia).busy;
                let disposing = self.uid().is_none() && self.state() != FiberState::Disposed;
                !busy && !disposing
            };
            if settled {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// 生命周期转换主循环：反复「重估 → 加载/卸载」，直到状态稳定。
    async fn run(self: Arc<Self>) {
        loop {
            let satisfied = self.deps_satisfied();
            let state = self.state();
            match state {
                FiberState::Pending | FiberState::Failed if satisfied => {
                    self.set_state(FiberState::Loading);
                    match self.apply_plugin().await {
                        Ok(()) => {
                            lock!(self.error).take();
                            self.set_state(FiberState::Active);
                            self.wake_all_peers();
                        }
                        Err(error) => {
                            *lock!(self.error) = Some(error.to_string());
                            // 失败即清理：不残留半注册的副作用与服务。
                            self.set_state(FiberState::Unloading);
                            self.teardown_effects();
                            self.set_state(FiberState::Failed);
                            break;
                        }
                    }
                }
                FiberState::Active if !satisfied => {
                    self.set_state(FiberState::Unloading);
                    self.teardown_effects();
                    self.set_state(FiberState::Pending);
                }
                _ => break,
            }
        }
    }

    async fn apply_plugin(&self) -> Result<()> {
        let Some(plugin) = self.plugin.as_ref() else {
            return Ok(());
        };
        plugin.apply(self.ctx()).await
    }

    fn wake_all_peers(self: &Arc<Self>) {
        if let Some(app) = self.app() {
            app.wake_all();
        }
    }

    /// 置状态（M1 不发 `internal/status` 事件 —— 那是 M3）。
    fn set_state(&self, next: FiberState) {
        let mut state = lock!(self.state);
        *state = next;
    }

    /// 逆序执行全部副作用清理（单个清理 panic 不阻断其余）。
    fn teardown_effects(self: &Arc<Self>) {
        let drained: Vec<(String, CleanupSlot)> = {
            let mut slots = lock!(self.disposables);
            std::mem::take(&mut *slots)
        };
        for (_label, slot) in drained.into_iter().rev() {
            let _ = drain_slot(&slot);
        }
    }

    /// 开始销毁：标记终态、摘出注册表，并调度最终清理任务。
    pub(crate) fn begin_dispose(self: &Arc<Self>) {
        let Some(uid) = lock!(self.uid).take() else {
            return;
        };
        let Some(app) = self.app() else {
            self.set_state(FiberState::Disposed);
            return;
        };
        app.unmount_fiber_uid(uid);
        let fiber = Arc::clone(self);
        let task = tokio::spawn(async move {
            fiber.dispose_all().await;
        });
        app.push_pending_disposal(task);
    }

    /// 等待在途转换收尾后执行最终清理。
    async fn dispose_all(self: Arc<Self>) {
        self.wait_idle().await;
        self.set_state(FiberState::Unloading);
        self.teardown_effects();
        self.set_state(FiberState::Disposed);
        self.done_tx.send_modify(|n| *n = n.wrapping_add(1));
        if let Some(app) = self.app() {
            app.wake_all();
        }
    }
}

/// 公开句柄（`ctx.plugin()` 的返回值）。
#[derive(Clone)]
pub struct Fiber(pub(crate) Arc<FiberInner>);

impl std::fmt::Debug for Fiber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fiber")
            .field("uid", &self.uid())
            .field("name", &self.name())
            .field("state", &self.state())
            .finish()
    }
}

impl Fiber {
    /// 唯一 id（销毁后为 `None`；根为 `Some(0)`）。
    #[must_use]
    pub fn uid(&self) -> Option<u64> {
        self.0.uid()
    }

    /// 展示名（插件名，根为 `"root"`）。
    #[must_use]
    pub fn name(&self) -> String {
        self.0.name.clone()
    }

    /// 当前生命周期状态。
    #[must_use]
    pub fn state(&self) -> FiberState {
        self.0.state()
    }

    /// 最近一次启动失败的展示信息。
    #[must_use]
    pub fn error(&self) -> Option<String> {
        lock!(self.0.error).clone()
    }

    /// 已注册副作用的诊断标签（按注册顺序）。
    #[must_use]
    pub fn effects(&self) -> Vec<String> {
        lock!(self.0.disposables)
            .iter()
            .map(|(label, _)| label.clone())
            .collect()
    }

    /// 等待当前生命周期工作收尾，并重抛启动错误；多个等待者可并发 `ready()`（广播等待）。
    pub async fn ready(&self) -> Result<Fiber> {
        self.0.wait_settled().await;
        if let Some(message) = self.error() {
            return Err(Error::PluginFailed {
                plugin: self.0.name.clone(),
                source: message.into(),
            });
        }
        Ok(self.clone())
    }

    /// 卸载本 fiber 并从注册表移除；重复调用是空操作。
    pub fn dispose(&self) {
        self.0.begin_dispose();
    }

    /// 尚未就绪的依赖服务名。
    #[must_use]
    pub fn missing_dependencies(&self) -> Vec<String> {
        let Some(app) = self.0.app() else {
            return Vec::new();
        };
        let services = lock!(app.services);
        self.0
            .inject
            .iter()
            .filter(|name| {
                !services
                    .get(&(crate::context::ROOT_SCOPE, name.to_string()))
                    .and_then(|entry| entry.provider.upgrade())
                    .is_some_and(|provider| provider.state() == FiberState::Active)
            })
            .map(|name| name.to_string())
            .collect()
    }

    pub(crate) fn register_effect(
        &self,
        label: String,
        cleanup: Option<crate::effect::Cleanup>,
    ) -> Result<Disposer> {
        let (slot, disposer) = Disposer::from_cleanup(label.clone(), cleanup);
        self.push_slot(label, slot)?;
        Ok(disposer)
    }

    pub(crate) fn push_slot(&self, label: String, slot: CleanupSlot) -> Result<Disposer> {
        self.0.assert_active()?;
        let disposer = Disposer::new(label.clone(), Arc::clone(&slot));
        lock!(self.0.disposables).push((label, slot));
        Ok(disposer)
    }

    pub(crate) fn refresh(&self) {
        self.0.refresh();
    }
}

impl AppInner {
    /// 唤醒全部 fiber（重估依赖）；不持锁调用。
    pub(crate) fn wake_all(&self) {
        let fibers = self.fiber_snapshot();
        for fiber in fibers {
            fiber.refresh();
        }
    }

    /// 从 fiber 表摘除（销毁时调用，按 uid 摘避免 uid 已清时漏删）。
    pub(crate) fn unmount_fiber_uid(&self, uid: u64) {
        let mut fibers = lock!(self.fibers);
        fibers.remove(&uid);
    }

    /// 登记一个销毁任务，供 `shutdown` 等待。
    pub(crate) fn push_pending_disposal(&self, task: JoinHandle<()>) {
        lock!(self.pending_disposals).push(task);
    }

    /// 从存活表取全部强引用（加锁范围最小）。
    pub(crate) fn fiber_snapshot(&self) -> Vec<Arc<FiberInner>> {
        let fibers = lock!(self.fibers);
        fibers.values().filter_map(Weak::upgrade).collect()
    }
}
