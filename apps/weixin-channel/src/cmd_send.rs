//! `send` 子命令：把本地文件上传到微信 CDN 并推给目标用户。

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use base64::Engine as _;

use crate::config;
use crate::ilink::{
    CDNMedia, FileItem, ITEM_TYPE_FILE, ITEM_TYPE_IMAGE, ITEM_TYPE_VIDEO, IlinkClient, ImageItem,
    MessageItem, UPLOAD_TYPE_FILE, UPLOAD_TYPE_IMAGE, UPLOAD_TYPE_VIDEO, VideoItem, WeixinMessage,
};
use crate::media::cdn::{self, UploadedInfo};
use crate::media::mime::{self, MediaKind};
use crate::media::store;
use crate::state::{State, StateFile};

const USAGE: &str = "用法: ys-weixin-channel send <路径> [--text 说明] [--send-to <wxid>] [--config <path>]";
/// message_type：2 = BOT。
const MSG_TYPE_BOT: i32 = 2;
/// message_state：2 = FINISH。
const MSG_STATE_FINISH: i32 = 2;
/// encrypt_type：1 = 打包缩略图/中图等信息。
const ENCRYPT_TYPE_PACKED: i32 = 1;

#[derive(Debug)]
struct Parsed {
    path: PathBuf,
    text: Option<String>,
    /// 指定目标用户（须在白名单内）；缺省取最近活跃的用户。
    send_to: Option<String>,
    /// `--config <path>`：与 agent 同一个配置文件（派生状态目录）。
    config: Option<PathBuf>,
}

pub fn run(args: &[String]) -> ExitCode {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Some(cfg) = parsed.config.as_deref() {
        match config::resolve_paths(Some(cfg)) {
            Ok(resolved) => config::set_state_dir(resolved.state_dir),
            Err(err) => {
                eprintln!("错误: {err}");
                return ExitCode::from(1);
            }
        }
    }
    let state = match load_state(&config::state_dir()) {
        Ok(state) => state,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(1);
        }
    };
    if state.bot_token.trim().is_empty() || state.base_url.trim().is_empty() {
        eprintln!("错误: 还没登录，先跑 ys-weixin-channel login");
        return ExitCode::from(1);
    }
    let Some(runtime) = crate::runtime() else {
        return ExitCode::from(1);
    };
    let target = match pick_target(&state, parsed.send_to.as_deref()) {
        Ok(target) => target,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(1);
        }
    };
    let client = IlinkClient::new(state.base_url.clone()).with_token(state.bot_token.clone());
    match runtime.block_on(send_path(
        &client,
        &state,
        &target,
        &parsed.path,
        parsed.text.as_deref(),
    )) {
        Ok(()) => {
            println!("已发送 {}", parsed.path.display());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("错误: {err}");
            ExitCode::from(1)
        }
    }
}

fn load_state(dir: &Path) -> Result<State, crate::state::StateError> {
    let file = StateFile::open_shared(dir)?;
    file.read()
}

fn parse_args(args: &[String]) -> Result<Parsed, String> {
    let mut path: Option<PathBuf> = None;
    let mut text: Option<String> = None;
    let mut send_to: Option<String> = None;
    let mut config: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--text" => {
                let value = iter.next().ok_or_else(|| "--text 缺少取值".to_string())?;
                text = Some(value.clone());
            }
            other if other.starts_with("--text=") => {
                text = Some(other["--text=".len()..].to_string());
            }
            "--send-to" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--send-to 缺少取值".to_string())?;
                send_to = Some(value.clone());
            }
            "--config" => {
                let value = iter.next().ok_or_else(|| "--config 缺少取值".to_string())?;
                config = Some(PathBuf::from(value));
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("未知选项：{other}"));
            }
            other => {
                if path.is_some() {
                    return Err(format!("多余的参数：{other}"));
                }
                path = Some(PathBuf::from(other));
            }
        }
    }
    let path = path.ok_or_else(|| "缺少 <路径>".to_string())?;
    Ok(Parsed {
        path,
        text,
        send_to,
        config,
    })
}

