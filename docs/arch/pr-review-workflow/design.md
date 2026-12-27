# PR 审核工作流 — 架构设计（审核与合入分两段）

## 1. 做成什么样子

在主仓起 `ys-agent`，敲 `/review-pr 42`：它把 PR 搬进一棵受管 worktree 里审核、跑快测，**到此为止** ——
树停在 PR 的 head 上，主线一个字没动，报告写清结论与下一步。用户看过之后敲 `/merge-pr 42`，
才做 squash 合入、再审核、完整门、推送。

**合入永远由人发话触发**：审核那半的 skill 里没有合入指令，合入那半的 skill 模型看不到正文
（`disable-model-invocation: true`），只有用户敲 `/merge-pr` 才会展开。

**做完之后新增四件东西**：`bash` 工具的一个可选入参 `worktree`、两个项目级 skill
（`.yushan/skills/review-pr/` 与 `.yushan/skills/merge-pr/`）、以及 `ys-tool` 里的一个解析 trait。
下面就是它们的实际样子；后面各节是论证。

### 1.1 产物一：`bash` 的入参多一项，回显多一行

`adapters/tools-basic/src/bash.rs` 的 schema 加一个可选字段（`command` / `timeout` 不动）：

```json
{
  "type": "object",
  "properties": {
    "command": { "type": "string", "description": "要执行的 shell 命令" },
    "timeout": { "type": "number", "description": "超时秒数" },
    "worktree": { "type": "string", "description": "受管 worktree 名；本次调用在那一棵树里跑（写根 = 该树），不改会话工作区" }
  },
  "required": ["command"]
}
```

**请求**：

```json
{ "command": "git status --porcelain", "worktree": "pr-42" }
```

**成功回显**（`note` 追加在正文之后，与既有的 `cd` 剥离注记同一位置；worktree 那条在前、`cd` 剥离那条在后）：

```
[已切到受管 worktree pr-42：/home/zs/.yushan/worktrees/Develop/YuShan/YuShan/pr-42]
```

**降级要看得见**：会话有沙箱（`self.exec.has_sandbox()`）但 `for_workspace` 重造后没了（`!exec.has_sandbox()`）
⇒ 注记**多一行**，因为 `for_workspace` 失败会退回直通（与 `detect` 的降级语义一致，但 `detect` 会在启动期给 hint，
这里没有别的地方说）：

```
[本树执行器未能重建沙箱 ⇒ 这次调用不受限运行]
```

**失败回显**（三类，都不改会话状态，也不留半棵树）。两种出口按「模型能否改个参数就修好」分：
能改 ⇒ `Err(ToolError::InvalidInput)`；宿主状态不对、改参数也没用 ⇒ `Ok(is_error: true)`。

| 情形 | 出口 | 回显 |
|---|---|---|
| 名字非法（空 / `.` / `..` / 含 `/` `\` / 以 `-` 开头） | `InvalidInput` | 命令行首行：`命令参数无效：非法的 worktree 名「..」（InvalidName）：不得为空、不得含 / 或 \\，也不得是 . 或 ..`（实际文案里名字带反引号；以 `-` 开头那条在末尾多一句「也不得以 - 开头」） |
| 树存在但分支不是 `worktree-<name>` | `is_error` | 正文：`受管 worktree pr-42 已存在但分支是 other，不是 worktree-pr-42；拒绝接管。要复用请先 git worktree remove --force <落点>，或换一个树名` |
| 建树失败（git 非零） | `is_error` | 正文末行：`git 命令失败（Git）：…；<create_error_hint>`（如「落点已存在同名条目」/「分支已存在」） |

**落点不再单独做「越界」校验**：`validate_name` 已拒 `/` `\` `.` `..`，`path_for` 就是
`worktrees_dir()` 逐分量拼 `repo_components()` 再拼 `name`（`apps/ys-agent/src/worktree.rs:129`）—— 校验之后再拼，
算出的路径**必然**在 worktrees 根下且深度 +1。这条判断走不到，所以不写代码、不设 M3。

### 1.2 产物二：两个项目级 skill（随提交入库）

合入与审核**拆成两条 `/` 命令**：`/review-pr` 只审到待合入；`/merge-pr` 才合入与推送。
后者带 `disable-model-invocation: true` —— 它**不进模型目录**（`skills.rs:57`，
`catalogue` 只把 `model_visible == true` 的条目排进 `lines`，`skills.rs:250`），但用户敲 `/merge-pr`
仍能展开（`expand_invocation` 只查 `user_invocable`，`skills.rs:371`）。

**`.yushan/skills/review-pr/SKILL.md`**

```markdown
---
name: review-pr
description: 把 GitHub PR 搬进受管 worktree 审核与快测，停在待合入状态并报告。Use when 用户给出 PR 号要求审核。
---

# 审核一个 PR（不合入）

输入：`<PR 号> [需求补充]`。树名固定为 `pr-<号>`。**所有建树 / 换工作区的动作都经 `bash` 的 `worktree` 入参，
不要自己 `cd` 到工作树，不要改会话工作区。** **本 skill 不合入、不推送、不改主线** ——
用户看过报告后自己敲 `/merge-pr <N>` 才会合。

## 0 准备

- 树名 `pr-<N>`；树里的每一步都带 `worktree` 入参。
- **先 `git fetch origin`**（后面每一处 `origin/<主线>` 都要它新鲜：只 fetch PR ref 不会更新主线的
  远端跟踪分支，`merge-base` 就会拿老 base，diff 范围静默变大）。

    0a  bash command="git fetch origin"

- 主线分支名（以下记为 `<主线>`）—— `origin/HEAD` **不一定存在**（新 clone 常见）：

    0b  bash command="git symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null | sed 's|^origin/||'"
        # 空 ⇒ 兜底 1：依次试 master / main（git rev-parse --verify --quiet refs/remotes/origin/<名>）
        #      兜底 2：git remote show origin 里的 HEAD 行（注意 locale：中文是「HEAD 分支：」，不要 grep 英文）
        #      都不行 ⇒ 停在 0 报告

## 1 取 PR（在树里）

    1a  bash{worktree:"pr-<N>"} command="git fetch origin refs/pull/<N>/head && git log -1 --format=%H"
    1b  bash{worktree:"pr-<N>"} command="git reset --hard FETCH_HEAD"

- `1a` 失败（`无法找到远程引用` / 无远端 / 没有 `origin`）⇒ 停在第 1 步报告。
- `1b` 只动树，主线不受影响。

## 2 需求原文

    2a  bash{worktree:"pr-<N>"} command="git log --reverse --format='%an <%ae>|%s' $(git merge-base origin/<主线> HEAD)..HEAD | head -3"
    2b  bash{worktree:"pr-<N>"} command="git log --reverse --format=%B $(git merge-base origin/<主线> HEAD)..HEAD | head -20"

