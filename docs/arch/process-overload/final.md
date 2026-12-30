# 进程数过载 — 最终结论

## 落地结果

- `[runtime].max_processes` 启动期定死，缺省 128、非法值回落 128 并写启动日志；宿主占 1，实际可派生 127。
- `apps/ys-agent` 装配期创建唯一 `Arc<ProcessPool>` 与常驻 `ExitReactor`，注入 `Exec`、宿主 git / worktree 旁路、后台命令注册表与 ulimit 探测；`ProcessPool::new` 在一个进程内只调一次。
- `Exec` 统一取名额：异步直通子进程由 tokio 收尸后归还名额；同步直通子进程与沙箱子进程由 `ExitReactor` 收尸，Linux 用 `pidfd_open` + epoll + `waitid(P_PIDFD, ...)`，macOS 用 `EVFILT_PROC` + `waitpid(WNOHANG)`。名额在进程变僵尸时即刻归还，不等输出管道 EOF、不等句柄 drop。
- **pidfd 归 reactor 独占**：reactor 自己 `pidfd_open`、自己关闭，`ys-seabox` 的早注册回调只交 pid 不交 fd（以前两个持有者各关一次，并行时触发 `IO Safety violation` abort）。事件处理顺序固定为「`waitid` 判状态 → `EPOLL_CTL_DEL` 摘链 → `close` 关 fd」；只 `close` 不够 —— fork 到 exec 之间的子进程也持着同一个 pidfd，epoll 表项不会消失，同一事件会被反复投递，fd 号被复用后 reactor 就关到了别人的 fd 上。`waitid` 的 `si_code` / `si_status` 统一折算成 `waitpid` 原始状态字写回槽，与 `Child::try_wait` 的契约一致。
- `kill_group` 在 unix 改直接 `libc::killpg(pid, SIGKILL)`，不再派生 `sh`；失败带 errno 写入 `KillError` 与 `cleanup_failures()` 探针。
- 启动失败保留 `raw_os_error()`，EAGAIN / ENOMEM / EMFILE / ENFILE 归为 `PoolError::ResourceTemporarilyUnavailable { errno }`（macOS EAGAIN 35、Linux 11）。
- **名额记账按槽号**：在跑数由「持有中的槽号集合」推出（`live.len() + 1`），重复归还同一槽号是天然 no-op，不会把宿主那 1 个也减掉；收尸后已完成槽会回收到上限以内，未完成槽不淘汰。
- **满额等待可被打断，且是事件唤醒**：取名额带回合边界源，`Abort` 一到就返回 `PoolError::Cancelled`（工具结果「被用户中止」），不再挂满 300 秒预算。边界源新增 `poll_abort` / `poll_steer` 两个可等待探针：`QueueBoundarySource::push` 直接唤醒登记者 ⇒ Esc / Ctrl-C 立刻生效，不再等 100ms 轮询；不登记 waker 的旧实现仍由 100ms 切片兑现。`bash`、`run_bounded`、模型调用、联网工具与 `fsop` 子进程的等待全走这一套（`FsRunner` 五个方法各带一个边界源参数，文件工具的中止也能立刻生效）。`bash_bg` 先在 `await` 里等名额（不占 tokio worker），剩下的同步段交给 `spawn_blocking`，注册表锁不再随满额等待一起被扣住。
- `ProcessPool::new` 只出现在进程级单例里；`Exec::unsandboxed` / `Exec::sandboxed` / `detect_with_credentials` / `BackgroundTasks::new` / `ulimit` 探测都取同一个 `Arc`，不再各自建池与 reactor 线程。
- `LiveSubagentLedger` 的类型与 T12 用例已落地（名额凭证、句柄、待投结果合并为单条记录），但**尚未接入生产路径**：`apps/ys-agent/src/subagent.rs` 仍用 `PendingResults` / `SubagentHandles` / `LiveSubagents` 三份状态，装配期的 `Arc` 只被 accessor 取用，字段带 `#[allow(dead_code)]`。T12 因此只证明该类型自身可用，**不代表派发路径已按设计合并**；切换记本待后续单独推进。

## 不变量

- I1：`ProcessPool::new` 只由进程级单例调一次（`shared` / `install_shared`），所有派生入口与默认构造器共享同一把池。
- I2：派生前取名额，收尸或失败即归还；满额零轮询排队，取消 O(1) 摘除。
- I3：按子进程类型划分收尸权，同步直通与沙箱只读池槽状态，不与 reactor 争抢 `waitpid`。
- I4：清理不派生；reactor 注册失败带 errno 且不静默降级；reactor 失活唤醒全部等待者；清理失败带 errno 写 stderr 并计探针。
- I5：pidfd 只有 reactor 一个持有者；事件处理必先 `EPOLL_CTL_DEL` 再 `close`，同一事件只处理一次。

## 验收判据

- 名额池并发峰值为主，系统任务数撞顶次数与 EAGAIN 报错为旁证。
- 内核通知路径断言无受管 Z 僵尸；Linux 内核 < 5.3 降级路径只断言名额不泄漏，并给启动提示。
- 测试矩阵 T1–T15 见 `design.md` §5；三条验收命令 `./scripts/cargo-build.sh`、`./scripts/par-test.sh --jobs 2`、`./scripts/doc-consistency.sh` 全绿。
