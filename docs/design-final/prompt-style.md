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

### 1.3 工具描述统一为英文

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
