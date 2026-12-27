# 自学习回路（知识分层）— As-built

> 性质：**实际建成记录**（as-built）。只写当前代码的样子。
> 决策依据：[ADR-0098](../adr/0098-self-learning-reflection-loop.md)。
> 设计输入：[`docs/arch/knowledge-layers/design-learning.md`](../arch/knowledge-layers/design-learning.md)
> （评审 [`review.md`](../arch/knowledge-layers/review.md)）。
> 设计计划：`docs/design-plans/completed/2026-12-27-knowledge-layers.md`。
> 执行计划：`docs/exec-plans/completed/2026-12-27-knowledge-layers.md`（U1–U4）。
> 日期：2026-12-27

## 一句话

回合结束后让**父 agent 自己**再跑一回合（同 system prompt 字节、同工具表、同模型 ⇒ 命中前缀缓存），
把跨会话仍然成立的事实写进记忆。攒够 **10 个用户回合**或 **15 次工具迭代**才跑一次，本回合模型
自己写过就清零；用户主动说「记住 X」或敲 `/remember` 则当回合就学（不看计数）。

## 1. 模块与公开 API

### 1.1 `adapters/tools-memory/`（改）

| 项 | 形态 |
|---|---|
| `Scope` | `enum { Project, User }`，`Scope::parse(&str) -> Option<Scope>`（只认 `project` / `user`） |
| `MemoryStore::open_with_profile` | `fn(roots: &[PathBuf], profile_path: Option<PathBuf>) -> Arc<Self>`（`open` = `open_with_profile(roots, None)`） |
| `MemoryStore::add_in` / `revise_in` / `retire_in` | `fn(&self, scope: Scope, id: &str, text: &str, source: Option<&str>)` |
| `MemoryStore::profile_snapshot` / `profile_block` | 画像层的镜像（按 `id` 升序）/ 渲染块（空则空串） |
| `render::user_profile_block` | `fn(&[MemoryEntry]) -> String`，`<user_profile>\n- …\n</user_profile>`；空 ⇒ `""` |
| `store::profile_block_from_file` | `fn(&Path) -> String`（启动期直接从磁盘读，不经 store） |
| `RememberTool` | spec 的 `required` 加 `scope`；`parse` 缺 / 错值一律拒（文案列 `user` / `project`）；`report` 的「已用 n/24」按**落点**取计数 |

画像真值文件是 `~/.yushan/USER.md`（**不在** `memory_roots` 里 —— 那两处是 `.../memory/` 目录）。
配额**各自独立**：画像 24 条 / 单条 160 B，与项目记忆共用同一组常量（`MAX_ENTRIES` / `MAX_TEXT_BYTES`）。
退役归档走同目录的 `USER.retired.md`。

### 1.2 `apps/ys-agent/src/reflect.rs`（新，1024 行含测试）

| 项 | 形态 |
|---|---|
| `LEARN_TURNS` / `LEARN_ITERS` | `10` / `15`（常量，不立配置项） |
| `ALLOWED` | `["remember", "read", "grep", "find", "ls"]` |
| `ReflectState` | `{ turns_since_memory: u32, iters_since_skill: u32 }`，`tick(rounds)` / `reset()` |
| `Gate` / `should_reflect` | 五个输入（`learn` / `completed` / `explicit` / 两计数 / 历史占比）的纯函数判据 |
| `ApprovalGate` | `ApprovalHandler`：非白名单 ⇒ `Denied{ reason }`（列出自名单 + 说「不要重试」） |
| `run_reflect` | 复盘回合本体：`MemorySession` + `NoopEventSink` + `timeout(2s, run_turn_with(…))` |
| `plan_reflect` / `PlanCtx` / `Plan` | 同步判据（**生产路径的唯一入口**）；发开始行前必须先问它 |
| `finish_reflect` | 跑复盘、归零计数、返回结果行（开始行由调用方发） |
| `TurnSummary` | 本回合摘要（`completed` + `rounds`） |
| `START_LINE` / `outcome_line` | 状态行两段文案（`⟳ 复盘中…` / `✓ 学到 N 条` \| `✓ 学完，没值得记的`） |
| `called_remember(messages, since)` | 本回合（**从 `since` 起**）调过 `remember` 吗（写后清零的判据） |
| `is_explicit_request` | 关键词判据（「记住」「记下来」「以后都」…），不调模型 |
| `derive_id` | `/remember` 的 `id` 派生（FNV-1a 高 32 位，`r-xxxxxxxx`） |
| `count_writes(messages)` | 数复盘**会话**里成功的 `ToolResult`（工具结果在 `Role::User` 消息里） |

