# 设计计划：跨会话长期记忆（persistent-memory）

> 对应设计：`docs/arch/persistent-memory/design.md`（下称「设计」，节号即原文节号）
> 决策记录：ADR-0076
> 日期：2026-11-28
> 构建 / 测试入口：`./scripts/cargo-build.sh` / `./scripts/par-test.sh`（**不用**裸 `cargo`）

## 0. Phase 1 核实结果：三处裁定

设计主体的代码锚点大部分准确（`token.rs:28`、`tools-web/src/store.rs:243`、`assembly.rs:238-239`、
`toolset.rs:840`、`background.rs:404`、`compact.rs:85` 均对得上）。以下三处按核实结果裁定，
**实现以本节为准，不以设计原文的字面为准**。

### 0.1 P1-6（review.md 自标「未处置」）：启动期提示走 `take_degraded_hint`

设计 §4.7 说启动期提示「照 `toolset::build_tools` 的降级提示通道」。**那条通道接不上** ——
它是 `build_tools` 的第二个返回值，而 `MemoryStore` 由 `main.rs` 单独 `open`，不在 `build_tools` 的调用链里。

**裁定：照 `TodoStore::take_degraded_hint` 的形态**（`adapters/tools-todo/src/store.rs:180`）：
`MemoryStore::take_degraded_hint()` 产出、`main` 的 `startup_hints` 取走并入同一条提示
（`apps/coding-agent/src/main.rs:1412`，签名已有四源合并，加第五源）。

**这不与 §4.8 冲突**：§4.8 的「不照抄 `TodoStore`」只管 `apply` 的**落盘失败语义**
（那边内存是真值所以静默，这边磁盘是真值所以返回 `Err`）。启动期提示是「读路径降级的一次性告知」，
两者不是同一件事。`docs/arch/persistent-memory/review.md` 的 P1-6 行随之可关闭。

### 0.2 `SessionSlot` 移到 `ys-tool`：改 re-export，app 侧零改动

设计 §5 说「移到 `crates/ys-tool`，`tools-basic` re-export 保持兼容」。核实后**波及面比设计估的小**：
app 侧 6 个文件全部经 `ys_tools_basic::SessionSlot` 这个路径引用（`main.rs:93`、`wiring.rs:33`、
`assembly.rs:285`、`toolset.rs:209`、`app_loop.rs:2718`、`tests/background_command.rs:56`），
而 `tools-basic/src/lib.rs:17` 已是 `pub use` 形态。⇒ **加一行 re-export，app 侧一行不改。**

`SessionSlot` 只用 `std::sync::RwLock`，**不带 tokio** ⇒ `ys-tool` 的依赖约束（无 tokio）不破。

### 0.3 开关形态：`YUSHAN_MEMORY` env > `config.json` 的 `memory`，默认关

设计 §4.7 只说「要一个 `with_memory` 开关」，没说开关读什么。照 `follow_up_on_commit` 的既有形态
（`apps/coding-agent/src/config.rs:481`：env 优先、非法值记日志后回落、缺失默认 `false`），
新增 `Config::memory_enabled()`。`main` 据此决定是否 `AgentFactory::with_memory(true)`。

### 0.4 与设计 §8 风险 1 的关系（**必须写明**）

设计 §8 要求「动手前先做最小验证：只加注入 + 说明，不加写入逻辑，跑 10 个真实会话看主动 `read` 率」。
**本次实现的是完整版**，该验证**未执行** —— 它需要用户配合跑真实会话，不能由实现过程代劳。
⇒ 交付时必须同时说明：形态是否成立**尚未验证**，30% / 60% 的判定口径仍待读数。
这是本计划唯一的 MANUAL_ACK 类缺口，且它不阻塞代码正确性，只影响「该形态值不值得留」。

## 1. 涉及文件清单

### 1.1 新增 crate `adapters/tools-memory/`

| 文件 | 内容 |
|---|---|
| `Cargo.toml` | `ys-core` / `ys-tool` / `serde` / `serde_json`；**tokio 只在 `[dev-dependencies]`**（照 `tools-todo`，生产落盘走 `std::fs`） |
| `src/lib.rs` | `//!` 分工表 + 三条硬规则 + 「本 crate 绝不 `print`」；`pub fn memory_tool(Arc<MemoryStore>, SessionSlot)` |
| `src/entry.rs` | `MemoryEntry` / `normalize_text` / `render_line` / `parse_line` |
| `src/store.rs` | `MemoryStore`：内存镜像 + 两层路径合并 + 原子重写 + 六道护栏 + `take_degraded_hint` |
| `src/render.rs` | `index_block` / `index_hash`：纯函数、字节稳定、首行含 `<memory_index` |
| `src/tool.rs` | `RememberTool`（`add` / `revise` / `retire`） |

