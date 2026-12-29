//! 入站分发：路由 → 会话粘性 → 并发守卫 → typing 心跳 → 回合 → 回发。
#![allow(dead_code)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};

use crate::config::{
    DOWNLOAD_HARD_CAP, MAX_GRAPHEMES, MAX_INBOUND_BYTES, QUEUE_DEPTH, QUEUE_WAIT_SECS,
};
use crate::ilink::poll::Poller;
use crate::ilink::{
    ITEM_TYPE_FILE, ITEM_TYPE_IMAGE, ITEM_TYPE_VIDEO, ITEM_TYPE_VOICE, IlinkClient, IlinkError,
    WeixinMessage,
};
use crate::media::{self, InboundMedia};
use crate::outbound::{send_text, send_typing, typing_should_fire};
use crate::state::{State, StateError, StateFile, UserState};
use crate::turn::argv::{TurnRequest, should_resume};
use crate::turn::{TurnOutcome, TurnStop};

/// 全局并发上限。
const MAX_CONCURRENT_TURNS: usize = 4;
/// 单 sender 同时排队的回合数 = 深度 4 + 正在跑的那一个。
const PER_USER_QUEUE: usize = QUEUE_DEPTH + 1;
const POLL_RETRY_SECS: u64 = 5;
const TYPING_TICK_SECS: u64 = 1;

const MSG_TYPE_USER: i32 = 1;

const REPLY_DENIED: &str = "你不在允许列表里，请联系管理员把自己加入白名单。";
const REPLY_BUSY: &str = "排队过多，请稍后。";
const REPLY_NEW: &str = "已开新会话，上一段上下文不再携带。";
const REPLY_EMPTY: &str = "这轮没有产出可发的正文。";
const REPLY_FAILED: &str = "这轮失败了，详情见本机日志。";
const REPLY_PONG: &str = "pong：";
const REPLY_AGENT_DOWN: &str = "agent 不可用：";
const REPLY_SHELL_OFF: &str = "未开启 /shell。需要时用 run --allow-shell 重启。";
const REPLY_NO_TASK: &str = "当前无任务。";
const REPLY_SEND_FAILED: &str = "发送失败";
const REPLY_STOPPED: &str = "已请求中断，本回合在轮边界收手。";
const REPLY_STOP_KILLED: &str = "已强制结束。";
/// SIGTERM 后等这么久仍未退出则 SIGKILL（早杀会留半写会话文件，见 design.md D8）。
const STOP_GRACE: Duration = Duration::from_secs(10);
/// /ping 卡住时会占着全局回合槽，必须有上限。
const PING_TIMEOUT: Duration = Duration::from_secs(5);

pub struct BridgeConfig {
    pub agent_binary: PathBuf,
    pub model: Option<String>,
    pub state: StateFile,
    /// 开启后才校验 `allowed_users`；默认不拦。
    pub allow_list: bool,
    /// 开启后才允许 `/shell` 执行任意命令。
    pub allow_shell: bool,
    /// 透传给 agent 的 `--config <path>`；`None` = 用 agent 自己的默认值。
    pub config_path: Option<PathBuf>,
    /// 会话落盘目录（会话粘性判定 `should_resume` 用它；来自 `ys-config` 的 `[paths].sessions` 派生）。
    pub sessions_dir: PathBuf,
}

/// 一条入站消息的处理结果（便于单测，不依赖网络）。
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    Ignore,
    Denied,
    Command(Command),
    Ask { prompt: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    New,
    Reset,
    Status,
    Ping,
    Help,
    Pwd,
    /// None = 未带参数，等同 /pwd
    Cd(Option<String>),
    /// 整行剩余原文，保留内部空白。
    Shell(String),
    /// 终止当前回合；只能整回合（见 design.md D8）。
    Stop,
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error(transparent)]
    Ilink(#[from] IlinkError),
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("拒绝非白名单用户：{user}")]
    Rejected { user: String },
}

/// 纯函数：决定怎么路由。无 IO。
pub fn route(msg: &WeixinMessage, state: &State, allow_list: bool) -> Route {
    let group = msg.group_id.as_deref().map(str::trim).unwrap_or("");
    if !group.is_empty() {
        return Route::Ignore;
    }
    if msg.message_type != Some(MSG_TYPE_USER) {
        return Route::Ignore;
    }
    let text = match inbound_text(msg) {
        Some(text) => text,
        None if has_media(msg) => String::new(),
        None => return Route::Ignore,
    };
    // 白名单先于命令解析：否则 /cd 变成任意人的本机路径探测。
    if allow_list && !is_allowed(msg, state) {
        return Route::Denied;
    }
    if let Some(command) = parse_command(&text) {
        return Route::Command(command);
    }
    Route::Ask { prompt: text }
}

/// 有媒体即不得静默丢弃；具体路径在 `handle_message` 落盘后补。
fn has_media(msg: &WeixinMessage) -> bool {
    msg.item_list.iter().any(|item| match item.item_type {
        Some(ITEM_TYPE_IMAGE) => item.image_item.is_some(),
        Some(ITEM_TYPE_VOICE) => item.voice_item.is_some(),
        Some(ITEM_TYPE_FILE) => item.file_item.is_some(),
        Some(ITEM_TYPE_VIDEO) => item.video_item.is_some(),
        _ => false,
    })
}

fn is_allowed(msg: &WeixinMessage, state: &State) -> bool {
    let user = msg.from_user_id.as_deref().map(str::trim).unwrap_or("");
    !user.is_empty()
        && state
            .allowed_users
            .iter()
            .any(|allowed| allowed.trim() == user)
}

/// 粘性判定 + argv 组装：纯函数。
pub fn plan_turn(cfg: &BridgeConfig, user: &UserState, prompt: &str, model: Option<String>) -> TurnRequest {
    plan_turn_in(
        &cfg.sessions_dir,
        user,
        prompt,
        model,
        cfg.config_path.as_deref(),
    )
}

fn plan_turn_in(
    dir: &std::path::Path,
    user: &UserState,
    prompt: &str,
    model: Option<String>,
    config: Option<&std::path::Path>,
) -> TurnRequest {
    TurnRequest {
        prompt: prompt.to_string(),
        session_id: should_resume(Some(&user.session_id), dir).then(|| user.session_id.clone()),
        model,
        cwd: optional_cwd(&user.cwd),
        config: config.map(std::path::Path::to_path_buf),
        channel: Some("weixin".to_string()),
    }
}

