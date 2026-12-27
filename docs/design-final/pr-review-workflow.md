# PR 审核工作流（`bash` 的 `worktree` 入参 + 两个项目级 skill）— As-built

> 性质：**实际建成记录**（as-built）。只写当前代码的样子。
> 设计：[`../arch/pr-review-workflow/design.md`](../arch/pr-review-workflow/design.md)（+ `context.md` / `review.md`）
> 决策：[ADR-0100](../adr/0100-pr-review-workflow-worktree-param.md)
> 设计计划：`docs/design-plans/completed/2026-12-27-pr-review-workflow.md`
> 执行计划：`docs/exec-plans/completed/2026-12-27-pr-review-workflow.md`（U1–U5）
> 修改报告：`docs/reports/2026-12-27-pr-review-workflow-report.md`
> 日期：2026-12-27

## 一句话

`bash` 多一个可选入参 `worktree`：给了它，这次调用就在一棵**受管 worktree** 里跑（写根 = 该树，不改会话工作区）；
不给就与以前逐字节相同。配套两个项目级 skill：`/review-pr <N>` 审到待合入即止，`/merge-pr <N>` 才合入与推送
（后者带 `disable-model-invocation: true` ⇒ **不进系统提示的 skill 目录段**，只有用户敲才展开）。

## 1. 交付物

| 路径 | 角色 | 新建？ |
|---|---|---|
| `crates/ys-tool/src/worktree.rs` | `WorktreeResolver` trait（单方法、同步、无 IO、无 tokio）；8 行 | ✅ 新建 |
| `crates/ys-tool/src/lib.rs` | `mod worktree;` + `pub use worktree::WorktreeResolver;` + object-safety 用例 | 改 |
| `adapters/tools-basic/src/launch.rs` | `ExecInner` 存 `policy` / `credentials`；`Exec::for_workspace(&self, workspace) -> Exec`；5 条新用例 | 改 |
| `adapters/tools-basic/src/bash.rs` | `worktree` 入参（schema + `prepare_worktree` / `worktree_input` / `WorktreeTarget` / `WorktreePrep` / `combine_notes`）；`BashTool::with_worktrees`；`finish` 收 `exec` 与 `workspace`；8 条新用例 | 改 |
| `adapters/tools-basic/src/plugin.rs` | `BasicPluginInputs{Owned}.worktrees`；`bash` 两条 `ORDER_BASH` 构造走同一 `bash_tool(...)` 注入点 | 改 |
| `apps/ys-agent/src/worktree_resolver.rs` | `HostWorktrees { repo }` + `impl ys_tool::WorktreeResolver`；8 条用例；385 行 | ✅ 新建 |
| `apps/ys-agent/src/worktree.rs` | `recreate_on_branch`（**不带 `-b`** 的 `git worktree add`，与 `create` 同款陈旧登记 prune 重试）；`branch_exists` 由私有改 `pub(crate)` | 改 |
| `apps/ys-agent/src/main.rs` | `mod worktree_resolver;` | 改 |
| `apps/ys-agent/src/toolset.rs` | `Probe.worktrees`（`probe_env` / `build_tools_using_exec` 各造一份 `HostWorktrees::new(workspace)`）；`flatten_tools` 注入；两个 FNV 指纹锚更新；`cached_probe` 缓存键**未改** | 改 |
| `apps/ys-agent/src/plugin_assembly.rs` | 折叠表的 `BasicPluginInputs` 用 `probe.worktrees` | 改 |
| `apps/ys-agent/src/assembly.rs` | 父表 `bash` 原位替换时 `.with_worktrees(...)` | 改 |
| `apps/ys-agent/src/skills.rs` | 只加 1 条用例（M10，扫仓库根 `.yushan/skills`） | 改 |
| `apps/ys-agent/tests/pr_workflow_repo_docs.rs` | 6 条纯文本回归（90 行） | ✅ 新建 |
| `.yushan/skills/review-pr/SKILL.md` | 62 行；5 步，**不含合入** | ✅ 新建 |
| `.yushan/skills/merge-pr/SKILL.md` | 92 行；7 步；frontmatter 带 `disable-model-invocation: true` | ✅ 新建 |
| `.gitignore` | 加 `.yushan/memory/`（改 ADR-0099 的口径） | 改 |
| `CONTRIBUTING.md` | 「PR 合入与署名」小节加「一律 squash」与「合入由人发话」两句 | 改 |

合计 16 个文件（13 改 + 4 新建 + `.yushan/skills/` 新目录）；`git diff --numstat` 相对基线 `+748 −70`（不含本文件与报告）。

## 2. 实际形态

