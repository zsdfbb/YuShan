# 插话打断工具 — 架构设计

## 1. 做成什么样子

用户按回车插话（`Boundary::Steer`）之后，**正在跑的那个工具在 ≤100ms 内自己收场**，
带着已经产出的输出回喂给模型；同批剩下的工具调用不再执行，轮边界立刻消费插话，
模型下一轮看到的是「被打断的结果 + 用户的新要求」—— 而不是 10 分钟后才看到。

**这不是新特性**：commit `4f2f3fd` 实现过一模一样的语义，`f8d34d5`（ADR-0064）把它删了。
本设计的产出是**把删掉的那套恢复回来，并补上当时没有的两处**：
`ChildBoundary` 的探针（当时恒 `false`、被误当成「故意如此」）与
「同批剩余调用也跳过」的判据（当时只看 `is_aborted()`）。

### 1.1 产物一：被插话打断的 bash 结果（模型看到的原文）

用户插话时 `bash` 正在跑 `sleep 300`（第 7 秒），结果长这样 —— `is_error = false`：

```
[output above]

[bash: 命令被用户插话打断。插话会在本批工具调用结束后进上下文 —— 先读它再决定下一步。
上面是打断前已产出的输出；那之后的部分没有执行。]
```

正文是 `ys_tool::tail` 截过的已有输出（与既有渲染同一形态），notice 追加在正文之后、
退码行之前（`render_result` 的既有位置）。**没有退码行** —— 退出码传 `None`（是我们杀的）。

> 这段 notice 的**意思**沿自 `4f2f3fd` 的 `STEER_NOTE`（当时是英文），但仓库在
> `35f80c0` 把发给模型的文案全中文化了 ⇒ 本设计取**中文版**（意思逐句对应）。

### 1.2 产物二：被插话时未执行的工具结果（模型看到的原文）

同一批里 `bash` 之后还有 `write` / `edit`：它们**不进入执行**，也不发 `ToolCall` 事件
（与既有 `Abort` 的「工具未执行：本回合已取消」同形、同一处判定，`basic.rs:1109`）：

| 工具 | 结果正文 | `is_error` |
|---|---|---|
| `bash`（正在跑） | 已产出输出 + `STEER_NOTE` | `false` |
| `write` / `edit`（同批，未开始） | 沿用既有 `Abort` 的文案形状 | `false` |
| `grep` / `find`（已开始，被打断） | 已命中的行 + notice | `false` |
| `ocr`（已开始，被打断） | 已解析的行 + notice；**不再试下一个后端** | `false` |
| `webfetch` / `websearch`（已开始） | `抓取被用户中止。` / `搜索被用户中止。`（**复用既有 `Aborted` 文案**） | `false` |

「已开始被打断」的 `grep` / `find` 用回 `4f2f3fd` 的 notice 臂。`killed_by_us` 口径不变
（`grep.rs:234`）—— `Steered` 自然算「是我们杀的」，不谎报「无匹配」。

### 1.3 产物三：TUI 上的两行

用户提交插话的那一刻（`note_steered`，`crates/ys-tui-coding/src/app.rs:415`）：

```
  用户行：先别跑测试了，把那个接口改一下
  已插话：正在打断当前工具…
```

插话真进上下文（`UserMessage` 事件到达）时补一行：

```
  已插话：已进入上下文
```

改动只有两处：`app.rs:419` 的文案换成「正在打断当前工具…」，以及
`apply_user_message` 里 `suppress_user_echo > 0` 的分支（`app.rs:330-333`，目前直接
`return`）补画那行「已进入上下文」。

### 1.4 用户看到的一次会话

```
用户> 帮我把所有测试跑一遍，然后修掉失败的
（模型第 1 轮：bash「cargo test」开始跑，预期 8 分钟）

用户> 先别跑测试了，把那个接口改一下        ← 回车插话

  已插话：正在打断当前工具…
  已插话：已进入上下文

（0.1s 内：cargo test 进程组被杀，结果 = §1.1 的原文）
（模型第 2 轮看到的上下文末尾 = 被打断的 ToolResult + 用户那句「先别跑测试了…」）
（模型：好的，先看接口 —— 不再继续等测试）
```

## 2. 模块划分与落点

**没有新模块、没有新 crate、没有新文件。** 全部落点都在现有文件里：

