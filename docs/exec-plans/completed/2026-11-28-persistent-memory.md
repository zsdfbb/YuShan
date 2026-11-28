# 执行计划：persistent-memory（跨会话长期记忆）

> 对应设计：`docs/arch/persistent-memory/design.md`
> 对应设计计划：`docs/design-plans/completed/2026-11-28-persistent-memory.md`（含 Phase 1 的三处裁定）
> 决策记录：ADR-0076
> 日期：2026-11-28
> 纪律：每个 `impl` 与它的 `test` 成对；同单元文件集互不相交；构建/测试入口
> `./scripts/cargo-build.sh` / `./scripts/par-test.sh`（**不用**裸 `cargo`）。

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|---|---|---|---|---|---|
| U1 | `SessionSlot` 搬到 `ys-tool` 后**所有既有调用点路径不变**，后台命令行为逐字节不变 | `crates/ys-tool/src/**`, `adapters/tools-basic/src/background.rs`, `adapters/tools-basic/src/lib.rs` | — | S | deep |
| U2 | `render` 的五条不变量（M1–M5）成立且字节稳定，注入块恒 ≤4 KB | `adapters/tools-memory/src/render.rs`, `adapters/tools-memory/src/entry.rs`, `adapters/tools-memory/Cargo.toml`, `Cargo.toml` | — | M | deep |
| U3 | `store` 六道护栏全在结构侧；**落盘失败 ⇒ `Err` 且内存不变**；`/new` 不清空 | `adapters/tools-memory/src/store.rs`, `adapters/tools-memory/src/lib.rs` | U2 | L | deep |
| U4 | `remember` 三动作闭集；拒绝原因回喂模型；**不声明** `is_concurrency_safe` | `adapters/tools-memory/src/tool.rs` | U1, U2 | M | deep |
| U5 | 注入判据 = 索引非空 ∧ 历史无同哈希标记；`/resume` 旧块重注、压缩后自愈 | `apps/coding-agent/src/memory_inject.rs` | U2 | S | deep |
| U6 | 开关默认关；`remember` 的 prompt 声明进父表追加段末位 | `apps/coding-agent/src/config.rs`, `apps/coding-agent/src/tool_prompts.rs` | U3, U4 | S | deep |
| U7 | 端到端接线：父表 16 元且子表仍是父表字节前缀；`main` 建 store、`app_loop` 注入 | `apps/coding-agent/src/toolset.rs`, `apps/coding-agent/src/assembly.rs`, `apps/coding-agent/src/main.rs`, `apps/coding-agent/src/app_loop.rs` | U5, U6 | M | deep |

**拓扑序**：{U1, U2} → {U3, U4, U5} → U6 → U7。
U1 与 U2 文件集互不相交且无依赖，开局即可并行；U3 / U4 / U5 三者亦然。最大并行 3。
U4 依赖 U1 是因为 `remember` 要持 `ys_tool::SessionSlot` 写 `source`；U3 不需要它。

## 单元详情

### U1 — `SessionSlot` 提到 `ys-tool`（纯搬家，零行为变化）

- **不变量**：搬家后 `apps/coding-agent` 侧一行不改（6 处 `ys_tools_basic::SessionSlot` 仍可编译）；
  `background.rs` 内部 30+ 引用仍走 `crate::background::SessionSlot`（re-export 兜住）。
- **files**：`crates/ys-tool/src/slot.rs`（新）、`crates/ys-tool/src/lib.rs`、
  `adapters/tools-basic/src/background.rs`、`adapters/tools-basic/src/lib.rs`
- **验证命令**：`./scripts/cargo-build.sh check -p ys-tool -p ys-tools-basic -p ys-coding-agent`
- **变异靶**：把 `ys-tool` 的 re-export 删掉 ⇒ `tools-basic` 编译失败（证明真的搬过去了，不是复制两份）。

### U2 — `entry` + `render`（纯函数层）

- **不变量**：M1 空则空串；M2 同输入两次逐字节相同且乱序输入输出不变；M3 任意 N（含 10 000）
  `index_block().len() <= 4096` 恒成立；M4 白名单不出现 8 位以上纯数字串；M5 首行
  `<memory_index v1 fnv1a:xxxxxxxx trust="untrusted">`、末行 `</memory_index>` 且自验句在其后。
- **files**：`adapters/tools-memory/src/render.rs`、`adapters/tools-memory/src/entry.rs`、
  `adapters/tools-memory/Cargo.toml`、workspace `Cargo.toml` 的 members 行
- **验证命令**：`./scripts/cargo-build.sh test -p ys-tools-memory`
- **变异靶**：渲进 `source` ⇒ M4 红；去掉 `trust="untrusted"` ⇒ M5 红；判序改成输入序 ⇒ M2 红。
- **交付物**：`index_hash()` 用**手写 FNV-1a**（照 `adapters/tools-web/src/store.rs:243`，
  不用 `DefaultHasher` —— 跨 Rust 版本不稳定，而它要与别的进程写进会话文件里的旧标记比较）。

