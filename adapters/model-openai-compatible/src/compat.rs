use ys_core::ImageDetail;

/// `reasoning_effort` 的 wire 方言。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EffortDialect {
    /// 原样透传配置值；是否发送只由 `supports_reasoning_effort` 决定。
    #[default]
    Verbatim,
    /// GLM：按模型代际折叠到该代际真正接受的档位集合；`off` 永不原样发出。
    Glm,
    /// MiMo（小米）：只能发实测合法集 `none|low|medium|high|max`，`minimal` / `xhigh` / `off` 直接 400，故本地必须先映射。
    Mimo,
    /// Strata 本地服务：七档全接受（`off` 由服务端折叠成 `enable_thinking=false`），且**只有它**由 `reasoning_effort: off` 真正关掉思考。
    Strata,
}

#[derive(Debug, Clone)]
pub struct ProviderCompat {
    /// DeepSeek: reasoning_content 字段
    pub has_reasoning_content: bool,
    /// MiniMax: tool_calls 可能作为 text 返回
    pub tool_calls_as_text: bool,
    /// 是否在流式请求里发送 `stream_options.include_usage`：默认开启，严格网关返回 400 时 `complete` 会剥掉该字段一次性重试，仅当已知 provider 一定拒绝时才关闭。
    pub supports_stream_usage: bool,
    /// 是否接受顶层 `reasoning_effort`：默认关闭，未知兼容端点不应收到可能被严格校验的扩展字段。
    pub supports_reasoning_effort: bool,
    /// `reasoning_effort` 的取值方言：见 [`EffortDialect`]。
    pub effort_dialect: EffortDialect,
    /// 是否接受顶层 `thinking: {"type": "enabled"|"disabled"}` 开关：默认关闭，只有 DeepSeek 方言实测确认接受（GLM 明确「始终思考，不支持关闭」）。
    pub supports_thinking_control: bool,
    /// 第一层门控：`/chat/completions` 是否接受图像内容块（第二层是模型级 [`ProviderCompat::supports_image`]）；默认 `false`，因为多模态请求体在不认它的端点上会 400 而非被忽略。
    pub supports_image_input: bool,
}

/// 手写而非 derive：`supports_stream_usage` 的默认必须是 true，否则任何 `{ ..Default::default() }` 构造都会静默丢掉 token 统计。
impl Default for ProviderCompat {
    fn default() -> Self {
        Self {
            has_reasoning_content: false,
            tool_calls_as_text: false,
            supports_stream_usage: true,
            supports_reasoning_effort: false,
            effort_dialect: EffortDialect::Verbatim,
            supports_thinking_control: false,
            supports_image_input: false,
        }
    }
}

impl ProviderCompat {
    pub fn deepseek() -> Self {
        Self {
            has_reasoning_content: true,
            // DeepSeek 兼容 OpenAI 的 stream_options.include_usage，流式末包带 usage。
            supports_stream_usage: true,
            // `thinking` 是开关、`reasoning_effort` 是强度，两者独立（口径见 api-docs 的 thinking_mode 指南）。
            supports_thinking_control: true,
            // 能力位只表示端点认 `image_url` 字段，模型是否可读图由 [`ProviderCompat::supports_image`] 判。
            supports_image_input: true,
            ..Default::default()
        }
    }

    pub fn minimax() -> Self {
        Self {
            tool_calls_as_text: true,
            // MiniMax 兼容层对未知顶层字段是否放行未经验证：宁可 token 统计为 0，也不冒 400 的风险。
            supports_stream_usage: false,
            ..Default::default()
        }
    }

    /// OpenCode Go 网关（`https://opencode.ai/zen/go/v1`）：推理型模型按 DeepSeek 方言回 `reasoning_content`，接受 `reasoning_effort` 与 `thinking`；图像位只覆盖 `deepseek-*flash`，同网关 `glm-*` 返 400 靠第二层 [`ProviderCompat::supports_image`] 挡下，不得外扩到别的方言。
    pub fn opencode_go() -> Self {
        Self {
            has_reasoning_content: true,
            supports_reasoning_effort: true,
            supports_thinking_control: true,
            supports_image_input: true,
            ..Default::default()
        }
    }

    /// OpenCode Zen 网关（`https://opencode.ai/zen/v1`）：`reasoning_content` + `reasoning_effort` 同 `opencode_go`，但**不要求会话头**；未在 zen 上跑成成功响应（402/429）⇒ 不声明思考开关与图像能力。
    pub fn zen() -> Self {
        Self {
            has_reasoning_content: true,
            supports_reasoning_effort: true,
            ..Default::default()
        }
    }

