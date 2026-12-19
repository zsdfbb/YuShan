# 0082 — 插件内核：新建 `crates/ys-plugin`，公开面按最终形态定型、本次只实现 M1 可验收子集

给「把 cordis 的最小核心语义引入本仓」定下第一步：**新建零 `ys-*` 依赖的 crate `ys-plugin`**。
核心裁决是**先定最终形态，再定本次边界**：公开 API 的类型与签名（服务键、`Inject`、`FiberState`
六态、`Next` 快照游标、事件契约、`emit`/`waterfall` 语义）一次定到终局，本次 M1 只实现验收
锚点覆盖到的行为；**不迁移 adapter/app、不碰 prompt 前缀字节、不做动态插件**。

## Status

accepted（2026-12-19；同日第二版，按用户「要考虑最终要做成什么样」的意见由第一版修订）

## 背景

- 需求原话：「我们能否实现一个 common 的最基础的组件，从而实现插件化，类似 cordis」；用户选
  **A**（新建 `ys-plugin` 最小 cordis 内核）、「第一步先建立整个 cordis 插件 crate 机制」，
  其余（`agent-loop` 作插件、adapter 迁移、动态插件、自改进）排到后续 milestone。
- 第一版设计把 M1 当成独立最小实现裁剪（`inject` 用 `&'static [&'static str]`、服务键
  `(String, TypeId)`、状态机四态、观察监听器同步 `Fn(&T)`、`Next` 无契约），用户指出这会
  **后面再改**。本版按终局定型：`inject() -> Inject`、服务键 `(ScopeId, 名字)` + 类型闸门、
  `FiberState` 六态 + `inertia` + `ready()`、事件按名字绑定契约、观察监听器 async。
- 完整上下文与 milestone：[`docs/arch/plugin-kernel/context.md`](../arch/plugin-kernel/context.md)；
  三候选对比与逐条否决：[`design.md`](../arch/plugin-kernel/design.md) §8。

## 方案对比

| 候选 | 形态 | 估行 | 采纳情况 |
|---|---|---|---|
| **甲 最小复杂度** | 手写 `Pin<Box<dyn Future>>` trait、一把 `Mutex` 服务表、`Next` = `Arc<[Handler]>` 快照游标、一次性槽逆序 drain | ~810 | **部分采纳**：`Next` 快照游标、逆序 drain、`catch_unwind`、错误变体集 |
| 乙 可扩展优先 | 8 模块 1,580 行：`Inject` 结构体、`Event`/`Waterfall` marker trait、`Mode` 枚举、`EventBus` 双面 | ~1,580 | **部分采纳**：`Inject` 结构体、按名字绑定契约、`DispatchMode`（`#[non_exhaustive]`）；否决 8 模块拆分与 marker trait |
| 丙 热路径/资源优先 | `&'static str` 名字表、每槽 `RwLock`、零分配 `get`/`Next` | ~1,200 | **否决**：收益只在「每轮调 `get`」假设下成立，本仓热路径不经过容器 |

## 决策

1. **D1 服务容器**：键 `(ScopeId, 名字)` + 类型闸门（`TypeId` + `type_name`）+ 一把 `Mutex`。
   名字是身份、类型是闸门；`ScopeId` 字段先占恒 `ROOT`（M3 的 `isolate` 按名字隔离，键里
   必须有 scope）。否决丙的 `&'static str` 名字表（与 M4 配置驱动冲突）与第一版的
   `(String, TypeId)` 双键。
2. **D2 `Plugin::inject() -> Inject`**（字段私有 + builder：`Inject::none()/require(name)`），
   `apply` 手写 `Pin<Box<dyn Future>>`（`async fn` in trait 不能 `dyn`）。`Inject` 是唯一
   可扩展窄口：M3 的 isolate/intercept 配置、M4 配置驱动都往结构体加，trait 签名不动。
3. **D3 生命周期六态 + `inertia` 互斥 + `ready().await`**（对齐 `tmp/cordis-rust/src/fiber.rs:355-373`）：
   `Pending/Loading/Active/Failed/Unloading/Disposed`；同一 fiber 至多一个在途转换任务；
   `Fiber::ready()` 串行 take 并 await 该句柄后再抛启动错误；`dispose()` 等在途转换结束
   后逆序 drain。否决第一版的四态/同步 `wake_all`（删 `Unloading/Disposed` 会丢终局可观察点）。
4. **D4 `Next<T>` = `Arc<[Handler<T>]>` 快照 + 下标游标**（非递归 boxed 闭包）；否决
   cordis-rust 的 `NextErased`（`tmp/cordis-rust/src/events.rs:141-145`）。
