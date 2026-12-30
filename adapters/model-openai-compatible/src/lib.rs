pub mod compat;
pub mod media;
pub mod request;
pub mod response;
pub mod stream;

mod inline_thinking;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use compat::ProviderCompat;
use inline_thinking::{Segment, SegmentKind};
use media::{MediaCache, MediaError, resolve_image};
use request::*;
use response::*;
use stream::{StreamEvent, parse_sse_stream};
use ys_core::{ContentBlock, EventError, ImageDetail, Message, Role, ToolCallId, Usage};
use ys_model::{
    FinishReason, Model, ModelError, ModelEvent, ModelEventSink, ModelRequest, ModelResponse,
};
use ys_protocol::BoundarySource;

/// 挂载了 `boundary` 时的中止轮询间隔 —— 模型调用期间中止的感知延迟上界。
const ABORT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 等到边界发出中止信号（事件唤醒）；不登记 waker 的实现靠 100ms 切片兑现。
async fn wait_abort(boundary: Option<&dyn BoundarySource>) {
    let Some(boundary) = boundary else {
        return std::future::pending::<()>().await;
    };
    loop {
        tokio::select! {
            biased;
            _ = ys_protocol::wait_abort(boundary) => return,
            _ = tokio::time::sleep(ABORT_POLL_INTERVAL) => {}
        }
        if boundary.is_aborted() {
            return;
        }
    }
}

pub struct OpenAICompatibleConfig {
    pub api_base: String,
    pub api_key: String,
    pub model: String,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// 可选推理强度；`None` = 不发送该字段（默认，兼容所有端点）。
    pub reasoning_effort: Option<String>,
    /// 构造期是否确定要求关闭思考（来自配置层的 `off`）：与 `reasoning_effort`（强度，会被折叠成 `None`）是两个独立字段，配 `supports_thinking_control` 生效。
    pub disable_thinking: bool,
    pub compat: ProviderCompat,
}

/// 模型调用的有界重试策略（ADR-0028 决策 4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryConfig {
    /// **额外**重试次数（不含首次）。0 = 不重试。
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    /// 单次退避硬上限；同时是服务端 `Retry-After` 的硬上限。
    pub max_delay_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_delay_ms: 500,
            max_delay_ms: 30_000,
        }
    }
}

/// 模型调用的两个超时旋钮：连接建立与流空闲分开设 —— 单一总超时会把长思考模型的「慢首字节」误判为失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeoutConfig {
    /// 连接建立超时（秒）。
    pub connect_secs: u64,
    /// 流空闲超时（秒）：相邻两次字节到达的最长间隔。
    pub idle_secs: u64,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            connect_secs: 15,
            idle_secs: 120,
        }
    }
}

/// 诊断日志的去处由调用方注入：重试痕迹只走这条回调，对 TUI 不可见、对排障可见，不往事件枚举加变体。
pub type ModelLogger = Arc<dyn Fn(&str) + Send + Sync>;

/// 一次模型 HTTP 尝试的结果分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptOutcome {
    Success,
    Retryable,
    Fatal,
}

impl ModelAttemptOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Retryable => "retryable",
            Self::Fatal => "fatal",
        }
    }
}

/// 失败为何发生：主分类按 HTTP 状态 / 传输层来源给出，`x-should-retry` 只覆盖是否重试、不改变分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptReason {
    Transport,
    IdleTimeout,
    RateLimited,
    ServerError,
    Quota,
    Stream,
    Fatal,
}

impl ModelAttemptReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::IdleTimeout => "idle_timeout",
            Self::RateLimited => "rate_limited",
            Self::ServerError => "server_error",
            Self::Quota => "quota",
            Self::Stream => "stream",
            Self::Fatal => "fatal",
        }
    }
}

/// 本可重试却没有重试的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptRetrySuppressed {
    StreamStarted,
    Exhausted,
    BackoffCap,
}

impl ModelAttemptRetrySuppressed {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StreamStarted => "stream_started",
            Self::Exhausted => "exhausted",
            Self::BackoffCap => "backoff_cap",
        }
    }
}

/// 一次 HTTP 尝试的结构化读数：`attempt` 从 1 起、`max_attempts` 是总尝试次数（额外重试 + 1）；`ttfb_ms` 只在解析到非空响应体字节后给出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelAttempt {
    pub attempt: u32,
    pub max_attempts: u32,
    pub outcome: ModelAttemptOutcome,
    pub reason_class: Option<ModelAttemptReason>,
    pub http_status: Option<u16>,
    pub ttfb_ms: Option<u64>,
    pub response_headers_ms: Option<u64>,
    pub duration_ms: u64,
    pub backoff_ms: Option<u64>,
    pub retried: bool,
    pub retry_suppressed: Option<ModelAttemptRetrySuppressed>,
    pub stream_started: bool,
    /// 端点拒绝 `stream_options` 后，本尝试内部又发了一次请求。
    pub fallback_retry: bool,
}

/// 每次 HTTP 尝试结束时同步回调一次。由 app 注入，适配器不直接写文件。
pub type ModelTrace = Arc<dyn Fn(&ModelAttempt) + Send + Sync>;

pub struct OpenAICompatibleModel {
    config: OpenAICompatibleConfig,
    client: reqwest::Client,
    retry: RetryConfig,
    timeouts: TimeoutConfig,
    log: Option<ModelLogger>,
    trace: Option<ModelTrace>,
    /// 随每个请求发送的额外头（少数网关有接入要求，如 OpenCode Go 的 `x-opencode-session`）。
    extra_headers: Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>,
    /// client 是本模型自建（`new`）还是调用方注入（`with_client`）：自建时 `with_timeouts` 可重建，注入时连接策略归调用方。
    owns_client: bool,
    /// 出站图片解析的缓存（路径 + mtime + len → data URL），跨请求存活，也是 [`translate_request`] 需要 `&MediaCache` 的原因。
    media: Arc<MediaCache>,
}

impl OpenAICompatibleModel {
    /// 用自建 client（遵循进程级/系统代理）构造；超时 / 重试取默认值，可用 builder 覆盖。
    pub fn new(config: OpenAICompatibleConfig) -> Self {
        let timeouts = TimeoutConfig::default();
        let client = build_client(&timeouts);
        Self {
            config,
            client,
            retry: RetryConfig::default(),
            timeouts,
            log: None,
            trace: None,
            extra_headers: Vec::new(),
            owns_client: true,
            media: Arc::new(MediaCache::new()),
        }
    }

    /// 用调用方提供的 `reqwest::Client` 构造（注入自定义超时 / 连接池 / 代理策略，不必改进程级 env）；连接策略归调用方，`with_timeouts` 不会重建它。
    pub fn with_client(config: OpenAICompatibleConfig, client: reqwest::Client) -> Self {
        Self {
            config,
            client,
            retry: RetryConfig::default(),
            timeouts: TimeoutConfig::default(),
            log: None,
            trace: None,
            extra_headers: Vec::new(),
            owns_client: false,
            media: Arc::new(MediaCache::new()),
        }
    }

    /// 注入出站图片解析的缓存（默认新建空缓存）：测试借此注入小上限，真实上限在用例里无法构造夹具。
    pub fn with_media_cache(mut self, cache: Arc<MediaCache>) -> Self {
        self.media = cache;
        self
    }

    /// 设置有界重试策略。
    pub fn with_retry(mut self, retry: RetryConfig) -> Self {
        self.retry = retry;
        self
    }

    /// 设置两个超时旋钮：仅当 client 由本模型自建时按新值重建，`with_client` 注入的不改动。
    pub fn with_timeouts(mut self, timeouts: TimeoutConfig) -> Self {
        self.timeouts = timeouts;
        if self.owns_client {
            self.client = build_client(&self.timeouts);
        }
        self
    }

    /// 注入诊断日志回调（重试痕迹的唯一出口）。
    pub fn with_logger(mut self, log: ModelLogger) -> Self {
        self.log = Some(log);
        self
    }

    /// 注入结构化尝试读数回调。未注入时静默；生产只在 debug 实际开启时注入。
    pub fn with_trace(mut self, trace: ModelTrace) -> Self {
        self.trace = Some(trace);
        self
    }

    /// 追加一个随每个请求发送的额外头（可重复调用）：属传输层契约而非 `OpenAICompatibleConfig` 的方言；头名 / 头值不合法时丢弃该条，一个拼错的头不该让整次请求失败。
    pub fn with_extra_header(mut self, name: &str, value: &str) -> Self {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::try_from(name),
            reqwest::header::HeaderValue::try_from(value),
        ) {
            self.extra_headers.push((name, value));
        }
        self
    }

    /// 落一行诊断日志，未注入 logger 时静默；不得改为直接打印 —— 会冲掉整个 TUI 屏。
    fn log(&self, message: &str) {
        if let Some(log) = &self.log {
            log(message);
        }
    }

    fn trace(&self, attempt: &ModelAttempt) {
        if let Some(trace) = &self.trace {
            trace(attempt);
        }
    }

    /// 发送一次 `/chat/completions`：只报传输层与序列化错误、不解读状态码（归 [`Model::complete`]），请求体经 [`cached_body`] 取以免重复序列化几十 MiB 的带图请求体。
    async fn send(
        &self,
        url: &str,
        chat_request: &ChatCompletionRequest,
        body_cache: &mut Option<Arc<Vec<u8>>>,
    ) -> Result<reqwest::Response, SendError> {
        let body = cached_body(chat_request, body_cache).map_err(SendError::Serialize)?;
        let mut request = self
            .client
            .post(url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            // `.json()` 会自动带该头，`.body()` 不会 ⇒ 必须显式保留。
            .header("Content-Type", "application/json");
        for (name, value) in &self.extra_headers {
            request = request.header(name.clone(), value.clone());
        }
        // `Vec` → `reqwest::Body` 会拷一次内容：MB 级拷贝比多一条 `bytes` 依赖便宜。
        let response = request.body((*body).clone()).send().await;
        response.map_err(SendError::Transport)
    }
}

/// `send` 的失败分类：序列化失败是确定性的、传输层抖动值得重试，两者重试分类相反，故不挤进同一个 `reqwest::Error`。
enum SendError {
    Serialize(serde_json::Error),
    Transport(reqwest::Error),
}

/// `send` 失败 → attempt 分类：传输层走 [`retryable_transport_error`]，序列化是确定性失败 ⇒ [`AttemptError::Fatal`]、不消耗重试预算。
fn send_error_to_attempt(error: SendError) -> AttemptError {
    match error {
        SendError::Transport(error) => retryable_transport_error(error),
        SendError::Serialize(error) => AttemptError::Fatal {
            error: ModelError::Serde(error),
            reason_class: ModelAttemptReason::Fatal,
        },
    }
}

/// 取请求体字节：命中缓存则复用，否则序列化后写回；缓存有效性由调用方维护 —— `chat_request` 一旦被写入就必须把缓存置 `None`。
fn cached_body(
    chat_request: &ChatCompletionRequest,
    body_cache: &mut Option<Arc<Vec<u8>>>,
) -> Result<Arc<Vec<u8>>, serde_json::Error> {
    match body_cache {
        Some(cached) => Ok(Arc::clone(cached)),
        None => {
            let bytes = serde_json::to_vec(chat_request)?;
            let fresh = Arc::new(bytes);
            *body_cache = Some(Arc::clone(&fresh));
            Ok(fresh)
        }
    }
}

/// 按超时配置建 client：`build()` 失败时回退到 `Client::new()`（宁可丢自定义超时也不让 agent 起不来）。
fn build_client(timeouts: &TimeoutConfig) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(timeouts.connect_secs))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// 一次尝试的失败分类，只在本模块内活（`ModelError` 是纯 `String` 不承载分类）：本模块只管传输层抖动，流已开始后中断改以 [`ModelError::StreamInterrupted`] 上报交上层，故一次用户请求的 HTTP 次数上限是两套机制之和而非之积。
enum AttemptError {
    /// 值得在本模块内重试。`server_delay` 是服务端要求的等待（`Retry-After` / `Retry-After-ms`）。
    Retryable {
        reason: String,
        reason_class: ModelAttemptReason,
        server_delay: Option<Duration>,
    },
    /// 确定性失败，直接上报。
    Fatal {
        error: ModelError,
        reason_class: ModelAttemptReason,
    },
    /// 被中止 —— 不是故障而是用户意图，绝不归入 `Retryable`；`partial` 是中止瞬间已收到的可见文本（`None` = 尚无输出）。
    Cancelled { partial: Option<Message> },
}

/// 单次尝试的计时与 HTTP 元数据。错误路径同样携带，便于把“失败前等在哪”落盘。
#[derive(Debug, Clone, Copy, Default)]
struct AttemptMeta {
    http_status: Option<u16>,
    ttfb_ms: Option<u64>,
    response_headers_ms: Option<u64>,
    duration_ms: u64,
    stream_started: bool,
    fallback_retry: bool,
}

struct AttemptCall {
    result: Result<ModelResponse, AttemptError>,
    meta: AttemptMeta,
}

/// 额度 / 计费耗尽的错误体措辞（大小写不敏感子串）：`429` 语义二义（瞬时限流该重试、额度耗尽重试无用），名单是开放常量，不得演变成规则引擎。
const QUOTA_MARKERS: &[&str] = &[
    "insufficient_quota",
    "quota exceeded",
    "out of budget",
    "billing",
    "usage limit",
    "available balance",
];

/// 记「本次尝试是否已吐出过 delta」：发出过 `TextDelta` / `ThinkingDelta` 后任何失败都直接上报、不重试（重放会把已渲染文本再渲染一遍，`-p` 直写 stdout 无法撤回）；工具参数增量不冒泡、不构成「已显示」。
struct DeltaWatchingSink<'s> {
    inner: &'s mut dyn ModelEventSink,
    emitted: bool,
}

impl<'s> DeltaWatchingSink<'s> {
    fn new(inner: &'s mut dyn ModelEventSink) -> Self {
        Self {
            inner,
            emitted: false,
        }
    }
}

impl ModelEventSink for DeltaWatchingSink<'_> {
    fn emit(&mut self, event: ModelEvent) -> Result<(), EventError> {
        if matches!(
            event,
            ModelEvent::TextDelta { .. } | ModelEvent::ThinkingDelta { .. }
        ) {
            self.emitted = true;
        }
        self.inner.emit(event)
    }
}

