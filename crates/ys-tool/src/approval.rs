use async_trait::async_trait;

/// 审批决策
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// 允许执行
    Approved,
    /// 拒绝执行，附原因
    Denied { reason: String },
}

/// Tool 审批接口（async，支持 TUI 交互）
#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    /// 判断某个 tool call 是否需要审批
    fn needs_approval(&self, tool_name: &str, input: &serde_json::Value) -> bool;
    /// 请求用户审批
    async fn request_approval(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> ApprovalDecision;
}

/// 默认的 no-op 审批器 —— 放行全部操作
pub struct AutoApprove;

#[async_trait]
impl ApprovalHandler for AutoApprove {
    fn needs_approval(&self, _tool_name: &str, _input: &serde_json::Value) -> bool {
        false
    }
    async fn request_approval(
        &self,
        _tool_name: &str,
        _input: &serde_json::Value,
    ) -> ApprovalDecision {
        ApprovalDecision::Approved
    }
}

/// 多审批器串联：`needs_approval` 取任一，`request_approval` 按顺序问、首个 `Denied` 即一票否决。
pub struct ApprovalChain {
    handlers: Vec<Box<dyn ApprovalHandler>>,
}

impl ApprovalChain {
    pub fn new(handlers: Vec<Box<dyn ApprovalHandler>>) -> Self {
        Self { handlers }
    }
}

#[async_trait]
impl ApprovalHandler for ApprovalChain {
    fn needs_approval(&self, tool_name: &str, input: &serde_json::Value) -> bool {
        self.handlers
            .iter()
            .any(|h| h.needs_approval(tool_name, input))
    }

    async fn request_approval(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> ApprovalDecision {
        for handler in &self.handlers {
            if let ApprovalDecision::Denied { reason } =
                handler.request_approval(tool_name, input).await
            {
                return ApprovalDecision::Denied { reason };
            }
        }
        ApprovalDecision::Approved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auto_approve_needs_approval() {
        let approve = AutoApprove;
        assert!(!approve.needs_approval("bash", &serde_json::json!({})));
        assert!(!approve.needs_approval("any_tool", &serde_json::json!({"arg": 1})));
    }

    #[tokio::test]
    async fn test_auto_approve_always_approves() {
        let approve = AutoApprove;
        let result = approve
            .request_approval("bash", &serde_json::json!({}))
            .await;
        assert_eq!(result, ApprovalDecision::Approved);
    }

    /// 固定回答的审批器：用来验证链的 `any` 与一票否决；`calls` 记被问过几次。
    struct Fixed {
        needs: bool,
        deny: Option<&'static str>,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Fixed {
        fn new(needs: bool, deny: Option<&'static str>) -> Self {
            Self {
                needs,
                deny,
                calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl ApprovalHandler for Fixed {
        fn needs_approval(&self, _tool_name: &str, _input: &serde_json::Value) -> bool {
            self.needs
        }
        async fn request_approval(
            &self,
            _tool_name: &str,
            _input: &serde_json::Value,
        ) -> ApprovalDecision {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.deny {
                Some(reason) => ApprovalDecision::Denied {
                    reason: reason.to_string(),
                },
                None => ApprovalDecision::Approved,
            }
        }
    }

    fn chain(handlers: Vec<Fixed>) -> ApprovalChain {
        ApprovalChain::new(
            handlers
                .into_iter()
                .map(|h| Box::new(h) as Box<dyn ApprovalHandler>)
                .collect(),
        )
    }

    #[test]
    fn approval_chain_needs_approval_is_any() {
        let empty = chain(vec![]);
        assert!(!empty.needs_approval("bash", &serde_json::json!({})));

        let one = chain(vec![Fixed::new(false, None), Fixed::new(true, None)]);
        assert!(one.needs_approval("bash", &serde_json::json!({})));
    }

    #[tokio::test]
    async fn approval_chain_first_denied_vetoes() {
        let first = Fixed::new(true, Some("no"));
        let first_calls = first.calls.clone();
        let second = Fixed::new(true, None);
        let second_calls = second.calls.clone();
        let c = ApprovalChain::new(vec![Box::new(first), Box::new(second)]);
        let decision = c.request_approval("bash", &serde_json::json!({})).await;
        assert_eq!(
            decision,
            ApprovalDecision::Denied {
                reason: "no".to_string()
            }
        );
        assert_eq!(first_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            second_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "首个 Denied 后不得再问后续 handler（短路）"
        );

        let all_ok = chain(vec![Fixed::new(true, None), Fixed::new(true, None)]);
        assert_eq!(
            all_ok
                .request_approval("bash", &serde_json::json!({}))
                .await,
            ApprovalDecision::Approved
        );

        assert_eq!(
            chain(vec![])
                .request_approval("bash", &serde_json::json!({}))
                .await,
            ApprovalDecision::Approved
        );
    }
}
