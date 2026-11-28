//! 回合边界的记忆索引注入 —— 判据与渲染都是纯函数。
//!
//! # 契约
//!
//! ```
//! 注入 ⟺ 索引非空 ∧ NOT (
//!       历史里存在「哈希 == 当前内容哈希」的标记                       // 稳态
//!    ∨ (历史里有索引块首行 ∧ 最后一个 remember 成功结果在最后一个索引块之后
//!                          ∧ 那条结果之后没有新的用户回合)              // 本会话已回显
//! )
//! ```
//!
//! - **哈希判据（第一支）**：标记带的是块**正文**的 FNV-1a 指纹（`render::index_block` 首行），
//!   所以「历史里这份是不是当前这一份」只由内容决定，不依赖任何进程内状态 ⇒
//!   `/resume` 一个含旧块的会话会重注，`/new` 与压缩吃掉块也会重注（自愈）。
//!   反过来，稳态下同一份块不会被堆出第二份。
//! - **无状态例外（第二支）**：`remember` 写入 ⇒ 内容变 ⇒ 哈希变 ⇒ 纯哈希判据必然重注，
//!   这与「本会话已回显即确认源、不重注」直接冲突。判据按历史**事实**收窄：只要最后一次
//!   `remember` 的工具结果排在最后一个索引块之后，模型手里就已经有那一行的回读，不再注。
//!   例外只看历史 ⇒ 没有需要清零的状态，也就没有「忘了清零」这个失效路径。
//! - **「本会话」= 那条结果之后没有新的用户回合**：`Role::User` 且带非 `ToolResult` 块的
//!   消息才是用户回合（工具结果回喂的消息也是 `Role::User`，不算打断）。用户又开了新话题 ⇒
//!   那段工作已结束，索引可能已被别的会话改过，重注一次最新的事实。
//! - **顺序是判据的一部分**：`remember` 结果排在索引块**之前**说明那时还没回显
//!   （典型是 `/resume` 读了旧会话，或块比结果先到），照旧重注。
//! - **块只认注入消息本身**：`Role::Harness` 的 `Text` 块。`ToolResult` 里的块**永不算** ——
//!   `remember` 被拒时回喂的正文整块带首行（`Full` / `revise 未命中`），把它记成块会让
//!   「压缩吃掉块 ⇒ 重注」那一支永久失效。`Role::Harness` 的落盘形态是对外契约（序列化
//!   字符串 `"Harness"`），`/resume` 原样读回 ⇒ 角色条件不破坏旧会话的重注。
//! - **`is_error` 的结果不算回显**：没执行的工具调用（截断批）与没写成的拒绝都带它，
//!   两种情况下模型手里都没有那一行回读。
//! - **块被摘掉 ⇒ 仍注**：历史里根本没有索引块的首行形态时，那支不成立 —— 否则
//!   写过一次 `remember` 的会话就永远看不到索引。
//! - **`remember` 结果按 `ToolCallId` 识别**，不匹配回显文案（`已记下` / `已用 n/24`）：
//!   文案耦合会在文案改动时静默失效。
//! - **判据不碰 `MemoryStore`**：入参是 `current_hash` + `block`，单测不必建真 store
//!   （不碰文件系统），也让判据的输入面就是它真正读的那两样东西。
//! - **字节稳定**：[`injection_text`] 恒等于同一个字符串 —— 设计 §1.2 明确「块之外一个字都不加」，
//!   所以没有说明前缀，幂等与逐字节相同都是它的一行性质。
//!
//! 注入消息的角色由调用点决定：用 `Role::Harness`（出站时映射成 user，本地记录与 TUI
//! 都不把它当用户自己敲的话）。

use std::collections::HashSet;

use ys_core::{ContentBlock, Message, Role, ToolCallId};

/// 索引块首行前缀 —— 判据靠它在历史里找「索引块在不在、是哪一份」。
///
/// 只认**行首**（trim 后）的完整首行形态：渲进块的正文已被渲染器中和成 `\<memory_index`，
/// 但它仍**包含**子串 `<memory_index` ⇒ 按子串扫的假阳性会把「正文提到过它」当成真块。
pub(crate) const MEMORY_HEADER: &str = "<memory_index v1 fnv1a:";

