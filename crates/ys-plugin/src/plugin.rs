//! 插件契约：`Plugin` trait、闭包插件 `FnPlugin`、依赖声明 `Inject`、「插件即服务」。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::{Context, Disposer, Result};

/// 装箱的 `Send` future（避免引入 futures 库依赖）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 插件：向共享上下文贡献服务、事件监听与可逆副作用的对象。
pub trait Plugin: Send + Sync + 'static {
    /// 展示名（日志与诊断用）。
    fn name(&self) -> &str {
        "anonymous"
    }

    /// 声明服务依赖：只有这些服务全部就绪（且提供方处于 `Active`）时才加载。
    fn inject(&self) -> Inject {
        Inject::none()
    }

    /// 挂载本体。期间通过 `ctx.provide / ctx.on / ctx.effect` 注册的贡献都是
    fn apply(&self, ctx: Context) -> BoxFuture<'static, Result<()>>;
}

/// 依赖声明（本次只 `require`；后续配置字段走同一结构体加 builder）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inject {
    req: Vec<Arc<str>>,
}

impl Inject {
    /// 空依赖 —— 立刻可加载。
    #[must_use]
    pub fn none() -> Self {
        Self { req: Vec::new() }
    }

    /// 构造只含一条必需服务名的依赖声明（链式多条用 `From<&[&str]>`）。
    #[must_use]
    pub fn require(name: impl AsRef<str>) -> Self {
        Self {
            req: vec![Arc::from(name.as_ref())],
        }
    }

    /// 全部必需服务名（按声明序）。
    #[must_use]
    pub fn names(&self) -> &[Arc<str>] {
        &self.req
    }

    /// 是否一条依赖都没有。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.req.is_empty()
    }
}

impl From<&[&str]> for Inject {
    fn from(names: &[&str]) -> Self {
        Self {
            req: names.iter().map(|name| Arc::from(*name)).collect(),
        }
    }
}

impl<const N: usize> From<&[&str; N]> for Inject {
    fn from(names: &[&str; N]) -> Self {
        names.as_slice().into()
    }
}

type PluginBody = Box<dyn Fn(Context) -> BoxFuture<'static, Result<()>> + Send + Sync>;

/// 闭包插件（[`fn_plugin`] 的产物）。
pub struct FnPlugin {
    name: String,
    inject: Inject,
    body: PluginBody,
}

impl std::fmt::Debug for FnPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FnPlugin")
            .field("name", &self.name)
            .finish()
    }
}

/// 用名字、依赖声明与插件体构造闭包插件。
pub fn fn_plugin<F, Fut>(name: impl Into<String>, inject: impl Into<Inject>, body: F) -> FnPlugin
where
    F: Fn(Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    FnPlugin {
        name: name.into(),
        inject: inject.into(),
        body: Box::new(move |ctx| Box::pin(body(ctx))),
    }
}

impl Plugin for FnPlugin {
    fn name(&self) -> &str {
        &self.name
    }

    fn inject(&self) -> Inject {
        self.inject.clone()
    }

    fn apply(&self, ctx: Context) -> BoxFuture<'static, Result<()>> {
        (self.body)(ctx)
    }
}

/// 服务本体：一个具名的、可启停的能力单元。
pub trait Service: Send + Sync + 'static {
    /// 服务名（挂载后占据该 key）。
    fn name(&self) -> &str;

    /// 启动钩子：服务注册到上下文之后、fiber 进入 `Active` 之前调用。
    fn start(&self, _ctx: Context) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// 停止钩子：fiber 卸载、服务撤销之前调用。默认无操作。
    fn stop(&self) {}
}

/// [`Service`] 的插件适配器（[`service_plugin`] 的产物）。
pub struct ServicePlugin<S: Service> {
    service: Arc<S>,
}

impl<S: Service> ServicePlugin<S> {
    /// 服务实例的共享句柄（挂载前即可持有，便于外部直连）。
    #[must_use]
    pub fn service(&self) -> Arc<S> {
        Arc::clone(&self.service)
    }
}

impl<S: Service> Plugin for ServicePlugin<S> {
    fn name(&self) -> &str {
        self.service.name()
    }

    fn apply(&self, ctx: Context) -> BoxFuture<'static, Result<()>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            // 先 provide（Loading 期间注册；依赖方要等 Active 才可见），
            ctx.provide_arc::<S>(service.name(), Arc::clone(&service))?;
            service.start(ctx.clone()).await?;
            let stopper = Arc::clone(&service);
            let _stop_effect: Disposer =
                ctx.effect("service stop", Some(Box::new(move || stopper.stop())))?;
            Ok(())
        })
    }
}

/// 把服务实例包成插件（「插件即服务」的挂载入口）。
#[must_use]
pub fn service_plugin<S: Service>(service: S) -> ServicePlugin<S> {
    ServicePlugin {
        service: Arc::new(service),
    }
}