### 1.3 `crates/ys-runtime/src/agent.rs`（改）

`Agent::specs()` / `Agent::limits()` 两个访问器；`Agent::run_turn_with(input, ports, approval_override, limits_override)`
—— 本次调用**临时**换审批器与 limits，本体那两份不动。`run_turn` = `run_turn_with(input, ports, None, self.limits.clone())`。

复盘靠它复用父 `Agent` 本体：**system prompt / 工具表 / 模型都是同一份** ⇒ 前缀逐字节一致（M1）。

### 1.4 `apps/ys-agent/src/{config.rs,prompt.rs}`（改）

- `Config::learn_enabled()` —— 缺省 **`true`**（只认 `config.toml` 的 `learn`）。
- `Config::memory_enabled()` —— 缺省由 `false` 改为 **`true`**（自学习回路的前提：关了就写不进去）。
  关掉后 `remember` 不装、回合边界不注入，行为回到今天。
- `config::user_profile_path()` —— 随 `--config` 派生（`ConfigPaths::user_profile`，由 `main` 播种）；
  未播种时回落 `~/.yushan/USER.md`。
- `build_base_blocks` 在 `<project_context>` 之后拼画像段；**空则一字不加**（M8）。

### 1.5 三个入口与可见性

| 入口 | 触发点 | 状态行文案去向 |
|---|---|---|
| TUI | `app_loop.rs` 的 `handle_prompt` 末尾（追问链之后） | `Outbound::Output` → TUI 挂 `status_note`（3 秒） |
| `-p` | `main.rs` 的 `run_print_mode` 收场处 | **stderr** |
| `--json` | `main.rs` 的 `run_json_mode` 收场处 | **stderr** |

**不新增 `AgentEvent` / `Outbound` 变体**：状态行靠 `ys_protocol::is_status_note(text)` 的前缀约定
（`⟳` / `✓ 学到` / `✓ 学完`）与普通命令输出区分。

### 1.6 `/remember <user|project> <一句话>`

TUI 命令表新增一条（24 条）；`parse_remember` 要求显式 `scope`（缺 / 错值给本地提示），
`Request::Remember { scope, text }`；app 侧 `handle_remember` 直接 `add_in`（不过模型、不看计数），
`id` 由 `derive_id` 派生。

**落点取向：默认 `user`。** `project` 写在 `<cwd>/.yushan/memory/MEMORY.md` —— 它在用户仓库的
工作区里，而 `.yushan/` 不在任何 `.gitignore` 中（`docs/arch/persistent-memory/design.md:395`）
⇒ 写 `project` 就是写进 git。所以三处写入文案（复盘指令 `reflect::INSTRUCTION`、
`remember` 指引 `tool_prompts.rs`、工具 spec `tool.rs`）一律：**`user` 是默认**，
`project` 只留给「换个仓库就不成立」的本仓事实，并明说它会进 git；`/remember` 的命令描述与
用法提示同口径。拿不准则 `user` —— 个人习惯不得默认落到项目仓库里。

## 2. 判据与计数

```
每回合结束（`plan_reflect`，同步）：
  if !completed                          : return Skip  // 取消 / 失败的回合**不推进**计数
  state.tick(本回合轮数)                                  // turns += 1, iters += rounds
  if 本回合模型调过 remember:  state.reset(); return Skip  // 写后清零（M5″）
  if !learn                              : return Skip  // 开关关
  if !explicit ∧ !(turns ≥ 10 ∨ iters ≥ 15): return Skip  // 计数未到阈（M5′）
  if 历史估算 / 窗口 > 0.6                : return Skip  // 防复盘回合自身触发压缩
  if 模型未配置                           : return Skip  // 一条输出都不发
  → Plan::Run{model}

  （调用方）发 START_LINE —— 开始行在 await **之前**落地
  finish_reflect: run_reflect() → state.reset() → 返回 outcome_line(wrote)
  （调用方）发结果行
```

`explicit`（用户说「记住 X」/ `/remember`）**绕过计数但不绕过** 开关、`completed`、历史占比与模型存在性。
`explicit` 判据只认两种形态：**首行以 cue 开头**，或**整段 ≤40 字且含 cue** ——
不对整段 `-p` 任务正文做 `contains`（那会让长任务每回合都算显式入口）。

## 3. 基础设施踩坑（改这条线必读）

