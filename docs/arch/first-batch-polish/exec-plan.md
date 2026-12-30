# 第一批低风险改进 — 执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。

## 上下文引用
参考设计计划：`docs/design-plans/2026-12-24-first-batch-polish.md`

## 接口冻结（soft 依赖的前提）
- `SessionSummary { id, path, mtime, title, input_tokens: u32, output_tokens: u32 }` — `#[serde(default)]` 向后兼容
- `completion::open_with_skills(input: &str, skills: &[SkillEntry], agents: &[AgentEntry]) -> Option<CompletionState>` — 新增 `agents` 参数
- `completion::auto_open_with_skills(input: &str, cursor: usize, skills: &[SkillEntry], agents: &[AgentEntry]) -> Option<CompletionState>`
- `LiveSubagents::enter(self: &Arc<Self>) -> LiveGuard` — 改为 `async fn`，RAII 守卫 `Drop` 释放 permit；容量 = `ys_component::DEFAULT_MAX_PARALLEL_TOOLS`

## 基线
- **基线 ref**: `<baseline.sh 填写>` · **工作区快照**: `<baseline.sh 填写>`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | 回合中 `/agent` 有「已请求切换」反馈行，`/agent` 补全含 agent 名字且不破既有命令补全顺序 | `crates/ys-tui-coding/src/events.rs`, `crates/ys-tui-coding/src/completion.rs`, `crates/ys-tui-coding/src/app.rs` | — | M | deep |
| U2 | `SessionSummary` 带出首行 token，浮层标签仍以完整 id 前置且反解成功 | `crates/ys-protocol/src/session.rs`, `crates/ys-wiring/src/sessions.rs`, `apps/ys-agent/src/capabilities.rs`, `crates/ys-tui-coding/src/prompter.rs` | — | M | deep |
| U3 | 提示词两处增补 + 并发上限 4 排队生效，三个 FNV 锚同步更新且全量测试绿 | `apps/ys-agent/src/tool_prompts.rs`, `apps/ys-agent/src/subagent.rs`, `apps/ys-agent/src/prompt.rs`, `apps/ys-agent/src/toolset.rs` | — | L | deep |

## 单元详情

### U1 — TUI 反馈行与 agent 名补全  [deep]
- **涉及文件**: `crates/ys-tui-coding/src/events.rs`, `crates/ys-tui-coding/src/completion.rs`, `crates/ys-tui-coding/src/app.rs`
- **测试场景**: `Action::Request(SetAgent)` 回合中补 System 行 + `follow=true` + 照常发请求；`/agent` + Tab 出 agent 候选且 replacement 正确；`/` 浮层顺序不变；`auto_open` 完整命令不弹判据不变
- **验证命令**:
  - `cargo test -p ys-tui-coding` — 全绿
  - `python3 scripts/lint-fn-length.py` 与 `python3 scripts/lint-fn-name.py` — 全绿
- **变异要求**: 删掉 `SetAgent` 反馈行分支 → 新增反馈行用例必须变红；删掉 agent 候选段 → `/agent` 补全用例必须变红

### U2 — 会话列表带 token  [deep]
- **涉及文件**: `crates/ys-protocol/src/session.rs`, `crates/ys-wiring/src/sessions.rs`, `apps/ys-agent/src/capabilities.rs`, `crates/ys-tui-coding/src/prompter.rs`
- **测试场景**: `SessionSummary` JSON roundtrip（含老 JSON 缺省 token）；`sessions::list` 与 `capabilities::session_summary` 从首行带出 token；`session_label` 含 token 且 `resolve_session_pick_at` 反解成功
- **验证命令**:
  - `cargo test -p ys-protocol -p ys-wiring -p ys-tui-coding -p ys-agent` — 全绿
  - `python3 scripts/lint-fn-length.py` 与 `python3 scripts/lint-fn-name.py` — 全绿
- **变异要求**: 把 `SessionSummary` 的 token 恒置 0 → 首行解析用例必须变红；把 `session_label` 的 id 截短 → 反解用例必须变红

### U3 — 提示词增补与并发配额  [deep]
- **涉及文件**: `apps/ys-agent/src/tool_prompts.rs`, `apps/ys-agent/src/subagent.rs`, `apps/ys-agent/src/prompt.rs`, `apps/ys-agent/src/toolset.rs`
- **测试场景**: `NARRATE` 例外文案与 `TODO_MAINTAIN` 补条生效；`fp_tools` / `fp_parent` / `main_system_prompt_body_is_byte_stable` 锚同步；4 个 `LiveGuard` 占满时第 5 个 `enter` pending、释放后成功；`take_dispatch_slot` 既有上限不变
- **验证命令**:
  - `./scripts/par-test.sh` — 全绿
  - `python3 scripts/lint-fn-length.py` 与 `python3 scripts/lint-fn-name.py` — 全绿
- **变异要求**: 把 `Semaphore` 容量改为 1 或去掉 acquire → 并发排队用例必须变红；删掉提示词补条 → 锚点用例必须变红

## 验证清单
- [ ] 每个不变量都有对应用例，且能被破坏后变红
- [ ] `bash scripts/check-dag.sh /home/zs/Develop/YuShan/docs/exec-plans/2026-12-24-first-batch-polish.md` — PASS
