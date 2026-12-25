//! iLink 客户端：统一鉴权头、长轮询超时与业务错误码映射。

pub mod login;
pub mod poll;
pub mod proto;

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::config::{
    BOT_TYPE, CHANNEL_VERSION, ILINK_APP_ID, LONG_POLL_TIMEOUT_MS, client_version,
};

/// 服务端下载超时比长轮询单次等待多留的余量。
const POLL_SLACK_MS: u64 = 5_000;

pub use proto::*;

pub const PATH_QRCODE: &str = "ilink/bot/get_bot_qrcode";
pub const PATH_QRCODE_STATUS: &str = "ilink/bot/get_qrcode_status";
pub const PATH_UPDATES: &str = "ilink/bot/getupdates";
pub const PATH_SEND_MESSAGE: &str = "ilink/bot/sendmessage";
pub const PATH_CONFIG: &str = "ilink/bot/getconfig";
pub const PATH_SEND_TYPING: &str = "ilink/bot/sendtyping";
pub const PATH_GET_UPLOAD_URL: &str = "ilink/bot/getuploadurl";

#[derive(Debug, thiserror::Error)]
pub enum IlinkError {
    #[error("登录已失效，请重新运行 login")]
    SessionExpired,
    #[error("鉴权失败（HTTP {0}）")]
    Unauthorized(u16),
    #[error("网络失败：{0}")]
    Http(#[from] reqwest::Error),
    #[error("读取输入失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("响应解析失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("服务端返回 ret={ret:?} errcode={errcode:?}：{errmsg}")]
    Business {
        ret: Option<i64>,
        errcode: Option<i64>,
        errmsg: String,
    },
}

pub struct IlinkClient {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
    uin: String,
}

impl IlinkClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_client(base_url, reqwest::Client::new())
    }

    /// 注入调用方的 `reqwest::Client`（连接策略归调用方）—— 测试用 `no_proxy` 的 client 绕开本机代理。
    // 消费方是测试；生产路径一律用 `new`（跟随系统代理）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_client(base_url: impl Into<String>, http: reqwest::Client) -> Self {
        Self {
            http,
            base_url: base_url.into(),
            token: None,
            uin: base64(random_u32().to_string().as_bytes()),
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// 请求体只带 `local_token_list`：服务端按它判断本机是否已有可用凭证。
    pub async fn get_bot_qrcode(&self) -> Result<QRCodeResp, IlinkError> {
        let path = format!("{PATH_QRCODE}?bot_type={BOT_TYPE}");
        let body = serde_json::json!({ "local_token_list": [] });
        let resp: QRCodeResp = self.post(&path, &body, None).await?.unwrap_or_default();
        check_codes(resp.ret, resp.errcode, resp.errmsg.clone())?;
        Ok(resp)
    }

    /// 二维码状态是 GET + query：服务端只在查询串上读 `qrcode` / `verify_code`。
    pub async fn get_qrcode_status(
        &self,
        qrcode: &str,
        verify_code: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<QRStatusResp, IlinkError> {
        let mut path = format!("{PATH_QRCODE_STATUS}?qrcode={}", percent_encode(qrcode));
        if let Some(code) = verify_code.map(str::trim).filter(|c| !c.is_empty()) {
            path.push_str("&verify_code=");
            path.push_str(&percent_encode(code));
        }
        let url = match base_url {
            Some(base) => join_url(base, &path),
            None => self.endpoint(&path),
        };
        let resp: QRStatusResp = self
            .read_json(
                url,
                app_headers(),
                Duration::from_millis(LONG_POLL_TIMEOUT_MS),
            )
            .await?
            .unwrap_or_default();
        check_codes(resp.ret, resp.errcode, resp.errmsg.clone())?;
        Ok(resp)
    }

    /// 长轮询一次；客户端超时返回空响应。
    pub async fn get_updates(
        &self,
        cursor: &str,
        timeout_ms: u64,
    ) -> Result<GetUpdatesResp, IlinkError> {
        let body = GetUpdatesReq {
            get_updates_buf: cursor.to_string(),
            base_info: BaseInfo::default(),
        };
        let timeout = Some(Duration::from_millis(
            timeout_ms.saturating_add(POLL_SLACK_MS),
        ));
        match self
            .post::<_, GetUpdatesResp>(PATH_UPDATES, &body, timeout)
            .await
        {
            Ok(resp) => {
                let resp = resp.unwrap_or_default();
                check_codes(resp.ret, resp.errcode, resp.errmsg.clone())?;
                Ok(resp)
            }
            Err(IlinkError::Http(e)) if e.is_timeout() => Ok(GetUpdatesResp::default()),
            Err(e) => Err(e),
        }
    }

    pub async fn send_message(&self, msg: &WeixinMessage) -> Result<(), IlinkError> {
        let body = SendMessageReq {
            msg: msg.clone(),
            base_info: BaseInfo::default(),
        };
        let resp: SendMessageResp = self
            .post(PATH_SEND_MESSAGE, &body, None)
            .await?
            .unwrap_or_default();
        check_codes(resp.ret, resp.errcode, resp.errmsg)?;
        Ok(())
    }

    pub async fn get_config(
        &self,
        ilink_user_id: &str,
        context_token: Option<&str>,
    ) -> Result<GetConfigResp, IlinkError> {
        let body = GetConfigReq {
            ilink_user_id: ilink_user_id.to_string(),
            context_token: context_token.map(str::to_string),
            base_info: BaseInfo::default(),
        };
        let resp: GetConfigResp = self
            .post(PATH_CONFIG, &body, None)
            .await?
            .unwrap_or_default();
        check_codes(resp.ret, resp.errcode, resp.errmsg.clone())?;
        Ok(resp)
    }

    pub async fn send_typing(&self, req: &SendTypingReq) -> Result<(), IlinkError> {
        let resp: SendTypingResp = self
            .post(PATH_SEND_TYPING, req, None)
            .await?
            .unwrap_or_default();
        check_codes(resp.ret, resp.errcode, resp.errmsg)?;
        Ok(())
    }

    /// 请求 CDN 上传预签名 URL；空响应体视为协议错误。
    pub async fn get_upload_url(
        &self,
        req: &GetUploadUrlReq,
    ) -> Result<GetUploadUrlResp, IlinkError> {
        let timeout = Some(Duration::from_secs(crate::config::CDN_FETCH_TIMEOUT_SECS));
        let resp: GetUploadUrlResp = self
            .post(PATH_GET_UPLOAD_URL, req, timeout)
            .await?
            .ok_or_else(|| IlinkError::Business {
                ret: None,
                errcode: None,
                errmsg: "getuploadurl 响应体为空".into(),
            })?;
        check_codes(resp.ret, resp.errcode, resp.errmsg.clone())?;
        Ok(resp)
    }

    fn endpoint(&self, path: &str) -> String {
        join_url(&self.base_url, path)
    }

    async fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        timeout: Option<Duration>,
    ) -> Result<Option<T>, IlinkError> {
        let url = self.endpoint(path);
        self.post_url(&url, body, timeout).await
    }

    async fn post_url<B: Serialize, T: DeserializeOwned>(
        &self,
        url: &str,
        body: &B,
        timeout: Option<Duration>,
    ) -> Result<Option<T>, IlinkError> {
        let mut rb = self.http.post(url).headers(self.post_headers()).json(body);
        if let Some(t) = timeout {
            rb = rb.timeout(t);
        }
        self.read_json_rb(rb).await
    }

    async fn read_json<T: DeserializeOwned>(
        &self,
        url: String,
        headers: HeaderMap,
        timeout: Duration,
    ) -> Result<Option<T>, IlinkError> {
        let rb = self.http.get(url).headers(headers).timeout(timeout);
        self.read_json_rb(rb).await
    }

    async fn read_json_rb<T: DeserializeOwned>(
        &self,
        rb: reqwest::RequestBuilder,
    ) -> Result<Option<T>, IlinkError> {
        let resp = rb.send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(match status.as_u16() {
                401 | 403 => IlinkError::Unauthorized(status.as_u16()),
                code => IlinkError::Business {
                    ret: None,
                    errcode: Some(code as i64),
                    errmsg: "HTTP 非 2xx".into(),
                },
            });
        }
        let text = resp.text().await?;
        if text.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str(&text)?))
    }

    fn post_headers(&self) -> HeaderMap {
        build_headers(self.token.as_deref(), &self.uin)
    }
}

