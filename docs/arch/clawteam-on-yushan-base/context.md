# ClawTeam 以 YuShan 为底座 — 架构上下文

## 概述

ClawTeam 当前跑在 Claude Code 上；若未来改为以 YuShan 为底座，问题从「补齐 ClawTeam 的 7 项能力」变成「YuShan 要成为可承载企业策略的底座」。本文只做探索与澄清，不设计、不改代码。

## 现有架构

### 模块边界

- **可复用底座**：`ys-core` / `ys-tool`（`Tool` + `ToolRegistry` + `ApprovalHandler`）/ `ys-session` / `ys-event` / `ys-loop`（`BasicLoop`）/ `ys-runtime`（`AgentBuilder`）/ `ys-protocol`（`BoundarySource`）/ `ys-component` / `ys-wiring` / `ys-plugin`（最小 cordis 内核：服务容器 + 生命周期 + 类型化事件）。
- **适配器**：`model-openai-compatible`、`tools-basic`（含 seabox 接入）、`tools-todo`、`tools-memory`、`tools-web`。
- **应用壳**：`apps/ys-agent`（TUI / `-p` / `--json`）、`apps/weixin-channel`（微信 iLink 通道）。
- **ClawTeam 侧要自带**：策略（谁能做什么）、来源/租户身份、Windows 后端、出口代理、快照、审计上报。

### 核心抽象（作为底座的接入面）

| 抽象 | 位置 | 对上层意味着 |
|---|---|---|
| `AgentBuilder` | `crates/ys-runtime/src/builder.rs` | 静态组合入口：`tool` / `tools` / `limits` / `working_dir` / `approval` / `summarizer` / `agent_loop` |
| `AgentPorts` | `crates/ys-runtime/src/agent.rs:14` | 每次 `run_turn` 传 `model` / `session` / `events` / `boundary` / `subagent` |
| `AgentInput` | `crates/ys-loop/src/input.rs:4` | **只有 `message`**，无来源/通道/租户身份 |
| `ApprovalHandler` | `crates/ys-tool/src/approval.rs:14` | 只拿 `(tool_name, &Value)`，**无来源/回合上下文** |
| `ToolContext` | `crates/ys-tool/src/context.rs` | `boundary` / `cwd` / `workspace_root` / `summarizer` / `subagent` / `tool_budget`，**无来源** |
| `Exec` / `SandboxPolicy` | `adapters/tools-basic/src/launch.rs` | 每 workspace 一份沙箱，档位三选一 |
| `ToolRegistry` | `crates/ys-tool/src/registry.rs` | 只按名查找；装配期一次建表 |
| `ys-plugin` | `crates/ys-plugin/src` | 运行时扩展（服务/事件），**不承担安全边界**（`docs/design.md:349`） |

**接入面缺口（作为底座时最先撞到的）**
1. **无来源/身份**：`AgentInput` 只有 `message`，`ApprovalHandler` 与 `ToolContext` 都拿不到「这次请求是谁发的」⇒ 上层无法按来源做策略（同一个人 vs 同事 vs 外部）。
2. **策略是静态装配**：`ToolRegistry` 与 `Exec` 在装配期定型，`AgentBuilder` 一次构建一套；同一进程内不同来源要不同策略（白名单 / 沙箱档 / 工具表）目前要建多个 `Agent`，或上层自己分发。
3. **无租户维度**：`ys-session` 的会话标识、`ys-protocol` 的 `Source` 是事件来源（`"agent"` 字符串，`envelope.rs:8`），不是租户/请求者身份。

### 关键数据流

`AgentBuilder`（装配期，一次）→ `Agent::run_turn(input, ports)` → `ys-loop::BasicLoop` → `approval` 判定 → `registry.get(name)` → `Tool::call(ctx)` → `Exec`（subprocess 走 seabox）→ `EventSink`（`Envelope{source, turn, event}`）。

来源信息若要进策略，只能在 `AgentInput` / `AgentPorts` / `ToolContext` / `ApprovalHandler` 四处之一或全部增加携带；都需要改 `ys-core`/`ys-loop`/`ys-tool` 公开面。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| `crates/ys-seabox` | OS 沙箱 | 0.1.0（path） | 独立发布；仅 Linux/macOS |
| 无 MCP adapter | Claude Code 的 MCP 生态 | — | `adapters/` 下无 MCP 实现 |
| 无 Hook 系统 | Claude Code 的 hooks | — | 有意推迟（ADR-0014）；`ys-plugin` 事件不承担安全边界 |

## 约束

- **技术**：
  - **Windows 全线缺位**：`target_os = "windows"` 在 `crates` / `apps` / `adapters` 中**零命中**；`cfg(unix)` 出现在 36 个文件。Claude Code 跑在 Windows 办公机上，作为底座这是头号缺口。
  - **无 MCP adapter**：Claude Code 的工具生态大量来自 MCP；YuShan 目前只有内置 11 个工具 + plugin 机制，无 MCP client。
  - **无 Hook / 无权限模式**：Claude Code 的 hooks（PreToolUse / PostToolUse 等）与 permission modes 在 YuShan 无对应物；`ApprovalHandler` 只覆盖「工具调用前要不要问」。
  - **扩展点落点已定**：Event 只观察、Hook 有意推迟、Component 提供能力、Loop 决定推进（`docs/extension-points.md`）；`ys-plugin` 明确不承担安全边界。
  - **硬约束不变**：依赖方向单向、零 tokio 核心 crate、不跨动态库边界传 trait object、`--no-default-features` 逐字节不变。
  - 定位已放宽（ADR-0096）：安全能力是可选组件，可按场景组合；但仍不做多租户 / 业务级隔离。
