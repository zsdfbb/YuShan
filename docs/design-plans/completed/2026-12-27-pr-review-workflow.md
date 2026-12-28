# PR 审核工作流（`bash` 的 worktree 入参 + 两个项目级 skill）设计计划

> 设计来源：[`../arch/pr-review-workflow/design.md`](../arch/pr-review-workflow/design.md)（+ `context.md` / `review.md`）
> 决策记录：[`../adr/0100-pr-review-workflow-worktree-param.md`](../adr/0100-pr-review-workflow-worktree-param.md)
> 本计划只做实现排期与测试合同；**设计与取舍理由以 design.md 为准，不复述**。

## 背景

当前模型侧没有任何 worktree 能力：`bash` 的沙箱写根是会话工作区（主仓），`~/.yushan/worktrees` 在主仓外，`/cd` 是用户侧斜杠命令。于是「把 PR 拉进独立一棵树里审核 → 快测 → 人工确认后合入」这条流程走不通。

要落的东西三件（design.md §1）：

1. `ys-tool` 一个单方法同步 trait `WorktreeResolver`（树名 → 已校验且存在的落点）+ `tools-basic` 一个 `Exec::for_workspace`（换写根）。
2. `bash` 工具加**可选入参 `worktree`**：每次带它的调用单造一份 `Exec`，写根 = 该树；不改会话工作区。
3. 两个项目级 skill：`pr-review`（审到待合入、不合入）与 `pr-merge`（带 `disable-model-invocation: true`，只有用户敲 `/pr-merge` 才展开）。

## 设计

### 接口冻结（下游可以据此写代码，不必等上游落盘）

- `crates/ys-tool/src/worktree.rs`：`pub trait WorktreeResolver: Send + Sync { fn resolve(&self, name: &str) -> Result<PathBuf, String>; }`
- `crates/ys-tool/src/lib.rs`：`pub use worktree::WorktreeResolver;`（与既有 `pub use` 同段）
- `adapters/tools-basic/src/launch.rs`：`impl Exec { pub fn for_workspace(&self, workspace: &Path) -> Exec }`
- `adapters/tools-basic/src/bash.rs`：`BashTool::with_worktrees(self, resolver: Arc<dyn WorktreeResolver>) -> Self`；`spec()` 的 schema 增可选 `worktree` 字段
- `adapters/tools-basic/src/plugin.rs`：`BasicPluginInputs.worktrees: Option<Arc<dyn WorktreeResolver>>`（`BasicPluginInputsOwned` 同字段）
- `apps/ys-agent/src/worktree_resolver.rs`：`pub struct HostWorktrees { repo: PathBuf }`，`HostWorktrees::new(repo: PathBuf) -> Self`，`impl WorktreeResolver for HostWorktrees`

### 关键实现点（都来自 design.md §3 / §4，别再发明）

- **`for_workspace` 要「同 policy / 同凭据 / 同 env，换写根」**：今天 `ExecInner` 只存了 `sandbox` 与 `env`（`adapters/tools-basic/src/launch.rs:255`），policy 和凭据清单在 `detect_*` 里用完即丢 —— 要把它们存进 `ExecInner`，`for_workspace` 才能重跑一遍 `build_sandbox(policy, 新 workspace, 凭据)`。两平台 `build_config` 已经是 `(policy, workspace, home, credentials) → config` 的纯函数（`launch.rs:680` / `:712`），不必改签名。
- **`Exec::unsandboxed()` 与 feature 关闭路径**：没有 sandbox 时 `for_workspace` 返回等价的直通执行器（行为与今天逐字节相同）。
- **`bash` 的 `call`**：`input["worktree"]` 不存在 ⇒ 走今天的老路（一字不动）。存在 ⇒ ① `resolver.resolve(name)` ② 错误按 §1.1 表分两种出口（`InvalidInput` / `is_error`）③ `exec = self.exec.for_workspace(&tree)` ④ `cwd = tree`、`SpawnSpec.cwd = tree`、`plan_cd_strip` 用 tree ⑤ note 追加 `[已切到受管 worktree <名>：<落点>]`。
  - 注意 `bash.rs` 的 `call` 已接近函数长度 lint 的 100 行上限 —— 带 `worktree` 的那一段要拆成具名辅助函数（如 `prepare_worktree_exec`），不要靠 `#[allow]`。
