# 如何贡献

> 单人主导开源项目（`v0.0.1`）。本文只写提 Issue / PR 的原则；其余规矩见 [`AGENTS.md`](AGENTS.md) 与 `docs/`。

## commit message

`conventional commits` 前缀 + 中文一句话结论；正文写**为什么**和**验证**，不写「改了什么」（`git diff` 已经说了）。

要点：

- 常见前缀：`feat` / `fix` / `docs` / `test` / `refactor` / `perf` / `chore`，scope 用模块名（`tui` / `subagent` / `skills` / `readme`…）
- 决策类改动**必须**在末行给出 `ADR: <路径>`；没有 ADR 就说明只是实现细节
- 验证段写实测数字（用例数、注入数、耗时），不写「测试通过」四个字

示例：

```
feat(tui): 输入框选区 + 复制落到系统剪贴板 + /keybind

复制「不好用」的根因不在选区逻辑，而在写出去的那一步只有 OSC 52：
VS Code 集成终端的 xterm.js 不实现它，而那正是主要使用场景。

- 剪贴板写入改为双发：本机工具 + OSC 52（保留给 SSH / 容器 / tmux）。

验证：ys-tui-coding 497 passed；17 处变异注入全部被抓到；fmt/clippy 干净。

ADR: docs/adr/0057-input-selection-and-system-clipboard.md
```

## 提 Issue

- **Bug**：附复现步骤、`--json` 输出或 debug 日志片段。
- **新功能**：先开 Issue 说清「它落在哪个桶」（归类见 `docs/extension-points.md`），比直接提 PR 更容易推进；想要设计先行直接跑 `arch-explore` 把 `context.md` 附上。

## 提 PR

小而聚焦，一个 PR 做一件事。描述里包含：

```text
- 为什么：对齐哪条 ADR / 解决什么问题（没有就说明是纯实现细节）
- 怎么验的：命令 + 实测结果（用例数 / 注入数）
- 文档同步：改了哪些 docs / ADR / AGENTS.md（写「无」也要写）
```

## PR 合入与署名

为了加快合入，维护者可能**直接取你的 PR 分支**合进主干，并可能**稍作调整**
（改 commit message、补一行文档、删去无关改动）。无论哪种方式，**你的作者信息都会保留**。
为了让这件事顺利、也为了让你的名字落在对的地方，请配合两点：

- **作者信息取自 git commit 的 `Author`**（name + email）。请先确认 `git config user.name` /
  `user.email` 是对的；用 GitHub 网页改文件或用 noreply 地址也可，但邮箱要能认得出你。
  PR 描述里可以再写一遍 `作者：名字 <email>`，以防 commit 里被别的工具改掉。
- **关键信息写在第一条 commit 的首行与正文第一段**。—— 合入时可能被 squash / rebase，
  最终 message 多数取自那里；后续 `fix typo` 类提交里的内容保不住。
  每个 commit 尽量自包含，别把一个 PR 堆成几十个小提交。

两个约定：

- 默认可能 **squash 成一条**；如果你的改动需要保留逐条提交历史，在 PR 描述里写明「保留提交历史」。
- 维护者代你调整的部分，会**另起一条 commit**，或在正文里写 `Co-authored-by:` ——
  两种方式都会把你的名字记在改动上，不会重写成维护者的。
- **一律 squash 成单 commit 合入**：原作者写在 `Author`，维护者写在 `Co-authored-by`。上面「保留提交历史」的例外对本流程不适用。
- **合入由人发话**：`/review-pr <N>` 只审到待合入（主线与远端一字不动），用户看过报告后敲 `/merge-pr <N>` 才合入与推送。

无需签 CLA / DCO；你的版权归你，合入后仍可在 `git log` 里追溯到。

## 提交前自查

本仓库没有 CI。合入前的门禁是本地命令，请自己跑完再提 PR：

```console
$ ./scripts/install.sh hooks          # 装 git 钩子（clone 后手动跑一次）
$ ./scripts/verify.sh --tests-only    # 钩子同款：只跑测试（约 10–12s）
$ ./scripts/verify.sh                 # 完整门：测试 + 变异脚本（发版 / 改关键逻辑前跑）
$ cargo clippy --all-targets && cargo fmt
```

钩子只跑测试不跑变异测试（后者太慢）；完整门 `./scripts/verify.sh` 仍是发版前必须跑过一次的。
跳过钩子：`git push --no-verify`。git 钩子与运行时 hook 系统（ADR-0014 / 0021）是两回事。

---

不确定某件事该不该做？直接开 Issue 问。**问错比做错便宜。**