| 层 | 落点 | 改什么 |
|---|---|---|
| 协议 | `crates/ys-protocol/src/boundary.rs:20` | `trait BoundarySource` 加 `fn has_pending_steer(&self) -> bool { false }`（**原文恢复**：`4f2f3fd` 的 trait 文档如上） |
| 协议 | `boundary.rs:35` | `QueueBoundarySource::has_pending_steer` 扫队列：`queue.iter().any(\|b\| matches!(b, Steer(_)))`（恢复原实现；**不加字段**） |
| 工具 | `adapters/tools-basic/src/exec.rs:118` | `Stop` 加 `Steered`；`poll_child`（`:294`）在 `is_aborted` 后加探针分支（恢复原实现） |
| 工具 | `adapters/tools-basic/src/bash.rs:66` | `WaitOutcome` 加 `Steered`；`Interrupt`（`:78`）加 `Steer`；新增 `drain_after_kill` + `PIPE_SETTLE` + `steered_result`（**三个都是恢复**） |
| 工具 | `grep.rs:320` / `find.rs:201` / `ocr/mod.rs:314` | `match stop` 补臂（编译器强制）；ocr 短路候选链（`:256`） |
| 工具 | `adapters/tools-web/src/net.rs:183` | `wait_aborted` 同时探两个信号；`FetchError::Aborted` 复用 |
| 循环 | `crates/ys-loop/src/basic.rs:1109` | `Serial` 跳过判据扩到 `is_aborted() \|\| has_pending_steer()` |
| 应用 | `apps/ys-agent/src/subagent.rs:125` | `ChildBoundary::has_pending_steer` **只读 `own`**（不透传父） |
| TUI | `crates/ys-tui-coding/src/app.rs:419` + `app.rs:330` | 两句文案 + 「已生效」挂点 |

**不加的东西**：不加 `AtomicBool` 字段（锁内扫队列就够，队列长度 0–2）、
不加 `Arc<Mutex<TailCapture>>`（`drain_after_kill` 已解决取回输出）、
不加 per-tool 的 `interrupt_behavior` 策略（无第二个消费者）、不加 `ys-tool` 共享等待器。

## 3. 关键数据流

1. **用户插话**：`submit` → `is_turning` 为真 → `note_steered` + `send_steer` →
   `push(Boundary::Steer)`（`QueueBoundarySource::push`，持锁入队）。
2. **工具在自己的 100ms 轮询点看见它**：`poll_child`（`exec.rs:294`）与 `wait_interrupt`
   （`bash.rs:86`）调 `has_pending_steer()`（锁内扫队列，**不消费**）。
3. **工具自己收场**：命中 ⇒ 杀进程组（`terminate` / `kill_group_async`，与 `Aborted` 同一段）
   ⇒ `drain_after_kill`（`timeout(PIPE_SETTLE, join(out_task, err_task))`）取回已产出输出
   ⇒ `steered_result` 渲染 `is_error=false`（§1.1）。
4. **同批剩余调用**：回到 `execute_tool_calls` 的循环，探针仍为真 ⇒ 剩下的 `Serial` 调用
   填空结果、不发 `ToolCall`（`basic.rs:1109`）。
5. **轮边界**：`drain_boundary`（`basic.rs:132`）`take()` 到那条 `Steer` ⇒ append + emit
   `UserMessage` ⇒ 下一轮 `ModelRequest` 带上插话。

**失败与竞态分支**：

| 情形 | 行为 |
|---|---|
| 探针为真但工具已自然结束 | 正常路径（`Eof`），插话留给下一轮边界 —— 今天的行为不变 |
| `drain` 已经 `take()` 走 | 探针立刻变假（扫的是当前队列），工具继续跑 |
| `Abort` 与 `Steer` 同时在队列 | `is_aborted()` 先判 ⇒ `Stop::Aborted` / `Cancelled`；`Steer` 随队列废弃（不变） |
| 队列是 `[Compact, Steer]` | 扫队列 ⇒ 仍为真（`take()` 清位写法会在这里出错） |
| 孙进程仍持管道写端 | `PIPE_SETTLE`(2s) 到期 ⇒ `abort` 两个排空任务、输出为空 + `STEER_LOST_NOTE`（不谎报「已产出输出有效」） |
| 阶段 B（排空已 EOF）命中插话 | 输出已在阶段 A 取走 ⇒ `Steered { taken: Some(..) }` 随结局带去；**不得**再 poll 已消费的 `JoinHandle`（会 panic） |
| 批内多个并发只读工具 | **在 emit `ToolCall` 之前就按 `skip_reason` 跳过**（与串行段同口径）；`collapse_tool_results` 按原序组装，配对不变 |
| 已撞 deadline 转后台（`bash.rs:668`） | 转后台已发生，随后 background 经 `Deferred` 回投 —— 竞态可接受，不特殊处理 |

## 4. 有界性与可测不变量