- **`HostWorktrees::resolve`**：`validate_name` + **拒首字符 `-`**（共用 `InvalidName` 同一条路）→ `path_for` → `list` 查登记：
  - 登记在且分支 `== worktree-<name>` ⇒ 复用；
  - 登记在但分支不同 ⇒ 硬失败；
  - 未登记且落点已被普通条目占 ⇒ 硬失败；
  - 未登记、落点在、分支 `worktree-<name>` 已存在（`worktree::remove` 留分支的后果）⇒ **走一次不带 `-b` 的 `git worktree add <path> worktree-<name>`**；
  - 否则 ⇒ `worktree::create`；失败则若本次刚建出落点，用 `worktree::remove(..., force=true)` 清掉再报错。
  - `apps/ys-agent/src/worktree.rs` 里的 `branch_exists` / `is_stale_registration` / `create_error_hint` 是私有函数：`HostWorktrees` 在另一个模块里 ⇒ 要么在用得上的那几条上把 `worktree.rs` 的辅助函数放开到 `pub(crate)`，要么在 `worktree.rs` 里加一个 `pub(crate) fn recreate_on_branch(repo, name) -> Result<Entry, WorktreeError>`。**选后者**（把 `git worktree add` 的调用留在 `worktree.rs` —— 它是全仓唯一 spawn `git` 的模块，模块头已写明）。
- **装配注入**：父子两表同一份 resolver。注入点三处：`plugin_assembly.rs:71` 的 `BasicPluginInputs`、`toolset.rs` 的 `flatten_tools`（`BasicPluginInputs` 那处）与 `assembly.rs:534` 原位替换 `bash` 时重建 `BashTool` 的那处（**漏了它会丢掉 resolver**，父表就白注了）。resolver 由 `AgentFactory::build_role_with_catalogue` 按当前 workspace 现造，随 `Probe` 传下去（`Probe` 已 `Clone`，`Arc<dyn WorktreeResolver>` 可 Clone；缓存键不变）。
- **两个 skill 与两行文本**：`.yushan/skills/{pr-review,pr-merge}/SKILL.md` 正文照 design.md §1.2 的全文逐字落盘（含 F1–F4 的修法：`0a git fetch origin`、主线名兜底、`pr-merge` 0a `git status --porcelain`）；`.gitignore` 加 `.yushan/memory/`；`CONTRIBUTING.md` 的「PR 合入与署名」小节补「一律 squash」与「合入由人发话」两句。仓库当前**没有** `.yushan/` 目录 —— 新建。

## 涉及文件

- 新增: `crates/ys-tool/src/worktree.rs`
- 修改: `crates/ys-tool/src/lib.rs`
- 修改: `adapters/tools-basic/src/launch.rs`
- 修改: `adapters/tools-basic/src/bash.rs`
- 修改: `adapters/tools-basic/src/plugin.rs`
- 新增: `apps/ys-agent/src/worktree_resolver.rs`
- 修改: `apps/ys-agent/src/worktree.rs`（加 `recreate_on_branch`）
- 修改: `apps/ys-agent/src/main.rs`（`mod worktree_resolver;`）
- 修改: `apps/ys-agent/src/assembly.rs`、`apps/ys-agent/src/toolset.rs`、`apps/ys-agent/src/plugin_assembly.rs`
- 修改: `apps/ys-agent/src/skills.rs`（只加测试）
- 新增: `.yushan/skills/pr-review/SKILL.md`、`.yushan/skills/pr-merge/SKILL.md`
- 修改: `.gitignore`（加 `.yushan/memory/`）、`CONTRIBUTING.md`
- 新增: `apps/ys-agent/tests/pr_workflow_repo_docs.rs`

## 测试策略

### 测试合同（Phase 3 审查依据）

#### N1: `ys-tool` 的解析 trait 存在、同步、object-safe

- **验收方法**: `cargo test -p ys-tool` 全通过，且 `crates/ys-tool/src/worktree.rs` 有 `pub trait WorktreeResolver: Send + Sync`（单方法 `fn resolve(&self, name: &str) -> Result<PathBuf, String>`），`crates/ys-tool/src/lib.rs` 有 `pub use worktree::WorktreeResolver`；测试里 `let _: Box<dyn WorktreeResolver> = Box::new(Stub);` 编译通过。
- **优先级**: 必测

