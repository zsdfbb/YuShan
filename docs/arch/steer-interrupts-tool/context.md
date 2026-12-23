# 插话打断工具（Steer → 打断当前工作）— 架构上下文

> 目标：解决「插话响应不及时，agent 还在继续做他之前的事情」。
> 输入草案：`tmp/steer-interrupts-tool-design.md`（2026-12-22，已 gitignore）。
> 关系：部分改写 [ADR-0064](../../adr/0064-steer-does-not-interrupt.md) 与
> [design-final/steer-does-not-interrupt.md](../../design-final/steer-does-not-interrupt.md)。

## 概述

用户插话（`Boundary::Steer`）今天只在**轮边界**生效，而轮边界要等当前轮的所有工具跑完。
本需求要让插话**缩短正在执行的工作**，而不是等它自然结束。

## 现有架构

### 模块边界

| 层 | 角色 | 落点 |
|---|---|---|
| 协议 | `Boundary` 枚举 + `BoundarySource` trait（零 tokio） | `crates/ys-protocol/src/boundary.rs:8`、`:20` |
| 循环 | 轮边界消费 `take()`；决定要不要打断 | `crates/ys-loop/src/basic.rs:132` `drain_boundary` |
| 工具 | 只探 `is_aborted()`，不消费队列 | `adapters/tools-basic/src/{exec,bash,grep,find,ocr}.rs` |
| TUI | 提交即本地回显 + 一句延迟说明 | `crates/ys-tui-coding/src/app.rs:415` `note_steered` |
| 应用 | 子 agent 自带 `ChildBoundary` | `apps/ys-agent/src/subagent.rs:125` |

### 核心抽象

- `Boundary::{Steer, Deferred, Compact, Abort}`（`boundary.rs:8-17`）。
- `BoundarySource` 只有两个方法：`take()`（非阻塞弹一条）、`is_aborted()`（永久置位）
  —— `boundary.rs:22`、`:25`。
- `QueueBoundarySource` 是唯一具体实现（`boundary.rs:35`）：`Mutex<Inner>`，`push` 时若为 `Abort` 顺带置位。
- 其他实现方（**加 trait 方法时都要改**）：
  - `ChildBoundary`（`apps/ys-agent/src/subagent.rs:125`）—— `take()` 只取自己那份，`is_aborted` 透传父。
  - `DecoupledBoundarySource`（`crates/ys-loop/src/lib.rs:807`，测试用，刻意不置 aborted）。
  - 测试桩 `StoredBoundary` / `ArmBoundary`（`adapters/tools-web/tests/tools.rs:1573`、`:1609`）。
  - `Minimal`（`crates/ys-protocol/src/boundary.rs:307`）—— 该测试的语义就是「trait 只要求这两个方法」。

### 关键数据流（今天）

1. TUI 提交普通消息且 `is_turning` ⇒ 本地回显用户行 + 「已插话：将在当前工具调用结束后生效」
   （`app.rs:419`）、`suppress_user_echo += 1`（`app.rs:421`），并 `push(Boundary::Steer)`。
2. `BasicLoop::run_round` 在 Step 4 调 `drain_boundary`（`basic.rs:1322`）；`while let Some(bnd) = boundary.take()`（`basic.rs:142`）
   ⇒ `Steer` append 进会话 + emit `UserMessage`（`basic.rs:144-153`）。
3. 工具侧：`exec.rs:294` 只探 `is_aborted()`；`bash.rs:86` 的 `wait_interrupt` 只认 `Interrupt::Abort`（100ms 轮询）。
4. 收场前还有一次轮边界拉取（`basic.rs:923` 与 `basic.rs:931`），防止最终答复窗口内的插话丢失。

### 外部依赖

无新增依赖。全部改动在仓内 crate，方向不变（`ys-protocol` 不含 tokio）。

## 约束

