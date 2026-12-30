# github-issue-driver — 架构设计

> 日期：2026-12-21 ｜ 状态：**设计已定、未实现**
> 前序事实：`docs/goals.md` §1 把「拉 issue → 改 → 测 → 提交 → 回写」列作代码编写与仓库维护场景，能力已齐 ——
> 缺的不是 agent 能力，是**回合之外的一层驱动**。
> 形态先例：`docs/arch/weixin-channel/design.md`（新 app + spawn `ys-agent --json`，`crates/` 零改动）。

---

## 1. 做成什么样子

现在：成员提一个 issue，你手动看、手动改、手动开 PR，或者把任务贴给 agent 再自己收尾。
做完之后：成员按模板提 issue、打上 `agent` 标签；本机定时扫一次（由 cron / launchd 触发，**不是常驻 daemon**），
对每个可处理的 issue 起一棵 worktree、跑一个回合、把结果提交并开成 PR；
你在 GitHub 上看到 PR，审完点 merge。**合入永远是你点的，代码里不写 `gh pr merge`。**

**issue 有两类，走同一条链但不是一个模子**：

| 类型 | 模板 | agent 怎么做 | 什么情况下停下来交给人 |
|---|---|---|---|
| **bug** | `bug.yml` | 定位根因 → 修 → 补测试 → `git commit` | 复现不了、根因在别的仓、需要改契约 |
| **feature** | `feature.yml` | 先按 `docs/extension-points.md` 归类，桶清楚且能在一回合内做完就实现 + 补文档 + `git commit` | 没归类 / 没设计 / 超出单回合 → 标 `needs-design`，**硬做禁止** |

**做完之后新增三件东西**：一个 app（`apps/ys-issue-driver`，子命令 `run` / `status`）、
一份状态文件（`~/.yushan/issues/state.json`）、一个 skill（`~/.yushan/skills/issue-solve/`）。
下面就是它们的实际样子；后面各节都是它的论证。

### 1.1 产物一：成员填的 issue 模板

仓库当前**没有 `.github/`**，需新建两份模板：`.github/ISSUE_TEMPLATE/bug.yml` 与 `feature.yml`。

````yaml
# bug.yml
name: Bug 报告
labels: [bug]
body:
  - type: textarea
    id: what
    attributes:
      label: 实际发生了什么（含复现步骤、报错原文）
    validations: { required: true }
  - type: textarea
    id: expect
    attributes:
      label: 期望行为
    validations: { required: true }
  - type: textarea
    id: where
    attributes:
      label: 涉及的模块 / 文件（不确定可留空）
  - type: textarea
    id: log
    attributes:
      label: debug 日志或 --json 片段（可选）
````

````yaml
# feature.yml
name: 需求 / 新功能
labels: [feature]
body:
  - type: textarea
    id: what
    attributes:
      label: 想要什么（做什么、给谁用、为什么）
    validations: { required: true }
  - type: textarea
    id: usage
    attributes:
      label: 期望用法（一段命令或一个场景，越具体越好）
    validations: { required: true }
  - type: dropdown
    id: bucket
    attributes:
      label: 它落在哪个桶（见 docs/extension-points.md；不确定就选「不确定」）
      options:
        - 不确定
        - Event 消费者（只观察）
        - Tool（模型决定何时调）
        - Follow-up（回合之间追问）
        - 新能力 / 组件（需要设计）
        - 扩展现有实现（改契约 / 多变体）
  - type: textarea
    id: scope
    attributes:
      label: 边界（哪个仓管、不做什么）
  - type: input
    id: design
    attributes:
      label: 已有设计或 ADR 的路径（没有就留空）
  - type: textarea
    id: accept
    attributes:
      label: 验收标准（怎么算做完了）
  - type: checkboxes
    id: allow
    attributes:
      label: 允许
      options:
        - label: 我同意由 agent 自动提交修复或实现 PR，由维护者审核合入
````

**两份模板末尾都有同一个授权 checkbox**（上面 feature.yml 里已写，bug.yml 同形接在末尾）。
驱动端**只处理勾了它并且带 `agent` 标签**的 issue。

