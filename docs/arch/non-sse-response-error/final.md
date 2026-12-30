# 非 SSE 200 响应判为故障 — As-built

> 性质：**实际建成记录**。上下文见 `docs/arch/llm-api-unavailable/context.md`（缺口 2）。
> 日期：2026-12-15 ｜ 基线 `a5d8d76`。

## 一句话

网关 / 反向代理返回 HTTP 200 但正文不是 SSE（登录页 HTML、`{"error": …}` JSON）时，以前正文被
`feed_sse_bytes` 全部跳过 ⇒ 零 delta ⇒ `StreamAccumulator::finish()` 给出 `Ok(空响应)` ⇒
`StopReason::NoOutput`，**故障看着像合法空回复**。现在适配器在 `attempt` 的 200 成功分支、
进入 `parse_sse_stream` **之前**校验 `Content-Type`：非 SSE 直接报
`ModelError::Provider`（`AttemptError::Fatal`，不重试），错误消息带状态、实际 `Content-Type`
与截断后的正文摘要。

## 落点

`adapters/model-openai-compatible/src/lib.rs`（现 3237 行）：

```
:562   attempt(…) —— 外层 attempt 循环（Fatal 直接返回，不消耗重试预算）
:658   200 成功分支里的非 SSE 判定注释 + :659 `if let Some(content_type) = non_sse_content_type(&response)`
:662   read_bounded_body(response, NON_SSE_BODY_LIMIT, idle).await
:665   AttemptError::Fatal { error: ModelError::Provider(…), reason_class: ModelAttemptReason::Fatal }
:774   NON_SSE_BODY_LIMIT = 8 * 1024 —— 采样上限（只给错误消息取样，不把整页 HTML 读进内存）
:777   NON_SSE_SUMMARY_CHARS = 200 —— 摘要按字符截断的上限
:780   non_sse_content_type(response) -> Option<String> —— 取头、`;` 前 essence、trim、小写
:793   read_bounded_body(response, limit, idle) —— 达上限即停 + 流空闲超时兜底
:814   summary_for_error(body) -> String —— 空摘要时的 `(empty body)` 占位
:824   body_summary(text, max_chars) -> String —— 去空白压一行 + 按字符截 200 + `…`
```

**后续收口（ADR-0089，2026-12-22）**：同文件另两条错误路径也曾用 `response.text()`（整份读）：
`fallback_without_stream_options`（400 体判 `is_stream_options_unsupported`）与 `classify_error_response`
（错误分类），现均改走 `read_bounded_body(response, NON_SSE_BODY_LIMIT, idle)`（后者多了一个 `idle: Duration` 参数）。
口径与本节一致：只读 8 KiB 采样。

```text

## 关键行为（实现期定死，勿凭直觉改）

① **只在 `Content-Type` 存在且 essence `!= text/event-stream` 时报错**。essence = `;` 前、trim、
   小写化。因此：**缺头一律放行**（有些 OpenAI 兼容端点不发该头，缺头不构成证据）、
   带参数（`text/event-stream; charset=utf-8`）、`;` 前带空格、大写 `TEXT/EVENT-STREAM`
   都放行；比较是**精确等于**而非 `contains`（`application/x-text/event-stream` 必须报错）。

② **失败是 `Fatal`，不是 `Retryable` 也不是 `StreamInterrupted`**。网关错误页不会因为重发就变成
   SSE，所以不消耗适配器重试预算（`max_attempts` 对它是 0 次额外尝试）。理由同 `SendError::Serialize`。

③ **正文有界读 + 超时兜底**。最多 8 KiB、读到上限立即停（**不等 EOF、不等超时**），外层用
   `timeouts.idle_secs` 包一层 `tokio::time::timeout` —— 网关发完响应头就不再吐 body 时
   错误路径不得永久挂起（超时返回空串，落到 `(empty body)`）。

④ **文案四要素**：明示 `non-SSE`、实际 `Content-Type`、HTTP 状态（`200`）、
   `body starts with: {摘要}`。摘要 `split_whitespace().join(" ")` 压成一行，
   `chars().take(200)` + `…`（按**字符**不按字节，中文 page 不会被切半），
   空 / 超时摘要写 `(empty body)` 而不是留个悬空的 `body starts with: `。

⑤ **不新增枚举变体**：`ModelError` 与 `ModelAttemptReason` 的变体集合不变。
   `ModelError` 不是 `#[non_exhaustive]`，加变体是 breaking；用既有 `Provider(String)`
   承载就足够区分「HTTP 200 却收到网关页」。

