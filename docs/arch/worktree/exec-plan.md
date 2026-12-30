# worktree CLI 执行计划

> 每个任务按目录/文件划分。**依赖声明是并发调度的依据** —— Phase 3 据此合并执行单元并划分波次。

## 上下文引用

参考设计计划：`docs/arch/worktree/design-plan.md`

## 基线

- **基线 ref**: `<Phase 3 开始时由 scripts/baseline.sh 填写>`
- 用途: review 执行 `git diff <基线 ref> -- <files>` 取字节级证据（含 `??` 新文件）

## 任务清单

### Task 1: `apps/coding-agent/src/worktree.rs` — worktree 核心模块 [type=impl]

- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/worktree.rs`（新增）
- **描述**: 全仓唯一 git 调用点。含：
  - `WorktreeError { NotARepo, GitUnavailable, InvalidName(String), NotFound(String), Git(String) }`
  - `worktrees_dir()` —— `YUSHAN_WORKTREES_DIR` 覆盖，否则 `$HOME/.yushan/worktrees/`
  - `main_repo(cwd) -> Result<RepoInfo>` —— 用 `git rev-parse --git-common-dir` 的**父目录**取主仓根与名
    （**不是** `--show-toplevel`：在树内运行会返回树根）
  - `path_for(repo, name)` —— `name` 校验（非空、无 `/` `\`、非 `.`/`..`）+ HOME 相对路径前缀拼接
  - `auto_name()` —— 复用 `wiring::new_session_id()` 的时间戳形态（零新依赖、零碰撞）
  - `create(repo, Option<&str>)` —— `git worktree add -b worktree-<name> <path> HEAD`；**捕获子进程输出**；
    建软链 `<path>/.yushan` → 主仓 `.yushan`（无则跳过）；同名陈旧 registration ⇒ `git worktree prune` 重试一次
  - `list(repo)` —— `git worktree list --porcelain` 筛出 ys 目录下的条目 + `dirty`（`git status --porcelain`）
  - `remove(repo, name)` —— `git worktree remove <path>`；**透传 git 拒删原因**
  - `attach_target(cwd, name) -> Result<PathBuf, WorktreeError>`（工作区，单一返回值）
- **关联测试任务**: Task 2
- **依赖**: 无

### Task 2: `apps/coding-agent/src/worktree.rs` — 内联单元测试 [type=test]

- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/worktree.rs`（同文件 `#[cfg(test)] mod tests`）
- **描述**: 覆盖 `auto_name` 唯一性/格式、`path_for` 的 name 校验（空 / `a/b` / `../evil` / `..`）、
  HOME 相对路径变换、`main_repo` 在临时仓与树内的解析
- **验证方法**:
  - `cargo test -p ys-coding-agent worktree` — 期望全部 passed
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 1
- **依赖**: Task 1

### Task 3: `apps/coding-agent/src/main.rs` — CLI 接线 [type=impl]

- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/main.rs`
- **描述**:
  - `Args` 加 `worktree: Option<WorktreeCmd>`；新增 `enum WorktreeCmd { Create(Option<String>), Attach(Option<String>), List, Remove(String) }`
  - `parse_args` match 首 token 加 `"worktree"` 臂（**纯增量**，不扰动既有 `_ =>` 静默 Interactive 行为）
  - `main()` 在 `Config::from_env()`(:1207) 后、skill 扫描(:1224) 前分流：
    `Create`/`List`/`Remove` 执行后**早退**；`Attach` ⇒ `worktree::attach_target()` 成功后 `config.cwd = 树路径`，
    失败 ⇒ 响亮警告 + 保持 cwd 不变继续启动
  - 抽 `worktree_exit_line(...)`，在 **两个**既有退出打印点（`main.rs:801` `persist_single_turn`、
    `main.rs:1194` TUI 退出后）各追加一行
- **关联测试任务**: Task 4
- **依赖**: Task 1

### Task 4: `apps/coding-agent/src/main.rs` — `parse_args` 单元测试 [type=test]

- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/main.rs`（既有 `mod tests`）
- **描述**: `["worktree","create","x"]` / `["worktree","list"]` / `["worktree","attach"]` 的解析矩阵；
  未知动词 ⇒ `Err`；**非 flag 首 token 仍静默 Interactive**（防回归）
- **验证方法**: `cargo test -p ys-coding-agent parse_args` — 期望全部 passed
- **关联 impl**: Task 3
- **依赖**: Task 3

### Task 5: `apps/coding-agent/tests/worktree_cli.rs` — CLI 集成测试 [type=test]

- **涉及目录**: `apps/coding-agent/tests/`
- **涉及文件**: `apps/coding-agent/tests/worktree_cli.rs`（新增）
- **描述**: 真起临时 git 仓，覆盖测试合同 **N1 / N3 / N5 / N6 / N10**（以及 N8 降级、N9 退出行）。
  必须 `env_lock()` + `EnvRestore` 改 `YUSHAN_WORKTREES_DIR`（避免写进用户真实的 `~/.yushan/worktrees/`）
- **验证方法**:
  - `cargo test -p ys-coding-agent --test worktree_cli` — 期望全部 passed
- **关联 impl**: Task 3
- **依赖**: Task 3

## 文档任务（无 impl/test 配对）

### D1: `docs/arch/worktree/design.md` + `docs/adr/0034-worktree-cli.md` + `docs/arch/worktree/context.md`

- **描述**: 按用户两项裁定修订三份设计文档 —— ① 用**软链 `.yushan`** 替代「项目根」两量机制；
  ② 落点从 `<repo>-<name>` 改为 `<仓库的 HOME 相对路径，`/`→`-`>-<name>`
- **复核**: Phase 4 Finalize（纯文档，无测试）

## 波次计划（Phase 3 计算后回填）
