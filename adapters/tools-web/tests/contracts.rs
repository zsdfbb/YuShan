//! 发布契约测试套：钉的是对外承诺（env 变量名、工具名、`description` 关键语义、本 crate 不 print），破坏任一条即破坏兼容。

use ys_tool::Tool;
use ys_tools_web::{
    ENV_BOCHA_KEY, ENV_DEEPSEEK_KEY, ENV_DEEPSEEK_KEY_ALIAS, ENV_FETCHED_DIR, ENV_FIRECRAWL_KEY,
    ENV_SEARXNG_URL, ENV_TAVILY_KEY, ENV_TAVILY_KEY_ALIAS, FetchedDir, Kind, WebConfig,
    WebFetchTool, WebSearchTool, resolve_backends,
};

/// 确定性配置：无 HTTP 栈、无后端、不落盘，且不读本机 env（否则断言会随机器漂移）。
fn offline_cfg() -> WebConfig {
    WebConfig::offline(FetchedDir::None)
}

/// 契约：env 变量名发布即契约 —— 改名会让用户既有配置静默失效，只有这条快照能当场发红。
#[test]
fn env_var_names_are_a_frozen_release_contract() {
    assert_eq!(
        ENV_SEARXNG_URL, "YUSHAN_SEARCH_SEARXNG_URL",
        "SearXNG 实例地址的 env 名是发布契约，改名 = 破坏兼容"
    );
    assert_eq!(
        ENV_TAVILY_KEY, "YUSHAN_SEARCH_TAVILY_KEY",
        "Tavily key 的 env 名是发布契约，改名 = 破坏兼容"
    );
    assert_eq!(
        ENV_TAVILY_KEY_ALIAS, "TAVILY_API_KEY",
        "Tavily 通用别名同样是发布契约：改名 = 已按通用名配好的用户静默失效"
    );
    assert_eq!(
        ENV_BOCHA_KEY, "YUSHAN_SEARCH_BOCHA_KEY",
        "Bocha key 的 env 名是发布契约，改名 = 破坏兼容"
    );
    assert_eq!(
        ENV_FIRECRAWL_KEY, "YUSHAN_SEARCH_FIRECRAWL_KEY",
        "Firecrawl key 的 env 名是发布契约，改名 = 破坏兼容"
    );
    assert_eq!(
        ENV_DEEPSEEK_KEY, "YUSHAN_SEARCH_DEEPSEEK_KEY",
        "DeepSeek key 的 env 名是发布契约，改名 = 破坏兼容"
    );
    assert_eq!(
        ENV_DEEPSEEK_KEY_ALIAS, "DEEPSEEK_API_KEY",
        "DeepSeek 通用别名同样是发布契约：改名 = 已按通用名配好的用户静默失效"
    );
    assert_eq!(
        ENV_FETCHED_DIR, "YUSHAN_FETCHED_DIR",
        "落盘目录覆盖的 env 名是发布契约，改名 = 破坏兼容（且测试隔离会静默失效）"
    );
}

/// 契约：Tavily 的通用名是回退不是替代 —— 只配 `TAVILY_API_KEY` 也能进链，两个都配时项目命名空间优先，都不配仍被剔除。
#[test]
fn tavily_generic_env_is_a_fallback_and_project_name_wins() {
    let chain = |env: &[(&str, &str)]| {
        let map: std::collections::HashMap<&str, &str> = env.iter().copied().collect();
        resolve_backends(|k| map.get(k).map(|v| v.to_string()))
    };

    let only_generic = chain(&[(ENV_TAVILY_KEY_ALIAS, "tvly-generic")]);
    assert_eq!(only_generic.len(), 1, "{only_generic:?}");
    assert_eq!(only_generic[0].kind, Kind::Tavily);
    assert_eq!(only_generic[0].key.as_deref(), Some("tvly-generic"));

    let both = chain(&[
        (ENV_TAVILY_KEY, "tvly-project"),
        (ENV_TAVILY_KEY_ALIAS, "tvly-generic"),
    ]);
    assert_eq!(both.len(), 1, "{both:?}");
    assert_eq!(
        both[0].key.as_deref(),
        Some("tvly-project"),
        "项目命名空间必须压过通用名"
    );

    assert!(
        chain(&[]).is_empty(),
        "两个名字都没配 ⇒ Tavily 按无 key 剔除（别名不得变成「无 key 也进链」）"
    );
}

/// 契约：DeepSeek 的通用名是回退不是替代 —— 规则与 Tavily 同款。
#[test]
fn deepseek_generic_env_is_a_fallback_and_project_name_wins() {
    let chain = |env: &[(&str, &str)]| {
        let map: std::collections::HashMap<&str, &str> = env.iter().copied().collect();
        resolve_backends(|k| map.get(k).map(|v| v.to_string()))
    };

    let only_generic = chain(&[(ENV_DEEPSEEK_KEY_ALIAS, "dk-generic")]);
    assert_eq!(only_generic.len(), 1, "{only_generic:?}");
    assert_eq!(only_generic[0].kind, Kind::Deepseek);
    assert_eq!(only_generic[0].key.as_deref(), Some("dk-generic"));

    let both = chain(&[
        (ENV_DEEPSEEK_KEY, "dk-project"),
        (ENV_DEEPSEEK_KEY_ALIAS, "dk-generic"),
    ]);
    assert_eq!(both.len(), 1, "{both:?}");
    assert_eq!(
        both[0].key.as_deref(),
        Some("dk-project"),
        "项目命名空间必须压过通用名"
    );

    assert!(
        chain(&[]).is_empty(),
        "两个名字都没配 ⇒ DeepSeek 按无 key 剔除（别名不得变成「无 key 也进链」）"
    );
}

