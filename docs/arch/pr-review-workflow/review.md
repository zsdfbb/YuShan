# PR 审核工作流 — 架构质量分析报告

> 对象：[`design.md`](./design.md)（592 行）+ [`context.md`](./context.md) + [`../../adr/0100-pr-review-workflow-worktree-param.md`](../../adr/0100-pr-review-workflow-worktree-param.md)
> 维度：全量（可行性 / 可维护性 / 可理解性 / 简洁性与反过度设计 / 性能与可靠性）
> 方法：读文档 → 逐条 `path:line` 核对 → **在本机起临时 git 仓重放 skill 里的每条命令**（重放脚本已删）
> 日期：2026-12-27 ｜ **本轮审查后的修复已回写 design.md / context.md / ADR-0100**（见每条的「已修」）

## 1. 结论

**整体：🟡 可实施，但 skill 正文（真正会被执行的那部分）有四处按现状会走不通或会误伤**。
骨架（`ys-tool` trait + 装配注入 + 单次 `Exec` + 两个 skill 的 `disable-model-invocation` 切分）
是对的、依赖方向干净、成本数字是实测的不是拍的。

| # | 发现 | 性质 | 状态 |
|---|---|---|---|
| **F1** | 删树后重跑同一个 PR 建不出树：`create` 用 `-b`，分支还在 ⇒ `fatal: 分支已存在` | 🔴 功能 | ✅ 已修（§3 建树新分支 + M6b） |
| **F2** | `origin/<主线>` 未 fetch 时陈旧；`origin/HEAD` 新 clone 里不存在 ⇒ 取主线直接失败 | 🔴 功能 | ✅ 已修（两个 skill 的 0 步） |
| **F3** | `git reset --hard <pre_squash>` 会抹掉主线上的未提交改动 | 🔴 数据丢失 | ✅ 已修（`pr-merge` 0a + M10b） |
| **F4** | `.yushan/` 入库后 `remember project` 写出的 `MEMORY.md` 让工作区永远脏 | 🟠 流程 | ✅ 已修（`.gitignore` 加一行） |

下面每条保留审查时的证据（「已修」写在条目里）。

## 2. 各维度判断

| 维度 | 判断 | 关键发现 |
|------|------|----------|
| 1.1 技术可实现性 | 🟢 | 每一处都指了既有落点（`ys-tool/src/approval.rs:14` 同形、`launch.rs:680` `build_config` 是纯函数）；`for_workspace` 只需把 `policy`/凭据存进 `ExecInner` |
| 1.2 依赖成熟度 | 🟢 | 零新依赖；用的是 `git` / 既有脚本 / 既有 sandbox |
| 2.1 模块边界 | 🟢 | `ys-tool` 不认识 git、`tools-basic` 不认识 `worktree.rs`、只有 `apps/ys-agent` 认识两边 |
| 2.2 接口稳定性 | 🟢 | `WorktreeResolver` 1 个方法、同步、无 IO；`bash` schema 只**加**可选字段（既有调用逐字节不变） |
| 2.3 错误传播 | 🟢（已修） | 三类错误的出口分得清（`InvalidInput` vs `is_error`）；F1 的重跑路径已补进 §3 建树分支 + §1.1 表；F2 的失败面写进两个 skill 的 0 步 |
| 2.4 并发安全 | 🟡 | 两个会话同时跑同一个 PR 名会撞同一棵树 —— **文档没写**（见风险 R3） |
| 2.5 资源管理 | 🟡 | 树**不会被清理**（`worktrees` 无 sweep，已核）；一棵树 `target/` 实测 5.6 GiB；文档只写「树累积，**接受**」但没给量 |
| 3.1 概念一致性 | 🟢 | 「受管 worktree 名 / 树 / 树名」一致；「合入由人发话」在两 skill 与 ADR 里同一说法 |
| 3.2 上手成本 | 🟢 | §1 有真实样例（schema / 回显 / 两份 SKILL.md 全文 / 一次会话走查）；新人读 §1 就懂 |
| **4. 简洁性 / 反过度设计** | 🟡 | 主体克制（不加审批、不加路径白名单、不缓存 `Exec`）；但**有一组冗余校验与一个不成立的「护栏」**（见 §6） |
| 5.1 性能模型 | 🟢 | 全部实测：快测 40.1s / 沙箱内 49.6s / 全量变异 28m37s / 完整门 ≈29.3 分钟 / `bash` 单次 295s / `bash_bg` 上限 3600s |
| 5.2 故障模式 | 🟡 | 完整门打断、push 被拒都有处置；**F2 的「陈旧 merge-base」会静默出错**（不报错、只是 diff 范围不对） |
| 5.3 可观测性 | 🟢 | 每步都有回显 note / 报告段落；树状态用 `rev-parse HEAD` + `status --porcelain` 落到报告 |

