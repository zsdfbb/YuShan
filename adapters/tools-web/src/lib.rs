//! `tools-web` —— **带网络**的工具适配器：`websearch`（多后端链式搜索）与
//! `webfetch`（抓取网页 → Markdown → 落盘 → 指针）。
//!
//! # 与 `tools-basic` 的分工
//!
//! | | `tools-basic` | 本 crate |
//! |---|---|---|
//! | 网络 | **无**（只有本机文件与子进程） | **有**（`reqwest`） |
//! | 失败面 | 本机文件系统 / 子进程 | 对端 HTTP、超时、TLS、SSRF |
//!
//! 二者**刻意分开**：`tools-basic` 保持无网络，是为了让"只要本机能力"的装配
//! （离线、审计严格、不信任出网的环境）能只依赖前者而**在类型上**拿不到网络。
//!
//! # `WebConfig` 是**注入值**，不是全局单例
//!
//! 先例 [`SearchBackends`]（`tools-basic`）：配置是**值**而不是 `OnceLock`/`static`
//! → 降级路径可以**确定性测试**（构造一个 `offline()` 或空后端的配置即可断言提示文案），
//! 不必改进程级 env、也不必赌初始化顺序。同理：
//!
//! - [`WebConfig::from_config`] —— 生产路径：接收 `config.toml` 的 `[websearch]` 段 + 落盘目录，启动期冻结一层
//! - [`WebConfig::with_client`] —— 测试注入（先例 `OpenAICompatibleModel::with_client`）
//! - [`WebConfig::offline`] —— HTTP 栈不可用；工具**仍注册**，降级发生在**调用期**
//!
//! **搜索后端不再读环境变量**：只认 `~/.yushan/config.toml` 的 `[websearch]` 段
//! （段内键全部可选：`deepseek_key` / `tavily_key` / `yuanbao_key`）。
//!
//! # 两条硬约束
//!
//! 1. **本 crate 绝不 `print`**（与 `toolset.rs` 同款源码守卫）。诊断文案一律由
//!    [`WebConfig::degraded_hint`] **产出**，由 app 层决定去处（stderr / `Outbound`）。
//! 2. **任何落盘路径都必须是绝对路径**（见 [`FetchedDir`]）—— 相对路径解析到
//!    **CWD**，而 coding agent 的 CWD **就是用户仓库**。
//!
//! # 后续切片的落点
//!
//! 已落地：`guard.rs`（SSRF 纯函数）/ `net.rs`（`build_client` + `fetch_capped`）/
//! `convert.rs`（`htmd`，**整块输入、不流式**）/ `store.rs`（原子写 + 清理）/
//! `backends.rs`（`const TABLE` + `plan`/`parse` 两个纯函数，见 [`resolve_backends`]）/
//! `search.rs`（[`WebSearchTool`]：链驱动 + 预算切片）/ `fetch.rs`（[`WebFetchTool`]：
//! 抓 → 分派 → 转 → 落盘 → 头 + 指针）。
//!
//! > **UTF-8 边界（本项目已因此出过血）**：若将来把 `fetch_capped` 改成**流式**
//! > 解码，多字节字符会被 TCP 分片切开 → 必须**字节级缓冲、只在完整行/字符上解码**。
//! > 当前设计收完整体再交给 `htmd`（它要求整块输入），**天然规避**这条。
//!
//! [`SearchBackends`]: https://docs.rs/ys-tools-basic

mod backends;
mod convert;
mod fetch;
mod guard;
mod net;
mod plugin;
mod quota;
mod search;
mod store;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use reqwest::Client;

pub use crate::backends::{
    BACKEND_NAMES, COST_SPECS, CostSpec, KEY_SPECS, LIMIT_SPECS, LimitSpec, MAX_LIMIT, MIN_LIMIT,
    SearchHit, cost_spec, kind_slug, key_field, parse, plan, resolve_backends,
};
pub use crate::convert::{SKIP_TAGS, html_to_markdown};
pub use crate::fetch::{
    ContentKind, FETCH_BUDGET, FETCH_MAX_BYTES, SUMMARIZE_BUDGET, WebFetchTool, classify_content,
    decode_body,
};
pub use crate::guard::{vet_url, vet_url_with};
pub use crate::net::{
    CONNECT_TIMEOUT, FetchError, Fetched, MAX_REDIRECTS, build_client, build_client_with,
    fetch_capped, redirect_policy,
};
pub use crate::plugin::{ORDER_FETCH, ORDER_SEARCH, WebToolsPlugin, web_tool_plugins};
pub use crate::quota::{
    AttemptOutcome, DEFAULT_COOLDOWN_SECS, Entry, MAX_COOLDOWN_SECS, Quota, QuotaRow, Verdict,
    month_label, month_of, now_secs, parse_retry_after,
};
pub use crate::search::{
    CHAIN_BUDGET, ChainOutcome, MIN_SLICE, SNIPPET_MAX_CHARS, WebSearchTool, render_chain_outcome,
    render_chain_outcome_with, run_chain, slice_for,
};
pub use crate::store::{SweepStats, fetched_file_name, sweep, write_fetched};
pub use reqwest::Url;

/// 搜索后端的身份。`plan` / `parse` 按它**穷尽分派**（漏改编译报错，不静默漂移）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Deepseek,
    Tavily,
    Yuanbao,
}

impl Kind {
    /// 稳定小写标识（`const`：供 [`BACKEND_NAMES`] 的编译期派生）。
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Deepseek => "deepseek",
            Self::Tavily => "tavily",
            Self::Yuanbao => "yuanbao",
        }
    }

    /// 按名字（大小写无关）解析后端；未知值返回 `None`。
    pub fn from_name(name: &str) -> Option<Self> {
        let lower = name.trim().to_ascii_lowercase();
        [Self::Tavily, Self::Deepseek, Self::Yuanbao]
            .into_iter()
            .find(|k| k.slug() == lower)
    }
}

