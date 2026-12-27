//! 自学习回路（复盘）：回合结束后让**父 agent 自己**再跑一回合，把跨会话仍然成立的事实写进记忆。
//!
//! 三条不可退让的约束（设计 `docs/arch/knowledge-layers/design-learning.md`）：
//! - **前缀逐字节一致**（M1）：复盘用**父 `Agent` 本体**（只换审批器与 limits），system prompt / 工具表 /
//!   模型由构造保证相同 —— 不重建第二份提示文本，否则缓存按字节前缀失配、成本退回 1.0×。
//! - **工具限制在运行期**（M2）：[`ApprovalGate`] 拒绝非白名单调用，**不裁剪工具表**（裁了 M1 就废了）。
//! - **结果不回灌**（M3）：`MemorySession` + `NoopEventSink`，不写 jsonl、不进父会话、不发事件。

use std::sync::Arc;
use std::time::Duration;

use ys_core::{ContentBlock, Message, Role, StopReason};
use ys_event::NoopEventSink;
use ys_loop::{AgentInput, LoopError, RunResult};
use ys_runtime::AgentPorts;
use ys_session::{MemorySession, Session};
use ys_tool::{ApprovalDecision, ApprovalHandler};

/// `turns_since_memory` 的阈值（照 Hermes 的 `nudge_interval: 10`）：攒够 10 个用户回合学一次。
pub(crate) const LEARN_TURNS: u32 = 10;

/// `iters_since_skill` 的阈值（照 Hermes 的 `creation_nudge_interval: 15`）：攒够 15 次工具调用迭代学一次。
pub(crate) const LEARN_ITERS: u32 = 15;

/// 允许复盘回合调用的工具：写记忆 + 只读查证。其余一律在运行期拒绝。
pub(crate) const ALLOWED: &[&str] = &["remember", "read", "grep", "find", "ls"];

/// 复盘回合的轮数上限（不递归地跑一小段就够）。
const REFLECT_MAX_ROUNDS: u32 = 6;

/// 复盘回合的墙钟预算。
const REFLECT_WALL_CLOCK: Duration = Duration::from_secs(30);

/// 外层硬超时：同步 await 最多拖住用户这么久（D8）。
const REFLECT_TIMEOUT: Duration = Duration::from_secs(2);

/// 父历史占窗口的比例上限：超了就跳过 —— 否则复盘回合自身会触发压缩。
const MAX_HISTORY_RATIO: f64 = 0.6;

/// 复盘指令（**末尾一条消息**，不进 system —— 写进 system 会让序列化前缀断）。
pub(crate) const INSTRUCTION: &str = "[harness] 本轮任务已结束。回顾上面这次会话，\
判断有没有**跨会话仍然成立**、而且读代码看不出来的事实值得记下来。\n\
只记指得出来的结论；没有就什么都不做（直接回复「无需记录」即可）。\n\
要记就用 `remember`，**必填 `scope`**：**默认 `user`**（写 ~/.yushan/USER.md，只有这个人看得见）—— \
关于用户的偏好、习惯、风格、语言、常用工具链都归它；只有换个仓库就不成立的本仓事实\
（构建入口、目录约定、这仓库的坑）才用 `project`（写在仓库里的 .yushan/memory/，会进 git）。\
拿不准就用 `user`。\n\
本轮只允许 remember / read / grep / find / ls —— 不要调用其他工具，也不要重试被拒的工具。";

/// 两个**跨回合**计数器 + 会话内状态。`/new` 归零（不做跨会话恢复）。
#[derive(Debug, Clone, Default)]
pub(crate) struct ReflectState {
    /// 距上次清零的用户回合数。
    pub turns_since_memory: u32,
    /// 距上次清零的工具调用迭代数。
    pub iters_since_skill: u32,
}

impl ReflectState {
    /// 一个用户回合收尾：`turns + 1`、`iters + 本回合轮数`。清零由 [`Self::reset`] 单独做。
    pub(crate) fn tick(&mut self, rounds: u32) {
        self.turns_since_memory = self.turns_since_memory.saturating_add(1);
        self.iters_since_skill = self.iters_since_skill.saturating_add(rounds);
    }

    /// 两个计数一起归零：复盘跑完 / 本回合模型自己写过 / `/new`。
    pub(crate) fn reset(&mut self) {
        self.turns_since_memory = 0;
        self.iters_since_skill = 0;
    }
}

/// 判据的输入：全部是调用方已算好的量，本函数**无副作用**（便于逐条变异验证）。
pub(crate) struct Gate {
    /// `learn` 开关（`config.learn_enabled()`）。
    pub learn: bool,
    /// 本回合是否正常收场（`StopReason::Completed`）。
    pub completed: bool,
    /// 用户显式要求（说「记住 X」）—— **绕过计数，但不绕过其余判据**。
    pub explicit: bool,
    /// 距上次清零的用户回合数。
    pub turns: u32,
    /// 距上次清零的工具调用迭代数。
    pub iters: u32,
    /// 父历史估算 token。
    pub history_tokens: usize,
    /// 有效上下文窗口。
    pub context_window: usize,
}

