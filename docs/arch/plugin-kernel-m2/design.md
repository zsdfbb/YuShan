# plugin-kernel M2 — 架构设计：装配面改读插件（`Plugin` 贡献工具 + `agent-loop` 服务）

> 产出：`arch-design`（2026-12-21）。输入：[`../plugin-kernel/context.md`](../plugin-kernel/context.md) §9 M2、[`../plugin-kernel/design.md`](../plugin-kernel/design.md) §10、[ADR-0082](../../adr/0082-plugin-kernel-minimal-cordis.md)。
> 前置：M1（`crates/ys-plugin` 内核）+ M1.5（`agent_loop` / `summarizer` / `ApprovalChain` 可达）已落地。

## 1. 做成什么样子

让 `ys-plugin` 从「无人用的内核」变成**真实装配面**：`tools-web` / `tools-todo` / `tools-memory` 各导出一个
`Plugin`，工具表由装配期挂载的插件贡献折出（而不是 `toolset.rs` 的 `vec!` 字面量），`agent-loop` 是
一个可被第三方替换的具名服务。**运行期工具面仍然完全不变** —— 插件的贡献只发生在装配期，
折出的表交给既有的 `AgentBuilder`，之后 `Agent` 与 `system_prompt` 与今天逐字节相同。

**做完之后新增三件东西**：三条 adapter 插件、一个装配期 `App`（`AgentFactory` 内建、用完即弃）、
一个 `agent-loop` 服务插件。

### 1.1 产物一：三条 adapter 插件（`impl Plugin`）

```rust
// adapters/tools-web/src/plugin.rs
use ys_plugin::{BoxFuture, Context, Plugin, Result};

/// 网侧插件：贡献 `websearch` / `webfetch`（order 9 / 10，编译期常量）。
pub const ORDER_SEARCH: u16 = 9;
pub const ORDER_FETCH: u16 = 10;

pub struct WebToolsPlugin {
    config: WebConfig,
}

impl WebToolsPlugin {
    #[must_use]
    pub fn new(config: WebConfig) -> Self {
        Self { config }
    }
}

impl Plugin for WebToolsPlugin {
    fn name(&self) -> &str {
        "tools-web"
    }
    fn apply(&self, ctx: Context) -> BoxFuture<'static, Result<()>> {
        let cfg = self.config.clone();
        Box::pin(async move {
            let sink = ctx.expect::<ToolSink>("tool-sink")?;
            for id in [
                sink.contribute(ToolPlugin::new(ORDER_SEARCH, vec![Box::new(WebSearchTool::new(cfg.clone()))])),
                sink.contribute(ToolPlugin::new(ORDER_FETCH, vec![Box::new(WebFetchTool::new(cfg))])),
            ] {
                let contribution = id?;
                ctx.effect("tool contribution", Some(Box::new(move || contribution.dispose())))?;
            }
            Ok(())
        })
    }
}
```

`adapters/tools-todo/src/plugin.rs` 与 `adapters/tools-memory/src/plugin.rs` 同形：
`ORDER = 100`（`todo`，父表追加段）与 `ORDER = 101`（`remember`，追加段末位），
配置在构造期捕获（`Arc<TodoStore>` / `Arc<MemoryStore>` + `SessionSlot`），**`apply` 不读环境变量、不碰配置文件**。

### 1.2 产物二：贡献槽 `ys_tool::ToolSink`（具名服务，按 order 折表）

```rust
// crates/ys-tool/src/contribution.rs
pub struct ToolSink { /* Mutex<Vec<(u64, ToolPlugin)>> + AtomicU64 */ }
pub struct ContributionId(u64);

impl ToolSink {
    pub fn new() -> Self;
    pub fn contribute(&self, plugin: ToolPlugin) -> Result<ContributionId, ToolError>;
    /// 按 `order` 升序、跳过已撤销项。
    pub fn drain_sorted(&self) -> Vec<ToolPlugin>;
    pub fn len(&self) -> usize;
}
impl ContributionId {
    /// 幂等：只移除自己那一项。
    pub fn dispose(self);
}
```

装配期挂载（`apps/ys-agent` 内部，**不是**新的运行期机制）：

