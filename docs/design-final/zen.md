# OpenCode Zen 接入（`zen`）— As-built

> 性质：**实际建成记录**。provider 注册表与 `/login` 的既有契约见
> `docs/design-final/opencode-go.md`（同家族的另一面）；`reasoning_effort` 的规范、
> 门控与持久化见 `docs/design-final/effort.md`。日期：2026-12-24

## 一句话

新增一个内置 provider —— `zen`（端点 `https://opencode.ai/zen/v1`）—— 即 OpenCode **Zen**
那面网关（`opencode-go` 是同一家族的 Go 订阅面，base 多一段 `/go`）。与 `opencode-go` 的
两个关键差别：

① **不要求会话头**：带 key 打 `/chat/completions` 时删掉 `x-opencode-session` 不再返
    `400 MissingSessionID`，直接进到计费判定（实测 `402`：余额空 / Go 订阅不覆盖这面）；

② **目录必须按协议过滤**：zen 的 `/v1/models` 把 145 条（无 key）/ 102 条（带 key）不同
    类型的条目混在一起，其中带 `api` 字段自报协议：只有 `type == "chat"` 且 `api` 里带
    `chat-completions` 的那 24 条（带 key）能在本仓的适配器上打通 —— 其余是 `responses` /
    `messages`（Anthropic 方言）/ `generate-content`（Google 方言）与图像 / 视频 / 语音 /
    embedding / realtime 模型。故新增 `CatalogFilter::ChatCompletions`。

## 厂商契约（实测，2026-12-24）

| 维度 | 行为 |
|---|---|
| 端点 | `https://opencode.ai/zen/v1`（请求打 `<base>/chat/completions`） |
| 认证 | `Authorization: Bearer <key>`；无 key 打付费模型返 **401**（`AuthError: Missing API key`） |
| **会话头** | **不需要**（与 `opencode-go` 相反）：带 key 不带头不再 400，而是进到 402 计费判定。故 `session_header: None` |
| 模型目录 | `GET /v1/models` → 200，**无 key 也能读**（无 key 145 条，带 key 102 条 —— 带 key 反而少，是账户可见范围的差异，不是鉴权失败） |
| 目录形状 | 每条带 `id` / `name` / `type` / `api`（协议面字典，键即协议名）/ `limit`（上下文窗口，**不是** `context_window` 也不是 `context_length`）/ `cost` / `capabilities.reasoning.effort` |
| 目录混协议 | `type: chat` 的 52 条里，只有 24 条带 `api["chat-completions"]`；其余走 `responses`（14） / `messages`（7） / `generate-content`+`interactions`（7）。另有 `embedding`（12）/ `video`（9）/ `decision`（7）/ `image`（7）/ `transcription`（7）/ `speech`（6）/ `realtime`（2） |
| 免费模型 | `hy4-flash-free`（「Hy4.1 flash Free」，`cost` 全 0，1M 窗口）、`deepseek-v4.1-flash-free`、`big-pickle`、`mimo-v2.6-flash-free`、`iceman-free`、`nemotron-3.5-*-free`、`muse-ember-1.1-free`、`flint-v1.1-free`、`jev-1.13-free`。**网关面调不通**：任意一把 key（含不带头）一律 **429 `FreeUsageLimitError`**（`retry-after: 4200`）—— 免费模型只在 OpenCode 客户端里可用（错误文案原文：*Free models work in OpenCode*） |
| 付费模型 | 走 `balance` 而非 Go 订阅：Go 订阅的 key 打 zen 付费模型返 **402**（`This model is from OpenCode API, which is billed from your balance, not your Go subscription ... Your balance is empty`）⇒ **zen 与 opencode-go 的凭证不通用** |
| 思考字段 | 目录 `api["chat-completions"].compatibility.reasoning_field` 为 `reasoning_content`（20 条自报），与 `opencode-go` 同方言 ⇒ `has_reasoning_content` 打开 |
| `reasoning.effort` | 目录自报：`hy4-flash-free` / `hy4` 是 `["none", "high"]`，`deepseek-v4.1-flash*` 是 `["low", "high", "max"]`，`qwen3.8-max` 是 `["low", "medium", "xhigh"]`…… 各模型不同且与 Go 面不一致 ⇒ 用 `Verbatim` 方言原样透传，不按 id 折叠 |
| 上下文窗口 | 目录的 `limit.context`（如 `hy4-flash-free` = 1,048,576），**本仓读不到** —— `ApiModel` 只认 `context_window` / `context_length` 两种拼写，`limit.context` 不在其中 ⇒ 回退默认窗口 |

## 落点

| 文件 | 改动点 |
|---|---|
| `adapters/model-openai-compatible/src/compat.rs` | `ProviderCompat::zen()`（`has_reasoning_content` / `supports_reasoning_effort` = true；`supports_thinking_control` / `supports_image_input` 保持 false） |
| `apps/ys-agent/src/provider.rs` | `ApiModel.kind`（`type`）/ `ApiModel.api` 两个新字段；`ApiModel::is_chat_completions()`；`CatalogFilter { ExcludeTokens, ChatCompletions }`；`ProviderInfo.catalog_filter`（取代原 `catalog_exclude`）；`zen` 内置项；`filter_catalog` 的 `ChatCompletions` 分支 |
| `apps/ys-agent/src/view.rs` | 内置 provider 计数 8 → 9；`zen` 必须出现在 `/login` 选择器 |
| `apps/ys-agent/README.md` | `/login` 的 provider 列表加 `zen` |

