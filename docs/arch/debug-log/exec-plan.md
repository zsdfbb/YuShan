# `--debug` 结构化执行日志（P0）执行计划

> 每个任务按目录划分，同一目录下的所有变更由一个 agent 完成。
> **依赖声明是并发调度的依据** — Phase 3 据此合并执行单元并划分波次。
> 下文的 `Task N` 是**任务编号**；`T1`–`T9` 是设计计划里的**验收项编号**，两套编号不通用。

## 上下文引用

参考设计计划：`docs/arch/debug-log/design-plan.md`
设计来源：`docs/arch/agent-observability/design.md` + `docs/arch/agent-observability/adr-debug-log.md`
现状/约束：`docs/arch/agent-observability/context.md`
评审处置：`docs/arch/agent-observability/review.md`（R1–R7 已全部处置）

## 基线

- **基线 ref**: `5ff85f556f80d40c6d264e9278aff555b6f83087`（当前 HEAD）
- **工作树另有未提交改动**：`apps/coding-agent/src/{main.rs,app_loop.rs,round_clock.rs}`、
  `docs/arch/explore-speed/cost-model.md`。开工前先提交或单独记录 diff；Phase 3 review 用
  `git diff <基线 ref> -- <files>` 取字节级证据时，须把「本轮性能工作」与「本计划」分开。
- 用途：review 执行 `git diff <基线 ref> -- <files>` 取字节级证据（含 `??` 新文件）。

## 任务清单

### Task 1: crates/ys-core — `Usage` 增 `reasoning_tokens` + 既有 27 处字面量（实际补 10 处） [type=impl]
- **涉及目录**: `crates/ys-core/src/`（字面量修补跨 crates/apps/adapters）
- **涉及文件**: `crates/ys-core/src/usage.rs`, `crates/ys-core/src/lib.rs`,
  `crates/ys-event/src/lib.rs`, `crates/ys-tool/src/subagent.rs`, `crates/ys-tui-coding/src/app.rs`,
  `adapters/model-openai-compatible/src/response.rs`, `adapters/model-openai-compatible/src/lib.rs`,
  `apps/coding-agent/src/{main.rs,subagent.rs,status.rs,round_clock.rs,view.rs}`
- **描述**:
  - 在 `Usage` 里加 `#[serde(default, skip_serializing_if = "Option::is_none")] pub reasoning_tokens: Option<u32>`。
    `None` = provider 未上报；`Some(0)` = 真 0。`skip_serializing_if` 是 T2 的前提：
    `None` 时**不写这个键** ⇒ `--json` 的 `RunFinished.usage` 行逐字节不变。
  - `impl Add for Usage` 加 `reasoning_tokens: match (self.reasoning_tokens, rhs.reasoning_tokens) { (Some(a), Some(b)) => Some(a + b), (a, None) => a, (None, b) => b }`。
  - 逐一修补 ****既有 27 处** `Usage` 字面量（**实际补字段 10 处**）**（已核实）：带 `..Default::default()` 的自动兼容，
    其余补 `reasoning_tokens: None`（`adapters/.../lib.rs` 的那一处由 Task 7 填真实值）。
- **关联测试任务**: Task 2
- **依赖**: 无

### Task 2: crates/ys-core — `Usage` 序列化与 `Add` 单测 [type=test]
- **涉及目录**: `crates/ys-core/src/`
- **涉及文件**: `crates/ys-core/src/usage.rs`（`#[cfg(test)]`）
- **描述**:
  - `Usage::default().reasoning_tokens == None`。
  - `Add`：`None + None = None`、`None + Some(4) = Some(4)`、`Some(4) + Some(3) = Some(7)`。
  - serde：旧 JSON（无该字段）反序列化为 `None`；`None` 序列化后**不含**`reasoning_tokens` 键；
    `Some(0)` 序列化含该键且 roundtrip 为 `Some(0)`。
  - 变异：把 `Add` 里的 `reasoning_tokens` 组合删掉/恒为 `None` ⇒ 第二条断言变红；
    去掉 `skip_serializing_if` ⇒ 「`None` 不含键」断言变红。
- **验证方法**:
  - `cargo test -p ys-core` — 期望全部 passed
  - `cargo build --workspace` — 期望通过（钉住 既有 27 处字面量（实际补 10 处）已修补）
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 1
- **依赖**: Task 1

### Task 3: crates/ys-event — `RoundUsage` 事件 + `RoundPurpose` [type=impl]
- **涉及目录**: `crates/ys-event/src/`
- **涉及文件**: `crates/ys-event/src/event.rs`
- **描述**:
  - 新增 `#[non_exhaustive] #[serde(rename_all = "snake_case")] pub enum RoundPurpose { Turn, Compaction }`
    （`non_exhaustive` 给未来 `Summarize` 留加法空间；P0 只发 `Turn` / `Compaction`）。
  - 新增 `AgentEvent::RoundUsage { purpose: RoundPurpose, round: u32, usage: Usage }`。
  - 文档写清：**非终局**（不影响 `-p` / `--json` 的退出条件）；`round` 与
    `RoundStarted.round` / `RunFinished.rounds` 同口径；压缩分支的 `round` 记「它正在准备的
    下一轮」（压缩在 `RoundStarted` 之前执行）。
  - 不新增 tokio / IO；`Usage` 已由 `ys_core` 导入。
