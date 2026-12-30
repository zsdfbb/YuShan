# 权限配置不可变与 harness 摩擦 — 架构上下文

> 触发：`~/.yushan/sessions/1798429107_222927000.jsonl`（`/pr-review 3` → 修 4 条 blocking → 合入
> `windows_dev` → push）。记录见 `tmp/harness-friction-pr3-2026-12-28.md`。
> 基线：`master`（`8a791cb`，2026-12-28）。
> 最高原则：`docs/principles.md` 的 **P1**（权限配置启动期定死、运行期不可变、不可绕过）。
> 本需求把**安全重构（P1 对齐）与 harness 优化**两件事一次做完 —— 它们同源（都由那次 PR 审核会话
> 暴露），且互相牵制：优化项里 `worktree` 入参正好是 P1 冲突项。
> 本文只陈述现状与约束，不定方案（方案走 `arch-design`）。

## 概述

一次 PR 审核暴露了两条线：

1. **安全线（P1）**：现有三条路会在运行期**重算权限配置**，与 P1 直接冲突 ——
   `/cd`（重建 `Exec`，写根跟着新目录重算）、`bash` 的 `worktree` 入参（`for_workspace` 重造写根）、
   `git_dirs_outside`（从 workspace 里可写的 `.git` 文件现算写根）。
2. **摩擦线**：修这三条必需的能力缺口（`bash_bg` 没有 `worktree` 入参、未知参数静默忽略）、
   拒绝文案不可执行、同一错误反复撞不自停、runner / skill 的自造陷阱。

两件事必须一起做：如果只按摩擦线去给 `bash_bg` 补 `worktree` 入参，就是把 P1 冲突从 `bash` 复制到
`bash_bg`；而只按安全线把 `worktree` 拆掉，PR 工作流就彻底做不了。

## P1 冲突（安全重构的靶子）

P1 规定：权限配置（读写根 / 网络 / 凭据拒绝清单）只在启动期确定，运行期不可重算、不可变。
按这个尺子，下面是**现存的三处冲突**（详见 `docs/design-final/sandbox.md`「不变量」）：

| 冲突点 | 现在怎么重算 | 它碰到哪条 |
|---|---|---|
| `/cd`（`handle_set_cwd` → `install_agent` → `*exec = built.exec`，`app_loop.rs:1982` 一带） | 换了工作目录就把 `Exec` 整个换掉，写根跟着新目录重算 | 改工作目录改了权限配置 |
| `bash` 的 `worktree` 入参（`prepare_worktree` → `Exec::for_workspace`，`launch.rs:344`） | 拿树路径再造一份 `build_config` ⇒ 写根变那棵树 | 运行期重算权限配置 |
| `git_dirs_outside`（`launch.rs:667`） | 读 `<ws>/.git` 的 `gitdir:` 当写根（指针文件可被模型改写，指向 `/` 时写根变成 `/`） | 从沙箱可写区内容派生权限 |

**前两条是「设计本身与 P1 冲突」**（按 `docs/principles.md`：要么改到不冲突，要么被否）；
**第三条是绕过**（必须修复的安全问题）。三条都在本需求范围内。

另两处**不算冲突但需划界**：
- `/sandbox on|off`（`handle_set_sandbox`）会重建 `Exec` —— 但它是**人敲的**命令，P1 允许人改权限配置；
  它是「人显式改权限」的现有入口（且 `plan` 恒 ro 不受影响）。
- `/resume`（`apply_resumed_workspace`）也会换 `Exec` —— **已定（Q10）**：算「给定启动态」不算重算，
  但替换来源必须是那次启动时定死的那一份。

## 现有架构

### 模块边界

- `adapters/tools-basic/src/bash.rs`：`bash` 工具有可选入参 `worktree`（schema `bash.rs:620`）。
  `prepare_worktree`（`bash.rs:697`）经注入的 `WorktreeResolver` 把树名解析成落点，再
  `self.exec.for_workspace(&path)` 造一个以该树为写根的 `Exec`，并把 `cwd` 换成该树；
  **不改会话工作区**。返回值追加注记 `[已切到受管 worktree <名>：<落点>]`。
- `adapters/tools-basic/src/bg_tools.rs`：`bash_bg` 的 schema **只有** `command` / `timeout`；
  进程经 `BackgroundTasks::start_with_exec(&self.exec)` 用**会话的执行器**启动，`cwd` 是会话 workspace。
