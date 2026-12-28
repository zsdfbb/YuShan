# 系统提示词按受控中文改写（prompt-ste-zh）— 架构上下文

> 日期：2026-12-28。缘起：把 `tmp/asd-ste100-skill-zh`（ASD-STE100 的中文化技能 + 确定性 linter）
> 的规则拿来审视本仓系统提示词，看能改到什么程度。
>
> **状态：需求与口径已定，待实现。** 判据前置文档见 [`docs/design-final/prompt-style.md`](../../design-final/prompt-style.md)。
> 本次一次性做完五件事：提示词文本、输出规则、`AGENTS.md`、自写看护 lint、文档。

## 概述

本仓的系统提示词由两处拼出：`apps/ys-agent/src/prompt.rs` 管固定段与段序，
`apps/ys-agent/src/tool_prompts.rs` 管每个工具的一句话描述（snippet）与指引块（guideline）。
整套文本落在**每轮不变的缓存前缀**里，随缓存命中以 0.1× 计费，改一次会让所有存量会话的前缀失效一次。
本需求要决定两件事：

1. 这套提示词（含 `AGENTS.md`）要不要、以及怎样按「受控中文」重写。
2. 模型的**输出**要不要受同一套规则约束。
3. 改完之后靠什么**持续看护**（不靠一次性手工核对）。

## 现有架构

### 模块边界

| 落点 | 内容 | 谁读它 |
|---|---|---|
| `prompt.rs` | 段序、`style_guidelines()`（5 条）、`tail_guidelines()`（3 条）、`EXPLORE_REPORT_FORMAT` / `EXPLORE_SEARCH_METHOD`、`channel_section`、`skill_section`、`<role>` / `<available_agents>` | 主 agent / 通用子 agent / 探索子 agent / 自定义角色 |
| `tool_prompts.rs` | 26 个 guideline 块（`slot` 0–27，编号有空号）、每个工具的 `snippet` | `build_system_prompt` 展开成「可用工具」清单与「指引」列表 |
| `adapters/tools-*/src/*.rs`、`apps/ys-agent/src/subagent.rs` | 各工具的 `ToolSpec` 描述（schema 侧） | 模型直接看到的工具定义 |

### 核心抽象

- `ToolPrompt { tool, snippet, guidelines: Vec<GuidelineBlock> }` —— 一个工具在固定前缀里的全部文本贡献。
- `GuidelineBlock { slot, gate, scope, lines: Vec<String> }` —— `slot` 决定全局渲染序，`gate`
  （`ThisTool` / `AnyOf`）与 `scope`（`MainOnly` / `Always`）决定是否出现。
- **`lines` 是字符串列表，`expand_guidelines` 给每一项渲染一行 `- {line}`**
  （`crates/ys-tool/src/plugin.rs`）。所以**把一句长话拆成三行，只需同一个块里加两个字符串** ——
  `slot`、`gate`、`scope`、块数量全都不变。这是本次改写不需要碰结构的依据。
- 工具 `snippet` 与各工具的 `ToolSpec` 描述是**两份手写文本**，部分有逐字断言锁住
  （`prompt.rs` 的 `ocr_snippet_matches_adapter_description`、`subagent_snippet_is_verbatim`、
  `search_list_and_web_snippets_are_verbatim`），两边要对齐。

### 关键数据流

`build_system_prompt` → `build_base_blocks`（工具清单按 `tools` 顺序逐字渲染）→
`tool_guidelines` → `plugin_guidelines`（按 `slot` 升序，按 `gate` / `scope` 过滤）→
`style_guidelines` → `tail_guidelines` → 拼 `<project_context>`（`AGENTS.md` 祖先链 + 全局，
总量上限 16 KiB）→ skill 段（最末）→ 可选信道段。

### 实测读数（本次探索采集）

**一、规则违规。** 抽出 `prompt.rs` + `tool_prompts.rs` 里含中文的字面量（5,704 字符 / 2,692 汉字），
用 `tmp/asd-ste100-skill-zh/scripts/ste-lint-zh.py` 扫：

| 规则 | 命中 | 性质 |
|---|---:|---|
| `dash-join`（破折号连接） | 22 | 建议 |
| `long-sentence`（超 40 字） | 13 | 硬 |
| `semicolon`（分号串动作） | 12 | 硬 |
| `passive-voice`（「被」字句） | 7 | 建议 |
| `compound-aspect`（已经……了） | 2 | 建议 |
| `synonym-rotation`（同义轮换） | 1 | 硬 |

合计 57 处发现、**26 处硬违规**（`--baseline 0` 下退出码 1）。

**二、块的规模。** 26 个 guideline 块共 3,315 字符 / 1,918 汉字。最长几块与它们的自然分句数：

