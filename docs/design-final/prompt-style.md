# 系统提示词文案简化 + 输出风格规则 — As-built

> 日期：2026-12-21。判据见 [`docs/arch/prompt-style/context.md`](../arch/prompt-style/context.md)。
>
> 一句话：**结构一字不动，只改文本** —— 段序、`slot`、`Gate`、`Scope`、声明顺序、工具表元数
> 全部保持原样；去掉行话与长句、统一工具描述语言为英文、新增 4 条输出风格规则、强化 `todo`
> 的触发条件。

## 1. 改了什么

### 1.1 `apps/ys-agent/src/prompt.rs`

- **新增 `style_guidelines()`**（4 条），在 `render_guidelines(tools, narrate)` 里
  **`narrate == true`** 时追加到 `tail_guidelines()` 之前：主 agent 与通用子 agent 有，
  探索子 agent 没有（它的输出由 `EXPLORE_REPORT_FORMAT` 管）。
  - 与 `slot::NARRATE` 不重叠：那条管过程叙述，这条管用词与答复形状。
  - 内容：回答用用户的语言；结论先行、不加开场白、不复述任务；人类可读性第一（完整句子、
    不堆符号与术语）；**答复里不贴代码、不给文件路径和行号、不用引用块**；大白话 + 代码里的
    真名，不自造名词、不用比喻。
- 重写固定文案段：`channel_section`（weixin）、`role_section`、`agents_section`、
  `skill_section` 前言、`EXPLORE_REPORT_FORMAT`、`EXPLORE_SEARCH_METHOD`、
  `SUBAGENT_LIST_DESCRIPTION`、`tail_guidelines()` 三条。

### 1.2 `apps/ys-agent/src/tool_prompts.rs`

- 压缩全部 29 个 guideline 块：去掉比喻与自造名词（`one round per look`、`sweeping call`、
  `look busy` 等），长句改短；**约束一条不丢**（16 KiB 上限、120 字符上限、子 agent 看不到
  本对话、`sleep` 是白等一轮、禁 `SAME message`、`cd` 不跨调用等）。
- **强化 `slot::TODO_MAINTAIN`**：从「多步工作时用」改成可执行的触发条件与节奏 ——
  「3 次以上工具调用、多个文件、或有序步骤」才写清单；动手前写、一项一条、具体到能指着说
  做完了；同时只有一项 `in_progress`；**只在里程碑更新**（完成一项、计划变了），不是每步都改。

### 1.3 工具描述统一为英文（**已作废**）

> ⚠ **本条已被提交 `35f80c0`（「发给模型的全部文案中文化」）推翻**：现在
> 工具 `ToolSpec` 描述、`snippet`、guideline 全部是中文。保留本节仅作变更记录，
> **不要按它行事**。见 §5。

- `adapters/tools-basic/src/{read,write,edit,bash_bg,view_image,grep,find,ls}.rs`
- `adapters/tools-web/src/{search,fetch}.rs`
- `adapters/tools-todo/src/tool.rs`、`adapters/tools-memory/src/tool.rs`：**原本是中文**，
  与其余工具混排 ⇒ 统一成英文（含 schema 字段说明）。
- `apps/ys-agent/src/subagent.rs` 的 `subagent_async` description。

### 1.4 测试锚点

| 锚点 | 旧值 | 新值 |
|---|---|---|
| `prompt.rs` 的 `main_system_prompt_body_is_byte_stable` | `0x2fd268573e284877` | `0x690ab0b2ab51d289` |
| `toolset.rs` 的 `fp_tools` | `0xfcd519950bd8fa90` | `0xd106062a271e02a9` |
| `toolset.rs` 的 `fp_parent` | `0x3df9a5cad459c9cd` | `0x7eb61f985bc62f48` |

另同步了 `prompt.rs` 里受文案影响的逐字断言、`adapters/tools-basic` 里两个逐字 spec 断言、
`apps/ys-agent/tests/e2e_skills.rs` 的 `skill_section` 镜像。

### 1.5 第一批低风险改进增补（2026-12-24）

- `slot::NARRATE`（`tool_prompts.rs:160`）增「单次或少量的 read 免更新」。
- `slot::TODO_MAINTAIN`（`tool_prompts.rs:400`）增「不要重复渲染计划内容」。
- `prompt.rs:1633` `main_system_prompt_body_is_byte_stable` 锚点同步为 `3484736338245789538_u64`；
  `toolset.rs` 的 `fp_tools` / `fp_parent` 未变（工具描述未改、slot 编号未动）。