两类 issue 的差别决定了驱动器的分支（**kind 决定走哪条路，不靠模型自行判断**）：

| 输入 | 驱动器的动作 |
|---|---|
| `bug` 标签，或缺省 | 直接起回合 |
| `feature`，`bucket` ∈ {Event / Tool / Follow-up / 扩展现有实现} 且 `scope` 明确 | 直接起回合（可做完） |
| `feature`，`bucket` = 不确定 / 新能力 / 需要设计，或 `design` 为空 | **不跑**，标 `needs-design`，敦促先写设计 |
| 任何带 `needs-design` 标签的 issue | 不跑（即使打了 `agent`） |

> 后两行就是「新需求不是 bug-fix」的落地手段：**分类与设计是人的活**，agent 只做已归好类、
> 范围清楚的那部分。人跑完 `arch-explore` / 写完设计后，把路径填进 `design` 字段并加上 `agent` 标签，
> 驱动器就把那份设计粘进提示词再跑。

模板的目的不是礼貌，是让 issue 里**自带 agent 能工作的最小信息**：
bug 要「现象 / 期望 / 位置 / 证据」，feature 要「用途 / 期望用法 / 桶 / 边界 / 验收」。

`CONTRIBUTING.md`「提 Issue / PR」一节补三行：提完勾授权、打 `agent` 标签、PR 出来后由维护者 review；
并加一行：**新功能 issue 先过「哪个桶」填表 —— 填不出桶就标 `needs-design`，agent 不会硬做**。
**成员不做其它事**（不建分支、不写 PR）。

### 1.2 产物二：状态文件

`~/.yushan/issues/state.json`（`0600`，原子写 + `flock` 单实例，形态照 `apps/weixin-channel/src/state.rs`）：

```json
{
  "issues": {
    "3": {
      "kind": "bug",
      "session_id": "1796032087_122161000",
      "worktree": "issue-3",
      "branch": "worktree-issue-3",
      "pr": 12,
      "last_comment_id": 42,
      "phase": "pr-open",
      "updated_at": 1760000000
    },
    "7": {
      "kind": "feature",
      "design": "docs/arch/github-issue-driver/design.md",
      "session_id": "1796033000_555000000",
      "worktree": "issue-7",
      "branch": "worktree-issue-7",
      "phase": "in-progress",
      "updated_at": 1760000000
    }
  }
}
```

- `session_id` 不从本地编造：由子进程 `--json` 首行 `{"type":"session","id":…}` 读回
  （`docs/design-final/headless-worker-contract.md` I3）。
- `kind` 取自 issue 标签（`bug` / `feature`）；**缺标签按 `bug` 处理**。
- `design` 是 `feature` 的设计文档路径（只在 feature 且非空时存在）；驱动器把它粘进提示词。
- `phase` 五态：`new`（首次待跑）/ `in-progress`（回合已起）/ `pr-open`（PR 已开）/
  `needs-design`（新需求缺设计，待人）/ `needs-human`（不可重试失败）。
- 未知键忽略、无版本号（前向兼容）；写盘失败只警告、不改内存。

### 1.3 产物三：驱动器的命令与一次完整往返

```console
$ ys-issue-driver run            # 扫一遍、处理完即退；由 cron / launchd 每 15 分钟触发
$ ys-issue-driver run --max 1    # 一次最多处理 1 个 issue（默认）
$ ys-issue-driver status         # 逐 issue 一行：编号 / 阶段 / 树 / PR / session
```

一次 `run` 对每个命中 issue 走这四步（**`gh` 与 push 在驱动器里跑，agent 不碰**；`git commit` 由 agent 自己在回合内做）：

