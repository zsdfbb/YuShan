# sequential-workflow — REFERENCE

详细文档。SKILL.md 给"是什么 / 怎么走 / 看哪里"，这里给"每步具体怎么做"。

按需查阅：Phase 1-5 详细流程、跨阶段公约、模板字段含义、防挂策略、反模式表、完整速查。

---

## 跨阶段公约 A: Plan mode 兼容性

<a id="plan-mode"></a>

### 核心事实

plan 模式的限制会从主 agent **传染**给通过 `Agent` 派发的 subagent。subagent 会发现自己的 Write / Edit 工具被禁用，或把内容写到 `~/.yushan/plans/` 而非目标路径。

### 新架构下的规则

本技能的核心设计就是用 plan mode 作为物理保护：

1. **Skill 加载 → 立即 `EnterPlanMode`** — Phase 1 全程在 plan mode 下执行
2. Phase 1（plan mode）：只读探索、对话设计、协商测试合同 — 完全不需要写文件
3. **用户签字同意后 → `ExitPlanMode`** — 再进入 Phase 2-4 执行阶段
4. 执行阶段所有文件写入通过 subagent 完成（主 agent 不直接写代码）
5. **Phase 5 → 再 `EnterPlanMode`** — 只读检查需求完成度

### 为什么这个架构有效

- Phase 1 物理禁止写代码（plan mode 限制）
- 用户不签字就不 ExitPlanMode，强迫达成共识
- ExitPlanMode 后的执行阶段有明确的 SKILL.md 指令约束

### 检测信号（subagent 被 plan mode 传染）

如果某个 subagent 报告无法写文件或路径是 `~/.yushan/plans/`：

- **原因**：subagent 检测到 plan mode 限制（或误判为 plan mode）
- **处理**：主 agent 确认自己已 ExitPlanMode，重新派发 subagent，提示以 `<execution_mode>` 块开头

> **预防**：所有 subagent 派发提示**必须**以 `<execution_mode>` 块开头 — 它是从实战中提炼的"最重要补丁"。

---

## 跨阶段公约 B: 文件写入 subagent 标准模板

<a id="write-template"></a>

Phase 2 / 3.5 / 4.1 / 4.2 都需要派发 subagent 写文件。任何这类派发**必须**遵循以下模板，不再各自发挥。

### B.1 派发前的准备

- 用 `Bash(pwd)` 拿到项目根目录的绝对路径，记为 `[ROOT]`
- 一次性创建目录：`bash scripts/init-workflow.sh [ROOT]`
- 所有目标文件路径用 `[ROOT]/docs/...` 的形式（绝对路径），不要用相对路径
- 把 markdown 内容准备好，作为 subagent 提示中的 `content` 块

### B.2 subagent 提示模板

```
Agent(
  description: "<write-task-slug>",
  subagent_type: "general-purpose",
  prompt: |
    用 Write 工具创建文件 [ROOT]<绝对路径>
    参数:
      - file_path = [ROOT]<绝对路径>
      - content = [以下 markdown 块]

    <content>
    [完整的 markdown 内容]
    </content>

    强制要求:
    1. **必须**真正调用 Write 工具 — 不要把 markdown 当作回复文本返回
    2. 调用后, 用 Read 工具回读一次, 确认内容完整
    3. 在你的回复里报告 Write 是否成功、文件大小

    > **退化分支**: 如果 Write 不可用 (被 plan 模式限制), subagent 明确报告
    > 'Write tool unavailable due to plan mode' 并返回完整 markdown 内容。
    > orchestrator 会重新派发 subagent, 提示以 `<execution_mode>` 块开头。

)
```

### B.3 Orchestrator 验证流程 (派发后必做)

直接用脚本验证（替代手写 Read）：

```bash
bash scripts/verify-write.sh [ROOT] \
  docs/design-plans/<feat>.md \
  docs/exec-plans/<feat>.md
# 退出 0 = 全部 OK, 退出 1 = 任一 MISSING
```

如缺失，按以下分支处理：

```
判定分支:
  a. 全部存在且内容正确 → TaskUpdate 推进
  b. 文件不存在 + subagent 报告 'plan mode 限制' → 重新派发, 提示以 `<execution_mode>` 块开头, 显式声明"执行模式"
  c. 文件不存在 + subagent 没报告限制 → 重新派发, 提示中追加:
     '上次你没有调用 Write 工具, 只是返回了文本。这次必须真的调用 Write 工具。'
  d. 反复失败 (≥ 3 次) → 在 Phase 5 反思里记录 'subagent 文件写入反复失败'
```

> **原则**：永远不要相信 subagent 的返回消息。它描述的是意图，不是实际完成状态。脚本验证是唯一的真相来源 — 这与项目级约定一致（subagent 派发后用 Read 验证实际状态）。

---

## 跨阶段公约 C: 设计产物消费与自动放行

<a id="design-artifacts"></a>

`arch-explore` / `arch-design` / `arch-validate` 会在 `docs/arch/<需求名>/` 下产出 `context.md` / `design.md` / `review.md`。若这些产物已存在，Phase 1 的工作从「重新设计」切换为「核实设计 + 自动放行判定」—— 把省下的时间投入对真实代码的核实。

### C.1 探测（Phase 1 第一步）

```bash
ls -d [ROOT]/docs/arch/*/ 2>/dev/null
```

对每个候选目录读 `context.md` / `design.md` / `review.md`，判定：

