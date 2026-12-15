# 未完成工作清单

> 性质：**跨轮次的工作台账**，不是设计文档。
>
> 收录判据：设计已写完或 ADR 已 accepted，而**代码里确实还没有**，且**值得动手**。「有意不做」不进本清单。
>
> 写法：**每个待办只占一个条目**，在该条目里用通俗语言说明**背景**与**要做什么**，不复述设计、不拆成多行表格。
>
> 维护约定：**完成即删条目**（不写「已完成」）。
>
> 基线：`master` @ `814c5ae`（核实于 2026-12-08）。

---

## 待办

- **网关 200 + 非 SSE 错误体被当成正常空回答** —— 背景：网关返回登录页 / 502 页时 HTTP 200 但正文不是 SSE，现在只判 `status.is_success()` 不看 `Content-Type`，最终落成 `StopReason::NoOutput`（可见但不是故障判定）；要做：在 `adapters/model-openai-compatible/src/lib.rs:651` 后校验响应类型，非 SSE 时按故障报错而非空输出（`crates/ys-loop/src/basic.rs:921`）。
- **`Explore` 子 agent 的轮数软提醒永不触发** —— 背景：`Explore` 硬上限 16 轮，`child_limits_for` 只压 `max_rounds`，`soft_round_advice_at` 仍继承父级默认 60（`apps/coding-agent/src/subagent.rs:1126`、`crates/ys-component/src/limits.rs:14`）；要做：为 `Explore` 定一个小于 16 的软提醒阈值（待定，如 10）。
- **子 agent 结果表进程级、跨会话串台** —— 背景：`PendingResults` 不分会话，别的会话遗留的未投递结果会投给当前会话（`apps/coding-agent/src/subagent.rs:198`、`:275`）；要做：按会话隔离投递，或未投递结果退回上游并永不过期。
- **`BoundarySource::has_pending_steer()` 无生产消费者** —— 背景：探针自标「供将来的长工具使用」（`crates/ys-protocol/src/boundary.rs:333`），唯一消费者是 `adapters/tools-basic/src/bash.rs:1393` 的测试；要做：确认无外部实现方后删除，或接上真实的长工具消费者。
- **Termux：`bash` 输出在内存里无界累积** —— 背景：`read_to_end` 先把全部 stdout / stderr 收进内存，截断在最后才做（`adapters/tools-basic/src/bash.rs:372`、`:377`），长输出会撑爆进程；要做：照 `adapters/tools-basic/src/exec.rs:142` 的 `run_bounded` 改成有界收集（无契约变更，可直接做）。
- **后台命令杀进程仍是同步 fork** —— 背景：`sweep` / `kill_entry` 路径调同步 `kill_group`（`adapters/tools-basic/src/background.rs:143`、`:924`），fork 期间会卡住协调线程；要做：把 `sweep` 改成 async 并改用 `kill_group_async`。
