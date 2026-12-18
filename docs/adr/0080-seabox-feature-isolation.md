# ADR-0080：ys-agent 适配 ys-seabox —— feature 隔离 + 封闭枚举

- 状态：accepted
- 日期：2026-12-17
- 设计：[`docs/arch/seabox-feature-isolation/design.md`](../arch/seabox-feature-isolation/design.md)
- 上下文：[`docs/arch/seabox-feature-isolation/context.md`](../arch/seabox-feature-isolation/context.md)

## 背景

`crates/ys-seabox` 已在 workspace 里（commit `1c3df41`），但**没有任何 crate 依赖它** —— 也就是 vendored、零消费者。而 `ys-agent` 的 `bash` / `bash_bg` / 搜索二进制三条执行路径目前**完全没有边界**（`adapters/tools-basic/src/{bash.rs:458, background.rs:520, exec.rs:150}` 各自直连 `Command`）。

`docs/arch/plan-mode/context.md` 决策 5 已定：seabox 是独立切片，先于 plan 模式落地，「未启用 feature 时 `tools-basic` 行为逐字节不变」。本 ADR 是那条切片的决策记录。

## 决策

1. **feature 轴**：`adapters/tools-basic` 声明 `sandbox`（`default = ["sandbox"]`），`apps/ys-agent` 转发同名 feature。所有指向 `ys-tools-basic` / `ys-seabox` 的依赖边写 `default-features = false`（含 `tools-web` 的 dev-dep）——否则 cargo 的 feature 统一会把默认值从别的边拉回来，`--no-default-features` 静默失效。
2. **不引入抽象层**：不用 trait object。`launch::Child` 是封闭枚举（`Plain(tokio::process::Child)` / `#[cfg(feature)] Sandbox(ys_seabox::SandboxChild)`），`Exec` 是集中构造点。关闭态 `Exec` 是零字段 ZST、`Child` 单态 ⇒ 机器码与今天一致。
3. **`Exec` 是参数不是全局**：`Exec::detect(workspace, user_config.sandbox)` 每 workspace 调一次，`Arc` 克隆分发；工具侧只加 `with_exec` builder，`new()` 签名不变（134 处调用点无感）。
4. **走 `Sandbox::spawn(Piped)`**，不用 `execute()`：后者无输出上限（`crates/ys-seabox/src/child.rs:206` 只在 EOF 停）且一次跑到底（丢 `bash.rs:553` 的超时过继后台）。
5. **`OwnedFd` → `tokio::io::unix::AsyncFd`**，复用 `drain_tail`（`bash.rs:208`）。不用 `tokio::fs::File::from_std`（每次 read 走 `spawn_blocking`）。
6. **阻塞归位**：`try_wait`/`kill` 内联同步调（WNOHANG / `kill(2)` 不阻塞）；`Sandbox::spawn`（≤2s 有界阻塞，`linux/mod.rs:103`）与 `wait` 走 `spawn_blocking`。
7. **策略一维两档 + off**：`SandboxPolicy::{WorkspaceRw, WorkspaceRo}` + `off`；来源 `over > YUSHAN_SANDBOX > ~/.yushan/config.json 的 sandbox 键 > 默认 rw`；
   **修订（2026-12-18）**：v1 当时不加 CLI flag；现新增 `--no-sandbox`（启动期 flag，走预留的 `over = Some("off")`，优先级最高）。
8. **策略 → `SandboxConfig` 只有一处**（`build_config`，按 `cfg(target_os)` 分支）：Linux `with_landlock("/:ro")` + `/tmp:rw` + `/dev/null:rw` + `{ws}:rw|ro`；macOS `with_mac_preset(...)` + `with_mac_workspace(ws)` + `with_mac_write(home/.cargo)` + `with_mac_write(home/.rustup)` + `with_mac_net(NetAccess::All)`（Seatbelt 预设默认禁网，故显式放通；Linux 只用 Landlock 文件规则、不 `unshare-net`，网络本就开）。
9. **不可用即降级 + 一条 hint**（`Exec.sandbox = None`，提示并入 `toolset.rs:143` 的 `merge_hints`），不硬失败。
10. **`drop(take_stdin())` 必须**（否则 `rg`/`grep` 挂起）。**不**调 `CommandSpec::with_timeout`：`spec.timeout` 只在 `child.rs:66`（`execute()` 路径）读，`spawn` 路径不看它，故无需 `with_no_timeout()`。
11. **关闭形态必须被真测试覆盖**：`scripts/par-test.sh` 加 `--no-default-features --exclude ys-seabox`（不带 `--exclude` 时它的 `cli` feature 也被关掉，`tests/macos_config_test.rs:38` 编译不过）；跑两遍；`fp_tools`/`fp_parent` 两锚不动。
12. **拒绝归因：给 `ys-seabox` 加公开的 `classify_output(exit, blocked, stderr)`**（D10）。现有公开的 `classify_exit` 在 macOS 上忽略 stderr——实测拒绝被判成 `Program(1)` / `Ok`，文案永不触发。判据只能有一份，所以补公开面而不是本仓复制。
13. **先跑 0 号 spike**（`spawn(Piped)` + `AsyncFd` + 有界轮询 wait + 真跑一次 `cargo build`）再写 `launch.rs`（D11）。