#[async_trait::async_trait]
impl Model for OpenAICompatibleModel {
    fn model_id(&self) -> &str {
        &self.config.model
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: &mut dyn ModelEventSink,
    ) -> Result<ModelResponse, ModelError> {
        // 1. 翻译内部格式 → OpenAI API 格式（`stream: true`）；`supports_stream_usage` 决定是否带 `stream_options.include_usage`。
        let mut chat_request = translate_request(&request, &self.config, &self.media)?;
        // 请求体的序列化缓存，跨外层重试复用；任何对 `chat_request` 的写入都必须同时把它置 `None`。
        let mut body_cache: Option<Arc<Vec<u8>>> = None;

        // 2. URL：base 已 trim 尾部 `/`，统一追加 `/chat/completions`。
        let url = format!(
            "{}/chat/completions",
            self.config.api_base.trim_end_matches('/')
        );

        // 3. 有界重试循环：`max_attempts` 是额外重试次数（总尝试 max_attempts + 1），每次尝试用 DeltaWatchingSink 记是否已吐 delta。
        let max_attempts = self.retry.max_attempts.saturating_add(1);
        // 边界源：模型调用期间的中止通道（`None` = 不支持中止），借自 `request` 的 `Arc`。
        let boundary = request.boundary.as_deref();
        for attempt in 0..max_attempts {
            let (outcome, meta) = self
                .attempt_once(&url, &mut chat_request, &mut body_cache, sink, boundary)
                .await;
            let mut record = self.attempt_record(attempt, max_attempts, &meta);

            match outcome {
                Ok(response) => {
                    self.trace(&record);
                    return Ok(response);
                }
                Err(AttemptError::Cancelled { partial }) => {
                    // 中止不是失败 ⇒ 不 trace 为失败、不重试。
                    return Err(ModelError::Cancelled { partial });
                }
                Err(AttemptError::Fatal {
                    error,
                    reason_class,
                }) => {
                    record.outcome = ModelAttemptOutcome::Fatal;
                    record.reason_class = Some(reason_class);
                    self.trace(&record);
                    return Err(error);
                }
                Err(AttemptError::Retryable {
                    reason,
                    reason_class,
                    server_delay,
                }) => {
                    record.outcome = ModelAttemptOutcome::Retryable;
                    record.reason_class = Some(reason_class);
                    // 已吐 delta ⇒ 本模块不重发：用独立变体而非 `Provider`（后者含「适配器已退避耗尽」，上层一律重试会把预算乘一遍）。
                    if meta.stream_started {
                        record.retry_suppressed = Some(ModelAttemptRetrySuppressed::StreamStarted);
                        self.trace(&record);
                        return Err(ModelError::StreamInterrupted(format!(
                            "{reason} (streaming already began; not retried)"
                        )));
                    }
                    // 次数耗尽 ⇒ 上报最后一次的错误（消息里带尝试次数）。
                    if attempt + 1 == max_attempts {
                        record.retry_suppressed = Some(ModelAttemptRetrySuppressed::Exhausted);
                        self.trace(&record);
                        self.log(&format!(
                            "retry giving up after {} attempt(s): {reason}",
                            attempt + 1
                        ));
                        return Err(ModelError::Provider(format!(
                            "{reason} (after {} attempt(s))",
                            attempt + 1
                        )));
                    }
                    // 计算退避；服务端 `Retry-After` 超硬上限则放弃（绝不傻等）。
                    let delay = match self.backoff_delay(attempt, server_delay) {
                        Ok(delay) => delay,
                        Err(error) => {
                            record.retry_suppressed = Some(ModelAttemptRetrySuppressed::BackoffCap);
                            self.trace(&record);
                            self.log(&format!("retry giving up: {error}"));
                            return Err(error);
                        }
                    };
                    record.backoff_ms = Some(delay.as_millis() as u64);
                    record.retried = true;
                    self.trace(&record);
                    // 进入退避前落一行日志（决策 7）：对排障可见、对 TUI 不可见。
                    self.log(&format!(
                        "retry attempt {}/{} delay={}ms reason={reason}",
                        attempt + 1,
                        self.retry.max_attempts,
                        delay.as_millis()
                    ));
                    // 退避期间也要可中止：否则长 `Retry-After` 会把取消拖到退避结束。
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = wait_abort(boundary) => {
                            return Err(ModelError::Cancelled { partial: None });
                        }
                    }
                }
            }
        }

        // 循环在最后一次尝试失败时已 return，不可达；仅为满足类型检查。
        unreachable!("retry loop always returns")
    }
}

impl OpenAICompatibleModel {
    /// 跑一次尝试并补齐计时与「是否已吐 delta」：这两项只能在 `attempt` 返回后才知道。
    async fn attempt_once(
        &self,
        url: &str,
        chat_request: &mut ChatCompletionRequest,
        body_cache: &mut Option<Arc<Vec<u8>>>,
        sink: &mut dyn ModelEventSink,
        boundary: Option<&dyn BoundarySource>,
    ) -> (Result<ModelResponse, AttemptError>, AttemptMeta) {
        let started = Instant::now();
        let mut watcher = DeltaWatchingSink::new(&mut *sink);
        let outcome = self
            .attempt(url, chat_request, body_cache, &mut watcher, boundary)
            .await;
        let mut meta = outcome.meta;
        meta.duration_ms = started.elapsed().as_millis() as u64;
        meta.stream_started = watcher.emitted;
        (outcome.result, meta)
    }

    /// trace 记录的初始形态；`outcome` 与 `retry_suppressed` 由各分支自己改。
    fn attempt_record(&self, attempt: u32, max_attempts: u32, meta: &AttemptMeta) -> ModelAttempt {
        ModelAttempt {
            attempt: attempt + 1,
            max_attempts,
            outcome: ModelAttemptOutcome::Success,
            reason_class: None,
            http_status: meta.http_status,
            ttfb_ms: meta.ttfb_ms,
            response_headers_ms: meta.response_headers_ms,
            duration_ms: meta.duration_ms,
            backoff_ms: None,
            retried: false,
            retry_suppressed: None,
            stream_started: meta.stream_started,
            fallback_retry: meta.fallback_retry,
        }
    }

    /// 执行一次尝试：发请求 → 处理非成功状态 → 流式解析并收敛；可重试 / 确定性的分类只活在本方法内。
    async fn attempt(
        &self,
        url: &str,
        chat_request: &mut ChatCompletionRequest,
        body_cache: &mut Option<Arc<Vec<u8>>>,
        sink: &mut dyn ModelEventSink,
        boundary: Option<&dyn BoundarySource>,
    ) -> AttemptCall {
        let started = Instant::now();
        let mut meta = AttemptMeta::default();
        let response = match self
            .send_with_abort(url, chat_request, body_cache, boundary)
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return AttemptCall {
                    result: Err(error),
                    meta,
                };
            }
        };
        meta.response_headers_ms = Some(started.elapsed().as_millis() as u64);
        meta.http_status = Some(response.status().as_u16());

        // 一次性回退：只有响应体明确把 `stream_options` 归为不支持才剥掉重发，普通 400（如 tool call 未配对）必须原样进错误分类；请求本来就没带则不触发。
        let response = match self
            .fallback_without_stream_options(
                url,
                chat_request,
                body_cache,
                started,
                response,
                &mut meta,
            )
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return AttemptCall {
                    result: Err(error),
                    meta,
                };
            }
        };

        if !response.status().is_success() {
            return AttemptCall {
                result: Err(classify_error_response(
                    response,
                    Duration::from_secs(self.timeouts.idle_secs),
                )
                .await),
                meta,
            };
        }

        // 200 但 Content-Type 不是 SSE（网关登录页 / JSON 错误体）⇒ 确定性失败，必须报错而非落成空回答。
        if let Some(content_type) = non_sse_content_type(&response) {
            return AttemptCall {
                result: Err(self.non_sse_failure(response, &content_type).await),
                meta,
            };
        }

        let (result, ttfb_ms) = self.read_stream(response, sink, boundary, started).await;
        meta.ttfb_ms = ttfb_ms;
        AttemptCall { result, meta }
    }

    /// 发送阶段：中止优先于发送（`biased`），把发送结果映成 [`AttemptError`]。
    async fn send_with_abort(
        &self,
        url: &str,
        chat_request: &mut ChatCompletionRequest,
        body_cache: &mut Option<Arc<Vec<u8>>>,
        boundary: Option<&dyn BoundarySource>,
    ) -> Result<reqwest::Response, AttemptError> {
        // 发送阶段中止 ⇒ 无部分输出；`select!` 结果先落中间枚举再 `match`（嵌进 `match` 的臂里会破坏解析）。
        enum SendOutcome {
            Sent(Result<reqwest::Response, SendError>),
            Cancelled,
        }
        let send_outcome = tokio::select! {
            // `biased` + 中止分支在前 ⇒ 中止确定性地胜出：默认随机挑就绪分支时 abort 与发送同时就绪会时而发请求，取消形同虚设。
            biased;
            _ = wait_abort(boundary) => SendOutcome::Cancelled,
            result = self.send(url, chat_request, body_cache) => SendOutcome::Sent(result),
        };
        match send_outcome {
            SendOutcome::Sent(Ok(response)) => Ok(response),
            SendOutcome::Sent(Err(error)) => Err(send_error_to_attempt(error)),
            SendOutcome::Cancelled => Err(AttemptError::Cancelled { partial: None }),
        }
    }

    /// 非 SSE 响应体 → 确定性失败（网关登录页 / JSON 错误体不能落成空回答）。
    async fn non_sse_failure(
        &self,
        response: reqwest::Response,
        content_type: &str,
    ) -> AttemptError {
        let status = response.status();
        let idle = Duration::from_secs(self.timeouts.idle_secs);
        let body = read_bounded_body(response, NON_SSE_BODY_LIMIT, idle).await;
        let summary = summary_for_error(&body);
        AttemptError::Fatal {
            error: ModelError::Provider(format!(
                "non-SSE response body (HTTP {}, Content-Type: {content_type}): \
                 unexpected gateway page instead of an SSE stream; body starts with: {summary}",
                status.as_u16()
            )),
            reason_class: ModelAttemptReason::Fatal,
        }
    }

    /// 流式解析：逐 delta 推给 sink，中止与 EOF 同时就绪时中止胜出；返回结果与 `ttfb_ms`。
    async fn read_stream(
        &self,
        response: reqwest::Response,
        sink: &mut dyn ModelEventSink,
        boundary: Option<&dyn BoundarySource>,
        started: Instant,
    ) -> (Result<ModelResponse, AttemptError>, Option<u64>) {
        // 流式解析：每个 delta 立刻推给 sink（不缓冲）；每次 `stream.next()` 都由流空闲超时包住，否则黑洞端点会让 complete 永久挂起。
        let idle = Duration::from_secs(self.timeouts.idle_secs);
        // `accumulator` 声明在 `select!` 之外 ⇒ 中止时仍能取到已收到的部分文本。
        let mut accumulator =
            StreamAccumulator::new(&mut *sink, self.config.compat.has_reasoning_content);
        let mut first_byte_at = None;
        // 结果先落中间枚举再 `match`：两个臂分别可变借用与移走 `accumulator`，同一个 `match` 里会同时存活而借用检查不通过。
        enum StreamOutcome {
            Finished(Result<(), ModelError>),
            Cancelled,
        }
        let stream_outcome = tokio::select! {
            // `biased` + 中止分支在前 ⇒ 中止确定性胜出：不加时 abort 与「流已读完」同时就绪胜负随机、不可复现。
            biased;
            _ = wait_abort(boundary) => StreamOutcome::Cancelled,
            result = parse_sse_stream(
                response,
                idle,
                |event| accumulator.handle(event),
                || {
                    first_byte_at.get_or_insert_with(Instant::now);
                },
            ) => StreamOutcome::Finished(result),
        };
        let result = match stream_outcome {
            StreamOutcome::Finished(Ok(())) => {
                // `finish()` 只在传输层错误置位 `StreamEvent::Error` 后报错（sink 自身的 `Err` 被 `handle` 吞掉）⇒ 它的 `Err` 无条件归为可重试是安全的，`Fatal` 分支当前不可达。
                accumulator
                    .finish_with_logger(&|message| self.log(message))
                    .map_err(|error| AttemptError::Retryable {
                        reason: bare_message(&error),
                        reason_class: ModelAttemptReason::Stream,
                        server_delay: None,
                    })
            }
            StreamOutcome::Finished(Err(error)) => Err(classify_stream_error(error)),
            StreamOutcome::Cancelled => {
                // 流式阶段被中止 ⇒ 已收到的文本**不丢弃**，作为 partial 交回。
                Err(AttemptError::Cancelled {
                    partial: accumulator.into_partial(),
                })
            }
        };
        let ttfb_ms = first_byte_at.map(|at| at.duration_since(started).as_millis() as u64);
        (result, ttfb_ms)
    }

    /// 端点把 `stream_options` 判为不支持时剥掉它重发一次；其余情形原样交回响应（或终局错误）。
    async fn fallback_without_stream_options(
        &self,
        url: &str,
        chat_request: &mut ChatCompletionRequest,
        body_cache: &mut Option<Arc<Vec<u8>>>,
        started: Instant,
        response: reqwest::Response,
        meta: &mut AttemptMeta,
    ) -> Result<reqwest::Response, AttemptError> {
        if response.status() != reqwest::StatusCode::BAD_REQUEST
            || chat_request.stream_options.is_none()
        {
            return Ok(response);
        }
        let status = response.status();
        let should_retry = response
            .headers()
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_ascii_lowercase());
        let server_delay = parse_retry_after(response.headers());
        let idle = Duration::from_secs(self.timeouts.idle_secs);
        let body = read_bounded_body(response, NON_SSE_BODY_LIMIT, idle).await;
        if is_stream_options_unsupported(&body) {
            meta.fallback_retry = true;
            self.log(&format!(
                "warning: endpoint rejected `stream_options.include_usage` \
                 ({status}: {body}); retrying once without it — \
                 token usage for this run will be reported as 0"
            ));
            chat_request.stream_options = None;
            // 写 `chat_request` 必须紧跟失效缓存：否则重发仍带 `stream_options`，回退形同失效。
            *body_cache = None;
            let response = self
                .send(url, chat_request, body_cache)
                .await
                .map_err(send_error_to_attempt)?;
            meta.response_headers_ms = Some(started.elapsed().as_millis() as u64);
            meta.http_status = Some(response.status().as_u16());
            return Ok(response);
        }
        Err(classify_error_parts(
            status,
            should_retry,
            server_delay,
            body,
        ))
    }

    /// 计算下一次退避时长：`Retry-After` 被尊重但以 `max_delay_ms` 为硬上限，超过则返回 `Err` 立即上报，绝不与上界取 max（那等于允许无界等待）。
    fn backoff_delay(
        &self,
        attempt: u32,
        server_delay: Option<Duration>,
    ) -> Result<Duration, ModelError> {
        let max = Duration::from_millis(self.retry.max_delay_ms);
        if let Some(server) = server_delay {
            if server > max {
                return Err(ModelError::Provider(format!(
                    "server requested retry after {}s, exceeding max_delay_ms={}; giving up",
                    server.as_secs(),
                    self.retry.max_delay_ms
                )));
            }
            return Ok(server);
        }
        Ok(Duration::from_millis(backoff_delay_with_fraction(
            attempt,
            &self.retry,
            jitter_fraction(),
        )))
    }
}

