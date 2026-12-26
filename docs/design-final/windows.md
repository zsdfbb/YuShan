# Windows 适配 — As-built

> 性质：**实际建成记录**（as-built）。只写当前代码的样子。
> 日期：2026-12-26

## 一句话

除 `ys-seabox`（OS 级沙箱，只支持 Linux / macOS）外，全仓在 `x86_64-pc-windows-msvc` 上**可编译、可运行**：
shell 调用换成 `cmd /C`、进程终止换成 `taskkill /T /F`、文件锁换成 `LockFileEx`；
**沙箱在 Windows 上是「不可用 + 启动期提示」**，其余能力（工具 / TUI / 会话 / 记忆 / web）不降级。

验证方式：`cargo check --target x86_64-pc-windows-msvc --workspace --all-targets` 零错误零警告（需装该 target）。
**尚未在真实 Windows 机器上跑过测试**，运行时行为按平台契约推断，未实测。

## 1. 平台契约的集中点

| 关注点 | 落点 | unix | Windows |
|---|---|---|---|
| shell 与命令形态 | `adapters/tools-basic/src/shell.rs` | `sh -c <cmd>` | `cmd /C <cmd>` |
| 工具描述文案 | `shell.rs::tool_description` | 与改动前逐字一致 | 换成 `cmd /C` 措辞 |
| 终止整棵进程树 | `adapters/tools-basic/src/proc_group.rs` | `sh -c 'kill -9 -<pgid>'` | `taskkill /T /F /PID <pid>` |
| 子进程不弹控制台 | `adapters/tools-basic/src/launch.rs::detach_from_terminal` | `setsid()` | `CREATE_NO_WINDOW` |
| 子进程标准流到文件 | `launch.rs::StdioTarget::Files` | `try_clone()`（`dup`） | `DuplicateHandle`（同一个 `try_clone`） |
| `PATH` 上找可执行 | `adapters/tools-basic/src/exec.rs::candidate_paths` | 本体名 | 补 `.exe/.cmd/.bat/.com` |
| 状态文件锁 | `apps/weixin-channel/src/state.rs::lock` | `flock` | `LockFileEx` |
| 退出信号 | `apps/ys-agent/src/main.rs`、`apps/weixin-channel/src/bridge.rs` | `SIGTERM` + `SIGINT` | 只有 Ctrl+C |
| home 目录 | `crates/ys-config/src/paths.rs`、`apps/ys-agent`、`apps/weixin-channel`、`adapters/tools-web` | `$HOME` | `$HOME` → `$USERPROFILE` |
| 临时目录兜底 | `apps/ys-agent/src/worktree.rs::fallback_tmp` | `/tmp` | `$TEMP` → `$TMP` → `C:\Windows\Temp` |

## 2. 逐 crate 的改动

### 2.1 `adapters/tools-basic`

- **新增 `src/shell.rs`**：`SHELL_PROGRAM` / `SHELL_FORM` / `shell_args(command)` / `tool_description()`。
  `bash` 工具的 `program` 与 `-c` 参数一律经它生成，不再有第二处硬编码 `sh`。
  unix 侧的描述文案与适配前**逐字相同**（`apps/ys-agent/src/toolset.rs::prefix_fingerprint_is_anchored_and_stable` 的锚点）。
- **`proc_group.rs` 跨平台化**：`kill_group` 分 unix / Windows 两支，`kill_group_async` 两支共用；
  `bash.rs::terminate`、`exec.rs::run_bounded` 的组杀调用不再挂 `#[cfg(unix)]`。
- **`StdioTarget::Fds { stdout: i32, stderr: i32 }` → `Files { stdout: Arc<File>, stderr: Arc<File> }`**：
  裸 fd 只在 unix 有意义。改文件句柄后两条直通路径用同一个 `dup_file_to_stdio`（内部 `File::try_clone`）。
  `background.rs` 的落盘因此不再需要 `as_raw_fd`。
