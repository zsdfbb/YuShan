//! 结构化的对话记录：保留结构化参数，而非预先拍成 `String`。

use serde_json::Value;
use ys_core::{ContentBlock, Message, Role, StopReason, ToolCallId};

use std::collections::HashMap;

/// 对话区的一「条」记录；一条不一定等于一**行**（assistant 文本会 wrap 成多行，滚动按视觉行数算）。
#[derive(Clone, Debug, PartialEq)]
pub enum TranscriptLine {
    User(String),
    Assistant(String),
    /// 模型思考（默认隐藏，`/thinking on` 后以暗色斜体渲染）。
    Thinking(String),
    Tool {
        id: ToolCallId,
        name: String,
        /// 参数摘要（由 [`summarize_tool_args`] 从结构化参数抽取）。
        summary: String,
        /// 工具结果：`None` = 还没回来。
        result: Option<String>,
        /// 失败时 `false`（渲染 ✗；失败才显示结果首行）。
        success: bool,
    },
    Summary {
        rounds: u32,
        stop: StopReason,
        elapsed_secs: f32,
    },
    Error(String),
    System(String),
}

/// 摘要里优先取用的 key —— 依次尝试，取**第一个存在的字符串值**（这是 coding agent 的产品知识，故放在本 crate）。
const SUMMARY_KEYS: [&str; 7] = [
    "path",
    "file_path",
    "command",
    "pattern",
    "query",
    "url",
    // 派发工具的「给用户看」标签（ADR-0022 决策 11）—— 排在最后，只有前面都没有时才取它。
    "description",
];

/// 摘要的最大字符数（**字符**不是字节）：这只是**上界护栏**，不是显示宽度（显示宽度由渲染时可用宽度决定）。
const SUMMARY_MAX_CHARS: usize = 240;

/// 从工具参数里抽一行摘要：依次尝试 [`SUMMARY_KEYS`]、递归第一个字符串值、紧凑 JSON；空白压成单空格，按**字符边界**截断到 [`SUMMARY_MAX_CHARS`]。
pub fn summarize_tool_args(_name: &str, args: &Value) -> String {
    for key in SUMMARY_KEYS {
        if let Some(Value::String(s)) = args.get(key) {
            return truncate_chars(&normalize_ws(s), SUMMARY_MAX_CHARS);
        }
    }
    if let Some(s) = first_string(args) {
        return truncate_chars(&normalize_ws(&s), SUMMARY_MAX_CHARS);
    }
    truncate_chars(&args.to_string(), SUMMARY_MAX_CHARS)
}

/// 把连续的空白字符（空格 / 换行 / 制表符…）压成单个空格。
fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            in_ws = true;
            continue;
        }
        if in_ws && !out.is_empty() {
            out.push(' ');
        }
        in_ws = false;
        out.push(ch);
    }
    out
}