## 3. 发现详述（按优先级）

### F1 · 重跑同一个 PR 建不出树 🔴 — **已修**

设计 §1.1 的建树流程里有一条：树不存在 ⇒ `worktree::create(repo, Some(name))`，而后者是
`git worktree add -b worktree-<name>`。`-b` 要求分支**不存在**。于是：

```
worktree::remove        产出的分支仍在（留分支是它的明写语义）
  ⇒ 树没了、分支还在
  ⇒ 下一次 /pr-review 42 走 create ⇒ fatal: 一个名为 'worktree-pr-42' 的分支已经存在
```

**本机重放**（`git worktree remove` 后 `git worktree add -b worktree-pr-42`）两次都报
`fatal: 一个名为 'worktree-pr-42' 的分支已经存在`；`git worktree prune` 也救不了 —— 存在的是**分支**不是登记。

而 `create_error_hint` 给的下一句话是「请换一个名字」——与「同一个 PR 重跑复用同名树」的需求正好相反。

**修法**（二选一，都小）：
- ①`HostWorktrees` 在「树不存在但分支已存在」时改用 `git worktree add <path> worktree-<name>`（不带 `-b`）；
- ②判定顺序改成「分支还在且有树登记 ⇒ 复用」，建树只在**两者都不存在**时发生。

推荐 ①：它不改变「存在即复用」的语义，只补 `-b` 那一种分支态。无论选哪个，**§1.1 失败表**要加一行
「树不存在但分支已存在 ⇒ 复用该分支新建树」，并配一条变异靶（把 `-b` 改回去 ⇒ 用例红）。

### F2 · `origin/<主线>` 陈旧 / `origin/HEAD` 未设 🔴 — **已修**

skill 里 4 处用了 `$(git merge-base origin/<主线> HEAD)`（`2a` / `2b` / `3a` / `pr-merge` 的 `1b` `1c`），
而 skill 里**从没 fetcsh 过主线** —— 只 fetch 了 `refs/pull/<N>/head`。树共享主仓的 `.git`，
所以 `origin/<主线>` 是主仓上次 fetch 时的值。

**本机重放**：远端 main 前进一条 commit 后，树里 `origin/main` 仍是老值，且
`git fetch origin refs/pull/42/head` **不会**更新它。后果是静默的：`git diff $(git merge-base origin/main HEAD) HEAD`
会多算进那些「主线已经有、PR 也有」的差异，审核范围失真且不报错。

另外两处更硬：
- `git symbolic-ref --short refs/remotes/origin/HEAD | sed 's|^origin/||'` —— **`origin/HEAD` 不总是存在**。
  本机本仓有（`origin/master`），但同一台机器上新建的 clone（未 `git remote set-head origin -a`）
  两种形态都报 `fatal: ref refs/remotes/origin/HEAD is not a symbolic ref`（已实测）。这条命令在
  `pr-review` 的「0 准备」里，**一失败整条流程就停**。
- `sed 's|^origin/||'` 在命令失败时输出空串 ⇒ `<主线>` 变空 ⇒ 后续 `origin/` 之类的 arg 变成畸形。

**修法**：`0 准备` 改成「先 `git fetch origin`（既有主线也有 PR ref），再取主线」：
```sh
git fetch origin && git symbolic-ref --short refs/remotes/origin/HEAD | sed 's|^origin/||'
# 失败 ⇒ 先依次试 master / main；再不行读 `git remote show origin` 的 HEAD 行
#        （注意 locale：中文是「HEAD 分支：」）
```
并把「关系主线 ref 的新鲜度」写成一条：每段流程开头先 `git fetch origin`。

