---
name: pr-review
description: 把 GitHub PR 搬进受管 worktree 审核与快测，停在待合入状态并报告。Use when 用户给出 PR 号要求审核。
---

# 审核一个 PR（不合入）

输入：`<PR 号> [需求补充]`。树名固定为 `pr-<号>`。**所有树里的动作都经 `bash` 的 `worktree` 入参，不要自己 `cd` 进树，也不要 `/cd` 改会话工作区。**
理由是会话工作区一旦挪进树，后面的主仓步骤就全错位了。**本 skill 不合入、不推送、不改主线** ——
用户看过报告后自己敲 `/pr-merge <N>` 才会合。

**先用 `todo` 建清单再动手**：第一件事就调 `todo`，把下面第 0–6 步逐项建成清单（一项一句话，每步对应一项）；
每次完成一步立刻调 `todo` 更新那一项（每次送完整清单，同一时刻只有一项 `in_progress`）；
按检查停在某一步时，把没做的项标 `cancelled`（不要留 `pending`），然后写报告。
留 `pending` 会被自动追问继续推进，所以标 `cancelled` 是收尾的唯一手段。

## 权限前提

沙箱的写根在启动期定死、运行期不可变。写根含会话工作区（树落在仓库内，所以树和它的 gitdir 都在写根内）。
下列动作可能被内核拒绝：读仓库外的凭据目录、写 `~/.ssh/known_hosts`、下载新依赖（`~/.cargo` 不在 Linux 写根内）、
写 `~/.gitconfig`。

**被拒（结果里出现「沙箱拒绝」或「本次写根」）⇒ 停在当前步报告**：写清哪条命令被拒、拒绝原文，
以及要放开什么。**不要自己关沙箱、不要换路径绕、不要反复重试同一条命令。** 放宽权限要人来定。

## 0 准备

- 树名 `pr-<N>`；树里的每一步都带 `worktree` 入参。写根是会话启动时的仓库根，
  `worktree` 入参只改本次调用的 cwd，**不改写根**，也不改会话工作区。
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

## 2 需求原文（压成一条 commit 前取）

    2a  bash{worktree:"pr-<N>"} command="git log --reverse --format='%an <%ae>|%s' $(git merge-base origin/<主线> HEAD)..HEAD | head -3"
    2b  bash{worktree:"pr-<N>"} command="git log --reverse --format=%B $(git merge-base origin/<主线> HEAD)..HEAD | head -20"

**必须在下步压成一条 commit 之前跑**：压完只剩一条 commit，原作者与逐条提交的信息就取不到了。
优先级：**用户在 `/pr-review` 后给的补充** > `2b` 里首段的**第一条 commit**（`CONTRIBUTING.md` 写：关键信息写在第一条 commit 的首行与正文第一段）> 都没有。
两处都没有 ⇒ 只跑标准轴，并在报告开头写明「未做规格核对」。

## 3 压成一条 commit（第一条）

把 `2a` / `2b` 取到的原作者、首行与正文写进压好的那一条，再压：

    3a  bash{worktree:"pr-<N>"} command="git reset --soft $(git merge-base origin/<主线> HEAD)"
    3b  bash{worktree:"pr-<N>"} command="git commit --author=\"<原作者>\" -m \"<首行>\" -m \"<正文>\""

- 原作者与 `git config user.name` 相同就不写 `Co-authored-by`。
- 压完树里只有这一条 commit，下面的审核与快测都基于它。
- 只动树，主线不受影响。

## 4 审核与修复

    4a  bash{worktree:"pr-<N>"} command="git diff $(git merge-base origin/<主线> HEAD) HEAD"

用 `code-review` skill 审 `4a` 的输出 + 需求原文。`should-fix` 记进报告末尾。

有 `blocking` ⇒ 在树里改文件，把改完的改动压成**第二条 commit**（作者是维护者）：

    4b  bash{worktree:"pr-<N>"} command="git add -A && git commit -m \"fix: <一句话>\" -m \"<为什么>\""

再回到 `4a` 重审。之后又发现问题，修复一律**并入这同一条**（`git commit --amend`），不要再开第三条。
不要改写 `3b` 那条（不 `reset --soft` 重压、不 `rebase`），两条各自稳定。

## 5 快测

    5a  bash{worktree:"pr-<N>"} command="./scripts/verify.sh --tests-only"

实测 49.6s，落在 295s 预算内，**不需要传 `timeout`**（传了也只会被外层预算钳到 295s）。
**必须带 `worktree` 入参**：不带就会在主仓跑，得出假绿。
失败 ⇒ 修，修完重跑；修复同样归入第二条 commit（已存在就 `--amend`，还没有就新建一条），
不得混进 `3b` 那条。

## 6 报告（到此为止，不合入）

- 结论：可合入 / 有 blocking 几条（每条带位置）/ 快测失败。
- 树的状态：`bash{worktree:"pr-<N>"} command="git rev-list --count $(git merge-base origin/<主线> HEAD)..HEAD && git status --porcelain"`（commit 条数与是否脏）。
- 下一步：可合入时写一句「确认后敲 `/pr-merge <N>`」；有问题时给出问题清单与修复建议。
- **不执行** `git merge` / `git push` / 任何对主线或远端的写操作。

约定：本 skill 结束时树里**一共两条 commit 封顶** —— `3b` 压好的一条（原作者），加上发现问题后的全部修复压成的一条（维护者）。
