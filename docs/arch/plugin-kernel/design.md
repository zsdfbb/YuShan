# plugin-kernel — 架构设计：`ys-plugin`（按最终形态定型的 M1 内核）

> 产出：`arch-design`（2026-12-19，第二版：按用户意见改为「先定最终形态，再定本次边界」）。
> 输入：[`context.md`](./context.md)（arch-explore，已定结论与 §9 milestone）。
> 决策记录：[ADR-0082](../../adr/0082-plugin-kernel-minimal-cordis.md)。
> 三个候选由三个独立 subagent 在互不可见的条件下产出；本文 §8 记录其取舍。

---

## 1. 做成什么样子

**一句话**：新建一个零 `ys-*` 依赖的 crate `ys-plugin`，它是本仓的**插件内核**——
插件 `inject` 声明它要的服务，框架等这些服务就绪才调它的 `apply`；插件在 `apply` 里
`provide` 的能力、`effect` 注册的清理、`on`/`on_waterfall` 挂的监听器，全部在插件卸载或
依赖消失时**按逆注册顺序自动撤销**。

**这一版设计的原则**：**公开 API 的类型与签名按「最终形态」一次定型**，本次（M1）只实现
其中能验收的最小子集（行为可后补，类型不改）。下面先给最终形态，再划本次边界。

### 1.0 最终形态（目标终点，内核的终局）

`ys-plugin` 最终 = cordis 的最小完整语义（对齐 `tmp/cordis-rust` 的公开面，剔除已裁决不要的）：

| # | 终局能力 | 最终形态的公开面 | 到达 milestone |
|---|---|---|---|
| 1 | 服务容器 | `Context::provide/provide_arc/provide_with_check/get/expect`；键 `(ScopeId, 名字)` + 类型闸门；`get` 只返回提供方 `Active` 的服务 | M1 起 |
| 2 | 依赖驱动生命周期 | `Plugin::inject() -> Inject`；六态 `Pending/Loading/Active/Failed/Unloading/Disposed`；`Fiber::ready().await` / `dispose()` / `missing_dependencies()`；`App::shutdown().await` | M1 起 |
| 3 | 可逆副作用 | `Context::effect(label, cleanup) -> Disposer`（一次性槽、逆序 drain、panic 隔离、双次 no-op）；`EffectGuard`（Drop 即撤销） | M1 起（`EffectGuard` M3） |
| 4 | 类型化事件总线 | `Context::on/on_waterfall/emit/waterfall`；`EventBus` 按**名字**记契约（`DispatchMode` + 负载 `TypeId`）；`Next<T>`；M3 加 `parallel`/`serial` 与同步瀑布 `waterfall_sync` | M1 起（其余 M3） |
| 5 | 作用域隔离 | `Context::isolate(name)`；三处生效（服务解析 / 依赖唤醒 / 事件可见） | M3 |
| 6 | 自举服务 | `RegistryService`（枚举 fiber/服务/挂起）、`logger` 服务、`internal/{plugin,status,service,get,set,dispatch}` 事件 | M3 |
| 7 | 「插件即服务」 | `Service` trait + `service_plugin`（插件 `apply` 里 `provide` 自己并返回 `stop`） | M1 起 |

**不在内核终局里**（已裁决，见 context.md §1/§8）：JS Proxy 属性读取、配置热更新
（`fiber.update`）、HMR/动态库、generator disposer。配置驱动的插件组合（M4）是**app 侧
loader**用内核的 `Context::plugin` 拼出来，不是内核自带 loader。

### 1.1 本次（M1）做到哪 —— 最终形态的差集

**本次定型、本次实现（行为可测）**：

- `App::new() -> Result<Self>`（**本次永远不会返回 `Err`**，`#[expect(clippy::unnecessary_wraps)]` 标出）
  / `root()` / `shutdown().await` / `fiber_states()` / `plugin_names()`
- **根 fiber 存在**（uid 0，`Active`，对齐 `tmp/cordis-rust/src/context.rs:333-335`）：`root.provide` / `root.on` / `root.effect`
  都挂在根 fiber 的效果栈上，`app.shutdown()` 逆序撤销**根上的一切**（与子插件一视同仁）
- `Context::provide` / `get` / `expect` / `plugin` / `plugin_dyn` / `effect` / `on` / `on_waterfall` / `emit` / `waterfall`
- `Plugin` trait（`name` / `inject -> Inject` / `apply -> BoxFuture`）、`FnPlugin` + `fn_plugin`、`Service` + `service_plugin`
  （**`Service::start`/`stop` 默认方法签名本次就定**：`service_plugin` 的 `apply` 走
  `provide` → `start(ctx).await`，卸载时 `stop` 作为一条副作用压栈、逆序执行）
