# plugin-kernel M2 —— 装配面改读插件 修改报告

> 基线：`cf66cf8836e1d9659477042f26235bf12e500997`（`baseline.sh` 把 M1.5 的 16 项改动提交为基线；原始 HEAD 存于 `sw-backup/2026-12-21-plugin-m2`）
> 设计：`docs/arch/plugin-kernel-m2/design.md` · ADR：`docs/adr/0087-plugin-m2-assembly-surface.md`
> 里程碑原文：`docs/arch/plugin-kernel/context.md` §9「M2 —— 第一批真实迁移（触发消费者）」

## 验收合同

| # | 条目 | 优先级 | 验收方法 |
|---|---|---|---|
| N1 | `prefix_fingerprint` 字节不变 | 必测（护栏） | `cargo test -p ys-agent --bin ys-agent prefix_fingerprint` → `prefix_fingerprint_is_anchored_and_stable` ok |
| N2 | 「加一个工具只改一行登记」有测试 | 必测 | `cargo test -p ys-agent --bin ys-agent adding_a_tool` → 1 passed |
| N3 | 卸载插件后其工具与 prompt 段完全消失（逆序撤销实测） | 必测 | `cargo test -p ys-agent --bin ys-agent disposing_plugin` → 1 passed |
| N4 | `/new` 与 `--resume` 不回归 | 必测 | `cargo test -p ys-agent --bin ys-agent new_session` → 9 passed；`resume` → 多条 passed |
| N5 | 插件折表路径 == 同步同源路径（逐字节） | 必测 | `plugin_folded_build_role_is_byte_equal_to_sync_path` + `plugin_fold_matches_sync_producers_byte_for_byte` |
| N6 | `agent-loop` 服务可被第三方替换；无服务回落 `BasicLoop` | 必测 | `agent_loop_service_is_replaceable` + `build_agent_with_loop_uses_the_factory` |
| N7 | 缺依赖不静默降级 | 必测 | `missing_tool_sink_fails_the_plugin_apply` |
| N8 | `ContributionId::dispose` 幂等 + 精准 | 必测 | `dispose_is_targeted_and_idempotent`（`crates/ys-tool`） |
| N9 | `ToolSink::drain_sorted` 按 `order` 升序、同 order 保持贡献序 | 必测 | `drain_sorted_orders_by_order_and_keeps_contribution_order_ties` |
| N10 | 护栏：`ys-core`/`ys-event`/`ys-protocol` 零 tokio；`ys-plugin` 零 `ys-*` | 必测 | `cargo tree … \| grep -c tokio` == 0；`cargo tree -p ys-plugin -e normal \| grep -c '^│ *ys-'` == 0 |
| N11 | 护栏：函数 ≤100 代码行、注释 ≤1 行 | 必测 | `python3 scripts/lint-fn-length.py` 全绿 |
| N12 | 护栏：全量测试通过 | 必测 | `./scripts/par-test.sh` → 72 个测试二进制全部通过 |

## 变更摘要

`ys-plugin` 从「无人用的内核」变成真实装配面：三家 adapter 各 `impl Plugin`（`WebToolsPlugin` / `TodoPlugin` /
`MemoryPlugin`），装配期用一个临时 `App` 挂载它们并把贡献折成工具声明；`agent-loop` 作为一个具名服务
（`LoopService` + `AgentLoopFactory`）可被第三方替换。**运行期工具面完全不变**（缓存前缀零风险）。

19 个文件（含 6 个新文件），+354 / −41 行（另含 6 个新文件）。

## 文件变更清单

| 操作 | 文件 | 说明 |
|---|---|---|
| A | `crates/ys-tool/src/contribution.rs` | `ToolSink` 贡献槽 + `ContributionId`（幂等/精准 dispose）+ 3 条单测 |
| M | `crates/ys-tool/src/lib.rs` | 注册并 re-export `contribution` |
| A | `adapters/tools-web/src/plugin.rs` | `WebToolsPlugin`（order 9/10）+ `web_tool_plugins` 同源生产者 |
| A | `adapters/tools-todo/src/plugin.rs` | `TodoPlugin`（order 100）+ `todo_tool_plugin` |
| A | `adapters/tools-memory/src/plugin.rs` | `MemoryPlugin`（order 101）+ `memory_tool_plugin` |
| M | `adapters/tools-{web,todo,memory}/Cargo.toml` | 各加 `ys-plugin` 依赖 |
| M | `adapters/tools-{web,todo,memory}/src/lib.rs` | 注册 `plugin` 模块 + re-export |
| A | `apps/ys-agent/src/plugin_assembly.rs` | 装配期折表（建 `App` → provide 槽 → 挂三插件 → `ready()` → 折表 → `shutdown`）+ 7 条测试 |
| A | `apps/ys-agent/src/agent_loop_service.rs` | `AgentLoopFactory` / `LoopService` / `DefaultAgentLoopFactory` / `take_loop_factory` |
| M | `apps/ys-agent/src/toolset.rs` | `builtin_plugins_with_web`（基础 9 条 + 插件贡献的网侧 2 条）；`…_and_plugins` 入口 |
| M | `apps/ys-agent/src/assembly.rs` | `build_role_with_plugins`；`append_parent_tools` 收 `appended`；`session_slot()`；1 条等价字节测试 |
| M | `apps/ys-agent/src/main.rs` | `fold_plugins` + `build_agent_with_loop` + `BoxedLoop`；`assemble_startup` 传 `rt.handle()`；1 条 loop factory 测试 |
| M | `apps/ys-agent/Cargo.toml` | 加 `ys-plugin` 依赖 |
| M | `scripts/mutation.py` | `plugin` 组新增 4 条注入点（13–16） |

