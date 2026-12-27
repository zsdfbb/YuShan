//! subagent 派发：子事件只进本地 `CollectingSink`、不进父事件流，子表 = 父表去掉 `subagent`，结果 = 硬截断摘要 + 产物路径 + `StopReason`；形态见 [ADR-0022](../../../docs/adr/0022-subagent-dispatch.md)，落地裁定见 [ADR-0029](../../../docs/adr/0029-subagent-landing-decisions.md)。

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use async_trait::async_trait;
use serde_json::Value;
use ys_component::RunLimits;
use ys_core::{ContentBlock, EventError, Message, Role, StopReason, ToolCallId, Usage};
use ys_event::{AdviceKind, AgentEvent, CollectingSink, EventSink};
use ys_loop::AgentInput;
use ys_model::Model;
use ys_protocol::{Boundary, BoundarySource, QueueBoundarySource};
use ys_runtime::{AgentBuilder, AgentPorts};
use ys_session::{MemorySession, Session};
use ys_tool::{
    SubagentMode, SubagentOutcome, SubagentRunner, Tool, ToolContext, ToolError, ToolResult,
    ToolSpec,
};
use ys_tools_web::WebConfig;

use crate::prompt::{RoleTail, build_system_prompt_with_tail};
use crate::roles::RoleDef;
use crate::skills::Catalogue;

/// 回传摘要的**硬上限**（截断责任在代码，不在提示词）。
pub const MAX_SUMMARY_BYTES: usize = 8 * 1024;
/// 每回合派发次数上限（ADR-0022 决策 15；ADR-0029 §5①）。超限返回**响亮的 `Err`**。
pub const DEFAULT_MAX_DISPATCHES_PER_TURN: u32 = 16;
/// `explore` 轮数上限：到点强制交卷返回已找到的内容；真正的约束是轮数而非时间，实测撞满时每轮只 1.9–4.7 s。
pub const EXPLORE_MAX_ROUNDS: u32 = 16;

/// `explore` 的轮数软提醒阈值：硬上限的 2/3，留 6 轮收尾余量；继承父级默认 60 会让它永不触发。
pub const EXPLORE_SOFT_ROUND_ADVICE_AT: usize = 10;

/// `explore` 墙钟预算：与 [`EXPLORE_MAX_ROUNDS`] 是**或**关系，任一先到即进入收卷轮；它约束的是工具卡住 / 单轮特别慢。
pub const EXPLORE_WALL_CLOCK: Duration = Duration::from_secs(300);

/// 收卷轮的独立宽限：不留它，恰好卡在预算到点的收卷轮会被立刻判超时、白跑一趟（一次往返实测 2–5 s）。
pub const EXPLORE_FINAL_REPORT_GRACE: Duration = Duration::from_secs(60);
/// 产物保留期 —— 启动期 sweep 超过此龄的文件（只对 Primary 档）。
pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// 单条诊断的硬上限（含 `[diagnostic:` 前缀与截断标记）。
const MAX_DIAGNOSTIC_BYTES: usize = 1024;

/// journal 单文件上限：作用是**兜住失控增长**而非裁剪现场，故取正常派发触不到的量级；触顶后停写并留一条标记行，不轮转。
const JOURNAL_MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// journal 里 `ToolResult` 正文的上限：崩溃现场的价值在「跑到哪、调了什么」，不在完整工具输出。
const JOURNAL_MAX_TOOL_RESULT_BYTES: u64 = 4 * 1024;

/// 触顶后写入的标记行（每次派发至多一条）。
const JOURNAL_TRUNCATED_MARKER: &str = "{\"truncated\":true}\n";

/// 打开 journal 时遇到 `AlreadyExists` 的重试次数（换 `seq` 重试，仍失败则降级）。
const JOURNAL_OPEN_ATTEMPTS: u32 = 3;
const DIAGNOSTIC_PREFIX: &str = "[diagnostic: ";

/// 跨回合最多滞留多少条未投出的后台结果：与 [`DEFAULT_MAX_DISPATCHES_PER_TURN`] 同量级，超出**淘汰最旧**（结果仍能从产物转录找回）。
pub const MAX_PENDING_RESULTS: usize = 32;

/// 子 agent 被取消时的可归因来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelCause {
    ParentTurnCancelled,
    ChildBudget,
    Unknown,
}

impl CancelCause {
    fn as_str(self) -> &'static str {
        match self {
            Self::ParentTurnCancelled => "parent-turn-cancelled",
            Self::ChildBudget => "child-budget",
            Self::Unknown => "unknown",
        }
    }
}

/// 子的边界源：`is_aborted` 透传父的，`take()` **只取自己那份**、绝不消费父队列，插话探针恒 `false`。
pub struct ChildBoundary {
    own: Arc<QueueBoundarySource>,
    parent: Option<Arc<dyn BoundarySource>>,
}

impl ChildBoundary {
    /// `parent` 必须是 `Arc`（要 coerce 成 `Arc<dyn BoundarySource>`，借用会带上父的生命周期）；生产路径走 [`new_with_own`](Self::new_with_own)，本构造仅供测试。
    #[cfg(test)]
    pub fn new(parent: Option<Arc<dyn BoundarySource>>) -> Self {
        Self {
            own: Arc::new(QueueBoundarySource::new()),
            parent,
        }
    }

    /// 用调用方给的 `own` 构造：队列要在 `tokio::spawn` **之前**登记进 [`SubagentHandles`]，否则父的 `subagent_send` 落空。
    pub fn new_with_own(
        parent: Option<Arc<dyn BoundarySource>>,
        own: Arc<QueueBoundarySource>,
    ) -> Self {
        Self { own, parent }
    }

    /// 自己那份边界源（watchdog 往这里 `push(Abort)`）。
    pub fn own(&self) -> Arc<QueueBoundarySource> {
        self.own.clone()
    }
}

/// `Debug` 只输出「是否有父」—— **不打印父队列内容**（避免泄露 steer 正文）。
impl std::fmt::Debug for ChildBoundary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildBoundary")
            .field("has_parent", &self.parent.is_some())
            .finish()
    }
}

impl BoundarySource for ChildBoundary {
    fn take(&self) -> Option<Boundary> {
        self.own.take()
    }
    fn is_aborted(&self) -> bool {
        self.own.is_aborted() || self.parent.as_ref().is_some_and(|p| p.is_aborted())
    }
    /// **只看 `own`**：父的插话不得打断子的工作（否则表现为「孩子命令莫名提前中止」）。
    fn has_pending_steer(&self) -> bool {
        self.own.has_pending_steer()
    }
}

/// 子 agent usage 的累加器（跨并发派发无锁）。父回合末 drain 进 `TurnStats`。
#[derive(Default)]
pub struct UsageTotals {
    input: AtomicU64,
    output: AtomicU64,
    hit: AtomicU64,
    /// 未命中累计：与 `hit` 配对，**只在 `hit` 上报时才累加**，不可从聚合后的 `input − hit` 派生。
    miss: AtomicU64,
    /// 是否有任一子调用上报了缓存命中读数（`Some(0)` 也算上报）。
    hit_reported: AtomicBool,
    /// 推理 token 累计；仅当至少一次子调用上报了 `Some(_)` 时才有意义（`reasoning_reported` 记录是否上报）。
    reasoning: AtomicU64,
    /// 是否有任一子调用上报了 `reasoning_tokens`（`Some(0)` 也算上报）。
    reasoning_reported: AtomicBool,
}

impl UsageTotals {
    /// 记账一个子 agent 回合：`cache` 取 `RunResult::cache_reading`（loop 的**逐轮**累加值），**不得**从 `run.usage` 派生。
    pub fn add_run(&self, run: &ys_loop::RunResult) {
        self.add(&run.usage, run.cache_reading);
    }

    /// 记账一份用量 + 显式缓存读数（`None` = 没有读数）：`hit` 与 `miss` 必须在同一条件下累加。
    pub fn add(&self, u: &Usage, cache: Option<(u32, u32)>) {
        self.input
            .fetch_add(u.input_tokens as u64, Ordering::Relaxed);
        self.output
            .fetch_add(u.output_tokens as u64, Ordering::Relaxed);
        if let Some((h, m)) = cache {
            self.hit.fetch_add(h as u64, Ordering::Relaxed);
            self.miss.fetch_add(m as u64, Ordering::Relaxed);
            self.hit_reported.store(true, Ordering::Relaxed);
        }
        if let Some(v) = u.reasoning_tokens {
            self.reasoning.fetch_add(v as u64, Ordering::Relaxed);
            self.reasoning_reported.store(true, Ordering::Relaxed);
        }
    }

    /// 取走累计值并清零（回合末一次）：任何子调用报过 ⇒ `Some(累计)`、一次都没报过 ⇒ `None`，不得恒写 0（那会把未上报与真 0 折叠）。
    pub fn drain(&self) -> (Usage, Option<(u32, u32)>) {
        let hit_reported = self.hit_reported.swap(false, Ordering::Relaxed);
        let hit = self.hit.swap(0, Ordering::Relaxed) as u32;
        let miss = self.miss.swap(0, Ordering::Relaxed) as u32;
        let reported = self.reasoning_reported.swap(false, Ordering::Relaxed);
        let reasoning = self.reasoning.swap(0, Ordering::Relaxed) as u32;
        let usage = Usage {
            input_tokens: self.input.swap(0, Ordering::Relaxed) as u32,
            output_tokens: self.output.swap(0, Ordering::Relaxed) as u32,
            prompt_cache_hit_tokens: hit_reported.then_some(hit),
            prompt_cache_miss_tokens: None,
            reasoning_tokens: reported.then_some(reasoning),
        };
        // `miss` 必须单独带出：`usage.cache_split()` 拿聚合后的 `input` 去减，会把没上报的子调用整个 input 算成未命中。
        (usage, hit_reported.then_some((hit, miss)))
    }
}

/// 一条已跑完、尚未送达的后台派发结果：只在「完成时本回合已结束」或「落点未绑定」时入表，正常路径直接进本回合边界源。
struct PendingResult {
    /// 派发时所属会话：结果只能回到该会话，别的会话不得代收。
    session: String,
    handle: String,
    message: Message,
}

/// 后台派发结果的**进程级**投递表：`tokio::spawn` 是分离任务，子 agent 在父回合结束后仍会跑（实测转录晚 2~6 分钟落盘），故先落本表跨回合存活、再由每回合开头补投进**当前**边界源；**按会话隔离** —— 别的会话遗留的结果只留在表里，不得投给当前会话。
#[derive(Default)]
pub struct PendingResults {
    inner: Mutex<PendingInner>,
    /// 有结果落地时的一次性唤醒；必须是 `notify_one`（存 permit）—— `notify_waiters` 在消费端没挂在 `notified()` 上的间隙里会落空。
    wake: tokio::sync::Notify,
}

#[derive(Default)]
struct PendingInner {
    /// 本回合的投递落点与它所属会话（`None` = 未绑定 ⇒ 结果留表等下回合补投）。
    sink: Option<(String, Arc<QueueBoundarySource>)>,
    /// 绑定时那格的代数：解绑只在代数仍相同时生效，避免晚 drop 的旧守卫抹掉新回合刚绑的落点。
    generation: u64,
    /// 未送达的结果，**入表顺序**（最旧在前）。
    queue: Vec<PendingResult>,
    /// `subagent_await` 的等待集合：核销完才允许追问链继续。
    parked: Option<ParkState>,
}

/// 一次声明式等待的会话归属与未核销句柄（升序）。
struct ParkState {
    session: String,
    handles: BTreeSet<String>,
}

impl PendingResults {
    /// 绑定本回合的落点与会话（守卫 drop 时解绑）；后一次绑定替换前一次。
    pub fn bind(
        self: &Arc<Self>,
        sink: Arc<QueueBoundarySource>,
        session: impl Into<String>,
    ) -> PendingResultsBinding {
        let generation = {
            let mut inner = self.lock();
            inner.generation = inner.generation.wrapping_add(1);
            inner.sink = Some((session.into(), sink));
            inner.generation
        };
        PendingResultsBinding {
            results: Arc::clone(self),
            generation,
        }
    }

    fn unbind(&self, generation: u64) {
        let mut inner = self.lock();
        if inner.generation == generation {
            inner.sink = None;
        }
    }

    /// 交付一条结果：已绑定落点且属同一会话 ⇒ 直接进本回合边界源；未绑定或落点属别的会话 ⇒ 留表（只算本会话名额）。返回 `true` = 已投出。
    fn deliver(self: &Arc<Self>, session: &str, handle: String, message: Message) -> bool {
        // **先取落点、释放锁，再 push**：`push` 会唤醒等待者，持锁调外部代码是坏习惯。
        let (sink, released) = {
            let mut inner = self.lock();
            let released = Self::redeem_locked(&mut inner, session, &handle);
            let sink = match inner.sink.clone() {
                Some((bound, sink)) if bound == session => sink,
                _ => {
                    // 未绑定（回合已结束 / 尚未开始）⇒ 留表，本会话下一回合补投。
                    // 名额按会话算：一个会话的结果不得挤掉另一个会话的。
                    let full = inner.queue.iter().filter(|p| p.session == session).count()
                        >= MAX_PENDING_RESULTS;
                    if full && let Some(pos) = inner.queue.iter().position(|p| p.session == session)
                    {
                        let dropped = inner.queue.remove(pos);
                        crate::logging::log(&format!(
                            "subagent: 会话 {session} 未投出的结果超过 {MAX_PENDING_RESULTS} 条，淘汰最旧的一条（{}）—— \
                             完整转录仍在该次派发的产物文件里",
                            dropped.handle
                        ));
                    }
                    inner.queue.push(PendingResult {
                        session: session.to_string(),
                        handle,
                        message,
                    });
                    drop(inner);
                    // 唤醒在**锁外**：持锁调外部代码是坏习惯（`push` 也会唤醒等待者）。
                    self.wake.notify_one();
                    return false;
                }
            };
            (sink, released)
        };
        sink.push(Boundary::Deferred { handle, message });
        if released {
            self.wake.notify_one();
        }
        true
    }

    /// 声明等待一组在跑句柄；空集合不置位，返回实际等待的句柄（升序）。
    pub fn park(&self, session: &str, handles: Vec<String>) -> Vec<String> {
        let set: BTreeSet<String> = handles.into_iter().collect();
        if set.is_empty() {
            return Vec::new();
        }
        let mut inner = self.lock();
        let list: Vec<String> = set.iter().cloned().collect();
        inner.parked = Some(ParkState {
            session: session.to_string(),
            handles: set,
        });
        list
    }

    /// 本会话是否仍在等待未核销的句柄。
    pub fn is_parked(&self, session: &str) -> bool {
        self.lock()
            .parked
            .as_ref()
            .is_some_and(|p| p.session == session && !p.handles.is_empty())
    }

    /// 清掉本会话的等待状态（取消 / 用户新发言 / 会话切换时调用）。
    pub fn clear_park(&self, session: &str) {
        let mut inner = self.lock();
        if inner.parked.as_ref().is_some_and(|p| p.session == session) {
            inner.parked = None;
        }
    }

    /// 核销一条已收场的句柄；集合空 ⇒ 解除等待并唤醒。返回 `true` = 本次核销解除了等待。
    fn redeem_locked(inner: &mut PendingInner, session: &str, handle: &str) -> bool {
        let Some(park) = inner.parked.as_mut() else {
            return false;
        };
        if park.session != session || !park.handles.remove(handle) {
            return false;
        }
        if park.handles.is_empty() {
            inner.parked = None;
            return true;
        }
        false
    }

    /// 该会话是否还有未投出的结果 —— [`notified`](Self::notified) 唤醒后的必要复核（permit 可能跨回合残留）。
    pub fn has_pending(&self, session: &str) -> bool {
        self.lock().queue.iter().any(|p| p.session == session)
    }

    /// 等到等待集合释放或新结果入表：只报「可能有」，消费端一律核对谓词后再动。
    pub async fn notified(&self) {
        self.wake.notified().await;
    }

    /// 等待本会话的 park 释放（headless 无回合外唤醒，故单等待者循环核对谓词）。
    pub async fn wait_release(&self, session: &str) {
        while self.is_parked(session) {
            self.notified().await;
        }
    }

    /// 取走该会话全部未投出的结果（当前回合的补投入口），按入表顺序；别的会话的条目原样留表。
    pub fn take_pending(&self, session: &str) -> Vec<(String, Message)> {
        let mut inner = self.lock();
        let mut taken = Vec::new();
        let mut kept = Vec::new();
        for p in inner.queue.drain(..) {
            if p.session == session {
                taken.push((p.handle, p.message));
            } else {
                kept.push(p);
            }
        }
        inner.queue = kept;
        taken
    }

    /// 该会话未投出条数（**仅供测试** —— 生产路径不需要它，故不进非测试构建）。
    #[cfg(test)]
    pub fn pending_len(&self, session: &str) -> usize {
        self.lock()
            .queue
            .iter()
            .filter(|p| p.session == session)
            .count()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PendingInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// [`PendingResults::bind`] 的 RAII 守卫 —— drop 时解绑本回合的落点。
pub struct PendingResultsBinding {
    results: Arc<PendingResults>,
    generation: u64,
}

impl Drop for PendingResultsBinding {
    fn drop(&mut self) {
        self.results.unbind(self.generation);
    }
}

/// handle → 在跑的子 agent 的注册项：用 `Weak` 让收尾自动失效；label 与 target 同表，以保证「谁在跑」只有一个真值。
#[derive(Default)]
pub struct SubagentHandles {
    inner: Mutex<HashMap<String, HandleEntry>>,
}

/// 一个在跑的子 agent 的注册项：`target` 是投递目标（`Weak` ⇒ 收尾即失效），`label` 是模型给的人类可读主题。
struct HandleEntry {
    target: Weak<QueueBoundarySource>,
    label: Arc<str>,
}

impl SubagentHandles {
    /// 登记投递目标，**必须在 `tokio::spawn` 之前**调用：晚注册会让父的 `send` 落空。
    pub fn register(
        &self,
        handle: impl Into<String>,
        own: Arc<QueueBoundarySource>,
        label: Arc<str>,
    ) {
        self.lock().insert(
            handle.into(),
            HandleEntry {
                target: Arc::downgrade(&own),
                label,
            },
        );
    }

    /// 投递给仍在跑的子 agent（子在下一个轮边界看到）：角色用 [`Role::User`] 而非 `Harness`，否则子转录会出现「父 harness 说过话」的误导；投不出去一律 `Err`。
    pub fn send(&self, handle: &str, message: &str) -> Result<(), String> {
        // 先取目标、放锁，再 `push`：持锁调外部代码是坏习惯（`push` 会唤醒等待者）。
        let own = {
            let mut inner = self.lock();
            let own = inner.get(handle).and_then(|e| e.target.upgrade());
            if own.is_none() {
                // 顺手清理已失效项，让错误正文里的列表就是当下真在跑的那批。
                inner.retain(|_, e| e.target.strong_count() > 0);
            }
            own
        };
        match own {
            Some(own) => {
                own.push(Boundary::Steer(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: message.to_string(),
                    }],
                }));
                Ok(())
            }
            None => Err(format!(
                "没有在跑的子 agent 叫 `{handle}`（可能已收尾或句柄写错）。{}",
                self.describe_live()
            )),
        }
    }

    /// 当前**仍在跑**的 handle（升序）—— 已收尾的条目顺手清理掉。
    pub fn live_handles(&self) -> Vec<String> {
        let mut inner = self.lock();
        inner.retain(|_, e| e.target.strong_count() > 0);
        let mut handles: Vec<String> = inner.keys().cloned().collect();
        handles.sort();
        handles
    }

    /// 当前**仍在跑**的子 agent 及主题（按 handle 升序）：先清理死项再收集，键集合与 [`Self::live_handles`] 恒等。
    pub fn live_labels(&self) -> Vec<(String, Arc<str>)> {
        let mut inner = self.lock();
        inner.retain(|_, e| e.target.strong_count() > 0);
        let mut rows: Vec<(String, Arc<str>)> = inner
            .iter()
            .map(|(handle, e)| (handle.clone(), e.label.clone()))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// 错误正文里的「有效 handle」一句话（锁内不留悬垂引用）。
    fn describe_live(&self) -> String {
        let live = self.live_handles();
        if live.is_empty() {
            "当前没有在跑的子 agent".to_string()
        } else {
            format!("当前有效的 handle：{}", live.join(", "))
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, HandleEntry>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 进程级的「仍在跑的子 agent 数」与并发上限：超限排队而非报错（ADR-0022 决策 14）。
pub struct LiveSubagents {
    semaphore: Arc<Semaphore>,
}

impl Default for LiveSubagents {
    fn default() -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(ys_component::DEFAULT_MAX_PARALLEL_TOOLS)),
        }
    }
}

impl LiveSubagents {
    /// 占一个并发名额；守卫 drop 时归还，**必须在 `tokio::spawn` 之前** await（模型 / 额度解析成功之后）。
    pub async fn enter(self: &Arc<Self>) -> LiveGuard {
        let permit = Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .expect("semaphore 未关闭");
        LiveGuard { _permit: permit }
    }

    /// 仍在跑的数量（测试断言用）。
    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.semaphore.available_permits()
    }
}

/// [`LiveSubagents::enter`] 的 RAII 守卫 —— drop 时归还并发名额。
pub struct LiveGuard {
    _permit: OwnedSemaphorePermit,
}

/// **不变量**：该守卫必须把名额还回去 —— `execute` 的四条退出路径只靠 `Drop` 才能全覆盖。
#[tokio::test]
async fn live_guard_returns_the_slot_on_drop() {
    let live = Arc::new(LiveSubagents::default());
    assert_eq!(live.count(), ys_component::DEFAULT_MAX_PARALLEL_TOOLS, "初始名额全空闲");

    {
        let _a = live.enter().await;
        let _b = live.enter().await;
        assert_eq!(
            live.count(),
            ys_component::DEFAULT_MAX_PARALLEL_TOOLS - 2,
            "两次 enter ⇒ 剩余名额减 2"
        );
    }
    assert_eq!(live.count(), ys_component::DEFAULT_MAX_PARALLEL_TOOLS, "守卫 drop 后名额归位");
}

/// 并发上限 = `DEFAULT_MAX_PARALLEL_TOOLS`：占满后第 5 个 `enter` 排队，释放一个才成功。
#[tokio::test]
async fn enter_queues_beyond_max_parallel_tools() {
    let live = Arc::new(LiveSubagents::default());
    let cap = ys_component::DEFAULT_MAX_PARALLEL_TOOLS;
    let mut guards = Vec::new();
    for _ in 0..cap {
        guards.push(live.enter().await);
    }
    assert_eq!(live.count(), 0, "并发名额已占满");

    let waiting = Arc::clone(&live);
    let fifth = tokio::spawn(async move { waiting.enter().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), async {
            // 让 spawned 任务有机会跑到 acquire。
            tokio::task::yield_now().await;
        })
        .await
        .is_ok()
    );
    assert!(
        !fifth.is_finished(),
        "超过并发上限时必须排队，不得立刻拿到名额"
    );

    guards.pop();
    let guard = tokio::time::timeout(Duration::from_secs(2), fifth)
        .await
        .expect("释放一个名额后排队者应成功")
        .expect("spawn 不应 panic");
    drop(guard);
    drop(guards);
    assert_eq!(live.count(), cap, "所有守卫 drop 后名额全归位");
}

/// `has_pending` 与 `take_pending` 口径一致：前者判「要不要提示」，后者真正取走。
#[test]
fn pending_results_has_pending_matches_the_queue() {
    let results = Arc::new(PendingResults::default());
    assert!(!results.has_pending("s1"), "初始为空");

    let delivered = results.deliver(
        "s1",
        "sa1".to_string(),
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "r".into() }],
        },
    );
    assert!(!delivered, "未绑定落点时不算已投出");
    assert!(results.has_pending("s1"), "入表后 has_pending 必须为真");

    let taken = results.take_pending("s1");
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].0, "sa1");
    assert!(!results.has_pending("s1"), "取走后必须为空");
}

/// **唤醒必须存 permit**：结果在消费端还没开始等时落地，也不能丢通知。
#[tokio::test]
async fn pending_results_wakeup_survives_no_waiter() {
    let results = Arc::new(PendingResults::default());

    // 先入表（此刻没有 waiter）、再开始等 —— 子 agent 收尾时 app 循环多半正阻塞在 `request_rx.recv()`。
    results.deliver(
        "s1",
        "sa1".to_string(),
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "late".into(),
            }],
        },
    );
    assert!(results.has_pending("s1"), "应已入表");

    // 若唤醒没存 permit，这里会永远挂住。
    tokio::time::timeout(Duration::from_secs(2), results.notified())
        .await
        .expect("唤醒必须在无 waiter 时存下 permit，否则迟到的结果永远不会被看见");
}

/// 产物目录：`[paths].subagents` 显式设置时是 **Override 档（只写不删）**，否则 `--config` 派生的默认目录（启动期可 sweep）。
pub struct SubagentsDir {
    path: PathBuf,
    sweep: bool,
}