## 理由

- **为什么不是 trait 抽象层**：plan-mode 决策 5 已禁（「本仓只消费 seabox，不定义沙箱抽象层」），且硬约束禁止跨动态库边界传 trait object。封闭枚举的代价是加后端要改 `Child` 与 `Exec::spawn` 两处，比 trait 加实现还少。
- **为什么 `Exec` 是参数**：macOS 策略绑 cwd（`crates/ys-seabox/src/macos/imp.rs:95`），进程级全局会让 `/resume` 换 workspace 后策略仍是旧 cwd；且多档位测试无法在同一个进程里跑。
- **为什么默认开**：用户开箱即用；默认关等于需要先读文档才知道有这功能。代价是不可用路径会被绝大多数用户撞到 ⇒ 所以有决策 9 的降级。
- **为什么不用 `execute()`**：`execute()` 会把输出收进无界 `Vec`（`child.rs:206`）——模型 `cat` 一个大文件就 OOM，而现有 `OUTPUT_CAP_BYTES`（2 MiB/流）与 `bash-full/` 落盘正是为防这个设的（有测试守）。它也拿不到流式进度与外部 abort。
- **为什么 `AsyncFd` 而不是 `tokio::fs::File`**：`File::from_std` 每次 read 都要 `spawn_blocking`（2 MiB ÷ 8 KiB = 256 次切换），而 `AsyncFd` 需新增 tokio `net` feature（`cfg_net_unix!`）——实测**门控在 `sandbox` feature 里**（`sandbox = ["dep:ys-seabox", "dep:libc", "dep:anyhow", "tokio/net"]`），关闭遍 `socket2` 计数 0。用 `AsyncFd::new`：本仓锁 **tokio 1.53.1**，`register` 要 1.54+（已 `grep` 核实）。
- **为什么 Linux 基线必须含 `/tmp:rw` 与 `/dev/null:rw`**：`/:ro` 下 `> /dev/null` 会被拒（seabox 自己的测试注释：`crates/ys-seabox/tests/landlock_test.rs:1179`），而本仓 `background.rs:23`/`:40-42`、`bg_tools.rs:183` 就有 `2>/dev/null`；`/tmp` 是 `temp_dir()` 与超限落盘的落点（`background.rs:38`/`:424`）。
- **为什么给 `ys-seabox` 加公开 `classify_output`**：`classify_exit`（`lib.rs:843`）在 macOS 上忽略 stderr（`macos/imp.rs:274-277`）——实测 `touch /etc/x` 得 `Program(1)`、`sh -c 'echo x > /etc/x'` 得 `Ok`。带 stderr 判据的已在内部（`lib.rs:781`），提升公开是纯增量；本仓自判会与 `DENIED_MARKER`（`macos/imp.rs:57`）漂移。
- **为什么删掉 `with_no_timeout()`**：`spec.timeout` 只在 `child.rs:66`（`execute()`）被读，`spawn` 路径不看它——那条「必须」是伪需求。

## 后果

- 启用 `sandbox` 后每命令多一层（Linux 重建 ruleset fd，约 20–60 µs；macOS 一层 `sandbox-exec`，约 2–10 ms，均为**估算**未实测）。
- 漏挂 `with_exec` 会静默直通 —— 类型系统管不住，靠 `bash_for(ws, &exec)` 包装与变异测试守。
- 环境是 `detect` 期快照，运行期 `set_var` 的变量进不了沙箱子进程；非 UTF-8 变量被替换（`CommandSpec.env` 是 `HashMap<String,String>`）。
- `build_config` 的两个 `cfg` 臂是人工对偶，单向 CI 下靠 review 维护。
- `ys-seabox` 不自带结构化可用性 API（只有 `check_capabilities() -> String`）⇒ 探测在本仓做（Linux `landlock::is_available()`，macOS 靠 `from_config` 的 `require_sandbox_exec`）。
- 本 ADR 改动了 `ys-seabox` 的公开面一次（加 `classify_output`）—— 它是独立可发布 crate，升版时需记入 CHANGELOG。
- 已知误报：Linux 上程序自己 `exit 126` 会被归为 `Denied`（与 seabox CLI 同规）。
- macOS 预设下的写根清单是实测得的（`~/.cargo` + `~/.rustup`），并非设计推导 —— 将来 `cargo` 换目录布局需重测。
- 0 号 spike（`spike.md`，macOS 5/6 步 PASS）已证实 D4/D5/D6/D10：`spawn(Piped)` + `AsyncFd` + 轮询/并发 `kill` 可行（`kill` 成本 42 µs），`classify_exit` 确实判不出拒绝，`~/.cargo`+`~/.rustup` 两条写根够跑 `cargo build`。仍待 Linux 一侧实测（`ys-seabox check` + `/tmp:rw`/`/dev/null:rw` 规则）。
