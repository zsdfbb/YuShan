# Windows 沙箱后端 — 设计

> 上游：`context.md`（事实与开放问题）。本文定选型与落点。
> 目标：让 `ys-seabox` 在 Windows 上有一个**真后端**，而不是 no-op；并让 `ys-agent` 的
> `SandboxPolicy` 在 Windows 上不再是「降级直通」。

## 1. 选型：AppContainer 为主，Job Object 只管进程树/资源

| 机制 | 用途 | 决定 |
|---|---|---|
| **AppContainer**（`CreateAppContainerProfile` + `CreateProcess` 的 `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`） | 文件系统读写边界 | **采用** —— 它是 Windows 上唯一「默认拒读拒写、按路径授权」的机制，语义最接近 Linux 的 Landlock（grant-only）与 macOS 的 SBPL `(deny default)` |
| **Job Object**（`CreateJobObjectW` + `AssignProcessToJobObject`） | 杀整棵进程树（对应 `process_group`） | **采用** —— `ys-seabox` 已有 `process_group: bool`（`config.rs:43`），Windows 上「组杀」只能通过 Job Object 表达，`taskkill /T` 是 lib 侧不依赖（`ys-seabox` 是独立 crate，不调 shell）的兜底 |
| **受限令牌**（`CreateRestrictedToken`） | 降权 | **不采用** —— 表达不了路径粒度；与 AppContainer 同时用会让调试与错误归因复杂化 |
| **网络隔离** | 断网 / loopback | **gating 不实现**：AppContainer 需要 `internetClient` capability 才能联网，因此「不给能力 = 断网」天然可得；但 `NetAccess::{Deny, Loopback, Ports}` 的按端口粒度在 Windows 无对应物 ⇒ `--mac-net` / `--unshare-net` 在 Windows 上报错（与 macOS 上 `--seccomp-*` 报错同形） |

**为什么不是「受限令牌 + 手写 ACL」**：`CreateRestrictedToken` 只能降权（去特权/降 integrity level），
它不改变「能读哪些路径」——文件系统边界仍要靠 ACL 或 AppContainer。两条机制叠用没有额外收益。

## 2. 配置面：`SandboxConfig.windows: WindowsConfig`

与 `macos: MacOsConfig`（`config.rs:48`）同构，并**沿用既有裁决：平台配置面双向互斥**
（`README.md:51-52`）——Windows 上用 `--landlock` / `--seccomp-*` / `--mac-*` 一律硬错。

> **as-built 偏差**：`--windows-*` 的 CLI flag 尚未开（`cli.rs` 明写「本轮只落地库 API」），
> 这份互斥检查也没有 Windows 分支（只有 Linux 拒 `--mac-*` 与 macOS 拒 Linux 专属两处，
> 在 Windows 上那些旗标被静默忽略）。见 `docs/TODO.md` 的 Windows 适配条目。

```
pub struct WindowsConfig {
    /// 可写目录根（递归，含删除权）。对应 --windows-write
    pub write: Vec<PathBuf>,
    /// workspace 写根（--windows-workspace）
    pub workspace: Option<PathBuf>,
    /// 只读目录根（显式授予读，不授写）。对应 --windows-read
    pub read: Vec<PathBuf>,
    /// 读模式：All（默认，等同 Linux `/:ro` 语义）| Only(白名单)
    pub read_mode: Option<WindowsReadMode>,
    /// 凭据拒绝清单的替换值（None = 默认清单）
    pub credential_paths: Option<Vec<PathBuf>>,
}
```

**`WindowsReadMode::{All, Only}` 与 `MacReadMode` 同名同义**，但实现相反：
- `All`（默认）⇒ 给 AppContainer **显式授予**系统读根（`C:\Windows`、`C:\Program Files`、`C:\Program Files (x86)`、
  `%SystemRoot%\System32`）与 workspace，以及父进程当前可读的用户目录？—— 见 §2.1 的取舍。
- `Only` ⇒ 只授 `read` + `write` 里的路径。

### 2.1 默认读边界：接受「比 Linux/macOS 更严」，不拼人工白名单

macOS 默认 `MacReadMode::All`（`(allow file-read*)` + 凭据 denylist），Linux 默认 `/:ro` 全盘可读。
AppContainer 的默认语义是**拒读**，要复刻「读全盘」就得逐目录授予 ACL，而那等于手工维护一份系统目录清单，
维护成本高、漏一个目录就让 `cargo build` 莫名失败。

**决定**：Windows 的 `WorkspaceRw` 默认档 = **AppContainer 白名单 + 一组最小系统读根**
（`%SystemRoot%` / `%SystemRoot%\System32` / `C:\Program Files` / `C:\Program Files (x86)` 的只读）
+ workspace 读写 + `%TEMP%` 读写。**不承诺「读全盘」**。这是 Windows 与 Linux/macOS 的已知差异，
写进 `docs/design-final/windows.md` 的差异表。

## 3. 公开面变更（都是 breaking，须记 CHANGELOG）