/// 无服务端要求时的退避计算：`fraction` 注入抖动位置（`0.0 ⇒ 0.75×exp`、`1.0 ⇒ 1.25×exp`），指数项 `base_delay_ms × 2^min(attempt,32)` 用 `saturating_mul`，先抖后夹使 `max_delay_ms` 是绝对上界。
fn backoff_delay_with_fraction(attempt: u32, retry: &RetryConfig, fraction: f64) -> u64 {
    let exp_ms = retry.base_delay_ms.saturating_mul(1u64 << attempt.min(32));
    let jittered_ms = (exp_ms as f64 * (0.75 + 0.5 * fraction)) as u64;
    jittered_ms.min(retry.max_delay_ms)
}

/// 取当前时间纳秒做抖动位置（不引新依赖），返回 `[0.0, 1.0]`。
fn jitter_fraction() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    (nanos % 1001) as f64 / 1000.0
}

/// 取 `ModelError` 的无前缀消息文本，避免下游再包一层时出现 `model provider error: model provider error:`；只用于构造 `AttemptError::Retryable.reason`。
fn bare_message(error: &ModelError) -> String {
    match error {
        ModelError::Provider(message) | ModelError::StreamInterrupted(message) => message.clone(),
        other => other.to_string(),
    }
}

/// 非 SSE 响应体最多读取的字节数（只是给错误消息取样，不能把整页网关 HTML 读进内存）。
const NON_SSE_BODY_LIMIT: usize = 8 * 1024;

/// 错误消息里摘要截断的字符数上限。
const NON_SSE_SUMMARY_CHARS: usize = 200;

/// `Content-Type` 存在且 essence（`;` 前、trim、小写）不是 `text/event-stream` 时返回原值；缺失头视为不确定、不判错。
fn non_sse_content_type(response: &reqwest::Response) -> Option<String> {
    let raw = response.headers().get(reqwest::header::CONTENT_TYPE)?;
    let raw = String::from_utf8_lossy(raw.as_bytes()).to_string();
    let essence = raw
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    (essence != "text/event-stream").then_some(raw)
}

/// 按上限读取响应体（读到上限即停），并用流空闲超时兜底，免得卡住不发的网关把错误路径永久挂起。
async fn read_bounded_body(response: reqwest::Response, limit: usize, idle: Duration) -> String {
    use futures::StreamExt;
    let collect = async move {
        let mut body: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        while body.len() < limit {
            match stream.next().await {
                Some(Ok(chunk)) => body.extend_from_slice(&chunk),
                _ => break,
            }
        }
        body
    };
    let body = tokio::time::timeout(idle, collect)
        .await
        .unwrap_or_default();
    let body = &body[..body.len().min(limit)];
    String::from_utf8_lossy(body).to_string()
}

/// 错误消息用的 body 摘要：空 / 读超时（此时 `read_bounded_body` 返回空串）给出占位，免得消息以 `body starts with: ` 结尾像被截断。
fn summary_for_error(body: &str) -> String {
    let summary = body_summary(body, NON_SSE_SUMMARY_CHARS);
    if summary.is_empty() {
        "(empty body)".to_string()
    } else {
        summary
    }
}

/// 压成一行并截断（换行去掉了才不会把错误消息和日志切碎）。
fn body_summary(text: &str, max_chars: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max_chars {
        return one_line;
    }
    let head: String = one_line.chars().take(max_chars).collect();
    format!("{head}…")
}

/// 传输层错误（连接 / DNS / TLS / 超时）一律可重试。
fn retryable_transport_error(error: reqwest::Error) -> AttemptError {
    AttemptError::Retryable {
        reason: format!("HTTP request failed: {error}"),
        reason_class: ModelAttemptReason::Transport,
        server_delay: None,
    }
}

/// 流阶段错误分类：空闲超时可重试（属传输层）；其余（`on_event` / sink 错误）不可重试。
fn classify_stream_error(error: ModelError) -> AttemptError {
    // 用 `bare_message` 匹配：空闲超时的标记子串在内层文本里，带不带前缀都包含它。
    if bare_message(&error).contains(stream::IDLE_TIMEOUT_MARKER) {
        AttemptError::Retryable {
            reason: bare_message(&error),
            reason_class: ModelAttemptReason::IdleTimeout,
            server_delay: None,
        }
    } else {
        AttemptError::Fatal {
            error,
            reason_class: ModelAttemptReason::Stream,
        }
    }
}

/// 非成功响应的可重试性判定，三级从左到右短路：`x-should-retry` 头定论（不看状态码）→ 额度名单否决 → 状态码。
async fn classify_error_response(response: reqwest::Response, idle: Duration) -> AttemptError {
    let status = response.status();
    let should_retry = response
        .headers()
        .get("x-should-retry")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase());
    let server_delay = parse_retry_after(response.headers());
    let body = read_bounded_body(response, NON_SSE_BODY_LIMIT, idle).await;
    classify_error_parts(status, should_retry, server_delay, body)
}

/// 已读出 body 后的错误分类；与 [`classify_error_response`] 共用同一条判定链。
fn classify_error_parts(
    status: reqwest::StatusCode,
    should_retry: Option<String>,
    server_delay: Option<Duration>,
    body: String,
) -> AttemptError {
    let reason = format!("API error {status}: {body}");

    // ① 响应头定论：端点自陈的可重试性比从状态码推断更权威。
    match should_retry.as_deref() {
        Some("true") => {
            return AttemptError::Retryable {
                reason,
                reason_class: http_reason_class(status),
                server_delay,
            };
        }
        Some("false") => {
            return AttemptError::Fatal {
                error: ModelError::Provider(reason),
                reason_class: http_reason_class(status),
            };
        }
        _ => {}
    }

    // ② 额度否决：即便状态码是 429，额度耗尽也不重试。
    if looks_like_quota_exhausted(&body) {
        return AttemptError::Fatal {
            error: ModelError::Provider(reason),
            reason_class: ModelAttemptReason::Quota,
        };
    }

    // ③ 状态码：429 与 5xx 可重试，其余 4xx 是确定性失败。
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        AttemptError::Retryable {
            reason,
            reason_class: http_reason_class(status),
            server_delay,
        }
    } else {
        AttemptError::Fatal {
            error: ModelError::Provider(reason),
            reason_class: http_reason_class(status),
        }
    }
}

fn http_reason_class(status: reqwest::StatusCode) -> ModelAttemptReason {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        ModelAttemptReason::RateLimited
    } else if status.is_server_error() {
        ModelAttemptReason::ServerError
    } else {
        ModelAttemptReason::Fatal
    }
}

fn looks_like_quota_exhausted(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    QUOTA_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// 400 响应体是否明确把 `stream_options` 归为不支持：仅凭 400 不够（协议错误、参数错误、鉴权错误都可能是 400），要求响应体同时出现字段名与「不支持 / 未知 / 未识别」语义。
fn is_stream_options_unsupported(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("stream_options")
        && [
            "unsupported",
            "unknown",
            "unrecognized",
            "not support",
            "not supported",
            "unexpected",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// 解析服务端要求的等待：`Retry-After-ms`（毫秒）优先于 `Retry-After`（秒），只认整数形式（HTTP-date 形式忽略）。
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Some(Duration::from_millis(ms));
    }
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// 单个 tool call 的流式累积器（按 `index` 分组）：`id` / `name` 通常只在首片出现（`id` 取首个非空值），`arguments` 是 JSON 字符串片段、须逐片拼接后再反序列化。
#[derive(Default)]
struct ToolCallAccumulator {
    id: Option<String>,
    name: String,
    arguments: String,
}

impl ToolCallAccumulator {
    fn apply(&mut self, call: ChunkToolCall) {
        if let Some(id) = call.id {
            // id 只在首片可靠出现，取首个非空值即可
            self.id.get_or_insert(id);
        }
        if let Some(function) = call.function {
            if let Some(name) = function.name {
                self.name.push_str(&name);
            }
            if let Some(arguments) = function.arguments {
                self.arguments.push_str(&arguments);
            }
        }
    }

    /// 收敛为一个 `ToolUse` block。参数为空串（无参工具）时退化为 `{}`。
    fn into_content_block(self, log: &dyn Fn(&str)) -> ContentBlock {
        // 降级目标是空对象 `{}` 而非 `Value::Null`：`arguments` 会随历史回传成字符串，`null` 字面量被多家端点 400 拒；空串是「无参工具」的正常形态不告警，非空解析失败才打警告。
        let arguments = if self.arguments.trim().is_empty() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            match serde_json::from_str(&self.arguments) {
                Ok(value) => value,
                Err(e) => {
                    let prefix: String = self.arguments.chars().take(120).collect();
                    log(&format!(
                        "warning: model tool_call arguments for `{}` are not valid JSON \
                         ({e}); falling back to {{}}. arguments prefix: {prefix:?}",
                        self.name
                    ));
                    serde_json::Value::Object(serde_json::Map::new())
                }
            }
        };
        ContentBlock::ToolUse {
            id: ToolCallId(self.id.unwrap_or_default()),
            name: self.name,
            arguments,
        }
    }
}

/// 流式响应的累积器：边收增量边发 [`ModelEvent`]，流结束后收敛为 `ModelResponse`；与 `reqwest::Response` 解耦，测试可直接喂 [`StreamEvent`]。
struct StreamAccumulator<'s> {
    sink: &'s mut dyn ModelEventSink,
    /// provider 是否声明支持 `reasoning_content`；否则该字段不可信，忽略。
    has_reasoning_content: bool,
    /// provider 已声明独立思考通道 ⇒ `content` 就是正文，不做内联标签剥离（否则正文里引用的字面标签会把正文藏起来）。
    inline_filter_enabled: bool,
    text: String,
    /// 流里出现过任何思考段（`reasoning_content` 或内联标签割离出的思考）：判「零产出」时用，不必留思考正文。
    saw_thinking: bool,
    /// 剥离 `content` 内联思考标签（仅 `inline_filter_enabled` 时生效）。
    filter: inline_thinking::InlineThinkingFilter,
    tool_calls: BTreeMap<u32, ToolCallAccumulator>,
    finish_reason: Option<String>,
    /// 流里见过 `data: [DONE]`：与 `finish_reason` 同为「provider 确实说完了」的终止信号。
    saw_done: bool,
    /// 流中出现的最后一个非空 usage（OpenAI 系在末包附带）。
    usage: Option<Usage>,
    error: Option<String>,
}

impl<'s> StreamAccumulator<'s> {
    fn new(sink: &'s mut dyn ModelEventSink, has_reasoning_content: bool) -> Self {
        Self {
            sink,
            has_reasoning_content,
            inline_filter_enabled: !has_reasoning_content,
            text: String::new(),
            saw_thinking: false,
            filter: inline_thinking::InlineThinkingFilter::new(),
            tool_calls: BTreeMap::new(),
            finish_reason: None,
            saw_done: false,
            usage: None,
            error: None,
        }
    }

    /// 处理一个流事件：累积增量并**立即**向 sink 推送产物型 delta。
    fn handle(&mut self, event: StreamEvent) -> Result<(), ModelError> {
        match event {
            StreamEvent::Delta {
                content,
                reasoning_content,
                tool_calls,
                finish_reason,
                usage,
            } => {
                if let Some(content) = content {
                    // 空 delta 守卫：否则快路径会发出空 `TextDelta`，TUI 会落一条空 Assistant 行。
                    if !content.is_empty() {
                        // 未启用内联剥离时不做任何切分：`content` 就是正文（避免正文里引用的字面标签把正文藏起来）。
                        if !self.inline_filter_enabled {
                            self.text.push_str(&content);
                            let _ = self.sink.emit(ModelEvent::TextDelta { text: content });
                        } else {
                            match self.filter.passthrough(&content) {
                                Some(SegmentKind::Text) => {
                                    self.text.push_str(&content);
                                    let _ = self.sink.emit(ModelEvent::TextDelta { text: content });
                                }
                                Some(SegmentKind::Thinking) => {
                                    self.saw_thinking = true;
                                    let _ =
                                        self.sink.emit(ModelEvent::ThinkingDelta { text: content });
                                }
                                None => {
                                    for seg in self.filter.feed(&content) {
                                        self.emit_segment(seg);
                                    }
                                }
                            }
                        }
                    }
                }

                if self.has_reasoning_content
                    && let Some(reasoning) = reasoning_content
                    && !reasoning.is_empty()
                {
                    self.saw_thinking = true;
                    let _ = self
                        .sink
                        .emit(ModelEvent::ThinkingDelta { text: reasoning });
                }

                // 工具参数增量**不冒泡**：在适配器内按 index 组装。
                if let Some(calls) = tool_calls {
                    for call in calls {
                        self.tool_calls.entry(call.index).or_default().apply(call);
                    }
                }

                // usage 尾包：累积最后一个非空值（末包覆盖前值即可）。
                if let Some(usage) = usage {
                    // 两种方言的缓存读数在此归一（DeepSeek 的 `prompt_cache_*`、OpenAI 形状的 `cached_tokens`），只认一家会把「缓存生效」误判成「测不到」。
                    let (prompt_total, cache_hit) = usage.cache_reading();
                    self.usage = Some(Usage {
                        // `input_tokens` = provider 回报的 prompt **总量**（含缓存命中）。
                        input_tokens: prompt_total,
                        output_tokens: usage.completion_tokens,
                        prompt_cache_hit_tokens: cache_hit,
                        // `miss = input − hit` 可推导，不落地。
                        prompt_cache_miss_tokens: None,
                        // `None`（明细块缺失）与 `Some(0)`（显式报 0）原样保留，供上层决定是否写出该字段。
                        reasoning_tokens: usage.reasoning_tokens(),
                    });
                }

                if finish_reason.is_some() {
                    self.finish_reason = finish_reason;
                }
            }
            StreamEvent::Done => self.saw_done = true,
            StreamEvent::Error(message) => self.error = Some(message),
        }
        Ok(())
    }

    /// 把过滤器产出的段落落到「累积 `text` + emit 事件」两点：Text 段同时写 `self.text`，Thinking 段只 emit 并记一个见过思考的标志。
    fn emit_segment(&mut self, seg: Segment) {
        match seg {
            Segment::Text(t) => {
                self.text.push_str(&t);
                let _ = self.sink.emit(ModelEvent::TextDelta { text: t });
            }
            Segment::Thinking(t) => {
                self.saw_thinking = true;
                let _ = self.sink.emit(ModelEvent::ThinkingDelta { text: t });
            }
        }
    }

