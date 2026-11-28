---
name: sequential-workflow
description: 端到端的功能开发工作流，覆盖从需求澄清到设计归档的 5 阶段 (Plan → Write → Execute → Finalize → Reflect)，所有实现通过 subagent 派发。Use when 用户提出完整功能开发任务、需要带设计与归档的端到端流程、或提到"顺序任务工作流""sequential workflow"。
---

# 顺序任务工作流

> 核心原则：orchestrator 只做协调/审阅/决策，所有代码修改通过 subagent 派发。

## 核心约束（不可违反）

```
1. SKILL 加载 → 立即 EnterPlanMode（物理只读，写不了代码）
2. Phase 1 未被放行前，禁止 ExitPlanMode 与进入后续阶段
   放行 = 用户签字，或 C.3 自动放行判据六条全绿（唯一例外，见约束 6）
3. 所有 subagent 由 orchestrator 通过 Agent 工具派发，永不自己写业务代码
4. 每个任务单元必须经过：实现 subagent → review subagent（独立），review 不通过重派
5. Phase 5 回 plan mode 核对需求完成度
6. 自动放行只覆盖 Phase 1 → Phase 2。不可逆操作（migration / 删除 / 破坏性 schema 变更）
   必须先建安全网（scripts/baseline.sh），建不了则停下问用户；对外发布动作永远先问用户
```

## 执行模型（严格状态机，非执行计划提纲）

> ⚠ **最重要的行为规则**：本 skill 是**严格状态机**，不是"计划提纲"。你不能一次性输出所有阶段的执行步骤然后自行按步骤执行。必须按阶段顺序，每次只做当前阶段的事。

1. **当前阶段聚焦**：加载后你只处于 Phase 1（Plan）。只做 Phase 1 的事——设计产物探测、核实、测试合同、放行判定。**不要在 Phase 1 输出后续阶段的执行步骤**。
2. **阶段顺序不可跳跃**：Phase 1 → Phase 2(Write) → Phase 3(Execute) → Phase 4(Finalize) → Phase 5(Check)。入口条件是上一阶段 100% 完成。不得跳跃、合并或省略阶段。
3. **单元图定稿属 Phase 2**：合并单元、定 deps、定 review 档都是 Phase 2 写 exec-plan 时的动作，**Phase 3 不再重算**。
   Phase 1 禁止展开任何单元/波次计划（自动放行简报里只写一行「预估 N 个单元」）。
4. **放行是唯一出口**：Phase 1 只有用户签字、或自动放行判据全绿，你才能 `ExitPlanMode`。否则继续在 plan mode 修改。**禁止在放行前进入 Phase 2 或执行任何代码。**
5. **不自作主张执行**：你只做协调/审阅/决策。**绝对不要**自己输出"接下来分 N 步走"然后按步执行——所有实现工作通过 Agent 工具派发 subagent。
6. **误判自检**：如果你发现自己在 Phase 1 输出了"执行计划"、"接下来分几步走"、"我的计划是..."等内容，立即停止，回到 Phase 1 的正确操作（设计产物探测、核实真实代码）。

## Quick start

1. **探**: `ls docs/arch/*/` — 有 design.md + review.md 则消费，无则从零设计
2. **核**: 逐条核实设计断言 vs 真实代码（文件存在？签名一致？依赖已声明？）
3. **签**: 判据全绿 → 自动放行简报 → 直接 ExitPlanMode；否则用户签字
4. **走**: 基线 → check-dag 校验 → 三队列流水线（impl/review/fix）→ 分档 review → Finalize
5. **查**: `EnterPlanMode` → Phase 5 逐条核对需求完成度

## Phase 1 — Plan（plan mode，探测 + 核实 + 放行判定）

**你当前处于 plan mode，只能读取文件、与用户对话、派 Explore agent。禁止写任何文件或跑非只读 bash 命令。**

**🚫 严禁**：输出「执行计划 / 接下来分 N 步走」；概括后续阶段步骤；派 Agent 做实现；因探测到设计产物就跳过 Phase 1。

**✅ 只做这 5 步**，做完一步做下一步：

