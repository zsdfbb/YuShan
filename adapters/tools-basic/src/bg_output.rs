//! 后台命令输出的组装口径（唯一真源）：截断交给 [`ys_tool::read_head_tail`]，本处只组装并显式报出跳过量与完整输出文件路径。

use std::path::{Path, PathBuf};

use ys_core::{ContentBlock, Message, Role};
use ys_tool::{HeadTail, MAX_BYTES, MAX_LINES, head_tail, read_head_tail};

use crate::background::{BgCompletion, BgState};

/// 头部占用的字节份额 —— 头部拿 1/4，其余给尾部（尾部通常是报错与汇总，信息密度更高）。
pub const HEAD_BYTES: usize = MAX_BYTES / 4;

/// 「完整输出」提示行的前缀 —— 后台命令（不是某个取状态工具）。
const BG_PREFIX: &str = "bg";

/// 一次后台命令输出的组装结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgOutput {
    /// 交给模型的内容：头 + 省略提示 + 尾 + 跳过量报出 + 完整输出路径。
    pub content: String,
    /// 头部内容（源文本的前若干行）。
    pub head: String,
    /// 尾部内容（源文本的后若干行）。
    pub tail: String,
    /// 被跳过的**源文本**字节数 —— `0` 表示未裁剪。
    pub skipped_bytes: usize,
    /// 被跳过的行数 —— `0` 表示未裁剪。
    pub skipped_lines: usize,
    /// 完整输出文件路径（未送达的部分去这里取）。
    pub output_path: PathBuf,
}

impl BgOutput {
    /// 是否发生了裁剪（有任何字节 / 行被跳过）。
    pub fn truncated(&self) -> bool {
        self.skipped_bytes > 0 || self.skipped_lines > 0
    }
}

/// 组装后台命令输出（唯一真源），行序固定：头 → 省略标记 → 尾 → 未送达报出 → 待交付提示 → 完整输出路径。
pub fn assemble(
    text: &str,
    handle_label: &str,
    output_path: &Path,
    pending_note: Option<&str>,
) -> BgOutput {
    assemble_from_head_tail(
        head_tail(text, MAX_LINES, MAX_BYTES, HEAD_BYTES),
        handle_label,
        output_path,
        pending_note,
    )
}

/// 已截断结果的组装：整份文本与文件有界读两条路径共用这一段拼装代码。
pub fn assemble_from_head_tail(
    trimmed: HeadTail,
    handle_label: &str,
    output_path: &Path,
    pending_note: Option<&str>,
) -> BgOutput {
    let mut lines: Vec<String> = Vec::new();
    if !trimmed.head.is_empty() {
        lines.push(trimmed.head.clone());
    }
    if trimmed.omitted_lines > 0 {
        lines.push(format!("[... {} lines omitted ...]", trimmed.omitted_lines));
    }
    if !trimmed.tail.is_empty() {
        lines.push(trimmed.tail.clone());
    }
    if trimmed.omitted_bytes > 0 {
        lines.push(format!(
            "[{handle_label}] {} 未送达（头尾裁剪）—— 完整输出见 {}",
            format_bytes(trimmed.omitted_bytes as u64),
            output_path.display()
        ));
    }
    if let Some(note) = pending_note {
        lines.push(note.to_string());
    }
    lines.push(format!(
        "[{BG_PREFIX}] full output: {}",
        output_path.display()
    ));

    BgOutput {
        content: lines.join("\n"),
        head: trimmed.head,
        tail: trimmed.tail,
        skipped_bytes: trimmed.omitted_bytes,
        skipped_lines: trimmed.omitted_lines,
        output_path: output_path.to_path_buf(),
    }
}