/// Tavily 月度配额缺省值（免费额度 1000 次/月）。
pub const DEFAULT_TAVILY_MONTHLY_LIMIT: u32 = 1000;
/// DeepSeek 月度配额缺省值（`0` = 不限；付费后端默认不封顶）。
pub const DEFAULT_DEEPSEEK_MONTHLY_LIMIT: u32 = 0;
/// 元宝月度请求上限（缺省 `0` = 不限；免费 2000 次后按 4 元/1000 次计费，显式设值才封顶）。
pub const DEFAULT_YUANBAO_MONTHLY_LIMIT: u32 = 0;

/// `config.toml` 的 `[websearch]` 段（**搜索后端的唯一配置源**）。字段全可选，未给 = 那家不进链。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebSearchConfig {
    /// DeepSeek Search API key。
    pub deepseek_key: Option<String>,
    /// Tavily API key。
    pub tavily_key: Option<String>,
    /// 腾讯云元宝搜索（SearchPro）服务 API KEY。
    pub yuanbao_key: Option<String>,
    /// Tavily 月度请求上限（缺省 1000；`Some(0)` = 不限）。
    pub tavily_monthly_limit: Option<u32>,
    /// DeepSeek 月度请求上限（缺省 0 = 不限）。
    pub deepseek_monthly_limit: Option<u32>,
    /// 元宝月度请求上限（缺省 0 = 不限；免费 2000 次后按 4 元/1000 次计费）。
    pub yuanbao_monthly_limit: Option<u32>,
}

/// `config.toml` 的 `[websearch]` 段的一个键：`field` 即段内键名，`is_url` 标记值是否为 URL。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySpec {
    pub field: &'static str,
    pub is_url: bool,
}

impl WebSearchConfig {
    /// 按 `websearch` 段内的**键名**取值（键表见 [`KEY_SPECS`]）；空串与纯空白算没配。
    pub fn key_for(&self, field: &str) -> Option<&str> {
        // 键名先过表：表是唯一真值，未知键直接 `None`（`match` 只负责把名字映射到结构体字段）。
        KEY_SPECS.iter().find(|spec| spec.field == field)?;
        let raw = match field {
            "deepseek_key" => self.deepseek_key.as_deref(),
            "tavily_key" => self.tavily_key.as_deref(),
            "yuanbao_key" => self.yuanbao_key.as_deref(),
            _ => None,
        };
        raw.map(str::trim).filter(|s| !s.is_empty())
    }

    /// 本段可配的键表（由 `backends.rs::TABLE` 派生，顺序即链序）。
    pub fn key_specs() -> &'static [KeySpec] {
        KEY_SPECS
    }

    /// 按**额度键名**取值（键表见 [`LIMIT_SPECS`]）；表外键一律 `None`。
    pub fn limit_for(&self, field: &str) -> Option<u32> {
        LIMIT_SPECS.iter().find(|spec| spec.field == field)?;
        match field {
            "tavily_monthly_limit" => self.tavily_monthly_limit,
            "deepseek_monthly_limit" => self.deepseek_monthly_limit,
            "yuanbao_monthly_limit" => self.yuanbao_monthly_limit,
            _ => None,
        }
    }

    /// 月度额度键表（由 `backends.rs::TABLE` 派生，**只用于注释块**，绝不可写进生效行）。
    pub fn limit_specs() -> &'static [LimitSpec] {
        LIMIT_SPECS
    }
}

/// 启动期由常量表 + [`WebSearchConfig`] 解析、冻结的后端：未配 key 的行在构造期即剔除。
#[derive(Debug, Clone)]
pub struct Backend {
    pub kind: Kind,
    pub endpoint: String,
    pub key: Option<String>,
    /// 月度请求上限；`None` = 不限（配置 `0` 或缺省即 `None`）。
    pub cap: Option<u32>,
}

/// 记账失败时的去向（`ModelLogger` 同形）：默认 `None` = 静默，绝不 print。
#[derive(Clone)]
struct Logger(Arc<dyn Fn(&str) + Send + Sync>);

impl std::fmt::Debug for Logger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<logger>")
    }
}

/// 落盘目录的档位；带档位而非裸 `PathBuf`，是为让「清理只对 `Primary` 生效」成为类型上的保证。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchedDir {
    /// 档 1：调用方显式指定（`config.toml` 的 `[paths].fetched`）。**只写不删**。
    Override(PathBuf),
    /// 档 2：`<HOME>/.yushan/fetched` —— 主目录，清理只对这一档生效。
    Primary(PathBuf),
    /// 档 3：`<temp_dir>/yushan-fetched-<pid>` —— 绝对、总是可写；可能被 OS 清、不跨重启。
    Temp(PathBuf),
    /// 档 4：都不行 → 不落盘（只返回头部 + 明确 notice），不假装有内存文件。
    None,
}

impl FetchedDir {
    /// 落盘路径（保证绝对路径）；[`FetchedDir::None`] 档返回 `None`。
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Override(p) | Self::Primary(p) | Self::Temp(p) => Some(p),
            Self::None => None,
        }
    }

    /// 本档是否允许清理 —— **仅 [`FetchedDir::Primary`] 为真**。
    pub fn is_cleanable(&self) -> bool {
        matches!(self, Self::Primary(_))
    }
}

