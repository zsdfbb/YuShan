//! `websearch` 链驱动：冻结的后端链 + 总预算 + 自适应切片。降级**只认错误/限额，空结果不降级**；网络族失败一律是 `is_error` 结果而非工具失败；`Aborted` 立刻停链。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use ys_core::ToolResult;
use ys_protocol::BoundarySource;
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec, append_notices};

use crate::backends::{BACKEND_NAMES, key_field, kind_slug, parse, plan};
use crate::net::{FetchError, fetch_capped};
use crate::quota::{AttemptOutcome, Quota, Verdict};
use crate::{Backend, Kind, SearchHit, WebConfig};

/// 整条链的总预算；`-p` / `--json` 下 `boundary` 恒为 `None`，超时是唯一刹车。
pub const CHAIN_BUDGET: Duration = Duration::from_secs(30);

/// 单个后端的硬下界：`remaining < MIN_SLICE` 就不试这一家（要么至少 8s，要么不试）。
pub const MIN_SLICE: Duration = Duration::from_secs(8);

/// 单条 snippet 的**字符**上限（设计 §1.2；按字符截，不切碎 UTF-8）。
pub const SNIPPET_MAX_CHARS: usize = 300;

/// 一次响应体的字节上限。见模块文档「响应体上限」。
const RESPONSE_CAP: usize = 2 * 1024 * 1024;

/// 未给 `limit` 时的条数（clamp 到 [`MIN_LIMIT`] / [`MAX_LIMIT`]）。
const DEFAULT_LIMIT: usize = 10;

pub struct WebSearchTool {
    /// 注入值而非全局单例：`offline()` / `with_client()` 下工具照常注册，降级发生在调用期。
    cfg: WebConfig,
}

impl WebSearchTool {
    pub fn new(cfg: WebConfig) -> Self {
        Self { cfg }
    }
}

#[async_trait::async_trait]
impl Tool for WebSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "websearch",
            "Search the web. Tries the configured backends in a fixed order and stops at the \
             first one that answers: an empty result set stops the chain (the query really has no \
             results), while errors, timeouts and rate limits fall through to the next backend. \
             Returns at most `limit` results (default 10, max 20), each as title / URL / snippet, \
             with snippets cut to 300 chars and the whole output capped at 2000 lines / 50KB. \
             When the answer comes from a backend other than the first one configured, the \
             output says which one (e.g. `[via tavily]`) and why the earlier backends were \
             skipped. If every backend fails, the result is an error listing each backend and why \
             it failed. The whole chain shares a 30s budget, so a slow backend is abandoned after \
             about 8s. Optional `backend` pins the search to one backend (tavily / deepseek / \
             yuanbao) instead of walking the chain; its monthly quota and cooldown still apply.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "limit": { "type": "number", "description": "Maximum number of results to return (default: 10, max: 20)" },
                    "backend": {
                        "type": "string",
                        "enum": BACKEND_NAMES,
                        "description": "Pin the search to one backend instead of walking the chain"
                    }
                },
                "required": ["query"]
            }),
        )
    }

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        // `?` 只用于**参数**缺失（模型输入问题，属 `ToolError`）；其余一切降级成结果。
        let query = input["query"]
            .as_str()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .ok_or_else(|| ToolError::InvalidInput("missing 'query'".into()))?;
        // `limit` 至少为 1（0 会让「还有更多」的 notice 恒真且毫无意义）。
        let limit = (input["limit"].as_u64().unwrap_or(DEFAULT_LIMIT as u64) as usize)
            .clamp(crate::MIN_LIMIT, crate::MAX_LIMIT);
        // `backend` 可选：给了就是模型参数错误（`InvalidInput`），不给 = 走整条链。
        let focused = match input.get("backend") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let name = v.as_str().map(str::trim).ok_or_else(|| {
                    ToolError::InvalidInput("`backend` must be a string".into())
                })?;
                let kind = crate::Kind::from_name(name).ok_or_else(|| {
                    ToolError::InvalidInput(format!(
                        "unknown backend `{name}`; expected {}",
                        BACKEND_NAMES.join("|")
                    ))
                })?;
                Some(kind)
            }
        };

        // ① HTTP 栈不可用：**调用期**的明确错误（工具恒注册，见 `WebConfig::offline`）。
        let Some(client) = self.cfg.client() else {
            return Ok(error_result(
                "Web search is unavailable: the HTTP client could not be initialised \
                 (no usable TLS backend or networking disabled). Tell the user instead of retrying."
                    .to_string(),
            ));
        };
        // ② 链为空：把「下一步配什么」直接写进结果（零配置用户的第一份反馈）。
        let backends = self.cfg.backends();
        if backends.is_empty() {
            return Ok(error_result(
                "Web search is unavailable: no search backend is configured. Add a \
                 `[websearch]` section to ~/.yushan/config.toml — set one of `deepseek_key` / \
                 `tavily_key` / `yuanbao_key` to an API key."
                    .to_string(),
            ));
        }
        // ③ `backend` 只过滤链：指定家不在已配清单 ⇒ 直接告诉用户差哪条 key。
        let chain = match focused {
            None => backends,
            Some(kind) => match backends.iter().find(|b| b.kind == kind).cloned() {
                Some(one) => vec![one],
                None => {
                    let configured: Vec<&str> = backends.iter().map(|b| kind_slug(b.kind)).collect();
                    return Ok(error_result(format!(
                        "backend `{}` requested but `websearch.{}` is not set (configured: {})",
                        kind_slug(kind),
                        key_field(kind),
                        if configured.is_empty() {
                            "none".to_string()
                        } else {
                            configured.join(", ")
                        }
                    )));
                }
            },
        };

        // 时钟只取一次：整条链共用同一个月界判定。
        let now = crate::now_secs();
        let quota = self.cfg.quota();
        let outcome = run_chain(
            client,
            &chain,
            query,
            limit,
            CHAIN_BUDGET,
            ctx.boundary,
            Some(&quota),
            now,
        )
        .await;
        // 落盘是阻塞 IO：放 `spawn_blocking`；无路径（未装配）不空转，失败只走注入的 logger。
        if quota.path().is_some() {
            let cfg = self.cfg.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || {
                if let Err(e) = cfg.quota().persist() {
                    cfg.log_line(&format!("websearch quota persist failed: {e}"));
                }
            })
            .await
            {
                self.cfg
                    .log_line(&format!("websearch quota persist task failed: {e}"));
            }
        }
        Ok(render_chain_outcome(outcome, query, limit))
    }
}

