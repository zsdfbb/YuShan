//! HTML → Markdown 的单点隔离壳：`htmd` 只收整块 `&str`（先建 DOM），故本模块不流式；内存上界由下载侧 5 MiB cap 兜住。

use std::sync::LazyLock;

use htmd::HtmlToMarkdown;

/// 转换时连子树一起丢弃的标签（`htmd` 的 `skip_tags` handler 返回 `None` 即整棵子树不遍历）；刻意不跳 `header`，正文标题常在里面。
pub const SKIP_TAGS: &[&str] = &[
    "script", "style", "noscript", "svg", "iframe", "form", "button", "nav", "footer", "aside",
];

/// 共享的转换器实例（`htmd` 的 handler 全是 `Fn + Send + Sync`，可跨线程复用）。
static CONVERTER: LazyLock<HtmlToMarkdown> = LazyLock::new(|| {
    HtmlToMarkdown::builder()
        .skip_tags(SKIP_TAGS.to_vec())
        .build()
});

/// 把一整块 HTML 转成 Markdown（不流式）；失败返回可读原因交给调用方渲染，绝不拿原始 HTML 冒充 Markdown，也不 panic。
pub fn html_to_markdown(html: &str) -> Result<String, String> {
    CONVERTER
        .convert(html)
        .map_err(|e| format!("HTML 解析失败：{e}"))
}
