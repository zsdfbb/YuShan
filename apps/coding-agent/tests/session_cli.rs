//! `main()` 会话装配的子进程端到端：picker 输出去向（只走 stderr）、空列表回落默认新会话、模型恢复优先级（env > resume meta > state.json > 首个有凭证）、成功回合落盘与收尾。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 子进程退出上限。正常路径秒级返回；超时 = 挂起 = panic。
const CHILD_TIMEOUT: Duration = Duration::from_secs(30);

/// 进程内唯一临时目录：原子序号 + `process::id()`（`SystemTime::as_nanos()` 在 macOS 只到微秒级，并行会撞名互删）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_session_cli_{tag}_{}_{seq}",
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
    /// `YUSHAN_SESSIONS_DIR` 的落点（测试自行决定放文件还是留空）。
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

    fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.workspace);
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.path_dir);
        let _ = std::fs::remove_dir_all(&self.sessions_dir);
    }
}

/// 所有用例共用的隔离（全部 per-child，不碰父进程 env）：模型侧凭证必须清干净，否则组 1/2 走不到早退、组 3 的恢复优先级被 shell 凭证短路。
fn isolate(cmd: &mut Command, roots: &Roots) {
    cmd.current_dir(&roots.workspace)
        .env_remove("YUSHAN_LOG_DIR")
        .env("YUSHAN_DEBUG", "0")
        .env("HOME", &roots.home)
        .env("PATH", &roots.path_dir)
        .env_remove("USERPROFILE")
        .env("YUSHAN_SESSIONS_DIR", &roots.sessions_dir)
        // 模型侧
        .env_remove("YUSHAN_API_BASE")
        .env_remove("YUSHAN_API_KEY")
        .env_remove("YUSHAN_MODEL")
        // `Config::from_env` 的生态通用回退名
        .env_remove("OPENAI_API_BASE")
        .env_remove("OPENAI_API_KEY")
        .env_remove("YUSHAN_CHANNEL_CAPACITY")
        // web 侧
        .env_remove("YUSHAN_SEARCH_SEARXNG_URL")
        .env_remove("YUSHAN_SEARCH_TAVILY_KEY")
        .env_remove("TAVILY_API_KEY")
        .env_remove("YUSHAN_SEARCH_DEEPSEEK_KEY")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("YUSHAN_SEARCH_BOCHA_KEY")
        .env_remove("YUSHAN_SEARCH_FIRECRAWL_KEY")
        .env_remove("YUSHAN_FETCHED_DIR")
        // 回环 mock：绕过可能存在的代理
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy");
}

/// 已套好隔离的 Command（供需要额外 env 的组 3 追加）。
fn isolated_command(roots: &Roots) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ys-coding-agent"));
    isolate(&mut cmd, roots);
    cmd
}

/// 跑一次被测二进制（**套 timeout**）。挂起 → panic（带已捕获输出），而非测试挂死。
fn run_guarded(argv: &[&str], roots: &Roots) -> Output {
    let mut cmd = isolated_command(roots);
    cmd.args(argv);
    run_guarded_cmd(cmd, argv)
}

/// 同上，但允许 per-child 追加 env（组 3 用；**不碰父进程 env**）。
fn run_guarded_with_env(argv: &[&str], roots: &Roots, envs: &[(&str, &str)]) -> Output {
    let mut cmd = isolated_command(roots);
    cmd.args(argv);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    run_guarded_cmd(cmd, argv)
}

fn run_guarded_cmd(mut cmd: Command, argv: &[&str]) -> Output {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });

    match rx.recv_timeout(CHILD_TIMEOUT) {
        Ok(out) => out.expect("spawn ys-coding-agent"),
        Err(_) => panic!(
            "ys-coding-agent {argv:?} 在 {CHILD_TIMEOUT:?} 内未退出 = 挂起\
             （必须表现为失败，而非测试挂死）"
        ),
    }
}

