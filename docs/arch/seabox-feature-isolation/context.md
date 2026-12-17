# ys-agent 适配 ys-seabox（feature 隔离）— 架构上下文

## 概述

把 `crates/ys-seabox` 的 OS 级沙箱作为**编译期可选能力**接入 `ys-agent` 的命令执行（`bash` / `bash_bg` / 搜索二进制），未启用的构建逐字节不变。

> 本文承接 `docs/arch/plan-mode/context.md` 切片 ①（决策 5：seabox 先落地，plan 模式只是它的第一个消费者），只覆盖「feature 隔离与外层适配」，不覆盖 plan 模式的模式状态机。

## 现有架构

### 模块边界

- **`crates/ys-seabox`（已在本仓，commit `1c3df41`）**：独立可发布 crate，**不依赖本仓任何其它 crate**（不用 `version.workspace` / `edition.workspace`）。**目前没有任何 crate 依赖它**（只有 `Cargo.toml` 的 workspace 成员表），即「已 vendored、零消费者」。
  - `default = ["cli"]`（拉 `clap` + `dirs`）；`--no-default-features` 下只有库 API + `anyhow`/`libc`（Linux 另加 `landlock`），二进制不构建。
  - 公开面：`Sandbox::from_config(SandboxConfig) -> anyhow::Result<Sandbox>`、`Sandbox::spawn(&CommandSpec, StdioConfig) -> anyhow::Result<SandboxChild>`、`Sandbox::execute(&CommandSpec) -> anyhow::Result<(CommandOutput, ExitReason)>`、`ExitReason` / `DenyMechanism` / `CommandSpec` / `StdioConfig`。
  - 线程性：`SandboxImpl: Send + Sync`（`lib.rs:758`）⇒ `Sandbox` 可 `Arc` 共享；`SandboxChildImpl: Send`（`lib.rs:723`）⇒ `SandboxChild` 是 `Send` 不是 `Sync`。
  - 内部无 tokio（全同步、单线程 poll 循环）。
- **`adapters/tools-basic`**：**没有任何 `[features]`**。三条真实 spawn 路径各自直连 `std::process::Command` / `tokio::process::Command`：
  | 位置 | 用途 | 现状特征 |
  |---|---|---|
  | `src/bash.rs:458` | `BashTool`（`sh -c`） | tokio `Command` + `process_group(0)` + 自管 deadline（与外层预算取小）+ 管上限 2 MiB/流 + 超限落盘 `<bg_root>/bash-full/` + 超时**过继后台**（`adopt_pid`，`bash.rs:564`） |
  | `src/background.rs:520` | `bash_bg` 启动（`sh -c FILE_LIMIT_SCRIPT …`） | `Stdio::from(File)` 落盘 + `ulimit -f` 兜底脚本 + `BgEntry.child: Option<tokio::process::Child>` |
  | `src/exec.rs:150` | `run_bounded`（`rg` / `fd` / `grep` / `find` 直连二进制） | 异步 drain 双管道 + `byte_cap` + 中止轮询 + 组杀 |
  - 另有两处**不该进沙箱**的 spawn：`src/proc_group.rs:19`（`kill -9 -<pid>`，杀的是宿主命名空间里的 pgid）、`src/background.rs:44`（`probe_ulimit_block` 探测块大小）。
- **`apps/ys-agent`**：**没有任何 `[features]`**（`Cargo.toml:6` 注明：TUI 抽走后本 crate 只剩接线器一条形态，旧 feature 已全部移除）。装配点是 `src/toolset.rs:41`（基础表 `BashTool`）与 `src/assembly.rs:278`（父表 `BashTool` + `BashBgTool`）；`src/app_loop.rs:848` / `:8274` 另有两处 `BashTool::new`（会话内 `/resume` 换工作区、TUI `!command`）。

### 核心抽象