fn optional_cwd(cwd: &str) -> Option<PathBuf> {
    let trimmed = cwd.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// 回合产物是否还属于当前代：不等即 /new 之前的旧回合。
pub fn turn_is_current(outcome: &TurnOutcome, current_generation: u64) -> bool {
    outcome.r#gen == current_generation
}

/// /new 与 /reset：清 session_id 并推进 generation。
pub fn apply_command(user: &mut UserState, _command: Command, now: u64) {
    user.session_id.clear();
    user.generation = user.generation.saturating_add(1);
    user.updated_at = now;
}

/// `content=<user>,<text>,<n>[[...]]` 取第一段；正文里的 `[1,` 不算分段符。
pub fn quote_hint(content: &str) -> Option<String> {
    let segment = content.strip_prefix("content=")?.split("[[").next()?;
    let (user, tail) = segment.split_once(',')?;
    let text = trim_index_tail(tail).trim();
    (!text.is_empty()).then(|| format!("{user}：{text}"))
}

fn trim_index_tail(tail: &str) -> &str {
    let trimmed = tail.trim_end();
    let trimmed = trimmed.strip_suffix(',').unwrap_or(trimmed);
    match trimmed.rsplit_once(',') {
        Some((head, last)) if !last.is_empty() && last.chars().all(|c| c.is_ascii_digit()) => head,
        _ => trimmed,
    }
}

/// 处理一条消息的完整流程（会 spawn、会发消息、会写 state）。
pub async fn handle_message(
    cfg: &BridgeConfig,
    client: &IlinkClient,
    msg: &WeixinMessage,
    state: &mut State,
) -> Result<(), BridgeError> {
    let user = msg
        .from_user_id
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let context = msg
        .context_token
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    match route(msg, state, cfg.allow_list) {
        Route::Ignore => Ok(()),
        Route::Denied => {
            if user.is_empty() || context.is_empty() {
                return Err(BridgeError::Rejected { user });
            }
            deliver(client, &user, &context, REPLY_DENIED).await;
            Err(BridgeError::Rejected { user })
        }
        Route::Command(command) => {
            let cwd = stored_cwd(cfg, &user);
            record(&log_path(), &format!("{user} 命令 {command:?}"));
            let reply = match &command {
                Command::New | Command::Reset => {
                    let now = now_secs();
                    let kind = command.clone();
                    persist_user(cfg, &user, |entry| apply_command(entry, kind, now))?;
                    REPLY_NEW.to_string()
                }
                Command::Status => render_status(state, &user, &cfg.sessions_dir),
                Command::Ping => ping_with_timeout(&cfg.agent_binary, PING_TIMEOUT).await,
                Command::Help => render_help(),
                Command::Pwd => render_pwd(&cwd),
                Command::Cd(target) => match target.as_deref() {
                    Some(target) => persist_cd(cfg, &user, target)?,
                    None => render_pwd(&cwd),
                },
                // 正常路径下跑到这里（dispatch 已先旁路），只回报结果；不重复终止。
                Command::Stop => match crate::turn::terminate_turn(&user, STOP_GRACE).await {
                    crate::turn::StopOutcome::NoTask => REPLY_NO_TASK.to_string(),
                    crate::turn::StopOutcome::Terminated => REPLY_STOPPED.to_string(),
                    crate::turn::StopOutcome::Killed => REPLY_STOP_KILLED.to_string(),
                },
                Command::Shell(command) => {
                    let started = std::time::Instant::now();
                    let reply = shell_reply(cfg, &cwd, command).await;
                    record(
                        &log_path(),
                        &format!(
                            "{user} /shell 完成：回复 {} 字节，耗时 {:?}",
                            reply.len(),
                            started.elapsed()
                        ),
                    );
                    reply
                }
            };
            if context.is_empty() {
                record(
                    &log_path(),
                    &format!("{user} 命令 {command:?} 无 context_token，丢弃回复"),
                );
                return Ok(());
            }
            deliver(client, &user, &context, &reply).await;
            Ok(())
        }
        Route::Ask { prompt } => {
            if user.is_empty() || context.is_empty() {
                return Err(BridgeError::Rejected { user });
            }
            let now = now_secs();
            persist_user(cfg, &user, |entry| save_context(entry, &context, now))?;
            let entry = state.users.get(&user).cloned().unwrap_or_default();
            let prompt = with_media(client, msg, &prompt).await;
            let request = plan_turn(cfg, &entry, &prompt, cfg.model.clone());
            let ticket = ensure_ticket(cfg, client, state, &user, &context).await;
            run_and_reply(
                cfg,
                client,
                &user,
                &context,
                &request,
                entry.generation,
                ticket,
            )
            .await
        }
    }
}

/// 主循环：长轮询 → 分发 → 回发。Ctrl 信号退出。
pub async fn run(cfg: BridgeConfig) -> Result<(), BridgeError> {
    let cfg = Arc::new(cfg);
    let poller = Arc::new(AsyncMutex::new(Poller::new()));
    let log = log_path();
    print!("{}", render_startup_banner(&cfg.state.read()?, &cfg, &log));
    record(
        &log,
        &format!(
            "启动：agent={} allow_list={} allow_shell={}",
            cfg.agent_binary.display(),
            cfg.allow_list,
            cfg.allow_shell
        ),
    );
    let mut warned = false;
    loop {
        let state = cfg.state.read()?;
        if state.bot_token.trim().is_empty() || state.base_url.trim().is_empty() {
            return Err(BridgeError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "状态里缺 bot_token / base_url，先跑 login",
            )));
        }
        if cfg.allow_list && !warned && state.allowed_users.is_empty() {
            warned = true;
            eprintln!(
                "警告: 已启用白名单但名单为空，所有人都会被拒。\n\
                 加人：ys-weixin-channel allow <wxid>（id 见 bridge.log）"
            );
        }
        let client =
            Arc::new(IlinkClient::new(state.base_url.clone()).with_token(state.bot_token.clone()));
        let mut polling = spawn_poller(Arc::clone(&poller), Arc::clone(&client));
        let outcome = tokio::select! {
            signal = exit_signal() => Exit::Signal(signal),
            joined = &mut polling => Exit::Polled(joined),
        };
        match outcome {
            Exit::Signal(signal) => {
                record(&log, &format!("收到退出信号：{signal}"));
                return Ok(());
            }
            Exit::Polled(Err(err)) => record(&log, &format!("长轮询任务异常退出：{err}")),
            Exit::Polled(Ok(Err(IlinkError::SessionExpired | IlinkError::Unauthorized(_)))) => {
                record(&log, "登录已失效，重新运行 login");
                return Ok(());
            }
            Exit::Polled(Ok(Err(err))) => {
                record(&log, &format!("长轮询失败：{err}"));
                tokio::time::sleep(Duration::from_secs(POLL_RETRY_SECS)).await;
            }
            Exit::Polled(Ok(Ok(batch))) => {
                dispatch(&cfg, &client, batch).await;
            }
        }
    }
}

async fn run_and_reply(
    cfg: &BridgeConfig,
    client: &IlinkClient,
    user: &str,
    context: &str,
    request: &TurnRequest,
    generation: u64,
    ticket: String,
) -> Result<(), BridgeError> {
    let started = std::time::Instant::now();
    // spawn 前先发一次 start；此后每 25s 一次，累计 150s 停，追问不重置。
    if !ticket.trim().is_empty() {
        let _ = send_typing(client, user, &ticket, true).await;
    }
    let (mut elapsed, mut last_sent) = (0u64, 0u64);
    let mut ticker = tokio::time::interval(Duration::from_secs(TYPING_TICK_SECS));
    ticker.tick().await;
    // 信道名走 `--channel weixin`（argv），发送目标走 `--send-to`（agent 侧 `ys-weixin-channel send` 读）；不再注入 env。
    let envs: [(String, String); 0] = [];
    let on_spawn = |pid: Option<u32>| crate::turn::register_turn_pid(user, pid);
    let turn =
        crate::turn::run_turn_with_hook(request, &cfg.agent_binary, &envs, None, Some(&on_spawn));
    tokio::pin!(turn);
    let _pid_guard = PidRegistration(user.to_string());
    let mut result = loop {
        tokio::select! {
            done = &mut turn => break done?,
            _ = ticker.tick() => {
                elapsed += TYPING_TICK_SECS;
                if typing_should_fire(elapsed, last_sent) && !ticket.trim().is_empty() {
                    let _ = send_typing(client, user, &ticket, true).await;
                    last_sent = elapsed;
                }
            }
        }
    };
    stop_typing(client, user, &ticket).await;

    result.outcome.r#gen = generation;
    let current = cfg
        .state
        .read()
        .map(|state| {
            state
                .users
                .get(user)
                .map(|entry| entry.generation)
                .unwrap_or(generation)
        })
        .unwrap_or(generation);
    if !turn_is_current(&result.outcome, current) {
        record(&log_path(), &format!("{user} 回合已被 /new 作废，丢弃出站"));
        return Ok(());
    }

    if let Some(session_id) = result.session_id.clone().filter(|s| !s.trim().is_empty()) {
        let now = now_secs();
        persist_user(cfg, user, |entry| {
            entry.session_id = session_id;
            entry.updated_at = now;
        })?;
    }
    record(
        &log_path(),
        &format!(
            "{user} 回合结束 stop={:?} rounds={} 用时 {:?}",
            result.outcome.stop,
            result.outcome.rounds,
            started.elapsed()
        ),
    );
    // 非法 JSON 行只计数不中断；没有这条就无人能发现协议漂移。
    if result.bad_lines > 0 {
        record(
            &log_path(),
            &format!("{user} stdout 有 {} 行无法解析", result.bad_lines),
        );
    }
    deliver(client, user, context, &outbound_body(&result.outcome)).await;
    Ok(())
}

fn outbound_body(outcome: &TurnOutcome) -> String {
    let text = outcome.text.trim();
    if text.is_empty() {
        return REPLY_EMPTY.to_string();
    }
    match &outcome.stop {
        TurnStop::Failed(reason) => format!("{text}\n\n{REPLY_FAILED}（{reason}）"),
        _ => text.to_string(),
    }
}

