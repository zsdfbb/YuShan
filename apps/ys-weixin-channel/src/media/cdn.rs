//! CDN 上传下载：URL 拼法、超限与截断判定、重试。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::time::Duration;

use md5::{Digest, Md5};

use crate::config::{CDN_BASE, CDN_FETCH_RETRIES, CDN_FETCH_TIMEOUT_SECS};
use crate::ilink::{BaseInfo, CDNMedia, GetUploadUrlReq, GetUploadUrlResp, IlinkClient};

use super::{MediaError, aes};

/// 密文比明文最多多一个填充块。
const CIPHER_SLACK: u64 = 16;

#[derive(Debug)]
pub struct UploadedInfo {
    pub download_param: String,
    pub aes_key_hex: String,
    pub file_size: u64,
    pub cipher_size: u64,
}

/// 下载并解密（有 aes_key 时）或原样下载。
pub async fn download(
    http: &reqwest::Client,
    media: &CDNMedia,
    aes_key: Option<&str>,
    limit: u64,
) -> Result<Vec<u8>, MediaError> {
    download_from(http, media, aes_key, limit, CDN_BASE).await
}

/// `cdn_base` 只在缺 `full_url` 时用于拼接下载 URL。
pub async fn download_from(
    http: &reqwest::Client,
    media: &CDNMedia,
    aes_key: Option<&str>,
    limit: u64,
    cdn_base: &str,
) -> Result<Vec<u8>, MediaError> {
    let url = download_url(media, cdn_base)?;
    let outcome = fetch_capped(http, &url, limit).await;
    let cipher = outcome?;
    let bytes = match non_empty(aes_key) {
        Some(encoded) => {
            let key = aes::parse_aes_key(encoded)?;
            let plain = aes::decrypt_ecb(&cipher, &key)?;
            if plain.len() as u64 > limit {
                return Err(MediaError::TooLarge(plain.len() as u64, limit));
            }
            plain
        }
        None => cipher,
    };
    Ok(bytes)
}

/// 读文件 → md5 → getuploadurl → 加密 → POST 密文 → 拿 x-encrypted-param。
pub async fn upload(
    client: &IlinkClient,
    path: &Path,
    to_user: &str,
    media_type: i32,
    limit: u64,
) -> Result<UploadedInfo, MediaError> {
    let declared = tokio::fs::metadata(path).await?.len();
    if declared > limit {
        return Err(MediaError::TooLarge(declared, limit));
    }
    let plain = tokio::fs::read(path).await?;
    if plain.len() as u64 > limit {
        return Err(MediaError::TooLarge(plain.len() as u64, limit));
    }
    let rawsize = plain.len() as u64;
    let filesize = aes::padded_size(plain.len()) as u64;
    let filekey = hex(&random_bytes(16));
    let key = random_key();
    let aes_key_hex = hex(&key);

    let req = GetUploadUrlReq {
        filekey: Some(filekey.clone()),
        media_type: Some(media_type),
        to_user_id: Some(to_user.to_string()),
        rawsize: Some(rawsize),
        rawfilemd5: Some(md5_hex(&plain)),
        filesize: Some(filesize),
        no_need_thumb: Some(true),
        aeskey: Some(aes_key_hex.clone()),
        base_info: BaseInfo::default(),
    };
    let resp = client
        .get_upload_url(&req)
        .await
        .map_err(|e| MediaError::Transport(format!("getuploadurl 失败：{e}")))?;
    let url = upload_url(&resp, &filekey)?;
    let cipher = aes::encrypt_ecb(&plain, &key)?;
    let download_param = post_capped(client.http(), &url, cipher).await?;
    Ok(UploadedInfo {
        download_param,
        aes_key_hex,
        file_size: rawsize,
        cipher_size: filesize,
    })
}

fn download_url(media: &CDNMedia, cdn_base: &str) -> Result<String, MediaError> {
    if let Some(url) = non_empty(media.full_url.as_deref()) {
        return Ok(url.to_string());
    }
    let param = non_empty(media.encrypt_query_param.as_deref())
        .ok_or_else(|| MediaError::Transport("媒体缺少 full_url 与 encrypt_query_param".into()))?;
    Ok(format!(
        "{cdn_base}/download?encrypted_query_param={}",
        percent_encode(param)
    ))
}

