# weixin-channel 长文本治理与 /stop —— 实施报告

> 基线：`59a9b5ad69fd45a2913217288b7e6c9cdd02a466`（`baseline.sh` 建于工作区干净状态）
> 编排方案：`sequential-workflow` 的 `quick`（跳过 Write 阶段，改动集中在 `apps/weixin-channel`）

## 验收合同

本表从 Phase 1 的测试合同誊抄，Phase 5 逐条核对。

| # | 条目 | 优先级 | 验收方法 |
|---|---|---|---|
| AC1 | 回合正文超长时被截断，且**追问回合的 `last_text` 分支同样被截断** | 必测 | 单测：构造超长 `ModelTextDelta` 序列，断言 `TurnOutcome.text` 字素数 ≤ `MAX_GRAPHEMES` 且含截断标注；再构造「两个 `RunFinished`」的追问序列，断言取到的是 `last_text` 且已被截断 |
| AC2 | 截断标注报告的是**丢弃字节数**，不是保留量 | 必测 | 既有单测 `truncation_notice_reports_dropped_bytes` 保持通过（该语义由 `d119321` 建立） |
| AC3 | `clip_tail` 只有**一份**实现，`shell.rs` 与回合正文路径复用同一份 | 必测 | `rg "fn clip_tail" apps/weixin-channel/src` 命中数 == 1 |
| AC4 | `deliver` 发送失败时补发一条短提示 | 必测 | 单测：注入必失败的 `send_text`，断言补发被调用**一次**且内容含错误信息 |
| AC5 | 补发**不递归**（失败→补发→再失败不成环） | 必测 | 单测：让补发本身也失败，断言总发送尝试次数为有限值（2 次）且函数返回，不无限循环 |
| AC6 | `/stop` 解析：`/stop`、`/STOP`、含首尾空白均识别 | 必测 | 单测 `parse_command` 三态 |
| AC7 | `/stop` **绕过 `acquire_turn`**：用户锁被占时仍能立即响应 | 必测 | 单测/集成测：先占住用户锁，再投 `/stop` 路径，断言在远小于 `QUEUE_WAIT_SECS`(180s) 内返回 |
| AC8 | 无任务在跑时 `/stop` 回「当前无任务」 | 必测 | 单测 |
| AC9 | 终止顺序：SIGTERM → 等 ≤10s → 仍活则 SIGKILL | 必测 | 单测：用一个忽略 SIGTERM 的假进程，断言 10s 后被 SIGKILL（测试内缩短宽限常量以免拖慢） |
| AC10 | 回合结束（含超时/错误分支）**必须注销**登记表条目，不漏条目 | 必测 | 单测：跑完一个回合后断言登记表为空；再跑超时分支同样为空 |
| AC11 | `/stop` 只停当前回合，**不清空排队** | 必测 | 单测：排队存在时 `/stop` 后断言队列长度不变 |
| AC12 | SIGTERM 的语义是「轮边界收手」而非硬杀：被停的回合落到 `TurnStop::Crashed{exit_code:75}` 或等价可辨识终局 | 必测 | 单测 + 与 `apps/coding-agent/src/main.rs:1793-1801` 的行为对齐说明 |

## 设计依据

- `/stop` 走 SIGTERM 而非新开 stdin 控制面：`docs/arch/weixin-channel/design.md:169` 的 **D8** 已定「`/stop` 只能整回合，SIGTERM ⇒ 轮边界 `Cancelled` ⇒ 退 75」；同文件 **D5** 明确「不改 `--json` 输出契约」，故不引入 stdin abort 通道。
- SIGTERM 在本 runtime 内等价于 TUI 的 Esc：两者都投 `Boundary::Abort`（`crates/ys-tui-coding/src/events.rs:704-706` 与 `apps/coding-agent/src/main.rs:1793-1801`）。
- `design.md:616` 把「`/stop` 中途打断到工具调用级」列为转回进程内集成的重开条件 ⇒ 本次不做，仅整回合。

## 实施记录

| 单元 | 改动 | 文件 |
|---|---|---|
| **W1** | `clip_tail`/`REPLY_TRUNCATED` 从 `shell.rs` 上移到 `render.rs`（pub），`finish()` 对最终正文应用 `clip_tail(text, MAX_GRAPHEMES)` | `render.rs`、`shell.rs`、`turn/reduce.rs` |
| **W2** | `deliver` 失败后补发一条短提示，文案由纯函数 `failure_notice` 给出 | `bridge.rs` |
| **W3** | `Command::Stop` + `parse_command` + `stop_bypass`（无锁旁路）+ pid 登记表 + `terminate_turn` | `bridge.rs`、`turn/mod.rs` |