async fn ensure_ticket(
    cfg: &BridgeConfig,
    client: &IlinkClient,
    state: &State,
    user: &str,
    context: &str,
) -> String {
    let cached = state
        .users
        .get(user)
        .map(|e| e.typing_ticket.clone())
        .unwrap_or_default();
    if !cached.is_empty() {
        return cached;
    }
    let ticket = match client.get_config(&state.ilink_user_id, Some(context)).await {
        Ok(resp) => resp.typing_ticket.unwrap_or_default(),
        Err(err) => {
            record(&log_path(), &format!("取 typing_ticket 失败：{err}"));
            return String::new();
        }
    };
    if ticket.is_empty() {
        return ticket;
    }
    let now = now_secs();
    let stored = ticket.clone();
    let _ = persist_user(cfg, user, |entry| {
        entry.typing_ticket = stored;
        entry.ticket_ts = now;
        entry.updated_at = now;
    });
    ticket
}

/// 只改该用户的一条记录：整文件覆盖会抹掉并行 sender 的更新。
fn persist_user<F: FnOnce(&mut UserState)>(
    cfg: &BridgeConfig,
    user: &str,
    edit: F,
) -> Result<(), StateError> {
    cfg.state.update(|state| {
        edit(state.users.entry(user.to_string()).or_default());
    })?;
    Ok(())
}

/// 把媒体落盘并拼进 prompt；无媒体时原样返回，不付网络代价。
async fn with_media(client: &IlinkClient, msg: &WeixinMessage, text: &str) -> String {
    if !has_media(msg) {
        return text.to_string();
    }
    let dir = crate::config::state_dir();
    match media::download_inbound(client.http(), &msg.item_list, &dir, DOWNLOAD_HARD_CAP).await {
        Ok(found) => compose_prompt(text, &found),
        Err(err) => compose_prompt(
            text,
            &InboundMedia {
                notes: vec![format!("[媒体] 下载失败：{err}")],
            },
        ),
    }
}

fn compose_prompt(text: &str, media: &InboundMedia) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !text.trim().is_empty() {
        parts.push(text.trim());
    }
    parts.extend(media.notes.iter().map(String::as_str));
    parts.join("\n")
}

async fn deliver(client: &IlinkClient, user: &str, context: &str, text: &str) {
    let result = send_text(client, user, context, text, MAX_GRAPHEMES).await;
    match &result {
        Ok(segments) => record(
            &log_path(),
            &format!(
                "回发成功（{user}）{segments} 段 {} 字符",
                text.chars().count()
            ),
        ),
        Err(err) => record(&log_path(), &format!("回发失败（{user}）：{err}")),
    }
    if let Some(notice) = failure_notice(&result) {
        let _ = send_text(client, user, context, &notice, MAX_GRAPHEMES).await;
    }
}

/// 失败时的补发文案；`None` = 成功、不必补发。纯函数，好让「只补一条」可单测。
fn failure_notice(result: &Result<usize, crate::ilink::IlinkError>) -> Option<String> {
    result
        .as_ref()
        .err()
        .map(|err| format!("{REPLY_SEND_FAILED}（{err}）"))
}

async fn stop_typing(client: &IlinkClient, user: &str, ticket: &str) {
    if ticket.trim().is_empty() {
        return;
    }
    let _ = send_typing(client, user, ticket, false).await;
}

fn inbound_text(msg: &WeixinMessage) -> Option<String> {
    let text = msg
        .item_list
        .iter()
        .filter_map(|item| item.text_item.as_ref())
        .map(|item| item.text.as_str())
        .collect::<String>();
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(truncate_inbound(text))
}

fn truncate_inbound(text: &str) -> String {
    truncate_inbound_to(text, &log_path())
}

/// 日志落点可注入：测试不得污染生产 `bridge.log`。
fn truncate_inbound_to(text: &str, log: &std::path::Path) -> String {
    if let Some(hint) = quote_hint(text) {
        return hint;
    }
    if text.len() <= MAX_INBOUND_BYTES {
        return text.to_string();
    }
    let cut = (0..=MAX_INBOUND_BYTES)
        .rev()
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(0);
    record(log, &format!("入站超限，截断 {} 字节", text.len() - cut));
    text[..cut].to_string()
}

fn parse_command(text: &str) -> Option<Command> {
    let trimmed = text.trim_start();
    let head_len = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let head = trimmed[..head_len].to_ascii_lowercase();
    let rest = trimmed[head_len..].trim();
    match head.as_str() {
        "/new" => Some(Command::New),
        "/reset" => Some(Command::Reset),
        "/status" => Some(Command::Status),
        "/ping" => Some(Command::Ping),
        "/help" => Some(Command::Help),
        "/pwd" => Some(Command::Pwd),
        "/cd" => Some(Command::Cd(
            rest.split_whitespace().next().map(str::to_string),
        )),
        "/shell" => Some(Command::Shell(rest.to_string())),
        "/stop" => Some(Command::Stop),
        _ => None,
    }
}

fn render_help() -> String {
    [
        "/new：开新会话，上一段上下文不再携带",
        "/reset：等同 /new",
        "/status：看会话、generation 与白名单人数",
        "/ping：探活 agent（只跑 --version，不花 API 调用）",
        "/help：列出全部命令",
        "/pwd：看当前工作目录",
        "/cd <目录>：换工作目录，之后的回合都在该目录下启动；不带参数等同 /pwd",
        "/shell <命令>：直接执行 bash（需 run --allow-shell）",
        "/stop：终止当前回合（排队不受影响）",
        "白名单默认不校验；需要拦截时用 `ys-weixin-channel run --allow-list`，加人用 `allow <wxid>`",
    ]
    .join("\n")
}

/// cwd 空串时报进程自身的目录。
fn render_pwd(cwd: &str) -> String {
    if !cwd.trim().is_empty() {
        return cwd.to_string();
    }
    match std::env::current_dir() {
        Ok(dir) => dir.display().to_string(),
        Err(err) => format!("取当前目录失败：{err}"),
    }
}

fn stored_cwd(cfg: &BridgeConfig, user: &str) -> String {
    cfg.state
        .read()
        .ok()
        .and_then(|state| state.users.get(user).map(|entry| entry.cwd.clone()))
        .unwrap_or_default()
}

/// 目录可解析才写 cwd；解析失败只回文字，不动 state。
fn persist_cd(cfg: &BridgeConfig, user: &str, target: &str) -> Result<String, BridgeError> {
    let dir = match std::fs::canonicalize(target) {
        Ok(dir) if dir.is_dir() => dir.display().to_string(),
        Ok(_) => return Ok(format!("不是目录：{target}")),
        Err(err) => return Ok(format!("切目录失败：{target}（{err}）")),
    };
    let now = now_secs();
    let stored = dir.clone();
    persist_user(cfg, user, |entry| {
        entry.cwd = stored;
        entry.updated_at = now;
    })?;
    Ok(dir)
}

/// 只跑 `--version`，不进回合；`limit` 内不返回就回超时。
async fn ping_with_timeout(binary: &std::path::Path, limit: Duration) -> String {
    let run = tokio::process::Command::new(binary)
        .arg("--version")
        .output();
    let output = match tokio::time::timeout(limit, run).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => return format!("{REPLY_AGENT_DOWN}{err}"),
        Err(_) => return format!("{REPLY_AGENT_DOWN}无响应（{}s 超时）", limit.as_secs()),
    };
    if !output.status.success() {
        return format!("{REPLY_AGENT_DOWN}退出码 {:?}", output.status.code());
    }
    let first = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if first.is_empty() {
        return format!("{REPLY_AGENT_DOWN}没有版本输出");
    }
    format!("{REPLY_PONG}{first}")
}

/// `/shell` 的唯一入口：开关判断必须先于任何执行。
async fn shell_reply(cfg: &BridgeConfig, cwd: &str, command: &str) -> String {
    if !cfg.allow_shell {
        return REPLY_SHELL_OFF.to_string();
    }
    crate::shell::run_shell(command, cwd, crate::shell::SHELL_TIMEOUT).await
}