async fn send_path(
    client: &IlinkClient,
    state: &State,
    to: &str,
    path: &Path,
    text: Option<&str>,
) -> Result<(), String> {
    let context = state
        .users
        .get(to)
        .map(|entry| entry.context_token.clone())
        .unwrap_or_default();
    let root = allow_root(state, to)?;
    let target = check_target(&root, path)?;
    let kind = mime::kind_from_path(&target);
    let info = cdn::upload(
        client,
        &target,
        to,
        media_type_for_kind(kind),
        store::limit_for(kind),
    )
    .await
    .map_err(|err| format!("上传失败：{err}"))?;
    if let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) {
        crate::outbound::send_text(client, to, &context, text, config::MAX_GRAPHEMES)
            .await
            .map_err(|err| format!("发送说明失败：{err}"))?;
    }
    let raw = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let msg = message_for(to, &context, kind, &info, &store::sanitize_name(raw));
    client
        .send_message(&msg)
        .await
        .map_err(|err| format!("发送消息失败：{err}"))
}

/// 目标已在允许根内 ⇒ Ok；否则 Err 带原因。双方都应是已 canonicalize 的路径。
pub fn ensure_within_root(root: &Path, target: &Path) -> Result<(), String> {
    if target.starts_with(root) {
        return Ok(());
    }
    Err(format!(
        "{} 不在允许目录 {} 内",
        target.display(),
        root.display()
    ))
}

/// canonicalize 后再比对：`..` 与指向根外的符号链接都先落地。
fn check_target(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let target = std::fs::canonicalize(path)
        .map_err(|err| format!("路径不可用：{}（{err}）", path.display()))?;
    ensure_within_root(root, &target)?;
    Ok(target)
}

/// 显式指定的目标必须在白名单里；否则取最近活跃的用户。
fn pick_target(state: &State, requested: Option<&str>) -> Result<String, String> {
    if let Some(name) = requested.map(str::trim).filter(|name| !name.is_empty()) {
        if !state.allowed_users.iter().any(|allowed| allowed == name) {
            return Err(format!("{name} 不在白名单里，先用 allow 加人"));
        }
        return Ok(name.to_string());
    }
    state
        .users
        .iter()
        .max_by_key(|(_, entry)| entry.updated_at)
        .map(|(name, _)| name.clone())
        .ok_or_else(|| "没有可发送的目标用户（先让用户给 bot 发一条消息）".to_string())
}

/// 允许根 = 用户的 cwd（空串 ⇒ 进程 cwd），`persist_cd` 存的就是规范绝对路径。
fn allow_root(state: &State, user: &str) -> Result<PathBuf, String> {
    let stored = state
        .users
        .get(user)
        .map(|entry| entry.cwd.trim())
        .unwrap_or("");
    let base = if stored.is_empty() {
        std::env::current_dir().map_err(|err| format!("取当前目录失败：{err}"))?
    } else {
        PathBuf::from(stored)
    };
    std::fs::canonicalize(&base)
        .map_err(|err| format!("允许目录不可用：{}（{err}）", base.display()))
}

fn media_type_for_kind(kind: MediaKind) -> i32 {
    match kind {
        MediaKind::Image => UPLOAD_TYPE_IMAGE,
        MediaKind::Video => UPLOAD_TYPE_VIDEO,
        MediaKind::File => UPLOAD_TYPE_FILE,
    }
}

/// `aes_key` 是 hex 字符串的 base64，与入站 `parse_aes_key` 的 hex 分支对应。
fn cdn_media(info: &UploadedInfo) -> CDNMedia {
    CDNMedia {
        encrypt_query_param: Some(info.download_param.clone()),
        aes_key: Some(
            base64::engine::general_purpose::STANDARD.encode(info.aes_key_hex.as_bytes()),
        ),
        encrypt_type: Some(ENCRYPT_TYPE_PACKED),
        full_url: None,
    }
}