`ys-seabox` 是独立可发布 crate，`README.md:119-122` 已有同类先例（0.1.0 加 `Seatbelt` 变体与 `macos` 字段）。

1. `DenyMechanism` 新增 **`AppContainer`** 变体（`lib.rs:125-134`）。
   不接受 `match` 穷尽的下游会在编译期报错 —— 与 0.1.0 那次一致。
2. `SandboxConfig` 新增 **`pub windows: WindowsConfig`** 字段（`config.rs:48` 旁边）。
   构造 `SandboxConfig` 的下游必须补 `..Default::default()`（与 0.1.0 那次一致）。
3. `StdioConfig::Piped` 的 `take_stdout() -> OwnedFd` 在 Windows 上无对应物（见 §4）。

## 4. stdio 面：每个平台各自交出「读端句柄」，不新增平台无关抽象

`SandboxChild::take_stdout() -> Option<OwnedFd>`（`lib.rs:745-748`）在 Windows 上没有等价物：
Windows 的管道读端是 `HANDLE`，`OwnedFd` 是 unix 专有类型。而 `tools-basic` 侧**必须**拿到流
（`Child::take_stdout` 返回 `Box<dyn AsyncRead>`，`launch.rs:83`，`bash` 全靠它）。

**决定**：`take_stdout` / `take_stderr` / `take_stdin` 在 Windows 上返回 **`Option<OwnedHandle>`**
（`std::os::windows::io::OwnedHandle`），与 unix 的 `OwnedFd` 一一对应，签名按平台分叉：

```rust
#[cfg(unix)]    pub fn take_stdout(&mut self) -> Option<std::os::fd::OwnedFd>
#[cfg(windows)] pub fn take_stdout(&mut self) -> Option<std::os::windows::io::OwnedHandle>
```

**这是「同一 API 两个平台类型」，不是新抽象层**（不引 trait object、不碰 tokio、
不破 `ys-seabox` 零 tokio 依赖的现状）。消费侧 `tools-basic` 各自把句柄包成 `AsyncRead`：
unix 走现有的 `AsyncFd<OwnedFd>`（`launch.rs:183`）；Windows 用 tokio 的
`tokio::net::windows::named_pipe` 不行（那是命名管道）⇒ 用 `tokio::io::windows::AsyncFd` 的等价物，
实际是 **`tokio::fs::File` / `spawn_blocking` 读句柄**。

**已实测（2026-12-26 真机）**：`tokio::fs::File::from_std(File::from(OwnedHandle))` 可用。

**实测补充（AppContainer 自己的坑，不写入设计也会撞）**：管道必须建成可继承（否则子进程拿不到
`hStdOutput`，退出码 `0xC0000142` = DLL 初始化失败），再用 `SetHandleInformation` 去掉父端的继承位。

> 备选（否决）：给 `SandboxChild` 加 `Box<dyn AsyncRead>` 出口。那会破 `ys-seabox` 零 tokio 依赖，
> 代价远大于收益。

> 备选（否决）：Windows 不支持 `Piped`、只支持 `Inherit` / `Files`。否决理由：
> `tools-basic` 的 `bash` / `grep` / `find` 全部走 `Piped` 拿输出，那样沙箱一落地 `bash` 就空返回。

### 4.1 `StdioConfig` 的 Windows 形态

`StdioConfig::Fd { stdin, stdout, stderr: i32 }`（`lib.rs:560-564`）的 `i32` 在 Windows 上是
**文件描述符号**（CRT fd）而不是句柄 —— `tools-basic` 现在传的是 `File::as_raw_fd()`
（`launch.rs:467-473`），在 Windows 上无意义。

**决定**：`StdioConfig::Fd` 保持 unix-only 语义；Windows 新增 **`StdioConfig::Handle { stdin, stdout, stderr: usize }`**
（`#[cfg(windows)]`，`0` = 不改该槽位，与 unix 的 `Fd { -1 }` 同义）。
`tools-basic` 的 `sandbox_stdio` Windows 分支把 `StdioTarget::Files` 的 `Arc<File>`
取 `as_raw_handle()` 填进 `Handle`；`imp.rs` 的 `setup_inherited_handles` 用
`DuplicateHandle` + `DUPLICATE_SAME_ACCESS` + `bInheritHandle=1` 复制一份后交给 `STARTUPINFO.hStd*`
（不能直接交原句柄，否则父进程仍持有它，子进程退出后管道/文件不会 EOF）。

> **已实测（2026-12-26 真机）**：`StdioConfig::Handle` 可用 —— `cmd /D /C echo from-handle-stdio`
> 经 `Handle` 接 stdout 到文件，exit 0，文件内容 `from-handle-stdio`。
> 于是 Windows 上沙箱开启后的 `bash_bg`（`background.rs` 的 `Files`）也能落盘。

## 5. 消费侧改动（`adapters/tools-basic/src/launch.rs`）