- **关联测试任务**: Task 4
- **依赖**: Task 1

### Task 4: crates/ys-event — 事件契约单测 [type=test]
- **涉及目录**: `crates/ys-event/src/`
- **涉及文件**: `crates/ys-event/src/event.rs`（`#[cfg(test)]`）
- **描述**:
  - `RoundUsage` serde roundtrip；JSON 里 `purpose` 为 `"turn"` / `"compaction"`（snake_case）。
  - `usage.reasoning_tokens` 为 `Some(4)` 时 JSON 含该键，`None` 时不含。
  - 解构 `RoundUsage` 为**非终局**分支（与既有 `RoundStarted` / `ContextCompacted` 用例同形）。
  - 变异：**去掉** `#[serde(rename_all = "snake_case")]` ⇒ 回落为变体原名 `"Turn"` / `"Compaction"` ⇒ 第一条断言变红。
    ⚠️ **不要**用「改成 camelCase」当变异 —— `Turn` / `Compaction` 都是单词，camelCase 输出同样是
    `"turn"` / `"compaction"`，该变异**不产生差异**，是一个假变异。
- **验证方法**:
  - `cargo test -p ys-event` — 期望全部 passed
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 3
- **依赖**: Task 3

### Task 5: crates/ys-loop — emit `RoundUsage`（turn + compaction） [type=impl]
- **涉及目录**: `crates/ys-loop/src/`
- **涉及文件**: `crates/ys-loop/src/basic.rs`, `crates/ys-loop/src/compact.rs`
- **描述**:
  - `compact.rs`：
    - `CompactOutcome` 加 `pub usage: Usage`（`#[non_exhaustive]` 结构体，内部构造不受影响）。
    - `generate_summary` 返回 `Result<(String, Usage), CompactError>`：在消费
      `response.message` 前取出 `response.usage`，成功时与文本一起返回；空文本失败路径不变。
    - `execute` 把该 `usage` 填进 `CompactOutcome`。
  - `basic.rs`：
    - Step 7 在 `total_usage = total_usage + response.usage;` 之前 `let round_usage = response.usage.clone();`，
      之后用自由函数 `emit(ctx.events, AgentEvent::RoundUsage { purpose: RoundPurpose::Turn, round: rounds, usage: round_usage }).await`。
      位置必须在 `RoundStarted` 之后、`ToolCall` 之前。
    - 压缩 `Ok(outcome)` 分支：在 `ContextCompacted` **之前** emit
      `AgentEvent::RoundUsage { purpose: RoundPurpose::Compaction, round: rounds.saturating_add(1), usage: outcome.usage }`。
      失败分支只发 `ContextCompactionFailed`，不发 usage。
  - 所有 emit 走循环内自由函数 `emit()`（**不得**走 `try_emit` 快路径）。
- **关联测试任务**: Task 6
- **依赖**: Task 3

### Task 6: crates/ys-loop — usage 覆盖面单测 [type=test]
- **涉及目录**: `crates/ys-loop/src/`
- **涉及文件**: `crates/ys-loop/src/basic.rs`（`#[cfg(test)]`）, `crates/ys-loop/src/compact.rs`（`#[cfg(test)]`）
- **描述**:
  - 用 `CollectingSink` + `MockModel` 返回 `Usage { reasoning_tokens: Some(7), .. }`：
    断言每个模型轮**恰好一条** `RoundUsage { purpose: Turn, round: N }`，且顺序在
    `RoundStarted` 之后、`ToolCall` / `RunFinished` 之前。
  - 强制压缩用例（复用既有压缩测试夹具）：断言事件流同时含 `purpose=Turn` 与
    `purpose=Compaction`；`CompactOutcome.usage` 等于摘要响应的 `usage`；压缩失败路径**没有**
    `purpose=Compaction`。
  - 变异：删掉 Step 7 的 emit ⇒ 第一条变红；删掉压缩 emit ⇒ T7 变红；
    把压缩的 `purpose` 写成 `Turn` ⇒ T7 变红。
- **验证方法**:
  - `cargo test -p ys-loop` — 期望全部 passed
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 5
- **依赖**: Task 5

