use super::{AgentInput, AgentLoop, LoopError, ModelSummarizer, RunResult};
use crate::compact;
use crate::turn_budget;
use async_trait::async_trait;
use futures_util::StreamExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use ys_component::RuntimeContext;
use ys_core::{
    ContentBlock, MediaAttachment, Message, Role, StopReason, ThinkingOverride,
    ToolResult as CoreToolResult, Usage,
};
use ys_event::{AdviceKind, AgentEvent, RoundPurpose, emit};
use ys_model::{FinishReason, ModelEvent, ModelEventSink, ModelRequest};
use ys_protocol::Boundary;
use ys_tool::{Tool, ToolContext, ToolError, ToolRegistry};

const MAX_CONSECUTIVE_ERRORS: u32 = 3;

/// 被截断的那批工具调用的回喂话术：必须点明「没执行、别以为成功了」并给出下一步。
const TRUNCATED_TOOL_NOTICE: &str = "工具调用未被执行：模型响应被输出 token 限制截断。\
     减小负载重新发出这个调用，或把它拆成多次调用。";

/// 空响应的一次性催促话术；只在「无正文、无工具调用、未被内容过滤」时发一次，仍空才收 NoOutput。
const EMPTY_RETRY_PROMPT: &str = "你没有产出任何可见内容（既无正文也无工具调用）。\
     现在请回复：要么给出答案，要么发起一次工具调用 —— 不要只输出推理。";

/// 纯文本被截断后续写一次的催促话术（回喂为一条 `User` 消息）：截断只代表这一轮没说完，不是回合结束。
const TRUNCATED_CONTINUE_PROMPT: &str = "你的上一个回复被输出 token \
     上限截断，还没说完 —— 这不是回合结束。从你停下的地方接着写；\
     不要重复已经说过的内容。若是本来要发一个工具调用，现在就发（太大就减小负载）。";/// 「闷头干活」提醒（补进下一轮请求、不落 session）：点名连续调用次数与往返代价，只要一句话且禁止扩写。
const NARRATION_NUDGE_PROMPT: &str = "你已经连着发了好几次工具调用，中间没对用户说一句话。\
     每次调用都要花一整趟模型往返，所以沉默并不会让这件事变快 —— \
     只是让用户看着什么都没发生。在你下一次工具调用之前，写一句话（最多 120 个字符）\
     告诉用户你现在在做什么。就一句话 —— 不要解释理由，也不要复述已经找到的东西。";

/// A4 批处理提醒（补进下一轮请求、不落 session）；纯常量不插值，末尾 `把有依赖的步骤分开。` 是必需句。
const BATCH_NUDGE_PROMPT: &str = "Harness 提示：本回合已经发了很多次工具调用，而大多数消息里只带了一个。\
     每条消息都是一整趟模型往返。如果接下来几次查找彼此独立，\
     就把它们放进一条消息或一次调用 —— `read` 接受 `paths=[...]`，`grep` 接受 `paths=[...]`，\
     相互独立的只读调用一起发出时会并行执行。把有依赖的步骤分开。";

/// A6 轮数软提醒：补进下一轮请求（不落 session、不中断回合），只要求汇报进展或收敛。
const SOFT_ROUND_ADVICE: &str = "Harness 提示：本回合已经跑了很多轮还没收敛。\
     若你还在探索，停下来汇报：做完了什么、卡在哪里、需要用户给什么。\
     不要不告诉用户现状就一直试探。";

/// 重复工具调用提醒（补进下一轮请求、不落 session）：点名同一调用已被跳过，要求换做法或汇报。
const REPEAT_NUDGE_PROMPT: &str = "Harness 提示：你在连续几轮里重复了相同的工具调用（参数也一样），\
     所以这一批没有执行。不要再发同一个调用 —— 改参数、换一个工具，\
     或汇报你找到了什么、卡在了什么上。重复一次不会得到不同的结果。";

/// 被跳过的重复工具调用回喂的错误结果：必须点明没执行且已跳过，给出下一步。
const REPEAT_TOOL_NOTICE: &str = "工具调用已跳过：与之前那几批完全相同。它没有被执行，\
     也不会被执行 —— 改参数、换一个工具，或停下来汇报你发现了什么。";

/// A4 批处理提醒计数推进：累计调用数到阈值且 `tpr < 1.5` 则返回 `true` 并把阈值翻倍。
fn advance_batch_nudge(
    calls: usize,
    rounds: u32,
    cumulative: &mut usize,
    threshold: &mut usize,
) -> bool {
    *cumulative = cumulative.saturating_add(calls);
    if *threshold == 0 || *cumulative < *threshold {
        return false;
    }
    // tpr < 1.5 ⇔ cumulative * 2 < rounds * 3；用 u64 相乘避免溢出。
    if (*cumulative as u64) * 2 < (rounds as u64) * 3 {
        *threshold = threshold.saturating_mul(2);
        true
    } else {
        false
    }
}

/// 一次工具调用的超时预算：工具声明值优先 → 否则 `limits.bash_timeout` → 否则 300s。
fn tool_budget(tool: &dyn Tool, limits: &ys_component::RunLimits) -> Duration {
    tool.timeout()
        .unwrap_or_else(|| Duration::from_secs(limits.bash_timeout.unwrap_or(300)))
}

/// 收卷轮的触发原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinalReportCause {
    /// 撞 `max_rounds`。
    MaxRounds,
    /// 撞 `wall_clock`。
    WallClock,
}

/// 判定本回合是否到点；与「到点后收卷还是切断」分开，否则未配提示词的调用方会失去 `max_rounds`。
fn deadline_reached(
    limits: &ys_component::RunLimits,
    rounds: u32,
    elapsed: Duration,
) -> Option<FinalReportCause> {
    // 轮数先判：两者同时到点时，`MaxRounds` 是更贴切的归因（它才是硬上限）。
    if rounds >= limits.max_rounds {
        return Some(FinalReportCause::MaxRounds);
    }
    match limits.wall_clock {
        // `final_report_grace` 是给收卷轮自己的宽限：否则刚进入收卷轮就会立刻被判超时。
        Some(budget) if elapsed >= budget + limits.final_report_grace => {
            Some(FinalReportCause::WallClock)
        }
        _ => None,
    }
}

/// 把一批待执行工具调用折成重复检测的签名（`crate::repeat` 的纯函数）；`subagent_await` 幂等且会主动结束回合，不参与跳过。
fn repeat_signature(tool_calls: &[PendingCall]) -> Option<String> {
    if tool_calls.iter().any(|call| call.name == "subagent_await") {
        return None;
    }
    let refs: Vec<(&str, &serde_json::Value)> = tool_calls
        .iter()
        .map(|call| (call.name.as_str(), &call.args))
        .collect();
    crate::repeat::batch_signature(&refs)
}

/// 轮边界拉取的**结果**。
enum BoundaryDrain {
    /// 没有待处理的边界消息。
    Empty,
    /// 至少取到一条 `Steer` / `Deferred` —— 已 append 进会话并发出对应事件。
    Consumed,
    /// 命中 `Abort`：调用方须以 `Cancelled` 收场。
    Aborted,
}

/// 轮边界：拉取插话/后台结果/手动压缩/中止（保持入队顺序、不增 rounds）；收场前也必须调一次，否则收尾窗口的插话会静默消失。
async fn drain_boundary(
    ctx: &mut RuntimeContext<'_>,
    rounds: u32,
    compaction: &mut Usage,
) -> Result<BoundaryDrain, LoopError> {
    // 先克隆 `Arc` 再循环：`Compact` 要 `&mut ctx`，继续借用 `ctx.boundary` 会冲突。
    let Some(boundary) = ctx.boundary.clone() else {
        return Ok(BoundaryDrain::Empty);
    };
    let mut consumed = false;
    while let Some(bnd) = boundary.take() {
        match bnd {
            Boundary::Steer(msg) => {
                ctx.session
                    .append(msg.clone())
                    .await
                    .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
                emit(ctx.events, AgentEvent::UserMessage { message: msg })
                    .await
                    .map_err(LoopError::Event)?;
                consumed = true;
            }
            // 与 `Steer` 同一条处理路径，但事件必须是 `DeferredResult`，否则 UI 会画成用户说的话。
            Boundary::Deferred { handle, message } => {
                ctx.session
                    .append(message.clone())
                    .await
                    .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
                emit(ctx.events, AgentEvent::DeferredResult { handle, message })
                    .await
                    .map_err(LoopError::Event)?;
                consumed = true;
            }
            // 手动 `/compact` 不设 `consumed`：压缩不带来新的模型输入，设了会让收场路径空跑一轮。
            Boundary::Compact => {
                run_compaction(ctx, rounds, compaction).await?;
            }
            Boundary::Abort => return Ok(BoundaryDrain::Aborted),
        }
    }
    Ok(if consumed {
        BoundaryDrain::Consumed
    } else {
        BoundaryDrain::Empty
    })
}

/// 执行一次压缩（自动触发与 `/compact` 共用）：不判阈值，失败时 session 一个字节都不动。
async fn run_compaction(
    ctx: &mut RuntimeContext<'_>,
    rounds: u32,
    compaction: &mut Usage,
) -> Result<bool, LoopError> {
    let policy = &ctx.limits.compaction;
    let window = ctx.limits.context_window;
    let fixed = ctx.limits.fixed_prompt_tokens;
    let messages = ctx.session.messages();
    let Some(plan) = compact::plan(messages, policy, window, fixed) else {
        return Ok(false);
    };
    match compact::execute(
        messages,
        &plan,
        ctx.model,
        policy,
        fixed,
        // **活对话的 system**（B4）：与主调用逐字相同 ⇒ 命中 KV cache。
        ctx.system_prompt.as_deref(),
    )
    .await
    {
        Ok(outcome) => {
            // 成本先于写回上报（写回失败不能丢已真实消耗的摘要 token）；`RunFinished.usage` 不含压缩，故另立字段。
            *compaction = compaction.clone() + outcome.usage.clone();
            emit(
                ctx.events,
                AgentEvent::RoundUsage {
                    purpose: RoundPurpose::Compaction,
                    // 压缩发生在 `RoundStarted` 之前 ⇒ 记它正在准备的下一轮，与 `RoundStarted.round` 同口径。
                    round: rounds.saturating_add(1),
                    usage: outcome.usage,
                },
            )
            .await
            .map_err(LoopError::Event)?;
            // 写回由**调用方**做（`execute` 不持有 session，评审 R3）。
            ctx.session
                .replace_all(outcome.messages)
                .await
                .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
            emit(
                ctx.events,
                AgentEvent::ContextCompacted {
                    estimated_tokens_before: outcome.estimated_tokens_before,
                    estimated_tokens_after: outcome.estimated_tokens_after,
                    summarized: outcome.summarized,
                    kept: outcome.kept,
                },
            )
            .await
            .map_err(LoopError::Event)?;
            Ok(true)
        }
        Err(e) => {
            // B-3：失败 ⇒ session 一个字节都不动，本轮照常继续（绝不 clear + 占位符）。
            emit(
                ctx.events,
                AgentEvent::ContextCompactionFailed {
                    reason: e.to_string(),
                },
            )
            .await
            .map_err(LoopError::Event)?;
            Ok(false)
        }
    }
}

/// Step 9b 的调度单元：`Parallel` 是连续并发安全段（段内保序），`Serial` 是单工具串行屏障，两段不得与它重叠。
#[derive(Debug, PartialEq)]
enum Segment {
    Parallel(Vec<usize>),
    Serial(usize),
}

/// 串行调用该不该跳过：中止（永久）或插话（待消费）—— 两者都不执行、不发 `ToolCall` 事件。
fn skip_reason(boundary: Option<&dyn ys_protocol::BoundarySource>) -> Option<CoreToolResult> {
    let boundary = boundary?;
    if boundary.is_aborted() {
        return Some(CoreToolResult::text("工具未执行：本回合已取消", true));
    }
    if boundary.has_pending_steer() {
        return Some(CoreToolResult::text("工具未执行：已被用户插话打断", false));
    }
    None
}

/// 把待执行工具切成「连续只读段 + 串行屏障」；边界定在 `pending` 上，registry 未命中归非安全（需自成段以回喂 not found）。
fn split_segments(
    pending: &[usize],
    tool_calls: &[PendingCall],
    registry: &ToolRegistry,
) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    let mut run: Vec<usize> = Vec::new();

    let flush = |run: &mut Vec<usize>, segments: &mut Vec<Segment>| {
        if !run.is_empty() {
            segments.push(Segment::Parallel(std::mem::take(run)));
        }
    };

    for &i in pending {
        let safe = registry
            .get(&tool_calls[i].name)
            .is_some_and(|t| t.is_concurrency_safe());
        if safe {
            run.push(i);
        } else {
            flush(&mut run, &mut segments);
            segments.push(Segment::Serial(i));
        }
    }
    flush(&mut run, &mut segments);
    segments
}

/// 执行一次工具调用并把所有错误形态映射成 `ToolResult`；串行与并行都走这里，错误语义逐字相同。
async fn call_one(
    tool: &dyn Tool,
    tool_name: String,
    args: serde_json::Value,
    tool_ctx: ToolContext<'_>,
    budget: Duration,
) -> CoreToolResult {
    match tokio::time::timeout(budget, tool.call(args, tool_ctx)).await {
        Ok(Ok(r)) => r,
        Ok(Err(ToolError::Execution(msg))) => CoreToolResult::text(msg, true),
        Ok(Err(ToolError::InvalidInput(msg))) => {
            CoreToolResult::text(format!("输入无效：{msg}"), true)
        }
        Ok(Err(ToolError::PermissionDenied(msg))) => {
            CoreToolResult::text(format!("权限被拒：{msg}"), true)
        }
        Ok(Err(ToolError::Timeout(msg))) => CoreToolResult::text(format!("工具超时：{msg}"), true),
        Ok(Err(e)) => CoreToolResult::text(e.to_string(), true),
        Err(_elapsed) => CoreToolResult::text(
            // 保留「超时」语义（模型靠它判断工具是不是挂了）。
            format!("工具 '{tool_name}' 超时（预算 {budget:?}）"),
            true,
        ),
    }
}

/// 回合级累计账务：终局 `RunResult` 由它与 `stop_reason` / `final_message` 拼出。
#[derive(Clone, Default)]
struct TurnState {
    rounds: u32,
    total_usage: Usage,
    cache_reading: Option<(u32, u32)>,
    compaction_usage: Usage,
}

impl TurnState {
    /// 发终局 `RunFinished` 并交出 `RunResult`；`stop_reason` 同时进事件与结果，须先克隆再 move。
    async fn finish(
        &self,
        events: &mut dyn ys_event::EventSink,
        stop_reason: StopReason,
        final_message: Option<Message>,
    ) -> Result<RunResult, LoopError> {
        emit(
            events,
            AgentEvent::RunFinished {
                stop_reason: stop_reason.clone(),
                usage: self.total_usage.clone(),
                rounds: self.rounds,
            },
        )
        .await
        .map_err(LoopError::Event)?;
        Ok(RunResult {
            stop_reason,
            usage: self.total_usage.clone(),
            cache_reading: self.cache_reading,
            compaction_usage: self.compaction_usage.clone(),
            rounds: self.rounds,
            final_message,
        })
    }
}

/// 一轮的推进结论。
enum RoundFlow {
    /// 回主循环继续下一轮。
    Continue,
    /// 回合已收场。
    Return(RunResult),
}

/// 一次模型调用的结果：`Err` 已发 `RunFailed`，调用方直接上抛。
enum ModelOutcome {
    Response(ys_model::ModelResponse),
    /// 中止：`RunFinished` 已发，直接交出该结果。
    Finished(RunResult),
    Failed(LoopError),
}

/// 待执行的一次工具调用。
struct PendingCall {
    id: ys_core::ToolCallId,
    name: String,
    args: serde_json::Value,
}

/// 「闷头干活」提醒的回合内状态。
struct NarrationState {
    threshold: usize,
    silent_tool_calls: usize,
    nudge: bool,
}

/// A4 批处理提醒的回合内状态。
struct BatchNudgeState {
    next_at: usize,
    cumulative_tool_calls: usize,
    nudge: bool,
    /// 置 `nudge` 时的阈值：触发当下就被翻倍，须当场存旧值供 `AdviceInjected.threshold` 上报。
    threshold: Option<usize>,
}

/// A6 轮数软提醒的回合内状态。
struct SoftRoundState {
    next_at: usize,
    advice: bool,
    /// 置 `advice` 时用的阈值（翻倍前的值），供 `AdviceInjected.threshold` 用。
    threshold: Option<usize>,
}

/// 一次性的重试闸：空响应催促、纯文本截断续写各只能放行一次。
struct RetryGates {
    empty_retried: bool,
    truncated_continued: bool,
    /// 空产出催促的那一轮要关掉思考：推理模型把输出预算全花在思考上时正文一个字都写不出来，同一份请求重发只会再空一次。
    empty_retry_thinking_off: bool,
}

/// 回合内不进 `RunResult` 的全部状态：提醒账务、一次性闸、收卷轮标记与连续错误计数。
struct TurnScratch {
    /// 收卷轮状态：只进一次 —— 收卷轮保留原工具表，模型仍可能发工具调用，无此闸则上限形同虚设。
    final_report: Option<FinalReportCause>,
    /// 墙钟起点：回合开始处取一次，之后只读。`wall_clock: None` 时永不使用。
    turn_started: Instant,
    /// 「闷头干活」计数：本回合连续多少次工具调用而无正文；只有 harness 数得出。阀值 0 = 关闭。
    narration: NarrationState,
    /// A4 批处理提醒：累计调用数到阈值且 `tpr < 1.5` 才触发并翻倍阈值；阈值 0 = 关闭。
    batch: BatchNudgeState,
    /// A6 轮数软提醒：到阈值后在下一轮请求末尾补一条，触发后阈值 ×2（每回合重置）；不落 session、不中断回合，0 = 关闭。
    soft: SoftRoundState,
    /// 重复工具调用批：到阈值后该批跳过不执行并补一条提醒（每回合重置、不落 session），0 = 关闭。
    repeat: crate::repeat::RepeatTracker,
    gates: RetryGates,
    /// 回合级工具输出闸门的下界锚：必须在 Step 2 append 用户消息之前取，否则用户消息会被当可降级对象。
    turn_start: usize,
    consecutive_errors: HashMap<String, u32>,
}

impl TurnScratch {
    fn new(ctx: &RuntimeContext<'_>) -> Self {
        Self {
            final_report: None,
            turn_started: Instant::now(),
            narration: NarrationState {
                threshold: ctx.limits.narration_silence_tool_calls,
                silent_tool_calls: 0,
                nudge: false,
            },
            batch: BatchNudgeState {
                next_at: ctx.limits.batch_nudge_at_tool_calls,
                cumulative_tool_calls: 0,
                nudge: false,
                threshold: None,
            },
            soft: SoftRoundState {
                next_at: ctx.limits.soft_round_advice_at,
                advice: false,
                threshold: None,
            },
            repeat: crate::repeat::RepeatTracker::new(ctx.limits.repeat_nudge_at),
            gates: RetryGates {
                empty_retried: false,
                truncated_continued: false,
                empty_retry_thinking_off: false,
            },
            turn_start: ctx.session.messages().len(),
            consecutive_errors: HashMap::new(),
        }
    }
}

mod steps {
    use super::*;

    impl BasicLoop {
        /// Step 4：到点检查 —— 已在收卷轮则无条件收场；未到点则继续；首次到点且配了 `final_report_prompt` 则转为收卷轮，否则原样切断。
        pub(super) async fn enter_round_or_finish(
            ctx: &mut RuntimeContext<'_>,
            state: &TurnState,
            final_report: &mut Option<FinalReportCause>,
            turn_started: Instant,
        ) -> Result<Option<RunResult>, LoopError> {
            let reached = final_report
                .or_else(|| deadline_reached(&ctx.limits, state.rounds, turn_started.elapsed()));
            if let Some(cause) = reached {
                // 1 或 3-未配：直接收场。只有「首次到点 **且** 配了提示词」才放行。
                let enter_final_report =
                    final_report.is_none() && ctx.limits.final_report_prompt.is_some();
                if !enter_final_report {
                    let stop_reason = match cause {
                        FinalReportCause::MaxRounds => StopReason::MaxRounds,
                        // 墙钟到点不是故障也不是用户取消，但本仓无专门的预算变体，故取 `Cancelled`（与子 agent watchdog 同口径）。
                        FinalReportCause::WallClock => StopReason::Cancelled,
                    };
                    return Ok(Some(state.finish(ctx.events, stop_reason, None).await?));
                }
                // 首次到点 ⇒ 本轮转为收卷轮，往下走正常的请求组装。
                *final_report = Some(cause);
            }
            Ok(None)
        }

        /// Step 4b：自动压缩触发判定；`plan()` 是纯同步函数、不碰 model，且必须留在 Step 6 的 `complete` 之前（否则会消费测试里的 MockModel 队列）。
        pub(super) async fn auto_compact_if_needed(
            ctx: &mut RuntimeContext<'_>,
            rounds: u32,
            compaction: &mut Usage,
        ) -> Result<(), LoopError> {
            let policy = &ctx.limits.compaction;
            let window = ctx.limits.context_window;
            // 每回合固定开销每次请求都要重发、会话里数不到，但真实占着窗口 ⇒ 判定必须算进去，否则压缩系统性晚触发。
            let fixed = ctx.limits.fixed_prompt_tokens;
            let estimated = crate::token::estimate_session_tokens(ctx.session.messages());
            let trigger = policy.trigger_at(window);

            // `fixed >= trigger` ⇒ 直接跳过压缩：固定开销永远压不掉，硬压只会每轮空转并白烧一次摘要调用；此早退只属于自动路径。
            if fixed < trigger && estimated + fixed > trigger {
                run_compaction(ctx, rounds, compaction).await?;
            }
            Ok(())
        }

        /// 补一条仅本轮可见的提醒消息并上报 `AdviceInjected`。
        pub(super) async fn inject_advice(
            events: &mut dyn ys_event::EventSink,
            messages: &mut Arc<Vec<Message>>,
            rounds: u32,
            kind: AdviceKind,
            text: String,
            threshold: Option<usize>,
        ) -> Result<(), LoopError> {
            Arc::make_mut(messages).push(Message {
                role: Role::User,
                content: vec![ContentBlock::Text { text }],
            });
            emit(
                events,
                AgentEvent::AdviceInjected {
                    kind,
                    round: rounds,
                    threshold,
                },
            )
            .await
            .map_err(LoopError::Event)?;
            Ok(())
        }

        /// Step 5：组装本轮 `ModelRequest`，按 `final_report > repeat > narration > A4 > A6` 至多注入一条提醒；收卷轮指令优先且作废其余提醒。
        #[allow(clippy::too_many_arguments)]
        pub(super) async fn build_round_request(
            ctx: &mut RuntimeContext<'_>,
            rounds: u32,
            final_report: Option<FinalReportCause>,
            repeat: &mut crate::repeat::RepeatTracker,
            narration: &mut NarrationState,
            batch: &mut BatchNudgeState,
            soft: &mut SoftRoundState,
            empty_retry_thinking_off: bool,
        ) -> Result<ModelRequest, LoopError> {
            let tools = ctx.registry.shared_specs();
            // 提醒只影响本轮请求、不落 session；优先级 `narration > A4 > A6`，每轮至多一条，未选中的保留到下一轮。
            let mut request_messages = ctx.session.shared_messages();
            // 收卷轮指令优先级最高且作废三条提醒：同形保留 tools 以保前缀缓存，多带它们只会稀释「现在交卷」。
            if let Some(cause) = final_report {
                let hint = match cause {
                    FinalReportCause::MaxRounds => "本任务的回合预算已耗尽",
                    FinalReportCause::WallClock => "本任务的时间预算已耗尽",
                };
                let text = format!(
                    "{}\n\nHarness 提示：{hint}。现在停止调查 —— 不要再调用任何工具。\
                     汇报你已找到的内容：先回答问题，然后列出你手上的具体发现\
                     （file:line 与事实），并点名任何你没能确认的部分。这是你的最终回答。",
                    ctx.limits
                        .final_report_prompt
                        .as_deref()
                        .unwrap_or_default()
                );
                // 收卷轮是无条件注入（预算已到点），归因看终局的 `stop_reason`。
                Self::inject_advice(
                    ctx.events,
                    &mut request_messages,
                    rounds,
                    AdviceKind::FinalReport,
                    text,
                    None,
                )
                .await?;
                narration.nudge = false;
                batch.nudge = false;
                soft.advice = false;
            } else if let Some(threshold) = repeat.take_nudge() {
                Self::inject_advice(
                    ctx.events,
                    &mut request_messages,
                    rounds,
                    AdviceKind::Repeat,
                    REPEAT_NUDGE_PROMPT.to_string(),
                    Some(threshold),
                )
                .await?;
            } else if narration.nudge {
                // narration 到阀后把计数清零（不翻倍），故 `silence_threshold` 全程不变，直接读即本次触发值。
                let threshold = Some(narration.threshold);
                Self::inject_advice(
                    ctx.events,
                    &mut request_messages,
                    rounds,
                    AdviceKind::Narration,
                    NARRATION_NUDGE_PROMPT.to_string(),
                    threshold,
                )
                .await?;
                narration.nudge = false;
            } else if batch.nudge {
                let threshold = batch.threshold;
                Self::inject_advice(
                    ctx.events,
                    &mut request_messages,
                    rounds,
                    AdviceKind::Batch,
                    BATCH_NUDGE_PROMPT.to_string(),
                    threshold,
                )
                .await?;
                batch.nudge = false;
            } else if soft.advice {
                let threshold = soft.threshold;
                Self::inject_advice(
                    ctx.events,
                    &mut request_messages,
                    rounds,
                    AdviceKind::SoftRound,
                    SOFT_ROUND_ADVICE.to_string(),
                    threshold,
                )
                .await?;
                soft.advice = false;
            }
            Ok(ModelRequest {
                messages: request_messages,
                tools,
                system: ctx.system_prompt.clone(),
                boundary: ctx.boundary.clone(),
                // 主轮思考开关：`None` = 不干预；只改开关不改强度（强度冻在 model 实例里）。空产出催促轮也关一次 —— 只靠同一份请求重发，把输出预算全花在思考上的模型会再空一次。
                thinking: (ctx
                    .limits
                    .main_disable_thinking
                    .is_some_and(|want_off| want_off)
                    || empty_retry_thinking_off)
                    .then(ThinkingOverride::off),
                ..Default::default()
            })
        }

