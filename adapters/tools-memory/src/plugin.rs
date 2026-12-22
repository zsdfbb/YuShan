//! 装配期插件：把 `remember` 作为 `ToolPlugin` 贡献进 `ToolSink`（父表追加段末位，order 101）。

use std::sync::Arc;

use ys_plugin::{BoxFuture, Context, Plugin, Result};
use ys_tool::{SessionSlot, ToolPlugin, ToolSink};

use crate::{MemoryStore, remember_tool};

/// 记忆工具的编译期位次（父表追加段末位）。
pub const ORDER: u16 = 101;

/// 记忆插件：`Arc<MemoryStore>` 跨 `/resume` 共享（`reopen` 换工作区根）。
pub struct MemoryPlugin {
    store: Arc<MemoryStore>,
    session: SessionSlot,
}

impl MemoryPlugin {
    /// 用给定真值与会话槽构造插件。
    #[must_use]
    pub fn new(store: Arc<MemoryStore>, session: SessionSlot) -> Self {
        Self { store, session }
    }
}

/// 记忆工具的声明（插件 `apply` 与同步回落路径共用）。
#[must_use]
pub fn memory_tool_plugin(store: Arc<MemoryStore>, session: SessionSlot) -> ToolPlugin {
    ToolPlugin::new(ORDER, vec![remember_tool(store, session)])
}

impl Plugin for MemoryPlugin {
    fn name(&self) -> &str {
        "tools-memory"
    }

    fn apply(&self, ctx: Context) -> BoxFuture<'static, Result<()>> {
        let store = Arc::clone(&self.store);
        let session = self.session.clone();
        Box::pin(async move {
            let sink = ctx.expect::<ToolSink>("tool-sink")?;
            let id = sink
                .contribute(memory_tool_plugin(store, session))
                .map_err(|e| ys_plugin::Error::PluginFailed {
                    plugin: "tools-memory".to_string(),
                    source: Box::new(e),
                })?;
            ctx.effect("tool contribution", Some(Box::new(move || id.dispose())))?;
            Ok(())
        })
    }
}
