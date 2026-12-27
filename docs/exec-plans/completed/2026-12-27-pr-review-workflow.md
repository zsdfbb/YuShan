# PR 审核工作流（`worktree` 入参 + 两个 skill）执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 单元 = 一个可独立验证的不变量 / 契约，不是「一个目录」。
> 设计计划：[`../design-plans/2026-12-27-pr-review-workflow.md`](../design-plans/2026-12-27-pr-review-workflow.md)

## 上下文引用

- 设计计划：`docs/design-plans/2026-12-27-pr-review-workflow.md`
- 设计正文：`docs/arch/pr-review-workflow/design.md`（§1.1 失败表、§1.2 两个 SKILL.md 全文、§1.3 trait、§4 不变量）
- 决策记录：`docs/adr/0100-pr-review-workflow-worktree-param.md`

## 接口冻结（soft 依赖的前提）

- `crates/ys-tool/src/worktree.rs`：`pub trait WorktreeResolver: Send + Sync { fn resolve(&self, name: &str) -> Result<PathBuf, String>; }`；`crates/ys-tool/src/lib.rs` 有 `pub use worktree::WorktreeResolver;`
- `adapters/tools-basic/src/launch.rs`：`impl Exec { pub fn for_workspace(&self, workspace: &Path) -> Exec }`
- `adapters/tools-basic/src/bash.rs`：`BashTool::with_worktrees(self, resolver: Arc<dyn ys_tool::WorktreeResolver>) -> Self`
- `adapters/tools-basic/src/plugin.rs`：`BasicPluginInputs.worktrees: Option<std::sync::Arc<dyn ys_tool::WorktreeResolver>>`（`BasicPluginInputsOwned` 同字段）
- `apps/ys-agent/src/worktree_resolver.rs`：`pub struct HostWorktrees { repo: PathBuf }`；`HostWorktrees::new(repo: PathBuf) -> Self`；`impl ys_tool::WorktreeResolver for HostWorktrees`
- `apps/ys-agent/src/worktree.rs`：`pub(crate) fn recreate_on_branch(repo: &Path, name: &str) -> Result<Entry, WorktreeError>`（用已存在的 `worktree-<name>` 建树，不带 `-b`）

## 基线

- **基线 ref**: `<Phase 3.0 由 baseline.sh 填写>` · **工作区快照**: `<快照路径>`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | `ys-tool` 有 `WorktreeResolver` trait；`Exec::for_workspace` 的写根**只等于**新 workspace | `crates/ys-tool/src/worktree.rs`, `crates/ys-tool/src/lib.rs`, `adapters/tools-basic/src/launch.rs` | — | M | deep |
| U2 | 带 `worktree` 入参的 `bash` 每次单造一份 `Exec` 且不改会话工作区；不带时逐字节不变；三种错误出口分得清 | `adapters/tools-basic/src/bash.rs`, `adapters/tools-basic/src/plugin.rs`, `apps/ys-agent/src/toolset.rs`, `apps/ys-agent/src/plugin_assembly.rs`, `apps/ys-agent/src/assembly.rs` | U1(hard) | L | deep |
| U3 | `HostWorktrees::resolve` 五条路径（新树 / 复用 / 分支不对 / 落点被占 / 删树留分支后重建）+ 失败不留半成品 | `apps/ys-agent/src/worktree_resolver.rs`, `apps/ys-agent/src/worktree.rs`, `apps/ys-agent/src/main.rs` | U1(soft) | L | deep |
| U4 | 两个项目级 skill 落盘（`merge-pr` 带 `disable-model-invocation`）、`.gitignore` 加 `.yushan/memory/`、`CONTRIBUTING.md` 两句 | `.yushan/skills/review-pr/SKILL.md`, `.yushan/skills/merge-pr/SKILL.md`, `.gitignore`, `CONTRIBUTING.md` | — | M | shallow |
| U5 | 两个 skill 的机制性质与两行配套文本有回归用例守着；装配后的父/子表仍 18/11 元 | `apps/ys-agent/tests/pr_workflow_repo_docs.rs`, `apps/ys-agent/src/skills.rs` | U2(soft), U4(hard) | M | deep |