优先级：**用户在 `/review-pr` 后给的补充** > `2b` 里首段的**第一条 commit**（`CONTRIBUTING.md` 写：关键信息写在第一条 commit 的首行与正文第一段）> 都没有。
两处都没有 ⇒ 只跑标准轴，并在报告开头写明「未做规格核对」。

## 3 审核（只审，不改）

    3a  bash{worktree:"pr-<N>"} command="git diff $(git merge-base origin/<主线> HEAD) HEAD"

用 `code-review` skill 审 `3a` 的输出 + 需求原文。有 `blocking` ⇒ **停在报告**（列出问题与位置）；
`should-fix` 记进报告末尾。审核阶段**不改树里的文件**。

## 4 快测

    4a  bash{worktree:"pr-<N>"} command="./scripts/verify.sh --tests-only"

实测 49.6s，落在 295s 预算内，**不需要传 `timeout`**（传了也只会被外层预算钳到 295s）。
失败 ⇒ 停在报告（**不代修 PR**）。

## 5 报告（到此为止，不合入）

- 结论：可合入 / 有 blocking 几条（每条带位置）/ 快测失败。
- 树的状态：`bash{worktree:"pr-<N>"} command="git rev-parse HEAD && git status --porcelain"`（head 与是否脏）。
- 下一步：可合入时写一句「确认后敲 `/merge-pr <N>`」；有问题时给出问题清单与修复建议。
- **不执行** `git merge` / `git commit` / `git push` / 任何对主线或远端的写操作。
```

**`.yushan/skills/merge-pr/SKILL.md`**

```markdown
---
name: merge-pr
description: 把审核通过的 PR squash 合入主线、再审核、跑完整门并推送。
disable-model-invocation: true
---

# 合入一个审过的 PR（人类发话后才做）

输入：`<PR 号>`。这是不可逆动作（改主线 + 推远端），**只能由用户敲 `/merge-pr` 触发**。

## 0 准备（在主仓，不带 `worktree` 入参）

    0a  bash command="git status --porcelain"
        # 非空 ⇒ 停下报告「主仓有未提交改动，先处理掉再合入」，不要继续
        # （`.yushan/memory/` 已进 .gitignore，所以 `remember` 写的 MEMORY.md 不会出现在这里）
    0b  bash command="git rev-parse HEAD"        # 记为 pre_squash
    0c  bash command="git fetch origin"

- 树名 `pr-<N>`；主线分支名取法与 `review-pr` 的 `0b` 相同（`origin/HEAD` 可能不存在，兜底走
  「依次试 `master`/`main`」；**不要 grep `HEAD branch:`** —— 中文 locale 下那行是「HEAD 分支：」）。
- `0a` 不是可选的：`2c` / `2e` 失败时会 `git reset --hard <pre_squash>`，而那会**抹掉主线上已改未
  提交的文件**（实测）；`2e` 的 `git commit` 还会把工作区里别人的改动一并提交进去。

## 1 确认树在待合入状态

    1a  bash{worktree:"pr-<N>"} command="git rev-parse HEAD && git status --porcelain"
    1b  bash{worktree:"pr-<N>"} command="git log --reverse --format='%an <%ae>|%s' $(git merge-base origin/<主线> HEAD)..HEAD | head -1"
    1c  bash{worktree:"pr-<N>"} command="git log --reverse --format=%b $(git merge-base origin/<主线> HEAD)..HEAD | head -1"

- `1a` 的 head 与 `/review-pr` 报告里的不一致（PR 又动过）⇒ 停在 1 报告，先重跑 `/review-pr`。
- `status --porcelain` 非空（树脏）⇒ 停在 1 报告，不合入。

## 2 squash 合入主线（回主仓，不带 `worktree` 入参）

    2a  bash command="git fetch origin <主线> && git merge --ff-only origin/<主线>"
        # 非快进（本地主线有未推送的 commit）⇒ 停在 2 报告，不要 rebase 也不要 reset
    2b  bash command="git merge --squash worktree-pr-<N>"
    2c  读 2b 的 `git status --porcelain`：有 `UU` ⇒ bash command="git reset --hard <pre_squash>"，停在 2 报告「与主线冲突，未合入」
        # 只因为 0a 已经确认过工作区干净，这记 reset 才安全
    2d  原作者 / 首行 / 正文第一段取第 1 步的 `1b` / `1c`（**第一条 commit**，不是最后一条）

    2e  bash command="GIT_COMMITTER_NAME=\"$(git config user.name)\" \
                        GIT_COMMITTER_EMAIL=\"$(git config user.email)\" \
                        git commit --author=\"<原作者>\" -m \"<原作者的首行>\" \
                        -m \"<原作者正文第一段>\" \
                        --trailer \"Co-authored-by: $(git config user.name) <$(git config user.email)>\""

- 原作者与 `git config user.name` + `user.email` 完全相同 ⇒ **不写 `--trailer`**。
- 第一条 commit 无正文 ⇒ `-m ""` 无害（实测只多一个空行），不必特判。
- `2e` 失败（空提交 / 钩子拒）⇒ `git reset --hard <pre_squash>` 后停在 2（同样靠 0a 的干净前提）。

## 3 再审核主线

    3a  bash command="git show --stat HEAD"

对 `3a` 的 commit 再跑一次 `code-review`（范围只有这条 commit）。

## 4 fix commit（仅在 3 有 blocking 时）

    4a  在主仓改文件（`edit` / `write`）
    4b  bash command="git add -A && git commit -m \"fix: <一句话>\" -m \"<为什么>\""

**不改写已合入的 commit**（不 `amend`、不 `rebase`）；这条 fix commit 的作者是维护者。
回到第 3 步重审，直到无 blocking。

## 5 完整门（全程唯一一次）

先看工具表里有没有 `bash_bg`。**没有**（`-p` / `--json` 模式不挂）⇒ 停在这里报告：
「完整门需要在交互模式下跑（`bash_bg` 只在交互会话挂载）」—— **不 push**。

    5a  bash command="git status --porcelain"        # 必须为空
    5b  bash_bg command="./scripts/verify.sh" timeout=3600
    5c  等它跑完的通知（**不要 poll**），读完成正文里的最后 40 行

`5b` 非 0 ⇒ **不 push**，把失败原文写进报告。
被打断（通知里是「被 harness 杀」）⇒ `bash command="git checkout -- ."` 复原被注入的源码，再复查
`git status --porcelain` 为空，然后**不 push** 并报告。

（`5a` 不是多余一步：变异脚本的 `selection` / `theme` 两组要求目标源码无未提交改动
 —— `scripts/verify.sh:29`。）

## 6 推送（不可逆）

    6a  bash command="git push origin HEAD:<主线>"
    6b  bash command="git show --stat HEAD && git rev-parse HEAD"

`6a` 被拒（非快进 / 远端钩子）⇒ **不 `--force`、不 `amend`**，报告远端原文。