| 块 | 字数 | 自然分句 | 最长子句 |
|---|---:|---:|---:|
| `REMEMBER_WHEN` | 543 | 13 | 83 |
| `GREP_CAP` | 237 | 6 | 85 |
| `TODO_MAINTAIN` | 231 | 7 | 61 |
| `SUBAGENT_AWAIT` | 185 | 5 | 68 |
| `SUBAGENT_LIST` | 183 | 3 | 110 |
| `SUBAGENT_NO_POLL` | 171 | 5 | 70 |
| `NARRATE` | 168 | 5 | 44 |
| `SUBAGENT_EXPLORE` | 162 | 4 | 76 |
| `EXPLORE_ONE_COMMAND` | 160 | 6 | 61 |
| `WEBSEARCH` | 114 | 1 | 114 |

即：**一块普遍是 100–540 字的一句或几句长句**，与「指令句 ≤ 25 字、一句一动作」差很远。
`style_guidelines` 5 条 + `tail_guidelines` 3 条合计 336 字符，其中最长一条 148 字。

**三、对照。** 项目约定文件 `AGENTS.md`（14,727 B，逼近 16 KiB 总量上限）自身 51 处硬违规 / 3,005 字，
走同一条缓存前缀通道。

**四、当前语言现状。** 提交 `35f80c0`（「发给模型的全部文案中文化」）之后，
**工具 `ToolSpec` 描述与全部 guideline 都是中文**；`docs/design-final/prompt-style.md` §1.3 里
「工具描述统一为英文」那句已被这次提交推翻，属于过期记录，本次要一并改掉。

## 约束

- **技术：只碰字面量。** `slot` 编号、`Gate`、`Scope`、声明顺序、工具表元数与顺序、段序一律不动
  （`prompt-style` §3 已定为硬约束）。动 `slot` 要重编号整表，动段序会破坏「空 catalogue 输出是任何
  非空输出的逐字节前缀」这条不变量。
- **拆句不需要改结构**（见上面的 `lines` 说明），所以「一句一动作」与结构约束不冲突。
- **文本即指纹。** 任何字面量改动都会让三个锚点失效，必须显式更新：
  `prompt.rs` 的 `main_system_prompt_body_is_byte_stable`（FNV-1a `15114857905984315001`）、
  `toolset.rs` 的 `fp_tools`（`0x5e44e001731ef7a5`）与 `fp_parent`（`0x114693373906c453`）。
  代价是全部存量会话的 prompt cache 一次性失效 ⇒ **文本改动一次做完，不要分多批**。
- **断言面很宽。** `prompt.rs` 有 130 处 `contains` 断言，`toolset.rs` 与 `tests/` 另有 30 余处，
  另有 `apps/ys-agent/tests/e2e_skills.rs` 里一份 `skill_section` 的**手抄镜像**（与生产逐字一致）。
  还要注意 `tool_prompts.rs` 有一条断言 `block.lines.len() == 1`（`remember` 那块「一块不分行」），
  拆句会让它失败。**主要工作量在这里，不在改文案本身。**
- **情态是内容。** `可能 / 也许 / 有时 / 倾向于` 承载置信度，压缩时不得升级成事实。
  与 STE 的分歧：STE 要求作者把含糊情态写明确；本次提示词是我们自己写的，含糊处应当**说清楚或删掉**，
  不属于「不敢替原作者表态」的情形。
- **许可证。** `tmp/asd-ste100-skill-zh` 是 MIT **加附加条款**（MITNC-1.0，排除 Anthropic 相关实体，
  并保留文本与数据挖掘权）。**不搬它的代码与文本**，但**规则思路不受限**（句长、一句一动作、
  主动语态、禁虚动词）⇒ 看护用的 lint 自己写（见下条），文案自己写。
- **持续看护靠自写 lint，不靠一次性手工核对。** 本仓有两条现成的同风格门禁做先例：
  `scripts/lint-fn-length.py`（254 行）与 `scripts/lint-fn-name.py`（220 行）—— 纯标准库、只读、
  带 `--self-test`、带 `--json` / `--paths`；由 `scripts/par-test.sh` 的第 0 步在构建之前调用
  （先跑自测再跑检查，失败即停）。新 lint 照这个形状写，自己实现规则，不引外部依赖。
- **验证门槛**：`./scripts/cargo-build.sh`、`./scripts/par-test.sh`、`./scripts/verify.sh`（测试 + 变异）；
  构建要求零 warning、函数长 ≤ 100 行、函数名 ≤ 32 字符。`scripts/audit.py` 是只读审计入口
  （`comments` / `cost` / `cd-rate` / `ram`）。

## 需求范围

### 范围内

**一、改写提示词文本**（`prompt.rs` 固定段 + `tool_prompts.rs` 的 snippet 与 guideline）：

