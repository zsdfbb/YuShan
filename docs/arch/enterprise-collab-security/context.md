# 企业协作安全（机制与策略分离）— 架构上下文

## 概述

在 [ADR-0096](../adr/0096-security-as-optional-component.md) 解除「不做安全」定位后，探索「企业协作」场景（同事/外部请求者通过 IM 等通道驱动运行在用户机器上的 Agent）所需的安全能力，重点厘清**机制（enforcement point）与策略（policy 决策来源）的分离**。

## 现有架构

### 模块边界

- **`crates/ys-seabox`**（独立可发布）：OS 级强制点。Linux = Landlock + seccomp + namespaces；macOS = Seatbelt/SBPL。`SandboxConfig` 已有全套收窄构造器（`with_mac_read` / `with_mac_credential_paths` / `with_mac_net(NetAccess)` / `with_mac_git_write` / `with_seccomp_deny_nr` / `with_unshare_*` / `with_cap_*`），但 `ys-agent` 侧目前只消费其中一小段（见 `docs/design-final/sandbox.md`）。
- **`adapters/tools-basic/src/launch.rs`**：`Exec` 集中构造 `SandboxPolicy::{WorkspaceRw, WorkspaceRo, off}` → `build_config`（Linux 四锚 Landlock；macOS 预设 + 写根 + `NetAccess::All`）。`bash` / `bash_bg` / `grep` / `find` 经 `with_exec` 挂载。`classify_output` 归因。
- **`crates/ys-tool/src/approval.rs`**：`ApprovalHandler`（`needs_approval` + `request_approval`）/ `ApprovalChain` / `AutoApprove`。**唯一调用点** `crates/ys-loop/src/basic.rs:979`（`approve_or_skip_repeated` → `approve_tool_calls`）：按 `(tool_name, args)` 串行问，Denied 则该调用不进 `pending`，回喂 `操作被拒：{reason}`。`ys-agent` 两处都传 `AutoApprove`（`main.rs:1311`、`toolset.rs:496`）。
- **`crates/ys-tool/src/registry.rs`**：`ToolRegistry` 只按名查找，无权限判定。
- **应用侧准入**：`apps/ys-agent/src/toolset.rs` 的 `build_tools_filtered(allow)`（按名 retain，角色 `tools` frontmatter，`roles.rs:113`）；内置角色 `plan` 恒 `sandbox = "ro"`（`roles.rs:40,96`）；`apps/weixin-channel` 的 `--allow-list` 白名单（**默认不开**）、`--allow-shell`（默认关）。
- **配置**：`~/.yushan/config.toml` 的 `sandbox`（`rw`/`ro`/`off`）与 `sandbox_credential_paths`（`apps/ys-agent/src/config.rs:78-83,541-560`）；CLI `--no-sandbox`。

### 核心抽象

| 抽象 | 位置 | 角色 |
|---|---|---|
| `SandboxPolicy` | `adapters/tools-basic/src/launch.rs` | 档位（策略的一维投影） |
| `SandboxConfig` | `crates/ys-seabox/src/config.rs` | 机制层的策略载体（平台规则） |
| `ExitReason` / `classify_output` | `crates/ys-seabox/src/lib.rs` | 拒绝归因（机制 → 模型可读） |
| `ApprovalHandler` | `crates/ys-tool/src/approval.rs` | 调用前决策（部分策略） |
| `allow: Option<&[String]>` | `apps/ys-agent/src/toolset.rs:115` | 工具可见性（策略） |
| `--allow-list` / `--allow-shell` | `apps/weixin-channel` | 通道侧准入（策略） |

**当前「策略」分散在 5 处**：`config.toml` 的 `sandbox` / `sandbox_credential_paths`、角色 frontmatter 的 `tools` 与 `sandbox="ro"`、`weixin-channel` 的 `--allow-list`/`--allow-shell`、`ApprovalHandler` 的具体实现、CLI `--no-sandbox`。**机制**分散在 3 处：seabox（内核）、`ApprovalHandler` 调用点（loop）、`toolset` 的 allow 过滤（装配）。

### 关键数据流

