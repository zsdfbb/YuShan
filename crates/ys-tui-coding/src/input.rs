//! 输入缓冲 —— 编辑原语层：`cursor` / `anchor` 都是 **char 索引**（字节索引只出现在 [`InputBuffer::byte_index`]），且任何删文本或整体改写的原语都必须先 [`Self::take_selection`]。

/// 单行/多行输入缓冲。
#[derive(Clone, Debug, Default)]
pub struct InputBuffer {
    /// 原始文本（可含 `\n`）。
    pub text: String,
    /// **char 索引**（0 = 行首，`text.chars().count()` = 行尾）。
    pub cursor: usize,
    /// 选区锚点（**char 索引**）；`None` = 无选区。见模块文档「选区」。
    pub anchor: Option<usize>,
    /// 最近一帧的软换行宽度（**显示列**，由渲染层写入），只给 [`Self::up`] / [`Self::down`] 当参数用。
    pub wrap_width: Option<usize>,
}

impl InputBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 光标处插入一个字符（`cursor` 前进 1 个 **char**）；有选区时**先删选区**再插入。
    pub fn insert_char(&mut self, c: char) {
        self.take_selection();
        let at = self.byte_index(self.cursor);
        self.text.insert(at, c);
        self.cursor += 1;
    }

    /// 光标处插入一段文本（bracketed paste 用）；多行粘贴会原样进来（「不被当多次提交」由调用方保证），有选区时**先删选区**。
    pub fn insert_str(&mut self, s: &str) {
        self.take_selection();
        let at = self.byte_index(self.cursor);
        self.text.insert_str(at, s);
        self.cursor += s.chars().count();
    }

    /// 删除光标**前一个字符**（按 char；`cursor == 0` 时是 no-op）；有选区时删的是**整个选区**。
    pub fn backspace(&mut self) {
        if let Some(c) = self.take_selection() {
            self.cursor = c;
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let start = self.byte_index(self.cursor - 1);
        let end = self.byte_index(self.cursor);
        self.text.replace_range(start..end, "");
        self.cursor -= 1;
    }

    /// 用补全候选项的 `replacement`（形如 `/{name} `）替换缓冲的**首个词**，其后的正文 / 参数**原样保留**（那正是 skill 的参数），光标落在两者之间。
    pub fn complete_leading_token(&mut self, replacement: &str) {
        self.anchor = None;
        let token_len = self
            .text
            .split_whitespace()
            .next()
            .map(str::len)
            .unwrap_or(0);
        // 先取成自有串：随后要可变借用 `self.text` 写回。
        let rest = self.text[token_len..].to_string();
        if rest.is_empty() {
            // 没有正文：整段写入 replacement（含尾随空格），光标到末尾。
            self.text = replacement.to_string();
            self.cursor = self.text.chars().count();
        } else {
            // 有正文：去掉 replacement 的尾随空格，复用正文自带的空白作分隔。
            let head = replacement.trim_end();
            let lead_ws = rest.chars().take_while(|c| c.is_whitespace()).count();
            self.text = format!("{head}{rest}");
            self.cursor = head.chars().count() + lead_ws;
        }
    }

    /// 取走内容（提交用）；光标归零，缓冲清空。
    pub fn take(&mut self) -> String {
        self.cursor = 0;
        self.anchor = None;
        std::mem::take(&mut self.text)
    }

    // 光标移动（全部按 char 索引；CJK / emoji / ZWJ 序列一律不 panic）

    /// 光标左移一个 **char**（已在行首则 no-op）。
    pub fn cursor_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    /// 光标右移一个 **char**（已在行尾则 no-op）。
    pub fn cursor_right(&mut self) {
        if self.cursor < self.char_count() {
            self.cursor += 1;
        }
    }

    /// 光标左移一个**词**（emacs `backward-word`）：先回退吃掉非词字符，再回退吃掉词字符；`'\n'` 是非词字符 ⇒ 会退回上一行行尾。
    pub fn cursor_word_left(&mut self) {
        let at = self.byte_index(self.cursor);
        let mut consumed = 0;
        let mut in_word = false;
        for c in self.text[..at].chars().rev() {
            if is_word_char(c) {
                in_word = true;
                consumed += 1;
            } else if in_word {
                break;
            } else {
                consumed += 1;
            }
        }
        self.cursor -= consumed;
    }

    /// 光标右移一个**词**（emacs `forward-word`）：先吃掉非词字符再吃掉词字符，停在词后的第一个非词字符**之前**。
    pub fn cursor_word_right(&mut self) {
        let at = self.byte_index(self.cursor);
        let mut advance = 0;
        let mut in_word = false;
        for c in self.text[at..].chars() {
            if is_word_char(c) {
                in_word = true;
                advance += 1;
            } else if in_word {
                break;
            } else {
                advance += 1;
            }
        }
        self.cursor += advance;
    }

    /// 移到**当前行**行首（行界是 `'\n'`；单行时等价于移到 0）。
    pub fn cursor_home(&mut self) {
        let before = self.text_before_cursor();
        self.cursor = match before.rfind('\n') {
            // `\n` 的下一个 char 即本行行首
            Some(byte) => before[..byte].chars().count() + 1,
            None => 0,
        };
    }

    /// 移到**当前行**行尾 —— 停在 `'\n'` **之前**（不越过换行）；该行是最后一行时即缓冲末尾。
    pub fn cursor_end(&mut self) {
        let rest = &self.text[self.byte_index(self.cursor)..];
        let advance = match rest.find('\n') {
            Some(byte) => rest[..byte].chars().count(),
            None => rest.chars().count(),
        };
        self.cursor += advance;
    }

    /// `Delete`：删除光标**后一个 char**（与 [`InputBuffer::backspace`] 方向相反）。
    pub fn delete_forward(&mut self) {
        if let Some(c) = self.take_selection() {
            self.cursor = c;
            return;
        }
        if self.cursor >= self.char_count() {
            return;
        }
        let start = self.byte_index(self.cursor);
        let end = self.byte_index(self.cursor + 1);
        self.text.replace_range(start..end, "");
    }

    /// 光标位置 → `(行号, 行内 char 列)`，均从 0 起（供光标渲染与测试使用）。
    pub fn cursor_row_col(&self) -> (usize, usize) {
        let before = self.text_before_cursor();
        let row = before.matches('\n').count();
        let col = before.rsplit('\n').next().unwrap_or("").chars().count();
        (row, col)
    }

    /// char 总数。
    fn char_count(&self) -> usize {
        self.text.chars().count()
    }

    /// 清空（Esc 在 idle 时的行为）。
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
    }

    // 选区（Ctrl+A / Shift+方向键 建立，退格 / Delete / 打字消费）

    /// 归一化后的选区区间 `(lo, hi)`（char 索引，`lo <= hi`）；无选区或端点相等 ⇒ `None`。
    pub fn selection(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        let lo = a.min(self.cursor);
        let hi = a.max(self.cursor);
        (lo < hi).then_some((lo, hi))
    }

    /// 选中的文本（供剪贴板）；无选区或区间为空 ⇒ `None`。
    pub fn selection_text(&self) -> Option<&str> {
        let (lo, hi) = self.selection()?;
        Some(&self.text[self.byte_index(lo)..self.byte_index(hi)])
    }

    /// 选中全部。空缓冲是 no-op（否则 `Some(0)` + `cursor == 0` 等于白建一个空选区）。
    pub fn select_all(&mut self) {
        let all = self.char_count();
        if all == 0 {
            self.anchor = None;
            return;
        }
        self.anchor = Some(0);
        self.cursor = all;
    }

    /// 删掉选区并把光标放到归一化后的起点，返回该起点；无选区 ⇒ `None` 且不动。
    pub fn take_selection(&mut self) -> Option<usize> {
        let (lo, hi) = self.selection()?;
        let (start, end) = (self.byte_index(lo), self.byte_index(hi));
        self.text.replace_range(start..end, "");
        self.anchor = None;
        self.cursor = lo;
        Some(lo)
    }

    /// 从一个**裸**的原语入口开始一次「可能带 Shift」的移动：`extend == false` 先丢选区，`extend == true` 把锚点**钉在移动前**的位置（已在选区内则不重钉）。
    pub fn begin_move(&mut self, extend: bool) {
        if !extend {
            self.anchor = None;
        } else if self.anchor.is_none() {
            self.anchor = Some(self.cursor);
        }
    }

    /// 把锚点与光标归一到「端点相等即无选区」。移动结束后调一次。
    pub fn settle(&mut self) {
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
    }

    /// 鼠标按下：把光标与锚点都钉在 `(row, col)` 命中的那个 char 上（`row`/`col` 是输入区内区的视觉行号与显示列，映射走 [`Self::index_at`] 与光标、`↑`/`↓` 同口径）。
    pub fn begin_drag_at(&mut self, width: usize, row: usize, col: usize) {
        let idx = self.index_at(width, row, col);
        self.cursor = idx;
        self.anchor = Some(idx);
    }

    /// 拖动：把光标移到 `(row, col)`，锚点不动 ⇒ 选区伸长或反向；只在**正在拖**时生效，且不调 [`Self::settle`]（拖回起点途中两端点重合是正常经过点）。
    pub fn drag_to(&mut self, width: usize, row: usize, col: usize) {
        if self.anchor.is_none() {
            return;
        }
        self.cursor = self.index_at(width, row, col);
    }

    // 按视觉行移动（`Up` / `Down`）

    /// 光标上移一个**视觉行**，尽量保持显示列；已在本行行首时退到上一行行首（不退行尾）。返回 `false` = 已在第一视觉行行首。
    pub fn unwrap(&mut self, width: usize) -> bool {
        let (row, col) = self.visual_row_col(width);
        if row == 0 {
            return false;
        }
        self.cursor = self.index_at(width, row - 1, col);
        true
    }

    /// 光标下移一个**视觉行**，尽量保持显示列；返回 `false` = 已在最后一个视觉行。
    pub fn down_visual(&mut self, width: usize) -> bool {
        let (row, col) = self.visual_row_col(width);
        let last = self.visual_row_count(width) - 1;
        if row >= last {
            return false;
        }
        self.cursor = self.index_at(width, row + 1, col);
        true
    }

    /// 方向键的 `↑`：**光标行已知**（渲染层写过 [`Self::wrap_width`]）时按视觉行上移，否则不动且**不按 `'\n'` 猜**。返回 `true` = 本键已被输入光标消费。
    pub fn up(&mut self) -> bool {
        let Some(width) = self.wrap_width else {
            return false;
        };
        self.unwrap(width)
    }

    /// 方向键的 `↓`：与 [`Self::up`] 对称。
    pub fn down(&mut self) -> bool {
        let Some(width) = self.wrap_width else {
            return false;
        };
        self.down_visual(width)
    }

    /// 光标在**软换行（视觉行）**坐标系里的 `(行号, 显示列)`：自己按 `width` 折一遍，不依赖 [`Self::wrap_width`]（折行规则与 `draw::wrap_input` 同形）。
    pub fn visual_row_col(&self, width: usize) -> (usize, usize) {
        let width = width.max(1);
        let before = self.text_before_cursor();
        let mut row = 0usize;
        let mut col = 0usize;
        for ch in before.chars() {
            if ch == '\n' {
                row += 1;
                col = 0;
                continue;
            }
            let cw = char_width(ch);
            if col + cw > width {
                row += 1;
                col = 0;
            }
            col += cw;
        }
        (row, col)
    }

    /// 按 `width` 折行后的**视觉行总数**（至少 1）；末行填满时**不**额外折一行（那个空行只为摆光标）。
    pub fn visual_row_count(&self, width: usize) -> usize {
        let width = width.max(1);
        let mut rows = 1usize;
        let mut col = 0usize;
        for ch in self.text.chars() {
            if ch == '\n' {
                rows += 1;
                col = 0;
                continue;
            }
            let cw = char_width(ch);
            if col + cw > width {
                rows += 1;
                col = 0;
            }
            col += cw;
        }
        rows
    }

    /// 第 `row` 视觉行里「显示列 `>= col` 的第一个 char 之前」的 char 索引：光标与鼠标命中共用这个口径，否则高亮与光标会差一格。
    pub fn index_at(&self, width: usize, row: usize, col: usize) -> usize {
        let width = width.max(1);
        let total = self.char_count();
        let mut cur_row = 0usize;
        let mut cur_col = 0usize;
        for (i, ch) in self.text.chars().enumerate() {
            if cur_row > row {
                // 已越过目标行（目标行在上一字就已结束）：落回上一字之后。
                return i;
            }
            if cur_row == row && (ch == '\n' || cur_col >= col) {
                return i;
            }
            if ch == '\n' {
                cur_row += 1;
                cur_col = 0;
                continue;
            }
            let cw = char_width(ch);
            if cur_col + cw > width {
                cur_row += 1;
                cur_col = 0;
                if cur_row == row && col == 0 {
                    return i;
                }
            }
            cur_col += cw;
        }
        total
    }

    /// 内容行数（供输入区高度自适应）。空串算 1 行。
    pub fn lines(&self) -> usize {
        self.text.split('\n').count()
    }

    /// 光标前的子串（光标定位用）。
    pub(crate) fn text_before_cursor(&self) -> &str {
        &self.text[..self.byte_index(self.cursor)]
    }

    /// char 索引 → 字节索引；越界返回 `text.len()`，且**不会**落在字符中间。
    pub(crate) fn byte_index(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }
}

