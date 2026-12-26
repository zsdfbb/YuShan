# 解除「不做安全」定位 — 架构上下文

## 概述

把 YuShan 从「只做模型/消息/工具循环/事件流、安全全外置」的定位，调整为「组件化 Agent Runtime + 内置可选安全能力（沙箱 / 权限 / 审批 / 隔离），可按场景组合本地个人档与企业协作档」。本文只做定位澄清与现状盘点，不落地代码改动。

## 现有架构

### 模块边界

- **定位声明（要改的权威处）**：
  - `AGENTS.md:3`：项目只负责模型调用、消息状态、工具调用循环和事件流；沙箱、隔离、权限、审批和多租户安全由其他项目独立解决。
  - `AGENTS.md:93` 硬约束「不做安全」：`ToolRegistry` 只按名称查找工具。
  - `docs/design.md:5,21-26,50-52`：「安全策略外置」原则与「Runtime 负责 / 外部项目负责」分工表。
  - `README.md:18`：审批、权限、多租户安全由上层负责；OS 级命令沙箱内置在 `crates/ys-seabox`。
- **已有安全抓手（代码现状）**：
  - `crates/ys-seabox`：独立可发布 crate，Linux Landlock + seccomp + namespaces / macOS Seatbelt；已有 `MacReadMode::Only`、`NetAccess::{Deny, Loopback, Ports, All}`、`credential_paths` 整份替换、`--mac-no-git-write` 等收窄能力。
  - `adapters/tools-basic/src/launch.rs`：`Exec` 集中构造 `SandboxPolicy::{WorkspaceRw, WorkspaceRo, off}`，经 `sandbox` feature（默认开）挂到 `bash` / `bash_bg` / `grep` / `find`；`classify_output` 归因回喂模型。
  - `crates/ys-tool/src/approval.rs`：`ApprovalHandler` / `ApprovalChain` / `AutoApprove` / `ApprovalDecision`；`ys-runtime/src/builder.rs:55` 的 `AgentBuilder::approval()`；`ys-loop/src/basic.rs:984` 消费它。**审批抽象实际已存在**，与「不定义审批抽象」的旧定位已经矛盾。
  - `crates/ys-tool/src/lib.rs`：`ToolContext::boundary`（取消句柄）。
  - `ToolRegistry` 目前只按名称查找，无权限判定（`docs/design.md:168`）。
- **应用侧**：`apps/ys-agent` 用 `config.toml` 的 `sandbox` 键（`rw`/`ro`/`off`）与 `--no-sandbox` 选档；`apps/ys-weixin-channel` 在通道侧做默认全拒白名单（`docs/arch/weixin-channel/adr-weixin-channel.md` D6）。

### 核心抽象

| 抽象 | 位置 | 现状 |
|---|---|---|
| `ApprovalHandler` | `crates/ys-tool/src/approval.rs:14` | 已实现，默认 `AutoApprove`，可链式组合 |
| `SandboxPolicy` | `adapters/tools-basic/src/launch.rs` | 一维三档 `WorkspaceRw` / `WorkspaceRo` / `off` |
| `SandboxConfig` / `MacOsConfig` | `crates/ys-seabox/src/{lib.rs, macos/config.rs}` | 平台策略面已支持白名单读、端口/禁网、凭据清单替换 |
| `ToolRegistry` | `crates/ys-tool` | 仅按名查找，无能力/权限门 |

### 关键数据流

`config.toml` / `--no-sandbox` → `Exec::detect_with_credentials` → `build_config` → 外起命令 → 内核拒绝时 `classify_output` → `sandbox denied: …`；审批路径 `AgentBuilder::approval` → `BasicLoop` 调 `ApprovalHandler` → 决定放/拒工具调用。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| `crates/ys-seabox` | OS 沙箱 | 0.1.0（path） | 独立 crate；`default-features = false` 引入 |
| `libc` / `landlock` | 沙箱内部 | 0.2 / 0.4 | ys-seabox 自带 |

## 约束

- **技术**：
  - 硬约束中「依赖方向单向」「`ys-core`/`ys-event`/`ys-protocol` 零 tokio」「`ys-tui-coding` 不依赖 `ys-runtime`」「不跨动态库边界传递 Rust trait object、Tokio 类型或跨库所有权对象」「取消即消息」「信道契约」继续有效，不因解除「不做安全」而放宽。
  - **`ApprovalHandler` 是 `dyn` trait object**，但只在静态编译的 crate 边界内使用（`ys-tool` → `ys-runtime` → `ys-loop`），不跨动态库边界，符合现有硬约束。
  - 当前默认档位仍是「工作区可写 + 读全盘 + 网络放通 + 无快照 + 能力缺失降级」，与本地个人场景匹配；企业场景需要的整盘默认拒读、按域名控网、Fail-Closed、改前快照、Windows 后端、内置工具隔离尚不存在。
  - `ys-seabox` 是独立可发布 crate，任何公开面变更需记入其 CHANGELOG。