```text
App::new()?                                     ← 装配期 App，建完即 shutdown
root.provide_arc::<ToolSink>("tool-sink", sink)
root.plugin(WebToolsPlugin::new(web))           ← 各自 apply 里 contribute + effect(dispose)
root.plugin(TodoPlugin::new(todo.clone()))
root.plugin(MemoryPlugin::new(memory.clone(), slot))
各 fiber.ready().await?                          ← 缺依赖 ⇒ Error::Missing，装配失败
let plugins = sink.drain_sorted();              ← 按 order 升序（含 8 条 basic 内联 + 3 条插件贡献）
sort_plugins(plugins)?                          ← 既有三条校验（重名工具 / 重 order / 重 slot）
... 折平 → retain(allow) → append_parent_tools → build_system_prompt_with_tail → build_agent
app.shutdown().await                            ← 逆序撤销 rag 一切（可测）
```

### 1.3 产物三：`agent-loop` 服务（可被第三方替换，缺省回落 `BasicLoop`）

```rust
// apps/ys-agent/src/agent_loop_service.rs
pub trait AgentLoopFactory: Send + Sync + 'static {
    fn build(&self) -> Box<dyn ys_loop::AgentLoop>;
}

pub struct DefaultAgentLoopFactory;              // build() → Box::new(BasicLoop)
impl ys_plugin::Service for DefaultAgentLoopFactory {
    fn name(&self) -> &str { "agent-loop" }
}
```

装配方：`root.plugin(service_plugin(DefaultAgentLoopFactory))`；
读取方（`build_agent` 内）：`if let Some(f) = app.root().get::<Arc<dyn AgentLoopFactory>>("agent-loop")`
⇒ `.agent_loop(f.build())`；`None` ⇒ 不调 setter，`AgentBuilder` 自身回落 `BasicLoop`
（`crates/ys-runtime/src/builder.rs:81` 的 `unwrap_or_else`）。
**第三方替换 = 用同名服务覆盖那一个 `service_plugin`；`ys-runtime` 面零改动，不依赖 `ys-plugin`。**

### 1.4 用户看到的一次会话

1. 用户启动 `ys-agent`（无任何新命令、无新配置键）。
2. 装配期挂三条 adapter 插件 → 折表 → 系统提示词与工具表**与今天逐字节相同**（`fp_tools` / `fp_parent` 锚不动）。
3. 会话内一切行为不变：`/new` 走 `TodoStore::retarget`（工具持同一 `Arc`），`--resume` / `/resume` 走 `MemoryStore::reopen`。
4. 第三方 crate 加工具：`impl Plugin` + 在装配期把它挂上（`plugin_assembly.rs` 的 `fold_plugin_tools` 里多一个 `root.plugin(...)`）⇒ 工具与 prompt 段自动进表。
5. 纠错路径：登记名字拼错 / 服务未提供 ⇒ 装配期 `BuildError`（点名缺失名单），不静默少工具。
6. **绕过新能力的兜底路径**：不用插件也能干活 —— `toolset.rs` 的 `builtin_plugins_from` 仍是 8 条基础工具的真值；`root.provide("tool-sink", sink)` 直接提供等价。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 卸载 = **装配期契约**，不做运行期热卸 | `Agent.registry` / `system_prompt` build 时固定；运行期改工具表即撞 prompt cache（每轮 ~9,000 token） |
| **D2** | 工具回收走**具名服务 `ToolSink`**，不等 M3 的枚举 API | `Context::get::<T>(name)` 已够用；顺序由插件自报的 `order` 常量给，不由容器迭代序给 |
| **D3** | adapter **`impl Plugin`**（各自加 `ys-plugin` 依赖） | 依赖方向合规（adapter 在 `ys-tool` 之上），`ys-plugin` 零 `ys-*` 不破 |
| **D4** | `agent-loop` 作 `service_plugin`，解析放 **app 侧**；`ys-runtime` **不依赖** `ys-plugin`，`App` 不进 `AgentBuilder` | 只在 `apps/ys-agent` 读 `get::<Arc<dyn AgentLoopFactory>>("agent-loop")`，`None` ⇒ 不设 setter ⇒ builder 自身回落 `BasicLoop` |
| **D5** | 前缀字节不变靠**三条同时成立**：同一 `sort_plugins` 代码路径 / `order` 编译期常量 / `tool_prompts` 与 `with_prompt_declaration` 留在 app 侧不动 | 既有 `prefix_fingerprint_is_anchored_and_stable` 一字不改；新增一条两台产地的字节等价断言 |

## 2. 模块划分与落点