## 单元详情

### U1 — `WorktreeResolver` trait + `Exec::for_workspace`  [deep]

- **涉及文件**: `crates/ys-tool/src/worktree.rs` (新建), `crates/ys-tool/src/lib.rs` (修改), `adapters/tools-basic/src/launch.rs` (修改)
- **要点**:
  - `crates/ys-tool/src/worktree.rs` 只放 trait（同步、无 IO、不引 tokio）；`lib.rs` 加 `mod worktree;` + `pub use worktree::WorktreeResolver;`（放在 `pub use approval::…` 附近）。
  - `ExecInner` 现在只存 `sandbox` + `env`（`adapters/tools-basic/src/launch.rs:255`）⇒ 加 `policy: Option<SandboxPolicy>`（sandbox feature 下）与 `credentials: Option<Vec<PathBuf>>`，由 `detect_with_credentials` 与 `sandboxed` 填。**都没开沙箱（`policy == None` / `unsandboxed`）时 `for_workspace` 返回直通执行器**（与 `unsandboxed()` 等价）。
  - `for_workspace(&self, workspace: &Path) -> Exec`：用存的 policy + credentials 重跑 `build_sandbox(policy, 新 workspace, credentials)`；失败 ⇒ 退回 `unsandboxed()`（与 `detect` 的降级语义一致，不 panic）。
  - `#[cfg(not(feature = "sandbox"))]` 的 `ExecInner` 是空 struct ⇒ `for_workspace` 也必须有那条臂（返回 `Self::unsandboxed()`），否则 `--no-default-features` 编不过。
  - `Exec` 是 `Clone`（内部 `Arc`）⇒ 新 `Exec` 同样 `Arc::new(ExecInner{…})`。
- **测试场景**: Linux：`for_workspace(&tree)` 的 `sandbox.config` 的 landlock 规则里 `tree` 有 `WriteFile`、原 workspace 无规则；macOS：按 `cfg` 各一条（`workspace` 换到新路径）；无沙箱臂：`Exec::unsandboxed().for_workspace(&tree)` 的 `has_sandbox() == false`。
- **验证命令**:
  - `cargo test -p ys-tool --lib` — 期望全过（含 trait object-safety：`Box<dyn WorktreeResolver>` 可构造）
  - `cargo test -p ys-tools-basic --lib -- for_workspace` — 期望 ≥3 passed
  - `./scripts/cargo-build.sh --tests` — 期望退出 0
  - `cargo test -p ys-tools-basic --no-default-features --lib -- for_workspace` — 期望编译并通过
- **变异要求**（实现与 review 必做）：把 `for_workspace` 改成把**原** workspace 也塞进 landlock 规则 → 「写根只等于该树」用例必须变红。
- **deps 理由**: 无（`ys-tool` 与 `launch.rs` 都不依赖其它单元）

### U2 — `bash` 的 `worktree` 入参 + 装配注入  [deep]

