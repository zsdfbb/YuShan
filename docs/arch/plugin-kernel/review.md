# plugin-kernel — 架构质量分析报告（`ys-plugin` M1 设计，第二版）

> **修订后复评（2026-12-19，同日）**：本报告的 I1–I6、两个拍板项与可简化项**已全部回填**到
> `design.md` 与 ADR-0082（逐条见文末「回填对照」）。原判断保留作为审计轨迹；回填后各维度
> 复评见文末「复评」。

## 分析范围

- 对象：设计方案 —— [`design.md`](./design.md)（438 行，第二版：按最终形态定型的 M1）与
  [`ADR-0082`](../../adr/0082-plugin-kernel-minimal-cordis.md)
- 维度：全量（可行性 / 可维护性 / 可理解性 / 简洁性与反过度设计 / 性能与可靠性）
- 参照：`tmp/cordis-rust`（3,530 行参考实现）、本仓 `crates/ys-*` 现状、
  [`context.md`](./context.md) 的已定约束

---

## 各维度判断

| 维度 | 判断 | 关键发现 |
|------|------|----------|
| 1.1 技术可实现性 | 🟢 | 有逐行可对照的参考实现（`cordis-rust`），核心机制（服务表、`inject` 唤醒、六态、waterfall、逆序 drain）都已在 TypeScript/Rust 两边跑过；无未验证假设 |
| 1.2 依赖成熟度 | 🟢 | 只依赖 tokio（workspace 已有，feature 集受限）与 thiserror（`ys-core`/`ys-event` 同源）；零新第三方 crate |
| 1.3 实现周期 | 🟢 | M1 可独立验收（§7 测试矩阵 + `examples/quickstart`）；里程碑（M1→M2→M3→M4）清晰且各带验收锚点 |
| 2.1 模块边界 | 🟡 | 4 个模块（`plugin`/`fiber`/`context`/`events`）职责清楚、依赖单向；但 `events` 若按 `Setting` 分面会多出第二张面（设计已合并为 `Context` 上的方法，避免）——主要问题是 `context.rs` 单文件约 430 行（服务表 + `App` + `Context` + `effect`/`Disposer` 四者同文件），超 100 代码行/函数的机率高，落地时须按函数拆或再分文件 |
| 2.2 接口稳定性 | 🟡 | 定型策略（`Inject`、`(ScopeId, 名字)`、六态、`DispatchMode::#[non_exhaustive]`）是对的；**两处会被后续打脸的签名**：`App::new()`（见 I1）、`Fiber::ready()` 的 take 语义（见 I5）。其余「后续只加不改」成立 |
| 2.3 错误处理 | 🟡 | 错误变体基本齐，但 §1.5 的清单**漏了 `PluginFailed`**（`ready()` 重抛启动错误、生命周期任务 panic 都需要它，`cordis-rust/src/error.rs:30` 有）；`emit` 的监听器失败路径写「错误只进 logger/忽略」，而 logger 服务是 M3 —— M1 的去处未定义（见 I3） |
| 2.4 并发安全 | 🔴 | 设计**没有写锁顺序不变量**，而这是全设计唯一真实会死锁/双跑的地方：`refresh`（持 `inertia` → 读 `state` → 读 `services`）与 `provide`（持 `services` 后若再进 `notify` 拿 `state`/`inertia`）存在反向序，参考实现靠「`services` 锁在 notify 前释放」才安全（`tmp/cordis-rust/src/context.rs:702-718`）。§6 只说「第一个测试覆盖」，没有把锁序写成必须遵守的规则（见 I2） |
| 2.5 资源管理 | 🟢 | 一次性槽 + `take()` 不泄漏；`Weak<FiberInner>` 断环；清理 panic 用 `catch_unwind` 隔离；`Inertia: JoinHandle` 被 `ready`/`drain` 串行 consume |
| 3.1 概念一致性 | 🟡 | 术语与 `cordis-rust` 对齐（`Context`/`Fiber`/`Inject`/`Disposer`/`Next`/`DispatchMode`），与 `ys-*` 无词面冲突；**但「根 Context 无 fiber」与参考实现相反**（`cordis-rust/src/context.rs:333-335` 有根 fiber，`root.provide/on` 都进根 fiber 的效果栈、`shutdown` 会撤销它们）——见 I4，这不是措辞问题而是语义分歧 |
| 3.2 上手成本 | 🟢 | 最短程序 20 行（§1.3）；核心概念 7 个（服务表/插件/`Inject`/fiber/effect/事件/`Next`），一屏可记；文档有「兜底路径」（绕过插件直接 `provide`/`on`） |
| 4. 简洁性 / 反过度设计 | 🟡 | 绝大多数机制可追溯到 context.md 已定需求或 milestone；有三处**无消费者预埋**：`ScopeId` 键成分、`ContextInner.parent`、`DispatchMode::Parallel/Serial` 变体（设计自己用「定型」辩护，但 §1.1 第二张表把「先占不实现」合法化了——见 4.x 可简化项）。另 §4 的 M8「拓扑不变」是**不能失败的不变量**（见 I6） |
| 5.1 性能模型 | 🟢 | 数字均标「估算」；关键结论正确且已给依据：`get`（150–250 ns）只在装配期调用，`run_turn` 走 `RuntimeContext` 具名字段（`crates/ys-component/src/context.rs:12`）⇒ 候选丙的 25–30 ns 无产品收益。§5 表里「每轮热路径增量 0」一列对四个候选全同，无区分度（可删） |
| 5.2 故障模式 | 🟡 | `apply` 返回 `Err` → 逆序清理 + `Failed` 已有；**`apply` panic 不兜**（已明示 M2 再说）⇒ 一个插件 panic 会带走整个 runtime（tokio 任务 panic 不影响其他任务，但副作用表不 drain、fiber 卡在 `Loading`）——M1 可接受，但应写进风险表或改成同样兜住（`catch_unwind` 已为清理写过，复用成本极低） |
| 5.3 可观测性 | 🟡 | M1 无 `internal/status` 事件（M3）、无 logger 服务（M3）⇒ 出问题只有 `Fiber::state()`/`missing_dependencies()`/`error()` 三个查询点；设计已指出这三者是诊断入口，够用于 M1，但 §6 风险表未把「无日志」列为可观察性缺口 |

