---
name: pr-merge
description: 把审核通过的两条 PR commit rebase 合入主线、跑完整门、推送，成功后关闭 GitHub PR。
disable-model-invocation: true
---

# 合入一个审过的 PR（人类发话后才做）

输入：`<PR 号>`。这是不可逆动作（改主线 + 推远端 + 删远端 PR），**只能由用户敲 `/pr-merge` 触发**。

**先用 `todo` 建清单再动手**：第一件事就调 `todo`，把下面第 0–7 步逐项建成清单（一项一句话）；
每次完成一步立刻调 `todo` 更新那一项（每次送完整清单，同一时刻只有一项 `in_progress`）；
停在第 5 步之类的中止点上时，把没做的项标 `cancelled`（不要留 `pending`），再写报告。
留 `pending` 会被自动追问继续推进，所以标 `cancelled` 是收尾的唯一手段。

## 前置：检查 gh

两个 PR skill 的共用依赖是官方维护的 `gh`（GitHub CLI）。**动手前先检查，缺了就提醒用户执行环境脚本**：

    0-1  bash command="command -v gh && gh --version | head -1"

- 有输出 ⇒ 继续。
- 没有输出 ⇒ 把 todo 未做项标 `cancelled`，停下报告，请用户在**自己的终端**（沙箱外）执行：

      python3 .yushan/skills/pr-review/scripts/setup_env.py

  这是两个 PR skill 共用的环境脚本（pr-merge 也引用它）。脚本按平台用官方维护方式安装 gh
  （Debian/Ubuntu/Mint 加 cli.github.com 官方 apt 源，Fedora/RHEL/CentOS/openSUSE 加官方 rpm 源，
  macOS 用 Homebrew，Windows 用 winget / scoop / Chocolatey），并提示 `gh auth login`。
  装完认证后再重跑本 skill。**不要在 skill 内自行安装、关沙箱或换路径绕。**

## 权限前提

沙箱的写根在启动期定死、运行期不可变。主仓和受管树（落在仓库内）都在写根内，所以仓内的 `add` / `commit` /
`rebase` 不受阻。下列动作可能被内核拒绝：读仓库外的凭据目录、写 `~/.ssh/known_hosts`、
写 `~/.gitconfig`、下载新依赖（`~/.cargo` 不在 Linux 写根内）。

**被拒（结果里出现「沙箱拒绝」或「本次写根」）⇒ 停在当前步报告**：写清哪条命令被拒、拒绝原文，
以及要放开什么。**不要自己关沙箱、不要换路径绕、不要反复重试同一条命令，也不要 `--no-verify` 绕钩子。**
放宽权限要人来定。

## 0 准备（在主仓，不带 `worktree` 入参）

    0a  bash command="git status --porcelain"
        # 非空 ⇒ 停下报告「主仓有未提交改动，先处理掉再合入」，不要继续
        # （`.yushan/memory/` 已进 .gitignore，所以 `remember` 写的 MEMORY.md 不会出现在这里）
        # 受管树落在仓库内的 `.yushan/worktree/`，靠 `.git/info/exclude` 排除，也不会出现在这里
    0b  bash command="git config user.email"   # 记为 <我的邮箱>
    0c  bash command="git fetch origin"

- 树名 `pr-<N>`；主线分支名取法与 `pr-review` 的 `0b` 相同（`origin/HEAD` 可能不存在，兜底走
  「依次试 `master`/`main`」；**不要 grep `HEAD branch:`** —— 中文 locale 下那行是「HEAD 分支：」）。
- `0a` 不是可选的：失败时若需回退主线，工作区干净才不会抹掉已改未提交的文件。

## 1 确认树在待合入状态

    1a  bash{worktree:"pr-<N>"} command="git rev-parse HEAD && git status --porcelain"
    1b  bash{worktree:"pr-<N>"} command="git rev-list --count origin/<主线>..HEAD && git log --reverse --format='%h %P %an <%ae> | %s' origin/<主线>..HEAD"

- `1a` 的 head 与 `/pr-review` 报告里的不一致（PR 又动过）⇒ 停在 1 报告，先重跑 `/pr-review`。
- `status --porcelain` 非空（树脏）⇒ 停在 1 报告，不合入。
- `1b` 必须严格 2 条线性 commit：第一条作者邮箱 ≠ `<我的邮箱>`，第二条作者邮箱 = `<我的邮箱>`，
  且第二条的父提交是第一条。不符 ⇒ 停在 1 报告，先重跑 `/pr-review`。

