# 系统提示词按受控中文改写 设计计划

> 设计来源：`docs/arch/prompt-ste-zh/context.md`（Phase 1 已核实并放行）。
> 判据前置文档：`docs/design-final/prompt-style.md`。

## 背景

- 提示词由 `apps/ys-agent/src/prompt.rs`（固定段与段序）与
  `apps/ys-agent/src/tool_prompts.rs`（28 个 guideline 块 + 每个工具的 snippet）拼出，
  落在**每轮不变的缓存前缀**里。
- 现状实测：含中文字面量 5,704 字符 / 2,692 汉字，用外部 linter 扫出 26 处硬违规
  （分号串动作 12、超 40 字长句 13、同义轮换 1），另有 22 处破折号连接。guideline 单块
  普遍 100–540 字一句话，最长 `REMEMBER_WHEN` 543 字含 13 条约束。
- `AGENTS.md` 走同一条通道（14,727 B / 2,412 汉字 / 51 处硬违规），
  且已用掉 16 KiB 注入上限的九成，超限会被整份静默跳过。
- 缺持续看护：没有提示词文本的 lint 门，改完这次仍会漂回去。

## 设计

**保结构、只改字面量。** `slot` 编号、`Gate`、`Scope`、声明顺序、工具表顺序与元数、
段序、`scope`/`gate` 语义一律不动；只改字符串内容。`GuidelineBlock.lines` 本来就是
字符串列表、`expand_guidelines` 每项渲染一行 `- {line}`，所以拆句只需在**同一个块内**
多加字符串，不动结构（`crates/ys-tool/src/plugin.rs`）。

**两条改写法：**

- 提示词与 `AGENTS.md` 按「中文-顺」档：结构规则全执行（一句一动作、主动语态、
  不用分号连接动作、去虚动词「进行/加以/作出 + 名词」、删套话与营销形容词、
  指令句 ≤ 25 字 / 说明句 ≤ 40 字），词汇规则只作方向。
- 一条长句拆成多行 `- ` 项；**每条约束改完要能指出它落在哪句**。
- 情态（可能 / 也许 / 有时 / 倾向于）是内容，原样保留；提示词是我们自己写的，
  含糊处**说清楚或删掉**，不照搬 STE「替原作者保守」的做法。

**`AGENTS.md` 另加两条：**

- **净减字节**（现有 14,727 B → 目标 ≤ 13 KB，留 ≥ 3 KB 余量）：优先删与 `docs/design.md`
  重复的约束摘要、与 `src/lib.rs` 重复的职责行，细节挪进 `docs/` 并留一行指针。
- **语义与章节顺序不动**（读者靠标题定位）；删节前先搜引用，别删掉别人指着的锚。

**输出规则**（`style_guidelines()`，只在主 agent 与通用子 agent 生效，`narrate == true`）：

- 新增 5 条带反例的规则：不用分号串两个动作；动作用动词说（不写「对日志进行分析」）；
  删套话与营销形容词；同一件事全篇一个名字；数字、范围限定、置信度原样保留。
- **开头一句作用域**：这些规则管技术答复的形状；用户明确要创意文体（小说、文案、剧本）
  时按用户要求来，本段不适用。linter 不扫模型输出（分不清体裁）。

**看护 lint**（新文件 `scripts/lint-prompt-text.py`，自己写，不搬外部代码）：

- 扫描源：`apps/ys-agent/src/prompt.rs`、`apps/ys-agent/src/tool_prompts.rs` 的中文字符串
  字面量，各适配器 `ToolSpec` 描述，以及 `AGENTS.md`。
- 从 Rust 源码里摘字符串：复用 `scripts/lint-fn-length.py` 的 `mask_rust` 思路
  （`lint-fn-name.py` 已通过 importlib 复用它，同法）。
- 规则（硬）：`semicolon` / `long-sentence`（默认 40 字，`--max-chars` 可设 25）/
  `nominalization` / `marketing-adjective` / `empty-phrase`。
  建议（只报不拦）：`passive-voice` / `compound-aspect` / `vague-word` / `dash-join`。
