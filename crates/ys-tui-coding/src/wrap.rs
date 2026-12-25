//! 折行层：`Paragraph::wrap`（`WordWrapper`）收尾把待定词并入当前行时不查越界，折出行宽最坏 `max_line_width + 1` 列；
//! 宽字符坐在最后一列时右半格会画进邻区（侧栏左框被挡）。本模块改用「每行都 ≤ width」的行序列，消费方不再调 `Paragraph::wrap`。

use ratatui::buffer::CellWidth;
use ratatui::layout::Alignment;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

const ZWSP: &str = "\u{200b}";
const NBSP: &str = "\u{00a0}";

/// 一个字形：symbol + 有效样式（行级与 span 级已合并）+ 列宽。
struct Cell {
    symbol: String,
    style: Style,
    width: u32,
}

/// 空白判据（与 ratatui 的 `StyledGrapheme::is_whitespace` 同）：零宽断点算空白，NBSP 不算。
fn is_whitespace(symbol: &str) -> bool {
    symbol == ZWSP || (symbol != NBSP && symbol.chars().all(char::is_whitespace))
}

/// 把 `lines` 折成视觉行序列：每个输出 `Line` 恰占 1 行、宽 ≤ `width`（`width == 0` 视作 1）。
pub(crate) fn wrap_lines(lines: &[Line<'static>], width: u16) -> Vec<Line<'static>> {
    let width = width.max(1);
    lines
        .iter()
        .flat_map(|line| wrap_line(line, width))
        .collect()
}

/// 视窗要画的视觉行：把窗口行按 `width` 折好，丢掉首部 `skip_rows` 行，再取前 `height` 行。
///
/// 逐 `Line` 独立折行 ⇒ 「先折整窗口再切片」与「整段折后再切片」结果相同。
pub(crate) fn window_rows(
    lines: &[Line<'static>],
    width: u16,
    skip_rows: usize,
    height: usize,
) -> Vec<Line<'static>> {
    wrap_lines(lines, width)
        .into_iter()
        .skip(skip_rows)
        .take(height)
        .collect()
}

/// 单个 `Line` 的第 `off` 个视觉行（选区字形栅格逐行渲染用）。
pub(crate) fn line_row(line: &Line<'static>, width: u16, off: usize) -> Option<Line<'static>> {
    wrap_line(line, width.max(1)).into_iter().nth(off)
}

/// 单个 `Line` 折出的视觉行数。
pub(crate) fn row_count(line: &Line<'static>, width: u16) -> usize {
    wrap_line(line, width.max(1)).len()
}

/// 一组 `Line` 折出的视觉行总数（测试口径与生产同源）。
#[cfg(test)]
pub(crate) fn total_rows(lines: &[Line<'static>], width: u16) -> usize {
    lines.iter().map(|line| row_count(line, width)).sum()
}

/// 一个 `Line` 折出的视觉行；逐 `Line` 独立（无跨行状态）⇒ 整段折行 == 逐行折行之和。
fn wrap_line(line: &Line<'static>, width: u16) -> Vec<Line<'static>> {
    let limit = u32::from(width);
    let cells: Vec<Cell> = line
        .styled_graphemes(Style::default())
        .filter_map(|grapheme| {
            let w = u32::from(grapheme.symbol.cell_width());
            // 比整行还宽的符号无处可放，丢弃（与 ratatui 同）。
            (w <= limit).then(|| Cell {
                symbol: grapheme.symbol.to_string(),
                style: grapheme.style,
                width: w,
            })
        })
        .collect();

    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut row: Vec<usize> = Vec::new();
    let mut row_w = 0u32;
    let mut i = 0usize;
    while i < cells.len() {
        if is_whitespace(&cells[i].symbol) {
            // 空白：放得下留在本行，放不下的丢（行尾空白不带进下一行）。
            if row_w + cells[i].width <= limit {
                row_w += cells[i].width;
                row.push(i);
            }
            i += 1;
            continue;
        }
        let mut end = i;
        let mut word_w = 0u32;
        while end < cells.len() && !is_whitespace(&cells[end].symbol) {
            word_w += cells[end].width;
            end += 1;
        }
        if row_w + word_w <= limit {
            // 整词放得下。
            row.extend(i..end);
            row_w += word_w;
            i = end;
            continue;
        }
        // 换行：先收尾本行（行尾空白丢掉）。
        while row.last().is_some_and(|&k| is_whitespace(&cells[k].symbol)) {
            let k = row.pop().expect("last");
            row_w -= cells[k].width;
        }
        if !row.is_empty() {
            rows.push(std::mem::take(&mut row));
            row_w = 0;
        }
        if word_w <= limit {
            // 空行放得下这个词 ⇒ 不推进 `i`，下一轮按「整词放得下」进新行。
            continue;
        }
        // 单词本身比整行宽 ⇒ 逐字硬折。
        for (offset, cell) in cells[i..end].iter().enumerate() {
            let k = i + offset;
            if row_w + cell.width > limit && !row.is_empty() {
                rows.push(std::mem::take(&mut row));
                row_w = 0;
            }
            row.push(k);
            row_w += cell.width;
        }
        i = end;
    }
    if !row.is_empty() {
        rows.push(row);
    }
    if rows.is_empty() {
        rows.push(Vec::new());
    }
    let alignment = line.alignment;
    rows.iter()
        .map(|row| build_line(&cells, row, alignment))
        .collect()
}

/// 一行字形 → `Line`：相邻同样式的字形并成一个 `Span`（样式已烘进 `Span`，`Line.style` 留空）。
fn build_line(cells: &[Cell], row: &[usize], alignment: Option<Alignment>) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut text = String::new();
    let mut style = Style::default();
    for &k in row {
        let cell = &cells[k];
        if !text.is_empty() && cell.style != style {
            spans.push(Span::styled(std::mem::take(&mut text), style));
        }
        style = cell.style;
        text.push_str(&cell.symbol);
    }
    if !text.is_empty() {
        spans.push(Span::styled(text, style));
    }
    Line {
        spans,
        style: Style::default(),
        alignment,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn widths(row: &Line<'static>) -> usize {
        row.spans.iter().map(|span| span.width()).sum::<usize>()
    }

    /// 不变量：每一行的显示宽 ≤ `width`（`WordWrapper` 会超到 `width + 1`）。
    #[test]
    fn every_row_fits_the_width() {
        let samples = [
            "abc 中文 def 中文 ghi 中文 jkl 中文",
            "中\u{200B}文\u{200B}中\u{200B}文\u{200B}中\u{200B}文",
            &"a".repeat(60),
            "/very/long/path/without/any/spaces/at/all/w.rs",
            "中文混合 mixed 文字与 emoji 🙂 一起",
        ];
        for src in samples {
            for width in 1u16..=24 {
                for row in wrap_lines(&[Line::from(src.to_string())], width) {
                    assert!(
                        widths(&row) <= width as usize,
                        "w={width}：行宽 {} 超过宽度，src={src:?}",
                        widths(&row)
                    );
                }
            }
        }
    }

    /// 溢出回归：宽度 7 时 `WordWrapper` 给出 8 列，本层必须只给 7 列。
    #[test]
    fn no_row_exceeds_width_by_one() {
        for width in 1u16..=32 {
            let lines = wrap_lines(
                &[Line::from("abc 中文 def 中文 ghi 中文 jkl".to_string())],
                width,
            );
            let max = lines.iter().map(widths).max().unwrap_or(0);
            assert!(max <= width as usize, "w={width}：最宽行 {max} 超宽");
        }
    }

    /// 空行占一行；文本一个字符不少（只丢行尾空白）。
    #[test]
    fn empty_line_yields_one_row_and_text_is_preserved() {
        let rows = wrap_lines(&[Line::from(String::new())], 10);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].spans.is_empty());

        let src = "中文 abc 中文 abc 中文";
        let joined: String = wrap_lines(&[Line::from(src.to_string())], 8)
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert_eq!(
            joined.replace(' ', ""),
            src.replace(' ', ""),
            "非空白字符不得丢：{joined:?}"
        );
    }

    /// **行尾空白丢弃**：放不下的空白不进下一行（行首不出现空白）。
    #[test]
    fn trailing_whitespace_is_dropped_at_the_break() {
        // 行宽 4：「aa 」刚好 3 列，再跟一个宽字（2 列）放不下 ⇒ 换行时尾巴的空格必须丢。
        let rows = wrap_lines(&[Line::from("aa 中文".to_string())], 4);
        let first: String = rows[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(first.trim_end(), first, "首行不得留行尾空白：{first:?}");
        for row in &rows {
            let text: String = row.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(!text.starts_with(' '), "行首不得出现空白：{text:?}");
        }
    }

    /// 逐行折行 == 整段折行（`window_rows` 的切片才成立）。
    #[test]
    fn per_line_wrap_equals_whole_wrap() {
        let lines = vec![
            Line::from("第一行很短".to_string()),
            Line::from("第二行比较长中文后端 abcdefgh 混排".to_string()),
        ];
        for width in [4u16, 9, 17, 40] {
            // 两条**不同入口**：整段 `wrap_lines` vs 逐行 `row_count` 之和。
            let whole = wrap_lines(&lines, width).len();
            let per_line: usize = lines.iter().map(|l| row_count(l, width)).sum();
            assert_eq!(whole, per_line, "w={width}");
            // 第三条入口：`window_rows` 不切片时的行数。
            assert_eq!(
                crate::wrap::window_rows(&lines, width, 0, usize::MAX).len(),
                whole,
                "w={width}：window_rows 与 wrap_lines 行数相等"
            );
        }
    }
}