/// web 工具的全部配置 —— 一个可注入的值（不是 `static`）；`Clone` 共享同一后端槽（热替换对已克隆的句柄可见）。
#[derive(Debug, Clone)]
pub struct WebConfig {
    /// `None` = HTTP 栈不可用。工具**照常注册**，调用期明确报错。
    client: Option<Client>,
    /// 后端链共享槽：`/login` 改搜索配置后 `set_search_config` 写入，已克隆的工具下一次调用即可见。
    backends: Arc<RwLock<Vec<Backend>>>,
    /// 解析结果带**档位**，不是裸 `PathBuf`（见 [`FetchedDir`]）。
    fetched: FetchedDir,
    /// 落盘目录解析时的降级说明；存构造期的真相，不能随调用时的环境变化。
    fetched_note: Option<String>,
    /// 月度配额与冷却账本（随 clone 共享；`with_quota_path` 才落盘，否则只记内存）。
    quota: Arc<Quota>,
    /// 记账失败的去向（`with_logger` 注入；未注入即静默）。
    logger: Option<Logger>,
}

impl WebConfig {
    /// 生产路径：接收启动期的 `websearch` 段配置 + 落盘目录；只创建目录，绝不删除任何东西。
    pub fn from_config(
        search: WebSearchConfig,
        fetched: FetchedDir,
        fetched_note: Option<String>,
    ) -> Self {
        Self {
            // `Err`（TLS 初始化失败等）→ `offline()` 同款的降级，不在启动期 panic。
            client: build_client().ok(),
            backends: Arc::new(RwLock::new(resolve_backends(&search))),
            fetched,
            fetched_note,
            quota: Arc::new(Quota::new()),
            logger: None,
        }
    }

    /// 测试注入：用调用方提供的 `Client`（如 `.no_proxy()` 直连回环），不必改进程级环境。
    pub fn with_client(client: Client, fetched: FetchedDir) -> Self {
        Self {
            client: Some(client),
            backends: Arc::new(RwLock::new(Vec::new())),
            fetched,
            fetched_note: None,
            quota: Arc::new(Quota::new()),
            logger: None,
        }
    }

    /// 链注入：`with_client` / `offline` 的链刻意为空，驱动链的测试需要受控的链。
    pub fn with_backends(self, backends: Vec<Backend>) -> Self {
        *self.backends.write().unwrap_or_else(|e| e.into_inner()) = backends;
        self
    }

    /// HTTP 栈不可用：工具仍然注册（工具面会变会让模型误判），降级为调用期的明确错误结果。
    pub fn offline(fetched: FetchedDir) -> Self {
        Self {
            client: None,
            backends: Arc::new(RwLock::new(Vec::new())),
            fetched,
            fetched_note: None,
            quota: Arc::new(Quota::new()),
            logger: None,
        }
    }

    /// 换一份**带盘上路径**的配额账本并立即 `load` 一次（装配期调用，克隆前）。
    pub fn with_quota_path(mut self, path: PathBuf) -> Self {
        self.quota = Arc::new(Quota::load(path));
        self
    }

    /// 注入记账失败的去向（`ModelLogger` 同形；未注入 = 静默）。
    pub fn with_logger(mut self, logger: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        self.logger = Some(Logger(logger));
        self
    }

    /// 月度配额账本句柄（随 clone 共享）。
    pub fn quota(&self) -> Arc<Quota> {
        Arc::clone(&self.quota)
    }

    /// 记一行诊断（只走注入的 logger；未注入即静默，绝不 print）。
    pub(crate) fn log_line(&self, line: &str) {
        if let Some(logger) = &self.logger {
            (logger.0)(line);
        }
    }

    /// HTTP 客户端；`None` 表示 web 工具不可用。
    pub fn client(&self) -> Option<&Client> {
        self.client.as_ref()
    }

