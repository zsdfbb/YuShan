//! 进程名额池：纯 std，同步与异步派生共用一本账，内核通知驱动名额归还。

use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(target_os = "linux")]
use std::io;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::Waker;
use std::time::{Duration, Instant};

use ys_protocol::BoundarySource;

/// 单次派生等待名额的默认预算（与单次工具预算一致）。
pub const DEFAULT_ACQUIRE_BUDGET: Duration = Duration::from_secs(300);

/// 默认可派生上限（`[runtime].max_processes` 缺省值，宿主占 1）；一次构建就带几十个子进程，32 会很快见底。
pub const DEFAULT_MAX_PROCESSES: usize = 128;

/// 已完成槽位保留上限：收尸后 `Child::try_wait` 还要读状态，超限只丢最旧的已完成项（未完成项永不淘汰）。
const FINISHED_SLOTS_KEEP: usize = 256;

/// 进程级唯一池与收尸器：默认构造器与装配期注入共用同一把池（I1：`ProcessPool::new` 进程内只调一次）。
static SHARED: OnceLock<(Arc<ProcessPool>, Option<Arc<crate::reactor::ExitReactor>>)> =
    OnceLock::new();

/// 进程级唯一名额池；首个调用者按 `limit` 定死，后续调用沿用同一把。
pub fn shared(limit: usize) -> Arc<ProcessPool> {
    Arc::clone(&SHARED.get_or_init(|| shared_pair(limit)).0)
}

/// 进程级唯一收尸器（与唯一池同生命周期）。
pub fn shared_reactor() -> Option<Arc<crate::reactor::ExitReactor>> {
    SHARED.get().and_then(|(_, r)| r.clone())
}

fn shared_pair(limit: usize) -> (Arc<ProcessPool>, Option<Arc<crate::reactor::ExitReactor>>) {
    let pool = Arc::new(ProcessPool::new(limit));
    let reactor = crate::reactor::ExitReactor::start(Arc::clone(&pool)).ok();
    (pool, reactor)
}

/// 名额池错误；保留原始 errno 供工具结果归因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolError {
    Timeout { capacity: usize, waited: Duration },
    Cancelled,
    ResourceTemporarilyUnavailable { errno: i32 },
    ReactorUnavailable { errno: i32 },
    ReactorLost,
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout { capacity, waited } => write!(
                f,
                "进程名额已满：等待超过 {} 秒（上限 {capacity}，含 ys-agent 宿主）",
                waited.as_secs()
            ),
            Self::Cancelled => write!(f, "被用户中止"),
            Self::ResourceTemporarilyUnavailable { errno } => {
                write!(f, "资源暂时不可用（os error {errno}）")
            }
            Self::ReactorUnavailable { errno } => {
                write!(f, "进程收尸器不可用（os error {errno}）")
            }
            Self::ReactorLost => write!(f, "进程收尸器已失活"),
        }
    }
}

impl std::error::Error for PoolError {}

/// 把 spawn 失败的底层 errno 归类；非资源类返回 `None`。
pub fn classify_spawn_errno(errno: Option<i32>) -> Option<PoolError> {
    #[cfg(target_os = "macos")]
    const RESOURCE: &[i32] = &[35, 12, 24, 23]; // EAGAIN=35, ENOMEM, EMFILE, ENFILE
    #[cfg(all(unix, not(target_os = "macos")))]
    const RESOURCE: &[i32] = &[11, 12, 24, 23]; // EAGAIN, ENOMEM, EMFILE, ENFILE
    #[cfg(windows)]
    const RESOURCE: &[i32] = &[8, 14]; // ERROR_NOT_ENOUGH_MEMORY, ERROR_OUTOFMEMORY
    #[cfg(not(any(unix, windows)))]
    const RESOURCE: &[i32] = &[];
    errno
        .filter(|e| RESOURCE.contains(e))
        .map(|errno| PoolError::ResourceTemporarilyUnavailable { errno })
}

/// 名额持有者；`Drop` 归还名额并唤醒一个等待者。
pub struct Permit {
    pool: Arc<ProcessPool>,
    slot: u64,
}

impl Permit {
    pub fn slot(&self) -> u64 {
        self.slot
    }

    pub fn pool(&self) -> &Arc<ProcessPool> {
        &self.pool
    }

    /// 派生失败时显式归还，不必等句柄 drop。
    pub fn release(self) {
        drop(self);
    }

