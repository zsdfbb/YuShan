---
name: pr-merge
description: 把审核通过的两条 PR commit rebase 合入主线、跑完整门、推送，成功后关闭 GitHub PR。
disable-model-invocation: true
---

# 合入一个审过的 PR（人类发话后才做）

输入：`<PR 号>`。不可逆：改主线、推远端、关 PR。**只能由用户敲 `/pr-merge` 触发**。

## 结果

主线在 `origin/<主线>` 之上多出树里的那两条 commit（第一条贡献者、第二条我），作者原样保留；
主仓工作区干净；完整门跑过一次并全绿；已推送；GitHub 上的 PR `<N>` 置为 CLOSED，源分支保留。
报告给出 commit 号、两条各自的 `Author:`、审核结论、完整门的实测数字、推送与关闭结果。

## 完成判据

- `pr_flow.py check --pr <N>` 退 0：两条线性 commit、第一条作者非我、第二条作者是我、树干净。
- 合入后 `origin/<主线>..HEAD` 仍是两条，作者与合入前一致；主仓 `git status --porcelain` 为空。
- `./scripts/verify.sh` 在推送前跑过一次并返回 0。
- 报告已写出。

## 约束

- 树的状态与主线名用 `.yushan/skills/pr-review/scripts/pr_flow.py check --pr <N>`（在树里跑）：
  退 0 才算待合入，输出里带主线名与我的邮箱。
- 树头要与 `/pr-review` 报告里的一致；PR 又动过 ⇒ 停下，先重跑 `/pr-review`。
- 合入只做 rebase 快进：保留那两条 commit 与各自作者，不改写作者、不加 `Co-authored-by`、不 squash。
- 合入后先在主仓改代码，再另起一条 fix commit；不改写已合入的两条。
- 完整门是 `./scripts/verify.sh`，全程只跑一次，需要 `bash_bg`（只在交互会话挂载；
  没有它 ⇒ 停下报告，不 push、不关 PR）。
- 推送成功后关闭 GitHub 上的 PR `<N>`：只关闭，不删源分支。
- 树里的动作经 `bash` 的 `worktree` 入参；主线上的动作在主仓跑，不带该入参。

## 停下报告，不要自己拿主意

- 主仓不干净、树不是待合入状态、树头与审过的不同。
- 非快进、rebase 冲突或主线分叉：报告原文，由人决定怎么收尾；不要 `--force`、不要 `--no-verify`。
- 完整门失败或被 harness 杀掉：不 push、不关 PR，把失败原文写进报告。
- 推送被拒（非快进 / 钩子拦下）：不 `--force`、不 `amend`、不关 PR。
- `gh pr close` 失败：主仓已推送成功，报告原文与所需权限，不要伪造成功。
- 沙箱拒绝（结果里出现「沙箱拒绝」或「本次写根」）：写清哪条命令被拒、原文、要放开什么；
  不要关沙箱、不换路径绕。
- 缺 `gh`：请用户在自己的终端（沙箱外）跑
  `python3 .yushan/skills/pr-review/scripts/setup_env.py`（用 cli.github.com 官方源装 gh，
  并提示 `gh auth login`）。

## 按需读取

- `code-review` skill：对合入主线的那两条再审一次时。
- `pr_flow.py --help`：子命令与用法；退出码表在脚本模块头。