#### N2: `Exec::for_workspace` 写根只等于新 workspace（M2）

- **验收方法**: `cargo test -p ys-tools-basic --lib -- for_workspace` 通过。Linux 条：`for_workspace(&tree)` 后沙箱 config 的 landlock 规则里 `tree` 有 `WriteFile`、**原 workspace 不在规则里**；macOS 条按 `cfg(target_os = "macos")` 各自覆盖。无 sandbox / feature 关闭时返回等价直通执行器。
- **优先级**: 必测（变异靶：让 `for_workspace` 把原 workspace 也加进写根 ⇒ 该用例必须红）

#### N3: 带 `worktree` 入参的 `bash` 不改会话工作区（M1）

- **验收方法**: `cargo test -p ys-tools-basic --lib -- worktree` 通过：用桩 resolver 指向临时目录，调 `bash` 带 `{"command":"pwd", "worktree":"pr-42"}` ⇒ 输出是那棵树、结果里含 `[已切到受管 worktree pr-42：` 的注记，而 `tool.workspace` / `ToolContext.workspace_root` 一字不变，且下一次不带 `worktree` 的调用仍落在原 workspace。
- **优先级**: 必测（变异靶：把 cwd 写回 `self.workspace` ⇒ 该用例红）

#### N4: 三种错误出口分得清（M7）

- **验收方法**: `cargo test -p ys-tools-basic --lib -- worktree` 通过：名字非法（桩 resolver 返回「非法的 worktree 名」）⇒ `Err(ToolError::InvalidInput)`；分支不对 / 建树失败 ⇒ `Ok(ToolResult { is_error: true, .. })`。
- **优先级**: 必测（变异靶：把分支冲突也映射成 `InvalidInput` ⇒ 该用例红）

#### N5: `HostWorktrees::resolve` 五条路径（M3 / M4 / M5 / M6b）

- **验收方法**: `cargo test -p ys-agent --bin ys-agent -- worktree_resolver` 通过，覆盖：① 新树（建出来、分支 `worktree-<name>`）② 复用（同名校两次不产生新分支）③ 登记在但分支不是 `worktree-<name>` ⇒ `Err` 且树 HEAD 未被动过 ④ 落点被普通目录占 ⇒ `Err` ⑤ **`worktree::remove` 删树后同名校 ⇒ 树被建回来**（分支留着的场景）⑥ 名字非法改名（含首字符 `-`）⇒ `Err` 且落点尚不存在。
- **优先级**: 必测（变异靶见 exec-plan U4 单元详情）

#### N6: 建树失败不留半成品（M6）

- **验收方法**: `cargo test -p ys-agent --bin ys-agent -- worktree_resolver` 里的失败用例断言 worktrees 根下无该落点。
- **优先级**: 可推迟（与 N5 同一文件，实现时顺手）

#### N7: 装配注入生效且父子同源

- **验收方法**: `cargo test -p ys-agent --bin ys-agent -- toolset` 通过：父表与子表的 `bash` 都带 resolver（`BasicPluginInputs` 有 `worktrees`）；父表仍是 18 元（既有断言 `apps/ys-agent/src/toolset.rs:856` 不红）；`-p` 模式下工具表里没有 `bash_bg`。
- **优先级**: 必测

#### N8: 两个 skill 的机制性质（M9 / M10 / M10b）

- **验收方法**: `cargo test -p ys-agent --test pr_workflow_repo_docs` + `cargo test -p ys-agent --bin ys-agent -- skills` 通过：① `pr-review/SKILL.md` 的**每条 `command=` 行**不含 `git merge` / `git push` / `git commit`（不按整篇子串判：正文有 `git merge-base` 与一句「不执行 `git merge` …」） ② `pr-merge/SKILL.md` 的 frontmatter 有 `disable-model-invocation: true` ⇒ 扫仓库根 `.yushan/skills` 得到的 `catalogue.lines` 里**没有** `pr-merge` 那一行，但 `entries` 里有，且 `expand_invocation("/pr-merge 42", …)` 返回 `Some` ③ `pr-merge` 正文含 `git status --porcelain`（早检查）与 `verify.sh`（完整门）。
- **优先级**: 必测（变异靶：去掉 frontmatter 键 ⇒ ② 红）

