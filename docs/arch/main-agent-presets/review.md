# 预定义主 agent（内置 `plan`）— 架构质量审核

> 对象：[`design.md`](./design.md)（v1，2026-12-20）+ [`context.md`](./context.md)
> 方法：`arch-validate` 全维度 + 逐条对照真实代码核实（`文件:行号`）。
> 结论：**发现 4 处设计错误（2 处会让「只读」承诺落空）+ 3 处低风险偏差**，已直接修进 `design.md`（v2）。

---

## 1. 总评

| 维度 | 判断 | 一句话 |
|---|---|---|
| 可行性 | 🟢 | 全部落点存在、签名对得上；唯一待实测是 `WorkspaceRo` 的 Landlock 行为 |
| 可维护性（错误传播 / 资源 / 并发） | 🟡→🟢 | 原稿 fail-closed 三处是对的；**缺「拿不到沙箱」与「`sandbox=off`」的判据精确化**（已修） |
| 可理解性 | 🟢 | §1 产物样例齐全，用户走查完整 |
| 简洁性 / 反过度设计 | 🟢 | 无新模块、无 `RoleDef` 新字段、无新命令、无新模式 |
| 性能 / 前缀缓存 | 🟢 | 三处字节锚不动；`plan` 只在被选中时出现 |
| 可靠性（承诺是否成立） | 🔴→🟢 | **原稿两处会让「plan 不改工作区文件」变成假承诺**（已修，见 §2 R1/R2） |

---

## 2. 发现并已修正的错误

### R1（红）`remember` 写的是**工作区内**文件 —— 原稿当成「工作区外」

- 原稿断言：「`remember` 写 `MEMORY.md`…它们不经沙箱」并把它算作「运行态自有落点，不在承诺内」。
- 事实：`Config::memory_roots(cwd)` 的 `roots[0]` 就是 **`<cwd>/.yushan/memory`**（`apps/ys-agent/src/config.rs:684-699`）；`MemoryStore::persist` 写 `roots[0]/MEMORY.md`（`adapters/tools-memory/src/store.rs:583`、`:627`）。
  ⇒ `plan` 下模型调一次 `remember`，就改掉了**工作区里的文件**，与用户原话「plan 只是不改文件」直接冲突。
- 修正：**`plan` 的父表不挂 `remember`**（`append_parent_tools` 按角色过滤末位那一项）。追加段其余项保留。
- 可测：`build_role(plan)` 的父表不含 `remember`；`plan` 下 `remember` 调用得「工具不存在」。

### R2（红）子 agent 逃逸：`write` / `edit` 不经沙箱，`ro` 的 `Exec` 挡不住

- 原稿断言：「派发出去的子 agent 继承同一个 `Exec` ⇒ 子 agent 也写不动工作区」。
- 事实：`write` / `edit` 直接 `tokio::fs`（`adapters/tools-basic/src/write.rs:53`、`edit.rs:944`），**根本不走 `Exec`**；而 `general` / 自定义角色的子表 `allow = None`（`subagent.rs:1382`）⇒ 子表含 `write` / `edit`。
  ⇒ `plan` 下 `subagent_async{agent:"general"}` 就能改工作区 —— 正是 opencode issue #29811 的同类洞。
- 修正：**`plan` 的父表不挂 `subagent_async` / `subagent_list` / `subagent_send`**（无派发能力 ⇒ 逃逸通道消失；`has_subagent` 为假 ⇒ `<available_agents>` 自然不渲染，与 D6 同向）。
- 连带修正：原稿 D3「**不动追加段**」被推翻 → 改为「`plan` 的父表在装配期**减去** 4 个追加段（`remember` + 三个 `subagent_*`），保留 `bash_bg` 与 `todo`」。
- 契约影响：`fp_parent` 锚与「父表必含 `subagent_async`」的既有断言测的是**磁盘/合成角色**（`assembly.rs:782-806` 遍历的是测试构造的 `roles` 数组），不受影响；`plan` 单独断言自己的父表形状。

### R3（黄）`sandbox = "off"` 有**两个**入口，原稿只处理了 `--no-sandbox`

- 原稿只写「`sandbox_override == Some("off")` 不被覆盖」。
- 事实：`config.toml` 的 `sandbox = "off"` 走的是 **`sandbox_config`**（`Config::configured_sandbox`，`config.rs:489`），不是 override（`assembly.rs:225` 传的是 `self.sandbox_override`）。而 `resolve_policy(over, config)` 是 **over 优先**（`launch.rs:19-39`）⇒ 只判 override 会让 `sandbox="off"` 被 `"ro"` 静默覆写。
- 修正：判据写死为**两者都要看**——`sandbox_config == Some("off") || sandbox_override == Some("off")` ⇒ 不钉 `ro`，让 `Exec` 无沙箱 ⇒ 交给 fail-closed。

### R4（黄）TUI 受影响的精确宽度断言远不止两条

- 原稿写「同改两个测试锚」。实测：`crates/ys-tui-coding/src/draw.rs` 有 29 处调用 `status_text`，其中 **5 条精确断言**会被新增的常驻 `agent general` 段改动：
  `:2777`、`:2786-2794`、`:2809`、`:2980`（以及 `:2955` 的角色段样例需同步成新判据）。
