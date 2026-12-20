# 实现报告 — main-agent-presets（内置 `plan` 主 agent + TUI 恒显示主 agent）

- 设计：[`docs/arch/main-agent-presets/design.md`](../arch/main-agent-presets/design.md)（v2）
- 审核：[`docs/arch/main-agent-presets/review.md`](../arch/main-agent-presets/review.md)
- 决策：[ADR-0085](../adr/0085-builtin-plan-agent.md)
- 执行计划（归档）：[`docs/exec-plans/completed/2026-12-20-main-agent-presets.md`](../exec-plans/completed/2026-12-20-main-agent-presets.md)
- 基线：`945fbc2`（备份分支 `sw-backup/main-agent-presets`）

## 交付内容

| 单元 | 落点 | 结果 |
|---|---|---|
| U1 | `apps/ys-agent/src/roles.rs`、`assembly.rs`、`app_loop.rs`、`main.rs`、`view.rs`、`adapters/tools-basic/src/launch.rs` | 内置 `plan` 角色表 + `find_main` / `agent_order` 双面解析 + `ro` 沙箱 + 父表减 4 个追加段 + 三处 fail-closed |
| U2 | `crates/ys-tui-coding/src/draw.rs`、`commands.rs` | 状态行与 `/status` 恒显示当前主 agent（`general` 也显示） |
| U3 | `docs/design-final/custom-agents.md` | N9 同步（`general` 恒显示） |

## 关键实现点

1. **内置角色表**（`roles.rs`）：`BUILTIN_ROLES` const，仅 `plan`；`tools` 9 元（无 `write` / `edit`）；`sandbox: "ro"`；`builtin()` 合成 `RoleDef.path = builtin:plan`、`scope = Project`。
2. **两个解析面**：主面 `find_main`（内置 → 磁盘），派发面仍 `roles::find`（只看磁盘）⇒ `subagent_async{agent:"plan"}` 是 `Err` 且错误文案的可用清单不列 `plan`；UI 清单 `agent_order` 含 `plan`（`view.rs` 的 `order` 改用它）。
3. **只读三件套**：`build_role` 为只读内置角色把 `sandbox_override` 传 `"ro"`，但 `--no-sandbox` 或 `config.toml` 的 `security="off"` 不覆盖；`append_parent_tools` 对只读内置角色移除 `remember` 与三个 `subagent_*`（保留 `todo`、`bash_bg`）。
4. **fail-closed 三处**（判据 `is_readonly_builtin && !exec.has_sandbox()`）：`/agent` 切换（一行原因 + 状态不变）、`/resume`（回 general + meta 保留）、启动（`ensure_readonly_role_has_sandbox` ⇒ 退出 1）。
5. **`Exec::has_sandbox()`**（`launch.rs`）：`feature="sandbox"` 关时恒 `false`（不引用 `ys_seabox` 类型）。
6. **TUI**：`draw.rs` 恒 push `agent <current|general>`；`commands.rs` 恒有 `agent` 行；改 3 条精确宽度断言 + 反转 2 条断言。

## 验证

- `./scripts/par-test.sh`：**71 个测试二进制全部通过**；函数长度 lint 全部 ≤ 100 行。
- 新增/改写测试：
  - `roles::tests::builtin_plan_is_main_only_and_never_dispatchable`、`disk_plan_directory_is_rejected_with_diagnostic`
  - `assembly::tests::builtin_plan_parent_table_is_readonly_and_has_no_dispatch`、`plan_does_not_override_explicit_sandbox_off`、`plan_bash_cannot_write_inside_workspace`
  - `app_loop::tests::set_agent_builtin_plan_switches`；`set_agent_unknown_···` 的 `order` 期望加 `plan`
  - `draw::tests::agent_segment_shows_general_by_default`、`commands::tests::status_text_shows_agent_even_for_general`
- **变异验证（3 条，均观测到变红）**：
  1. `plan` 的 `sandbox: "ro"` → `"rw"` ⇒ `builtin_plan_is_main_only_···` / `builtin_plan_parent_table_···` 红；
  2. 去掉追加段过滤 ⇒ `builtin_plan_parent_table_···` 红（父表出现 `subagent_async`）；
  3. 去掉 `off` 判断 ⇒ `plan_does_not_override_explicit_sandbox_off` 红。
- 三处字节锚未漂：`fp_tools = 0xfcd519950bd8fa90`、`fp_parent = 0x3df9a5cad459c9cd`、提示主体 `0x2fd268573e284877`（既有测试全绿）。

## 已知边界（已在设计/ADR 记录）

- **工作区位于 `/tmp` 下时 `WorkspaceRo` 挡不住写**：Landlock 恒放 `/tmp:rw`（`launch.rs:593`）。`plan_bash_cannot_write_inside_workspace` 因此用 `$HOME` 下的临时工作区。改沙箱规则不在本轮。
- `plan` 下 `webfetch` 仍可落盘到 `[paths].fetched`（工作区外）。
- 磁盘上若已有同名 `plan` 目录：被内置遮蔽并产一行诊断。

## 未做（设计明列范围外）

模式方案（ADR-0063 仍 proposed）、`/plan` 命令、磁盘角色 `sandbox` frontmatter 键、`RoleCatalog`、`plan` 可派发、收紧 `todo` / `fetched` 落盘。