fn upload_url(resp: &GetUploadUrlResp, filekey: &str) -> Result<String, MediaError> {
    if let Some(url) = non_empty(resp.upload_full_url.as_deref()) {
        return Ok(url.to_string());
    }
    let param = non_empty(resp.upload_param.as_deref())
        .ok_or_else(|| MediaError::Transport("getuploadurl 未返回上传 URL".into()))?;
    Ok(format!(
        "{CDN_BASE}/upload?encrypted_query_param={}&filekey={}",
        percent_encode(param),
        percent_encode(filekey)
    ))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// 只保留 RFC 3986 unreserved 字符，其余按 UTF-8 字节百分号编码。
fn percent_encode(input: &str) -> String {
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

/// 确定性失败（4xx / 超限 / 缺响应头）不进重试。
enum Failure {
    Fatal(MediaError),
    Retryable(MediaError),
}

impl Failure {
    fn retryable(msg: impl Into<String>) -> Self {
        Self::Retryable(MediaError::Transport(msg.into()))
    }

    fn from_status(action: &str, status: reqwest::StatusCode) -> Self {
        let err = MediaError::Transport(format!("CDN {action}失败 HTTP {}", status.as_u16()));
        if status.is_client_error() {
            Self::Fatal(err)
        } else {
            Self::Retryable(err)
        }
    }
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(500 * u64::from(attempt))
}

async fn fetch_capped(
    http: &reqwest::Client,
    url: &str,
    limit: u64,
) -> Result<Vec<u8>, MediaError> {
    let mut last = MediaError::Transport("CDN 下载未执行".into());
    for attempt in 1..=CDN_FETCH_RETRIES {
        match fetch_once(http, url, limit).await {
            Ok(bytes) => return Ok(bytes),
            Err(Failure::Fatal(e)) => {
                return Err(e);
            }
            Err(Failure::Retryable(e)) => {
                last = e;
                if attempt < CDN_FETCH_RETRIES {
                    tokio::time::sleep(backoff(attempt)).await;
                }
            }
        }
    }
    Err(last)
}

async fn fetch_once(http: &reqwest::Client, url: &str, limit: u64) -> Result<Vec<u8>, Failure> {
    let mut resp = http
        .get(url)
        .timeout(Duration::from_secs(CDN_FETCH_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|e| Failure::retryable(format!("CDN 下载请求失败：{e}")))?;
    if !resp.status().is_success() {
        return Err(Failure::from_status("下载", resp.status()));
    }
    let ceiling = limit.saturating_add(CIPHER_SLACK);
    let declared = resp.content_length();
    if let Some(size) = declared.filter(|size| *size > ceiling) {
        return Err(Failure::Fatal(MediaError::TooLarge(size, limit)));
    }
    let mut got: Vec<u8> = Vec::with_capacity(declared.unwrap_or(0).min(ceiling) as usize);
    let mut read_err: Option<reqwest::Error> = None;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let total = got.len() as u64 + chunk.len() as u64;
                if total > ceiling {
                    return Err(Failure::Fatal(MediaError::TooLarge(total, limit)));
                }
                got.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        }
    }
    if let Some(size) = declared.filter(|size| got.len() as u64 != *size) {
        return Err(Failure::retryable(format!(
            "CDN 响应被截断（声明 {size} 字节，实收 {} 字节）",
            got.len()
        )));
    }
    match read_err {
        Some(e) => Err(Failure::retryable(format!("CDN 读取中断：{e}"))),
        None => Ok(got),
    }
}

async fn post_capped(
    http: &reqwest::Client,
    url: &str,
    cipher: Vec<u8>,
) -> Result<String, MediaError> {
    let mut last = MediaError::Transport("CDN 上传未执行".into());
    for attempt in 1..=CDN_FETCH_RETRIES {
        match post_once(http, url, &cipher).await {
            Ok(param) => return Ok(param),
            Err(Failure::Fatal(e)) => return Err(e),
            Err(Failure::Retryable(e)) => {
                last = e;
                if attempt < CDN_FETCH_RETRIES {
                    tokio::time::sleep(backoff(attempt)).await;
                }
            }
        }
    }
    Err(last)
}

async fn post_once(http: &reqwest::Client, url: &str, cipher: &[u8]) -> Result<String, Failure> {
    let resp = http
        .post(url)
        .timeout(Duration::from_secs(CDN_FETCH_TIMEOUT_SECS))
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(cipher.to_vec())
        .send()
        .await
        .map_err(|e| Failure::retryable(format!("CDN 上传请求失败：{e}")))?;
    if resp.status().as_u16() != 200 {
        return Err(Failure::from_status("上传", resp.status()));
    }
    match resp
        .headers()
        .get("x-encrypted-param")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(param) => Ok(param.to_string()),
        None => Err(Failure::Fatal(MediaError::Transport(
            "CDN 上传响应缺少 x-encrypted-param".into(),
        ))),
    }
}