```
① 筛：gh issue list --label agent --state open --json number,title,body,labels,comments
       过滤掉 phase ∈ {in-progress, pr-open, needs-design, needs-human} 的
       新需求分流：feature 且（bucket 不确定/需要设计 或 design 为空）⇒ 标 needs-design，跳过
② 改：ys-agent worktree create issue-3 --json --channel github -- "/issue-solve 3"
       （已有树 ⇒ worktree attach issue-3 --json --channel github --resume <sid> -- "/issue-solve 3 <新评论>"）
③ 交：git -C <树> status --porcelain 为空 且 有新提交（agent 已 commit）
       ⇒ git -C <树> push origin worktree-issue-3
       ⇒ gh pr create --head worktree-issue-3 --body <驱动生成的摘要>
④ 记：state.json 写 pr 号、phase=pr-open、last_comment_id；给 issue 打 agent:pr-open
```

**请求**（首次与续跑）

```console
$ ys-agent worktree create issue-3 --json --channel github -- "/issue-solve 3"
$ ys-agent worktree attach issue-3 --json --channel github --resume 1796032087_122161000 -- "/issue-solve 3 <评论正文>"
```

`worktree create` 在 `--json` 下**继续跑回合**（`apps/ys-agent/src/main.rs:3412` 的早退分支只在
`Mode::Interactive` 且无终端时命中）；`--resume` 会自动回到会话记录的工作树
（`main.rs:3468` `restore_resume_workspace`）。`--channel github` 写进会话 meta
（`crates/ys-session/src/meta.rs:57`），便于事后按信道筛会话。

**成功回显**（PR 正文由驱动器生成，不含模型自由发挥）

```
PR #12 · 修复 issue #3
- 改了什么：<由驱动器从 git diff --stat 生成>
- 怎么验的：./scripts/par-test.sh 全绿（<用例数> passed）
- 改动范围：<文件列表>
- 文档同步：<改了哪些 docs / ADR / AGENTS.md；写「无」也要写>
- 未决：<若 agent 报告有疑问，原样摘录>
```

`feature` 的 PR 同形，首行是「实现 issue #7」，**多一条「文档同步」**（CONTRIBUTING 要求改代码必须伴随文档：
新增模块要补 `docs/design.md` §12 测试矩阵、决策类改动要有 ADR 末行、已实现要更新 `design-final`）——
驱动器根据 `git diff --name-only` 把改了哪些 docs 列出来，**空的话写「无」并在 PR 正文里标黄**，
供审的人一眼判断。

**失败回显**（退出码三档，`apps/ys-agent/README.md:357`）

| 情形 | 子进程退出码 | 驱动器动作 |
|---|---|---|
| 有产出 | `0` | 继续 ③ |
| 可重试（预算到点 / `NoOutput` / `SIGTERM`） | `75` | 不改 phase、记一行日志，下次 `run` 重来 |
| 不可重试（`Failed` / 启动期早退） | `1` | phase=`needs-human`，issue 打 `needs-human` 标签 |
| 回合成功但没有新提交 | `0` | phase=`needs-human`，附「agent 未改任何文件」 |
| `worktree create` 因分支已存在失败 | — | **改走 `attach`**，不当错误（`worktree.rs:278`） |
| feature 缺设计被分流 | — | 不跑，phase=`needs-design`，issue 打 `needs-design` 标签 |
| feature 改得过大（`git diff --stat` 超阈值） | `0` | 仍 push，但 PR 标题加「[大改，建议先看设计]」 |

### 1.4 你走一遍完整流程

1. 成员提 issue（模板）→ 勾授权 → 你（或成员）打 `agent` 标签。
   - **bug**：直接打 `agent`。
   - **feature**：先看「落在哪个桶」那一栏 —— 桶清楚且范围小，打 `agent`；
     桶不清楚或要新能力，你自己走 `arch-explore` 出一份设计，把路径填进 `design` 字段再打 `agent`。
     （未填设计的新功能会被驱动器标 `needs-design` 而不动它。）
2. 下一次 `ys-issue-driver run`（cron 触发）：建树 → 跑回合 → 提交 → 开 PR。
3. GitHub 自己的通知（邮件 / App）告诉你「有 PR 待审」——**V1 就用它，不额外造通知**。
4. 你打开 PR 看 diff。想改：在 PR 上留评论 → 下一次 `run` 拉到新评论 →
   `worktree attach … --resume` 续同一会话 → 新提交 → 驱动器再 push（PR 自动更新）。