    /// 后端链快照（顺序即尝试顺序）；读锁内 clone，锁不在返回后持有。
    pub fn backends(&self) -> Vec<Backend> {
        self.backends
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 热替换后端链：按新 `websearch` 段重新解析并写入共享槽，已克隆出去的句柄立即看到；同 kind 的 key 变了（任一为 `Some`）⇒ 该家计数归零，同 key 重写不归零。
    pub fn set_search_config(&self, search: &WebSearchConfig) {
        let resolved = resolve_backends(search);
        let mut slot = self.backends.write().unwrap_or_else(|e| e.into_inner());
        for kind in [Kind::Tavily, Kind::Deepseek, Kind::Yuanbao] {
            let old_key = slot
                .iter()
                .find(|b| b.kind == kind)
                .and_then(|b| b.key.as_deref());
            let new_key = resolved
                .iter()
                .find(|b| b.kind == kind)
                .and_then(|b| b.key.as_deref());
            if old_key != new_key {
                self.quota.reset(kind);
            }
        }
        *slot = resolved;
    }

    /// 落盘目录档位。
    pub fn fetched(&self) -> &FetchedDir {
        &self.fetched
    }

    /// 降级说明 —— 只产文案，绝不 print；多条以 `\n` 连接，正常返回 `None`。
    pub fn degraded_hint(&self) -> Option<String> {
        let mut issues: Vec<String> = Vec::new();

        if self.client.is_none() {
            issues.push(
                "web 工具不可用：HTTP 客户端未初始化（websearch / webfetch 调用期会明确报错）"
                    .to_string(),
            );
        }
        if self.backends().is_empty() {
            issues.push(
                "未配置任何搜索后端：websearch 不可用。请在 ~/.yushan/config.toml 的 \
                 [websearch] 段配置 deepseek_key / tavily_key / yuanbao_key 之一"
                    .to_string(),
            );
        }
        if let Some(note) = &self.fetched_note {
            issues.push(note.clone());
        }

        if issues.is_empty() {
            None
        } else {
            Some(issues.join("\n"))
        }
    }
}

/// 解析落盘目录：依次尝试调用方显式指定 → `<HOME>/.yushan/fetched` → `temp_dir()/yushan-fetched-<pid>` → 不落盘，**尝试创建、失败则降级**；返回的路径恒为绝对路径（相对路径会污染用户仓库）。
pub fn resolve_fetched_dir(override_dir: Option<&Path>) -> (FetchedDir, Option<String>) {
    let mut note: Option<String> = None;

    if let Some(dir) = override_dir {
        if !dir.is_absolute() {
            // 显式配置是相对路径 → **拒收**（绝不把它按 CWD 展开）。
            note = Some(format!(
                "落盘目录 {} 是相对路径，已忽略（相对路径会落到当前工作目录，\
                 即用户仓库）—— 改用主目录",
                dir.display()
            ));
        } else if create_dir_all(dir) {
            return (FetchedDir::Override(dir.to_path_buf()), None);
        } else {
            // `HOME` 存在但只读是真实的（容器、只读挂载）；用户显式配了却建不出来必须说出来。
            note = Some(format!(
                "落盘目录 {} 不可用（无法创建目录）—— 已降级到主目录",
                dir.display()
            ));
        }
    }

    if let Some(path) = home_fetched_dir()
        && create_dir_all(&path)
    {
        return (FetchedDir::Primary(path), note);
    }
    if let Some(path) = temp_fetched_dir()
        && create_dir_all(&path)
    {
        return (FetchedDir::Temp(path), note);
    }

    // 四档全败：既有的 note 与「无可用落盘目录」两条都要留，后者不能被前者吞掉。
    let no_dir = "无可用落盘目录（主目录与临时目录均不可写）—— 抓取结果不会落盘";
    let note = match note {
        Some(note) => format!("{note}\n{no_dir}"),
        None => no_dir.to_string(),
    };
    (FetchedDir::None, Some(note))
}

/// 主档：`<HOME>/.yushan/fetched`（无 HOME / HOME 为空或相对 → `None`）。
fn home_fetched_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let home = PathBuf::from(home);
    // `HOME=""` → `PathBuf::from("")` 是**相对**的；缺这道闸会拼出 `.yushan/fetched`。
    if !home.is_absolute() {
        return None;
    }
    Some(home.join(".yushan").join("fetched"))
}

/// 次档：`<temp_dir>/yushan-fetched-<pid>`；目录名带 pid 使其不可预测。
fn temp_fetched_dir() -> Option<PathBuf> {
    let base = temp_base()?;
    // 相对路径一律拒（会落进用户仓库）。
    if !base.is_absolute() {
        return None;
    }
    Some(base.join(format!("yushan-fetched-{}", std::process::id())))
}

#[cfg(not(windows))]
fn temp_base() -> Option<PathBuf> {
    Some(std::env::temp_dir())
}

/// Windows 的 `temp_dir()` 会把相对 `TEMP`/`TMP` 按 CWD 补成绝对（下面的 `is_absolute` 就失效了）⇒ 先看原始值。
#[cfg(windows)]
fn temp_base() -> Option<PathBuf> {
    Some(
        std::env::var_os("TEMP")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("TMP").filter(|v| !v.is_empty()))
            .map_or_else(std::env::temp_dir, PathBuf::from),
    )
}

