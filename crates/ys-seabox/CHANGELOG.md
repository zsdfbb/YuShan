# Changelog

本文件的格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [Unreleased]

### 新增

- **Windows AppContainer 后端**：`crates/ys-seabox/src/windows/`：
  - `WindowsConfig` / `WindowsReadMode` / `ResolvedPolicy`（配置面）
  - `WinSandbox`：`CreateAppContainerProfile` → 逐路径 `SetNamedSecurityInfoW` 授 ACE →
    `CreateProcessW` + `STARTUPINFOEX` 的 `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`
    → Job Object（`process_group` 的组杀）
  - `ys-seabox check` 在 Windows 上输出 AppContainer / Job Object 能力矩阵
  - 拒绝归因：`DenyMechanism::AppContainer`（按 stderr 里的 `Access is denied` / `拒绝访问` 判）
  - 未做（见仓内 `docs/TODO.md` 的 Windows 适配条目）：凭据拒绝清单
    （`WindowsConfig.credential_paths` 有字段但不生效）、按端口控网、
    `sandbox_applicable()` 的真探测（仍恒 `false`）、`--windows-*` 的 CLI flag、平台互斥检查

### 变更（**含 breaking**）

- ⚠️ **`DenyMechanism` 新增 `AppContainer` 变体**（与 0.1.0 新增 `Seatbelt` 同型）。
- ⚠️ **`SandboxConfig` 新增 `pub windows: WindowsConfig` 字段**（与 0.1.0 新增 `macos` 同型）。
- ⚠️ **`StdioConfig` 新增 `Handle { stdin, stdout, stderr: usize }`**（`#[cfg(windows)]`；
  `0` = 不改该槽位，与 unix 的 `Fd { -1 }` 同义）。
- ⚠️ **`SandboxChild::take_stdout/take_stderr/take_stdin` 的返回型按平台分叉**：
  unix 仍 `OwnedFd`，Windows 为 `OwnedHandle`。

### 修复

- **Linux：`rw` 预设补上 `Refer`**（`expand_perm`）。缺它时跨目录树的 `rename`/`link` 被内核拒并回
  EXDEV（“无效的跨设备链接”，实际并未跨设备），直接后果是 `cargo build` 这类「写临时目录 → rename
  到位」的工具在沙箱里跑不起来。`ro` 不跟着变宽（它仍无写权限也无 `Refer`）。
- **`Refer` 按 ABI 裁剪**：`build_ruleset` 把未授予权限位与「本内核支持的位集」做交集，
  旧内核（ABI v1，无 `Refer`）上不再因为规则里多了一个新位而 `add_rule` 报 EINVAL。
- **Linux 的 `classify_output` 补 stderr 判据**：真实 `sh`/`touch` 被 Landlock 拒时退 1/2（不是 126），
  只靠退出码认不出。现在 `LinuxSandbox::classify_output` 降级为 `Ok`/`Program` 时再扫 stderr：
  英文 `Permission denied` / `Operation not permitted` 两条固定匹配，加生效 locale
  （`LC_ALL > LC_MESSAGES > LANG`）经 `newlocale` + `strerror_l` 得到的译文（中文是「权限不够」）。
- 同上：`LinuxSandbox` 仍然对 `exit_code == 126` / `blocked_syscall` / SIGSYS（31、159）保持原判据，
  两者合并：先 `classify_exit`，未命中且 stderr 有拒绝文案时改判 `Denied{Landlock}`。

## [0.1.0] - 2026-11-07

**首个支持 macOS 的版本。** Linux 行为零变化（`git diff` 对 `src/linux/` 为空）。

### 新增

- **macOS Seatbelt 后端**（`--mac-*`）：通过 `/usr/bin/sandbox-exec` 施加 SBPL profile。
  - 三种预设：`--mac-preset read-only` / `workspace-write` / `full-access`
  - 细粒度：`--mac-write` / `--mac-deny-write` / `--mac-workspace` / `--mac-read` /
    `--mac-read-all` / `--mac-deny-read`
  - 网络：`--mac-net deny|loopback|all` + `--mac-net-inbound`
  - 开关：`--mac-no-credential-deny` / `--mac-no-git-write` / `--mac-no-tmp-writable`
  - 内置凭据拒绝清单（`~/.ssh`、`~/.aws`、钥匙串等）
  - fd 清扫：fork 后按 `/dev/fd` 枚举关闭非 `FD_CLOEXEC` 的继承 fd，
    防止宿主的已打开 fd 绕过 Seatbelt（Seatbelt 是 fd 快照语义）
- `ys-seabox check` 在 macOS 上输出 Seatbelt 能力矩阵
- `--version` / `-V`

### 变更（**含 breaking**）

- ⚠️ **`DenyMechanism` 新增 `Seatbelt` 变体**。该枚举无 `#[non_exhaustive]`，
  下游若对它做穷尽 `match` 会编译失败。建议改用 `_ => ..` 或 `if let`。
- ⚠️ **`SandboxConfig` 新增 `pub macos: MacOsConfig` 字段**。该结构体无
  `#[non_exhaustive]`，用结构体字面量完整构造的下游代码会编译失败。
  改用 `..Default::default()` 即可。
- ⚠️ **`landlock` 依赖改为 `cfg(target_os = "linux")` 条件依赖**（此前无条件）。
  非 Linux 平台不再拉取该依赖。
- `ys-seabox --help` 文案不再写「macOS 计划中」。

### 修复

- **发布物修复**：`Cargo.toml` 新增 `exclude`，排除 `Integration/`（指向仓库外的
  悬空软链接，会让 `cargo package` 以 os error 2 失败）、`docs/`、`tmp/` 与
  内部开发文档。此前发布物包含 71 个设计文档与一个无法归档的软链接。

### 测试

- 134 项通过（lib 91 + 集成 41 + doctest 2）
- 新增 `tests/macos_config_test.rs`（15）、`tests/macos_test.rs`（12）、
  `tests/macos_cli_e2e_test.rs`（11）、`tests/cli_meta_test.rs`（3）
- macOS CLI 端到端层此前零覆盖，本轮补齐退出码映射、参数切分、`--chdir`、
  管道与 fd 逃逸

### 已知限制

- **macOS 上 CLI 的拒绝归因只能看退出码**：CLI 走流式 `spawn(Inherit)` 拿不到
  stderr，被 Seatbelt 拒绝的命令显示为普通非零退出（`Program(1)`），而非 `126`。
  要结构化的 `Denied { mechanism: Seatbelt, .. }` 请用库 API `Sandbox::execute()`。
- macOS 网络策略只接受 `*` 与 `localhost`，不支持域名与具体 IP（端口可精确）。
- macOS 无 syscall 过滤 / namespace / capability 等价物，纵深防御弱于 Linux。

## [0.0.2] - 2026-10-30

### 新增

- `Sandbox::spawn` + `SandboxChild`（business-pid 回传，SCM_CREDENTIALS）
- mount namespace：`--unshare-mnt` / `--bind` / `--ro-bind` / `--tmpfs`
- `--allow-network` / `--share-net` 正交组合
- capability 管理：`--cap-add` / `--cap-drop` / `--cap-inherit`

## [0.0.1] - 2026-08-01

首次发布：Landlock 文件系统 ACL + seccomp BPF USER_NOTIF + CLI。
