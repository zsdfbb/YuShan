//! 装配期插件：把 `websearch` / `webfetch` 作为 `ToolPlugin` 贡献进 `ToolSink`。

use ys_plugin::{BoxFuture, Context, Plugin, Result};
use ys_tool::{ToolPlugin, ToolSink};

use crate::{WebConfig, WebFetchTool, WebSearchTool};

/// 网侧两工具的编译期位次（决定 tools JSON / prompt 清单顺序）。
pub const ORDER_SEARCH: u16 = 9;
/// 见 [`ORDER_SEARCH`]。
pub const ORDER_FETCH: u16 = 10;

/// 网侧插件：配置在构造期捕获，`apply` 不读环境变量。
pub struct WebToolsPlugin {
    config: WebConfig,
}

impl WebToolsPlugin {
    /// 用给定配置构造插件（`WebConfig` 内部是共享引用计数与连接池）。
    #[must_use]
    pub fn new(config: WebConfig) -> Self {
        Self { config }
    }
}

/// 网侧两条工具声明的**唯一构造**：插件 `apply` 与同步回落路径共用，保证两条路径逐字节同源。
#[must_use]
pub fn web_tool_plugins(config: &WebConfig) -> Vec<ToolPlugin> {
    vec![
        ToolPlugin::new(
            ORDER_SEARCH,
            vec![Box::new(WebSearchTool::new(config.clone()))],
        ),
        ToolPlugin::new(
            ORDER_FETCH,
            vec![Box::new(WebFetchTool::new(config.clone()))],
        ),
    ]
}

impl Plugin for WebToolsPlugin {
    fn name(&self) -> &str {
        "tools-web"
    }

    fn apply(&self, ctx: Context) -> BoxFuture<'static, Result<()>> {
        let config = self.config.clone();
        Box::pin(async move {
            let sink = ctx.expect::<ToolSink>("tool-sink")?;
            for plugin in web_tool_plugins(&config) {
                let id = sink
                    .contribute(plugin)
                    .map_err(|e| ys_plugin::Error::PluginFailed {
                        plugin: "tools-web".to_string(),
                        source: Box::new(e),
                    })?;
                ctx.effect("tool contribution", Some(Box::new(move || id.dispose())))?;
            }
            Ok(())
        })
    }
}
