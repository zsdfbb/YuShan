# plugin-kernel — 架构上下文

## 概述

把 Cordis（`tmp/cordis` / `tmp/cordis-rust`，deepseek-harness 的插件地基）的最小核心语义引入本仓：
**插件向共享上下文提供具名服务并声明依赖，注册是可逆副作用，事件按类型化契约分发**——
让 ys-* 组件与第三方 crate 从「手改装配代码」变成「声明一个插件」。

## 现有架构

### 模块边界

- **核心层**（零 tokio）：`ys-core`（词汇）→ `ys-event`（事件枚举 + 推式出口）/ `ys-model` / `ys-tool` / `ys-session` / `ys-protocol`。
- **运行时层**：`ys-component`（`RuntimeContext` 具名引用容器）→ `ys-loop`（`AgentLoop` / `BasicLoop`）→ `ys-runtime`（`AgentBuilder` 装配）。
- **接线层**：`ys-wiring`（会话、有界信道、目录视图）。
- **适配器**：`model-openai-compatible`、`tools-basic`、`tools-memory`、`tools-todo`、`tools-web`。
- **应用**：`ys-agent`（`assembly::AgentFactory` + `toolset::builtin_plugins` 手写装配）、`ys-weixin-channel`。

### 核心抽象

- `ys_component::RuntimeContext` —— **具名字段**而非服务查找：`model` / `registry` / `session` / `events` / `limits` / `approval` / `boundary` / `subagent`，字段类型是不可替换的 `&dyn`（或 `Arc<dyn>`）。
- `ys_tool::ToolPlugin`（`crates/ys-tool/src/plugin.rs:11`，ADR-0021）—— 唯一的既有装配缝：`order: u16` + `tools` + `prompts`，`sort_plugins` 校验重名/重序。
- `ys_runtime::AgentBuilder` —— `tools` / `limits` / `approval` / `system_prompt` / `working_dir`；`loop_impl` 字段存在但**无 setter**（永远是 `BasicLoop`）。
- `ys_loop::AgentLoop` —— 可替换 Loop trait，但装配不可达。
- `ys_tool::Summarizer`（`crates/ys-tool/src/summarizer.rs:6`）—— 由 `basic.rs:957` 内部构造 `ModelSummarizer`，第三方不可达。
- `ys_protocol::BoundarySource` —— 由 `app_loop.rs:2163` 内部构造 `QueueBoundarySource`，写死（且每回合必须新建，ADR-0013）。
- `ys_event::EventSink` —— 推式出口，单一消费者；`ApprovalHandler` 同样是单例槽，装第二个覆盖第一个。

### 关键数据流

`AgentFactory::build` → 收集 `ToolPlugin` → `AgentBuilder::tool(s)` → `ToolRegistry::build`；
每回合 `BasicLoop::run_turn(&mut RuntimeContext)` 读 `ctx.model / registry / session / events / approval / subagent`。
插件目前**只能贡献工具与 prompt 文本**，其余五条缝（approval / observer / summarizer / boundary / loop）全靠 app 侧硬编码。

### 外部依赖（参考实现）

| 依赖 | 用途 | 版本 | 备注 |
|------|------|------|------|
| `tmp/cordis`（TS） | 原版语义基准 | — | `Context` / `Fiber` / `EventBus` / `Service` / loader |
| `tmp/cordis-rust` | Rust 移植对照 | 0.2.1 (`cordis-harness`) | 3,530 行：context/events/fiber/effect/registry/service/error/logger，27 项测试 |
| `tmp/deepseek-harness` | 全插件化的产品形态佐证 | — | `packages/core` 全部以 `ctx.<key>` 服务形态挂载，bundle 组合 |

## 约束

