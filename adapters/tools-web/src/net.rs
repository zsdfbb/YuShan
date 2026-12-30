//! 网络策略的唯一出口：重定向策略**每跳重跑 `vet_url`**、client 级**不设**总超时（预算归调用方）；重定向策略对链上后端同样生效，但后端初始地址永不经过 `vet_url`。

use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use reqwest::redirect::Policy;
use reqwest::{Client, RequestBuilder};
use ys_protocol::BoundarySource;

use crate::guard;

/// TCP 建连超时。**唯一**归 client 级的超时常量（见模块文档）。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 重定向最大跳数（不含初始请求）。每一跳都要重跑 SSRF 守卫。
pub const MAX_REDIRECTS: usize = 5;

/// 中止探针的轮询间隔 —— 也是中止感知延迟的上界。
const ABORT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// `Content-Length` 是对端的**声明**不是事实，只用于有上限的预分配（`PREALLOC_MAX`）；真实体增长由 `cap` 兜住。
const PREALLOC_MAX: usize = 256 * 1024;

/// 出网 UA。不伪装浏览器，但也不留空白（部分站点直接拒无 UA 请求）。
const USER_AGENT: &str = concat!("yushan-coding-agent/", env!("CARGO_PKG_VERSION"));

/// 一次有界抓取的结果；HTTP 状态码不在这里 —— 非 2xx 已是 [`FetchError::Status`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// **最终** URL（重定向之后）。落盘文件的 `Source:` 行用它，不是模型给的原始 URL。
    pub final_url: String,
    /// `Content-Type` 原样（含 `charset=…`）；缺失为 `None`，分派归 `fetch.rs`。
    pub content_type: Option<String>,
    /// 响应体（**已收完整块**；`capped` 时是前 `cap` 字节）。
    pub body: Vec<u8>,
    /// 是否因达到 `cap` 而**提前停止读取**（不是「读完了但正好等于 cap」）。
    pub capped: bool,
}

/// 抓取失败：本层只如实分类（超时与中止必须可分，搜索链据此选择换家或停链），转换归 `fetch.rs`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// 请求**构造**失败（URL 非法 / header 非法）—— 还没出网。
    Request(String),
    /// DNS / TCP / TLS / 读取中途断流。**对端的可达性问题**。
    Transport(String),
    /// 超预算：要么是 `budget`，要么是调用方在 `RequestBuilder` 上设的切片超时。
    TimedOut,
    /// `BoundarySource::is_aborted()` —— **用户取消**，不是失败。
    Aborted,
    /// 重定向失败：跳数超 [`MAX_REDIRECTS`] 或某一跳没过 [`guard::vet_url`]；理由靠 `err_text` 拼 `source()` 链。
    Redirect(String),
    /// **非 2xx**。带着状态码与最终 URL —— 搜索链的「逐条列理由」要靠它；`retry_after` 仅 429 读（缺省/非法为 `None`）。
    Status {
        status: u16,
        url: String,
        retry_after: Option<u64>,
    },
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(why) => write!(f, "请求非法：{why}"),
            Self::Transport(why) => write!(f, "网络错误：{why}"),
            Self::TimedOut => write!(f, "超时"),
            Self::Aborted => write!(f, "被用户中止"),
            Self::Redirect(why) => write!(f, "重定向被拒：{why}"),
            Self::Status { status, url, .. } => {
                write!(f, "HTTP {status}（来自 {url}）")
            }
        }
    }
}

impl std::error::Error for FetchError {}

/// 构造 HTTP client（UA、[`CONNECT_TIMEOUT`] 建连超时、**不设** client 级总超时、每跳 `vet_url` 的重定向策略）；TLS 初始化失败返回 `Err`，由 `WebConfig` 降级为 `offline()` 而不在启动期 panic。
pub fn build_client() -> Result<Client, reqwest::Error> {
    build_client_with(false)
}

/// [`build_client`] 的可配置构造器：`allow_loopback` 只透传给重定向策略（构造参数非 env，生产恒 `false`）；要绕进程代理请用 [`redirect_policy`]，不要改进程级 env。
pub fn build_client_with(allow_loopback: bool) -> Result<Client, reqwest::Error> {
    Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(redirect_policy(allow_loopback))
        .build()
}

