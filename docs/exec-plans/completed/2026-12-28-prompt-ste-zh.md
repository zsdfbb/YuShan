# 系统提示词按受控中文改写 执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 单元 = 一个可独立验证的不变量 / 契约，不是「一个目录」。

## 上下文引用
参考设计计划：`docs/design-plans/2026-12-28-prompt-ste-zh.md`
上下文：`docs/arch/prompt-ste-zh/context.md` · 判据：`docs/design-final/prompt-style.md`

## 接口冻结（soft 依赖的前提）
- 新脚本 `scripts/lint-prompt-text.py` — 顶层契约：参数 `--self-test` / `--json` /
  `--baseline N` / `--paths <files>` / `--max-chars N` / `--disable <rules>`；退出码 0=通过、1=失败。
- `AGENTS.md` 的章节标题与顺序 — 冻结（读者靠标题定位）。
- `prompt.rs` / `tool_prompts.rs` 的结构 — 冻结：`slot` 编号、`Gate`、`Scope`、声明顺序、
  段序、工具表顺序与元数一律不动（本计划所有单元只改字符串字面量）。
- 三个指纹锚点的**位置**冻结（`prompt.rs` 的 `main_system_prompt_body_is_byte_stable`、
  `toolset.rs` 的 `fp_tools` / `fp_parent`），值随 U2 一次性更新。

## 基线
- **基线 ref**: `<baseline.sh 填写>`
- **工作区快照**: `<baseline.sh 填写>`

## 执行单元一览

> 单元数为 3：三个单元的文件集互不相交，可全并行。
> U2 把「提示词改写 + 输出规则 + 指纹锚点」合并为一个单元，因为它们同在 `prompt.rs` 上。

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | 自写 lint 能扫提示词文本并带 `--baseline`；`AGENTS.md` 超 15 KB 即失败；接进 `par-test.sh` 第 0 步 | `scripts/lint-prompt-text.py`, `scripts/par-test.sh` | — | M | deep |
| U2 | 28 块 guideline 与 snippet 按受控中文改写 + 新增 5 条输出规则与作用域句 + 三处指纹锚点与断言镜像更新；结构一字不动 | `apps/ys-agent/src/tool_prompts.rs`, `apps/ys-agent/src/prompt.rs`, `apps/ys-agent/src/toolset.rs`, `apps/ys-agent/tests/e2e_skills.rs`, `adapters/tools-basic/src/*.rs`, `adapters/tools-web/src/*.rs`, `adapters/tools-memory/src/tool.rs`, `adapters/tools-todo/src/tool.rs`, `apps/ys-agent/src/subagent.rs` | — | L | deep |
| U3 | `AGENTS.md` 净减字节（≤13 KB）且语义、章节顺序不变 | `AGENTS.md` | — | M | deep |

## 单元详情

### U1 — 自写 lint 与 `AGENTS.md` 尺寸门  [deep]

- **涉及文件**: `scripts/lint-prompt-text.py`（新建）、`scripts/par-test.sh`（第 0 步加一条）
- **不变量**:
  - `--self-test` 退出 0；自测含「请求可能已失败」必须干净（情态永不标记）。
  - `--baseline N`：硬违规总数 > N 时退出 1；≤ N 退出 0。
  - `AGENTS.md` 超 15,360 B 时退出 1。
  - `--json` / `--paths` / `--max-chars` / `--disable` 可用。
  - 只读、无第三方依赖（照 `lint-fn-length.py` 的形状）；复用 `mask_rust` 摘 Rust 字符串
    （类似 `lint-fn-name.py` 的 importlib 加载）。
- **测试场景**: 干净文本 / 每类违规各造一例 / 情态句不标 / baseline 边界 / 超限文件 /
  自测失败路径 / `par-test.sh` 接线后仍能跑通
- **验证命令**:
  - `python3 scripts/lint-prompt-text.py --self-test` — 期望退出 0
  - `python3 scripts/lint-prompt-text.py --json --paths apps/ys-agent/src/tool_prompts.rs` — 期望合法 JSON
  - `./scripts/par-test.sh 8` — 期望全绿（含新 lint 自测）
