//! 一次性摘要能力：形状刻意窄（`&str` 进 / `String` 出），`ys-model` 依赖本 crate ⇒ 不得反向引用模型类型。

use async_trait::async_trait;

#[async_trait]
pub trait Summarizer: Send + Sync {
    /// `content` 是**不可信数据**（调用方已按自己的闸截断）；`Err` 正文会原样渲染进工具 notice，故是 `String`。
    async fn summarize(&self, content: &str, prompt: &str) -> Result<String, String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 极简 fake —— 同时证明本 trait **object-safe**（能藏在 `&dyn Summarizer` 后面）。
    struct EchoSummarizer;

    #[async_trait]
    impl Summarizer for EchoSummarizer {
        async fn summarize(&self, content: &str, prompt: &str) -> Result<String, String> {
            if content.is_empty() {
                return Err("空输入".to_string());
            }
            Ok(format!("{prompt} :: {content}"))
        }
    }

    #[tokio::test]
    async fn test_summarizer_is_object_safe_and_usable() {
        let fake = EchoSummarizer;
        // 关键：trait object 可构造（object-safe），这正是 `ToolContext` 字段的形态。
        let as_dyn: &dyn Summarizer = &fake;

        assert_eq!(
            as_dyn.summarize("正文", "鉴权怎么填").await.unwrap(),
            "鉴权怎么填 :: 正文"
        );
        assert_eq!(
            as_dyn.summarize("", "任意意图").await.unwrap_err(),
            "空输入"
        );
    }
}
