---
name: pr-review
description: 把 GitHub PR 搬进受管 worktree 审核与快测，停在待合入状态并报告。Use when 用户给出 PR 号要求审核。
---

# 审核一个 PR（不合入）

输入：`<PR 号> [需求补充]`。树名固定为 `pr-<号>`。**所有建树 / 换工作区的动作都经 `bash` 的 `worktree` 入参，
不要自己 `cd` 到工作树，不要改会话工作区。** **本 skill 不合入、不推送、不改主线** ——
用户看过报告后自己敲 `/pr-merge <N>` 才会合。

**先用 `todo` 建清单再动手**：第一件事就调 `todo`，把下面第 0–5 步逐项建成清单（一项一句话，每步对应一项）；
每次完成一步立刻调 `todo` 更新那一项（每次送完整清单，同一时刻只有一项 `in_progress`）；
按检查停在某一步时，把没做的项标 `cancelled`（不要留 `pending`），然后写报告。
工具表里没挂 `todo` ⇒ 跳过这一步，照下面的步骤做。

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

优先级：**用户在 `/pr-review` 后给的补充** > `2b` 里首段的**第一条 commit**（`CONTRIBUTING.md` 写：关键信息写在第一条 commit 的首行与正文第一段）> 都没有。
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
- 下一步：可合入时写一句「确认后敲 `/pr-merge <N>`」；有问题时给出问题清单与修复建议。
- **不执行** `git merge` / `git commit` / `git push` / 任何对主线或远端的写操作。
