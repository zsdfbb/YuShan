//! `-p` / `--json` 一次性模式的上下文窗口解析：目录自报的窗口必须在唯一回合里生效（TUI 的后台拉目录来不及送达），拉取失败则静默降级到兜底值。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

// 本地 mock HTTP 服务

/// mock 端点的行为。
#[derive(Clone, Copy)]
enum CatalogBehavior {
    /// `/v1/models` 返回一个自报 1M 窗口的模型。
    ReportsOneMeg,
    /// `/v1/models` 返回 500（拉不到目录）。
    Unreachable,
}

/// 回环地址上的极简 HTTP/1.1 mock（与 `stream_usage_fallback.rs` 同款，不引测试依赖）。
struct MockServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(behavior: CatalogBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();

        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve_once(stream, behavior);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }

    fn api_base(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 处理一个连接：目录请求按 `behavior` 回，chat 请求回一段最小 SSE。
fn serve_once(mut stream: TcpStream, behavior: CatalogBehavior) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let request_path = headers
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("");

    // 必须按 `Content-Length` 读完请求体：留在 socket 里就回响应 + 关连接 ⇒ 客户端拿 RST ⇒ reqwest 报 `error decoding response body`，并被当可重试白等 6 次退避。
    let content_length = headers
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    if request_path.ends_with("/models") {
        return match behavior {
            CatalogBehavior::ReportsOneMeg => {
                let payload = br#"{"data":[{"id":"test-model","context_window":1048576}]}"#;
                write_response(&mut stream, "200 OK", "application/json", payload)
            }
            CatalogBehavior::Unreachable => write_response(
                &mut stream,
                "500 Internal Server Error",
                "text/plain",
                b"boom",
            ),
        };
    }

    // 终止 chunk 必给 `finish_reason`：缺了它就整轮无输出（`StopReason::NoOutput`）。
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    write_response(&mut stream, "200 OK", "text/event-stream", sse.as_bytes())
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

// 子进程辅助

/// 隔离的 `HOME`（临时目录名含进程内序号 + `process::id()` —— 并行测试不得撞名）。
fn isolate_home(tag: &str) -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!(
        "yushan_ctx_window_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    home
}

/// 跑一次 `--json`，返回输出与 debug 日志目录。
fn run_json(api_base: &str, home: &Path) -> (Output, std::path::PathBuf) {
    let log_dir = home.join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ys-coding-agent"))
        .args(["--json", "hi"])
        .env_remove("YUSHAN_LOG_DIR")
        .env("YUSHAN_DEBUG", "1")
        .env("YUSHAN_LOG_DIR", &log_dir)
        .env("YUSHAN_API_BASE", api_base)
        .env("YUSHAN_API_KEY", "test-key")
        .env("YUSHAN_MODEL", "test-model")
        .env("HOME", home)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .output()
        .expect("跑 --json 子进程");
    (out, log_dir)
}

/// 跑一次 `--json`，但**不经 env 直连**：`auth.json` 里存 `strata` 凭证，以此走 provider 解析路径
/// （env 直连的 `provider` 恒为 `None`，测不到 provider 级兜底窗口）。
fn run_json_as_strata(api_base: &str, home: &Path) -> (Output, std::path::PathBuf) {
    let log_dir = home.join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    let yushan_dir = home.join(".yushan");
    std::fs::create_dir_all(&yushan_dir).unwrap();
    // base 换成 mock 端点的地址：provider 名才是 `strata`，端点仍是本地 mock。
    let auth = serde_json::json!({
        "strata": {
            "api_base": api_base,
            "api_key": "test-key",
            "model": "test-model"
        }
    });
    std::fs::write(
        yushan_dir.join("auth.json"),
        serde_json::to_string_pretty(&auth).unwrap(),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_ys-coding-agent"))
        .args(["--json", "hi"])
        .env_remove("YUSHAN_LOG_DIR")
        .env("YUSHAN_DEBUG", "1")
        .env("YUSHAN_LOG_DIR", &log_dir)
        .env_remove("YUSHAN_API_BASE")
        .env_remove("YUSHAN_API_KEY")
        .env_remove("YUSHAN_MODEL")
        .env("HOME", home)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .output()
        .expect("跑 --json 子进程");
    (out, log_dir)
}

/// 从 debug 日志里读出 `run_start` 事件记录的 `context_window`。
fn logged_context_window(log_dir: &Path) -> Option<usize> {
    let mut files: Vec<_> = std::fs::read_dir(log_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("debug-") && n.ends_with(".jsonl"))
        })
        .collect();
    files.sort();
    let path = files.last()?.clone();
    for line in std::fs::read_to_string(&path).ok()?.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("ev").and_then(|e| e.as_str()) == Some("run_start") {
            return v
                .get("limits")
                .and_then(|l| l.get("context_window"))
                .and_then(|w| w.as_u64())
                .map(|w| w as usize);
        }
    }
    None
}

