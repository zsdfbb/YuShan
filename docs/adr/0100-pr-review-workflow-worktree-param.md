# 0100 — PR 审核工作流：给 `bash` 加受管 worktree 入参，合入拆成人类触发的独立 skill

## Status

accepted ｜ 设计：[`docs/arch/pr-review-workflow/design.md`](../arch/pr-review-workflow/design.md) ｜
上下文：[`context.md`](../arch/pr-review-workflow/context.md)

## 背景

在主仓起 `ys-agent`，要把 GitHub PR 走完「建受管 worktree → 拉 PR → 审核 → 快测 → squash 合入主线 →
再审核 → 完整门 → 推送」。**合入与推送不可逆，必须由人类发话**（需求变更加了这条）。
三条既有决策把路堵成了现在的形状：

- `ADR-0034`：工作区**只在进程启动时选定一次**，无模型侧 worktree 工具，`create|attach|list|remove`
  只是 CLI 四动词。
- `ADR-0097`：`/cd` 是**用户侧**斜杠命令，模型调不到；它整体重建 agent / 沙箱写根 / 会话 meta。
- 沙箱的写根在 `Exec` **构造期**就烧进 config（`launch.rs:255`），而会话的 `Exec` 写根是主仓。

所以「模型要在另一棵树里跑命令，然后回主仓合入」没有一个现成的位置可去。

## 方案对比

| 方案 | 描述 | 优点 | 代价 |
|---|---|---|---|
| A | 新工具 `worktree_bash` | 语义自明 | 父表从 18 元变 19 元（`toolset.rs:856` 的断言会红）；变一张新表要动 `assembly.rs:536` 那条原位替换规则 |
| **B** | **给 `bash` 加一个可选入参 `worktree`，值只给树名** | 不新增工具、不换工作区；写根切换是局部量 | `bash` 的 schema 多一个字段；需一个解析 trait |
| C | 让模型用 `/cd` 切工作区 | 复用现有斜杠命令 | `/cd` 是用户侧命令、还会整体重建 agent；审完要回主仓，来回切 |
| D | 模型自己在命令里 `cd <树>` | 零代码 | 沙箱写根仍是主仓，`cd` 到树里一个字节也写不进去（`build_config`，`launch.rs:680`） |

## 决策

选择 **方案 B**，并配三条约束：

1. **接缝是一个只有 1 个方法的同步 trait `WorktreeResolver`**（`crates/ys-tool/src/worktree.rs`），
   由 `apps/ys-agent` 在装配期实现并注入 `BashTool`。理由：`validate_name` / `path_for` / `worktrees_dir`
   都在 `apps/ys-agent/src/worktree.rs`，而 `BashTool` 在 `adapters/tools-basic` —— 适配器不能反向依赖应用。
   与 `ApprovalHandler`（`crates/ys-tool/src/approval.rs:14`）同形。**不**把校验复制一份到适配器
   （必漂移），**不**下沉到 `ys-config`（`tools-basic` 不依赖它），**不**往 `ys-core` 加 IO。
2. **每次带 `worktree` 的调用单造一份 `Exec`（`Exec::for_workspace`），写根只等于那棵树**。
   会话的 `Exec` 与本次调用的 `Exec` 互不影响。**不**把 workspace 提到 `SpawnSpec`（那等于给每个
   spawn 点一个自选写根的入口）。
3. **树不存在才建；已存在且分支 `== worktree-<name>` ⇒ 幂等复用；分支不对 / 落点被普通目录占着 ⇒ 硬失败**
   （不接管、不 force）。复用判断放在应用的 `HostWorktrees` 实现里，**不改** `worktree::create` ——
   它是 `ADR-0034` 的 CLI 语义（同名就报错）。
   **「树不在但分支还在」要单独走一支**：`worktree::remove` 留分支是其明写语义，而 `create` 用的
   `git worktree add -b` 要求分支不存在 —— 撞上会 `fatal: 一个名为 'worktree-pr-<N>' 的分支已经存在`
   （实测，`prune` 救不了）。这一支改用不带 `-b` 的 `git worktree add <落点> worktree-<name>`（实测可用）。

