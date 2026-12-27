# 系统提示词文案判据（prompt-style）

> 日期：2026-12-21。缘起：系统提示词里的 guideline 与工具描述普遍偏长、带自造名词与比喻，
> 模型读起来吃力，用户读输出也吃力。
>
> **状态：判据已定，改动进行中。**

## 1. 三条判据

### 1.1 提示词文本（`prompt.rs` 的固定段、`tool_prompts.rs` 的 guideline、工具 `description`）

- **一条只讲一件可验证的事**。多个要求写在一句里，模型只会记住其中一条。
- **只用大白话和基础计算机词汇**。不造新名词、不用比喻（禁用词表见 §2）。
- **只写读代码读不出来的东西**：外部契约、硬上限、实测出来的行为偏差、踩过的坑。
  命名、类型、结构能表达的，一律不写（与 `AGENTS.md` 的注释规则同一条判据）。
- **约束一条不丢**，丢的是行话和长句。每条 guideline 重写后必须仍对应一条可检验的行为。

### 1.2 思考风格（模型在工具调用之间说什么）

- 结论先行：先给结果，再给依据。
- 不预演假设（「我猜…」「让我看看是不是 A 或 B」）。
- 不在每批工具调用前播报；只在里程碑说一句（见 `slot::NARRATE`）。
- 中间汇报一句话说完。

### 1.3 输出风格（模型给用户的最终答复）

- **用用户的语言回答**：用户写中文就回中文，写英文就回英文。
- 结论先行，然后只给能让人行动的细节；不加开场白，不复述任务原文。
- **人类可读性第一**：用完整句子讲，不堆符号、缩写、术语；要指位置时用平常话说是哪个文件、
  什么毛病。
- **答复里不贴代码、不给文件路径和行号、不用引用块**（行号对人不产生信息）。需用户抄走的
  命令或配置除外。
- 不自造名词、不用比喻；提到代码里的东西用代码里的真名。

## 2. 禁用词表（当前文案里的实例）

| 词 | 问题 | 换成 |
|---|---|---|
| `look busy` | 比喻 | `do work that is not needed` |
| `the winning scenario` | 自造名词 | `when to use it` |
| `one round per look` | 自造名词 | `one call per message` |
| `sweeping call` | 比喻 | `one broad search` |
| `承重` / `load-bearing` | 行话（且只在源码注释里） | 直说约束是什么 |
| `gate` | 行话 | `only shown when ...` |

## 3. 落点与硬约束

- 提示词文本在 `apps/ys-agent/src/prompt.rs` 与 `apps/ys-agent/src/tool_prompts.rs`；
  工具 `description` 在各 `adapters/tools-*` 与 `apps/ys-agent/src/subagent.rs`。
- **结构一律不动**：`prompt.rs` 的段序、`tool_prompts.rs` 的 `slot` / `Gate` / `Scope` /
  声明顺序、工具表元数与顺序。只改字符串内容。
- 文本在每轮固定前缀里 ⇒ 改动会让 `main_system_prompt_body_is_byte_stable`（FNV 常量）与
  `prefix_fingerprint_is_anchored_and_stable`（`fp_tools` / `fp_parent`）两个锚点失效，
  必须显式更新。
- 输出风格规则放在 `prompt.rs` 的 `style_guidelines()`，只在 `narrate == true` 时渲染
  （主 agent 与通用子 agent）；探索子 agent 的输出由 `EXPLORE_REPORT_FORMAT` 管。
