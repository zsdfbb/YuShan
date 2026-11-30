//! `-p` / `--json` 一次性模式的 wall-clock 预算兜底的子进程级验收：单测钉不住「进程真的以非零码退出」「说明行真的落在 stderr 而非 stdout」，两者都是对外契约。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// 子进程退出上限。正常路径 2s 级返回；超时 = 挂起 = kill + panic。
const CHILD_TIMEOUT: Duration = Duration::from_secs(30);

/// 测试用 wall-clock 预算（写进子进程的 `config.json`）。下限 = 1s。
const BUDGET_SECS: u64 = 1;

/// 正常完成路径（用例 3、4）用的充裕预算，须 ≫ 回合耗时（~20ms）以证明预算没有到点。
const NORMAL_BUDGET_SECS: u64 = 30;

/// 慢响应 mock 在写 SSE 之前的停留时长，须显著大于 [`BUDGET_SECS`] 才算得出「预算先到点」。
const SLOW_RESPONSE_DELAY: Duration = Duration::from_millis(2000);

// 临时目录 / 子进程隔离

/// 进程内唯一临时目录：原子序号 + `process::id()`（`SystemTime::as_nanos()` 在 macOS 只到微秒级，并行会撞名）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_budget_exit_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 每个用例一套隔离根：临时 workspace / HOME / PATH / 会话目录。
struct Roots {
    workspace: PathBuf,
    home: PathBuf,
    path_dir: PathBuf,
    sessions_dir: PathBuf,
}

impl Roots {
    fn new(tag: &str) -> Self {
        Self {
            workspace: unique_dir(&format!("{tag}_ws")),
            home: unique_dir(&format!("{tag}_home")),
            path_dir: unique_dir(&format!("{tag}_path")),
            sessions_dir: unique_dir(&format!("{tag}_sessions")),
        }
    }

    /// 落预算配置：`$HOME/.yushan/config.json` 写 `max_turn_duration_secs`。
    fn write_budget_config(&self, secs: u64) {
        let dir = self.home.join(".yushan");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            format!(r#"{{"max_turn_duration_secs": {secs}}}"#),
        )
        .unwrap();
    }

    fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.workspace);
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.path_dir);
        let _ = std::fs::remove_dir_all(&self.sessions_dir);
    }
}

/// 给子进程套一层隔离（全部 per-child，不碰父进程 env），并指向 mock 的 api_base。
fn isolate(cmd: &mut Command, roots: &Roots, api_base: &str) {
    cmd.current_dir(&roots.workspace)
        .env("HOME", &roots.home)
        .env("PATH", &roots.path_dir)
        .env_remove("USERPROFILE")
        .env_remove("YUSHAN_LOG_DIR")
        .env("YUSHAN_DEBUG", "0")
        .env("YUSHAN_SESSIONS_DIR", &roots.sessions_dir)
        // 模型侧凭证：指向回环 mock。
        .env("YUSHAN_API_BASE", api_base)
        .env("YUSHAN_API_KEY", "test-key")
        .env("YUSHAN_MODEL", "test-model")
        // `Config::from_env` 的生态通用回退名（避免开发机 shell 里的凭证短路）。
        .env_remove("OPENAI_API_BASE")
        .env_remove("OPENAI_API_KEY")
        .env_remove("YUSHAN_CHANNEL_CAPACITY")
        // web 侧（净化 toolset 的提示词，避免无关噪音）。
        .env_remove("YUSHAN_SEARCH_SEARXNG_URL")
        .env_remove("YUSHAN_SEARCH_TAVILY_KEY")
        .env_remove("TAVILY_API_KEY")
        .env_remove("YUSHAN_SEARCH_DEEPSEEK_KEY")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("YUSHAN_SEARCH_BOCHA_KEY")
        .env_remove("YUSHAN_SEARCH_FIRECRAWL_KEY")
        .env_remove("YUSHAN_FETCHED_DIR")
        // 回环 mock：绕过可能存在的代理。
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy");
}

