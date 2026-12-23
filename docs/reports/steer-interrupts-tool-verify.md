# 验收报告 — 插话打断工具（quick）

## 测试合同（Phase 1 原样誊抄）

| # | 条目 | 优先级 | 验收方法 | 结果 |
|---|---|---|---|---|
| C1 | 探针非消费：`has_pending_steer` 为真后 `take()` 仍取回那条 `Steer` | 必测 | `boundary::tests::test_has_pending_steer_is_non_destructive` | ✅ |
| C2 | 探针只认 `Steer`：`Compact` / `Deferred` / `Abort` 不置位 | 必测 | `boundary::tests::test_has_pending_steer_ignores_other_variants` | ✅ |
| C3 | 队列 `[Compact, Steer]` 取走 `Compact` 后探针仍为真 | 必测 | `boundary::tests::test_has_pending_steer_survives_non_steer_take` | ✅ |
| C4 | 插话 ⇒ 子进程被杀（`Stop::Steered`），已捕获输出交还，插话留在队列 | 必测 | `exec::tests::test_run_bounded_steer_mid_run_stops_it` | ✅ |
| C5 | `Abort` 优先于 `Steer` | 必测 | `exec::tests::test_run_bounded_abort_wins_over_steer` | ✅ |
| C6 | `Compact` 不打断（跑到 `Eof`） | 必测 | `exec::tests::test_run_bounded_compact_does_not_stop_it` | ✅ |
| C7 | bash 插话 ⇒ ≤5s 收场、`is_error=false`、已产出 stdout 回喂、两段文案齐、插话留在队列 | 必测 | `bash::tests::test_bash_steer_mid_command_stops_it` | ✅ |
| C8 | 插话已到 ⇒ 同批剩余串行调用不执行、不发 `ToolCall`、配对完整 | 必测 | `basic::tests::steer_skips_remaining_serial_calls_in_batch`（含 I7 断言：插话只进会话一次 + `UserMessage` 只 emit 一次） | ✅ |
| C9 | `ChildBoundary` 探针只看 `own`（父插话不打断子） | 必测 | `subagent::tests::child_boundary_steer_probe_reads_only_own` | ✅ |
| C10 | TUI 两句文案 + 「已进入上下文」只在 `UserMessage` 到达后出现 | 必测 | `app::tests::test_note_steered_says_interrupting_then_entered_context` | ✅ |
| C11 | 变异靶子全部被抓住 | 必测 | `python3 scripts/mutation.py steer --force` | ✅ 5/5 |
| C12 | 全量测试 | 必测 | `./scripts/par-test.sh` | ⚠️ 仅环境预存失败（见下） |
| C13 | 函数长度 / 函数名 lint + 注释审计 | 必测 | `lint-fn-length.py` / `lint-fn-name.py` / `audit.py comments` | ✅ |

## 全量测试

`./scripts/par-test.sh` 返回 1（失败目标 = 3 个），失败项全部是**基线同样失败**的环境问题：

| 失败项 | 原因 | 基线复现 |
|---|---|---|
| `ys-seabox` `landlock_test`（6 条） | 本机 Landlock 不可用（`PermissionDenied`） | ✅ 基线同样失败 |
| `ys-seabox` `namespace_test`（2 条）/ `capability_test`（1 条） | 本机 user namespace 不可用（uid / caps 断言失败） | ✅ 基线同样失败（两者均已 `git stash` 后单跑复现） |
| `assembly::tests::plan_bash_cannot_write_inside_workspace` | `PermissionDenied`（HOME 下建目录） | ✅ 基线同样失败（已 `git stash` 后单跑复现） |

`ys-seabox` 与本次改动无依赖关系（`crates/ys-seabox/Cargo.toml` 不依赖任何被改的 crate）。

全量日志：`/tmp/par-test-final2.log`（修完 P0/P1 后的最后一次）。

关键包的测试计数（修完 P0/P1 后）：`ys-tools-basic` **347 passed**（+7 新测试）、
`ys-loop` **159 passed**（+1 `steer_skips_parallel_segment_too`）、`ys-protocol` 全绿。

## 变异验证（`scripts/mutation.py steer`）

