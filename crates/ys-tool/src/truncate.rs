//! 本模块只算「取哪些行」，文案一律由调用方拼；head 的单行成本不含换行且至少留 1 行，tail 含换行且可为 0 行 —— 两者刻意不同，勿统一。

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// 输出保留的最大行数（与 read / bash 一致）。
pub const MAX_LINES: usize = 2000;
/// 输出保留的最大字节数（与 read / bash 一致）。
pub const MAX_BYTES: usize = 50 * 1024;
/// grep 单行渲染的最大字符数。
pub const GREP_MAX_LINE_CHARS: usize = 500;
/// `read` 的默认单次结果字节预算；**必须大于 `SOFT_RESULT_BYTES`**，否则软提示分支对 `read` 成死代码。
pub const READ_RESULT_BUDGET_BYTES: usize = 16 * 1024;

/// **软阈值**：单条结果达到此字节数即提醒模型收窄；**不改变内容**，只影响是否附提示。
pub const SOFT_RESULT_BYTES: usize = 8 * 1024;

/// 撞上的上限种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// 行数上限先命中。
    Lines,
    /// 字节上限先命中。
    Bytes,
}

/// 一次截断的结果。`content` **不含任何通知文案** —— 由调用方自行拼接。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truncation {
    /// 保留下来的内容（已按 `\n` 连接，不带尾随换行）。
    pub content: String,
    /// 撞上的上限；`None` 表示**未被截断**（全部保留）。
    pub hit: Option<Limit>,
    /// 输入的总行数。
    pub total_lines: usize,
    /// 实际保留的行数。`total_lines - shown_lines` 即被丢弃的行数。
    pub shown_lines: usize,
}

impl Truncation {
    /// 未被截断时构造结果。
    fn intact(content: String, total_lines: usize) -> Self {
        Self {
            content,
            hit: None,
            total_lines,
            shown_lines: total_lines,
        }
    }
}

/// 头截断，作用于**已渲染**的行切片；字节按 `line.len()` 累加（**不含**换行），且至少保留 1 行。
pub fn head_lines<S: AsRef<str>>(lines: &[S], max_lines: usize, max_bytes: usize) -> Truncation {
    let total_lines = lines.len();
    let mut shown_lines = 0usize;
    let mut bytes = 0usize;
    let mut stop = None;

    for line in lines {
        let rendered = line.as_ref();
        // 首行无条件保留；之后任一行放不下就停（严格大于，与 read 一致）。
        if shown_lines > 0 && bytes + rendered.len() > max_bytes {
            stop = Some(Limit::Bytes);
            break;
        }
        bytes += rendered.len();
        shown_lines += 1;
        if shown_lines >= max_lines {
            break;
        }
    }

    // 只有真的丢了行才算「截断」。行数恰好等于 max_lines 时循环也在此收尾，此时 hit 应为 None。
    let hit = if shown_lines < total_lines {
        Some(stop.unwrap_or(Limit::Lines))
    } else {
        None
    };

    let mut content = String::with_capacity(bytes);
    for (i, line) in lines[..shown_lines].iter().enumerate() {
        if i > 0 {
            content.push('\n');
        }
        content.push_str(line.as_ref());
    }

    Truncation {
        content,
        hit,
        total_lines,
        shown_lines,
    }
}

/// 头截断的 `&str` 包装：按 `lines()` 切分后交给 [`head_lines`]（字节规则相同）。
pub fn head(text: &str, max_lines: usize, max_bytes: usize) -> Truncation {
    let lines: Vec<&str> = text.lines().collect();
    head_lines(&lines, max_lines, max_bytes)
}

/// 尾截断：单行成本 `line.len() + 1`（**含**换行），可为 0 行；全放得下时原样返回（保留尾随换行）。
pub fn tail(text: &str, max_lines: usize, max_bytes: usize) -> Truncation {
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();

    // 快路径：整体都放得下 → 原样返回（保留尾随换行）。
    if total_lines <= max_lines && text.len() <= max_bytes {
        return Truncation::intact(text.to_string(), total_lines);
    }

    // 从尾往前数，看多少行能放进字节预算。
    let mut byte_count = 0usize;
    let mut byte_start = total_lines;
    for i in (0..total_lines).rev() {
        let line_len = lines[i].len() + 1; // +1 计入换行符
        if byte_count + line_len > max_bytes {
            break;
        }
        byte_count += line_len;
        byte_start = i;
    }

    // 再叠加行数上限，两者取更靠后的起点。
    let line_start = total_lines.saturating_sub(max_lines);
    // 字节起点更靠后 ⇒ 字节是约束；否则行数是约束（两者同界时报 Bytes，纯信息性）。
    let hit = if byte_start >= line_start {
        Limit::Bytes
    } else {
        Limit::Lines
    };
    let start = byte_start.max(line_start);

    Truncation {
        content: lines[start..].join("\n"),
        hit: Some(hit),
        total_lines,
        shown_lines: total_lines - start,
    }
}

/// 头尾混合截断的结果：**不含任何通知文案**（文案由调用方拼 —— 与本模块既有分工一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadTail {
    /// 头部内容：源文本的前若干行（行间以 `\n` 连接，不带尾随换行）。
    pub head: String,
    /// 尾部内容：源文本的后若干行（行间以 `\n` 连接，不带尾随换行）。
    pub tail: String,
    /// 被跳过的行数（既不在头部、也不在尾部的行）。
    pub omitted_lines: usize,
    /// 源文本中**未出现在展示内容里**的字节数；恒等式 `omitted_bytes + head.len() + tail.len() == 源文本字节数`。
    pub omitted_bytes: usize,
    /// 源文本的总行数。
    pub total_lines: usize,
    /// 实际展示的行数（头部 + 尾部）。
    pub shown_lines: usize,
}

