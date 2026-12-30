# 进程数过载 — 架构设计

> 日期：2026-12-30 ｜ 上下文：[`context.md`](context.md) ｜ 决策：[`adr-process-pool.md`](adr-process-pool.md) ｜ 质量分析：[`review.md`](review.md)

## 1. 做成什么样子

一个进程级共享的**进程名额池**管住 ys-agent 及其全部派生树：默认最多 128 个进程（宿主占 1 个，可派生 127 个），可配置、启动期定死；名额满时零轮询排队；内核通知驱动收尸与名额归还，不等输出管道 EOF、不等句柄 drop；杀进程不再派生 shell；启动失败报出真实 errno；在跑子 agent 的三份状态合成一份记本。

**做完之后新增四件东西**：一个名额模块 `process_pool`、`config.toml` 的一个键、改造后的命令启动入口与清理路径、一份在跑子 agent 记本。下面先给它们的真实形状。

### 1.1 配置文件里的键

`~/.yushan/config.toml` 的 `[runtime]` 段，与 `channel_capacity`、`worker_threads`、`result_budget_bytes` 同处：

```toml
[runtime]
max_processes = 128
```

缺省即 128；启动期读入一次后定死，运行期不可变（P1）。设为小于 2 的值时启动期报非法值并回落 128，记一条启动提示。宿主自身在构造名额池时占 1 个，因此实际可派生 `max_processes - 1` 个。

### 1.2 工具结果里看到的回显

名额满时排队，不立即失败。排队超过单次工具预算（默认 300 秒）或被取消时：

```
进程名额已满：等待超过 300 秒（上限 128，含 ys-agent 宿主）
```

系统级 fork 失败时，不再只看到沙箱外壳文案，而是带原始 errno 的可识别类别：

```
启动 sh 失败：资源暂时不可用（os error 35，EAGAIN）
进程名额：当前 127/127，峰值 127；请降低并发或调高 [runtime].max_processes 后重启
```

清理失败不再静默丢弃，写入结构化日志与探针计数：

```
kill_group failed: pid=12345 errno=3 (ESRCH)
```

### 1.3 接口的请求与回显

**装配期请求**（由 `apps/ys-agent` 的装配代码发起，只调一次）：

```rust
let pool = Arc::new(ProcessPool::new(config.runtime.max_processes.unwrap_or(128)));
let exec = Exec::with_process_pool(pool.clone(), ...);
```

**派生请求**（`Exec` 内部统一执行，六类派生点签名不变）：

```rust
// 同步路径：纯 std 阻塞，不占 tokio worker
let permit = pool.acquire(Duration::from_secs(300), &cancel)?;
let child = exec.spawn_sync_with(permit, spec)?; // Permit 移入 Child

// 异步路径：与同步路径共用同一等待原语，由收尸者唤醒
let child = exec.spawn(spec).await?;
```

**成功回显**：`Child` 枚举的每一种子进程句柄都携带 `Permit`；调用方拿不到不带 `Permit` 的子进程句柄。收尸与归还由唯一收尸者完成，不等输出管道 EOF、不等 `Child` 句柄 drop。

**失败回显**（每类失败一条，不静默降级）：

| 情形 | 回显 |
|---|---|
| 名额满且等待超时 | `PoolError::Timeout { capacity, waited }` → 工具结果「进程名额已满」 |
| 名额满且被取消 | `PoolError::Cancelled` → 工具结果「被用户中止」 |
| 系统 fork 失败（EAGAIN/ENOMEM/EMFILE/ENFILE） | `PoolError::ResourceTemporarilyUnavailable { errno }` → 工具结果带原始 errno |
| reactor 注册失败或线程失活 | 启动期 `PoolError::ReactorUnavailable { errno }`；运行期 `PoolError::ReactorLost` 唤醒全部等待者 |
| 杀组失败 | `KillError { errno }` → 结构化日志 + 探针 `cleanup_failures` 计数 |

### 1.4 一次过载场景的走查

