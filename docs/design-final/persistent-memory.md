# 跨会话长期记忆 — As-built

> 性质：**实际建成记录**（as-built）。只写当前代码的样子。
> 决策依据：[ADR-0076](../../adr/0076-persistent-memory-opt-in-file-store.md)。
> 设计输入：[`docs/arch/persistent-memory/design.md`](../arch/persistent-memory/design.md)。
> 设计计划：`docs/design-plans/completed/2026-11-28-persistent-memory.md`（含 §0.1–§0.6 六处裁定）。
> 执行计划：`docs/exec-plans/completed/2026-11-28-persistent-memory.md`（U1–U7）。
> 日期：2026-11-28

## 一句话

记忆的**真值**是磁盘上的 `MEMORY.md`，`MemoryStore` 只是它的内存镜像；`remember` 是模型唯一的写入面；
回合边界按「索引非空 ∧ 历史里没有当前哈希的标记 ∧ 没有本会话回显」把索引渲染成一条
`Role::Harness` 消息追加到 `messages` 尾部；开关**默认关**。

## 1. 模块与公开 API

### 1.1 `adapters/tools-memory/`（新 crate，3735 行 / 71 测试）

| 文件 | 行 | 职责 |
|---|---|---|
| `lib.rs` | 39 | 模块头分工表 + 三条硬规则 + re-export |
| `entry.rs` | 331 | 条目：`MemoryEntry` / `normalize_text` / `render_line` / `render_disk_line` / `parse_line` / `is_valid_id` / `neutralize_tags` / `disk_body` |
| `render.rs` | 683 | 块渲染：`index_block` / `index_block_with_path` / `marker` / `index_hash` / `header_line` / `omission_line` / `omission_path` |
| `store.rs` | 1475 | 真值：`MemoryStore` / `MemoryReject` / `open` / `reopen` / `snapshot` / `index_block` / `index_hash` / `take_degraded_hint` / `add` / `revise` / `retire` |
| `tool.rs` | 454 | 工具面：`RememberTool` / `remember_tool` |

**三条硬规则**（`lib.rs` 模块头）：真值在磁盘、镜像可重建；坏行丢弃不影响其余行；
本 crate 绝不 `print`（去处由接线器决定）。

### 1.2 `apps/coding-agent/src/memory_inject.rs`（701 行 / 19 测试）

纯函数判据，无 IO。对外两个口：

| 项 | 形态 |
|---|---|
| `should_inject` | `fn(current_hash: u64, block: &str, session: &[Message]) -> bool` |
| `injection_text` | `fn(block: &str) -> String`（恒等，设计 §1.2「块之外一个字都不加」） |

内部判据（`should_inject` 的四支）：

```
注入 ⟺ 索引非空 ∧ NOT (
      历史里存在「哈希 == 当前」的 Harness 消息                        // 稳态
   ∨ (存在 Harness 块 ∧ 最后一个成功的 remember 结果在最后一个块之后   // 本会话已回显
      ∧ 该结果之后没有新的用户回合)
)
```

**两处实现约束**（审查必修，见 design-plan §0.5.1）：

- 块只在 `Role::Harness` 消息的 `ContentBlock::Text` 里认 —— 不扫 `ToolResult`（否则 `remember`
  被拒时回喂的整块索引会被当成「已注入」⇒ 永久不再注入）。
- 「已回显」只认 `is_error == false` 的 `remember` 结果（否则未执行的截断批也算回显）。
- 「本会话」= `remember` 结果之后没有新的 `Role::User` 回合（工具结果回喂也是 `User`，
  故只认带非 `ToolResult` 块的消息）。

### 1.3 `crates/ys-tool/src/slot.rs`（52 行）

`SessionSlot` 从 `adapters/tools-basic/src/background.rs` 上移到 `ys-tool`，
`tools-basic` 以 `pub use` 转出 ⇒ app 侧导入路径零改动。上移理由：`remember` 的 `source`
与后台工具共读同一份会话 id，而 `tools-memory` 不能依赖 `tools-basic`。

## 2. 接线（四个点）

| 位置 | 内容 |
|---|---|
| `main.rs:3790` | `let memory = config.memory_enabled().then(\|\| MemoryStore::open(&Config::memory_roots(&workspace)))` |
| `main.rs:3827` | 启动提示：`take_degraded_hint()` 作 `startup_hints` 第 5 源 |
| `config.rs:661` | `Config::memory_roots(cwd)`（与 `default_skill_roots` 同形） |
| `assembly.rs:190` | `build(workspace)` 开头 `memory.reopen(&Config::memory_roots(workspace))` |
| `assembly.rs:274` | 父表追加段 `todo` 之后 push `remember`（仅 `memory.is_some()`） |
| `app_loop.rs:882` | 回合边界注入（清单 / 目标块之后，同一判据） |
| `main.rs:698` | `-p` / `--json` 的 `inject_memory_if_needed`（与 `app_loop` 逐字同源） |

