//! 发布契约测试套：钉的是对外承诺（`[websearch]` 键名、工具名、`description` 关键语义、本 crate 不 print），破坏任一条即破坏兼容。

use ys_tool::Tool;
use ys_tools_web::{
    FetchedDir, Kind, WebConfig, WebFetchTool, WebSearchConfig, WebSearchTool, resolve_backends,
};

/// 确定性配置：无 HTTP 栈、无后端、不落盘，且不读本机 env（否则断言会随机器漂移）。
fn offline_cfg() -> WebConfig {
    WebConfig::offline(FetchedDir::None)
}

/// 契约：`config.toml` 的 `[websearch]` 段键名发布即契约 —— 改名会让用户既有配置静默失效，只有这条快照能当场发红。
#[test]
fn websearch_config_keys_are_a_frozen_release_contract() {
    let cfg = WebSearchConfig {
        deepseek_key: Some("d".into()),
        tavily_key: Some("t".into()),
        yuanbao_key: Some("y".into()),
        ..Default::default()
    };

    assert_eq!(
        cfg.key_for("deepseek_key"),
        Some("d"),
        "DeepSeek key 的键名是发布契约"
    );
    assert_eq!(
        cfg.key_for("tavily_key"),
        Some("t"),
        "Tavily key 的键名是发布契约"
    );
    assert_eq!(
        cfg.key_for("yuanbao_key"),
        Some("y"),
        "元宝搜索 key 的键名是发布契约"
    );
    assert_eq!(cfg.key_for("searxng_url"), None, "已移除的后端不得取值");
    assert_eq!(cfg.key_for("bocha_key"), None, "已移除的后端不得取值");
    assert_eq!(cfg.key_for("firecrawl_key"), None, "已移除的后端不得取值");
    assert_eq!(cfg.key_for("unknown"), None, "未知键名不得取值");

    // 月度额度三键也是发布契约：改名会让用户已在 config.toml 里配的上限静默失效。
    let limits = WebSearchConfig {
        tavily_monthly_limit: Some(1000),
        deepseek_monthly_limit: Some(0),
        yuanbao_monthly_limit: Some(2000),
        ..Default::default()
    };
    assert_eq!(limits.limit_for("tavily_monthly_limit"), Some(1000));
    assert_eq!(limits.limit_for("deepseek_monthly_limit"), Some(0));
    assert_eq!(limits.limit_for("yuanbao_monthly_limit"), Some(2000));
    assert_eq!(limits.limit_for("tavily_key"), None, "额度键表外的键不得取值");
    assert_eq!(limits.limit_for("unknown"), None);

    let fields: Vec<&str> = WebSearchConfig::limit_specs()
        .iter()
        .map(|s| s.field)
        .collect();
    assert_eq!(
        fields,
        vec![
            "tavily_monthly_limit",
            "deepseek_monthly_limit",
            "yuanbao_monthly_limit"
        ],
        "额度键表顺序即链序（发布契约）"
    );
}

/// 契约：空串 / 纯空白算未配 —— 否则空字符串会「撑起」一个无 key 的后端进链。
#[test]
fn blank_config_values_count_as_unset() {
    let cfg = WebSearchConfig {
        deepseek_key: Some("   ".into()),
        tavily_key: Some(" tvly-ok ".into()),
        yuanbao_key: Some("  ".into()),
        ..Default::default()
    };

    assert_eq!(cfg.key_for("deepseek_key"), None);
    assert_eq!(cfg.key_for("tavily_key"), Some("tvly-ok"), "值要 trim");
    assert_eq!(cfg.key_for("yuanbao_key"), None);

    let kinds: Vec<Kind> = resolve_backends(&cfg).into_iter().map(|b| b.kind).collect();
    assert_eq!(kinds, [Kind::Tavily], "只有非空的那一家进链：{kinds:?}");
}

/// 契约：零配置（`websearch` 段全空）⇒ 链为空，不猜任何后端。
#[test]
fn empty_config_yields_empty_chain() {
    assert!(
        resolve_backends(&WebSearchConfig::default()).is_empty(),
        "零配置 ⇒ 链为空（别名不得变成「无 key 也进链」）"
    );
}

/// 契约：链序逐字 Tavily → DeepSeek → Yuanbao，完全由 `TABLE` 决定。
#[test]
fn chain_order_puts_tavily_first() {
    let cfg = WebSearchConfig {
        deepseek_key: Some("dk-test".into()),
        tavily_key: Some("tvly-test".into()),
        yuanbao_key: Some("sk-test".into()),
        ..Default::default()
    };

    let kinds: Vec<Kind> = resolve_backends(&cfg).into_iter().map(|b| b.kind).collect();

    assert_eq!(kinds, [Kind::Tavily, Kind::Deepseek, Kind::Yuanbao]);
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
    let sources: [(&str, &str); 9] = [
        ("lib.rs", include_str!("../src/lib.rs")),
        ("net.rs", include_str!("../src/net.rs")),
        ("guard.rs", include_str!("../src/guard.rs")),
        ("convert.rs", include_str!("../src/convert.rs")),
        ("store.rs", include_str!("../src/store.rs")),
        ("backends.rs", include_str!("../src/backends.rs")),
        ("search.rs", include_str!("../src/search.rs")),
        ("fetch.rs", include_str!("../src/fetch.rs")),
        ("quota.rs", include_str!("../src/quota.rs")),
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