        /// Step 6：调用 model；`stream_interrupt_retries` 的流中断重试必须先发 `ModelStreamDiscarded` 让消费端丢掉已收增量，会话未 append 故幂等。
        pub(super) async fn call_model_with_retries(
            ctx: &mut RuntimeContext<'_>,
            state: &TurnState,
            request: &ModelRequest,
        ) -> Result<ModelOutcome, LoopError> {
            let mut stream_retries_left = ctx.limits.stream_interrupt_retries;
            let response = loop {
                let mut forwarder = Forwarder { sink: ctx.events };
                match ctx.model.complete(request.clone(), &mut forwarder).await {
                    // 只对 `StreamInterrupted` 重试：`Provider` 已含适配器退避耗尽，整梯重来会把预算乘一遍。
                    Err(ys_model::ModelError::StreamInterrupted(reason))
                        if stream_retries_left > 0 =>
                    {
                        stream_retries_left -= 1;
                        // 告知消费端本轮已发出的流式增量作废，重发从头开始；`reason` 原样带错误文本供归因。
                        emit(ctx.events, AgentEvent::ModelStreamDiscarded { reason })
                            .await
                            .map_err(LoopError::Event)?;
                        continue;
                    }
                    other => break other,
                }
            };
            Self::settle_model_response(ctx, state, response).await
        }

        /// 把模型调用结果分流：正常响应、中止（先 append partial 再收场）、失败（先发 `RunFailed`）。
        pub(super) async fn settle_model_response(
            ctx: &mut RuntimeContext<'_>,
            state: &TurnState,
            response: Result<ys_model::ModelResponse, ys_model::ModelError>,
        ) -> Result<ModelOutcome, LoopError> {
            match response {
                Ok(response) => Ok(ModelOutcome::Response(response)),
                // 中止**不是故障** ⇒ 不发 `RunFailed`，以 `Cancelled` 收场。
                Err(ys_model::ModelError::Cancelled { partial }) => {
                    let total_usage = state.total_usage.clone();
                    let rounds = state.rounds;
                    // 顺序不可颠倒：先追加部分输出再收场，否则消费端已认为回合结束 ⇒ 部分输出丢失。
                    let final_message = partial.clone();
                    if let Some(partial) = partial {
                        ctx.session
                            .append(partial)
                            .await
                            .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
                    }
                    emit(
                        ctx.events,
                        AgentEvent::RunFinished {
                            stop_reason: StopReason::Cancelled,
                            usage: total_usage.clone(),
                            rounds,
                        },
                    )
                    .await
                    .map_err(LoopError::Event)?;
                    Ok(ModelOutcome::Finished(RunResult {
                        stop_reason: StopReason::Cancelled,
                        usage: total_usage,
                        cache_reading: state.cache_reading,
                        compaction_usage: state.compaction_usage.clone(),
                        rounds,
                        final_message,
                    }))
                }
                Err(e) => {
                    // 返回错误前先发 RunFailed（终止事件不变量）；同步闭包内无法 await，故 emit 提到闭包外。
                    let _ = emit(
                        ctx.events,
                        AgentEvent::RunFailed {
                            error: e.to_string(),
                        },
                    )
                    .await;
                    Ok(ModelOutcome::Failed(LoopError::Model(e)))
                }
            }
        }

        /// Step 7：累计本轮 usage 与缓存读数并上报 `RoundUsage`。
        pub(super) async fn record_round_usage(
            ctx: &mut RuntimeContext<'_>,
            state: &mut TurnState,
            usage: &Usage,
        ) -> Result<(), LoopError> {
            // 先复制本轮 usage 再累加：`RoundUsage` 上报单轮消耗，`total_usage` 是回合累计。
            let round_usage = usage.clone();
            if let Some((hit, miss)) = round_usage.cache_split() {
                state.cache_reading = Some(match state.cache_reading {
                    Some((h, m)) => (h.saturating_add(hit), m.saturating_add(miss)),
                    None => (hit, miss),
                });
            }
            state.total_usage = state.total_usage.clone() + usage.clone();
            // 逐轮 usage 上报固定在 `RoundStarted` 之后、`ToolCall` / `RunFinished` 之前；走 `emit()` 异步慢路径。
            emit(
                ctx.events,
                AgentEvent::RoundUsage {
                    purpose: RoundPurpose::Turn,
                    round: state.rounds,
                    usage: round_usage,
                },
            )
            .await
            .map_err(LoopError::Event)?;
            Ok(())
        }

        /// 拼接 assistant 消息里的全部文本块（作为 `final_message` 与「是否说过话」的判据）。
        pub(super) fn collect_text(message: &Message) -> String {
            let mut text_content = String::new();
            for block in &message.content {
                if let ContentBlock::Text { text } = block {
                    text_content.push_str(text);
                }
            }
            text_content
        }

        /// Step 8：按原始顺序取出全部 tool call。
        pub(super) fn extract_tool_calls(message: &Message) -> Vec<PendingCall> {
            message
                .content
                .iter()
                .filter_map(|block| {
                    if let ContentBlock::ToolUse {
                        id,
                        name,
                        arguments,
                    } = block
                    {
                        Some(PendingCall {
                            id: id.clone(),
                            name: name.clone(),
                            args: arguments.clone(),
                        })
                    } else {
                        None
                    }
                })
                .collect()
        }

        /// Step 8b：被截断的那批工具一个都不执行 —— 参数很可能是残缺的，执行等于拿半个 payload 去写文件。
        pub(super) async fn handle_truncated_response(
            ctx: &mut RuntimeContext<'_>,
            state: &mut TurnState,
            gates: &mut RetryGates,
            tool_calls: &[PendingCall],
            assistant_message: Message,
            text_content: &str,
        ) -> Result<RoundFlow, LoopError> {
            emit(
                ctx.events,
                AgentEvent::ResponseTruncated {
                    dropped_tool_calls: tool_calls.len(),
                },
            )
            .await
            .map_err(LoopError::Event)?;

            if tool_calls.is_empty() {
                // 纯文本被截断 = 这一轮没说完 ⇒ 回喂续写提示并 continue；只续一次，否则触顶的模型会无限空烧 token（`max_rounds` 默认 u32::MAX）。
                if !gates.truncated_continued {
                    gates.truncated_continued = true;
                    ctx.session
                        .append(Message {
                            role: Role::User,
                            content: vec![ContentBlock::Text {
                                text: TRUNCATED_CONTINUE_PROMPT.to_string(),
                            }],
                        })
                        .await
                        .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
                    return Ok(RoundFlow::Continue);
                }

                // 续写一次仍被截断：如实收场、不得伪装成 Completed；收场前也要拉一次轮边界。
                match drain_boundary(ctx, state.rounds, &mut state.compaction_usage).await? {
                    BoundaryDrain::Empty => {}
                    // 取到插话 ⇒ 先把它交给模型看（模型还没说完，这正是它该看到的东西）。
                    BoundaryDrain::Consumed => return Ok(RoundFlow::Continue),
                    BoundaryDrain::Aborted => {
                        let result = state
                            .finish(ctx.events, StopReason::Cancelled, None)
                            .await?;
                        return Ok(RoundFlow::Return(result));
                    }
                }
                let final_msg = if text_content.is_empty() {
                    None
                } else {
                    Some(assistant_message)
                };
                let result = state
                    .finish(ctx.events, StopReason::Truncated, final_msg)
                    .await?;
                return Ok(RoundFlow::Return(result));
            }

            Self::drop_truncated_tool_calls(ctx, tool_calls).await?;
            Ok(RoundFlow::Continue)
        }

        /// 截断轮里作废的整批工具：每个 tool_use 都回一条错误结果（配对完整性），不执行、不做审批检查。
        pub(super) async fn drop_truncated_tool_calls(
            ctx: &mut RuntimeContext<'_>,
            tool_calls: &[PendingCall],
        ) -> Result<(), LoopError> {
            let mut dropped: Vec<ContentBlock> = Vec::with_capacity(tool_calls.len());
            for call in tool_calls {
                emit(
                    ctx.events,
                    AgentEvent::ToolCall {
                        call: ys_core::ToolCall {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.args.clone(),
                        },
                    },
                )
                .await
                .map_err(LoopError::Event)?;

                let content = TRUNCATED_TOOL_NOTICE.to_string();
                emit(
                    ctx.events,
                    AgentEvent::ToolResult {
                        id: call.id.clone(),
                        result: CoreToolResult::text(content.clone(), true),
                    },
                )
                .await
                .map_err(LoopError::Event)?;

                dropped.push(ContentBlock::ToolResult {
                    tool_call_id: call.id.clone(),
                    content,
                    is_error: true,
                });
            }
            ctx.session
                .append(Message {
                    role: Role::User,
                    content: dropped,
                })
                .await
                .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
            Ok(())
        }

        /// 无 tool call ⇒ 收场；空/纯思考响应（含纯空白）判 `NoOutput` 而非 `Completed`：UI 据此给可见说明。
        pub(super) async fn handle_no_tool_calls(
            ctx: &mut RuntimeContext<'_>,
            state: &mut TurnState,
            gates: &mut RetryGates,
            finish_reason: &FinishReason,
            assistant_message: Message,
            text_content: &str,
        ) -> Result<RoundFlow, LoopError> {
            let empty_output = text_content.trim().is_empty();

            // 空产出先催一次：截断已在 8b 分流，只剩 `ContentFilter` 不该催（重发同样会被过滤）；仍空才收 `NoOutput`。
            if empty_output
                && !gates.empty_retried
                && ctx.limits.retry_empty_response
                && *finish_reason != FinishReason::ContentFilter
            {
                gates.empty_retried = true;
                gates.empty_retry_thinking_off = true;
                ctx.session
                    .append(Message {
                        role: Role::User,
                        content: vec![ContentBlock::Text {
                            text: EMPTY_RETRY_PROMPT.to_string(),
                        }],
                    })
                    .await
                    .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
                return Ok(RoundFlow::Continue);
            }

            // 收场前再拉一次轮边界：否则最终答复窗口内到达的 `Steer` / `Deferred` 会随边界源销毁而静默消失；取到就继续本轮循环。
            match drain_boundary(ctx, state.rounds, &mut state.compaction_usage).await? {
                BoundaryDrain::Empty => {}
                // 有插话/后台结果 ⇒ 继续本轮，让模型接着看得到它。
                BoundaryDrain::Consumed => return Ok(RoundFlow::Continue),
                BoundaryDrain::Aborted => {
                    let result = state
                        .finish(ctx.events, StopReason::Cancelled, None)
                        .await?;
                    return Ok(RoundFlow::Return(result));
                }
            }

            let stop_reason = if empty_output {
                StopReason::NoOutput
            } else {
                StopReason::Completed
            };
            let final_msg = if empty_output {
                None
            } else {
                Some(assistant_message)
            };
            let result = state.finish(ctx.events, stop_reason, final_msg).await?;
            Ok(RoundFlow::Return(result))
        }

        /// Step 9a：重复批跳过（不进 `pending`、不发 `ToolCall` 事件，同审批被拒先例）否则走审批；返回待执行下标。
        pub(super) async fn approve_or_skip_repeated(
            ctx: &mut RuntimeContext<'_>,
            turn: &mut TurnScratch,
            tool_calls: &[PendingCall],
            outcomes: &mut [Option<CoreToolResult>],
        ) -> Vec<usize> {
            if turn.repeat.observe(repeat_signature(tool_calls)) {
                for slot in outcomes.iter_mut() {
                    *slot = Some(CoreToolResult::text(REPEAT_TOOL_NOTICE, true));
                }
                return Vec::new();
            }
            Self::approve_tool_calls(ctx.approval, tool_calls, outcomes).await
        }

        /// 9a：审批（串行）；被拒的工具不进 `pending` ⇒ 不发 ToolCall/RunResult 事件，只在回喂消息里留 is_error。
        pub(super) async fn approve_tool_calls(
            approval: Option<&dyn ys_tool::ApprovalHandler>,
            tool_calls: &[PendingCall],
            outcomes: &mut [Option<CoreToolResult>],
        ) -> Vec<usize> {
            let mut pending: Vec<usize> = Vec::new();
            for (idx, call) in tool_calls.iter().enumerate() {
                if let Some(approval) = approval
                    && approval.needs_approval(&call.name, &call.args)
                {
                    match approval.request_approval(&call.name, &call.args).await {
                        ys_tool::ApprovalDecision::Approved => {}
                        ys_tool::ApprovalDecision::Denied { reason } => {
                            outcomes[idx] =
                                Some(CoreToolResult::text(format!("操作被拒：{reason}"), true));
                            continue;
                        }
                    }
                }
                pending.push(idx);
            }
            pending
        }

        /// 执行一次工具调用：registry 未命中回 `tool not found`，命中则按工具预算走 `call_one`。
        pub(super) async fn invoke_tool(
            ctx: &mut RuntimeContext<'_>,
            tool_name: &str,
            tool_args: &serde_json::Value,
        ) -> CoreToolResult {
            let fallback = ModelSummarizer { model: ctx.model };
            let summarizer: &dyn ys_tool::Summarizer = ctx.summarizer.unwrap_or(&fallback);
            let boundary_arc = ctx.boundary.clone();
            let boundary_ref: Option<&dyn ys_protocol::BoundarySource> = boundary_arc.as_deref();
            match ctx.registry.get(tool_name) {
                Some(tool) => {
                    let budget = tool_budget(tool, &ctx.limits);
                    // 与并行路径同款：工具内始终有 deadline 可依。
                    let mut tool_ctx =
                        ToolContext::new(boundary_ref, ctx.cwd.clone(), ctx.workspace_root.clone())
                            .with_summarizer(summarizer)
                            .with_tool_budget(budget);
                    if let Some(runner) = ctx.subagent {
                        tool_ctx = tool_ctx.with_subagent(runner);
                    }
                    call_one(
                        tool,
                        tool_name.to_string(),
                        tool_args.clone(),
                        tool_ctx,
                        budget,
                    )
                    .await
                }
                None => CoreToolResult::text(format!("没找到工具：{tool_name}"), true),
            }
        }

        /// 9b `Parallel` 段：先保序 emit 全部 `ToolCall`，再并发执行并按完成顺序 emit `ToolResult`。
        pub(super) async fn run_parallel_segment(
            ctx: &mut RuntimeContext<'_>,
            tool_calls: &[PendingCall],
            indices: &[usize],
            outcomes: &mut [Option<CoreToolResult>],
        ) -> Result<bool, LoopError> {
            // 并行段：先保序 emit 全部 `ToolCall`；跳过探针在 emit 之前（与串行段同口径）。
            let mut end_turn = false;
            let mut live: Vec<usize> = Vec::with_capacity(indices.len());
            for &i in indices {
                if let Some(skip) = skip_reason(ctx.boundary.as_deref()) {
                    outcomes[i] = Some(skip);
                    continue;
                }
                live.push(i);
                let call = &tool_calls[i];
                emit(
                    ctx.events,
                    AgentEvent::ToolCall {
                        call: ys_core::ToolCall {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.args.clone(),
                        },
                    },
                )
                .await
                .map_err(LoopError::Event)?;
            }
            if live.is_empty() {
                return Ok(false);
            }
            let fallback = ModelSummarizer { model: ctx.model };
            let summarizer: &dyn ys_tool::Summarizer = ctx.summarizer.unwrap_or(&fallback);
            // 用 `buffer_unordered` 而非 `spawn`（`Tool::call` 的 future 非 `'static`）；`boundary_arc` 必须先于 `futs` 声明，否则 `futs` 借到已析构的值。
            let boundary_arc = ctx.boundary.clone();
            let boundary_ref: Option<&dyn ys_protocol::BoundarySource> = boundary_arc.as_deref();
            let mut futs = Vec::with_capacity(live.len());
            for &i in &live {
                let call = &tool_calls[i];
                let tool = ctx.registry.get(&call.name).expect("已确认命中");
                let budget = tool_budget(tool, &ctx.limits);
                // 外层预算挂进 `ToolContext`；预算按工具算（声明值 → `bash_timeout` → 300s），并行批里各自独立。
                let mut tool_ctx =
                    ToolContext::new(boundary_ref, ctx.cwd.clone(), ctx.workspace_root.clone())
                        .with_summarizer(summarizer)
                        .with_tool_budget(budget);
                if let Some(runner) = ctx.subagent {
                    tool_ctx = tool_ctx.with_subagent(runner);
                }
                let name = call.name.clone();
                let args = call.args.clone();
                futs.push(async move { (i, call_one(tool, name, args, tool_ctx, budget).await) });
            }
            // 全批算一次上限；段的有效并发 = `min(n, 段长)`。
            let n = ctx.limits.max_parallel_tools.max(1);
            let mut executed = futures_util::stream::iter(futs).buffer_unordered(n);
            // future 只借 registry / boundary / subagent，不借 events ⇒ 每有结果完成即可 reborrow 并 await emit。
            let events = &mut *ctx.events;
            while let Some((i, result)) = executed.next().await {
                let id = tool_calls[i].id.clone();
                emit(
                    events,
                    AgentEvent::ToolResult {
                        id,
                        result: result.clone(),
                    },
                )
                .await
                .map_err(LoopError::Event)?;
                end_turn |= result.end_turn;
                outcomes[i] = Some(result);
            }
            Ok(end_turn)
        }

        /// 9b：逐段执行（连续只读段并发 + 非安全工具作串行屏障）。
        pub(super) async fn execute_tool_calls(
            ctx: &mut RuntimeContext<'_>,
            tool_calls: &[PendingCall],
            pending: &[usize],
            outcomes: &mut [Option<CoreToolResult>],
        ) -> Result<bool, LoopError> {
            let mut end_turn = false;
            let segments = split_segments(pending, tool_calls, ctx.registry);
            for segment in segments {
                match segment {
                    Segment::Parallel(indices) => {
                        end_turn |=
                            Self::run_parallel_segment(ctx, tool_calls, &indices, outcomes).await?;
                    }
                    Segment::Serial(i) => {
                        // 串行屏障：逐个 emit ToolCall → 执行 → emit ToolResult（保持 `C1,R1` 交错形状）。
                        let call = &tool_calls[i];
                        // 跳过探针必须放在 emit `ToolCall` 之前：未执行的调用连事件都不发，消费端不会看到「叫了但没执行」。
                        if let Some(skip) = skip_reason(ctx.boundary.as_deref()) {
                            outcomes[i] = Some(skip);
                            continue;
                        }
                        emit(
                            ctx.events,
                            AgentEvent::ToolCall {
                                call: ys_core::ToolCall {
                                    id: call.id.clone(),
                                    name: call.name.clone(),
                                    arguments: call.args.clone(),
                                },
                            },
                        )
                        .await
                        .map_err(LoopError::Event)?;

                        let result = Self::invoke_tool(ctx, &call.name, &call.args).await;

                        emit(
                            ctx.events,
                            AgentEvent::ToolResult {
                                id: call.id.clone(),
                                result: result.clone(),
                            },
                        )
                        .await
                        .map_err(LoopError::Event)?;
                        end_turn |= result.end_turn;
                        outcomes[i] = Some(result);
                    }
                }
            }
            Ok(end_turn)
        }

        /// 9c：按**原始顺序**记账 + 组装单条消息（ADR-0001 配对完整性）。
        pub(super) async fn collapse_tool_results(
            ctx: &mut RuntimeContext<'_>,
            tool_calls: &[PendingCall],
            outcomes: &mut [Option<CoreToolResult>],
            consecutive_errors: &mut HashMap<String, u32>,
            repeat: &mut crate::repeat::RepeatTracker,
        ) -> Result<(), LoopError> {
            let mut tool_results_for_message: Vec<ContentBlock> =
                Vec::with_capacity(tool_calls.len());
            // 错误签名（同错自停）：本轮全部结果归约后一次性观测，不随循环逐条观测。
            let mut error_pairs: Vec<(&str, Option<String>)> = Vec::with_capacity(tool_calls.len());
            for (idx, call) in tool_calls.iter().enumerate() {
                let result = outcomes[idx].take().unwrap_or_else(|| {
                    CoreToolResult::text(format!("工具未执行：{}", call.name), true)
                });
                error_pairs.push((
                    call.name.as_str(),
                    result.is_error.then(|| result.content.clone()),
                ));

                // T11c：连续错误跟踪（按原始顺序更新）。
                if result.is_error {
                    let count = consecutive_errors.entry(call.name.clone()).or_insert(0);
                    *count += 1;
                    if *count >= MAX_CONSECUTIVE_ERRORS {
                        // 继续循环，错误结果会回喂给模型。
                    }
                } else {
                    consecutive_errors.remove(&call.name);
                }

                // 图片块追加到同一条消息：拆分会让消息数与工具调用数不再一一对应，多数 provider 对此敏感；先解构再 push（`content` 先被 move）。
                let CoreToolResult {
                    content,
                    is_error,
                    media,
                    ..
                } = result;
                tool_results_for_message.push(ContentBlock::ToolResult {
                    tool_call_id: call.id.clone(),
                    content,
                    is_error,
                });
                // 图片与 `ToolResult` 同属这一次调用 ⇒ 追加到**同一条**消息的尾部。
                for attachment in media {
                    let MediaAttachment::Image { path, detail } = attachment;
                    tool_results_for_message.push(ContentBlock::Image { path, detail });
                }
            }

            // 将工具结果作为单条消息追加并继续循环
            let tool_result_message = Message {
                role: Role::User,
                content: tool_results_for_message,
            };
            ctx.session
                .append(tool_result_message)
                .await
                .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
            let refs: Vec<(&str, Option<&str>)> = error_pairs
                .iter()
                .map(|(name, err)| (*name, err.as_deref()))
                .collect();
            repeat.observe_error(crate::repeat::error_signature(&refs));
            Ok(())
        }

        /// 两条工具调用提醒的回合内账务：说话则清零、到阀置下一轮提醒并翻倍阈值（不落 session）。
        pub(super) fn update_nudges(
            narration: &mut NarrationState,
            batch: &mut BatchNudgeState,
            spoke: bool,
            tool_call_count: usize,
            rounds: u32,
        ) {
            // 「闷头干活」计数只凭本轮 `tool_calls.len()`，不能用 session 长度差（会话已被压缩/降级重写）；说了话则归零，到阀置下一轮提醒。
            if narration.threshold > 0 {
                if spoke {
                    narration.silent_tool_calls = 0;
                } else {
                    narration.silent_tool_calls =
                        narration.silent_tool_calls.saturating_add(tool_call_count);
                    if narration.silent_tool_calls >= narration.threshold {
                        narration.nudge = true;
                        // 阀值翻倍：否则模型再沉默同样多次又会挨一条，恰好变成想消除的唠叨。
                        narration.silent_tool_calls = 0;
                    }
                }
            }

            // A4 计数与 narration 同一处账务：累计本回合调用数，到阈值且 `tpr < 1.5` 才置标志并翻倍阈值（不落 session）。
            if batch.next_at > 0 {
                let triggering_at = batch.next_at;
                let fired = advance_batch_nudge(
                    tool_call_count,
                    rounds,
                    &mut batch.cumulative_tool_calls,
                    &mut batch.next_at,
                );
                if fired {
                    // `batch_nudge_at` 已在上面被翻倍 ⇒ 这里存的是触发时用的旧值。
                    batch.threshold = Some(triggering_at);
                }
                batch.nudge |= fired;
            }
        }

        /// Step 11：回合级工具输出闸门（算法在 `crate::turn_budget`）；下界取 `turn_start.min(len)` 保守，`budget == 0` 时整段跳过，且不新增事件。
        pub(super) async fn apply_turn_tool_budget(
            ctx: &mut RuntimeContext<'_>,
            turn_start: usize,
        ) -> Result<(), LoopError> {
            let budget = ctx.limits.max_turn_tool_result_tokens;
            if budget > 0 {
                let len = ctx.session.messages().len();
                let start = turn_start.min(len);
                let plan = turn_budget::plan_elisions(ctx.session.messages(), start, budget);
                if !plan.is_empty() {
                    let mut messages = ctx.session.messages().to_vec();
                    for &idx in &plan {
                        if let Some(elided) = turn_budget::elide_message(&messages[idx]) {
                            messages[idx] = elided;
                        }
                    }
                    ctx.session
                        .replace_all(messages)
                        .await
                        .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
                }
            }
            Ok(())
        }

        /// 9b–9c 与两条提醒账务：执行待执行工具 → 按原始顺序收拢结果并回喂 → 更新提醒计数 → 回合级输出闸门。
        pub(super) async fn dispatch_tool_calls(
            ctx: &mut RuntimeContext<'_>,
            turn: &mut TurnScratch,
            tool_calls: &[PendingCall],
            pending: &[usize],
            outcomes: &mut [Option<CoreToolResult>],
            spoke: bool,
            rounds: u32,
        ) -> Result<bool, LoopError> {
            // 9b：逐段执行（连续只读段并发 + 非安全工具作串行屏障）。
            let end_turn = Self::execute_tool_calls(ctx, tool_calls, pending, outcomes).await?;

            // 9c：按**原始顺序**记账 + 组装单条消息（ADR-0001 配对完整性）。
            Self::collapse_tool_results(
                ctx,
                tool_calls,
                outcomes,
                &mut turn.consecutive_errors,
                &mut turn.repeat,
            )
            .await?;

            // 「闷头干活」计数只凭本轮 `tool_calls.len()`，不能用 session 长度差（会话已被压缩/降级重写）；说了话则归零，到阀置下一轮提醒。整批未执行（重复跳过或全被审批拒）不计入（没执行、不该推进提醒阈值）。
            let counted_calls = if pending.is_empty() && !tool_calls.is_empty() {
                0
            } else {
                tool_calls.len()
            };
            Self::update_nudges(
                &mut turn.narration,
                &mut turn.batch,
                spoke,
                counted_calls,
                rounds,
            );

            // Step 11：回合级工具输出闸门（算法在 `crate::turn_budget`）；下界取 `turn_start.min(len)` 保守，`budget == 0` 时整段跳过，且不新增事件。
            Self::apply_turn_tool_budget(ctx, turn.turn_start).await?;
            Ok(end_turn)
        }

