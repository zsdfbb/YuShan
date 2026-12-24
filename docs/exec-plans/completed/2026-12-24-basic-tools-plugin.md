# 2026-12-24-basic-tools-plugin 执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。

## 上下文引用
参考设计计划：`docs/design-plans/2026-12-24-basic-tools-plugin.md`

## 接口冻结（soft 依赖的前提）
- `ys_tools_basic::basic_tool_plugins(inputs: BasicPluginInputs<'_>) -> Vec<ToolPlugin>` — 0–8 与条件 11
- `ys_tools_basic::BasicToolsPlugin::new(inputs: BasicPluginInputs<'static>) -> Self` — 改为持有 owned `BasicPluginInputsOwned`（或克隆所需字段）
- `ys_tools_basic::ORDER_READ..ORDER_VIEW_IMAGE, ORDER_BASH_BG` — 0..=8, 11
- `crate::subagent_plugin::{ORDER_SUBAGENT_ASYNC, ORDER_SUBAGENT_LIST, ORDER_SUBAGENT_SEND, subagent_tool_plugins}` — 12/13/14
- `crate::plugin_assembly::{APPENDED_ORDER, PluginInputs, PluginTools}` — `PluginInputs` 增 `workspace` / `probe`，`PluginTools` 增 `basic_and_appended`
- `AgentFactory::probe_for(&self, workspace: &Path, opts: &toolset::ToolOpts<'_>) -> toolset::Probe` — 包装 `cached_probe`

## 基线
- **基线 ref**: 1966433（Phase 3.0 由 `baseline.sh` 填写） · **工作区快照**: `<baseline.sh 填写>`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | basic 8 条 + `bash_bg` 由 `BasicToolsPlugin` 贡献进 `ToolSink`，order 0..=8, 11 为编译期常量 | `adapters/tools-basic/Cargo.toml`, `adapters/tools-basic/src/lib.rs`, `adapters/tools-basic/src/plugin.rs` | — | M | deep |
| U2 | 三个 `subagent_*` 由 `subagent_tool_plugins` 产出，order 12/13/14 且无状态 | `apps/ys-agent/src/subagent_plugin.rs`, `apps/ys-agent/src/lib.rs` | — | M | shallow |
| U3 | `fold_plugin_tools` 用共享 `Probe` 折出全部工具声明，`APPENDED_ORDER` 分流使子表仍是父表字节前缀，且 fold 路径与同步路径逐字节相同 | `apps/ys-agent/src/plugin_assembly.rs`, `apps/ys-agent/src/assembly.rs`, `apps/ys-agent/src/toolset.rs`, `apps/ys-agent/src/main.rs`, `apps/ys-agent/src/app_loop.rs` | U1(hard), U2(hard) | L | deep |
| U4 | 变异点覆盖新插件路径，`design-final` 与 ADR 记录新形态 | `scripts/mutation.py`, `docs/design-final/plugin-kernel.md`, `docs/adr/0093-basic-tools-plugin.md`, `docs/arch/plugin-kernel/context.md` | U1(soft), U2(soft), U3(soft) | M | shallow |

## 单元详情

### U1 — `tools-basic` 插件模块  [deep]
- **涉及文件**: `adapters/tools-basic/Cargo.toml` (修改), `adapters/tools-basic/src/lib.rs` (修改), `adapters/tools-basic/src/plugin.rs` (新建)
- **测试场景**: 9 条 order 常量值 / `basic_tool_plugins` 无 backgrounds 产出 8 条 / 有 backgrounds 产出 9 条且 `bash` 原位挂后台 / `BasicToolsPlugin::apply` 贡献与逆序撤销 / 缺 `tool-sink` 报错
- **验证命令**:
  - `cargo test -p tools-basic plugin` — 期望全绿
  - `./scripts/cargo-build.sh --tests` — 期望成功
- **变异要求**: `BasicToolsPlugin::apply` 空转（不 contribute）⇒ `plugin_fold_matches_sync_producers_byte_for_byte` 必须变红

### U2 — `subagent` 工具插件模块  [shallow]
- **涉及文件**: `apps/ys-agent/src/subagent_plugin.rs` (新建), `apps/ys-agent/src/lib.rs` (修改)
- **测试场景**: 三条声明 order 12/13/14、名字与 `Subagent*Tool::new().spec()` 逐字相同
- **验证命令**: `cargo test -p ys-agent subagent_plugin` — 期望全绿
- **deps 理由**: 无 hard 依赖；只需 `subagent.rs` 已有类型签名

### U3 — 装配面接线与 `Probe` 共享  [deep]
- **涉及文件**: `apps/ys-agent/src/plugin_assembly.rs`, `apps/ys-agent/src/assembly.rs`, `apps/ys-agent/src/toolset.rs`, `apps/ys-agent/src/main.rs`, `apps/ys-agent/src/app_loop.rs`（全部修改）
- **测试场景**: `prefix_fingerprint_is_anchored_and_stable` / `plugin_fold_matches_sync_producers_byte_for_byte` / `plugin_folded_build_role_is_byte_equal_to_sync_path` / `real_parent_table_keeps_the_child_table_as_its_byte_prefix` / `real_parent_table_ends_with_the_subagent_tools` / `adding_a_tool_is_one_line_registration` / `disposing_plugin_removes_its_contribution` / `shutdown_revokes_tool_sink` / 新增 `cached_probe_is_shared_and_deterministic`
- **验证命令**:
  - `cargo test -p ys-agent` — 期望全绿
  - `python3 scripts/lint-fn-length.py` + `python3 scripts/lint-fn-name.py` + `python3 scripts/audit.py comments` — 期望全绿
- **变异要求**: `split` 把 `bash_bg` 归 base 段 ⇒ 子表/父表前缀断言必须变红

### U4 — 变异注入点与文档  [shallow]
- **涉及文件**: `scripts/mutation.py`, `docs/design-final/plugin-kernel.md`, `docs/adr/0093-basic-tools-plugin.md` (新建), `docs/arch/plugin-kernel/context.md`
- **测试场景**: `python3 scripts/mutation.py --list` 列出新增 3 条注入点；文档断言与代码一致
- **验证命令**: `python3 scripts/mutation.py --list | tail -5` — 期望出现新注入点
- **deps 理由**: U1/U2/U3(soft) — 只依赖已冻结接口，不阻塞实现

## 验证清单
- [ ] 每个不变量都有对应用例，且能被破坏后变红
- [ ] `bash /home/zs/.yushan/skills/sequential-workflow/scripts/check-dag.sh /home/zs/Develop/YuShan/docs/exec-plans/2026-12-24-basic-tools-plugin.md` — PASS
