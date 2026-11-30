//! `websearch` 链驱动：冻结的后端链 + 总预算 + 自适应切片。降级**只认错误/限额，空结果不降级**；网络族失败一律是 `is_error` 结果而非工具失败；`Aborted` 立刻停链。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::{Value, json};
use ys_core::ToolResult;
use ys_protocol::BoundarySource;
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec, append_notices};

use crate::backends::{kind_slug, parse, plan};
use crate::net::{FetchError, fetch_capped};
use crate::{
    Backend, ENV_BOCHA_KEY, ENV_DEEPSEEK_KEY, ENV_DEEPSEEK_KEY_ALIAS, ENV_FIRECRAWL_KEY,
    ENV_SEARXNG_URL, ENV_TAVILY_KEY, ENV_TAVILY_KEY_ALIAS, Kind, SearchHit, WebConfig,
};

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
             Returns at most `limit` results (default 10, max 20), each rendered as title / URL / \
             snippet, with snippets cut to 300 chars and the whole output capped at 2000 lines / \
             50KB. When the answer comes from a backend other than the first one configured, the \
             output says which one (e.g. `[via searxng]`) and why the earlier backends were \
             skipped. If every backend fails, the result is an error listing each backend and why \
             it failed. The whole chain shares a 30s \
             budget, so a slow backend is abandoned after about 8s.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "limit": { "type": "number", "description": "Maximum number of results to return (default: 10, max: 20)" }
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

        // ① HTTP 栈不可用：**调用期**的明确错误（工具恒注册，见 `WebConfig::offline`）。
        let Some(client) = self.cfg.client() else {
            return Ok(error_result(
                "Web search is unavailable: the HTTP client could not be initialised \
                 (no usable TLS backend or networking disabled). Tell the user instead of retrying."
                    .to_string(),
            ));
        };
        // ② 链为空：把「下一步配什么」直接写进结果（零配置用户的第一份反馈）。
        if self.cfg.backends().is_empty() {
            return Ok(error_result(format!(
                "Web search is unavailable: no search backend is configured. Set {ENV_SEARXNG_URL} \
                 to a SearXNG instance address, or one of {ENV_DEEPSEEK_KEY} (or the generic \
                 {ENV_DEEPSEEK_KEY_ALIAS}) / {ENV_TAVILY_KEY} (or the generic \
                 {ENV_TAVILY_KEY_ALIAS}) / {ENV_BOCHA_KEY} / {ENV_FIRECRAWL_KEY} to an API key."
            )));
        }

        let outcome = run_chain(
            client,
            self.cfg.backends(),
            query,
            limit,
            CHAIN_BUDGET,
            ctx.boundary,
        )
        .await;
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
    /// 全败 / 预算耗尽：**逐条理由，与链同序**。
    Failed { reasons: Vec<String> },
    /// 用户中止（`Boundary::Abort`）—— 不是失败，且**立刻停链**。
    Aborted,
}

/// 驱动整条链；`budget` 是参数（测试可传 400ms 断言「一个都不试」），只分类不渲染。
pub async fn run_chain(
    client: &Client,
    backends: &[Backend],
    query: &str,
    limit: usize,
    budget: Duration,
    boundary: Option<&dyn BoundarySource>,
) -> ChainOutcome {
    let deadline = Instant::now() + budget;
    let mut reasons: Vec<String> = Vec::new();

    for (index, backend) in backends.iter().enumerate() {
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

        match attempt(client, backend, query, limit, slice, boundary).await {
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
            // 其余（网络 / 超时 / 非 2xx / 解析失败 / 超限）→ 记理由，**继续**下一家。
            Err(why) => reasons.push(format!("{}: {why}", kind_slug(backend.kind))),
        }
    }

    ChainOutcome::Failed { reasons }
}

/// 一次后端尝试的失败分类；与 `net::FetchError` 分开是为了归属清楚（`Plan` / `Parse` / `TooLarge` 是搜索层的事实）。
#[derive(Debug)]
enum AttemptError {
    /// `plan` 拒绝构造请求（地址非法 / 缺 key）。
    Plan(String),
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
            Self::Plan(why) => write!(f, "request could not be built: {why}"),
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

/// 一次尝试：`plan → fetch(.timeout(slice)) → parse`；`ctx.boundary` 透传给 `fetch_capped` 使 Ctrl+C 能中止挂起的请求。
async fn attempt(
    client: &Client,
    backend: &Backend,
    query: &str,
    limit: usize,
    slice: Duration,
    boundary: Option<&dyn BoundarySource>,
) -> Result<Vec<SearchHit>, AttemptError> {
    let req = plan(client, backend, query, limit).map_err(AttemptError::Plan)?;
    // `.timeout(slice)` 兜住建连后卡住的 await，`fetch_capped` 的 `budget` 兜住整个 future（含 `send`）。
    let fetched = fetch_capped(req.timeout(slice), RESPONSE_CAP, slice, boundary)
        .await
        .map_err(AttemptError::Net)?;

    if fetched.capped {
        return Err(AttemptError::TooLarge { cap: RESPONSE_CAP });
    }

    // JSON 按规范是 UTF-8（RFC 8259）；坏字节不 panic（宽松解码），解析失败会变成理由。
    let body = String::from_utf8_lossy(&fetched.body);
    parse(backend.kind, fetched.content_type.as_deref(), &body).map_err(AttemptError::Parse)
}

/// 链终局 → `ToolResult`：有结果/空结果/中止是 `is_error: false`（没搜到是答案、取消是正常收场），只有全败是 `true`；胜出路径非第一顺位标 `[via x]`，胜出前有失败者再列 `[fell back after: …]`。
pub fn render_chain_outcome(outcome: ChainOutcome, query: &str, limit: usize) -> ToolResult {
    match outcome {
        ChainOutcome::Aborted => ToolResult::text("Search aborted by user.", false),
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