- **依赖方向单向**：`ys-core` ← 组件接口 ← loop/runtime ← 适配器 ← app；`ys-core`/`ys-event`/`ys-protocol` **不得有任何 tokio 依赖**（直接与间接）。新插件内核若依赖 tokio，不能放这三个 crate。
- **不跨动态库边界传 Rust trait object / Tokio 类型**：全 crate 静态编译，插件只能**编译期装配**（`cargo add` + 一行登记）；`inventory`/`linkme` 式链接期注册**已被 ADR-0021 拒绝**（链接器序不确定 ⇒ 毁 prompt 缓存前缀）。
- **工具面恒定 / 前缀字节稳定**：`ToolPlugin.order`、`GuidelineBlock.slot` 必须是编译期常量；`toolset.rs` 的 `prefix_fingerprint_is_anchored_and_stable` 已钉字节锚点。任何引入「运行期决定工具列表」的机制（含 cordis 式动态服务发现）都直接撞缓存经济学（每轮 ~9,000 token / 52× 代价）。
- **四条控制流不统一**（notes.md ③）：steer/abort 走 `Boundary` 消息通道，压缩在 `ys-loop`，follow-up 在 `app_loop`；跨层统一会构成依赖环（`ys-component → ys-loop → ys-component`）。
- **Agent 无状态**（ADR-0010）：会话/配置/历史归接线器。插件**提供能力，不接管状态**（`Session`/`Model` 归 `ys-wiring`）。
- **`BoundarySource` 每回合必须新建**（ADR-0013）：不能作为插件持有的单例服务。
- **注释一行上限 / 函数 ≤100 代码行 / 文档中文**：`scripts/lint-fn-length.py` + `scripts/audit.py comments`。
- **演进**：ADR-0021 已定「缝开在装配层、不建 hook 系统、不引入 `details`」；ADR-0014 门槛是「等**第二个真实消费者**」。本需求若引入服务容器/事件总线，须显式处理与这两条的关系。
- **组织**：单人维护；`docs/TODO.md` 当前为空（无未完成台账）。

## 需求范围

### 范围内

- 一个「最小 cordis 内核」：具名服务容器（`provide/get/expect`）、`inject` 依赖声明与就绪唤醒、可逆副作用（`effect`/`Disposer`）、类型化事件分发（至少 `emit` + 一种拦截形态）。
- 用它表达本仓已有的**五条缝**（工具 / approval / observer / summarizer / loop）的装配，取代手写 `vec!` 与单例槽。
- 零行为变化：既有 `toolset.rs` 装配、prompt 前缀字节、测试全绿。

### 范围外（明确不做的）

- 动态库加载 / HMR / loader 插件 / 配置热重载（与静态装配约束冲突）。
- MCP 式运行期工具发现（毁缓存前缀）。
- 建通用 hook 系统 / 11 点 HookMap（ADR-0014 维持）。
- `ToolResult.details`（ADR-0021 决策 2）。
- 统一四条控制流 / 让插件持有 `BoundarySource` 单例。
- 多租户/沙箱/权限（上层项目责任）。

### 关键场景

- **场景 1（第三方加工具）**：外部 crate 只依赖 `ys-tool`（或新内核 crate），导出一个 `Plugin`；装配方在 `toolset.rs` 加一行 `plugins()` 条目，工具与 prompt 自动进表，`prefix_fingerprint` 不变。
- **场景 2（替换 loop）**：`AgentBuilder::plugin(LoopPlugin)` 让第三方 `AgentLoop` 可达，兑现 `design.md` §2「Loop 可以替换」。
- **场景 3（组合器）**：两个 `ApprovalHandler` 插件按 `order` 串成链（一票否决），不改 `ApprovalHandler` trait 签名。
- **场景 4（依赖唤醒）**：插件声明 `inject = ["tools"]`，只在该服务就绪后 `apply`；服务撤销则插件逆序卸载。
- **场景 5（最小内核自证）**：用新内核重写一遍 cordis-rust 的 quickstart，语义（依赖顺序、逆序撤销、waterfall 短路）一致。

## 未澄清问题

