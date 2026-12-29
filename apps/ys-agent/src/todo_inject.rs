//! 回合边界的清单注入（判据/渲染皆纯函数）：判据 = 清单非空 ∧（`revision` 变 ∨ 历史里已找不到 [`TODO_MARKER`]）；不监听 `ContextCompacted` —— 手敲 `/compact` 也走压缩但只靠「找不到标记就补」自愈。

use ys_core::{ContentBlock, Message};
use ys_tools_todo::{TodoStore, render_block};

/// 注入块的定位标记 —— [`should_inject`] 靠它在会话历史里找「上一份注入还在不在」（取渲染块开标签，误命中需模型原样写出 `<todo_list`）。
pub(crate) const TODO_MARKER: &str = "<todo_list";

/// 要不要注入：`非空 && (revision 变 ∨ 会话里找不到 TODO_MARKER)`；`last_injected_rev` 是本进程上次注入的版本（不跨进程，重启靠「找不到标记就补」兜底）。
pub(crate) fn should_inject(
    store: &TodoStore,
    last_injected_rev: Option<u64>,
    session: &[Message],
) -> bool {
    if store.snapshot().is_empty() {
        return false;
    }
    if last_injected_rev != Some(store.revision()) {
        return true;
    }
    !session.iter().any(contains_marker)
}

/// 渲染注入块正文：一行说明（含 [`TODO_MARKER`]）+ [`render_block`] 原样产物；两次读之间若有写入，最坏旧一版，下一回合 `revision` 不等会再注。
pub(crate) fn injection_text(store: &TodoStore) -> String {
    let items = store.snapshot();
    let block = render_block(&items, store.revision());
    format!(
        "当前计划清单（由 `todo` 工具全量重写；`<todo_list>` 块即最新状态，未完成项优先）：\n{block}"
    )
}

/// 上一回合无可见产出的追问前缀：模型看不到自己「说了什么」，不点名它会以为上一回合正常收场了。
pub(crate) const EMPTY_OUTPUT_PREFIX: &str = "上一回合没有产出任何可见内容（既无正文也无工具调用，可能只输出了思考）。\
     现在直接动手：发一条正文，或发一次工具调用，把清单里未完成的项接着做。";

/// 追问回合的占位输入（TUI 与 `-p` / `--json` 必须同一份判据）：清单变 ⇒ 注入块本身就是输入；未变 ⇒ 短推进句；空 ⇒ 才用 git 兜底文案。`Some(p)` ⇒ 三条分支都以 `p` 开头加空行；`None` ⇒ 逐字节不变。`empty_output` 为真时 [`EMPTY_OUTPUT_PREFIX`] 排在最前。
pub(crate) fn follow_up_text(
    store: &TodoStore,
    last_injected_rev: &mut Option<u64>,
    session: &[Message],
    goal_prefix: Option<&str>,
    empty_output: bool,
) -> String {
    let body = if store.snapshot().is_empty() {
        crate::post_turn::harness_input_text()
    } else if should_inject(store, *last_injected_rev, session) {
        *last_injected_rev = Some(store.revision());
        injection_text(store)
    } else {
        // 清单已在上下文里且版本未变：只给推进句，不重复整块。
        "继续推进清单里的未完成项；全部完成后收尾。".to_string()
    };
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if empty_output {
        parts.push(EMPTY_OUTPUT_PREFIX);
    }
    if let Some(prefix) = goal_prefix {
        parts.push(prefix);
    }
    parts.push(&body);
    parts.join("\n\n")
}