1. 用户启动 ys-agent，`[runtime].max_processes = 128` 读入，宿主占 1 个名额，池里剩 127 个。
2. 模型在一轮里连发多条含 shell 循环的 bash 命令；4 个并行工具各自派生子进程，每次派生前先取许可。
3. 127 个许可全部占满，后续派生在侵入式等待队列里零轮询等待；已持有许可的子进程退出瞬间，内核通知收尸并归还名额，唤醒一个等待者继续。
4. 若系统外的进程把内核任务数顶满，fork 返回 EAGAIN：`Permit` 立即归还，工具结果报出「资源暂时不可用（os error 35）」与当前名额读数，不再伪装成沙箱故障。
5. 用户取消工具：清理路径直接系统调用杀进程组，不派生 `sh`；被杀进程退出瞬间归还名额，不留僵尸。
6. 同机另开一个 ys-agent 实例：各自按自己的 128 自限，不共享跨进程名额。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| 1 | 名额池落在 `tools-basic` 的 `process_pool` 模块，纯 std | 零 Tokio 依赖，同步与异步路径共用同一本账 |
| 2 | 许可随子进程句柄 RAII，收尸与归还由唯一收尸者完成 | 进程一变僵尸即归还，不等管道 EOF、不留僵尸 |
| 3 | 按子进程类型划分收尸权：异步直通归 tokio，同步直通与沙箱归 reactor | 避免与 `tokio::process::Child` 争抢 `waitpid` |
| 4 | Linux pidfd+epoll、macOS kqueue 的单一常驻 reactor | 内核通知驱动，零轮询；旧 Linux 内核降级到 `Permit::Drop` |
| 5 | 侵入式等待队列，不承诺严格 FIFO | 零轮询、取消 O(1) 摘除，释放唤醒任一等待者 |
| 6 | `kill_group` 改直接系统调用 | 清理不再派生进程，切断过载正反馈 |
| 7 | 启动失败保留 errno 并分类 | EAGAIN 与命令出错、沙箱拒绝可区分；errno 穿透单列提交 |
| 8 | 子 agent 记本独立成类型、共享同一 `Arc` | 名额池与在跑子 agent 职责正交，仍是一个真值 |
| 9 | 不做 `__fsop` 常驻子进程，不重开 ADR-0102 | 名额闸已止住峰值，常驻的生命周期代价暂不付 |

## 2. 模块划分与职责

| 模块 | 职责 | 不做什么 |
|---|---|---|
| `process_pool`（新增，`tools-basic` 内） | 名额计数、侵入式等待队列、超时与取消、`Permit` RAII、errno 分类、`kill_group` 直接系统调用、退出通知 reactor、reactor 失活检测 | 不碰沙箱策略、不做权限裁决、不持有 Tokio 类型、不等输出管道 EOF、不接管业务输出 |
| `live_subagent_ledger`（新增，`tools-basic` 内，与池共享 `Arc`） | 合并名额凭证、子进程句柄、待投结果为一条在跑子 agent 记录 | 不进池的状态机、不参与名额 CAS |
| `launch.rs` 的 `Exec` | 派生前统一取许可，把 `Permit` 装进 `Child`；异步直通子进程收尸后写回退出状态并归还名额 | 六类派生点签名不变，不各自计数 |
| `proc_group.rs` | 替换为直接系统调用实现，保留异步外壳 | 不再派生 `sh` |
| `ys-seabox` Linux 侧 | 暴露直接 fork 的 pid 注册点；错误链保留 `raw_os_error` | 不自己开/关 pidfd、不自己收尸、不自己归还名额 |
| `background.rs` | 裸 pid 的 `reap` / `kill` 改读槽状态或经 `Exec` 统一收尸 | 不再直接 `waitpid` 与收尸者争抢 |
| `apps/ys-agent/src/config.rs` | `[runtime].max_processes` 解析与启动期定死 | 运行期不重读、不热更新 |
| `apps/ys-agent` 装配处 | 创建唯一 `Arc<ProcessPool>`，注入 `Exec`、宿主 git、worktree、ulimit 探测 | 不创建第二个池 |

## 3. 关键数据流与不变量

