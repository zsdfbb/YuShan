---
name: daily-todo
description: 无人值守的一天一条龙：从 docs/TODO.md 挑一条，走完设计、实现、过门测试，自动开 PR。Use when 定时 loop 每日推进 TODO 条目，或提到每日待办、daily todo 时。
---

# 每日一条待办（全自动）

定时 loop 用非交互方式调用本 skill，全程不等用户回话。入口：

```sh
ys-agent worktree list | grep -q '^daily[[:space:]]' || ys-agent worktree create daily
ys-agent worktree attach daily -p --no-sandbox "/daily-todo"
```

术语：**树**指这棵受管 worktree。**账本**指 `tmp/skill-daily-todo/ledger.md`。**一块**指今天做完的那部分工作。

- 树名固定 `daily`，落点 `.yushan/worktree/daily`，分支 `worktree-daily`。这棵树长期复用，不要每天新建。一棵树的 `target` 约 5 GB，重建一次要从零编译十几分钟。
- `-p` 的 flag 区里必须给 `--no-sandbox`。`gh` 要读 `~/.config/gh`，沙箱里读不到。整次运行因此没有沙箱，写入与联网只限仓库内。
- 受管 worktree 复用时只认分支 `worktree-daily`，本地分支名不能改。每天把提交推到远端另一个分支名，见第 6 步。

**先用 `todo` 建清单。** 第一件事调 `todo`，把下面 1 到 7 步建成清单。完成一步就更新一次，每次送完整清单，同时只有一项 `in_progress`。中途停下时，把没做的项标 `cancelled`，不要留 `pending`，然后写报告。工具表里没有 `todo` 就跳过这一步。

## 硬约束

- 一次会话跑完一整条链，不分段，不用 `--resume`。跑不完就记 `blocked`，第二天从新基线重来。
- 自动建 PR。绝不合入，不推 master，不用 `--force`。合入要人发话，用 `/pr-merge`。
- 一天只跑一次。账本最后一行是今天，就写报告并退出。
- 树脏就停。不 `reset --hard`，不 `stash`。这两个动作会毁掉昨天的半成品。
- 缺设计不跳过。条目没有设计，就自己走完设计，见第 3 步。
- 账本里不要写 `|`。脚本按 `|` 切列。

## 1 确认入口，回到新基线

    1a  bash command="git rev-parse --show-toplevel && git branch --show-current && git status --porcelain"

- `show-toplevel` 不是 `.yushan/worktree/daily` 就停下写报告「入口错了」。会话不在树里时，文件工具会写主仓。
- `status --porcelain` 非空（树脏）就停下写报告，见第 7 步。
- 树里的分支名必是 `worktree-daily`，不是 `daily`。
- 树干净后，先把树拉回主线新基线。不拉的话，昨天那个 PR 的 commit 还在树里。

    1b  bash command="git fetch origin && git reset --hard origin/master && git log -1 --oneline"

`reset --hard` 只清已跟踪的文件。未跟踪的 `tmp/`（账本与报告）留着，已实测确认。

    1c  bash command="python3 .yushan/skills/daily-todo/scripts/todo-list.py"

- `1c` 末行 `今日状态` 是「今天已跑过」就停下写报告。

## 2 选条目

按下面顺序筛，取第一条留下的：

1. `gh pr list --state open` 里已有同分支或同标题的 PR，跳过。昨天开的 PR 还没合，master 上条目还在，会重复做。

       gh pr list --state open --limit 50 --json number,title,headRefName

2. 上次 `blocked` 且原因没消，跳过。看 `1c` 的「上次 blocked」。
3. 剩下的里优先挑本机可直接验证的。`1c` 的「可能不可本机验证」只影响排序，命中不代表不做。
4. 同一档里取 `docs/TODO.md` 更靠前的那条。
5. 一条都不剩就写报告「今天没有可做的条目」，列出原因，停。

**一天只做一块。** 一条待办常含多个分项，例如「沙箱缺口」有六项。取能一天做完、一个 PR 审得完的一块。条目自己列了分项，就取最靠前、能开工的那项。没列就自己切。切不动就停在第 2 步写报告，说清要谁定夺什么。做完的那部分从条目里删掉，其余留在条目里。不要写「已完成」。

## 3 设计（全自动，不问人）

用 `1c` 的「设计起点」决定从哪一步起手。三个设计 skill 依次是 `arch-explore`、`arch-design`、`arch-validate`。产物落在 `docs/arch/<需求名>/`。

