//! `RememberTool` —— 模型唯一能写长期记忆的入口（`add` / `revise` / `retire`）。失败一律是 `ToolResult { is_error: true }` 而非 `Err`：模型必须看见拒绝原因才能改正，`Err` 只留给真的产不出结果（故 `call` 恒 `Ok`）。

use std::sync::Arc;

use serde_json::{Value, json};
use ys_core::ToolResult;
use ys_tool::{SessionSlot, Tool, ToolContext, ToolError, ToolSpec};

use crate::entry::render_line;
use crate::store::{MAX_ENTRIES, MemoryStore, Scope};

/// `remember` 工具：三个动作的闭集写入面。
pub struct RememberTool {
    store: Arc<MemoryStore>,
    slot: SessionSlot,
}

impl RememberTool {
    pub fn new(store: Arc<MemoryStore>, slot: SessionSlot) -> Self {
        Self { store, slot }
    }

    /// 首行 + `已用 n/24`（`n` 取**该落点**的当前条数：两处配额各自独立）。
    fn report(&self, scope: Scope, head: String) -> String {
        let count = match scope {
            Scope::Project => self.store.snapshot().len(),
            Scope::User => self.store.profile_snapshot().len(),
        };
        format!(
            "{head}\n已用 {count}/{MAX_ENTRIES}{}",
            match scope {
                Scope::Project => "\n（写在 .yushan/memory/MEMORY.md，在工作区内、会进 git）",
                Scope::User => "",
            }
        )
    }
}

#[async_trait::async_trait]
impl Tool for RememberTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "remember",
            "往跨会话长期记忆写一条事实。\
             两个落点，必填 `scope`，没有缺省。\
             `user` 写用户画像（~/.yushan/USER.md，进每个会话的稳定前缀）。\
             只有这个人看得见它。\
             关于用户本人的偏好、习惯、风格、语言与常用工具链都放这里。\
             `project` 写本仓记忆（存进仓库里的 .yushan/memory/MEMORY.md）。\
             它会进 git。\
             它只放换个仓库就不成立的本仓事实。\
             拿不准就用 `user`。\
             三个动作：\
             add 新增一条（id 已存在会被拒，改用 revise）。\
             revise 改写命中的那条。\
             retire 移除一条（从索引里拿掉，归档且可恢复）。\n\n\
             只记以后的会话仍然成立、而且读代码看不出来的稳定事实。\
             例如构建命令、环境约束、已经踩过的坑、用户偏好。\
             不要记一次性的过程细节，也不要记代码里已经写明的。\
             每项一句话，最多 160 字节。",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "revise", "retire"],
                        "description": "add=新增一条。revise=改写已有那条。retire=从索引里拿掉（归档，可恢复）"
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["project", "user"],
                        "description": "落点。user=用户画像（~/.yushan/USER.md，跨项目常驻）。project=本仓记忆（会进 git，只放换个仓库就不成立的事实）"
                    },
                    "id": {
                        "type": "string",
                        "description": "稳定的短 id。只能是字母、数字与 `.` `_` `-`（如 bg-dir）。全表唯一"
                    },
                    "text": {
                        "type": "string",
                        "description": "一句话事实，最多 160 字节，单行（换行会变空格）。retire 不需要"
                    }
                },
                "required": ["action", "scope", "id"]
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
            Action::Add => self.store.add_in(request.scope, request.id, text, source),
            Action::Revise => self.store.revise_in(request.scope, request.id, text, source),
            Action::Retire => self.store.retire_in(request.scope, request.id, source),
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
                Ok(ToolResult::text(self.report(request.scope, head), false))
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
    scope: Scope,
    id: &'a str,
    text: Option<&'a str>,
}

