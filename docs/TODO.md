# 未完成工作清单

> 性质：**跨轮次的工作台账**，不是设计文档。
>
> 收录判据：设计已写完或 ADR 已 accepted，而**代码里确实还没有**，且**值得动手**。「有意不做」不进本清单。
>
> 写法：**每个待办只占一个条目**，在该条目里用通俗语言说明**背景**与**要做什么**，不复述设计、不拆成多行表格。
>
> 维护约定：**完成即删条目**（不写「已完成」）。
>
> 基线：`master`（核实于 2026-12-24）。

---

## 待办

- **能力测试（公开 benchmark + 读数补齐）**：现在只有零散的测量 —— `e2e_bench.rs` 的只读提示基准、`scripts/audit.py` 的成本与启动 RSS、debug 日志的逐轮读数，没有一套可重复的「固定模型 + 固定任务集」评测。目标是用 DeepSeek 跑 Terminal-Bench（coding，CPU-only 子集）与 GAIA dev 文本可解子集（办公/助理），把总 token、停止原因、RSS 峰值、压缩次数、工具调用统计补进读数，并汇到同一份汇总格式；结果只能报「YuShan harness + DeepSeek」的组合分。现状与待澄清项见 `docs/arch/capability-benchmark/context.md`（方案设计尚未做）。

- **自学习回路（知识分层）**：`docs/arch/knowledge-layers/design.md`（proposed）定了五层知识的分层、写入门槛与「回合之外复盘」的学习触发，但按该文 §10 只有项目级记忆通了，还差五件事：`~/.yushan/USER.md` 用户画像落点不存在（`remember` 只能写项目级）；技能只读且仅启动时扫一次；人的约定文件无字节上限；记忆写入不可撤销；学习回路本身未实现。已定先做 `USER.md` 一个 `Layer` 变体 + `remember` 必填 `scope` 参数，不动既有语义。

- **Windows 适配**：现在只跑 Linux / macOS，无设计文档（要做先走 `arch-explore`）。已知硬阻塞：`ys-seabox` 只有 Linux（Landlock+seccomp）/ macOS（Seatbelt）两条路，其它 target 是 no-op 兜底，无 Windows 沙箱；`tools-basic` 硬编码 `sh -c` 与 `libc`（`fork`/`kill`/`waitpid`、后台进程组），全仓 `libc::` 引用 193 处；`apps/ys-agent` 与 `ys-tui-coding` 的 `[target.'cfg(unix)'.dependencies]` 无 Windows 分支；微信通道的 `flock` 无 `LockFileEx` 对应物。依据见 `docs/arch/weixin-channel/review.md` §7.3、`docs/arch/tools-align-pi/context.md:118`、`docs/arch/worktree/context.md:136`。