- `Fiber`（`state` / `error` / `missing_dependencies` / `effects` / `ready().await` / `dispose()`）
- `FiberState` 六态、`Inject`、`Disposer`、`EventBus`（名字→契约，两模式）、`Next<T>`、`DispatchMode`（`#[non_exhaustive]`）
- `Error` 全集：`Missing` / `TypeMismatch` / `Duplicate` / `EventModeMismatch` / `EventPayloadMismatch` /
  `InactiveContext` / **`PluginFailed`**（`ready()` 重抛启动错误、生命周期任务 panic 用，`tmp/cordis-rust/src/error.rs:30`）

**本次定型（类型/签名先占好）、本次不实现行为**：

| 形状 | 本次状态 |
|---|---|
| 服务键带 `ScopeId`（恒 `ROOT`） | 类型先定（改键类型要动十来处匹配，值得先占），`isolate` 不暴露 |
| `DispatchMode::Parallel` / `Serial` | 枚举先占（`#[non_exhaustive]`），注册/分发方法 M3 再加 |
| `Inject` 只有 `require` | 后续 config 字段走同一结构体加 builder，签名不动 |
| `EventModeMismatch` / `EventPayloadMismatch` 错误变体 | 错误类型先定，契约校验本次就生效（同名不同型/不同模式报错） |

**两条写死的语义（本次就照此实现）**：

- **`Fiber::ready()` 的等待语义**（实现回填，2026-12-19）：原设计写「单等待者 take 槽」；实现时
  该 take 语义在 `dispose()` 与 `ready()` 并发时会抢同一个槽（`dispose_all` 无法等在途转换），
  故改为 `watch<u64>` 完成计数广播等待 —— **多等待者可并发 `ready()`**，签名不变，更稳。
- **`emit` 的监听器失败：丢弃**（不打印、不进主流程）：M1 无 logger 服务（M3 才有），
  `emit` 的返回 `Ok(())` 不代表监听器成功。

**本次完全不做（M3/M4）**：`isolate` 的三处生效、`parallel`/`serial` 分发、同步瀑布
（`waterfall_sync` / `internal/get|set`）、`RegistryService` / `logger` 服务、
`provide_with_check`、`EffectGuard`、`internal/*` 内置事件。

### 1.2 产物一：`Cargo.toml` 与依赖面

```toml
[package]
name = "ys-plugin"
version.workspace = true
edition.workspace = true
rust-version.workspace = true
license.workspace = true

[dependencies]
tokio = { version = "1", features = ["rt", "sync"] }
thiserror = "2"

[dev-dependencies]
# 保持与 `[dependencies]` 的 feature 并集一致（或为其子集），避免编译单元切换。
tokio = { version = "1", features = ["rt-multi-thread", "macros", "sync", "time", "fs", "io-util"] }
```

**没有任何 `ys-*` 依赖**（独立可发布）。`thiserror` 与本仓其余 crate 同源（`ys-core`/`ys-event`）。
**不预留未用依赖**：`serde`/`serde_json` 等 M4 配置驱动真的用到时再加（新增依赖不改变任何
公开签名，不是返工）；现在加只会多两个无消费者的依赖。**否决**引入 `futures`/`async-trait`：
手写 `Pin<Box<dyn Future>>` 已有先例，少两个依赖。

### 1.3 产物二：调用方开发者写到的最短程序

```rust
use ys_plugin::{fn_plugin, service_plugin, App, Context, Inject, Service};

struct Database { url: String }
impl Service for Database {
    fn name(&self) -> &str { "database" }
}

#[tokio::main]
async fn main() -> ys_plugin::Result<()> {
    let app = App::new()?;
    let root = app.root();

    // 提供者：插件即服务 → 贡献 "database" 服务
    let db_fiber = root.plugin(service_plugin(Database { url: "sqlite:memory".into() }))?;
    db_fiber.ready().await?;

    // 消费者：声明依赖；框架保证它只在 database 就绪后才 apply
    let tools = root.plugin(fn_plugin(
        "tools-registry",
        Inject::require("database"),
        |ctx: Context| async move {
            let db = ctx.expect::<Database>("database")?;
            db.query("select * from tools");              // 依赖已由 inject 保证就绪
            ctx.effect("register tool: bash", None)?;      // 可逆副作用
            Ok(())
        },
    ))?;
    tools.ready().await?;

    app.shutdown().await;                                  // 整棵树（含根上注册的东西）逆序撤销
    Ok(())
}
```

**与 `tmp/cordis-rust` quickstart 的差别**：`fn_plugin` 的第二个参数是 `Inject` 结构体
（而非 `&[&str]`）——见 D2；其余调用序列与语义一致。