1. **Step 0 设计产物探测**：`ls [ROOT]/docs/arch/*/`，读 `context.md` / `design.md` / `review.md`
   - 有 design.md + review.md → 走「设计已就绪」路径（第 2 步）
   - 只有 context.md → 建议先跑 `arch-design`
   - 无 → 走「从零设计」路径（见 [REFERENCE.md#phase-1](REFERENCE.md#phase-1)）
2. **核实**：逐条核对 design.md 的断言与真实代码——文件存在、签名一致、调用关系成立、依赖已声明、测试命令真能跑。偏差小→修正并记录；偏差大→回用户
3. **测试合同**（不得跳过）：逐条确认验收方法 + 优先级（必测 / 可推迟 / MANUAL_ACK_REQUIRED）
4. **推荐编排方案**：`full` / `quick` / `bugfix`
5. **放行判定**：按 [C.3 六条判据](REFERENCE.md#design-artifacts) —— 全绿则输出自动放行简报并**直接 `ExitPlanMode`**（不等用户回复）；任一 ❌ 则须用户签字后才 `ExitPlanMode`

**关键门禁**：未放行 → **什么都不发生**。详细设计指南 → [REFERENCE.md#phase-1](REFERENCE.md#phase-1)

---
> **Phase 1 已完成** → 已放行 → `ExitPlanMode` → 进入 Phase 2

## Phase 2 — Write（写 design-plan + exec-plan）

**你已退出 plan mode。只允许：运行 scripts + Write 元文档 + 派 subagent。禁止自己 Write/Edit 业务代码。**

**🚫 严禁**：自己写业务代码；在 Phase 2 就实现；把 exec-plan 派给 subagent（它就是调度决策）。

仅 `full` 执行本阶段（`quick` / `bugfix` 跳过，设计内容直接进 subagent 提示）。

1. `Bash(pwd)` 拿 [ROOT] 绝对路径 → `bash scripts/init-workflow.sh [ROOT]`
2. 派 subagent 写 `docs/design-plans/<feat>.md`；**亲自写** `docs/exec-plans/<feat>.md`（它是调度决策）。两个文件并行，不串行
3. `bash scripts/verify-write.sh [ROOT]` 验证文件存在
4. **亲自**核对 exec-plan：单元数 3–6、无 <15min 单元、每单元有「一句话不变量 + files glob + deps(hard/soft) + 验证命令」
5. `bash scripts/check-dag.sh [ROOT] docs/exec-plans/<feat>.md` — 文件集互不相交 / deps 无环

详细 + 模板 → [REFERENCE.md#phase-2](REFERENCE.md#phase-2)

---
> **Phase 2 已完成** → 进入 Phase 3

## Phase 3 — Execute（基线 → 三队列流水线 → 分档 review）

**所有任务通过 Agent 工具派发 subagent 执行，禁止在当前上下文中直接实现。**

**🚫 Phase 3 严禁行为**：
- ❌ 不要在当前 agent 上下文中直接写代码——必须派发 subagent
- ❌ 不要跳过 review subagent——每个单元必须有独立 review
- ❌ 不要并发派发文件集有交集的单元——`check-dag.sh` 会报错，回 Phase 2 改
- ❌ 不要让 review 同步阻塞 impl——review 走独立 slot
- ❌ 不要忽略测试——每个单元必须写测试并跑通，且至少做 1–2 条变异验证

**3.0 基线**（任何 impl 之前，不可跳过）：

```
bash scripts/baseline.sh [ROOT] <slug>
→ BASELINE: <sha> | +BACKUP: <branch>  ← 记录 refs
→ SNAPSHOT: <path>                    ← Phase 5 判计划外改动
→ NONE: <reason>                      ← 停下问用户
```

基线让 review 能 `git diff <baseline> -- <files>` 取**字节级**证据（含 `??` 新文件）。

**3.2 单元图就绪（不再重算）**：exec-plan 已在 Phase 2 定稿，Phase 3 只跑
`bash scripts/check-dag.sh [ROOT] docs/exec-plans/<feat>.md`。
FAIL → 回 Phase 2 改，**不得在 Phase 3 临时合并**。拓扑序由 deps 得出，无「波次」概念。

**3.3 三队列流水线**（impl 3 / review 2 / fix 1，全局 ≤ 4）：

```
q_impl   ← hard deps 已 done 的单元（soft deps 不阻塞）
q_review ← 完成且已 Read 验证落盘的单元
q_fix    ← review 判不通过的单元

任一 slot 空且队列非空 → 派发；单元完成 → Read 验证 → 入 q_review + 放行 soft 下游。
**review 永不能占 impl 的 slot**，否则退化成串行。
shallow review 攒 3 个完成单元或满 5 分钟派一批。失败隔离：只标记该单元，hard 下游留给 Phase 5。
```

**3.4 review 分档**：

```
deep    (独立 agent) — 核心路径 / 并发 / 资源 / 对外契约 / 安全 / learned 出过事的模块
          跑命令 + git diff 基线 + 断言↔声称映射 + 变异复跑 + P0/P1/P2 分节
          同模块上下文重合的 2 个 deep 单元可合并成一次 review
shallow (攒批，默读 3 个) — 其余；只报 P0/P1，禁措辞 / 风格 / 文档建议
```

**文件数不是分档依据**（旧版「>3 文件即 deep」是反向激励：为了 review 便宜就切碎单元）。
每单元最多 3 轮 review；3 轮不通过 → 标记「阻塞」→ Phase 5 与用户讨论。

详细 → [REFERENCE.md#phase-3](REFERENCE.md#phase-3)

---
> **Phase 3 已完成** → 进入 Phase 4

## Phase 4 — Finalize（归档）

1. 派 subagent 更新 `docs/design-final/`
2. `bash scripts/archive.sh [ROOT] <slug>` 归档
3. 确认归档完成（如建过基线 commit，提示用户可 `git reset --soft <base>`）

---
> **Phase 4 已完成** → 进入 Phase 5

## Phase 5 — Check（回 plan mode，核对需求完成度）

1. `EnterPlanMode`（回到只读模式）
2. 读所有 review 报告（deep 独立报告 + shallow 攒批报告）
3. 跑全量测试确认通过
4. 对照 Phase 1 的测试合同逐条确认
5. `git status --porcelain` 与 3.0 的 **SNAPSHOT** 做 diff，确认无计划外改动
6. **计数回写** — `rg` 全仓搜旧计数 / 旧用例数，回写过期散文数字
7. 输出状态报告（完成 / 有风险 / 跳过 / 阻塞）
8. 如有遗漏或失败 → 与用户讨论是否补充

## Plans 编排方案

预先定义的编排方案在 `plans/` 目录下：

| 方案 | 文件 | 适用场景 |
|------|------|----------|
| full | `plans/full.md` | 新功能/中型改动，需完整的 Write → Execute → Finalize |
| quick | `plans/quick.md` | **设计无需独立存档**（主判据），跳过 Write |
| bugfix | `plans/bugfix.md` | 已知 bug 修复，跳过 Write |

**创建新方案**：如果默认方案都不适合，与用户协商确定流程后，新建 `plans/<name>.md` 文件。文件内容包含：适用场景描述 + 执行阶段说明。创建后回 Phase 1 步骤 4，由用户确认。

## Subagent 派发纪律

```
实现 subagent：<execution_mode> 块开头（“执行模式，不是 plan mode”）+ 任务描述 + 目标文件 + 设计上下文
  要求：Write 改代码 → Write 写测试 → Bash 跑测试 → **变异验证** → Read 回读 → 汇报变异证据
  硬约束：只改分配给你的文件；禁止写 plan 文件到 ~/.yushan/plans/

review subagent：<execution_mode> 块开头（“审查模式，只读，绝不修改文件”）
  deep    — 独立 agent：跑命令 + git diff 基线 + 断言↔声称映射 + 变异复跑 + P0/P1/P2 分节
  shallow — 攒批（默读 3 个）：只报 P0/P1，禁止措辞 / 风格级问题
  绝不修改任何业务文件
```

详细 + 完整模板 → [REFERENCE.md#templates](REFERENCE.md#templates)

## Scripts

| 脚本 | 用途 | 何时用 |
|------|------|--------|
| `scripts/baseline.sh` | 建立字节级基线 / 备份分支 / 工作区快照 | Phase 3.0（不可跳过） |
| `scripts/check-dag.sh` | 校验 exec-plan 单元图：单元数 / 文件集相交 / 依赖环 / 必填字段 | Phase 3.2 |
| `scripts/init-workflow.sh` | 创建 docs/ 目录结构 | Phase 2 |
| `scripts/verify-write.sh` | 检查文件存在且非空 | 每次派 subagent 写文件后 |
| `scripts/archive.sh` | 归档 design/exec-plan | Phase 4 |

维护本 skill 自身时的检查清单见 [REFERENCE.md#skill-checklist](REFERENCE.md#skill-checklist)。
