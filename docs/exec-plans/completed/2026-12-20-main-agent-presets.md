# 执行计划 — main-agent-presets（内置 `plan` 主 agent + TUI 恒显示主 agent）

- 设计：[`docs/arch/main-agent-presets/design.md`](../arch/main-agent-presets/design.md)（v2）
- 设计计划：[`docs/design-plans/2026-12-20-main-agent-presets.md`](../design-plans/2026-12-20-main-agent-presets.md)
- 审核：[`docs/arch/main-agent-presets/review.md`](../arch/main-agent-presets/review.md)
- 决策：[ADR-0085](../adr/0085-builtin-plan-agent.md)
- 编排方案：`full`

> **本文件是调度图。** 单元 = 一个可独立验证的不变量 / 契约，不是「一个目录」。

## 接口冻结

```rust
// apps/ys-agent/src/roles.rs
pub fn builtin(name: &str) -> Option<RoleDef>;
pub fn is_readonly_builtin(name: &str) -> bool;
pub fn find_main(defs: &[RoleDef], name: &str) -> Result<RoleDef, String>;
pub fn agent_order(defs: &[RoleDef]) -> Vec<String>;
// 既有 scan / find / available 语义不变（只认磁盘）

// adapters/tools-basic/src/launch.rs
impl Exec { pub fn has_sandbox(&self) -> bool; }  // feature 关闭恒 false
```

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|---|---|---|---|---|---|
| U1 | `build_role(plan)` 父表无 `write`/`edit`/`remember`/`subagent_*`、有 `todo`(+`bash_bg`)；`Exec` 为 `ro`；`general` 路径逐字节不变；无沙箱时三处 fail-closed 且状态不变 | `apps/ys-agent/src/roles.rs`, `apps/ys-agent/src/assembly.rs`, `apps/ys-agent/src/app_loop.rs`, `apps/ys-agent/src/main.rs`, `apps/ys-agent/src/view.rs`, `adapters/tools-basic/src/launch.rs` | — | M | shallow |
| U2 | 状态行与 `/status` 恒显示当前主 agent（`general` 也显示）；窄屏剥序仍先掉 `model` | `crates/ys-tui-coding/src/draw.rs`, `crates/ys-tui-coding/src/commands.rs` | — | S | shallow |
| U3 | `docs/design-final/custom-agents.md` 的 N9 与工具面描述与新行为一致 | `docs/design-final/custom-agents.md` | U1, U2 | S | shallow |

## 单元图

| id | 名称 | weight | review | files | deps |
|---|---|---|---|---|---|
| U1 | 内置 `plan` 角色：定义表 + 双面解析 + ro 沙箱 + 追加段过滤 + fail-closed | M | shallow | `apps/ys-agent/src/roles.rs`, `apps/ys-agent/src/assembly.rs`, `apps/ys-agent/src/app_loop.rs`, `apps/ys-agent/src/main.rs`, `apps/ys-agent/src/view.rs`, `adapters/tools-basic/src/launch.rs` | — |
| U2 | TUI 恒显示当前主 agent（`general` 也显示） | S | shallow | `crates/ys-tui-coding/src/draw.rs`, `crates/ys-tui-coding/src/commands.rs` | — |
| U3 | 文档收尾（as-built 同步） | S | shallow | `docs/design-final/custom-agents.md` | U1, U2 |

## U1 — 内置 `plan` 角色（一句话不变量）

**不变量**：`build_role(plan)` 的父表 = 基础 9 元（无 `write`/`edit`）+ `todo`（+ interactive 的 `bash_bg`），**不含** `remember` 与三个 `subagent_*`；`Exec` 是 `ro` 且 `has_sandbox()` 为真（有 feature 时）；`general` 路径逐字节不变；拿不到沙箱时三处入口 fail-closed 且状态一字不改。

**files**：`apps/ys-agent/src/roles.rs`, `apps/ys-agent/src/assembly.rs`, `apps/ys-agent/src/app_loop.rs`, `apps/ys-agent/src/main.rs`, `apps/ys-agent/src/view.rs`, `adapters/tools-basic/src/launch.rs`

**要点**：
1. `roles.rs`：加 `BUILTIN_ROLES` 常量表（含 `plan`：tools 9 元、sandbox `"ro"`、prompt 正文）、`builtin()`、`is_readonly_builtin()`、`find_main()`、`agent_order()`；`load_role` 拒内置同名 + 诊断；`available` 不变。
2. `launch.rs`：`Exec::has_sandbox()`（feature 关闭恒 `false`）。
3. `assembly.rs`：`build_role` 对只读内置角色把 `sandbox_override` 传 `"ro"`，但 `sandbox_override == Some("off") || sandbox_config == Some("off")` 时不钉；`append_parent_tools` 按角色减 `remember` / `subagent_async` / `subagent_list` / `subagent_send`。
4. `app_loop.rs`：`apply_agent_switch` / `apply_resumed_workspace` 取角色改 `find_main`，并在 `build_role` 后检查 `is_readonly_builtin && !built.exec.has_sandbox()` → fail-closed。
5. `main.rs`：`resolve_start_role` 三处 `find` → `find_main`；`assemble_startup` 后同判据 → `Err`。
6. `view.rs`：`agent_view` 的 `order` 改 `agent_order`。

**验证命令**：`./scripts/cargo-build.sh -p ys-agent`（或 `./scripts/cargo-build.sh check -p ys-agent`）+ `cargo test -p ys-agent roles assembly app_loop`（用 `./scripts/par-test.sh` 最终跑全量）

## U2 — TUI 恒显示主 agent

**不变量**：`status_text`（状态行）在 `agent.current == None` 时也输出 `agent general`；`/status` 恒有 `agent` 行；有角色时输出 `agent <name>`；窄屏剥段仍先掉 `model`。

**files**：`crates/ys-tui-coding/src/draw.rs`, `crates/ys-tui-coding/src/commands.rs`

**要点**：
1. `draw.rs:952`：`if let Some(agent)` → 恒 `segs.push(format!("agent {}", agent_or_general))`。
2. `commands.rs:940`：`agent_line` 恒 `Some(format!("agent      {name_or_general}"))`。
3. 改 5 条精确宽度断言期望串 + 反转 `agent_segment_absent_for_general` / `status_text_shows_agent_only_when_not_general`。

**验证命令**：`cargo test -p ys-tui-coding`

## U3 — 文档收尾

**不变量**：`docs/design-final/custom-agents.md` 的 N9 与工具面描述与新行为一致。

**files**：`docs/design-final/custom-agents.md`

**验证命令**：人工核对（`grep -n 'N9\|agent general' docs/design-final/custom-agents.md`）

## DAG 自检

- 文件集互不相交：U1 ⊂ `apps/ys-agent/**` + `adapters/**`；U2 ⊂ `crates/ys-tui-coding/**`；U3 ⊂ `docs/**`。
- deps：U3 依赖 U1、U2；U1 与 U2 独立。
- 无 <15min 单元（U1 M、U2 S、U3 S）。