## 7 报告

一行 commit 号 + 一行 `Author:` / `Co-authored-by:` + 审核结论（blocking 0 条 / 几条）+ 完整门实测数字
（用例数、变异注入数、耗时）。
```

量级：两个 skill 各约 1.6 KiB，各随 `/review-pr` / `/merge-pr` 展开进一条 user 消息
（`expand_invocation` 的上限 64 KiB，`apps/ys-agent/src/skills.rs:12`）。系统提示的 skill 目录段里
**只多 1 行**（`review-pr`；`merge-pr` 的 `model_visible=false` 不进目录，`skills.rs:250`），而 `/` 浮层与
Tab 补全两条都看得见（`selectable_skills` 不看 `model_visible`，`crates/ys-tui-coding/src/completion.rs:74`）。

连带效应（不需额外改动）：仓库多出 `.yushan/` 目录后，两条命令自动出现在 `/` 浮层与 Tab 补全里
（`roots[0]` = 项目级，同名胜用户级），无需注册。

**要顺手加的一行**：`.gitignore` 添 `.yushan/memory/`。`.yushan/` 原来没入库（一切正常），现在
`.yushan/skills/` 要提交，于是 `.yushan/` 成了已跟踪目录 —— 而 `remember project` 会写
`.yushan/memory/MEMORY.md`（`apps/ys-agent/src/config.rs:792`），那会是一个永久的未跟踪文件，
把 `merge-pr` 第 5 步要求的「`git status --porcelain` 为空」永远挡死。ADR-0099 定过「不忽略
`.yushan/memory/`」，那条的前提是 `.yushan/` 整体未入库；现在前提变了，在这里改口并写回 ADR。

### 1.3 产物三：解析 trait 与装配注入

`crates/ys-tool/src/worktree.rs`（新，与 `approval.rs` 同层）：

```rust
/// 受管工作区解析器：名字 → 已校验且存在的树落点（不存在则建）。
pub trait WorktreeResolver: Send + Sync {
    fn resolve(&self, name: &str) -> Result<PathBuf, String>;
}
```

`apps/ys-agent/src/worktree_resolver.rs` 实现它，持主仓根：

```rust
impl WorktreeResolver for HostWorktrees {
    fn resolve(&self, name: &str) -> Result<PathBuf, String> {
        worktree::validate_name(name).map_err(|e| e.to_string())?;   // 先于任何 IO
        let path = worktree::path_for(&self.repo, name).map_err(|e| e.to_string())?;
        // 存在：登记在且分支 == worktree-<name> ⇒ 复用；否则硬失败
        // 不存在 ⇒ worktree::create(&self.repo, Some(name))
        ...
    }
}
```

### 1.4 用户看到的一次会话

1. 在 `~/Develop/YuShan` 起 `ys-agent`（TUI）。它有 `.yushan/skills/{review-pr,merge-pr}/SKILL.md`（本仓提交入库）。
2. 敲 `/review-pr 42` → 模型展开 skill，先 `bash{worktree:"pr-42"}` 取 PR。宿主建出
   `~/.yushan/worktrees/Develop/YuShan/YuShan/pr-42`（分支 `worktree-pr-42`），这一条命令的写根就是那棵树；
   **会话的 `cwd` 不动**（`/status` 仍是主仓，历史不动）。
3. 审核 + 快测跑完，**两者都过** ⇒ 模型停在第 5 步报告：`可合入`、树 head = `c3bbbe0`、快测 73 个二进制通过。
   **主线一个字没动，也一个字没推** —— 模型此刻手里没有合入的后续步骤（那在另一个 skill 里）。
4. 用户看过报告，敲 `/merge-pr 42` → 展开 `merge-pr` 的正文。核对树 head 没变、树干净 ⇒
   第 2 步回主仓 `git merge --squash worktree-pr-42` 并 `commit`（`Author:` 是原作者、`Co-authored-by:`
   是维护者）；第 5 步完整门（约 29.3 分钟）；第 6 步 `git push origin HEAD:<主线>`。
5. 报告末尾：`commit 5e95f52`、`Author: Alice Dev <alice@example.com>`、
   `Co-authored-by: Maint One <maint@example.com>`、`blocking 0 / should-fix 1`、`114 个变异点全部抓到`。
6. 出问题的时候：审核有 blocking ⇒ 第 3 步就停，报告问题与位置，主线没动；树名非法 ⇒ 见 §1.1 表格第一行；
   用户敲了 `/merge-pr` 但 PR 又动过（head 变了）⇒ 停在 `merge-pr` 第 1 步，让先重跑 `/review-pr`；
   push 被拒 ⇒ 停在 `merge-pr` 第 6 步并原样转述远端文案，本地 commit 留着。
7. 绕过新能力的兜底路径：不带 `worktree` 入参的 `bash` 行为与今天逐字节相同，仍在会话工作区；
   受管树可用 `ys-agent worktree list` 查看，`bash command="git worktree list"` 看真值。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 接缝是 `ys-tool` 的解析 trait，装配期注入 `BashTool` | 名字校验与落点派生在 `apps/ys-agent`，而 `BashTool` 在 `adapters/tools-basic`，依赖单向 ⇒ 只能这样连 |
| **D2** | 只给 `bash` 加一个树名入参，**不改会话工作区** | `ADR-0034` 的「无模型侧 worktree 工具」延伸而非推翻：不新增工具、不换工作区 |
| **D3** | 每次带 `worktree` 的调用**单造一份 `Exec`**，写根只等于该树 | 会话 `Exec` 的写根是主仓；换写根而不换工作区，唯一干净的位置 |
| **D4** | 树不存在才建；已存在且分支对 ⇒ 幂等复用；分支不对 ⇒ 硬失败 | 重跑同一个 PR 必须能继续；「接管别人的树」不可接受 |
| **D5** | `~/.cargo` 不进 Linux 写根，PR 带新依赖时流程停下报告 | 扩写根是不可逆的持久化面；`~/.cargo/config.toml` 能被改写 |
| **D6** | 完整门用 `bash_bg` 跑，不靠 `timeout` 拉长 | 实测 114 个变异点 28 分 37 秒，远超 `bash` 单次 295s 预算 |
| **D7** | 审核与合入**拆成两个 skill**，合入那个带 `disable-model-invocation: true` | 「合入要人类发话」不靠提示词自觉：合入的步骤模型根本看不到 |

## 2. 模块划分与落点

```mermaid
graph TD
  A[ys-tool::WorktreeResolver<br/>trait，无 IO] --> B[BashTool<br/>解析 → 造 Exec → 跑命令]
  C[apps/ys-agent<br/>HostWorktrees 实现] -->|装配期注入| B
  D[worktree.rs<br/>validate_name / path_for / create] --> C
  B --> E[tools-basic::Exec<br/>for_workspace]
  F[.yushan/skills/review-pr + merge-pr] -.提示词驱动.-> B
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `ys-tool` 的 `WorktreeResolver` | 一个同步方法：名字 → 已校验落点 | 新 | `crates/ys-tool/src/worktree.rs`（新），`crates/ys-tool/src/lib.rs:29` 的 `pub use` |
| `BashTool` 的树名入参 | schema 加字段、分支解析、换 Exec、加回显 note | 改 | `adapters/tools-basic/src/bash.rs:119`（结构）、`:609`（spec）、`:627`（call） |
| `Exec::for_workspace` | 同 policy / 同凭据 / 同 env，换写根 | 改 | `adapters/tools-basic/src/launch.rs:255`（`ExecInner` 存 policy 与凭据） |
| `HostWorktrees` | 实现 trait：校验 → 解析 → 复用或建树 → 半成品清理 | 新 | `apps/ys-agent/src/worktree_resolver.rs` |
| 装配注入 | 把实现交给 `BashTool`（父表 + 子表同一份） | 改 | `apps/ys-agent/src/assembly.rs:536`、`adapters/tools-basic/src/plugin.rs:39`（`BasicPluginInputs`） |
| skill 正文（审核） | 5 步：取 PR → 需求原文 → 审核 → 快测 → 报告（**不含合入**） | 新 | `.yushan/skills/review-pr/SKILL.md` |
| skill 正文（合入） | 7 步：确认树 → squash → 再审核 → fix commit → 完整门 → 推送 → 报告；带 `disable-model-invocation: true` | 新 | `.yushan/skills/merge-pr/SKILL.md` |
| 流程说明 | 「一律 squash」+ 署名约定（原作者 `Author` / 维护者 `Co-authored-by`）+ 「合入由人发话」 | 改 | `CONTRIBUTING.md`（PR 合入与署名 一节） |
| `.gitignore` | 加 `.yushan/memory/`（`remember project` 的落点，否则永远脏） | 改 | `.gitignore` |
| as-built 指针 | 实际形态与本文的分歧 | 新 | `docs/design-final/pr-review-workflow.md` |

