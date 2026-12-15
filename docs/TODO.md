# 未完成工作清单

> 性质：**跨轮次的工作台账**，不是设计文档。每条只回答「还差什么」，**不复述设计**。
>
> 收录判据：设计已写完或 ADR 已 accepted，而**代码里确实还没有**，且**值得动手**。
> 「有意不做」不进本清单（那是设计决策，归 ADR / 设计文档的条件项）。
>
> 维护约定：**完成即删条目**（不写「已完成」）。
>
> 基线：`master` @ `fc9f343`（核实于 2026-12-08）。

---

## 待办

- **`llm-api-unavailable`：200 + 非 SSE 错误体（网关登录页 / 502 页）仍产出 `Ok(空)`** —— 只判了 `status.is_success()` 而不看 `Content-Type`，最终落成 `StopReason::NoOutput`（`crates/ys-loop/src/basic.rs:921`、`adapters/model-openai-compatible/src/lib.rs:651`），可见但**判定仍不是故障**。
- **`subagent-budget`：`Explore` 软提醒阈值待定** —— `child_limits_for` 只压 `max_rounds` 到 16，`soft_round_advice_at` 仍继承父级默认 60（`apps/coding-agent/src/subagent.rs:1126`、`crates/ys-component/src/limits.rs:14`）⇒ 软提醒对 `Explore` 永不触发。
- **`PendingResults` 是进程级、会话无关** —— 别的会话遗留的结果会投给当前会话（`apps/coding-agent/src/subagent.rs:198`、`:275`）。
- **`BoundarySource::has_pending_steer()` 无生产消费者** —— 自标「供将来的长工具使用」（`crates/ys-protocol/src/boundary.rs:333`），唯一消费者是 `adapters/tools-basic/src/bash.rs:1393` 的测试；公共 API，删前需核外部实现方。
- **Termux R2：`bash` 输出 `read_to_end` 无界累积** —— 截断在最后才做（`adapters/tools-basic/src/bash.rs:372`、`:377`），改照 `adapters/tools-basic/src/exec.rs:142` 的 `run_bounded` 语义，无契约变更可直接做。
- **`kill_group` 在 `sweep` / `kill_entry` 路径仍是同步 fork** —— `adapters/tools-basic/src/background.rs:143`（`Doomed::kill`）、`:924`（`kill_entry`）仍调同步 `kill_group`，彻底解决需把 `sweep` 改异步。