/// 把完成项渲染成注入会话的正文（唯一渲染点）：被杀与命令自己失败必须用不同措辞，输出文件不可读时必须明说。
pub fn render_completion(c: &BgCompletion) -> Message {
    let handle = c.handle.label();
    let mut lines: Vec<String> = Vec::new();

    // 首行：句柄 + 命令 + 结局。命令折成一行（多行命令会让首行占好几行）。
    let command = c.command.lines().next().unwrap_or("").trim();
    let command = if c.command.lines().count() > 1 {
        format!("{command} …")
    } else {
        command.to_string()
    };
    let verdict = match c.state {
        BgState::Exited(Some(code)) => {
            format!("finished (exit {code}) in {:.1}s", c.elapsed.as_secs_f64())
        }
        // `None` = 被信号杀死（不是 harness 杀的）；信号号不在本类型里，只陈述死于信号这件事。
        BgState::Exited(None) => {
            format!(
                "terminated by a signal after {:.1}s (not by the harness)",
                c.elapsed.as_secs_f64()
            )
        }
        // 「被杀」的两种成因：存活上限、输出超限。后者由输出文件大小反推。
        BgState::Killed => {
            let size = std::fs::metadata(&c.output_path)
                .map(|m| m.len())
                .unwrap_or(0);
            if size >= crate::background::BgLimits::default().max_output_bytes {
                format!(
                    "killed: output exceeded {} (harness limit)",
                    format_bytes(size)
                )
            } else {
                format!(
                    "killed after {:.0}s (harness limit)",
                    c.elapsed.as_secs_f64()
                )
            }
        }
        // 已终态才会被投递；这里只是防守（不与 `BgState` 的其它分支矛盾）。
        BgState::Running => format!("still running after {:.1}s", c.elapsed.as_secs_f64()),
    };
    lines.push(format!("[{handle}] {command} — {verdict}"));

    // 正文：输出读不出来时给明确的「不可读」形态；有界读不把整份输出读进内存。
    match read_head_tail(&c.output_path, MAX_LINES, MAX_BYTES, HEAD_BYTES) {
        // 全放得下 ⇒ `head` 即全文，「全空」判定与整份读等价。
        Ok(ht)
            if ht.shown_lines == ht.total_lines
                && ht.omitted_bytes == 0
                && ht.head.trim().is_empty() =>
        {
            lines.push(format!("[{handle}] (no output)"));
        }
        Ok(ht) => {
            let assembled = assemble_from_head_tail(ht, &handle, &c.output_path, None);
            lines.push(assembled.content);
        }
        Err(_) => lines.push(format!(
            "[{handle}] output no longer readable (removed by /new or eviction) — \
             the command did run; only its captured output is gone"
        )),
    }

    // 这是 harness 产生的输入（后台命令完成的结果），用户没说过 ⇒ `Harness`。
    Message {
        role: Role::Harness,
        content: vec![ContentBlock::Text {
            text: lines.join("\n"),
        }],
    }
}

