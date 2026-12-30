# ADR-0103：Windows 沙箱后端 —— AppContainer + Job Object

- 状态：accepted
- 日期：2026-12-26
- 上下文：[`docs/arch/windows-sandbox/context.md`](../arch/windows-sandbox/context.md)
- 设计：[`docs/arch/windows-sandbox/design.md`](../arch/windows-sandbox/design.md)
- 前置：[ADR-0096](0096-security-as-optional-component.md)（Windows 后端另行立项）、[ADR-0080](0080-seabox-feature-isolation.md)（seabox 接入形态）

## 背景

`ys-seabox` 只有 Linux（Landlock + seccomp + namespaces）与 macOS（Seatbelt）两条后端，
第三平台是**显式裁决的 no-op**：

- `crates/ys-seabox/src/lib.rs:210-217` `create_sandbox_impl` 对非 Linux/macOS 直接 `bail!`
- `crates/ys-seabox/src/lib.rs:463-467` `sandbox_applicable()` 恒 `false`
- `crates/ys-seabox/src/lib.rs:242-254` `check_capabilities()` 输出「This platform is not supported」
- `adapters/tools-basic/src/launch.rs:713-726` `build_config` 对第三平台 `bail!`

四处一致 ⇒ Windows 上 `Exec` 降级直通 + 一行提示（`launch.rs:602` 的 `unavailable_hint`），
已记入 `docs/design-final/windows.md:116,219`。

`docs/TODO.md:21` 把「无 Windows 沙箱」列为 Windows 适配的硬阻塞之一，并写明「要做先走 `arch-explore`」。
本 ADR 是那份 arch-explore（`docs/arch/windows-sandbox/`）的决策记录。

## 决策

1. **机制：AppContainer 做文件系统边界，Job Object 做进程树/资源。**
   AppContainer（`CreateAppContainerProfile` + `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`）
   是 Windows 上唯一「默认拒读拒写、按路径授权」的机制，语义最接近 Landlock（grant-only）与 SBPL `(deny default)`；
   Job Object 承载 `process_group: bool`（`config.rs:43`）的组杀语义。
2. **不用受限令牌**（`CreateRestrictedToken`）：它只能降权、表达不了路径粒度；与 AppContainer 叠用无收益。
3. **新增公开面（均为 breaking）**：
   - `DenyMechanism` 加 **`AppContainer`** 变体（`lib.rs:125-134`）
   - `SandboxConfig` 加 **`pub windows: WindowsConfig`** 字段（`config.rs:48` 旁）
   - `SandboxChild::take_stdout/take_stderr/take_stdin` 在 Windows 上返回 **`OwnedHandle`**
     （按平台分叉签名，与 unix 的 `OwnedFd` 一一对应）
   - `StdioConfig` 加 **`Handle { stdin, stdout, stderr: usize }`**（`#[cfg(windows)]`）
   `ys-seabox` 是独立可发布 crate，`README.md:119-122` 已有 0.1.0 的同类先例；升版须记 CHANGELOG。
4. **默认读边界：接受「比 Linux/macOS 更严」。** `WorkspaceRw` 的 Windows 档 =
   AppContainer 白名单 + 最小系统读根（`%SystemRoot%`、`%SystemRoot%\System32`、
   `C:\Program Files`、`C:\Program Files (x86)` 只读）+ workspace 读写 + `%TEMP%` 读写。
   **不承诺「读全盘」**（复刻它要手工维护系统目录清单）。这是三平台已知差异，写进 as-built 差异表。
5. **平台配置面双向互斥沿用到 Windows**：Windows 上用 `--landlock` / `--seccomp-*` / `--mac-*` 硬错，
   与 README 现有的 Linux/macOS 互斥规则同形。
6. **不改「探测失败降级直通」这条不变量**（`docs/TODO.md` 的沙箱缺口条目 ② 是独立待办）。
   `sandbox_applicable()` 只把 `false` 改成**真探测**（试建再删一个 AppContainer profile），
   `build_config` 仍由 `Exec::detect` 的 `Err` 分支降级 + hint。
7. **不新增抽象层**：不把 Windows 配置面抽象成平台无关 schema（与 ADR-0096 决策 3 一致），
   不给 `SandboxChild` 引 `Box<dyn AsyncRead>`（会破 `ys-seabox` 零 tokio 依赖）。

## Considered Options

- **A · 维持 no-op**（否决）：Windows 上 `bash` 完全无边界；`docs/TODO.md` 的「沙箱与 OS 层隔离的缺口」条目里
  Windows 这一条是唯一「整平台无保护」的。
- **B · AppContainer + Job Object（采纳）**：唯一能在无管理员权限下做到路径级边界的组合。
- **C · 受限令牌 + 手写 ACL**（否决）：路径边界仍要 ACL，令牌只降权，两套机制叠用增加归因复杂度。
- **D · 只做受限令牌（降权、不做路径边界）**（否决）：给用户「有沙箱」的错觉，实际不拦任何路径。

## Consequences

- `cfg` 组合从 2 平台（unix / not-unix）变 3 平台（linux / macos / windows），
  七处落点见设计 §7（`child` 模块、`SandboxImpl::execute`、`take_std*`、`create_sandbox_impl`、
  `AsyncPipe`、`sandbox_stdio`、`Cargo.toml` 的 Windows 依赖）。
- `tools-basic` 侧要同时改三处：`build_config` 的 Windows 臂、`sandbox_stdio` 的 Windows 臂、
  `Child::take_stdout` 的沙箱臂（不改则 Windows 上 `bash` 空返回）。
- 已知差异：Windows 默认拒读（非读全盘）；`NetAccess::{Deny, Loopback, Ports}` 无对应物 ⇒
  `--mac-net` / `--unshare-net` 在 Windows 上报错；`StdioConfig::Fd { i32 }` 保持 unix-only，
  Windows 用新增的 **`StdioConfig::Handle { stdin, stdout, stderr: usize }`**（`#[cfg(windows)]`）。
- 两个技术风险已实测通过（2026-12-26 真机）：`OwnedHandle` → `AsyncRead` 走 `tokio::fs::File`；
  `STARTUPINFO.hStd*` 收的文件句柄用 `DuplicateHandle` 复制一份后能直接接收。
- 本 ADR 不落地代码；实现在 `docs/exec-plans/` 另起计划。
