//! 条目与行格式：`- text (id) {src:…}`。**纯函数**。
//!
//! # 一行一条，没有版本号
//!
//! 磁盘上的 `MEMORY.md` 就是真值（设计 §4.5）：一行一条、坏行静默丢弃、不影响其余行。
//! 行尾的 `{src:…}` 是写入时的会话 id，**只存不渲**（会撞 M4）。
//!
//! # `id` 的合法形状
//!
//! 非空、只含 `[A-Za-z0-9._-]` —— 不含空格与括号是**解析得出**的前提（`id` 在
//! 最后一对括号里），不含空白/控制字符是**注入面**的前提（它会被渲进上下文）。
//!
//! [`normalize_text`] 折成单行是行格式能成立的前提：正文里的 `\n` 会凭空造出第二条
//! 「行」，下次读盘就解不回来。
//!
//! # 往返的前提
//!
//! `render_*` → [`parse_line`] 只对**已规范化**的条目往返：`parse_line` 会对正文再跑一遍
//! [`normalize_text`]（手写文件里的多空白也应解得出），故带首尾空白的正文读回来是折叠后的
//! 形态。这正是 store 写入的形态，真值里不会出现未规范化的行。
//!
//! `id` 里的空格/控制字符被 [`is_valid_id`] 拒绝 ⇒ `parse_line` 返回 `None`（丢行而非静默截断）。
//!
//! # 块标签只由渲染器产出
//!
//! [`render_line`] 把正文里的 `</memory_index>` / `<memory_index` 中和成 `<\/memory_index` /
//! `\<memory_index` —— 否则正文能提前闭合 `trust="untrusted"` 块，块外内容就成了可信指令。
//! 只中和**渲进块**的那一份；[`render_disk_line`] 保持原话，磁盘真值可直接编辑。

/// 一条记忆：摘要正文 + 稳定 `id` + 来源会话（只存不渲）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryEntry {
    /// 稳定标识，见模块文档的合法形状。
    pub id: String,
    /// 一句话摘要（单行、已 [`normalize_text`] 的形态由调用方保证）。
    pub text: String,
    /// 写入时的会话 id；**只落盘、不进注入块**（设计 §4.5 / D10）。
    pub source: Option<String>,
}

impl MemoryEntry {
    /// 不带 `source` 的条目（从注入块或手写文件里读出来的形态）。
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            source: None,
        }
    }

    /// 挂上来源会话（只影响磁盘行尾，不影响渲染）。
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }
}

/// `id` 是否合法：非空、只含 `[A-Za-z0-9._-]`。
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 折成**单行**：换行/回车/制表符/其他控制字符 → 空格，连续空白折叠成一个，去首尾空白。
///
/// 不做长度截断 —— 单条 160 B 是**写路径**的硬规则（拒绝写入，设计 §4.6），不属于本函数。
pub fn normalize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

/// 注入块行：`- {text} ({id})`。**不含 `source`** —— 会话 id 是时刻形状，渲进块就撞 M4。
///
/// 前提：`id` 已过 [`is_valid_id`]（否则渲染出的行既伪造得出行边界、也解不回来）。
/// [`crate::render::index_block`] 在渲染前把不合法 `id` 的条目滤掉，是这条前提的守卫。
/// 正文里的块标签串经 [`neutralize_tags`] 中和 ⇒ 本函数是块边界的唯一产出者。
pub fn render_line(entry: &MemoryEntry) -> String {
    debug_assert!(
        is_valid_id(&entry.id),
        "render_line 收到不合法 id：{:?}",
        entry.id
    );
    format!(
        "- {} ({})",
        neutralize_tags(&normalize_text(&entry.text)),
        entry.id
    )
}

/// 注入块的开标签前缀（正文里出现它就得中和）。
const OPENING_TAG: &str = "<memory_index";

/// 注入块的闭合标签。
const CLOSING_TAG: &str = "</memory_index>";

/// 中和块标签串：`</memory_index>` → `<\/memory_index`、`<memory_index` → `\<memory_index`。
///
/// 只加反斜杠而不删字 —— 原文仍读得懂，但不再构成标签、建不出新边界（块边界只能由渲染器
/// 产出）。两个模式的第一个字符不同（`</` vs `<m`）、互不包含，故替换顺序无关。
pub(crate) fn neutralize_tags(text: &str) -> String {
    text.replace(CLOSING_TAG, "<\\/memory_index>")
        .replace(OPENING_TAG, "\\<memory_index")
}