- 命令路径：`config`/flag → `Exec::detect_with_credentials` → `build_config` → seabox spawn → 内核拒绝 → `classify_output` → `sandbox denied:`。
- 工具调用路径：模型 tool_call → `approve_or_skip_repeated`（重复检测 + 审批）→ `invoke_tool`（`basic.rs:1010`）→ `registry.get` → `Tool::call`。
- 工具可见性路径：`role.tools` → `build_tools_filtered(allow)` → `ToolRegistry` / `ModelRequest.tools`。
- 通道准入路径：`weixin-channel` 白名单 → 文本 → `ys-agent --json`。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| `crates/ys-seabox` | OS 强制点 | 0.1.0（path） | 独立发布，公开面变更须记 CHANGELOG |
| `landlock` / `libc` | 沙箱内部 | 0.4 / 0.2 | — |

## 约束

- **技术**：
  - 依赖方向单向；`ys-core` / `ys-event` / `ys-protocol` 零 tokio；**不得跨动态库边界传 trait object / Tokio 类型 / 跨库所有权对象**（`AGENTS.md`）。现有 `ApprovalHandler` 的 `dyn` 只在静态 crate 边界内用，符合约束。
  - `--no-default-features` / 关闭 `sandbox` feature 时 `ys-seabox` 不进依赖图、`Exec` 是零字段 ZST、`fp_tools` / `fp_parent` 两锚不动（`docs/design-final/sandbox.md`）。
  - `ToolRegistry` 保持只按名查找（不把权限塞进 registry）。
  - 机制侧已有两份可复用实现，**不新增抽象层 / 不引入策略 DSL** 是当前基线（ADR-0080 决策 2 同理）。
  - `ys-seabox` 的 Linux 无规则 = 不施加限制（不是 fail-closed）；macOS 恒施加；平台配置面互斥。
- **性能**：`Sandbox` 每 workspace 构造一次复用；策略解析须是装配期一次性（不是每命令读配置）；审批/权限判定在工具调用前，串行，不引入额外阻塞线程。
- **演进**：
  - `AGENTS.md` / `docs/design.md` 定位已更新为「安全能力作为可选组件内置、按场景组合」；历史 `docs/arch/*`、`docs/adr/*` 的「不做安全」表述不动，由 [ADR-0096](../adr/0096-security-as-optional-component.md) 接续。
  - `docs/design.md` §12 测试矩阵与 `scripts/par-test.sh` 的 `--no-default-features` 通道必须继续成立。
  - `ys-seabox` 独立发布，公开面变更要单独评估并记 CHANGELOG。
- **组织**：单人维护的轻量 runtime；企业协作安全要**按机制/策略分层小步落**，避免一次性引入 Windows AppContainer / 出口代理 / 快照 / 多租户等大工程；默认档位保持本地个人使用体验不变。

## 机制与策略的分离（本轮核心）

### 判断

- **机制（enforcement point，必须不可绕过、在工具/内核侧）**：
  1. OS 沙箱 — `ys-seabox` 内核规则（现有）。
  2. 工具调用前的审批/拒绝门 — `ApprovalHandler`（现有，调用点在 `basic.rs:979`）。
  3. 工具可见性收窄 — `toolset` 的 `allow` retain（现有）。
  4. 通道准入（谁能把消息送进 agent）— 现有仅 weixin-channel 侧。
- **策略（决定「对谁、对什么、到什么程度」）**：当前以 5 处分散形态表达（`config.toml` 键、角色 frontmatter、CLI flag、通道 flag、`ApprovalHandler` 具体实现）。**没有一个统一的「策略来源」**：同一个企业协作诉求要改 3–5 处。

### 关键张力（需设计阶段定夺）

- **策略粒度**：策略按「场景档位」（本地个人 / 企业协作）表达，还是按「通道来源 / 角色 / 工具」等维度表达？
- **策略承载文件**：继续放在 `~/.yushan/config.toml`（已有 `sandbox` / `sandbox_credential_paths` 先例），还是新增 `policy.toml` / 角色 frontmatter 扩展？
- **策略到机制的映射**：谁把策略翻译成 seabox 的 `SandboxConfig`、`ApprovalHandler` 的实现、`allow` 列表？装配期一处翻译还是各自翻译？
- **策略能不能被绕过**：`--no-sandbox`（CLI 最高优先）与策略的关系 —— 企业档下是否允许 CLI 关掉机制？
- **未覆盖的机制缺口**：`ApprovalHandler` 只有 `(tool_name, args)`，**拿不到消息来源 / 通道 / 回合上下文**；weixin-channel 白名单在通道侧、不在同一步；内置文件工具 `write` / `edit` / `read` 走进程内，不进 seabox，且无路径越界校验（`write.rs:44`、`read.rs:84`、`edit.rs:919`）；`ocr` 固定 `Exec::unsandboxed()`（`ocr/mod.rs:264`）；Linux 无凭据拒绝、无资源上限；能力探测失败是降级直通而非 fail-closed。逐项见 `docs/arch/clawteam-requirement-fit/context.md`，已归入 `docs/TODO.md`。

