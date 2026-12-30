# ADR-0091: 插话打断工具（恢复「甲」）

## Status

accepted（2026-12-22）—— 用户已确认选择「恢复」【2026-12-22】。
推翻 [ADR-0064](0064-steer-does-not-interrupt.md) 决策 1；后者的「已接受的代价」不再成立。

实现已落地，asm-built 见 [docs/arch/steer-interrupts-tool/final.md](../arch/steer-interrupts-tool/final.md)。

## 背景

ADR-0064 之后，用户插话（`Boundary::Steer`）只在轮边界被消费，而后者的到达时间 =
「当前轮所有工具跑完」。用户报告的实际问题是「**插话响应不及时，agent 还在继续做他
之前的事情**」：一个 8 分钟的 `cargo test` 会让插话 8 分钟后才进上下文。

这个特性**在仓库里曾经存在**：commit `4f2f3fd` 实现了「插话打断工具 + 部分输出回喂」，
commit `f8d34d5` 按 ADR-0064 把它删掉（净减 289 行）。ADR-0064 当时请用户在两种方案里选，
用户选了「乙」（行为统一、最简），否决了「甲」（只对 `Steer` 打断、`Compact` 仍等）。
现在目标变了，需要重新选。

## 决策

**1. 恢复 `4f2f3fd` 的实现，逐字沿用。**

`BoundarySource::has_pending_steer()`（默认 `false`）、`QueueBoundarySource` 的扫队列实现、
`Stop::Steered`、`Interrupt::Steer`、`WaitOutcome::Steered`、`drain_after_kill` +
`PIPE_SETTLE`(2s)、`steered_result` + `STEER_NOTE`、`grep`/`find` 的 notice 臂 ——
全部照搬旧实现，文案也不改（`STEER_NOTE` 已准确说了「为什么停 / 插话在哪 / 已产出部分有效」）。

**2. 补上旧实现缺的两处。**

- `ChildBoundary::has_pending_steer` —— 旧实现恒 `false`，本次实现为**只读 `own`**。
  父的插话不打断子的工作（与 ADR-0064 的这句一致：父插话不该以「孩子命令莫名提前中止」
  的形式表现出来）。
- `Serial` 剩余调用的跳过判据（`crates/ys-loop/src/basic.rs:1109`）——
  旧实现只看 `is_aborted()`，同批剩下的 `write`/`edit` 照样执行完。改成
  `is_aborted() || has_pending_steer()`。**这是本次唯一的新行为。**

**3. 探针是**扫队列**，不是加字段。**

`queue.iter().any(|b| matches!(b, Steer(_)))`。不加 `AtomicBool`（草案曾建议，但那要处理
`take()` 取走非 `Steer` 时的清位问题）；不加 `read_guard`。队列长度 0–2，锁已在 `push`/`take` 里。

**4. `Compact` 仍不打断。**

`/compact` 仍等工具跑完 —— 这是 ADR-0064 的「已接受的代价」，本次不变。
探针只认 `Steer`（`Deferred` 也不算：后台结果不该杀掉正在跑的工具）。

**5. `!cmd` 直执行不打断。**

那条路径不是回合、没有轮边界消费插话（`app_loop.rs:1529`），且
`cancel_on_abort_ignores_steer` 锁着该行为。硬接上会让插话凭空消失。

## 明确否决

- ❌ **per-tool 的 `interrupt_behavior`（`Cancel | Block`）策略**：对标 Claude Code 的
  `StreamingToolExecutor`。今天所有工具都该是 `Cancel`，这个枚举没有第二个消费者。
- ❌ **把三处轮询抽成 `ys-tool` 的共享 `wait_interrupt()`**：三处各 5 行，抽出来省不到 10 行。
- ❌ **把 `TailCapture` 改成 `Arc<Mutex<..>>` 共享句柄**：`drain_after_kill` 已经能取回输出，
  不必给每个 8KiB 读块加锁。
- ❌ **给打断加超时**：`PIPE_SETTLE` 是**收输出的上界**，不是打断阈值。

## 已接受的代价

- **模型会看到一批被中断的 error 形状结果**（`is_error=false`，但带 notice），
  可能重复发同一命令。缓解：notice 里明说「anything after that point did not run」。
- **`PIPE_SETTLE` 到期（2s）仍拿不到输出** ⇒ 退化为空输出 + 明说。推定不可达（杀组后
  写端关闭），但要保留这条兜底。
- **两条现有契约测试要改回旧行为**（`exec.rs:593`、`bash.rs:1546`）——它们正是
  `f8d34d5` 写出的「不被打断」断言。

## 相关

- [ADR-0064](./0064-steer-does-not-interrupt.md) —— 被本决策推翻（决策 1）；
  「`Compact` 仍等」保留。
- [ADR-0052](./0052-compact-at-round-boundary.md) —— 决策 3（`Compact` 不打断）仍是活文档。
- [ADR-0013](./0013-cancel-token-removal-boundary-source.md) —— `Boundary` 的出处。
- 设计：[../arch/steer-interrupts-tool/design.md](../arch/steer-interrupts-tool/design.md)
- 上下文：[../arch/steer-interrupts-tool/context.md](../arch/steer-interrupts-tool/context.md)