/// 定位标记（注入正文必然携带它，供测试与外部断言用）。
#[cfg(test)]
pub(crate) const MEMORY_MARKER: &str = "<memory_index";

/// 回显索引的工具名 —— 它的结果出现即「模型已看见那一行」。
const REMEMBER_TOOL: &str = "remember";

/// 首行标记里 `fnv1a:` 之后的十六进制位数（`render::marker` 固定 8 位）。
const MARKER_HEX_DIGITS: usize = 8;

/// 要不要在回合边界注入记忆索引。
///
/// `current_hash` 是当前索引块**正文**的 FNV-1a（`MemoryStore::index_hash`），
/// `block` 是同一份渲染产物；两者同源，分开传是为了让判据不依赖 store。
/// 空块 ⇒ 恒 `false`（没有可注入的内容）。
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

/// 渲染注入块正文：设计 §1.2 要求**块之外一个字都不加**，故原样返回 `block`。
///
/// 两次调用逐字节相同（只是复制），`<memory_index` 标记随之带入。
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

/// 最后一个**成功**的 `remember` 工具结果所在的消息下标。
///
/// 先按 `ToolUse` 收 `name == "remember"` 的 id，再据 `ToolResult` 的 id 回查 ——
/// 不认回显文案。`is_error` 的结果不算：没执行的调用（截断批）与写不成的拒绝
/// 都没让模型看到那一行。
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

    /// 标记哈希 != 当前（`/resume` 一个含旧块的会话）⇒ 注入。
    ///
    /// 变异靶：判据退回「有标记就不注」⇒ 本用例红（那正是设计要修的 P0 缺陷：
    /// 模型手里是新数据、眼里是旧索引）。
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

    /// **本会话刚写过 `remember`**：旧块在前、工具结果在后 ⇒ 不重注。
    ///
    /// 这是「回显即确认源」那支，也是纯哈希判据必然重注的那一格。
    /// 变异靶：删掉这支（退回纯哈希判据）⇒ 本用例红。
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

    /// `remember` 结果排在索引块**之前** ⇒ 注（顺序是判据的一部分）。
    ///
    /// 变异靶：把下标比较去掉（「只要历史里有 remember 结果就不注」）⇒ 本用例红。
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

    /// 无关工具的 `ToolUse` / `ToolResult` 不算回显。
    ///
    /// 变异靶：按「任意工具结果在块之后」判 ⇒ 本用例红（那时一个 `todo` 调用
    /// 就能永久堵住索引重注）。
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

    /// 正文里**提到** `<memory_index` 的消息不算索引块（中和后仍是子串，不能按子串扫）。
    ///
    /// 变异靶：`message_has_marker` 退回 `text.contains("<memory_index")` ⇒ 本用例红 ——
    /// 误命中会把那次提及当成块，后面的 `remember` 回显就被当成「块后已回显」而不注。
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

    /// `remember` 被拒时回喂的**完整索引块**不算块（`Full` 拒绝）⇒ 仍注。
    ///
    /// 变异靶：`message_has_marker` / `message_hashes` 重新扫 `ToolResult` ⇒ 本用例红
    /// （此时回喂块会被记成「历史里那一份」⇒ `steady` 误成立）。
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

    /// 工具结果里的块永不算块 —— 哪怕结果是成功的。
    ///
    /// 变异靶：同上（只有把 `ToolResult` 当块才会把「块后有成功回显」算出来）。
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

    /// `is_error` 的 `remember` 结果不算回显（截断批没执行）。
    ///
    /// 变异靶：`last_remember_result` 去掉 `is_error` 过滤 ⇒ 本用例红。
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

    /// `/resume` 一个「当时写过 remember」的旧会话 ⇒ 旧块之后的回显不属于本会话，重注。
    ///
    /// 变异靶：去掉「结果之后无新的用户回合」约束 ⇒ 本用例红。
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

    /// 反向钉子：同一回合内的回显不因结果之后还有消息而失效。
    ///
    /// 变异靶：「结果之后有任何消息就算打断」⇒ 本用例红。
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

    /// 非注入角色的正文里贴的块也不算块（角色条件不可省）。
    ///
    /// 变异靶：`is_injection` 恒 `true` ⇒ 本用例红（那时用户贴的旧块成了「最后一个块」，
    /// 其后的成功回显被误当成「本会话已回显」）。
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
