# 2026-12-24-basic-tools-plugin 设计计划

## 背景

`docs/arch/plugin-kernel/context.md` 的 M2 只迁移了 `tools-web` / `tools-todo` / `tools-memory` 三家 adapter；`tools-basic` 的 8 条文字工具仍在 `apps/ys-agent/src/toolset.rs:56-112` 里以 `ToolPlugin::new(0..8, ...)` 字面量构造，`bash_bg` 与三个 `subagent_*` 工具仍在 `apps/ys-agent/src/assembly.rs:412-458` 里直接 `push`。工具面有两条互不相干的来源，违背「加一个工具只改一行登记」的装配目标。

本轮把上述工具全部改成编译期 `order` 常量声明的 `ToolPlugin`，经 `ys-plugin` 的 `ToolSink` 在装配期一次折出。**只改来源，不改行为、不改顺序、不改 system prompt 前缀字节**。

## 设计

### 1. order 分配（编译期常量，全局唯一）

| order | 工具 | 来源 |
|---|---|---|
| 0–8 | `read, write, edit, bash, grep, find, ls, ocr, view_image` | `adapters/tools-basic` 新增 `plugin.rs` |
| 9–10 | `websearch, webfetch` | `adapters/tools-web`（不变） |
| 11 | `bash_bg` | `adapters/tools-basic` 新增 `plugin.rs`（仅父表有 backgrounds 时贡献） |
| 12–14 | `subagent_async, subagent_list, subagent_send` | `apps/ys-agent/src/subagent_plugin.rs`（新增） |
| 100 | `todo` | `adapters/tools-todo`（不变） |
| 101 | `remember` | `adapters/tools-memory`（不变） |

`split()` 从 `<100 / >=100` 二分改为**显式顺序表**：`APPENDED_ORDER = &[11, 12, 13, 14, 100, 101]`；`order ∈ APPENDED_ORDER` 进 `appended`（按 `drain_sorted()` 升序，恰与表同序），其余进 `base`（0–10）。这样 `bash_bg`/`subagent_*` 虽在 100 之前，仍属父表追加段，子表（11 元）继续是父表 JSON 的字节前缀。

### 2. `basic_tool_plugins` 同源生产者与 `BasicToolsPlugin`

`adapters/tools-basic/src/plugin.rs` 导出 `BasicPluginInputs<'a> { workspace: &Path, backends: SearchBackends, exec: &Exec, ocr: OcrEngine, result_budget: usize, backgrounds: Option<(&'a Arc<BackgroundTasks>, &'a SessionSlot)> }` 与 `basic_tool_plugins(inputs) -> Vec<ToolPlugin>`（0–8；有 backgrounds 时追加 11，且 `bash` 声明原地换成挂后台能力的 `BashTool`，与 `assembly.rs:420-431` 现状逐字节一致）。`BasicToolsPlugin` 在 `apply` 里 `ctx.expect::<ToolSink>("tool-sink")`，逐条 `contribute` + `effect(dispose)`；缺服务返回错误，与 `WebToolsPlugin` 同形。`Cargo.toml` 新增 `ys-plugin` 依赖。

### 3. `subagent_tool_plugins` 同源生产者

`apps/ys-agent/src/subagent_plugin.rs` 导出 `ORDER_SUBAGENT_ASYNC=12` / `_LIST=13` / `_SEND=14` 与 `subagent_tool_plugins() -> Vec<ToolPlugin>`，三条无状态工具照旧从 `ToolContext.subagent` 取能力。**不引入服务**（ADR-0010：状态归接线器）。

### 4. `Probe` 共享（核实中发现的必要修正）

`fold_plugin_tools` 现在只有 `PluginInputs { web, todo, memory }`，拿不到 basic 工具需要的 `Probe`（`Exec` / `SearchBackends` / `OcrEngine` / `result_budget` / `workspace`）。

修正：`PluginInputs<'a>` 增加 `workspace: &'a Path` 与 `probe: &'a toolset::Probe`；`AgentFactory` 新增 `pub fn probe_for(&self, workspace: &Path, opts: &toolset::ToolOpts<'_>) -> toolset::Probe`（包装 `cached_probe`，使启动期与 `/resume`、`/agent` 四个 `fold_plugins` 调用点共用同一份探测结果，不重复跑沙箱 canary）。`AgentFactory::build_role_with_plugins` 把这份 `Probe` 经 `ToolOpts.probe` 传给 `build_tools_with`，保证「探测一次」（M8）。

`PluginTools` 增加 `basic_and_appended: Vec<ToolPlugin>`（0–8 与 11–14，含 `bash` 原位替换后的声明），供 `toolset::flatten_tools` 与 `assembly::append_parent_tools` 消费；`base` 保留 9–10，`appended` 保留 100–101，避免破坏既有 `adding_a_tool_is_one_line_registration` 等测试语义。

`toolset.rs` 的 `builtin_plugins_from` / `builtin_plugins_with_web` 改为调用 `ys_tools_basic::basic_tool_plugins` + `ys_tools_web::web_tool_plugins`，`ToolPlugin::new` 字面量全部消失；`with_prompt_declaration` 与 `tool_prompts.rs` 留在 app 侧（按工具名查表，与插件来源无关）。

`append_parent_tools` 改为按 `appended` 插件声明构造 `bash_bg`（若 backgrounds 存在）与三条 `subagent_*`；`None` 回落分支仍调用同源生产者，保证 fold 路径与同步路径逐字节相同。

### 5. 明确不做

- `BackgroundContext` / `SubagentRunner` / `Model` 做成 `ys-plugin` 服务。
- 配置驱动插件组合（M4）、运行期卸载/热替换工具面。
- 第二档（`Summarizer` 上 `RuntimeContext`、`ApprovalChain`）与本轮无关。

