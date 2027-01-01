---
name: pr-review
description: 用 code-review 审 GitHub PR 的代码 diff 并按发现修复，把提交按作者重排成两条线性 commit、跑快测，停在待合入状态并报告。用户给出 PR 号要求审核时使用。
---

# 审核一个 PR（不合入）

输入：`<PR 号> [参考分支] [需求补充]`。

## 结果

树 `pr-<N>` 里严格两条线性 commit：第一条是原作者的全部提交（多数 PR 的作者就是我），
第二条是我的全部提交加审核与快测的修复（作者是我的邮箱）。blocking 已修，主线与远端一个字没动。最后给出报告：结论、
blocking 的位置、两条 commit 的作者核对、下一步。合入由用户敲 `/pr-merge <N>`，本技能不做。

## 完成判据

- `pr_flow.py check` 退 0。
- 快测（`./scripts/verify.sh --tests-only`）在树里全绿。
- 报告已写出。

## 约束

- 确定性步骤交给 `.yushan/skills/pr-review/scripts/pr_flow.py`（`--help` 看子命令）。
  它非 0 退出就是判定，照它打印的原因停下报告，不绕过、不重试。
- 树里的动作一律经 `bash` 的 `worktree` 入参；不要 `cd` 进树，不要 `/cd` 改会话工作区。
- 需求原文取：用户在 `/pr-review` 后给的补充 > 非我首条提交的首行与正文第一段 > 都没有
  （只跑标准轴，报告开头写「未做规格核对」）。有参考分支时对照它，其已验证的修复不重复报
  blocking。
- 第一条提交后保持稳定，不改写它的作者与内容；所有修复并入第二条。
- 树里不要增大 `AGENTS.md`：它与 `origin/<主线>` 一致，否则会超出上下文预算让 `app_loop`
  用例失败。

## 停下报告，不要自己拿主意

- 脚本非 0 退出；重排冲突时脚本已退回基线并列出冲突文件，按主线防线取舍要人来看。
- 快测同一处修两次还不过。
- 沙箱拒绝（结果里出现「沙箱拒绝」或「本次写根」）：写清哪条命令被拒、原文、要放开什么。
  不要关沙箱、不要换路径绕。
- 缺 gh：请用户在自己的终端（沙箱外）跑
  `python3 .yushan/skills/pr-review/scripts/setup_env.py`（用 cli.github.com 官方源装 gh，
  并提示 `gh auth login`）。

## 按需读取

- `code-review` skill：审 diff 与需求原文时。
- `pr_flow.py --help`：子命令与用法；退出码表在脚本模块头。