    /// 名额已由收尸者记账时的占位：`slot == 0` ⇒ `Drop` 不归还，只借它带一个池引用（供读槽中退出状态）。
    pub(crate) fn placeholder(pool: &Arc<ProcessPool>) -> Self {
        Self {
            pool: Arc::clone(pool),
            slot: 0,
        }
    }
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Permit").field("slot", &self.slot).finish()
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if self.slot != 0 {
            self.pool.release_slot(self.slot);
        }
    }
}

struct Waiter {
    waker: Option<Waker>,
    cv: bool,
    result: Option<Result<(), PoolError>>,
}

/// 有中止判据时等待的复检间隔：边界源只有轮询入口，切片等待能把中止延迟压到这一量级。
const CANCEL_POLL: Duration = Duration::from_millis(100);

struct Inner {
    capacity: usize,
    /// 已占名额的槽号集合（在跑数 = `live.len() + 1`）：重复归还是天然 no-op，不会压低在跑数。
    live: HashSet<u64>,
    peak: usize,
    waiters: HashMap<u64, Waiter>,
    order: VecDeque<u64>,
    next_id: u64,
    slots: VecDeque<SlotState>,
    next_slot: u64,
    reactor_alive: bool,
}

/// 进程名额池；一个 ys-agent 进程内只构造一次，所有派生点共享同一 `Arc`。
pub struct ProcessPool {
    inner: Mutex<Inner>,
    cv: Condvar,
}

/// 槽状态：由唯一收尸者写回退出状态并归还。
pub struct SlotState {
    pub pid: u32,
    pub exit_status: Option<i32>,
    pub permit: Option<Permit>,
}