### 1.2 改动既有文件

| 文件 | 改动 |
|---|---|
| `Cargo.toml`（workspace） | `members` 加 `"adapters/tools-memory"` |
| `crates/ys-tool/src/lib.rs` | `pub mod slot;` + `pub use slot::SessionSlot;` |
| `crates/ys-tool/src/slot.rs`（**新**） | 从 `adapters/tools-basic/src/background.rs:404` 整体搬来 |
| `adapters/tools-basic/src/background.rs` | `SessionSlot` 定义改 `use ys_tool::SessionSlot;`（内部引用不变） |
| `adapters/tools-basic/src/lib.rs:17` | re-export 加 `SessionSlot`（若原本从 `background` 转出，改为从 `ys_tool` 转出 —— **路径对 app 不变**） |
| `apps/coding-agent/src/memory_inject.rs`（**新**） | `should_inject` / `injection_text`：纯函数，照 `todo_inject.rs` 的形 |
| `apps/coding-agent/src/config.rs` | `RawUserConfig.memory` + `parse_user_config` 校验 + `Config::memory_enabled()` + `MEMORY_ENV` |
| `apps/coding-agent/src/main.rs` | `MemoryStore::open(&[workspace 级, home 级])` 紧挨 `TodoStore::open`（`:3760`）；`startup_hints` 加第五源；`factory.with_memory(...)` |
| `apps/coding-agent/src/assembly.rs` | 父表 `tools.push` 追加 `remember`（在 `:239` 的 `todo` **之后**）；工厂持 `Arc<MemoryStore>` |
| `apps/coding-agent/src/app_loop.rs` | 在清单注入（`:829`）之后再并列一个 `if` 块（目标块注入之后） |
| `apps/coding-agent/src/toolset.rs` | 父表元数断言 15 → 16；`toolset.rs:912` 的漂移记录追加一行 |
| `apps/coding-agent/src/tool_prompts.rs` | `remember` 的 snippet + guideline（追加段末位） |

### 1.3 依赖方向

`adapters/tools-memory` → `ys-core` / `ys-tool`。**没有 adapter → adapter**（这是 §5 与 review P1-4 的落点）。

## 2. 测试合同

| # | 需求 | 验收方法 | 优先级 |
|---|---|---|---|
| N1 | `add` 撞 id 报错、`revise` 未命中报错 | `par-test.sh` 中 `tools-memory` 单测 | 必测 |
| N2 | 超 24 条拒绝、单条 >160 B 拒绝、含换行折成一行 | 同上 | 必测 |
| N3 | 落盘失败 ⇒ `Err` **且内存不变**（目录设只读） | 同上 | 必测 |
| N4 | 两层合并：同 id project 胜；**`/new` 不清空** | 同上 | 必测 |
| N5 | `apply` 后无残留 `*.tmp` | 同上 | 必测 |
| N6 | M1–M5 五条不变量 | `render` 单测 | 必测 |
| N7 | 同条目两次渲染哈希相同；改一字符 ⇒ 哈希变 | `render` 单测（固定向量回归） | 必测 |
| N8 | `should_inject`：空不注 / 同哈希不注 / 压缩后自愈 / `/resume` 旧块重注 | `apps/coding-agent` 单测 | 必测 |
| N9 | `remember` 之后本会话**不重注** | `apps/coding-agent` 单测 | 必测 |
| N10 | 并发 `apply`：内存与磁盘最终一致、无 torn 读 | `store` 单测（两线程） | 必测 |
| N11 | 父表 16 元、`remember` 在追加段末位、子表仍是父表字节前缀 | `toolset.rs` 既有断言改造 | 必测 |
| N12 | 注入块真实 input token 成本对账 | `#[ignore]` e2e，需凭证 | 可推迟 |

**变异靶**（每个单元至少 1–2 条）：去掉任一条硬规则 / 把 `Err` 改回静默 `return` /
把 `fs::write` 挪进锁内 / 渲进 `source` / 去掉 `trust="untrusted"` / 把判据退回「有标记就不注」。