- `adapters/tools-basic/src/launch.rs`：`build_config`（三平台各一份，`launch.rs:712/744/785`）把策略翻成
  沙箱配置。macOS 写根 = 会话 workspace + `~/.cargo` + `~/.rustup` + `$TMPDIR`（`push_tmp`），
  **没有** `/tmp`，也没有任何 worktree 路径；Linux 写根 = `/tmp` + `/dev/null` + workspace + 实际 `$TMPDIR`。
  `git_dirs_outside`（`launch.rs:667`）会为 linked worktree 补上真实 gitdir 与 commondir 的写权限，
  但那**只发生在按某棵树造 `Exec` 的那条路上**。
- `adapters/tools-basic/src/bash.rs:265` `with_denied_notice`：沙箱拒绝时在结果末段追加固定文案
  （`bash.rs:285`）：「沙箱只允许写 workspace 根和临时目录；要放开更多，请用户切到读写模式
  （config.toml 里 `sandbox = "rw"`）」。
- `apps/ys-agent/src/app_loop.rs` `/sandbox on|off`：会话级开关，**不写盘**、`plan` 恒 ro、无需重启
  （`handle_set_sandbox`）。`e35c276` 落地，会话基线已含。
- `crates/ys-loop/src/repeat.rs` + `basic.rs:960` `approve_or_skip_repeated`：`repeat_nudge_at`（app 侧默认 3）
  的判据是 `batch_signature` = **工具名 + 参数 JSON 完全相同**；命中则整批跳过并下一轮补提醒。
- `.cargo/config.toml` 的 runner = `scripts/test-runner.sh`：`mkdir -p "$repo/tmp/tmpdir" "$repo/tmp/outside"`，
  把 `TMPDIR` 钉到仓库 `./tmp/tmpdir`、`GIT_CEILING_DIRECTORIES` 钉到 `./tmp`（`repo` 取脚本所在树）。
- 测试夹具把临时根算成相对 `CARGO_MANIFEST_DIR` 的 `../../tmp/...`：`apps/ys-agent/src/prompt.rs:1353`
  （`tmp/ctx_isolation`）、`apps/ys-agent/src/test_env.rs:11` 与 `adapters/tools-basic/src/lib.rs:244`
  （`tmp/outside`）、`adapters/tools-basic/src/launch.rs:1406`（`tmp/out`）、
  `crates/ys-seabox/tests/{macos,macos_cli_e2e}_test.rs`。
- `.yushan/skills/pr-review/SKILL.md`：5 步（准备 / 取 PR / 需求原文 / 审核 / 快测 / 报告），
  第 3 步写「用 `code-review` skill 审 `3a` 的输出」。
- `.yushan/skills/pr-merge/SKILL.md`：7 步，第 5 步完整门走 `bash_bg`，无 `bash_bg` ⇒ 停下报告。

### 核心抽象

- `WorktreeResolver`（`crates/ys-tool/src/worktree.rs`）：`fn resolve(&self, name) -> Result<PathBuf, String>`，
  宿主 `HostWorktrees` 实现；注入点是 `BashTool::with_worktrees`。
- `Exec`：`Exec::for_workspace(&self, workspace) -> Exec`（`launch.rs:344`）—— 按另一棵树重造执行器，
  失败退化为直通（`has_sandbox` 可观测）。
- `RunLimits`（`crates/ys-component/src/limits.rs`）：轮数 / 墙钟 / `repeat_nudge_at` / `batch_nudge_at_tool_calls`
  / `narration_silence_tool_calls` / `soft_round_advice_at` / `final_report_prompt`。
- `AdviceKind`（`crates/ys-event/src/event.rs`）：`Narration` / `Batch` / `SoftRound` / `FinalReport` / `Repeat`
  —— 对外事件契约，加一种要同步 `advice_kind_label` 与 `--json` 形态。
- `BatchNudge`/`RepeatTracker` 等提醒状态挂在 `TurnScratch`（每回合重置、不落 session）。

### 关键数据流

1. `/pr-review 3` → skill 正文展开 → 模型 `bash{worktree:"pr-3"}` 建树 / fetch / reset / diff。
2. 快测：`bash_bg command="./scripts/verify.sh --tests-only" timeout=290 worktree="pr-3"`。
   `bash_bg` 的 schema 里**没有** `worktree` ⇒ 该字段被忽略 ⇒ 命令在**主仓**跑 ⇒ 全绿是假的。
3. 模型改走 `bash` 且**不传** `worktree`、而是 `cd <树> && …`：`cwd` 落在树里，但写根仍是主仓
   （`redundant_root_cd` 只认与当前 cwd 同一个目录的 `cd`，此处不剥离、也不换写根）。
4. 于是树里的 `target/`、`tmp/`、`tmp/tmpdir`（runner 的落点）、`tmp/ctx_isolation`（夹具）全被拒；
   13 条工具结果带回 `Operation not permitted` / `沙箱拒绝`，其中 12 条是这条路径。
