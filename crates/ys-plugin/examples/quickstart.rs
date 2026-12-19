//! ys-plugin 快速上手：服务、依赖注入、事件与生命周期的一次完整巡览。

#![allow(clippy::unnecessary_literal_bound)]

use std::sync::Arc;

use ys_plugin::{App, Context, Fiber, Inject, Next, Service, fn_plugin, service_plugin};

/// 数据库服务：能力域的入口对象。
struct Database {
    url: String,
}

impl Database {
    fn query(&self, sql: &str) -> String {
        format!("[{}] rows for {sql:?}", self.url)
    }
}

impl Service for Database {
    fn name(&self) -> &str {
        "database"
    }
}

/// `agent/request` 瀑布事件的负载：一次模型请求的决策对象。
#[derive(Debug)]
struct AgentRequest {
    prompt: String,
    steps: Vec<String>,
}

/// `session/event` 观察事件的负载。
struct SessionEvent {
    kind: String,
}

#[tokio::main]
async fn main() -> ys_plugin::Result<()> {
    let app = App::new()?;
    let root = app.root();
    let db_fiber = mount_database(&root).await?;
    let tools_fiber = mount_tools(&root).await?;
    mount_policy_layers(&root).await?;
    dispatch_demo(&root).await?;
    revoke_and_shutdown(&app, &db_fiber, &tools_fiber).await?;
    Ok(())
}

/// 挂载 database 能力服务并等它就绪。
async fn mount_database(root: &Context) -> ys_plugin::Result<Fiber> {
    let db_fiber = root.plugin(service_plugin(Database {
        url: "sqlite:memory".into(),
    }))?;
    db_fiber.ready().await?;
    println!("✔ database 已就绪（fiber uid = {:?}）", db_fiber.uid());
    Ok(db_fiber)
}

/// 挂载声明依赖 database 的 tools 插件（框架编排依赖序）。
async fn mount_tools(root: &Context) -> ys_plugin::Result<Fiber> {
    let fiber = root.plugin(fn_plugin(
        "tools-registry",
        Inject::require("database"),
        |ctx: Context| async move {
            let db = ctx
                .expect::<Database>("database")
                .expect("database 已由 inject 保证就绪");
            println!(
                "✔ tools 启动：依赖读取成功 → {}",
                db.query("select * from tools")
            );
            ctx.effect(
                "register tool: bash",
                Some(Box::new(|| println!("↺ 工具 bash 已注销"))),
            )?;
            Ok(())
        },
    ))?;
    fiber.ready().await?;
    println!("✔ tools 已就绪（依赖顺序由框架编排，无需手动排序）");
    Ok(fiber)
}

/// 挂载 waterfall 协作层（改写）与决策层（短路），以及 emit 观察者。
async fn mount_policy_layers(root: &Context) -> ys_plugin::Result<()> {
    root.plugin(fn_plugin(
        "request-policy",
        Inject::none(),
        |ctx: Context| async move {
            ctx.on_waterfall::<AgentRequest, _, _>(
                "agent/request",
                |_ctx, mut request: AgentRequest, next: Next<AgentRequest>| async move {
                    println!(
                        "→ [policy] 收到请求 {:?}，追加审计标注后放行",
                        request.prompt
                    );
                    request.steps.push("audited".into());
                    next.call(request).await
                },
            )?;
            Ok(())
        },
    ))?
    .ready()
    .await?;

    root.plugin(fn_plugin(
        "request-guard",
        Inject::none(),
        |ctx: Context| async move {
            ctx.on_waterfall::<AgentRequest, _, _>(
                "agent/request",
                |_ctx, request: AgentRequest, next: Next<AgentRequest>| async move {
                    if request.prompt.contains("rm -rf") {
                        println!("✋ [guard] 危险请求 {:?}，短路否决", request.prompt);
                        return Ok(request);
                    }
                    next.call(request).await
                },
            )?;
            Ok(())
        },
    ))?
    .ready()
    .await?;

    root.plugin(fn_plugin(
        "session-log",
        Inject::none(),
        |ctx: Context| async move {
            ctx.on::<SessionEvent, _, _>(
                "session/event",
                |_ctx, event: Arc<SessionEvent>| async move {
                    println!("📝 [session-log] 记录事件：{}", event.kind);
                    Ok(())
                },
            )?;
            Ok(())
        },
    ))?
    .ready()
    .await?;
    Ok(())
}

/// 一次正常请求、一次被短路否决的请求、一条 emit 事件。
async fn dispatch_demo(root: &Context) -> ys_plugin::Result<()> {
    let ok = root
        .waterfall(
            "agent/request",
            AgentRequest {
                prompt: "list files".into(),
                steps: vec![],
            },
        )
        .await?;
    println!("✔ 请求走完瀑布：{ok:?}\n");
    root.waterfall(
        "agent/request",
        AgentRequest {
            prompt: "rm -rf /".into(),
            steps: vec![],
        },
    )
    .await?;
    println!("✔ 危险请求被短路（下游未执行）\n");
    root.emit(
        "session/event",
        SessionEvent {
            kind: "turn/end".into(),
        },
    )?;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    Ok(())
}

/// 撤销 database → tools 自动卸载；随后整棵树逆序停机。
async fn revoke_and_shutdown(
    app: &App,
    db_fiber: &Fiber,
    tools_fiber: &Fiber,
) -> ys_plugin::Result<()> {
    println!("… 撤销 database（dispose 提供方 fiber）");
    db_fiber.dispose();
    db_fiber.ready().await?;
    // 等待下游落到 Pending（依赖撤销的唤醒是异步的；有界轮询，不靠固定 sleep）。
    for _ in 0..100 {
        if tools_fiber.state() == ys_plugin::FiberState::Pending {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    println!(
        "… tools 现在的状态：{:?}（依赖消失 → 自动回到等待）",
        tools_fiber.state()
    );
    println!("… shutdown：副作用按逆注册顺序撤销");
    app.shutdown().await;
    println!("✔ 已停机，fiber 状态：{:?}", app.fiber_states());
    Ok(())
}