fn render_status(state: &State, user: &str, sessions_dir: &std::path::Path) -> String {
    let entry = state.users.get(user);
    let session = entry.map(|e| e.session_id.clone()).unwrap_or_default();
    let session = if should_resume(Some(&session), sessions_dir) {
        session
    } else {
        "（新会话）".to_string()
    };
    format!(
        "会话：{session}\ngeneration：{}\n{}",
        entry.map(|e| e.generation).unwrap_or(0),
        allow_list_reply(&state.allowed_users)
    )
}

/// 白名单逐项渲染。`status` 两个入口（CLI 与微信内）共用同一份文案，
/// 避免口径漂移 —— 分开写时两边的「空名单」提示就很难保证一致。
pub fn allow_list_reply(allowed: &[String]) -> String {
    let mut out = format!("白名单：{} 人", allowed.len());
    for wxid in allowed {
        let _ = write!(out, "\n  - {wxid}");
    }
    if allowed.is_empty() {
        let _ = write!(
            out,
            "\n  （名单为空；白名单默认不校验，需要拦截时用 run --allow-list）"
        );
    }
    out
}

fn save_context(entry: &mut UserState, context: &str, now: u64) {
    entry.context_token = context.to_string();
    entry.updated_at = now;
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 启动横幅：状态一眼可见，但绝不带出 bot_token。
fn render_startup_banner(state: &State, cfg: &BridgeConfig, log: &std::path::Path) -> String {
    let mut out = String::new();
    out.push_str("微信通道已启动（长轮询中，Ctrl-C / SIGTERM 退出）\n");
    if state.bot_token.trim().is_empty() || state.base_url.trim().is_empty() {
        out.push_str("  登录：未登录（先跑 ys-weixin-channel login）\n");
    } else {
        let _ = writeln!(
            out,
            "  登录：已登录 · base_url={} · ilink_user_id={}",
            state.base_url.trim(),
            dash_if_empty(&state.ilink_user_id)
        );
    }
    let count = state.allowed_users.len();
    if cfg.allow_list {
        let _ = writeln!(out, "  白名单：开启校验 · 名单 {count} 人");
    } else {
        let _ = writeln!(
            out,
            "  白名单：不校验 · 名单 {count} 人（需要拦截时 run --allow-list）"
        );
    }
    let _ = writeln!(
        out,
        "  /shell：{}",
        if cfg.allow_shell {
            "开启 · 任何能发消息的人都能执行命令"
        } else {
            "关闭（需要时 run --allow-shell）"
        }
    );
    let _ = writeln!(out, "  agent：{}", cfg.agent_binary.display());
    let _ = writeln!(out, "  会话：{} 个微信用户有记录", state.users.len());
    let _ = writeln!(out, "  状态目录：{}", cfg.state.dir().display());
    let _ = writeln!(out, "  日志：{}", log.display());
    out
}

fn dash_if_empty(value: &str) -> &str {
    let value = value.trim();
    if value.is_empty() { "-" } else { value }
}

fn log_path() -> PathBuf {
    crate::config::state_dir().join("bridge.log")
}

fn record(path: &std::path::Path, line: &str) {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // `/shell` 会把任意命令原文写进来，可能带密钥；unix 上只给本用户读。
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let Ok(mut file) = opts.open(path) else {
        return;
    };
    let _ = writeln!(file, "[{}] {line}", now_secs());
    // 已存在的文件不受 `mode` 影响，补一次收紧（幂等）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

fn turn_slot() -> Arc<Semaphore> {
    static GLOBAL: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_TURNS))))
}

/// 本 sender 的在飞额度 = 1 个在跑 + QUEUE_DEPTH 个排队。
fn user_slot(user: &str) -> Arc<Semaphore> {
    static TABLE: OnceLock<Mutex<HashMap<String, Arc<Semaphore>>>> = OnceLock::new();
    let table = TABLE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table.lock().unwrap_or_else(|err| err.into_inner());
    Arc::clone(
        guard
            .entry(user.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(PER_USER_QUEUE))),
    )
}

/// 同一 sender 的回合靠这把锁串行。
fn user_lock(user: &str) -> Arc<AsyncMutex<()>> {
    static TABLE: OnceLock<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    let table = TABLE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table.lock().unwrap_or_else(|err| err.into_inner());
    Arc::clone(
        guard
            .entry(user.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
    )
}

/// 回合槽位：队列额度、串行锁、全局并发额度。
/// 回合收尾注销 pid 登记；靠 Drop 保证每条返回路径（含 `?` 提前返回）都执行。
struct PidRegistration(String);

impl Drop for PidRegistration {
    fn drop(&mut self) {
        crate::turn::unregister_turn_pid(&self.0);
    }
}

struct TurnGuard {
    _queue: OwnedSemaphorePermit,
    _serial: tokio::sync::OwnedMutexGuard<()>,
    _global: OwnedSemaphorePermit,
}

/// 队列满立即返回 None（不排队）；排队与等锁共享 180s 上限。
async fn acquire_turn(user: &str) -> Option<TurnGuard> {
    let queue = user_slot(user).try_acquire_owned().ok()?;
    let wait = Duration::from_secs(QUEUE_WAIT_SECS);
    let serial = tokio::time::timeout(wait, user_lock(user).lock_owned())
        .await
        .ok()?;
    let global = tokio::time::timeout(wait, turn_slot().acquire_owned())
        .await
        .ok()?
        .ok()?;
    Some(TurnGuard {
        _queue: queue,
        _serial: serial,
        _global: global,
    })
}

enum Exit {
    Signal(String),
    Polled(Result<Result<Vec<WeixinMessage>, IlinkError>, tokio::task::JoinError>),
}

fn spawn_poller(
    poller: Arc<AsyncMutex<Poller>>,
    client: Arc<IlinkClient>,
) -> tokio::task::JoinHandle<Result<Vec<WeixinMessage>, IlinkError>> {
    tokio::spawn(async move {
        let mut guard = poller.lock().await;
        guard.next_batch(&client).await
    })
}

/// 退出信号：unix 上等 SIGTERM 或 SIGINT，Windows 上只有 Ctrl+C。
async fn exit_signal() -> String {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut term) = signal(SignalKind::terminate()) else {
            let _ = tokio::signal::ctrl_c().await;
            return "SIGINT".to_string();
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT".to_string(),
            _ = term.recv() => "SIGTERM".to_string(),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "CTRL_C".to_string()
    }
}

/// 旁路入口：白名单**先于**一切解析（与 `route` 同口径），只有确认是 `/stop` 才终止。
async fn stop_bypass_gated(cfg: &BridgeConfig, user: &str, msg: &WeixinMessage) -> Option<String> {
    if cfg.allow_list {
        let Ok(state) = cfg.state.read() else {
            return Some(REPLY_FAILED.to_string());
        };
        if !is_allowed(msg, &state) {
            // 非白名单只在确认是 `/stop` 时回拒，免得给普通消息也回一句。
            return is_stop_text(msg).then(|| REPLY_DENIED.to_string());
        }
    }
    if !is_stop_text(msg) {
        return None;
    }
    Some(match crate::turn::terminate_turn(user, STOP_GRACE).await {
        crate::turn::StopOutcome::NoTask => REPLY_NO_TASK.to_string(),
        crate::turn::StopOutcome::Terminated => REPLY_STOPPED.to_string(),
        crate::turn::StopOutcome::Killed => REPLY_STOP_KILLED.to_string(),
    })
}

/// 不经 `inbound_text`（那会展开 `content=` 引文、超限时截断并写日志）：旁路只做只读判定。
fn is_stop_text(msg: &WeixinMessage) -> bool {
    let text = msg
        .item_list
        .iter()
        .filter_map(|item| item.text_item.as_ref())
        .map(|item| item.text.as_str())
        .collect::<String>();
    matches!(parse_command(text.trim()), Some(Command::Stop))
}