- **`build_config` 加 Windows 分支**（现在 `launch.rs:713-726` 是 `bail!`）：
  `WorkspaceRw` → `WindowsConfig { read_mode: All, workspace: Some(ws), write: [] }` +
  已授系统读根；`WorkspaceRo` → 同一个构造但 workspace 只给读不给写。
  与 Linux 分支一样，**路径一律 `PathBuf`，不经过 shell**（Windows 路径含 `\`、`\` 是转义符，
  `profile.rs::tokenize` 已经为此改过，见 `docs/design-final/windows.md:66`）。
- **`sandbox_stdio` 补 Windows 分支**（现在 `launch.rs:480-485` 返回 `Err`）：见 §4.1。
- **`Child::take_stdout` 的沙箱臂**（`launch.rs:90-94`）：Windows 分支从 `OwnedHandle` 包成
  `Box<dyn AsyncRead>`（见 §4）。**这条必须一起落地**，否则沙箱在 Windows 上 `bash` 直接空返回。
- **`launch.rs:731` 的 `mod tests { #![cfg(unix)] }`**：沙箱相关用例要在 Windows 上也有对应版本，
  按 `windows.md` §3.1 的内层 `#![cfg(windows)]` 约定写（外层 `cfg` 会被函数名 lint 误判）。


## 6. 探测与降级（不改既有不变量）

- `sandbox_applicable()`（`lib.rs:463-467`）在 Windows 上改为**真探测**：
  试建一个 AppContainer profile（`CreateAppContainerProfile`）再删掉；
  成功 ⇒ `true`，失败 ⇒ `false`。
  **as-built 未接线**：`windows::imp::probe_appcontainer` 已存在但只给 `check` 用，
  `sandbox_applicable()` 在 Windows 上仍恒 `false`（见 `docs/TODO.md:19`）。
- `build_sandbox`（`launch.rs:577`）的 `Err` 分支保持原样：Windows 上探测失败 ⇒
  降级直通 + `unavailable_hint`（`launch.rs:602`）。**不引入 fail-closed**（那是 `docs/TODO.md` 的沙箱缺口条目 ② 的独立待办）。
- `check_capabilities()` 的 Windows 分支（`lib.rs:242-254`）从写死的「not supported」表改成真探测输出：
  AppContainer / Job Object / 当前进程是否有管理员令牌（仅诊断，不作为可用性判据）。

## 7. `cfg` 组合从 2 变 3

落地时这几处要再分一次，逐条列出避免漏（都已在 `windows.md` 的 as-built 里记过一遍）：

| 落点 | 现状 | 需改 |
|---|---|---|
| `lib.rs:18` `pub mod child` | `#[cfg(unix)]` | 保持 unix-only；Windows 后端的 `execute` 走自己的实现 |
| `lib.rs:824-834` `SandboxImpl::execute` 默认实现 | `cfg(unix)` / `cfg(not(unix))` | Windows 上仍 `bail!`（无 `Piped`，见 §4） |
| `lib.rs:745-760` `take_std*` | `#[cfg(unix)]` | 加 `#[cfg(windows)]` 臂，返回 `OwnedHandle`（§4） |
| `lib.rs:210-217` `create_sandbox_impl` | Linux / macOS / bail | 加 `#[cfg(target_os = "windows")]` 臂 |
| `launch.rs:174-254` `AsyncPipe` | `cfg(all(sandbox, unix))` | 保持 unix-only（Windows 走 `Files` 的句柄路径） |
| `launch.rs:480-485` `sandbox_stdio` | `cfg(all(sandbox, not(unix)))` 返 `Err` | 拆出 `windows` 臂 |
| `crates/ys-seabox/Cargo.toml` | `libc` unix-only、无 windows 依赖 | 加 `[target.'cfg(windows)'.dependencies] windows-sys`（features：`Win32_Security_Isolation` / `Win32_System_Threading` / `Win32_System_JobObjects` / `Win32_Security` / `Win32_Storage_FileSystem`） |

## 8. 验收口径

- `cargo check --target x86_64-pc-windows-msvc --workspace --all-targets` 零错误零警告（现有门槛）。
- **真机**：Windows 上 `ys-seabox check` 列出 AppContainer 可用；
  `WorkspaceRw` 下能写 workspace、不能写 `C:\Windows`（越界命令被拒且 `classify_output` 归因成
  `Denied { mechanism: AppContainer, .. }`）。
- `--no-default-features` 下 `ys-seabox` 仍不进依赖图、关闭态行为逐字节不变。
- 新增的测试按 `docs/design.md` §12 测试矩阵对账；Windows 专属用例按 `windows.md` §3.1 的内层
  `#![cfg(windows)]` 约定写（不要外层 `cfg`，函数名 lint 会误判）。

## 9. 不做（明确）

- 不改「探测失败降级直通」这条不变量。
- 不做出口代理 / 按域名控网 / 改前快照 / 资源上限（各自独立立项）。
- 不把 Windows 配置面抽象成平台无关 schema（`docs/adr/0096` 已否决）。