5. 用户 `我关闭了 sandbox` 后才跑通：`/sandbox off` 是会话级开关，重建工具表与执行器，无需重启。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|------|------|------|------|
| `code-review` skill | `pr-review` / `pr-merge` 第 3 步调用 | — | **`~/.yushan/skills/` 下不存在、也从未存在**（见 Q6；已定改为内置复查清单） |
| `git` | worktree / fetch PR ref / squash / push | 系统自带 | `apps/ys-agent/src/worktree.rs` |
| `scripts/verify.sh` + `par-test.sh` | 快测与完整门 | 仓内 | 完整门约 29 分钟，故 `pr-merge` 走 `bash_bg` |
| `scripts/test-runner.sh` | cargo runner，钉 `TMPDIR` / `GIT_CEILING_DIRECTORIES` | 仓内 | 它自己 `mkdir -p` 的两个目录在沙箱下可能不可写 |

## 约束

- **技术**：沙箱写根在 `Exec` 构造期烧进 config（`launch.rs`）；`for_workspace` 是唯一按另一棵树重造的口子。
  今天受管 worktree 在会话 workspace **之外** ⇒ 需要 `for_workspace` 现场重算（P1 冲突的来源）。
  已定方向：把树移进仓库内（`.yushan/worktree/`）⇒ 树与 gitdir 本就在写根内，**不再需要重算**。
- **技术（依赖方向）**：`WorktreeResolver` 在 `ys-tool`（适配器不能反向依赖应用）；
  `BackgroundTasks::start_with_exec` 已收 `&Exec`（`background.rs:467`）⇒ 给 `bash_bg` 接同一套解析的
  接缝已经存在。
- **技术（参数校验）**：工具入参**没有任何未知字段校验** —— `additionalProperties` 全仓零命中，
  每个工具只读自己认识的键。模型传了 `bash_bg` 不认的 `worktree` ⇒ 静默忽略 ⇒ 假成功。
  Q2 已定：只对 `bash` / `bash_bg` 先做硬报错（工具侧），其余工具暂时保留现状。
- **安全**：OS 层强制点是内核沙箱；不引入按命令审批或任意路径放行（AGENTS.md 硬性约束）。
  **权限配置启动后不可变**（`docs/principles.md` P1）：换工作目录只能换「在哪执行」，
  不能重算「什么可写」。**落点进仓后「写根 = 仓库根」就覆盖了树** —— 这不是放宽权限
  （边界没变，仍是仓库那一份），只是树本来就落在那张地图里；但与旧文档「树在主仓外、
  主仓会话写不到树」的前提不同，需同步改写那个前提（不以它为准，用户已指明）。
- **演进**：新 `AdviceKind` 是对外契约（`--json` 输出 + 转录节）；`RunLimits` 新字段的库面默认必须是
  关闭（老调用方逐字节不变），app 侧显式给值 —— 既有先例（`repeat_nudge_at` / `batch_nudge_*`）。
- **组织**：单人项目、无 CI；门的实测数字靠本地脚本；`pr-merge` 不可达时只能停下报告（已知）。

## 会话事实（判断依据，非推测）

| 事实 | 证据 |
|------|------|
| 13 条工具结果带回沙箱拒绝 | 会话第 27/137/139/205/207/227/250/252/254/266/284/288/290 条 |
| 其中 12 条是 `bash` **不带** `worktree` 而用 `cd <树>` | 逐条核对入参：只有第 27 条带 `worktree:"pr-3"`（它写的是主仓绝对路径 `/Users/zs/Develop/YuShan/tmp/...`，故也被拒） |
| `bash_bg` 两次**带** `worktree` 字段被静默忽略 | 第 34 / 83 条入参含 `worktree:"pr-3"`；第 86–89 条确认命令实跑在主仓（`bg2.log` 全绿、`grep pr-3` 无命中） |
| `/tmp` 写被拒，但文案说「临时目录可写」 | 第 227 条 `rustfmt … 2>/tmp/rf.err` 被拒；macOS `push_tmp` 只放 `std::env::temp_dir()`（`$TMPDIR`） |
| 拒绝文案给的建议不可执行 | 文案说改 `config.toml` 的 `sandbox`；当时已是 `rw`（默认），而 `/sandbox off` 是会话级、无需重启的现成入口（会话基线 `8a791cb` 已含 `e35c276`） |
| `repeat_nudge_at` 全程未命中 | 判据是「工具名 + 参数完全相同」；该会话每轮参数都不同（换着法子绕） ⇒ 一次都没触发 |
| `pr-review` 第 3 步引用的 `code-review` skill 不在盘上 | `ls ~/.yushan/skills/` 无该目录；会话里模型改成手审 |
| 用户 5 次插话中 3 次是叫停环境死局 | 第 211 / 300 条，及第 151「你来直接修复」 |
| 一次 diff 基线用错并据此报了不存在的 blocking | 第 156–158 条自纠：用 `git diff origin/master HEAD` 而非 merge-base，把 master 上 5 个新提交算成 PR 删除 |
| 分支名词分歧后 push 了用户没期望的名字 | 用户写 `windows-dev`，本地是 `windows_dev`，模型选了自己的名字推后再问（第 422–433 条） |