依赖方向：`ys-tool` 不认识 git、不读盘；`adapters/tools-basic` 不认识 `worktree.rs`（它只认 trait）；
`apps/ys-agent` 是唯一同时认识两者的一方 —— 与 `ApprovalHandler` 的接法同形（`crates/ys-tool/src/approval.rs:14`）。

## 3. 关键数据流

**带 `worktree` 入参的一次调用**：

```
BashTool::call(input)
  ├─ input 无 "worktree" ⇒ 走今天的老路（逐字节不变）
  └─ 有 ⇒
       ①  resolver.resolve(name)          （宿主侧，同步；先校验、后磁盘）
       ②  错误？ → InvalidInput / is_error（见 §1.1 表）         ↘ 停，不 spawn
       ③  exec = self.exec.for_workspace(&tree)   ← 写根只等于该树（+ gitdir/commondir）
       ④  cwd = tree、SpawnSpec.cwd = tree、plan_cd_strip 用 tree
       ⑤  spawn → 跑 → finish（note 追加「已切到受管 worktree」）
                         ↘ 沙箱拒绝：既有 with_denied_notice 照常追加「沙箱拒绝：…」
```

**建树（`HostWorktrees::resolve`）**：

```
validate_name(name) + 拒首字符 `-`     → 失败：InvalidName（模型改参数能修）
   ↓
path = path_for(repo, name)
   ↓
list(repo) 里登记着 path？
  ├─ 是 且 branch == Some("worktree-<name>") 且落点目录在 ⇒ 复用，返回 path
  ├─ 是 但 branch 不同                        ⇒ 硬失败（不接管、不 force）
  ├─ 是 且 branch 相符但目录不在（陈旧登记）  ⇒ 不复用，落到重建支（prune 后重建）
  └─ 否
       ├─ path 已被普通目录/文件占着          ⇒ 硬失败（提示 prune 或换名）
       ├─ 分支 worktree-<name> 已存在           ⇒ git worktree add <path> worktree-<name>（**不带 -b**）
       └─ 分支也不存在                          ⇒ worktree::create(repo, Some(name))
                      ↘ 失败：若本次刚建出落点目录，remove(repo, name, force=true) 清掉，再返回错误
```

**「分支已存在但树不在」这一支是必需的**：`worktree::remove` 留分支（`apps/ys-agent/src/worktree.rs:383`），
删过树的 PR 再跑一次同名就会撞 `fatal: 一个名为 'worktree-pr-42' 的分支已经存在`（**实测**，
`git worktree prune` 救不了 —— 存在的是分支不是登记）。而 `worktree::create` 用的是
`git worktree add -b`，`-b` 要求分支**不存在**；所以这一支要自己走一次不带 `-b` 的 add
（**实测**：`git worktree add <path> worktree-pr-42` 能把树建出来，HEAD 落在那条分支上）。

**skill 驱动的流程**：两段，各见 §1.2 —— `/review-pr` 5 步（只读树，不碰主线），`/merge-pr` 7 步（改主线
并推送）。每一步的失败都是「停在当前步 + 原样报告」，不回退已做的步骤，也不改写主线已有的 commit。

**合入为什么由人发话**：`merge-pr` 的 `disable-model-invocation: true` 让它的正文**不进系统提示的 skill
目录段**（`skills.rs:250` 只排 `model_visible == true` 的条目），模型因此看不到「怎么合入」这套步骤；
而用户敲 `/merge-pr` 时 `expand_invocation` 只看 `user_invocable`（`skills.rs:371`），照常展开。
合入那 7 步只出现在被用户显式触发的这一条 user 消息里。

## 4. 有界性与可测不变量

- **M1 · 会话工作区不动**：带 `worktree` 的 `bash` 调用前后，`ToolContext.workspace_root`、
  `SessionMeta` / `WorktreeHandle` 一字不变。变异靶：把 `cwd` 写回 `self.workspace`（或顺手 `set_meta`），
  用例 `bash_with_worktree_does_not_touch_session_workspace` 应红。
- **M2 · 写根只等于该树**：构造出的沙箱 config 的 landlock 规则里，`rw` 只含该树（+ gitdir/commondir + `/tmp`），
  不含主仓工作树。变异靶：`for_workspace` 把主仓也加进写根，用例 `for_workspace_write_root_excludes_main_repo` 应红。
- **M3 · 非法名在建树之前就被拒**：`resolve` 被调的瞬间落点必须尚不存在。变异靶：把
  `validate_name` 挪到 `create` 之后，用例 `invalid_name_rejected_without_side_effects` 应红（`worktree_cli.rs:387` 有同款）。
- **M4 · 分支不对不接管**：树存在但分支是 `other` ⇒ `is_error`，且 tree 未被改动（`git rev-parse HEAD` 不变）。
  变异靶：分支判据改成「只要树存在就复用」，用例 `existing_tree_wrong_branch_hard_fails` 应红。
