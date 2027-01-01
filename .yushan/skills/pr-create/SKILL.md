---
name: pr-create
description: 把当前改动压成一条 commit、推分支并开 GitHub PR，PR 正文按 CONTRIBUTING 写清为什么/改了什么/怎么验的/文档同步。用户要把改动提成 PR 时使用。
---

# 提一个 PR

输入：`[标题]`。在当前分支上做，不改主线。

## 结果

当前分支推上远端，并开出一个 GitHub PR，指向 `origin/<主线>`。**分支上恰好一条 commit** ——
本地已有提交与未提交改动全部压进这一条，作者是我。PR 正文写清四段：为什么、改了什么
（简述清单）、怎么验的（命令 + 实测结果）、文档同步。

## 完成判据

- `pr_open.py squash` 退 0：分叉点之后恰好一条 commit，工作区干净。
- `pr_open.py open` 退 0：分支已推送，PR 已创建且正文四段齐全。
- 报告里给出 PR 号与链接。

## 约束

- 确定性步骤交给 `.yushan/skills/pr-create/scripts/pr_open.py`（`--help` 看子命令）。
  它非 0 退出就是判定：照它打印的原因停下报告，不绕过、不重试。
- commit message 按 `CONTRIBUTING.md`：`conventional commits` 前缀 + 中文一句话结论，正文写为什么
  与验证，决策类改动末行给 `ADR: <路径>`。
- PR 正文四段缺一不可，缺了 `open` 会退 30。
- **一律压成一条 commit**：贡献者的所有提交与改动合成这一条，作者用 git 配置的姓名与邮箱。
- 当前分支不能是主线：是主线就停下，先切一个新分支。
- 不合入、不 `--force`、不改写别人已推送的提交。

## 停下报告，不要自己拿主意

- 脚本非 0 退出（缺 gh / 邮箱未配 / 主线取不到 / 没有可提的改动 / 在主线分支上 /
  commit message 空 / 不是恰好一条 commit / PR 正文缺段 / push 或 `gh pr create` 失败）。
- 该分支已有开着的 PR：报告 PR 号，不重复开。
- 沙箱拒绝（结果里出现「沙箱拒绝」或「本次写根」）：写清哪条命令被拒、原文、要放开什么。
  不要关沙箱、不换路径绕。
- 缺 `gh`：请用户在自己的终端（沙箱外）跑
  `python3 .yushan/skills/pr-review/scripts/setup_env.py`（用 cli.github.com 官方源装 gh，
  并提示 `gh auth login`）。

## 按需读取

- `CONTRIBUTING.md`：commit message 与 PR 正文的格式要求。
- `pr_open.py --help`：子命令与用法；退出码表在脚本模块头。
