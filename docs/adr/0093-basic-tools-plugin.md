# ADR-0093 — 基础工具与追加段工具经 `ToolSink` 装配

- 日期：2026-12-24
- 状态：已采纳（M2.5）
- 相关：[ADR-0087](0087-plugin-m2-assembly-surface.md)、[ADR-0088](0088-toolplugin-and-ys-plugin-coexist.md)、[`docs/design-final/plugin-kernel.md`](../design-final/plugin-kernel.md)

## 背景

M2 只把 `tools-web` / `tools-todo` / `tools-memory` 三家 adapter 迁成 `Plugin`；`tools-basic` 的 8 条基础工具仍在 `apps/ys-agent/src/toolset.rs` 以 `ToolPlugin::new(0..8, ...)` 字面量构造，`bash_bg` 与三个 `subagent_*` 仍在 `apps/ys-agent/src/assembly.rs` 直接 `push`。工具面有两套互不相干的来源。

## 决策

1. **同源生产者 + `Plugin`**：`adapters/tools-basic/src/plugin.rs` 导出 `basic_tool_plugins`（order 0..=8，有后台上下文时追加 11）与 `BasicToolsPlugin`；`apps/ys-agent/src/subagent_plugin.rs` 导出 `subagent_tool_plugins`（order 12..=14）。`ToolSink` 是装配期唯一贡献槽，`App` 用完即 `shutdown`，运行期工具面恒定。
2. **显式 `APPENDED_ORDER` 分流表**：`[11, 12, 13, 14, 100, 101]` 取代旧的 `<100 / >=100` 数值分界。`bash_bg` / `subagent_*` 的 order 在 100 之前却属父表追加段，数值分界无法表达；显式表让追加顺序成为可读契约，子表（11 元）继续是父表 JSON 的字节前缀。
3. **`bash` 原位替换**：有后台上下文时，`ORDER_BASH`（3）那条声明里的 `BashTool` 换成挂后台能力的版本，位置不变；`bash_bg` 排在追加段首位。这与 M2 之前的行为逐字节一致，避免 prompt 工具清单前缀漂移。
4. **`Probe` 共享**：`PluginInputs` 增加 `workspace` / `probe` / `result_budget` / `backgrounds`；`AgentFactory::probe_for` 包装 `cached_probe`，让启动期、`/agent`、`/resume` 四处折表共用同一份探测结果（M8「每工作区只构造一次沙箱」）。
5. **不把运行态做成服务**：`BackgroundContext`（进程级注册表）与 `SubagentRunner`（`ToolContext` 一次性能力）继续由接线器持有，经 `PluginInputs` 注入；做成 `ys-plugin` 服务会违反 ADR-0010（状态归接线器）。

## 理由与取舍

- `subagent` 三工具在 app 侧而非新 adapter crate：它们与 `apps/ys-agent/src/subagent.rs` 的 `SubagentSetup` / `PendingResults` / `LiveSubagents` 紧耦合，搬出会牵动 5,000+ 行 app 代码；`ToolPlugin` 声明留在 app 内同样达成「唯一来源」。
- `ToolPlugin::prompts` 仍由 app 侧 `with_prompt_declaration` 按工具名补挂：`tool_prompts.rs` 的 snippet / guideline 槽是 app 私有契约，与工具来源无关，本轮不动前缀字节。
- 不做运行期卸载 / 配置驱动组合：工具面变动即改每轮约 9,000 token 的 prompt 缓存前缀，且 M4 未排期。

## 验收

- `prefix_fingerprint_is_anchored_and_stable`、`plugin_fold_matches_sync_producers_byte_for_byte`、`plugin_folded_build_role_is_byte_equal_to_sync_path`、`real_parent_table_keeps_the_child_table_as_its_byte_prefix` 全绿。
- 变异注入点（basic 插件空转 / `split` 错归追加段 / 少一条 subagent 声明）全部被测试抓红。