5. **D5 `effect` = 一次性槽 + fiber 内 `Vec` 逆序 drain + `catch_unwind`**（单条清理 panic
   不阻断其余）→ 双次 `dispose` 天然 no-op。`EffectGuard`（RAII）留 M3。
6. **D6 事件**：按**名字**绑定契约（`DispatchMode` + 负载 `TypeId`，错配报
   `EventModeMismatch` / `EventPayloadMismatch`）；`emit` 同步返回、对每个观察监听器 spawn
   （触发即忘）；观察监听器 async（`Fn(Context, Arc<T>) -> Fut`）；`waterfall` 异步、`Next`
   委托。否决第一版的同步观察监听器（本仓观察者迟早要 await）；
   `DispatchMode` 标 `#[non_exhaustive]`，M3 加 `Parallel`/`Serial`。
7. **D7 按终局定型 + 本次只实现可验收行为**：服务键/`Inject`/六态/契约/`Next` 定型；
   行为只写 M1 测试矩阵覆盖到的路径；**不写无消费者的行为分支**（`isolate` 解析、
   `parallel`/`serial`、同步瀑布、`RegistryService`/`logger` 服务、`provide_with_check`）。
8. **D8 根 fiber 存在**（review I4）：根 Context 亦绑定一个 `Active` fiber（uid 0，对齐
   `tmp/cordis-rust/src/context.rs:333-335`）；`root.provide/on/effect` 全部进它的效果栈，
   `app.shutdown()` 逆序撤销根上的一切（与子插件一视同仁）。
9. **D9 锁序成文**（review I2）：`services` → `state` → `inertia` 不反向，且 `provide` **在释放
   `services` 锁之后才 notify**；任何锁不跨 `.await` 持有（`refresh` 持 `inertia` 再读 `services`
   是唯一反向风险，故 notify 必须在锁外）。
10. **D10 两条已写入设计的语义**：`Fiber::ready()` 为**单等待者**（串行 take `inertia` 槽的
    JoinHandle 后 await；多等待者换 `Notify` 广播，不改签名）；`emit` 监听器失败**丢弃**
    （M1 无 logger，`Ok(())` 不代表监听器成功）；`Error` 全集补齐 **`PluginFailed`**
    （`ready()` 重抛启动错误与生命周期任务 panic 用）。

## 后果

- 新增 `crates/ys-plugin`（~1,300 行源码 + ~600 行测试，估），依赖仅 tokio + thiserror
  （均为本仓已有依赖；`serde`/`serde_json` 等 M4 用到时再加）；**零 `ys-*` 内部依赖**；
  `ys-core`/`ys-event`/`ys-protocol` 零 tokio 边界不变。
- 不改任何既有 crate 形状、不改 `RuntimeContext`、不动 prompt 前缀字节；
  `prefix_fingerprint_is_anchored_and_stable`（`apps/ys-agent/src/toolset.rs:700`）M1 必须仍绿。
- M1 的 9 条可测不变量（逆序撤销+panic 隔离 / 依赖唤醒连锁 / 双次 dispose / 卸载即依赖失效 /
  短路 / apply 失败不残留 / 事件契约绑定 / shutdown 撤销完整性（含根 fiber） / 锁序）见
  `design.md` §4、§7，各配变异靶。
- **后续只加不改**（`design.md` §10）：M2 迁移（`agent-loop` 作服务插件 + `toolset.rs` 装配）、
  M3 内核补齐（`isolate` / `parallel` / `serial` / 同步瀑布 / `RegistryService` / `EffectGuard`）、
  M4 配置驱动与进程外插件、自改进回路。M2 落地后才写新 ADR supersede ADR-0021 决策 3。
- 明确不做：动态库/HMR、MCP 式运行期工具发现、通用 hook 系统（ADR-0014）、`ToolResult.details`
  （ADR-0021 决策 2）、`RuntimeContext` 具名字段替换（context.md §8）。
- **review 修订（2026-12-19）**：按 [`arch-validate` 报告](../arch/plugin-kernel/review.md) I1–I6 已
  回填——`App::new() -> Result<Self>`（本次永不返回 `Err`，`#[expect(unnecessary_wraps)]`）、
  根 fiber 存在（D8）、锁序成文（D9）、`ready()` 单等待者与 `emit` 失败丢弃、补 `PluginFailed`、
  删 `ContextInner.parent`、M8 改为「shutdown 撤销完整性」并新增 M9 锁序；§5 删「每轮热路径增量」列。

## 关联

- [design.md](../arch/plugin-kernel/design.md)
- [context.md](../arch/plugin-kernel/context.md)
- [ADR-0014](./0014-follow-up-without-hook-system.md)
- [ADR-0021](./0021-plugin-seam-without-hook-system.md)