/// 重定向策略：每一跳过 SSRF 守卫且总跳数 ≤ [`MAX_REDIRECTS`]（`previous()` 含初始请求，故判 `>`）；单独 `pub` 是为让测试能把它挂到 `.no_proxy()` 上。
pub fn redirect_policy(allow_loopback: bool) -> Policy {
    Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error(format!("重定向次数过多（最多 {MAX_REDIRECTS} 次）"));
        }
        match guard::vet_url_with(attempt.url(), allow_loopback) {
            Ok(()) => attempt.follow(),
            Err(why) => attempt.error(format!("重定向目标被 SSRF 守卫拒绝：{why}")),
        }
    })
}

/// 有界抓取：`cap` 是字节上限（**越界即停、不排空** —— 对端不会因不被读而卡死），`budget` 包住整次抓取（含建连与读完）；返回原始字节不解码，改成流式解码必须字节级缓冲、只在完整字符边界解码。
pub async fn fetch_capped(
    req: RequestBuilder,
    cap: usize,
    budget: Duration,
    b: Option<&dyn BoundarySource>,
) -> Result<Fetched, FetchError> {
    tokio::select! {
        biased;
        // 中止优先：用户已经取消时，报「超时」会让人以为还能再等一等。
        () = wait_aborted(b) => Err(FetchError::Aborted),
        r = tokio::time::timeout(budget, read_response(req, cap)) => {
            r.unwrap_or(Err(FetchError::TimedOut))
        }
    }
}

/// 发请求 + 校验状态 + 逐 chunk 读到 `cap`。
async fn read_response(req: RequestBuilder, cap: usize) -> Result<Fetched, FetchError> {
    // `mut`：`chunk()` 要 `&mut self`。
    let mut resp = req.send().await.map_err(map_reqwest)?;
    let final_url = resp.url().to_string();
    let status = resp.status();
    if !status.is_success() {
        // 非 2xx **不读体**（错误页正文没有价值）；仅 429 在此先取 `Retry-After` 头再返回。
        let retry_after = if status.as_u16() == 429 {
            let raw = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok());
            crate::parse_retry_after(raw)
        } else {
            None
        };
        return Err(FetchError::Status {
            status: status.as_u16(),
            url: final_url,
            retry_after,
        });
    }

    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let mut body: Vec<u8> = Vec::new();
    if let Some(len) = resp.content_length() {
        // ⚠️ `Content-Length` 是**声明**，不是分配指令。夹在 `cap` 与 `PREALLOC_MAX` 之下。
        let hint = usize::try_from(len)
            .unwrap_or(cap)
            .min(cap)
            .min(PREALLOC_MAX);
        body.reserve(hint);
    }

    let mut capped = false;
    while let Some(chunk) = resp.chunk().await.map_err(map_reqwest)? {
        let room = cap.saturating_sub(body.len());
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            capped = true;
            // 越界即停、**不排空**（见函数文档；与 `exec::run_bounded` 刻意相反）。
            break;
        }
        body.extend_from_slice(&chunk);
    }

    Ok(Fetched {
        final_url,
        content_type,
        body,
        capped,
    })
}

/// 打断等待（中止或插话）；独立成 future 才能在挂起时也中止，事件唤醒为主。
pub(crate) async fn wait_aborted(b: Option<&dyn BoundarySource>) {
    let Some(src) = b else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        tokio::select! {
            biased;
            _ = ys_protocol::wait_interrupt(src) => return,
            _ = tokio::time::sleep(ABORT_POLL_INTERVAL) => {}
        }
        if src.is_aborted() || src.has_pending_steer() {
            return;
        }
    }
}

/// `reqwest::Error` → [`FetchError`]。只做分类，不做文案加工。
fn map_reqwest(e: reqwest::Error) -> FetchError {
    if e.is_redirect() {
        // `reqwest::Error` 的 `Display` 不印 source，被拒理由必须自己从 `source()` 捞。
        FetchError::Redirect(err_text(&e))
    } else if e.is_timeout() {
        // 含调用方在 `RequestBuilder` 上设的切片超时（搜索链的 `slice`）。
        FetchError::TimedOut
    } else if e.is_builder() {
        FetchError::Request(err_text(&e))
    } else {
        // `is_connect` / `is_body` / `is_decode` / 其余一律归「对端可达性」。
        FetchError::Transport(err_text(&e))
    }
}

/// 把 `Display` 与整条 `source()` 链拼成可用文案（`reqwest::Error` 的 `Display` 只印 kind 与 url，看不出被拒原因）。
fn err_text(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(inner) = src {
        out.push_str(": ");
        out.push_str(&inner.to_string());
        src = inner.source();
    }
    out
}