| # | 不变量 | 测法 |
|---|---|---|
| I1 | 探针**不消费队列**：探针为真后 `take()` 仍取回那条 `Steer` | `boundary.rs` 单测（既有 `len` 断言可复用） |
| I2 | 探针**只认 `Steer`**：`Compact` / `Deferred` 不置位 | 单测：推 `Compact` 后探针假、工具跑到 `Eof` |
| I3 | `Abort` 优先于 `Steer` | `exec.rs` 单测：同时推 ⇒ `Stop::Aborted` |
| I4 | 插话打断的延迟 ≤ `ABORT_POLL_INTERVAL`(100ms) | `bash.rs` 用例计时 |
| I5 | 打断结果是 `is_error = false`、含已产出输出、**无退码行** | `bash.rs` 单测断言正文与 `is_error` |
| I6 | `ChildBoundary` 只看 `own`：父有 `Steer` 时子的探针为假 | `subagent.rs` 单测 |
| I7 | 轮边界仍是**唯一**消费点：一轮里 `Steer` 只进会话一次 | 循环级用例：下一轮请求里插话出现恰好一次 |
| I8 | 同批剩余 `Serial` 调用不执行 | `ys-loop` 用例：`ToolCall` 事件数 = 0、工具调用计数 = 0 |

## 5. 成本基线

| 项 | 数字 | 来源 |
|---|---|---|
| 探针一次 | 锁 + 扫长度 0–2 的 `VecDeque`，约 25ns | **估算**（x86 常见量级） |
| 探针频率 | 每工具 10 次/秒 ⇒ 约 0.25µs/s | 由上一条推算 |
| 对比：一次 `sleep(ABORT_POLL_INTERVAL)` | 100ms | 常量（`exec.rs:18`） |
| 插话到工具收场 | ≤100ms（轮询）；收输出正常路径 <1ms，兜底上界 2s | 常量推算 |
| 插话到模型看到 | + 剩余工具收尾 + 一次轮边界 drain | 通常 <1ms |
| 该省的等待 | 一次 `bash` 最长 300s（默认 `bash_timeout`）/ 搜索 60s | `basic.rs:79-81`、`lib.rs:182` |
| 改动面 | 约 130 行生产代码（`4f2f3fd` 的实现已可逐字对照） | **估算** |

探针成本在 100ms 轮询下**不可测** ⇒ 取舍不靠性能，靠语义。

## 6. 风险

| 风险 | 影响 | 缓解 |
|---|---|---|
| 半截输出被模型当完整答案 | 中 | `STEER_NOTE` 逐字沿用（已说清「anything after that point did not run」） |
| 模型重试同一条长命令 | 中 | 同上；可证伪：看回放里是否重复发同一命令 |
| 默认实现在新实现方上静默失效 | 中 | 契约测试（每个实现方各调一次），trait 文档写明「默认 `false`」 |
| `PIPE_SETTLE` 到期仍拿不到输出 | 低 | 结果里明说；可证伪：`setsid` 孙进程用例 |
| `!cmd` 执行期间的第二条插话被丢弃 | 低（既有行为） | 本次不改；见 §12.2 |
| 两条旧契约测试变红 | 必然 | 一并改写回「打断 + 部分输出」（`exec.rs:593`、`bash.rs:1546`）；**它们正是 `f8d34d5` 改写出来的那两条** |
| 与 ADR-0064 的结论相反 | 需要文档 | 新 ADR 明确推翻它，见 §8.3 |

## 7. 测试矩阵

| 层 | 用例 |
|---|---|
| `ys-protocol` | I1 探针非破坏性；I2 `Compact`/`Deferred` 不置位；`Minimal` 仍编译（默认实现） |
| `tools-basic/exec` | `push(Steer)` ⇒ `Stop::Steered` + 进程已死；`Steer`+`Abort` ⇒ `Aborted`；只推 `Compact` ⇒ `Eof` |
| `tools-basic/bash` | I4 延迟上界；I5 `is_error=false` + 含已产出 stdout；`Steered` 两阶段（阶段 A / B）都命中（阶段 B 不得二次 poll 已消费的 `JoinHandle`）；`PIPE_SETTLE` 到期退化 + 「输出未能取回」 |
| `tools-basic/grep`·`find`·`ocr` | 新臂穷举；ocr 候选链**短路**（不试下一后端）；Steered 不判 `silent_failure` |
| `ys-loop` | 复用 `SteerMidRunModel` 形状：长工具期间推 `Steer` ⇒ 被打断 + 下一轮请求带上插话（I7 插话只进会话一次）；I8 同批剩余调用跳过（串行段 + 并行段）；`steer_arriving_during_final_answer_is_not_lost`（`basic.rs:4130`）仍绿 |
| `ys-agent` | I6 `ChildBoundary` 只看 `own` |
| `ys-tui-coding` | 两句文案 + 「已进入上下文」只在 `UserMessage` 到达后出现 |