/// stderr / stdout 的 lossy 解码（子进程输出可能含非 UTF-8，绝不 panic）。
fn streams(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// 落一个会话文件：首行 meta（形状见 `crates/ys-session/src/meta.rs`），随后一行裸 `Message`。
fn write_session_file(
    dir: &Path,
    id: &str,
    title: &str,
    provider: &str,
    model: Option<&str>,
) -> PathBuf {
    let meta = serde_json::json!({
        "type": "meta",
        "v": 1,
        "title": title,
        "provider": provider,
        "model": model,
        "thinking_visible": false,
        "input_tokens": 0,
        "output_tokens": 0,
        "turns": 0,
        "created_at": 0,
    });
    let message = serde_json::json!({
        "role": "user",
        "content": [{ "type": "text", "text": "hi" }],
    });
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{id}.jsonl"));
    std::fs::write(&path, format!("{meta}\n{message}\n")).unwrap();
    path
}

/// 落 `$HOME/.yushan/auth.json` 的**单条** entry（形状见 `provider.rs::AuthEntry`）。
fn write_auth_entry(roots: &Roots, provider: &str, api_base: &str, api_key: &str, model: &str) {
    let mut map = serde_json::Map::new();
    map.insert(
        provider.to_string(),
        serde_json::json!({
            "api_base": api_base,
            "api_key": api_key,
            "model": model,
        }),
    );
    let path = roots.home.join(".yushan").join("auth.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_string_pretty(&map).unwrap()).unwrap();
}

/// 落 `$HOME/.yushan/state.json`（形状见 `state.rs::AppState`）。
fn write_state_json(roots: &Roots, provider: &str, model: &str) {
    let path = roots.home.join(".yushan").join("state.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let state = serde_json::json!({
        "last_active_provider": provider,
        "last_active_model": model,
    });
    std::fs::write(path, serde_json::to_string_pretty(&state).unwrap()).unwrap();
}

// 组 3：回环 mock listener（只记录请求，回最简 400）

/// 回环地址上的极简 HTTP/1.1 listener：记录请求原始字节，回 `400` 并不实现 SSE —— 组 3 只关心请求是否发出。
struct MockListener {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockListener {
    fn start() -> Self {
        let listener =
            TcpListener::bind("127.0.0.1:0").expect("bind 回环 mock listener（沙箱可能禁止 bind）");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let requests_thread = requests.clone();
        let stop_thread = stop.clone();

        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve_once(stream, &requests_thread);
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
            requests,
            stop,
            handle: Some(handle),
        }
    }

    /// api_base（code 会在其后追加 `/chat/completions`）。
    fn api_base(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    /// 已捕获请求的原始字节（请求行 + 头 + body）。
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn headers_content_length(header_bytes: &[u8]) -> usize {
    let text = String::from_utf8_lossy(header_bytes);
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            return value.trim().parse::<usize>().unwrap_or(0);
        }
    }
    0
}

/// 处理一个连接：读请求行 / 头 / body，记录原始字节，回 400 后关闭。
fn serve_once(mut stream: TcpStream, requests: &Arc<Mutex<Vec<String>>>) -> std::io::Result<()> {
    // macOS/BSD 上 accept 的连接会继承监听 socket 的 O_NONBLOCK；显式复位为阻塞模式才能让 `set_read_timeout` 生效。
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;

    let mut raw = Vec::new();
    let mut tmp = [0u8; 2048];
    let mut header_end = None;
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find(&raw, b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    break;
                }
            }
            // 读超时 / 中断：记录已收到的部分即可。
            Err(_) => break,
        }
    }

    if let Some(end) = header_end {
        let content_length = headers_content_length(&raw[..end]);
        while raw.len() < end + content_length {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
    }

    requests
        .lock()
        .unwrap()
        .push(String::from_utf8_lossy(&raw).into_owned());

    let head = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.flush();
    Ok(())
}