- **沙箱臂仍是 unix-only**：`async_pipe` / `AsyncPipe` / `set_nonblocking` / `sandbox_stdio` 都加了 `cfg(unix)`；
  非 unix 的 `sandbox_stdio` 返回 `Err`（走不到，`create_sandbox_impl` 已先 bail）。
- **`Child::take_stdin` → `Child::close_stdin`**：唯一用途是关掉 stdin 写端，不再暴露 `OwnedFd`。
- **`background.rs`**：`ulimit -f` 那段包装脚本（`FILE_LIMIT_SCRIPT` / `ulimit_block_bytes` / `probe_ulimit_block` /
  `kernel_write_backstop_blocks`）只在 unix 编译；Windows 直接用 `cmd /C` 跑命令，**没有内核侧写盘兜底**，只剩输出上限闸门。
- **测试**：`exec` / `bash` / `background` / `launch` / `find` / `grep` / `ocr` 的 `mod tests` 开头加内层 `#![cfg(unix)]`
  —— 这些用例靠 `sh` 脚本与 `fake_bin` 造夹具，Windows 上无法执行。
  用内层属性而非 `#[cfg(all(test, unix))]`：`scripts/lint-fn-name.py` 只认 `#[cfg(test)] mod` 为测试块，
  写外层 `cfg(all(…))` 会让块内的长名助手被误判违例。

### 2.2 `crates/ys-seabox`（Linux / macOS 专属）

- 平台工厂本来就对第三个平台 bail，本次让它**在 Windows 上编译通过**：
  `child` 模块 `cfg(unix)`（它整篇是 `poll` + `fcntl` + `OwnedFd`）；`SandboxImpl::execute` 的默认实现同样分平台。
- `libc` 依赖降为 `[target.'cfg(unix)'.dependencies]`；`geteuid()` 统一走 `running_as_root()`（非 unix 恒 `true`）。
- `cli.rs`：`seccomp_filter_fd` 从 `RawFd`（`std::os::fd` 在 Windows 上不存在）改成 `i32`；
  非 unix 给 `--seccomp-filter-fd` 直接报错。
- `main.rs`：信号转发与 `ExitStatusExt::signal()` 挂 `cfg(unix)`；非 unix 的退出码只取 `code()`。

### 2.3 `apps/ys-agent`

- **信号**：unix 仍是 `SIGTERM` 监听器；非 unix 换成 `tokio::signal::ctrl_c()`（同一个收场方式：只投 `Boundary::Abort`，不退进程、不改退出码）。
  `SingleTurnInputs::signal` 的两种形态见 `main.rs` 的 `SignalSlot`。
- `worktree.rs::fallback_tmp`：临时目录不是绝对路径时的兜底按平台分（unix `/tmp`，Windows `$TEMP`/`$TMP`/系统目录）。
- `detach.rs` 早已有非 unix 空实现，未改。

### 2.4 `apps/weixin-channel`

- **`state.rs`**：`#[cfg(not(unix))] mod lock` 从 `compile_error!` 换成 `LockFileEx` 实现（`windows-sys` 的
  `Win32_Storage_FileSystem` / `Win32_System_IO` / `Win32_Foundation`）。锁冲突（`ERROR_LOCK_VIOLATION`）映射成
  `StateError::Locked`，与 unix 的 `EWOULDBLOCK` 同义。
- **`shell.rs`**：命令走 `SHELL_PROGRAM` / `shell_args`（`cmd /C`）；`detach_command` 在 Windows 上置 `CREATE_NO_WINDOW`；
  `kill_group` 在 Windows 上 `taskkill /T /F`；`wait_and_kill_group` 走非 unix 分支
  （Windows 没有 `waitid(WNOWAIT)`，改为「等到点或退出 → 杀树」）；`exit_note` 非 unix 不报信号号。
