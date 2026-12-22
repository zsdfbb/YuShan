//! transcript 的**视窗化布局** —— 逐条目记住折行结果，只渲染视窗覆盖的行；承重不变量是「整段折行 == 逐行折行之和」（`draw.rs` 的等价性用例守卫它）。

use std::sync::Arc;
use std::time::Instant;

use ratatui::text::{Line, Text};
use ratatui::widgets::{Paragraph, Wrap};

use crate::cache::RenderCache;
use crate::theme::{Palette, ThemeKind};
use crate::transcript::TranscriptLine;

/// 一个 transcript 条目的布局记忆。
struct EntryMemo {
    /// 条目内容签名（**廉价**）—— 变了才需要重渲染 / 重算折行。
    sig: u64,
    /// 已渲染内容的哈希 —— 节流窗口内内容没真变 ⇒ 复用旧的 `row_starts`。
    render_sig: u64,
    /// 条目级版本号：折行真的重算时从 [`TranscriptLayout::rev_alloc`] 分配；**产物没变就不换号**。
    rev: u64,
    /// 该条目的渲染行（**不含**前置留白）；assistant 与 `RenderCache` 槽位共享同一块分配。
    lines: Arc<Vec<Line<'static>>>,
    /// `row_starts[k]` = 第 `k` 行首行在**条目内**的视觉行号；末位 = 该条目总行数。
    row_starts: Vec<usize>,
}

/// 一次滚动状态同步的结果。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ScrollState {
    /// 可滚动上限（距底部的视觉行数）。
    pub max_scroll: usize,
    /// 视窗顶部的**全局视觉行号**。
    pub top_row: usize,
}

/// 视窗内容：**一段**行 + 窗口首行内部要跳过的视觉行数。
pub(crate) struct Window {
    /// 覆盖视窗的那些行（首行可能只显示下半截 ⇒ 用 [`Window::skip_rows`] 跳过）。
    pub lines: Vec<Line<'static>>,
    /// 窗口首行内部要跳过的视觉行数（`Paragraph::scroll` 的纵向分量）。
    pub skip_rows: usize,
}

/// 屏幕第 y 行（0 基，相对内区顶）的来源：`line` 是**窗口内第几个 `Line`**、`off` 是该 `Line` 内的第几个视觉行。两个字段同为 `u32`（窄化会让字形缓存在长行上取到**另一行**的字形）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowRef {
    pub line: u32,
    pub off: u32,
}

/// 一次同步的结果。
pub(crate) struct SyncResult {
    /// 总视觉行数。
    pub total_rows: usize,
    /// 宽度是否变了（变了 ⇒ 行号空间整个换掉，补偿不适用）。
    pub width_changed: bool,
    /// 本次同步**真正重算了折行**的条目数；唯一用途是让「流式拖选最多 10 次/秒」可断言（拖选期不得增加）。
    #[allow(dead_code)]
    pub recomputed_entries: usize,
}

/// transcript 的布局记忆。
pub(crate) struct TranscriptLayout {
    /// wrap 宽度（Chat 内区宽）。变了 ⇒ 全部记忆作废。
    width: u16,
    /// thinking 是否可见。变了 ⇒ 可见条目集合变了 ⇒ 全部记忆作废。
    thinking_visible: bool,
    /// 上次同步用的色板：变了 ⇒ `EntryMemo.lines` 里的颜色已过期 ⇒ 全部记忆作废（不参与 `EntryMemo.sig`）。
    theme: Palette,
    /// 逐条目记忆（与 transcript 等长；不可见条目为 `None`）。
    entries: Vec<Option<EntryMemo>>,
    /// 每个条目前置的留白行数（不可见条目为 0）。
    gaps: Vec<usize>,
    /// 每个条目的**块起始**全局行号（`len = 条目数 + 1`，末位 = 总行数）。
    starts: Vec<usize>,
    /// 总视觉行数。
    total_rows: usize,
    /// **结构版本**：`reset()` / 宽度变 / `thinking_visible` 翻转 / 换主题时 `+1`；**不随条目内容变**。
    structural_rev: u64,
    /// 条目版本号**分配器**（单调递增，只增不减）。
    rev_alloc: u64,
}

impl Default for TranscriptLayout {
    fn default() -> Self {
        Self {
            width: 0,
            thinking_visible: true,
            theme: ThemeKind::default().palette(),
            entries: Vec::new(),
            gaps: Vec::new(),
            starts: Vec::new(),
            total_rows: 0,
            structural_rev: 0,
            rev_alloc: 0,
        }
    }
}

impl TranscriptLayout {
    /// 清空全部记忆 —— 会话回放（transcript 整体替换）专用；**不动 `theme`**（主题是全局偏好）。
    pub fn reset(&mut self) {
        self.entries.clear();
        self.gaps.clear();
        self.starts.clear();
        self.total_rows = 0;
        // 行号空间整个作废 ⇒ 结构版本 +1（`rev_alloc` 不清：它只要求单调）。
        self.structural_rev += 1;
    }