- **`ys-seabox` 侧**：`SandboxConfig`（+ builder `with_landlock` / `with_mac_preset` / `with_mac_write` / `with_unshare_*` / `with_timeout` / `with_process_group`（默认 `true`））→ `Sandbox` → `CommandSpec` → `SandboxChild`；结果归因 `ExitReason::{Ok, Denied { mechanism, message }, Program(i32), InternalError(String)}`（`lib.rs:140`），另有 `CommandOutput { exit_code, blocked_syscall, stdout, stderr, timed_out }`。
- **`ys-tool` 侧**：`ToolError::{Execution, Timeout, PermissionDenied}`（错误文案面）；`ToolContext::boundary`（`BoundarySource`，中止）。
- **禁用**：plan-mode 决策 5 已定「**不定义沙箱抽象层、不包可替换 trait**」——本仓只消费 seabox，且硬约束禁止跨动态库边界传 trait object ⇒ 隔离只能靠 `#[cfg(feature = …)]` 分支，不是 trait 注入。

### 关键数据流

`ys-agent/toolset.rs` → `BashTool::new(workspace)` → `call()`：`plan_cd_strip` → spawn `sh -c` → 双管道 `drain_tail`（2 MiB 上限）→ `wait_interrupt(boundary)` / `wait_deadline` select → 结果 `render_result`（超限时落盘 + 截断提示）；超时在挂了 `backgrounds` 时 `adopt_pid` 交后台。

seabox 接入后这条链变成：`CommandSpec` 构造（**必须显式带 env**）→ `Sandbox` → `execute()` 或 `spawn(StdioConfig::Piped)` → 同样的结果渲染（`ExitReason::Denied` 另分支改写文案）。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| `crates/ys-seabox` | OS 沙箱 | 0.1.0（path） | 独立可发布，**无本仓依赖**；`default = ["cli"]` |
| `libc` | ys-seabox 内部 | 0.2 | ys-seabox 自带 |
| `landlock` | Linux 文件系统 ACL | 0.4 | 仅 `cfg(target_os = "linux")` |
| `clap` / `dirs` | ys-seabox CLI | 4 / 6 | 可选，`cli` feature 才拉；库消费者应 `default-features = false` |

## 约束

- **技术**（已核对的 seabox 行为，接入必须应对）：
  - **不继承父进程环境**：Linux `envp` 完全由 `spec.env` 构造（`linux/mod.rs:214-222`），macOS `cmd.env_clear(); cmd.envs(&spec.env)`（`macos/imp.rs:169-170`）⇒ 接入后若不同步传 `PATH` / `HOME` / `TMPDIR` 等，`sh -c` 会连 `ls` / `cargo` 都找不到。
  - **两平台配置面互斥，误用硬错误**：Linux 上 `--mac-*` 报错、macOS 上 `--landlock` / `--unshare-*` / `--seccomp-*` 报错 ⇒ 无法用一份 `SandboxConfig` 同时表达两平台策略，必须按 `cfg(target_os)` 分支构造（或 cfg-gate 的 builder）。
  - **Linux 空规则 = 不施加限制**：`prepare_ruleset_fd` 在 `landlock` 为空时返回 `None`（`linux/mod.rs:708`）⇒ 配不出规则就等于没沙箱，**不是** fail-closed。
  - **macOS 恒施加（fail-closed）**：`MacSandbox::new` 没有「未配置 ⇒ 直通」分支，未配置走安全基线；`/usr/bin/sandbox-exec` 缺失直接报错（`macos/imp.rs:802`）。`MacOsConfig::is_configured()` 是给直通预留下的判断，但**当前未被使用**。
  - **`execute()` 无输出上限**：`CommandOutput.stdout/stderr` 是无界 `Vec`（`child.rs:206` 只在 EOF 停）⇒ 与 `bash` 的 2 MiB/流上限、超限落盘、截断行数提示、`exec::run_bounded` 的 `byte_cap` 直接冲突。
  - **`execute()` 是阻塞的**（单线程 poll 循环）⇒ 在 async 工具里必须 `spawn_blocking`；且它跑到底才返回 ⇒ `bash` 的「超时过继后台」语义（`bash.rs:558`）在 `execute` 路径上没有对应能力，要保留就得走 `spawn(Piped)` 自管 drain。
  - **`SandboxChild` 的 drop 语义不等于 `kill_on_drop`**：`has_deny && !reaped` 才 kill+收割，否则 `try_wait` 机会收割后**放生**（`linux/mod.rs:692`）；`bash` 现在的 `kill_on_drop(true)` 兜底需另行等价化。
  - **进程组**：`process_group` 默认 `true`，子进程恒 `setpgid(0,0)`，`SandboxChild::kill()` 组杀（`-pgid`）⇒ `proc_group::kill_group`（`kill -9 -<pid>`）的那条路与 seabox 的 kill 重叠，且 `terminate()` 的「先组杀后收尸」顺序要重新对齐。
  - **`bash_bg` 的落盘形态**：现在是 `Stdio::from(file)` + 包一层 `ulimit -f` 的 `sh` 脚本；`CommandSpec` 只支持 `Piped` / `Inherit` / `Fd`（裸 fd，无 `Stdio` 转换）⇒ 落盘要么走 `Fd`（自己 `File::into_raw_fd`），要么走 `Piped` + 自己写文件（会丢 `ulimit -f` 的兜底语义或需保留脚本层）。
  - **后台注册表持有 `tokio::process::Child`**：`BgEntry.child: Option<Child>`（`background.rs:183`）与 `reap()` / `wait_for_exit()` / `evict_oldest_completed()` 都直接调 `try_wait()`；seabox 给的是 `SandboxChild`，收尸路径需要一个小枚举或等价包装。
  - **无结构化能力探测 API**：`check_capabilities() -> String` 只给格式化文本（`lib.rs:213`）；结构化入口 `linux::landlock::is_available()` / `linux::seccomp::is_available()` / `linux::namespaces::*` 是 `pub` 但 `cfg(target_os = "linux")`，macOS 侧无公开的结构化探测 ⇒ 「启用了 feature 但本机不可用」的降级判断要么改 seabox 公开面，要么自己探 `/usr/bin/sandbox-exec`。