### U3 — `store`（六道护栏 + 原子写 + 双层合并）

- **不变量**：① 单条 ≤160 B、强制单行；② `add` 撞 id ⇒ `Err`、`revise` 未精确命中一条 ⇒ `Err`；
  ③ ≤24 条 / ≤4 KB 超限 ⇒ `Err` 并回喂索引；④ `source` 只存不渲；⑤ 两层同 id project 整条替换；
  ⑥ **落盘失败 ⇒ `Err` 且内存不动**（先落盘后改内存）；`/new` **绝不** retarget。
- **files**：`adapters/tools-memory/src/store.rs`、`adapters/tools-memory/src/lib.rs`
- **验证命令**：`./scripts/cargo-build.sh test -p ys-tools-memory`
- **变异靶**：`Err` 改回静默 `return` ⇒ N3 红；抄 `retarget` ⇒ N4 红；只写不 `rename` ⇒ N5 红。
- **硬约束**：tmp 名 `<stem>.<pid>.<进程内原子序号>.tmp`（`AGENTS.md` 的并行安全约定）；
  `Mutex` 只护内存镜像，`std::fs` **全在锁外**。
- **注释硬约束**（设计 §4.8 要求）：模块头 + `apply` 上方必须写明「与 `TodoStore` 同形不同语义 ——
  那边内存是真值、这边磁盘是真值」，否则后来者照抄 `save` 会把静默丢数据拿回来。

### U4 — `RememberTool`（三动作闭集）

- **不变量**：入参错误 ⇒ `ToolResult{is_error:true}`（模型可见），**不是** `Err`（不中断循环）；
  store 拒绝 ⇒ 同样回喂 `is_error`；成功 ⇒ 回显写入的那一行 + `已用 n/24`。
- **files**：`adapters/tools-memory/src/tool.rs`
- **验证命令**：`./scripts/cargo-build.sh test -p ys-tools-memory`
- **变异靶**：把拒绝改成 `Err` ⇒ 「模型能改正」用例红；声明 `is_concurrency_safe` ⇒ 断言红。

### U5 — `memory_inject`（纯函数判据）

- **不变量**：注入 ⟺ 索引非空 ∧ 历史里不存在「哈希 == 当前内容哈希」的 `<memory_index` 标记。
  无 `last_injected_rev` —— 哈希判据**没有清零动作**，因此没有「忘了清零」这个失效路径。
- **files**：`apps/coding-agent/src/memory_inject.rs`
- **验证命令**：`./scripts/cargo-build.sh test -p ys-coding-agent memory_inject`
- **变异靶**：判据退回「有标记就不注」⇒ `/resume` 用例红；删「找不到标记」分支 ⇒ 压缩自愈红。

### U6 — 开关 + prompt 声明

- **不变量**：默认关（env > `config.json` > `false`，非法值记日志后回落）；
  `remember` 的 snippet + guideline 直接追加在 `todo` 之后，**不动既有条目**。
- **files**：`apps/coding-agent/src/config.rs`、`apps/coding-agent/src/tool_prompts.rs`
- **验证命令**：`./scripts/cargo-build.sh test -p ys-coding-agent config tool_prompts`
- **变异靶**：默认改 `true` ⇒ 用例红；env 优先级反转 ⇒ 用例红。
- **与 U7 的分工**：本单元**不**改任何元数断言、不碰工具表 —— 否则「断言 16 元但工具未加」会让测试红。

### U7 — 端到端接线（父表 15 → 16）

- **不变量**：`remember` 排在追加段**末位**（`todo` 之后）⇒ 子表 11 元仍是父表 JSON 的
  **字节前缀**；`main` 建 store 紧挨 `TodoStore::open`；启动期提示并入 `startup_hints`
  同一条（绝不覆盖）；`app_loop` 在清单注入之后再并列一块。
- **files**：`apps/coding-agent/src/toolset.rs`、`apps/coding-agent/src/assembly.rs`、
  `apps/coding-agent/src/main.rs`、`apps/coding-agent/src/app_loop.rs`
- **验证命令**：`./scripts/par-test.sh`（全量）+ `./scripts/cargo-build.sh clippy --all-targets`
- **变异靶**：把 `remember` 挪进 `build_tools` 的 11 元基础表 ⇒ 子表不再是父表前缀，用例红；
  `app_loop` 注入块删掉 ⇒ 端到端用例红；`startup_hints` 用 `=` 覆盖 ⇒ 五源合并用例红。

## 不在本计划内（明确不做）

- 设计 §8 风险 1 的最小验证（跑 10 个真实会话读主动 `read` 率）—— 需用户配合，交付时说明。
- N12 的 e2e 真实 token 对账（`#[ignore]`，需凭证）。
- 设计 §10 列出的全部条目（embedding / sqlite / 后台作业 / `kind` / 锁文件 / 脱敏器等）。
