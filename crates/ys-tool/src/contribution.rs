//! 装配期工具贡献槽：插件挂载时把 `ToolPlugin` 推进来，装配方按 `order` 折表；**只在装配期存在，不是运行期服务**。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::{ToolError, ToolPlugin};

/// 一条贡献的句柄：`dispose` 只移除自己那一项，重复撤销是 no-op。
#[derive(Clone)]
pub struct ContributionId {
    sink: Arc<ToolSink>,
    id: u64,
}

impl ContributionId {
    /// 本句柄的编号（测试与日志用）。
    #[must_use]
    pub fn raw(&self) -> u64 {
        self.id
    }

    /// 撤销这条贡献；已撤销或从未登记时是 no-op。
    pub fn dispose(self) {
        self.sink.withdraw(self.id);
    }
}

impl std::fmt::Debug for ContributionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ContributionId").field(&self.id).finish()
    }
}

/// 工具贡献槽：具名服务 + 按 `order` 折表 + 精确/幂等撤销。
#[derive(Debug, Default)]
pub struct ToolSink {
    entries: Mutex<Vec<(u64, ToolPlugin)>>,
    next: AtomicU64,
}

impl ToolSink {
    /// 空槽。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一条工具插件贡献；返回可撤销的句柄（撤销只影响自己那条）。
    pub fn contribute(self: &Arc<Self>, plugin: ToolPlugin) -> Result<ContributionId, ToolError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let mut entries = self
            .entries
            .lock()
            .map_err(|e| ToolError::InvalidInput(format!("tool sink poisoned: {e}")))?;
        entries.push((id, plugin));
        Ok(ContributionId {
            sink: Arc::clone(self),
            id,
        })
    }

    /// 撤销一条贡献（幂等）；返回是否真的移除了东西。
    pub fn withdraw(&self, id: u64) -> bool {
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        let before = entries.len();
        entries.retain(|(entry, _)| *entry != id);
        entries.len() != before
    }

    /// 取出全部贡献并按 `order` **升序**折表（同 `order` 保持贡献顺序）；`ToolPlugin` 不可拷贝，故是 take 语义。
    #[must_use]
    pub fn drain_sorted(&self) -> Vec<ToolPlugin> {
        let Ok(mut entries) = self.entries.lock() else {
            return Vec::new();
        };
        let mut plugins: Vec<ToolPlugin> = std::mem::take(&mut *entries)
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        plugins.sort_by_key(|p| p.order);
        plugins
    }

    /// 当前贡献条数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.lock().map(|e| e.len()).unwrap_or(0)
    }

    /// 是否一条贡献都没有。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Tool, ToolContext, ToolResult, ToolSpec};

    struct Dummy(&'static str);

    #[async_trait::async_trait]
    impl Tool for Dummy {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(self.0, "d", serde_json::json!({}))
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::text("ok", false))
        }
    }

    fn plugin(order: u16, name: &'static str) -> ToolPlugin {
        ToolPlugin::new(order, vec![Box::new(Dummy(name))])
    }

    #[test]
    fn drain_sorted_orders_by_order_and_keeps_contribution_order_ties() {
        let sink = Arc::new(ToolSink::new());
        sink.contribute(plugin(20, "b")).unwrap();
        sink.contribute(plugin(10, "a")).unwrap();
        sink.contribute(plugin(20, "c")).unwrap();
        let got: Vec<String> = sink
            .drain_sorted()
            .iter()
            .flat_map(|p| p.tools.iter().map(|t| t.spec().name))
            .collect();
        assert_eq!(got, vec!["a", "b", "c"], "order 升序 + 同 order 保持贡献序");
        assert!(sink.is_empty(), "drain_sorted 是 take 语义");
    }

    #[test]
    fn dispose_is_targeted_and_idempotent() {
        let sink = Arc::new(ToolSink::new());
        let first = sink.contribute(plugin(1, "a")).unwrap();
        sink.contribute(plugin(2, "b")).unwrap();

        let id = first.raw();
        first.clone().dispose();
        assert_eq!(sink.len(), 1, "只移除自己那条");
        assert!(!sink.withdraw(id), "重复撤销是 no-op");
        first.dispose();
        assert_eq!(sink.len(), 1, "再撤一次仍 no-op");
    }

    #[test]
    fn empty_sink_returns_empty_table() {
        let sink = Arc::new(ToolSink::new());
        assert!(sink.is_empty());
        assert_eq!(sink.len(), 0);
        assert!(sink.drain_sorted().is_empty());
    }
}