/// 磁盘行：形状同 [`render_line`]，但**不中和**块标签串，有 `source` 时追加 ` {src:…}`。
///
/// 两个函数分开是因为**同一份条目在真值与派生物里的形状不同**（设计 §4.5）：
/// 磁盘保留回溯用的会话 id，索引不带它。`id` 的前提同 [`render_line`]；写入路径由
/// [`crate::store::MemoryStore`] 的 `is_valid_id` 检查把关。
pub fn render_disk_line(entry: &MemoryEntry) -> String {
    debug_assert!(
        is_valid_id(&entry.id),
        "render_disk_line 收到不合法 id：{:?}",
        entry.id
    );
    match &entry.source {
        Some(source) => format!("{} {{src:{}}}", disk_body(entry), source),
        None => disk_body(entry),
    }
}

/// 磁盘行的正文部分：与 [`render_line`] 同形但**不中和**标签串 —— 磁盘真值必须是用户原话。
fn disk_body(entry: &MemoryEntry) -> String {
    format!("- {} ({})", normalize_text(&entry.text), entry.id)
}

/// 解析一行；**坏行返回 `None`**，由调用方静默丢弃（同 `skills::scan` 的降级取向）。
///
/// 行尾 `{src:…}` 可选；不是 `{src:…}` 形状的尾部花括号按**正文的一部分**处理，
/// 不因此丢行（手写的正文可以以 `}` 结尾）。
///
/// 返回的正文是 [`normalize_text`] 之后的形态（手写文件里的多空白仍解得出），因此
/// 往返成立的前提是「输入条目已规范化」；`id` 不合法（含空格/控制字符）⇒ `None`。
pub fn parse_line(line: &str) -> Option<MemoryEntry> {
    let line = line.trim();
    let rest = line.strip_prefix("- ")?;

    let (rest, source) = match strip_src_suffix(rest) {
        SrcSuffix::None => (rest, None),
        SrcSuffix::Some(text, source) => (text, Some(source)),
        SrcSuffix::Malformed => return None,
    };

    let open = rest.rfind(" (")?;
    let id = rest[open + 2..].strip_suffix(')')?;
    if !is_valid_id(id) {
        return None;
    }

    let text = normalize_text(&rest[..open]);
    if text.is_empty() {
        return None;
    }
    Some(MemoryEntry {
        id: id.to_string(),
        text,
        source,
    })
}

enum SrcSuffix<'a> {
    None,
    Some(&'a str, String),
    Malformed,
}