- 按受控中文的「中文-顺」档：结构规则全执行（一句一动作、主动语态、不用分号连接动作、
  去虚动词、删套话与营销形容词、句长上限），词汇规则只作方向（中文没有受控词表）。
- 一条长句拆成多行 `- ` 项；**每条约束改完要能指出它落在哪句**。
- 按长度从长到短处理，先做上表前六块。
- 同步 `ToolSpec` 描述中与 snippet 同源的那些句子。
- 更新三处指纹锚点与受影响的断言、镜像。
- 在 `docs/design-final/prompt-style.md` 续写一节：改法、前后字节、残留违规理由；
  并修掉其中「工具描述统一英文」的过期表述。

**二、加输出规则**（`style_guidelines()`，只在主 agent 与通用子 agent 生效）：

- 挑受控中文里**能机械核对**的部分，每条带一个反例：不在一句里用分号串两个动作；动作写成动词
  （不写「对日志进行分析」）；删套话与形容词；同一件事全篇一个名字；数字、范围限定、置信度原样保留；
  需要用户抄走的命令或配置除外。
- 写不出反例的不写（「用词平实」这类已在场，不重复）。
- **开头写明作用域**（见「输出规则的作用域」）：约束技术答复的形状，用户明确要创意文体时按用户要求来。

**三、改写 `AGENTS.md`**（用户明确要求本次一并做）：

它是同一条缓存前缀通道上的**项目级**提示词，同源同病：14,727 B / 2,412 汉字，51 处硬违规
（分号 40、破折号 18、长句 9）。分节体量：目录结构 4,484 B、硬性约束 3,619 B、常用命令 3,076 B、
工作约定 2,439 B、开头简介 1,109 B。

它比提示词多两条规矩：

- **16 KiB 是硬上限，超了整份静默跳过**（`prompt.rs` 的 `PROJECT_CONTEXT_BUDGET_BYTES`；
  祖先链 + 全局按返回序累加）。现在已用掉九成 ⇒ 本次要**净减字节**，不能只拆句不删字。
  优先做减法：与 `docs/design.md` 重复的约束摘要、`src/lib.rs` 已写明的职责、可挪进 `docs/` 的细节，
  能挪就挪并留一行指针（这正是它自己写的「渐进式披露」）。
- **它是长期约定文件，读者是人和 agent 两方**，还承担「去哪找什么」的索引职责 ⇒ 按「中文-顺」档
  改写，**章节顺序与标题不动**（读者靠标题定位），语义一条不改。
- 它里面的话被别处引用（`docs/arch/*/context.md`、若干代码注释点名「见 AGENTS.md」），
  删节前先搜引用，别删掉别人指着的锚。

**四、写持续看护的 lint**（`scripts/lint-prompt-text.py`，自己写，照现成的两条门禁的形状）：

- **扫哪些文本**：`prompt.rs` 与 `tool_prompts.rs` 里的中文字符串字面量、各适配器工具的
  `ToolSpec` 描述、`AGENTS.md`。前两类要从 Rust 源码里把字符串摘出来 ——
  `lint-fn-length.py` 已有 Rust 掩码器（`mask_rust` 把注释 / 字符串 / 字符字面量置空），
  `lint-fn-name.py` 就是通过 `importlib` 复用它，同法可用（这里要的是「只留字符串」的逆操作）。
- **查哪些规则**（只取能机械判定的）：分号串动作（`semicolon`）、句长超阈（`long-sentence`，
  默认 40 字、`--max-chars` 可调到 25）、虚动词 + 动作名词（`nominalization`）、
  营销形容词（`marketing-adjective`）、套话（`empty-phrase`）。被动语态、复合时态、含糊词只报告不拦。
- **情态永不标记**：`可能 / 也许 / 大概 / 倾向于` 是置信度，不是风格，自测里要有「请求可能已失败」
  必须干净的用例。
- **必须有 `--baseline N`**：存量文本现在硬违规 26 处、AGENTS.md 另有 51 处，没基线的门第一天就红。
  口径是「总数不得高于基线」，改完后把基线调低 —— 任何人新增一处就会被当场拦住。
- **必须有 `--self-test`**（并像另两条一样在 `par-test.sh` 里先跑自测）：
  扫描器自己坏了比没有它更危险。
- **接进 `scripts/par-test.sh` 的第 0 步**（与函数长 / 函数名两条并列，构建之前跑）。
- **加一条尺寸门**：`AGENTS.md` 超过预算（建议 15 KB，留 1 KB 余量）就失败 ——
  比文风严重得多，本次改完留出的余量不能被后来的增补吃掉。
- **脚本头声明边界**：它只查能机械判定的那部分，不比较原文与改写、不判断情态强度、
  不证明原意保留。零违规只说明这几项机械检查没发现问题（`prompt-delivery/notes.md` §6 的立场：
  为口味建测试是立场问题，所以只守机械那半）。