    /// 智谱 GLM（bigmodel）：思考增量走 `reasoning_content`，接受顶层 `reasoning_effort` 但可用档位随代际收缩（`glm-5.3` 只认 `low`/`high`/`max`，`glm-5.2` 及更早认全集）。
    pub fn glm() -> Self {
        Self {
            has_reasoning_content: true,
            supports_reasoning_effort: true,
            effort_dialect: EffortDialect::Glm,
            ..Default::default()
        }
    }

    /// 小米 MiMo（`api.xiaomimimo.com`）：思考增量走 `reasoning_content`，`tool_calls` 在 `tool_calls` 字段里（不是 text），接受顶层 `reasoning_effort` 但档位是该端点自己的子集。
    pub fn mimo() -> Self {
        Self {
            has_reasoning_content: true,
            supports_reasoning_effort: true,
            effort_dialect: EffortDialect::Mimo,
            ..Default::default()
        }
    }

    /// Strata 本地服务（`127.0.0.1:8080`，同时提供 OpenAI 与 Anthropic 两个兼容面）：思考增量走 `delta.reasoning_content`，工具调用走标准 `tool_calls`，`/v1/models` 报 `context_window`。
    pub fn strata() -> Self {
        Self {
            has_reasoning_content: true,
            supports_stream_usage: true,
            supports_reasoning_effort: true,
            // `off` 原样发出：该服务把它折叠成 `enable_thinking: false`（见 qwen4 方言的 `effort_kwargs`），故不需要 `thinking` 开关那一路。
            effort_dialect: EffortDialect::Strata,
            // 本次实测的端点虽然接受 `image_url` 内容块，但模型没看到图 ⇒ 不声明图像能力（声明了会静默丢内容）。
            ..Default::default()
        }
    }

    /// 标准 / 未知端点：默认开启流式 usage 以拿到 token 统计，严格端点返回 400 时由 `complete` 剥掉该字段一次性重试。
    pub fn standard() -> Self {
        Self {
            supports_stream_usage: true,
            ..Default::default()
        }
    }

    /// 该模型是否接受 `reasoning_effort`：GLM 方言的判据是能否把 id 识别为 GLM 模型（早期代际同样接受，只是档位集合不同），识别不出即 fail-closed。
    pub fn supports_effort(&self, model: &str) -> bool {
        if !self.supports_reasoning_effort {
            return false;
        }
        match self.effort_dialect {
            // 原样透传的方言没有模型级信息，信任能力位。
            EffortDialect::Verbatim => true,
            EffortDialect::Glm => glm_generation(model).is_some(),
            EffortDialect::Mimo => is_mimo_chat_model(model),
            // 本地服务的方言词表随加载的模型家族而变（qwen4 认 `xhigh|high|low|off`），而一轮一个家族且都能折叠，故不按 id 门控。
            EffortDialect::Strata => true,
        }
    }

    /// 这次请求实际要发的 `reasoning_effort`（`None` = 整个字段不序列化）：先过模型级门控，再按方言折叠；`off` 永不原样发出，它不是任何方言的合法 wire 值。
    pub fn effort_for(&self, model: &str, configured: Option<&str>) -> Option<String> {
        let configured = configured?;
        // 门控只在这里判定一次：`supports_effort` 是唯一的模型级判断来源。
        if !self.supports_effort(model) {
            return None;
        }
        match self.effort_dialect {
            EffortDialect::Verbatim => Some(configured.to_string()),
            EffortDialect::Glm => {
                let generation = glm_generation(model)?;
                // 白名单之外的取值来自上游配置错误，不猜映射，直接不发。
                match generation {
                    g if g >= (5, 3) => match configured {
                        "off" | "minimal" | "low" => Some("low".into()),
                        "medium" | "high" => Some("high".into()),
                        "xhigh" | "max" => Some("max".into()),
                        _ => None,
                    },
                    (5, 2) => match configured {
                        "off" | "minimal" => Some("minimal".into()),
                        "low" | "medium" | "high" => Some("high".into()),
                        "xhigh" | "max" => Some("max".into()),
                        _ => None,
                    },
                    // 5.2 之前的代际接受全集，唯一例外是非法 wire 值 `off`（映射到 `minimal`）。
                    _ => match configured {
                        "off" => Some("minimal".into()),
                        "minimal" | "low" | "medium" | "high" | "xhigh" | "max" => {
                            Some(configured.to_string())
                        }
                        _ => None,
                    },
                }
            }
            EffortDialect::Mimo => {
                // 白名单之外的取值来自上游配置错误，不猜映射，直接不发。
                match configured {
                    "off" | "minimal" => Some("low".into()),
                    "low" => Some("low".into()),
                    "medium" => Some("medium".into()),
                    "high" => Some("high".into()),
                    "xhigh" | "max" => Some("max".into()),
                    _ => None,
                }
            }
            // Strata 服务端自己做折叠（`medium`→`high`、`max`→`xhigh`、`minimal`→关思考），七档全不报错 ⇒ 原样透传。
            EffortDialect::Strata => match configured {
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" => {
                    Some(configured.to_string())
                }
                _ => None,
            },
        }
    }

    /// 第一层：端点是否认 `image_url` 字段，不含模型级判断；把两层拆开使能力位可整体关闭以退回纯文本。
    pub fn supports_image_input(&self) -> bool {
        self.supports_image_input
    }

    /// 第二层（全仓唯一的模型级图像判断来源，不得另按 id 推一遍）：`/v1/models` 无能力标记只能按 id 认，识别不出即 fail-closed —— 把图发给读不了它的模型是 400 或静默丢内容。
    pub fn supports_image(&self, model: &str) -> bool {
        self.supports_image_input && is_vision_model(model)
    }

    /// 这次请求实际要发的 `image_url.detail`（`None` = 不发）：先过模型级门控，取值 verbatim（`low|high|original|auto` 与 [`ImageDetail`] 的 serde 拼写一致，无需折叠）。
    pub fn image_detail_for(&self, model: &str, requested: Option<ImageDetail>) -> Option<String> {
        if !self.supports_image(model) {
            return None;
        }
        let requested = requested?;
        Some(
            match requested {
                ImageDetail::Low => "low",
                ImageDetail::High => "high",
                ImageDetail::Original => "original",
                ImageDetail::Auto => "auto",
            }
            .to_string(),
        )
    }
}

