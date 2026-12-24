//! 上下文压缩：`plan()` 绝不碰 model，`execute()` 不持有 session、失败时一个字节都不改。

use std::ops::Range;
use std::sync::Arc;

use ys_component::CompactPolicy;
use ys_core::{ContentBlock, Message, Role, Usage};
use ys_model::{Model, ModelRequest};

/// 摘要文本的包裹标记（一条 `Role::User` 角色的摘要 checkpoint）。
const SUMMARY_OPEN: &str = "[上下文摘要]";
const SUMMARY_CLOSE: &str = "[/上下文摘要]";

/// 切分计划：纯数据，可逐字段构造（测试与调用方靠它对齐索引）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactPlan {
    /// 要被摘要掉的消息区间（`0..keep_from`）
    pub summarize: Range<usize>,
    /// 原样保留的消息区间（`keep_from..len`）
    pub keep: Range<usize>,
    /// 生成本计划时 `messages` 的长度；`execute` 校验它并检查两区间无缝覆盖 `0..len`。
    pub len: usize,
}

/// 规划切分点（纯函数、同步、无 IO）：`fixed_prompt_tokens` 从保留预算中扣除以与真实占用同口径；B-1 两段必须都非空；P1-2 保留段首条不得含 `ToolResult`（其 `ToolUse` 已进摘要段 ⇒ 孤立 `role:"tool"` ⇒ 400）。
pub fn plan(
    messages: &[Message],
    policy: &CompactPolicy,
    window: usize,
    fixed_prompt_tokens: usize,
) -> Option<CompactPlan> {
    let len = messages.len();
    if len < 2 {
        return None;
    }

    let base_budget = policy.keep_budget(window);
    // 固定开销吃光预算时退化为保留末条（末条含 ToolResult 时一并保留其配对 ToolUse）。
    let keep_budget = if fixed_prompt_tokens >= base_budget {
        tail_pair_tokens(messages)
    } else {
        base_budget - fixed_prompt_tokens
    };
    let mut keep_from = len;
    let mut kept_tokens = 0usize;
    for msg in messages.iter().rev() {
        let msg_tokens = crate::token::estimate_tokens(msg);
        // 严格大于：恰好用满预算的消息要留下。
        if kept_tokens + msg_tokens > keep_budget {
            break;
        }
        kept_tokens += msg_tokens;
        keep_from -= 1;
    }

    // B-1 先钳制再在其上做 P1-2 前推：前推只增大 `keep_from`，两个不变量同时成立。
    let mut keep_from = keep_from.max(1).min(len - 1);

    // P1-2：前推跳过含 `ToolResult` 的消息（其 `ToolUse` 已进摘要段 ⇒ 孤立 `role:"tool"` ⇒ 400）。
    while keep_from < len - 1 && contains_tool_result(&messages[keep_from]) {
        keep_from += 1;
    }
    // 末条自己就是 tool_result ⇒ 无合法切点：不压缩永远优于压出一个非法会话。
    if contains_tool_result(&messages[keep_from]) {
        return None;
    }

    Some(CompactPlan {
        summarize: 0..keep_from,
        keep: keep_from..len,
        len,
    })
}

/// 末条及其配对 `ToolUse` 消息的估算 token 数（预算耗尽时的最小保留量）。
fn tail_pair_tokens(messages: &[Message]) -> usize {
    let last = messages.len() - 1;
    let mut tokens = crate::token::estimate_tokens(&messages[last]);
    if last > 0 && contains_tool_result(&messages[last]) {
        tokens += crate::token::estimate_tokens(&messages[last - 1]);
    }
    tokens
}

/// 消息里是否含 `ToolResult` 块（P1-2 判定：保留段首条若含它，其 `ToolUse` 必在摘要段）。
fn contains_tool_result(msg: &Message) -> bool {
    msg.content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}

/// 一次压缩的产物：**新消息表** + 供事件/命令汇报的估算数据。
#[non_exhaustive]
#[derive(Debug)]
pub struct CompactOutcome {
    /// 新消息表（摘要 + 保留段）—— 调用方拿它 `session.replace_all(...)`
    pub messages: Vec<Message>,
    /// 压缩前的估算 token 数（含每轮固定开销 ⇒ 与真实占用同口径；非 provider 真实 usage）。
    pub estimated_tokens_before: usize,
    /// 压缩后的估算 token 数（同样含固定开销）。
    pub estimated_tokens_after: usize,
    /// 被摘要掉的消息条数
    pub summarized: usize,
    /// 原样保留的消息条数
    pub kept: usize,
    /// 摘要模型调用消耗的 provider 真实 usage（供 `RoundUsage { purpose: Compaction }` 上报）
    pub usage: Usage,
}

/// 压缩失败的原因。
#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    /// 摘要调用失败（模型报错，或返回里没有可用文本 —— B-2）
    #[error("summarization failed: {0}")]
    Summarize(String),
    /// 会话落盘失败（由调用方的 `replace_all` 归类）
    #[error("storage error: {0}")]
    Storage(String),
}