## 需求范围

### 范围内

**A 安全重构（P1 对齐）**
- **把受管 worktree 移进仓库**（`<仓库根>/.yushan/worktree/<树名>`）：树与它的 gitdir / commondir
  本就落在仓库写根内 ⇒ 不再需要在运行期重算权限（`for_workspace`）。
- **worktree 默认被 git 忽略**（`.git/info/exclude` 优先于 `.gitignore`），**harness 自己过滤它**
  （POSIX 降级路径不读 gitignore）。
- **`worktree remove` 连同目录一起删掉、释放空间**（含 `target/`；脏树 / locked 树怎么走见 Q13）。
- 把权限配置的确定点收回到启动期：运行期只有「换工作目录」，没有「重算权限」。
  三条冲突路径（`/cd` 重建 `Exec`、`worktree` 入参 `for_workspace`、`git_dirs_outside` 从内容派生）
  跟着塔掉。
- 修 `git_dirs_outside`（绕过）：落点进仓后两目录本就在写根内 ⇒ 很可能直接删掉该函数
  （见 Q11；若仍要为仓外树服务则保留 + 硬校验）。

**B harness 摩擦**
- `bash_bg` 与 `bash` 共用 `worktree` 入参（**但按 A 的口径：不是再添一个 `for_workspace`**）。
- 让沙箱拒绝的提示能推出下一步（本次写根 / cwd 不在写根内 / 会话级 `/sandbox` 入口）。
- 让「同一错误反复换参数重试」能被察觉并在循环侧自停（**并入**既有 `repeat` 提醒通道，不新增 `AdviceKind`）。
- 收掉自造陷阱：`scripts/test-runner.sh` 写不进去时回退并说明；PR skill 的几处指引（diff 基线禁令、`merge-base` sha、名字分歧先问）。
- 处理「工具收到不认识的参数」：见 Q2 —— 至少对 `bash` / `bash_bg` 先做硬报错，其余另议。
- 不新增工具。

**不以 pr-review 现有行为为准**（用户定）：上述各项的取舍不看现有两份 skill 的步骤/用法；
`docs/arch/pr-review-workflow/` 
里的旧决定（树在主仓外 / 合入靠把手）不作本需求的约束。

### 范围外（明确不做的）

- 不做按命令审批、按路径白名单、或任何绕沙箱的放行（`docs/arch/dynamic-authorization/` 的事）。
- 不做 GitHub 写操作 API、不引入 `gh` 为前提。
- 不加模型侧任意 worktree 增删工具（`ADR-0034` 已定；落点改到仓内不改变这条）。
- 不做「自动修 PR 里的 blocking」之类扩大 PR 工作流职责的事。
- 不改那 6 处测试夹具常量（Q5 已定走 runner）。
- **不把「允许写根覆盖仓库根」当成放宽**：树进仓后它自然落到既有写根内（边界没变）。
  真正要防的仍是「把一个原不在权限配置里的目录在运行期添进去」—— 如旧那路的 `~/.yushan/worktrees`。

### 关键场景

- 场景 0（P1 对齐 + 树进仓）：启动时权限配置就定死（写根 = 仓库根）；`.yushan/worktree/pr-3`
  本就在这份配置里 ⇒ 树里可直接构建、无需重算写根；主仓 `git status` 干净、搜索工具看不到树。
- 场景 1（后台命令进树）：`bash_bg` 带 `worktree` 入参 ⇒ 命令在树里、完成通知如实回显树路径；
  不带 ⇒ 与今天逐字节相同。
- 场景 2（拒绝可操作）：写根之外的写入被拒 ⇒ 结果里能看到**本次实际写根**与「cwd 不在写根内」的判定，
  以及可执行下一步。
- 场景 3（同错自停）：连续 N 次「不同参数、同一失败签名」之后，循环侧给一条提醒（**不**中止回合）；
  模型换目标或交出已确认的事实。
- 场景 4（PR 指引）：`pr-review` 明确禁止 `git diff origin/<主线> HEAD`，报告固定输出 `merge-base` sha；
  第 3 步引用 `code-review` 的地方改成内置复查清单；`pr-merge` / push 前遇名字分歧先问。
