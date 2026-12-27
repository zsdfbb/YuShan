# PR 审核工作流 — 架构上下文

## 概述

在主仓启动 ys-agent 后，通过一个项目级 skill 把 PR 拉进受管 worktree 审核与快测，**停在待合入状态**（主线一字不动），再由用户敲另一条命令触发合入：「squash 成单 commit 合入主线 → 再 review → 有问题另起 fix commit → 完整门 → 推送」；保留 PR 原作者为 `Author`，维护者为 `Co-authored-by`。**合入必须由人类发话**，模型不能自行合入或推送。

## 现有架构

### 模块边界

- `apps/ys-agent/src/worktree.rs`：宿主进程内两处 spawn `git` 之一（另一处是 `post_turn.rs::git_head`，每回合末 `git rev-parse HEAD`）；`create` 只做 `git worktree add -b worktree-<name> <落点> HEAD`，落点由 `[paths].worktrees` 派生（默认 `$HOME/.yushan/worktrees/<仓库 HOME 相对路径>/<name>`），产物在主仓外；名字校验（`validate_name`）与落点派生（`path_for`）也只在这个模块里。
- `apps/ys-agent/src/main.rs`：`worktree create|attach|list|remove` 仅在启动期分流；`create` 注入 `config.cwd`，仅**交互模式且 TUI 不可用**（`Mode::Interactive && !tui_available()`）时只建树并退出，`-p` / `--json` 建完树继续在新树里跑任务。
- `apps/ys-agent/src/app_loop.rs`：`/cd` 是用户侧斜杠命令 → `handle_set_cwd` → `resolve_cd_target`（仅 `canonicalize` 已存在目录）→ `install_agent` 整体重建 agent / subagent / exec / `config.cwd` / 沙箱写根，并同步 `WorktreeBinding` 与会话 meta。
- `adapters/tools-basic/src/launch.rs`：`Exec` 按 `workspace` 构造沙箱，`build_config` 分 Linux / macOS 两套；Linux Landlock 基线 `/:ro` + `/tmp:rw` + `/dev/null:rw` + `workspace:rw`（实际 `$TMPDIR` ≠ `/tmp` 且存在时再追加一条 rw），linked worktree 另补真实 gitdir 与 commondir 写权限；macOS Seatbelt 预设另写 `~/.cargo` / `~/.rustup`；`bash` 工具在 `self.workspace` 起 `sh -c`，无命令白名单，网络默认放行、`~/.ssh` 放行。
- `apps/ys-agent/src/skills.rs` + `apps/ys-agent/src/config.rs`：skill 扫描根 `[<cwd>/.yushan/skills, <home>/.yushan/skills]`（项目级优先）；输入以 `/<skill名>` 开头时 `expand_invocation` 把整份 `SKILL.md` 正文（≤64 KiB）展开成模型输入。
- `~/.yushan/skills/code-review/SKILL.md`：用户级结构化审核 skill（机器先行 → 标准轴/规格轴 → blocking/should-fix/note），要求调用方提供 diff 与需求原文。
- `scripts/verify.sh` / `par-test.sh` / `mutation.py`：测试与变异注入门禁；`CONTRIBUTING.md` 规定 commit message 格式、PR 描述三项、`Author` 与 `Co-authored-by` 署名约定及本地自查命令。

### 核心抽象

- `worktree::Entry { name, path, branch, dirty }` 与 `WorktreeBinding` / `WorktreeHandle`：工作树的登记与会话绑定。
- `Exec` / `SandboxPolicy`：执行器与沙箱写根，随 `install_agent` 换工作区时整体重建。
- `SkillEntry` / `expand_invocation`：项目级 skill 的发现与 `/` 触发。

### 关键数据流

1. 启动期 `apply_worktree_cmd` → `worktree::create` → `config.cwd` 改写 → `Exec` 与新树绑定。
2. 用户 `/cd <dir>` → `resolve_cd_target` → `install_agent` → 新 `Exec` 沙箱写根 → `SessionMeta.workspace` 同步。
3. 用户 `/review-pr <N> [需求补充]` → `expand_invocation` 注入 skill 正文 → 模型用 `bash`（带树名参数）与 git 编排建树 / fetch / 审核 / 快测，停在待合入。
4. 用户看过报告后敲 `/merge-pr <N>` → `expand_invocation` 注入**另一份** skill 正文（该 skill 带 `disable-model-invocation: true`，不进模型目录）→ 模型 squash 合入主线 / 再审核 / 完整门 / 推送。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|------|------|------|------|
| git | worktree 创建、fetch PR ref、squash、commit、push | 系统自带 | `worktree.rs` 已剥 `GIT_DIR`/`GIT_WORK_TREE` |
| gh（可选） | 取 PR 元数据 / checkout | 未安装 | 当前环境无 `gh` 与 token；纯 git `pull/<N>/head` 可替代 |
| code-review skill | 双轴审核 | 用户级 | 规格轴的需求原文取用户补充或首条 commit 正文（无 `gh`，读不到 PR 描述） |
| scripts/verify.sh | 测试 + 变异注入 | 仓内 | `mutation.py` 靠进程内快照还原，允许带未提交改动运行；仅 `selection` / `theme` 两组要求目标源码无未提交改动 |

