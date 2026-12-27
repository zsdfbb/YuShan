# 知识分层剩下的两层 — 架构质量分析

> 性质：**质量分析报告**（arch-validate 产物），不是设计。
> 对象：[`design.md`](./design.md)（311 行）+ [`adr-0099`](../../adr/0099-skill-rescan-and-context-budget.md)
> 上游：[`context.md`](./context.md)（arch-explore）、[`../knowledge-layers/design.md`](../knowledge-layers/design.md)（顶层）
> 日期：2026-12-27 ｜ 基线：`master`（`f709c04`）+ 未提交的文案改动

## 1. 结论摘要

**可行，但有一处前提错了（R1）与两处落点写着但不成立（R2/R3）—— 修掉即可，不必动方案主干。**

| 维度 | 判断 | 一句话 |
|---|---|---|
| 可行性 | 🟡 | 主干可实现（`install_agent` 复用成立）；但 **S1 的触发者不存在**：复盘白名单没有 `write`，没有任何现有路径会在会话中写 `SKILL.md` |
| 可维护性 | 🟢 | `CatalogueCell` 是唯一可变点且只放 catalogue；失败分支「保留旧快照」写清楚了 |
| 可理解性 | 🟡 | §1 三个产物样例质量高；但 §3 数据流里的 `install_agent` 调用**签名不匹配**（它要 `&mut Config` 且会写 `cwd`） |
| 性能与可靠性 | 🟢 | 成本账算得实（0 token / 0.3–1.5 ms 有依据）；「不变不重建」是正确的主约束 |
| 简洁性 | 🟡 | 有一项可删（D6 里的「不做 `/skills reload`」不必要地写死了结论），一处可简（D4 的顺序修正扩大了改动面） |

## 2. 关键发现（按影响 × 可能性排序）

### 🔴 R1 · S1 场景的触发者不存在 —— 复盘写不了 `SKILL.md`

`design.md` §1.4 第 3 步与 §4 的 M5 都把「会话中途写出 `SKILL.md`」当主场景，
但复盘回合的工具白名单是：

```
apps/ys-agent/src/reflect.rs:26  ALLOWED = &["remember", "read", "grep", "find", "ls"]
```

**没有 `write`**（`reflect.rs:116` 的 `ApprovalGate` 在运行期拒掉白名单外的工具）。
`context.md` S1 写的「复盘回合写出一份新 `SKILL.md`」与 `design-learning.md` §10 的
「`scope` 是闭集，加第三个值就走同一条路」都还是**设计意图**，代码里没有这条路径。

**后果**：D1 的「每回合边界扫盘」在今天**永远比对不出变化**（除非用户用外部编辑器改盘）。
功能是对的（它把机制准备好了），但设计把「目前只有外部写盘能触发」写成了「复盘会触发」——
实施时会被误当成「应该已经生效」而漏掉 `write` 白名单这条。

**建议（必须，二选一，写进 design §1.4）**：

- **甲（保守）**：S1 改成「用户在外部编辑器/另一个终端建 `SKILL.md`」；`write` 白名单留白并
  在 §9「明确不做」里点明「复盘不许写 skill 文件」（与 `design-learning.md` §9 的
  「不做技能正文的自动改写」一致）。
- **乙（放开）**：`ALLOWED` 加 `write` 并把「只准写 `.yushan/skills/**`」写进审批器判据 ——
  但这是**扩大自学习权限**，是另一条 ADR 的量级，**不建议在本需求里顺手做**。

### 🟡 R2 · §3 数据流里的 `install_agent` 调用不成立

`design.md` §3 写 `install_agent(&factory, ..)`，`adr-0099` 决策 2 也这么写。实际签名：

```rust
app_loop.rs:1857  async fn install_agent(
    factory: &AgentFactory, todo, memory,
    agent: &mut Agent, config: &mut Config, subagent, exec,
    target_path: &Path, role: Option<&RoleDef>,
) -> Result<(), String>
```

三处不匹配，每处都会带来副作用：

