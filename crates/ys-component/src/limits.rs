use super::CompactPolicy;
use std::time::Duration;

/// 同一批并发工具调用的默认上限；放在 `ys-component` 才能让 `RunLimits::default()` 引用到它。
pub const DEFAULT_MAX_PARALLEL_TOOLS: usize = 4;

/// 「闷头干活」提醒的默认阀值：连续 12 次工具调用无正文（实测最长等待 ≈ 3 分钟，未加此阀时曾出现连续 38 条 ≈ 9.4 分钟）。
pub const DEFAULT_NARRATION_SILENCE_TOOL_CALLS: usize = 12;

/// 回合内**累计工具调用数**阈值的应用默认值（A4）；库面默认是 `0`（关闭）⇒ 老调用方逐字节不变。
pub const DEFAULT_BATCH_NUDGE_AT_TOOL_CALLS: usize = 12;

/// 回合内轮数软提醒阈值的应用默认值（A6）；库面默认是 `0`（关闭）⇒ 老调用方逐字节不变。
pub const DEFAULT_SOFT_ROUND_ADVICE_AT: usize = 60;

/// 流中断重试次数的应用默认值（库面默认 `0` = 关闭，老调用方逐字节不变）；取 2 因单次重发仍可能撞上瞬时故障。
pub const DEFAULT_STREAM_INTERRUPT_RETRIES: u32 = 2;

/// 重复工具调用提醒阈值的应用默认值（回合内连续同形批数）；库面默认 `0`（关闭）⇒ 老调用方逐字节不变。
pub const DEFAULT_REPEAT_NUDGE_AT: usize = 3;

/// 一次 run 的执行限制
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct RunLimits {
    /// 每个 turn 中 model call（rounds）的最大次数
    pub max_rounds: u32,
    /// Bash 命令超时毫秒数（None = 无默认超时）
    pub bash_timeout: Option<u64>,
    /// model context window 大小（token）；默认 1M 是**兜底**，窗口估小会直接顶到服务端 400 报错。
    pub context_window: usize,
    /// context 压缩策略（阈值与保留预算；算法在 `ys-loop`）
    pub compaction: CompactPolicy,
    /// **每回合固定开销**的估算 token 数（system prompt + 工具表等不随会话增长、也不参与压缩的部分）；不加进压缩判定就**系统性晚触发**。
    pub fixed_prompt_tokens: usize,
    /// 同一批并发工具调用的上限（见 [`DEFAULT_MAX_PARALLEL_TOOLS`]）；只有 `BasicLoop` Step 9 的并行分支读它。
    pub max_parallel_tools: usize,
    /// **回合级**工具结果 token 总预算；超预算时 `ys-loop` 对**更早**的结果降级（头部截断 + 续读指针）。默认 `0` = 关闭。
    pub max_turn_tool_result_tokens: usize,
    /// 空响应是否**重试一次**：只产出思考、无正文也无工具调用时先催促重发，仍空才收为 `NoOutput`；重试消耗一个 round。
    pub retry_empty_response: bool,
    /// 「闷头干活」的阀值：本回合累计**连续**这么多次工具调用而模型没说话，就往下一轮补一条仅本轮可见的提醒。`0` = 关闭。
    pub narration_silence_tool_calls: usize,
    /// 主轮是否**关闭思考**；`None` = 不干预（默认），既有消费者行为不变。只覆盖主轮 —— 子 agent 继承父 `limits`。
    pub main_disable_thinking: Option<bool>,
    /// 流式中断后**重试整个模型轮**的次数上限（默认 `0`）；只对 `ModelError::Provider` 生效，且必须同时发 `ModelStreamDiscarded` 让消费端丢弃已渲染增量。
    pub stream_interrupt_retries: u32,
    /// 回合内**累计工具调用数**阈值（A4）：到阈值且当前 `tpr < 1.5` 时在下一轮请求末尾补一条批处理提醒，阈值触发后 ×2。
    pub batch_nudge_at_tool_calls: usize,
    /// 回合内轮数软提醒阈值（A6）：到阈值各提醒一次、阈值 ×2；每回合重置，不产生事件、不落 session。默认 `0` = 关闭。
    pub soft_round_advice_at: usize,
    /// 回合内**连续同形**工具调用批的阈值：达到后该批跳过不执行 + 下一轮补一条提醒；每回合重置、不落 session。默认 `0` = 关闭。
    pub repeat_nudge_at: usize,
    /// **收卷轮提示词**：到点（轮数或墙钟）时用**同一条工具表**再跑一次模型；保留 `tools` 是为不掉主调用的前缀缓存（多一次模型往返，只给一次机会）。
    pub final_report_prompt: Option<String>,
    /// **墙钟预算**（收卷轮之前），从回合开始计；与 [`max_rounds`](Self::max_rounds) 是**或**关系，默认 `None` = 不约束。
    pub wall_clock: Option<Duration>,
    /// **收卷轮的独立宽限**：进入收卷轮后墙钟预算再放宽这么多，否则刚好卡点的收卷轮会立刻被判超时。
    pub final_report_grace: Duration,
}

