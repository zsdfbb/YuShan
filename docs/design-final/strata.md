# Strata 本地模型接入（`strata`）— As-built

> 性质：**实际建成记录**。provider 注册表与 `/login` 的既有契约见
> `docs/design-final/opencode-go.md`；`reasoning_effort` 的规范、门控与持久化见
> `docs/design-final/effort.md`。同族 provider 的接入先例见 `docs/design-final/glm.md`。
> 日期：2026-12-09

## 一句话

新增一个内置 provider —— `strata`（端点 `http://127.0.0.1:8080/v1`）—— 指向本机的
[Strata](https://github.com/Niko1221/Strata) 本地模型服务。与既有 provider 的三个关键差别：

① **无凭证可跑**：服务端默认不校验 key（`/health` 的 `"api_key": false`），且 Strata 是唯一把 key
    标为**可选**的 provider —— `/login` 时留空即存空串，不需要占位值（适配器会发
    `Authorization: Bearer `，该端点实测 200）；

② **端口可配**：`--port` 安装状况而定（新装默认 8080），故内置 base 是**默认值**而非硬承诺，
    换端口时 `/login` 后手填 base，落盘在 `config.toml` 的 `[providers.<name>]` 里；

③ **七档 effort 全接受**：服务端自己折叠（`medium`→`high`、`max`→`xhigh`、`minimal`→关思考），
    与 GLM / MiMo 的「本地先折叠」方言相反，`Strata` 方言只做白名单校验。

## 厂商契约（外部依据）

以下全部为**实测**（2026-12-09，端点 `http://127.0.0.1:8080`，模型 `qwen4-35b-a3b-compact`）：

| 维度 | 行为 |
|---|---|
| 端点 | `http://127.0.0.1:8080/v1`（请求打 `<base>/chat/completions`）；**base 必须带 `/v1`** —— 适配器直接拼 `/chat/completions`，漏了即 404 |
| 认证 | 服务端启动带 `--api-key` 才校验；未启用时**任意 key、甚至不带 `Authorization` 都返回 200** |
| 双协议 | 同一端口同时提供 OpenAI（`/v1/chat/completions`）与 Anthropic（`/v1/messages`）兼容面。本仓只走 OpenAI 面 —— **没有** anthropic 适配器 |
| 模型目录 | `GET /v1/models` → 200，字段含 `id` / **`context_length`**（别名归一到 `context_window`）/ `max_model_len` / `architecture.input_modalities` |
| 流式 | SSE，`data: [DONE]` 收尾；**末包**带 `usage`（含 `prompt_tokens_details.cached_tokens` 与 `completion_tokens_details.reasoning_tokens`）。实测接受 `stream_options.include_usage` |
| 思考字段 | `delta.reasoning_content` 是思考增量（与 DeepSeek 同形，非 `reasoning`） |
| `tool_calls` | 在标准 `tool_calls` 字段里（不是 text）；流式按 `index` 增量挤 `arguments` |
| `reasoning_effort` | 七档 `off\|minimal\|low\|medium\|high\|xhigh\|max` **全部 200**。实测**真的生效**：`minimal` 产出 0 个思考 token，`max` 产出 181。折叠在该服务的方言模块里做（`qwen4_dialect.EFFORT`） |
| `thinking: {"type": "disabled"}` | **静默忽略** —— 实测该字段不发 400 也不关思考。真正关思考是 `reasoning_effort: "off"`（服务端映射成 `enable_thinking: false`） |
| 图像 | 端点**接受** `image_url` 内容块（200，不报错），但模型没看到图（回复里说「there's no actual content/image」），且 `/health` 报 `images: false` ⇒ **不声明图像能力** |
| 上下文窗口 | 131072（`/v1/models` 的 `context_length`），实测被读到并写进 `context_window_effective` |

## 落点

| 文件 | 改动点 |
|---|---|
| `adapters/model-openai-compatible/src/compat.rs` | `EffortDialect::Strata`；`ProviderCompat::strata()`；`supports_effort` / `effort_for` 的 `Strata` 分支 |
| `apps/ys-agent/src/provider.rs` | `strata` 内置项（base `http://127.0.0.1:8080/v1`，`CatalogSource::Endpoint`，无会话头，`optional_api_key: true`）；`ProviderInfo.optional_api_key` |
| `apps/ys-agent/src/view.rs` | 内置 provider 计数 7 → 8；`strata` 有内置 base（`/login` 不多问 URL）；`ProviderEntry.optional_api_key` 透传 |
| `apps/ys-agent/src/config.rs` | 窗口解析四→五级：新增 `ContextWindowSource::ProviderFallback`；`set_context_window_override`（唯一写 `config.toml` 的路径） |
| `apps/ys-agent/src/capabilities.rs` | `set_context_window`；登录时窗口落到全局默认才告警 |
| `crates/ys-protocol/src/request.rs` | `Request::SetContextWindow { tokens: Option<usize> }` |
| `crates/ys-tui-coding/src/commands.rs` | `/context` 命令、`parse_token_count`（`131072` / `128k` / `0.5m`） |
| `crates/ys-tui-coding/src/view.rs` | `ProviderEntry.optional_api_key`；`provider_accepts_empty_api_key` |
| `crates/ys-tui-coding/src/prompter.rs` | `/login` 的空 key 校验加上 key 可选例外 |

## 关键行为（实现期定死，勿凭直觉改）

**为什么 `Strata` 方言自己做白名单而不是照搬 GLM/MiMo 的折叠表**：折叠表的前提是「端点只接受
子集、越界即 400」。该服务相反 —— 七档全收，且**由服务端按加载的模型家族折叠**（qwen4 把
`medium` 映射到 `high`、`max` 到 `xhigh`）。在本地再折一遍会与服务端的词表漂移：家族一换
（hy4 / inkling2 / ling32 各有自己的 `EFFORT` 表），本地的映射就错了。故这里只做一件事：
**校验取值在七档白名单内**（白名单外不猜映射、直接不发，与其它方言一致）。

**为什么 `supports_thinking_control` 保持 `false`**：`off` 经 `reasoning_effort` 下发就能真正关思考，
不需要 `thinking` 开关那一路；而该端点对 `thinking` 是静默忽略，声明了只会让人误以为它生效。

**为什么 `supports_image_input` 保持 `false`**：端点接受 `image_url` 字段不等于模型读得懂图。
实测图片被静默丢弃（模型回复「没有图」）⇒ 声明能力会让用户以为图送到了。`/health` 的
`images: false` 也印证这一点。将来该服务真开了 vision encoder，改成 `true` 即可（第二层
`is_vision_model` 仍会按 id 门控）。

**为什么内置 base 带 `/v1`**：适配器是 `format!("{base}/chat/completions")`，不做补全。
内置值取带 `/v1` 的形态，令 `/login` 直接可用；端口改了就在 `/login` 时手填完整 base
（`resolve_login_base` 的 `requested_api_base` 优先于目录值），落盘进 `config.toml` 后下次启动自动加载。

**为什么要占位 key（曾）与为何现在不需要**：`/login` 的空 key 校验原本是统一契约
（「绝不用空凭证覆盖已有 provider 条目」）。它对**远程** provider 仍然是正确的 —— 空 key 一定是
配置错误。但对本地服务，空 key 是**合法且最常见**的形态，强制用户编一个假值只是噪音。
故该校验改为「按 provider 声明」：`ProviderRegistry` 的 `optional_api_key` → 视图
`ProviderEntry.optional_api_key` → `/login` 的 `provider_accepts_empty_api_key`。
默认仍是 `false`（不得扩散），只有 `strata` 声明 `true`。

上游两个下游门也必须能接受空串，否则登录后会静默变成「未配置」：
`Config::is_configured()` 只判 `is_some()`（`Some("")` 算已配置），模型工厂也只做
`as_ref()?`（不校验非空）。适配器照常发 `Authorization: Bearer `，该端点实测返回 200。

**为什么需要 provider 级窗口兜底 128K**：目录能报出 `context_length` 时本来就准（实测 131072
被读到并写进 `context_window_effective`），但**目录拉不到时**（服务未起 / 端口不对）会一路回退到
全局默认 `RunLimits::default().context_window = 1_000_000`，再被 `context_cap_tokens` 封顶到 500K
—— 是真实窗口的 **3.8 倍**。后果是压缩永不触发，直到请求撞上引擎上限；而该引擎对超窗是
**静默截断**而非报错，用户看到的只是回复变差。故新增第四级 `ContextWindowSource::ProviderFallback`
（`PROVIDER_FALLBACK_WINDOWS`），排在全局默认**之前**；它只对 `strata` 生效，不动全局 1M 语义
（云端 1M 模型靠那一级才是对的）。

**运行时改窗口**：`/context <tokens>` 写入用户级 `windows`（① 级）并落盘 `config.toml`，
`/context default` 清除。写盘用 `serde_json::Value` 读-改-写，只动 `context_window` 一个键
—— 反序列化整份 `UserConfig` 会把用户的未知键与非法条目一并丢掉。窗口**不重建 model**：
它是每回合开头从 `config` 读的（`app_loop` 的 `set_context_window` 是唯一消费点），
与 `reasoning_effort` 不同（后者落在 `OpenAICompatibleConfig` 上，不重建就不发）。

**登录时的诚实提示**：仅当窗口真的是**猜的**（落到⑤全局默认）才输出 warning —— 目录、内置表、
provider 兜底都是有依据的值，对它们报警只会让人对警告脱敏。
