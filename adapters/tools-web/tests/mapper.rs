//! `backends.rs` 的 mapper 三态 + 容错（三家 × ok/empty/error）与 `plan` 的请求构造：fixture 编译期嵌入、`_ok` 用例一律整表相等断言（字段名写错会静默变成 `Ok(0)`，在链上等于「真没结果，停」）。

use reqwest::Method;
use reqwest::header::AUTHORIZATION;
use serde_json::{Map, Value, json};
use ys_tools_web::{Backend, Kind, MAX_LIMIT, MIN_LIMIT, SearchHit, kind_slug, parse, plan};

/// 三家 —— 「每家都要过」的用例直接遍历它（漏掉一家是这类测试最常见的疏忽）。
const ALL_KINDS: [Kind; 3] = [Kind::Deepseek, Kind::Tavily, Kind::Yuanbao];

// ════════════════════ fixture 读取 ════════════════════

/// 一份冻结的响应信封 `{status, headers, body}`；`body` 是字符串（UTF-8 解码后），HTML 与 JSON 一视同仁。
struct Fixture {
    #[allow(dead_code)] // 只在「这份 fixture 是哪种状态」的用例里被读。
    status: u16,
    #[allow(dead_code)] // 信封里的头仍要能解析（fixture 形状不变）。
    ctype: Option<String>,
    body: String,
}

/// 解析一份 fixture 信封。
fn load(raw: &str) -> Fixture {
    let v: Value = serde_json::from_str(raw).expect("fixture 信封必须是合法 JSON");
    Fixture {
        status: u16::try_from(v["status"].as_u64().expect("信封要有 status"))
            .expect("status 应在 u16 范围内"),
        ctype: v["headers"]["content-type"].as_str().map(str::to_owned),
        body: v["body"]
            .as_str()
            .expect("body 是字符串（UTF-8 解码后的字节）")
            .to_string(),
    }
}

/// `(title, url, snippet)` 字面量 → `Vec<SearchHit>`：整表相等断言内容而不止条数。
fn hits_of(rows: &[(&str, &str, &str)]) -> Vec<SearchHit> {
    rows.iter()
        .map(|(title, url, snippet)| SearchHit {
            title: (*title).to_string(),
            url: (*url).to_string(),
            snippet: (*snippet).to_string(),
        })
        .collect()
}

/// 读 fixture → `parse`，期望 `Ok`。
fn parsed(kind: Kind, raw: &str) -> Vec<SearchHit> {
    let f = load(raw);
    parse(kind, &f.body).unwrap_or_else(|e| panic!("[{}] 期望 Ok，实得 Err：{e}", kind_slug(kind)))
}

/// 读 fixture → `parse`，期望 `Err`（**不是** `Ok(0)` —— 见文件头那段语义说明）。
fn parse_err(kind: Kind, raw: &str) -> String {
    let f = load(raw);
    match parse(kind, &f.body) {
        Ok(hits) => panic!(
            "[{}] 期望 Err，实得 Ok({} 条)——「形状不对」被当成了「空结果」",
            kind_slug(kind),
            hits.len()
        ),
        Err(e) => e,
    }
}

/// 直接喂**正文**（`Content-Type: application/json`）—— 合成的容错用例走这条。
fn parse_json_body(kind: Kind, body: &str) -> Result<Vec<SearchHit>, String> {
    parse(kind, body)
}

/// 同 [`parse_json_body`]，期望 `Ok`。
fn parsed_json_body(kind: Kind, body: &str) -> Vec<SearchHit> {
    parse_json_body(kind, body)
        .unwrap_or_else(|e| panic!("[{}] 合成正文期望 Ok，实得 Err：{e}", kind_slug(kind)))
}

/// 同 [`parse_json_body`]，期望 `Err`。
fn parse_json_body_err(kind: Kind, body: &str) -> String {
    match parse_json_body(kind, body) {
        Ok(hits) => panic!(
            "[{}] 合成正文期望 Err，实得 Ok({} 条)",
            kind_slug(kind),
            hits.len()
        ),
        Err(e) => e,
    }
}