### 1.4 产物三：事件——瀑布与观察

**`waterfall`（拦截型：不调 `next` 即短路）**：

```rust
struct AgentRequest { prompt: String, steps: Vec<String> }

ctx.on_waterfall::<AgentRequest, _, _>("agent/request",
    |_ctx, mut req: AgentRequest, next: Next<AgentRequest>| async move {
        req.steps.push("audited".into());
        next.call(req).await                 // 不调 next ⇒ 短路，下游与链尾都不执行
    })?;

let out = root.waterfall("agent/request", req).await?;
```

**`emit`（观察型：触发即忘，不等待）**：

```rust
ctx.on::<SessionEvent, _, _>("session/event", |ctx, ev: Arc<SessionEvent>| async move {
    println!("{}", ev.kind);
    Ok(())
})?;

root.emit("session/event", SessionEvent { kind: "turn/end".into() })?;  // 返回即走
```

事件的**名字绑定契约**：首次注册 `("agent/request", Waterfall, TypeId(AgentRequest))` 即固定；
此后用别的模式或别的负载类型注册同一名字 ⇒ `Error::EventModeMismatch` /
`Error::EventPayloadMismatch`。

### 1.5 用户看到的一次会话（内部组件视角）

1. **调用方开发者**：接一个新能力 = 写一个 `Plugin`（或 `fn_plugin`）→ `root.plugin(p)?`；
   它 `provide` 的每个服务、`effect` 的每个清理都自动挂到 fiber 上，卸载即逆序撤销。
   出错时拿到 `Error` 的变体：`Missing` / `TypeMismatch` / `Duplicate` / `EventModeMismatch` /
   `EventPayloadMismatch` / `InactiveContext`。
2. **维护者**：6 个月后判断对不对 = 跑 `tests/kernel.rs` 的 journal 序列
   （`apply 开始 → provide → 卸载 → 逆序清理`）；状态机是 `FiberState` 六态；
   `Fiber::state()` / `missing_dependencies()` 是诊断入口，不用读实现。
3. **绕过新能力的兜底**：不用插件也能干活 —— `root.provide("x", v)` 直接提供（它挂到**根 fiber**
   的效果栈上），返回的 `Disposer` 可提前撤销；不提前撤则 `app.shutdown()` 逆序撤销。
   `root.on(...)` 同理。

### 1.6 决策摘要

| # | 决策 | 一句话理由 |
|---|---|---|
| **D1** | 服务键 `(ScopeId, 名字)` + 类型闸门（`TypeId` + `type_name`）；一把 `Mutex<HashMap<..>>` | 按最终形态的「名字是身份」定型，M3 的 isolate 只是 `ScopeId` 的生效；热路径不经过容器 |
| **D2** | `Plugin::inject(&self) -> Inject`（结构体，M1 只 `require`） | 签名一次定型；M3 的 isolate/intercept 配置往结构体加字段，trait 不动 |
| **D3** | 生命周期六态 + `inertia` 互斥 + `ready().await`（对齐 cordis-rust） | 最终形态需要；`Unloading`/`Disposed` 本次就可达（同步 dispose 也走这两态） |
| **D4** | `Next<T>` = `Arc<[Handler<T>]>` 快照 + 下标游标（非递归 boxed 闭包） | 分发中途注册/撤销不打断在飞链条 |
| **D5** | `effect` 一次性槽 + fiber 内 `Vec` 逆序 drain + `catch_unwind` + 双次 no-op | 逆序撤销是终局不变量，从第一版就钉住 |
| **D6** | `emit` 同步返回、观察监听器为 async（`Fn(Context, Arc<T>) -> Fut`）；`waterfall` 异步 | 对齐 cordis-rust；事件契约按名字+模式+负载类型 |
| **D7** | 公开 API 按终局定型，行为只实现 M1 可验收的子集；不使用到的行为分支不写 | 「后续只加不改」与「不为无消费者预埋行为」两条同时满足 |

### 1.7 成本一句话

新增约 1,300 行源码 + 约 600 行测试（估算，见 §5），只添 tokio + thiserror 两个已有依赖
（zero new 第三方 crate），零对既有 crate 形状的改动。

---

## 2. 模块划分与落点