/// MiMo 音频模型的能力标记：这些 id 在 `/chat/completions` 上必然 400，故既不进 `/model` 候选也不该收到 `reasoning_effort`。
pub const MIMO_AUDIO_TOKENS: &[&str] = &["asr", "tts"];

/// MiMo 不用于本仓的模型标记（`ultraspeed` 是用户明确禁用的模型）：不进 `/model` 候选，也不该收到 `reasoning_effort`。
pub const MIMO_DISABLED_TOKENS: &[&str] = &["ultraspeed"];

/// MiMo 不进目录的模型标记，必须是 [`MIMO_AUDIO_TOKENS`] 与 [`MIMO_DISABLED_TOKENS`] 的并集：目录放行而门控不认会让用户选中即 400。
pub const MIMO_EXCLUDED_TOKENS: &[&str] = &["asr", "tts", "ultraspeed"];

/// id 的 `-` 分段里是否命中任一 token（大小写不敏感）：按分段精确匹配而非子串包含，否则 `classify` 里的 `asr` 会被误伤。
pub fn id_has_token(id: &str, tokens: &[&str]) -> bool {
    id.split('-')
        .any(|segment| tokens.iter().any(|t| segment.eq_ignore_ascii_case(t)))
}

/// 该 id 是否是 MiMo 的音频模型（非 chat）：分段里出现 [`MIMO_AUDIO_TOKENS`] 任一项即命中。
pub fn is_mimo_audio_model(model: &str) -> bool {
    id_has_token(model, MIMO_AUDIO_TOKENS)
}

/// 该 id 是否是 MiMo 不用于本仓的模型：分段里出现 [`MIMO_DISABLED_TOKENS`] 任一项即命中。
pub fn is_mimo_disabled_model(model: &str) -> bool {
    id_has_token(model, MIMO_DISABLED_TOKENS)
}

/// 该 id 是否是 MiMo 的 chat 模型（可接受 `reasoning_effort`）：`mimo-` 前缀 + 非空模型名 + 非音频 + 非禁用，识别不出即 fail-closed。
pub fn is_mimo_chat_model(model: &str) -> bool {
    let Some(rest) = model
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("mimo-"))
        .and_then(|_| model.get(5..))
    else {
        return false;
    };
    // 前缀之后必须有**实际的模型名**：`mimo-`（光秃秃的前缀）不是模型。
    !rest.is_empty() && !is_mimo_audio_model(model) && !is_mimo_disabled_model(model)
}

/// 该 id 是否可读图：`/v1/models` 无 modality 标记只能按 id 认 —— 出现 `vision` / `vl` 分段，或 `deepseek-` 前缀且含 `flash` 分段（图像理解绑在 Flash 上）；`flash` 不单独成为判据，识别不出即 fail-closed。
fn is_vision_model(model: &str) -> bool {
    // 音频 / TTS 模型永远不能读图，哪怕 id 里带了 `flash` / `vision` 字样。
    if is_mimo_audio_model(model) {
        return false;
    }
    if id_has_token(model, &["vision", "vl"]) {
        return true;
    }
    model
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("deepseek-"))
        && id_has_token(model, &["flash"])
}