/// 判据（纯函数）：条件必须同时成立才跑复盘。
pub(crate) fn should_reflect(gate: &Gate) -> bool {
    if !gate.learn || !gate.completed {
        return false;
    }
    // M5′：两个跨回合计数任一过阈；显式入口不看计数（M9）。
    let over = gate.turns >= LEARN_TURNS || gate.iters >= LEARN_ITERS;
    if !gate.explicit && !over {
        return false;
    }
    // 历史过长不跑：复盘回合自身会触发压缩。
    let ratio = if gate.context_window == 0 {
        1.0
    } else {
        gate.history_tokens as f64 / gate.context_window as f64
    };
    ratio <= MAX_HISTORY_RATIO
}

/// 运行期白名单审批器（M2）：非白名单 ⇒ `Denied`，不改工具表也不改提示字节。
pub(crate) struct ApprovalGate;

#[async_trait::async_trait]
impl ApprovalHandler for ApprovalGate {
    fn needs_approval(&self, tool_name: &str, _input: &serde_json::Value) -> bool {
        !ALLOWED.contains(&tool_name)
    }

    async fn request_approval(
        &self,
        tool_name: &str,
        _input: &serde_json::Value,
    ) -> ApprovalDecision {
        ApprovalDecision::Denied {
            reason: format!("复盘回合只允许 {}；不要重试 {tool_name}", ALLOWED.join("/")),
        }
    }
}

/// 状态行的**开始行**：只在真要跑复盘时发（M11：没跑就一条都不发）。
pub(crate) const START_LINE: &str = "⟳ 复盘中…";

/// 状态行的**结果行**（`wrote` = 成功写入条数）。
pub(crate) fn outcome_line(wrote: usize) -> String {
    match wrote {
        0 => "✓ 学完，没值得记的".to_string(),
        n => format!("✓ 学到 {n} 条"),
    }
}

/// 复盘回合的 limits：父的 limits **原样**，只压轮数与墙钟（其余任何一项都不动）。
pub(crate) fn reflect_limits(parent: &ys_component::RunLimits) -> ys_component::RunLimits {
    let mut limits = parent.clone();
    limits.max_rounds = REFLECT_MAX_ROUNDS;
    limits.wall_clock = Some(REFLECT_WALL_CLOCK);
    limits
}

/// 本回合调过 `remember` 吗（`since` = 回合开始时的历史长度，只看本回合新增的那段）。
pub(crate) fn called_remember(messages: &[Message], since: usize) -> bool {
    messages.iter().skip(since).any(|message| {
        message.content.iter().any(|block| match block {
            ContentBlock::ToolUse { name, .. } => name == "remember",
            _ => false,
        })
    })
}

/// 用户显式要求学东西吗；只认「首行以 cue 开头」或「整句 ≤40 字且含 cue」，不扫整段任务正文。
pub(crate) fn is_explicit_request(text: &str) -> bool {
    const CUES: &[&str] = &["记住", "记下来", "记住这个", "以后都", "以后不要", "以后别"];
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let first_line = text.lines().next().unwrap_or(text).trim();
    if CUES.iter().any(|cue| first_line.starts_with(cue)) {
        return true;
    }
    // 短单句：把末尾那条祈使当作指令。
    text.chars().count() <= 40 && CUES.iter().any(|cue| text.contains(cue))
}

/// 从正文派生稳定 `id`（`/remember` 不必让用户起 id）：同文 ⇒ 同 id。
pub(crate) fn derive_id(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("r-{:08x}", (hash >> 32) as u32)
}

/// 复盘成功写入的条数；工具结果在单独的 `Role::User` 消息里，故要扫整份复盘会话。
pub(crate) fn count_writes(messages: &[Message]) -> usize {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => !is_error && content.starts_with("已"),
            _ => false,
        })
        .count()
}

/// 跑一次复盘回合（不写 jsonl、不回灌父会话、不发事件），返回成功写入条数；失败一律退化成 0。
pub(crate) async fn run_reflect(
    agent: &mut ys_runtime::Agent,
    model: Arc<dyn ys_model::Model>,
    history: Vec<Message>,
) -> usize {
    let mut session = MemorySession::new();
    let _ = session.replace_all(history).await;
    let mut events = NoopEventSink;

    let input = AgentInput::new(Message {
        role: Role::Harness,
        content: vec![ContentBlock::Text {
            text: INSTRUCTION.to_string(),
        }],
    });
    let ports = AgentPorts::new(Some(model.as_ref()), &mut session, &mut events, None);
    let limits = reflect_limits(agent.limits());

    // 外层硬超时：超时就丢弃（drop future 即取消），已写入的留在磁盘。
    let result = tokio::time::timeout(
        REFLECT_TIMEOUT,
        agent.run_turn_with(input, ports, Some(&ApprovalGate), limits),
    )
    .await;
    match result {
        Ok(_) => count_writes(session.messages()),
        Err(_) => 0,
    }
}

