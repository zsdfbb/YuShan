# Windows 沙箱后端 — 架构上下文

## 概述

`ys-seabox` 只有两条后端：Linux（Landlock + seccomp + namespaces）与 macOS（Seatbelt）。
第三个平台是**显式裁决的 no-op**（不是漏做），因此「把沙箱适配 Windows」的第一步不是改代码，
而是补一份 Windows 后端的机制选型设计。本上下文只做事实界定：现状是什么、可用机制有哪些、
约束在哪、哪些问题必须先答。

## 现有架构

### 平台裁决的三处集中点

| 落点 | 现状 |
|---|---|
| `crates/ys-seabox/src/lib.rs:210-217` | `create_sandbox_impl` 对非 Linux/macOS 直接 `bail!` |
| `crates/ys-seabox/src/lib.rs:463-467` | `sandbox_applicable()` 非 Linux/macOS 恒 `false` |
| `crates/ys-seabox/src/lib.rs:242-254` | `check_capabilities()` 非 Linux/macOS 输出「This platform is not supported」 |
| `adapters/tools-basic/src/launch.rs:713-726` | `build_config` 对第三平台 `bail!` |

四处一致：**Windows ⇒ 沙箱不存在 ⇒ `Exec` 降级直通 + 启动期一行提示**（`launch.rs:600-607`
的 `unavailable_hint`）。这是 `docs/design-final/windows.md:116,219` 记录的 as-built 行为。

### 核心抽象与「Windows 缺什么」

| 抽象 | 位置 | Windows 对应物 |
|---|---|---|
| `SandboxImpl`（`spawn` / `execute` / `classify_exit`） | `lib.rs:816-850` | 无实现 |
| `SandboxChildImpl`（`try_wait`/`wait`/`wait_timeout`/`kill`/`id`/`take_stdio`） | `lib.rs:781-806` | 无实现 |
| `SandboxConfig.macos: MacOsConfig` | `config.rs:48` | 无 `windows` 字段 |
| `DenyMechanism::{Landlock, Seccomp, Seatbelt, Unknown}` | `lib.rs:125-134` | 无 Windows 变体 |
| `StdioConfig::Piped` 的 `take_stdout() -> OwnedFd` | `lib.rs:745-760` | Windows 无 `OwnedFd` 语义的等价公开面 |
| `child::run_to_output`（`poll` + `fcntl` + `waitpid`） | `child.rs:34-115` | 整篇 unix-only，`lib.rs:18` 挂 `cfg(unix)` |
| `sandbox_stdio` / `AsyncPipe`（`AsyncFd<OwnedFd>`） | `launch.rs:174-254` | `#[cfg(all(feature="sandbox", unix))]` |

**`SandboxChild` 的 stdio 面是最大的结构障碍**：`take_stdout` 返回 `OwnedFd`，Windows 的管道句柄是
`HANDLE`。两个选项——(a) 给 `SandboxChild` 加平台无关的 `AsyncRead` 出口，(b) Windows 后端不提供
`Piped` 只提供 `Inherit`/`Files`。两者都改公开面。

### 消费侧

`adapters/tools-basic` 只在三处关心沙箱：`Exec` 持有 `Option<Arc<ys_seabox::Sandbox>>`（`launch.rs:263`）、
`build_config`（`launch.rs:577` 起，无 Windows 臂）、`unavailable_hint`（`launch.rs:602`）。
`Exec` 的 `Child::Sandbox` 臂在 `not(unix)` 上 `take_stdout` 恒 `None`（`launch.rs:92-94`）——
即使后端落地，这条臂也必须先改成能取到流。

### 外部依赖（Windows 侧可用机制）

| 机制 | 提供 | 能表达 | 是否需要管理员 |
|---|---|---|---|
| **AppContainer**（`CreateAppContainerProfile` + `SECURITY_CAPABILITIES`） | Win8+ | 读/写权限按 capability 与 ACL 授予；**默认拒读拒写**，接近 Landlock 的「白名单」模型 | 否（进程级，不需管理员） |
| **受限令牌**（`CreateRestrictedToken` + `SetTokenInformation`） | Win2k+ | 降权/去特权；不能表达路径粒度 | 否 |
| **Job Object**（`AssignProcessToJobObject`） | Win7+ | 进程树、CPU/内存/进程数上限、被授予的 UI 限制 | 否 |
| **`CreateProcessAsUserW` / `CreateProcess` + 属性列表** | — | 以受限/AppContainer 令牌起子进程（`PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`） | 否 |
| **`windows-sys`** | 本仓已在用（`tools-basic` / `weixin-channel`） | FFI 绑定 | — |

**关键限制（待设计确认）**：AppContainer 的「默认拒读」意味着**不是**「读全盘 + 写工作区」
——现 macOS/Linux 默认档位（`MacReadMode::All` / Linux `/:ro`）在 AppContainer 里要反过来写
（授予读 capability/ACL 的路径清单）。这决定了 Windows 上 `WorkspaceRw` 的语义选择。

## 约束

