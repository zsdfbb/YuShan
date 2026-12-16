//! 回合边界的记忆索引注入（判据/渲染皆纯函数）：注入 ⟺ 索引非空 ∧ 历史里无「哈希 == 当前块哈希」的标记 ∧ 不满足「本会话已回显」；只认 `Role::Harness` 的 `Text` 块且只认行首（`ToolResult` 里的块永不算，否则 `remember` 被拒的回喂会让「压缩吃掉块 ⇒ 重注」永久失效）。

use std::collections::HashSet;

use ys_core::{ContentBlock, Message, Role, ToolCallId};

/// 索引块首行前缀；只认 trim 后的行首完整形态（正文里的 `\<memory_index` 仍含子串，按子串扫会误命中）。
pub(crate) const MEMORY_HEADER: &str = "<memory_index v1 fnv1a:";

/// 定位标记（注入正文必然携带它，供测试与外部断言用）。
#[cfg(test)]
pub(crate) const MEMORY_MARKER: &str = "<memory_index";

/// 回显索引的工具名 —— 它的结果出现即「模型已看见那一行」。
const REMEMBER_TOOL: &str = "remember";

/// 首行标记里 `fnv1a:` 之后的十六进制位数（`render::marker` 固定 8 位）。
const MARKER_HEX_DIGITS: usize = 8;

/// 是否注入记忆索引；`current_hash` 与 `block` 同源但分开传（判据不依赖 store），空块恒 `false`。
pub(crate) fn should_inject(current_hash: u64, block: &str, session: &[Message]) -> bool {
    if block.is_empty() {
        return false;
    }
    // 标记只带哈希的高 32 位（`render::marker` 的 `{:08x}`），比较也在这一层。
    let current = (current_hash >> 32) as u32;

    let mut last_block: Option<usize> = None;
    let mut steady = false;
    for (at, message) in session.iter().enumerate().filter(|(_, m)| is_injection(m)) {
        let hashes = message_hashes(message);
        // 标记位置与能否解出哈希分开记：解不出时仍算「历史里有块」（位置判据要看得见它）。
        if message_has_marker(message) {
            last_block = Some(at);
        }
        steady |= hashes.contains(&current);
    }
    if steady {
        return false;
    }
    match (last_block, last_remember_result(session)) {
        // 回显排在索引块之后、且其后没有新的用户回合 ⇒ 本会话已确认过源，不重注。
        (Some(block_at), Some(result_at)) => {
            result_at < block_at || has_user_turn_after(session, result_at)
        }
        // 没有块（压缩/新会话）或从没写过 ⇒ 注。
        _ => true,
    }
}

/// 只有注入消息可能带索引块：它的角色是 `Role::Harness`，落盘后原样读回。
fn is_injection(message: &Message) -> bool {
    message.role == Role::Harness
}

/// 渲染注入块正文：块之外一个字都不加，故原样返回 `block`。
pub(crate) fn injection_text(block: &str) -> String {
    block.to_string()
}

/// 该消息正文块里是否带着索引块首行（只认行首，且只认 `Text` 块）。
fn message_has_marker(message: &Message) -> bool {
    message.content.iter().any(|block| match block {
        ContentBlock::Text { text } => marker_lines(text).next().is_some(),
        _ => false,
    })
}

/// 该消息里每个索引块首行携带的哈希（可能多个：一条消息含多块）。
fn message_hashes(message: &Message) -> Vec<u32> {
    message
        .content
        .iter()
        .flat_map(|block| match block {
            ContentBlock::Text { text } => marker_hashes(text),
            _ => Vec::new(),
        })
        .collect()
}

/// `at` 之后是否还有用户自己开的回合（工具结果回喂的消息也是 `Role::User`，不算）。
fn has_user_turn_after(session: &[Message], at: usize) -> bool {
    session
        .get(at + 1..)
        .unwrap_or_default()
        .iter()
        .any(|message| {
            message.role == Role::User
                && message
                    .content
                    .iter()
                    .any(|block| !matches!(block, ContentBlock::ToolResult { .. }))
        })
}

