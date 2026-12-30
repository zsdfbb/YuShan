use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use ys_component::{
    DEFAULT_BATCH_NUDGE_AT_TOOL_CALLS, DEFAULT_REPEAT_NUDGE_AT, DEFAULT_SOFT_ROUND_ADVICE_AT,
    DEFAULT_STREAM_INTERRUPT_RETRIES,
};
use ys_core::EffortLevel;
use ys_model::Model;
use ys_tools_web::WebSearchConfig;

use crate::provider::ProviderRegistry;

/// 默认推理强度。`high` 是该模型可接受的最低默认档，`low` 只留给显式实验。
pub(crate) const DEFAULT_REASONING_EFFORT: &str = "high";

/// 读信道声明：空串/未设 ⇒ `None`；其余归一为小写。
pub(crate) fn normalize_channel(raw: Option<&str>) -> Option<String> {
    let channel = raw?.trim().to_ascii_lowercase();
    (!channel.is_empty()).then_some(channel)
}

/// 有效上下文窗口的默认上限（token）。`context_cap_tokens = 0` 表示不封顶。
pub const DEFAULT_CONTEXT_CAP_TOKENS: usize = 500_000;

/// Model factory：config 不完整（缺 api_base/api_key）时返回 `None`。
type ModelFactory = Box<dyn Fn(&Config) -> Option<Box<dyn Model>> + Send + Sync>;

/// 按**模型名 + 档位**构造的 factory（subagent 的 `model` 参数 / 角色的 `effort`）：端点口径由 [`ModelEndpoint`] 给出（可跨 provider）。
type ModelFactoryFor = Box<
    dyn Fn(&Config, &ModelEndpoint, &str, Option<&str>) -> Option<Box<dyn Model>> + Send + Sync,
>;

/// 构造一个具名模型所需的端点口径：归属 provider（`None` = 当前 provider / env 直连）+ 端点与凭证。
#[derive(Debug, Clone)]
pub struct ModelEndpoint {
    pub provider: Option<String>,
    pub api_base: String,
    pub api_key: String,
}

/// `~/.yushan/config.toml` 的**原始**反序列化形态：值先落 `Value`，再由 [`parse_user_config`] 逐项校验 ⇒ 一条非法只丢自己。
#[derive(Debug, Default, Deserialize)]
struct RawUserConfig {
    /// model → context window（token）覆盖。**键是 model，不是 provider**。
    #[serde(default)]
    context_window: HashMap<String, serde_json::Value>,
    #[serde(default)]
    compaction: RawCompaction,
    /// 单回合模型调用轮数上限。**顶层标量**（回合属性，不按 model 分）。
    #[serde(default)]
    max_rounds: Option<serde_json::Value>,
    /// 一次用户请求（含复核回合）的 wall-clock 预算，单位**秒**。
    #[serde(default)]
    max_turn_duration_secs: Option<serde_json::Value>,
    /// 有效上下文窗口上限（token）。`0` = 不封顶。
    #[serde(default)]
    context_cap_tokens: Option<serde_json::Value>,
    /// A4 批处理提醒阈值（回合内累计工具调用数）。`0` = 关闭。
    #[serde(default)]
    batch_nudge_at_tool_calls: Option<serde_json::Value>,
    /// A6 轮数软提醒阈值（回合内轮数）。`0` = 关闭。
    #[serde(default)]
    soft_round_advice_at: Option<serde_json::Value>,
    /// 重复工具调用批阈值（回合内连续同形批数）。`0` = 关闭。
    #[serde(default)]
    repeat_nudge_at: Option<serde_json::Value>,
    /// 流中断重试次数（已吐过 delta 后 provider 掐断流 ⇒ 整次尝试作废并重发）；`0` = 关闭。
    #[serde(default)]
    stream_interrupt_retries: Option<serde_json::Value>,
    /// 提交后追问开关（`true` / `false`）。
    #[serde(default)]
    follow_up_on_commit: Option<serde_json::Value>,
    /// 跨会话长期记忆开关（`true` / `false`）。
    #[serde(default)]
    memory: Option<serde_json::Value>,
    /// 自学习（回合末复盘）开关（`true` / `false`）；缺省**开**。
    #[serde(default)]
    learn: Option<serde_json::Value>,
    /// `sandbox` 档位（`"rw"` / `"ro"` / `"off"`），缺省不写。
    #[serde(default)]
    sandbox: Option<serde_json::Value>,
    /// 沙箱凭据拒绝清单（字符串数组；缺省不写 ⇒ 用默认清单，已放行 `~/.ssh`）。
    #[serde(default)]
    sandbox_credential_paths: Option<serde_json::Value>,
    #[serde(default)]
    model_retry: RawModelRetry,
    #[serde(default)]
    model_timeout: RawModelTimeout,
    /// `websearch` 段：搜索后端的唯一配置源（三家 key）。
    #[serde(default)]
    websearch: RawWebSearch,
    /// 思考档位默认值（`config.toml` 顶层 `reasoning_effort`）。
    #[serde(default)]
    reasoning_effort: Option<serde_json::Value>,
    /// `[runtime]`：信道容量 / worker 线程数 / read 字节预算。
    #[serde(default)]
    runtime: RawRuntime,
    /// `[logging]`：结构化日志开关与参数档位。
    #[serde(default)]
    logging: RawLogging,
}

/// `config.toml` 的 `[runtime]` 段。
#[derive(Debug, Default, Deserialize)]
struct RawRuntime {
    #[serde(default)]
    channel_capacity: Option<serde_json::Value>,
    #[serde(default)]
    worker_threads: Option<serde_json::Value>,
    #[serde(default)]
    result_budget_bytes: Option<serde_json::Value>,
    #[serde(default)]
    max_processes: Option<serde_json::Value>,
}

/// `config.toml` 的 `[logging]` 段。
#[derive(Debug, Default, Deserialize)]
struct RawLogging {
    #[serde(default)]
    debug: Option<serde_json::Value>,
    #[serde(default)]
    debug_args: Option<serde_json::Value>,
}

/// `config.toml` 的 `websearch` 段。全可选，未给 = 那家不进链。
#[derive(Debug, Default, Deserialize)]
struct RawWebSearch {
    #[serde(default)]
    deepseek_key: Option<serde_json::Value>,
    #[serde(default)]
    tavily_key: Option<serde_json::Value>,
    #[serde(default)]
    yuanbao_key: Option<serde_json::Value>,
    #[serde(default)]
    deepseek_monthly_limit: Option<serde_json::Value>,
    #[serde(default)]
    tavily_monthly_limit: Option<serde_json::Value>,
    #[serde(default)]
    yuanbao_monthly_limit: Option<serde_json::Value>,
}

/// `config.toml` 的 `compaction` 段。字段全可选，未给的用 `CompactPolicy::default()`。
#[derive(Debug, Default, Deserialize)]
struct RawCompaction {
    #[serde(default)]
    trigger_ratio: Option<serde_json::Value>,
    #[serde(default)]
    keep_ratio: Option<serde_json::Value>,
}

/// `config.toml` 的 `model_retry` 段。字段全可选，未给的用 [`ModelRetryConfig::default`]。
#[derive(Debug, Default, Deserialize)]
struct RawModelRetry {
    #[serde(default)]
    max_attempts: Option<serde_json::Value>,
    #[serde(default)]
    base_delay_ms: Option<serde_json::Value>,
    #[serde(default)]
    max_delay_ms: Option<serde_json::Value>,
}

/// `config.toml` 的 `model_timeout` 段。字段全可选，未给的用 [`ModelTimeoutConfig::default`]。
#[derive(Debug, Default, Deserialize)]
struct RawModelTimeout {
    #[serde(default)]
    connect_secs: Option<serde_json::Value>,
    #[serde(default)]
    idle_secs: Option<serde_json::Value>,
}

/// 模型调用的有界重试策略 —— **回合 / 进程属性**，故不做「按 model 的 map」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelRetryConfig {
    /// **额外**重试次数（不含首次）。`0` = 不重试。
    pub max_attempts: u32,
    /// 指数退避基数（毫秒）。
    pub base_delay_ms: u64,
    /// 单次退避硬上限（毫秒），兼作 `Retry-After` 的硬上限。
    pub max_delay_ms: u64,
}

impl Default for ModelRetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_delay_ms: 500,
            max_delay_ms: 30_000,
        }
    }
}

/// 模型调用的两个超时旋钮（回合 / 进程属性）：连接建立 + 流空闲（多久无字节算超时）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelTimeoutConfig {
    /// 连接建立超时（秒）。
    pub connect_secs: u64,
    /// 流空闲超时（秒）—— 多久无字节即判定超时。
    pub idle_secs: u64,
}

impl Default for ModelTimeoutConfig {
    fn default() -> Self {
        Self {
            connect_secs: 15,
            idle_secs: 120,
        }
    }
}

/// **已校验**的用户配置覆盖项；与 [`RawUserConfig`] 分开，解析路径（[`Config::context_window`]）只查表、不再判类型。
#[derive(Debug, Clone, Default)]
struct UserConfig {
    /// model → context window（仅正整数）
    windows: HashMap<String, usize>,
    /// 触发比例覆盖（仅有限值且落 `(0, 1]`）
    trigger_ratio: Option<f64>,
    /// 保留比例覆盖（同上）
    keep_ratio: Option<f64>,
    /// 单回合模型调用轮数上限覆盖（仅正整数）。`None` = 未给 ⇒ 回落 `u32::MAX`。
    max_rounds: Option<u32>,
    /// wall-clock 预算秒数覆盖（仅正整数）。`None` = 未给 ⇒ 回落 48h。
    max_turn_duration_secs: Option<u64>,
    /// 有效窗口上限覆盖（`0` = 不封顶）。`None` = 未给 ⇒ [`DEFAULT_CONTEXT_CAP_TOKENS`]。
    context_cap_tokens: Option<usize>,
    /// A4 批处理提醒阈值覆盖（回合内累计工具调用数，`0` = 关闭）。`None` = 未给 ⇒ [`DEFAULT_BATCH_NUDGE_AT_TOOL_CALLS`]。
    batch_nudge_at_tool_calls: Option<usize>,
    /// A6 轮数软提醒阈值覆盖（`0` = 关闭）。`None` = 未给 ⇒ [`DEFAULT_SOFT_ROUND_ADVICE_AT`]。
    soft_round_advice_at: Option<usize>,
    /// 重复工具调用批阈值覆盖（`0` = 关闭）。`None` = 未给 ⇒ [`DEFAULT_REPEAT_NUDGE_AT`]。
    repeat_nudge_at: Option<usize>,
    /// 流中断重试次数覆盖（`0` = 关闭）。`None` = 未给 ⇒ [`DEFAULT_STREAM_INTERRUPT_RETRIES`]。
    stream_interrupt_retries: Option<u32>,
    /// 提交后追问开关。`None` = 未给 ⇒ 默认**关**。
    follow_up_on_commit: Option<bool>,
    /// 跨会话长期记忆开关。`None` = 未给 ⇒ 默认**关**。
    memory: Option<bool>,
    /// 自学习（回合末复盘）开关。`None` = 未给 ⇒ 默认**开** —— 这是用户价值，默认关等于没有。
    learn: Option<bool>,
    /// 沙箱档位覆盖（`rw` / `ro` / `off`）。`None` = 未给 ⇒ 默认 `rw`。
    sandbox: Option<String>,
    /// 沙箱凭据拒绝清单覆盖。`None` = 未给 ⇒ 用 [`ys_tools_basic::default_credential_paths`]。
    sandbox_credential_paths: Option<Vec<String>>,
    /// 重试策略（逐字段独立，缺省已由 [`ModelRetryConfig::default`] 填好）。
    model_retry: ModelRetryConfig,
    /// 超时旋钮（逐字段独立，缺省已由 [`ModelTimeoutConfig::default`] 填好）。
    model_timeout: ModelTimeoutConfig,
    /// `config.toml` 的 `reasoning_effort` 顶层键（原 env）；未给 ⇒ `high`。
    reasoning_effort: Option<String>,

    /// 搜索后端配置（`websearch` 段）。
    websearch: WebSearchConfig,
    /// 事件信道容量（`[runtime].channel_capacity`）；未给 ⇒ 默认。
    channel_capacity: Option<usize>,
    /// runtime worker 线程数（`[runtime].worker_threads`）；未给 ⇒ 默认。
    worker_threads: Option<usize>,
    /// `read` 结果字节预算（`[runtime].result_budget_bytes`）；未给 ⇒ 默认。
    result_budget_bytes: Option<usize>,
    /// 进程名额上限（`[runtime].max_processes`）；未给或非法 ⇒ 回落到 `DEFAULT_MAX_PROCESSES`（128）。
    max_processes: Option<usize>,
    /// `[logging].debug`；未给 ⇒ 默认开启。
    logging_debug: Option<bool>,
    /// `[logging].debug_args`（`none` / `head` / `full`）；未给 ⇒ `head`。
    logging_debug_args: Option<String>,
}

/// context window 的**来源**（四级）；值与来源**成对**产出，拆开两次判定会漂移。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextWindowSource {
    /// ① 用户级 `config.toml` 的 `context_window` 覆盖（最具体，用户说了算）。
    UserOverride,
    /// ② **provider 目录**（`/v1/models`）里厂商自己报的窗口。
    ProviderCatalog,
    /// ③ 内建兜底表 [`crate::provider::builtin_context_window`]（目录报不出时的第二手来源）。
    BuiltinTable,
    /// ④ provider 级兜底表 [`crate::provider::provider_fallback_window`]（如本地服务的 128K）。
    ProviderFallback,
    /// ⑤ 兜底默认值（`RunLimits::default().context_window` = 1_000_000）。
    Default,
}

impl ContextWindowSource {
    /// 面向用户的短标签（`/model` 输出里的 `source: <标签>`）。
    pub fn label(self) -> &'static str {
        match self {
            Self::UserOverride => "user override",
            Self::ProviderCatalog => "provider catalog",
            Self::BuiltinTable => "builtin table",
            Self::ProviderFallback => "provider default",
            Self::Default => "default",
        }
    }
}

impl std::fmt::Display for ContextWindowSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

