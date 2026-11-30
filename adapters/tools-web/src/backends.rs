//! 后端链的唯一真值：一张 const `TABLE` + 两个穷尽 `match`；家的差异全是**数据**，加一家漏改臂是编译错误。

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};

use crate::{
    Backend, ENV_BOCHA_KEY, ENV_DEEPSEEK_KEY, ENV_DEEPSEEK_KEY_ALIAS, ENV_FIRECRAWL_KEY,
    ENV_SEARXNG_URL, ENV_TAVILY_KEY, ENV_TAVILY_KEY_ALIAS, Kind,
};

// ---------- 常量：端点与上限 ----------

/// DeepSeek 服务根（`plan` 追加 `/v1/tools/search`）。
const DEEPSEEK_ROOT: &str = "https://api.deepseek.com";
/// Tavily 服务根（`plan` 追加 `/search`）。
const TAVILY_ROOT: &str = "https://api.tavily.com";
/// 博查服务根（`plan` 追加 `/v1/web-search`）。
const BOCHA_ROOT: &str = "https://api.bochaai.com";
/// Firecrawl 服务根（`plan` 追加 `/v2/search`）。
const FIRECRAWL_ROOT: &str = "https://api.firecrawl.dev";

/// Tavily 密钥的接受名，顺序即优先级（项目命名空间在前，生态通用名兜底）。
const TAVILY_KEY_ENVS: &[&str] = &[ENV_TAVILY_KEY, ENV_TAVILY_KEY_ALIAS];

/// DeepSeek 密钥的接受名，规则同 [`TAVILY_KEY_ENVS`]（`DEEPSEEK_API_KEY` 兜底）。
const DEEPSEEK_KEY_ENVS: &[&str] = &[ENV_DEEPSEEK_KEY, ENV_DEEPSEEK_KEY_ALIAS];

/// `limit` 的契约上限；`plan` 再做一次 clamp，因为越界会被对端判成 400。
pub const MAX_LIMIT: usize = 20;
/// `limit` 的下限。`0` 会让部分后端直接报错，而「要 0 条结果」也不是有意义的请求。
pub const MIN_LIMIT: usize = 1;

// ---------- 表 ----------

/// 后端链的一行 —— 一家的全部静态差异；只放真实存在差异的旋钮。
struct Row {
    kind: Kind,
    /// 服务根地址常量，`plan` 追加各自路径（见 [`request_url`]）；SearXNG 为空串，它必须由 [`Row::endpoint_env`] 提供。
    endpoint: &'static str,
    /// 端点由哪个 env 提供 —— 只有 SearXNG 有；该 env 缺席 ⇒ 这一行从链上剔除。
    endpoint_env: Option<&'static str>,
    /// 密钥的 env 名，按优先级排列（前一个未设或为空时读下一个）；空切片 = 这家永不读密钥。
    key_envs: &'static [&'static str],
    /// 没有密钥时是否仍留在链上：`true` 只给「本来就不需要密钥」的后端（仅 searxng），绝不用于「猜它可能免 key」。
    keyless: bool,
}

/// 后端链的唯一真值，顺序即链序：已配 key 的 provider（deepseek → tavily → bocha → firecrawl）→ searxng。
const TABLE: &[Row] = &[
    Row {
        kind: Kind::Deepseek,
        endpoint: DEEPSEEK_ROOT,
        endpoint_env: None,
        key_envs: DEEPSEEK_KEY_ENVS,
        keyless: false,
    },
    Row {
        kind: Kind::Tavily,
        endpoint: TAVILY_ROOT,
        endpoint_env: None,
        key_envs: TAVILY_KEY_ENVS,
        keyless: false,
    },
    Row {
        kind: Kind::Bocha,
        endpoint: BOCHA_ROOT,
        endpoint_env: None,
        key_envs: &[ENV_BOCHA_KEY],
        keyless: false,
    },
    Row {
        kind: Kind::Firecrawl,
        endpoint: FIRECRAWL_ROOT,
        endpoint_env: None,
        key_envs: &[ENV_FIRECRAWL_KEY],
        // 官方 API 要求 `Authorization: Bearer`（无 key 回 401 "The API key was not provided"），没配就构造期剔除。
        keyless: false,
    },
    Row {
        kind: Kind::Searxng,
        endpoint: "",
        endpoint_env: Some(ENV_SEARXNG_URL),
        key_envs: &[],
        // searxng 不需要密钥；它的「凭证」是实例地址，缺席时上面那条 endpoint 分支就剔了它。
        keyless: true,
    },
];