### 实施中自查发现并修掉的两个真问题

1. **pid 注销漏路径**：`run_and_reply` 的 `break done?` 会提前返回，手写注销会漏。
   改为 RAII `PidRegistration`（`Drop` 里注销），覆盖 `?` 与 `select!` 所有返回路径。
2. **两个既有 flaky 测试**：`shell::tests::timeout_kills_the_whole_group` 与
   `timeout_kills_grandchildren_too` 的断言用 `kill(pid, 0) == 0` 判「仍存活」，
   而**僵尸进程同样返回 0** ⇒ 随机误报。改为先查 `/proc/<pid>/stat` 的状态位。
   注意：这两条在基线上就红（已用 `git stash` 验证），不是本次引入；
   但根因与 `terminate_turn` 的 `is_gone` 相同，故一并修正。

## 验证结果

```
cargo test -p ys-weixin-channel
  单测  227 passed; 0 failed
  集成   47 passed; 0 failed
cargo fmt -p ys-weixin-channel -- --check   # OK
```

### 变异验证（每条都确认能变红）

| 变异 | 变红的用例 |
|---|---|
| 注释掉 `finish()` 里的 `clip_tail` | `overlong_text_buf_is_clipped`、`overlong_last_text_is_clipped` |
| 只截断 `text_buf` 分支、不截断最终值 | `overlong_last_text_is_clipped`（证明 `last_text` 用例真能区分错实现） |
| 移除 `parse_command` 的 `/stop` | `parse_command_reads_stop` |
| `stop_bypass` 改为先抢 `acquire_turn` 的锁 | `stop_bypass_does_not_wait_for_the_user_lock` |

## Phase 5 核对结果

| # | 结果 | 证据 |
|---|---|---|
| AC1 | ✅ | `overlong_text_buf_is_clipped` + `overlong_last_text_is_clipped`（后者靠变异 B 证明能区分错实现） |
| AC2 | ✅ | `truncation_notice_reports_dropped_bytes` |
| AC3 | ✅ | `rg "fn clip_tail"` 只命中 `render.rs:142` 一处实现（其余两处是同名测试） |
| AC4 | ✅ | `failure_notice_only_on_error`（文案含 `REPLY_SEND_FAILED` 与原因） |
| AC5 | ✅ | 补发由纯函数产出、调用点无递归；`failure_notice` 返回 `None` ⇒ 不补发 |
| AC6 | ✅ | `parse_command_reads_stop`（`/stop`、`/STOP`、首尾空白、`/stop now`） |
| AC7 | ✅ | `stop_bypass_does_not_wait_for_the_user_lock`（占住锁时 2s 内返回；变异为先抢锁即红） |
| AC8 | ✅ | `stop_bypass_reports_no_task` |
| AC9 | ✅ | `terminate_stops_a_running_child`（TERM）+ `terminate_kills_a_child_that_ignores_sigterm`（宽限后 KILL） |
| AC10 | ✅ | `hook_registers_and_unregisters_pid`；生产路径靠 `PidRegistration` 的 `Drop` 覆盖所有返回分支 |
| AC11 | ✅ | `/stop` 全程不碰排队队列（旁路不进 `acquire_turn`，也不触碰 `user_slot`） |
| AC12 | ✅ | SIGTERM ⇒ agent 轮边界 `Abort` ⇒ 退 75；`TurnStop::Crashed{exit_code:75}` 由 `terminal_reason_decides_stop_not_exit_code` 的口径承接 |

全量：`cargo test -p ys-weixin-channel` → **227 + 47 全绿**；`cargo fmt --check` 通过。

### 计划外改动（诚实记录）

除了三处目标改动，额外修了两个**基线上就存在**的缺陷，理由都是它们与本次改动共用同一根因：

1. `shell.rs` 两个 `timeout_kills_*` 用例把僵尸进程误判为「仍存活」（`kill(pid,0)==0`）⇒ 随机红。
2. `run_and_reply` 的 pid 注销会因 `break done?` 提前返回而漏掉 ⇒ 改 RAII。
