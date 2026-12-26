//! 后端链的唯一真值：一张 const `TABLE` + 两个穷尽 `match`；家的差异全是**数据**，加一家漏改臂是编译错误。

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};

use crate::{Backend, KeySpec, Kind, WebSearchConfig};

// ---------- 常量：端点与上限 ----------

/// DeepSeek 服务根（`plan` 追加 `/v1/tools/search`）。
const DEEPSEEK_ROOT: &str = "https://api.deepseek.com";
/// Tavily 服务根（`plan` 追加 `/search`）。
const TAVILY_ROOT: &str = "https://api.tavily.com";
/// 元宝搜索（腾讯云 SearchPro，服务 API KEY 方式）服务根（`plan` 追加 `/SearchPro`）。
const YUANBAO_ROOT: &str = "https://api.wsa.cloud.tencent.com";

/// `limit` 的契约上限；`plan` 再做一次 clamp，因为越界会被对端判成 400。
pub const MAX_LIMIT: usize = 20;
/// `limit` 的下限。`0` 会让部分后端直接报错，而「要 0 条结果」也不是有意义的请求。
pub const MIN_LIMIT: usize = 1;

// ---------- 表 ----------

/// 后端链的一行 —— 一家的全部静态差异；只放真实存在差异的旋钮。
struct Row {
    kind: Kind,
    /// 服务根地址常量，`plan` 追加各自路径（见 [`request_url`]）。
    endpoint: &'static str,
    /// 这家在 `config.toml` 的 `[websearch]` 段里读哪个键取密钥。
    key_field: &'static str,
    /// 这家在 `[websearch]` 段的月度额度键名。
    limit_field: &'static str,
    /// 月度额度缺省值（`0` = 不限）。
    default_limit: u32,
    /// 每月免费次数（超出后按 `price_per_1k` 计费；`0` = 无免费档）。
    free_limit: u32,
    /// 超出免费档后的单价（元 / 1000 次；`None` = 无付费档，超额即硬闸）。
    price_per_1k: Option<u32>,
}

/// 后端链的唯一真值，顺序即链序：tavily → yuanbao → deepseek。
const TABLE: &[Row] = &[
    Row {
        kind: Kind::Tavily,
        endpoint: TAVILY_ROOT,
        key_field: "tavily_key",
        limit_field: "tavily_monthly_limit",
        default_limit: crate::DEFAULT_TAVILY_MONTHLY_LIMIT,
        free_limit: 1000,
        price_per_1k: None,
    },
    Row {
        kind: Kind::Yuanbao,
        endpoint: YUANBAO_ROOT,
        key_field: "yuanbao_key",
        limit_field: "yuanbao_monthly_limit",
        default_limit: crate::DEFAULT_YUANBAO_MONTHLY_LIMIT,
        free_limit: 2000,
        price_per_1k: Some(4),
    },
    Row {
        kind: Kind::Deepseek,
        endpoint: DEEPSEEK_ROOT,
        key_field: "deepseek_key",
        limit_field: "deepseek_monthly_limit",
        default_limit: crate::DEFAULT_DEEPSEEK_MONTHLY_LIMIT,
        free_limit: 0,
        price_per_1k: Some(5),
    },
];

/// `[websearch]` 段键表：由 [`TABLE`] 派生（顺序即链序），供 UI / app 列搜索后端字段。
const DERIVED_KEY_SPECS: [KeySpec; TABLE.len()] = derive_key_specs();
pub const KEY_SPECS: &[KeySpec] = &DERIVED_KEY_SPECS;

/// 后端键的名称表（顺序即链序）：`backend` 参数的合法取值。
pub const BACKEND_NAMES: [&str; TABLE.len()] = derive_slugs();

const fn derive_slugs() -> [&'static str; TABLE.len()] {
    let mut out = [""; TABLE.len()];
    let mut i = 0;
    while i < TABLE.len() {
        out[i] = TABLE[i].kind.slug();
        i += 1;
    }
    out
}

/// 月份额度键表（由 [`TABLE`] 派生）：只供 `init` 模板的**注释行**用，不得写进生效行。
const DERIVED_LIMIT_SPECS: [LimitSpec; TABLE.len()] = derive_limit_specs();
pub const LIMIT_SPECS: &[LimitSpec] = &DERIVED_LIMIT_SPECS;