1. **宿主名额**：`ProcessPool::new(n)` 内部占用 1 个，`available = n - 1`。宿主不通过 `acquire` 取许可，不存在「宿主忘记还」的问题。
2. **派生前取名额**：六类经 `Exec` 的派生点 + 宿主 git / worktree / ulimit 探测，全部在 `Command::spawn` 或 `libc::fork` 之前调 `acquire`。
3. **统一等待原语**：等待节点以 ID 挂在锁内等待表上，零轮询、取消 O(1) 摘除。满时挂入等待表，释放唤醒任一等待者，不承诺严格 FIFO。**取消源是回合边界源**：`acquire_cancellable` / `acquire_sync_cancellable` 收一个 `Option<&dyn BoundarySource>`，`Abort` 一到即摘链并返回 `PoolError::Cancelled`。等待走**事件唤醒**（`BoundarySource::poll_abort` / `poll_steer`，`QueueBoundarySource` 在 `push` 时唤醒登记者）⇒ Esc / Ctrl-C 的感知延迟不再是 100ms 轮询间隔；只有不登记 waker 的旧实现才落到 100ms 切片兑现。同一套唤醒也用于 `bash` / `run_bounded` / `wait_abort` / `fsop` 的等待。同步路径用 `Condvar` 桥，异步路径用 `Waker` 与一次性超时承担 300 秒预算；两者共用同一等待表与摘除逻辑，reactor 永不设超时。在跑数由「持有中的槽号集合」推出，重复归还同一槽号是天然 no-op。
4. **按子进程类型划分收尸权**（杜绝 `waitpid` 争抢）：
   - **异步直通子进程**（`tokio::process::Child`）：tokio 负责收尸；`Child::wait` 拿到 `ExitStatus` 后立刻向槽写回退出状态并归还名额。直通路径保留 tokio 异步管道读取。
   - **同步直通子进程与沙箱子进程**：reactor 负责收尸。Linux 上 `fork()` 返回 > 0 后立刻 `pidfd_open(direct_fork_pid)` 并注册进 epoll，早于 `recv_hello`；PID namespace 下名额绑定直接 fork 的 pid（namespace init），`pidfd` 在整棵树清空时才就绪，清理仍按 `kill_pid = business_host_pid` 发信号。macOS 上 `sandbox-exec` 原地 exec、pid 不变，`cmd.spawn()` 返回后立刻用 `EVFILT_PROC(pid, NOTE_EXIT)` 注册。内核通知到达后先 `waitid(P_PIDFD, ..., WEXITED | WNOHANG)` / `waitpid(pid, WNOHANG)` 判状态，再 `EPOLL_CTL_DEL` 摘链、最后 `close` 关 fd（只 close 不够：fork 到 exec 之间的子进程也持着同一 pidfd，epoll 表项不会消失 ⇒ 同一事件反复投递，fd 号复用后关到别人的 fd）；写回的必须是 `waitpid` 口径的原始状态字（`CLD_EXITED` ⇒ `code << 8`，`CLD_KILLED` ⇒ `code & 0x7f`，`CLD_DUMPED` 再带 `0x80`），`ECHILD` 也照常归还。pidfd 由 reactor 自己 `pidfd_open` 并独占持有、独占关闭，调用方只交 pid。
   - `Child::wait` / `try_wait` 按子进程类型分派：异步直通走 tokio，同步直通与沙箱读槽中退出状态，不再自己 `waitpid`。
5. **后台注册表路径**：`background.rs` 的 `BgHandle` 不再直接对裸 pid 调 `waitpid`；`reap` 读槽状态，`kill` 经 `proc_group` 直接系统调用。后台命令过继给注册表时，`Permit` 随槽一起移交，名额仍由对应收尸者归还。
6. **失败即归还**：`spawn` 失败时当场取 `raw_os_error()`，不经字符串转换，`Permit` 随 `track` 归还；EAGAIN / ENOMEM / EMFILE / ENFILE 归入 `ResourceTemporarilyUnavailable { errno }`。
7. **Linux 降级路径**：启动期探测 `pidfd_open`；内核 < 5.3 时退回 `Permit::Drop` 归还并给启动提示，不 fail-closed。两条路径共用同一名额池与配置，调用方无感；降级路径下「无 Z 状态僵尸」验收不成立，按路径分列。
8. **清理不派生**：`kill_group` 在 unix 用 `killpg` / `kill(-pgid, SIGKILL)` 直接杀组，Windows 沿用平台分支，不再派生 `sh`；失败带 errno 写入日志与探针，不阻塞归还。
9. **reactor 失活**：epoll/kqueue 注册失败时启动期硬错并给 `ReactorUnavailable { errno }`；reactor 线程 panic 时由保护性 `Drop` 唤醒全部等待者并返回 `ReactorLost`，不静默饿死。

