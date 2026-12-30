# 进程数过载 — 执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 设计计划：`docs/arch/process-overload/design-plan.md`；设计：`docs/arch/process-overload/design.md`

## 上下文引用

- 设计：`docs/arch/process-overload/design.md`（§1 配置与回显、§2 模块、§3 数据流与不变量、§5 测试矩阵）
- ADR：`docs/arch/process-overload/adr-process-pool.md`
- 质量分析：`docs/arch/process-overload/review.md`

## 接口冻结（soft 依赖的前提）

- `crates/ys-seabox::SandboxImpl::spawn` 返回的错误类型保留 `raw_os_error() -> Option<i32>`（或错误链下探函数）；`Sandbox::spawn` 同步 API 签名不变。
- `ProcessPool::new(limit: usize) -> Arc<ProcessPool>`；`ProcessPool::acquire(&self, budget: Duration, cancel: &CancelToken) -> Result<Permit, PoolError>`；`Permit` 为 `Send + 'static`，`Drop` 归还。
- `ProcessPool::register_exit(&self, pid: u32, slot: SlotId) -> Result<(), PoolError>`；`SlotId` 由 `Permit` 提供。
- `kill_group(pid: u32) -> Result<(), KillError>`；`kill_group_async(pid: u32) -> Result<(), KillError>`。
- `LiveSubagentLedger` 与 `ProcessPool` 共享同一 `Arc`，独立类型，不进池状态机。

## 基线

- **基线 ref**: `189364de133d96a43ca11e8773b2b6590a4d5222` · **工作区快照**: `.git/sw-snapshot-process-overload.txt`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | `ys-seabox` 的 spawn 失败保留 `raw_os_error`，errno 可穿透到 `tools-basic` | `crates/ys-seabox/src/**` | — | M | deep |
| U2 | 纯 std 名额池 + 侵入式等待队列 + 按类型收尸 reactor；宿主占 1、满额等待、超时/取消/EAGAIN 归还、reactor 失活不饿死 | `adapters/tools-basic/src/process_pool.rs` | U1(soft) | L | deep |
| U3 | `Exec` 统一取名额、三类型句柄携带 `Permit`、按子进程类型分派收尸与 errno 分类；`kill_group` 不派生；`background` 不争抢收尸 | `adapters/tools-basic/src/launch.rs`, `adapters/tools-basic/src/proc_group.rs`, `adapters/tools-basic/src/background.rs` | U2(hard), U1(hard) | L | deep |
| U4 | `[runtime].max_processes` 启动期定死；装配期唯一池注入 `Exec` 与宿主旁路；子 agent 三份状态合成一份记本 | `apps/ys-agent/src/config.rs`, `apps/ys-agent/src/toolset.rs`, `apps/ys-agent/src/subagent.rs`, `apps/ys-agent/src/post_turn.rs`, `apps/ys-agent/src/worktree.rs`, `apps/ys-agent/src/worktree_resolver.rs`, `apps/ys-agent/src/app_loop.rs`, `adapters/tools-basic/src/live_subagent_ledger.rs` | U3(hard) | L | deep |

## 单元详情

### U1 — errno 类型化穿透  [deep]
- **涉及文件**: `crates/ys-seabox/src/lib.rs`, `crates/ys-seabox/src/linux/mod.rs`, `crates/ys-seabox/src/macos/imp.rs`, `crates/ys-seabox/src/child.rs`
- **测试场景**: macOS `cmd.spawn()` 返回 EAGAIN 时 `raw_os_error() == Some(35)`；Linux `fork()` 返回 EAGAIN 时同；沙箱拒绝与系统资源不足可区分
- **验证命令**:
  - `./scripts/cargo-build.sh` — 通过
  - `./scripts/par-test.sh` — 全过
  - `./scripts/doc-consistency.sh` — OK
- **变异要求**: 把 errno 下探改成 `.to_string()` → EAGAIN 分类用例必须变红
- **deps 理由**: 无前置；U2 与 U3 只依赖本单元冻结的错误接口

### U2 — 名额池与收尸 reactor  [deep]
- **涉及文件**: `adapters/tools-basic/src/process_pool.rs`（新建）
- **测试场景**: T1 宿主占槽、T2 满额等待与唤醒、T3 超时、T4 取消摘链、T5 EAGAIN 归还与 errno 35、T6 管道 EOF 未到即归还、T7 异步直通 tokio 收尸写回、T8 无受管 Z 僵尸、T10 同步异步共池、T14 Linux 降级、T15 reactor 失活
- **验证命令**:
  - `./scripts/cargo-build.sh` — 通过
  - `./scripts/par-test.sh` — 全过
  - `./scripts/doc-consistency.sh` — OK
- **变异要求**: 去掉 `Permit` 归还或 reactor 唤醒 → 满额等待用例必须变红；去掉 `ReactorLost` 广播 → 失活用例必须变红
- **deps 理由**: U1(soft) — 只需 errno 分类接口

### U3 — Exec 统一入口、直接杀组与后台收尸对齐  [deep]
- **涉及文件**: `adapters/tools-basic/src/launch.rs`, `adapters/tools-basic/src/proc_group.rs`, `adapters/tools-basic/src/background.rs`
- **测试场景**: T6 孙进程持写端时名额已归还、T7 异步直通无 `ECHILD` 竞态、T9 background `reap` / `kill` 不争抢、T11 `kill_group` 不派生且失败带 errno、六类派生点全部经池
- **验证命令**:
  - `./scripts/cargo-build.sh` — 通过
  - `./scripts/par-test.sh` — 全过
  - `./scripts/doc-consistency.sh` — OK
- **变异要求**: 把 `kill_group` 换回 `Command::new("sh")` → 不派生断言必须变红；让 `reap` 直接 `waitpid` → 争抢断言必须变红
- **deps 理由**: U2(hard) — 需 `ProcessPool` / `Permit` / reactor 落地；U1(hard) — 需在 `launch.rs` 消费 errno 接口

### U4 — 配置、唯一池装配与在跑子 agent 记本  [deep]
- **涉及文件**: `apps/ys-agent/src/config.rs`, `apps/ys-agent/src/toolset.rs`, `apps/ys-agent/src/subagent.rs`, `apps/ys-agent/src/post_turn.rs`, `apps/ys-agent/src/worktree.rs`, `apps/ys-agent/src/worktree_resolver.rs`, `apps/ys-agent/src/app_loop.rs`, `adapters/tools-basic/src/live_subagent_ledger.rs`
- **测试场景**: T12 记本同一记录与 `subagent_list` 字段不变、T13 配置缺省/自定义/非法回落/运行期不可变、旁路派生点纳入名额池、唯一池不创建第二个
- **验证命令**:
  - `./scripts/cargo-build.sh` — 通过
  - `./scripts/par-test.sh` — 全过
  - `./scripts/doc-consistency.sh` — OK
- **变异要求**: 把 `max_processes` 非法值不回落 → T13 必须变红；让 `subagent_list` 多输出模型名 → 字段不变断言必须变红
- **deps 理由**: U3(hard) — 需 `Exec` 的池注入接口落地

## 验证清单
- [ ] 每个不变量都有对应用例，且能被破坏后变红
- [ ] `bash /Users/zs/.yushan/skills/dev-workflow/scripts/check-dag.sh docs/arch/process-overload/exec-plan.md` — PASS
- [ ] 三条验收命令全绿：`./scripts/cargo-build.sh`、`./scripts/par-test.sh`、`./scripts/doc-consistency.sh`