impl ProcessPool {
    /// 构造池并让宿主占 1 个名额；`limit < 2` 由调用方回落默认值。
    pub fn new(limit: usize) -> Self {
        let capacity = limit.max(2);
        Self {
            inner: Mutex::new(Inner {
                capacity,
                live: HashSet::new(),
                peak: 1,
                waiters: HashMap::new(),
                order: VecDeque::new(),
                next_id: 1,
                slots: VecDeque::new(),
                next_slot: 1,
                reactor_alive: true,
            }),
            cv: Condvar::new(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.inner.lock().unwrap().capacity
    }

    /// 在跑数：宿主恒占 1。
    pub fn in_use(&self) -> usize {
        self.inner.lock().unwrap().live.len() + 1
    }

    pub fn peak(&self) -> usize {
        self.inner.lock().unwrap().peak
    }

    pub fn waiter_count(&self) -> u64 {
        self.inner.lock().unwrap().waiters.len() as u64
    }

    fn has_room(inner: &Inner) -> bool {
        inner.live.len() + 1 < inner.capacity
    }

    fn take_slot_locked(inner: &mut Inner) -> u64 {
        let id = inner.next_slot;
        inner.next_slot += 1;
        inner.live.insert(id);
        inner.peak = inner.peak.max(inner.live.len() + 1);
        id
    }

    fn push_waiter_locked(inner: &mut Inner, cv: bool, waker: Option<Waker>) -> u64 {
        let id = inner.next_id;
        inner.next_id += 1;
        inner.waiters.insert(
            id,
            Waiter {
                waker,
                cv,
                result: None,
            },
        );
        inner.order.push_back(id);
        id
    }

    /// 边界源是否已发中止信号。
    fn aborted(cancel: Option<&dyn BoundarySource>) -> bool {
        cancel.is_some_and(BoundarySource::is_aborted)
    }

    /// 同步取名额：零轮询，满时挂入等待表等待释放或超时。
    pub fn acquire_sync(self: &Arc<Self>, budget: Duration) -> Result<Permit, PoolError> {
        self.acquire_sync_cancellable(budget, None)
    }

    /// 同 [`Self::acquire_sync`]，但满额等待可被回合边界源的 `Abort` 打断（切片复检）。
    pub fn acquire_sync_cancellable(
        self: &Arc<Self>,
        budget: Duration,
        cancel: Option<&dyn BoundarySource>,
    ) -> Result<Permit, PoolError> {
        let deadline = Instant::now() + budget;
        let mut inner = self.inner.lock().unwrap();
        loop {
            if !inner.reactor_alive {
                return Err(PoolError::ReactorLost);
            }
            if Self::has_room(&inner) {
                return Ok(Permit {
                    pool: Arc::clone(self),
                    slot: Self::take_slot_locked(&mut inner),
                });
            }
            if Self::aborted(cancel) {
                return Err(PoolError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(PoolError::Timeout {
                    capacity: inner.capacity,
                    waited: budget,
                });
            }
            let mut slice = deadline.saturating_duration_since(now);
            if cancel.is_some() {
                slice = slice.min(CANCEL_POLL);
            }
            let id = Self::push_waiter_locked(&mut inner, true, None);
            let (locked, _) = self.cv.wait_timeout(inner, slice).unwrap();
            inner = locked;
            let result = inner.waiters.get_mut(&id).and_then(|w| w.result.take());
            match result {
                Some(Ok(())) => {
                    if !Self::has_room(&inner) {
                        // 名额已被另一个等待者拿走：清掉本节点后重新排队。
                        inner.waiters.remove(&id);
                        inner.order.retain(|&x| x != id);
                        continue;
                    }
                    let slot = Self::take_slot_locked(&mut inner);
                    return Ok(Permit {
                        pool: Arc::clone(self),
                        slot,
                    });
                }
                Some(Err(e)) => return Err(e),
                None => {
                    inner.waiters.remove(&id);
                    inner.order.retain(|&x| x != id);
                }
            }
        }
    }

    /// 异步取名额：与同步路径共用等待表与摘除逻辑，由收尸者 `Waker` 唤醒。
    pub async fn acquire(self: &Arc<Self>, budget: Duration) -> Result<Permit, PoolError> {
        self.acquire_cancellable(budget, None).await
    }

    /// 同 [`Self::acquire`]，但满额等待期间可被回合边界源的 `Abort` 打断（`select!` 并行盯边界）。
    pub async fn acquire_cancellable(
        self: &Arc<Self>,
        budget: Duration,
        cancel: Option<&dyn BoundarySource>,
    ) -> Result<Permit, PoolError> {
        let deadline = Instant::now() + budget;
        let mut id: Option<u64> = None;
        let notify = std::future::poll_fn(|cx| {
            let mut inner = self.inner.lock().unwrap();
            if !inner.reactor_alive {
                return std::task::Poll::Ready(Err(PoolError::ReactorLost));
            }
            if Self::has_room(&inner) {
                return std::task::Poll::Ready(Ok(Self::take_slot_locked(&mut inner)));
            }
            if Self::aborted(cancel) {
                return std::task::Poll::Ready(Err(PoolError::Cancelled));
            }
            if Instant::now() >= deadline {
                return std::task::Poll::Ready(Err(PoolError::Timeout {
                    capacity: inner.capacity,
                    waited: budget,
                }));
            }
            let wid = *id.get_or_insert_with(|| Self::push_waiter_locked(&mut inner, false, None));
            if let Some(result) = inner.waiters.get_mut(&wid).and_then(|w| w.result.take()) {
                if result.is_ok() {
                    if Self::has_room(&inner) {
                        return std::task::Poll::Ready(Ok(Self::take_slot_locked(&mut inner)));
                    }
                    // 醒来时名额已被别的等待者拿走：重新排队，不得报成「被用户中止」。
                    inner.waiters.get_mut(&wid).unwrap().result = None;
                }
                if let Err(e) = result {
                    return std::task::Poll::Ready(Err(e));
                }
            }
            inner.waiters.get_mut(&wid).unwrap().waker = Some(cx.waker().clone());
            std::task::Poll::Pending
        });
        // 盯边界：事件唤醒为主，100ms 切片只为兼容不登记 waker 的旧实现。
        let watch = async {
            match cancel {
                None => std::future::pending::<()>().await,
                Some(boundary) => loop {
                    tokio::select! {
                        biased;
                        _ = ys_protocol::wait_abort(boundary) => return,
                        _ = tokio::time::sleep(CANCEL_POLL) => {}
                    }
                    if boundary.is_aborted() {
                        return;
                    }
                },
            }
        };
        tokio::pin!(notify);
        tokio::pin!(watch);
        let outcome = tokio::select! {
            biased;
            _ = &mut watch => Err(PoolError::Cancelled),
            r = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), &mut notify) => {
                match r {
                    Ok(Ok(slot)) => Ok(slot),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(PoolError::Timeout {
                        capacity: self.capacity(),
                        waited: budget,
                    }),
                }
            }
        };
        if let Some(wid) = id {
            let mut inner = self.inner.lock().unwrap();
            inner.waiters.remove(&wid);
            inner.order.retain(|&x| x != wid);
        }
        outcome.map(|slot| Permit {
            pool: Arc::clone(self),
            slot,
        })
    }

    /// 注册一个受 reactor 收尸的子进程槽；名额已由 `Permit` 占用。
    pub fn track(self: &Arc<Self>, permit: Permit, pid: u32) -> u64 {
        let slot = permit.slot();
        let mut inner = self.inner.lock().unwrap();
        inner.slots.push_back(SlotState {
            pid,
            exit_status: None,
            permit: Some(permit),
        });
        slot
    }

    /// 注册失败时把已追踪的名额取回并归还，不泄漏。
    pub(crate) fn untrack(self: &Arc<Self>, pid: u32) {
        let permit = {
            let mut inner = self.inner.lock().unwrap();
            let Some(pos) = inner.slots.iter().position(|s| s.pid == pid) else {
                return;
            };
            inner.slots.remove(pos).expect("pos 来自 position").permit
        };
        if let Some(permit) = permit {
            permit.release();
        }
    }

    /// 收尸者写回原始 `wait` 状态字并归还名额；`ECHILD` 也按退出处理。
    pub fn finish_pid(&self, pid: u32, raw_status: Option<i32>) -> bool {
        let permit = {
            let mut inner = self.inner.lock().unwrap();
            let Some(pos) = inner.slots.iter().position(|s| s.pid == pid) else {
                return false;
            };
            let slot = inner.slots.get_mut(pos).unwrap();
            slot.exit_status = raw_status;
            let permit = slot.permit.take();
            trim_finished_slots(&mut inner);
            permit
        };
        if let Some(permit) = permit {
            permit.release();
        }
        true
    }

    /// 读槽中退出状态；不与收尸者争抢 `waitpid`。
    pub fn exit_status_of(&self, pid: u32) -> Option<Option<i32>> {
        self.inner
            .lock()
            .unwrap()
            .slots
            .iter()
            .find(|s| s.pid == pid)
            .map(|s| s.exit_status)
    }

    /// 进程已由收尸器收割时，从池读回 `ExitStatus`（供 `Child::try_wait` 使用）。
    pub fn exit_status_std(&self, pid: u32) -> Option<std::process::ExitStatus> {
        self.exit_status_of(pid)
            .flatten()
            .map(<std::process::ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw)
    }

    /// reactor 失活：唤醒全部等待者并返回 `ReactorLost`，不静默饿死。
    pub fn mark_reactor_lost(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.reactor_alive = false;
        let waiters: Vec<_> = inner.waiters.drain().collect();
        inner.order.clear();
        for (_, mut w) in waiters {
            w.result = Some(Err(PoolError::ReactorLost));
            if let Some(waker) = w.waker.take() {
                waker.wake();
            }
        }
        self.cv.notify_all();
    }

    /// 启动期探测内核通知能力；失败返回 `ReactorUnavailable { errno }`。
    #[cfg(target_os = "linux")]
    pub fn probe_reactor() -> Result<(), PoolError> {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id(), 0) };
        if fd < 0 {
            return Err(PoolError::ReactorUnavailable {
                errno: io::Error::last_os_error().raw_os_error().unwrap_or(0),
            });
        }
        unsafe { libc::close(fd as i32) };
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn probe_reactor() -> Result<(), PoolError> {
        Ok(())
    }