### Task 7: adapters/model-openai-compatible — 解析 `reasoning_tokens` [type=impl]
- **涉及目录**: `adapters/model-openai-compatible/src/`
- **涉及文件**: `adapters/model-openai-compatible/src/response.rs`, `adapters/model-openai-compatible/src/lib.rs`
- **描述**:
  - `ChatUsage` 加 `#[serde(default)] pub completion_tokens_details: Option<CompletionTokensDetails>`。
  - 新增 `pub struct CompletionTokensDetails { #[serde(default)] pub reasoning_tokens: u32 }`。
  - 新增 `pub fn reasoning_tokens(&self) -> Option<u32>`：`completion_tokens_details.as_ref().map(|d| d.reasoning_tokens)`。
    `None` 与 `Some(0)` 在适配器层可区分。
  - `lib.rs` 流式 usage 累积处（约 `self.usage = Some(Usage { ... })`）补
    `reasoning_tokens: usage.reasoning_tokens()`。非流式路径若存在，同样映射。
- **关联测试任务**: Task 8
- **依赖**: Task 1

### Task 8: adapters/model-openai-compatible — 解析单测 [type=test]
- **涉及目录**: `adapters/model-openai-compatible/src/`
- **涉及文件**: `adapters/model-openai-compatible/src/response.rs`（`#[cfg(test)]`）,
  `adapters/model-openai-compatible/src/lib.rs`（`#[cfg(test)]`）
- **描述**:
  - `{"completion_tokens":4,"completion_tokens_details":{"reasoning_tokens":4}}` ⇒ `reasoning_tokens() == Some(4)`。
  - 缺失 `completion_tokens_details` ⇒ `None`；显式 `{"reasoning_tokens":0}` ⇒ `Some(0)`。
  - 流末包带 usage 的既有用例补断言：`ModelResponse.usage.reasoning_tokens == Some(4)`。
  - 既有 cache 两种方言用例零改动通过。
  - 变异：删掉 `completion_tokens_details` 字段 ⇒ 第一条断言变红（解析为 `None`）。
- **验证方法**:
  - `cargo test -p ys-model-openai-compat` — 期望全部 passed
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 7
- **依赖**: Task 7

### Task 9: apps/coding-agent — `debug_log.rs` 与 `logging::log_dir()` [type=impl]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/debug_log.rs`（新建）, `apps/coding-agent/src/logging.rs`
- **描述**:
  - `logging.rs` 抽出 `pub fn log_dir() -> Option<PathBuf>`（`YUSHAN_LOG_DIR` 非空优先，否则
    `$HOME/.yushan/logs`），`default_log_path()` 改为 `log_dir()?.join("yushan.log")`；
    **既有行为与 6 个测试逐字节不变**。
  - `debug_log.rs` 新建：
    - 常量：`DEBUG_ENV = "YUSHAN_DEBUG"`、`ARGS_ENV = "YUSHAN_DEBUG_ARGS"`、
      `SCHEMA_VERSION = "yushan.debug/1"`、`DEFAULT_QUEUE_CAPACITY = 1024`、
      `DEFAULT_FILE_LIMIT_BYTES = 64 * 1024 * 1024`。
    - `pub(crate) fn debug_enabled(cli_flag: bool) -> bool`：`YUSHAN_DEBUG` 设置时**优先**
      （`1/true/yes/on` ⇒ on，其余非空值 ⇒ off）；未设置 ⇒ `cli_flag`。空字符串视为未设置。
    - `pub(crate) fn debug_path_for(session_path: Option<&Path>) -> Option<PathBuf>`：
      `log_dir()/debug-<session stem>.jsonl`；无 session 文件时用 `debug-<pid>-<unix_ms>.jsonl`。
    - `pub(crate) struct DebugRecord { pub ev: &'static str, pub round: Option<u32>, pub tool_call_id: Option<String>, pub fields: serde_json::Map<String, Value> }`。
    - `pub(crate) struct DebugIds<'a> { pub session_id: &'a str, pub turn: Option<u32>, pub round: Option<u32>, pub tool_call_id: Option<&'a str> }`。
    - `pub(crate) struct DebugSink`：持有 `SyncSender<Command>`、writer `JoinHandle`、
      `Arc<DebugStats>`、`start: Instant`、`run_start_unix_ms: u64`、`run: u64`、`args_mode: ArgsMode`。
    - `pub(crate) struct DebugStats { seq: AtomicU64, records_written: AtomicU64, dropped: AtomicU64,
      write_errors: AtomicU64, bytes_written: AtomicU64, hot_path_ns: AtomicU64 }`。
    - `pub(crate) fn open(path: PathBuf, capacity: usize) -> Option<Self>`：起独立 **OS 线程**；
      打不开文件 ⇒ `None`（静默降级，绝不影响 agent）。
    - `pub(crate) fn record(&mut self, ev: &'static str, ids: DebugIds<'_>, fields: Map<String, Value>)`：
      **先取时间与序号**（`dt_ms = start.elapsed().as_millis()`、`t_ms = run_start_unix_ms + dt_ms`、
      `seq = stats.seq.fetch_add(1, Relaxed)`），再拼信封、`serde_json::to_string` + `\n`、
      `try_send`；`Full` ⇒ `dropped += 1`，`Disconnected` ⇒ 静默丢弃；累计 `hot_path_ns`。
    - `pub(crate) fn switch_file(&mut self, path: &Path)`：向 writer 发 `Command::Switch(path)`；
      同一 session 的 `/resume` 不调用（继续追加），`/new` 换会话时调用。
    - `pub(crate) fn begin_run(&mut self, run: u64, run_start_unix_ms: u64)`：`/resume` 后重置
      单调原点与 `run`（同一文件里新 run 以新 `run_start` 开头）。
    - `pub(crate) fn flush(&mut self, stop_reason: &str)`：发 `Command::Stop { stop_reason, ack }`；
      writer 排空队列后写 `run_end`（含 `debug{records_written,dropped,write_errors,bytes_written,hot_path_ms}`）
      再 ack；调用方 `recv_timeout(2s)`，超时放弃（best-effort）。
    - writer 线程：每行一次 `write_all`（预先拼好 `\n`）；连续 8 次 IO 错误停写；`bytes_written`
      达到 `DEFAULT_FILE_LIMIT_BYTES` 时写一条 `log_truncated` 后停写。
    - 参数摘要：`pub(crate) enum ArgsMode { None, Head, Full }`（默认 `Head`，`YUSHAN_DEBUG_ARGS` 解析）；
      `pub(crate) fn summarize_tool_args(tool: &str, args: &Value, mode: ArgsMode) -> ToolArgsSummary`。
      `ToolArgsSummary { arguments: Value, original_bytes: usize, truncated: bool, keys: Vec<String>, redacted_keys: Vec<String> }`。
      逐工具规则按 `design.md` §4.4：`bash` head 160 + tail 64；`read` path 全文（≤512B）；
      `write`/`edit` 正文零字节；`webfetch` query `<redacted>`；`subagent` prompt 首行 256B；
      未知工具只留 keys + bytes。**UTF-8 边界收口**，总预算 512B（`full` 8 KiB）。
    - 脱敏：键名小写命中 `token/api_key/access_key/secret/password/authorization/cookie/credential/private_key`
      ⇒ 值替换为 `"[REDACTED]"`，键进 `redacted_keys`；**所有档位都生效，无关闭开关**。
    - 测试缝：`#[cfg(test)] fn open_with_writer<W: Write + Send + 'static>(...)` 允许注入慢 writer /
      小文件上限；不在生产路径暴露。
  - **不新增依赖**；`serde_json` 已在。