- **情态永不标记**；`--self-test` 里含「请求可能已失败」必须干净。
- `--baseline N`：总数不得高于基线（初始取改前实测值），改完调低。
- `--self-test` 与 `--json` / `--paths`（照 `lint-fn-name.py` 形状）；自测失败即整体失败。
- 接进 `scripts/par-test.sh` 第 0 步，与函数长度 / 函数名两条并列（先自测再跑检查）。
- 同脚本里加**尺寸门**：`AGENTS.md` 超过 15 KB 即失败。

**指纹锚点**：文本改动会让三个锚点失效，必须显式更新
（`prompt.rs:1937` 的 `15114857905984315001_u64`、`toolset.rs:932` 的 `fp_tools`、
`toolset.rs:937` 的 `fp_parent`）。**一次做完**，避免指纹与全部会话缓存反复失效。

## Phase 1 核实偏差（已在本计划内修正）

| # | context.md 原文 | 实际代码 | 处置 |
|---|---|---|---|
| A | 「26 个 guideline 块」 | 实测 28 个 `slot` 常量、28 个块（`REMEMBER_WHEN` 常量被引用两次：声明 + 测试断言） | 以 28 为准 |
| B | 「工具描述已统一英文」是过期表述 | `docs/design-final/prompt-style.md:33` 仍写「工具描述统一为英文」，而 `35f80c0` 已把全部文案中文化 | 本轮一并修正该句 |

## 涉及文件

- 新增: `scripts/lint-prompt-text.py`（自写 lint + `AGENTS.md` 尺寸门）
- 修改: `apps/ys-agent/src/prompt.rs`（固定段、`style_guidelines()`、`tail_guidelines()`、
  `EXPLORE_*`、`skill_section`、`channel_section`、指纹锚点、受影响断言）
- 修改: `apps/ys-agent/src/tool_prompts.rs`（28 块 guideline + 18 个工具的 snippet；
  `lines.len() == 1` 断言随拆句更新）
- 修改: `apps/ys-agent/src/toolset.rs`（`fp_tools` / `fp_parent` 锚点）
- 修改: `apps/ys-agent/tests/e2e_skills.rs`（`skill_section` 手抄镜像）
- 修改: `adapters/tools-basic/src/*.rs`、`adapters/tools-web/src/*.rs`、
  `adapters/tools-memory/src/tool.rs`、`adapters/tools-todo/src/tool.rs`、
  `apps/ys-agent/src/subagent.rs`（与 snippet 同为一份字串的 `ToolSpec` 描述）
- 修改: `AGENTS.md`（净减字节 + 改措辞）
- 修改: `scripts/par-test.sh`（第 0 步加一条 lint）
- 修改: `docs/design-final/prompt-style.md`（续写一节 + 修正过期句）

## 测试策略

### 测试合同（Phase 3 审查依据）

#### N1 · 提示词文本按受控中文改写，约束一条不丢
- **验收**: `python3 scripts/lint-prompt-text.py --paths apps/ys-agent/src/prompt.rs apps/ys-agent/src/tool_prompts.rs`
  — 硬违规 0（或逐个记录保留理由）；逐块核对原约束在新句子里都有落点（review 抽查 ≥ 8 块）
- **优先级**: 必测 · **验收人**: review subagent

#### N2 · 输出规则新增且带作用域
- **验收**: `cargo test -p ys-agent prompt` — 断言包含新增的输出规则与「创意文体按用户要求来」前置句；
  `main_system_prompt_body_is_byte_stable` 锚点已更新且通过
- **优先级**: 必测 · **验收人**: review subagent

#### N3 · snippet 与工具描述仍逐字一致
- **验收**: `cargo test -p ys-agent ocr_snippet_matches_adapter_description`、
  `subagent_snippet_is_verbatim`、`search_list_and_web_snippets_are_verbatim` 全通过