/// 测试专用的 `no_proxy` client：本机跑着系统代理时，`reqwest::Client::new()` 会把发往回环地址的请求
/// 交给代理（macOS 上实测代理对这类请求回 503），mock 服务器根本收不到。
/// **不能改写进程 env**（同 binary 内并行测试的 env 读取会与它竞争），故逐 client 关代理。
#[cfg(test)]
pub(crate) fn no_proxy_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build no-proxy client")
}

/// 测试专用的 `IlinkClient`：注入 `no_proxy` 的 client（见 [`no_proxy_client`]）。
#[cfg(test)]
pub(crate) fn test_client(base_url: impl Into<String>) -> IlinkClient {
    IlinkClient::with_client(base_url, no_proxy_client())
}

pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// 只保留 RFC 3986 unreserved 字符，其余按 UTF-8 字节百分号编码。
pub(crate) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub(crate) fn app_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("ilink-app-id", HeaderValue::from_static(ILINK_APP_ID));
    h.insert(
        "ilink-app-clientversion",
        HeaderValue::from_str(&client_version(CHANNEL_VERSION).to_string())
            .expect("客户端版本号可作头值"),
    );
    h
}

pub(crate) fn build_headers(token: Option<&str>, uin: &str) -> HeaderMap {
    let mut h = app_headers();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    h.insert(
        "authorizationtype",
        HeaderValue::from_static("ilink_bot_token"),
    );
    h.insert(
        "x-wechat-uin",
        HeaderValue::from_str(uin).expect("uin 为 base64 合法头值"),
    );
    if let Some(v) = token.and_then(|t| HeaderValue::from_str(&format!("Bearer {t}")).ok()) {
        h.insert(AUTHORIZATION, v);
    }
    h
}