/// 把持久化的会话历史（[`Message`] 的**复合**块）转成 transcript 行 —— `/resume` 回放专用，**镜像** [`App::apply_event`] 的输出形状，但有三处**已知分叉**（live 拿得到 `is_turning` / 提交原文 / 流式合并窗口，回放拿不到），故两处**有意差异**：`Role::User` 且无非空 Text ⇒ 不产出行；`ToolUse` 无配对 `ToolResult` ⇒ `success = false`。
pub fn replay_lines(messages: &[Message]) -> Vec<TranscriptLine> {
    let mut lines: Vec<TranscriptLine> = Vec::new();
    // `ToolCallId` → `lines` 下标（重复 id 由后出现者覆盖，镜像 `apply_event`）。
    let mut tool_index: HashMap<ToolCallId, usize> = HashMap::new();

    // 第一遍：产出行。`Tool` 行先按「无配对」落位（`success = false`、`result = None`）。
    for message in messages {
        match message.role {
            Role::Assistant => {
                // 一条 assistant 消息 → 一条 `Assistant` 行；`Image` 块与 `crate::app::message_text` **同源**渲染（回放与 live 必须画成同一行）。
                let text: String = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.clone()),
                        ContentBlock::Image { path, detail } => {
                            Some(crate::app::image_marker(path, *detail))
                        }
                        // 非 `Text`/`Image`/`ToolUse` 的变体**有意忽略**；`ContentBlock` 是 `#[non_exhaustive]`，**加变体时必须同步本函数与 `crate::app::message_text`**（漏了就静默不渲染，无编译期兜底）。
                        _ => None,
                    })
                    .collect::<Vec<String>>()
                    .join("\n");
                if !text.is_empty() {
                    lines.push(TranscriptLine::Assistant(text));
                }
            }
            Role::User => {
                // 复用 `apply_event` 的取文本规则（只取 Text 块、按换行拼接），保证两路径同源。
                let text = crate::app::message_text(message);
                if !text.trim().is_empty() {
                    lines.push(TranscriptLine::User(text));
                }
            }
            // `Harness`：harness 注入的输入（用户没说过），与实时路径共用 `harness_line`。
            Role::Harness => {
                lines.push(crate::app::harness_line(message));
                // 跳过后面的 `ToolUse` 扫描：`Harness` 消息只装文本（与 `Role::System` 同形）。
                continue;
            }
            // `Role::System`（系统提示等）不属 transcript，不产出行。
            Role::System => continue,
        }
        // `ToolUse` 两角色都处理；其余变体同样**有意忽略**（白名单见上方 `filter_map` 的注释）。
        for block in &message.content {
            if let ContentBlock::ToolUse {
                id,
                name,
                arguments,
            } = block
            {
                let idx = lines.len();
                lines.push(TranscriptLine::Tool {
                    id: id.clone(),
                    name: name.clone(),
                    summary: summarize_tool_args(name, arguments),
                    result: None,
                    success: false,
                });
                tool_index.insert(id.clone(), idx);
            }
        }
    }

    // 第二遍：按 `ToolCallId` 回填结果（覆盖第一遍的「无配对」默认值）。
    for message in messages {
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } = block
                && let Some(&idx) = tool_index.get(tool_call_id)
                && let Some(TranscriptLine::Tool {
                    result, success, ..
                }) = lines.get_mut(idx)
            {
                *result = Some(content.clone());
                *success = !*is_error;
            }
        }
    }

    lines
}

/// 深度优先找第一个字符串值（对象按 key 序、数组按序 —— 都是确定的）。
fn first_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => map.values().find_map(first_string),
        Value::Array(items) => items.iter().find_map(first_string),
        _ => None,
    }
}