impl SubagentsDir {
    /// 由路径派生结果构造：`explicit` 为真（`[paths].subagents` 显式给了）⇒ **只写不删**。
    pub fn from_paths(path: PathBuf, explicit: bool) -> Self {
        Self {
            path,
            sweep: !explicit,
        }
    }

    /// 测试注入的显式落点（不往真实的 `~/.yushan/subagents/` 写）；`sweep` 仅在为 `true` 时启用启动期清理。
    #[cfg(test)]
    pub fn at(path: PathBuf, sweep: bool) -> Self {
        Self { path, sweep }
    }

    /// 启动期清理：只对 Primary 档生效，删超过 [`RETENTION`] 的文件。
    pub fn sweep_old(&self) {
        if !self.sweep {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&self.path) else {
            return;
        };
        let now = std::time::SystemTime::now();
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let Ok(age) = now.duration_since(modified) else {
                continue;
            };
            if age > RETENTION {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// 写一份子转录，返回绝对路径。文件名含进程 id + 进程内原子序号（并行安全）。
    fn write_transcript(&self, body: &str, seq: u64) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(&self.path)?;
        let path = self.transcript_path(seq);
        std::fs::write(&path, body)?;
        Ok(std::fs::canonicalize(&path).unwrap_or(path))
    }

    /// 正常收尾：写 markdown 转录，成功后删掉旁路 journal；转录写失败时**保留**它（那时它是唯一残留记录）。
    fn finish_transcript(&self, body: &str, seq: u64) -> std::io::Result<PathBuf> {
        let path = self.write_transcript(body, seq)?;
        let _ = std::fs::remove_file(self.journal_path(seq));
        Ok(path)
    }

    /// 终态转录路径：`<dir>/<pid>_<seq>.md`。
    fn transcript_path(&self, seq: u64) -> PathBuf {
        self.path.join(format!("{}_{}.md", std::process::id(), seq))
    }

    /// 旁路 journal 路径：与终态转录共用同一个 `seq` ⇒ 崩溃残留的 journal 与它的 `.md` 天然配对。
    fn journal_path(&self, seq: u64) -> PathBuf {
        self.path
            .join(format!("{}_{}.live.jsonl", std::process::id(), seq))
    }
}

/// 一次派发的产物序号：进程 id + 进程内原子序号（并行安全）；journal 与最终 `.md` 共用同一份。
fn next_seq() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 子 agent 的事件出口：内存收集 + 旁路 journal（只服务排障，正常收尾时删除）。
struct JournalingSink {
    inner: CollectingSink,
    /// `None` ⇒ journal 打不开，本 sink 静默降级为纯内存收集。
    journal: Option<std::fs::File>,
    /// journal 与最终 `.md` 共用的序号（调用方经 [`Self::seq`] 取，保证两者配对）。
    seq: u64,
    /// 已成功写入 journal 的正文字节数（写 `{"truncated":true}` 标记行时不累加）。
    written: u64,
    /// `true` ⇒ 已触顶并写过标记行，此后不再写任何行。
    truncated: bool,
    /// 本 sink 的单文件上限。生产恒为 [`JOURNAL_MAX_BYTES`]；测试注入更小值。
    max_bytes: u64,
}

impl JournalingSink {
    /// 打开 journal 并独占采用一个 `seq`：`create_new` 必需（`seq` 每进程从 0 起、OS 会复用 pid），允许追加会写进上一次崩溃的现场。
    fn new(dir: &SubagentsDir, first_seq: u64) -> Self {
        Self::with_limit(dir, first_seq, JOURNAL_MAX_BYTES)
    }

    /// 同 [`Self::new`]，但用显式上限（测试注入小上限用）。
    fn with_limit(dir: &SubagentsDir, first_seq: u64, max_bytes: u64) -> Self {
        if let Some(parent) = dir.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::create_dir_all(&dir.path);

        let mut seq = first_seq;
        let mut journal = None;
        for attempt in 0..JOURNAL_OPEN_ATTEMPTS {
            match std::fs::OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(dir.journal_path(seq))
            {
                Ok(file) => {
                    journal = Some(file);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    // 只有还有重试机会才换号；最后一次换号也无意义。
                    if attempt + 1 < JOURNAL_OPEN_ATTEMPTS {
                        seq = next_seq();
                    }
                }
                Err(_) => break,
            }
        }
        Self {
            inner: CollectingSink::new(),
            journal,
            seq,
            written: 0,
            truncated: false,
            max_bytes,
        }
    }

    /// 本 sink 最终采用的序号。journal 与 `.md` 必须用它，两者才天然配对。
    fn seq(&self) -> u64 {
        self.seq
    }

    /// 已收集的事件（与 journal 无关，journal 只是旁路副本）。
    fn events(&self) -> &[AgentEvent] {
        self.inner.events()
    }

    /// journal 是否真的写过字节：降级或零事件都不算，诊断只在有现场时给路径。
    fn has_journal_bytes(&self) -> bool {
        self.journal.is_some() && self.written > 0
    }

    /// 追加一行到 journal。超过 [`Self::max_bytes`] 时停写并留**一次**标记行。
    fn append_line(&mut self, line: &str) {
        let Some(journal) = self.journal.as_mut() else {
            return;
        };
        if self.truncated {
            return;
        }
        let len = line.len() as u64;
        if self.written + len > self.max_bytes {
            // 标记行很短，允许它把文件略微顶过上限。
            self.truncated = true;
            let _ = journal.write_all(JOURNAL_TRUNCATED_MARKER.as_bytes());
            return;
        }
        if journal.write_all(line.as_bytes()).is_ok() {
            self.written += len;
        }
    }
}

impl EventSink for JournalingSink {
    /// **只**进内存、**不**写盘：这是模型流式回调的同步快路径（每 token 一次），写盘会毁掉流式。
    fn try_emit(&mut self, event: AgentEvent) -> Result<(), AgentEvent> {
        self.inner.try_emit(event)
    }

    /// 先落 journal 一行 JSON，再转给 inner：写盘是单次 append 系统调用，本路径频率是「每工具 / 每轮一次」，失败静默忽略。
    fn emit<'a>(
        &'a mut self,
        event: AgentEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), EventError>> + Send + 'a>> {
        // 流式增量是每 token 一次的高频事件，journal 只记结构性事件 ⇒ 直接透传。
        if matches!(
            event,
            AgentEvent::ModelTextDelta { .. } | AgentEvent::ModelThinkingDelta { .. }
        ) {
            return Box::pin(async move { self.inner.emit(event).await });
        }
        if self.journal.is_some()
            && let Some(line) = journal_json_line(&event)
        {
            self.append_line(&line);
        }
        Box::pin(async move { self.inner.emit(event).await })
    }

    fn begin_turn(&mut self, turn: u32) {
        self.inner.begin_turn(turn);
    }
}

/// 空 skill 目录：未注入 catalogue 时的占位（自定义角色子面不含 skill 段）。
fn empty_catalogue() -> Catalogue {
    Catalogue {
        lines: String::new(),
        bytes: 0,
        omitted: 0,
        entries: Vec::new(),
    }
}

/// 按名构造的模型实例缓存，键 = **归属 provider + 模型名 + 构建时的有效推理强度**；结果含旧档位 / 同名跨 provider 串用实例的风险由键承担。
pub(crate) type SubagentModelCache =
    Arc<Mutex<HashMap<(Option<String>, String, Option<String>), Arc<dyn Model>>>>;

/// app 侧的派发实现：每回合构造一份（计数器天然 per-turn）。
pub struct AppSubagentRunner<'a> {
    parent_model: Option<Arc<dyn Model>>,
    /// 按名构造模型用（`model` 参数）；`None` = 未接线 ⇒ 指定模型名一律 fail-closed。
    config: Option<&'a crate::config::Config>,
    /// 按「模型名 + 构建时档位」缓存实例（跨派发复用连接池 + TLS）；持 `Arc<dyn Model>` 因为执行要 `&dyn Model` 且需跨调用复用。
    model_cache: SubagentModelCache,
    child_prompt: String,
    /// 探索模式的系统提示（只读、带 `path:line` 输出契约）。
    explore_prompt: String,
    child_limits: RunLimits,
    child_budget: Duration,
    workspace: PathBuf,
    web: WebConfig,
    dir: Arc<SubagentsDir>,
    max_dispatches: u32,
    dispatched: AtomicU32,
    /// 当前回合号 —— 句柄 `sa{turn}.{n}` 的回合段由它给出 ⇒ 跨回合同名任务不会指错目标。
    turn: Arc<AtomicU32>,
    totals: Arc<UsageTotals>,
    /// 父回合的边界源：子的 `ChildBoundary` 要透传它的中止状态，故必须是 `Arc` 而非借用（要能进 `Arc<dyn BoundarySource>`）。
    parent_boundary: Option<Arc<dyn BoundarySource>>,
    /// 后台结果的**跨回合**投递表：子完成时本回合可能已结束，不能只往回合本地边界源 push；详见 [`PendingResults`]。
    results: Arc<PendingResults>,
    /// 进程级的「仍在跑」计数（ADR-0055）—— 父回合的收场判据经它读出。
    live: Arc<LiveSubagents>,
    /// handle → 在跑的子 agent 的注册项；与 `results` / `live` 同一条共享路径（后台在跑的子 agent 不随 `/resume` 重建）。
    handles: Arc<SubagentHandles>,
    /// 当前会话槽：派发时读它快照会话 id，结果只在同会话内投递。
    session: ys_tool::SessionSlot,
    /// 扫描得到的自定义角色（派发期按名查同一份定义）；空 ⇒ 只能派发内置两条。
    roles: Arc<Vec<RoleDef>>,
    /// skill 目录（自定义角色子面提示的固定段）。
    catalogue: Catalogue,
    /// 装配期探测**一次**的执行器（子表复用同一份，不每次派发重建沙箱）。
    exec: ys_tools_basic::Exec,
    /// `read` 结果字节预算（父子两表同值）。
    result_budget: usize,
    /// 父角色的允许集：`Some` ⇒ 派出的子表也要收窄到它（父只读时子不得可写）。
    parent_allow: Option<Vec<String>>,
}

impl<'a> AppSubagentRunner<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        parent_model: Option<Arc<dyn Model>>,
        config: Option<&'a crate::config::Config>,
        model_cache: SubagentModelCache,
        child_prompt: String,
        explore_prompt: String,
        child_limits: RunLimits,
        child_budget: Duration,
        workspace: PathBuf,
        web: WebConfig,
        dir: Arc<SubagentsDir>,
        totals: Arc<UsageTotals>,
        parent_boundary: Option<Arc<dyn BoundarySource>>,
        results: Arc<PendingResults>,
        live: Arc<LiveSubagents>,
    ) -> Self {
        // 子输出不进用户屏幕 ⇒ 流中断后丢弃已收到的部分输出、重发同一请求是安全的（`Err` 分支不 `append`）；用 1 次重试。
        let mut child_limits = child_limits;
        child_limits.stream_interrupt_retries = 1;

        Self {
            parent_model,
            config,
            model_cache,
            child_prompt,
            explore_prompt,
            child_limits,
            child_budget,
            workspace,
            web,
            dir,
            max_dispatches: DEFAULT_MAX_DISPATCHES_PER_TURN,
            dispatched: AtomicU32::new(0),
            turn: Arc::new(AtomicU32::new(0)),
            totals,
            parent_boundary,
            results,
            live,
            handles: Arc::new(SubagentHandles::default()),
            session: ys_tool::SessionSlot::new(""),
            roles: Arc::new(Vec::new()),
            catalogue: empty_catalogue(),
            exec: ys_tools_basic::Exec::unsandboxed(),
            result_budget: ys_tool::READ_RESULT_BUDGET_BYTES,
            parent_allow: None,
        }
    }

    /// 注入 `read` 结果字节预算（父子两表同值，否则同一 `read` 两处行为不一致）。
    pub fn with_result_budget(mut self, result_budget: usize) -> Self {
        self.result_budget = result_budget;
        self
    }

    /// 绑定父角色的允许集：`Some` ⇒ 派出的子表不得超出它（`plan` 只读时子 agent 也必须只读）。
    pub fn with_parent_allow(mut self, parent_allow: Option<Vec<String>>) -> Self {
        self.parent_allow = parent_allow;
        self
    }

    /// 绑定角色定义与 skill 目录（从 [`SubagentSetup`] 转递）；未注入时只能派发 `general` / `explore`。
    pub fn with_roles(mut self, roles: Arc<Vec<RoleDef>>, catalogue: Catalogue) -> Self {
        self.roles = roles;
        self.catalogue = catalogue;
        self
    }

    /// 绑定会话槽（从 [`SubagentSetup`] 转递）：结果投递与句柄的会话归属都读它（派发时快照）。
    pub fn with_session(mut self, session: ys_tool::SessionSlot) -> Self {
        self.session = session;
        self
    }

    /// 绑定句柄注册表（从 [`SubagentSetup`] 转递）；不放进 [`new`](Self::new) 是为了不改其签名。
    pub fn with_handles(mut self, handles: Arc<SubagentHandles>) -> Self {
        self.handles = handles;
        self
    }

    /// 绑定回合号（从 [`SubagentSetup`] 转递）；不放进 [`new`](Self::new) 是为了不改其签名。
    pub fn with_turn(mut self, turn: Arc<AtomicU32>) -> Self {
        self.turn = turn;
        self
    }

    /// 绑定装配期那份执行器（子表与父表同源；不每派发重建沙箱）。
    pub fn with_exec(mut self, exec: ys_tools_basic::Exec) -> Self {
        self.exec = exec;
        self
    }
}

/// 装配期冻结的派发输入（子 agent 的固定前缀与子预算）；缓存相干性要求它们不含任何时间 / 会话相关量。
pub struct SubagentSetup {
    child_prompt: String,
    /// 探索模式的系统提示；`shared` 未显式给出时回退到 `child_prompt`。
    explore_prompt: String,
    child_limits: RunLimits,
    child_budget: Duration,
    workspace: PathBuf,
    web: WebConfig,
    dir: Arc<SubagentsDir>,
    /// 按「模型名 + 构建时档位」缓存实例（跨派发复用连接池 + TLS）。
    model_cache: SubagentModelCache,
    /// 后台结果的**跨回合**投递表：`/resume` 会重建本结构，但后台在跑的子 agent 不随之重建，故两边必须是**同一份**。
    results: Arc<PendingResults>,
    /// 进程级的「仍在跑」计数：同 `results` 的理由共享所有权，供诊断与 UI 读数，不参与回合推进。
    live: Arc<LiveSubagents>,
    /// 当前回合号 —— 句柄 `sa{turn}.{n}` 的回合段；写入方在回合开头，读方是每回合新建的 [`AppSubagentRunner`]。
    turn: Arc<AtomicU32>,
    /// handle → 在跑的子 agent 的注册项：与 `results` / `live` 同理由跨重建共享，以汇入**同一份**表。
    handles: Arc<SubagentHandles>,
    /// 当前会话槽：结果只投给同会话（`/new` / `/resume` 后读新值）。
    session: ys_tool::SessionSlot,
    /// 扫描得到的自定义角色（派发期按名查同一份定义）；空 ⇒ 只能派发内置两条。
    roles: Arc<Vec<RoleDef>>,
    /// skill 目录（自定义角色子面提示的固定段）。
    catalogue: Catalogue,
    /// 装配期探测**一次**的执行器（子表复用同一份 ⇒ 不每次派发重建沙箱；策略来源与父表同源）。
    exec: ys_tools_basic::Exec,
    /// `read` 结果字节预算（`[runtime].result_budget_bytes`）；父子两表必须同值。
    result_budget: usize,
    /// 父角色的允许集：`Some` ⇒ 派出的子表也要收窄到它（父只读时子不得可写）。
    parent_allow: Option<Vec<String>>,
}

impl SubagentSetup {
    /// 产物目录**由装配方显式给出**（不在构造期隐式读 env / `HOME`），且以 `Arc` 跨重建共享；注意 `child_limits` 里的 `stream_interrupt_retries` 由调用方给，本入口**不**覆写。
    #[allow(clippy::too_many_arguments)]
    pub fn shared(
        child_prompt: String,
        child_limits: RunLimits,
        child_budget: Duration,
        workspace: PathBuf,
        web: WebConfig,
        dir: Arc<SubagentsDir>,
        results: Arc<PendingResults>,
        live: Arc<LiveSubagents>,
    ) -> Self {
        Self {
            explore_prompt: child_prompt.clone(),
            child_prompt,
            child_limits,
            child_budget,
            workspace,
            web,
            dir,
            model_cache: Arc::new(Mutex::new(HashMap::new())),
            results,
            live,
            turn: Arc::new(AtomicU32::new(0)),
            handles: Arc::new(SubagentHandles::default()),
            session: ys_tool::SessionSlot::new(""),
            roles: Arc::new(Vec::new()),
            catalogue: empty_catalogue(),
            exec: ys_tools_basic::Exec::unsandboxed(),
            result_budget: ys_tool::READ_RESULT_BUDGET_BYTES,
            parent_allow: None,
        }
    }

    /// 注入 `read` 结果字节预算（父子两表同值，否则同一 `read` 两处行为不一致）。
    pub fn with_result_budget(mut self, result_budget: usize) -> Self {
        self.result_budget = result_budget;
        self
    }

    /// 绑定父角色的允许集：`make_runner` 转递给派发器（`plan` 只读时子 agent 也不得可写）。
    pub fn with_parent_allow(mut self, parent_allow: Option<Vec<String>>) -> Self {
        self.parent_allow = parent_allow;
        self
    }

    /// 绑定角色定义与 skill 目录：`build_role` 注入（自定义角色子面提示 / 派发期 `plan_for` 都读它）。
    pub fn with_roles(mut self, roles: Arc<Vec<RoleDef>>, catalogue: Catalogue) -> Self {
        self.roles = roles;
        self.catalogue = catalogue;
        self
    }

    /// 句柄 `sa{turn}.{n}` 的回合段由此读出：指向**当前**回合（`make_runner` 转递同一个 `Arc`）。
    pub fn set_turn(&self, turn: u32) {
        self.turn.store(turn, Ordering::Relaxed);
    }

    /// 绑定回合号（写入方在回合开头写一次；本结构只持有 `Arc`，不写）。
    #[allow(dead_code)] // 装配点在 app 层，本 crate 内目前只有测试调用它
    pub fn with_turn(mut self, turn: Arc<AtomicU32>) -> Self {
        self.turn = turn;
        self
    }

    /// 绑定句柄注册表；未注入时每个 setup 自带一份空表（`send` 一律 fail-closed）。
    pub fn with_handles(mut self, handles: Arc<SubagentHandles>) -> Self {
        self.handles = handles;
        self
    }

    /// 绑定会话槽（生产路径必须注入：不注入则所有会话共享空 id ⇒ 隔离形同虚设）。
    pub fn with_session(mut self, session: ys_tool::SessionSlot) -> Self {
        self.session = session;
        self
    }

    /// 显式给出探索模式的系统提示；未设置时探索模式退化为通用提示。
    pub fn with_explore_prompt(mut self, explore_prompt: String) -> Self {
        self.explore_prompt = explore_prompt;
        self
    }

    /// 绑定装配期那份执行器（`build_role` 注入）：子表与父表同源，且不每派发重建沙箱。
    pub fn with_exec(mut self, exec: ys_tools_basic::Exec) -> Self {
        self.exec = exec;
        self
    }

    /// 绑定**本回合**的结果落点（守卫 drop 时解绑）；调用方必须让守卫活到回合结束，中途解绑只会平白晚一回合送达。
    pub fn bind_results(&self, sink: Arc<QueueBoundarySource>) -> PendingResultsBinding {
        self.results.bind(sink, self.session.get())
    }

    /// 取走**本会话上一回合遗留**的完成结果：**不在这里 push**，落点由调用方持有（与 `bash_bg` 的补投同形）。
    pub fn take_pending_results(&self) -> Vec<(String, Message)> {
        self.results.take_pending(&self.session.get())
    }

    /// 本会话是否有未投出的结果（唤醒后的复核口；别的会话的结果不算）。
    pub fn has_pending_results(&self) -> bool {
        self.results.has_pending(&self.session.get())
    }

    /// 本会话是否仍在等待 `subagent_await` 的句柄全部收场。
    pub fn is_parked(&self) -> bool {
        self.results.is_parked(&self.session.get())
    }

    /// 清掉本会话的等待状态（取消 / 用户新发言 / 会话切换时调用）。
    pub fn clear_park(&self) {
        self.results.clear_park(&self.session.get());
    }

    /// 等待本会话的等待集合释放（headless 追问循环用）。
    pub async fn wait_release(&self) {
        self.results.wait_release(&self.session.get()).await;
    }

    /// 造一份 runner（每回合一次 ⇒ 派发计数器天然 per-turn）。
    pub fn make_runner<'a>(
        &self,
        config: Option<&'a crate::config::Config>,
        parent_model: Option<Arc<dyn Model>>,
        totals: Arc<UsageTotals>,
        parent_boundary: Option<Arc<dyn BoundarySource>>,
    ) -> AppSubagentRunner<'a> {
        AppSubagentRunner::new(
            parent_model,
            config,
            self.model_cache.clone(),
            self.child_prompt.clone(),
            self.explore_prompt.clone(),
            self.child_limits.clone(),
            self.child_budget,
            self.workspace.clone(),
            self.web.clone(),
            self.dir.clone(),
            totals,
            parent_boundary,
            self.results.clone(),
            self.live.clone(),
        )
        .with_turn(self.turn.clone())
        .with_handles(self.handles.clone())
        .with_session(self.session.clone())
        .with_roles(self.roles.clone(), self.catalogue.clone())
        .with_result_budget(self.result_budget)
        .with_parent_allow(self.parent_allow.clone())
        .with_exec(self.exec.clone())
    }

    /// 结果投递表（供 app 循环在**回合之间**等它落地）。
    pub fn pending_results(&self) -> &Arc<PendingResults> {
        &self.results
    }

    /// 测试用：父允许集（钉住 `plan` 只读确实传到了派发器）。
    #[cfg(test)]
    pub fn parent_allow_for_test(&self) -> Option<Vec<String>> {
        self.parent_allow.clone()
    }

    /// 在跑的子 agent 与主题的当下快照：生死判据（`Weak` 能否 upgrade）只能在取快照那一刻成立。
    pub fn live_labels(&self) -> Vec<(String, Arc<str>)> {
        self.handles.live_labels()
    }
}

impl SubagentRunner for AppSubagentRunner<'_> {
    /// **后台派发**：父回合不等子 agent，结果作为 `Boundary::Deferred` 在完成时推进父边界源（本回合已结束则留 [`PendingResults`]，下回合开头补投），模型无需 poll。
    fn spawn(
        &self,
        prompt: &str,
        label: &str,
        model: Option<&str>,
        mode: SubagentMode,
        _boundary: Option<&dyn BoundarySource>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        let prompt = prompt.to_string();
        let label = label.to_string();
        let model = model.map(str::to_string);
        Box::pin(async move {
            self.spawn_async(&prompt, &label, model.as_deref(), mode)
                .await
        })
    }

    /// 向**仍在跑**的后台子 agent 投递一条消息（子在下一个轮边界看到）；投不出去一律 `Err`，不静默吞。
    fn send(&self, handle: &str, message: &str) -> Result<(), String> {
        self.handles.send(handle, message)
    }

    fn live(&self) -> Vec<(String, String)> {
        self.handles
            .live_labels()
            .into_iter()
            .map(|(handle, label)| (handle, label.to_string()))
            .collect()
    }

    fn session_id(&self) -> String {
        self.session.get()
    }
}

impl AppSubagentRunner<'_> {
    async fn spawn_async(
        &self,
        prompt: &str,
        label: &str,
        model: Option<&str>,
        mode: SubagentMode,
    ) -> Result<String, String> {
        let def = self.plan_for(&mode)?;
        let role_model = def.as_ref().and_then(|d| d.model.as_deref());
        // 两个真值只留一个：工具参数与角色定义同时给且不同 ⇒ fail-closed。
        if let (Some(given), Some(role)) = (model, role_model)
            && given != role
        {
            return Err(format!(
                "模型冲突：`.yushan/agents/{}/AGENT.md` 写了 `model: {role}`，工具参数又给了 `{given}` —— 二者只能留一个",
                def.as_ref().map(|d| d.name.as_str()).unwrap_or_default()
            ));
        }
        let effective_model = model.or(role_model);
        let effort = def.as_ref().and_then(|d| d.effort.as_deref());
        let resolved = self.resolve_model(effective_model, effort)?;
        self.take_dispatch_slot()?;
        let child_limits = self.child_limits_for(effective_model, mode.clone());
        let results = self.results.clone();
        // 会话归属在**派发时**快照：子 agent 收尾前用户可能已经 `/new` / `/resume`，那时槽里已是新会话。
        let session = self.session.get();

        // 句柄 = `sa{turn}.{n}`：回合段 + 回合内序号 ⇒ 全局唯一，`subagent_send` 按它寻址。
        let handle = subagent_handle(
            self.turn.load(Ordering::Relaxed),
            self.dispatched.load(Ordering::Relaxed),
        );
        // 子自己那份边界源必须在这里、在 `tokio::spawn` 之前建并登记，否则拿句柄到 `execute` 之间父的 `subagent_send` 会落空。
        let own = Arc::new(QueueBoundarySource::new());
        // 先 await 并发名额再登记句柄：排队期间句柄尚不可见，取消等待也不留悬空登记。
        let guard = self.live.enter().await;
        self.handles
            .register(handle.clone(), own.clone(), Arc::from(label));
        let task = self.child_task(resolved, child_limits, guard, mode, own);
        let prompt = prompt.to_string();
        let handle_for_task = handle.clone();

        tokio::spawn(async move {
            let outcome = task.execute(prompt).await;
            // 角色用 `Harness` ⇒ 落盘与 `/resume` 回放都认得出「这不是用户说的话」（回放时已无事件流，只能靠角色）。
            results.deliver(&session, handle_for_task, outcome_message(&outcome));
        });
        Ok(handle)
    }
}