/// 头尾混合截断：头尾不重叠、预算不放宽；首行放不进头部预算时给出**字符边界安全**的前缀。
pub fn head_tail(text: &str, max_lines: usize, max_bytes: usize, head_bytes: usize) -> HeadTail {
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();

    // 整体放得下 ⇒ 原样返回：头部即全文、尾部为空，跳过量恒为 0。
    if total_lines <= max_lines && text.len() <= max_bytes {
        return HeadTail {
            head: text.to_string(),
            tail: String::new(),
            omitted_lines: 0,
            omitted_bytes: 0,
            total_lines,
            shown_lines: total_lines,
        };
    }

    // 头部预算不得越过总预算 —— 越界即等于放宽预算。
    let head_budget = head_bytes.min(max_bytes);
    let tail_budget = max_bytes - head_budget;

    // 行数预算按字节份额等比分摊：头尾各得与自身字节份额相称的行数。
    let head_line_budget = max_lines
        .saturating_mul(head_budget)
        .checked_div(max_bytes)
        .unwrap_or(0);
    let tail_line_budget = max_lines - head_line_budget;

    // 尾部先定：尾部的起点即头部的可用区间上界 ⇒ 头尾绝不重叠。
    let tail_trunc = tail(text, tail_line_budget, tail_budget);
    let tail_start = total_lines - tail_trunc.shown_lines;

    // 头部只能在尾部起点之前取行。
    let head_line_cap = head_line_budget.min(tail_start);
    let head_trunc = head_lines(&lines[..tail_start], head_line_cap, head_budget);
    // `head_lines` 的「首行无条件保留」在行数预算为 0 时会让头部多出一行 ⇒ 这里再收一道。
    let head_shown = trim_head_to_budget(
        &lines,
        head_trunc.shown_lines.min(head_line_cap),
        head_budget,
    );

    // 首行放不进头部预算 ⇒ 头部给出该行的一个前缀（不切碎多字节字符）。
    let head_is_prefix = head_shown == 0 && head_line_cap >= 1;
    let head = if head_is_prefix {
        prefix_within_budget(lines[0], head_budget).to_string()
    } else {
        lines[..head_shown].join("\n")
    };
    // 前缀只覆盖**首行的一部分** ⇒ 该行仍算「已展示」（跳过量按**字节**记）。
    let head_lines_shown = if head_is_prefix { 1 } else { head_shown };

    // 跳过量 = 源文本字节数 − 展示内容字节数（展示内容 = 头 + 尾，两段互不重叠）。
    let omitted_bytes = text
        .len()
        .saturating_sub(head.len() + tail_trunc.content.len());

    HeadTail {
        head,
        tail: tail_trunc.content,
        omitted_lines: tail_start - head_lines_shown,
        omitted_bytes,
        total_lines,
        shown_lines: head_lines_shown + tail_trunc.shown_lines,
    }
}

/// 流式读文件头尾有限字节：结果与「整份读进来再调 [`head_tail`]」逐字段相同，内存只驻留头尾预算。
pub fn read_head_tail(
    path: &Path,
    max_lines: usize,
    max_bytes: usize,
    head_bytes: usize,
) -> io::Result<HeadTail> {
    let (total_lines, total_bytes) = scan_lines_and_bytes(path)?;
    head_tail_of(
        path,
        total_lines,
        total_bytes,
        max_lines,
        max_bytes,
        head_bytes,
    )
}

/// 已数完行与字节后的主体：预算算式与 [`head_tail`] 逐行一致，只是两段从文件读。
fn head_tail_of(
    path: &Path,
    total_lines: usize,
    total_bytes: usize,
    max_lines: usize,
    max_bytes: usize,
    head_bytes: usize,
) -> io::Result<HeadTail> {
    // 全放得下 ⇒ 与 `head_tail` 的快路径同形：头部即全文，跳过量恒为 0。
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return Ok(HeadTail {
            head: std::fs::read_to_string(path)?,
            tail: String::new(),
            omitted_lines: 0,
            omitted_bytes: 0,
            total_lines,
            shown_lines: total_lines,
        });
    }

    let head_budget = head_bytes.min(max_bytes);
    let tail_budget = max_bytes - head_budget;
    let head_line_budget = max_lines
        .saturating_mul(head_budget)
        .checked_div(max_bytes)
        .unwrap_or(0);
    let tail_line_budget = max_lines - head_line_budget;

    let mut file = File::open(path)?;
    // 尾部先定：尾部的起点即头部可用的行数上界 ⇒ 头尾绝不重叠。
    let tail_lines = read_tail_lines(&mut file, total_bytes as u64, tail_budget)?;
    let tail_trunc = tail_of_lines(&tail_lines, total_lines, tail_line_budget);
    let tail_start = total_lines - tail_trunc.shown_lines;

    let head_line_cap = head_line_budget.min(tail_start);
    let head_snippet = read_head_lines(&mut file, head_line_cap, head_budget)?;
    let head_refs: Vec<&str> = head_snippet.iter().map(String::as_str).collect();
    let head_trunc = head_lines(&head_refs, head_line_cap, head_budget);
    let head_shown = trim_head_to_budget(
        &head_refs,
        head_trunc.shown_lines.min(head_line_cap),
        head_budget,
    );

    let head_is_prefix = head_shown == 0 && head_line_cap >= 1;
    let head = if head_is_prefix {
        prefix_within_budget(head_refs[0], head_budget).to_string()
    } else {
        head_refs[..head_shown].join("\n")
    };
    let head_lines_shown = if head_is_prefix { 1 } else { head_shown };
    let omitted_bytes = total_bytes.saturating_sub(head.len() + tail_trunc.content.len());

    Ok(HeadTail {
        head,
        tail: tail_trunc.content,
        omitted_lines: tail_start - head_lines_shown,
        omitted_bytes,
        total_lines,
        shown_lines: head_lines_shown + tail_trunc.shown_lines,
    })
}

/// 流式数行与总字节（内存 O(1)）：行数口径同 `str::lines()`，同时校验 UTF-8（错同 `read_to_string`）。
fn scan_lines_and_bytes(path: &Path) -> io::Result<(usize, usize)> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut buf = [0u8; 64 * 1024];
    let (mut newlines, mut total) = (0usize, 0usize);
    let mut last = 0u8;
    // 块边界可能切碎多字节序列 ⇒ 至多留 3 字节到下一块一起校验。
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n;
        newlines += buf[..n].iter().filter(|&&b| b == b'\n').count();
        last = buf[n - 1];
        carry.extend_from_slice(&buf[..n]);
        let incomplete = match std::str::from_utf8(&carry) {
            Ok(_) => None,
            Err(e) if e.error_len().is_none() => Some(e.valid_up_to()),
            Err(_) => return Err(invalid_utf8()),
        };
        match incomplete {
            None => carry.clear(),
            Some(at) => {
                carry.drain(..at);
            }
        };
    }
    if !carry.is_empty() {
        return Err(invalid_utf8());
    }
    // 末尾无 `\n` 的片段也算一行；空文件 0 行。
    let total_lines = if total > 0 && last != b'\n' {
        newlines + 1
    } else {
        newlines
    };
    Ok((total_lines, total))
}