// ════════════════════ 合成正文的小工具 ════════════════════

/// 各家 `title` / `url` / `snippet` 的字段名（`harvest` 覆写 fixture 后须同步）。
fn keys(kind: Kind) -> (&'static str, &'static str, &'static str) {
    match kind {
        Kind::Deepseek => ("title", "url", "summary"),
        Kind::Tavily => ("title", "url", "content"),
        Kind::Yuanbao => ("title", "url", "passage"),
    }
}

/// 按 `kind` 的字段名拼一条条目；`None` = 字段整个缺席（与 `Some(Value::Null)` 不同），并塞一个未知字段。
fn item(kind: Kind, title: Option<&str>, url: Option<Value>, snippet: Option<&str>) -> Value {
    let (title_key, url_key, snippet_key) = keys(kind);
    let mut m = Map::new();
    if let Some(t) = title {
        m.insert(title_key.to_string(), json!(t));
    }
    if let Some(u) = url {
        m.insert(url_key.to_string(), u);
    }
    if let Some(s) = snippet {
        m.insert(snippet_key.to_string(), json!(s));
    }
    m.insert("unknownField".to_string(), json!({ "nested": [1, 2, 3] }));
    Value::Object(m)
}

/// 按 `kind` 把条目列表塞进这一家的**信封**里（对应 `take_array` 的候选路径）；元宝的 `Pages` 是 JSON 文本数组。
fn envelope(kind: Kind, items: Value) -> String {
    match kind {
        Kind::Deepseek | Kind::Tavily => json!({ "results": items }).to_string(),
        Kind::Yuanbao => {
            let pages: Vec<String> = items
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({ "Response": { "Pages": pages } }).to_string()
        }
    }
}

// ════════════════════ S6.1 三家 × 三态 ════════════════════

// ---------- DeepSeek ----------

/// `deepseek_ok`：`results[]{title, url, snippet, summary}` —— summary 优先、snippet 兜底、空 url 跳过、未知字段不渗入。
#[test]
fn test_deepseek_ok_maps_each_hit_verbatim() {
    assert_eq!(
        parsed(Kind::Deepseek, include_str!("fixtures/deepseek_ok.json")),
        hits_of(&[
            (
                "Rust 错误处理 - 官方文档",
                "https://doc.rust-lang.org/book/ch09-00-error-handling.html",
                "摘要优先：错误分为可恢复与不可恢复两类。",
            ),
            (
                "anyhow - Rust",
                "https://docs.rs/anyhow/latest/anyhow/",
                "来自 snippet 的兜底片段。",
            ),
        ]),
        "summary 优先、snippet 兜底、空 url 跳过、未知字段不渗入"
    );
}

/// `deepseek_empty`：`results: []` ⇒ **`Ok(0)`**（真空结果 —— 链在**这里停**）。
#[test]
fn test_deepseek_empty_is_ok_zero() {
    assert_eq!(
        parsed(Kind::Deepseek, include_str!("fixtures/deepseek_empty.json")),
        Vec::<SearchHit>::new(),
        "空数组是「真没结果」⇒ Ok(0)（链停），与「形状不对」的 Err（链继续）是两回事"
    );
}

/// `deepseek_error`：官方 OpenAI 兼容错误信封 `{"error":{"message",…}}`；`status` 只在测试里断言（`parse` 看不到状态码）。
#[test]
fn test_deepseek_error_envelope_is_err_not_empty_result() {
    let f = load(include_str!("fixtures/deepseek_error.json"));
    assert_eq!(f.status, 400, "该 fixture 是错误态（parse 看不到状态码）");

    let err = parse(Kind::Deepseek, &f.body).expect_err("error 信封必须报错");
    assert!(err.contains("deepseek"), "要点名是哪一家：{err}");
    assert!(err.contains("count"), "要把 message 带出来：{err}");
}

