//! 回合级工具输出总量闸门：回合内工具结果估算 token 超预算时降级更早的结果（头部截断 + 续读指针）。

use ys_core::{ContentBlock, Message};

/// 降级后保留的头部行数。
pub const ELIDE_HEAD_LINES: usize = 40;
/// 降级后保留的头部字节数。
pub const ELIDE_HEAD_BYTES: usize = 2 * 1024;
/// 降级标记（幂等哨兵）：已含本标记的内容不再二次降级。
pub const ELIDED_MARKER: &str = "[earlier tool result elided";

/// 一段消息里所有 `ToolResult` 块的估算 token 之和（正文与工具调用参数不计）。
pub fn tool_result_tokens(messages: &[Message]) -> usize {
    messages.iter().map(message_tool_result_tokens).sum()
}

/// 单条消息里 `ToolResult` 块的估算 token 之和。
fn message_tool_result_tokens(message: &Message) -> usize {
    message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::ToolResult { content, .. } => crate::token::estimate_text_tokens(content),
            // 图片有意不计入：`elide_message` 缩短不了 `Image` 块，计入会让超支源为图片时计划永远降不下来。
            _ => 0,
        })
        .sum()
}

/// 该内容是否需要降级：非空、未含降级标记、且超过头部预算。
pub fn needs_elision(content: &str) -> bool {
    if content.is_empty() || content.contains(ELIDED_MARKER) {
        return false;
    }
    let lines: Vec<&str> = content.split('\n').collect();
    ys_tool::head_lines(&lines, ELIDE_HEAD_LINES, ELIDE_HEAD_BYTES)
        .hit
        .is_some()
}

/// 固定指针文案（便于断言）：报出被丢弃的 KiB 数，并给一句可执行的下一步。
fn elision_notice(dropped_bytes: usize) -> String {
    let kib = dropped_bytes.div_ceil(1024);
    format!(
        "[earlier tool result elided to keep this turn's output bounded (~{kib} KiB dropped). \
         Re-run the tool with a narrower scope (pattern/path/context, or read a line range) if \
         you need the full result]"
    )
}

/// 把一条消息里需要降级的 `ToolResult` 块降为「头部 + 指针 notice」；保留块类型与 `tool_call_id`。
pub fn elide_message(msg: &Message) -> Option<Message> {
    let mut changed = false;
    let content = msg
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if needs_elision(content) => {
                changed = true;
                let lines: Vec<&str> = content.split('\n').collect();
                let head = ys_tool::head_lines(&lines, ELIDE_HEAD_LINES, ELIDE_HEAD_BYTES);
                let dropped = content.len().saturating_sub(head.content.len());
                let mut new_content = head.content;
                ys_tool::append_notices(&mut new_content, &[elision_notice(dropped)]);
                ContentBlock::ToolResult {
                    tool_call_id: tool_call_id.clone(),
                    content: new_content,
                    is_error: *is_error,
                }
            }
            other => other.clone(),
        })
        .collect();
    if changed {
        Some(Message {
            role: msg.role.clone(),
            content,
        })
    } else {
        None
    }
}