/// `[websearch]` 段的一个月度额度键：字段名与缺省值（`0` = 不限）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitSpec {
    pub field: &'static str,
    pub default_limit: u32,
}

/// 一家后端的静态成本档（由 [`TABLE`] 派生，供 `/status` 与结果成本行用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CostSpec {
    pub kind: Kind,
    pub free_limit: u32,
    pub price_per_1k: Option<u32>,
}

/// 成本档表（由 [`TABLE`] 派生，顺序即链序）。
const DERIVED_COST_SPECS: [CostSpec; TABLE.len()] = derive_cost_specs();
pub const COST_SPECS: &[CostSpec] = &DERIVED_COST_SPECS;

const fn derive_cost_specs() -> [CostSpec; TABLE.len()] {
    let mut out = [CostSpec {
        kind: Kind::Tavily,
        free_limit: 0,
        price_per_1k: None,
    }; TABLE.len()];
    let mut i = 0;
    while i < TABLE.len() {
        out[i] = CostSpec {
            kind: TABLE[i].kind,
            free_limit: TABLE[i].free_limit,
            price_per_1k: TABLE[i].price_per_1k,
        };
        i += 1;
    }
    out
}

/// 某家后端的成本档（供结果成本行渲染）。
pub fn cost_spec(kind: Kind) -> CostSpec {
    COST_SPECS
        .iter()
        .copied()
        .find(|c| c.kind == kind)
        .unwrap_or(COST_SPECS[0])
}

/// 由 [`TABLE`] 逐行推出月度额度键表。
const fn derive_limit_specs() -> [LimitSpec; TABLE.len()] {
    let mut out = [LimitSpec {
        field: "",
        default_limit: 0,
    }; TABLE.len()];
    let mut i = 0;
    while i < TABLE.len() {
        out[i] = LimitSpec {
            field: TABLE[i].limit_field,
            default_limit: TABLE[i].default_limit,
        };
        i += 1;
    }
    out
}

/// 某家对应的 `[websearch]` 密钥键名（`plan` 报错文案与 `backend` 未配 key 提示共用）。
pub fn key_field(kind: Kind) -> &'static str {
    match kind {
        Kind::Deepseek => "deepseek_key",
        Kind::Tavily => "tavily_key",
        Kind::Yuanbao => "yuanbao_key",
    }
}

/// 由 [`TABLE`] 逐行推出键表：字段名取 `key_field`，`is_url` 恒 false（三家都是 key 形态）。
const fn derive_key_specs() -> [KeySpec; TABLE.len()] {
    let mut out = [KeySpec {
        field: "",
        is_url: false,
    }; TABLE.len()];
    let mut i = 0;
    while i < TABLE.len() {
        out[i] = KeySpec {
            field: TABLE[i].key_field,
            is_url: false,
        };
        i += 1;
    }
    out
}

/// 把配置取值规整成「配了 / 没配」：空串与纯空白算没配，值去首尾空白。
fn non_empty(raw: Option<&str>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// 由 [`TABLE`] + `config.toml` 的 `[websearch]` 段解析出一条冻结的链：未配 key 的行在这一步剔除，故零配置时链为空、`degraded_hint` 可达。
pub fn resolve_backends(cfg: &WebSearchConfig) -> Vec<Backend> {
    let mut chain: Vec<Backend> = Vec::with_capacity(TABLE.len());

    for row in TABLE {
        let Some(key) = non_empty(cfg.key_for(row.key_field)) else {
            continue;
        };
        let limit = cfg.limit_for(row.limit_field).unwrap_or(row.default_limit);
        chain.push(Backend {
            kind: row.kind,
            endpoint: row.endpoint.to_string(),
            key: Some(key),
            // `0` = 不限；`Option<u32>` 把「未配置」与「配置成 0」归一为同语义。
            cap: (limit > 0).then_some(limit),
        });
    }

    chain
}

// ---------- 请求构造 ----------

/// 后端的稳定小写标识：`[via x]` 标签、fixture 文件名、错误理由三处共用（不用 `Debug`，它随重构而变）。
pub fn kind_slug(kind: Kind) -> &'static str {
    kind.slug()
}