/// 按 **char 边界**截断（超长补 `…`）；**绝不允许** `&s[..n]` 这种字节切片，多字节字符中间会 panic。
fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    // 留一位给省略号，保证总长恰好是 max_chars
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_summarize_prefers_known_keys_in_order() {
        // path 优先于 command（顺序即优先级）
        let args = json!({ "command": "rm -rf /", "path": "src/x.rs" });
        assert_eq!(summarize_tool_args("edit", &args), "src/x.rs");
        assert_eq!(
            summarize_tool_args("read", &json!({"file_path": "a/b.md"})),
            "a/b.md"
        );
        assert_eq!(
            summarize_tool_args("bash", &json!({"command": "ls -la"})),
            "ls -la"
        );
        assert_eq!(
            summarize_tool_args("grep", &json!({"pattern": "fn main"})),
            "fn main"
        );
    }

    #[test]
    fn test_summarize_falls_back_to_first_string() {
        // 没有已知 key：取第一个字符串值（不确定 key 名也能给点上下文）
        let args = json!({ "cmd": "ls", "flag": true });
        assert_eq!(summarize_tool_args("bash", &args), "ls");
    }

    #[test]
    fn test_summarize_falls_back_to_compact_json() {
        // 没有任何字符串：退回紧凑 JSON
        let args = json!({ "n": 3, "deep": { "flag": true } });
        let s = summarize_tool_args("weird", &args);
        assert!(s.contains("\"n\":3"), "got {s}");
    }

    #[test]
    fn test_summarize_empty_object() {
        assert_eq!(summarize_tool_args("noop", &json!({})), "{}");
    }

    /// 摘要只是**上界护栏**：极长参数被截到 [`SUMMARY_MAX_CHARS`]，仍是 char 边界。
    #[test]
    fn test_summarize_truncates_long_ascii_at_char_boundary() {
        let long = "a".repeat(SUMMARY_MAX_CHARS * 3);
        let s = summarize_tool_args("read", &json!({ "path": long }));
        assert_eq!(s.chars().count(), SUMMARY_MAX_CHARS);
        assert!(s.ends_with('…'));
    }

    /// 回归：超长 CJK 摘要**不得 panic**（按 char，不按字节）。
    #[test]
    fn test_summarize_truncates_long_cjk_without_panic() {
        let long = "中文路径很长的目录/文件.rs".repeat(60);
        let s = summarize_tool_args("read", &json!({ "path": long }));
        assert_eq!(s.chars().count(), SUMMARY_MAX_CHARS);
        assert!(s.ends_with('…'));
        // 截断后的内容必须仍是合法 UTF-8 前缀（能走到这里就没 panic）
        assert!(s.starts_with("中文路径"));
    }

    /// 护栏**不是**显示宽度：常见的多词 `bash` 命令必须原样保留（不截到 40）。
    #[test]
    fn test_summarize_keeps_realistic_commands_intact() {
        let cmd = "cargo test -p ys-coding-agent --test e2e_skills -- --ignored --nocapture";
        assert!(cmd.chars().count() > 40, "前提：长于旧的硬上限");
        assert_eq!(
            summarize_tool_args("bash", &json!({ "command": cmd })),
            cmd,
            "常见命令不得被截断"
        );
    }

    /// 参数里的换行 / 制表符压成单个空格 —— 工具行不得因参数而占多行。
    #[test]
    fn test_summarize_normalizes_whitespace() {
        assert_eq!(
            summarize_tool_args("bash", &json!({ "command": "a\n\nb\t\tc" })),
            "a b c"
        );
        assert_eq!(
            summarize_tool_args("bash", &json!({ "command": "  ls  -la  " })),
            "ls -la"
        );
    }

    /// 45 个汉字（每字 3 字节 = 135 字节）：旧的按字节截断必然 panic。
    #[test]
    fn test_truncate_boundary_exactly_one_over() {
        let s = "汉".repeat(SUMMARY_MAX_CHARS + 1);
        let out = truncate_chars(&s, SUMMARY_MAX_CHARS);
        assert_eq!(out.chars().count(), SUMMARY_MAX_CHARS);
        assert_eq!(
            out.chars().filter(|c| *c == '汉').count(),
            SUMMARY_MAX_CHARS - 1
        );
    }

    #[test]
    fn test_truncate_short_string_untouched() {
        assert_eq!(truncate_chars("短", SUMMARY_MAX_CHARS), "短");
        assert_eq!(truncate_chars("", SUMMARY_MAX_CHARS), "");
    }

    // ---- 回放（`/resume`）：N9 / N10 ----

    use crate::app::{App, user_message};
    use crate::view::CodingView;
    use ys_core::{ToolCall, ToolResult};
    use ys_event::AgentEvent;
    use ys_protocol::{Envelope, Source};

    fn assistant_msg(blocks: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::Assistant,
            content: blocks,
        }
    }

    fn user_msg(blocks: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::User,
            content: blocks,
        }
    }

    fn tool_use(id: &str, name: &str, args: serde_json::Value) -> ContentBlock {
        ContentBlock::ToolUse {
            id: ToolCallId(id.into()),
            name: name.into(),
            arguments: args,
        }
    }

    fn tool_result(id: &str, content: &str, is_error: bool) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_call_id: ToolCallId(id.into()),
            content: content.into(),
            is_error,
        }
    }

    /// 包一条 agent 事件成 `Envelope`（live 路径喂给 `App::apply_event`）。
    fn env(event: AgentEvent) -> Envelope {
        Envelope::new(Source::agent(), 1, event)
    }

    /// **N9 边界 ①**：`User` 消息只含 `ToolResult`（无 Text）时**不得**渲染成空用户行。
    #[test]
    fn n9_tool_result_only_user_message_makes_no_empty_user_line() {
        let msgs = vec![
            assistant_msg(vec![
                ContentBlock::Text {
                    text: "看下文件".into(),
                },
                tool_use("c1", "read", json!({"path": "src/x.rs"})),
            ]),
            user_msg(vec![tool_result("c1", "file body", false)]),
        ];
        let lines = replay_lines(&msgs);

        assert!(
            !lines
                .iter()
                .any(|l| matches!(l, TranscriptLine::User(s) if s.trim().is_empty())),
            "纯 ToolResult 的 User 消息不得渲染成空用户行：{lines:?}"
        );
        assert_eq!(lines.len(), 2, "只有 Assistant + Tool 两行：{lines:?}");
        assert!(matches!(&lines[0], TranscriptLine::Assistant(s) if s == "看下文件"));
    }

    /// **N9 边界 ②**：`ToolUse` 无配对 `ToolResult`（被中断的会话）**不得**显示为成功。
    #[test]
    fn n9_unpaired_tool_use_is_not_rendered_as_success() {
        let msgs = vec![assistant_msg(vec![tool_use(
            "c9",
            "bash",
            json!({"command": "ls"}),
        )])];
        let lines = replay_lines(&msgs);

        match &lines[0] {
            TranscriptLine::Tool {
                id,
                name,
                summary,
                result,
                success,
            } => {
                assert_eq!(id, &ToolCallId("c9".into()));
                assert_eq!(name, "bash");
                assert_eq!(summary, "ls");
                assert!(result.is_none(), "无配对 ⇒ 无结果");
                assert!(!*success, "悬空工具不得显示为成功（I11）：{lines:?}");
            }
            other => panic!("expected Tool, got {other:?}"),
        }
    }

    /// 有配对且 `is_error = true` ⇒ `success = false`、`result = Some(内容)`。
    #[test]
    fn n9_paired_tool_result_sets_success_and_result() {
        let msgs = vec![
            assistant_msg(vec![tool_use("c1", "read", json!({"path": "src/x.rs"}))]),
            user_msg(vec![tool_result("c1", "boom", true)]),
        ];
        let lines = replay_lines(&msgs);

        match &lines[0] {
            TranscriptLine::Tool {
                summary,
                result,
                success,
                ..
            } => {
                assert_eq!(summary, "src/x.rs");
                assert_eq!(result.as_deref(), Some("boom"));
                assert!(!*success, "is_error=true ⇒ 失败");
            }
            other => panic!("expected Tool, got {other:?}"),
        }
    }

    /// **N10 跨路径逐行等价**：同一逻辑会话，live 走 `apply_event`、离线走 `replay_lines`，两者输出必须**逐行相等**。
    #[test]
    fn n10_replay_matches_live_apply_event_line_for_line() {
        let user = user_message("hello");
        let args = json!({"path": "src/x.rs"});
        let assistant = assistant_msg(vec![
            ContentBlock::Text { text: "hi".into() },
            tool_use("c1", "read", args.clone()),
        ]);
        let results = user_msg(vec![tool_result("c1", "body", false)]);

        // live 路径。
        let mut a = App::new(CodingView::for_test());
        a.begin_local_turn("hello".into()); // 本地回显 User("hello") + 登记一条待抑制回声
        let env = |event| Envelope::new(Source::agent(), 1, event);
        a.apply_event(env(AgentEvent::UserMessage {
            message: user.clone(),
        })); // 回声：被抑制，不重复画
        a.apply_event(env(AgentEvent::ModelTextDelta { text: "hi".into() }));
        a.apply_event(env(AgentEvent::ToolCall {
            call: ToolCall {
                id: ToolCallId("c1".into()),
                name: "read".into(),
                arguments: args,
            },
        }));
        a.apply_event(env(AgentEvent::ToolResult {
            id: ToolCallId("c1".into()),
            result: ToolResult::text("body", false),
        }));

        let replay = replay_lines(&[user, assistant, results]);
        assert_eq!(
            replay, a.transcript,
            "回放必须与 live 逐行相等：\nreplay={replay:?}\nlive={:?}",
            a.transcript
        );
    }

    /// **P2-3**：钉住 `replay_lines` 的**已处理块集合**（当前 = `Text` + `ToolUse`）；块集合一变即红。
    #[test]
    fn p2_3_only_text_and_tool_use_produce_lines() {
        let msgs = vec![
            assistant_msg(vec![
                ContentBlock::Text {
                    text: "看下".into(),
                },
                tool_use("c1", "read", json!({"path": "a"})),
            ]),
            user_msg(vec![
                ContentBlock::Text {
                    text: "继续".into(),
                },
                // `ToolResult` 不单独产行 —— 只用于回填配对的 `Tool` 行。
                tool_result("c1", "body", false),
            ]),
        ];
        let kinds: Vec<&str> = replay_lines(&msgs)
            .iter()
            .map(|l| match l {
                TranscriptLine::User(_) => "user",
                TranscriptLine::Assistant(_) => "assistant",
                TranscriptLine::Tool { .. } => "tool",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            ["assistant", "tool", "user"],
            "块集合变化须同步本用例（并更新 replay_lines 的白名单注释）"
        );
    }

    /// **U4 白名单**：`replay_lines` 已处理的块集合 —— `Image` 尚未渲染 ⇒ 本用例**预期红**，实现 `[image: …]` 后转绿。
    #[test]
    fn u4_replay_lines_must_render_image_block() {
        // assistant 路径：`replay_lines` 里按 `Text` 取块的 `filter_map`（`_ => None` 是静默丢弃点）。
        let assistant = assistant_msg(vec![
            ContentBlock::Text {
                text: "看图".into(),
            },
            image("/tmp/a.png"),
        ]);
        // user 路径：经 `crate::app::message_text`（另一处白名单，见 `app.rs` 的 U4 用例）。
        let user = user_msg(vec![image("/tmp/b.png")]);

        let lines = replay_lines(&[assistant, user]);
        let all = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");

        assert!(
            all.contains("/tmp/a.png"),
            "assistant 消息里的 Image 块回放后消失了 —— 加变体后必须更新 replay_lines 的块白名单。实际：{lines:?}"
        );
        assert!(
            all.contains("/tmp/b.png"),
            "user 消息里的 Image 块回放后消失了 —— 与 crate::app::message_text 同批更新。实际：{lines:?}"
        );
    }

    fn image(path: &str) -> ContentBlock {
        ContentBlock::Image {
            path: path.into(),
            detail: None,
        }
    }

    fn image_with_detail(path: &str, detail: ys_core::ImageDetail) -> ContentBlock {
        ContentBlock::Image {
            path: path.into(),
            detail: Some(detail),
        }
    }

    /// **U9**：`Image` 在回放的**两条独立路径**上都渲染成图片标记（assistant 侧 `filter_map`、user 侧 [`crate::app::message_text`]），且钉住整行形状与两种档位形态。
    #[test]
    fn u9_replay_renders_image_on_both_paths_with_and_without_detail() {
        let assistant = assistant_msg(vec![
            ContentBlock::Text {
                text: "看图".into(),
            },
            image_with_detail("/tmp/a.png", ys_core::ImageDetail::High),
        ]);
        let user = user_msg(vec![image("/tmp/b.png")]);

        let lines = replay_lines(&[assistant, user]);
        assert_eq!(
            lines,
            vec![
                TranscriptLine::Assistant("看图\n[image: /tmp/a.png (high)]".into()),
                TranscriptLine::User("[image: /tmp/b.png]".into()),
            ],
            "两条路径用同一套图片标记：只显示路径与档位，绝无字节"
        );
    }

    /// **U9**：回放与 live 对含 `Image` 的会话**逐行相等**（user 侧同源于 [`crate::app::message_text`]）。
    #[test]
    fn u9_replay_user_image_matches_local_echo_text() {
        let msg = user_msg(vec![image_with_detail(
            "/tmp/c.png",
            ys_core::ImageDetail::Original,
        )]);
        let echoed = crate::app::message_text(&msg);
        assert_eq!(
            replay_lines(std::slice::from_ref(&msg)),
            vec![TranscriptLine::User(echoed)],
            "回放的 User 行与本地回显同源"
        );
    }

    /// 一行里的可读文本（**仅测试用**）；故意写成穷尽 `match`，`TranscriptLine` 加变体时编译失败。
    fn line_text(line: &TranscriptLine) -> String {
        match line {
            TranscriptLine::User(s)
            | TranscriptLine::Assistant(s)
            | TranscriptLine::Thinking(s)
            | TranscriptLine::Error(s)
            | TranscriptLine::System(s) => s.clone(),
            TranscriptLine::Tool {
                name,
                summary,
                result,
                ..
            } => format!("{name} {summary} {}", result.as_deref().unwrap_or("")),
            TranscriptLine::Summary { .. } => String::new(),
        }
    }

    // ---- 回放 ≠ 重演：已知形状分叉（P1-1） ----

    /// **P1-1 分叉 ①**：`is_turning == false` 时到达的 `UserMessage`（回合刚落幕、事件还在信道里排队）：live 画 `System`、回放只能画 `User`。
    #[test]
    fn p1_1_idle_user_message_diverges_system_vs_user() {
        let review = user_message("审查一下上面的改动");
        assert!(
            !App::new(CodingView::for_test()).is_turning,
            "前提：新建 App 不在回合中"
        );

        // live：空闲时到达的 UserMessage ⇒ System 行。
        let mut a = App::new(CodingView::for_test());
        a.apply_event(env(AgentEvent::UserMessage {
            message: review.clone(),
        }));
        assert!(
            matches!(&a.transcript[..], [TranscriptLine::System(s)] if s == "审查一下上面的改动"),
            "live 复核回合应渲染成 System：{:?}",
            a.transcript
        );

        // 回放：同一条消息只有 role=User ⇒ User 行。
        let replay = replay_lines(&[review]);
        assert!(
            matches!(&replay[..], [TranscriptLine::User(s)] if s == "审查一下上面的改动"),
            "回放应渲染成 User：{replay:?}"
        );

        assert_ne!(
            replay, a.transcript,
            "P1-1 分叉 ①：live(System) ≠ replay(User)"
        );
    }

    /// **P1-1 分叉 ②**：`/skill-name` 提交 —— live 回显展开前原文，回放产出改写后的信封（是本仓 agent loop 恒展开 skill 的结果）。
    #[test]
    fn p1_1_skill_invocation_diverges_raw_vs_envelope() {
        let envelope = "<skill name=\"myskill\" location=\"/s/SKILL.md\">正文</skill>";
        let persisted = user_message(envelope);

        // live：空闲提交 —— 本地回显原文，回声（信封）被抑制。
        let mut a = App::new(CodingView::for_test());
        a.begin_local_turn("/myskill".into());
        a.apply_event(env(AgentEvent::UserMessage {
            message: persisted.clone(),
        }));
        assert!(
            matches!(&a.transcript[..], [TranscriptLine::User(s)] if s == "/myskill"),
            "live 应保留展开前原文：{:?}",
            a.transcript
        );

        // 回放：读落盘的信封。
        let replay = replay_lines(&[persisted]);
        assert!(
            matches!(&replay[..], [TranscriptLine::User(s)] if s == envelope),
            "回放应是展开后的信封：{replay:?}"
        );

        assert_ne!(
            replay, a.transcript,
            "P1-1 分叉 ②：live(原文) ≠ replay(信封)"
        );
    }

    /// **P1-1 分叉 ③**（防御性）：相邻两条 assistant 文本消息 live 合并、回放分条；本仓 agent loop 不会产出相邻 assistant 消息 ⇒ 实际不可达。
    #[test]
    fn p1_1_adjacent_assistant_text_diverges_merged_vs_split() {
        // live：两条连续文本增量合并成一条。
        let mut a = App::new(CodingView::for_test());
        a.apply_event(env(AgentEvent::ModelTextDelta { text: "a".into() }));
        a.apply_event(env(AgentEvent::ModelTextDelta { text: "b".into() }));
        assert!(
            matches!(&a.transcript[..], [TranscriptLine::Assistant(s)] if s == "ab"),
            "live 相邻同类应合并：{:?}",
            a.transcript
        );

        // 回放：两条 assistant 消息各起一条。
        let replay = replay_lines(&[
            assistant_msg(vec![ContentBlock::Text { text: "a".into() }]),
            assistant_msg(vec![ContentBlock::Text { text: "b".into() }]),
        ]);
        assert!(
            matches!(
                &replay[..],
                [TranscriptLine::Assistant(x), TranscriptLine::Assistant(y)] if x == "a" && y == "b"
            ),
            "回放按消息边界分条：{replay:?}"
        );

        assert_ne!(
            replay, a.transcript,
            "P1-1 分叉 ③：live(合并) ≠ replay(分条)"
        );
    }

    /// **回放路径：`Role::Harness` 画成一行 `System`，绝不是用户发言**。
    #[test]
    fn replay_harness_message_makes_one_system_line() {
        let lines = replay_lines(&[Message {
            role: Role::Harness,
            content: vec![ContentBlock::Text {
                text: "后台命令完成：git status\nsecond line".into(),
            }],
        }]);

        assert_eq!(lines.len(), 1, "恰好一行：{lines:?}");
        match &lines[0] {
            TranscriptLine::System(s) => assert_eq!(s, "↓ 后台命令完成：git status"),
            other => panic!("应是 System 行，得到 {other:?}"),
        }
        assert!(
            !lines.iter().any(|l| matches!(l, TranscriptLine::User(_))),
            "不得出现用户行：{lines:?}"
        );
    }
}