        /// 主循环的一轮：到点判定 → 压缩 → 轮边界 → 组装请求 → 调 model → 收场或调度工具。
        pub(super) async fn run_round(
            ctx: &mut RuntimeContext<'_>,
            state: &mut TurnState,
            turn: &mut TurnScratch,
        ) -> Result<RoundFlow, LoopError> {
            // Step 4：到点检查 —— 已在收卷轮则无条件收场；未到点则继续；首次到点且配了 `final_report_prompt` 则转为收卷轮，否则原样切断。
            if let Some(result) =
                Self::enter_round_or_finish(ctx, state, &mut turn.final_report, turn.turn_started)
                    .await?
            {
                return Ok(RoundFlow::Return(result));
            }

            // Step 4b：自动压缩触发判定；`plan()` 是纯同步函数、不碰 model，且必须留在 Step 6 的 `complete` 之前（否则会消费测试里的 MockModel 队列）。
            Self::auto_compact_if_needed(ctx, state.rounds, &mut state.compaction_usage).await?;

            // 轮边界：保持入队顺序拉取插话与中止（不增 rounds）；这里的 `Abort` 分支只护压缩 `await` 窗口 —— 正常时序下 Step 3 探针已先行命中。
            match drain_boundary(ctx, state.rounds, &mut state.compaction_usage).await? {
                BoundaryDrain::Empty | BoundaryDrain::Consumed => {}
                BoundaryDrain::Aborted => {
                    let result = state
                        .finish(ctx.events, StopReason::Cancelled, None)
                        .await?;
                    return Ok(RoundFlow::Return(result));
                }
            }

            // Step 5：组装 ModelRequest（ToolSpec 已在构建时缓存）
            state.rounds += 1;
            // 轮开始事件必须在模型调用之前发；走 `emit()` 异步慢路径（循环内事件不得走 `try_emit`，满时会滞留 overflow）。
            emit(
                ctx.events,
                AgentEvent::RoundStarted {
                    round: state.rounds,
                },
            )
            .await
            .map_err(LoopError::Event)?;
            // A6 判定：轮数先存后翻 —— `AdviceInjected.threshold` 要报本次触发时的值。
            if turn.soft.next_at > 0 && state.rounds as usize >= turn.soft.next_at {
                turn.soft.advice = true;
                turn.soft.threshold = Some(turn.soft.next_at);
                turn.soft.next_at = turn.soft.next_at.saturating_mul(2);
            }
            let request = Self::build_round_request(
                ctx,
                state.rounds,
                turn.final_report,
                &mut turn.repeat,
                &mut turn.narration,
                &mut turn.batch,
                &mut turn.soft,
                turn.gates.empty_retry_thinking_off,
            )
            .await?;

            // Step 6：调用 model；`stream_interrupt_retries` 的流中断重试必须先发 `ModelStreamDiscarded` 让消费端丢掉已收增量，会话未 append 故幂等。
            let response = match Self::call_model_with_retries(ctx, state, &request).await? {
                ModelOutcome::Response(response) => response,
                ModelOutcome::Finished(result) => return Ok(RoundFlow::Return(result)),
                ModelOutcome::Failed(err) => return Err(err),
            };

            // Step 7：追加 assistant 消息（调用中取消 -> 仍要追加）
            let assistant_message = response.message.clone();
            Self::record_round_usage(ctx, state, &response.usage).await?;
            ctx.session
                .append(assistant_message.clone())
                .await
                .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;

            // 提取文本内容作为 final_message
            let text_content = Self::collect_text(&assistant_message);
            // 「闷头干活」计数：只有空白也算没说话（用户屏幕上没任何东西）；本轮 `tool_calls` 数要到 Step 9 才累加。
            let spoke = !text_content.trim().is_empty();

            // Step 8：检查 tool call
            let tool_calls = Self::extract_tool_calls(&assistant_message);

            // Step 8b：被截断的那批工具一个都不执行 —— 参数很可能是残缺的，执行等于拿半个 payload 去写文件。
            if response.finish_reason.is_truncated() {
                turn.repeat.reset();
                return Self::handle_truncated_response(
                    ctx,
                    state,
                    &mut turn.gates,
                    &tool_calls,
                    assistant_message,
                    &text_content,
                )
                .await;
            }

            if tool_calls.is_empty() {
                // 空批重建连串：不把隔轮的同形批拼成连串。
                turn.repeat.reset();
                return Self::handle_no_tool_calls(
                    ctx,
                    state,
                    &mut turn.gates,
                    &response.finish_reason,
                    assistant_message,
                    &text_content,
                )
                .await;
            }

            // Step 9：按「连续只读段」调度工具 —— `Parallel` 段内并发保序，`Serial` 是单工具屏障；全安全/全不安全/单元素三条退化路径逐字节不变。
            Self::run_tool_batch(ctx, turn, state, &tool_calls, spoke).await
        }

        /// Step 9a–9c + `end_turn` 收场：工具调用审批、执行、结果回喂与提醒账务。
        async fn run_tool_batch(
            ctx: &mut RuntimeContext<'_>,
            turn: &mut TurnScratch,
            state: &TurnState,
            tool_calls: &[PendingCall],
            spoke: bool,
        ) -> Result<RoundFlow, LoopError> {
            let mut outcomes: Vec<Option<CoreToolResult>> = vec![None; tool_calls.len()];
            let pending =
                Self::approve_or_skip_repeated(ctx, turn, tool_calls, &mut outcomes).await;
            let end_turn = Self::dispatch_tool_calls(
                ctx,
                turn,
                tool_calls,
                &pending,
                &mut outcomes,
                spoke,
                state.rounds,
            )
            .await?;
            if end_turn {
                let result = state
                    .finish(ctx.events, StopReason::Completed, None)
                    .await?;
                return Ok(RoundFlow::Return(result));
            }
            Ok(RoundFlow::Continue)
        }
    }
}

pub struct BasicLoop;

/// Forwarder 桥接 ModelEvent → AgentEvent，转发到 EventSink。
struct Forwarder<'a> {
    sink: &'a mut dyn ys_event::EventSink,
}

