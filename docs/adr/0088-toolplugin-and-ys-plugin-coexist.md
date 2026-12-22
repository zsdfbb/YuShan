# ADR-0088: `ToolPlugin` 与 `ys-plugin` 并存 —— supersede ADR-0021 决策 3

## 状态

accepted（2026-12-21，M2 落地同日）

## 上下文

ADR-0021 决策 3 把「插件缝」定在 **`ys-tool::ToolPlugin`**：一个 `{ order, tools, prompts }` 的纯数据结构，
装配方在 `toolset.rs` 的 `vec![]` 字面量里手写声明。它当时解决了「加一个工具要改 6 处连锁点」的问题。

M1（`crates/ys-plugin`，ADR-0082）落地后有了真正的插件内核：`Plugin` trait、`inject` 依赖唤醒、
`effect` 可逆副作用、`Context` 服务容器、`App::shutdown` 逆序撤销。M2 要回答的是：
**两者是什么关系，谁 supersede 谁。**

实测的约束：

- 工具面在**运行期不得变动**（prompt cache 前缀按 `tools → system → messages` 分级，动即每轮 ~9,000 token）——
  所以「插件运行期卸载工具」在本仓是**禁止**的，`ToolPlugin` 的「装配期声明」语义不能丢。
- `Agent.registry` / `system_prompt` 都在 build 时固定（`crates/ys-runtime/src/agent.rs:53`）。
- `Context::get::<T>(name)` 只能按名取单个服务，无枚举 API（`RegistryService` 是 M3）。
- `ctx.plugin(...)` ⇒ `tokio::spawn` ⇒ 要求调用方在 tokio runtime 上下文内。

## 方案对比

| 方案 | 描述 | 优点 | 代价 |
|---|---|---|---|
| A 彻底替换 | 删 `ToolPlugin`，一切走 `ys-plugin` 的 `Plugin` | 概念只有一个 | 工具面**运行期可变** ⇒ 撞缓存经济学；`ys-tool` 要依赖 `ys-plugin`（依赖方向反转） |
| B 并行两套 | `ToolPlugin` 与 `Plugin` 各干各的，互不相识 | 零改动 | 装配方要维护两套登记表；「加一个工具」又变成改两处 |
| C 并存 + 桥接（选中） | `ToolPlugin` 作为**贡献类型**保留；adapter `impl Plugin`，在 `apply` 里把 `ToolPlugin` 推进 `ys_tool::ToolSink`；装配期折表 | 缓存经济学不破；adapter 真是 `Plugin`；顺序仍由编译期 `order` 常量给 | 概念 +1：`ToolSink` 是**装配期**概念（不是运行期服务） |

## 决策

选 **C（并存 + 桥接）**，实施见 [`docs/arch/plugin-kernel-m2/design.md`](../arch/plugin-kernel-m2/design.md)
与 [ADR-0087](0087-plugin-m2-assembly-surface.md)。

1. **`ToolPlugin` 保留**（`crates/ys-tool/src/plugin.rs` 不动）—— 它是**工具贡献的类型**：
   `order: u16`（编译期常量）+ `tools: Vec<Box<dyn Tool>>` + `prompts: Vec<ToolPrompt>`。
   **ADR-0021 决策 3 的「缝在装配层」结论不变**，只是装配层的「声明来源」从 `vec![]` 字面量
   变成**插件 `apply` 的贡献**。
2. **新增 `ys_tool::ToolSink`**（`crates/ys-tool/src/contribution.rs`）：装配期贡献槽。
   `contribute(ToolPlugin) -> Result<ContributionId>` / `drain_sorted()`（按 `order` 升序、take 语义）/
   `len()`；`ContributionId::dispose` 幂等且只摘自己。**只在装配期存在**，不进 `RuntimeContext`。
3. **三家 adapter `impl Plugin`**：`WebToolsPlugin`（order 9/10）、`TodoPlugin`（100）、`MemoryPlugin`（101）；
   配置在构造期捕获，`apply` 不读 env。各加 `ys-plugin` 依赖（`ys-plugin` 仍零 `ys-*`，方向合规）。
4. **`agent-loop` 作服务插件**：`AgentLoopFactory` trait + `LoopService`（`name() == "agent-loop"`）；
   `build_agent_with_loop` 读 `get::<LoopService>("agent-loop")`，`None` ⇒ 不调 setter ⇒ 回落 `BasicLoop`。
   **`ys-runtime` 不依赖 `ys-plugin`，`App` 不进 `AgentBuilder`。**
5. **卸载 = 装配期契约**：`App` 用完即弃（`shutdown`）；运行期不提供卸载入口。
   验收「卸载后工具与 prompt 段消失」在装配期 `App` 上实测（`fiber.dispose()` → `drain_sorted()` 不含它）。

**ADR-0021 其余决策保持不变**：决策 1（不建 hook 系统）、决策 2（不引入 `ToolResult.details`）、
决策 4（显示走 `CodingView` 产品字段）、决策 5（已被 ADR-0024 取代）、决策 6（prefix 指纹测试）。

**否决「彻底替换 `ToolPlugin`（A）」**：可观察到 —— 运行期改工具表 ⇒ 每轮多付 ~9,000 token；
且 `ys-tool`（核心 crate）要依赖 `ys-plugin`（插件内核），依赖方向反转。
**否决「并行两套（B）」**：可观察到 —— 「加一个工具」要改两处登记表，回到 ADR-0021 之前的状态。

## 后果

- ✅ M2 的四条验收全部达成：`prefix_fingerprint` 字节不变（双锚 + 等价断言）；
  「加一个工具只改一行登记」有测试；卸载后工具与 prompt 段消失（实测）；`/new` 与 `--resume` 不回归。
- ✅ `ys-plugin` 从「无人用的内核」变成真实装配面；第三方可替换 `agent-loop`。
- ⚠️ `ToolSink` 是**装配期**概念，文档须写死（不是什么运行期服务）。
- ⚠️ 三家 adapter 各新增 `ys-plugin` 依赖（`ys-plugin` 仍零 `ys-*`，有 `cargo tree` 校验）。
- 📌 M3 的 `RegistryService` 落地后，`ToolSink` 可退回内核自举服务；adapter 的 `impl Plugin` 形状不变。

## 关联

- [ADR-0021](0021-plugin-seam-without-hook-system.md) — 本 ADR supersede 其**决策 3**（其余不变）
- [ADR-0082](0082-plugin-kernel-minimal-cordis.md) — `ys-plugin` 内核 M1
- [ADR-0087](0087-plugin-m2-assembly-surface.md) — M2 装配面设计决策
- 设计：[`docs/arch/plugin-kernel-m2/design.md`](../arch/plugin-kernel-m2/design.md)
- 报告：[`docs/reports/2026-12-21-plugin-m2-report.md`](../reports/2026-12-21-plugin-m2-report.md)