- **涉及文件**: `adapters/tools-basic/src/bash.rs` (修改), `adapters/tools-basic/src/plugin.rs` (修改), `apps/ys-agent/src/toolset.rs` (修改), `apps/ys-agent/src/plugin_assembly.rs` (修改), `apps/ys-agent/src/assembly.rs` (修改)
- **要点**:
  - `BashTool` 加 `worktrees: Option<Arc<dyn ys_tool::WorktreeResolver>>` 字段 + `with_worktrees`；`spec()` 的 schema 加可选 `worktree` 字段（照 design.md §1.1 的 JSON 逐字）。
  - `call`：`input["worktree"]` 为 `None` ⇒ 走老路，**一字不改**；为 `Some(name)` ⇒ 拆具名辅助函数（实际名是 `prepare_worktree` / `worktree_input` / `combine_notes` 与 `WorktreePrep`）：空串/非字符串 ⇒ `InvalidInput`；`resolver` 为 `None`（未注入）⇒ `is_error` 结果「未装配受管 worktree 解析器」；`resolver.resolve` 出错 ⇒ 按前缀判出口（「名字非法」类 ⇒ `InvalidInput`，其余 ⇒ `Ok(is_error)`）——判据写在 design.md §1.1 表里。成功 ⇒ `cwd`/`SpawnSpec.cwd`/`plan_cd_strip` 用该树、`self.exec.for_workspace(&tree)`、note 追加 `[已切到受管 worktree <名>：<落点>]`。
  - **函数长度 lint**：`bash.rs` 的 `call` 已经接近 100 行（`scripts/lint-fn-length.py`）⇒ 新逻辑必须进具名辅助函数，不得 `#[allow(clippy::too_many_lines)]`。
  - `plugin.rs`：`BasicPluginInputs` / `BasicPluginInputsOwned` / 两处 `Borrowed` 互转都加 `worktrees`；`basic_tool_plugins` 的 `ORDER_BASH` 两条构造（含 `backgrounds` 分支里那条原位替换）都 `.with_worktrees(...)`。
  - **装配三处必须同源**：`plugin_assembly.rs:71`（`BasicPluginInputs` 字面量）、`toolset.rs` 里 `flatten_tools` 与 `builtin_plugins_with_web` 两处 `BasicPluginInputs`（`None` 即可，仅用于声明名/顺序）、`assembly.rs:534` 原位替换 `BashTool` 那处（**漏了这里父表就丢 resolver**）。resolver 由 `assembly.rs` 里按 `workspace` 现造 `Arc::new(HostWorktrees::new(workspace))` 传入（U3 落盘后才有类型；U2 可以先只把签名接出来，用 `Option<Arc<dyn WorktreeResolver>>` 传 `None`，U3 落盘后打开）⇒ **实际做法：U2 与 U3 都完成后由 orchestrator 补上最后那一行接线并跑通**。
- **测试场景**（`bash.rs` 的 `#[cfg(test)]` 内，用桩 resolver）:
  1. `bash{command:"pwd", worktree:"pr-42"}` ⇒ 输出是桩给的临时目录，结果含 `[已切到受管 worktree pr-42：`；之后同一工具再 `bash{command:"pwd"}` ⇒ 回到原 workspace。
  2. 桩返回「非法的 worktree 名 `..`（InvalidName）…」⇒ `ToolError::InvalidInput`。
  3. 桩返回「受管 worktree pr-42 已存在但分支是 other…」⇒ `Ok(ToolResult { is_error: true, .. })`。
  4. 有沙箱时：带 `worktree` 的那次调用能写桩目录、写不动原 workspace。
- **验证命令**:
  - `cargo test -p ys-tools-basic --lib -- bash` — 期望既有 60 个用例 + 新增全过
  - `cargo test -p ys-agent --bin ys-agent -- toolset` — 期望全过（父表 18 元 / 子表 11 元不红）
  - `python3 scripts/lint-fn-length.py` — 期望无违例
  - `./scripts/cargo-build.sh --tests` — 期望退出 0
- **变异要求**：① 把带 `worktree` 那次的 `cwd` 写回 `self.workspace` ⇒ 用例 1 红；② 把分支不对那类错误改成 `InvalidInput` ⇒ 用例 3 红。
- **deps 理由**: `U1(hard)` — 要用 `WorktreeResolver` 与 `Exec::for_workspace`

### U3 — `HostWorktrees::resolve` 建树 / 复用 / 清理  [deep]

