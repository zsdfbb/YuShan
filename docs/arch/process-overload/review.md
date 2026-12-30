# 进程数过载 — 设计质量分析

> 日期：2026-12-30 ｜ 对象：[`design.md`](design.md) 与 [`adr-process-pool.md`](adr-process-pool.md) ｜ 上下文：[`context.md`](context.md)

## 结论（2026-12-30 回写）

设计已按下列建议修订，红灯项清零，可进入 Phase 2：

- macOS 直通子进程收尸权：异步直通归 tokio，写回 `ExitStatus` 并归还名额；同步直通与沙箱归 reactor（`design.md` §3.4）。
- `background.rs` 裸 pid 路径列入改动清单与 T9（`design.md` §3.5、§5）。
- 验收按路径分列：内核通知路径断言无 Z 状态僵尸，降级路径只断言名额不泄漏（`design.md` §3.7、I5）。
- reactor 失活：注册失败启动期硬错 `ReactorUnavailable { errno }`；panic 保护性 `Drop` 唤醒全部等待者并返回 `ReactorLost`（`design.md` §3.9、T15）。
- errno 类型化穿透单列跨 crate 提交（`design.md` §4）。
- 子 agent 记本独立成类型、共享同一 `Arc`，不进池状态机（`design.md` §2、§7）。
- 放弃严格 FIFO，释放唤醒任一等待者（`design.md` §3.3、§7）。
- 保留同步 `Condvar` 桥：`background.rs:555` 的 `spawn_sync` 在同步上下文调用，不占 tokio worker；与异步路径共用队列与摘链逻辑（`design.md` §3.3）。

下面各节保留审核当时发现的问题原貌，便于追溯修订依据。

## 各维度判断

| 维度 | 判断 | 结论 |
|---|---|---|
| 可行性 | 黄 | 内核机制成熟，但 Linux 收尸权上移与 errno 类型化穿透的改动面被低估；macOS `EVFILT_PROC` 与 `tokio::process::Child` 存在收尸权冲突 |
| 可维护性 | 黄 | 模块形状克制，但「收尸权唯一」与现有 background 注册表、超时/插话路径的契约尚未对齐 |
| 可理解性 | 绿 | 配置、回显、数据流、不变量、测试矩阵完整，读者可直接说出装在哪、怎么工作 |
| 性能与可靠性 | 黄 | 内核通知归还正确解决了管道 EOF 拖住名额的问题，但 reactor 单点与降级路径的故障模式未写清 |
| 简洁性与反过度设计 | 黄 | 主体无多余抽象，但存在两处可简化项与一处机制重复 |

## 可行性

**绿的部分**：Linux `pidfd_open` + `epoll` + `waitid(P_PIDFD)`、macOS `EVFILT_PROC`/`NOTE_EXIT` 都是成熟内核能力；侵入式 FIFO 等待队列与取消摘链有 Tokio Semaphore 的既有实践；`killpg` 直调在 `ys-seabox` Linux 侧已有先例（`crates/ys-seabox/src/linux/mod.rs:435`）。

**黄的部分**：

1. **macOS 直通子进程的收尸权冲突**：`Child::Plain` 是 `tokio::process::Child`（`adapters/tools-basic/src/launch.rs:63`），tokio 自己注册了 `SIGCHLD`/kqueue 并会 `waitpid`。设计说「reactor 是唯一收尸者，`Child` 三种子进程改为读槽状态」，但直通路径下 tokio 仍可能先收尸，reactor 的 `waitpid(pid, WNOHANG)` 拿到 `ECHILD`。设计写了 `ECHILD` 照常归还名额，却没有说明**退出状态从哪里来**：若 tokio 已收走，槽里没有 `ExitStatus`，`Child::wait` 读不到真实退出码。这是可行性缺口，不是小细节。
2. **Linux `wait_pid` 与 `direct_fork_pid` 在 PID namespace 下不同**：`LinuxChild` 的 `wait_pid` 是 namespace init 的 pid（`crates/ys-seabox/src/linux/mod.rs:293,382`），而设计把名额绑在 `direct_fork_pid`；两者在 pid-ns 开启时是同一个，但 `kill_pid` 是 `business_host_pid`（`:430`），需要明确三者关系，否则清理路径会与名额槽脱钩。
3. **errno 类型化穿透范围被低估**：`spawn_sandbox` 当前把 `ys_seabox::Sandbox::spawn` 的 anyhow 错误 `.map_err(|e| e.to_string())`（`launch.rs:638`），macOS 侧又用 `.with_context(...)` 包住 `cmd.spawn()`（`crates/ys-seabox/src/macos/imp.rs:232`）。要让 `raw_os_error()` 穿透，必须改 `ys-seabox` 的 `SandboxImpl::spawn` 返回类型或加一个错误链下探函数，这已超出「一个模块」的改动面。设计把它写成局部改动，评估偏乐观。

## 可维护性

**模块边界清晰**：`process_pool` 纯 std、不碰沙箱、不持有 Tokio 类型；`Exec` 统一取名额；六类派生点签名不变。删除测试通过——删掉它，六类派生点与旁路各自要复制计数与等待，复杂性分散。

**未对齐的契约**：

