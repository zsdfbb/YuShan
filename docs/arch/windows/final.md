# Windows 适配 — As-built

> 性质：**实际建成记录**（as-built）。只写当前代码的样子。
> 日期：2026-12-26

## 一句话

全仓在 `x86_64-pc-windows-msvc` 上**可编译、可运行**：
shell 调用换成 `cmd /C`、进程终止换成 `taskkill /T /F`、文件锁换成 `LockFileEx`；
**沙箱（`ys-seabox`）在 Windows 上可用**：AppContainer（文件系统边界）+ Job Object（进程树）；
其余能力（工具 / TUI / 会话 / 记忆 / web）不降级。

验证方式：`cargo check --target x86_64-pc-windows-msvc --workspace --all-targets` 零错误零警告（需装该 target）。
**已在真实 Windows 机器上跑过全量测试**：`cargo test --workspace --no-fail-fast` 73 个测试二进制、
3180 个用例通过、0 失败、11 ignored（全为需真凭证的 e2e / 采集与性能基准）。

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
| home 目录 | `crates/ys-config/src/paths.rs`、`crates/ys-seabox/src/config.rs`、`crates/ys-seabox/src/macos/sbpl.rs`、`apps/ys-agent`、`apps/weixin-channel`、`adapters/tools-web` | `$HOME` | `$HOME` → `$USERPROFILE` |
| 进程存活探测 | `adapters/tools-basic/src/proc_state.rs::proc_state` | `kill(pid, 0)` / `sysctl` | `OpenProcess(SYNCHRONIZE)` + `WaitForSingleObject(0)` |
| 沙箱是否可用 | `crates/ys-seabox/src/lib.rs::sandbox_applicable` | linux 恒 `true`；macOS 试跑 `sandbox-exec` | **仍恒 `false`**（真探测 `probe_appcontainer` 只给 `check` 用，接线未做，见 §3.2） |
| 参数文件（`@file`）分词 | `crates/ys-seabox/src/profile.rs::tokenize` | `\` 转义任意下一字符 | `\` 只转义 shell 元字符，否则原样保留（否则 `C:\Users\…` 会被吃掉反斜杠） |
| 状态落盘的目录 fsync | `apps/weixin-channel/src/state.rs::write_locked` | `File::open(dir)?.sync_all()` | 跳过（Windows 上打开目录即 Access Denied） |
| 临时目录兜底 | `apps/ys-agent/src/worktree.rs::fallback_tmp` | `/tmp` | `$TEMP` → `$TMP` → `C:\Windows\Temp` |

## 2. 逐 crate 的改动

### 2.1 `adapters/tools-basic`

- **新增 `src/shell.rs`**：`SHELL_PROGRAM` / `SHELL_FORM` / `shell_args(command)` / `tool_description()`。
  `bash` 工具的 `program` 与 `-c` 参数一律经它生成，不再有第二处硬编码 `sh`。
  unix 侧的描述文案与适配前**逐字相同**（`apps/ys-agent/src/toolset.rs::prefix_fingerprint_is_anchored_and_stable` 的锚点）。
- **`proc_group.rs` 跨平台化**：`kill_group` 分 unix / Windows 两支，`kill_group_async` 两支共用；
  `bash.rs::terminate`、`exec.rs::run_bounded`、`background.rs::kill_group` 的三处组杀调用都不再挂 `#[cfg(unix)]`。
- **`StdioTarget::Fds { stdout: i32, stderr: i32 }` → `Files { stdout: Arc<File>, stderr: Arc<File> }`**：
  裸 fd 只在 unix 有意义。改文件句柄后两条直通路径用同一个 `dup_file_to_stdio`（内部 `File::try_clone`）。
  `background.rs` 的落盘因此不再需要 `as_raw_fd`。
- **沙箱臂**：unix 的 `async_pipe` / `AsyncPipe` / `set_nonblocking` 仍 `cfg(unix)`；
  Windows 的沙箱 stdio 走 `async_pipe_win`（`OwnedHandle` → `tokio::fs::File`）与自己的 `sandbox_stdio` 分支。
