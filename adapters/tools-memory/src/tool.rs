//! `RememberTool` —— 模型唯一能写长期记忆的入口（`add` / `revise` / `retire`）。失败一律是 `ToolResult { is_error: true }` 而非 `Err`：模型必须看见拒绝原因才能改正，`Err` 只留给真的产不出结果（故 `call` 恒 `Ok`）。

use std::sync::Arc;

use serde_json::{Value, json};
use ys_core::ToolResult;
use ys_tool::{SessionSlot, Tool, ToolContext, ToolError, ToolSpec};

use crate::entry::render_line;
use crate::store::{MAX_ENTRIES, MemoryStore};

/// `remember` 工具：三个动作的闭集写入面。
pub struct RememberTool {
    store: Arc<MemoryStore>,
    slot: SessionSlot,
}

impl RememberTool {
    pub fn new(store: Arc<MemoryStore>, slot: SessionSlot) -> Self {
        Self { store, slot }
    }

    /// 首行 + `已用 n/24`（`n` 取合并视图的当前条数）。
    fn report(&self, head: String) -> String {
        format!("{head}\n已用 {}/{MAX_ENTRIES}", self.store.snapshot().len())
    }
}

#[async_trait::async_trait]
impl Tool for RememberTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "remember",
            "Write one fact to cross-session memory (stored in MEMORY.md and added to the index \
             from the next session on). Three actions: add a new entry (an existing id is \
             rejected — use revise), revise the one matching entry, or retire an entry (removed \
             from the index, archived and restorable).\n\nRecord only stable facts that still hold \
             in later sessions and that reading the code would not tell you (build commands, \
             environment constraints, traps you already hit, user preferences); do not record \
             one-off process details or what the code already says. One sentence per entry, \
             at most 160 bytes.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "revise", "retire"],
                        "description": "add=a new entry; revise=rewrite the existing entry; retire=remove from the index (archived, restorable)"
                    },
                    "id": {
                        "type": "string",
                        "description": "Stable short id: letters, digits and `.` `_` `-` only (e.g. bg-dir); unique across the table"
                    },
                    "text": {
                        "type": "string",
                        "description": "One-sentence fact, at most 160 bytes, single line (newlines become spaces). Not needed for retire"
                    }
                },
                "required": ["action", "id"]
            }),
        )
    }

    // ⚠️ 刻意**不实现** `is_concurrency_safe`（保持默认 `false`）：见模块头。

    async fn call(&self, input: Value, _ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let request = match parse(&input) {
            Ok(request) => request,
            // 入参错误是**模型可见的**结果；返回 `Err` 就变成循环层的失败了。
            Err(message) => return Ok(ToolResult::text(message, true)),
        };

        let session = self.slot.get();
        let source = Some(session.as_str()).filter(|id| !id.is_empty());
        let text = request.text.unwrap_or_default();

        let written = match request.action {
            Action::Add => self.store.add(request.id, text, source),
            Action::Revise => self.store.revise(request.id, text, source),
            Action::Retire => self.store.retire(request.id, source),
        };

        match written {
            Ok(entry) => {
                let id = &entry.id;
                let head = match request.action {
                    Action::Add => format!("已记下 ({id})：{}", render_line(&entry)),
                    Action::Revise => format!("已改为 ({id})：{}", render_line(&entry)),
                    // 已删的那条不再回显（回显它就是回显一个不存在的行）。
                    Action::Retire => format!("已移除 ({id})"),
                };
                Ok(ToolResult::text(self.report(head), false))
            }
            // 拒绝原因必须回到模型眼前 —— 否则它只会重试同样的写入。
            Err(reject) => Ok(ToolResult::text(reject.message(), true)),
        }
    }
}

/// 装配入口：返回可登记的 `Box<dyn Tool>`。
pub fn remember_tool(store: Arc<MemoryStore>, slot: SessionSlot) -> Box<dyn Tool> {
    Box::new(RememberTool::new(store, slot))
}

/// 一次调用的三个动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Add,
    Revise,
    Retire,
}

struct Request<'a> {
    action: Action,
    id: &'a str,
    text: Option<&'a str>,
}