/// 该消息是否已经带着清单：正文块与工具结果块**都算** —— `todo` 回喂的块与 [`injection_text`] 同源，还在历史里就说明模型已看得见这一版。
fn contains_marker(message: &Message) -> bool {
    message.content.iter().any(|block| match block {
        ContentBlock::Text { text } => text.contains(TODO_MARKER),
        ContentBlock::ToolResult { content, .. } => content.contains(TODO_MARKER),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ys_core::Role;
    use ys_tools_todo::{TodoItem, TodoStatus};

    fn item(content: &str, status: TodoStatus) -> TodoItem {
        TodoItem::new(content, status)
    }

    /// 纯内存 store（`open(None)`）—— 不落盘、不碰临时目录。
    fn store_with(items: Vec<TodoItem>) -> std::sync::Arc<TodoStore> {
        let store = TodoStore::open(None);
        store.apply(items).expect("测试用的清单应被接受");
        store
    }

    fn text_message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// 与调用点同形的一条注入消息。
    fn injected(store: &TodoStore) -> Message {
        Message {
            role: Role::Harness,
            content: vec![ContentBlock::Text {
                text: injection_text(store),
            }],
        }
    }

    /// 空清单 ⇒ 永不注入（`revision` 相等与否都不注入）。
    #[test]
    fn empty_plan_never_injects() {
        let store = TodoStore::open(None);

        assert!(
            !should_inject(&store, None, &[]),
            "没有计划就没有可注入的内容"
        );
        assert!(
            !should_inject(&store, Some(store.revision()), &[]),
            "版本号相等且清单为空 ⇒ 不注入"
        );
    }

    /// 非空 + 还没注入过（`last_injected_rev == None`）⇒ 注入。
    #[test]
    fn first_turn_with_plan_injects() {
        let store = store_with(vec![item("写注入判据", TodoStatus::Pending)]);

        assert!(should_inject(&store, None, &[]), "首次见到计划必须注入");
    }

    /// 非空 + `revision` 未变 + 历史里已有标记 ⇒ 不注入（稳态零成本）。
    #[test]
    fn unchanged_revision_with_marker_in_history_skips() {
        let store = store_with(vec![item("写注入判据", TodoStatus::InProgress)]);
        let rev = store.revision();
        let session = vec![
            text_message(Role::User, "开始吧"),
            injected(&store),
            text_message(Role::Assistant, "好的"),
        ];

        assert!(
            !should_inject(&store, Some(rev), &session),
            "历史里那份就是当前版本，再注一份只是重复计费"
        );
    }

    /// 非空 + `revision` 未变 + 历史里**没有**标记（模拟压缩吃掉）⇒ 注入（自愈）。
    #[test]
    fn lost_marker_reinjects() {
        let store = store_with(vec![item("写注入判据", TodoStatus::InProgress)]);
        let rev = store.revision();
        // 压缩后的历史：只剩摘要，注入块被吃掉了。
        let session = vec![
            text_message(Role::User, "开始吧"),
            text_message(Role::Assistant, "已读 design.md，正在写 store.rs"),
        ];

        assert!(
            should_inject(&store, Some(rev), &session),
            "标记丢失即补回 —— 压缩（含手敲 /compact）之后必须自愈"
        );
    }

    /// 非空 + `revision` 变了 ⇒ 注入（即便历史里还有旧标记）。
    #[test]
    fn revision_change_injects_even_if_marker_present() {
        let store = store_with(vec![item("写注入判据", TodoStatus::Pending)]);
        let session = vec![injected(&store)];
        let stale_rev = store.revision();

        store
            .apply(vec![item("写注入判据", TodoStatus::Completed)])
            .expect("全终态 ⇒ 清空");
        assert_ne!(store.revision(), stale_rev, "清空必须推进版本号");

        // 清空后清单为空 ⇒ 判据先被「非空」挡住。
        assert!(
            !should_inject(&store, Some(stale_rev), &session),
            "清空后不再注入"
        );

        // 再写一份新计划（版本号继续变）⇒ 注入。
        store
            .apply(vec![item("写自愈测试", TodoStatus::Pending)])
            .expect("写新计划");
        assert!(
            should_inject(&store, Some(stale_rev), &session),
            "版本号变了 ⇒ 必须注入，哪怕历史里还留着旧那份"
        );
    }

    /// 注入正文的首行携带标记，其后就是 `render_block` 的原样产物；同内容逐字节稳定。
    #[test]
    fn injection_text_first_line_carries_marker() {
        let store = store_with(vec![
            item("读 design.md", TodoStatus::Completed),
            item("写注入判据", TodoStatus::Pending),
        ]);

        let text = injection_text(&store);
        let (first, rest) = text.split_once('\n').expect("至少两行");
        assert!(first.contains(TODO_MARKER), "首行必须带定位标记：{first}");
        assert_eq!(
            rest,
            render_block(&store.snapshot(), store.revision()),
            "正文必须是 render_block 的原样产物"
        );
        assert_eq!(text, injection_text(&store), "同内容两次渲染必须逐字节相同");
    }

    /// 既存用例的默认：上一回合**有**产出（`empty_output = false`）—— 前缀逐字节不变。
    fn next_input(
        store: &TodoStore,
        rev: &mut Option<u64>,
        session: &[Message],
        goal_prefix: Option<&str>,
    ) -> String {
        follow_up_text(store, rev, session, goal_prefix, false)
    }

    /// **清单非空时，追问输入绝不能是 git 文案**：追问由清单推动时 `HEAD` 未变，说「git 历史变了」会让模型去查一个不存在的提交。
    #[test]
    fn follow_up_text_never_mentions_git_when_plan_exists() {
        let store = store_with(vec![item("跑测试", TodoStatus::Pending)]);

        // 第一支：清单变了 ⇒ 注入块。
        let first = next_input(&store, &mut None, &[], None);
        assert!(first.contains(TODO_MARKER), "应注入清单块：{first}");
        assert!(!first.contains("git 历史"), "清单驱动时不得提 git：{first}");

        // 第二支：清单在历史里、版本未变 ⇒ 推进句。
        let mut rev = Some(store.revision());
        let session = vec![injected(&store)];
        let second = next_input(&store, &mut rev, &session, None);
        assert!(
            !second.contains("git 历史") && !second.contains(TODO_MARKER),
            "清单未变时应只给短推进句：{second}"
        );
        assert!(
            second.contains("未完成项"),
            "推进句应点名未完成项：{second}"
        );
    }

    /// 清单为空 ⇒ **确实**是 git 兜底那一支，才允许用 git 文案。
    #[test]
    fn follow_up_text_uses_git_wording_only_without_plan() {
        let store = TodoStore::open(None);
        let text = next_input(&store, &mut None, &[], None);
        assert!(
            text.starts_with("[harness]") && text.contains("git 历史"),
            "无清单时应回到一期的 git 追问句：{text}"
        );
    }

    /// 上一回合无可见产出 ⇒ 追问输入以 [`EMPTY_OUTPUT_PREFIX`] 开头接原本正文；变异：去掉前缀 ⇒ 本用例红。
    #[test]
    fn empty_output_prefix_leads_every_branch() {
        let store = store_with(vec![item("跑测试", TodoStatus::Pending)]);
        let text = follow_up_text(&store, &mut None, &[], None, true);
        assert!(
            text.starts_with(EMPTY_OUTPUT_PREFIX),
            "空产出话术必须打头：{text}"
        );
        assert!(
            text.ends_with(&injection_text(&store)),
            "双话术之后空一行接原样的注入块：{text}"
        );

        // 无管线分支（已无清单）也同样带前缀。
        let empty = TodoStore::open(None);
        let fallback = follow_up_text(&empty, &mut None, &[], None, true);
        assert!(
            fallback.starts_with(EMPTY_OUTPUT_PREFIX),
            "无清单时也得点名空产出：{fallback}"
        );
        assert!(fallback.ends_with(&crate::post_turn::harness_input_text()));
    }

    /// 空产出与目标前缀共存时：空产出话术在前、目标提醒次之、正文在末 —— 顺序不得调。
    #[test]
    fn empty_output_and_goal_prefix_both_lead() {
        const PREFIX: &str = "目标已设：先把目标拆成清单再动手。";
        let store = TodoStore::open(None);
        let text = follow_up_text(&store, &mut None, &[], Some(PREFIX), true);
        assert_eq!(
            text,
            format!(
                "{EMPTY_OUTPUT_PREFIX}\n\n{PREFIX}\n\n{}",
                crate::post_turn::harness_input_text()
            ),
            "顺序：空产出话术 → 目标提醒 → 正文"
        );
    }

    /// `Some(p)` ⇒ **三条分支都**以 `p` 开头、空一行再接正文（清单为空那一支正是「还没拆清单」的时刻，最需要这句）。
    #[test]
    fn goal_prefix_precedes_every_branch() {
        const PREFIX: &str = "目标已设：先把目标拆成清单再动手。";

        // 第一支：清单为空 ⇒ git 兜底文案。
        let empty = TodoStore::open(None);
        let first = next_input(&empty, &mut None, &[], Some(PREFIX));
        assert!(
            first.starts_with(PREFIX),
            "清单为空时 prefix 也必须排在最前：{first}"
        );
        assert_eq!(
            first,
            format!("{PREFIX}\n\n{}", crate::post_turn::harness_input_text()),
            "prefix 之后空一行接未改动的 git 文案：{first}"
        );

        // 第二支：清单变了 ⇒ 注入块。
        let store = store_with(vec![item("跑测试", TodoStatus::Pending)]);
        let second = next_input(&store, &mut None, &[], Some(PREFIX));
        assert!(
            second.starts_with(PREFIX),
            "注入块本身是输入，prefix 仍要排在最前：{second}"
        );
        assert_eq!(
            second,
            format!("{PREFIX}\n\n{}", injection_text(&store)),
            "prefix 之后空一行接原样的注入块：{second}"
        );

        // 第三支：清单未变且在历史里 ⇒ 短推进句。
        let mut rev = Some(store.revision());
        let session = vec![injected(&store)];
        let third = next_input(&store, &mut rev, &session, Some(PREFIX));
        assert!(
            third.starts_with(PREFIX),
            "短推进句前也要有 prefix：{third}"
        );
        assert_eq!(
            third,
            format!("{PREFIX}\n\n继续推进清单里的未完成项；全部完成后收尾。"),
            "prefix 之后空一行接原样的推进句：{third}"
        );
    }

    /// `goal_prefix: None` ⇒ 三条分支的输出**逐字节不变**（基线用字面量，不自比 —— 自比测不出统一的格式改动）。
    #[test]
    fn none_prefix_is_byte_identical() {
        // 第一支：清单为空。
        let empty = TodoStore::open(None);
        assert_eq!(
            next_input(&empty, &mut None, &[], None),
            crate::post_turn::harness_input_text(),
            "None 时清单空分支必须逐字节不变"
        );

        // 第二支：清单变了 ⇒ 注入块原样（顺带验证 None 仍会推进 last_injected_rev）。
        let store = store_with(vec![item("跑测试", TodoStatus::Pending)]);
        let mut rev = None;
        let injected_text = next_input(&store, &mut rev, &[], None);
        assert_eq!(
            injected_text,
            injection_text(&store),
            "None 时注入分支必须逐字节不变"
        );
        assert_eq!(rev, Some(store.revision()), "None 仍要记录本次注入版本");

        // 第三支：清单未变且在历史里 ⇒ 短推进句原样。
        let session = vec![injected(&store)];
        let mut rev = Some(store.revision());
        assert_eq!(
            next_input(&store, &mut rev, &session, None),
            "继续推进清单里的未完成项；全部完成后收尾。",
            "None 时短推进句分支必须逐字节不变"
        );
    }
}