- **M5 · 幂等复用**：同一树名连续两次调用，第二次不再 `worktree add`（用「不产生新 branch」判定）。
  变异靶：去掉 `list` 查表直接 `create`，用例 `second_call_reuses_tree` 应红。
- **M6b · 删树留分支后能重建**：`worktree::remove` 删树（分支留着）后再调同一个树名 ⇒ 树重建成功、
  分支是 `worktree-<name>`。变异靶：这一支退回 `worktree::create`（带 `-b`），
  用例 `recreate_after_tree_removed_with_branch_left` 应红。
- **M6 · 失败不留半成品**：建树失败后 worktrees 根下无该落点。变异靶：删掉清理那一步，
  用例 `failed_create_leaves_no_tree_dir` 应红。
- **M7 · 错误出口按「模型能否改参数修好」分**：名字非法 ⇒ `Err(ToolError::InvalidInput)`；
  分支不对 / 建树失败 ⇒ `Ok(is_error: true)`（判据同时在 §1.1 表里）。变异靶：把分支冲突也映射成
  `InvalidInput`，用例 `wrong_branch_is_error_result_not_invalid_input` 应红。
- **不带 `worktree` 的调用逐字节不变**：由 `bash.rs` 基线时的 60 个测试函数守着（3044 行；本改动后 70 个 / 3451 行），
  **不再单列一条变异靶** —— 再加一条不会比既有用例更严。

- **M9 · `/review-pr` 不写主线**：`review-pr` 正文里**任何 `command=` 行**都不含 `git merge` /
  `git push` / `git commit`（判据按「命令行」判，不按整篇子串判 —— 正文本身有 `git merge-base`，还有一句
  「不执行 `git merge` / `git commit` / `git push`」，整篇子串判会自己踩自己）。变异靶：把合入步骤加回
  `review-pr` 正文，用例 `review_pr_skill_text_never_merges` 应红。
- **M10b · `merge-pr` 先看工作区干净再动**：主仓有未提交改动时，`merge-pr` 第 0 步就停（不合入、不
  `reset --hard`）。变异靶：把这一步从 skill 正文删掉，用例 `merge_pr_skill_checks_clean_worktree_first` 应红。
- **M10 · 合入 skill 模型看不见**：`merge-pr` 的 `model_visible == false`（`disable-model-invocation: true`），
  它在 `catalogue.lines` 里没有对应行、但在 `catalogue.entries` 里、且 `expand_invocation("/merge-pr 42")`
  能展开。变异靶：去掉那个 frontmatter 键，用例 `merge_pr_absent_from_prompt_but_invocable` 应红。

**不能做变异靶的**：squash 署名（`Author` / `Co-authored-by`）写在 skill 正文里，是提示词而不是代码 ——
变异测试注入不到。它的判据是**重放**：按 skill 的命令序列在一份临时仓里跑一遍，看
`git log -1 --format='%an <%ae>%cn <%ce>%b'`。**本次已重放**（见 §5 的成本基线表）。

## 5. 成本基线

| 形态 | 每会话 | 每轮 | 依据 |
|---|---|---|---|
| 快测（新树，冷 target）：`verify.sh --tests-only` | 0 | 无 | **实测 49.6s 全绿**（沙箱内、写根 = 新树） |
| 快测（新树，无沙箱） | 0 | 无 | **实测 40.1s 全绿**（73 个测试二进制、8 路并行；改动后 74 个） |
| 完整门（含 114 个变异点） | 0 | 无 | **实测**：全量 `mutation.py` **28 分 37 秒**（114/114 全被抓到，`/usr/bin/time`）；加一次 `verify.sh` 的测试段 40s ⇒ 完整门 **≈29.3 分钟** |
| 每次带 `worktree` 的调用，Linux 沙箱构造 | 0 | ≤ 1 ms | `from_config` 只读 `.git` 指针与 `commondir`，规则在 `spawn` 时才建（`linux/mod.rs:503`）—— **估算** |
| 每次带 `worktree` 的调用，macOS 沙箱构造 | 0 | 数十–数百 ms | `MacSandbox::new` 做 `validate` / SBPL 生成 / `canary_check`（fork `sandbox-exec` 做写探针，`macos/imp.rs:539`）—— **估算** |
| 新树第一次完整门的 `target/` | 5.6 GiB | — | **实测**（新树冷编译后的 `target` 体积） |
| squash 署名（原作者≠维护者 / =维护者 / 无正文） | 0 | 无 | **实测重放**：`git commit --author=… --trailer "Co-authored-by: …"` 一次即成 ⇒ `Author: Bob Dev <bob@example.com>` / `Co-authored-by: Maint One <maint@example.com>` / committer 是维护者 |
| 主线分支名 | 0 | 无 | **实测**：本仓 `origin/HEAD -> origin/master`（不是 `main`）⇒ skill 里用 `<主线>` 变量；**新 clone 里 `origin/HEAD` 不存在**（实测 `fatal: ref refs/remotes/origin/HEAD is not a symbolic ref`）⇒ skill 给兜底 |
| 删树留分支后重建 | 0 | 无 | **实测**：`git worktree remove` 后分支仍在（`worktree::remove` 的明写语义），带 `-b` 的 `create` 撞 `fatal: 一个名为 'worktree-pr-42' 的分支已经存在`；不带 `-b` 的 `git worktree add <path> worktree-pr-42` 能建出来 |
| `git reset --hard` 的破坏面 | 0 | 无 | **实测**：主线上已改未 add 的文件会被抹掉、未跟踪文件保留 ⇒ `merge-pr` 必须先 `git status --porcelain` 为空 |
| skill 的 1a/1b/2a/2b/3a 命令序列 | 0 | 无 | **实测重放**（本地裸仓 + `refs/pull/42/head`）：fetch / `reset --hard FETCH_HEAD` / 两个 `git log --reverse` / `merge-base` diff 全通，主线一字未改 |
| `bash` 单次 `tool_budget` | — | 295s | `bash.rs:22` `DEADLINE_MARGIN` 5s 扣自 300s（`ys-loop/src/basic.rs:79`） |
| `bash_bg` 单次寿命上限 | — | 900s 默认 / 3600s 最大 | `background.rs:225` |