### F3 · `git reset --hard <pre_squash>` 会吞掉用户未提交改动 🔴 — **已修**

`pr-merge` `2c` 的失败处置是 `git reset --hard <pre_squash>`。本机重放：主线有一个已改未 add 的文件
和一个未跟踪文件时，`reset --hard` 把已改的丢弃、未跟踪的保留。用户在主线上的未提交改动就没了，
且没有任何一步先检查过它。

**修法**：`pr-merge` 「0 准备」先加一步 `bash command="git status --porcelain"`，非空 ⇒ **停在 0 报告**
（不 reset、不合入）；`2c` / `2e` 的 reset 只作为「它本来就必须是干净的」之后的补救。顺带：
`2e` 的 commit 会把**工作区里已有的别的改动**也一起提交（`git commit` 不挑文件）—— 因为有了 0 那步的
干净检查，这条自然被堵住。

### F4 · `.yushan/` 入库后，`remember project` 会让工作区变脏 🟠 — **已修**

设计把两个 skill 放进仓库的 `.yushan/skills/`（随提交入库）—— 这是对的（树从 `HEAD` 建，不入库就进不了树）。
但同一棵 `.yushan/` 下还有 `memory/MEMORY.md`（`remember` 的 `project` 落点，`apps/ys-agent/src/config.rs:792`）。

- 今天 `.yushan/` 不入库、也不被 `.gitignore` 忽略；`.yushan/memory/` 标注过「不加 `.gitignore`」（ADR-0099）。
- 一旦 `.yushan/skills/**` 被提交，`.yushan/` 成了已跟踪目录，**`remember project` 写出的 `MEMORY.md`
  就是一个未跟踪文件** ⇒ `pr-merge` 第 5 步的 `git status --porcelain` 必须为空就永远满足不了。

**修法**（择一）：`.gitignore` 加 `.yushan/memory/`（与 ADR-0099 那句相反，要补一句改口理由），
或 `pr-merge` 的干净判据改成「派生自有跟踪文件」（`git status --porcelain --untracked-files=no`）。
推荐前者，因为它对「树脏」的判据也更干净。

## 4. 风险排序

| # | 风险 | 影响 | 可能性 | 优先级 | 建议 |
|---|---|---|---|---|---|
| F3 | `reset --hard` 吞主线未提交改动 | 高（数据丢失） | 中（主线常有人在改） | **P0** | `pr-merge` 第 0 步先检查 `status --porcelain` |
| F1 | 重跑同一 PR 建不出树 | 中（流程卡住） | 高（反差后重跑是常态） | **P0** | 「分支已存在 ⇒ 复用该分支建树」 |
| F2 | `origin/<主线>` 陈旧 / `origin/HEAD` 未设 | 中（审核范围静默错 / 流程起不来） | 高（新 clone 必踩） | **P0** | `0 准备` 先 `git fetch origin` + 主线名兜底 |
| R3 | 两个会话同时跑同一个 PR 名 | 中（撞同一棵树，互相 `reset --hard`） | 低 | P1 | 文档写明「同树名即互斥，不并发跑同一 PR」；或加一把 per-tree 锁 |
| F4 | `.yushan/memory/` 弄脏工作区 | 中（`pr-merge` 永远过不完） | 中 | P1 | `.gitignore` 加 `.yushan/memory/` |
| R5 | 模型跳过 `/pr-merge` 自己 `git push` | 高（未经确认就合入） | 低（权威的正文里没有这步） | P1 | 文档已如实写明「把手不是护栏」；要硬拦得走 `ApprovalHandler` |
| R6 | 树与 `target/` 累积（实测单树 5.6 GiB） | 低 | 中（每审一个 PR 多一棵） | P2 | 文档里补「谁删树」：现在只有 `ys-agent worktree remove` 手敲 |
| R7 | 两平台 `build_config` 分叉，macOS 测不到 | 低 | 低 | P2 | 已注明各自 `cfg` 覆盖 |