- 场景 5（异常）：树里的测试临时目录不可写 ⇒ runner 回退到系统临时目录并打印一行说明，不再让整批用例红着。
- 场景 6（未知参数）：给 `bash` / `bash_bg` 传它们不认识的参数 ⇒ 硬报错，列出不认识的参数名与可用参数；
  不再静默忽略（那会让一次跑错目录的命令看起来成功）。
- 场景 7（删除释放）：`worktree remove pr-3` 后树目录（含 `target/`）整个没了，`du` 回 0，
  `git worktree list` 不再列它。

## 未澄清问题（**全部已收敛**）

前七条来自摩擦线，Q8–Q14 来自 A 线（P1 + 树进仓）。**均已成决定，无待确认项**。

### 摩擦线（已定）

- [x] **Q1（范围）**：摩擦线与安全重构**同一需求一次做完**（开头已说明为何不能拆）。
- [x] **Q2（未知入参）**：做硬报错，但**范围先限本次出事的两个工具**（`bash` / `bash_bg`），
      报错要列「不认识的参数名 + 可用参数」。**不做**全量一次铺开 —— 已知反例：
      `subagent_async` 至今接受 schema 里没写的旧别名 `mode`（`subagent.rs:2129`），
      全量硬报错会打断它。其余工具逐个查过后再纳入。
      归属：参数校验放工具侧（各 `Tool::call` 的入参解析处），不进 `ys-tool` 层。
- [x] **Q3（自停判据）**：**并入既有 `repeat` 提醒通道**，不新增 `AdviceKind`（避免动 `--json` 对外契约）。
      签名取「工具名 + 归一化的失败类别 + stderr 首行」；阈值复用 `repeat_nudge_at`（app 侧 3、库面 0）；
      只提醒、不中止回合。归一化规则在 `arch-design` 定死。
- [x] **Q4**（原写「只给 `bash_bg` 补 `worktree` 入参」）**已作废** —— 与 P1 冲突，见 Q8。
- [x] **Q5（测试落点）**：改 `scripts/test-runner.sh`：`mkdir -p` 失败就改用系统临时目录并打一行说明。
      不改 6 处夹具常量。
- [x] **Q6（`code-review`）**：**改成内置复查清单**（该 skill 从未存在）。
      `pr-review` / `pr-merge` 第 3 步与 `docs/arch/pr-review-workflow/context.md` 依赖表一并改。
- [x] **Q7（名字分歧）**：写进 skill 作为「先问再做」的一条（`pr-merge` / push 前），不加 push 前检查。

### A 线（P1 + 树进仓，**已定**）

- [x] **Q8（`worktree` 入参）**：**保留入参，但退化成纯 cwd 切换** —— 不再调 `for_workspace`、
      不再重建 `Exec`。树在仓库里、仓库根就是写根 ⇒ 切到树里自然可写；树名仍走
      `validate_name` + `path_for` 解析。`bash_bg` **也接同一个入参**（否则后台命令传它依旧被静默忽略）。
      随之可删：`Exec::for_workspace`、`WorktreePrep::Ready.exec`、`WorktreeTarget.sandbox_lost` 与
      「本树执行器未能重建沙箱」注记。
- [x] **Q9（`/cd`）**：**退成纯换工作目录** —— 不重建 `Exec`、不重算写根。仓内目录已在写根里；
      切到**仓外**目录时也换 cwd（工具在那跑、相对路径按它解析），但写根仍是仓库那一份，那里不可写。
      旧卖点「工具表 / 提示词 / 写根 / 记忆作用域四者一起换」降为：工具表 / 提示词 / 记忆作用域换，写根不换。
- [x] **Q10（`/resume`）**：**算给定启动态、不算重算** —— 恢复的是「那条会话启动时那一份权限配置」
      （人显式选择的历史状态，P1 允许，与 `/sandbox` 同类）。因此保留它的 `Exec` 替换，
      但替换来源必须是**那次启动时定死的那一份**，不是按新路径现算。
- [x] **Q11（`git_dirs_outside`）**：**直接删掉**，改成「写根 = 仓库根，含 `.git`」。树进仓后
      `gitdir` / `commondir` 本就在仓库根的 `.git` 下（实测该函数返回空）⇒ 那条「从 workspace 里
      可写文件现算写根」的绕过随之消失。前提：确认没有仓外链接树还需要它。
      *设计补一条（`design.md` §3.5 / M8）*：会话**直接从树里启动**时写根仍不能只是树本身 ——
      树的 `.git` 指向 `<仓库根>/.git/worktrees/<名>`。改用**纯路径推导**接住（cwd 形如
      `<X>/.yushan/worktree/<名>` ⇒ 写根补上 `<X>`），不读任何文件 ⇒ `gitdir: /` 无法再改写根。