fn check_codes(
    ret: Option<i64>,
    errcode: Option<i64>,
    errmsg: Option<String>,
) -> Result<(), IlinkError> {
    if proto::is_session_expired(ret, errcode) {
        return Err(IlinkError::SessionExpired);
    }
    let bad = |v: Option<i64>| matches!(v, Some(c) if c != 0);
    if bad(ret) || bad(errcode) {
        return Err(IlinkError::Business {
            ret,
            errcode,
            errmsg: errmsg.unwrap_or_default(),
        });
    }
    Ok(())
}

/// 每条出站消息唯一的客户端 ID，参考实现用 `前缀:毫秒-随机hex`。
pub(crate) fn new_client_id() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("yushan-weixin:{millis}-{:08x}", random_u32())
}

fn random_u32() -> u32 {
    let mut hasher = RandomState::new().build_hasher();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.write_u128(nanos);
    hasher.finish() as u32
}

/// 标准字母表 base64，带 `=` 填充。
pub(crate) fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0] as u32,
            *chunk.get(1).unwrap_or(&0) as u32,
            *chunk.get(2).unwrap_or(&0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        for i in 0..4usize {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i)) as usize & 0x3f] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_version_reaches_header() {
        let h = build_headers(Some("tok"), "MTIz");
        let want = client_version(CHANNEL_VERSION).to_string();
        assert_eq!(h["ilink-app-clientversion"].to_str().unwrap(), want);
        assert_eq!(want, "132102");
        assert_eq!(h["ilink-app-id"].to_str().unwrap(), ILINK_APP_ID);
        assert_eq!(h["x-wechat-uin"].to_str().unwrap(), "MTIz");
        assert_eq!(h["authorizationtype"].to_str().unwrap(), "ilink_bot_token");
        assert_eq!(h[AUTHORIZATION].to_str().unwrap(), "Bearer tok");
    }

    #[test]
    fn token_absent_omits_authorization() {
        let h = build_headers(None, "MTIz");
        assert!(h.get(AUTHORIZATION).is_none());
        assert_eq!(h[CONTENT_TYPE].to_str().unwrap(), "application/json");
        let app = app_headers();
        assert!(app.get(CONTENT_TYPE).is_none());
        assert_eq!(app.len(), 2);
    }

    #[test]
    fn uin_is_base64_of_decimal() {
        let uin = base64(42u32.to_string().as_bytes());
        assert_eq!(uin, "NDI=");
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
    }

    #[test]
    fn join_url_tolerates_slashes() {
        assert_eq!(join_url("https://h/", "/a"), "https://h/a");
        assert_eq!(join_url("https://h", "a"), "https://h/a");
    }

    #[test]
    fn percent_encode_keeps_unreserved_only() {
        assert_eq!(percent_encode("QR1"), "QR1");
        assert_eq!(percent_encode("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("1&2=3"), "1%262%3D3");
        assert_eq!(percent_encode("码"), "%E7%A0%81");
    }

    #[test]
    fn check_codes_maps_business_and_expiry() {
        assert!(matches!(
            check_codes(Some(-14), None, None),
            Err(IlinkError::SessionExpired)
        ));
        assert!(matches!(
            check_codes(None, Some(-14), None),
            Err(IlinkError::SessionExpired)
        ));
        assert!(check_codes(Some(0), Some(0), None).is_ok());
        assert!(matches!(
            check_codes(Some(-1), Some(0), Some("坏".into())),
            Err(IlinkError::Business { .. })
        ));
    }
}