## 关键行为（实现期定死，勿凭直觉改）

**为什么 `supports_thinking_control` 与 `supports_image_input` 保持 `false`**：这两个能力位
都要求**实测确认端点行为**（`thinking` 字段是否被接受、`image_url` 是否被模型读到）。
zen 上没能跑成一次成功响应 —— 免费模型 429、付费模型 402（余额空）。目录自报
`modalities.input` 含 `image/jpeg` 只说明模型侧，不说明该端点收 `image_url` 内容块且模型
读得到。两个位留 `false` 是「没证据不声明」，不是「已知不支持」；将来在 zen 上跑通一次
带图 / 带 `thinking` 的请求后改成 `true` 即可。

**为什么目录按 `chat-completions` 过滤而不是按 id 白名单**：zen 目录 145 条里只有 24 条
落在本仓能力面内，靠 id 名单维护必然过时（厂商每周上新）。目录**自报**了 `type` 与 `api`
两个字段，这是厂商给出的第一手信息，比任何本地推断都准。规则是「`type` 与 `api` 都缺失
⇒ 放行」（go 网关 / custom / 种子目录没有这两个字段，不能被这条规则误杀），「报了任一个
⇒ 必须 `type == "chat"` 且 `api` 含 `chat-completions`」。

**为什么把 `catalog_exclude` 换成 `catalog_filter`**：MiMo 的规则（按 id 分段排除）与 zen 的
规则（按目录自报的 `type`/`api` 保留）是**两类判据**，塞进同一个「排除词表」会让 zen 那侧
只能写一个空表或伪造词表。换成枚举后每种规则各自表达，且仍是**单一**入口
（`ProviderRegistry::filter_catalog`），过滤时机不变（进缓存之前、取第一条之前）。

**为什么 `ApiModel.api` 是 `Option<HashMap<String, serde_json::Value>>` 而不是具名结构**：
只有「有没有 `chat-completions` 这个键」这一个用途，里面的内容（sdk / compatibility /
capabilities）本仓不消费 —— 用具名结构要为每个将来可能用到的子字段反序列化，而
`serde_json::Value` 让未知形状永不报错（隐私的 `partial_json` 同此理）。

**为什么 `zen` 仍值得有内置项**：即使当前这把 Go 订阅 key 在 zen 上打不通（付费 402、
免费 429），端点本身存在且有独立的计费面 —— 有余额的账户能用它。`zen` 与 `opencode-go`
的差别（无会话头、目录过滤规则）都是**端点事实**，不随账户状态变。

**为什么模型名仍只来自目录（无种子）**：与 `opencode-go` 同 —— 写死的名字必然过时，选中
即 400。`zen` 目录**无 key 也能读**（`GET /v1/models` 200）⇒ 即使未登录也能拿到目录，
但 `/model` 候选来自「已登录 provider 的目录」（`view::build_view` 按 `logged_in_providers`
遍历），未登录的 zen 不会进候选。

## 未做

- 不做 `/responses` 与 `/messages` 协议（要新适配器，属另一刀）。zen 目录里 28 条
  `type: chat` 但不在 `chat-completions` 上的模型（`claude-*`、`gemini-*`、`gpt-*`、
  `grok-*` 等）本仓用不了，已被目录过滤挡在候选之外。
- 不读 `limit.context` 作为窗口（`ApiModel.context_window` 只认
  `context_window` / `context_length` 两个拼写）；zen 模型的实际窗口因此回退默认值。
  要更准的话给 `context_window` 加一个 `limit.context` 的取值分支即可。
- 不把目录 `capabilities.reasoning.effort` 当 capability 门控 —— 各模型档位集合不同，
  本仓仍按 `Verbatim` 信能力位透传。

## 免费模型：网关面用不了，充值也不解锁

**官方口径（已核实，勿再猜）**：`docs/console/models` 原文 ——
*Free-tier chat models require OpenCode; use paid models or Go from other clients.*
免费档 chat 模型**只能在 OpenCode 客户端里用**，网关 API 不提供。

**充值不能提免费额度**：官方仓库 issue #45324（同族 #33318 / #43208 / #33495 / #42938 / #44173）
里，充值 $10 余额后打免费模型仍 `FreeUsageLimitError`；维护者 neriousy（2026-10-19）回复
"This is expected behavior"：免费模型有**自己**的用量上限，**永不动用 Zen 余额**，要用余额就得
选付费的 Zen 模型；issue 以 `not planned` 关闭。

**余额的真实用途**（`docs/console/go/#usage-beyond-limits`）：Go 订阅的用量上限（5 小时 20% /
周 50% / 月度）用尽时，在 Go 订阅页打开 **Use balance**，才会回退到 Zen 余额继续跑；
反过来免费模型是「额度用尽时的替代」而不是被余额解锁的东西。

⇒ 两件事分开：`zen` provider 的**端点事实**（无会话头、目录过滤）与**账户状态**（免费 429 /
付费 402）无关；将来账户有余额或厂商改政策，provider 无需改一行。
