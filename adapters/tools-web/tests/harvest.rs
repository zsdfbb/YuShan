//! 人工采集工具（全部 `#[ignore]`、不进 CI、会写仓库文件）：用 `plan` 发**产品同款请求**，把响应按 `{status, headers, body}` 信封冻进 `tests/fixtures/` —— 信封而非裸 body，因为 SearXNG 的静默失败是 `200 + text/html` 这一个 header 事实。

use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::{CONTENT_TYPE, HeaderMap};
use reqwest::{Client, RequestBuilder};
use serde_json::{Map, Value};
use ys_tools_web::{
    Backend, Kind, WebSearchConfig, build_client, kind_slug, parse, plan, resolve_backends,
};

/// 单次请求的超时。比产品里的预算宽（这是人跑的，宁可等也不愿意少采一份）。
const TIMEOUT: Duration = Duration::from_secs(30);

/// 「空结果」用例的查询串：长随机串而非空串（空串在部分后端是 400，会把空结果采成错误）。
const EMPTY_QUERY: &str = "yushan-zzq9-no-such-page-7f3a4c1e";

/// 读 `~/.yushan/config.json` 的 `websearch` 段（与产品同源：harvest 不认环境变量）。
fn websearch_config() -> WebSearchConfig {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let dir = home.expect("未设 HOME/USERPROFILE，找不到 ~/.yushan/config.json");
    let path = PathBuf::from(dir).join(".yushan").join("config.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("读不了 {}：{e}（harvest 是人工采集工具）", path.display()));
    let root: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("{} 不是合法 JSON：{e}", path.display()));
    let Some(section) = root.get("websearch") else {
        panic!(
            "{} 里没有 `websearch` 段。harvest 是人工采集工具，先配好那一段再跑；见 tests/fixtures/README.md 第四节",
            path.display()
        );
    };
    let field = |name: &str| -> Option<String> {
        section
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    WebSearchConfig {
        searxng_url: field("searxng_url"),
        deepseek_key: field("deepseek_key"),
        tavily_key: field("tavily_key"),
        bocha_key: field("bocha_key"),
        firecrawl_key: field("firecrawl_key"),
    }
}

/// 取一个必需配置键；缺失或为空即**红**（harvest 不做「静默跳过」）。
fn require_key(field: &str) -> String {
    websearch_config()
        .key_for(field)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            panic!(
                "config.json 的 websearch.{field} 未配置或为空。harvest 是人工采集工具，先配好再跑；\
                 见 tests/fixtures/README.md 第四节"
            )
        })
}

/// 从产品那份 `TABLE` 取端点（刻意不硬编码，否则改了表脚本会静默打旧地址且一路绿灯）；`key` 由调用方给以支持坏 key 用例。
fn backend_of(kind: Kind, key: Option<String>) -> Backend {
    let mut backend = resolve_backends(&websearch_config())
        .into_iter()
        .find(|b| b.kind == kind)
        .unwrap_or_else(|| {
            panic!(
                "`resolve_backends` 里没有 {} —— config.json 的 websearch 段里该配的键（key / 实例地址）没配吗？",
                kind_slug(kind)
            )
        });
    backend.key = key;
    backend
}

/// 与产品同款的 client（UA / CONNECT_TIMEOUT / 重定向策略都一致）。
fn client() -> Client {
    build_client().expect("build_client")
}

/// 发请求并原样取回（状态、响应头、正文）。
async fn fire(req: RequestBuilder, label: &str) -> (u16, HeaderMap, Vec<u8>) {
    let resp = req
        .timeout(TIMEOUT)
        .send()
        .await
        .unwrap_or_else(|e| panic!("[{label}] 请求失败：{e}"));
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = resp
        .bytes()
        .await
        .unwrap_or_else(|e| panic!("[{label}] 读响应体失败：{e}"))
        .to_vec();
    (status, headers, body)
}

/// `Content-Type` 原样（缺头即 `None`）。
fn ctype_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn fixture_path(kind: Kind, case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(format!("{}_{case}.json", kind_slug(kind)))
}

/// 把响应原样冻进 `tests/fixtures/<kind>_<case>.json`：密钥卫生做成断言（含则拒写）、正文须合法 UTF-8、排除 `set-cookie`。
fn freeze(kind: Kind, case: &str, status: u16, headers: &HeaderMap, body: &[u8], secrets: &[&str]) {
    let text = std::str::from_utf8(body).unwrap_or_else(|e| {
        panic!(
            "[{}/{case}] 响应体不是合法 UTF-8（{e}）—— 信封的 body 是字符串，无法忠实表示；\
             请手工处理这份响应",
            kind_slug(kind)
        )
    });

    for secret in secrets {
        assert!(
            !secret.is_empty(),
            "[{}/{case}] 空密钥不该被当成「要检查的密钥」传进来",
            kind_slug(kind)
        );
        assert!(
            !text.contains(secret),
            "[{}/{case}] **响应正文里出现了密钥** —— 拒绝写盘（fixture 要进仓库）",
            kind_slug(kind)
        );
        for (name, value) in headers {
            let seen = String::from_utf8_lossy(value.as_bytes());
            assert!(
                !seen.contains(secret),
                "[{}/{case}] **响应头 {name} 里出现了密钥** —— 拒绝写盘（重定向 URL / 回显都可能）",
                kind_slug(kind)
            );
        }
    }

    let mut out_headers = Map::new();
    for (name, value) in headers {
        if name.as_str().eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        out_headers.insert(
            name.as_str().to_string(),
            Value::String(String::from_utf8_lossy(value.as_bytes()).into_owned()),
        );
    }

    let serialized = write_envelope(status, &out_headers, text);
    let path = fixture_path(kind, case);
    std::fs::write(&path, serialized).unwrap_or_else(|e| panic!("写 {} 失败：{e}", path.display()));
    println!(
        "[harvest] 已写入 {}（status={status}，正文 {} 字节）",
        path.display(),
        body.len()
    );
}