### 2.1 `bash` 的 `worktree` 入参（`adapters/tools-basic/src/bash.rs`）

- schema 多一个可选字段：`"worktree": { "type": "string", "description": "受管 worktree 名；本次调用在那一棵树里跑（写根 = 该树），不改会话工作区" }`；`required` 仍只有 `["command"]`。
- `BashTool` 多一个字段 `worktrees: Option<Arc<dyn WorktreeResolver>>`（初值 `None`）与 `with_worktrees(resolver)`。
- `call` 里的分流（`prepare_worktree` / `worktree_input` / `combine_notes` / `ensure_workspace` 都已拆成具名辅助，`call` 未破 100 行 lint）：
  1. `input["worktree"]` 不存在 / 为 `null` ⇒ 老路径（`cwd = self.workspace`、`exec = self.exec`）。
  2. 非字符串 / 空串 ⇒ `Err(ToolError::InvalidInput("worktree 必须是非空字符串"))`。
  3. 未装配 resolver ⇒ `Ok(ToolResult { is_error: true, … })`「本会话未装配受管 worktree 解析器…」。
  4. `resolver.resolve(name)`：
     - `Err(msg)` 且 `msg.starts_with("非法的 worktree 名")` ⇒ `Err(ToolError::InvalidInput(msg))`（**判据是前缀**，不是子串 —— 树名会嵌进别的文案）；
     - 其余 `Err(msg)` ⇒ `Ok(ToolResult { is_error: true, … })`，正文即 `msg`；
     - `Ok(path)` ⇒ `exec = self.exec.for_workspace(&path)`、`cwd = path`、`plan_cd_strip(command, &path)`、`SpawnSpec.cwd = path`。
  5. 成功结果里追加注记 `[已切到受管 worktree <名>：<落点>]`，位于 `cd` 剥离注记**之前**（`combine_notes(worktree_note, cd_note)`）。会话原有沙箱但 `for_workspace` 派生后丢了 ⇒ 第二行 `[本树执行器未能重建沙箱 ⇒ 这次调用不受限运行]`。
- `finish` 收 `exec: &Exec` 与 `workspace: &Path`：`with_denied_notice` 用派生的那份 `exec`；超时转后台 `adopt_pid` 记的是本次实际 `cwd`。

### 2.2 `Exec::for_workspace`（`adapters/tools-basic/src/launch.rs`）

- `ExecInner`（`#[cfg(feature = "sandbox")]`）新增 `policy: Option<SandboxPolicy>`、`credentials: Option<Vec<PathBuf>>`，由 `detect_with_credentials` / `sandboxed` 填；`unsandboxed()` 走 `Default`（两者 `None`）。
- `for_workspace(&self, workspace)`：`policy` 为 `None` ⇒ `Exec::unsandboxed()`；否则 `build_sandbox(policy, workspace, credentials)`，成功 ⇒ 带原 `env` 快照新建 `ExecInner`，失败 ⇒ `Exec::unsandboxed()`（**不返回 Err、不 panic**）。`#[cfg(not(feature = "sandbox"))]` 那条臂返回 `Self::unsandboxed()`。
- 两平台 `build_config` 签名未动（已是 `(policy, workspace, home, credentials)` 纯函数）。

### 2.3 `HostWorktrees::resolve`（`apps/ys-agent/src/worktree_resolver.rs`）

判定顺序（`git` 的 spawn 仍全在 `worktree.rs`）：

```
check_name           validate_name → 再拒首字符 `-`（拼「…也不得以 - 开头」，仍走 InvalidName 同一条路）
path_for
list(repo) 命中同名？
  分支相符 且 目录在（entry.path.is_dir()）⇒ 复用，返回 path
  分支不符（含 detached）                   ⇒ Err（不接管、不 force）
  分支相符 但 目录不在（陈旧登记）          ⇒ 不复用，落到重建支
path.exists() ⇒ Err（提示 git worktree prune 或换名）
branch_exists(worktree-<name>)? ⇒ recreate_on_branch（不带 -b）: create
建树失败 且 path.exists() ⇒ remove(force) 清掉，返回原错误（清理失败被忽略，不盖原错）
```

### 2.4 装配注入（三处同源）

`Probe` 加 `worktrees: Option<Arc<dyn WorktreeResolver>>`，由 `probe_env` 与 `build_tools_using_exec` 用 `HostWorktrees::new(workspace)` 造；`Probe` 的缓存键不变（解析器按 workspace 派生）。三条注入路径：