- **性能**：作为底座，每回合多来源分派不得引入每轮建 `Agent` 的代价；`Sandbox` 构造成本（macOS 一层 sandbox-exec）需按来源复用。
- **演进**：
  - `AgentBuilder` / `AgentInput` / `ApprovalHandler` / `ToolContext` 的公开面变更影响所有消费者（`ys-agent` 与未来 ClawTeam）；`ys-agent` 内部 830+ 用例是回归网。
  - `ys-seabox` 独立发版节奏；Windows 后端是新平台实现。
  - 历史文档的「不做安全」表述不动（ADR-0096 决策 5）。
- **组织**：单人维护。成为「企业底座」等于承诺企业级平台的长期兼容面（Windows、MCP、Hook、权限模式），与「轻量组件化 runtime」的定位需要重新权衡。

## 需求范围

### 范围内

- 厘清「ClawTeam 换底座」对 YuShan 的真实要求（比上一轮「逐项补能力」更基础）。
- 列出底座接入面的缺口与不可回避的定位权衡。

### 范围外

- 不做设计、不改代码、不新增公开面。
- 不承诺 MCP / Hook 的实现计划；Windows 另主线已承担，不在本范围。

### 关键场景

- **场景 A（同进程多来源）**：ClawTeam 在自己的进程里组装 YuShan，把微信/IM 的请求者身份带进来，按来源给不同沙箱档与工具表。
- **场景 B（一个进程一个来源）**：ClawTeam 为每个来源建一个 `Agent` / 子进程，来源身份由上层路由，底座只做单来源执行。
- **场景 C（人才复用现状）**：ClawTeam 直接把现有 Claude Code 体系里的资产搬过来？——**已确认不做**（不兼容 `.claude`）。

### 关键事实（决定可行性的三条）

1. ~~`.claude` 资产不兼容~~ → **已取消**（用户 2026-12-26 确认：**不需要**兼容 `.claude`；`.yushan/` 自有目录约定保留，ADR-0019 D2 不动）。
2. ~~**Windows 是硬缺口**~~ → **已另轨**（用户 2026-12-26 确认：Windows 适配已在另一条主线工作中，不归本项）。
3. **无 MCP**：`docs/goals.md:52-59,98-101` 已判定「优先级降级，第三遍再说」——`ToolPlugin`（`crates/ys-tool/src/plugin.rs:27`）已是接外部服务的装配缝；当前已接外部服务只有 1 个（巨潮）。**底座形态下仍可维持该结论**，除非 ClawTeam 明确要求复用 Claude Code 的 MCP 配置。
4. **底座接入面缺来源/身份**（唯一未关闭的实质缺口）：`AgentInput` 只有 `message`（`crates/ys-loop/src/input.rs:4`），`ApprovalHandler` 只拿 `(tool_name, args)`，`ToolContext` 无来源字段。

## 已澄清（2026-12-26）

- **Windows**：另一条主线在做 ⇒ 不在本需求范围。
- **`.claude` 兼容**：不需要 ⇒ 不再考虑目录兼容扫描（ADR-0019 D2 继续成立）。
- 结论收敛：ClawTeam 以 YuShan 为底的剩余问题只剩两条 —— **底座形态**（嵌入 `ys-runtime` 还是驱动 `ys-agent --json`）与**来源/身份如何进入策略判定**。

## 未澄清问题

- [ ] **底座形态**：ClawTeam 是「在自己的 Rust 程序里 `use ys-runtime` 静态组装」（场景 A），还是「直接跑 `ys-agent` 二进制并驱动 `--json`」（场景 B）？**待用户确认**
- [x] ~~**Claude Code 兼容诉求**~~ **已确认：不需要兼容 `.claude`**
- [x] ~~**Windows**~~ **已确认：另主线在做，不在本范围**
- [ ] **MCP**：`docs/goals.md` 已降级（`ToolPlugin` 当装配缝）—— ClawTeam 是否同意维持该结论（不提供 MCP client）？**待用户确认**
- [ ] **来源/身份传递**：按来源做策略时，走「一个来源一个 `Agent`」（不动公开面），还是要在 `AgentInput` / `ToolContext` / `ApprovalHandler` 增加来源字段（改公开面）？**待用户确认**
- [ ] **定位承诺**：YuShan 是「组件化 runtime + 可选安全组件」、由 ClawTeam 自担平台差异，还是要成为企业底座？**待用户确认**

## 后续建议

- 若方向是「ClawTeam 自带差异、YuShan 只暴露最小缝」，则先做**策略注入面**（来源字段 + 每来源策略）的设计，规模可控。
- 若方向是「YuShan 直接对标 Claude Code」，则 Windows + MCP + Hook 三项要先各自立项评估（都不是小工程）。
- 参考：`docs/arch/enterprise-collab-security/context.md`、`docs/arch/clawteam-requirement-fit/context.md`、`docs/adr/0096-security-as-optional-component.md`、`docs/extension-points.md`、`docs/design.md` §6。