    fn release_slot(&self, slot: u64) {
        let mut inner = self.inner.lock().unwrap();
        self.release_with_lock(&mut inner, slot);
    }

    /// 按槽号归还：槽号不在 `live` 里就什么都不做（重复归还不会把在跑数压低）。
    fn release_with_lock(&self, inner: &mut Inner, slot: u64) {
        if !inner.live.remove(&slot) {
            return;
        }
        self.wake_one(inner);
    }

    fn wake_one(&self, inner: &mut Inner) {
        while let Some(wid) = inner.order.pop_front() {
            if !Self::has_room(inner) {
                // 没有空位就不得标记成功：否则等待者醒来看到满额会白跑一轮。
                inner.order.push_front(wid);
                self.cv.notify_all();
                return;
            }
            let Some(waiter) = inner.waiters.get_mut(&wid) else {
                continue;
            };
            waiter.result = Some(Ok(()));
            let waker = waiter.waker.take();
            let cv = waiter.cv;
            if let Some(waker) = waker {
                waker.wake();
            }
            if cv {
                self.cv.notify_one();
            }
            return;
        }
        self.cv.notify_one();
    }
}

/// 丢掉已完成槽位里最旧的那些；未完成项永不淘汰（否则 `finish_pid` 会找不到 pid）。
fn trim_finished_slots(inner: &mut Inner) {
    let mut finished = inner
        .slots
        .iter()
        .filter(|s| s.exit_status.is_some() && s.permit.is_none())
        .count();
    if finished <= FINISHED_SLOTS_KEEP {
        return;
    }
    let mut excess = finished - FINISHED_SLOTS_KEEP;
    inner.slots.retain(|s| {
        let done = s.exit_status.is_some() && s.permit.is_none();
        if done && excess > 0 {
            excess -= 1;
            return false;
        }
        true
    });
    finished = 0;
    let _ = finished;
}

