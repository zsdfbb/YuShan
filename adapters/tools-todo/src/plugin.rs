//! 装配期插件：把 `todo` 作为 `ToolPlugin` 贡献进 `ToolSink`（父表追加段，order 100）。

use std::sync::Arc;

use ys_plugin::{BoxFuture, Context, Plugin, Result};
use ys_tool::{ToolPlugin, ToolSink};

use crate::{TodoStore, todo_tool};

/// 清单工具的编译期位次（父表追加段）。
pub const ORDER: u16 = 100;

/// 清单插件：`Arc<TodoStore>` 跨 `/new` 共享（`retarget` 换内部路径，工具不必重建）。
pub struct TodoPlugin {
    store: Arc<TodoStore>,
}

impl TodoPlugin {
    /// 用给定真值构造插件。
    #[must_use]
    pub fn new(store: Arc<TodoStore>) -> Self {
        Self { store }
    }
}

/// 清单工具的声明（插件 `apply` 与同步回落路径共用）。
#[must_use]
pub fn todo_tool_plugin(store: Arc<TodoStore>) -> ToolPlugin {
    ToolPlugin::new(ORDER, vec![todo_tool(store)])
}

impl Plugin for TodoPlugin {
    fn name(&self) -> &str {
        "tools-todo"
    }

    fn apply(&self, ctx: Context) -> BoxFuture<'static, Result<()>> {
        let store = Arc::clone(&self.store);
        Box::pin(async move {
            let sink = ctx.expect::<ToolSink>("tool-sink")?;
            let id = sink.contribute(todo_tool_plugin(store)).map_err(|e| {
                ys_plugin::Error::PluginFailed {
                    plugin: "tools-todo".to_string(),
                    source: Box::new(e),
                }
            })?;
            ctx.effect("tool contribution", Some(Box::new(move || id.dispose())))?;
            Ok(())
        })
    }
}