/// 字节数的模型可见写法（B / KiB / MiB，一位小数），后台输出里的字节数只用这一处渲染。
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::background::BgHandle;

    /// 生成 `n` 行、每行恰好 `width` 个 ASCII 字符，逐行内容可辨识。
    fn lines_of(n: usize, width: usize) -> Vec<String> {
        (0..n).map(|i| format!("{i:0width$}")).collect()
    }

    /// 未裁剪时：跳过量恒为 0，且结果里没有裁剪提示。
    #[test]
    fn untruncated_output_reports_zero_skipped_bytes() {
        let text = lines_of(10, 8).join("\n");
        let out = assemble(&text, "bg1", Path::new("/tmp/bg1.log"), None);

        assert_eq!(out.skipped_bytes, 0, "未裁剪时跳过的字节数必须是 0");
        assert_eq!(out.skipped_lines, 0, "未裁剪时跳过的行数必须是 0");
        assert!(!out.truncated(), "未裁剪时不得判为裁剪");
        assert!(!out.content.contains("未送达"), "未裁剪时不得报出跳过量");
        assert!(out.content.contains("bg1.log"), "结果必须给出完整输出路径");
    }

    /// 裁剪时：`skipped_bytes` 必须等于源文本里被跳过那一段的字节数（独立推导，不用被测实现自己的口径）。
    #[test]
    fn skipped_bytes_reports_the_omitted_segment() {
        let text = lines_of(3_000, 40).join("\n");
        let out = assemble(&text, "bg7", Path::new("/tmp/bg7.log"), None);

        assert!(out.truncated(), "超限输出必须判为裁剪");
        assert!(out.skipped_bytes > 0, "裁剪时必须报出跳过的字节数");

        // 独立推导：跳过量 = 源文本里没出现在展示内容里的字节（逐行长度+1，另含头尾之间那个换行）。
        let all: Vec<&str> = text.lines().collect();
        let head_count = out.head.lines().count();
        let tail_count = out.tail.lines().count();
        let skipped: usize = all[head_count..all.len() - tail_count]
            .iter()
            .map(|line| line.len() + 1)
            .sum();
        assert_eq!(
            out.skipped_bytes,
            skipped + 1,
            "报出的跳过量必须等于源文本里没出现在展示内容里的字节"
        );
        assert_eq!(
            out.skipped_lines,
            all.len() - head_count - tail_count,
            "报出的跳过行数必须等于被跳过的行数"
        );

        // 恒等式：源文本字节 = 展示内容字节 + 跳过量。
        assert_eq!(
            text.len(),
            out.head.len() + out.skipped_bytes + out.tail.len(),
            "源文本字节必须被展示内容与跳过量完整瓜分"
        );

        // 结果里必须**显式**报出跳过量与完整路径（未送达的部分不静默丢弃）。
        assert!(
            out.content.contains("未送达"),
            "结果必须报出跳过量：{}",
            out.content
        );
        assert!(
            out.content.contains("/tmp/bg7.log"),
            "结果必须给出完整输出路径：{}",
            out.content
        );

        // 变异：把 `skipped_bytes` 恒置 0 ⇒ 本用例变红。
    }

    /// 待交付提示行紧跟「头尾裁剪的未送达报出」、在「完整输出路径」之前。
    #[test]
    fn the_pending_note_is_placed_between_the_omission_report_and_the_path() {
        let text = lines_of(3_000, 40).join("\n");
        let note =
            "[bg7] 还有 12 B 待交付（末行未换行，命令结束后整行交付）—— 完整输出见 /tmp/bg7.log";
        let out = assemble(&text, "bg7", Path::new("/tmp/bg7.log"), Some(note));

        let lines: Vec<&str> = out.content.lines().collect();
        let omission = lines
            .iter()
            .position(|line| line.contains("未送达（头尾裁剪）"))
            .expect("必须有头尾裁剪的未送达报出");
        let pending = lines
            .iter()
            .position(|line| line.contains("待交付"))
            .expect("待交付提示行必须在结果里");
        let path = lines
            .iter()
            .position(|line| line.contains("full output:"))
            .expect("必须有完整输出路径");

        assert!(
            omission < pending && pending < path,
            "顺序必须是 裁剪报出 → 待交付提示 → 完整输出路径，实际 {omission}/{pending}/{path}"
        );
        assert_eq!(lines[pending], note, "待交付提示行必须逐字出现");

        // 没有待交付字节 ⇒ 不出现该行。
        let plain = assemble(&text, "bg7", Path::new("/tmp/bg7.log"), None);
        assert!(
            !plain.content.contains("待交付"),
            "没有待交付字节时不得出现该行：{}",
            plain.content
        );
    }

    /// 字节与行数预算不放宽：头尾两段之和 ≤ [`MAX_BYTES`]，行数之和 ≤ [`MAX_LINES`]。
    #[test]
    fn byte_and_line_budgets_are_not_loosened() {
        // 3000 行 × 40 字节 ≈ 120 KB ⇒ 远超 50 KiB 的字节闸门。
        let text = lines_of(3_000, 40).join("\n");
        let out = assemble(&text, "bg2", Path::new("/tmp/bg2.log"), None);

        let shown_bytes = out.head.len() + out.tail.len();
        assert!(
            shown_bytes <= MAX_BYTES,
            "头尾字节之和必须 ≤ {MAX_BYTES}，实得 {shown_bytes}"
        );
        let shown_lines = out.head.lines().count() + out.tail.lines().count();
        assert!(
            shown_lines <= MAX_LINES,
            "头尾行数之和必须 ≤ {MAX_LINES}，实得 {shown_lines}"
        );

        // 行数闸门单独生效：3000 行 × 4 字节（源文本 < 50 KiB）⇒ 只撞行数闸。
        let thin = lines_of(3_000, 4).join("\n");
        let out = assemble(&thin, "bg3", Path::new("/tmp/bg3.log"), None);
        let shown_lines = out.head.lines().count() + out.tail.lines().count();
        assert!(
            shown_lines <= MAX_LINES,
            "行数闸门必须照常生效，实得 {shown_lines}"
        );
        assert!(out.skipped_lines > 0, "被跳过的行必须报出");

        // 变异：把预算常量调大（如 `MAX_BYTES * 2`）⇒ 第一条断言变红。
    }

    // ---------- `render_completion`：四种形态 ----------

    /// 临时文件序号 —— 与 `process::id()` 一起防并行撞名（`as_nanos()` 在 macOS 只到微秒级）。
    static RENDER_SEQ: AtomicU64 = AtomicU64::new(0);

    /// 造一条指向临时文件的完成项；`bytes` 为 `None` ⇒ 不建文件（模拟已被 `/new` 或淘汰删掉）。
    fn completion_with_output(state: BgState, bytes: Option<&[u8]>) -> (BgCompletion, PathBuf) {
        let seq = RENDER_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "ys_bg_output_test_{}_{seq}.log",
            std::process::id()
        ));
        if let Some(bytes) = bytes {
            std::fs::write(&path, bytes).expect("写临时输出文件失败");
        }
        let completion = BgCompletion {
            handle: BgHandle(7),
            state,
            elapsed: Duration::from_millis(27_400),
            command: "cargo build".to_string(),
            cwd: std::env::temp_dir(),
            output_path: path.clone(),
        };
        (completion, path)
    }

    /// 一条完成正文的文本 —— 它必须**恰好是一个文本块**（注入会话的就是这段字）。
    fn body_of(message: &Message) -> String {
        match message.content.as_slice() {
            [ContentBlock::Text { text }] => text.clone(),
            other => panic!("完成正文必须恰好是一个文本块：{other:?}"),
        }
    }

    /// 正常结束：首行报退码与耗时，正文给真输出，末行给完整输出路径。
    #[test]
    fn a_normal_exit_reports_the_code_the_elapsed_time_the_output_and_the_path() {
        let (completion, path) =
            completion_with_output(BgState::Exited(Some(0)), Some(b"build ok\n2 warnings\n"));

        let body = body_of(&render_completion(&completion));
        let first = body.lines().next().expect("正文至少有一行");
        assert!(
            first.contains("finished (exit 0)"),
            "首行必须报出退码：{first}"
        );
        assert!(first.contains("in 27.4s"), "首行必须报出耗时：{first}");
        assert!(
            body.contains("build ok") && body.contains("2 warnings"),
            "正文必须含命令的全部输出：{body}"
        );
        assert!(
            body.contains(&format!("full output: {}", path.display())),
            "正文必须给出完整输出路径：{body}"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// 完成结果的角色是 `Harness`：`/resume` 回放时只能靠角色把它与用户真说的话区分开。
    #[test]
    fn a_completion_message_is_marked_as_harness_not_user() {
        let (completion, path) = completion_with_output(BgState::Exited(Some(0)), Some(b"done\n"));

        let message = render_completion(&completion);
        assert_eq!(
            message.role,
            Role::Harness,
            "后台命令完成的结果是 harness 输入，不得落成用户消息"
        );
        assert_ne!(message.role, Role::User);

        let _ = std::fs::remove_file(&path);
    }

    /// 非零退码同样写在首行：完成项是 `Harness` 消息，没有 `is_error` 位 ⇒ 失败只能由措辞携带。
    #[test]
    fn a_non_zero_exit_reports_the_actual_code() {
        let (completion, path) =
            completion_with_output(BgState::Exited(Some(2)), Some(b"error: one test failed\n"));

        let body = body_of(&render_completion(&completion));
        let first = body.lines().next().expect("正文至少有一行");
        assert!(
            first.contains("finished (exit 2)"),
            "首行必须报出真实退码：{first}"
        );
        assert!(
            body.contains("error: one test failed"),
            "正文必须含报错输出：{body}"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// 被信号杀死（不是 harness 杀的）：措辞必须与「命令自己失败」不同，且不得出现 `finished (exit`。
    #[test]
    fn a_signal_death_is_told_apart_from_an_exit_code() {
        let (completion, path) = completion_with_output(BgState::Exited(None), Some(b"partial\n"));

        let body = body_of(&render_completion(&completion));
        let first = body.lines().next().expect("正文至少有一行");
        assert!(
            first.contains("terminated by a signal"),
            "首行必须说清是被信号打死：{first}"
        );
        assert!(
            !first.contains("finished (exit"),
            "信号致死不得被写成退码结论：{first}"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// 被 harness 杀掉（存活上限）⇒ 首行为 `killed after`，且**不得**出现 `finished (exit`。
    #[test]
    fn a_killed_command_is_reported_as_killed_not_as_a_failure() {
        let (completion, path) = completion_with_output(BgState::Killed, Some(b"still working\n"));

        let body = body_of(&render_completion(&completion));
        let first = body.lines().next().expect("正文至少有一行");
        assert!(
            first.contains("killed after 27s"),
            "首行必须说清是被 harness 杀掉并报出耗时：{first}"
        );
        assert!(
            !body.contains("finished (exit"),
            "被杀不得被误报成退码结论：{body}"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// 被 harness 杀掉（输出超限）⇒ 首行为 `output exceeded`，与「存活上限」区分开。
    #[test]
    fn a_kill_caused_by_the_output_cap_says_so() {
        // 恰好等于默认输出上限（2 MiB）⇒ 走「输出超限」归因。
        let limit = crate::background::BgLimits::default().max_output_bytes as usize;
        let (completion, path) = completion_with_output(BgState::Killed, Some(&vec![b'x'; limit]));

        let body = body_of(&render_completion(&completion));
        let first = body.lines().next().expect("正文至少有一行");
        assert!(
            first.contains("output exceeded"),
            "首行必须归因为输出超限：{first}"
        );
        assert!(
            !first.contains("killed after"),
            "输出超限不得被写成存活上限：{first}"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// 输出文件已不可读 ⇒ 正文必须明说「有结果，但内容没了」（空正文是静默的谎，不投递则丢结果）。
    #[test]
    fn a_missing_output_file_is_reported_as_no_longer_readable() {
        let (completion, path) = completion_with_output(BgState::Exited(Some(0)), None);

        let body = body_of(&render_completion(&completion));
        assert!(
            body.contains("output no longer readable"),
            "文件不可读必须明说（不得给空正文）：{body}"
        );
        assert!(!body.trim().is_empty(), "不可读形态也必须有正文");
        assert!(
            body.lines()
                .next()
                .unwrap_or_default()
                .contains("finished (exit 0)"),
            "首行仍须报出结局（结果是真的，只是内容没了）：{body}"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// 输出文件存在但为空 ⇒ `(no output)`，与「不可读」严格区分。
    #[test]
    fn an_empty_output_file_is_reported_as_no_output() {
        let (completion, path) = completion_with_output(BgState::Exited(Some(0)), Some(b""));

        let body = body_of(&render_completion(&completion));
        assert!(
            body.contains("(no output)"),
            "空输出必须说 `(no output)`：{body}"
        );
        assert!(
            !body.contains("no longer readable"),
            "空输出不得被说成「不可读」：{body}"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// N6：文件有界读（`read_head_tail`）与整份读（`assemble`）的拼装结果必须逐字节相同。
    #[test]
    fn bounded_file_read_matches_whole_file_assembly_byte_for_byte() {
        // 2 MiB 级输出（远超 [`MAX_BYTES`]）—— 主线是裁剪路径。
        let big = lines_of(20_000, 100).join("\n");
        assert!(big.len() > MAX_BYTES, "夹具必须超过字节预算");
        let (completion, path) =
            completion_with_output(BgState::Exited(Some(0)), Some(big.as_bytes()));

        let whole = assemble(&big, "bg7", &path, None);
        let bounded = assemble_from_head_tail(
            read_head_tail(&path, MAX_LINES, MAX_BYTES, HEAD_BYTES).expect("输出文件必须可读"),
            "bg7",
            &path,
            None,
        );
        assert_eq!(bounded, whole, "有界读与整份读的拼装结果必须逐字段相同");

        // `render_completion` 走的就是有界读：正文必须含与整份读完全相同的那段拼装。
        let body = body_of(&render_completion(&completion));
        assert!(
            body.contains(&whole.content),
            "完成正文必须含逐字节相同的拼装内容"
        );

        // 未裁剪的小文件同样等价。
        let small = lines_of(10, 8).join("\n");
        let (completion, path_small) =
            completion_with_output(BgState::Exited(Some(0)), Some(small.as_bytes()));
        assert_eq!(
            assemble_from_head_tail(
                read_head_tail(&path_small, MAX_LINES, MAX_BYTES, HEAD_BYTES).unwrap(),
                "bg7",
                &path_small,
                None,
            ),
            assemble(&small, "bg7", &path_small, None),
            "未裁剪时的有界读路径也必须与整份读逐字节相同"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&path_small);
        let _ = completion;

        // 变异：把 `read_head_tail` 的任一预算换掉（如 `MAX_BYTES * 2`）⇒ 第一条断言变红。
    }
}