/// 捕获到的请求里是否有 body 的顶层 `model` 等于 `model`：解析 JSON 而不硬编码序列化形状（会漏掉带空格的写法）。
fn model_sent(requests: &[String], model: &str) -> bool {
    requests.iter().any(|request| {
        let Some((_, body)) = request.split_once("\r\n\r\n") else {
            return false;
        };
        serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|value| value.get("model")?.as_str().map(str::to_string))
            .as_deref()
            == Some(model)
    })
}

/// 捕获到的请求里是否有请求行路径含 `/chat/completions`（证明模型请求真的发出、而非静默失败）。
fn hits_chat_completions(requests: &[String]) -> bool {
    requests
        .iter()
        .any(|request| request.contains("/chat/completions"))
}

// 组 4 —— `-p` / `--json` **成功**回合的收尾契约（设计 §9 / §6·T1·C7）

/// 一段最简成功 SSE：一个文本增量 `hi`、`finish_reason: "stop"`、`[DONE]`（帧形状照搬 `truncation_guard.rs`）。
fn success_sse() -> String {
    let mut sse = String::new();
    sse.push_str(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
    );
    sse.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
    sse.push_str("data: [DONE]\n\n");
    sse
}

/// 回环地址上的极简成功 mock（200 + SSE）：组 3 的回 400 跑不到 `persist_single_turn`，这里才能跑通成功回合。
struct SseMockServer {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SseMockServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .expect("bind 回环 SSE mock listener（沙箱可能禁止 bind）");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let requests_thread = requests.clone();
        let stop_thread = stop.clone();
        let sse = success_sse();

        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve_sse_once(stream, &requests_thread, &sse);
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
            requests,
            stop,
            handle: Some(handle),
        }
    }

    /// api_base（code 会在其后追加 `/chat/completions`）。
    fn api_base(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for SseMockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 处理一个连接：读请求行 / 头 / body，记录原始字节，回 200 + SSE 后关闭。
fn serve_sse_once(
    mut stream: TcpStream,
    requests: &Arc<Mutex<Vec<String>>>,
    sse: &str,
) -> std::io::Result<()> {
    // macOS/BSD 上 `accept()` 的连接会继承监听 socket 的 O_NONBLOCK，显式复位。
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let mut raw = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find(&raw, b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let content_length = headers_content_length(&raw[..header_end]);
    while raw.len() < header_end + content_length {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&tmp[..n]);
    }

    requests
        .lock()
        .unwrap()
        .push(String::from_utf8_lossy(&raw).into_owned());

    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        sse.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(sse.as_bytes())?;
    stream.flush()
}

/// 在临时 workspace 的 `.yushan/skills/<name>/SKILL.md` 放一份 skill 使 `expand_task` 命中（项目级根是 `roots[0]`）。
fn write_skill(roots: &Roots, name: &str) {
    let dir = roots.workspace.join(".yushan").join("skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: 测试用\n---\n正文第一行\n"),
    )
    .unwrap();
}

/// `YUSHAN_SESSIONS_DIR` 下**唯一**的 `.jsonl` 文件（成功回合应恰生成一个）。
fn sole_jsonl(dir: &Path) -> PathBuf {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("sessions 目录应存在（会话已落盘）")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    files.sort();
    assert_eq!(
        files.len(),
        1,
        "成功回合应恰有一个会话文件，实得：{files:?}"
    );
    files.pop().unwrap()
}

/// 读会话文件**首行** meta（`SessionMeta` 的 JSON 形状）。
fn read_meta_line(path: &Path) -> serde_json::Value {
    let content = std::fs::read_to_string(path).unwrap();
    serde_json::from_str(content.lines().next().expect("会话文件应非空"))
        .expect("首行应是 meta JSON")
}