/// 自动触发与 `/compact` 共用的唯一实现；`live_system` 须逐字复用活对话 system 才能命中 KV cache。
pub async fn execute(
    messages: &[Message],
    plan: &CompactPlan,
    model: &dyn Model,
    policy: &CompactPolicy,
    fixed_prompt_tokens: usize,
    live_system: Option<&str>,
) -> Result<CompactOutcome, CompactError> {
    // 必须显式校验而非 `debug_assert_eq!`：`CompactPlan` 是 `pub` 且承诺可逐字段构造，release 下跳过会静默丢尾部消息。
    let expected = messages.len();
    if plan.len != expected {
        return Err(CompactError::Summarize(format!(
            "compact plan is stale: plan.len = {} but messages.len = {expected}",
            plan.len
        )));
    }
    // 区间还须无缝且完整覆盖 `0..len`：只查「越界 + 非空」拦不住尾部丢失或区间有缝。
    if plan.summarize.start != 0
        || plan.summarize.end != plan.keep.start
        || plan.keep.end != expected
    {
        return Err(CompactError::Summarize(format!(
            "compact plan must cover 0..{expected} without gaps: summarize {:?}, keep {:?}",
            plan.summarize, plan.keep
        )));
    }

    let to_summarize = messages.get(plan.summarize.clone()).ok_or_else(|| {
        CompactError::Summarize(format!(
            "compact plan out of range: summarize {:?} of {} messages",
            plan.summarize,
            messages.len()
        ))
    })?;
    let to_keep = messages.get(plan.keep.clone()).ok_or_else(|| {
        CompactError::Summarize(format!(
            "compact plan out of range: keep {:?} of {} messages",
            plan.keep,
            messages.len()
        ))
    })?;
    // B-1 的第二道闸：即便调用方手搓了一个畸形 plan，也绝不产出「空保留段」。
    if to_summarize.is_empty() || to_keep.is_empty() {
        return Err(CompactError::Summarize(
            "compact plan must leave both a summarize range and a keep range".into(),
        ));
    }

    let estimated_tokens_before =
        crate::token::estimate_session_tokens(messages) + fixed_prompt_tokens;

    // B-3：先摘要、成功之后才构造新消息表 —— 失败全在 `?` 处返回，session 自然未动。
    let (summary, usage) = generate_summary(
        model,
        to_summarize,
        live_system,
        &policy.summary_system_prompt,
    )
    .await?;
    let summary_text = format!("{SUMMARY_OPEN}\n{summary}\n{SUMMARY_CLOSE}");

    // 不写伪造的 assistant ack（会被当真实发言落盘、导出、下次再摘要）；User/Assistant 交替由下面两条构造分支保证。
    let mut out: Vec<Message> = Vec::with_capacity(to_keep.len() + 1);
    if to_keep[0].role == Role::User {
        out.push(merge_summary_into(&to_keep[0], &summary_text));
        out.extend(to_keep[1..].iter().cloned());
    } else {
        out.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: summary_text }],
        });
        out.extend(to_keep.iter().cloned());
    }

    let estimated_tokens_after = crate::token::estimate_session_tokens(&out) + fixed_prompt_tokens;
    Ok(CompactOutcome {
        messages: out,
        estimated_tokens_before,
        estimated_tokens_after,
        summarized: to_summarize.len(),
        kept: to_keep.len(),
        usage,
    })
}

/// 把摘要并入一条消息作为文本前缀；两条路径都逐字保留原有 `content`。
fn merge_summary_into(msg: &Message, summary_text: &str) -> Message {
    let mut content = msg.content.clone();
    match content.first_mut() {
        Some(ContentBlock::Text { text }) => {
            let merged = format!("{summary_text}\n\n{text}");
            *text = merged;
        }
        _ => content.insert(
            0,
            ContentBlock::Text {
                text: summary_text.to_string(),
            },
        ),
    }
    Message {
        role: msg.role.clone(),
        content,
    }
}

/// 用模型生成旧消息的摘要；摘要指令必须作末尾 user 消息而非 system，否则序列化前缀断、KV cache 全不命中。
async fn generate_summary(
    model: &dyn Model,
    messages: &[Message],
    live_system: Option<&str>,
    summary_instruction: &str,
) -> Result<(String, Usage), CompactError> {
    // 用收集型 sink 而非 `NoopModelEventSink`：摘要失败的真实成因是「只输出 reasoning、无正文」。
    let mut sink = ThinkingFallbackSink::default();
    // 末尾追加摘要指令（**活对话消息在前** ⇒ 前缀逐字不变）。
    let mut request_messages = messages.to_vec();
    request_messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: summary_instruction.to_string(),
        }],
    });
    let request = ModelRequest {
        messages: Arc::new(request_messages),
        tools: Arc::new(vec![]),
        // 活对话的 system（与主调用逐字相同）⇒ 前缀不断 ⇒ 命中 KV cache。
        system: live_system.map(str::to_string),
        // `max_tokens` 刻意不设：摘要被截断会丢掉被压缩的历史，交由 provider 上限更稳。
        ..Default::default()
    };
    let response = model
        .complete(request, &mut sink)
        .await
        .map_err(|e| CompactError::Summarize(e.to_string()))?;

    // 先取 `usage`（消费 `response.message` 之前），压缩成本必须可上报。
    let usage = response.usage;

    // 拼接全部正文块（无分隔符）：有的 provider 会把一次回答拆成多块。
    let text = response.message.joined_text(ys_core::TextJoin::None);

    // 空白响应先降级到思考内容：模型只输出 reasoning 而无正文时，thinking 仍是为这段历史写的文字。
    let text = if text.trim().is_empty() {
        let fallback = sink.take_thinking();
        if fallback.trim().is_empty() {
            return Err(CompactError::Summarize("模型没有返回任何文本".into()));
        }
        fallback
    } else {
        text
    };
    Ok((text, usage))
}