/// 拼 `根 + 路径`：已带该后缀就不重复追加（去尾斜杠后比），查询字符串与片段一律清掉。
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
        Kind::Tavily => join(&b.endpoint, "/search"),
        Kind::Yuanbao => join(&b.endpoint, "/SearchPro"),
    }
}

/// 密钥检查：`None` 只可能来自手工构造的 `Backend`，故给可执行文案而不 panic。
fn require_key(b: &Backend) -> Result<&str, String> {
    b.key.as_deref().ok_or_else(|| {
        format!(
            "{} 需要 API key（config.toml 的 websearch.{} 未配置或为空）",
            kind_slug(b.kind),
            key_field_of(b.kind)
        )
    })
}

/// 这家在 `websearch` 段里读哪个键取密钥。
fn key_field_of(kind: Kind) -> &'static str {
    TABLE
        .iter()
        .find(|row| row.kind == kind)
        .map(|row| row.key_field)
        .unwrap_or("")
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

/// 按 `kind` 穷尽分派构造请求（纯函数，不 send）：DeepSeek `POST /v1/tools/search`、Tavily `POST /search`，均需 `Authorization: Bearer`。
pub fn plan(
    client: &Client,
    b: &Backend,
    query: &str,
    limit: usize,
) -> Result<RequestBuilder, String> {
    let limit = clamp_limit(limit);
    let url = request_url(b);

    match b.kind {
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
        Kind::Yuanbao => bearer(
            client.post(url).json(&json!({
                "Query": query,
                "Cnt": yuanbao_cnt(limit),
                "NeedContent": false,
            })),
            require_key(b)?,
        ),
    }
}

/// 元宝 `Cnt` 只接受 10/20/30/40/50：取最小的合法档 ≥ limit（8→10、11→20、超过 50 归 50）。
fn yuanbao_cnt(limit: usize) -> usize {
    [10usize, 20, 30, 40, 50]
        .into_iter()
        .find(|&c| c >= limit)
        .unwrap_or(50)
}

// ---------- 响应映射 ----------

/// 一条搜索命中 —— 各家的响应最终都收敛到 `title` / `url` / `snippet` 三个字段（跨家不可比的 `score` 之类不收）。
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
        // `snippet_keys` 多选一：`summary` 与 `snippet` 两者取先出现的。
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

/// 响应映射（纯函数）：只看正文（非 2xx 已在 [`crate::fetch_capped`] 变成 [`crate::FetchError::Status`]），但 2xx 正文里各家自己的错误字段仍要认领。
pub fn parse(kind: Kind, body: &str) -> Result<Vec<SearchHit>, String> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| format!("{} 返回的不是合法 JSON：{e}", kind_slug(kind)))?;

    match kind {
        Kind::Deepseek => deepseek_hits(&value),
        Kind::Tavily => tavily_hits(&value),
        Kind::Yuanbao => yuanbao_hits(&value),
    }
}

/// DeepSeek：`results[]{title, url, snippet, summary}`，`summary` 优先、`snippet` 兜底；错误形态是 OpenAI 兼容信封 `{"error":{"message",…}}`。
fn deepseek_hits(v: &Value) -> Result<Vec<SearchHit>, String> {
    if let Some(items) = take_array(v, &[&["results"]]) {
        return Ok(map_hits(items, "title", "url", &["summary", "snippet"]));
    }
    if let Some(error) = v.get("error") {
        return Err(format!("deepseek 错误：{}", brief(error)));
    }
    Err("deepseek 响应缺少 results 数组".to_string())
}

/// Tavily：`results[]{title, url, content}`；错误形态 `{"detail":{"error":…}}`（未核，故判据宽松：多认一个错误只是多试一家）。
fn tavily_hits(v: &Value) -> Result<Vec<SearchHit>, String> {
    if let Some(items) = take_array(v, &[&["results"]]) {
        return Ok(map_hits(items, "title", "url", &["content"]));
    }
    if let Some(detail) = v.get("detail") {
        return Err(format!("tavily 错误：{}", brief(detail)));
    }
    Err("tavily 响应缺少 results 数组".to_string())
}