/// 解析 `{action, id, text}`。错误文案面向模型（说明**怎么改**）；`retire` 收到的 `text` 直接忽略。
fn parse(input: &Value) -> Result<Request<'_>, String> {
    let action = input.get("action").and_then(Value::as_str).ok_or_else(|| {
        "缺少 `action`（字符串）：add / revise / retire 之一。\
             例：{\"action\": \"add\", \"id\": \"bg-dir\", \"text\": \"…\"}"
            .to_string()
    })?;
    let action = match action {
        "add" => Action::Add,
        "revise" => Action::Revise,
        "retire" => Action::Retire,
        other => {
            return Err(format!(
                "未知 action ({other})；合法值只有三个：add、revise、retire"
            ));
        }
    };

    let id = input.get("id").and_then(Value::as_str).ok_or_else(|| {
        format!(
            "缺少 `id`（字符串）：{} 需要一个稳定短标识，如 \"bg-dir\"。",
            action_name(action)
        )
    })?;

    let text = match input.get("text") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.as_str()),
        Some(_) => return Err("`text` 必须是字符串（一句话事实）。".to_string()),
    };
    if text.is_none() && action != Action::Retire {
        return Err(format!(
            "缺少 `text`（字符串）：{} 需要一句话事实，≤160 B。",
            action_name(action)
        ));
    }

    Ok(Request { action, id, text })
}

