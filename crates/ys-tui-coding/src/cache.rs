//! assistant 渲染产物的记忆 + 流式节流：键为 `(槽下标, src.len(), width)`，仅 Assistant 槽位被填充；回放与 `/clear` 替换 transcript 后**必须显式 [`RenderCache::reset`]** —— 等长替换会绕开 `sync_len` 的缩短分支而假命中。

use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::text::Line;

use crate::md;
use crate::styles::AssistantStyles;
use crate::theme::{Palette, ThemeKind};

/// 流式节流窗口：距上次渲染不足此时长时**沿用上次产物**（设计 §2.5）。
pub(crate) const RENDER_THROTTLE: Duration = Duration::from_millis(100);

/// 单条源文本超过此字节数则**不入缓存**（退化每帧现算，避免内存失控，设计 §2.5）。
const MAX_CACHED_SRC: usize = 256 * 1024;

/// 一个已渲染槽位。
struct Slot {
    /// 渲染时源文本的字节长度（键的一部分）。
    len: usize,
    /// 渲染时使用的宽度（键的一部分）。
    width: usize,
    /// 渲染产物（与 `EntryMemo` 共享同一块分配）。
    lines: Arc<Vec<Line<'static>>>,
    /// 上次渲染时刻（节流用；由调用方注入）。
    rendered_at: Instant,
    /// 已标记「该条结束」：下次取用时忽略节流、必算（设计 §2.5 边界 ②）。
    forced: bool,
}

/// [`RenderCache::lines_for`] 的返回：行 + **这份行是否滞后于源**；`stale` 只出现在节流窗口内，若调用方把它当成「源已渲染完」记下，那一条会**永久**停在半句话上。
pub(crate) struct Rendered {
    /// 渲染产物（与缓存槽位共享同一块分配）。
    pub lines: Arc<Vec<Line<'static>>>,
    /// `true` = 源比这份产物长，下一帧（越过节流窗口后）会给出更长的产物；现有调用方只比较产物本身，故当前无读者。
    #[allow(dead_code)]
    pub stale: bool,
}

/// 让只关心「拿到行」的调用方继续按切片用；`stale` 语义保留在字段上，不隐式丢弃。
impl std::ops::Deref for Rendered {
    type Target = [Line<'static>];
    fn deref(&self) -> &Self::Target {
        &self.lines[..]
    }
}

/// assistant 渲染产物的记忆缓存 + 流式节流状态（节流状态存在本结构内，令布局与画面读到同一份上次产物）。
pub(crate) struct RenderCache {
    slots: Vec<Option<Slot>>,
    /// 最近一次被 `lines_for` 请求的槽位 —— `sync_len` 增长时据此把「上一条」标记为结束。
    streaming: Option<usize>,
    /// 超长单条（`> MAX_CACHED_SRC`）的**暂存产物**：只服务退化路径，**不写 slot**，每次退化渲染覆写它。
    scratch: Arc<Vec<Line<'static>>>,
    /// 当前色板。**只由 [`RenderCache::set_theme`] 改**，不参与命中判定（键仍是 `(len, width)`）；非测试构建下只被本模块用例读。
    #[allow(dead_code)]
    theme: Palette,
}

/// 手写而非 `derive`：[`Palette`] 刻意不实现 `Default`，故这里显式取 [`ThemeKind::default`] 的色板。
impl Default for RenderCache {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            streaming: None,
            scratch: Arc::new(Vec::new()),
            theme: ThemeKind::default().palette(),
        }
    }
}

impl RenderCache {
    /// 令槽位数量与 transcript 对齐；**增长即意味着「上一条」结束**，标记其 `forced` 以免最后一段增量永久不显示。
    pub fn sync_len(&mut self, transcript_len: usize) {
        if transcript_len > self.slots.len() {
            if let Some(prev) = self.streaming
                && let Some(slot) = self.slots.get_mut(prev).and_then(Option::as_mut)
            {
                slot.forced = true;
            }
            self.slots.resize_with(transcript_len, || None);
        } else if transcript_len < self.slots.len() {
            self.slots.truncate(transcript_len);
            if self.streaming.is_some_and(|s| s >= transcript_len) {
                self.streaming = None;
            }
        }
    }