/// 把 env 取值规整成「配了 / 没配」：空串与纯空白算没配，值去首尾空白。
fn non_empty(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// 由 [`TABLE`] + env 解析出一条冻结的链：未配的行在这一步剔除，故零配置时链为空、`degraded_hint` 可达；收取值函数而非直读 env，因为进程 env 与并行测试是数据竞争。
pub fn resolve_backends(env: impl Fn(&str) -> Option<String>) -> Vec<Backend> {
    let mut chain: Vec<Backend> = Vec::with_capacity(TABLE.len());

    for row in TABLE {
        // ① 端点：有的行端点必须来自 env，缺席即整行剔除。
        let endpoint = match row.endpoint_env {
            Some(key) => match non_empty(env(key)) {
                Some(value) => value,
                None => continue,
            },
            None => row.endpoint.to_string(),
        };

        // ② 密钥：空切片 = 这家不读密钥；否则取**第一个非空**的名字。
        let key = row.key_envs.iter().find_map(|k| non_empty(env(k)));
        if !row.key_envs.is_empty() && key.is_none() && !row.keyless {
            continue;
        }

        chain.push(Backend {
            kind: row.kind,
            endpoint,
            key,
        });
    }

    chain
}

// ---------- 请求构造 ----------

/// 后端的稳定小写标识：`[via x]` 标签、fixture 文件名、错误理由三处共用（不用 `Debug`，它随重构而变）。
pub fn kind_slug(kind: Kind) -> &'static str {
    match kind {
        Kind::Deepseek => "deepseek",
        Kind::Searxng => "searxng",
        Kind::Tavily => "tavily",
        Kind::Bocha => "bocha",
        Kind::Firecrawl => "firecrawl",
    }
}

/// 拼 `根 + 路径`：已带该后缀就不重复追加（去尾斜杠后比），查询串与片段一律清掉 —— 否则用户贴进来的 `?q=旧词` 会让 Flask 取到第一个 `q`，搜索静默跑在旧词上。
fn join(root: &str, path: &str) -> String {
    let Ok(mut url) = Url::parse(root.trim()) else {
        return format!("{}{path}", root.trim_end_matches('/'));
    };

    let trimmed = url.path().trim_end_matches('/');
    let with_suffix = if trimmed.ends_with(path) {
        trimmed.to_string()
    } else {
        format!("{trimmed}{path}")
    };
    // 只在真的变了时才 `set_path`（它会对不合法字符做百分号编码，而没变时不该被动过）。
    if with_suffix != url.path() {
        url.set_path(&with_suffix);
    }

    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// 请求地址（`plan` 与采集脚本共用的一份真值）。
fn request_url(b: &Backend) -> String {
    match b.kind {
        Kind::Deepseek => join(&b.endpoint, "/v1/tools/search"),
        // SearXNG 的 API 路径固定是 `/search`（自建实例常在 http://127.0.0.1:8888）。
        Kind::Searxng => join(&b.endpoint, "/search"),
        Kind::Tavily => join(&b.endpoint, "/search"),
        Kind::Bocha => join(&b.endpoint, "/v1/web-search"),
        Kind::Firecrawl => join(&b.endpoint, "/v2/search"),
    }
}

/// 需要密钥那几家的统一检查：`None` 只可能来自手工构造的 `Backend`，故给可执行文案而不 panic。
fn require_key(b: &Backend) -> Result<&str, String> {
    b.key.as_deref().ok_or_else(|| {
        let names = key_envs_of(b.kind);
        let names = if names.is_empty() {
            "<无>".to_string()
        } else {
            names.join(" / ")
        };
        format!("{} 需要 API key（{names} 未配置或为空）", kind_slug(b.kind))
    })
}

/// 这家读哪些 env 取密钥（有序接受名）；空切片 = 不读（只有 SearXNG）。
fn key_envs_of(kind: Kind) -> &'static [&'static str] {
    TABLE
        .iter()
        .find(|row| row.kind == kind)
        .map(|row| row.key_envs)
        .unwrap_or(&[])
}

/// `limit` 的 clamp（见 [`MIN_LIMIT`] / [`MAX_LIMIT`]）。
fn clamp_limit(limit: usize) -> usize {
    limit.clamp(MIN_LIMIT, MAX_LIMIT)
}

