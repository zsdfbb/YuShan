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

    /// 队列中是否有未消费的 `Steer`（非消费探针，只缩短等工具的时间）；`Deferred` / `Compact` 不算。
    fn has_pending_steer(&self) -> bool {
        false
    }

    /// 已中止则 `Ready`；否则登记 `cx` 的 waker，中止时唤醒（默认实现只探不登记）。
    fn poll_abort(&self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        let _ = cx;
        if self.is_aborted() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }

    /// 队列里已有未消费的 `Steer` 了吗；没有就登记 waker，插话时唤醒。
    fn poll_steer(&self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        let _ = cx;
        if self.has_pending_steer() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }
}

/// 等到边界出现中止信号（`Abort`）；事件唤醒，不登记 waker 的实现由调用方重查兑现。
pub async fn wait_abort(boundary: &dyn BoundarySource) {
    std::future::poll_fn(|cx| boundary.poll_abort(cx)).await
}

/// 等到边界出现中止或未消费的插话（`Steer`）。语义同 [`wait_abort`]。
pub async fn wait_interrupt(boundary: &dyn BoundarySource) {
    std::future::poll_fn(|cx| {
        if boundary.poll_abort(cx).is_ready() {
            return std::task::Poll::Ready(());
        }
        boundary.poll_steer(cx)
    })
    .await
}

/// 刻意不派生 `Debug`：派生会把插话正文带进日志。
struct Inner {
    queue: VecDeque<Boundary>,
    aborted: bool,
    /// 等打断信号的 waker；`push` 时全部唤醒。
    wakers: Vec<std::task::Waker>,
}