fn md5_hex(bytes: &[u8]) -> String {
    hex(&Md5::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_key() -> [u8; 16] {
    let bytes = random_bytes(16);
    let mut key = [0u8; 16];
    key.copy_from_slice(&bytes);
    key
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let mut hasher = RandomState::new().build_hasher();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        hasher.write_u128(nanos);
        hasher.write_usize(out.len());
        out.extend_from_slice(&hasher.finish().to_le_bytes());
    }
    out.truncate(n);
    out
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use base64::Engine as _;

    use super::*;
    use crate::ilink::UPLOAD_TYPE_FILE;

    const KEY: [u8; 16] = [7u8; 16];

    #[derive(Clone)]
    struct Req {
        n: usize,
        method: String,
        path: String,
        body: Vec<u8>,
    }

    enum Length {
        Auto,
        Explicit(u64),
        Omit,
    }

    struct Reply {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: Vec<u8>,
        length: Length,
        /// 写完响应头之后、写响应体之前等待；用于「不读 body」用例。
        delay: Duration,
    }

    impl Reply {
        fn ok(body: Vec<u8>) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body,
                length: Length::Auto,
                delay: Duration::ZERO,
            }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: Vec::new(),
                length: Length::Auto,
                delay: Duration::ZERO,
            }
        }

        fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
            self.headers.push((name, value.into()));
            self
        }
    }

    struct Mock {
        base: String,
        log: Arc<Mutex<Vec<Req>>>,
    }

    impl Mock {
        fn start(handler: impl Fn(&Req, &str) -> Reply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环端口");
            let base = format!("http://{}", listener.local_addr().expect("本地地址"));
            let log = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&log);
            let handler = Arc::new(handler);
            let handle = Arc::clone(&handler);
            let origin = base.clone();
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(mut stream) = conn else { break };
                    let Some((method, path, body)) = read_request(&mut stream) else {
                        continue;
                    };
                    let req = {
                        let mut log = recorded.lock().expect("mock 记录锁");
                        let req = Req {
                            n: log.len(),
                            method,
                            path,
                            body,
                        };
                        log.push(req.clone());
                        req
                    };
                    let reply = handle(&req, &origin);
                    respond(&mut stream, &reply);
                }
            });
            Self { base, log }
        }

        fn hits(&self) -> usize {
            self.log.lock().expect("mock 记录锁").len()
        }

        fn requests(&self) -> Vec<Req> {
            self.log.lock().expect("mock 记录锁").clone()
        }
    }

    fn read_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .ok()?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while find_head_end(&buf).is_none() {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let end = find_head_end(&buf)?;
        let head = String::from_utf8_lossy(&buf[..end]).to_string();
        let mut lines = head.lines();
        let mut first = lines.next()?.split_whitespace();
        let method = first.next()?.to_string();
        let path = first.next()?.to_string();
        let declared = lines
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .next()
            .unwrap_or(0);
        let mut body = buf[end + 4..].to_vec();
        while body.len() < declared {
            let want = (declared - body.len()).min(chunk.len());
            let n = stream.read(&mut chunk[..want]).ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        Some((method, path, body))
    }

    fn find_head_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    fn reason(status: u16) -> &'static str {
        match status {
            200 => "OK",
            404 => "Not Found",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Unknown",
        }
    }

    fn respond(stream: &mut TcpStream, reply: &Reply) {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nConnection: close\r\n",
            reply.status,
            reason(reply.status)
        );
        for (name, value) in &reply.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        match reply.length {
            Length::Auto => head.push_str(&format!("Content-Length: {}\r\n", reply.body.len())),
            Length::Explicit(n) => head.push_str(&format!("Content-Length: {n}\r\n")),
            Length::Omit => {}
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();
        if !reply.delay.is_zero() {
            std::thread::sleep(reply.delay);
        }
        let _ = stream.write_all(&reply.body);
        let _ = stream.flush();
    }

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wx-cdn-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn media(full_url: Option<&str>, param: Option<&str>) -> CDNMedia {
        CDNMedia {
            encrypt_query_param: param.map(str::to_string),
            aes_key: None,
            encrypt_type: None,
            full_url: full_url.map(str::to_string),
        }
    }

    fn key_b64() -> String {
        base64::engine::general_purpose::STANDARD.encode(KEY)
    }

    #[test]
    fn download_url_from_full_url() {
        let url = download_url(
            &media(Some("https://cdn.example/x?y=1"), Some("p=1")),
            CDN_BASE,
        )
        .unwrap();
        assert_eq!(url, "https://cdn.example/x?y=1");
        assert!(!url.contains(CDN_BASE), "{url}");
    }

    #[test]
    fn download_url_built_when_no_full_url() {
        let url = download_url(&media(None, Some("a b&c=d/e")), CDN_BASE).unwrap();
        assert_eq!(
            url,
            format!("{CDN_BASE}/download?encrypted_query_param=a%20b%26c%3Dd%2Fe")
        );
        assert!(download_url(&media(None, None), CDN_BASE).is_err());
        assert!(download_url(&media(Some("   "), None), CDN_BASE).is_err());
    }

    #[tokio::test]
    async fn download_rejects_by_content_length() {
        let mock = Mock::start(|_, _| Reply {
            status: 200,
            headers: Vec::new(),
            body: vec![9u8; 1000],
            length: Length::Explicit(1000),
            delay: Duration::from_secs(3),
        });
        // 进程内首次构造 reqwest::Client 会做系统代理探测（实测约 4s），计时必须排除它。
        let client = reqwest::Client::new();
        let started = std::time::Instant::now();
        let err = download_from(&client, &media(None, Some("p=1")), None, 100, &mock.base)
            .await
            .expect_err("声明超限必须拒");
        assert!(matches!(err, MediaError::TooLarge(1000, 100)), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "必须在读 body 前返回，耗时 {:?}",
            started.elapsed()
        );
        assert_eq!(mock.hits(), 1, "超限不重试");
    }

    #[tokio::test]
    async fn download_rejects_oversize_stream() {
        let mock = Mock::start(|_, _| Reply {
            status: 200,
            headers: Vec::new(),
            body: vec![1u8; 200],
            length: Length::Omit,
            delay: Duration::ZERO,
        });
        let err = download_from(
            &reqwest::Client::new(),
            &media(None, Some("p=1")),
            None,
            100,
            &mock.base,
        )
        .await
        .expect_err("无 content-length 时实收超限也必须拒");
        match err {
            MediaError::TooLarge(got, limit) => {
                assert!(got > 116, "{got}");
                assert_eq!(limit, 100);
            }
            other => panic!("期望 TooLarge，实为 {other:?}"),
        }
        assert_eq!(mock.hits(), 1, "超限不重试");
    }

    #[tokio::test]
    async fn download_detects_truncation() {
        let mock = Mock::start(|_, _| Reply {
            status: 200,
            headers: Vec::new(),
            body: vec![2u8; 50],
            length: Length::Explicit(100),
            delay: Duration::ZERO,
        });
        let err = download_from(
            &reqwest::Client::new(),
            &media(None, Some("p=1")),
            None,
            1024,
            &mock.base,
        )
        .await
        .expect_err("截断必须报错");
        assert!(
            matches!(err, MediaError::Transport(ref m) if m.contains("截断")),
            "{err:?}"
        );
        assert!(format!("{err}").contains("100"), "{err}");
        assert!(format!("{err}").contains("50"), "{err}");
    }

    #[tokio::test]
    async fn download_retries_on_5xx_then_succeeds() {
        let mock = Mock::start(|req, _| {
            if req.n < 2 {
                Reply::status(500)
            } else {
                Reply::ok(b"done".to_vec())
            }
        });
        let got = download_from(
            &reqwest::Client::new(),
            &media(None, Some("p=1")),
            None,
            1024,
            &mock.base,
        )
        .await
        .expect("第三次必须成功");
        assert_eq!(got, b"done");
        assert_eq!(mock.hits(), 3);
    }

    #[tokio::test]
    async fn download_does_not_retry_4xx() {
        let mock = Mock::start(|_, _| Reply::status(404));
        let err = download_from(
            &reqwest::Client::new(),
            &media(None, Some("p=1")),
            None,
            1024,
            &mock.base,
        )
        .await
        .expect_err("404 必须失败");
        assert!(
            matches!(err, MediaError::Transport(ref m) if m.contains("404")),
            "{err:?}"
        );
        assert_eq!(mock.hits(), 1, "4xx 不重试");
    }

    #[tokio::test]
    async fn download_decrypts_with_key() {
        let plain: Vec<u8> = (0..100u8).collect();
        let cipher = aes::encrypt_ecb(&plain, &KEY).unwrap();
        let mock = Mock::start(move |_, _| Reply::ok(cipher.clone()));
        let got = download_from(
            &reqwest::Client::new(),
            &media(None, Some("p=1")),
            Some(&key_b64()),
            1024,
            &mock.base,
        )
        .await
        .expect("解密成功");
        assert_eq!(got, plain);
        assert_eq!(mock.hits(), 1);
    }

    #[tokio::test]
    async fn download_plain_without_key() {
        let mock = Mock::start(|_, _| Reply::ok(b"plain-bytes".to_vec()));
        let got = download_from(
            &reqwest::Client::new(),
            &media(None, Some("p=1")),
            Some("  "),
            1024,
            &mock.base,
        )
        .await
        .expect("无 key 时原样返回");
        assert_eq!(got, b"plain-bytes");
    }

    #[tokio::test]
    async fn upload_builds_request_fields() {
        let dir = tmp_dir("fields");
        let path = dir.join("a.bin");
        let plain: Vec<u8> = (0..100u8).collect();
        std::fs::write(&path, &plain).expect("写样本文件");
        let mock = Mock::start(move |req, origin| {
            if req.path.starts_with("/ilink/bot/getuploadurl") {
                Reply::ok(
                    format!(r#"{{"ret":0,"upload_full_url":"{origin}/upload?x=1"}}"#).into_bytes(),
                )
            } else {
                Reply::ok(Vec::new()).with_header("x-encrypted-param", "param-abc")
            }
        });
        let client = IlinkClient::new(mock.base.clone());
        let info = upload(&client, &path, "u1", UPLOAD_TYPE_FILE, 1 << 20)
            .await
            .expect("上传成功");
        assert_eq!(info.download_param, "param-abc");
        assert_eq!(info.file_size, 100);
        assert_eq!(info.cipher_size, 112);
        assert_eq!(info.aes_key_hex.len(), 32);
        assert!(info.aes_key_hex.chars().all(|c| c.is_ascii_hexdigit()));

        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).expect("请求体是 JSON");
        assert_eq!(body["rawsize"], serde_json::json!(100));
        assert_eq!(body["filesize"], serde_json::json!(112));
        assert_eq!(body["rawfilemd5"], serde_json::json!(md5_hex(&plain)));
        assert_eq!(body["media_type"], serde_json::json!(UPLOAD_TYPE_FILE));
        assert_eq!(body["to_user_id"], serde_json::json!("u1"));
        assert_eq!(body["no_need_thumb"], serde_json::json!(true));
        let aeskey = body["aeskey"].as_str().expect("aeskey 是字符串");
        assert_eq!(aeskey.len(), 32, "aeskey 必须是 32 位 hex：{aeskey}");
        assert!(aeskey.chars().all(|c| c.is_ascii_hexdigit()), "{aeskey}");
        let filekey = body["filekey"].as_str().expect("filekey 是字符串");
        assert_eq!(filekey.len(), 32, "{filekey}");
        assert_eq!(reqs[1].method, "POST");
        assert_eq!(reqs[1].path, "/upload?x=1");
        assert_eq!(reqs[1].body.len(), 112, "上传的是密文");
    }

    #[tokio::test]
    async fn upload_rejects_oversize_before_read() {
        let dir = tmp_dir("oversize");
        let path = dir.join("big.bin");
        std::fs::write(&path, vec![0u8; 4096]).expect("写样本文件");
        let mock = Mock::start(|_, _| Reply::status(500));
        let client = IlinkClient::new(mock.base.clone());
        let err = upload(&client, &path, "u1", UPLOAD_TYPE_FILE, 1024)
            .await
            .expect_err("超限必须拒");
        assert!(matches!(err, MediaError::TooLarge(4096, 1024)), "{err:?}");
        assert_eq!(mock.hits(), 0, "超限不得发起任何请求");
    }

    #[tokio::test]
    async fn upload_requires_x_encrypted_param() {
        let dir = tmp_dir("noheader");
        let path = dir.join("a.bin");
        std::fs::write(&path, b"abc").expect("写样本文件");
        let mock = Mock::start(move |req, origin| {
            if req.path.starts_with("/ilink/bot/getuploadurl") {
                Reply::ok(
                    format!(r#"{{"ret":0,"upload_full_url":"{origin}/upload"}}"#).into_bytes(),
                )
            } else {
                Reply::ok(Vec::new())
            }
        });
        let client = IlinkClient::new(mock.base.clone());
        let err = upload(&client, &path, "u1", UPLOAD_TYPE_FILE, 1 << 20)
            .await
            .expect_err("缺响应头必须报错");
        assert!(
            matches!(err, MediaError::Transport(ref m) if m.contains("x-encrypted-param")),
            "{err:?}"
        );
    }

    #[test]
    fn upload_url_uses_upload_full_url_when_present() {
        let full = GetUploadUrlResp {
            upload_full_url: Some("https://cdn.example/up?k=1".into()),
            upload_param: Some("ignored".into()),
            ..GetUploadUrlResp::default()
        };
        assert_eq!(
            upload_url(&full, "fk").unwrap(),
            "https://cdn.example/up?k=1"
        );

        let param = GetUploadUrlResp {
            upload_full_url: None,
            upload_param: Some("a b&c".into()),
            ..GetUploadUrlResp::default()
        };
        assert_eq!(
            upload_url(&param, "f k").unwrap(),
            format!("{CDN_BASE}/upload?encrypted_query_param=a%20b%26c&filekey=f%20k")
        );
        assert!(upload_url(&GetUploadUrlResp::default(), "fk").is_err());
    }

    #[tokio::test]
    async fn upload_does_not_retry_4xx() {
        let dir = tmp_dir("4xx");
        let path = dir.join("a.bin");
        std::fs::write(&path, b"abc").expect("写样本文件");
        let mock = Mock::start(move |req, origin| {
            if req.path.starts_with("/ilink/bot/getuploadurl") {
                Reply::ok(
                    format!(r#"{{"ret":0,"upload_full_url":"{origin}/upload"}}"#).into_bytes(),
                )
            } else {
                Reply::status(404)
            }
        });
        let client = IlinkClient::new(mock.base.clone());
        let err = upload(&client, &path, "u1", UPLOAD_TYPE_FILE, 1 << 20)
            .await
            .expect_err("404 必须失败");
        assert!(
            matches!(err, MediaError::Transport(ref m) if m.contains("404")),
            "{err:?}"
        );
        assert_eq!(mock.hits(), 2, "getuploadurl + 1 次上传，4xx 不重试");
    }
}