---

## 风险排序

| 风险 | 影响 | 可能性 | 优先级 | 建议 |
|------|------|--------|--------|------|
| **锁序未成文**：`provide` 若在持有 `services` 锁时进入 notify（拿 `state`/`inertia`），与 `refresh`（持 `inertia` 读 `services`）构成 ABBA 死锁 | 高（整棵运行时卡死） | 中（实现时极易写顺） | **P0** | 把锁序写成 §4 的不变量 + 变异靶：「`provide` 不得在持 `services` 锁时调 notify」；并用一个并行 `provide`+`plugin` 测试钉住 |
| **根 Context 无 fiber 的语义分歧**：`shutdown` 不撤销根上注册的 `provide`/`on`（而参考实现会） ⇒ 「整棵树逆序撤销」的承诺对根不成立，测试断言会自相矛盾 | 高（语义错 + 漏清理） | 高（设计已明写「根无 fiber」） | **P0** | 决定二选一并在 design §1.1/§3 统一：①照 `cordis-rust` 建根 fiber（推荐，`ready`/`shutdown`/`fiber_states` 全部同构）；②明确写「根注册由调用方负责，`shutdown` 不撤销根」并把该例外加进 §4 不变量与 §7 测试 |
| **`Fiber::ready()` 的 take 语义在并发下会「假就绪」**：两个调用者同时 `ready()`，前者 take 走 `JoinHandle`，后者看到 `None` 立刻返回（可能还在 `Loading`） | 中（偶发、难复现） | 中（多任务场景） | **P1** | 要么在设计里明写「`ready()` 非并发安全，只允许单一等待者」（M1 可接受）；要么改成 `watch`/`Notify` 广播。别两者都不说 |
| **`apply` panic 不兜** | 中（服务残留、fiber 卡 `Loading`） | 低 | **P2** | 与已写的清理 `catch_unwind` 同形，成本极低；M1 顺手做或明确接受 |
| **`emit` 失败无去处（logger 是 M3）** | 低（观察型错误被吞） | 高（必然遇到） | **P2** | 在 §1.1/D6 写死 M1 语义：「丢弃」或「`eprintln` 走 stderr」，别留「进 logger」这个不存在的东西 |
| **`context.rs` 单文件 430 行 / 函数超 100 行的机率** | 低（CI 拦） | 中 | **P2** | 落地时把 `effect`+`Disposer` 拆回 `effect.rs`（候选甲的合并是为省行数，不值） |