/// 目录不存在则自建；返回是否**可用**。失败（含路径上是普通文件）即 `false`。
fn create_dir_all(path: &Path) -> bool {
    std::fs::create_dir_all(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard};

    // ---------- 本文件自带的小设施：进程级 env 改写与并行测试的 getenv 是数据竞争，必须串行化 ----------

    /// 全局串行锁：**每个**测试都先拿到它，env 的读写才不交叉。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_lock() -> MutexGuard<'static, ()> {
        // 别的测试 panic 过 → 锁中毒；env 没有「半改」不变量，取回即可。
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// RAII：析构时恢复捕获的变量（含本来不存在的）；声明在 `env_lock` guard 之后才能先于它析构、恢复时仍持锁。
    struct EnvRestore(Vec<(&'static str, Option<OsString>)>);

    impl EnvRestore {
        fn capture(keys: &[&'static str]) -> Self {
            Self(keys.iter().map(|k| (*k, std::env::var_os(k))).collect())
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                // SAFETY: 调用方持有 `ENV_LOCK`，独占这些变量的改动与恢复。
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    /// 本模块会读写的全部 env 键（恢复集合；`USERPROFILE` 是 `HOME` 的后备，`TEMP`/`TMP` 是 Windows 的 `temp_dir()` 来源）。
    const TEST_KEYS: &[&str] = &["HOME", "TMPDIR", "USERPROFILE", "TEMP", "TMP"];

    /// 相对路径夹具一律落在 `./tmp` 内，即使断言失效也不会污染仓库根。
    fn relative_fixture(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        PathBuf::from("tmp").join(format!("{name}_{}_{seq}", std::process::id()))
    }

    /// 收尾清掉夹具；即便中途 panic 也不留空目录。
    struct FixtureGuard(PathBuf);

    impl Drop for FixtureGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 测试目录名含进程内原子序号 + `process::id()`，并行测试不得撞名。
    fn test_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_tools_web_{name}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 一次性设好解析所依赖的两个键；`home: None` = 无 HOME（`USERPROFILE` 一并删）。
    fn set_env(home: Option<&str>, tmpdir: Option<&str>) {
        // SAFETY: 调用方持有 `ENV_LOCK`。
        unsafe {
            match home {
                Some(h) => {
                    std::env::set_var("HOME", h);
                    std::env::remove_var("USERPROFILE");
                }
                None => {
                    std::env::remove_var("HOME");
                    std::env::remove_var("USERPROFILE");
                }
            }
            // `std::env::temp_dir()` 在 unix 读 TMPDIR，在 Windows 读 TEMP / TMP。
            for key in ["TMPDIR", "TEMP", "TMP"] {
                match tmpdir {
                    Some(t) => std::env::set_var(key, t),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    // ---------- S9：WebConfig 的构造器与降级提示 ----------

    /// `websearch` 段全空 ⇒ 链为空且有一句可执行的提示。
    #[test]
    fn test_from_config_without_backends_yields_empty_chain_and_hint() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        // 落盘目录指向临时目录：既隔离，也**避免测试创建真实的 `~/.yushan/fetched`**。
        let dir = test_dir("from_env");
        set_env(None, None);
        let (fetched, note) = resolve_fetched_dir(Some(&dir));

        let web = WebConfig::from_config(WebSearchConfig::default(), fetched, note);

        assert_eq!(
            web.fetched(),
            &FetchedDir::Override(dir.clone()),
            "落盘目录由调用方传入"
        );
        assert!(web.client().is_some(), "正常环境下 HTTP 栈应可初始化");

        // 三家都需 key，一个都没配 ⇒ 什么都不猜。
        assert!(
            web.backends().is_empty(),
            "零配置（`websearch` 段全空）⇒ 链为空：{:?}",
            web.backends()
        );

        // 链空 + client 可用 → 只剩下「未配置任何搜索后端」这一条，且**必须说出来**。
        let hint = web
            .degraded_hint()
            .expect("零配置 ⇒ 链为空 ⇒ 必须有提示（否则用户一句提示都看不到）");
        assert!(hint.contains("未配置任何搜索后端"), "{hint}");
        assert!(
            hint.contains("config.toml")
                && hint.contains("tavily_key")
                && hint.contains("yuanbao_key"),
            "提示要能回答「下一步配什么」（指向 config.toml 的 [websearch] 段）：{hint}"
        );
        assert!(
            !hint.contains("HTTP 客户端未初始化"),
            "client 可用时不得报它：{hint}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `offline()` 下提示同时出现「client 缺失」与「后端为空」两条，各自独立、不互相覆盖。
    #[test]
    fn test_offline_hint_mentions_client_and_backends_independently() {
        let web = WebConfig::offline(FetchedDir::None);

        assert!(web.client().is_none());
        assert_eq!(web.fetched(), &FetchedDir::None);
        assert!(web.backends().is_empty());

        let hint = web.degraded_hint().expect("offline + 空链 → 必须有提示");
        assert!(hint.contains("HTTP 客户端未初始化"), "{hint}");
        assert!(hint.contains("未配置任何搜索后端"), "{hint}");
        // 两条**并存**（后者不得把前者覆盖掉）。
        assert!(hint.lines().count() >= 2, "应是拼接的多条问题：{hint:?}");
    }

    /// `with_client()`：有 client 就不该再报 client 那条 —— 两条问题**互不牵连**。
    #[test]
    fn test_with_client_hint_omits_client_issue_but_keeps_backends() {
        let web = WebConfig::with_client(Client::new(), FetchedDir::None);

        assert!(web.client().is_some());

        let hint = web.degraded_hint().expect("后端链空 → 仍有提示");
        assert!(
            !hint.contains("HTTP 客户端未初始化"),
            "client 可用时不得报它：{hint}"
        );
        assert!(hint.contains("未配置任何搜索后端"), "{hint}");
    }

    // ---------- S5：四档解析 ----------

    /// 档 1：调用方传入绝对路径 → `Override`，**无**降级说明。
    #[test]
    fn test_resolve_override_tier_without_note() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        let dir = test_dir("override");

        set_env(None, None);
        let (tier, note) = resolve_fetched_dir(Some(&dir));

        assert_eq!(tier, FetchedDir::Override(dir.clone()));
        assert_eq!(note, None, "用户配置被采纳 → 不该有降级说明");
        assert!(tier.path().unwrap().is_absolute(), "结果必为绝对路径");
        assert!(!tier.is_cleanable(), "`Override` 只写不删");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 档 2：无显式目录、HOME 为绝对 → `Primary`（可清理的那档）。
    #[test]
    fn test_resolve_primary_tier_under_absolute_home() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        let home = test_dir("primary_home");

        set_env(Some(home.to_str().unwrap()), None);
        let (tier, note) = resolve_fetched_dir(None);

        assert_eq!(
            tier,
            FetchedDir::Primary(home.join(".yushan").join("fetched"))
        );
        assert_eq!(note, None, "自动降级（非用户配置）不该产生说明");
        assert!(tier.path().unwrap().is_absolute());
        assert!(tier.is_cleanable(), "清理**只**对 `Primary` 生效");

        let _ = std::fs::remove_dir_all(&home);
    }

    /// 档 3：`HOME=""`（相对）→ 跳过主档，落 `Temp`；目录名带 `<pid>`（唯一）。
    #[test]
    fn test_resolve_temp_tier_when_home_is_relative() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        let base = test_dir("temp_base");

        set_env(Some(""), Some(base.to_str().unwrap()));
        let (tier, note) = resolve_fetched_dir(None);

        match &tier {
            FetchedDir::Temp(p) => {
                assert!(p.is_absolute(), "结果必为绝对路径：{}", p.display());
                assert!(p.starts_with(&base), "应落在 TMPDIR 下：{}", p.display());
                assert_eq!(
                    p.file_name().unwrap().to_str().unwrap(),
                    format!("yushan-fetched-{}", std::process::id()),
                    "目录名须带 pid（唯一）"
                );
            }
            other => panic!("`HOME=\"\"` 是相对路径 → 必须降级到 Temp，实得 {other:?}"),
        }
        assert_eq!(note, None);
        assert!(!tier.is_cleanable());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 相对 `TMPDIR` 是真实坑：`temp_dir()` 原样返回相对路径，必须被 `is_absolute()` 挡住、绝不在仓库里建目录。
    #[test]
    fn test_relative_tmpdir_is_rejected_and_creates_nothing() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        let rel_tmp = relative_fixture("yushan_rel_tmpdir");
        let _guard = FixtureGuard(rel_tmp.clone());

        // 前提：夹具本来不存在（否则下面的断言证明不了「没建」）。
        assert!(!rel_tmp.exists(), "夹具不该预先存在 {}", rel_tmp.display());

        set_env(Some(""), Some(rel_tmp.to_str().unwrap()));
        let (tier, note) = resolve_fetched_dir(None);

        assert_eq!(tier, FetchedDir::None, "两档都不可用 → 宁可不落盘");
        assert!(tier.path().is_none());
        assert!(
            note.unwrap().contains("无可用落盘目录"),
            "全败必须明说没有落盘目录"
        );
        assert!(
            !rel_tmp.exists(),
            "相对 TMPDIR 下不得真的建目录（会落进用户仓库）"
        );
    }

    /// 四档全败（显式目录为相对路径 + `HOME=""` + `TMPDIR` 相对）：两条提示都必须保留。
    #[test]
    fn test_all_tiers_fail_keeps_both_override_note_and_no_dir_notice() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        let rel_dir = relative_fixture("yushan_rel_fetched");
        let rel_tmp = relative_fixture("yushan_rel_tmp");
        let _guard = FixtureGuard(rel_dir.clone());
        let _tmp_guard = FixtureGuard(rel_tmp.clone());

        set_env(Some(""), Some(rel_tmp.to_str().unwrap()));
        let (tier, note) = resolve_fetched_dir(Some(&rel_dir));

        assert_eq!(tier, FetchedDir::None);
        let note = note.expect("四档全败必须给说明");

        // ① 用户显式配置被丢弃这件事没被吞掉。
        assert!(
            note.contains(&rel_dir.display().to_string()),
            "须点名被忽略的目录：{note}"
        );
        assert!(note.contains("已忽略"), "须明说被忽略：{note}");
        // ② 「无路可走」这件事也没被吞掉。
        assert!(
            note.contains("无可用落盘目录"),
            "全败必须明说没有落盘目录：{note}"
        );
        // 两条**拼接**（不是后者覆盖前者）。
        assert!(note.lines().count() >= 2, "应是多条信息拼接：{note:?}");

        assert!(!rel_dir.exists());
        assert!(!rel_tmp.exists());
    }

    /// `Override` 档不可用（绝对路径但建不出来）→ 降级到主档并明说。
    #[test]
    fn test_unusable_override_degrades_to_primary_with_note() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        let home = test_dir("override_blocked");
        // 以普通文件当父目录 → `create_dir_all` 必然失败。
        let blocker = home.join("blocker");
        std::fs::write(&blocker, b"not a dir").unwrap();

        let blocked = blocker.join("fetched");
        set_env(Some(home.to_str().unwrap()), None);
        let (tier, note) = resolve_fetched_dir(Some(&blocked));

        assert_eq!(
            tier,
            FetchedDir::Primary(home.join(".yushan").join("fetched")),
            "应降级到主档"
        );
        let note = note.expect("用户显式配置被放弃 → 必须明说");
        assert!(note.contains(&blocked.display().to_string()), "{note}");
        assert!(note.contains("不可用"), "{note}");
        assert!(tier.path().unwrap().is_absolute());

        let _ = std::fs::remove_dir_all(&home);
    }

    /// 降级说明必须原样带出到 `degraded_hint`，两条问题同时存在时都不得被覆盖。
    #[test]
    fn test_degraded_hint_carries_fetched_note() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        let home = test_dir("hint_note");
        let blocker = home.join("blocker");
        std::fs::write(&blocker, b"not a dir").unwrap();

        let blocked = blocker.join("fetched");
        set_env(Some(home.to_str().unwrap()), None);
        let (fetched, note) = resolve_fetched_dir(Some(&blocked));
        // `websearch` 段空 ⇒ 链必为空 —— 这里要的是「不依赖本机配了什么」的确定性。
        let web = WebConfig::from_config(WebSearchConfig::default(), fetched, note);

        assert!(matches!(web.fetched(), FetchedDir::Primary(_)));
        assert!(web.backends().is_empty(), "`websearch` 段空 ⇒ 链为空");

        let hint = web
            .degraded_hint()
            .expect("有降级说明 → 必须有提示（不能因为链非空就把用户配置被丢弃这件事吞掉）");
        // ① 用户显式配置被放弃这件事**没被吞掉**。
        assert!(hint.contains(&blocked.display().to_string()), "{hint}");
        assert!(hint.contains("不可用"), "{hint}");
        // ② 后端链为空这件事**也在**（两条必须并存、不得互相覆盖）。
        assert!(hint.contains("未配置任何搜索后端"), "{hint}");
        assert!(hint.lines().count() >= 2, "应是拼接的多条问题：{hint:?}");

        let _ = std::fs::remove_dir_all(&home);
    }

    /// 不变式：任何档位返回的路径都必须是绝对路径；宁可无档可用，也绝不产出相对路径。
    #[test]
    fn test_every_resolved_tier_yields_an_absolute_path() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        let abs = test_dir("abs_invariant");
        let abs_home = abs.to_str().unwrap();
        let abs_tmp = abs.join("tmpbase");
        std::fs::create_dir_all(&abs_tmp).unwrap();
        let abs_tmp = abs_tmp.to_str().unwrap();

        /// 场景：(名字, 显式目录, `HOME`, `TMPDIR`)。
        type Case<'a> = (&'a str, Option<&'a Path>, Option<&'a str>, Option<&'a str>);
        let cases: [Case; 5] = [
            ("Override 绝对路径", Some(abs.as_path()), None, None),
            ("HOME 绝对", None, Some(abs_home), None),
            (
                "HOME 绝对 + TMPDIR 绝对",
                None,
                Some(abs_home),
                Some(abs_tmp),
            ),
            ("HOME=\"\"（相对）→ Temp", None, Some(""), Some(abs_tmp)),
            ("无 HOME → Temp", None, None, Some(abs_tmp)),
        ];
        for (name, dir, home, tmpdir) in cases {
            set_env(home, tmpdir);
            let (tier, _) = resolve_fetched_dir(dir);
            let path = tier
                .path()
                .unwrap_or_else(|| panic!("{name}：该档应有路径"));
            assert!(
                path.is_absolute(),
                "{name}：必须绝对，实得 {}",
                path.display()
            );
        }

        // 两个真实坑同时出现 → 无档可用（也不许退化成相对路径）。
        let rel_tmp = relative_fixture("rel_tmp");
        let _guard = FixtureGuard(rel_tmp.clone());
        set_env(Some(""), Some(rel_tmp.to_str().unwrap()));
        assert_eq!(resolve_fetched_dir(None).0, FetchedDir::None);

        let _ = std::fs::remove_dir_all(&abs);
    }

    /// `FetchedDir` 的访问器契约：`path()` 的档位对应 + **只有 `Primary` 可清理**。
    #[test]
    fn test_fetched_dir_accessors() {
        let p = PathBuf::from("/abs/fetched");
        assert_eq!(FetchedDir::Override(p.clone()).path(), Some(p.as_path()));
        assert_eq!(FetchedDir::Primary(p.clone()).path(), Some(p.as_path()));
        assert_eq!(FetchedDir::Temp(p.clone()).path(), Some(p.as_path()));
        assert_eq!(FetchedDir::None.path(), None);

        assert!(FetchedDir::Primary(p.clone()).is_cleanable());
        assert!(!FetchedDir::Override(p.clone()).is_cleanable());
        assert!(!FetchedDir::Temp(p.clone()).is_cleanable());
        assert!(!FetchedDir::None.is_cleanable());
    }

    /// 刻意只判「能创建」不探测可写性：已存在但只读的目录会被选中，真正写不进去在 `store::write_fetched` 报错。
    #[cfg(unix)]
    #[test]
    fn test_existing_but_readonly_dir_counts_as_available() {
        let _lock = env_lock();
        let _env = EnvRestore::capture(TEST_KEYS);
        let dir = test_dir("readonly_override");
        set_mode(&dir, 0o555);

        set_env(None, None);
        let (tier, note) = resolve_fetched_dir(Some(&dir));

        assert_eq!(
            tier,
            FetchedDir::Override(dir.clone()),
            "存在即判可用（只判可创建，不判可写）"
        );
        assert_eq!(note, None);

        // 复原权限，否则目录删不掉。
        set_mode(&dir, 0o755);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------- M4：共享槽热替换与 KEY_SPECS ----------

    /// 热替换：`set_search_config` 后 `backends()` 立刻变化（无需重建配置）。
    #[test]
    fn test_set_search_config_hot_swaps_backends() {
        let web = WebConfig::from_config(WebSearchConfig::default(), FetchedDir::None, None);
        assert!(web.backends().is_empty(), "初始零配置 ⇒ 链为空");

        web.set_search_config(&WebSearchConfig {
            tavily_key: Some("tk".into()),
            ..Default::default()
        });
        let kinds: Vec<Kind> = web.backends().into_iter().map(|b| b.kind).collect();
        assert_eq!(kinds, vec![Kind::Tavily], "写入后链立刻含该后端");

        // 再改成另一家：旧链不得残留。
        web.set_search_config(&WebSearchConfig {
            deepseek_key: Some("dk".into()),
            ..Default::default()
        });
        let kinds: Vec<Kind> = web.backends().into_iter().map(|b| b.kind).collect();
        assert_eq!(kinds, vec![Kind::Deepseek], "替换而不是追加");
    }

    /// 共享槽：clone 出去的句柄与原句柄看同一个槽（装配期克隆的工具下一次调用即见新链）。
    #[test]
    fn test_clone_shares_backend_slot() {
        let original = WebConfig::from_config(WebSearchConfig::default(), FetchedDir::None, None);
        let clone = original.clone();
        assert!(clone.backends().is_empty());

        original.set_search_config(&WebSearchConfig {
            deepseek_key: Some("dk".into()),
            ..Default::default()
        });

        let kinds: Vec<Kind> = clone.backends().into_iter().map(|b| b.kind).collect();
        assert_eq!(
            kinds,
            vec![Kind::Deepseek],
            "clone 出去的句柄必须看到热替换（值拷贝就会落空）"
        );
    }

    /// 降级提示按当前链判空（热替换后随之消失）。
    #[test]
    fn test_degraded_hint_tracks_current_chain() {
        let web = WebConfig::with_client(Client::new(), FetchedDir::None);
        assert!(web.degraded_hint().is_some(), "空链 ⇒ 有提示");

        web.set_search_config(&WebSearchConfig {
            tavily_key: Some("tk".into()),
            ..Default::default()
        });
        assert_eq!(web.degraded_hint(), None, "链非空且 client 可用 ⇒ 无提示");
    }

    /// `KEY_SPECS` 由 `TABLE` 派生：三项、顺序即链序（Tavily → Yuanbao → DeepSeek）。
    #[test]
    fn test_key_specs_derived_from_table() {
        let fields: Vec<&str> = KEY_SPECS.iter().map(|s| s.field).collect();
        assert_eq!(
            fields,
            vec!["tavily_key", "yuanbao_key", "deepseek_key"],
            "键表必须由 TABLE 派生（顺序即链序）"
        );
        assert!(
            KEY_SPECS.iter().all(|s| !s.is_url),
            "三家都是 key 形态，没有 URL 形态的键"
        );
        assert_eq!(
            WebSearchConfig::key_specs(),
            KEY_SPECS,
            "`key_specs()` 与常量必须同源"
        );
    }

    /// 键表与 `key_for` 必须同源：表里每个键都要能取出值，表外的键一律 `None`。
    #[test]
    fn test_every_key_spec_resolves_through_key_for() {
        let cfg = WebSearchConfig {
            deepseek_key: Some("d".into()),
            tavily_key: Some("t".into()),
            yuanbao_key: Some("y".into()),
            ..Default::default()
        };
        for spec in KEY_SPECS {
            assert!(
                cfg.key_for(spec.field).is_some(),
                "键表里的 {} 必须能从结构体取出值",
                spec.field
            );
        }
        assert_eq!(cfg.key_for("unknown"), None, "表外的键必须取不到");
    }

    /// M8/M13：`set_search_config` 换 key ⇒ 该家计数与冷却归零；同 key 重写或只改额度键 ⇒ 不归零。
    #[test]
    fn test_set_search_config_resets_only_when_key_changes() {
        let web = WebConfig::with_client(Client::new(), FetchedDir::None);
        let now = 1_767_225_600;
        let base = WebSearchConfig {
            tavily_key: Some("tk-1".into()),
            deepseek_key: Some("dk-1".into()),
            ..Default::default()
        };
        web.set_search_config(&base);
        assert!(web.quota().reserve(Kind::Tavily, Some(10), now));
        assert!(web.quota().reserve(Kind::Deepseek, Some(10), now));
        web.quota().settle(
            Kind::Tavily,
            crate::AttemptOutcome::RateLimited { retry_after: Some(30) },
            now,
        );
        let used = |k: Kind| {
            web.quota()
                .snapshot(now)
                .into_iter()
                .find(|r| r.kind == k)
                .unwrap()
                .used
        };

        // 同 key 重写（含只改额度键）⇒ 两家都不归零、冷却也保留。
        web.set_search_config(&WebSearchConfig {
            tavily_monthly_limit: Some(5),
            ..base.clone()
        });
        assert_eq!(used(Kind::Tavily), 1, "同 key 重写不归零");
        assert_eq!(used(Kind::Deepseek), 1);
        assert!(matches!(
            web.quota().verdict(Kind::Tavily, None, now),
            crate::Verdict::Cooling { .. }
        ));

        // 改 deepseek_key ⇒ 只归零 DeepSeek，Tavily 不动。
        web.set_search_config(&WebSearchConfig {
            deepseek_key: Some("dk-2".into()),
            ..base.clone()
        });
        assert_eq!(used(Kind::Deepseek), 0, "换 key 归零");
        assert_eq!(used(Kind::Tavily), 1, "别家不动");

        // 改 tavily_key ⇒ Tavily 归零（冷却也清）。
        web.set_search_config(&WebSearchConfig {
            tavily_key: Some("tk-2".into()),
            ..base
        });
        assert_eq!(used(Kind::Tavily), 0);
        assert_eq!(web.quota().verdict(Kind::Tavily, None, now), crate::Verdict::Allow);
    }

    /// 删掉 key（`Some → None`）也算换 key ⇒ 归零（旧额度不留给下一把 key）。
    #[test]
    fn test_set_search_config_clearing_key_resets() {
        let web = WebConfig::with_client(Client::new(), FetchedDir::None);
        let now = 1_767_225_600;
        web.set_search_config(&WebSearchConfig {
            tavily_key: Some("tk-1".into()),
            ..Default::default()
        });
        assert!(web.quota().reserve(Kind::Tavily, Some(10), now));
        web.set_search_config(&WebSearchConfig::default());
        let row = web
            .quota()
            .snapshot(now)
            .into_iter()
            .find(|r| r.kind == Kind::Tavily)
            .unwrap();
        assert_eq!(row.used, 0, "清掉 key 后该家计数应归零");
    }

    /// `with_quota_path`：装配期接上路径并 `load` 一次；`quota()` 与原句柄共享同一本账。
    #[test]
    fn test_with_quota_path_loads_and_shares() {
        // 本二进制内别的用例会并发把 `TMPDIR` 改成相对路径 ⇒ 拿 `temp_dir()` 前必须持锁。
        let _lock = env_lock();
        let path = std::env::temp_dir().join(format!(
            "yushan_tools_web_quota_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let now = 1_767_225_600;
        // 先写一份盘上账。
        let seed = crate::Quota::load(path.clone());
        assert!(seed.reserve(Kind::Tavily, Some(10), now));
        seed.persist().expect("seed persist");

        let web = WebConfig::with_client(Client::new(), FetchedDir::None).with_quota_path(path.clone());
        let clone = web.clone();
        let row = web
            .quota()
            .snapshot(now)
            .into_iter()
            .find(|r| r.kind == Kind::Tavily)
            .unwrap();
        assert_eq!(row.used, 1, "装配即 load 盘上旧账");
        assert!(clone.quota().reserve(Kind::Tavily, Some(10), now));
        let row = web
            .quota()
            .snapshot(now)
            .into_iter()
            .find(|r| r.kind == Kind::Tavily)
            .unwrap();
        assert_eq!(row.used, 2, "clone 共享同一本账");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }
}