**不变量**：
- I1：`ProcessPool::new` 在一个 ys-agent 进程内只调一次，所有派生入口共享同一个 `Arc<ProcessPool>`。
- I2：任何 OS 子进程句柄的存活期都包着一张 `Permit`；不存在无许可的活子进程。
- I3：派生失败、取消、超时三条路径都必须归还许可，不泄漏名额。
- I4：`kill_group` 不派生任何进程，因此不参与名额池。
- I5：按子进程类型确定的唯一收尸者保证由名额池管理的子进程退出后不留 Z 状态僵尸（内核通知路径）；异步直通子进程由 tokio 收尸不留僵尸；降级路径只保证名额不泄漏。

## 4. 风险与缓解

| 风险 | 缓解 |
|---|---|
| Linux 内核 < 5.3 无 `pidfd_open` | 启动期探测一次，降级到 `Permit::Drop` 归还并给启动提示；不 fail-closed；验收按路径分列 |
| 异步直通子进程 tokio 与 reactor 争抢收尸 | 按子进程类型划分收尸权：异步直通归 tokio 并在 `wait` 后写回槽，同步直通与沙箱归 reactor；测试断言无 `ECHILD` 竞态 |
| background 注册表裸 pid 路径漏改 | 列入改动清单与测试矩阵，断言 `reap` 与收尸者不争抢 |
| errno 被 `anyhow` / `String` 错误链抹掉 | 单列跨 crate 提交：给 `ys-seabox::SandboxImpl::spawn` 加带 `raw_os_error` 的类型化错误或错误链下探，贯穿 `spawn_sandbox`、`spawn_sandbox_sync` 与直通路径 |
| reactor panic 或注册失败导致全池饿死 | 注册失败启动期硬错；panic 保护 `Drop` 唤醒全部等待者并返回 `ReactorLost` |
| PID namespace 持槽时间偏长 | 名额绑 namespace init，由 300 秒预算与杀组兜底；文档注明实际 pid 峰值可能略高于名额数 |
| 清理失败时名额已还但进程仍活 | 直接系统调用成功率高；失败带 errno 记日志与探针计数，可观测而非静默 |
| Windows 无 `killpg` | 沿用 `docs/arch/windows/final.md` §3.2 的缺口说明，Windows 清理分支单独标注 |

## 5. 测试矩阵

| 编号 | 场景 | 断言 |
|---|---|---|
| T1 | 构造池 `new(128)` | `in_use == 1`、`available == 127`、宿主不占 acquire |
| T2 | 连续取满 127 个许可 | 第 128 次 `acquire` 进入等待而非报错；释放一个后等待者被唤醒 |
| T3 | 等待超过预算 | 返回 `PoolError::Timeout`，不派生进程 |
| T4 | 等待中取消 | 返回 `PoolError::Cancelled`；摘链后其余等待者仍被唤醒 |
| T19 | 事件唤醒 | `push(Abort)` / `push(Steer)` 立刻叫醒等待者，不靠轮询；只实现 `take` / `is_aborted` 的旧源仍拿默认实现 |
| T5 | 派生返回 EAGAIN | `Permit` 归还，错误类别为 `ResourceTemporarilyUnavailable` 且带 errno 35 |
| T6 | 同步直通或沙箱子进程退出但输出管道仍被孙进程持有 | 收尸者在进程变僵尸时立刻归还名额，不等管道 EOF |
| T7 | 异步直通子进程退出 | tokio 收尸后写回 `ExitStatus` 并归还名额，无 `ECHILD` 竞态 |
| T8 | 子进程退出后进程表 | 内核通知路径无状态为 Z 的受管僵尸；`Child::wait` 读到真实退出码 |
| T9 | background 注册表 `reap` 与 `kill` | 读槽状态、不与收尸者争抢；过继后名额正常归还 |
| T10 | 同步与异步路径同时取许可 | 两者共用同一池，不死锁、总数不超过上限 |
| T11 | `kill_group` 在 unix | 不派生新进程；失败返回带 errno 的 `KillError` |
| T12 | 在跑子 agent 记本 | 名额 / 句柄 / 待投结果同一记录；退出后三者一起消失；`subagent_list` 正文不含模型名与耗时（**只覆盖记本类型自身，生产派发路径尚未切换**） |
| T13 | 配置 `[runtime].max_processes` | 缺省 128、自定义值生效、非法值回落 128 并给提示、运行期不可变 |
| T14 | Linux 降级路径 | 无 `pidfd_open` 时退回 `Permit::Drop` 归还并给启动提示，不 fail-closed |
| T15 | reactor 失活 | 注册失败启动期硬错；panic 时全部等待者收到 `ReactorLost`，不饿死 |
| T16 | 内核通知只投递一次 | 多个子进程退出后同一事件不重投；重复处理不得压低在跑数（回归：epoll 表项未摘除导致事件无限重投） |
| T17 | 重复归还同一槽号 | 在跑数不降到宿主那 1 个以下 |
| T18 | 已完成槽回收 | 完成槽回到上限以内、未完成槽一个不丢 |