```mermaid
graph TD
  root[根 Context] -->|plugin| f1[Fiber: tools-registry]
  root -->|provide| svc[(服务表 (ScopeId,名字) -> Entry)]
  f1 -->|apply 内 provide/effect/on| svc
  f1 -->|apply 内 on| bus[EventBus: 名字→契约 + 监听器]
  root -->|emit/waterfall| bus
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `ys-plugin`（crate） | 插件内核：`App`/`Context`/`Fiber`/`Plugin`/`Service`/`EventBus`/`Disposer`/`Inject` | 新 | `crates/ys-plugin/` |
| `src/lib.rs` | crate 契约（`//!` 不限行）+ `Error`/`Result` + re-export | 新 | `crates/ys-plugin/src/lib.rs` |
| `src/plugin.rs` | `Plugin` trait + `FnPlugin`/`fn_plugin` + `Inject` + `Service`/`service_plugin` | 新 | `crates/ys-plugin/src/plugin.rs` |
| `src/fiber.rs` | `Fiber`/`FiberState`/状态机/inject 唤醒/逆序撤销/`ready`/`dispose` | 新 | `crates/ys-plugin/src/fiber.rs` |
| `src/context.rs` | `App` + `Context`/`ContextInner` + 服务表 + `effect`/`Disposer` | 新 | `crates/ys-plugin/src/context.rs` |
| `src/events.rs` | `EventBus`（名字→契约）、`emit`/`waterfall`、`Next<T>`、`DispatchMode` | 新 | `crates/ys-plugin/src/events.rs` |
| `tests/kernel.rs` | 移植 cordis-rust lifecycle/intercept 的 M1 语义子集 | 新 | `crates/ys-plugin/tests/kernel.rs` |
| 工作区成员 | 加入 `ys-plugin` | 改 | `Cargo.toml:3-23` |

**依赖方向**：`ys-plugin` 不依赖任何 `ys-*`，`ys-*` 中暂无 crate 依赖它（M2 才接）。
与 `ys-core`/`ys-event`/`ys-protocol` 的零 tokio 边界无关——`ys-plugin` 自己的依赖树里允许 tokio。

**为什么不是 `ys-component`**：`ys-component` 已承载 `RuntimeContext` 运行时数据形状；
把「装配机制」塞进去会混淆两件事，且让内核失去独立发布能力（context.md §5）。

---

## 3. 关键数据流

```
App::new() → 空服务表 + 空 fiber 表 + **根 fiber（uid 0，Active）** + 根 Context
  （根 fiber 在表内；root.provide/on/effect 都进它的效果栈，shutdown 撤销它）
  │
  ├─ ctx.plugin(p) ─→ fiber 入表（Pending） ─→ refresh()
  │
  │   refresh：同一 fiber 至多一个转换任务（inertia 槽互斥；在途则不重入）
  │     ├─ 依赖未全就绪 ⇒ 留 Pending（missing_dependencies 可查），返回
  │     └─ 全就绪 ⇒ Loading ⇒ 锁外 spawn(apply)
  │            ├─ apply 返回 Ok ⇒ Active ⇒ notify_provided() ⇒ 唤醒依赖方（再 refresh）
  │            └─ apply 返回 Err ⇒ 置 Unloading ⇒ 逆序 drain 效果栈 + 抹掉它 provide 的服务
  │                                 ⇒ Failed(err) ⇒ 唤醒下游（下游重估为空）
  │
  ├─ ctx.provide(name, v)
  │     ├─ 撞名（同名同 scope 且提供方 Active）⇒ Err(Duplicate)，不动状态
  │     └─ 成功 ⇒ 插表 + 压 cleanup 到调用方 fiber 的效果栈 ⇒ 唤醒实例该生产者
  │
  └─ fiber.dispose() / app.shutdown()
        ├─ 摘 fiber → Unloading → 逆序 drain 效果栈 → 抹掉它 provide 的服务
        ├─ 唤醒依赖它的 fiber（refresh 后失去满足 ⇒ 走同一条 Unloading → Pending 路径）
        └─ Disposed（shutdown 按挂载序 .rev() 逐棵子树）
```

`waterfall(name, v)`：取名字对应监听器的快照 `Arc<[Handler]>` → `Next{idx:0}`；
空表直接返回 `v`；每层不调 `next` 即短路。`emit(name, v)`：空表直接 `Ok(())`；
否则对每个监听器 `spawn`（触发即忘）；监听器失败**丢弃**（M1 无 logger；`Ok(())` 不代表监听器成功）。

**锁序（硬规则，实现必须遵守）**：`services` → `state` → `inertia`。任何路径不得反向；
**`services` 锁在进入 notify / 唤醒之前释放**（`provide` 不得在持 `services` 锁时读 `state` 或碰 `inertia`），
任何锁不得跨 `.await` 持有。这是本设计唯一的真实死锁点（`refresh` 持 `inertia` 再读 `services`）。

---

## 4. 有界性与可测不变量

