//! `TodoItem` / `TodoStatus` —— 清单词汇层，同时是**落盘格式**与**工具入参格式**：字段名或状态名改动会同时改掉文件格式与模型契约。

use serde::{Deserialize, Serialize};

/// 一项任务的状态；`Cancelled` 是终止态而非失败 —— 缺了它模型只能把没做完的事标成 `completed`。
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl TodoStatus {
    /// 终态 = `{Completed, Cancelled}`；「全部终态⇒清空」与「不得丢弃非终态项」两处判据必须同源。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled)
    }

    /// 落盘与渲染共用的 snake_case 名；渲染不走 serde，两边漂移测试会先红。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 清单里的一项；**没有 `id`** —— 同一性由 `content` 承担（归一化后逐字比），入参里的 `id` 被忽略。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
}

impl TodoItem {
    pub fn new(content: impl Into<String>, status: TodoStatus) -> Self {
        Self {
            content: content.into(),
            status,
        }
    }
}

/// 内容归一化：折叠空白去首尾；比较必须过这里，否则「换行改空格」会被当成「删一项又加一项」。
pub fn normalize_content(content: &str) -> String {
    content.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 变异：`is_terminal` 去掉 `Cancelled` ⇒ 删除分支与 `has_open_items` 双双变红。
    #[test]
    fn is_terminal_covers_completed_and_cancelled_only() {
        assert!(TodoStatus::Completed.is_terminal());
        assert!(TodoStatus::Cancelled.is_terminal());
        assert!(!TodoStatus::Pending.is_terminal());
        assert!(!TodoStatus::InProgress.is_terminal());
    }

    /// 变异：把 `InProgress` 的字符串写成 `"in-progress"` ⇒ 本用例变红（渲染与落盘漂移）。
    #[test]
    fn as_str_matches_serde_representation() {
        for status in [
            TodoStatus::Pending,
            TodoStatus::InProgress,
            TodoStatus::Completed,
            TodoStatus::Cancelled,
        ] {
            let json = serde_json::to_string(&status).expect("状态可序列化");
            assert_eq!(
                json,
                format!("\"{}\"", status.as_str()),
                "渲染名必须与落盘名一致"
            );
        }
    }

    /// 归一化只折叠空白，不改动字符本身。
    #[test]
    fn normalize_content_collapses_whitespace_only() {
        assert_eq!(normalize_content("  a\n\tb   c "), "a b c");
        assert_eq!(normalize_content(""), "");
        assert_eq!(normalize_content("中文 内容"), "中文 内容");
    }

    /// 入参里的 `id` 被忽略，`content` / `status` 是必填。
    #[test]
    fn deserialization_ignores_unknown_id() {
        let item: TodoItem =
            serde_json::from_str(r#"{"content":"a","status":"in_progress","id":"7"}"#)
                .expect("id 是未知字段，应被忽略");
        assert_eq!(item, TodoItem::new("a", TodoStatus::InProgress));

        assert!(
            serde_json::from_str::<TodoItem>(r#"{"content":"a","status":"done"}"#).is_err(),
            "未知状态必须解析失败（由调用方转成模型可见的错误）"
        );
    }
}
