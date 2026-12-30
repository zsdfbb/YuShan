# 插话打断工具 — As-built

## 一句话

用户插话（`Boundary::Steer`）**缩短正在执行的工作**：正在跑的工具在 ≤1 个轮询周期（100ms）
内杀掉进程组，把已产出的输出截断后回喂；同批剩余的串行调用不再执行。`/compact`
（`Boundary::Compact`）仍不打断，等工具跑到自然结束。`Abort` 语义不变。

决策依据见 [ADR-0091](../../adr/0091-steer-interrupts-tool.md)（推翻
[ADR-0064](../../adr/0064-steer-does-not-interrupt.md) 的决策 1）。

## 落点

| 文件 | 现状 |
|---|---|
| `crates/ys-protocol/src/boundary.rs` | `BoundarySource::has_pending_steer()`（默认 `false`）；`QueueBoundarySource` 实现 = 锁内扫队列 `queue.iter().any(is_steer)`，**不消费**、不加字段 |
| `adapters/tools-basic/src/exec.rs` | `Stop` 有 `Steered`；`poll_child` 探 `is_aborted()` → `has_pending_steer()` → `TimedOut`（**顺序即优先级**）；`run_bounded` 的 `stop != Eof` 组杀路径原样覆盖 `Steered` |
| `adapters/tools-basic/src/bash.rs` | `Interrupt::{Abort, Steer}`、`WaitOutcome::Steered { taken }`（阶段 B 命中时随结局带已取走的输出，不得二次 poll `JoinHandle`）；`finish` 分流到 `finish_steered`：`terminate` → `drain_after_kill`（`PIPE_SETTLE` = 2s）→ `steered_result`（`is_error = false`）；输出未取回时附 `STEER_LOST_NOTE`；沙箱拒绝归因在 `exit_code = None` 时凭 `blocked()` 仍生效 |
| `adapters/tools-basic/src/{grep,find}.rs` | `match stop` 有 `Stop::Steered` 臂（notice「搜索被插话打断」）；`killed_by_us` 口径不变 |
| `adapters/tools-basic/src/ocr/mod.rs` | 候选链遇 `Steered` **立即返回**（不再尝试下一个后端）；结果追加 notice；Steered 不判 `silent_failure` |
| `adapters/tools-web/src/net.rs` | `wait_aborted` 同时探 `is_aborted()` 与 `has_pending_steer()` → `FetchError::Aborted`（网络无部分输出） |
| `crates/ys-loop/src/basic.rs` | `skip_reason()`：**串行段与并行段**都查（`is_aborted()` → `has_pending_steer()`），命中则不执行、不发 `ToolCall`；插话跳过结果是 `is_error = false` |
| `apps/ys-agent/src/subagent.rs` | `ChildBoundary::has_pending_steer` **只读 `own`**（父插话不打断子） |
| `crates/ys-tui-coding/src/app.rs` | 文案改「已插话：正在打断当前工具…」；`pending_steer_echo` 让被抑制的回声补一行「已插话：已进入上下文」 |

## 承重的不变量

### 1. `Steer` 的生效点仍是轮边界

工具只**探针**、不 `take()`。`Steer` 仍留在队列里，由 `BasicLoop` 的 `drain_boundary`
在下一个轮边界 append 进会话并 emit `AgentEvent::UserMessage`。

### 2. 探针不消费队列，且只认 `Steer`

`has_pending_steer()` 是锁内扫队列的纯读；`Compact` / `Deferred` / `Abort` 都不置位
（后两者各有自己的通路）。⇒ 队列 `[Compact, Steer]` 取走 `Compact` 后探针**仍为真**
（「`take()` 取空后清位」的写法会在这里错）。

### 3. `Abort` 优先于 `Steer`

`is_aborted()` 先判 ⇒ 同时入队时走 `Stop::Aborted` 而不是 `Steered`。

### 4. 插话打断不是失败

`is_error = false`：模型不该把它当错误重试。`MAX_CONSECUTIVE_ERRORS`（`basic.rs`）
目前是空守卫，本设计不依赖它。

### 5. 子 agent 的探针只看自己那份

