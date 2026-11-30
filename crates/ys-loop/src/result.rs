use ys_core::{Message, StopReason, Usage};

/// 单次 agent turn 的结果
pub struct RunResult {
    pub stop_reason: StopReason,
    pub usage: Usage,
    /// 本回合缓存读数 `(hit, miss)`，逐轮累加，不可由 `usage` 派生；`None` = 无轮上报。
    pub cache_reading: Option<(u32, u32)>,
    /// 本回合**成功**压缩的累加消耗，与 `usage` 并列而不属于它，且不含失败压缩。
    pub compaction_usage: Usage,
    pub rounds: u32,
    pub final_message: Option<Message>,
}
