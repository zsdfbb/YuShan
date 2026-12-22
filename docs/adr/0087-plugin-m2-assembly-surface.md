# ADR-0087: 装配面改读插件（M2）—— `ToolSink` 贡献槽 + adapter `impl Plugin` + `agent-loop` 服务

## 状态

accepted（2026-12-21，已实现：M2 落地，见 `docs/reports/2026-12-21-plugin-m2-report.md`）

## 上下文

`ys-plugin` M1（内核）+ M1.5（可达性：`agent_loop` / `summarizer` / `ApprovalChain`）已落地，但
**没有真实消费者**：`apps/ys-agent/src/toolset.rs:37` 的 `builtin_plugins_from` 仍是 `vec!` 字面量，
`agent-loop` 永远是 `BasicLoop`（无服务）。M2 要把三家 adapter（`tools-web` / `tools-todo` /
`tools-memory`）表达成 `Plugin`、`toolset.rs` 装配表改读插件、`agent-loop` 作服务插件。

约束（已核实）：

- **缓存经济学是硬约束**：prompt cache 前缀按 `tools → system → messages` 分级，任一变动即
  每轮多付 ~9,000 token（ADR-0021）。故运行期**不得**换工具表。
- `Agent.registry` / `system_prompt` 都在 build 时固定（`crates/ys-runtime/src/agent.rs:53`、
  `apps/ys-agent/src/assembly.rs:256-270`）。
- `Context::get::<T>(name)` 只能按名取单个服务，**无枚举 API**（`RegistryService` 是 M3）。
- `ctx.plugin(...)` ⇒ `fiber.refresh()` ⇒ `tokio::spawn`（`crates/ys-plugin/src/fiber.rs:189`）：
  **实测**无 runtime 上下文时 panic（`there is no reactor running`）；而 `build_role`
  （`main.rs:3720`）早于 `rt` 创建（`main.rs:3840`）。
- `ys-plugin` 零 `ys-*` 依赖；`ys-core`/`ys-event`/`ys-protocol` 零 tokio；`ys-runtime` 是组装 facade。

## 方案对比

| 方案 | 描述 | 优点 | 代价 |
|------|------|------|------|
| 甲 最小复杂度 | adapter 只导出 `fn tool_plugins(...) -> Vec<ToolPlugin>`（不 `impl Plugin`）；`ys-plugin` 仅在装配期跑一次 `App` | 依赖图零变化；`build_tools*` 保持同步 | adapter 不是 `Plugin`，与里程碑原文不符；`ys-plugin` 只被用来「表演」生命周期；卸载无精确贡献者 |
| 乙 可扩展优先 | adapter `impl Plugin`，各 `provide("tool-plugin:<name>", ToolPlugin)`；装配方持静态名单按名 `expect` 取回 | adapter 真是 `Plugin`；追加一行即加工具 | 名字字符串耦合、无编译期校验；`build_tools*` 转异步波及 58 处调用点 |
| 丙 前缀稳定优先（选中） | `ys_tool::ToolSink` 贡献槽（具名值服务，按 `order` 折表，`ContributionId` 精确/幂等撤销）+ adapter `impl Plugin` + `agent-loop` 作 `service_plugin` | 顺序由编译期 `order` 常量给（容器迭代序不用）；精确撤销；`ys-runtime` 零改动 | 概念 +1：`ToolSink` 只在装配期存在（不是运行期服务） |

## 决策

选 **丙（融合甲/乙的装配期契约与 adapter `impl Plugin`）**。

1. **D1 卸载 = 装配期契约**：`Agent.registry` / `system_prompt` build 时固定；M2 的「卸载后工具与
   prompt 消失」只在装配期 `App` 上验证（`fiber.dispose()` → `drain_sorted()` 不含它、
   `expand_guidelines` 空）。**不做运行期热卸**。
2. **D2 工具回收走具名服务 `ys_tool::ToolSink`**（`crates/ys-tool/src/contribution.rs`）：
   `contribute(ToolPlugin) -> Result<ContributionId>` / `drain_sorted()` / `len()`；
   `ContributionId::dispose` 幂等且只摘自己。**不新增枚举 API，不等 M3**。