- **性能**：`Sandbox::spawn` 在需要 seccomp USER_NOTIF 时是**有界阻塞**（`recv_hello` poll ≤2s，`linux/mod.rs:103`）；`execute()` 全程占一个阻塞线程；macOS 构造期跑 `validate → resolve → SBPL → canary` 且每次 `from_config` 都要重跑 ⇒ `Sandbox` 应构造一次共享（`Arc<Sandbox>`），不能每命令重建。
- **演进**：
  - 缓存前缀契约：`apps/ys-agent/src/toolset.rs:697` / `:702` 的 `fp_tools` / `fp_parent` 两个指纹锚 + 「父表是子表字节前缀」断言。**feature 关闭时工具表必须逐字节不变**（沙箱不新增工具、不改 tool spec 文案）⇒ 两条锚点不动。
  - `docs/arch/plan-mode/context.md` 的 Q5 结论是「seabox 用最新版、**不用路径依赖**」；此后 `crates/ys-seabox` 已 vendored 进本仓（`1c3df41`）⇒ 该结论需重述（走 path 依赖还是 crates.io 版本号）。
  - 本仓定位是「不做安全」（`AGENTS.md`「不做安全」条）⇒ 只做**消费方**，不新增安全策略设计，不引入策略 DSL。
- **组织**：`./scripts/par-test.sh` 与 `./scripts/cargo-build.sh` 目前都**不传 feature**（`cargo-build.sh test --workspace --no-run`）⇒ 开一个 feature 轴会多一份构建/测试矩阵；`./scripts/install.sh` 走 `cargo build --release --locked -p <BIN>`，同样不带 feature ⇒ 发布形态默认值是必答题。

## 需求范围

### 范围内

- 一个**编译期可选 feature**（候选名 `sandbox`），关闭时 `tools-basic` / `ys-agent` 行为与产物逐字节不变（指纹锚不动）。
- 三条真实执行路径的接入：`bash`、`bash_bg`、搜索二进制（`run_bounded`）。
- 两档策略（沿用 plan-mode 决策 5 的 `workspace:rw` / `workspace:ro`）在两平台的构造：Linux = `with_landlock`；macOS = `with_mac_preset(WorkspaceWrite | ReadOnly)`。
- `ExitReason::Denied` → 模型可执行文案的翻译（先例文案已在 plan-mode 决策 6 给出）。
- 「feature 开了但本机没有沙箱能力」的降级路径与**面向用户**的启动期提示（先例：`toolset.rs` 的 `merge_hints` / `degraded_hint`）。
- 环境变量透传等价化（否则接入即全盘坏命令）。