// 用例

/// 目录自报的 1M 窗口必须在一次性模式生效；目录值 `1_048_576` 与兜底值 `1_000_000` 刻意不同，免得断言恒真。
#[test]
fn one_shot_mode_uses_catalog_context_window() {
    let server = MockServer::start(CatalogBehavior::ReportsOneMeg);
    let home = isolate_home("catalog");

    let (out, log_dir) = run_json(&server.api_base(), &home);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "一次性模式应成功\nexit={:?}\nstdout:\n{stdout}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let window =
        logged_context_window(&log_dir).expect("debug 日志里应有 run_start 事件（YUSHAN_DEBUG=1）");
    assert_eq!(
        window, 1_048_576,
        "一次性模式必须采用目录自报的窗口（1048576），而非兜底值（1000000）"
    );
}

/// 目录拉不到 ⇒ 静默降级，一次性模式照常成功（拉目录只为了把窗口估准，不该拦住正常运行）。
#[test]
fn unreachable_catalog_degrades_to_default_window() {
    let server = MockServer::start(CatalogBehavior::Unreachable);
    let home = isolate_home("unreachable");

    let (out, log_dir) = run_json(&server.api_base(), &home);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "目录拉不到不该让一次性模式失败\nexit={:?}\nstdout:\n{stdout}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("RunFinished"),
        "回合应正常结束\nstdout:\n{stdout}"
    );

    let window =
        logged_context_window(&log_dir).expect("debug 日志里应有 run_start 事件（YUSHAN_DEBUG=1）");
    assert_eq!(
        window, 1_000_000,
        "拉不到目录时落到兜底窗口（RunLimits::default() = 1000000）"
    );
}

/// provider 级兜底：`strata` + 目录拉不到 ⇒ 用 128K，而不是全局默认 1M。
/// 二者刻意不同（131072 vs 1000000），否则断言恒真。
#[test]
fn strata_provider_falls_back_to_128k_when_catalog_is_unreachable() {
    let server = MockServer::start(CatalogBehavior::Unreachable);
    let home = isolate_home("strata_fallback");

    let (out, log_dir) = run_json_as_strata(&server.api_base(), &home);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "目录拉不到不该让一次性模式失败\nexit={:?}\nstdout:\n{stdout}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let window =
        logged_context_window(&log_dir).expect("debug 日志里应有 run_start 事件（YUSHAN_DEBUG=1）");
    assert_eq!(
        window, 131_072,
        "strata 的 provider 级兜底是 128K —— 按 1M 算会让压缩永不触发"
    );
}

/// 目录真能报窗口时，它**压过** provider 兜底（`1_048_576` ≠ `131_072`，不恒真）。
#[test]
fn strata_catalog_window_beats_provider_fallback() {
    let server = MockServer::start(CatalogBehavior::ReportsOneMeg);
    let home = isolate_home("strata_catalog");

    let (out, log_dir) = run_json_as_strata(&server.api_base(), &home);
    assert!(
        out.status.success(),
        "exit={:?}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let window =
        logged_context_window(&log_dir).expect("debug 日志里应有 run_start 事件（YUSHAN_DEBUG=1）");
    assert_eq!(window, 1_048_576, "目录是 ② 级，应压过 provider 级兜底");
}

/// 用户级 `config.json` 覆盖 **压过** provider 兜底：用户写了 32768，`strata` 的 128K 不得盖掉它。
#[test]
fn user_override_beats_strata_provider_fallback() {
    let server = MockServer::start(CatalogBehavior::Unreachable);
    let home = isolate_home("strata_user_override");
    let yushan_dir = home.join(".yushan");
    std::fs::create_dir_all(&yushan_dir).unwrap();
    std::fs::write(
        yushan_dir.join("config.json"),
        r#"{"context_window": {"test-model": 32768}}"#,
    )
    .unwrap();

    let (out, log_dir) = run_json_as_strata(&server.api_base(), &home);
    assert!(
        out.status.success(),
        "exit={:?}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let window =
        logged_context_window(&log_dir).expect("debug 日志里应有 run_start 事件（YUSHAN_DEBUG=1）");
    assert_eq!(window, 32_768, "用户覆盖是 ① 级，压过一切兜底");
}
