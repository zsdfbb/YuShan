# 进程数过载 — 设计计划

> 日期：2026-12-30 ｜ 设计：[`design.md`](design.md) ｜ 决策：[`adr-process-pool.md`](adr-process-pool.md) ｜ 质量分析：[`review.md`](review.md)

## 1. 目标与范围

把 ys-agent 及其派生树的进程数约束到一个启动期定死的上限（默认 32，宿主占 1，实际可派生 31），用内核通知驱动名额归还，消除清理路径的二次派生，并把启动失败的真实 errno 暴露给工具结果。在跑子 agent 的三份状态合并为一份记本。

**不做**：`__fsop` 常驻子进程（不重开 ADR-0102）、CPU / 内存 / 磁盘 I/O 配额、跨进程共享名额、严格 FIFO 承诺、旧 Linux 内核 fail-closed。

## 2. 模块与接口形状

| 模块 / 文件 | 改动 | 契约 |
|---|---|---|
| `adapters/tools-basic/src/process_pool.rs`（新建） | 纯 std 名额池、侵入式等待队列、超时与取消、`Permit` RAII、errno 分类、reactor 失活检测 | `ProcessPool::new(limit)` 内部占 1；`acquire(&self, budget, cancel)` 返回 `Permit` 或 `PoolError`；`Permit` 携带槽 id，归还由唯一收尸者或失败路径触发；`PoolError::{Timeout, Cancelled, ResourceTemporarilyUnavailable, ReactorUnavailable, ReactorLost}` |
| `adapters/tools-basic/src/live_subagent_ledger.rs`（新建） | 合并名额凭证、子进程句柄、待投结果为一条在跑子 agent 记录 | 与 `ProcessPool` 共享同一 `Arc`，独立类型，不进池状态机；`subagent_list` 输出字段数不变 |
| `adapters/tools-basic/src/launch.rs` | `ExecInner` 持有 `Arc<ProcessPool>`；派生前统一 `acquire`；`Child` 三类型携带 `Permit`；按子进程类型分派 `wait` / `try_wait`；errno 分类 | 六类派生点签名不变；异步直通子进程由 tokio 收尸后写回 `ExitStatus` 并归还名额；同步直通与沙箱由 reactor 收尸 |
| `adapters/tools-basic/src/proc_group.rs` | unix 改 `killpg` / `kill(-pgid, SIGKILL)` 直接系统调用，Windows 沿用平台分支 | 不派生任何进程；失败返回 `KillError { errno }`，写日志与探针 `cleanup_failures` |
| `adapters/tools-basic/src/background.rs` | `reap` / `kill` 读槽状态或经统一收尸；`probe_ulimit_block` 纳入名额池 | 不与收尸者争抢 `waitpid`；过继时 `Permit` 随槽移交 |
| `crates/ys-seabox`（Linux / macOS） | 暴露直接 fork pid 与 pidfd 注册点；`spawn` 错误保留 `raw_os_error` | errno 类型化穿透单列提交，贯穿 `spawn_sandbox` / `spawn_sandbox_sync` / 直通路径 |
| `apps/ys-agent/src/config.rs` | 新增 `[runtime].max_processes`，缺省 32，非法值回落 32 并记启动提示 | 启动期定死，运行期不可变（P1） |
| `apps/ys-agent` 装配处 | 创建唯一 `Arc<ProcessPool>`，注入 `Exec`、宿主 git、worktree、ulimit 探测 | 一个 ys-agent 进程内 `ProcessPool::new` 只调一次（I1） |
| `apps/ys-agent/src/subagent.rs` | 三份状态接入 `LiveSubagentLedger` | `subagent_list` 正文仍只列 handle + label + 条数，不含模型名与耗时 |

## 3. 不变量与测试合同

- I1：池唯一，所有派生入口共享同一 `Arc<ProcessPool>`。
- I2：任何 OS 子进程句柄存活期都包着 `Permit`；不存在无许可活子进程。
- I3：派生失败、取消、超时三条路径都归还许可，不泄漏名额。
- I4：`kill_group` 不派生任何进程，不参与名额池。
- I5：内核通知路径下受管子进程退出后无 Z 状态僵尸；异步直通由 tokio 收尸；降级路径只保证名额不泄漏。

测试矩阵 T1–T15 见 `design.md` §5。主验收判据为名额池并发峰值，系统任务数撞顶次数与 EAGAIN 报错为旁证；验收命令统一走 `./scripts/cargo-build.sh`、`./scripts/par-test.sh`、`./scripts/doc-consistency.sh`。

## 4. 风险与顺序

1. errno 类型化穿透跨 `ys-seabox` crate，先单列提交，避免与名额池状态机混在一起。
2. 按子进程类型划分收尸权，先建池与 reactor，再改 `Exec` 与 `background`。
3. Linux 旧内核降级与 reactor 失活在池内一并实现，验收按路径分列。
4. 子 agent 记本与配置接线放最后，保持名额池职责正交。
