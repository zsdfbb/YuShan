//! 一次性「派发 subagent」能力：形状刻意窄，`ys-model` 依赖本 crate ⇒ 此处不得出现模型 / 会话类型。

use std::future::Future;
use std::pin::Pin;

use ys_core::{StopReason, Usage};
use ys_protocol::BoundarySource;

/// 子 agent 的用途：决定子 agent 的系统提示与工具集，不影响父回合。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SubagentMode {
    /// 通用派发：能读写，拿回摘要（默认）。
    #[default]
    General,
    /// 只读探索：调查并回报带 `文件:行号` 的结论，不给写工具。
    Explore,
    /// 自定义角色：按工作区里该名字的定义装配提示与工具表（名字由 app 侧解析，本 crate 不认）。
    Custom(String),
}

impl SubagentMode {
    /// 构造自定义角色模式（`name` 是角色目录名）。
    pub fn custom(name: &str) -> Self {
        Self::Custom(name.to_string())
    }
}

/// 一次派发的结果；**摘要已由实现方按预算硬截断** —— 截断责任在代码，不在提示词。
#[derive(Debug, Clone)]
pub struct SubagentOutcome {
    /// 给模型看的摘要（已截断到实现方选定的上限）。
    pub summary: String,
    /// 完整转录的**绝对路径**（落盘）；失败时若已写出部分内容也尽量给。
    pub artifact: Option<String>,
    /// 子 agent 的终止原因；非 `Completed` ⇒ 父侧得到 `is_error` 结果，但**父回合不失败**。
    pub stop_reason: StopReason,
    /// 非 `Completed` 时的**安全失败详情**（provider 报错原文等），实现方须硬上限截断。
    pub diagnostic: Option<String>,
    /// 子 agent 累计的 token 用量 —— 供父**上卷进 `TurnStats`**。
    pub usage: Usage,
}

/// 后台派发能力：`&str` 进 / 句柄出，结果经边界源回到会话；`ToolContext` 以 `&dyn` 持有 ⇒ 必须 object-safe。
pub trait SubagentRunner: Send + Sync {
    /// 后台派发：立刻返回句柄，结果自动注入会话（实现方推进 `Boundary::Deferred`）；`Err` = 启动失败，**绝不静默回退到父模型**。
    fn spawn(
        &self,
        _prompt: &str,
        _label: &str,
        _model: Option<&str>,
        _mode: SubagentMode,
        _boundary: Option<&dyn BoundarySource>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        Box::pin(async { Err("本实现不支持后台派发".to_string()) })
    }

    /// 向**仍在运行**的子 agent 投递一条消息；它在子 agent 的下一个轮边界被看到。
    fn send(&self, _handle: &str, _message: &str) -> Result<(), String> {
        Err("本实现不支持向子 agent 发送消息".to_string())
    }

    /// 当前**仍在运行**的子 agent：`(handle, label)`，按 handle 升序。派发前据它判断是否重复。
    fn live(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// 当前会话 id：`subagent_await` 与结果投递必须用同一口径，否则等待集合永不被核销。
    fn session_id(&self) -> String {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 空实现：全部方法走默认实现，代表「没有派发能力的实现方」这一最常见形态。
    struct NoDispatch;

    impl SubagentRunner for NoDispatch {}

    /// 没有派发能力的实现方必须能按**完整 6 形参**调用并拿到 `Err`，不得静默 `Ok`。
    #[tokio::test]
    async fn default_spawn_reports_unsupported_for_all_six_params() {
        let result = NoDispatch.spawn("任务", "标题", None, SubagentMode::General, None).await;
        let err = result.expect_err("默认实现必须报不支持，绝不静默 Ok");
        assert!(
            err.contains("不支持"),
            "错误正文应说明本实现不支持后台派发，实际为：{err}"
        );
    }

    /// object-safety 锚点：`ToolContext.subagent` 以 `&dyn` 持有它。
    #[tokio::test]
    async fn subagent_runner_is_object_safe_with_label_param() {
        let runner: Box<dyn SubagentRunner> = Box::new(NoDispatch);
        let result = runner.spawn("任务", "标题", None, SubagentMode::Explore, None).await;
        assert!(
            result.is_err(),
            "经 trait object 调用默认 spawn 仍应返回 Err，实际为：{result:?}"
        );
    }

    /// 没有派发能力的实现方没有在跑的 agent ⇒ 清单为空（不是「看不到」，是「确实没有」）。
    #[test]
    fn default_live_is_empty() {
        assert!(NoDispatch.live().is_empty());
    }

    /// `Custom` 的名字必须能往返比较；`Default` 仍是 `General`。
    #[test]
    fn custom_mode_roundtrips_and_default_is_general() {
        assert_eq!(SubagentMode::default(), SubagentMode::General);
        assert_eq!(
            SubagentMode::custom("reviewer"),
            SubagentMode::Custom("reviewer".into())
        );
        assert_ne!(
            SubagentMode::custom("reviewer"),
            SubagentMode::custom("scout")
        );
        assert_ne!(SubagentMode::custom("general"), SubagentMode::General);
        let mode = SubagentMode::custom("reviewer");
        assert_eq!(mode.clone(), mode, "Clone 必须等值（已去 Copy）");
    }
}