### 1.6 输出风格改为「人类可读性第一」（后续）

- `style_guidelines()`（`prompt.rs:293`）从 4 条扩到 5 条：新增「给人看的话以人能直接读懂为
  第一优先」与「答复里不贴代码、不写文件路径和行号、不用引用块」；**删掉**「引用代码写成
  `path:line`」（行号对人不产生信息，且它会招来成片引用）。
- `tail_guidelines()` 的「处理文件时把路径写清楚」改为「提到文件时说清是哪个文件，不用报
  完整路径和行号」—— 保留「别模糊指代」，去掉「报全路径」。
- `main_system_prompt_body_is_byte_stable` 锚点同步为 `15114857905984315001_u64`；
  `fp_tools` / `fp_parent` 未变（工具描述未改）。
- `channel_section`（`prompt.rs:22`）的 weixin 段同步改成「只用纯文本」口径：写清微信
  不渲染 markdown、**任何 markdown 符号都原样显示**（`#` `*` `-` `|` `>` 与代码围栏），
  链接会被改写成「文字 (网址)」；因此明禁标题 / 列表 / 表格 / 代码块 / 引用块 / 加粗，
  也不写路径行号。**不碰字数上限（4000 字符）与「先给结论」。**
- **不动**：`EXPLORE_REPORT_FORMAT` 的 `path:line — fact`（读者是父模型）；工具 guideline（给模型的操作指令，不属「给人看的输出」）。

## 2. 规模对比（`build_system_prompt` 主体，不含 `<project_context>` 与 skill 段）

| | 改前 | 改后 | 变化 |
|---|---:|---:|---:|
| 字节 | 4,626 | 4,096 | **-530 B（-11.5%）** |
| 估算 token（`estimate_text_tokens`） | 1,156 | 1,024 | **-132（-11.4%）** |

探索提示：4,924 B → 4,679 B（**-245 B**）。改后的主提示**已含**新增的 4 条输出风格规则。

## 3. 有意不做

- 普通模式的「无清单提醒」（只有 `/goal` 模式有）—— 不做：系统提示词里的 `slot::TODO_MAINTAIN`
  （`tool_prompts.rs:427`）已在开工处要求写清单；每回合尾插提醒走 `Role::Harness` 不命中缓存，
  成本不值得。
- 禁用词表的源码扫描测试 —— `docs/arch/prompt-delivery/notes.md` §6 立场：为文风偏好建测试是
  个立场问题，未做。

## 4. 已知未验证

- 文案改短后的**行为效果**没有机械判据：未跑真实任务前后对照，也未跑 `e2e_bench`。
  建议后续用 `cargo test -p ys-agent --test e2e_bench -- --ignored`（`fact/1` 可判定任务）
  做一次对照。

---

# 5. 受控中文改写（2026-12-28）

> 需求：`docs/arch/prompt-ste-zh/context.md` · 设计：`docs/design-plans/2026-12-28-prompt-ste-zh.md`
>
> 一句话：**按受控中文（中文-顺档）重写提示词与 `AGENTS.md`，加一组约束答复形状的输出规则，
> 并写一条 lint 把规则变成门禁**。结构仍然一字不动。

## 5.1 改了什么

**一、提示词文本**（`prompt.rs` 固定段 + `tool_prompts.rs` 28 块 guideline 与 18 个 snippet）：

- 一句一动作：长句拆成多个 `- ` 行（`GuidelineBlock.lines` 本来就是列表，拆行不碰任何结构）。
- 分号串两个动作的拆开；去虚动词（进行/加以/作出+名词）、套话、营销形容词、破折号连接。
- 情态（可能 / 也许 / 有时 / 倾向于）原样保留，不升级成事实。
- 最长块 `REMEMBER_WHEN` 从 543 字 1 行拆成 14 行（`tool_prompts.rs` 的行数断言随之由 1 改 14）；
  原文「`scope` 必填」与「默认 `user`」自相矛盾，改为「必填，不写会被拒」+「默认 `user`，拿不准就选它」。
- 与 snippet 同源的 `ToolSpec` 描述同步改写（`ocr` / `subagent_*` / `web*` 等有逐字断言）。
  工具 schema 字段说明里的长句与分号也一并拆开（`bash` 的 `worktree`、`edit` 的 `oldText`、
  `find` 的 `pattern`、`ocr` 的 `word_boxes`、`todo` 的 `id` / `status`、`fetch` 的续读说明）。