`ChildBoundary::has_pending_steer()` = `own.has_pending_steer()`，不透传父 ——
与 `is_aborted()` 的「自己或父」不同，这是刻意的。

## 已知边界

- **`/compact` 会等长工具跑完**（未变）。
- **`!cmd` 直执行不打断**：它不是回合、没有轮边界消费插话（`app_loop.rs` 对 `Steer`
  是 `continue`，`cancel_on_abort_ignores_steer` 锁着该行为）。有专门取消手段：Esc。
- **`PIPE_SETTLE` 到期（2s）仍拿不到输出** ⇒ `drain_after_kill` abort 两个排空任务、
  输出退化为空。只在「组杀后写端仍未关闭」这条推定不可达的分支上生效。
- **超时转后台的竞态**：Steered 前一瞬撞 deadline 已过继后台 ⇒ 后台命令仍通过
  `Deferred` 回投，可接受，不做特殊处理。
- **模型流式输出（Step 6 `complete`）仍不打断** —— 独立后续项。

## 测试

| 测试 | 钉住什么 |
|---|---|
| `boundary::tests::test_has_pending_steer_is_non_destructive` | 探针不消费队列（`len()` 不变、`take()` 仍取回） |
| `boundary::tests::test_has_pending_steer_ignores_other_variants` | 只认 `Steer`（`Compact`/`Deferred`/`Abort` 都不置位） |
| `boundary::tests::test_has_pending_steer_survives_non_steer_take` | 队列 `[Compact, Steer]` 取走 `Compact` 后探针仍为真 |
| `exec::tests::test_run_bounded_steer_mid_run_stops_it` | 插话 ⇒ `Stop::Steered` + 已捕获输出 + 插话留在队列 |
| `exec::tests::test_run_bounded_abort_wins_over_steer` | `Abort` 优先于 `Steer` |
| `exec::tests::test_run_bounded_compact_does_not_stop_it` | `Compact` 不打断 |
| `bash::tests::test_bash_steer_mid_command_stops_it` | 进程组被杀、提前收口、`is_error=false`、输出与两段文案都回喂、插话留在队列 |
| `bash::tests::test_bash_steer_stage_b_keeps_drained_output` | 阶段 B 命中不 panic 且保住阶段 A 已取回的输出 |
| `basic::tests::steer_skips_remaining_serial_calls_in_batch` | 插话已到 ⇒ 同批串行调用不执行、不发 `ToolCall`、配对完整、插话只进会话一次 |
| `basic::tests::steer_skips_parallel_segment_too` | 并行只读段在马行屏障后被插话跳过 |
| `subagent::tests::child_boundary_steer_probe_reads_only_own` | 父插话不打断子；子自己的插话可见 |
| `app::tests::test_note_steered_says_interrupting_then_entered_context` | 两句文案 + 回声到达才说「已进入上下文」 |

变异验证（`scripts/mutation.py steer`，5/5 被抓住）：

1. 探针扫队列时也认 `Deferred`/`Compact` ⇒ `test_has_pending_steer_ignores_other_variants` 红
2. 探针顺带消费队首 ⇒ 两条 `has_pending_steer` 用例红
3. exec 主循环命中探针后仍返回 `Eof` ⇒ `test_run_bounded_steer_mid_run_stops_it` 红
4. `Steered` 结果置 `is_error: true` ⇒ 两条 bash 用例红
5. `skip_reason` 漏掉 steer 分支 ⇒ 两条 ys-loop 用例红

## 与设计的偏差

- 设计 §2 列了 9 个落点，实现时多动了 `scripts/mutation.py`（新增 `steer` 组 + 修一处
  早已失效的 `cancellation 10` 锚点）—— 属于测试基建，不算设计偏离。
- 设计 §1.2 写「`webfetch`/`websearch` 复用既有 `Aborted` 文案」，实现取此法：只改了
  `net.rs::wait_aborted` 的等待条件，文案一字未动。
- 全量测试里 `ys-seabox`（Landlock / namespace）与 `assembly::tests::plan_bash_cannot_write_inside_workspace`
  在本机失败，**基线同样失败**（user namespace / Landlock 不可用的环境问题），与本次改动无关。
