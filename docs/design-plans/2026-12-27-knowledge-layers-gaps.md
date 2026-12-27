# 知识分层剩下的两层 — 设计计划

## 背景

- 设计正文：`docs/arch/knowledge-layers-gaps/design.md`（347 行，已按 review 修订定稿）。
  评审与闭环记录：同目录 `review.md`（§6「无红灯、无未决项」）。
  决策：`docs/adr/0099-skill-rescan-and-context-budget.md`。
  上下文：`docs/arch/knowledge-layers-gaps/context.md`。
- 现状：① 技能层只在启动扫一次（`Config.skills` 启动期写一次、`AgentFactory.catalogue` 不可变）；
  ② `load_project_context` 无字节上限全量读入；③ 落点取向默认 `user` 的文案已改但未提交（见下「工作区前提」）。
- 目标：① 会话中途写到盘上的 `SKILL.md` 下一回合就能用上（每回合扫盘 + 字节比对，变了才换）；
  ② 人的约定文件总量 16 KiB 上限 + 可见诊断 + 修正注入顺序；③ `remember(scope=project)` 结果文本提示「会进 git」。

## 设计（as-designed，逐条对齐 `design.md` §1.5 决策表）

- **D1 技能重扫**：`handle_prompt` 开头扫 `Config::default_skill_roots(config.cwd)` →
  `skills::catalogue` → `CatalogueCell.swap_if_changed(fresh)`；**字节没变就不重建**（0 token）。
  今天能在会话中写 `SKILL.md` 的只有外部写盘（编辑器 / 另一个终端 / `bash` 工具），
  复盘白名单没有 `write`，本设计不放开。
- **D2 重装配**：抽 `rebuild_agent(factory, .., cwd, role, reason)` 供 `/cd`、`/resume`、技能重扫三方共用；
  `install_agent` 变成它的一层薄包装（多写 `config.cwd`）。重扫**不碰 `config.cwd` / 不写 meta**；
  `limits.fixed_prompt_tokens` 随 `build_role_with_plugins` 自动重算；失败时先 build 再 swap，绝不半换。
- **D3 `CatalogueCell`**：`Mutex<Arc<Catalogue>>`，`snapshot() -> Arc<Catalogue>`（不 clone 内容，
  4 处读者 `&self.catalogue` 改 `&self.catalogue.snapshot()` 即零签名变化），`swap_if_changed(新) -> bool`。
  不给 `Agent` 加 `set_system_prompt`。
- **D4 约定文件上限**：`PROJECT_CONTEXT_BUDGET_BYTES = 16 * 1024`（总量、机制常量不进 `config.toml`），
  按「全局 → 远祖先 → 近祖先 → cwd」累加；放不下的那一份**整份跳过**（不截断）+ 一条可见诊断
  （绝不进提示词；启动期并入 `startup_hints`，运行期一行 `Outbound::Output`）。
- **D4b 顺序修正**：`prompt.rs:371` 的 `files.reverse()` 把全局放到了最后，与 `prompt.rs:344` 的
  文档相反 ⇒ 改成 `[全局, 远祖先, …, cwd]`。**知情接受**一次性提示词字节变化（升级后首轮全价）。
- **D5 落点提示**：`RememberTool::report` 的 `Scope::Project` 分支追加「（写在 .yushan/memory/MEMORY.md，
  在工作区内、会进 git）」；`scope=user` 一字不改；**不改工具 spec**（`fp_parent` 锚不动）、不加 `.gitignore`。
- **D6 明确不做**：`/skills reload`、文件监听/新依赖、每回合无条件重建、截断 `AGENTS*.md`、
  单文件上限、配置项、给 `Agent` 加 setter、把 `write` 加进复盘白名单、新增 `Outbound`/`AgentEvent` 变体。

## Phase 1 核实结果与偏差处置

7/7 通过。3 处行号漂移（前一轮未提交的文案改动引起）已在本计划前修正到 design.md 与 adr-0099：

| 设计原文 | 实际 | 处置 |
|---|---|---|
| `main.rs:1370`（压缩触发判据） | `main.rs:1403` | 已改 |
| `main.rs:1395`（`startup_hints`） | `main.rs:1429` | 已改 |

其余核实：所有文件路径真实存在；`skills::scan`/`catalogue`、`build_role_with_plugins`、
`install_agent`、`fold_plugins`、`load_project_context`、`try_load`、`RememberTool::report` 签名一致；
调用关系成立；`ALLOWED = ["remember","read","grep","find","ls"]` 无 `write`；无 `notify`/`inotify` 依赖；
`./scripts/par-test.sh 8 -- ys-agent` 可执行且全绿。

## 工作区前提（重要）

进入本 workflow 前，工作区已有**上一轮未提交的改动**（默认 `user` 落点文案 + `fp_parent` 锚重算
`0xbbcd89f098746d8bu64` + `docs/design-final/self-learning-loop.md` / `docs/adr/0098` 同步）。
本轮基线将包含这些改动，Phase 3.0 用 `scripts/baseline.sh` 建字节级快照，Phase 5 按该快照核对。
**不得回退这些改动**（它们是 D5 落点取向的已实施部分）。

## 涉及文件

- `apps/ys-agent/src/assembly.rs` — `CatalogueCell` 新类型；`AgentFactory.catalogue` 改型；4 处读者
- `apps/ys-agent/src/app_loop.rs` — `rebuild_agent` 抽取 + `install_agent` 薄包装；`handle_prompt` 开头重扫
- `apps/ys-agent/src/prompt.rs` — `PROJECT_CONTEXT_BUDGET_BYTES`；`load_project_context` 返回 `(files, diags)`；
  `try_load` 有界读；顺序修正；`build_base_blocks` 消费诊断
- `apps/ys-agent/src/main.rs` — `startup_hints` 多一个诊断参数；调用点同步
- `adapters/tools-memory/src/tool.rs` — `RememberTool::report` 的 `Scope::Project` 分支追加一句

## 测试合同（Phase 3 审查依据，对应 design.md §4 M1–M13）

| # | 不变量 | 验收方法 | 优先级 |
|---|---|---|---|
| T1 | M1 不变不重建 | 单元用例 `unchanged_catalogue_does_not_swap` | 必测 |
| T2 | M2 重算固定开销 | `swap_recomputes_fixed_prompt_tokens` | 必测 |
| T3 | M3 前缀不变 | `swap_keeps_prompt_prefix_before_skills` | 必测 |
| T4 | M4 / M4b / M4c | `config_and_catalogue_same_truth` / `rescan_does_not_touch_cwd_or_meta` / `snapshot_reuses_the_same_arc` | 必测 |
| T5 | M5 `/cd` 必换根 | 集成用例 `/cd` 到有 skills 的仓 ⇒ 新仓条目可见 | 必测 |
| T6 | M6 / M7 / M8 | 5×8 KiB 约定文件 ⇒ ≤16 KiB、诊断条数、无截断片段、含文件名与字节数 | 必测 |
| T7 | M9 / M10 | `budget_is_a_mechanism_not_a_config_key` / `project_context_order_is_global_first_cwd_last` | 必测 |
| T8 | M11 / M12 | `tool_specs_bytes_unchanged`（`fp_parent` 锚）/ `remember_project_result_mentions_git` | 必测 |
| T9 | M13 重扫失败不半换 | 集成用例：插件折表失败 ⇒ 快照与 agent 都还是旧的 | 必测 |
| T10 | 既有用例回归 | `project_context_search_list_is_closed` 随签名改 `.0.iter()`；全量 `par-test.sh 8` | 必测 |

全部可自动化，无 MANUAL_ACK_REQUIRED。