- **性能**：`Sandbox` 每 workspace 构造一次复用；新增权限门 / 审批检查的开销需可忽略；出口代理、快照等企业能力若引入会有独立 I/O 成本，须单独评估。
- **演进**：
  - 解除定位**不等于**立刻把 YuShan 改造成企业安全产品；定位改为「安全能力是 Runtime 的一等可选组件，按场景组合」，保留最小核心与静态组合优先。
  - 历史文档中大量「不做安全」表述是当时决策的依据，不应批量静默改写历史 ADR / `docs/arch/*` 的设计上下文；应更新**当前时点权威文档**（`AGENTS.md`、`docs/design.md`、`README.md`、`docs/arch/sandbox-scenario-positioning/context.md`），历史文档保留原样并在新 ADR 中说明定位变更。
  - `docs/design.md` §12 测试矩阵与 `scripts/par-test.sh` 的 `--no-default-features` 验证须继续守住「安全能力可关、关时逐字节不变」。
- **组织**：单人维护的轻量 runtime；安全能力按场景分层交付，避免一次性引入 Windows AppContainer / 出口代理 / 快照 / 多租户等大工程。

## 需求范围

### 范围内（本次定位变更）

- 修订 `AGENTS.md` 的定位段与「不做安全」硬约束，改为「内置可选安全能力，按场景组合」。
- 修订 `docs/design.md` 的定位段、分工表与「安全策略外置」原则。
- 修订 `README.md:18` 的定位措辞。
- 新增 ADR 记录定位变更的 why 与边界（哪些硬约束不变、历史文档如何处理）。
- 更新 `docs/arch/sandbox-scenario-positioning/context.md` 中的「边界/组织」两条，与新的定位一致。

### 范围外（明确不做的）

- 本次不改任何 Rust 代码，不新增配置键、不新增 Windows 后端、出口代理、Fail-Closed、改前快照、内置文件工具隔离。
- 不批量重写历史 `docs/arch/*/context.md` / `design.md` / `docs/adr/*` 中的旧「不做安全」表述（它们是历史决策记录）。
- 不修改仓库外的参考 HTML。

### 关键场景

- **场景 1（本地个人）**：`sandbox = rw`（默认）+ `AutoApprove`；低摩擦、工具链可用；威胁是误改宿主机与凭据泄露。
- **场景 2（企业协作）**：未来通过组合 `sandbox = strict`（`MacReadMode::Only` + `NetAccess::Deny` + 严格凭据清单）+ 审批处理器 + 通道侧准入，覆盖「不可信请求者借 AI 偷隐私」；具体能力缺口另立 ADR / 设计推进。
- **场景 3（最小 core 构建）**：`--no-default-features` 关闭 `sandbox` feature，`Exec` 为 ZST，安全组件不进依赖图，保证组件化定位不被破坏。

## 未澄清问题

- [x] 定位措辞是否保留「最小核心 / 静态组合优先」作为并列原则，还是把「安全能力内置」提升为与「最小核心」同级的项目定位？**已确认：保留**。
- [x] 是否需要在本轮同步落地一个「严格档位」配置项（如 `sandbox = "strict"`），还是只先改定位文档、能力演进另起设计？**已确认：先改文**。
- [x] 历史 ADR / `docs/arch/*` 中的旧「不做安全」表述：保持原样（新 ADR 声明覆盖），还是批量加一行「已被 ADR-XXXX 取代」的指针？**已确认：历史不变，新 ADR 开始做安全**（[ADR-0096](../adr/0096-security-as-optional-component.md)）。
- [x] 参考 HTML 是否要按新定位同步改写？**已确认：html 不动**。

## 落地结果

已按确认执行：`AGENTS.md`、`docs/design.md`、`README.md` 定位更新，新增 [ADR-0096](../adr/0096-security-as-optional-component.md)，历史文档与参考 HTML 不动；后又补明 OS 层职责（「OS 层强制点由本仓负责」）—— 内核沙箱与工具调用前的审批门归本仓，策略来源与多租户仍归上层。本批文件已从 worktree 合入 master，ADR 原编号 0095 与 `0095-search-engine-cost-selection` 撞号，故改为 0096；沙箱能力缺口记入 `docs/TODO.md`「沙箱与 OS 层隔离的缺口」。