/// 契约：链序逐字 DeepSeek → Tavily → Bocha → Firecrawl → SearXNG，完全由 `TABLE` 决定。
#[test]
fn chain_order_puts_deepseek_first() {
    let env = [
        (ENV_SEARXNG_URL, "https://searx.example/"),
        (ENV_DEEPSEEK_KEY, "dk-test"),
        (ENV_TAVILY_KEY, "tvly-test"),
        (ENV_BOCHA_KEY, "sk-test"),
        (ENV_FIRECRAWL_KEY, "fc-test"),
    ];
    let map: std::collections::HashMap<&str, &str> = env.iter().copied().collect();

    let kinds: Vec<Kind> = resolve_backends(|k| map.get(k).map(|v| v.to_string()))
        .into_iter()
        .map(|b| b.kind)
        .collect();

    assert_eq!(
        kinds,
        [
            Kind::Deepseek,
            Kind::Tavily,
            Kind::Bocha,
            Kind::Firecrawl,
            Kind::Searxng,
        ]
    );
}

/// 契约：两个工具名逐字 `websearch` / `webfetch`；改名会让 app 侧 `prompt_for` 返回 `None` 而编译与既有测试全绿。
#[test]
fn web_tool_names_are_the_release_contract() {
    let search = WebSearchTool::new(offline_cfg());
    let fetch = WebFetchTool::new(offline_cfg());

    assert_eq!(
        search.spec().name,
        "websearch",
        "工具名逐字契约；`tool_prompts::prompt_for` 靠它命中专属文案"
    );
    assert_eq!(
        fetch.spec().name,
        "webfetch",
        "工具名逐字契约；`tool_prompts::prompt_for` 靠它命中专属文案"
    );
}

/// 契约：`description` 直接进 `ModelRequest.tools`，故只锁关键短语（文案微调不该红，语义漂移必须红）。
#[test]
fn descriptions_pin_chain_and_save_semantics() {
    let search_desc = WebSearchTool::new(offline_cfg()).spec().description;
    let fetch_desc = WebFetchTool::new(offline_cfg()).spec().description;

    // websearch：链是确定的（固定顺序）—— 模型若读到「随机/竞速」就可能反复重试碰运气。
    assert!(
        search_desc.contains("fixed order"),
        "websearch 的 description 须说明后端按**固定顺序**尝试（链确定即契约）：{search_desc}"
    );

    // webfetch：落盘 + 返回指针 —— 这两条短语是「正文不随响应返回」的唯一线索，缺了模型会漏读被截断部分。
    assert!(
        fetch_desc.contains("saved"),
        "webfetch 的 description 须说明内容被**保存**到文件：{fetch_desc}"
    );
    assert!(
        fetch_desc.contains("path"),
        "webfetch 的 description 须给出**路径**（指针）以便续读：{fetch_desc}"
    );

    // webfetch：可选 `prompt`（摘要）是多付一次模型调用的唯一出口 —— description 是模型判断要不要花的全部依据。
    assert!(
        fetch_desc.contains("prompt"),
        "webfetch 的 description 须说明**可选 prompt**（否则模型不知道有摘要能力）：{fetch_desc}"
    );
    assert!(
        fetch_desc.contains("summary"),
        "webfetch 的 description 须说明 prompt 会给出 **summary**（而不是别的效果）：{fetch_desc}"
    );
}

/// 契约：`prompt` 必须在 schema 的 `properties` 里、绝不在 `required` 里（漏则能力静默消失，进了 required 则每次抓取都多烧一轮）。
#[test]
fn webfetch_schema_exposes_an_optional_prompt() {
    let spec = WebFetchTool::new(offline_cfg()).spec();
    let params = &spec.parameters;

    let props = params["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("`properties` 必须是对象：{params}"));
    assert!(props.contains_key("url"), "{params}");
    assert!(
        props.contains_key("prompt"),
        "schema 必须**暴露**可选 prompt（否则模型传不出来）：{params}"
    );
    assert_eq!(
        props["prompt"]["type"], "string",
        "prompt 是字符串（摘要是自然语言的提问）：{params}"
    );

    let required = params["required"]
        .as_array()
        .unwrap_or_else(|| panic!("`required` 必须是数组：{params}"));
    assert_eq!(
        required.len(),
        1,
        "`prompt` 是**可选**的，不得进 required（否则每次抓取都要多花一轮模型调用）：{required:?}"
    );
    assert_eq!(required[0], "url", "{required:?}");
}

/// 契约：本 crate 的 8 个源文件都不得出现打印宏（输出三分的前提）；`include_str!` 扫的是随包编译的真源码。
#[test]
fn source_files_contain_no_print_macros() {
    let sources: [(&str, &str); 8] = [
        ("lib.rs", include_str!("../src/lib.rs")),
        ("net.rs", include_str!("../src/net.rs")),
        ("guard.rs", include_str!("../src/guard.rs")),
        ("convert.rs", include_str!("../src/convert.rs")),
        ("store.rs", include_str!("../src/store.rs")),
        ("backends.rs", include_str!("../src/backends.rs")),
        ("search.rs", include_str!("../src/search.rs")),
        ("fetch.rs", include_str!("../src/fetch.rs")),
    ];
    let needles = [
        concat!("print", "ln!"),
        concat!("eprint", "ln!"),
        concat!("dbg", "!"),
    ];

    for (file, src) in sources {
        for needle in needles {
            assert!(
                !src.contains(needle),
                "{file} 不得出现 {needle}：本 crate 只产出文案，打印归 app 层（输出三分）"
            );
        }
    }
}