/// 捕获到的请求里 body 顶层 `"model"` 的第一个命中值（钉住「meta.model == 发出的 model」）。
fn body_model(requests: &[String]) -> Option<String> {
    requests.iter().find_map(|request| {
        let (_, body) = request.split_once("\r\n\r\n")?;
        serde_json::from_str::<serde_json::Value>(body)
            .ok()?
            .get("model")?
            .as_str()
            .map(str::to_string)
    })
}

/// 组 4·G1a：`-p` 成功回合的收尾 —— 落盘 meta 有 title + model，而 `session: <id>` 只在 TTY 打；`meta.title` 取展开前原文（不含 `<skill` 信封）。
#[test]
fn print_success_persists_meta_and_reports_session_to_stderr() {
    let server = SseMockServer::start();
    let roots = Roots::new("g1a_print");
    write_skill(&roots, "git-status");

    let task = "/git-status 现在改了什么";
    let api_base = server.api_base();
    let out = run_guarded_with_env(
        &["-p", task],
        &roots,
        &[
            ("YUSHAN_API_BASE", api_base.as_str()),
            ("YUSHAN_API_KEY", "sk-test"),
            ("YUSHAN_MODEL", "mock-model"),
        ],
    );
    let (stdout, stderr) = streams(&out);

    assert_eq!(
        out.status.code(),
        Some(0),
        "成功回合应 exit(0)；stderr:\n{stderr}"
    );
    assert_eq!(
        stdout.trim(),
        "hi",
        "-p 的 stdout **恰为**模型文本（不得混入提示 / `session:` 等）：stdout:\n{stdout:?}\nstderr:\n{stderr}"
    );

    let path = sole_jsonl(&roots.sessions_dir);
    let id = path.file_stem().unwrap().to_str().unwrap();
    // 收尾提示行只在面向人的终端打；子进程 stdout 是管道 ⇒ 静默。
    assert!(
        !stderr.contains(&format!("session: {id}")),
        "非 TTY 的 stderr 不得打 `session:`；stderr:\n{stderr}"
    );

    let meta = read_meta_line(&path);
    assert_eq!(meta["type"], "meta", "落盘首行必须是 meta：{meta}");
    assert_eq!(
        meta["title"], task,
        "title 取 skill 展开前原文（C3），且不含 <skill 信封：{meta}"
    );
    assert!(
        !meta["title"]
            .as_str()
            .unwrap_or_default()
            .contains("<skill"),
        "title 不得含 `<skill` 信封：{meta}"
    );
    assert_eq!(
        meta["model"].as_str(),
        body_model(&server.requests()).as_deref(),
        "meta.model 必须等于请求体里发出的 model；请求:\n{:#?}",
        server.requests()
    );
    assert_eq!(
        meta["model"], "mock-model",
        "model 应为 env 的 mock-model：{meta}"
    );
    assert!(
        meta["turns"].as_u64().unwrap_or(0) >= 1,
        "turns >= 1：{meta}"
    );

    roots.cleanup();
}

