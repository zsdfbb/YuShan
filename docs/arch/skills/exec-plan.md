# Skills 支持执行计划

> 日期：2026-09-21
> 设计计划：[`../design-plans/2026-09-21-skills.md`](design-plan.md)
> 权威设计：[`../arch/skills/design.md`](../arch/skills/design.md) · 决策：[ADR-0019](../adr/0019-skills.md)
> 波次划分见 §3（同波文件集互不相交）。

## 0. 全局约束（每个任务都适用）

1. **`toolset.rs` 零改动**（偏差 D5）：`EXPECTED_ORDER` / `vec!` / 3 处 `assert_eq!(tools.len(), 9)`
   一律不动。工具仍是 **9 个**，`Request` 仍是 **7 个变体**。
2. **零新依赖**：不引 `regex` / `globset` / `walkdir` / `serde_yaml` / `tempfile`。
3. **既有测试断言逐字锁死**：`prompt.rs::test_custom_prompt_takes_precedence`、
   `toolset.rs` 的 3 处 `len()==9`、`commands.rs::test_help_text_lists_every_command` 的**意图**不得放宽
   —— 若因新签名必须改调用，只改**调用形式**，不改**断言强度**。
4. **测试隔离**：临时目录名含 `进程内原子序号 + process::id()`；进程级 env 改写走 `crate::test_env::env_lock()`；
   优先用**显式 `&Path`**（`scan(roots)`）绕开 env。
5. **文档、注释、commit message 用中文**；代码标识符用英文。
6. 每个 impl 任务若未单列配对 test 任务，**测试写在同一任务内**，测试文件见该任务「涉及文件」列的括注。

## 1. 任务表

