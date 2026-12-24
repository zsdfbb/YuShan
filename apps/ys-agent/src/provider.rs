use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use ys_model_openai_compat::compat::ProviderCompat;

/// OpenCode Go 网关要求的会话头名：网关据它做路由与 prompt cache 亲和，缺失或为空一律 `400 MissingSessionID`（`/chat/completions` 与 `/responses` 皆然）。
pub const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";

/// 该 provider 的模型目录来源。
#[derive(Debug, Clone)]
pub enum CatalogSource {
    /// 只有端点自报的 `/v1/models` 目录。
    Endpoint,
    /// 端点拿不到目录时的**内置种子**（顺序即 `/login` 的起始模型优先级）；与 `Endpoint` 并存而非互斥 —— 种子先进缓存，端点真能列出目录时 `apply_model_cache` 会用真实目录覆盖同键条目。
    Seed(&'static [(&'static str, usize)]),
}

/// 带元数据的已知 provider。
#[derive(Debug, Clone)]
pub struct ProviderInfo {
    pub name: String,
    pub api_base: String,
    pub compat: ProviderCompat,
    /// 需要随**每个模型请求**发送的会话 id 头名（`None` = 无此要求）；值是 [`session_id`] 给的**进程级稳定** id —— 网关只要求「一段对话用同一个 id」，不要求跨进程延续。
    pub session_header: Option<String>,
    /// 该端点的 key **可选**（本地服务默认不校验）：`/login` 允许留空，空串原样存进 `config.toml`。
    pub optional_api_key: bool,
    /// 该端点能给出模型名的方式（见 [`CatalogSource`]）。
    pub catalog: CatalogSource,
    /// `/model` 候选与 `/login` 起始模型最多取目录的多少条（`None` = 全部）；厂商目录是**全量**模型表（含多代已过时模型），而服务端返回顺序本身即优先级（当代在前），取前 N 条即可只展示当代模型。只作用于**展示**（[`ProviderRegistry::catalog_entries_for_provider`]）—— [`ProviderRegistry::model_cache`] 本体始终是全量目录。
    pub catalog_limit: Option<usize>,
    /// 该 provider 的目录**过滤规则**（`None` = 不过滤，绝大多数端点）：决定一个条目能否留在目录里。厂商目录会把本仓打不通的模型混进来（MiMo 的语音模型、zen 的 `/responses`/`/messages`/`images` 模型），它们在 `/chat/completions` 上必然报错，故过滤**作用在目录进缓存之前** —— `/login` 的起始模型取目录第一条，只在展示层过滤的话登录后仍是那个用不了的模型。
    pub catalog_filter: Option<CatalogFilter>,
}

/// 目录的过滤规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogFilter {
    /// id 的 `-` 分段**精确等于**任一条即剔除（大小写不敏感，非子串包含）—— 用于「名字里就写着能力类型」的目录（MiMo 的 `asr`/`tts`）。
    ExcludeTokens(&'static [&'static str]),
    /// 只保留 `type == "chat"` 且 `api` 里带 `chat-completions` 的条目 —— 用于目录自报协议的网关（zen 有 `responses`/`messages`/`generate-content` 与图像/视频/语音模型，适配器只会打 `/chat/completions`）。
    ChatCompletions,
}

/// GLM 内置种子目录：`(模型 id, 上下文窗口 token)`，顺序即 `/login` 的起始模型，**兜底用** —— 通用端点的 `/v1/models` 能给出目录，编码套餐端点实测 404，故种子对 `glm-coding` 是必需。
const GLM_SEED_MODELS: &[(&str, usize)] = &[("glm-5.3", 1_000_000), ("glm-5.3-flash", 1_000_000)];

/// 小米 MiMo 的**目录排除词**：命中的条目不进目录。实测 `/v1/models` 把语音模型（`asr` / `tts` 系）排在**最前**，它们在 `/chat/completions` 上必然 400；`ultraspeed` 是用户明确禁用的模型。按能力类型排除而非白名单（白名单会误杀未来新增的 chat 模型），且词表**直接取适配器的常量** [`ys_model_openai_compat::compat::MIMO_EXCLUDED_TOKENS`] —— 目录过滤与模型级门控必须用**同一批**模型，两处各写一遍必然漂移。
const MIMO_EXCLUDED_TOKENS: &[&str] = ys_model_openai_compat::compat::MIMO_EXCLUDED_TOKENS;

/// `config.toml` 的 `[providers.<name>]` 里按 provider 存储的凭证。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthEntry {
    pub api_base: String,
    pub api_key: String,
    pub model: String,
}

/// provider 的 /v1/models endpoint 返回的 model。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ApiModel {
    pub id: String,
    #[serde(default)]
    pub owned_by: Option<String>,
    /// 厂商给的**展示名**（可选）。
    #[serde(default)]
    pub name: Option<String>,
    /// 厂商声明的**上下文窗口**（token 总容量 = 输入 + 输出；可选）：目录里报了就用它 —— 窗口的第一手来源（`Config::context_window_for` 的 ② 级），厂商不报（如 opencode-go 网关）才回退默认值。本仓统一的内部名字是 `context_window`，`alias` 把厂商的异名拼写（如智谱的 `context_length`）归一到本字段 —— 否则窗口永远读不到、一直回退兜底默认值（把 202752 当成 1M 会让该压缩时不压缩，直至上下文溢出）。
    #[serde(default, alias = "context_length")]
    pub context_window: Option<usize>,
    /// 条目类型（可选）：`chat` / `embedding` / `image` / `video` / `speech` / `transcription` / `realtime` / `decision`；没报的端点（如 go 网关）为 `None`。
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    /// 该模型可用的协议面（可选）：键即协议名（`chat-completions` / `responses` / `messages` / `embeddings` …）。
    #[serde(default)]
    pub api: Option<HashMap<String, serde_json::Value>>,
}

impl ApiModel {
    /// 该条目是否能在 OpenAI 兼容的 `/chat/completions` 上调用：`type` 与 `api` 都没报 ⇒ 无从判断，**放行**（go 网关与 custom 端点就是这样）。
    pub fn is_chat_completions(&self) -> bool {
        let type_ok = self.kind.as_deref().is_none_or(|k| k == "chat");
        let api_ok = self
            .api
            .as_ref()
            .is_none_or(|api| api.contains_key("chat-completions"));
        type_ok && api_ok
    }
}

/// `/v1/models` 目录缓存：`api_base → 该端点的模型目录`，由后台拉取任务产出、经信道送回 app 循环，经 [`ProviderRegistry::apply_model_cache`] 并入 [`ProviderRegistry::model_cache`]。
pub type ModelCache = HashMap<String, Vec<ApiModel>>;

/// 从 API 拉取 models 的结果；生产消费者是 [`ProviderRegistry::fetch_all`]（后台对每个已登录 provider 拉一次）与 `app_loop` 的 `/login`。失败一律**静默** —— 不写缓存，`/model` 候选就没有这一家的条目。
pub enum FetchModelsResult {
    Success(Vec<ApiModel>),
    /// 401 —— 凭证被拒
    AuthError(String),
    /// timeout / DNS / 非 2xx —— 端点没答上来
    NetworkError(String),
}

/// GET /v1/models 的响应。
#[derive(Debug, Deserialize)]
struct ModelsResponse {
    data: Vec<ApiModel>,
}

/// provider 名称到凭证的映射。
type AuthStore = HashMap<String, AuthEntry>;

pub struct ProviderRegistry {
    providers: Vec<ProviderInfo>,
    auth_store: AuthStore,
    /// `/v1/models` 拉取结果缓存（按 api_base 键）；由 [`ProviderRegistry::apply_model_cache`] 填充，此后 `view::build_view` 每回合从它读候选 —— **渲染路径一次 HTTP 都不发**。
    model_cache: ModelCache,
    /// auth 文件路径的覆盖项（测试用）。
    auth_override: Option<PathBuf>,
}

impl ProviderRegistry {
    /// 创建带内置 provider 的 registry：内置项登记**端点、方言、目录来源与展示上限**。**契约**：[`CatalogSource::Seed`] 的种子在构造时即写入 [`Self::model_cache`]（键同 `cache_key(api_base)`），故种子 provider 在**未登录、未发任何请求**时就有完整目录 —— 各查询方法无需为种子另开分支；种子条目没有 `owned_by` / 展示名，只有 `context_window`。
    pub fn new() -> Self {
        let providers = Self::builtin_providers();
        let mut reg = Self {
            providers,
            auth_store: HashMap::new(),
            model_cache: HashMap::new(),
            auth_override: None,
        };
        // 种子预热：构造期就把种子写进缓存，使拿不到目录的端点在登录/流式之前即有可用目录。
        reg.warm_seed_catalog();
        reg
    }