    /// 流结束后收敛为 [`ModelResponse`]。
    #[cfg(test)]
    fn finish(self) -> Result<ModelResponse, ModelError> {
        self.finish_with_logger(&|_| {})
    }

    /// 取出中止瞬间已收到的可见文本作为 partial：只取 `self.text`（reasoning 不入），也绝不带 tool call —— 未完成的参数可能残缺。
    fn into_partial(self) -> Option<Message> {
        let block = text_block(self.text)?;
        Some(Message {
            role: Role::Assistant,
            content: vec![block],
        })
    }

    /// 与 [`Self::finish`] 相同，但把工具参数修复等诊断交给注入的 logger。
    fn finish_with_logger(mut self, log: &dyn Fn(&str)) -> Result<ModelResponse, ModelError> {
        if let Some(message) = self.error {
            // 流式解析失败不做非流式回退——直接以 Provider 错误上抛。
            return Err(ModelError::Provider(format!("SSE stream error: {message}")));
        }

        // 冲刷跨片扣留：思考态残留 → Thinking（未闭合思考不外泄），正文态假前缀 → Text（不丢字）。
        for seg in self.filter.flush() {
            self.emit_segment(seg);
        }

        // 零产出且零终止信号（无 `finish_reason`、无 `[DONE]`）⇒ 流被掐断，不是「模型没说话」；有任一信号即放行（零产出走上层 `NoOutput`）。
        if self.text.is_empty()
            && !self.saw_thinking
            && self.tool_calls.is_empty()
            && self.finish_reason.is_none()
            && !self.saw_done
        {
            return Err(ModelError::Provider(
                "stream ended with no data and no terminator (no content, no finish_reason, no [DONE])\
                 : the connection was cut before the provider finished its answer"
                    .to_string(),
            ));
        }

        let mut content_blocks = Vec::new();
        if let Some(block) = text_block(std::mem::take(&mut self.text)) {
            content_blocks.push(block);
        }
        for (_, accumulator) in self.tool_calls {
            // 参数完整（有 name）时才产出；一个调用一个 block。
            if !accumulator.name.is_empty() {
                content_blocks.push(accumulator.into_content_block(log));
            }
        }

        Ok(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: content_blocks,
            },
            // usage 只在 provider 支持 `stream_options.include_usage` 时随末包到达，取流中最后一个非空值；收不到就退回 `Usage::default()`（统计为 0，保守兼容的已知代价）。
            usage: self.usage.unwrap_or_default(),
            finish_reason: normalize_finish_reason(self.finish_reason),
        })
    }
}

/// 空文本 → 无 block，非空 → 一个 [`ContentBlock::Text`]：终态构造与中止时的部分输出共用，保证两条路径的文本形态一致。
fn text_block(text: String) -> Option<ContentBlock> {
    if text.is_empty() {
        None
    } else {
        Some(ContentBlock::Text { text })
    }
}

/// provider 的 finish_reason 方言 → [`FinishReason`]：方言归适配器、词汇归 `ys-model`，故 `ys-loop` 不必认识任何 provider 字符串；别名（`end_turn` / `max_tokens` / `tool_use`）覆盖 Anthropic 系词汇。
fn normalize_finish_reason(raw: Option<String>) -> FinishReason {
    match raw.as_deref() {
        Some("stop") | Some("end_turn") => FinishReason::Stop,
        Some("tool_calls") | Some("tool_use") => FinishReason::ToolCalls,
        Some("length") | Some("max_tokens") => FinishReason::Length,
        Some("content_filter") => FinishReason::ContentFilter,
        // 未识别的方言与「provider 压根没给」都落到 Other（「没结论」），绝不猜成 Stop。
        Some(other) => FinishReason::Other(other.to_string()),
        None => FinishReason::Other(String::new()),
    }
}

/// 「你的模型看不了图」的占位：不带路径且同一批只发一次 —— 模型对此无能为力，逐图重复路径只是烧 token。
pub const UNSUPPORTED_IMAGE_PLACEHOLDER: &str =
    "已省略图片内容：你不支持图像输入";

/// [`MediaError`] → 给模型看的一条文本占位：除「模型不支持图像」那条外都带路径与原因，模型据此能换路径 / 换文件 / 改用 `ocr`。
pub fn media_error_placeholder(path: &str, err: &MediaError) -> String {
    match err {
        MediaError::ReadFailed { reason, .. } => {
            format!("yushan 读不到本地图片 `{path}`：{reason}")
        }
        MediaError::NotAnImage { reason, .. } => {
            format!("`{path}` 处的图片无效：{reason}")
        }
        MediaError::UnsupportedFormat { mime, .. } => {
            format!("yushan 无法附上图片 `{path}`：不支持的图片格式 `{mime}`。")
        }
        // 本仓无缩放能力 ⇒ 只能拒绝并说明；报「超了哪个上限」而不是拼死字节数，因上限会经 `MediaLimits` 注入变化。
        MediaError::SingleTooLarge { bytes, limit } => format!(
            "yushan 无法附上图片 `{path}`：太大（{} > {}）。",
            human_bytes(*bytes),
            human_bytes(*limit)
        ),
    }
}

/// 请求体累计预算超限的占位。
pub fn request_budget_placeholder(path: &str, limit: usize) -> String {
    format!(
        "[图片太大：{path}（会超出 {} 的请求预算）]",
        human_bytes(limit)
    )
}

/// 单请求图数超限的占位。
pub fn image_count_placeholder(path: &str, limit: usize) -> String {
    format!("[图片太大：{path}（超出每请求 {limit} 张图片的上限）]")
}

/// 字节数 → 给模型看的可读单位（`1.5 KiB` / `32 MiB` / `900 B`）：1024 进制、一位小数、向上取整 —— 四舍五入会印出 `too large (32 MiB > 32 MiB)` 这种自相矛盾的句子。
fn human_bytes(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = KIB * 1024;
    if bytes >= MIB {
        format_unit(bytes, MIB, "MiB")
    } else if bytes >= KIB {
        format_unit(bytes, KIB, "KiB")
    } else {
        format!("{bytes} B")
    }
}

fn format_unit(bytes: usize, unit: usize, suffix: &str) -> String {
    // 整数运算得到「十分位」并向上取整：输入都 ≤ 48 MiB，用整数而非 f64 无精度问题。
    let tenths = bytes.saturating_mul(10).div_ceil(unit);
    if tenths.is_multiple_of(10) {
        format!("{} {suffix}", tenths / 10)
    } else {
        format!("{}.{} {suffix}", tenths / 10, tenths % 10)
    }
}

pub fn translate_request(
    request: &ModelRequest,
    config: &OpenAICompatibleConfig,
    cache: &MediaCache,
) -> Result<ChatCompletionRequest, ModelError> {
    let mut messages = Vec::new();

    // 系统提示词
    if let Some(system) = &request.system {
        messages.push(ChatMessage {
            role: "system".into(),
            content: Some(Content::Text(system.clone())),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        });
    }

    // Session 消息
    translate_messages(request, config, cache, &mut messages);

    // Tools 列表
    let tools = if request.tools.is_empty() {
        None
    } else {
        Some(
            request
                .tools
                .iter()
                .map(|spec| ChatTool {
                    tool_type: "function".into(),
                    function: ChatFunction {
                        name: spec.name.clone(),
                        description: spec.description.clone(),
                        parameters: spec.parameters.clone(),
                    },
                })
                .collect(),
        )
    };

    Ok(ChatCompletionRequest {
        model: config.model.clone(),
        messages,
        tools,
        stream: Some(true),
        // 仅当 provider 声明支持时才请求流式 usage；否则整个字段不序列化。
        stream_options: config
            .compat
            .supports_stream_usage
            .then_some(StreamOptions {
                include_usage: true,
            }),
        max_tokens: config.max_tokens.or(request.max_tokens),
        temperature: config.temperature.or(request.temperature),
        // 强度：请求级覆盖优先。两条路的门控不在同一处，不要合并 —— config 侧已在构造时门控过、此处原样透传（再门控一遍会改变既有字节），请求侧是 app 看不到的逐调用值必须在这里过 [`ProviderCompat::effort_for`]。
        reasoning_effort: match request.thinking.as_ref().and_then(|p| p.effort.as_deref()) {
            Some(level) => config.compat.effort_for(&config.model, Some(level)),
            None => config.reasoning_effort.clone(),
        },
        // 思考开关：构造期（`config.disable_thinking`）与调用期（`request.thinking`）取或 —— `/effort off` 是全局意图不能被单个调用面推翻；从不发 `enabled`，那是 provider 默认值。
        thinking: ((config.disable_thinking
            || request
                .thinking
                .as_ref()
                .is_some_and(|p| p.disables_thinking()))
            && config.compat.supports_thinking_control)
            .then_some(ThinkingControl::Disabled),
    })
}

/// 把 `request.messages` 逐条译成线上 `ChatMessage` 追加到 `messages`；图像计数与累计预算是请求级。
fn translate_messages(
    request: &ModelRequest,
    config: &OpenAICompatibleConfig,
    cache: &MediaCache,
    messages: &mut Vec<ChatMessage>,
) {
    // 请求级图片限额：两张 32 MiB 已超 48 MiB 预算，故单图上限与累计预算必须同时判；计数只在真的 push 了一幅图时前进，否则降级图会把后面合法的图拖下水。
    let mut image_bytes: usize = 0;
    let mut image_count: usize = 0;

    for msg in request.messages.iter() {
        let role = match msg.role {
            // `Harness` 在线上没有对应角色，按 `user` 发送；本地靠 `Role` 区分来源。
            Role::User | Role::Harness => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
        };

        let mut text_content = String::new();
        let mut tool_calls = Vec::new();
        // 本消息的图像部分：为空时主消息走 `Content::Text`（纯文本线上字节不变），非空时与 `text_content` 合并成 `Content::Parts`。
        let mut image_parts: Vec<ContentPart> = Vec::new();
        // 「你的模型看不了图」按消息去重而非按请求：请求级去重会让后续只含图的消息整条消失，破坏消息数守恒。
        let mut unsupported_notice_sent = false;

        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => text_content.push_str(text),
                ContentBlock::ToolUse {
                    id,
                    name,
                    arguments,
                } => tool_calls.push(chat_tool_call(id, name, arguments)),
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } => messages.push(tool_result_message(tool_call_id, content, *is_error)),
                ContentBlock::Image { path, detail } => {
                    // 判定顺序不得调换：门控 → 单图 → 图数 → 累计 → push；每级不满足都写占位（不静默），且占位只进出站临时副本 `image_parts`，`ContentBlock::Image` 保持原样以便下一回合重试。门控只问 `supports_image` 一处，本分支不得自己按 id 再判。
                    if !config.compat.supports_image(&config.model) {
                        // 模型看不了图：不带路径且本消息内只发一次，重复同一句话只烧 token。
                        if !unsupported_notice_sent {
                            unsupported_notice_sent = true;
                            image_parts.push(ContentPart::Text {
                                text: UNSUPPORTED_IMAGE_PLACEHOLDER.to_string(),
                            });
                        }
                        continue;
                    }

                    push_image_part(
                        &mut image_parts,
                        path,
                        *detail,
                        config,
                        cache,
                        &mut image_bytes,
                        &mut image_count,
                    );
                }
                // 本臂因 `ContentBlock` 的 `#[non_exhaustive]` 必须存在（删掉即 `E0004`），也是唯一会静默吞掉新增变体的位置：守护靠 `tests/translate_image.rs` 的块集合用例。
                _ => {}
            }
        }

        // 追加主消息：`image_parts` 必须参与条件 —— 只含 `Image` 块的消息没有文本也没有工具调用，漏了它就整条不出场。
        if !text_content.is_empty() || !tool_calls.is_empty() || !image_parts.is_empty() {
            messages.push(main_message(role, text_content, tool_calls, image_parts));
        }
    }
}

/// `ToolUse` → 线上工具调用；`arguments` 非对象时退为 `{}`。
fn chat_tool_call(id: &ToolCallId, name: &str, arguments: &serde_json::Value) -> ChatToolCall {
    // 出口兜底：`arguments` 必须是 JSON 对象，非对象值（尤其 `null`）会让多家端点 400；历史可能来自旧版本落盘的会话或手工编辑，放过去就会每回合重放同一个错误。
    let arguments = if arguments.is_object() {
        arguments.to_string()
    } else {
        "{}".to_string()
    };
    ChatToolCall {
        id: id.0.clone(),
        call_type: "function".into(),
        function: ChatFunctionCall {
            name: name.to_string(),
            arguments,
        },
    }
}

/// `ToolResult` → 线上 `role="tool"` 消息。
fn tool_result_message(tool_call_id: &ToolCallId, content: &str, is_error: bool) -> ChatMessage {
    // OpenAI 格式：role="tool"、tool_call_id、content
    ChatMessage {
        role: "tool".into(),
        content: Some(if is_error {
            Content::Text(format!("[ERROR] {content}"))
        } else {
            Content::Text(content.to_string())
        }),
        tool_calls: None,
        tool_call_id: Some(tool_call_id.0.clone()),
        name: None,
    }
}

/// 一条消息的主 `ChatMessage`：纯文本走 `Content::Text`（线上字节不变），有图则文本块在前、图块在后。
fn main_message(
    role: &str,
    text_content: String,
    tool_calls: Vec<ChatToolCall>,
    image_parts: Vec<ContentPart>,
) -> ChatMessage {
    let content = if image_parts.is_empty() {
        // 纯文本 / 纯工具消息：线上仍是 `"content":"…"`，逐字节不变。
        if text_content.is_empty() {
            None
        } else {
            Some(Content::Text(text_content))
        }
    } else {
        // 有图像 ⇒ 块数组。文本块排在前面，与既有阅读顺序一致。
        let mut parts = Vec::with_capacity(image_parts.len() + 1);
        if !text_content.is_empty() {
            parts.push(ContentPart::Text { text: text_content });
        }
        parts.extend(image_parts);
        Some(Content::Parts(parts))
    };
    ChatMessage {
        role: role.into(),
        content,
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        },
        tool_call_id: None,
        name: None,
    }
}

