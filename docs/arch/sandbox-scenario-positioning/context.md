# 沙箱场景定位（本地个人使用 vs 企业 ClawTeam）— 架构上下文

## 概述

对参考图解 `sandbox-explainer-yushan-vs-clawteam-f4950518.html` 做架构层复核：它把 YuShan（`ys-seabox`）与 ClawTeam 的「同事请求沙箱」放在同一套评分标准下比较，但两者威胁模型不同。本上下文界定 YuShan 沙箱的定位、两套场景的边界，以及图解应如何改进。

## 现有架构

### 模块边界

- **`crates/ys-seabox`**：独立可发布 crate，不依赖本仓其它 crate；提供 Linux（Landlock + seccomp + namespaces）与 macOS（Seatbelt / SBPL）OS 级沙箱，CLI + crate API 双形态。
- **`adapters/tools-basic`**：`sandbox` feature（默认开）下，`Exec` 集中构造 `SandboxPolicy::{WorkspaceRw, WorkspaceRo, off}` 并分发给 `bash` / `bash_bg` / `grep` / `find` 等外起进程路径；`classify_output` 把内核拒绝归因回喂模型。
- **`apps/ys-agent`**：经 `config.toml` 的 `sandbox` 键（`rw` / `ro` / `off`）与 CLI `--no-sandbox` 选择档位；`plan` 只读角色恒 `ro`。
- **边界**：原定位为「不做安全」，现正解除（见 `docs/arch/security-positioning-change/context.md`）；`ys-seabox` 与 `ys-tool::ApprovalHandler` 已是内置安全抓手，但企业场景所需的整盘默认拒读、按域名控网、Fail-Closed、改前快照、Windows 后端尚未落地。

### 核心抽象

| 抽象 | 位置 | 含义 |
|---|---|---|
| `SandboxPolicy` | `adapters/tools-basic/src/launch.rs` | `WorkspaceRw` / `WorkspaceRo` / `off` |
| `SandboxConfig` | `crates/ys-seabox/src/lib.rs` | 平台相关策略 + 超时等运行参数 |
| `MacOsConfig` / `MacReadMode` / `NetAccess` | `crates/ys-seabox/src/macos/config.rs` | macOS 预设 + 覆盖；`MacReadMode::{All, Only}`、`NetAccess::{Deny, Loopback, Ports, All}` |
| `ExitReason` / `classify_output` | `crates/ys-seabox/src/lib.rs:848` | 区分内核拒绝与程序自身失败，含 stderr / locale 判据 |
| `CREDENTIAL_PATHS` | `crates/ys-seabox/src/macos/config.rs:38` | 8 项内置凭据黑名单；agent 侧默认去掉 `~/.ssh` 供 git SSH 握手，可经 `sandbox_credential_paths` 整份替换 |

### 关键数据流

`config.toml` / `--no-sandbox` → `Exec::detect_with_credentials(workspace, policy, credentials)` → `build_config`（Linux 四锚 Landlock `/:ro` + `/tmp:rw` + `/dev/null:rw` + `{ws}:rw|ro`；macOS `WorkspaceWrite|ReadOnly` + `~/.cargo`/`~/.rustup` 写根 + `NetAccess::All`）→ 外起命令 → 内核拒绝时 `classify_output` → `sandbox denied: …` 追加到工具结果。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| `crates/ys-seabox` | OS 级沙箱 | 0.1.0（path） | 独立 crate；`default-features = false` 引入 |
| Linux Landlock / seccomp / namespaces | 文件 ACL / syscall 过滤 / 隔离 | 内核 5.13+（ABI v1–v7） | 默认仅文件规则，不 `unshare-net`、不装 seccomp 黑名单 |
| macOS `sandbox-exec` / SBPL | 文件与网络规则 | macOS 27.0.1 arm64 实测 | 默认 `NetAccess::All` 由 agent 侧显式放通 |

## 约束

- **技术**：
  - 默认档位是「工作区可写 + 读全盘（Linux `/:ro`、macOS `MacReadMode::All`）+ 网络放通」；macOS 仅 8 项凭据黑名单（agent 侧 7 项），凭据清单可整份替换；`--mac-read` 可切 `Only` 白名单。
  - Linux 默认不控制域名，也不封网；macOS `NetAccess` 支持 `Deny` / `Loopback` / `Ports` / `All`，不支持按域名过滤。
  - 内置文件工具（`write` / `edit` / `read`）走进程内路径，不进沙箱；`ocr` 固定 `Exec::unsandboxed()`。
  - 无改前快照 / 回滚；沙箱能力不可用时降级直通并给一条 hint（不 fail-closed）。
  - 无 Windows 后端；`ys-seabox check` 只列能力与限制，不做 40+ 项金丝雀自检。
- **性能**：`Sandbox` 每 workspace 构造一次复用；Linux 每条命令重建 ruleset fd（估算 20–60 µs），macOS 一层 `sandbox-exec`（估算 2–10 ms）；无出口代理、无快照 I/O 开销。
- **演进**：`ys-seabox` 是独立可发布 crate，扩展企业能力（Windows AppContainer、出口代理、fail-closed、快照、工具收起）会改变其定位与依赖面，需要独立 ADR；本仓定位仍是组件化 runtime，不承接企业交付。
- **组织**：项目为轻量组件化 runtime，安全能力按场景作为可选组件组合（本地个人档 / 企业协作档），不再把安全整体外置给上层项目。

## 需求范围