**动手前必须先验证的一条**（与设计一致，保留）：`refresh` 的锁外 spawn 与 `apply` 内再 `provide` 触发重入 —— 唯一可能死锁/双跑的路径，第一个测试就覆盖它；并**补上锁序不变量的成文**（上表 P0）。

---

## 改进建议

> **回填状态**：下列 I1–I6 与两个拍板项**已全部落回 `design.md` / ADR-0082**（2026-12-19，同日）；
> 下文保留原建议原文，逐条回填落点见文末「回填对照」。

### 易修复（低风险，改文档即可）

- **I1 · `App::new()` 的签名**：§1.0 终局里 `App::new()` 会装 `RegistryService`/`logger`，那才需要 `Result`；M1 不装，却已在 §1.3 写成 `App::new()?` ⇒ 要么 M1 保留 `-> Result<Self>` 并在 §1.1 明说「本次永不返回 `Err`」（定型正确，代价是 clippy `unnecessary_wraps` 要 `#[expect]`），要么现在就改 `-> Self`（M3 又得改成 `Result`，与「定型不改」冲突）。**建议前者 + 一句注释**，并在 §1.1 把 `App::new()` 从「本次实现」单独标注返回值。
- **I2 · 把锁序写成不变量**（P0，见风险表）：在 §4 加一条「M9 · 锁序：`services` → `state` → `inertia`，任何路径不得反向，且不在持锁时 `.await`」，配变异靶（`provide` 在锁内调 notify ⇒ 测试死锁/超时红）。这是全文唯一缺失的并发规则。
- **I3 · 补 `Error` 变体全集**：§1.5 的列表漏 `PluginFailed`（`ready()` 重抛启动错误、生命周期任务 panic 用），`cordis-rust/src/error.rs:30` 有；同时写死 `emit` 观察者失败在 M1 的处置（丢弃/stderr）。
- **I4 · 根 fiber 的取舍**（P0，见风险表）：在 §1.1/§3 明确「根 Context 有 fiber 还是无 fiber」；若照 `cordis-rust` 建根 fiber（推荐），`App::shutdown()` 就会撤销根上注册的 `provide`/`on`，§1.5 的「绕过兜底」那句要相应改写（「`Disposer` 可提前撤销；不撤则由 `shutdown` 逆序撤销」）。
- **I5 · `ready()` 并发语义**：明写「单一等待者」（M1 可接受）或改广播；二选一写进 §1.1。
- **I6 · M8 换成真不变量或降级**：M8「拓扑不变」的变异靶是「引入运行期可枚举服务就改工具表」——这是假想改动，不是 `ys-plugin` 里任何真实注入点 ⇒ 该不变量**不能失败**，按 skill 的判据应删/改。建议：把 M8 改为「M8 · 根/子 fiber 的 `shutdown` 顺序与撤销完整性」（真能失败），把 prefix 指纹那行留在 §7 作为**回归护栏**（不属于 M1 不变量）。

### 需讨论（需你拍板）

