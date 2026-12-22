# plugin-kernel — `ys-plugin` M1 + M1.5 As-built

> 性质：**实际建成记录**（as-built）。只写当前代码的样子。
> 决策依据：[ADR-0082](../../adr/0082-plugin-kernel-minimal-cordis.md)。
> 设计输入：[`docs/arch/plugin-kernel/design.md`](../arch/plugin-kernel/design.md)（含 [context](../arch/plugin-kernel/context.md) / [review](../arch/plugin-kernel/review.md)）。
> 日期：2026-12-19（M1）/ 2026-12-21（M1.5）

## 一句话

新增一个零 `ys-*` 依赖的 crate `crates/ys-plugin`（最小 cordis 插件内核 M1）：插件用
`Plugin::inject()` 声明所需服务，框架等这些服务的提供方进入 `Active` 才调 `Plugin::apply`；
插件在 `apply` 里 `provide` 的服务、`effect` 的清理、`on`/`on_waterfall` 的监听器全部挂到
所属 fiber 的效果栈，在卸载、依赖消失、`apply` 失败或 `app.shutdown()` 时**按逆注册顺序自动撤销**。

## 1. 模块与公开 API

| 文件 | 职责 | 行数 |
|---|---|---|
| `src/lib.rs` | crate 契约（`//!`）+ `Error`/`Result` + re-export | 87 |
| `src/plugin.rs` | `Plugin` trait、`FnPlugin`/`fn_plugin`、`Inject`、`Service`/`service_plugin`、`BoxFuture` | 188 |
| `src/fiber.rs` | `Fiber`/`FiberState`/`FiberInner`、六态状态机、`Inertia{busy,handle}` 互斥、`done_tx` 广播、`ready`/`dispose` | 466 |
| `src/context.rs` | `App`/`AppInner`、`Context`/`ContextInner`、服务表 `(ScopeKey, 名字)`、`provide`/`get`/`expect`/`plugin`/`on`/`emit`/`waterfall` | 425 |
| `src/events.rs` | `EventBus`（名字→契约）、`DispatchMode`、`Next<T>`、`Cursor`/`NextErased` | 384 |
| `src/effect.rs` | `Cleanup`、`Disposer`、一次性槽 `CleanupSlot`、`catch_unwind` 隔离的 drain、`Context::effect` | 105 |
| `tests/kernel.rs` | M1 语义验收 21 个用例 | 732 |
| `examples/quickstart.rs` | cordis-rust quickstart 剧本重写（可跑） | 192 |

### 1.1 公开类型与函数（全部在 crate 根 re-export）

- **`App`**：`new() -> Result<Self>`（M1 永不返回 `Err`）· `root() -> Context` · `root_fiber() -> Fiber`
  · `shutdown().await` · `fiber_states() -> Vec<(String, FiberState)>` · `plugin_names() -> Vec<String>`
- **`Context`**：`provide` / `provide_arc` / `get::<T>` / `expect::<T>` / `plugin` / `plugin_dyn`
  / `effect(label, Option<Cleanup>)` / `on` / `on_waterfall` / `emit` / `waterfall` / `fiber()`
- **`Plugin`**（trait）：`name() -> &str`（默认 `"anonymous"`）· `inject() -> Inject`（默认 `none`）
  · `apply(Context) -> BoxFuture<'static, Result<()>>`
- **`FnPlugin` / `fn_plugin(name, inject: impl Into<Inject>, body)`**：`body: Fn(Context) -> Fut`
  （`Fut: Future<Output = Result<()>> + Send + 'static`），内部装箱成 `BoxFuture`
- **`Inject`**：`none()` · `require(name: impl AsRef<str>) -> Self`（只含一条）· `names() -> &[Arc<str>]`
  · `is_empty()`；`From<&[&str]>` 与 `From<&[&str; N]>`
- **`Service`**（trait）：`name()` · `start(ctx) -> BoxFuture<Result<()>>`（默认 `Ok(())`）· `stop()`
- **`service_plugin(service)` → `ServicePlugin<S>`**（`Plugin` 适配器，带 `service() -> Arc<S>`）
- **`Fiber` / `FiberState`**：`uid()` · `name()` · `state()` · `error()` · `effects()` · `ready().await`
  · `dispose()` · `missing_dependencies()`；状态 `Pending` / `Loading` / `Active` / `Failed` / `Unloading` / `Disposed`