结论：**快测装得进一次 `bash` 调用（295s 预算），完整门装不进** ⇒ 完整门走 `bash_bg`（`timeout=3600`，距寿命
上限还有约 1840s 余量），总时长约 29.3 分钟；**`bash_bg` 只在交互模式挂载**（`apps/ys-agent/src/main.rs:3954`）
⇒ `-p` / `--json` 下完整门跑不了，`merge-pr` 第 5 步停下报告。

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| 完整门被 `bash_bg` 的寿命打断 | 变异源码停在磁盘上，主线脏 | `verify.sh` 超过 3600s；或用户中断 | 跑完 `git status --porcelain` 必须为空作为通过条件；被打断则 `git checkout -- .` 复原后**不 push** 并报告 |
| PR 新增或升级依赖 | 快测 / 完整门在 `~/.cargo/registry/cache` 写时被 Landlock 拒 | context.md 已实测（`Permission denied (os error 13)`） | 默认停下报告「PR 引入新依赖，沙箱内无法下载」；**不放宽写根**（D5） |
| 模型漏带 `worktree` 入参 | 在主线里 `git reset --hard FETCH_HEAD`，直接改主线 | 模型没按 skill 写 `worktree` | 「是否带 `worktree`」在回显里留一行 note；出事后 `git reflog` 可追；**这是把手，不是护栏** |
| 模型用 `worktree` 参数建任意名字的树 | worktrees 根下树累积 | 任何带 `worktree` 的调用 | 名字按现有 `validate_name` 规则（不另造一套白名单）；`worktree list` 可查；**接受**（不加「仅限 `pr-`」的名字规则：那是猜用途） |
| 树与 `target/` 不被清理 | 每审一个 PR 多一棵（实测单树 5.6 GiB） | 长期使用 | `worktrees` 没有 sweep，只有手敲 `ys-agent worktree remove <name>`；**不自动加清理**（删错树比占盘贵）；报告里提一句「树在 `<落点>`，用完可 `worktree remove`」 |
| 两个会话同时跑同一个树名 | 两边在同一个树里 `reset --hard`，互相踩 | 用户开两个 TUI 审同一个 PR | **只在文档里写**「同一树名互斥，别并发跑同一个 PR」；不加锁（今天没有并跑的证据） |
| 树沙箱对主仓 `.git` 有 rw（commondir 必须可写） | 树里的命令能 `git commit` 到主线分支 | `git commit` / `branch -D` 在树里执行 | OS 层拦不住（commondir 共享），靠 skill「不写主线」+ 事后 review；**接受** |
| macOS 两臂构造分叉 | `for_workspace` 在 macOS 走 `build_config` 另一套，Linux 测不到 | 在 macOS 上跑 | 两平台 `build_config` 都是 `(policy, ws) → config` 的纯函数（`launch.rs:680` / `:712`），单测按 `cfg` 各自覆盖 |
| 完整门超 `bash_bg` 的 3600s 上限 | 变异源码停在磁盘上，主线脏 | 机器慢于当前基准（实测 29.3 分钟，余量约 1840s） | 若超限就拆两段（`--tests-only` + `mutation.py` 按组，每组 ≤ 20 分钟），或把 `BgLimits::max_timeout` 调到 7200（改动只在 `apps/ys-agent/src/main.rs:3955` 一处） |
| 非交互模式下没有 `bash_bg` | 完整门跑不了 | `-p` / `--json` 跑 `/merge-pr` | `merge-pr` 第 5 步先查工具表，没有就停并报告（不 push）；**不是缺陷**：合入本来就需人在场 |
| 模型跳过 `/merge-pr` 自己合入（模型侧 `bash` 仍能跑 `git merge`） | 未经确认就改主线 / 推远端 | 模型在 `/review-pr` 某一回合里自行 `git merge --squash` + `commit` + `push` | 「合入步骤模型看不到」≠「模型做不到」：`bash` 仍是通用 shell。守住它的是 **skill 正文里没有合入步骤** + 树是主仓外的写根（合入要在主仓跑，写根是主仓的那条 `bash` 不带 `worktree` 入参）—— **把手，不是护栏**；事后 `git reflog` / 远端 reflog 可追 |
| 沙箱内的构建失败与测试失败难分 | 模型误报「测试挂了」 | 新树未预热 `target`、新依赖要写 `~/.cargo` | 先看是否有「沙箱拒绝」注记；有则当环境问题报告，不当测试失败 |
| skill 里写的命令与脚本口径漂移 | `verify.sh` 改了 `--tests-only` 含义，skill 没跟上 | 脚本改名 / 改旗标 | skill 只写入口命令，判定全看退出码；`CONTRIBUTING.md` 里留一句对账说明 |

**动手前必须先验证**：`bash_bg` 在**主仓**跑 `verify.sh` 时，沙箱写根是主仓（不是树）—— 变异脚本靠进程内快照还原，
当前目录必须就是主仓。这条要在实现时用一个「不 push 的空跑」验证。

## 7. 测试矩阵

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（`ys-tool`） | trait 的 object safety 与默认实现 | — |
| 单元（`tools-basic`） | `for_workspace` 的写根切换（Linux / macOS 各一条） | M2 |
| 单元（`tools-basic`） | 带 `worktree` 入参的 `bash` 不改会话工作区 | M1 |
| 集成（`apps/ys-agent`） | `HostWorktrees::resolve` 五条路径：新树 / 复用 / 分支不对 / 落点被占 / **删树留分支后重建** | M3 M4 M5 M6b |
| 集成（`apps/ys-agent`） | 建树失败后 worktrees 根下无残留 | M6 |
| 集成（`apps/ys-agent`） | squash 署名三形态（原作者≠维护者 / =维护者 / 无正文）—— 按 skill 命令序列重放，非变异靶 | — |
| 集成（`tools-basic`） | 分支不对 / 建树失败 ⇒ `is_error`；名字非法 ⇒ `InvalidInput` | M7 |
| 回归（`tools-basic`） | 不带 `worktree` 的 `bash` 既有用例全绿 | M8 |
| 回归（`apps/ys-agent`） | `-p` 模式下工具表无 `bash_bg` ⇒「完整门跑不了」分支可达 | — |
| 集成（`apps/ys-agent`） | `review-pr` 的 `command=` 行不含 `git merge` / `git push` / `git commit` | M9 |
| 集成（`apps/ys-agent`） | `merge-pr` 的 `model_visible=false`、不在 `catalogue.lines`、但 `expand_invocation("/merge-pr 42")` 能展开 | M10 |
| 集成（`apps/ys-agent`） | `/merge-pr` 在树 head 变了 / 树脏 / 主线不干净时停下、主线未动 | M10b |

## 8. 决策与否决理由

### D1 接缝在 `ys-tool`：一个只有 1 个方法的同步 trait

`BashTool` 在 `adapters/tools-basic`，而 `validate_name` / `path_for` / `worktrees_dir` 全在 `apps/ys-agent`
（`apps/ys-agent/src/worktree.rs:121` / `:129` / `:87`）—— 适配器不能反向依赖应用。所以只能把 trait 放在
中间的 `ys-tool`，由应用在装配期实现并注入，与 `ApprovalHandler`（`crates/ys-tool/src/approval.rs:14`）同形。

**否决「把解析函数下沉到 `ys-config`」**：`tools-basic` 不依赖 `ys-config`（它的 `Cargo.toml` 只有
`ys-core` / `ys-tool` / `ys-plugin` / `ys-protocol` / `ys-seabox`）。

