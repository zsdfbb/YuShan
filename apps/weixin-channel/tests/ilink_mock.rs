//! iLink 真发 HTTP 路径的集成测：手搓 HTTP/1.1 mock server。

#![allow(dead_code)]

#[path = "../src/config.rs"]
mod config;
#[path = "../src/ilink/mod.rs"]
mod ilink;
#[path = "../src/qr.rs"]
mod qr;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ilink::login::{LoginOutcome, login_flow};
use ilink::IlinkError;

type Route = Arc<dyn Fn(&Req) -> (u16, String) + Send + Sync>;

struct Req {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

const MAX_REFRESH: u32 = 3;

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct Mock {
    base: String,
    log: Arc<Mutex<Vec<Req>>>,
}

impl Mock {
    fn start(route: Route) -> Self {
        Self::start_after(route, Duration::ZERO)
    }

    fn start_after(route: Route, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环端口");
        let base = format!("http://{}", listener.local_addr().expect("本地地址"));
        let log = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&log);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut stream) = conn else { break };
                let Some(req) = read_request(&mut stream) else {
                    continue;
                };
                let (status, body) = route(&req);
                recorded.lock().expect("mock 记录锁").push(req);
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                respond(&mut stream, status, &body);
            }
        });
        Self { base, log }
    }

    fn hits(&self) -> Vec<String> {
        self.log
            .lock()
            .expect("mock 记录锁")
            .iter()
            .map(|r| r.path.clone())
            .collect()
    }

    fn requests(&self) -> Vec<Req> {
        self.log.lock().expect("mock 记录锁").clone()
    }
}