| 事实 | 后果 |
|---|---|
| 它**无条件**执行 `config.cwd = target_path`（`app_loop.rs:1878`） | 技能重扫时 `target_path` 就是当前 `cwd` ⇒ 无害，但这是**巧合**而不是设计保证的 |
| 它先跑 `fold_plugins`（探沙箱 + 折表，`app_loop.rs:1868`） | 每次重扫多付一次插件折表（probe 有缓存，`assembly.rs:262`，所以只是 `fold_plugin_tools` 的开销） |
| 它返回**面向 `/cd` 的文案** `"无法切换到工作区（{e}）"`（`app_loop.rs:1873`） | 重扫失败时会显示「无法切换到工作区」——用户没切工作区，文案骗人 |

**建议（易修复）**：把 §3 的调用具体化，并选一条：

- **甲（推荐）**：抽一个 `rebuild_agent(factory, .., cwd, role, reason)` 供 `/cd`、`/resume`、
  技能重扫三方共用，`install_agent` 变成它的一层薄包装（错误文案由 `reason` 决定）；
- **乙**：重扫路径直接调 `build_role_with_plugins` + `fold_plugins` 两行，**不碰 `config.cwd`**
  也不复用 `/cd` 的错误文案。

同时把 §4 的 M4 补成「重扫**不改** `config.cwd` / 不写 `meta`」（注入「重扫也走 install_agent
的写 cwd 那半」⇒ 红）。

### 🟡 R3 · 「技能段之后只有一点点」与事实不符，§1.1 已正确但 §5 的成本账用了旧口径

`design.md` §1.1 说对了（段序 `base → role → agents → skills → channel`，`prompt.rs:55-72`），
§6 风险第一条也认了。但 **§5 成本表第一行仍写「1 次失效 ≈ 重算 skills 段之后的部分」**——
那正是 §1.1 推翻的口径。

**建议（易修复）**：§5 第一行改成「1 次失效 = 重算 **skills 段之后全部内容**（role +
agents + channel）+ **全部历史**」，与 §1.1/§6 一致。这条改的是数字口径，不改结论
（结论仍是「尽量别失效」，只是失效更贵了，反而更支持 D1）。

### 🟡 R4 · D4 的「顺序修正」是**独立的字节变化**，被混进了「加预算」这条决策

`design.md` §1.2 实测「本仓今天零触发」是 D4 的核心说服力（现有提示词逐字节不变）。
但 D4 又顺带修了顺序（`prompt.rs:371` 的 `files.reverse()` 把全局放到最后）：

| 项 | 是否改提示词字节 |
|---|---|
| 加 16 KiB 预算（本仓 13735 B < 16384 B） | **不改** |
| 修注入顺序（全局位置从最后 → 最前） | **改**（每个用户升级后第一轮全额） |

两件事捆在一条决策里 ⇒ 「零触发」这个卖点被自己抵消了，且顺序修正**没有单独的需求依据**
（它是候选 C 顺手发现的 bug）。

**建议（需讨论）**：把顺序修正拆成独立一条（D4b）并给出「不做会怎样」：
不做 ⇒ 全局约定排在 cwd 约定之后，与 `prompt.rs:344` 的文档矛盾（文档骗人），
且 cwd 文件改动时有效前缀更短。**若接受**，就在 §5 明写「本轮有一次性的提示词字节变化」；
**若不接受**，改成「只把文档改对，不动顺序」—— 那是零成本。

### 🟡 R5 · `CatalogueCell` 的锁被放进了 `AgentFactory`，而工厂是 `&self` 跨 await 借用的

`AgentFactory` 是整个 app 生命期的单例（`app_loop.rs:263` 的 `AppState.factory`），
6 处以 `&AgentFactory` 借用（`app_loop.rs:1833/1858/1901/1915/2030`、`main.rs:3172`）。
设计选 `Mutex<Catalogue>`（而非 `RwLock`）是对的：读者只 `snapshot()`（clone 一个 `Arc`），
但**没有写清楚 `snapshot()` 返回什么**。若返回 `Catalogue` 的 clone，每次读都 clone
`Vec<SkillEntry>`（35 条 ⇒ 每份含 2 个 `String` + `PathBuf`）；若返回 `Arc<Catalogue>`，
读者侧 4 处签名全要改。

**建议（易修复）**：在设计里把 cell 的接口写死：

```rust
pub(crate) struct CatalogueCell { inner: Mutex<Arc<Catalogue>> }
impl CatalogueCell {
    pub(crate) fn snapshot(&self) -> Arc<Catalogue>;         // 读者侧零改动（`&Catalogue` 自动 deref）
    pub(crate) fn swap_if_changed(&self, next: Catalogue) -> bool;
}
```