1. **本仓 `core.bare=true`**（历史遗留）⇒ `git status` / `git diff` 会报「必须在一个工作区中运行」。
   所有 git 命令要写成 `git --git-dir=.git --work-tree=. <subcmd>`。
2. **`remember` 的 spec 改动会平移 `fp_parent` 指纹锚**（`apps/ys-agent/src/toolset.rs`）：
   加 `scope` 后该锚必须重算，否则 `prefix_fingerprint_is_anchored_and_stable` 红。
3. **`memory_enabled()` 的缺省翻转**是这次唯一动到「既有契约」的地方。它由设计 D7 直接推出
   （自学习默认开 ⇒ 记忆随之默认开，否则复盘无处可写），原有测试 `test_memory_enabled_reads_config_only`
   已随之一并改写（「默认必须开」）。
4. **`crates/ys-loop` 的 `token::estimate_session_tokens`** 是历史占比判据的取数口。

## 4. 不变量与变异靶

| 编号 | 不变量 | 变异靶 | 用例 |
|---|---|---|---|
| M1 | 复盘与父同 system prompt 字节 / 同 spec JSON / 同 model | 复盘重建第二份提示文本 | `reflect_reuses_the_same_agent_prefix` |
| M2 | 工具限制在运行期（工具数不变、非白名单得 `is_error`） | `ApprovalGate` → `AutoApprove` | `non_whitelisted_tool_is_denied_at_runtime_not_pruned` + `whitelisted_tool_still_runs` |
| M3 | 结果不回灌主会话 | 把复盘历史写进真 session | `reflect_does_not_grow_the_parent_session` + `reflect_does_not_leak_into_the_session_file`（端到端） |
| M4 | 复盘写入与父同一 `Arc<MemoryStore>` | 复盘另建 `MemoryStore::open` | `reflect_write_is_visible_in_the_same_store` |
| M5′ | 10 个用户回合 / 15 次迭代跑一次 | 去掉计数 | `below_threshold_never_reflects` 等 4 条 |
| M5″ | 本回合调过 `remember` ⇒ 计数归零且不跑 | 去掉写后清零分支 | `wrote_this_turn_resets_counters_and_skips_reflect` |
| M6 | `scope` 必填、落点唯一 | 缺省落 `project` | `missing_scope_is_rejected_with_legal_values` 等 |
| M7 | 画像有界（24 条 / 160 B）且与记忆各自独立 | 满时静默截断 / 共享配额 | `profile_quota_is_independent_from_memory_quota` / `profile_full_rejects_and_feeds_back` |
| M8 | 画像为空 ⇒ 系统提示逐字节如今天 | 空也渲染标签 | `empty_profile_adds_not_a_single_byte` |
| M9 | 显式入口不被计数拦 | 显式入口塞进计数闸 | `explicit_ignores_the_counters` / `explicit_entry_reflects_with_zero_counters` / `slash_remember_writes_profile_without_calling_the_model` |
| M10 | 复盘可见：开始行在 await 之前发出；不新增协议变体；`-p` 下在 stderr | 新增事件变体 / 开始行拧到 stdout | `triggered_reflect_emits_exactly_two_lines` + `run_reflect_reports_the_real_write_count` + TUI `reflect_lines_go_to_status_note_not_transcript` + `print_stdout_has_no_reflect_status_line`（含「stderr 真的出现 ⟳」前置） |
| M11 | 未到阈一条输出都不发 | 未到阈也发 `⟳` | `below_threshold_emits_no_output_at_all` + `a_normal_turn_emits_no_reflect_output` |
| M12 | 落点取向：**默认 `user`**，`project` 只留给本仓事实，且文案点明它会进 git | 文案退回「偏好用 user / 本仓用 project」的无取向措辞 | `reflection_instruction_defaults_to_the_user_layer` |

## 5. 已知不足

- **`-p` / `--json` 的触发点在 `follow_up_step` 返回 false 的分支**：单回合任务（大多数）走得到，
  **追问链后面的回合不走**（链还在跑时学太早）。这是有意的。
- **`/remember` 只在 TUI （斜杠命令）可用** —— `-p` / `--json` 没有命令通道（同其他斜杠命令）。
- **`/remember` 的 `id` 从正文派生**：同文 ⇒ 同 id ⇒ 第二次会被 `DuplicateId` 拒。用户换一种说法才行。
- **技能落点（`scope=skill`）仍是壳**：`Scope` 是闭集，第二个值将来加时走同一条路。
- **`-p` / `--json` 的显式入口只认关键词**（无 `/remember`）：判据来自展开前的原始任务文本。