/// 解析 `{action, scope, id, text}`。错误文案面向模型（说明**怎么改**）；`retire` 收到的 `text` 直接忽略。
fn parse(input: &Value) -> Result<Request<'_>, String> {
    let sr = input.get("scope").and_then(Value::as_str).ok_or_else(|| {
        "缺少 scope（user / project 之一）：user 写 ~/.yushan/USER.md（用户画像），\
         project 写本仓库记忆"
            .to_string()
    })?;
    let scope = Scope::parse(sr).ok_or_else(|| {
        format!("未知 scope ({sr})；合法值只有两个：user、project")
    })?;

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

    Ok(Request {
        action,
        scope,
        id,
        text,
    })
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
                "scope": "project",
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
        let add = json!({"action": "add", "scope": "project", "id": "bg-dir", "text": "第一条"});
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
            json!({"action": "add", "scope": "project", "id": "bg-dir", "text": "旧事实"}),
        )
        .await;

        let result = call(
            &tool,
            json!({"action": "revise", "scope": "project", "id": "bg-dir", "text": "新事实"}),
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
            json!({"action": "add", "scope": "project", "id": "bg-dir", "text": "已存在的一条"}),
        )
        .await;

        let result = call(
            &tool,
            json!({"action": "revise", "scope": "project", "id": "nope", "text": "随便"}),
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
            json!({"action": "add", "scope": "project", "id": "bg-dir", "text": "待退役"}),
        )
        .await;

        // `retire` 不需要 `text`；多给了就忽略。
        let result = call(
            &tool,
            json!({"action": "retire", "scope": "project", "id": "bg-dir", "text": "多余"}),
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

        let result = call(&tool, json!({"action": "retire", "scope": "project", "id": "nope"})).await;

        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains("未命中"), "{}", result.content);
    }

    #[tokio::test]
    async fn unknown_action_lists_the_three() {
        let (tool, _, _) = tool("sess-0");

        let result = call(&tool, json!({"action": "delete", "scope": "project", "id": "bg-dir"})).await;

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

        let no_id = call(&tool, json!({"action": "add", "scope": "project", "text": "没有 id"})).await;
        assert!(no_id.is_error, "{}", no_id.content);
        assert!(no_id.content.contains("`id`"), "{}", no_id.content);

        let bad_id = call(&tool, json!({"action": "add", "scope": "project", "id": 42, "text": "x"})).await;
        assert!(bad_id.is_error, "类型错同样要拒绝：{}", bad_id.content);

        let no_text = call(&tool, json!({"action": "add", "scope": "project", "id": "bg-dir"})).await;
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
            json!({"action": "add", "scope": "project", "id": "bg-dir", "text": "带来源"}),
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

        let result = call(&tool, json!({"action": "add", "scope": "project", "id": "long", "text": text})).await;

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
            json!({"action": "add", "scope": "project", "id": "one-more", "text": "第 25 条"}),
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

    // ── scope（M6 / M7）：必填、落点唯一、两处配额各自独立 ───────────────────

    /// M6 变异靶：缺省 `scope` 落到 `project` ⇒ 本用例变红。
    #[tokio::test]
    async fn missing_scope_is_rejected_with_legal_values() {
        let (tool, store, _) = tool("sess-0");

        let result = call(&tool, json!({"action": "add", "id": "a", "text": "一条"})).await;

        assert!(result.is_error, "缺 scope 必拒：{}", result.content);
        assert!(result.content.contains("缺少 scope"), "{}", result.content);
        for word in ["user", "project"] {
            assert!(
                result.content.contains(word),
                "必须列出合法值 {word}：{}",
                result.content
            );
        }
        assert!(store.is_empty(), "被拒的写入不得落进任何一层");
        assert!(store.profile_snapshot().is_empty(), "画像层也不得被写");
    }

    #[tokio::test]
    async fn unknown_scope_lists_the_two() {
        let (tool, store, _) = tool("sess-0");

        let result = call(
            &tool,
            json!({"action": "add", "scope": "global", "id": "a", "text": "一条"}),
        )
        .await;

        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains("未知 scope (global)"), "{}", result.content);
        assert!(store.profile_snapshot().is_empty());
    }

    /// M6 的另一半：`scope=user` 只写画像，不碰项目记忆（反之亦然）。
    #[tokio::test]
    async fn scope_routes_to_exactly_one_layer() {
        let (tool, store, _) = tool("sess-0");

        let user = call(
            &tool,
            json!({"action": "add", "scope": "user", "id": "concise", "text": "回复先给结论"}),
        )
        .await;
        let project = call(
            &tool,
            json!({"action": "add", "scope": "project", "id": "bg-dir", "text": "后台目录"}),
        )
        .await;

        assert!(!user.is_error, "{}", user.content);
        assert!(!project.is_error, "{}", project.content);
        let profile = store.profile_snapshot();
        let profile_ids: Vec<&str> = profile.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(profile_ids, ["concise"], "user ⇒ 只进画像");
        let snap = store.snapshot();
        let merged: Vec<&str> = snap.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(merged, ["bg-dir"], "project ⇒ 只进项目记忆");
        // 两处计数各自独立：各自都是 1/24。
        assert!(user.content.contains("已用 1/24"), "{}", user.content);
        assert!(project.content.contains("已用 1/24"), "{}", project.content);
    }

    /// M7：画像配额与项目记忆**各自独立** —— 项目记忆满 24 时画像仍能写。
    #[tokio::test]
    async fn profile_quota_is_independent_from_memory_quota() {
        let (tool, store, _) = tool("sess-0");
        for index in 0..MAX_ENTRIES {
            store
                .add(&format!("e{index}"), "一条事实", None)
                .expect("前置条目应写入成功");
        }

        let result = call(
            &tool,
            json!({"action": "add", "scope": "user", "id": "concise", "text": "回复先给结论"}),
        )
        .await;

        assert!(!result.is_error, "项目记忆满不得挡住画像：{}", result.content);
        assert_eq!(store.profile_snapshot().len(), 1);
    }

    /// M7：画像自身满 24 条 ⇒ 拒绝并回喂当前画像（小截），不截断。
    #[tokio::test]
    async fn profile_full_rejects_and_feeds_back() {
        let (tool, store, _) = tool("sess-0");
        for index in 0..MAX_ENTRIES {
            store
                .add_in(Scope::User, &format!("u{index}"), "一条偏好", None)
                .expect("前置画像条目应写入成功");
        }

        let result = call(
            &tool,
            json!({"action": "add", "scope": "user", "id": "one-more", "text": "第 25 条"}),
        )
        .await;

        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains("已满 24/24"), "{}", result.content);
        assert!(result.content.contains("u0"), "必须回喂当前画像：{}", result.content);
        assert_eq!(store.profile_snapshot().len(), MAX_ENTRIES);
    }

    /// M12：`scope=project` 的结果显式告知写在工作区内、会进 git。
    #[tokio::test]
    async fn remember_project_result_mentions_git() {
        let (tool, _, _) = tool("sess-0");
        let result = call(
            &tool,
            json!({"action": "add", "scope": "project", "id": "bg-dir", "text": "后台目录"}),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("已用 1/24"), "{}", result.content);
        assert!(
            result
                .content
                .contains("（写在 .yushan/memory/MEMORY.md，在工作区内、会进 git）"),
            "{}",
            result.content
        );
    }

    /// M12：`scope=user` 的结果一字不改（画像在仓库外，没有 git 提示）。
    #[tokio::test]
    async fn remember_user_result_does_not() {
        let (tool, _, _) = tool("sess-0");
        let result = call(
            &tool,
            json!({"action": "add", "scope": "user", "id": "concise", "text": "回复先给结论"}),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("已用 1/24"), "{}", result.content);
        assert!(!result.content.contains("会进 git"), "{}", result.content);
        assert!(!result.content.contains("MEMORY.md"), "{}", result.content);
    }
}
