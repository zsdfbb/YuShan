# 设计计划 — main-agent-presets（内置 `plan` 主 agent + TUI 恒显示主 agent）

- 权威设计：[`docs/arch/main-agent-presets/design.md`](../arch/main-agent-presets/design.md)（v2，审核 R1–R7 已并入）
- 上下文：[`context.md`](../arch/main-agent-presets/context.md)
- 审核：[`review.md`](../arch/main-agent-presets/review.md)
- 决策：[ADR-0085](../adr/0085-builtin-plan-agent.md)
- 编排方案：`full`

## 1. 需求与范围

| 项 | 结论 |
|---|---|
| 内置角色 | 本轮只加 `plan`；`general` 仍是默认；`explore` 仍只作 subagent |
| `plan` 的只读 | 不改**工作区**文件：工具表去 `write`/`edit` + `Exec` 固定 `ro` + 父表减 `remember` / 三个 `subagent_*` |
| 拿不到沙箱 | fail-closed：`/agent plan` 一行原因 + 状态不变；`--agent plan` 启动退出 1；`/resume` 回 general |
| 入口 | 只用 `/agent plan`、`--agent plan`、Tab、`PickAgent`（不加 `/plan`） |
| 派发 | `plan` 不进 `<available_agents>`、不进 `available`（错误文案）；进 `agent_order`（UI 清单） |
| TUI | 状态行 + `/status` **恒显示**当前主 agent（`general` 也显示） |
| 不做 | 模式（ADR-0063 仍 proposed）、`/plan`、磁盘角色 `sandbox` 键、`RoleCatalog`、`plan` 可派发 |

## 2. 接口冻结

```rust
// apps/ys-agent/src/roles.rs
pub fn builtin(name: &str) -> Option<RoleDef>;      // 内置表查名；合成 path = "builtin:<name>"
pub fn is_readonly_builtin(name: &str) -> bool;      // 内置且 sandbox == "ro"
pub fn find_main(defs: &[RoleDef], name: &str) -> Result<RoleDef, String>; // 内置 → 磁盘；owned
pub fn agent_order(defs: &[RoleDef]) -> Vec<String>; // ["general", <内置+磁盘按名升序>]
// 既有 `scan` / `find` / `available` 语义不变（find/available 只认磁盘）

// adapters/tools-basic/src/launch.rs
impl Exec { pub fn has_sandbox(&self) -> bool; }      // feature 关闭恒 false
```

## 3. 单元图（3 个单元，文件集互不相交）

| id | 名称 | 文件集 | deps | 验证 |
|---|---|---|---|---|
| U1 | 内置角色表 + 双面解析 + 沙箱档位 + fail-closed | `apps/ys-agent/src/{roles,assembly,app_loop,main}.rs`、`adapters/tools-basic/src/launch.rs` | — | `cargo check -p ys-agent`；新增单测全绿；三锚不变 |
| U2 | TUI 恒显示主 agent | `crates/ys-tui-coding/src/{draw,commands}.rs` | — | `cargo test -p ys-tui-coding` 全绿（含改写的断言） |
| U3 | 文档收尾（design-final 同步） | `docs/design-final/custom-agents.md` | U1,U2 | 人工核对 N9 / 工具面描述一致 |

> U1 与 U2 可并行（文件集无交集）；U3 在两者之后。

## 4. 风险与自检

- **动手前必验**：`WorkspaceRo` 在 Linux 上真能挡住 `bash` 写工作区（U1 的第一条测试）。
- 三处字节锚不能漂：`fp_tools = 0xfcd519950bd8fa90`、`fp_parent = 0x3df9a5cad459c9cd`、提示主体 `0x2fd268573e284877`。
- 破坏既有断言的地方（要按设计改期望，不是改判据）：
  - `draw.rs` 5 条精确宽度断言 + `agent_segment_absent_for_general`
  - `commands.rs` `status_text_shows_agent_only_when_not_general`
  - `app_loop.rs:8969` `view.agent.order == vec!["general","reviewer"]` ⇒ 会多出 `plan`
- `plan` 不进 `available` ⇒ `find(roles,"plan")` 的错误文案不得出现 `plan`。

## 5. 测试合同（全部可自动化）

| # | 验收项 | 方法 |
|---|---|---|
| T1 | `general` 路径逐字节不变（表/提示/三锚） | 既有 `prefix_fingerprint_is_anchored_and_stable` + `main_system_prompt_body_is_byte_stable` + `build_role_none_is_byte_equal_to_build` |
| T2 | `plan` 父表：无 `write`/`edit`、无 `remember`、无 `subagent_*`；有 `todo`；interactive 有 `bash_bg`；子表前缀成立 | `assembly.rs` 新单测 |
| T3 | `plan` 的 `Exec` 是 `ro` 且 `has_sandbox()` 真；`sandbox="off"`/`--no-sandbox` 不被覆盖 | `assembly.rs` 新单测 |
| T4 | `find_main("plan")` 命中（`path=builtin:plan`）；`find(roles,"plan")` 是 `Err` 且错误文案不含 `plan`；`agent_order` 含 `plan`；`available` 不含 | `roles.rs` 新单测 |
| T5 | 磁盘同名 `plan` 被拒 + 诊断，不覆盖内置 | `roles.rs` 新单测 |
| T6 | fail-closed 三处（切换 / 启动 / resume）在无沙箱时行为正确且状态不变 | `app_loop.rs` / `main.rs` 新单测 |
| T7 | TUI：`/status` 与状态行恒显示 `agent general`；`Some("plan")` 显示 `agent plan`；窄屏剥序仍先掉 model | `ys-tui-coding` 改/新单测 |
| T8 | 主 agent 切换核心路径：切 `plan` 成功回显 `agent: plan`、`current_agent` 更新、`view.agent.order` 含 `plan` | `app_loop.rs` 新单测 |
| T9 | 变异验证（至少 2 条）：把 `plan` 的 `sandbox` 从 `"ro"` 改 `"rw"` ⇒ T3 红；把 `append_parent_tools` 过滤去掉 ⇒ T2 红 | 跑测试观测 |

## 6. 编排

- U1：orchestrator 直接实现（单单元、需多文件联动、无并行收益）
- U2：可与 U1 并行（独立 crate）；由 subagent 实现或 orchestrator 串行（文件集不交）
- U3：收尾文档
- review：shallow（orchestrator 跑 `./scripts/par-test.sh` + 读 diff）
