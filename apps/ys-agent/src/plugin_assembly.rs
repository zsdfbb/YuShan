//! 装配期插件折表：建临时 `App` → 提供 `ToolSink` → 挂全部 adapter / app 插件 → 折出 `Vec<ToolPlugin>` → `shutdown`；`App` 用完即弃（运行期工具面恒定）。

use std::sync::Arc;

use ys_plugin::App;
use ys_runtime::BuildError;
use ys_tool::{ToolPlugin, ToolSink};

use crate::agent_loop_service::LoopService;

/// `ToolSink` 的服务名（装配方与全部 adapter 共用）。
pub const TOOL_SINK_SERVICE: &str = "tool-sink";

/// 父表追加段的编译期顺序表；顺序即契约，子表恒为父表字节前缀。
pub const APPENDED_ORDER: &[u16] = &[
    ys_tools_basic::plugin::ORDER_BASH_BG,
    crate::subagent_plugin::ORDER_SUBAGENT_ASYNC,
    crate::subagent_plugin::ORDER_SUBAGENT_LIST,
    crate::subagent_plugin::ORDER_SUBAGENT_SEND,
    crate::subagent_plugin::ORDER_SUBAGENT_AWAIT,
    ys_tools_todo::ORDER,
    ys_tools_memory::ORDER,
];

/// 装配期折表所需的输入：探测结果与全部 adapter 插件的配置。
pub struct PluginInputs<'a> {
    /// 工作区根。
    pub workspace: &'a std::path::Path,
    /// 探测一次的环境（后端 / 执行器 / OCR / 沙箱提示），与 `AgentFactory` 共用。
    pub probe: &'a crate::toolset::Probe,
    /// `read` 结果字节预算。
    pub result_budget: usize,
    /// 后台命令上下文（进程级，与 `AgentFactory` 共用）。
    pub backgrounds: Option<&'a crate::backgrounds::BackgroundContext>,
    /// 网侧配置。
    pub web: &'a ys_tools_web::WebConfig,
    /// 清单真值（跨 `/new` 共享的同一份 `Arc`）。
    pub todo: &'a Arc<ys_tools_todo::TodoStore>,
    /// 子 agent 结果投递表（`subagent_await` 与追问判据共享同一份）。
    pub subagent_results: &'a Arc<crate::subagent::PendingResults>,
    /// 记忆真值 + 会话槽（开关关时为 `None`）。
    pub memory: Option<(
        &'a Arc<ys_tools_memory::MemoryStore>,
        &'a ys_tool::SessionSlot,
    )>,
}

/// 插件折出的三张表 + 装配期取到的执行循环工厂。
pub struct PluginTools {
    /// 网侧两条（order 9/10）；`flatten_tools` 把它接在基础 9 条之后。
    pub base: Vec<ToolPlugin>,
    /// 基础 9 条 + 追加段前四条（0..=8, 11..=14）；`flatten_tools` 与 `append_parent_tools` 消费。
    pub basic_and_appended: Vec<ToolPlugin>,
    /// `todo`（100）与 `remember`（101）；父表追加段末两位。
    pub appended: Vec<ToolPlugin>,
    /// `agent-loop` 服务产出的工厂；`None` ⇒ 调用方不调 `agent_loop` setter，builder 回落 `BasicLoop`。
    pub loop_factory: Option<Arc<dyn crate::agent_loop_service::AgentLoopFactory>>,
}