/// 读头部至多 `want` 行（先回到文件头），累计内容字节越过头预算即停（多读的那一行是余量）。
fn read_head_lines(file: &mut File, want: usize, budget: usize) -> io::Result<Vec<String>> {
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::new(file);
    let mut lines: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    let mut buf = String::new();
    while lines.len() < want {
        buf.clear();
        if reader.read_line(&mut buf)? == 0 {
            break;
        }
        // 去掉行尾换行与 `\r\n` 的 `\r`；无 `\n` 收尾的片段不动 `\r`（同 `str::lines()`）。
        let line = match buf.strip_suffix('\n') {
            Some(rest) => rest.strip_suffix('\r').unwrap_or(rest),
            None => &buf,
        };
        bytes += line.len();
        lines.push(line.to_string());
        if bytes > budget {
            break;
        }
    }
    Ok(lines)
}

/// 从文件尾读完整行：返回能放进 `budget` 的最后若干行；不足则扩块重读（内存 O(预算) + 余量）。
fn read_tail_lines(file: &mut File, file_len: u64, budget: usize) -> io::Result<Vec<String>> {
    let mut chunk = (budget + 8 * 1024).min(file_len.max(1) as usize);
    loop {
        let from = file_len.saturating_sub(chunk as u64);
        let mut buf = vec![0u8; (file_len - from) as usize];
        file.seek(SeekFrom::Start(from))?;
        file.read_exact(&mut buf)?;
        // 起点落在行中间 ⇒ 丢掉那半个行，只在完整行上判定。
        let start = if from == 0 {
            0
        } else {
            match buf.iter().position(|&b| b == b'\n') {
                Some(at) => at + 1,
                None => {
                    chunk = chunk.saturating_mul(2);
                    continue;
                }
            }
        };
        let text = std::str::from_utf8(&buf[start..]).map_err(|_| invalid_utf8())?;
        let (fits, bounded) = tail_fit_lines(text, budget);
        // 未撞上限且还没读到文件头 ⇒ 更前面的行可能放得下，扩块重读。
        if bounded || from == 0 {
            return Ok(fits);
        }
        chunk = chunk.saturating_mul(2);
    }
}

/// 从尾往前收行，成本口径同 [`tail`]（单行含换行）；`bounded` 表示已撞到上限（含已到文件头）。
fn tail_fit_lines(text: &str, budget: usize) -> (Vec<String>, bool) {
    let lines: Vec<&str> = text.lines().collect();
    let mut used = 0usize;
    let mut take = 0usize;
    let mut bounded = false;
    for line in lines.iter().rev() {
        let cost = line.len() + 1;
        if used + cost > budget {
            bounded = true;
            break;
        }
        used += cost;
        take += 1;
    }
    let from = lines.len() - take;
    (
        lines[from..].iter().map(|s| s.to_string()).collect(),
        bounded,
    )
}

/// 尾段判定直接作用在行列表上：行数闸与 [`tail`] 同口径，字节闸已由 [`tail_fit_lines`] 施加；`join` 只产出 `content`。
fn tail_of_lines(lines: &[String], total_lines: usize, max_lines: usize) -> Truncation {
    let byte_start = total_lines.saturating_sub(lines.len());
    let line_start = total_lines.saturating_sub(max_lines);
    let start = byte_start.max(line_start);
    let hit = if byte_start >= line_start {
        Limit::Bytes
    } else {
        Limit::Lines
    };
    Truncation {
        content: lines[start - byte_start..].join("\n"),
        hit: Some(hit),
        total_lines,
        shown_lines: total_lines - start,
    }
}

/// 与 `read_to_string` 的非法 UTF-8 同种的错误。
fn invalid_utf8() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "stream did not contain valid UTF-8",
    )
}