### 2.1 开关

`Config::memory_enabled()`：`YUSHAN_MEMORY` env（`1/true/yes/on` 开、`0/false/no/off` 关、
非法值记日志后回落）> `config.json` 的 `memory` > **默认 `false`**。

默认关的理由（决策 6）：记忆是**跨会话写出的产物** —— 打开后改变用户磁盘、每会话付固定
token 成本，且**写歪的记忆跨会话静默放大**。这类不可逆风险由用户显式承担。

### 2.2 作用域

`Config::memory_roots(cwd)`：`[<cwd>/.yushan/memory, <home>/.yushan/memory]`，与
`default_skill_roots` 同锚点、同顺序（`roots[0]` = 项目级）。同 `id` 时项目级**整条替换**用户级。

`/new` **不 retarget**（跨会话存活是记忆的全部意义，与 `TodoStore` 有意分歧）；
`/resume` 换工作区 ⇒ `build(workspace)` 里的 `reopen` 重算。

`memory_enabled()` 为假时 `memory` 是 `None`：不读不写盘、不建目录、父表无 `remember`（15 元）。

## 3. 数据格式

```
<workspace>/.yushan/memory/MEMORY.md     # 一层一条：- text (id) {src:<session stem>}
<workspace>/.yushan/memory/RETIRED.md    # 追加式归档，一行同上
```

`{src:...}` **只存不渲** —— 索引块里没有它。理由与会话 id 形态见设计 §4.5 / D10。

坏行丢弃不影响其余行；无版本号。

**标签中和**：条目正文里的 `</memory_index>` / `<memory_index` 在**渲染进块时**转义为
`<\/memory_index>` / `\<memory_index`（`entry::neutralize_tags`）；`render_disk_line` **不**转义
（磁盘真值必须是用户原话）。否则正文可伪造块边界并注入指令。

## 4. 护栏（写入时）

| 护栏 | 行为 |
|---|---|
| `MAX_TEXT_BYTES` = 160 | 超长拒绝 |
| `MAX_ENTRIES` = 24 | 满则拒绝（`MemoryReject::Full` 回喂全量索引） |
| `id` 合法性与唯一 | 重复 `add` 拒绝；`revise` / `retire` 未命中拒绝（`Ambiguous` 文案要求重启后编辑） |
| `MAX_BLOCK_BYTES` = 4096 | 块超预算 ⇒ 省略行（路径取尾部，`MAX_OMISSION_PATH_BYTES` = 256） |
| 原子写 | 同目录 `<name>.<pid>.<seq>.tmp` → `rename` |

## 5. 注入块形态

```
<memory_index v1 fnv1a:XXXXXXXX>
- text (id)
...
</memory_index>
```

首行 `fnv1a:` 后的 8 位是**块正文**的 FNV-1a 取高 32 位（`store.index_hash() >> 32`），
与 `should_inject` 的比较基准**同源**（`block_body` 用 `rfind` 取最后一个闭合标签）。

## 6. 与设计的偏离

| # | 偏离 | 理由 |
|---|---|---|
| 1 | 设计 §7 表写「`toolset.rs` `builtin_plugins` 追加第 12 条声明」 | 实际只在 `assembly` 的父表追加段 —— 进基础表会打破子表前缀契约（`toolset.rs` 前缀断言为准） |
| 2 | 设计 §6 写「紧跟清单注入之后」 | 实际在清单 / 目标块之后（三块判据互不依赖，都是幂等 `Harness` 消息）；已回写设计文档 |
| 3 | `AgentFactory::new` 8 参数 + `too_many_arguments` | `(Arc<MemoryStore>, bool)` 已收成 `Option<Arc<...>>`；余下是工作区无关量各占一位 |
| 4 | 未做设计 §8 风险 1 的「10 个真实会话观察」 | 见 design-plan §0.6；交付时明示 |

## 7. 测试

| 面 | 数量 |
|---|---|
| `ys-tools-memory` | 71 |
| `memory_inject` | 19 |
| `ys-coding-agent` 全体 | 704 |
| `par-test.sh` | 44 个二进制全过 |

关键变异（均已实测变红后再改回）：

- 父表基础段插 `remember` ⇒ 子表前缀断言红（核心不变量）
- `build()` 的 `reopen` 删掉 ⇒ `build_rescopes_memory_to_the_new_workspace` 红
- `reopen` 的 same-roots no-op 去掉 ⇒ 同名用例红
- `reopen` 覆盖 degraded 而非累积 ⇒ `reopen_appends_degraded_hints` 红
- 记忆注入块短路 ⇒ `memory_index_injected_at_turn_boundary_and_not_stacked` 红

## 8. 已知残留

`render.rs::omission_path` 不中和标签串 —— 若 roots 目录名字面含 `</memory_index>`，
省略行会出现第二个闭合标签且在结构闭合之前。触发前提极窄（需克隆进这种目录名），未修。