- **M1 · 逆序撤销 + panic 隔离**：N 个副作用卸载时清理序 == 注册序严格逆序；中间一个清理
  panic 不阻断其余清理。变异靶：去掉 `.rev()` / 去掉 `catch_unwind` ⇒ journal 序列测试红。
- **M2 · 依赖唤醒（先挂消费者后挂提供者）**：消费者 Pending，提供者 `provide` 后自动
  `apply` 并 `Active`；A→B→C 连锁唤醒到不动点。变异靶：把唤醒改成「只扫 Pending 一次」
  ⇒ 连锁测试红。
- **M3 · 双次 dispose 是 no-op**：同一 `Disposer::dispose()` 调两次，清理只跑一次；
  `fiber.dispose()` 重复调用是 no-op。变异靶：槽位改成计数 ⇒ 清理跑两次断言红。
- **M4 · 卸载即依赖失效**：提供方 `dispose` 后依赖它的 fiber 自动卸载（回 `Pending`、副作用
  已逆序跑完）；提供方再次 `provide` 后自动重载。变异靶：删掉 dispose 后的唤醒 ⇒ 下游仍
  `Active` 断言红。
- **M5 · 短路语义**：waterfall 监听器不调 `next.call` 直接返回 ⇒ 下游监听器与链尾默认都不执行。
  变异靶：把 `Next::call` 改成无条件继续 ⇒ 下游被调断言红。
- **M6 · `apply` 失败不残留**：`apply` 中途 `provide` 后返回 `Err`，该服务在 `Failed` 后不可见。
  变异靶：失败路径跳过 drain ⇒ `get` 仍拿到服务的断言红。
- **M7 · 事件契约绑定**：同名同模式换负载类型 / 同名换模式 ⇒ 注册即
  `EventPayloadMismatch` / `EventModeMismatch`。变异靶：去掉契约比较 ⇒ 注册成功的断言红。
- **M8 · shutdown 撤销完整性**：`app.shutdown()` 之后，**根上注册的与所有子 fiber 注册的** `provide` / `on` / `effect`
  全部已撤销（`get` 返回 `None`、监听器不参与分发、清理已跑）；`shutdown` 按挂载序 `.rev()` 含根。
  变异靶：跳过根 fiber 的 drain / 只摘子 fiber ⇒ 断言红。
- **M9 · 锁序**：`services` → `state` → `inertia` 不反向，且 `provide` 在释放 `services` 锁之后才 notify；
  任一锁不跨 `.await` 持有。变异靶：把 `provide` 的 notify 移到 `services` 锁内（或 `refresh` 在持 `inertia`
  时再取 `services` 的超时变体）⇒ 并行 `provide`+`plugin` 测试死锁/超时红。

> **回归护栏（不属于 M1 不变量）**：`prefix_fingerprint_is_anchored_and_stable`（`apps/ys-agent/src/toolset.rs:700`）
> 仍红则说明 M1 偷偷改了工具面或 prompt 字节——它是外部约束，不是本 crate 里能注入变异靶的不变量。

---

## 5. 成本基线（估算）

| 形态 | 源码行 | 测试行 | 依据 |
|---|---|---|---|
| **选中（定型到终局的 M1）** | ~1,300 | ~600 | 候选自估 + 对 cordis-rust 子集统计 |
| 候选甲（纯最小，不定型） | ~810 | ~400 | 候选甲自估 |
| 候选乙（可扩展优先） | ~1,580 | ~600 | 候选乙自估 |
| 候选丙（热路径优先） | ~1,200 | ~600 | 候选丙自估 |

四个候选均不改热路径（`BasicLoop::run_turn` 仍读 `RuntimeContext` 具名字段，`crates/ys-component/src/context.rs:12`），
故不再单列一列。

**容器 `get` 一次**：本方案 ≈ 150–250 ns（一把 `Mutex` + `String` 名 + downcast，估算）；
**但** `get` 只在装配期（`build` / `apply`）调用，`run_turn` 每轮走
`RuntimeContext` 具名字段（`crates/ys-component/src/context.rs:12`）——**不经过容器**，该差异
无可观察收益。**事件 `emit` 一次**：快照 + 每监听器 `spawn`（≈ 300–500 ns/个，估算）。
**常驻内存**：服务表 + fiber 表 + 事件表 < 10 KB（估算）。

> 所有数字为候选自估或按 cordis-rust 规模线性估算，**未实测**；不作为验收门槛。

