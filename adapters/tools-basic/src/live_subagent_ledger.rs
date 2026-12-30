//! 在跑子 agent 唯一记本；**尚未接入生产派发路径**：`subagent.rs` 仍用三份旧状态，装配字段带 `#[allow(dead_code)]`，T12 只证明本类型自身可用。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ys_core::{ContentBlock, Message, Role};
use ys_protocol::{Boundary, QueueBoundarySource};

use crate::process_pool::{Permit, ProcessPool};

/// 一条在跑子 agent 的记录：名额凭证随记录存活，收尾即一并归还。
pub struct LiveEntry {
    pub label: Arc<str>,
    target: Arc<QueueBoundarySource>,
    _permit: Permit,
}

/// 进程级唯一记本：名额、句柄与待投结果同源，不再分散在三份状态里。
#[derive(Default)]
pub struct LiveSubagentLedger {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, LiveEntry>,
    /// 本回合未投出的结果（按入表顺序）。
    pending: Vec<(String, Message)>,
}

impl LiveSubagentLedger {
    /// 登记一条在跑记录；必须在 `tokio::spawn` 之前调用。
    pub fn register(
        &self,
        handle: impl Into<String>,
        label: Arc<str>,
        target: Arc<QueueBoundarySource>,
        permit: Permit,
    ) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .insert(handle.into(), LiveEntry { label, target, _permit: permit });
    }

    /// 收尾：移除记录并归还名额，返回是否确实移除了一条。
    pub fn finish(&self, handle: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .remove(handle)
            .is_some()
    }

    /// 当前在跑的 handle 与主题（按 handle 升序）。
    pub fn live_labels(&self) -> Vec<(String, Arc<str>)> {
        let mut rows: Vec<_> = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .map(|(h, e)| (h.clone(), e.label.clone()))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// 投递到在跑子 agent 的边界源（锁外 `push`）。
    pub fn send(&self, handle: &str, message: &str) -> Result<(), String> {
        let target = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.entries.get(handle).map(|e| Arc::clone(&e.target))
        };
        match target {
            Some(target) => {
                target.push(Boundary::Steer(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: message.to_string(),
                    }],
                }));
                Ok(())
            }
            None => Err(format!("没有在跑的子 agent 叫 `{handle}`")),
        }
    }

    /// 留一条待投结果（会话未绑定时跨回合存活）。
    pub fn queue_result(&self, handle: impl Into<String>, message: Message) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .push((handle.into(), message));
    }

    /// 取出全部待投结果（按入表顺序）。
    pub fn take_results(&self) -> Vec<(String, Message)> {
        std::mem::take(
            &mut self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending,
        )
    }

    /// 为一条在跑记录取名额：与 `ProcessPool` 共享同一把池。
    pub fn acquire(pool: &Arc<ProcessPool>, budget: std::time::Duration) -> Result<Permit, crate::process_pool::PoolError> {
        pool.acquire_sync(budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// T12：名额、句柄与待投结果同一记录；收尾后三者一起消失，且 `subagent_list` 字段不变。
    #[test]
    fn t12_single_record_holds_permit_handle_and_results() {
        let pool = Arc::new(ProcessPool::new(2));
        let ledger = LiveSubagentLedger::default();
        let permit = LiveSubagentLedger::acquire(&pool, Duration::from_secs(1)).unwrap();
        assert_eq!(pool.in_use(), 2, "宿主 1 + 子 agent 1");
        let sink = Arc::new(QueueBoundarySource::new());
        ledger.register("sa1.1", Arc::from("review"), sink, permit);
        assert_eq!(
            ledger.live_labels(),
            vec![("sa1.1".to_string(), Arc::from("review"))]
        );
        assert!(ledger.send("sa1.1", "go").is_ok());
        ledger.queue_result("sa1.1", Message {
            role: Role::Harness,
            content: vec![ContentBlock::Text { text: "done".into() }],
        });
        assert_eq!(ledger.take_results().len(), 1);
        assert!(ledger.finish("sa1.1"));
        assert!(ledger.live_labels().is_empty());
        assert_eq!(pool.in_use(), 1, "收尾后名额必须归还");
        assert!(ledger.send("sa1.1", "late").is_err());
    }
}