pub struct Config {
    pub api_base: Option<String>,
    pub api_key: Option<String>,
    pub model: String,
    pub cwd: PathBuf,
    pub provider: Option<String>,
    /// 会话级思考档位覆盖（`/effort`）；`None` ⇒ [`Config::reasoning_effort`] 的配置默认。随会话 meta 持久化，但**不**进 `config.toml`。
    pub effort: Option<EffortLevel>,
    /// 用户显式选的模型（`/model` / `/login` 写、`/logout` 清、`/resume` 恢复）；**恒压过** [`Config::role_model`] 与 [`Config::model`]。
    pub user_model: Option<String>,
    /// 当前自定义角色的模型（`None` = 角色未指定 ⇒ 继承）。
    pub role_model: Option<String>,
    /// 当前自定义角色的思考档位（`None` = 角色未指定 ⇒ 继承）；优先级低于 [`Config::effort`]。
    pub role_effort: Option<EffortLevel>,
    /// 当前生效的角色名（`None` = `general`）：状态行投影、`/agent` 切换与 `/resume` 判据都读它。
    pub current_agent: Option<String>,
    /// 会话 meta 里应记录的角色（`--agent` 只改 `current_agent` 不改它 ⇒ 不写回 meta，D14）。
    pub meta_agent: Option<String>,
    pub registry: ProviderRegistry,
    /// 启动期扫描到的 skill（**已去重、已按 `command` 升序**）；⚠️ **绝不写进 `state.toml`**（那是 `StateStore::save()` 会覆盖的文件）。
    pub skills: Vec<crate::skills::SkillEntry>,
    /// 因整表字节预算被收起的 skill 条数（`Catalogue.omitted`，R3 的可见性出口）。
    pub skills_omitted: usize,
    /// 可选推理强度（`config.toml` 顶层 `reasoning_effort`）。`None` = 不发送 provider 字段。
    reasoning_effort: Option<String>,
    /// 从 `~/.yushan/config.toml` 读到的覆盖项（用户写、app 只读），由 [`Config::load_user_config`] 写入。
    user_config: UserConfig,
    /// 诊断日志文件路径，**装配期解析一次**即冻结 —— 日志槽是进程级可变状态，写入点再读槽会落进别的回合的目录。`None` ⇒ 静默不落盘。
    log_path: Option<PathBuf>,
    /// `config.toml` 的**写入路径**覆盖（测试用）：未设时用 [`Config::default_user_config_path`]。
    user_config_path: Option<PathBuf>,
    model_factory: Option<ModelFactory>,
    model_factory_for: Option<ModelFactoryFor>,
}

/// 进程级画像落点槽（`--config` 换目录时由 `main` 播种）。
static USER_PROFILE_OVERRIDE: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// 播种画像落点；未播种 ⇒ [`Config::user_profile_path`] 回落 `$HOME/.yushan/USER.md`。
pub(crate) fn set_user_profile_path(path: PathBuf) {
    if let Ok(mut slot) = USER_PROFILE_OVERRIDE.write() {
        *slot = Some(path);
    }
}

/// 清空画像落点覆盖（仅测试：槽是进程级的，用完必须还原，否则污染同进程的其它用例）。
#[cfg(test)]
pub(crate) fn clear_user_profile_path() {
    if let Ok(mut slot) = USER_PROFILE_OVERRIDE.write() {
        *slot = None;
    }
}

/// 用户画像的真值文件路径：随 `--config` 派生（见 [`set_user_profile_path`]），未播种时回落 `~/.yushan/USER.md`。
pub(crate) fn user_profile_path() -> Option<PathBuf> {
    if let Some(path) = USER_PROFILE_OVERRIDE.read().ok().and_then(|slot| slot.clone()) {
        return Some(path);
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".yushan").join("USER.md"))
}

impl Config {
    /// 不读盘、不读 env 的默认构造（无配置文件 / 测试用）。
    pub fn blank() -> Self {
        Self {
            api_base: None,
            api_key: None,
            model: String::new(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            provider: None,
            effort: None,
            user_model: None,
            role_model: None,
            role_effort: None,
            current_agent: None,
            meta_agent: None,
            registry: ProviderRegistry::new(),
            skills: Vec::new(),
            skills_omitted: 0,
            reasoning_effort: Some(DEFAULT_REASONING_EFFORT.to_string()),
            user_config: UserConfig::default(),
            log_path: None,
            user_config_path: None,
            model_factory: None,
            model_factory_for: None,
        }
    }

    /// 从 `--config` 派生的路径加载：配置文件、日志目录、状态目录全部来自 `paths`，不读任何环境变量。
    pub fn from_paths(paths: &ys_config::ConfigPaths) -> Result<Self, String> {
        let mut config = Self::blank();
        config.log_path = Some(paths.logs.join("yushan.log"));
        config.user_config_path = Some(paths.config.clone());
        config.load_user_config(&paths.config);
        config.registry.set_config_path(paths.config.clone());
        config.registry.load_auth();
        Ok(config)
    }

    /// 请求实际使用的模型名：用户显式选择 > 当前角色 > 配置默认。
    pub fn effective_model(&self) -> String {
        self.user_model
            .clone()
            .or_else(|| self.role_model.clone())
            .unwrap_or_else(|| self.model.clone())
    }

    /// 诊断日志文件的落点（装配期冻结，见 `log_path` 字段）。
    pub(crate) fn log_path(&self) -> Option<&Path> {
        self.log_path.as_deref()
    }

    /// 只改 `config.toml` 的写入落点 —— 仅测试需要（生产固定用 `~/.yushan/config.toml`）。
    #[cfg(test)]
    pub(crate) fn set_user_config_path(&mut self, path: PathBuf) {
        self.user_config_path = Some(path);
    }

    /// 只改日志落点 —— 仅测试与恢复路径需要（生产落点由 [`Config::from_env`] 一次定死）。
    #[cfg(test)]
    pub(crate) fn set_log_path(&mut self, path: Option<PathBuf>) {
        self.log_path = path;
    }

    pub fn is_configured(&self) -> bool {
        self.api_base.is_some() && self.api_key.is_some()
    }

    /// 解析当前 model 的 context window（四级：`config.toml` 的 `[context_window]` → 目录 → 内置表 → 默认）；**每回合都要重算**，`/login`、`/model` 会在运行中换 model。
    pub fn context_window(&self) -> usize {
        self.context_window_for(&self.effective_model())
    }

    /// 按**给定模型名**解析 context window（同 [`Self::context_window`] 的四级）；子 agent 换模型却继承父窗口是**静默错**。
    pub fn context_window_for(&self, model: &str) -> usize {
        self.context_window_with_source_for(model).0
    }

    /// 按给定模型名 + 归属 provider 取有效窗口（含 `context_cap_tokens` 封顶）；`owner = None` 即当前 provider 口径。
    pub fn effective_context_window_in_for(&self, model: &str, owner: Option<&str>) -> usize {
        let declared = self.context_window_source_in_for(model, owner).0;
        match self.context_cap_tokens() {
            0 => declared,
            cap => declared.min(cap),
        }
    }

    /// 按给定模型名 + 归属 provider 解析窗口及来源；归属已知时只读那家目录与兜底，不交叉借同名 id。
    pub fn context_window_source_in_for(
        &self,
        model: &str,
        owner: Option<&str>,
    ) -> (usize, ContextWindowSource) {
        if let Some(&window) = self.user_config.windows.get(model) {
            return (window, ContextWindowSource::UserOverride);
        }
        let catalog = match owner {
            Some(provider) => self.registry.catalog_context_window_in(model, provider),
            None => self.registry.catalog_context_window(model),
        };
        if let Some(window) = catalog {
            return (window, ContextWindowSource::ProviderCatalog);
        }
        if let Some(window) = crate::provider::builtin_context_window(model) {
            return (window, ContextWindowSource::BuiltinTable);
        }
        // provider 级兜底必须排在全局默认之前：本地服务的真实窗口远小于 1M，按 1M 算就不会压缩。
        let fallback = match owner {
            Some(provider) => crate::provider::provider_fallback_window(provider),
            None => self
                .provider
                .as_deref()
                .and_then(crate::provider::provider_fallback_window),
        };
        if let Some(window) = fallback {
            return (window, ContextWindowSource::ProviderFallback);
        }
        (
            ys_component::RunLimits::default().context_window,
            ContextWindowSource::Default,
        )
    }

    /// 按**给定模型名**解析 context window **及其来源**；窗口值与来源**成对**产出，分开两次判定会漂移。
    pub fn context_window_with_source_for(&self, model: &str) -> (usize, ContextWindowSource) {
        self.context_window_source_in_for(model, None)
    }

    /// 当前 model 的 context window **及其来源**（同 [`Self::context_window_with_source_for`]）。
    pub fn context_window_with_source(&self) -> (usize, ContextWindowSource) {
        self.context_window_with_source_for(&self.effective_model())
    }

    /// 压缩与预算实际使用的窗口 `min(context_window(), context_cap_tokens)`（`0` ⇒ 不封顶）；声明值口径另见 [`context_window`](Self::context_window)。
    pub fn effective_context_window(&self) -> usize {
        self.effective_context_window_for(&self.effective_model())
    }

    /// 按**给定模型名**取有效窗口（同 [`Self::effective_context_window`]，复用四级解析不复制判定）。
    pub fn effective_context_window_for(&self, model: &str) -> usize {
        let declared = self.context_window_for(model);
        match self.context_cap_tokens() {
            0 => declared,
            cap => declared.min(cap),
        }
    }

    /// 有效上下文窗口上限（缺省 [`DEFAULT_CONTEXT_CAP_TOKENS`]，`0` = 不封顶）；只影响压缩触发点/保留量/回合预算，不改 [`context_window`](Self::context_window) 的声明值。
    pub fn context_cap_tokens(&self) -> usize {
        self.user_config
            .context_cap_tokens
            .unwrap_or(DEFAULT_CONTEXT_CAP_TOKENS)
    }

    /// A4 批处理提醒阈值（缺省 [`DEFAULT_BATCH_NUDGE_AT_TOOL_CALLS`]，`0` = 关闭 ⇒ 接线器不启用）。
    pub fn batch_nudge_at_tool_calls(&self) -> usize {
        self.user_config
            .batch_nudge_at_tool_calls
            .unwrap_or(DEFAULT_BATCH_NUDGE_AT_TOOL_CALLS)
    }

    /// A6 轮数软提醒阈值（缺省 [`DEFAULT_SOFT_ROUND_ADVICE_AT`]，`0` = 关闭）。
    pub fn soft_round_advice_at(&self) -> usize {
        self.user_config
            .soft_round_advice_at
            .unwrap_or(DEFAULT_SOFT_ROUND_ADVICE_AT)
    }

    /// 重复工具调用批阈值（缺省 [`DEFAULT_REPEAT_NUDGE_AT`]，`0` = 关闭）。
    pub fn repeat_nudge_at(&self) -> usize {
        self.user_config
            .repeat_nudge_at
            .unwrap_or(DEFAULT_REPEAT_NUDGE_AT)
    }

    /// 流中断重试次数（缺省 [`DEFAULT_STREAM_INTERRUPT_RETRIES`]，`0` = 关闭）。
    pub fn stream_interrupt_retries(&self) -> u32 {
        self.user_config
            .stream_interrupt_retries
            .unwrap_or(DEFAULT_STREAM_INTERRUPT_RETRIES)
    }

    /// 压缩策略：`config.toml` 的比例覆盖叠在 [`ys_component::CompactPolicy::default`] 上，**逐字段独立**。
    pub fn compact_policy(&self) -> ys_component::CompactPolicy {
        let mut policy = ys_component::CompactPolicy::default();
        if let Some(ratio) = self.user_config.trigger_ratio {
            policy.trigger_ratio = ratio;
        }
        if let Some(ratio) = self.user_config.keep_ratio {
            policy.keep_ratio = ratio;
        }
        policy
    }

    /// 单回合模型调用轮数上限；缺省 [`u32::MAX`]（不设），与库的保守默认 `10` **刻意分离**。
    pub fn max_rounds(&self) -> u32 {
        self.user_config.max_rounds.unwrap_or(u32::MAX)
    }

    /// 一次用户请求（含复核回合）的 wall-clock 预算，缺省 48h —— 真正的兜底是这条**小时级**阀门，不是轮数。
    pub fn max_turn_duration(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.user_config.max_turn_duration_secs.unwrap_or(172_800))
    }

    /// 提交后追问开关，**默认关**（只认 `config.toml` 的 `follow_up_on_commit`，不读 env）。
    pub fn follow_up_on_commit(&self) -> bool {
        self.user_config.follow_up_on_commit.unwrap_or(false)
    }

    /// 跨会话长期记忆开关，**默认开**（自学习回路的前提 —— 关了就写不进去）。
    ///
    /// 关掉后行为回到今天（父表回到 15 元、不注入记忆块）。只认 `config.toml` 的 `memory`。
    pub fn memory_enabled(&self) -> bool {
        self.user_config.memory.unwrap_or(true)
    }

    /// 自学习（回合末复盘）开关，默认开；`remember` 工具仍按 `memory_enabled` 决定装不装。
    pub fn learn_enabled(&self) -> bool {
        self.user_config.learn.unwrap_or(true)
    }