/// 切片规则（纯函数）：`remaining < MIN_SLICE` 或 `backends_left == 0` 返回 `None`，否则 `min(remaining, max(MIN_SLICE, remaining / backends_left))`；`Some` 时恒 `>= MIN_SLICE`。
pub fn slice_for(remaining: Duration, backends_left: usize) -> Option<Duration> {
    if backends_left == 0 || remaining < MIN_SLICE {
        return None;
    }
    // 均分：前几家快速失败时，后面的自动多拿（保留弹性）。
    let share = remaining / backends_left as u32;
    Some(remaining.min(share.max(MIN_SLICE)))
}

/// 链的终局（设计 §1.2 的三个出口 + 一个中止出口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainOutcome {
    /// 有后端答了（`hits` 可能为空 —— 那就是「真没结果」，链**停**在这里）。
    Answered {
        backend: Kind,
        /// 该后端在链上的**下标**（0 = 第一顺位）。非 0 时结果里要说 `[via x]`。
        index: usize,
        hits: Vec<SearchHit>,
        /// 胜出前那些失败后端的理由（与链同序，空 = 第一顺位就答了）；非空时必须进 notice，否则看不出降级发生过。
        reasons: Vec<String>,
    },
    /// 全被配额/冷却挡下、**一个请求都没发**（与「真试过但失败」可区分）。
    Blocked { reasons: Vec<String> },
    /// 全败 / 预算耗尽：**逐条理由，与链同序**。
    Failed { reasons: Vec<String> },
    /// 用户中止（`Boundary::Abort`）—— 不是失败，且**立刻停链**。
    Aborted,
}