/// 信封 → `status` → `headers` → `body` 的 JSON：手工拼键序（`serde_json::Map` 会按键名排序，覆写就产生满屏行序 diff）。
fn write_envelope(status: u16, headers: &Map<String, Value>, body: &str) -> String {
    /// JSON 字符串字面量（含转义）。
    fn quoted(s: &str) -> String {
        serde_json::to_string(s).expect("字符串一定可序列化")
    }

    let mut rendered = String::new();
    for (i, (name, value)) in headers.iter().enumerate() {
        if i > 0 {
            rendered.push(',');
        }
        rendered.push_str(&format!("\n    {}: {value}", quoted(name)));
    }
    format!(
        "{{\n  \"status\": {status},\n  \"headers\": {{{rendered}\n  }},\n  \"body\": {}\n}}\n",
        quoted(body),
    )
}

/// `ok` 用例：用**产品同款请求**采一次正常查询，并自检 `parse` 认得出结果。
async fn harvest_ok_like(client: &Client, backend: &Backend, secrets: &[&str]) {
    let label = format!("{}/ok", kind_slug(backend.kind));
    let req = plan(client, backend, "rust error handling", 3)
        .unwrap_or_else(|e| panic!("[{label}] plan 失败：{e}"));
    let (status, headers, body) = fire(req, &label).await;
    let text = String::from_utf8_lossy(&body).into_owned();

    assert_eq!(status, 200, "[{label}] 期望 200，实得 {status}：{text}");
    let hits = parse(backend.kind, ctype_of(&headers).as_deref(), &text).unwrap_or_else(|e| {
        panic!("[{label}] **自家 parse 认不出真实响应**（字段名很可能已变，这正是 harvest 要发现的）：{e}\n{text}")
    });
    assert!(
        !hits.is_empty(),
        "[{label}] 解析出 0 条命中 —— 要么字段名变了，要么查询词真的没结果：{text}"
    );
    freeze(backend.kind, "ok", status, &headers, &body, secrets);
}

/// `empty` 用例：采「对端对空查询回什么」，不对状态码下断言（采集对象就是这个事实）。
async fn harvest_empty(client: &Client, backend: &Backend, secrets: &[&str]) {
    let label = format!("{}/empty", kind_slug(backend.kind));
    let req = plan(client, backend, EMPTY_QUERY, 3)
        .unwrap_or_else(|e| panic!("[{label}] plan 失败：{e}"));
    let (status, headers, body) = fire(req, &label).await;
    if status != 200 {
        println!(
            "[harvest] ⚠ {label}：status={status}（不是 200 —— 空结果用例采到的是错误，记下来）"
        );
    }
    freeze(backend.kind, "empty", status, &headers, &body, secrets);
}

// ---------- 五家各一个采集测试 ----------

/// DeepSeek：`POST /v1/tools/search`，`Authorization: Bearer`（端点由 [`backend_of`] 从产品的 `TABLE` 取）。
#[tokio::test]
#[ignore = "人工采集：需真实 key + 真实网络，不进 CI"]
async fn harvest_deepseek() {
    let key = require_key("deepseek_key");
    let backend = backend_of(Kind::Deepseek, Some(key.clone()));
    let client = client();

    harvest_ok_like(&client, &backend, &[&key]).await;
    harvest_empty(&client, &backend, &[&key]).await;

    // error 用例：坏 key（真 key 加后缀）采鉴权失败的形态；卫生断言仍传真 key（回显可能带出前缀）。
    let bad = Backend {
        key: Some(format!("{key}-invalid")),
        ..backend.clone()
    };
    let req = plan(&client, &bad, "rust", 3).expect("plan");
    let (status, headers, body) = fire(req, "deepseek/error").await;
    if status == 200 {
        println!(
            "[harvest] ⚠ deepseek/error：坏 key 竟然 200 —— 正文里的 `error` 才是判据（parse 会读它）"
        );
    }
    freeze(Kind::Deepseek, "error", status, &headers, &body, &[&key]);
}