### 范围外（明确不做的）

- 通用的沙箱抽象层 / 可替换 trait（plan-mode 决策 5 已禁）。
- plan 模式本体的状态机（`/plan` / `/yolo`、`EnterPlanMode` / `ExitPlanMode`、`PlanPrompt` 第四通道）。
- 细粒度策略配置（per-tool / per-path / 用户可写策略文件）。
- 网络策略、seccomp 黑名单、namespace 组合的**产品化**配置（只用 seabox 默认 + 最少必要项）。
- 把 `write` / `edit` 等本仓文件工具塞进沙箱（它们走进程内路径，见 plan-mode 决策 6：门禁不依赖 seabox）。
- 改 `ys-seabox` 内部实现（除上列「缺结构化探测」等必要公开面变更，且是独立可发布 crate，需单独评估）。

### 关键场景

- 场景 1（默认构建）：`sandbox` feature 关闭 —— 构建产物、工具表、系统提示、指纹锚全部与今天一致。
- 场景 2（开启 + 可用）：`cargo build -p ys-agent --features sandbox` ⇒ `bash` 在 `workspace:rw` 下正常跑（`cargo build`、写文件、`ls` 都在），`bash_bg`、`grep`/`find` 同样受限；越界写返回 `Denied` 且模型收到可执行文案。
- 场景 3（开启 + 本机不可用）：Linux 内核无 Landlock / macOS 无 `sandbox-exec` ⇒ 不静默假装已沙箱化：启动期一条面向用户的提示，命令仍能跑（或按选定策略硬失败，待确认）。
- 场景 4（超时/中止）：`bash` 超时仍按现规过继后台（TUI）或报 `Timeout`（`-p`/`--json`）；中止仍杀整个进程组、不留孙进程。

### 异常/边界

- 命令输出超过 2 MiB（`bash`）或 `byte_cap`（`run_bounded`）时，截断/落盘/行数提示语义不变。
- `bash` 的 `YUSHAN_KEEP_CD`、`plan_cd_strip` 等既有文本前后处理不变。
- `bash_bg` 的 `ulimit -f` 兜底与超时组杀不变。
- 沙箱拒绝（`Denied`）与「程序自己非零退出」（`Program(code)`）必须区分，否则模型会把策略拒绝误报成工具故障。
- 子进程环境里缺失关键变量（`PATH`/`HOME`/`TMPDIR`）不得发生。

### 质量目标

- feature 关闭时：`./scripts/par-test.sh` 全绿且 `fp_tools` / `fp_parent` 两锚不变。
- feature 开启时：新增用例覆盖「拒绝 → 文案」「环境透传」「输出上限」「组杀清理」，并能被 `python3 scripts/mutation.py` 式的注入验证抓到。
- 单次命令执行的额外开销可忽略（`Sandbox` 复用，不每命令重建；`spawn` 的阻塞只发生在需要 USER_NOTIF 时）。

## 已定决策（用户确认，2026-12）

