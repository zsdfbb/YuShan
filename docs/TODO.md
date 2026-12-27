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

- **Windows 适配**：平台层已落地（`docs/design-final/windows.md`）：`shell.rs` 分 `cmd /C`、进程树终止走 `taskkill`、单实例锁走 `LockFileEx`、`ys-agent` 的 `[target.'cfg(windows)'.dependencies]` 已在。Windows 沙箱后端已落地**并真机实测可用**（`docs/arch/windows-sandbox/design.md`、`docs/adr/0097-windows-sandbox-backend.md`、`docs/design-final/windows.md` §3.2）：`crates/ys-seabox/src/windows/` 用 AppContainer + Job Object，`tools-basic/launch.rs::build_config` 有 Windows 分支；`ys-seabox check` 报 AppContainer / Job Object 均 available，写越界路径被拒（os error 5），写工作区成功。**未实现**：`StdioTarget::Files` 的沙箱路径、凭据拒绝清单、网络按端口控制。

- **沙箱与 OS 层隔离的缺口**：`ys-seabox` 默认开、只包外起命令，下列六处还没补（按 ADR-0096 的新定位，OS 层强制点归本仓，所以这些是欠账而不是有意不做）。**① 内置文件工具不做路径边界检查** —— `write.rs:44`、`read.rs:84`、`edit.rs:919`、`ls.rs:54`、`grep.rs:129`、`find.rs:76` 全是 `workspace.join(path)`，绝对路径直接逃出工作区、`..` 不拦，`view_image.rs:194` 的 `resolve()` 更明写「绝对路径原样使用」；要加 canonicalize 后的 `starts_with(workspace)` 闸（符号链接指向外面算越界）。**② `ocr` 在沙箱外** —— `ocr/mod.rs:264` 固定传 `&Exec::unsandboxed()`，`OcrTool` 没有 `with_exec`。**③ Linux 没有凭据拒绝** —— `CREDENTIAL_PATHS` / `credential_paths` 只在 macOS 分支生效，Linux 侧零命中，而 Landlock 是 grant-only、`/:ro` 覆盖全盘 ⇒ `~/.ssh` 可读；**现有机制表达不了「可写工作区但不能碰某个目录」**，要么把 `/:ro` 拆成白名单目录，要么明写进风险说明。**④ 能力探测失败是降级直通** —— `launch.rs` 探不到沙箱就把 `Exec.sandbox` 置空并给一条 hint 照常裸跑（`docs/design-final/sandbox.md`「探测与降级」），要补一个默认关闭的 fail-closed 档，否则会破坏现行为不变量。**⑤ 没有资源上限** —— 只有超时与进程组杀，无 CPU / 内存 / 进程数 / 磁盘配额。**⑥ 网络默认全通** —— `docs/design-final/sandbox.md:127` 明写两平台默认放网，`ys-seabox` 的 `NetAccess::{Deny, Loopback, Ports}` 与 `with_unshare_net` 已存在但 `build_config` 一次没用。逐项判定与分批顺序见 `docs/arch/clawteam-requirement-fit/context.md`、`docs/arch/enterprise-collab-security/context.md`；审批侧（`AutoApprove` 两处装配）另见 `docs/arch/dynamic-authorization/context.md`。