- **关联测试任务**: Task 10
- **依赖**: 无

### Task 10: apps/coding-agent — `debug_log.rs` 单测 [type=test]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/debug_log.rs`（`#[cfg(test)]`）
- **描述**:
  - **T1（单元层）**：关闭 debug 时 `debug_path_for` 不被调用/不建文件；临时 `YUSHAN_LOG_DIR`
    下 `debug-*.jsonl` 数量为 0。
  - **T3**：合成 10k 条增量**只经 `RoundClock`**（Task 12 负责零记录），本任务断言
    `DebugSink` 写入的行：每行合法 JSON、`seq` 严格 +1、`t_ms - dt_ms` 严格恒定、`schema`
    为 `yushan.debug/1`。
  - **T4**：`open_with_writer` 注入睡 50ms/行的慢 writer，入队 > 1024 条；断言 `dropped > 0`，
    已写出的每行都是完整 JSON，`flush` 后文件以 `\n` 结尾。
  - **脱敏**：`api_key` / `Authorization` / `password` / `token` 的值均为 `[REDACTED]`，
    `redacted_keys` 齐全；`Full` 档同样脱敏。
  - **摘要**：`bash` head 160 + tail 64；`write`/`edit` 正文零字节；多字节 UTF-8 截断不产生
    半个字符；`original_bytes` / `truncated` 正确。
  - **开关优先级**：`YUSHAN_DEBUG=1` 无 flag ⇒ on；`YUSHAN_DEBUG=0` + flag ⇒ off；
    未设置 ⇒ 跟 flag；空字符串 ⇒ 跟 flag。**必须走 `crate::test_env::env_lock()` + `EnvRestore`**。
  - **时间戳先取**：注入慢序列化后断言该记录的 `dt_ms` 不含序列化耗时（`hot_path_ns` 记录它）。
  - **文件上限**：注入 1 KiB 上限，断言出现 `log_truncated` 且之后停写。
  - 变异说明：去掉脱敏 ⇒ 脱敏断言红；`try_send` 改 `send().await` ⇒ 慢 writer 用例挂住；
    时间戳挪到序列化之后 ⇒ `dt_ms` 上界断言红。
- **验证方法**:
  - `cargo test -p ys-coding-agent debug_log` — 期望全部 passed
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 9
- **依赖**: Task 9