- `background.rs` 的 `BgHandle::kill_blocking` / `kill_async` / `reap` 直接持有裸 pid 并调 `kill_group(self.pid)` 与 `child.try_wait()`（`adapters/tools-basic/src/background.rs:149,162,991,999`）。若收尸权上移，这些路径必须改为经槽状态读退出码；否则 reactor 与 `reap` 会争抢收尸。设计只提了 `Child` 三种子进程，漏了后台注册表的裸 pid 路径。
- `bash.rs` 的插话路径先杀组再取回已捕获输出（`bash.rs:831`），依赖 `terminate` 后 `out_task` 排空；若 reactor 在 `killpg` 后立刻收尸，`Child` 的退出状态可读但管道仍可能未排空，这个语义要保持，设计已说「reactor 不接管业务输出」，但测试矩阵没有覆盖这条。

## 可理解性

绿。§1 先给了配置键、工具回显、接口请求与回显、一次过载走查，删掉 §6/§7 仍能说清做成什么样子。术语与 `docs/CONTEXT.md` 一致，未引入新领域概念。

## 性能与可靠性

**主判据合理**：名额池并发峰值可测，系统任务数撞顶与 EAGAIN 作旁证。31 × 2.2 MB ≈ 68 MB 的上界估算有实测依据。

**故障模式缺口**：

- reactor 是单点常驻线程；它 panic 或被阻塞会导致名额永不归还、全池饿死。设计没有 reactor 失活检测与恢复策略，也没有说明 epoll/kqueue 注册失败时是 fail-closed 还是降级。
- 降级路径（旧 Linux 内核）只写「退回 `Permit::Drop` 归还」，但没写它与「消除僵尸」验收判据的关系：降级路径下僵尸消除不再有内核保证，验收判据必须按路径分列。

## 简洁性与反过度设计

主体符合最小核心：一个模块、窄接口、无多后端 trait、无配置膨胀。以下三项按收益排序：

1. **可简化：去掉「同步路径 `Condvar` 桥」的独立描述，统一成一种等待机制**。当前设计同时维护 `Condvar`（`spawn_sync`）与 `Waker`（`spawn`）两套等待与摘链逻辑，而 `spawn_sync` 只有一个调用点（`background.rs:555`）。把它改成「同步路径在 `spawn_blocking` 里用与异步相同的 future 等待，或直接用一次性 `Notify`」，可少一套并发取消竞态与测试。风险：`spawn_sync` 若从 tokio worker 调用会占线程，但 `background.rs:555` 的调用点在 `start_with_exec` 同步上下文，需确认是否已在阻塞线程。
2. **可删除：侵入式 FIFO 的「严格 FIFO」要求**。已确认需求是「满时排队、可取消、有超时」，没有公平性约束。侵入式双向链本身仍值得保留（零堆分配、取消 O(1) 摘链），但不必承诺严格 FIFO，释放时唤醒任意一个等待者即可，减少队首摘链补唤醒的并发边界。
3. **可简化：子 agent 记本与名额池的合并方式**。设计把名额、句柄、待投结果塞进 `process_pool`，但 `process_pool` 的职责是「管派生名额」，子 agent 记本是「管在跑子 agent 的两类状态」。合并后一个模块承担两个概念，且 `subagent_list` 的字段投影（`tmp/refactor-candidates-process-overload.md` §2.1）要读池内部槽位。建议把记本作为 `process_pool` 旁边的独立类型，共享同一 `Arc` 但不进池的状态机；对外仍是一个真值，职责更正交。

**删除测试逐项结论**：名额池、reactor、errno 分类、直接系统调用杀组、子 agent 记本五项，删除后各自对应的过载/归因/清单需求都会失败，均非删除候选；上述三项是「可简化」而非「可删除」。

## 风险排序（影响 × 可能性）

| 排序 | 风险 | 影响 | 可能性 |
|---|---|---|---|
| 1 | macOS 直通子进程 tokio 与 reactor 争抢收尸，退出状态丢失 | 高 | 高 |
| 2 | background 注册表裸 pid 路径漏改，reactor 与 `reap` 争抢 | 高 | 高 |
| 3 | errno 穿透改动面超出 `process_pool` 一个模块 | 中 | 高 |
| 4 | reactor panic / 注册失败导致全池饿死 | 高 | 中 |
| 5 | 旧内核降级路径下僵尸消除验收不成立 | 中 | 高 |
| 6 | 同步/异步两套等待的取消竞态 | 中 | 中 |

## 改进建议

### 易修复（写进设计即可）

- 明确 macOS 直通子进程的收尸权：要么 reactor 只管 `PlainSync` 与 `Sandbox` 两种子进程、`Plain` 子进程由 tokio 收尸后主动向槽写回 `ExitStatus` 并归还名额；要么直通子进程也改同步 `Command::spawn` 统一收归 reactor。推荐前者，改动小且保留 tokio 异步管道读取。
- 把 `background.rs` 的裸 pid 路径列入改动清单与测试矩阵，断言 `reap` 与 reactor 不争抢收尸。
- 验收判据按路径分列：内核通知路径断言无 Z 状态僵尸；降级路径只断言名额不泄漏。
- 补 reactor 失活处理：注册失败启动时 fail-closed 并给明确提示；reactor 线程 panic 时通过一次性通道唤醒所有等待者并返回 `PoolError::ReactorLost`，不静默饿死。

### 需讨论

- 是否把子 agent 记本从 `process_pool` 内部拆成共享同一 `Arc` 的独立类型（简洁性第 3 项）。
- 是否放弃「严格 FIFO」承诺（简洁性第 2 项）。

### 架构级

- errno 类型化穿透要动 `ys-seabox` 的 `SandboxImpl::spawn` 错误类型或错误链下探，属于跨 crate 接口改动，应在执行计划里单列一个提交，不与名额池混在一起。