变异靶子（`scripts/mutation.py steer`，5/5 被抓住）：① 探针扫队列时也认 `Deferred`/`Compact`；
② 探针顺带消费队首；③ exec 命中探针仍返回 `Eof`；④ `Steered` 结果置 `is_error: true`；
⑤ `skip_reason` 漏掉 steer 分支。

> `4f2f3fd` 时的变异靶子是「把 `has_pending_steer()` 从主循环删掉 ⇒ 第一条变红」
> （ADR-0064 验证节记录了它当时抓到的 `left: Aborted, right: Eof`）。本设计把靶子反向写。

## 8. 决策与否决理由

### 8.1 核心决策：这是**恢复**，不是新设计

仓库里已经有完全同形的实现（`4f2f3fd`），被 `f8d34d5` 按 ADR-0064 删除。**逐字恢复**
`has_pending_steer`（trait + 实现 + 文档）、`Stop::Steered`、`Interrupt::Steer`、
`WaitOutcome::Steered`、`drain_after_kill` + `PIPE_SETTLE`(2s)、`steered_result` + `STEER_NOTE`、
`grep`/`find` 的 notice 臂。

三份候选方案（最小复杂度 / 可扩展优先 / 性能与资源优先）在这一点上**都指向同一处**：
它们不约而同给出的最小解，与 `4f2f3fd` 的现成实现几乎逐行重合（连「用默认实现 + 扫队列
而不是加字段」的选择都一样）。这既佐证了最小解的稳定性，也说明**不需要重新设计**。

### 8.2 补上 `4f2f3fd` 缺的两处

1. **`ChildBoundary::has_pending_steer` 只读 `own`**（`apps/ys-agent/src/subagent.rs:125`）。
   旧实现恒 `false`（`ADR-0064` 说「从一开始就恒 false」），而 `f8d34d5` 删掉它时把它
   连同「理由」一起删了；现在 `ChildBoundary` 只有 `take`/`is_aborted`。
   **必须补**：不补的话子 agent 里的工具在父插话时不会收场。
2. **`Serial` 剩余调用的跳过判据**（`crates/ys-loop/src/basic.rs:1109`）。
   旧实现只看 `is_aborted()` ⇒ 同批剩下的 `write`/`edit`（不轮询边界）照样执行完。
   改成 `is_aborted() \|\| has_pending_steer()` —— 这是本次唯一**新的**行为。

### 8.3 否决了什么

- ❌ **per-tool `interrupt_behavior` 策略（`Cancel | Block`）**：可扩展候选提出，对标
  Claude Code 的 `StreamingToolExecutor`。**否决** —— 今天所有工具都该是 `Cancel`，
  这个枚举没有第二个消费者。
- ❌ **`ys-tool/src/interrupt.rs` 共享等待器**：同上，三处各自 5 行轮询，抽出来省不到 10 行。
- ❌ **`Arc<Mutex<TailCapture>>` 共享句柄**：`drain_after_kill` 已解决取回输出，不必给每个
  8KiB 读块加一次锁。
- ❌ **`AtomicBool` + `take()` 取空后清位**（草案原方案，也是性能候选的方案）：
  队列可混 `Compact` ⇒ `[Compact, Steer]` 取走 `Compact` 时会误清。扫队列就没有这个问题
  —— `4f2f3fd` 已经是扫队列。
- ❌ **`Boundary::interrupts() -> Interrupt{None,Steer,Abort}` 三值枚举**：可扩展候选引入的
  新类型层次。两个 bool 已够表达。
- ❌ **`!cmd` 直执行也打断**：那条路径不是回合、没有轮边界消费插话（`app_loop.rs:1529`
  对 `Steer` 是 `continue`，且有测试 `cancel_on_abort_ignores_steer` 锁定该行为）。
  **有意不做**，见 §9。
- ❌ **给打断加超时**：ADR-0064 已否决同形状。本设计的 `PIPE_SETTLE` 是**收输出的上界**，
  不是打断阈值 —— 这个区分也是 `4f2f3fd` 已有的。

### 8.4 与 ADR-0064 的关系

**推翻它**。ADR-0064 的「决策 1（工具只响应 `is_aborted()`）」被本设计取消；它保留的部分：
「工具不消费队列」「`Compact` 仍等工具跑完」「只有 `Abort` 能取消整回合」。
需要新增 ADR（`docs/adr/0091-steer-interrupts-tool.md`）并更新
`docs/design-final/steer-does-not-interrupt.md`。

