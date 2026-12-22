use serde::{Deserialize, Serialize};
use ys_core::{Message, StopReason, ToolCall, ToolCallId, ToolResult, Usage};

/// 一次模型调用的用途；`#[non_exhaustive]` 使新增变体属加法，不破坏下游穷举匹配。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundPurpose {
    /// 主循环的模型轮。
    Turn,
    /// 自动压缩的摘要模型调用。
    Compaction,
}

/// harness 在**本轮请求**里补进去的那条提醒属于哪一种（[`AgentEvent::AdviceInjected`] 的判别位）；分开记只为事后归因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdviceKind {
    /// 「闷头干活」提醒：连续若干次工具调用而没有正文输出。
    Narration,
    /// A4 批处理提醒：回合内累计工具调用数到阈值，且模型仍在一轮一调用。
    Batch,
    /// A6 轮数软提醒：回合内轮数到阈值。
    SoftRound,
    /// 收卷轮指令：轮数或墙钟预算到点，要求模型停止取数、交最终答复。
    FinalReport,
    /// 重复工具调用提醒：回合内连续同形批达到阈值，该批已跳过、要求换做法或汇报。
    Repeat,
}

/// agent run 期间发出的 runtime 级事件。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentEvent {
    UserMessage {
        message: Message,
    },
    /// **后台子 agent 的结果**注入会话时发出；必须与 [`Self::UserMessage`] 分开，否则 UI 会把用户没说过的话画成用户行。
    DeferredResult {
        /// 产生这条结果的后台派发句柄（`sa1` / `sa2` …）——供 UI 标明来源。
        handle: String,
        message: Message,
    },
    /// 一轮开始：每轮模型调用**之前**发出一次；`round` 从 `1` 起，与 `RunFinished.rounds` 同口径，非终局。
    RoundStarted {
        round: u32,
    },
    /// 一次模型调用消耗的 usage；非终局；`purpose` 为 `Compaction` 时 `round` 记它**正在准备**的下一轮（否则与随后的 `RoundStarted.round` 差一）。
    RoundUsage {
        purpose: RoundPurpose,
        round: u32,
        usage: Usage,
    },
    ModelTextDelta {
        text: String,
    },
    /// 模型思考内容增量（`reasoning_content`），由 `Forwarder` 从 `ModelEvent::ThinkingDelta` 映射而来。
    ModelThinkingDelta {
        text: String,
    },
    /// 本轮的流式增量**全部作废**（provider 中途断流，将重发同一请求）：消费端**必须丢弃**自本轮开始以来收到的所有增量，否则重复渲染。
    ModelStreamDiscarded {
        /// 触发本次作废重发的模型错误文本（适配器给出的原始原因）。
        reason: String,
    },
    ToolCall {
        call: ToolCall,
    },
    ToolResult {
        id: ToolCallId,
        result: ToolResult,
    },
    RunFinished {
        stop_reason: StopReason,
        usage: Usage,
        rounds: u32,
    },
    RunFailed {
        error: String,
    },
    /// 一次自动压缩完成；**只发终局不发开始**（否则中途 `Abort` 会让 transcript 永挂「Compacting…」），字段的 `estimated_` 前缀表示启发式估算而非 provider 真实 usage。
    ContextCompacted {
        /// 压缩前的**估算** token 数（启发式，非 provider 真实 usage）
        estimated_tokens_before: usize,
        /// 压缩后的**估算** token 数
        estimated_tokens_after: usize,
        /// 被摘要掉的消息条数
        summarized: usize,
        /// 原样保留的消息条数
        kept: usize,
    },
    /// 一次压缩失败（session 未被修改）。
    ContextCompactionFailed {
        reason: String,
    },
    /// 模型输出被截断（provider finish_reason = length/max_tokens），非终局；有工具调用时该批**全部不执行**。
    ResponseTruncated {
        /// 被作废、**未执行**的工具调用数（0 = 纯文本被截断）。
        dropped_tool_calls: usize,
    },
    /// harness 往**本轮请求**里注入了一条提醒；提醒**不落 session**，故本事件是提醒存在过的唯一旁路证据（非终局）。
    AdviceInjected {
        kind: AdviceKind,
        /// 注入发生在第几轮，与 `RoundStarted.round` / `RunFinished.rounds` **同口径**（从 `1` 起）。
        round: u32,
        /// 触发时用的阈值，`Option` 表达「这条策略没有阈值」而非「阈值未知」；`SoftRound` / `Batch` 记的是翻倍**前**的值。
        threshold: Option<usize>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(reasoning_tokens: Option<u32>) -> Usage {
        Usage {
            input_tokens: 10,
            output_tokens: 20,
            reasoning_tokens,
            ..Default::default()
        }
    }

    // 逐轮 usage 事件：序列化 / 反序列化 roundtrip 必须稳定（`--json` 逐行打印 `Envelope`，字段名即对外契约）。
    #[test]
    fn test_agent_event_round_usage_serde_roundtrip() {
        for purpose in [RoundPurpose::Turn, RoundPurpose::Compaction] {
            let event = AgentEvent::RoundUsage {
                purpose: purpose.clone(),
                round: 5,
                usage: usage(Some(4)),
            };
            let json = serde_json::to_string(&event).unwrap();
            let back: AgentEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(event, back, "roundtrip 必须稳定：{json}");
        }
    }

    // `purpose` 的对外形态是 snake_case（`"turn"` / `"compaction"`）—— 字段名即对外契约。
    #[test]
    fn test_round_usage_purpose_serializes_as_snake_case() {
        let turn = serde_json::to_value(AgentEvent::RoundUsage {
            purpose: RoundPurpose::Turn,
            round: 1,
            usage: usage(None),
        })
        .unwrap();
        assert_eq!(
            turn.pointer("/RoundUsage/purpose"),
            Some(&serde_json::json!("turn")),
            "purpose 是对外契约，必须是 \"turn\"：{turn}"
        );

        let compaction = serde_json::to_value(AgentEvent::RoundUsage {
            purpose: RoundPurpose::Compaction,
            round: 2,
            usage: usage(None),
        })
        .unwrap();
        assert_eq!(
            compaction.pointer("/RoundUsage/purpose"),
            Some(&serde_json::json!("compaction")),
            "purpose 是对外契约，必须是 \"compaction\"：{compaction}"
        );
    }

    // `reasoning_tokens` 的「未上报」与「真 0」在 JSON 里必须可区分（依赖 `Usage` 的 `skip_serializing_if`）。
    #[test]
    fn test_round_usage_reasoning_tokens_presence_in_json() {
        let with = serde_json::to_value(AgentEvent::RoundUsage {
            purpose: RoundPurpose::Turn,
            round: 1,
            usage: usage(Some(4)),
        })
        .unwrap();
        assert_eq!(
            with.pointer("/RoundUsage/usage/reasoning_tokens"),
            Some(&serde_json::json!(4)),
            "上报了 4 个推理 token ⇒ 必须含该键：{with}"
        );

        let without = serde_json::to_value(AgentEvent::RoundUsage {
            purpose: RoundPurpose::Turn,
            round: 1,
            usage: usage(None),
        })
        .unwrap();
        assert!(
            without
                .pointer("/RoundUsage/usage/reasoning_tokens")
                .is_none(),
            "未上报 ⇒ 不得写出 reasoning_tokens 键：{without}"
        );
    }

    // `RoundUsage` 是**非终局**事件；本用例只钉事件形状，「非终局」契约由 app 侧 `is_terminal` 的集成用例保证。
    #[test]
    fn test_round_usage_event_destructures_as_non_terminal() {
        let event = AgentEvent::RoundUsage {
            purpose: RoundPurpose::Compaction,
            round: 4,
            usage: usage(Some(4)),
        };
        match event {
            AgentEvent::RoundUsage {
                purpose,
                round,
                usage,
            } => {
                assert_eq!(purpose, RoundPurpose::Compaction);
                assert_eq!(round, 4);
                assert_eq!(usage.reasoning_tokens, Some(4));
            }
            other => panic!("期望 RoundUsage，实得 {other:?}"),
        }
    }

    // 无媒体附件的 `ToolResult` 事件必须**不写出** `media` 键（靠 `skip_serializing_if`；golden 基线不含此行，押不住）。
    #[test]
    fn tool_result_event_without_media_has_no_media_key() {
        let event = AgentEvent::ToolResult {
            id: ToolCallId("c1".into()),
            result: ToolResult::text("x", false),
        };
        assert_eq!(
            serde_json::to_string(&event).unwrap(),
            r#"{"ToolResult":{"id":"c1","result":{"content":"x","is_error":false}}}"#
        );
    }

    // `AdviceKind::Repeat` 经 `--json` 输出 ⇒ 字面量是**对外契约**，必须钉死为 `"repeat"`。
    #[test]
    fn advice_kind_repeat_serializes_as_snake_case() {
        let event = AgentEvent::AdviceInjected {
            kind: AdviceKind::Repeat,
            round: 4,
            threshold: Some(3),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            json.pointer("/AdviceInjected/kind"),
            Some(&serde_json::json!("repeat")),
            "kind 必须序列化为 snake_case 的 repeat：{json}"
        );
        let back: AgentEvent = serde_json::from_value(json).unwrap();
        assert_eq!(back, event, "roundtrip 必须稳定");
    }
}