impl RunLimits {
    pub fn new(max_rounds: u32) -> Self {
        Self {
            max_rounds,
            ..Default::default()
        }
    }
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            max_rounds: 10,
            bash_timeout: None,
            context_window: 1_000_000,
            compaction: CompactPolicy::default(),
            // 0 是**承重**默认值：老调用方（不设该字段）的压缩行为逐字节不变。
            fixed_prompt_tokens: 0,
            max_parallel_tools: DEFAULT_MAX_PARALLEL_TOOLS,
            // 0 = 关闭回合级闸门 ⇒ 老调用方逐字节不变。
            max_turn_tool_result_tokens: 0,
            // true = 启用一次空响应重试；置 false 时行为与旧版一致。
            retry_empty_response: true,
            // 12：实测回测下全程只多 3 条提醒，最长静默 ≈ 3 分钟。
            narration_silence_tool_calls: DEFAULT_NARRATION_SILENCE_TOOL_CALLS,
            // None = 不干预 ⇒ 既有行为逐字节不变（主轮仍随 provider 默认思考）。
            main_disable_thinking: None,
            // 0 = 关闭 ⇒ 既有行为逐字节不变（客户端不重发已开始的流）。
            stream_interrupt_retries: 0,
            // 0 = 关闭（核心默认）⇒ 老调用方逐字节不变；app 侧显式设 12。
            batch_nudge_at_tool_calls: 0,
            // 0 = 关闭（核心默认）⇒ 老调用方逐字节不变；app 侧显式设 60。
            soft_round_advice_at: 0,
            // 0 = 关闭（核心默认）⇒ 老调用方逐字节不变；app 侧显式设 3。
            repeat_nudge_at: 0,
            // None = 到点直接收场（既有行为逐字节不变）；app 侧给子 agent 设 Some。
            final_report_prompt: None,
            // None = 不约束墙钟；既有行为逐字节不变。
            wall_clock: None,
            // ZERO = 无宽限；配 `wall_clock: None` 时完全无影响。
            final_report_grace: Duration::ZERO,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 新字段默认必须是 `0` —— 这是「既有压缩行为逐字节不变」的结构保证。
    #[test]
    fn fixed_prompt_tokens_defaults_to_zero() {
        assert_eq!(RunLimits::default().fixed_prompt_tokens, 0);
        assert_eq!(RunLimits::new(5).fixed_prompt_tokens, 0);
        assert_eq!(RunLimits::new(0).fixed_prompt_tokens, 0);
    }

    /// 该字段是**普通可写字段**：调用方能显式设成非零，别被默认值绑死。
    #[test]
    fn fixed_prompt_tokens_is_settable() {
        let limits = RunLimits {
            fixed_prompt_tokens: 9_600,
            ..Default::default()
        };
        assert_eq!(limits.fixed_prompt_tokens, 9_600);

        let mut assigned = RunLimits::new(5);
        assigned.fixed_prompt_tokens = 42;
        assert_eq!(assigned.fixed_prompt_tokens, 42);
    }

    /// N17：两个新字段的默认值必须钉死 —— `max_turn_tool_result_tokens == 0`（闸门关闭）、`retry_empty_response == true`（启用重试）。
    #[test]
    fn new_budget_fields_default_values() {
        assert_eq!(RunLimits::default().max_turn_tool_result_tokens, 0);
        assert_eq!(RunLimits::new(5).max_turn_tool_result_tokens, 0);
        assert!(RunLimits::default().retry_empty_response);
        assert!(RunLimits::new(5).retry_empty_response);
    }

    /// 两个新字段是**普通可写字段**，别被默认值绑死。
    #[test]
    fn new_budget_fields_are_settable() {
        let limits = RunLimits {
            max_turn_tool_result_tokens: 32_000,
            retry_empty_response: false,
            ..Default::default()
        };
        assert_eq!(limits.max_turn_tool_result_tokens, 32_000);
        assert!(!limits.retry_empty_response);

        let mut assigned = RunLimits::new(5);
        assigned.max_turn_tool_result_tokens = 1;
        assigned.retry_empty_response = false;
        assert_eq!(assigned.max_turn_tool_result_tokens, 1);
        assert!(!assigned.retry_empty_response);
    }

    /// A4 / A6 / 重复批的库面默认必须是 `0`（关闭）—— 这是「老调用方逐字节不变」的承重默认，app 侧才引用非零的应用默认常量。
    #[test]
    fn reminder_thresholds_default_to_zero() {
        assert_eq!(RunLimits::default().batch_nudge_at_tool_calls, 0);
        assert_eq!(RunLimits::default().soft_round_advice_at, 0);
        assert_eq!(RunLimits::default().repeat_nudge_at, 0);
        assert_eq!(RunLimits::new(5).batch_nudge_at_tool_calls, 0);
        assert_eq!(RunLimits::new(5).soft_round_advice_at, 0);
        assert_eq!(RunLimits::new(5).repeat_nudge_at, 0);
        // 应用默认常量供 app 侧引用，不得被核心默认吞掉。
        assert_eq!(DEFAULT_BATCH_NUDGE_AT_TOOL_CALLS, 12);
        assert_eq!(DEFAULT_SOFT_ROUND_ADVICE_AT, 60);
        assert_eq!(DEFAULT_REPEAT_NUDGE_AT, 3);
    }
}
