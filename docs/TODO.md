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

- **Windows 适配**：平台层已落地（`docs/arch/windows/final.md`）：`shell.rs` 分 `cmd /C`、进程树终止走 `taskkill`、单实例锁走 `LockFileEx`、`ys-agent` 的 `[target.'cfg(windows)'.dependencies]` 已在。Windows 沙箱后端已落地**并真机实测可用**（`docs/arch/windows-sandbox/design.md`、`docs/adr/0103-windows-sandbox-backend.md`、`docs/arch/windows/final.md` §3.2）：`crates/ys-seabox/src/windows/` 用 AppContainer + Job Object，`tools-basic/launch.rs::build_config` 有 Windows 分支；`ys-seabox check` 报 AppContainer / Job Object 均 available，写越界路径被拒（os error 5），写工作区成功。**未实现**：凭据拒绝清单（`WindowsConfig.credential_paths` 有字段但不生效）、网络按端口控制、`sandbox_applicable()` 的 Windows 真探测（仍恒 `false` ⇒ 靠它当守卫的沙箱用例在 Windows 上全跳）、`--windows-*` 的 CLI flag（只有库 API）、平台互斥检查的 Windows 分支（`--landlock` / `--seccomp-*` / `--mac-*` 在 Windows 上被静默忽略，设计要求硬错）。**搜索工具已落地**：`grep` / `find` 在 Windows 上不再降级到不存在的 POSIX `grep` / `find`，而是 `rg`/`fd`（PATH）→ Windows 自带 `findstr` / `where /r`（见 `docs/test-matrix.md` 的「Windows 搜索降级后端」条）；**验收缺口**：`cargo-build.sh` / `doc-consistency.sh` 仍是 sh 脚本，Windows 上无 `sh`（只能靠 Git 自带的 bash 跑）；全量测试入口已统一成 **跨平台** 的 `python scripts/par-test.py`（删掉 `.sh` / `.ps1` / `.cmd` 三个实现，两边同一条命令；见 `docs/test-matrix.md` 的「Windows 测试入口」条），已在本机 Windows 跑通；**仍缺**：`cargo-build.sh` 与 `doc-consistency.sh` 的 Windows 版本；`par-test.py` 在 Windows 上默认并行度 2（4 路时 `degraded_search` 超它自带的 30s 闸）。

- **沙箱与 OS 层隔离的缺口**：`ys-seabox` 默认开、只包外起命令，下列四处还没补（按 ADR-0096 的新定位，OS 层强制点归本仓，所以这些是欠账而不是有意不做）。**① Linux 没有凭据拒绝** —— `CREDENTIAL_PATHS` / `credential_paths` 只在 macOS 分支生效，Linux 侧零命中，而 Landlock 是 grant-only、`/:ro` 覆盖全盘 ⇒ `~/.ssh` 可读；**现有机制表达不了「可写工作区但不能碰某个目录」**，要么把 `/:ro` 拆成白名单目录，要么明写进风险说明。**② 能力探测失败是降级直通** —— `launch.rs` 探不到沙箱就把 `Exec.sandbox` 置空并给一条 hint 照常裸跑（`docs/arch/sandbox/final.md`「探测与降级」），要补一个默认关闭的 fail-closed 档，否则会破坏现行为不变量。**③ 没有资源上限** —— 只有超时与进程组杀，无 CPU / 内存 / 进程数 / 磁盘配额（**进程数那一项的处理见「进程数过载」条目**）。**④ 网络默认全通** —— `docs/arch/sandbox/final.md:127` 明写两平台默认放网，`ys-seabox` 的 `NetAccess::{Deny, Loopback, Ports}` 与 `with_unshare_net` 已存在但 `build_config` 一次没用。逐项判定与分批顺序见 `docs/arch/clawteam-requirement-fit/context.md`、`docs/arch/enterprise-collab-security/context.md`；审批侧（`AutoApprove` 两处装配）另见 `docs/arch/dynamic-authorization/context.md`。