- `toolset.rs` 的 `flatten_tools`（`basic_tool_plugins` 的 `BasicPluginInputs`）取 `probe.worktrees` ⇒ 喂**子表与父表的基础 `bash`**；
- `plugin_assembly.rs` 的折叠表用 `inputs.probe.worktrees`（同源）；
- `assembly.rs` 的父表 `bash` **原位替换**那处 `.with_worktrees(Arc::new(HostWorktrees::new(workspace)))`。

`toolset.rs` 的两个 FNV 指纹锚是**有意变更**（schema 多了 `worktree` 字段）；把字段删回基线时指纹回到旧锚 `0xeb4b7310fa2712c8`，证明漂移只来自这一个字段。

## 3. 与 design 的分歧（as-built 记）

1. **design §3 建树流程图补了一支**：原图写「登记在且 branch 相符 ⇒ 复用」，实际实现多一道「**且落点目录在**」；目录不在（陈旧登记）时**不复用**，落到重建支（`recreate_on_branch` 自带 `is_stale_registration` + prune 重试）。design 已按此改写。
2. **design §4 的 M9 判据改为按 `command=` 行**：`review-pr` 正文里既有 `git merge-base` 又有一句「不执行 `git merge` …」，整篇子串判必红。design 已改。
3. **U5 的落点与 design-plan 初稿不同**：`apps/ys-agent` 只有 bin、没有 lib ⇒ 集成测试**不能** `use` 内部模块。`pr_workflow_docs.rs` + `pr_workflow_toolset.rs` 改成 `tests/pr_workflow_repo_docs.rs`（纯文件文本）+ `src/skills.rs` 的 `#[cfg(test)]`（要调 `scan` / `catalogue` / `expand_invocation` 的那条）。装配断言（父表 18 / 子表 11 / `-p` 无 `bash_bg` / schema 有 `worktree`）由 U2 在 `toolset.rs` 与 `bash.rs` 的既有测试覆盖，未另建文件。
4. **`is_invalid_name_message` 是前缀匹配**（`starts_with("非法的 worktree 名")`）而不是设计计划初稿写的「按前缀」在实现时曾写成 `contains`，review 后已收成前缀。
5. **`branch_exists` 由私有改 `pub(crate)`**：解析器选重建支要用它，而它不得自己 spawn `git`。

## 4. 真值锚点

| 不变量 | 用例 | 变异（已复跑） |
|---|---|---|
| 写根只等于该树 | `for_workspace_write_root_excludes_main_repo` | 原 workspace 也进规则 ⇒ 红 |
| 会话工作区不动 | `bash_with_worktree_does_not_touch_session_workspace` | `cwd` 改回 `self.workspace` ⇒ 红 |
| 三种错误出口 | `worktree_invalid_name_is_invalid_input` / `wrong_branch_is_error_result_not_invalid_input` | 分支不对也映射成 `InvalidInput` ⇒ 红 |
| 删树留分支后重建 | `recreate_after_tree_removed_with_branch_left` | 退回 `create`（带 `-b`）⇒ 红 |
| 分支不对不接管 | `existing_tree_wrong_branch_hard_fails` | 去掉分支判据 ⇒ 红 |
| 非法名零副作用 | `invalid_name_rejected_without_side_effects` | `validate_name` 挪到建树后 ⇒ 红 |
| 陈旧登记 prune 重建 | `stale_registration_is_pruned_and_rebuilt` | 删 `is_dir()` 判据 / 删 prune 重试 ⇒ 都红 |
| 注记顺序 | `worktree_note_precedes_cd_strip_note` | `combine_notes` 实参对调 ⇒ 红 |
| 合入 skill 不进模型目录 | `skills.rs` 的 `repo_merge_pr_skill_is_hidden_from_model_catalogue_but_user_invocable` | 删 `disable-model-invocation` ⇒ 红 |
| 工具面指纹 | `toolset.rs` 两个 FNV 锚 | schema 去掉 `worktree` 字段 ⇒ 红（回旧锚） |

## 5. 未做 / 已知

- `~/.cargo` 不进 Linux 写根（D5）：PR 带新依赖时流程停下报告。
- 不自动清理 worktree；不加 per-tree 锁（同一树名并发互斥只在文档里写）。
- 合入是「把手不是护栏」：模型侧 `bash` 仍能自己 `git merge` / `git push`；硬拦要走 `ApprovalHandler`（`docs/arch/dynamic-authorization/`，本次不做）。
- `bash_bg` 不加 `worktree` 入参 ⇒ 完整门在主仓跑；`-p` / `--json` 不挂 `bash_bg` ⇒ `merge-pr` 第 5 步停下报告。
- 未实机跑：macOS 臂（`build_config` 另一套）；`-p` / `--json` 下的完整门路径。
