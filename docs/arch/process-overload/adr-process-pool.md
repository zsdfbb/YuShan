# ADR-0104 — 进程名额池统一约束派生树

## Status

accepted ｜ 设计：[`docs/arch/process-overload/design.md`](../arch/process-overload/design.md) ｜
上下文：[`docs/arch/process-overload/context.md`](../arch/process-overload/context.md) ｜
质量分析：[`docs/arch/process-overload/review.md`](../arch/process-overload/review.md) ｜
最高原则：[`docs/principles.md`](../principles.md) P1、P2、P3

## 背景

ys-agent 运行期会出现大量子进程把系统拖到过载：六类工具派生点全部经 `Exec`，但没有任何一处统计同时在跑的进程数；现有四个上限（并行工具 4、在跑子 agent 4、后台命令 4、单次工具 300 秒）都不统计进程数。清理路径 `kill_group` 每次杀组又派生一个 `sh`，后台清扫器每 100ms 触发，进程越紧、清理越容易失败，形成正反馈。系统进程数撞顶后 `fork` 全盘返回 EAGAIN，而沙箱路径把底层 errno 字符串化，只剩「failed to start 'sh' via /usr/bin/sandbox-exec」，误导排查方向。

此外，bash 工具「先排空输出管道到 EOF、再等组长退出」的两阶段等待在孙进程持写端时会长期占住名额与句柄，若把名额归还绑在 `Child` 句柄释放上，会复现 274 秒挂起与孤儿堆积的机制。

## 决策

1. 在 `tools-basic` 内新增纯 std 的 `process_pool` 模块：固定上限（默认 128，配置键 `[runtime].max_processes`，启动期定死、运行期不可变），宿主自身占 1 个名额，实际可派生 127 个。统计口径是单个 ys-agent 进程及其派生树，不跨进程共享。
2. 名额许可 `Permit` 随 `Child` 句柄 RAII 传递；`Exec` 统一在派生前取名额，六类派生点与宿主 git / worktree / ulimit 探测共用同一个 `Arc<ProcessPool>`。
3. 名额满时进入侵入式等待队列零轮询等待，受单次工具 300 秒预算约束并响应取消；不承诺严格 FIFO；同步路径用 `Condvar` 桥，异步路径用 `Waker`，两者共用队列与摘链逻辑，不占 runtime worker 轮询。
4. 按子进程类型划分收尸权，杜绝 `waitpid` 争抢：异步直通子进程由 tokio 收尸，`Child::wait` 拿到 `ExitStatus` 后写回槽并归还名额；同步直通与沙箱子进程由常驻 reactor 收尸，Linux 用 `pidfd_open` + epoll + `waitid(P_PIDFD, ..., WEXITED | WNOHANG)`，macOS 用 `EVFILT_PROC(pid, NOTE_EXIT)` + `waitpid(pid, WNOHANG)`。进程变僵尸即刻归还，不等输出管道 EOF、不等 `Child` 句柄 drop；`Child::wait` / `try_wait` 按子进程类型分派，后台注册表的裸 pid 路径改为读槽状态，由名额池管理的子进程不留僵尸。
5. Linux 内核 < 5.3 无 `pidfd_open` 时启动期探测并降级到 `Permit::Drop` 归还，给一条启动提示，不 fail-closed；两条路径共用同一名额池与配置，调用方无感；降级路径下「无 Z 状态僵尸」验收不成立，按路径分列。
6. reactor 注册失败时启动期硬错并给 `ReactorUnavailable { errno }`；reactor 线程 panic 时由保护性 `Drop` 唤醒全部等待者并返回 `ReactorLost`，不静默饿死。
7. `kill_group` 改直接系统调用（unix `killpg` / `kill(-pgid, SIGKILL)`，Windows 沿用平台分支），不再派生 `sh`；清理失败带 errno 写入日志与探针，不静默吞掉。
8. 启动失败保留 `raw_os_error()`，把 EAGAIN / ENOMEM / EMFILE / ENFILE 归为「资源暂时不可用」并附原始 errno，与命令出错、沙箱拒绝区分；errno 类型化穿透 `ys-seabox` 单列跨 crate 提交。
9. 合并子 agent 的名额、句柄、待投结果三份状态为一份在跑子 agent 记本，作为与名额池共享 `Arc` 的独立类型，不进池的状态机。
10. Linux 按「一次派生」计一个名额，跨平台一致；PID namespace 下名额绑定直接 fork 的 pid（namespace init），实际 pid 峰值可能略高于名额数，写入文档注明。

## 后果

- **好**：进程峰值有硬上界；名额在进程变僵尸瞬间归还，不被管道 EOF 与句柄释放拖住；由名额池管理的子进程不留僵尸；清理不再放大过载；EAGAIN 可识别，不再伪装成沙箱故障；在跑子 agent 一个真值；名额上限可换算私有内存上界（127 × 2.2 MB ≈ 279 MB）。
- **代价**：满额排队最长 300 秒，需探针观察饥饿；收尸权调整覆盖 `launch.rs`、`ys-seabox` Linux 侧、`background.rs`、`proc_group.rs`；旧 Linux 内核降级路径归还滞后；Windows 无 `killpg`，沿用 `docs/arch/windows/final.md` §3.2 的缺口说明。
- **验收**：以名额池并发峰值为主判据，系统任务数撞顶次数与 EAGAIN 报错为旁证；内核通知路径断言无状态为 Z 的受管僵尸，降级路径只断言名额不泄漏；系统全局任务数不受本进程控制，不写进单元测试断言。

## 被否决的方案

- **多后端可扩展名额模块（`ys-proc-budget`）**：当前只有一个名额后端，一个适配器不是真实接缝；`CompositeBackend` 为明确不做的 CPU / 内存配额付成本，违反 P2 最小核心。其「宿主名额在池内显式记一笔」与「峰值/排队时长探针」两条被吸收进本方案。
- **纯 `Permit::Drop` 归还**：归还滞后于管道 EOF 或句柄 drop，会让孙进程长期占住名额，复现本次过载事故；且不能保证消除僵尸。
- **全局唯一 reactor 收尸**：与 `tokio::process::Child` 争抢 `waitpid`，tokio 先收走时槽里没有 `ExitStatus`。改为按子进程类型划分收尸权。
- **旧内核 fail-closed**：本仓跑在多种 Linux 环境（含 Termux），缺 `pidfd_open` 就拒绝启动会造成可用性回归。
- **`__fsop` 每会话常驻子进程**：与 ADR-0102「每次文件调用一个子进程」冲突，需重开那份 ADR；名额闸落地后不再是止住过载的必需项，会话切换、恢复、宿主被杀的生命周期代价暂不付。
- **跨进程共享名额**：同机多开会话属用户主动行为，跨进程协调要文件锁或常驻协调者，超出最小核心。