## 5. 改进建议

### 易修复（低风险快速改）

1. 在 `pr-review` 与 `pr-merge` 的「0 准备」里都加 **`git fetch origin`**、以及主线名的**兜底解析**（F2）。
2. `pr-merge` 第 0 步加 `git status --porcelain` 干净检查，非空就停（F3）。
3. §1.1 失败回显表补一行「树不存在但分支已存在」，§4 不变量加对应的变异靶（F1）。
4. `.gitignore` 加 `.yushan/memory/`（F4）。
5. 把下文的**可删除/可简化项**处理掉。

### 需讨论（要你决定）

- **F1 用哪种修法**：①`-b` 降级为无 `-b` 建树，还是 ②先查分支再决定。我倾向 ①（语义最小改）。
- **R3 要不要一把 per-tree 锁**：不加就只能在文档里写「别并发跑同一个 PR」。今天没有多个会话并跑同一 PR 的证据 ⇒ 我倾向先只写文档。
- **F4 用 `.gitignore` 还是改脏判据**：前者改口 ADR-0099 那句，后者让 `pr-merge` 的干净判据变复杂。

### 架构级（影响面大）

- **把「合入要人类发话」从把手做成护栏**（R5）：在 `ys-tool::ApprovalHandler` 上按 `bash` 的 `command`
  拦 `git push` / `git merge`。那是 `docs/arch/dynamic-authorization/` 的地盘，本次不做。

## 6. 可删除 / 可简化项（按收益排序）

| 机制 | 删除依据 | 删除风险 | 建议 | 状态 |
|---|---|---|---|---|
| §1.1 里「树名落在 worktrees 根之外 ⇒ canonical 包含性复核」 | `path_for` 用 `worktrees_dir()` + `repo_components()` 拼路径，输入已经过 `validate_name`（拒 `/` `\` `.` `..`）—— **这条路不可能被走到**（`apps/ys-agent/src/worktree.rs:121` / `:129`） | 低 | **删**；配套的 M3 用例一并去掉 | ✅ 已删（§1.1 改写成「不做越界校验」+ 理由） |
| §4 M8 与既有用例重复 | 「不带 `worktree` 的 `bash` 逐字节不变」由 `bash.rs` 既有的 60 个测试函数 / 3044 行守着 —— 再加一条不会更严 | 低 | **删掉这一条**（说明「回归门是既有用例」即可） | ✅ 已删（改成一句说明） |
| §9 里「不做 GitHub issue-driver」 | 与本方案无关（是既有另一份设计） | 无 | **删** | ✅ 已删 |
| §10 那段扩展点 | 今天只有一种类别，文档自己已写「加参数等于给一个不存在的需求留缝」 | 低 | 收成一句 | ✅ 已收成一句 |
| §4 的 M7（错误出口按模型能否改参数修好来分） | 只有一半是新的（`InvalidInput`/`is_error` 的分法 `bash.rs` 今天就在用），是 §1.1 表的复述 | 低 | **合并进 §1.1 表** | ⏸ 保留（M7 同时给「名字非法 vs 分支不对」定了可测判据；表里写判据、§4 留一条用例，两处不矛盾） |
| ADR 里「方案 C/D」两行 | `C`/`D` 在 §8 的 D2 已逐条否决 | 低 | 保留（ADR 的对比表本就该全），**不动** | ⏸ 不动 |

> 其余机制（`WorktreeResolver` trait、`for_workspace`、两个 skill、`bash_bg` 跑完整门、`disable-model-invocation`）
> **不是**过度设计：每一个都能指出「删了哪条需求/哪个故障会失败」。

## 7. 自查（本报告的证据边界）

- F1/F2/F3/F4 全部**在本机用临时 git 仓重放**过（不是推断）：重放脚本用后已删，结论里的报错文本是原样贴的。
- 「`target/` 5.6 GiB」「快测 49.6s」「全量变异 28m37s」是上一轮实测值，本轮未重测（复用）。
- 未验证：macOS 臂（`build_config` 另一套）；`-p` / `--json` 模式下的完整门路径（文档已标「跑不了，停在第 5 步」）。