```mermaid
graph TD
  A[tools-web/todo/memory<br/>impl Plugin] -->|contribute ToolPlugin| S[ys-tool::ToolSink]
  B[ys-agent::assembly<br/>装配期 App] -->|provide_arc / plugin / ready| S
  S -->|drain_sorted + sort_plugins| T[ys-agent::toolset<br/>折表 → assemble_tools]
  T --> R[ys-agent::build_agent]
  L[ys-agent::DefaultAgentLoopFactory<br/>service_plugin] -->|"agent-loop" 服务| R
  T --> V[ys-runtime::AgentBuilder]
  R --> V
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `ys-tool::contribution` | `ToolSink` 贡献槽 + `ContributionId`（幂等 dispose）；按 `order` 折表 | 新 | `crates/ys-tool/src/contribution.rs` |
| `tools-web::plugin` | `WebToolsPlugin { config: WebConfig }`，`ORDER_SEARCH=9` / `ORDER_FETCH=10`，`impl Plugin` | 新 | `adapters/tools-web/src/plugin.rs` |
| `tools-todo::plugin` | `TodoPlugin { store }`，`ORDER=100`，`impl Plugin` | 新 | `adapters/tools-todo/src/plugin.rs` |
| `tools-memory::plugin` | `MemoryPlugin { store, session }`，`ORDER=101`，`impl Plugin` | 新 | `adapters/tools-memory/src/plugin.rs` |
| `ys-agent::agent_loop_service` | `AgentLoopFactory` trait + `DefaultAgentLoopFactory`（`name()=="agent-loop"`）+ 读取 helper | 新 | `apps/ys-agent/src/agent_loop_service.rs` |
| `ys-agent::toolset` | `builtin_plugins_from` 保留 8 条基础；`assemble_tools` 改读贡献槽折出的表；`EXPECTED_ORDER_FOR_TESTS` 一字不改 | 改 | `apps/ys-agent/src/toolset.rs:37,168,201` |
| `ys-agent::assembly` | `build_role` 建 `App` → provide 槽 → 挂三插件（+ loop 服务）→ `ready().await` → 折表 → 既有后续；末尾 `app.shutdown().await` | 改 | `apps/ys-agent/src/assembly.rs:284` |
| `ys-agent::main` | `build_agent` 多收一个 `Option<&Arc<dyn AgentLoopFactory>>`；装配期建 `App` 的位置在 `rt` 之后（见 §6 风险） | 改 | `apps/ys-agent/src/main.rs:1281,3858` |
| `ys-runtime` | **不改**（`AgentBuilder::agent_loop` 已存在；`loop_impl: Option` 的 `None` 即回落） | 不改 | `crates/ys-runtime/src/builder.rs:10,61` |
| `ys-plugin` | **不改**（零 `ys-*` 依赖保持） | 不改 | — |
| `ys-core` / `ys-event` / `ys-protocol` | **不改**（零 tokio 保持） | 不改 | — |

**依赖方向**：`ys-tool`（`ToolSink`）← `adapter`（`impl Plugin`，新增 `ys-plugin`）← `app`。
`ys-runtime` 不出现 `ys-plugin`；`ys-plugin` 仍零 `ys-*`。

## 3. 关键数据流

```
AgentFactory::build_role(workspace, role)
  1. app = App::new()?                       ← 需要在 tokio runtime 上下文里（fiber refresh 用 tokio::spawn）
  2. sink = Arc::new(ToolSink::new())
     app.root().provide_arc::<ToolSink>("tool-sink", sink.clone())?
     app.root().plugin(WebToolsPlugin::new(self.web.clone()))?      → fiber state → ready().await?
     app.root().plugin(TodoPlugin::new(self.todo.clone()))?         → ready().await?
     app.root().plugin(MemoryPlugin::new(mem, self.session.clone()))? → ready().await?
     ✗ 任一 ready() Err ⇒ BuildError::PluginFailed（点名插件与原因），不降级
  3. plugins = sink.drain_sorted()             ← 按 order 升序
     plugins += 8 条 basic 内联 ToolPlugin（order 0..8）
     plugins = sort_plugins(plugins)?           ← 既有三条校验（重名工具/重 order/重 slot）
     ✗ 校验失败 ⇒ BuildError::ToolRegistry
  4. tools = plugins.flat_map(tools) → retain(allow)   ← 与今天同一条路径
  5. child_prompt / build_subagent_setup / append_parent_tools（todo+remember 仍由插件贡献的 order 100/101 落位）
  6. app.shutdown().await                     ← 逆序撤销；装配期 App 用完即弃（不交给 Agent）
  7. build_agent(system_prompt, ws, tools, limits, loop_factory)
