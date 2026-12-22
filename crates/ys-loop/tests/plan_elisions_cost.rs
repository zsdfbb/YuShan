//! U2 / M4 成本断言：`plan_elisions` 只维护残量、不复制整条历史（独立测试二进制，分配器不污染 lib 单测）。

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use ys_core::{ContentBlock, Message, Role};
use ys_loop::{plan_elisions, tool_result_tokens};

/// 计数分配器：累积 `alloc` / `realloc` 请求的字节数。
struct Counting;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

// SAFETY: 全部转发给 `System`，只在前后加一次原子加。
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATED.fetch_add(new_size, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// 4 KiB 的 `ToolResult` 正文（64 行 × 64 字节，超过头部预算 ⇒ 可降级）。
fn body_4k() -> String {
    (0..64)
        .map(|i| format!("line {i:03} ...................................................."))
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_result(id: usize, content: String) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: ys_core::ToolCallId(format!("c{id}")),
            content,
            is_error: false,
        }],
    }
}

/// 本文件两条度量用例串行化：计数器是进程级的。
static MEASURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 调用期间的分配字节数。
fn bytes_during(f: impl FnOnce()) -> usize {
    let _guard = MEASURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let before = ALLOCATED.load(Ordering::SeqCst);
    f();
    ALLOCATED.load(Ordering::SeqCst) - before
}

/// 16 条 4 KiB 工具结果：`to_vec` 版运行期至少要复制 64 KiB，残量版只分配计划表。
fn history() -> Vec<Message> {
    (0..16).map(|i| tool_result(i, body_4k())).collect()
}

/// U2 / M4（成本）：区间只有最新一条 ⇒ 立刻 break，分配量与历史长度无关。
#[test]
fn plan_elisions_cost_is_independent_of_history_len() {
    let msgs = history();
    let last = msgs.len() - 1;
    let mut plan = Vec::new();
    let bytes = bytes_during(|| {
        // 区间 = 最后一条，循环首轮即因「最新恒受保护」退出 ⇒ 不降级、不复制历史。
        plan = plan_elisions(&msgs, last, 1);
    });
    assert!(plan.is_empty(), "最新一条永不降级：{plan:?}");
    assert!(
        bytes < 16 * 1024,
        "plan_elisions 不得复制整条历史：一次空计划就分配了 {bytes} 字节"
    );
}

/// U2 / M4（成本）：只差一点预算 ⇒ 只降一条，分配量不得包含「整条历史的副本」。
#[test]
fn plan_elisions_cost_of_a_single_elision() {
    let msgs = history();
    let total = tool_result_tokens(&msgs[1..]);
    let mut plan = Vec::new();
    let bytes = bytes_during(|| {
        // 预算只差 1 token ⇒ 降掉最旧一条即压进预算，随即收工。
        plan = plan_elisions(&msgs, 1, total - 1);
    });
    assert_eq!(plan, vec![1], "前置：只需降最旧一条");
    assert!(
        bytes < 64 * 1024,
        "plan_elisions 不得复制整条历史：降 1 条就分配了 {bytes} 字节"
    );
}