- [x] **形态选择**：**A** —— 新建 `crates/ys-plugin`（最小 cordis 内核：`Context` 服务容器 + `inject` 依赖唤醒 + 可逆副作用 + 类型化事件），移植 `tmp/cordis-rust` 语义（用户 2026-12-19 定）。
- [x] **动态支持的含义**：**先不做动态插件**，本轮只做静态装配；dsh 的 loader/HMR 对照与本仓对应物记录在 §8（用户 2026-12-19 定）。
- [x] **自改进 / 知识积累 / 优化**：内核只给挂载点；自改进回路不进第一阶段，边界见 §7（用户 2026-12-19 定）。
- [x] **工具调用方式**：cordis 不改调用方式；工具查找器 / PTC 是另一个产品决策，不在内核范围（用户 2026-12-19 讨论）。
- [ ] **触发消费者**（待用户确认）：建议用「把现有 adapter crate（`tools-web`/`tools-todo`/`tools-memory`）改造成插件」+「第二个 channel」作验收，见 §3。
- [ ] **与既有 ADR 的关系**（待用户确认）：建议 `ToolPlugin` 先并存、迁移完成后由新 ADR supersede；`RuntimeContext` 具名字段保留（容器只在装配期用），见 §4。
- [ ] **内核放哪个 crate**（待用户确认）：建议新 crate `crates/ys-plugin`，**零 ys-* 内部依赖**、可独立发布；tokio 依赖允许（只限 `ys-core`/`ys-event`/`ys-protocol` 零 tokio），见 §5。
- [ ] **规模与验收**（待用户确认）：建议第一阶段 ~1,200 行 + 5 条验收锚点，见 §6。
- [ ] **内核首阶段的 API 形状与取舍**（待 arch-design 裁定）：`provide/get` 用 `TypeId` 存储 `Arc<dyn Any>` 还是泛型；`isolate` / `parallel` / `serial` / 日志服务是否首期要；tokio 运行时依赖是否允许；事件命名空间与契约。

## 定型建议（arch-explore 给出，待用户确认）

### 1. 「动态支持」的边界：配置驱动 + 进程外，不做 dylib

「动态接入新 channel/工具」有三种形态，本仓约束下只有前两种可做：

| 形态 | 可行性 | 落点 |
|---|---|---|
| **配置驱动插件图**（编译期已含插件，运行时按配置决定挂哪些、给什么配置；可整棵 fiber 树 reload） | ✅ 直接继承 cordis 语义 | `ys-plugin` + app 侧的 loader（读配置 → 决定 `ctx.plugin(...)` 集合） |
| **进程外插件**（子进程 + stdio JSON 协议；工具/channel 作为外部进程接入） | ✅ 已有先例：`ys-weixin-channel` 就是经 `ys-agent --json` 外挂 | 新增 `ys-plugin-remote`（后做）把外部进程包成 `Tool`/`EventSink`/channel |
| **动态库 / HMR**（加载 `.so`/`.dylib` 换代码） | ❌ Rust ABI 不稳定 + AGENTS.md 明令「不跨动态库边界传 trait object、Tokio 类型」 | 不做，用 ADR 写死这条边界 |

**建议**：本轮只把**内核**建起来（`ys-plugin`），并把「挂哪些插件」的开关留成配置输入；进程外插件协议留到下一轮（先把 `Tool`/`channel` 的进程边界契约定义清楚）。这样「动态」的收益立刻可得（改配置换组合），又不碰硬约束。

### 2. 依赖方向与 tokio

```
ys-core / ys-event / ys-protocol   （零 tokio，不变）
        ↑
ys-plugin（新，零内部依赖、可独立发布；允许 tokio）
        ↑
ys-component（RuntimeContext 形状不变）
        ↑
ys-runtime / ys-wiring / adapters / apps
```

插件内核**不 import 任何 ys-* 类型**（只提供 `Context` / `Plugin` / `Disposer` / `EventBus` 的泛型容器 + 类型化事件 key），业务能力由插件用 `provide::<T>(name, …)` 注入具体类型 —— 这样它独立可发布，且不引入依赖环。

### 3. 触发消费者（避免撞 ADR-0014 的「零消费者」门槛）

建议用**已有真实能力**做第一批迁移，而不是等假想第三方：
1. `tools-web` / `tools-todo` / `tools-memory` 改成 `Plugin`（它们本就是独立 crate，改动机械）—— 验收「加一个工具只改一行登记」。
2. 第二个 channel（微信已存在，把它作为插件形态的第一个 channel）—— 验收「换 channel = 换插件」。
3. 顺手补两条可达性：`Summarizer` 上 `RuntimeContext`、`AgentBuilder::agent_loop`（notes.md ④ P1.5，极便宜，兑现设计文档承诺）。