---

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| **fiber 生命周期竞态**（依赖同时变化 / 卸载中又 provide） | 双重 `apply` 或副作用表竞争 | 多任务并发挂载、dispose 与 refresh 交错 | `inertia` 槽互斥 + 六态状态机；移植 cordis-rust lifecycle 测试（`tests/kernel.rs`） |
| **锁序反转（ABBA 死锁）**：`provide` 持 `services` 进 notify（拿 `state`/`inertia`）vs `refresh` 持 `inertia` 读 `services` | 整棵运行时卡死 | 实现时把 notify 写在锁内（极容易写顺） | 锁序写成硬规则（§3）+ M9 不变量与变异靶；`services` 锁在 notify 前释放；任何锁不跨 `.await` |
| **`Fiber::ready()` 并发假就绪** | 第二个并发等待者看到 `None` 提前返回（可能还在 Loading） | 两个调用者并发 `ready()` | M1 接受并写入 `#[doc]`：「单等待者」；将来多等待者换 `Notify` 广播（不改签名） |
| **`apply` panic 不兜** | 副作用残留、fiber 卡 `Loading`（无 `Failed`） | 插件 `apply` panic | M1 接受并写入 §9；若做，与清理的 `catch_unwind` 同形（P2） |
| **定型过度（预留的类型没来得及用）** | 零成本字段/变体暂未读 | `ScopeId` 恒 `ROOT` | 仅保留零成本字段与枚举变体（§1.1 明列，已删 `ContextInner.parent`）；行为分支不写 |
| **`emit` 的 spawn 语义** | 监听器失败被丢弃；测试需等待 | `emit` 触发即忘 | 文档写死「失败丢弃、`Ok(())` 不代表监听器成功」（§1.1）；测试用 `Notify`/直接同步等待而非 sleep（若非必要） |
| **与 `ToolPlugin` 概念重叠** | 读者误以为同一件事 | 文档缺失 | `lib.rs` 模块头一句：`ys-tool::ToolPlugin` 是工具装配缝，`ys-plugin` 是插件内核；M2 前者表达成后者上的内建插件 |

**动手前必须先验证的一条**：`refresh` 的「锁外 spawn」与 `apply` 内再 `provide` 触发重入
—— 这是唯一可能死锁/双跑的路径，M1 的第一个测试就覆盖它。

---

## 7. 测试矩阵（对应 `docs/design.md` §12）

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（lifecycle） | 提供者 → 消费者就绪 → `Active`（journal 序） | M2 |
| 单元（lifecycle） | 消费者先挂、提供者后挂仍就绪；A→B→C 连锁 | M2 |
| 单元（lifecycle） | 提供方 `dispose` → 下游自动卸载 → 再 `provide` → 下游重载 | M4 |
| 单元（lifecycle） | `apply` 中途 `provide` 后返回 `Err` ⇒ 服务不可见，状态 `Failed` | M6 |
| 单元（lifecycle） | 重复 `fiber.dispose()` 是 no-op；`app.shutdown()` 逆挂载序卸载 | M3 |
| 单元（lifecycle） | `app.shutdown()` 后根上注册的 `provide`/`on`/`effect` 全部已撤销 | M8 |
| 单元（effect） | 3 个副作用逆序清理；中间一个 panic 不阻断其余 | M1 |
| 单元（effect） | 同一 `Disposer` 连调两次只清理一次 | M3 |
| 单元（并发） | 并行 `provide` + `plugin` 不超时、不死锁（锁序验证） | M9 |
| 单元（event） | `emit` 观察者被调用；无监听器时 `Ok(())` | — |
| 单元（event） | waterfall 改写后委托下游；不调 `next` 则短路 | M5 |
| 单元（event） | 同名换类型/换模式注册即报错 | M7 |
| 单元（event） | 分发途中 `on` 新监听器不影响在飞链条 | D4 |
| 集成 | `examples/quickstart.rs` 重写 cordis-rust 剧本并跑通 | 全部 |
| 集成 | `cargo tree -p ys-core` / `ys-event` / `ys-protocol` 不出现 tokio | 边界 |
| 回归护栏 | `prefix_fingerprint_is_anchored_and_stable` 仍绿（外部约束，非本 crate 可注入变异靶） | — |

**变异测试**：M1 的 9 条不变量各配一个注入点（落地时写入 `scripts/mutation.py` 清单）。

---

## 8. 决策与否决理由

### 先说选型结论：三个候选的融合