- **优先级**: 必测 · **验收人**: review subagent

#### N4 · `AGENTS.md` 净减字节且语义不变
- **验收**: `wc -c AGENTS.md` < 14,727 且 ≤ 15,360；lint 对它的硬违规下降；
  逐节对照改前版本确认无约束丢失（review 必做）
- **优先级**: 必测 · **验收人**: review subagent

#### N5 · 自写 lint 可运行且自测通过
- **验收**: `python3 scripts/lint-prompt-text.py --self-test` 退出 0（含「请求可能已失败」干净用例）；
  `--json` / `--baseline` / `--paths` 可用；`par-test.sh` 第 0 步调用它
- **优先级**: 必测 · **验收人**: review subagent

#### N6 · `AGENTS.md` 尺寸门生效
- **验收**: 构造 >15 KB 的临时 `AGENTS.md` 后 lint 退出码 1；正常大小退出 0
- **优先级**: 必测 · **验收人**: review subagent

#### N7 · 指纹锚点与受影响断言全部更新，全量测试绿
- **验收**: `./scripts/cargo-build.sh` 退出 0 且零告警；`./scripts/par-test.sh` 全绿
- **优先级**: 必测 · **验收人**: review subagent

#### N8 · `audit.py` 输出侧只读子命令
- **验收**: `python3 scripts/audit.py --help` 列出新子命令；能对会话目录跑出统计
- **优先级**: 可推迟 · **验收人**: review subagent

#### N9 · 文档更新
- **验收**: `docs/design-final/prompt-style.md` 含新增一节（改法 / 前后字节与违规数 /
  残留理由 / lint 用法与基线），且「工具描述统一为英文」过期句已修正
- **优先级**: 必测 · **验收人**: orchestrator

#### N10 · 推送到 master
- **验收**: `git push origin master` 成功，`git log origin/master..master` 为空
- **优先级**: 必测 · **验收人**: orchestrator

### 护栏（既有行为保持不变）

- **P1 结构不动**：`slot` 编号、`Gate`、`Scope`、声明顺序、段序、工具表顺序与元数逐字不变
  （`slots_are_unique`、工具表顺序断言通过）。
- **P2 前缀不变量**：空 catalogue 输出仍是任何非空输出的逐字节前缀
  （`prompt.rs` 既有断言通过）。
- **P3 门控不变**：某工具的 guideline 只在它（或 `AnyOf` 组）在场时出现 —— 既有
  `web_guidelines_appear_only_when_tools_present` 等断言通过。
- **P4 全量测试**：`./scripts/par-test.sh` 原有全部用例仍通过（含 `e2e_skills` 镜像）

### 测试框架与命令

- 单元测试：`./scripts/par-test.sh`（唯一入口，构建零 warning、函数长 ≤100 行、函数名 ≤32 字符）
- 构建：`./scripts/cargo-build.sh`
- 文本 lint：`python3 scripts/lint-prompt-text.py`（接进 `par-test.sh` 第 0 步）
- 变异：`python3 scripts/mutation.py`（若关键逻辑有注入点）

## 波及文档

- `docs/design-final/prompt-style.md`（续写 + 修正过期句）
- `docs/arch/prompt-ste-zh/context.md`（本计划来源，不改动）

## 风险与注意事项

- **缓存失效一次**：所有文本改动合在一轮做完，只让指纹失效一次。
- **断言面宽**：`prompt.rs` 130 处 `contains` 断言 + `toolset.rs` / `tests/` 30 余处，
  改文案的主要工作量在核对断言。
- **`snip` 与 `description` 两份手写**：改 snippet 必须同步适配器里的 description。
- **`lines.len() == 1` 断言**：拆句会让 `tool_prompts.rs:478` 失败，需更新。
- **`AGENTS.md` 是长期约定文件**：改写要保守，只改措辞、删冗余，不动语义。
- **不搬外部 linter 代码**（MITNC-1.0 附加条款）；规则思路可用，实现自己写。