## 6. 候选方案对比

| 维度 | 最小复杂度 + 内核通知（选中） | 可扩展优先（`ys-proc-budget`） | 纯 `Permit::Drop` 归还（上一版） |
|---|---|---|---|
| 实现复杂度 | 1 个名额模块 + 1 个记本类型、按类型收尸、侵入式等待 | 7 个子模块、trait + 组合后端 | 1 个模块、Condvar + `spawn_blocking` |
| 性能特征 | 内核通知零轮询；归还延迟 = 进程变僵尸到唤醒 | 同左，另加探针与组合后端开销 | 归还滞后于管道 EOF 或句柄 drop |
| 演进灵活性 | 加维度需改模块内部，但当前无此需求 | 多后端与组合为 CPU/内存配额预留 | 同左 |
| 运维负担 | 低，探针只记必要读数；旧内核有降级提示 | 高，多维后端与组合顺序需运维理解 | 低 |
| 接口深度 | 深：3 个方法藏住宿主扣减、队列、RAII、收尸、errno 分类 | 中：暴露 `QuotaBackend` 与 `Workload`，接口偏宽 | 深，但归还语义有漏洞 |
| 误用容易度 | 低：拿不到无许可 `Child`；调用方不负责收尸 | 中：后端组合顺序、多维度易配错 | 低 |
| 风险 | 收尸权与 errno 穿透改动面大；旧内核需降级 | 过度设计，当前需求用不到多后端 | 孙进程持写端时名额长期占用，复现过载 |

**权衡**：可扩展优先把「未来可能加 CPU / 内存配额」提前变成了 7 个模块与组合后端，但本需求明确不做这些配额，P2 最小核心与 P3 省资源都不支持这份复杂度。纯 `Permit::Drop` 把归还绑在 `Child` 句柄释放上，遇到孙进程持写端会长期占住名额，正是这次 274 秒挂起与孤儿堆积的机制。选中「最小模块形状 + 内核通知归还」，吸收可扩展优先的「宿主名额在池内显式记一笔」「峰值与排队时长探针」两条，以及性能/资源优先的「errno 类型化穿透」一条；按 `review.md` 补上按子进程类型划分收尸权、后台注册表路径、reactor 失活，并简化等待公平性与记本职责。

## 7. 决策与否决理由

- **选最小模块形状 + 内核通知归还**：一个名额模块、一个记本类型、窄接口，深度集中在 `Permit` RAII、侵入式等待与按类型收尸；名额归还有内核保证。
- **按子进程类型划分收尸权而非全局唯一 reactor**：异步直通子进程由 tokio 收尸并写回槽，同步直通与沙箱子进程由 reactor 收尸，杜绝与 `tokio::process::Child` 争抢 `waitpid`。
- **否决可扩展优先的 `QuotaBackend` trait**：当前只有一个名额后端，一个适配器不是真实接缝（两个才是）；`CompositeBackend` 的多维原子获取为明确不做的需求付成本。其「宿主名额在池内显式记一笔」与「峰值/排队时长探针」两条被吸收。
- **否决纯 `Permit::Drop` 归还**：归还滞后于管道 EOF 或句柄 drop，会让孙进程长期占住名额，复现本次过载事故；且不能保证消除僵尸。
- **否决旧内核 fail-closed**：本仓跑在多种 Linux 环境（含 Termux），缺 `pidfd_open` 就拒绝启动会造成可用性回归。
- **不承诺严格 FIFO**：已确认需求是排队、可取消、有超时，没有公平性约束；释放唤醒任一等待者即可，减少队首摘链补唤醒的并发边界。
- **子 agent 记本独立成类型**：与名额池共享 `Arc` 但不进池状态机，职责正交，对外仍是一个真值。
- **不做 `__fsop` 常驻子进程**：与 ADR-0102 冲突，且名额闸落地后不再是止住过载的必需项。
- **不做跨进程共享名额**：同机多开会话属用户主动行为，跨进程协调要文件锁或常驻协调者，超出最小核心。