- **`Child::take_stdin` → `Child::close_stdin`**：唯一用途是关掉 stdin 写端，不再暴露 `OwnedFd`。
- **`background.rs`**：`ulimit -f` 那段包装脚本（`FILE_LIMIT_SCRIPT` / `ulimit_block_bytes` / `probe_ulimit_block` /
  `kernel_write_backstop_blocks`）只在 unix 编译；Windows 直接用 `cmd /C` 跑命令，**没有内核侧写盘兜底**，只剩输出上限闸门。
- **`proc_state.rs`**：`proc_state` 补 Windows 实现（`OpenProcess(SYNCHRONIZE)` + `WaitForSingleObject(0)`；
  打不开时按 `ERROR_INVALID_PARAMETER` ⇒ Gone、`ERROR_ACCESS_DENIED` ⇒ Running 分）；`windows-sys` 为 Windows-only 依赖。
- **测试**：`exec` / `bash` / `background` / `launch` / `find` / `grep` / `ocr` 的 `mod tests` 开头加内层 `#![cfg(unix)]`
  —— 这些用例靠 `sh` 脚本与 `fake_bin` 造夹具，Windows 上无法执行。
  用内层属性而非 `#[cfg(all(test, unix))]`：`scripts/lint-fn-name.py` 只认 `#[cfg(test)] mod` 为测试块，
  写外层 `cfg(all(…))` 会让块内的长名助手被误判违例。

### 2.2 `crates/ys-seabox`（Linux / macOS / Windows）

- 平台工厂本来就对第三个平台 bail，本次让它**在 Windows 上编译通过**：
  `child` 模块 `cfg(unix)`（它整篇是 `poll` + `fcntl` + `OwnedFd`）；`SandboxImpl::execute` 的默认实现同样分平台。
- `libc` 依赖降为 `[target.'cfg(unix)'.dependencies]`；`geteuid()` 统一走 `running_as_root()`（非 unix 恒 `true`）。
- `sandbox_applicable()` 在 Windows 上**仍恒 `false`**：真探测 `windows::imp::probe_appcontainer()`（试建再删一个
  AppContainer profile）已存在，但只被 `check_capabilities()` 用过，`sandbox_applicable()` 没有 `#[cfg(target_os = "windows")]`
  臂，落进「非 Linux / macOS ⇒ 恒 `false`」那条。后果是靠它当守卫的用例在 Windows 上全跳过
  （`assembly` 2 例、`app_loop` 1 例、`bash` 2 例、`bg_tools`、`ocr`、`fsop`、`launch`）。
- `config.rs` 与 `macos/sbpl.rs` 的 `expand_tilde` 补 `$USERPROFILE` 回退（Windows 不设 `HOME` ⇒ `~/.ssh` 展开不了）。
- `profile.rs::tokenize` 的 `\` 只转义 shell 元字符（空白 / 引号 / `\` / `#`），否则原样保留：否则 Windows 绝对路径里的反斜杠被吃掉。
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
  `write_locked` 尾部的目录 `sync_all()` 只在 unix 做：Windows 上 `File::open(dir)` 本身就报 Access Denied。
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

`tools-web::temp_fetched_dir` 的「相对临时目录一律拒」在 Windows 上靠 `is_absolute()` 挡不住：那里的 `std::env::temp_dir()`
会按当前目录把相对的 `TEMP`/`TMP` 补成绝对路径，故它先读原始环境变量（`temp_base()`）。

### 2.7 `scripts/`

**未改动**。函数名 lint 只把 `#[cfg(test)] mod` 认作测试块（`#[cfg(all(test, unix))]` 不算），
所以平台的测试限制一律写在内层：`#[cfg(test)] mod tests { #![cfg(unix)] … }`。