- **D1 默认开**：`sandbox` feature 默认启用。关闭形态（`--no-default-features`）是**受支持形态**，必须有完整的测试验证，不能只靠「关了行为相同」的静态断言。
- **D2 feature 声明在 `ys-tools-basic`，由 `ys-agent` 转发**——三处 spawn 都在 `ys-tools-basic`，在那里声明才不会出现「feature 开了但代码没编进去」。
- **D3 依赖边一律 `default-features = false`**：所有指向 `ys-tools-basic` 的依赖边（含 `tools-web` 的 dev-dep）与指向 `ys-seabox` 的边都必须写 `default-features = false`。否则 cargo 的 feature 统一会把默认值从别的边拉回来，`--no-default-features` 静默失效。**已在 `/tmp` 最小 workspace 实测验证**。
- **D4 走 `spawn(Piped)` + 复用现有 drain，不用 `execute()`**：`execute()` 无输出上限（`child.rs:206` 只在 EOF 停 ⇒ OOM 风险）且一次跑到底（失去 `bash.rs:558` 的超时过继后台与中止组杀）。代价：`take_stdout()` 给的是 `OwnedFd`，需包一层 `tokio::fs::File::from_std` 才能复用 `drain_tail`；`try_wait`/`kill` 是同步的，须 `spawn_blocking`。
- **D5 关闭形态的测试**：`./scripts/par-test.sh`（默认=开）+ 新增一遍 `--no-default-features` 透传（给脚本加 4 行开关，不另建脚本）。两条指纹锚 `fp_tools`/`fp_parent`（`toolset.rs:697`/`:702`）**不动** —— 关闭形态逐字节不变由既有断言自动兜底。
- **D6 能力不可用 ⇒ 降级 + 面向用户提示**，不硬失败（沿用 plan-mode 决策 6 的形状，落点 `toolset.rs:88` 的 `merge_hints`）。默认开会把这条路径带到绝大多数用户面前。
- **D7 环境变量必须显式透传**：seabox 不继承父 env（Linux `envp` 全由 `spec.env` 构造，macOS `env_clear`）——这是接入的硬前提，不是可选优化。
- **D8 macOS 默认策略要用 `WorkspaceWrite` + 额外 `with_mac_write`**：该预设只放 cwd + TMPDIR，`cargo build` 需写 `~/.cargo`。

## 未澄清问题

- [x] ~~**Q1 feature 声明在哪、默认开还是关？**~~ **已结：默认开；声明在 `ys-tools-basic`，`ys-agent` 转发**（D1/D2）。
- [ ] **Q2 策略由谁决定、怎么传进去？** 环境变量（如 `YUSHAN_SANDBOX`）、`config.json` 字段、还是 CLI flag？只有 `workspace:rw` / `workspace:ro` 两档，还是要暴露更多 seabox 项（`--unshare-net` 之类）？**待用户确认**
- [ ] **Q3 开启但本机不可用时的行为**（已定降级+提示，D6）**；另：是否要给 `ys-seabox` 加一个结构化可用性 API**（现只有 `check_capabilities() -> String`；`linux::landlock::is_available()` 等是 `cfg(target_os="linux")` 的 pub，macOS 侧无公开探测入口）？**待用户确认**
- [x] ~~**Q4 输出上限与超时过继后台要保住吗？**~~ **已结：保住 ⇒ 走 `spawn(Piped)` + 自管 drain**（D4）。
- [ ] **Q5 依赖形态**：`path = "../../crates/ys-seabox"`（vendored，与 plan-mode Q5「不用路径依赖」结论冲突）还是 crates.io `0.1`？**待用户确认**
- [ ] **Q6 一个 `sandbox` feature 覆盖三处 spawn，还是拆成 `shell-sandbox` / `search-sandbox`？** 拆开可分批验证，但 feature 组合爆炸（且 D5 的关闭形态矩阵随 feature 数平方增长）。**待用户确认**
- [ ] **Q7 覆盖面**：`bash_bg` 是否本轮就接入（持有 `tokio::process::Child`，改动最大）？`app_loop.rs` 的 `!command` 与 `/resume` 重建路径要一起接吗？**待用户确认**
- [ ] **Q8 `kill_group` / `probe_ulimit_block` 确认留在沙箱外**（杀的是宿主命名空间 pgid、探测仅读 `ulimit`）。**待用户确认**

## 后续建议

- 进入 `arch-design`：核心分叉在 Q2（策略注入面）、Q5（依赖形态）、Q6（feature 粒度），D1–D8 已封板不再开。
- 建议先用 `prototype` 验证两个假设：(a) 显式透传 env 后 `sh -c` 的行为与现状逐字一致；(b) macOS `with_mac_preset(WorkspaceWrite)` + `with_mac_write(~/.cargo)` 下 `cargo build` 能跑通。
- 动手前先跑 `ys-seabox check`（Linux 需确认 Landlock/seccomp/userns 实际可用），否则整条接入可能建在不可用能力上。