/// 无锁旁路：只认 `/stop`，命中就执行终止并返回回复文案；`None` = 不是 stop，走常规路径。
pub async fn stop_bypass(user: &str, msg: &WeixinMessage) -> Option<String> {
    let text = inbound_text(msg)?;
    if !matches!(parse_command(&text), Some(Command::Stop)) {
        return None;
    }
    Some(match crate::turn::terminate_turn(user, STOP_GRACE).await {
        crate::turn::StopOutcome::NoTask => REPLY_NO_TASK.to_string(),
        crate::turn::StopOutcome::Terminated => REPLY_STOPPED.to_string(),
        crate::turn::StopOutcome::Killed => REPLY_STOP_KILLED.to_string(),
    })
}

/// 每条消息一个任务，槽位在任务内争抢，sender 之间才真并行。
async fn dispatch(
    cfg: &Arc<BridgeConfig>,
    client: &Arc<IlinkClient>,
    messages: Vec<WeixinMessage>,
) {
    let count = messages.len();
    for msg in messages {
        let user = msg.from_user_id.clone().unwrap_or_default();
        let cfg = Arc::clone(cfg);
        let client = Arc::clone(client);
        tokio::spawn(async move {
            // `/stop` 必须在 `acquire_turn` 之前分流：那锁要等当前回合跑完，走常规路径会被排到 180s 后拒掉。
            // 白名单必须在这里先查：旁路跳过了 `handle_message`，不查就等于任何能给 bot 发消息的人都能停别人的回合。
            if let Some(reply) = stop_bypass_gated(&cfg, &user, &msg).await {
                let context = msg.context_token.clone().unwrap_or_default();
                if !user.is_empty() && !context.is_empty() {
                    deliver(&client, &user, &context, &reply).await;
                }
                record(&log_path(), &format!("{user} 命令 Stop：{reply}"));
                return;
            }
            let Some(guard) = acquire_turn(&user).await else {
                let context = msg.context_token.clone().unwrap_or_default();
                if !user.is_empty() && !context.is_empty() {
                    deliver(&client, &user, &context, REPLY_BUSY).await;
                }
                record(&log_path(), &format!("{user} 排队超时，已拒绝"));
                return;
            };
            let _held = guard;
            let mut state = match cfg.state.read() {
                Ok(state) => state,
                Err(err) => {
                    record(&log_path(), &format!("{user} 读 state 失败：{err}"));
                    reject(&client, &msg, &user, "读状态失败").await;
                    return;
                }
            };
            if let Err(err) = handle_message(&cfg, &client, &msg, &mut state).await {
                record(&log_path(), &format!("{user} 处理失败：{err}"));
                reject(&client, &msg, &user, REPLY_FAILED).await;
            }
        });
    }
    record(&log_path(), &format!("本批 {count} 条已派发"));
}