5. **不要了**：关 PR 并去掉 `agent` 标签，驱动器不再碰它。
   **想重来**：删状态里该条并去掉 `agent:pr-open` / `needs-design`。
6. **绕过路径**：PR 的 diff 就是真相；不信任状态文件时可以 `ys-agent worktree list` 看树、`git log` 看提交。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 新 app `apps/ys-issue-driver`，spawn `ys-agent --json` | 照 weixin-channel 的 A′；`apps/ys-agent` 是纯 bin、没有 lib，进程内集成要重构它 |
| **D2** | 触发靠 cron / launchd 调 `run`，**不做 daemon** | weixin-channel ADR 已拒 daemon / 开机自启；无守护进程可运维 |
| **D3** | **push 与 `gh pr create` 在驱动器做**；`git commit` 由 agent 在回合内做 | 「不写 `gh pr merge`」只能由不在模型手里的代码保证；沙箱内 `git commit` 的问题由 seabox 后续解决，本设计不把它当前提 |
| **D4** | 不写 `gh pr merge` | 合入是人的决定；代码里没有那个动作就不可能误触 |
| **D5** | 闸门 = `agent` 标签 + issue 模板的授权 checkbox | 项目硬约束「不做安全，权限归上层」——上层那道门就是标签 |
| **D6** | V1 通知用 GitHub 自己的 PR 通知 | 零成本、零新代码；微信通道通知（`ys-weixin-channel send`）留作 V2 |
| **D7** | 状态落 `~/.yushan/issues/state.json`，独立于 `config.toml` | 同 weixin-channel：凭证/配置与运行态分文件 |
| **D8** | issue 内容由驱动器注入提示词，不指望 agent 调 `gh` | 省一轮工具调用，也把「读 issue」这一步固定在同一处 |
| **D9** | **feature 先分流，缺设计就不跑**（打 `needs-design`） | 本仓 CONTRIBUTING 要求新功能先说清「落在哪个桶」；分类与设计是人的活，不是单回合能补的 |

---

## 2. 模块划分与落点

```mermaid
graph TD
  cron[cron / launchd] --> run[ys-issue-driver run]
  run --> gh[gh CLI<br/>issue list / pr create]
  run --> state[state.json]
  run --> agent[ys-agent --json<br/>worktree create / attach]
  agent --> skill[~/.yushan/skills/issue-solve<br/>改 / 测 / commit]
  run --> git[git push]
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `apps/ys-issue-driver` | 叶子 crate：筛选、驱动回合、push、开 PR、写状态 | 新 | `apps/ys-issue-driver/` |
| 其 `turn/argv.rs` | argv 拼装（照 weixin-channel 同形） | 新 | — |
| 其 `turn/reduce.rs` | 行流 → `TurnOutcome`（会话 id / 终局 / 退出码） | 新 | 照 `apps/weixin-channel/src/turn/reduce.rs` |
| 其 `state.rs` | 原子写 + `0600` + `flock` | 新 | 照 `apps/weixin-channel/src/state.rs:128` |
| `.github/ISSUE_TEMPLATE/bug.yml` | 成员提 issue 的模板 | 新 | 仓根 |
| `.github/ISSUE_TEMPLATE/feature.yml` | 同上 | 新 | 仓根 |
| `~/.yushan/skills/issue-solve/SKILL.md` | 回合内流程：先判 bug / feature，再定位 → 改 → 测 → `git commit`；feature 要同步 docs；**不调 gh、不 push** | 新 | 用户级 skill（不入本仓） |
| `scripts/install.sh` | 加 `issue-driver` 目标 | 改 | `scripts/install.sh` |
| `CONTRIBUTING.md` | 「提 Issue / PR」补三行 | 改 | `CONTRIBUTING.md` |
| `docs/goals.md` | §1 仓库维护那节的回填落点 | 改 | `docs/goals.md` §1 |

**依赖方向**：`apps/ys-issue-driver` 是叶子 crate，只经 argv + stdout 与 agent 耦合，
**`crates/` / `adapters/` / `apps/ys-agent/` 零改动**（与 weixin-channel 相同，`apps/ys-agent` 没有 lib）。
只引 `reqwest` 默认 native-tls，**绝不加 `rustls-tls`**（同 weixin-channel D2）。

---

## 3. 关键数据流

```
cron ─▶ run
        │
        ├─ gh issue list --label agent --state open
        │      │
        │      ├─ 无命中 ─▶ 退出 0
        │      └─ 命中 N 个（截断到 --max，默认 1）
        │            │
        │            ▼
        │      for issue in 命中:
        │          ├─ 读 state.json；phase ∈ {in-progress, pr-open, needs-human} ⇒ 跳过
        │          ├─ 树存在? ── 否 ─▶ ys-agent worktree create issue-<n> --json --channel github -- "<prompt>"
        │          │            └─ 是 ─▶ ys-agent worktree attach issue-<n> --json --channel github --resume <sid> -- "<prompt>"
        │          │                      （create 报分支已存在 ⇒ 改走 attach）
        │          ├─ 子进程退出码:
        │          │     0  ─▶ 继续（agent 已在树内 `git commit`）
        │          │     75 ─▶ 记日志，状态不动（下次重来）
        │          │     1  ─▶ phase=needs-human，issue 打标签，停
        │          ├─ git status --porcelain 非空 或 无新提交 ─▶ phase=needs-human，停
        │          ├─ git push origin worktree-issue-<n>
        │          │     └─ 失败 ─▶ 停（状态保留 in-progress，下次重来）
        │          ├─ gh pr create --head worktree-issue-<n> --body <摘要>
        │          │     └─ 已存在 PR ⇒ 更新描述而不是新建
        │          └─ state.json 写 pr / phase=pr-open / last_comment_id；issue 打 agent:pr-open
        │
        └─ 退出 0（有 issue 失败也退 0；失败进状态与标签，不靠退出码）
