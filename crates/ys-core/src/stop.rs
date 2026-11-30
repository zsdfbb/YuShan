use serde::{Deserialize, Serialize};

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    Completed,
    MaxRounds,
    Cancelled,
    /// 模型输出被输出预算截断（provider 的 finish_reason 为 length/max_tokens）。
    Truncated,
    /// 模型调用**失败**（provider 侧错误）；与 `Cancelled` 必须分开 —— 取消是用户意图，本变体是故障，合并会把真故障埋在「用户取消」里。
    Failed,
    /// 模型本轮**没有产出可见文本、也没有工具调用**（例如只输出了思考）；一次性模式据此返回非零退出码。
    NoOutput,
}