⑥ **不动合法空 SSE 的语义**：`parse_sse_stream` 与 `StreamAccumulator::finish` 未改。
   真正走过 SSE 解析、但零 `data:` 行 / 空内容的响应仍给出 `Ok(空响应)`，其 `StopReason::NoOutput`
   判定归 `ys-loop`（在本次范围之外）。

## 变异证据

| 注入 | 变红的断言 |
|---|---|
| `non_sse_content_type` 恒返回 `None`（放行） | `non_sse_html_gateway_page_errors` / `non_sse_json_error_body_errors` / `non_sse_response_is_fatal_and_not_retried` |
| `Fatal` → `Retryable` | `non_sse_response_is_fatal_and_not_retried`（`seen.len() == 1` 的重试计数） |
| 用整串 `!=` 而非 essence 比较 | `sse_with_charset_parameter_is_accepted` / `sse_content_type_with_space_before_parameter_is_accepted` |
| 删 `to_ascii_lowercase()` | `uppercase_sse_content_type_is_accepted` |
| 把 `!=` 改成 `!contains` | `non_sse_content_type_containing_marker_is_rejected` |
| 删摘要的截断 / 去空白 | `body_summary_truncates_by_chars_not_bytes` / `body_summary_collapses_whitespace_to_one_line` / `non_sse_oversized_body_summary_is_bounded_and_does_not_hang` |
| `read_bounded_body` 改为读满 EOF（无界循环） | `read_bounded_body_stops_at_limit_without_waiting_for_eof` |

## 测试

`adapters/model-openai-compatible/src/lib.rs` `mod tests`（:1485 起，新增用例 :2789 起），
新增 12 个 + 1 个摘要占位用例，四个对照组：

- 报错路径：`non_sse_html_gateway_page_errors`、`non_sse_json_error_body_errors`、
  `non_sse_response_is_fatal_and_not_retried`、`non_sse_content_type_containing_marker_is_rejected`
- 放行路径：`sse_with_charset_parameter_is_accepted`、`missing_content_type_is_not_rejected`、
  `uppercase_sse_content_type_is_accepted`、`sse_content_type_with_space_before_parameter_is_accepted`
- 有界读与超时：`non_sse_oversized_body_summary_is_bounded_and_does_not_hang`、
  `read_bounded_body_stops_at_limit_without_waiting_for_eof`、`non_sse_body_that_never_arrives_times_out`
- 摘要纯函数：`body_summary_collapses_whitespace_to_one_line`、
  `body_summary_truncates_by_chars_not_bytes`、`body_summary_keeps_short_text_untruncated`、
  `empty_body_summary_uses_placeholder`

`--lib` 132 passed；全量 46 个测试二进制全绿。夹具 `spawn_loopback`（:2748）/
`spawn_loopback_then_silence`（:2769）/ `raw_response`（:3122，`content_type: None` 故意不发头）/
`loopback_model_with_idle`（:3176，把 `idle_secs` 压到 1s 免得等 120s 默认值）。

## 不做 / 边界

- **不改 `parse_sse_stream` / `StreamAccumulator::finish`** —— 合法空 SSE 的判定属 `ys-loop`。
- **不新增 `ModelError` / `ModelAttemptReason` 变体** —— `Provider` 已足够表达，避免 breaking。
- **不碰别的失败族**：流中途中断走 `StreamInterrupted`（见 `stream-interrupt-recovery.md`）、
  流空闲超时走 `IdleTimeout`、连接/DNS/TLS 走 `Transport`，均有既有机制。
- **非 2xx 仍走既有 `classify_error_response`**（:860）—— 那条路径的文案与重试分类不动。
- **不改 `-p` / `--json` / TUI 的呈现** —— 错误文本由既有的 `ModelError::Provider` 通路带出去。