#### N9: 两行配套文本

- **验收方法**: `cargo test -p ys-agent --test pr_workflow_repo_docs` 通过：`.gitignore` 含 `.yushan/memory/`；`CONTRIBUTING.md` 的 PR 合入小节含「一律 squash」与「合入由人发话」。
- **优先级**: 必测

#### N10: `-p` 模式没有 `bash_bg`（完整门分支可达）

- **验收方法**: 既有 `apps/ys-agent/src/toolset.rs` 的 `-p` 表断言确认 `bash_bg` 只在交互模式挂载；`pr-merge` 正文里写明「没有 `bash_bg` ⇒ 停在第 5 步不 push」。
- **优先级**: 可推迟

### 护栏（防止既有行为回归）

#### G1: 不带 `worktree` 的 `bash` 逐字节不变

- **验收方法**: `cargo test -p ys-tools-basic --lib -- bash` 全部既有用例通过（不新增用例代替它）。

#### G2: 父表 / 子表工具清单不被撑大

- **验收方法**: `cargo test -p ys-agent --bin ys-agent -- toolset` 通过；`apps/ys-agent/src/toolset.rs:856` 的「父表 18 元」与「子表 11 元」断言不红。

#### G3: 全量测试

- **验收方法**: `./scripts/par-test.sh` 退出 0（含函数长度 / 函数名 lint）。

#### G4: 构建入口

- **验收方法**: `./scripts/cargo-build.sh --tests` 退出 0。

#### G5: 沙箱写根不含 worktrees 根（主仓会话仍写不进树）

- **验收方法**: `cargo test -p ys-tools-basic --lib -- build_config` 既有用例通过；新写根的规则只在 `for_workspace` 产出的执行器里出现，`Exec::detect(主仓)` 的 config 不变。

### 测试框架与命令

- 单元：`cargo test -p <crate> --lib <filter>`（`ys-tool` / `ys-tools-basic` / `ys-agent` 的 `#[cfg(test)]`）
- 集成（binary 内部模块）：`cargo test -p ys-agent --bin ys-agent <filter>`
- 集成（仓库文件文本）：`cargo test -p ys-agent --test pr_workflow_repo_docs`
- 构建（唯一入口）：`./scripts/cargo-build.sh --tests`
- 全量（唯一入口）：`./scripts/par-test.sh`
- lint：`cargo clippy --all-targets`、`cargo fmt`（另 `./scripts/par-test.sh` 自带函数长度 / 函数名 lint）

## 波及文档

- `docs/design-final/` 新增 as-built 指针 `pr-review-workflow.md`（记录实际形态与 design.md 的分歧）
- `docs/arch/pr-review-workflow/design.md` 与 `context.md`：若实现偏离，按实回写
- `docs/design-final/skills.md` 或 `tools` 相关页：提到 `bash` 入参处加一句（按实际需要）

## 风险与注意事项

- **`bash.rs` 的 `call` 已长**：加 `worktree` 分支会顶到 100 行 lint ⇒ 拆具名辅助函数。
- **`ExecInner` 加字段**：`#[cfg(feature = "sandbox")]` 与 `not(feature)` 两套定义都要改；`cargo test -p ys-tools-basic --no-default-features` 也要能编。
- **父表原位替换会丢 resolver**：`assembly.rs:534` 那处必须同步加 `.with_worktrees(...)`。
- **`apps/ys-agent/src/worktree.rs:334 list()` 只返回「本仓子树下的直接子目录」**：解析时要用同一份 `list` 而不是自己扫盘。
- **名字以 `-` 开头**：`validate_name` 放行、`path_for` 会算成相对路径 —— 必须在 `HostWorktrees` 里挡掉。
- **`~/.cargo` 不进 Linux 写根**（D5）：不碰 `build_config` 的规则集，只在 `for_workspace` 里换 workspace。
- **不合入、不推送**：本次只做工具 + skill 文本，不自动跑 `/pr-merge`（那要用户敲）。