| ID | type | 依赖 | 涉及文件 | 描述 |
|---|---|---|---|---|
| **T1** | impl | — | `crates/ys-component/src/limits.rs` | `RunLimits` 增 `pub fixed_prompt_tokens: usize`；`Default` 里置 **0**（`limits.rs` 的 `Default` 是穷尽字面量，必须显式补）。`RunLimits` 已是 `#[non_exhaustive]`，`RunLimits::new` 用 `..Default::default()`，其余仓内构造点全部走 `new`/`default` ⇒ 无连锁改动。**测试写在同一任务内**（同文件 `#[cfg(test)] mod tests`：默认值为 0；`RunLimits::new(n)` 保留 0）。 |
| **T2** | impl | T1 | `crates/ys-loop/src/basic.rs`、`crates/ys-loop/src/lib.rs` | 触发条件改为 `estimated + ctx.limits.fixed_prompt_tokens > policy.trigger_at(window)`（`basic.rs:140` 附近）。**R5 边界**：`ctx.limits.fixed_prompt_tokens >= policy.trigger_at(window)` ⇒ **跳过压缩**（早退在 `plan()` 之前，仍在 `ctx.model.complete` 之前 —— 与 ADR-0017 的承重耦合保持一致）。**不得**改 `CompactPolicy::trigger_at` 的签名或语义（P1 不变量 `trigger > keep` 不动）。**测试写在同一任务内**：测试模块在 `crates/ys-loop/src/lib.rs`（该文件的 `small_window_limits()` 等既有 helper 所在），两个文件同属「压缩触发」这一个逻辑单元。 |
| **T3** | impl | — | `apps/coding-agent/src/skills.rs`（**新建**） | 新模块全部：`SkillEntry` / `Scope` / `Budget` / `Catalogue`；`parse_frontmatter`（逐行状态机，**不用正则**，覆盖裸标量/引号/`>`/`>-`/字面块（`\|`、`\|-`）；`[`、`{` 开头判非字符串并产诊断；`description` 缺失或空 ⇒ 整条不加载；**两个 invocation 字段必须各自解析、互不合并**（默认均为 `true`）：`disable-model-invocation: true` ⇒ `model_visible = false`，`user-invocable: false` ⇒ `user_invocable = false` —— 是两个**独立** bool，**不得**合并成一个）；`scan(roots: &[PathBuf]) -> (Vec<SkillEntry>, Vec<String>)`（每 root 一层 `readdir`，含 `SKILL.md` 的目录即 skill，**不下探**；每份只**有界读前 4 KB**；目录缺失/无权限/空 ⇒ 静默零 skill）；`catalogue(raw, Budget)`（纯函数、无 IO：按 `command` 去重 **project > user 整条替换** + 被遮蔽诊断 → 按 `command` 升序稳定排序 → 按字节预算收 + `omitted` 计数）；`load_body(path, cap) -> Result<String, String>`；`expand_invocation(text, &[SkillEntry]) -> Option<String>`（`user_invocable: false` 不展开）。**测试写在同一任务内**：同文件 `#[cfg(test)] mod tests`（解析各形态、去重、预算、展开、非 UTF-8 不 panic）。 |
| **T4** | test | T3 | `apps/coding-agent/src/skills.rs` | **变异测试与边界专题**（补在 T3 的测试模块里，不新增文件）：① 删掉 `description` 守卫 ⇒ 用例必须变红；② 去重方向倒转成 user > project ⇒ 必须变红；③ 预算改按**字符**而非字节 ⇒ CJK 语料用例必须变红；④ BOM / CRLF / 无闭合 `---` / `metadata:` 顶格终止续行；⑤ `references/` `scripts/` 不下探；⑥ 同名遮蔽产出的诊断条数恰好 1。 |
| **T5** | impl | T3 | `apps/coding-agent/src/prompt.rs` | ① 新增 `pub fn has_custom_prompt(cwd: &Path) -> bool`（薄包装私有 `find_custom_prompt`，**不把它改 pub** —— 偏差 D2）；② `build_system_prompt(cwd, tools, catalogue: &Catalogue)` 在**最末尾**追加 `<available_skills>` 段（含逐字前言：用 `read` 打开 `location`、相对路径按 skill 目录解析、能力边界声明）；③ 自定义 prompt 短路时**不注入**（保留既有契约）。**测试写在同一任务内**（同文件测试模块）：**严格前缀不变量**（空 catalogue 的 prompt 是非空 catalogue 的 prompt 的逐字节前缀，变异：把段插到 guidelines 之后 ⇒ 必须变红）、`has_custom_prompt` 真/假两态、既有 4 条断言全绿。 |
| **T6** | impl | — | `crates/ys-tui-coding/src/view.rs` | 新增 `pub struct SkillEntry { pub command, pub label, pub description }`；`CodingView` 增**两个**字段：`pub skills: Vec<SkillEntry>` 与 `pub skills_omitted: usize`（后者 = `Catalogue.omitted`，是 R3 的可见性出口 —— 预算安全阀溢出时 `/status` 要能看见）。补**穷尽字面量**（偏差 D4）：全部显式写 `skills: Vec::new()` 与 `skills_omitted: …`，**不用 `..Default::default()`**；`Default` 与测试字面量给 `0`，`for_test` 给一个**非零值**（如 `3`）以便 T7 的 `status_text` 测试能覆盖 omitted 行。**字面量数量按实际搜索结果为准**（不照抄行号 —— 行号会随编辑漂移）：`grep -rn "CodingView {" crates/ys-tui-coding/src apps/coding-agent/src` **再加**搜 `Self {`（本文件的 `Default` / `for_test` 写的是 `Self {`）。**测试写在同一任务内**（同文件测试模块：`Default` 的 `skills` 为空且 `skills_omitted == 0`、`for_test` 可构造且 omitted 非零）。 |
| **T7** | impl | T6 | `crates/ys-tui-coding/src/commands.rs` | `parse(input: &str, skills: &[SkillEntry]) -> Action`：先走内置表，**未命中**且首 token 命中一条 `user_invocable` 的 skill ⇒ `Action::Request(Request::Prompt("/<command> <args>"))`（**原文、零展开**）；仍无命中 ⇒ 既有 `unknown_hint`。**内置命令 > skill** 是硬序（变异：把 skill 判定提到内置之前 ⇒ 「skill 名为 `status`」用例必须变红）。`help_text(skills)` / `command_help_text` 追加 skill 段（内置在前），`status_text` **增一行**显示 `view.skills_omitted`（R3：预算安全阀溢出后模型看不到的部分，用户要在 `/status` 看得见）。**测试写在同一任务内**（同文件测试模块）。 |
| **T8** | impl | T6, T7 | `crates/ys-tui-coding/src/completion.rs`、`crates/ys-tui-coding/src/events.rs` | `entries/matches/open` 收 `skills: &[SkillEntry]`：候选 = 内置表（在前）+ `user_invocable` 的 skill（升序），**与 `parse` 同源头**；`events.rs::submit` 把 `&app.view.skills` 传给 `parse`，`:131` 的 `completion::open` 同样传入。**测试写在同一任务内**（两个文件各自的测试模块：候选顺序、`open` 无命中即 `None`、既有 `matches("/")` 断言按新语义更新）。 |
| **T9** | impl | T6, T8 | `crates/ys-tui-coding/src/draw.rs`、`crates/ys-tui-coding/src/prompter.rs` | 纯机械接线：补 `CodingView` 穷尽字面量 `skills: Vec::new()` 与 `skills_omitted: 0`（`prompter.rs:204,217`、`draw.rs:883,925,950`，偏差 D4 —— **两个字段一起补**，数量以 `grep` 实际结果为准）；`draw.rs` 测试里的 `crate::completion::open("/")` 调用点补 skills 实参（`:1193,1233,1261,1280`）。**无新增测试** —— 验证 = 编译通过 + 既有 `draw.rs` / `prompter.rs` 测试全绿。 |
| **T10** | impl | T3 | `apps/coding-agent/src/config.rs` | `Config` 增 `pub skills: Vec<SkillEntry>`（默认空，`from_env` 里初始化）—— 承载启动期扫描结果，供 `app_loop` 的 `expand_invocation` 与 `main` 的 `fixed_prompt_tokens` 使用；**再增 `pub skills_omitted: usize`**（默认 0，与 `skills` 同处初始化）—— `catalogue` 预算收束的计数，供 T11 映射到 `CodingView.skills_omitted`（**C4 连带**，否则 `Catalogue.omitted` 在 `build_view` 里不可达）。**不写进 `state.json`**（app 会 `save()` 覆盖，见 context.md 模式 ①）。**测试写在同一任务内**（同文件测试模块：`from_env` 后 `skills` 为空）。 |
| **T11** | impl | T3, T6 | `apps/coding-agent/src/view.rs` | **`build_view` 的签名一个都不改** —— 它**已经**收 `cfg: &Config`（`view.rs:31`），设计明确「二者已持有 `Config`」。故**在 `build_view` 内部读 `cfg.skills` 与 `cfg.skills_omitted`** 完成映射，**调用点 0 处改动**（既有 6 处 `build_view` 调用点一律不动）。唯一要改的 `CodingView` 字面量是本文件那一处（`view.rs:71`）：补 `skills`（`cfg.skills` 映射到 tui 侧 `SkillEntry`，只取 `command` / `label` / `description` —— **路径不外泄**，body 由 app 侧读盘）与 `skills_omitted`（从 `Catalogue.omitted` 来）。**测试写在同一任务内**（同文件测试模块：`skills` / `skills_omitted` 透传、既有 6 处 `build_view` 调用点**不改即全绿**）。 |
| **T12** | impl | T3, T10, T11 | `apps/coding-agent/src/app_loop.rs` | `Request::Prompt(message)` 臂**只加一处**：`let message = skills::expand_invocation(&message, &config.skills).unwrap_or(message);` —— 位置必须在 `turns += 1` **之前**（展开后的正文是该回合真正的输入，且 transcript 回显的仍是原文）。**严禁**分叉回合启动路径（`set_context_window` / `run_turn` 不动）。**测试写在同一任务内**（同文件测试模块：`/name` 被展开成含 `<skill …>` 的 user 消息、非 skill 文本逐字节不变、既有 `every_request_variant_is_handled` 与 `prompt_refreshes_context_window_each_turn` 全绿）。 |
| **T13** | impl | T1, T2, T5, T10, T11 | `apps/coding-agent/src/main.rs` | 启动期装配：① `mod skills;`；② 紧跟 `load_user_config`（`:627` 附近）做 `skills::scan(&[cwd/.yushan/skills, ~/.yushan/skills])`，结果写进 `config.skills`；③ skill 诊断与 `toolset` 的 `hint` 在 `main` 里用 `"\n"` **拼接成一条**（偏差 D1：`merge_hints` 是私有 + 两源，**不得**改它）；④ `let mut limits = resolve_limits(&config)`（偏差 D3：`resolve_limits` 在 `:678` 早于 `build_system_prompt` 的 `:717`）—— 在 `:717` 之后追加 `limits.fixed_prompt_tokens = estimate_text_tokens(&system_prompt) + estimate_text_tokens(&serde_json::to_string(&specs).unwrap_or_default());`；⑤ R5：`fixed >= trigger_at(window)` ⇒ 追加一条明确提示；⑥ `Mode::Print` / `Mode::Json` 的 task 在交给 `run_print_mode` / `run_json_mode` **之前**调同一个 `expand_invocation`（三模式一致）；⑦ `build_system_prompt` 的调用点补 `&catalogue`，并把 `config.skills_omitted = catalogue.omitted` **写回**（T11 的映射源）。**测试写在同一任务内**（`main.rs` 既有测试模块：R5 提示、`fixed_prompt_tokens` 由 system prompt 派生、`-p` task 被展开）。 |
| **T14** | test | T13 | `apps/coding-agent/tests/skills_cli.rs`（**新建**） | 子进程 CLI 测试，照 `tests/degraded_search.rs` 的规约：`Command` + **per-child** `.env()`/`.env_remove()`（**不改父进程 env**）+ 超时即 panic。断言：① `-p`（无模型配置）下 skill 诊断出现在 **stderr**；② `--json` 下 **stdout 每一行都是合法 JSON**（纯净性，任何非 JSON 行即失败）；③ 空 skills 目录 ⇒ **无**诊断、行为不变。 |
| **T15** | test | T13 | `apps/coding-agent/tests/e2e_skills.rs`（**新建**） | **R8 对账**（`#[ignore]`，需 `YUSHAN_API_BASE` + `YUSHAN_API_KEY`）：同一请求跑两次（有 / 无 `<available_skills>` 段），比较真实 `Usage.input_tokens` 差，与 `estimate_text_tokens` 的静态估算对账；据此回看 `Budget.total_bytes` 与压缩阈值。**输出记进报告，不用静态估算替代真实 usage。** **性质 = 尽力而为**：`#[ignore]` 且依赖真实凭证，无凭证时直接跳过，**不得阻塞任何任务**；若对账结果拿不到，T16 / 报告中须**如实标注「未校准」**，不得用静态估算顶替。 |
| **T16** | impl | T9, T13 | `docs/arch/skills/final.md`（**新建**）、`CLAUDE.md` | **（Phase 4 Finalize，不在 Phase 3 波次内）** as-built 回写：模块表、启动期顺序、`prompt.rs` 签名变化、`RunLimits` 新字段、R8 的实测差值（T15 未跑则标注「未校准」）、与「设计-偏差 D1–D5」的最终对账。`CLAUDE.md` 更新：目录结构加 `skills.rs`、模块表加 `skills` 行、`RunLimits` 描述、测试计数。**依赖不含 T15** —— T15 是 `#[ignore]`，不得阻塞本任务。 |