/// 跑一次被测二进制，自带超时并在超时后 `kill` 子进程；stdout / stderr 由读线程排空以防管道写满假死。
fn run_guarded(mut cmd: Command, argv: &[&str]) -> Output {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn ys-coding-agent");

    let mut out_pipe = child.stdout.take().expect("piped stdout");
    let mut err_pipe = child.stderr.take().expect("piped stderr");
    let out_thread = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out_pipe.read_to_end(&mut v);
        v
    });
    let err_thread = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err_pipe.read_to_end(&mut v);
        v
    });

    let deadline = Instant::now() + CHILD_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "ys-coding-agent {argv:?} 在 {CHILD_TIMEOUT:?} 内未退出 = 挂起\
                 （已 kill，必须表现为失败，而非测试挂死）"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    Output {
        status,
        stdout: out_thread.join().unwrap(),
        stderr: err_thread.join().unwrap(),
    }
}

/// 已套好隔离的 Command，跑 `argv`。
fn run_child(argv: &[&str], roots: &Roots, api_base: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ys-coding-agent"));
    isolate(&mut cmd, roots, api_base);
    cmd.args(argv);
    run_guarded(cmd, argv)
}

fn streams(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

// 回环 mock HTTP 服务

/// mock 的响应脚本。
#[derive(Clone, Copy)]
enum Script {
    /// 停留 [`SLOW_RESPONSE_DELAY`] 后回一个 `noop` tool call ⇒ 回合跨过轮边界，`Abort` 才会被 Step 3 探针命中。
    SlowToolCall,
    /// 立即回一段纯文本 —— 回合在预算内以 `Completed` 收场（回归护栏的对照）。
    FastText,
}

/// 回环地址上的极简 HTTP/1.1 mock：每个连接处理一个请求后关闭（`Connection: close`）。
struct MockServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(script: Script) -> Self {
        let listener =
            TcpListener::bind("127.0.0.1:0").expect("bind 回环 mock（沙箱可能禁止 bind）");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();

        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve_once(stream, script);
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

    /// api_base（code 会在其后追加 `/chat/completions`）。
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

/// 处理一个连接：读请求行 / 头 / body，按 [`Script`] 回一段 SSE。
fn serve_once(mut stream: TcpStream, script: Script) -> std::io::Result<()> {
    // macOS/BSD 上 accept 的连接会继承监听 socket 的 O_NONBLOCK ⇒ `set_read_timeout` 被忽略，须显式复位。
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;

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

    let sse = match script {
        Script::SlowToolCall => {
            // 停留 > 预算：让预算计时器先到点（`Abort` 置位）。
            std::thread::sleep(SLOW_RESPONSE_DELAY);
            let mut s = String::new();
            s.push_str(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\
                 \"id\":\"call_1\",\"function\":{\"name\":\"noop\",\"arguments\":\"{}\"}}]}}]}\n\n",
            );
            s.push_str(
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            );
            s.push_str("data: [DONE]\n\n");
            s
        }
        Script::FastText => {
            let mut s = String::new();
            s.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n");
            s.push_str(
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            );
            s.push_str("data: [DONE]\n\n");
            s
        }
    };

    let body = sse.as_bytes();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

// 断言辅助

/// stdout 的每一条非空行都必须是合法 JSON（钉住「说明行没污染 stdout」）。
fn parse_all_json_lines(stdout: &str) -> Vec<serde_json::Value> {
    let mut values = Vec::new();
    for (i, line) in stdout.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("stdout 第 {} 行不是合法 JSON：{e}\n行内容：{line}", i + 1));
        values.push(v);
    }
    values
}

/// 取 `--json` 输出中某事件的 payload。
fn event_payload(values: &[serde_json::Value], name: &str) -> Option<serde_json::Value> {
    values
        .iter()
        .find_map(|v| v.get("event")?.get(name).cloned())
}

// 用例

/// 1. `-p` + 极短预算 ⇒ 非零退出且 stderr 含说明行：`-p` 没有 `Outbound` 信道，说明行只能走 stderr。
#[test]
fn print_budget_exhaustion_exits_nonzero_with_stderr_note() {
    let server = MockServer::start(Script::SlowToolCall);
    let roots = Roots::new("print_budget");
    roots.write_budget_config(BUDGET_SECS);

    let out = run_child(&["-p", "hi"], &roots, &server.api_base());
    let (_stdout, stderr) = streams(&out);

    assert!(
        !out.status.success(),
        "预算到点必须以非零码退出\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("budget exhausted"),
        "预算说明行必须在 stderr\nstderr:\n{stderr}"
    );

    roots.cleanup();
}

/// 2. `--json` + 极短预算 ⇒ 非零退出，且 stdout 每一条非空行都是合法 JSON（说明行误走 stdout 即被解析拦住），终局为 `RunFinished { stop_reason: Cancelled }`。
#[test]
fn json_budget_exhaustion_keeps_stdout_json_clean_and_exits_nonzero() {
    let server = MockServer::start(Script::SlowToolCall);
    let roots = Roots::new("json_budget");
    roots.write_budget_config(BUDGET_SECS);

    let out = run_child(&["--json", "hi"], &roots, &server.api_base());
    let (stdout, stderr) = streams(&out);

    assert!(
        !out.status.success(),
        "预算到点必须以非零码退出\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    // 先于 stderr 断言，好让它成为「说明行误走 stdout」的首个命中点。
    let values = parse_all_json_lines(&stdout);
    assert!(
        !values.is_empty(),
        "应至少收到一个 Envelope\nstdout:\n{stdout}"
    );

    assert!(
        stderr.contains("budget exhausted"),
        "预算说明行必须在 stderr\nstderr:\n{stderr}"
    );

    let finished = event_payload(&values, "RunFinished")
        .unwrap_or_else(|| panic!("应收到 RunFinished\nstdout:\n{stdout}"));
    assert_eq!(
        finished["stop_reason"], "Cancelled",
        "预算到点应以 Cancelled 收场（非零退出正由它推出）\nstdout:\n{stdout}"
    );

    roots.cleanup();
}

/// 3. 正常完成路径（`-p`）退出码 0、stdout 含模型文本：`NORMAL_BUDGET_SECS` 下计时器不可能到点，故须同时断言 stderr 无预算说明行。
#[test]
fn print_normal_completion_exit_code_is_zero() {
    let server = MockServer::start(Script::FastText);
    let roots = Roots::new("print_normal");
    roots.write_budget_config(NORMAL_BUDGET_SECS);

    let out = run_child(&["-p", "hi"], &roots, &server.api_base());
    let (stdout, stderr) = streams(&out);

    assert!(
        out.status.success(),
        "正常完成应退出码 0\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("hi"),
        "`-p` 的 stdout 应含模型文本增量\nstdout:\n{stdout}"
    );
    assert!(
        !stderr.contains("budget exhausted"),
        "正常路径不得出现预算说明行\nstderr:\n{stderr}"
    );

    roots.cleanup();
}

/// 4. 正常完成路径（`--json`）：退出码 0，stdout 是合法 JSON 流且终局为 `Completed`。
#[test]
fn json_normal_completion_exit_code_is_zero() {
    let server = MockServer::start(Script::FastText);
    let roots = Roots::new("json_normal");
    roots.write_budget_config(NORMAL_BUDGET_SECS);

    let out = run_child(&["--json", "hi"], &roots, &server.api_base());
    let (stdout, stderr) = streams(&out);

    assert!(
        out.status.success(),
        "正常完成应退出码 0\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let values = parse_all_json_lines(&stdout);
    let finished = event_payload(&values, "RunFinished")
        .unwrap_or_else(|| panic!("应收到 RunFinished\nstdout:\n{stdout}"));
    assert_eq!(
        finished["stop_reason"], "Completed",
        "正常路径应以 Completed 收场\nstdout:\n{stdout}"
    );

    roots.cleanup();
}
