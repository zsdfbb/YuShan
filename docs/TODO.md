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

- **`BoundarySource::has_pending_steer()` 无生产消费者** —— 背景：探针自标「供将来的长工具使用」（`crates/ys-protocol/src/boundary.rs:333`），唯一消费者是 `adapters/tools-basic/src/bash.rs:1504` 的测试；要做：确认无外部实现方后删除，或接上真实的长工具消费者。
- **后台命令杀进程仍是同步 fork** —— 背景：`sweep` / `kill_entry` 路径调同步 `kill_group`（`adapters/tools-basic/src/background.rs:143`、`:924`），fork 期间会卡住协调线程；要做：把 `sweep` 改成 async 并改用 `kill_group_async`。