### 4. 与 ADR-0014 / 0021 的关系

- **不建通用 hook 系统**：维持 ADR-0014；`ys-plugin` 的事件总线是「观察 + 装配期可逆副作用」，**不等于** 回合内控制流 Hook。是否将来把 `EventBus` 的 waterfall 用作请求拦截，留待新 ADR 单独裁定。
- **保留 `RuntimeContext` 具名字段**：容器只在**装配期**解决依赖（拿不到服务就装配失败），运行期仍把 `&dyn Model` / `&ToolRegistry` 作为具名字段传进 `BasicLoop`。这样 `BasicLoop` 热路径零改动、类型安全与零 tokio 边界不变，也避免依赖环。
- **`ToolPlugin` 先并存**：`ys-plugin` 落地后，把 `ToolPlugin` 表达成「一个内建插件」（适配器），等全部迁移完成再写 ADR supersede ADR-0021 决策 3；迁移期间保持 `prefix_fingerprint_is_anchored_and_stable` 绿。
- **`BoundarySource` 仍不入服务**：每回合新建（ADR-0013）；若要暴露，也只暴露工厂函数而非实例。

### 5. 内核放哪

新 crate `crates/ys-plugin`（不进 `ys-component`）：`ys-component` 已承载运行时数据形状，把通用插件机制塞进去会混淆「装配机制」与「运行时上下文」两件事，也让内核无法独立发布。

### 5.1 分步：第一步只建 cordis 插件 crate 机制（用户 2026-12-19 定）

**第一步（唯一目标）**：把 `crates/ys-plugin` 这个最小 cordis 内核建起来，并用它自己的测试自证：服务容器、`inject` 依赖唤醒、可逆副作用与逆序撤销、类型化事件（`emit` + `waterfall`）。**不迁移任何 adapter / app 代码**，不动 `ys-core`/`ys-component` 形状、不动 prompt 前缀字节。

**第二步及以后（已记录，暂不做）**：
- `agent-loop` 本身是一个插件（用户 2026-12-19 追加）：
  - ① 插件 `provide("agent-loop", BasicLoop)` → `AgentBuilder` 在 build 时解析，缺省回退 `BasicLoop`；
  - ② 补 `AgentBuilder::agent_loop(...)` setter（今天 `builder.rs:24` 声明 `loop_impl` 但无 setter —— notes.md ④ P1.5，修文档背离）；
  - ③ 第三方插件可 `provide` 自己的 `AgentLoop` 实现 ⇒ 场景 2「替换 loop」达成；
  - 约束：`AgentLoop` trait 不能跨动态库边界，且 `ys-loop` 依赖 tokio ⇒ `ys-plugin` 若承载 loop 服务就必须允许 tokio，不能放零 tokio 的 `ys-core`/`ys-event`/`ys-protocol`。
- 第一批迁移：`tools-web` / `tools-todo` / `tools-memory` 改成插件（验收 `prefix_fingerprint` 不变）；第二个 channel；`Summarizer` 上 `RuntimeContext`。
- 动态插件（配置驱动组合 / 进程外，见 §8）排到阶段 2 之后单独立项。

### 6. 规模与验收

- 第一阶段：~1,200 行（context / effect / registry / service / events / fiber 的**最小保真子集**：服务容器、`inject` 唤醒、逆序撤销、`emit` + `waterfall` 两种分发；**isolate 的三处生效**留到第二阶段）。
- 测试：移植 `cordis-rust/tests` 的 lifecycle / intercept / fidelity 三组语义 + 变异测试注入（依赖竞态、逆序撤销、双次 dispose）。
- 验收锚点：
  1. 用 `ys-plugin` 重写 cordis quickstart，行为一致；
  2. `tools-web`/`tools-todo`/`tools-memory` 迁成插件后 `prefix_fingerprint` 字节不变；
  3. 卸载顺序（逆序撤销）与依赖唤醒（先挂消费者、后挂提供者仍正确加载）有专门测试；
  4. 改配置增减插件即可改工具面（且每次启动前缀稳定，不随进程抖动）；
  5. `ys-core`/`ys-event`/`ys-protocol` 无 tokio 依赖不变（`cargo tree` 校验）。