| 候选 | 一句话形态 | 采纳/否决 |
|---|---|---|
| **甲 最小复杂度**（~810 行） | 手写 boxed-future trait、一把 `Mutex` 服务表、同步 `wake_all` 重估、`Next` = `Arc<[Handler]>` 快照游标、四态 | **采纳**：`Next` 的快照游标、一次性槽逆序 drain、错误变体集合、一把 `Mutex` 的简单服务表 |
| **乙 可扩展优先**（~1,580 行） | 8 模块、`Inject` 结构体、`Event`/`Waterfall` marker trait、`Mode` 枚举、`EventBus` 注册/分发双面 | **部分采纳**：`Inject` 结构体（签名定型）、协议/契约按名字绑定、`DispatchMode` 枚举、`#[non_exhaustive]`；否决其 8 模块拆分与 marker trait（M1 无消费者的抽象） |
| **丙 热路径优先**（~1,200 行） | `&'static str` 名字表、每槽 `RwLock`、零分配 `get`/`Next` | **否决**：收益只在「每轮调 `get`」的假设下成立，本仓热路径不经过容器（§5） |

**与第一版的差别（用户 2026-12-19 要求「先想最终形态」后修订）**：
- 第一版把 `inject` 定为 `&'static [&'static str]`、服务键 `(String, TypeId)`、状态机四态、
  观察监听器同步 `Fn(&T)`、`Next` 无契约校验 —— 这些都会在 M2/M3 需要**改签名或改语义**。
  本版按终局改为：`inject() -> Inject`、服务键 `(ScopeId, 名字)` + 类型闸门、六态 + `inertia`
  + `ready()`、观察监听器 async、事件按名字绑定契约。
- 第一版「同步 `wake_all` 一步到位」改为 cordis-rust 的 `refresh` + `inertia` 任务（`ready().await`
  与 `shutdown().await` 都需要它）；第一版「不做 `catch_unwind`」「不做 `EffectGuard`」保留
  （`EffectGuard` 仍在 M3）。

### D1 服务容器：`(ScopeId, 名字)` 键 + 类型闸门 + 一把 `Mutex`

**采纳**：名字是身份（同名冲突 ⇒ `Duplicate`），类型是闸门（`get::<T>` 在 downcast 前先比
`TypeId`，失败区分 `Missing` / `TypeMismatch`）；`ScopeId` 字段先占恒 `ROOT`。
**否决丙的 `&'static str` 名字表 + 每槽 `RwLock`**：收益在装配期通道上不可观察（§5）；
且 `&'static str` 会把服务名钉成字面量，与 M4 配置驱动（来自配置文件的名字）冲突。
**否决 `(String, TypeId)` 双键（第一版）**：M3 的 isolate 要求「按名字隔离」，
键里必须能放 scope 而不是 type；现在定型为 `(ScopeId, 名字)` 避免后期改键类型。

### D2 `Plugin::inject() -> Inject`（结构体）

**采纳乙**：`Inject` 字段私有 + builder（`Inject::none()` / `Inject::require(name)`），
`fn_plugin(name, inject: impl Into<Inject>, body)` 让 `&["a"]` 也成立。
**否决第一版的 `&'static [&'static str]`**：M3 的 isolate/intercept 配置、M4 的配置驱动
都需要「从运行期数据构造依赖声明」；改成 `Inject` 后，那些都是加字段/加方法，trait 不动。
`Plugin::apply` 仍手写 `Pin<Box<dyn Future>>`（`async fn` in trait 不能 `dyn`；
`dyn Plugin` 是必需——fiber 卸载后依赖恢复要重跑同一个 `apply`）。

### D3 生命周期：六态 + `inertia` 互斥 + `ready().await`

**采纳 cordis-rust**（`tmp/cordis-rust/src/fiber.rs:355-373` 的 `refresh` 与
`inertia` 槽）：状态 `Pending/Loading/Active/Failed/Unloading/Disposed`；同一 fiber 至多
一个在途转换任务，收尾时重估；`Fiber::ready()` 串行 take 并 await 该句柄、再抛启动错误；
`dispose()` 等在途转换结束后逆序 drain。
**否决第一版的四态/同步 `wake_all`**：四态删掉的 `Unloading`/`Disposed` 是终局要观察的
（`internal/status`、重复 `dispose` 幂等、`shutdown` 顺序都需要它们）；且同步重估算不出
「等待 apply 完成」的 `ready().await`。

### D4 `Next<T>`：`Arc<[Handler<T>]>` 快照 + 下标游标

**采纳甲**：分发开始时快照监听器切片，`Next` 持快照 + `idx`，`call` 调 `chain[idx]` 并把
`idx+1` 传下去；不需 cordis-rust 的 `NextErased`（`tmp/cordis-rust/src/events.rs:141-145`）。
**否决 cordis-rust 的 boxed 闭包续体**：多一层堆分配与类型擦除，短路路径更难测。

### D5 `effect`：一次性槽 + 逆序 drain + `catch_unwind`