- **`Disposer` / `Cleanup`**：`label()` · `dispose()`；`Cleanup = Box<dyn FnOnce() + Send + 'static>`
- **`EventBus` / `DispatchMode` / `Next<T>`**：`DispatchMode` 为 `#[non_exhaustive]`（`Emit`/`Waterfall` 实现，
  `Parallel`/`Serial` 仅占位）；`Next::call(value).await`
- **`Error`**：`Missing` / `TypeMismatch` / `Duplicate` / `EventPayloadMismatch` / `EventModeMismatch`
  / `InactiveContext` / `PluginFailed`

## 2. 关键实现事实（与设计的落点）

- **依赖面**：`tokio`（`rt`, `sync`）+ `thiserror = "2"`；dev-deps tokio 为并集 feature；**零 `ys-*` 依赖**。
- **根 fiber**（`App::new`）：uid 0、状态 `Active`、强锚点 `App.root_fiber`，登记进 `AppInner.fibers`（`Weak`）。
  `root.provide/on/effect` 都进它的 `disposables` 栈。
- **锁序**：`services` → `state` → `inertia` 不反向；`provide_arc` 在释放 `services` 锁**之后**才 `app.wake_all()`；
  `wake_all` 先 `fiber_snapshot()`（短临界区）再逐个 `refresh()`；**任何锁不跨 `.await`**。
- **生命周期**：`refresh()` 在 `inertia.busy == false` 且状态需要转换时起任务（内层 `FiberInner::run`，
  外层收尾调 `mark_idle()`：`busy=false`、清 `handle`、`done_tx` +1）；`run` 循环「重估 → 加载/卸载」到稳定。
  `apply` 返回 `Err` ⇒ 置 `Unloading` → `teardown_effects()`（逆序 drain）→ `Failed(err)`。
- **`Fiber::ready()` 广播等待**：订阅 `done_tx`（`watch<u64>` 完成计数），等 `inertia.busy == false`；
  已开始销毁（uid 已清）时还要等到 `Disposed`。**多等待者可并发 `ready()`**（修复了原 take-槽语义下
  `dispose()` 与 `ready()` 抢槽的问题；签名不变）。
- **`dispose()` 幂等**：`begin_dispose` 先 `uid.take()` 拿到原 uid 再 `unmount_fiber_uid(uid)`
  （避免 uid 已清后按 uid 摘表漏删；无 `app` 时直接置 `Disposed`）；`shutdown()` 反复排空
  `pending_disposals`（含期间新 spawn 的子任务）直到为空。`dispose_all` 用 `wait_idle`（不等待自身销毁），
  外部 `ready()` 用 `wait_settled`（含等 `Disposed`）。
- **`provide` 失败回滚**：副作用登记失败时**仅在表项仍属于本 fiber**（`Weak::ptr_eq`）时删表项；
  `plugin_dyn` 的副作用登记失败则对子 fiber 调 `begin_dispose()`，不留孤儿。
- **事件契约**：`EventRecord` 首次注册固定 `(DispatchMode, TypeId)`；`emit`/注册/`waterfall` 任一处错配
  报 `EventModeMismatch` 或 `EventPayloadMismatch`；`emit` 的监听器失败**丢弃**（`let _ = ...`）。
- **瀑布快照游标**：`waterfall()` 在锁内克隆 `Arc<Vec<WaterfallErased>>` 快照，`Next` 持 `Cursor{chain, idx}`；
  分发途中注册/撤销不影响在飞链条。
- **`service_plugin`**：`apply` = `provide_arc` → `start(ctx).await` → `ctx.effect("service stop", stop)`。
- **逆序清理 + panic 隔离**：`teardown_effects` 直接 `.rev()` 调 `drain_slot`，后者 `lock!(slot).take()` 后
  包 `catch_unwind`。
- **`.rev()` 与 `catch_unwind` 都在生产路径上**（`src/fiber.rs`、`src/effect.rs`），不是仅测试里的假设。

## 3. 与设计的偏差（实测）

无功能偏差。两处措辞修正（非语义）：`Inject::require(name)` 是构造函数而非 builder 方法（链式多条用
`From<&[&str]>`），与 design §1.3 示例一致；`docs/design.md` §12 测试矩阵新增本 crate 一行（见下）。

## 4. 验收证据