## 验证结果

```
cargo test -p ys-agent --bin ys-agent         → 773 passed / 0 failed
cargo test -p ys-tool -p ys-tools-web -p ys-tools-todo -p ys-tools-memory → 全绿
./scripts/par-test.sh                          → 72 个测试二进制全部通过
cargo test -p ys-agent --bin ys-agent prefix_fingerprint → 1 passed
python3 scripts/lint-fn-length.py              → 全部函数 ≤100 行
python3 scripts/mutation.py --check-anchors    → 89/89 恰好命中一次
python3 scripts/mutation.py plugin 13 14 15 16 → 4/4 被抓住
cargo tree -p ys-{core,event,protocol} -e normal | grep -c tokio → 0 / 0 / 0
cargo tree -p ys-plugin -e normal | grep -c '^│ *ys-' → 0
cargo clippy -p ys-agent -p ys-tool -p ys-tools-web -p ys-tools-todo -p ys-tools-memory --all-targets → 0 新告警
```

### 变异验证（M2 新增 4 条）

| # | 注入 | 变红的用例 | 结果 |
|---|---|---|---|
| 13 | `ToolSink::withdraw` 变 no-op | `dispose_is_targeted_and_idempotent` | 抓住 |
| 14 | `drain_sorted` 不按 `order` 排序 | `drain_sorted_orders_by_order_and_keeps_contribution_order_ties` | 抓住 |
| 15 | web 插件不 contribute（`apply` 空转） | `plugin_fold_matches_sync_producers…`、`disposing_plugin_removes_its_contribution`、`plugin_folded_build_role_is_byte_equal_to_sync_path` | 抓住（3 条） |
| 16 | `build_agent_with_loop` 忽略 `loop_factory` | `build_agent_with_loop_uses_the_factory` | 抓住 |

## 关键设计落点（与 design.md 的偏差）

1. **`build_role` 保持同步、签名不变**：新增 `build_role_with_plugins(workspace, role, Option<PluginTools>)`；
   `build_role` 内部以 `None` 调它（走同步同源生产者）。`PluginTools` 含 `base`（网侧两条）/ `appended`
   （todo + remember）/ `loop_factory`。**偏差**：design.md §2 表格里写 `build_role` 签名不变 + 折好的表作参数传入，
   实现上做成 `build_role_with_plugins`（不改旧签名），更保守。
2. **`ctx.plugin` 需 tokio runtime**（设计 §6 已实测）：生产路径在 `main.rs` 的 `assemble_startup` 里
   用 `rt.block_on(...)` 折表；`app_loop` 的 `/resume` 与 `/agent` 切换仍走 `build_role`（同步同源路径，
   与插件折表由同一生产者函数保证字节相同，有等价断言钉住）。
3. **`ToolSink` 的 `expect` 类型**：`Context::provide_arc::<ToolSink>` 注册的类型是 `ToolSink`，
   故三个 adapter 的 `ctx.expect::<ToolSink>("tool-sink")` 返回 `Arc<ToolSink>`。
4. **`ToolSink::drain_sorted()` 是 take 语义**（`ToolPlugin` 不可 `Clone`）；每次装配只调一次。
5. **`AgentBuilder::agent_loop` 收 `impl AgentLoop + 'static`**，而 `AgentLoopFactory::build()` 返回
   `Box<dyn AgentLoop>` ⇒ 加一层 `BoxedLoop` 薄包装转发 `run_turn`。
6. **`App` 与 `PluginTools` 的边界**：`build_role` 的 `append_parent_tools` 收 `Option<Vec<ToolPlugin>>`；
   `Some` 时用插件折出的 `todo`/`remember`（只读内置角色仍剔除 `remember`）。

## 测试结果

| 类型 | 命令 | 结果 |
|---|---|---|
| ys-agent | `cargo test -p ys-agent --bin ys-agent` | ✅ 773 passed / 0 failed |
| adapter/工具 | `cargo test -p ys-tool -p ys-tools-web -p ys-tools-todo -p ys-tools-memory` | ✅ 全绿 |
| 全量 | `./scripts/par-test.sh` | ✅ 72 个测试二进制全部通过 |
| 指纹护栏 | `prefix_fingerprint_is_anchored_and_stable` | ✅ 1 passed |
| Lint | `lint-fn-length.py` / `clippy --all-targets` | ✅ 通过 / 0 新告警 |
| 变异 | `mutation.py plugin 13 14 15 16` | ✅ 4/4 被抓住 |

## 遗留（非阻塞）

- `app_loop.rs` 的 `/resume` 与 `/agent` 切换仍走 `build_role`（同步同源路径），未走插件折表。
  两者由同一生产者函数保证字节相同，有等价断言。若将来要求这两条路径也走插件，需把
  `apply_resumed_workspace` / `apply_agent_switch` 改成 async。
- `cargo fmt -p ys-agent -p ys-tool -p ys-tools-web -p ys-tools-todo -p ys-tools-memory` 顺带重排了
  三个 adapter 的 `lib.rs` 里若干既有测试代码的换行（纯格式噪声，已只保留必要改动）。