## 2. 覆盖自查

- **每个 impl 都有配对的 test 任务或同任务测试**：T1/T2/T5/T6/T7/T8/T10/T11/T12/T13 均在**同任务内**写明测试文件；T3 配对 **T4**；T13 另配 **T14**（集成）与 **T15**（端到端）；T9 无新增测试（纯机械字面量补齐，验证 = 编译 + 既有测试全绿）；T16 是文档回写，无测试，且属 **Phase 4 Finalize**（**不在 Phase 3 波次内**）。
- **`test` 类型任务**：T4、T14、T15。其中 **T15 是尽力而为**（`#[ignore]` + 真实凭证），**不阻塞任何任务**；T16 已解除对它的依赖。
- **文件真实性**：所有既有路径均已核对存在；`新建` 标注 3 处（`apps/coding-agent/src/skills.rs`、`apps/coding-agent/tests/skills_cli.rs`、`apps/coding-agent/tests/e2e_skills.rs`）+ 1 处文档（`docs/arch/skills/final.md`）。
- **不变量守卫**：`toolset.rs` 不出现在任何任务里（D5）；新增协议变体 0；新工具 0；新 crate 0。

## 3. 建议波次

同波内**文件集互不相交**。

| 波次 | 任务 | 并集文件 | 说明 |
|---|---|---|---|
| **W0** | T1、T3、T6 | `crates/ys-component/src/limits.rs` · `apps/coding-agent/src/skills.rs` · `crates/ys-tui-coding/src/view.rs` | 三个**无依赖的根**：压缩字段、skill 领域模块、TUI 视图字段。 |
| **W1** | T2、T4、T5、T7、T10 | `crates/ys-loop/src/basic.rs`+`lib.rs` · `apps/coding-agent/src/skills.rs` · `apps/coding-agent/src/prompt.rs` · `crates/ys-tui-coding/src/commands.rs` · `apps/coding-agent/src/config.rs` | 依赖全部落在 W0。T4 依赖 T3（跨波复用同一文件，允许）。 |
| **W2** | T8、T11 | `crates/ys-tui-coding/src/completion.rs`+`events.rs` · `apps/coding-agent/src/view.rs` | T8 依赖 T7（W1），T11 依赖 T6（W0）+T3（W0）。 |
| **W3** | T9、T12、T13 | `crates/ys-tui-coding/src/draw.rs`+`prompter.rs` · `apps/coding-agent/src/app_loop.rs` · `apps/coding-agent/src/main.rs` | 三个收口任务：TUI 字面量、回合展开、启动装配。T13 依赖 T1/T2/T5/T10/T11 全部就绪。 |
| **W4** | T14、T15 | `apps/coding-agent/tests/skills_cli.rs` · `apps/coding-agent/tests/e2e_skills.rs` | 两个新建测试文件，互不相交；依赖 T13 的启动装配。**T15 是尽力而为**（`#[ignore]` + 真实凭证）：无凭证即跳过，**失败不阻塞** Phase 3 收口。 |

**Phase 3 结束于 T14 / T15。** **T16（`docs/arch/skills/final.md` + `CLAUDE.md` 回写）属工作流 Phase 4 Finalize，不在本表波次内** —— 依赖 T9 + T13，**不依赖 T15**（T15 的 R8 值拿不到就标注「未校准」）。

**关键路径**：T3 → T11 → T13 → T14（4 跳）。T15 尽力而为，不在关键路径上、不阻塞任何任务。
**最大并行度**：W1 的 5 个任务。

## 4. 完成判据

1. `cargo test --workspace` 全绿（既有 731 条**一条不红**）；
2. `cargo clippy --all-targets` 零 warning；
3. `git diff --stat` 中 **`apps/coding-agent/src/toolset.rs` 无改动**；
4. 系统提示的**严格前缀不变量**与「`fixed_prompt_tokens = 0` ⇒ 压缩行为逐字节不变」两条断言在位；
5. `-p` / `--json` 的 stdout 纯净性由 `tests/skills_cli.rs` 钉住。