/// 词字符 = 字母 / 数字 / `_`；`is_alphanumeric()` 对 CJK 为真 ⇒ **一整段中文算一个词**（对中文语料是想要的行为）。
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// 单个 char 的**显示列**宽（0 / 1 / 2）；与 `draw::wrap_input` 同源，否则「按 ↑ 换行」会与屏幕折行对不上。
fn char_width(c: char) -> usize {
    crate::draw::display_width(&c.to_string()).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_insert_and_take() {
        let mut b = InputBuffer::new();
        for c in "hi".chars() {
            b.insert_char(c);
        }
        assert_eq!(b.text, "hi");
        assert_eq!(b.cursor, 2);
        assert_eq!(b.take(), "hi");
        assert_eq!(b.text, "");
        assert_eq!(b.cursor, 0);
    }

    /// 回归：中文退格**不得 panic**，且删掉的是**一个完整字符**。
    #[test]
    fn test_backspace_cjk_does_not_panic() {
        let mut b = InputBuffer::new();
        b.insert_str("中文");
        assert_eq!(b.text, "中文");
        assert_eq!(b.cursor, 2, "光标是 char 索引：2 个字符");

        b.backspace();
        assert_eq!(b.text, "中");
        assert_eq!(b.cursor, 1);

        b.backspace();
        assert_eq!(b.text, "");
        assert_eq!(b.cursor, 0);

        // 再退一次：光标已在行首，必须是 no-op（不是 panic、不是越界）
        b.backspace();
        assert_eq!(b.text, "");
        assert_eq!(b.cursor, 0);
    }

    #[test]
    fn test_backspace_empty_buffer_is_noop() {
        let mut b = InputBuffer::new();
        b.backspace();
        assert_eq!(b.text, "");
        assert_eq!(b.cursor, 0);
    }

    /// 混排（ASCII + CJK + emoji）退格删一个 char。
    #[test]
    fn test_backspace_mixed_width() {
        let mut b = InputBuffer::new();
        b.insert_str("a中🦀");
        assert_eq!(b.cursor, 3);
        b.backspace();
        assert_eq!(b.text, "a中");
        b.backspace();
        assert_eq!(b.text, "a");
        b.backspace();
        assert_eq!(b.text, "");
    }

    /// 光标在中间时插入/退格只影响光标处。
    #[test]
    fn test_insert_mid_string() {
        let mut b = InputBuffer::new();
        b.insert_str("中文");
        b.cursor = 1; // 光标在「中」之后
        b.insert_char('x');
        assert_eq!(b.text, "中x文");
        assert_eq!(b.cursor, 2);
        b.backspace();
        assert_eq!(b.text, "中文");
        assert_eq!(b.cursor, 1);
    }

    /// 补全只替换**首个词**，其后正文原样保留；光标停在命令词与正文之间。
    #[test]
    fn test_complete_leading_token_keeps_trailing_body() {
        let mut b = InputBuffer::new();
        b.insert_str("看看代码");
        b.cursor = 0;
        b.insert_str("/comm ");
        assert_eq!(b.text, "/comm 看看代码");
        assert_eq!(b.cursor, 6, "光标停在「/comm 」之后");

        b.complete_leading_token("/commit ");
        assert_eq!(b.text, "/commit 看看代码", "正文不被吃掉");
        assert_eq!(b.cursor, 8, "光标停在「/commit 」之后、正文之前");
    }

    /// 没有正文时照旧：写入整段 `replacement`（含尾随空格），光标到末尾。
    #[test]
    fn test_complete_leading_token_without_body_keeps_trailing_space() {
        let mut b = InputBuffer::new();
        b.insert_str("/mo");
        b.complete_leading_token("/model ");
        assert_eq!(b.text, "/model ");
        assert_eq!(b.cursor, 7);
    }

    /// 正文以换行开头：换行与正文都保留，光标越过换行停在正文行首。
    #[test]
    fn test_complete_leading_token_preserves_newline_separator() {
        let mut b = InputBuffer::new();
        b.insert_str("/comm\n看看代码");
        b.complete_leading_token("/commit ");
        assert_eq!(b.text, "/commit\n看看代码");
        assert_eq!(b.cursor, 8, "越过换行，停在「看」之前");
    }

    /// 首个词后的剩余串全是空白也算「有正文」：不追加第二个尾随空格。
    #[test]
    fn test_complete_leading_token_whitespace_only_body() {
        let mut b = InputBuffer::new();
        b.insert_str("/mo  ");
        b.complete_leading_token("/model ");
        assert_eq!(b.text, "/model  ", "只保留原有空白，不叠一个");
        assert_eq!(b.cursor, 8);
    }

    #[test]
    fn test_insert_str_multiline_and_cursor() {
        let mut b = InputBuffer::new();
        b.insert_str("a\nb");
        assert_eq!(b.text, "a\nb");
        assert_eq!(b.cursor, 3, "char 索引把 \\n 也算一个");
        assert_eq!(b.lines(), 2);
    }

    #[test]
    fn test_lines_counts() {
        let mut b = InputBuffer::new();
        assert_eq!(b.lines(), 1, "空串算 1 行");
        b.insert_str("a\nb\nc");
        assert_eq!(b.lines(), 3);
        b.insert_str("\n");
        assert_eq!(b.lines(), 4, "尾随换行也算一行（光标停在那一行）");
    }

    #[test]
    fn test_clear() {
        let mut b = InputBuffer::new();
        b.insert_str("x中");
        b.clear();
        assert_eq!(b.text, "");
        assert_eq!(b.cursor, 0);
    }

    #[test]
    fn test_text_before_cursor_is_char_safe() {
        let mut b = InputBuffer::new();
        b.insert_str("中文abc");
        b.cursor = 2;
        assert_eq!(b.text_before_cursor(), "中文");
        b.cursor = 0;
        assert_eq!(b.text_before_cursor(), "");
    }

    // 光标移动原语

    /// `cursor_left/right` 在 CJK 上按 **char** 移动：按字节左移会落到 `中` 的字节中间。
    #[test]
    fn test_cursor_left_right_are_char_based_on_cjk() {
        let mut b = InputBuffer::new();
        b.insert_str("中文");
        assert_eq!(b.cursor, 2);

        b.cursor_left();
        assert_eq!(b.cursor, 1, "左移一个 char");

        b.cursor_right();
        assert_eq!(b.cursor, 2, "右移回来");

        // 左右移动后插入，位置必须正确（证明 cursor 始终落在 char 边界）
        b.cursor_left();
        b.insert_char('x');
        assert_eq!(b.text, "中x文");
    }

    #[test]
    fn test_cursor_left_at_zero_is_noop_and_does_not_underflow() {
        let mut b = InputBuffer::new();
        b.insert_str("ab");
        b.cursor_left();
        b.cursor_left();
        assert_eq!(b.cursor, 0);
        b.cursor_left();
        assert_eq!(b.cursor, 0, "行首左移是 no-op（不是下溢）");

        let mut empty = InputBuffer::new();
        empty.cursor_left();
        assert_eq!(empty.cursor, 0, "空缓冲左移不 panic");
    }

    #[test]
    fn test_cursor_right_at_end_is_noop_and_does_not_overflow() {
        let mut b = InputBuffer::new();
        b.insert_str("中");
        assert_eq!(b.cursor, 1);
        b.cursor_right();
        assert_eq!(b.cursor, 1, "行尾右移是 no-op（不是越界）");

        let mut empty = InputBuffer::new();
        empty.cursor_right();
        assert_eq!(empty.cursor, 0, "空缓冲右移不 panic");
    }

    /// `home`/`end` 以 `'\n'` 为**行界**，不是缓冲界。
    #[test]
    fn test_cursor_home_and_end_are_line_scoped() {
        let mut b = InputBuffer::new();
        b.insert_str("ab\ncd");
        assert_eq!(b.cursor, 5, "末尾：char 索引 5");

        b.cursor_home();
        assert_eq!(b.cursor, 3, "第 2 行行首（`\\n` 之后）");

        b.cursor_end();
        assert_eq!(b.cursor, 5, "第 2 行行尾 = 缓冲末尾");

        // 第 1 行：行尾停在 `\n` 之前（索引 2），不越过换行
        b.cursor = 0;
        b.cursor_end();
        assert_eq!(b.cursor, 2, "停在 `\\n` 之前，不越过换行");

        b.cursor_home();
        assert_eq!(b.cursor, 0, "第 1 行行首 = 0");
    }

    #[test]
    fn test_cursor_home_end_cjk_multiline() {
        let mut b = InputBuffer::new();
        b.insert_str("中文\nabcd");
        assert_eq!(b.text.chars().count(), 7);
        b.cursor_home();
        assert_eq!(b.cursor, 3, "第 2 行行首（3 个 char 的换行前缀）");
        b.cursor_end();
        assert_eq!(b.cursor, 7);

        b.cursor = 0;
        b.cursor_end();
        assert_eq!(b.cursor, 2, "第 1 行行尾按 char 计（中文 = 2 个 char）");
    }

    /// `delete_forward` 删光标**后**一个 char（与 backspace 方向相反）。
    #[test]
    fn test_delete_forward_removes_char_after_cursor() {
        let mut b = InputBuffer::new();
        b.insert_str("abc");
        b.cursor = 1;
        b.delete_forward();
        assert_eq!(b.text, "ac", "删掉光标后的 'b'");
        assert_eq!(b.cursor, 1, "光标不动");
        b.delete_forward();
        assert_eq!(b.text, "a");
        b.delete_forward();
        assert_eq!(b.text, "a", "光标已在末尾 → no-op");
        assert_eq!(b.cursor, 1);
    }

    #[test]
    fn test_delete_forward_at_end_is_noop() {
        let mut b = InputBuffer::new();
        b.insert_str("中");
        assert_eq!(b.cursor, 1);
        b.delete_forward();
        assert_eq!(b.text, "中", "行尾 Delete 是 no-op");

        let mut empty = InputBuffer::new();
        empty.delete_forward();
        assert_eq!(empty.text, "", "空缓冲 Delete 不 panic");
    }

    /// Delete 与 Backspace 是**不同**的操作 —— 同一初始状态下结果必须不同。
    #[test]
    fn test_delete_forward_differs_from_backspace() {
        let mut fwd = InputBuffer::new();
        fwd.insert_str("中文");
        fwd.cursor = 1;
        fwd.delete_forward();
        assert_eq!(fwd.text, "中", "Delete 删光标后的「文」");

        let mut back = InputBuffer::new();
        back.insert_str("中文");
        back.cursor = 1;
        back.backspace();
        assert_eq!(back.text, "文", "Backspace 删光标前的「中」");
    }

    #[test]
    fn test_delete_forward_cjk_and_zwj_emoji_do_not_panic() {
        let mut b = InputBuffer::new();
        b.insert_str("中文");
        b.cursor = 0;
        b.delete_forward();
        assert_eq!(b.text, "文", "CJK 删一个完整 char");

        // ZWJ 序列：「👨👩👧」由多个 char 组成，删一个 char 只改内容不 panic
        let mut z = InputBuffer::new();
        z.insert_str("👨‍👩‍👧");
        let n = z.text.chars().count();
        assert!(n > 1, "ZWJ 序列本身是多 char：{n}");
        z.cursor = 0;
        for _ in 0..n {
            z.delete_forward(); // 每次删一个 char，绝不 panic
        }
        assert_eq!(z.text, "", "逐 char 删空");
    }

    /// `cursor_row_col` 返回 `(行号, 行内 char 列)`，均 0 起。
    #[test]
    fn test_cursor_row_col() {
        let mut b = InputBuffer::new();
        b.insert_str("ab\n中文");

        b.cursor = 0;
        assert_eq!(b.cursor_row_col(), (0, 0));

        b.cursor = 2;
        assert_eq!(b.cursor_row_col(), (0, 2), "第 1 行行尾");

        b.cursor = 3;
        assert_eq!(b.cursor_row_col(), (1, 0), "第 2 行行首");

        b.cursor = 5;
        assert_eq!(b.cursor_row_col(), (1, 2), "第 2 行行尾（2 个 char）");

        b.cursor = 4;
        assert_eq!(
            b.cursor_row_col(),
            (1, 1),
            "列按 char 计，不是字节（中 = 1 char）"
        );
    }

    /// `home` 与 `cursor_row_col` 协同：home 后列必为 0、行号不变。
    #[test]
    fn test_home_is_consistent_with_row_col() {
        let mut b = InputBuffer::new();
        b.insert_str("aa\nbbbb\ncc");
        for start in [3usize, 5, 6, 9, 10] {
            b.cursor = start;
            let (row, _) = b.cursor_row_col();
            b.cursor_home();
            assert_eq!(b.cursor_row_col(), (row, 0), "start={start}");
        }
    }

    /// 按词右移：停在**词后第一个分隔符之前**，分隔符不前进。
    #[test]
    fn test_word_right_stops_before_separator() {
        let mut b = InputBuffer::new();
        b.insert_str("foo bar_baz  qux");
        b.cursor = 0; // insert_str 会把光标留在末尾

        b.cursor_word_right();
        assert_eq!(b.cursor, 3, "越过 foo，停在空格前");
        b.cursor_word_right();
        assert_eq!(b.cursor, 11, "`bar_baz` 里 `_` 是词字符，算一个词");
        b.cursor_word_right();
        assert_eq!(b.cursor, 16, "连续空格一次吃掉，停在 qux 之后（缓冲末尾）");
    }

    /// 按词左移：先吃掉分隔符，再退回整个词；越过词后**不吞**它左边的分隔符。
    #[test]
    fn test_word_left_skips_separators_then_word() {
        let mut b = InputBuffer::new();
        b.insert_str("foo bar_baz  qux");
        b.cursor = b.text.chars().count();

        b.cursor_word_left();
        assert_eq!(b.cursor, 13, "越过 qux 停在词首");
        b.cursor_word_left();
        assert_eq!(b.cursor, 4, "吃掉两个空格 + 整个 bar_baz，停在空格后");
        b.cursor_word_left();
        assert_eq!(b.cursor, 0, "吃掉空格 + foo，到缓冲开头");
        b.cursor_word_left();
        assert_eq!(b.cursor, 0, "已在开头：no-op");
    }

    /// 边界：空缓冲、只有分隔符、光标在词中间。
    #[test]
    fn test_word_motion_boundaries() {
        let mut b = InputBuffer::new();
        b.cursor_word_left();
        b.cursor_word_right();
        assert_eq!(b.cursor, 0, "空缓冲两侧都是 no-op");

        b.insert_str("   ");
        b.cursor_word_right();
        assert_eq!(b.cursor, 3, "只有空白 ⇒ 一路吃到末尾");
        b.cursor_word_left();
        assert_eq!(b.cursor, 0, "反向亦同");

        let mut b = InputBuffer::new();
        b.insert_str("alpha beta");
        b.cursor = 2;
        b.cursor_word_right();
        assert_eq!(b.cursor, 5, "从词中间：先吃完本词，不属于下一个词");
        b.cursor_word_left();
        assert_eq!(b.cursor, 0, "从词中间左移：回到本词词首");
    }

    /// 跨行：`'\n'` 是分隔符 ⇒ 按词移动会跨行，且**不吞**它。
    #[test]
    fn test_word_motion_crosses_newline() {
        let mut b = InputBuffer::new();
        b.insert_str("aa\nbb");

        b.cursor = 2; // 第一行行尾（'\n' 之前）
        b.cursor_word_right();
        assert_eq!(b.cursor, 5, "吃掉换行与 bb，到缓冲末尾");

        b.cursor_word_left();
        assert_eq!(b.cursor, 3, "退回 bb 的词首（'\n' 之下）");
        b.cursor_word_left();
        assert_eq!(b.cursor, 0, "再左移：吃掉换行 + aa");
    }

    /// CJK：**一整段中文算一个词**，且不得 panic、不得落在多字节字符中间。
    #[test]
    fn test_word_motion_cjk_is_one_word_and_never_panics() {
        let mut b = InputBuffer::new();
        b.insert_str("中文 段落 word");
        b.cursor = 0; // insert_str 会把光标留在末尾

        b.cursor_word_right();
        assert_eq!(b.cursor, 2, "「中文」两字算一个词");
        b.cursor_word_right();
        assert_eq!(b.cursor, 5, "「段落」同上");
        b.cursor_word_right();
        assert_eq!(b.cursor, 10, "再吃掉空格与 word");

        b.cursor_word_left();
        assert_eq!(b.cursor, 6, "退回 word 词首");
        // 反复移动不得 panic，且始终停在 char 边界上
        for _ in 0..20 {
            b.cursor_word_left();
            assert!(b.text.is_char_boundary(b.byte_index(b.cursor)));
        }
        assert_eq!(b.cursor, 0);
    }

    // 选区（Ctrl+A / Shift+方向 / Ctrl+C 复制）

    /// `select_all` 把锚点放 0、光标放末尾；`selection` 归一化且交出原文。
    #[test]
    fn test_select_all_covers_whole_buffer() {
        let mut b = InputBuffer::new();
        b.insert_str("中文 abc");
        b.select_all();
        assert_eq!(b.selection(), Some((0, 6)));
        assert_eq!(b.selection_text(), Some("中文 abc"));
        assert_eq!(b.cursor, 6, "全选后光标在末尾");
    }

    /// 空缓冲全选是 **no-op**：不建空选区（否则后续退格会多一个分支）。
    #[test]
    fn test_select_all_on_empty_is_noop() {
        let mut b = InputBuffer::new();
        b.select_all();
        assert_eq!(b.anchor, None);
        assert_eq!(b.selection(), None);
    }

    /// 反向选区（锚点在光标右侧）归一化后与正向逐字相同。
    #[test]
    fn test_selection_normalizes_backwards_drag() {
        let mut b = InputBuffer::new();
        b.insert_str("abcdef");
        b.cursor = 2;
        b.anchor = Some(5);
        assert_eq!(b.selection(), Some((2, 5)));
        assert_eq!(b.selection_text(), Some("cde"));
    }

    /// 退格/Delete/打字**先消费选区**：删的是整段，不是再多一个 char。
    #[test]
    fn test_edits_consume_selection() {
        for op in ["backspace", "delete", "insert"] {
            let mut b = InputBuffer::new();
            b.insert_str("abcdef");
            b.cursor = 2;
            b.anchor = Some(5);
            match op {
                "backspace" => b.backspace(),
                "delete" => b.delete_forward(),
                _ => b.insert_char('X'),
            }
            let expect = if op == "insert" { "abXf" } else { "abf" };
            assert_eq!(b.text, expect, "{op}：整段替换/删除");
            let expect_cursor = if op == "insert" { 3 } else { 2 };
            assert_eq!(b.cursor, expect_cursor, "{op}：光标落在选区起点");
            assert_eq!(b.anchor, None, "{op}：选区已消费");
        }
    }

    /// 文字输入（字符 / 粘贴）同样替换选区。
    #[test]
    fn test_paste_replaces_selection() {
        let mut b = InputBuffer::new();
        b.insert_str("abcdef");
        b.select_all();
        b.insert_str("新");
        assert_eq!(b.text, "新");
        assert_eq!(b.cursor, 1);
    }

    /// `begin_move(true)` 把锚点钉在**移动前**的位置；已在选区内时不重钉。
    #[test]
    fn test_shift_move_keeps_anchor_fixed() {
        let mut b = InputBuffer::new();
        b.insert_str("abcdef");
        b.begin_move(true);
        assert_eq!(b.anchor, Some(6), "锚点钉在起点（缓冲末尾）");
        b.cursor_left();
        b.cursor_left();
        b.settle();
        assert_eq!(b.selection(), Some((4, 6)));
        b.begin_move(true);
        assert_eq!(b.anchor, Some(6), "第二次 Shift+← 不重钉锚点");
        b.cursor_left();
        b.settle();
        assert_eq!(b.selection(), Some((3, 6)), "选区变大而不是滑动");
    }

    /// `begin_move(false)` 丢弃选区（裸方向键 = 跳走、不选中）。
    #[test]
    fn test_bare_move_drops_selection() {
        let mut b = InputBuffer::new();
        b.insert_str("abcdef");
        b.select_all();
        b.begin_move(false);
        assert_eq!(b.anchor, None);
        b.settle();
        assert_eq!(b.selection(), None);
    }

    // 视觉行移动（`↑` / `↓`）

    /// 宽度未知（渲染层未写过 `wrap_width`）时 `up` / `down` 一律不动 —— 不按 `'\n'` 猜。
    #[test]
    fn test_up_down_without_width_are_noops() {
        let mut b = InputBuffer::new();
        b.insert_str("aa\nbb");
        let before = b.cursor;
        assert!(!b.up());
        assert!(!b.down());
        assert_eq!(b.cursor, before);
    }

    /// 裸换行（无软折行）：`↑` 回到上一行同行列，在首行行首则**不动**。
    #[test]
    fn test_up_down_follow_hard_newlines() {
        let mut b = InputBuffer::new();
        b.insert_str("abcd\nef");
        b.wrap_width = Some(80);
        assert_eq!(b.cursor, 7);

        assert!(b.up(), "从第 2 行行尾上移");
        assert_eq!(b.cursor, 2, "第 1 行同列（第 2 行只有 2 列）");
        assert!(!b.up(), "已在第 1 行：返回 false 让调用方回落历史");
        assert_eq!(b.cursor, 2, "回落时不偷偷改光标");
        b.cursor = 0;
        assert!(!b.up(), "首行行首同样 false");

        assert!(b.down(), "首行 → 第 2 行行首");
        assert_eq!(b.cursor, 5);
        assert!(!b.down(), "已在末行：返回 false 让调用方回落滚动");
        b.cursor = 3;
        assert!(b.down(), "第 1 行中间 → 第 2 行（列越界收到行尾）");
        assert_eq!(b.cursor, 7);
    }

    /// 软折行（单行超宽）：`↑` 也按**视觉行**走并保持显示列（多行输入框里 `↑` 不再是聊天导航）。
    #[test]
    fn test_up_down_follow_soft_wrap() {
        let mut b = InputBuffer::new();
        b.insert_str("abcdefgh");
        b.wrap_width = Some(4);
        assert_eq!(b.visual_row_count(4), 2);
        assert_eq!(b.cursor, 8);

        assert!(b.up());
        assert_eq!(b.cursor, 4, "从第 2 行行尾上移到第 1 行行尾（列 4）");
        assert!(!b.up(), "第 0 行行首：false");
    }

    /// CJK 宽字符算 **2 列**：按视觉行上下不得落到多字节字符中间，也不得错行。
    #[test]
    fn test_visual_rows_use_display_width_for_cjk() {
        let mut b = InputBuffer::new();
        b.insert_str("中文中文"); // 4 个字 = 8 列
        assert_eq!(b.visual_row_count(4), 2, "宽度 4 ⇒ 每行 2 个汉字");
        assert_eq!(b.visual_row_col(4), (1, 4));
        b.cursor = 2; // 第 1 行行尾
        assert!(b.down_visual(4));
        assert_eq!(b.cursor, 4, "下移到第 2 行同行列");
        assert!(b.text.is_char_boundary(b.byte_index(b.cursor)));
    }

    /// 反复上下移动必须总能回到原位（不漂移）。
    #[test]
    fn test_vertical_motion_round_trips() {
        let mut b = InputBuffer::new();
        b.insert_str("一二三四五六七八九十");
        b.wrap_width = Some(6);
        let start = b.cursor;
        for _ in 0..6 {
            b.up();
        }
        for _ in 0..6 {
            b.down();
        }
        assert_eq!(b.cursor, start, "6 行内容上下往返应零漂移");
    }
}