/// 计划本回合要降级的消息下标：从最旧到最新逐个降级直到不超预算，区间内最新一条永不降级。
pub fn plan_elisions(messages: &[Message], turn_start: usize, budget: usize) -> Vec<usize> {
    if budget == 0 || turn_start >= messages.len() {
        return Vec::new();
    }
    let last = messages.len() - 1;
    let mut total = tool_result_tokens(&messages[turn_start..]);
    if total <= budget {
        return Vec::new();
    }

    // 按降级后的残量逐步判定，保证能压到预算内就压到预算内。
    let mut plan: Vec<usize> = Vec::new();
    for (idx, msg) in messages.iter().enumerate().skip(turn_start) {
        if idx == last || total <= budget {
            break;
        }
        // 只维护残量，不深拷整条历史：`total` 恒等于降级后前缀与未降级后缀的总和。
        if let Some(elided) = elide_message(msg) {
            total = total - message_tool_result_tokens(msg) + message_tool_result_tokens(&elided);
            plan.push(idx);
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use ys_core::Role;

    fn big_lines(n: usize) -> String {
        (0..n)
            .map(|i| format!("line {i:04} ................................................"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn tool_result_msg(id: &str, content: String) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: ys_core::ToolCallId(id.to_string()),
                content,
                is_error: false,
            }],
        }
    }

    fn plain_msg(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    fn result_content(msg: &Message) -> &str {
        msg.content
            .iter()
            .find_map(|b| match b {
                ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .unwrap()
    }

    fn image_block(path: &str) -> ContentBlock {
        ContentBlock::Image {
            path: path.to_string(),
            detail: Some(ys_core::ImageDetail::High),
        }
    }

    /// 带 `media` 折叠后的形态：一条消息 = `ToolResult` + N 个 `Image`。
    fn tool_result_msg_with_images(id: &str, content: String, images: usize) -> Message {
        let mut msg = tool_result_msg(id, content);
        for i in 0..images {
            msg.content.push(image_block(&format!("/tmp/img-{i}.png")));
        }
        msg
    }

    /// N15 / 边界：`needs_elision` 只在「非空 + 未降级 + 超头部预算」时为真。
    #[test]
    fn needs_elision_boundaries() {
        assert!(!needs_elision(""), "空内容无需降级");
        assert!(!needs_elision("short\ncontent"), "预算内的小内容无需降级");
        assert!(
            needs_elision(&big_lines(200)),
            "行数/字节超限应判定需要降级"
        );
        // 已降级（含哨兵）的内容不再降级 —— 幂等的关键。
        let once = elide_message(&tool_result_msg("c1", big_lines(200))).unwrap();
        assert!(!needs_elision(result_content(&once)));
    }

    /// N10（算法内核）：超预算只降更早的结果、保留最新，且不改消息条数。
    #[test]
    fn plan_elisions_elides_oldest_keeps_newest() {
        let msgs = vec![
            plain_msg("hello"),                    // 0：非工具结果
            tool_result_msg("c1", big_lines(200)), // 1：旧的大结果
            tool_result_msg("c2", big_lines(200)), // 2：最新的大结果
        ];
        let total = tool_result_tokens(&msgs[1..]);
        let budget = total / 2; // 只用降级一条即可压到预算内
        let plan = plan_elisions(&msgs, 1, budget);

        assert_eq!(
            plan,
            vec![1],
            "应降最旧的 1，且最新 2 永不降级；plan = {plan:?}"
        );
        assert!(!plan.contains(&2), "最新一条永不降级");
        assert!(!plan.contains(&0), "区间外 / 非工具结果不降级");

        // 实际降级后：条数不变、最新一条逐字原样、旧的一条含指针标记且变小。
        let mut applied = msgs.clone();
        for &i in &plan {
            applied[i] = elide_message(&applied[i]).unwrap();
        }
        assert_eq!(applied.len(), msgs.len(), "降级不得增删消息");
        assert_eq!(
            result_content(&applied[2]),
            result_content(&msgs[2]),
            "最新逐字原样"
        );
        assert!(
            result_content(&applied[1]).contains(ELIDED_MARKER),
            "旧结果应含指针标记"
        );
        assert!(
            result_content(&applied[1]).len() < result_content(&msgs[1]).len(),
            "旧结果应真的变小"
        );
        // 降级后要么压进预算，要么只剩最新未降级。
        let after = tool_result_tokens(&applied[1..]);
        assert!(
            after <= budget || plan.len() == 1,
            "after = {after}, budget = {budget}"
        );
    }

    /// 当轮的大批量结果只保住一轮：最新一条恒受保护，下一轮再追加就轮不到它。
    #[test]
    fn plan_elisions_protects_only_the_newest_message() {
        let msgs = vec![
            plain_msg("hello"),                    // 0：非工具结果
            tool_result_msg("c1", big_lines(200)), // 1：第一轮的大批量
            tool_result_msg("c2", big_lines(200)), // 2：第二轮
        ];
        // 取总量的 1/4 ⇒ 即使只剩一条未降级也仍超预算，排除「本来就没超」的假绿。
        let budget = tool_result_tokens(&msgs[1..]) / 4;

        // 第一轮刚结束时：区间里只有刚追加的那条，它是最新 ⇒ 受保护，一条都不降。
        let after_first = plan_elisions(&msgs[..2], 1, budget);
        assert!(
            after_first.is_empty(),
            "当轮结果恒受最新保护，即便超预算也不降：{after_first:?}"
        );

        // 第二轮结束：第一轮那条已不再是最新 ⇒ 被降级。
        let after_second = plan_elisions(&msgs, 1, budget);
        assert_eq!(
            after_second,
            vec![1],
            "上一轮的大批量此时才被削成头部 + 指针：{after_second:?}"
        );
    }

    /// N15 / 边界：`budget == 0`（闸门关闭）或未超预算 ⇒ 计划为空（会话逐字节不变）。
    #[test]
    fn plan_elisions_empty_when_disabled_or_within_budget() {
        let msgs = vec![
            plain_msg("hi"),
            tool_result_msg("c1", big_lines(200)),
            tool_result_msg("c2", big_lines(200)),
        ];
        assert!(plan_elisions(&msgs, 1, 0).is_empty(), "budget=0 必须空");
        let total = tool_result_tokens(&msgs[1..]);
        assert!(
            plan_elisions(&msgs, 1, total).is_empty(),
            "刚好等于预算 ⇒ 不降级"
        );
        assert!(
            plan_elisions(&msgs, 1, total + 1000).is_empty(),
            "预算内 ⇒ 不降级"
        );
    }

    /// N15：`elide_message` 保留 `tool_call_id` 与块类型，对非工具结果 / 已降级内容返回 `None`。
    #[test]
    fn elide_message_preserves_identity_and_is_idempotent() {
        let original = tool_result_msg("call-42", big_lines(200));
        let elided = elide_message(&original).expect("大结果应可降级");

        assert_eq!(elided.content.len(), 1, "块个数不变");
        match &elided.content[0] {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } => {
                assert_eq!(tool_call_id.0, "call-42", "tool_call_id 必须不变");
                assert!(!*is_error, "is_error 原样保留");
                assert!(content.contains(ELIDED_MARKER), "应含指针标记");
            }
            other => panic!("块类型被改写：{other:?}"),
        }

        // 幂等：对已降级消息再调用 ⇒ 返回 None（内容不再变）。
        assert!(elide_message(&elided).is_none(), "已降级内容不得二次降级");

        // 不误伤：非工具结果消息返回 None。
        assert!(elide_message(&plain_msg("just text")).is_none());
        // 小工具结果（预算内）返回 None。
        assert!(elide_message(&tool_result_msg("c", "tiny".into())).is_none());
    }

    // T16t：图片不计入回合预算（反向用例）—— 图片既然降不掉，就不能进入闸门的分子。

    /// T16t-1：加图前后 `tool_result_tokens` 相等（只算 `ToolResult` 文本）。
    #[test]
    fn tool_result_tokens_ignores_image_blocks() {
        let text = "https://example.com/a.png".to_string();
        let without_images = vec![tool_result_msg("c1", text.clone())];
        let with_images = vec![tool_result_msg_with_images("c1", text, 3)];

        assert!(
            crate::token::estimate_tokens(&with_images[0]) > 0,
            "前置：图片确实被 token 估算器看见"
        );
        assert_eq!(
            tool_result_tokens(&with_images),
            tool_result_tokens(&without_images),
            "回合预算只看 ToolResult 文本：加 3 张图不得改变分子"
        );
    }

    /// T16t-2：只有 `Image` 块、文本为空的`ToolResult` ⇒ `tool_result_tokens == 0`。
    #[test]
    fn tool_result_tokens_zero_for_empty_text_with_images() {
        let msgs = vec![tool_result_msg_with_images("c1", String::new(), 2)];
        assert_eq!(
            tool_result_tokens(&msgs),
            0,
            "文本为空、只有图片 ⇒ 回合预算分子为 0"
        );
    }

    /// T16t-3：超支完全由图片体积造成 ⇒ `plan_elisions` 返回空（否则每回合空转）。
    #[test]
    fn plan_elisions_empty_when_overage_is_caused_only_by_images() {
        let text = big_lines(200);
        let msgs = vec![
            plain_msg("hello"),
            tool_result_msg_with_images("c1", text.clone(), 25),
            tool_result_msg_with_images("c2", text.clone(), 25),
        ];
        // 预算按剥掉图片的同一批文本算，不依赖被测函数的图片口径（否则变异会在前置处先红）。
        let text_only = [
            msgs[0].clone(),
            tool_result_msg("c1", text.clone()),
            tool_result_msg("c2", text),
        ];
        let budget = tool_result_tokens(&text_only[1..]);
        assert!(
            tool_result_tokens(&text_only[1..]) <= budget,
            "前置：文本部分本就在预算内（超支完全来自图片）"
        );
        assert_eq!(
            plan_elisions(&msgs, 1, budget),
            Vec::<usize>::new(),
            "图片降不掉 ⇒ 不得计划降级（否则每回合空转）"
        );
    }

    /// U2：旧实现（深拷整条历史的参考版），仅用于等价对拍。
    fn plan_elisions_reference(
        messages: &[Message],
        turn_start: usize,
        budget: usize,
    ) -> Vec<usize> {
        if budget == 0 || turn_start >= messages.len() {
            return Vec::new();
        }
        let last = messages.len() - 1;
        if tool_result_tokens(&messages[turn_start..]) <= budget {
            return Vec::new();
        }

        let mut sim: Vec<Message> = messages.to_vec();
        let mut plan: Vec<usize> = Vec::new();
        for idx in turn_start..messages.len() {
            if idx == last || tool_result_tokens(&sim[turn_start..]) <= budget {
                break;
            }
            if let Some(elided) = elide_message(&sim[idx]) {
                sim[idx] = elided;
                plan.push(idx);
            }
        }
        plan
    }

    /// 一条消息里多个 `ToolResult` 块（大 + 小 + 已降级）。
    fn multi_result_msg(id: &str, big: usize) -> Message {
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_call_id: ys_core::ToolCallId(format!("{id}-a")),
                    content: big_lines(big),
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    tool_call_id: ys_core::ToolCallId(format!("{id}-b")),
                    content: "tiny".to_string(),
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    tool_call_id: ys_core::ToolCallId(format!("{id}-c")),
                    content: format!("{ELIDED_MARKER} ~1 KiB dropped]"),
                    is_error: false,
                },
            ],
        }
    }

    fn big() -> String {
        big_lines(200)
    }

    /// `S` + n 条大工具结果的标准夹具。
    fn plain_then_big(n: usize) -> Vec<Message> {
        let mut msgs = vec![plain_msg("s")];
        for i in 1..=n {
            msgs.push(tool_result_msg(&format!("c{i}"), big()));
        }
        msgs
    }

    /// U2 / M4 夹具（一）：早退、单条消息、turn_start 不在 0、多条连降。
    fn m4_fixtures_head(pair: &dyn Fn(usize) -> usize) -> Vec<(Vec<Message>, usize, usize)> {
        vec![
            // 1：空 turn（区间内无非工具结果）
            (vec![plain_msg("hi"), plain_msg("bye")], 1, 10),
            // 2：只有一条消息（最新恒受保护）
            (vec![tool_result_msg("c1", big())], 0, 1),
            // 3：两轮大批量，预算为总量一半
            (plain_then_big(2), 1, pair(2) / 2),
            // 4：turn_start 不在 0，且区间内只有一条
            (
                vec![
                    tool_result_msg("c0", big()),
                    plain_msg("x"),
                    tool_result_msg("c1", big()),
                ],
                2,
                1,
            ),
            // 5：四条大批量 + 预算只容一条 ⇒ 需连降三条
            (plain_then_big(4), 1, pair(1)),
            // 6：budget 恰等于总量（早退）
            (plain_then_big(2), 1, pair(2)),
        ]
    }

    /// U2 / M4 夹具（二）：幂等、多块、图片、残量边界（变异杀手）。
    fn m4_fixtures_tail(
        pair: &dyn Fn(usize) -> usize,
        elided: usize,
        tiny: usize,
    ) -> Vec<(Vec<Message>, usize, usize)> {
        vec![
            // 7：budget 略小于总量
            (plain_then_big(2), 1, pair(2) - 1),
            // 8：已含标记（幂等）+ 未降级混排
            (
                vec![
                    plain_msg("s"),
                    tool_result_msg("c1", format!("{ELIDED_MARKER} ~2 KiB dropped]")),
                    tool_result_msg("c2", big()),
                    tool_result_msg("c3", big()),
                ],
                1,
                1,
            ),
            // 9：单条消息内多个 ToolResult 块（大 + 小 + 已降级）
            (
                vec![
                    plain_msg("s"),
                    multi_result_msg("m1", 200),
                    multi_result_msg("m2", 200),
                ],
                1,
                1,
            ),
            // 10：区间内含非工具结果与图片块（图片不计入预算）
            (
                vec![
                    plain_msg("s"),
                    tool_result_msg_with_images("c1", big(), 5),
                    plain_msg("mid"),
                    tool_result_msg_with_images("c2", big(), 5),
                ],
                1,
                1,
            ),
            // 11：残量必须真的变小（否则会多/少降一条）；最新一条是小结果
            (
                {
                    let mut msgs = plain_then_big(3);
                    msgs.push(tool_result_msg("c4", "tiny".to_string()));
                    msgs
                },
                1,
                pair(3) - pair(1),
            ),
            // 12：降一条后残量恰等于 budget（`<=` 必须立即停）
            (
                {
                    let mut msgs = plain_then_big(2);
                    msgs.push(tool_result_msg("c3", "tiny".to_string()));
                    msgs
                },
                1,
                pair(1) + elided + tiny,
            ),
            // 13：turn_start 之前已有大结果；初值若多算区间外历史 ⇒ 会多降一条。
            (
                {
                    let mut msgs = vec![tool_result_msg("c0", big())];
                    msgs.extend(plain_then_big(3).into_iter().skip(1));
                    msgs.push(tool_result_msg("c4", "tiny".to_string()));
                    msgs
                },
                1,
                2 * pair(1) + 2 * elided + tiny,
            ),
        ]
    }

    /// U2 / M4：增量残量与参考实现在 12 组夹具上逐位相同。
    #[test]
    fn plan_elisions_matches_reference() {
        let pair = |n: usize| tool_result_tokens(&vec![tool_result_msg("p", big()); n]);
        let elided = message_tool_result_tokens(
            &elide_message(&tool_result_msg("e", big())).expect("大结果应可降级"),
        );
        let tiny = message_tool_result_tokens(&tool_result_msg("t", "tiny".to_string()));
        let mut fixtures = m4_fixtures_head(&pair);
        fixtures.extend(m4_fixtures_tail(&pair, elided, tiny));

        for (i, (msgs, start, budget)) in fixtures.iter().enumerate() {
            assert_eq!(
                plan_elisions(msgs, *start, *budget),
                plan_elisions_reference(msgs, *start, *budget),
                "夹具 {} 与参考实现不一致（start={start}, budget={budget}）",
                i + 1
            );
        }
    }

    /// U2 / M4b：三条早退一律返回空计划。
    #[test]
    fn plan_elisions_early_returns_are_empty() {
        let msgs = vec![
            plain_msg("s"),
            tool_result_msg("c1", big()),
            tool_result_msg("c2", big()),
        ];
        assert!(plan_elisions(&msgs, 1, 0).is_empty(), "budget == 0");
        assert!(plan_elisions(&msgs, 3, 1).is_empty(), "turn_start == len");
        assert!(
            plan_elisions(&msgs, 99, 1).is_empty(),
            "turn_start 远超 len"
        );
        let total = tool_result_tokens(&msgs[1..]);
        assert!(plan_elisions(&msgs, 1, total).is_empty(), "恰好等于预算");
        assert!(plan_elisions(&msgs, 1, total + 1).is_empty(), "预算内");
    }

    /// U2：`plan_elisions` 不得改动输入（不就地降级、不写入标记）。
    #[test]
    fn plan_elisions_does_not_mutate_input() {
        let msgs = vec![
            plain_msg("s"),
            tool_result_msg("c1", big()),
            tool_result_msg("c2", big()),
        ];
        let before = msgs.clone();
        let plan = plan_elisions(&msgs, 1, 1);
        assert!(!plan.is_empty(), "前置：确有降级计划");
        assert_eq!(msgs, before, "输入消息必须逐字节不变");
        assert!(
            !result_content(&msgs[1]).contains(ELIDED_MARKER),
            "计划阶段不得就地写入降级标记"
        );
    }
}