/// 当前在跑的子 agent 清单：模型在**派发前**据此判断是否真的需要新开一个。
pub struct SubagentListTool;

impl SubagentListTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SubagentListTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for SubagentListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "subagent_list",
            crate::prompt::SUBAGENT_LIST_DESCRIPTION,
            serde_json::json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        )
    }

    /// 只读快照（不动注册表、不跑子 agent）⇒ 与其它只读工具一样可并发。
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn call(&self, _input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let runner = ctx
            .subagent
            .ok_or_else(|| ToolError::Execution("本回合未挂载 subagent 能力".into()))?;
        Ok(ToolResult::text(roster_body(runner), false))
    }
}

/// 清单正文：`subagent_list` 的返回值，也是派发前该看的东西。
fn roster_body(runner: &dyn SubagentRunner) -> String {
    let live = runner.live();
    if live.is_empty() {
        return "当前没有在跑的子 agent。".to_string();
    }
    let rows: String = live
        .iter()
        .map(|(handle, label)| format!("\n- {handle}: {label}"))
        .collect();
    format!(
        "{} 个子 agent 仍在运行。若其中一个已经覆盖了你的任务，用 `subagent_send` \
         改派它，而不是再派一个重复的：{rows}",
        live.len()
    )
}

/// 句柄格式化：`sa{turn}.{n}`——形状只此一处定义。
fn subagent_handle(turn: u32, n: u32) -> String {
    format!("sa{turn}.{n}")
}

/// 把一次派发的结果包成投递用的 `Message`，角色恒 [`Role::Harness`]（用户没说过这条）。
fn outcome_message(out: &SubagentOutcome) -> Message {
    Message {
        role: Role::Harness,
        content: vec![ContentBlock::Text {
            text: render_outcome_text(out),
        }],
    }
}

/// 把结果渲染成纯文本：诊断前缀 → 摘要 → 转录指针，顺序即契约（读它的是模型）。
fn render_outcome_text(out: &SubagentOutcome) -> String {
    let mut content = String::new();
    if let Some(d) = &out.diagnostic {
        content.push_str(d);
    }
    if !out.summary.is_empty() {
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(&out.summary);
    }
    if let Some(a) = &out.artifact {
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(&format!("[完整转录：{a}]"));
    }
    content
}

impl AppSubagentRunner<'_> {
    /// 把 `SubagentMode` 解成角色定义：`General` / `Explore` ⇒ `None`（今天的路径）；未知角色 ⇒ `Err`（父回合不失败）。
    fn plan_for(&self, mode: &SubagentMode) -> Result<Option<RoleDef>, String> {
        match mode {
            SubagentMode::General | SubagentMode::Explore => Ok(None),
            SubagentMode::Custom(name) => {
                crate::roles::find(&self.roles, name).map(|def| Some(def.clone()))
            }
        }
    }

    /// 按名解析模型（`None` ⇒ 父模型）；fail-closed 纪律只有这一处。
    fn resolve_model(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<Arc<dyn Model>, String> {
        let owned: Option<Arc<dyn Model>> = match model {
            None => None,
            Some(spec) => {
                let cfg = self.config.ok_or_else(|| {
                    format!(
                        "按名指定模型 `{spec}` 无法构造（未接入配置）—— fail-closed，不静默回退到父模型"
                    )
                })?;
                // 跨 provider：`provider/model` 限定名或已登录 provider 目录反查（歧义 / 未登录 ⇒ Err）。
                let (owner, bare) = cfg.resolve_model_ref(spec)?;
                // 键含归属 provider 与构建时档位：`/effort` 只重建主模型，只按名缓存会让同名派发命中旧档位实例；
                // 同名 id 跨 provider 是不同端点，也必须分开缓存。
                let key = (
                    owner.clone(),
                    bare.clone(),
                    effort
                        .map(str::to_owned)
                        .or_else(|| cfg.effective_reasoning_effort()),
                );
                if let Some(hit) = self.model_cache.lock().unwrap().get(&key).cloned() {
                    Some(hit)
                } else {
                    let built = cfg.build_model_for_resolved(owner.as_deref(), &bare, effort)?;
                    let arc: Arc<dyn Model> = Arc::from(built);
                    self.model_cache.lock().unwrap().insert(key, arc.clone());
                    Some(arc)
                }
            }
        };
        match owned {
            Some(m) => Ok(m),
            None => self
                .parent_model
                .clone()
                .ok_or_else(|| "无可用模型（未登录 / 未配置）".to_string()),
        }
    }

    /// 占用一个**本回合**派发额度。
    fn take_dispatch_slot(&self) -> Result<(), String> {
        let n = self.dispatched.fetch_add(1, Ordering::Relaxed);
        if n >= self.max_dispatches {
            return Err(format!(
                "本回合派发次数已达上限（{}），拒绝继续派发（防成本爆炸）",
                self.max_dispatches
            ));
        }
        Ok(())
    }

    /// 子换 model ⇒ 窗口按**子模型 + 归属 provider** 取（继承父窗口是静默错），且必须走 `effective_context_window_in_for` 以继承父级封顶；`explore` 另把轮数压到 [`EXPLORE_MAX_ROUNDS`]。
    fn child_limits_for(&self, model: Option<&str>, mode: SubagentMode) -> RunLimits {
        let mut limits = self.child_limits.clone();
        if let (Some(cfg), Some(spec)) = (self.config, model) {
            // 解析失败时 `resolve_model` 已先报错（调用顺序）；此处千沿用当前 provider 口径。
            let (owner, bare) = cfg
                .resolve_model_ref(spec)
                .unwrap_or((None, spec.to_string()));
            limits.context_window = cfg.effective_context_window_in_for(&bare, owner.as_deref());
        }
        if mode == SubagentMode::Explore {
            limits.max_rounds = limits.max_rounds.min(EXPLORE_MAX_ROUNDS);
            // 父值更紧时听父的；`0` = 关闭，保持关闭。
            limits.soft_round_advice_at = limits
                .soft_round_advice_at
                .min(EXPLORE_SOFT_ROUND_ADVICE_AT);
            limits.wall_clock = Some(EXPLORE_WALL_CLOCK);
            limits.final_report_grace = EXPLORE_FINAL_REPORT_GRACE;
            limits.final_report_prompt = Some(EXPLORE_FINAL_REPORT_PROMPT.to_string());
        }
        limits
    }

    fn child_task(
        &self,
        model: Arc<dyn Model>,
        child_limits: RunLimits,
        guard: LiveGuard,
        mode: SubagentMode,
        own: Arc<QueueBoundarySource>,
    ) -> ChildTask {
        let def = self.plan_for(&mode).ok().flatten();
        let child_budget = match mode {
            SubagentMode::Explore => self.child_budget.min(EXPLORE_WALL_CLOCK),
            SubagentMode::General | SubagentMode::Custom(_) => self.child_budget,
        };
        ChildTask {
            model,
            child_prompt: self.child_prompt.clone(),
            explore_prompt: self.explore_prompt.clone(),
            mode,
            def,
            catalogue: self.catalogue.clone(),
            child_limits,
            child_budget,
            workspace: self.workspace.clone(),
            web: self.web.clone(),
            dir: self.dir.clone(),
            totals: self.totals.clone(),
            parent_boundary: self.parent_boundary.clone(),
            own,
            _live: guard,
            exec: self.exec.clone(),
            result_budget: self.result_budget,
            parent_allow: self.parent_allow.clone(),
        }
    }
}

/// 一次子 agent 执行的**全部 owned 输入**：`AppSubagentRunner` 持有 `config` 的**借用**，不能跨任务存活。
struct ChildTask {
    model: Arc<dyn Model>,
    child_prompt: String,
    explore_prompt: String,
    /// 本次派发的用途：决定工具集与系统提示。
    mode: SubagentMode,
    /// 自定义角色定义（`Custom` 且已知名）；`None` ⇒ 走内置两套提示 / 表。
    def: Option<RoleDef>,
    /// skill 目录（自定义角色子面提示的固定段）。
    catalogue: Catalogue,
    child_limits: RunLimits,
    child_budget: Duration,
    workspace: PathBuf,
    web: WebConfig,
    dir: Arc<SubagentsDir>,
    totals: Arc<UsageTotals>,
    parent_boundary: Option<Arc<dyn BoundarySource>>,
    /// 子自己那份边界源：**由 spawn 侧建并登记**（`subagent_send` 投递到它），这里只持有。
    own: Arc<QueueBoundarySource>,
    /// 本子 agent 的「在跑」额度：字段名带下划线因为**只持有不读取**，靠 `Drop` 在每个退出路径归还。
    _live: LiveGuard,
    /// 装配期探测一次的执行器：子表用它建表，不重新 `Exec::detect`（M8）。
    exec: ys_tools_basic::Exec,
    /// `read` 结果字节预算（父子两表同值）。
    result_budget: usize,
    /// 父角色的允许集：`Some` ⇒ 子表不得超出它（父只读时子也必须只读，否则 `write`/`edit` 直走 `tokio::fs` 逃过沙箱）。
    parent_allow: Option<Vec<String>>,
}

/// 子 agent 的工具表：允许集只作用于基础 11 元，追加段永不参与。
fn child_tools(
    mode: &SubagentMode,
    def: Option<&RoleDef>,
    parent_allow: Option<&[String]>,
    workspace: &Path,
    web: WebConfig,
    exec: &ys_tools_basic::Exec,
    result_budget: usize,
) -> Vec<Box<dyn Tool>> {
    let own: Option<&[String]> = match mode {
        SubagentMode::Custom(_) => def.and_then(|d| d.tools.as_deref()),
        SubagentMode::Explore | SubagentMode::General => None,
    };
    let allow: Option<Vec<String>> = match (own, parent_allow) {
        (Some(own), Some(parent)) => Some(
            own.iter()
                .filter(|n| parent.contains(n))
                .cloned()
                .collect(),
        ),
        (Some(own), None) => Some(own.to_vec()),
        (None, Some(parent)) => Some(parent.to_vec()),
        (None, None) => None,
    };
    let tools = crate::toolset::build_tools_using_exec(
        workspace,
        web,
        exec,
        allow.as_deref(),
        result_budget,
    );
    match mode {
        SubagentMode::Explore => tools
            .into_iter()
            .filter(|tool| !matches!(tool.spec().name.as_str(), "write" | "edit"))
            .collect(),
        SubagentMode::General | SubagentMode::Custom(_) => tools,
    }
}

impl ChildTask {
    /// 跑完一个子 agent：**不返回 `Err`** —— 「跑完但没跑好」走 `stop_reason` + `diagnostic`，连「建不起来」也折成 `Cancelled`。
    async fn execute(self, prompt: String) -> SubagentOutcome {
        let started = Instant::now();
        let parent_cancelled_probe = self.parent_boundary.clone();
        let tools = child_tools(
            &self.mode,
            self.def.as_ref(),
            self.parent_allow.as_deref(),
            &self.workspace,
            self.web.clone(),
            &self.exec,
            self.result_budget,
        );
        let system_prompt = match &self.mode {
            SubagentMode::General => self.child_prompt.clone(),
            SubagentMode::Explore => self.explore_prompt.clone(),
            SubagentMode::Custom(_) => self.custom_child_prompt(&tools),
        };
        let mut child = match AgentBuilder::new()
            .tools(tools)
            .limits(self.child_limits.clone())
            .working_dir(self.workspace.clone(), self.workspace.clone())
            .system_prompt(system_prompt)
            .build()
        {
            Ok(child) => child,
            Err(e) => return self.build_failed_outcome(&e),
        };

        let child_boundary = ChildBoundary::new_with_own(self.parent_boundary.clone(), self.own);
        // 先取出 `Arc` 副本 —— `child_boundary` 本身要 move 进 `Arc`（供 `AgentPorts` 持有）。
        let child_own = child_boundary.own();
        // watchdog 到点向**子自己的**边界源 push(Abort)，子在轮边界优雅收尾；必须 `AbortOnDropHandle`，否则外闸 drop 子 future 时会孤儿化。
        let handle = {
            let own = child_own.clone();
            let budget = self.child_budget;
            tokio::spawn(async move {
                tokio::time::sleep(budget).await;
                own.push(Boundary::Abort);
            })
        };
        let _watchdog_guard = tokio_util::task::AbortOnDropHandle::new(handle);

        let mut session = MemorySession::new();
        // 产物序号先分配：journal 与最终 `.md` 共用同一份（崩溃残留可配对），实际号码以 `sink.seq()` 为准。
        let seq = next_seq();
        let mut sink = JournalingSink::new(&self.dir, seq);
        let result = child
            .run_turn(
                AgentInput::text(format!("{prompt}{CHILD_TASK_SUFFIX}")),
                AgentPorts::new(
                    Some(&*self.model),
                    &mut session,
                    &mut sink,
                    Some(Arc::new(child_boundary)),
                ),
            )
            .await;
        let elapsed_ms = trusted_elapsed_ms(started);
        let raw_tool_results = collect_raw_tool_results(sink.events());
        // journal 与 `.md` 共用 sink 最终采用的序号（§见 `JournalingSink::new`）。
        let seq = sink.seq();
        // journal 可能从未落过盘（打开失败降级 / 零事件），故诊断前另取一份「有字节」快照。
        let journal_path = self.dir.journal_path(seq);
        let journal_has_bytes = sink.has_journal_bytes();

        let finish = ChildFinish {
            session: &session,
            raw_tool_results: &raw_tool_results,
            events: sink.events(),
            elapsed_ms,
            seq,
            journal_path: &journal_path,
            journal_has_bytes,
            dir: &self.dir,
        };

        match result {
            Ok(run) => {
                self.totals.add_run(&run);
                let summary =
                    ensure_files_section(&transcript_summary(&session, run.final_message.as_ref()));
                let stop_reason = run.stop_reason;
                let cause = cancel_cause(
                    &stop_reason,
                    is_parent_cancelled(parent_cancelled_probe.as_deref()),
                    child_own.is_aborted(),
                );
                finish.finish(stop_reason, cause, summary, run.usage, Vec::new())
            }
            Err(e) => {
                // 这里用 `Failed` 而非 `Cancelled`：provider 错误 / 流中断是**故障**，不是用户取消，归成取消会让诊断行自相矛盾。
                let stop_reason = StopReason::Failed;
                // 不是取消 ⇒ 不该有取消归因（`cancel_cause` 已按此语义实现）。
                let cause = None;
                finish.finish(
                    stop_reason,
                    cause,
                    String::new(),
                    Usage::default(),
                    vec![format!("error={e}")],
                )
            }
        }
    }

    /// Custom 角色子提示：带 `<role>` 尾段，且永不渲染 `<available_agents>`。
    fn custom_child_prompt(&self, tools: &[Box<dyn Tool>]) -> String {
        let def = self
            .def
            .as_ref()
            .expect("Custom 模式已由 plan_for 解析出角色定义");
        let specs: Vec<_> = tools.iter().map(|t| t.spec()).collect();
        let tools_names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
        build_system_prompt_with_tail(
            &self.workspace,
            &specs,
            &self.catalogue,
            Some(&RoleTail {
                name: &def.name,
                source: &def.path,
                tools: &tools_names,
                body: &def.prompt,
                // 子表无 `subagent_async` ⇒ 永不渲染 `<available_agents>`。
                agents: None,
            }),
            None,
        )
    }

    /// 建不起来：留一份最小转录 + 诊断。同样是**故障**，不是取消。
    fn build_failed_outcome(&self, error: &ys_runtime::BuildError) -> SubagentOutcome {
        let stop_reason = StopReason::Failed;
        let cause = None;
        let details = vec![format!("子 agent 组装失败: {error}")];
        let diagnostic = run_diagnostic(&stop_reason, cause, 0, &details);
        let artifact = self
            .dir
            .write_transcript(
                &format!(
                    "# 子 agent 未启动\n\n{}\n",
                    diagnostic.as_deref().unwrap_or("(无诊断)")
                ),
                next_seq(),
            )
            .ok();
        SubagentOutcome {
            summary: String::new(),
            artifact: artifact.map(|p| p.display().to_string()),
            stop_reason,
            diagnostic,
            usage: Usage::default(),
        }
    }
}
/// 子 agent 收尾现场：转录正文与诊断都从它派生（两个终局分支共用同一套收尾）。
struct ChildFinish<'a> {
    session: &'a MemorySession,
    raw_tool_results: &'a HashMap<ToolCallId, String>,
    events: &'a [AgentEvent],
    elapsed_ms: u64,
    seq: u64,
    journal_path: &'a Path,
    journal_has_bytes: bool,
    dir: &'a SubagentsDir,
}

impl ChildFinish<'_> {
    /// 写转录 + 组装结局；转录写失败时把原因并入诊断，不改变 `stop_reason`。
    fn finish(
        self,
        stop_reason: StopReason,
        cause: Option<CancelCause>,
        summary: String,
        usage: Usage,
        mut details: Vec<String>,
    ) -> SubagentOutcome {
        let body = transcript_body(
            self.session,
            self.raw_tool_results,
            self.events,
            &stop_reason,
            cause,
            self.elapsed_ms,
            run_diagnostic(&stop_reason, cause, self.elapsed_ms, &details).as_deref(),
        );
        let artifact = match self.dir.finish_transcript(&body, self.seq) {
            Ok(path) => Some(path),
            Err(error) => {
                details.push(format!("转录写入失败：{error}"));
                push_journal_location(&mut details, self.journal_path, self.journal_has_bytes);
                None
            }
        };
        let diagnostic = run_diagnostic(&stop_reason, cause, self.elapsed_ms, &details);
        SubagentOutcome {
            summary,
            artifact: artifact.map(|p| p.display().to_string()),
            stop_reason,
            diagnostic,
            usage,
        }
    }
}

/// 转录写失败时的一条诊断细节：journal 真有字节才给路径，否则如实说不可用（否则让人去找不存在的现场）。
fn push_journal_location(details: &mut Vec<String>, journal_path: &Path, has_bytes: bool) {
    if has_bytes {
        details.push(format!("journal 位于 {}", journal_path.display()));
    } else {
        details.push("journal 不可用".to_string());
    }
}

fn trusted_elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn is_parent_cancelled(boundary: Option<&dyn BoundarySource>) -> bool {
    boundary.is_some_and(|source| source.is_aborted())
}

/// 只有 `Cancelled` 有 `cause`；父取消优先于子预算，无法归因时为 `Unknown`。
fn cancel_cause(
    stop_reason: &StopReason,
    parent_cancelled: bool,
    child_cancelled: bool,
) -> Option<CancelCause> {
    if !matches!(stop_reason, StopReason::Cancelled) {
        return None;
    }
    Some(if parent_cancelled {
        CancelCause::ParentTurnCancelled
    } else if child_cancelled {
        CancelCause::ChildBudget
    } else {
        CancelCause::Unknown
    })
}

fn stop_reason_label(stop_reason: &StopReason) -> &'static str {
    match stop_reason {
        StopReason::Completed => "completed",
        StopReason::MaxRounds => "max-rounds",
        StopReason::Cancelled => "cancelled",
        StopReason::Truncated => "truncated",
        StopReason::NoOutput => "no-output",
        StopReason::Failed => "failed",
        _ => "unknown",
    }
}

fn run_diagnostic(
    stop_reason: &StopReason,
    cause: Option<CancelCause>,
    elapsed_ms: u64,
    details: &[String],
) -> Option<String> {
    if matches!(stop_reason, StopReason::Completed) && details.is_empty() {
        return None;
    }

    let mut payload = format!(
        "stop_reason={} elapsed_ms={elapsed_ms}",
        stop_reason_label(stop_reason)
    );
    if let Some(cause) = cause {
        payload.push_str(&format!(" cause={}", cause.as_str()));
    }
    for detail in details {
        payload.push(' ');
        payload.push_str(detail);
    }
    Some(render_diagnostic(&payload))
}

/// 清洗控制字符并保证最终整条诊断不超过 [`MAX_DIAGNOSTIC_BYTES`]。
fn render_diagnostic(payload: &str) -> String {
    let sanitized: String = payload
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let full = format!("{DIAGNOSTIC_PREFIX}{sanitized}]");
    if full.len() <= MAX_DIAGNOSTIC_BYTES {
        return full;
    }

    const ELLIPSIS: &str = "...";
    let budget = MAX_DIAGNOSTIC_BYTES - DIAGNOSTIC_PREFIX.len() - ELLIPSIS.len();
    let mut end = budget;
    while end > 0 && !sanitized.is_char_boundary(end) {
        end -= 1;
    }
    format!("{DIAGNOSTIC_PREFIX}{}{ELLIPSIS}", &sanitized[..end])
}

fn collect_raw_tool_results(events: &[AgentEvent]) -> HashMap<ToolCallId, String> {
    let mut results = HashMap::new();
    for event in events {
        if let AgentEvent::ToolResult { id, result } = event {
            results.insert(id.clone(), result.content.clone());
        }
    }
    results
}

/// 追加在子 agent 任务正文之后的一行要求：**放 messages 不放 system** —— 放 system 就是每轮前缀变动（破缓存）。
const CHILD_TASK_SUFFIX: &str = "\n\n完成时请在回复末尾加一节 `## 文件`，\
     列出你新建或修改的文件（没改任何文件就写 `(none)`）。";

/// `explore` 到点时的收卷提示：**必须自包含**（模型此刻已被探索带偏，不能假设它还记得系统提示的格式），且不要求再做任何检索。
const EXPLORE_FINAL_REPORT_PROMPT: &str = "探索预算已用完。";

/// 保证摘要尾部有一段**固定形状**的产物节（ADR-0022 决策 16）：把「这一段在不在」从子的自觉变成 runner 的保证，只保证格式不保证内容。
fn ensure_files_section(summary: &str) -> String {
    if summary.contains("## 文件") {
        return summary.to_string();
    }
    format!("{summary}\n\n## 文件\n(none)")
}

/// 从子会话取一段给父看的摘要（**硬截断**），回退顺序：`final_message` → 最后一条带正文的 assistant → 工具结果；第 2 条**必须按角色过滤**（工具结果与 `Steer` 都是 `Role::User`）。
fn transcript_summary(session: &MemorySession, final_message: Option<&ys_core::Message>) -> String {
    let text = final_message
        .map(text_of)
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            session.messages().iter().rev().find_map(|m| {
                if m.role != Role::Assistant {
                    return None;
                }
                let t = text_of(m);
                (!t.trim().is_empty()).then_some(t)
            })
        })
        .or_else(|| {
            session.messages().iter().rev().find_map(|m| {
                let t = tool_text_of(m);
                (!t.trim().is_empty()).then_some(t)
            })
        })
        .unwrap_or_default();
    truncate_bytes(&text, MAX_SUMMARY_BYTES)
}