/// 统一加 `Authorization: Bearer`；用 `HeaderValue::from_str` 显式校验，否则脏 key 的错误会推迟到 `send()` 且看不出是哪一家。
fn bearer(req: RequestBuilder, key: &str) -> Result<RequestBuilder, String> {
    let value = HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| "API key 含非法 HTTP header 字符（换行 / 非 ASCII）".to_string())?;
    Ok(req.header(AUTHORIZATION, value))
}

/// 按 `kind` 穷尽分派构造请求（纯函数，不 send）：SearXNG `GET /search?q=&format=json`（无鉴权、无 `limit`）、DeepSeek `POST /v1/tools/search`、Tavily `POST /search`、Bocha `POST /v1/web-search`、Firecrawl `POST /v2/search`，后四家均需 `Authorization: Bearer`。
pub fn plan(
    client: &Client,
    b: &Backend,
    query: &str,
    limit: usize,
) -> Result<RequestBuilder, String> {
    let limit = clamp_limit(limit);
    let url = request_url(b);

    match b.kind {
        Kind::Searxng => {
            let mut url = Url::parse(&url).map_err(|e| {
                format!("searxng 实例地址非法：`{url}`（{e}）—— 检查 {ENV_SEARXNG_URL}")
            })?;
            url.query_pairs_mut()
                .append_pair("q", query)
                .append_pair("format", "json");
            Ok(client.get(url))
        }
        Kind::Deepseek => bearer(
            client.post(url).json(&json!({
                "query": query,
                "count": limit,
                "need_content": false,
            })),
            require_key(b)?,
        ),
        Kind::Tavily => bearer(
            client.post(url).json(&json!({
                "query": query,
                "max_results": limit,
                "search_depth": "basic",
            })),
            require_key(b)?,
        ),
        Kind::Bocha => bearer(
            client.post(url).json(&json!({
                "query": query,
                "count": limit,
                "summary": false,
            })),
            require_key(b)?,
        ),
        Kind::Firecrawl => bearer(
            client.post(url).json(&json!({
                "query": query,
                "limit": limit,
            })),
            // 官方 API 要求 `Authorization`，不带只换回 401；这里能给出「改哪个 env」的可执行文案，不猜它可能免 key。
            require_key(b)?,
        ),
    }
}

// ---------- 响应映射 ----------

/// 一条搜索命中 —— 五家的响应最终都收敛到 `title` / `url` / `snippet` 三个字段（跨家不可比的 `score` 之类不收）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// 沿路径取值（`Value::get` 对非对象返回 `None`，故天然容错）。
fn dig<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cur = v;
    for key in path {
        cur = cur.get(key)?;
    }
    Some(cur)
}

/// 取一个字符串字段：缺失 / `null` / 类型不对 → `None`（**绝不 panic、绝不猜**）。
fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// `code` 字段：接受数字，也接受数字**字符串**（部分网关会把 `200` 序列化成 `"200"`）。
fn code_of(v: &Value) -> Option<i64> {
    let raw = v.get("code")?;
    raw.as_i64()
        .or_else(|| raw.as_str().and_then(|s| s.trim().parse().ok()))
}

/// 在若干候选路径里找第一个数组（容纳同一家的多个 API 版本）；数组缺失/`null`/非数组 ⇒ `None`（链继续），**不是**空结果（链停）。
fn take_array<'a>(v: &'a Value, paths: &[&[&str]]) -> Option<&'a [Value]> {
    paths
        .iter()
        .find_map(|path| dig(v, path).and_then(Value::as_array).map(Vec::as_slice))
}

/// 一组结果对象 → `Vec<SearchHit>`：非对象元素与 `url` 为空的条目跳过，`title`/`snippet` 缺失给空串，未知字段忽略。
fn map_hits(
    items: &[Value],
    title_key: &str,
    url_key: &str,
    snippet_keys: &[&str],
) -> Vec<SearchHit> {
    let mut hits = Vec::with_capacity(items.len());
    for item in items {
        if !item.is_object() {
            continue;
        }
        let Some(url) = str_field(item, url_key).filter(|u| !u.trim().is_empty()) else {
            continue;
        };
        let title = str_field(item, title_key).unwrap_or_default();
        // `snippet_keys` 多选一：Bocha 的 `summary` 只在请求 `summary:true` 时才有，留作兜底。
        let snippet = snippet_keys
            .iter()
            .find_map(|key| str_field(item, key))
            .unwrap_or_default();
        hits.push(SearchHit {
            title,
            url,
            snippet,
        });
    }
    hits
}