/// 驱动整条链；`budget` 是参数（测试可传 400ms 断言「一个都不试」），只分类不渲染。`now` 从入口传一次（测试可注入），`quota` 闸不跨 await 持锁。
#[allow(clippy::too_many_arguments)]
pub async fn run_chain(
    client: &Client,
    backends: &[Backend],
    query: &str,
    limit: usize,
    budget: Duration,
    boundary: Option<&dyn BoundarySource>,
    quota: Option<&Quota>,
    now: u64,
) -> ChainOutcome {
    let deadline = Instant::now() + budget;
    let mut reasons: Vec<String> = Vec::new();
    let mut gated = 0usize;

    for (index, backend) in backends.iter().enumerate() {
        // 锁只在同步块内持有（不跟 `attempt(...).await` 交叉）。
        if let Some(q) = quota {
            let verdict = q.verdict(backend.kind, backend.cap, now);
            if verdict != Verdict::Allow {
                gated += 1;
                reasons.push(gate_reason(backend.kind, verdict, now));
                continue;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Some(slice) = slice_for(remaining, backends.len() - index) else {
            // 预算不足 → 不试，但剩下的每一家都要留痕，否则「逐条列理由」缺项。
            for skipped in &backends[index..] {
                reasons.push(format!(
                    "{}: not tried — budget exhausted ({}s left, minimum slice {}s)",
                    kind_slug(skipped.kind),
                    remaining.as_secs(),
                    MIN_SLICE.as_secs()
                ));
            }
            break;
        };
        // `plan` 是纯函数（构造请求，不触网）：失败（地址非法 / 缺 key）**不计次**，故排在 `reserve` 之前。
        let req = match plan(client, backend, query, limit) {
            Ok(r) => r,
            Err(why) => {
                reasons.push(format!(
                    "{}: request could not be built: {why}",
                    kind_slug(backend.kind)
                ));
                continue;
            }
        };
        // 发出即计：`reserve` 在 `.await` **之前**完成并释放锁；并发抢到最后一名额也拒绝。
        if let Some(q) = quota
            && !q.reserve(backend.kind, backend.cap, now)
        {
            gated += 1;
            // 竞态下可能是别处刚把它推入冷却 / 抢走最后一名额 —— 重判 `verdict`，别把冷却说成配额耗尽。
            let verdict = q.verdict(backend.kind, backend.cap, now);
            reasons.push(gate_reason(backend.kind, verdict, now));
            continue;
        }

        match attempt(req, backend, slice, boundary).await {
            // 有结果与空结果都停：空结果 = 真没结果，在剩下几家上各跑一遍是白等。
            Ok(hits) => {
                return ChainOutcome::Answered {
                    backend: backend.kind,
                    index,
                    hits,
                    // 胜出之前那些理由**跟着终局走**：渲染层要靠它说清「为什么不是第一家」。
                    reasons: std::mem::take(&mut reasons),
                };
            }
            // 取消 → **立刻停链**，且不是失败。
            Err(AttemptError::Net(FetchError::Aborted)) => return ChainOutcome::Aborted,
            // 429 ⇒ 本地冷却该家，再记理由继续下一家。
            Err(AttemptError::Net(FetchError::Status {
                status: 429,
                retry_after,
                ..
            })) => {
                if let Some(q) = quota {
                    q.settle(backend.kind, AttemptOutcome::RateLimited { retry_after }, now);
                }
                reasons.push(format!(
                    "{}: HTTP 429{}",
                    kind_slug(backend.kind),
                    match retry_after {
                        Some(s) => format!(" (Retry-After: {s}s)"),
                        None => String::new(),
                    }
                ));
            }
            // 其余（网络 / 超时 / 非 2xx / 解析失败 / 超限）→ 记理由，**继续**下一家；计数不退。
            Err(why) => reasons.push(format!("{}: {why}", kind_slug(backend.kind))),
        }
    }

    // 全部被闸挡（零请求）与「真试过」分开：前者可改配置/等冷却，后者可换词重试。
    if !backends.is_empty() && gated == backends.len() {
        return ChainOutcome::Blocked { reasons };
    }
    ChainOutcome::Failed { reasons }
}

/// 闸门拒绝的模型可见理由（`Allow` 时兜底为并发抢名额的配额耗尽）。
fn gate_reason(kind: Kind, verdict: Verdict, now: u64) -> String {
    match verdict {
        Verdict::Exhausted { used, limit, month } => format!(
            "{}: monthly quota exhausted ({used}/{limit} for {})",
            kind_slug(kind),
            crate::month_label(month)
        ),
        Verdict::Cooling { until } => format!(
            "{}: cooling down after HTTP 429 ({}s left)",
            kind_slug(kind),
            until.saturating_sub(now)
        ),
        Verdict::Allow => format!(
            "{}: monthly quota exhausted (concurrent cap hit)",
            kind_slug(kind)
        ),
    }
}

/// 一次后端尝试的失败分类；与 `net::FetchError` 分开是为了归属清楚（`Parse` / `TooLarge` 是搜索层的事实）。
#[derive(Debug)]
enum AttemptError {
    /// 网络族失败，原样透传 `FetchError` 的分类与文案。
    Net(FetchError),
    /// 响应不是合法 JSON / 缺结果数组 / 业务错误码（`parse` 的 `Err`）。
    Parse(String),
    /// 响应体撞上 [`RESPONSE_CAP`]：截断的 JSON 必然解析失败，故单列一条理由。
    TooLarge { cap: usize },
}

impl std::fmt::Display for AttemptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Net(e) => write!(f, "{e}"),
            Self::Parse(why) => write!(f, "{why}"),
            Self::TooLarge { cap } => write!(
                f,
                "response exceeded the {}MiB cap (truncated JSON cannot be parsed)",
                cap / (1024 * 1024)
            ),
        }
    }
}