/// 把一条消息里的工具结果拼成文本（非工具结果的消息返回空串）：探索的成果主要在 `ToolResult` 里，[`text_of`] 只认 `Text`。
fn tool_text_of(m: &ys_core::Message) -> String {
    m.content
        .iter()
        .filter_map(|b| match b {
            ys_core::ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 把一条消息里的文本拼成文本：图片**不重传给父 agent**，只给可识别的引用（路径 + 档位）。
fn text_of(m: &ys_core::Message) -> String {
    m.content
        .iter()
        .filter_map(|b| match b {
            ys_core::ContentBlock::Text { text } => Some(text.clone()),
            ys_core::ContentBlock::Image { path, detail } => Some(image_ref(path, *detail)),
            _ => None,
        })
        .collect::<Vec<String>>()
        .join("\n")
}

/// 图片块的引用形态：`[image: /path (high)]`；路径超长时保留文件名。
fn image_ref(path: &str, detail: Option<ys_core::ImageDetail>) -> String {
    const MAX_CHARS: usize = 120;
    let len = path.chars().count();
    let path = if len <= MAX_CHARS {
        path.to_string()
    } else {
        let tail: String = path.chars().skip(len - (MAX_CHARS - 1)).collect();
        format!("…{tail}")
    };
    match detail {
        Some(detail) => format!("[image: {path} ({})]", image_detail_label(detail)),
        None => format!("[image: {path}]"),
    }
}

/// 档位文本形态：小写，与 `ImageDetail` 的 serde 形态一致。
fn image_detail_label(detail: ys_core::ImageDetail) -> &'static str {
    use ys_core::ImageDetail;
    match detail {
        ImageDetail::Low => "low",
        ImageDetail::High => "high",
        ImageDetail::Original => "original",
        ImageDetail::Auto => "auto",
    }
}

fn transcript_body(
    session: &MemorySession,
    raw_tool_results: &HashMap<ToolCallId, String>,
    events: &[AgentEvent],
    stop_reason: &StopReason,
    cause: Option<CancelCause>,
    elapsed_ms: u64,
    diagnostic: Option<&str>,
) -> String {
    let mut out = String::new();
    for m in session.messages() {
        out.push_str(&format!("## {:?}\n", m.role));
        for block in &m.content {
            match block {
                ContentBlock::Text { text } => {
                    out.push_str(text);
                    out.push('\n');
                }
                ContentBlock::ToolUse {
                    id,
                    name,
                    arguments,
                } => {
                    out.push_str(&format!("[tool_use id={} name={name}]\n", id.0));
                    out.push_str(
                        &serde_json::to_string_pretty(arguments)
                            .unwrap_or_else(|_| arguments.to_string()),
                    );
                    out.push('\n');
                }
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } => {
                    let content = raw_tool_results
                        .get(tool_call_id)
                        .map(String::as_str)
                        .unwrap_or(content);
                    out.push_str(&format!(
                        "[tool_result id={} is_error={is_error}]\n{content}\n",
                        tool_call_id.0
                    ));
                }
                ContentBlock::Image { path, detail } => {
                    out.push_str(&format!("{}\n", image_ref(path, *detail)));
                }
                _ => out.push_str("[未知内容块]\n"),
            }
        }
        out.push('\n');
    }
    write_advice_section(&mut out, events);
    out.push_str("## 运行\n");
    out.push_str(&format!("stop_reason={}\n", stop_reason_label(stop_reason)));
    if let Some(cause) = cause {
        out.push_str(&format!("cause={}\n", cause.as_str()));
    }
    out.push_str(&format!("elapsed_ms={elapsed_ms}\n"));
    out.push_str("diagnostic=");
    out.push_str(diagnostic.unwrap_or("(none)"));
    out.push('\n');
    out
}

/// 在 `## 运行` 之前写 harness 提醒节：提醒只进局部 `request_messages`、不落 session，故转录里只能从事件流看到；无提醒时整节不输出。
fn write_advice_section(out: &mut String, events: &[AgentEvent]) {
    let mut header_written = false;
    for event in events {
        let AgentEvent::AdviceInjected {
            kind,
            round,
            threshold,
        } = event
        else {
            continue;
        };
        if !header_written {
            out.push_str("## 提醒\n");
            header_written = true;
        }
        out.push_str(&format!("round={round} kind={}", advice_kind_label(kind)));
        if let Some(threshold) = threshold {
            out.push_str(&format!(" threshold={threshold}"));
        }
        out.push('\n');
    }
}

/// 提醒类别的转录形态：小写 snake_case，与 `AdviceKind` 的 serde 形态一致。
fn advice_kind_label(kind: &AdviceKind) -> &'static str {
    match kind {
        AdviceKind::Narration => "narration",
        AdviceKind::Batch => "batch",
        AdviceKind::SoftRound => "soft_round",
        AdviceKind::FinalReport => "final_report",
        AdviceKind::Repeat => "repeat",
    }
}

/// 按**字符边界**截断到 ≤ `max` 字节（UTF-8 安全）。
fn truncate_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…[truncated]", &s[..end])
}

/// 把一条事件序列化成 journal 的一行（含结尾换行）：`ToolResult` 正文截断只发生在序列化副本上，内存里的事件保持完整。
fn journal_json_line(event: &AgentEvent) -> Option<String> {
    let mut line = match event {
        AgentEvent::ToolResult { id, result } => {
            let mut result = result.clone();
            let max = JOURNAL_MAX_TOOL_RESULT_BYTES as usize;
            if result.content.len() > max {
                let full = result.content.len();
                let mut end = max;
                while end > 0 && !result.content.is_char_boundary(end) {
                    end -= 1;
                }
                let dropped = full - end;
                result.content.truncate(end);
                result
                    .content
                    .push_str(&format!("…[truncated {dropped} bytes]"));
            }
            serde_json::to_string(&AgentEvent::ToolResult {
                id: id.clone(),
                result,
            })
            .ok()?
        }
        other => serde_json::to_string(other).ok()?,
    };
    line.push('\n');
    Some(line)
}

/// 解析 `agent`（优先）+ `mode`（旧闭集别名， `bogus` 仍 `InvalidInput`）；非字符串 ⇒ `InvalidInput`：静默回退 `general` 会让调用方以为拿到了只读 agent、实际却有写权限。
fn parse_subagent_mode(input: &Value) -> Result<SubagentMode, ToolError> {
    if let Some(agent) = input.get("agent") {
        return match agent {
            Value::String(s) if s == "general" => Ok(SubagentMode::General),
            Value::String(s) if s == "explore" => Ok(SubagentMode::Explore),
            Value::String(s) if !s.trim().is_empty() => Ok(SubagentMode::custom(s)),
            other => Err(ToolError::InvalidInput(format!(
                "`agent` 只能是 `general` / `explore` 或自定义角色名，收到 {other}"
            ))),
        };
    }
    match input.get("mode") {
        None => Ok(SubagentMode::General),
        Some(Value::String(s)) if s == "general" => Ok(SubagentMode::General),
        Some(Value::String(s)) if s == "explore" => Ok(SubagentMode::Explore),
        Some(other) => Err(ToolError::InvalidInput(format!(
            "`mode` 只能是 `general` 或 `explore`，收到 {other}"
        ))),
    }
}

/// **后台**派发工具：立刻返回句柄，**结果自动注入会话**（`Boundary::Deferred`，无需 poll）；派发占住父回合的实测代价是 14 次累计阻塞 3,605 s。
pub struct SubagentAsyncTool;

impl SubagentAsyncTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SubagentAsyncTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for SubagentAsyncTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "subagent_async",
            "在后台启动一个子 agent 并立即拿回 handle；你干其它活时它继续跑，\
             跑完后结果会自动送达 —— 不要 poll 它。用它同时跑多个子任务，\
             或在子 agent 干活时继续回复用户",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "给用户看的 3-5 词标签（显示在工具行里）"},
                    "prompt": {"type": "string", "description": "完整且自包含的任务；子 agent 看不到这个对话"},
                    "model": {"type": "string", "description": "可选的模型覆盖；裸名在已登录的 provider 里解析，或用 `provider/model` 形式"},
                    "agent": {"type": "string",
                             "description": "可选的 agent 名字：省略则是一个普通子 agent；用 `explore` 则是一个只读调查 agent，它用精确的 `path:line` 引用汇报发现且不能写文件。explore 有约 16 轮 / 300 秒的硬预算，到任一项就让它停并汇报已找到的内容。只有当你手上有好几个各自需要多轮的独立探索问题时才用它 —— 在一条消息里发出，让它们并行。一两个小查找自己搜更快：开一个 agent 的成本比查找本身还高。只问每个 agent 一个完整的问题，并说清完整的答案长什么样 —— 开放式的审计会让它无止境地探索，而带很多子问题的任务会花光预算却一个都没查完。其它名字指工作区里定义的自定义 agent。"}
                },
                "required": ["description", "prompt"]
            }),
        )
    }

    /// 只登记后台任务（不跑子 agent）⇒ 与其它只读工具一样可并发。
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let prompt = input
            .get("prompt")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("`prompt` 必填".into()))?;
        // 空串会让侧栏出现「无标题项」这种静默降级（用户看不出是模型没给还是 UI 丢了）。
        let label = input
            .get("description")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("`description` 必填".into()))?;
        let model = input.get("model").and_then(|v| v.as_str());
        let mode = parse_subagent_mode(&input)?;
        let runner = ctx
            .subagent
            .ok_or_else(|| ToolError::Execution("本回合未挂载 subagent 能力".into()))?;
        let handle = runner
            .spawn(prompt, label, model, mode, ctx.boundary)
            .await
            .map_err(ToolError::Execution)?;
        Ok(ToolResult::text(
            format!(
                "已在后台启动子 agent。\nhandle: {handle}\n\
                 它跑完后结果会自动送达 —— 不要 poll 它。现在继续做你手上那部分：本回合结束后它\
                 仍在跑，结果会作为一个新回合到达。"
            ),
            false,
        ))
    }
}

/// 向仍在跑的后台子 agent 发一条消息：投递进**自己那份**边界源（子在下一个轮边界取到），工具只入队不等待，故可并发。
pub struct SubagentSendTool;

impl SubagentSendTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SubagentSendTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for SubagentSendTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "subagent_send",
            // 与提示词里的 guideline / snippet **逐字同一份**（只此一份定义）。
            crate::prompt::SUBAGENT_SEND_DESCRIPTION,
            serde_json::json!({
                "type": "object",
                "properties": {
                    "handle": {"type": "string", "description": "subagent_async 返回的 handle（如 sa3.2）"},
                    "message": {"type": "string", "description": "要对它说的话"}
                },
                "required": ["handle", "message"]
            }),
        )
    }

    /// 只往子的边界源 push 一条消息（不跑子 agent、不等待）⇒ 与 `subagent_async` 同理可并发。
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let handle = input
            .get("handle")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("`handle` 必填".into()))?;
        let message = input
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("`message` 必填".into()))?;
        let runner = ctx
            .subagent
            .ok_or_else(|| ToolError::Execution("本回合未挂载 subagent 能力".into()))?;
        runner.send(handle, message).map_err(ToolError::Execution)?;
        Ok(ToolResult::text(
            format!("已为 {handle} 排队消息。"),
            false,
        ))
    }
}

/// 声明式等待仍在跑的子 agent：不阻塞当前回合，只暂停追问链直到句柄全部收场。
pub struct SubagentAwaitTool {
    results: Arc<PendingResults>,
}

impl SubagentAwaitTool {
    pub fn new(results: Arc<PendingResults>) -> Self {
        Self { results }
    }
}