- 技术：`ys-core` / `ys-event` / `ys-protocol` **零 tokio**（探针必须是同步 `&self -> bool`）。
- 技术：注释最多一行；函数名 ≤32 字符、函数体 ≤100 代码行（`scripts/lint-fn-name.py` / `lint-fn-length.py`）。
- 技术：`BoundarySource` 是公共 trait —— 加方法要么给默认实现，要么改 5 个实现方。
- 演进：`has_pending_steer` 曾在 ADR-0064 被删（无生产消费者）。本需求让它回来，必须重新定义语义
  （严于旧版：`Steer` 命中即杀，`Compact` 仍等）。
- 性能：探针的感知延迟上界 = `ABORT_POLL_INTERVAL` 100ms（`exec.rs:18`、`bash.rs:15`）。
- 组织：规模 S–M（半天到一天）；测试与文档口径的比重大于代码。

## 需求范围

### 范围内

- 探针：`BoundarySource` 上新增**非消费**探针，只认 `Steer`（不认 `Compact` / `Deferred`）。
- `exec.rs` / `bash.rs`：探针命中 ⇒ 杀进程组 ⇒ 部分输出（截断尾部）作为工具结果回喂。
- `grep` / `find` / `ocr`：`Bounded.stop` 新变体的渲染（`grep.rs:234` 的 `killed_by_us` 口径能自然吸收）。
- TUI：从「将在…结束后生效」改成「正在打断…」，插话真进上下文时再补一行。
- 文档：新 ADR（改写 ADR-0064 的「已知边界」第 1 条）+ 更新 design-final + 补 `docs/design.md` §12 测试矩阵条目。
- **改写两条现有契约测试**（它们现在断言「不被打断」，本设计一上就红）：
  `adapters/tools-basic/src/exec.rs:593`、`adapters/tools-basic/src/bash.rs:1546`。

### 范围外（明确不做）

- 不打断模型流式输出（Step 6 `complete`）——独立后续项。
- 不打断子 agent：`subagent_async` 已是后台分离任务；`subagent_send` 是另一条路，仍走「子自己的轮边界」。
- 不改 `Abort` 语义；不改「探针不消费队列」；不改 `Compact` 仍等工具跑完。
- 不把半截命令转后台（那是超时路径，`bash.rs:566`）。

### 关键场景

- 场景 1（长 bash）：`sleep 300` 跑到第 5 秒用户插话 ⇒ ≤100ms 内进程组被杀，结果带「被用户打断」前导 + 已产出输出 ⇒ 下一轮请求里带上插话正文。
- 场景 2（长搜索）：`grep` 60s deadline 未到、用户插话 ⇒ 同样被打断，结果不谎报「无匹配」。
- 场景 3（同时 Abort + Steer）：`is_aborted()` 先判 ⇒ 走 `Cancelled`，插话随队列废弃（与今天一致）。
- 场景 4（只 `/compact`）：不打断，工具跑到自然 EOF（ADR-0064 的边界保持）。

### 边界 / 异常场景（草案遗漏，需在设计中回答）

- **批内剩余工具**：`Serial` 分支只在 `is_aborted()` 时跳过后续调用（`basic.rs:1109-1115`），不看 steer
  ⇒ 插话杀掉正在跑的 bash，同批剩下的 `write` / `edit`（不轮询边界）照样执行完。
- **`!cmd` 直执行**：用新建的 `QueueBoundarySource`（`apps/ys-agent/src/app_loop.rs:853`），外层
  `cancel_on_abort` 对 `Steer` 直接 `continue`（`app_loop.rs:1529`）⇒ 插话完全无反应。
- **ocr 候选链**：`AttemptError` 得到的失败会让 `run_candidates` 继续下一个后端（`ocr/mod.rs:256-262`），
  两个后端各 60s。Steered 若要生效，必须**终止整条链**，不能记成一条普通失败。
- **tools-web**：`wait_aborted`（`adapters/tools-web/src/net.rs:183`）是同一类等待点；测试桩 `ArmBoundary`
  把 `is_aborted()` 当「抓取已完成」用（`tests/tools.rs:1609`），接探针时容易被污染。
