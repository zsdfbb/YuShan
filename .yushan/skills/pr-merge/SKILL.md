---
name: pr-merge
description: 把审核通过的 PR squash 合入主线、再审核、跑完整门并推送。
disable-model-invocation: true
---

# 合入一个审过的 PR（人类发话后才做）

输入：`<PR 号>`。这是不可逆动作（改主线 + 推远端），**只能由用户敲 `/pr-merge` 触发**。

**先用 `todo` 建清单再动手**：第一件事就调 `todo`，把下面第 0–7 步逐项建成清单（一项一句话）；
每次完成一步立刻调 `todo` 更新那一项（每次送完整清单，同一时刻只有一项 `in_progress`）；
停在第 5 步之类的中止点上时，把没做的项标 `cancelled`（不要留 `pending`），再写报告。
工具表里没挂 `todo` ⇒ 跳过这一步，照下面的步骤做。

## 0 准备（在主仓，不带 `worktree` 入参）

    0a  bash command="git status --porcelain"
        # 非空 ⇒ 停下报告「主仓有未提交改动，先处理掉再合入」，不要继续
        # （`.yushan/memory/` 已进 .gitignore，所以 `remember` 写的 MEMORY.md 不会出现在这里）
    0b  bash command="git rev-parse HEAD"        # 记为 pre_squash
    0c  bash command="git fetch origin"

- 树名 `pr-<N>`；主线分支名取法与 `pr-review` 的 `0b` 相同（`origin/HEAD` 可能不存在，兜底走
  「依次试 `master`/`main`」；**不要 grep `HEAD branch:`** —— 中文 locale 下那行是「HEAD 分支：」）。
- `0a` 不是可选的：`2c` / `2e` 失败时会 `git reset --hard <pre_squash>`，而那会**抹掉主线上已改未
  提交的文件**（实测）；`2e` 的 `git commit` 还会把工作区里别人的改动一并提交进去。

## 1 确认树在待合入状态

    1a  bash{worktree:"pr-<N>"} command="git rev-parse HEAD && git status --porcelain"
    1b  bash{worktree:"pr-<N>"} command="git log --reverse --format='%an <%ae>|%s' $(git merge-base origin/<主线> HEAD)..HEAD | head -1"
    1c  bash{worktree:"pr-<N>"} command="git log --reverse --format=%b $(git merge-base origin/<主线> HEAD)..HEAD | head -1"

- `1a` 的 head 与 `/pr-review` 报告里的不一致（PR 又动过）⇒ 停在 1 报告，先重跑 `/pr-review`。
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