并加一条不变量：**`snapshot()` 不 clone 内容**（注入「返回 `Catalogue` clone」⇒
测 `Arc::ptr_eq` 两次调用同一个地址 ⇒ 红）。现有 4 个读者取 `&self.catalogue` 的地方
（`assembly.rs:286/316/415/431`）改 `&cell.snapshot()` 即可，`&Arc<T>` deref 成 `&T` 不破签名。

### 🟢 R6 · 「每回合扫盘」的 IO 数字有一个隐含前提没写

§5 写「扫 35 份 `SKILL.md` 前 4 KiB ⇒ ≤140 KiB」。前提是**两份根都存在**且**每份都读满 4 KiB**
（`skills.rs:9 HEAD_BYTES`）。本仓实测：用户级 39 个条目、项目级 0 个（`.yushan/skills` 不存在），
所以实际是「39 次 `open` + `read(4 KiB)`」。这个数字本身没问题，但 §5 没写「N = 两个根的条目之和」
与「`read_dir` 两次，不下探子目录（`scan_root` 只下一层）」。**建议补一句口径**，否则后来人按
「35 份」抄会以为是个固定数。

### 🟢 R7 · `load_project_context` 改签名的影响面已核，但 §2 表里漏了一处调用点

设计 §2 只说改 `load_project_context`（`prompt.rs:345`）与 `try_load`（`:375`）。
实际调用点只有一处（`prompt.rs:149`，在 `build_base_blocks` 内），**但** `prompt.rs:1129`
的既有测试 `project_context_search_list_is_closed` 直接调它并 `.iter()` 拿 `Vec<ContextFile>`；
改返回 tuple 后该测试要跟着改成 `.0.iter()`。设计 §7 测试矩阵没提这条既改用例。

**建议（易修复）**：§7 补一行「既有用例 `project_context_search_list_is_closed` 随签名改」（不是新用例，是改既有）。

## 3. 简洁性与反过度设计

### 可删除 / 可简化（按收益排序）

| # | 项 | 删除依据 | 风险 | 建议 |
|---|---|---|---|---|
| 1 | `design.md` §9 / D6 里「**不做** `/skills reload`」的反复强调（§1.5 D6、§8 D1 否决、§8 D6、§9 第一条两处） | 同一件事在 4 处说了 4 遍；`design.md` 已有 §8 一条否决 + §9 一条「不做」 | 无 | 压成 §8 一处 + §9 一行 |
| 2 | `adr-0099` 决策 6 的「**不加** `.gitignore`」与「不改 spec」 | 这两条是**对上下文既有事实的处置**，不是本 ADR 的架构决策（`.gitignore` 现状属 `persistent-memory/design.md:395` 的既有口径） | 无 | 降为 §「影响」里的一句 |
| 3 | §4 的 M13「协议未扩」 | 它锚的是**既有**不变量（`Outbound` / `AgentEvent` 变体集合），本设计根本没碰协议层 —— 这条检查和别的检查重复（`request.rs` 的既有 roundtrip 断言已守） | 极低 | 可删；保留也行（自文档） |
| 4 | §6 风险表最后一行（TOCTOU） | 注释里已写「接受」，而风险表要求每条有「处置」—— 现在处置是「接受」，等于不处置 | 无 | 并进 §6 第一条或删 |

### 确认**不是**过度设计（留）

- **`CatalogueCell`**：唯一可变点，替代候选 B 的 `LayerSource` + `LayerStore` + `Arc<RwLock>`。
  删除测试：移掉它 ⇒ 快照没法换（`AgentFactory` 是 `&self`）⇒ 需求失败。**留**。
- **每回合扫盘（而非显式命令）**：删除测试：移掉 ⇒ S1 主路径看不见，用户要手工敲命令。**留**。
- **16 KiB 常量而非配置项**：`design.md` §8 ③「上限是机制不是配置项」；删除测试：
  做成配置项 ⇒ 无用户会改（§8 的配置必要性判据）。**留**。
- **顺带修 `session-cwd-switch` D6 的已知副作用**：不是新机制，是同一处重扫的自然结果。**留**。

### 配置必要性

无新增配置项 ✅（`PROJECT_CONTEXT_BUDGET_BYTES` 是常量；`CatalogueCell` 无配置）。

## 4. 改进建议（分层）