#[async_trait]
impl Tool for SubagentAwaitTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "subagent_await",
            crate::prompt::SUBAGENT_AWAIT_DESCRIPTION,
            serde_json::json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        )
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn call(&self, _input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let runner = ctx
            .subagent
            .ok_or_else(|| ToolError::Execution("本回合未挂载 subagent 能力".into()))?;
        let live: Vec<String> = runner.live().into_iter().map(|(h, _)| h).collect();
        let waited = self.results.park(&runner.session_id(), live);
        if waited.is_empty() {
            return Ok(ToolResult::text(
                "当前没有在跑的子 agent，无需等待。",
                false,
            ));
        }
        Ok(ToolResult::text(
            format!(
                "已等待 {} 个子 agent：{}。本回合已结束、追问链已暂停；结果全部送达后自动继续，也可直接发消息打断等待。",
                waited.len(),
                waited.join("、")
            ),
            false,
        )
        .with_end_turn())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use ys_core::Role;

    /// `subagent_await` 的空集合不置位，避免无在跑子 agent 时静默停摆。
    #[test]
    fn await_without_live_subagents_does_not_park() {
        let results = PendingResults::default();
        assert!(results.park("s1", Vec::new()).is_empty());
        assert!(!results.is_parked("s1"));
    }

    /// 句柄集合核销：直投与入表两路都算，全部收场才解除；按会话隔离。
    #[test]
    fn park_releases_only_after_all_handles_and_both_deliver_paths() {
        let results = Arc::new(PendingResults::default());
        let waited = results.park("s1", vec!["sa1.2".into(), "sa1.1".into()]);
        assert_eq!(waited, vec!["sa1.1", "sa1.2"], "句柄升序");
        assert!(results.is_parked("s1"));

        // ① 直投一路：绑定本会话落点后核销一个句柄，仍 park。
        let sink = Arc::new(QueueBoundarySource::new());
        let _binding = results.bind(sink.clone(), "s1");
        assert!(results.deliver("s1", "sa1.1".into(), user_msg("done")));
        assert!(results.is_parked("s1"), "还剩一个句柄");
        assert!(sink.take().is_some());

        // 别的会话的结果不得核销本会话的等待集合。
        assert!(!results.deliver("s2", "sa1.2".into(), user_msg("other")));
        assert!(results.is_parked("s1"), "跨会话不得核销");

        // ② 入表一路：解绑后核销最后一个句柄 ⇒ 解除。
        drop(_binding);
        assert!(!results.deliver("s1", "sa1.2".into(), user_msg("last")));
        assert!(!results.is_parked("s1"), "全部句柄收场后解除");
        assert_eq!(results.take_pending("s1").len(), 1);
    }

    /// `SubagentAwaitTool` 无在跑子 agent 时返回明确提示、不置位。
    #[tokio::test]
    async fn subagent_await_tool_rejects_when_no_live_subagents() {
        use ys_tool::{Tool, ToolContext};

        let results = Arc::new(PendingResults::default());
        let tool = SubagentAwaitTool::new(results.clone());
        let ctx = ToolContext::new(None, PathBuf::from("."), PathBuf::from("."));
        let out = tool.call(serde_json::json!({}), ctx).await.unwrap_err();
        assert!(out.to_string().contains("未挂载 subagent 能力"));
        assert!(!results.is_parked("s1"));
    }

    /// `SubagentAwaitTool` 用 runner 的会话 id 置位并请求结束回合；同会话核销、跨会话不误伤。
    #[tokio::test]
    async fn subagent_await_tool_parks_in_runner_session_and_ends_turn() {
        use ys_tool::{SubagentRunner, Tool, ToolContext};

        struct LiveRunner;
        impl SubagentRunner for LiveRunner {
            fn live(&self) -> Vec<(String, String)> {
                vec![("sa1.1".into(), "review".into())]
            }
            fn session_id(&self) -> String {
                "sess-1".into()
            }
        }

        let results = Arc::new(PendingResults::default());
        let tool = SubagentAwaitTool::new(results.clone());
        let runner = LiveRunner;
        let ctx =
            ToolContext::new(None, PathBuf::from("."), PathBuf::from(".")).with_subagent(&runner);
        let out = tool.call(serde_json::json!({}), ctx).await.unwrap();
        assert!(out.end_turn, "await 必须请求本回合立即结束");
        assert!(out.content.contains("sa1.1"));
        assert!(results.is_parked("sess-1"), "必须挂在 runner 的真实会话上");
        assert!(!results.is_parked(""), "不得再挂空会话");
        assert!(!results.deliver("sess-2", "sa1.1".into(), user_msg("other")));
        assert!(results.is_parked("sess-1"), "跨会话不得核销");
        assert!(!results.deliver("sess-1", "sa1.1".into(), user_msg("done")));
        assert!(!results.is_parked("sess-1"), "同会话结果到达后解除");
    }

    /// 句柄 `sa{turn}.{n}`：回合段来自共享的回合号 ⇒ 不同回合的同序号派发不撞名。
    #[test]
    fn subagent_handle_carries_turn_and_sequence() {
        assert_eq!(subagent_handle(1, 1), "sa1.1");
        assert_eq!(subagent_handle(2, 1), "sa2.1");
        assert_ne!(
            subagent_handle(1, 1),
            subagent_handle(2, 1),
            "不同回合的第一个派发不得同名"
        );
        assert_eq!(subagent_handle(1, 2), "sa1.2", "回合内序号递增");
    }

    /// 回合号经 `with_turn` → `make_runner` 转递：runner 拿到的是 setup 里**同一份**原子。
    #[test]
    fn make_runner_inherits_turn_from_setup() {
        let base = unique_subagent_test_dir("runner_turn");
        let turn = Arc::new(AtomicU32::new(0));
        let setup = SubagentSetup::shared(
            "child prompt".to_string(),
            RunLimits::new(3),
            Duration::from_secs(30),
            base.clone(),
            WebConfig::offline(ys_tools_web::FetchedDir::Temp(base.join("fetched"))),
            Arc::new(SubagentsDir::at(base.join("artifacts"), false)),
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        )
        .with_turn(turn.clone());

        let runner = setup.make_runner(None, None, Arc::new(UsageTotals::default()), None);
        assert_eq!(runner.turn.load(Ordering::Relaxed), 0);
        turn.store(2, Ordering::Relaxed);
        assert_eq!(
            runner.turn.load(Ordering::Relaxed),
            2,
            "runner 与 setup 必须共享同一份回合号"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn child_boundary_takes_own_and_probes_parent() {
        let parent = Arc::new(QueueBoundarySource::new());
        let cb = ChildBoundary::new(Some(parent.clone()));
        assert!(!cb.is_aborted());
        assert!(cb.take().is_none(), "空队列");
        // 父 abort ⇒ 子探针可见。
        parent.push(Boundary::Abort);
        assert!(cb.is_aborted());
        // 子自己的 abort（watchdog）也能被 take 交还。
        cb.own().push(Boundary::Abort);
        assert_eq!(cb.take(), Some(Boundary::Abort));
        // 父队列不被子消费（父仍能自己 take）。
        assert_eq!(parent.take(), Some(Boundary::Abort));
    }

    /// 插话探针**只看 `own`**：父的插话不得打断子的工作（否则表现为「孩子命令莫名提前中止」）。
    #[test]
    fn child_boundary_steer_probe_reads_only_own() {
        let parent = Arc::new(QueueBoundarySource::new());
        let cb = ChildBoundary::new(Some(parent.clone()));

        parent.push(Boundary::Steer(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "父的插话".into(),
            }],
        }));
        assert!(
            !cb.has_pending_steer(),
            "父的插话不得让子的工具提前中止"
        );
        assert!(!cb.is_aborted(), "插话不是中止");

        cb.own().push(Boundary::Steer(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "子的插话".into(),
            }],
        }));
        assert!(cb.has_pending_steer(), "子自己的插话必须可见");
    }

    /// `subagent_send` 的通路：子在**自己那份**队列里以 `Steer` 取到它；投给父的边界源就会串台。
    #[test]
    fn subagent_send_queues_steer_into_the_child_queue() {
        let handles = SubagentHandles::default();
        let own = Arc::new(QueueBoundarySource::new());
        let parent = Arc::new(QueueBoundarySource::new());
        handles.register("sa1.1", own.clone(), Arc::from("查日志"));

        handles
            .send("sa1.1", "收敛")
            .expect("在跑的 handle 应投递成功");

        assert!(
            parent.take().is_none(),
            "消息只能进子自己的队列，绝不进父队列"
        );
        match own.take() {
            Some(Boundary::Steer(msg)) => {
                assert_eq!(msg.role, Role::User, "投给子 agent 的是用户角色");
                assert_eq!(msg.content.len(), 1, "只投一条文本块");
                assert!(
                    matches!(&msg.content[0], ContentBlock::Text { text } if text == "收敛"),
                    "正文必须逐字送达；content = {:?}",
                    msg.content
                );
            }
            other => panic!("应取到 Steer，得到 {other:?}"),
        }
    }

    /// fail-closed：handle 不存在 / 子已收尾 ⇒ `Err` 且正文列出当前有效 handle；失效条目在查询时清理。
    #[test]
    fn subagent_send_fails_closed_when_handle_is_unknown_or_finished() {
        let handles = SubagentHandles::default();
        let own = Arc::new(QueueBoundarySource::new());
        let other = Arc::new(QueueBoundarySource::new());
        handles.register("sa1.2", own.clone(), Arc::from("查日志"));
        handles.register("sa1.1", other.clone(), Arc::from("读配置"));
        assert_eq!(
            handles.live_handles(),
            vec!["sa1.1".to_string(), "sa1.2".to_string()],
            "live_handles 升序"
        );

        // ① 句柄写错：错误正文必须给出**当前有效**的 handle，不能只说「失败」。
        let err = handles
            .send("sa9.9", "收敛")
            .expect_err("未知 handle 必须 Err");
        assert!(
            err.contains("sa1.1") && err.contains("sa1.2"),
            "错误正文必须列出有效 handle；err = {err}"
        );

        // ② 子 agent 收尾（`ChildBoundary` 被 drop）⇒ 同一 handle 也失效。
        drop(own);
        let err = handles
            .send("sa1.2", "收敛")
            .expect_err("已收尾的子 agent 必须 Err");
        assert!(
            err.contains("当前没有在跑的子 agent") || err.contains("当前有效的 handle"),
            "错误正文必须给出当下的 handle 列表；err = {err}"
        );
        // 句柄名本身会出现在「没有在跑的子 agent 叫 X」那句里，只看列表部分。
        let live_part = err.split('。').nth(1).unwrap_or_default();
        assert!(
            !live_part.contains("sa1.2") && live_part.contains("sa1.1"),
            "已收尾的 handle 不得出现在有效列表里、在跑的必须出现；err = {err}"
        );
        assert_eq!(
            handles.live_handles(),
            vec!["sa1.1".to_string()],
            "失效条目应被清理"
        );
        drop(other);
        let err = handles
            .send("sa1.1", "收敛")
            .expect_err("全部收尾后必须 Err");
        assert!(
            err.contains("当前没有在跑的子 agent"),
            "空表时错误正文说明没有在跑的子 agent；err = {err}"
        );
    }

    /// 构造一条纯文本 `User` 消息（投递表的操作对象）。
    fn user_msg(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    /// 投递表的三种状态：已绑定 ⇒ 直接进队列；未绑定 ⇒ 留表；绑定后补投。
    #[test]
    fn pending_results_delivers_when_bound_and_queues_when_not() {
        let results = Arc::new(PendingResults::default());
        let sink = Arc::new(QueueBoundarySource::new());

        // ① 未绑定 ⇒ 留表，边界源看不到。
        assert!(!results.deliver("s1", "sa1".into(), user_msg("早到")));
        assert_eq!(results.pending_len("s1"), 1);
        assert!(sink.take().is_none(), "未绑定时不得进任何队列");

        // ② 绑定后 ⇒ 直接进队列，不再留表。
        let _binding = results.bind(sink.clone(), "s1");
        assert!(results.deliver("s1", "sa2".into(), user_msg("在位")));
        assert_eq!(results.pending_len("s1"), 1, "留表的仍只有那条早到的");
        match sink.take() {
            Some(Boundary::Deferred { handle, .. }) => assert_eq!(handle, "sa2"),
            other => panic!("应取到 sa2 的 Deferred，得到 {other:?}"),
        }

        // ③ 补投：把留表的取走，之后再取为空（不会重复投递）。
        let pending = results.take_pending("s1");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, "sa1");
        assert!(results.take_pending("s1").is_empty(), "取走后不得重复投递");
    }

    /// **会话隔离**：别的会话遗留的结果不得投给当前会话，也不得被当前会话取走（串台）。
    #[test]
    fn pending_results_are_isolated_by_session() {
        let results = Arc::new(PendingResults::default());
        // 会话 A 的结果在它自己回合结束后入表。
        assert!(!results.deliver("session-a", "sa1.1".into(), user_msg("A 的")));

        // 会话 B 绑定落点：A 的结果不得进 B 的边界源；B 自己的结果照常进。
        let sink_b = Arc::new(QueueBoundarySource::new());
        let _binding_b = results.bind(sink_b.clone(), "session-b");
        assert!(
            results.deliver("session-b", "sa2.1".into(), user_msg("B 的")),
            "本会话结果应直接投出"
        );
        assert!(sink_b.take().is_some(), "B 的 Deferred 应进 B 的边界源");
        assert!(sink_b.take().is_none(), "A 的结果不得进 B 的边界源");

        // 补投也只给本会话：B 取不到 A 的。
        assert!(
            results.take_pending("session-b").is_empty(),
            "B 不得取走 A 遗留的结果"
        );
        assert!(!results.has_pending("session-b"), "B 视角：没有待投结果");
        assert!(results.has_pending("session-a"), "A 的结果仍在表里");
        assert_eq!(results.pending_len("session-a"), 1, "A 的条目原样留存");

        // A 回来时仍能拿到自己的结果（没有被 B 代收销掉）。
        let taken = results.take_pending("session-a");
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].0, "sa1.1");
    }

    /// 落点已绑定但**属别的会话**时，本会话的结果不得进那个落点（否则跨会话串台）。
    #[test]
    fn pending_results_do_not_use_another_sessions_sink() {
        let results = Arc::new(PendingResults::default());
        let sink_a = Arc::new(QueueBoundarySource::new());
        let _binding_a = results.bind(sink_a.clone(), "session-a");

        assert!(
            !results.deliver("session-b", "sa2.1".into(), user_msg("B 的")),
            "落点属 A ⇒ B 的结果只能留表"
        );
        assert!(sink_a.take().is_none(), "B 的结果不得进 A 的落点");
        assert_eq!(results.pending_len("session-b"), 1, "B 的结果应留表");
    }

    /// 解绑只在**代数仍相同**时生效：晚 drop 的旧守卫不得抹掉新回合的落点。
    #[test]
    fn pending_results_stale_binding_does_not_clobber_newer_one() {
        let results = Arc::new(PendingResults::default());
        let first = Arc::new(QueueBoundarySource::new());
        let second = Arc::new(QueueBoundarySource::new());

        let old = results.bind(first.clone(), "s1");
        let _new = results.bind(second.clone(), "s2");
        // 旧守卫**晚于**新绑定才 drop（顺序被调度打乱时的真实情形）。
        drop(old);

        assert!(
            results.deliver("s2", "sa1".into(), user_msg("x")),
            "旧守卫 drop 不得清掉新落点"
        );
        assert!(second.take().is_some(), "结果应进最新的落点");
        assert!(first.take().is_none(), "旧落点不该拿到结果");
    }

    /// 子 agent 结果的角色恒 `Harness`：`/resume` 回放时 `DeferredResult` 事件已不存在，区分来源只能靠角色。
    #[test]
    fn subagent_outcome_message_is_marked_as_harness_not_user() {
        let outcome = SubagentOutcome {
            summary: "子 agent 的结论".to_string(),
            artifact: Some("/tmp/transcript.md".to_string()),
            stop_reason: StopReason::Completed,
            diagnostic: None,
            usage: Usage::default(),
        };

        let message = outcome_message(&outcome);
        assert_eq!(
            message.role,
            Role::Harness,
            "子 agent 的结果是 harness 输入，不得落成用户消息"
        );
        assert_ne!(message.role, Role::User);
        // 正文仍然来自 `render_outcome_text`（摘要 + 产物指针不漂移）。
        assert_eq!(
            message.content,
            vec![ContentBlock::Text {
                text: render_outcome_text(&outcome)
            }]
        );
    }

    #[test]
    fn usage_totals_accumulate_and_drain() {
        let t = UsageTotals::default();
        let u = Usage {
            input_tokens: 3,
            output_tokens: 2,
            prompt_cache_hit_tokens: Some(1),
            prompt_cache_miss_tokens: None,
            reasoning_tokens: None,
        };
        t.add(&u, u.cache_split());
        let u = Usage {
            input_tokens: 4,
            output_tokens: 5,
            prompt_cache_hit_tokens: Some(6),
            prompt_cache_miss_tokens: None,
            reasoning_tokens: None,
        };
        t.add(&u, u.cache_split());
        let (d, cache) = t.drain();
        assert_eq!((d.input_tokens, d.output_tokens), (7, 7));
        assert_eq!(d.prompt_cache_hit_tokens, Some(7), "只累加上报过的轮");
        assert_eq!(
            d.prompt_cache_miss_tokens, None,
            "`miss` 恒 `None`：由 `input − hit` 推导，不落地"
        );
        // miss = saturating_sub(input − hit)：(input=3, hit=1) ⇒ 2；(input=4, hit=6) ⇒ 0（provider 异常饱和）。
        assert_eq!(
            cache,
            Some((7, 2)),
            "上卷的缓存读数必须是逐次累加的 (hit, miss)，不能从聚合 input 派生"
        );
        assert_eq!(t.drain().0.input_tokens, 0, "drain 后清零");
    }

    /// `(hit, miss)` 必须逐次累加：A `(1000, 900)` + B `(1000, 未报)` ⇒ `(900, 100)`；从聚合 `input` 派生会得 `(900, 1000)`。
    #[test]
    fn usage_totals_cache_readings_accumulate_per_call() {
        let t = UsageTotals::default();
        let u = Usage {
            input_tokens: 1000,
            prompt_cache_hit_tokens: Some(900),
            ..Default::default()
        };
        t.add(&u, u.cache_split());
        let u = Usage {
            input_tokens: 1000,
            ..Default::default() // hit = None：未上报
        };
        t.add(&u, u.cache_split());
        let (usage, cache) = t.drain();
        assert_eq!(usage.input_tokens, 2000, "input 对未上报的子调用也累加");
        assert_eq!(
            cache,
            Some((900, 100)),
            "必须逐次累加：未上报的子调用不得把其 input 算成未命中"
        );
    }

    /// 子调用全都不报缓存命中 ⇒ 上卷为 `None`（未上报不得伪造 0）。
    #[test]
    fn usage_totals_cache_hit_none_when_unreported() {
        let t = UsageTotals::default();
        let u = Usage {
            input_tokens: 10,
            ..Default::default()
        };
        t.add(&u, u.cache_split());
        assert_eq!(t.drain().0.prompt_cache_hit_tokens, None);
    }

    /// 有一个子调用报 `Some(0)` ⇒ 上卷为 `Some(0)`（真 0 不能折叠成 `None`）。
    #[test]
    fn usage_totals_cache_hit_keeps_reported_zero() {
        let t = UsageTotals::default();
        let u = Usage {
            prompt_cache_hit_tokens: Some(0),
            ..Default::default()
        };
        t.add(&u, u.cache_split());
        assert_eq!(t.drain().0.prompt_cache_hit_tokens, Some(0));
    }

    /// 子调用全都不报 reasoning ⇒ 上卷为 `None`（未上报不得伪造 0）。
    #[test]
    fn usage_totals_reasoning_none_when_unreported() {
        let t = UsageTotals::default();
        let u = Usage {
            input_tokens: 1,
            ..Default::default()
        };
        t.add(&u, u.cache_split());
        let u = Usage {
            input_tokens: 2,
            ..Default::default()
        };
        t.add(&u, u.cache_split());
        assert_eq!(t.drain().0.reasoning_tokens, None);
    }

    /// 有一个子调用报 `Some(0)` ⇒ 上卷为 `Some(0)`（真 0 不能折叠成 `None`）。
    #[test]
    fn usage_totals_reasoning_keeps_reported_zero() {
        let t = UsageTotals::default();
        let u = Usage {
            reasoning_tokens: Some(0),
            ..Default::default()
        };
        t.add(&u, u.cache_split());
        assert_eq!(t.drain().0.reasoning_tokens, Some(0));
    }

    /// 多次上报 ⇒ 相加；`None` 不影响已上报的累计。
    #[test]
    fn usage_totals_reasoning_sums_reported_values() {
        let t = UsageTotals::default();
        let u = Usage {
            reasoning_tokens: Some(3),
            ..Default::default()
        };
        t.add(&u, u.cache_split());
        let u = Usage {
            reasoning_tokens: None,
            ..Default::default()
        };
        t.add(&u, u.cache_split());
        let u = Usage {
            reasoning_tokens: Some(4),
            ..Default::default()
        };
        t.add(&u, u.cache_split());
        assert_eq!(t.drain().0.reasoning_tokens, Some(7));
        // drain 后清零，且「是否上报」也复位。
        assert_eq!(t.drain().0.reasoning_tokens, None);
    }

    #[test]
    fn truncate_bytes_is_utf8_safe() {
        let s = "中".repeat(100); // 300 bytes
        let out = truncate_bytes(&s, 10);
        assert!(out.len() <= 10 + "\n…[truncated]".len());
        assert!(out.starts_with('中'));
    }

    /// 产物节的格式保证：子不报 ⇒ 补 `(none)`；子报了 ⇒ **原样保留**（不重复）。
    #[test]
    fn files_section_is_guaranteed_and_not_duplicated() {
        let bare = ensure_files_section("结论");
        assert!(bare.ends_with("## 文件\n(none)"), "{bare}");

        let reported = "结论\n\n## 文件\n- src/a.rs";
        assert_eq!(
            ensure_files_section(reported),
            reported,
            "子自己报了就不补（避免出现两段）"
        );
    }

    /// `mode` 解析的 fail-closed 面：其余值（含非字符串）⇒ `InvalidInput`，不得静默回退 `General`。
    #[test]
    fn subagent_mode_parses_and_rejects_unknown() {
        assert_eq!(
            parse_subagent_mode(&serde_json::json!({})).unwrap(),
            SubagentMode::General,
            "缺省必须是 general"
        );
        assert_eq!(
            parse_subagent_mode(&serde_json::json!({"mode": "general"})).unwrap(),
            SubagentMode::General
        );
        assert_eq!(
            parse_subagent_mode(&serde_json::json!({"mode": "explore"})).unwrap(),
            SubagentMode::Explore
        );
        assert!(matches!(
            parse_subagent_mode(&serde_json::json!({"mode": "bogus"})).unwrap_err(),
            ToolError::InvalidInput(_)
        ));
        assert!(matches!(
            parse_subagent_mode(&serde_json::json!({"mode": 1})).unwrap_err(),
            ToolError::InvalidInput(_)
        ));
    }

    /// `agent` 解析：优先于旧 `mode`；`general` / `explore` 走内置，其余字符串 ⇒ `Custom`。
    #[test]
    fn subagent_agent_field_overrides_mode_alias() {
        assert_eq!(
            parse_subagent_mode(&serde_json::json!({"agent": "reviewer"})).unwrap(),
            SubagentMode::custom("reviewer")
        );
        assert_eq!(
            parse_subagent_mode(&serde_json::json!({"agent": "general"})).unwrap(),
            SubagentMode::General
        );
        assert_eq!(
            parse_subagent_mode(&serde_json::json!({"agent": "explore"})).unwrap(),
            SubagentMode::Explore
        );
        // `agent` 优先于 `mode`（即使二者冲突）。
        assert_eq!(
            parse_subagent_mode(&serde_json::json!({"agent": "reviewer", "mode": "explore"}))
                .unwrap(),
            SubagentMode::custom("reviewer")
        );
        // 旧的 `mode` 仍被接受。
        assert_eq!(
            parse_subagent_mode(&serde_json::json!({"mode": "explore"})).unwrap(),
            SubagentMode::Explore
        );
        // 非字符串 / 空串 ⇒ InvalidInput。
        assert!(matches!(
            parse_subagent_mode(&serde_json::json!({"agent": 1})).unwrap_err(),
            ToolError::InvalidInput(_)
        ));
        assert!(matches!(
            parse_subagent_mode(&serde_json::json!({"agent": "  "})).unwrap_err(),
            ToolError::InvalidInput(_)
        ));
    }

    /// `mode` 描述必须交代**何时**该用 `explore` 及小查找**不该**派发，否则模型只看到「只读、带引用」，会把它当廉价查找工具。
    #[test]
    fn subagent_mode_description_states_when_to_explore() {
        let tool = SubagentAsyncTool::new();
        let spec = tool.spec();
        let description = spec.parameters["properties"]["agent"]["description"]
            .as_str()
            .unwrap_or_else(|| panic!("{} 的 agent 描述必须是字符串", spec.name));
        assert!(
            spec.parameters["properties"].get("mode").is_none(),
            "schema 只留 `agent`（旧 `mode` 仅解析层兼容）"
        );
        assert!(
            description.contains("独立探索问题"),
            "{} 的 agent 描述须交代触发条件；description = {description}",
            spec.name
        );
        assert!(
            description.contains("自己搜"),
            "{} 的 agent 描述须交代小查找自己搜；description = {description}",
            spec.name
        );
    }

    /// 探索子表恰 8 元且**不含** `write` / `edit`（`ocr` / `view_image` 是只读本地输入，有意留在 explore）。
    #[test]
    fn explore_child_toolset_is_eight_without_writers() {
        use ys_tools_web::FetchedDir;

        // `build_tools_with_exec` 仍现扫 `PATH`（`SearchBackends::detect`）⇒ 与改写 `PATH` 的用例串行。
        let _guard = crate::test_env::env_lock();
        let base = unique_subagent_test_dir("mode_tools");
        let web = || WebConfig::offline(FetchedDir::Temp(base.join("fetched")));

        let general = child_tools(
            &SubagentMode::General,
            None,
            None,
            &base,
            web(),
            &ys_tools_basic::Exec::unsandboxed(),
            ys_tool::READ_RESULT_BUDGET_BYTES,
        );
        let general_names: Vec<String> = general.iter().map(|t| t.spec().name).collect();
        assert_eq!(general_names.len(), 11, "通用子表仍是 11 元");
        assert!(general_names.contains(&"write".to_string()));
        assert!(general_names.contains(&"edit".to_string()));

        let explore = child_tools(
            &SubagentMode::Explore,
            None,
            None,
            &base,
            web(),
            &ys_tools_basic::Exec::unsandboxed(),
            ys_tool::READ_RESULT_BUDGET_BYTES,
        );
        let explore_names: Vec<String> = explore.iter().map(|t| t.spec().name).collect();
        assert_eq!(explore_names.len(), 9, "探索子表应为 9 元");
        assert_eq!(
            explore_names,
            vec![
                "read",
                "bash",
                "grep",
                "find",
                "ls",
                "ocr",
                "view_image",
                "websearch",
                "webfetch"
            ],
            "探索表是通用表按名字去掉 write/edit 后的子序列（`ocr` / `view_image` 有意留下）"
        );
        assert!(
            !explore_names.iter().any(|n| n == "write" || n == "edit"),
            "探索子 agent 不得拿到写工具"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 子表用**传入的 `&Exec`**（M8 / D7）：装配期已 `detect` 一次 `ro` 档，子表 `bash` 必须真带沙箱（写 workspace 外报 `sandbox denied:`），而非重建默认 `rw` 或直通。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn child_tools_bash_runs_under_the_passed_exec_sandbox() {
        use ys_tools_web::FetchedDir;

        let prepared = {
            // `HOME` 是目标落点而 `ro` 恒放通 `/tmp:rw`：不持锁时并发用例把 `HOME` 改到 `/tmp` 下就会假绿。
            let _guard = crate::test_env::env_lock();
            let base = unique_subagent_test_dir("child_exec_sandbox");
            let ws = base.join("ws");
            std::fs::create_dir_all(&ws).unwrap();
            let (probe, _) = ys_tools_basic::Exec::detect(&ws, Some("ro"));
            if probe.sandbox().is_none() {
                // macOS 上 `sandbox-exec` 缺失即真失败，不得静默跳过。
                if cfg!(target_os = "macos") {
                    panic!("macOS 必须能构造沙箱（/usr/bin/sandbox-exec 缺失？）");
                }
                let _ = std::fs::remove_dir_all(&base);
                return;
            }
            // 目标必须落 workspace 与 TMPDIR 之外（两平台都把 TMPDIR 列为可写）。
            let target = crate::test_env::outside_tmpdir("child_tools_probe");
            let _ = std::fs::remove_file(&target);
            let web = WebConfig::offline(FetchedDir::Temp(base.join("fetched")));
            let tools = child_tools(
                &SubagentMode::General,
                None,
                None,
                &ws,
                web,
                &probe,
                ys_tool::READ_RESULT_BUDGET_BYTES,
            );
            (base, ws, target, tools)
        };
        let (base, ws, target, mut tools) = prepared;

        let bash = tools
            .iter_mut()
            .find(|t| t.spec().name == "bash")
            .expect("子表里应有 bash");
        let ctx = ys_tool::ToolContext::new(None, ws.clone(), ws.clone());
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            bash.call(
                serde_json::json!({ "command": format!("echo x > '{}'", target.display()) }),
                ctx,
            ),
        )
        .await
        .expect("沙箱内命令不得挂起")
        .expect("沙箱拒绝走结果，不是 ToolError");
        assert!(
            result.content.contains("沙箱拒绝："),
            "子表 `bash` 必须复用传入的那份 `Exec`（否则直通、静默写出 workspace）；实际：{}",
            result.content
        );

        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 模式在**真实子执行路径**上生效：`ChildTask` 不把 `mode` 带进去时，选择函数再对也没用。
    #[tokio::test]
    async fn mode_selects_prompt_and_toolset_at_the_child_runner() {
        use ys_tools_web::FetchedDir;

        let base = unique_subagent_test_dir("mode_plumbing");
        let model = Arc::new(RecordingModel::new("rec"));
        model.push_text("general done").push_text("explore done");
        let runner = AppSubagentRunner::new(
            Some(model.clone()),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            "GENERAL-CHILD-PROMPT".to_string(),
            "EXPLORE-CHILD-PROMPT".to_string(),
            RunLimits::new(2),
            Duration::from_secs(30),
            base.clone(),
            WebConfig::offline(FetchedDir::Temp(base.join("fetched"))),
            Arc::new(SubagentsDir::at(base.join("artifacts"), false)),
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        );

        run_child(&runner, "g", None, SubagentMode::General)
            .await
            .unwrap();
        run_child(&runner, "e", None, SubagentMode::Explore)
            .await
            .unwrap();

        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].system.as_deref(),
            Some("GENERAL-CHILD-PROMPT"),
            "general 必须用 child_prompt"
        );
        assert_eq!(requests[0].tools.len(), 11, "general 工具表 11 元");
        assert_eq!(
            requests[1].system.as_deref(),
            Some("EXPLORE-CHILD-PROMPT"),
            "explore 必须用 explore_prompt"
        );
        assert_eq!(requests[1].tools.len(), 9, "explore 工具表 9 元");
        assert!(
            !requests[1]
                .tools
                .iter()
                .any(|t| t.name == "write" || t.name == "edit"),
            "explore 不得拿到写工具"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 端到端：`AppSubagentRunner` 用 `MockModel` 跑真子 agent（独立会话），摘要来自子、usage 上卷、转录落盘。
    #[tokio::test]
    async fn app_runner_runs_isolated_child_and_persists_transcript() {
        use ys_model::{FinishReason, ModelError, ModelEventSink, ModelRequest, ModelResponse};
        use ys_tools_web::FetchedDir;

        /// 固定 usage 的模型：`MockModel` 恒报 0，测不出「usage 上卷」这条接线。
        struct FixedUsageModel;
        #[async_trait]
        impl Model for FixedUsageModel {
            fn model_id(&self) -> &str {
                "fixed"
            }
            async fn complete(
                &self,
                _request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                Ok(ModelResponse {
                    message: ys_core::Message {
                        role: ys_core::Role::Assistant,
                        content: vec![ys_core::ContentBlock::Text {
                            text: "子 agent 的结论".into(),
                        }],
                    },
                    usage: Usage {
                        input_tokens: 11,
                        output_tokens: 7,
                        prompt_cache_hit_tokens: Some(9),
                        prompt_cache_miss_tokens: None,
                        reasoning_tokens: None,
                    },
                    finish_reason: FinishReason::Stop,
                })
            }
        }

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("yushan_subagent_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let model = FixedUsageModel;

        let dir = Arc::new(SubagentsDir::at(base.join("subagents"), false));
        let web = WebConfig::offline(FetchedDir::Temp(base.join("fetched")));
        let totals = Arc::new(UsageTotals::default());
        let runner = AppSubagentRunner::new(
            Some(Arc::new(model)),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            "你是子 agent".to_string(),
            "explore prompt".to_string(),
            RunLimits::new(3),
            Duration::from_secs(30),
            base.clone(),
            web,
            dir.clone(),
            totals.clone(),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        );

        let out = run_child(&runner, "查 X", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(out.stop_reason, StopReason::Completed);
        assert!(
            out.summary.contains("子 agent 的结论"),
            "摘要 = {}",
            out.summary
        );
        assert!(
            out.summary.contains("## 文件"),
            "runner 必须保证产物节存在（子没报 ⇒ 写 (none)）：{}",
            out.summary
        );
        let artifact = out.artifact.expect("应落盘转录");
        assert!(
            std::path::Path::new(&artifact).exists(),
            "转录文件应存在: {artifact}"
        );
        let (up, up_cache) = totals.drain();
        assert_eq!((up.input_tokens, up.output_tokens), (11, 7), "usage 应上卷");
        assert_eq!(up.prompt_cache_hit_tokens, Some(9), "缓存读数也应上卷");
        assert_eq!(
            up.prompt_cache_miss_tokens, None,
            "`miss` 不再落地，由 `input − hit` 推导"
        );
        assert_eq!(up_cache, Some((9, 2)), "上卷的 (hit, miss) 逐次累加");

        // fail-closed：指定 model 名 ⇒ Err（不静默回退）。
        let err = run_child(&runner, "x", Some("other-model"), SubagentMode::General)
            .await
            .unwrap_err();
        assert!(err.contains("fail-closed"));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 派发总量上限：超过后返回响亮的 Err。
    #[tokio::test]
    async fn app_runner_enforces_per_turn_dispatch_cap() {
        use ys_model::MockModel;
        use ys_tools_web::FetchedDir;

        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("yushan_subagent_cap_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let model = MockModel::new("m");
        for _ in 0..(DEFAULT_MAX_DISPATCHES_PER_TURN + 1) {
            model.push_text("ok");
        }
        let web = WebConfig::offline(FetchedDir::Temp(base.join("fetched")));
        let runner = AppSubagentRunner::new(
            Some(Arc::new(model)),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            String::new(),
            "explore prompt".to_string(),
            RunLimits::new(2),
            Duration::from_secs(30),
            base.clone(),
            web,
            Arc::new(SubagentsDir::at(base.join("subagents"), false)),
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        );
        for _ in 0..DEFAULT_MAX_DISPATCHES_PER_TURN {
            run_child(&runner, "t", None, SubagentMode::General)
                .await
                .unwrap();
        }
        let err = run_child(&runner, "t", None, SubagentMode::General)
            .await
            .unwrap_err();
        assert!(err.contains("上限"), "超限应响亮报错: {err}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 具名模型缓存的键必须含**有效推理强度**：只按名缓存会让 `max` 档派发命中 `high` 档旧实例。
    #[tokio::test]
    async fn named_model_cache_key_includes_effort() {
        use ys_model::{FinishReason, ModelError, ModelEventSink, ModelRequest, ModelResponse};
        use ys_tools_web::FetchedDir;

        /// 把构建时的档位编进 `model_id` 与回复，便于从摘要观察实际用了哪个实例。
        struct EffortEchoModel(String);
        #[async_trait]
        impl Model for EffortEchoModel {
            fn model_id(&self) -> &str {
                &self.0
            }
            async fn complete(
                &self,
                _request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                Ok(ModelResponse {
                    message: ys_core::Message {
                        role: ys_core::Role::Assistant,
                        content: vec![ys_core::ContentBlock::Text {
                            text: format!("echo:{}", self.0),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: FinishReason::Stop,
                })
            }
        }

        static COUNTER: AtomicU64 = AtomicU64::new(2);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "yushan_subagent_effort_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut config = {
            let _guard = crate::test_env::env_lock();
            crate::config::Config::blank()
        };
        config.api_base = Some("https://example.test".into());
        config.api_key = Some("sk-test".into());
        type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        config.set_model_factory_for(move |cfg, _endpoint, name, effort| {
            let _ = (cfg, effort);
            let effort = cfg.effective_reasoning_effort();
            recorder
                .lock()
                .unwrap()
                .push((name.to_string(), effort.clone()));
            let tag = format!("{name}:{}", effort.unwrap_or_else(|| "none".into()));
            Some(Box::new(EffortEchoModel(tag)) as Box<dyn Model>)
        });

        let cache: SubagentModelCache = SubagentModelCache::default();
        let dir = || Arc::new(SubagentsDir::at(base.join("subagents"), false));
        let web = || WebConfig::offline(FetchedDir::Temp(base.join("fetched")));

        // 第一次派发：无会话覆盖 ⇒ 用配置默认 `high`。
        let first = dispatch_named(&config, &cache, &base, &web, &dir).await;
        assert!(
            first.summary.contains("echo:shared-name:high"),
            "第一次派发应使用配置默认档位的实例：{}",
            first.summary
        );

        // 用户 `/effort max` 后同名再派发：必须重建，而非命中旧实例。
        config.effort = Some(ys_core::EffortLevel::Max);
        let second = dispatch_named(&config, &cache, &base, &web, &dir).await;
        assert!(
            second.summary.contains("echo:shared-name:max"),
            "档位变化后必须用新档位实例：{}",
            second.summary
        );

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("shared-name".to_string(), Some("high".to_string())),
                ("shared-name".to_string(), Some("max".to_string())),
            ],
            "factory 必须按（名字, 有效强度）各构建一次"
        );
        assert_eq!(cache.lock().unwrap().len(), 2, "缓存应有两条档位不同的条目");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 同名具名模型派发一次（探索模式 + 子转录），返回子结局。
    async fn dispatch_named<D, W>(
        config: &crate::config::Config,
        cache: &SubagentModelCache,
        base: &Path,
        web: &W,
        dir: &D,
    ) -> SubagentOutcome
    where
        D: Fn() -> Arc<SubagentsDir>,
        W: Fn() -> WebConfig,
    {
        let runner = AppSubagentRunner::new(
            None,
            Some(config),
            cache.clone(),
            "child".to_string(),
            "explore prompt".to_string(),
            RunLimits::new(2),
            Duration::from_secs(30),
            base.to_path_buf(),
            web(),
            dir(),
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        );
        run_child(&runner, "x", Some("shared-name"), SubagentMode::General)
            .await
            .unwrap()
    }

    /// 把构建时的端点（api_base / key / provider）写进 model_id，便于从摘要观察实际用的是哪家。
    struct EndpointEchoModel(String);
    #[async_trait]
    impl Model for EndpointEchoModel {
        fn model_id(&self) -> &str {
            &self.0
        }
        async fn complete(
            &self,
            _request: ys_model::ModelRequest,
            _sink: &mut dyn ys_model::ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            Ok(ys_model::ModelResponse {
                message: ys_core::Message {
                    role: ys_core::Role::Assistant,
                    content: vec![ys_core::ContentBlock::Text {
                        text: format!("echo:{}", self.0),
                    }],
                },
                usage: Usage::default(),
                finish_reason: ys_model::FinishReason::Stop,
            })
        }
    }

    /// 夹具的记录口：每次构造收到的 `(模型名, api_base, provider)`。
    type BuiltEndpoints = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

    /// 跨 provider 测试夹具：两家已登录 provider（目录都含 `shared-id`，另有各自独有名），
    /// factory 记录每次构造收到的端点并把 `名字@provider` 写进回复。
    fn cross_provider_config(base: &Path) -> (crate::config::Config, BuiltEndpoints) {
        let mut config = {
            let _guard = crate::test_env::env_lock();
            crate::config::Config::blank()
        };
        config.registry.set_auth_override(base.join("config.toml"));
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-ds".into());
        config.provider = Some("deepseek".into());
        for (name, url, key) in [
            ("deepseek", "https://api.deepseek.com", "sk-ds"),
            ("minimax", "https://api.minimax.chat/v1", "sk-mm"),
        ] {
            config
                .registry
                .save_auth(
                    name,
                    &crate::provider::AuthEntry {
                        api_base: url.into(),
                        api_key: key.into(),
                        model: "shared-id".into(),
                    },
                )
                .unwrap();
        }
        config
            .registry
            .seed_cached_models("https://api.deepseek.com", &["shared-id", "deepseek-only"]);
        config
            .registry
            .seed_cached_models("https://api.minimax.chat/v1", &["shared-id", "MiniMax-M3"]);

        let built: BuiltEndpoints = Arc::new(Mutex::new(Vec::new()));
        let recorder = built.clone();
        config.set_model_factory_for(move |_cfg, endpoint, name, _effort| {
            recorder.lock().unwrap().push((
                name.to_string(),
                endpoint.api_base.clone(),
                endpoint.provider.clone(),
            ));
            let tag = format!(
                "{name}@{}",
                endpoint.provider.as_deref().unwrap_or("(current)")
            );
            Some(Box::new(EndpointEchoModel(tag)) as Box<dyn Model>)
        });
        (config, built)
    }

    /// 跨 provider 派发：`provider/model` 限定名与裸名的已登录目录反查都把请求发到归属那家的端点（base/key/compat），
    /// 缓存键含 provider（同名 id 跨 provider 不复用实例）。
    #[tokio::test]
    async fn cross_provider_dispatch_resolves_owner_and_caches_per_provider() {
        use ys_tools_web::FetchedDir;

        let base = unique_subagent_test_dir("cross_provider");
        let (config, built) = cross_provider_config(&base);
        let cache: SubagentModelCache = SubagentModelCache::default();
        let dir = || Arc::new(SubagentsDir::at(base.join("subagents"), false));
        let web = || WebConfig::offline(FetchedDir::Temp(base.join("fetched")));

        // 限定名：前缀那家（已登录） ⇒ 端点用 minimax 的 base/key。
        let out = dispatch_named_to(&config, &cache, &base, &web, &dir, "minimax/MiniMax-M3").await;
        assert!(
            out.summary.contains("echo:MiniMax-M3@minimax"),
            "限定名应发到归属 provider：{}",
            out.summary
        );
        assert_eq!(
            built.lock().unwrap()[0].1,
            "https://api.minimax.chat/v1",
            "构造端点的 base 必须是归属那家"
        );

        // 裸名唯一命中已登录 provider 目录 ⇒ 自动归属那家。
        let out = dispatch_named_to(&config, &cache, &base, &web, &dir, "deepseek-only").await;
        assert!(
            out.summary.contains("echo:deepseek-only@deepseek"),
            "裸名应由目录反查到归属 provider：{}",
            out.summary
        );

        // 同名 id 跨 provider：限定名各自归属且缓存分家（键含 provider）。
        let out_x = dispatch_named_to(&config, &cache, &base, &web, &dir, "minimax/shared-id").await;
        let out_y = dispatch_named_to(&config, &cache, &base, &web, &dir, "deepseek/shared-id").await;
        assert!(
            out_x.summary.contains("echo:shared-id@minimax"),
            "{}",
            out_x.summary
        );
        assert!(
            out_y.summary.contains("echo:shared-id@deepseek"),
            "{}",
            out_y.summary
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 歧义裸名与未登录限定名都 fail-closed（不静默挑一家 / 不回退当前 provider）。
    #[tokio::test]
    async fn cross_provider_dispatch_rejects_ambiguous_and_unlogged() {
        use ys_tools_web::FetchedDir;

        let base = unique_subagent_test_dir("cross_provider_err");
        let (config, _built) = cross_provider_config(&base);
        let cache: SubagentModelCache = SubagentModelCache::default();
        let dir = || Arc::new(SubagentsDir::at(base.join("subagents"), false));
        let web = || WebConfig::offline(FetchedDir::Temp(base.join("fetched")));

        // 同名裸名 ⇒ 歧义 Err（不静默挑一家）。
        let err = run_child(
            &make_runner(&config, &cache, &base, &web, &dir),
            "x",
            Some("shared-id"),
            SubagentMode::General,
        )
        .await
        .unwrap_err();
        assert!(err.contains("shared-id") && err.contains("限定名"), "{err}");

        // 未登录 provider 限定名 ⇒ Err（不回退当前 provider）。
        let err = run_child(
            &make_runner(&config, &cache, &base, &web, &dir),
            "x",
            Some("glm/glm-5.3"),
            SubagentMode::General,
        )
        .await
        .unwrap_err();
        assert!(err.contains("未登录"), "{err}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 同 [`dispatch_named`]，但指定模型说明式（`&str` 由调用方给）。
    async fn dispatch_named_to<D, W>(
        config: &crate::config::Config,
        cache: &SubagentModelCache,
        base: &Path,
        web: &W,
        dir: &D,
        spec: &str,
    ) -> SubagentOutcome
    where
        D: Fn() -> Arc<SubagentsDir>,
        W: Fn() -> WebConfig,
    {
        let runner = make_runner(config, cache, base, web, dir);
        run_child(&runner, "x", Some(spec), SubagentMode::General)
            .await
            .unwrap()
    }

    /// 构造一个服务具名模型派发的 runner（与 [`dispatch_named`] 同形，供多个用例复用）。
    fn make_runner<'a, D, W>(
        config: &'a crate::config::Config,
        cache: &SubagentModelCache,
        base: &Path,
        web: &W,
        dir: &D,
    ) -> AppSubagentRunner<'a>
    where
        D: Fn() -> Arc<SubagentsDir>,
        W: Fn() -> WebConfig,
    {
        AppSubagentRunner::new(
            None,
            Some(config),
            cache.clone(),
            "child".to_string(),
            "explore prompt".to_string(),
            RunLimits::new(2),
            Duration::from_secs(30),
            base.to_path_buf(),
            web(),
            dir(),
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        )
    }

    /// 图片块在子转录里**可识别**（不再落到 `[unknown content block]`）：只显示路径，`detail: None` 不写括号。
    #[tokio::test]
    async fn transcript_body_renders_image_refs() {
        let mut s = MemorySession::new();
        s.append(Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "先看这张".into(),
                },
                ContentBlock::Image {
                    path: "/tmp/a.png".into(),
                    detail: Some(ys_core::ImageDetail::High),
                },
                ContentBlock::Image {
                    path: "/tmp/b.png".into(),
                    detail: None,
                },
            ],
        })
        .await
        .unwrap();
        let body = transcript_body(
            &s,
            &HashMap::new(),
            &[],
            &StopReason::Completed,
            None,
            0,
            None,
        );
        assert!(body.contains("[image: /tmp/a.png (high)]\n"), "{body}");
        assert!(body.contains("[image: /tmp/b.png]\n"), "{body}");
        assert!(
            !body.contains("[未知内容块]"),
            "图片块必须有明确渲染，不能落进通配臂：{body}"
        );
    }

    /// 回传给父 agent 的摘要里图片同样是**可识别的引用**：父看不到子的 `Image` 块，但必须知道「有张图、在哪」。
    #[test]
    fn text_of_renders_image_as_reference() {
        let m = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "找到图".into(),
                },
                ContentBlock::Image {
                    path: "/tmp/a.png".into(),
                    detail: Some(ys_core::ImageDetail::Low),
                },
            ],
        };
        assert_eq!(
            text_of(&m),
            "找到图\n[image: /tmp/a.png (low)]",
            "父 agent 看到的文本要能说明「有一张图」"
        );
    }

    /// 子 agent 内部会话独立：`Role` 齐备且不含父历史。
    #[test]
    fn transcript_body_renders_roles() {
        let s = MemorySession::new();
        // 空会话 → 空正文（不 panic）。
        let body = transcript_body(
            &s,
            &HashMap::new(),
            &[],
            &StopReason::Completed,
            None,
            0,
            None,
        );
        assert!(
            body.starts_with("## 运行\nstop_reason=completed\nelapsed_ms=0\n"),
            "{body}"
        );
        let _ = Role::User;
    }

    /// `## Advice` 节：重复提醒的类别标签为 `repeat`，带触发阈值。
    #[test]
    fn transcript_renders_repeat_advice_kind() {
        let s = MemorySession::new();
        let events = vec![AgentEvent::AdviceInjected {
            kind: AdviceKind::Repeat,
            round: 7,
            threshold: Some(3),
        }];
        let body = transcript_body(
            &s,
            &HashMap::new(),
            &events,
            &StopReason::Completed,
            None,
            0,
            None,
        );
        assert!(
            body.contains("round=7 kind=repeat threshold=3\n"),
            "重复提醒必须以 repeat 标签、带阈值写出：{body}"
        );
    }

    /// `## Advice` 节：有提醒时才出现，无提醒时整节缺席（既有转录逐字节不变）。
    #[test]
    fn transcript_renders_advice_section() {
        let s = MemorySession::new();
        let events = vec![
            AgentEvent::RoundStarted { round: 50 },
            AgentEvent::AdviceInjected {
                kind: AdviceKind::SoftRound,
                round: 50,
                threshold: Some(50),
            },
            AgentEvent::AdviceInjected {
                kind: AdviceKind::Narration,
                round: 51,
                threshold: None,
            },
        ];
        let body = transcript_body(
            &s,
            &HashMap::new(),
            &events,
            &StopReason::Completed,
            None,
            0,
            None,
        );
        assert!(body.contains("## 提醒\n"), "有提醒必须有这一节：{body}");
        assert!(
            body.contains("round=50 kind=soft_round threshold=50\n"),
            "{body}"
        );
        assert!(
            body.contains("round=51 kind=narration\n"),
            "无阈值的提醒不得写出 threshold：{body}"
        );
        // 节在 `## Run` **之前**。
        let advice_at = body.find("## 提醒").unwrap();
        let run_at = body.find("## 运行").unwrap();
        assert!(
            advice_at < run_at,
            "`## 提醒` 必须在 `## 运行` 之前：{body}"
        );

        // 无提醒 ⇒ 整节不出现，且正文与既有一致。
        let plain = vec![AgentEvent::RoundStarted { round: 1 }];
        let without = transcript_body(
            &s,
            &HashMap::new(),
            &plain,
            &StopReason::Completed,
            None,
            0,
            None,
        );
        assert!(
            !without.contains("## 提醒"),
            "无提醒时整节不得出现：{without}"
        );
        assert!(without.starts_with("## 运行\n"), "{without}");
    }

    /// journal 只在**异步** `emit` 落盘；`try_emit` 是流式快路径，绝不写盘。
    #[tokio::test]
    async fn journaling_sink_writes_on_emit_only() {
        static COUNTER: AtomicU64 = AtomicU64::new(10);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("yushan_journal_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = SubagentsDir::at(base.join("subagents"), false);
        let seq = next_seq();
        let journal = dir.journal_path(seq);

        let mut sink = JournalingSink::new(&dir, seq);
        for i in 0..3 {
            sink.try_emit(AgentEvent::ModelTextDelta {
                text: format!("t{i}"),
            })
            .unwrap();
        }
        assert_eq!(sink.events().len(), 3, "try_emit 仍必须进内存");
        let early = std::fs::read_to_string(&journal).unwrap_or_default();
        assert!(
            early.is_empty(),
            "try_emit 是流式快路径，不得写盘；实际 {early:?}"
        );

        for i in 0..2 {
            sink.emit(AgentEvent::RoundStarted {
                round: i as u32 + 1,
            })
            .await
            .unwrap();
        }
        let text = std::fs::read_to_string(&journal).expect("emit 必须落盘");
        let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 2, "每事件一行 JSON：{text}");
        let first: AgentEvent = serde_json::from_str(lines[0]).expect("journal 行是事件 JSON");
        assert!(
            matches!(first, AgentEvent::RoundStarted { round: 1 }),
            "{first:?}"
        );
        assert!(
            matches!(first, AgentEvent::RoundStarted { .. }),
            "journal 只含 emit 过的事件"
        );
        assert_eq!(sink.events().len(), 5, "emit 也必须进内存");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 正常走完一次派发 ⇒ `.md` 存在、`.live.jsonl` 已删。
    #[tokio::test]
    async fn journal_removed_after_transcript_written() {
        use ys_model::MockModel;
        use ys_tools_web::FetchedDir;

        static COUNTER: AtomicU64 = AtomicU64::new(20);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "yushan_journal_finish_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let model = MockModel::new("m");
        model.push_text("子 agent 的结论");
        let subagents = base.join("subagents");
        let dir = Arc::new(SubagentsDir::at(subagents.clone(), false));
        let runner = AppSubagentRunner::new(
            Some(Arc::new(model)),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            String::new(),
            "explore prompt".to_string(),
            RunLimits::new(2),
            Duration::from_secs(30),
            base.clone(),
            WebConfig::offline(FetchedDir::Temp(base.join("fetched"))),
            dir,
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        );
        let out = run_child(&runner, "查 X", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(out.stop_reason, StopReason::Completed);

        let artifact = out.artifact.expect("应落盘转录");
        assert!(Path::new(&artifact).exists(), "转录应存在: {artifact}");
        let leftovers: Vec<PathBuf> = std::fs::read_dir(&subagents)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains(".live.jsonl"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "正常收尾必须删掉 journal，残留: {leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// journal 里的超长 `ToolResult` 正文截到 4 KiB，且必须在**字符边界**上截断。
    #[tokio::test]
    async fn journal_truncates_large_tool_results() {
        let base = unique_subagent_test_dir("journal_truncate");
        let dir = SubagentsDir::at(base.join("subagents"), false);
        let seq = next_seq();
        let journal = dir.journal_path(seq);
        let mut sink = JournalingSink::new(&dir, seq);

        // 「测」占 3 字节，总长刻意让 4 KiB 边界落在字符中间。
        let content = "测".repeat(3000);
        let full_len = content.len();
        sink.emit(AgentEvent::ToolResult {
            id: ToolCallId("c1".into()),
            result: ToolResult::text(content, false),
        })
        .await
        .unwrap();

        let text = std::fs::read_to_string(&journal).expect("journal 应落盘");
        let line: AgentEvent = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        let AgentEvent::ToolResult { result, .. } = line else {
            panic!("应是 ToolResult");
        };
        assert!(result.content.len() < full_len, "正文必须被截断");
        let body = result
            .content
            .split("…[truncated")
            .next()
            .expect("有截断标记就有正文");
        assert!(
            body.len() <= JOURNAL_MAX_TOOL_RESULT_BYTES as usize,
            "截断后正文（不含标记）不得超过上限：{}",
            body.len()
        );
        assert!(
            !body.is_empty() && body.chars().all(|c| c == '测'),
            "截断必须落在字符边界"
        );
        assert!(
            result.content.contains("…[truncated") && result.content.contains("bytes]"),
            "必须带丢弃字节数标记：{}",
            &result.content[result.content.len().saturating_sub(40)..]
        );
        // 内存里的副本保持完整（journal 截断只影响落盘）。
        let in_memory = sink.events();
        let AgentEvent::ToolResult { result, .. } = &in_memory[0] else {
            panic!("应是 ToolResult");
        };
        assert_eq!(result.content.len(), full_len, "body 截断不得影响内存副本");

        // 流式增量不进盘（防御性：即使将来它们走 `emit`）。
        let before = std::fs::read_to_string(&journal).unwrap().len();
        sink.emit(AgentEvent::ModelTextDelta { text: "tok".into() })
            .await
            .unwrap();
        sink.emit(AgentEvent::ModelThinkingDelta {
            text: "think".into(),
        })
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&journal).unwrap().len(),
            before,
            "流式增量必须跳过 journal"
        );
        assert_eq!(sink.events().len(), 3, "跳过写盘但仍要进内存");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 触顶后停写，只留**一条** `{"truncated":true}` 标记行。
    #[tokio::test]
    async fn journal_stops_at_size_limit() {
        let base = unique_subagent_test_dir("journal_limit");
        let dir = SubagentsDir::at(base.join("subagents"), false);
        let seq = next_seq();
        let journal = dir.journal_path(seq);
        const LIMIT: u64 = 512;
        let mut sink = JournalingSink::with_limit(&dir, seq, LIMIT);

        for round in 1..=200u32 {
            sink.emit(AgentEvent::RoundStarted { round }).await.unwrap();
        }

        let text = std::fs::read_to_string(&journal).expect("journal 应落盘");
        assert!(
            (text.len() as u64) <= LIMIT + JOURNAL_TRUNCATED_MARKER.len() as u64,
            "不得超过上限太多：{} 字节，上限 {LIMIT}",
            text.len()
        );
        assert!(text.ends_with(JOURNAL_TRUNCATED_MARKER), "末尾必须有标记行");
        assert_eq!(
            text.matches(JOURNAL_TRUNCATED_MARKER.trim_end()).count(),
            1,
            "标记行只能写一次：{text}"
        );
        assert_eq!(sink.events().len(), 200, "触顶只停写盘，内存照收");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// journal 没开成 ⇒ 诊断必须说 `journal 不可用` 不得给假线索；journal 有字节且 `.md` 写不成 ⇒ journal 留存。
    #[tokio::test]
    async fn journal_kept_when_transcript_write_fails() {
        // ① 派发路径：`.md` 写不进去（目录位置被普通文件占住）⇒ journal 也开不成。
        let base = unique_subagent_test_dir("journal_kept");
        let blocker = base.join("not-a-directory");
        std::fs::write(&blocker, "file blocks create_dir_all").unwrap();
        let dir = Arc::new(SubagentsDir::at(blocker.join("subagents"), false));
        let model = ys_model::MockModel::new("m");
        model.push_text("写失败也要留 journal");
        let runner = test_runner(model, &base, dir, RunLimits::new(2));
        let out = run_child(&runner, "写失败", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(out.artifact, None, "转录必须写失败");
        let diagnostic = out.diagnostic.expect("写失败必须有诊断");
        assert!(
            diagnostic.contains("转录写入失败"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("journal 不可用"),
            "journal 没开成时必须如实说不可用：{diagnostic}"
        );
        // 这个场景里 journal 根本没开成 ⇒ 诊断必须如实说不可用，不能给出一个空路径。
        assert!(
            !diagnostic.contains(".live.jsonl"),
            "不得给出一个不存在的现场路径：{diagnostic}"
        );

        // ② 直接路径：journal 能开、`.md` 写不成（同名位置被目录占位）⇒ journal 不被删。
        let base2 = unique_subagent_test_dir("journal_kept2");
        let dir2 = SubagentsDir::at(base2.join("subagents"), false);
        std::fs::create_dir_all(&dir2.path).unwrap();
        let seq = next_seq();
        let mut sink = JournalingSink::new(&dir2, seq);
        sink.emit(AgentEvent::RoundStarted { round: 1 })
            .await
            .unwrap();
        let journal = dir2.journal_path(sink.seq());
        assert!(journal.exists(), "emit 之后 journal 必须存在");
        // 目录占住 `.md` 的位置 ⇒ `std::fs::write` 失败。
        std::fs::create_dir_all(dir2.transcript_path(sink.seq())).unwrap();
        assert!(
            dir2.finish_transcript("body", sink.seq()).is_err(),
            "`.md` 位置被目录占住时必须报错"
        );
        assert!(
            journal.exists(),
            "转录写失败时不得删 journal：{}",
            journal.display()
        );
        assert!(
            std::fs::read_to_string(&journal)
                .unwrap()
                .contains("RoundStarted"),
            "journal 内容必须完整保留"
        );

        drop(sink);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    /// [`push_journal_location`] 的另一支：journal 真有字节时诊断**必须**给出可用的路径。
    #[test]
    fn journal_location_reported_only_when_bytes_exist() {
        let path = std::path::Path::new("/tmp/example_journal.live.jsonl");
        let shown = path.display().to_string();

        // 有字节 ⇒ 必须给路径，排障者要能顺着它找到现场。
        let mut kept = Vec::new();
        push_journal_location(&mut kept, path, true);
        assert_eq!(kept.len(), 1, "一次调用只追加一条细节：{kept:?}");
        assert!(
            kept[0].contains("journal 位于"),
            "journal 有字节时必须给出路径：{kept:?}"
        );
        assert!(
            kept[0].contains(&shown),
            "诊断必须带上真实路径 {shown}：{kept:?}"
        );

        // 没字节 ⇒ 如实说不可用，且不得漏出路径。
        let mut gone = Vec::new();
        push_journal_location(&mut gone, path, false);
        assert_eq!(gone.len(), 1, "一次调用只追加一条细节：{gone:?}");
        assert!(
            gone[0].contains("journal 不可用"),
            "journal 没字节时必须如实说不可用：{gone:?}"
        );
        assert!(
            !gone[0].contains(&shown),
            "不得给出一个不存在的现场路径 {shown}：{gone:?}"
        );
        assert!(
            !gone[0].contains("journal 位于"),
            "没现场时不得说已留存：{gone:?}"
        );
    }

    /// `create_new` 防 pid 复用：目标 journal 已存在时换号，绝不追加。
    #[tokio::test]
    async fn journal_never_appends_to_existing_file() {
        let base = unique_subagent_test_dir("journal_create_new");
        let dir = SubagentsDir::at(base.join("subagents"), false);
        std::fs::create_dir_all(&dir.path).unwrap();

        // 预置上一次崩溃的现场。
        let seq = next_seq();
        let squatted = dir.journal_path(seq);
        std::fs::write(&squatted, "{\"old\":\"crash scene\"}\n").unwrap();

        let mut sink = JournalingSink::new(&dir, seq);
        assert_ne!(sink.seq(), seq, "碰撞必须换号");
        let adopted = dir.journal_path(sink.seq());
        assert_ne!(adopted, squatted);

        sink.emit(AgentEvent::RoundStarted { round: 1 })
            .await
            .unwrap();
        let old = std::fs::read_to_string(&squatted).unwrap();
        assert_eq!(old, "{\"old\":\"crash scene\"}\n", "旧现场不得被追加");
        let fresh = std::fs::read_to_string(&adopted).expect("新 journal 应落盘");
        assert!(fresh.contains("RoundStarted"), "新文件装新事件：{fresh}");
        assert!(!fresh.contains("crash scene"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancel_cause_prioritizes_parent_and_only_marks_cancelled() {
        assert_eq!(
            cancel_cause(&StopReason::Cancelled, false, false),
            Some(CancelCause::Unknown)
        );
        assert_eq!(
            cancel_cause(&StopReason::Cancelled, false, true),
            Some(CancelCause::ChildBudget)
        );
        assert_eq!(
            cancel_cause(&StopReason::Cancelled, true, true),
            Some(CancelCause::ParentTurnCancelled),
            "父取消优先于同时到点的子预算"
        );
        assert_eq!(cancel_cause(&StopReason::MaxRounds, true, true), None);
        assert_eq!(cancel_cause(&StopReason::Completed, false, false), None);
    }

    #[test]
    fn diagnostic_is_single_line_bounded_and_utf8_safe() {
        let clean = render_diagnostic("stop_reason=cancelled\r\ncause=x\u{7}\telapsed_ms=12");
        assert!(clean.starts_with(DIAGNOSTIC_PREFIX), "{clean}");
        assert!(clean.ends_with(']'), "{clean}");
        assert!(
            !clean.chars().any(char::is_control),
            "控制字符必须替换成空格：{clean:?}"
        );
        assert!(clean.contains("stop_reason=cancelled"), "{clean:?}");
        assert!(clean.contains("cause=x"), "{clean:?}");
        assert!(clean.contains("elapsed_ms=12"), "{clean:?}");

        let long = format!("stop_reason=cancelled error={}", "中".repeat(600));
        let truncated = render_diagnostic(&long);
        assert!(
            truncated.starts_with(DIAGNOSTIC_PREFIX),
            "截断后仍须保留前缀"
        );
        assert!(
            truncated.len() <= MAX_DIAGNOSTIC_BYTES,
            "诊断 {} bytes 超上限",
            truncated.len()
        );
        assert!(truncated.ends_with("..."), "截断标记必须是 ASCII ...");
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    #[test]
    fn run_diagnostic_has_cause_only_for_cancelled() {
        let cancelled = run_diagnostic(
            &StopReason::Cancelled,
            Some(CancelCause::ParentTurnCancelled),
            17,
            &[],
        )
        .unwrap();
        assert!(cancelled.contains("stop_reason=cancelled"));
        assert!(cancelled.contains("cause=parent-turn-cancelled"));
        assert!(cancelled.contains("elapsed_ms=17"));

        let max_rounds = run_diagnostic(&StopReason::MaxRounds, None, 23, &[]).unwrap();
        assert!(max_rounds.contains("stop_reason=max-rounds"));
        assert!(!max_rounds.contains("cause="));
        assert!(max_rounds.contains("elapsed_ms=23"));
        assert_eq!(run_diagnostic(&StopReason::Completed, None, 1, &[]), None);
    }

    /// 故障（provider 错误）**不得**被归成取消 —— 这是 `Failed` 变体存在的理由（否则诊断行写作 `stop_reason=cancelled cause=unknown`，自相矛盾）。
    #[test]
    fn failed_is_not_reported_as_cancellation() {
        let failed = run_diagnostic(
            &StopReason::Failed,
            None,
            341_923,
            &["error=model provider error: SSE stream error".to_string()],
        )
        .expect("故障必须有诊断");

        assert!(
            failed.contains("stop_reason=failed"),
            "故障必须标成 failed，实际: {failed}"
        );
        assert!(
            !failed.contains("stop_reason=cancelled"),
            "故障不得伪装成取消，实际: {failed}"
        );
        assert!(
            !failed.contains("cause="),
            "故障不是取消 ⇒ 不得有取消归因，实际: {failed}"
        );
        // 错误文本必须保留 —— 它是追查的唯一线索。
        assert!(failed.contains("SSE stream error"), "实际: {failed}");

        // 归因函数本身也必须守住这条：非取消一律 `None`。
        for cancelled in [false, true] {
            assert_eq!(
                cancel_cause(&StopReason::Failed, cancelled, cancelled),
                None,
                "Failed 在任何取消状态下都不得有 cause"
            );
        }
        // 对照：真取消仍有归因（防止上面的断言被“恒 None”洗白）。
        assert_eq!(
            cancel_cause(&StopReason::Cancelled, true, false),
            Some(CancelCause::ParentTurnCancelled)
        );
    }

    /// **端到端锁住 `Err` 分支**：直接构造 `StopReason::Failed` 的用例抓不到「`Err` 分支写回 `Cancelled`」，必须驱动 `ChildTask::execute`。
    #[tokio::test]
    async fn provider_error_surfaces_as_failed_not_cancelled() {
        use ys_model::{ModelError, ModelEventSink, ModelRequest, ModelResponse};
        use ys_tools_web::FetchedDir;

        /// 恒返回 provider 错误 —— 模拟流中断（`reason_class=stream`）。
        struct FailingModel;
        #[async_trait]
        impl Model for FailingModel {
            fn model_id(&self) -> &str {
                "failing"
            }
            async fn complete(
                &self,
                _request: ModelRequest,
                _sink: &mut dyn ModelEventSink,
            ) -> Result<ModelResponse, ModelError> {
                Err(ModelError::Provider(
                    "SSE stream error: error decoding response body \
                     (streaming already began; not retried)"
                        .to_string(),
                ))
            }
        }

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "yushan_subagent_failed_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let dir = Arc::new(SubagentsDir::at(base.join("subagents"), false));
        let web = WebConfig::offline(FetchedDir::Temp(base.join("fetched")));
        let runner = AppSubagentRunner::new(
            Some(Arc::new(FailingModel)),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            "你是子 agent".to_string(),
            "explore prompt".to_string(),
            RunLimits::new(3),
            Duration::from_secs(30),
            base.clone(),
            web,
            dir,
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        );

        let out = run_child(&runner, "查 X", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(
            out.stop_reason,
            StopReason::Failed,
            "provider 错误必须归成 Failed"
        );

        let diag = out.diagnostic.expect("必须留诊断");
        assert!(
            diag.contains("stop_reason=failed"),
            "诊断必须标 failed，实际: {diag}"
        );
        assert!(
            !diag.contains("stop_reason=cancelled"),
            "不得伪装成取消，实际: {diag}"
        );
        assert!(
            !diag.contains("cause="),
            "故障不是取消 ⇒ 无取消归因，实际: {diag}"
        );
        assert!(
            diag.contains("SSE stream error"),
            "必须保留错误文本: {diag}"
        );

        // 失败时不得伪装成“有产出”。
        assert!(out.summary.is_empty(), "失败不得编摘要: {:?}", out.summary);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// **流中断重试真的救回了任务**：先断一次再成功 ⇒ 最终 `Completed`（子输出不进用户屏幕，故丢弃部分输出重发是安全的）。
    #[tokio::test]
    async fn stream_interrupt_is_retried_and_task_survives() {
        use ys_model::MockModel;

        let base = unique_subagent_test_dir("stream_retry");
        let model = MockModel::new("m");
        // 第一次断流（模拟 SSE 截断），第二次成功。
        model.push_stream_interrupted(
            "SSE stream error: error decoding response body \
             (streaming already began; not retried)",
        );
        model.push_text("重试后成功产出");

        let dir = Arc::new(SubagentsDir::at(base.join("artifacts"), false));
        // `new` 无条件开启重试 ⇒ 直接用它验证产品路径。
        let runner = test_runner(model, &base, dir, RunLimits::new(3));

        let out = run_child(&runner, "查 X", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(
            out.stop_reason,
            StopReason::Completed,
            "流中断应被重试救回，不能整段失败（diagnostic={:?}）",
            out.diagnostic
        );
        assert!(
            out.summary.contains("重试后成功产出"),
            "重试后的产出必须进摘要，实际: {}",
            out.summary
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 重试是**有界的**：防止无限重试把持续故障放大成 token 黑洞。
    #[tokio::test]
    async fn stream_interrupt_retry_is_bounded() {
        use ys_model::MockModel;

        let base = unique_subagent_test_dir("stream_retry_bounded");
        let model = MockModel::new("m");
        model.push_stream_interrupted("SSE stream error: first");
        model.push_stream_interrupted("SSE stream error: second");
        model.push_text("不应到达这里");

        let dir = Arc::new(SubagentsDir::at(base.join("artifacts"), false));
        let runner = test_runner(model, &base, dir, RunLimits::new(3));

        let out = run_child(&runner, "查 X", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(
            out.stop_reason,
            StopReason::Failed,
            "额度用尽后必须如实失败，不能无限重试"
        );
        assert!(!out.summary.contains("不应到达这里"));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 默认**关闭** —— TUI / `-p` 的行为必须逐字节不变（重发已开始的流会让用户眼前文本重复）。
    #[test]
    fn stream_retry_default_is_off() {
        assert_eq!(
            RunLimits::default().stream_interrupt_retries,
            0,
            "主会话（TUI / -p）不得重启已开始的流"
        );
        assert_eq!(RunLimits::new(5).stream_interrupt_retries, 0);
    }

    #[tokio::test]
    async fn transcript_prefers_event_result_when_session_was_budget_elided() {
        use ys_session::Session;

        let id = ToolCallId("call-big".into());
        let original = (0..60)
            .map(|i| {
                if i == 50 {
                    "ORIGINAL_TOOL_RESULT_MARKER".to_string()
                } else {
                    format!("line {i:03}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let message = ys_core::Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: id.clone(),
                content: original.clone(),
                is_error: true,
            }],
        };
        let degraded = ys_loop::elide_message(&message).expect("60 行结果应触发回合预算降级");
        let degraded_text = match &degraded.content[0] {
            ContentBlock::ToolResult { content, .. } => content,
            _ => unreachable!(),
        };
        assert!(degraded_text.contains(ys_loop::ELIDED_MARKER));
        assert!(!degraded_text.contains("ORIGINAL_TOOL_RESULT_MARKER"));

        let mut session = MemorySession::new();
        session.append(degraded).await.unwrap();
        let mut raw = HashMap::new();
        raw.insert(id.clone(), original);
        let body = transcript_body(&session, &raw, &[], &StopReason::Completed, None, 9, None);
        assert!(body.contains("[tool_result id=call-big is_error=true]"));
        assert!(
            body.contains("ORIGINAL_TOOL_RESULT_MARKER"),
            "必须写事件中的原始工具结果：{body}"
        );
        assert!(!body.contains(ys_loop::ELIDED_MARKER));
        assert!(body.contains("stop_reason=completed"));
        assert!(body.contains("elapsed_ms=9"));
    }

    struct RecordingModel {
        id: String,
        responses: Mutex<VecDeque<ys_model::ModelResponse>>,
        requests: Mutex<Vec<ys_model::ModelRequest>>,
        delay: Duration,
    }

    impl RecordingModel {
        fn new(id: &str) -> Self {
            Self {
                id: id.to_string(),
                responses: Mutex::new(VecDeque::new()),
                requests: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
            }
        }

        fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        fn push_tool_call(&self, id: &str, name: &str, arguments: serde_json::Value) -> &Self {
            self.responses
                .lock()
                .unwrap()
                .push_back(ys_model::ModelResponse {
                    message: ys_core::Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ToolCallId(id.to_string()),
                            name: name.to_string(),
                            arguments,
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: ys_model::FinishReason::ToolCalls,
                });
            self
        }

        fn push_text(&self, text: &str) -> &Self {
            self.responses
                .lock()
                .unwrap()
                .push_back(ys_model::ModelResponse {
                    message: ys_core::Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: text.to_string(),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason: ys_model::FinishReason::Stop,
                });
            self
        }

        fn requests(&self) -> Vec<ys_model::ModelRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Model for RecordingModel {
        fn model_id(&self) -> &str {
            &self.id
        }

        async fn complete(
            &self,
            request: ys_model::ModelRequest,
            _sink: &mut dyn ys_model::ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            self.requests.lock().unwrap().push(request);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            Ok(self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("RecordingModel 响应队列已耗尽"))
        }
    }

    fn request_has_elided_tool_result(request: &ys_model::ModelRequest) -> bool {
        request.messages.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult { content, .. }
                        if content.contains(ys_loop::ELIDED_MARKER)
                )
            })
        })
    }

    fn unique_subagent_test_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(100);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_subagent_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 测试构造：`model` 按值传入（异步派发的后台任务要 `'static`）。
    fn test_runner(
        model: impl Model + 'static,
        base: &std::path::Path,
        dir: Arc<SubagentsDir>,
        limits: RunLimits,
    ) -> AppSubagentRunner<'static> {
        test_runner_with_budget(model, base, dir, limits, Duration::from_secs(30))
    }

    /// 同 [`test_runner`]，但 `model` 已包成 `Arc`（`RecordingModel` 含 `Mutex` ⇒ 不可 Clone）。
    fn test_runner_arc(
        model: Arc<dyn Model>,
        base: &std::path::Path,
        dir: Arc<SubagentsDir>,
        limits: RunLimits,
    ) -> AppSubagentRunner<'static> {
        use ys_tools_web::FetchedDir;
        AppSubagentRunner::new(
            Some(model),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            "child prompt".to_string(),
            "explore prompt".to_string(),
            limits,
            Duration::from_secs(30),
            base.to_path_buf(),
            WebConfig::offline(FetchedDir::Temp(base.join("fetched"))),
            dir,
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        )
    }

    fn test_runner_with_budget(
        model: impl Model + 'static,
        base: &std::path::Path,
        dir: Arc<SubagentsDir>,
        limits: RunLimits,
        child_budget: Duration,
    ) -> AppSubagentRunner<'static> {
        test_runner_with_parent(model, base, dir, limits, child_budget, None)
    }

    /// 父边界源**经构造期注入**：与生产路径一致（app 层把同一份 `Arc` 同时给 `make_runner` 与 `AgentPorts`）。
    fn test_runner_with_parent(
        model: impl Model + 'static,
        base: &std::path::Path,
        dir: Arc<SubagentsDir>,
        limits: RunLimits,
        child_budget: Duration,
        parent_boundary: Option<Arc<dyn BoundarySource>>,
    ) -> AppSubagentRunner<'static> {
        test_runner_with_parent_and_results(model, base, dir, limits, child_budget, parent_boundary)
    }

    /// 同 [`test_runner_with_parent`]，但显式给出投递表（异步派发用例需要拿到同一份）。
    fn test_runner_with_parent_and_results(
        model: impl Model + 'static,
        base: &std::path::Path,
        dir: Arc<SubagentsDir>,
        limits: RunLimits,
        child_budget: Duration,
        parent_boundary: Option<Arc<dyn BoundarySource>>,
    ) -> AppSubagentRunner<'static> {
        use ys_tools_web::FetchedDir;

        AppSubagentRunner::new(
            Some(Arc::new(model)),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            "child prompt".to_string(),
            "explore prompt".to_string(),
            limits,
            child_budget,
            base.to_path_buf(),
            WebConfig::offline(FetchedDir::Temp(base.join("fetched"))),
            dir,
            Arc::new(UsageTotals::default()),
            parent_boundary,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        )
    }

    /// 直接驱动子 agent 的完整执行路径（不 spawn、不等投递表回来，要的就是返回值本身）；`Err` = 启动失败。
    async fn run_child(
        runner: &AppSubagentRunner<'_>,
        prompt: &str,
        model: Option<&str>,
        mode: SubagentMode,
    ) -> Result<SubagentOutcome, String> {
        let def = runner.plan_for(&mode)?;
        let effective_model = model.or_else(|| def.as_ref().and_then(|d| d.model.as_deref()));
        let resolved = runner.resolve_model(
            effective_model,
            def.as_ref().and_then(|d| d.effort.as_deref()),
        )?;
        runner.take_dispatch_slot()?;
        let child_limits = runner.child_limits_for(effective_model, mode.clone());
        Ok(runner
            .child_task(
                resolved,
                child_limits,
                runner.live.enter().await,
                mode,
                Arc::new(QueueBoundarySource::new()),
            )
            .execute(prompt.to_string())
            .await)
    }

    /// **A5 回归钉（D3）**：父级封顶必须对子 agent 生效 —— 子模型声明 1M 也不得绕过。
    #[test]
    fn child_limits_for_uses_effective_window_not_declared() {
        let base = unique_subagent_test_dir("child_limits_effective");
        let path = base.join("config.toml");
        std::fs::write(
            &path,
            "context_cap_tokens = 200000\n\n[context_window]\nsmall-sub = 128000\n",
        )
        .unwrap();

        let mut config = {
            let _guard = crate::test_env::env_lock();
            crate::config::Config::blank()
        };
        config.model = "parent-model".into();
        config.load_user_config(&path);

        let mut parent_limits = RunLimits::default();
        parent_limits.context_window = 200_000;
        let runner = AppSubagentRunner::new(
            None,
            Some(&config),
            Arc::new(Mutex::new(HashMap::new())),
            "child prompt".to_string(),
            "explore prompt".to_string(),
            parent_limits,
            Duration::from_secs(30),
            base.clone(),
            WebConfig::offline(ys_tools_web::FetchedDir::Temp(base.join("fetched"))),
            Arc::new(SubagentsDir::at(base.join("subagents"), false)),
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        );

        assert_eq!(
            runner
                .child_limits_for(Some("MiniMax-M3"), SubagentMode::General)
                .context_window,
            200_000,
            "子模型声明 1M 也必须被父级显式 cap 封住"
        );
        assert_eq!(
            runner
                .child_limits_for(None, SubagentMode::General)
                .context_window,
            200_000,
            "不指定模型时继承父窗口"
        );
        assert_eq!(
            runner
                .child_limits_for(Some("small-sub"), SubagentMode::General)
                .context_window,
            128_000,
            "低于 cap 的子模型保持自身声明值"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// **explore 有界**：轮数取 `min(EXPLORE_MAX_ROUNDS)`；⚠️ **断言用字面量而非常量**，否则「把 16 改回 8」静默通过。
    #[test]
    fn explore_child_limits_cap_rounds_but_general_is_unchanged() {
        let base = unique_subagent_test_dir("explore_rounds");
        let dir = Arc::new(SubagentsDir::at(base.join("subagents"), false));
        let mut limits = RunLimits::default();
        // 必须 > explore 上限，否则 `min` 与直接赋值不可区分。
        limits.max_rounds = 40;
        limits.context_window = 200_000;
        // 生产侧发下来的就是 60（`DEFAULT_SOFT_ROUND_ADVICE_AT`）：不设则 min 无从区分。
        limits.soft_round_advice_at = 60;

        let runner = test_runner(RecordingModel::new("m"), &base, dir, limits.clone());

        assert_eq!(
            runner
                .child_limits_for(None, SubagentMode::Explore)
                .max_rounds,
            16,
            "不指定模型时 explore 轮数也必须有界（锚点：预算 16 轮）"
        );
        assert_eq!(
            runner
                .child_limits_for(Some("any-model"), SubagentMode::Explore)
                .max_rounds,
            16,
            "指定模型时 explore 轮数也必须有界（锚点：预算 16 轮）"
        );

        let general = runner.child_limits_for(None, SubagentMode::General);
        assert_eq!(general.max_rounds, 40, "general 必须保留父的轮数配置");
        assert_eq!(
            general.context_window, 200_000,
            "general 的其余字段必须逐字沿用父值"
        );

        // explore 必须**同时**配上收卷轮与墙钟：撞上限时让模型整理已有结果而不是直接切断（实测最后一条 assistant 消息往往只是一句过渡语）。
        let explore = runner.child_limits_for(None, SubagentMode::Explore);
        assert_eq!(
            explore.wall_clock,
            Some(EXPLORE_WALL_CLOCK),
            "explore 必须带墙钟预算"
        );
        assert_eq!(
            explore.final_report_prompt.as_deref(),
            Some(EXPLORE_FINAL_REPORT_PROMPT),
            "explore 必须带收卷提示"
        );
        assert_eq!(
            explore.final_report_grace, EXPLORE_FINAL_REPORT_GRACE,
            "explore 必须给收卷轮留宽限，否则临界点进入的收卷轮会白跑"
        );

        // general **不得**继承这三项：那是 explore 的有界语义，不是通用行为。
        assert_eq!(general.wall_clock, None, "general 不得被加上墙钟预算");
        assert_eq!(
            general.final_report_prompt, None,
            "general 不得被加上收卷提示"
        );

        // **软提醒不得继承父级 60**（> 硬上限 16 ⇒ 永不触发）：explore 必须压到小于 16 的阈值。
        assert_eq!(
            explore.soft_round_advice_at, EXPLORE_SOFT_ROUND_ADVICE_AT,
            "explore 软提醒阈值必须小于硬上限"
        );
        // 字面量锤死：写成 10 也不能悄悄变成 12。
        assert_eq!(explore.soft_round_advice_at, 10, "explore 软提醒阈值锚点");
        assert!(
            explore.soft_round_advice_at < explore.max_rounds as usize,
            "阈值必须小于硬上限，否则永不触发"
        );
        // general 仍继承父值（继承语义不得被 explore 的压缩污染）。
        assert_eq!(
            general.soft_round_advice_at, 60,
            "general 必须继承父的软提醒阈值"
        );

        // 父配置更紧时，explore 不得把阈值**放宽**；父值为 0（关闭）必须保持关闭。
        let mut tighter_limits = RunLimits::default();
        tighter_limits.soft_round_advice_at = 3;
        let tighter_runner = test_runner(
            RecordingModel::new("m3"),
            &base,
            Arc::new(SubagentsDir::at(base.join("subagents-soft"), false)),
            tighter_limits,
        );
        assert_eq!(
            tighter_runner
                .child_limits_for(None, SubagentMode::Explore)
                .soft_round_advice_at,
            3,
            "父值更低时必须取父值（min 语义）"
        );
        let mut off_limits = RunLimits::default();
        off_limits.soft_round_advice_at = 0;
        let off_runner = test_runner(
            RecordingModel::new("m4"),
            &base,
            Arc::new(SubagentsDir::at(base.join("subagents-off"), false)),
            off_limits,
        );
        assert_eq!(
            off_runner
                .child_limits_for(None, SubagentMode::Explore)
                .soft_round_advice_at,
            0,
            "0 = 关闭，explore 不得把它打开"
        );

        // 父配置更紧时，explore 不得把轮数**放大**。
        limits.max_rounds = 3;
        let tighter = test_runner(
            RecordingModel::new("m2"),
            &base,
            Arc::new(SubagentsDir::at(base.join("subagents-tight"), false)),
            limits,
        );
        assert_eq!(
            tighter
                .child_limits_for(None, SubagentMode::Explore)
                .max_rounds,
            3,
            "父配置更低时必须取父值（min 语义）"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// **explore 墙钟有界**：与父预算取 `min`；`general` 保持父预算。
    #[tokio::test]
    async fn explore_child_budget_caps_wall_clock_but_general_keeps_parent() {
        let base = unique_subagent_test_dir("explore_budget");
        let limits = RunLimits::default();
        let parent_budget = Duration::from_secs(600);

        let runner = test_runner_with_budget(
            RecordingModel::new("m"),
            &base,
            Arc::new(SubagentsDir::at(base.join("subagents"), false)),
            limits.clone(),
            parent_budget,
        );
        let explore = runner.child_task(
            Arc::new(RecordingModel::new("child-e")),
            limits.clone(),
            runner.live.enter().await,
            SubagentMode::Explore,
            Arc::new(QueueBoundarySource::new()),
        );
        assert_eq!(
            explore.child_budget, EXPLORE_WALL_CLOCK,
            "explore 必须把墙钟压到预算上限"
        );
        let general = runner.child_task(
            Arc::new(RecordingModel::new("child-g")),
            limits.clone(),
            runner.live.enter().await,
            SubagentMode::General,
            Arc::new(QueueBoundarySource::new()),
        );
        assert_eq!(
            general.child_budget, parent_budget,
            "general 必须逐字沿用父预算"
        );

        // 父预算更紧时，explore 不得把墙钟**放大**。
        let tight_budget = Duration::from_secs(60);
        let tighter = test_runner_with_budget(
            RecordingModel::new("m2"),
            &base,
            Arc::new(SubagentsDir::at(base.join("subagents-tight"), false)),
            limits.clone(),
            tight_budget,
        );
        let explore_tight = tighter.child_task(
            Arc::new(RecordingModel::new("child-t")),
            limits,
            tighter.live.enter().await,
            SubagentMode::Explore,
            Arc::new(QueueBoundarySource::new()),
        );
        assert_eq!(
            explore_tight.child_budget, tight_budget,
            "父预算更低时必须取父值（min 语义）"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// **异步派发的核心**：`spawn` 立刻返回句柄，完成后结果作为 `Boundary::Deferred` **自动推进父边界源**（不需要 poll）。
    #[tokio::test]
    async fn spawn_pushes_deferred_result_without_polling() {
        use std::sync::Arc as StdArc;

        use ys_model::MockModel;
        use ys_protocol::QueueBoundarySource;

        let base = unique_subagent_test_dir("spawn_deferred");
        std::fs::create_dir_all(&base).unwrap();

        let model = MockModel::new("m");
        model.push_text("ASYNC-SUMMARY-MARKER");
        let sink = StdArc::new(QueueBoundarySource::new());
        // 结果落点每回合绑定（生产路径同形）；守卫活到用例末。
        let results = StdArc::new(PendingResults::default());
        let _binding = results.bind(sink.clone(), "s1");

        let runner = AppSubagentRunner::new(
            Some(Arc::new(model)),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            "child prompt".to_string(),
            "explore prompt".to_string(),
            RunLimits::new(3),
            Duration::from_secs(30),
            base.clone(),
            WebConfig::offline(ys_tools_web::FetchedDir::Temp(base.join("fetched"))),
            Arc::new(SubagentsDir::at(base.join("artifacts"), false)),
            Arc::new(UsageTotals::default()),
            Some(sink.clone()),
            results,
            Arc::new(LiveSubagents::default()),
        )
        // 会话槽必须与上面的 `bind` 一致：否则结果归到空 id，进不了本用例的落点。
        .with_session(ys_tool::SessionSlot::new("s1"));

        // ① `spawn` 立刻返回（不等子 agent 跑完）。
        let started = Instant::now();
        let handle = runner
            .spawn("查一下", "探查", None, SubagentMode::General, None)
            .await
            .expect("应能启动");
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "spawn 必须立刻返回（实际 {:?}）",
            started.elapsed()
        );
        assert_eq!(
            handle, "sa0.1",
            "首个句柄应为 sa0.1（本 runner 未绑回合 ⇒ turn=0）"
        );

        // ② 等后台任务把结果推进边界源（轮询 `take`，最多 5 秒）。
        let mut got = None;
        for _ in 0..250 {
            if let Some(b) = sink.take() {
                got = Some(b);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let Some(Boundary::Deferred { handle, message }) = got else {
            panic!("完成后必须自动推进一条 Boundary::Deferred（不需要 poll）");
        };
        assert_eq!(handle, "sa0.1", "Deferred 必须带产出它的句柄");

        // ③ 正文含子 agent 的摘要。
        let text: String = message
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            text.contains("ASYNC-SUMMARY-MARKER"),
            "Deferred 正文应包含子 agent 的摘要，实际：{text}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn app_runner_transcript_contains_full_tool_trace() {
        use ys_model::MockModel;

        let base = unique_subagent_test_dir("full_trace");
        std::fs::write(base.join("note.txt"), "NOTE_FROM_TOOL\n").unwrap();
        let model = MockModel::new("m");
        model.push_tool_call("read", serde_json::json!({"path": "note.txt"}));
        model.push_text("FULL_TRACE_FINAL_TEXT_MARKER");
        let dir = Arc::new(SubagentsDir::at(base.join("artifacts"), false));
        let runner = test_runner(model, &base, dir, RunLimits::new(4));

        let out = run_child(&runner, "读文件", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(out.stop_reason, StopReason::Completed);
        assert_eq!(out.diagnostic, None);
        let artifact = out.artifact.expect("应写转录");
        let body = std::fs::read_to_string(artifact).unwrap();
        assert!(body.contains("[tool_use id=mock-read name=read]"), "{body}");
        assert!(body.contains("\"path\": \"note.txt\""), "{body}");
        assert!(
            body.contains("[tool_result id=mock-read is_error=false]"),
            "{body}"
        );
        assert!(body.contains("NOTE_FROM_TOOL"), "{body}");
        assert!(
            body.contains("FULL_TRACE_FINAL_TEXT_MARKER"),
            "Text 块原文必须保留：{body}"
        );
        assert!(body.contains("## 运行\nstop_reason=completed\n"));
        assert!(body.contains("elapsed_ms="));
        assert!(body.contains("diagnostic=(none)"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn app_runner_turn_budget_elides_session_but_transcript_keeps_raw_result() {
        let base = unique_subagent_test_dir("turn_budget_raw");
        let big = (0..60)
            .map(|i| {
                if i == 50 {
                    "ORIGINAL_TURN_BUDGET_MARKER".to_string()
                } else {
                    format!("line {i:03}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(base.join("big.txt"), big).unwrap();
        std::fs::write(base.join("small.txt"), "SECOND_TOOL_RESULT\n").unwrap();

        let model = Arc::new(RecordingModel::new("recording"));
        model
            .push_tool_call("call-big", "read", serde_json::json!({"path": "big.txt"}))
            .push_tool_call(
                "call-small",
                "read",
                serde_json::json!({"path": "small.txt"}),
            )
            .push_text("TURN_BUDGET_FINAL_TEXT_MARKER");
        let mut limits = RunLimits::new(5);
        limits.max_turn_tool_result_tokens = 1;
        let dir = Arc::new(SubagentsDir::at(base.join("artifacts"), false));
        let runner = test_runner_arc(model.clone(), &base, dir, limits);

        let out = run_child(&runner, "预算回归", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(out.stop_reason, StopReason::Completed);
        let requests = model.requests();
        assert_eq!(requests.len(), 3, "两批工具后应发生第三次模型请求");
        assert!(
            request_has_elided_tool_result(&requests[2]),
            "第二次工具结果落盘后，下一次模型请求必须看到被 turn budget 降级的结果"
        );

        let artifact = out.artifact.expect("应写转录");
        let body = std::fs::read_to_string(artifact).unwrap();
        assert!(
            body.contains("ORIGINAL_TURN_BUDGET_MARKER"),
            "落盘转录必须保留事件里的原始 ToolResult：{body}"
        );
        assert!(
            !body.contains(ys_loop::ELIDED_MARKER),
            "落盘转录不得使用已被预算改写的会话正文：{body}"
        );
        assert!(body.contains("TURN_BUDGET_FINAL_TEXT_MARKER"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn app_runner_later_tool_result_with_same_id_wins_in_transcript() {
        let base = unique_subagent_test_dir("duplicate_id");
        std::fs::write(base.join("first.txt"), "FIRST_DUP_RESULT\n").unwrap();
        std::fs::write(base.join("second.txt"), "SECOND_DUP_RESULT\n").unwrap();
        let model = RecordingModel::new("recording");
        model
            .push_tool_call("call-dup", "read", serde_json::json!({"path": "first.txt"}))
            .push_tool_call(
                "call-dup",
                "read",
                serde_json::json!({"path": "second.txt"}),
            )
            .push_text("DUPLICATE_ID_FINAL_TEXT");
        let dir = Arc::new(SubagentsDir::at(base.join("artifacts"), false));
        let runner = test_runner(model, &base, dir, RunLimits::new(5));

        let out = run_child(&runner, "重复 id", None, SubagentMode::General)
            .await
            .unwrap();
        let body = std::fs::read_to_string(out.artifact.expect("应写转录")).unwrap();
        assert!(
            !body.contains("FIRST_DUP_RESULT"),
            "同 id 的较早 ToolResult 应被后到值覆盖：{body}"
        );
        assert_eq!(
            body.matches("SECOND_DUP_RESULT").count(),
            2,
            "两个同 id 会话块都应使用后到的原始结果：{body}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// provider 错误（`Run` 返回 `Err`）⇒ `Failed` + **无**取消归因；保留错误文本的清洗与诊断长度上限。
    #[tokio::test]
    async fn app_runner_run_error_is_failed_without_cause_and_sanitized() {
        use ys_model::MockModel;

        let base = unique_subagent_test_dir("run_error");
        let model = MockModel::new("m");
        // 排两次：产品路径会重试 1 次（`AppSubagentRunner::new` 无条件开启），只排一次会让重试时空队列 panic。
        model.push_error("provider failed\nsecond line\r\u{7}");
        model.push_error("provider failed\nsecond line\r\u{7}");
        let dir = Arc::new(SubagentsDir::at(base.join("artifacts"), false));
        let runner = test_runner(model, &base, dir, RunLimits::new(2));

        let out = run_child(&runner, "失败", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(
            out.stop_reason,
            StopReason::Failed,
            "provider 错误必须是故障"
        );
        let diagnostic = out.diagnostic.expect("Run Err 必须有诊断");
        assert!(diagnostic.starts_with(DIAGNOSTIC_PREFIX));
        assert!(diagnostic.contains("stop_reason=failed"));
        assert!(
            !diagnostic.contains("cause="),
            "故障不是取消 ⇒ 不得有取消归因: {diagnostic}"
        );
        assert!(diagnostic.contains("elapsed_ms="));
        assert!(diagnostic.contains("provider failed second line"));
        assert!(!diagnostic.chars().any(char::is_control));
        assert!(diagnostic.len() <= MAX_DIAGNOSTIC_BYTES);

        let artifact = out.artifact.expect("即使 Run Err 也应尽量写转录");
        let body = std::fs::read_to_string(artifact).unwrap();
        assert!(
            !body.contains("cause=unknown"),
            "转录不得带取消归因: {body}"
        );
        assert!(body.contains("diagnostic=[diagnostic: stop_reason=failed"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn app_runner_write_failure_is_reported_in_diagnostic() {
        use ys_model::MockModel;

        let base = unique_subagent_test_dir("write_failure");
        let blocker = base.join("not-a-directory");
        std::fs::write(&blocker, "file blocks create_dir_all").unwrap();
        let model = MockModel::new("m");
        model.push_text("WRITE_FAILURE_SUMMARY_MARKER");
        let runner = test_runner(
            model,
            &base,
            Arc::new(SubagentsDir::at(blocker, false)),
            RunLimits::new(2),
        );

        let out = run_child(&runner, "写失败", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(out.stop_reason, StopReason::Completed);
        assert_eq!(out.artifact, None);
        assert!(
            out.summary.contains("WRITE_FAILURE_SUMMARY_MARKER"),
            "写失败不得吞掉已有摘要：{}",
            out.summary
        );
        assert!(out.summary.contains("## 文件"));
        let diagnostic = out.diagnostic.expect("写失败必须产生诊断");
        assert!(diagnostic.starts_with(DIAGNOSTIC_PREFIX));
        assert!(diagnostic.contains("stop_reason=completed"));
        assert!(diagnostic.contains("转录写入失败"));
        assert!(!diagnostic.contains("cause="));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn app_runner_parent_cancellation_wins_over_child_budget() {
        use ys_model::MockModel;

        let base = unique_subagent_test_dir("parent_cancel");
        let parent = Arc::new(QueueBoundarySource::new());
        parent.push(Boundary::Abort);
        let model = MockModel::new("must-not-run");
        let dir = Arc::new(SubagentsDir::at(base.join("artifacts"), false));
        // 父边界源经**构造期**注入 —— 与生产路径一致（app 层把同一份 `Arc` 给 `make_runner` 与 `AgentPorts`）。
        let runner = test_runner_with_parent(
            model,
            &base,
            dir,
            RunLimits::new(2),
            Duration::from_secs(30),
            Some(parent.clone()),
        );

        let out = run_child(&runner, "取消", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(out.stop_reason, StopReason::Cancelled);
        let diagnostic = out.diagnostic.expect("取消必须有诊断");
        assert!(diagnostic.contains("cause=parent-turn-cancelled"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn app_runner_watchdog_child_budget_is_attributed() {
        let base = unique_subagent_test_dir("child_budget");
        std::fs::write(base.join("note.txt"), "note\n").unwrap();
        let model = RecordingModel::new("slow-child").with_delay(Duration::from_millis(40));
        model.push_tool_call(
            "budget-read",
            "read",
            serde_json::json!({"path": "note.txt"}),
        );
        let dir = Arc::new(SubagentsDir::at(base.join("artifacts"), false));
        let runner = test_runner_with_budget(
            model,
            &base,
            dir,
            RunLimits::new(2),
            Duration::from_millis(5),
        );

        let out = run_child(&runner, "子预算", None, SubagentMode::General)
            .await
            .unwrap();
        assert_eq!(out.stop_reason, StopReason::Cancelled);
        let diagnostic = out.diagnostic.expect("子预算取消必须有诊断");
        assert!(
            diagnostic.contains("cause=child-budget"),
            "真实 watchdog 应归因为子预算：{diagnostic}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn app_runner_parent_cancel_wins_when_watchdog_budget_also_expires() {
        let base = unique_subagent_test_dir("parent_and_budget");
        std::fs::write(base.join("note.txt"), "note\n").unwrap();
        let model = RecordingModel::new("slow-child").with_delay(Duration::from_millis(80));
        model.push_tool_call(
            "budget-read",
            "read",
            serde_json::json!({"path": "note.txt"}),
        );
        let parent = Arc::new(QueueBoundarySource::new());
        let dir = Arc::new(SubagentsDir::at(base.join("artifacts"), false));
        let runner = test_runner_with_parent(
            model,
            &base,
            dir,
            RunLimits::new(2),
            Duration::from_millis(5),
            Some(parent.clone()),
        );

        let cancel_parent = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            parent.push(Boundary::Abort);
        };
        let (out, ()) = tokio::join!(
            run_child(&runner, "父取消", None, SubagentMode::General),
            cancel_parent
        );
        let out = out.unwrap();
        assert_eq!(out.stop_reason, StopReason::Cancelled);
        let diagnostic = out.diagnostic.expect("取消必须有诊断");
        assert!(
            diagnostic.contains("cause=parent-turn-cancelled"),
            "父取消与子预算都到点时父取消优先：{diagnostic}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
    /// 摘要抢救的三条回退路径，按信息密度排序（删掉工具结果那条等于丢掉整场探索）。
    #[tokio::test]
    async fn transcript_summary_falls_back_to_tool_results() {
        use ys_core::{ContentBlock, Message, Role, ToolCallId};

        fn text_msg(role: Role, text: &str) -> Message {
            Message {
                role,
                content: vec![ContentBlock::Text { text: text.into() }],
            }
        }
        fn tool_msg(content: &str) -> Message {
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: ToolCallId("t1".into()),
                    content: content.into(),
                    is_error: false,
                }],
            }
        }

        // ① `final_message` 优先：它就是模型整理好的报告。
        let mut session = MemorySession::new();
        session.append(text_msg(Role::User, "task")).await.unwrap();
        session
            .append(tool_msg("FINDING: a.rs:1 — x"))
            .await
            .unwrap();
        let final_msg = text_msg(Role::Assistant, "REPORT");
        assert_eq!(
            transcript_summary(&session, Some(&final_msg)),
            "REPORT",
            "有 final_message 时直接用它"
        );

        // ② 无 final_message ⇒ 会话里最后一条带正文的 assistant 消息。
        session
            .append(text_msg(Role::Assistant, "EARLIER TEXT"))
            .await
            .unwrap();
        assert_eq!(
            transcript_summary(&session, None),
            "EARLIER TEXT",
            "无 final_message 时回退到最后一条正文"
        );

        // ③ 只有工具结果（正文全空）⇒ 必须从工具结果里抢救 —— 这正是撞轮数上限的典型形态。
        let mut silent = MemorySession::new();
        silent.append(text_msg(Role::User, "task")).await.unwrap();
        silent
            .append(tool_msg("FINDING: a.rs:1 — x"))
            .await
            .unwrap();
        let rescued = transcript_summary(&silent, None);
        assert!(
            rescued.contains("FINDING: a.rs:1 — x"),
            "无正文时必须从工具结果抢救；实际 {rescued:?}"
        );
    }

    /// 在跑的子 agent 必须能带上**模型给的那句主题**出现在「谁在跑」快照里。
    #[test]
    fn live_labels_reports_handle_and_label() {
        let handles = SubagentHandles::default();
        let own = Arc::new(QueueBoundarySource::new());
        handles.register("sa1.1", own.clone(), Arc::from("查日志"));

        assert_eq!(
            handles.live_labels(),
            vec![("sa1.1".to_string(), Arc::from("查日志"))],
            "快照必须同时给出 handle 与它登记时的 label"
        );
    }

    /// 生死判据只有 `target` 能否 upgrade（不能改回强引用，否则收尾的子 agent 永远「在跑」）。
    #[test]
    fn live_labels_drops_finished_subagent() {
        let handles = SubagentHandles::default();
        let first = Arc::new(QueueBoundarySource::new());
        let second = Arc::new(QueueBoundarySource::new());
        handles.register("sa1.1", first.clone(), Arc::from("读配置"));
        handles.register("sa1.2", second.clone(), Arc::from("查日志"));

        // ① 一个子 agent 收尾（它的边界源被 drop）⇒ 只剩另一个。
        drop(first);
        assert_eq!(
            handles.live_labels(),
            vec![("sa1.2".to_string(), Arc::from("查日志"))],
            "已收尾的子 agent 不得出现在快照里"
        );

        // ② 全部收尾 ⇒ 快照为空，而不是留下挂着旧 label 的幽灵条目。
        drop(second);
        assert!(
            handles.live_labels().is_empty(),
            "全部收尾后快照必须为空；实际 {:?}",
            handles.live_labels()
        );
    }

    /// 设计要求「谁在跑」只有一个真值：label 与 handle 分两张表会拼出「活着的 handle 配已收尾的主题」。
    #[test]
    fn live_labels_and_live_handles_agree_on_keys() {
        let handles = SubagentHandles::default();
        let first = Arc::new(QueueBoundarySource::new());
        let second = Arc::new(QueueBoundarySource::new());
        let third = Arc::new(QueueBoundarySource::new());
        handles.register("sa1.1", first.clone(), Arc::from("读配置"));
        handles.register("sa1.2", second.clone(), Arc::from("查日志"));
        handles.register("sa1.3", third.clone(), Arc::from("看测试"));

        // 中间那个先收尾：既测「都还在」以外的情形，也测键集合而非位置对齐。
        drop(second);
        let from_labels: Vec<String> = handles
            .live_labels()
            .iter()
            .map(|(handle, _)| handle.clone())
            .collect();
        assert_eq!(
            from_labels,
            handles.live_handles(),
            "两张快照的键集合必须恒等（同一张表）"
        );
        assert_eq!(
            from_labels,
            vec!["sa1.1".to_string(), "sa1.3".to_string()],
            "已收尾的 sa1.2 两边都不得出现"
        );
    }

    /// 只记录 `spawn` 收到的 `label` 的假派发器 —— 验证接线，不跑子 agent。
    struct SpyRunner {
        seen_label: Arc<Mutex<Option<String>>>,
    }

    impl SubagentRunner for SpyRunner {
        fn spawn(
            &self,
            _prompt: &str,
            label: &str,
            _model: Option<&str>,
            _mode: SubagentMode,
            _boundary: Option<&dyn BoundarySource>,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
            let label = label.to_string();
            let seen = Arc::clone(&self.seen_label);
            Box::pin(async move {
                *seen.lock().unwrap() = Some(label);
                Ok("sa1.1".to_string())
            })
        }

        fn send(&self, _handle: &str, _message: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// `subagent_list` 的正文：空时说「没在跑」，非空时逐个列出 handle + label，并提示「先催促再重派」。
    #[test]
    fn roster_body_lists_running_subagents_and_says_so_when_empty() {
        struct Roster(Vec<(String, String)>);
        impl SubagentRunner for Roster {
            fn live(&self) -> Vec<(String, String)> {
                self.0.clone()
            }
        }

        let empty = roster_body(&Roster(Vec::new()));
        assert!(
            empty.contains("当前没有在跑的子 agent"),
            "空清单必须明确说「没在跑」，不能返回空串让模型猜；实际 {empty:?}"
        );

        let two = roster_body(&Roster(vec![
            ("sa1.1".to_string(), "读配置".to_string()),
            ("sa2.3".to_string(), "查日志".to_string()),
        ]));
        assert!(
            two.contains("sa1.1: 读配置") && two.contains("sa2.3: 查日志"),
            "清单必须同时给出 handle 与 label；实际 {two:?}"
        );
        assert!(
            two.contains("2 个子 agent"),
            "条数要明写，模型看数字就能判断是不是自己派的那批；实际 {two:?}"
        );
        assert!(
            two.contains("subagent_send"),
            "清单旁必须指出「已有覆盖就去 steer」，否则等于只给数据不给结论；实际 {two:?}"
        );
    }

    /// `subagent_list` 工具的本体：从注册表读到在跑的 agent，收尾后自动清空。
    #[tokio::test]
    async fn list_tool_reports_the_live_registry() {
        use std::sync::atomic::AtomicU32;
        use ys_protocol::QueueBoundarySource;

        let base = unique_subagent_test_dir("live_roster");
        let handles = Arc::new(SubagentHandles::default());
        let own = Arc::new(QueueBoundarySource::new());
        handles.register("sa1.1", own.clone(), Arc::from("U1 骨架"));

        let runner = AppSubagentRunner::new(
            None,
            None,
            Arc::new(Mutex::new(HashMap::new())),
            "child prompt".to_string(),
            "explore prompt".to_string(),
            RunLimits::new(3),
            Duration::from_secs(30),
            base.clone(),
            WebConfig::offline(ys_tools_web::FetchedDir::Temp(base.join("fetched"))),
            Arc::new(SubagentsDir::at(base.join("artifacts"), false)),
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        )
        .with_handles(handles)
        .with_turn(Arc::new(AtomicU32::new(1)));

        let ctx =
            ToolContext::new(None, PathBuf::from("."), PathBuf::from(".")).with_subagent(&runner);
        let body = SubagentListTool::new()
            .call(serde_json::json!({}), ctx)
            .await
            .expect("空参调用必须成功")
            .content;
        assert!(
            body.contains("sa1.1: U1 骨架") && body.contains("1 个子 agent"),
            "工具输出必须来自真实注册表（不是另拼一份）；实际 {body:?}"
        );

        drop(own);
        let ctx =
            ToolContext::new(None, PathBuf::from("."), PathBuf::from(".")).with_subagent(&runner);
        let body = SubagentListTool::new()
            .call(serde_json::json!({}), ctx)
            .await
            .expect("空参调用必须成功")
            .content;
        assert!(
            body.contains("当前没有在跑的子 agent"),
            "子 agent 收尾后清单必须随注册表一起清空；实际 {body:?}"
        );
    }

    /// 入参主题必须**逐字**交给 runner，缺失即报错（空串则侧栏全是空 label）。
    #[tokio::test]
    async fn subagent_async_tool_passes_description_as_label() {
        let seen_label = Arc::new(Mutex::new(None));
        let runner = SpyRunner {
            seen_label: seen_label.clone(),
        };
        let ctx =
            ToolContext::new(None, PathBuf::from("."), PathBuf::from(".")).with_subagent(&runner);
        let tool = SubagentAsyncTool::new();

        let result = tool
            .call(
                serde_json::json!({"description": "探索认证流程", "prompt": "看 auth.rs"}),
                ctx,
            )
            .await;
        assert!(result.is_ok(), "带齐字段的调用必须成功：{result:?}");
        assert_eq!(
            seen_label.lock().unwrap().as_deref(),
            Some("探索认证流程"),
            "description 必须逐字透传给 spawn 的 label 形参"
        );

        // 缺 `description` ⇒ `InvalidInput`，绝不静默降级成空 label（侧栏「无标题项」）。
        let ctx =
            ToolContext::new(None, PathBuf::from("."), PathBuf::from(".")).with_subagent(&runner);
        let err = tool
            .call(serde_json::json!({"prompt": "看 auth.rs"}), ctx)
            .await
            .expect_err("缺 description 必须 Err");
        assert!(
            matches!(err, ToolError::InvalidInput(_)),
            "缺必填主题应是 InvalidInput；实际 {err:?}"
        );
    }

    /// 合成角色定义（不落盘）：`agent:"reviewer"` 子表过滤与冲突判据用。
    fn role_def_for_test(name: &str, tools: Option<Vec<&str>>, model: Option<&str>) -> RoleDef {
        RoleDef {
            name: name.to_string(),
            label: name.to_string(),
            description: format!("{name} role"),
            tools: tools.map(|list| list.into_iter().map(str::to_string).collect()),
            model: model.map(str::to_string),
            effort: None,
            prompt: format!("You are the {name}."),
            path: PathBuf::from(format!("/tmp/roles/{name}/AGENT.md")),
            scope: crate::skills::Scope::Project,
        }
    }

    /// **M3 / M5**：`agent:"reviewer"` 的子表 == 基础 11 元按允许集过滤（保序子序列），且**永无**追加段。
    #[test]
    fn custom_agent_child_toolset_is_filtered_base_without_appended() {
        use ys_tools_web::FetchedDir;

        let _guard = crate::test_env::env_lock();
        let base = unique_subagent_test_dir("custom_child_tools");
        let web = || WebConfig::offline(FetchedDir::Temp(base.join("fetched")));
        let def = role_def_for_test("reviewer", Some(vec!["read", "ls", "grep"]), None);

        let tools = child_tools(
            &SubagentMode::custom("reviewer"),
            Some(&def),
            None,
            &base,
            web(),
            &ys_tools_basic::Exec::unsandboxed(),
            ys_tool::READ_RESULT_BUDGET_BYTES,
        );
        let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
        assert_eq!(
            names,
            vec!["read", "grep", "ls"],
            "allow 集过滤必须保序（基础表顺序的保序子序列，M3/M4）"
        );
        for n in crate::toolset::APPENDED_TOOL_NAMES {
            assert!(
                !names.iter().any(|x| x == n),
                "自定义角色子表永无追加段名字 {n}；实际 {names:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// **M6**：未知角色派发 fail-closed —— `plan_for` 返回 `Err`，**绝不**静默回退 general。
    #[test]
    fn custom_agent_unknown_name_is_err_not_general() {
        let base = unique_subagent_test_dir("custom_unknown");
        let model = Arc::new(RecordingModel::new("rec"));
        let runner = AppSubagentRunner::new(
            Some(model),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            "child prompt".to_string(),
            "explore prompt".to_string(),
            RunLimits::new(2),
            Duration::from_secs(30),
            base.clone(),
            WebConfig::offline(ys_tools_web::FetchedDir::Temp(base.join("fetched"))),
            Arc::new(SubagentsDir::at(base.join("artifacts"), false)),
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        );

        let err = runner
            .plan_for(&SubagentMode::custom("nope"))
            .expect_err("未知角色必须 Err");
        assert!(err.contains("nope"), "Err 正文必须点名未知角色：{err}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 工具 `model` 参数与角色定义 `model` 同时给出且不同 ⇒ `Err`（两个真值只留一个）。
    #[tokio::test]
    async fn custom_agent_model_conflict_is_err() {
        let base = unique_subagent_test_dir("custom_model_conflict");
        let model = Arc::new(RecordingModel::new("rec"));
        let def = role_def_for_test("reviewer", None, Some("role-model"));
        let roles: Arc<Vec<RoleDef>> = Arc::new(vec![def]);
        let runner = AppSubagentRunner::new(
            Some(model),
            None,
            Arc::new(Mutex::new(HashMap::new())),
            "child prompt".to_string(),
            "explore prompt".to_string(),
            RunLimits::new(2),
            Duration::from_secs(30),
            base.clone(),
            WebConfig::offline(ys_tools_web::FetchedDir::Temp(base.join("fetched"))),
            Arc::new(SubagentsDir::at(base.join("artifacts"), false)),
            Arc::new(UsageTotals::default()),
            None,
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        )
        .with_roles(
            roles,
            crate::skills::catalogue(Vec::new(), crate::skills::Budget::default()),
        );

        let err = runner
            .spawn(
                "查一下",
                "label",
                Some("tool-model"),
                SubagentMode::custom("reviewer"),
                None,
            )
            .await
            .expect_err("双真值冲突必须 Err");
        assert!(err.contains("冲突"), "Err 正文必须点明模型冲突：{err}");

        let _ = std::fs::remove_dir_all(&base);
    }
}