/// 元宝搜索：`Response.Pages` 是 JSON 文本数组（每条需二次解析）；错误信封在 `Response.Error` 或顶层 `Error`，`Msg` 带业务提示。
fn yuanbao_hits(v: &Value) -> Result<Vec<SearchHit>, String> {
    let response = v.get("Response").unwrap_or(v);
    if let Some(err) = response.get("Error").or_else(|| v.get("Error")) {
        return Err(format!("yuanbao 错误：{}", brief(err)));
    }
    let Some(raw_pages) = response.get("Pages") else {
        if let Some(msg) = response
            .get("Msg")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Err(format!("yuanbao 提示：{msg}"));
        }
        return Err("yuanbao 响应缺少 Response.Pages 数组".to_string());
    };
    let Some(pages) = raw_pages.as_array() else {
        return Err("yuanbao 响应缺少 Response.Pages 数组".to_string());
    };
    let mut hits = Vec::with_capacity(pages.len());
    for page in pages {
        let Some(text) = page.as_str() else { continue };
        let Ok(item) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if !item.is_object() {
            continue;
        }
        let Some(url) = str_field(&item, "url").filter(|u| !u.trim().is_empty()) else {
            continue;
        };
        let title = str_field(&item, "title").unwrap_or_default();
        let passage = str_field(&item, "passage").unwrap_or_default();
        let content = str_field(&item, "content").unwrap_or_default();
        let snippet = if passage.is_empty() { content } else { passage };
        hits.push(SearchHit {
            title,
            url,
            snippet,
        });
    }
    Ok(hits)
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
            join("https://api.deepseek.com", "/v1/tools/search"),
            "https://api.deepseek.com/v1/tools/search"
        );
    }

    /// 末尾已带该路径 → **不重复追加**（`…/search/search` 只会换回一个 404）。
    #[test]
    fn test_join_does_not_double_the_suffix() {
        assert_eq!(
            join("https://api.tavily.com/search", "/search"),
            "https://api.tavily.com/search"
        );
        assert_eq!(
            join("https://api.tavily.com/search/", "/search"),
            "https://api.tavily.com/search"
        );
    }

    /// 子路径原样保留。
    #[test]
    fn test_join_keeps_subpath_prefix() {
        assert_eq!(
            join("https://example.com/proxy", "/search"),
            "https://example.com/proxy/search"
        );
    }

    /// 用户把带查询串 / 片段的地址整条贴进来：一律清掉。
    #[test]
    fn test_join_drops_pasted_query_and_fragment() {
        assert_eq!(
            join("https://api.tavily.com/search?q=old&format=html", "/search"),
            "https://api.tavily.com/search"
        );
        assert_eq!(
            join("https://api.tavily.com/search#results", "/search"),
            "https://api.tavily.com/search"
        );
        // 查询串存在时**仍然**要能认出「后缀已在」（不能拼成 `…?q=x/search`）。
        assert_eq!(
            join("https://api.tavily.com/api/search?q=x", "/search"),
            "https://api.tavily.com/api/search"
        );
    }

    /// 解析不了（空串 / 相对地址）→ 退回朴素拼接，**不 panic**（错误由下游给上下文）。
    #[test]
    fn test_join_falls_back_for_non_url_root() {
        assert_eq!(join("", "/search"), "/search");
        assert_eq!(join("tavily.local/", "/search"), "tavily.local/search");
    }

    /// 元宝 `Cnt`：只接受 10/20/30/40/50，取最小合法档 ≥ limit；超过上限归 50。
    #[test]
    fn test_yuanbao_cnt_picks_the_smallest_valid_tier() {
        for (asked, want) in [
            (1usize, 10),
            (10, 10),
            (11, 20),
            (20, 20),
            (21, 30),
            (30, 30),
            (31, 40),
            (40, 40),
            (41, 50),
            (50, 50),
            (51, 50),
        ] {
            assert_eq!(yuanbao_cnt(asked), want, "limit={asked}");
        }
    }

    /// 手工构造的无 key `Backend` 拿到的是点名 `config.toml` 键的可执行文案。
    #[test]
    fn test_plan_without_key_names_the_config_field() {
        let client = Client::new();
        let backend = Backend {
            kind: Kind::Deepseek,
            endpoint: DEEPSEEK_ROOT.to_string(),
            key: None,
            cap: None,
        };

        let err = plan(&client, &backend, "rust", 3).expect_err("无 key 必须构造期报错");
        assert!(err.contains("websearch.deepseek_key"), "{err}");
    }

    /// 月度额度：`resolve_backends` 按 `[websearch]` 三键填 `cap`（缺省 1000 / 不限 / 不限，`0` = 不限）。
    #[test]
    fn test_resolve_backends_fills_monthly_caps() {
        let cfg = WebSearchConfig {
            deepseek_key: Some("d".into()),
            tavily_key: Some("t".into()),
            yuanbao_key: Some("y".into()),
            ..Default::default()
        };
        let caps: Vec<Option<u32>> = resolve_backends(&cfg).into_iter().map(|b| b.cap).collect();
        assert_eq!(
            caps,
            vec![Some(1000), None, None],
            "缺省：tavily 1000、yuanbao 不限（免费 2000 后按 4 元/1000 计费）、deepseek 不限"
        );

        let cfg = WebSearchConfig {
            tavily_monthly_limit: Some(0),
            deepseek_monthly_limit: Some(50),
            yuanbao_monthly_limit: Some(2500),
            tavily_key: Some("t".into()),
            deepseek_key: Some("d".into()),
            yuanbao_key: Some("y".into()),
        };
        let caps: Vec<Option<u32>> = resolve_backends(&cfg).into_iter().map(|b| b.cap).collect();
        assert_eq!(
            caps,
            vec![None, Some(2500), Some(50)],
            "`0` 显式 = 不限 ⇒ None；正数 ⇒ Some(n)（显式上限恢复硬闸）"
        );
    }

    /// `COST_SPECS` 由 `TABLE` 派生：免费档 1000 / 2000 / 0，付费单价 None / 4 / 5。
    #[test]
    fn test_cost_specs_derived_from_table() {
        let free: Vec<u32> = COST_SPECS.iter().map(|c| c.free_limit).collect();
        let price: Vec<Option<u32>> = COST_SPECS.iter().map(|c| c.price_per_1k).collect();
        assert_eq!(free, vec![1000, 2000, 0]);
        assert_eq!(price, vec![None, Some(4), Some(5)]);
        assert_eq!(cost_spec(Kind::Yuanbao).free_limit, 2000);
        assert_eq!(cost_spec(Kind::Deepseek).price_per_1k, Some(5));
    }

    /// `LIMIT_SPECS` 由 `TABLE` 派生：三项顺序即链序、默认值 1000 / 0 / 0；不混进 `KEY_SPECS`。
    #[test]
    fn test_limit_specs_derived_from_table_and_never_in_key_specs() {
        let fields: Vec<&str> = LIMIT_SPECS.iter().map(|s| s.field).collect();
        assert_eq!(
            fields,
            vec![
                "tavily_monthly_limit",
                "yuanbao_monthly_limit",
                "deepseek_monthly_limit"
            ]
        );
        let defaults: Vec<u32> = LIMIT_SPECS.iter().map(|s| s.default_limit).collect();
        assert_eq!(defaults, vec![1000, 0, 0]);
        let key_fields: Vec<&str> = KEY_SPECS.iter().map(|s| s.field).collect();
        assert_eq!(
            key_fields,
            vec!["tavily_key", "yuanbao_key", "deepseek_key"],
            "额度键绝不得混进 KEY_SPECS（init 的生效行靠它）"
        );
    }

    /// `BACKEND_NAMES` 与 `Kind::from_name` 同源：`backend` 参数只认这三家（大小写无关）。
    #[test]
    fn test_backend_names_round_trip_through_from_name() {
        assert_eq!(BACKEND_NAMES, ["tavily", "yuanbao", "deepseek"]);
        for (name, kind) in [
            ("tavily", Kind::Tavily),
            ("DEEPSEEK", Kind::Deepseek),
            (" Yuanbao ", Kind::Yuanbao),
        ] {
            assert_eq!(Kind::from_name(name), Some(kind), "{name}");
        }
        assert_eq!(Kind::from_name("bogus"), None);
    }

    /// `key_field` 与 `TABLE` 的 `key_field` 同源（`plan` 报错文案与 `backend` 提示共用）。
    #[test]
    fn test_key_field_matches_table() {
        for row in TABLE {
            assert_eq!(key_field(row.kind), row.key_field);
        }
    }
}