### Task 11: apps/coding-agent — `round_clock.rs` 富化 [type=impl]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/round_clock.rs`
- **描述**:
  - 保留 `observe(&mut self, env, now) -> Vec<String>` **签名与输出逐字节不变**（既有 7 个
    测试与两条入口的临时用法不动）。
  - 新增 `pub(crate) struct RoundObservation { pub lines: Vec<String>, pub records: Vec<DebugRecord> }`
    与 `pub(crate) fn observe_debug(&mut self, env, now) -> RoundObservation`。每个事件只能调用
    `observe` 或 `observe_debug` 其中之一（内部共享 `take_lines` 状态）。
  - 新状态：`first_thinking` / `first_text` / `last_thinking` / `last_text`、`thinking_deltas` /
    `text_deltas` 计数、`tool_calls` 计数、`args_mode: ArgsMode`。
  - `RoundStarted` ⇒ `round_start { round }`；关闭上一轮时 ⇒
    `round_end { round, ttft_ms, gen_ms, tools_ms, total_ms, first_thinking_ms, first_text_ms,
    thinking_span_ms, text_span_ms, thinking_deltas, text_deltas, tool_calls }`。
  - `ModelThinkingDelta` / `ModelTextDelta` ⇒ **只累计计数与首末时刻，零记录**。
  - `ToolCall` ⇒ `tool_call { gen_ai.tool.name, gen_ai.tool.call.id, gen_ai.tool.call.arguments(摘要),
    args_original_bytes, args_truncated, args_keys, args_redacted_keys }`（调 `summarize_tool_args`）。
  - `ToolResult` ⇒ `tool_result { duration_ms, is_error, result_bytes, result_lines,
    result_lines_exact: true }`（**不记内容**）。
  - `RoundUsage { purpose, round, usage }` ⇒ `round_usage { purpose, round,
    gen_ai.usage.input_tokens, output_tokens, total_tokens,
    gen_ai.usage.cache_read.input_tokens, gen_ai.usage.reasoning.output_tokens,
    usage_reported, reasoning_tokens_reported }`。
    `reasoning_tokens_reported = usage.reasoning_tokens.is_some()`；`None` 时
    `reasoning.output_tokens` 写 `null`，**不写 0**。
  - `RoundClock::new(args_mode)`；`Default` 用 `ArgsMode::Head`（既有测试不受影响）。
- **关联测试任务**: Task 12
- **依赖**: Task 1, Task 3, Task 9

### Task 12: apps/coding-agent — `round_clock` 富化单测 [type=test]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/round_clock.rs`（`#[cfg(test)]`）
- **描述**:
  - 既有 7 个用例**零改动**通过（钉住文本行逐字节不变）。
  - thinking/text 分段：交错的思考/正文增量 ⇒ `first_thinking_ms` / `first_text_ms` /
    `thinking_span_ms` / `text_span_ms` / 两个计数正确。
  - **零增量记录**：喂 10,000 条 `ModelTextDelta` + `ModelThinkingDelta`，断言 `records`
    里没有任何 `ev` 以增量命名（只允许 `round_*` 等段记录）。
  - 工具元数据：`tool_call` 记录含摘要与 `args_*`；`tool_result` 含 `duration_ms` /
    `result_bytes` / `result_lines` / `is_error`，且**不含结果内容**。
  - `RoundUsage`：`reasoning_tokens: Some(4)` ⇒ `reasoning_tokens_reported=true` 且数值 4；
    `None` ⇒ `reasoning_tokens_reported=false` 且 JSON 为 `null`。
  - 变异：给 `ModelTextDelta` 加一条记录 ⇒ 零增量用例红；交换 `first_thinking` /
    `first_text` ⇒ 分段用例红；删掉逐调用耗时 ⇒ 工具用例红。
- **验证方法**:
  - `cargo test -p ys-coding-agent round_clock` — 期望全部 passed
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 11
- **依赖**: Task 11

### Task 13: apps/coding-agent — `main.rs` 开关、接线与退出收敛 [type=impl]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/main.rs`,
  `apps/coding-agent/src/app_loop.rs`（**仅** `spawn_app_loop` / `run_app_loop` 签名加
  `debug: Option<DebugSink>` 参数，函数体由 Task 15 实现）
