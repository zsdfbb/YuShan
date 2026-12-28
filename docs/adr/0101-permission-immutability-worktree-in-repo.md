# 0101 — 权限配置启动期定死 + 受管 worktree 落进仓库内

## Status

accepted ｜ 设计：[`docs/arch/permission-immutability-and-friction/design.md`](../arch/permission-immutability-and-friction/design.md) ｜
上下文：[`context.md`](../arch/permission-immutability-and-friction/context.md) ｜
最高原则：[`docs/principles.md`](../principles.md) P1 ｜
后被 [`0102`](0102-all-tools-via-sandboxed-subprocess.md) 接续（那份管「文件工具怎么进沙箱」）

## 背景

P1 规定：**权限配置（读写根 / 网络 / 凭据拒绝清单）启动期一次确定，运行后不可变、不可绕过**；
workspace = 权限配置 + 工作目录 + 其余会话归属，其中**只有工作目录可调**。

按这把尺子，现有实现有三处冲突：

1. `/cd` 走 `install_agent` → `*exec = built.exec`（`app_loop.rs:2040` 一带）—— 换了工作目录就把
   沙箱写根跟着新目录重算。
2. `bash` 的 `worktree` 入参走 `Exec::for_workspace`（`launch.rs:344`）—— 拿树路径再造一份
   `build_config`，写根变成那棵树。同样的模式还给 `bash_bg` 加了这个入参的草案（未实施）。
3. `git_dirs_outside`（`launch.rs:667`）读 `<ws>/.git` 的 `gitdir:` 当写根 —— 那个文件模型可写，
   指向 `/` 时写根变成 `/`（已复现）。

这三处同源：**受管 worktree 建在主仓外**（`~/.yushan/worktrees/...`，`worktree.rs:87`），
所以运行期必须「换一个 workspace 就重算一份写根」。

## 方案对比

| 方案 | 描述 | 优点 | 代价 |
|---|---|---|---|
| A | 保留 `for_workspace`，但把「启动期算好的权限配置」传给每次调用重算 | 不改落点 | 仍在运行期造沙箱 —— P1 要的是**不可变**，不是「算得一样」 |
| **B** | **把受管 worktree 移进仓库：`<仓库根>/.yushan/worktree/<树名>`，默认进 `.git/info/exclude`，harness 自己过滤** | 树与 gitdir 本就在仓库写根内 ⇒ `for_workspace` / `git_dirs_outside` 整条塌掉；树里能直接 `cargo build` | 树进仓后主仓会话可写树；要补过滤面（搜索/脚本/status） |
| C | 废除 `worktree` 入参、PR 工作流改成「启动在树里」 | 概念最少 | 失去同会话内跨树操作；每棵树要起一个会话 |
| D | 权限配置按「启动期登记一批树」给 | 保留跨树 | 启动期得预知有哪些树（拿不到，树是运行期才知道的） |

## 决策

选择 **B**，并配四条约束：

1. **落点 = `<仓库根>/.yushan/worktree/<树名>`**（`worktree.rs::path_for`）。树与它的 gitdir/commondir
   都在仓库根内 ⇒ 写根 = 仓库根就覆盖了它们 ⇒ `for_workspace`（`launch.rs:344`）删除。
   `git_dirs_outside`（`launch.rs:667`）也删除（它读工作区可写的 `.git` 文件当写根，是可绕过点），
   但它的**正当用途不能丢**：会话可能直接从树里启动（人 `cd` 进树再起 `ys-agent`），那时写根若是树本身，
   树的 `.git` 指向 `<仓库根>/.git/worktrees/<名>`（在树外）⇒ `git commit` 被拒。
   取而代之的是一条**纯路径推导**（三平台 `build_config` 同一条）：cwd 形如
   `<X>/.yushan/worktree/<名>` ⇒ 写根补上 `<X>`。它不读任何文件，所以 `gitdir: /` 再也不能改变写根。
2. **忽略走 `.git/info/exclude`，不动 `.gitignore`**（不污染 PR diff、不影响 `pr-merge` 干净检查）。
   `worktree::create` 成功后幂等追加一行 `.yushan/worktree/`。
   **harness 自己过滤**（POSIX 降级路径不读 gitignore）：三个 Python 脚本的 `rglob("*.rs")` 跳过该目录；
   `grep` / `find` 的**降级路径**精确排除该路径（**不**往 `EXCLUDED_DIRS` 加 `worktree`，会误伤同名目录）。
3. **`worktree` 入参保留但退化成只换 cwd**：不再造 `Exec`；`bash_bg` 也接同一个入参（此前传了会被
   静默忽略 —— 那是那次「全绿其实是假的」的直接成因）。
4. **`worktree remove` 连目录一起删**：默认 `--force` → `-f -f` → `remove_dir_all` + `git worktree prune`。
   脏树拒删就意味着盘一直被占着，与「释放空间」相背 ⇒ 宁可丢掉树上未提交改动并在回显里说清。

另外三条随 P1 对齐：
- **`/cd` 只换工作目录**，不重建 `Exec`（`app_loop.rs:1209` 的「四者一起换」注释要改）。
- **`/resume` 算「给定启动态」**，不再按新路径现算权限配置。
- **`bash` / `bash_bg` 收到不认识的参数就硬报错**（列参数名 + 可用参数）；只限这两个工具，
  因为 `subagent_async` 至今还用着 schema 没写的旧别名 `mode`（`subagent.rs:2129`）。

## 后果

- **好**：三处 P1 冲突一起消失；树里构建不再需要 `CARGO_TARGET_DIR` 之类绕法；`git_dirs_outside`
  那条「从工作区可写文件现算写根」的绕过消失；树里启动也能 commit（靠路径推导）。
- **代价**：主仓会话写得到树（边界没变，仍是仓库根 —— 但旧文档「树在主仓外、主仓写不到」的前提作废）；
  要补过滤面；旧树（在 `~/.yushan/worktrees`）不自动迁移。
- **要回写**：`ADR-0097`（`/cd` 语义）、`ADR-0100`（`worktree` 入参的写根切换）、
  `docs/arch/session-cwd-switch/`、`docs/arch/pr-review-workflow/`（树在主仓外 / 合入靠把手）。

## 被否决的方案

- **A**：`for_workspace` 即使在启动期算好也会在运行期造沙箱；P1 要的是「不可变」，不是「算得一样」。
- **C**：PR 工作流要在同会话里跨树（fetch → 审 → 测 → 回主仓合入），拆成多会话把简单的事变复杂；
  且没解决 `git_dirs_outside` 的绕过。
- **D**：树是运行期才知道的（PR 号即树名），启动期拿不到清单。