### 易修复（实施前直接改文档）

1. **R1**：§1.4 / §4 M5 / §8 D1 的「复盘写出 `SKILL.md`」改成「外部写盘」（甲），
   §9 加一行「复盘不许写 skill 文件（白名单无 `write`）」。
2. **R2**：§3 数据流的 `install_agent` 换成明确的两行（`fold_plugins` + `build_role_with_plugins`）
   或「抽共用 `rebuild_agent`」；M4 补「重扫不改 `config.cwd`」。
3. **R3**：§5 第一行的失效口径改成「skills 段之后全部内容 + 全部历史」。
4. **R5**：把 `CatalogueCell` 接口写死（`snapshot() -> Arc<Catalogue>`），加 `Arc::ptr_eq` 不变量。
5. **R7**：§7 补「既有用例 `project_context_search_list_is_closed` 随签名改」。
6. **R6**：§5 补一句「N = 两个扫描根的条目之和；`scan_root` 只下一层」。

### 需讨论（要一个决定）

7. **R4**：顺序修正要不要做？（做 ⇒ 一轮一次性全价但文档与行为一致；不做 ⇒ 只改文档，零成本）
8. **R1 的乙案**：要不要让自学习能写 skill 文件？（**建议不做**，那是自学习权限扩大的独立 ADR）

### 架构级

无。方案主干（每回合扫盘 + 字节比对 + 只走重装配 + 16 KiB 机制上限 + 不动协议）成立，
不需要重做。

## 5. 若采纳这些修改，设计文档的改动清单

| 文件 | 改哪 |
|---|---|
| `design.md` §1.4 / §4 M5 / §8 D1 | R1：场景触发者改成「外部写盘」 |
| `design.md` §3 | R2：`install_agent` 调用具体化；M4 补「不改 cwd」 |
| `design.md` §4 | R5：加 `Arc::ptr_eq` 不变量；R3 无需改这里 |
| `design.md` §5 | R2/R3/R6：失效口径 + 扫描条目口径 |
| `design.md` §7 | R7：补既有用例改用例 |
| `design.md` §9 + §8 D6 | 简洁性 #1：去掉重复的「不做 `/skills reload`」 |
| `design.md` §8 D4 | R4：顺序修正拆成 D4b（若决定做） |
| `adr-0099` 决策 6 | 简洁性 #2：`.gitignore` 那句降为「影响」 |

## 6. 闭环记录（2026-12-27）

上述发现已全部处置，design.md 与 adr-0099 已同步修订；本节是放行前的复核结论。

| 项 | 处置 | 落点 |
|---|---|---|
| 🔴 R1 复盘写不了 `SKILL.md` | **闭环**：场景改成「外部写盘」，§9 明写不放开 `write` 白名单 | `design.md` §1 / §1.4 / §9、adr-0099 决策 1 |
| 🟡 R2 `install_agent` 调用不成立 | **闭环**：抽 `rebuild_agent(.., reason)` 三方共用，重扫不碰 `config.cwd` | `design.md` §2 / §3 / §8 D2、adr-0099 决策 2 |
| 🟡 R3 §5 失效口径 | **闭环**：改成「skills 段之后全部内容 + 全部历史」 | `design.md` §5 |
| 🟡 R4 顺序修正 | **已决定做**，拆成独立 D4b 并写明一次性字节变化 | `design.md` §1.5 D4b / §5 / §8 D4b、adr-0099 决策 5 |
| 🟡 R5 `CatalogueCell` 接口 | **闭环**：`Mutex<Arc<Catalogue>>`、`snapshot() -> Arc<Catalogue>`、M4c `Arc::ptr_eq` | `design.md` §2 / §4 M4c / §8 D3、adr-0099 决策 3 |
| 🟢 R6 IO 口径 | **闭环**：补「N = 两个扫描根条目之和，`scan_root` 只下一层」 | `design.md` §5 |
| 🟢 R7 既有用例 | **闭环**：§7 补 `project_context_search_list_is_closed` 随签名改 | `design.md` §7 |
| 简洁性 #1–#4 | **闭环**：重复论证压到 2 处、`.gitignore` 降为既有口径、M13 换成「重扫失败不半换」、TOCTOU 处置写明 | `design.md` §8/§9、adr-0099 决策 6 |

**结论：无红灯、无未决项**，可进入 sequential-workflow 的放行判定。