**五、输出侧的看护（手动，不进门禁）**：给 `scripts/audit.py` 加一个只读子命令，扫会话记录里的
模型回复，数套话与分号串句的出现率。它依赖会话样本，不适合当必过项。

**六、文档**：在 `docs/design-final/prompt-style.md` 续写一节 — 改法、前后字节与违规数、
残留违规的理由、新 lint 的用法与基线；并修掉其中「工具描述统一英文」的过期表述
（提交 `35f80c0` 已把全部文案中文化）。

### 范围外（明确不做的）

- 不动 `slot`、`Gate`、`Scope`、段序、工具表顺序与元数。
- 不改 `AGENTS.md` 的语义与章节顺序（谁负责什么、硬约束的边界、命令的用法一律不动）——
  只改措辞、删冗余、把细节挪进 `docs/`。
- 不改探索子 agent 的 `EXPLORE_REPORT_FORMAT`（读者是父模型，`path:line` 对它才有信息）。
- 不做「每轮注入提醒」（`prompt-delivery/notes.md` 已论证它贵一个数量级）。
- 不把外部 linter 的代码或文本搬进本仓（许可证）——自写的 lint 不受此限。
- 不动错误信息、日志这类**被当数据消费**的文本 —— 它们不面向人，不套这套规则。

### 关键场景

- 场景 1：模型读一条 543 字的 `remember` 指引，只记住七条约束里的一条。
- 场景 2：改完后句子变短、一条一事，字节数持平或小幅上涨（涨的是拆行带来的 `- ` 与换行）。
- 场景 3：模型答复变短、少套话与拼接句，但数字与限定语一个不少。
- 场景 4：用户让模型写小说或宣传语时，**文体不被这套规则压平**。

### 输出规则的作用域（防误伤）

规则约束的是「模型跟用户说话的形状」，不是「模型按用户要求产出的正文」；小说、文案、剧本是交付物，
要按用户要求写，剪掉的话正是它的手法。落法：

1. 在输出规则那段的开头写明前置条件：约束技术答复的形状，用户明确要创意文体时按用户要求来。
2. 已有的优先级不必新建：`<role>` 段写明「与通用指引冲突以本段为准」；用户明说的要求本来压过通用指引。
3. 两个无损出口：项目里放 `.yushan/SYSTEM.md` 会整份替换默认提示词；自定义 agent 的角色正文优先。
4. 不做机械校验 —— linter 分不清体裁，扫小说会全红。

**注意：机械 lint 只扫提示词文本（`prompt.rs` / `tool_prompts.rs` / `AGENTS.md`），不扫模型输出。**
输出侧只靠人工看和 `audit.py` 的只读统计（见「需求范围」里第五件）。

## 未澄清问题

已全部定下（2026-12-28 一轮问答），下面只列定下的口径，不再有等确认的项：

- [x] **linter 用途**：**自己写一条 lint 并接进 `par-test.sh`**（原先「只作一次性核对」的
      建议已推翻 —— 没有 lint 就没有持续看护）。不搬外部 linter 的代码（许可证）。
- [x] **验收判据**：以「约束一条不丢、每条能指出落点」为主，硬违规数作为参考
      （26 → 0 或逐个记下保留理由）。改完跑一次 `e2e_bench`，并加两个体裁任务看创意输出。
- [x] **字节预算**：提示词「拆行后总字节持平或小幅上涨」可以接受，判据是句子变短。
      **`AGENTS.md` 例外 —— 它要净减字节**（逼近 16 KiB 膨胀上限）。
- [x] **语言**：继续中文，不做语言切换。
- [x] **输出规则画线**：带反例的那几条就够，不做「严格档」（会压平创意输出）。
- [x] **`AGENTS.md`**：**本次一并改**，且一并加尺寸门。
- [x] **一次做完**：上面五件事（提示词文本 / 输出规则 / `AGENTS.md` / 自写 lint / 文档）
      在同一轮完成：因为它们在同一个缓存前缀上，分多批会让指纹与全部会话缓存多次失效。

## 后续建议

- 直接进实现（拆句只加字符串，不动结构），不必先出 `arch-design`；本节就是设计基线。
- 实现顺序：① 写 lint 并用它在改前取基线 → ② 改六块长文本与其余小块 →
  ③ 同步工具描述 → ④ 加输出规则 → ⑤ 改 `AGENTS.md`（净减）→ ⑥ 统一更新三处指纹与断言 →
  ⑦ 调低 lint 基线并确认门禁绿 → ⑧ 补文档。
- 行为效果：改完跑一次 `cargo test -p ys-agent --test e2e_bench -- --ignored`（`fact/1` 可判定任务），
  并加两个体裁任务。要是不方便跑，就在文档里直接记「未验证」，不要默默略过。
