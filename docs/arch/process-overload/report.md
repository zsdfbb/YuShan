# 进程数过载 — 执行报告

## 事故与结论

ys-agent 的 bash 工具在过载窗口报 `启动 sh 失败：spawn: failed to start 'sh' via /usr/bin/sandbox-exec`、`sh: fork: Resource temporarily unavailable`、`命令以退出码 128 结束`、`启动 sh 失败：Resource temporarily unavailable (os error 35)`。根因是系统级进程数撞顶导致 `fork` 全盘 EAGAIN，不是沙箱本体坏。现场 `kern.num_tasks 6144`，`kern.maxproc 6000`、`kern.maxprocperuid 4000`、`ulimit -u 4000`；`/tmp/psdump.txt` 15:50:46 快照 4335 行，其中 `/bin/sh` 3445 个，父进程各不相同且已退出。两次 `./install.py` 均为「被用户中止」，挂 180656 ms 与 274253 ms。

## 执行过程

- Phase 1：`context.md`、`design.md`、`review.md`、`adr-process-pool.md`（ADR-0104）完成并回写审核结论。
- Phase 2：`design-plan.md`、`exec-plan.md` 完成，`verify-write.sh` 与 `check-dag.sh` 通过；基线 `189364de133d96a43ca11e8773b2b6590a4d5222`，快照 `.git/sw-snapshot-process-overload.txt`。
- Phase 3：
  - U1 errno 类型化穿透 `ys-seabox`，macOS `cmd.spawn()` 保留 errno 35。
  - U2 名额池与收尸 reactor，锁内 ID 等待表、超时/取消、errno 分类、`ReactorGuard`、T1–T6/T8/T10/T14/T15。
  - U3 `Exec` 统一取名额、按子进程类型划分收尸权、`kill_group` 直接系统调用、`background` 不争抢收尸；独立 review 判 FAIL 后修掉 `try_wait` 争抢 `waitpid`、Linux pidfd 生命周期、注册失败名额泄漏、信号退出状态还原与禁用词，重跑全量通过。
  - U4 `[runtime].max_processes` 配置解析与回落、唯一名额池装配与宿主旁路、后台命令注册表接池、`LiveSubagentLedger`、T12/T13 与唯一池断言。
- Phase 4：上卷不变量到 `docs/architecture.md` §3.4，从 `docs/TODO.md` 删除「进程数过载」条目，写 `final.md` 与本报告，跑归档脚本。
- Phase 5：只读核对与三条验收命令，和快照做 diff。

## 关键取舍

- 等待队列采用锁内 ID 等待表，放弃裸指针侵入式链表的「零堆分配」细节，保留零轮询、取消 O(1) 摘除、同步/异步共池，不承诺严格 FIFO。
- 不做 `__fsop` 常驻子进程，不重开 ADR-0102；不引入 CPU / 内存 / 磁盘 I/O 配额；不做跨进程共享名额。
- Linux 内核 < 5.3 无 `pidfd_open` 时启动期探测并降级到 `Permit::Drop` 归还，给启动提示，不 fail-closed。

## 与设计的差距

- `LiveSubagentLedger` 已落地类型与 T12 用例，装配期持有 `Arc` 并暴露 accessor，但 `apps/ys-agent/src/subagent.rs` 生产派发路径仍用 `PendingResults` / `SubagentHandles` / `LiveSubagents` 三份状态，字段带 `#[allow(dead_code)]`；切换记本待后续单独推进。
- `KILL_THREADS` 跨测试线程断言在并行测试下可能相互记录，测试隔离尚未收紧。

## 验证

- `./scripts/cargo-build.sh` 通过、零 warning。
- `./scripts/par-test.sh --jobs 2` 全过（默认 8 路并行 × libtest 内部并行曾撞 `ulimit -u 4000` 报 EAGAIN，降到 2 路后稳定）。
- `./scripts/doc-consistency.sh` OK。