fn message_for(
    to: &str,
    context: &str,
    kind: MediaKind,
    info: &UploadedInfo,
    name: &str,
) -> WeixinMessage {
    let media = Some(cdn_media(info));
    let item = match kind {
        MediaKind::Image => MessageItem {
            item_type: Some(ITEM_TYPE_IMAGE),
            image_item: Some(ImageItem {
                media,
                mid_size: Some(info.cipher_size),
                ..ImageItem::default()
            }),
            ..MessageItem::default()
        },
        MediaKind::Video => MessageItem {
            item_type: Some(ITEM_TYPE_VIDEO),
            video_item: Some(VideoItem {
                media,
                video_size: Some(info.cipher_size),
                ..VideoItem::default()
            }),
            ..MessageItem::default()
        },
        MediaKind::File => MessageItem {
            item_type: Some(ITEM_TYPE_FILE),
            file_item: Some(FileItem {
                media,
                file_name: Some(name.to_string()),
                len: Some(info.file_size.to_string()),
                ..FileItem::default()
            }),
            ..MessageItem::default()
        },
    };
    WeixinMessage {
        to_user_id: Some(to.to_string()),
        context_token: Some(context.to_string()),
        message_type: Some(MSG_TYPE_BOT),
        message_state: Some(MSG_STATE_FINISH),
        item_list: vec![item],
        ..WeixinMessage::default()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::state::UserState;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("wx-send-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("建临时目录");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn info() -> UploadedInfo {
        UploadedInfo {
            download_param: "param-abc".to_string(),
            aes_key_hex: "0a1b2c3d4e5f60718293a4b5c6d7e8f9".to_string(),
            file_size: 100,
            cipher_size: 112,
        }
    }

    fn body_of(msg: &WeixinMessage) -> serde_json::Value {
        serde_json::to_value(msg).expect("消息可序列化")
    }

    #[test]
    fn ensure_within_root_accepts_child() {
        assert!(ensure_within_root(Path::new("/a/b"), Path::new("/a/b/c")).is_ok());
    }

    /// U6：`--send-to` / `--config` 由旗标解析（不再读 env）。
    #[test]
    fn parse_args_accepts_send_to_and_config_flags() {
        let parsed = parse_args(
            &["/tmp/a.txt", "--text", "说明", "--send-to", "wxid_a", "--config", "/tmp/c.toml"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
        )
        .expect("合法");
        assert_eq!(parsed.path, PathBuf::from("/tmp/a.txt"));
        assert_eq!(parsed.text.as_deref(), Some("说明"));
        assert_eq!(parsed.send_to.as_deref(), Some("wxid_a"));
        assert_eq!(parsed.config, Some(PathBuf::from("/tmp/c.toml")));

        // 缺值报错；未知选项报错。
        let err = parse_args(&["/tmp/a.txt".to_string(), "--send-to".to_string()]).unwrap_err();
        assert!(err.contains("--send-to"), "{err}");
        let err = parse_args(&["/tmp/a.txt".to_string(), "--nope".to_string()]).unwrap_err();
        assert!(err.contains("--nope"), "{err}");
    }

    #[test]
    fn ensure_within_root_accepts_root_itself() {
        assert!(ensure_within_root(Path::new("/a/b"), Path::new("/a/b")).is_ok());
    }

    #[test]
    fn ensure_within_root_rejects_prefix_trap() {
        let err = ensure_within_root(Path::new("/a/project"), Path::new("/a/project-evil"))
            .expect_err("字符串前缀命中不算在根内");
        assert!(err.contains("/a/project-evil"), "{err}");
    }

    #[test]
    fn ensure_within_root_rejects_parent_escape() {
        assert!(ensure_within_root(Path::new("/a/b"), Path::new("/a")).is_err());

        // 带 `..` 的真实路径必须先 canonicalize，否则分量比较会被骗过。
        let tmp = TempDir::new("parent");
        let root = tmp.path().join("a/b");
        let outside = tmp.path().join("a/outside");
        std::fs::create_dir_all(&root).expect("建根");
        std::fs::create_dir_all(&outside).expect("建根外目录");
        std::fs::write(outside.join("secret.txt"), b"x").expect("写文件");
        let escaping = root.join("../../../a/outside/secret.txt");
        assert!(
            check_target(&root, &escaping).is_err(),
            "`..` 逃逸必须在 canonicalize 后被拦"
        );
        assert!(check_target(&root, &root.join("../outside/secret.txt")).is_err());
    }

    #[test]
    fn ensure_within_root_rejects_unrelated() {
        assert!(ensure_within_root(Path::new("/a/b"), Path::new("/etc/passwd")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_within_root_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("symlink");
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).expect("建根");
        std::fs::create_dir_all(&outside).expect("建根外目录");
        std::fs::write(outside.join("passwd"), b"root:x:0:0").expect("写文件");
        let link = root.join("link");
        symlink(&outside, &link).expect("建符号链接");

        assert!(
            check_target(&root, &link.join("passwd")).is_err(),
            "根内链接指向根外必须在 canonicalize 后拦住"
        );
        assert!(check_target(&root, &link).is_err(), "链接自身也指向根外");
    }

    #[test]
    fn pick_target_prefers_env() {
        let mut state = State {
            allowed_users: vec!["wxid_a".to_string(), "wxid_b".to_string()],
            ..State::default()
        };
        state.users.insert(
            "wxid_a".to_string(),
            UserState {
                updated_at: 10,
                ..UserState::default()
            },
        );
        state.users.insert(
            "wxid_b".to_string(),
            UserState {
                updated_at: 99,
                ..UserState::default()
            },
        );

        assert_eq!(
            pick_target(&state, Some("wxid_a")).expect("显式指定的人在白名单里"),
            "wxid_a",
            "--send-to 必须压过 updated_at"
        );
    }

    #[test]
    fn pick_target_falls_back_to_most_recent() {
        let mut state = State::default();
        state.users.insert(
            "wxid_old".to_string(),
            UserState {
                updated_at: 10,
                ..UserState::default()
            },
        );
        state.users.insert(
            "wxid_new".to_string(),
            UserState {
                updated_at: 20,
                ..UserState::default()
            },
        );
        assert_eq!(pick_target(&state, None).expect("取最近活跃"), "wxid_new");
        assert_eq!(
            pick_target(&state, Some("   ")).expect("空白 env 视为未设"),
            "wxid_new"
        );
    }

    #[test]
    fn pick_target_rejects_non_allowed() {
        let mut state = State {
            allowed_users: vec!["wxid_a".to_string()],
            ..State::default()
        };
        state.users.insert(
            "wxid_b".to_string(),
            UserState {
                updated_at: 20,
                ..UserState::default()
            },
        );
        let err = pick_target(&state, Some("wxid_b")).expect_err("不在白名单必须拒");
        assert!(err.contains("wxid_b"), "{err}");
    }

    #[test]
    fn pick_target_errors_when_no_users() {
        let err = pick_target(&State::default(), None).expect_err("空 users 必须报错");
        assert!(err.contains("没有可发送的目标用户"), "{err}");
    }

    #[test]
    fn media_type_for_kind_maps_upload_types() {
        assert_eq!(media_type_for_kind(MediaKind::Image), 1);
        assert_eq!(media_type_for_kind(MediaKind::Video), 2);
        assert_eq!(media_type_for_kind(MediaKind::File), 3);
        assert_eq!(media_type_for_kind(MediaKind::Image), UPLOAD_TYPE_IMAGE);
        assert_eq!(media_type_for_kind(MediaKind::Video), UPLOAD_TYPE_VIDEO);
        assert_eq!(media_type_for_kind(MediaKind::File), UPLOAD_TYPE_FILE);
    }

    #[test]
    fn build_image_message_fields() {
        let msg = message_for("wxid_a", "ctx-1", MediaKind::Image, &info(), "a.png");
        let value = body_of(&msg);
        assert_eq!(value["to_user_id"], "wxid_a");
        assert_eq!(value["context_token"], "ctx-1");
        assert_eq!(value["message_type"], 2);
        assert_eq!(value["message_state"], 2);
        let item = &value["item_list"][0];
        assert_eq!(item["type"], ITEM_TYPE_IMAGE);
        assert_eq!(
            item["image_item"]["media"]["encrypt_query_param"],
            "param-abc"
        );
        assert_eq!(item["image_item"]["media"]["encrypt_type"], 1);
        assert_eq!(
            item["image_item"]["media"]["aes_key"],
            base64::engine::general_purpose::STANDARD.encode("0a1b2c3d4e5f60718293a4b5c6d7e8f9"),
            "aes_key 是 hex 字符串的 base64"
        );
        assert_eq!(
            item["image_item"]["mid_size"], 112,
            "mid_size 是密文大小，不是明文"
        );
    }

    #[test]
    fn build_file_message_fields() {
        let msg = message_for("wxid_a", "ctx-1", MediaKind::File, &info(), "report.pdf");
        let value = body_of(&msg);
        let item = &value["item_list"][0];
        assert_eq!(item["type"], ITEM_TYPE_FILE);
        assert_eq!(item["file_item"]["file_name"], "report.pdf");
        assert_eq!(item["file_item"]["len"], "100", "len 是明文大小的字符串");
        assert!(
            item["file_item"]["len"].is_string(),
            "len 必须是 JSON 字符串：{}",
            item["file_item"]["len"]
        );
        assert_eq!(item["file_item"]["media"]["encrypt_type"], 1);
        assert_eq!(
            item["file_item"]["media"]["encrypt_query_param"],
            "param-abc"
        );
    }

    #[test]
    fn build_video_message_fields() {
        let msg = message_for("wxid_a", "ctx-1", MediaKind::Video, &info(), "a.mp4");
        let value = body_of(&msg);
        let item = &value["item_list"][0];
        assert_eq!(item["type"], ITEM_TYPE_VIDEO);
        assert_eq!(
            item["video_item"]["video_size"], 112,
            "video_size 是密文大小"
        );
        assert_eq!(item["video_item"]["media"]["encrypt_type"], 1);
    }

    #[test]
    fn send_does_not_block_when_run_holds_lock() {
        let dir = TempDir::new("lock");
        let running = StateFile::open(dir.path()).expect("run 持排他锁");
        running
            .write(&State {
                bot_token: "tok".to_string(),
                ..State::default()
            })
            .expect("写入");

        let state = load_state(dir.path()).expect("run 跑着时 send 必须能读状态");
        assert_eq!(state.bot_token, "tok");
        drop(running);
    }

    #[derive(Clone)]
    struct Req {
        method: String,
        path: String,
        body: Vec<u8>,
    }

    struct Reply {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: Vec<u8>,
    }

    impl Reply {
        fn ok(body: Vec<u8>) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body,
            }
        }

        fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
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
                    let req = Req { method, path, body };
                    recorded.lock().expect("mock 记录锁").push(req.clone());
                    respond(&mut stream, &handle(&req, &origin));
                }
            });
            Self { base, log }
        }

        fn requests(&self) -> Vec<Req> {
            self.log.lock().expect("mock 记录锁").clone()
        }

        fn hits(&self) -> usize {
            self.requests().len()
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

    fn respond(stream: &mut TcpStream, reply: &Reply) {
        let mut head = format!(
            "HTTP/1.1 {} OK\r\nConnection: close\r\nContent-Length: {}\r\n",
            reply.status,
            reply.body.len()
        );
        for (name, value) in &reply.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&reply.body);
        let _ = stream.flush();
    }

    fn send_mock() -> Mock {
        Mock::start(|req, origin| {
            if req.path.starts_with("/ilink/bot/getuploadurl") {
                Reply::ok(
                    format!(r#"{{"ret":0,"upload_full_url":"{origin}/upload"}}"#).into_bytes(),
                )
            } else if req.path.starts_with("/upload") {
                Reply::ok(Vec::new()).header("x-encrypted-param", "param-abc")
            } else {
                Reply::ok(b"{\"ret\":0}".to_vec())
            }
        })
    }

    fn state_for(base: &str, cwd: &Path) -> State {
        let mut state = State {
            bot_token: "tok".to_string(),
            base_url: base.to_string(),
            ..State::default()
        };
        state.allowed_users = vec!["wxid_a".to_string()];
        state.users.insert(
            "wxid_a".to_string(),
            UserState {
                context_token: "ctx-1".to_string(),
                updated_at: 1,
                cwd: cwd.display().to_string(),
                ..UserState::default()
            },
        );
        state
    }

    #[tokio::test]
    async fn send_uploads_then_sends_message() {
        let mock = send_mock();
        let dir = TempDir::new("e2e");
        let path = dir.path().join("a.png");
        std::fs::write(&path, vec![7u8; 100]).expect("写样本文件");
        let state = state_for(&mock.base, dir.path());
        let client = crate::ilink::test_client(mock.base.clone()).with_token("tok");

        let target = pick_target(&state, Some("wxid_a")).expect("显式指定的人在白名单里");
        send_path(&client, &state, &target, &path, None)
            .await
            .expect("上传并发送成功");

        let reqs = mock.requests();
        assert_eq!(reqs.len(), 3, "getuploadurl + 上传 + sendmessage");
        assert!(reqs[0].path.starts_with("/ilink/bot/getuploadurl"));
        assert_eq!(reqs[1].method, "POST");
        assert_eq!(reqs[1].body.len(), 112, "上传的是密文");

        let body: serde_json::Value =
            serde_json::from_slice(&reqs[2].body).expect("sendmessage 请求体是 JSON");
        let msg = &body["msg"];
        assert_eq!(msg["to_user_id"], "wxid_a");
        assert_eq!(msg["context_token"], "ctx-1");
        assert_eq!(msg["message_type"], 2);
        assert_eq!(msg["message_state"], 2);
        let item = &msg["item_list"][0];
        assert_eq!(item["type"], ITEM_TYPE_IMAGE);
        assert_eq!(
            item["image_item"]["media"]["encrypt_query_param"],
            "param-abc"
        );
        assert_eq!(item["image_item"]["mid_size"], 112);
        let aes_key = item["image_item"]["media"]["aes_key"]
            .as_str()
            .expect("aes_key 是字符串");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(aes_key)
            .expect("aes_key 可 base64 解码");
        assert_eq!(decoded.len(), 32, "解出的是 hex 字符串的 ASCII");
        assert!(decoded.iter().all(|b| b.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn send_rejects_path_outside_root() {
        let mock = send_mock();
        let root = TempDir::new("inside");
        let outside = TempDir::new("outside");
        let path = outside.path().join("secret.txt");
        std::fs::write(&path, b"secret").expect("写越界文件");
        let state = state_for(&mock.base, root.path());
        let client = crate::ilink::test_client(mock.base.clone()).with_token("tok");

        let target = pick_target(&state, Some("wxid_a")).expect("白名单内");
        let err = send_path(&client, &state, &target, &path, None)
            .await
            .expect_err("越界路径必须拒");
        assert!(err.contains("不在允许目录"), "{err}");
        assert_eq!(mock.hits(), 0, "越界时不得发出任何请求");
    }
}