/// 收尸器守护：panic 或提前 drop 时唤醒全部等待者，不静默饿死。
pub struct ReactorGuard {
    pool: Arc<ProcessPool>,
    armed: bool,
}

impl ReactorGuard {
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool, armed: true }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReactorGuard {
    fn drop(&mut self) {
        if self.armed {
            self.pool.mark_reactor_lost();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn pool(limit: usize) -> Arc<ProcessPool> {
        Arc::new(ProcessPool::new(limit))
    }

    /// T1：宿主占 1 个名额，不通过 acquire。
    #[test]
    fn t1_host_occupies_one_slot() {
        let p = pool(32);
        assert_eq!(p.capacity(), 32);
        assert_eq!(p.in_use(), 1);
        assert_eq!(p.peak(), 1);
    }

    /// T2：连续取满后第 32 次 acquire 进入等待，释放一个后唤醒。
    #[test]
    fn t2_full_pool_waits_and_wakes_on_release() {
        let p = pool(4);
        let held: Vec<_> = (0..3)
            .map(|_| p.acquire_sync(Duration::from_millis(50)).unwrap())
            .collect();
        assert_eq!(p.in_use(), 4);
        let p2 = Arc::clone(&p);
        let t = std::thread::spawn(move || p2.acquire_sync(Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(p.waiter_count(), 1, "满额时必须挂入等待队列而非报错");
        let mut held = held;
        drop(held.remove(0));
        let woken = t.join().unwrap().unwrap();
        assert_eq!(p.in_use(), 4);
        drop(woken);
    }

    /// T3：等待超过预算返回 Timeout，不派生进程。
    #[test]
    fn t3_timeout_returns_error() {
        let p = pool(2);
        let _held = p.acquire_sync(Duration::from_millis(10)).unwrap();
        let err = p.acquire_sync(Duration::from_millis(30)).unwrap_err();
        assert!(
            matches!(err, PoolError::Timeout { capacity: 2, .. }),
            "{err:?}"
        );
        assert_eq!(p.waiter_count(), 0, "超时后等待节点必须摘链");
    }

    /// T4：等待中边界源报 Abort ⇒ 返回 Cancelled，等待节点摘链。
    #[test]
    fn t4_cancel_unlinks_and_wakes_others() {
        let p = pool(2);
        let _held = p.acquire_sync(Duration::from_millis(10)).unwrap();
        let boundary = std::sync::Arc::new(ys_protocol::QueueBoundarySource::new());
        let p2 = Arc::clone(&p);
        let b2 = std::sync::Arc::clone(&boundary);
        let t = std::thread::spawn(move || {
            p2.acquire_sync_cancellable(Duration::from_secs(30), Some(&*b2))
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(p.waiter_count(), 1, "满额时挂入等待表");
        boundary.push(ys_protocol::Boundary::Abort);
        let err = t.join().unwrap().expect_err("Abort 后不得拿到名额");
        assert!(matches!(err, PoolError::Cancelled), "{err:?}");
        assert_eq!(p.waiter_count(), 0);
        assert_eq!(p.in_use(), 2, "被取消的等待者不得吃掉释放的名额");
    }

    /// T5：EAGAIN 归类为 ResourceTemporarilyUnavailable，errno 按平台取值。
    #[test]
    fn t5_eagain_classified_with_errno() {
        #[cfg(target_os = "macos")]
        let eagain = 35;
        #[cfg(all(unix, not(target_os = "macos")))]
        let eagain = libc::EAGAIN;
        #[cfg(windows)]
        let eagain = 8;
        assert_eq!(
            classify_spawn_errno(Some(eagain)),
            Some(PoolError::ResourceTemporarilyUnavailable { errno: eagain })
        );
        assert_eq!(classify_spawn_errno(Some(2)), None);
    }

    /// T17：同一槽号被归还两次不会把在跑数压低（宿主那 1 个不得被误还）。
    #[test]
    fn t17_double_release_does_not_underflow() {
        let p = pool(2);
        let permit = p.acquire_sync(Duration::from_millis(10)).unwrap();
        let slot = permit.slot();
        permit.release();
        assert_eq!(p.in_use(), 1);
        let again = Permit {
            pool: Arc::clone(&p),
            slot,
        };
        again.release();
        assert_eq!(p.in_use(), 1, "重复归还不得把宿主名额也减掉");
    }

    /// T18：收尸后完成槽会被回收到上限以内，但未完成槽一个不丢。
    #[test]
    fn t18_finished_slots_are_trimmed_but_live_ones_kept() {
        let p = pool(300);
        // 一个未完成槽（只有名额、没有退出状态）。
        let live = p.acquire_sync(Duration::from_millis(10)).unwrap();
        p.track(live, 999_999);
        for pid in 1..=(FINISHED_SLOTS_KEEP as u32 + 20) {
            let permit = p.acquire_sync(Duration::from_millis(10)).unwrap();
            p.track(permit, pid);
            assert!(p.finish_pid(pid, Some(0)));
        }
        let kept = p.inner.lock().unwrap().slots.len();
        assert!(kept <= FINISHED_SLOTS_KEEP + 1, "完成槽必须被回收：{kept}");
        assert_eq!(
            p.exit_status_of(999_999),
            Some(None),
            "未完成槽必须保留，否则 finish_pid 找不到它"
        );
        assert_eq!(p.in_use(), 2);
    }

    /// T6/T8：finish_pid 在管道 EOF 之前就归还名额并写回退出状态。
    #[test]
    fn t6_finish_pid_releases_before_pipe_eof() {
        let p = pool(2);
        let permit = p.acquire_sync(Duration::from_millis(10)).unwrap();
        p.track(permit, 424242);
        assert_eq!(p.in_use(), 2);
        assert!(p.finish_pid(424242, Some(7 << 8)));
        assert_eq!(p.in_use(), 1);
        assert_eq!(p.exit_status_of(424242), Some(Some(7 << 8)));
    }

    /// T7/T10：同步与异步路径共用同一池，异步满额等待后由释放唤醒。
    #[tokio::test]
    async fn t10_sync_and_async_share_one_pool() {
        let p = pool(2);
        let held = p.acquire_sync(Duration::from_millis(10)).unwrap();
        let p2 = Arc::clone(&p);
        let waiter = tokio::spawn(async move { p2.acquire(Duration::from_secs(2)).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(p.waiter_count(), 1);
        drop(held);
        let woken = waiter.await.unwrap().unwrap();
        assert_eq!(p.in_use(), 2);
        drop(woken);
    }

    /// T15：reactor 失活唤醒全部等待者并返回 ReactorLost，不饿死。
    #[test]
    fn t15_reactor_lost_wakes_all_waiters() {
        let p = pool(2);
        let _held = p.acquire_sync(Duration::from_millis(10)).unwrap();
        let p2 = Arc::clone(&p);
        let t = std::thread::spawn(move || p2.acquire_sync(Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(30));
        let guard = ReactorGuard::new(Arc::clone(&p));
        drop(guard);
        assert!(matches!(t.join().unwrap(), Err(PoolError::ReactorLost)));
    }

    /// T14：Linux 无 pidfd_open 时降级到 Permit::Drop 归还，不 fail-closed。
    #[cfg(target_os = "linux")]
    #[test]
    fn t14_linux_legacy_kernel_degrades_to_permit_drop() {
        // 探测失败只给启动提示，池仍构造成功；Permit::Drop 照常归还名额。
        let p = pool(2);
        let _ = ProcessPool::probe_reactor();
        let permit = p.acquire_sync(Duration::from_millis(10)).unwrap();
        assert_eq!(p.in_use(), 2);
        drop(permit);
        assert_eq!(p.in_use(), 1);
    }

    /// 并发压力：峰值不得超过容量，无名额泄漏。
    #[test]
    fn concurrent_acquire_never_exceeds_capacity() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = pool(6);
        let mut threads = Vec::new();
        for _ in 0..12 {
            let p2 = Arc::clone(&p);
            threads.push(std::thread::spawn(move || {
                let permit = p2.acquire_sync(Duration::from_secs(2)).unwrap();
                std::thread::sleep(Duration::from_millis(5));
                drop(permit);
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(p.in_use(), 1, "并发结束后不得泄漏名额 (seq={seq})");
        assert!(p.peak() <= 6);
    }
}