/// 一次尝试：`fetch(.timeout(slice)) → parse`（`plan` 已由调用方在 `reserve` 之前完成）；`ctx.boundary` 透传给 `fetch_capped` 使 Ctrl+C 能中止挂起的请求。
async fn attempt(
    req: RequestBuilder,
    backend: &Backend,
    slice: Duration,
    boundary: Option<&dyn BoundarySource>,
) -> Result<Vec<SearchHit>, AttemptError> {
    // `.timeout(slice)` 兜住建连后卡住的 await，`fetch_capped` 的 `budget` 兜住整个 future（含 `send`）。
    let fetched = fetch_capped(req.timeout(slice), RESPONSE_CAP, slice, boundary)
        .await
        .map_err(AttemptError::Net)?;

    if fetched.capped {
        return Err(AttemptError::TooLarge { cap: RESPONSE_CAP });
    }

    // JSON 按规范是 UTF-8（RFC 8259）；坏字节不 panic（宽松解码），解析失败会变成理由。
    let body = String::from_utf8_lossy(&fetched.body);
    parse(backend.kind, &body).map_err(AttemptError::Parse)
}

/// 链终局 → `ToolResult`：有结果/空结果/中止是 `is_error: false`（没搜到是答案、取消是正常收场），只有全败是 `true`；胜出路径非第一顺位标 `[via x]`，胜出前有失败者再列 `[fell back after: …]`。
pub fn render_chain_outcome(outcome: ChainOutcome, query: &str, limit: usize) -> ToolResult {
    match outcome {
        ChainOutcome::Aborted => ToolResult::text("Search aborted by user.", false),
        ChainOutcome::Blocked { reasons } => {
            let listed: Vec<String> = reasons.iter().map(|r| format!("- {r}")).collect();
            ToolResult::text(
                format!(
                    "All search backends are unavailable right now (no request was sent) for query `{query}`:\n{}",
                    listed.join("\n")
                ),
                true,
            )
        }
        ChainOutcome::Failed { reasons } => {
            let listed: Vec<String> = reasons.iter().map(|r| format!("- {r}")).collect();
            ToolResult::text(
                format!(
                    "All search backends failed for query `{query}`:\n{}",
                    listed.join("\n")
                ),
                true,
            )
        }
        ChainOutcome::Answered {
            backend,
            index,
            hits,
            reasons,
        } => {
            let mut notices: Vec<String> = Vec::new();
            // 可见性（设计 §1.8①）：**用了非第一顺位就明说** —— 结果质量差异的归因信号。
            if index > 0 {
                notices.push(format!("via {}", kind_slug(backend)));
            }
            // 降级理由逐条进 notice；空守卫是冗余保险，防止将来「跳过而不记理由」时产出空 notice。
            if !reasons.is_empty() {
                notices.push(format!("fell back after: {}", reasons.join("; ")));
            }

            if hits.is_empty() {
                let mut content = format!("No results found for query `{query}`.");
                append_notices(&mut content, &notices);
                return ToolResult::text(content, false);
            }

            // 去重（保序）→ 截 limit。
            let deduped = dedupe_by_url(hits);
            let total = deduped.len();
            if total > limit {
                notices.push(format!(
                    "{limit} of {total} results shown (limit reached; raise `limit` for more)"
                ));
            }

            let (text, snippets_cut) = render_hits(&deduped[..total.min(limit)]);
            if snippets_cut {
                notices.push(format!(
                    "Some snippets truncated to {SNIPPET_MAX_CHARS} chars"
                ));
            }

            // 整体过 `head`（有界）：行数/字节上限与 read / grep / ls 同一份实现。
            let head = ys_tool::head(&text, ys_tool::MAX_LINES, ys_tool::MAX_BYTES);
            if head.hit.is_some() {
                notices.push(format!(
                    "Truncated {} lines, showing first {}",
                    head.total_lines - head.shown_lines,
                    head.shown_lines
                ));
            }

            let mut content = head.content;
            append_notices(&mut content, &notices);
            ToolResult::text(content, false)
        }
    }
}