/// 组 4·G1b：`--json` 成功回合 —— stdout 每行都可解析为 JSON（人读文本只许进 stderr），落盘 meta 同样有 title / model。
#[test]
fn json_success_keeps_stdout_pure_json_and_persists_meta() {
    let server = SseMockServer::start();
    let roots = Roots::new("g1b_json");
    let task = "现在改了什么";

    let api_base = server.api_base();
    let out = run_guarded_with_env(
        &["--json", task],
        &roots,
        &[
            ("YUSHAN_API_BASE", api_base.as_str()),
            ("YUSHAN_API_KEY", "sk-test"),
            ("YUSHAN_MODEL", "mock-model"),
        ],
    );
    let (stdout, stderr) = streams(&out);

    assert_eq!(
        out.status.code(),
        Some(0),
        "成功回合应 exit(0)；stderr:\n{stderr}"
    );
    assert!(
        !stdout.is_empty(),
        "成功回合应产出 Envelope 流；stderr:\n{stderr}"
    );
    for (i, line) in stdout.lines().enumerate() {
        serde_json::from_str::<serde_json::Value>(line).unwrap_or_else(|e| {
            panic!(
                "--json 的 stdout 第 {i} 行不是合法 JSON（不得混入人读文本）：{line:?}（{e}）\n\
                 stdout:\n{stdout}\nstderr:\n{stderr}"
            )
        });
    }

    let path = sole_jsonl(&roots.sessions_dir);
    let id = path.file_stem().unwrap().to_str().unwrap();
    // 收尾提示行只在面向人的终端打；子进程 stdout 是管道 ⇒ 静默。
    assert!(
        !stderr.contains(&format!("session: {id}")),
        "非 TTY 的 stderr 不得打 `session:`；stderr:\n{stderr}"
    );

    let meta = read_meta_line(&path);
    assert_eq!(meta["type"], "meta", "落盘首行必须是 meta：{meta}");
    assert_eq!(meta["title"], task, "title 取任务原文：{meta}");
    assert_eq!(
        meta["model"].as_str(),
        body_model(&server.requests()).as_deref(),
        "meta.model 必须等于请求体里发出的 model；请求:\n{:#?}",
        server.requests()
    );
    assert_eq!(
        meta["model"], "mock-model",
        "model 应为 env 的 mock-model：{meta}"
    );
    assert!(
        meta["turns"].as_u64().unwrap_or(0) >= 1,
        "turns >= 1：{meta}"
    );

    roots.cleanup();
}

// 组 1 —— T4/C8：picker 输出不得污染 stdout

/// 组 1：会话目录里有 1 个会话，跑 `--json --resume "hi"` —— 非 TTY 下 picker 写列表后返回 `Err`，故 stdout 必须为空。
#[test]
fn resume_picker_keeps_json_stdout_pure_and_reports_to_stderr() {
    let roots = Roots::new("pick");
    write_session_file(
        &roots.sessions_dir,
        "sess-abc",
        "标题甲",
        "deepseek",
        Some("meta-model"),
    );

    let out = run_guarded(&["--json", "--resume", "hi"], &roots);
    let (stdout, stderr) = streams(&out);

    assert!(
        !out.status.success(),
        "非 TTY 的 picker 应以 exit(1) 收场；stderr:\n{stderr}"
    );
    assert!(
        stdout.is_empty(),
        "--json 的 stdout 必须是纯 Envelope 流，picker 输出不得污染；stdout:\n{stdout:?}"
    );
    assert!(
        stderr.contains("可恢复的会话"),
        "stderr 应含 picker 列表表头；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("标题甲"),
        "stderr 应含会话标题（meta.title）；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("sess-abc"),
        "stderr 应含会话 id（文件 stem）；stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("非交互环境"),
        "非 TTY 应提示改用 --resume <id>（`sessions.rs::pick`）；stderr:\n{stderr}"
    );

    roots.cleanup();
}

// 组 2 —— 空列表回落默认新会话

/// 组 2：会话目录为空 ⇒ 空列表不是报错，写「没有可恢复的会话」到 stderr 后回落默认新会话（该行必须出现在 `No model configured` 之前）。
#[test]
fn resume_picker_empty_dir_falls_back_to_new_session() {
    let roots = Roots::new("empty");

    let out = run_guarded(&["-p", "--resume", "hi"], &roots);
    let (stdout, stderr) = streams(&out);

    assert_eq!(
        out.status.code(),
        Some(1),
        "无凭证应 exit(1)；stderr:\n{stderr}"
    );
    assert!(stdout.is_empty(), "stdout 应为空；stdout:\n{stdout:?}");

    let empty_at = stderr.find("没有可恢复的会话");
    let unconfigured_at = stderr.find("No model configured");
    assert!(
        empty_at.is_some(),
        "空列表应提示「没有可恢复的会话」（回落，不是报错）；stderr:\n{stderr}"
    );
    assert!(
        unconfigured_at.is_some(),
        "无凭证应走到「无模型配置」早退；stderr:\n{stderr}"
    );
    assert!(
        empty_at < unconfigured_at,
        "回落提示必须出现在早退之前，才证明回落真的发生在前；stderr:\n{stderr}"
    );

    roots.cleanup();
}

