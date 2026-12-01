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
use ilink::{IlinkClient, IlinkError};

type Route = Arc<dyn Fn(&str) -> (u16, String) + Send + Sync>;

struct Mock {
    base: String,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    fn start(route: Route) -> Self {
        Self::start_after(route, Duration::ZERO)
    }

    fn start_after(route: Route, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环端口");
        let base = format!("http://{}", listener.local_addr().expect("本地地址"));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&hits);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut stream) = conn else { break };
                let Some(path) = read_path(&mut stream) else {
                    continue;
                };
                recorded.lock().expect("mock 记录锁").push(path.clone());
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                let (status, body) = route(&path);
                respond(&mut stream, status, &body);
            }
        });
        Self { base, hits }
    }

    fn hits(&self) -> Vec<String> {
        self.hits.lock().expect("mock 记录锁").clone()
    }
}

fn read_path(stream: &mut TcpStream) -> Option<String> {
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
    let path = head.lines().next()?.split_whitespace().nth(1)?.to_string();
    let declared = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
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
    Some(path)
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
    let login = Mock::start(Arc::new(move |path: &str| {
        if path.starts_with("/ilink/bot/get_bot_qrcode") {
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
    let outcome = login_flow(&IlinkClient::new(login.base.clone()), &mut out)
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

#[tokio::test]
async fn mock_serves_json() {
    let mock = Mock::start(json_route(r#"{"ret":0,"msgs":[]}"#));
    let resp = reqwest::Client::new()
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
    let resp = reqwest::Client::new()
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
        let err = IlinkClient::new(mock.base.clone())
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
    let err = IlinkClient::new(mock.base.clone())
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
        let err = IlinkClient::new(mock.base.clone())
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
    let resp = IlinkClient::new(mock.base.clone())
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
    let err = IlinkClient::new(mock.base.clone())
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
    let login = Mock::start(Arc::new(move |path: &str| {
        if path.starts_with("/ilink/bot/get_bot_qrcode") {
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
    let outcome = login_flow(&IlinkClient::new(login.base.clone()), &mut out)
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
    assert_eq!(
        target.hits(),
        vec!["/ilink/bot/get_qrcode_status".to_string()]
    );
    assert!(
        login
            .hits()
            .iter()
            .all(|p| !p.starts_with("/ilink/bot/getupdates"))
    );
    assert_eq!(
        login
            .hits()
            .iter()
            .filter(|p| **p == "/ilink/bot/get_qrcode_status")
            .count(),
        1
    );
    let printed = String::from_utf8(out).expect("输出为 UTF-8");
    assert!(printed.contains("切换轮询主机"), "{printed}");
}