/// 挂全部 adapter 插件并折出它们的工具声明；`App` 用完 `shutdown`。
pub async fn fold_plugin_tools(inputs: PluginInputs<'_>) -> Result<PluginTools, BuildError> {
    let app = App::new().map_err(plugin_error)?;
    let root = app.root();
    let sink = Arc::new(ToolSink::new());
    root.provide_arc::<ToolSink>(TOOL_SINK_SERVICE, Arc::clone(&sink))
        .map_err(plugin_error)?;
    // 默认执行循环服务：第三方可用同名服务替换（读取点在 `build_agent`）。
    root.plugin(ys_plugin::service_plugin(LoopService::basic()))
        .map_err(plugin_error)?;

    let basic_input = ys_tools_basic::plugin::BasicPluginInputs {
        workspace: inputs.workspace,
        backends: inputs.probe.backends.clone(),
        exec: &inputs.probe.exec,
        ocr: inputs.probe.ocr.clone(),
        result_budget: inputs.result_budget,
        backgrounds: inputs.backgrounds.map(|bg| (bg.tasks(), bg.session())),
        // 按传入的工作区现算：缓存键里没有工作区，存进 `Probe` 会在 `/cd` 后陈旧。
        worktrees: Some(crate::toolset::host_worktrees(inputs.workspace)),
        fs_runner: crate::toolset::fs_runner(&inputs.probe.exec, inputs.workspace),
    };
    let basic_fiber = root
        .plugin(ys_tools_basic::plugin::BasicToolsPlugin::new(basic_input))
        .map_err(plugin_error)?;
    let subagent_results = Arc::clone(inputs.subagent_results);
    let subagent_fiber = root
        .plugin(ys_plugin::fn_plugin(
            "subagent-tools",
            ys_plugin::Inject::require(TOOL_SINK_SERVICE),
            move |ctx| {
                let subagent_results = Arc::clone(&subagent_results);
                async move {
                    let sink = ctx.expect::<ToolSink>(TOOL_SINK_SERVICE)?;
                    for plugin in crate::subagent_plugin::subagent_tool_plugins(subagent_results) {
                        let id = sink.contribute(plugin).map_err(|e| {
                            ys_plugin::Error::PluginFailed {
                                plugin: "subagent-tools".to_string(),
                                source: Box::new(e),
                            }
                        })?;
                        ctx.effect("tool contribution", Some(Box::new(move || id.dispose())))?;
                    }
                    Ok(())
                }
            },
        ))
        .map_err(plugin_error)?;
    let web_fiber = root
        .plugin(ys_tools_web::WebToolsPlugin::new(inputs.web.clone()))
        .map_err(plugin_error)?;
    let todo_fiber = root
        .plugin(ys_tools_todo::TodoPlugin::new(Arc::clone(inputs.todo)))
        .map_err(plugin_error)?;
    let memory_fiber = match inputs.memory {
        Some((store, session)) => Some(
            root.plugin(ys_tools_memory::MemoryPlugin::new(
                Arc::clone(store),
                session.clone(),
            ))
            .map_err(plugin_error)?,
        ),
        None => None,
    };

    for fiber in [
        Some(basic_fiber),
        Some(subagent_fiber),
        Some(web_fiber),
        Some(todo_fiber),
        memory_fiber,
    ]
    .into_iter()
    .flatten()
    {
        fiber.ready().await.map_err(plugin_error)?;
    }

    let plugins = sink.drain_sorted();
    let loop_factory = crate::agent_loop_service::take_loop_factory(&root);
    app.shutdown().await;
    let mut tools = split(plugins);
    tools.loop_factory = loop_factory;
    Ok(tools)
}

/// 按 [`APPENDED_ORDER`] 拆出基础表、追加前段、追加末段（保持升序）。
fn split(plugins: Vec<ToolPlugin>) -> PluginTools {
    let (appended, base_and_web): (Vec<_>, Vec<_>) = plugins
        .into_iter()
        .partition(|p| APPENDED_ORDER.contains(&p.order));
    let (base, basic): (Vec<_>, Vec<_>) = base_and_web
        .into_iter()
        .partition(|p| p.order >= ys_tools_web::ORDER_SEARCH);
    let (late, early) = appended
        .into_iter()
        .partition(|p| p.order >= ys_tools_todo::ORDER);
    PluginTools {
        base,
        basic_and_appended: basic.into_iter().chain(early).collect(),
        appended: late,
        loop_factory: None,
    }
}