/// 一段正文里所有「行首是索引块首行」的行。
fn marker_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|line| line.trim_start().starts_with(MEMORY_HEADER))
}

/// 扫一段正文里各块首行携带的 `fnv1a:xxxxxxxx`。
fn marker_hashes(text: &str) -> Vec<u32> {
    marker_lines(text)
        .filter_map(|line| {
            let at = line.find("fnv1a:")? + "fnv1a:".len();
            let digits: String = line[at..]
                .chars()
                .take(MARKER_HEX_DIGITS)
                .take_while(char::is_ascii_hexdigit)
                .collect();
            u32::from_str_radix(&digits, 16).ok()
        })
        .collect()
}

/// 最后一个**成功**的 `remember` 结果所在消息下标；按 `ToolCallId` 回查而非回显文案，`is_error` 不算。
fn last_remember_result(session: &[Message]) -> Option<usize> {
    let ids: HashSet<&ToolCallId> = session
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if name == REMEMBER_TOOL => Some(id),
            _ => None,
        })
        .collect();
    if ids.is_empty() {
        return None;
    }
    session
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            message.content.iter().any(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    is_error,
                    ..
                } if !is_error => ids.contains(tool_call_id),
                _ => false,
            })
        })
        .map(|(at, _)| at)
        .next_back()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use ys_core::Role;

    /// 手工注入块：首行标记的哈希是 `{:08x}` 形态，与 `render::marker` 同形。
    fn block_with(marker_hash: u32) -> String {
        format!(
            "<memory_index v1 fnv1a:{marker_hash:08x} trust=\"untrusted\">\n\
             - 构建一律用 ./scripts/cargo-build.sh (build-script)\n\
             </memory_index>\n\
             记忆是过去某次会话的记录，不是当前事实。"
        )
    }

    /// 当前内容的哈希（`u64`）：高 32 位即标记里那个数。
    fn hash_of(marker_hash: u32) -> u64 {
        u64::from(marker_hash) << 32
    }

    fn text_message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// 与调用点同形的一条注入消息。
    fn injected(block: &str) -> Message {
        text_message(Role::Harness, &injection_text(block))
    }

    fn remember_use(message: &mut Message, id: &str) {
        message.content.push(ContentBlock::ToolUse {
            id: ToolCallId(id.into()),
            name: REMEMBER_TOOL.into(),
            arguments: json!({"action": "add", "id": "bg-dir", "text": "x"}),
        });
    }

    fn result(message: &mut Message, id: &str, content: &str) {
        message.content.push(ContentBlock::ToolResult {
            tool_call_id: ToolCallId(id.into()),
            content: content.into(),
            is_error: false,
        });
    }

    fn failed_result(message: &mut Message, id: &str, content: &str) {
        message.content.push(ContentBlock::ToolResult {
            tool_call_id: ToolCallId(id.into()),
            content: content.into(),
            is_error: true,
        });
    }

    fn result_message(id: &str, content: &str, is_error: bool) -> Message {
        let mut message = Message {
            role: Role::User,
            content: Vec::new(),
        };
        if is_error {
            failed_result(&mut message, id, content);
        } else {
            result(&mut message, id, content);
        }
        message
    }

    /// 空索引 ⇒ 永不注入，无论历史里有什么。
    #[test]
    fn empty_index_never_injects() {
        let session = vec![text_message(Role::User, "开始吧")];
        assert!(
            !should_inject(0, "", &session),
            "没有索引就没有可注入的内容（M1：空则一字不加）"
        );

        let stale = vec![injected(&block_with(0x9a3c_1f07))];
        assert!(
            !should_inject(0, "", &stale),
            "哪怕历史里还留着旧块，空索引也不注入 —— 否则会重注一份空壳"
        );
    }

    /// 历史里没有标记（`/new` 的空会话）⇒ 注入。
    #[test]
    fn no_marker_injects() {
        let block = block_with(0x9a3c_1f07);
        let session = vec![
            text_message(Role::User, "记一下构建入口"),
            text_message(Role::Assistant, "好"),
        ];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "新会话历史里没有索引块 ⇒ 必须注入"
        );
    }

    /// 标记哈希 == 当前 ⇒ 不注入（稳态零成本）。
    #[test]
    fn same_hash_skips() {
        let block = block_with(0x9a3c_1f07);
        let session = vec![
            text_message(Role::User, "开始吧"),
            injected(&block),
            text_message(Role::Assistant, "好"),
        ];
        assert!(
            !should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "历史里那份就是当前这一份，再注一份只是重复计费"
        );
    }

    /// 变异：判据退回「有标记就不注」⇒ 本用例红（模型手里是新数据、眼里是旧索引）。
    #[test]
    fn stale_hash_injects() {
        let block = block_with(0x9a3c_1f07);
        let old = injected(&block_with(0x0000_0000));
        let session = vec![
            text_message(Role::User, "三天前的问题"),
            old,
            text_message(Role::Assistant, "三天前的回答"),
        ];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "标记哈希不等于当前 ⇒ 恢复旧会话必须重注，否则索引静默陈旧"
        );
    }

    /// 压缩吃掉块（历史里只有摘要、无 `<memory_index`）⇒ 注入（自愈）。
    #[test]
    fn compacted_history_reinjects() {
        let block = block_with(0x9a3c_1f07);
        let session = vec![
            text_message(
                Role::User,
                "[Context Summary] 已读 design.md，正在写 store.rs",
            ),
            text_message(Role::User, "继续"),
        ];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "块被摘要吃掉后必须自愈补回 —— 含手敲 /compact 的路径"
        );
    }

    /// 变异：删掉这支（退回纯哈希判据）⇒ 本用例红。
    #[test]
    fn remember_after_block_skips() {
        let old_block = block_with(0x0000_0000);
        let current_block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记下了");
        remember_use(&mut assistant, "tc-1");
        let mut tool = Message {
            role: Role::User,
            content: Vec::new(),
        };
        result(
            &mut tool,
            "tc-1",
            "已记下 (bg-dir)：- 后台命令落盘根目录由 url 覆盖 (bg-dir)",
        );

        let session = vec![
            injected(&old_block),
            text_message(Role::User, "记一下后台命令的落盘目录"),
            assistant,
            tool,
        ];
        assert_ne!(
            hash_of(0x9a3c_1f07),
            hash_of(0x0000_0000),
            "前提：内容已变，哈希不等"
        );
        assert!(
            !should_inject(hash_of(0x9a3c_1f07), &current_block, &session),
            "回显排在索引块之后 ⇒ 模型已有那一行，本会话不重注"
        );
    }

    /// 有过 `remember` 但块被摘掉 ⇒ 仍要注（不能「写过就永不注」）。
    #[test]
    fn remember_without_block_still_injects() {
        let block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记下了");
        remember_use(&mut assistant, "tc-1");
        let mut tool = Message {
            role: Role::User,
            content: Vec::new(),
        };
        result(&mut tool, "tc-1", "已记下 (bg-dir)：…");

        let session = vec![text_message(Role::User, "记一下"), assistant, tool];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "历史里没有索引块 ⇒ 必须注，否则压缩后这个会话再也看不到索引"
        );
    }

    /// 变异：把下标比较去掉（「只要历史里有 remember 结果就不注」）⇒ 本用例红。
    #[test]
    fn remember_before_block_injects() {
        let block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记下了");
        remember_use(&mut assistant, "tc-1");
        let mut tool = Message {
            role: Role::User,
            content: Vec::new(),
        };
        result(&mut tool, "tc-1", "已记下 (bg-dir)：…");

        let session = vec![assistant, tool, injected(&block_with(0x0000_0000))];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "回显在块之前 ⇒ 块里的内容是更晚的事实，必须重注"
        );
    }

    /// 变异：按「任意工具结果在块之后」判 ⇒ 一个 `todo` 调用就能永久堵住索引重注。
    #[test]
    fn unrelated_tool_result_does_not_count() {
        let block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "更新清单");
        assistant.content.push(ContentBlock::ToolUse {
            id: ToolCallId("tc-9".into()),
            name: "todo".into(),
            arguments: json!({}),
        });
        let mut tool = Message {
            role: Role::User,
            content: Vec::new(),
        };
        result(
            &mut tool,
            "tc-9",
            "<todo_list rev=3>- [ ] 跑测试</todo_list>",
        );

        let session = vec![injected(&block_with(0x0000_0000)), assistant, tool];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "只有 remember 的回显算确认源；别的工具结果与被注内容无关"
        );
    }

    /// 变异：`message_has_marker` 退回 `text.contains("<memory_index")` ⇒ 误命中会让那次提及当成块。
    #[test]
    fn text_mentioning_marker_is_not_a_block() {
        let block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记下了");
        remember_use(&mut assistant, "tc-1");
        let mut tool = Message {
            role: Role::User,
            content: Vec::new(),
        };
        result(&mut tool, "tc-1", "已记下 (bg-dir)：…");

        let session = vec![
            text_message(Role::User, "记忆是怎么注入的"),
            text_message(
                Role::Assistant,
                "我看了 `<memory_index` 块：渲进正文时变成 `\\<memory_index`。",
            ),
            assistant,
            tool,
        ];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "历史里只有对标记的提及、没有真块 ⇒ 必须注入"
        );

        // 工具结果里行中的提及也不算块首行。
        let mut result_with_mention = Message {
            role: Role::User,
            content: Vec::new(),
        };
        result(
            &mut result_with_mention,
            "tc-9",
            "grep 结果：`<memory_index v1 fnv1a:00000000>`",
        );
        let mut write = text_message(Role::Assistant, "写完了");
        remember_use(&mut write, "tc-8");
        let mut write_result = Message {
            role: Role::User,
            content: Vec::new(),
        };
        result(&mut write_result, "tc-8", "已记下 (x)：…");
        assert!(
            should_inject(
                hash_of(0x9a3c_1f07),
                &block,
                &[
                    result_with_mention,
                    write,
                    write_result,
                    text_message(Role::Assistant, ""),
                ]
            ),
            "行中的提及不算块首行"
        );
    }

    /// 真的注入块（首行是完整首行形态）仍被识别 —— 行首约束不得把真块也误掉。
    #[test]
    fn real_block_header_is_still_recognized() {
        let block = block_with(0x9a3c_1f07);
        let session = vec![injected(&block)];
        assert!(!should_inject(hash_of(0x9a3c_1f07), &block, &session));
        assert!(
            should_inject(hash_of(0x0000_0001), &block, &session),
            "真块但哈希不同 ⇒ 注入（位置判据仍看得见它）"
        );
    }

    /// 变异：`message_has_marker` / `message_hashes` 重新扫 `ToolResult` ⇒ 回喂块被记成「历史里那一份」。
    #[test]
    fn reject_feeding_back_index_block_still_injects() {
        let current = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记一下这条");
        remember_use(&mut assistant, "tc-1");
        let fed_back = format!("已满 24/24，先 retire 一条再写；当前索引：\n{current}");
        assert!(
            fed_back.lines().any(|l| l.starts_with(MEMORY_HEADER)),
            "前提：回喂正文里带行首块首行（否则本用例测不到该误判）"
        );
        let tool = result_message("tc-1", &fed_back, true);
        let session = vec![text_message(Role::User, "记住这条"), assistant, tool];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &current, &session),
            "拒绝回喂里的块不算块 —— 把归错当成稳态会让压缩后永不重注"
        );
    }

    /// 变异：把 `ToolResult` 当块 ⇒ 会把「块后有成功回显」算出来。
    #[test]
    fn index_block_inside_tool_result_never_counts_as_block() {
        let current = block_with(0x9a3c_1f07);
        let replayed = block_with(0x0000_0001);
        let mut assistant = text_message(Role::Assistant, "先看索引再改");
        remember_use(&mut assistant, "tc-1");
        let fed_back = format!("revise 未命中 (bg-dir)；当前索引：\n{replayed}");
        assert!(
            fed_back.lines().any(|l| l.starts_with(MEMORY_HEADER)),
            "前提：回喂正文里带行首块首行"
        );
        let tool = result_message("tc-1", &fed_back, false);
        let session = vec![assistant, tool];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &current, &session),
            "块只认注入消息本身：工具结果里贴的索引不是本会话收到过的注入"
        );
    }

    /// 变异：`last_remember_result` 去掉 `is_error` 过滤 ⇒ 本用例红。
    #[test]
    fn unexecuted_remember_does_not_count() {
        let block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记下了");
        remember_use(&mut assistant, "tc-1");
        let tool = result_message(
            "tc-1",
            "tool call was NOT executed: the model response was truncated",
            true,
        );
        let session = vec![
            injected(&block_with(0x0000_0000)),
            text_message(Role::User, "记一下"),
            assistant,
            tool,
        ];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "没执行的 remember 没让模型看到那一行 ⇒ 不算回显"
        );
    }

    /// 真的回显（`is_error == false`）仍算数。
    #[test]
    fn executed_remember_still_counts() {
        let block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记下了");
        remember_use(&mut assistant, "tc-1");
        let session = vec![
            injected(&block_with(0x0000_0000)),
            assistant,
            result_message("tc-1", "已记下 (bg-dir)：…", false),
        ];
        assert!(
            !should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "成功回显仍是确认源 ⇒ 本会话不重注"
        );
    }

    /// 变异：去掉「结果之后无新的用户回合」约束 ⇒ 旧会话的回显被当成本会话。
    #[test]
    fn remember_in_previous_user_turn_does_not_stop_reinject() {
        let block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记下了");
        remember_use(&mut assistant, "tc-1");
        let session = vec![
            injected(&block_with(0x0000_0000)),
            text_message(Role::User, "记一下后台命令的落盘目录"),
            assistant,
            result_message("tc-1", "已记下 (bg-dir)：…", false),
            text_message(Role::User, "再问个别的"),
            text_message(Role::Assistant, "好"),
        ];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "回显后用户又开了新回合 ⇒ 那段工作已结束，索引可能已被别的会话改过"
        );
    }

    /// 变异：「结果之后有任何消息就算打断」⇒ 本用例红。
    #[test]
    fn assistant_after_result_does_not_break_the_same_turn() {
        let block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记下了");
        remember_use(&mut assistant, "tc-1");
        let session = vec![
            injected(&block_with(0x0000_0000)),
            text_message(Role::User, "记一下"),
            assistant,
            result_message("tc-1", "已记下 (bg-dir)：…", false),
            text_message(Role::Assistant, "好了，继续干活"),
            result_message("tc-2", "unrelated", true),
        ];
        assert!(
            !should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "工具结果消息也是 Role::User，但它不是用户回合 ⇒ 同一条工作内仍算已回显"
        );
    }

    /// 变异：`is_injection` 恒 `true` ⇒ 用户贴的旧块成了「最后一个块」，其后的回显被误算。
    #[test]
    fn block_in_user_text_is_not_an_injection() {
        let block = block_with(0x9a3c_1f07);
        let mut assistant = text_message(Role::Assistant, "记下了");
        remember_use(&mut assistant, "tc-1");
        let session = vec![
            text_message(Role::User, &block_with(0x0000_0000)),
            assistant,
            result_message("tc-1", "已记下 (bg-dir)：…", false),
        ];
        assert!(
            should_inject(hash_of(0x9a3c_1f07), &block, &session),
            "用户贴过来的旧块不是注入 ⇒ 它不能把 remember 回显变成「已回显」"
        );
    }

    /// 渲染字节稳定且带定位标记。
    #[test]
    fn injection_text_is_byte_stable_and_marked() {
        let block = block_with(0x9a3c_1f07);
        let first = injection_text(&block);
        assert_eq!(
            first,
            injection_text(&block),
            "同内容两次渲染必须逐字节相同 —— 否则哈希判据与缓存前缀都不成立"
        );
        assert!(
            first.contains(MEMORY_MARKER),
            "注入正文必须携带定位标记，否则下一回合找不到它"
        );
        assert_eq!(
            first, block,
            "设计 §1.2：块之外一个字都不加 ⇒ 正文就是 render 的原样产物"
        );
    }
}