- **技术**：
  - `ys-seabox` 是**独立可发布 crate**，不依赖本仓其它 crate；`DenyMechanism` 与 `SandboxConfig` 无
    `#[non_exhaustive]`，新增变体/字段都是 breaking（`README.md:119-122` 已有同类先例）。
  - 加了第三个后端后 `cfg` 组合从 2 变 3：`child` 模块（整篇 unix-only）、`SandboxImpl::execute`
    默认实现、`SandboxChild::take_std*`、`launch.rs` 的 `AsyncPipe` 都要再分一次。
  - `default-features = false` 下 `ys-seabox` 不进依赖图、`Exec` 是零字段 ZST（`design-final/sandbox.md:14`）；
    Windows 后端不得破坏这条。
  - 关闭态行为须**逐字节不变**；`--no-default-features` 构建仍不得引入 `ys-seabox`。
  - 现有不变量：能力探测失败是**降级直通**（不 fail-closed），`docs/TODO.md:23` 的 ④ 已把
    fail-closed 列为独立待办 —— Windows 后端不应顺手改这条。
- **性能**：`Sandbox` 每 workspace 构造一次复用；`build_config` 把策略翻成平台配置。
  Windows 每个 workspace 建一次 AppContainer profile 与 ACL 授予，属于构造期成本，不进每条命令热路径。
- **演进**：`docs/arch/clawteam-requirement-fit/context.md:11` 把 Windows AppContainer 列为
  「需新后端」的一项；`docs/adr/0096` 明写「Windows 后端…另行立项设计，不在本次交付」。
- **组织**：项目约定新需求走 `arch-explore → arch-design → arch-validate`；`docs/TODO.md:21`
  自己写着「要做先走 `arch-explore`」。本文件就是那一步的产物。

## 需求范围

### 范围内

- 界定 Windows 上 `ys-seabox` 的机制选型与它映射到哪些现有抽象。
- 列出「新增公开面」的全部代价（`DenyMechanism` 变体、`SandboxConfig.windows` 字段、
  `StdioConfig` 的处理方式、`MacReadMode` 的对应物）。
- 界定降级路径：无管理员 / 无 AppContainer → 不能静默变「有沙箱」。

### 范围外（明确不做的）

- 修改「能力探测失败降级直通」这条不变量（`docs/TODO.md:23` ④ 是独立待办）。
- 补 Windows 上的出口代理、按域名控网、改前快照、资源上限（各自独立立项）。
- 补内置文件工具（`write`/`read`/`edit`）的路径边界检查（`docs/TODO.md:23` ①）。
- 让 AppContainer 与 Landlock/Seatbelt 的**配置面**统一成一个平台无关 schema：
  `docs/adr/0096` 已明说不新增抽象层。

### 关键场景

- **场景 1（Windows 上的本地 coding agent）**：开发者在 Windows 上跑 `ys-agent`，
  Agent 执行 `cmd /C` 命令跑构建/测试。威胁模型与本地个人档一致（AI 手滑 / prompt 注入改坏宿主机）。
  当前表现为「无沙箱 + 一行提示」，即这条场景**完全不受保护**。
- **场景 2（企业协作档）**：需要在 Windows 上做到整盘默认拒读。AppContainer 天然是白名单模型，
  反而是两平台里更贴近这个场景的；但本仓定位仍是组件化 runtime，不承接企业交付。

## 未澄清问题

- [ ] **`WorkspaceRw` 在 Windows 上的读边界**：现 macOS 默认「读全盘 + 凭据黑名单」。
      AppContainer 是白名单模型，「读全盘」要逐目录授予 ACL（含 `C:\Windows` / `C:\Program Files` /
      系统 DLL）—— 是接受「默认拒读」（语义比 Linux/macOS 更严），还是人工拼一份读白名单？
- [ ] **管道句柄怎么进 `SandboxChild`**：`take_stdout() -> OwnedFd` 在 Windows 上没有等价物。
      是加平台无关的异步读出口（改公开面），还是 Windows 后端只支持 `Inherit` / `Files`（不支持 `Piped`
      ⇒ `execute` 也走不通）？
- [ ] **`SandboxPolicy::WorkspaceRo` 的 Windows 表达**：AppContainer 下「只读」= 只授 `FILE_READ_*`
      不授写，还是要另建一组 ACL 条目？
- [ ] **降级文案**：已有 `unavailable_hint`（`launch.rs:602`）。Windows 后端只在某些条件下可用时，
      是复用这条还是加一条 Windows 专属提示？
- [ ] **`DenyMechanism` 变体名**：`AppContainer` 还是 `WindowsAppContainer`？（新增变体对下游 `match`
      是 breaking，`README.md:119-122` 有先例说明这类变更要记 CHANGELOG）
- [ ] **是否顺带把 `check_capabilities()` 的 Windows 分支写成真探测**（当前是写死的「not supported」表）。

## 后续建议

- 先回答上面的未澄清问题，再进 `arch-design`：本文件只界定事实与选项，不定选型。
- 建议在 `arch-design` 里把「读写语义」「stdio 面」「降级路径」三件事定死，因为它们各自改公开面，
  且各自都能单独成为一条 ADR 的理由。
- 参考：`docs/design-final/windows.md`（Windows 适配 as-built）、`docs/design-final/sandbox.md`（seabox 接入 as-built）、
  `crates/ys-seabox/CONTEXT.md`、`docs/adr/0080-seabox-feature-isolation.md`、
  `docs/adr/0096-security-as-optional-component.md`、`docs/arch/clawteam-requirement-fit/context.md:11`。