// 组 3 —— 模型恢复优先级（env > resume meta > state.json > 首个有凭证）

/// 组 3·C1：env 完整凭证胜出（env 高于 resume meta 与 auth）—— auth.json 指向另一个不可达端口，env 若没胜出 listener 收不到任何请求。
#[test]
fn model_recovery_env_wins_over_resume_meta_and_auth() {
    let server = MockListener::start();
    let roots = Roots::new("c1_env");
    write_auth_entry(
        &roots,
        "deepseek",
        "http://127.0.0.1:1/v1",
        "sk-unreachable",
        "auth-model",
    );
    write_session_file(
        &roots.sessions_dir,
        "s1",
        "会话一",
        "deepseek",
        Some("meta-model"),
    );

    let api_base = server.api_base();
    let out = run_guarded_with_env(
        &["-p", "--resume", "s1", "hi"],
        &roots,
        &[
            ("YUSHAN_API_BASE", api_base.as_str()),
            ("YUSHAN_API_KEY", "sk-test"),
            ("YUSHAN_MODEL", "env-model"),
        ],
    );
    let (_stdout, stderr) = streams(&out);
    let requests = server.requests();

    assert!(
        model_sent(&requests, "env-model"),
        "env 凭证应胜出：请求体 model 须为 env-model；stderr:\n{stderr}\n捕获到的请求:\n{requests:#?}"
    );
    assert!(
        hits_chat_completions(&requests),
        "请求路径应含 /chat/completions；捕获到的请求:\n{requests:#?}"
    );
    assert!(
        !model_sent(&requests, "meta-model") && !model_sent(&requests, "auth-model"),
        "env 胜出时不得使用 meta / auth 的 model；捕获到的请求:\n{requests:#?}"
    );

    roots.cleanup();
}

/// 组 3·C2：resume meta 胜出 —— 同时写非空 `state.json`（`--resume <id>` 的实际最常见形态）；若 state 分支抢先，`state-model` 会盖过 `meta-model`。
#[test]
fn model_recovery_resume_meta_wins_over_state_and_entry() {
    let server = MockListener::start();
    let roots = Roots::new("c2_meta");
    let api_base = server.api_base();
    write_auth_entry(
        &roots,
        "deepseek",
        api_base.as_str(),
        "sk-test",
        "entry-fallback",
    );
    write_session_file(
        &roots.sessions_dir,
        "s2",
        "会话二",
        "deepseek",
        Some("meta-model"),
    );
    write_state_json(&roots, "deepseek", "state-model");

    let out = run_guarded(&["-p", "--resume", "s2", "hi"], &roots);
    let (_stdout, stderr) = streams(&out);
    let requests = server.requests();

    assert!(
        model_sent(&requests, "meta-model"),
        "resume meta 应胜出：请求体 model 须为 meta-model；stderr:\n{stderr}\n捕获到的请求:\n{requests:#?}"
    );
    assert!(
        hits_chat_completions(&requests),
        "请求路径应含 /chat/completions；捕获到的请求:\n{requests:#?}"
    );
    assert!(
        !model_sent(&requests, "state-model"),
        "state.json 非空时 resume meta 仍须胜出，不得出现 state-model；捕获到的请求:\n{requests:#?}"
    );
    assert!(
        !model_sent(&requests, "entry-fallback"),
        "meta.model 非空时不得回落到 entry.model；捕获到的请求:\n{requests:#?}"
    );

    roots.cleanup();
}