**二、输出规则**（`prompt.rs` 的 `style_guidelines()`，只在 `narrate == true` 渲染）：

- 新增 5 条带反例的规则：不用分号串两个动作；动作用动词说（不写「对日志进行分析」）；
  删套话与营销形容词；同一件事全篇用同一个名字；数字、范围限定、置信度原样保留。
- **开头加一句作用域**：这些规则管技术答复的形状；用户明确要创意文体（小说、文案、脚本）时
  按用户要求写，本段不适用。新增测试 `style_guidelines_are_scoped_and_carry_examples` 守它。

**三、`AGENTS.md`**：14,727 B → **12,958 B**（-1,769 B，留出 3.4 KB 余量）；
五个章节标题与顺序未动、语义未改；先搜引再删。`AGENTS.md` 的 16 KiB 是硬上限，
超了整份静默跳过（`prompt.rs` 的 `PROJECT_CONTEXT_BUDGET_BYTES`）。

**四、看护 lint** —— `scripts/lint-prompt-text.py`（新，只读、仅标准库）：

- 扫 `prompt.rs` / `tool_prompts.rs` 里的**中文字符串字面量**（跳过注释与 `#[cfg(test)]`）、
  各适配器 `fn spec()` 内的工具描述与 schema 字段说明、`subagent.rs`，以及 `AGENTS.md` 全文。
  错误消息与日志不扫（不进提示词）。
- 硬规则 5 条：`semicolon` / `long-sentence`（默认 40，`--max-chars` 可调）/ `nominalization` /
  `marketing-adjective` / `empty-phrase`；建议 4 条：`passive-voice` / `compound-aspect` /
  `vague-word` / `dash-join`（只报告，不导致失败）。
- **情态永不标记**（自测里有「请求可能已失败。」必须干净的用例）。
- `--baseline N`（硬违规总数超限即失败）；`AGENTS.md` 超 15,360 B 即失败（尺寸门）。
- 接进 `scripts/par-test.sh` 第 0 步（与函数长度 / 函数名两条并列，先自测再检查）。
- **基线：59（改前实测） → 6（当前、已写进 `par-test.sh`）**。

## 5.2 残留的 6 条硬违规（保留理由）

全部是 `long-sentence`，没有分号 / 虚动词 / 套话 / 营销形容词残留：

| 位置 | 为何不改 |
|---|---|
| `AGENTS.md:95` 四者边界（Event/Hook/Component/Loop） | 枚举式定义，拆开丢对仗 |
| `AGENTS.md:114` 路线图 | 枚举式 |
| `AGENTS.md:115` 轮 / 回合 / 追问 / 任务四层 | 枚举式定义，拆开丢层次关系 |
| `prompt.rs:318` `expect` 消息 | 开发者错误消息，不进提示词 |
| `prompt.rs:425` / `:437` project_context 诊断模板 | 不面向模型，是不进提示词的诊断字符串 |

之前记过的 `prompt.rs:226` 探索提示 `head` 模板那条，在改写拆分后已合规。

**扫描范围**：`prompt.rs` / `tool_prompts.rs` 的中文字符串字面量、各适配器 `fn spec()`
函数体内的中文字符串（工具描述与 schema 字段说明）、`subagent.rs`、`AGENTS.md` 全文。
错误消息与日志不扫 —— 它们不进模型提示词。

「闭环」已从营销形容词表移除（它是本项目的「最小闭环」术语）。

## 5.3 指纹锚点

| 锚点 | 旧值 | 新值 |
|---|---|---|
| `prompt.rs` 的 `main_system_prompt_body_is_byte_stable` | `15114857905984315001` | `18150600347826935787` |
| `toolset.rs` 的 `fp_tools` | `0x5e44e001731ef7a5` | `0xdc2f4d09ee666ac2` |
| `toolset.rs` 的 `fp_parent` | `0x114693373906c453` | `0x0e223543425b6c62` |

## 5.4 有意不做

- 不让 lint 扫模型输出（它分不清体裁，扫小说会全红）。
- 不搬外部 linter 的代码或文本（MITNC-1.0 带附加条款）；规则思路可用，实现自己写。
- 不改 `slot` / `Gate` / `Scope` / 段序 / 工具表顺序；不动 `EXPLORE_REPORT_FORMAT`
  的 `path:line — fact`（读者是父模型）。
- 不动错误消息 / 日志这类**被当数据消费**的文本。