/// 单图五级判定（单图 → 图数 → 累计）后写入占位或 `image_url`，计数器只在真的 push 了一幅图时前进。
#[allow(clippy::too_many_arguments)]
fn push_image_part(
    image_parts: &mut Vec<ContentPart>,
    path: &str,
    detail: Option<ImageDetail>,
    config: &OpenAICompatibleConfig,
    cache: &MediaCache,
    image_bytes: &mut usize,
    image_count: &mut usize,
) {
    let url = match resolve_image(path, cache) {
        Ok(url) => url,
        // 读不到 / 不是图 / 格式不支持 / 单图超限：带路径与原因，模型据此换策略（换路径、改用 `ocr`）。
        Err(err) => {
            image_parts.push(ContentPart::Text {
                text: media_error_placeholder(path, &err),
            });
            return;
        }
    };

    let limits = cache.limits();
    if *image_count >= limits.max_images_per_request {
        image_parts.push(ContentPart::Text {
            text: image_count_placeholder(path, limits.max_images_per_request),
        });
        return;
    }
    // 请求体累计预算：单图 32 MiB × 2 已超 48 MiB，故两条限额必须协调判，计数器只在真正 push 时前进。
    let projected = (*image_bytes).saturating_add(url.len());
    if projected > limits.request_budget_bytes {
        image_parts.push(ContentPart::Text {
            text: request_budget_placeholder(path, limits.request_budget_bytes),
        });
        return;
    }
    *image_bytes = projected;
    *image_count += 1;
    image_parts.push(ContentPart::ImageUrl {
        image_url: ImageUrl {
            url: url.to_string(),
            detail: config.compat.image_detail_for(&config.model, detail),
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ys_core::ThinkingOverride;
    use ys_model::ModelRequest;

    // 简单测试：验证 translate_request 生成正确的 JSON
    #[test]
    fn test_translate_request_basic() {
        let config = OpenAICompatibleConfig {
            api_base: "http://localhost".into(),
            api_key: "test".into(),
            model: "deepseek-chat".into(),
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            disable_thinking: false,
            compat: ProviderCompat::standard(),
        };

        let request = ModelRequest {
            messages: Arc::new(vec![ys_core::Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "hello".into(),
                }],
            }]),
            tools: Arc::new(vec![]),
            system: Some("You are helpful.".into()),
            max_tokens: None,
            temperature: None,
            boundary: None,
            thinking: None,
        };

        let chat_req = translate_request(&request, &config, &MediaCache::new()).unwrap();
        assert_eq!(chat_req.model, "deepseek-chat");
        assert_eq!(chat_req.messages.len(), 2); // system + user 各一条
        assert_eq!(chat_req.messages[0].role, "system");
        assert_eq!(chat_req.messages[1].role, "user");
    }

    /// 出口兜底：`translate_request` 必须把非法 `arguments` 归一化为 `{}` —— 坏块已在历史里，`null` 上线会让每回合重放同一个 400。
    #[test]
    fn translate_request_never_emits_non_object_tool_arguments() {
        let config = OpenAICompatibleConfig {
            api_base: "http://localhost".into(),
            api_key: "test".into(),
            model: "test".into(),
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            disable_thinking: false,
            compat: ProviderCompat::standard(),
        };

        let bad_values = [
            serde_json::Value::Null,
            serde_json::json!([]),
            serde_json::json!("null"),
            serde_json::json!(42),
        ];
        for (i, bad) in bad_values.into_iter().enumerate() {
            let request = ModelRequest {
                messages: Arc::new(vec![ys_core::Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: ToolCallId(format!("call_{i}")),
                        name: "edit".into(),
                        arguments: bad.clone(),
                    }],
                }]),
                tools: Arc::new(vec![]),
                system: None,
                max_tokens: None,
                temperature: None,
                boundary: None,
                thinking: None,
            };

            let chat_req = translate_request(&request, &config, &MediaCache::new()).unwrap();
            let serialized = &chat_req.messages[0].tool_calls.as_ref().unwrap()[0]
                .function
                .arguments;
            assert_eq!(
                serialized, "{}",
                "非法 arguments（输入 {bad:?}）必须归一化为空对象，\
                 不得线上发出 null / [] / 字面量"
            );
        }

        // 合法的对象必须**原样保留**（归一化不得损害正常路径）。
        let request = ModelRequest {
            messages: Arc::new(vec![ys_core::Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: ToolCallId("call_ok".into()),
                    name: "edit".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                }],
            }]),
            tools: Arc::new(vec![]),
            system: None,
            max_tokens: None,
            temperature: None,
            boundary: None,
            thinking: None,
        };
        let chat_req = translate_request(&request, &config, &MediaCache::new()).unwrap();
        let serialized = &chat_req.messages[0].tool_calls.as_ref().unwrap()[0]
            .function
            .arguments;
        let parsed: serde_json::Value = serde_json::from_str(serialized).unwrap();
        assert_eq!(parsed, serde_json::json!({"path": "a.rs"}));
    }

    /// `Harness` 出站仍是 `user`：本地用 `Role` 区分来源，线上语义不变。
    #[test]
    fn translate_request_maps_harness_role_to_user() {
        let config = OpenAICompatibleConfig {
            api_base: "http://localhost".into(),
            api_key: "test".into(),
            model: "test".into(),
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            disable_thinking: false,
            compat: ProviderCompat::standard(),
        };

        let request = ModelRequest {
            messages: Arc::new(vec![ys_core::Message {
                role: Role::Harness,
                content: vec![ContentBlock::Text {
                    text: "[bg1] cargo build — finished (exit 0) in 2.0s".into(),
                }],
            }]),
            tools: Arc::new(vec![]),
            system: None,
            max_tokens: None,
            temperature: None,
            boundary: None,
            thinking: None,
        };

        let chat_req = translate_request(&request, &config, &MediaCache::new()).unwrap();
        assert_eq!(chat_req.messages.len(), 1);
        assert_eq!(
            chat_req.messages[0].role, "user",
            "Harness 在线上没有对应角色，必须按 user 发送"
        );
        assert_eq!(
            chat_req.messages[0].content.as_ref(),
            Some(&Content::Text(
                "[bg1] cargo build — finished (exit 0) in 2.0s".into()
            )),
            "正文不得因角色映射而变"
        );
    }

    #[test]
    fn test_translate_tool_result() {
        // 验证 ToolResult 翻译为 role:"tool"
        let config = OpenAICompatibleConfig {
            api_base: "http://localhost".into(),
            api_key: "test".into(),
            model: "test".into(),
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            disable_thinking: false,
            compat: ProviderCompat::standard(),
        };

        let request = ModelRequest {
            messages: Arc::new(vec![ys_core::Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: ToolCallId("call_1".into()),
                    content: "file contents".into(),
                    is_error: false,
                }],
            }]),
            tools: Arc::new(vec![]),
            system: None,
            max_tokens: None,
            temperature: None,
            boundary: None,
            thinking: None,
        };

        let chat_req = translate_request(&request, &config, &MediaCache::new()).unwrap();
        assert_eq!(chat_req.messages[0].role, "tool");
        assert_eq!(chat_req.messages[0].tool_call_id, Some("call_1".into()));
    }

    /// 记录所有 `ModelEvent` 的测试 sink。
    #[derive(Default)]
    struct RecordingModelSink {
        events: Vec<ModelEvent>,
    }

    impl ModelEventSink for RecordingModelSink {
        fn emit(&mut self, event: ModelEvent) -> Result<(), ys_core::EventError> {
            self.events.push(event);
            Ok(())
        }
    }

    /// 把一段原始 SSE 字节喂给累积器（与 `parse_sse_stream` 共用解析核心）：`buffer` 必须在多次调用间复用，否则跨 chunk 的半行会被丢弃。
    fn drive(buffer: &mut Vec<u8>, acc: &mut StreamAccumulator<'_>, bytes: &[u8]) {
        stream::feed_sse_bytes(buffer, bytes, &mut |ev| acc.handle(ev)).unwrap();
    }

    /// 喂一个 `delta.content` 的 SSE 行。
    fn drive_content(buffer: &mut Vec<u8>, acc: &mut StreamAccumulator<'_>, content: &str) {
        let line = format!(
            "data: {}\n",
            serde_json::json!({"choices":[{"index":0,"delta":{"content":content}}]})
        );
        drive(buffer, acc, line.as_bytes());
    }

    /// 喂一个 `delta.reasoning_content` 的 SSE 行。
    fn drive_reasoning(buffer: &mut Vec<u8>, acc: &mut StreamAccumulator<'_>, reasoning: &str) {
        let line = format!(
            "data: {}\n",
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":reasoning}}]})
        );
        drive(buffer, acc, line.as_bytes());
    }

    /// 喂正常收尾（finish_reason=stop + [DONE]）。
    fn drive_stop(buffer: &mut Vec<u8>, acc: &mut StreamAccumulator<'_>) {
        drive(
            buffer,
            acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
        );
        drive(buffer, acc, b"data: [DONE]\n");
    }

    fn text_deltas(sink: &RecordingModelSink) -> String {
        sink.events
            .iter()
            .filter_map(|ev| match ev {
                ModelEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn thinking_deltas(sink: &RecordingModelSink) -> String {
        sink.events
            .iter()
            .filter_map(|ev| match ev {
                ModelEvent::ThinkingDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn final_text(response: &ModelResponse) -> String {
        response
            .message
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// 关键不变量：逐片 emit 的 `TextDelta` 拼接结果与终态 `ContentBlock::Text` 逐字节相等，含跨 chunk 的行边界。
    #[test]
    fn streamed_text_deltas_concatenate_to_final_text_byte_for_byte() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        // 一条 SSE 行被 TCP 切成两半，第二片才补齐换行
        drive(
            &mut buf,
            &mut acc,
            br#"data: {"choices":[{"index":0,"delta":{"content":"Hel"#,
        );
        drive(&mut buf, &mut acc, br#"lo, "}}]}"#);
        drive(&mut buf, &mut acc, b"\n");
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world\"}}]}\n",
        );
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
        );
        drive(&mut buf, &mut acc, b"data: [DONE]\n");

        let response = acc.finish().unwrap();

        let joined: String = sink
            .events
            .iter()
            .filter_map(|ev| match ev {
                ModelEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let final_text = match &response.message.content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("expected Text block, got {other:?}"),
        };

        assert_eq!(joined, "Hello, world");
        assert_eq!(joined, final_text, "增量拼接必须与终态文本逐字节相等");
        assert_eq!(response.finish_reason, FinishReason::Stop);
    }

    /// 空 `arguments` / 非法 JSON 的降级目标是空对象 `{}` 而非 `Value::Null`：`null` 字面量会被端点 400 拒，且坏块已落盘 ⇒ 污染整个会话。
    #[test]
    fn empty_or_invalid_tool_arguments_degrade_to_empty_object_not_null() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        // ① 空串：无参工具的正常形态。
        drive(
            &mut buf,
            &mut acc,
            br#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_empty","function":{"name":"noargs","arguments":""}}]}}]}"#,
        );
        drive(&mut buf, &mut acc, b"\n");
        // ② 非法 JSON：模型吐出被截断的参数。
        drive(
            &mut buf,
            &mut acc,
            br#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_bad","function":{"name":"edit","arguments":"{\"newText\":\"pub enum Content"}}]}}]}"#,
        );
        drive(&mut buf, &mut acc, b"\n");
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n",
        );
        drive(&mut buf, &mut acc, b"data: [DONE]\n");

        let response = acc.finish().unwrap();
        let uses: Vec<&ContentBlock> = response
            .message
            .content
            .iter()
            .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
            .collect();
        assert_eq!(uses.len(), 2, "两个工具调用都要收敛");

        for block in uses {
            let ContentBlock::ToolUse {
                name, arguments, ..
            } = block
            else {
                unreachable!()
            };
            assert!(
                arguments.is_object(),
                "`{name}` 的 arguments 必须是 JSON 对象（线上为 `{{}}`），\
                 不得是 null —— 那会让 minimax 返回 400 (2013) 并污染会话。实际：{arguments:?}"
            );
            assert_eq!(arguments, &serde_json::json!({}), "`{name}` 应退化为空对象");
            // 线上形态复核：序列化出的字符串必须是 "{}"，不是 "null"。
            assert_eq!(arguments.to_string(), "{}", "`{name}` 线上形态必须是空对象");
        }
    }

    /// 工具参数增量：同一 `index` 的 id/name/arguments 分多片下发，在适配器内组装成一个完整 `ToolUse`，不冒泡为 `ModelEvent`。
    #[test]
    fn tool_call_deltas_assemble_into_one_tool_use() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive(
            &mut buf,
            &mut acc,
            br#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_","arguments":"{\"pa"}}]}}]}"#,
        );
        drive(&mut buf, &mut acc, b"\n");
        drive(
            &mut buf,
            &mut acc,
            br#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"file","arguments":"th\":\"a.txt\"}"}}]}}]}"#,
        );
        drive(&mut buf, &mut acc, b"\n");
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n",
        );
        drive(&mut buf, &mut acc, b"data: [DONE]\n");

        let response = acc.finish().unwrap();
        assert_eq!(response.message.content.len(), 1);
        match &response.message.content[0] {
            ContentBlock::ToolUse {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.0, "call_1");
                assert_eq!(name, "read_file");
                assert_eq!(arguments, &serde_json::json!({"path": "a.txt"}));
            }
            other => panic!("expected ToolUse block, got {other:?}"),
        }
        // 工具参数不冒泡：没有任何增量事件被发出
        assert!(sink.events.is_empty());
    }

    /// `reasoning_content` 仅在 compat 声明支持时才发出 `ThinkingDelta`。
    #[test]
    fn thinking_delta_only_emitted_when_compat_enabled() {
        const LINE: &[u8] =
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n";

        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, true);
        let mut buf: Vec<u8> = Vec::new();
        drive(&mut buf, &mut acc, LINE);
        drive_stop(&mut buf, &mut acc);
        let _ = acc.finish().unwrap();
        assert!(
            matches!(&sink.events[0], ModelEvent::ThinkingDelta { text } if text == "hmm"),
            "events = {:?}",
            sink.events
        );

        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();
        drive(&mut buf, &mut acc, LINE);
        drive_stop(&mut buf, &mut acc);
        let _ = acc.finish().unwrap();
        assert!(sink.events.is_empty(), "compat 关闭时 reasoning 必须被忽略");
    }

    /// 内联思考跨片流：TextDelta 不含思考、`ContentBlock::Text` == TextDelta 拼接、ThinkingDelta 拼接 == 思考原文。
    #[test]
    fn inline_thinking_tags_split_across_content_chunks() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        for chunk in ["pre<thi", "nk>sec", "ret</thi", "nk>post"] {
            drive_content(&mut buf, &mut acc, chunk);
        }
        drive_stop(&mut buf, &mut acc);
        let response = acc.finish().unwrap();

        assert_eq!(text_deltas(&sink), "prepost");
        assert_eq!(final_text(&response), "prepost");
        assert_eq!(thinking_deltas(&sink), "secret");
        for ev in &sink.events {
            if let ModelEvent::TextDelta { text } = ev {
                assert!(!text.contains("secret"), "TextDelta 泄漏思考：{text:?}");
            }
        }
    }

    /// 声明了独立思考通道的 provider 不做内联标签剥离：`content` 就是正文（否则正文里讨论标签会把正文藏起来），思考仍只从 `reasoning_content` 来。
    #[test]
    fn inline_tags_ignored_when_provider_has_reasoning_channel() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, true);
        let mut buf: Vec<u8> = Vec::new();

        drive_content(&mut buf, &mut acc, "闭合标签写作 </thinking>，用它结束思考段");
        drive_reasoning(&mut buf, &mut acc, "R");
        drive_stop(&mut buf, &mut acc);
        let response = acc.finish().unwrap();

        assert_eq!(text_deltas(&sink), "闭合标签写作 </thinking>，用它结束思考段");
        assert_eq!(final_text(&response), "闭合标签写作 </thinking>，用它结束思考段");
        assert_eq!(thinking_deltas(&sink), "R");
    }

    /// 没有独立思考通道的 provider（内联标签方言）照旧剥离标签：正文与思考分开。
    #[test]
    fn inline_tags_interpreted_without_reasoning_channel() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();
        drive_content(&mut buf, &mut acc, "<thinking>T</thinking>V");
        drive_stop(&mut buf, &mut acc);
        let response = acc.finish().unwrap();
        assert_eq!(text_deltas(&sink), "V");
        assert_eq!(final_text(&response), "V");
        assert_eq!(thinking_deltas(&sink), "T");
    }

    /// 无标签流仍只发 TextDelta（守 `thinking_delta_only_emitted_when_compat_enabled`）。
    #[test]
    fn plain_content_stream_emits_only_text_deltas() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive_content(&mut buf, &mut acc, "hello ");
        drive_content(&mut buf, &mut acc, "world");
        drive_stop(&mut buf, &mut acc);
        let response = acc.finish().unwrap();

        assert_eq!(text_deltas(&sink), "hello world");
        assert_eq!(final_text(&response), "hello world");
        assert!(
            sink.events
                .iter()
                .all(|ev| matches!(ev, ModelEvent::TextDelta { .. })),
            "events = {:?}",
            sink.events
        );
    }

    /// 未闭合内联思考在 `feed` 阶段即已作为 Thinking 发出，`flush` 无产出（`finish` 的 flush 接线由下方半截标签用例守）。
    #[test]
    fn unclosed_inline_thinking_emitted_during_feed() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive_content(&mut buf, &mut acc, "answer<think>partial");
        drive_stop(&mut buf, &mut acc);
        let response = acc.finish().unwrap();

        assert_eq!(text_deltas(&sink), "answer");
        assert_eq!(final_text(&response), "answer");
        assert_eq!(thinking_deltas(&sink), "partial");
    }

    /// `finish` 的 flush：正文态流末半截开标签（`<thi`）须释放为 Text，不丢字。
    #[test]
    fn finish_flush_releases_trailing_partial_open_tag() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive_content(&mut buf, &mut acc, "answer<thi");
        drive_stop(&mut buf, &mut acc);
        let response = acc.finish().unwrap();

        assert_eq!(text_deltas(&sink), "answer<thi");
        assert_eq!(final_text(&response), "answer<thi");
        assert_eq!(thinking_deltas(&sink), "");
    }

    /// `finish` 的 flush：思考态流末半截闭标签（`</thi`）须释放为 Thinking，且不进入正文。
    #[test]
    fn finish_flush_releases_partial_close_tag_in_thinking() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive_content(&mut buf, &mut acc, "answer<think>abc</thi");
        drive_stop(&mut buf, &mut acc);
        let response = acc.finish().unwrap();

        assert_eq!(text_deltas(&sink), "answer");
        assert_eq!(final_text(&response), "answer");
        assert_eq!(thinking_deltas(&sink), "abc</thi");
    }

    /// 零产出 + 零终止信号 ⇒ 失败（流被掐断不是「模型没说话」）；有任一终止信号或任一产物仍 Ok。
    #[test]
    fn zero_output_without_terminator_is_an_error() {
        // 连 [DONE] 都没有、也没 finish_reason：连接被切断。
        let mut sink = RecordingModelSink::default();
        let acc = StreamAccumulator::new(&mut sink, false);
        let error = acc.finish().unwrap_err();
        assert!(
            matches!(&error, ModelError::Provider(m) if m.contains("no terminator")),
            "error = {error:?}"
        );

        // 只见到 finish_reason=stop、零产出 ⇒ 仍 Ok（走上层 NoOutput，不误伤）。
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
        );
        assert!(acc.finish().is_ok(), "有终止信号的零产出必须仍 Ok");

        // 只见到 [DONE]、零产出 ⇒ 仍 Ok。
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();
        drive(&mut buf, &mut acc, b"data: [DONE]\n");
        assert!(acc.finish().is_ok(), "[DONE] 也是终止信号");
    }

    /// 空 `content` delta 不得发出空 `TextDelta`（既有守卫的出口验证）。
    #[test]
    fn empty_content_delta_emits_no_event() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive_content(&mut buf, &mut acc, "");
        drive_stop(&mut buf, &mut acc);
        let _ = acc.finish().unwrap();

        assert!(sink.events.is_empty(), "events = {:?}", sink.events);
    }

    /// 三对标签经适配器出口均剥离：`<thinking>` / `<reasoning>` 同样生效。
    #[test]
    fn all_tag_pairs_are_stripped_from_content() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive_content(
            &mut buf,
            &mut acc,
            "<thinking>t</thinking>a<reasoning>r</reasoning>b",
        );
        drive_stop(&mut buf, &mut acc);
        let response = acc.finish().unwrap();

        assert_eq!(text_deltas(&sink), "ab");
        assert_eq!(thinking_deltas(&sink), "tr");
        assert_eq!(final_text(&response), "ab");
    }

    /// 流式请求必须携带 `stream: true`。
    #[test]
    fn translate_request_sets_stream_true() {
        let config = OpenAICompatibleConfig {
            api_base: "http://localhost".into(),
            api_key: "test".into(),
            model: "test".into(),
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            disable_thinking: false,
            compat: ProviderCompat::standard(),
        };
        let request = ModelRequest::default();
        let chat_req = translate_request(&request, &config, &MediaCache::new()).unwrap();
        assert_eq!(chat_req.stream, Some(true));
    }

    /// 推理强度默认不出现（`skip_serializing_if`），显式设置时按 provider 字段名发送。
    #[test]
    fn reasoning_effort_is_optional_on_the_wire() {
        let mut config = config_with(ProviderCompat::standard());
        let request = ModelRequest::default();

        let absent = translate_request(&request, &config, &MediaCache::new()).unwrap();
        let json = serde_json::to_value(&absent).unwrap();
        assert!(json.get("reasoning_effort").is_none(), "{json}");

        config.reasoning_effort = Some("low".into());
        let present = translate_request(&request, &config, &MediaCache::new()).unwrap();
        let json = serde_json::to_value(&present).unwrap();
        assert_eq!(json["reasoning_effort"], "low", "{json}");
    }

    /// 「关闭思考」的 wire 形状与门控：`None` ⇒ 整个字段不出现；要求关 + 支持 ⇒ 发 `{"type":"disabled"}`（`off` 是非法 wire 值）；要求关 + 不支持 ⇒ 静默不发。
    #[test]
    fn thinking_control_is_gated_and_optional_on_the_wire() {
        // ① 既有调用（None）⇒ 字段不出现。
        let config = config_with(ProviderCompat::deepseek());
        let request = ModelRequest::default();
        let json =
            serde_json::to_value(translate_request(&request, &config, &MediaCache::new()).unwrap())
                .unwrap();
        assert!(
            json.get("thinking").is_none(),
            "既有调用不得出现 thinking 字段；json = {json}"
        );

        // ② 显式关闭 + provider 支持 ⇒ disabled。
        let request = ModelRequest {
            thinking: Some(ThinkingOverride::off()),
            ..Default::default()
        };
        let json =
            serde_json::to_value(translate_request(&request, &config, &MediaCache::new()).unwrap())
                .unwrap();
        assert_eq!(json["thinking"]["type"], "disabled", "json = {json}");

        // ③ 显式关闭但 provider 不支持 ⇒ 不发。
        let strict = config_with(ProviderCompat::standard());
        let json =
            serde_json::to_value(translate_request(&request, &strict, &MediaCache::new()).unwrap())
                .unwrap();
        assert!(
            json.get("thinking").is_none(),
            "未声明支持的 provider 不得收到 thinking；json = {json}"
        );

        // `Some(true)` 也不发（provider 默认即开启，发它只增风险）。
        let request = ModelRequest {
            thinking: Some(ThinkingOverride {
                thinking: Some(true),
                effort: None,
            }),
            ..Default::default()
        };
        let json =
            serde_json::to_value(translate_request(&request, &config, &MediaCache::new()).unwrap())
                .unwrap();
        assert!(json.get("thinking").is_none(), "json = {json}");
    }

    /// 配置层 `off`（构造期 `disable_thinking`）也要落到 wire：`off` 不是合法 `reasoning_effort` 值，只能走 `thinking` 开关，故与强度字段相互独立。
    #[test]
    fn config_level_off_maps_to_thinking_disabled() {
        let mut config = config_with(ProviderCompat::deepseek());
        // `reasoning_effort` 恒为 None（deepseek 未声明支持强度字段）。
        assert!(config.reasoning_effort.is_none());

        let request = ModelRequest::default();
        let json =
            serde_json::to_value(translate_request(&request, &config, &MediaCache::new()).unwrap())
                .unwrap();
        assert!(
            json.get("thinking").is_none(),
            "默认不得关闭；json = {json}"
        );

        config.disable_thinking = true;
        let json =
            serde_json::to_value(translate_request(&request, &config, &MediaCache::new()).unwrap())
                .unwrap();
        assert_eq!(
            json["thinking"]["type"], "disabled",
            "配置层 off 必须落成 thinking.disabled；json = {json}"
        );

        // 不支持该字段的端点：即使配置要求也**不得**发送。
        let mut strict = config_with(ProviderCompat::standard());
        strict.disable_thinking = true;
        let json =
            serde_json::to_value(translate_request(&request, &strict, &MediaCache::new()).unwrap())
                .unwrap();
        assert!(json.get("thinking").is_none(), "json = {json}");
    }

    /// 请求级强度覆盖穿过 `effort_for` 的门控与折叠，config 侧仍原样透传：config 已由 app 门控过，再门控一次会改变既有字节。
    #[test]
    fn request_level_effort_override_is_gated_but_config_side_passes_through() {
        // 声明支持强度的方言：请求覆盖生效。
        let config = config_with(ProviderCompat::opencode_go());
        let request = ModelRequest {
            thinking: Some(ThinkingOverride {
                thinking: None,
                effort: Some("low".into()),
            }),
            ..Default::default()
        };
        let json =
            serde_json::to_value(translate_request(&request, &config, &MediaCache::new()).unwrap())
                .unwrap();
        assert_eq!(json["reasoning_effort"], "low", "json = {json}");

        // 未声明支持的方言：请求覆盖**不得**绕门控。
        let strict = config_with(ProviderCompat::standard());
        let json =
            serde_json::to_value(translate_request(&request, &strict, &MediaCache::new()).unwrap())
                .unwrap();
        assert!(
            json.get("reasoning_effort").is_none(),
            "standard 不接受强度，请求覆盖也不得绕过；json = {json}"
        );

        // 无请求覆盖 ⇒ 完全回到既有路径（config 值原样透传，不再门控）。
        let mut config = config_with(ProviderCompat::standard());
        config.reasoning_effort = Some("low".into());
        let json = serde_json::to_value(
            translate_request(&ModelRequest::default(), &config, &MediaCache::new()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            json["reasoning_effort"], "low",
            "config 侧必须原样透传（既有行为）；json = {json}"
        );
    }

    /// 能力位置位 ≠ 发送：opencode-go 上默认请求体逐字节不变（两源取或再门控，但默认都是「不干预」）。
    #[test]
    fn enabling_opencode_go_does_not_change_the_default_request_body() {
        let config = config_with(ProviderCompat::opencode_go());
        assert!(
            config.compat.supports_thinking_control,
            "前置：能力位已开启"
        );
        assert!(!config.disable_thinking, "前置：默认不要求关思考");

        let request = ModelRequest::default();
        let json =
            serde_json::to_value(translate_request(&request, &config, &MediaCache::new()).unwrap())
                .unwrap();
        assert!(
            json.get("thinking").is_none(),
            "能力位开启但未要求关思考时，不得发出 thinking；json = {json}"
        );

        // 配了 `off` 之后才落地。
        let mut off = config_with(ProviderCompat::opencode_go());
        off.disable_thinking = true;
        let json =
            serde_json::to_value(translate_request(&request, &off, &MediaCache::new()).unwrap())
                .unwrap();
        assert_eq!(
            json["thinking"]["type"], "disabled",
            "`/effort off` 必须能在网关方言上落地；json = {json}"
        );
    }

    /// 构造一个仅 compat 不同的最小 config。
    fn config_with(compat: ProviderCompat) -> OpenAICompatibleConfig {
        OpenAICompatibleConfig {
            api_base: "http://localhost".into(),
            api_key: "test".into(),
            model: "test".into(),
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            disable_thinking: false,
            compat,
        }
    }

    /// `stream_options: {"include_usage": true}`。
    #[test]
    fn stream_options_serialized_when_supported() {
        let request = ModelRequest::default();
        let on = config_with(ProviderCompat {
            supports_stream_usage: true,
            ..ProviderCompat::standard()
        });
        let json =
            serde_json::to_value(translate_request(&request, &on, &MediaCache::new()).unwrap())
                .unwrap();
        assert_eq!(
            json.get("stream_options"),
            Some(&serde_json::json!({ "include_usage": true })),
            "json = {json}"
        );
    }

    /// `supports_stream_usage = false` 时整个 `stream_options` 字段不出现。
    #[test]
    fn stream_options_omitted_when_unsupported() {
        let request = ModelRequest::default();
        let off = config_with(ProviderCompat {
            supports_stream_usage: false,
            ..ProviderCompat::standard()
        });
        let json =
            serde_json::to_value(translate_request(&request, &off, &MediaCache::new()).unwrap())
                .unwrap();
        assert!(
            json.get("stream_options").is_none(),
            "不支持时不得序列化 stream_options，json = {json}"
        );
    }

    /// 流末包带 usage（`choices: []` + `usage`）时累积为 `ModelResponse.usage` 的实际值而非默认 0。
    #[test]
    fn streamed_usage_is_captured_from_final_chunk() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n",
        );
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
        );
        // usage 尾包：choices 为空，只带统计
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18,\"prompt_cache_hit_tokens\":9,\"prompt_cache_miss_tokens\":2,\"completion_tokens_details\":{\"reasoning_tokens\":4}}}\n",
        );
        drive(&mut buf, &mut acc, b"data: [DONE]\n");

        let response = acc.finish().unwrap();
        assert_eq!(response.usage.input_tokens, 11);
        assert_eq!(response.usage.output_tokens, 7);
        assert_eq!(
            response.usage.prompt_cache_hit_tokens,
            Some(9),
            "缓存命中读数必须从 provider 尾包解析出来"
        );
        assert_eq!(
            response.usage.prompt_cache_miss_tokens, None,
            "`miss` 由 `input − hit` 推导，不落地"
        );
        assert_eq!(
            response.usage.reasoning_tokens,
            Some(4),
            "推理 token 必须从尾包的 completion_tokens_details 解析出来"
        );
    }

    /// 未上报缓存字段的端点：反序列化不失败，但落进 `Usage` 时是 `None`（无读数）而非 `Some(0)`。
    #[test]
    fn streamed_usage_without_cache_fields_defaults_to_zero() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n",
        );
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n",
        );
        drive(&mut buf, &mut acc, b"data: [DONE]\n");
        let response = acc.finish().unwrap();
        assert_eq!(response.usage.input_tokens, 3);
        assert_eq!(
            response.usage.prompt_cache_hit_tokens, None,
            "provider 没报缓存明细 ⇒ 无读数，不得推成 0 命中"
        );
        assert_eq!(response.usage.prompt_cache_miss_tokens, None);
    }

    /// 显式报 `cached_tokens: 0` 的端点：真 0 命中必须是 `Some(0)`，不得折叠成 `None`。
    #[test]
    fn streamed_usage_with_explicit_zero_cache_is_reported() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9760,\"completion_tokens\":4,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n",
        );
        drive(&mut buf, &mut acc, b"data: [DONE]\n");
        let response = acc.finish().unwrap();
        assert_eq!(response.usage.input_tokens, 9760);
        assert_eq!(
            response.usage.prompt_cache_hit_tokens,
            Some(0),
            "显式 0 是真 0，不得与未上报混同"
        );
    }

    /// 流里从头到尾没有 usage（端点不支持 `include_usage`）时退回 `Usage::default()`，不 panic。
    #[test]
    fn streamed_without_usage_defaults_to_zero() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n",
        );
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
        );
        drive(&mut buf, &mut acc, b"data: [DONE]\n");

        let response = acc.finish().unwrap();
        assert_eq!(response.usage, Usage::default());
        assert_eq!(response.usage.input_tokens, 0);
        assert_eq!(response.usage.output_tokens, 0);
    }

    /// 映射表：全部已知方言逐条覆盖（含 Anthropic 系别名与未知值兜底），参数化表让新增方言只需加一行。
    #[test]
    fn normalize_finish_reason_maps_every_known_dialect() {
        let cases: Vec<(Option<&str>, FinishReason)> = vec![
            // OpenAI 系
            (Some("stop"), FinishReason::Stop),
            (Some("tool_calls"), FinishReason::ToolCalls),
            (Some("length"), FinishReason::Length),
            (Some("content_filter"), FinishReason::ContentFilter),
            // Anthropic 系别名（零成本保险）
            (Some("end_turn"), FinishReason::Stop),
            (Some("max_tokens"), FinishReason::Length),
            (Some("tool_use"), FinishReason::ToolCalls),
            // 未知方言 / provider 未给：一律 Other，**不得**猜成 Stop
            (
                Some("some_future_thing"),
                FinishReason::Other("some_future_thing".into()),
            ),
            (None, FinishReason::Other(String::new())),
        ];

        for (raw, expected) in cases {
            let got = normalize_finish_reason(raw.map(str::to_string));
            assert_eq!(got, expected, "raw = {raw:?}");
        }
    }

    /// 下游截断保护的判据来源：只有 `length` / `max_tokens` 算截断，未知值绝不能伪装成正常收尾。
    #[test]
    fn normalize_finish_reason_truncation_flag() {
        assert!(normalize_finish_reason(Some("length".into())).is_truncated());
        assert!(normalize_finish_reason(Some("max_tokens".into())).is_truncated());

        assert!(!normalize_finish_reason(Some("stop".into())).is_truncated());
        assert!(!normalize_finish_reason(None).is_truncated());
        assert!(
            !normalize_finish_reason(Some("some_future_thing".into())).is_truncated(),
            "未知方言不得被判为截断"
        );
    }

    /// 端到端（合成 SSE）：`finish_reason: "length"` 收敛后必须已归一化且 `is_truncated()` —— 守的是 `finish()` 的接线而非映射函数。
    #[test]
    fn streamed_length_finish_reason_is_normalized_to_truncated() {
        let mut sink = RecordingModelSink::default();
        let mut acc = StreamAccumulator::new(&mut sink, false);
        let mut buf: Vec<u8> = Vec::new();

        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cut off\"}}]}\n",
        );
        drive(
            &mut buf,
            &mut acc,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n",
        );
        drive(&mut buf, &mut acc, b"data: [DONE]\n");

        let response = acc.finish().unwrap();
        assert_eq!(response.finish_reason, FinishReason::Length);
        assert!(response.finish_reason.is_truncated());
    }

    /// 构造一个仅重试策略可调的最小 model（client 与网络无关，退避是纯计算）。
    fn model_with_retry(retry: RetryConfig) -> OpenAICompatibleModel {
        OpenAICompatibleModel::with_client(
            config_with(ProviderCompat::standard()),
            reqwest::Client::new(),
        )
        .with_retry(retry)
    }

    /// `max_delay_ms` 是绝对上界：先抖后夹，抖动不得越过它；抖动位置由 `fraction` 注入，故断言不依赖采样概率。
    #[test]
    fn backoff_delay_never_exceeds_hard_cap() {
        let retry = RetryConfig {
            max_attempts: 3,
            base_delay_ms: 10_000_000,
            max_delay_ms: 10,
        };
        let cap = retry.max_delay_ms;
        for fraction in [0.0, 0.25, 0.5, 0.75, 1.0] {
            for attempt in [0_u32, 1, 5, 32] {
                let delay = backoff_delay_with_fraction(attempt, &retry, fraction);
                assert!(
                    delay <= cap,
                    "attempt={attempt} fraction={fraction}：退避 {delay}ms 越过硬上限 {cap}ms"
                );
            }
        }

        // 生产路径（抖动取时钟）同样受硬上限约束。
        let model = model_with_retry(retry);
        let delay = model
            .backoff_delay(0, None)
            .expect("无服务端要求时必有退避值");
        assert!(
            delay <= Duration::from_millis(cap),
            "时钟路径退避 {delay:?} 越过硬上限"
        );
    }

    /// 已吐 delta 后断流：错误消息只带一份 `model provider error:` 前缀，且带出 `source()` 链里的底层根因（`Display` 只剩一句空壳）。
    #[tokio::test]
    async fn stream_truncation_error_has_single_provider_prefix() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // 回环 mock：200 + 半截 SSE，`Content-Length` 大于实发字节 ⇒ hyper 判定消息不完整 ⇒ 传输层错误。
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            // 先读完请求头，避免客户端还在写请求时就回写。
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
            }
            let body = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n";
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len() + 4096
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
            // 留出时间让客户端先收到 delta，再关闭连接。
            std::thread::sleep(Duration::from_millis(50));
        });

        let config = OpenAICompatibleConfig {
            api_base: format!("http://127.0.0.1:{port}/v1"),
            ..config_with(ProviderCompat::standard())
        };
        // 回环地址需绕过代理：`.no_proxy()` 直连，不改进程级 env。
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let model = OpenAICompatibleModel::with_client(config, client).with_retry(RetryConfig {
            max_attempts: 0,
            base_delay_ms: 10,
            max_delay_ms: 10,
        });

        let mut sink = RecordingModelSink::default();
        let error = model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect_err("断流的半截流必须是 Err");
        server.join().unwrap();

        let message = error.to_string();
        assert!(
            matches!(error, ModelError::StreamInterrupted(_)),
            "断流必须是 StreamInterrupted（上层可丢弃增量后重发），而不是 Provider：{message}"
        );
        assert_eq!(
            message.matches("model provider error:").count(),
            1,
            "同一前缀不得出现两次：{message}"
        );
        assert!(
            message.contains("SSE stream error") && message.contains("streaming already began"),
            "应保留流阶段上下文：{message}"
        );
        assert!(
            message.contains(" ← "),
            "断流错误必须带出 source() 链里的根因，不得只剩 Display 空壳：{message}"
        );
    }

    /// 饱和 + 硬上限：`base = 2^63` 时 `base × 2^32` 溢出 `u64`，`saturating_mul` 饱和到 `u64::MAX` 后被夹到恰好上限；断言确定值使 debug 与 release 下都有判别力。
    #[test]
    fn backoff_delay_saturates_without_overflow() {
        let retry = RetryConfig {
            max_attempts: u32::MAX,
            base_delay_ms: 1u64 << 63,
            max_delay_ms: 30_000,
        };
        for fraction in [0.0, 0.25, 0.5, 0.75, 1.0] {
            for attempt in [32_u32, 40, u32::MAX] {
                let delay = backoff_delay_with_fraction(attempt, &retry, fraction);
                assert_eq!(
                    delay, retry.max_delay_ms,
                    "attempt={attempt} fraction={fraction}：饱和后应夹到恰好上限"
                );
            }
        }
    }

    // ---- 请求体序列化缓存 ----

    /// 带 `stream_options` 的最小请求体，供缓存用例观察「写 `chat_request` 后字节是否变了」。
    fn request_with_stream_options() -> ChatCompletionRequest {
        translate_request(
            &ModelRequest::default(),
            &config_with(ProviderCompat::standard()),
            &MediaCache::new(),
        )
        .expect("translate ok")
    }

    /// 缓存真的被用上：两次取值逐字节相等且与缓存里那份 `Arc` 指向同一分配（序列化次数不可观测）。
    #[test]
    fn cached_body_reuses_the_serialized_bytes() {
        let request = request_with_stream_options();
        let mut cache = None;

        let first = cached_body(&request, &mut cache).expect("first serialize");
        assert!(cache.is_some(), "首次取值必须把结果写回缓存");
        let second = cached_body(&request, &mut cache).expect("second take");

        assert_eq!(&*first, &*second, "两份字节必须逐字节相等");
        assert!(
            Arc::ptr_eq(&first, &second),
            "第二次必须命中缓存（同一份 Arc），不得重新序列化"
        );
        assert_eq!(*first, serde_json::to_vec(&request).unwrap());
    }

    /// 反向用例（核心）：改了 `chat_request` 却不失效缓存 ⇒ 仍拿到带 `stream_options` 的旧字节，回退因此永远失败。
    #[test]
    fn stale_cache_would_resend_the_old_body() {
        let mut request = request_with_stream_options();
        assert!(
            request.stream_options.is_some(),
            "前置：请求带 stream_options"
        );

        let mut cache = None;
        let before = cached_body(&request, &mut cache).expect("serialize");

        // 模拟 `attempt` 的回退写入，但**故意不失效缓存**。
        request.stream_options = None;
        let stale = cached_body(&request, &mut cache).expect("stale take");
        assert!(
            Arc::ptr_eq(&before, &stale)
                && String::from_utf8_lossy(&stale).contains("stream_options"),
            "不失效缓存就会重发仍带 stream_options 的陈旧请求体：{}",
            String::from_utf8_lossy(&stale)
        );

        // 正确做法：写入后立即失效 ⇒ 新字节不再含该字段。
        cache = None;
        let refreshed = cached_body(&request, &mut cache).expect("refreshed serialize");
        assert!(
            !String::from_utf8_lossy(&refreshed).contains("stream_options"),
            "失效后必须重新序列化，且不再含 stream_options：{}",
            String::from_utf8_lossy(&refreshed)
        );
    }

    /// 序列化失败归类：确定性失败 ⇒ `Fatal` 而非 `Retryable`，重试只会把预算耗在同一处；请求体上造不出真失败，故用 `from_str` 造 `serde_json::Error` 走 `send` 同一条映射。
    #[test]
    fn serialization_failure_is_fatal_not_retryable() {
        let error = serde_json::from_str::<u8>("not-an-int").expect_err("类型不符必出错");

        match send_error_to_attempt(SendError::Serialize(error)) {
            AttemptError::Fatal {
                error,
                reason_class,
            } => {
                assert!(
                    matches!(error, ModelError::Serde(_)),
                    "序列化失败应映射到既有 Serde 变体，不得新增变体：{error}"
                );
                assert_eq!(reason_class, ModelAttemptReason::Fatal);
            }
            other => panic!(
                "序列化失败必须归为 Fatal（不消耗重试预算），实际是 {}",
                match other {
                    AttemptError::Retryable { .. } => "Retryable",
                    AttemptError::Cancelled { .. } => "Cancelled",
                    AttemptError::Fatal { .. } => unreachable!(),
                }
            ),
        }
    }

    // ---- 回退分支的请求体 ----

    /// 读掉一个请求（头 + `Content-Length` 体），返回整份字节与头结束位置的下标。
    fn read_request(stream: &mut std::net::TcpStream) -> (Vec<u8>, usize) {
        use std::io::Read;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            match stream.read(&mut tmp) {
                Ok(0) | Err(_) => break 0,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                }
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
        let len = headers
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + len {
            match stream.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
        (buf, header_end)
    }

    /// 本地回环 mock：先读完请求（头 + `Content-Length` 体）并按字节记下请求体，再依次回预设响应（断言是逐字节相等）。
    fn spawn_loopback(replies: Vec<Vec<u8>>) -> (String, Arc<std::sync::Mutex<Vec<Vec<u8>>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_thread = seen.clone();
        std::thread::spawn(move || {
            for reply in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let (buf, header_end) = read_request(&mut stream);
                seen_thread.lock().unwrap().push(buf[header_end..].to_vec());
                use std::io::Write;
                let _ = stream.write_all(&reply);
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{port}/v1"), seen)
    }

    /// 回环 mock：写完 `reply` 后**保持连接沉默**（不关不发），验证有界读取与超时兜底不会挂死。
    fn spawn_loopback_then_silence(reply: Vec<u8>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = read_request(&mut stream);
            use std::io::Write;
            let _ = stream.write_all(&reply);
            let _ = stream.flush();
            // 沉默大于任何一例的 idle 超时，免得连接意外关闭把「超时」变成 EOF。
            std::thread::sleep(std::time::Duration::from_secs(10));
            drop(stream);
        });
        format!("http://127.0.0.1:{port}/v1")
    }

    /// 200 + 网关登录页（`text/html`）：必须报 `Provider` 错，不得静默溶成空回答。
    #[tokio::test]
    async fn non_sse_html_gateway_page_errors() {
        let page = "<html><body><h1>login</h1>please sign in</body></html>";
        let (api_base, seen) =
            spawn_loopback(vec![raw_response("200 OK", Some("text/html"), page)]);
        let model = loopback_model(api_base, 0);
        let mut sink = RecordingModelSink::default();

        let error = model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect_err("非 SSE 响应体必须报错");

        let ModelError::Provider(message) = &error else {
            panic!("必须是 Provider 变体，实际是 {error}");
        };
        assert!(message.contains("non-SSE"), "必须明示非 SSE：{message}");
        assert!(
            message.contains("text/html"),
            "必须带实际 Content-Type：{message}"
        );
        assert!(message.contains("200"), "必须带 HTTP 状态：{message}");
        assert!(
            message.contains("login"),
            "必须带 body 摘要关键词：{message}"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// 200 + `application/json` 错误体：同样报错（以前会被当成零 delta 空回答）。
    #[tokio::test]
    async fn non_sse_json_error_body_errors() {
        let body = "{\"error\":{\"message\":\"quota or auth problem\"}}";
        let (api_base, _seen) = spawn_loopback(vec![http_response("200 OK", body)]);
        let model = loopback_model(api_base, 0);
        let mut sink = RecordingModelSink::default();

        let error = model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect_err("200 + JSON 错误体必须报错");

        let ModelError::Provider(message) = &error else {
            panic!("必须是 Provider 变体，实际是 {error}");
        };
        assert!(
            message.contains("application/json"),
            "必须带实际 Content-Type：{message}"
        );
        assert!(message.contains("error"), "必须带 body 摘要：{message}");
    }

    /// 非 SSE 是确定性失败 ⇒ `Fatal`，`max_attempts=3` 也只能发一次请求（不耗重试预算）。
    #[tokio::test]
    async fn non_sse_response_is_fatal_and_not_retried() {
        let (api_base, seen) = spawn_loopback(vec![
            raw_response("200 OK", Some("text/html"), "<html>login</html>"),
            sse_response(super::tests::full_sse_bytes().as_slice()),
            sse_response(super::tests::full_sse_bytes().as_slice()),
            sse_response(super::tests::full_sse_bytes().as_slice()),
        ]);
        let model = loopback_model(api_base, 3);
        let mut sink = RecordingModelSink::default();

        model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect_err("非 SSE 必须失败");

        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "Fatal 不重试：重试的话第二次会命中后面的 SSE 响应并变绿"
        );
    }

    /// `text/event-stream; charset=utf-8` 带参数必须放行（essence 比较，不做全串等值）。
    #[tokio::test]
    async fn sse_with_charset_parameter_is_accepted() {
        let sse = super::tests::full_sse_bytes();
        let (api_base, _seen) = spawn_loopback(vec![raw_response(
            "200 OK",
            Some("text/event-stream; charset=utf-8"),
            &String::from_utf8_lossy(&sse),
        )]);
        let model = loopback_model(api_base, 0);
        let mut sink = RecordingModelSink::default();

        model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect("带 charset 参数的 SSE 必须成功");

        assert_eq!(text_deltas(&sink), "hi");
    }

    /// 缺失 `Content-Type` 头视为不确定、不判错（有些兼容端点不发这个头）。
    #[tokio::test]
    async fn missing_content_type_is_not_rejected() {
        let (api_base, _seen) = spawn_loopback(vec![raw_response(
            "200 OK",
            None,
            &String::from_utf8_lossy(&super::tests::full_sse_bytes()),
        )]);
        let model = loopback_model(api_base, 0);
        let mut sink = RecordingModelSink::default();

        model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect("缺 Content-Type 不得误伤");

        assert_eq!(text_deltas(&sink), "hi");
    }

    /// `body_summary` 去空白：换行与连续空白折叠成单个空格。
    #[test]
    fn body_summary_collapses_whitespace_to_one_line() {
        let summary = body_summary(
            "<html>\n  <body>\t\t<h1>login</h1>\r\n\n</body>\n</html>",
            200,
        );
        assert_eq!(summary, "<html> <body> <h1>login</h1> </body> </html>");
        assert!(!summary.contains('\n'), "不得含换行：{summary}");
    }

    /// `body_summary` 截断：超长（含中文多字节）时只保留 `max_chars` 个**字符**再缀 `…`。
    #[test]
    fn body_summary_truncates_by_chars_not_bytes() {
        let text = "中".repeat(250);
        let summary = body_summary(&text, NON_SSE_SUMMARY_CHARS);
        assert_eq!(
            summary.chars().count(),
            NON_SSE_SUMMARY_CHARS + 1,
            "截断到 max_chars 个字符 + 尾 `…`：{summary}"
        );
        assert!(summary.ends_with('…'), "被截断时必须缀省略号：{summary}");
        assert_eq!(
            summary
                .chars()
                .take(NON_SSE_SUMMARY_CHARS)
                .collect::<String>(),
            "中".repeat(NON_SSE_SUMMARY_CHARS),
            "必须保留前 max_chars 个字符"
        );
    }

    /// `body_summary` 不过限：≤ `max_chars` 时只折叠空白、不截断也不缀 `…`。
    #[test]
    fn body_summary_keeps_short_text_untruncated() {
        let summary = body_summary("{\n  \"error\": \"quota\"\n}", 200);
        assert_eq!(summary, "{ \"error\": \"quota\" }");
        assert!(!summary.ends_with('…'), "未超限不得缀省略号：{summary}");
    }

    /// 300+ 字符的网关 HTML：错误消息只带截断后的摘要，且读取不会卡（8 KiB 上限 + 超时兜底）。
    #[tokio::test]
    async fn non_sse_oversized_body_summary_is_bounded_and_does_not_hang() {
        let mut page = String::from("<html><body><h1>gateway login</h1>");
        for i in 0..40 {
            page.push_str(&format!("<p>row {i} please sign in to continue</p>"));
        }
        page.push_str("<script>");
        page.push_str(&"x".repeat(12 * 1024));
        page.push_str("</script></body></html>");
        assert!(page.len() > NON_SSE_BODY_LIMIT, "夹具必须超过 8 KiB 上限");

        let (api_base, _seen) =
            spawn_loopback(vec![raw_response("200 OK", Some("text/html"), &page)]);
        let model = loopback_model(api_base, 0);
        let mut sink = RecordingModelSink::default();

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            model.complete(ModelRequest::default(), &mut sink),
        )
        .await
        .expect("有界读取不得挂死")
        .expect_err("非 SSE 响应体必须报错");

        let ModelError::Provider(message) = &error else {
            panic!("必须是 Provider 变体，实际是 {error}");
        };
        let summary = message
            .split("body starts with: ")
            .nth(1)
            .unwrap_or_else(|| panic!("消息必须带 body 摘要：{message}"));
        assert!(
            summary.chars().count() <= NON_SSE_SUMMARY_CHARS + 1,
            "摘要必须被截到 ≤{} 字符，不得把整页塞进错误文案：{}",
            NON_SSE_SUMMARY_CHARS + 1,
            summary.chars().count()
        );
        assert!(
            summary.ends_with('…'),
            "超长 body 的摘要必须带省略号：{summary}"
        );
        assert!(
            message.chars().count() < 500,
            "整个错误消息必须长度有界：{} 字符",
            message.chars().count()
        );
    }

    /// `read_bounded_body` 达到上限即停：不得等 EOF 也不得等空闲超时（否则网关页会把错误路径拖到超时）。
    #[tokio::test]
    async fn read_bounded_body_stops_at_limit_without_waiting_for_eof() {
        let mut reply = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n"
            .to_vec();
        reply.extend_from_slice(&[b'x'; 200]);
        let url = spawn_loopback_then_silence(reply);
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("{url}/anything"))
            .send()
            .await
            .expect("回环请求应拿到响应头");

        let body = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            read_bounded_body(response, 16, std::time::Duration::from_secs(5)),
        )
        .await
        .expect("达到 limit 即返回，不得等到空闲超时或 EOF");

        assert_eq!(body, "x".repeat(16), "超限部分必须裁掉：{body}");
    }

    /// 发完头后不吐 body 也不关连接：必须在流空闲超时内返回错误，不得永久挂起。
    #[tokio::test]
    async fn non_sse_body_that_never_arrives_times_out() {
        let reply = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n<div>partial".to_vec();
        let api_base = spawn_loopback_then_silence(reply);
        let model = loopback_model_with_idle(api_base, 0, 1);
        let mut sink = RecordingModelSink::default();

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            model.complete(ModelRequest::default(), &mut sink),
        )
        .await
        .expect("流空闲超时必须在外部守卫内生效")
        .expect_err("非 SSE 响应体必须报错");

        let ModelError::Provider(message) = &error else {
            panic!("必须是 Provider 变体，实际是 {error}");
        };
        assert!(message.contains("non-SSE"), "必须明示非 SSE：{message}");
        assert!(
            message.contains("text/html"),
            "必须带实际 Content-Type：{message}"
        );
        assert!(
            !message.ends_with("body starts with: "),
            "空摘要必须以占位收尾，不得留个悬空的 `body starts with: `：{message}"
        );
    }

    /// 大写 `Content-Type` 必须放行（essence 比较前先小写化）。
    #[tokio::test]
    async fn uppercase_sse_content_type_is_accepted() {
        let sse = super::tests::full_sse_bytes();
        let (api_base, _seen) = spawn_loopback(vec![raw_response(
            "200 OK",
            Some("TEXT/EVENT-STREAM"),
            &String::from_utf8_lossy(&sse),
        )]);
        let model = loopback_model(api_base, 0);
        let mut sink = RecordingModelSink::default();

        model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect("大写 SSE Content-Type 必须成功");

        assert_eq!(text_deltas(&sink), "hi");
    }

    /// `;` 前带空格（`text/event-stream ; charset=utf-8`）必须放行（essence 要 trim）。
    #[tokio::test]
    async fn sse_content_type_with_space_before_parameter_is_accepted() {
        let sse = super::tests::full_sse_bytes();
        let (api_base, _seen) = spawn_loopback(vec![raw_response(
            "200 OK",
            Some("text/event-stream ; charset=utf-8"),
            &String::from_utf8_lossy(&sse),
        )]);
        let model = loopback_model(api_base, 0);
        let mut sink = RecordingModelSink::default();

        model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect("`;` 前有空格也必须放行");

        assert_eq!(text_deltas(&sink), "hi");
    }

    /// essence 精确比较：`application/x-text/event-stream` 不得被误放行（`contains` 会）。
    #[tokio::test]
    async fn non_sse_content_type_containing_marker_is_rejected() {
        let (api_base, _seen) = spawn_loopback(vec![raw_response(
            "200 OK",
            Some("application/x-text/event-stream"),
            "<html>login</html>",
        )]);
        let model = loopback_model(api_base, 0);
        let mut sink = RecordingModelSink::default();

        let error = model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect_err("非 text/event-stream essence 必须报错");

        let ModelError::Provider(message) = &error else {
            panic!("必须是 Provider 变体，实际是 {error}");
        };
        assert!(
            message.contains("application/x-text/event-stream"),
            "必须带实际 Content-Type：{message}"
        );
    }

    /// 空 body 的错误消息用占位而非空串（否则文案以 `body starts with: ` 结尾像被截断）。
    #[test]
    fn empty_body_summary_uses_placeholder() {
        assert_eq!(summary_for_error(""), "(empty body)");
        assert_eq!(summary_for_error("  \n\t "), "(empty body)");
        assert_eq!(summary_for_error("login page"), "login page");
    }

    /// 拼一个回环响应，`content_type` 为 `None` 时故意不发该头。
    fn raw_response(status: &str, content_type: Option<&str>, body: &str) -> Vec<u8> {
        let header = match content_type {
            Some(value) => format!("Content-Type: {value}\r\n"),
            None => String::new(),
        };
        format!(
            "HTTP/1.1 {status}\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn http_response(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// 一条含正文与终止原因的完整 SSE（供回环用例走通成功路径）。
    fn full_sse_bytes() -> Vec<u8> {
        b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n"
            .to_vec()
    }

    fn sse_response(sse: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            sse.len()
        )
        .into_bytes();
        out.extend_from_slice(sse);
        out
    }

    fn loopback_model(api_base: String, max_attempts: u32) -> OpenAICompatibleModel {
        OpenAICompatibleModel::with_client(
            OpenAICompatibleConfig {
                api_base,
                ..config_with(ProviderCompat::standard())
            },
            reqwest::Client::builder().no_proxy().build().unwrap(),
        )
        .with_retry(RetryConfig {
            max_attempts,
            base_delay_ms: 1,
            max_delay_ms: 10,
        })
    }

    /// 同 [`loopback_model`]，但把流空闲超时压到 `idle_secs`（非 SSE 读取路径的超时兜底要靠它，默认 120s 太慢）。
    fn loopback_model_with_idle(
        api_base: String,
        max_attempts: u32,
        idle_secs: u64,
    ) -> OpenAICompatibleModel {
        loopback_model(api_base, max_attempts).with_timeouts(TimeoutConfig {
            connect_secs: 5,
            idle_secs,
        })
    }

    /// 核心用例：`stream_options` 回退分支发出的请求体不含该字段（漏掉缓存失效就会复用陈旧字节、回退永远失败）。
    #[tokio::test]
    async fn stream_options_fallback_resends_a_body_without_the_field() {
        let (api_base, seen) = spawn_loopback(vec![
            http_response(
                "400 Bad Request",
                "{\"error\":\"unknown field: stream_options\"}",
            ),
            sse_response(super::tests::full_sse_bytes().as_slice()),
        ]);
        let model = loopback_model(api_base, 0);
        let mut sink = RecordingModelSink::default();

        model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect("剥掉 stream_options 后应成功");

        let bodies = seen.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "回退必须恰好重发一次");
        assert!(
            String::from_utf8_lossy(&bodies[0]).contains("stream_options"),
            "首次请求必须带 stream_options（否则根本没触发回退）"
        );
        assert!(
            !String::from_utf8_lossy(&bodies[1]).contains("stream_options"),
            "回退重发的必须是**剥掉该字段的新 body**，不得复用缓存里的陈旧字节：{}",
            String::from_utf8_lossy(&bodies[1])
        );
    }

    /// 429 触发外层重试时第二次请求体与第一次逐字节相同（缓存命中，`chat_request` 在重试间未被修改）。
    #[tokio::test]
    async fn retry_after_429_resends_byte_identical_body() {
        let (api_base, seen) = spawn_loopback(vec![
            http_response("429 Too Many Requests", "{}"),
            sse_response(super::tests::full_sse_bytes().as_slice()),
        ]);
        let model = loopback_model(api_base, 2);
        let mut sink = RecordingModelSink::default();

        model
            .complete(ModelRequest::default(), &mut sink)
            .await
            .expect("退避后应成功");

        let bodies = seen.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "应恰好经历一次重试");
        assert_eq!(bodies[0], bodies[1], "重试请求体必须逐字节一致");
    }
}