/// 组 3·C2b：resume meta 的 `model` 为 `null` ⇒ 回落 entry 的 model。
#[test]
fn model_recovery_resume_meta_null_model_falls_back_to_entry() {
    let server = MockListener::start();
    let roots = Roots::new("c2b_meta_null");
    let api_base = server.api_base();
    write_auth_entry(
        &roots,
        "deepseek",
        api_base.as_str(),
        "sk-test",
        "entry-fallback",
    );
    write_session_file(&roots.sessions_dir, "s3", "会话三", "deepseek", None);

    let out = run_guarded(&["-p", "--resume", "s3", "hi"], &roots);
    let (_stdout, stderr) = streams(&out);
    let requests = server.requests();

    assert!(
        model_sent(&requests, "entry-fallback"),
        "meta.model 为 null 时应回落 entry.model；stderr:\n{stderr}\n捕获到的请求:\n{requests:#?}"
    );
    assert!(
        hits_chat_completions(&requests),
        "请求路径应含 /chat/completions；捕获到的请求:\n{requests:#?}"
    );
    assert!(
        !model_sent(&requests, "meta-model"),
        "meta.model 为 null 时不应凭空出现 meta-model；捕获到的请求:\n{requests:#?}"
    );

    roots.cleanup();
}

/// 组 3·C2c：resume meta 的 provider 无 auth entry ⇒ 降级而非失败，落回 `state.json` 的 `state-model`。
#[test]
fn model_recovery_falls_back_to_state_when_meta_provider_unconfigured() {
    let server = MockListener::start();
    let roots = Roots::new("c2c_meta_ghost");
    let api_base = server.api_base();
    write_auth_entry(
        &roots,
        "deepseek",
        api_base.as_str(),
        "sk-test",
        "entry-fallback",
    );
    write_session_file(
        &roots.sessions_dir,
        "s4",
        "会话四",
        "ghost",
        Some("ghost-model"),
    );
    write_state_json(&roots, "deepseek", "state-model");

    let out = run_guarded(&["-p", "--resume", "s4", "hi"], &roots);
    let (_stdout, stderr) = streams(&out);
    let requests = server.requests();

    assert!(
        !requests.is_empty(),
        "meta 的 provider 无 auth entry 时应降级并照常发出请求；stderr:\n{stderr}"
    );
    assert!(
        hits_chat_completions(&requests),
        "请求路径应含 /chat/completions；捕获到的请求:\n{requests:#?}"
    );
    assert!(
        model_sent(&requests, "state-model"),
        "无 auth entry 的 meta provider 应降级到 state.json 的 model；stderr:\n{stderr}\n捕获到的请求:\n{requests:#?}"
    );
    assert!(
        !model_sent(&requests, "ghost-model"),
        "未配置凭证的 provider 的 model 不得被启用；捕获到的请求:\n{requests:#?}"
    );

    roots.cleanup();
}

/// 组 3·C3：`state.json` 的 model 优先于 auth entry 的 `model`。
#[test]
fn model_recovery_state_json_wins_over_auth_entry_model() {
    let server = MockListener::start();
    let roots = Roots::new("c3_state");
    let api_base = server.api_base();
    write_auth_entry(
        &roots,
        "deepseek",
        api_base.as_str(),
        "sk-test",
        "entry-fallback",
    );
    write_state_json(&roots, "deepseek", "state-model");

    let out = run_guarded(&["-p", "hi"], &roots);
    let (_stdout, stderr) = streams(&out);
    let requests = server.requests();

    assert!(
        model_sent(&requests, "state-model"),
        "state.json 应胜出：请求体 model 须为 state-model；stderr:\n{stderr}\n捕获到的请求:\n{requests:#?}"
    );
    assert!(
        hits_chat_completions(&requests),
        "请求路径应含 /chat/completions；捕获到的请求:\n{requests:#?}"
    );
    assert!(
        !model_sent(&requests, "entry-fallback"),
        "state.json 的 model 优先于 entry.model；捕获到的请求:\n{requests:#?}"
    );

    roots.cleanup();
}