| 设计起点 | 做什么 |
|---|---|
| `arch-explore` | 三步全套。新目录名用 `<slug>-<日期>`，例如 `process-overload-2026-12-30`。 |
| `arch-design` | 在条目引用的既有 `docs/arch/<x>/` 里续写。它已有 `context.md`，跳过 `arch-explore`。 |
| `arch-validate` | 已有 `design.md`，只补 `review.md`。 |
| `实现` | 设计已就绪，直接进第 4 步。 |

- 没人可问，所以 `arch-explore` 的「先问再写」不适用。把澄清问题写进 `context.md` 的 `## 未澄清问题`，标注「待用户确认」，然后继续走。
- `arch-design` 会自己派 subagent 并行出候选，照它的流程做。
- `arch-validate` 给红灯或「需讨论」项，不停，照常往下做。把它记进 PR 的「需人裁」段，见第 6 步。
- 方案与已有 ADR、`docs/principles.md` P1 或 `docs/design.md` 不变量冲突，同样不停，也不推翻它们。标「需人裁」。
- 设计稿是 `docs/arch/<需求名>/` 下的文件，随 PR 提交。

## 4 实现

按 `dev-workflow` 的 Phase 1 到 Phase 3 做。差别是放行由你自己判，因为无人值守。

- 自己跑完 Phase 1 的核实与测试合同。C.3 六条判据全绿就自动放行。不全绿就不停，把缺口记进报告与「需人裁」段，继续做。
- 需要独立复核时，按 `dev-workflow` 派 subagent，用 `subagent_async`。
- 按 `AGENTS.md` 的约定写。注释最多一行。非测试函数名不超过 32 字符。函数不超过 100 代码行，用 `python3 scripts/lint-fn-length.py` 查。新模块要补 `docs/design.md` §12 的测试矩阵条目。
- 改源码前先跑一次增量测试拿基线。改动前就红的用例不算你的账。多用 `bash_bg`，不要干等。

## 5 过门

    5a  bash command="./scripts/verify.sh --tests-only"

失败日志在 `$TMPDIR/yushan-par-test-keep.<pid>/*.log`。失败就修，修完重跑。同一处修 2 次还不过就判定卡住。卡住就回滚（`git checkout -- <改的文件>`），进第 7 步写 `blocked`。

只有全绿才进第 6 步。完整 `./scripts/verify.sh` 含变异测试，要跑数分钟，留给人跑。

## 6 收尾：改账、提交、推送、开 PR

- 改 `docs/TODO.md`。本次做完的部分从条目里删掉。整条做完就删整条。
- 写报告 `tmp/skill-daily-todo/runs/<日期>.md`，在树里，不进 PR。报告写六项：选了哪条、切了哪一块、设计与实现各产出了什么、验收命令与结果、commit 与 PR 号、还剩什么。
- 提交按 `CONTRIBUTING.md`。首行是 `conventional commits` 前缀加中文结论。正文写为什么与验证数字。决策类改动在末行给 `ADR: docs/adr/<文件>`。

      6a  bash command="git add -A && git status --porcelain"

把不该进的文件排除掉，`tmp/` 已在 gitignore 里。然后：

      6b  bash command="git commit -m '<前缀>: <首行>' -m '<为什么>\n\n验证：<命令与数字>'"
      6c  bash command="git push origin HEAD:refs/heads/daily/<日期>-<slug>"

本地分支名不能改，受管 worktree 只认 `worktree-daily`。所以 `6c` 把它推成远端另一个名字。

`6d` 建 PR，可加 `--draft`：

      gh pr create --head daily/<日期>-<slug> --base master \
        --title "<前缀>: <首行>" --body "<正文>"

- PR 正文按 `CONTRIBUTING.md` 写三段：为什么、怎么验的（命令与数字）、文档同步。
- 有红灯项，或方案挑战了已有 ADR，标题最前加 `[需人裁]`，正文第一段写清要裁什么。
- 账本追加一行，不写表头：

      <日期> | <条目标题> | pr-open 或 blocked 或 no-entry | <PR 号或失败原因> | <还剩什么>

## 7 报告（最后一条消息，短）

- 选了哪条，切了哪一块（一句）。
- 做了什么，或卡在哪，或有没有 `[需人裁]` 项。
- 验证结果（绿、红、未跑）、commit、PR 号。没有就说没有。
- `docs/TODO.md` 还剩几条，下次建议做哪条（一句）。
