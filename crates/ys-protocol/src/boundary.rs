use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

use ys_core::Message;

/// 轮边界上的控制消息：取消也是一条有序消息，与插话共享同一条通道。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Boundary {
    /// 掌舵：运行期间的注入，追加进会话后进入本轮 `ModelRequest`。
    Steer(Message),
    /// 后台子 agent 的结果：处理路径同 [`Self::Steer`]，但不得渲染成用户行（它不是用户说的话）。
    Deferred { handle: String, message: Message },
    /// 手动请求压缩（`/compact`）：在下一个轮边界执行，且不得让消费端额外跑一轮。
    Compact,
    /// 中止：当前 turn 以 `StopReason::Cancelled` 收场。
    Abort,
}

/// 轮边界控制器（零 tokio）：方法全取 `&self`，生产者可在 agent 运行期间投递。`Debug` 必须手写 —— 派生会把插话正文写进日志。
pub trait BoundarySource: Send + Sync + std::fmt::Debug {
    /// 非阻塞拉取下一条边界消息，保持入队顺序；无消息即 `None`（轮边界是轮询点，不是等待点）。
    fn take(&self) -> Option<Boundary>;

    /// 是否已收到 `Abort`；标记一旦置位即永久，`take` 不清除。
    fn is_aborted(&self) -> bool;

    /// 队列里是否有 `Steer` / `Compact`（`Deferred` 不算）；探针不消费队列、不改变生效点，默认 `false`。
    fn has_pending_steer(&self) -> bool {
        false
    }
}

/// 刻意不派生 `Debug`：派生会把插话正文带进日志。
struct Inner {
    queue: VecDeque<Boundary>,
    aborted: bool,
}

/// [`BoundarySource`] 的唯一具体实现：纯内存队列（`std::sync::Mutex`，本 crate 零 tokio）。
pub struct QueueBoundarySource {
    inner: Mutex<Inner>,
}

impl QueueBoundarySource {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                queue: VecDeque::new(),
                aborted: false,
            }),
        }
    }

    /// 锁中毒时取回内部数据。
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 投递一条边界消息：`Abort` 同时置位标记并照常入队（保序，`take` 仍会交还它）。
    pub fn push(&self, boundary: Boundary) {
        let mut inner = self.lock();
        if matches!(boundary, Boundary::Abort) {
            inner.aborted = true;
        }
        inner.queue.push_back(boundary);
    }

    /// 非破坏性探针（同 trait 方法；具体类型上也有一份，免去 dyn 转换）。
    pub fn is_aborted(&self) -> bool {
        self.lock().aborted
    }

    /// 队列里是否有未消费的 `Steer` / `Compact`（`Abort` / `Deferred` 不算，它们不打断工具）。
    pub fn has_pending_steer(&self) -> bool {
        self.lock()
            .queue
            .iter()
            .any(|b| matches!(b, Boundary::Steer(_) | Boundary::Compact))
    }

    /// 队列是否为空。
    pub fn is_empty(&self) -> bool {
        self.lock().queue.is_empty()
    }

    /// 队列当前长度（供测试验证「探针不消费队列」）；**不暴露内容**。
    pub fn len(&self) -> usize {
        self.lock().queue.len()
    }
}

impl Default for QueueBoundarySource {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for QueueBoundarySource {
    /// 只输出中止标记与队列长度 —— **不输出队列内容**（避免泄露 steer 正文）。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("QueueBoundarySource")
            .field("aborted", &inner.aborted)
            .field("queued", &inner.queue.len())
            .finish()
    }
}

impl BoundarySource for QueueBoundarySource {
    fn take(&self) -> Option<Boundary> {
        self.lock().queue.pop_front()
    }

    fn is_aborted(&self) -> bool {
        self.lock().aborted
    }