/// 把错误信封压成一行可读的文案（尽量不把整个 JSON 塞进提示）。
fn brief(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(e) = str_field(v, "error") {
        return e;
    }
    if let Some(m) = str_field(v, "message") {
        return m;
    }
    v.to_string()
}

/// SearXNG 的 JSON 前提检查：`search.formats` 没开 `json` 时它回 **`200 + text/html`**，故先查 `Content-Type`，非 JSON 直接给出「去开 json」的修复指引。
fn ensure_json_ctype(ctype: Option<&str>) -> Result<(), String> {
    let essence = ctype
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if essence == "application/json" || essence.ends_with("+json") {
        return Ok(());
    }
    let seen = match ctype {
        Some(c) if !c.trim().is_empty() => c.trim().to_string(),
        _ => "<no Content-Type>".to_string(),
    };
    Err(format!(
        "searxng returned {seen} — enable `json` in search.formats (settings.yml)"
    ))
}

/// 响应映射（纯函数）：只看 `Content-Type` 与正文（非 2xx 已在 [`crate::fetch_capped`] 变成 [`crate::FetchError::Status`]），但 2xx 正文里各家自己的错误字段仍要认领。
pub fn parse(kind: Kind, ctype: Option<&str>, body: &str) -> Result<Vec<SearchHit>, String> {
    // SearXNG 必须先查 ctype：HTML 一定能证明 json 没开，顺序写反就变成误导性的「不是合法 JSON」。
    if kind == Kind::Searxng {
        ensure_json_ctype(ctype)?;
    }

    let value: Value = serde_json::from_str(body)
        .map_err(|e| format!("{} 返回的不是合法 JSON：{e}", kind_slug(kind)))?;

    match kind {
        Kind::Deepseek => deepseek_hits(&value),
        Kind::Searxng => searxng_hits(&value),
        Kind::Tavily => tavily_hits(&value),
        Kind::Bocha => bocha_hits(&value),
        Kind::Firecrawl => firecrawl_hits(&value),
    }
}

/// DeepSeek：`results[]{title, url, snippet, summary}`，`summary` 优先、`snippet` 兜底；错误形态是 OpenAI 兼容信封 `{"error":{"message",…}}`。
fn deepseek_hits(v: &Value) -> Result<Vec<SearchHit>, String> {
    if let Some(items) = take_array(v, &[&["results"]]) {
        return Ok(map_hits(items, "title", "url", &["summary", "snippet"]));
    }
    if let Some(error) = v.get("error") {
        return Err(format!("deepseek error: {}", brief(error)));
    }
    Err("deepseek 响应缺少 results 数组".to_string())
}

/// SearXNG：`results[]{title, url, content}`（正文键是 `content` 不是 `snippet`）；`unresponsive_engines` 等一律忽略。
fn searxng_hits(v: &Value) -> Result<Vec<SearchHit>, String> {
    let items = take_array(v, &[&["results"]])
        .ok_or_else(|| "searxng 响应缺少 results 数组".to_string())?;
    Ok(map_hits(items, "title", "url", &["content"]))
}

/// Tavily：`results[]{title, url, content}`；错误形态 `{"detail":{"error":…}}`（未核，故判据宽松：多认一个错误只是多试一家）。
fn tavily_hits(v: &Value) -> Result<Vec<SearchHit>, String> {
    if let Some(items) = take_array(v, &[&["results"]]) {
        return Ok(map_hits(items, "title", "url", &["content"]));
    }
    if let Some(detail) = v.get("detail") {
        return Err(format!("tavily detail: {}", brief(detail)));
    }
    Err("tavily 响应缺少 results 数组".to_string())
}

/// Bocha：`data.webPages.value[]{name, url, snippet, summary}`（也兼容不带 `data` 信封的形态，故候选路径两条）；`code` 存在且非 200 即报错，不存在则不假设。
fn bocha_hits(v: &Value) -> Result<Vec<SearchHit>, String> {
    if let Some(code) = code_of(v)
        && code != 200
    {
        let msg = str_field(v, "msg").unwrap_or_else(|| "(响应里没有 msg)".to_string());
        return Err(format!("bocha code={code}: {msg}"));
    }
    let items = take_array(v, &[&["data", "webPages", "value"], &["webPages", "value"]])
        .ok_or_else(|| "bocha 响应缺少 data.webPages.value 数组".to_string())?;
    // `snippet` 优先，`summary` 兜底（我们请求的是 `summary:false`，正常只有前者）。
    Ok(map_hits(items, "name", "url", &["snippet", "summary"]))
}