## 约束

- 技术：主仓 `bash` 沙箱写根**不含工作树根**（Linux 只含主仓 + `/tmp` + 实际 `$TMPDIR`，macOS 只含主仓 + `~/.cargo` + `~/.rustup`）；`~/.yushan/worktrees` 在主仓外 ⇒ 主仓会话无法直接创建或写入 worktree；`/cd` 只认已存在目录；模型侧无 worktree 工具。
- 技术（依赖方向）：`BashTool` 在 `adapters/tools-basic`，而名字校验 / 落点派生 / `WORKTREES_ROOT` 在 `apps/ys-agent`，依赖单向（适配器不能反向依赖应用）⇒ 接缝定在 `ys-tool`：新增一个「树名 → 已校验落点（必要时建树）」的解析 trait，由 `apps/ys-agent` 在装配期用 `worktree::validate_name` / `path_for` 实现并注入 `BashTool`（与 `ys-tool::ApprovalHandler` 同形）。不下沉到 `ys-config`（格式层，`tools-basic` 不依赖它），不往 `ys-core` 加 IO。
- 设计：`ADR-0034` 选「CLI 四动词 + 启动即绑定」，无模型侧 worktree 工具；`ADR-0097` 定 `/cd` 为用户侧斜杠命令、不做路径白名单/审批；`docs/arch/session-cwd-switch/design.md` 明记「模型侧 `bash cwd` 参数 / 持久 shell 不做」。新树名参数是对 `ADR-0034` 的**延伸而非推翻**（不新增工具、不换工作区，只给 `bash` 加受限的树名参数），须在新 ADR 里写明这条偏离与理由。
- 安全：OS 层强制点在内核沙箱；不引入按命令审批或任意路径放行，新增能力须限定在同仓受管 worktree 路径内。
- 演进：已有 `docs/arch/worktree/`、`docs/arch/session-cwd-switch/` 为独立既有上下文，不得覆盖；新能力须补 ADR 与 `docs/design-final/` as-built 指针。
- 组织：单人主导项目，无 CI，合入门禁全在本地脚本；`CONTRIBUTING.md` 要求 `Author` 保留原作者、维护者代改另起 commit 或 `Co-authored-by`。

## 需求范围

### 范围内

- 给 `bash` 工具补一个**受管 worktree 名字参数**：调用方只给树名，宿主经注入的解析器按现有命名规则校验并解析落点（名字校验先于任何磁盘操作），树不存在才建、已存在则幂等复用（存在但分支不是 `worktree-<name>` ⇒ 硬失败；**树不在但分支还在** ⇒ 用该分支建树，不加 `-b`），再为这次调用单独构造以该树为写根的 `Exec`（Linux / macOS 两套 `build_config` 都要覆盖）；非法名字硬拒绝（落点越界不做单独校验：`validate_name` + `path_for` 已保证在根下）。**不改**会话工作区（`config.cwd` / `WorktreeHandle` / `SessionMeta`）；建树是必要副作用，不留半成品（失败须清掉半成品目录或 `prune`）。
- 提供**两个**项目级 skill（落点仓库内 `.yushan/skills/{review-pr,merge-pr}/SKILL.md`，随提交入库 —— 仓库现无 `.yushan/` 目录；入库才随 `worktree add HEAD` 进树，且 `Catalogue` 启动期冻结、`/cd` 不重扫，必须启动前已在盘上）：
  - **`/review-pr <N> [需求补充]`**：建树 → fetch PR → `code-review`（需求原文优先级：用户给的补充 > 首条 commit 首行与正文第一段 > 都没有则只跑标准轴并在报告注明「未做规格核对」）+ 快测（`verify.sh --tests-only`）→ **停在待合入状态并报告**（树 head、是否可合入、下一步提示）。**不碰主线、不推送**。
  - **`/merge-pr <N>`**（带 `disable-model-invocation: true`，模型看不到正文，只能由用户敲）：核对树 head 未变且干净 → squash 合入单 commit（原作者 `Author`、维护者 `Co-authored-by`，`GIT_COMMITTER_*` 显式设成 `git config user.*`；原作者即维护者时不写 `Co-authored-by`）→ 再 review → 有问题另起 fix commit → 完整门（`verify.sh`，全程只在 push 前跑这一次）→ 推送 → 汇报 commit 与实测数字。合入一律 squash，CONTRIBUTING 的「保留提交历史」例外对它不适用。