    /// 作废 `idx` 及其之后的全部槽位 —— 流式尝试被丢弃后重放同一槽位时必须显式作废，不能靠 [`Self::sync_len`] 兜。
    pub fn reset_from(&mut self, idx: usize) {
        self.slots.truncate(idx);
        if self.streaming.is_some_and(|s| s >= idx) {
            self.streaming = None;
        }
    }

    /// 清空全部槽位 —— **回放（`/resume`）专用**，transcript 将被整体替换；`scratch` 不清（每次退化渲染都整体覆写它，不参与命中判定）。
    pub fn reset(&mut self) {
        self.slots.clear();
        self.streaming = None;
    }

    /// 换主题 ⇒ 所有渲染产物作废（槽位里存的是**已上色**的行，而键不含主题）；**色板未变时直接返回**，主题浮层逐键预览不该白清一屏。
    // 消费方是 `App::set_theme`（`app.rs`，唯一失效入口）。
    #[allow(dead_code)]
    pub fn set_theme(&mut self, palette: Palette) {
        if palette == self.theme {
            return;
        }
        self.theme = palette;
        self.reset();
    }

    /// 显式标记某槽位「该条结束」：下次取用忽略节流、必算（该条结束不必紧跟一条新 transcript 行时用）。
    pub fn finish(&mut self, idx: usize) {
        if let Some(slot) = self.slots.get_mut(idx).and_then(Option::as_mut) {
            slot.forced = true;
        }
    }

    /// 取该槽位的渲染行：命中则复用，否则调 [`md::render`] 并记住；`now` **必须由调用方注入**（否则节流无法确定性单测），返回切片不得带出 `RefMut` 守卫、不得重入 `borrow_mut()`。
    pub fn lines_for(
        &mut self,
        idx: usize,
        src: &str,
        width: usize,
        styles: AssistantStyles,
        now: Instant,
    ) -> Rendered {
        if self.slots.len() <= idx {
            self.slots.resize_with(idx + 1, || None);
        }
        let oversized = src.len() > MAX_CACHED_SRC;
        let hit = self.slots[idx].as_ref().is_some_and(|slot| {
            !oversized
                && slot.width == width
                && !slot.forced
                && (slot.len == src.len()
                    // 键未变（内容相同）⇒ 永久命中，与时刻无关。
                    || (src.len() > slot.len
                        // 正在增长：键（len）每 delta 都变，整条重解析收益为零 ⇒ 节流窗口内沿用上次产物。
                        && now.saturating_duration_since(slot.rendered_at) < RENDER_THROTTLE))
        });
        if oversized {
            // 超长单条**不入缓存**：渲染进 scratch 并返回，不写 slot ⇒ 每次取用都重算（非重入 `borrow_mut`）。
            self.scratch = Arc::new(md::render(src, width, styles));
            self.streaming = Some(idx);
            return Rendered {
                lines: Arc::clone(&self.scratch),
                stale: false,
            };
        }
        // **产物是否滞后于源**：命中但源已更长 ⇒ 本次返回的是上一帧的（更短）产物（只在节流窗口内发生）。
        let stale = hit && src.len() > self.slots[idx].as_ref().map_or(0, |s| s.len);
        if !hit {
            // 「长度相等即内容相同」的前提：同宽度下源文本只增不减。
            debug_assert!(
                self.slots[idx]
                    .as_ref()
                    .is_none_or(|slot| slot.width != width || src.len() >= slot.len),
                "assistant 源文本在尾部增长的前提下不应缩短（改历史须升级为内容哈希）",
            );
            let lines = Arc::new(md::render(src, width, styles));
            self.slots[idx] = Some(Slot {
                len: src.len(),
                width,
                lines,
                rendered_at: now,
                forced: false,
            });
        }
        self.streaming = Some(idx);
        // 交回槽位那块分配 —— 与槽位之外唯一的 owner 共享，不做深拷。
        let lines = Arc::clone(&self.slots[idx].as_ref().expect("slot 已在上方填充").lines);
        Rendered { lines, stale }
    }

