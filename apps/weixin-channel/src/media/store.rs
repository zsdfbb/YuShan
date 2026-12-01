//! 入站媒体落盘：目录、文件名净化、唯一路径与大小上限。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::mime::MediaKind;

pub const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_VIDEO_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;

const MAX_NAME_BYTES: usize = 120;
const FALLBACK_NAME: &str = "media";

static SEQ: AtomicU64 = AtomicU64::new(0);

/// 入站媒体落盘目录：<state_dir>/media/inbound
pub fn media_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("media").join("inbound")
}

/// 净化文件名：只留最后一段、去掉控制字符与路径分隔符、不以 '.' 开头、超长截断。
pub fn sanitize_name(raw: &str) -> String {
    let last = raw
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or("");
    let stripped: String = last.chars().filter(|c| !c.is_control()).collect();
    let trimmed = stripped.trim_start_matches('.');
    let clipped = truncate_on_char_boundary(trimmed, MAX_NAME_BYTES);
    if clipped.is_empty() {
        FALLBACK_NAME.to_string()
    } else {
        clipped.to_string()
    }
}

/// 生成一个不会撞的落盘路径：<media_dir>/<pid>-<seq>-<safe_name>
pub fn unique_path(dir: &Path, safe_name: &str) -> PathBuf {
    let _ = std::fs::create_dir_all(dir);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{}-{n}-{safe_name}", std::process::id()))
}

/// 上限（字节）。跟随微信客户端。
pub fn limit_for(kind: MediaKind) -> u64 {
    match kind {
        MediaKind::Image => MAX_IMAGE_BYTES,
        MediaKind::Video => MAX_VIDEO_BYTES,
        MediaKind::File => MAX_FILE_BYTES,
    }
}

fn truncate_on_char_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wx-media-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn sanitize_name_blocks_traversal() {
        let got = sanitize_name("../../etc/passwd");
        assert_eq!(got, "passwd");
        assert!(!got.contains('/'));
        assert!(!got.contains(".."));
    }

    #[test]
    fn sanitize_name_blocks_backslash_traversal() {
        let got = sanitize_name("..\\..\\windows\\system32\\cmd.exe");
        assert_eq!(got, "cmd.exe");
        assert!(!got.contains('\\'));
        assert!(!got.contains(".."));
    }

    #[test]
    fn sanitize_name_strips_leading_dot() {
        assert_eq!(sanitize_name(".bashrc"), "bashrc");
        assert_eq!(sanitize_name("...x"), "x");
    }

    #[test]
    fn sanitize_name_strips_control_chars() {
        assert_eq!(sanitize_name("a\0b\nc\td\x1be"), "abcde");
        assert_eq!(sanitize_name("\0\n\t\x1b"), FALLBACK_NAME);
    }

    #[test]
    fn sanitize_name_never_empty() {
        assert_eq!(sanitize_name(""), FALLBACK_NAME);
        assert_eq!(sanitize_name("///"), FALLBACK_NAME);
        assert_eq!(sanitize_name("\\\\"), FALLBACK_NAME);
        assert_eq!(sanitize_name(".."), FALLBACK_NAME);
    }

    #[test]
    fn sanitize_name_truncates_on_char_boundary() {
        let raws = [
            "图".repeat(100),
            format!("a{}", "图".repeat(100)),
            format!("ab{}", "文".repeat(80)),
        ];
        for raw in &raws {
            let got = sanitize_name(raw);
            assert!(got.len() <= MAX_NAME_BYTES, "{} 字节", got.len());
            assert!(std::str::from_utf8(got.as_bytes()).is_ok());
            assert!(raw.starts_with(&got), "截断后应是前缀：{got:?}");
            assert!(!got.is_empty());
        }
        assert_eq!(sanitize_name(&raws[0]), "图".repeat(MAX_NAME_BYTES / 3));
    }

    #[test]
    fn unique_path_includes_pid_and_seq() {
        let dir = tmp_dir("unique");
        let a = unique_path(&dir, "a.png");
        let b = unique_path(&dir, "a.png");
        assert_ne!(a, b);
        let pid = std::process::id().to_string();
        for p in [&a, &b] {
            let name = p.file_name().unwrap().to_str().unwrap();
            assert!(name.contains(&pid), "{name}");
            assert!(name.ends_with("-a.png"), "{name}");
        }
    }

    #[test]
    fn unique_path_creates_dir() {
        let root = tmp_dir("mkdir");
        let dir = media_dir(&root).join("nested");
        assert!(!dir.exists());
        let p = unique_path(&dir, "x.jpg");
        assert!(dir.is_dir());
        assert_eq!(p.parent(), Some(dir.as_path()));
    }

    #[test]
    fn limit_for_matches_wechat() {
        assert_eq!(limit_for(MediaKind::Image), 10 * 1024 * 1024);
        assert_eq!(limit_for(MediaKind::Video), 25 * 1024 * 1024);
        assert_eq!(limit_for(MediaKind::File), 100 * 1024 * 1024);
    }
}