- [x] **Q12（过滤面）**：三处，按优先级：
      1. `scripts/lint-fn-length.py` / `lint-fn-name.py` / `lint-comments.py` 的 `rglob("*.rs")` 跳过 `.yushan/worktree`
      2. `grep` / `find` 的**降级路径**（无 `rg` / `fd` 时）精确排除 `.yushan/worktree` ——
         **不往 `EXCLUDED_DIRS` 加 `worktree`**（会误伤同名目录）；`find` 那侧现在只能 `-name`，需支持 `-path` 剪枝
      3. ignore 用 **`.git/info/exclude`**（不进去提交、不动 `.gitignore`），由 `worktree.rs` 建树时幂等追加
      `rg` / `fd` 认 exclude 文件，主路径不用改。
- [x] **Q13（`worktree remove`）**：**默认连目录一起删 + `--force` 语义**（用户：要释放空间）。
      做法：`git worktree remove --force <path>` → 目录还在（locked 等）则 `-f -f` → 再不行兜底
      `remove_dir_all` + `git worktree prune`。脏树拒删就等于永远占着盘，与「释放空间」相背。
- [x] **Q14（`[paths].worktrees` 落点键）**：树进仓后该键的默认值（`<根>/worktrees`）不再被任何路径使用。
      **建议**：保留键（配置格式不破），但语义改为「预留 / 仓外树时才用」；`init` 模板里不再推荐。
      若确认无仓外树需求，则在 `arch-design` 里定为废弃（文档标注）。

## 本轮新核实的事实（追加）

- **未知入参不止一处**：跨会话扫描里 `bash_bg` 收 `worktree` 2 次、`bash` 收 `workdir` 2 次（模型把
  `worktree` 记成 `workdir`，命令因此跑在主仓、报「文件不存在」）、`grep` 收 `omit` 1 次、
  `subagent_async` 收 `mode` 12 次（这个**是**在用的旧别名，见 Q2）。
- **`test-runner.sh` 是 `set -e`**，`mkdir -p "$tmp/tmpdir"` 失败即终止 —— 沙箱下整批测试会在 4 秒内
  报「失败」，看不出是环境问题。
- **`code-review` skill 从来不存在**（`JackCC/yushan/skills` 无该目录，git 历史无该文件）。
- **macOS 写根不含 `/tmp`**：`push_tmp` 只放 `std::env::temp_dir()`；拒绝文案里「临时目录可写」对
  `/tmp` 是错的。

## 已定方向：worktree 落进 `.yushan/worktree`、由 harness 忽略

用户定下的方向（**取代** Q8/Q9/Q11 的原来选项）：

- **落点改到仓库内**：`apps/ys-agent/src/worktree.rs::path_for` 现在拼的是
  `<工作树根>/<仓库 HOME 相对分量>/<名字>`（默认 `~/.yushan/worktrees/...`，**在主仓外**）——
  这就是摩擦的根：主仓会话的写根不包含它，所以才需要 `for_workspace` 去现场重算权限。
  改成 `<仓库根>/.yushan/worktree/<名字>`（单数 `worktree` —— 与现有 `.yushan/worktrees` 复数键区分；
  目录名以 Q12 定案为准，在 `arch-design` 里写死）。
- **默认被 git 忽略**：`worktree.rs` 建树时要保证它在忽略集里（`.gitignore` 或 `.git/info/exclude`），
  否则树会污染主仓 `git status`、被 `rg`/`fd` 搜到、被脚本 `rglob("*.rs")` 重复统计。
- **harness 过滤它**：不是只靠 `.gitignore`（POSIX 降级路径不读它）。

### 已实测（本地 `git` 2.x 实验）

| 事实 | 结果 |
|---|---|
| `git worktree add` 能建在仓库内（如 `.yushan/worktrees/pr-3`） | ✅ 能，且能在树里 commit |
| 建后主仓 `git status` | `?? .yushan/`（**会污染**，必须 ignore） |
| `.git/info/exclude` 加一行后 | 主仓 status 干净；`rg --files` 看不到树 |
| POSIX `find` / 脚本 `rglob("*.rs")` | **仍会看到树**（它们不读 gitignore）⇒ 必须由 harness 自己过滤 |
| 嵌套树的 `gitdir` / `commondir` | 都在**主仓 `.git` 下**（即 workspace 内）⇒ `git_dirs_outside` 返回空 |
| 内嵌的 workspace `cargo check` | 正常（不把嵌套树当成额外 member） |