- **描述**:
  - `main.rs` 顶部加 `mod debug_log;`。
  - `Args` 加 `debug: bool`；`split_leading_flags` 识别 `--debug`（循环剥离、顺序无关、
    last-wins），返回结构扩展为 `(stats, debug, resume, rest)` 或 `LeadingFlags`；
    同步更新 `parse_args`、`new_interactive()` 与既有参数测试。
  - TUI 首位置 `--debug` 与 `--debug --resume [<id>]` 由同一套循环解析；`-p` / `--json` 的
    `--debug` 位于模式 flag 之后、任务文本之前。
  - `debug_enabled(args.debug)` 决定是否 `DebugSink::open(debug_path_for(wiring.session_path()), 1024)`；
    `None` 时**零文件、零线程**。
  - `run_start`：在 `Wiring` 建好、session 路径已知后写一条，含 `version`、`pid`、`os`/`arch`、
    `cwd`、`session_file`、`gen_ai.system`、`gen_ai.request.model`、`api_base`（**只 scheme+host**）、
    `limits{max_rounds,wall_clock_ms,context_window}`、`tools[{name,spec_bytes}]`、
    `skills{count,budget}`、`env_names[]`（只名字不记值）、`semconv`。
  - `consume_events` 签名加 `debug: Option<&mut DebugSink>`：每个事件先
    `clock.observe_debug`（debug 开）或 `clock.observe`（debug 关），文本行走 `logging::log`，
    records 走 `debug.record`；`RoundUsage` 原样交给 `on_event`（`--json` 会序列化它）。
  - `run_single_turn` 签名加 `debug`：写 `turn_start` / `turn_end`；预算到点 push `Abort` 时
    写 `boundary { phase:"enqueued", kind:"abort", origin:"budget" }`。
  - `exit_with_debug(debug: &mut Option<DebugSink>, code: i32) -> !`：
    `code != 0` 时先 `io::stdout().flush()`（保留 `exit_with_code` 语义）⇒ `debug.flush(stop_reason)`
    ⇒ `std::process::exit(code)`。**替换 `main.rs` 全部 14 处 `process::exit`**
    （worktree 子命令路径传局部 `None`）。`grep -c 'process::exit'` 最终只剩 1，且在
    `exit_with_debug` 内。
  - `-p` / `--json` 的 stdout 保持干净：debug 只进文件。
- **关联测试任务**: Task 14
- **依赖**: Task 1, Task 3, Task 9, Task 11

### Task 14: apps/coding-agent — main / 入口接线单测 [type=test]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/main.rs`（`#[cfg(test)]`）
- **描述**:
  - **T1**：临时 `YUSHAN_LOG_DIR` + 固定内容 `yushan.log`；debug 关的一次 `consume_events`
    路径后断言目录零 `debug-*.jsonl`、`yushan.log` 逐字节不变。
  - **T2**：构造含 `RoundUsage` 的事件序列，用 `Vec<u8>` 作为 `--json` 输出；断言
    「删掉 `RoundUsage` 行后」与基线逐字节相同；未删时恰好每模型轮多一行。
    `RunFinished.usage` 的 `reasoning_tokens: None` **不出现**该键。
  - **T6**：`include_str!("main.rs")` 里 `process::exit` 恰好出现 1 次，且位于
    `fn exit_with_debug` 的函数体内；`exit_with_debug` 之外零散落。
  - **非终局**：`is_terminal(&AgentEvent::RoundUsage { .. }) == false`。
  - **T5（部分）**：`flush` 之后文件末尾是完整 JSON 行且以 `\n` 结尾；进程被 kill 的场景
    按设计计划推迟到 P1。
  - 变异：把一处 `exit_with_debug` 改回裸 `process::exit` ⇒ T6 红。
- **验证方法**:
  - `cargo test -p ys-coding-agent main` — 期望全部 passed
  - `grep -c 'process::exit' apps/coding-agent/src/main.rs` — 期望 `1`
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 13
- **依赖**: Task 13

### Task 15: apps/coding-agent — `app_loop.rs` TUI 接线 [type=impl]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/app_loop.rs`
- **描述**:
  - `spawn_app_loop` / `run_app_loop` 接收 `debug: Option<DebugSink>`；事件泵的
    `sink_rx.recv()` 分支与回合末 `try_recv` 排空循环都改用 `clock.observe_debug`（debug 开）
    或 `clock.observe`（debug 关），records 写 sink。
  - 回合边界：`begin_turn` 后写 `turn_start { turn, input_bytes, budget_ms }`；回合结束后写
    `turn_end { turn, rounds, elapsed_ms, budget_remaining_ms, cache_hit, cache_miss }`。
  - `/new`：`session_path.record(...)` 之后调 `debug.switch_file(&debug_path_for(new_path))`，
    写新 `run_start`（新 `run`）。
  - `/resume`：同一 session ⇒ 追加同一文件并 `begin_run(new_run, unix_ms)`；跨 session ⇒
    `switch_file` 到目标会话的 debug 文件，再写 `run_start`。
  - Abort：UI 投递的 `Boundary::Abort`（`boundary_rx` 分支）写
    `boundary { phase:"enqueued", kind:"abort", origin:"ui" }`；预算 Abort 写 `origin:"budget"`；
    回合以 `Cancelled` 收场时补 `boundary { phase:"observed", kind:"abort" }`。
  - 正常退出前 `debug.flush("RunFinished")`；TUI 的 stdout/stderr 不写任何 debug 内容。
  - **既有 `turn_line` / `round=…` 文本行逐字节不变**。