**采纳**：`Disposer` 与 fiber 共享同一 `Arc<Mutex<Option<Cleanup>>>`；卸载 `.rev()` 逐个
`take()`；单条清理 panic 用 `catch_unwind` 兜住（对齐 cordis-rust 的
`drain_disposables`）。**否决在第一版里推迟 `catch_unwind`**：逆序撤销是终局不变量，
M1 就要测「中间一个清理 panic 不阻断其余」。

### D6 事件：按名字绑定契约；`emit` 同步返回 + 观察监听器 async；`waterfall` 异步

**采纳 cordis-rust 的契约模型**：名字首次注册即固定 `(DispatchMode, TypeId)`；
`DispatchMode` 标 `#[non_exhaustive]`（M3 加 `Parallel`/`Serial`）；`emit` 不等待（对每个
监听器 spawn），`waterfall` 用 `Next` 委托。
**否决第一版的同步 `Fn(&T)` 监听器**：本仓的观察者迟早要 await（通知/写盘/EventSink 都是
async），签名现在定为 async 避免 M2 大面积改监听器。**否决「`emit` 也 await」**：那是
cordis 的 `parallel` 形态，M3 再说；`emit` 语义就是触发即忘。

### D7 按终局定型 + 本次只实现可验收行为

**结论**：§1.1 的两张表就是边界 —— 定型（类型/签名/枚举变体/错误变体）按最终形态；
行为只写 M1 测试矩阵覆盖到的路径；**不写没有消费者的行为分支**（`isolate` 解析、
`parallel`/`serial`、同步瀑布、`RegistryService`/`logger` 服务、`provide_with_check`）。
**否决乙的全量实现**（1,580 行含 8 模块与 marker trait）：没有一条是 M1 验收需要的。
**否决丙的热路径优化**：见 D1。**否决「先做最小甲，后面再改签名」**：用户指出
这正是要避免的返工（第一版被推翻之处）。

---

## 9. 明确不做（本次，划掉不留许愿）

- 不做 `isolate` 的三处生效（服务解析/依赖唤醒/事件可见）——M3。
- 不做 `parallel`/`serial` 分发——M3（`DispatchMode` 变体已占位）。
- 不做 `waterfall_sync` / `internal/get` / `internal/set`——M3。
- 不做 `RegistryService` / `logger` 服务——M3。
- 不做 `provide_with_check`、`EffectGuard`——M3。
- 不做 `internal/{plugin,status,service,dispatch}` 内置事件——M3。
- 不做 `catch_unwind` 之外的 panic 捕获（`apply` panic 不兜）——M2 再说。
- 不做任何改 prompt 前缀字节的事（`ToolPlugin.order` / `GuidelineBlock.slot` 编译期常量）。
- 不做 `ys-*` 内部依赖（硬边界，context.md §5）。

## 10. 若将来要动，接口在哪（每步只加不改）

| 后续 milestone | 做什么 | 为什么不改既有签名 |
|---|---|---|
| **M2 迁移** | `tools-web`/`tools-todo`/`tools-memory` 成 `Plugin`；`agent-loop` 作服务插件；`toolset.rs` 装配表改读插件；`AgentBuilder::agent_loop` setter（`builder.rs:10` 的 `loop_impl` 有字段无 setter） | 只用 `Context::plugin`/`provide`；装配期枚举服务由 M3 的 `RegistryService` 提供（M2 可先用 `App::plugin_names()`） |
| **M3 内核补齐** | `isolate(name)` + `ScopeKey` 生效；`on_parallel`/`on_serial`/`parallel`/`serial`；`waterfall_sync`；`RegistryService`/`logger` 服务；`provide_with_check`；`EffectGuard`；`internal/*` 事件 | `ScopeId` 已在键里；`DispatchMode` 非穷尽；`Inject` 加字段；`Context` 加方法；都是加法 |
| **M4 配置驱动** | app 侧 loader 读配置 → 决定 `ctx.plugin(...)` 集合；进程外插件（stdio JSON）另立 `ys-plugin-remote` | 内核只用 `Context::plugin`；`Inject` 可从配置构造（`require` 接 `&str`） |
| **自改进回路** | 独立编排层（`app_loop` / 未来 crate），消费插件提供的能力 | 不改内核 |

## 11. 相关文档

- [`context.md`](./context.md) — 架构上下文与约束（已定结论、§9 milestone）
- [`../../adr/0082-plugin-kernel-minimal-cordis.md`](../../adr/0082-plugin-kernel-minimal-cordis.md) — 决策记录
- `tmp/cordis-rust/` — 语义参照（3,530 行；本文取其 M1 子集）
- `docs/arch/hooks-and-plugins/notes.md` ④ — 六条缝的卡法与本设计的落点关系
- `docs/adr/0021-plugin-seam-without-hook-system.md` — 与 `ToolPlugin` 的关系（M2 后 supersede）