    /// 沙箱档位覆盖（`config.toml` 的 `sandbox`）；未给 ⇒ `None`，由 [`ys_tools_basic::Exec::detect`] 回落默认 `rw`。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn sandbox_policy(&self) -> Option<&str> {
        self.user_config.sandbox.as_deref()
    }

    /// 直读 `~/.yushan/config.toml` 的 `sandbox` 键（装配工厂没有 `Config`、且只需这一个值）；读不到 / 畸形 ⇒ `None`。
    pub(crate) fn configured_sandbox() -> Option<String> {
        let raw = std::fs::read_to_string(Self::default_user_config_path()?).ok()?;
        let doc = ys_config::ConfigDocument::parse(&raw).ok()?;
        let user = parse_user_config_value(doc.to_json(), None);
        user.sandbox
    }

    /// 直读 `~/.yushan/config.toml` 的 `sandbox_credential_paths` 键；未给 / 读不到 / 畸形 ⇒ `None`（用默认清单）。
    pub(crate) fn configured_credential_paths() -> Option<Vec<String>> {
        let raw = std::fs::read_to_string(Self::default_user_config_path()?).ok()?;
        let doc = ys_config::ConfigDocument::parse(&raw).ok()?;
        let user = parse_user_config_value(doc.to_json(), None);
        user.sandbox_credential_paths
    }

    /// 配置层推理强度（`/effort` 覆盖之前的值），缺省 `high`；实际发送见 [`Config::effective_reasoning_effort`]。
    pub fn reasoning_effort(&self) -> Option<&str> {
        self.reasoning_effort.as_deref()
    }

    /// 请求实际使用的推理强度：`/effort` > 当前角色 > 配置默认（三读者同源见 [`Config::effective_effort_level`]）。
    pub fn effective_reasoning_effort(&self) -> Option<String> {
        self.effort
            .or(self.role_effort)
            .map(|effort| effort.as_wire().to_string())
            .or_else(|| self.reasoning_effort().map(str::to_owned))
    }

    /// 请求实际生效的思考档位（`/effort` 无参与 `/status` 显示）；配置默认解析不出 [`EffortLevel`] 时 `None`。
    pub fn effective_effort_level(&self) -> Option<EffortLevel> {
        self.effort.or(self.role_effort).or_else(|| {
            self.reasoning_effort()
                .and_then(|value| value.parse::<EffortLevel>().ok())
        })
    }

    /// 用户是否**确定要求关闭思考**；`off` 不是合法的 `reasoning_effort` 值（多端点 422），故与强度派生独立、走 `thinking` 开关。
    pub fn disable_thinking(&self) -> bool {
        self.effective_effort_level() == Some(EffortLevel::Off)
    }

    /// 模型调用重试策略（`config.toml` 的 `model_retry`，ADR-0028 决策 4）。
    pub fn model_retry(&self) -> ModelRetryConfig {
        self.user_config.model_retry
    }

    /// 模型调用超时（`config.toml` 的 `model_timeout`，ADR-0028 决策 5）。
    pub fn model_timeout(&self) -> ModelTimeoutConfig {
        self.user_config.model_timeout
    }

    /// 搜索后端配置（`config.toml` 的 `websearch` 段）；**环境变量不再参与**。
    pub fn websearch(&self) -> &WebSearchConfig {
        &self.user_config.websearch
    }

    /// `[runtime].channel_capacity`；未给 ⇒ `None`（由调用方回落默认）。
    pub fn channel_capacity(&self) -> Option<usize> {
        self.user_config.channel_capacity
    }

    /// `[runtime].worker_threads`；未给 ⇒ `None`。
    pub fn worker_threads(&self) -> Option<usize> {
        self.user_config.worker_threads
    }

    /// `[runtime].result_budget_bytes`；未给 ⇒ `None`。
    pub fn result_budget_bytes(&self) -> Option<usize> {
        self.user_config.result_budget_bytes
    }

    /// 启动期读入一次后定死的进程名额上限；未给或非法 ⇒ `None`（装配期回落默认值）。
    pub fn max_processes(&self) -> Option<usize> {
        self.user_config.max_processes
    }

    /// 装配期唯一名额池的上限：配置值或默认 128（宿主占 1）。值取自已加载的 `config`（含 `--config` 指定的那份）。
    pub fn process_pool_limit(&self) -> usize {
        self.max_processes()
            .unwrap_or(ys_tools_basic::process_pool::DEFAULT_MAX_PROCESSES)
    }

    /// `[logging].debug`；未给 ⇒ `None`（默认开启）。
    pub fn logging_debug(&self) -> Option<bool> {
        self.user_config.logging_debug
    }

    /// `[logging].debug_args`；未给 ⇒ `None`（默认 `head`）。
    pub fn logging_debug_args(&self) -> Option<&str> {
        self.user_config.logging_debug_args.as_deref()
    }

    /// 写一个搜索后端键到 `config.toml` 的 `[websearch]`（`value = ""` = 删除该键）；**写盘失败不改内存**，返回 `Err` 让调用方报 Warning。
    pub fn set_websearch_key(&mut self, field: &str, value: &str) -> Result<(), String> {
        let Some(path) = self
            .user_config_path
            .clone()
            .or_else(Self::default_user_config_path)
        else {
            return Err("no config.toml path".to_string());
        };
        let mut doc = ys_config::ConfigDocument::load(&path);
        let trimmed = value.trim();
        if trimmed.is_empty() {
            doc.remove("websearch", field);
        } else {
            doc.set_str("websearch", field, trimmed);
        }
        doc.save(&path)?;
        // 内存跟随盘上结果（`value = ""` 删除；否则写入 trim 后的值）。
        let slot = match field {
            "deepseek_key" => Some(&mut self.user_config.websearch.deepseek_key),
            "tavily_key" => Some(&mut self.user_config.websearch.tavily_key),
            "yuanbao_key" => Some(&mut self.user_config.websearch.yuanbao_key),
            _ => None,
        };
        if let Some(slot) = slot {
            *slot = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        Ok(())
    }

    /// 读 `~/.yushan/config.toml`（**用户写、app 只读**）；**绝不阻断启动、绝不 panic**：不存在就全默认且不落日志，整份畸形就整份忽略，单条非法只丢该条。
    /// 读 `config.toml`（TOML）；不存在 ⇒ 不动（全默认）；畸形 ⇒ 全默认 + 一行日志；单条非法只丢该条。
    pub fn load_user_config(&mut self, path: &std::path::Path) {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(_) => return,
        };
        match ys_config::ConfigDocument::parse(&raw) {
            Ok(doc) => {
                self.user_config = parse_user_config_value(doc.to_json(), self.log_path.as_deref());
                self.reasoning_effort = self
                    .user_config
                    .reasoning_effort
                    .clone()
                    .or_else(|| Some(DEFAULT_REASONING_EFFORT.to_string()));
            }
            // 库内部诊断 → 日志文件：启动期 TUI 可能已起屏，stderr 会冲掉整屏。
            Err(e) => crate::log_line(
                self.log_path.as_deref(),
                &format!("failed to parse config.toml: {e}"),
            ),
        }
    }

    /// 默认用户配置路径：`~/.yushan/config.toml`（无 HOME 时为 `None`）。
    pub fn default_user_config_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
        Some(PathBuf::from(home).join(".yushan").join("config.toml"))
    }

    /// 运行中写单个模型的窗口覆盖并落盘；`None` 删掉覆盖。返回 `true` 表示曾有一份覆盖被删。
    ///
    /// `config.toml` 的铁律是「用户写、app 只读」，这里是**唯一写路径**，故只动 `context_window` 一个键，
    /// 其余键由既存的原始 JSON 保原样（用 `serde_json::Value` 读-改-写，不反序列化整份 `UserConfig`，
    /// 否则未知键与非法条目都会被丢掉）。
    pub fn set_context_window_override(&mut self, model: &str, tokens: Option<usize>) -> bool {
        let existed = match tokens {
            Some(tokens) => {
                self.user_config.windows.insert(model.to_string(), tokens);
                true
            }
            None => self.user_config.windows.remove(model).is_some(),
        };

        let Some(path) = self
            .user_config_path
            .clone()
            .or_else(Self::default_user_config_path)
        else {
            return existed;
        };
        // 单键编辑（`toml_edit`）：保留注释、键序与未知键。
        let mut doc = ys_config::ConfigDocument::load(&path);
        match tokens {
            Some(tokens) => doc.set_int("context_window", model, tokens as i64),
            None => doc.remove("context_window", model),
        }
        if let Err(e) = doc.save(&path) {
            crate::log_line(
                self.log_path.as_deref(),
                &format!("failed to persist context_window override: {e}"),
            );
        }
        existed
    }

    /// skill 扫描根 `[<cwd>/.yushan/skills, <home>/.yushan/skills]`：**顺序即语义**（`roots[0]` = 项目级，同名时 project 胜），两条路径相等时只返回一条，否则每个 skill 会多一条假的遮蔽诊断。
    pub fn default_skill_roots(cwd: &std::path::Path) -> Vec<PathBuf> {
        let project = cwd.join(".yushan").join("skills");
        let mut roots = vec![project.clone()];
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let user = PathBuf::from(home).join(".yushan").join("skills");
            if user != project {
                roots.push(user);
            }
        }
        roots
    }

    /// 角色扫描根 `[<cwd>/.yushan/agents, <home>/.yushan/agents]`：与 [`Self::default_skill_roots`] 同锚点、同顺序语义。
    pub fn default_agent_roots(cwd: &std::path::Path) -> Vec<PathBuf> {
        let project = cwd.join(".yushan").join("agents");
        let mut roots = vec![project.clone()];
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let user = PathBuf::from(home).join(".yushan").join("agents");
            if user != project {
                roots.push(user);
            }
        }
        roots
    }

    /// 记忆的两层扫描根：与 [`Config::default_skill_roots`] 同锚点、同顺序语义（`roots[0]` = 项目级）。
    pub fn memory_roots(cwd: &std::path::Path) -> Vec<PathBuf> {
        let project = cwd.join(".yushan").join("memory");
        let mut roots = vec![project.clone()];
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let user = PathBuf::from(home).join(".yushan").join("memory");
            if user != project {
                roots.push(user);
            }
        }
        roots
    }

    /// 扫描 skill 根：条目落 `self.skills`、计数落 `skills_omitted`，**诊断作为返回值**交调用方打印（**绝不 print**）；不写盘。
    pub fn load_skills(&mut self, roots: &[PathBuf]) -> Vec<String> {
        let (entries, diags) = crate::skills::scan(roots);
        let catalogue = crate::skills::catalogue(entries, crate::skills::Budget::default());
        self.skills_omitted = catalogue.omitted;
        self.skills = catalogue.entries;
        diags
    }

    /// 设置 model factory。适配器类型确定后在 main.rs 中调用一次。
    pub fn set_model_factory(
        &mut self,
        factory: impl Fn(&Config) -> Option<Box<dyn Model>> + Send + Sync + 'static,
    ) {
        self.model_factory = Some(Box::new(factory));
    }

    /// 从当前 config 构建 model。委托给 factory。
    pub fn build_model(&self) -> Option<Box<dyn Model>> {
        self.model_factory.as_ref().and_then(|f| f(self))
    }

    /// 注册「按**模型名 + 档位**构造」的 factory（subagent 的 `model` 参数 / 角色的 `effort`）；未注册时 [`Config::build_model_for_resolved`] 恒 `Err` ⇒ fail-closed，**绝不静默回退**当前模型。
    pub fn set_model_factory_for(
        &mut self,
        factory: impl Fn(&Config, &ModelEndpoint, &str, Option<&str>) -> Option<Box<dyn Model>>
        + Send
        + Sync
        + 'static,
    ) {
        self.model_factory_for = Some(Box::new(factory));
    }

    /// 把模型说明式解析成 `(归属 provider, 裸模型名)`：限定名 `provider/model` ⇒ 前缀那家（须已登录）；
    /// 裸名 ⇒ 在已登录 provider 目录里反查（唯一命中 ⇒ 那家，歧义 ⇒ `Err`，查不到 ⇒ `(None, 原名)` 沿用当前 provider）。
    pub fn resolve_model_ref(&self, spec: &str) -> Result<(Option<String>, String), String> {
        match self.registry.resolve_model_owner(spec)? {
            Some((owner, bare)) => Ok((Some(owner), bare)),
            None => Ok((None, spec.to_string())),
        }
    }

    /// 归属 provider 的端点口径：`None` ⇒ 当前 provider（`api_base` / `api_key`）；`Some(p)` ⇒ 该 provider 的 auth 条目。
    pub fn endpoint_for(&self, provider: Option<&str>) -> Result<ModelEndpoint, String> {
        match provider {
            Some(p) => {
                let entry = self.registry.auth_for(p).ok_or_else(|| {
                    format!("provider `{p}` 未登录（没有凭证）—— 先用 /login 登录，或换一家已登录的 provider")
                })?;
                if entry.api_base.is_empty() {
                    return Err(format!("provider `{p}` 没有 api_base"));
                }
                Ok(ModelEndpoint {
                    provider: Some(p.to_string()),
                    api_base: entry.api_base.clone(),
                    api_key: entry.api_key.clone(),
                })
            }
            None => {
                let base = self
                    .api_base
                    .clone()
                    .filter(|b| !b.is_empty())
                    .ok_or_else(|| "当前 provider 没有 api_base（未登录 / 未配置）".to_string())?;
                let key = self
                    .api_key
                    .clone()
                    .ok_or_else(|| "当前 provider 没有 api_key（未登录 / 未配置）".to_string())?;
                Ok(ModelEndpoint {
                    provider: self.provider.clone(),
                    api_base: base,
                    api_key: key,
                })
            }
        }
    }

    /// 已解析好归属的构造入口（缓存键含 provider，避免同名跨 provider 复用错实例）。
    pub fn build_model_for_resolved(
        &self,
        owner: Option<&str>,
        bare: &str,
        effort: Option<&str>,
    ) -> Result<Box<dyn Model>, String> {
        if bare.is_empty() {
            return Err("模型名为空".to_string());
        }
        let endpoint = self.endpoint_for(owner)?;
        let factory = self.model_factory_for.as_ref().ok_or_else(|| {
            "未注册按名构造模型的能力（fail-closed，不静默回退到当前模型）".to_string()
        })?;
        factory(self, &endpoint, bare, effort).ok_or_else(|| {
            format!("按名指定模型 `{bare}` 无法构造（未配置凭证 / 名字非法）—— fail-closed，不静默回退到父模型")
        })
    }

    /// 返回当前 provider 的 ProviderCompat（未设置时为 "custom"）。
    pub fn current_compat(&self) -> ys_model_openai_compat::compat::ProviderCompat {
        let name = self.provider.as_deref().unwrap_or("custom");
        self.registry.compat_for(name)
    }

    /// 当前 provider **与当前模型**是否接受 `reasoning_effort`：provider 能力位 + 模型 id 可识别性，两条门都要过，解析不出一律 fail-closed。
    pub fn accepts_reasoning_effort(&self) -> bool {
        self.current_compat()
            .supports_effort(&self.effective_model())
    }

    /// 某端点口径的 provider 方言（compat）：按归属 provider 取，`None` ⇒ 当前 provider。
    pub fn compat_for_endpoint(
        &self,
        ep: &ModelEndpoint,
    ) -> ys_model_openai_compat::compat::ProviderCompat {
        match ep.provider.as_deref() {
            Some(name) => self.registry.compat_for(name),
            None => self.current_compat(),
        }
    }

    /// 某端点口径需要的额外请求头（与 [`Self::request_headers`] 同源，但按归属 provider / 其 api_base 取）。
    pub fn request_headers_for_endpoint(&self, ep: &ModelEndpoint) -> Vec<(String, String)> {
        self.registry
            .request_headers(ep.provider.as_deref(), Some(ep.api_base.as_str()))
    }


    /// 当前 provider / api_base 要求的额外请求头；每次 `build_model` 都重取，故换 provider 后头也跟着换。
    pub fn request_headers(&self) -> Vec<(String, String)> {
        self.registry
            .request_headers(self.provider.as_deref(), self.api_base.as_deref())
    }
}

/// 白名单校验 `reasoning_effort`；`off` 必须在内 —— 它不经 `reasoning_effort` 下发，而是落到 `thinking` 开关。
fn parse_reasoning_effort(value: Option<&str>, log_path: Option<&Path>) -> Option<String> {
    let value = value?.trim().to_ascii_lowercase();
    if value.is_empty() {
        return None;
    }
    if matches!(
        value.as_str(),
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    ) {
        Some(value)
    } else {
        crate::log_line(
            log_path,
            &format!(
                "ignoring reasoning_effort: expected off|minimal|low|medium|high|xhigh|max, got {value}"
            ),
        );
        None
    }
}

/// 解析 + 校验配置值：单条非法就地丢弃 + 落日志，绝不整份报错。
fn parse_user_config_value(raw_value: serde_json::Value, log_path: Option<&Path>) -> UserConfig {
    let mut user = UserConfig::default();
    let Ok(raw) = serde_json::from_value::<RawUserConfig>(raw_value) else {
        return user;
    };

    parse_context_windows(&raw.context_window, log_path, &mut user);

    user.trigger_ratio = sanitize_ratio(
        "trigger_ratio",
        raw.compaction.trigger_ratio.clone(),
        log_path,
    );
    user.keep_ratio = sanitize_ratio("keep_ratio", raw.compaction.keep_ratio.clone(), log_path);

    parse_scalar_limits(&raw, log_path, &mut user);

    // 布尔开关：`as_bool` 挡下字符串（`"yes"` 不等于 `true`）、数字与 null。
    user.follow_up_on_commit =
        sanitize_bool("follow_up_on_commit", raw.follow_up_on_commit, log_path);
    user.memory = sanitize_bool("memory", raw.memory, log_path);
    user.learn = sanitize_bool("learn", raw.learn, log_path);
    user.sandbox = sanitize_sandbox(raw.sandbox, log_path);
    user.sandbox_credential_paths =
        sanitize_credential_paths(raw.sandbox_credential_paths, log_path);

    // 重试 / 超时**逐字段独立**覆盖：未给的项保持默认；重试三项允许 0，超时两项不允许 0。
    user.model_retry = parse_model_retry(raw.model_retry, log_path);
    user.model_timeout = parse_model_timeout(raw.model_timeout, log_path);
    user.websearch = parse_websearch(raw.websearch, log_path);
    user.reasoning_effort = parse_reasoning_effort(
        raw.reasoning_effort.as_ref().and_then(|v| v.as_str()),
        log_path,
    );
    user.channel_capacity = sanitize_uint(
        "runtime.channel_capacity",
        raw.runtime.channel_capacity,
        1usize,
        log_path,
    );
    user.worker_threads = sanitize_uint(
        "runtime.worker_threads",
        raw.runtime.worker_threads,
        1usize,
        log_path,
    );
    user.result_budget_bytes = sanitize_uint(
        "runtime.result_budget_bytes",
        raw.runtime.result_budget_bytes,
        1usize,
        log_path,
    );
    user.max_processes = sanitize_uint(
        "runtime.max_processes",
        raw.runtime.max_processes,
        2usize,
        log_path,
    );
    user.logging_debug = sanitize_bool("logging.debug", raw.logging.debug, log_path);
    user.logging_debug_args = raw
        .logging
        .debug_args
        .and_then(|v| v.as_str().map(str::to_string));

    user
}