/// 从模型 id 解析 GLM 代际 `(major, minor)`：大小写不敏感，minor 后可跟任意字符，省略 minor 按 `(5, 0)`；解析不出 `None`，由调用方 fail-closed。
fn glm_generation(model: &str) -> Option<(u32, u32)> {
    let rest = model
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("glm-"))
        .and_then(|_| model.get(4..))?;

    let (major, after_major) = read_digits(rest)?;
    match after_major.strip_prefix('.') {
        Some(after_dot) => {
            let (minor, _) = read_digits(after_dot)?;
            Some((major, minor))
        }
        None => Some((major, 0)),
    }
}

/// 消费前导的连续 ASCII 数字，返回 `(数值, 剩余部分)`；无数字时 `None`。
fn read_digits(text: &str) -> Option<(u32, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    Some((text[..end].parse().ok()?, &text[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `standard()` 默认开启流式 usage：env-var 配置的用户落到 custom/standard，默认关闭会让 token 统计恒为 0。
    #[test]
    fn standard_enables_stream_usage() {
        assert!(ProviderCompat::standard().supports_stream_usage);
        assert!(ProviderCompat::default().supports_stream_usage);
    }

    /// deepseek 显式开启；minimax 保守关闭。
    #[test]
    fn provider_specific_stream_usage_flags() {
        assert!(ProviderCompat::deepseek().supports_stream_usage);
        assert!(!ProviderCompat::minimax().supports_stream_usage);
        assert!(ProviderCompat::minimax().tool_calls_as_text);
        assert!(ProviderCompat::deepseek().has_reasoning_content);
    }

    /// opencode go 的推理模型在响应侧用 `reasoning_content`（同 DeepSeek），且放行 `stream_options.include_usage` 与顶层 `reasoning_effort`。
    #[test]
    fn opencode_go_parses_deepseek_reasoning_content_and_stream_usage() {
        let compat = ProviderCompat::opencode_go();
        assert!(compat.has_reasoning_content);
        assert!(compat.supports_stream_usage);
        assert!(compat.supports_reasoning_effort);
        assert!(!compat.tool_calls_as_text);
    }

    /// opencode go 声明思考开关能力位（第一优选模型 `deepseek-*` 经它接入）；反向断言同样承重 —— 不得因一家能用就扩散到别的方言。
    #[test]
    fn opencode_go_and_deepseek_are_the_only_thinking_control_vendors() {
        assert!(ProviderCompat::opencode_go().supports_thinking_control);
        assert!(ProviderCompat::deepseek().supports_thinking_control);

        // 不向后扩散：这些方言没有证据。
        for compat in [
            ProviderCompat::standard(),
            ProviderCompat::default(),
            ProviderCompat::glm(),
            ProviderCompat::mimo(),
            ProviderCompat::minimax(),
            ProviderCompat::strata(),
        ] {
            assert!(
                !compat.supports_thinking_control,
                "未实测的方言不得声明思考开关能力位"
            );
        }
    }

    /// 只有明确声明支持的 provider 才允许发送 `reasoning_effort`；声明支持 ≠ 每个模型都发送（模型级门控见 [`ProviderCompat::supports_effort`]）。
    #[test]
    fn constructors_pin_reasoning_effort_support() {
        assert!(!ProviderCompat::default().supports_reasoning_effort);
        assert!(!ProviderCompat::standard().supports_reasoning_effort);
        assert!(!ProviderCompat::deepseek().supports_reasoning_effort);
        assert!(!ProviderCompat::minimax().supports_reasoning_effort);
        assert!(ProviderCompat::opencode_go().supports_reasoning_effort);
        assert!(ProviderCompat::zen().supports_reasoning_effort);
        assert!(ProviderCompat::glm().supports_reasoning_effort);
        assert!(ProviderCompat::mimo().supports_reasoning_effort);
        assert!(ProviderCompat::strata().supports_reasoning_effort);
    }

    /// zen 的能力位：与 `opencode_go` 同一家族 —— `reasoning_content` + `reasoning_effort`；但**没有实测证据**支持 `thinking` 开关与图像输入（未能在 zen 上跑成一次成功响应），故两者保持保守 `false`。
    #[test]
    fn zen_capabilities() {
        let compat = ProviderCompat::zen();
        assert!(compat.has_reasoning_content);
        assert!(compat.supports_stream_usage);
        assert!(compat.supports_reasoning_effort);
        assert!(!compat.tool_calls_as_text);
        assert!(!compat.supports_thinking_control);
        assert!(!compat.supports_image_input());
    }

    /// GLM 的能力位：思考走 `reasoning_content`，接受顶层 `reasoning_effort`，tool_calls 仍在 `tool_calls` 里。
    #[test]
    fn glm_capabilities() {
        let compat = ProviderCompat::glm();
        assert!(compat.has_reasoning_content);
        assert!(compat.supports_stream_usage);
        assert!(compat.supports_reasoning_effort);
        assert!(!compat.tool_calls_as_text);
    }

    /// `effort_dialect` 的默认值固定为 `Verbatim`：默认成 `Glm` 会让未声明方言的 provider 静默收到折叠后的档位。
    #[test]
    fn effort_dialect_defaults_to_verbatim() {
        assert_eq!(
            ProviderCompat::standard().effort_dialect,
            EffortDialect::Verbatim
        );
        assert_eq!(
            ProviderCompat::default().effort_dialect,
            EffortDialect::Verbatim
        );
        assert_eq!(
            ProviderCompat::deepseek().effort_dialect,
            EffortDialect::Verbatim
        );
        assert_eq!(
            ProviderCompat::minimax().effort_dialect,
            EffortDialect::Verbatim
        );
        assert_eq!(
            ProviderCompat::opencode_go().effort_dialect,
            EffortDialect::Verbatim
        );
        assert_eq!(
            ProviderCompat::zen().effort_dialect,
            EffortDialect::Verbatim
        );
        assert_eq!(ProviderCompat::glm().effort_dialect, EffortDialect::Glm);
        assert_eq!(ProviderCompat::mimo().effort_dialect, EffortDialect::Mimo);
        assert_eq!(
            ProviderCompat::strata().effort_dialect,
            EffortDialect::Strata
        );
    }

    /// `Verbatim` 方言逐字透传：不 trim、不改写，`None` 仍为 `None`。
    #[test]
    fn verbatim_passes_configured_value_through() {
        let compat = ProviderCompat::opencode_go();
        assert_eq!(
            compat.effort_for("anything", Some("xhigh")),
            Some("xhigh".into())
        );
        assert_eq!(
            compat.effort_for("anything", Some(" high ")),
            Some(" high ".into())
        );
        assert_eq!(compat.effort_for("anything", None), None);
        assert!(compat.supports_effort("anything"));

        // 未声明支持的 provider 无论模型为何都不发。
        assert_eq!(
            ProviderCompat::standard().effort_for("glm-5.3", Some("high")),
            None
        );
        assert!(!ProviderCompat::standard().supports_effort("glm-5.3"));
    }

    /// 逐档折叠表：`glm-5.3` 代际只接受 `low` / `high` / `max`。
    #[test]
    fn glm_5_3_folds_every_tier() {
        let compat = ProviderCompat::glm();
        for model in ["glm-5.3", "glm-5.3-flash"] {
            assert!(compat.supports_effort(model), "model = {model}");
            for (configured, expected) in [
                ("off", "low"),
                ("minimal", "low"),
                ("low", "low"),
                ("medium", "high"),
                ("high", "high"),
                ("xhigh", "max"),
                ("max", "max"),
            ] {
                assert_eq!(
                    compat.effort_for(model, Some(configured)).as_deref(),
                    Some(expected),
                    "model = {model}, configured = {configured}"
                );
            }
            // 白名单之外的取值不猜映射。
            assert_eq!(compat.effort_for(model, Some("turbo")), None);
            assert_eq!(compat.effort_for(model, None), None);
        }
    }

    /// `glm-5.2` 接受全集但自有映射：`off`/`minimal` → `minimal`，`low`/`medium`/`high` → `high`，`xhigh`/`max` → `max`。
    #[test]
    fn glm_5_2_folds_every_tier() {
        let compat = ProviderCompat::glm();
        assert!(compat.supports_effort("glm-5.2"));
        for (configured, expected) in [
            ("off", "minimal"),
            ("minimal", "minimal"),
            ("low", "high"),
            ("medium", "high"),
            ("high", "high"),
            ("xhigh", "max"),
            ("max", "max"),
        ] {
            assert_eq!(
                compat.effort_for("glm-5.2", Some(configured)).as_deref(),
                Some(expected),
                "configured = {configured}"
            );
        }
        assert_eq!(compat.effort_for("glm-5.2", Some("turbo")), None);
        assert_eq!(compat.effort_for("glm-5.2", None), None);
    }

    /// GLM 模型级门控：解析得出代际就发，故不按代际阈值门控；解析不出即 fail-closed。
    #[test]
    fn glm_gates_effort_by_model_identity() {
        let compat = ProviderCompat::glm();
        // 解析不出代际 ⇒ 不发。
        for model in ["test", "glm", "glm-", "", "glm-x.3", "glm-5."] {
            assert!(!compat.supports_effort(model), "model = {model}");
            assert_eq!(
                compat.effort_for(model, Some("high")),
                None,
                "model = {model}"
            );
        }
        // 能解析出代际 ⇒ 发（门控不看代际新旧，只看 id 是否可识别）。
        for model in ["glm-5.3", "glm-5.3-flash", "glm-5.2"] {
            assert!(compat.supports_effort(model), "model = {model}");
            assert!(
                compat.effort_for(model, Some("high")).is_some(),
                "model = {model}"
            );
        }
    }

    /// 5.2 之前的代际原样透传合法档位，但 `off` 不在合法 wire 值集合内、任何代际都必须先映射（样本用 `glm-5` ⇒ `(5, 0)`）。
    #[test]
    fn glm_ids_below_5_2_pass_through_but_never_send_off() {
        let compat = ProviderCompat::glm();
        assert_eq!(compat.effort_for("glm-5", Some("low")), Some("low".into()));
        assert_eq!(
            compat.effort_for("glm-5", Some("xhigh")),
            Some("xhigh".into())
        );
        assert_eq!(
            compat.effort_for("glm-5", Some("medium")),
            Some("medium".into())
        );
        assert_eq!(
            compat.effort_for("glm-5", Some("off")),
            Some("minimal".into())
        );
        // 5.2 分支也有自己的 `off` 规则（保留为 `minimal`）。
        assert_eq!(
            compat.effort_for("glm-5.2", Some("off")),
            Some("minimal".into())
        );
        // 前置：上面那个样本确实落在 `< (5, 2)` 那条分支上。
        assert_eq!(glm_generation("glm-5"), Some((5, 0)));
    }

    /// 回归锚点：无论哪个代际，`off` 都不会原样落到 wire 上。
    #[test]
    fn glm_never_emits_off_on_the_wire() {
        let compat = ProviderCompat::glm();
        for model in ["glm-5.3", "glm-5.3-flash", "glm-5.2"] {
            let sent = compat.effort_for(model, Some("off"));
            assert!(sent.is_some(), "model = {model}");
            assert_ne!(sent.as_deref(), Some("off"), "model = {model}");
        }
    }

    /// 代际解析对任意 id 的健壮性（大小写不敏感、minor 后可跟任意字符），不代表本仓提供那些 id。
    #[test]
    fn glm_generation_parse_is_case_insensitive() {
        assert_eq!(glm_generation("GLM-5.3"), Some((5, 3)));
        assert_eq!(glm_generation("glm-5.3"), Some((5, 3)));
        assert_eq!(glm_generation("Glm-5.2"), Some((5, 2)));
        assert_eq!(glm_generation("GLM-5.3-Flash"), Some((5, 3)));
        assert_eq!(glm_generation("glm-5.3-flash"), Some((5, 3)));
        // minor 后紧跟非数字字符。
        assert_eq!(glm_generation("glm-5.2v"), Some((5, 2)));
        // 省略 minor ⇒ `(major, 0)`。
        assert_eq!(glm_generation("glm-5"), Some((5, 0)));
        assert_eq!(glm_generation("test"), None);
        assert_eq!(glm_generation("glm"), None);
        assert_eq!(glm_generation("glm-"), None);

        let compat = ProviderCompat::glm();
        assert_eq!(
            compat.effort_for("GLM-5.3", Some("medium")),
            compat.effort_for("glm-5.3", Some("medium"))
        );
        assert_eq!(
            compat.effort_for("GLM-5.3", Some("medium")),
            Some("high".into())
        );
    }

    /// MiMo 的能力位：思考走 `reasoning_content`（同 DeepSeek），接受顶层 `reasoning_effort`，tool_calls 仍在 `tool_calls` 里。
    #[test]
    fn mimo_capabilities() {
        let compat = ProviderCompat::mimo();
        assert!(compat.has_reasoning_content);
        assert!(compat.supports_stream_usage);
        assert!(compat.supports_reasoning_effort);
        assert!(!compat.tool_calls_as_text);
    }

    /// MiMo 折叠表逐档（实测合法集 = `none|low|medium|high|max`）：`max` 被接受而错误文案没列，以实测为准不按文案缩表。
    #[test]
    fn mimo_folds_every_tier() {
        let compat = ProviderCompat::mimo();
        for model in ["mimo-v2.6-pro", "mimo-v2.6-flash"] {
            assert!(compat.supports_effort(model), "model = {model}");
            for (configured, expected) in [
                ("off", "low"),
                ("minimal", "low"),
                ("low", "low"),
                ("medium", "medium"),
                ("high", "high"),
                ("xhigh", "max"),
                ("max", "max"),
            ] {
                assert_eq!(
                    compat.effort_for(model, Some(configured)).as_deref(),
                    Some(expected),
                    "model = {model}, configured = {configured}"
                );
            }
            // 白名单之外的取值不猜映射，直接不发。
            assert_eq!(compat.effort_for(model, Some("turbo")), None);
            assert_eq!(compat.effort_for(model, None), None);
        }
    }

    /// MiMo 的模型级门控：音频模型与识别不出的 id 都不发该字段。
    #[test]
    fn mimo_gates_effort_by_model_identity() {
        let compat = ProviderCompat::mimo();
        // 音频模型 ⇒ fail-closed。
        for model in [
            "mimo-v2.5-asr",
            "mimo-v2.5-tts",
            "mimo-v2.5-tts-voiceclone",
            "mimo-v2.5-tts-voicedesign",
        ] {
            assert!(!compat.supports_effort(model), "model = {model}");
            assert_eq!(compat.effort_for(model, Some("high")), None);
        }
        // 用户禁用的模型 ⇒ fail-closed。
        for model in ["mimo-v2.6-pro-ultraspeed", "mimo-v2.5-pro-ultraspeed"] {
            assert!(!compat.supports_effort(model), "model = {model}");
            assert_eq!(compat.effort_for(model, Some("high")), None);
        }
        // 识别不出 MiMo ⇒ fail-closed。
        for model in ["test", "mimo", "mimo-", "", "gpt-4o"] {
            assert!(!compat.supports_effort(model), "model = {model}");
            assert_eq!(compat.effort_for(model, Some("high")), None);
        }
    }

    /// 音频判定按 `-` 分段精确匹配、大小写不敏感（`tts` 已覆盖 `tts-voiceclone` / `tts-voicedesign`）。
    #[test]
    fn mimo_audio_detection_is_segment_exact_and_case_insensitive() {
        assert!(is_mimo_audio_model("mimo-v2.5-asr"));
        assert!(is_mimo_audio_model("mimo-v2.5-tts"));
        assert!(is_mimo_audio_model("mimo-v2.5-tts-voiceclone"));
        assert!(is_mimo_audio_model("mimo-v2.5-tts-voicedesign"));
        assert!(is_mimo_audio_model("MIMO-V2.5-ASR"));
        assert!(!is_mimo_audio_model("mimo-v2.6-pro"));
        assert!(!is_mimo_audio_model("mimo-v2.6-flash"));
        assert!(!is_mimo_audio_model("mimo-v2.6-pro-ultraspeed"));
        // `ultraspeed` 是**用户禁用**而非音频模型 —— 两类分开判。
        assert!(is_mimo_disabled_model("mimo-v2.6-pro-ultraspeed"));
        assert!(!is_mimo_disabled_model("mimo-v2.6-pro"));
        // 禁用的模型也不是本仓可用的 chat 模型。
        assert!(!is_mimo_chat_model("mimo-v2.6-pro-ultraspeed"));
        // 非 `mimo-` 前缀一律不算 MiMo chat 模型。
        assert!(!is_mimo_chat_model("gpt-4o"));
        assert!(is_mimo_chat_model("mimo-v2.6-pro"));
        // 大小写不敏感。
        assert!(is_mimo_chat_model("MIMO-V2.6-PRO"));
    }

    /// 一致性：目录排除词表必须是「音频词表 ∪ 禁用词表」，两处各写一遍必然漂移。
    #[test]
    fn mimo_excluded_tokens_cover_audio_and_disabled() {
        for token in MIMO_AUDIO_TOKENS.iter().chain(MIMO_DISABLED_TOKENS.iter()) {
            assert!(MIMO_EXCLUDED_TOKENS.contains(token), "目录词表漏了 {token}");
        }
        assert_eq!(
            MIMO_EXCLUDED_TOKENS.len(),
            MIMO_AUDIO_TOKENS.len() + MIMO_DISABLED_TOKENS.len(),
            "目录词表不应有音频 / 禁用两份之外的词"
        );
    }

    /// 回归锚点：MiMo 的 wire 值永远不出现实测非法档位。
    #[test]
    fn mimo_never_emits_illegal_tiers_on_the_wire() {
        let compat = ProviderCompat::mimo();
        for model in ["mimo-v2.6-pro", "mimo-v2.6-flash"] {
            for configured in ["off", "minimal", "xhigh"] {
                let sent = compat.effort_for(model, Some(configured));
                assert!(sent.is_some(), "model = {model}, configured = {configured}");
                let sent = sent.unwrap();
                assert!(
                    ["none", "low", "medium", "high", "max"].contains(&sent.as_str()),
                    "model = {model}, configured = {configured} ⇒ 非法 wire 值 {sent}"
                );
            }
        }
    }

    /// 图像门控第一层：默认保守关闭，只有实测接受块数组的方言打开。
    #[test]
    fn image_input_bit_is_conservative_by_default() {
        assert!(!ProviderCompat::default().supports_image_input());
        assert!(!ProviderCompat::standard().supports_image_input());
        assert!(!ProviderCompat::minimax().supports_image_input());
        assert!(!ProviderCompat::glm().supports_image_input());
        assert!(!ProviderCompat::mimo().supports_image_input());
        assert!(ProviderCompat::deepseek().supports_image_input());
        assert!(ProviderCompat::opencode_go().supports_image_input());
    }

    /// `opencode_go` 打开图像位后实际只放行 `deepseek-*flash`：同网关 `glm-*` 返 400、`glm-5.3-flash` 也 fail-closed，不得为它放宽 [`is_vision_model`]。
    #[test]
    fn opencode_go_image_bit_only_reaches_deepseek_flash() {
        let compat = ProviderCompat::opencode_go();
        assert!(compat.supports_image("deepseek-v4.1-flash"));
        assert!(!compat.supports_image("glm-5.3-flash"));
        assert!(!compat.supports_image("mimo-v2.6-flash"));
        assert!(!compat.supports_image("deepseek-v4-pro"));
        assert!(!compat.supports_image("glm-5.2"));
    }

    /// 图像门控第二层：`deepseek-flash` 能读图、`deepseek-chat` 不能，两者共用同一能力位故只能靠 id 区分。
    #[test]
    fn image_gate_needs_both_layers() {
        let compat = ProviderCompat::deepseek();
        assert!(compat.supports_image("deepseek-flash"));
        assert!(compat.supports_image("deepseek-v4-flash"));
        assert!(!compat.supports_image("deepseek-chat"));
        assert!(!compat.supports_image("deepseek-reasoner"));

        // 能力位关 ⇒ 即使 id 看着能读图也不发。
        assert!(!ProviderCompat::standard().supports_image("deepseek-flash"));
    }

    /// fail-closed：识别不出的 id 一律不发图。
    #[test]
    fn unknown_model_ids_fail_closed() {
        let compat = ProviderCompat::deepseek();
        for model in ["", "gpt-4o", "qwen-vl-max", "some-custom-model", "deepseek"] {
            let expected = model == "qwen-vl-max";
            assert_eq!(compat.supports_image(model), expected, "model = {model:?}");
            if !expected {
                assert_eq!(
                    compat.image_detail_for(model, Some(ImageDetail::High)),
                    None
                );
            }
        }
    }

    /// `flash` 分段不单独成为视觉判据：GLM / MiMo 的 flash 模型不因这个名字变得能读图。
    #[test]
    fn flash_alone_is_not_a_vision_marker() {
        for model in ["glm-5.3-flash", "mimo-v2.6-flash", "claude-3-5-haiku-flash"] {
            assert!(!super::is_vision_model(model), "model = {model}");
        }
    }

    /// Strata 的能力位：思考走 `reasoning_content`，`tool_calls` 在标准字段里，七档 effort 全接受。
    #[test]
    fn strata_capabilities() {
        let compat = ProviderCompat::strata();
        assert!(compat.has_reasoning_content);
        assert!(compat.supports_stream_usage);
        assert!(compat.supports_reasoning_effort);
        assert!(!compat.tool_calls_as_text);
        // 实测该端点接受 `image_url` 内容块但模型没看到图 ⇒ 不得声明图像能力。
        assert!(!compat.supports_image_input());
        // 服务端把 `off` 折叠成 `enable_thinking: false`，故不走 `thinking` 开关那一路。
        assert!(!compat.supports_thinking_control);
    }

    /// Strata 方言原样透传全部七档（且保留 `off`）：服务端自己折叠，任何一档都不会 400。
    #[test]
    fn strata_passes_every_tier_through() {
        let compat = ProviderCompat::strata();
        for model in ["qwen4-35b-a3b-compact", "unknown-model"] {
            assert!(compat.supports_effort(model), "model = {model}");
            for tier in ["off", "minimal", "low", "medium", "high", "xhigh", "max"] {
                assert_eq!(
                    compat.effort_for(model, Some(tier)).as_deref(),
                    Some(tier),
                    "model = {model}, tier = {tier}"
                );
            }
        }
        assert_eq!(compat.effort_for("anything", None), None);
        // 白名单外的取值不猜映射，直接不发。
        assert_eq!(compat.effort_for("anything", Some("turbo")), None);
    }

    /// `detail` 取值：请求了什么发什么，`None` 与门控不过都不发。
    #[test]
    fn image_detail_folds_through_the_gate() {
        let compat = ProviderCompat::deepseek();
        assert_eq!(
            compat.image_detail_for("deepseek-flash", Some(ImageDetail::High)),
            Some("high".into())
        );
        assert_eq!(
            compat.image_detail_for("deepseek-flash", Some(ImageDetail::Original)),
            Some("original".into())
        );
        assert_eq!(compat.image_detail_for("deepseek-flash", None), None);
        assert_eq!(
            compat.image_detail_for("deepseek-chat", Some(ImageDetail::High)),
            None
        );
    }
}
