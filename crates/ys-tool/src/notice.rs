//! 通知拼接的唯一实现：本模块只拼**形态**，报不报由调用方决定。

/// 把 notice 拼成 `\n\n[… . …]` 附在正文后；正文为空时 notice 独占内容。
pub fn append_notices(content: &mut String, notices: &[String]) {
    if notices.is_empty() {
        return;
    }
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    content.push('[');
    content.push_str(&notices.join(". "));
    content.push(']');
}

/// 「结果偏大」提示的统一文案；`matches = None` 走无命中数工具的措辞（如 `read`）。
pub fn size_notice(bytes: usize, matches: Option<usize>) -> String {
    let kib = bytes.div_ceil(1024);
    match matches {
        Some(n) => format!(
            "result is large (~{kib} KiB, {n} matches). Narrow it: use a smaller context, \
             a tighter pattern/path, or read a specific line range"
        ),
        None => {
            format!("result is large (~{kib} KiB). Read a narrower range with `offset` / `limit`")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `size_notice` 两种形态：带命中数（grep）/ 不带（read）。
    #[test]
    fn size_notice_reports_kib_and_narrowing() {
        let with = size_notice(16 * 1024, Some(100));
        assert!(
            with.contains("16 KiB") && with.contains("100 matches"),
            "{with}"
        );

        let without = size_notice(9 * 1024, None);
        assert!(
            without.contains("9 KiB") && !without.contains("matches"),
            "{without}"
        );

        // 恰好 8 KiB ⇒ 8；多 1 字节 ⇒ 进位到 9（`div_ceil` 语义）。
        assert!(size_notice(8 * 1024, None).contains("8 KiB"));
        assert!(size_notice(8 * 1024 + 1, None).contains("9 KiB"));
    }

    /// `notices` 为空 → 内容**逐字节原样**。
    #[test]
    fn empty_notices_leave_content_untouched() {
        let mut empty = String::new();
        append_notices(&mut empty, &[]);
        assert_eq!(empty, "", "空 notices 不得改变空内容");

        let mut body = String::from("hello");
        append_notices(&mut body, &[]);
        assert_eq!(body, "hello", "空 notices 不得给正文追加任何字节");
    }

    /// 正文非空 + 一条 → `body\n\n[x]`（**空行在前**是契约，不得改成行内拼接）。
    #[test]
    fn non_empty_body_gets_blank_line_before_bracket() {
        let mut content = String::from("body");
        append_notices(&mut content, &["x".to_string()]);
        assert_eq!(content, "body\n\n[x]");
    }

    /// 正文非空 + 两条 → `body\n\n[a. b]`：`. ` 是契约分隔符。
    #[test]
    fn multiple_notices_are_joined_with_dot_space() {
        let mut content = String::from("body");
        append_notices(&mut content, &["a".to_string(), "b".to_string()]);
        assert_eq!(content, "body\n\n[a. b]");
    }

    /// 正文**为空** + 一条 → `[x]`：notice 独占内容，**不留前导空行**。
    #[test]
    fn empty_body_has_no_leading_blank_line() {
        let mut content = String::new();
        append_notices(&mut content, &["x".to_string()]);
        assert_eq!(content, "[x]");
    }

    /// 正文为空 + 两条 → `[a. b]`：空正文守卫与 `. ` 分隔符同时成立。
    #[test]
    fn empty_body_still_joins_multiple_notices() {
        let mut content = String::new();
        append_notices(&mut content, &["a".to_string(), "b".to_string()]);
        assert_eq!(content, "[a. b]");
    }
}
