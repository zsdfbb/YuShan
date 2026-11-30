# ADR-0077：`subagent_list` 工具——派发前可查在跑清单

状态：已采纳

## 背景

`SubagentHandles` 一直维护着「谁在跑」的真值（`live_labels()`），但只有 TUI 侧栏读它
（`apps/coding-agent/src/view.rs:157`）。模型侧的可见性只有派发那一刻拿到的 handle 字符串。

后果在本仓真实发生过：一个单元的 subagent 变慢（仍在正常输出，只是文件还没落盘），
主 agent 把它判成「挂了」又派了一个同任务的 —— 两个 writer 交替写同一批文件，
最后以编译错误收场。当时模型**没有任何途径**知道「已经有一个在跑同一个单元」。

`take_dispatch_slot`（`subagent.rs:1045`）是唯一的限流，但它是**每回合派发总数**上限
（16），不去重、不看任务内容，因此拦不住这类重复。

## 决策

新增 `subagent_list` 工具：无入参，返回当前仍在跑的子 agent（handle + 主题）与条数。
`SubagentRunner` trait 增加 `live() -> Vec<(String, String)>` 供它取数，默认实现返回空。

```
2 sub-agent(s) still running. If one of them already covers your task, use
`subagent_send` to steer it instead of dispatching a duplicate:
- sa1.1: U1 骨架
- sa2.3: U3 ilink
```

没有在跑的时候明说 `No sub-agents are running.` —— 而不是返回空串让模型猜。

提示词侧（`tool_prompts.rs` 的 guideline）要求**派发前先查**：若已有覆盖同一任务的就
`subagent_send`，不新开一个。

## 为什么不把清单塞进 `subagent_async` 的返回值

试过，是错的：那条路径的信息**在派发完成之后**才到。此时第二个 agent 已经起来了，
清单只能让模型事后知道自己干了重复的事 —— 而它需要的是在按下派发键**之前**做判断。
判断必须在动作之前有输入，这是工具的时序属性，不是文案问题。

## 为什么值得付工具面的代价

工具表有三条按字节固定的契约，加一个工具要同时改：

- 父表元数（`toolset.rs` 的 `17`、`assembly.rs` 的 `16` / `17`）
- 追加段顺序断言（`bash_bg, subagent_async, subagent_list, subagent_send, todo[, remember]`）
- 父表指纹锚 `fp_parent`（`0x746521a6e1f6d434`）

新工具插在 `subagent_async` 之后、`subagent_send` 之前 —— 子表仍是父表 JSON 的字节前缀，
因为追加段只在末尾增长。

## 为什么只是提示，不是硬拒

按同样 label 或相似度拒绝派发，会在「确实需要重派」（旧的已被 kill、或任务本来就该拆）
时误伤，而且相似度判定会把「同一单元的第二半」当成重复。可见性解决的是
「无感知重派」，这是本仓踩到的实际形态；硬拒留给上层按需实现。

文件级写权租约属于沙箱/权限范畴，按 `AGENTS.md` 的硬性约束由上层项目解决，不进本仓。

## 后果

- `ys-tool` 仍零 tokio、零模型/会话类型（新方法只用 `String`）
- 清单是**当下快照**：子 agent 收尾时 `Weak` 升级失败即从表里消失（`live_labels` 既有语义）
- 模型若查了清单仍选择重派，行为与改动前一致 —— 本改动提供信息，不改变权限
