# 知识分层剩下的两层 — 执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 单元 = 一个可独立验证的不变量 / 契约，不是「一个目录」。

## 上下文引用

设计计划：`docs/design-plans/2026-12-27-knowledge-layers-gaps.md`
设计：`docs/arch/knowledge-layers-gaps/design.md` · 评审：`docs/arch/knowledge-layers-gaps/review.md`
决策：`docs/adr/0099-skill-rescan-and-context-budget.md`

## 接口冻结（soft 依赖的前提）

- `CatalogueCell`（`apps/ys-agent/src/assembly.rs`）：`Mutex<Arc<Catalogue>>`；
  `snapshot(&self) -> Arc<Catalogue>`、`swap_if_changed(&self, next: Catalogue) -> bool`。
- `AgentFactory.catalogue: CatalogueCell`（原 `Catalogue`）；4 处读者改 `&self.catalogue.snapshot()`。
- `rebuild_agent(factory, todo, memory, agent, config, subagent, exec, cwd, role, reason) -> Result<(), String>`：
  只做 `fold_plugins` + `build_role_with_plugins` + 替换四个字段，**不写 `config.cwd` / 不写 meta**；
  `install_agent` 变成它的一层薄包装（多一行 `config.cwd = target_path`）。
- `PROJECT_CONTEXT_BUDGET_BYTES: usize = 16 * 1024`（`apps/ys-agent/src/prompt.rs` 模块级常量）。
- `load_project_context(cwd: &Path) -> (Vec<ContextFile>, Vec<String>)`：返回序 `[全局, 远祖先, …, cwd]`；
  诊断绝不进提示词。
- `RememberTool::report`：`Scope::Project` 分支追加「（写在 .yushan/memory/MEMORY.md，在工作区内、会进 git）」；
  `Scope::User` 不变；工具 spec JSON 逐字节不变（`fp_parent = 0xbbcd89f098746d8bu64` 不动）。

## 基线

- **基线 ref**：Phase 3.0 由 `scripts/baseline.sh` 建立（包含上一轮未提交的默认 `user` 文案改动）。
- **工作区快照**：Phase 3.0 输出，记入 Phase 5 核对。

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | `CatalogueCell` 持有 `Mutex<Arc<Catalogue>>`，`snapshot()` 复用同一 `Arc`、`swap_if_changed` 只在字节变化时换 | `apps/ys-agent/src/assembly.rs` | — | M | deep |
| U2 | `load_project_context` 总量 16 KiB、超限整份跳过 + 诊断、顺序 `[全局, …, cwd]`；`remember(scope=project)` 结果文本提示「会进 git」 | `apps/ys-agent/src/prompt.rs`, `apps/ys-agent/src/main.rs`, `adapters/tools-memory/src/tool.rs` | — | L | deep |
| U3 | 抽 `rebuild_agent` 三方共用；`handle_prompt` 开头扫盘 → 字节变了才 `swap` + 重装配，失败不半换、不碰 cwd | `apps/ys-agent/src/app_loop.rs` | U1(hard), U2(soft) | L | deep |

## 单元详情

### U1 — `CatalogueCell` 与 `AgentFactory.catalogue` 改型  [deep]

- **涉及文件**: `apps/ys-agent/src/assembly.rs`
- **不变量**:
  - M1：盘内容不变时 `swap_if_changed == false`，`agent.system_prompt()` 与 `limits.fixed_prompt_tokens` 一字不改。
  - M4c：连续两次 `snapshot()` 返回同一个 `Arc`（`Arc::ptr_eq`），不 clone 内容。
  - 4 处读者（`assembly.rs:286/316/415/431`）改 `&self.catalogue.snapshot()`，签名零变化。
- **测试场景**: `unchanged_catalogue_does_not_swap` / `snapshot_reuses_the_same_arc` / 既有装配测试全绿
- **验证命令**:
  - `./scripts/par-test.sh 8 -- ys-agent`
  - `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py`
- **变异要求**: `snapshot()` 返回 clone ⇒ `Arc::ptr_eq` 用例红；去掉字节比对 ⇒ `unchanged_catalogue_does_not_swap` 红。

### U2 — 人的约定文件 16 KiB 上限 + 顺序修正 + 诊断通道 + `remember` 结果提示  [deep]

- **涉及文件**: `apps/ys-agent/src/prompt.rs`、`apps/ys-agent/src/main.rs`、`adapters/tools-memory/src/tool.rs`
- **不变量**:
  - M6：5 级各 8 KiB 的 `AGENTS.md` ⇒ 注入总字节 ≤ 16 KiB + 包装，诊断条数 == 被跳过份数。
  - M7：被跳过的文件内容任何 64 字节窗口都不出现在 prompt 里（不截断）。
  - M8：超限必有诊断且含文件名与字节数；诊断**绝不进提示词**。
  - M9：`PROJECT_CONTEXT_BUDGET_BYTES` 不出现在 `config.toml` 键表。
  - M10：返回序 `[全局, 远祖先, …, cwd]`（全局最前、cwd 最后）。
  - 既有用例 `project_context_search_list_is_closed`（`prompt.rs:1129`）随签名改 `.0.iter()`。
  - M11：父/子表 spec JSON 字节与顺序逐字节相等（`fp_parent = 0xbbcd89f098746d8bu64` 不动）。
  - M12：`scope=project` 结果含「会进 git」，`scope=user` 不含。
- **测试场景**: 5×8 KiB / 单超预算文件 / 诊断含文件名与字节数 / 顺序断言 / `remember` 两分支文案 / `fp_parent` 锚 / 主提示词字节锚按需重算
- **验证命令**:
  - `./scripts/par-test.sh 8 -- ys-agent`
  - `./scripts/par-test.sh 8 -- ys-tools-memory`
  - `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py`
- **变异要求**: 预算按单文件算 ⇒ M6 红；改成截断 ⇒ M7 红；保留 `files.reverse()` ⇒ M10 红；把提示写进 spec ⇒ `fp_parent` 锚红；两分支文案相同 ⇒ M12 红。

### U3 — `rebuild_agent` 抽取 + 回合边界重扫  [deep]

- **涉及文件**: `apps/ys-agent/src/app_loop.rs`
- **不变量**:
  - M2：交换后 `agent.fixed_prompt_tokens() == fixed_prompt_tokens(prompt, specs)`。
  - M3：重扫前后 `<available_skills>` 起点之前的字节逐字节相等。
  - M4：交换后 `config.skills` 与 `cell.snapshot().entries` 相等、`skills_omitted` 同步。
  - M4b：重扫前后 `config.cwd`、`config.meta_agent`、会话 meta 一字不改。
  - M5：`/cd` 到有 `.yushan/skills` 的新仓后能看见它（关掉 `session-cwd-switch` D6 副作用）。
  - M13：`build_role_with_plugins` 失败时快照与 agent 都是旧的（先 build 再 swap）。
- **测试场景**: 造 `SKILL.md` ⇒ 下一回合目录段含它；`/cd` 换仓；重扫失败保留旧状态；`install_agent` 仍写 `config.cwd`
- **验证命令**:
  - `./scripts/par-test.sh 8 -- ys-agent`
  - `./scripts/cargo-build.sh`
  - `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py`
- **变异要求**: 重扫改走 `install_agent` ⇒ M4b 红；先 swap 再 build ⇒ M13 红；去掉重扫 ⇒ 集成用例红。
- **MANUAL_ACK_REQUIRED**: [ ] 无