4. **审核与合入拆成两个 skill**：`/review-pr <N>` 只做到审核与快测通过、**停在待合入**（主线与远端一字不动）；
   `/merge-pr <N>` 才 squash 合入、再审核、完整门、推送。后者带 `disable-model-invocation: true` ——
   它**不进系统提示的 skill 目录段**（`catalogue` 只排 `model_visible == true` 的条目，`skills.rs:250`），
   但用户敲 `/merge-pr` 仍能展开（`expand_invocation` 只查 `user_invocable`，`skills.rs:371`）。
   「合入要人类发话」由此成为**机制**而不是提示词里的叮嘱。
   `merge-pr` 的每一步先做前置检查再动不可逆动作：第 0 步 `git status --porcelain` 非空就停（否则 `2c` / `2e`
   的 `git reset --hard` 会抹掉主线上已改未提交的文件，实测；`git commit` 还会把别人的改动一并提交）。

5. **`.gitignore` 加 `.yushan/memory/`** —— `.yushan/skills/` 入库后 `.yushan/` 成了已跟踪目录，
   `remember project` 写的 `.yushan/memory/MEMORY.md` 会永远是一个未跟踪文件，把 `merge-pr` 要求的
   「工作区干净」挡死。ADR-0099 定过「不忽略 `.yushan/memory/`」，那是 `.yushan/` 整体未入库的前提；
   这里前提变了，故改口。

另外两条：完整门（114 个变异点，实测约 29.3 分钟）走 `bash_bg`，不靠把 `bash` 的 `timeout` 传大
（单次预算 295s，模型传的 `timeout` 只能往下钳）；`~/.cargo` **不**进 Linux 写根，PR 带新依赖时流程停下报告。

## 后果

正面：

- `ADR-0034` 的「无模型侧 worktree 工具」与 `ADR-0097` 的「`/cd` 是用户侧命令」都保持成立 ——
  这次是延伸：不新增工具、不换工作区。
- `ys-tool` / `adapters/tools-basic` 保持不认识 `worktree.rs`；只有 `apps/ys-agent` 认识两边。
- 不带 `worktree` 的 `bash` 调用逐字节不变（既有 `bash.rs` 3044 行里的用例全绿就当这条的回归门）。

负面（接受）：

- **`worktree` 参数是一条在受限会话里放大写权限的通道** —— 它把原本只写主仓的会话短期提到写「主仓之外
  一个已校验的目录」。守住它的只有：现有的 `validate_name` 规则（+ 由 `HostWorktrees` 额外拒掉 `-` 开头）、
  `canonicalize` 包含性复核、分支核对、写根只含该树。改 `validate_name` / `path_for` 就等于开了宿主任意路径建树。
- **模型漏带 `worktree` 入参就会改主线**（`git reset --hard FETCH_HEAD` 在主仓）。这是提示词层的
  「把手」而不是护栏，处置只有回显里留一行 note + `git reflog` 可追。
- **「合入要人类发话」是把手不是护栏**：`merge-pr` 不进模型目录，但模型侧 `bash` 仍是通用 shell，
  它理论上能自己跑 `git merge` / `git push`。要硬拦得在 `ApprovalHandler` 上按命令判（本次不做，
  那是 `docs/arch/dynamic-authorization/` 的事）。
- **树沙箱对主仓 `.git` 有 rw**（commondir 是两棵树共享的，树里的 `git add`/`fetch` 必须写它）⇒ 树里的
  命令理论上能 `git commit` 到主线分支。OS 层拦不住，靠 skill 不写主线 + 事后 review。
- **`bash_bg` 只在交互模式挂载**（`apps/ys-agent/src/main.rs:3954`）⇒ `-p` / `--json` 下完整门这一步
  跑不了，`merge-pr` 第 5 步停下报告。合入本来就需要人在场，接受。
- **完整门 29.3 分钟**（实测）对 `bash_bg` 的 3600s 寿命上限余量约 1840s。机器慢于基准的退路是
  拆两段或调 `BgLimits::max_timeout`（`apps/ys-agent/src/main.rs:3955` 一处）。

## 关联

- [design.md](../arch/pr-review-workflow/design.md)
- [context.md](../arch/pr-review-workflow/context.md)
- [ADR-0034](0034-worktree-cli.md) — worktree CLI 与「无模型侧 worktree 工具」
- [ADR-0097](0097-session-cwd-switch.md) — `/cd` 是用户侧斜杠命令
- [ADR-0099](0099-skill-rescan-and-context-budget.md) — skill 的扫描根与上限（本方案依赖它）