- **与 timeout 转后台竞态**：Steered 前一瞬撞 deadline 已过继后台（`bash.rs:599`）⇒ 后台命令仍通过 Deferred 回投，可接受。

## 已核实的实现事实（对草案的更正）

| 草案说法 | 实际 |
|---|---|
| `is_error: false` 为避免触发 `MAX_CONSECUTIVE_ERRORS` | 该守卫是**空实现**（`basic.rs:1163-1170` 循环体只有注释）。`is_error:false` 仍该保留（TUI 把它画成失败行，`transcript.rs:159`），理由换成「这不是失败」 |
| §3.2「Steered 与 Aborted 同一路」 | 不同：Aborted 走 `terminate()` 后 `out_task.abort(); err_task.abort()`（`bash.rs:608-614`），**丢掉全部输出**。要保留部分输出就必须改等其他长到 EOF（`TailCapture` 只在任务返回时 `into_vec()`，`bash.rs:230-240`），且此处没有剩余 deadline 兜底 |
| `AtomicBool` 在 `take()` 取空后清位 | 队列可混 `Compact`：`[Compact, Steer]` 取走 `Compact` 时清位会把仍有效的 Steer 探针清掉。bool 表达不了「队列里还有没有 Steer」 |
| 「改写三条旧契约测试」 | 只有 2 条存在；第三条 `subagent_tool_steer_mid_dispatch_does_not_abandon_it` 已随同步 `subagent` 工具删除（`apps/ys-agent/src/toolset.rs:830` 断言它必须不存在） |
| 「新增的只是『已生效』那行」 | `apply_user_message` 里 `suppress_user_echo > 0` 直接 `return`（`app.rs:330-333`），插话回声被吞，**没有挂点**，要新增 |
| 引用 `subagent.rs:134-139` | 该注释已随 `has_pending_steer` 一起删除 |
| design-final 落点表 | 仍写着 `SubagentTool::call` 直接 `runner.run(..).await`，该工具已删，表已过时 |

## 未澄清问题（已由 arch-design 定案）

- [x] **M1｜批内剩余工具与 `!cmd` 直执行**（`basic.rs:1109-1115`、`app_loop.rs:1529`）——
  批内剩余**纳入**（`Serial` 跳过判据扩到 `is_aborted() || has_pending_steer()`）；
  `!cmd` **不做**（不是回合、无轮边界；见 design §12.2）。
- [x] **M2｜探针形态** —— trait 加**默认实现 `false`**（`Minimal` 等不动），只让
  `QueueBoundarySource` 与 `ChildBoundary` 覆写；契约测试兜底。
- [x] **M3｜ocr 与 tools-web** —— ocr **终止候选链**；tools-web 把 `wait_aborted` 同时探两个
  信号、复用既有 `Aborted` 文案纳入。
- [x] **M4｜探针实现形态** —— **锁内扫队列**（`queue.iter().any(Steer)`），不加字段。
- [x] **M5｜`bash` 部分输出** —— 杀组后等两个排空任务，上界 `PIPE_SETTLE = 2s`（沿用 `4f2f3fd` 旧值），
  到期则 `abort` 两个任务、输出退化为空。

## 后续建议

- 设计已出：[design.md](./design.md)；决策记录：[ADR-0091](../../adr/0091-steer-interrupts-tool.md)。
- 实现前的最大发现：**这个特性在 commit `4f2f3fd` 实现过、被 `f8d34d5`（ADR-0064）删掉** ⇒
  本设计是恢复而非新作，`design.md` §8.1 列了逐字恢复的清单。
- §12 测试矩阵需补：探针非破坏性、探针优先级（Abort 先于 Steer）、Steered 结果非 error、
  `Compact`/`Deferred` 不触发探针、`ChildBoundary` 只看 `own`。
- 变异靶子：探针不置位 / 命中后仍返回 `Eof` / `Steered` 结果置 `is_error: true` / 探针顺手消费队首。