### 7. 自改进 / 知识积累 / 优化（用户 2026-12-19 追加）

用户澄清：「自改进」= **运行期自动改自己的 memory / skill / 配置**，外加**用户习惯总结、经验 skill 总结与优化**；**不含**自改源码或 prompt 字节。

**结论：可以长在插件上，但内核只提供挂载点，不实现自改进回路。**

| 能力 | 落点 | 是不是插件 | 与内核的关系 |
|---|---|---|---|
| 知识积累（memory 条目） | 已有 `adapters/tools-memory` + `remember` 工具 + 回合边界索引注入（ADR-0076） | ✅ 插件（工具 + 注入段 + store） | 用 `effect` 注册，卸载即逆序撤销 |
| 经验 skill 总结 | 写 `SKILL.md` 到 `<cwd>/.yushan/skills` 或 `~/.yushan/skills` | ✅ 插件（提供工具 + 重扫入口） | 需内核/接线器提供可触发的重扫能力 |
| 用户习惯总结 | 新 store（同 memory 形态：外部真值 + 有界注入段）或 memory 的条目类型 | ✅ 插件 | 同上 |
| 优化（换模型/loop/summarizer/审批链/沙箱档位） | 替换具名服务 | ✅ 插件 | 正是 `ys-plugin` 的直接场景 |
| **自改进回路**（观察→提炼候选→验证→采纳/回滚） | 独立编排层（`app_loop` / 未来独立 crate），**不是** `ys-plugin` | ❌ 不是插件 | 消费插件提供的能力；内核只给挂载点 |

**必须写死的边界**：
1. **可自改的面 = 缓存前缀之外**：memory 条目、skill 文件、外部配置。**`system prompt` 字节、工具名/顺序、`ToolPlugin.order` 运行期绝不改**（每轮 ~9,000 token / 52× 代价，ADR-0021）。
2. **skill 扫描时机是今天的真缺口**：`skills::scan` 只在启动期跑一次（`Catalogue` 由 `AgentFactory` 持有）⇒ 运行期总结出 skill 写了盘**本会话看不见**，需新增「重扫 / 重新装载」路径，且不得因工具面变化破前缀。
3. **memory 零新机制**：`remember` 已有 add/revise/retire + 索引按内容哈希决定是否重注，自改进直接复用。
4. **触发时机**：用户习惯 / 经验 skill 的总结只能在回合之间（`app_loop`，Follow-up 桶）或工具内部，不在回合内热路径。
5. **不可逆风险护栏**：写歪会跨会话静默放大（ADR-0076 Q9）⇒ 必须有退役/删除路径，建议默认关闭，且先留审阅窗口再采纳。

**范围调整**：第一阶段内核只保证「插件能注册可逆的工具 + 注入段」（已覆盖 memory 形态）并提供「可触发的重扫」接口；自改进回路排到阶段 2–3，不进第一阶段。

### 8. 动态插件：dsh 怎么做、本仓怎么对应（用户 2026-12-19 追加，**本轮只记录、先不做**）

**dsh 的动态插件是一个 loader 的产品化，不是 ABI 问题**（`tmp/deepseek-harness/vendor/`）：

| 组件 | 职责 | 依赖的前提 |
|---|---|---|
| `@cordisjs/plugin-loader` | 维护 `EntryTree`：条目 `{ id, name（模块 specifier）, config, disabled, group, inject, isolate }`；按 `name` 解析模块并 `import()`，按 config 调用插件；`update` / `remove` 重启或摘掉条目 | 运行期能按字符串加载模块（Node ESM） |
| `@cordisjs/plugin-include` | 把拉 `cordis.yml` / JSON 文件读成条目树，写回时反向同步 `update` | 同上 |
| `@cordisjs/plugin-hmr` | Chokidar 盯文件 → 清 Node 模块缓存 → 只重载受影响的插件子树 | 能清模块缓存重新 `import` |
| `cordis` 的 `Context` / `Proxy` | `ctx.foo` 按**字符串名**解析服务、沿 fiber 链上溯 | 运行期按名查任意类型服务 |

**两个前提 Rust 里都不存在**：模块不能在运行期 `import`，服务不能按字符串名查任意类型。