/// 取文本的**前缀**：长度不超过 `budget` 字节，切点回退到字符边界以免切碎多字节字符。
fn prefix_within_budget(text: &str, budget: usize) -> &str {
    if text.len() <= budget {
        return text;
    }
    let mut end = budget;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// 把头部行数收到**拼装后**的字节预算之内 —— `head_lines` 的字节口径不含行间换行。
fn trim_head_to_budget(lines: &[&str], shown_lines: usize, budget: usize) -> usize {
    let mut content_bytes = 0usize;
    for (index, line) in lines.iter().take(shown_lines).enumerate() {
        content_bytes += line.len();
        // 拼装前 `index + 1` 行的字节 = 各行内容之和 + 行间分隔符（`index` 个）。
        if content_bytes + index > budget {
            return index;
        }
    }
    shown_lines
}

/// 单行截断：按**字符**（非字节）保留前 `max_chars` 个，不切碎 UTF-8 也不追加省略号。
pub fn line(text: &str, max_chars: usize) -> (Cow<'_, str>, bool) {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => (Cow::Owned(text[..idx].to_string()), true),
        None => (Cow::Borrowed(text), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    /// 生成 `n` 行、每行恰好 `width` 个 ASCII 字符，且逐行内容可辨识（便于断言起点）。
    fn lines_of(n: usize, width: usize) -> Vec<String> {
        (0..n).map(|i| format!("{i:0width$}")).collect()
    }

    /// **不变式**：`read` 的预算必须**大于**软阈值，否则软提示分支不可达。
    #[test]
    fn read_budget_exceeds_soft_threshold() {
        // 三个操作数都是编译期常量 ⇒ 用 `const { assert!(..) }` 避开 `clippy::assertions_on_constants`。
        const {
            assert!(
                READ_RESULT_BUDGET_BYTES > SOFT_RESULT_BYTES,
                "read 预算必须大于软阈值，否则软提示分支不可达"
            );
            assert!(
                READ_RESULT_BUDGET_BYTES <= MAX_BYTES,
                "read 预算不得宽于硬闸门"
            );
        }
    }

    /// 不变式：软阈值必须**小于**硬闸门，否则「先提示、后截断」的两段语义会塌成一段。
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn soft_result_bytes_is_below_hard_cap() {
        assert!(
            SOFT_RESULT_BYTES < MAX_BYTES,
            "软阈值({SOFT_RESULT_BYTES}) 必须小于硬闸门({MAX_BYTES})"
        );
    }

    // ---------- head_lines / head：单行成本 = `line.len()`（不含换行），至少保留 1 行 ----------

    #[test]
    fn head_lines_byte_limit_is_the_constraint() {
        // 5 行 × 10 字节；行数闸（10）远未触及 ⇒ 只有字节闸能截断。
        let lines = lines_of(5, 10);
        let t = head_lines(&lines, 10, 30);

        // 30 = 10 + 10 + 10，第 4 行放不下（40 > 30）。
        assert_eq!(t.total_lines, 5);
        assert_eq!(t.shown_lines, 3);
        assert_eq!(t.hit, Some(Limit::Bytes));
        assert_eq!(t.content, lines[..3].join("\n"));
    }

    #[test]
    fn head_lines_keeps_first_line_even_when_over_byte_budget() {
        // 首行 100 字节 > max_bytes(10)，仍必须出 1 行（对齐 read.rs 的 `!output_lines.is_empty()`）。
        let big = "x".repeat(100);
        let lines = vec![big.clone(), "b".to_string()];
        let t = head_lines(&lines, 10, 10);

        assert_eq!(t.shown_lines, 1);
        assert_eq!(t.content, big);
        assert_eq!(t.hit, Some(Limit::Bytes));

        // 变异：把 `shown_lines > 0 &&` 去掉 → 首行被预算挡掉，shown_lines 变 0 → 红。
    }

    #[test]
    fn head_lines_zero_byte_budget_still_keeps_one_line() {
        // 边界：字节预算为 0 时，「至少一行」规则仍然成立。
        let lines = lines_of(2, 1);
        let t = head_lines(&lines, 10, 0);

        assert_eq!(t.shown_lines, 1);
        assert_eq!(t.total_lines, 2);
        assert_eq!(t.hit, Some(Limit::Bytes));
    }

    #[test]
    fn head_lines_byte_limit_uses_real_constants() {
        // 4 行（< MAX_LINES）× 30000 字节（总量 > MAX_BYTES）⇒ 字节闸生效，只留首行。
        let lines = vec!["a".repeat(30_000); 4];
        let t = head_lines(&lines, MAX_LINES, MAX_BYTES);

        assert_eq!(t.shown_lines, 1);
        assert_eq!(t.hit, Some(Limit::Bytes));
        assert!(t.content.len() <= MAX_BYTES, "保留内容不得超过字节预算");
    }

    #[test]
    fn head_lines_exact_line_limit_is_not_truncation() {
        // 行数恰好等于 max_lines → 全部保留，hit 必须是 None（不能误报 Lines）。
        let lines = lines_of(3, 4);
        let t = head_lines(&lines, 3, 1_000);

        assert_eq!(t.total_lines, 3);
        assert_eq!(t.shown_lines, 3);
        assert_eq!(t.hit, None);
        assert_eq!(t.content, lines.join("\n"));

        // 变异：`if shown_lines < total_lines` 的守卫去掉（无条件 `Some(...)`）→ 此处 hit 变 Some → 红。
    }

    #[test]
    fn head_lines_line_limit_is_the_constraint() {
        // 字节预算极大（实际只用了 20 字节）⇒ 只有行数闸生效。
        let lines = lines_of(5, 10);
        let t = head_lines(&lines, 2, 1_000);

        assert_eq!(t.total_lines, 5);
        assert_eq!(t.shown_lines, 2);
        assert_eq!(
            t.hit,
            Some(Limit::Lines),
            "行数闸命中时 stop 为 None，回退 Lines"
        );
        assert_eq!(t.content, lines[..2].join("\n"));

        // 变异：`stop.unwrap_or(Limit::Lines)` 改成 `unwrap_or(Limit::Bytes)` → 红。
    }

    #[test]
    fn head_lines_empty_slice() {
        let lines: Vec<String> = Vec::new();
        let t = head_lines(&lines, 10, 10);

        assert_eq!(t.total_lines, 0);
        assert_eq!(t.shown_lines, 0);
        assert_eq!(t.hit, None, "空输入不是截断");
        assert_eq!(t.content, "");
    }

    #[test]
    fn head_splits_text_on_newlines() {
        // `head` = `head_lines(text.lines())`：尾随换行不产生空行，输出也不带尾随换行。
        let t = head("a\nb\nc\n", 2, 1_000);

        assert_eq!(t.total_lines, 3);
        assert_eq!(t.shown_lines, 2);
        assert_eq!(t.hit, Some(Limit::Lines));
        assert_eq!(t.content, "a\nb");
    }

    // ---------- tail：单行成本 = `line.len() + 1`（含换行），可以为 0 行 ----------

    #[test]
    fn tail_byte_limit_is_the_constraint() {
        // 关键用例：40 字节/行 ⇒ 每行成本 41 ⇒ 真正卡住的是**字节**而非行数。
        let lines = lines_of(3_000, 40);
        let text = lines.join("\n");
        let t = tail(&text, MAX_LINES, MAX_BYTES);

        assert_eq!(t.total_lines, 3_000);
        assert_eq!(
            t.shown_lines, 1_248,
            "51200 / 41 = 1248（41 = 40 字节 + 换行）"
        );
        assert_eq!(
            t.hit,
            Some(Limit::Bytes),
            "字节起点比行数起点更靠后 ⇒ 字节是约束"
        );
        assert_eq!(t.content.lines().count(), 1_248);
        assert_eq!(
            t.content.lines().next(),
            Some(lines[1_752].as_str()),
            "起点应为 3000-1248"
        );
        assert_eq!(t.content.lines().last(), Some(lines[2_999].as_str()));
        assert!(!t.content.ends_with('\n'), "慢路径 join 不带尾随换行");
    }

    #[test]
    fn tail_line_limit_is_the_constraint() {
        // 10 行共 20 字节，字节预算 1024 ⇒ 只有行数闸生效。
        let t = tail("a\nb\nc\nd\ne\nf\ng\nh\ni\nj", 3, 1_024);

        assert_eq!(t.total_lines, 10);
        assert_eq!(t.shown_lines, 3);
        assert_eq!(t.hit, Some(Limit::Lines));
        assert_eq!(t.content, "h\ni\nj");

        // 变异：`start = byte_start.max(line_start)` 改成 `byte_start` → 起点变 0 → 红。
    }

    #[test]
    fn tail_intact_fast_path_keeps_trailing_newline() {
        // 快路径：整体放得下 ⇒ 原样返回，**保留尾随换行**（与慢路径的 join 不同）。
        let t = tail("abc\ndef\n", 5, 1_024);

        assert_eq!(t.content, "abc\ndef\n");
        assert_eq!(t.hit, None);
        assert_eq!(t.total_lines, 2);
        assert_eq!(t.shown_lines, 2);
    }

    #[test]
    fn tail_empty_input() {
        let t = tail("", 10, 1_024);

        assert_eq!(t.content, "");
        assert_eq!(t.hit, None);
        assert_eq!(t.total_lines, 0);
        assert_eq!(t.shown_lines, 0);
    }

    #[test]
    fn tail_line_over_byte_budget_gives_zero_lines() {
        // 尾行 50 字节、预算正好 50：单行成本 51（含换行）⇒ 一行都放不下。
        let text = format!("a\n{}", "x".repeat(50));
        let t = tail(&text, 10, 50);

        assert_eq!(t.total_lines, 2);
        assert_eq!(
            t.shown_lines, 0,
            "tail 可以为 0 行（head 的「至少 1 行」不适用于此）"
        );
        assert_eq!(t.hit, Some(Limit::Bytes));
        assert_eq!(t.content, "");

        // 变异：`len() + 1` 改成 `len()` → 50 <= 50 放得下 → shown_lines 变 1 → 红。
    }

    // ---------- head_tail：头尾混合，头尾不重叠，跳过段必须报出 ----------

    #[test]
    fn head_tail_short_text_is_intact() {
        let text = "第一行\n第二行\n第三行";
        let t = head_tail(text, MAX_LINES, MAX_BYTES, MAX_BYTES / 4);

        assert_eq!(t.omitted_lines, 0, "短文本不应有跳过行");
        assert_eq!(t.omitted_bytes, 0, "短文本不应有跳过字节");
        assert_eq!(t.total_lines, 3);
        assert_eq!(t.shown_lines, 3);

        let joined = t.head.clone() + &t.tail;
        assert_eq!(joined, text, "头尾拼起来必须等于原文");

        // 变异：短文本也走切分路径（早退分支去掉）⇒ omitted_bytes 不再为 0 ⇒ 红。
    }

    #[test]
    fn head_tail_empty_input() {
        let t = head_tail("", MAX_LINES, MAX_BYTES, MAX_BYTES / 4);

        assert_eq!(t.head, "");
        assert_eq!(t.tail, "");
        assert_eq!(t.omitted_lines, 0);
        assert_eq!(t.omitted_bytes, 0);
        assert_eq!(t.total_lines, 0);
        assert_eq!(t.shown_lines, 0);
    }

    #[test]
    fn head_tail_is_reachable_from_crate_root() {
        // `lib.rs` 以 `pub use truncate::*;` 导出 ⇒ crate 根路径必须可用。
        let t = crate::head_tail("a\nb", 10, 100, 50);

        assert_eq!(t.total_lines, 2);
        assert_eq!(t.head, "a\nb");
        assert_eq!(t.tail, "");
    }

    #[test]
    fn head_tail_long_text_splits_budget_and_reports_omission() {
        // 3000 行 × 40 字节 ⇒ 源文本 122999 字节，远超 50 KiB 预算。
        let lines = lines_of(3_000, 40);
        let text = lines.join("\n");
        let head_budget = MAX_BYTES / 4;
        let t = head_tail(&text, MAX_LINES, MAX_BYTES, head_budget);

        // 预算不放宽：头尾内容之和不得超过总字节预算。
        assert!(
            t.head.len() + t.tail.len() <= MAX_BYTES,
            "头尾合计 {} 字节，超出预算 {}",
            t.head.len() + t.tail.len(),
            MAX_BYTES
        );
        assert!(
            t.head.len() <= head_budget,
            "头部 {} 字节，超出分给它的预算 {}",
            t.head.len(),
            head_budget
        );
        assert!(
            t.tail.len() <= MAX_BYTES - head_budget,
            "尾部 {} 字节，超出剩余预算 {}",
            t.tail.len(),
            MAX_BYTES - head_budget
        );

        // 预算切分生效：尾部吃掉 38400 / 41 = 936 行，头部吃掉 (12800 - 312) / 41 ≈ 312 行。
        assert_eq!(t.tail.lines().count(), 936, "尾部的行数由尾部字节预算决定");
        assert_eq!(t.head.lines().count(), 312, "头部的行数由头部字节预算决定");

        // 头尾不得重叠。
        let head_last = t.head.lines().last().unwrap();
        let tail_first = t.tail.lines().next().unwrap();
        let head_last_index = lines.iter().position(|l| l.as_str() == head_last).unwrap();
        let tail_first_index = lines.iter().position(|l| l.as_str() == tail_first).unwrap();
        assert!(
            head_last_index < tail_first_index,
            "头部末行必须在尾部首行之前"
        );

        // 跳过量必须**等于源文本里没出现在展示内容中的字节**（按源文本独立重算）。
        let skipped: usize = lines[head_last_index + 1..tail_first_index]
            .iter()
            .map(|line| line.len() + 1)
            .sum();
        assert_eq!(t.omitted_lines, tail_first_index - head_last_index - 1);
        assert_eq!(
            t.omitted_bytes,
            skipped + 1,
            "跳过的字节数必须等于源文本里没出现在展示内容中的字节"
        );

        // 恒等式：源文本字节 = 展示内容字节 + 跳过量。
        assert_eq!(
            text.len(),
            t.head.len() + t.omitted_bytes + t.tail.len(),
            "源文本字节必须被展示内容与跳过量完整瓜分"
        );
    }

    #[test]
    fn head_tail_never_exceeds_the_byte_budget() {
        // 单行 100000 字节：整行都放不进任何一份预算 ⇒ 头部给出该行的前缀，尾部让位。
        let text = "x".repeat(100_000);
        let head_budget = MAX_BYTES / 4;
        let t = head_tail(&text, MAX_LINES, MAX_BYTES, head_budget);

        assert!(
            t.head.len() <= head_budget,
            "头部 {} 字节，超出分给它的预算 {}",
            t.head.len(),
            head_budget
        );
        assert_eq!(t.head, "x".repeat(head_budget), "前缀必须落在首行之内");
        assert!(t.tail.is_empty(), "同一行不得同时出现在头与尾");
        assert_eq!(t.total_lines, 1);
        assert_eq!(t.shown_lines, 1, "首行（部分）已出现在展示内容里");
        assert_eq!(t.omitted_lines, 0, "该行已（部分）出现 ⇒ 不算整行被跳过");
        assert_eq!(
            t.omitted_bytes,
            text.len() - head_budget,
            "跳过的字节数必须等于没出现在展示内容里的字节"
        );

        // 恒等式：源文本字节 = 展示内容字节 + 跳过量。
        assert_eq!(text.len(), t.head.len() + t.omitted_bytes + t.tail.len());
    }

    /// 单行超预算时的前缀必须**落在字符边界上** —— 半个多字节字符会让模型看到乱码。
    #[test]
    fn head_tail_gives_a_character_safe_prefix_of_an_oversized_single_line() {
        // 20000 个中文字 = 60000 字节（单行，无换行）⇒ 整行放不进头部预算。
        let text = "中".repeat(20_000);
        let head_budget = MAX_BYTES / 4;
        let t = head_tail(&text, MAX_LINES, MAX_BYTES, head_budget);

        assert!(!t.head.is_empty(), "单行超预算也必须给出前缀");
        assert!(t.head.len() <= head_budget, "前缀不得超过头部预算");
        assert!(!t.head.contains('\u{FFFD}'), "前缀不得切在多字节字符中间");
        assert!(text.starts_with(&t.head), "前缀必须落在首行之内");
        assert_eq!(t.omitted_bytes + t.head.len() + t.tail.len(), text.len());
    }

    /// **尾随换行**没有出现在展示内容里 ⇒ 计入跳过量（源文本按字节记账）。
    #[test]
    fn head_tail_counts_the_trailing_newline_as_omitted() {
        // 5 行 × 8 字节 + 行间换行 + **尾随换行** = 45 字节。
        let lines = lines_of(5, 8);
        let mut text = lines.join("\n");
        text.push('\n');
        let t = head_tail(&text, 2, 24, 12);

        // 跳过量 = 3 个被跳过的行（各 9 字节）+ 头部末行之后的换行符 + 尾随换行。
        assert_eq!(t.omitted_lines, 3);
        assert_eq!(
            t.omitted_bytes, 29,
            "尾随换行必须计入跳过量：3×9 + 1（头后换行）+ 1（尾随换行）"
        );

        // 去掉尾随换行 ⇒ 跳过量恰好少 1 字节（差 1 字节的账目洞）。
        let without = lines.join("\n");
        let t2 = head_tail(&without, 2, 24, 12);
        assert_eq!(t2.omitted_bytes, 28);

        // 恒等式：源文本字节 = 展示内容字节 + 跳过量。
        assert_eq!(text.len(), t.head.len() + t.omitted_bytes + t.tail.len());
        assert_eq!(
            without.len(),
            t2.head.len() + t2.omitted_bytes + t2.tail.len()
        );
    }

    #[test]
    fn head_tail_line_budget_is_not_loosened() {
        // 3000 行 × 4 字节 ⇒ 源文本 14999 字节（< 50 KiB）⇒ 只有行数闸生效。
        let lines = lines_of(3_000, 4);
        let text = lines.join("\n");
        let t = head_tail(&text, MAX_LINES, MAX_BYTES, MAX_BYTES / 4);

        assert_eq!(t.total_lines, 3_000);
        assert_eq!(t.shown_lines, MAX_LINES, "头尾行数之和不得超过行数预算");
        assert_eq!(t.omitted_lines, 1_000, "跳过的行必须被报出");
        assert!(t.omitted_bytes > 0, "跳过的字节必须被报出");

        // 行数预算为 0 ⇒ 一行都不展示（预算不放宽）。
        let t0 = head_tail(&text, 0, MAX_BYTES, MAX_BYTES / 4);
        assert_eq!(t0.shown_lines, 0, "行数预算为 0 ⇒ 不得展示任何行");
        assert_eq!(t0.omitted_lines, 3_000);

        // 变异：行数预算按字节份额拆分这一条去掉（头尾各拿满 max_lines）⇒ 红。
    }

    #[test]
    fn head_tail_keeps_both_ends() {
        // 中间段被跳过，但开头与结尾都留着。
        let lines: Vec<String> = (0..100).map(|i| format!("line{i}")).collect();
        let text = lines.join("\n");
        let t = head_tail(&text, 10, 100, 40);

        assert!(t.head.starts_with("line0"), "开头必须在");
        assert!(t.tail.ends_with("line99"), "结尾必须在");
        assert!(t.omitted_lines > 0, "中间段必须被跳过并报出");

        // 变异：只取尾部（头部恒空）⇒ 开头断言变红。
    }

    // ---------- line：按**字符**截断，不切碎 UTF-8 ----------

    #[test]
    fn line_short_is_borrowed_and_not_truncated() {
        let (out, cut) = line("hello", 10);

        assert!(!cut);
        assert!(
            matches!(out, Cow::Borrowed(_)),
            "未截断时必须借用原串（零分配）"
        );
        assert_eq!(out, "hello");

        // 变异：`None => (Cow::Owned(text.to_string()), false)` → matches! 变红。
    }

    #[test]
    fn line_exact_char_count_is_not_truncated() {
        let (out, cut) = line("abc", 3);

        assert!(!cut);
        assert_eq!(out, "abc");

        // 变异：`nth(max_chars)` 改成 `nth(max_chars - 1)` → 恰好等长也被判截断 → 红。
    }

    #[test]
    fn line_truncates_on_char_boundary_not_byte() {
        // 3 个中文字 = 9 字节 ⇒ 按字符取 2 个得 "中文"（6 字节）。
        let (out, cut) = line("中文字", 2);

        assert!(cut);
        assert_eq!(out, "中文");
        assert_eq!(out.chars().count(), 2);
        assert_eq!(out.len(), 6);

        // 变异：`char_indices().nth(max_chars)` 改成 `text.split_at(max_chars)` → panic → 红。
    }

    #[test]
    fn line_zero_chars_truncates_to_empty() {
        let (out, cut) = line("abc", 0);

        assert!(cut);
        assert_eq!(out, "");
    }

    #[test]
    fn line_empty_input() {
        let (out, cut) = line("", 5);

        assert!(!cut);
        assert_eq!(out, "");
    }

    #[test]
    fn line_grep_max_chars_counts_chars_not_bytes() {
        // GREP_MAX_LINE_CHARS 是**字符**数：600 个字（1800 字节）截到 500 字符 / 1500 字节。
        let text = "中".repeat(600);
        let (out, cut) = line(&text, GREP_MAX_LINE_CHARS);

        assert!(cut);
        assert_eq!(out.chars().count(), GREP_MAX_LINE_CHARS);
        assert_eq!(out.len(), GREP_MAX_LINE_CHARS * 3);

        // 变异：把字符闸改成字节闸（`text.len() > max_chars`）→ 只剩 166 个字 → 红。
    }

    // ---------- read_head_tail：与「整份读进来再 head_tail」逐字段相同 ----------

    /// 建一个并行安全的临时文件（进程 id + 原子序号），返回路径；调用方负责写入内容。
    fn temp_path(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "ys-tool-truncate-{tag}-{}-{n}.txt",
            std::process::id()
        ))
    }

    /// 写入夹具并返回路径（调用方负责删除）。
    fn write_temp(tag: &str, text: &str) -> std::path::PathBuf {
        let path = temp_path(tag);
        std::fs::write(&path, text).expect("写临时文件");
        path
    }

    /// 写入夹具并断言 `read_head_tail` 与「整份读 + head_tail」逐字段相同。
    fn assert_equivalent(
        tag: &str,
        text: &str,
        max_lines: usize,
        max_bytes: usize,
        head_bytes: usize,
    ) {
        let path = write_temp(tag, text);
        let got = read_head_tail(&path, max_lines, max_bytes, head_bytes);
        let want = head_tail(text, max_lines, max_bytes, head_bytes);
        let _ = std::fs::remove_file(&path);
        let got = got.expect("read_head_tail 不应报错");
        assert_eq!(got, want, "夹具 {tag} 与 head_tail 不一致");
    }

    /// 多组参数在同一个夹具上都要等价 —— 预算组合不得改变语义。
    fn assert_equivalent_all_budgets(tag: &str, text: &str) {
        let budgets = [
            (MAX_LINES, MAX_BYTES, MAX_BYTES / 4),
            (MAX_LINES, MAX_BYTES, MAX_BYTES / 2),
            (10, 200, 50),
            (3, 60, 20),
            (1, 40, 40),
            (0, MAX_BYTES, MAX_BYTES / 4),
            (5, 30, 30),
        ];
        for (ml, mb, hb) in budgets {
            assert_equivalent(tag, text, ml, mb, hb);
        }
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_long_file() {
        let lines: Vec<String> = (0..500)
            .map(|i| format!("{i:03}{}", "y".repeat(197)))
            .collect();
        let text = lines.join("\n");
        assert_equivalent_all_budgets("long", &text);
    }

    #[test]
    fn read_head_tail_matches_head_tail_without_trailing_newline() {
        let lines: Vec<String> = (0..300)
            .map(|i| format!("row-{i}-{}", "z".repeat(40)))
            .collect();
        let text = lines.join("\n");
        assert!(!text.ends_with('\n'));
        assert_equivalent_all_budgets("no-trailing-nl", &text);

        // 有尾随换行时行数口径不变（`lines()` 不多算一行），跳过量差 1 字节。
        let mut with_nl = text.clone();
        with_nl.push('\n');
        assert_equivalent_all_budgets("trailing-nl", &with_nl);
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_oversized_single_line() {
        // 100 KiB 单行、无换行 ⇒ 首行放不进头部预算 ⇒ 走 prefix_within_budget 分支。
        let text = "x".repeat(100 * 1024);
        assert_equivalent_all_budgets("one-big-line", &text);
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_cjk_content() {
        let lines: Vec<String> = (0..400)
            .map(|i| format!("第{i}行：{}", "中文内容测试".repeat(3)))
            .collect();
        assert_equivalent_all_budgets("cjk", &lines.join("\n"));

        // 单行 CJK 超预算 ⇒ 前缀必须落在字符边界上。
        assert_equivalent_all_budgets("cjk-one-line", &"中".repeat(20_000));
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_empty_file() {
        assert_equivalent_all_budgets("empty", "");
        let path = temp_path("empty-explicit");
        std::fs::write(&path, "").expect("写空文件");
        let got = read_head_tail(&path, MAX_LINES, MAX_BYTES, MAX_BYTES / 4).expect("读空文件");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            got,
            HeadTail {
                head: String::new(),
                tail: String::new(),
                omitted_lines: 0,
                omitted_bytes: 0,
                total_lines: 0,
                shown_lines: 0,
            }
        );
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_small_file_fast_path() {
        assert_equivalent(
            "small",
            "just one line",
            MAX_LINES,
            MAX_BYTES,
            MAX_BYTES / 4,
        );
        assert_equivalent(
            "small-multi",
            "a\nb\nc",
            MAX_LINES,
            MAX_BYTES,
            MAX_BYTES / 4,
        );
        // 恰好放得下（等号边界）也必须走快路径。
        assert_equivalent("small-exact", "ab\ncd", 2, 5, 1);
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_crlf() {
        let lines: Vec<String> = (0..300)
            .map(|i| format!("crlf-{i}-{}", "q".repeat(30)))
            .collect();
        let text = lines.join("\r\n");
        assert_equivalent_all_budgets("crlf", &text);

        // 单独的 `\r` 不算换行（与 `str::lines()` 一致），且必须原样保留在行内。
        assert_equivalent_all_budgets("cr-only", &"a\rb\rc\n".repeat(50));

        // 尾部没有 `\n` 时行尾的 `\r` 不得被去掉。
        assert_equivalent_all_budgets("cr-tail", &format!("{}\r", "line\n".repeat(40)));
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_exact_budgets() {
        // 行数恰好 = max_lines；字节恰好 = max_bytes。
        let lines = lines_of(4, 5);
        let text = lines.join("\n");
        assert_equivalent("exact-lines", &text, 4, MAX_BYTES, MAX_BYTES / 4);
        assert_equivalent("exact-lines-neg", &text, 4, 23, 10);
        assert_equivalent("exact-bytes", &text, MAX_LINES, text.len(), 10);

        // 行数恰好等于分摊后的头行数预算（头尾各拿整行）。
        assert_equivalent("exact-head-lines", &text, 8, 24, 12);
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_byte_counts_from_stream() {
        // 流式累加的字节数与 `metadata().len()` 同值：filesystem 层拿到的是真实写入长度。
        let path = temp_path("stream-bytes");
        let text = "abc\ndef\n".repeat(100);
        std::fs::write(&path, &text).expect("写文件");
        let (lines, bytes) = scan_lines_and_bytes(&path).expect("扫描");
        let _ = std::fs::remove_file(&path);
        assert_eq!(bytes, text.len(), "流式字节数必须等于文件真实长度");
        assert_eq!(
            lines,
            text.lines().count(),
            "流式行数必须等于 `str::lines()` 的口径"
        );
    }

    #[test]
    fn read_head_tail_matches_head_tail_when_the_last_line_is_blank() {
        // 末行是空行：`str::lines()` 会切出一个 `""` ⇒ 尾段行列表的末元素为空串。
        assert_equivalent("blank-tail-min", "a\nb\n\n", 1, 1, 0);

        let lines: Vec<String> = (0..3000)
            .map(|i| format!("row-{i}-{}", "p".repeat(30)))
            .collect();
        let base = lines.join("\n");
        assert_equivalent_all_budgets("blank-tail-one", &format!("{base}\n\n"));
        assert_equivalent_all_budgets("blank-tail-two", &format!("{base}\n\n\n"));
        assert_equivalent_all_budgets("blank-mid", &format!("{base}\n\n{base}"));
        assert_equivalent_all_budgets("blank-leading", &format!("\n\n{base}"));
        assert_equivalent_all_budgets("blank-only", &"\n".repeat(500));

        // 交付预算下也得对齐（行数闸与字节闸同时生效）。
        assert_equivalent(
            "blank-tail-budget",
            &format!("{base}\n\n"),
            MAX_LINES,
            MAX_BYTES,
            MAX_BYTES / 4,
        );
    }

    #[test]
    fn read_head_tail_tail_cost_includes_the_newline() {
        // 短行各 4 字节、预算 10 ⇒ 含换行的单行成本 5 ⇒ 只容得下 2 行；不计换行会错收 3 行。
        let lines = lines_of(4, 4);
        let text = lines.join("\n");
        assert_equivalent("tail-cost-newline", &text, 3, 25, 15);
        let got = read_head_tail(&write_temp("tail-cost-newline-explicit", &text), 3, 25, 15)
            .expect("读取");
        assert_eq!(head_tail(&text, 3, 25, 15), got);
    }

    #[test]
    fn read_head_tail_matches_head_tail_when_max_bytes_is_zero() {
        // `max_bytes = 0` ⇒ 行预算的除法不得 panic，且必须与 `head_tail` 逐字段一致。
        let lines = lines_of(20, 6);
        let text = lines.join("\n");
        for (ml, hb) in [(10, 0usize), (10, 5), (0, 0), (3, 100)] {
            assert_equivalent("zero-bytes", &text, ml, 0, hb);
        }
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_an_evenly_sized_file() {
        // 8 字节对齐的夹具让尾部最后一个完整行恰好在块边界，扩块逻辑不得漏读。
        let lines: Vec<String> = (0..12)
            .map(|i| format!("r{i}-L{}{}", "w".repeat(i % 7), "0123456789"))
            .collect();
        let text = lines.join("\n");
        assert_equivalent_all_budgets("even-sizes", &text);
        assert_equivalent("even-sizes-exact", &text, 12, text.len() + 1, 8);
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_a_zeroed_file() {
        // 全 NUL 开头：流式字节计数不得把 NUL 当截断。
        let text = format!("{}\n{}\n", "\0".repeat(40), "z".repeat(40));
        let path = write_temp("nul-head", &text);
        let got = read_head_tail(&path, 1, 40, 20).expect("读取");
        let _ = std::fs::remove_file(&path);
        assert_eq!(got, head_tail(&text, 1, 40, 20));
    }

    #[test]
    fn read_head_tail_matches_head_tail_on_extreme_budgets() {
        let lines: Vec<String> = (0..40)
            .map(|i| format!("L{i}-{}", "v".repeat(i % 11)))
            .collect();
        let text = format!("{}\n\n", lines.join("\n"));
        // 行数 0 / 头预算 0 / 头预算超过总预算，三种边界一并在同一夹具上比。
        for (ml, mb, hb) in [
            (0, 500, 100),
            (5, 500, 0),
            (5, 100, 10_000),
            (1, 1, 0),
            (40, 1, 1),
        ] {
            assert_equivalent("extreme", &text, ml, mb, hb);
        }
    }

    /// **差分 fuzz**：随机文本 × 随机预算，`read_head_tail` 必须与 `head_tail(整份读)` 逐字段相同。
    #[test]
    fn read_head_tail_differential_fuzz_matches_head_tail() {
        let mut rng = Lcg::new(0x5EED_1234);
        let alphabets = [
            "ab",
            "abcdefgh",
            "a\nb\n\n",
            "中文一行\n",
            "x\r\n",
            "\n",
            "z",
        ];
        let mut cases = 0usize;
        for round in 0..400 {
            let alphabet = alphabets[(rng.next() as usize) % alphabets.len()];
            let chars: Vec<char> = alphabet.chars().collect();
            // 第 0 轮用空文本（空文件的差分覆盖）。
            let len = if round == 0 {
                0
            } else {
                1 + (rng.next() as usize) % 160
            };
            let mut text: String = (0..len)
                .map(|_| chars[(rng.next() as usize) % chars.len()])
                .collect();
            // 每 10 轮插一行超长单行（局部预算舷讨不过来）。
            if round % 10 == 9 {
                text.push_str(&"长".repeat(64));
            }
            let budgets = [
                (MAX_LINES, MAX_BYTES, MAX_BYTES / 4),
                (
                    rng.next() as usize % 8,
                    rng.next() as usize % 300,
                    rng.next() as usize % 300,
                ),
                (rng.next() as usize % 4, 0, rng.next() as usize % 40),
                (
                    1 + rng.next() as usize % 6,
                    1 + rng.next() as usize % 60,
                    rng.next() as usize % 80,
                ),
                // 头预算超过总预算（必须被 min 夹住）。
                (rng.next() as usize % 12, 1 + rng.next() as usize % 40, 200),
            ];
            let path = temp_path(&format!("fuzz-{round}"));
            std::fs::write(&path, &text).expect("写临时文件");
            for (ml, mb, hb) in budgets {
                let got = read_head_tail(&path, ml, mb, hb).expect("read_head_tail 不应报错");
                let want = head_tail(&text, ml, mb, hb);
                assert_eq!(got, want, "fuzz 文本 {text:?} 预算 ({ml},{mb},{hb}) 不一致");
                cases += 1;
            }
            let _ = std::fs::remove_file(&path);
        }
        assert!(cases >= 2000, "fuzz 至少要跑开 2000 组，实际 {cases}");
    }

    /// 线性同余发生器：固定种子 ⇒ 失败可复现，且零依赖。
    struct Lcg(u64);

    impl Lcg {
        fn new(seed: u64) -> Self {
            Self(seed)
        }

        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            self.0 >> 33
        }
    }

    #[test]
    fn read_head_tail_reports_an_error_for_missing_file() {
        let path = temp_path("missing");
        let err = read_head_tail(&path, MAX_LINES, MAX_BYTES, MAX_BYTES / 4).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn read_head_tail_rejects_invalid_utf8_like_read_to_string() {
        let path = temp_path("bad-utf8");
        std::fs::write(&path, [b'a', 0xff, b'b']).expect("写文件");
        let err = read_head_tail(&path, MAX_LINES, MAX_BYTES, MAX_BYTES / 4).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    /// M3b：实现不读 `metadata().len()`（字节账全取自流式那一遍）⇒ 无法构造「元数据不准」夹具。
    #[test]
    fn read_head_tail_never_relies_on_metadata_len() {
        let path = temp_path("no-metadata");
        let text = "ab\ncd\nef\n".repeat(30);
        std::fs::write(&path, &text).expect("写文件");
        let meta_len = std::fs::metadata(&path).expect("元数据").len() as usize;
        let (lines, bytes) = scan_lines_and_bytes(&path).expect("扫描");
        let got = read_head_tail(&path, 4, 20, 10).expect("读取");
        let _ = std::fs::remove_file(&path);
        let want = head_tail(&text, 4, 20, 10);
        assert_eq!(meta_len, bytes, "流式字节数必须等于文件真实长度");
        assert_eq!(lines, text.lines().count(), "流式行数口径同 `str::lines()`");
        assert_eq!(got, want, "即使文件名元数据不参与，结果也必须一致");
    }
}