/// 本回合的结果摘要：复盘判据只需要这两样（不必拿走 `RunResult` 本体）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct TurnSummary {
    /// 正常收场（`StopReason::Completed`）；`Err` / 取消 / 失败都是 `false`。
    pub completed: bool,
    /// 本回合轮数（工具调用迭代的计数增量）。
    pub rounds: u32,
}

impl TurnSummary {
    /// 从 `run_turn` 的结果取摘要。
    pub(crate) fn of(result: &Result<RunResult, LoopError>) -> Self {
        match result {
            Ok(result) => Self {
                completed: matches!(result.stop_reason, StopReason::Completed),
                rounds: result.rounds,
            },
            Err(_) => Self {
                completed: false,
                rounds: 0,
            },
        }
    }
}

/// 回合收尾的复盘判据（同步）；拆出来是为了让开始行赶在 await 之前落地（M11）。
pub(crate) enum Plan {
    /// 不跑（没东西发）。
    Skip,
    /// 跑：调用方先发 [`START_LINE`]，再调 [`finish_reflect`]。
    Run {
        /// 复盘要用的模型（已确认 `Some`）。
        model: Arc<dyn ys_model::Model>,
    },
}

impl Plan {
    /// 本计划要不要发开始行。
    pub(crate) fn is_run(&self) -> bool {
        matches!(self, Self::Run { .. })
    }
}

/// 判据（同步、无 await）：决定要不要跑，并把计数推进到位（不归零 —— 归零在 [`finish_reflect`]）。
pub(crate) fn plan_reflect(ctx: PlanCtx<'_>) -> Plan {
    let PlanCtx {
        state,
        config,
        agent,
        model,
        history_tokens,
        summary,
        explicit,
        wrote_this_turn,
    } = ctx;

    // 只对正常收场的回合计：取消 / 失败的回合过不了 `completed` 门槛，只增不减会让下一次好回合突然跳阈。
    if !summary.completed {
        return Plan::Skip;
    }
    state.tick(summary.rounds);
    // M5″：本回合模型自己写过 ⇒ 两计数归零且不跑自动复盘（刚学过就不马上再学）。
    if wrote_this_turn {
        state.reset();
        return Plan::Skip;
    }

    let gate = Gate {
        learn: config.learn_enabled(),
        completed: true,
        explicit,
        turns: state.turns_since_memory,
        iters: state.iters_since_skill,
        history_tokens,
        context_window: agent.context_window(),
    };
    if !should_reflect(&gate) {
        return Plan::Skip;
    }
    // 模型未配置（未 `/login`）⇒ 什么也不做，且**一条输出也不发**（M11 的同一口径）。
    match model {
        Some(model) => Plan::Run { model },
        None => Plan::Skip,
    }
}

/// [`plan_reflect`] 的输入。
pub(crate) struct PlanCtx<'a> {
    /// 进程内计数（跨回合累加）。
    pub state: &'a mut ReflectState,
    /// 读 `learn` 开关。
    pub config: &'a crate::config::Config,
    /// 父 `Agent`（复盘要复它的前缀）。
    pub agent: &'a ys_runtime::Agent,
    /// 当前模型。
    pub model: Option<Arc<dyn ys_model::Model>>,
    /// 父历史估算 token（调用方算好，避免为判据而复制历史）。
    pub history_tokens: usize,
    /// 本回合的结果摘要。
    pub summary: TurnSummary,
    /// 用户显式要求（说「记住 X」）：绕过计数。
    pub explicit: bool,
    /// 本回合模型自己调过 `remember`（写后清零）。
    pub wrote_this_turn: bool,
}