/// 收集思考内容的 sink —— 摘要失败时的降级来源，只收 `ThinkingDelta`（正文由 `ModelResponse` 提供）。
#[derive(Default)]
struct ThinkingFallbackSink {
    thinking: String,
}

impl ThinkingFallbackSink {
    /// 取走已收集的思考内容（一次性）。
    fn take_thinking(&mut self) -> String {
        std::mem::take(&mut self.thinking)
    }
}

impl ys_model::ModelEventSink for ThinkingFallbackSink {
    fn emit(&mut self, event: ys_model::ModelEvent) -> Result<(), ys_core::EventError> {
        if let ys_model::ModelEvent::ThinkingDelta { text } = event {
            self.thinking.push_str(&text);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ys_core::Usage;
    use ys_model::{FinishReason, MockModel, ModelError, ModelEventSink, ModelResponse};

    /// 400 字节 ASCII ≈ 100 token（估算器：字节 / 4）；用字符数 = token × 4 使切分边界可精确断言。
    fn text_msg(role: Role, tokens: usize) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: "a".repeat(tokens * 4),
            }],
        }
    }

    /// 交替角色的会话（偶数 index = User，奇数 = Assistant）。
    fn conversation(n: usize, tokens: usize) -> Vec<Message> {
        (0..n)
            .map(|i| {
                text_msg(
                    if i % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    tokens,
                )
            })
            .collect()
    }

    /// 带 `ToolUse` 块的 Assistant 消息（`arguments` 撑到 `tokens` token）。
    fn tool_use_msg(tokens: usize) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: ys_core::ToolCallId("tc-1".into()),
                name: "bash".into(),
                arguments: serde_json::Value::String("a".repeat(tokens * 4)),
            }],
        }
    }

    /// 带 `ToolResult` 块的 User 消息（`BasicLoop` Step 10 就是这么打包工具结果的）。
    fn tool_result_msg(tokens: usize) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: ys_core::ToolCallId("tc-1".into()),
                content: "a".repeat(tokens * 4),
                is_error: false,
            }],
        }
    }

    fn text_of(msg: &Message) -> String {
        msg.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// 重建结果里不得出现**连续同角色**（user/assistant 交替是 provider 的硬要求）。
    fn assert_alternates(msgs: &[Message]) {
        for w in msgs.windows(2) {
            assert_ne!(
                w[0].role, w[1].role,
                "出现连续同角色消息，交替被破坏：{msgs:?}"
            );
        }
    }

    /// 重建结果里的每条 Assistant 消息都必须是模型真实产出（在输入里逐字存在）—— 加回合成 ack 立刻变红。
    fn assert_no_synthetic_assistant(out: &[Message], input: &[Message]) {
        for m in out.iter().filter(|m| m.role == Role::Assistant) {
            assert!(
                input.contains(m),
                "重建结果里出现非模型产出的 Assistant 消息（伪造）：{m:?}"
            );
        }
    }

    fn summary_count(msgs: &[Message]) -> usize {
        msgs.iter()
            .filter(|m| text_of(m).contains(SUMMARY_OPEN))
            .count()
    }

    // ==================== plan()：早退与切分 ====================

    /// 单条消息（`app_loop::every_request_variant_is_handled` 的会话形状）⇒ `None`，且据此不调用 model。
    #[tokio::test]
    async fn plan_early_exit_means_model_never_called() {
        struct NeverCalledModel;

        #[async_trait::async_trait]
        impl Model for NeverCalledModel {
            fn model_id(&self) -> &str {
                "never-called"
            }
            async fn complete(
                &self,
                _request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                panic!("plan() 早退时不得调用 model（MockModel 空队列会 panic）");
            }
        }

        let policy = CompactPolicy::default();
        let messages = vec![text_msg(Role::User, 1)];
        assert!(
            plan(&messages, &policy, 128_000, 0).is_none(),
            "单条消息无从切分，必须返回 None"
        );

        // 照抄 Step 4b 的调用形状：只有 plan 给出计划才轮到 model（否则 panic 打红）。
        let model = NeverCalledModel;
        if let Some(p) = plan(&messages, &policy, 128_000, 0) {
            let _ = execute(&messages, &p, &model, &policy, 0, None).await;
        }
    }

    /// B-1（一）：末条自己就超预算 ⇒ `keep_from == len − 1`，保留段含末条。
    #[test]
    fn b1_oversized_last_message_is_kept() {
        let policy = CompactPolicy::default();
        let messages = vec![
            text_msg(Role::User, 10),
            text_msg(Role::Assistant, 10),
            text_msg(Role::User, 100_000), // 单条就远超 keep_budget(128_000) = 12_800
        ];

        let p = plan(&messages, &policy, 128_000, 0).expect("应产出计划（两段都非空）");

        assert_eq!(p.keep.start, messages.len() - 1, "上钳到 len − 1");
        assert_eq!(p.keep.end, messages.len());
        assert!(!p.keep.is_empty(), "保留段不得为空");
        assert!(
            text_of(&messages[p.keep.start]).starts_with("aaaa"),
            "保留段必须含最新那条（本轮用户消息）"
        );
        assert_eq!(p.summarize, 0..messages.len() - 1);
    }

    /// B-1（二）：首条巨大 ⇒ `keep_from == 1`，摘要段非空 —— 否则压缩每轮空转。
    #[test]
    fn b1_oversized_first_message_still_makes_progress() {
        let policy = CompactPolicy::default();
        let messages = vec![
            text_msg(Role::User, 100_000),
            text_msg(Role::Assistant, 10),
            text_msg(Role::User, 10),
        ];

        let p = plan(&messages, &policy, 128_000, 0).expect("应产出计划");

        assert_eq!(p.keep.start, 1, "下钳到 1 ⇒ 首条（巨大者）进摘要段");
        assert_eq!(p.summarize, 0..1);
        assert!(!p.summarize.is_empty(), "摘要段不得为空（否则零进展）");
        assert!(!p.keep.is_empty(), "保留段不得为空");
    }

    /// 切分边界精确：恰好用满预算的消息必须被保留（`>` 改成 `>=` ⇒ 红）。
    #[test]
    fn partition_boundary_is_exact() {
        let policy = CompactPolicy::default();
        let messages = conversation(3, 100);

        let p = plan(&messages, &policy, 2000, 0).expect("应产出计划");

        assert_eq!(p.keep, 1..3, "恰好用满预算的两条都要留下");
        assert_eq!(p.summarize, 0..1);
    }

    /// `len < 2` 一律 `None`（B-1 的前置闸）。
    #[test]
    fn plan_returns_none_below_two_messages() {
        let policy = CompactPolicy::default();
        assert!(plan(&[], &policy, 128_000, 0).is_none());
        assert!(plan(&[text_msg(Role::User, 1)], &policy, 128_000, 0).is_none());
    }

    /// B2：固定开销从保留预算中扣除，使切分与真实占用同口径（扣掉 100 后只留末条）。
    #[test]
    fn b2_keep_budget_deducts_fixed_prompt_tokens() {
        let policy = CompactPolicy::default();
        let messages = conversation(3, 100); // keep_budget(2000) = 200
        assert_eq!(plan(&messages, &policy, 2000, 0).unwrap().keep, 1..3);
        let p = plan(&messages, &policy, 2000, 100).expect("应产出计划");
        assert_eq!(p.keep, 2..3, "扣掉固定开销 100 后预算只剩 100 ⇒ 仅留末条");
        assert_eq!(p.summarize, 0..2);
    }

    /// B2 边界：固定开销吃光预算时退化为「保留末条（及配对 ToolUse）」，B-1 两段非空仍成立。
    #[test]
    fn b2_exhausted_budget_degrades_to_one_kept_message() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 10);
        for fixed in [200, 500, usize::MAX] {
            let p = plan(&messages, &policy, 2000, fixed).expect("应退化为保留末条");
            assert_eq!(p.keep, 3..4, "fixed={fixed}");
            assert_eq!(p.summarize, 0..3);
        }
        // 末条含 ToolResult ⇒ 预算耗尽时须一并保留其配对 ToolUse，否则 P1-2 拒掉压缩。
        let tool_tail = vec![
            text_msg(Role::User, 10),
            tool_use_msg(10),
            tool_result_msg(10),
        ];
        let p = plan(&tool_tail, &policy, 2000, usize::MAX).expect("应保留配对");
        assert_eq!(p.keep, 1..3);
        assert_eq!(p.summarize, 0..1);
    }

    /// B2 与 P1-2 叠加：扣减后的切点仍须前推跳过 `ToolResult`，且不破坏 B-1。
    #[test]
    fn b2_fixed_deduction_keeps_p1_2_invariant() {
        let policy = CompactPolicy::default();
        let messages = vec![
            text_msg(Role::User, 10),
            text_msg(Role::Assistant, 50),
            tool_result_msg(50),
            text_msg(Role::User, 50),
        ];
        let p = plan(&messages, &policy, 2000, 100).expect("前推后仍有合法切点");
        assert_eq!(p.keep, 3..4);
        assert!(!contains_tool_result(&messages[p.keep.start]));
    }

    // ==================== P1-2：保留段首条不得含 ToolResult ====================

    /// P1-2 复现：尾扫切点落在含 `ToolResult` 的 User 消息上，不修就推出孤立 `role:"tool"` ⇒ 400。
    #[test]
    fn p1_2_keep_head_never_starts_with_tool_result() {
        let policy = CompactPolicy::default();
        let messages = vec![
            text_msg(Role::User, 10),
            tool_use_msg(100),   // 单条超预算 ⇒ 尾扫在此 break
            tool_result_msg(50), // ⇐ 尾扫给出的切点落在这里（非法）
            text_msg(Role::Assistant, 50),
            text_msg(Role::User, 50),
        ];

        let p = plan(&messages, &policy, 2000, 0).expect("跳过之后有合法切点");

        assert_eq!(p.keep, 3..5, "切点必须推过 tool_result 消息");
        assert_eq!(p.summarize, 0..3);
        assert!(
            !contains_tool_result(&messages[p.keep.start]),
            "保留段首条不得含 ToolResult（其 ToolUse 已被摘要掉）"
        );
        // B-1 的两条不变量仍成立
        assert!(p.keep.start >= 1, "摘要段非空");
        assert!(p.keep.start < messages.len(), "保留段非空");
    }

    /// P1-2 边界：末条自己就是 tool_result ⇒ 无合法切点 ⇒ `None`（不压缩优于压出非法会话）。
    #[test]
    fn p1_2_returns_none_when_no_legal_cut_point_exists() {
        let policy = CompactPolicy::default();
        let messages = vec![
            text_msg(Role::User, 10),
            tool_use_msg(1000),  // 超预算 ⇒ 尾扫只能留下末条
            tool_result_msg(10), // 末条自己就是 tool_result（无合法切点）
        ];

        assert!(
            plan(&messages, &policy, 2000, 0).is_none(),
            "唯一的保留段候选以 ToolResult 开头 ⇒ 必须返回 None（不压缩）"
        );
    }

    /// P1-2 不误伤：**不含** `ToolResult` 的普通会话切点不动（尾扫结果原样保留）。
    #[test]
    fn p1_2_does_not_move_boundary_without_tool_results() {
        let policy = CompactPolicy::default();
        let messages = conversation(5, 100);
        let p = plan(&messages, &policy, 2000, 0).expect("应产出计划");
        assert_eq!(p.keep, 3..5, "无 ToolResult 时切点与尾扫一致");
    }

    /// `execute()` 拒绝畸形 plan（手搓的越界 / 空区间）—— 第二道 B-1 闸。
    #[tokio::test]
    async fn execute_rejects_degenerate_plans() {
        let policy = CompactPolicy::default();
        let messages = conversation(2, 10);
        let model = MockModel::new("m");
        model.push_text("摘要");

        // 保留段为空
        let empty_keep = CompactPlan {
            summarize: 0..2,
            keep: 2..2,
            len: 2,
        };
        assert!(matches!(
            execute(&messages, &empty_keep, &model, &policy, 0, None).await,
            Err(CompactError::Summarize(_))
        ));

        // 区间越界（`len` 对齐但区间超出 —— `debug_assert` 之外的第二道闸）
        let out_of_range = CompactPlan {
            summarize: 0..5,
            keep: 1..2,
            len: 2,
        };
        assert!(matches!(
            execute(&messages, &out_of_range, &model, &policy, 0, None).await,
            Err(CompactError::Summarize(_))
        ));
    }

    // ==================== P1-1：plan/messages 对齐必须是显式校验 ====================

    /// P1-1（一）：`plan.len != messages.len()` ⇒ `Err`，release 下也生效。
    #[tokio::test]
    async fn p1_1_execute_rejects_stale_plan_len() {
        let policy = CompactPolicy::default();
        let messages = conversation(5, 10);
        let model = MockModel::new("m");
        model.push_text("摘要");

        let stale = CompactPlan {
            summarize: 0..1,
            keep: 1..3,
            len: 3, // 与 messages.len() = 5 不符 ⇒ 尾部 2 条会被静默丢弃
        };

        let err = execute(&messages, &stale, &model, &policy, 0, None)
            .await
            .expect_err("plan.len 错配必须返回 Err（release 下同样生效）");
        let reason = err.to_string();
        assert!(
            reason.contains("3") && reason.contains('5'),
            "错误须可读：{reason}"
        );
    }

    /// P1-1（二）：区间**有缝**或**覆盖不全** ⇒ `Err`（两种都会静默丢中间/尾部消息）。
    #[tokio::test]
    async fn p1_1_execute_rejects_gap_and_partial_coverage() {
        let policy = CompactPolicy::default();
        let messages = conversation(5, 10);
        let model = MockModel::new("m");
        model.push_text("摘要");

        // 有缝：summarize.end(1) != keep.start(2) ⇒ messages[1] 被静默丢弃
        let gap = CompactPlan {
            summarize: 0..1,
            keep: 2..5,
            len: 5,
        };
        // 覆盖不全（尾部）：keep.end(4) != len(5) ⇒ messages[4] 被静默丢弃
        let partial = CompactPlan {
            summarize: 0..1,
            keep: 1..4,
            len: 5,
        };
        // 覆盖不全（头部）：summarize.start(1) != 0 ⇒ messages[0] 被静默丢弃
        let not_from_zero = CompactPlan {
            summarize: 1..2,
            keep: 2..5,
            len: 5,
        };

        for (name, p) in [
            ("gap", gap),
            ("partial", partial),
            ("not_from_zero", not_from_zero),
        ] {
            assert!(
                matches!(
                    execute(&messages, &p, &model, &policy, 0, None).await,
                    Err(CompactError::Summarize(_))
                ),
                "{name} 畸形 plan 必须被拒绝：{p:?}"
            );
        }
    }

    /// P1-1 不误伤：合法的手搓 plan（无缝覆盖 `0..len`）照常执行。
    #[tokio::test]
    async fn p1_1_execute_still_accepts_a_well_formed_hand_built_plan() {
        let policy = CompactPolicy::default();
        let messages = conversation(5, 10);
        let model = MockModel::new("m");
        model.push_text("摘要");

        let well_formed = CompactPlan {
            summarize: 0..2,
            keep: 2..5,
            len: 5,
        };
        let out = execute(&messages, &well_formed, &model, &policy, 0, None)
            .await
            .expect("无缝覆盖 0..len 的 plan 必须被接受");
        assert_eq!(out.summarized, 2);
        assert_eq!(out.kept, 3);
    }

    // ==================== execute()：快乐路径 ====================

    /// B3（修正版）的承重不变量：模型只输出思考、无正文时压缩必须降级成功。
    #[tokio::test]
    async fn reasoning_only_response_falls_back_to_thinking() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let p = plan(&messages, &policy, 3000, 0).expect("应产出计划");

        let model = MockModel::new("m");
        model.push_thinking_only("思考里其实有摘要内容");

        let out = execute(&messages, &p, &model, &policy, 0, None)
            .await
            .expect("只输出思考时必须降级成功，而不是失败");

        // 降级后的摘要**含思考内容**。
        assert!(
            text_of(&out.messages[0]).contains("思考里其实有摘要内容"),
            "摘要应降级为思考内容：{:?}",
            text_of(&out.messages[0])
        );
        assert_eq!(out.summarized, 1);
    }

    /// 反面：既无正文、又无思考 ⇒ 仍然失败（降级不得破坏 B-2 的语义）。
    #[tokio::test]
    async fn empty_response_without_thinking_still_fails() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let p = plan(&messages, &policy, 3000, 0).expect("应产出计划");

        let model = MockModel::new("m");
        // tool call 响应：**无 `Text` 块、也无 thinking** ⇒ 真失败。
        model.push_tool_call("noop", serde_json::json!({}));

        let err = execute(&messages, &p, &model, &policy, 0, None)
            .await
            .expect_err("既无正文又无思考时必须失败");
        assert!(
            err.to_string().contains("没有返回任何文本"),
            "错误信息应说明「没有文本」，实际：{err}"
        );
    }

    /// B1 的承重不变量：压缩事件的 token 口径必须与真实占用同口径（含写死的固定开销）。
    #[tokio::test]
    async fn estimated_tokens_include_fixed_prompt_overhead() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let p = plan(&messages, &policy, 3000, 0).expect("应产出计划");

        let model = MockModel::new("m");
        model.push_text("简短摘要");

        const FIXED: usize = 10_260;
        let out = execute(&messages, &p, &model, &policy, FIXED, None)
            .await
            .unwrap();

        // 口径自洽：**两个数都含固定开销** ⇒ 差值不受它影响。
        let zero = {
            let m2 = MockModel::new("m");
            m2.push_text("简短摘要");
            execute(&messages, &p, &m2, &policy, 0, None).await.unwrap()
        };
        assert_eq!(
            out.estimated_tokens_before - zero.estimated_tokens_before,
            FIXED,
            "before 必须比「不计固定开销」时多出固定开销"
        );
        assert_eq!(
            out.estimated_tokens_after - zero.estimated_tokens_after,
            FIXED,
            "after 必须比「不计固定开销」时多出固定开销"
        );
        // 「压完还剩多少」= after **已含**固定开销 ⇒ 不再低估。
        assert!(
            out.estimated_tokens_after >= FIXED,
            "after 应至少等于固定开销（真实占用含它）：{}",
            out.estimated_tokens_after
        );
    }

    /// 快乐路径：`after < before`、摘要恰好 1 条、保留段与输入切片逐字相同。
    #[tokio::test]
    async fn happy_path_summarizes_head_and_keeps_tail_verbatim() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let p = plan(&messages, &policy, 3000, 0).expect("应产出计划");
        assert_eq!(p.summarize, 0..1);
        assert_eq!(p.keep, 1..4);

        let model = MockModel::new("m");
        model.push_text("简短摘要");

        let out = execute(&messages, &p, &model, &policy, 0, None)
            .await
            .unwrap();

        assert_eq!(out.summarized, 1);
        assert_eq!(out.kept, 3);
        assert!(
            out.estimated_tokens_after < out.estimated_tokens_before,
            "压缩后必须更小：{} → {}",
            out.estimated_tokens_before,
            out.estimated_tokens_after
        );
        assert_eq!(summary_count(&out.messages), 1, "摘要恰好 1 条");
        assert_eq!(out.messages.len(), 4, "3 条保留 + 1 条摘要");
        // 保留段逐字相同（截取口径：kept[0] 是 Assistant ⇒ 摘要独立成条，不改写保留段）
        for (i, m) in out.messages[1..].iter().enumerate() {
            assert_eq!(m, &messages[1 + i], "保留段必须逐字等于输入的对应切片");
        }
        assert!(text_of(&out.messages[0]).contains("简短摘要"));
    }

    /// `CompactOutcome.usage` 上报摘要模型的真实 usage（在消费 `response.message` 之前取出）。
    #[tokio::test]
    async fn outcome_carries_summary_usage() {
        struct UsageModel(Usage);

        #[async_trait::async_trait]
        impl Model for UsageModel {
            fn model_id(&self) -> &str {
                "usage"
            }
            async fn complete(
                &self,
                _request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: "摘要".into(),
                        }],
                    },
                    usage: self.0.clone(),
                    finish_reason: FinishReason::Stop,
                })
            }
        }

        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let p = plan(&messages, &policy, 3000, 0).unwrap();
        let usage = Usage {
            input_tokens: 42,
            output_tokens: 7,
            reasoning_tokens: Some(3),
            ..Default::default()
        };
        let model = UsageModel(usage.clone());

        let out = execute(&messages, &p, &model, &policy, 0, None)
            .await
            .unwrap();
        assert_eq!(out.usage, usage, "outcome 必须带回摘要调用的 usage");
    }

    // ==================== B-2：空摘要 ====================

    /// 模型回 tool call（响应里没有 `Text` 块）⇒ `Err`，不得是 `Ok("")`。
    #[tokio::test]
    async fn b2_tool_call_only_response_is_err() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let p = plan(&messages, &policy, 3000, 0).unwrap();

        let model = MockModel::new("m");
        model.push_tool_call("bash", serde_json::json!({"command": "ls"}));

        let err = execute(&messages, &p, &model, &policy, 0, None)
            .await
            .expect_err("无文本的响应必须是 Err，否则会写出空摘要静默丢历史");
        assert!(matches!(err, CompactError::Summarize(_)), "实际 = {err:?}");
    }

    /// 全空白文本同样算失败（trim 后为空）。
    #[tokio::test]
    async fn b2_whitespace_only_response_is_err() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let p = plan(&messages, &policy, 3000, 0).unwrap();

        let model = MockModel::new("m");
        model.push_text("  \n\t  ");

        assert!(matches!(
            execute(&messages, &p, &model, &policy, 0, None).await,
            Err(CompactError::Summarize(_))
        ));
    }

    // ==================== B-3：失败即全无副作用 ====================

    /// 模型报错 ⇒ `Err`：输入消息表逐字未变，错误响应之后的响应也没被多消费。
    #[tokio::test]
    async fn b3_model_error_leaves_everything_untouched() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let before = messages.clone();
        let p = plan(&messages, &policy, 3000, 0).unwrap();

        let model = MockModel::new("m");
        model.push_error("provider 挂了");
        model.push_text("later");

        let err = execute(&messages, &p, &model, &policy, 0, None)
            .await
            .expect_err("模型报错必须冒泡成 Err");
        match err {
            CompactError::Summarize(reason) => {
                assert!(reason.contains("provider 挂了"), "原因应可读：{reason:?}")
            }
            other => panic!("expected Summarize, got {other:?}"),
        }

        assert_eq!(messages, before, "失败时输入消息表必须逐字未变");

        // execute 只消费了那一条错误响应 —— 队列里剩下的响应仍在。
        let mut sink = ThinkingFallbackSink::default();
        let resp = model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect("失败后队列里应还剩下一条响应（execute 不得多消费）");
        assert_eq!(text_of(&resp.message), "later");
    }

    // ==================== R7：交替由构造保证 ====================

    /// R7（kept[0] 是 User）：摘要**并入**它，不新增任何消息。
    #[tokio::test]
    async fn r7_summary_merges_into_user_kept_head() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100); // [U, A, U, A]
        let p = CompactPlan {
            summarize: 0..2,
            keep: 2..4, // kept[0] = messages[2] = User
            len: 4,
        };

        let model = MockModel::new("m");
        model.push_text("摘要正文");

        let out = execute(&messages, &p, &model, &policy, 0, None)
            .await
            .unwrap();

        assert_eq!(out.messages.len(), 2, "并入而非单插一条");
        assert_eq!(out.messages[0].role, Role::User);
        let head = text_of(&out.messages[0]);
        assert!(head.contains(SUMMARY_OPEN), "摘要应在首条里：{head:?}");
        assert!(head.contains("摘要正文"));
        assert!(
            head.contains(&"a".repeat(400)),
            "原消息文本必须逐字保留（摘要只是前缀）"
        );
        // 首条仍等于原消息（角色不变），且其后的保留段逐字相同。
        assert_eq!(out.messages[0].role, messages[2].role);
        assert_eq!(out.messages[1], messages[3]);

        assert_alternates(&out.messages);
        assert_no_synthetic_assistant(&out.messages, &messages);
    }

    /// R7（kept[0] 是 Assistant）：摘要作为**独立 User 消息**插在最前，交替自然成立。
    #[tokio::test]
    async fn r7_summary_is_separate_when_kept_head_is_assistant() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100); // [U, A, U, A]
        let p = CompactPlan {
            summarize: 0..1,
            keep: 1..4, // kept[0] = messages[1] = Assistant
            len: 4,
        };

        let model = MockModel::new("m");
        model.push_text("摘要正文");

        let out = execute(&messages, &p, &model, &policy, 0, None)
            .await
            .unwrap();

        assert_eq!(out.messages.len(), 4, "3 条保留 + 1 条独立摘要");
        assert_eq!(out.messages[0].role, Role::User);
        assert!(text_of(&out.messages[0]).contains(SUMMARY_OPEN));
        assert!(text_of(&out.messages[0]).contains("摘要正文"));
        // 保留段逐字未变
        for (i, m) in out.messages[1..].iter().enumerate() {
            assert_eq!(m, &messages[1 + i]);
        }

        assert_alternates(&out.messages);
        // 变异自检：加回合成 ack（Assistant）⇒ 这里变红（且交替也被破坏）
        assert_no_synthetic_assistant(&out.messages, &messages);
    }

    /// 摘要消息的角色必须是 `Role::User`（ADR-0017 决策 12：角色不变）。
    #[tokio::test]
    async fn summary_message_keeps_user_role() {
        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let p = plan(&messages, &policy, 3000, 0).unwrap();
        let model = MockModel::new("m");
        model.push_text("摘要");

        let out = execute(&messages, &p, &model, &policy, 0, None)
            .await
            .unwrap();
        assert_eq!(out.messages[0].role, Role::User);
        assert!(
            !out.messages.iter().any(|m| m.role == Role::System),
            "不得把摘要改成 System"
        );
    }

    /// 首块不是 `Text`（工具结果消息）时，摘要以**新 `Text` 块**前置，原有块逐字保留。
    #[tokio::test]
    async fn merge_prepends_block_when_head_has_no_text() {
        let tool_result = Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: ys_core::ToolCallId("tc-1".into()),
                content: "命令输出".into(),
                is_error: false,
            }],
        };
        let merged =
            merge_summary_into(&tool_result, "[上下文摘要]\n摘要\n[/上下文摘要]");

        assert_eq!(merged.role, Role::User);
        assert_eq!(merged.content.len(), 2, "原块保留 + 摘要块前置");
        assert!(matches!(&merged.content[0], ContentBlock::Text { text } if text.contains("摘要")));
        assert_eq!(&merged.content[1], &tool_result.content[0], "原块逐字保留");
    }

    /// 摘要请求形状（B4）：`system` 逐字复用活对话 system、末尾追加 user 指令、`tools` 为空、`max_tokens` 不设。
    #[tokio::test]
    async fn summary_request_reuses_live_prefix_with_trailing_instruction() {
        use std::sync::Mutex;

        struct RecordingModel {
            last: Mutex<Option<ModelRequest>>,
        }

        #[async_trait::async_trait]
        impl Model for RecordingModel {
            fn model_id(&self) -> &str {
                "recording"
            }
            async fn complete(
                &self,
                request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                *self.last.lock().unwrap() = Some(request);
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: "摘要".into(),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                })
            }
        }

        let policy = CompactPolicy::default();
        let messages = conversation(4, 100);
        let p = plan(&messages, &policy, 3000, 0).unwrap();
        let model = RecordingModel {
            last: Mutex::new(None),
        };

        const LIVE_SYSTEM: &str = "活对话的 system prompt";
        execute(&messages, &p, &model, &policy, 0, Some(LIVE_SYSTEM))
            .await
            .unwrap();

        let req = model
            .last
            .lock()
            .unwrap()
            .take()
            .expect("应已调用一次 model");
        assert!(
            req.tools.is_empty(),
            "摘要调用不带工具表（⇒ 不可能回 tool call）"
        );
        assert_eq!(
            req.system.as_deref(),
            Some(LIVE_SYSTEM),
            "system 必须是**活对话的**（与主调用逐字相同 ⇒ 前缀不断 ⇒ 命中 cache）"
        );
        // 摘要指令作**末尾 user 消息**（不是 system）。
        let last = req.messages.last().expect("应有消息");
        assert_eq!(last.role, Role::User, "摘要指令必须是 user 消息");
        assert!(
            text_of(last).contains("## 目标"),
            "末尾 user 消息应含摘要指令（七节骨架）：{:?}",
            text_of(last)
        );
        // 待摘要段是主调用消息的真前缀 ⇒ 逐字不变 ⇒ 命中 cache；摘要请求 = 该段 + 末尾一条指令。
        assert_eq!(
            req.messages.len(),
            p.summarize.len() + 1,
            "摘要请求的消息 = 待摘要段 + 末尾一条指令"
        );
        assert_eq!(
            &req.messages[..p.summarize.len()],
            &messages[p.summarize.clone()],
            "待摘要段必须逐字等于主调用的对应切片（否则前缀断裂 ⇒ cache 不命中）"
        );
        assert_eq!(
            req.max_tokens, None,
            "max_tokens 刻意不设（摘要交由 provider 上限，不被截断）"
        );
        assert_eq!(req.temperature, None, "temperature 刻意不设");
    }
}