- **预留的三种「先占」是否都留**：`ScopeId` 键成分、`ContextInner.parent`、`DispatchMode::Parallel/Serial`。我认同 `Inject` 结构与 `DispatchMode` 非穷尽变体要留（加字段/变体便宜，不加则要改 trait/公共枚举语义）；但 `ScopeId` 进键 + `parent` 字段这次**一行都读不到**，属「有字段无消费者」——若你坚持「不定型就会返工」，那就在 §1.1 明写「这两者只占类型不动存储布局，`#[allow(dead_code)]` 标出」；反之可只留 `DispatchMode`+`Inject` 两处真定型，`ScopeId`/`parent` 等 M3 再加（加字段给私有 struct 是零 breaking 的）。**我的建议：`ScopeId` 留（改键类型 = 改私有 struct 字段类型，其实 M3 也能加，但那时 `HashMap` 键类型变要改十来处匹配）——折中是留 `ScopeId`、删 `parent`**（`parent` 在 isolate 真实现时再加，它只影响 `ContextInner`，外部看不见）。
- **`Service::start/stop` 的 hook 是否 M1 就有**：§1.0 说 `Service` 在 M1 起，但 §1.1 只列了 `Service + service_plugin`，没说 `start/stop` 两个默认方法是否本次就定。建议**现在就定签名**（`start(&self, ctx) -> BoxFuture` / `stop(&self)`，带默认空实现）——默认方法后加对实现者不破坏，但 `service_plugin` 的 apply 流程（先 provide → 再 start → 卸载时 stop 进效果栈）本次就要写对，否则 M2 又要动。

### 架构级（影响面大）

- **无**。设计与 context.md 的已定裁决一致（不建 hook 系统、`RuntimeContext` 具名字段保留、`BoundarySource` 不入服务、无动态库），模块拆分、依赖方向、定型策略都成立；M1 的规模（~1,300 行）与风险面（一个 crate、零 `ys-*` 依赖）可控。

### 可删除 / 可简化项（按收益排序）

| 机制 | 删除依据 | 删除风险 | 建议 |
|---|---|---|---|
| **§5 表「每轮热路径增量」列**（四个候选全为 `0`） | 无区分度（四行同值） | 低 | 删该列，留一句「四个候选均不改热路径」 |
| **M8「拓扑不变」不变量** | 不能失败（变异靶是假想改动，`ys-plugin` 里无注入点） | 低 | 换成「shutdown 撤销完整性」；prefix 指纹留作 §7 回归护栏 |
| **`ContextInner.parent` 字段**（本次） | 无消费者（本次不解析作用域/不读父链） | 低（M3 给私有 struct 加字段零 breaking） | 删，M3 再加 |
| **§1.0 表里 M1 列与 §1.1 重复的三处** | 两处说了同一件事（`provide_with_check`/`EffectGuard`/`parallel` 在两张表各列一次） | 低 | 合并：§1.0 只留「终局能力 + 到达 milestone」，§1.1 只留本次清单 |
| **`EventModeMismatch` 中「同名字换模式」的测试分支** | ~~不能触发~~ **有触发**（emit/waterfall 两模式已存在） | — | **保留**（不是删除项，列此以免误删） |

---

## 总体评价

整体健康度：**中等偏好**。设计的骨架（按最终形态定型 + 本次只实现可验收行为、4 模块、零内部依赖、8 条可测不变量、3 候选对比充分）是扎实的，且绝大多数机制能追到已定约束，没有架构级返工风险。

**最大风险点两处、都是文档级但会导致实现错**：

1. **根 fiber 的语义分歧（I4）**——设计写「根 Context 无 fiber，其 `provide` 不入效果栈」，与参考实现（`cordis-rust/src/context.rs:333-335` 有根 fiber、`shutdown` 撤销根上一切）不一致。不统一，`shutdown` 的承诺与测试会自相矛盾。
2. **锁序未成文（I2）**——`refresh` 与 `provide` 的锁序是全设计唯一真实死锁点，必须写成不变量而不是只写「第一个测试覆盖它」。

**推荐下一步**：先把 I1–I6（都便宜）改回 `design.md`，再进入 M1 实现（`crates/ys-plugin` 建 crate + 5 个源文件 + `tests/kernel.rs`）。