/// `context_window` 表：每项只认正整数，非法值单条丢弃并落日志。
fn parse_context_windows(
    raw: &HashMap<String, serde_json::Value>,
    log_path: Option<&Path>,
    user: &mut UserConfig,
) {
    for (model, value) in raw {
        // `as_u64` 同时挡下负值、浮点与字符串；0 另有语义（会让压缩退化），一并按非法处理。
        match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
            Some(window) if window > 0 => {
                user.windows.insert(model.clone(), window);
            }
            _ => crate::log_line(
                log_path,
                &format!(
                    "ignoring config.toml context_window[\"{model}\"]: \
                 expected a positive integer, got {value}"
                ),
            ),
        }
    }
}

/// 轮数 / 时长 / 预算类的标量键：各自下限不同，非法值单条丢弃。
fn parse_scalar_limits(raw: &RawUserConfig, log_path: Option<&Path>, user: &mut UserConfig) {
    // 标量：正整数（0 会让轮数上限立刻到顶 / 预算立刻到点，一并按非法处理）。
    user.max_rounds = sanitize_uint("max_rounds", raw.max_rounds.clone(), 1u32, log_path);
    user.max_turn_duration_secs = sanitize_uint(
        "max_turn_duration_secs",
        raw.max_turn_duration_secs.clone(),
        1u64,
        log_path,
    );

    // 三项都允许 0（显式语义：不封顶 / 关闭），故下限传 0。
    user.context_cap_tokens = sanitize_uint(
        "context_cap_tokens",
        raw.context_cap_tokens.clone(),
        0usize,
        log_path,
    );
    user.batch_nudge_at_tool_calls = sanitize_uint(
        "batch_nudge_at_tool_calls",
        raw.batch_nudge_at_tool_calls.clone(),
        0usize,
        log_path,
    );
    user.soft_round_advice_at = sanitize_uint(
        "soft_round_advice_at",
        raw.soft_round_advice_at.clone(),
        0usize,
        log_path,
    );
    user.repeat_nudge_at = sanitize_uint(
        "repeat_nudge_at",
        raw.repeat_nudge_at.clone(),
        0usize,
        log_path,
    );
    user.stream_interrupt_retries = sanitize_uint(
        "stream_interrupt_retries",
        raw.stream_interrupt_retries.clone(),
        0u32,
        log_path,
    );
}

/// 布尔键：`as_bool` 挡下字符串、数字与 null，非法值单条丢弃并落日志。
fn sanitize_bool(
    key: &str,
    value: Option<serde_json::Value>,
    log_path: Option<&Path>,
) -> Option<bool> {
    let value = value?;
    match value.as_bool() {
        Some(flag) => Some(flag),
        None => {
            crate::log_line(
                log_path,
                &format!("ignoring config.toml {key}: expected a boolean, got {value}"),
            );
            None
        }
    }
}

/// 解析 `config.toml` 的 `websearch` 段：每个键只认字符串（trim 后非空），非法值该键当未配并落日志 —— **绝不因一个键写错而整条链不工作**。
fn parse_websearch(raw: RawWebSearch, log_path: Option<&Path>) -> WebSearchConfig {
    let field = |key: &str, value: Option<serde_json::Value>| {
        sanitize_websearch_string(key, value, log_path)
    };
    let limit = |key: &str, value: Option<serde_json::Value>| {
        // `0` 合法 = 不限；负数 / 非整数 / 类型不对 只丢该条。
        sanitize_uint(key, value, 0u32, log_path)
    };
    WebSearchConfig {
        deepseek_key: field("websearch.deepseek_key", raw.deepseek_key),
        tavily_key: field("websearch.tavily_key", raw.tavily_key),
        yuanbao_key: field("websearch.yuanbao_key", raw.yuanbao_key),
        deepseek_monthly_limit: limit(
            "websearch.deepseek_monthly_limit",
            raw.deepseek_monthly_limit,
        ),
        tavily_monthly_limit: limit("websearch.tavily_monthly_limit", raw.tavily_monthly_limit),
        yuanbao_monthly_limit: limit(
            "websearch.yuanbao_monthly_limit",
            raw.yuanbao_monthly_limit,
        ),
    }
}

/// 单个 `websearch` 键：只认非空字符串；空串 / 纯空白规整成 `None`，其它类型丢弃并落日志。
fn sanitize_websearch_string(
    key: &str,
    value: Option<serde_json::Value>,
    log_path: Option<&Path>,
) -> Option<String> {
    let value = value?;
    match value.as_str() {
        Some(text) => Some(text.trim().to_string()).filter(|s| !s.is_empty()),
        None => {
            crate::log_line(
                log_path,
                &format!("ignoring config.toml {key}: expected a string, got {value}"),
            );
            None
        }
    }
}

/// 沙箱档位：只认 `rw` / `ro` / `off`（trim + 小写归一），其余值与类型一律丢弃并记日志。
fn sanitize_sandbox(value: Option<serde_json::Value>, log_path: Option<&Path>) -> Option<String> {
    let value = value?;
    match value.as_str() {
        Some(text) => match text.trim().to_ascii_lowercase().as_str() {
            "rw" | "ro" | "off" => Some(text.trim().to_ascii_lowercase()),
            _ => {
                crate::log_line(
                    log_path,
                    &format!(
                        "ignoring config.toml sandbox: \
                 expected \"rw\", \"ro\" or \"off\", got {value}"
                    ),
                );
                None
            }
        },
        None => {
            crate::log_line(
                log_path,
                &format!(
                    "ignoring config.toml sandbox: \
                 expected \"rw\", \"ro\" or \"off\", got {value}"
                ),
            );
            None
        }
    }
}

/// 沙箱凭据拒绝清单：只认字符串数组，逐项 trim 后非空才收；非数组或含非字符串项则整个键丢弃并记日志。
fn sanitize_credential_paths(
    value: Option<serde_json::Value>,
    log_path: Option<&Path>,
) -> Option<Vec<String>> {
    let value = value?;
    let Some(items) = value.as_array() else {
        crate::log_line(
            log_path,
            &format!(
                "ignoring config.toml sandbox_credential_paths: \
                 expected an array of strings, got {value}"
            ),
        );
        return None;
    };
    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(path) => paths.push(path.to_string()),
            None => {
                crate::log_line(
                    log_path,
                    &format!(
                        "ignoring config.toml sandbox_credential_paths: \
                         expected non-empty strings, got {item}"
                    ),
                );
                return None;
            }
        }
    }
    Some(paths)
}

/// 重试三字段逐项覆盖（均允许 0）。
fn parse_model_retry(raw: RawModelRetry, log_path: Option<&Path>) -> ModelRetryConfig {
    let mut retry = ModelRetryConfig::default();
    if let Some(n) = sanitize_uint("model_retry.max_attempts", raw.max_attempts, 0u32, log_path) {
        retry.max_attempts = n;
    }
    if let Some(n) = sanitize_uint(
        "model_retry.base_delay_ms",
        raw.base_delay_ms,
        0u64,
        log_path,
    ) {
        retry.base_delay_ms = n;
    }
    if let Some(n) = sanitize_uint("model_retry.max_delay_ms", raw.max_delay_ms, 0u64, log_path) {
        retry.max_delay_ms = n;
    }
    retry
}

/// 超时两字段逐项覆盖（均不允许 0）。
fn parse_model_timeout(raw: RawModelTimeout, log_path: Option<&Path>) -> ModelTimeoutConfig {
    let mut timeout = ModelTimeoutConfig::default();
    if let Some(n) = sanitize_uint(
        "model_timeout.connect_secs",
        raw.connect_secs,
        1u64,
        log_path,
    ) {
        timeout.connect_secs = n;
    }
    if let Some(n) = sanitize_uint("model_timeout.idle_secs", raw.idle_secs, 1u64, log_path) {
        timeout.idle_secs = n;
    }
    timeout
}

/// 「取无符号整数 + 落日志」的通用校验：`min` 是最小合法值（0 只给有显式语义的键），非法值只丢该条。
fn sanitize_uint<T>(
    path: &str,
    value: Option<serde_json::Value>,
    min: T,
    log_path: Option<&Path>,
) -> Option<T>
where
    T: TryFrom<u64> + PartialOrd + std::fmt::Display,
{
    let value = value?;
    match value.as_u64().and_then(|n| T::try_from(n).ok()) {
        Some(n) if n >= min => Some(n),
        _ => {
            crate::log_line(
                log_path,
                &format!(
                    "ignoring config.toml {path}: \
                 expected an integer >= {min}, got {value}"
                ),
            );
            None
        }
    }
}