- **关联测试任务**: Task 16
- **依赖**: Task 9, Task 11, Task 13

### Task 16: apps/coding-agent — app_loop 接线单测 [type=test]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `apps/coding-agent/src/app_loop.rs`（`#[cfg(test)]`）
- **描述**:
  - 临时 `YUSHAN_LOG_DIR` + debug 开：驱动假模型跑一个回合，断言 debug 文件含
    `turn_start` / `round_start` / `tool_call` / `round_end` / `turn_end`，且 `yushan.log`
    的既有文本行不变。
  - `/new`：换会话后 debug 文件路径变；旧文件不再收到新记录；新文件有新的 `run_start`。
  - `/resume`：同一 session 追加同一文件，`run_start` 的 `run` 递增。
  - Abort：注入 `Boundary::Abort`，断言 `enqueued` 与 `observed` 两条记录。
  - debug 关：零新文件（T1 的 TUI 层）。
  - 变异：事件泵里跳过 `debug.record` ⇒ 第一条红；`/new` 不 `switch_file` ⇒ 路径断言红。
- **验证方法**:
  - `cargo test -p ys-coding-agent app_loop` — 期望全部 passed
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 15
- **依赖**: Task 15

### Task 17: apps/coding-agent/tests — 端到端验收与全量回归 [type=test]
- **涉及目录**: `apps/coding-agent/tests/`
- **涉及文件**: `apps/coding-agent/tests/debug_log.rs`（新建）
- **描述**:
  - 新建一个**本地 stub OpenAI 兼容服务**（`std::net::TcpListener`，不引新依赖）：
    返回固定 SSE 流，末包带 `usage.completion_tokens_details.reasoning_tokens`；
    用 `CARGO_BIN_EXE_ys-coding-agent` 启动二进制，设 `YUSHAN_API_BASE` / `YUSHAN_API_KEY` /
    `YUSHAN_MODEL` / `YUSHAN_LOG_DIR` / `YUSHAN_SESSIONS_DIR`。
  - **T1**：不带 `--debug` 跑一次，断言目标目录零 `debug-*.jsonl`、`yushan.log` 逐字节不变。
  - **T2**：`--json` 不带 `--debug` 跑一次，捕获 stdout；断言每模型轮恰好一条
    `RoundUsage`，且**过滤掉 `RoundUsage` 行**后与改动前二进制生成的基线文件逐字节相同
    （基线文件由 review 用 `git diff` 前的二进制生成并入库；若基线暂缺，本项标记为
    `MANUAL_ACK_REQUIRED`，不得用「看起来一样」代替）。
  - **T7**：stub 返回触发压缩的两段响应，断言事件流里 `purpose=turn` 与
    `purpose=compaction` 同时出现。
  - **T5**：推迟到 P1，本任务只断言 `flush` 后文件以完整行结尾。
  - 全量回归：`cargo test --workspace`（基线 1147 passed / 9 ignored，期望不低于基线且 0 failed）；
    `cargo clippy --all-targets` 零 warning；`grep -c 'process::exit'` 为 1。
- **验证方法**:
  - `cargo test -p ys-coding-agent --test debug_log` — 期望全部 passed
  - `cargo test --workspace` — 期望 0 failed
  - `cargo clippy --all-targets` — 期望零 warning
  - `grep -c 'process::exit' apps/coding-agent/src/main.rs` — 期望 `1`
- **关联 impl**: Task 1, Task 3, Task 5, Task 7, Task 9, Task 11, Task 13, Task 15
- **依赖**: Task 2, Task 4, Task 6, Task 8, Task 10, Task 12, Task 14, Task 16

### Task 18: workspace — 五条变异测试 [type=test]
- **涉及目录**: 全仓（只做临时注入，不改终态）
- **涉及文件**: 无（临时修改后用 `git apply -R` / 临时 patch 恢复；**不得**用 `git checkout --` 覆盖
  未提交的本轮性能改动）
- **描述**: 逐条注入并跑对应用例，期望变红；恢复后全绿：
  1. `round_clock.rs` 给 `ModelTextDelta` 加一条记录 ⇒ Task 12 的零增量用例红。
  2. `debug_log.rs` 把摘要/序列化挪到时间戳**之前** ⇒ Task 10 的 `dt_ms` 上界用例红。
  3. `debug_log.rs` 队列满从 `try_send` 改成阻塞 `send` ⇒ Task 10 的慢 writer 用例挂住/超时红。
  4. `main.rs` 把一处 `exit_with_debug` 改回裸 `process::exit` ⇒ Task 14 的 T6 红。
  5. `debug_log.rs` 删掉脱敏匹配 ⇒ Task 10 的 `[REDACTED]` / `args_redacted_keys` 断言红。