| # | 注入 | 期望红 | 实际 |
|---|---|---|---|
| 1 | 探针扫队列时也认 `Deferred`/`Compact` | `test_has_pending_steer_ignores_other_variants` | ✅ 红 |
| 2 | 探针顺带消费队首 | `test_has_pending_steer_is_non_destructive` | ✅ 红（另 1 条也红） |
| 3 | exec 主循环命中探针后仍返回 `Eof` | `test_run_bounded_steer_mid_run_stops_it` | ✅ 红 |
| 4 | `Steered` 结果置 `is_error: true` | `test_bash_steer_mid_command_stops_it` | ✅ 红（另 1 条也红） |
| 5 | `skip_reason` 漏掉 steer 分支 | `steer_skips_remaining_serial_calls_in_batch` / `steer_skips_parallel_segment_too` | ✅ 红 |

## 独立复核（deep）

**orchestrator 自检（shallow 部分）**：

| 检查点 | 结果 |
|---|---|
| `finish` 的 `unreachable!()` 是否可达 | 不可达 —— `Err(WaitOutcome::Steered)` 分支在通配分支之前 |
| `wait_for_completion` 两阶段都映射 `Interrupt::Steer` | ✅ 阶段 A `:720`、阶段 B `:742` |
| `drain_after_kill` 超时后 `abort` 安全 | ✅ `JoinHandle::abort` 走 `raw.remote_abort()`，之前 poll 过无影响 |
| Steered 传 `exit_code=None` 给 `with_denied_notice` | ✅ 不误报「沙箱拒绝」 |
| `read`/`ls`/`write`/`edit` 不轮询边界 | ✅ 它们靠 `skip_reason` 在 `Serial` 段被跳过；**`Parallel` 段不跳过**（`Abort` 也不跳，既有形状）→ 已写入 design-final 已知边界 |
| design §4 I7 测法（插话只进会话一次） | 补断言（会话命中数 == 1、`UserMessage` 事件数 == 1） |
| design §4 I8 测法（`ToolCall` 事件数） | 已对齐为 = 0（原文写 = 1） |

**独立 subagent 复核（sa9.1，只读，基线 diff `ace5a928`）—— 3 P0 + 4 P1，全部核实为真并已修**：

| # | 问题 | 处理 |
|---|---|---|
| P0-1 | `drain_after_kill` 超时后返回空输出但 `STEER_NOTE` 仍说「上面是已产出的输出」⇒ 谎报 | ✅ `STEER_LOST_NOTE` 常量 + `finish_steered` 在 `lost` 时拼进 note |
| P0-2 | `Parallel` 段无 skip 判据 ⇒ 只读工具照常跑（I8 缺口） | ✅ `run_parallel_segment` 在 emit 前调 `skip_reason`（`abort` 也一并统一了）；新测试 `steer_skips_parallel_segment_too` |
| P0-3 | ocr 在 Steered 且 stdout 空时 `silent_failure = true` ⇒ 谎报「引擎故障」 | ✅ `silent_failure = stop != Steered && is_silent_failure(..)` |
| P1-4 | `STEER_NOTE` 与 design §1.1 「逐字沿用旧英文原文」矛盾 | ✅ design §1.1 改为中文实际文案（仓库 `35f80c0` 已全中文化），并改口径为「意思沿自旧版」 |
| P1-5 | Steered 分支 `exit_code=None` ⇒ 沙箱拒绝归因失效 | ✅ `with_denied_notice` 在 `blocked().is_some()` 时也走归因（`attr = blocked.is_some() || exit_code.is_some()`） |
| P1-6 | 阶段 B 命中 Steer 后 `finish` 再 `drain_after_kill` 已消费的 `JoinHandle` ⇒ **panic** | ✅ `WaitOutcome::Steered { taken: Option<..> }`：阶段 B 把已取走的输出随结局带去；新测试 `test_bash_steer_stage_b_keeps_drained_output`（变异注入复现了 `JoinHandle polled after completion`） |
| P1-7 | 变异靶子漏了「`skip_reason` 漏掉 steer」 | ✅ 新增第 5 条靶子 ⇒ **5/5 被抓住** |

结论：**通过**（全部 P0/P1 已修）。

## 计划外改动

无。改动文件清单：10 个生产文件 + `scripts/mutation.py` + 4 个文档
（`docs/design.md` §12、`docs/adr/0064`、`docs/adr/0091`、`docs/design-final/{steer-does-not-interrupt,steer-interrupts-tool}.md`）。

## 基线

`BASELINE: ace5a92878c00ec6a3bf34feb23792d2a7f3b089`
`BACKUP: sw-backup/steer-interrupts-tool`（原始 HEAD `e39a991`）
`SNAPSHOT: .git/sw-snapshot-steer-interrupts-tool.txt`

> 基线 commit 是工作流建的（把两份设计文档一起提交了）。如需把改动收成单个 commit：
> `git reset --soft e39a991` 后重新提交。