**本仓的对应物**：
- **组合动态**（等价于 loader + include）：**进程内配置驱动** —— 插件已链接，运行时按配置（YAML / config.json）决定挂哪些、给什么 config，并用 `ys-plugin` 的 effect 逆序卸载。代价：加代码要重编译。
- **进程外插件**（等价于 loader 的「按名字接新模块」）：子进程 + stdio JSON 协议。本仓**已有先例**：`ys-weixin-channel` 经 `ys-agent --json` 接入。不需要 ABI，崩溃隔离。
- **HMR / `.so` 换代码**：❌ 不做（Rust ABI 不稳定 + AGENTS.md 禁跨动态库传 trait object / Tokio 类型）。若将来真做，`docs/design.md` §8 预留的形态是 `ys-plugin-api`（稳定 ABI + 序列化数据）+ `ys-plugin-loader`，只跨 C 函数指针与 JSON，不跨 trait object。

**本轮决定（用户 2026-12-19）**：**先不做动态插件**。第一阶段只建「最小 cordis 内核」（`ys-plugin`）+ 静态装配（编译期确定的插件集），把动态的两种形态（配置驱动组合 / 进程外插件）留作阶段 2 之后单独立项。记录在此以备将来。

### 9. Milestone 规划（2026-12-19 拟定，待评审）

> 原则：上一条 milestone 的验收锚点未绿，不开下一条。M1 是先决——它跑不通，后面没意义。

**M1 —— 内核自证（第一步，已定）**
- 产出：`crates/ys-plugin`（~1,200 行）+ 测试（~600 行）。
- 内容：`Context` 服务容器（`provide/get/expect`）、`Plugin` trait + 闭包插件、`inject` 依赖唤醒、`effect`/`Disposer` 逆序撤销、`EventBus`（`emit` + `waterfall`）。
- 验收：① 移植 `cordis-rust/tests` 的 lifecycle / intercept 语义全绿；② `examples/quickstart` 等价行为一致；③ `cargo tree` 确认 `ys-core`/`ys-event`/`ys-protocol` 仍零 tokio；④ 变异测试（依赖竞态 / 逆序撤销 / 双次 dispose）能变红。
- 约束：不动 `ys-core`/`ys-component` 形状、不迁移任何 adapter/app、不动 prompt 前缀字节。

**M1.5 —— 补齐内核可达性（无消费者，机械）**
- `AgentBuilder::agent_loop(...)` setter（修 `builder.rs:24` 的文档背离）；`Summarizer` 上 `RuntimeContext`；`ApprovalChain` 组合器（不改 trait 签名）。
- 验收：既有测试全绿 + 零行为变化 + `prefix_fingerprint_is_anchored_and_stable` 绿。

**M2 —— 第一批真实迁移（触发消费者）**
- `tools-web` / `tools-todo` / `tools-memory` 表达成 `Plugin`；`toolset.rs` 的装配表改读插件；`agent-loop` 作为服务插件（`provide("agent-loop", BasicLoop)` + 第三方可替换）。
- 验收：① `prefix_fingerprint` 字节不变；② 「加一个工具只改一行登记」有测试；③ 卸载插件后其工具与 prompt 段完全消失（逆序撤销实测）；④ `/new` 与 `--resume` 不回归。
- 决定：做完再写 ADR supersede ADR-0021 决策 3；期间 `ToolPlugin` 并存。

**M3 —— 作用域与高层能力（可选/待定，先不排期）**
- `isolate` 三处生效（服务解析 / 依赖唤醒 / 事件可见）、`parallel` / `serial`、日志服务、`RegistryService` 诊断。
- 依赖：等到有真实的多会话 / 多角色隔离需求再开；无消费者不提前做。

**M4 —— 动态插件（先不做，已记录）**
- 配置驱动组合（等价 loader + include）；进程外插件（stdio JSON，等价按名接入新模块）；`ys-plugin-api` + `ys-plugin-loader`（C ABI + JSON，仅当真需要 dylib）。另立项。

**已排除（不做）**：HMR / `.so` 换代码（ABI + AGENTS.md 禁跨动态库 trait object）、MCP 式运行期工具发现（毁缓存前缀）、通用 hook 系统（ADR-0014）。