## 3. Windows 上的已知差异与限制
| 场景 | 表现 |
|---|---|
| 沙箱（`ys-seabox`） | **可用**：`AppContainer`（文件系统边界）+ `Job Object`（进程树）。`check` 报 AppContainer / Job Object 均 available；写越界路径被拒（os error 5）并归因成 `Denied { mechanism: AppContainer, .. }` |
| `bash` / `bash_bg` 的命令语言 | 是 `cmd /C`，不是 POSIX `sh`；`cd` 前缀剔除、管道语法等仍按原逻辑处理 |
| 后台命令写盘兜底 | 没有 `ulimit -f` 等价物，只有输出上限闸门（超限杀进程） |
| `grep` / `find` 的无后端回退 | 回退路径跑的是 `grep -r` / `find`，Windows 上不存在 ⇒ **需装 ripgrep 与 fd**（探测已补 `.exe`） |
| 文件权限收紧（0600） | 空实现（Windows 无 mode 位；由用户目录 ACL 兜底） |
| `ys-agent` 的退出信号 | 只有 Ctrl+C（无 `SIGTERM`） |
| `/stop`（weixin） | 走 `taskkill`（先温和后 `/F`），不是 `SIGTERM`/`SIGKILL` |
| TUI | 状态行时间按 UTC；`Ctrl+Z` 挂起为空实现；无终端挂断看守 |
| 测试 | `tools-basic` 与 `weixin-channel` 中靠 `sh` 造夹具的用例模块只在 unix 编译；其余用例已在真机全量跑过（§4） |

### 3.1 测试的 Windows 限制（实测后逐条加的）

均在确认「夹具前提只在 POSIX 上成立」后加 `#[cfg(unix)]`（多为单例属性，不是整个模块）：

| 原因 | 用例 |
|---|---|
| 夹具命令是 POSIX shell（`sleep` / `dd` / `$!` / `yes \| head` / `sh -c`） | `background_command` 6、`bg_tools` 3、`weixin bridge::tests::ping_times_out_instead_of_hanging` 与 `slow_agent` |
| 夹具走 POSIX 降级 `grep` 二进制 | `integration::test_grep_tool_via_loop_end_to_end` |
| 单个 argv 超 Windows 命令行上限（32K） | `debug_log::t7_compaction_and_turn_usage_appear_together`（100 KB） |
| 文件名含 Windows 非法字符（`"` / `\t` / `\n` / ESC） | `skills` 2 例、`roles::illegal_name_char_dir_is_skipped_with_diagnostic` 的制表符半边 |
| 要求沙箱后端在场 | `assembly` 两例的 `has_sandbox()` 断言改用 `sandbox_applicable()` 守卫；`classify_output_test` 靠同一个开关跳过 |

按平台重写（不跳过）的同口径用例：
`app_loop::{run_shell_nonzero_exit_still_records_output, run_shell_empty_output_still_emits_output, cleaning_one_session_does_not_kill_another_session}`
（`sleep` → `ping -n`、「挂住」命令与退出码命令按平台取）、`ys-tui-coding` 的 `restore_sequence`（鼠标捕获 / 键盘增强在 Windows 上走 winapi 而非 ANSI，只 unix 断言转义序列）、
`tools-web` 的临时目录环境变量（`TMPDIR` vs `TEMP`/`TMP`）。
`ys-tui-coding::test_spawn_writer_feeds_child_stdin_and_closes_it` 是 unix-only：夹具靠 `sh` 转发 stdin（Windows 的 `more` 按控制台宽度分页、中文还会因代码页乱码）。

工具表指纹锚按平台分两份（`apps/ys-agent/src/toolset.rs::FP_TOOLS_ANCHOR` / `FP_PARENT_ANCHOR`）：
Windows 上 `bash` 工具描述是 `cmd /C`，与 unix 的 `sh -c` 不同 ⇒ 同一份锚不可能两边都对。