3. **D3 adapter `impl Plugin`**：三家各加 `ys-plugin` 依赖（方向合规：adapter 在 `ys-tool` 之上）；
   配置在构造期捕获（`WebToolsPlugin{config}` / `TodoPlugin{store}` / `MemoryPlugin{store,session}`），
   `apply` 不读 env / 不碰配置文件。`order` 是编译期常量（websearch 9 / webfetch 10 / todo 100 / remember 101）。
4. **D4 `agent-loop` 作 `service_plugin`，解析在 app 侧**：`AgentLoopFactory` trait +
   `DefaultAgentLoopFactory`（`name() == "agent-loop"`）；`build_agent` 读
   `get::<Arc<dyn AgentLoopFactory>>("agent-loop")`，`None` ⇒ 不调 setter ⇒ `AgentBuilder` 自身
   回落 `BasicLoop`（`crates/ys-runtime/src/builder.rs:81`）。**`ys-runtime` 不依赖 `ys-plugin`，`App` 不进 `AgentBuilder`。**
5. **D5 前缀字节不变三条同时成立**：同一 `sort_plugins → flat_map → assemble_tools` 路径；
   `order` 编译期常量；`tool_prompts.rs` 与 `with_prompt_declaration` 留在 app 侧不动。
   既有 `prefix_fingerprint_is_anchored_and_stable` 一字不改 + 新增「旧字面量 vs 插件折表」字节等价断言。
6. **D6 装配期 `App` 的位置**：`build_role` 保持同步且签名不变；建 `App` → provide 槽 → 挂插件 →
   `ready().await` → 折表 → `shutdown().await` 放在 `rt` 之后的一步（`main.rs:3858` 一带），
   折好的 `Vec<ToolPlugin>` 作参数传入 `build_role`。（实测：无 runtime 调 `ctx.plugin` 会 panic。）

**否决「运行期热卸」**：可观察到 —— 会话中删工具的插件，从下一轮起每轮多付 ~9,000 token。
**否决「`ys-runtime` 依赖 `ys-plugin` / `AgentBuilder` 拿 `App`」**：可观察到 ——
`crates/ys-runtime/src/agent.rs:52` 的 `Agent` 多一个 `App` 字段，每轮热路径多一次容器借用（ADR-0010）。
**否决「按名字 `tool-plugin:<name>` 取回」**：可观察到 —— 名字两处手写、拼错只在运行期 `expect` 暴露。
**否决「`build_tools*` 转异步」**：可观察到 —— 58 处 `build_tools*` + 约 30 处 `build`/`build_role` 调用点全要 `.await`。

## 后果

- ✅ `ys-plugin` 成为真实装配面：加一个工具 = `impl Plugin` + 一行登记；第三方可替换 `agent-loop`。
- ✅ 工具面运行期不变 ⇒ 缓存前缀零风险（双锚测试）。
- ⚠️ `ToolSink` 是装配期概念（非运行期服务），文档须写死；`ys-tool` 模块头一句话。
- ⚠️ 三家 adapter 各新增 `ys-plugin` 依赖（`ys-plugin` 仍零 `ys-*`，`cargo tree` 校验）。
- ⚠️ M2 完成后需写新 ADR supersede ADR-0021 决策 3（`ToolPlugin` 与 `ys-plugin` 关系）。
- 📌 M2 验收（`context.md` §9）：`prefix_fingerprint` 字节不变 / 「加一个工具只改一行登记」有测试 /
  卸载后工具与 prompt 段消失 / `/new` 与 `--resume` 不回归。

## 关联

- 设计：[`docs/arch/plugin-kernel-m2/design.md`](../arch/plugin-kernel-m2/design.md)
- 上下文：[`docs/arch/plugin-kernel/context.md`](../arch/plugin-kernel/context.md) §9
- 前置：[ADR-0082](0082-plugin-kernel-minimal-cordis.md)（内核 M1）、
  [ADR-0021](0021-plugin-seam-without-hook-system.md)（`ToolPlugin`；本 ADR 实现后 supersede 其决策 3）
