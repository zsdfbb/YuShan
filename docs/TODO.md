# 未完成工作清单

> 性质：**跨轮次的工作台账**，不是设计文档。
>
> 收录判据：设计已写完或 ADR 已 accepted，而**代码里确实还没有**，且**值得动手**。「有意不做」不进本清单。
>
> 写法：**每个待办只占一个条目**，在该条目里用通俗语言说明**背景**与**要做什么**，不复述设计、不拆成多行表格。
>
> 维护约定：**完成即删条目**（不写「已完成」）。
>
> 基线：`master` @ `6618127`（核实于 2026-12-20）。

---

## 待办

- **普通模式也要有「无清单提醒」** —— 现在只有 `/goal` 模式会在清单为空时发提醒（`goal_state.rs` 的 `plan_remind`，上限 `NO_PLAN_REMIND_LIMIT = 5`）；普通模式空清单直接 `Stop(NoPlan)` 结束，模型可能全程不写清单。要做：回合链已跑若干回合且清单仍为空时，追问输入带一句提醒（复用 `plan_remind`，同样封顶）。注意提醒走 `Role::Harness` 尾插，不命中缓存，必须封顶。验收：普通模式空清单跑多回合时出现提醒、次数封顶、`goal` 模式行为不变。

- **M1.5：补齐插件内核可达性（无消费者，机械）** —— `ys-plugin` M1 已落地（`crates/ys-plugin`），但内核的可替换点仍不可达：`AgentBuilder` 的 `loop_impl` 字段存在却没有 `agent_loop` setter（`crates/ys-runtime/src/builder.rs`），`Summarizer` 仍是 `BasicLoop` 内部直接构造 `ModelSummarizer`（`crates/ys-loop/src/basic.rs:957`、`:1007`），`ApprovalChain` 全仓无引用。要做：加 `AgentBuilder::agent_loop(...)` setter、`Summarizer` 上 `RuntimeContext`、补 `ApprovalChain` 组合器。验收：既有测试全绿、零行为变化、`prefix_fingerprint_is_anchored_and_stable` 绿（设计见 `docs/arch/plugin-kernel/context.md` §9）。

- **M2：第一批真实迁移（触发消费者）** —— M1.5 完成后，把 `tools-web` / `tools-todo` / `tools-memory` 表达成 `Plugin`、`toolset.rs` 装配表改读插件、`agent-loop` 作服务插件（可被第三方替换），让 `ys-plugin` 从「无人用的内核」变成真实装配面。验收：`prefix_fingerprint` 字节不变、卸载插件后其工具与 prompt 段完全消失、`/new` 与 `--resume` 不回归；期间 `ToolPlugin` 并存，做完再写 ADR supersede ADR-0021 决策 3（设计见 `docs/arch/plugin-kernel/context.md` §9）。
