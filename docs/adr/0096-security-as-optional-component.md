# 0096 — 解除「不做安全」定位：安全能力作为可选组件内置

## Status

accepted（2026-12-26；上下文见 [`arch/security-positioning-change/context.md`](../arch/security-positioning-change/context.md)）

## 背景

YuShan 原定位见 `AGENTS.md`、`docs/design.md`、`README.md`：项目只做模型调用、消息状态、工具调用循环与事件流，沙箱 / 隔离 / 权限 / 审批 / 多租户全部外置给上层项目。

这条定位与代码现状已经脱节：

- `crates/ys-seabox` 已 vendored 并作为默认 feature 接入 `ys-tools-basic` 的外起命令（`bash` / `bash_bg` / `grep` / `find`），见 [ADR-0080](0080-seabox-feature-isolation.md) 与 `docs/design-final/sandbox.md`；它已支持 `MacReadMode::Only`、`NetAccess::{Deny, Loopback, Ports}`、凭据清单替换等收窄能力。
- `crates/ys-tool/src/approval.rs` 已定义 `ApprovalHandler` / `ApprovalChain` / `AutoApprove`，`ys-runtime/src/builder.rs:55` 与 `ys-loop/src/basic.rs:984` 已消费它。

同时，在对比本地个人使用与企业协作（ClawTeam 类「同事请求沙箱」）场景时，原定位把两类威胁模型混为一谈：个人场景要低摩擦、工具链可用；企业协作场景要默认拒读、控网、Fail-Closed、改前快照。把安全整体外置，既无法解释已内置的能力，也无法承载后续按场景组合的安全策略（见 `docs/arch/sandbox-scenario-positioning/context.md`）。

## 决策

1. **解除「不做安全」定位**：安全能力是 YuShan 的一等可选组件，不再整体外置。当前权威定位见 `AGENTS.md`、`docs/design.md`、`README.md`：项目负责模型调用 / 消息 / 循环 / 事件流 + 可选安全组件（OS 级沙箱、审批、权限门）；多租户安全与业务级隔离仍由上层项目负责。
2. **保留「最小核心 / 静态组合优先」**：安全组件继续走 Cargo crate + feature 组合，`--no-default-features` 下 `ys-seabox` 不进依赖图、`Exec` 为 ZST；默认档位面向本地个人使用，企业协作档由组合更严格策略实现，不另起一套抽象。
3. **已有抓手沿用，不新增抽象**：`ys-seabox` 与 `ys-tool::ApprovalHandler` 是安全组合的落点；`ToolRegistry` 仍只按名查找工具，权限判定由组合层在调用前执行。`ApprovalHandler` 的 `dyn` trait object 仅在静态编译的 crate 边界内使用，不跨动态库边界（符合既有硬约束）。
4. **本 ADR 只改定位，不落地新安全能力**：Windows 后端、出口代理按域名控网、Fail-Closed、改前快照、内置文件工具隔离、严格档位配置项等差距另行立项设计，不在本次交付。
5. **历史文档不动**：历史 `docs/adr/*` 与 `docs/arch/*` 中的「不做安全」表述是当时决策的记录，保持原样；自本 ADR 起，定位以新权威文档为准，不再引用旧表述作为当前约束。

## Considered Options

- **A · 维持安全外置**：否决 —— 与已内置的 `ys-seabox` / `ApprovalHandler` 矛盾，且无法承载按场景组合的安全策略。
- **B · 解除定位，安全能力作为可选组件内置（采纳）**：保留最小核心与静态组合，默认个人档、严格档按场景组合；不承诺一次性补齐企业交付能力。
- **C · 直接转型为企业安全产品**：否决 —— 单人维护的轻量 runtime，一次性引入 Windows AppContainer / 出口代理 / 快照 / 多租户会压垮核心目标，需逐项设计。

## Consequences

- `AGENTS.md` / `docs/design.md` / `README.md` 的定位段已同步更新；`docs/arch/sandbox-scenario-positioning/context.md` 的边界与组织描述同步对齐。
- 后续新增安全相关设计不再受「不做安全」挡回，但仍须满足依赖方向单向、零 tokio 核心 crate、不跨动态库边界传 trait object、feature 关闭态逐字节不变等既有硬约束，并对应 `docs/design.md` §12 测试矩阵。
- 历史文档与当前定位存在措辞差异；读者以 `AGENTS.md` 与本 ADR 为准。
- 参考图解 HTML 本次不动；其「不同场景不同取舍」的改进方向仍见 `docs/arch/sandbox-scenario-positioning/context.md`。

## 相关

- 上下文：[`arch/security-positioning-change/context.md`](../arch/security-positioning-change/context.md)
- 场景区分：[`arch/sandbox-scenario-positioning/context.md`](../arch/sandbox-scenario-positioning/context.md)
- 既有沙箱决策：[ADR-0080](0080-seabox-feature-isolation.md)
- As-built：[`design-final/sandbox.md`](../design-final/sandbox.md)