/// 「形状不对」≠「空结果」：缺 `results` 数组必须 `Err`（链继续试下一家），绝不能是 `Ok(0)`（链停）。
#[test]
fn test_deepseek_missing_results_is_err() {
    let err = parse_json_body_err(Kind::Deepseek, r#"{"foo":1}"#);
    assert!(err.contains("results"), "文案要说清缺的是什么：{err}");
    assert!(err.contains("deepseek"), "要点名是哪一家：{err}");
}

/// `summary` 优先、`snippet` 兜底：单独成条，让回退在失败信息里一眼可见。
#[test]
fn test_deepseek_summary_preferred_and_snippet_falls_back() {
    let body = json!({
        "results": [
            {
                "title": "两者都有",
                "url": "https://both.example/",
                "summary": "来自 summary",
                "snippet": "来自 snippet",
            },
            {
                "title": "summary 为 null",
                "url": "https://null.example/",
                "summary": null,
                "snippet": "回退到 snippet",
            },
        ]
    })
    .to_string();

    assert_eq!(
        parsed_json_body(Kind::Deepseek, &body),
        hits_of(&[
            ("两者都有", "https://both.example/", "来自 summary"),
            ("summary 为 null", "https://null.example/", "回退到 snippet"),
        ])
    );
}

// ---------- Tavily ----------

/// `tavily_ok`：`results[]{title, url, content}`；`answer` / `images` / `raw_content` 忽略。
#[test]
fn test_tavily_ok_maps_each_hit_verbatim() {
    assert_eq!(
        parsed(Kind::Tavily, include_str!("fixtures/tavily_ok.json")),
        hits_of(&[
            (
                "Error Handling - The Rust Programming Language",
                "https://doc.rust-lang.org/book/ch09-00-error-handling.html",
                "Rust groups errors into two major categories: recoverable and unrecoverable errors.",
            ),
            (
                "anyhow - Rust",
                "https://docs.rs/anyhow/latest/anyhow/",
                "Flexible concrete Error type built on std::error::Error.",
            ),
        ]),
        "`content` 是 snippet 的来源（M2b 的同类靶子）"
    );
}

/// `tavily_empty`：`results: []` ⇒ `Ok(0)`。
#[test]
fn test_tavily_empty_is_ok_zero() {
    assert_eq!(
        parsed(Kind::Tavily, include_str!("fixtures/tavily_empty.json")),
        Vec::<SearchHit>::new()
    );
}

/// `tavily_error`：正文里的 `detail` 信封（形状未核，故判据宽松：多认一个错误只是多试一家）。
#[test]
fn test_tavily_error_detail_names_the_reason() {
    let f = load(include_str!("fixtures/tavily_error.json"));
    assert_eq!(f.status, 401, "该 fixture 是错误态（parse 看不到状态码）");

    let err = parse(Kind::Tavily, &f.body).expect_err("detail 信封必须报错");
    assert!(err.contains("tavily"), "要点名是哪一家：{err}");
    assert!(err.contains("Unauthorized"), "要把原因带出来：{err}");
}

/// 「形状不对」≠「空结果」：`200` + 网关式 `error` 字段、整个没有 `results` 时必须 `Err`（链继续）。
#[test]
fn test_tavily_missing_results_is_err_not_empty() {
    let err = parse_err(
        Kind::Tavily,
        include_str!("fixtures/tavily_missing_results.json"),
    );
    assert!(err.contains("results"), "文案要说清缺的是什么：{err}");
}

/// 「缺失 / 是 `null` / 不是数组」三兄弟同一条路径 ⇒ 三家一律 `Err`（链语义是全局的）。
#[test]
fn test_missing_or_non_array_results_is_err_not_empty_for_every_backend() {
    let cases = [
        ("整个缺失", r#"{}"#),
        ("是 null", r#"{"results":null,"data":null,"webPages":null}"#),
        ("不是数组", r#"{"results":{},"data":{},"webPages":{}}"#),
    ];

    for kind in ALL_KINDS {
        for (label, body) in cases {
            let err = parse_json_body_err(kind, body);
            assert!(
                err.contains(kind_slug(kind)),
                "[{}] {label} ⇒ 文案要点名是哪一家：{err}",
                kind_slug(kind)
            );
        }
    }
}

// ---------- 元宝搜索（SearchPro） ----------

/// `yuanbao_ok`：`Response.Pages` 是 JSON 文本数组；`passage` 优先、`content` 兜底；空 url 跳过。
#[test]
fn test_yuanbao_ok_maps_each_hit_verbatim() {
    let raw = include_str!("fixtures/yuanbao_ok.json");
    assert_eq!(
        parsed(Kind::Yuanbao, raw),
        hits_of(&[
            (
                "Rust 错误处理 - 官方文档",
                "https://doc.rust-lang.org/book/ch09-00-error-handling.html",
                "标准摘要优先：错误分为可恢复与不可恢复两类。",
            ),
            (
                "anyhow - Rust",
                "https://docs.rs/anyhow/latest/anyhow/",
                "passage 缺失时回退到 content。",
            ),
        ]),
        "passage 优先、content 兜底、空 url 跳过、Pages 需二次解析"
    );
    assert!(
        parsed(Kind::Yuanbao, raw)
            .iter()
            .all(|h| !h.snippet.contains("动态摘要")),
        "两者都在时不得用 content（反例必须可辨识）"
    );
}

/// 元宝：`passage` 是空串（非 `null`）时同样回退 `content`。
#[test]
fn test_yuanbao_empty_passage_string_falls_back_to_content() {
    let body = json!({
        "Response": {"Pages": [
            "{\"title\":\"T\",\"url\":\"https://ok.example/a\",\"passage\":\"\",\"content\":\"来自 content\"}"
        ]}
    })
    .to_string();

    assert_eq!(
        parsed_json_body(Kind::Yuanbao, &body),
        hits_of(&[("T", "https://ok.example/a", "来自 content")])
    );
}

/// 元宝 `kind_slug` 逐字为 `yuanbao`（`[via x]` / fixture 文件名 / 错误理由共用）。
#[test]
fn test_yuanbao_kind_slug_is_verbatim() {
    assert_eq!(kind_slug(Kind::Yuanbao), "yuanbao");
}

/// `yuanbao_empty`：`Response.Pages: []` ⇒ `Ok(0)`（链停）。
#[test]
fn test_yuanbao_empty_is_ok_zero() {
    assert_eq!(
        parsed(Kind::Yuanbao, include_str!("fixtures/yuanbao_empty.json")),
        Vec::<SearchHit>::new()
    );
}

/// `yuanbao_error`：`Response.Error.{Code,Message}` 信封必须报错（链继续），并带出 Code 与 Message。
#[test]
fn test_yuanbao_error_envelope_is_err_not_empty_result() {
    let f = load(include_str!("fixtures/yuanbao_error.json"));
    assert_eq!(f.status, 401, "该 fixture 是错误态（parse 看不到状态码）");

    let err = parse(Kind::Yuanbao, &f.body).expect_err("Error 信封必须报错");
    assert!(err.contains("yuanbao"), "要点名是哪一家：{err}");
    assert!(
        err.contains("UnauthorizedOperation"),
        "要把 Code 带出来：{err}"
    );
    assert!(err.contains("请检查服务密钥"), "要把 Message 带出来：{err}");
}

/// 元宝：错误信封在顶层 `Error`（无 `Response`）时同样报错，且不 panic。
#[test]
fn test_yuanbao_top_level_error_envelope_is_err() {
    let body = r#"{"Error":{"Code":"RequestLimitExceeded","Message":"too many requests"}}"#;
    let err = parse_json_body_err(Kind::Yuanbao, body);
    assert!(err.contains("yuanbao"), "要点名是哪一家：{err}");
    assert!(err.contains("RequestLimitExceeded"), "Code 要带出：{err}");
    assert!(err.contains("too many requests"), "Message 要带出：{err}");
}

/// 元宝：`Pages` 元素是 JSON 文本；坏元素（非字符串 / 坏 JSON / 非对象 / 无 url）跳过不 panic。
#[test]
fn test_yuanbao_malformed_pages_entries_are_skipped_never_panic() {
    let body = json!({
        "Response": {"Pages": [
            42,
            "not json at all",
            "[]",
            {"title": "对象而非字符串"},
            "{\"title\":\"无 url\"}",
            "{\"title\":\"合法\",\"url\":\"https://ok.example/a\",\"passage\":\"摘要\"}"
        ]}
    })
    .to_string();

    assert_eq!(
        parsed_json_body(Kind::Yuanbao, &body),
        hits_of(&[("合法", "https://ok.example/a", "摘要")])
    );
}

/// 元宝：缺 `Pages` / `Pages` 是 `null` / 不是数组 / 缺 `Response` ⇒ `Err`（链继续），绝不能是 `Ok(0)`；`Msg` 带提示，空白 `Msg` 落回缺 `Pages` 文案。
#[test]
fn test_yuanbao_missing_or_non_array_pages_is_err() {
    for (label, body) in [
        ("整个缺失", r#"{"Response":{}}"#),
        ("是 null", r#"{"Response":{"Pages":null}}"#),
        ("不是数组", r#"{"Response":{"Pages":{}}}"#),
        ("缺 Response", r#"{}"#),
        ("Msg 全空白", r#"{"Response":{"Msg":"   "}}"#),
    ] {
        let err = parse_json_body_err(Kind::Yuanbao, body);
        assert!(err.contains("yuanbao"), "{label} ⇒ 要点名是哪一家：{err}");
        assert!(
            err.contains("Pages"),
            "{label} ⇒ 文案要说清缺的是 Pages：{err}"
        );
    }

    let err = parse_json_body_err(Kind::Yuanbao, r#"{"Response":{"Msg":"hit black query"}}"#);
    assert!(err.contains("hit black query"), "Msg 要带出来：{err}");
}

// ════════════════════ S6.1b 容错：不 panic、跳过而非炸 ════════════════════

/// 列表里混进垃圾 ⇒ 跳过该条不 panic；只有 `url` 是 `null` 与类型不对那类该留（`title`/`snippet` 缺则落空串）。
#[test]
fn test_malformed_entries_are_skipped_never_panic() {
    for kind in ALL_KINDS {
        // 每家都跑**同一套形态**，只把键名换成自己家的（`item` 按 kind 拼）。
        let per_kind = json!([
            null,
            "a bare string",
            42,
            ["nested", "array"],
            { "unrelated": true },
            item(kind, Some("缺 url"), None, Some("s")),
            item(kind, Some("空 url"), Some(json!("   ")), Some("s")),
            item(kind, Some("null url"), Some(Value::Null), Some("s")),
            item(kind, Some("数字 url"), Some(json!(123)), Some("s")),
            item(
                kind,
                None,
                Some(json!("https://ok.example/kept")),
                Some("kept snippet"),
            ),
            item(kind, None, Some(json!("https://ok.example/bare")), None),
        ]);

        assert_eq!(
            parsed_json_body(kind, &envelope(kind, per_kind)),
            hits_of(&[
                ("", "https://ok.example/kept", "kept snippet"),
                ("", "https://ok.example/bare", ""),
            ]),
            "[{}] 只有带非空 url 的两条留下；`title`/`snippet` 缺席 → 空串（不是跳过）",
            kind_slug(kind)
        );
    }
}

/// 未知字段一律忽略（顶层与条目级），也不渗进只有三个字段的 `SearchHit`。
#[test]
fn test_unknown_fields_are_ignored_at_every_level() {
    let body = json!({
        "results": [item(
            Kind::Tavily,
            Some("T"),
            Some(json!("https://ok.example/")),
            Some("S"),
        )],
        "answer": "一段我们不映射的 AI 摘要",
        "images": [],
        "response_time": 0.42,
        "brand_new_field": { "deeply": { "nested": true } },
    })
    .to_string();

    assert_eq!(
        parsed_json_body(Kind::Tavily, &body),
        hits_of(&[("T", "https://ok.example/", "S")])
    );
}

/// 顶层**不是对象**（`null` / 数组 / 字符串 / 数字）⇒ `Err`（链继续），且不 panic。
#[test]
fn test_non_object_top_level_is_err_not_empty() {
    for kind in ALL_KINDS {
        for body in ["null", "[]", "\"a string\"", "42", "true"] {
            let err = parse_json_body_err(kind, body);
            assert!(
                err.contains(kind_slug(kind)),
                "[{}] 顶层 {body} ⇒ 文案要点名是哪一家：{err}",
                kind_slug(kind)
            );
        }
    }
}

// ════════════════════ S6.2 `plan` 的请求构造（纯函数，不碰网络） ════════════════════

/// 手工构造一个后端（`Table` 的解析结果就是这个形状）。
fn backend(kind: Kind, endpoint: &str, key: Option<&str>) -> Backend {
    Backend {
        kind,
        endpoint: endpoint.to_string(),
        key: key.map(str::to_owned),
        cap: None,
    }
}

/// `plan` → `build`（`RequestBuilder` 不 send、不碰网络）。
fn built(b: &Backend, query: &str, limit: usize) -> reqwest::Request {
    plan(&reqwest::Client::new(), b, query, limit)
        .unwrap_or_else(|e| panic!("[{}] plan 应成功，实得 Err：{e}", kind_slug(b.kind)))
        .build()
        .expect("build 应成功")
}

/// POST 请求的 JSON 体。
fn query_body(req: &reqwest::Request) -> Value {
    let bytes = req
        .body()
        .and_then(reqwest::Body::as_bytes)
        .expect("POST 请求应有可读的 JSON 体");
    serde_json::from_slice(bytes).expect("请求体应是 JSON")
}

/// DeepSeek：POST `/v1/tools/search`、`Bearer`、体 `{query, count, need_content:false}`，`limit` 同样 clamp。
#[test]
fn test_plan_deepseek_method_path_auth_and_body() {
    let b = backend(Kind::Deepseek, "https://api.deepseek.com", Some("dk-test"));
    let req = built(&b, "rust error handling", 3);

    assert_eq!(req.method(), Method::POST);
    assert_eq!(
        req.url().as_str(),
        "https://api.deepseek.com/v1/tools/search"
    );
    assert_eq!(
        req.headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer dk-test")
    );
    assert_eq!(
        query_body(&req),
        json!({
            "query": "rust error handling",
            "count": 3,
            "need_content": false,
        }),
        "正文交给 webfetch，搜索不请求网页正文"
    );

    for (asked, want) in [(0usize, MIN_LIMIT), (MAX_LIMIT + 80, MAX_LIMIT)] {
        assert_eq!(
            query_body(&built(&b, "q", asked))["count"],
            json!(want),
            "[deepseek] 要 {asked} 条 → 应 clamp 成 {want}"
        );
    }
}

/// Tavily：POST `/search`、`Bearer` 鉴权、体是 `{query, max_results, search_depth}`。
#[test]
fn test_plan_tavily_method_path_auth_and_body() {
    let req = built(
        &backend(Kind::Tavily, "https://api.tavily.com", Some("tvly-test")),
        "rust error handling",
        3,
    );

    assert_eq!(req.method(), Method::POST);
    assert_eq!(req.url().as_str(), "https://api.tavily.com/search");
    assert_eq!(
        req.headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer tvly-test")
    );
    assert_eq!(
        query_body(&req),
        json!({
            "query": "rust error handling",
            "max_results": 3,
            "search_depth": "basic",
        })
    );
}

/// 元宝搜索：POST `/SearchPro`、Bearer、体 `{Query, Cnt, NeedContent:false}`；`Cnt` 取最小合法档（10/20/30/40/50）。
#[test]
fn test_plan_yuanbao_method_path_auth_and_body() {
    let b = backend(
        Kind::Yuanbao,
        "https://api.wsa.cloud.tencent.com",
        Some("sk-test"),
    );
    let req = built(&b, "rust error handling", 3);

    assert_eq!(req.method(), Method::POST);
    assert_eq!(
        req.url().as_str(),
        "https://api.wsa.cloud.tencent.com/SearchPro"
    );
    assert_eq!(
        req.headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer sk-test")
    );
    assert_eq!(
        query_body(&req),
        json!({
            "Query": "rust error handling",
            "Cnt": 10,
            "NeedContent": false,
        }),
        "正文交给 webfetch，搜索不请求全文；limit=3 取最小合法档 10"
    );

    // Cnt 只接受 10/20/30/40/50：limit 先 clamp 到 MIN..=MAX（1..=20），再向上取合法档。
    for (asked, want) in [(1usize, 10), (10, 10), (11, 20), (20, 20), (99, 20)] {
        assert_eq!(
            query_body(&built(&b, "q", asked))["Cnt"],
            json!(want),
            "[yuanbao] 要 {asked} 条 → Cnt 应为 {want}"
        );
    }
}

/// `limit` 的字段名（三家的键名不同，取值规则必须**同一套**）。
fn limit_field(kind: Kind) -> &'static str {
    match kind {
        Kind::Deepseek => "count",
        Kind::Tavily => "max_results",
        Kind::Yuanbao => "Cnt",
    }
}

/// `limit` 一律 clamp 到 `MIN_LIMIT..=MAX_LIMIT`：`0` 或越界会被对端判成 400；元宝另外把 clamp 后的值向上取合法档。
#[test]
fn test_plan_clamps_limit_into_contract_bounds() {
    for (kind, endpoint) in [
        (Kind::Deepseek, "https://api.deepseek.com"),
        (Kind::Tavily, "https://api.tavily.com"),
        (Kind::Yuanbao, "https://api.wsa.cloud.tencent.com"),
    ] {
        let b = backend(kind, endpoint, Some("k"));
        let field = limit_field(kind);

        for (asked, want) in [
            (0usize, MIN_LIMIT),
            (1, 1),
            (7, 7),
            (MAX_LIMIT, MAX_LIMIT),
            (MAX_LIMIT + 80, MAX_LIMIT),
        ] {
            let body = query_body(&built(&b, "q", asked));
            // 元宝的 Cnt 不是 limit 原文，而是最小合法档（对方枚举限制）。
            let expected = match kind {
                Kind::Yuanbao => [10usize, 20, 30, 40, 50]
                    .into_iter()
                    .find(|&c| c >= want)
                    .unwrap(),
                _ => want,
            };
            assert_eq!(
                body[field],
                json!(expected),
                "[{}] 要 {asked} 条 → 应 clamp 成 {expected}",
                kind_slug(kind)
            );
        }
    }
}

/// 需要 key 的三家：手工构造的无 key 后端须在构造期报错并点名配置键（静默请求只会换回 401）。
#[test]
fn test_plan_without_key_is_err_naming_the_config_field() {
    for (kind, endpoint, field) in [
        (Kind::Deepseek, "https://api.deepseek.com", "deepseek_key"),
        (Kind::Tavily, "https://api.tavily.com", "tavily_key"),
        (
            Kind::Yuanbao,
            "https://api.wsa.cloud.tencent.com",
            "yuanbao_key",
        ),
    ] {
        let err = plan(
            &reqwest::Client::new(),
            &backend(kind, endpoint, None),
            "q",
            3,
        )
        .expect_err("无 key 必须构造期报错");

        assert!(
            err.contains(kind_slug(kind)),
            "[{}] 要点名是哪一家：{err}",
            kind_slug(kind)
        );
        assert!(
            err.contains(field),
            "[{}] 要点名改哪个配置键：{err}",
            kind_slug(kind)
        );
    }
}

/// 端点已带要追加的路径时不重复追加（`…/search/search` 只会 404），子路径前缀原样保留。
#[test]
fn test_plan_keeps_endpoint_path_shape() {
    let cases = [
        (
            Kind::Deepseek,
            "https://api.deepseek.com",
            "https://api.deepseek.com/v1/tools/search",
        ),
        (
            Kind::Tavily,
            "https://api.tavily.com/",
            "https://api.tavily.com/search",
        ),
        (
            Kind::Yuanbao,
            "https://api.wsa.cloud.tencent.com",
            "https://api.wsa.cloud.tencent.com/SearchPro",
        ),
    ];

    for (kind, endpoint, want) in cases {
        let b = backend(kind, endpoint, Some("k"));
        assert_eq!(
            built(&b, "q", 3).url().as_str().split('?').next().unwrap(),
            want,
            "[{}] endpoint={endpoint}",
            kind_slug(kind)
        );
    }
}