**关键推论**：树进了 workspace 写根，`git_dirs_outside` 的两个目录也在写根内 ⇒ **三条 P1 冲突同时消失**：
不需 `for_workspace` 重算写根、不需 `/cd` 重建 `Exec`、不需从 `.git` 指针现算写根。

### 新要解决的问题

- **过滤面（具体要列清）**：`grep` / `find`（`EXCLUDED_DIRS`，`adapters/tools-basic/src/lib.rs:195` 目前只有
  `.git` / `target` / `node_modules` / `dist` / `build` / `.venv`）、`ls`、`read` 路径？
  `scripts/lint-fn-length.py:249` / `lint-fn-name.py:205` / `lint-comments.py:90` 的 `rglob("*.rs")`；
  以及 `git status`（靠 ignore）。
- **主仓写根 = 树也可写**：现在主仓会话写得到树（同一写根）。需要守的「合入只能在主仓做」属**把手不是护栏**
  （`docs/arch/pr-review-workflow/design.md:455`），将来要硬拦靠审批器（属 `dynamic-authorization`）。
- **`.gitignore` 会进提交**（树里改它就污染 PR diff）；`pr-merge` 的 0a 干净检查也受影响。
  **已定（Q12）：用 `.git/info/exclude`**（不进去提交、只作用于本地，正是想要）。
- **`[paths].worktrees` 默认落点**（`crates/ys-config/src/paths.rs:64`）树进仓后不再被用（**Q14**）。
- **仓库自己的 `.yushan/` 已被跟踪**（`.yushan/skills/`）：放 `.yushan/worktree/` 意味着 ignore 要精确到子目录，
  不能把整个 `.yushan/` 忽掉。

### 已定：`worktree remove` 必须连目录一起删、释放空间

用户定：**`worktree remove` 要把对应的 worktree 目录整个删掉，释放空间**（不是只 `git worktree remove` 了事）。

实测（git 2.54，本地）：

| 树的形态 | `git worktree remove <path>` 的结果 |
|---|---|
| 干净树（改动已 commit） | 成功，目录连 `target/`（实测 5 MiB）一起没了，`du` 回 0 |
| 只有**被 ignore** 的 `target/` | 成功删干净（`.gitignore` 里的 `target` 算已忽略，不算脏） |
| 脏树（改了跟踪文件 / 有未跟踪文件） | **拒删**，目录还在（要 `--force`） |
| locked 的树 | 拒删；`--force` 也拒，要 `-f -f` 或先 unlock |

⇒ 要让「释放空间」真的成立，需要：① 默认就带 `--force`（否则树里有 PR 改动文件的 uncommitted
 状态就删不掉，盘一直占着）；② locked 的树要 `-f -f`；③ 兜底：`git worktree remove` 后
  `path` 还在就把目录 `remove_dir_all` 掉，并 `git worktree prune` 清登记。

注：树里的 `target/` 现在是仓库内体积的一部分（以前在 `~/.yushan/worktrees`）；
  `.gitignore` 已经有 `target`，git 不会收，但盘占用会落在仓库目录里。

### 已定：不依赖 pr-review / pr-merge 的现有行为

用户定：**pr-review 的流程后续还要改，不要以它的行为为准**。
⇒ 本需求不以「保住现有两个 skill 的步骤 / 现有 `worktree` 入参在 skill 里的用法」为约束：
  - 「`worktree` 入参退化成只改 cwd」、还是直接去掉，独立于 PR 工作流判断 —— 看 P1 与普通用例（树里跑命令 / 构建）需要什么。
  - `bash_bg` 的 `worktree` 入参、拒绝文案、同错自停、未知参数硬报错 同理：**不因“PR 流程现在这么用”而留**
    也不因“PR 流程现在这么用”而删。
  - 两份 skill 文案（diff 基线禁令 / `code-review` 改内置清单 / 名字分歧先问）仍然做，但它们不绑定
    「流程不改」的前提；改流程时为它们让路。
  - `docs/arch/pr-review-workflow/` 里的既有决策（如「树在主仓外」「合入靠把手不是护栏」）
    **不能当作本需求的设计约束**（它们是那次需求的决定，不随“后续要改”延续）。

## 本轮新核实的事实（追加）

### 2026-12-28 第二轮（arch-validate 后）

**安全复核挖出三条 P0**（机理与实测见 `review.md`）：

- **文件类工具完全不经沙箱**：`read.rs:84` / `write.rs:44` / `edit.rs:919` / `ls.rs:54` /
  `view_image.rs:194` 全是 `workspace.join(path)` 后直接 `tokio::fs`（53 / 14 / 91 / 23 / 17 处），
  `ocr/mod.rs:264` 硬传 `Exec::unsandboxed()`，默认审批器是 `AutoApprove`（`main.rs:1418`）
  ⇒ 模型现在就能写 `~/.zshrc`。这条已在 `docs/TODO.md:21` 挂账，但 P1 说「不得挂待办」⇒ 两份文档矛盾，**以 P1 为准**。