```

**提示词怎么给**：驱动器把 issue 标题 + 正文 + 最新评论（截断）拼成一段，作为 `--` 之后的 task 文本；
`"/issue-solve 3"` 这种形态由 `apps/ys-agent/src/skills.rs:362` 的 `expand_invocation` 展开成 skill 正文
（`-p` / `--json` 与 TUI 共用同一套，`main.rs` 的 `raw_and_expanded_task`）。
于是 **issue 原文来自驱动器、流程约束来自 skill**，两者不混。

---

## 4. 不变量与可测性质

每条都能注入 bug 让测试变红。

- **I1 · 只处理闸门内的 issue**：无 `agent` 标签、或模板授权未勾的 issue 一律不碰。
  变异靶：去掉 `--label agent` 过滤 ⇒ 用例红。
- **I1b · feature 缺设计不跑**：`feature` 且（bucket 不确定/需要设计，或 `design` 为空）⇒ 不 spawn，phase=`needs-design`。
  变异靶：去掉分流判断 ⇒ 用例红。
- **I2 · 不写 `gh pr merge`**：驱动器的 argv 拼装面上不存在 `merge` 这个词。
  变异靶：加一条 `gh pr merge` 调用 ⇒ 静态断言红。
- **I3 · 不重复处理**：`phase` 已非 `new` 的 issue 在 `run` 里跳过。
  变异靶：去掉 phase 判断 ⇒ 同一 issue 被跑两次 ⇒ 用例红。
- **I4 · `75` 不算失败**：可重试退出码不改 `phase`、不打 `needs-human`。
  变异靶：把 `75` 归入失败分支 ⇒ 用例红。
- **I5 · 分支已存在 ⇒ attach 而非报错**：`worktree create` 的失败提示区分「分支已存在」与其它
  （`apps/ys-agent/src/worktree.rs:278`）。变异靶：把该失败当致命错 ⇒ 用例红。
- **I6 · 没有新提交不开 PR**：`git status` 不干净或无新提交时停手并标 `needs-human`。
  变异靶：跳过这两项检查 ⇒ 空 PR 用例红。
- **I7 · 状态原子写**：写完不留 `.tmp`；损坏的 state 改名隔离而不覆盖。
  变异靶：`rename` 改成直接覆盖 / 去掉隔离 ⇒ 用例红（照 weixin-channel 的同名不变量）。
- **I8 · 驱动器独占 `gh` 与 push**：驱动器只在 `run` 里调 gh / push；skill 与提示词里不出现 `gh`、不出现 `push`。
  变异靶：把 `gh` 塞进 agent 的提示词路径 ⇒ 用例红。

---

## 5. 成本基线

| 项 | 量级 | 依据 |
|---|---|---|
| 一次 `run`（0 个命中） | 1 次 `gh issue list`，< 1 s | 无模型调用 |
| 每个 issue 一个回合 | 与 `ys-agent --json` 单回合同价 | `docs/design-final/headless-worker-contract.md` |
| 驱动器自身常驻 | **0**（跑完即退） | 不做 daemon（D2） |
| 新增代码 | 估计 ≈ 900–1400 行（含测试） | 对照 weixin-channel 的 2724 行（它是协议客户端更重） |

---

## 6. 分步落地

| 步 | 做什么 | 判定标准 | 规模 |
|---|---|---|---|
| **1** | `.github/ISSUE_TEMPLATE/{bug,feature}.yml` + `CONTRIBUTING.md` 三行 + skill `issue-solve/SKILL.md` | 手工跑一次：`ys-agent worktree create issue-N --json --channel github -- "/issue-solve N"`，bug 能定位、跑绿测试、commit 干净；feature 走完归类→改→文档同步 | 半天，无代码 |
| **2** | `apps/ys-issue-driver` MVP：`run` / `status` + 状态文件 + `install.sh` 目标；写 `context.md` + `design.md` + ADR | 一个真实 issue 从打标签到 PR 开出，全程无人工 | 2–3 天 |
| **3** | 评论回灌（`gh pr view` 游标 → `--resume`）+ 可选微信通知 | 你在 PR 留一条意见，下一次 `run` 后 PR 多出新提交 | 1 天 |

**第 1 步失败就停** —— 卡点会落在 skill 提示词或 `AGENTS.md` 约定上（PR 值不值得看），不是驱动器。

---

## 7. 明确不做

| 不做 | 理由 |
|---|---|
| 常驻 daemon / 开机自启 / 日志轮转 | weixin-channel ADR 的同一结论：属部署不属 runtime；cron 触发 `run` 更省事 |
| `gh pr merge` | 合入是人的动作（D4） |
| GitHub Actions 跑 agent | 模型凭证要进 repo secret，还得在 CI 里装 Rust + agent 二进制 |
| 通用通道抽象 | weixin-channel D4 已判；真加通道时直接 `mod` 复用 `render/` 与 `turn/` |
| `YUSHAN_*` 环境变量 | 已全删；配置进 `~/.yushan/config.toml`（若需调节）的 `[issue_driver]` |
| `task` 文本里的 issue 全文注入 | 只注入标题 + 正文 + 最新评论（截断）——全文每次都进上下文太贵 |

---

## 8. 决策论证

### D1 为什么是新 app 而不是 CI 或进程内

- **CI**：模型凭证要进 repo secret，且要在 runner 上装 Rust 与 agent 二进制；成本与凭证面都更大。
- **进程内**：`apps/ys-agent/` **没有 `lib.rs`**（binary-only），`app_loop::run` 有 20 个参数、
  其中三个把它钉死在 TUI 上。真要进程内跑，前置是把 `Wiring` / `AgentFactory` / `run_single_turn`
  抽成 lib —— 那是重构，不是「加一个 crate」（同 weixin-channel 的实测结论）。
- **新 app + spawn**：两边代价各自最小，且 `crates/` 一行不改。

### D3 为什么 push 与 `gh pr create` 留在驱动器，而 `git commit` 交给 agent

1. **「不准 `gh pr merge`」只能由不在模型手里的代码保证。** 一旦让 agent 调 `gh`，
   「它只开 PR、不 merge」就只是提示词里的一句话；把它放在驱动器的 argv 面上，
   这条约束是**结构性的**（I2 静态断言即可夹住）。
2. **push 是唯一改变远端的动作** —— 本地怎么改、怎么 commit 都是可回退的，
   push 之后的每一笔都会出现在别人的 `git fetch` 里，值得多一道人工可控的闸门。
3. **`git commit` 放回合内**：commit 是开发动作的一部分（要和测试结果一起看），
   agent 自己做完它，驱动器只做「有新提交吗 / 工作区干净吗」的验收。

> 备注：当前沙箱下 worktree 的 `.git` 是指针文件、写根只有 worktree 目录，`git commit` 可能被拒；
> **seabox 后续会解决 git 提交问题，本设计不以此为前提**，也不为它留绕路。

结论：agent 的职责是「读 → 改 → 测 → `git commit`」，驱动器负责「筛 → 起 → 验 → push → 开 PR → 记」。

### D9 为什么 feature 要先分流、缺设计就不跑

bug 与 feature 的**信息完备度不同**：

- **bug 的判定标准是外生的** —— 现象与期望都能从 issue 里读出来，"修没修对"有客观答案；
  agent 缺的只是定位与实现。
- **feature 的判定标准要人先定** —— 本仓的 CONTRIBUTING 要求新功能先说清「落在哪个桶」
  （Event / Tool / Follow-up / 需要设计），且「不归这里管」的会被拒。这些判断是人的活：
  一个没有归类的 feature issue 直接交给 agent，它会**选一个看起来最像的桶硬做**，
  产出的 PR 无论你看不看都是浪费。

所以驱动器的规则是：**先看桶与设计，再看活**。

| feature 的 `bucket` | 驱动器动作 |
|---|---|
| Event / Tool / Follow-up / 扩展现有实现，且 `scope` 明确 | 直接跑（归类已由人做完） |
| 不确定 / 新能力或组件（需要设计）/ `design` 为空 | 不跑，标 `needs-design` |

人补完设计（`arch-explore` → `design.md`，路径填进 issue 的 `design` 字段）后，
驱动器把那份设计**粘进提示词**再跑 —— 于是 agent 拿到的是「已批准的方案 + 要实现的范围」，
而不是一句愿望。

### D5 为什么闸门是标签 + checkbox 而不是自定义权限

`AGENTS.md` 硬约束「不做安全，沙箱、隔离、权限、审批、多租户由上层项目解决」。
在驱动端，闸门就是 GitHub 的标签与 issue 模板 —— 它是 GitHub 已有的权限面，
不需要在 runtime 里造一个新的权限系统。

### D6 为什么 V1 不做主动通知

`gh pr create` 之后 GitHub 本来就会通知 watcher（你是维护者，天然在 watcher 里）。
要手机微信推送时，`apps/weixin-channel` 已有 `send` 子命令与 `outbound::send_text`
（`apps/weixin-channel/src/outbound.rs:32`），但它**只收一个文件路径**（`cmd_send.rs` 的 `USAGE`），
纯文本通知需要新增约 20 行的 `notify` 子命令 —— 放到第 3 步，不阻塞闭环。

---

## 9. 风险

| 风险 | 应对 |
|---|---|
| 一次回合很贵 / 跑飞 | 标签闸门 + 一次 `run` 默认最多 1 个 issue（`--max`，默认 1） |
| 成员在 issue 里写超出范围的需求 | skill 写明：只做 issue 描述的事，超出就停手并在 PR 里写明「未决」 |
| feature issue 没归类就被打了 `agent` | 驱动器先分流：缺设计/桶不明 ⇒ 标 `needs-design` 不跑（D9）+ 提醒维护者补设计 |
| 驱动器中转失败（网络 / 权限变化） | `git push` / `gh pr create` 失败时**不改 phase**，下次 `run` 重来 |
| 树已不在（用户手工删了） | 回到 `create` 路径；分支仍在则走 `attach` 前先 `wt list` 核对 |
| 状态文件与 GitHub 实况漂移 | 状态只作「已处理到哪」的游标；PR 号与分支以 `gh` / `git` 实况为准，可重建 |