**否决「把树名校验复制一份进 `adapters/tools-basic`」**：两处校验必然漂移；`worktree_cli.rs:387`
已经把「非法名零副作用」钉在应用侧。

**否决「往 `ys-core` 加 IO」**：`ys-core` 零 tokio、纯词汇层（AGENTS.md 硬性约束）。

`resolve` 是同步的：`worktree::create` 本身是同步的 `Command::output()`（`apps/ys-agent/src/worktree.rs:424`）。
**否决「先做 async trait，将来接远端」**：今天没有第二个实现方，`async_trait` 的代价是给
1 个方法套一层 `Box::pin`；要改的地方只有 trait 一处。

### D2 只给 `bash` 加树名入参，不改会话工作区

`ADR-0034` 选了「CLI 四动词 + 启动即绑定，无模型侧 worktree 工具」；`ADR-0097` 把 `/cd` 定成用户侧
斜杠命令。这次是**延伸**：不新增工具、不换工作区，只给既有 `bash` 加一个受限的树名入参 —— 因为它
必须能「临时在另一棵树里跑几条命令，然后回到主仓继续」。

**否决「新工具 `worktree_bash`」**：父表已 18 元（`apps/ys-agent/src/toolset.rs:856` 那个断言会红）；而调用形态与 `bash`
完全相同（只多一个参数），变一张新表就要动 `assembly.rs:536` 那条原位替换规则。

**否决「让模型用 `/cd` 切工作区」**：那是用户侧斜杠命令（`ADR-0097`），模型调不到；
而且切工作区会重置 agent / 沙箱写根 / 会话 meta，与「审完回主仓合入」这条路径冲突。

**否决「模型自己在命令里 `cd <树>`」**：`bash` 的沙箱写根仍是主仓，`cd` 到树里写不进去
（Linux 只含主仓 + `/tmp` + 实际 `$TMPDIR`，见 `launch.rs:680` 的 `build_config`）。

**否决「另造一套更严的白名单（如 `[A-Za-z0-9._-]`）」**：context 已定「按现有命名规则」；两套校验必然漂移。
但 `validate_name` 不够：树名以 `-` 开头时 `path_for` 算出的是**相对路径**，`git worktree add` 会把落点当选项
（实测：`git worktree add -b worktree--x -x` ⇒ `error: 未知开关 x`）。所以 `HostWorktrees::resolve` 在
`validate_name` 之后再拒一条：**不得以 `-` 开头**（走 `InvalidName` 同一条路，不新开变体）。

### D3 每次调用单造一份 `Exec`，写根只等于该树

会话的 `Exec` 写根是主仓（`assembly.rs:535` 的 `BashTool::new(workspace)` 用的是 `workspace`）。
带了树名就要换写根 —— `Exec` 的写根在构造期就烧进了沙箱 config（`ExecInner.sandbox`，`launch.rs:255`），
所以只能派生一份新的。

**否决「把 workspace 提到 `SpawnSpec`」**：`SpawnSpec` 已有 `cwd`（`launch.rs:50`），再提一个写根
等于给每个 spawn 调用点一个自选写根的入口；`grep` / `find` / `background` 三处也要各自判越界。

**否决「缓存每棵树的 `Exec`」**：Linux 侧沙箱构造便宜（`from_config` 只读两个文件，规则在 spawn 时才建）；
缓存要处理「树被删了 / 重建了」的失效 —— Landlock 按 inode 绑定，删后重建的目录不在规则里，表现成
「写不进去」（`linux/mod.rs:503` 的 `prepare_ruleset_fd` 在 spawn 时用当时的 inode 建规则）。
**macOS 侧另说**：`MacSandbox::new` 有 `canary_check`（fork `sandbox-exec` 做写探针），数十–数百 ms；
若实测成为瓶颈，`for_workspace` 内按 `(树路径, policy)` 缓存是被允许的局部优化（不影响对外接口）。

**否决「主仓 + 该树都能写」**：写权限放大正是这条通道要守的东西 —— 一条 `sh -c` 就能 `rm 主仓/…` 或提交到主线。
可观察后果：`for_workspace` 的 landlock 规则里出现主仓工作树，用例 M2 立刻红。

### D4 树存在但分支不对 ⇒ 硬失败

重跑同一个 PR 要能继续（`worktree::create` 的 `git worktree add -b worktree-<name>` 在分支已存在时会
`fatal: 一个名为 'worktree-pr-42' 的分支已经存在` —— **实测**），所以必须「先查再建」。

**否决「已存在就无脑复用」**：树可能是别人的（`ys-agent worktree create` 建的、用户手动建的、
上一次 PR 留下的），接管它就等于在别人正在改的目录里 `git reset --hard`。可观察后果：
`git -C <树> rev-parse HEAD` 被覆盖，用例 M4 红。

**否决「用 `worktree::create` 里的 prune 重试逻辑兜底」**：`create` 的 `is_stale_registration` 只在
「登记在、目录不在」时 prune 重试（`apps/ys-agent/src/worktree.rs:263`），处理不了分支冲突 —— `create_error_hint` 的文案
就是让用户换名（`apps/ys-agent/src/worktree.rs:278`）。

**否决「改 `worktree::create` 让它幂等」**：CLI 的 `worktree create` 语义是「建一棵新树，同名就报错」，
改它会影响 `ADR-0034` 的既有行为与 `worktree_cli.rs` 的既有用例。复用判断放在 `HostWorktrees`。

### D5 `~/.cargo` 不进 Linux 写根

context.md 已实测：PR 新增或升级依赖时，`cargo` 写 `~/.cargo/registry/cache` 被 Landlock 拒
（`Permission denied (os error 13)`）⇒ 快测与完整门都会卡在那里。

**否决「把 `~/.cargo` 加进 Linux 写根（与 macOS 对齐）」**：那是一个**持久化面** ——
`~/.cargo/config.toml` 能被改写，影响之后所有构建（包括用户自己的）。可观察后果：
沙箱里的 `sh -c 'echo ... >> ~/.cargo/config.toml'` 成功。**默认不加**，流程在这一步停下报告。

**否决「加 `CARGO_HOME=<树>/target/cargo-home`」**：新树第一次跑就变成全量下载，
且要联网 —— 而 `cargo` 的 sparse 源在这个仓里配的是 `aliyun`（`.cargo/config.toml`）。

### D6 完整门走 `bash_bg`，不靠 `timeout` 拉长

`bash` 的单次预算是 300s 减 5s 余量 = 295s（`adapters/tools-basic/src/bash.rs:22`，`crates/ys-loop/src/basic.rs:79`）；
模型传的 `timeout` 只能往下钳（`effective_deadline`，`adapters/tools-basic/src/bash.rs:36`），**传 1200 也拿不到 1200**。
而完整门实测：全量 `mutation.py` **28 分 37 秒**（114/114 全抓）+ 测试段 40s ⇒ 约 29.3 分钟。