**把路径写进 `config.toml` 的夹具一律要转义反斜杠**（`toml_str`）：Windows 路径含 `\`，未转义时 TOML 报「非法转义」⇒ 整份配置读不进，
表现为 `No model configured` / 「找不到会话」这类误导性错误。同理跨平台的「绝对路径」断言不能用 `/tmp/…`（Windows 上无盘符 ⇒ `is_absolute()` 为假）。
测试里的 `canonicalize` 助手要去 `\\?\` 逐字前缀（同 `worktree.rs::strip_verbatim`）：否则拼出的路径 git 不认。

### 3.2 Windows 沙箱验收（2026-12-26 真机）

`ys-seabox` 新增 Windows 后端（AppContainer + Job Object，见 `docs/arch/windows-sandbox/design.md`、
`docs/adr/0103-windows-sandbox-backend.md`）。真机实测：

| 项 | 结果 |
|---|---|
| `ys-seabox check` | `AppContainer available` / `Job Object available`（运行时探测，非写死） |
| `ys-seabox run -- cmd /D /C echo hi` | 输出 `hi`，exit 0 |
| 子进程 `hostname.exe` | exit 0，输出真实主机名 |
| 写越界（`C:\Windows\...`） | **拒绝**（os error 5 拒绝访问） |
| 写工作区 | 成功 |
| 读 `C:\Windows` | 成功（系统目录自带 `ALL APPLICATION PACKAGES` 读权限） |
| 读工作目录 | 成功（`spec.cwd` 的 ACE 在 `spawn` 时按需补授） |
| `ys-seabox --lib` 单元测试 | 93 passed / 0 failed |

实测中修掉的五个真 bug（都只在 AppContainer 下暴露）：

1. **不该给系统目录授 ACE**：`SetNamedSecurityInfoW` 对 `C:\Windows\System32` 报 error 5。
   系统目录自带 AppContainer 读权限，只需授用户目录 + 工作区 + `%TEMP%`。
2. **必须带 `CREATE_UNICODE_ENVIRONMENT`**：传了 UTF-16 环境块却没这个 flag ⇒ `CreateProcessW` 报 error 203。
3. **`lpApplicationName` 传 null**：给了它就不搜 `PATH`，裸 `cmd` 报 error 2。
4. **管道可继承**：`CreatePipe` 两端都设不可继承 ⇒ 子进程拿不到 `hStdOutput`，
   退出码 `0xC0000142`（DLL 初始化失败）。改成可继承 + `SetHandleInformation` 去掉父端继承位。
5. **`cmd /C` 后的脚本文本不能加引号**：cmd 解析的是原始命令行而非 argv，
   `cmd /D /C "echo hi"` 会把整个带引号的串当命令名。`build_command_line` 对
   cmd 的 `/C` / `/K` 后那一个参数原样拼。

`StdioConfig::Fd` 仅 unix（Windows 用 `Handle`，`windows/imp.rs` 收到 `Fd` 会 bail）；`StdioTarget::Files` 的沙箱路径
走 `StdioConfig::Handle`（`launch.rs::sandbox_stdio` 的 Windows 臂，§3.2 有实测）。

未实现（写进 `docs/TODO.md:21`）：凭据拒绝清单（`WindowsConfig.credential_paths` 有字段但不生效，
`launch.rs::build_config` 的 Windows 臂忽略该入参）、网络按端口控制（AppContainer 不给 `internetClient`
能力即断网，但无按端口粒度）、`sandbox_applicable()` 的 Windows 真探测、`--windows-*` 的 CLI flag
（只有库 API，`cli.rs` 明写「本轮只落地库 API」）、平台互斥检查的 Windows 分支（设计写「Windows 上用
`--landlock` / `--seccomp-*` / `--mac-*` 硬错」，`cli.rs` 只有 Linux 拒 `--mac-*` 与 macOS 拒 Linux 专属两处，
Windows 上这些旗标被静默忽略）。

### 3.3 DACL 的改法与还原

`grant_path` / `revoke_path` 都走 `modify_dacl`：**先用 `GetNamedSecurityInfoW` 读出旧 DACL**，
把它当 `SetEntriesInAclW` 的 `OldAcl` 合并，再 `SetNamedSecurityInfoW` 写回。

`OldAcl` 传 `null` 只会按传入的 `EXPLICIT_ACCESS` **新建**一条 ACL，
而 `SetNamedSecurityInfoW` 把它当**整个 DACL** 写回 —— 那会抹掉用户 / SYSTEM / Administrators
原有的 ACE，工作区再也进不去（本 PR 已修）。

`WinSandbox::drop` 按构造期 + 每次 `spawn` 的 `granted` 表逐条 `REVOKE_ACCESS` 撤 ACE，
不给用户目录留沙箱痕迹；构造期任何一条授予失败也会回滚已授出的。

## 4. 回归口径

- **Linux**：`./scripts/par-test.sh` 全量跑，失败仅剩本机嵌套 userns 被禁造成的 6 个 `ys-seabox` 用例
  （`namespace_test` 3、`spawn_test` 2、`leak_test` 1），与改动前基线一致。
  （曾经的 `tools-basic` 沙箱 `TMPDIR` 与 `debug_log` argv 超长两个环境相关失败已由上游 `b5ad16e` 修复。）
  `spawn_test::spawn_setup_failure_no_leak` 在并行负载下会因 2s 握手超时偶发失败，单跑通过。
- **Windows**：`cargo check --target x86_64-pc-windows-msvc --workspace --all-targets` 零错误零警告。
  复现需先装 target（`rustup target add x86_64-pc-windows-msvc`），无需 MSVC 链接器 —— `cargo check` 只做类型检查。
- **Windows 测试**：真机上跑 `cargo test --workspace --no-fail-fast`。第一轮 98 例失败已修完，第二轮剩 25 例（又修 5 处，见下）：
  `background.rs` 的 `kill_group` 在非 unix 是空实现（`proc_group` 早已跳平台，却漏了这一层封装 ⇒ 后台进程杀不掉）；
  `tools-web::temp_fetched_dir` 在 Windows 靠 `is_absolute()` 挡不住相对 `TEMP`（`temp_dir()` 会按 CWD 补成绝对 ⇒ 改成先看原始环境变量）；
  `worktree_cli` 的 `config.toml` 路径未转义反斜杠 + 测试 `canonical` 助手带 `\\?\` 前缀；
  `weixin-channel/src/main.rs` 测试的 `state_dir` 同理；`spawn_writer` 夹具改回 unix-only。
- **第三轮**：只剩 2 例（`worktree_cli` 的 `create_launches_session_in_the_new_tree` / `u3_resume_restores_recorded_worktree`），
  同一根因：测试拿**原始**路径比对**未解析的 JSON 行**（路径里的 `\` 在 JSON 里双写）。
  加 `json_path()` 助手转义后再比（unix 路径无 `\` ⇒ 恒等，不改现有行为）。
- **真机全量复跑（2026-12-26）**：`cargo test --workspace --no-fail-fast` ⇒ 73 个测试二进制、
  **3180 passed / 0 failed / 11 ignored**。11 个 ignored 全是需真凭证的 e2e/采集（`harvest_*`、`bench_report`、
  `e2e_*`）与性能基准（`perf_*`、`n13_first_frame_baseline`、`write_baseline_golden`），与平台无关。
  前三轮修复（98 → 25 → 2 → 0）已在真机上确认收口。
- **乱码修复的端到端验收（2026-12-26）**：mock SSE 模型发一个 `bash` 工具调用跑 `cmd /C echo 中文测试ABC`，
  断言第二次请求体的 messages（即 agent 拿到的 tool result）含原文中文且无 U+FFFD。
  （该验收用例是一次性验证用的删除了 —— 仓库内没有它。）
  本机前置：`rg` 16.0.0 / `fd` 10.5.2 已装（`/e/wsl/tools/bin`）。
- **weixin-channel 真机验收（2026-12-26，已登录）**：凭证已落盘（`status` 报已登录、白名单 2 人）；
  `run` 启动横幅正常、能在 PATH 上找到 `ys-agent.exe`（PATHEXT 探测）；
  **单实例锁（`LockFileEx`）实测有效** —— 第二个 `run` 被拒并报出锁文件路径、退出码 1（唯一的 Windows 专属锁实现，此前的单测全部 `cfg(unix)`）；
  日志里有 **3 次**完整的真实往返（回合 19 / 2 / 1 轮，回发 627 / 311 / 266 字符）。
  **入站图片**也已跑通：`media/inbound/2592-0-image.jpg`（836 KB 带 EXIF 的真 JPEG）→ 路径拼进 prompt →
  agent 的 `view_image` 读出 `1216×2640 / 817.2 KiB`。
  `send` / `allow` / `status` 子命令也已跑过（中文输出与错误路径正常）；`send` 的**出站上传**仍只跑过 mock。

## 5. Windows 上用起来（启动前置 / 启动方式 / 注意事项）

### 5.1 前置

| 项 | 要求 | 怎么查 |
|---|---|---|
| 工具链 | Rust 1.88+，host `x86_64-pc-windows-msvc` | `rustc -vV` 看 `host:` |
| 链接器 | MSVC Build Tools（`link.exe` + Windows SDK）。rustc 自己找，不在 `PATH` 也行 | `vswhere.exe -products * -property installationPath` |
| 终端 | Windows Terminal 或能设 UTF-8 代码页的 `conhost` | — |
| `grep` / `find` 后端 | **装 ripgrep 与 fd**：无后端时回退跑 `grep -r` / `find`，Windows 上不存在 | `rg --version` / `fd --version` |

- **不需要 WSL**：二进制是原生 PE，直接双击 / PowerShell / Git Bash 都能起。
- **不需要 `HOME`**：路径回落 `$USERPROFILE`（见 §1 的 home 目录行）。
- Git Bash 里有 `link.exe`（`/usr/bin/link.exe`，是 `ln` 的别名）**不是** MSVC 的链接器 —— rustc 不靠 `PATH` 找链接器，所以不冲突，但别把它当成链接器。

### 5.2 安装与启动方式

**一键安装**（在仓库根目录的 PowerShell / cmd 里）：

```console
> .\scripts\install.cmd                           # 构建 release + 安装 + 自检
> ys-agent --version                              # 验证：应打印 ys-agent 0.0.2
> where.exe ys-agent                              # 验证：应指向安装目录
```

不需要先卸载：脚本是原地覆盖安装（`已覆盖：<dir>\ys-agent.exe`）。

**全部开关**（两边同名，unix 侧用 `--`、Windows 侧用 `-`）：

| 命令 | 作用 |
|---|---|
| `.\scripts\install.cmd` | 装 `ys-agent`（默认目标） |
| `.\scripts\install.cmd weixin-channel` | 装 `ys-weixin-channel`（会 spawn `ys-agent`） |
| `.\scripts\install.cmd all` | 两个二进制都装 |
| `.\scripts\install.cmd -DryRun` | 只报计划 + 查工具链，不构建不落盘 |
| `.\scripts\install.cmd -Dest DIR` | 换安装目录 |
| `.\scripts\install.cmd -NoPath` | 不把安装目录写进用户级 PATH |
| `.\scripts\install.cmd -Uninstall` | 只删二进制，不碰 `~\.yushan` |

`-DryRun` 是零副作用的前置验证：不构建、不写文件、不碰 PATH。

**怎么判成败**：看退出码与最后几行。正常时三条关键输出齐全：
cargo 的 `Finished` 行（release profile）、`已安装：`（或 `已覆盖：`）、`自检通过（--help 退出码 0）`。

| 错误文案 | 做什么 |
|---|---|
| `找不到 cargo。先装 Rust 工具链` | 按提示装 rustup：https://rustup.rs |
| `rustc X 过旧，需 >= 1.88` | `rustup update stable` |
| `找不到 MSVC 链接器（VS Build Tools）` | `winget install Microsoft.VisualStudio.2022.BuildTools`，装完重开终端 |
| `构建失败（退出码 N）` | 看上一行 cargo 的输出 |
| `cannot be loaded because running scripts is disabled` | 误跑了 `.ps1`；用 `install.cmd`（它带 `-ExecutionPolicy Bypass`） |

**卸载**：

```console
> .\scripts\install.cmd -Uninstall
```

只删二进制（同名 `.old` 也清），**不动** `~\.yushan`（凭证 / 会话 / 配置 / 日志）。
要连用户数据一起清就自己删 `%USERPROFILE%\.yushan` 与 `%USERPROFILE%\.ys-weixin-channel`。

**验证安装**（不碰现有安装的做法）：装到临时目录并带上 `-NoPath`，再反向卸掉。

```console
> .\scripts\install.cmd -Dest tmp\testinstall -NoPath
> .\scripts\install.cmd -Dest tmp\testinstall -NoPath -Uninstall
> Remove-Item tmp\testinstall -Recurse -Force -ErrorAction SilentlyContinue
```

两坑：① 临时目录一定带 `-NoPath`，否则会把 `tmp\testinstall` 写进你的用户级 PATH；
② 卸载只删文件不删目录，所以目录空着还在，最后那条 `Remove-Item` 才有意义；
如果没跑过安装就直接跑卸载，会报「不存在，无需卸载」（退出码 0，不是错），
接着 `Remove-Item` 会报错 —— 因为目录根本没被创建。

**启动**：

```console
$ ys-agent                                        # 交互式 TUI
$ ys-agent -p "解释这个仓库的架构"
$ ys-agent --json "跑一遍测试"
```

`install.cmd` 是 `install.ps1` 的批处理包装，只做一件事：带 `-ExecutionPolicy Bypass` 转调它。
Windows 客户端默认的执行策略是 `Restricted`，直接 `\install.ps1` 会被拒（`cannot be loaded
because running scripts is disabled on this system`），而用户不该为装个工具改机器配置。

**`install.sh` 在 Windows 上用不了**：它的依赖检查只认 Debian/Ubuntu 与 macOS，在 Git Bash 下会停在
「找不到 C 链接器 cc」——那份 `cc` 检查是给 unix 用的，Windows 走 MSVC。

`install.ps1` 与 `install.sh` 同形（目标 `ys-agent` / `weixin-channel` / `all`，`-Dest` / `-DryRun` /
`-Uninstall` / `-NoPath`），另有三处 Windows 必需的差异：

| 差异 | 为什么 |
|---|---|
| 不查 `cc`，改查 **MSVC 链接器**（`vswhere.exe` + `VC.Tools.x86.x64`） | rustc 自己找 `link.exe`；缺 VS Build Tools 时只会在构建末尾抛个链接错，故提前探测并给出 `winget install Microsoft.VisualStudio.2022.BuildTools` |
| 装完把安装目录**追加进用户级 PATH**（`-NoPath` 关掉） | 新机器上默认落点是 `%LOCALAPPDATA%\Programs\yushan\bin`，不在 PATH ⇒ 不写的话装完敲 `ys-agent` 仍是「找不到」。动注册表原值并按原类型写回，不展平 `%USERPROFILE%` |
| 目标文件被占用时**先改名再写** | Windows 不允许覆盖运行中的 `.exe`，允许改名 ⇒ 旧文件留成 `<bin>.exe.old`，占用它的进程退出后可删 |

**安装落点**：`PATH` 上已有 `ys-agent.exe` 时用它所在目录（升级原地覆盖），否则
`%LOCALAPPDATA%\Programs\yushan\bin`。`-Dest DIR` 可换。

**不经过本仓库 scripts 的安装方式**：

```console
$ cp target/release/ys-agent.exe /path/in/PATH/ys-agent.exe
```

放到 `PATH` 里的任一目录即可（`where ys-agent` 能查到就算成了）。
注意这是**副本**：重新构建后要再拍一次。

### 5.3 注意事项

- **沙箱可用**：`ys-seabox` 的 Windows 后端 = AppContainer（文件系统边界）+ Job Object（进程树）；
  默认读边界是「系统目录 + 工作区」（不承诺读全盘，AppContainer 是白名单模型）。
  `bash_bg` 的 `StdioTarget::Files` 走 `StdioConfig::Handle`（`DuplicateHandle` 后交 `STARTUPINFO.hStd*`）。
  未实现：凭据拒绝清单、网络控制、`sandbox_applicable()` 的 Windows 真探测、`--windows-*` CLI flag、
  平台互斥检查的 Windows 分支（详见 §3.2）。
- **`bash` 工具跑的是 `cmd /C`**，不是 POSIX sh：`ls` / `cat` / `od` / `tr` 这些不存在，管道与引号规则也不同。
  工具描述里会写明是 `cmd /C`。想让 agent 用 Git Bash 就跑 `cmd /C "bash.exe -c \"...\""`。
- **控制台编码**（本轮修复）：ys-agent 启动时把控制台输出代码页切到 UTF-8（65001）；
  子进程输出先按严格 UTF-8 解，不成再按 GBK（`encoding_rs`，覆盖 936 代码页）解。
  ⇒ 中文不再在两边任一处变乱码。若在旧终端上看到过乱码，换 Windows Terminal。
- **后台命令没有 `ulimit -f` 等价物**：只有输出上限闸门（超限杀进程）。
- **只有 Ctrl+C**：没有 `SIGTERM` 处理器。
- **TUI 差异**：状态行时间按 UTC；`Ctrl+Z` 挂起为空实现；无终端挂断看守。
- **剪贴板**：粘贴走 `clip.exe`（读方向没有工具，用终端的 `Ctrl+Shift+V`）。
- **`~/.yushan/` 落点不变**（`config.toml` / `sessions/` / `logs/` …），在 Git Bash 下是 `/c/Users/<name>/.yushan`。