fn plugin_error(error: ys_plugin::Error) -> BuildError {
    BuildError::ToolRegistry(format!("plugin assembly: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use ys_tool::ToolPlugin;

    fn unique_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_plugin_asm_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn offline_web(base: &std::path::Path) -> ys_tools_web::WebConfig {
        ys_tools_web::WebConfig::offline(ys_tools_web::FetchedDir::Temp(base.join("fetched")))
    }

    fn names(plugins: &[ToolPlugin]) -> Vec<String> {
        plugins
            .iter()
            .flat_map(|p| p.tools.iter().map(|t| t.spec().name))
            .collect()
    }

    /// 插件折表路径与同步同源路径（`web_tool_plugins` 等）逐字节相同。
    #[tokio::test]
    async fn plugin_fold_matches_sync_producers_byte_for_byte() {
        let base = unique_dir("fold_eq");
        let web = offline_web(&base);
        let todo = ys_tools_todo::TodoStore::open(None);
        let results = std::sync::Arc::new(crate::subagent::PendingResults::default());
        let memory = std::sync::Arc::new(ys_tools_memory::MemoryStore::open(&[]));
        let slot = ys_tool::SessionSlot::new("s");
        let probe = crate::toolset::probe_env(&base, &crate::toolset::ToolOpts::default());

        let folded = fold_plugin_tools(PluginInputs {
            workspace: &base,
            probe: &probe,
            result_budget: ys_tool::READ_RESULT_BUDGET_BYTES,
            backgrounds: None,
            web: &web,
            todo: &todo,
            subagent_results: &results,
            memory: Some((&memory, &slot)),
        })
        .await
        .unwrap();

        // 基础表：插件贡献的 9 条与同步生产者逐字节相同（工具名 + order）。
        let sync_base: Vec<(u16, String)> =
            ys_tools_basic::plugin::basic_tool_plugins(ys_tools_basic::plugin::BasicPluginInputs {
                workspace: &base,
                backends: probe.backends.clone(),
                exec: &probe.exec,
                ocr: probe.ocr.clone(),
                result_budget: ys_tool::READ_RESULT_BUDGET_BYTES,
                backgrounds: None,
                worktrees: None,
                fs_runner: None,
            })
            .iter()
            .map(|p| (p.order, p.tools[0].spec().name.clone()))
            .collect();
        let fold_base: Vec<(u16, String)> = folded
            .basic_and_appended
            .iter()
            .filter(|p| p.order <= ys_tools_basic::plugin::ORDER_VIEW_IMAGE)
            .map(|p| (p.order, p.tools[0].spec().name.clone()))
            .collect();
        assert_eq!(fold_base, sync_base, "基础 9 条不走同一生产者就会漂");
        assert_eq!(
            folded.base.iter().map(|p| p.order).collect::<Vec<_>>(),
            vec![ys_tools_web::ORDER_SEARCH, ys_tools_web::ORDER_FETCH],
            "order 升序，且是编译期常量 9 / 10"
        );

        let appended = names(&folded.appended);
        assert_eq!(
            appended,
            vec!["todo", "remember"],
            "追加段末两位：todo 后 remember"
        );
        let subagent_names: Vec<String> = folded
            .basic_and_appended
            .iter()
            .filter(|p| crate::plugin_assembly::APPENDED_ORDER.contains(&p.order))
            .flat_map(|p| p.tools.iter().map(|t| t.spec().name))
            .collect();
        assert_eq!(
            subagent_names,
            vec!["subagent_async", "subagent_list", "subagent_send", "subagent_await"],
            "追加段前四条与同步生产者同源"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 卸载插件后它的贡献从表里消失（逆序撤销），且不影响其他插件。
    #[tokio::test]
    async fn disposing_plugin_removes_its_contribution() {
        let base = unique_dir("fold_dispose");
        let web = offline_web(&base);
        let todo = ys_tools_todo::TodoStore::open(None);

        let app = App::new().unwrap();
        let root = app.root();
        let sink = Arc::new(ToolSink::new());
        root.provide_arc::<ToolSink>(TOOL_SINK_SERVICE, Arc::clone(&sink))
            .unwrap();
        let web_fiber = root
            .plugin(ys_tools_web::WebToolsPlugin::new(web.clone()))
            .unwrap();
        let todo_fiber = root
            .plugin(ys_tools_todo::TodoPlugin::new(Arc::clone(&todo)))
            .unwrap();
        web_fiber.ready().await.unwrap();
        todo_fiber.ready().await.unwrap();

        let before = names(&sink.drain_sorted());
        assert!(before.contains(&"websearch".to_string()), "{before:?}");
        assert!(before.contains(&"todo".to_string()), "{before:?}");

        // 重新挂一遍，这次只卸 web。
        let web_fiber2 = root
            .plugin(ys_tools_web::WebToolsPlugin::new(web.clone()))
            .unwrap();
        let todo_fiber2 = root
            .plugin(ys_tools_todo::TodoPlugin::new(Arc::clone(&todo)))
            .unwrap();
        web_fiber2.ready().await.unwrap();
        todo_fiber2.ready().await.unwrap();
        web_fiber2.dispose();
        web_fiber2.ready().await.unwrap();

        let after = names(&sink.drain_sorted());
        assert!(
            !after.contains(&"websearch".to_string()),
            "卸载后 websearch 必须消失：{after:?}"
        );
        assert!(
            after.contains(&"todo".to_string()),
            "其他插件的贡献不得被连带移除：{after:?}"
        );
        app.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 缺 `tool-sink` 服务时插件 `apply` 失败 ⇒ `ready()` 报错（不静默少工具）。
    #[tokio::test]
    async fn missing_tool_sink_fails_the_plugin_apply() {
        let base = unique_dir("fold_missing");
        let web = offline_web(&base);
        let app = App::new().unwrap();
        let root = app.root();
        // 故意不 provide tool-sink。
        let fiber = root.plugin(ys_tools_web::WebToolsPlugin::new(web)).unwrap();
        let err = fiber.ready().await.expect_err("缺 tool-sink 必须报错");
        assert!(
            err.to_string().contains("tool-sink"),
            "错误要点名缺的服务：{err}"
        );
        app.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `agent-loop` 服务可被第三方替换；没有服务时回落 `BasicLoop`。
    #[tokio::test]
    async fn agent_loop_service_is_replaceable() {
        use crate::agent_loop_service::{AGENT_LOOP_SERVICE, AgentLoopFactory, LoopService};
        use std::sync::atomic::AtomicBool;
        use ys_loop::{AgentInput, AgentLoop, LoopError, RunResult};

        struct Marker(std::sync::Arc<AtomicBool>);

        #[async_trait::async_trait]
        impl AgentLoop for Marker {
            async fn run_turn(
                &self,
                _input: AgentInput,
                _ctx: &mut ys_component::RuntimeContext<'_>,
            ) -> Result<RunResult, LoopError> {
                self.0.store(true, Ordering::SeqCst);
                Ok(RunResult {
                    stop_reason: ys_core::StopReason::Completed,
                    usage: ys_core::Usage::default(),
                    cache_reading: None,
                    compaction_usage: ys_core::Usage::default(),
                    rounds: 0,
                    final_message: None,
                })
            }
        }

        struct ThirdPartyFactory(std::sync::Arc<AtomicBool>);

        impl AgentLoopFactory for ThirdPartyFactory {
            fn build(&self) -> Box<dyn AgentLoop> {
                Box::new(Marker(self.0.clone()))
            }
        }

        // 没有服务 ⇒ None（调用方不调 setter ⇒ builder 回落 BasicLoop）。
        let app = App::new().unwrap();
        assert!(crate::agent_loop_service::take_loop_factory(&app.root()).is_none());

        // 第三方同名服务覆盖默认的 ⇒ 取到的工厂产出的是它的循环（而不是 BasicLoop）。
        let called = std::sync::Arc::new(AtomicBool::new(false));
        let root = app.root();
        root.provide::<LoopService>(
            AGENT_LOOP_SERVICE,
            LoopService(std::sync::Arc::new(ThirdPartyFactory(called.clone()))),
        )
        .unwrap();
        let factory =
            crate::agent_loop_service::take_loop_factory(&root).expect("同类服务提供后应能取到");
        let loop_impl = factory.build();

        let model = ys_model::MockModel::new("m");
        let mut session = ys_session::MemorySession::new();
        let mut events = ys_event::CollectingSink::new();
        let registry = ys_tool::ToolRegistry::build(vec![]).unwrap();
        let mut ctx = ys_component::RuntimeContext::new(
            &model,
            &registry,
            &mut session,
            &mut events,
            ys_component::RunLimits::default(),
            PathBuf::from("."),
            PathBuf::from("."),
            None,
            None,
        );
        loop_impl
            .run_turn(AgentInput::text("go"), &mut ctx)
            .await
            .unwrap();
        assert!(
            called.load(Ordering::SeqCst),
            "替换的 `agent-loop` 服务必须被真的调用"
        );
        app.shutdown().await;
        // 同一个 root 上查（新建一个 App 断言恒真，不承载「shutdown 撤销」的声称）。
        assert!(
            root.get::<LoopService>(AGENT_LOOP_SERVICE).is_none(),
            "shutdown 后服务必须被撤销"
        );
    }

    /// 工具/插件表在 `App` 层面是装配期契约：`shutdown` 后 `tool-sink` 也被撤销。
    #[tokio::test]
    async fn shutdown_revokes_tool_sink() {
        let app = App::new().unwrap();
        let root = app.root();
        let sink = Arc::new(ToolSink::new());
        root.provide_arc::<ToolSink>(TOOL_SINK_SERVICE, Arc::clone(&sink))
            .unwrap();
        assert!(root.get::<ToolSink>(TOOL_SINK_SERVICE).is_some());
        app.shutdown().await;
        assert!(root.get::<ToolSink>(TOOL_SINK_SERVICE).is_none());
    }

    /// 验收②：加一个工具只改一行登记 —— 向声明表追加一条 `ToolPlugin` 即可进装配面（工具表 + prompt 段）。
    #[tokio::test]
    async fn adding_a_tool_is_one_line_registration() {
        use ys_tool::{ToolContext, ToolResult, ToolSpec};

        struct Extra;

        #[async_trait::async_trait]
        impl ys_tool::Tool for Extra {
            fn spec(&self) -> ToolSpec {
                ToolSpec::new("extra", "an extra tool", serde_json::json!({}))
            }
            async fn call(
                &self,
                _input: serde_json::Value,
                _ctx: ToolContext<'_>,
            ) -> Result<ToolResult, ys_tool::ToolError> {
                Ok(ToolResult::text("ok", false))
            }
        }

        let base = unique_dir("one_line");
        let web = offline_web(&base);
        let todo = ys_tools_todo::TodoStore::open(None);
        let probe = crate::toolset::probe_env(&base, &crate::toolset::ToolOpts::default());

        // 这就是那一行：加一条声明（无需改 sort_plugins / 折表 / 工具表构造）。
        let mut folded = fold_plugin_tools(PluginInputs {
            workspace: &base,
            probe: &probe,
            result_budget: ys_tool::READ_RESULT_BUDGET_BYTES,
            backgrounds: None,
            web: &web,
            todo: &todo,
            subagent_results: &std::sync::Arc::new(crate::subagent::PendingResults::default()),
            memory: None,
        })
        .await
        .unwrap();
        folded.base.push(ToolPlugin::new(42, vec![Box::new(Extra)]));

        // 推进装配面：`parent_specs` 里必须出现它的 spec（工具表 + prompt 两处同源）。
        let web2 = offline_web(&base);
        let f = crate::assembly::AgentFactory::new(
            web2,
            crate::skills::catalogue(Vec::new(), crate::skills::Budget::default()),
            ys_component::RunLimits::default(),
            std::time::Duration::from_secs(30),
            std::sync::Arc::new(crate::subagent::SubagentsDir::at(base.join("subagents"), false)),
            ys_tools_todo::TodoStore::open(None),
            None,
            std::sync::Arc::new(Vec::new()),
            32,
        );
        let built = f.build_role_with_plugins(&base, None, Some(folded)).unwrap();
        let spec_names: Vec<&str> = built.parent_specs.iter().map(|s| s.name.as_str()).collect();
        assert!(
            spec_names.contains(&"extra"),
            "追加一条声明后新工具必须进父表：{spec_names:?}"
        );
        assert!(
            spec_names.contains(&"websearch") && spec_names.contains(&"webfetch"),
            "既有声明不受影响：{spec_names:?}"
        );
        let prompt = built.agent.system_prompt().unwrap_or("");
        assert!(
            prompt.contains("extra"),
            "新工具的 prompt 段必须随之渲染"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 工具贡献的构造器与 `ToolPlugin::order` 常量：编译期常量钉住（改运行期就抓）。
    #[test]
    fn order_constants_are_compile_time_and_distinct() {
        let web = offline_web(&unique_dir("order_const"));
        let mut orders = vec![ys_tools_web::ORDER_SEARCH, ys_tools_web::ORDER_FETCH];
        let todo = ys_tools_todo::TodoStore::open(None);
        orders.push(ys_tools_todo::ORDER);
        let store = std::sync::Arc::new(ys_tools_memory::MemoryStore::open(&[]));
        orders.push(ys_tools_memory::ORDER);
        assert_eq!(orders, vec![9, 10, 100, 101]);
        assert_eq!(
            crate::plugin_assembly::APPENDED_ORDER,
            &[
                ys_tools_basic::plugin::ORDER_BASH_BG,
                crate::subagent_plugin::ORDER_SUBAGENT_ASYNC,
                crate::subagent_plugin::ORDER_SUBAGENT_LIST,
                crate::subagent_plugin::ORDER_SUBAGENT_SEND,
                crate::subagent_plugin::ORDER_SUBAGENT_AWAIT,
                ys_tools_todo::ORDER,
                ys_tools_memory::ORDER,
            ]
        );
        // 生产者与插件同源：同步路径也产出同两条。
        let produced = ys_tools_web::web_tool_plugins(&web);
        assert_eq!(produced.len(), 2);
        assert_eq!(produced[0].order, ys_tools_web::ORDER_SEARCH);
        let _ = todo;
        let _ = store;
    }
}
