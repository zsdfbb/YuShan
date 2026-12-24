//! 四个 `subagent_*` 工具的同源 `ToolPlugin` 声明；状态仍归接线器（ADR-0010）。

use std::sync::Arc;

use ys_tool::ToolPlugin;

use crate::subagent::{
    SubagentAsyncTool, SubagentAwaitTool, SubagentListTool, SubagentSendTool,
};

/// `subagent_async` 的编译期位次（父表追加段）。
pub const ORDER_SUBAGENT_ASYNC: u16 = 12;
/// `subagent_list` 的编译期位次（父表追加段）。
pub const ORDER_SUBAGENT_LIST: u16 = 13;
/// `subagent_send` 的编译期位次（父表追加段）。
pub const ORDER_SUBAGENT_SEND: u16 = 14;
/// `subagent_await` 的编译期位次（父表追加段）。
pub const ORDER_SUBAGENT_AWAIT: u16 = 15;

/// 四条工具声明的唯一构造：装配期折表与同步路径共用。
#[must_use]
pub fn subagent_tool_plugins(results: Arc<crate::subagent::PendingResults>) -> Vec<ToolPlugin> {
    vec![
        ToolPlugin::new(ORDER_SUBAGENT_ASYNC, vec![Box::new(SubagentAsyncTool::new())]),
        ToolPlugin::new(ORDER_SUBAGENT_LIST, vec![Box::new(SubagentListTool::new())]),
        ToolPlugin::new(ORDER_SUBAGENT_SEND, vec![Box::new(SubagentSendTool::new())]),
        ToolPlugin::new(
            ORDER_SUBAGENT_AWAIT,
            vec![Box::new(SubagentAwaitTool::new(results))],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use ys_tool::Tool;

    use super::*;

    fn spec_bytes(tool: &dyn Tool) -> Vec<u8> {
        serde_json::to_vec(&tool.spec()).expect("ToolSpec 可序列化")
    }

    #[test]
    fn subagent_tool_plugins_declares_four_orders_and_names() {
        let plugins = subagent_tool_plugins(Arc::new(crate::subagent::PendingResults::default()));
        assert_eq!(plugins.len(), 4);
        let got: Vec<(u16, Vec<String>)> = plugins
            .iter()
            .map(|p| {
                (
                    p.order,
                    p.tools.iter().map(|t| t.spec().name.clone()).collect(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (12, vec!["subagent_async".to_string()]),
                (13, vec!["subagent_list".to_string()]),
                (14, vec!["subagent_send".to_string()]),
                (15, vec!["subagent_await".to_string()]),
            ]
        );
        assert_eq!(ORDER_SUBAGENT_ASYNC, 12);
        assert_eq!(ORDER_SUBAGENT_LIST, 13);
        assert_eq!(ORDER_SUBAGENT_SEND, 14);
        assert_eq!(ORDER_SUBAGENT_AWAIT, 15);
    }

    #[test]
    fn subagent_tool_plugins_specs_match_direct_tools_byte_for_byte() {
        let plugins = subagent_tool_plugins(Arc::new(crate::subagent::PendingResults::default()));
        let results = Arc::new(crate::subagent::PendingResults::default());
        let expected: [Box<dyn Tool>; 4] = [
            Box::new(SubagentAsyncTool::new()),
            Box::new(SubagentListTool::new()),
            Box::new(SubagentSendTool::new()),
            Box::new(SubagentAwaitTool::new(results)),
        ];
        for (plugin, tool) in plugins.iter().zip(expected.iter()) {
            assert_eq!(plugin.tools.len(), 1);
            assert_eq!(spec_bytes(plugin.tools[0].as_ref()), spec_bytes(tool.as_ref()));
        }
    }
}