## 2 rebase 合入主线（回主仓，不带 `worktree` 入参）

    2a  bash command="git merge-base --is-ancestor HEAD origin/<主线> && git fetch origin <主线> && git merge --ff-only origin/<主线>"
        # 非快进（本地主线有未推送的 commit）⇒ 停在 2 报告，不要 rebase 也不要 reset
    2b  bash command="git rebase worktree-pr-<N>"
        # 主仓与树内容一致时是快进，两条 commit 与各自作者、提交者原样保留；
        # 出现冲突或主线分叉 ⇒ 停在 2 报告（工作区可能留下 rebase 中间态，报告原文，
        # 由人决定 git rebase --abort；不要 --force、不要 --no-verify、不要改写作者）
    2c  bash command="git log --reverse --format='%h %an <%ae> | %s' origin/<主线>..HEAD && git status --porcelain"

- `2c` 必须仍为两条 commit 且作者与 `1b` 一致，工作区干净。
- **不执行 `merge --squash`、不改写作者、不加 `Co-authored-by`** —— 本流程保留 PR 重排后的两条线性 commit。

## 3 再审核主线

    3a  bash command="git log --reverse -p origin/<主线>..HEAD"

对 `3a` 的两条 commit 再跑一次 `code-review`。

## 4 fix commit（仅在 3 有 blocking 时）

    4a  在主仓改文件（`edit` / `write`）
    4b  bash command="git add -A && git commit -m \"fix: <一句话>\" -m \"<为什么>\""

**不改写已合入的两条 commit**（不 `amend`、不 `rebase`）；这条 fix commit 的作者是维护者。
回到第 3 步重审，直到无 blocking。

## 5 完整门（全程唯一一次）

先看工具表里有没有 `bash_bg`。**没有**（`-p` / `--json` 模式不挂）⇒ 停在这里报告：
「完整门需要在交互模式下跑（`bash_bg` 只在交互会话挂载）」—— **不 push、不删 PR**。

    5a  bash command="git status --porcelain"        # 必须为空
    5b  bash_bg command="./scripts/verify.sh" timeout=3600
    5c  等它跑完的通知（**不要 poll**），读完成正文里的最后 40 行

`5b` 非 0 ⇒ **不 push、不删 PR**，把失败原文写进报告。
被打断（通知里是「被 harness 杀」）⇒ `bash command="git checkout -- ."` 复原被注入的源码，再复查
`git status --porcelain` 为空，然后**不 push、不删 PR** 并报告。

（`5a` 不是多余一步：完整门会先跑变异测试的锚点自检与基线用例，工作区不干净就会直接失败。）

## 6 推送与关闭远端 PR（不可逆）

    6a  bash command="git push origin HEAD:<主线>"
    6b  bash command="git show --stat HEAD && git rev-parse HEAD"

仓里装了 pre-push 钩子，`6a` 会自动再跑一次 `./scripts/verify.sh --tests-only`（十几秒），属预期。
钩子失败会拦住 push ⇒ **停在 6 报告，不要 `--no-verify` 绕，也不要关闭 PR**。
`6a` 被拒（非快进 / 远端钩子）⇒ **不 `--force`、不 `amend`、不关闭 PR**，报告远端原文。

`6a` 成功后关闭 GitHub 上的 PR `<N>`（用前置已装好的 `gh`，只关闭、不删源分支）：

    6c  bash command="gh pr close <N>"
        # 只把 PR 置为 CLOSED，保留源分支；需 gh 已认证（gh auth status）。
    6d  bash command="gh pr view <N> --json number,state,title,url"
        # 确认 state 为 CLOSED。
    6e  若 6c 失败（未认证 / token 权限不足 / 沙箱拒写 ~/.ssh 或 ~/.config/gh）⇒
        停在 6 报告：主仓已推送成功，给出 6c 原文与需要的权限，不要绕权限或伪造成功。

## 7 报告

一行 commit 号 + 两条 commit 各自的 `Author:` + 审核结论（blocking 0 条 / 几条）+ 完整门实测数字
（用例数、变异注入数、耗时）+ 推送与 PR 关闭结果（或需人工处理的原文）。