    /// 把内置 `CatalogSource::Seed` 目录写入缓存（键同 [`cache_key`]）。
    fn warm_seed_catalog(&mut self) {
        let seeds: Vec<(String, &'static [(&'static str, usize)])> = self
            .providers
            .iter()
            .filter_map(|p| match p.catalog {
                CatalogSource::Seed(seed) => Some((p.api_base.clone(), seed)),
                CatalogSource::Endpoint => None,
            })
            .collect();
        for (base, seed) in seeds {
            let models: Vec<ApiModel> = seed
                .iter()
                .map(|(id, window)| ApiModel {
                    id: (*id).to_string(),
                    owned_by: None,
                    name: None,
                    context_window: Some(*window),
                    kind: None,
                    api: None,
                })
                .collect();
            self.model_cache
                .insert(cache_key(&base).to_string(), models);
        }
    }

    /// 内置 provider 表：登记**端点、方言、目录来源与展示上限**，顺序即展示序。
    fn builtin_providers() -> Vec<ProviderInfo> {
        vec![
            ProviderInfo {
                name: "deepseek".into(),
                api_base: "https://api.deepseek.com".into(),
                compat: ProviderCompat::deepseek(),
                session_header: None,
                optional_api_key: false,
                catalog: CatalogSource::Endpoint,
                catalog_limit: None,
                catalog_filter: None,
            },
            ProviderInfo {
                name: "minimax".into(),
                api_base: "https://api.minimax.chat/v1".into(),
                compat: ProviderCompat::minimax(),
                session_header: None,
                optional_api_key: false,
                catalog: CatalogSource::Endpoint,
                catalog_limit: None,
                catalog_filter: None,
            },
            ProviderInfo {
                name: "opencode-go".into(),
                api_base: "https://opencode.ai/zen/go/v1".into(),
                compat: ProviderCompat::opencode_go(),
                session_header: Some(OPENCODE_SESSION_HEADER.into()),
                optional_api_key: false,
                catalog: CatalogSource::Endpoint,
                catalog_limit: None,
                catalog_filter: None,
            },
            ProviderInfo {
                name: "zen".into(),
                api_base: "https://opencode.ai/zen/v1".into(),
                compat: ProviderCompat::zen(),
                session_header: None,
                optional_api_key: false,
                catalog: CatalogSource::Endpoint,
                // 目录混着 `responses` / `messages` / `generate-content` 通道与图像/视频/语音模型，只留能在 `/chat/completions` 上叫的。
                catalog_limit: None,
                catalog_filter: Some(CatalogFilter::ChatCompletions),
            },
            ProviderInfo {
                name: "glm".into(),
                api_base: "https://open.bigmodel.cn/api/paas/v4".into(),
                compat: ProviderCompat::glm(),
                session_header: None,
                optional_api_key: false,
                catalog: CatalogSource::Seed(GLM_SEED_MODELS),
                // 服务端顺序当代在前，取前 3 条即是当代模型（`glm-5.3-flash` / `glm-5.3-flashx` / `glm-5.3`），第 4 条起已是上一代。
                catalog_limit: Some(3),
                catalog_filter: None,
            },
            ProviderInfo {
                name: "glm-coding".into(),
                api_base: "https://open.bigmodel.cn/api/coding/paas/v4".into(),
                compat: ProviderCompat::glm(),
                session_header: None,
                optional_api_key: false,
                catalog: CatalogSource::Seed(GLM_SEED_MODELS),
                // 同 `glm`：编码端点与通用端点同一套模型表。
                catalog_limit: Some(3),
                catalog_filter: None,
            },
            ProviderInfo {
                name: "mimo".into(),
                api_base: "https://api.xiaomimimo.com/v1".into(),
                compat: ProviderCompat::mimo(),
                session_header: None,
                optional_api_key: false,
                catalog: CatalogSource::Endpoint,
                // 过滤掉语音模型后只剩 3 条 chat 模型，故不设展示上限。
                catalog_limit: None,
                // 语音模型排在目录**最前**，且在 chat 端点上必然 400 ⇒ 必须过滤。
                catalog_filter: Some(CatalogFilter::ExcludeTokens(MIMO_EXCLUDED_TOKENS)),
            },
            ProviderInfo {
                name: "strata".into(),
                api_base: "http://127.0.0.1:8080/v1".into(),
                compat: ProviderCompat::strata(),
                session_header: None,
                // 本地服务默认不校验 key（`/health` 的 `api_key: false`）⇒ `/login` 允许留空。
                optional_api_key: true,
                catalog: CatalogSource::Endpoint,
                catalog_limit: None,
                catalog_filter: None,
            },
            ProviderInfo {
                name: "custom".into(),
                api_base: String::new(),
                compat: ProviderCompat::standard(),
                session_header: None,
                optional_api_key: false,
                catalog: CatalogSource::Endpoint,
                catalog_limit: None,
                catalog_filter: None,
            },
        ]
    }

    /// 该 provider 的内置种子目录（`None` = 只有端点目录可用）；`/login` 有种子就不发 `/v1/models` 请求，直接把种子当目录交给 `capabilities::login` —— 种子的角色是**兜底**（拿不到目录的端点只能靠它定起始模型）。
    pub fn seed_catalog(&self, provider_name: &str) -> Option<&'static [(&'static str, usize)]> {
        match self.find_provider(provider_name)?.catalog {
            CatalogSource::Seed(seed) => Some(seed),
            CatalogSource::Endpoint => None,
        }
    }

    /// 返回内置 provider 的引用。
    pub fn providers(&self) -> &[ProviderInfo] {
        &self.providers
    }

    /// 按名称查找 provider。
    pub fn find_provider(&self, name: &str) -> Option<&ProviderInfo> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// 返回 provider 名称对应的 compat，未知时返回 standard()。
    pub fn compat_for(&self, name: &str) -> ProviderCompat {
        self.find_provider(name)
            .map(|p| p.compat.clone())
            .unwrap_or_else(ProviderCompat::standard)
    }

    /// 当前会话要随**每个模型请求**发送的额外头。两条判定路径，前者优先：① **按 provider 名**（`/login` / `/model`，`provider` 有值）；② **按 api_base 等于某内置 provider 的 base**（给 env 直连用 —— 那条路径 `provider` 恒为 `None`）。头值是**进程级稳定**的 [`session_id`]（`/new` / `/resume` 复用同一个，网关侧差别只是路由与 prompt cache 亲和）。无要求的 provider 返回空 vec（绝大多数端点）。
    pub fn request_headers(
        &self,
        provider: Option<&str>,
        api_base: Option<&str>,
    ) -> Vec<(String, String)> {
        let header = provider
            .and_then(|name| self.find_provider(name))
            .and_then(|p| p.session_header.clone())
            .or_else(|| {
                let base = api_base?.trim_end_matches('/');
                self.providers
                    .iter()
                    .filter(|p| !p.api_base.is_empty())
                    .find(|p| p.api_base.trim_end_matches('/') == base)
                    .and_then(|p| p.session_header.clone())
            });
        match header {
            Some(name) => vec![(name, session_id())],
            None => Vec::new(),
        }
    }

    /// 设置凭证所在**配置文件**路径（`config.toml`；便于测试）。
    #[cfg(test)]
    pub(crate) fn set_auth_override(&mut self, path: PathBuf) {
        self.auth_override = Some(path);
    }

    /// 设置凭证所在配置文件路径（生产：`ConfigPaths::config`）。
    pub fn set_config_path(&mut self, path: PathBuf) {
        self.auth_override = Some(path);
    }

    /// 测试用：直接塞一份「启动期拉到的目录」，免去起本地 HTTP 服务。
    #[cfg(test)]
    pub(crate) fn seed_cached_models(&mut self, base: &str, ids: &[&str]) {
        self.seed_cached_catalog(
            base,
            &ids.iter()
                .map(|id| ApiModel {
                    id: (*id).into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                })
                .collect::<Vec<_>>(),
        );
    }

    /// 测试用：塞一份带窗口的目录（`context_window` 是 `/v1/models` 的第二手信息）。
    #[cfg(test)]
    pub(crate) fn seed_cached_catalog(&mut self, base: &str, models: &[ApiModel]) {
        self.model_cache
            .insert(cache_key(base).to_string(), models.to_vec());
    }

    /// 返回凭证所在配置文件路径（`config.toml`）。
    pub fn auth_path(&self) -> PathBuf {
        if let Some(ref p) = self.auth_override {
            return p.clone();
        }
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join(".yushan").join("config.toml")
    }

    /// 从配置文件读取 `[providers.*]`。文件不存在时什么都不做。
    pub fn load_auth(&mut self) {
        let path = self.auth_path();
        let raw = match std::fs::read_to_string(&path) {
            Ok(d) => d,
            Err(_) => return,
        };
        let Ok(doc) = ys_config::ConfigDocument::parse(&raw) else {
            crate::logging::log(&format!("failed to parse {}", path.display()));
            return;
        };
        let Some(providers) = doc.to_json().get("providers").cloned() else {
            return;
        };
        match serde_json::from_value::<AuthStore>(providers) {
            Ok(store) => self.auth_store = store,
            Err(e) => crate::logging::log(&format!("failed to parse [providers]: {e}")),
        }
    }

    /// 插入 provider 的凭证并持久化到配置文件。
    pub fn save_auth(&mut self, provider_name: &str, entry: &AuthEntry) -> Result<(), String> {
        self.auth_store
            .insert(provider_name.to_string(), entry.clone());
        self.write_auth(provider_name, Some(entry))
    }

    /// 移除 provider 的凭证并持久化到配置文件。
    pub fn remove_auth(&mut self, provider_name: &str) -> Result<(), String> {
        self.auth_store.remove(provider_name);
        self.write_auth(provider_name, None)
    }

    /// 查找 provider 的凭证。
    pub fn auth_for(&self, provider_name: &str) -> Option<&AuthEntry> {
        self.auth_store.get(provider_name)
    }

    /// 存有凭证（已登录）的 provider 名称，按注册顺序返回。
    pub fn logged_in_providers(&self) -> Vec<String> {
        self.providers
            .iter()
            .filter(|p| self.auth_store.contains_key(&p.name))
            .map(|p| p.name.clone())
            .collect()
    }

    /// 单键写 / 删 `[providers.<name>]`；注释与其它段原样保留，落盘 0600。
    fn write_auth(&self, provider_name: &str, entry: Option<&AuthEntry>) -> Result<(), String> {
        let path = self.auth_path();
        let mut doc = ys_config::ConfigDocument::load(&path);
        match entry {
            Some(entry) => {
                doc.set_nested_str("providers", provider_name, "api_base", &entry.api_base);
                doc.set_nested_str("providers", provider_name, "api_key", &entry.api_key);
                doc.set_nested_str("providers", provider_name, "model", &entry.model);
            }
            None => doc.remove_nested_table("providers", provider_name),
        }
        doc.save(&path)
    }

    /// 从 provider 的 /v1/models endpoint 拉取 models：**只在后台拉取任务里调用**（由 `main` 在 TUI 起屏**之后** `rt.spawn`），结果经 [`ProviderRegistry::apply_model_cache`] 写入缓存 —— 拉取本身绝不在 `build_view` 的调用栈上。
    pub async fn fetch_models(api_base: &str, api_key: &str) -> FetchModelsResult {
        let url = build_models_url(api_base);
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
        {
            Ok(c) => c,
            Err(e) => return FetchModelsResult::NetworkError(e.to_string()),
        };

        let resp = match client
            .get(&url)
            .header("Authorization", format!("Bearer {api_key}"))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => return FetchModelsResult::NetworkError(e.to_string()),
        };

        if resp.status().as_u16() == 401 {
            return FetchModelsResult::AuthError("API key rejected (401)".into());
        }
        if !resp.status().is_success() {
            return FetchModelsResult::NetworkError(format!("HTTP {}", resp.status()));
        }

        match resp.json::<ModelsResponse>().await {
            Ok(body) => FetchModelsResult::Success(body.data),
            Err(e) => FetchModelsResult::NetworkError(format!("parse error: {e}")),
        }
    }

    /// 需要拉 `/v1/models` 的 `(api_base, api_key)` 列表 —— 后台拉取的输入：**每个已登录 provider**（`api_base` 非空；`Seed` 也在内，真实目录才是模型名与窗口的第一手来源）与 **env 直连**（未被某个 auth 条目覆盖时）—— 后者的 `provider` 恒为 `None`，目录是它唯一的候选与窗口来源。输入在**起屏前**从 registry 摘出，任务因此不借用 registry。
    pub fn fetch_targets(&self, env_direct: Option<(String, String)>) -> Vec<(String, String)> {
        let mut targets: Vec<(String, String)> = self
            .providers
            .iter()
            .filter_map(|p| {
                self.auth_store
                    .get(&p.name)
                    .filter(|e| !e.api_base.is_empty())
                    .map(|e| (e.api_base.clone(), e.api_key.clone()))
            })
            .collect();
        if let Some((base, key)) = env_direct.filter(|(b, _)| !b.is_empty())
            && !targets
                .iter()
                .any(|(b, _)| cache_key(b) == cache_key(&base))
        {
            targets.push((base, key));
        }
        targets
    }

    /// 后台：对**每个已登录 provider** 拉一次 `/v1/models`，返回 `api_base → 目录`（成功且非空才收进结果）。**纯网络部分** —— 不触碰 `self`，故可在 TUI 起屏**之后** `rt.spawn`；各 provider **并发**拉（`JoinSet`），总耗时 ≈ 单次 5s 超时。**失败一律静默**（不写缓存，仅落日志）：模型名只有目录一个来源，网络问题不该让启动失败。
    pub async fn fetch_all(targets: Vec<(String, String)>) -> ModelCache {
        let mut cache: ModelCache = HashMap::new();
        let mut set = tokio::task::JoinSet::new();
        for (base, key) in targets {
            set.spawn(async move {
                let result = Self::fetch_models(&base, &key).await;
                (base, result)
            });
        }

        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((base, FetchModelsResult::Success(models))) => {
                    // 空目录视同失败：不写缓存，否则会多占一条无意义的记录。
                    if !models.is_empty() {
                        cache.insert(cache_key(&base).to_string(), models);
                    }
                }
                // 对用户静默，但**落日志** —— 否则「这家怎么一个候选都没有」无从排查。
                Ok((base, FetchModelsResult::AuthError(e))) => {
                    crate::logging::log(&format!("model refresh {base}: auth error: {e}"));
                }
                Ok((base, FetchModelsResult::NetworkError(e))) => {
                    crate::logging::log(&format!("model refresh {base}: network error: {e}"));
                }
                Err(e) => crate::logging::log(&format!("model refresh task failed: {e}")),
            }
        }
        cache
    }

    /// 把后台拉取到的目录并入缓存（键为 api_base）：唯一生产调用点是 app 循环（registry 的**唯一写者仍是 app 循环**，与 `build_view` 的读同线程），写入前按该 base 的规则过滤（[`ProviderInfo::catalog_filter`]）—— 缓存里不该出现用不了的模型。
    pub fn apply_model_cache(&mut self, cache: ModelCache) {
        for (base, models) in cache {
            let models = self.filter_catalog(&base, models);
            self.model_cache.insert(base, models);
        }
    }

    /// 该 base 的**目录过滤规则**（`None` = 不过滤）：按 `api_base` 反查 provider —— 目录缓存以 base 为键，而 provider 以名字索引。
    fn catalog_filter_for_base(&self, api_base: &str) -> Option<CatalogFilter> {
        let key = cache_key(api_base);
        self.providers
            .iter()
            .find(|p| !p.api_base.is_empty() && cache_key(&p.api_base) == key)
            .and_then(|p| p.catalog_filter)
    }

    /// 按该 base 的规则剔除目录条目（`None` 规则 ⇒ 原样返回）：**供「挑选起始模型」的路径使用**，过滤必须发生在「取第一条」**之前** —— 否则起始模型会是一个用不了的模型。
    pub fn filter_catalog(&self, api_base: &str, models: Vec<ApiModel>) -> Vec<ApiModel> {
        match self.catalog_filter_for_base(api_base) {
            None => models,
            Some(CatalogFilter::ExcludeTokens(tokens)) => models
                .into_iter()
                .filter(|m| !ys_model_openai_compat::compat::id_has_token(&m.id, tokens))
                .collect(),
            Some(CatalogFilter::ChatCompletions) => models
                .into_iter()
                .filter(ApiModel::is_chat_completions)
                .collect(),
        }
    }

    /// 同 [`Self::catalog_entries_for_provider`]，只要 id —— **仅测试用**（生产展示路径需保留厂商展示名）。
    #[cfg(test)]
    pub fn models_for_provider(&self, name: &str) -> Vec<String> {
        self.catalog_entries_for_provider(name)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// 该 provider 的展示用候选 `(id, 厂商展示名)`（未拉到 ⇒ 空），最多 `catalog_limit` 条；展示名未报则为 `None`。**只截断展示这条路径**：窗口查询与归属反查直接读全量 [`Self::model_cache`]，否则用户手敲一个不在前 N 条里的模型名时窗口会退回默认值，导致该压缩时不压缩。模型名只有目录一个来源，**不做静态回退**。
    pub fn catalog_entries_for_provider(&self, name: &str) -> Vec<(String, Option<String>)> {
        let base = self
            .auth_store
            .get(name)
            .map(|e| e.api_base.clone())
            .or_else(|| self.find_provider(name).map(|p| p.api_base.clone()));
        let limit = self.find_provider(name).and_then(|p| p.catalog_limit);
        let models = base
            .map(|base| self.catalog_entries_for_base(&base))
            .unwrap_or_default();
        match limit {
            Some(n) => models.into_iter().take(n).collect(),
            None => models,
        }
    }

    /// 同 [`Self::catalog_entries_for_base`]，只要 id —— **仅测试用**。
    #[cfg(test)]
    pub fn models_for_base(&self, api_base: &str) -> Vec<String> {
        self.catalog_entries_for_base(api_base)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// 某个 `api_base` 的展示用候选 `(id, 厂商展示名)`（env 直连没有 provider 名，按 base 取）；展示名未报则为 `None`。
    pub fn catalog_entries_for_base(&self, api_base: &str) -> Vec<(String, Option<String>)> {
        self.model_cache
            .get(cache_key(api_base))
            .map(|models| {
                models
                    .iter()
                    .map(|m| (m.id.clone(), m.name.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 目录里该 model 的上下文窗口（token），**窗口的第一手来源**（`Config::context_window_for` 的 ② 级）；目录里没有该 id 或该条目没报窗口 ⇒ `None`（调用方回退默认值）。
    pub fn catalog_context_window(&self, model: &str) -> Option<usize> {
        self.model_cache
            .values()
            .flatten()
            .find(|m| m.id == model)
            .and_then(|m| m.context_window)
    }

    /// 归属已知时**只读那一家**的目录取窗口；那家的条目没报窗口 ⇒ `None`（不回退到别家的同名 id）。
    pub fn catalog_context_window_in(&self, model: &str, provider: &str) -> Option<usize> {
        let base = self
            .auth_store
            .get(provider)
            .map(|e| e.api_base.clone())
            .or_else(|| self.find_provider(provider).map(|p| p.api_base.clone()))?;
        self.model_cache
            .get(cache_key(&base))
            .and_then(|models| models.iter().find(|m| m.id == model))
            .and_then(|m| m.context_window)
    }

    /// 拆限定名 `provider/model`：**仅当** `/` 前逐字命中已知 provider 名才拆，否则整串当模型 id（网关 id 本身可带 `/`）。
    pub fn split_qualified_model(&self, model: &str) -> Option<(String, String)> {
        let (prefix, rest) = model.split_once('/')?;
        if rest.is_empty() || self.find_provider(prefix).is_none() {
            return None;
        }
        Some((prefix.to_string(), rest.to_string()))
    }

    /// 把模型名解析到**已登录 provider**：限定名 ⇒ 前缀那家（未登录 ⇒ `Err`）；裸名 ⇒ 在已登录 provider 目录里查，
    /// 唯一命中 ⇒ 那家，多处命中 ⇒ `Err`，都查不到 ⇒ `Ok(None)`（调用方沿用当前 provider）。
    pub fn resolve_model_owner(&self, spec: &str) -> Result<Option<(String, String)>, String> {
        if let Some((provider, bare)) = self.split_qualified_model(spec) {
            if self.auth_store.contains_key(&provider) {
                return Ok(Some((provider, bare)));
            }
            return Err(format!(
                "provider `{provider}` 未登录（没有凭证）—— 先用 /login 登录，或换一家已登录的 provider"
            ));
        }
        let mut hits: Vec<String> = Vec::new();
        for p in &self.providers {
            let Some(entry) = self.auth_store.get(&p.name) else {
                continue;
            };
            let found = self
                .model_cache
                .get(cache_key(&entry.api_base))
                .is_some_and(|models| models.iter().any(|m| m.id == spec));
            if found {
                hits.push(p.name.clone());
            }
        }
        match hits.len() {
            0 => Ok(None),
            1 => Ok(Some((hits.remove(0), spec.to_string()))),
            _ => Err(format!(
                "模型名 `{spec}` 同时出现在已登录 provider 的目录里：{} —— 用 `provider/model` 限定名指明归属",
                hits.join(" / ")
            )),
        }
    }

    /// 哪个 provider 提供该 model —— 跨 provider 选模型时据此切端点（`capabilities::set_model`）。查不到返回 `None`（调用方**保持当前 provider 不变** —— 手敲的自定义模型名不该把端点带跑）。
    pub fn provider_for_model(&self, model: &str) -> Option<String> {
        for (base, models) in &self.model_cache {
            if models.iter().any(|m| m.id == model)
                && let Some(p) = self.providers.iter().find(|p| {
                    self.auth_store
                        .get(&p.name)
                        .is_some_and(|e| cache_key(&e.api_base) == cache_key(base))
                })
            {
                return Some(p.name.clone());
            }
        }
        None
    }
}

/// 目录缓存的键：抹掉尾斜杠，令 `https://x/v1` 与 `https://x/v1/` 命中同一条目。
fn cache_key(api_base: &str) -> &str {
    api_base.trim_end_matches('/')
}

/// provider 级窗口兜底（`provider 名 → 窗口`）：目录报不出窗口时用它；默认值 1M 对本地服务过于乐观（真实 128K）。
const PROVIDER_FALLBACK_WINDOWS: &[(&str, usize)] = &[("strata", 131_072)];

/// provider 级兜底窗口；未声明的 provider 返回 `None`（调用方回退全局默认值）。
pub fn provider_fallback_window(provider: &str) -> Option<usize> {
    PROVIDER_FALLBACK_WINDOWS
        .iter()
        .find(|(name, _)| *name == provider)
        .map(|(_, window)| *window)
}

/// 内置的 model → context window（token）兜底表：**只收录端点的 `/v1/models` 报不出窗口的模型**，是 ③ 级（目录报的值永远比这里新）。表中值**刻意不取兜底默认值**：若表里全是它，这一级就**测不出来**。MiniMax 其余模型**刻意未收录** —— 官方「训练 1M / 推理可达 4M」两条口径差 4 倍，API 实际放行哪个无法确证，宁可不填也不编造一个可能让上下文溢出的值（用户可写 `~/.yushan/config.json` 覆盖，或让端点自己在目录里报）。
const KNOWN_MODEL_WINDOWS: &[(&str, usize)] = &[
    ("MiniMax-M3", 1_000_000),
    ("MiniMax-M2.7", 204_800),
    ("mimo-v2.6-pro", 1_048_576),
    ("mimo-v2.6-flash", 1_048_576),
];

/// 查兜底表。未知 model 返回 `None`（调用方回退默认值）；生产调用点是 `Config::context_window_for` 的 ③ 级。
pub fn builtin_context_window(model: &str) -> Option<usize> {
    KNOWN_MODEL_WINDOWS
        .iter()
        .find(|(name, _)| *name == model)
        .map(|(_, window)| *window)
}

/// 网关侧的会话 id：`ys-<pid>-<启动秒>_<纳秒>`，**每进程生成一次** —— 模型的构造点（`Config::build_model`）拿不到 `Wiring` 里的会话 id，而网关只要求「一段对话内稳定」，故进程内固定即可；pid + 启动时刻保证不同进程不撞。
pub fn session_id() -> String {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let d = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        format!(
            "ys-{}-{}_{:09}",
            std::process::id(),
            d.as_secs(),
            d.subsec_nanos()
        )
    })
    .clone()
}

/// 构建 /v1/models endpoint 的 URL：base 已以 "/v1" 或 "/v1/" 结尾则追加 "/models"，否则追加 "/v1/models"。
pub fn build_models_url(api_base: &str) -> String {
    let base = api_base.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yushan_test_{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_auth_roundtrip() {
        let dir = temp_dir("auth_roundtrip");
        let auth_path = dir.join("config.toml");

        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(auth_path.clone());

        let entry = AuthEntry {
            api_base: "https://api.deepseek.com".into(),
            api_key: "sk-test-key".into(),
            model: "deepseek-chat".into(),
        };
        reg.save_auth("deepseek", &entry).unwrap();

        // 创建新 registry 并从磁盘加载
        let mut reg2 = ProviderRegistry::new();
        reg2.set_auth_override(auth_path);
        reg2.load_auth();

        assert_eq!(reg2.auth_for("deepseek"), Some(&entry));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_auth_remove() {
        let dir = temp_dir("auth_remove");
        let auth_path = dir.join("config.toml");

        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(auth_path.clone());

        let entry1 = AuthEntry {
            api_base: "https://api.deepseek.com".into(),
            api_key: "sk-ds".into(),
            model: "deepseek-chat".into(),
        };
        let entry2 = AuthEntry {
            api_base: "https://api.minimax.chat/v1".into(),
            api_key: "sk-mm".into(),
            model: "MiniMax-Text-01".into(),
        };

        reg.save_auth("deepseek", &entry1).unwrap();
        reg.save_auth("minimax", &entry2).unwrap();
        reg.remove_auth("deepseek").unwrap();

        // 重新加载并验证
        let mut reg2 = ProviderRegistry::new();
        reg2.set_auth_override(auth_path);
        reg2.load_auth();

        assert_eq!(reg2.auth_for("deepseek"), None);
        assert_eq!(reg2.auth_for("minimax"), Some(&entry2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_compat_mapping() {
        let reg = ProviderRegistry::new();

        let ds = reg.compat_for("deepseek");
        assert!(ds.has_reasoning_content);
        assert!(!ds.tool_calls_as_text);
        assert!(ds.supports_stream_usage);

        let mm = reg.compat_for("minimax");
        assert!(!mm.has_reasoning_content);
        assert!(mm.tool_calls_as_text);
        assert!(!mm.supports_stream_usage);

        let custom = reg.compat_for("custom");
        assert!(!custom.has_reasoning_content);
        assert!(!custom.tool_calls_as_text);
        // standard() 默认开启流式 usage：若默认关闭则 token 统计恒为 0。
        assert!(custom.supports_stream_usage);

        // 未知 provider 同样回退到 standard() → 默认开启。
        let unknown = reg.compat_for("nonexistent");
        assert!(!unknown.has_reasoning_content);
        assert!(!unknown.tool_calls_as_text);
        assert!(unknown.supports_stream_usage);
    }

    #[test]
    fn test_fetch_models_url() {
        assert_eq!(
            build_models_url("https://api.deepseek.com"),
            "https://api.deepseek.com/v1/models"
        );
        assert_eq!(
            build_models_url("https://api.deepseek.com/v1"),
            "https://api.deepseek.com/v1/models"
        );
        assert_eq!(
            build_models_url("https://api.deepseek.com/v1/"),
            "https://api.deepseek.com/v1/models"
        );
        assert_eq!(
            build_models_url("https://api.deepseek.com/"),
            "https://api.deepseek.com/v1/models"
        );
        assert_eq!(
            build_models_url("https://custom.example.com/api"),
            "https://custom.example.com/api/v1/models"
        );
    }

    /// opencode-go 的内置元数据：网关 base 与会话头（**模型名不在这里** —— 它只来自网关的 `/v1/models`）。
    #[test]
    fn test_opencode_go_provider_metadata() {
        let reg = ProviderRegistry::new();
        let provider = reg.find_provider("opencode-go").expect("已注册");
        assert_eq!(provider.api_base, "https://opencode.ai/zen/go/v1");
        assert_eq!(
            provider.session_header.as_deref(),
            Some(OPENCODE_SESSION_HEADER)
        );
        // 路由与 prompt cache 亲和都靠 `reasoning_content` 方言解析思考增量。
        assert!(reg.compat_for("opencode-go").has_reasoning_content);
    }

    /// zen 的内置元数据：与 `opencode-go` 同一家族的另一面（base 少 `/go`），**无会话头**（实测带 key 不带会话头不再返 400），且目录必须过滤到 `chat-completions` 那批。
    #[test]
    fn test_zen_provider_metadata() {
        let reg = ProviderRegistry::new();
        let provider = reg.find_provider("zen").expect("已注册");
        assert_eq!(provider.api_base, "https://opencode.ai/zen/v1");
        assert_eq!(
            provider.session_header, None,
            "zen 不要求 `x-opencode-session`（与 go 的区别）"
        );
        assert_eq!(
            provider.catalog_filter,
            Some(CatalogFilter::ChatCompletions),
            "目录里混着 responses / messages / 图像 / 视频 / 语音"
        );
        assert!(reg.seed_catalog("zen").is_none());
        let compat = reg.compat_for("zen");
        assert!(compat.has_reasoning_content);
        assert!(compat.supports_reasoning_effort);
        assert_eq!(
            build_models_url(&provider.api_base),
            "https://opencode.ai/zen/v1/models"
        );
    }

    /// zen 的目录过滤：只留 `type == chat` 且带 `chat-completions` 的条目；没报 `type`/`api` 的端点（go / custom）**原样放行**。
    #[test]
    fn test_zen_catalog_keeps_only_chat_completions() {
        let mut reg = ProviderRegistry::new();
        let base = "https://opencode.ai/zen/v1";
        let models: Vec<ApiModel> = serde_json::from_str(
            r#"[
                {"id":"hy4-flash-free","type":"chat","api":{"chat-completions":{}}},
                {"id":"claude-sonnet-5-5","type":"chat","api":{"messages":{}}},
                {"id":"gemini-4-argon","type":"chat","api":{"generate-content":{},"interactions":{}}},
                {"id":"gpt-image-2.5-sunburst","type":"image","api":{"images":{}}},
                {"id":"text-embedding-3-small","type":"embedding","api":{"embeddings":{}}},
                {"id":"big-pickle","type":"chat","api":{}}
            ]"#,
        )
        .expect("zen 目录形状必须可解析");
        reg.apply_model_cache(HashMap::from([(base.to_string(), models)]));

        assert_eq!(
            reg.models_for_base(base),
            vec!["hy4-flash-free".to_string()],
            "只留能走 /chat/completions 的那批"
        );
    }

    /// 过滤必须发生在「取第一条」**之前**：zen 目录第一条不在 chat-completions 上时，起始模型不能是它。
    #[test]
    fn test_zen_filter_runs_before_picking_the_first_model() {
        let reg = ProviderRegistry::new();
        let base = "https://opencode.ai/zen/v1";
        let raw: Vec<ApiModel> = serde_json::from_str(
            r#"[
                {"id":"claude-sonnet-5-5","type":"chat","api":{"messages":{}}},
                {"id":"hy4-flash-free","type":"chat","api":{"chat-completions":{}}}
            ]"#,
        )
        .unwrap();
        assert_eq!(
            reg.filter_catalog(base, raw).first().map(|m| m.id.as_str()),
            Some("hy4-flash-free")
        );
    }

    /// 没报 `type` / `api` 的目录（go 网关、custom、种子）**不受** chat-completions 规则影响。
    #[test]
    fn test_chat_completions_filter_leaves_other_providers_alone() {
        let mut reg = ProviderRegistry::new();
        let base = "https://opencode.ai/zen/go/v1";
        reg.apply_model_cache(HashMap::from([(
            base.to_string(),
            vec![ApiModel {
                id: "glm-5.3".into(),
                owned_by: None,
                name: None,
                context_window: None,
                kind: None,
                api: None,
            }],
        )]));
        assert_eq!(reg.models_for_base(base), vec!["glm-5.3".to_string()]);
    }

    /// strata 的内置元数据：本地服务，base 带 `/v1`（适配器直接拼 `/chat/completions`），无会话头。
    #[test]
    fn test_strata_provider_metadata() {
        let reg = ProviderRegistry::new();
        let provider = reg.find_provider("strata").expect("已注册");
        assert_eq!(provider.api_base, "http://127.0.0.1:8080/v1");
        assert_eq!(provider.session_header, None);
        // 本地服务的目录接口能报出模型与窗口，故不需要种子兜底。
        assert!(reg.seed_catalog("strata").is_none());
        let compat = reg.compat_for("strata");
        assert!(compat.has_reasoning_content);
        assert!(compat.supports_reasoning_effort);
        assert_eq!(
            build_models_url(&provider.api_base),
            "http://127.0.0.1:8080/v1/models"
        );
    }

    /// 按 provider 名给出会话头（`/login` / `/model` 那条路径）。
    #[test]
    fn test_request_headers_by_provider_name() {
        let reg = ProviderRegistry::new();
        let headers = reg.request_headers(Some("opencode-go"), None);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, OPENCODE_SESSION_HEADER);
        assert!(!headers[0].1.is_empty(), "网关拒绝空会话 id");

        // 其余内置 provider 无此要求。
        assert!(reg.request_headers(Some("deepseek"), None).is_empty());
        assert!(reg.request_headers(Some("custom"), None).is_empty());
        assert!(reg.request_headers(None, None).is_empty());
    }

    /// 无 provider 归属（直填 `api_base`）时 `provider` 恒为 `None`：会话头必须能**只凭 api_base** 得出，否则那条路径每次请求都 400。
    #[test]
    fn test_request_headers_by_api_base_for_env_path() {
        let reg = ProviderRegistry::new();
        let headers = reg.request_headers(None, Some("https://opencode.ai/zen/go/v1"));
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, OPENCODE_SESSION_HEADER);

        // 尾斜杠不影响匹配。
        assert_eq!(
            reg.request_headers(None, Some("https://opencode.ai/zen/go/v1/"))
                .len(),
            1
        );
        // 别的 base 一律不加头。
        assert!(
            reg.request_headers(None, Some("https://api.deepseek.com"))
                .is_empty()
        );
        assert!(
            reg.request_headers(None, Some("https://example.com/v1"))
                .is_empty()
        );
    }

    /// 会话 id 在进程内**稳定**：否则网关侧每次请求都是新会话（丢掉路由与缓存亲和）。
    #[test]
    fn test_session_id_is_process_stable() {
        assert_eq!(session_id(), session_id());
        assert!(session_id().starts_with("ys-"));
    }

    /// provider 级兜底表：只覆盖本地服务，且不得溢出到其他 provider。
    #[test]
    fn test_provider_fallback_window_only_for_local_service() {
        assert_eq!(provider_fallback_window("strata"), Some(131_072));
        // 云端 provider 的窗口由目录自报，不得在此写死一个可能过时的值。
        for name in ["deepseek", "glm", "glm-coding", "mimo", "minimax", "custom"] {
            assert_eq!(
                provider_fallback_window(name),
                None,
                "{name} 不该有兜底窗口"
            );
        }
        assert_eq!(provider_fallback_window("unknown"), None);
    }

    /// 兜底表只覆盖**目录报不出窗口**的模型；DeepSeek 的窗口由目录自己报，表里**不该**再有它的名字。
    #[test]
    fn test_builtin_context_window_known() {
        assert_eq!(builtin_context_window("MiniMax-M3"), Some(1_000_000));
        assert_eq!(builtin_context_window("MiniMax-M2.7"), Some(204_800));
        assert_eq!(builtin_context_window("deepseek-chat"), None);
        assert_eq!(builtin_context_window("deepseek-flash"), None);
    }

    /// 未知 model → `None`（由调用方回退默认值）；`MiniMax-Text-01` **刻意不收录**（见 `Context_WINDOW_FALLBACKS` 注释）。
    #[test]
    fn test_builtin_context_window_unknown_is_none() {
        assert_eq!(builtin_context_window("MiniMax-Text-01"), None);
        assert_eq!(builtin_context_window("my-1m-model"), None);
        assert_eq!(builtin_context_window(""), None);
        // 精确匹配：不做大小写折叠 / 前缀匹配
        assert_eq!(builtin_context_window("DeepSeek-Chat"), None);
        assert_eq!(builtin_context_window("deepseek-chat-v3"), None);
    }

    #[test]
    fn test_auth_load_nonexistent() {
        let dir = temp_dir("auth_nonexistent");
        let auth_path = dir.join("nonexistent_config.toml");

        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(auth_path);
        reg.load_auth(); // 不应 panic 或报错

        assert!(reg.auth_for("deepseek").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_save_auth_sets_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("auth_permissions");
        let auth_path = dir.join("config.toml");

        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(auth_path.clone());

        let entry = AuthEntry {
            api_base: "https://api.deepseek.com".into(),
            api_key: "sk-test-perms".into(),
            model: "deepseek-chat".into(),
        };
        reg.save_auth("deepseek", &entry).unwrap();

        let metadata = std::fs::metadata(&auth_path).unwrap();
        let mode = metadata.permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "config.toml should have 0600 permissions, got {:#o}",
            mode & 0o777
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `models_for_provider`：**只**返回拉到的目录，未拉到就是空 —— 没有静态回退。
    #[test]
    fn test_models_for_provider_is_catalog_only() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));

        // 未拉取 → 空。写死的名字不再充数（它们端点可能早就不认了）。
        assert!(reg.models_for_provider("deepseek").is_empty());
        assert!(reg.models_for_provider("minimax").is_empty());

        // 拉到了目录 → 按 auth 条目的 base 取回该 provider 的目录
        reg.seed_cached_models("https://api.deepseek.com", &["deepseek-flash"]);
        assert_eq!(
            reg.models_for_provider("deepseek"),
            vec!["deepseek-flash".to_string()]
        );
        // 目录不跨 provider 串味
        assert!(reg.models_for_provider("minimax").is_empty());

        // 尾斜杠不影响命中（缓存键抹尾斜杠）
        assert_eq!(
            reg.models_for_base("https://api.deepseek.com/"),
            vec!["deepseek-flash".to_string()]
        );
    }

    /// `resolve_model_owner`：限定名 ⇒ 前缀那家（须已登录）；裸名 ⇒ 只在**已登录 provider** 的目录里查（唯一 ⇒ 那家，歧义 ⇒ Err，未查 ⇒ None）。
    #[test]
    fn test_resolve_model_owner_qualified_and_catalog() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));
        reg.auth_store.insert(
            "deepseek".into(),
            AuthEntry {
                api_base: "https://api.deepseek.com".into(),
                api_key: "sk-ds".into(),
                model: "deepseek-flash".into(),
            },
        );
        reg.auth_store.insert(
            "minimax".into(),
            AuthEntry {
                api_base: "https://api.minimax.chat/v1".into(),
                api_key: "sk-mm".into(),
                model: "MiniMax-M3".into(),
            },
        );
        reg.seed_cached_models("https://api.deepseek.com", &["shared-id", "deepseek-flash"]);
        reg.seed_cached_models("https://api.minimax.chat/v1", &["shared-id", "MiniMax-M3"]);

        // 限定名：即使目录里没这个名字也按前缀那家（已登录）解析。
        assert_eq!(
            reg.resolve_model_owner("minimax/deepseek-flash").unwrap(),
            Some(("minimax".to_string(), "deepseek-flash".to_string())),
            "限定名必须以前缀为准，不参考目录"
        );

        // 裸名在已登录 provider 目录里唯一命中 ⇒ 那家。
        assert_eq!(
            reg.resolve_model_owner("MiniMax-M3").unwrap(),
            Some(("minimax".to_string(), "MiniMax-M3".to_string()))
        );

        // 同名 id 在两个已登录 provider 目录里 ⇒ 歧义 Err（不静默挑一家）。
        let err = reg
            .resolve_model_owner("shared-id")
            .expect_err("同名跨 provider 必须 Err");
        assert!(err.contains("shared-id"), "{err}");
        assert!(err.contains("deepseek") && err.contains("minimax"), "{err}");

        // 目录里都没有的裸名 ⇒ None（调用方沿用当前 provider）。
        assert_eq!(reg.resolve_model_owner("my-local-model").unwrap(), None);
    }

    /// 限定名的 provider 前缀已登录 / 未知两路：未登记录 Err（不静默回退到当前 provider）；未知前缀则当夸模型 id 不拆。
    #[test]
    fn test_resolve_model_owner_qualified_requires_login() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));
        reg.auth_store.insert(
            "deepseek".into(),
            AuthEntry {
                api_base: "https://api.deepseek.com".into(),
                api_key: "sk-ds".into(),
                model: "deepseek-flash".into(),
            },
        );

        let err = reg
            .resolve_model_owner("minimax/MiniMax-M3")
            .expect_err("未登录的 provider 前缀必须 Err");
        assert!(err.contains("未登录"), "{err}");
        assert!(err.contains("minimax"), "{err}");

        // 网关那种 `vendor/model` 形态的 id：前缀不是已知 provider ⇒ 整串当名。
        assert_eq!(reg.resolve_model_owner("vendor/model").unwrap(), None);
        assert_eq!(
            reg.resolve_model_owner("deepseek/vendor/model").unwrap(),
            Some(("deepseek".to_string(), "vendor/model".to_string())),
            "只拆第一个 `/`（前缀命中已知 provider）"
        );
    }

    /// `catalog_context_window_in`：归属已知时只读那家目录，不借同名 id 在另一家的窗口。
    #[test]
    fn test_catalog_context_window_in_is_scoped_to_owner() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));
        for (name, base) in [
            ("deepseek", "https://api.deepseek.com"),
            ("minimax", "https://api.minimax.chat/v1"),
        ] {
            reg.auth_store.insert(
                name.into(),
                AuthEntry {
                    api_base: base.into(),
                    api_key: "sk".into(),
                    model: "m".into(),
                },
            );
        }
        reg.seed_cached_catalog(
            "https://api.deepseek.com",
            &[ApiModel {
                id: "shared-id".into(),
                owned_by: None,
                name: None,
                context_window: Some(128_000),
                kind: None,
                api: None,
            }],
        );
        reg.seed_cached_catalog(
            "https://api.minimax.chat/v1",
            &[ApiModel {
                id: "shared-id".into(),
                owned_by: None,
                name: None,
                context_window: Some(1_000_000),
                kind: None,
                api: None,
            }],
        );

        assert_eq!(
            reg.catalog_context_window_in("shared-id", "deepseek"),
            Some(128_000)
        );
        assert_eq!(
            reg.catalog_context_window_in("shared-id", "minimax"),
            Some(1_000_000),
            "同名 id 在归属那家取自己的窗口，不交叉借值"
        );
        assert_eq!(
            reg.catalog_context_window_in("other", "deepseek"),
            None,
            "归属那家没有该 id ⇒ None（不回退到别家同名）"
        );
    }

    /// `provider_for_model`：只认目录（经 auth 条目把 base 绑回 provider）；查不到 → `None`（调用方保持当前 provider，不猜端点）。
    #[test]
    fn test_provider_for_model_resolves_from_catalog() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));

        assert_eq!(
            reg.provider_for_model("deepseek-chat"),
            None,
            "没有目录 ⇒ None"
        );
        assert_eq!(reg.provider_for_model("gpt-4o"), None);

        reg.auth_store.insert(
            "minimax".into(),
            AuthEntry {
                api_base: "https://api.minimax.chat/v1".into(),
                api_key: "sk-mm".into(),
                model: "MiniMax-M3".into(),
            },
        );
        reg.seed_cached_models("https://api.minimax.chat/v1", &["MiniMax-M3"]);
        assert_eq!(
            reg.provider_for_model("MiniMax-M3").as_deref(),
            Some("minimax"),
            "目录里的模型应能反查到 provider"
        );
        // 尾斜杠经缓存键归一化，不影响反查
        reg.auth_store.get_mut("minimax").unwrap().api_base = "https://api.minimax.chat/v1/".into();
        assert_eq!(
            reg.provider_for_model("MiniMax-M3").as_deref(),
            Some("minimax")
        );
    }

    /// `catalog_context_window`：窗口取自目录里厂商自己报的值；没报 / 没这个 id ⇒ None。
    #[test]
    fn test_catalog_context_window() {
        let mut reg = ProviderRegistry::new();
        reg.seed_cached_catalog(
            "https://api.deepseek.com",
            &[
                ApiModel {
                    id: "deepseek-flash".into(),
                    owned_by: Some("deepseek".into()),
                    name: Some("DeepSeek-V4.1-Flash".into()),
                    context_window: Some(1_048_576),
                    kind: None,
                    api: None,
                },
                ApiModel {
                    id: "no-window".into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                },
            ],
        );
        assert_eq!(
            reg.catalog_context_window("deepseek-flash"),
            Some(1_048_576)
        );
        assert_eq!(reg.catalog_context_window("no-window"), None);
        assert_eq!(reg.catalog_context_window("not-in-catalog"), None);
    }

    /// 真实的智谱 `/v1/models` 形状：窗口字段名是 `context_length`（与 `id` 同级），靠 `alias` 归一到 `context_window` 字段。
    #[test]
    fn test_api_model_reads_context_length_alias() {
        let body = r#"{"object":"list","data":[
            {"id":"glm-5.3","name":"GLM-5.3","context_length":1048576,"max_output_length":131072},
            {"id":"glm-5.3-flash","context_length":1048576},
            {"id":"canonical-spelling","context_window":4096},
            {"id":"no-window","created":1700000000}
        ]}"#;
        let parsed: ModelsResponse =
            serde_json::from_str(body).expect("真实目录形状必须可解析（含未知字段）");
        let windows: Vec<Option<usize>> = parsed.data.iter().map(|m| m.context_window).collect();
        assert_eq!(
            windows,
            vec![Some(1_048_576), Some(1_048_576), Some(4096), None],
            "context_length 与 context_window 两种拼写归一，未报窗口 ⇒ None"
        );
    }

    /// 展示上限**只**作用于 `/model` 候选，且**保持服务端顺序**；缓存本体仍是全量，所以不在候选里的条目手敲时仍能查到自己的窗口。
    #[test]
    fn test_catalog_limit_truncates_display_only() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));

        let catalog: Vec<(&str, usize)> = vec![
            ("glm-5.3-flash", 1_048_576),
            ("glm-5.3-flashx", 1_048_576),
            ("glm-5.3", 1_048_576),
            // 更靠后的条目：不进展示候选，但手敲时窗口仍可查。
            ("glm-alias-a", 202_752),
            ("glm-alias-b", 65_536),
        ];
        reg.seed_cached_catalog(
            "https://open.bigmodel.cn/api/paas/v4",
            &catalog
                .iter()
                .map(|(id, window)| ApiModel {
                    id: (*id).into(),
                    owned_by: None,
                    name: None,
                    context_window: Some(*window),
                    kind: None,
                    api: None,
                })
                .collect::<Vec<_>>(),
        );

        assert_eq!(
            reg.models_for_provider("glm"),
            vec![
                "glm-5.3-flash".to_string(),
                "glm-5.3-flashx".to_string(),
                "glm-5.3".to_string(),
            ],
            "取服务端顺序的前 3 条 —— 不重排、不按字母序"
        );

        // 截断只影响展示：后面的条目不在候选里，但窗口仍可查。
        assert_eq!(
            reg.models_for_base("https://open.bigmodel.cn/api/paas/v4")
                .len(),
            5,
            "缓存本体仍是全量目录 —— 截断只发生在 models_for_provider 这一层"
        );
        assert_eq!(
            reg.catalog_context_window("glm-alias-a"),
            Some(202_752),
            "窗口查询走全量目录，否则 202752 会被当成兜底 1M"
        );
        assert_eq!(reg.catalog_context_window("glm-alias-b"), Some(65_536));
    }

    /// `catalog_entries_for_provider` 保留目录里的展示名，并沿用 `catalog_limit`；`models_for_provider` 仍是纯 id。
    #[test]
    fn test_catalog_entries_keep_display_name_and_limit() {
        let mut reg = ProviderRegistry::new();
        reg.seed_cached_catalog(
            "https://opencode.ai/zen/go/v1",
            &[
                ApiModel {
                    id: "hy4-flash".into(),
                    owned_by: None,
                    name: Some("Hy4.1 flash".into()),
                    context_window: None,
                    kind: None,
                    api: None,
                },
                ApiModel {
                    id: "hy4".into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                },
            ],
        );
        assert_eq!(
            reg.catalog_entries_for_provider("opencode-go"),
            vec![
                ("hy4-flash".into(), Some("Hy4.1 flash".into())),
                ("hy4".into(), None),
            ]
        );
        assert_eq!(
            reg.models_for_provider("opencode-go"),
            vec!["hy4-flash".to_string(), "hy4".to_string()]
        );
        assert_eq!(
            reg.catalog_entries_for_provider("glm").len(),
            reg.models_for_provider("glm").len(),
            "展示上限仍生效"
        );
    }

    /// `catalog_limit` 为 `None` 的 provider 全量返回：展示上限是**按 provider 的元数据**，不是全局行为。
    #[test]
    fn test_no_catalog_limit_returns_full_catalog() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));
        assert_eq!(
            reg.find_provider("deepseek").expect("已注册").catalog_limit,
            None
        );

        let ids: Vec<String> = (0..6).map(|i| format!("deepseek-m{i}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        reg.seed_cached_models("https://api.deepseek.com", &refs);
        assert_eq!(reg.models_for_provider("deepseek"), ids, "无上限 ⇒ 不截断");

        // 两个 GLM provider 都有上限，且上限相同。
        assert_eq!(
            reg.find_provider("glm").expect("已注册").catalog_limit,
            Some(3)
        );
        assert_eq!(
            reg.find_provider("glm-coding")
                .expect("已注册")
                .catalog_limit,
            Some(3)
        );
    }

    /// `fetch_targets`：已登录 provider + **env 直连**端点；env 的 base 已被某个 auth 条目覆盖时**不重复**（同一端点只拉一次）。
    #[test]
    fn test_fetch_targets_includes_env_direct_without_duplicating() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));
        assert!(reg.fetch_targets(None).is_empty());

        // env 直连：registry 里没有它的名字，也要拉 —— 否则那条路径的 `/model` 无候选。
        let env = Some(("https://api.deepseek.com".to_string(), "sk-env".to_string()));
        assert_eq!(
            reg.fetch_targets(env.clone()),
            vec![("https://api.deepseek.com".to_string(), "sk-env".to_string())]
        );

        // 同一 base 已有 auth 条目（尾斜杠视为同一个端点）⇒ 不再重复拉。
        reg.auth_store.insert(
            "deepseek".to_string(),
            AuthEntry {
                api_base: "https://api.deepseek.com/".into(),
                api_key: "sk-auth".into(),
                model: "deepseek-flash".into(),
            },
        );
        let targets = reg.fetch_targets(env);
        assert_eq!(targets.len(), 1, "{targets:?}");
        assert_eq!(targets[0].1, "sk-auth", "auth 条目的凭证优先");
    }

    /// 两个 GLM 端点的内置元数据：base、方言与「无会话头」；两端点的 API key **不通用**，故它们是两个独立 provider —— 各自登录、各自持凭证。
    #[test]
    fn test_glm_provider_metadata() {
        let reg = ProviderRegistry::new();

        let glm = reg.find_provider("glm").expect("glm 已注册");
        assert_eq!(
            glm.api_base, "https://open.bigmodel.cn/api/paas/v4",
            "通用端点的 base 决定请求 URL 与目录缓存键"
        );
        assert!(
            glm.compat.has_reasoning_content,
            "思考增量走 reasoning_content"
        );
        assert!(
            glm.compat.supports_reasoning_effort,
            "端点接受顶层 reasoning_effort（可用档位另由方言门控）"
        );
        assert_eq!(glm.session_header, None, "GLM 不要求会话头");

        let coding = reg.find_provider("glm-coding").expect("glm-coding 已注册");
        assert_eq!(
            coding.api_base, "https://open.bigmodel.cn/api/coding/paas/v4",
            "编码端点是另一个 base，混用会让编码套餐的 key 发到通用端点"
        );
        assert!(coding.compat.has_reasoning_content);
        assert!(coding.compat.supports_reasoning_effort);
        assert_eq!(coding.session_header, None);
    }

    /// MiMo 的内置元数据：base、方言与「无会话头」；思考走 `reasoning_content`，端点接受顶层 `reasoning_effort`。
    #[test]
    fn test_mimo_provider_metadata() {
        let reg = ProviderRegistry::new();

        let mimo = reg.find_provider("mimo").expect("mimo 已注册");
        assert_eq!(
            mimo.api_base, "https://api.xiaomimimo.com/v1",
            "base 决定请求 URL 与目录缓存键"
        );
        assert!(
            mimo.compat.has_reasoning_content,
            "思考增量走 reasoning_content"
        );
        assert!(
            mimo.compat.supports_reasoning_effort,
            "端点接受顶层 reasoning_effort（可用档位另由方言门控）"
        );
        assert!(!mimo.compat.tool_calls_as_text);
        assert_eq!(mimo.session_header, None, "MiMo 不要求会话头");
        assert_eq!(
            mimo.catalog_limit, None,
            "过滤后只剩 chat 模型，不需要展示上限"
        );
    }

    /// **目录过滤**：语音模型与用户禁用的模型不得进目录（它们在 chat 端点上必然 400）。
    #[test]
    fn test_mimo_catalog_excludes_unusable_models() {
        let mut reg = ProviderRegistry::new();
        let base = "https://api.xiaomimimo.com/v1";
        reg.apply_model_cache(HashMap::from([(
            base.to_string(),
            vec![
                ApiModel {
                    id: "mimo-v2.5-asr".into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                },
                ApiModel {
                    id: "mimo-v2.5-tts".into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                },
                ApiModel {
                    id: "mimo-v2.5-tts-voiceclone".into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                },
                ApiModel {
                    id: "mimo-v2.5-tts-voicedesign".into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                },
                ApiModel {
                    id: "mimo-v2.6-flash".into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                },
                ApiModel {
                    id: "mimo-v2.6-pro".into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                },
                ApiModel {
                    id: "mimo-v2.6-pro-ultraspeed".into(),
                    owned_by: None,
                    name: None,
                    context_window: None,
                    kind: None,
                    api: None,
                },
            ],
        )]));

        let models = reg.models_for_base(base);
        assert_eq!(
            models,
            vec!["mimo-v2.6-flash".to_string(), "mimo-v2.6-pro".to_string()],
            "语音模型与禁用的 ultraspeed 都不进目录：{models:?}"
        );
    }

    /// **过滤发生在「取第一条」之前** —— 否则 `/login` 的起始模型会是一个用不了的模型。
    #[test]
    fn test_mimo_filter_runs_before_picking_the_first_model() {
        let reg = ProviderRegistry::new();
        let base = "https://api.xiaomimimo.com/v1";
        let raw = vec![
            ApiModel {
                id: "mimo-v2.5-asr".into(),
                owned_by: None,
                name: None,
                context_window: None,
                kind: None,
                api: None,
            },
            ApiModel {
                id: "mimo-v2.6-pro".into(),
                owned_by: None,
                name: None,
                context_window: None,
                kind: None,
                api: None,
            },
        ];
        let filtered = reg.filter_catalog(base, raw);
        assert_eq!(
            filtered.first().map(|m| m.id.as_str()),
            Some("mimo-v2.6-pro"),
            "起始模型必须是过滤后的第一条"
        );
    }

    /// 别的 provider **不过滤**目录：过滤规则只挂在 MiMo 上。
    #[test]
    fn test_catalog_exclude_only_applies_to_mimo() {
        let mut reg = ProviderRegistry::new();
        let base = "https://api.deepseek.com";
        reg.apply_model_cache(HashMap::from([(
            base.to_string(),
            vec![ApiModel {
                id: "some-asr-model".into(),
                owned_by: None,
                name: None,
                context_window: None,
                kind: None,
                api: None,
            }],
        )]));
        assert_eq!(
            reg.models_for_base(base),
            vec!["some-asr-model".to_string()],
            "非 MiMo 端点的目录不应被过滤"
        );
    }

    /// 种子目录**只**挂在两个 GLM provider 上。
    #[test]
    fn test_seed_catalog_only_for_glm_providers() {
        let reg = ProviderRegistry::new();

        let glm = reg.seed_catalog("glm").expect("glm 有种子");
        let ids: Vec<&str> = glm.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            ids,
            vec!["glm-5.3", "glm-5.3-flash"],
            "顺序即 /login 的起始模型优先级"
        );
        assert_eq!(glm.len(), 2, "种子只有两条，端点目录拿不到时兜底");

        let coding = reg.seed_catalog("glm-coding").expect("glm-coding 有种子");
        assert_eq!(coding, glm, "编码端点与通用端点同一套模型 id 与窗口");

        // 别的 provider 没种子 —— 它们的目录必须由端点自己报。
        assert_eq!(reg.seed_catalog("deepseek"), None);
        assert_eq!(reg.seed_catalog("custom"), None);
        assert_eq!(reg.seed_catalog("nonexistent"), None);
    }

    /// 种子预热契约：**未登录、未发任何请求**时，GLM（及拿不到目录的 `glm-coding`）就已经有候选与窗口。
    #[test]
    fn test_glm_seed_preheats_catalog_without_login() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));

        assert!(
            reg.logged_in_providers().is_empty(),
            "前提：本用例不登录任何 provider"
        );
        assert_eq!(
            reg.models_for_provider("glm"),
            vec!["glm-5.3".to_string(), "glm-5.3-flash".to_string()],
            "种子在构造时就进了缓存，候选不依赖任何网络请求"
        );
        assert_eq!(
            reg.catalog_context_window("glm-5.3"),
            Some(1_000_000),
            "窗口随种子一起预置，否则 1M 上下文会被当作默认值"
        );
        assert_eq!(reg.catalog_context_window("glm-5.3-flash"), Some(1_000_000));
    }

    /// 真实目录**覆盖**种子（不是合并）：端点真能列出目录时，以端点为准。
    #[test]
    fn test_real_catalog_overrides_glm_seed() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));

        let fresh = vec![ApiModel {
            id: "glm-6".into(),
            owned_by: Some("zhipu".into()),
            name: None,
            context_window: Some(2_000_000),
            kind: None,
            api: None,
        }];
        reg.apply_model_cache(HashMap::from([(
            "https://open.bigmodel.cn/api/paas/v4".to_string(),
            fresh,
        )]));

        assert_eq!(
            reg.models_for_provider("glm"),
            vec!["glm-6".to_string()],
            "同键条目整体覆盖：种子里的 glm-5.3 不该残留在候选里"
        );
        assert!(
            !reg.models_for_base("https://open.bigmodel.cn/api/paas/v4")
                .contains(&"glm-5.3-flash".to_string()),
            "覆盖不是合并 —— 种子里没被新目录列出的条目一并消失"
        );
        assert_eq!(reg.catalog_context_window("glm-6"), Some(2_000_000));
        // 另一端点（glm-coding）的种子同键不同 base，不受本次覆盖影响。
        assert_eq!(
            reg.models_for_provider("glm-coding"),
            vec!["glm-5.3".to_string(), "glm-5.3-flash".to_string()],
            "覆盖只对同 base 生效，两个端点各持自己的目录"
        );
    }

    /// `fetch_targets` 对**所有已登录 provider** 都拉目录，`Seed` 也不例外：种子只是兜底，若不拉真实目录，种子就会永久遮蔽它（`apply_model_cache` 根本没机会覆盖）。
    #[test]
    fn test_fetch_targets_includes_seed_providers() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));

        for (name, base) in [
            ("glm", "https://open.bigmodel.cn/api/paas/v4"),
            ("glm-coding", "https://open.bigmodel.cn/api/coding/paas/v4"),
            ("deepseek", "https://api.deepseek.com"),
        ] {
            reg.auth_store.insert(
                name.to_string(),
                AuthEntry {
                    api_base: base.to_string(),
                    api_key: format!("sk-{name}"),
                    model: String::new(),
                },
            );
        }

        let targets = reg.fetch_targets(None);
        let bases: Vec<&str> = targets.iter().map(|(b, _)| b.as_str()).collect();

        assert_eq!(
            targets.len(),
            3,
            "每个已登录 provider 都要拉 —— 种子只是兜底，真实目录才是第一手来源；实际 targets: {bases:?}"
        );
        assert!(
            bases.contains(&"https://open.bigmodel.cn/api/paas/v4"),
            "glm 必须拉真实目录，否则 context_length / 服务端顺序永远用不上：{bases:?}"
        );
        assert!(
            bases.contains(&"https://open.bigmodel.cn/api/coding/paas/v4"),
            "glm-coding 也照拉：该端点实测 404，失败静默而种子留在缓存里：{bases:?}"
        );
        assert!(
            targets.contains(&(
                "https://api.deepseek.com".to_string(),
                "sk-deepseek".to_string()
            )),
            "端点型 provider 照常拉 —— 它的模型名没有别的来源：{bases:?}"
        );
    }

    /// 无 provider 归属（直填 `api_base`）无论指向哪个 base 都要拉 —— 包括种子 provider 的 base：那条路径 `provider` 恒为 `None`，目录是它与窗口的**唯一**来源，跳过就只能吃种子的兜底窗口（`glm-5.2` 真实 202,752 会被当成 1M）。
    #[test]
    fn test_fetch_targets_includes_env_direct_on_seed_base() {
        let mut reg = ProviderRegistry::new();
        reg.set_auth_override(PathBuf::from("/nonexistent-config.toml"));

        let glm_base = "https://open.bigmodel.cn/api/paas/v4";
        assert_eq!(
            reg.fetch_targets(Some((glm_base.to_string(), "sk-env".to_string()))),
            vec![(glm_base.to_string(), "sk-env".to_string())],
            "env 直连 GLM 也要拉真实目录 —— 种子只是兜底"
        );
        // 尾斜杠仅是写法差异，不影响成员判定。
        assert_eq!(
            reg.fetch_targets(Some((format!("{glm_base}/"), "sk-env".to_string())))
                .len(),
            1,
            "带尾斜杠的同一 base 仍应进 targets"
        );

        // 非种子 base 照常拉：那条路径没有 provider 名，env 是唯一来源。
        let other = "https://example.com/v1";
        assert_eq!(
            reg.fetch_targets(Some((other.to_string(), "sk-env".to_string()))),
            vec![(other.to_string(), "sk-env".to_string())],
            "未知端点必须照常拉，否则 env 直连的 /model 一个候选都没有"
        );
    }
}