fn is_steer(b: &Boundary) -> bool {
    matches!(b, Boundary::Steer(_))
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
                wakers: Vec::new(),
            }),
        }
    }

    /// 锁中毒时取回内部数据。
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 投递一条边界消息并唤醒等待者；`Abort` 同时置位标记并照常入队（保序）。
    pub fn push(&self, boundary: Boundary) {
        let wakers = {
            let mut inner = self.lock();
            if matches!(boundary, Boundary::Abort) {
                inner.aborted = true;
            }
            inner.queue.push_back(boundary);
            std::mem::take(&mut inner.wakers)
        };
        // 先在锁外唤醒：waker 可能立即 re-poll 并取锁，持锁调它会自锁。
        for waker in wakers {
            waker.wake();
        }
    }

    /// 非破坏性探针（同 trait 方法；具体类型上也有一份，免去 dyn 转换）。
    pub fn is_aborted(&self) -> bool {
        self.lock().aborted
    }

    /// 队列里是否有未消费的 `Steer`；扫描不拷贝正文，也不消费队列。
    pub fn has_pending_steer(&self) -> bool {
        self.lock().queue.iter().any(is_steer)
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
        self.lock().queue.iter().any(is_steer)
    }

    /// 事件唤醒：未中止时登记 waker，`push` 时被叫醒。
    fn poll_abort(&self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        let mut inner = self.lock();
        if inner.aborted {
            return std::task::Poll::Ready(());
        }
        inner.wakers.push(cx.waker().clone());
        std::task::Poll::Pending
    }

    /// 事件唤醒：队列里没有 `Steer` 时登记 waker，`push` 时被叫醒。
    fn poll_steer(&self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        let mut inner = self.lock();
        if inner.queue.iter().any(is_steer) {
            return std::task::Poll::Ready(());
        }
        inner.wakers.push(cx.waker().clone());
        std::task::Poll::Pending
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

    /// 只实现 `take` / `is_aborted` 的边界源仍能编译（trait 只要求这两个方法）。
    #[test]
    fn test_minimal_boundary_source_compiles() {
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
        assert!(Minimal.take().is_none());
        assert!(!Minimal.is_aborted());
        assert!(!Minimal.has_pending_steer(), "默认实现返回 false");
    }

    // ── `has_pending_steer` 探针 ──────────────────────────────

    /// 探针不消费队列：探针为真后 `take()` 仍取回那条 Steer，且取完探针变假。
    #[test]
    fn test_has_pending_steer_is_non_destructive() {
        let src = QueueBoundarySource::new();
        src.push(steer_msg("a"));
        assert!(src.has_pending_steer());
        assert_eq!(src.len(), 1, "探针不得取走队列内容");
        assert_eq!(src.take(), Some(steer_msg("a")));
        assert!(!src.has_pending_steer(), "取走后探针变假");
    }

    /// 只认 `Steer`：`Compact` / `Deferred` / `Abort` 不置位。
    #[test]
    fn test_has_pending_steer_ignores_other_variants() {
        let src = QueueBoundarySource::new();
        assert!(!src.has_pending_steer(), "空队列为假");
        src.push(Boundary::Compact);
        assert!(!src.has_pending_steer(), "Compact 不算插话");
        src.push(Boundary::Deferred {
            handle: "sa1".into(),
            message: msg("bg"),
        });
        assert!(!src.has_pending_steer(), "Deferred 不算插话");
        src.push(Boundary::Abort);
        assert!(!src.has_pending_steer(), "Abort 不算插话");
    }

    /// 队列是 `[Compact, Steer]` 时探针仍为真（「取空后清位」写法会在这里错）。
    #[test]
    fn test_has_pending_steer_survives_non_steer_take() {
        let src = QueueBoundarySource::new();
        src.push(Boundary::Compact);
        src.push(steer_msg("a"));
        assert_eq!(src.take(), Some(Boundary::Compact));
        assert!(src.has_pending_steer(), "取走 Compact 不得清掉仍有效的插话");
        assert_eq!(src.take(), Some(steer_msg("a")));
    }

    /// 数一数被唤醒了几次的 waker（零 tokio 依赖，本 crate 不许引 tokio）。
    struct CountingWaker(std::sync::atomic::AtomicUsize);

    impl std::task::Wake for CountingWaker {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// 事件唤醒：等 `Abort` 的位置在 `push` 时立刻被叫醒，不靠轮询。
    #[test]
    fn test_poll_abort_wakes_on_push() {
        use std::sync::atomic::Ordering;
        use std::task::{Context, Poll};

        let src = QueueBoundarySource::new();
        let counter = std::sync::Arc::new(CountingWaker(std::sync::atomic::AtomicUsize::new(0)));
        let waker = std::task::Waker::from(std::sync::Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(src.poll_abort(&mut cx), Poll::Pending), "未中止先挂起");
        assert_eq!(counter.0.load(Ordering::SeqCst), 0, "挂起期间不该被唤醒");

        src.push(Boundary::Abort);
        assert_eq!(counter.0.load(Ordering::SeqCst), 1, "push 必须立刻唤醒等待者");
        assert!(matches!(src.poll_abort(&mut cx), Poll::Ready(())), "唤醒后即可见");
    }

    /// 事件唤醒：`Steer` 入队也叫醒等插话的位置。
    #[test]
    fn test_poll_steer_wakes_on_push() {
        use std::sync::atomic::Ordering;
        use std::task::{Context, Poll};

        let src = QueueBoundarySource::new();
        let counter = std::sync::Arc::new(CountingWaker(std::sync::atomic::AtomicUsize::new(0)));
        let waker = std::task::Waker::from(std::sync::Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(src.poll_steer(&mut cx), Poll::Pending));
        src.push(steer_msg("停一下"));
        assert_eq!(counter.0.load(Ordering::SeqCst), 1);
        assert!(matches!(src.poll_steer(&mut cx), Poll::Ready(())));
    }

    /// 只实现 `take` / `is_aborted` 的旧实现仍能编译：新方法有默认实现。
    #[test]
    fn test_minimal_source_gets_default_waiters() {
        use std::task::{Context, Poll};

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
        let cw = std::sync::Arc::new(CountingWaker(std::sync::atomic::AtomicUsize::new(0)));
        let waker = std::task::Waker::from(cw);
        let mut cx = Context::from_waker(&waker);
        assert!(matches!(Minimal.poll_abort(&mut cx), Poll::Pending));
        assert!(matches!(Minimal.poll_steer(&mut cx), Poll::Pending));
    }
}