## 涉及文件

- 新增：`adapters/tools-basic/src/plugin.rs`、`apps/ys-agent/src/subagent_plugin.rs`、`docs/adr/0093-basic-tools-plugin.md`
- 修改：`adapters/tools-basic/Cargo.toml`、`adapters/tools-basic/src/lib.rs`、`apps/ys-agent/src/plugin_assembly.rs`、`apps/ys-agent/src/assembly.rs`、`apps/ys-agent/src/toolset.rs`、`apps/ys-agent/src/main.rs`、`apps/ys-agent/src/app_loop.rs`、`scripts/mutation.py`、`docs/design-final/plugin-kernel.md`

## 测试策略

### 测试合同（Phase 3 审查依据）

#### N1: `tools-basic` 8 条 + `bash_bg` 由 `BasicToolsPlugin` 贡献进 `ToolSink`
- **验收方法**: `./scripts/cargo-build.sh --tests` + `cargo test -p tools-basic basic_tool_plugins` — 期望 9 条声明 order 依次为 0..8, 11；`cargo test -p ys-agent plugin_fold_matches_sync_producers_byte_for_byte` — 期望 folded 的 0–11 与同步生产者逐字节相同
- **优先级**: 必测
- **验收人**: review subagent

#### N2: `bash` 在有 backgrounds 时原位替换（order 3 不变），`bash_bg` 仅父表出现
- **验收方法**: `cargo test -p ys-agent real_parent_table_keeps_the_child_table_as_its_byte_prefix` — 期望 11 元子表是父表 JSON 字节前缀，追加段首元为 `bash_bg`
- **优先级**: 必测
- **验收人**: review subagent

#### N3: 三个 `subagent_*` 工具由 `subagent_tool_plugins` 贡献，追加段顺序不变
- **验收方法**: `cargo test -p ys-agent real_parent_table_ends_with_the_subagent_tools` + `cargo test -p ys-agent plugin_folded_build_role_is_byte_equal_to_sync_path` — 期望父表 17 元、追加段顺序 `bash_bg, subagent_async, subagent_list, subagent_send, todo, remember`，fold 路径与同步路径 JSON 逐字节相同
- **优先级**: 必测
- **验收人**: review subagent

#### N4: 四个 `fold_plugins` 调用点（启动 / `/agent` / `/resume`）共用 `Probe`，不重复探测
- **验收方法**: `cargo test -p ys-agent cached_probe_is_shared_and_deterministic`（新增）— 期望同一 `(workspace, sandbox)` 两次 `probe_for` 返回相同 `exec` 身份且 `probe_cache` 只填一项
- **优先级**: 必测
- **验收人**: review subagent

#### N5: `ToolSink` 撤销与 `App::shutdown` 语义不变
- **验收方法**: `cargo test -p ys-agent disposing_plugin_removes_its_contribution` + `shutdown_revokes_tool_sink` — 期望全绿
- **优先级**: 必测
- **验收人**: review subagent

#### N6: 变异验证
- **验收方法**: `python3 scripts/mutation.py --group plugin` — 期望新增的 3 条注入点（basic 插件空转 / `split` 把 `bash_bg` 归 base / `subagent_tool_plugins` 少一条）全部 caught，既有 83/84 不回退
- **优先级**: 必测
- **验收人**: review subagent

#### 护栏: 既有行为与 prompt 前缀字节不变
- **验收方法**: `cargo test -p ys-agent prefix_fingerprint_is_anchored_and_stable` + `builtin_plugins_declares_eleven_in_test_side_order` + `derived_order_matches_test_side_literal` + `sort_plugins_folds_reversed_declarations_back_to_order` + `tool_order_survives_registry_into_agent` — 期望全绿；`EXPECTED_ORDER_FOR_TESTS` 保持 11 元独立真值，不派生自 `builtin_order`
- **优先级**: 必测
- **验收人**: review subagent

#### 护栏: 静态约束与代码规范
- **验收方法**: `python3 scripts/lint-fn-length.py` + `python3 scripts/lint-fn-name.py` + `python3 scripts/audit.py comments` + `./scripts/par-test.sh` — 期望全绿
- **优先级**: 必测
- **验收人**: review subagent

### 测试框架与命令
- `./scripts/cargo-build.sh --tests`、`./scripts/par-test.sh`、`python3 scripts/lint-fn-length.py`、`python3 scripts/lint-fn-name.py`、`python3 scripts/audit.py comments`、`python3 scripts/mutation.py --group plugin`

## 波及文档
- `docs/design-final/plugin-kernel.md`（§6 M2 表补 M2.5，§7 末尾「边界之外」删掉已迁项）
- `docs/adr/0093-basic-tools-plugin.md`（新：`APPENDED_ORDER` 分流表、`bash` 原位替换、为什么不把 `BackgroundContext`/`SubagentRunner` 做成服务）
- `docs/arch/plugin-kernel/context.md` §9 M2 验收说明（补 M2.5 一行）

## 风险与注意事项
- **最大风险**：prompt 前缀字节漂移。`EXPECTED_ORDER_FOR_TESTS` 与 `prefix_fingerprint_is_anchored_and_stable` 是第一道闸；fold 路径与同步路径两表 JSON 逐字节相同是第二道闸。
- **第二风险**：`AgentFactory::cached_probe` 的键未含 `result_budget`，而 `read` 工具带预算；现实现如此，本轮不改键，保持同源。
- **第三风险**：`is_memory_plugin` 按 `order == 101` 判，只读内置角色过滤 `remember` 仍依赖该常量，不得改值。