impl Clone for Req {
    fn clone(&self) -> Self {
        Self {
            method: self.method.clone(),
            path: self.path.clone(),
            headers: self.headers.clone(),
            body: self.body.clone(),
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<Req> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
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
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    let declared = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut need = declared.saturating_sub(buf.len() - end - 4);
    while need > 0 {
        let want = need.min(chunk.len());
        let n = {
            let dst = &mut chunk[..want];
            stream.read(dst).ok()?
        };
        if n == 0 {
            break;
        }
        need -= n;
    }
    let body = String::from_utf8_lossy(&buf[end + 4..]).to_string();
    Some(Req {
        method,
        path,
        headers,
        body,
    })
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        403 => "Forbidden",
        500 => "Internal Server Error",
        _ => "Unknown",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn json_route(body: &'static str) -> Route {
    Arc::new(move |_| (200, body.to_string()))
}

fn fixed_route(status: u16, body: &'static str) -> Route {
    Arc::new(move |_| (status, body.to_string()))
}

#[tokio::test]
async fn confirmed_path_draws_qr_and_keeps_url() {
    let url = "https://ilinkai.weixin.qq.com/ilink/q/abc123";
    let login = Mock::start(Arc::new(move |req: &Req| {
        if req.path.starts_with("/ilink/bot/get_bot_qrcode") {
            (
                200,
                format!(r#"{{"ret":0,"qrcode":"QR1","qrcode_img_content":"{url}"}}"#),
            )
        } else {
            (
                200,
                r#"{"ret":0,"status":"confirmed","bot_token":"tok","ilink_user_id":"u1"}"#
                    .to_string(),
            )
        }
    }));
    let mut out = Vec::new();
    let outcome = login_flow(
        &ilink::test_client(login.base.clone()),
        &mut out,
        &mut |_: &str| Ok(String::new()),
    )
    .await
    .expect("登录流程不报错");
    assert!(
        matches!(outcome, LoginOutcome::Confirmed { .. }),
        "{outcome:?}"
    );
    let printed = String::from_utf8(out).expect("输出为 UTF-8");
    assert!(
        printed.contains(['▀', '▄', '█']),
        "必须画出二维码：{printed}"
    );
    assert!(printed.contains(url), "URL 必须在：{printed}");
}

/// 取码得 POST 且只带 `local_token_list`；状态轮询得 GET + query，且不带鉴权头。
#[tokio::test]
async fn qrcode_status_is_get_with_query_and_app_headers_only() {
    let login = Mock::start(Arc::new(|req: &Req| {
        if req.path.starts_with("/ilink/bot/get_bot_qrcode") {
            (
                200,
                r#"{"ret":0,"qrcode":"QR/1 &x","qrcode_img_content":"https://qr.example/1"}"#
                    .to_string(),
            )
        } else {
            (
                200,
                r#"{"ret":0,"status":"confirmed","bot_token":"tok","ilink_user_id":"u1"}"#
                    .to_string(),
            )
        }
    }));
    let mut out = Vec::new();
    let _ = login_flow(
        &ilink::test_client(login.base.clone()),
        &mut out,
        &mut |_: &str| Ok(String::new()),
    )
    .await
    .expect("登录流程不报错");

    let reqs = login.requests();
    let fetch = reqs
        .iter()
        .find(|r| r.path.starts_with("/ilink/bot/get_bot_qrcode"))
        .expect("必须请求过取码");
    assert_eq!(fetch.method, "POST");
    assert!(
        fetch
            .path
            .starts_with("/ilink/bot/get_bot_qrcode?bot_type=3"),
        "{}",
        fetch.path
    );
    let body: serde_json::Value = serde_json::from_str(&fetch.body).expect("取码 body 为 JSON");
    assert_eq!(
        body,
        serde_json::json!({ "local_token_list": [] }),
        "取码只带 local_token_list"
    );

    let poll = reqs
        .iter()
        .find(|r| r.path.starts_with("/ilink/bot/get_qrcode_status"))
        .expect("必须请求过状态轮询");
    assert_eq!(poll.method, "GET", "状态轮询必须是 GET");
    assert_eq!(
        poll.path,
        "/ilink/bot/get_qrcode_status?qrcode=QR%2F1%20%26x"
    );
    assert!(poll.body.is_empty(), "GET 不得带 body：{:?}", poll.body);
    assert_eq!(poll.header("ilink-app-id"), Some("bot"));
    assert!(poll.header("ilink-app-clientversion").is_some());
    assert!(
        poll.header("authorizationtype").is_none()
            && poll.header("x-wechat-uin").is_none()
            && poll.header("authorization").is_none(),
        "状态轮询不得带鉴权头：{:?}",
        poll.headers
    );
}

#[tokio::test]
async fn mock_serves_json() {
    let mock = Mock::start(json_route(r#"{"ret":0,"msgs":[]}"#));
    let resp = ilink::no_proxy_client()
        .post(format!("{}/ilink/bot/getupdates", mock.base))
        .body("{}")
        .send()
        .await
        .expect("mock 应答");
    assert_eq!(resp.status().as_u16(), 200);
    let body: serde_json::Value = resp.json().await.expect("JSON 解析");
    assert_eq!(body["ret"], 0);
    assert_eq!(body["msgs"], serde_json::json!([]));
    assert_eq!(mock.hits(), vec!["/ilink/bot/getupdates".to_string()]);
}

#[tokio::test]
async fn mock_can_report_failure() {
    let mock = Mock::start(fixed_route(500, r#"{"ret":-1,"errmsg":"boom"}"#));
    let resp = ilink::no_proxy_client()
        .post(format!("{}/ilink/bot/getupdates", mock.base))
        .body("{}")
        .send()
        .await
        .expect("mock 应答");
    assert!(!resp.status().is_success());
    assert_eq!(resp.status().as_u16(), 500);
}

#[tokio::test]
async fn http_401_and_403_are_unauthorized() {
    for code in [401u16, 403] {
        let mock = Mock::start(fixed_route(code, "{}"));
        let err = ilink::test_client(mock.base.clone())
            .with_token("tok")
            .get_bot_qrcode()
            .await
            .expect_err("非 2xx 必须报错");
        assert!(
            matches!(err, IlinkError::Unauthorized(c) if c == code),
            "{err:?}"
        );
    }
}

#[tokio::test]
async fn http_500_is_business_not_unauthorized() {
    let mock = Mock::start(fixed_route(500, "{}"));
    let err = ilink::test_client(mock.base.clone())
        .get_bot_qrcode()
        .await
        .expect_err("500 必须报错");
    match err {
        IlinkError::Business {
            ret: None,
            errcode: Some(500),
            errmsg,
        } => {
            assert_eq!(errmsg, "HTTP 非 2xx");
        }
        other => panic!("期望 Business(500)，实为 {other:?}"),
    }
}

#[tokio::test]
async fn body_code_minus_14_is_session_expired() {
    for body in [r#"{"ret":-14}"#, r#"{"errcode":-14}"#] {
        let mock = Mock::start(fixed_route(200, body));
        let err = ilink::test_client(mock.base.clone())
            .with_token("tok")
            .get_updates("cursor", 0)
            .await
            .expect_err("-14 必须报登录失效");
        assert!(matches!(err, IlinkError::SessionExpired), "{err:?}");
    }
}

#[tokio::test]
async fn long_poll_timeout_becomes_empty_batch() {
    let mock = Mock::start_after(
        json_route(r#"{"ret":0,"msgs":[{"message_id":1}]}"#),
        Duration::from_secs(8),
    );
    let started = Instant::now();
    let resp = ilink::test_client(mock.base.clone())
        .with_token("tok")
        .get_updates("cursor", 0)
        .await
        .expect("客户端超时必须转空响应");
    assert!(resp.msgs.is_empty());
    assert!(resp.get_updates_buf.is_none());
    assert!(
        started.elapsed() >= Duration::from_millis(4_000),
        "耗时 {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn http_error_is_not_swallowed_as_empty_batch() {
    let mock = Mock::start(fixed_route(500, "{}"));
    let err = ilink::test_client(mock.base.clone())
        .with_token("tok")
        .get_updates("cursor", 0)
        .await
        .expect_err("非超时的 HTTP 失败不得转空批次");
    assert!(matches!(err, IlinkError::Business { .. }), "{err:?}");
}

#[tokio::test]
async fn scaned_but_redirect_switches_polling_host() {
    let target = Mock::start(json_route(
        r#"{"ret":0,"status":"confirmed","bot_token":"tok","ilink_user_id":"u1"}"#,
    ));
    let target_base = target.base.clone();
    let login = Mock::start(Arc::new(move |req: &Req| {
        if req.path.starts_with("/ilink/bot/get_bot_qrcode") {
            (
                200,
                r#"{"ret":0,"qrcode":"QR1","qrcode_img_content":"https://qr.example/1"}"#
                    .to_string(),
            )
        } else {
            (
                200,
                format!(
                    r#"{{"ret":0,"status":"scaned_but_redirect","redirect_host":"{target_base}"}}"#
                ),
            )
        }
    }));
    let mut out = Vec::new();
    let outcome = login_flow(
        &ilink::test_client(login.base.clone()),
        &mut out,
        &mut |_: &str| Ok(String::new()),
    )
    .await
    .expect("登录流程不报错");
    assert_eq!(
        outcome,
        LoginOutcome::Confirmed {
            bot_token: "tok".into(),
            ilink_user_id: "u1".into(),
            base_url: target.base.clone()
        }
    );
    assert!(
        target
            .hits()
            .iter()
            .all(|p| p.starts_with("/ilink/bot/get_qrcode_status?qrcode=")),
        "重定向后得带 query：{:?}",
        target.hits()
    );
    assert!(
        login
            .hits()
            .iter()
            .all(|p| !p.starts_with("/ilink/bot/getupdates"))
    );
    let printed = String::from_utf8(out).expect("输出为 UTF-8");
    assert!(printed.contains("切换轮询主机"), "{printed}");
}

/// 返回 `need_verifycode` 时读数字，下一次轮询把它带上；`scaned` 后丢掉。
#[tokio::test]
async fn need_verifycode_reads_pin_and_resends_it() {
    let login = Mock::start(Arc::new(|req: &Req| {
        if req.path.starts_with("/ilink/bot/get_bot_qrcode") {
            return (
                200,
                r#"{"ret":0,"qrcode":"QR1","qrcode_img_content":"https://qr.example/1"}"#
                    .to_string(),
            );
        }
        if req.path.contains("verify_code=123456") {
            return (
                200,
                r#"{"ret":0,"status":"confirmed","bot_token":"tok","ilink_user_id":"u1"}"#
                    .to_string(),
            );
        }
        (200, r#"{"ret":0,"status":"need_verifycode"}"#.to_string())
    }));
    let asked = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counted = Arc::clone(&asked);
    let mut prompt = move |_: &str| {
        counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok("123456".to_string())
    };
    let mut out = Vec::new();
    let outcome = login_flow(&ilink::test_client(login.base.clone()), &mut out, &mut prompt)
        .await
        .expect("登录流程不报错");
    assert!(
        matches!(outcome, LoginOutcome::Confirmed { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        asked.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "每次 need_verifycode 问一次，且只问一次"
    );
    assert!(
        login
            .hits()
            .iter()
            .any(|p| p.contains("verify_code=123456")),
        "数字得随下一次轮询发出：{:?}",
        login.hits()
    );
    let first = login
        .hits()
        .iter()
        .find(|p| p.starts_with("/ilink/bot/get_qrcode_status"))
        .expect("首次轮询")
        .clone();
    assert!(
        !first.contains("verify_code"),
        "返回 need_verifycode 的那一次不带数字：{first}"
    );
}

#[tokio::test]
async fn verify_code_blocked_refreshes_qrcode_then_gives_up() {
    let login = Mock::start(Arc::new(|req: &Req| {
        if req.path.starts_with("/ilink/bot/get_bot_qrcode") {
            return (
                200,
                r#"{"ret":0,"qrcode":"QR1","qrcode_img_content":"https://qr.example/1"}"#
                    .to_string(),
            );
        }
        (
            200,
            r#"{"ret":0,"status":"verify_code_blocked"}"#.to_string(),
        )
    }));
    let mut out = Vec::new();
    let outcome = login_flow(
        &ilink::test_client(login.base.clone()),
        &mut out,
        &mut |_: &str| Ok(String::new()),
    )
    .await
    .expect("登录流程不报错");
    assert_eq!(outcome, LoginOutcome::Expired, "{outcome:?}");
    assert_eq!(
        login
            .hits()
            .iter()
            .filter(|p| p.starts_with("/ilink/bot/get_bot_qrcode"))
            .count(),
        MAX_REFRESH as usize + 1,
        "每次 blocked 换一张码，上限后停"
    );
}

#[tokio::test]
async fn binded_redirect_is_blocked_not_logged_in() {
    let login = Mock::start(Arc::new(|req: &Req| {
        if req.path.starts_with("/ilink/bot/get_bot_qrcode") {
            return (
                200,
                r#"{"ret":0,"qrcode":"QR1","qrcode_img_content":"https://qr.example/1"}"#
                    .to_string(),
            );
        }
        (200, r#"{"ret":0,"status":"binded_redirect"}"#.to_string())
    }));
    let mut out = Vec::new();
    let outcome = login_flow(
        &ilink::test_client(login.base.clone()),
        &mut out,
        &mut |_: &str| Ok(String::new()),
    )
    .await
    .expect("登录流程不报错");
    match outcome {
        LoginOutcome::Blocked(reason) => assert!(reason.contains("已绑定"), "{reason}"),
        other => panic!("期望 Blocked，实为 {other:?}"),
    }
}