fn action_name(action: Action) -> &'static str {
    match action {
        Action::Add => "add",
        Action::Revise => "revise",
        Action::Retire => "retire",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// `remember` 不看 `cwd` / `workspace_root` / `boundary` ⇒ 全空 ctx 即可。
    fn ctx() -> ToolContext<'static> {
        ToolContext::new(None, PathBuf::from("."), PathBuf::from("."))
    }

    async fn call(tool: &RememberTool, input: Value) -> ToolResult {
        tool.call(input, ctx()).await.expect("工具不应返回 Err")
    }

    /// 纯内存 store（`roots` 为空 ⇒ 一个字节都不落盘）+ 会话 id 已就位的槽。
    fn tool(session: &str) -> (RememberTool, Arc<MemoryStore>, SessionSlot) {
        let store = MemoryStore::open(&[]);
        let slot = SessionSlot::new(session);
        (RememberTool::new(store.clone(), slot.clone()), store, slot)
    }

    #[tokio::test]
    async fn add_echoes_written_line_and_usage() {
        let (tool, store, _) = tool("sess-0");

        let result = call(
            &tool,
            json!({
                "action": "add",
                "id": "bg-dir",
                "text": "后台命令落盘根目录由 [paths].bg 覆盖，须绝对路径"
            }),
        )
        .await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("已记下"), "{}", result.content);
        assert!(
            result
                .content
                .contains("- 后台命令落盘根目录由 [paths].bg 覆盖，须绝对路径 (bg-dir)"),
            "回显即磁盘那一行：{}",
            result.content
        );
        assert!(result.content.contains("已用 1/24"), "{}", result.content);
        // 回读即所见：注入块的形态，**不带** `{src:…}`。
        assert!(!result.content.contains("{src:"), "{}", result.content);
        assert_eq!(store.snapshot().len(), 1, "store 里真的多了一条");
    }

    #[tokio::test]
    async fn add_duplicate_id_is_visible_rejection() {
        let (tool, store, _) = tool("sess-0");
        let add = json!({"action": "add", "id": "bg-dir", "text": "第一条"});
        call(&tool, add.clone()).await;

        let result = call(&tool, add).await;

        assert!(result.is_error, "撞 id 必须被拒绝：{}", result.content);
        assert!(result.content.contains("id 已存在"), "{}", result.content);
        assert!(result.content.contains("revise"), "{}", result.content);
        assert_eq!(store.snapshot().len(), 1, "被拒绝的写入不得落进镜像");
    }

    #[tokio::test]
    async fn revise_rewrites_unique_hit() {
        let (tool, store, _) = tool("sess-0");
        call(
            &tool,
            json!({"action": "add", "id": "bg-dir", "text": "旧事实"}),
        )
        .await;

        let result = call(
            &tool,
            json!({"action": "revise", "id": "bg-dir", "text": "新事实"}),
        )
        .await;

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("已改为"), "{}", result.content);
        assert!(
            result.content.contains("- 新事实 (bg-dir)"),
            "{}",
            result.content
        );
        let entries = store.snapshot();
        assert_eq!(entries[0].text, "新事实");
        assert_eq!(entries.len(), 1, "revise 不新增条目");
    }

    #[tokio::test]
    async fn revise_miss_feeds_back_index() {
        let (tool, _, _) = tool("sess-0");
        call(
            &tool,
            json!({"action": "add", "id": "bg-dir", "text": "已存在的一条"}),
        )
        .await;

        let result = call(
            &tool,
            json!({"action": "revise", "id": "nope", "text": "随便"}),
        )
        .await;

        assert!(result.is_error, "未命中必须被拒绝：{}", result.content);
        assert!(
            result.content.contains("revise 未命中"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("bg-dir"),
            "必须回喂当前索引：{}",
            result.content
        );
    }

    #[tokio::test]
    async fn retire_removes_entry() {
        let (tool, store, _) = tool("sess-0");
        call(
            &tool,
            json!({"action": "add", "id": "bg-dir", "text": "待退役"}),
        )
        .await;

        // `retire` 不需要 `text`；多给了就忽略。
        let result = call(
            &tool,
            json!({"action": "retire", "id": "bg-dir", "text": "多余"}),
        )
        .await;

        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("已移除 (bg-dir)"),
            "{}",
            result.content
        );
        assert!(result.content.contains("已用 0/24"), "{}", result.content);
        assert!(store.snapshot().is_empty(), "退役后不在索引里");
    }

    #[tokio::test]
    async fn retire_miss_is_visible_rejection() {
        let (tool, _, _) = tool("sess-0");

        let result = call(&tool, json!({"action": "retire", "id": "nope"})).await;

        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains("未命中"), "{}", result.content);
    }

    #[tokio::test]
    async fn unknown_action_lists_the_three() {
        let (tool, _, _) = tool("sess-0");

        let result = call(&tool, json!({"action": "delete", "id": "bg-dir"})).await;

        assert!(result.is_error, "{}", result.content);
        for word in ["add", "revise", "retire"] {
            assert!(
                result.content.contains(word),
                "未知 action 必须列出 {word}：{}",
                result.content
            );
        }
    }

    #[tokio::test]
    async fn missing_id_is_error_result_not_panic() {
        let (tool, store, _) = tool("sess-0");

        let no_id = call(&tool, json!({"action": "add", "text": "没有 id"})).await;
        assert!(no_id.is_error, "{}", no_id.content);
        assert!(no_id.content.contains("`id`"), "{}", no_id.content);

        let bad_id = call(&tool, json!({"action": "add", "id": 42, "text": "x"})).await;
        assert!(bad_id.is_error, "类型错同样要拒绝：{}", bad_id.content);

        let no_text = call(&tool, json!({"action": "add", "id": "bg-dir"})).await;
        assert!(no_text.is_error, "add 缺 text 要拒绝：{}", no_text.content);

        assert!(store.is_empty(), "没有一个入参错误能写进 store");
    }

    /// 变异：不读 slot、换成固定字符串 ⇒ 本用例变红。
    #[tokio::test]
    async fn source_comes_from_session_slot() {
        let (tool, store, slot) = tool("sess-old");
        slot.set("sess-abc");

        call(
            &tool,
            json!({"action": "add", "id": "bg-dir", "text": "带来源"}),
        )
        .await;

        let entries = store.snapshot();
        assert_eq!(
            entries[0].source.as_deref(),
            Some("sess-abc"),
            "来源是**当前**会话 id，不是建表期那个"
        );
    }

    /// 变异：加上 `fn is_concurrency_safe(&self) -> bool { true }` ⇒ 本用例变红。
    #[test]
    fn never_concurrency_safe() {
        let store = MemoryStore::open(&[]);
        let tool = RememberTool::new(store, SessionSlot::new("sess-0"));
        assert!(
            !tool.is_concurrency_safe(),
            "remember 会写磁盘，同一批里不得并行"
        );
        assert!(tool.timeout().is_none(), "写一个小文件不需要特殊超时");
    }

    /// 写路径**拒绝**而非截断（D6）：超 160 B ⇒ 错误结果，文案给出实际字节数与上限。
    #[tokio::test]
    async fn overlong_text_is_rejected() {
        let (tool, store, _) = tool("sess-0");
        let text = "字".repeat(60); // 60 个汉字 = 180 B

        let result = call(&tool, json!({"action": "add", "id": "long", "text": text})).await;

        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains("160"), "{}", result.content);
        assert!(store.is_empty(), "超长的写入不得落进镜像");
    }

    /// 满 24 条 ⇒ 拒绝并回喂索引（把淘汰变成一次显式取舍）。
    #[tokio::test]
    async fn full_table_rejects_and_feeds_back_index() {
        let (tool, store, _) = tool("sess-0");
        for index in 0..MAX_ENTRIES {
            store
                .add(&format!("e{index}"), "一条事实", None)
                .expect("前置条目应写入成功");
        }

        let result = call(
            &tool,
            json!({"action": "add", "id": "one-more", "text": "第 25 条"}),
        )
        .await;

        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains("已满 24/24"), "{}", result.content);
        assert!(
            result.content.contains("e0"),
            "必须回喂当前索引：{}",
            result.content
        );
        assert_eq!(store.snapshot().len(), MAX_ENTRIES, "被拒绝的写入不落盘");
    }
}