/// 按 URL 原样字符串去重、**保序**（保留首次出现）：宁可留近似条目，也不因归一规则出错而丢掉唯一那条。
fn dedupe_by_url(hits: Vec<SearchHit>) -> Vec<SearchHit> {
    let mut seen: HashSet<String> = HashSet::with_capacity(hits.len());
    let mut out: Vec<SearchHit> = Vec::with_capacity(hits.len());
    for hit in hits {
        if seen.insert(hit.url.clone()) {
            out.push(hit);
        }
    }
    out
}

/// 渲染命中：每条 `title / url / snippet` 三行（空字段省略），返回 `(文本, snippet 是否被截)`；snippet 先折叠单行再截 300 字符。
fn render_hits(hits: &[SearchHit]) -> (String, bool) {
    let mut blocks: Vec<String> = Vec::with_capacity(hits.len());
    let mut cut_any = false;

    for hit in hits {
        let mut lines: Vec<String> = Vec::new();
        let title = one_line(&hit.title);
        if !title.is_empty() {
            lines.push(title);
        }
        lines.push(one_line(&hit.url));
        // 先折叠成单行再截断（`one_line` 的返回必须落进 `let`：`line()` 借用它）。
        let snippet_line = one_line(&hit.snippet);
        let (snippet, cut) = ys_tool::line(&snippet_line, SNIPPET_MAX_CHARS);
        cut_any |= cut;
        if !snippet.is_empty() {
            lines.push(snippet.into_owned());
        }
        blocks.push(lines.join("\n"));
    }

    (blocks.join("\n\n"), cut_any)
}

/// 折叠成单行：连续空白（含 `\u{a0}`）压成一个空格并去两端空白。
fn one_line(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 模型可见的错误结果（与 `tools-basic` 同款的小助手）。
fn error_result(content: String) -> ToolResult {
    ToolResult::text(content, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 闸门理由三种形态：`Exhausted` / `Cooling` / `Allow` 兜底（并发抢名额）文案不可混。
    #[test]
    fn gate_reason_never_mislabels_cooling_as_quota_exhausted() {
        let now = 1_767_225_600;
        let exhausted = gate_reason(
            Kind::Tavily,
            Verdict::Exhausted {
                used: 1000,
                limit: 1000,
                month: 202601,
            },
            now,
        );
        assert!(
            exhausted.contains("monthly quota exhausted")
                && exhausted.contains("1000/1000")
                && exhausted.contains("2026-01"),
            "{exhausted}"
        );
        let cooling = gate_reason(Kind::Tavily, Verdict::Cooling { until: now + 42 }, now);
        assert!(
            cooling.contains("cooling down after HTTP 429") && cooling.contains("42s left"),
            "冷却不得被说成配额耗尽：{cooling}"
        );
        assert!(!cooling.contains("quota exhausted"), "{cooling}");
        let concurrent = gate_reason(Kind::Tavily, Verdict::Allow, now);
        assert!(concurrent.contains("concurrent cap hit"), "{concurrent}");
    }
}