    /// 该槽位当前持有的产物 `Arc`（供用例钉「与 `EntryMemo` 同一块分配」）；未缓存 ⇒ `None`。
    #[cfg(test)]
    pub(crate) fn slot_lines(&self, idx: usize) -> Option<Arc<Vec<Line<'static>>>> {
        self.slots
            .get(idx)
            .and_then(Option::as_ref)
            .map(|slot| Arc::clone(&slot.lines))
    }

    /// 该槽位当前是否**空**（未缓存）—— 供用例钉住「超长单条没进缓存」。
    #[cfg(test)]
    fn slot_is_none(&self, idx: usize) -> bool {
        self.slots.get(idx).is_none_or(Option::is_none)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeKind;

    fn flat_all(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn flat_len(lines: &[Line<'static>]) -> usize {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.len()).sum::<usize>())
            .sum()
    }

    /// 纯 memo：同一输入重算得到**逐字节相同**的产物（清空/重算只损失 CPU，不改输出）。
    #[test]
    fn pure_memo_rerender_is_identical() {
        let mut cache = RenderCache::default();
        let base = Instant::now();
        let first: Vec<Line<'static>> = cache
            .lines_for(
                0,
                "# T\n\nbody **x**",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                base,
            )
            .to_vec();
        cache.finish(0);
        let second: Vec<Line<'static>> = cache
            .lines_for(
                0,
                "# T\n\nbody **x**",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                base,
            )
            .to_vec();
        assert_eq!(first, second, "重算产物应与首次逐字节一致");
        assert_eq!(flat_all(&first), flat_all(&second));
    }

    /// 节流窗口内同键复用（不重算）。
    #[test]
    fn same_key_within_window_reuses() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        let base = Instant::now();
        cache.lines_for(
            0,
            "hello world",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        );
        cache.lines_for(
            0,
            "hello world",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base + Duration::from_millis(50),
        );
        assert_eq!(md::render_calls(), 1, "窗口内应复用、不重算");
    }

    /// 键的**长度**要素独立失效：同宽度、同内容长度 ⇒ 永久命中；长度一变（且过了节流窗口）⇒ 必重算。
    #[test]
    fn len_change_forces_rerender_after_window() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        let base = Instant::now();
        let later = base + Duration::from_millis(200); // 已过 RENDER_THROTTLE 窗口
        cache.lines_for(
            0,
            "aaaa",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        );
        // 同一时刻、同一长度：永久命中，不重算
        cache.lines_for(
            0,
            "aaaa",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            later,
        );
        assert_eq!(md::render_calls(), 1, "长度相同应永久命中");
        // 长度 +1：键变 ⇒ 重算
        let out = cache
            .lines_for(
                0,
                "aaaaa",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                later,
            )
            .to_vec();
        assert_eq!(md::render_calls(), 2, "长度变化应重算");
        assert_eq!(flat_all(&out), "aaaaa");
    }

    /// 键的**宽度**要素独立失效（M2 的对应用例）：即便长度与时刻都不变，宽度变化也必须重算。
    #[test]
    fn width_change_forces_rerender() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        let base = Instant::now();
        cache.lines_for(
            0,
            "abcd",
            40,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        );
        cache.lines_for(
            0,
            "abcd",
            80,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        ); // 同一时刻、同长度，仅宽度不同
        assert_eq!(md::render_calls(), 2, "宽度变化应重算（键必须含 width）");
    }

    /// 键的**槽下标**要素：不同槽位互不干扰。
    #[test]
    fn different_idx_are_independent_slots() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        cache.sync_len(2);
        let base = Instant::now();
        cache.lines_for(
            0,
            "one",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        );
        cache.lines_for(
            1,
            "two",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        );
        assert_eq!(md::render_calls(), 2);
        // 再取回 idx 0/1，窗口内均命中
        assert_eq!(
            flat_all(&cache.lines_for(
                0,
                "one",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                base
            )),
            "one"
        );
        assert_eq!(
            flat_all(&cache.lines_for(
                1,
                "two",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                base
            )),
            "two"
        );
        assert_eq!(md::render_calls(), 2);
    }

    /// `sync_len` 增长 ⇒ 上一条被标记结束，下次取用忽略节流、必算。
    #[test]
    fn sync_len_growth_finishes_previous_line() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        cache.sync_len(1);
        let base = Instant::now();
        cache.lines_for(
            0,
            "grow",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        ); // streaming = 0
        assert_eq!(md::render_calls(), 1);
        // 下一条出现（transcript 增长）→ 上一条结束
        cache.sync_len(2);
        cache.lines_for(
            0,
            "grow",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base + Duration::from_millis(1),
        );
        assert_eq!(md::render_calls(), 2, "上一条结束后必须重算一次");
    }

    /// 显式 `finish` 亦强制重算。
    #[test]
    fn explicit_finish_forces_rerender() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        let base = Instant::now();
        cache.lines_for(
            0,
            "fin",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        );
        cache.finish(0);
        cache.lines_for(
            0,
            "fin",
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        ); // 同刻同键，但已 forced
        assert_eq!(md::render_calls(), 2);
    }

    /// **N6（最易假绿）**：回放用**等长**内容替换 transcript 时，不得复用旧槽位的产物。
    #[test]
    fn n6_reset_prevents_equal_length_collision() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        cache.sync_len(1);
        let base = Instant::now();

        let a = cache
            .lines_for(
                0,
                "AAAA",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                base,
            )
            .to_vec();
        assert_eq!(flat_all(&a), "AAAA", "先填充 A 的产物");
        assert_eq!(md::render_calls(), 1);

        // 回放：清屏后立刻 extend 到**相同长度** —— 长度没变，键看起来「没变」。
        cache.reset();
        let b = cache
            .lines_for(
                0,
                "BBBB",
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                base,
            )
            .to_vec();

        assert_eq!(flat_all(&b), "BBBB", "回放后必须重渲染，不得复用等长旧产物");
        assert!(
            !flat_all(&b).contains("AAAA"),
            "屏上不得残留 A 的文本：{:?}",
            flat_all(&b)
        );
        assert_eq!(md::render_calls(), 2, "reset 后即便同键也必须重算");
    }

    /// 单条 > 256 KiB 不入缓存：同键同刻也每次重算，且**槽位保持为空**（真的没进缓存）。
    #[test]
    fn oversized_src_is_not_cached() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        let base = Instant::now();
        let big = "a".repeat(MAX_CACHED_SRC + 1);
        let first = cache
            .lines_for(
                0,
                &big,
                60,
                AssistantStyles::new(ThemeKind::default().palette()),
                base,
            )
            .to_vec();
        assert!(!first.is_empty(), "退化路径仍应产出内容");
        assert!(cache.slot_is_none(0), "超长单条不得写入缓存槽");
        cache.lines_for(
            0,
            &big,
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        );
        assert_eq!(md::render_calls(), 2, "超长单条应每帧现算");
        assert!(cache.slot_is_none(0), "第二次取用后槽位仍应为空");
    }

    /// N7：1 秒内 1000 次 delta（src 持续增长）⇒ 渲染 ≤ 11 次，且结束时必有一次完整渲染。
    #[test]
    fn n7_streaming_throttle_bounds_calls_and_finishes_complete() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        cache.sync_len(1);
        let base = Instant::now();
        let mut src = String::new();
        for i in 0..1000usize {
            src.push('x');
            let now = base + Duration::from_millis(i as u64); // t = 0..=999 ms
            cache.lines_for(
                0,
                &src,
                40,
                AssistantStyles::new(ThemeKind::default().palette()),
                now,
            );
        }
        let in_loop = md::render_calls();
        assert!(in_loop <= 10, "1 秒窗口内渲染次数应 ≤ 10（实际 {in_loop}）");
        // 该条结束（例如紧接着追加下一条 / turn 结算）→ 强制完整渲染
        cache.finish(0);
        let final_now = base + Duration::from_millis(1000);
        let lines = cache.lines_for(
            0,
            &src,
            40,
            AssistantStyles::new(ThemeKind::default().palette()),
            final_now,
        );
        let total = md::render_calls();
        assert!(total <= 11, "总渲染次数应 ≤ 11（实际 {total}）");
        assert_eq!(
            flat_len(&lines),
            1000,
            "结束时必须完整渲染到最后一段增量（否则尾部增量永久不显示）"
        );
    }

    /// **M6 共享不拷贝**：`lines_for` 返回的 `Arc` 与槽位同一块分配，且渲染前后底层缓冲地址不变。
    #[test]
    fn m6_lines_for_shares_slot_allocation() {
        let mut cache = RenderCache::default();
        cache.sync_len(1);
        let base = Instant::now();
        let styles = AssistantStyles::new(ThemeKind::default().palette());
        let first = cache.lines_for(0, "共享一份行", 60, styles, base);
        // 类型钉：`Arc<[Line]>` 会让 `Arc::from(Vec)` 重新分配 + memcpy（实测 40 MB ≈ 2.1 ms）；`ptr_eq` 分辨不出，靠这一行钉。
        let _: &std::sync::Arc<Vec<ratatui::text::Line<'static>>> = &first.lines;
        let slot = cache.slot_lines(0).expect("命中路径必须写槽位");
        assert!(
            std::sync::Arc::ptr_eq(&first.lines, &slot),
            "lines_for 必须交回槽位那块分配，不得是拷贝"
        );
        let before = first.lines.as_ptr();
        let second = cache.lines_for(0, "共享一份行", 60, styles, base);
        let after = second.lines.as_ptr();
        assert_eq!(before, after, "同键命中必须复用同一块缓冲（不得重新分配）");
        assert!(
            std::sync::Arc::ptr_eq(&cache.slot_lines(0).expect("槽位仍在"), &second.lines),
            "命中返回的 Arc 也必须与槽位同分配"
        );
    }

    /// 超长条退化路径：`scratch` 也是 `Arc`，返回的那块与 `scratch` 同分配，槽位仍为空。
    #[test]
    fn oversized_src_returns_scratch_arc() {
        let mut cache = RenderCache::default();
        cache.sync_len(1);
        let base = Instant::now();
        let big = "a".repeat(MAX_CACHED_SRC + 1);
        let out = cache.lines_for(
            0,
            &big,
            60,
            AssistantStyles::new(ThemeKind::default().palette()),
            base,
        );
        assert!(cache.slot_is_none(0), "超长单条不得写入缓存槽");
        assert!(
            std::sync::Arc::ptr_eq(&out.lines, &cache.scratch),
            "退化路径应共享 scratch 的 Arc"
        );
    }

    /// **N13 首帧基准（`#[ignore]`）**：量 `/resume` **新增**的首帧重渲染成本（先渲染一轮占满槽位再 `reset()`），只 `eprintln!` 耗时、不做硬失败。
    #[test]
    #[ignore = "基准，需 --release --ignored --nocapture 手动读耗时"]
    fn n13_first_frame_baseline() {
        const N: usize = 500;
        // 每条约 2 KiB 的 assistant 正文（含标题/列表/代码块，尽量贴近真实 markdown 结构）。
        let para = "这是一段用于基准测试的正文，包含中英文混排与 `inline code` 片段。\n\n";
        let docs: Vec<String> = (0..N)
            .map(|i| {
                let mut s = format!("# 条目 {i}\n\n");
                while s.len() < 2000 {
                    s.push_str(para);
                }
                s.push_str("```rust\nfn main() { println!(\"hi\"); }\n```\n");
                s
            })
            .collect();
        let total_bytes: usize = docs.iter().map(|s| s.len()).sum();

        // 复刻 `/resume` 的真实失效路径：空 cache 上 `reset()` 是 no-op，量不到等长旧槽位的碰撞面。
        let mut cache = RenderCache::default();
        let warm = Instant::now();
        for (i, src) in docs.iter().enumerate() {
            let _ = cache.lines_for(
                i,
                src,
                80,
                AssistantStyles::new(ThemeKind::default().palette()),
                warm,
            );
        }
        cache.reset();

        let start = Instant::now();
        for (i, src) in docs.iter().enumerate() {
            let _ = cache.lines_for(
                i,
                src,
                80,
                AssistantStyles::new(ThemeKind::default().palette()),
                start,
            );
        }
        let elapsed = start.elapsed();

        eprintln!(
            "N13 首帧基准：{N} 条 × ~2 KiB（共 {total_bytes} 字节），reset() 后首帧全量渲染耗时 = {elapsed:?}（参照阈值 100 ms）"
        );
        assert_eq!(docs.len(), N, "基准规模自检（不参与性能断言）");
    }

    /// 产物里出现的**前景色集合**（去重后按出现顺序排）：换主题必须真的换成另一套颜色，而不是仅仅多算一次。
    fn fg_colors(lines: &[Line<'static>]) -> Vec<ratatui::style::Color> {
        let mut out = Vec::new();
        for line in lines {
            for color in line
                .spans
                .iter()
                .filter_map(|s| s.style.fg)
                .chain(line.style.fg)
            {
                if !out.contains(&color) {
                    out.push(color);
                }
            }
        }
        out
    }

    /// **主题进失效判据（缓存层）**：换主题后即便 `(槽下标, src.len(), width)` 全同，也不得复用旧槽位的产物。
    #[test]
    fn set_theme_invalidates_rendered_slots() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        cache.sync_len(1);
        let base = Instant::now();
        let src = "# 标题\n\n正文 `code` **粗体**";
        let width = 60usize;
        let a = ThemeKind::default();
        let b = ThemeKind::Nord;
        assert_ne!(a.palette(), b.palette(), "前置：两套色板必须不同");

        let first = cache
            .lines_for(0, src, width, AssistantStyles::new(a.palette()), base)
            .to_vec();
        assert_eq!(md::render_calls(), 1, "前置：首次渲染");
        let first_fg = fg_colors(&first);
        assert!(!first_fg.is_empty(), "前置：产物必须带前景色");

        // 换主题：同一条、同宽度、同长度 —— 键三者全同，只有主题变了。
        cache.set_theme(b.palette());
        let second = cache
            .lines_for(0, src, width, AssistantStyles::new(b.palette()), base)
            .to_vec();

        assert_eq!(md::render_calls(), 2, "换主题后同键也必须重算");
        assert_ne!(first, second, "换主题后产物不得是旧的");
        let second_fg = fg_colors(&second);
        assert_ne!(
            first_fg, second_fg,
            "换主题后前景色集合必须变（{first_fg:?} → {second_fg:?}）"
        );
        // 新产物只用 B 的槽位色 —— 钉住「真的换成了 B」而不只是「换了一份色」。
        let palette_b = b.palette();
        let slots_b = [
            palette_b.fg,
            palette_b.accent,
            palette_b.code,
            palette_b.muted,
            palette_b.user,
            palette_b.ok,
            palette_b.warn,
            palette_b.fail,
            palette_b.info,
        ];
        for color in &second_fg {
            assert!(
                slots_b.contains(color),
                "B 主题的产物只能使用 B 的槽位色，出现 {color:?}"
            );
        }
    }

    /// **同值 `set_theme` 不白清缓存**：主题浮层逐键预览会反复调用它，色板没变时不得把已渲染产物丢掉重算。
    #[test]
    fn set_theme_with_same_palette_keeps_cache() {
        md::reset_render_calls();
        let mut cache = RenderCache::default();
        cache.sync_len(1);
        let base = Instant::now();
        let src = "# 标题\n\n正文 `code`";
        let width = 60usize;
        let a = ThemeKind::default();

        let first = cache
            .lines_for(0, src, width, AssistantStyles::new(a.palette()), base)
            .to_vec();
        assert_eq!(md::render_calls(), 1, "前置：首次渲染");

        // 同值重入：色板没变 ⇒ 不清缓存。
        cache.set_theme(a.palette());
        let second = cache
            .lines_for(0, src, width, AssistantStyles::new(a.palette()), base)
            .to_vec();

        assert_eq!(md::render_calls(), 1, "同值 set_theme 不得作废缓存");
        assert_eq!(first, second, "同值 set_theme 后产物应逐字节相同");
    }
}