**否决「把 `bash_timeout` 调大」**：那会同时放宽所有 `bash` 调用（写文件、跑测试），是一个全局改
而收益只有这一条流程。

**否决「只跑 `--tests-only` 当完整门」**：`scripts/verify.sh:8` 那句注释写明变异测试是拦下
「测试全绿但 bug 仍在」的唯一手段，`CONTRIBUTING.md` 也写完整门是发版前必须跑过一次的。
context.md 已定「完整门只跑这一次」。

**否决「按变异组分多次 `bash` 跑」**：每次调用都要重新起一个 `bash` 轮，轮数预算（`max_rounds`）
会吃掉；而且分组跑丢掉了 `verify.sh` 的汇总与退出码。只有真超 3600s 时才退回这条（见 §6）。

**否决「快测 / 完整门都放树里」**：变异脚本靠进程内快照还原、必须回到同一个干净工作区
（`scripts/mutation.py:2193` 的 `verify_restored` 与 `:2428` 的并发写预检）；而且审完合入后再跑一遍
就不再是「审的那一份」。快测在树里（审 PR 原样），完整门在主仓（合入后的那一份）。

### D7 审核与合入拆成两个 skill，合入那个带 `disable-model-invocation: true`

需求改成「合入要等用户发话」之后，有两条路：(a) 一个 skill 里三步合入，靠提示词写「停在这里等用户说可以」；
(b) 拆两个 skill，合入的那个模型看不到正文。选 (b)，因为 (a) 的「停下来」只是文字，模型完全可以自己接着跑，
可观察后果是主线被改而没有人发过话；而 (b) 是**机制**：`catalogue` 只把 `model_visible == true` 的条目排进
`lines`（`apps/ys-agent/src/skills.rs:250`），`merge-pr` 带 `disable-model-invocation: true` 就**不进**系统提示的
skill 目录段；用户敲 `/merge-pr` 时 `expand_invocation` 只查 `user_invocable`（`skills.rs:371`），照常展开。
合入的 7 步只出现在用户显式触发的那一条 user 消息里。

**否决「一个 skill + 提示词里写『停在这里等用户』」**：`END`/`stop` 这类词不是约束；实测一个回合里模型
可以连续跑完所有步（本仓既有 skill 都是全自动流程）。(a) 的唯一护栏是模型自觉。

**否决「加一条 `/approve` 把挂起的状态放行」**：那要新增一份跨回合的待批状态机，而 `/review-pr` 与
`/merge-pr` 两个 skill 已经能表达「审完一件、人发话再合」—— 后者无需任何新状态。

**否决「`merge-pr` 也用 `model_visible: true`，只把它作为 skill 列出」**：那样模型目录里出现一条
「合入这个 PR」，模型在 `/review-pr` 之后很可能顺着把 `/merge-pr` 也调了（`expand_invocation` 的触发就是
文本匹配）；模型看不到这条目录项，就不会主动想到它。

**不做护栏的部分**：模型侧 `bash` 仍能跑 `git merge` / `git push`（它就是个通用 shell）。所以 D7 是
「把手」不是「护栏」；真正的强制点在**人**（事件流里的每一次 `/merge-pr` 是用户输入）与事后
`git reflog`。要做成硬护栏得用 `ApprovalHandler` 卡 `bash` 的合入类命令 —— 见 §10 的派生项。

## 9. 明确不做

- 不做模型侧任意 worktree **创建 / 删除 / 切换**工具 —— 超出本次需求，派生见 §10。
- 不做「`/review-pr` 顺手合入、等用户口头说可以」—— 合入是另一条命令（D7）。
- 不做审批器里按命令拦 `git push` / `git merge` —— 那是另一件事（`docs/arch/dynamic-authorization/`），
  本次不加。
- 不做「按命令审批」或任意路径白名单 —— 安全强制点在 OS 层（AGENTS.md 硬性约束）。
- 不引入 GitHub 写操作 API，不建凭证体系 —— 复用 `git push` 与 env 里的既有凭证。
- 不动 `[paths].worktrees` 落点（保持在主仓外）—— context.md 范围外已定。
- 不覆盖 `docs/arch/worktree/`、`docs/arch/session-cwd-switch/` 既有文档。
- 不在 `bash_bg` 上加 `worktree` 入参 —— 完整门在主仓跑（变异脚本要在主仓还原），
  这条需求不碰后台命令；派生见 §10。
- 不自动清理 worktree（每审一个 PR 多一棵、单树记 5.6 GiB，但自动删错树比占盘贵）—— 报告里写清树的位置与 `worktree remove` 用法。
- 不把 `gh` 设为前置 —— 纯 `git` 的 `refs/pull/<N>/head` 够用（实测：本地裸仓造好该 ref 后
  `git fetch origin refs/pull/42/head` 能拿到，不需 `gh`）。

## 10. 若将来要动，接口在哪

- **`bash_bg` 也要 `worktree` 入参**：`for_workspace` 是公共方法，`BackgroundTasks::start_with_exec`
  已收 `&Exec`（`adapters/tools-basic/src/background.rs:467`），把解析 + `for_workspace` 那段提到一个共用助手即可。
- **`read` / `grep` 跨树读**：同一个 `WorktreeResolver` 再注入一次，把 `workspace` 换成树的路径
  （只读，不涉及 `Exec`）。
- **别的受管目录类别**：今天只有 worktree 一种，不预留 `kind` 参数（有第二种再把签名改成 `(kind, name)`）。
- **`~/.cargo` 的按需放开**：在 `[sandbox]` 段加一个键（默认关）只作用于树阶段的 `Exec`；
  模型不能通过入参触发。
- **把「合入要人类发话」做成硬护栏**：今天它靠两个 skill + `disable-model-invocation`（D7），模型侧
  `bash` 仍能自行 `git push`。要做成强制点，就在 `ys-tool::ApprovalHandler` 上按 `bash` 的 `command`
  拦 `git push` / `git merge`（`docs/arch/dynamic-authorization/` 已把「按命令审批」列为待设计）。

## 11. 相关文档

- [`context.md`](./context.md) — 上下文与约束（本文件的需求来源）
- [`../../adr/0100-pr-review-workflow-worktree-param.md`](../../adr/0100-pr-review-workflow-worktree-param.md) — 本次决策记录
- [`../../adr/0034-worktree-cli.md`](../../adr/0034-worktree-cli.md) — worktree CLI 与「无模型侧工具」的既有决策
- [`../../adr/0097-session-cwd-switch.md`](../../adr/0097-session-cwd-switch.md) — `/cd` 是用户侧斜杠命令的既有决策
- [`../worktree/design.md`](../worktree/design.md)、[`../session-cwd-switch/design.md`](../session-cwd-switch/design.md) — 既有上下文（不被本文覆盖）
