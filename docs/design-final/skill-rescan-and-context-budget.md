# 技能重扫、约定上限与落点提示 — As-built

> 性质：**实际建成记录**（as-built）。只写当前代码的样子。
> 决策依据：[ADR-0099](../adr/0099-skill-rescan-and-context-budget.md)。
> 设计输入：[`docs/arch/knowledge-layers-gaps/design.md`](../arch/knowledge-layers-gaps/design.md)
> （探索 [`context.md`](../arch/knowledge-layers-gaps/context.md)、评审 [`review.md`](../arch/knowledge-layers-gaps/review.md)）。
> 设计计划：`docs/design-plans/completed/2026-12-27-knowledge-layers-gaps.md`。
> 执行计划：`docs/exec-plans/completed/2026-12-27-knowledge-layers-gaps.md`（U1–U3）。
> 日期：2026-12-27

## 一句话

技能层不再只在启动扫一次：每回合边界扫盘、逐字段比对，变了才换 `Catalogue` 并重建 agent；
人的约定文件（`AGENTS*.md` 等）加机制性 16 KiB 总量上限，超限整份跳过 + 可见诊断；
`remember(scope=project)` 的结果文本追加「会进 git」，工具 spec 一字不改。

## 交付物

| 路径 | 角色 | 新建？ |
|---|---|---|
| `apps/ys-agent/src/assembly.rs` | `CatalogueCell`（`Mutex<Arc<Catalogue>>`）、`snapshot()` / `swap_if_changed()`、`build_role_with_catalogue`、`skill_roots()`；M1/M4c 用例 | 改 |
| `apps/ys-agent/src/app_loop.rs` | `rescan_skills_if_changed`、`rebuild_agent` / `rebuild_agent_with_catalogue`、`install_agent` 薄包装、`handle_set_cwd` 追加约定诊断；M1–M5/M13 用例 | 改 |
| `apps/ys-agent/src/prompt.rs` | `PROJECT_CONTEXT_BUDGET_BYTES`、`load_project_context(cwd, stop_at)`、`project_context_diags`、注入顺序修正；M6–M10 用例 | 改 |
| `apps/ys-agent/src/main.rs` | `startup_hints` 并入 `project_context_diags` | 改 |
| `adapters/tools-memory/src/tool.rs` | `RememberTool::report` 的 `Scope::Project` 分支追加落点提示；M12 两用例 | 改 |

**未动**：工具 spec（父/子表 JSON）、`Request` 枚举、
`Outbound` / `AgentEvent` 变体、`config.toml` 键表、`.gitignore`、依赖清单、复盘白名单 `ALLOWED`。

## 实际形态

### 技能重扫（U1 + U3）

- `CatalogueCell` 持 `Mutex<Arc<Catalogue>>`：`snapshot()` 只 clone `Arc`（M4c 用 `Arc::ptr_eq` 钉住），
  `swap_if_changed(next)` 用派生 `PartialEq` 逐字段比较，未变返回 `false`。
- `handle_prompt` 开头调 `rescan_skills_if_changed`：**早于** `expand_skill_invocation` 与 `inject_turn_boundary`。
  扫描根来自 `factory.skill_roots(&config.cwd)`（生产 = `Config::default_skill_roots`，测试可覆写隔离真实 HOME）。
- 判据 `fresh == *current`：未变直接返回，不重建、不换快照。
- 变了则先 `current_role`，再 `rebuild_agent_with_catalogue(..., &fresh)`；**先 build 成功、后**
  `swap_if_changed(fresh)` 并写 `config.skills` / `skills_omitted`（M13 不半换，消除 await 窗口）。
  失败只给一行「警告：…」，旧 agent 与旧快照一字不改。
- `rebuild_agent` 是 `/cd`、`/resume`、重扫共用的重建函数，`install_agent` 变成多写 `config.cwd` 的薄包装；
  重扫**不碰** `config.cwd` / `config.meta_agent` / 会话 meta（M4b）。
  四者（agent / subagent / exec / `limits.fixed_prompt_tokens`）一起换，压缩触发点不漂移。
- 扫描诊断与 `project_context_diags` 合并成一行 `Outbound::Output`，绝不进提示词。
- **不做** `/skills reload`、文件监听、每回合无条件重建、放开复盘 `write`（D1/D6）。
  会话中新增 skill 只能靠外部写盘（编辑器 / 另一个终端 / `bash`），下一回合边界即生效。

### 人的约定文件上限（U2）

- `PROJECT_CONTEXT_BUDGET_BYTES = 16 * 1024`，机制常量，**不进 `config.toml`**（M9）。
- 名单封闭为 `AGENTS.override.md` / `AGENTS.md` / `YUSHAN.md`，从 cwd 逐级向上全收；
  返回序 `[全局 ~/.yushan/AGENTS.md, 远祖先, …, cwd]`（M10；全局与祖先共享同一份预算）。
- 预算从 cwd 往远处分：逆着返回序累加，cwd 那份先拿额度，装不下的远处那份整份跳过
  + 一条诊断（含文件名、字节数、已注入份数与字节、剩余额度、本次跳过份数与「拆小 / 移到 docs/」
  建议），**绝不截断**（M6/M7/M8）；`metadata` 后 `read_to_string` 再按实读字节复核，堵 TOCTOU。