---

## 回填对照（2026-12-19，同日修订）

| 项 | 结论 | 落点 |
|---|---|---|
| I1 `App::new()` 签名 | 保留 `Result<Self>`，本次永不返回 `Err`，标 `#[expect(clippy::unnecessary_wraps)]` | `design.md` §1.1 首条 |
| I2 锁序不变量 | 新增 **M9 · 锁序**（`services` → `state` → `inertia` 不反向；`provide` 释放 `services` 后才 notify；锁不跨 `.await`）+ §3 硬规则 | `design.md` §3、§4 M9、§7 并发用例 |
| I3 错误变体 / `emit` 失败 | 补 `PluginFailed`（`ready()` 重抛 / 生命周期任务 panic）；`emit` 监听器失败**丢弃**写死 | `design.md` §1.1、§3 末 |
| I4 根 fiber | **采纳 cordis-rust**：根 fiber 存在（uid 0，`Active`），`root.*` 进根效果栈，`shutdown` 撤销根上一切；M8 改成「shutdown 撤销完整性」 | `design.md` §1.1、§3、§4 M8、§1.5 兜底句；ADR D8 |
| I5 `ready()` 并发 | 写死「**单等待者**」（串行 take `inertia` JoinHandle；将来多等待者换 `Notify`，不改签名） | `design.md` §1.1 语义条、§6 风险表 |
| I6 M8 不变量 | M8 改为「shutdown 撤销完整性（含根 fiber）」；prefix 指纹降为**回归护栏**（不属本 crate 可注入变异靶） | `design.md` §4 尾、§7 |
| 拍板项 1（预留三处） | **留** `ScopeId` 键成分 + `DispatchMode::Parallel/Serial`（改键/枚举语义要连坐多处）；**删** `ContextInner.parent`（M3 给私有 struct 加字段零 breaking） | `design.md` §1.1 表、§6 风险表 |
| 拍板项 2（`Service::start/stop`） | 本次**就定签名**：`start(&self, ctx) -> BoxFuture` / `stop(&self)` 带默认空实现；`service_plugin` 的 apply 走 `provide → start`，卸载时 `stop` 压效果栈 | `design.md` §1.1 |
| 可简化 1 | §5 删「每轮热路径增量」列（四候选全 0），改一句「四个候选均不改热路径」 | `design.md` §5 |
| 可简化 2 | §1.0/§1.1 重复项合并（§1.0 只留终局能力，§1.1 只留本次清单） | `design.md` §1.0–§1.1 |

## 复评（修订后）

| 维度 | 修订前 | 修订后 | 依据 |
|---|---|---|---|
| 2.2 接口稳定性 | 🟡 | 🟢 | `App::new` 返回值、`ready` 单等待者语义、`Service::start/stop` 签名均已写死；`PluginFailed` 补齐 |
| 2.3 错误处理 | 🟡 | 🟢 | 变体全集 + `emit` 失败去处已写死 |
| 2.4 并发安全 | 🔴 | 🟢 | M9 锁序不变量 + §3 硬规则 + 并发用例；`ready()` 单等待者限制已明示 |
| 3.1 概念一致性 | 🟡 | 🟢 | 根 fiber 对齐 cordis-rust，`shutdown` 承诺与测试不再自相矛盾 |
| 4. 简洁性 | 🟡 | 🟢 | M8 换成能失败的不变量；删 `ContextInner.parent`；删 §5 无效列；重复项合并 |
| 5.2 故障模式 | 🟡 | 🟡（接受） | `apply` panic 不兜已列入 §6 风险表并标 P2；M1 接受 |
| 5.3 可观测性 | 🟡 | 🟡（接受） | M1 无 logger/`internal/status`（M3），已用 `Fiber::state()/missing_dependencies()/error()` 三查询点覆盖 |

**结论**：两处 P0（根 fiber 语义、锁序）已消；剩余两个 🟡 是明示接受的 M1 范围限制。
设计可从评审转入实现。