- **`bridge.rs`**：`record()` 的 `mode(0o600)` 挂 `cfg(unix)`；`exit_signal()` 非 unix 只等 Ctrl+C。
- **`turn/mod.rs`**：`/stop` 的进程终止在 Windows 上用 `taskkill`（`TERM` 温和、`KILL` 加 `/F`），
  存活探测用 `OpenProcess(SYNCHRONIZE)` + `WaitForSingleObject(0)`（与 unix 的 `kill(pid,0)` 同义）。
- **`main.rs`**：`find_in_path_with` 改用 `std::env::split_paths`（`:` 不是 Windows 的 PATH 分隔符），
  并按 `PATHEXT` 补可执行后缀；`is_executable` 在 Windows 上按扩展名判定。
- **`config.rs`**：`home_dir()` 补 `$USERPROFILE` 回退（与 `ys-config` 一致）。
- `libc` 依赖降为 unix-only；`windows-sys` 为 Windows-only。

### 2.5 `crates/ys-tui-coding`

**无需改动**：挂起（`Ctrl+Z`）、终端挂断看守线程、本地时区偏移本来就各有一对 `cfg(unix)` / `cfg(not(unix))` 分支。
Windows 上表现为：`Ctrl+Z` 无动作、无挂断看守、状态行时间按 UTC 显示。

### 2.6 `crates/ys-config` / `adapters/*`

`ys-config` 的 `$HOME` → `$USERPROFILE` 回退早已存在（`paths.rs::default_root`）；`tools-web` / `tools-memory` 的
`0600` 收紧各有 `cfg(unix)` 分支，Windows 上空实现。

### 2.7 `scripts/`

**未改动**。函数名 lint 只把 `#[cfg(test)] mod` 认作测试块（`#[cfg(all(test, unix))]` 不算），
所以平台的测试限制一律写在内层：`#[cfg(test)] mod tests { #![cfg(unix)] … }`。

## 3. Windows 上的已知差异与限制

| 场景 | 表现 |
|---|---|
| 沙箱（`ys-seabox`） | 不可用：`create_sandbox_impl` bail ⇒ `Exec` 降级为直通，启动期打一行「沙箱不可用」提示 |
| `bash` / `bash_bg` 的命令语言 | 是 `cmd /C`，不是 POSIX `sh`；`cd` 前缀剔除、管道语法等仍按原逻辑处理 |
| 后台命令写盘兜底 | 没有 `ulimit -f` 等价物，只有输出上限闸门（超限杀进程） |
| `grep` / `find` 的无后端回退 | 回退路径跑的是 `grep -r` / `find`，Windows 上不存在 ⇒ **需装 ripgrep 与 fd**（探测已补 `.exe`） |
| 文件权限收紧（0600） | 空实现（Windows 无 mode 位；由用户目录 ACL 兜底） |
| `ys-agent` 的退出信号 | 只有 Ctrl+C（无 `SIGTERM`） |
| `/stop`（weixin） | 走 `taskkill`（先温和后 `/F`），不是 `SIGTERM`/`SIGKILL` |
| TUI | 状态行时间按 UTC；`Ctrl+Z` 挂起为空实现；无终端挂断看守 |
| 测试 | `tools-basic` 与 `weixin-channel` 中靠 `sh` 造夹具的用例模块只在 unix 编译；其余用例未在 Windows 上跑过 |

## 4. 回归口径

- **Linux**：`./scripts/par-test.sh` 全量跑，失败仅剩本机嵌套 userns 被禁造成的 6 个 `ys-seabox` 用例
  （`namespace_test` 3、`spawn_test` 2、`leak_test` 1），与改动前基线一致。
  （曾经的 `tools-basic` 沙箱 `TMPDIR` 与 `debug_log` argv 超长两个环境相关失败已由上游 `b5ad16e` 修复。）
  `spawn_test::spawn_setup_failure_no_leak` 在并行负载下会因 2s 握手超时偶发失败，单跑通过。
- **Windows**：`cargo check --target x86_64-pc-windows-msvc --workspace --all-targets` 零错误零警告。
  复现需先装 target（`rustup target add x86_64-pc-windows-msvc`），无需 MSVC 链接器 —— `cargo check` 只做类型检查。