- `cargo test -p ys-plugin` → **22 passed**（`tests/kernel.rs`）
- `cargo run -p ys-plugin --example quickstart` → 正常输出（依赖序、瀑布改写与短路、emit、依赖撤销、shutdown）
- `cargo clippy -p ys-plugin --all-targets` → 0 warning；`cargo fmt -p ys-plugin -- --check` 通过
- `python3 scripts/lint-fn-length.py --paths crates/ys-plugin` → 全部 ≤ 100 代码行
- `python3 scripts/audit.py comments --paths crates/ys-plugin` → 违规块 0
- `./scripts/par-test.sh` → **69 个测试二进制全通过**（含 `prefix_fingerprint_is_anchored_and_stable`）
- `cargo tree -p ys-core/-p ys-event/-p ys-protocol -e normal | grep tokio` → 0（零 tokio 边界未破）
- `python3 scripts/mutation.py plugin` → **10/10 被抓住**（M1–M9 各配注入点；清单见 `scripts/mutation.py` 的 `PLUGIN` 组）

### 变异验证（M1 不变量）

| # | 注入 | 变红的用例 |
|---|---|---|
| M1 | `teardown_effects` 去掉 `.rev()` | `effects_run_in_reverse_order_and_panic_does_not_stop_the_rest` |
| M1b | 去掉 `catch_unwind` | 同上 |
| M2 | `provide` 不 `wake_all` | `chain_a_b_c_wakes_to_fixpoint`、`disposing_provider_unloads_consumer…` |
| M3 | 一次性槽不 `take()`（类型层） | 编译器拦（`Clone` 未实现） |
| M4 | 撤销清理不 `wake_all` | `disposing_provider_unloads_consumer_and_reprovide_reloads_it` |
| M5 | 短路的续体继续跑下游 | `waterfall_short_circuit_skips_remaining_listeners`（+ 改写用例） |
| M6 | `apply` 失败路径跳过 drain | `failed_apply_leaves_no_service_and_reports_failed` |
| M7 | 注册不校验契约 | `event_contract_binds_mode_and_payload_by_name` |
| M8 | `shutdown` 跳过根 fiber | `shutdown_revokes_everything_registered_on_root_and_children`（+2） |
| M9 | `provide` 持 `services` 锁时唤醒 | `concurrent_provide_and_plugin_do_not_deadlock` |

## 5. M1.5：内核可达性（2026-12-21）

三条可替换缝从「字段/内部构造」变成「外部可达」，零行为变化。

| 缝 | 当前形态 | 落点 |
|---|---|---|
| 执行循环 | `AgentBuilder::agent_loop(impl AgentLoop + 'static)`；不设则 `BasicLoop` | `crates/ys-runtime/src/builder.rs` |
| 摘要器 | `RuntimeContext.summarizer: Option<&'a dyn Summarizer>` + `with_summarizer(...)`；`AgentBuilder::summarizer(...)`；`BasicLoop` 两处调用点（串行 `invoke_tool` / 并行 `run_parallel_segment`）改为**注入优先，未注入回落 `ModelSummarizer`** | `crates/ys-component/src/context.rs`、`crates/ys-runtime/src/{builder,agent}.rs`、`crates/ys-loop/src/basic.rs` |
| 审批组合 | `ys_tool::ApprovalChain::new(Vec<Box<dyn ApprovalHandler>>)`：`needs_approval` 取任一，`request_approval` 首个 `Denied` 一票否决**并短路**（不再问后续 handler）；trait 签名不变 | `crates/ys-tool/src/approval.rs` |

- **facade**：`ys_runtime::prelude` 导出 `Summarizer` / `ApprovalChain`（`crates/ys-runtime/src/prelude.rs`）。
- **`RuntimeContext::new` 的 8 个参数位置未改**（新字段走 struct 字面量 `summarizer: None`），故既有构造点零改动。
- **验收证据**：`cargo test -p ys-{tool,component,runtime,loop}` 全绿；`./scripts/par-test.sh` 72 个测试二进制全通过；
  `prefix_fingerprint_is_anchored_and_stable` 绿；`cargo tree` 三者零 tokio；`lint-fn-length.py` 全绿；
  `mutation.py plugin 11 12` → 2/2 被抓住（并行段忽略注入摘要器 / `ApprovalChain` 不短路）。
- 报告：[`docs/reports/2026-12-21-plugin-m15-report.md`](../reports/2026-12-21-plugin-m15-report.md)。

## 6. 不做与后续

M1 边界之外（见 design §9）：`isolate`、`parallel`/`serial` 分发、`waterfall_sync`、`RegistryService`/`logger`、
`provide_with_check`、`EffectGuard`、`internal/*` 事件、`apply` panic 捕获。M2 起才有 `ys-*` crate 依赖本 crate。