    fn has_pending_steer(&self) -> bool {
        QueueBoundarySource::has_pending_steer(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ys_core::{ContentBlock, Role};

    fn steer_msg(text: &str) -> Boundary {
        Boundary::Steer(msg(text))
    }

    fn msg(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    #[test]
    fn test_empty_source_returns_none_and_not_aborted() {
        let src = QueueBoundarySource::new();
        assert!(src.is_empty());
        assert!(src.take().is_none());
        assert!(!src.is_aborted());
    }

    #[test]
    fn test_take_preserves_fifo_order() {
        let src = QueueBoundarySource::new();
        src.push(steer_msg("a"));
        src.push(steer_msg("b"));
        src.push(Boundary::Abort);

        assert_eq!(src.take(), Some(steer_msg("a")), "先入先出");
        assert_eq!(src.take(), Some(steer_msg("b")));
        assert_eq!(src.take(), Some(Boundary::Abort));
        assert_eq!(src.take(), None, "取空后为 None");
    }

    #[test]
    fn test_push_abort_sets_flag_immediately() {
        let src = QueueBoundarySource::new();
        assert!(!src.is_aborted());
        src.push(Boundary::Abort);
        assert!(src.is_aborted(), "Abort 入队即置位（不必等到 take）");
    }

    #[test]
    fn test_is_aborted_is_non_destructive() {
        let src = QueueBoundarySource::new();
        src.push(Boundary::Abort);
        // 反复探针不消耗消息
        assert!(src.is_aborted());
        assert!(src.is_aborted());
        assert!(!src.is_empty(), "探针不得取走队列内容");
        assert_eq!(src.take(), Some(Boundary::Abort), "Abort 仍可取回");
    }

    #[test]
    fn test_steer_does_not_set_abort_flag() {
        let src = QueueBoundarySource::new();
        src.push(steer_msg("steer"));
        assert!(!src.is_aborted(), "Steer 不置 abort 标记");
        assert_eq!(src.take(), Some(steer_msg("steer")));
    }

    #[test]
    fn test_steer_then_abort_order_and_flag() {
        // brief 的语义要点：push(Steer) 后 push(Abort) → take 先 Steer 再 Abort
        let src = QueueBoundarySource::new();
        src.push(steer_msg("steer"));
        src.push(Boundary::Abort);
        assert!(src.is_aborted(), "Abort 入队后立即可见");
        assert_eq!(src.take(), Some(steer_msg("steer")));
        assert_eq!(src.take(), Some(Boundary::Abort));
    }

    #[test]
    fn test_producer_push_through_shared_borrow() {
        // 证明内可变：持 &QueueBoundarySource 时仍能 push（生产者与消费者并存的前提）
        let src = QueueBoundarySource::new();
        let producer = &src;
        producer.push(Boundary::Abort);
        let consumer: &dyn BoundarySource = &src;
        assert!(consumer.is_aborted());
        assert_eq!(consumer.take(), Some(Boundary::Abort));
    }

    #[test]
    fn test_steer_abort_steer_full_fifo_order() {
        // Steer(a) → Abort → Steer(b)：三者全程按入队顺序交还，且 Abort 入队即置位
        let src = QueueBoundarySource::new();
        src.push(steer_msg("a"));
        assert!(!src.is_aborted(), "仅 Steer 时未 abort");
        src.push(Boundary::Abort);
        assert!(src.is_aborted(), "Abort 入队后 is_aborted 立即为 true");
        src.push(steer_msg("b"));

        assert_eq!(src.take(), Some(steer_msg("a")), "FIFO：先 Steer(a)");
        assert_eq!(src.take(), Some(Boundary::Abort), "再 Abort");
        assert_eq!(src.take(), Some(steer_msg("b")), "最后 Steer(b)");
        assert_eq!(src.take(), None, "取空后为 None");
        // 从队列取走 Abort 不改变已置位的标记
        assert!(
            src.is_aborted(),
            "标记随 Abort 入队永久置位，不随 take 清除"
        );
    }

    #[test]
    fn test_abort_then_steer_abort_still_first() {
        // Abort 先入：标记立即 true，但 FIFO 仍先交还 Abort 再 Steer
        let src = QueueBoundarySource::new();
        src.push(Boundary::Abort);
        assert!(src.is_aborted(), "Abort 入队即置位");
        src.push(steer_msg("later"));

        assert_eq!(src.take(), Some(Boundary::Abort), "FIFO：Abort 在前");
        assert_eq!(src.take(), Some(steer_msg("later")), "Steer 在后");
        assert_eq!(src.take(), None);
    }

    #[test]
    fn test_is_aborted_repeated_calls_do_not_consume_queue() {
        // 反复探针不得消耗队列：之后仍能取到全部排队项
        let src = QueueBoundarySource::new();
        src.push(steer_msg("x"));
        src.push(Boundary::Abort);
        for _ in 0..5 {
            assert!(src.is_aborted());
        }
        assert_eq!(src.take(), Some(steer_msg("x")));
        assert_eq!(src.take(), Some(Boundary::Abort));
        assert_eq!(src.take(), None, "探针未吃掉任何排队的消息");
    }

    #[test]
    fn test_boundary_source_object_is_send_sync() {
        // 两个方法都是 &self：trait 对象可 Send + Sync，供 &dyn BoundarySource 跨线程共享
        fn assert_send_sync<T: Send + Sync + ?Sized>() {}
        assert_send_sync::<dyn BoundarySource>();
    }

    #[test]
    fn test_debug_output_does_not_leak_steer_text() {
        // N13：Debug 输出只含 aborted / queued，不得含 steer 消息正文
        const SENTINEL: &str = "SENTINEL_STEER_TEXT_42";
        let src = QueueBoundarySource::new();
        src.push(steer_msg(SENTINEL));

        let out = format!("{:?}", src);
        assert!(
            !out.contains(SENTINEL),
            "Debug 输出泄露了 steer 正文：{out}"
        );
        assert!(out.contains("aborted"), "缺少 aborted 字段：{out}");
        assert!(out.contains("queued"), "缺少 queued 字段：{out}");
        assert!(out.contains("queued: 1"), "queued 应反映队列长度：{out}");
    }

    // ── `Compact`（手动压缩走轮边界） ──────────────────────────────

    /// `Compact` 入队不置 `aborted`：它只要求压缩，不要求收场。
    #[test]
    fn test_compact_does_not_set_abort_flag() {
        let src = QueueBoundarySource::new();
        src.push(Boundary::Compact);
        assert!(!src.is_aborted(), "Compact 不得置 abort 标记");
        assert_eq!(src.take(), Some(Boundary::Compact), "Compact 仍可取回");
    }

    /// `Compact` 参与 FIFO：与 `Steer` / `Abort` 混排时按入队顺序交还。
    #[test]
    fn test_compact_preserves_fifo_order() {
        let src = QueueBoundarySource::new();
        src.push(steer_msg("a"));
        src.push(Boundary::Compact);
        src.push(Boundary::Abort);

        assert_eq!(src.take(), Some(steer_msg("a")));
        assert_eq!(src.take(), Some(Boundary::Compact));
        assert_eq!(src.take(), Some(Boundary::Abort));
        assert_eq!(src.take(), None);
    }

    /// `Debug` 不得因为新变体而泄露内容（`Compact` 无正文，但契约仍要钉住）。
    #[test]
    fn test_debug_with_compact_still_has_no_body() {
        const SENTINEL: &str = "SENTINEL_COMPACT_7";
        let src = QueueBoundarySource::new();
        src.push(steer_msg(SENTINEL));
        src.push(Boundary::Compact);

        let out = format!("{:?}", src);
        assert!(!out.contains(SENTINEL), "Debug 泄露了正文：{out}");
        assert!(out.contains("queued: 2"), "queued 应反映长度：{out}");
    }

    /// `has_pending_steer` 包含 `Compact`：它同样要让轮边界尽快取走。
    #[test]
    fn test_has_pending_steer_includes_compact() {
        let src = QueueBoundarySource::new();
        assert!(!src.has_pending_steer());
        src.push(Boundary::Compact);
        assert!(
            src.has_pending_steer(),
            "Compact 也应打断长工具，让轮边界尽快取走它"
        );
        assert_eq!(src.take(), Some(Boundary::Compact));
        assert!(!src.has_pending_steer(), "取走后不得再报");
    }

    // ── 插话探针（供将来的长工具使用；当前无生产消费者） ─────────────

    /// 队列里有 `Steer` ⇒ 探针为 true（与它在队列中的位置无关）。
    #[test]
    fn test_has_pending_steer_true_when_steer_queued() {
        let src = QueueBoundarySource::new();
        assert!(!src.has_pending_steer(), "空队列为 false");
        src.push(steer_msg("steer"));
        assert!(src.has_pending_steer());

        // 排在后面的 Steer 同样可见（扫描全队列，不只看队首）。
        let src2 = QueueBoundarySource::new();
        src2.push(Boundary::Deferred {
            handle: "h1".into(),
            message: msg("d"),
        });
        src2.push(steer_msg("later"));
        assert!(src2.has_pending_steer(), "队列尾部的 Steer 也要看得到");
    }

    /// `take` 掉 `Steer` ⇒ 探针回到 false（探针不应该有「粘性」）。
    #[test]
    fn test_has_pending_steer_false_after_take() {
        let src = QueueBoundarySource::new();
        src.push(steer_msg("only"));
        assert!(src.has_pending_steer());
        assert_eq!(src.take(), Some(steer_msg("only")));
        assert!(!src.has_pending_steer(), "取走后不得再报有插话");
    }

    /// 只有 `Abort` / `Deferred` ⇒ 为 false：两者不需要打断正在跑的工具。
    #[test]
    fn test_has_pending_steer_ignores_abort_and_deferred() {
        let abort_only = QueueBoundarySource::new();
        abort_only.push(Boundary::Abort);
        assert!(!abort_only.has_pending_steer(), "Abort 不算插话");

        let deferred_only = QueueBoundarySource::new();
        deferred_only.push(Boundary::Deferred {
            handle: "h".into(),
            message: msg("bg"),
        });
        assert!(
            !deferred_only.has_pending_steer(),
            "后台结果不打断工具（等到轮边界即可）"
        );
    }

    /// 探针**不消费**队列：反复探之后队列长度不变，消息仍可取回。
    #[test]
    fn test_has_pending_steer_is_non_destructive() {
        let src = QueueBoundarySource::new();
        src.push(steer_msg("a"));
        src.push(Boundary::Abort);
        let before_len = src.len();
        for _ in 0..5 {
            assert!(src.has_pending_steer());
        }
        assert_eq!(src.len(), before_len, "探针不得改变队列长度");
        assert!(!src.is_empty());
        assert_eq!(src.take(), Some(steer_msg("a")));
        assert_eq!(src.take(), Some(Boundary::Abort));
        assert_eq!(src.take(), None);
    }

    /// 探针不得把插话正文带进 `Debug` 输出。
    #[test]
    fn test_has_pending_steer_does_not_leak_text() {
        const SENTINEL: &str = "SENTINEL_PROBE_TEXT_7";
        let src = QueueBoundarySource::new();
        src.push(steer_msg(SENTINEL));
        assert!(src.has_pending_steer());
        let out = format!("{:?}", src);
        assert!(!out.contains(SENTINEL), "Debug 输出泄露了插话正文：{out}");
    }

    /// 默认实现恒为 false —— 只实现 `take` / `is_aborted` 的边界源仍能编译。
    #[test]
    fn test_default_has_pending_steer_is_false() {
        #[derive(Debug)]
        struct Minimal;
        impl BoundarySource for Minimal {
            fn take(&self) -> Option<Boundary> {
                None
            }
            fn is_aborted(&self) -> bool {
                false
            }
        }
        assert!(!Minimal.has_pending_steer());
    }
}