| 产物 | 路径 | 处置 |
|------|------|------|
| design.md + review.md 齐全 | 「设计已就绪」 | 走 C.2 核实；Phase 1 不再做 Three-Pass Discovery |
| 仅 context.md | 半成品 | 建议用户先跑 `arch-design`；或经用户同意后走「从零设计」路径 |
| 无 | 从零设计 | 保留原 Three-Pass Discovery 流程（见 [Phase 1](#phase-1)） |

**反误读**：探测到产物 ≠ 可以跳过 Phase 1。它只把 Phase 1 的**工作内容**从「设计」换成「核实」；阶段本身、以及后续 Phase 2-5 一步都不能省。

### C.2 设计核实清单（取代 Three-Pass Discovery）

逐条核对 design.md 的断言与真实代码。**读实现，不读注释、不读文档、不信任设计文档的转述。**

```
[ ] 提到的每个文件路径真实存在             — Read / ls 确认
[ ] 引用的函数/类/接口真实存在, 且签名一致  — grep 符号 → Read 定义, 比对参数与返回类型
[ ] 假设的调用关系成立                     — grep 调用方, 确认谁调谁
[ ] 描述的"现有行为"与实现一致             — 读实现验证
[ ] 新增文件路径不与现有文件冲突            — ls 目标路径
[ ] 引用的依赖已声明                       — package.json / Cargo.toml / go.mod / pyproject.toml
[ ] 测试策略在本项目可执行                  — 测试框架存在, 命令真能跑起来
```

任一不成立 → 记为「设计-现实偏差」：

- 偏差小（路径改名、签名微调）→ orchestrator 直接修正，写入简报的「偏差」一节
- 偏差大（推翻架构决策、暴露未考虑的约束）→ **回落到用户签字路径**，不得自行消化

产出：**核实后的涉及文件清单**（真实路径）+ **偏差清单**。

### C.3 自动放行判据

```
自动放行 checklist（全部 ✅ 才可跳过用户签字）:
[ ] docs/arch/<name>/design.md 存在
[ ] docs/arch/<name>/review.md 存在, 且无红灯、无未决项
[ ] C.2 核实全部通过, 无未解决偏差
[ ] 测试合同每条都有可自动化验收方法 (无 MANUAL_ACK_REQUIRED 阻塞项)
[ ] 不涉及不可逆操作 (无 migration / 删除 / 破坏性 schema 变更)
[ ] 编排方案 (full/quick/bugfix) 无歧义
```

**全绿 → 输出「自动放行简报」后直接 `ExitPlanMode`，不等待用户回复。**

简报格式：

```markdown
## 自动放行简报 — <feature>
- 设计来源: docs/arch/<name>/design.md (+ context.md / review.md)
- 核实结果: 7/7 通过 | 偏差: <无 / 逐条列出>
- 测试合同: N 条 (全部可自动化)
- 编排方案: full | quick | bugfix
- 执行单元: 预估 N 个（3–6），最大并行 3
- **跳过签字依据**: 上述 6 条判据全绿。如需干预请现在打断。
```

**任一 ❌ → 回落到用户签字路径**（[Phase 1](#phase-1) 步骤 7）。

### C.4 反滥用条款

- 自动放行**只覆盖 Phase 1 → Phase 2 的转换**。不免除 Phase 3 的不可逆操作门禁（见 [3.0](#phase-3-baseline)），不免除 Phase 5。
- 简报必须显式写出跳过签字的依据，让用户可事后审计、可打断。
- **若你发现自己用自动放行来回避 C.2 的设计核实本身 —— 立即停止，回到用户签字路径。**
- 任一判据说不清 → 按 ❌ 处理，走签字路径。宁慢勿错。

---

## Phase 1: Plan（需求澄清与设计）

<a id="phase-1"></a>

**执行模式**：plan mode（只读）。当前 agent 直接执行。纯对话、探索、设计，不写文件。

### 两条路径

Phase 1 第一步永远是 **Step 0 设计产物探测**（公约 C.1）：

- **检测到 design.md + review.md** → 走「设计已就绪」路径：Step 1' 核实（C.2）→ Step 7.5 测试合同 → Step 7.6 自动放行判据。**跳过下面的 Three-Pass Discovery。**
- **未检测到** → 走「从零设计」路径：下面的 Step 1-7 全流程，最后按 Step 7 由用户签字放行。

### Step 0: 设计产物探测

见 [公约 C.1](#design-artifacts)。先做这一步，再决定下面走哪条路。

### 核心方法：三轮文件发现 (Three-Pass Discovery)

> **仅用于「从零设计」路径。** 若已消费 arch-* 产物，本方法论由 C.2 核实清单取代。

```
Pass 1: Seed      → 从需求关键词出发，并行搜索所有匹配的源码、测试、配置
Pass 2: Expand    → 沿依赖链（import/引用）双向扩展，补全文件树
Pass 3: Verify    → 对照完整性清单确认无遗漏
```

最终产出完整的 **涉及文件清单**，供 Phase 2 填充 design-plan / exec-plan。

### 流程

#### Step 1: 收集需求与关键词提取

1.1 询问用户：
- 要解决什么问题 / 构建什么功能？
- 涉及哪些文件 / 模块？
- 约束、偏好、期望的验收标准？
- **测试策略**：
  - 是否有现有测试框架 / 测试规范？
  - 期望的测试方式（单元测试 / 集成测试 / E2E / 手动验证）？
  - 是否需要 TDD（测试先行）？
  - 验收标准中哪些可自动化验证？

1.2 **提取搜索关键词**（在对话中同步整理，不必额外提问）：
- **功能/模块名称**: 中文名、英文名、驼峰、下划线、短横线各变体
- **实体/数据模型名称**: 涉及的 domain model、DTO、schema 名称
- **行为动词**: 验收标准中可映射到代码动作的关键词（如「导出」「同步」「验证」）
- **技术栈关键词**: 框架名、库名、协议名
- **已有线索**: 用户提到的具体文件路径、模块名、函数名

#### Step 2: Seed Pass — 并行种子搜索

根据 Step 1 的关键词，**同时启动 2-3 个 Explore agent** 并行搜索。

每个 agent 使用以下通用的 **Search checklist** 作为指令模板：

```
根据关键词 `[关键词列表]`，在项目中搜索以下类别的文件：

1. **源码匹配**: `grep -rn` 关键词在源码中的出现位置；`find . -name '*关键词*'` 按文件名匹配
2. **测试文件**: 搜索 `test_*关键词*`、`*关键词*_test`、`*关键词*.spec.*`、`*关键词*.test.*`
3. **类型定义**: 搜索 schema / type / interface / model / dto / proto 等类型定义文件
4. **配置/注册**: 搜索配置文件（yaml/json/toml/env）、依赖注入注册、路由注册、中间件注册
5. **入口文件**: API handler、controller、CLI command、事件订阅者等入口文件
6. **数据库变更**: migration 文件、seed 文件、DDL 脚本
7. **文档**: 文件名或内容包含关键词的 markdown / adoc 文档

对每个找到的文件，标注：文件路径、匹配原因（关键词 / 文件模式 / 类型）。
```

**agent 分工建议**（非强制，视项目复杂度调整）：

| Agent | 搜索重点 | 方法 |
|-------|---------|------|
| Agent A: 源码匹配 | 关键词在源码中的直接出现 | grep / find / ripgrep |
| Agent B: 测试与配置 | 测试文件、配置文件、注册入口 | grep 测试文件模式、搜索 config/ 目录 |
| Agent C: 模式参考 | 相邻模块的类似实现、命名空间相近的文件 | 搜索同目录下的兄弟模块、搜索同级命名空间 |

**产出**: 初始文件列表，按「源码/测试/配置/文档」分类。

#### Step 3: Expand Pass — 依赖扩展

基于 Seed Pass 的文件列表，做双向依赖追踪：

3.1 **向上追踪**（找依赖）：对每个源文件，读取其 import / require / use 声明，找到被依赖的模块文件
3.2 **向下追踪**（找引用）：`grep -rn` 这些文件中的导出符号（函数名、类名、变量名），找到所有调用者
3.3 **补充覆盖**：将新发现的依赖文件加入清单，重复追踪直到不再发现新文件（或达到合理的深度，通常 2-3 层依赖链）

启动 1-2 个 Explore agent 执行上述追踪：

```
基于以下初始文件列表，做依赖扩展：
[初始文件列表]

对每个文件：
1. 读取 import/require/use 声明 → 找出被依赖模块的实际路径
2. grep 文件中导出的符号 → 找出项目中引用了这些符号的文件
3. 将新发现的文件加入清单，继续追踪（最多 2 层）
4. 标注新增文件的「引入原因」（如：被 A.py import / 引用了 B.py 的 exportXX 函数）
```

#### Step 4: Verify Pass — 完整性验证

```
完整性检查清单:
[ ] 用户提到的所有文件/模块已列入
[ ] 所有相关源文件已列入（内容含关键词 + 依赖链上的文件）
[ ] 对应的测试文件已列入（单元测试 + 集成测试 + E2E）
[ ] 类型定义 / schema / model 文件已列入
[ ] 配置文件 / 注册文件 / 路由文件已列入
[ ] 数据库 migration / seed 文件已列入
[ ] 相关文档已列入
[ ] 未引入无关联的无关文件
```

如有遗漏 → 补充搜索，标记为 found。如文件过多（>20）→ 与用户确认范围是否需要裁剪。

#### Step 5: 提出方案

给出 1-2 个可选方案，说明利弊和架构决策（数据流、接口变更）。「涉及文件」列表基于上述三轮发现的完整结果。

#### Step 6: 确认范围

与用户确认：设计思路、完整文件列表、关键决策、验收标准、潜在风险。

#### Step 7: 确定波及文档

列出 `docs/design-final/` 下描述受影响模块的最终设计文档。同时识别其他可能受影响的文档（README、API 文档、变更日志等）。

#### Step 7.5: 测试合同协商（必须完成，不得跳过）

在进入 Phase 2 之前，orchestrator 必须主动与用户起草并签字**测试合同**——这是 Phase 3 review subagent 的执行依据。

**强制动作**：

1. 把 Phase 1 收集到的需求逐条列出（用序号 N1, N2, N3...）

2. 对每条需求起草**一条验收方法**：
   - **自动验收**：用什么命令（pytest / curl / 日志 grep / node -e 等）、跑哪条命令、判通过的信号是什么（具体到 "返回 200" / "包含 'success'" / "passed 5/5"）
   - **手动验收**：需要看 / 点 / 体验什么、验收 checklist 长什么样

3. **优先级三档**（用于 review 不通过时的重派纪律）：
   - **必测** —— 核心路径、对外契约、复杂逻辑。review 不通过 = 必须重派到通过
   - **可推迟** —— 边缘情况、错误处理。review 不通过 = 报告里标注，由用户决定
   - **MANUAL_ACK_REQUIRED** —— 无法自动化（如 staging 真实告警）。由用户在 Phase 4 报告里人工勾选

4. 与用户逐项确认 / 修订 / 签字（"OK 这条就这么验"）

5. 把确认结果**原样**写入 design-plan「测试策略」节，格式见 2.2 design-plan 模板

**绝对禁止**：
- 跳过此步直接进入 Phase 2。即使是 1 行的小任务，也至少要 1 条消息向用户简述"我会用什么方式验证 X"，得到 OK 再走。
- subagent 自行决定验证方式——subagent 在 Phase 1 不参与协商（Phase 1 由 orchestrator 直接执行）。
- 验收方法用模糊语言（如"测试一下"）——必须具体到可执行的命令或操作。

> **「设计已就绪」路径的简化**：合同条目直接派生自 `context.md` 的「关键场景 / 异常场景」+ `review.md` 的改进建议，一条场景一条验收条款，不必从零起草。

#### Step 7.6: 自动放行判定

按 [公约 C.3](#design-artifacts) 的 6 条判据逐条判定：

- **全绿** → 输出「自动放行简报」→ 直接 `ExitPlanMode`，**不等待用户回复**
- **任一 ❌** → 回到 Step 7 的用户签字路径

> 从零设计路径（未消费 arch-* 产物）判据天然含 ❌（第 1 条不满足），必然走签字路径 —— 这是预期的。

#### Step 7: 用户签字（回落路径）

用户明确同意设计方案 + 测试合同 + 编排方案后，才 `ExitPlanMode`。

### 产出物

1. 达成共识的设计决策
2. **完整的涉及文件清单**（含路径、类型、引入关系），作为 Phase 2 的输入
3. **验证策略**（写入 design-plan 「测试策略」节）—— 经用户签字，或经 Step 7.6 自动放行判据确认

---

## Phase 2: Write（写入计划文档）

<a id="phase-2"></a>

> **进入 Phase 2 前**：确认已 `ExitPlanMode`。如仍在 plan 模式，先退出再派 subagent。

当前 agent 编排内容，然后写入文件。**exec-plan 由 orchestrator 亲自写**（它是调度决策），design-plan 可以派 subagent 写——两者并行。

### 2.1 统一写入流程

派发前准备：
- `Bash(pwd)` 拿项目根绝对路径，记为 `[ROOT]`
- `bash scripts/init-workflow.sh [ROOT]` 创建目录
- 按 2.2 / 2.3 模板填好 design-plan / exec-plan 完整内容

**两个文件并行（一个 subagent，两个 Write）**：不要先派一个写完再派另一个，两份文档互不依赖，串行只是白等一轮。

```
Agent(
  description: "write-plan-docs",
  subagent_type: "general-purpose",
  prompt: |
    用 Write 工具创建以下文件 (项目根为 [ROOT]):

    [若 design-plan 委派给 subagent:]
    1. [ROOT]/docs/design-plans/YYYY-MM-DD-<feature>.md
       content = [完整的 design-plan markdown — 见 2.2 模板]

    强制要求:
    - 必须**真正调用 Write 工具**, 不是返回 markdown 文本
    - 每次 Write 后用 Read 回读一次, 确认内容完整
    - 在回复中报告: 每个文件的 Write 是否成功、文件大小
    - 如果 Write 不可用 (被 plan mode 限制), 明确报告并返回完整 markdown
)

// 同时，不等待上面完成：
Write([ROOT]/docs/exec-plans/YYYY-MM-DD-<feature>.md, <exec-plan 内容>)
```

> **为什么 exec-plan 不派发**：exec-plan 的内容就是「选哪些文件成一个单元、谁依赖谁、给什么 review 档」——
> 这些判断全在 orchestrator 自己的上下文里。交给 subagent 写需要先把全部决策再冗成一段 prompt（比直接写还长），
> 而且写回的文件还得亲自校验一遍。旧版 SKILL/REFERENCE 往返地自相矛盾，现统一为：**exec-plan 亲自写**。

### 2.1.1 Orchestrator 验证 (派发后必做)

直接用脚本：

```bash
bash scripts/verify-write.sh [ROOT] \
  docs/design-plans/<feat>.md \
  docs/exec-plans/<feat>.md
```

判定分支按公约 B.3，缺失则按 a/b/c/d 退化处理。

### 2.2 design-plan 模板

`docs/design-plans/YYYY-MM-DD-<feature>.md`：

```markdown
# [功能名称] 设计计划

## 背景
- 当前状态 / 问题描述
- 为什么需要这个变更

## 设计
- 整体方案
- 架构决策（方案选择及理由）
- 数据流 / 接口变更

## 涉及文件
- 新增: `path/to/new.py`
- 修改: `path/to/existing.py`
- 删除: `path/to/old.py`

## 测试策略

### 测试合同（Phase 3 审查依据）

> 每条需求一条验收条款。Phase 3 review subagent 按本节逐条跑命令 / 核对输出。
> 合同由用户签字确认，或经 [公约 C.3](#design-artifacts) 的自动放行判据确认。

#### N1: [需求简述]
- **验收方法**: `[具体命令或操作]` — 期望 `[具体输出或现象]`
- **优先级**: 必测 / 可推迟 / MANUAL_ACK_REQUIRED
- **验收人**: review subagent / 用户

#### N2: [需求简述]
- **验收方法**: ...
- **优先级**: ...

### 测试框架与命令
- 单元测试: `pytest tests/...`
- 集成测试: `pytest tests/integration/...`
- 类型检查: `mypy path/...`
- Lint: `ruff check path/...`

## 波及文档
<!-- 本变更可能影响到的 docs/design-final/ 下最终设计文档。Phase 4 据此逐项确认更新。如无需更新已有文档则标记「无」 -->
- `docs/design-final/architecture.md`
- `docs/design-final/api.md`

## 风险与注意事项
```

### 2.3 exec-plan 模板

`docs/exec-plans/YYYY-MM-DD-<feature>.md`：

```markdown
# [功能名称] 执行计划

> **本文件是调度图，不是任务提纲。** 执行单元（unit）由 Phase 2 定稿，Phase 3 直接消费，
> **不再重新合并、不再重算波次**。
> 单元 = 一个可独立验证的**不变量 / 契约**（一组改动 + 让它变绿的那组测试），不是「一个目录」。

## 上下文引用

参考设计计划：`docs/design-plans/YYYY-MM-DD-<feature>.md`

## 接口冻结（soft 依赖的前提）

> soft 依赖不阻塞派发，前提是这里列出的签名在 Phase 3 期间**不再变更**。
> 没有这一节 → 所有依赖都必须按 hard 处理，依赖链退化为串行。

- `class SlackNotifier.send(event: Event) -> Result` — 签名与 Event 字段已定稿
- CLI `--resume[=<id>]` — 参数名与语义已定稿

## 基线

- **基线 ref**: `<Phase 3 开始时由 scripts/baseline.sh 填写>`
- **工作区快照**: `<baseline.sh 同时输出的 git status --porcelain 快照路径>`
- 用途: review 执行 `git diff <基线 ref> -- <files>` 取字节级证据（含 `??` 新文件）；
  Phase 5 用快照 diff 判定「有无计划外改动」

## 执行单元一览

> 单元数目标 **3–6 个**（工作量 <45 分钟时 2 个即可）。
> `deps` 语法：`U1(hard)` = 必须等 U1 的文件落地；`U1(soft)` = 只需 U1 的接口，不阻塞派发。
> `weight`：S≈8min / M≈20min / L≈35min。**低于 15 分钟的单元必须合并进邻居**。

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | webhook 缺失时降级 stdout 且不中断部署 | `src/services/slack*`, `tests/services/test_slack*` | — | M | deep |
| U2 | 部署失败时 lifecycle hook 发出一次告警 | `src/ci/runner.py`, `tests/integration/test_deploy*` | U1(soft) | S | shallow |
| U3 | 配置项文档与环境样例同步 | `.env.example`, `README.md` | — | S | shallow |

## 单元详情

### U1 — webhook 缺失时降级 stdout 且不中断部署  [deep]
- **涉及文件**:
  - `src/services/slack_notifier.py` (新建, ~80 行)
  - `src/services/__init__.py` (修改, 导出)
  - `tests/services/test_slack_notifier.py` (新建, ~150 行)
- **测试场景**: 正常路径 / 5xx 指数退避重试 / URL 缺失降级 / 4xx 不重试
- **验证命令**（review 与 Phase 5 共用）:
  - `pytest tests/services/test_slack_notifier.py -v` — 期望 12+ passed
  - `mypy src/services/slack_notifier.py` — 期望 No issues
  - `ruff check src/services/ slack_notifier.py` — 期望 All checks passed
- **变异要求**（关键不变量，实现 subagent 必做）：删掉 URL 缺失时的降级分支 → 降级用例必须变红
- **MANUAL_ACK_REQUIRED**（仅当需用户人工验收时填写，Phase 4 报告须原样保留、由用户勾选）:
  - [ ] 在 staging 触发失败部署，确认 Slack 收到告警

### U2 — 部署失败时 lifecycle hook 发出一次告警  [shallow]
- **涉及文件**: `src/ci/runner.py` (修改), `tests/integration/test_deploy_with_slack.py` (新建, ~80 行)
- **测试场景**: 失败时调用 notifier；成功时不发；现有 CI 测试无回归
- **验证命令**:
  - `pytest tests/integration/test_deploy_with_slack.py tests/ci/test_runner.py -v` — 期望全过
- **deps 理由**: `U1(soft)` — 只 import `SlackNotifier`，签名已在「接口冻结」节定稿，可直接开工

## 验证清单
- [ ] 每个单元的不变量都有对应用例，且用例能因该不变量被破坏而变红
- [ ] 运行 `pytest tests/related/` — 通过
- [ ] `bash scripts/check-dag.sh [ROOT] docs/exec-plans/<feat>.md` — 单元文件集互不相交
```

#### EXEC-PLAN VALIDATION（Phase 2 写完必做）

exec-plan 由 orchestrator **亲自**写（调度决策本身就是 orchestrator 的职责，见 [3.8 Orchestrator Write 红线](#phase-3)），
写完必须自查以下项：

- [ ] **单元数在 3–6 之间**（工作量 <45 分钟时允许 2 个）。超过 6 个 → 合并，不得进入 Phase 3
- [ ] **没有 weight < 15 分钟的单元** —— 固定开销（冷启动 ~4min × 2）会吃掉全部并发收益
- [ ] 每个单元有 **一句话不变量描述**；描述不出来 → 说明是「按目录切」而非「按一致性切」，重切
- [ ] 每个单元有 `deps`（无依赖写 `—`），且 hard/soft 标注正确
- [ ] 每个单元有 `files` glob **和**具体文件清单
- [ ] 每个单元有可执行的 `验证命令`（不是「跑一下测试」这种空话）
- [ ] 标记 deep 的单元，至少有一条**变异要求**
- [ ] soft 依赖指向的接口，全部列在「接口冻结」节
- [ ] `bash scripts/check-dag.sh [ROOT] docs/exec-plans/<feat>.md` 通过（文件集互不相交）
- [ ] 没有「跑全量测试」这类纯串行收尾单元（那是 3.6 / Phase 5 的事）

任一不满足 → exec-plan 视为不通过 → orchestrator 亲自修，**不得**进入 Phase 3。

**切分原则（合并优先，拆分举证）**：

```
R0  单元的单位是「可独立验证的不变量 / 契约」，不是目录。
    目录只是它碰巧落的位置。

尺  单元预算：预估 15–30 分钟。
    < 15 分钟 → 必须合并进相邻单元；> 30 分钟 → 靠阶段汇报保活（见 3.5），不靠切碎

N   目标单元数 3–6。并发上限就是 3，拆更多只会排队 + 叠加固定开销

S   允许拆分，仅当满足其一（否则合并）：
    S1 存在 hard 依赖，且拆开能让下游提前 ≥10 分钟开工
    S2 两切片风险档不同，合并会让 deep 扩散到无收益范围
    S3 两切片文件集完全不相交 且 无共享状态 且 各自 >20 分钟

M1  impl 与其测试是同一单元的两个条目，不占独立编号
M2  跨模块的一致性改动（字段改名、波及面枚举）必须是一个单元 —
    切碎会让「改全了没有」无人负责，历史上漏文件与文档计数漂移均源于此
```

完整填好的样例见 [EXAMPLES.md](EXAMPLES.md#design-plan) / [EXAMPLES.md#exec-plan](EXAMPLES.md#exec-plan)。

---

### 2.4 为什么必须先写 plan 才派 Phase 3 (subagent plan-first 防御)

Phase 3 的 subagent 收到"实现 X"这类多文件任务时, 有 reflex 倾向"先写 plan 再 execute" — 这是合理工程习惯, 但在 sequential-workflow 框架下会出问题 (subagent 把 plan 写到 `~/.yushan/plans/`, 而不是直接执行)。

**防御机制**: Phase 2 必须把 `design-plan` 和 `exec-plan` 落到 `docs/`（**谁写不是重点** —— exec-plan 由 orchestrator 亲自写、design-plan 可派发，见 [2.1](#phase-2)），**Phase 3 派 subagent 时 prompt 显式指明"读这两个文件作为唯一依据"**。这样 subagent 收到任务时已经有 Read 入口, 不会"自己规划"。

注意这条与「禁止 orchestrator 写业务代码」不冲突: 落盘的是**计划文档**（workflow 自身产物），不是实现。真正的约束是「计划必须先存在，再派实现」。

证据: 跑该 workflow 时, 不指明 plan 路径会导致 subagent 自己规划, 加上 `<execution_mode>` 块 + plan 路径后立即成功。

> `quick` / `bugfix` 方案跳过 Phase 2、没有 plan 文件 —— 此时必须把单元不变量与验证命令**完整写进** subagent 提示的 `<task>` / `<verification>` 块，
> 否则上述防御失效，subagent 会退回"自己规划"。

---

## Phase 3: Execute（基线 → 三队列流水线 → 分档 review）

<a id="phase-3"></a>

> **CRITICAL**: 每个任务单元 **MUST** 通过 Agent tool 派发独立 subagent（`subagent_type="general-purpose"`）执行。
> 禁止在当前 agent 上下文中直接实现任何任务。
>
> **Why subagent**: 干净上下文边界 → 防止上下文污染 → 每个单元聚焦单一目标 → 更容易 review。

### 3.0 基线与安全网（任何 impl 之前）

<a id="phase-3-baseline"></a>

```bash
bash scripts/baseline.sh [ROOT] <slug>
```

| 输出 | 含义 | orchestrator 动作 |
|------|------|------------------|
| `BASELINE: <sha>` | 基线已建立 | 记录该 ref，继续 |
| `BASELINE: <sha>` + `BACKUP: <branch>` | 工作区原本不干净；已提交基线 + 存备份分支 | 记录两个 ref，继续 |
| `SNAPSHOT: <path>` | 已存 `git status --porcelain` 快照 | 记下路径，Phase 5 直接 diff 它判定计划外改动 |
| `NONE: <reason>` | 无法建立安全网 | **停下，问用户**，不得继续 |

基线 ref 的用途：review subagent 用 `git diff <baseline> -- <files>` 拿到**字节级**证据 — 包括 git 中显示为 `??` 的新文件。这直接解决 2026-09-17 反思中「未跟踪文件无法做字节基线比对」的问题。

工作区快照的用途：Phase 5 用 `git status --porcelain` 与快照做 diff，一眼看出「哪些是本次改动、哪些是原本就有的脏文件」，不再靠人眼逐条比对。

**不可逆操作门禁**：若某单元涉及 migration / `rm` / `DROP` / 破坏性 schema 变更 / force push / 外部写调用，派发前**额外**备份目标（导出 schema、拷贝待删文件）。备份建不了 → 停下问用户。**对外发布动作（push / 部署 / 发消息）始终先问用户**，不受自动放行影响。

### 3.1 执行前检查清单

- [ ] 已读取 `design-plan` 和 `exec-plan`
- [ ] 基线已建立（3.0），记录 baseline ref + 工作区快照路径
- [ ] `bash scripts/check-dag.sh [ROOT] docs/exec-plans/<feat>.md` 通过
- [ ] **确认将使用 Agent subagent 执行每个单元（非直接实现）**

### 3.2 单元图就绪（**不再重算**）

> **Phase 3 不做任何重规划。** exec-plan 在 Phase 2 已经定稿了单元、deps、weight、review 档。
> Phase 3 只做两件事：结构校验（脚本）+ 拓扑排序（机器可算，不需要判断）。
>
> 历史教训：旧版这里要「重新合并 → 划波次 → 回填波次表」，等于同一份调度决策做两次，
> 第二次靠人眼读文件集求交集 —— 2026-09-22 的「漏判一整个文件」就发生在这个环节。

```bash
bash scripts/check-dag.sh [ROOT] docs/exec-plans/<feat>.md
```

```
PASS   — 单元数 3–6，无 <15min 单元，文件集互不相交，deps 无环
FAIL:<原因>  — 停下，回 Phase 2 改 exec-plan（不得在 Phase 3 临时合并）
WARN   — 单元数 >6 或 有 <15min 单元：可继续，但 Phase 5 必须写入 learned/
```

拓扑序由 deps 直接得出，**不需要「波次」这个概念**。ready-set 调度会自然涌现等价顺序。

### 3.3 三队列流水线调度

> 旧版只有 impl 一个 ready-set，review **同步阻塞**在关键路径上 —— n 个单元就要串行叠加 n 次 review 墙钟。
> 现在 review 走旁路队列，n 个单元的 review 时间被 impl 掩盖。

```
q_impl   | slot 3 | 单元 | 所有 hard deps 已 done            ← 入队：初始 + 某单元 done 时放行其 soft 下游
q_review | slot 2 | 已完成但未 review 的单元                    ← 入队：单元完成且 Read 验证落盘之后
q_fix    | slot 1 | review 判不通过的单元                      ← 入队：review 返回「不通过」

**全局同时在途上限 = 4**（各队列内部上限之和 6 是上限，但不能同时跑满）
  实际派发时：min(各队列空闲 slot, 4 - 当前 inflight)
  优先给 q_impl —— 它才是真正在推进的工作量

loop:
  任一 slot 空 且 对应队列非空 且 inflight < 4 → 派发（选文件集互不相交的若干项）
  单元完成 → Read 验证真实落盘（不信任返回消息）
           → 同时：① 入 q_review  ② 放行其 soft 下游到 q_impl  ③ 若 hard 下游全部满足也放行
  review 完成 → 通过：记 done（其 hard 下游入队）；不通过：入 q_fix（最多 3 轮）
  三队列均空 且 无 inflight → 退出（失败/阻塞单元汇总给 Phase 5）
```

**关键点**：

- **review 永不能占用 impl 的 slot**，反之亦然 —— 否则退化成串行
- **soft 依赖不阻塞**：`U1(soft)` 的下游在 U1 完成前就能开工，靠「接口冻结」节保证签名不跳
- **hard 依赖的放行看「文件落盘 + 验证通过」，不看「review 通过」** —— review 是质量关口，不是下游的开工门槛
- **全局上限 4 而不是 6**：并发太多会互相踩到瞬时的测试红（多个 agent 在彼此编辑中途跑套件），
  排查成本高于并行收益。另外 4 个也是本仓实测能稳定跑满的并发度

#### shallow review 的攒批

shallow 单元**不继承「按波」概念**，改为 **accumulate 触发**：攒满 3 个完成的 shallow 单元，或距上一个 shallow review 满 5 分钟，就派一批。
若收尾时不足 3 个，最后一批直接带走。

#### 并发与重派纪律

- **并发上限**：q_impl 3 / q_review 2 / q_fix 1，**全局同时在途 ≤ 4**。任一队列的 slot 独立算，但总和受限
- **失败隔离**：某单元失败/中断 → 只标记该单元，其他队列不受影响；其 hard 下游保持阻塞，进入 Phase 5
- **重派纪律**：同一单元最多 3 轮。重派前先读 review 报告，把意见附进新的实现 subagent 提示。3 轮后仍不通过 → 标记「阻塞」→ Phase 5 与用户讨论

### 3.4 Review 分档

每个单元先定档，再决定 review 方式。**档位在 Phase 2 写 exec-plan 时已经定好**，Phase 3 不重判。

#### 风险分档规则（满足任一即为 `deep`）

- 触及核心路径（被多模块调用 / 在关键数据流上）
- 并发 / 锁 / 异步 / 资源生命周期
- 对外契约（API、序列化格式、CLI 参数、DB schema）
- 安全相关（鉴权、输入校验、密钥处理）
- 在 Phase 1 被标记为高风险的模块，或 `learned/` 里出过事的模块

> **文件数不是分档依据。** 旧版的「单元 > 3 文件 → deep」是个反向激励：
> 想让 review 变便宜，唯一手段就是把单元切碎到 ≤3 文件，结果 subagent 数量激增。
> 文件数只用于判断**要不要拆单元**，不用来判断 review 该多严。

**允许合并 review**：同模块、上下文高度重合的 2 个 deep 单元，可以合并成一次 review ——
两次冷启动的开销远大于一次多读一个单元。

#### deep — 独立 review subagent

用 [review subagent 模板](#templates)，并追加硬要求：

- 必须实际跑命令，不只看代码
- 必须 `git diff <baseline> -- <files>` 对照基线，确认无计划外改动
- 测试合同逐条核对
- **断言↔声称映射（固定检查项，不得省）**：对本单元新增/改动的**每个用例**，写出「它声称验证什么」
  与「承载该声称的断言」，并回答「删掉 fixture 里哪个前提，这条断言仍会通过？」答不出 ⇒ 判 P1
- **变异要求结清**：exec-plan 单元详情里列的每条变异要求，确认已做且有红/绿证据；
  实现 subagent 自称做过**不算**，review 必须复跑
- 问题清单按 **P0 / P1 / P2 分节**；P3 措辞级问题**仅在无 P0/P1 时**才允许列出

#### shallow — 攒批 review

一个 subagent 审查一批（默读 3 个）非 deep 单元（模板见 [shallow review 模板](#templates-shallow)）：

- 对每个单元跑其验证命令并确认通过
- **只报 P0/P1**（功能错误 / 数据损坏 / 契约破坏）
- 输出一张表：`单元 | 命令 | 结果 | 判定`
- **禁止**把措辞、风格、文档建议写进报告 — 那类合并成一行「可选建议」带过

这直接解决 2026-09-17 反思的「P3 级文档措辞与 P0 级真缺陷同列报告」的信噪比问题。

**关键纪律**：
1. 实现 subagent 和 review subagent **必须是不同的 agent 调用**，不能是同一个
2. 实现 subagent 完成后，主 agent 必须先 Read 文件验证写入成功，再派发 review
3. review subagent **绝不修改任何业务代码或测试代码**——他是裁判，不是球员
4. **review 与 impl 并行跑**：review 只占 review slot，不得阻塞新单元开工（见 3.3）
5. deep 档单元各自独立 review；shallow 档攒批，但批量 subagent 仍必须与实现 subagent 不同

## Subagent 派发模板
<a id="templates"></a>

标准化的 subagent 派发模板，所有 phase 通用。

### 实现 subagent 派发模板

Phase 3 使用。派发一个 subagent 写业务代码 + 写测试 + 跑测试。

```
Agent(
  subagent_type: "general-purpose",
  description: "<task-slug>",
  prompt: |
    <execution_mode>
    你现在处于**执行模式**, 不是 plan mode。
    - 任务规格已写在 <design-plan / exec-plan 路径>, 请用 Read 工具读取作为唯一依据
    - **直接执行** —— 用 Write/Edit 工具修改目标文件, 用 Bash 工具验证
    - 不要写任何"计划"或"摘要"文件 (尤其不要写到 ~/.yushan/plans/)
    - 不要调用 EnterPlanMode
    - 你的最终输出应当是**真实的文件修改 + 验证命令执行**, 不是对动作的描述
    </execution_mode>

    <task>
    [单元不变量 — 一句话题目; 从 exec-plan 单元详情复制]
    </task>

    <files>
    [涉及文件路径列表]
    </files>

    <design_context>
    [关键设计决策 — 从 design-plan 提取; 若依赖上游单元的接口, 标明它已冻结]
    </design_context>

    <verification>
    [验证命令 checkbox 列表 — 从 exec-plan 单元详情复制]
    </verification>

    <instructions>
    0. **边界**: 只修改 <files> 列表内的文件。如需改到列表外, 先停下来在回复里说明原因,
       不要自作主张改动 —— 并发单元的文件集是按互不相交才聚到一起的
    1. 读取涉及的文件（以及必要的周边上下文）
    2. 按设计决策实现任务
    3. 编写配套测试（确保覆盖正常路径和边界）
    4. 运行相关测试:
       - 执行 `[具体命令 — 从 exec-plan 确认]`
       - 确认全部通过
       - 如有失败：修复后重新运行直到通过
    5. 如果项目有类型检查：运行确认通过
    6. 如果项目有 lint 检查：运行确认通过
    7. **变异验证（必做, 不得省略）** — 对 exec-plan 里列的**关键不变量**（至少 1–2 条）:
       - 故意改坏实现（删分支 / 换比较符 / 去断言前提）
       - 确认对应用例**变红**
       - 改回原样, 确认重新变绿
       - 在汇报里写出「改了什么 / 哪条用例红了」
       - 做不到 → 在汇报里**显式声明「未做变异」**, 不得沉默
    8. **自审** — 重新读取修改过的所有文件，检查：
       - 代码逻辑是否正确，有无明显的遗漏或错误
       - 与设计决策是否一致
       - 所有调试代码 / 临时修改是否已清理
       - 如有问题 → 立即修复，重新验证
    9. 返回：变更摘要 + 测试结果 + **变异证据** + 自审结论 + 遇到的问题
    </instructions>
)
```

### review subagent 派发模板

```
Agent(
  subagent_type: "general-purpose",
  description: "review-<task-slug>",
  prompt: |
    <execution_mode>
    你现在处于**审查模式**，只读，绝不修改任何业务文件。
    - 任务：审查实现 subagent 的产出
    - **不要修改任何业务文件或测试文件**
    - 不要调用 EnterPlanMode
    - 你的最终输出是 review 报告 + 通过/不通过判定
    </execution_mode>

    <task>
    审查以下实现是否符合设计:
    - 设计计划: [路径]
    - 执行计划: [路径]
    - 单元不变量: [一句话]
    - 涉及文件: [文件列表]
    - 基线 ref: [BASELINE sha]
    </task>

    <instructions>
    1. Read 读取所有实现代码
    2. Read 读取所有测试代码
    3. 跑测试：执行 `[命令]`，确认测试通过（不要只看代码，要实际跑）
    4. `git diff [基线 ref] -- [文件列表]` 对照基线, 确认无计划外改动
    5. 审查要点：
       a. 功能实现是否正确，与 design-plan 是否一致
       b. 测试是否覆盖正常路径和边界场景
       c. **断言↔声称映射（固定项）**: 对每个新增/改动用例, 写出「它声称验证什么」与
          「承载该声称的断言」, 再答「删掉 fixture 里哪个前提, 这条断言仍会通过？」
          答不出 ⇒ 判 P1（这是假绿测试唯一的稳定识别手段）
       d. **变异复跑**: 实现者声称做过的变异, 自己重做一遍确认会变红。
          实现者自报不算证据
       e. 代码质量：有无明显 bug、安全风险、性能问题
    6. 出具 review 报告:
       - 功能审查结论 / 测试审查结论
       - **我验过什么 / 我没验什么**（显式区分「亲自跑过」与「只看代码」）
       - 问题按 P0 / P1 / P2 分节（**P3 措辞级仅在无 P0/P1 时列出**）
       - **最终判定：通过 / 不通过**
    </instructions>
)
```

### shallow review subagent 派发模板

<a id="templates-shallow"></a>

用于一批非 deep 单元（默读 3 个）。**核心约束：只报 P0/P1，禁止把措辞/风格/文档建议写进报告。**

```
Agent(
  subagent_type: "general-purpose",
  description: "review-shallow-batch-<n>",
  prompt: |
    <execution_mode>
    你现在处于**审查模式**，只读，绝不修改任何业务文件。
    - **不要修改任何业务文件或测试文件**
    - 不要调用 EnterPlanMode
    - 你的最终输出是一张结果表 + 通过/不通过判定
    </execution_mode>

    <task>
    批量审查以下单元:
    1. [单元 A: 不变量 / 涉及文件 / 验证命令]
    2. [单元 B: ...]
    基线 ref: [BASELINE ref]
    </task>

    <instructions>
    1. 对每个单元:
       a. Read 其实现代码与测试代码
       b. 跑其验证命令 — 不要只看代码, 要实际跑
       c. 确认功能与 design-plan 一致
    2. **只报 P0 (功能错误/数据损坏) 和 P1 (契约破坏/测试失效)**。
       措辞、命名、风格、文档建议 **一律不写进报告** —
       如有必要, 全部压缩成最后一行「可选建议: ...」。
    3. 输出一张表:
       | 单元 | 命令 | 结果 | 判定(通过/不通过) |
    4. 如有 P0/P1: 逐条列出 — 单元 / 文件:行 / 问题 / 为什么算 P0/P1
    5. **最终判定: 通过 / 不通过**
    </instructions>
)
```

### 3.5 Subagent 防挂策略

<a id="anti-hang"></a>

Subagent 可能因「stream watchdog: no progress for 600s」而失败 — 连续 600 秒无任何输出，被系统自动终止。

**常见原因**

| 原因 | 说明 | 概率 |
|------|------|------|
| 长耗时命令 | `npm install` / `bun install` / 慢测试 / 大构建 | 高 |
| Bash 命令卡住 | 等待输入、网络超时、死锁 | 中 |
| subagent 长时间无输出 | 埋头读代码/大范围修改，中间不吐任何文字 | 中 |
| subagent 陷入循环 | tool call 反复失败重试 | 低 |

> **关键认知**：watchdog 杀的是「连续 600s **无任何输出**」，**不是总时长**。
> 一个跑 40 分钟的单元，只要每几分钟说一句话就不会被杀。
> 旧版的「单 subagent 工作量控制在 10 分钟内」是对这个机制的误读，
> 导致大单元被一律切碎 —— 用最贵的手段（牺牲一致性 + 叠加固定开销）解决一个与总时长无关的问题。

**预防措施（按单元的 weight 分档）**

```
weight ≤ M (≈20min)：按模板直派，无需特别处理
weight = L (≈35min)：在 <instructions> 里加「保活约定」——
  1. 拆成 3–5 个阶段，每阶段结束用一句话汇报进度（产生输出 → 重置 watchdog）
  2. 任一 Bash 步骤 timeout ≤120s；长命令用 run_in_background
  3. 先写全部代码再一次性跑测试，不要在中间反复跑全套
```

- 不要在单元内部跑全量测试套件 — 只跑相关测试，全量留给 3.6 / Phase 5（此条不变）
- 安装依赖 / 建大产物这类步骤，放在哪个单元都不划算 → 由 orchestrator 在派发前用 Bash 后台跑

**如果 subagent 仍然挂了**：
- 主 agent 检测到 subagent 失败 → 标记该单元为「中断」
- 重新派发，附上：已完成部分说明（不从零开始）+ 明确指示避开上次卡住的步骤 + 较短 Bash timeout（如 120s）
- 反复挂 → **先看它卡在哪一步**；是长命令就提到 orchestrator 跑，是任务太大才考虑拆单元
- **标记反思**：记录「有 subagent 中断」，在最后进入 Phase 5 反思

### 3.6 整体 Review

所有单元完成后，主 agent 执行整体审查：

1. **遍历 review 报告** — 读取 deep + shallow 全部 review 报告，确认全部通过
2. **阻塞单元处理** — 如有标记为「阻塞」的单元（3 轮 review 不通过），与用户讨论
3. **基线全量 diff** — `git diff <baseline> --stat`，确认无计划外改动（改到了 exec-plan 未列出的文件）
   - 同时 `git status --porcelain` 与 3.0 存下的 **SNAPSHOT** 做 diff，区分「本次改动」与「原本就有的脏文件」
4. **全量测试** — 运行项目测试套件确认无回归
5. **类型检查** — 运行 mypy / tsc / pyright 等确认通过
6. **Lint 检查** — 运行 ruff / eslint 等确认通过
7. **设计一致性** — 对比最终实现与 design-plan，确认无偏离

如发现问题 → 回到 3.3 重派实现 subagent 修复，再派 review 复核。

### 3.7 生成修改报告

所有单元完成后，派 subagent 写入 `docs/reports/YYYY-MM-DD-<feature>-report.md`。**严格遵循「跨阶段公约 B」**。

报告必须包含**执行效率度量**（固定三行，不得省略）—— 没有这三行，「拆得过细」就永远只能靠用户喊慢才能发现：

```
- 单元数 N = ? ; 单元平均文件数 = ? ; 单元平均墙钟 = ? min
- subagent 调用总数 = ? （impl + review，分开数）
- 判据: N > 6 且 并发利用率 < 0.8 → 拆分过细，Phase 5 必须写入 learned/
```

`并发利用率 = 总墙钟 / (N × 单元平均墙钟 / min(3, 最大并行度))` 的粗估即可，不必精确。

派发 subagent：

```
Agent(
  description: "write-report",
  subagent_type: "general-purpose",
  prompt: |
    用 Write 工具创建文件 [ROOT]/docs/reports/YYYY-MM-DD-<feature>-report.md
    参数:
      - file_path = [ROOT]/docs/reports/YYYY-MM-DD-<feature>-report.md
      - content = [以下 markdown 块]

    <content>
    [完整的报告 markdown — 见 EXAMPLES.md]
    </content>

    强制要求:
    - 必须**真正调用 Write 工具**, 不是返回 markdown 文本
    - Write 后用 Read 回读一次, 确认内容完整
    - 在回复中报告: Write 是否成功、文件大小
    - 如果 Write 不可用 (plan mode 限制), 明确报告并返回完整 markdown
)
```

#### Orchestrator 验证 (派发后必做)

```bash
bash scripts/verify-write.sh [ROOT] docs/reports/<feat>-report.md
```

判定分支按公约 B.3，缺失则按 a/b/c/d 退化处理。

报告模板见 [EXAMPLES.md#report](EXAMPLES.md#report)。

### 3.8 反模式（编排者红线）

#### 反模式表

| ❌ 错误做法 | ✅ 正确做法 |
|------------|------------|
| 在当前 agent 上下文中直接改文件实现任务 | 派发 `Agent(subagent_type="general-purpose")` 执行 |
| 编排者用 Write/Edit 写**业务代码 / 测试 / 业务文档** | 永远派 subagent 写 — 即使 subagent 反复失败 |
| Subagent 失败后 orchestrator 失去耐心, 自己 Write 兜底 | 重新派发, 附上失败原因 + 显式 `<execution_mode>` 块 |
| 实现和 review 用同一个 subagent | 必须分两个 agent：实现 agent 改代码，review agent 只读审查 |
| 跳过自审，直接标记 completed | Read 文件验证后再标记 |
| 验证失败后忽略，继续下一任务 | 重新派发 subagent 修复 |
| Subagent 返回后手动修补代码 | 将问题反馈给 subagent，让它修复 |
| 两个并发单元的文件集有交集 | `check-dag.sh` 应报错；无报错则回 Phase 2 修 exec-plan |
| 并发数超过上限，或派发前不复核文件集不相交 | 派发前复核；impl 3 / review 2 / fix 1，各队列独立算 |
| 在 Phase 3 临时合并单元、重算波次 | 单元在 Phase 2 定稿；Phase 3 只校验与拓扑排序 |
| 某单元失败就中止全部 | 失败隔离：只标记该单元，其他队列继续 |
| review 同步等待，阻塞新单元开工 | review 走独立 slot（3.3），与 impl 并行 |
| 把写入 exec-plan 派给 subagent | exec-plan 是调度决策，orchestrator 亲自写 |
| 用 auto-proceed 来回避 C.2 设计核实 | 核实不做完 → 判据不满足 → 回签字路径 |
| 自动放行模式下执行不可逆操作 | 先建备份（baseline.sh / 导出 schema）；建不了则问用户 |

#### Orchestrator Write 红线

- ❌ **绝对禁止**：用 Write 工具创建源代码 / 测试文件 / 业务文档
- ❌ **绝对禁止**：用 Edit 工具修改业务代码
- ✅ **允许且应该**：orchestrator **亲自**用 Write 写 **exec-plan** —— 它就是调度决策本身，交给 subagent 写既慢又容易失真
- ✅ **允许**：用 Write 工具写其他元文档 — design-plan (`docs/design-plans/...`)、report (`docs/reports/...`)、design-final (`docs/design-final/...`)。长文档内容填充可以派 subagent，但 exec-plan 不行
- ✅ **允许**：用 Bash 工具运行 `scripts/*.sh` (确定性操作)

打破红线会污染 orchestrator 上下文, 绕过 subagent 的 review 机制, 让 Phase 3 的 review 失效。

---

## Phase 4: Finalize（归档与融入）

<a id="phase-4"></a>

### 4.1 融入最终设计文档

当前 agent 按 design-plan 中「波及文档」清单，逐一检查每个项是否需要更新。**严格遵循「跨阶段公约 B」**：

1. **需要更新** → 派发 subagent 在 `docs/design-final/` 下追加对应章节
2. **不需要** → 标记已确认
3. 全部确认/更新完成后，进入 4.2 归档
4. 如新增文档则直接在 `docs/design-final/` 下创建

派发前准备：
- `Bash(pwd)` 拿项目根绝对路径，记为 `[ROOT]`
- 明确列出本轮需要追加/创建的目标文件（来自 design-plan 的「波及文档」清单），每个文件对应一个 `Write` 调用
- 准备好每个文件的完整 markdown 内容（追加时读取现有内容 + 拼接新章节；新建时直接准备完整文档）

派发 subagent（一个 subagent 处理整个清单，而不是每个文件一个 subagent — 保持上下文清洁）：

```
Agent(
  description: "finalize-design-docs",
  subagent_type: "general-purpose",
  prompt: |
    处理 [ROOT]/docs/design-final/ 下的波及文档清单。

    目标文件清单:
    1. [ROOT]/docs/design-final/<file-1>.md — 追加章节
       追加内容: [markdown 块]
    2. [ROOT]/docs/design-final/<file-2>.md — 新建
       完整内容: [markdown 块]
    3. ...

    强制要求:
    - 对每个文件**真正调用 Write 工具一次**
    - 追加前先用 Read 读取现有内容, 把新章节拼接到合适位置
    - 每个 Write 后用 Read 回读一次, 确认内容完整
    - 在回复中报告: 每个文件的 Write 是否成功、文件大小变化
    - 如果 Write 不可用 (plan mode 限制), 明确报告并返回所有目标文件的完整 markdown
)
```

#### Orchestrator 验证 (派发后必做)

```bash
bash scripts/verify-write.sh [ROOT] \
  docs/design-final/<file-1>.md \
  docs/design-final/<file-2>.md
```

判定分支按公约 B.3，缺失则按 a/b/c/d 退化处理。

### 4.2 归档

通过 subagent 将 design-plan 和 exec-plan 移动到各自的 completed 目录。**遵循「跨阶段公约 B」的 plan mode 退化策略**（本 phase 用 Bash 调 archive 脚本）。

派发前准备：
- `Bash(pwd)` 拿项目根绝对路径，记为 `[ROOT]`
- 确认源文件存在（`bash scripts/verify-write.sh [ROOT] docs/design-plans/<slug>.md docs/exec-plans/<slug>.md`）

派发 subagent：

```
Agent(
  description: "archive-plans",
  subagent_type: "general-purpose",
  prompt: |
    用 Bash 工具执行以下脚本 (项目根为 [ROOT]):

    bash [ROOT]/scripts/archive.sh [ROOT] YYYY-MM-DD-<feature>

    强制要求:
    - 必须**真正执行脚本**, 不是返回命令字符串
    - 在回复中报告: 脚本的退出码、输出
    - 如果 Bash 受限 (plan mode 限制), 明确报告
)
```

#### Orchestrator 验证 (派发后必做)

直接用脚本：

```bash
ls -la [ROOT]/docs/design-plans/completed/<slug>.md
ls -la [ROOT]/docs/exec-plans/completed/<slug>.md
```

判定分支按公约 B.3，缺失则按 a/b/c/d 退化处理。

> **退化简化**：归档是确定性操作，建议 orchestrator 直接跑 `bash scripts/archive.sh [ROOT] <slug>`，不必派 subagent（节省一次 subagent 调用 + 减少 plan mode 风险）。派 subagent 仅在需要复杂判断时（如归档前修改文件）使用。

### 4.3 确认状态

- [ ] 报告已就绪：`docs/reports/YYYY-MM-DD-<feature>-report.md`
- [ ] 波及文档清单已全部确认更新（4.1）
- [ ] 最终设计文档已更新到 `docs/design-final/`
- [ ] design-plan 已归档
- [ ] exec-plan 已归档
- [ ] 反思判断：如有 subagent 中断 / review 未通过 / 效果不符预期 → 进入 Phase 5 反思

---

## Phase 5: Check（核对需求完成度 + 条件反思）

<a id="phase-5"></a>

**执行模式**：`EnterPlanMode`（回到只读模式）。

### 5.1 核对需求

1. 读所有 review 报告（deep 独立报告 + shallow 攒批报告）
2. 跑全量测试确认通过
3. 对照 Phase 1 的测试合同逐条确认验收状态
4. **计划外改动核对** — `git status --porcelain` 与 3.0 的 SNAPSHOT 做 diff
5. **计数回写** — `rg` 全仓搜旧计数 / 旧用例数 / 旧文件数，回写所有过期散文数字
   （AGENTS.md、修改报告、as-built）。Phase 4 → Phase 5 之间存在补测窗口，
   这类漂移是结构性的，且没有任何检查会因此报错
6. 输出状态报告：完成 / 有风险 / 跳过 / 阻塞
7. 如有遗漏或失败 → 与用户讨论 → 决定是否补充轮次

### 5.2 反思（条件触发）

工作流执行完毕后，反思 **sequential-workflow skill 自身的设计**是否适合本次任务，记录改进方向。不是反思项目功能，而是反思工作流这个工具本身。

反思由当前 agent 直接执行，不派发 subagent。

**触发条件**：

| 条件 | 触发场景 | 标记来源 |
|------|---------|---------|
| subagent 中断 | Phase 3 中 subagent 被 kill、超时、返回不完整 | Phase 3.5 标记 |
| review 未通过 | Phase 3.6 整体 review 发现多处问题或反复修复不通过 | Phase 3.6 标记 |
| 用户中断 | 用户在工作流中途要求停止或转向 | 当前 agent 自行判断 |
| 效果不符预期 | 最终结果不符合验收标准或用户不满意 | Phase 5.1 判断 |
| 执行流畅但 workflow 设计有优化空间 | 无上述问题，但 agent 发现某阶段设计可改进 | 当前 agent 自行判断 |
| **拆分过细** | 修改报告里的度量触发：`N > 6` 且 `并发利用率 < 0.8` | 3.7 度量三行 |
| **假绿测试被抓** | deep review 复跑变异才发现漏检 | review 报告 |

如以上条件均不满足 → 跳过反思，工作流结束。

**反思模板**（写入 `~/.yushan/skills/sequential-workflow/learned/YYYY-MM-DD-HHMM.md`）：

```markdown
# YYYY-MM-DD HH:MM — sequential-workflow 反思

## 本次任务类型
- 项目性质 / 需求类型 / 规模

## 触发阶段
哪个阶段出问题了？Phase 1(Plan) / Phase 2(Write) / Phase 3(Execute) / Phase 4(Finalize) / 用户提前中断

## 问题描述
- workflow 的哪个设计假设不成立？
- 哪一步做起来别扭 / 效率低 / 容易出错？

## 根因
- 是 workflow 阶段划分不合理？
- 是模板（design-plan/exec-plan）的内容/结构不符合这类需求？
- 是 subagent 策略（并发控制、任务粒度）不适合？

## 对 workflow 的改进建议
- 应该新增 / 删除 / 合并哪个阶段？
- 某个模板应该怎么调整？
- subagent 策略应该怎么调？

## 参考案例
- 具体链接或文件路径（design-plan / exec-plan / report 路径）
```

> **注意**：反思记录在 `~/.yushan/skills/sequential-workflow/learned/` 下累积，所有未来的 sequential-workflow 运行都应主动检查 `learned/` 目录中的历史记录，看看本次任务类型是否有前人踩过的坑。

填好的样例见 [EXAMPLES.md#reflection](EXAMPLES.md#reflection)。

如无需反思，直接跳过本阶段。

---

## 完整流程速查

<a id="checklist"></a>

```
前置（进入 Phase 2 之前必做）:
  [ ] 已 EnterPlanMode（Skill 加载后立即执行）
  [ ] Phase 1 全程在 plan mode 下执行（只读探索 + 对话设计）
  [ ] 测试合同已确认（用户签字, 或 C.3 自动放行判据全绿）
  [ ] 编排方案已确认（同上）

放行后 ExitPlanMode:
  [ ] Bash(pwd) 拿到 [ROOT] 绝对路径 — 所有文件路径以 [ROOT] 开头
  [ ] bash scripts/init-workflow.sh [ROOT] — 创建目录（full 方案）

Phase 1: Plan（plan mode，只读执行）
  [ ] **Step 0 设计产物探测** — ls [ROOT]/docs/arch/*/，读 context/design/review.md
      ├── 有 design.md + review.md → 走「设计已就绪」路径
      └── 无 → 走「从零设计」路径（下面的 Three-Pass）
  [ ] 【设计已就绪】C.2 设计核实 — 7 条清单逐条对照真实代码, 记录偏差
  [ ] 【从零设计】收集需求 & 提取关键词
  [ ] 【从零设计】Seed Pass — 并行 2-3 个 Explore agent 搜索源码/测试/配置
  [ ] 【从零设计】Expand Pass — 双向依赖追踪，补全文件树
  [ ] 【从零设计】Verify Pass — 对照完整性清单确认无遗漏
  [ ] 【从零设计】提出方案 & 确认范围
  [ ] **测试合同协商（不得跳过）** — 逐条确认验收方法，写入 design-plan「测试策略」节
  [ ] **推荐编排方案**（full/quick/bugfix）
  [ ] **Step 7.6 自动放行判定** — C.3 六条判据
      ├── 全绿 → 输出自动放行简报 → 直接 ExitPlanMode（不等用户）
      └── 有 ❌ → 回落 Step 7 用户签字

Phase 2: Write（full 方案；exec-plan 亲自写，design-plan 可派发，二者并行）
  [ ] bash scripts/init-workflow.sh [ROOT]
  [ ] 亲自 Write docs/exec-plans/<feat>.md（执行单元 DAG）
  [ ] 同时派发 subagent 写 docs/design-plans/<feat>.md（如委派）
  [ ] bash scripts/verify-write.sh [ROOT] docs/design-plans/<feat>.md docs/exec-plans/<feat>.md
  [ ] **EXEC-PLAN VALIDATION** — 单元数 3–6；无 <15min 单元；每单元有不变量/glob/deps/验证命令
  [ ] bash scripts/check-dag.sh [ROOT] docs/exec-plans/<feat>.md

Phase 3: Execute（主 agent → subagent，三队列流水线）
  [ ] **3.0 基线** — bash scripts/baseline.sh [ROOT] <slug>
      └── 记下 BASELINE ref + SNAPSHOT 路径；NONE → 停下问用户
  [ ] **3.2 单元图就绪** — check-dag.sh PASS；FAIL 则回 Phase 2 改，不得临时合并
  [ ] **3.3 三队列调度**（impl 3 / review 2 / fix 1，全局 ≤4）
      [ ] q_impl 派发实现 subagent（写代码 + 写测试 + 跑测试 + 变异）
      [ ] 完成 → Read 文件验证落盘（不信任返回消息）→ 入 q_review + 放行 soft 下游
      [ ] q_review 与 q_impl **并行**；shallow 攒 3 个或满 5 分钟派一批
      [ ] q_fix 独立 slot，不被 impl 卡住；不通过 → 最多 3 轮
      [ ] 失败隔离 — 只标记该单元，其他队列不受影响
  [ ] 3.6 整体 review（报告 + 基线全量 diff + 快照 diff + 全量测试 + 类型 + lint）
  [ ] 3.7 派发 subagent 生成修改报告（含**执行效率度量三行**）
  [ ] bash scripts/verify-write.sh [ROOT] docs/reports/<feat>-report.md

Phase 4: Finalize（主 agent → subagent）
  [ ] 按波及文档清单逐项派发 subagent 更新
      [ ] bash scripts/verify-write.sh [ROOT] docs/design-final/<file>.md ...
  [ ] bash scripts/archive.sh [ROOT] <slug> 归档
      [ ] ls [ROOT]/docs/{design,exec}-plans/completed/<slug>.md 确认移入
  [ ] 最终确认（如建过基线 commit, 提示用户可 git reset --soft <base>）

Phase 5: Check（回 plan mode，主 agent 直接执行）
  [ ] EnterPlanMode
  [ ] 读所有 review 报告（deep 独立报告 + shallow 攒批报告）
  [ ] 跑全量测试确认通过
  [ ] 对照 Phase 1 测试合同逐条确认
  [ ] 计划外改动核对 — porcelain 与 SNAPSHOT diff
  [ ] 计数回写 — rg 全仓搜旧数字并回写
  [ ] 输出状态报告（完成/有风险/跳过/阻塞）
  [ ] 如有遗漏或失败 → 与用户讨论 → 决定是否补充

反思判断（Phase 5 内）:
  [ ] 检查触发条件：subagent 中断 / review 未通过 / 用户中断 / 效果不符预期
  [ ] 度量触发：报告里 N > 6 且 并发利用率 < 0.8 → 必写入 learned/
  [ ] 如触发 → 写反思到 `~/.yushan/skills/sequential-workflow/learned/<timestamp>.md`
```
---

## 附录: skill 自身维护检查清单

<a id="skill-checklist"></a>

修改本 skill 后对照检查：

- [ ] description 含 "Use when..." 触发器
- [ ] SKILL.md < 200 行（深度内容在 REFERENCE.md）
- [ ] 头部有 "Quick start"（探/核/签/走/查）
- [ ] 核心约束清晰列出（含自动放行唯一例外）
- [ ] 5 个 phase 流程完整
- [ ] Plans 目录和 3 个默认方案存在
- [ ] Subagent 纪律和模板在 REFERENCE.md
- [ ] 反思目录 `learned/` 路径正确
- [ ] 脚本表格与实际 `scripts/` 内容一致
- [ ] **无「按目录切任务」/「impl+test 双编号」/「波次回填」类旧措辞残留**
      （`rg 'type=impl|波次|本波|≤5 文件|10 分钟工作量' .`）
- [ ] **单元数 / weight 判据与 `scripts/check-dag.sh` 的实现一致**（3–6、<15min 合并）
- [ ] 表述无内部矛盾（例：一处说 exec-plan 派 subagent、另一处说亲自写）
