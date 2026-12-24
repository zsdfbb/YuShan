# 第一批低风险改进 — 设计计划

## 背景
- `tmp/new.md` 前六章 24 条经逐条核实，筛出 6 条低风险、按既有设计即可落地的改进：
  1. 回合中 `/agent <name>` 静默排队，无反馈行（`/plan`、Shift+Tab、`/clear` 均有先例）；
  2. `/agent` 补全候选只有内置命令与 skill，不含 agent 名字（数据源 `AgentView.agents` 已在 View）；
  3. `/resume` 浮层看不到 token，而 `SessionMeta` 首行已有 `input_tokens` / `output_tokens`；
  4. `TODO_MAINTAIN` 未禁止重复渲染计划内容（`plan` 角色也渲染该块）；
  5. `NARRATE` 未给「单次或少量 read」免更新例外；
  6. `LiveSubagents` 只计在跑数，无并发上限（ADR-0022 已定并发 4 + 排队，槽位数写进 guideline 故须编译期常量）。
- 6 项均不改对外协议语义，不引入破坏性 schema 变更。

## 设计
- **U1（TUI 反馈 + 补全）**：
  - `events.rs` `dispatch` 的 `Action::Request` 分支在 `Request::SetAgent` 且 `app.is_turning` 时补一行 `TranscriptLine::System("已请求切换到 agent …，将在本回合结束后生效…")`，置 `app.follow = true`，照常 `send_request`；与 Shift+Tab 路径口径一致。
  - `completion.rs` 的 `open_with_skills` / `auto_open_with_skills` / `matches_with_skills` / `entries_with_skills` 增 `agents: &[AgentEntry]` 参数（或新增 `*_with_agents` 变体保留旧测试调用）；候选 = 内置命令 + skill + `/agent <name>` 专属项（仅当首 token 为 `/agent`，replacement 为 `/agent <name> `，display 为 `/agent <name>  — <description>`）。`app.rs:461` 与 `events.rs:379` 传入 `&app.view.agent.agents`。
- **U2（会话列表 token）**：
  - `SessionSummary` 增 `input_tokens: u32`、`output_tokens: u32`（`#[serde(default)]` 保证老 JSON 兼容）；`ys-wiring/src/sessions.rs:56-71` 从首行 `SessionMeta` 解析并带出，`capabilities.rs:674-693` `session_summary` 同步。
  - `prompter.rs:207-213` `session_label` 在 `<id> · <title> · <相对时间>` 后追加 ` · <in>/<out> tok`（无数据时 `0/0` 或省略由实现定，但 id 必须完整前置，反解契约不变）。
- **U3（提示词 + 并发配额，合并以共用 FNV 锚）**：
  - `tool_prompts.rs` `slot::TODO_MAINTAIN` 增「不重复渲染计划内容」；`slot::NARRATE` 增「单次或少量 read 免更新」；`slot::SUBAGENT_PARALLELISM` 的数字继续引用 `ys_component::DEFAULT_MAX_PARALLEL_TOOLS`（单一真值，不改常量值）。
  - `subagent.rs` `LiveSubagents` 用 `tokio::sync::Semaphore`（容量 = `DEFAULT_MAX_PARALLEL_TOOLS`）实现并发上限与排队：`enter` 改为 `async fn enter(self: &Arc<Self>) -> LiveGuard`，在 `tokio::spawn` 之前 acquire，`LiveGuard::drop` 释放 permit；`count()` 测试辅助保留。超限排队而非报错，符合 ADR-0022 决策 14。
  - 显式更新 `prompt.rs:1633` `main_system_prompt_body_is_byte_stable` 锚点；`toolset.rs` `fp_tools` / `fp_parent` 不变（工具描述未改）。

## 涉及文件
- 修改: `crates/ys-tui-coding/src/events.rs`, `crates/ys-tui-coding/src/completion.rs`, `crates/ys-tui-coding/src/app.rs`
- 修改: `crates/ys-protocol/src/session.rs`, `crates/ys-wiring/src/sessions.rs`, `apps/ys-agent/src/capabilities.rs`, `crates/ys-tui-coding/src/prompter.rs`
- 修改: `apps/ys-agent/src/tool_prompts.rs`, `apps/ys-agent/src/subagent.rs`, `apps/ys-agent/src/prompt.rs`, `apps/ys-agent/src/toolset.rs`

## 测试策略

### 测试合同（Phase 3 审查依据）
#### N1: 回合中 `SetAgent` 有反馈行
- **验收方法**: `cargo test -p ys-tui-coding` — 新增单测断言 `TranscriptLine::System` 含「已请求切换」且仍发 `Request::SetAgent`
- **优先级**: 必测
- **验收人**: review subagent

#### N2: `/agent` 补全含 agent 名字且不影响既有命令补全
- **验收方法**: `cargo test -p ys-tui-coding completion` — 新增单测断言 `/agent` + Tab 出 agent 候选与 replacement，旧用例全绿
- **优先级**: 必测
- **验收人**: review subagent

#### N3: `SessionSummary` 带 token 且浮层反解契约不变
- **验收方法**: `cargo test -p ys-protocol -p ys-wiring -p ys-tui-coding -p ys-agent` — roundtrip、首行解析、`session_label` 反解全绿
- **优先级**: 必测
- **验收人**: review subagent

#### N4: 提示词增补与 FNV 锚同步
- **验收方法**: `./scripts/par-test.sh` — `main_system_prompt_body_is_byte_stable`、`fp_tools`、`fp_parent` 与全量测试全绿（后两者不变即通过）
- **优先级**: 必测
- **验收人**: review subagent

#### N5: 并发上限 = 4 且排队不报错
- **验收方法**: `cargo test -p ys-agent subagent` — 新增单测：4 个 permit 占满时第 5 个 `enter` pending，释放一个后成功；全量测试全绿
- **优先级**: 必测
- **验收人**: review subagent

#### 护栏: 既有行为不变
- **验收方法**: `./scripts/par-test.sh`、`python3 scripts/lint-fn-length.py`、`python3 scripts/lint-fn-name.py` — 全绿；`python3 scripts/mutation.py --list` 注入点不失效
- **优先级**: 必测
- **验收人**: review subagent

### 测试框架与命令
- 单元测试：`cargo test -p ys-tui-coding -p ys-protocol -p ys-wiring -p ys-agent`
- 全量：`./scripts/par-test.sh`
- Lint：`python3 scripts/lint-fn-length.py`、`python3 scripts/lint-fn-name.py`

## 波及文档
- `docs/design-final/coding-agent-tui.md`（`/agent` 反馈与补全）
- `docs/design-final/runtime-resume.md`（`SessionSummary` 带 token）
- `docs/design-final/prompt-style.md`（提示词增补）
- `docs/design-final/subagent-async.md`（并发上限）

## 风险与注意事项
- `completion.rs` 既有 9 条补全测试钉死候选表，新增 agent 段须保持内置命令在前、skill 居中，避免破坏 `/` 浮层顺序断言。
- `session_label` 的 id 必须完整前置，尾部追加 token 不得影响 `prompter.rs` 反解。
- 提示词改动会破 `main_system_prompt_body_is_byte_stable`，须显式更新；`prompt-style` 判据要求只往现有块加行、slot 编号不动。
- `LiveSubagents::enter` 改 async 后须在所有 `tokio::spawn` 前 acquire，守卫必须覆盖全部退出路径（RAII `Drop` 释放 permit）。