- 补对应 ADR、`docs/design-final/` as-built 指针、`CONTRIBUTING.md` 流程说明（含「一律 squash」与「合入由人发话」两句）与测试（非法名拒绝、受管树放行与复用、**删树留分支后重建**、写根切换、squash 署名、`review-pr` 不写主线、`merge-pr` 不进模型目录但可展开、`merge-pr` 先查主线干净）。另有 `.gitignore` 加 `.yushan/memory/`（见设计 §1.2）。

### 范围外（明确不做的）

- 不扩展 `/cd` 建树、不新增模型侧任意 worktree 创建/删除工具、不做热插拔或动态插件。
- 不引入按命令交互审批、任意路径白名单或 GitHub 写操作 API（不自建凭证体系）。
- 审核或测试出 blocking 时停下报告，不由 agent 代修 PR；不改写已合入的主线 commit。
- **不做模型自动合入**：合入与推送只能由用户敲 `/merge-pr` 触发；不在审批器里按命令拦 `git push`（那是 `docs/arch/dynamic-authorization/` 的事）。
- 不覆盖 `docs/arch/worktree/`、`docs/arch/session-cwd-switch/` 既有文档；不实现 GitHub issue-driver（已有独立未实现设计）。
- 不把 `gh` 设为前置；不把 `[paths].worktrees` 改到主仓内。

### 关键场景

- 场景 1（审核成功，停在待合入）：主仓启动 → `/review-pr 42` → 以树名参数建 `pr-42` worktree 并在该树上下文 fetch PR / 审核 / 快测（`verify.sh --tests-only`）→ 停在待合入并报告（树 head、可合入、`/merge-pr 42`）；**主线与远端都没动**。
- 场景 2（审核有问题）：worktree 审核出 blocking 或测试失败 → 停止，不合入，报告问题清单。
- 场景 3（用户确认后合入）：用户敲 `/merge-pr 42` → 核对树 head 未变且干净 → 回主仓 squash 合入单 commit → 再 review → 有问题另起 fix commit → 完整门（`verify.sh`）→ push → 报告 commit 与数字。
- 场景 5（`/merge-pr` 时 PR 又动过）：树 head 与 `/review-pr` 报告里的不一致 ⇒ 停在第一步，让先重跑 `/review-pr`。
- 场景 4（异常）：PR ref 不存在 / 树已存在但分支不是 `worktree-<name>` / 非法树名 / 沙箱拒绝 / push 被拒（远端 hook 或非快进）→ 停在当前步并报告，不留半推状态。重跑同一个 PR 时复用已有树；树被删但分支还在 ⇒ 用该分支把树建回来。
- 场景 6（主线不干净）：`/merge-pr` 时主仓有未提交改动 ⇒ 停在第 0 步报告（不 `reset --hard`）。

## 未澄清问题

无 —— 接缝（`ys-tool` trait + 装配期注入）、同名树（幂等复用，不改 `worktree::create`）、需求原文（补充 > commit 正文 > 只跑标准轴）、「不留半成品」、完整门只跑一次、一律 squash 均已定。

**2026-12-27 需求变更**：原案是「一键走完全程、自动合入并推送」。现在改成**两段**——`/review-pr` 只做到审核与快测通过、停在待合入（主线与远端一字不动），合入与推送由用户敲 `/merge-pr` 才做。原因：合入主线与推送不可逆，不能由模型自行发话；「停下来等用户说可以」这种提示词约束不可靠，所以合入那半做成模型看不到正文的 skill（`disable-model-invocation: true`）。

**已实测（2026-12-27，Linux，用 `ys-seabox` CLI 套同一份 Landlock 规则）**：

- `verify.sh --tests-only` 在沙箱内 **12.4s 全绿**（73 个测试二进制，含两条 lint；改动后 74 个）；`--workspace --tests` 冷 target 编译也过（9s），所以完整门能放在沙箱里跑 —— 前提是 `Cargo.lock` 里的依赖已缓存在 `~/.cargo/registry`。
- **需下载新依赖时会失败**：`cargo` 写 `~/.cargo/registry/cache` 被 Landlock 拒（`Permission denied (os error 13)`）⇒ PR 新增或升级依赖时，“快测”与“完整门”都会卡在这里。上述“全红”的猜测不成立，但这条在部分 PR 上确实会撞。
- 基线未变：`~/.cargo` 在 Linux 写根外（macOS 侧显式放行）。已确认 `ys-seabox` CLI 默认 30s 超时，在 `bash` 工具里跑完整门需显式传 `timeout`。
- 待定：是否把 `~/.cargo`（或 `CARGO_HOME`）加进 Linux 写根与 macOS 对齐。加了才能完整支持「PR 带新依赖」，代价是扩大写根；不加则流程在这一步停下报告。

## 后续建议

- 用 `arch-design` 做方案设计（受控 worktree 名字参数 + 项目级 skill），再 `arch-validate` 审边界与风险。