### 范围内（本次探索）

- 厘清「本地个人使用」与「企业 ClawTeam」两套威胁模型，以及 YuShan 在其中的正确位置。
- 指出参考 HTML 的具体失准点（事实层 + 对比框架层）。
- 给出图解改进方向：先分场景，再比能力；把「差异」表述为「场景取舍」而非「谁赢谁输」。

### 范围外（明确不做的）

- 修改 `ys-seabox` 或 `ys-agent` 代码以实现 Windows / 出口代理 / fail-closed / 改前快照 / 内置工具隔离。
- 修改参考 HTML 文件本身（它在仓库外 `/home/zs/桌面/data/`）。
- 把 YuShan 重新定位为企业级安全沙箱。

### 关键场景

- **场景 1（本地个人使用）**：开发者在自己电脑上让 Agent 改项目代码、跑 `cargo build` / 测试 / 脚本。威胁是「AI 手滑或 prompt 注入改坏宿主机 / 误写凭据」，用户自己掌控机器、需要工具链可用与低摩擦；`WorkspaceRw` + 读全盘 + 黑名单 + 网络放通 + 拒绝归因是匹配这个场景的取舍。
- **场景 2（企业 ClawTeam）**：同事通过 IM 向运行在我电脑上的 AI 发请求，或企业私有化交付到员工办公机。威胁是「不可信请求者借 AI 偷看本机隐私 / 扫内网 / 借本机服务横向移动」，需要整盘默认拒读、按域名控网、Fail-Closed、改前快照、Windows 支持与工具面收起。
- **场景 3（跨场景误用）**：拿场景 2 的指标给场景 1 打分，会把「读全盘 / 放通网络 / 降级可用」误判成缺陷，掩盖两者本就不是同一个产品目标。

### 参考 HTML 的失准点（已核对代码与 as-built）

1. **框架错配（核心）**：用「防同事偷隐私」的标准评判一个「防 AI 改坏宿主机」的本地个人沙箱；第 3 站与第 4 站把「ClawTeam 深一个量级」当作总评，而不是「不同威胁模型下的不同取舍」。
2. **把场景取舍写成能力缺失**：读全盘、默认通网、降级直通、无快照在个人场景是可用性优先的有意默认；且 `ys-seabox` 已具备 `MacReadMode::Only`（`--mac-read`）、`NetAccess::Deny/Loopback/Ports`、`sandbox_credential_paths` 整份替换等收窄能力，图解只按 agent 默认档位描述，未提「能力存在但默认未开」。
3. **细节偏差**：
   - 对比表称「只堵 `~/.aws` 等 8 项（还放行了 `~/.ssh`）」——`ys-seabox` 内置 8 项含 `~/.ssh`，是 **agent 侧默认清单去掉 `~/.ssh`**（`docs/design-final/sandbox.md:73,128`），两层混为一谈。
   - 第 2 站 Landlock 条目称「只做加法（白名单）：默认什么都不给」——agent 侧默认给 `/:ro` 全盘读，不是「默认什么都不给」。
   - 第 2 站 Seccomp 条目把 USER_NOTIF 写成默认行为——`ys-seabox` 无默认 syscall 黑名单，`--seccomp-deny-nr` 才启用 USER_NOTIF；agent 默认不装 seccomp filter（`docs/design-final/sandbox.md:127`）。
   - 第 2 站把「7 种 namespace」与 Linux 默认行为混说——agent 默认只用 Landlock 文件规则，不 `unshare-net`。
   - 第 3 站场景 2 称 Windows「降级成无沙箱裸跑」——准确说法是 `build_config` 对非 Linux/macOS `bail!`，`Exec::detect` 给一条 `unavailable_hint` 后直通，并非有 Windows 沙箱再降级。

## 未澄清问题

- [x] 这次「看看如何改进」的交付物是什么：只输出改进建议清单，还是要重写/新做一份 HTML 图解（落点在哪）？**已确认：html 不动，仅产出架构上下文与改进建议**。
- [x] 图解的目标读者与立场：面向 YuShan 作者自省（该不该补企业能力），还是面向企业客户解释「YuShan 与 ClawTeam 各自适合什么场景」？**已确认：以新定位（ADR-0096）为准，安全能力作为可选组件按场景组合**。
- [x] 是否要把「本地个人 / 企业协作」做成配置档位（如 `sandbox = "strict"` 走 `MacReadMode::Only` + `NetAccess::Deny`），还是维持当前一维 `rw`/`ro`/`off` 并只在文档里讲清定位？**已确认：先改文，能力演进另起设计**。
- [x] 参考 HTML 中 ClawTeam 的 ADR-0358、40+ 项自检、出口代理三档等描述是否以其仓库原文为准？本次仅按 HTML 自述核对 YuShan 侧，未核实 ClawTeam 侧。**保持未核实（html 不动）**。

## 后续建议

- 先回答上面的未澄清问题，再决定走 `arch-design`（若涉及新配置档位 / 能力扩展）还是只改图解文案。
- 若只改图解：建议改成「先选场景（本地个人 / 企业协作）→ 再看各自威胁模型与默认策略 → 最后按场景列差异与可开启的收窄选项」，去掉跨场景总评与「深一个量级」式结论。
- 参考：`docs/design-final/sandbox.md`（as-built）、`docs/adr/0080-seabox-feature-isolation.md`、`crates/ys-seabox/README.md`、`crates/ys-seabox/CONTEXT.md`。