/// 出错时能回就回一句，拿不到 context 时只靠日志。
async fn reject(client: &IlinkClient, msg: &WeixinMessage, user: &str, reason: &str) {
    let context = msg.context_token.as_deref().map(str::trim).unwrap_or("");
    if user.is_empty() || context.is_empty() {
        return;
    }
    deliver(client, user, context, reason).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn tmp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wx-bridge-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn inbound(user: &str, body: Option<&str>) -> WeixinMessage {
        WeixinMessage {
            from_user_id: Some(user.to_string()),
            message_type: Some(1),
            context_token: Some("ctx-1".to_string()),
            item_list: body
                .map(|body| {
                    vec![crate::ilink::MessageItem {
                        item_type: Some(1),
                        text_item: Some(crate::ilink::TextItem {
                            text: body.to_string(),
                        }),
                        ..Default::default()
                    }]
                })
                .unwrap_or_default(),
            ..Default::default()
        }
    }

    fn media_only(user: &str, item_type: i32) -> WeixinMessage {
        let item = crate::ilink::MessageItem {
            item_type: Some(item_type),
            image_item: (item_type == crate::ilink::ITEM_TYPE_IMAGE)
                .then(crate::ilink::ImageItem::default),
            voice_item: (item_type == crate::ilink::ITEM_TYPE_VOICE)
                .then(crate::ilink::VoiceItem::default),
            file_item: (item_type == crate::ilink::ITEM_TYPE_FILE)
                .then(crate::ilink::FileItem::default),
            video_item: (item_type == crate::ilink::ITEM_TYPE_VIDEO)
                .then(crate::ilink::VideoItem::default),
            ..Default::default()
        };
        WeixinMessage {
            from_user_id: Some(user.to_string()),
            message_type: Some(1),
            context_token: Some("ctx-1".to_string()),
            item_list: vec![item],
            ..Default::default()
        }
    }

    fn state_allowing(users: &[&str]) -> State {
        State {
            allowed_users: users.iter().map(|u| u.to_string()).collect(),
            ..State::default()
        }
    }

    fn banner_cfg(dir: &Path, allow_list: bool, allow_shell: bool) -> BridgeConfig {
        BridgeConfig {
            agent_binary: PathBuf::from("/opt/bin/ys-agent"),
            model: None,
            state: StateFile::open(&dir.join("state")).expect("open"),
            allow_list,
            allow_shell,
            config_path: None,
            sessions_dir: dir.join("sessions"),
        }
    }

    /// 启动横幅必须说清开关状态、agent 与日志位置；token 不得出现。
    #[test]
    fn startup_banner_reports_state_and_log_path_without_token() {
        let root = tmp_dir("banner");
        let cfg = banner_cfg(&root, true, true);
        let mut state = state_allowing(&["wxid_a", "wxid_b"]);
        state.bot_token = "bot-token-do-not-leak".to_string();
        state.base_url = "https://h".to_string();
        state.ilink_user_id = "o9cq@im.wechat".to_string();
        state
            .users
            .insert("wxid_a".to_string(), UserState::default());
        let log = cfg.state.dir().join("bridge.log");

        let out = render_startup_banner(&state, &cfg, &log);
        assert!(
            !out.contains("bot-token-do-not-leak"),
            "横幅泄露了 token：{out}"
        );
        assert!(out.contains("已登录"), "应报已登录：{out}");
        assert!(out.contains("https://h"), "应打印 base_url：{out}");
        assert!(
            out.contains("o9cq@im.wechat"),
            "应打印 ilink_user_id：{out}"
        );
        assert!(out.contains("名单 2 人"), "应打印白名单人数：{out}");
        assert!(out.contains("开启校验"), "开了 allow-list 必须说明：{out}");
        assert!(
            out.contains("/shell：开启"),
            "开了 allow-shell 必须说明：{out}"
        );
        assert!(
            out.contains("/opt/bin/ys-agent"),
            "应打印 agent 路径：{out}"
        );
        assert!(out.contains("1 个微信用户"), "应打印会话用户数：{out}");
        assert!(
            out.contains(log.display().to_string().as_str()),
            "应打印日志文件路径：{out}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 未登录时横幅必须指向 login，且不能凭空报「已登录」。
    #[test]
    fn startup_banner_says_unlogged_without_token() {
        let root = tmp_dir("banner-empty");
        let cfg = banner_cfg(&root, false, false);
        let out = render_startup_banner(&State::default(), &cfg, &root.join("bridge.log"));
        assert!(out.contains("未登录"), "空状态应报未登录：{out}");
        assert!(out.contains("login"), "应提示先登录：{out}");
        assert!(out.contains("不校验"), "默认不校验必须说明：{out}");
        assert!(out.contains("/shell：关闭"), "应说明 /shell 关闭：{out}");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 两个渲染白名单的入口必须字字一致 —— 分开写时口径迟早漂移。
    #[test]
    fn allow_list_reply_shapes_both_callers_identically() {
        let names = vec!["wxid_a".to_string(), "wxid_b".to_string()];
        assert_eq!(
            allow_list_reply(&names),
            "白名单：2 人\n  - wxid_a\n  - wxid_b"
        );
        assert_eq!(
            allow_list_reply(&[]),
            "白名单：0 人\n  （名单为空；白名单默认不校验，需要拦截时用 run --allow-list）"
        );
    }

    /// 微信内 `/status` 与 CLI `status` 必须一致：都要列名单、都要说清默认不拦。
    #[test]
    fn status_lists_allow_list_and_flags_opt_in() {
        let state = state_allowing(&["wxid_a", "wxid_b"]);
        let out = render_status(&state, "wxid_a", Path::new("/sessions"));
        assert!(out.contains("白名单：2 人"), "应报人数：{out}");
        assert!(out.contains("  - wxid_a"), "应逐个列出：{out}");
        assert!(out.contains("  - wxid_b"), "应逐个列出：{out}");

        let empty = render_status(&State::default(), "wxid_a", Path::new("/sessions"));
        assert!(
            empty.contains("默认不校验"),
            "空白名单必须说清默认不拦：{empty}"
        );
    }

    #[test]
    fn route_ignores_group_bot_and_empty_text() {
        let state = state_allowing(&["wxid_a"]);

        let mut group = inbound("wxid_a", Some("hi"));
        group.group_id = Some("group-1".to_string());
        assert_eq!(
            route(&group, &state, true),
            Route::Ignore,
            "群聊要先于 message_type 排除"
        );

        let mut peer = inbound("wxid_a", Some("hi"));
        peer.group_id = Some("group-1".to_string());
        peer.message_type = Some(1);
        assert_eq!(
            route(&peer, &state, true),
            Route::Ignore,
            "群内他人发言 type 也是 1"
        );

        let mut bot = inbound("wxid_a", Some("hi"));
        bot.message_type = Some(2);
        assert_eq!(route(&bot, &state, true), Route::Ignore);

        assert_eq!(route(&inbound("wxid_a", None), &state, true), Route::Ignore);
        assert_eq!(
            route(&inbound("wxid_a", Some("   ")), &state, true),
            Route::Ignore
        );
    }

    #[test]
    fn route_denies_when_not_allowlisted() {
        assert_eq!(
            route(&inbound("wxid_a", Some("hi")), &state_allowing(&[]), true),
            Route::Denied
        );
        let state = state_allowing(&["wxid_b"]);
        assert_eq!(
            route(&inbound("wxid_a", Some("hi")), &state, true),
            Route::Denied
        );
    }

    /// 默认不校验：名单为空、甚至名单里有别人，陌生人也照样进。
    #[test]
    fn without_allow_list_everyone_passes() {
        for state in [state_allowing(&[]), state_allowing(&["wxid_b"])] {
            assert_eq!(
                route(&inbound("wxid_a", Some("hi")), &state, false),
                Route::Ask {
                    prompt: "hi".to_string()
                },
                "默认不启用白名单时不得拦截"
            );
            assert_eq!(
                route(&inbound("wxid_a", Some("/cd /tmp")), &state, false),
                Route::Command(Command::Cd(Some("/tmp".to_string()))),
                "命令同样不拦"
            );
        }
    }

    /// 群聊 / Bot 消息 / 空文本在任何开关下都忽略，白名单不改变前置过滤。
    #[test]
    fn ignore_filter_precedes_allow_list() {
        let state = state_allowing(&["wxid_a"]);
        let mut group = inbound("wxid_a", Some("hi"));
        group.group_id = Some("group-1".to_string());
        assert_eq!(route(&group, &state, false), Route::Ignore);

        let mut bot = inbound("wxid_a", Some("hi"));
        bot.message_type = Some(2);
        assert_eq!(route(&bot, &state, false), Route::Ignore);
    }

    #[test]
    fn route_maps_commands() {
        let state = state_allowing(&["wxid_a"]);
        for (raw, command) in [
            ("/new", Command::New),
            ("  /new  ", Command::New),
            ("/reset", Command::Reset),
            ("/status", Command::Status),
            ("/STATUS", Command::Status),
            ("/ping", Command::Ping),
            ("/help", Command::Help),
            ("/pwd", Command::Pwd),
            ("/cd /tmp", Command::Cd(Some("/tmp".to_string()))),
        ] {
            assert_eq!(
                route(&inbound("wxid_a", Some(raw)), &state, true),
                Route::Command(command),
                "{raw}"
            );
        }
    }

    #[test]
    fn parse_command_reads_ping_help_pwd_cd() {
        assert_eq!(parse_command("/ping"), Some(Command::Ping));
        assert_eq!(parse_command("/help"), Some(Command::Help));
        assert_eq!(parse_command("/pwd"), Some(Command::Pwd));
        assert_eq!(
            parse_command("/cd /tmp"),
            Some(Command::Cd(Some("/tmp".to_string())))
        );
        assert_eq!(parse_command("/cd"), Some(Command::Cd(None)));
    }

    /// `/stop` 必须过大小写与空白三态；dispatch 的无锁旁路直接依赖它。
    #[test]
    fn parse_command_reads_stop() {
        assert_eq!(parse_command("/stop"), Some(Command::Stop));
        assert_eq!(parse_command("/STOP"), Some(Command::Stop));
        assert_eq!(parse_command("  /stop  "), Some(Command::Stop));
        assert_eq!(parse_command("/stop now"), Some(Command::Stop));
    }

    /// 无任务时旁路要回「当前无任务」，而不是报错或沉默。
    #[tokio::test]
    async fn stop_bypass_reports_no_task() {
        let user = format!("wxid-stop-{}", std::process::id());
        assert_eq!(
            stop_bypass(&user, &inbound(&user, Some("/stop"))).await,
            Some(REPLY_NO_TASK.to_string())
        );
    }

    /// 普通消息不得被旁路吞掉。
    #[tokio::test]
    async fn stop_bypass_ignores_non_stop() {
        let user = format!("wxid-stop2-{}", std::process::id());
        assert_eq!(stop_bypass(&user, &inbound(&user, Some("hi"))).await, None);
        assert_eq!(
            stop_bypass(&user, &inbound(&user, Some("/status"))).await,
            None
        );
        // 「/stop 后面带参数」仍算 /stop（与 `/cd /tmp` 同口径）；只有粘连成另一个词才不算。
        assert_eq!(
            stop_bypass(&user, &inbound(&user, Some("/stop me"))).await,
            Some(REPLY_NO_TASK.to_string())
        );
        for longer in ["/stopper", "/stop-now"] {
            assert_eq!(
                stop_bypass(&user, &inbound(&user, Some(longer))).await,
                None,
                "{longer} 不是 /stop"
            );
        }
    }

    /// 旁路不得走 `inbound_text`：那会展开引文、超限时截断并写日志。
    #[test]
    fn is_stop_text_does_not_touch_inbound_text() {
        assert!(is_stop_text(&inbound("wxid_a", Some("/stop"))));
        assert!(!is_stop_text(&inbound("wxid_a", Some("/stopper"))));
        assert!(!is_stop_text(&inbound("wxid_a", Some("hi"))));
    }

    /// `/stop` 旁路绕过了 `handle_message`，白名单必须在这里自己查 —— 否则任何能给 bot 发消息的人都能停别人的回合。
    #[tokio::test]
    async fn stop_bypass_respects_allow_list() {
        let root = tmp_dir("stop-gate");
        let file = StateFile::open(&root.join("state")).expect("open");
        let mut state = state_allowing(&["wxid_a"]);
        file.update(|s| *s = std::mem::take(&mut state))
            .expect("写 state");
        let cfg = BridgeConfig {
            agent_binary: PathBuf::from("/nonexistent/agent"),
            model: None,
            state: file,
            allow_list: true,
            allow_shell: false,
            config_path: None,
            sessions_dir: root.join("sessions"),
        };
        let got = stop_bypass_gated(&cfg, "wxid_evil", &inbound("wxid_evil", Some("/stop"))).await;
        assert_eq!(
            got,
            Some(REPLY_DENIED.to_string()),
            "非白名单不得停别人的回合"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 失败补发文案只由纯函数给出 ⇒ 补发必然只一条（调用点不递归）。
    #[test]
    fn failure_notice_only_on_error() {
        assert_eq!(failure_notice(&Ok(1)), None);
        let notice = failure_notice(&Err(crate::ilink::IlinkError::Business {
            ret: Some(-2),
            errcode: None,
            errmsg: "prepare failed".to_string(),
        }))
        .expect("失败应有补发文案");
        assert!(notice.starts_with(REPLY_SEND_FAILED), "{notice}");
        assert!(notice.contains("prepare failed"), "应带原因：{notice}");
    }

    /// `/stop` 必须绕开用户串行锁：锁被占时仍要立刻回，不能等 `QUEUE_WAIT_SECS`。
    #[tokio::test]
    async fn stop_bypass_does_not_wait_for_the_user_lock() {
        let user = format!("wxid-stop3-{}", std::process::id());
        let held = user_lock(&user).lock_owned().await;
        let reply = tokio::time::timeout(
            Duration::from_secs(2),
            stop_bypass(&user, &inbound(&user, Some("/stop"))),
        )
        .await;
        drop(held);
        assert!(reply.is_ok(), "锁被占时 /stop 不得阻塞");
        assert_eq!(reply.unwrap(), Some(REPLY_NO_TASK.to_string()));
    }

    /// 命令不得进 Route::Ask；非白名单一律 Denied（含全部命令）。
    #[test]
    fn new_commands_never_route_to_ask() {
        let allowed = state_allowing(&["wxid_a"]);
        for raw in ["/ping", "/help", "/pwd", "/cd /tmp", "/cd"] {
            match route(&inbound("wxid_a", Some(raw)), &allowed, true) {
                Route::Command(_) => {}
                other => panic!("{raw} 不得进回合，实际 {other:?}"),
            }
            assert_eq!(
                route(&inbound("wxid_a", Some(raw)), &state_allowing(&[]), true),
                Route::Denied,
                "{raw} 对非白名单用户必须拒绝"
            );
        }
    }

    /// 非白名单用户拿不到任何命令的分支差异：/cd 不得成为本机路径探测。
    #[test]
    fn commands_from_non_allowlisted_are_denied() {
        let stranger = state_allowing(&["wxid_b"]);
        for raw in [
            "/new",
            "/reset",
            "/status",
            "/ping",
            "/help",
            "/pwd",
            "/cd /tmp",
            "/cd /nonexistent-path-probe",
            "/cd",
        ] {
            assert_eq!(
                route(&inbound("wxid_a", Some(raw)), &stranger, true),
                Route::Denied,
                "{raw} 来自非白名单用户时必须 Denied"
            );
        }
        for raw in ["/cd /tmp", "/help"] {
            assert_eq!(
                route(
                    &inbound("wxid_a", Some(raw)),
                    &state_allowing(&["wxid_a"]),
                    true
                ),
                Route::Command(parse_command(raw).expect("命令")),
                "白名单用户 {raw} 行为不得变"
            );
        }
    }

    #[test]
    fn help_lists_commands_and_allow_hint() {
        let help = render_help();
        for needle in ["/new", "/cd", "/shell", "allow"] {
            assert!(help.contains(needle), "{needle} 未出现在 {help}");
        }
    }

    /// `/shell` 必须拿整行原文：只取首个 token 会让 `ls -la /tmp` 退化成 `ls`。
    #[test]
    fn shell_takes_the_whole_rest_of_the_line() {
        assert_eq!(
            parse_command("/shell ls -la /tmp"),
            Some(Command::Shell("ls -la /tmp".to_string()))
        );
        assert_eq!(
            parse_command("  /shell   echo a   b  "),
            Some(Command::Shell("echo a   b".to_string())),
            "内部空白必须保留"
        );
        assert_eq!(parse_command("/shell"), Some(Command::Shell(String::new())));
        assert_eq!(
            parse_command("/shell sh -c 'echo hi; exit 3'"),
            Some(Command::Shell("sh -c 'echo hi; exit 3'".to_string()))
        );
    }

    /// 走完整路径：解析 → 开关 → 执行；参数里的空格不能被切碎。
    #[tokio::test]
    async fn shell_runs_whole_line_with_spaces_intact() {
        let root = tmp_dir("shell-on");
        let file = StateFile::open(&root.join("state")).expect("open");
        let cfg = BridgeConfig {
            agent_binary: PathBuf::from("/nonexistent/agent"),
            model: None,
            state: file,
            allow_list: false,
            allow_shell: true,
            config_path: None,
            sessions_dir: root.join("sessions"),
        };
        let command = parse_command("/shell echo a b").expect("命令");
        let Command::Shell(command) = command else {
            panic!("应解析成 Shell");
        };
        let reply = shell_reply(&cfg, &root.to_string_lossy(), &command).await;
        assert!(reply.contains("a b"), "参数被切碎：{reply}");
    }

    /// 未开 `--allow-shell` 时 `/shell` 必须一行命令都不执行。
    #[tokio::test]
    async fn shell_without_switch_never_runs_the_command() {
        let root = tmp_dir("shell-off");
        let marker = root.join("must-not-exist");
        let file = StateFile::open(&root.join("state")).expect("open");
        let cfg = BridgeConfig {
            agent_binary: PathBuf::from("/nonexistent/agent"),
            model: None,
            state: file,
            allow_list: false,
            allow_shell: false,
            config_path: None,
            sessions_dir: root.join("sessions"),
        };
        let command = format!("touch {}", marker.display());
        let reply = shell_reply(&cfg, "/tmp", &command).await;

        assert!(reply.contains("未开启"), "应回未开启文案：{reply}");
        assert!(!marker.exists(), "未开启时不得执行任何命令");
    }

    #[test]
    fn cd_writes_canonical_cwd_to_state() {
        let root = tmp_dir("cd-ok");
        let target = root.join("sub");
        std::fs::create_dir_all(&target).expect("建目标目录");
        let file = StateFile::open(&root.join("state")).expect("open");
        let cfg = BridgeConfig {
            agent_binary: PathBuf::from("/nonexistent/agent"),
            model: None,
            state: file,
            allow_list: true,
            allow_shell: false,
            config_path: None,
            sessions_dir: root.join("sessions"),
        };

        let entry = target.to_string_lossy().to_string();
        let reply = persist_cd(&cfg, "wxid_a", &entry).expect("写 state");
        let canonical = std::fs::canonicalize(&target).expect("canonicalize");
        assert_eq!(reply, canonical.display().to_string());
        let state = cfg.state.read().expect("read");
        let stored = state
            .users
            .get("wxid_a")
            .map(|entry| entry.cwd.clone())
            .unwrap_or_default();
        assert_eq!(stored, canonical.display().to_string(), "/cd 必须写 state");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn cd_to_missing_dir_keeps_state_untouched() {
        let root = tmp_dir("cd-bad");
        let file = StateFile::open(&root.join("state")).expect("open");
        let cfg = BridgeConfig {
            agent_binary: PathBuf::from("/nonexistent/agent"),
            model: None,
            state: file,
            allow_list: true,
            allow_shell: false,
            config_path: None,
            sessions_dir: root.join("sessions"),
        };
        cfg.state
            .update(|state| {
                state.users.entry("wxid_a".to_string()).or_default().cwd = "/tmp".to_string();
            })
            .expect("预置 cwd");

        let missing = root.join("not-there");
        let reply = persist_cd(&cfg, "wxid_a", &missing.to_string_lossy()).expect("不报错");
        assert!(
            reply.contains("失败") || reply.contains("不是目录"),
            "{reply}"
        );
        let state = cfg.state.read().expect("read");
        let stored = state
            .users
            .get("wxid_a")
            .map(|entry| entry.cwd.as_str())
            .unwrap_or("");
        assert_eq!(stored, "/tmp", "/cd 失败不得改 state");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn pwd_falls_back_to_process_cwd() {
        let process = std::env::current_dir().expect("current_dir");
        assert_eq!(render_pwd(""), process.display().to_string());
        assert_eq!(render_pwd("  "), process.display().to_string());
        assert_eq!(render_pwd("/tmp"), "/tmp");
    }

    #[test]
    fn plan_turn_carries_user_cwd() {
        let user = UserState {
            cwd: "/tmp".to_string(),
            ..UserState::default()
        };
        let cfg = BridgeConfig {
            agent_binary: PathBuf::from("/nonexistent/agent"),
            model: None,
            state: StateFile::open(&std::env::temp_dir()).expect("open"),
            allow_list: false,
            allow_shell: false,
            config_path: None,
            sessions_dir: PathBuf::from("/sessions"),
        };
        assert_eq!(
            plan_turn(&cfg, &user, "hi", None).cwd,
            Some(PathBuf::from("/tmp"))
        );
        let fresh = UserState::default();
        assert_eq!(plan_turn(&cfg, &fresh, "hi", None).cwd, None, "空串即未设置");
    }

    #[test]
    fn route_asks_with_trimmed_prompt() {
        let state = state_allowing(&["wxid_a"]);
        assert_eq!(
            route(&inbound("wxid_a", Some("  你好  ")), &state, true),
            Route::Ask {
                prompt: "你好".to_string()
            }
        );
    }

    #[test]
    fn route_ignores_message_without_text_or_media() {
        let state = state_allowing(&["wxid_a"]);
        assert_eq!(route(&inbound("wxid_a", None), &state, true), Route::Ignore);
        assert_eq!(
            route(&inbound("wxid_a", Some("   ")), &state, true),
            Route::Ignore
        );
        // 声明了类型但缺对应字段，等同于无内容
        let broken = WeixinMessage {
            from_user_id: Some("wxid_a".to_string()),
            message_type: Some(1),
            item_list: vec![crate::ilink::MessageItem {
                item_type: Some(crate::ilink::ITEM_TYPE_IMAGE),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(route(&broken, &state, true), Route::Ignore);
    }

    #[test]
    fn route_asks_for_image_only_message() {
        let state = state_allowing(&["wxid_a"]);
        let msg = media_only("wxid_a", crate::ilink::ITEM_TYPE_IMAGE);
        assert_eq!(
            route(&msg, &state, true),
            Route::Ask {
                prompt: String::new()
            },
            "纯图片必须产生回合，不得静默丢弃"
        );
    }

    #[test]
    fn route_asks_for_file_only_message() {
        let state = state_allowing(&["wxid_a"]);
        for item_type in [
            crate::ilink::ITEM_TYPE_FILE,
            crate::ilink::ITEM_TYPE_VIDEO,
            crate::ilink::ITEM_TYPE_VOICE,
        ] {
            let msg = media_only("wxid_a", item_type);
            assert!(
                matches!(route(&msg, &state, true), Route::Ask { .. }),
                "item_type={item_type} 必须产生回合"
            );
        }
    }

    #[test]
    fn route_denied_before_media() {
        let state = state_allowing(&["wxid_b"]);
        assert_eq!(
            route(
                &media_only("wxid_a", crate::ilink::ITEM_TYPE_IMAGE),
                &state,
                true
            ),
            Route::Denied,
            "白名单先于媒体判定"
        );
        assert_eq!(
            route(
                &media_only("wxid_a", crate::ilink::ITEM_TYPE_FILE),
                &state,
                true
            ),
            Route::Denied
        );
    }

    #[test]
    fn plan_turn_resumes_only_when_jsonl_exists() {
        let dir = tmp_dir("plan");
        let present = "1796033672_107300000";
        let missing = "1796033672_107300001";
        std::fs::write(dir.join(format!("{present}.jsonl")), b"{}\n").expect("落盘");

        let with_session = |sid: &str| UserState {
            session_id: sid.to_string(),
            ..UserState::default()
        };
        assert_eq!(
            plan_turn_in(&dir, &with_session(present), "hi", None, None)
                .session_id
                .as_deref(),
            Some(present),
            "第二句必须续上"
        );
        assert_eq!(
            plan_turn_in(&dir, &with_session(missing), "hi", None, None).session_id,
            None
        );
        assert_eq!(
            plan_turn_in(&dir, &with_session(""), "hi", None, None).session_id,
            None,
            "/new 之后不续"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn new_then_old_turn_is_discarded() {
        let mut user = UserState {
            session_id: "1796033672_107300000".to_string(),
            generation: 3,
            ..UserState::default()
        };
        let stale = TurnOutcome {
            text: "旧回合的答复".to_string(),
            usage: Default::default(),
            rounds: 1,
            stop: TurnStop::Completed,
            r#gen: user.generation,
        };

        apply_command(&mut user, Command::New, 1_700_000_000);

        assert!(user.session_id.is_empty(), "/new 必须清空 session_id");
        assert!(user.generation > 3, "generation 必须推进");
        assert!(
            !turn_is_current(&stale, user.generation),
            "/new 之后旧回合必须丢弃，否则第二句会续到已废弃的会话"
        );
        assert!(turn_is_current(
            &TurnOutcome {
                r#gen: user.generation,
                ..stale
            },
            user.generation
        ));
    }

    #[test]
    fn reset_clears_session_and_bumps_generation() {
        let mut user = UserState {
            session_id: "1796033672_107300000".to_string(),
            generation: 7,
            ..UserState::default()
        };
        apply_command(&mut user, Command::Reset, 42);
        assert_eq!(user.generation, 8);
        assert!(user.session_id.is_empty());
        assert_eq!(user.updated_at, 42);
    }

    /// 卡住的 agent 必须在 limit 内被剪断，否则它一直占着回合槽。
    // 夹具用 `sh` + `chmod` 造慢脚本，Windows 上无 sh。
    #[cfg(unix)]
    #[tokio::test]
    async fn ping_times_out_instead_of_hanging() {
        let script = slow_agent();
        let started = std::time::Instant::now();
        let reply = ping_with_timeout(&script, Duration::from_millis(50)).await;
        let elapsed = started.elapsed();
        assert!(reply.contains("超时"), "永睡脚本应回超时文案，实际 {reply}");
        assert!(
            elapsed < Duration::from_secs(2),
            "超时没生效，用了 {elapsed:?}"
        );
    }

    /// 二进制不存在时早于 limit 返回，不许直接判超时。
    #[tokio::test]
    async fn ping_reports_missing_binary() {
        let reply = ping_with_timeout(Path::new("/nonexistent/ys-agent"), PING_TIMEOUT).await;
        assert!(reply.starts_with(REPLY_AGENT_DOWN), "{reply}");
        assert!(!reply.contains("超时"), "{reply}");
    }

    /// 由子进程写并 chmod：本进程持着可写 fd 时，别的线程 fork 会把 fd 继承下去，exec 撞 ETXTBSY。
    // 同上：`sh` 造脚本。
    #[cfg(unix)]
    fn slow_agent() -> PathBuf {
        use std::io::Write as _;
        let dir = tmp_dir("ping-slow");
        let script = dir.join("slow-agent");
        let mut child = std::process::Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&script)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("起写文件进程");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(b"#!/bin/sh\nsleep 30\n")
            .expect("写脚本");
        assert!(child.wait().expect("等写文件进程").success(), "写脚本失败");
        script
    }

    #[test]
    fn quote_hint_extracts_first_segment_text() {
        assert_eq!(
            quote_hint("content=wxid_peer,原话,2,[[wxid_me,我的输入"),
            Some("wxid_peer：原话".to_string())
        );
        assert_eq!(quote_hint("普通文本"), None);
        assert_eq!(quote_hint("content="), None);
    }

    #[test]
    fn inbound_text_truncates_over_limit() {
        let long = "x".repeat(MAX_INBOUND_BYTES + 64);
        let log = tmp_dir("inbound-truncate").join("bridge.log");
        let out = truncate_inbound_to(&long, &log);
        assert!(
            out.len() <= MAX_INBOUND_BYTES,
            "截断后仍越界：{}",
            out.len()
        );
        assert!(!out.is_empty());
        let logged = std::fs::read_to_string(&log).expect("截断必须留日志");
        assert!(logged.contains("入站超限"), "日志缺记录：{logged}");
    }

    #[test]
    fn per_user_queue_is_bounded() {
        let slot = user_slot("wxid_queue_probe");
        let mut held = Vec::new();
        for index in 0..PER_USER_QUEUE {
            let acquired = slot.clone().try_acquire_owned();
            held.push(acquired.unwrap_or_else(|_| panic!("第 {index} 个应拿到")));
        }
        assert!(
            slot.clone().try_acquire_owned().is_err(),
            "超出 QUEUE_DEPTH 应被拒绝"
        );
        drop(held);
        assert!(slot.clone().try_acquire_owned().is_ok(), "释放后额度应回来");
    }

    #[tokio::test]
    async fn per_user_turns_are_serial() {
        let lock = user_lock("wxid_serial_probe");
        let first = lock.clone().lock_owned().await;
        let blocked =
            tokio::time::timeout(Duration::from_millis(50), lock.clone().lock_owned()).await;
        assert!(blocked.is_err(), "同一 sender 的第二个回合应被挡住");
        drop(first);
        tokio::time::timeout(Duration::from_secs(2), lock.lock_owned())
            .await
            .expect("释放后应能拿到");
    }
}