impl<'a> ModelEventSink for Forwarder<'a> {
    fn emit(&mut self, event: ModelEvent) -> Result<(), ys_core::EventError> {
        match event {
            // 同步回调里只走快路径（满 / 关闭都由 sink 内部处置，此处不做背压）
            ModelEvent::TextDelta { text } => {
                let _ = self.sink.try_emit(AgentEvent::ModelTextDelta { text });
                Ok(())
            }
            ModelEvent::ThinkingDelta { text } => {
                let _ = self.sink.try_emit(AgentEvent::ModelThinkingDelta { text });
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

#[async_trait]
impl AgentLoop for BasicLoop {
    async fn run_turn(
        &self,
        input: AgentInput,
        ctx: &mut RuntimeContext<'_>,
    ) -> Result<RunResult, LoopError> {
        let mut state = TurnState::default();
        let mut turn = TurnScratch::new(ctx);

        // Step 1：入口边界 —— 检查 abort（非破坏性探针）
        if ctx.boundary.as_ref().is_some_and(|b| b.is_aborted()) {
            return state.finish(ctx.events, StopReason::Cancelled, None).await;
        }

        // Step 2：追加用户消息，发出 UserMessage
        let user_message = input.message.clone();
        ctx.session
            .append(input.message)
            .await
            .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
        emit(
            ctx.events,
            AgentEvent::UserMessage {
                message: user_message,
            },
        )
        .await
        .map_err(LoopError::Event)?;

        // 主循环
        loop {
            // Step 3：调用 model 前检查 abort
            if ctx.boundary.as_ref().is_some_and(|b| b.is_aborted()) {
                return state.finish(ctx.events, StopReason::Cancelled, None).await;
            }
            match BasicLoop::run_round(ctx, &mut state, &mut turn).await? {
                RoundFlow::Continue => {}
                RoundFlow::Return(result) => return Ok(result),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use ys_component::RunLimits;
    use ys_event::{AgentEvent, CollectingSink, EventSink};
    use ys_model::{FinishReason, MockModel, MockResponse, Model, ModelError, ModelResponse};
    use ys_session::{MemorySession, Session};
    use ys_tool::{Tool, ToolContext, ToolRegistry, ToolSpec};

    /// A3：`ThinkingDelta` 冒泡为 `ModelThinkingDelta`，`TextDelta` 路径不变。
    #[test]
    fn forwarder_maps_thinking_delta_to_agent_event() {
        let mut sink = CollectingSink::new();
        {
            let mut forwarder = Forwarder { sink: &mut sink };
            forwarder
                .emit(ModelEvent::ThinkingDelta { text: "hmm".into() })
                .unwrap();
            forwarder
                .emit(ModelEvent::TextDelta { text: "hi".into() })
                .unwrap();
        }
        assert_eq!(sink.events().len(), 2);
        assert!(
            matches!(&sink.events()[0], AgentEvent::ModelThinkingDelta { text } if text == "hmm")
        );
        assert!(matches!(&sink.events()[1], AgentEvent::ModelTextDelta { text } if text == "hi"));
    }

    /// 向后兼容：不产 `ThinkingDelta` 的 model（如 `MockModel`）行为不变。
    #[test]
    fn forwarder_backward_compatible_without_thinking_delta() {
        let mut sink = CollectingSink::new();
        {
            let mut forwarder = Forwarder { sink: &mut sink };
            forwarder
                .emit(ModelEvent::TextDelta { text: "a".into() })
                .unwrap();
            forwarder
                .emit(ModelEvent::TextDelta { text: "b".into() })
                .unwrap();
        }
        assert_eq!(sink.events().len(), 2);
        assert!(
            sink.events()
                .iter()
                .all(|e| matches!(e, AgentEvent::ModelTextDelta { .. })),
            "events = {:?}",
            sink.events()
        );
    }

    // U1：压缩触发必须计入 `fixed_prompt_tokens`（默认 0 ⇒ 老行为逐字节不变），否则 skills 常驻开销会让压缩系统性晚触发。

    fn make_ctx<'a>(
        model: &'a dyn Model,
        registry: &'a ToolRegistry,
        session: &'a mut dyn Session,
        events: &'a mut dyn EventSink,
        limits: RunLimits,
    ) -> RuntimeContext<'a> {
        RuntimeContext::new(
            model,
            registry,
            session,
            events,
            limits,
            PathBuf::from("."),
            PathBuf::from("."),
            None,
            None,
        )
    }

    /// `window = 1000` + 默认策略 ⇒ `trigger_at = 101`（`keep_budget = 100`）。
    fn limits_with_window(window: usize, fixed: usize) -> RunLimits {
        let mut limits = RunLimits::new(5);
        limits.context_window = window;
        limits.fixed_prompt_tokens = fixed;
        limits
    }

    /// 预置 6 条各 10 token 的交替消息（估算合计 60）；本轮 "go" ≈ 0 ⇒ 判定时 `estimated = 60`，不达触发点 101。
    async fn seed_small_session(session: &mut MemorySession) {
        for i in 0..6 {
            session
                .append(Message {
                    role: if i % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    content: vec![ContentBlock::Text {
                        text: "x".repeat(40),
                    }],
                })
                .await
                .unwrap();
        }
    }

    /// 预置 6 条各 100 token 的消息（估算合计 600，远超触发点 101）。
    async fn seed_large_session(session: &mut MemorySession) {
        for i in 0..6 {
            session
                .append(Message {
                    role: if i % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    content: vec![ContentBlock::Text {
                        text: "x".repeat(400),
                    }],
                })
                .await
                .unwrap();
        }
    }

    /// 预置 `count` 条各 `chars` 字符的交替消息（每 4 个 ASCII 字节 ≈ 1 token）。
    async fn seed_session_of(session: &mut MemorySession, count: usize, chars: usize) {
        for i in 0..count {
            session
                .append(Message {
                    role: if i % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    content: vec![ContentBlock::Text {
                        text: "x".repeat(chars),
                    }],
                })
                .await
                .unwrap();
        }
    }

    fn has_compacted(events: &CollectingSink) -> bool {
        events
            .events()
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCompacted { .. }))
    }

    /// 会话里是否留下压缩摘要（`[上下文摘要]` 标记）。
    fn has_summary(session: &MemorySession) -> bool {
        session.messages().iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("[上下文摘要]")))
        })
    }

    // ==================== RoundUsage：逐轮 usage 上报 ====================

    fn usage_with_reasoning(reasoning_tokens: u32) -> Usage {
        Usage {
            input_tokens: 10,
            output_tokens: 2,
            reasoning_tokens: Some(reasoning_tokens),
            ..Default::default()
        }
    }

    /// 每条响应自带 usage 的 model：`MockModel` 的 usage 恒为默认值，无法表达「每轮单独上报」。
    struct UsageModel {
        responses: Mutex<Vec<(MockResponse, Usage)>>,
    }

    impl UsageModel {
        fn new() -> Self {
            Self {
                responses: Mutex::new(Vec::new()),
            }
        }

        fn push_text(&self, text: &str, usage: Usage) {
            self.responses
                .lock()
                .unwrap()
                .push((MockResponse::Text(text.into()), usage));
        }

        fn push_tool_call(&self, name: &str, arguments: serde_json::Value, usage: Usage) {
            self.responses.lock().unwrap().push((
                MockResponse::ToolCall {
                    name: name.into(),
                    arguments,
                },
                usage,
            ));
        }

        fn push_error(&self, msg: &str) {
            self.responses
                .lock()
                .unwrap()
                .push((MockResponse::Error(msg.into()), Usage::default()));
        }
    }

    #[async_trait::async_trait]
    impl Model for UsageModel {
        fn model_id(&self) -> &str {
            "usage-model"
        }

        async fn complete(
            &self,
            _request: ModelRequest,
            sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            let (response, usage) = self.responses.lock().unwrap().remove(0);
            match response {
                MockResponse::Text(text) => {
                    sink.emit(ModelEvent::TextDelta { text: text.clone() })?;
                    Ok(ModelResponse {
                        message: Message {
                            role: Role::Assistant,
                            content: vec![ContentBlock::Text { text }],
                        },
                        usage,
                        finish_reason: FinishReason::Stop,
                    })
                }
                MockResponse::ToolCall { name, arguments } => Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ys_core::ToolCallId(format!("usage-{name}")),
                            name,
                            arguments,
                        }],
                    },
                    usage,
                    finish_reason: FinishReason::ToolCalls,
                }),
                MockResponse::Error(msg) => Err(ModelError::Provider(msg)),
                _ => panic!("UsageModel 只支持 Text / ToolCall / Error"),
            }
        }
    }

    fn turn_usages(events: &CollectingSink) -> Vec<(u32, Usage)> {
        events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::RoundUsage {
                    purpose: RoundPurpose::Turn,
                    round,
                    usage,
                } => Some((*round, usage.clone())),
                _ => None,
            })
            .collect()
    }

    fn compaction_usages(events: &CollectingSink) -> Vec<(u32, Usage)> {
        events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::RoundUsage {
                    purpose: RoundPurpose::Compaction,
                    round,
                    usage,
                } => Some((*round, usage.clone())),
                _ => None,
            })
            .collect()
    }

    /// `cache_reading` 必须逐轮累加：第 2 轮 `hit=None`，从聚合 `usage` 派生会把它整个 input 当未命中。
    #[tokio::test]
    async fn cache_reading_accumulates_per_round_not_from_total() {
        let (spy, calls) = SpyTool::new();
        let registry = ToolRegistry::build(vec![Box::new(spy)]).unwrap();
        let model = UsageModel::new();
        model.push_tool_call(
            "spy",
            serde_json::json!({}),
            Usage {
                input_tokens: 1000,
                output_tokens: 10,
                prompt_cache_hit_tokens: Some(900),
                ..Default::default()
            },
        );
        model.push_text(
            "done",
            Usage {
                input_tokens: 1000,
                output_tokens: 20,
                prompt_cache_hit_tokens: None, // 第 2 轮不报
                ..Default::default()
            },
        );

        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };
        assert_eq!(calls.load(Ordering::SeqCst), 1, "前置：跑满两轮");

        // 回合累计：两轮 input 相加，hit 只算上报的那轮 —— 这就是「不对称」的来源。
        assert_eq!(
            result.usage.prompt_cache_hit_tokens,
            Some(900),
            "聚合后的 hit 只含上报轮"
        );
        assert_eq!(result.usage.input_tokens, 2000, "聚合后的 input 含两轮");

        assert_eq!(
            result.cache_reading,
            Some((900, 100)),
            "必须逐轮累加 (900, 100)；从聚合 input 派生会错成 (900, 1100)"
        );
    }

    /// - 把 emit 挪到 `RoundStarted` 之前 ⇒ 顺序断言红。
    #[tokio::test]
    async fn round_usage_emitted_once_per_turn_round() {
        let (spy, calls) = SpyTool::new();
        let registry = ToolRegistry::build(vec![Box::new(spy)]).unwrap();
        let model = UsageModel::new();
        let per_round = usage_with_reasoning(7);
        model.push_tool_call("spy", serde_json::json!({}), per_round.clone());
        model.push_text("done", per_round.clone());

        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "前置：工具被真实执行");

        let usages = turn_usages(&events);
        assert_eq!(
            usages.iter().map(|(r, _)| *r).collect::<Vec<_>>(),
            vec![1, 2],
            "两轮 ⇒ 恰好两条，轮号从 1 起：{:?}",
            events.events()
        );
        for (round, usage) in &usages {
            assert_eq!(
                usage, &per_round,
                "第 {round} 轮的 RoundUsage 必须是该轮的单轮 usage"
            );
        }

        let evts = events.events();
        let position =
            |pred: &dyn Fn(&AgentEvent) -> bool| evts.iter().position(pred).expect("事件应存在");
        let started_1 = position(&|e| matches!(e, AgentEvent::RoundStarted { round: 1 }));
        let usage_1 = position(&|e| {
            matches!(
                e,
                AgentEvent::RoundUsage {
                    purpose: RoundPurpose::Turn,
                    round: 1,
                    ..
                }
            )
        });
        let first_tool_call = position(&|e| matches!(e, AgentEvent::ToolCall { .. }));
        let started_2 = position(&|e| matches!(e, AgentEvent::RoundStarted { round: 2 }));
        let usage_2 = position(&|e| {
            matches!(
                e,
                AgentEvent::RoundUsage {
                    purpose: RoundPurpose::Turn,
                    round: 2,
                    ..
                }
            )
        });
        let finished = position(&|e| matches!(e, AgentEvent::RunFinished { .. }));
        assert!(
            started_1 < usage_1 && usage_1 < first_tool_call,
            "第 1 轮 usage 必须在 RoundStarted 之后、ToolCall 之前：{evts:?}"
        );
        assert!(
            started_2 < usage_2 && usage_2 < finished,
            "第 2 轮 usage 必须在 RoundStarted 之后、RunFinished 之前：{evts:?}"
        );

        // 终局事件仍报**累计**值（14 = 7 + 7），与逐轮上报的单轮值互不混淆。
        match &evts[finished] {
            AgentEvent::RunFinished { usage, .. } => assert_eq!(
                usage.reasoning_tokens,
                Some(14),
                "RunFinished 报回合累计，RoundUsage 报单轮"
            ),
            other => panic!("期望 RunFinished，实得 {other:?}"),
        }
    }

    /// 重试路径同样服从「每个模型轮恰好一条 Turn usage」：首轮空响应先催一次，次轮收场 ⇒ 轮号 `[1, 2]`。
    #[tokio::test]
    async fn round_usage_emitted_once_per_retried_empty_round() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = UsageModel::new();
        let first_usage = usage_with_reasoning(3);
        let second_usage = usage_with_reasoning(9);
        model.push_text("", first_usage.clone());
        model.push_text("done", second_usage.clone());

        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(result.stop_reason, StopReason::Completed);
        assert_eq!(result.rounds, 2, "空响应重试消耗一个 round");
        assert_eq!(
            turn_usages(&events),
            vec![(1, first_usage), (2, second_usage)],
            "重试路径每个模型轮恰好一条 Turn usage：{:?}",
            events.events()
        );
    }

    /// 自动压缩：事件流含 `purpose=Turn` 与 `Compaction`；后者 usage 等于摘要响应、`round` 记它正在准备的下一轮，且排在 `ContextCompacted` 之前。
    #[tokio::test]
    async fn compaction_usage_has_compaction_purpose_and_summary_usage() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = UsageModel::new();
        let summary_usage = Usage {
            input_tokens: 60,
            output_tokens: 11,
            reasoning_tokens: Some(7),
            ..Default::default()
        };
        let turn_usage = usage_with_reasoning(7);
        model.push_text("SUMMARY", summary_usage.clone());
        model.push_text("done", turn_usage.clone());

        let mut session = MemorySession::new();
        seed_large_session(&mut session).await;
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        // `compaction_usage` 必须独立于 `usage` 记账（后者只含主对话轮）。
        assert_eq!(
            result.compaction_usage, summary_usage,
            "本回合压缩消耗必须记进 RunResult.compaction_usage"
        );
        assert_eq!(
            result.usage, turn_usage,
            "RunResult.usage 不得吞掉压缩消耗（只含主对话轮）"
        );
        assert_ne!(
            result.compaction_usage, result.usage,
            "两者是兄弟字段，压缩时必然不同"
        );

        let compaction = compaction_usages(&events);
        assert_eq!(
            compaction,
            vec![(1, summary_usage)],
            "压缩 usage 必须等于摘要响应的 usage，轮号记下一轮：{:?}",
            events.events()
        );
        assert_eq!(
            turn_usages(&events),
            vec![(1, turn_usage)],
            "压缩后主对话仍只有一条 Turn usage"
        );

        let evts = events.events();
        let compaction_at = evts
            .iter()
            .position(|e| {
                matches!(
                    e,
                    AgentEvent::RoundUsage {
                        purpose: RoundPurpose::Compaction,
                        ..
                    }
                )
            })
            .expect("压缩必须发 RoundUsage");
        let compacted_at = evts
            .iter()
            .position(|e| matches!(e, AgentEvent::ContextCompacted { .. }))
            .expect("必须发 ContextCompacted");
        assert!(
            compaction_at < compacted_at,
            "RoundUsage(Compaction) 必须排在 ContextCompacted 之前：{evts:?}"
        );
    }

    /// 压缩失败：只发 `ContextCompactionFailed`，**不发** `purpose=Compaction` 的 usage。
    #[tokio::test]
    async fn failed_compaction_emits_no_compaction_usage() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = UsageModel::new();
        model.push_error("provider 挂了");
        model.push_text("done", usage_with_reasoning(7));

        let mut session = MemorySession::new();
        seed_large_session(&mut session).await;
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }

        assert!(
            compaction_usages(&events).is_empty(),
            "失败的压缩不得上报 Compaction usage：{:?}",
            events.events()
        );
        assert_eq!(
            turn_usages(&events).len(),
            1,
            "主对话那一轮仍要上报 Turn usage：{:?}",
            events.events()
        );
        assert!(
            events
                .events()
                .iter()
                .any(|e| matches!(e, AgentEvent::ContextCompactionFailed { .. })),
            "失败必须可见：{:?}",
            events.events()
        );
    }

    /// U1-1：同一消息量下 `fixed > 0` 触发、`fixed = 0` 不触发；走真实 `run_turn`，压缩与否由 `MockModel` 队列消费数直接可见。
    #[tokio::test]
    async fn fixed_prompt_tokens_shifts_compaction_trigger() {
        let registry = ToolRegistry::build(vec![]).unwrap();

        // 分支 A：fixed = 0 ⇒ 60 ≤ 101 ⇒ 不压缩。
        let model = MockModel::new("m");
        model.push_text("done"); // 唯一一次调用：主对话
        let mut session = MemorySession::new();
        seed_small_session(&mut session).await;
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        assert!(
            !has_compacted(&events),
            "fixed = 0 时 60 ≤ 101 ⇒ 不得压缩：{:?}",
            events.events()
        );
        assert!(!has_summary(&session), "未压缩则不得写入摘要");

        // 分支 B：fixed = 50 ⇒ 60 + 50 = 110 > 101 ⇒ 触发压缩。
        let model = MockModel::new("m");
        model.push_text("SUMMARY"); // 第 1 次调用：摘要
        model.push_text("done"); // 第 2 次调用：主对话
        let mut session = MemorySession::new();
        seed_small_session(&mut session).await;
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 50),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        assert!(
            has_compacted(&events),
            "fixed = 50 时 110 > 101 ⇒ 必须压缩：{:?}",
            events.events()
        );
        assert!(has_summary(&session), "压缩后会话里应留下摘要");
    }

    /// 每次计数、恒返回纯文本的 model：断言调用次数比 `MockModel` 的空队列 panic 更直白。
    struct CountingModel {
        calls: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl Model for CountingModel {
        fn model_id(&self) -> &str {
            "counting"
        }
        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            *self.calls.lock().unwrap() += 1;
            Ok(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    /// U1-2（R5 边界）：`fixed >= trigger_at` 时不到 `plan()` 就早退 —— 固定开销压不掉，硬压只会每轮空转并白烧一次摘要调用。
    #[tokio::test]
    async fn fixed_prompt_tokens_at_or_above_trigger_skips_compaction() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let window = 1000;
        let trigger = RunLimits::default().compaction.trigger_at(window);
        assert_eq!(
            trigger, 101,
            "前置：默认策略下 window = 1000 的触发点是 101"
        );

        // 边界两侧：`fixed == trigger`（下界）+ 远超触发点的两个点。
        for fixed in [trigger, trigger + 1, 10_000] {
            let model = CountingModel {
                calls: Mutex::new(0),
            };
            let mut session = MemorySession::new();
            seed_large_session(&mut session).await;
            let mut events = CollectingSink::new();
            let result = {
                let mut ctx = make_ctx(
                    &model,
                    &registry,
                    &mut session,
                    &mut events,
                    limits_with_window(window, fixed),
                );
                BasicLoop
                    .run_turn(AgentInput::text("go"), &mut ctx)
                    .await
                    .unwrap()
            };

            assert_eq!(
                result.stop_reason,
                StopReason::Completed,
                "fixed = {fixed}：本轮照常收场"
            );
            assert_eq!(
                *model.calls.lock().unwrap(),
                1,
                "fixed = {fixed} ≥ trigger = {trigger} ⇒ 必须跳过压缩（只该有主对话那一次调用）"
            );
            assert!(
                !has_compacted(&events),
                "fixed = {fixed} ⇒ 不得发 ContextCompacted：{:?}",
                events.events()
            );
            assert!(!has_summary(&session), "fixed = {fixed} ⇒ 不得写入摘要");
            // 会话逐字节未动：6 条预置 + 本轮用户消息 + 本轮 assistant 回复。
            assert_eq!(
                session.messages().len(),
                8,
                "fixed = {fixed}：压缩被跳过 ⇒ 会话形状不变"
            );
        }
    }

    // N1-N4：截断保护 —— 输出预算耗尽时工具参数可能残缺，整批作废、合成 is_error 回喂（Step 8b）。

    /// 间谍工具：名字可配（各自一份计数器）；名字必须真注册进 registry，否则 guard 失效时会走 not-found 路径把断言全满足成空断言。
    struct SpyTool {
        name: String,
        calls: Arc<AtomicUsize>,
    }

    impl SpyTool {
        /// 返回 (名为 `spy` 的工具, 计数器)。测试持有计数器即可断言调用次数。
        fn new() -> (Self, Arc<AtomicUsize>) {
            Self::new_named("spy")
        }

        /// 返回 (指定名字的工具, 计数器) —— 名字不同则计数器**互不相干**。
        fn new_named(name: &str) -> (Self, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    name: name.to_string(),
                    calls: calls.clone(),
                },
                calls,
            )
        }
    }

    #[async_trait::async_trait]
    impl Tool for SpyTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(
                self.name.as_str(),
                "counts invocations",
                serde_json::json!({}),
            )
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<CoreToolResult, ys_tool::ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(CoreToolResult::text("spy ok", false))
        }
    }

    /// 可配超时的 spy：`timeout()` 返回声明值，`call` 睡 `sleep`。
    struct TimedTool {
        name: String,
        timeout: Option<Duration>,
        sleep: Duration,
    }

    #[async_trait::async_trait]
    impl Tool for TimedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(self.name.as_str(), "times out", serde_json::json!({}))
        }
        fn timeout(&self) -> Option<Duration> {
            self.timeout
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<CoreToolResult, ys_tool::ToolError> {
            tokio::time::sleep(self.sleep).await;
            Ok(CoreToolResult::text("ok", false))
        }
    }

    /// U1-N2a：工具声明的超时优先于 `bash_timeout` 兜底（声明 50ms、睡 200ms ⇒ 必须 50ms 被杀并回 is_error）。
    #[tokio::test]
    async fn declared_tool_timeout_beats_bash_timeout_fallback() {
        let registry = ToolRegistry::build(vec![Box::new(TimedTool {
            name: "slow".into(),
            timeout: Some(Duration::from_millis(50)),
            sleep: Duration::from_millis(200),
        })])
        .unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("slow", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(5);
        limits.bash_timeout = None; // ⇒ 兜底 300s
        {
            let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        let results = tool_results_in(&session);
        assert_eq!(results.len(), 1, "应有恰好一条工具结果");
        match results[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(is_error, "声明超时应产生 is_error：{content}");
                assert!(content.contains("超时"), "文案应含「超时」：{content}");
                assert!(content.contains("slow"), "文案应含工具名：{content}");
            }
            other => panic!("期望 ToolResult，得到 {other:?}"),
        }
    }

    /// U1-N2b：**默认 `None` 的工具不受影响**（短调用正常成功，无回归）。
    #[tokio::test]
    async fn default_tool_timeout_none_is_unchanged() {
        let registry = ToolRegistry::build(vec![Box::new(TimedTool {
            name: "fast".into(),
            timeout: None,
            sleep: Duration::from_millis(1),
        })])
        .unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("fast", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        let results = tool_results_in(&session);
        assert_eq!(results.len(), 1);
        match results[0] {
            ContentBlock::ToolResult { is_error, .. } => {
                assert!(!is_error, "默认 None 的短调用应成功");
            }
            other => panic!("期望 ToolResult，得到 {other:?}"),
        }
    }

    /// U3：`RuntimeContext.subagent` 经 `BasicLoop` 落到工具看到的 `ToolContext.subagent`。
    #[tokio::test]
    async fn subagent_runner_reaches_tool_context() {
        struct ProbeRunner;
        impl ys_tool::SubagentRunner for ProbeRunner {}

        struct SeenTool(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl Tool for SeenTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec::new("seen", "records subagent mount", serde_json::json!({}))
            }
            async fn call(
                &self,
                _input: serde_json::Value,
                ctx: ToolContext<'_>,
            ) -> Result<CoreToolResult, ys_tool::ToolError> {
                if ctx.subagent.is_some() {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
                Ok(CoreToolResult::text("ok", false))
            }
        }

        let seen = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistry::build(vec![Box::new(SeenTool(seen.clone()))]).unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("seen", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let runner = ProbeRunner;
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            ctx.subagent = Some(&runner);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "工具应看到经 RuntimeContext 挂载的 subagent runner（三跳注入）"
        );
    }

    // ───────────────────────── 刀 6：并行工具批（§4.4 六条） ─────────────────────────

    /// 可声明并发安全的 spy：记录「同时在跑」的峰值。
    struct ConcTool {
        name: String,
        safe: bool,
        sleep: Duration,
        active: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tool for ConcTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(self.name.as_str(), "conc probe", serde_json::json!({}))
        }
        fn is_concurrency_safe(&self) -> bool {
            self.safe
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<CoreToolResult, ys_tool::ToolError> {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(self.sleep).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(CoreToolResult::text(format!("{} ok", self.name), false))
        }
    }

    /// 一次响应发 N 个工具调用；第二次调用返回文本收尾。
    struct MultiToolModel {
        calls: Vec<(String, String)>,
        round: AtomicUsize,
    }

    impl MultiToolModel {
        fn new(calls: &[(&str, &str)]) -> Self {
            Self {
                calls: calls
                    .iter()
                    .map(|(id, n)| (id.to_string(), n.to_string()))
                    .collect(),
                round: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl Model for MultiToolModel {
        fn model_id(&self) -> &str {
            "multi"
        }
        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            let round = self.round.fetch_add(1, Ordering::SeqCst);
            let message = if round == 0 {
                Message {
                    role: Role::Assistant,
                    content: self
                        .calls
                        .iter()
                        .map(|(id, name)| ContentBlock::ToolUse {
                            id: ys_core::ToolCallId(id.clone()),
                            name: name.clone(),
                            arguments: serde_json::json!({}),
                        })
                        .collect(),
                }
            } else {
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                }
            };
            Ok(ys_model::ModelResponse {
                message,
                usage: Usage::default(),
                finish_reason: if round == 0 {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                },
            })
        }
    }

    /// 事件流里 `ToolCall` / `ToolResult` 的 (kind, id) 序列。
    fn call_result_order(events: &CollectingSink) -> Vec<(&'static str, String)> {
        events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolCall { call } => Some(("C", call.id.0.clone())),
                AgentEvent::ToolResult { id, .. } => Some(("R", id.0.clone())),
                _ => None,
            })
            .collect()
    }

    fn assert_calls_precede_results(
        order: &[(&'static str, String)],
        expected_calls: usize,
        expected_results: usize,
    ) {
        assert_eq!(order.len(), expected_calls + expected_results);
        assert!(
            order[..expected_calls].iter().all(|(kind, _)| *kind == "C"),
            "全部 ToolCall 必须先于任何 ToolResult：{order:?}"
        );
        assert!(
            order[expected_calls..].iter().all(|(kind, _)| *kind == "R"),
            "全部 ToolCall 发完后才允许出现 ToolResult：{order:?}"
        );
    }

    fn result_ids_in(order: &[(&'static str, String)]) -> Vec<String> {
        order
            .iter()
            .filter(|&(kind, _)| *kind == "R")
            .map(|(_, id)| id.clone())
            .collect()
    }

    fn tool_result_pairs(events: &CollectingSink) -> Vec<(String, String)> {
        events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolResult { id, result } => {
                    Some((id.0.clone(), result.content.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn tool_result_ids_in(session: &MemorySession) -> Vec<String> {
        session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.0.clone()),
                _ => None,
            })
            .collect()
    }

    fn conc_tool_registry(
        specs: &[(&str, bool, u64)],
    ) -> (ToolRegistry, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let tools: Vec<Box<dyn Tool>> = specs
            .iter()
            .map(|(name, safe, ms)| {
                Box::new(ConcTool {
                    name: name.to_string(),
                    safe: *safe,
                    sleep: Duration::from_millis(*ms),
                    active: active.clone(),
                    peak: peak.clone(),
                }) as Box<dyn Tool>
            })
            .collect();
        (ToolRegistry::build(tools).unwrap(), active, peak)
    }

    async fn run_batch(
        registry: &ToolRegistry,
        model: &MultiToolModel,
        max_parallel: usize,
    ) -> (Vec<(&'static str, String)>, std::time::Duration) {
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(5);
        limits.max_parallel_tools = max_parallel;
        let started = std::time::Instant::now();
        {
            let mut ctx = make_ctx(model, registry, &mut session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        (call_result_order(&events), started.elapsed())
    }

    /// 并行段也吃插话：紧跟串行屏障的并发只读段也被跳过（插话在屏障工具执行时到达）。
    #[tokio::test]
    async fn steer_skips_parallel_segment_too() {
        struct SteerPushingTool {
            boundary: Arc<ys_protocol::QueueBoundarySource>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl Tool for SteerPushingTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec::new("barrier", "pushes a steer", serde_json::json!({}))
            }
            async fn call(
                &self,
                _input: serde_json::Value,
                _ctx: ToolContext<'_>,
            ) -> Result<CoreToolResult, ys_tool::ToolError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.boundary.push(Boundary::Steer(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "先别搜".into(),
                    }],
                }));
                Ok(CoreToolResult::text("barrier done", false))
            }
        }

        let boundary = Arc::new(ys_protocol::QueueBoundarySource::new());
        let barrier_calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(SteerPushingTool {
            boundary: boundary.clone(),
            calls: barrier_calls.clone(),
        })];
        for (name, sleep) in [("a", 60u64), ("b", 60u64)] {
            tools.push(Box::new(ConcTool {
                name: name.to_string(),
                safe: true,
                sleep: Duration::from_millis(sleep),
                active: active.clone(),
                peak: peak.clone(),
            }));
        }
        let registry = ToolRegistry::build(tools).unwrap();

        // 一批：串行屏障 `barrier` → 两个并发只读 `a` / `b`。
        let model = MultiToolModel::new(&[("1", "barrier"), ("2", "a"), ("3", "b")]);
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(5);
        limits.max_parallel_tools = 4;
        {
            let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits)
                .with_boundary(boundary.clone());
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        assert_eq!(barrier_calls.load(Ordering::SeqCst), 1, "屏障工具自己跑了");
        let tool_calls = events
            .events()
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolCall { .. }))
            .count();
        assert_eq!(tool_calls, 1, "只有屏障工具发了 ToolCall；并发段被插话跳过");
        assert_eq!(
            active.load(Ordering::SeqCst),
            0,
            "并发只读工具一次都没被调用"
        );
    }

    /// §4.4-1：**默认串行**（两个 `false`）⇒ 事件序列 `C1,R1,C2,R2`，且无重叠。
    #[tokio::test]
    async fn batch_is_serial_by_default_and_keeps_order() {
        let (registry, _, peak) = conc_tool_registry(&[("a", false, 40), ("b", false, 40)]);
        let model = MultiToolModel::new(&[("1", "a"), ("2", "b")]);
        let (order, _) = run_batch(&registry, &model, 4).await;
        assert_eq!(
            order,
            vec![
                ("C", "1".into()),
                ("R", "1".into()),
                ("C", "2".into()),
                ("R", "2".into())
            ],
            "默认串行：C1,R1,C2,R2"
        );
        assert_eq!(peak.load(Ordering::SeqCst), 1, "串行不得有重叠执行");
    }

    /// §4.4-2：每个都声明 safe ⇒ 并行；只钉「全部 ToolCall 先发」、结果各一次、峰值并发 2。
    #[tokio::test]
    async fn batch_is_parallel_when_every_tool_is_safe() {
        let (registry, _, peak) = conc_tool_registry(&[("a", true, 250), ("b", true, 250)]);
        let model = MultiToolModel::new(&[("1", "a"), ("2", "b")]);
        let (order, _) = run_batch(&registry, &model, 4).await;
        assert_calls_precede_results(&order, 2, 2);
        let mut result_ids = result_ids_in(&order);
        result_ids.sort();
        assert_eq!(result_ids, vec!["1", "2"]);
        assert_eq!(peak.load(Ordering::SeqCst), 2, "两个 safe 工具应真的并发");
    }

    /// `[safe, unsafe]`：非安全工具是串行屏障 —— `a` 自成单元素并行段、`b` 是 `Serial`，形状仍 `C1,R1,C2,R2`。
    #[tokio::test]
    async fn mixed_batch_keeps_barrier_and_no_overlap() {
        let (registry, _, peak) = conc_tool_registry(&[("a", true, 60), ("b", false, 60)]);
        let model = MultiToolModel::new(&[("1", "a"), ("2", "b")]);
        let (order, _) = run_batch(&registry, &model, 4).await;
        assert_eq!(
            order,
            vec![
                ("C", "1".into()),
                ("R", "1".into()),
                ("C", "2".into()),
                ("R", "2".into())
            ],
            "屏障两侧不得重叠：单元素段 = C,R 相邻"
        );
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }

    /// C5 的核心收益：`[safe, safe, unsafe]` ⇒ 前两个真的并发，形状 `C1,C2,R1,R2,C3,R3`，峰值并发 2。
    #[tokio::test]
    async fn leading_safe_run_is_parallel_before_the_barrier() {
        let (registry, _, peak) =
            conc_tool_registry(&[("a", true, 200), ("b", true, 200), ("c", false, 200)]);
        let model = MultiToolModel::new(&[("1", "a"), ("2", "b"), ("3", "c")]);
        let (order, _) = run_batch(&registry, &model, 4).await;

        assert_eq!(
            order,
            vec![
                ("C", "1".into()),
                ("C", "2".into()),
                ("R", "1".into()),
                ("R", "2".into()),
                ("C", "3".into()),
                ("R", "3".into())
            ],
            "前两个连着发、结果紧随其后；屏障单独一段：{order:?}"
        );
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "两个 safe 工具必须真的并发（旧实现会整批串行 ⇒ 峰值 1）"
        );
    }

    /// registry 未命中归非安全、自成 `Serial` 段：它仍需一条 `tool not found` 结果，且并行段的 `.expect("已确认命中")` 会 panic。
    #[tokio::test]
    async fn unknown_tool_in_batch_is_a_barrier_not_parallel() {
        // registry 只有 `a` / `c`；模型却调了不存在的 `nope` 夹在中间。
        let (registry, _, peak) = conc_tool_registry(&[("a", true, 60), ("c", true, 60)]);
        let model = MultiToolModel::new(&[("1", "a"), ("2", "nope"), ("3", "c")]);
        let (order, _) = run_batch(&registry, &model, 4).await;

        assert_eq!(
            order,
            vec![
                ("C", "1".into()),
                ("R", "1".into()),
                ("C", "2".into()),
                ("R", "2".into()),
                ("C", "3".into()),
                ("R", "3".into())
            ],
            "未命中工具必须是串行屏障：{order:?}"
        );
        assert_eq!(peak.load(Ordering::SeqCst), 1, "屏障两侧不得并发");
    }

    /// `[safe, unsafe, safe]` ⇒ 屏障把只读切碎、完全不并行；这是设计已知代价，防止为提高并行度跨过屏障。
    #[tokio::test]
    async fn safe_runs_separated_by_barrier_do_not_parallelize() {
        let (registry, _, peak) =
            conc_tool_registry(&[("a", true, 60), ("b", false, 60), ("c", true, 60)]);
        let model = MultiToolModel::new(&[("1", "a"), ("2", "b"), ("3", "c")]);
        let (order, _) = run_batch(&registry, &model, 4).await;

        assert_eq!(
            order,
            vec![
                ("C", "1".into()),
                ("R", "1".into()),
                ("C", "2".into()),
                ("R", "2".into()),
                ("C", "3".into()),
                ("R", "3".into())
            ],
            "屏障两侧的两段各只有一个元素 ⇒ 不并发"
        );
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }

    /// §4.4-5：并发上限 `max_parallel_tools` 被遵守（4 个 safe、上限 2 ⇒ 峰值 ≤ 2）。
    #[tokio::test]
    async fn parallel_respects_max_parallel_tools() {
        let (registry, _, peak) = conc_tool_registry(&[
            ("a", true, 60),
            ("b", true, 60),
            ("c", true, 60),
            ("d", true, 60),
        ]);
        let model = MultiToolModel::new(&[("1", "a"), ("2", "b"), ("3", "c"), ("4", "d")]);
        let (order, _) = run_batch(&registry, &model, 2).await;
        assert_eq!(peak.load(Ordering::SeqCst), 2, "峰值并发不得超过上限");
        assert_calls_precede_results(&order, 4, 4);
        let mut result_ids = result_ids_in(&order);
        result_ids.sort();
        assert_eq!(result_ids, vec!["1", "2", "3", "4"]);
    }

    /// `max_parallel_tools = 0` 必须被 `.max(1)` 钳成 1，否则 `buffer_unordered` 不推进。
    #[tokio::test]
    async fn zero_max_parallel_tools_is_clamped_to_one() {
        let (registry, _, peak) = conc_tool_registry(&[("a", true, 20), ("b", true, 20)]);
        let model = MultiToolModel::new(&[("1", "a"), ("2", "b")]);
        let (order, _) =
            tokio::time::timeout(Duration::from_secs(2), run_batch(&registry, &model, 0))
                .await
                .expect("max_parallel_tools=0 必须被钳成 1，而不是让并行流停住");

        assert_calls_precede_results(&order, 2, 2);
        assert_eq!(peak.load(Ordering::SeqCst), 1, "钳成 1 后只允许单路推进");
    }

    struct NotifyOnToolResult {
        inner: CollectingSink,
        notify: Arc<tokio::sync::Notify>,
        tool_result_id: &'static str,
    }

    impl EventSink for NotifyOnToolResult {
        fn try_emit(&mut self, event: AgentEvent) -> Result<(), AgentEvent> {
            if matches!(
                &event,
                AgentEvent::ToolResult { id, .. } if id.0 == self.tool_result_id
            ) {
                self.notify.notify_one();
            }
            self.inner.try_emit(event)
        }

        fn emit<'a>(
            &'a mut self,
            event: AgentEvent,
        ) -> Pin<Box<dyn Future<Output = Result<(), ys_core::EventError>> + Send + 'a>> {
            Box::pin(async move {
                let _ = self.try_emit(event);
                Ok(())
            })
        }
    }

    /// 声明并发安全；带 `release` 的工具会等测试发信号后才完成。
    struct GatedTool {
        name: String,
        release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        is_error: bool,
    }

    #[async_trait::async_trait]
    impl Tool for GatedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(
                self.name.as_str(),
                "gated conc probe",
                serde_json::json!({}),
            )
        }
        fn is_concurrency_safe(&self) -> bool {
            true
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<CoreToolResult, ys_tool::ToolError> {
            let release = self.release.lock().unwrap().take();
            if let Some(release) = release {
                release
                    .await
                    .map_err(|_| ys_tool::ToolError::Execution("gate dropped".into()))?;
            }
            Ok(CoreToolResult::text(
                if self.is_error {
                    format!("{} failed", self.name)
                } else {
                    format!("{} ok", self.name)
                },
                self.is_error,
            ))
        }
    }

    /// 结果按完成顺序即时发事件，但 Step 9c 回喂的单条消息仍按原 tool-call 顺序（退回 `buffered` 会双方互等超时）。
    #[tokio::test]
    async fn parallel_results_follow_completion_while_session_keeps_call_order() {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let registry = ToolRegistry::build(vec![
            Box::new(GatedTool {
                name: "slow".into(),
                release: Mutex::new(Some(release_rx)),
                is_error: false,
            }),
            Box::new(GatedTool {
                name: "fast".into(),
                release: Mutex::new(None),
                is_error: false,
            }),
        ])
        .unwrap();
        let model = MultiToolModel::new(&[("slow", "slow"), ("fast", "fast")]);
        let notify = Arc::new(tokio::sync::Notify::new());
        let mut events = NotifyOnToolResult {
            inner: CollectingSink::new(),
            notify: notify.clone(),
            tool_result_id: "fast",
        };
        let mut session = MemorySession::new();

        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(3),
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                let run = BasicLoop.run_turn(AgentInput::text("go"), &mut ctx);
                let release = async {
                    notify.notified().await;
                    release_tx.send(()).unwrap();
                };
                let (run_result, ()) = tokio::join!(run, release);
                run_result.unwrap()
            })
            .await
            .expect("fast 的 ToolResult 必须在 slow 完成前发出，否则双方互等");
        }

        let order = call_result_order(&events.inner);
        assert_eq!(
            order,
            vec![
                ("C", "slow".into()),
                ("C", "fast".into()),
                ("R", "fast".into()),
                ("R", "slow".into()),
            ],
            "事件按完成顺序发结果，但全部 ToolCall 仍先发"
        );
        assert_eq!(
            tool_result_pairs(&events.inner),
            vec![
                ("fast".to_string(), "fast ok".to_string()),
                ("slow".to_string(), "slow ok".to_string()),
            ],
            "ToolResult 正文必须与对应 id 匹配，不能按完成顺序错配"
        );
        assert_eq!(
            tool_result_ids_in(&session),
            vec!["slow".to_string(), "fast".to_string()],
            "回喂模型的单条 User 消息必须保持原始 tool-call 顺序"
        );
    }

    /// 并行批中快速成功、慢速失败：快速结果即时发出，错误结果回喂后父回合继续。
    #[tokio::test]
    async fn parallel_error_result_continues_parent_turn() {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let registry = ToolRegistry::build(vec![
            Box::new(GatedTool {
                name: "slow-error".into(),
                release: Mutex::new(Some(release_rx)),
                is_error: true,
            }),
            Box::new(GatedTool {
                name: "fast-ok".into(),
                release: Mutex::new(None),
                is_error: false,
            }),
        ])
        .unwrap();
        let model = MultiToolModel::new(&[("slow-error", "slow-error"), ("fast-ok", "fast-ok")]);
        let notify = Arc::new(tokio::sync::Notify::new());
        let mut events = NotifyOnToolResult {
            inner: CollectingSink::new(),
            notify: notify.clone(),
            tool_result_id: "fast-ok",
        };
        let mut session = MemorySession::new();

        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(3),
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                let run = BasicLoop.run_turn(AgentInput::text("go"), &mut ctx);
                let release = async {
                    notify.notified().await;
                    release_tx.send(()).unwrap();
                };
                let (run_result, ()) = tokio::join!(run, release);
                run_result.unwrap()
            })
            .await
            .expect("并行批中 fast-ok 的结果必须立即发出，不能等待 slow-error 完成")
        };

        let order = call_result_order(&events.inner);
        assert_eq!(
            order,
            vec![
                ("C", "slow-error".into()),
                ("C", "fast-ok".into()),
                ("R", "fast-ok".into()),
                ("R", "slow-error".into()),
            ],
            "快速结果必须先发出，随后才是慢速错误结果"
        );
        assert_eq!(
            tool_result_pairs(&events.inner),
            vec![
                ("fast-ok".to_string(), "fast-ok ok".to_string()),
                ("slow-error".to_string(), "slow-error failed".to_string()),
            ]
        );
        assert_eq!(
            model.round.load(Ordering::SeqCst),
            2,
            "错误结果回喂后必须继续第二次模型调用"
        );
        assert_eq!(result.stop_reason, StopReason::Completed);

        let results = tool_results_in(&session);
        assert_eq!(results.len(), 2);
        assert!(matches!(
            results[0],
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: true,
                ..
            } if tool_call_id.0 == "slow-error"
        ));
        assert!(matches!(
            results[1],
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: false,
                ..
            } if tool_call_id.0 == "fast-ok"
        ));
    }

    struct ErrorThenSuccessModel {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Model for ErrorThenSuccessModel {
        fn model_id(&self) -> &str {
            "error-then-success"
        }
        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(if call == 0 {
                ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ys_core::ToolCallId("err-1".into()),
                            name: "unstable".into(),
                            arguments: serde_json::json!({}),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ToolCalls,
                }
            } else {
                ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: "recovered".into(),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                }
            })
        }
    }

    struct AlwaysFailTool;

    #[async_trait::async_trait]
    impl Tool for AlwaysFailTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new("unstable", "always errors", serde_json::json!({}))
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<CoreToolResult, ys_tool::ToolError> {
            Err(ys_tool::ToolError::Execution("boom".into()))
        }
    }

    /// 工具错误结果回喂后父回合继续；取消只由父边界决定。
    #[tokio::test]
    async fn error_tool_result_continues_parent_turn() {
        let registry = ToolRegistry::build(vec![Box::new(AlwaysFailTool)]).unwrap();
        let model = ErrorThenSuccessModel {
            calls: AtomicUsize::new(0),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(3),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            2,
            "错误结果后必须再调模型"
        );
        assert_eq!(result.stop_reason, StopReason::Completed);
        let results = tool_results_in(&session);
        assert_eq!(results.len(), 1);
        assert!(matches!(
            results[0],
            ContentBlock::ToolResult { is_error: true, .. }
        ));
        assert!(
            result
                .final_message
                .as_ref()
                .is_some_and(|m| content_has_text(m, "recovered")),
            "第二次模型调用应正常收尾"
        );
    }

    /// N8：工具之间 abort ⇒ 第二个不得被执行或发事件（探针在 emit `ToolCall` 之前）。
    #[tokio::test]
    async fn abort_between_tools_stops_the_next_tool() {
        struct AbortingTool {
            name: String,
            calls: Arc<AtomicUsize>,
            boundary: Arc<ys_protocol::QueueBoundarySource>,
        }

        #[async_trait::async_trait]
        impl Tool for AbortingTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec::new(self.name.as_str(), "aborts the turn", serde_json::json!({}))
            }
            async fn call(
                &self,
                _input: serde_json::Value,
                _ctx: ToolContext<'_>,
            ) -> Result<CoreToolResult, ys_tool::ToolError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.boundary.push(Boundary::Abort);
                Ok(CoreToolResult::text("aborted", false))
            }
        }

        let boundary = Arc::new(ys_protocol::QueueBoundarySource::new());
        let first_calls = Arc::new(AtomicUsize::new(0));
        let second_calls = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistry::build(vec![
            Box::new(AbortingTool {
                name: "aborting".into(),
                calls: first_calls.clone(),
                boundary: boundary.clone(),
            }),
            Box::new(CountingNamedTool {
                name: "second".into(),
                calls: second_calls.clone(),
            }),
        ])
        .unwrap();

        let model = MultiToolModel::new(&[("aborting", "aborting"), ("second", "second")]);
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(3),
            )
            .with_boundary(boundary.clone());
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(
            first_calls.load(Ordering::SeqCst),
            1,
            "第一个工具应执行一次"
        );
        assert_eq!(
            second_calls.load(Ordering::SeqCst),
            0,
            "abort 之后不得再发起下一个工具"
        );
        assert_eq!(result.stop_reason, StopReason::Cancelled);
        // 探针在 emit `ToolCall` **之前** ⇒ 被中止的那次调用连事件都不发。
        let second_call_events = events
            .events()
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    AgentEvent::ToolCall { call } if call.name == "second"
                )
            })
            .count();
        assert_eq!(
            second_call_events,
            0,
            "被中止的工具不得发出 ToolCall 事件，实际事件：{:?}",
            events.events()
        );
    }

    /// 名字可配的计数工具（注册表里的实例与测试持有的计数器必须是**同一个**）。
    struct CountingNamedTool {
        name: String,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tool for CountingNamedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(
                self.name.as_str(),
                "counts invocations",
                serde_json::json!({}),
            )
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<CoreToolResult, ys_tool::ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(CoreToolResult::text("ok", false))
        }
    }

    /// 父边界在入口已取消：零模型调用，且只发一条 `RunFinished{Cancelled}`。
    #[tokio::test]
    async fn parent_boundary_pre_cancel_makes_zero_model_calls() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = CountingModel {
            calls: Mutex::new(0),
        };
        let boundary = ys_protocol::QueueBoundarySource::new();
        boundary.push(Boundary::Abort);
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(3),
            )
            .with_boundary(std::sync::Arc::new(boundary));
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(*model.calls.lock().unwrap(), 0, "预取消不得调用模型");
        assert_eq!(result.stop_reason, StopReason::Cancelled);
        assert_eq!(result.rounds, 0);
        assert!(session.messages().is_empty());
        let terminals: Vec<_> = events
            .events()
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    AgentEvent::RunFinished { .. } | AgentEvent::RunFailed { .. }
                )
            })
            .collect();
        assert_eq!(terminals.len(), 1);
        assert!(matches!(
            terminals[0],
            AgentEvent::RunFinished {
                stop_reason: StopReason::Cancelled,
                rounds: 0,
                ..
            }
        ));
    }

    /// 模型恒返回 `ModelError::Cancelled`（可带 partial）—— 钉住「中止不是故障」这条分流。
    struct CancellingModel {
        partial: Option<Message>,
        calls: AtomicUsize,
    }

    impl CancellingModel {
        fn with_partial(text: &str) -> Self {
            Self {
                partial: Some(Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text { text: text.into() }],
                }),
                calls: AtomicUsize::new(0),
            }
        }

        fn without_partial() -> Self {
            Self {
                partial: None,
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl Model for CancellingModel {
        fn model_id(&self) -> &str {
            "cancelling"
        }
        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ModelError::Cancelled {
                partial: self.partial.clone(),
            })
        }
    }

    /// N4：模型返回 `Cancelled` ⇒ 以 `RunFinished{Cancelled}` 收场、不发 `RunFailed`（中止不是故障）。
    #[tokio::test]
    async fn model_cancelled_finishes_with_cancelled_and_never_run_failed() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = CancellingModel::without_partial();
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(3),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(result.stop_reason, StopReason::Cancelled);
        assert!(
            !events
                .events()
                .iter()
                .any(|e| matches!(e, AgentEvent::RunFailed { .. })),
            "中止不是故障 ⇒ 不得发 RunFailed，实际事件：{:?}",
            events.events()
        );
        let terminals: Vec<_> = events
            .events()
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    AgentEvent::RunFinished { .. } | AgentEvent::RunFailed { .. }
                )
            })
            .collect();
        assert_eq!(terminals.len(), 1, "终局事件恰好一条");
        assert!(matches!(
            terminals[0],
            AgentEvent::RunFinished {
                stop_reason: StopReason::Cancelled,
                ..
            }
        ));
    }

    /// 顺序可观测的 session/sink 替身：两者往同一个日志里追加标记，可读出「partial 落库」与「`RunFinished` 发出」的先后。
    struct OrderedLog {
        entries: Mutex<Vec<String>>,
    }

    impl OrderedLog {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entries: Mutex::new(Vec::new()),
            })
        }

        fn entries(&self) -> Vec<String> {
            self.entries.lock().expect("顺序日志锁").clone()
        }
    }

    /// 记录 append 时刻的会话内容是否已含指定文本。
    struct OrderedSession {
        inner: MemorySession,
        log: Arc<OrderedLog>,
        marker: String,
    }

    #[async_trait::async_trait]
    impl Session for OrderedSession {
        fn messages(&self) -> &[Message] {
            self.inner.messages()
        }

        async fn append(&mut self, message: Message) -> Result<(), ys_session::SessionError> {
            let has_marker = message
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if *text == self.marker));
            self.log.entries.lock().expect("顺序日志锁").push(format!(
                "append:{}",
                if has_marker { "partial" } else { "other" }
            ));
            self.inner.append(message).await
        }
    }

    /// 记录终局事件发出时刻，日志里此刻是否已含 partial。
    struct OrderedSink {
        log: Arc<OrderedLog>,
        events: Vec<AgentEvent>,
    }

    impl EventSink for OrderedSink {
        fn try_emit(&mut self, event: AgentEvent) -> Result<(), AgentEvent> {
            if matches!(event, AgentEvent::RunFinished { .. }) {
                self.log
                    .entries
                    .lock()
                    .expect("顺序日志锁")
                    .push("RunFinished".to_string());
            }
            self.events.push(event);
            Ok(())
        }

        fn emit<'a>(
            &'a mut self,
            event: AgentEvent,
        ) -> Pin<Box<dyn Future<Output = Result<(), ys_core::EventError>> + Send + 'a>> {
            Box::pin(async move {
                let _ = self.try_emit(event);
                Ok(())
            })
        }
    }

    /// N5：`Cancelled { partial }` 的文本必须落进会话，因为 partial 是已付费内容，丢掉等于白烧 token。
    #[tokio::test]
    async fn model_cancelled_partial_is_appended_to_session() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = CancellingModel::with_partial("半句话");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(3),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(result.stop_reason, StopReason::Cancelled);
        assert!(
            session
                .messages()
                .iter()
                .any(|m| content_has_text(m, "半句话")),
            "partial 必须落进会话历史，实际会话：{:?}",
            session.messages()
        );
        // `final_message` 同样携带那段文本 —— 消费端据此显示「已产出什么」。
        assert!(
            result
                .final_message
                .as_ref()
                .is_some_and(|m| content_has_text(m, "半句话")),
            "final_message 应是 partial，实际：{:?}",
            result.final_message
        );
    }

    /// N5′：先 append partial、再发 `RunFinished` —— 顺序颠倒会让已完结的回合丢掉后面的 partial。
    #[tokio::test]
    async fn model_cancelled_appends_partial_before_run_finished() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = CancellingModel::with_partial("半句话");
        let log = OrderedLog::new();
        let mut session = OrderedSession {
            inner: MemorySession::new(),
            log: log.clone(),
            marker: "半句话".to_string(),
        };
        let mut events = OrderedSink {
            log: log.clone(),
            events: Vec::new(),
        };
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(3),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        let entries = log.entries();
        let partial_at = entries
            .iter()
            .position(|e| e == "append:partial")
            .unwrap_or_else(|| panic!("partial 未落库，顺序日志：{:?}", entries));
        let finished_at = entries
            .iter()
            .position(|e| e == "RunFinished")
            .unwrap_or_else(|| panic!("未发出 RunFinished，顺序日志：{:?}", entries));
        assert!(
            partial_at < finished_at,
            "partial 必须**先**落库、再发 RunFinished（顺序日志：{:?}）",
            entries
        );
    }

    /// N6：取消后不再发起下一次模型调用（模型调用计数 == 1），否则违背用户意图并白烧 token。
    #[tokio::test]
    async fn model_cancelled_stops_after_first_model_call() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = CancellingModel::without_partial();
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(result.stop_reason, StopReason::Cancelled);
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            1,
            "取消后不得再发起模型调用"
        );
    }

    /// 会话里所有 `ToolResult` block（按出现顺序）。
    fn tool_results_in(session: &MemorySession) -> Vec<&ContentBlock> {
        session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
            .collect()
    }

    /// 消息里是否含**恰好等于** `text` 的文本块（子串会把 "done" 误命中别处）。
    fn content_has_text(msg: &Message, text: &str) -> bool {
        msg.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text: t } if t == text))
    }

    /// N1：被截断的那批工具一个都不执行（`SpyTool` 计数 0）—— 断言这改动全部意义的地方。
    #[tokio::test]
    async fn truncated_tool_calls_are_not_executed() {
        let (spy, calls) = SpyTool::new();
        let registry = ToolRegistry::build(vec![Box::new(spy)]).unwrap();
        let model = MockModel::new("m");
        model.push_truncated_tool_call("spy", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "被截断的工具**一个都不得执行**（否则拿半个 payload 就去写文件）"
        );

        // 事件：必须有一条 ResponseTruncated，且 dropped_tool_calls = 1
        assert!(
            events.events().iter().any(|e| matches!(
                e,
                AgentEvent::ResponseTruncated {
                    dropped_tool_calls: 1
                }
            )),
            "必须发出 ResponseTruncated{{dropped_tool_calls: 1}}：{:?}",
            events.events()
        );

        // 会话：每个被作废的 tool_use 都拿到一条 is_error 结果，话术含 "truncated"
        let results = tool_results_in(&session);
        assert_eq!(results.len(), 1, "配对完整性：1 个 tool_use ⇒ 1 条结果");
        match results[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(*is_error, "作废的结果必须是 is_error（别让模型以为成功了）");
                assert!(
                    content.contains("截断"),
                    "回喂话术必须点明「被截断」，实际 = {content:?}"
                );
            }
            other => panic!("unreachable: {other:?}"),
        }

        // 模型被调了第二次：第二轮那条 "done" 出现在会话里（在结果消息之后）
        assert_eq!(result.stop_reason, StopReason::Completed, "第二轮照常收场");
        assert_eq!(result.rounds, 2, "第 1 轮作废 → 第 2 轮拿回控制权");
        assert!(
            session
                .messages()
                .iter()
                .any(|m| m.role == Role::Assistant && content_has_text(m, "done")),
            "第二轮的模型输出必须落地（证明 continue 让循环再调了一次 model）：{:?}",
            session.messages()
        );
    }

    /// N2：续写一次仍被截断 ⇒ 以 `StopReason::Truncated` 如实收场，绝不伪装成 `Completed`。
    #[tokio::test]
    async fn truncated_text_twice_ends_turn_as_truncated() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = MockModel::new("m");
        model.push_truncated_text("half an answer");
        model.push_truncated_text("still too long");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(4000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(
            result.stop_reason,
            StopReason::Truncated,
            "续写一次仍被截断**不得**伪装成 Completed"
        );
        assert_eq!(
            result.rounds, 2,
            "第一次截断续写一轮、第二次截断收场 ⇒ 共 2 轮"
        );
        // 截断的文本仍作为 final_message 交出去（半句答案总比没有好，但不能标成完成）
        assert!(
            result
                .final_message
                .as_ref()
                .is_some_and(|m| content_has_text(m, "still too long")),
            "被截断的文本应仍带出，实际 = {:?}",
            result.final_message
        );

        let terminal: Vec<_> = events
            .events()
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    AgentEvent::RunFinished { .. } | AgentEvent::RunFailed { .. }
                )
            })
            .collect();
        assert_eq!(terminal.len(), 1, "终局事件不变量：恰好一个");
        assert!(
            matches!(
                terminal[0],
                AgentEvent::RunFinished {
                    stop_reason: StopReason::Truncated,
                    ..
                }
            ),
            "终局事件必须是 RunFinished{{Truncated}}，实际 = {:?}",
            terminal[0]
        );
        assert!(
            events.events().iter().any(|e| matches!(
                e,
                AgentEvent::ResponseTruncated {
                    dropped_tool_calls: 0
                }
            )),
            "纯文本截断也要发 ResponseTruncated（dropped = 0）：{:?}",
            events.events()
        );

        // 截断通知是非终局事件，必须先于终局事件 RunFinished。
        let truncated_at = events
            .events()
            .iter()
            .position(|e| matches!(e, AgentEvent::ResponseTruncated { .. }))
            .expect("截断时必须发出 ResponseTruncated");
        let finished_at = events
            .events()
            .iter()
            .position(|e| matches!(e, AgentEvent::RunFinished { .. }))
            .expect("回合终局必须发出 RunFinished");
        assert!(
            truncated_at < finished_at,
            "顺序不变量：ResponseTruncated（下标 {truncated_at}）必须先于 RunFinished\
             （下标 {finished_at}）—— 先告知「被截断了」，再收场：{:?}",
            events.events()
        );
    }

    /// N2b（核心回归）：纯文本被截断 ⇒ 回喂续写提示、回合继续，而不是就地终结。
    #[tokio::test]
    async fn truncated_text_continues_once_then_completes() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = MockModel::new("m");
        model.push_truncated_text("first half");
        model.push_text("second half"); // 只有循环继续才会被消费
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(4000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        let all_text: String = session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("|");

        assert_eq!(
            result.rounds, 2,
            "截断后应继续调模型一轮：session={all_text:?}"
        );
        assert_eq!(
            result.stop_reason,
            StopReason::Completed,
            "续写完成后应判 Completed：session={all_text:?}"
        );
        assert!(
            all_text.contains("second half"),
            "续写必须落地：session={all_text:?}"
        );
        assert!(
            session.messages().iter().any(|m| {
                m.role == Role::User
                    && m.content.iter().any(|b| {
                        matches!(
                            b,
                            ContentBlock::Text { text } if text == TRUNCATED_CONTINUE_PROMPT
                        )
                    })
            }),
            "会话里必须有续写催促消息（模型据此知道要接着做）：{all_text:?}"
        );
    }

    /// N3（回归护栏）：未截断的 tool call 照常执行 —— 新分支不得误伤既有行为。
    #[tokio::test]
    async fn non_truncated_tool_calls_still_execute() {
        let (spy, calls) = SpyTool::new();
        let registry = ToolRegistry::build(vec![Box::new(spy)]).unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("spy", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "正常收尾的 tool call 必须照常执行（计数应为 1）"
        );
        assert_eq!(result.stop_reason, StopReason::Completed);
        assert!(
            !events
                .events()
                .iter()
                .any(|e| matches!(e, AgentEvent::ResponseTruncated { .. })),
            "未截断 ⇒ 不得发出 ResponseTruncated：{:?}",
            events.events()
        );
    }

    /// 单条响应里含两个 tool_use 的截断模型：`push_truncated_tool_call` 每次只出一个，覆盖不到真实 provider 的形状（只给 `tool_calls[0]` 合成结果会被漏检）。
    struct TwoTruncatedCallsModel {
        calls: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl Model for TwoTruncatedCallsModel {
        fn model_id(&self) -> &str {
            "two-truncated-calls"
        }
        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            let idx = {
                let mut calls = self.calls.lock().unwrap();
                let idx = *calls;
                *calls += 1;
                idx
            };
            if idx == 0 {
                // 第 1 轮：**一条**被截断的响应，里面挂着两个工具块
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![
                            ContentBlock::ToolUse {
                                id: ys_core::ToolCallId("tc-a".into()),
                                name: "spy-a".into(),
                                arguments: serde_json::json!({}),
                            },
                            ContentBlock::ToolUse {
                                id: ys_core::ToolCallId("tc-b".into()),
                                name: "spy-b".into(),
                                arguments: serde_json::json!({}),
                            },
                        ],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Length,
                })
            } else {
                // 第 2 轮：作废回喂后模型改小步，正常收尾
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: "done".into(),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                })
            }
        }
    }

    /// N4：配对完整性 —— 整批作废时每个 `ToolUse` 都必须拿到一条 `ToolResult`，否则下一轮请求被真实 provider 直接 400。
    #[tokio::test]
    async fn truncated_tool_calls_satisfy_pairing_invariant() {
        // 两个工具名都真注册：否则本用例对截断保护零判别力（见函数注释）。
        let (spy_a, calls_a) = SpyTool::new_named("spy-a");
        let (spy_b, calls_b) = SpyTool::new_named("spy-b");
        let registry = ToolRegistry::build(vec![Box::new(spy_a), Box::new(spy_b)]).unwrap();
        let model = TwoTruncatedCallsModel {
            calls: Mutex::new(0),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(1000, 0),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }

        assert_eq!(
            calls_a.load(Ordering::SeqCst),
            0,
            "整批作废 ⇒ spy-a 不得被执行（计数 1 说明 guard 失效、真去执行了半个 payload）"
        );
        assert_eq!(
            calls_b.load(Ordering::SeqCst),
            0,
            "整批作废 ⇒ spy-b 不得被执行（计数 1 说明 guard 失效、真去执行了半个 payload）"
        );

        // 事件：恰好一条 ResponseTruncated，且 dropped_tool_calls **恰好是 2**（整批作废）
        let truncated_events: Vec<_> = events
            .events()
            .iter()
            .filter(|e| matches!(e, AgentEvent::ResponseTruncated { .. }))
            .collect();
        assert_eq!(
            truncated_events.len(),
            1,
            "截断保护必须发出**恰好一条** ResponseTruncated：{:?}",
            events.events()
        );
        assert!(
            matches!(
                truncated_events[0],
                AgentEvent::ResponseTruncated {
                    dropped_tool_calls: 2
                }
            ),
            "dropped_tool_calls 必须恰好是 2（整批作废，不是只丢坏的）：{:?}",
            truncated_events[0]
        );

        // assistant 那批被作废的 tool_use 的 id 集合
        let use_ids: std::collections::BTreeSet<String> = session
            .messages()
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, .. } => Some(id.0.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(use_ids.len(), 2, "前置：一条响应里两个 tool_use");

        // 回喂的那条 user 消息里的结果 id 集合
        let paired = session
            .messages()
            .iter()
            .find(|m| {
                m.role == Role::User
                    && m.content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            })
            .expect("截断批次必须把工具结果回喂进会话");
        let result_blocks: Vec<&ContentBlock> = paired
            .content
            .iter()
            .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
            .collect();
        assert_eq!(
            result_blocks.len(),
            2,
            "配对完整性：2 个 tool_use ⇒ 必须合成 2 条结果，实际 = {result_blocks:?}"
        );

        let result_ids: std::collections::BTreeSet<String> = result_blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.0.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            result_ids, use_ids,
            "结果的 tool_call_id 集合必须与 tool_use 的 id 集合**完全一致**（ADR-0001）"
        );
        assert!(
            result_blocks
                .iter()
                .all(|b| matches!(b, ContentBlock::ToolResult { is_error: true, .. })),
            "作废的结果必须全是 is_error：{result_blocks:?}"
        );
    }

    /// 第一次 `complete` 回空响应，之后回正文；同时记下每轮请求的 `thinking`。
    struct EmptyThenTextModel {
        saw_thinking: Mutex<Vec<Option<ThinkingOverride>>>,
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Model for EmptyThenTextModel {
        fn model_id(&self) -> &str {
            "empty-then-text"
        }
        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            self.saw_thinking.lock().unwrap().push(request.thinking.clone());
            let n = self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: if n == 0 {
                        vec![]
                    } else {
                        vec![ContentBlock::Text {
                            text: "接着干".into(),
                        }]
                    },
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    /// 空产出催促的那一轮必须关掉思考；变异：删 `empty_retry_thinking_off` 臂 ⇒ 本用例红。
    #[tokio::test]
    async fn empty_retry_round_disables_thinking() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = EmptyThenTextModel {
            saw_thinking: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(result.stop_reason, StopReason::Completed);
        assert_eq!(result.rounds, 2, "第一轮空 ⇒ 催一次后第二轮成功");

        let seen = model.saw_thinking.lock().unwrap();
        assert_eq!(seen.len(), 2, "共两次模型调用");
        assert_eq!(seen[0], None, "第一轮不干预思考（逐字节不变）");
        assert_eq!(
            seen[1],
            Some(ThinkingOverride::off()),
            "空产出催促轮必须关掉思考"
        );
    }

    // ==================== 空 / 纯思考响应 ⇒ NoOutput ====================

    /// N6：无正文且无工具调用（含纯空白）⇒ `StopReason::NoOutput` 而非 `Completed`；喂两次空响应 ⇒ `rounds == 2`。
    #[tokio::test]
    async fn empty_response_ends_with_no_output_not_completed() {
        for payload in ["", "   "] {
            let registry = ToolRegistry::build(vec![]).unwrap();
            let model = MockModel::new("m");
            // 喂两次空 ⇒ 第一次催促、第二次仍空。
            model.push_text(payload);
            model.push_text(payload);
            let mut session = MemorySession::new();
            let mut events = CollectingSink::new();
            let result = {
                let mut ctx = make_ctx(
                    &model,
                    &registry,
                    &mut session,
                    &mut events,
                    RunLimits::new(5),
                );
                BasicLoop
                    .run_turn(AgentInput::text("go"), &mut ctx)
                    .await
                    .unwrap()
            };

            assert_eq!(
                result.rounds, 2,
                "空响应重试一次 ⇒ rounds == 2（payload={payload:?}）"
            );
            assert_eq!(
                result.stop_reason,
                StopReason::NoOutput,
                "payload={payload:?} 必须收为 NoOutput"
            );
            assert!(
                result.final_message.is_none(),
                "空产出不得有 final_message（payload={payload:?}）"
            );

            let finished = events.events().iter().find_map(|e| match e {
                AgentEvent::RunFinished { stop_reason, .. } => Some(stop_reason.clone()),
                _ => None,
            });
            assert_eq!(
                finished,
                Some(StopReason::NoOutput),
                "终局事件的 stop_reason 必须同值（payload={payload:?}）"
            );
        }
    }

    // ==================== 同批剩余调用被插话跳过 ====================

    /// 模型第 1 轮发两个串行工具调用，并在第 1 次 `complete` 时推一条 `Steer`。
    struct SteerBeforeBatchModel {
        boundary: Arc<ys_protocol::QueueBoundarySource>,
        steer_text: String,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Model for SteerBeforeBatchModel {
        fn model_id(&self) -> &str {
            "steer-before-batch"
        }

        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // 插话在工具批开始前就到了（最坏情形：整批都该被跳过）。
                self.boundary.push(Boundary::Steer(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: self.steer_text.clone(),
                    }],
                }));
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![
                            ContentBlock::ToolUse {
                                id: ys_core::ToolCallId("tc-1".into()),
                                name: "spy".into(),
                                arguments: serde_json::json!({}),
                            },
                            ContentBlock::ToolUse {
                                id: ys_core::ToolCallId("tc-2".into()),
                                name: "spy".into(),
                                arguments: serde_json::json!({}),
                            },
                        ],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                })
            } else {
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: "done".into(),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                })
            }
        }
    }

    /// 插话到达后，同批剩余的串行调用**不执行**、不发 `ToolCall` 事件，但结果仍回喂（配对完整）。
    #[tokio::test]
    async fn steer_skips_remaining_serial_calls_in_batch() {
        const MARKER: &str = "STEER-BEFORE-BATCH";
        let (spy, calls) = SpyTool::new();
        let registry = ToolRegistry::build(vec![Box::new(spy)]).unwrap();
        let boundary = Arc::new(ys_protocol::QueueBoundarySource::new());
        let model = SteerBeforeBatchModel {
            boundary: boundary.clone(),
            steer_text: MARKER.to_string(),
            calls: AtomicUsize::new(0),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            )
            .with_boundary(boundary.clone());
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        let tool_calls = events
            .events()
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolCall { .. }))
            .count();
        assert_eq!(
            tool_calls, 0,
            "插话已到 ⇒ 两个串行调用都不执行、不发 ToolCall"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "工具一次都没被调用");
        assert_eq!(result.rounds, 2, "插话进上下文后模型再跑一轮");
        assert!(
            session
                .messages()
                .iter()
                .any(|m| content_has_text(m, MARKER)),
            "插话必须进会话：{:?}",
            session.messages()
        );
        // I7：轮边界是**唯一**消费点 ⇒ 插话只进会话一次（不得被多次 drain 重复 append）。
        let steer_count = session
            .messages()
            .iter()
            .filter(|m| content_has_text(m, MARKER))
            .count();
        assert_eq!(steer_count, 1, "插话只能进会话一次，实际 {steer_count} 次");
        let steer_events = events
            .events()
            .iter()
            .filter(|e| matches!(e, AgentEvent::UserMessage { message } if content_has_text(message, MARKER)))
            .count();
        assert_eq!(
            steer_events, 1,
            "轮边界只 emit 一次 UserMessage，实际 {steer_events} 次"
        );
        // 两个 tool_use 都必须有配对的 tool_result（否则 provider 会报错）
        let tool_results = session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
            .count();
        assert_eq!(
            tool_results, 2,
            "配对完整性：两个 tool_use 各有一个 tool_result"
        );
    }

    // ==================== 收场前的轮边界拉取 ====================

    /// 模型调用期间往边界源投一条 `Steer` 的替身 model：第一次 `complete` 时推入，之后回纯文本走收场路径。
    struct SteerDuringFinalModel {
        boundary: Arc<ys_protocol::QueueBoundarySource>,
        steer_text: String,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Model for SteerDuringFinalModel {
        fn model_id(&self) -> &str {
            "steer-during-final"
        }

        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // 模型**正在生成最终答复**时，用户插话。
                self.boundary.push(Boundary::Steer(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: self.steer_text.clone(),
                    }],
                }));
            }
            Ok(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "final answer".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    /// 收场前必须拉一次轮边界：最终答复不经过下一轮，不拉会让窗口内到达的 `Steer` 随边界源销毁而静默消失。
    #[tokio::test]
    async fn steer_arriving_during_final_answer_is_not_lost() {
        const MARKER: &str = "STEER-DURING-FINAL";
        let registry = ToolRegistry::build(vec![]).unwrap();
        let boundary = Arc::new(ys_protocol::QueueBoundarySource::new());
        let model = SteerDuringFinalModel {
            boundary: boundary.clone(),
            steer_text: MARKER.to_string(),
            calls: AtomicUsize::new(0),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            )
            .with_boundary(boundary.clone());
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert!(
            session
                .messages()
                .iter()
                .any(|m| content_has_text(m, MARKER)),
            "插话必须进了会话（不能随边界源一起销毁）：{:?}",
            session.messages()
        );
        assert_eq!(
            result.rounds, 2,
            "取到插话就继续本轮 ⇒ 模型下一轮就能看到它（不能一轮就收场）"
        );
        assert!(
            events.events().iter().any(|e| matches!(
                e,
                AgentEvent::UserMessage { message }
                    if content_has_text(message, MARKER)
            )),
            "插话必须发出 UserMessage 事件（UI 靠它把本地行标为已生效）：{:?}",
            events.events()
        );
    }

    /// 收场前的边界拉取遇到 `Abort` ⇒ 以 `Cancelled` 收场（不是 `Completed`）。
    #[tokio::test]
    async fn abort_arriving_during_final_answer_cancels_the_turn() {
        struct AbortDuringFinalModel {
            boundary: Arc<ys_protocol::QueueBoundarySource>,
            calls: AtomicUsize,
        }

        #[async_trait]
        impl Model for AbortDuringFinalModel {
            fn model_id(&self) -> &str {
                "abort-during-final"
            }

            async fn complete(
                &self,
                _request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    self.boundary.push(Boundary::Abort);
                }
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: "final answer".into(),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                })
            }
        }

        let registry = ToolRegistry::build(vec![]).unwrap();
        let boundary = Arc::new(ys_protocol::QueueBoundarySource::new());
        let model = AbortDuringFinalModel {
            boundary: boundary.clone(),
            calls: AtomicUsize::new(0),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            )
            .with_boundary(boundary.clone());
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(
            result.stop_reason,
            StopReason::Cancelled,
            "收场前命中 Abort ⇒ 必须以 Cancelled 收场（不能伪装成 Completed）"
        );
    }

    // ==================== 空响应重试（第二批） ====================

    /// N12：首轮空 + 次轮正常 ⇒ `Completed`，会话里出现催促文案，`rounds == 2`。
    #[tokio::test]
    async fn empty_then_normal_completes_after_one_retry() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = MockModel::new("m");
        model.push_text("");
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(result.stop_reason, StopReason::Completed);
        assert_eq!(result.rounds, 2, "重试消耗一个 round");
        assert!(result.final_message.is_some(), "次轮有正文 ⇒ final_message");
        // 会话里出现催促消息（Role::User + 文案含「没有产出任何可见内容」）。
        assert!(
            session.messages().iter().any(|m| {
                m.role == Role::User
                    && m.content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("没有产出任何可见内容")))
            }),
            "应留下催促消息；session = {:?}",
            session.messages()
        );
    }

    /// N14：`retry_empty_response = false` ⇒ 首轮空即 `NoOutput`，`rounds == 1`。
    #[tokio::test]
    async fn empty_response_no_retry_when_disabled() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = MockModel::new("m");
        model.push_text("");
        // 故意再备一条：若实现错误地重试，会消费它并得到 Completed。
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(5);
        limits.retry_empty_response = false;
        let result = {
            let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(result.stop_reason, StopReason::NoOutput);
        assert_eq!(result.rounds, 1, "关闭重试 ⇒ 一轮即收场");
    }

    /// 未识别的 `finish_reason` 仍是合法空回复 ⇒ 同样催一次；变异点：换回 `== Stop` ⇒ `rounds == 1` 而红。
    #[tokio::test]
    async fn empty_response_with_unknown_finish_reason_still_retries() {
        struct UnknownFinishModel {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl Model for UnknownFinishModel {
            fn model_id(&self) -> &str {
                "unknown-finish"
            }

            async fn complete(
                &self,
                _request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let finish_reason = if n == 0 {
                    FinishReason::Other(String::new())
                } else {
                    FinishReason::Stop
                };
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: if n == 0 {
                            vec![]
                        } else {
                            vec![ContentBlock::Text {
                                text: "done".into(),
                            }]
                        },
                    },
                    usage: Usage::default(),
                    finish_reason,
                })
            }
        }

        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = UnknownFinishModel {
            calls: AtomicUsize::new(0),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(
            result.rounds, 2,
            "未识别的 finish_reason 不是「不该催」的理由（provider 省略时它是 Other(\"\")）"
        );
        assert_eq!(result.stop_reason, StopReason::Completed);
    }

    /// 被内容策略过滤的空回复不催（重发同样会被过滤）⇒ 一轮即收 `NoOutput`；变异点：移出名单 ⇒ `rounds == 2` 而红。
    #[tokio::test]
    async fn content_filtered_empty_response_does_not_retry() {
        struct FilteredModel {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl Model for FilteredModel {
            fn model_id(&self) -> &str {
                "filtered"
            }

            async fn complete(
                &self,
                _request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ContentFilter,
                })
            }
        }

        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = FilteredModel {
            calls: AtomicUsize::new(0),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(result.rounds, 1, "内容策略过滤 ⇒ 不白花一次催促");
        assert_eq!(result.stop_reason, StopReason::NoOutput);
    }

    /// 流中断重试：`StreamInterrupted` + `stream_interrupt_retries > 0` ⇒ 丢增量重发，`ModelStreamDiscarded` 恰好一条并带原始错误文本。
    #[tokio::test]
    async fn stream_interrupt_retry_emits_discarded_with_reason() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = MockModel::new("m");
        model.push_stream_interrupted("boom");
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(5);
        limits.stream_interrupt_retries = 1;
        let result = {
            let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert_eq!(result.stop_reason, StopReason::Completed);
        assert_eq!(result.rounds, 1, "重试是同一轮内的重发，不推进 round");

        let discarded: Vec<&String> = events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ModelStreamDiscarded { reason } => Some(reason),
                _ => None,
            })
            .collect();
        assert_eq!(
            discarded,
            vec![&"boom".to_string()],
            "应恰好一条作废事件且带上原始错误文本；events = {:?}",
            events.events()
        );
    }

    /// `ModelError::Provider` 不得被整次重试：它已含适配器退避耗尽，循环再试会把预算乘一遍。
    #[tokio::test]
    async fn provider_error_is_not_retried_by_the_loop() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = MockModel::new("m");
        model.push_error("attachment exhausted (after 6 attempt(s))");
        // 备好两条：若实现错误地重试，会消费它们并得到 Completed。
        model.push_stream_interrupted("second");
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(5);
        limits.stream_interrupt_retries = 2;
        let result = {
            let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits);
            BasicLoop.run_turn(AgentInput::text("go"), &mut ctx).await
        };

        let Err(error) = result else {
            panic!(
                "Provider 错误必须直接失败，不得重试；events = {:?}",
                events.events()
            );
        };
        assert!(
            error.to_string().contains("attachment exhausted"),
            "应如实上报适配器给出的原因：{error}"
        );
        assert!(
            !events
                .events()
                .iter()
                .any(|e| matches!(e, AgentEvent::ModelStreamDiscarded { .. })),
            "未重试就不该发作废事件；events = {:?}",
            events.events()
        );
    }

    // ==================== 回合级工具输出总量闸门（第二批） ====================

    /// 逐字大结果：内容确定，便于逐字节断言（200 行）。
    fn big_result_content() -> String {
        (0..200)
            .map(|i| format!("line {i:04} ................................................"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    struct BigResultTool;

    #[async_trait::async_trait]
    impl Tool for BigResultTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new("big", "returns a large result", serde_json::json!({}))
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<CoreToolResult, ys_tool::ToolError> {
            Ok(CoreToolResult::text(big_result_content(), false))
        }
    }

    /// 收集会话里所有 `ToolResult` 块的内容（按出现顺序）。
    fn tool_result_contents(session: &MemorySession) -> Vec<String> {
        session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    /// N10（接线层）：多条大工具结果超预算 ⇒ 降级更旧的、保留最新，消息条数不变。
    #[tokio::test]
    async fn turn_budget_elides_older_results_in_wiring() {
        let registry = ToolRegistry::build(vec![Box::new(BigResultTool)]).unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("big", serde_json::json!({}));
        model.push_tool_call("big", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(5);
        limits.max_turn_tool_result_tokens = 1; // 极小 ⇒ 必触发降级
        let msg_count_before_turn = session.messages().len();
        {
            let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }

        let contents = tool_result_contents(&session);
        assert_eq!(
            contents.len(),
            2,
            "本回合两条工具结果；contents = {contents:?}"
        );
        assert!(
            contents[0].contains(crate::turn_budget::ELIDED_MARKER),
            "更旧的一条应被降级（含指针标记）"
        );
        assert!(
            contents[0].len() < big_result_content().len(),
            "降级后应真的变小"
        );
        assert!(
            !contents[1].contains(crate::turn_budget::ELIDED_MARKER),
            "最新一条永不降级"
        );
        assert_eq!(contents[1], big_result_content(), "最新一条逐字原样");
        // 消息条数 = 本轮新增（user + 2*(assistant+toolresult) + 收尾 assistant = 6），不因降级增删。
        assert_eq!(
            session.messages().len(),
            msg_count_before_turn + 6,
            "降级只缩内容、不增删消息"
        );
    }

    /// N11：`max_turn_tool_result_tokens = 0`（默认，闸门关闭）⇒ 会话逐字节不变。
    #[tokio::test]
    async fn turn_budget_disabled_leaves_session_untouched() {
        let registry = ToolRegistry::build(vec![Box::new(BigResultTool)]).unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("big", serde_json::json!({}));
        model.push_tool_call("big", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        // RunLimits::new 保持默认 max_turn_tool_result_tokens = 0。
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }

        let contents = tool_result_contents(&session);
        assert_eq!(contents.len(), 2);
        assert!(
            contents
                .iter()
                .all(|c| !c.contains(crate::turn_budget::ELIDED_MARKER)),
            "关闭闸门不得留下指针标记；contents = {contents:?}"
        );
        assert!(
            contents.iter().all(|c| *c == big_result_content()),
            "关闭闸门 ⇒ 内容逐字节原样"
        );
    }
    // 外层工具预算：本次调用的预算必须挂进 `ToolContext`，证据取工具自己读到的值（挂载点漏了就是 None）。

    /// 探针读到的预算记录：(工具名, 工具读到的外层预算)。
    type SeenBudgets = Arc<Mutex<Vec<(String, Option<Duration>)>>>;

    /// 记录「工具在 `ToolContext` 里读到的外层预算」的探针工具。
    struct BudgetProbeTool {
        name: String,
        timeout: Option<Duration>,
        safe: bool,
        seen: SeenBudgets,
    }

    impl BudgetProbeTool {
        fn new(name: &str, timeout: Option<Duration>, safe: bool, seen: SeenBudgets) -> Self {
            Self {
                name: name.to_string(),
                timeout,
                safe,
                seen,
            }
        }
    }

    #[async_trait::async_trait]
    impl Tool for BudgetProbeTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(
                self.name.as_str(),
                "records the outer tool budget it sees",
                serde_json::json!({}),
            )
        }
        fn timeout(&self) -> Option<Duration> {
            self.timeout
        }
        fn is_concurrency_safe(&self) -> bool {
            self.safe
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            ctx: ToolContext<'_>,
        ) -> Result<CoreToolResult, ys_tool::ToolError> {
            self.seen
                .lock()
                .unwrap()
                .push((self.name.clone(), ctx.tool_budget));
            Ok(CoreToolResult::text("probe ok", false))
        }
    }

    /// 探针读到的预算（按工具名索引）；工具没被调用过 ⇒ 断言失败。
    fn seen_budget(seen: &SeenBudgets, name: &str) -> Option<Duration> {
        seen.lock()
            .unwrap()
            .iter()
            .find(|(tool_name, _)| tool_name == name)
            .map(|(_, budget)| *budget)
            .expect("该工具应被调用过")
    }

    /// 串行路径：工具在 `ToolContext` 里读到外层预算，值 = 自己的 `tool.timeout()`（42s）。
    #[tokio::test]
    async fn serial_path_mounts_outer_budget_into_tool_context() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let registry = ToolRegistry::build(vec![Box::new(BudgetProbeTool::new(
            "probe",
            Some(Duration::from_secs(42)),
            // 非并发安全 ⇒ 单个工具调用走串行路径。
            false,
            seen.clone(),
        ))])
        .unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("probe", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        assert_eq!(
            seen_budget(&seen, "probe"),
            Some(Duration::from_secs(42)),
            "串行路径的工具应读到外层预算（= 该工具的 timeout 声明值）"
        );
    }

    /// 并行路径：两个并发安全工具各自读到自己预算（42s / 7s）—— 预算按工具算而非整批一值。
    #[tokio::test]
    async fn parallel_path_mounts_outer_budget_into_tool_context() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let registry = ToolRegistry::build(vec![
            Box::new(BudgetProbeTool::new(
                "probe_a",
                Some(Duration::from_secs(42)),
                true,
                seen.clone(),
            )),
            Box::new(BudgetProbeTool::new(
                "probe_b",
                Some(Duration::from_secs(7)),
                true,
                seen.clone(),
            )),
        ])
        .unwrap();
        let model = MultiToolModel::new(&[("id-a", "probe_a"), ("id-b", "probe_b")]);
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        // 并行路径的事件形状：全部 `ToolCall` 先于任何 `ToolResult`（串行路径是交错的）。
        let order = call_result_order(&events);
        assert_calls_precede_results(&order, 2, 2);
        assert_eq!(
            seen_budget(&seen, "probe_a"),
            Some(Duration::from_secs(42)),
            "并行路径的工具应读到自己的外层预算"
        );
        assert_eq!(
            seen_budget(&seen, "probe_b"),
            Some(Duration::from_secs(7)),
            "并行批里每个工具的预算按工具算，不是整批共用一个值"
        );
    }

    /// 工具未声明 `timeout()` ⇒ 回落 `limits.bash_timeout`；后者也没设 ⇒ 回落 300s。
    #[tokio::test]
    async fn outer_budget_falls_back_to_limits_then_default() {
        // ① 工具未声明 timeout，limits 给了 bash_timeout = 11s。
        let seen = Arc::new(Mutex::new(Vec::new()));
        let registry = ToolRegistry::build(vec![Box::new(BudgetProbeTool::new(
            "probe",
            None,
            false,
            seen.clone(),
        ))])
        .unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("probe", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(5);
        limits.bash_timeout = Some(11);
        {
            let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        assert_eq!(
            seen_budget(&seen, "probe"),
            Some(Duration::from_secs(11)),
            "工具未声明 timeout ⇒ 外层预算回落 limits.bash_timeout"
        );

        // ② 工具未声明 timeout，limits 也没给 bash_timeout ⇒ 300s 兜底。
        let seen = Arc::new(Mutex::new(Vec::new()));
        let registry = ToolRegistry::build(vec![Box::new(BudgetProbeTool::new(
            "probe",
            None,
            false,
            seen.clone(),
        ))])
        .unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("probe", serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        assert_eq!(
            seen_budget(&seen, "probe"),
            Some(Duration::from_secs(300)),
            "工具与 limits 都未声明 ⇒ 外层预算回落 300s"
        );
    }

    // ── 手动压缩（`Boundary::Compact`）────────────────────────────

    /// 轮边界收到 `Compact` ⇒ 就地压一次且本轮照常继续；会话「大于保留预算、远小于触发阈值」⇒ 证明手动路径不判阈值。
    #[tokio::test]
    async fn boundary_compact_compacts_without_waiting_for_threshold() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = UsageModel::new();
        model.push_text("SUMMARY", Usage::default());
        model.push_text("done", usage_with_reasoning(7));

        // 20 条 × 4000 字符 ≈ 20000 token；窗口 100000 ⇒ 保留预算 10000、触发点 85000 ⇒ 不达阈值但可压。
        let mut session = MemorySession::new();
        seed_session_of(&mut session, 20, 4000).await;

        let boundary = Arc::new(ys_protocol::QueueBoundarySource::new());
        boundary.push(ys_protocol::Boundary::Compact);

        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(100_000, 0),
            )
            .with_boundary(boundary.clone());
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert!(
            has_compacted(&events),
            "轮边界收到 Compact 必须压缩（不看阈值）：{:?}",
            events.events()
        );
        let (before_tokens, after_tokens) = events
            .events()
            .iter()
            .find_map(|e| match e {
                AgentEvent::ContextCompacted {
                    estimated_tokens_before,
                    estimated_tokens_after,
                    ..
                } => Some((*estimated_tokens_before, *estimated_tokens_after)),
                _ => None,
            })
            .expect("必须发 ContextCompacted");
        assert!(
            after_tokens < before_tokens,
            "压缩后估算 token 应变小：~{before_tokens} → ~{after_tokens}"
        );
        assert_eq!(
            compaction_usages(&events).len(),
            1,
            "摘要调用的成本必须按 purpose=Compaction 上报：{:?}",
            events.events()
        );
        assert_eq!(result.rounds, 1, "压缩不带来新输入 ⇒ 只跑本轮这一轮");
    }

    /// 收场前收到 `Compact` ⇒ 压了但不得多跑一轮：压缩不带来新输入，算成 `Consumed` 会让收场路径多一次空模型调用。
    #[tokio::test]
    async fn compact_arriving_during_final_answer_does_not_add_a_round() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let boundary = Arc::new(ys_protocol::QueueBoundarySource::new());
        let model = CompactOnCompleteModel {
            boundary: boundary.clone(),
            calls: Mutex::new(0),
        };

        let mut session = MemorySession::new();
        seed_session_of(&mut session, 20, 4000).await;

        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                limits_with_window(100_000, 0),
            )
            .with_boundary(boundary.clone());
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };

        assert!(
            has_compacted(&events),
            "收场前收到 Compact 仍必须压缩：{:?}",
            events.events()
        );
        // 不能数模型调用次数：摘要本身也是一次模型调用；承重的是 `rounds`，压缩不占轮。
        assert_eq!(
            result.rounds, 1,
            "收场前收到 Compact 不得凭空多跑一轮：rounds = {}",
            result.rounds
        );
    }

    /// 在自己的 `complete()` 里投 `Boundary::Compact` 的模型：确定性地把 `Compact` 落在本轮模型调用之后、收场前排空之前。
    struct CompactOnCompleteModel {
        boundary: Arc<ys_protocol::QueueBoundarySource>,
        calls: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl Model for CompactOnCompleteModel {
        fn model_id(&self) -> &str {
            "compact-on-complete"
        }

        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            // 只在第一次调用时投一次：每次都投会不断产生新的待压缩请求，若误当成 `Consumed` 就会无限续轮。
            let first = {
                let mut n = self.calls.lock().unwrap();
                *n += 1;
                *n == 1
            };
            if first {
                self.boundary.push(ys_protocol::Boundary::Compact);
            }
            Ok(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    /// 模型给出最终答复即立即收场（`Completed`）：收场路径不得插入 `await`，仍在跑的子 agent 不拖住父回合。
    #[tokio::test]
    async fn final_answer_returns_immediately_without_running_subagents() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = CountingModel {
            calls: Mutex::new(0),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let started = std::time::Instant::now();
        let result = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };
        let elapsed = started.elapsed();

        assert_eq!(result.rounds, 1, "最终答复 ⇒ 一轮就收场");
        assert_eq!(
            result.stop_reason,
            StopReason::Completed,
            "收场原因不得被任何收场前动作污染"
        );
        assert_eq!(*model.calls.lock().unwrap(), 1, "模型只被调用一次");
        assert!(
            elapsed < Duration::from_millis(200),
            "收场不得白等（实际 {elapsed:?}）"
        );
    }

    /// 源码级钉子：并行与串行两处构造点都要挂预算，故源码里那条挂载调用出现次数 ≥ 2（字面量刻意拆开以免自计数）。
    #[test]
    fn both_tool_context_sites_mount_budget() {
        let needle = format!(".with_tool_{}({})", "budget", "budget");
        let count = include_str!("basic.rs").matches(&needle).count();
        assert!(
            count >= 2,
            "并行与串行两处构造点都要挂外层预算；count = {count}"
        );
    }

    // ==================== 主轮的思考开关（`RunLimits::main_disable_thinking`） ====================

    /// 记录每次 `complete()` 收到的 `ModelRequest.thinking`。
    struct ThinkingProbeModel {
        seen: Mutex<Vec<Option<ThinkingOverride>>>,
    }

    #[async_trait::async_trait]
    impl Model for ThinkingProbeModel {
        fn model_id(&self) -> &str {
            "thinking-probe"
        }
        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            self.seen.lock().unwrap().push(request.thinking.clone());
            Ok(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    /// 主轮把 `main_disable_thinking` 落成请求级 `thinking` 覆盖；默认 `None` 不加覆盖（既有消费者逐字节不变）。
    #[tokio::test]
    async fn main_round_thinking_override_follows_limits() {
        let registry = ToolRegistry::build(vec![]).unwrap();

        for (setting, expect_off) in [(None, false), (Some(true), true), (Some(false), false)] {
            let model = ThinkingProbeModel {
                seen: Mutex::new(Vec::new()),
            };
            let mut session = MemorySession::new();
            let mut events = CollectingSink::new();
            let mut limits = limits_with_window(100_000, 0);
            limits.main_disable_thinking = setting;

            let result = {
                let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits);
                BasicLoop
                    .run_turn(AgentInput::text("go"), &mut ctx)
                    .await
                    .unwrap()
            };
            assert_eq!(result.stop_reason, StopReason::Completed);

            let seen = model.seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "本用例只有一轮主对话");
            if expect_off {
                assert_eq!(
                    seen[0],
                    Some(ThinkingOverride::off()),
                    "setting = {setting:?} ⇒ 主轮必须要求关闭思考"
                );
            } else {
                assert_eq!(
                    seen[0], None,
                    "setting = {setting:?} ⇒ 不得下发任何思考覆盖（默认逐字节不变）"
                );
            }
        }
    }

    // ==================== 「闷头干活」提醒（narration nudge） ====================

    /// 记录每次请求是否带提醒消息的 model：前 `silent_rounds` 轮只发工具调用（静默计数累加），之后回终稿。
    struct NudgeProbeModel {
        /// 前多少轮只发工具调用（不发正文）。
        silent_rounds: usize,
        /// 每轮发几个工具调用。
        calls_per_round: usize,
        round: AtomicUsize,
        /// 每次请求：`messages` 里是否含提醒。
        sampled: Mutex<Vec<bool>>,
    }

    impl NudgeProbeModel {
        fn new(silent_rounds: usize, calls_per_round: usize) -> Self {
            Self {
                silent_rounds,
                calls_per_round,
                round: AtomicUsize::new(0),
                sampled: Mutex::new(Vec::new()),
            }
        }

        fn nudges(&self) -> Vec<bool> {
            self.sampled.lock().unwrap().clone()
        }

        fn nudge_count(&self) -> usize {
            self.nudges().iter().filter(|b| **b).count()
        }
    }

    #[async_trait::async_trait]
    impl Model for NudgeProbeModel {
        fn model_id(&self) -> &str {
            "nudge-probe"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            let saw = request.messages.iter().any(|m| {
                m.content.iter().any(
                    |b| matches!(b, ContentBlock::Text { text } if text == NARRATION_NUDGE_PROMPT),
                )
            });
            self.sampled.lock().unwrap().push(saw);

            let round = self.round.fetch_add(1, Ordering::SeqCst);
            if round < self.silent_rounds {
                let content = (0..self.calls_per_round)
                    .map(|i| ContentBlock::ToolUse {
                        id: ys_core::ToolCallId(format!("n{round}-{i}")),
                        name: "noop".into(),
                        arguments: serde_json::json!({}),
                    })
                    .collect();
                return Ok(ys_model::ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content,
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ToolCalls,
                });
            }
            Ok(ys_model::ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    /// 一个什么也不做的工具 —— 只为让工具调用合法可执行。
    struct NoopTool;

    #[async_trait::async_trait]
    impl Tool for NoopTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(
                "noop",
                "does nothing",
                serde_json::json!({"type": "object"}),
            )
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<ys_core::ToolResult, ys_tool::ToolError> {
            Ok(ys_core::ToolResult::text("ok", false))
        }
    }

    async fn run_nudge(
        model: &NudgeProbeModel,
        threshold: usize,
        max_rounds: u32,
    ) -> MemorySession {
        let registry = ToolRegistry::build(vec![Box::new(NoopTool) as Box<dyn Tool>]).unwrap();
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(max_rounds);
        limits.narration_silence_tool_calls = threshold;
        {
            let mut ctx = make_ctx(model, &registry, &mut session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        session
    }

    /// 连续静默到阀 ⇒ 下一轮请求里多一条提醒，且不落 session（否则会被之后每轮重读）。
    #[tokio::test]
    async fn narration_nudge_fires_at_threshold_without_persisting() {
        // 每轮 1 个调用、阀值 3 ⇒ 第 3 轮结束后到阀，第 4 轮请求里应有提醒。
        let model = NudgeProbeModel::new(6, 1);
        let session = run_nudge(&model, 3, 20).await;
        let nudges = model.nudges();

        assert!(
            nudges.len() > 3,
            "用例要求跑到至少 4 轮才好断言；实际 {nudges:?}"
        );
        assert!(!nudges[0], "第 1 轮不可能带提醒（还没静默过）");
        assert_eq!(
            &nudges[1..3],
            &[false, false],
            "未到阀值前不得提前提醒；实际 {nudges:?}"
        );
        assert!(
            nudges[3],
            "第 3 轮后累计 3 次调用 ⇒ 第 4 轮必须带提醒；实际 {nudges:?}"
        );

        // 提醒**不得**落进会话（否则会被之后每一轮重读，也与压缩 / 预算口径混淆）。
        let persisted = session.messages().iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text == NARRATION_NUDGE_PROMPT))
        });
        assert!(!persisted, "提醒只应存在于当轮请求，不得写进会话");
    }

    /// 模型一说话连续计数就归零 ⇒ 阀值永远到不了；故形状必须是「有正文」与「发工具」同轮共存（只发正文的模型计数恒 0，测不出归零）。
    #[tokio::test]
    async fn narration_nudge_resets_when_model_speaks() {
        let registry = ToolRegistry::build(vec![Box::new(NoopTool) as Box<dyn Tool>]).unwrap();
        let model = SpeakThenCallModel::new(6);
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let mut limits = RunLimits::new(20);
        limits.narration_silence_tool_calls = 3;
        {
            let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        assert_eq!(
            model.nudge_count(),
            0,
            "每发一次工具前都说过话 ⇒ 连续计数永远被归零，不该出现提醒；实际 {:?}",
            model.nudges()
        );
    }

    /// 「先说一句、再发一个工具调用」，重复 `rounds` 轮，最后一轮收尾。
    struct SpeakThenCallModel {
        rounds: usize,
        round: AtomicUsize,
        sampled: Mutex<Vec<bool>>,
    }

    impl SpeakThenCallModel {
        fn new(rounds: usize) -> Self {
            Self {
                rounds,
                round: AtomicUsize::new(0),
                sampled: Mutex::new(Vec::new()),
            }
        }
        fn nudges(&self) -> Vec<bool> {
            self.sampled.lock().unwrap().clone()
        }
        fn nudge_count(&self) -> usize {
            self.nudges().iter().filter(|b| **b).count()
        }
    }

    #[async_trait::async_trait]
    impl Model for SpeakThenCallModel {
        fn model_id(&self) -> &str {
            "speak-then-call"
        }
        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            let saw = request.messages.iter().any(|m| {
                m.content.iter().any(
                    |b| matches!(b, ContentBlock::Text { text } if text == NARRATION_NUDGE_PROMPT),
                )
            });
            self.sampled.lock().unwrap().push(saw);

            let round = self.round.fetch_add(1, Ordering::SeqCst);
            // 正文与工具调用同一轮输出 —— 真实模型常见形态，也是能区分「归零」与「不归零」的唯一形状。
            let content = if round < self.rounds {
                vec![
                    ContentBlock::Text {
                        text: "checking".into(),
                    },
                    ContentBlock::ToolUse {
                        id: ys_core::ToolCallId(format!("s{round}")),
                        name: "noop".into(),
                        arguments: serde_json::json!({}),
                    },
                ]
            } else {
                vec![ContentBlock::Text {
                    text: "done".into(),
                }]
            };
            let has_tool = round < self.rounds;
            Ok(ys_model::ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content,
                },
                usage: Usage::default(),
                finish_reason: if has_tool {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                },
            })
        }
    }

    /// 阀值 `0` ⇒ 关闭：无论静默多少轮都不提醒。
    #[tokio::test]
    async fn narration_nudge_is_off_at_threshold_zero() {
        let model = NudgeProbeModel::new(8, 2);
        let _ = run_nudge(&model, 0, 20).await;
        assert_eq!(
            model.nudge_count(),
            0,
            "阀值 0 必须完全关闭提醒；实际 {:?}",
            model.nudges()
        );
    }

    // ==================== A4 单调用 / A6 轮数软提醒 ====================

    /// 一次请求里三条提醒各自是否出现。正常每轮至多一条。
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    struct ReminderPresence {
        narration: bool,
        batch_nudge: bool,
        soft_round: bool,
    }

    impl ReminderPresence {
        fn total(&self) -> usize {
            self.narration as usize + self.batch_nudge as usize + self.soft_round as usize
        }
    }

    fn contains_prompt(message: &Message, prompt: &str) -> bool {
        message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text == prompt))
    }

    /// 可脚本化的重复探针：每轮发一个给定工具调用，到 `final_at`（0 起）改发终稿；统计模型调用次数。
    struct RepeatScriptModel {
        script: Vec<Vec<(String, serde_json::Value)>>,
        final_at: usize,
        calls: AtomicUsize,
    }

    impl RepeatScriptModel {
        fn new(script: Vec<Vec<(&str, serde_json::Value)>>, final_at: usize) -> Self {
            let script: Vec<Vec<(String, serde_json::Value)>> = script
                .into_iter()
                .map(|batch| {
                    batch
                        .into_iter()
                        .map(|(name, args)| (name.to_string(), args))
                        .collect()
                })
                .collect();
            Self {
                script,
                final_at,
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl Model for RepeatScriptModel {
        fn model_id(&self) -> &str {
            "repeat-script"
        }

        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            let round = self.calls.fetch_add(1, Ordering::SeqCst);
            if round >= self.final_at {
                return Ok(ys_model::ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: "done".into(),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                });
            }
            let batch = self
                .script
                .get(round)
                .or_else(|| self.script.last())
                .cloned()
                .unwrap_or_else(|| vec![("noop".to_string(), serde_json::json!({}))]);
            let content = batch
                .iter()
                .enumerate()
                .map(|(i, (name, args))| ContentBlock::ToolUse {
                    id: ys_core::ToolCallId(format!("r{round}-{i}")),
                    name: name.clone(),
                    arguments: args.clone(),
                })
                .collect();
            Ok(ys_model::ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content,
                },
                usage: Usage::default(),
                finish_reason: FinishReason::ToolCalls,
            })
        }
    }

    /// 记数工具：`calls` 是**实际执行**次数（跳过的调用不会增加）。
    struct CountingNoopTool {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tool for CountingNoopTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(
                "noop",
                "does nothing",
                serde_json::json!({"type": "object"}),
            )
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<ys_core::ToolResult, ys_tool::ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ys_core::ToolResult::text("ok", false))
        }
    }

    /// 跑一个回合，返回（结果, 事件, 工具实际执行次数）。
    async fn run_repeat_turn(
        model: &RepeatScriptModel,
        limits: RunLimits,
    ) -> (RunResult, Vec<AgentEvent>, usize, MemorySession) {
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistry::build(vec![Box::new(CountingNoopTool {
            calls: Arc::clone(&calls),
        }) as Box<dyn Tool>])
        .unwrap();
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let result = {
            let mut ctx = make_ctx(model, &registry, &mut session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap()
        };
        let count = calls.load(Ordering::SeqCst);
        (result, events.events().to_vec(), count, session)
    }

    /// N1：库面默认 `repeat_nudge_at = 0` ⇒ 同形工具调用照常每次都执行，不发任何重复提醒。
    #[tokio::test]
    async fn repeat_nudge_off_at_zero_keeps_executing() {
        let model = RepeatScriptModel::new(vec![], 3);
        let limits = RunLimits::new(10);
        let (result, events, calls, _session) = run_repeat_turn(&model, limits).await;

        assert_eq!(result.rounds, 4, "4 轮后终稿");
        assert_eq!(calls, 3, "关闭时每次同形调用都必须执行");
        assert!(
            advice_events(&events)
                .iter()
                .all(|(kind, _, _)| *kind != AdviceKind::Repeat),
            "关闭时不得发 Repeat 提醒；实际 {:?}",
            advice_events(&events)
        );
    }

    /// N2：同形批到阈值 3 ⇒ 恰一条 `AdviceInjected{kind: Repeat, round: 4, threshold: 3}`，且提醒文本不落 session。
    #[tokio::test]
    async fn repeat_nudge_fires_at_threshold_without_persisting() {
        let model = RepeatScriptModel::new(vec![], 4);
        let mut limits = RunLimits::new(10);
        limits.repeat_nudge_at = 3;
        let (result, events, _calls, session) = run_repeat_turn(&model, limits).await;

        assert_eq!(result.rounds, 5, "4 批工具调用 + 终稿轮");
        let repeats: Vec<_> = advice_events(&events)
            .into_iter()
            .filter(|(kind, _, _)| *kind == AdviceKind::Repeat)
            .collect();
        assert_eq!(
            repeats,
            vec![(AdviceKind::Repeat, 4, Some(3))],
            "第 3 批命中 ⇒ 下一轮（第 4 轮）上报一条提醒且只上报一次：{repeats:?}"
        );
        assert!(
            !session
                .messages()
                .iter()
                .any(|m| contains_prompt(m, REPEAT_NUDGE_PROMPT)),
            "重复提醒不得写进 session"
        );
    }

    /// N3：命中起该批工具不执行（工具计数不增），但回喂 `is_error` 且每个 ToolUse 仍有配对 ToolResult。
    #[tokio::test]
    async fn repeat_batch_is_skipped_but_results_stay_paired() {
        let model = RepeatScriptModel::new(vec![], 3);
        let mut limits = RunLimits::new(10);
        limits.repeat_nudge_at = 2;
        let (_result, _events, calls, session) = run_repeat_turn(&model, limits).await;

        assert_eq!(calls, 1, "第 1 批放行、第 2/3 批跳过 ⇒ 实际执行 1 次");
        let uses: usize = session
            .messages()
            .iter()
            .map(|m| {
                m.content
                    .iter()
                    .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
                    .count()
            })
            .sum();
        let results: Vec<(bool, String)> = session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((*is_error, content.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(uses, 3, "3 轮各一个 ToolUse");
        assert_eq!(results.len(), 3, "每个 ToolUse 都必须有配对 ToolResult");
        assert_eq!(results[0], (false, "ok".to_string()), "第 1 批正常执行");
        for (is_error, content) in &results[1..] {
            assert!(*is_error, "跳过的批必须回 is_error");
            assert_eq!(content, REPEAT_TOOL_NOTICE, "跳过文案必须指向换做法");
        }
    }

    /// N4：不同参数的同名调用不算重复 —— 阈值 2 下交替参数永远不命中。
    #[tokio::test]
    async fn repeat_nudge_ignores_different_arguments() {
        let model = RepeatScriptModel::new(
            vec![
                vec![("noop", serde_json::json!({"n": 1}))],
                vec![("noop", serde_json::json!({"n": 2}))],
                vec![("noop", serde_json::json!({"n": 1}))],
            ],
            3,
        );
        let mut limits = RunLimits::new(10);
        limits.repeat_nudge_at = 2;
        let (_result, events, calls, _session) = run_repeat_turn(&model, limits).await;

        assert_eq!(calls, 3, "参数不同 ⇒ 三次都照常执行");
        assert!(
            advice_events(&events)
                .iter()
                .all(|(kind, _, _)| *kind != AdviceKind::Repeat),
            "参数不同不得触发重复提醒"
        );
    }

    /// N5：收卷轮优先于重复提醒 —— 重复批已命中（待发提醒）的那一轮同时到点，只注入收卷指令。
    #[tokio::test]
    async fn repeat_nudge_yields_to_final_report() {
        let model = RepeatScriptModel::new(vec![], 3);
        let mut limits = RunLimits::new(2);
        limits.repeat_nudge_at = 2;
        limits.soft_round_advice_at = 0;
        limits.batch_nudge_at_tool_calls = 0;
        limits.narration_silence_tool_calls = 0;
        limits.final_report_prompt = Some("WRAP_UP_SENTINEL".to_string());
        let (_result, events, _calls, _session) = run_repeat_turn(&model, limits).await;

        let advice = advice_events(&events);
        let final_count = advice
            .iter()
            .filter(|(kind, _, _)| *kind == AdviceKind::FinalReport)
            .count();
        assert_eq!(final_count, 1, "收卷轮指令必须注入一次：{advice:?}");
        assert!(
            advice
                .iter()
                .all(|(kind, _, _)| *kind != AdviceKind::Repeat),
            "收卷轮优先 ⇒ 重复提醒本轮不注入：{advice:?}"
        );
        assert_eq!(
            advice.len(),
            1,
            "每轮至多一条提醒且只有收卷指令：{advice:?}"
        );

        // 对照：同一份 limits 去掉收卷提示词 ⇒ 第 3 轮（命中后）必须冒出 Repeat 提醒，证明上面的「无 Repeat」不是没触发。
        let mut plain_limits = RunLimits::new(3);
        plain_limits.repeat_nudge_at = 2;
        plain_limits.soft_round_advice_at = 0;
        plain_limits.batch_nudge_at_tool_calls = 0;
        plain_limits.narration_silence_tool_calls = 0;
        let plain_model = RepeatScriptModel::new(vec![], 4);
        let (_r, plain_events, _c, _s) = run_repeat_turn(&plain_model, plain_limits).await;
        assert!(
            advice_events(&plain_events)
                .iter()
                .any(|(kind, _, _)| *kind == AdviceKind::Repeat),
            "对照：没有收卷提示词时 Repeat 必须在第 3 轮注入"
        );
    }

    /// P1：无工具调用轮（空响应催一次）之后，同形批不得与前一个连串拼接 —— 阈值 3 下只到 2 就不命中。
    #[tokio::test]
    async fn repeat_streak_resets_across_no_tool_round() {
        // 第 0/1 轮同形工具调用；第 2 轮空响应（被空响应重试催回）；第 3 轮同形 —— 若不清零会凑成 3 命中。
        let model = EmptyThenRepeatModel::new();
        let mut limits = RunLimits::new(6);
        limits.repeat_nudge_at = 3;
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistry::build(vec![Box::new(CountingNoopTool {
            calls: Arc::clone(&calls),
        }) as Box<dyn Tool>])
        .unwrap();
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let (result, events) = {
            let mut ctx = make_ctx(&model, &registry, &mut session, &mut events, limits);
            let result = BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
            (result, events.events().to_vec())
        };
        assert_eq!(result.stop_reason, StopReason::Completed, "以终稿收场");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "第 2 轮空响应对应空工具批清零；第 3 轮同形只到 2 ⇒ 三次工具都执行"
        );
        assert!(
            advice_events(&events)
                .iter()
                .all(|(kind, _, _)| *kind != AdviceKind::Repeat),
            "清零后不得凑成连串命中：{:?}",
            advice_events(&events)
        );
    }

    /// 含 `subagent_await` 的同形批不产生重复签名（无参等待签名恒定，跳过会把模型带偏）。
    #[test]
    fn repeat_signature_exempts_subagent_await() {
        let calls = vec![PendingCall {
            id: ys_core::ToolCallId("c1".into()),
            name: "subagent_await".into(),
            args: serde_json::json!({}),
        }];
        assert_eq!(repeat_signature(&calls), None, "await 必须免于重复批闸");
        let other = vec![PendingCall {
            id: ys_core::ToolCallId("c2".into()),
            name: "noop".into(),
            args: serde_json::json!({}),
        }];
        assert!(repeat_signature(&other).is_some(), "其它工具照常登记签名");
    }

    /// 并行段里工具返回 `end_turn` 也必须传播到段外，否则并行调用的请求收场信号会丢。
    #[tokio::test]
    async fn end_turn_propagates_from_parallel_segment() {
        struct EndTurnTool;

        #[async_trait::async_trait]
        impl Tool for EndTurnTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec::new("pause", "pauses the turn", serde_json::json!({}))
            }
            fn is_concurrency_safe(&self) -> bool {
                true
            }
            async fn call(
                &self,
                _input: serde_json::Value,
                _ctx: ToolContext<'_>,
            ) -> Result<ys_core::ToolResult, ys_tool::ToolError> {
                Ok(ys_core::ToolResult::end_turn("等待后台结果"))
            }
        }

        let model = RepeatScriptModel::new(vec![vec![("pause", serde_json::json!({}))]], 3);
        let registry = ToolRegistry::build(vec![Box::new(EndTurnTool) as Box<dyn Tool>]).unwrap();
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let (result, model_calls) = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            let result = BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
            (result, model.calls.load(Ordering::SeqCst))
        };
        assert_eq!(result.stop_reason, StopReason::Completed);
        assert_eq!(model_calls, 1, "并行段 end_turn 后不得再起模型轮");
        assert_eq!(result.rounds, 1);
    }

    /// 工具返回 `end_turn` ⇒ 结果回喂后直接收场，模型不再被调起（即使脚本后面还有轮次）。
    #[tokio::test]
    async fn end_turn_tool_result_finishes_turn_without_another_model_round() {
        struct EndTurnTool;

        #[async_trait::async_trait]
        impl Tool for EndTurnTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec::new("pause", "pauses the turn", serde_json::json!({}))
            }
            async fn call(
                &self,
                _input: serde_json::Value,
                _ctx: ToolContext<'_>,
            ) -> Result<ys_core::ToolResult, ys_tool::ToolError> {
                Ok(ys_core::ToolResult::end_turn("等待后台结果"))
            }
        }

        let model = RepeatScriptModel::new(vec![vec![("pause", serde_json::json!({}))]], 3);
        let registry = ToolRegistry::build(vec![Box::new(EndTurnTool) as Box<dyn Tool>]).unwrap();
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        let (result, model_calls) = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            let result = BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
            (result, model.calls.load(Ordering::SeqCst))
        };
        assert_eq!(result.stop_reason, StopReason::Completed);
        assert_eq!(model_calls, 1, "end_turn 后不得再起模型轮");
        assert_eq!(result.rounds, 1);
        let has_tool_result = session.messages().iter().any(|m| {
            m.content.iter().any(|b| matches!(b, ContentBlock::ToolResult { content, .. } if content == "等待后台结果"))
        });
        assert!(has_tool_result, "确认文本仍须配对回喂进会话");
    }

    /// 第 0/1 轮同形工具调用、第 2 轮回空文本（被催一次）、第 3 轮同形、第 4 轮终稿。
    struct EmptyThenRepeatModel {
        calls: AtomicUsize,
    }

    impl EmptyThenRepeatModel {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl Model for EmptyThenRepeatModel {
        fn model_id(&self) -> &str {
            "empty-then-repeat"
        }

        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            let round = self.calls.fetch_add(1, Ordering::SeqCst);
            let content = if round == 4 {
                vec![ContentBlock::Text {
                    text: "done".into(),
                }]
            } else if round == 2 {
                Vec::new()
            } else {
                vec![ContentBlock::ToolUse {
                    id: ys_core::ToolCallId(format!("e{round}")),
                    name: "noop".into(),
                    arguments: serde_json::json!({}),
                }]
            };
            Ok(ys_model::ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content,
                },
                usage: Usage::default(),
                finish_reason: if round == 4 || round == 2 {
                    FinishReason::Stop
                } else {
                    FinishReason::ToolCalls
                },
            })
        }
    }

    /// 记录每次请求带了哪条提醒的 model；前 `silent_rounds` 轮各发 `calls_per_round` 个工具调用，之后回终稿。
    struct ReminderProbeModel {
        silent_rounds: usize,
        calls_per_round: usize,
        /// 从第几轮（0 起）开始同时输出一句正文；默认 `usize::MAX` = 始终不说话，让 narration 只触发一次。
        speak_from_round: usize,
        round: AtomicUsize,
        sampled: Mutex<Vec<ReminderPresence>>,
    }

    impl ReminderProbeModel {
        fn new(silent_rounds: usize, calls_per_round: usize) -> Self {
            Self {
                silent_rounds,
                calls_per_round,
                speak_from_round: usize::MAX,
                round: AtomicUsize::new(0),
                sampled: Mutex::new(Vec::new()),
            }
        }

        fn speak_from(mut self, round: usize) -> Self {
            self.speak_from_round = round;
            self
        }

        fn sampled(&self) -> Vec<ReminderPresence> {
            self.sampled.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Model for ReminderProbeModel {
        fn model_id(&self) -> &str {
            "reminder-probe"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            self.sampled.lock().unwrap().push(ReminderPresence {
                narration: request
                    .messages
                    .iter()
                    .any(|m| contains_prompt(m, NARRATION_NUDGE_PROMPT)),
                batch_nudge: request
                    .messages
                    .iter()
                    .any(|m| contains_prompt(m, BATCH_NUDGE_PROMPT)),
                soft_round: request
                    .messages
                    .iter()
                    .any(|m| contains_prompt(m, SOFT_ROUND_ADVICE)),
            });

            let round = self.round.fetch_add(1, Ordering::SeqCst);
            if round < self.silent_rounds {
                let mut content: Vec<ContentBlock> = Vec::new();
                if round >= self.speak_from_round {
                    content.push(ContentBlock::Text {
                        text: "checking".into(),
                    });
                }
                content.extend((0..self.calls_per_round).map(|i| ContentBlock::ToolUse {
                    id: ys_core::ToolCallId(format!("r{round}-{i}")),
                    name: "noop".into(),
                    arguments: serde_json::json!({}),
                }));
                return Ok(ys_model::ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content,
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ToolCalls,
                });
            }
            Ok(ys_model::ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    async fn run_reminder_turn(
        model: &ReminderProbeModel,
        session: &mut MemorySession,
        limits: RunLimits,
    ) {
        let registry = ToolRegistry::build(vec![Box::new(NoopTool) as Box<dyn Tool>]).unwrap();
        let mut events = CollectingSink::new();
        let mut ctx = make_ctx(model, &registry, session, &mut events, limits);
        BasicLoop
            .run_turn(AgentInput::text("go"), &mut ctx)
            .await
            .unwrap();
    }

    /// 同 [`run_reminder_turn`]，但把 event sink 交回给调用方供断言。
    async fn run_reminder_turn_collecting(
        model: &ReminderProbeModel,
        session: &mut MemorySession,
        limits: RunLimits,
    ) -> Vec<AgentEvent> {
        let registry = ToolRegistry::build(vec![Box::new(NoopTool) as Box<dyn Tool>]).unwrap();
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(model, &registry, session, &mut events, limits);
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        events.events().to_vec()
    }

    /// 取出所有 `AdviceInjected` 的 `(kind, round, threshold)`。
    fn advice_events(events: &[AgentEvent]) -> Vec<(AdviceKind, u32, Option<usize>)> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::AdviceInjected {
                    kind,
                    round,
                    threshold,
                } => Some((*kind, *round, *threshold)),
                _ => None,
            })
            .collect()
    }

    /// `AdviceInjected` 上报的是触发时用过的阈值而非翻倍后的值：阈值从 2 起，第 2 轮报 2 翻到 4，第 4 轮报 4。
    #[tokio::test]
    async fn advice_injected_carries_triggering_threshold() {
        let model = ReminderProbeModel::new(6, 1);
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(20);
        limits.soft_round_advice_at = 2;
        let events = run_reminder_turn_collecting(&model, &mut session, limits).await;

        let soft: Vec<_> = advice_events(&events)
            .into_iter()
            .filter(|(kind, _, _)| *kind == AdviceKind::SoftRound)
            .collect();
        assert!(
            soft.len() >= 2,
            "阀值 2 且跑 6 轮 ⇒ 至少两次 A6 提醒；实际 {soft:?}"
        );
        assert_eq!(
            soft[0],
            (AdviceKind::SoftRound, 2, Some(2)),
            "第一次必须报触发时用的 2（翻倍后是 4）；实际 {soft:?}"
        );
        assert_eq!(
            soft[1],
            (AdviceKind::SoftRound, 4, Some(4)),
            "第二次必须报触发时用的 4（翻倍后是 8）；实际 {soft:?}"
        );
    }

    /// 收卷轮的 `AdviceInjected { kind: FinalReport }` 必须带当轮轮次（与 `RunFinished.rounds` 一致）：判定在 Step 4、`rounds += 1` 在 Step 5。
    #[tokio::test]
    async fn final_report_advice_carries_current_round() {
        let model = FinalReportProbeModel::new(usize::MAX);
        let mut limits = RunLimits::new(2);
        limits.final_report_prompt = Some(FINAL_REPORT_SENTINEL.to_string());
        let (_, events) = run_final_report(&model, limits).await;

        let advice = advice_events(events.events());
        let final_report: Vec<_> = advice
            .iter()
            .filter(|(kind, _, _)| *kind == AdviceKind::FinalReport)
            .collect();
        assert_eq!(
            final_report.len(),
            1,
            "收卷轮只注入一次提醒；实际 {advice:?}"
        );

        let finished = events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::RunFinished { rounds, .. } => Some(*rounds),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(finished.len(), 1, "回合必须恰好收场一次；实际 {finished:?}");
        let finished_rounds = finished[0];

        let (_, advice_round, threshold) = *final_report[0];
        assert_eq!(
            advice_round, finished_rounds,
            "FinalReport 的 round 必须与 RunFinished.rounds 一致（Step 4 emit 会少 1）"
        );
        assert_eq!(
            threshold, None,
            "收卷轮是无条件注入，不带阈值归因；实际 {advice:?}"
        );
    }

    /// narration 上报的 `threshold` 是配置的 `narration_silence_tool_calls` 而非 `None`：计数清零（非翻倍）⇒ 每次触发都报同一个值。
    #[tokio::test]
    async fn narration_advice_reports_silence_threshold() {
        let model = ReminderProbeModel::new(6, 1);
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(20);
        limits.narration_silence_tool_calls = 2;
        // 其余两条提醒关掉，让 narration 是唯一来源（优先级上它也抢在 A4 / A6 之前）。
        limits.batch_nudge_at_tool_calls = 0;
        limits.soft_round_advice_at = 0;
        let events = run_reminder_turn_collecting(&model, &mut session, limits).await;

        let narration: Vec<_> = advice_events(&events)
            .into_iter()
            .filter(|(kind, _, _)| *kind == AdviceKind::Narration)
            .collect();
        assert!(
            !narration.is_empty(),
            "阀值 2、跑 6 轮静默 ⇒ narration 必须触发过；实际事件 {:?}",
            advice_events(&events)
        );
        for (kind, round, threshold) in &narration {
            assert_eq!(
                (*kind, *threshold),
                (AdviceKind::Narration, Some(2)),
                "第 {round} 轮的 narration 必须报配置的阀值 2（计数清零而非翻倍，故恒为 2）；\
                 实际 {narration:?}"
            );
        }
    }

    /// 三条提醒全部开启时谁也不落 session：会话要能被 `--resume` 读回，不能含「harness 让模型收敛」这类内部消息。
    #[tokio::test]
    async fn advice_not_persisted_to_session() {
        let model = ReminderProbeModel::new(6, 1).speak_from(1);
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(20);
        limits.narration_silence_tool_calls = 1;
        limits.batch_nudge_at_tool_calls = 2;
        limits.soft_round_advice_at = 2;
        let events = run_reminder_turn_collecting(&model, &mut session, limits).await;

        let kinds: Vec<AdviceKind> = advice_events(&events)
            .into_iter()
            .map(|(k, _, _)| k)
            .collect();
        assert!(
            kinds.contains(&AdviceKind::Narration),
            "narration 必须发过事件；实际 {kinds:?}"
        );
        assert!(
            kinds.contains(&AdviceKind::Batch),
            "A4 必须发过事件；实际 {kinds:?}"
        );
        assert!(
            kinds.contains(&AdviceKind::SoftRound),
            "A6 必须发过事件；实际 {kinds:?}"
        );

        for prompt in [
            NARRATION_NUDGE_PROMPT,
            BATCH_NUDGE_PROMPT,
            SOFT_ROUND_ADVICE,
        ] {
            assert!(
                !session
                    .messages()
                    .iter()
                    .any(|m| contains_prompt(m, prompt)),
                "提醒不得写进会话：{prompt}"
            );
        }
    }

    /// A4 文案契约：只陈述代价、不规定形状，末尾必须保留 `把有依赖的步骤分开。`。
    #[test]
    fn batch_nudge_prompt_contract() {
        assert!(
            BATCH_NUDGE_PROMPT.ends_with("把有依赖的步骤分开。"),
            "A4 提醒必须以 dependent-steps 约束收尾"
        );
        assert!(BATCH_NUDGE_PROMPT.contains("paths=[...]"));
        assert!(BATCH_NUDGE_PROMPT.starts_with("Harness 提示："));
        assert!(SOFT_ROUND_ADVICE.starts_with("Harness 提示："));
    }

    /// A4 计数规则（纯函数）：未到阈值不触发；到阈值且 `tpr < 1.5` 才触发并翻倍；累计单调（多调用轮不清零）。
    #[test]
    fn advance_batch_nudge_rules() {
        // 未到阈值：累计但不触发，阈值不变。
        let mut cumulative = 0;
        let mut threshold = 12;
        assert!(!advance_batch_nudge(5, 3, &mut cumulative, &mut threshold));
        assert_eq!(cumulative, 5);
        assert_eq!(threshold, 12, "未到阈值不得推进阈值");

        // 到阈值且 tpr < 1.5：触发并翻倍。cumulative = 12, rounds = 12 ⇒ tpr = 1.0。
        assert!(advance_batch_nudge(7, 12, &mut cumulative, &mut threshold));
        assert_eq!(cumulative, 12);
        assert_eq!(threshold, 24, "12 → 24");

        // 到阈值但 tpr >= 1.5（边界，`<` 不成立）⇒ 不触发、阈值不变。
        let mut cumulative = 22;
        let mut threshold = 24;
        assert!(!advance_batch_nudge(2, 16, &mut cumulative, &mut threshold));
        assert_eq!(cumulative, 24);
        assert_eq!(threshold, 24, "已经在批处理时不得推进阈值");

        // 单调性：中间一轮多调用**不清零**累计（旧判据的缺陷回归钉）。
        let mut cumulative = 0;
        let mut threshold = 5;
        assert!(!advance_batch_nudge(3, 1, &mut cumulative, &mut threshold));
        assert_eq!(cumulative, 3, "多调用轮也要累计，不得归零");
        assert!(!advance_batch_nudge(1, 2, &mut cumulative, &mut threshold));
        assert_eq!(cumulative, 4);
        // rounds 3：tpr = 5/3 ≥ 1.5 ⇒ 累计已到阈值也不触发。
        assert!(!advance_batch_nudge(1, 3, &mut cumulative, &mut threshold));
        assert_eq!(cumulative, 5);
        // rounds 4：tpr = 6/4 = 1.5 ⇒ 仍不触发。
        assert!(!advance_batch_nudge(1, 4, &mut cumulative, &mut threshold));
        // rounds 5：tpr = 7/5 = 1.4 < 1.5 ⇒ 触发。
        assert!(advance_batch_nudge(1, 5, &mut cumulative, &mut threshold));
        assert_eq!(cumulative, 7, "累计从未被清零");
        assert_eq!(threshold, 10);

        // 阈值 0 ⇒ 永不触发。
        let mut cumulative = 0;
        let mut threshold = 0;
        assert!(!advance_batch_nudge(
            100,
            1,
            &mut cumulative,
            &mut threshold
        ));
        assert_eq!(threshold, 0);
    }

    /// A4：累计调用到阈值 ⇒ 下一轮请求末尾多一条不落 session 的提醒；阈值翻倍 ⇒ 再次触发需要更多调用。
    #[tokio::test]
    async fn batch_nudge_fires_at_threshold_and_doubles() {
        let model = ReminderProbeModel::new(10, 1);
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(20);
        limits.batch_nudge_at_tool_calls = 2;
        run_reminder_turn(&model, &mut session, limits).await;

        let sampled = model.sampled();
        assert!(sampled.len() >= 5, "用例需要至少 5 轮；实际 {sampled:?}");
        assert!(!sampled[0].batch_nudge && !sampled[1].batch_nudge);
        assert!(
            sampled[2].batch_nudge,
            "第 2 轮后累计 2 次调用 ⇒ 第 3 轮请求必须带提醒；实际 {sampled:?}"
        );
        assert!(!sampled[3].batch_nudge);
        assert!(
            sampled[4].batch_nudge,
            "阈值已翻倍到 4 ⇒ 第 5 轮再次提醒；实际 {sampled:?}"
        );
        assert!(sampled.iter().all(|p| p.total() <= 1));

        // 22 = 1 条用户消息 + 11 轮 assistant + 10 条工具结果；提醒不落 session。
        assert_eq!(
            session.messages().len(),
            22,
            "提醒只应存在于当轮请求，不得写进会话"
        );
        assert!(
            !session
                .messages()
                .iter()
                .any(|m| contains_prompt(m, BATCH_NUDGE_PROMPT)),
            "A4 提醒不得写进会话"
        );
    }

    /// A4：模型本来就在批处理（tpr >= 1.5）⇒ 即使累计远超阈值也不打扰（此时提醒是错的建议）。
    #[tokio::test]
    async fn batch_nudge_skips_when_model_already_batches() {
        let model = ReminderProbeModel::new(10, 2);
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(20);
        limits.batch_nudge_at_tool_calls = 2;
        run_reminder_turn(&model, &mut session, limits).await;

        assert!(
            model.sampled().iter().all(|p| !p.batch_nudge),
            "tpr = 2 ≥ 1.5 ⇒ 模型已在批处理，不得提醒；实际 {:?}",
            model.sampled()
        );
    }

    /// A6：阈值 60 → 120 → 240 各提醒一次；提醒不落 session。
    #[tokio::test]
    async fn soft_round_advice_doubles_at_60_120_240() {
        let model = ReminderProbeModel::new(250, 1);
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(300);
        limits.soft_round_advice_at = 60;
        run_reminder_turn(&model, &mut session, limits).await;

        let sampled = model.sampled();
        assert!(
            sampled.len() >= 240,
            "用例需要跑到第 240 轮；实际 {}",
            sampled.len()
        );
        assert!(!sampled[58].soft_round);
        assert!(sampled[59].soft_round, "第 60 轮必须提醒");
        assert!(!sampled[118].soft_round);
        assert!(sampled[119].soft_round, "第 120 轮必须再次提醒");
        assert!(!sampled[238].soft_round);
        assert!(sampled[239].soft_round, "第 240 轮必须再次提醒");
        assert!(sampled.iter().all(|p| p.total() <= 1));

        assert!(
            !session
                .messages()
                .iter()
                .any(|m| contains_prompt(m, SOFT_ROUND_ADVICE)),
            "A6 提醒只应存在于当轮请求，不得写进会话"
        );
    }

    /// A6：阈值每回合重置 —— 上一回合触发过并翻倍，新回合仍从基础阈值起算。
    #[tokio::test]
    async fn soft_round_advice_resets_each_turn() {
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(20);
        limits.soft_round_advice_at = 2;

        let first = ReminderProbeModel::new(3, 1);
        run_reminder_turn(&first, &mut session, limits.clone()).await;
        assert!(
            first.sampled()[1].soft_round,
            "第一回合第 2 轮必须提醒；实际 {:?}",
            first.sampled()
        );

        let second = ReminderProbeModel::new(2, 1);
        run_reminder_turn(&second, &mut session, limits).await;
        assert!(
            second.sampled()[1].soft_round,
            "新回合阈值必须回到 2（不能沿用上一回合翻倍后的值）；实际 {:?}",
            second.sampled()
        );
    }

    /// R5 注入优先级：三条同时置位 ⇒ 本次请求只有一条且是 narration，其余顺延到下一轮。
    #[tokio::test]
    async fn nudge_priority_prefers_narration_then_batch_then_soft_round() {
        // 第 1 轮沉默（narration 触发）；之后每轮说一句使其归零，但 A4 只看累计调用数。
        let model = ReminderProbeModel::new(10, 1).speak_from(1);
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(20);
        limits.narration_silence_tool_calls = 1;
        limits.batch_nudge_at_tool_calls = 1;
        limits.soft_round_advice_at = 2;
        run_reminder_turn(&model, &mut session, limits).await;

        let sampled = model.sampled();
        assert!(sampled.len() >= 4, "用例需要至少 4 轮；实际 {sampled:?}");
        assert_eq!(sampled[0], ReminderPresence::default());
        assert_eq!(
            sampled[1],
            ReminderPresence {
                narration: true,
                batch_nudge: false,
                soft_round: false,
            },
            "三条同时置位时本轮只能发 narration；实际 {sampled:?}"
        );
        assert_eq!(
            sampled[2],
            ReminderPresence {
                narration: false,
                batch_nudge: true,
                soft_round: false,
            },
            "A4 标志必须保留到下一轮；实际 {sampled:?}"
        );
        assert_eq!(
            sampled[3],
            ReminderPresence {
                narration: false,
                batch_nudge: false,
                soft_round: true,
            },
            "A6 标志必须再顺延一轮；实际 {sampled:?}"
        );
        assert!(
            sampled.iter().all(|p| p.total() <= 1),
            "每轮至多注入一条；实际 {sampled:?}"
        );
    }

    /// 阈值 `0` ⇒ A4 永不触发。
    #[tokio::test]
    async fn batch_nudge_is_off_at_zero() {
        let model = ReminderProbeModel::new(10, 1);
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(20);
        limits.batch_nudge_at_tool_calls = 0;
        run_reminder_turn(&model, &mut session, limits).await;
        assert!(
            model.sampled().iter().all(|p| !p.batch_nudge),
            "阈值 0 必须完全关闭 A4；实际 {:?}",
            model.sampled()
        );
    }

    /// 阈值 `0` ⇒ A6 永不触发。
    #[tokio::test]
    async fn soft_round_advice_is_off_at_zero() {
        let model = ReminderProbeModel::new(10, 1);
        let mut session = MemorySession::new();
        let mut limits = RunLimits::new(20);
        limits.soft_round_advice_at = 0;
        run_reminder_turn(&model, &mut session, limits).await;
        assert!(
            model.sampled().iter().all(|p| !p.soft_round),
            "阈值 0 必须完全关闭 A6；实际 {:?}",
            model.sampled()
        );
    }

    // ── 收卷轮（`final_report_prompt`） ─────────────────────────────

    /// 探针：记录每轮请求里是否带收卷指令、是否仍带着工具表。
    struct FinalReportProbeModel {
        /// 前多少轮只发工具调用（不发正文）。
        tool_rounds: usize,
        round: AtomicUsize,
        /// 每次请求：`(带收卷指令, 工具表非空)`。
        sampled: Mutex<Vec<(bool, bool)>>,
    }

    /// 请求次数硬上限（越过即 panic）：本探针恒发工具调用，一旦上限判定失效回合就是忙循环，且 future 从不 `Pending` ⇒ 外部 timeout 抓不住。
    const FINAL_REPORT_PROBE_MAX_CALLS: usize = 64;

    impl FinalReportProbeModel {
        fn new(tool_rounds: usize) -> Self {
            Self {
                tool_rounds,
                round: AtomicUsize::new(0),
                sampled: Mutex::new(Vec::new()),
            }
        }

        fn sampled(&self) -> Vec<(bool, bool)> {
            self.sampled.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Model for FinalReportProbeModel {
        fn model_id(&self) -> &str {
            "final-report-probe"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            // 收卷指令是拼接文本（提示词 + 固定尾句），故用 `contains` 而非精确相等。
            self.sampled.lock().unwrap().push((
                request.messages.iter().any(|m| {
                    m.content.iter().any(|b| {
                        matches!(b, ContentBlock::Text { text } if text.contains(FINAL_REPORT_SENTINEL))
                    })
                }),
                !request.tools.is_empty(),
            ));

            let round = self.round.fetch_add(1, Ordering::SeqCst);
            assert!(
                round < FINAL_REPORT_PROBE_MAX_CALLS,
                "回合跑了 {} 轮仍未收场 —— 到点判定失效（忙循环，超时抓不住）",
                FINAL_REPORT_PROBE_MAX_CALLS
            );
            if round < self.tool_rounds {
                return Ok(ys_model::ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ys_core::ToolCallId(format!("f{round}")),
                            name: "noop".into(),
                            arguments: serde_json::json!({}),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ToolCalls,
                });
            }
            Ok(ys_model::ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "report".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    /// 收卷指令的**可识别前缀**（与 `final_report_prompt` 的取值一致）。
    const FINAL_REPORT_SENTINEL: &str = "WRAP_UP_SENTINEL";

    /// 跑一个回合；忙循环保护在探针里（探针 `complete` 立即 `Ready`，`tokio::time::timeout` 永远等不到 `Pending`）。
    async fn run_final_report(
        model: &FinalReportProbeModel,
        limits: RunLimits,
    ) -> (MemorySession, CollectingSink) {
        let registry = ToolRegistry::build(vec![Box::new(NoopTool) as Box<dyn Tool>]).unwrap();
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(model, &registry, &mut session, &mut events, limits);
            let _ = BasicLoop.run_turn(AgentInput::text("go"), &mut ctx).await;
        }
        (session, events)
    }

    /// 未配置 `final_report_prompt` ⇒ 原样切断：不额外跑一轮，收场 `MaxRounds`（回归守卫）。
    #[tokio::test]
    async fn final_report_is_off_by_default() {
        let model = FinalReportProbeModel::new(usize::MAX);
        let (_, events) = run_final_report(&model, RunLimits::new(2)).await;

        assert_eq!(model.sampled().len(), 2, "max_rounds=2 ⇒ 恰好 2 次请求");
        assert!(
            model.sampled().iter().all(|(hint, _)| !*hint),
            "默认不得注入收卷指令；实际 {:?}",
            model.sampled()
        );
        let finished = events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::RunFinished { stop_reason, .. } => Some(stop_reason.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(finished, vec![StopReason::MaxRounds]);
    }

    /// 配置了收卷提示 ⇒ 到点多跑一轮并注入指令，且该轮保留工具表（不破前缀缓存）。
    #[tokio::test]
    async fn final_report_runs_once_and_keeps_tools() {
        let model = FinalReportProbeModel::new(usize::MAX);
        let mut limits = RunLimits::new(2);
        limits.final_report_prompt = Some(FINAL_REPORT_SENTINEL.to_string());
        let (_, events) = run_final_report(&model, limits).await;

        let sampled = model.sampled();
        assert_eq!(sampled.len(), 3, "2 轮 + 1 轮收卷；实际 {sampled:?}");
        assert_eq!(
            &sampled[0..2],
            &[(false, true), (false, true)],
            "前两轮不带收卷指令；实际 {sampled:?}"
        );
        assert_eq!(
            sampled[2],
            (true, true),
            "第 3 轮必须带收卷指令**且保留工具表**（空表会破前缀缓存）；实际 {sampled:?}"
        );

        // 收卷轮之后必须真的收场，不能因为模型又调了工具而无限续。
        let finished = events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::RunFinished { stop_reason, .. } => Some(stop_reason.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(finished, vec![StopReason::MaxRounds]);
    }

    /// 收卷轮只给一次：模型在收卷轮里又发起工具调用，也必须强制收场。
    #[tokio::test]
    async fn final_report_gives_up_after_one_round_even_if_model_calls_tools() {
        // 永远发工具调用：若不设一次性闸，回合永远不会结束。
        let model = FinalReportProbeModel::new(usize::MAX);
        let mut limits = RunLimits::new(1);
        limits.final_report_prompt = Some(FINAL_REPORT_SENTINEL.to_string());
        let (_, events) = run_final_report(&model, limits).await;

        assert_eq!(
            model.sampled().len(),
            2,
            "1 轮 + 1 轮收卷后必须收场；实际 {:?}",
            model.sampled()
        );
        assert!(model.sampled()[1].0, "第 2 轮是收卷轮");
        let finished = events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::RunFinished { stop_reason, .. } => Some(stop_reason.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(finished, vec![StopReason::MaxRounds]);
    }

    /// 墙钟到点同样触发收卷轮，且收场归因为 `Cancelled`（预算到点 = 取消，不是故障）。
    #[tokio::test]
    async fn wall_clock_triggers_final_report() {
        let model = FinalReportProbeModel::new(usize::MAX);
        let mut limits = RunLimits::new(u32::MAX);
        limits.final_report_prompt = Some(FINAL_REPORT_SENTINEL.to_string());
        // 零预算 ⇒ 第 1 轮就到点（不必真的等）。
        limits.wall_clock = Some(Duration::ZERO);
        let (_, events) = run_final_report(&model, limits).await;

        let sampled = model.sampled();
        assert_eq!(sampled.len(), 1, "首轮即为收卷轮；实际 {sampled:?}");
        assert_eq!(sampled[0], (true, true), "收卷轮带指令且保留工具表");
        let finished = events
            .events()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::RunFinished { stop_reason, .. } => Some(stop_reason.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(finished, vec![StopReason::Cancelled]);
    }

    /// `deadline_reached` 与是否配提示词无关（混为一谈会让 `max_rounds` 对未配置的调用方完全失效），且轮数先于墙钟归因。
    #[test]
    fn deadline_reached_prefers_max_rounds() {
        let mut limits = RunLimits::new(5);
        assert_eq!(
            deadline_reached(&limits, 99, Duration::from_secs(99)),
            Some(FinalReportCause::MaxRounds),
            "未配置收卷提示时，轮数上限照样必须到点（否则 max_rounds 失效）"
        );
        assert_eq!(
            deadline_reached(&limits, 0, Duration::from_secs(99)),
            None,
            "未配墙钟 ⇒ 时间不参与判定"
        );

        limits.final_report_prompt = Some("x".into());
        limits.wall_clock = Some(Duration::from_secs(10));
        assert_eq!(deadline_reached(&limits, 4, Duration::from_secs(9)), None);
        assert_eq!(
            deadline_reached(&limits, 5, Duration::from_secs(9)),
            Some(FinalReportCause::MaxRounds)
        );
        assert_eq!(
            deadline_reached(&limits, 1, Duration::from_secs(10)),
            Some(FinalReportCause::WallClock)
        );
        // 两者同时到点 ⇒ 归因为轮数（硬上限更贴切）。
        assert_eq!(
            deadline_reached(&limits, 5, Duration::from_secs(10)),
            Some(FinalReportCause::MaxRounds)
        );
        // 宽限把墙钟判定整体推迟。
        limits.final_report_grace = Duration::from_secs(5);
        assert_eq!(deadline_reached(&limits, 1, Duration::from_secs(14)), None);
        assert_eq!(
            deadline_reached(&limits, 1, Duration::from_secs(15)),
            Some(FinalReportCause::WallClock)
        );
    }

    // ==================== 子 agent 被插话后仍能收尾 ====================

    /// 模拟 `subagent_send` 的投递：第 1 轮调用期间往子自己那份边界源推一条 `Role::User` 的 `Steer`；逐次记下请求快照（只看会话分不清「本轮就看到」与「本轮之后才 append」）。
    struct SteerMidRunModel {
        boundary: Arc<ys_protocol::QueueBoundarySource>,
        steer_text: String,
        calls: AtomicUsize,
        requests: Mutex<Vec<Vec<Message>>>,
    }

    #[async_trait]
    impl Model for SteerMidRunModel {
        fn model_id(&self) -> &str {
            "steer-mid-run"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            self.requests
                .lock()
                .unwrap()
                .push(request.messages.to_vec());
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // 子 agent 正在第 1 轮里跑工具：此刻父 agent 投来一句话。
                self.boundary.push(Boundary::Steer(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: self.steer_text.clone(),
                    }],
                }));
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ys_core::ToolCallId("mid-run-0".into()),
                            name: "noop".into(),
                            arguments: serde_json::json!({}),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::ToolCalls,
                })
            } else {
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: "final answer".into(),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                })
            }
        }
    }

    /// 子 agent 被插话后仍能跑完并以 `Completed` 收尾：插话必须出现在下一轮的请求里（而不只是 append 进会话）。
    #[tokio::test]
    async fn steer_mid_run_still_finishes_completed() {
        const MARKER: &str = "SUBAGENT-SEND-STEER";
        let registry = ToolRegistry::build(vec![Box::new(NoopTool) as Box<dyn Tool>]).unwrap();
        let boundary = Arc::new(ys_protocol::QueueBoundarySource::new());
        let model = SteerMidRunModel {
            boundary: boundary.clone(),
            steer_text: MARKER.to_string(),
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        };
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();

        let outcome = {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            )
            .with_boundary(boundary.clone());
            BasicLoop.run_turn(AgentInput::text("go"), &mut ctx).await
        };

        // ③ 不出现 LoopError。
        let result = match outcome {
            Ok(result) => result,
            Err(err) => panic!("插话不得让子 agent 的回合以 LoopError 收场：{err:?}"),
        };

        let requests = model.requests.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            2,
            "工具轮 + 收尾轮 ⇒ 恰两次模型请求；实际 {}",
            requests.len()
        );
        assert!(
            !requests[0].iter().any(|m| content_has_text(m, MARKER)),
            "投递发生在第 1 次请求之后，故第 1 次请求里不可能有它：{:?}",
            requests[0]
        );
        // ① 子确实看到了插话：正文进了**下一次**模型请求。
        assert!(
            requests[1].iter().any(|m| content_has_text(m, MARKER)),
            "插话必须出现在第 2 次模型请求的 messages 里（否则等于没送达）：{:?}",
            requests[1]
        );
        assert!(
            requests[1]
                .iter()
                .rev()
                .any(|m| m.role == Role::User && content_has_text(m, MARKER)),
            "插话以 `Role::User` 身份进请求（`subagent_send` 的投递角色）：{:?}",
            requests[1]
        );
        assert!(
            session
                .messages()
                .iter()
                .any(|m| content_has_text(m, MARKER)),
            "插话必须落进子会话（下一轮才会被重读）：{:?}",
            session.messages()
        );
        // ② 插话没有把子 agent 搞崩：照常收尾。
        assert_eq!(
            result.stop_reason,
            StopReason::Completed,
            "被插话的子 agent 必须以 `Completed` 收尾"
        );
        assert_eq!(result.rounds, 2, "插话只延长一轮，不得额外空转");
        assert!(
            result
                .final_message
                .as_ref()
                .is_some_and(|m| content_has_text(m, "final answer")),
            "收尾必须带上模型给的最终答复：{:?}",
            result.final_message
        );
        assert!(
            events.events().iter().any(|e| matches!(
                e,
                AgentEvent::UserMessage { message } if content_has_text(message, MARKER)
            )),
            "插话必须发出 UserMessage 事件（父/UI 靠它把消息标为已生效）：{:?}",
            events.events()
        );
    }

    // ==================== 主路径复用会话快照 ====================

    /// 包装真实 session，留住 `shared_messages()` 交出过的所有快照：复用快照的是同一个 `Arc`（`clone` 不改地址），`to_vec()` 重拷则必不等。
    struct SnapshotRecordingSession {
        inner: MemorySession,
        handed_out: Mutex<Vec<Arc<Vec<Message>>>>,
    }

    #[async_trait]
    impl Session for SnapshotRecordingSession {
        fn messages(&self) -> &[Message] {
            self.inner.messages()
        }

        fn shared_messages(&self) -> Arc<Vec<Message>> {
            let snapshot = self.inner.shared_messages();
            self.handed_out.lock().unwrap().push(Arc::clone(&snapshot));
            snapshot
        }

        async fn append(&mut self, message: Message) -> Result<(), ys_session::SessionError> {
            self.inner.append(message).await
        }
    }

    /// 恒返回纯文本的 model，并记下每次请求携带的 `messages` 快照。
    struct SnapshotRecordingModel {
        requests: Mutex<Vec<Arc<Vec<Message>>>>,
    }

    #[async_trait]
    impl Model for SnapshotRecordingModel {
        fn model_id(&self) -> &str {
            "snapshot-recording"
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            self.requests.lock().unwrap().push(request.messages.clone());
            Ok(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    /// 主路径必须把 session 快照直接交给请求（`Arc::ptr_eq`），不得经 `to_vec()` 重拷（新缓冲区与所有已交出的快照都不等）。
    #[tokio::test]
    async fn turn_request_reuses_session_snapshot() {
        let registry = ToolRegistry::build(vec![]).unwrap();
        let model = SnapshotRecordingModel {
            requests: Mutex::new(Vec::new()),
        };
        let mut session = SnapshotRecordingSession {
            inner: MemorySession::new(),
            handed_out: Mutex::new(Vec::new()),
        };
        let mut events = CollectingSink::new();

        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(3),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }

        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "单轮纯文本任务只应调用模型一次");
        let sent = &requests[0];

        // 前置：回合确实推进了会话（用户消息 + assistant 回复），否则下面「复用」无意义。
        assert_eq!(session.messages().len(), 2, "一条用户消息 + 一条回复");
        assert_eq!(session.messages()[1].role, Role::Assistant);
        let handed_out = session.handed_out.lock().unwrap();
        assert!(!handed_out.is_empty(), "本回合必须至少取过一次共享快照");

        assert!(
            handed_out.iter().any(|s| Arc::ptr_eq(s, sent)),
            "请求必须直接复用 session 的快照；与所有已交出的快照都不等 ⇒ 请求构造把整个历史重拷了一遍"
        );
    }

    // ==================== T11t：折叠时图片追加到**同一条**消息 ====================

    /// 固定返回一张图（+ 文本）的工具：图的 `path`/`detail` 由构造时给定。
    struct ImageTool {
        name: &'static str,
        media: Vec<ys_core::MediaAttachment>,
    }

    #[async_trait::async_trait]
    impl Tool for ImageTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(self.name, "returns an image", serde_json::json!({}))
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext<'_>,
        ) -> Result<CoreToolResult, ys_tool::ToolError> {
            Ok(CoreToolResult {
                content: format!("{} ok", self.name),
                is_error: false,
                media: self.media.clone(),
                end_turn: false,
            })
        }
    }

    fn image_attachment(path: &str, detail: ys_core::ImageDetail) -> ys_core::MediaAttachment {
        ys_core::MediaAttachment::Image {
            path: path.to_string(),
            detail: Some(detail),
        }
    }

    /// 跑一个「一次调用 `tool` → 收尾」的回合，返回折叠后的工具结果消息与折叠后的消息总数。
    async fn run_one_tool_and_get_result_message(
        tool: Box<dyn Tool>,
        tool_name: &str,
    ) -> (Message, usize) {
        let registry = ToolRegistry::build(vec![tool]).unwrap();
        let model = MockModel::new("m");
        model.push_tool_call(tool_name, serde_json::json!({}));
        model.push_text("done");
        let mut session = MemorySession::new();
        let mut events = CollectingSink::new();
        {
            let mut ctx = make_ctx(
                &model,
                &registry,
                &mut session,
                &mut events,
                RunLimits::new(5),
            );
            BasicLoop
                .run_turn(AgentInput::text("go"), &mut ctx)
                .await
                .unwrap();
        }
        let msgs = session.messages();
        let msg = msgs
            .iter()
            .find(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            })
            .expect("折叠必须产生一条含 ToolResult 的消息")
            .clone();
        (msg, msgs.len())
    }

    /// T11t：图片与 `ToolResult` 追加在同一条消息里 —— 拆成两条会让消息数与工具调用数不再对应（provider 敏感）。
    #[tokio::test]
    async fn collapse_appends_images_to_the_same_tool_result_message() {
        let tool = ImageTool {
            name: "view_image",
            media: vec![
                image_attachment("/tmp/a.png", ys_core::ImageDetail::High),
                image_attachment("/tmp/b.jpg", ys_core::ImageDetail::Low),
            ],
        };
        let (msg, msg_count) =
            run_one_tool_and_get_result_message(Box::new(tool), "view_image").await;

        assert_eq!(
            msg.content.len(),
            1 + 2,
            "块数 = 1 个 ToolResult + media.len() 个 Image；content = {:?}",
            msg.content
        );
        assert!(
            matches!(
                &msg.content[0],
                ContentBlock::ToolResult { tool_call_id, content, .. }
                    if tool_call_id.0 == "mock-view_image" && content == "view_image ok"
            ),
            "首块仍是该次调用的 ToolResult；content = {:?}",
            msg.content
        );
        assert_eq!(
            &msg.content[1..],
            &[
                ContentBlock::Image {
                    path: "/tmp/a.png".into(),
                    detail: Some(ys_core::ImageDetail::High),
                },
                ContentBlock::Image {
                    path: "/tmp/b.jpg".into(),
                    detail: Some(ys_core::ImageDetail::Low),
                },
            ][..],
            "图片块的 path/detail 必须与原 MediaAttachment 逐字段一致"
        );
        assert!(
            matches!(msg.content.last(), Some(ContentBlock::Image { .. })),
            "最后一块必须是 Image；content = {:?}",
            msg.content
        );
        // 用户消息 + assistant 工具调用 + 折叠结果消息 + 收尾 assistant = 4（图片另起消息会变多）。
        assert_eq!(msg_count, 4, "折叠仍只产生一条消息，图片不得另起一条");
    }

    /// T11t 补充：`media` 为空 ⇒ 块数仍是 1（无附件不凭空多块）。
    #[tokio::test]
    async fn collapse_without_media_yields_single_block() {
        let tool = ImageTool {
            name: "view_image",
            media: Vec::new(),
        };
        let (msg, msg_count) =
            run_one_tool_and_get_result_message(Box::new(tool), "view_image").await;
        assert_eq!(
            msg.content.len(),
            1,
            "无附件时块数仍是 1：{:?}",
            msg.content
        );
        assert!(matches!(&msg.content[0], ContentBlock::ToolResult { .. }));
        assert_eq!(msg_count, 4, "无附件时消息数同样不变");
    }
}