> ADR-0064 的「明确否决」节里写的「❌ 只对 `Steer` 不打断、`Compact` 仍打断（代号「甲」）」
> 与本次不冲突：我们恢复的正是「只对 `Steer` 打断、`Compact` 仍等」—— 也就是当时被它
> 以「用户选乙」为由否决的甲。**这个选择要重新问用户**（见 §12）。

## 9. 明确不做

- 不打断**模型流式输出**（Step 6 `complete`）—— 独立后续项。
- 不打断子 agent：`subagent_async` 已是后台分离任务；`subagent_send` 仍走「子自己的轮边界」。
- 不改 `Abort` 语义、不改 `Compact` 仍等工具跑完。
- **`!cmd` 直执行**（`app_loop.rs:853`）不打断 —— 它不是回合，没有轮边界；
  `cancel_on_abort_ignores_steer` 这个测试锁着它。
- 不做按工具声明的打断策略（§8.3）。

## 10. 接口预留

- `has_pending_steer()` 的默认实现 `false` 是**为未来实现方**留的口子：谁需要被插话打断，
  谁覆写。今天只有 `QueueBoundarySource` 与 `ChildBoundary` 覆写。
- 若将来出现「插话不该打断的慢工具」（可 checkpoint 的长任务），那时再引入按工具的策略 ——
  现在没有第二个消费者。

## 11. 相关文档

- 上下文：[context.md](./context.md)
- 草案（已被本设计部分推翻）：`tmp/steer-interrupts-tool-design.md`
- **旧实现**：commit `4f2f3fd`（引入）、`f8d34d5`（删除，含完整 diff 与理由）
- 被推翻的 ADR：[ADR-0064](../adr/0064-steer-does-not-interrupt.md)
- as-built（待更新）：[design-final/steer-does-not-interrupt.md](../../design-final/steer-does-not-interrupt.md)

## 12. 确认记录

- [x] **是否接受「恢复甲」** —— 用户已确认：**恢复**。ADR-0091 据此成立。
- [x] **`PIPE_SETTLE` 沿用 2s** —— 用户已拍（理由见 §12.1）。
- [x] **`!cmd` 维持不做** —— 用户已拍（理由见 §12.2）。

### 12.1 `PIPE_SETTLE`：建议沿用 2s，不缩到 250ms

- 它只在「组杀后写端仍未关闭」这个**推定不可达**的分支上生效；正常路径（组一死 ⇒ 写端
  关闭 ⇒ 排空任务立即收束）**<1ms**。所以 250ms 买到的是不可测的收益。
- 反过来，缩到 250ms 的风险是「慢机器 / 大缓冲管道下丢掉本该能拿到的输出」—— 那条分支
  本来就罕见，一次丢输出比多等 1.75s 更糟。
- 与既有余量相容：内层 deadline 留 `DEADLINE_MARGIN`(5s) 给收尾，2s 收尾仍在其内。
- 恢复旧实现时不顺带改数值 ——「逐字恢复」的纪律。

> §1/§5 的延迟承诺要说清的是「**正常路径 <1ms**，兜底 2s」，而不是「≤100ms 恒成立」。

### 12.2 `!cmd`：建议维持不做

三条并列理由：

1. **它本来就不是 agent 在干的活**。用户的目标是「agent 还在继续做他之前的事情」；
   `!cmd` 是用户自己敲的命令，已有专门的取消手段 —— Esc（`run_shell_wait` 把
   `Boundary::Abort` 转进 `local`，`app_loop.rs:1569`）。
2. **今天不接的理由是结构性的**：`!cmd` 不是回合，没有轮边界消费插话
   （`app_loop.rs:1529` 对 `Steer` 是 `continue`），且有 `cancel_on_abort_ignores_steer`
   锁着该行为。接上 `local` 只会让插话**被丢弃**（`local` 无消费者）。
3. **一条真实的边角要说清**：回合成外执行 `!cmd` 时 `is_turning` 为 `false`
   （`RequestStarted` 只置 `command_in_flight`，`app.rs:157`），所以用户此时敲的第一条消息
   走 `begin_local_turn`（把 `is_turning` 置 true）并被排成「下一回合」；若此时再敲第二条，
   它**会**以 `Steer` 发到 `boundary_rx`，而 `run_shell_wait` 的 `Some(Boundary::Steer(_)) => {}`
   （`app_loop.rs:1577`）会**静默丢弃**它。这是本次不改的既有行为 —— 如果将来要修，
   正确的做法是「把插话转发回外层、留到下一回合」，那属于「排队」而不是「打断」，
   是另一个需求。