/// Firecrawl：`data.web[]{title, url, description}`（v2），同时收 v1 的 `data[]`；错误形态 `{"success": false, "error": …}`（未核，故宽松认领）。
fn firecrawl_hits(v: &Value) -> Result<Vec<SearchHit>, String> {
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        let why = v
            .get("error")
            .map(brief)
            .unwrap_or_else(|| "(响应里没有 error)".to_string());
        return Err(format!("firecrawl success=false: {why}"));
    }
    let items = take_array(v, &[&["data", "web"], &["data"]])
        .ok_or_else(|| "firecrawl 响应缺少 data.web 数组".to_string())?;
    Ok(map_hits(items, "title", "url", &["description"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 常量根（`TABLE` 里的行）：追加路径。
    #[test]
    fn test_join_appends_path_to_bare_root() {
        assert_eq!(
            join("https://api.tavily.com", "/search"),
            "https://api.tavily.com/search"
        );
        assert_eq!(
            join("https://api.bochaai.com/", "/v1/web-search"),
            "https://api.bochaai.com/v1/web-search"
        );
    }

    /// 末尾已带该路径 → **不重复追加**（`…/search/search` 只会换回一个 404）。
    #[test]
    fn test_join_does_not_double_the_suffix() {
        assert_eq!(
            join("https://searx.be/search", "/search"),
            "https://searx.be/search"
        );
        assert_eq!(
            join("https://searx.be/search/", "/search"),
            "https://searx.be/search"
        );
    }

    /// 子路径原样保留 —— 实例常挂在 `https://example.com/searxng` 下。
    #[test]
    fn test_join_keeps_subpath_prefix() {
        assert_eq!(
            join("https://example.com/searxng", "/search"),
            "https://example.com/searxng/search"
        );
    }

    /// 用户把浏览器里那条地址整条贴进来：残留的 `q` 必须丢掉，否则 Flask 取第一个 `q`。
    #[test]
    fn test_join_drops_pasted_query_and_fragment() {
        assert_eq!(
            join(
                "https://searx.be/search?q=old+browsing+query&format=html",
                "/search"
            ),
            "https://searx.be/search"
        );
        assert_eq!(
            join("https://searx.be/search#results", "/search"),
            "https://searx.be/search"
        );
        // 查询串存在时**仍然**要能认出「后缀已在」（不能拼成 `…?q=x/search`）。
        assert_eq!(
            join("https://searx.be/api/search?q=x", "/search"),
            "https://searx.be/api/search"
        );
    }

    /// 解析不了（空串 / 相对地址）→ 退回朴素拼接，**不 panic**（错误由下游给上下文）。
    #[test]
    fn test_join_falls_back_for_non_url_root() {
        assert_eq!(join("", "/search"), "/search");
        assert_eq!(join("searx.local/", "/search"), "searx.local/search");
    }

    /// 粘贴事故的端到端形态：`plan` 产出的 URL 里 `q` 只出现一次且是我们传的那个。
    #[test]
    fn test_plan_searxng_from_pasted_browser_url_has_exactly_one_query() {
        let client = Client::new();
        let backend = Backend {
            kind: Kind::Searxng,
            endpoint: "https://searx.be/search?q=old+browsing+query&format=html".to_string(),
            key: None,
        };

        let url = plan(&client, &backend, "rust error handling", 3)
            .expect("plan")
            .build()
            .expect("build")
            .url()
            .to_string();

        assert_eq!(
            url, "https://searx.be/search?q=rust+error+handling&format=json",
            "陈旧的 `q` 必须被清掉（否则搜索跑在旧查询词上）"
        );
        assert_eq!(url.matches("q=").count(), 1, "`q` 只能出现一次：{url}");
    }

    /// 手工构造的无 key `Backend` 拿到的是点名 env 的可执行文案。
    #[test]
    fn test_plan_firecrawl_without_key_names_the_env() {
        let client = Client::new();
        let backend = Backend {
            kind: Kind::Firecrawl,
            endpoint: FIRECRAWL_ROOT.to_string(),
            key: None,
        };

        let err = plan(&client, &backend, "rust", 3).expect_err("无 key 必须构造期报错");
        assert!(err.contains(ENV_FIRECRAWL_KEY), "{err}");
    }
}