/// Tavily：`POST /search`，`Authorization: Bearer`。
#[tokio::test]
#[ignore = "人工采集：需真实 key + 真实网络，不进 CI"]
async fn harvest_tavily() {
    let key = require_key("tavily_key");
    let backend = backend_of(Kind::Tavily, Some(key.clone()));
    let client = client();

    harvest_ok_like(&client, &backend, &[&key]).await;
    harvest_empty(&client, &backend, &[&key]).await;

    // error 用例：坏 key（真 key 加后缀）采鉴权失败的形态；卫生断言仍传真 key（回显可能带出前缀）。
    let bad = Backend {
        key: Some(format!("{key}-invalid")),
        ..backend.clone()
    };
    let req = plan(&client, &bad, "rust", 3).expect("plan");
    let (status, headers, body) = fire(req, "tavily/error").await;
    if status == 200 {
        println!("[harvest] ⚠ tavily/error：坏 key 竟然 200 —— 值得看一眼正文");
    }
    freeze(Kind::Tavily, "error", status, &headers, &body, &[&key]);
}

/// 博查：`POST /v1/web-search`，`Authorization: Bearer`。
#[tokio::test]
#[ignore = "人工采集：需真实 key + 真实网络，不进 CI"]
async fn harvest_bocha() {
    let key = require_key("bocha_key");
    let backend = backend_of(Kind::Bocha, Some(key.clone()));
    let client = client();

    harvest_ok_like(&client, &backend, &[&key]).await;
    harvest_empty(&client, &backend, &[&key]).await;

    let bad = Backend {
        key: Some(format!("{key}-invalid")),
        ..backend.clone()
    };
    let req = plan(&client, &bad, "rust", 3).expect("plan");
    let (status, headers, body) = fire(req, "bocha/error").await;
    if status == 200 {
        println!(
            "[harvest] ⚠ bocha/error：坏 key 竟然 200 —— 正文里的 `code` 才是判据（parse 会读它）"
        );
    }
    freeze(Kind::Bocha, "error", status, &headers, &body, &[&key]);
}

/// Firecrawl：`POST /v2/search`，`Authorization: Bearer` 必需（官方文档要求，不带只回 401）。
#[tokio::test]
#[ignore = "人工采集：需真实 key + 真实网络，不进 CI"]
async fn harvest_firecrawl() {
    let key = require_key("firecrawl_key");
    let backend = backend_of(Kind::Firecrawl, Some(key.clone()));
    let client = client();
    let secrets = [key.as_str()];

    harvest_ok_like(&client, &backend, &secrets).await;
    harvest_empty(&client, &backend, &secrets).await;

    // error 用例：坏 key（真 key 加后缀）。采的是「这家怎么报鉴权失败」。
    let bad = Backend {
        key: Some(format!("{key}-invalid")),
        ..backend.clone()
    };
    let req = plan(&client, &bad, "rust", 3).expect("plan");
    let (status, headers, body) = fire(req, "firecrawl/error").await;
    if status == 200 {
        println!("[harvest] ⚠ firecrawl/error：坏凭证竟然 200 —— 正文里的 success/error 才是判据");
    }
    freeze(Kind::Firecrawl, "error", status, &headers, &body, &secrets);
}

/// SearXNG：`GET /search?q=&format=json`，免 key，地址来自 `config.json` 的 `websearch.searxng_url`（`settings.yml` 的 `search.formats` 须含 `json`）。
#[tokio::test]
#[ignore = "人工采集：需真实实例（自建 docker 或公共实例）+ 真实网络，不进 CI"]
async fn harvest_searxng() {
    require_key("searxng_url");
    let backend = backend_of(Kind::Searxng, None);
    let client = client();

    harvest_ok_like(&client, &backend, &[]).await;
    harvest_empty(&client, &backend, &[]).await;

    // error 用例：故意不带 `format=json`，采静默失败（`200 + text/html`）—— 非 2xx 在 fetch_capped 就被拦，只有 parse 的 ctype 检查能拦这一形态。
    let req = client
        .get(format!("{}/search", backend.endpoint.trim_end_matches('/')))
        .query(&[("q", "rust error handling")]);
    let (status, headers, body) = fire(req, "searxng/error").await;
    let ctype = ctype_of(&headers);

    let essence = ctype.as_deref().map(|c| {
        c.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    });
    assert_ne!(
        essence.as_deref(),
        Some("application/json"),
        "searxng/error 要采的是「JSON 未开」的形态，但这个实例对不带 format 的请求也回了 JSON\
         （content-type={ctype:?}）—— 换一个没开 json 的实例，或先确认 settings.yml"
    );

    // 自检：这份响应**必须**被自家 parse 拦下（这条就是设计里那个变异靶子）。
    let text = String::from_utf8_lossy(&body).into_owned();
    let err = parse(Kind::Searxng, ctype.as_deref(), &text)
        .expect_err("静默失败（200 + 非 JSON）必须被 parse 拦下");
    assert!(
        err.contains("settings.yml"),
        "拦下的理由必须给出可执行的修复指引：{err}"
    );

    freeze(Kind::Searxng, "error", status, &headers, &body, &[]);
}