- **`.git` 在写根里，而宿主 `git` 在沙箱外跑**：实测往 `.git/config` 写 `core.fsmonitor`，
  宿主一次 `git worktree add` 就把脚本在沙箱外执行了（`PWNED`）。这一条 `TODO.md` 六项里没有。
- **落点与 `info/exclude` 的软链无校验**：实测 `.yushan/worktree` 换成指向 `/tmp/x` 的软链后，
  `git worktree add` 把树建到 `/tmp/x/pr-3`；`remove_dir_all` 与写 `info/exclude` 同样吃软链。

**“沙箱套在自身”实测不可行**（已试）：macOS 外层已有沙箱时再套一层 `sandbox-exec` 报
`Operation not permitted`；Linux `landlock_restrict_self` 只约束**调用线程**（多线程需 ABI v8 的
`all_threads()`，老内核静默忽略），且一旦施加不可撤 ⇒ `/sandbox on|off` 做不了。

**子进程启动开销实测**（macOS，50 次）：裸起 Rust 二进制 90ms（1.8ms/次）；
套 `sandbox-exec` 330ms（6.6ms/次）。

**其他事实**：
- `ys-seabox` 的 `[[bin]]` 需要 `cli` feature（`default = ["cli"]`）；`scripts/install.sh`
  现在只装 `-p "$BIN"` 一个包（`install.sh:408`），不装 `ys-seabox`。
- `ys-seabox serve` 子命令**尚未实现**（`main.rs:143` 直接 bail）。
- `try_state` 写入路径：模型不能直接触发 harness 的写（`state.toml` / `sessions` / `logs` / `quota`），
  这些是记账不是工具；但 `remember` 工具会写 `~/.yushan/USER.md` 与仓内 `.yushan/memory/MEMORY.md`。

### 2026-12-28 第二轮定案（Q15–Q18）

- [x] **Q15（文件工具怎么进沙箱）**：**搬进子进程**，不写进程内判据。
      `ys-agent` 加隐藏子命令 `__fsop`（建 runtime / 读 config / 连模型**之前**早退，照 `Mode::Version`）；
      主进程用 `ys_seabox::Sandbox::from_config(启动期策略)` + `spawn` 起它。
      文件工具与主进程同 crate，`read`/`edit` 的处理逻辑直接复用。
- [x] **Q16（权限谁判）**：**内核判**（Landlock / Seatbelt），代码里不查权限；主进程也不需要知道策略形状。
      各平台各按自己的机制、不抹平（Linux 规则并集、macOS 后写赢 + 凭据拒）。
- [x] **Q17（harness 自己受不受沙箱）**：**不受**。`ys-agent` 不读写工作区、不执行命令，
      它所有对外动作都是工具（子进程）。套自身实测不可行（见上）。但 **策略文件不进写根**：
      `~/.yushan/config.toml` 不在任何写根里 ⇒ 模型改不了；人敲的命令（`/login`、`/set-web-search`）由 harness 写。
- [x] **Q18（`ys-seabox` 的角色）**：**二进制随 `ys-agent` 一起构建安装，给其他服务用**；
      `ys-agent` 运行时**直接用库**（不 fork 它）—— 这也正是今天的 `Exec` 形状。

## 后续建议

- **Q8–Q14 均已定 —— 可直接进 `arch-design`**（模块：落点改造 + 过滤面 + `remove` 释放；
  权限配置确定点收回启动期；`bash_bg` 入参；拒绝文案；`repeat` 错误签名维度；`test-runner.sh` 回退；
  两份 skill 文案与依赖表）。
- B 线的 `bash_bg` 入参按 Q8 的口径写（只换 cwd，不再建 `Exec`）—— 不能先按旧口径实现再返工。
- 不需要 `prototype`：两处机制（`Exec` 注入、`repeat` 注入链）在仓内都有先例可照抄。
- A 线改的是权限形状（且要改 `/cd` / `/resume` 现有行为）⇒ 事后要回写 `ADR-0097` / `ADR-0100` /
  `docs/arch/session-cwd-switch/` / `docs/arch/pr-review-workflow/`（它们都把「写根随 workspace 重建」当既定）。
- 删除两处后待清理：`Exec::for_workspace`、`git_dirs_outside`、`WorktreePrep::Ready.exec`、
  `sandbox_lost` 注记 —— 它们的存在理由（Q8/Q11）已经消失。