- **变异要求**:
  - 把 `empty-phrase` 的词表删空 ⇒ 自测里「套话必须命中」用例红。
  - 去掉 `--baseline` 比较 ⇒ baseline 边界用例红。
  - 去掉情态白名单 ⇒ 「请求可能已失败」用例红。

### U2 — 提示词 28 块 guideline / snippet 改写 + 输出规则 + 锚点更新  [deep]

- **涉及文件**: `apps/ys-agent/src/tool_prompts.rs`、`apps/ys-agent/src/prompt.rs`、
  `apps/ys-agent/src/toolset.rs`、`apps/ys-agent/tests/e2e_skills.rs`、
  `adapters/tools-basic/src/*.rs`、`adapters/tools-web/src/*.rs`、
  `adapters/tools-memory/src/tool.rs`、`adapters/tools-todo/src/tool.rs`、
  `apps/ys-agent/src/subagent.rs`
- **不变量**:
  - 28 个 `slot` 常量、`Gate`、`Scope`、声明顺序、段序、工具表顺序与元数逐字不变。
  - 每条约束改完能指出落点（review 抽查 ≥ 8 块）；情态不变。
  - `snippet` 与适配器 `description` 仍逐字一致。
  - 空 catalogue 输出仍是任何非空输出的逐字节前缀。
  - 输出规则新增 5 条带反例的规则 + 一句作用域前置（创意文体按用户要求来），
    只在 `narrate == true` 渲染。
  - 三处指纹锚点与 `e2e_skills.rs` 的 `skill_section` 镜像同步更新。
- **测试场景**: 逐块（最长 6 块必查）改前改后约束对照；`lines.len()` 断言随拆句更新；
  `web_guidelines_appear_only_when_tools_present` 等门控断言仍绿；
  `style_guidelines` 断言含作用域句；`ocr_snippet_matches_adapter_description` 仍绿
- **验证命令**:
  - `python3 scripts/lint-prompt-text.py --paths apps/ys-agent/src/prompt.rs apps/ys-agent/src/tool_prompts.rs`
    — 期望硬违规 0（或逐条记录保留理由）
  - `./scripts/cargo-build.sh -p ys-agent` — 期望退出 0 且零告警
  - `./scripts/par-test.sh 8 -- ys-agent` — 期望全绿
- **变异要求**:
  - 把某块 guideline 的一条约束删掉 ⇒ 对应 `contains` 断言红。
  - 拆句后把 `lines.len() == 1` 断言改回 1 ⇒ 断言红（确认它确实守住「一块一行」）。
  - 指纹不改 ⇒ `main_system_prompt_body_is_byte_stable` 红。

### U3 — `AGENTS.md` 净减字节 + 改措辞  [deep]

- **涉及文件**: `AGENTS.md`
- **不变量**:
  - 字节数 ≤ 13,000（改前 14,727）；章节标题与顺序不变；每一条约束仍能找到。
  - 先搜引用再删（`docs/arch/*/context.md`、代码注释点名「见 AGENTS.md」的锚不能删）。
- **测试场景**: 逐节改前改后对照；`wc -c`；lint 违规下降（等 U1 的 lint 就绪后复跑）
- **验证命令**:
  - `wc -c AGENTS.md` — 期望 ≤ 13000
  - `./scripts/par-test.sh 8` — 期望全绿
- **变异要求**:
  - 从「硬性约束」删掉一条（如权限不可变）⇒ review 必抓（这是语义回归，不是文本改动）。
  - 把 `AGENTS.md` 撑到 15,500 B ⇒ U1 的尺寸门红（U1 落地后复跑确认）。

## 验证清单
- [ ] 每个不变量都有对应用例，且能被破坏后变红
- [ ] `bash /home/zs/.yushan/skills/sequential-workflow/scripts/check-dag.sh docs/exec-plans/2026-12-28-prompt-ste-zh.md` — PASS
- [ ] `docs/design-final/prompt-style.md` 续写 + 过期句修正
- [ ] `audit.py` 输出侧只读子命令（可推迟）
- [ ] 推送到 master（Phase 5）