## 需求范围

### 范围内

- 企业协作场景的安全需求梳理（威胁模型：同事/外部请求者经 IM 驱动你的 Agent）。
- **机制与策略分离**的现状盘点、张力与候选承载形状。
- 明确本轮做什么、不做什么。

### 范围外（明确不做的）

- 本轮不写代码、不改配置键、不改 `ys-seabox` 公开面。
- 不做多租户 / 云端 / 分布式；不做 Windows AppContainer、按域名控网出口代理、Fail-Closed 自检、改前快照（作为后续独立设计）。
- 不把安全判定塞进 `ToolRegistry`；不新建通用 Hook 系统（[ADR-0014](../adr/0014-follow-up-without-hook-system.md)）。

### 关键场景

- **场景 1（同事 IM 请求）**：同事经微信/IM 发来请求，Agent 跑在你的办公机上；威胁是「借 AI 读桌面/聊天记录/凭据、扫内网、调本机服务」。期望：通道侧只放行白名单来源；工具可见性按来源收窄；命令跑在严格沙箱；越界被内核拒绝并归因回喂。
- **场景 2（本地个人使用）**：默认行为不变 —— `sandbox = rw`、`AutoApprove`、白名单默认不开。
- **场景 3（只读角色）**：`plan` 角色 `sandbox = ro` 先行例；企业档复用同一机制（角色/来源 → 档位）。
- **场景 4（策略被 CLI 覆盖）**：`--no-sandbox` 与策略冲突时的行为需定。
- **异常/边界**：策略文件缺失/非法值的回落（`config.toml` 现有先例：丢弃 + 记一行日志 + 回落默认）；策略解析失败不得静默放宽；沙箱能力不可用时的降级语义（现有：hint + 直通）。

### 质量目标

- 机制（seabox / 审批门 / allow / 通道准入）保持不可绕过，策略可关、机制可关（feature 轴）且关时逐字节不变。
- 策略只有一个权威来源，装配期一次性翻译成各机制参数，不在运行期反复读配置。
- 新增策略判定对每次工具调用的开销可忽略（串行本地判断，无 I/O）。

## 未澄清问题

- [ ] **策略承载形状**：继续扩 `~/.yushan/config.toml`（如新增企业档键），还是引入独立策略文件 / 角色 frontmatter 扩展？**待用户确认**
- [ ] **策略粒度**：按「场景档位」表达（个人 / 企业），还是按「请求来源（通道/用户）/ 角色 / 工具」维度表达，或两者组合？**待用户确认**
- [ ] **CLI 覆盖优先级**：企业档下 `--no-sandbox` 是否仍最高优先？**待用户确认**
- [ ] **本轮范围**：只要这份探索与设计输入（下一步 `arch-design`），还是同时要落地某最小切片（如「严格档位」配置项或统一策略来源）？**待用户确认**
- [ ] **`ApprovalHandler` 拿不到来源上下文**：是否要把来源/通道信息传进审批门（改 `ys-tool` 签名），还是由通道侧先过滤、审批门只看 `(tool_name, args)`？**待用户确认**
- [ ] **机制覆盖顺序**：先做策略统一来源，还是先补机制缺口（来源感知的审批门 / 通道与代理同一步 / 内置文件工具限制）？**待用户确认**

## 后续建议

- 用 `arch-design` 在「机制 vs 策略」两条轴上出候选方案：策略文件承载形状 × 策略到机制的翻译落点 × 来源感知是否进 `ApprovalHandler`。
- 若要验证某条假设（如「来源信息能否不破坏现有 `ToolContext`/`ApprovalHandler` 签名地传下去」），先用 `prototype`。
- 参考：`docs/arch/sandbox-scenario-positioning/context.md`（场景区分）、`docs/design-final/sandbox.md`（as-built）、`docs/adr/0096-security-as-optional-component.md`、`docs/adr/0080-seabox-feature-isolation.md`、`docs/extension-points.md`、`docs/CONTEXT.md`、`docs/design-final/config-toml.md`。
- 机制侧已有缺口（Linux 凭据、资源上限、fail-closed）已归入 `docs/TODO.md`「沙箱与 OS 层隔离的缺口」；
  文件工具路径闸与 `ocr` 后来已由 ADR-0102 收进 `__fsop` 子进程（不再欠账）。