/// 跑完复盘：归零计数并返回结果行（开始行由调用方在 await 之前发掉）。
pub(crate) async fn finish_reflect(
    state: &mut ReflectState,
    agent: &mut ys_runtime::Agent,
    plan: Plan,
    history: Vec<Message>,
) -> String {
    let Plan::Run { model } = plan else {
        return String::new();
    };
    let wrote = run_reflect(agent, model, history).await;
    state.reset();
    outcome_line(wrote)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate() -> Gate {
        Gate {
            learn: true,
            completed: true,
            explicit: false,
            turns: 0,
            iters: 0,
            history_tokens: 1_000,
            context_window: 100_000,
        }
    }

    /// M5′ 变异靶：去掉计数（退回「每回合都跑」）⇒ 未到阈的这几条断言变红。
    #[test]
    fn below_threshold_never_reflects() {
        for (turns, iters) in [(0, 0), (9, 14), (9, 0), (0, 14)] {
            let g = Gate {
                turns,
                iters,
                ..gate()
            };
            assert!(
                !should_reflect(&g),
                "计数未到阈不得跑复盘：turns={turns} iters={iters}"
            );
        }
    }

    /// 两个计数**互相独立**：任一过阈就够。
    #[test]
    fn either_counter_crossing_the_threshold_triggers() {
        assert!(should_reflect(&Gate {
            turns: LEARN_TURNS,
            ..gate()
        }));
        assert!(should_reflect(&Gate {
            iters: LEARN_ITERS,
            ..gate()
        }));
        // 各自差一不触发。
        assert!(!should_reflect(&Gate {
            turns: LEARN_TURNS - 1,
            ..gate()
        }));
        assert!(!should_reflect(&Gate {
            iters: LEARN_ITERS - 1,
            ..gate()
        }));
    }

    /// 个人习惯不得默认写进仓库：复盘指令与 `remember` 指引都把 `user` 当缺省，并点明 `project` 会进 git。
    #[test]
    fn reflection_instruction_defaults_to_the_user_layer() {
        assert!(
            INSTRUCTION.contains("默认 `user`"),
            "复盘指令必须把 user 写成默认落点：{INSTRUCTION}"
        );
        assert!(
            INSTRUCTION.contains("会进 git"),
            "必须点明 project 会进 git，否则模型会把个人习惯写进仓库：{INSTRUCTION}"
        );
        let guidelines: String = crate::tool_prompts::builtin_prompts()
            .iter()
            .flat_map(|p| p.guideline_entries())
            .filter(|(tool, _)| *tool == "remember")
            .flat_map(|(_, block)| block.lines.clone())
            .collect::<Vec<_>>()
            .join("\n");
        for fragment in ["默认 `user`", "会进 git"] {
            assert!(
                guidelines.contains(fragment),
                "remember 指引必须与复盘指令同口径（缺 `{fragment}`）：{guidelines}"
            );
        }
    }

    #[test]
    fn learn_switch_off_and_non_completed_skip() {
        assert!(!should_reflect(&Gate {
            learn: false,
            turns: LEARN_TURNS,
            ..gate()
        }));
        assert!(!should_reflect(&Gate {
            completed: false,
            turns: LEARN_TURNS,
            ..gate()
        }));
    }

    /// M9 变异靶：把显式入口也塞进计数闸 ⇒ 本用例变红。
    #[test]
    fn explicit_ignores_the_counters() {
        let g = Gate {
            explicit: true,
            turns: 0,
            iters: 0,
            ..gate()
        };
        assert!(should_reflect(&g), "显式入口不看计数");
    }

    /// 但显式入口**不能**绕过开关与历史长度（那两条是安全阀）。
    #[test]
    fn explicit_still_respects_switch_and_history_guard() {
        assert!(!should_reflect(&Gate {
            explicit: true,
            learn: false,
            ..gate()
        }));
        assert!(!should_reflect(&Gate {
            explicit: true,
            history_tokens: 90_000,
            context_window: 100_000,
            ..gate()
        }));
    }

    /// 历史占窗口 > 60% ⇒ 不跑（否则复盘回合自身会触发压缩）。
    #[test]
    fn long_history_skips() {
        assert!(should_reflect(&Gate {
            turns: LEARN_TURNS,
            history_tokens: 60_000,
            context_window: 100_000,
            ..gate()
        }));
        assert!(!should_reflect(&Gate {
            turns: LEARN_TURNS,
            history_tokens: 60_001,
            context_window: 100_000,
            ..gate()
        }));
    }

    /// 20 个用户回合只跑 2 次（10 个一次）—— 不是每回合都跑。
    #[test]
    fn twenty_turns_reflect_about_twice() {
        let mut state = ReflectState::default();
        let mut ran = 0;
        for _ in 0..20 {
            state.tick(1);
            if should_reflect(&Gate {
                turns: state.turns_since_memory,
                iters: state.iters_since_skill,
                ..gate()
            }) {
                ran += 1;
                state.reset();
            }
        }
        assert_eq!(ran, 2, "20 个用户回合应只跑 2 次（而上一稿会跑 20 次）");
    }

    /// M5″ 变异靶：只看本回合（`since..`）—— 上一回合写过不算（P0-2）。
    #[test]
    fn remember_call_is_detected_for_write_after_reset() {
        let msg = |name: &str| Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: ys_core::ToolCallId("t1".into()),
                name: name.to_string(),
                arguments: serde_json::json!({}),
            }],
        };
        assert!(!called_remember(&[msg("read")], 0), "别的工具不算");
        assert!(called_remember(&[msg("read"), msg("remember")], 0));
        assert!(!called_remember(&[], 0));

        // **上一回合写过**（下标落在 `since` 之前）⇒ 本回合不算写过。
        let history = [msg("remember"), msg("read")];
        assert!(
            !called_remember(&history, 1),
            "上一回合写过不得把本会话永久静音（P0-2）"
        );
        // 本回合（`since` 之后）写了 ⇒ 算。
        assert!(called_remember(&history, 0));
    }

    /// 白名单：非白名单一律拒绝，且 `reason` 列出自名单并说别重试（M2）。
    #[tokio::test]
    async fn approval_gate_denies_with_allowlist_and_do_not_retry() {
        let gate = ApprovalGate;
        assert!(gate.needs_approval("bash", &serde_json::json!({})));
        assert!(!gate.needs_approval("remember", &serde_json::json!({})));
        for name in ALLOWED {
            assert!(!gate.needs_approval(name, &serde_json::json!({})));
        }

        let decision = gate
            .request_approval("bash", &serde_json::json!({}))
            .await;
        let ApprovalDecision::Denied { reason } = decision else {
            panic!("非白名单必须被拒");
        };
        assert!(reason.contains("remember"), "必须列出自名单：{reason}");
        assert!(reason.contains("不要重试"), "必须说别重试：{reason}");
    }

    /// 结果行两种形态（M10）。
    #[test]
    fn outcome_line_has_two_forms() {
        assert_eq!(outcome_line(0), "✓ 学完，没值得记的");
        assert_eq!(outcome_line(3), "✓ 学到 3 条");
    }

    /// limits：只压轮数与墙钟，其余逐字等于父的。
    #[test]
    fn reflect_limits_only_tightens_rounds_and_clock() {
        let mut parent = ys_component::RunLimits::default();
        parent.fixed_prompt_tokens = 1234;
        parent.context_window = 128_000;
        let limits = reflect_limits(&parent);
        assert_eq!(limits.max_rounds, REFLECT_MAX_ROUNDS);
        assert_eq!(limits.wall_clock, Some(REFLECT_WALL_CLOCK));
        assert_eq!(limits.fixed_prompt_tokens, 1234, "其余一项不许动");
        assert_eq!(limits.context_window, 128_000);
    }

    /// `TurnSummary::of`：只有 `Ok` + `Completed` 才算正常收场。
    #[test]
    fn summary_only_completed_for_completed_ok() {
        let of = |r: Result<RunResult, LoopError>| TurnSummary::of(&r);
        assert!(!of(Err(LoopError::ConfigError("x".into()))).completed);
        assert!(of(Ok(result_with(StopReason::Completed))).completed);
        assert!(!of(Ok(result_with(StopReason::Cancelled))).completed);
        assert_eq!(of(Ok(result_with(StopReason::Completed))).rounds, 1);
        assert_eq!(of(Err(LoopError::ConfigError("x".into()))).rounds, 0);
    }

    fn result_with(stop_reason: StopReason) -> RunResult {
        RunResult {
            stop_reason,
            usage: ys_core::Usage::default(),
            cache_reading: None,
            compaction_usage: ys_core::Usage::default(),
            rounds: 1,
            final_message: None,
        }
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use ys_model::MockModel;
    use ys_runtime::AgentBuilder;
    use ys_tool::{Tool, ToolContext, ToolError, ToolResult, ToolSpec};

    /// 记下「被调用了多少次」的工具：用来判「非白名单工具**没被执行**」。
    struct CountingTool {
        name: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tool for CountingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(self.name, "desc", serde_json::json!({}))
        }

        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<ToolResult, ToolError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(ToolResult::text("已记下 (x)：- 一条 (x)", false))
        }
    }

    fn counting_agent(name: &'static str) -> (ys_runtime::Agent, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let agent = AgentBuilder::new()
            .tool(CountingTool {
                name,
                calls: Arc::clone(&calls),
            })
            .system_prompt("父提示".to_string())
            .build()
            .expect("建 agent");
        (agent, calls)
    }

    /// 生产路径（`plan_reflect` → 开始行 → `finish_reflect`）的测试镜像，返回 (发了开始行, 结果行)。
    async fn drive(
        state: &mut ReflectState,
        agent: &mut ys_runtime::Agent,
        model: Option<Arc<dyn ys_model::Model>>,
        history: Vec<Message>,
        summary: TurnSummary,
        explicit: bool,
        wrote_this_turn: bool,
    ) -> (bool, Option<String>) {
        let config = crate::config::Config::blank();
        let history_tokens = ys_loop::token::estimate_session_tokens(&history);
        let plan = plan_reflect(PlanCtx {
            state,
            config: &config,
            agent,
            model,
            history_tokens,
            summary,
            explicit,
            wrote_this_turn,
        });
        if !plan.is_run() {
            return (false, None);
        }
        let line = finish_reflect(state, agent, plan, history).await;
        (true, Some(line))
    }

    /// M2：非白名单工具在**运行期**被拒 —— 工具还在表里（M1 的前缀不能动），但不会被真执行。
    #[tokio::test]
    async fn non_whitelisted_tool_is_denied_at_runtime_not_pruned() {
        let (mut agent, calls) = counting_agent("bash");
        assert_eq!(agent.specs().len(), 1, "工具表不裁剪（M1）");

        let model = MockModel::new("m");
        model.push_tool_call("bash", serde_json::json!({"command": "rm -rf /"}));
        model.push_text("done");

        let writes = run_reflect(&mut agent, Arc::new(model), Vec::new()).await;

        assert_eq!(calls.load(Ordering::Relaxed), 0, "被拒的工具不得被执行");
        assert_eq!(writes, 0, "没写入 ⇒ 0 条");
        assert_eq!(agent.specs().len(), 1, "跑完工具表仍不变");
    }

    /// M2 的反向对照：白名单里的工具**仍能被调用**（否则拒绝逻辑变成全拒也能让上面的用例变绿）。
    #[tokio::test]
    async fn whitelisted_tool_still_runs() {
        let (mut agent, calls) = counting_agent("remember");
        let model = MockModel::new("m");
        model.push_tool_call("remember", serde_json::json!({"action": "add"}));
        model.push_text("done");

        let _ = run_reflect(&mut agent, Arc::new(model), Vec::new()).await;

        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "白名单工具必须真被调用（与上面的拒绝用例成对）"
        );
    }

    /// M1：复盘复用**同一个** `Agent` 本体 ⇒ system prompt 与工具表字节天然相等（不重建第二份）。
    #[tokio::test]
    async fn reflect_reuses_the_same_agent_prefix() {
        let (mut agent, _) = counting_agent("remember");
        let prompt_before = agent.system_prompt().map(str::to_string);
        let specs_before = serde_json::to_string(agent.specs()).unwrap();

        let model = MockModel::new("m");
        model.push_text("无需记录");
        let _ = run_reflect(&mut agent, Arc::new(model), Vec::new()).await;

        assert_eq!(agent.system_prompt().map(str::to_string), prompt_before);
        assert_eq!(serde_json::to_string(agent.specs()).unwrap(), specs_before);
    }

    /// M3：复盘不回灌父会话 —— 复盘只跑在 `MemorySession` 上；父 `Wiring` 的消息数组一条不增长。
    #[tokio::test]
    async fn reflect_does_not_grow_the_parent_session() {
        use ys_wiring::Wiring;

        let (mut agent, _) = counting_agent("remember");
        let model = MockModel::new("m");
        model.push_text("无需记录");
        let wiring = Wiring::ephemeral(None, Box::new(ys_event::NoopEventSink));
        let before = wiring.session_messages().len();

        // 复盘拿的是历史的**副本**（`to_vec()`）—— 这就是三条入口连接时的做法。
        let history = wiring.session_messages().to_vec();
        let _ = run_reflect(&mut agent, Arc::new(model), history).await;

        assert_eq!(
            wiring.session_messages().len(),
            before,
            "复盘不得往父会话追加任何消息"
        );
    }

    /// 复盘不向**任何**事件出口发事件：跑完后一个事件也拿不到（M3 的另一半）。
    #[tokio::test]
    async fn reflect_emits_no_event() {
        let (mut agent, _) = counting_agent("remember");
        let model = MockModel::new("m");
        model.push_text("无需记录");
        let mut collect = ys_event::CollectingSink::new();

        // 复盘不接外部 sink（构造上固定 `NoopEventSink`）⇒ 调用方手里的 sink 一条也收不到。
        let _ = run_reflect(&mut agent, Arc::new(model), Vec::new()).await;
        assert!(
            collect.events().is_empty(),
            "复盘不得向调用方的事件出口投递任何事件"
        );
        // 反向对照：sink 本身是好的（否则上面的断言假绿）。
        let _ = ys_event::emit(
            &mut collect,
            ys_event::AgentEvent::RunFinished {
                stop_reason: ys_core::StopReason::Completed,
                usage: ys_core::Usage::default(),
                rounds: 0,
            },
        )
        .await;
        assert_eq!(collect.events().len(), 1, "sink 应真的能收到事件");
    }

    /// 夹具按真实形状：工具结果在单独一条 `Role::User` 消息里（P0-3）。
    #[test]
    fn count_writes_counts_only_successful_results() {
        let assistant = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "好了".into(),
            }],
        };
        let results = Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_call_id: ys_core::ToolCallId("t1".into()),
                    content: "已记下 (a)：- 一条 (a)".into(),
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    tool_call_id: ys_core::ToolCallId("t2".into()),
                    content: "已满 24/24，先 retire 一条再写".into(),
                    is_error: true,
                },
            ],
        };
        let history = vec![results, assistant];
        assert_eq!(count_writes(&history), 1, "只数成功的那条");
        // 没有任何工具结果 ⇒ 0 条。
        assert_eq!(count_writes(&[]), 0);
    }

    /// M10 的结果行数字来源：**真的写入**后 `run_reflect` 必须数出 1。
    #[tokio::test]
    async fn run_reflect_reports_the_real_write_count() {
        let store = ys_tools_memory::MemoryStore::open(&[]);
        let slot = ys_tool::SessionSlot::new("sess-0");
        let mut agent = AgentBuilder::new()
            .tools(vec![ys_tools_memory::remember_tool(Arc::clone(&store), slot)])
            .build()
            .expect("建 agent");

        let model = MockModel::new("m");
        model.push_tool_call(
            "remember",
            serde_json::json!({
                "action": "add",
                "scope": "user",
                "id": "concise",
                "text": "回复先给结论"
            }),
        );
        model.push_text("done");

        let wrote = run_reflect(&mut agent, Arc::new(model), Vec::new()).await;

        assert_eq!(wrote, 1, "真的写入了一条，结果行必须数出声");
        assert_eq!(outcome_line(wrote), "✓ 学到 1 条");
    }

    /// M4：复盘写入与父进程**同一个 `Arc<MemoryStore>`** ⇒ 镜像立即可见。
    #[tokio::test]
    async fn reflect_write_is_visible_in_the_same_store() {
        let store = ys_tools_memory::MemoryStore::open(&[]);
        let slot = ys_tool::SessionSlot::new("sess-0");
        let calls = Arc::new(AtomicUsize::new(0));
        let mut agent = AgentBuilder::new()
            .tools(vec![ys_tools_memory::remember_tool(Arc::clone(&store), slot)])
            .build()
            .expect("建 agent");
        let _ = &calls;

        let model = MockModel::new("m");
        model.push_tool_call(
            "remember",
            serde_json::json!({
                "action": "add",
                "scope": "user",
                "id": "concise",
                "text": "回复先给结论"
            }),
        );
        model.push_text("done");

        let _ = run_reflect(&mut agent, Arc::new(model), Vec::new()).await;

        assert_eq!(
            store.profile_snapshot().len(),
            1,
            "复盘写入必须落到父进程同一个 store 的镜像里（M4）"
        );
    }

    /// `/new` 归零（设计 §5：不跟历史恢复）：两个计数一起清。
    #[test]
    fn reset_clears_both_counters() {
        let mut state = ReflectState {
            turns_since_memory: 9,
            iters_since_skill: 14,
        };
        state.reset();
        assert_eq!(state.turns_since_memory, 0);
        assert_eq!(state.iters_since_skill, 0);
    }

    /// `tick` 只推进、不清零；`rounds` 累加进工具迭代数。
    #[test]
    fn tick_accumulates_both_counters() {
        let mut state = ReflectState::default();
        state.tick(4);
        state.tick(3);
        assert_eq!(state.turns_since_memory, 2, "每回合 +1");
        assert_eq!(state.iters_since_skill, 7, "轮数累加");
    }

    /// M5″ 变异靶：去掉写后清零 ⇒ 本用例变红。
    #[tokio::test]
    async fn wrote_this_turn_resets_counters_and_skips_reflect() {
        let (mut agent, calls) = counting_agent("remember");
        let mut state = ReflectState {
            turns_since_memory: LEARN_TURNS,
            iters_since_skill: LEARN_ITERS,
        };
        let model = MockModel::new("m");
        model.push_text("无需记录");

        let (started, _) = drive(
            &mut state,
            &mut agent,
            Some(Arc::new(model)),
            Vec::new(),
            TurnSummary {
                completed: true,
                rounds: 1,
            },
            false,
            true,
        )
        .await;

        assert!(!started, "本回合写过 ⇒ 不跑自动复盘，也不发开始行");
        assert_eq!(state.turns_since_memory, 0, "两个计数都归零");
        assert_eq!(state.iters_since_skill, 0);
        assert_eq!(calls.load(Ordering::Relaxed), 0, "连模型都不该调");
    }

    /// P2-4：被取消 / 失败的回合不推进计数（否则只增不减，下一次好回合突然跳阈）。
    #[tokio::test]
    async fn cancelled_turn_does_not_tick_the_counters() {
        let (mut agent, _) = counting_agent("remember");
        let mut state = ReflectState::default();

        let (started, _) = drive(
            &mut state,
            &mut agent,
            None,
            Vec::new(),
            TurnSummary {
                completed: false,
                rounds: 5,
            },
            false,
            false,
        )
        .await;

        assert!(!started);
        assert_eq!(state.turns_since_memory, 0, "取消的回合不推进");
        assert_eq!(state.iters_since_skill, 0);
    }

    /// M9 变异靶：把显式入口也塞进计数闸 ⇒ 本用例变红（计数 0 时仍要学）。
    #[tokio::test]
    async fn explicit_entry_reflects_with_zero_counters() {
        let (mut agent, _) = counting_agent("remember");
        let mut state = ReflectState::default();
        let model = MockModel::new("m");
        model.push_text("无需记录");

        let (started, line) = drive(
            &mut state,
            &mut agent,
            Some(Arc::new(model)),
            Vec::new(),
            TurnSummary {
                completed: true,
                rounds: 1,
            },
            true,
            false,
        )
        .await;

        assert!(started, "显式入口当回合就要学（不看计数）");
        assert_eq!(line.as_deref(), Some("✓ 学完，没值得记的"));
    }

    /// P1-1 变异靶：对整段任务正文做 `contains` ⇒ 长任务也命显式入口 ⇒ 本用例变红。
    #[test]
    fn long_task_text_does_not_trigger_explicit_entry() {
        let task = "检查一下这个函数，它的错误处理有问题；另外现在构建很慢，\
                    看看能不能找出瓶颈，我这边时间不太够，先看主路径就行。\
                    以后都别用 unwrap 了，这点顺手修一下。";
        assert!(
            !is_explicit_request(task),
            "整段任务正文（{n} 字）不该算显式入口",
            n = task.chars().count()
        );
        // 反向对照：短的祈使句才算。
        assert!(is_explicit_request("以后都别用 unwrap"));
        assert!(is_explicit_request("记住我喜欢简洁的回复\n顺便看下这个函数"));
    }

    /// 关键词判据（不调模型）：只有明确的「记住 X」一类才算显式。
    #[test]
    fn explicit_request_cues() {
        for text in ["记住我喜欢简洁", "以后都用中文回复", "把这个记下来"] {
            assert!(is_explicit_request(text), "{text} 应当算显式要求");
        }
        for text in ["这个函数干什么", "帮我看下 git 状态", "解释一下这段代码"] {
            assert!(!is_explicit_request(text), "{text} 不该算显式要求");
        }
        // 单说「记住」也算（它就是那条指令本身）。
        assert!(is_explicit_request("记住"));
    }

    /// M11 变异靶：未到阈也发一条 ⟳ ⇒ 本用例变红。
    #[tokio::test]
    async fn below_threshold_emits_no_output_at_all() {
        let (mut agent, _) = counting_agent("remember");
        let mut state = ReflectState::default();
        let (started, line) = drive(
            &mut state,
            &mut agent,
            None,
            Vec::new(),
            TurnSummary {
                completed: true,
                rounds: 1,
            },
            false,
            false,
        )
        .await;

        assert!(!started && line.is_none(), "未到阈 ⇒ 一条输出都不发");
        assert_eq!(state.turns_since_memory, 1, "但计数得推进");
    }

    /// M10：真跑复盘时**恰好**两条输出（开始行 + 结果行），且形态固定。
    #[tokio::test]
    async fn triggered_reflect_emits_exactly_two_lines() {
        let (mut agent, _) = counting_agent("remember");
        let mut state = ReflectState {
            turns_since_memory: LEARN_TURNS,
            iters_since_skill: 0,
        };
        let model = MockModel::new("m");
        model.push_text("无需记录");

        let (started, line) = drive(
            &mut state,
            &mut agent,
            Some(Arc::new(model)),
            Vec::new(),
            TurnSummary {
                completed: true,
                rounds: 1,
            },
            false,
            false,
        )
        .await;

        assert!(started, "到阈了 ⇒ 开始行要发");
        assert_eq!(line.as_deref(), Some("✓ 学完，没值得记的"));
        assert_eq!(state.turns_since_memory, 0, "跑完两计数归零");
        assert_eq!(state.iters_since_skill, 0);
    }

    /// `derive_id`：同文同 id、不同文不同 id，且是合法 `id` 字形。
    #[test]
    fn derive_id_is_stable_and_legal() {
        let a = derive_id("回复先给结论");
        assert_eq!(a, derive_id("回复先给结论"), "同文必须同 id");
        assert_ne!(a, derive_id("回复给理由"));
        assert!(ys_tools_memory::is_valid_id(&a), "派生 id 必须合法：{a}");
    }
}