- **基于意图的动态授权 + 权限最小化**：现在「放宽」的唯一路径是改 `config.toml` 再重启 —— 两个生产装配点都装 `AutoApprove`，沙箱档位（`rw`/`ro`/`off`）在装配期冻结，`Exec` 只在 `/resume` 与切角色时整体替换，没有「用户到底想让我干什么」这层信息参与判定。要做的是一条从**用户意图**倒推授权范围的链路：从本轮请求推导出意图与所需能力，只给完成该意图所必需的最小权限（默认档位也相应收紧：整盘默认拒读 + 白名单放回、凭据目录不可读、网络默认关、内置文件工具收进工作区边界），越界或超出意图的调用先经 TUI 人工确认再放宽（一次性 / 本会话 / 持久化，另有整体 bypass，授权状态可见可撤销），模型不得自行提权，`plan` 恒 `ro` 不可绕过，非交互模式要有明确降级策略。**已知代价、要算清楚**：意图推导和「这条调用是否仍在意图内」的判定本身要花额外 token（多一次模型调用，或每轮多带的意图/策略前缀），需要在设计里量化并给出不额外烧 token 的做法（如意图只在回合起点算一次并缓在会话里、首轮与轮内复用），别默认每工具调用问一次模型。需求侧起点见 `docs/arch/dynamic-authorization/context.md`（方案设计尚未做，先走 `arch-design`）；最小化侧与上一条「沙箱与 OS 层隔离的缺口」重叠，逐项判定见 `docs/arch/clawteam-requirement-fit/context.md` 与 `docs/arch/enterprise-collab-security/context.md`。

- **进程数过载**：运行期会出现大量 `ys-agent` 进程把系统拖到过载。实测（macOS、release）每次 `ys-agent __fsop` 约 2.8 ms、私有脏页 2.2 MB（RSS 6.7 MB）；全仓没有**进程数**上限 —— 现有四个上限（4 个在跑子 agent、每批 4 个并行工具、`bash_bg` 4 条、单次工具 300 秒）都不统计进程数，也就是上一条的 ③。四个候选（**均未定案**，完整实测与候选的深谈记录见 `tmp/refactor-candidates-process-overload.md`）：① **把进程数上限收进 `Exec`** —— 六类派生点没有统一入口、各自实现就是六份判据，设名额池、派生前取名额、结束后归还（旁路的 `kill_group` / `ulimit` 探测用的 `sh` 要么收进来要么明确豁免）；② **`__fsop` 从「每次一个进程」改成「每会话一个常驻子进程」** —— `FsRunner` 接口不变只换实现，`edit` / `ls` / `view_image` 的两次请求合并成一次；**与 ADR-0102「每次调用一个子进程」的选择冲突**，需重开那个 ADR；③ **合并「在跑子 agent」的三份状态**（`LiveSubagents` / `SubagentHandles` / `PendingResults`）并让 `subagent_list` 带基本信息（拉起上下文、解析后的模型名等）—— 边界与测试决策已定（见 `tmp` 文档 §2.1），可直接进提交计划；④ **上限对模型看不见且同一个词两处意思不同** —— 提示词只说「最多并行 4 个子 agent」，每回合 16 次派发的总上限不可见。**已否决的候选**：拆成独立小二进制（每次只省不到 1 MB 私有内存与 ≈1 ms 墙钟，**不减少进程个数**）。建议顺序 ① → ② → ③ → ④，只做一件就选 ①。

- **`docs/arch` 目录数量过多（低优先级）**：四个过程目录合并成「一个需求一个目录」后，顶层已 170 个目录。其中 39 个只有 plan / report / note，正文却指向某个已落地的目录（如 `deepseek-search` 指 `tools-web`、`tui-todo-improve` 指 `coding-agent-tui`），另有 23 个只有 `context.md` 的未做需求与本清单重叠，170 个里有 30 个在全仓零引用。**要做什么**：把这批一次性素材收拢、把未做需求与本清单的关系理顺，让顶层只留带设计或落地结论的需求。做法尚未定，约定见 `docs/arch/README.md`。