- **涉及文件**: `apps/ys-agent/src/worktree_resolver.rs` (新建), `apps/ys-agent/src/worktree.rs` (修改), `apps/ys-agent/src/main.rs` (修改)
- **要点**:
  - `main.rs` 加 `mod worktree_resolver;`（`mod worktree;` 旁边）。
  - `HostWorktrees { repo: PathBuf }` + `impl WorktreeResolver`：`validate_name(name)` → **再拒首字符 `-`**（与 `InvalidName` 同一条路，不新开错误变体）→ `path_for(&self.repo, name)` → `worktree::list(&self.repo)` 查登记：
    - 登记在且 `branch == Some("worktree-<name>")` ⇒ `Ok(path)`（复用）；
    - 登记在但分支不同 ⇒ `Err`（文案含「已存在但分支是 …，不是 worktree-<name>；拒绝接管」）；
    - 未登记、`path` 已被普通条目占 ⇒ `Err`（提示 prune 或换名）；
    - 未登记、`path` 不在、分支 `worktree-<name>` 已存在 ⇒ 调 `worktree::recreate_on_branch`（新加，用不带 `-b` 的 `git worktree add <path> worktree-<name>`）；
    - 否则 ⇒ `worktree::create(&self.repo, Some(name))`；失败且本次刚建出 `path` ⇒ `worktree::remove(&self.repo, name, true)` 清掉再返回错误。
  - **`worktree.rs` 是全仓唯一 spawn `git` 的模块**（模块头 `//!` 已写明）⇒ 不带 `-b` 的 add 必须在 `worktree.rs` 里加函数，`worktree_resolver.rs` 不自己 spawn `git`。复用既有的 `validate_name` / `path_for` / `list` / `create` / `remove`；`branch_exists` 最终改为 `pub(crate)`（解析器要据此选重建支，而它不得自己 spawn `git`）。
  - `recreate_on_branch` 要处理「登记在但目录不在」的陈旧登记：先 `is_stale_registration` 判定再 `git worktree prune`（与 `create` 同款处理）。
- **测试场景**（`worktree_resolver.rs` 的 `#[cfg(test)]`，用临时 git 仓；`WORKTREES_ROOT` 经 `set_worktrees_root` 指到临时目录并 `env_lock`）:
  1. 新树：`resolve("pr-42")` ⇒ 落点存在、`branch == "worktree-pr-42"`；
  2. 复用：连调两次 ⇒ 树 HEAD 不变、分支数不增；
  3. 分支不对：先建 `other` 分支的树占同落点（或直接改登记）⇒ `Err`，树 HEAD 未动；
  4. 落点被普通目录占 ⇒ `Err`；
  5. **删树留分支后重建**：`worktree::remove` → `resolve` 同名 ⇒ 成功且分支是该分支；
  6. 非法名（`""` / `".."` / `"-x"`）⇒ `Err` 且落点尚不存在（名字校验先于 IO）；
  7. `create` 失败（如分支冲突之外的原因）⇒ worktrees 根下无该落点。
- **验证命令**:
  - `cargo test -p ys-agent --bin ys-agent -- worktree_resolver` — 期望 ≥7 passed
  - `cargo test -p ys-agent --bin ys-agent -- worktree` — 期望既有 `worktree.rs` 用例全过
  - `cargo test -p ys-agent --test worktree_cli` — 期望既有 CLI 用例全过（含 `n4_invalid_names_rejected_without_side_effects`）
  - `./scripts/cargo-build.sh --tests` — 期望退出 0
- **变异要求**：① 把「分支已存在」那支退回 `worktree::create`（带 `-b`）⇒ 用例 5 红；② 去掉「登记在但分支不同就硬失败」⇒ 用例 3 红；③ 把 `validate_name` 挪到建树之后 ⇒ 用例 6 红。
- **deps 理由**: `U1(soft)` — 只需 trait 签名已冻结（编译用），不阻塞开工

### U4 — 两个 SKILL.md + `.gitignore` + `CONTRIBUTING.md`  [shallow]

- **涉及文件**: `.yushan/skills/review-pr/SKILL.md` (新建), `.yushan/skills/merge-pr/SKILL.md` (新建), `.gitignore` (修改), `CONTRIBUTING.md` (修改)
- **要点**:
  - 两份 SKILL.md **逐字照 `docs/arch/pr-review-workflow/design.md` §1.2 的代码块**（含 frontmatter：`review-pr` 只有 `name` / `description`；`merge-pr` 多一行 `disable-model-invocation: true`）。
  - `.gitignore` 在 `tmp/` 附近加一行 `.yushan/memory/`。
  - `CONTRIBUTING.md` 的「## PR 合入与署名」小节补两句：**一律 squash 成单 commit 合入**（「保留提交历史」例外不适用于本流程）与 **合入由人发话**（`/review-pr` 只审到待合入；`/merge-pr` 才合入）。