- 同内容去重：**已注入**的那份内容记住了，内容逐字节相同的祖先副本（worktree / 拷贝）只注入离
  cwd 最近那份，不再占第二份额度、也不再诊断（否则一份 13 KB 的 AGENTS.md 在 worktree 里
  会被算两遍而被误判超限）。「读到了但装不下」的内容不入去重表 ⇒ 跳过份数等于实际被跳的
  文件数；单份 > 总量者在读正文前就短路，不进内容比对（两份同内容的超限文件各出一条诊断）。
- 诊断绝不进提示词：启动期并入 `startup_hints`，运行期每回合边界独立发一行 `Outbound::Output`
  （与技能目录是否变化解耦），`/cd` 换仓与 `/resume` 恢复工作区成功后也各发一次。
- `load_project_context(cwd, stop_at)` 多一个内部参数：生产恒传 `None`（行为逐字节不变），
  预算测试传自己的隔离根收窄祖先链，使测试产物能留在仓库 `./tmp` 而不撞仓库根 `AGENTS.md`。
- **顺序修正是一次性提示词字节变化**：旧实现 `files.reverse()` 让全局落在最后；现在全局最前。
  升级后首轮全价（D4b）。

### `remember(scope=project)` 落点提示（U2）

- `Scope::Project` 结果文本尾部追加 `（写在 .yushan/memory/MEMORY.md，在工作区内、会进 git）`；
  `Scope::User` 分支返回 `""`，用户画像文案与默认 `user` 文案一字不改（M12）。
- 工具 spec 不改；`ys-tools-memory` 不认识 `ys-loop` / `ys-runtime` / `ys-component`；绝不 `print`。
- **不加 `.yushan/memory/` 到 `.gitignore`**：是否提交由上层项目决定。

## 与设计的偏差

1. **M13 的实现顺序改为「先 build 后 swap」的显式传参版**（设计与 exec-plan 原写「先 build 后 swap」
   但实现路径未指定）：`AgentFactory::build_role_with_catalogue` 与 `rebuild_agent_with_catalogue`
   把 `fresh` 显式传给构建，避免「先 swap 再 build + 失败回滚」在 `fold_plugins` 的 await 窗口里
   暴露「新快照 + 旧 agent」。语义与设计 M13 一致，且更强。
2. **harness 的扫描根覆写**：`AgentFactory` 多一个 `#[cfg(test)] with_skill_roots_override`，
   使测试只扫自己的项目根、不依赖进程级 `HOME` 改写；生产侧 `None` 逐字节不变。
3. **`load_project_context` 多一个 `stop_at` 内部参数**：只为测试祖先链收窄；生产 `None` 逐字节不变。
4. **U1 未修 P2**：`swap_if_changed` 比较整个 `Catalogue`（含 `model_visible=false` 的 `entries`），
   仅 `lines` 不变而 `entries` 变化时也会触发重建；无正确性损害，属可接受开销。

## 测试资产

- `apps/ys-agent/src/assembly.rs`：M1 不变不换、M4c `Arc::ptr_eq`、同长度不同内容必换。
- `apps/ys-agent/src/app_loop.rs`：M1/M2/M3 盘不变两回合提示词与固定开销不变、盘变目录段前缀不变；
  M4/M4b 新 skill 进下一回合 system 且不碰 cwd/meta；M5 `/cd` 可见新仓 skill；
  M13 重扫失败不半换；`/cd` 约定诊断。
- `apps/ys-agent/src/prompt.rs`：M6 5×8 KiB 总量 ≤ 16 KiB、M7 逐字节滑窗不泄任何 64 B 窗口、
  M8 诊断不进提示词、M9 常量不进 config 键表、M10 全局最前 cwd 最后、全局与祖先共享一份预算；
  `duplicate_content_counts_once`（同内容副本只算一份、留 cwd 那份）、
  `budget_is_allocated_from_cwd_outward`（近者先拿额度）、`diag_reports_actual_skipped_count`（诊断写实际份数）。
- `adapters/tools-memory/src/tool.rs`：M12 `project` 含「会进 git」、`user` 不含。

**变异证据**：截断注入 ⇒ M7 变红；顺序颠倒 ⇒ M10 变红；去掉重扫相等短路 ⇒ 7 条既有用例变红；
去掉 `swap_if_changed` ⇒ M4/M4b 变红；去掉同内容去重 ⇒ `duplicate_content_counts_once` 变红；
预算改回正序累加 ⇒ `budget_is_allocated_from_cwd_outward` 等 4 条变红；
诊断写死「1 份」 ⇒ `diag_reports_actual_skipped_count` 变红。

## 相关文档

- [`../arch/knowledge-layers-gaps/design.md`](../arch/knowledge-layers-gaps/design.md) — 设计
- [`../adr/0099-skill-rescan-and-context-budget.md`](../adr/0099-skill-rescan-and-context-budget.md) — 决策记录
- [`./skills.md`](./skills.md) — 技能底座 as-built（本轮在其上加了回合边界重扫）
- [`./self-learning-loop.md`](./self-learning-loop.md) — 知识分层已落地部分 as-built