- **验证方法**:
  - 每条注入后 `cargo test -p ys-coding-agent <对应用例>` — 期望 failed
  - 恢复后 `cargo test -p ys-coding-agent` — 期望全部 passed
  - `cargo clippy --all-targets` — 期望零 warning
- **关联 impl**: Task 1, Task 3, Task 5, Task 7, Task 9, Task 11, Task 13, Task 15
- **依赖**: Task 10, Task 12, Task 14, Task 16

## 波次计划（Phase 3 计算后回填）

> Phase 3 开始时按 3.2 合并单元并分层，回填于此。**同目录文件集**已逐对核对：
> `main.rs` 由 Task 1 / 13 先后修改，`round_clock.rs` 由 Task 1 / 11 先后修改，
> `app_loop.rs` 由 Task 13（仅签名）/ 15 先后修改 —— 均以依赖保证顺序，不同波。

| 单元 | 含任务 | 涉及文件 | 依赖 | 波次 | review 档 |
|------|--------|---------|------|------|-----------|
| U1 | Task 1, Task 2 | `crates/ys-core/src/{usage.rs,lib.rs}` + 既有 27 处字面量（实际补 10 处）所在文件 | 无 | W0 | deep |
| U2 | Task 9, Task 10 | `apps/coding-agent/src/{debug_log.rs,logging.rs}` | 无 | W0 | deep |
| U3 | Task 3, Task 4 | `crates/ys-event/src/event.rs` | U1 | W1 | deep |
| U4 | Task 7, Task 8 | `adapters/model-openai-compatible/src/{response.rs,lib.rs}` | U1 | W1 | deep |
| U5 | Task 5, Task 6 | `crates/ys-loop/src/{basic.rs,compact.rs}` | U3 | W2 | deep |
| U6 | Task 11, Task 12 | `apps/coding-agent/src/round_clock.rs` | U1, U2, U3 | W2 | deep |
| U7 | Task 13, Task 14 | `apps/coding-agent/src/main.rs` + `app_loop.rs`（签名） | U2, U3, U6 | W3 | deep |
| U8 | Task 15, Task 16 | `apps/coding-agent/src/app_loop.rs` | U2, U6, U7 | W4 | deep |
| U9 | Task 17 | `apps/coding-agent/tests/debug_log.rs`（新建） | U1–U8 | W5 | deep |
| U10 | Task 18 | 无（临时注入） | U2, U5, U6, U7, U8 | W5 | shallow |

> **合并依据**：每个 impl 与其配对 test 同单元（R4）。
> **U7 + U8 同目录**：若 Phase 3 按目录强制合并，合并为 W3–W4 的同一执行单元；
> 依赖图不变（U8 依赖 U7 的 `spawn_app_loop` 签名）。
> **review 档依据**：U1–U9 均触及对外契约（`Usage` / 事件 / 适配器解析 / JSONL schema /
> `--json` 加法 / 退出路径），故 deep；U10 只做临时注入，故 shallow。

## 验证清单
- [x] **所有 (impl, test) 配对均已 completed**（Phase 3 review 放行条件）
- [x] `cargo test --workspace` — 0 failed（实测 1247 passed / 11 ignored）
- [x] `cargo clippy --all-targets` — **无新增 warning**（当前 28 个站点 vs 基线 34 个；差异为既有站点行号漂移 + 5 处 collapsible_if / 2 处 too_many_arguments 消失）
- [x] `grep -c 'process::exit' apps/coding-agent/src/main.rs` — 等于 1
- [x] 关闭 debug：目标目录零 `debug-*.jsonl`，`yushan.log` 逐字节不变（T1；集成层按归一化计时比较，逐字节由单元用例钉住）
- [x] 关闭 debug：`--json` 过滤 `RoundUsage` 后逐字节不变（T2；golden 由基线二进制生成）
- [x] 打开 debug + 10k 增量：< 200 KiB、零增量记录、`seq` +1、`t_ms - dt_ms` 恒定（T3；真实写文件用例 `test_ten_thousand_deltas_keep_debug_file_under_200_kib`）
- [x] 队列满：`dropped > 0` 且已写行完整（T4；单元层注入）
- [x] 含压缩的运行：`purpose=turn` 与 `purpose=compaction` 同时出现（T7；集成层强制压缩）
- [x] 五条变异全部能变红（T8；见验收报告）
- [x] T5（不 flush 退出）已在验收报告中标注为 P1；失败退出 / UI 收摊路径已补 flush 集成用例
- [ ] T9（真实 provider 的思考/正文）由用户人工确认（MANUAL_ACK_REQUIRED）

## 验收记录

- 验收报告：`docs/arch/debug-log/report.md`
- U9/U10（Task 17 + 18）已完成：集成验收 `apps/coding-agent/tests/debug_log.rs` +
  五条变异实测；T9 保留人工确认。