- 修正：设计 §7 的 TUI 行改为逐条点名；并明确「`agent general` 段位于 `[goal]` 后、`model` 前 ⇒ 这些断言的期望串要插 `· agent general`」。

### R5（绿）`subagent_async{agent:"plan"}` 的回显文案写错

- 原稿写「既有 `未知角色 plan`」。实际上 `roles::find` 的 Err 文案用的是 `available(defs)`（磁盘清单），所以会是 `未知角色 \`plan\`；可用：reviewer`。要写清：错误文案**只列磁盘角色**（不列 `plan`），反而更好（不诱导模型）。

### R6（绿）内置 `RoleDef` 的 `scope` / 类型细节没定

- `RoleDef.scope: Scope`（`roles.rs:34`）只有 `User` / `Project` 两值，内置定义没有来源。
- 修正：内置合成 `RoleDef.scope = Scope::Project`（不参与 `scan` 去重，只被诊断/展示读）；`find_main` 返回 **owned `RoleDef`**（与 `find` 的 `&RoleDef` 不同，调用方已有 `.cloned()`）。

### R7（绿）`plan` 父表元数写死「15 元」不成立

- `bash_bg` 只在 interactive 有 `backgrounds` 时注入（`assembly.rs:334`）。裸 `-p`/`--json` 没有 `bash_bg`。
- 修正：改为「`plan` 父表 = 基础 9 元 + 保留追加段（interactive: `bash_bg`；恒有 `todo`）」，不写死总数。

---

## 3. 简洁性 / 反过度设计结论

**可删除项（已从设计中剔除，无收益）**：

| 候选 | 删除依据 |
|---|---|
| `RoleDef` 新字段 `origin` / `sandbox` / `surface` | 只有一个内置角色；字段会牵动 4 处手工构造 + 多处精确断言（`assembly.rs:663`、`roles.rs:317`、`subagent.rs:5003`、`app_loop.rs:8926`） |
| `RoleCatalog` 类型 | 仅一个消费者，`find_main`/`agent_order` 两个函数已足够 |
| 磁盘角色 `sandbox:` frontmatter 键 | 无第二消费者，且要动 `skills::Key` 枚举 |
| `resolve_policy` 加参数 | 只改 `build_role` 传的 `over` 即可，不动 `tools-basic` 20 处测试 |
| `/plan` 命令 | ADR-0063 已占名；`/agent plan` 已可用 |

**保留的必要复杂度**：`find_main` 与 `find` 双入口（隔离派发面）、`agent_order` 与 `available` 双清单（隔离提示面）、`Exec::has_sandbox()`（feature 关闭时的可用判据）—— 三条都对应具体故障场景，删除会立即失去隔离。

---

## 4. 风险排序（影响 × 可能性）

| # | 风险 | 影响 | 可能性 | 处置 |
|---|---|---|---|---|
| 1 | `WorkspaceRo` 在本机/各平台真能挡住写 | 高（承诺非空） | 中 | **动手前先实测**：`bash -c 'echo x > f'` 必须被拒；不可用则 fail-closed 拦在切换前 |
| 2 | 用户在 `sandbox="off"` / 无 seabox 环境切 `plan` 被拒 | 中（可用性） | 中 | 设计意图；一行原因 + `general` 照常 |
| 3 | `plan` 的 `<role>` 文案「Calls outside this set are rejected」与实际工具面（仍有 `bash_bg` / `todo`）略有出入 | 低 | 高 | 与既有磁盘角色同形态（既存问题）；`plan` 正文说清 |
| 4 | `agent_order` 新增 `plan` 会让既有 `vec!["general","reviewer"]` 断言变红 | 低 | 高 | 设计已列（`app_loop.rs:8969` 测试同改） |
| 5 | 恒显示 `general` 占用状态行宽度 | 低 | 高 | 段序不变（`[goal]` 后 `model` 前），窄屏仍先掉 `model` |

---

## 5. 改进建议

**易修复（已并入 design v2）**：R1–R7 全部。

**需讨论（不在本轮）**：
- `plan` 是否也该去掉 `todo`（写会话目录，工作区外，但属于「改文件」的字面范围）。**当前保留**：它是 harness 自己的会话状态，不是工作区文件。
- `bash_bg` 的输出文件写 `[paths].bg`（默认工作区外）。若用户把 `[paths].bg` 配到工作区内，则不在承诺内 —— 文档写清。

**架构级（记录、不做）**：
- 若要「磁盘角色也能声明只读 + 沙箱」，那时才需要 `RoleDef.sandbox` 字段与 frontmatter 键（届时接口见 design §10）。
- 若要 `plan` 也能并行调研（派只读子 agent），需要「子面继承父的只读约束」（在 `child_tools` 里对只读父去 `write`/`edit`），是独立一步。

---

## 6. 审核后状态

- 设计已按 R1–R7 修订（`design.md` v2）。
- 无未决项、无红灯残留 ⇒ 满足 `sequential-workflow` C.3 自动放行判据中的「无红灯、无未决项」。