/// 比例校验：必须**有限**且落 `(0, 1]`（上界含 1.0 —— 用满窗口才压是合法意图）；`None` = 未给/非法 ⇒ 用默认值。
fn sanitize_ratio(
    key: &str,
    value: Option<serde_json::Value>,
    log_path: Option<&Path>,
) -> Option<f64> {
    let value = value?;
    match value.as_f64() {
        Some(ratio) if ratio.is_finite() && ratio > 0.0 && ratio <= 1.0 => Some(ratio),
        _ => {
            crate::log_line(
                log_path,
                &format!(
                    "ignoring config.toml compaction.{key}: \
                 expected a ratio in (0, 1], got {value}"
                ),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ApiModel;
    use crate::test_env::{EnvRestore, env_lock};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("yushan_config_{tag}_{}_{}", std::process::id(), n))
    }

    /// 测试侧入口：把 JSON 文本喂给值解析器（诊断行不落盘）。
    fn parse_user_config(data: &str) -> Result<UserConfig, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(data)?;
        Ok(super::parse_user_config_value(value, None))
    }

    /// 直接构造 `Config`（不经 `from_env`）：本模块不读环境变量，因而无需 `env_lock`。
    fn test_config(model: &str) -> Config {
        Config {
            api_base: None,
            api_key: None,
            model: model.to_string(),
            cwd: PathBuf::from("/tmp"),
            provider: None,
            effort: None,
            user_model: None,
            role_model: None,
            role_effort: None,
            current_agent: None,
            meta_agent: None,
            registry: ProviderRegistry::new(),
            skills: Vec::new(),
            skills_omitted: 0,
            reasoning_effort: Some(DEFAULT_REASONING_EFFORT.to_string()),
            user_config: UserConfig::default(),
            log_path: None,
            user_config_path: None,
            model_factory: None,
            model_factory_for: None,
        }
    }

    /// 临时目录名含**进程内原子序号 + `process::id()`** —— 并行测试不得撞名。
    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_config_{name}_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 把一段 JSON 文本转成 TOML 写进临时 `config.toml`，返回 (目录, 文件路径)。调用方负责删目录。
    fn write_config(name: &str, content: &str) -> (PathBuf, PathBuf) {
        let dir = temp_dir(name);
        let path = dir.join("config.toml");
        let value: serde_json::Value =
            serde_json::from_str(content).expect("测试输入须是合法 JSON");
        std::fs::write(&path, ys_config::json_to_toml_string(&value)).unwrap();
        (dir, path)
    }

    /// 把日志槽钉在专属临时目录（须在 env_lock 下），否则非法值用例的诊断会污染 `~/.yushan/logs`。
    fn pin_log_dir() -> crate::logging::LogDirGuard {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("yushan_cfg_logs_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::logging::LogDirGuard::set(dir, crate::logging::LogDirSource::Override)
    }

    // 测试用的 dummy model
    struct DummyModel;

    #[async_trait::async_trait]
    impl ys_model::Model for DummyModel {
        fn model_id(&self) -> &str {
            "dummy"
        }
        async fn complete(
            &self,
            _request: ys_model::ModelRequest,
            _sink: &mut dyn ys_model::ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            unimplemented!("test dummy")
        }
    }

    /// `build_model_for_resolved` 未注册 factory ⇒ `Err`（fail-closed 的基础）；注册后按名字构造，名字不认识仍 `Err`。
    #[test]
    fn test_config_model_factory_for() {
        let _guard = env_lock();
        let mut config = Config::blank();
        config.api_base = Some("https://api.example.com".into());
        config.api_key = Some("sk-test".into());
        assert!(
            config.build_model_for_resolved(None, "anything", None).is_err(),
            "未注册 factory 时必须报错（fail-closed）"
        );
        config.set_model_factory_for(|_, _endpoint, name, _effort| {
            (name == "ok").then(|| Box::new(DummyModel) as Box<dyn ys_model::Model>)
        });
        assert!(config.build_model_for_resolved(None, "ok", None).is_ok());
        assert!(config.build_model_for_resolved(None, "nope", None).is_err());
    }

    /// 无配置文件 ⇒ 全默认（不读 env）。
    #[test]
    fn test_blank_config_is_all_default() {
        let config = Config::blank();
        assert!(!config.is_configured());
        assert!(config.build_model().is_none());
        assert!(config.registry.find_provider("deepseek").is_some());
        assert_eq!(config.reasoning_effort(), Some(DEFAULT_REASONING_EFFORT));
    }

    /// 推理强度只接受已知取值；大小写与空白归一化，非法值回落默认 `high`。
    #[test]
    fn reasoning_effort_is_optional_and_validated() {
        let _guard = env_lock();
        let _log = pin_log_dir();

        let (dir, path) = write_config("effort_low", r#"{"reasoning_effort": " LoW "}"#);
        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path);
        assert_eq!(config.reasoning_effort(), Some("low"));
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, path) = write_config(
            "effort_bogus",
            r#"{"reasoning_effort": "please-think-harder"}"#,
        );
        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path);
        assert_eq!(config.reasoning_effort(), Some(DEFAULT_REASONING_EFFORT));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `disable_thinking` 只看**生效档位是否为 `off`**，与 `reasoning_effort` 的派生独立。
    #[test]
    fn disable_thinking_tracks_off_level_only() {
        let _guard = env_lock();
        let mut config = test_config("deepseek-chat");

        assert!(!config.disable_thinking(), "默认 high 不得关闭思考");
        for level in [EffortLevel::High, EffortLevel::Low, EffortLevel::Max] {
            config.effort = Some(level);
            assert!(!config.disable_thinking(), "{level:?} 不是 off");
        }
        config.effort = Some(EffortLevel::Off);
        assert!(config.disable_thinking(), "会话覆盖 off ⇒ 关闭思考");

        // 配置层默认也能表达 off，不依赖会话覆盖。
        config.effort = None;
        let (dir, path) = write_config("effort_off", r#"{"reasoning_effort": "off"}"#);
        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path);
        assert!(
            config.disable_thinking(),
            "配置默认 off 也应关闭思考（与 /effort off 同义）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 有效强度：会话覆盖优先，清除覆盖后回落到配置默认（env 或 `high`）。
    #[test]
    fn effective_effort_prefers_override_then_default() {
        let _guard = env_lock();
        let mut config = test_config("deepseek-chat");

        assert_eq!(config.effective_reasoning_effort().as_deref(), Some("high"));
        assert_eq!(config.effective_effort_level(), Some(EffortLevel::High));

        config.effort = Some(EffortLevel::Max);
        assert_eq!(config.effective_reasoning_effort().as_deref(), Some("max"));
        assert_eq!(config.effective_effort_level(), Some(EffortLevel::Max));

        config.effort = None;
        assert_eq!(config.effective_reasoning_effort().as_deref(), Some("high"));

        let (dir, path) = write_config("effort_low", r#"{"reasoning_effort": "low"}"#);
        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path);
        assert_eq!(config.effective_reasoning_effort().as_deref(), Some("low"));
        config.effort = Some(EffortLevel::XHigh);
        assert_eq!(
            config.effective_reasoning_effort().as_deref(),
            Some("xhigh"),
            "覆盖优先于配置默认"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **M13**：`effective_model` 优先级 `user_model > role_model > model`；请求路径读者随之变。
    #[test]
    fn effective_model_prefers_user_then_role_then_config() {
        let _guard = env_lock();
        let mut config = Config::blank();
        config.model = "cfg-model".into();

        assert_eq!(config.effective_model(), "cfg-model", "无覆盖时回配置默认");

        config.role_model = Some("role-model".into());
        assert_eq!(
            config.effective_model(),
            "role-model",
            "角色 model 压过配置"
        );

        config.user_model = Some("user-model".into());
        assert_eq!(
            config.effective_model(),
            "user-model",
            "用户显式 model 压过角色 model"
        );

        config.user_model = None;
        config.role_model = None;
        assert_eq!(config.effective_model(), "cfg-model");
    }

    /// **R9**：三个读者同源 —— 角色 `effort: off` 时 `disable_thinking()` 必须为 `true`；`/effort` 仍压过角色。
    #[test]
    fn effort_readers_all_share_the_role_level() {
        let _guard = env_lock();
        let mut config = Config::blank();

        config.role_effort = Some(EffortLevel::Off);
        assert_eq!(
            config.effective_reasoning_effort().as_deref(),
            Some("off"),
            "角色档位必须进入有效强度"
        );
        assert_eq!(config.effective_effort_level(), Some(EffortLevel::Off));
        assert!(
            config.disable_thinking(),
            "角色 effort = off ⇒ 三读者中的 disable_thinking 也必须为 true"
        );

        // 用户 `/effort max` 压过角色档位。
        config.effort = Some(EffortLevel::Max);
        assert_eq!(config.effective_reasoning_effort().as_deref(), Some("max"));
        assert_eq!(config.effective_effort_level(), Some(EffortLevel::Max));
        assert!(!config.disable_thinking());

        // 无用户覆盖时，角色档位压过配置默认。
        config.effort = None;
        config.role_effort = Some(EffortLevel::Low);
        assert_eq!(config.effective_reasoning_effort().as_deref(), Some("low"));
        assert_eq!(config.effective_effort_level(), Some(EffortLevel::Low));
    }

    /// `context_window_for(name)` 与 `context_window()` 对当前 model 必须一致；未知模型回落默认窗口。
    #[test]
    fn test_context_window_for_matches_current_and_falls_back() {
        let _guard = env_lock();
        let config = Config::blank();
        assert_eq!(
            config.context_window_for(&config.model),
            config.context_window(),
            "按名查与按当前 model 查必须一致"
        );
        assert_eq!(
            config.context_window_for("definitely-not-a-real-model-xyz"),
            ys_component::RunLimits::default().context_window,
            "未知模型应回落默认窗口"
        );
    }

    #[test]
    fn test_config_model_factory() {
        let _guard = env_lock();

        let mut config = Config::blank();
        assert!(config.build_model().is_none());

        // 用凭证设置 config
        config.api_base = Some("https://api.example.com".into());
        config.api_key = Some("sk-test".into());

        // 没有 factory 时仍返回 None
        assert!(config.build_model().is_none());

        // 注册 factory
        config.set_model_factory(|cfg| {
            if cfg.api_base.is_some() && cfg.api_key.is_some() {
                Some(Box::new(DummyModel))
            } else {
                None
            }
        });

        assert!(config.build_model().is_some());
    }

    #[test]
    fn test_config_current_compat() {
        // from_env 会读 API_ENV_KEYS，与改写这些 key 的测试共享同一把锁。
        let _guard = env_lock();
        let mut config = Config::blank();
        config.provider = Some("deepseek".into());
        let compat = config.current_compat();
        assert!(compat.has_reasoning_content);
    }

    #[test]
    fn test_config_current_compat_unknown() {
        let _guard = env_lock();
        let config = Config::blank();
        // 未设置 provider -> "custom" -> standard
        let compat = config.current_compat();
        assert!(!compat.has_reasoning_content);
        assert!(!compat.tool_calls_as_text);
    }

    /// `accepts_reasoning_effort` 是**模型级**判定：provider 能力位 + 模型 id 可解析性两条门都要过，解析不出代际一律 fail-closed。
    #[test]
    fn test_accepts_reasoning_effort_is_model_level() {
        for (provider, model, expected) in [
            // provider 级能力位就不支持：模型名无关。
            ("deepseek", "deepseek-chat", false),
            ("deepseek", "glm-5.3", false),
            // `Verbatim` 方言没有模型级信息，信任能力位。
            ("opencode-go", "any-model", true),
            // GLM：能解析出代际就发（实测 5.2 及更早代际与 5.3 一样接受，只是档位集合不同）。
            ("glm", "glm-5.3", true),
            ("glm", "glm-5.3-flash", true),
            ("glm", "glm-5.2", true),
            // id 解析不出代际 ⇒ fail-closed。
            ("glm", "not-glm-at-all", false),
        ] {
            let mut config = test_config(model);
            config.provider = Some(provider.into());
            assert_eq!(
                config.accepts_reasoning_effort(),
                expected,
                "provider = {provider}, model = {model}"
            );
        }
    }

    /// 同一 provider 上 [`ProviderCompat::supports_reasoning_effort`] 与 `accepts_reasoning_effort` **必须可分**，否则模型级门控就白做。
    #[test]
    fn test_accepts_reasoning_effort_differs_from_provider_level() {
        let mut config = test_config("some-unknown-id");
        config.provider = Some("glm".into());
        assert!(
            config.current_compat().supports_reasoning_effort,
            "provider 级：GLM 端点接受该字段"
        );
        assert!(
            !config.accepts_reasoning_effort(),
            "模型级：id 解析不出 GLM 代际 ⇒ fail-closed"
        );
    }

    /// `request_headers` 跟着 `provider` / `api_base` 走：给别家多带无谓的头只会污染请求。
    #[test]
    fn test_config_request_headers_track_provider_and_base() {
        let mut config = test_config("deepseek-chat");
        assert!(config.request_headers().is_empty(), "未登录时无额外头");

        config.provider = Some("opencode-go".into());
        config.api_base = Some("https://opencode.ai/zen/go/v1".into());
        let headers = config.request_headers();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, crate::provider::OPENCODE_SESSION_HEADER);

        // env 直连：`provider` 缺席，仅凭 api_base 也得带上。
        config.provider = None;
        assert_eq!(config.request_headers().len(), 1);

        config.api_base = Some("https://api.deepseek.com".into());
        assert!(config.request_headers().is_empty());
    }

    #[test]
    fn test_startup_recovery_from_auth() {
        let _guard = env_lock();

        // 准备一个含 deepseek 凭证的临时 config.toml
        let dir = std::env::temp_dir().join("yushan_test_startup_recovery");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join("config.toml");

        std::fs::write(
            &auth_path,
            r#"[providers.deepseek]
api_base = "https://api.deepseek.com"
api_key = "sk-test-recovery"
model = "deepseek-chat"
"#,
        )
        .unwrap();

        // 用无环境变量（未配置）的方式创建 Config

        let mut config = Config::blank();
        config.registry.set_auth_override(auth_path);
        config.registry.load_auth();

        // 模拟 main.rs 的恢复循环
        if !config.is_configured() {
            for provider in config.registry.providers() {
                if let Some(entry) = config.registry.auth_for(&provider.name) {
                    config.api_base = Some(entry.api_base.clone());
                    config.api_key = Some(entry.api_key.clone());
                    config.model = entry.model.clone();
                    config.provider = Some(provider.name.clone());
                    break;
                }
            }
        }

        assert!(config.is_configured());
        assert_eq!(config.api_base.as_deref(), Some("https://api.deepseek.com"));
        assert_eq!(config.api_key.as_deref(), Some("sk-test-recovery"));
        assert_eq!(config.model, "deepseek-chat");
        assert_eq!(config.provider.as_deref(), Some("deepseek"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- context_window 三级解析 + config.toml ----

    /// **三级优先级逐级命中**，且三个探针都能区分相邻两级。
    #[test]
    fn test_context_window_three_levels() {
        let (dir, path) = write_config(
            "three_levels",
            r#"{
                "context_window": { "MiniMax-M3": 555000, "deepseek-chat": 64000 }
            }"#,
        );

        let mut config = test_config("MiniMax-M3");
        config.load_user_config(&path);
        assert_eq!(
            config.context_window(),
            555_000,
            "① config.toml 覆盖应压过 ② 内置表"
        );

        config.model = "MiniMax-M2.7".into();
        assert_eq!(config.context_window(), 204_800, "② 内置表应压过 ③ 默认值");

        config.model = "unknown-model".into();
        assert_eq!(
            config.context_window(),
            1_000_000,
            "③ 未知 model 回退 RunLimits 默认"
        );

        // 同一份文件里 deepseek-chat 也被覆盖（**按 model 查表**，不是存在任何覆盖就全局生效）。
        config.model = "deepseek-chat".into();
        assert_eq!(config.context_window(), 64_000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 窗口值与来源**成对**正确：四级各一条断言。
    #[test]
    fn test_context_window_source_matches_each_level() {
        // ① 用户级 `config.toml` 覆盖（最具体）。
        let (dir, path) = write_config(
            "window_source",
            r#"{
                "context_window": { "MiniMax-M3": 258400 }
            }"#,
        );
        let mut config = test_config("MiniMax-M3");
        config.load_user_config(&path);

        assert_eq!(
            config.context_window_with_source(),
            (258_400, ContextWindowSource::UserOverride),
            "① 用户覆盖：值与来源都要对"
        );

        // ② provider 目录自己报的窗口 —— 压过 ③ 内置表。
        config.registry.seed_cached_catalog(
            "https://api.minimax.chat/v1",
            &[ApiModel {
                id: "MiniMax-M2.7".into(),
                owned_by: None,
                name: None,
                context_window: Some(400_000),
                kind: None,
                api: None,
            }],
        );
        config.model = "MiniMax-M2.7".into();
        assert_eq!(
            config.context_window_with_source(),
            (400_000, ContextWindowSource::ProviderCatalog),
            "② 目录应压过 ③ 内置表"
        );

        // ③ 内建兜底表（目录报不出窗口时）。
        config
            .registry
            .seed_cached_catalog("https://api.minimax.chat/v1", &[]);
        assert_eq!(
            config.context_window_with_source(),
            (204_800, ContextWindowSource::BuiltinTable),
            "③ 内置表：值与来源都要对"
        );

        // ④ 兜底默认值（谁都没报过）。
        config.model = "unknown-model-xyz".into();
        assert_eq!(
            config.context_window_with_source(),
            (
                ys_component::RunLimits::default().context_window,
                ContextWindowSource::Default
            ),
            "⑤ 未知 model 且无 provider 兜底 ⇒ 回退默认值"
        );

        // provider 级兜底：目录与内置表都报不出时，本地服务用 128K 而非全局 1M。
        let mut local = test_config("some-unlisted-model");
        local.provider = Some("strata".into());
        assert_eq!(
            local.context_window_with_source(),
            (131_072, ContextWindowSource::ProviderFallback),
            "本地服务的真实窗口远小于 1M，按 1M 算就不会压缩"
        );
        // 未设 provider / 不识别的 provider ⇒ 仍回退全局默认。
        local.provider = None;
        assert_eq!(
            local.context_window_with_source().1,
            ContextWindowSource::Default
        );
        local.provider = Some("unknown-provider".into());
        assert_eq!(
            local.context_window_with_source().1,
            ContextWindowSource::Default
        );

        // 窗口值与来源**必须出自同一次判定**：老接口拿到的值要和成对接口一致。
        for model in ["MiniMax-M3", "MiniMax-M2.7", "unknown-model-xyz"] {
            let (window, _) = config.context_window_with_source_for(model);
            assert_eq!(
                config.context_window_for(model),
                window,
                "窗口值与来源不得漂移：{model}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/context` 的写盘：新增覆盖能读回，且**未知键与其它用户配置必须保留**（读-改-写不得整份重写）。
    #[test]
    fn test_set_context_window_override_persists_and_preserves_other_keys() {
        let dir = temp_dir("ctx_override_persist");
        let path = dir.join("config.toml");
        // 预置一个未知键 + 一条其它已知配置：写窗口时它们都不得消失。
        std::fs::write(
            &path,
            r#"# 用户注释
max_rounds = 7
some_future_key = "keep"
[context_window]
other-model = 1024
"#,
        )
        .unwrap();

        let mut config = test_config("harness-model");
        config.set_user_config_path(path.clone());
        config.load_user_config(&path);
        config.set_context_window_override("harness-model", Some(65_536));

        // 读回来：新条目在，老条目也在。
        let mut reloaded = test_config("harness-model");
        reloaded.set_user_config_path(path.clone());
        reloaded.load_user_config(&path);
        assert_eq!(
            reloaded.context_window_with_source(),
            (65_536, ContextWindowSource::UserOverride),
            "写盘后重启应生效"
        );
        assert_eq!(reloaded.context_window_for("other-model"), 1_024);
        assert_eq!(reloaded.max_rounds(), 7, "其它用户配置不得被写丢");

        // 未知键与注释必须原样保留（`toml_edit` 单键编辑，不整份重写）。
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("some_future_key"), "未知键不得被丢掉：{raw}");
        assert!(raw.contains("# 用户注释"), "注释不得被丢掉：{raw}");

        // 清除覆盖：条目消失，其它键仍在。
        let existed = config.set_context_window_override("harness-model", None);
        assert!(existed, "刚写过，删时必须报告曾经存在");
        let mut cleared = test_config("harness-model");
        cleared.set_user_config_path(path.clone());
        cleared.load_user_config(&path);
        assert_ne!(
            cleared.context_window_with_source().1,
            ContextWindowSource::UserOverride,
            "清除后不得再命中用户覆盖"
        );
        assert_eq!(cleared.max_rounds(), 7, "清除窗口不得动其它键");

        // 不存在的覆盖 ⇒ 返回 `false`（供 `/context default` 报「本来就没设」）。
        let mut scorer = test_config("harness-model");
        scorer.set_user_config_path(dir.join("scratch.toml"));
        assert!(!scorer.set_context_window_override("never-set", None));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 文件不存在 → 全默认，且**不 panic**（也不阻断启动）。
    #[test]
    fn test_context_window_missing_file_is_all_default() {
        let dir = temp_dir("missing_file");
        let path = dir.join("no_such_config.toml");
        assert!(!path.exists());

        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path);

        assert_eq!(config.context_window(), 1_000_000);
        assert_eq!(
            config.compact_policy(),
            ys_component::CompactPolicy::default()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **畸形 TOML 不 panic**：整份忽略，调用前状态原样保留。
    #[test]
    fn test_malformed_json_is_ignored_without_panic() {
        let dir = temp_dir("malformed");
        let path = dir.join("config.toml");
        std::fs::write(&path, "this is = not = toml [[[").unwrap();

        let mut config = test_config("MiniMax-M3");
        config.load_user_config(&path);

        // 整份回退：内置表仍然生效（说明只是「用户覆盖没读到」，不是崩掉）
        assert_eq!(config.context_window(), 1_000_000);
        assert_eq!(config.compact_policy().trigger_ratio, 0.85);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空文件 / 段形状不对同样只落日志、不 panic。
    #[test]
    fn test_wrong_shaped_json_is_ignored() {
        for (name, content) in [
            ("empty", ""),
            ("scalar", "42"),
            // context_window 是字符串而非表
            ("bad_section", "context_window = \"128000\""),
        ] {
            let dir = temp_dir(name);
            let path = dir.join("config.toml");
            std::fs::write(&path, content).unwrap();
            let mut config = test_config("MiniMax-M3");
            config.load_user_config(&path);
            assert_eq!(config.context_window(), 1_000_000, "case {name} 应整份回退");
            assert_eq!(
                config.compact_policy(),
                ys_component::CompactPolicy::default(),
                "case {name}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// **值非法被忽略**，且只丢非法那一条 —— 同文件里的合法条目照常生效。
    #[test]
    fn test_invalid_entries_are_dropped_individually() {
        let (dir, path) = write_config(
            "invalid_values",
            r#"{
                "context_window": {
                    "good-model": 200000,
                    "negative": -5,
                    "zero": 0,
                    "string": "128000",
                    "float": 1.5,
                    "bool": true,
                    "null": null,
                    "object": {}
                }
            }"#,
        );

        let mut config = test_config("good-model");
        config.load_user_config(&path);

        assert_eq!(config.context_window(), 200_000, "合法条目必须留下");
        for bad in [
            "negative", "zero", "string", "float", "bool", "null", "object",
        ] {
            config.model = bad.into();
            assert_eq!(
                config.context_window(),
                1_000_000,
                "非法条目 {bad} 应被丢弃（回退默认），而非生效"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `compaction` 只给 `trigger_ratio` 时，`keep_ratio` 仍为默认（两个比例**逐字段独立**）。
    #[test]
    fn test_compaction_partial_override_keeps_other_defaults() {
        let (dir, path) = write_config(
            "compaction_partial",
            r#"{"compaction": {"trigger_ratio": 0.70}}"#,
        );

        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path);
        let policy = config.compact_policy();

        assert_eq!(policy.trigger_ratio, 0.70);
        assert_eq!(policy.keep_ratio, 0.10, "未给的比例必须保持默认");

        // 再补一份只给 keep_ratio 的，验证对称方向
        let (dir2, path2) = write_config(
            "compaction_partial_keep",
            r#"{"compaction": {"keep_ratio": 0.05}}"#,
        );
        let mut config2 = test_config("deepseek-chat");
        config2.load_user_config(&path2);
        let policy2 = config2.compact_policy();
        assert_eq!(policy2.trigger_ratio, 0.85, "未给的比例必须保持默认");
        assert_eq!(policy2.keep_ratio, 0.05);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// 比例越界 / 类型不对 → 落日志后忽略，回退默认值（不得 panic、不得生效）。
    #[test]
    fn test_invalid_ratios_are_ignored() {
        for (name, content) in [
            ("ratio_zero", r#"{"compaction": {"trigger_ratio": 0}}"#),
            (
                "ratio_negative",
                r#"{"compaction": {"trigger_ratio": -0.5}}"#,
            ),
            ("ratio_above_one", r#"{"compaction": {"keep_ratio": 1.5}}"#),
            ("ratio_string", r#"{"compaction": {"keep_ratio": "0.5"}}"#),
            ("ratio_null", r#"{"compaction": {"keep_ratio": null}}"#),
        ] {
            let (dir, path) = write_config(name, content);
            let mut config = test_config("deepseek-chat");
            config.load_user_config(&path);
            assert_eq!(
                config.compact_policy(),
                ys_component::CompactPolicy::default(),
                "case {name} 应回退默认策略"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// 边界合法值：`trigger_ratio = 1.0`（用满窗口才压缩）是合法意图，不得被丢弃。
    #[test]
    fn test_ratio_one_is_accepted() {
        let (dir, path) = write_config("ratio_one", r#"{"compaction": {"trigger_ratio": 1.0}}"#);
        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path);
        assert_eq!(config.compact_policy().trigger_ratio, 1.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 未知字段被忽略（向后兼容：将来加字段不破坏旧 app）。
    #[test]
    fn test_unknown_fields_are_ignored() {
        let (dir, path) = write_config(
            "unknown_fields",
            r#"{
                "context_window": {"deepseek-chat": 64000},
                "future_section": {"whatever": 1},
                "top_level": 42
            }"#,
        );
        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path);
        assert_eq!(config.context_window(), 64_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 重载语义：第二次 `load_user_config` **替换**（而非叠加）上一次的覆盖。
    #[test]
    fn test_reload_replaces_previous_overrides() {
        let (dir_a, path_a) = write_config(
            "reload_a",
            r#"{"context_window": {"deepseek-chat": 64000}}"#,
        );
        let (dir_b, path_b) = write_config("reload_b", r#"{"context_window": {}}"#);

        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path_a);
        assert_eq!(config.context_window(), 64_000);

        config.load_user_config(&path_b);
        assert_eq!(
            config.context_window(),
            1_000_000,
            "第二次加载必须整体替换，旧覆盖不得残留"
        );

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// 默认路径是 `~/.yushan/config.toml`（**不是** app 会覆盖的 `state.toml`）；持锁是因为别处测试会改写 `HOME`。
    #[test]
    fn test_default_user_config_path_shape() {
        let _guard = env_lock();
        let path = Config::default_user_config_path().expect("测试环境应有 HOME");
        assert!(path.ends_with(".yushan/config.toml"), "{path:?}");
        assert!(!path.ends_with("state.toml"));
    }

    /// 解析层与 `state.toml` 的隔离：`load_user_config` 绝不写盘。
    #[test]
    fn test_load_user_config_does_not_write() {
        let (dir, path) = write_config(
            "readonly",
            r#"{"context_window": {"deepseek-chat": 64000}}"#,
        );
        let before = std::fs::read_to_string(&path).unwrap();
        let entries_before = std::fs::read_dir(&dir).unwrap().count();

        let mut config = test_config("deepseek-chat");
        config.load_user_config(&path);

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "文件不得被改写"
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            entries_before,
            "不得在目录里多出 state.toml 之类的文件"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 在 `root/<command>/SKILL.md` 落一份 skill。
    fn write_skill(root: &std::path::Path, command: &str, content: &str) {
        let dir = root.join(command);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), content).unwrap();
    }

    /// `from_env` 起步时**零 skill**（扫描是启动期显式的一步，不是构造副作用）。
    #[test]
    fn skills_start_empty_and_empty_roots_are_silent() {
        let _guard = env_lock();

        let mut config = Config::blank();
        assert!(config.skills.is_empty(), "构造时不该有 skill");
        assert_eq!(config.skills_omitted, 0);

        let dir = temp_dir("skills_empty");
        let missing = dir.join("no_such_root");
        let model_before = config.model.clone();

        let diags = config.load_skills(&[missing, dir.clone()]);
        assert!(diags.is_empty(), "空根不产诊断：{diags:?}");
        assert!(config.skills.is_empty());
        assert_eq!(config.skills_omitted, 0);
        assert_eq!(config.model, model_before, "load_skills 不得碰别的字段");
        assert_eq!(config.cwd, std::env::current_dir().unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `load_skills` 同名时 project 胜（`roots[0]` = project）—— 守的是 `scan` 的 scope-by-position 契约，**不是** [`Config::default_skill_roots`] 的顺序。
    #[test]
    fn load_skills_respects_root_order_project_wins() {
        let _guard = env_lock();

        let project = temp_dir("skills_proj");
        let user = temp_dir("skills_user");
        write_skill(
            &project,
            "git-status",
            "---\nname: 项目版\ndescription: 项目级描述\n---\n项目正文\n",
        );
        write_skill(
            &user,
            "git-status",
            "---\nname: 用户版\ndescription: 用户级描述\n---\n用户正文\n",
        );

        let mut config = Config::blank();
        // **project 在前** —— 与 `default_skill_roots` 同序。
        let diags = config.load_skills(&[project.clone(), user.clone()]);

        assert_eq!(config.skills.len(), 1, "同名只留一条");
        assert_eq!(config.skills[0].description, "项目级描述");
        assert_eq!(config.skills[0].path, project.join("git-status/SKILL.md"));
        assert_eq!(diags.len(), 1, "遮蔽恰好一条诊断：{diags:?}");

        let _ = std::fs::remove_dir_all(&project);
        let _ = std::fs::remove_dir_all(&user);
    }

    /// **`default_skill_roots` 的顺序是语义**：第一条**必须**是 `<cwd>/.yushan/skills`，第二条才是 `~/.yushan/skills`；且**不扫 `.claude`**。
    #[test]
    fn default_skill_roots_are_project_first_and_never_claude() {
        let _guard = env_lock();
        let _env = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        let home = unique_tmp_dir("skills_home");
        // SAFETY: 调用方持有 env_lock，独占这两个 key 的修改与恢复。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }

        let cwd = std::path::Path::new("/work/proj");
        let roots = Config::default_skill_roots(cwd);
        assert_eq!(roots.len(), 2, "有 HOME 时两条根：{roots:?}");
        assert_eq!(
            roots[0],
            PathBuf::from("/work/proj/.yushan/skills"),
            "第一条必须是项目级（`scan` 靠位置判 project）"
        );
        assert_eq!(
            roots[1],
            home.join(".yushan").join("skills"),
            "第二条才是用户级"
        );
        assert!(
            roots
                .iter()
                .all(|r| !r.to_string_lossy().contains(".claude")),
            "不扫 `.claude/skills`（设计 D2）：{roots:?}"
        );

        // 无 HOME / USERPROFILE ⇒ 只剩项目那一条（不得凭空造出相对路径根）。
        unsafe {
            std::env::remove_var("HOME");
        }
        assert_eq!(
            Config::default_skill_roots(cwd),
            vec![PathBuf::from("/work/proj/.yushan/skills")]
        );
    }

    /// **`cwd == $HOME` 时去重**：不去重则 `scan` 把每个 skill 收两遍，每条都产一条**假的**遮蔽诊断。
    #[test]
    fn default_skill_roots_dedup_when_cwd_is_home() {
        let _guard = env_lock();
        let home = unique_tmp_dir("skills_home_dedup");
        let home_str = home.to_string_lossy().into_owned();
        let _env = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        // SAFETY: 调用方持有 env_lock，独占这两个 key 的修改与恢复。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }

        // cwd == $HOME ⇒ 两条根同一路径，去重成一条。
        let roots = Config::default_skill_roots(std::path::Path::new(&home_str));
        assert_eq!(
            roots,
            vec![home.join(".yushan").join("skills")],
            "cwd == HOME 时只应有一条根（去重）：{roots:?}"
        );

        // cwd != $HOME ⇒ 仍是两条，且 project 在前（顺序语义不变）。
        let roots = Config::default_skill_roots(std::path::Path::new("/work/proj"));
        assert_eq!(roots.len(), 2, "cwd != HOME 时两条根：{roots:?}");
        assert_eq!(
            roots[0],
            PathBuf::from("/work/proj/.yushan/skills"),
            "project 仍必须在第一条"
        );
        assert_eq!(roots[1], home.join(".yushan").join("skills"));
    }

    // 这些用例直接调 `parse_user_config`（传 JSON 字符串），**不碰文件系统**。

    /// `max_rounds`：合法正整数被采纳；缺省回落 `u32::MAX`（= 不设）。
    #[test]
    fn test_max_rounds_adopted_and_default_is_unset() {
        let mut config = test_config("deepseek-chat");
        assert_eq!(config.max_rounds(), u32::MAX, "缺省 = 不设");
        assert_ne!(
            config.max_rounds(),
            ys_component::RunLimits::default().max_rounds,
            "app 产品默认必须与库的保守默认（10）分离（防恒真）"
        );

        config.user_config = parse_user_config(r#"{"max_rounds": 42}"#).unwrap();
        assert_eq!(config.max_rounds(), 42, "合法正整数应被采纳");
    }

    /// `max_rounds` 非法值**逐条丢弃**，且**只丢该条**（同文件其他项照常生效）。
    #[test]
    fn test_max_rounds_invalid_dropped_individually() {
        for (name, value) in [
            ("zero", "0"),
            ("negative", "-3"),
            ("float", "1.5"),
            ("string", "\"100\""),
            ("null", "null"),
            ("bool", "true"),
            ("object", "{}"),
            ("array", "[1, 2]"),
        ] {
            let json = format!(r#"{{"max_rounds": {value}}}"#);
            let user = parse_user_config(&json).unwrap();
            assert_eq!(user.max_rounds, None, "case {name} 应被丢弃");
        }

        // 只丢该条：非法 `max_rounds` 不影响同一份文件里的 `context_window`。
        let user =
            parse_user_config(r#"{"max_rounds": 0, "context_window": {"deepseek-chat": 64000}}"#)
                .unwrap();
        assert_eq!(user.max_rounds, None, "非法 max_rounds 应被丢弃");
        assert_eq!(
            user.windows.get("deepseek-chat"),
            Some(&64_000),
            "同文件其他项必须照常生效"
        );
    }

    /// `max_turn_duration_secs`：合法正整数被采纳；缺省 = 48h；`0` / 非法类型回落默认。
    #[test]
    fn test_max_turn_duration_adopted_and_default() {
        let mut config = test_config("deepseek-chat");
        assert_eq!(
            config.max_turn_duration(),
            std::time::Duration::from_secs(172_800),
            "缺省 = 48h"
        );

        config.user_config = parse_user_config(r#"{"max_turn_duration_secs": 3600}"#).unwrap();
        assert_eq!(
            config.max_turn_duration(),
            std::time::Duration::from_secs(3600)
        );

        for (name, value) in [
            ("zero", "0"),
            ("negative", "-1"),
            ("float", "1.5"),
            ("string", "\"3600\""),
            ("null", "null"),
        ] {
            let json = format!(r#"{{"max_turn_duration_secs": {value}}}"#);
            let user = parse_user_config(&json).unwrap();
            assert_eq!(user.max_turn_duration_secs, None, "case {name} 应被丢弃");
        }
    }

    /// `follow_up_on_commit`：`true` / `false` 被采纳，缺失为 `None`，非法值丢弃但不 panic。
    #[test]
    fn test_follow_up_on_commit_parsed_from_config() {
        let user = parse_user_config(r#"{"follow_up_on_commit": true}"#).unwrap();
        assert_eq!(user.follow_up_on_commit, Some(true));

        let user = parse_user_config(r#"{"follow_up_on_commit": false}"#).unwrap();
        assert_eq!(user.follow_up_on_commit, Some(false));

        let user = parse_user_config("{}").unwrap();
        assert_eq!(user.follow_up_on_commit, None, "缺失 ⇒ None（默认关）");

        for (name, value) in [
            ("string", "\"yes\""),
            ("number", "1"),
            ("null", "null"),
            ("object", "{}"),
        ] {
            let json = format!(r#"{{"follow_up_on_commit": {value}}}"#);
            let user = parse_user_config(&json).unwrap();
            assert_eq!(user.follow_up_on_commit, None, "case {name} 应被丢弃");
        }

        // 只丢该条：非法值不影响同一份文件里的其他项。
        let user = parse_user_config(
            r#"{"follow_up_on_commit": "yes", "context_window": {"deepseek-chat": 64000}}"#,
        )
        .unwrap();
        assert_eq!(user.follow_up_on_commit, None);
        assert_eq!(user.windows.get("deepseek-chat"), Some(&64_000));
    }

    /// `Config::follow_up_on_commit()` 只认 `config.toml`，未配置时**默认关**。
    #[test]
    fn test_follow_up_on_commit_reads_config_only() {
        let config = test_config("deepseek-chat");
        assert!(!config.follow_up_on_commit(), "默认必须关");

        let mut config = test_config("deepseek-chat");
        config.user_config = parse_user_config(r#"{"follow_up_on_commit": true}"#).unwrap();
        assert!(config.follow_up_on_commit());

        config.user_config = parse_user_config(r#"{"follow_up_on_commit": false}"#).unwrap();
        assert!(!config.follow_up_on_commit());
    }

    /// `memory`：`true` / `false` 被采纳，缺失为 `None`，非法值丢弃但不 panic。
    #[test]
    fn test_memory_parsed_from_config() {
        let user = parse_user_config(r#"{"memory": true}"#).unwrap();
        assert_eq!(user.memory, Some(true));

        let user = parse_user_config(r#"{"memory": false}"#).unwrap();
        assert_eq!(user.memory, Some(false));

        let user = parse_user_config("{}").unwrap();
        assert_eq!(user.memory, None, "缺失 ⇒ None（默认关）");

        for (name, value) in [
            ("string", "\"yes\""),
            ("number", "1"),
            ("null", "null"),
            ("object", "{}"),
        ] {
            let json = format!(r#"{{"memory": {value}}}"#);
            let user = parse_user_config(&json).unwrap();
            assert_eq!(user.memory, None, "case {name} 应被丢弃");
        }

        // 只丢该条：非法值不影响同一份文件里的其他项。
        let user = parse_user_config(r#"{"memory": "yes", "follow_up_on_commit": true}"#).unwrap();
        assert_eq!(user.memory, None);
        assert_eq!(user.follow_up_on_commit, Some(true));
    }

    /// `learn_enabled()` 缺省开；变异靶：缺省改成 `false` ⇒ 本用例变红。
    #[test]
    fn test_learn_enabled_defaults_to_true() {
        let config = test_config("deepseek-chat");
        assert!(config.learn_enabled(), "缺省必须开");

        let mut config = test_config("deepseek-chat");
        config.user_config = parse_user_config(r#"{"learn": false}"#).unwrap();
        assert!(!config.learn_enabled(), "显式关得掉");
    }

    /// P1-3：画像落点随 `--config` 派生（`main` 播种），未播种时回落 `$HOME/.yushan`。
    #[test]
    fn user_profile_path_follows_the_config_dir() {
        let _guard = crate::test_env::env_lock();
        let _env = crate::test_env::EnvRestore::capture(&["HOME", "USERPROFILE"]);
        let home = unique_tmp_dir("profile_home");
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }
        assert_eq!(
            user_profile_path(),
            Some(home.join(".yushan").join("USER.md")),
            "未播种 ⇒ 回落 $HOME/.yushan/USER.md"
        );

        let other = unique_tmp_dir("profile_config_dir");
        set_user_profile_path(other.join("USER.md"));
        assert_eq!(
            user_profile_path(),
            Some(other.join("USER.md")),
            "--config 换目录 ⇒ 画像跟着走"
        );
        // 真还原：槽是进程级的，留着会污染同进程的其它用例。
        clear_user_profile_path();
    }

    /// 两个开关的缺省都是**开**（自学习 + 记忆），各自可单独关掉。
    #[test]
    fn learn_and_memory_default_to_on() {
        let config = test_config("deepseek-chat");
        assert!(config.learn_enabled());
        assert!(config.memory_enabled());
    }

    /// `memory_enabled()` 缺省开；变异靶：缺省改成 `false` ⇒ 本用例变红。
    #[test]
    fn test_memory_enabled_reads_config_only() {
        let config = test_config("deepseek-chat");
        assert!(config.memory_enabled(), "默认必须开");

        let mut config = test_config("deepseek-chat");
        config.user_config = parse_user_config(r#"{"memory": true}"#).unwrap();
        assert!(config.memory_enabled());
        config.user_config = parse_user_config(r#"{"memory": false}"#).unwrap();
        assert!(!config.memory_enabled(), "显式关得掉");
    }

    /// T13：`[runtime].max_processes` 缺省 `None`、合法值采纳、非法值回落 `None`（装配期回落 128）。
    #[test]
    fn test_max_processes_parsed_from_config() {
        assert_eq!(parse_user_config("{}").unwrap().max_processes, None);
        assert_eq!(
            parse_user_config(r#"{"runtime": {"max_processes": 48}}"#)
                .unwrap()
                .max_processes,
            Some(48)
        );
        for bad in ["1", "0", "-3", "\"64\"", "true", "null", "1.5"] {
            let raw = format!(r#"{{"runtime": {{"max_processes": {bad}}}}}"#);
            assert_eq!(
                parse_user_config(&raw).unwrap().max_processes,
                None,
                "非法值必须回落默认：{bad}"
            );
        }
    }

    /// `sandbox`：`rw` / `ro` / `off` 被采纳（trim + 小写归一），缺失为 `None`，其它值与类型丢弃并记日志。
    #[test]
    fn test_sandbox_parsed_from_config() {
        for value in ["rw", "ro", "off", " RW ", "Ro", " OFF "] {
            let user = parse_user_config(&format!(r#"{{"sandbox": "{value}"}}"#)).unwrap();
            let normalized = value.trim().to_ascii_lowercase();
            assert_eq!(
                user.sandbox.as_deref(),
                Some(normalized.as_str()),
                "合法值必须被采纳并归一；raw = {value:?}"
            );
        }

        assert_eq!(
            parse_user_config("{}").unwrap().sandbox,
            None,
            "缺失 ⇒ None（由 Exec::detect 回落默认 rw）"
        );

        for (name, value) in [
            ("string", "\"bogus\""),
            ("number", "1"),
            ("bool", "true"),
            ("null", "null"),
            ("object", "{}"),
        ] {
            let user = parse_user_config(&format!(r#"{{"sandbox": {value}}}"#)).unwrap();
            assert_eq!(user.sandbox, None, "case {name} 应被丢弃");
        }

        // 只丢该条：非法值不影响同一份文件里的其他项。
        let user = parse_user_config(r#"{"sandbox": "bogus", "memory": true}"#).unwrap();
        assert_eq!(user.sandbox, None);
        assert_eq!(user.memory, Some(true));
    }

    /// 非法 `sandbox` 必须**记一行日志**（不是静默忽略）、且被丢弃。
    #[test]
    fn test_sandbox_invalid_value_logs() {
        let dir = temp_dir("sandbox_invalid_log");
        let log = dir.join("debug.jsonl");

        let user = super::parse_user_config_value(
            serde_json::json!({"sandbox": "bogus"}),
            Some(log.as_path()),
        );
        assert_eq!(user.sandbox, None, "非法值必须被丢弃");

        let text = std::fs::read_to_string(&log).expect("非法值必须落一行诊断");
        assert!(
            text.contains("sandbox") && text.contains("bogus"),
            "日志须说明被忽略的键与值；log = {text}"
        );

        // 非字符串（数字）同样记日志。
        let log2 = dir.join("debug2.jsonl");
        let user =
            super::parse_user_config_value(serde_json::json!({"sandbox": 1}), Some(log2.as_path()));
        assert_eq!(user.sandbox, None, "非字符串必须被丢弃");
        let text2 = std::fs::read_to_string(&log2).expect("非字符串必须落一行诊断");
        assert!(
            text2.contains("sandbox"),
            "日志须点名 sandbox 键；log = {text2}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Config::sandbox_policy()` 读 `config.toml` 的 `sandbox`；未给 ⇒ `None`。
    #[test]
    fn test_sandbox_policy_reads_config() {
        let mut config = test_config("deepseek-chat");
        assert_eq!(config.sandbox_policy(), None, "未配置 ⇒ None");
        config.user_config = parse_user_config(r#"{"sandbox": "ro"}"#).unwrap();
        assert_eq!(config.sandbox_policy(), Some("ro"));
        config.user_config = parse_user_config(r#"{"sandbox": "off"}"#).unwrap();
        assert_eq!(config.sandbox_policy(), Some("off"));
    }

    /// `sandbox_credential_paths`：只收字符串数组，逐项保留；非数组 / 项非字符串 ⇒ 整键丢弃。
    #[test]
    fn test_sandbox_credential_paths_parsing() {
        // 未给 ⇒ None（由调用方用默认清单）。
        assert_eq!(
            parse_user_config("{}").unwrap().sandbox_credential_paths,
            None
        );
        // 正常数组：逐项保留。
        let user = parse_user_config(r#"{"sandbox_credential_paths": ["~/.ssh", "~/secret"]}"#)
            .unwrap();
        assert_eq!(
            user.sandbox_credential_paths,
            Some(vec!["~/.ssh".to_string(), "~/secret".to_string()])
        );
        // 空数组合法（= 一条不拒）。
        let empty = parse_user_config(r#"{"sandbox_credential_paths": []}"#).unwrap();
        assert_eq!(empty.sandbox_credential_paths, Some(Vec::new()));
        // 非数组 / 含非法项 ⇒ 整键丢弃（宁可回默认清单，不静默放开）。
        for bad in [
            r#"{"sandbox_credential_paths": "~/.ssh"}"#,
            r#"{"sandbox_credential_paths": ["~/.ssh", 1]}"#,
            r#"{"sandbox_credential_paths": [""]}"#,
        ] {
            assert_eq!(
                parse_user_config(bad).unwrap().sandbox_credential_paths,
                None,
                "bad = {bad}"
            );
        }
    }

    /// `model_retry` **逐字段独立**覆盖：只给一项时另两项仍是默认；`max_attempts: 0` 合法。
    #[test]
    fn test_model_retry_independent_fields() {
        // 缺省全默认。
        let config = test_config("deepseek-chat");
        assert_eq!(config.model_retry(), ModelRetryConfig::default());
        assert_eq!(
            config.model_retry(),
            ModelRetryConfig {
                max_attempts: 5,
                base_delay_ms: 500,
                max_delay_ms: 30_000,
            }
        );

        // 只给 base_delay_ms ⇒ 另两项保持默认。
        let user = parse_user_config(r#"{"model_retry": {"base_delay_ms": 1000}}"#).unwrap();
        assert_eq!(
            user.model_retry,
            ModelRetryConfig {
                max_attempts: 5,
                base_delay_ms: 1000,
                max_delay_ms: 30_000,
            }
        );

        // `max_attempts: 0`（不重试）是**合法**值；另两项仍默认。
        let user = parse_user_config(r#"{"model_retry": {"max_attempts": 0}}"#).unwrap();
        assert_eq!(
            user.model_retry,
            ModelRetryConfig {
                max_attempts: 0,
                base_delay_ms: 500,
                max_delay_ms: 30_000,
            }
        );

        // 三项都给 ⇒ 三项全采纳。
        let user = parse_user_config(
            r#"{"model_retry": {"max_attempts": 2, "base_delay_ms": 250, "max_delay_ms": 8000}}"#,
        )
        .unwrap();
        assert_eq!(
            user.model_retry,
            ModelRetryConfig {
                max_attempts: 2,
                base_delay_ms: 250,
                max_delay_ms: 8000,
            }
        );
    }

    /// `model_retry` 非法字段被丢弃 ⇒ **该字段**回落默认（不 panic、不整体覆盖）。
    #[test]
    fn test_model_retry_invalid_fields_fall_back() {
        for (name, json) in [
            ("negative", r#"{"model_retry": {"base_delay_ms": -5}}"#),
            ("string", r#"{"model_retry": {"max_attempts": "3"}}"#),
            ("object", r#"{"model_retry": {"max_delay_ms": {}}}"#),
        ] {
            let user = parse_user_config(json).unwrap();
            assert_eq!(
                user.model_retry,
                ModelRetryConfig::default(),
                "case {name} 非法字段应回落默认"
            );
        }
    }

    /// `model_timeout` 逐字段独立；缺省 15 / 120；`0` 无意义 ⇒ 丢弃、回落默认。
    #[test]
    fn test_model_timeout_independent_fields() {
        let config = test_config("deepseek-chat");
        assert_eq!(config.model_timeout(), ModelTimeoutConfig::default());
        assert_eq!(
            config.model_timeout(),
            ModelTimeoutConfig {
                connect_secs: 15,
                idle_secs: 120,
            }
        );

        let user = parse_user_config(r#"{"model_timeout": {"connect_secs": 30}}"#).unwrap();
        assert_eq!(
            user.model_timeout,
            ModelTimeoutConfig {
                connect_secs: 30,
                idle_secs: 120,
            },
            "只给 connect_secs 时 idle_secs 保持默认"
        );

        let user = parse_user_config(r#"{"model_timeout": {"idle_secs": 300}}"#).unwrap();
        assert_eq!(
            user.model_timeout,
            ModelTimeoutConfig {
                connect_secs: 15,
                idle_secs: 300,
            },
            "只给 idle_secs 时 connect_secs 保持默认"
        );

        // 0 无意义（超时为 0 会立刻超时）⇒ 丢该字段、回落默认。
        for (name, json) in [
            ("connect_zero", r#"{"model_timeout": {"connect_secs": 0}}"#),
            ("idle_zero", r#"{"model_timeout": {"idle_secs": 0}}"#),
        ] {
            let user = parse_user_config(json).unwrap();
            assert_eq!(
                user.model_timeout,
                ModelTimeoutConfig::default(),
                "case {name} 应回落默认"
            );
        }
    }

    /// A4 / A6 / 重复批的合法解析：非零值被采纳，`0` 是**显式语义**（不封顶 / 关闭），不得被当成非法值丢弃。
    #[test]
    fn test_latency_scalars_parse_legal_values_including_zero() {
        let mut config = test_config("deepseek-chat");
        config.user_config = parse_user_config(
            r#"{
                "context_cap_tokens": 300000,
                "batch_nudge_at_tool_calls": 8,
                "soft_round_advice_at": 120,
                "repeat_nudge_at": 5
            }"#,
        )
        .unwrap();
        assert_eq!(config.context_cap_tokens(), 300_000);
        assert_eq!(config.batch_nudge_at_tool_calls(), 8);
        assert_eq!(config.soft_round_advice_at(), 120);
        assert_eq!(config.repeat_nudge_at(), 5);

        let mut config = test_config("deepseek-chat");
        config.user_config = parse_user_config(
            r#"{
                "context_cap_tokens": 0,
                "batch_nudge_at_tool_calls": 0,
                "soft_round_advice_at": 0,
                "repeat_nudge_at": 0
            }"#,
        )
        .unwrap();
        assert_eq!(config.context_cap_tokens(), 0, "0 = 不封顶");
        assert_eq!(config.batch_nudge_at_tool_calls(), 0, "0 = 关闭");
        assert_eq!(config.soft_round_advice_at(), 0, "0 = 关闭");
        assert_eq!(config.repeat_nudge_at(), 0, "0 = 关闭");
    }

    /// 四个标量缺省时回落到产品默认值（上限 / 12 / 60 / 3）。
    #[test]
    fn test_latency_scalars_default_when_unconfigured() {
        let config = test_config("deepseek-chat");
        assert_eq!(config.context_cap_tokens(), DEFAULT_CONTEXT_CAP_TOKENS);
        assert_eq!(config.batch_nudge_at_tool_calls(), 12);
        assert_eq!(config.soft_round_advice_at(), 60);
        assert_eq!(config.repeat_nudge_at(), DEFAULT_REPEAT_NUDGE_AT);
    }

    /// 非法值逐条丢弃、回落到默认，且**不影响同一份文件里的其他键**；全程不 panic。
    #[test]
    fn test_latency_scalars_invalid_dropped_individually() {
        for key in [
            "context_cap_tokens",
            "batch_nudge_at_tool_calls",
            "soft_round_advice_at",
            "repeat_nudge_at",
        ] {
            for (case, value) in [
                ("negative", "-1"),
                ("string", "\"200000\""),
                ("float", "1.5"),
                ("null", "null"),
                ("bool", "true"),
            ] {
                let json = format!(r#"{{"{key}": {value}}}"#);
                let user = parse_user_config(&json).unwrap();
                assert!(
                    user.context_cap_tokens.is_none()
                        && user.batch_nudge_at_tool_calls.is_none()
                        && user.soft_round_advice_at.is_none()
                        && user.repeat_nudge_at.is_none(),
                    "case {key}/{case} 应被丢弃"
                );

                let mut config = test_config("deepseek-chat");
                config.user_config = user;
                assert_eq!(
                    config.context_cap_tokens(),
                    DEFAULT_CONTEXT_CAP_TOKENS,
                    "case {key}/{case} 应回落默认"
                );
                assert_eq!(
                    config.batch_nudge_at_tool_calls(),
                    DEFAULT_BATCH_NUDGE_AT_TOOL_CALLS,
                    "case {key}/{case} 应回落默认"
                );
                assert_eq!(
                    config.soft_round_advice_at(),
                    DEFAULT_SOFT_ROUND_ADVICE_AT,
                    "case {key}/{case} 应回落默认"
                );
                assert_eq!(
                    config.repeat_nudge_at(),
                    DEFAULT_REPEAT_NUDGE_AT,
                    "case {key}/{case} 应回落默认"
                );
            }
        }

        // 只丢非法那一条：同文件其他键照常生效。
        let user = parse_user_config(
            r#"{
                "context_cap_tokens": "bad",
                "batch_nudge_at_tool_calls": 8,
                "soft_round_advice_at": 120
            }"#,
        )
        .unwrap();
        assert_eq!(user.context_cap_tokens, None);
        assert_eq!(user.batch_nudge_at_tool_calls, Some(8));
        assert_eq!(user.soft_round_advice_at, Some(120));
    }

    /// `min(声明, cap)`：1M 声明 + 显式 cap ⇒ 封到 cap，且**声明值不变**。
    #[test]
    fn effective_context_window_caps_declared_1m() {
        let mut config = test_config("MiniMax-M3");
        assert_eq!(config.context_window(), 1_000_000);
        config.user_config = parse_user_config(r#"{"context_cap_tokens": 200000}"#).unwrap();
        assert_eq!(config.context_window(), 1_000_000, "声明值不受上限影响");
        assert_eq!(config.effective_context_window(), 200_000);
    }

    /// `context_cap_tokens = 0` ⇒ 不封顶，有效窗口等于声明窗口。
    #[test]
    fn effective_context_window_cap_zero_disables_cap() {
        let mut config = test_config("MiniMax-M3");
        config.user_config = parse_user_config(r#"{"context_cap_tokens": 0}"#).unwrap();
        assert_eq!(config.effective_context_window(), 1_000_000);
    }

    /// 声明窗口低于上限时保持声明值。
    #[test]
    fn effective_context_window_keeps_declared_below_cap() {
        let mut config = test_config("small-model");
        config.user_config = parse_user_config(
            r#"{
                "context_window": {"small-model": 128000},
                "context_cap_tokens": 200000
            }"#,
        )
        .unwrap();
        assert_eq!(config.context_window(), 128_000);
        assert_eq!(config.effective_context_window(), 128_000);
    }

    /// `effective_context_window_for(子模型)` 复用同一 cap：声明低于 cap 的子模型保持自己的值（不继承父模型窗口）。
    #[test]
    fn effective_context_window_for_submodel_uses_parent_cap() {
        let mut config = test_config("deepseek-chat");
        config.user_config = parse_user_config(
            r#"{
                "context_window": {"small-sub": 128000},
                "context_cap_tokens": 200000
            }"#,
        )
        .unwrap();

        assert_eq!(config.effective_context_window_for("MiniMax-M3"), 200_000);
        assert_eq!(
            config.effective_context_window_for("small-sub"),
            128_000,
            "低于 cap 的子模型窗口应保持自身声明值"
        );
    }

    /// 未配置任何键时，默认上限会把 1M 声明封到 cap（未知模型的 1M 兜底同样被封）。
    #[test]
    fn effective_context_window_default_caps_unconfigured_1m_model() {
        let config = test_config("MiniMax-M3");
        assert_eq!(config.context_window(), 1_000_000);
        assert_eq!(
            config.effective_context_window(),
            DEFAULT_CONTEXT_CAP_TOKENS
        );

        let config = test_config("unknown-model-xyz");
        assert_eq!(config.context_window(), 1_000_000);
        assert_eq!(
            config.effective_context_window(),
            DEFAULT_CONTEXT_CAP_TOKENS
        );
    }

    /// `effective_context_window_in_for`：归属已知时窗口只读那家的目录，不借另一家同名 id 的值；
    /// `owner = None` 回到当前 provider 口径（与 `effective_context_window_for` 一致）。
    #[test]
    fn effective_context_window_in_for_scopes_to_owner() {
        let dir = temp_dir("window_owner");
        let mut config = test_config("deepseek-flash");
        config.registry.set_auth_override(dir.join("config.toml"));
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-ds".into());
        config.provider = Some("deepseek".into());
        config.user_config = parse_user_config(r#"{ "context_cap_tokens": 500000 }"#).unwrap();
        for (name, base) in [
            ("deepseek", "https://api.deepseek.com"),
            ("minimax", "https://api.minimax.chat/v1"),
        ] {
            config
                .registry
                .save_auth(
                    name,
                    &crate::provider::AuthEntry {
                        api_base: base.into(),
                        api_key: "sk".into(),
                        model: "shared-id".into(),
                    },
                )
                .unwrap();
        }
        config.registry.seed_cached_catalog(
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
        config.registry.seed_cached_catalog(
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
            config.effective_context_window_in_for("shared-id", Some("deepseek")),
            128_000,
            "归属 deepseek ⇒ 只读它的目录"
        );
        assert_eq!(
            config.effective_context_window_in_for("shared-id", Some("minimax")),
            500_000,
            "归属 minimax ⇒ 1M 仍需被 cap 封到 500k"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `endpoint_for`：归属 provider 取自己那套 base / key；未登录 / 缺凭证 ⇒ Err；`None` 走当前 provider。
    #[test]
    fn endpoint_for_uses_owner_auth_or_errs() {
        let dir = temp_dir("endpoint_owner");
        let mut config = test_config("m");
        config.registry.set_auth_override(dir.join("config.toml"));
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-cur".into());
        config.provider = Some("deepseek".into());
        config
            .registry
            .save_auth(
                "minimax",
                &crate::provider::AuthEntry {
                    api_base: "https://api.minimax.chat/v1".into(),
                    api_key: "sk-mm".into(),
                    model: "MiniMax-M3".into(),
                },
            )
            .unwrap();

        let own = config.endpoint_for(Some("minimax")).unwrap();
        assert_eq!(own.provider.as_deref(), Some("minimax"));
        assert_eq!(own.api_base, "https://api.minimax.chat/v1");
        assert_eq!(own.api_key, "sk-mm");

        let cur = config.endpoint_for(None).unwrap();
        assert_eq!(cur.api_base, "https://api.deepseek.com");
        assert_eq!(cur.api_key, "sk-cur");

        let err = config.endpoint_for(Some("never")).unwrap_err();
        assert!(err.contains("未登录"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- websearch 段（搜索后端的唯一配置源） ----

    /// 三个键逐个映射到 `WebSearchConfig`。
    #[test]
    fn websearch_section_parses_all_keys() {
        let user = parse_user_config(
            r#"{
                "websearch": {
                    "deepseek_key": "dk-1",
                    "tavily_key": "tvly-1",
                    "yuanbao_key": "yb-1"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            user.websearch,
            WebSearchConfig {
                deepseek_key: Some("dk-1".into()),
                tavily_key: Some("tvly-1".into()),
                yuanbao_key: Some("yb-1".into()),
                ..Default::default()
            }
        );
    }

    /// 三个额度键：`0` 合法（不限），负数 / 非整数 / 字符串类型只丢该条并记日志。
    #[test]
    fn websearch_monthly_limits_parse_and_drop_bad_entries() {
        let user = parse_user_config(
            r#"{
                "websearch": {
                    "tavily_key": "tvly-1",
                    "tavily_monthly_limit": 0,
                    "deepseek_monthly_limit": 500,
                    "yuanbao_monthly_limit": -3
                }
            }"#,
        )
        .unwrap();

        assert_eq!(user.websearch.tavily_key.as_deref(), Some("tvly-1"));
        assert_eq!(user.websearch.tavily_monthly_limit, Some(0), "0 合法 = 不限");
        assert_eq!(user.websearch.deepseek_monthly_limit, Some(500));
        assert_eq!(
            user.websearch.yuanbao_monthly_limit, None,
            "负数只丢该条（不整段作废）"
        );

        let user = parse_user_config(
            r#"{
                "websearch": {
                    "tavily_monthly_limit": "100",
                    "deepseek_monthly_limit": 1.5,
                    "yuanbao_monthly_limit": true,
                    "tavily_key": "tvly-1"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(user.websearch.tavily_monthly_limit, None, "字符串不认");
        assert_eq!(user.websearch.deepseek_monthly_limit, None, "小数不认");
        assert_eq!(user.websearch.yuanbao_monthly_limit, None, "布尔不认");
        assert_eq!(
            user.websearch.tavily_key.as_deref(),
            Some("tvly-1"),
            "非法额度不能连累 key"
        );

        // `null` 与超 `u32` 范围同样只丢该条（不 panic、不连坐）。
        let user = parse_user_config(
            r#"{
                "websearch": {
                    "tavily_monthly_limit": null,
                    "deepseek_monthly_limit": 4294967296,
                    "yuanbao_key": "yb-1"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(user.websearch.tavily_monthly_limit, None, "null 视同未给");
        assert_eq!(
            user.websearch.deepseek_monthly_limit, None,
            "超 u32 范围只丢该条"
        );
        assert_eq!(user.websearch.yuanbao_key.as_deref(), Some("yb-1"));
    }

    /// 缺段 / 空对象 ⇒ 全 `None`（链为空，不猜任何后端）。
    #[test]
    fn missing_websearch_section_yields_empty_config() {
        let user = parse_user_config("{}").unwrap();
        assert_eq!(user.websearch, WebSearchConfig::default());

        let user = parse_user_config(r#"{"websearch": {}}"#).unwrap();
        assert_eq!(user.websearch, WebSearchConfig::default());
    }

    /// 空串 / 纯空白算未配；非字符串（数字 / 布尔 / 对象）丢弃该键但不影响其它键。
    #[test]
    fn blank_and_non_string_websearch_values_are_discarded_per_key() {
        let user = parse_user_config(
            r#"{
                "websearch": {
                    "deepseek_key": "   ",
                    "tavily_key": "  tvly-ok  "
                }
            }"#,
        )
        .unwrap();

        assert_eq!(user.websearch.deepseek_key, None, "纯空白算未配");
        assert_eq!(
            user.websearch.tavily_key.as_deref(),
            Some("tvly-ok"),
            "合法键照常生效且 trim"
        );
    }

    /// 单条非法**不会**让整份 `config.toml` 作废（同文件其余键照常生效）。
    #[test]
    fn bad_websearch_value_does_not_invalidate_the_rest_of_config() {
        let user = parse_user_config(
            r#"{
                "max_rounds": 7,
                "websearch": {"deepseek_key": 42, "tavily_key": "tvly-ok"}
            }"#,
        )
        .unwrap();

        assert_eq!(user.max_rounds, Some(7));
        assert_eq!(user.websearch.deepseek_key, None);
        assert_eq!(user.websearch.tavily_key.as_deref(), Some("tvly-ok"));
    }

    /// `Config::websearch()` 返回解析后的段，与 `load_user_config` 同源。
    /// U2 / M3：`max_rounds = "x"` 与合法 `[websearch]` 同文件 ⇒ 非法那条只丢自己 + 恰一条日志，另一条照常生效。
    #[test]
    fn test_single_invalid_value_does_not_poison_websearch() {
        let dir = temp_dir("m3_single_invalid");
        let path = dir.join("config.toml");
        let log = dir.join("yushan.log");
        std::fs::write(
            &path,
            "max_rounds = \"x\"\n\n[websearch]\ndeepseek_key = \"dk-ok\"\n",
        )
        .unwrap();

        let mut config = test_config("m");
        config.log_path = Some(log.clone());
        config.load_user_config(&path);

        assert_eq!(
            config.websearch().deepseek_key.as_deref(),
            Some("dk-ok"),
            "单条非法不得连坐合法条"
        );
        assert_eq!(config.max_rounds(), u32::MAX, "非法 max_rounds 回落默认");
        let text = std::fs::read_to_string(&log).expect("非法条必须落一行诊断");
        assert_eq!(
            text.lines().filter(|l| l.contains("max_rounds")).count(),
            1,
            "恰一条且点名 max_rounds：{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_websearch_comes_from_config_json() {
        let (dir, path) = write_config(
            "websearch_accessor",
            r#"{"websearch": {"deepseek_key": "dk-from-file"}}"#,
        );
        let mut config = test_config("m");
        config.load_user_config(&path);

        assert_eq!(
            config.websearch().deepseek_key.as_deref(),
            Some("dk-from-file")
        );
        assert_eq!(config.websearch().tavily_key, None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