- **验证命令**:
  - `ls .yushan/skills/review-pr/SKILL.md .yushan/skills/merge-pr/SKILL.md` — 期望两个文件都在
  - `grep -n '\.yushan/memory/' .gitignore` — 期望命中 1 行
  - `grep -n 'disabled\|合入由人发话\|一律 squash' CONTRIBUTING.md` — 期望两句都命中
- **deps 理由**: 无（纯文本，不依赖 U1–U3）

### U5 — skill 机制性质与装配断言  [deep]

- **涉及文件**: `apps/ys-agent/tests/pr_workflow_repo_docs.rs` (新建), `apps/ys-agent/src/skills.rs` (修改，仅加用例)
- **要点**（`apps/ys-agent` 只有 bin、没有 lib ⇒ 集成测试**只能**做纯文本断言；要调 `skills::*` 的断言必须写在 `apps/ys-agent/src/skills.rs` 的 `#[cfg(test)]` 里）:
  - `tests/pr_workflow_repo_docs.rs`（纯文件文本，`env!("CARGO_MANIFEST_DIR")` 定位仓库根 = `../..`）：
    - `review-pr/SKILL.md` 的**每条 `command=` 行**都不含 `git merge` / `git push` / `git commit`（M9；**别按整篇子串判** —— 正文含 `git merge-base` 与一句「不执行 `git merge` …」，整篇判会自己踩自己）；
    - `merge-pr/SKILL.md` 正文含 `git status --porcelain`（早检查）与 `verify.sh`（完整门），frontmatter 含 `disable-model-invocation: true`（M10b / M10）；
    - `.gitignore` 含 `.yushan/memory/`；`CONTRIBUTING.md` 含「一律 squash」与「合入由人发话」；
    - 仓库根的 `.yushan/skills/{review-pr,merge-pr}/SKILL.md` 都存在。
  - `apps/ys-agent/src/skills.rs` 的 `#[cfg(test)]` 加一条 M10 用例：扫仓库根 `.yushan/skills`（同样 `env!("CARGO_MANIFEST_DIR")/../..`）⇒ `catalogue.lines` 里**没有** `merge-pr` 那一行、`entries` 里有、`expand_invocation("/merge-pr 42", &catalogue.entries)` 是 `Some`（且 `review-pr` 那行在 `lines` 里）。
  - 装配断言（父表 18 / 子表 11 / `-p` 无 `bash_bg` / `bash` schema 有 `worktree`）**已经**由 U2 在 `toolset.rs` 与 `bash.rs` 的既有测试里守着 ⇒ 本单元不再单列。
- **验证命令**:
  - `cargo test -p ys-agent --test pr_workflow_repo_docs` — 期望 ≥6 passed
  - `cargo test -p ys-agent --bin ys-agent -- skills` — 期望既有用例 + 新那条全过
- **变异要求**：把 `merge-pr/SKILL.md` 的 `disable-model-invocation: true` 删掉 ⇒ `skills.rs` 的 M10 用例必须红（`pr_workflow_repo_docs` 那条 frontmatter 断言也应变红）。
- **deps 理由**: `U4(hard)`（要读那两个文件）、`U2(soft)`（只查 `bash` 的 schema 里有 `worktree`）

## 验证清单

- [ ] 每个不变量都有对应用例，且能被破坏后变红
- [ ] `bash scripts/check-dag.sh [ROOT] docs/exec-plans/2026-12-27-pr-review-workflow.md` — PASS
- [ ] `./scripts/cargo-build.sh --tests` 退出 0
- [ ] `./scripts/par-test.sh` 退出 0
- [ ] `cargo clippy --all-targets` 与 `cargo fmt --check` 干净
- [ ] `python3 scripts/lint-fn-length.py` 与 `python3 scripts/lint-fn-name.py` 无违例