```

**失败分支**：缺依赖 ⇒ `fiber.ready()` 返 `Err(Missing)` ⇒ `BuildError` 并点名；
服务未提供（`tool-sink` 忘了 provide）⇒ 插件 `apply` 返 `Err(Missing)` ⇒ 同上；
拼错服务名 / 插件未挂 ⇒ `ready()` 返 `Err(Missing)` ⇒ `BuildError`（不静默少工具）。

## 4. 有界性与可测不变量

- **M1 · 前缀字节不变**：折表后的 11 元 tools JSON 与父表 17 元 JSON 逐字节等于今天。
  变异靶：改 `WebToolsPlugin::ORDER_SEARCH` 或漏一条贡献 ⇒ `prefix_fingerprint_is_anchored_and_stable` 红。
- **M2 · 两台产地等价**：`builtin_plugins()`（旧字面量路径，测试保留）与插件折表路径产出同一 `Vec<ToolSpec>` JSON。
  变异靶：只改一侧的工具构造参数 ⇒ 新增等价断言红。
- **M3 · 卸载即消失 + 逆序撤销**：装配期 `fiber.dispose()` 后 `sink.drain_sorted()` 不再含该插件贡献，`expand_guidelines` 输出空。
  变异靶：`ctx.effect("tool contribution", ...)` 删掉 ⇒ dispose 后贡献仍在 ⇒ 用例红。
- **M4 · `ContributionId::dispose` 幂等/精准**：重复 dispose 只移除自己那项，不动别人的。
  变异靶：`dispose` 改成 `clear()` ⇒ 相邻贡献消失 ⇒ 用例红。
- **M5 · `agent-loop` 服务可替换**：第三方 `AgentLoopFactory` 挂同名服务 ⇒ `run_turn` 走它；无服务 ⇒ `BasicLoop`。
  变异靶：读取处改成恒 `Box::new(BasicLoop)` ⇒ 替换用例红；删掉「有值就 setter」⇒ 同用例红。
- **M6 · 装配期失败不降级**：缺依赖/缺槽 ⇒ `BuildError`（不是安静地少几个工具）。
  变异靶：`ready()` 返回值 `let _ =` 丢弃 ⇒ 缺依赖用例仍能建出 Agent ⇒ 用例红。
- **M7 · 既有语义不回归**：`/new`（`TodoStore::retarget`）、`--resume`（`MemoryStore::reopen`）、`build_role(ws,None)==build(ws)` 逐字节。
  变异靶：`TodoPlugin` 里改持新建的 `TodoStore` 副本 ⇒ `/new` 用例红。

## 5. 成本基线

| 形态 | 每会话 | 每轮 | 依据 |
|---|---|---|---|
| 选中：装配期 `App` 一次（每 `build_role`） | 1 次 `App::new()`（<10 KB 估算） | **0** | 折表只在装配期；`run_turn` 仍读 `RuntimeContext` 具名字段（`crates/ys-component/src/context.rs:12`） |
| 被否：运行期换工具表 | — | **每次工具面变动废掉整段前缀 ≈ +9,000 token** | 缓存经济学（ADR-0021，`tools → system → messages` 分级） |

**装配期一次 `ToolSink` + 3 fiber 的成本**：3 次 `tokio::spawn` + 一次 `Mutex`
（都在启动期，估算 < 1 ms）；`build_role` 在 `/resume` 换工作区时会再跑一次
（`apps/ys-agent/src/app_loop.rs:1624,1688` 两处），总量与今天同量级。

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| **`ctx.plugin` 需 tokio runtime**（实测 panic：`fiber.rs:189` `there is no reactor running`）；`build_role` 在 `rt` 创建之前（`main.rs:3720` < `:3840`）；`assembly.rs` 约 30 处测试调 `build`/`build_role` | 大：装配点得挪位置 | 把 `App` 放进 `build_role` | **已定**：`build_role` 保持同步且签名不变；建 `App` + 挂插件 + 折表放到 `rt` 之后的一步（`main.rs:3858` 一带），折好的 `Vec<ToolPlugin>` 作参数传入 |
| 前缀字节漂移 | 高（每轮 ~9,000 token） | order 常量改动 / 贡献顺序变 / prompt 段移位 | M1+ M2 双锚：`prefix_fingerprint_is_anchored_and_stable` 一字不改 + 两台产地等价断言 |
| `ToolSink` 是新的装配期机制（非内核能力） | 中（概念数 +1） | 读者以为它是运行期服务 | 文档写死「`ToolSink` 只在装配期存在；运行期不卸载」；`ys-tool` 的模块头一行 |
| adapter 各加 `ys-plugin` 依赖 | 低 | `ys-plugin` 若反向依赖 `ys-*` | 已写死「零 `ys-*` 依赖」并有 `cargo tree` 校验 |
| `todo`/`remember` 在父表追加段（`assembly.rs:342`）而非 11 元基础表 | 中（位置插错即破前缀） | 把两条插件贡献塞进基础 8 条 | `order` 常量 100/101 + `EXPECTED_ORDER_FOR_TESTS` 双真值 + `parent_json.starts_with` 锚 |
| `App` 生命周期与 `AgentFactory` 的 `Arc` 共享 | 低 | 每 `build_role` 新建 `App` 但 `ToolSink` 复用 | 每次 `build_role` 新建 `sink` + `App`，用完 `shutdown`；`Arc` 共享的是 `TodoStore`/`MemoryStore`（跨 `/new` 需要） |

**动手前必须验证的一条（已实测，2026-12-21）**：`App::new()` 不要求 runtime（只建表 + 根 fiber），
但 `ctx.plugin(...)` ⇒ `fiber.refresh()` ⇒ `tokio::spawn`（`crates/ys-plugin/src/fiber.rs:189`）**要求调用方在 tokio runtime 上下文内**：
无 runtime 时实测 panick —— `there is no reactor running, must be called from the context of a Tokio 1.x runtime`（`fiber.rs:189:25`）。
⇒ **定论**：`build_role`（`main.rs:3720`，早于 `:3840` 的 `rt`）**不得**建 `App`/挂插件。
**落点改为**：保持 `build_role` 同步且签名不变；新增一个在 `rt` 之后的编排步（`main.rs:3858` 一带，`assemble_startup` 之前）
完成「建 `App` → provide 槽 → 挂三插件 → `ready().await` → 折出 `Vec<ToolPlugin>` → `shutdown().await`」，
把折好的表作为参数传入 `build_role`（或先在异步里算好、再传给同步的 `build_role`）。
`/resume` 换工作区的两处调用（`app_loop.rs:1624,1688`）也要跟同一形态（运行期已在 runtime 内，可直接 `.await`）。

## 7. 测试矩阵

| 层 | 用例 | 变异靶 |
|---|---|---|
| 回归护栏 | `prefix_fingerprint_is_anchored_and_stable`（一字不改）仍绿 | M1 |
| 单元 | `plugin_fold_matches_builtin_bytes`：旧字面量表 vs 插件折表逐字节相等 | M2 |
| 单元 | `disposing_plugin_removes_its_tool_contribution`：`fiber.dispose()` 后 `drain_sorted()` 不含它、`expand_guidelines` 空 | M3 |
| 单元 | `contribution_dispose_is_idempotent_and_targeted`：重复 dispose / 只摘自己 | M4 |
| 集成 | `agent_loop_service_can_be_replaced_by_third_party`：替换 `agent-loop` 服务后 `run_turn` 走它 | M5 |
| 集成 | `missing_plugin_dependency_fails_assembly`：`Inject::require("nope")` ⇒ `BuildError` 点名 | M6 |
| 集成 | `new_and_resume_do_not_regress`：`/new` → `retarget`、`--resume` → `reopen` | M7 |
| 集成 | `adding_a_tool_is_one_line`：往折表加一条声明 ⇒ 工具进表、prompt 段随之渲染 | M2 |

## 8. 决策与否决理由

### 三候选与取舍

| 候选 | 一句话形态 | 采纳/否决 |
|---|---|---|
| **甲 最小复杂度** | adapter 只导出 `fn tool_plugins(...) -> Vec<ToolPlugin>`（**不 `impl Plugin`**），`ys-plugin` 只在装配期跑一次 `App` 校验 `agent-loop` 服务 | **部分采纳**：装配期契约、`App` 用完即弃、`prefix` 三锁 |
| **乙 可扩展优先** | adapter `impl Plugin`，各 provide `tool-plugin:<name>`，装配方持**静态名单**按名 `expect` 取回 | **部分采纳**：adapter `impl Plugin`、配置构造期捕获、静态名单；**否决**「按名字字符串取回」（无编译期校验、拼错只在运行期暴露）与「`build_tools*` 转异步」（波及 58 处） |
| **丙 前缀稳定优先** | `ys-tool::ToolSink` 贡献槽 + `ContributionId`（幂等 dispose）+ 按 `order` 折表；`agent-loop` 作 `AgentLoopFactory` 服务 | **采纳为主**：贡献槽让「谁贡献的」可精确撤销、`order` 仍编译期常量、`agent-loop` 用工厂 trait 避免 `Box<dyn>` 不可 downcast |

**否决「运行期热卸」**：`Agent.registry` 与 `system_prompt` 都是 build 时固定的
（`crates/ys-runtime/src/agent.rs:53`、`crates/ys-agent/src/assembly.rs:256-270`）；
运行期改工具表 ⇒ 前缀失效 ⇒ 每轮 +9,000 token（ADR-0021 的缓存经济学）。
可观察到：一个在会话中删工具的插件，从下一轮起每轮多付 ~9,000 token。

**否决「`ys-runtime` 依赖 `ys-plugin` / `AgentBuilder` 拿 `App`」**：
`ys-runtime` 是组装 facade，`Agent` 必须无状态（ADR-0010）；把 `App` 塞进 builder 等于把
「装配期容器」带进运行时热路径。可观察到：`crates/ys-runtime/src/agent.rs:52` 的
`Agent` 会多一个 `App` 字段，`run_turn` 的每轮路径多一次容器借用。

**否决「按名字字符串 `tool-plugin:<name>` 取回」（候选乙）**：
名字在 adapter 与装配方两处手写、无编译期校验（`Context::get` 返回 `Option`），拼错只在运行期 `expect` 暴露。
可观察到：重命名一个工具要同时改两处字符串，漏一处即 `Missing`。
`ToolSink` 用类型化服务（`get::<ToolSink>("tool-sink")`）+ 编译期常量 `order`，保留类型安全。

**否决「`build_tools*` 转异步」（候选乙）**：
58 处 `build_tools*` 调用点、约 30 处 `build`/`build_role` 调用点都要加 `.await`（含 20+ 测试）。
可观察到：`apps/ys-agent/src/toolset.rs` 的 `pub fn build_tools(...)` 会改签名，
波及 `assembly.rs` / `main.rs` / 子 agent 子表 / 50+ 测试。

## 9. 明确不做

- 不做运行期卸载 / 工具面热更新 —— 撞 prompt cache（ADR-0021）。
- 不做 `RegistryService` / `isolate` / `parallel`/`serial` 分发 —— M3。
- 不做配置驱动插件组合（YAML/TOML 决定挂哪些） —— M4；本轮静态编译期登记。
- 不做 `tools-basic` 的 8 条 + `subagent`/`background` 工具插件化 —— M2 只迁 `tools-web`/`tools-todo`/`tools-memory`。
- 不写新 ADR supersede ADR-0021 决策 3 —— M2 **实现完成后**再写（见 TODO）。

## 10. 若将来要动，接口在哪

| 后续 | 做什么 | 为什么现在不改既有签名 |
|---|---|---|
| M3 | `RegistryService`（枚举 fiber/服务）⇒ `ToolSink` 可退回内核自举服务；`isolate` 生效 | `ToolSink` 现在是 `ys-tool` 具名值服务；换实现不动 adapter 的 `impl Plugin` |
| M4 | 配置驱动：读配置决定 `root.plugin(...)` 集合 | 装配期挂载点就是 `assembly.rs` 那几行；加一个配置解析层即可 |
| 更多 adapter 迁入 | 照抄 `WebToolsPlugin` 形状（`ORDER` 常量 + 构造期捕获配置 + `context` 里 contribute + effect） | 不动内核 |

## 11. 相关文档

- [`../plugin-kernel/context.md`](../plugin-kernel/context.md) — 已定约束与 M1–M4 里程碑（M2 原文）
- [`../plugin-kernel/design.md`](../plugin-kernel/design.md) — M1 内核设计（§10 M2 迁移行）
- [`../plugin-kernel/review.md`](../plugin-kernel/review.md) — M1 质量分析
- `../../design-final/plugin-kernel.md` — M1 + M1.5 as-built
- [`../../adr/0082-plugin-kernel-minimal-cordis.md`](../../adr/0082-plugin-kernel-minimal-cordis.md)
- [`../../adr/0021-plugin-seam-without-hook-system.md`](../../adr/0021-plugin-seam-without-hook-system.md) — M2 做完后 supersede 决策 3
