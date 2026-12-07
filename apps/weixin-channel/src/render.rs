//! markdown 降级与按字素簇切分，纯函数无 IO。

#![allow(dead_code)]

use unicode_segmentation::UnicodeSegmentation;

/// markdown 降级：微信不渲染 markdown。
pub fn degrade_markdown(input: &str) -> String {
    let mut buf: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in input.split('\n') {
        if line.trim().starts_with("```") {
            in_fence = !in_fence;
            buf.push(line.to_string());
        } else if in_fence {
            buf.push(line.to_string());
        } else {
            buf.push(degrade_line(line));
        }
    }
    buf.join("\n")
}

fn degrade_line(line: &str) -> String {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    let body = if (5..=6).contains(&hashes) {
        line[hashes..].trim_start().to_string()
    } else {
        line.to_string()
    };
    strip_emphasis(&rewrite_links(&body))
}

/// `![alt](url)` 删除，`[text](url)` 变 `text (url)`。
fn rewrite_links(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let image = chars[i] == '!' && chars.get(i + 1) == Some(&'[');
        if image || chars[i] == '[' {
            let open = if image { i + 1 } else { i };
            if let Some((text_end, url_end)) = find_link(&chars, open) {
                if !image {
                    out.extend(&chars[open + 1..text_end]);
                    out.push_str(" (");
                    out.extend(&chars[text_end + 2..url_end]);
                    out.push(')');
                }
                i = url_end + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// 返回 `]` 与配对 `)` 的下标。
fn find_link(chars: &[char], open: usize) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut i = open + 1;
    let mut text_end = None;
    while i < chars.len() {
        match chars[i] {
            '[' => depth += 1,
            ']' if depth == 0 => {
                text_end = Some(i);
                break;
            }
            ']' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    let text_end = text_end?;
    if chars.get(text_end + 1) != Some(&'(') {
        return None;
    }
    let mut depth = 0usize;
    let mut j = text_end + 2;
    while j < chars.len() {
        match chars[j] {
            '(' => depth += 1,
            ')' if depth == 0 => return Some((text_end, j)),
            ')' => depth -= 1,
            _ => {}
        }
        j += 1;
    }
    None
}

/// 强调：含 CJK 只留正文，纯拉丁原样保留。
fn strip_emphasis(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' {
            let marker = if chars.get(i + 1) == Some(&'*') { 2 } else { 1 };
            if let Some(end) = find_closing(&chars, i + marker, marker) {
                let inner: String = chars[i + marker..end].iter().collect();
                if inner.chars().any(|c| c as u32 >= 0x2E80) {
                    out.push_str(&inner);
                } else {
                    out.extend(&chars[i..end + marker]);
                }
                i = end + marker;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn find_closing(chars: &[char], from: usize, marker: usize) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] != '*' {
            i += 1;
            continue;
        }
        let mut run = 0;
        while i + run < chars.len() && chars[i + run] == '*' {
            run += 1;
        }
        if run >= marker && !(marker == 1 && run >= 2) {
            return Some(i);
        }
        i += run;
    }
    None
}

pub const REPLY_TRUNCATED: &str = "（已截断，仅保留最后";

/// 留尾部而非头部（报错与结论都在最后）；`max` 只计正文字素，标注里的数字是丢弃的字节数。
pub fn clip_tail(text: &str, max: usize) -> String {
    let graphemes: Vec<&str> = text.graphemes(true).collect();
    if graphemes.len() <= max {
        return text.to_string();
    }
    let tail: String = graphemes[graphemes.len() - max..].concat();
    let dropped = text.len() - tail.len();
    format!("{REPLY_TRUNCATED} {dropped} 字节之前的内容）\n{tail}")
}

/// 截断后总长（含标注）必须仍装得进一条消息：否则 `split_message` 会把标注与正文拆成两条。
pub fn clip_for_message(text: &str, limit: usize) -> String {
    let note = format!("{REPLY_TRUNCATED} {} 字节之前的内容）", u64::MAX)
        .graphemes(true)
        .count();
    clip_tail(text, limit.saturating_sub(note).max(1))
}

/// 按字素簇切分，单段 ≤ limit；切点落在未闭合围栏内时补闭合/重开。
pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    if limit == 0 || text.trim().is_empty() {
        return Vec::new();
    }
    let gs: Vec<&str> = text.graphemes(true).collect();
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut lang = String::new();
    let mut pos = 0usize;
    while pos < gs.len() {
        let prefix = if in_fence {
            reopen(&lang)
        } else {
            String::new()
        };
        let prefix_len = prefix.graphemes(true).count();
        let budget = limit.saturating_sub(prefix_len).max(1);
        let mut take = window(&gs[pos..], budget, limit).max(1);
        loop {
            let end = pos + take;
            let raw: String = gs[pos..end].concat();
            let (next_fence, next_lang) = scan_fence(&raw, in_fence, &lang);
            let close = if next_fence { "\n```" } else { "" };
            let total = prefix_len + take + close.graphemes(true).count();
            if total <= limit || take == 1 {
                let mut seg = prefix.clone();
                seg.push_str(&raw);
                seg.push_str(close);
                out.push(seg);
                in_fence = next_fence;
                lang = next_lang;
                pos = end;
                break;
            }
            take = take.saturating_sub(total - limit).max(1);
        }
    }
    out
}

fn reopen(lang: &str) -> String {
    if lang.is_empty() {
        "```\n".to_string()
    } else {
        format!("```{lang}\n")
    }
}

/// 单段原始长度：越过 limit 即停，换行处优先。
fn window(gs: &[&str], budget: usize, limit: usize) -> usize {
    let floor = budget.min(limit) / 2;
    let mut n = 0;
    while n < gs.len() && n < budget {
        n += 1;
        if gs[n - 1] == "\n" && n >= floor {
            return if n < gs.len() {
                rollback_backticks(gs, n)
            } else {
                n
            };
        }
    }
    if n >= gs.len() {
        return n;
    }
    rollback_backticks(gs, n)
}

/// 避免把围栏的 ``` 切在中间。
fn rollback_backticks(gs: &[&str], take: usize) -> usize {
    let mut k = take;
    while k > 0 && gs[k - 1] == "`" {
        k -= 1;
    }
    let ticks = take - k;
    if ticks > 0 && ticks < 3 { k } else { take }
}

/// 扫描本段的围栏状态，得到段末是否仍开围栏及语言标签。
fn scan_fence(slice: &str, in_fence0: bool, lang0: &str) -> (bool, String) {
    let mut in_fence = in_fence0;
    let mut lang = lang0.to_string();
    for line in slice.split('\n') {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("```") else {
            continue;
        };
        if in_fence {
            in_fence = false;
        } else {
            in_fence = true;
            lang = rest.trim().to_string();
        }
    }
    (in_fence, lang)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::MAX_GRAPHEMES;

    fn count(hay: &str, pat: &str) -> usize {
        hay.matches(pat).count()
    }

    /// 整段放得下时不得因末尾反引号凭空多切一段。
    #[test]
    fn window_keeps_whole_text_when_it_fits() {
        let text = "a\n`";
        let gs: Vec<&str> = text.graphemes(true).collect();
        assert_eq!(window(&gs, 4000, 4000), gs.len(), "整段放得下不该回退");
        assert_eq!(split_message(text, 4000).len(), 1, "不该切成多段");
        assert_eq!(split_message("a\n`\nb", 4000), vec!["a\n`\nb".to_string()]);
    }

    #[test]
    fn split_keeps_graphemes_intact() {
        let text = "👨‍👩‍👧👍🏽🇨🇳";
        let segs = split_message(text, 2);
        assert_eq!(
            segs.len(),
            2,
            "3 个字素按 2 切必为 2 段，分得更多说明按 char 切了"
        );
        assert_eq!(segs.concat(), text);
        for s in &segs {
            assert!(!s.ends_with('\u{200d}'), "段尾停在 ZWJ 上：{s:?}");
            assert!(!s.ends_with('\u{fe0f}'), "段尾停在变体选择符上：{s:?}");
            assert!(s.graphemes(true).count() <= 2, "段内字素越界：{s:?}");
        }
    }

    #[test]
    fn split_boundaries() {
        assert!(split_message("", MAX_GRAPHEMES).is_empty());
        assert!(split_message("   \n\t ", MAX_GRAPHEMES).is_empty());
        let exact = "a".repeat(MAX_GRAPHEMES);
        let segs = split_message(&exact, MAX_GRAPHEMES);
        assert_eq!(segs.len(), 1);
        let over = "a".repeat(MAX_GRAPHEMES + 1);
        let segs = split_message(&over, MAX_GRAPHEMES);
        assert_eq!(segs.len(), 2);
        for s in &segs {
            assert!(s.graphemes(true).count() <= MAX_GRAPHEMES);
        }
    }

    #[test]
    fn split_fenced_block_balances() {
        let text = format!("```rust\n{}\n```", "x".repeat(12000));
        let segs = split_message(&text, MAX_GRAPHEMES);
        assert!(segs.len() > 1, "应切成多段，实际 {}", segs.len());
        for s in &segs {
            assert!(s.graphemes(true).count() <= MAX_GRAPHEMES);
            assert_eq!(count(s, "```") % 2, 0, "围栏未配平：{s:.40}");
        }
        for s in &segs[1..] {
            assert!(s.starts_with("```rust"), "段首缺重开围栏：{s:.40}");
        }
    }

    #[test]
    fn degrade_emphasis_and_images() {
        assert_eq!(degrade_markdown("**粗体**"), "粗体");
        assert_eq!(degrade_markdown("**bold**"), "**bold**");
        assert_eq!(degrade_markdown("看![图](http://a/b.png)吧"), "看吧");
        assert!(degrade_markdown("```\n**x**\n```").contains("**x**"));
    }

    #[test]
    fn degrade_link_keeps_url() {
        assert_eq!(degrade_markdown("[t](http://u)"), "t (http://u)");
    }

    #[test]
    fn clip_tail_边界() {
        assert_eq!(clip_tail("", 10), "");
        assert_eq!(clip_tail("a", 10), "a");
        assert_eq!(clip_tail("abc", 3), "abc", "恰好等于额度不截断");
        // 额度是正文字数，标注不挤占它
        let over = clip_tail("abcdef", 3);
        assert!(over.ends_with("def"), "应保留末尾 3 个字素：{over}");
        // 额度 0 ⇒ 不留正文，只留标注（不得 panic）
        let zero = clip_tail("abcdef", 0);
        assert!(zero.contains(REPLY_TRUNCATED), "{zero}");
        assert_eq!(zero.trim_end().lines().count(), 1, "额度 0 不该有正文");
        assert!(clip_tail("abcdef", 1).ends_with('f'));
    }

    /// 多字节字符按字素切，不能切在 UTF-8 中间。
    #[test]
    fn clip_tail_keeps_graphemes_intact() {
        let text = "一二三四五".repeat(100);
        let out = clip_tail(&text, 50);
        assert!(out.ends_with("一二三四五"), "字素被破坏：{out:.40}");
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
        let emoji = "👨‍👩‍👧‍👦👨‍👩‍👧‍👦👨‍👩‍👧‍👦";
        let out = clip_tail(emoji, 2);
        assert!(out.ends_with("👨‍👩‍👧‍👦👨‍👩‍👧‍👦"), "ZWJ 序列被切开：{out}");
        assert_eq!(
            out.graphemes(true).filter(|g| *g == "👨‍👩‍👧‍👦").count(),
            2,
            "ZWJ 序列必须按整簇计数：{out}"
        );
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
    }

    /// 标注里的数字必须是被丢弃的字节数：留了多少在 `max` 固定时几乎恒定。
    #[test]
    fn truncation_notice_reports_dropped_bytes() {
        let text = format!("{}Z", "a".repeat(4000));
        let out = clip_tail(&text, 400);
        assert!(out.ends_with('Z'), "应保留尾部：{out:.60}");
        let dropped: usize = out
            .split(REPLY_TRUNCATED)
            .nth(1)
            .expect("应含截断标注")
            .trim_start()
            .split(' ')
            .next()
            .expect("标注里应有数字")
            .parse()
            .expect("数字应可解析");
        assert!(dropped > 3000, "丢弃量应接近原长减额度，实得 {dropped}");
    }
}
