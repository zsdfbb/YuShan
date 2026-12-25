//! 媒体收发：AES、CDN、落盘、MIME。

pub mod aes;
pub mod cdn;
pub mod heic;
pub mod mime;
pub mod store;

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::ilink::{CDNMedia, FileItem, ImageItem, MessageItem, VideoItem, VoiceItem};
use crate::ilink::{ITEM_TYPE_FILE, ITEM_TYPE_IMAGE, ITEM_TYPE_VIDEO, ITEM_TYPE_VOICE};

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("媒体加解密失败：{0}")]
    Crypto(String),
    #[error("aes_key 非法：{0}")]
    AesKey(String),
    #[error("媒体 IO 失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("媒体过大：{0} 字节，上限 {1} 字节")]
    TooLarge(u64, u64),
    #[error("媒体传输失败：{0}")]
    Transport(String),
}

/// 一条入站消息里的媒体摘要：落盘路径 + 给模型看的说明。
#[derive(Debug, Default)]
pub struct InboundMedia {
    pub notes: Vec<String>,
}

/// 密钥来源：图片 `aeskey` 是 hex，其余是 base64。
enum AesKey<'a> {
    None,
    Hex(&'a str),
    Base64(&'a str),
}

/// 下载并解密入站媒体，逐条产出给模型看的说明；单条失败不中断。
pub async fn download_inbound(
    http: &reqwest::Client,
    items: &[MessageItem],
    state_dir: &Path,
    limit: u64,
) -> Result<InboundMedia, MediaError> {
    let dir = store::media_dir(state_dir);
    let mut notes = Vec::new();
    for item in items {
        match item.item_type {
            Some(ITEM_TYPE_IMAGE) => {
                if let Some(img) = item.image_item.as_ref() {
                    notes.push(image_note(http, img, &dir, limit).await);
                }
            }
            Some(ITEM_TYPE_VOICE) => {
                if let Some(voice) = item.voice_item.as_ref() {
                    notes.push(voice_note(voice));
                }
            }
            Some(ITEM_TYPE_FILE) => {
                if let Some(file) = item.file_item.as_ref() {
                    notes.push(file_note(http, file, &dir, limit).await);
                }
            }
            Some(ITEM_TYPE_VIDEO) => {
                if let Some(video) = item.video_item.as_ref() {
                    notes.push(video_note(http, video, &dir, limit).await);
                }
            }
            _ => {}
        }
    }
    Ok(InboundMedia { notes })
}

async fn image_note(http: &reqwest::Client, img: &ImageItem, dir: &Path, limit: u64) -> String {
    const LABEL: &str = "图片";
    let Some(media) = img.media.as_ref() else {
        return fail_note(LABEL, &MediaError::Transport("消息缺少媒体引用".into()));
    };
    // 原图 `aeskey` 是 hex，优先于 `media.aes_key` 的 base64。
    let key = match non_empty(img.aeskey.as_deref()) {
        Some(hex) => AesKey::Hex(hex),
        None => match non_empty(media.aes_key.as_deref()) {
            Some(base64) => AesKey::Base64(base64),
            None => AesKey::None,
        },
    };
    let bytes = match fetch(http, media, key, limit).await {
        Ok(bytes) => bytes,
        Err(err) => return fail_note(LABEL, &err),
    };
    let (bytes, converted) = if heic::is_heic(&bytes) {
        match tokio::task::spawn_blocking(move || heic::to_jpeg(&bytes)).await {
            Ok(Ok(jpeg)) => (jpeg, true),
            Ok(Err(e)) => {
                return fail_note(LABEL, &MediaError::Transport(format!("HEIC 转码失败：{e}")));
            }
            Err(e) => {
                return fail_note(
                    LABEL,
                    &MediaError::Transport(format!("HEIC 转码任务失败：{e}")),
                );
            }
        }
    } else {
        (bytes, false)
    };
    let kind = mime::detect_image_mime(&bytes);
    let path = store::unique_path(dir, &format!("image.{}", image_ext(kind)));
    if let Err(err) = tokio::fs::write(&path, &bytes).await {
        return fail_note(LABEL, &MediaError::Io(err));
    }
    let mut note = format!("[{LABEL}] {}（{kind}）", path.display());
    if converted {
        note.push_str("，由 HEIC 转换");
    }
    if kind == "application/octet-stream" {
        note.push_str("，格式不受支持");
    }
    note
}

fn voice_note(voice: &VoiceItem) -> String {
    match non_empty(voice.text.as_deref()) {
        Some(text) => format!("[语音] {text}"),
        None => "[语音] 无法转写".to_string(),
    }
}

async fn file_note(http: &reqwest::Client, file: &FileItem, dir: &Path, limit: u64) -> String {
    const LABEL: &str = "文件";
    let name = store::sanitize_name(file.file_name.as_deref().unwrap_or("file"));
    match fetch_save(http, file.media.as_ref(), name.as_str(), dir, limit).await {
        Ok((path, len)) => format!("[{LABEL}] {}（{len} 字节）", path.display()),
        Err(err) => fail_note(LABEL, &err),
    }
}

async fn video_note(http: &reqwest::Client, video: &VideoItem, dir: &Path, limit: u64) -> String {
    const LABEL: &str = "视频";
    match fetch_save(http, video.media.as_ref(), "video.mp4", dir, limit).await {
        Ok((path, len)) => format!("[{LABEL}] {}（{len} 字节）", path.display()),
        Err(err) => fail_note(LABEL, &err),
    }
}

async fn fetch_save(
    http: &reqwest::Client,
    media: Option<&CDNMedia>,
    name: &str,
    dir: &Path,
    limit: u64,
) -> Result<(PathBuf, usize), MediaError> {
    let media = media.ok_or_else(|| MediaError::Transport("消息缺少媒体引用".into()))?;
    let key = match non_empty(media.aes_key.as_deref()) {
        Some(base64) => AesKey::Base64(base64),
        None => AesKey::None,
    };
    let bytes = fetch(http, media, key, limit).await?;
    let path = store::unique_path(dir, name);
    tokio::fs::write(&path, &bytes).await?;
    Ok((path, bytes.len()))
}

async fn fetch(
    http: &reqwest::Client,
    media: &CDNMedia,
    key: AesKey<'_>,
    limit: u64,
) -> Result<Vec<u8>, MediaError> {
    match key {
        AesKey::Base64(encoded) => cdn::download(http, media, Some(encoded), limit).await,
        AesKey::None => cdn::download(http, media, None, limit).await,
        AesKey::Hex(hex) => {
            let key = aes::parse_hex_key(hex)?;
            let cipher = cdn::download(http, media, None, limit).await?;
            let plain = aes::decrypt_ecb(&cipher, &key)?;
            if plain.len() as u64 > limit {
                return Err(MediaError::TooLarge(plain.len() as u64, limit));
            }
            Ok(plain)
        }
    }
}

fn fail_note(label: &str, err: &MediaError) -> String {
    match err {
        MediaError::TooLarge(size, limit) => {
            format!("[{label}] 过大（{size} 字节，上限 {limit} 字节）")
        }
        other => format!("[{label}] 下载失败：{other}"),
    }
}

fn image_ext(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        _ => "bin",
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use base64::Engine as _;

    use super::*;

    const KEY: [u8; 16] = [7u8; 16];
    const OTHER_KEY: [u8; 16] = [9u8; 16];

    #[derive(Clone)]
    struct Req {
        path: String,
    }

    struct Reply {
        status: u16,
        body: Vec<u8>,
    }

    impl Reply {
        fn ok(body: Vec<u8>) -> Self {
            Self { status: 200, body }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                body: Vec::new(),
            }
        }
    }

    struct Mock {
        base: String,
        log: Arc<Mutex<Vec<Req>>>,
    }

    impl Mock {
        fn start(handler: impl Fn(&Req) -> Reply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环端口");
            let base = format!("http://{}", listener.local_addr().expect("本地地址"));
            let log = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&log);
            let handler = Arc::new(handler);
            let handle = Arc::clone(&handler);
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(mut stream) = conn else { break };
                    let Some(path) = read_request(&mut stream) else {
                        continue;
                    };
                    let req = {
                        let mut log = recorded.lock().expect("mock 记录锁");
                        let req = Req { path };
                        log.push(req.clone());
                        req
                    };
                    respond(&mut stream, &handle(&req));
                }
            });
            Self { base, log }
        }

        fn hits(&self) -> usize {
            self.log.lock().expect("mock 记录锁").len()
        }
    }

    fn read_request(stream: &mut TcpStream) -> Option<String> {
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
        head.lines()
            .next()?
            .split_whitespace()
            .nth(1)
            .map(str::to_string)
    }

    fn find_head_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    fn respond(stream: &mut TcpStream, reply: &Reply) {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            reply.status,
            if reply.status == 200 { "OK" } else { "Error" },
            reply.body.len()
        )
        .into_bytes();
        head.extend_from_slice(&reply.body);
        let _ = stream.write_all(&head);
        let _ = stream.flush();
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wx-media-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn media_at(base: &str, path: &str) -> CDNMedia {
        CDNMedia {
            encrypt_query_param: None,
            aes_key: None,
            encrypt_type: None,
            full_url: Some(format!("{base}{path}")),
        }
    }

    fn image_item(media: CDNMedia) -> MessageItem {
        MessageItem {
            item_type: Some(ITEM_TYPE_IMAGE),
            image_item: Some(ImageItem {
                media: Some(media),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn jpeg() -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
        bytes.extend_from_slice(b"body");
        bytes
    }

    fn only_note(media: &InboundMedia) -> &str {
        assert_eq!(media.notes.len(), 1, "{:?}", media.notes);
        &media.notes[0]
    }

    #[tokio::test]
    async fn download_inbound_image_saves_file() {
        let plain = jpeg();
        let cipher = aes::encrypt_ecb(&plain, &KEY).unwrap();
        let mock = Mock::start(move |_| Reply::ok(cipher.clone()));
        let dir = tmp_dir("img");
        let mut media = media_at(&mock.base, "/download?p=1");
        media.aes_key = Some(base64::engine::general_purpose::STANDARD.encode(KEY));

        let got = download_inbound(
            &crate::ilink::no_proxy_client(),
            &[image_item(media)],
            &dir,
            crate::config::DOWNLOAD_HARD_CAP,
        )
        .await
        .expect("下载成功");

        let note = only_note(&got);
        assert!(note.starts_with("[图片] "), "{note}");
        assert!(note.contains("image/jpeg"), "{note}");
        let path = note
            .trim_start_matches("[图片] ")
            .split('（')
            .next()
            .expect("路径");
        let saved = std::fs::read(path).expect("文件已落盘");
        assert_eq!(saved, plain, "落盘的必须是解密后的字节");
        assert!(path.starts_with(&store::media_dir(&dir).to_string_lossy().to_string()));
        assert!(path.ends_with(".jpg"), "{path}");
        assert_eq!(mock.hits(), 1);
    }

    #[tokio::test]
    async fn download_inbound_file_uses_original_name() {
        let plain = b"report body".to_vec();
        let cipher = aes::encrypt_ecb(&plain, &KEY).unwrap();
        let mock = Mock::start(move |_| Reply::ok(cipher.clone()));
        let dir = tmp_dir("file");
        let mut media = media_at(&mock.base, "/download?p=2");
        media.aes_key =
            Some(base64::engine::general_purpose::STANDARD.encode(hex(&KEY).as_bytes()));
        let item = MessageItem {
            item_type: Some(ITEM_TYPE_FILE),
            file_item: Some(FileItem {
                media: Some(media),
                file_name: Some("../../etc/passwd".to_string()),
                md5: None,
                len: Some(plain.len().to_string()),
            }),
            ..Default::default()
        };

        let got = download_inbound(
            &crate::ilink::no_proxy_client(),
            &[item],
            &dir,
            crate::config::DOWNLOAD_HARD_CAP,
        )
        .await
        .expect("下载成功");

        let note = only_note(&got);
        assert!(note.starts_with("[文件] "), "{note}");
        assert!(
            note.ends_with(&format!("（{} 字节）", plain.len())),
            "{note}"
        );
        assert!(note.contains("-passwd"), "{note}");
        assert!(!note.contains("etc/"), "路径穿越必须被拦：{note}");
        let path = note
            .trim_start_matches("[文件] ")
            .rsplit_once('（')
            .expect("note 含字节数")
            .0;
        assert_eq!(std::fs::read(path).expect("文件已落盘"), plain);
    }

    #[tokio::test]
    async fn download_inbound_voice_uses_stt_text() {
        let mock = Mock::start(|_| Reply::ok(b"should not be fetched".to_vec()));
        let dir = tmp_dir("voice");
        let items = vec![MessageItem {
            item_type: Some(ITEM_TYPE_VOICE),
            voice_item: Some(VoiceItem {
                media: Some(media_at(&mock.base, "/download?p=3")),
                text: Some("今天天气不错".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }];
        let got = download_inbound(
            &crate::ilink::no_proxy_client(),
            &items,
            &dir,
            crate::config::DOWNLOAD_HARD_CAP,
        )
        .await
        .expect("语音不下载也不失败");
        assert_eq!(only_note(&got), "[语音] 今天天气不错");

        let items = vec![MessageItem {
            item_type: Some(ITEM_TYPE_VOICE),
            voice_item: Some(VoiceItem {
                media: Some(media_at(&mock.base, "/download?p=4")),
                ..Default::default()
            }),
            ..Default::default()
        }];
        let got = download_inbound(
            &crate::ilink::no_proxy_client(),
            &items,
            &dir,
            crate::config::DOWNLOAD_HARD_CAP,
        )
        .await
        .expect("无转写同样不失败");
        assert_eq!(only_note(&got), "[语音] 无法转写");
        assert_eq!(mock.hits(), 0, "语音一律不下载音频");
    }

    #[tokio::test]
    async fn download_inbound_failure_does_not_abort() {
        let plain = jpeg();
        let cipher = aes::encrypt_ecb(&plain, &KEY).unwrap();
        let mock = Mock::start(move |req| {
            if req.path.contains("bad") {
                Reply::status(404)
            } else {
                Reply::ok(cipher.clone())
            }
        });
        let dir = tmp_dir("partial");
        let mut ok_media = media_at(&mock.base, "/good");
        ok_media.aes_key = Some(base64::engine::general_purpose::STANDARD.encode(KEY));
        let items = vec![
            image_item(media_at(&mock.base, "/bad")),
            image_item(ok_media),
        ];

        let got = download_inbound(
            &crate::ilink::no_proxy_client(),
            &items,
            &dir,
            crate::config::DOWNLOAD_HARD_CAP,
        )
        .await
        .expect("单条失败不影响整体");

        assert_eq!(got.notes.len(), 2, "{:?}", got.notes);
        assert!(got.notes[0].contains("下载失败"), "{:?}", got.notes);
        assert!(got.notes[0].contains("404"), "{:?}", got.notes);
        assert!(got.notes[1].contains("image/jpeg"), "{:?}", got.notes);
    }

    #[tokio::test]
    async fn download_inbound_oversize_reports_clearly() {
        let mock = Mock::start(|_| Reply::ok(vec![1u8; 4096]));
        let dir = tmp_dir("oversize");
        let item = MessageItem {
            item_type: Some(ITEM_TYPE_FILE),
            file_item: Some(FileItem {
                media: Some(media_at(&mock.base, "/download?p=5")),
                file_name: Some("big.bin".to_string()),
                md5: None,
                len: None,
            }),
            ..Default::default()
        };

        let got = download_inbound(&crate::ilink::no_proxy_client(), &[item], &dir, 100)
            .await
            .expect("超限不算整体失败");

        let note = only_note(&got);
        assert!(note.contains("过大"), "{note}");
        assert!(!note.contains("失败"), "{note}");
        assert!(note.contains("100"), "{note}");
    }

    #[tokio::test]
    async fn download_inbound_image_prefers_aeskey_hex() {
        let plain = jpeg();
        let cipher = aes::encrypt_ecb(&plain, &KEY).unwrap();
        let mock = Mock::start(move |_| Reply::ok(cipher.clone()));
        let dir = tmp_dir("hexkey");
        let mut media = media_at(&mock.base, "/download?p=7");
        media.aes_key = Some(base64::engine::general_purpose::STANDARD.encode(OTHER_KEY));
        let item = MessageItem {
            item_type: Some(ITEM_TYPE_IMAGE),
            image_item: Some(ImageItem {
                media: Some(media),
                aeskey: Some(hex(&KEY)),
                ..Default::default()
            }),
            ..Default::default()
        };

        let got = download_inbound(
            &crate::ilink::no_proxy_client(),
            &[item],
            &dir,
            crate::config::DOWNLOAD_HARD_CAP,
        )
        .await
        .expect("必须用 aeskey 解开");

        let note = only_note(&got);
        let path = note
            .trim_start_matches("[图片] ")
            .split('（')
            .next()
            .expect("路径");
        assert_eq!(std::fs::read(path).expect("文件已落盘"), plain);
    }

    fn note_path(note: &str) -> &str {
        note.trim_start_matches("[图片] ")
            .split('（')
            .next()
            .expect("路径")
    }

    fn heic_header() -> Vec<u8> {
        let mut buf = vec![0, 0, 0, 24];
        buf.extend_from_slice(b"ftypheic");
        buf.extend_from_slice(&[0, 0, 0, 0]);
        buf
    }

    fn real_jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_raw(8, 8, vec![0x40; 8 * 8 * 3]).expect("构造像素");
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut out),
                image::ImageFormat::Jpeg,
            )
            .expect("编码 JPEG");
        out
    }

    /// 系统自带的 HEIC 样本；缺失时返回 None 由调用方跳过。
    fn heic_sample() -> Option<Vec<u8>> {
        let sample = Path::new("/System/Library/Desktop Pictures/Mac Blue.heic");
        if !sample.exists() {
            eprintln!("跳过：本机无 HEIC 样本 {}", sample.display());
            return None;
        }
        Some(std::fs::read(sample).expect("读取 HEIC 样本"))
    }

    fn dir_entries(dir: &Path) -> usize {
        let inbound = store::media_dir(dir);
        match std::fs::read_dir(&inbound) {
            Ok(entries) => entries.count(),
            Err(_) => 0,
        }
    }

    #[tokio::test]
    async fn image_note_converts_heic_to_jpeg() {
        let Some(heic) = heic_sample() else {
            return;
        };
        let mock = Mock::start(move |_| Reply::ok(heic.clone()));
        let dir = tmp_dir("heic-ok");

        let got = download_inbound(
            &crate::ilink::no_proxy_client(),
            &[image_item(media_at(&mock.base, "/download?p=heic"))],
            &dir,
            crate::config::DOWNLOAD_HARD_CAP,
        )
        .await
        .expect("下载成功");

        let note = only_note(&got);
        assert!(note.contains("由 HEIC 转换"), "{note}");
        assert!(note.contains("image/jpeg"), "{note}");
        let path = note_path(note);
        assert!(path.ends_with(".jpg"), "{path}");
        let saved = std::fs::read(path).expect("转码结果已落盘");
        assert_eq!(&saved[..3], &[0xFF, 0xD8, 0xFF], "必须是真 JPEG");
        assert_eq!(dir_entries(&dir), 1, "只应落一个文件");
    }

    #[tokio::test]
    async fn image_note_keeps_jpeg_unchanged() {
        let plain = real_jpeg();
        let served = plain.clone();
        let mock = Mock::start(move |_| Reply::ok(served.clone()));
        let dir = tmp_dir("heic-skip");

        let got = download_inbound(
            &crate::ilink::no_proxy_client(),
            &[image_item(media_at(&mock.base, "/download?p=jpg"))],
            &dir,
            crate::config::DOWNLOAD_HARD_CAP,
        )
        .await
        .expect("下载成功");

        let note = only_note(&got);
        assert!(!note.contains("由 HEIC 转换"), "{note}");
        let path = note_path(note);
        assert!(path.ends_with(".jpg"), "{path}");
        assert_eq!(
            std::fs::read(path).expect("文件已落盘"),
            plain,
            "不得重编码"
        );
    }

    #[tokio::test]
    async fn image_note_heic_failure_reports_clearly() {
        let mut bad = heic_header();
        bad.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
        let mock = Mock::start(move |_| Reply::ok(bad.clone()));
        let dir = tmp_dir("heic-bad");

        let got = download_inbound(
            &crate::ilink::no_proxy_client(),
            &[image_item(media_at(&mock.base, "/download?p=bad"))],
            &dir,
            crate::config::DOWNLOAD_HARD_CAP,
        )
        .await
        .expect("单条失败不算整体失败");

        let note = only_note(&got);
        assert!(note.contains("HEIC 转码失败"), "{note}");
        assert_eq!(dir_entries(&dir), 0, "失败不得落盘：{note}");
    }
}
