---
name: pr-review
description: 把 GitHub PR 搬进受管 worktree，按邮箱重排成两条线性 commit 后审核与快测，停在待合入状态并报告。Use when 用户给出 PR 号要求审核。
---

# 审核一个 PR（不合入）

输入：`<PR 号> [参考分支] [需求补充]`。树名固定为 `pr-<号>`。**所有树里的动作都经 `bash` 的 `worktree` 入参，不要自己 `cd` 进树，也不要 `/cd` 改会话工作区。**
理由是会话工作区一旦挪进树，后面的主仓步骤就全错位了。**本 skill 不合入、不推送、不删远端 PR、不改主线** ——
用户看过报告后自己敲 `/pr-merge <N>` 才会合。

**先用 `todo` 建清单再动手**：第一件事就调 `todo`，把下面第 0–6 步逐项建成清单（一项一句话，每步对应一项）；
每次完成一步立刻调 `todo` 更新那一项（每次送完整清单，同一时刻只有一项 `in_progress`）；
按检查停在某一步时，把没做的项标 `cancelled`（不要留 `pending`），然后写报告。
留 `pending` 会被自动追问继续推进，所以标 `cancelled` 是收尾的唯一手段。

## 前置：检查 gh

两个 PR skill 的共用依赖是官方维护的 `gh`（GitHub CLI）。**动手前先检查，缺了就提醒用户执行环境脚本**：

    0-1  bash command="command -v gh && gh --version | head -1"

- 有输出 ⇒ 继续。
- 没有输出 ⇒ 把 todo 未做项标 `cancelled`，停下报告，请用户在**自己的终端**（沙箱外）执行：

      python3 .yushan/skills/pr-review/scripts/setup_env.py

  该脚本按平台用官方维护方式安装 gh（Debian/Ubuntu/Mint 加 cli.github.com 官方 apt 源，
  Fedora/RHEL/CentOS/openSUSE 加官方 rpm 源，macOS 用 Homebrew，Windows 用 winget / scoop / Chocolatey），
  并提示 `gh auth login`。装完认证后再重跑本 skill。
  **不要在 skill 内自行安装、关沙箱或换路径绕。**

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

- **我的邮箱**取 `git config user.email`（记为 `<我的邮箱>`）；**我的提交**就是作者邮箱等于它的提交，
  其余全部是非我的提交。邮箱未配置 ⇒ 停在 0 报告，不要猜作者。

    0c  bash command="git config user.email"

- 有参考分支时，`0a` 已把它带到 `origin/<参考分支>`；不存在 ⇒ 停在 0 报告。

## 1 取 PR（在树里）

    1a  bash{worktree:"pr-<N>"} command="git fetch origin refs/pull/<N>/head && git log -1 --format=%H"
    1b  bash{worktree:"pr-<N>"} command="git reset --hard FETCH_HEAD"

- `1a` 失败（`无法找到远程引用` / 无远端 / 没有 `origin`）⇒ 停在第 1 步报告。
- `1b` 只动树，主线不受影响。

## 2 需求原文与作者分组（重排前取）

    2a  bash{worktree:"pr-<N>"} command="git log --reverse --format='%an <%ae>|%s' $(git merge-base origin/<主线> HEAD)..HEAD"
    2b  bash{worktree:"pr-<N>"} command="git log --reverse --format=%B $(git merge-base origin/<主线> HEAD)..HEAD | head -40"

**必须在下步重排之前跑**：重排后逐条提交信息与作者分组就取不到了。
按 `<我的邮箱>` 把 `2a` 分成「非我的提交」与「我的提交」两组，分别记下各自首条的 `%an <%ae>`、首行与正文。
需求原文优先级：**用户在 `/pr-review` 后给的补充** > **首条非我提交的首行与正文第一段** > 都没有。
两处都没有 ⇒ 只跑标准轴，并在报告开头写明「未做规格核对」。

## 3 以主线为基线重排成两条线性 commit

以 `origin/<主线>` 为基线重放，不沿用 PR 的旧 merge-base：第一条只放**全部非我的提交**，
第二条放**全部我的提交**以及审核、快测发现的全部修复。冲突解法和修复都归入对应那条，
保留主线的 P1 权限不可变、lint、变异点与测试防线；不要从 PR 删除主线的防线。

    3a  bash{worktree:"pr-<N>"} command="git reset --hard origin/<主线> && git merge --no-commit --no-ff FETCH_HEAD"
        # 冲突按主线防线优先逐项解决，git add -A 暂存，再提交第一条
    3b  bash{worktree:"pr-<N>"} command="git commit --author=\"<非我首条原作者>\" -m \"<非我首行>\" -m \"<非我正文>\""
    3c  叠加我的提交与已验证修复（含参考分支上属于我的修复），并入第二条：
        bash{worktree:"pr-<N>"} command="git add -A && git commit --author=\"<我的姓名> <<我的邮箱>>\" -m \"<修复首行>\" -m \"<为什么>\""
    3d  bash{worktree:"pr-<N>"} command="git rev-list --count origin/<主线>..HEAD && git log --format='%h %an <%ae> | %s' origin/<主线>..HEAD"

- `3d` 必须严格为 2 条线性 commit（第一条非我作者，第二条我的邮箱）。
- 若第一条作者与 `git config user.name` + `<我的邮箱>` 完全相同，说明 PR 无非我提交 ⇒ 停在 3 报告。
- 只动树，主线不受影响。

## 4 审核与修复

    4a  bash{worktree:"pr-<N>"} command="git diff origin/<主线> HEAD"

用 `code-review` skill 审 `4a` 的输出 + 需求原文。有参考分支时，先对照 `origin/<参考分支>`：
参考分支上已验证的修复不再重复报为 blocking，直接合入第二条。
`should-fix` 记进报告末尾。

有 `blocking` ⇒ 在树里改文件，修复**并入第二条 commit**（`git commit --amend`，不改第一条），
再回到 `4a` 重审。第一条提交后保持稳定，不重压、不改写其作者与内容。

## 5 快测

    5a  bash_bg{worktree:"pr-<N>"} command="./scripts/verify.sh --tests-only"

**必须带 `worktree` 入参**：不带就会在主仓跑，得出假绿。用 `bash_bg` 启动，等完成通知，不要 poll。
失败 ⇒ 修，修完重跑；修复同样 `--amend` 并入第二条，不得混进第一条。
受管 worktree 的祖先目录可能还有一份 `AGENTS.md`：PR 树内不要增大 `AGENTS.md`，
保持与 `origin/<主线>` 一致，新增入口说明只写 `README.md` 和设计文档，避免合计超过 16 KiB 上下文预算
导致 `app_loop` 用例失败。

## 6 报告（到此为止，不合入）

- 结论：可合入 / 有 blocking 几条（每条带位置）/ 快测失败。
- 树的状态：`bash{worktree:"pr-<N>"} command="git rev-list --count origin/<主线>..HEAD && git status --porcelain"`（严格 2 条且工作区干净）。
- 两条 commit 的作者核对：`bash{worktree:"pr-<N>"} command="git log --reverse --format='%h %an <%ae> | %s' origin/<主线>..HEAD"`。
- 下一步：可合入时写一句「确认后敲 `/pr-merge <N>`」；有问题时给出问题清单与修复建议。
- **不执行** `git merge` / `git push` / 任何对主线或远端的写操作。

约定：本 skill 结束时树里**严格两条线性 commit** —— 第一条全部非我的提交（原作者），
第二条全部我的提交与后续修复（我的邮箱），两条各自稳定。