/// 切掉行尾的 `{src:…}`（含它前面的一个空格）。
fn strip_src_suffix(rest: &str) -> SrcSuffix<'_> {
    let Some(without_brace) = rest.strip_suffix('}') else {
        return SrcSuffix::None;
    };
    let Some(open) = without_brace.rfind('{') else {
        return SrcSuffix::None;
    };
    let Some(value) = without_brace[open + 1..].strip_prefix("src:") else {
        return SrcSuffix::None;
    };
    if value.is_empty() || value.bytes().any(|b| b.is_ascii_whitespace() || b == b'{') {
        return SrcSuffix::Malformed;
    }
    match without_brace[..open].strip_suffix(' ') {
        Some(text) => SrcSuffix::Some(text, value.to_string()),
        None => SrcSuffix::Malformed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 行格式往返：`render_disk_line` 的输出能被 `parse_line` 解回等价条目（`source` 两种形态）。
    #[test]
    fn disk_line_round_trips_through_parse_line() {
        for entry in [
            MemoryEntry::new(
                "build-script",
                "构建一律用 ./scripts/cargo-build.sh，别用裸 cargo",
            ),
            MemoryEntry::new("reply-lang", "用户偏好中文回复，代码标识符用英文")
                .with_source("1792937107_804558667"),
        ] {
            let line = render_disk_line(&entry);
            assert_eq!(parse_line(&line), Some(entry.clone()), "line = {line:?}");
        }
    }

    /// 注入块行 (`render_line`) **不带** `source`，也照样能解回无 `source` 的条目。
    #[test]
    fn block_line_round_trips_without_source() {
        let entry = MemoryEntry::new("reply-lang", "用户偏好中文回复，代码标识符用英文")
            .with_source("1792937107_804558667");
        let line = render_line(&entry);
        assert_eq!(line, "- 用户偏好中文回复，代码标识符用英文 (reply-lang)");
        assert_eq!(
            parse_line(&line),
            Some(MemoryEntry::new(entry.id, entry.text))
        );
    }

    /// 设计 §1.1 的磁盘样例逐字节可解 —— 含 `{src:…}` 与不含两种。
    #[test]
    fn parses_design_sample_lines() {
        let entry = parse_line(
            "- 构建一律用 ./scripts/cargo-build.sh，别用裸 cargo (build-script) \
             {src:1792932063_603511477}",
        )
        .expect("样例行应可解析");
        assert_eq!(entry.id, "build-script");
        assert_eq!(
            entry.text,
            "构建一律用 ./scripts/cargo-build.sh，别用裸 cargo"
        );
        assert_eq!(entry.source.as_deref(), Some("1792932063_603511477"));

        let entry = parse_line("- 构建一律用 ./scripts/cargo-build.sh (build-script)").unwrap();
        assert_eq!(entry.source, None);
    }

    /// `source` 只存不渲的反面：磁盘行里有它，且 `parse_line` 能取回来。
    #[test]
    fn disk_line_keeps_source() {
        let entry = MemoryEntry::new("x", "正文").with_source("1792932063_603511477");
        assert_eq!(
            render_disk_line(&entry),
            "- 正文 (x) {src:1792932063_603511477}"
        );
        assert_eq!(render_line(&entry), "- 正文 (x)");
    }

    /// 坏行丢弃：`""` / `"乱码"` / `"- 没有括号"` / `"- x (bad id!)"` ⇒ `None`。
    #[test]
    fn bad_lines_are_dropped() {
        for line in [
            "",
            "乱码",
            "- 没有括号",
            "- x (bad id!)",
            "-  (only-id)",
            "- text ()",
            "- text (id) {src:}",
            "- text (id) {src:has space}",
        ] {
            assert_eq!(parse_line(line), None, "line = {line:?}");
        }
    }

    /// 尾部 `{…}` 不是 `src:` 形状 ⇒ 按正文处理，不因此丢行。
    #[test]
    fn unknown_trailing_brace_is_text() {
        let entry = parse_line("- 配置里写 {\"a\": 1} (json-ish)").unwrap();
        assert_eq!(entry.text, "配置里写 {\"a\": 1}");
        assert_eq!(entry.id, "json-ish");
        assert_eq!(entry.source, None);
    }

    /// `normalize_text`：换行/制表符/控制字符 → 空格，连续空白折叠，去首尾。
    #[test]
    fn normalize_text_folds_to_single_line() {
        assert_eq!(normalize_text("  a\n\tb \r\n c  "), "a b c");
        assert_eq!(normalize_text("a\u{0}\u{1}b"), "a b");
        assert_eq!(normalize_text("正文"), "正文");
        assert_eq!(normalize_text("   "), "");
    }

    /// `parse_line` 也会折行：手写文件里的多空白行仍解得出单行正文。
    #[test]
    fn parse_line_normalizes_text() {
        let entry = parse_line("- a\t\tb (id)").unwrap();
        assert_eq!(entry.text, "a b");
    }

    /// `id` 合法性：括号/空格/空白/控制字符都不合法。
    #[test]
    fn id_shape() {
        assert!(is_valid_id("build-script"));
        assert!(is_valid_id("a.b_c-1"));
        assert!(!is_valid_id(""));
        assert!(!is_valid_id("bad id"));
        assert!(!is_valid_id("bad(id)"));
        assert!(!is_valid_id("bad\nid"));
        assert!(!is_valid_id(" id"));
        assert!(!is_valid_id("id "));
    }

    /// 往返只对已规范化的条目成立；带首尾空白的正文读回折叠形态（文档化的行为）。
    #[test]
    fn round_trip_holds_for_normalized_entries() {
        let entry = MemoryEntry::new("x", "前后空白");
        assert_eq!(parse_line(&render_disk_line(&entry)), Some(entry));

        let unnormalized = MemoryEntry::new("x", "  前后空白  ");
        assert_eq!(
            parse_line(&render_disk_line(&unnormalized)),
            Some(MemoryEntry::new("x", "前后空白"))
        );
    }
}