    /// 同步布局：把 transcript 折成视觉行并记住每个条目的折行结果，**只重算变化了的条目**；`theme` 必填（记忆里存的是已上色的行），`intro` 是**恒在**的第 0 块（有它没它改变总行数会让滚动视窗在首条消息到达时移位）。
    #[allow(clippy::too_many_arguments)]
    pub fn sync(
        &mut self,
        transcript: &[TranscriptLine],
        intro: &[Line<'static>],
        cache: &mut RenderCache,
        thinking_visible: bool,
        theme: Palette,
        width: u16,
        now: Instant,
    ) -> SyncResult {
        let width = width.max(1);
        let width_changed = width != self.width;
        let theme_changed = theme != self.theme;
        // **无论是否进下面的分支都要更新**：否则同一主题连续调用会永远判「变了」，每帧全量重算。
        self.theme = theme;
        if width_changed || thinking_visible != self.thinking_visible || theme_changed {
            // 宽度变 ⇒ 折行全变；thinking 可见性变 ⇒ 可见条目集合变；换主题 ⇒ 颜色过期。
            self.entries.clear();
            self.gaps.clear();
            self.starts.clear();
            self.width = width;
            self.thinking_visible = thinking_visible;
            // 行号空间整个换掉 ⇒ 结构版本 +1（不随条目内容变，只随结构变）。
            self.structural_rev += 1;
        }
        // 记忆槽位按**块数**对齐：第 0 块是引言，其后是 transcript 的每一条。
        self.entries.resize_with(transcript.len() + 1, || None);

        // 缓存槽位与 transcript 对齐（增长即「上一条结束」）。
        cache.sync_len(transcript.len());

        let mut recomputed_entries = 0usize;

        // 第 0 块：引言已渲染好、无缓存无滞后；空引言（仅测试）⇒ 不占行、不消耗版本号。
        if intro.is_empty() {
            self.entries[INTRO_SLOT] = None;
        } else {
            recomputed_entries += usize::from(self.remember_intro(intro, width));
        }

        for (idx, item) in transcript.iter().enumerate() {
            let slot = INTRO_SLOT + 1 + idx;
            if !crate::draw::is_visible(item, thinking_visible) {
                self.entries[slot] = None;
                continue;
            }
            let sig = entry_sig(item);
            // 不过早短路：源没变但**产物可能滞后**（节流窗口内），光看源会永久停在半句话上。
            // 复用与否统一交给 `remember` 的 `render_sig` 判定（产物没变 ⇒ 沿用旧折行与版本号）。
            let lines = render_entry(
                transcript,
                cache,
                idx,
                width as usize,
                thinking_visible,
                theme,
                now,
            );
            let previous = self.entries[slot].take();
            let (memo, recomputed) = remember(previous, sig, lines, width, &mut self.rev_alloc);
            recomputed_entries += usize::from(recomputed);
            self.entries[slot] = Some(memo);
        }

        // 全局行号：逐块累计（前置留白 + 自身内容）。第 0 块是引言、无留白。
        let (starts, gaps, total) = self.accumulate_rows(transcript, thinking_visible);
        self.starts = starts;
        self.gaps = gaps;
        self.total_rows = total;
        SyncResult {
            total_rows: total,
            width_changed,
            recomputed_entries,
        }
    }

    /// 引言块的重算（返回是否真的重算了）—— 引言无缓存无滞后，只比签名。
    fn remember_intro(&mut self, intro: &[Line<'static>], width: u16) -> bool {
        let intro_sig = intro_signature(intro);
        let intro_fresh = self.entries[INTRO_SLOT]
            .as_ref()
            .is_some_and(|memo| memo.sig == intro_sig);
        if intro_fresh {
            return false;
        }
        let previous = self.entries[INTRO_SLOT].take();
        let (memo, recomputed) = remember(
            previous,
            intro_sig,
            intro.to_vec().into(),
            width,
            &mut self.rev_alloc,
        );
        self.entries[INTRO_SLOT] = Some(memo);
        recomputed
    }

    /// 逐块累计全局行号，产出 `(每块起始行, 每块前置留白, 总行数)`。
    fn accumulate_rows(
        &self,
        transcript: &[TranscriptLine],
        thinking_visible: bool,
    ) -> (Vec<usize>, Vec<usize>, usize) {
        let mut starts = Vec::with_capacity(self.entries.len() + 1);
        let mut gaps = Vec::with_capacity(self.entries.len());
        let mut acc = 0usize;
        starts.push(acc);
        gaps.push(0);
        acc += self.entries[INTRO_SLOT]
            .as_ref()
            .and_then(|memo| memo.row_starts.last().copied())
            .unwrap_or(0);
        let mut prev_class = None;
        let mut has_visible = false;
        for (idx, item) in transcript.iter().enumerate() {
            starts.push(acc);
            if !crate::draw::is_visible(item, thinking_visible) {
                gaps.push(0);
                continue;
            }
            let gap = crate::draw::gap_rows(item, prev_class, has_visible, thinking_visible);
            gaps.push(gap);
            acc += gap;
            acc += self.entries[INTRO_SLOT + 1 + idx]
                .as_ref()
                .and_then(|memo| memo.row_starts.last().copied())
                .unwrap_or(0);
            prev_class = Some(crate::draw::LineClass::of(item));
            has_visible = true;
        }
        starts.push(acc);
        (starts, gaps, acc)
    }

    /// 取视窗：从 `top_row` 起、覆盖 `height` 个视觉行；`skip_rows` 是**窗口首行内部**要跳过的视觉行数（交给 `Paragraph::scroll` 的纵向分量）。
    pub fn window(&self, top_row: usize, height: usize) -> Window {
        self.window_impl(top_row, height, None)
    }

    /// 与 [`Self::window`] **共用同一次遍历**，额外给出「屏幕第 y 行来自哪个 `Line` 的第几个视觉行」。
    #[allow(dead_code)]
    pub(crate) fn window_with_rows(&self, top_row: usize, height: usize) -> (Window, Vec<RowRef>) {
        let mut rows = Vec::new();
        let window = self.window_impl(top_row, height, Some(&mut rows));
        (window, rows)
    }

    /// 视窗遍历的**唯一实现**。`rows` 为 `None` ⇒ 不构造 `RowRef`（稳态帧零分配）。
    fn window_impl(
        &self,
        top_row: usize,
        height: usize,
        mut rows: Option<&mut Vec<RowRef>>,
    ) -> Window {
        // `rows` 是**输出参数**：返回时恰为本次窗口的每行来源（与 `top_row` / `height` 对应）。
        if let Some(rows) = rows.as_deref_mut() {
            rows.clear();
        }
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut skip_rows = 0usize;
        if self.total_rows == 0 || height == 0 {
            return Window { lines, skip_rows };
        }
        let top = top_row.min(self.total_rows - 1);
        let mut idx = self.locate_entry(top);
        let mut rel = top - self.starts[idx];
        let mut remaining = height;
        // 窗口首行是**内容行**还是**留白行**：留白行不折行（1 行 1 视觉行），内容行可能被视窗上沿切开。
        let mut first_is_content = false;
        let mut first_line_off = 0usize;
        while idx < self.entries.len() && remaining > 0 {
            let Some(memo) = self.entries[idx].as_ref() else {
                idx += 1;
                rel = 0;
                continue;
            };
            let gap = self.gaps[idx];
            if rel < gap {
                // 视窗上沿落在留白行里：先把剩下的留白行补上（每行 1 视觉行）。
                for _ in 0..(gap - rel) {
                    lines.push(Line::from(""));
                    // 留白行也是 1 个视觉行的来源（`off` 恒 0）；窗口装不下的不记。
                    if remaining > 0
                        && let Some(rows) = rows.as_deref_mut()
                    {
                        rows.push(RowRef {
                            line: (lines.len() - 1) as u32,
                            off: 0,
                        });
                    }
                    remaining = remaining.saturating_sub(1);
                }
                rel = 0;
            } else {
                // 视窗上沿在内容里：跳过本条目已过去的留白行 ⇒ `rel` 变成**内容内**行号。
                rel -= gap;
            }
            let content_rows = memo.row_starts.last().copied().unwrap_or(0);
            if rel >= content_rows {
                // 本条目的内容已看完 ⇒ 换下一条目。
                idx += 1;
                rel = 0;
                continue;
            }
            let (line_idx, line_off) = memo.locate(rel);
            if !first_is_content && lines.is_empty() {
                // 窗口的第一行是内容行：它可能被上沿切开。
                first_is_content = true;
                first_line_off = line_off;
            }
            for k in line_idx..memo.lines.len() {
                let rows_n = memo.row_starts[k + 1] - memo.row_starts[k];
                lines.push(memo.lines[k].clone());
                // 首行可能只显示下半截 ⇒ 它贡献 `rows - line_off` 个可见行。
                let cut = k == line_idx && first_is_content && lines.len() == 1;
                let visible = if cut {
                    rows_n.saturating_sub(line_off)
                } else {
                    rows_n
                };
                // 本 `Line` 的可见行：`off` 从 `line_off` 起（被切开时），窗口装不下的不记。
                let first_off = if cut { line_off } else { 0 };
                let take = visible.min(remaining);
                if take > 0
                    && let Some(rows) = rows.as_deref_mut()
                {
                    let line = (lines.len() - 1) as u32;
                    rows.extend((0..take).map(|j| RowRef {
                        line,
                        off: row_off(first_off + j),
                    }));
                }
                remaining = remaining.saturating_sub(visible);
                if remaining == 0 {
                    break;
                }
            }
            idx += 1;
            rel = 0;
        }
        if first_is_content {
            skip_rows = first_line_off;
        }
        Window { lines, skip_rows }
    }

    /// 窗口覆盖条目的版本号 + 窗口顶的**条目内偏移**折叠成一个 `u64`（无分配）—— 视窗字形缓存的**窗口版本键**；**必含首条目内偏移**（`top_row` 相同不代表内容相同）。
    #[allow(dead_code)]
    pub(crate) fn revision_range(&self, top_row: usize, height: usize) -> u64 {
        if self.total_rows == 0 || height == 0 || self.starts.is_empty() {
            return 0;
        }
        let top = top_row.min(self.total_rows - 1);
        // 窗口覆盖的全局行区间（半开）：`[top, end)`。
        let end = top.saturating_add(height).min(self.total_rows);
        let first = self.locate_entry(top);
        // 最后一个块起始 < `end` 的条目 —— 与 `window_impl` 推进条目的依据同源。
        let last = self
            .starts
            .partition_point(|&start| start < end)
            .saturating_sub(1);
        // 首条目内偏移（含该条目的前置留白）—— 见函数文档。
        let mut hash = mix(0, 13, (top - self.starts[first]) as u64);
        for idx in first..=last.min(self.entries.len().saturating_sub(1)) {
            // 不可见条目不产出行 ⇒ 无版本可言。
            if let Some(memo) = self.entries[idx].as_ref() {
                hash = mix(hash, 14, memo.rev);
            }
        }
        hash
    }

    /// 结构版本号：`reset()` / 宽度变 / `thinking_visible` 翻转 / 换主题时 +1；**不随条目内容变**。
    #[allow(dead_code)]
    pub(crate) fn structural_rev(&self) -> u64 {
        self.structural_rev
    }

    /// 条目版本号分配器的当前值 —— 「内容代次」：只在某条目折行产物真的重算时 `+1`（不动 ⇔ 字形缓存可整份复用）。
    pub(crate) fn rev_alloc(&self) -> u64 {
        self.rev_alloc
    }

    /// 总视觉行数。
    #[allow(dead_code)]
    pub(crate) fn total_rows(&self) -> usize {
        self.total_rows
    }

    /// 当前 wrap 宽度（折行口径，`>= 1`）—— 造 `Buffer` 渲字形时需要它。
    #[allow(dead_code)]
    pub(crate) fn width(&self) -> u16 {
        self.width
    }

    /// 定位某个全局行号落在哪个条目。
    fn locate_entry(&self, row: usize) -> usize {
        if self.starts.is_empty() {
            return 0;
        }
        // 最后一个 `starts[i] <= row` 的 i。不可见条目与后一条同起点 ⇒ 取到的是**可见**那条。
        self.starts
            .partition_point(|&start| start <= row)
            .saturating_sub(1)
            .min(self.entries.len().saturating_sub(1))
    }
}

/// 引言在记忆表里的固定槽位（第 0 块）；transcript 的第 `i` 条占 `INTRO_SLOT + 1 + i`。
const INTRO_SLOT: usize = 0;

/// 引言的内容签名 —— 行文本与行数都变过才算变（宽度变化由 `sync` 的全量作废覆盖）。
fn intro_signature(intro: &[Line<'static>]) -> u64 {
    lines_hash(intro)
}

/// 把一份渲染产物写进记忆 —— 「产物没变 ⇒ 沿用旧版本号与折行」的**唯一**判定点（引言与 transcript 条目共用）。
fn remember(
    previous: Option<EntryMemo>,
    sig: u64,
    lines: Arc<Vec<Line<'static>>>,
    width: u16,
    rev_alloc: &mut u64,
) -> (EntryMemo, bool) {
    let render_sig = lines_hash(&lines);
    let reused = previous
        .as_ref()
        .is_some_and(|previous| previous.render_sig == render_sig);
    // 版本号：产物没变 ⇒ 沿用旧号；否则从分配器取新号（首次渲染同此路径）。
    let rev = if reused {
        previous.as_ref().map_or(0, |previous| previous.rev)
    } else {
        *rev_alloc += 1;
        *rev_alloc
    };
    let row_starts = match previous {
        // 产物没真变（流式节流窗口内）⇒ 折行结果照旧。
        Some(previous) if reused => previous.row_starts,
        _ => line_row_starts(&lines, width),
    };
    // **产物滞后时不得推进 `sig`**：记下源的新哈希而产物还是旧短版本，会让下一帧命中并 `continue` ⇒ 该条永久停在半句话上。
    (
        EntryMemo {
            sig,
            render_sig,
            rev,
            lines,
            row_starts,
        },
        !reused,
    )
}

impl EntryMemo {
    /// 条目内行号 → （行下标，行内偏移）。
    fn locate(&self, rel: usize) -> (usize, usize) {
        if self.lines.is_empty() {
            return (0, 0);
        }
        let k = self
            .row_starts
            .partition_point(|&start| start <= rel)
            .saturating_sub(1)
            .min(self.lines.len() - 1);
        (k, rel - self.row_starts[k])
    }
}

/// 渲染一个 transcript 条目的行（不含前置留白）；assistant 直接交回槽位那块 `Arc`（零拷贝），其余变体现算后封装成 `Arc`。
fn render_entry(
    transcript: &[TranscriptLine],
    cache: &mut RenderCache,
    idx: usize,
    width: usize,
    thinking_visible: bool,
    theme: Palette,
    now: Instant,
) -> Arc<Vec<Line<'static>>> {
    let mut out = Vec::new();
    match crate::draw::push_transcript_line(
        &mut out,
        &transcript[idx],
        width,
        thinking_visible,
        theme,
        cache,
        idx,
        now,
    ) {
        // assistant 走缓存：行已经在那块 `Arc` 里、不进 `out` —— `out` 里的副本直接丢弃。
        Some(lines) => lines,
        None => Arc::new(out),
    }
}

/// 条目内视觉行号 → [`RowRef::off`]：**不得截断**（视觉行号没有窄上界），发布构建取饱和值而非回绕。
fn row_off(off: usize) -> u32 {
    debug_assert!(
        u32::try_from(off).is_ok(),
        "条目内视觉行号 {off} 超出 u32，RowRef::off 无法表示"
    );
    u32::try_from(off).unwrap_or(u32::MAX)
}

/// 逐行折行，返回每行的起始行号（`len = 行数 + 1`）；**逐行折行 == 整段折行**，视窗切片依赖它。
fn line_row_starts(lines: &[Line<'static>], width: u16) -> Vec<usize> {
    let mut starts = Vec::with_capacity(lines.len() + 1);
    let mut acc = 0usize;
    starts.push(0);
    for line in lines {
        let rows = Paragraph::new(Text::from(vec![line.clone()]))
            .wrap(Wrap { trim: false })
            .line_count(width);
        debug_assert!(rows >= 1, "宽 ≥ 1 时每行至少占 1 个视觉行");
        acc += rows.max(1);
        starts.push(acc);
    }
    starts
}

/// 条目内容签名（**廉价**）—— 变了才需要重渲染；只看**长度**不看内容，原地等长改写会漏检。
fn entry_sig(item: &TranscriptLine) -> u64 {
    let mut hash = FNV_OFFSET;
    match item {
        TranscriptLine::User(s) => hash = mix(hash, 1, s.len() as u64),
        TranscriptLine::Assistant(s) => hash = mix(hash, 2, s.len() as u64),
        TranscriptLine::Thinking(s) => hash = mix(hash, 3, s.len() as u64),
        TranscriptLine::Tool {
            name,
            summary,
            result,
            success,
            ..
        } => {
            hash = mix(hash, 4, name.len() as u64);
            hash = mix(hash, 5, summary.len() as u64);
            hash = mix(hash, 6, result.as_ref().map_or(0, |r| r.len() as u64 + 1));
            hash = mix(hash, 7, u64::from(*success));
        }
        TranscriptLine::Summary {
            rounds,
            stop,
            elapsed_secs,
        } => {
            hash = mix(hash, 8, *rounds as u64);
            hash = mix(hash, 9, crate::draw::stop_key(stop));
            hash = mix(hash, 10, u64::from(elapsed_secs.to_bits()));
        }
        TranscriptLine::Error(s) => hash = mix(hash, 11, s.len() as u64),
        TranscriptLine::System(s) => hash = mix(hash, 12, s.len() as u64),
    }
    hash
}

/// 已渲染内容的哈希 —— 判「源变了但产物没变」（流式节流窗口内）。
fn lines_hash(lines: &[Line<'static>]) -> u64 {
    let mut hash = FNV_OFFSET;
    for line in lines {
        for span in &line.spans {
            for byte in span.content.as_bytes() {
                hash = (hash ^ *byte as u64).wrapping_mul(FNV_PRIME);
            }
            // 分隔符：防止相邻 span 的内容拼接出歧义。
            hash = (hash ^ 0xff).wrapping_mul(FNV_PRIME);
        }
        hash = (hash ^ 0xfe).wrapping_mul(FNV_PRIME);
    }
    hash
}

/// 「本条目产物滞后于源」的哨兵 sig：写入后**下一帧必然不命中**并重新渲染；撞上真实 sig 只会多算一次，不会错误命中。
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 混入一个数（`hash = (hash ^ value) * PRIME`）。
fn mix(hash: u64, tag: u64, value: u64) -> u64 {
    let hash = (hash ^ tag).wrapping_mul(FNV_PRIME);
    (hash ^ value).wrapping_mul(FNV_PRIME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::app::App;
    use crate::theme::ThemeKind;
    use crate::view::CodingView;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn app_with(lines: Vec<TranscriptLine>) -> App {
        let mut app = App::new(CodingView::for_test());
        // 本文件的用例测的是 transcript 自己的几何（首条贴顶、留白行数…），引言会把那些数字整体平移 ⇒ 一律关掉。
        app.show_intro = false;
        app.transcript = lines;
        app
    }

    fn sample() -> App {
        app_with(vec![
            TranscriptLine::User("问题：这段代码怎么读？".into()),
            TranscriptLine::Assistant(
                "# 标题\n\n这是 **粗体** 与 `code` 的一段中文正文。\n\n- 要点一\n- 要点二\n".into(),
            ),
            TranscriptLine::Thinking("先想想再答。".into()),
            TranscriptLine::User("继续".into()),
            TranscriptLine::Assistant("| 名称 | 值 |\n| -- | -- |\n| 中文 | 数字 |\n".into()),
        ])
    }

    /// **回归：流式结束后静止若干帧，末条必须显示到最后一段增量** —— 末条仍是 transcript 末尾时 `sync_len` 的「增长即上一条结束」永不触发，节流给出的旧产物若被当成最终态写进 memo，屏上就永久停在某个中间状态。
    #[test]
    fn streaming_tail_settles_after_idle_frames() {
        let w = 80u16;
        let full = "第一段完整的话，后面还有很多内容要展开。";
        // 只流出前 6 个字符时的中间态。
        let head: String = full.chars().take(6).collect();

        let mut app = app_with(vec![TranscriptLine::Assistant(head.clone())]);
        let t0 = Instant::now();
        let intro = intro_of(&app, w, ThemeKind::default().palette());
        let mut cache = app.md_cache.borrow_mut();
        let mut layout = TranscriptLayout::default();

        // 第 1 帧：节流窗口内 —— 有意的中间态（此时短是正常的）。
        layout.sync(
            &app.transcript,
            &intro,
            &mut cache,
            app.thinking_visible,
            ThemeKind::default().palette(),
            w,
            t0,
        );

        // 源文本长完了（模拟后续增量已并入 transcript）。
        app.transcript = vec![TranscriptLine::Assistant(full.to_string())];

        // 第 2 帧：**落在节流窗口内** —— 缓存有意返回旧（更短）产物，而源文本已长完。
        layout.sync(
            &app.transcript,
            &intro,
            &mut cache,
            app.thinking_visible,
            ThemeKind::default().palette(),
            w,
            t0 + crate::cache::RENDER_THROTTLE / 2,
        );

        // 第 3 帧：已过节流窗口，**源文本没再变** ⇒ 必须重新渲染并显示完整文本。
        layout.sync(
            &app.transcript,
            &intro,
            &mut cache,
            app.thinking_visible,
            ThemeKind::default().palette(),
            w,
            t0 + crate::cache::RENDER_THROTTLE * 10,
        );

        let rendered: String = layout
            .entries
            .last()
            .and_then(|e| e.as_ref())
            .map(|e| {
                e.lines
                    .iter()
                    .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
                    .collect::<String>()
            })
            .unwrap_or_default();
        // 比对前剔除断点：`md::render` 给正文插了 U+200B，会把中文子串切开。
        let rendered = crate::breakpoints::strip_breakpoints(&rendered);
        assert!(
            rendered.contains(full),
            "流式结束后末条必须完整；实际渲染 = {rendered:?}（源 = {full:?}）"
        );
    }

    /// **N4（layout 层）**：逐条目的折行行数之和 == 整段折行的行数（视窗切片依赖它）。
    #[test]
    fn test_total_rows_equals_whole_line_count() {
        for w in [20u16, 40, 80, 120] {
            for thinking_visible in [false, true] {
                let mut app = sample();
                app.thinking_visible = thinking_visible;
                let total = {
                    let intro = intro_of(&app, w, ThemeKind::default().palette());
                    let mut cache = app.md_cache.borrow_mut();
                    let mut layout = TranscriptLayout::default();
                    layout
                        .sync(
                            &app.transcript,
                            &intro,
                            &mut cache,
                            thinking_visible,
                            ThemeKind::default().palette(),
                            w,
                            Instant::now(),
                        )
                        .total_rows
                };
                // 重新取整段文本（此时 md 缓存已命中 ⇒ 与 layout 读的是同一份产物）。
                let text = crate::draw::build_text(&app, w as usize, Instant::now());
                let whole = Paragraph::new(text)
                    .wrap(Wrap { trim: false })
                    .line_count(w);
                assert_eq!(
                    total, whole,
                    "w={w} thinking={thinking_visible}：逐条目折行之和必须等于整段折行"
                );
            }
        }
    }

    /// 剥掉零宽断点 —— 布局层产出的行含它们（见 `crate::breakpoints`）。
    fn strip_zwsp(s: &str) -> String {
        s.chars().filter(|c| *c != '\u{200B}').collect()
    }

    /// 视窗的两端：**顶行**取到内容的第一行，**末行**取到内容的最后一行。
    #[test]
    fn test_window_anchors_at_both_ends() {
        let app = sample();
        let w = 40u16;
        // 同步与取整段文本**分两段**做 —— `build_text` 自己也要借 md 缓存（`RefCell` 不可重入）。
        let total = {
            let intro = intro_of(&app, w, ThemeKind::default().palette());
            let mut cache = app.md_cache.borrow_mut();
            let mut layout = TranscriptLayout::default();
            layout
                .sync(
                    &app.transcript,
                    &intro,
                    &mut cache,
                    true,
                    ThemeKind::default().palette(),
                    w,
                    Instant::now(),
                )
                .total_rows
        };
        assert!(total > 3, "前置：内容不止几行");
        let mut layout = TranscriptLayout::default();
        {
            let intro = intro_of(&app, w, ThemeKind::default().palette());
            let mut cache = app.md_cache.borrow_mut();
            layout.sync(
                &app.transcript,
                &intro,
                &mut cache,
                true,
                ThemeKind::default().palette(),
                w,
                Instant::now(),
            );
        }

        let head = layout.window(0, 1);
        assert_eq!(head.skip_rows, 0, "顶行不必跳过行内偏移");
        assert_eq!(head.lines.len(), 1, "只要一行");
        // 行内容含 CJK 零宽断点 ⇒ 比对前先剥掉，否则 `contains("问题")` 会判成不匹配。
        let head_text = strip_zwsp(&head.lines[0].to_string());
        assert!(
            head_text.contains("问题"),
            "顶行必须是第一条内容：{head_text:?}"
        );

        let tail = layout.window(total - 1, 1);
        assert_eq!(tail.lines.len(), 1, "末行只要一行");
        // 末行 = 整段文本的最后一行（表格的底边框也算内容的一部分）。
        let whole = crate::draw::build_text(&app, w as usize, Instant::now());
        assert_eq!(
            tail.lines[0].to_string(),
            whole.lines.last().expect("整段非空").to_string(),
            "末行必须是整段的最后一行"
        );
    }

    /// **不重复渲染**：条目没变 ⇒ 再次同步**不重新解析** markdown。
    #[test]
    fn test_unchanged_entries_are_not_re_rendered() {
        let app = sample();
        let w = 40u16;
        crate::md::reset_render_calls();
        let theme = ThemeKind::default().palette();
        let intro = intro_of(&app, w, theme);
        {
            let mut cache = app.md_cache.borrow_mut();
            let mut layout = TranscriptLayout::default();
            layout.sync(
                &app.transcript,
                &intro,
                &mut cache,
                true,
                theme,
                w,
                Instant::now(),
            );
        }
        let first = crate::md::render_calls();
        assert!(first > 0, "前置：首轮确实渲染了");
        {
            let mut cache = app.md_cache.borrow_mut();
            let mut layout = TranscriptLayout::default();
            layout.sync(
                &app.transcript,
                &intro,
                &mut cache,
                true,
                theme,
                w,
                Instant::now(),
            );
        }
        assert_eq!(
            crate::md::render_calls(),
            first,
            "内容未变 ⇒ 不得重新解析（折行结果按条目记住）"
        );
    }

    /// 同步一次（把 `md_cache` 的 `RefCell` 守卫封在内部 —— 用例里不重入借用）；主题取默认色板。
    fn sync_once(
        app: &App,
        layout: &mut TranscriptLayout,
        width: u16,
        thinking_visible: bool,
        now: Instant,
    ) -> SyncResult {
        sync_once_with_theme(
            app,
            layout,
            width,
            thinking_visible,
            ThemeKind::default().palette(),
            now,
        )
    }

    fn sync_once_with_theme(
        app: &App,
        layout: &mut TranscriptLayout,
        width: u16,
        thinking_visible: bool,
        theme: Palette,
        now: Instant,
    ) -> SyncResult {
        let intro = intro_of(app, width, theme);
        let mut cache = app.md_cache.borrow_mut();
        layout.sync(
            &app.transcript,
            &intro,
            &mut cache,
            thinking_visible,
            theme,
            width,
            now,
        )
    }

    /// 引言（布局的第 0 块）—— 与 `app::sync_scroll_state` 同一份取法（含测试开关）。
    fn intro_of(app: &App, width: u16, _theme: Palette) -> Vec<Line<'static>> {
        app.intro_lines(width)
    }

    fn synced(app: &App, width: u16, thinking_visible: bool, now: Instant) -> TranscriptLayout {
        let mut layout = TranscriptLayout::default();
        sync_once(app, &mut layout, width, thinking_visible, now);
        layout
    }

    /// 整段渲染的**逐视觉行**结果 —— 语义对照的参考答案；调用方必须先让 `app` 的思考可见性与 `layout.sync` 一致。
    fn whole_render_rows(app: &App, width: u16, total: usize) -> Vec<String> {
        let text = crate::draw::build_text(app, width as usize, Instant::now());
        let backend = TestBackend::new(width.max(1), total.min(u16::MAX as usize) as u16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let para = Paragraph::new(text).wrap(Wrap { trim: false });
                f.render_widget(para, f.area());
            })
            .unwrap();
        buffer_rows(terminal.backend().buffer())
    }

    /// 单个 `Line` 的**第 `off` 个视觉行** —— 解码 [`RowRef`] 的参考路径：画到 `off + 1` 行高再取末行，**不用 `Paragraph::scroll`**（跳行后 `WordWrapper` 的跨 `Line` 残留会让折行位置偏移）。
    fn rendered_row(line: &Line<'static>, width: u16, off: usize) -> String {
        let height = (off + 1).min(u16::MAX as usize) as u16;
        let backend = TestBackend::new(width.max(1), height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let para =
                    Paragraph::new(Text::from(vec![line.clone()])).wrap(Wrap { trim: false });
                f.render_widget(para, f.area());
            })
            .unwrap();
        buffer_rows(terminal.backend().buffer())
            .get(off)
            .cloned()
            .unwrap_or_default()
    }

    fn buffer_rows(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
        let width = buffer.area().width as usize;
        buffer
            .content()
            .chunks(width)
            .map(|row| row.iter().map(|c| c.symbol()).collect())
            .collect()
    }

    /// **M1 同分配**：assistant 条目的 `EntryMemo.lines` 与 `RenderCache` 对应槽位是同一个 `Arc`（零拷贝）。
    #[test]
    fn m1_entry_memo_shares_cache_arc() {
        let app = app_with(vec![TranscriptLine::Assistant(
            "# 标题\n\n正文 **粗体** 与 `code` 的一段话。".into(),
        )]);
        let width = 40u16;
        let theme = ThemeKind::default().palette();
        let intro = intro_of(&app, width, theme);
        let mut cache = app.md_cache.borrow_mut();
        let mut layout = TranscriptLayout::default();
        layout.sync(
            &app.transcript,
            &intro,
            &mut cache,
            true,
            theme,
            width,
            Instant::now(),
        );
        let memo_lines = layout.entries[slot_of(0)]
            .as_ref()
            .expect("assistant 条目必有记忆")
            .lines
            .clone();
        let slot_lines = cache.slot_lines(0).expect("assistant 的槽位必已填充");
        assert!(
            std::sync::Arc::ptr_eq(&memo_lines, &slot_lines),
            "EntryMemo.lines 必须与 RenderCache 槽位共享同一块分配"
        );
    }

    /// **M2 无孤儿**：`reset()` 后布局里不得留任何 `EntryMemo`（否则旧渲染产物成为没人管的孤儿）。
    #[test]
    fn m2_reset_leaves_no_entry_memo() {
        let app = sample();
        let width = 40u16;
        let theme = ThemeKind::default().palette();
        let intro = intro_of(&app, width, theme);
        let mut cache = app.md_cache.borrow_mut();
        let mut layout = TranscriptLayout::default();
        layout.sync(
            &app.transcript,
            &intro,
            &mut cache,
            true,
            theme,
            width,
            Instant::now(),
        );
        assert!(
            layout.entries.iter().any(Option::is_some),
            "前置：同步后应有条目记忆"
        );
        cache.reset();
        layout.reset();
        assert!(
            layout.entries.iter().all(Option::is_none),
            "reset 后不得有任何遗留的 EntryMemo"
        );
    }

    /// V1**：`RowRef` 与视窗遍历的一致性，且**与真实折行逐行对上**；`top` 扫遍**每一个**行号（采样会恰落在行首、掩盖变异）。
    #[test]
    fn test_window_rows_invariants() {
        // `whole_render_rows` 从 `app` 读思考可见性 ⇒ 必须先调成与 `synced` 传入的一致。
        let mut app = sample();
        app.thinking_visible = true;
        let width = 12u16;
        let layout = synced(&app, width, true, Instant::now());
        let total = layout.total_rows();
        assert!(total > 6, "前置：样本需多于几行（实际 {total}）");
        assert!(total < u16::MAX as usize, "前置：参考渲染要一次放进缓冲区");
        let reference = whole_render_rows(&app, width, total);
        assert_eq!(
            reference.len(),
            total,
            "前置：整段渲染的行数 == 布局总行数（N4）"
        );
        for top in 0..total {
            for h in [1usize, 3, 7, total] {
                let (window, rows) = layout.window_with_rows(top, h);
                let ctx = format!("top={top} h={h} total={total}");
                // 窗口恰有 `min(h, 剩余可见行)` 行 —— **等号**：少记一行或漏掉首行剩余部分都会红。
                assert_eq!(
                    rows.len(),
                    h.min(total - top),
                    "{ctx}：行映射必须恰为窗口覆盖的视觉行数"
                );
                assert!(!rows.is_empty(), "{ctx}：窗口非空 ⇒ 行映射非空");
                assert_eq!(
                    rows[0].off as usize, window.skip_rows,
                    "{ctx}：首行偏移必须与 skip_rows 一致"
                );
                for (y, r) in rows.iter().enumerate() {
                    assert!(
                        (r.line as usize) < window.lines.len(),
                        "{ctx}：rows[{y}].line 越界（窗口 {} 行）",
                        window.lines.len()
                    );
                    if y > 0 {
                        let prev = rows[y - 1];
                        assert!(prev.line <= r.line, "{ctx}：rows[{y}].line 必须单调不减");
                        if prev.line == r.line {
                            assert_eq!(r.off, prev.off + 1, "{ctx}：同一 Line 内 off 必须逐行递增");
                        }
                    }
                    // 语义对照：解码出的那一行 == 整段渲染的第 `top + y` 行。
                    let decoded =
                        rendered_row(&window.lines[r.line as usize], width, r.off as usize);
                    assert_eq!(
                        decoded,
                        reference[top + y],
                        "{ctx}：第 {y} 行（line={} off={}）与整段渲染的第 {} 行不一致",
                        r.line,
                        r.off,
                        top + y
                    );
                }
            }
        }
    }

    /// **`RowRef.off` 不得截断**：条目内视觉行号可以远超 `u16`（宽 1 + 7 万字符 ⇒ 7 万余视觉行）。
    #[test]
    fn test_row_ref_off_keeps_visual_row_beyond_u16() {
        let width = 1u16;
        // 宽 1 时每个字符占一个视觉行；`> ` 前缀占 2 行，故第 `n` 个视觉行 == 正文第 `n-2` 格。
        let target = 70_000usize;
        let app = app_with(vec![TranscriptLine::User("x".repeat(target + 2))]);
        let layout = synced(&app, width, true, Instant::now());
        let total = layout.total_rows();
        assert!(
            total > target,
            "前置：单条就能折出 {target} 行以上（实际 {total}）"
        );
        let (window, rows) = layout.window_with_rows(layout.starts[0] + target, 2);
        assert_eq!(rows.len(), 2, "窗口高 2 ⇒ 两行映射");
        assert_eq!(rows[0].line, 0, "整条只有 1 个 `Line`");
        assert_eq!(
            rows[0].off as usize, target,
            "条目内视觉行号必须原样给出（不得截断到 u16）"
        );
        assert_eq!(rows[1].off as usize, target + 1, "后续行逐行递增");
        assert_eq!(window.skip_rows, target, "首行偏移与 rows[0].off 同源");
    }

    /// **同一遍历**：`window()` 与 `window_with_rows().0` 逐字段相同（共用 `window_impl`）。
    #[test]
    fn test_window_with_rows_shares_traversal() {
        let app = sample();
        let width = 32u16;
        let layout = synced(&app, width, true, Instant::now());
        let total = layout.total_rows();
        for top in [0usize, 3, total / 2, total - 1] {
            for h in [1usize, 3, 12, total] {
                let plain = layout.window(top, h);
                let (with_rows, _rows) = layout.window_with_rows(top, h);
                assert_eq!(
                    plain.skip_rows, with_rows.skip_rows,
                    "top={top} h={h}：skip_rows"
                );
                assert_eq!(plain.lines, with_rows.lines, "top={top} h={h}：lines");
            }
        }
    }

    /// 4 行版 `User` 条目 —— 宽 40 下每行恰 1 个视觉行，**改内容不改几何**。
    fn user_block(tag: &str) -> TranscriptLine {
        TranscriptLine::User(format!("{tag}1\n{tag}2\n{tag}3\n{tag}4"))
    }

    /// 六个等高的 `User` 块：每个块 = 2 行留白 + 4 行内容（首块无留白）；引言是第 0 块，故「第 `i` 条」是 `INTRO_SLOT + 1 + i`。
    fn revision_sample() -> App {
        app_with((1..=6).map(|n| user_block(&"p".repeat(n))).collect())
    }

    /// transcript 第 `i` 条对应的辅助函数（引言固定占第 0 槽）。
    fn slot_of(i: usize) -> usize {
        INTRO_SLOT + 1 + i
    }

    /// `revision_range` 只折叠**窗口内**条目 —— 窗口上方 / 下方的条目更新不得打红缓存。
    #[test]
    fn test_revision_range_only_covers_window() {
        let mut app = revision_sample();
        let width = 40u16;
        let base = Instant::now();
        let mut layout = TranscriptLayout::default();
        let result = sync_once(&app, &mut layout, width, true, base);
        assert_eq!(
            layout.total_rows(),
            result.total_rows,
            "只读取值器与同步结果同源"
        );
        assert_eq!(layout.width(), width, "只读取值器回的是折行口径宽度");

        // 窗口位于中部、恰好覆盖第 `k` 个条目的块（留白 + 内容）。
        let k = 3usize;
        let top = layout.starts[k] + 3;
        let h = layout.starts[k + 1] - top;
        let total = layout.total_rows();
        assert!(k > 0 && k + 1 < layout.entries.len(), "前置：上下都有邻居");
        assert!(
            top > total / 4 && top + h < total * 3 / 4,
            "前置：窗口在中部"
        );

        let before = layout.revision_range(top, h);
        assert_ne!(before, 0, "前置：窗口内有条目 ⇒ 版本键非零");
        let starts_k = layout.starts[k];
        let starts_k1 = layout.starts[k + 1];

        // 窗口**上方**的条目：换成等高的另一段（`starts` 不动 ⇒ 窗口内容不变）。
        app.transcript[1] = user_block("zzzz");
        sync_once(
            &app,
            &mut layout,
            width,
            true,
            base + Duration::from_secs(1),
        );
        assert_eq!(
            layout.starts[k], starts_k,
            "前置：上方换成等高的 ⇒ 行号不变"
        );
        assert_eq!(
            layout.revision_range(top, h),
            before,
            "窗口上方条目更新 ⇒ 窗口版本键不得变（否则退化成全量折叠）"
        );

        // 窗口**下方**的条目：窗口下沿恰好压在块边界上。
        assert_eq!(starts_k1, top + h, "前置：下沿压在块边界上");
        app.transcript[k + 1] = user_block("wwwwww");
        sync_once(
            &app,
            &mut layout,
            width,
            true,
            base + Duration::from_secs(2),
        );
        assert_eq!(
            layout.revision_range(top, h),
            before,
            "窗口下方条目更新 ⇒ 窗口版本键不得变（不得多算一行）"
        );

        // 改窗口**内**条目。块号 `k` 对应 transcript 的 `k - 1`（块 0 是引言）。
        app.transcript[k - 1] = user_block("qq");
        sync_once(
            &app,
            &mut layout,
            width,
            true,
            base + Duration::from_secs(3),
        );
        assert_ne!(
            layout.revision_range(top, h),
            before,
            "窗口内条目更新 ⇒ 窗口版本键必须变"
        );
    }

    /// **窗口键必含窗口顶的条目内偏移**：非贴底时内容在**上方**增长 Δ 行、`scroll_offset` 也加 Δ ⇒ `top_row` 不变但窗口内容已换了一批。
    #[test]
    fn test_revision_range_folds_window_top_inner_offset() {
        let mut app = revision_sample();
        let width = 40u16;
        let base = Instant::now();
        let mut layout = TranscriptLayout::default();
        sync_once(&app, &mut layout, width, true, base);

        let k = 3usize;
        let top = layout.starts[k] + 3;
        let h = layout.starts[k + 1] - top;
        let before_key = layout.revision_range(top, h);
        let starts_k = layout.starts[k];
        let before_lines: Vec<String> = layout
            .window(top, h)
            .lines
            .iter()
            .map(|line| line.to_string())
            .collect();
        let rev_of = |layout: &TranscriptLayout, idx: usize| {
            layout.entries[idx].as_ref().map(|memo| memo.rev)
        };
        let before_rev = rev_of(&layout, k);

        // 只长**窗口上方**的条目：块高 +1 行 ⇒ 其下所有 `starts` 下移 1。
        app.transcript[1] = TranscriptLine::User("zz1\nzz2\nzz3\nzz4\nzz5".into());
        sync_once(
            &app,
            &mut layout,
            width,
            true,
            base + Duration::from_secs(1),
        );

        // 前置：窗口顶**行号不变**，上方条目真的变高了，窗口内条目原封不动。
        assert_eq!(
            layout.starts[k],
            starts_k + 1,
            "前置：上方条目长高 1 行（`starts` 下移）"
        );
        assert_eq!(
            rev_of(&layout, k),
            before_rev,
            "前置：窗口内条目未被重算 ⇒ 覆盖条目的版本号没变"
        );
        let after_lines: Vec<String> = layout
            .window(top, h)
            .lines
            .iter()
            .map(|line| line.to_string())
            .collect();
        assert_ne!(before_lines, after_lines, "前置：窗口内容确实换了");

        // 行号与覆盖条目的 `rev` 都没变 —— 唯一的区别是条目内偏移。
        assert_ne!(
            layout.revision_range(top, h),
            before_key,
            "窗口顶在条目内的偏移变了 ⇒ 窗口版本键必须变"
        );
    }

    /// `recomputed_entries` 数的是**真正重算**的条目。
    #[test]
    fn test_recomputed_entries_counts_real_rerenders() {
        let mut app = sample();
        let width = 40u16;
        let base = Instant::now();
        let mut layout = TranscriptLayout::default();
        let first = sync_once(&app, &mut layout, width, true, base).recomputed_entries;
        assert!(first > 0, "首轮每条都要算");
        assert_eq!(
            sync_once(&app, &mut layout, width, true, base).recomputed_entries,
            0,
            "内容未变 ⇒ 一次重算都不该有"
        );
        // 改**非 assistant** 条目：`RenderCache` 的前提是 assistant 源文本只增不减。
        app.transcript[0] = TranscriptLine::User("换一个问题：这次写得长一些。".into());
        assert_eq!(
            sync_once(
                &app,
                &mut layout,
                width,
                true,
                base + Duration::from_secs(1)
            )
            .recomputed_entries,
            1,
            "改一条 ⇒ 只重算那一条"
        );
    }

    /// `structural_rev` 只随**结构**（reset / 宽度 / thinking）变，不随条目内容变。
    #[test]
    fn test_structural_rev_only_tracks_structure() {
        let mut app = sample();
        let now = Instant::now();
        let mut layout = TranscriptLayout::default();

        sync_once(&app, &mut layout, 40, true, now);
        let base = layout.structural_rev();
        assert!(base > 0, "首次同步换掉了整个行号空间（宽度 0 → 40）");

        sync_once(&app, &mut layout, 40, true, now);
        assert_eq!(
            layout.structural_rev(),
            base,
            "同宽同 thinking ⇒ 结构版本不动"
        );

        // 只改内容（且是**非 assistant** 条目 —— 缓存前提是 assistant 源只增不减）。
        app.transcript[3] = TranscriptLine::User("继续（改写过的同一问）".into());
        sync_once(&app, &mut layout, 40, true, now + Duration::from_secs(1));
        assert_eq!(layout.structural_rev(), base, "只内容变 ⇒ 结构版本不动");

        sync_once(&app, &mut layout, 30, true, now + Duration::from_secs(2));
        assert_eq!(layout.structural_rev(), base + 1, "宽度变 ⇒ +1");

        sync_once(&app, &mut layout, 30, false, now + Duration::from_secs(3));
        assert_eq!(layout.structural_rev(), base + 2, "thinking 翻转 ⇒ +1");

        layout.reset();
        assert_eq!(layout.structural_rev(), base + 3, "reset ⇒ +1");
    }

    /// 可见条目数（`recomputed_entries` 的期望值就是它）。
    fn visible_count(app: &App, thinking_visible: bool) -> usize {
        app.transcript
            .iter()
            .filter(|item| crate::draw::is_visible(item, thinking_visible))
            .count()
    }

    /// **主题进失效判据（布局层）**：换主题 ⇒ 全部条目重算（`EntryMemo.lines` 里的颜色已经烘进去了）。
    #[test]
    fn theme_change_invalidates_all_entries() {
        let app = sample();
        let w = 40u16;
        let now = Instant::now();
        // 起点取**非**默认主题：同时钉住「初始状态就是 `ThemeKind::default().palette()`」这条约定。
        let a = ThemeKind::Nord.palette();
        let b = ThemeKind::GruvboxDark.palette();
        assert_ne!(a, b, "前置：两套色板必须不同");
        let visible = visible_count(&app, true);
        assert!(visible > 0, "前置：样本有可见条目");

        let mut layout = TranscriptLayout::default();
        // 先用 A 同步两次，确保 `self.theme` 已稳定在 A（否则第二行只是「首帧」）。
        sync_once_with_theme(&app, &mut layout, w, true, a, now);
        assert_eq!(
            sync_once_with_theme(&app, &mut layout, w, true, a, now).recomputed_entries,
            0,
            "前置：同主题同宽度 ⇒ 不重算"
        );

        // 只换主题：宽度、内容、时刻都不变。
        let result = sync_once_with_theme(&app, &mut layout, w, true, b, now);
        assert_eq!(
            result.recomputed_entries, visible,
            "换主题 ⇒ 全部可见条目都要重算（不得沿用已上色的旧行）"
        );
        assert!(!result.width_changed, "前置：宽度没变");
        assert_eq!(layout.theme, b, "同步后必须记住新色板");
    }

    /// **同一主题连续 `sync` 不得每次判「变了」**：`self.theme` 必须**在分支之外**也更新，否则每帧全量重算；取**非**默认主题才测得出这个漏更新。
    #[test]
    fn same_theme_repeated_sync_recomputes_nothing() {
        let app = sample();
        let w = 40u16;
        let now = Instant::now();
        let a = ThemeKind::Nord.palette();
        let mut layout = TranscriptLayout::default();

        let first = sync_once_with_theme(&app, &mut layout, w, true, a, now);
        assert!(first.recomputed_entries > 0, "首轮必然全算");
        assert_eq!(layout.theme, a, "同步后必须记住传入的色板");

        // 宽度、内容、主题全部不变：一次重算都不该有。
        for round in 1..=2 {
            assert_eq!(
                sync_once_with_theme(&app, &mut layout, w, true, a, now).recomputed_entries,
                0,
                "第 {round} 次同主题同步不得重算（`self.theme` 必须在分支外更新）"
            );
            assert_eq!(layout.theme, a, "第 {round} 次同主题同步后色板不变得被记住");
        }
    }

    /// `rev_alloc` 单调递增；产物没变的那次**不**消耗新号。
    #[test]
    fn test_rev_alloc_monotonic_and_no_waste() {
        let mut app = app_with(vec![TranscriptLine::Assistant("abc".into())]);
        let width = 40u16;
        let base = Instant::now();
        let mut layout = TranscriptLayout::default();

        sync_once(&app, &mut layout, width, true, base);
        let rev0 = layout.entries[slot_of(0)].as_ref().expect("已渲染").rev;
        assert_eq!(layout.rev_alloc, rev0, "首次渲染从分配器取新号");

        // 节流窗口内增长：**源**变了、**产物**没变 ⇒ 不换号、不消耗新号。
        app.transcript[0] = TranscriptLine::Assistant("abcd".into());
        let result = sync_once(
            &app,
            &mut layout,
            width,
            true,
            base + Duration::from_millis(10),
        );
        assert_eq!(result.recomputed_entries, 0, "产物没变 ⇒ 不算重算");
        assert_eq!(
            layout.entries[slot_of(0)].as_ref().expect("已渲染").rev,
            rev0,
            "不换号"
        );
        assert_eq!(layout.rev_alloc, rev0, "不消耗新号");

        // 过了节流窗口、且源再变一次（只改长度 ⇒ 布局签名也会变）⇒ 真重算 ⇒ 换号。
        app.transcript[0] = TranscriptLine::Assistant("abcde".into());
        sync_once(
            &app,
            &mut layout,
            width,
            true,
            base + Duration::from_secs(1),
        );
        let rev1 = layout.entries[slot_of(0)].as_ref().expect("已渲染").rev;
        assert!(rev1 > rev0, "重算 ⇒ 必须换新号（{rev1} > {rev0}）");
        assert_eq!(layout.rev_alloc, rev1, "分配器与最新分配号一致");
    }
}
