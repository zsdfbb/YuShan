//! 出站媒体种类与图片魔数嗅探。

use std::path::Path;

use super::heic;

/// 出站媒体种类：决定 getuploadurl 的 media_type 与消息 item 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    File,
}

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "heic"];
const VIDEO_EXTS: &[&str] = &["mp4", "mov", "m4v", "avi", "mkv", "webm"];

pub fn kind_from_path(path: &Path) -> MediaKind {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return MediaKind::File;
    };
    match extension_of(name).as_deref() {
        Some(ext) if IMAGE_EXTS.contains(&ext) => MediaKind::Image,
        Some(ext) if VIDEO_EXTS.contains(&ext) => MediaKind::Video,
        _ => MediaKind::File,
    }
}

pub fn detect_image_mime(head: &[u8]) -> &'static str {
    if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if head.starts_with(b"GIF8") {
        "image/gif"
    } else if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        "image/webp"
    } else if heic::is_heic(head) {
        "image/heic"
    } else {
        "application/octet-stream"
    }
}

pub fn extension_of(name: &str) -> Option<String> {
    let (_, ext) = name.rsplit_once('.')?;
    if ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_from_path_images() {
        for ext in ["jpg", "jpeg", "png", "gif", "webp", "bmp", "heic"] {
            let path = Path::new("x").join(format!("a.{ext}"));
            assert_eq!(kind_from_path(&path), MediaKind::Image, "{ext}");
        }
    }

    #[test]
    fn kind_from_path_videos() {
        for ext in ["mp4", "mov", "m4v", "avi", "mkv", "webm"] {
            let path = Path::new("x").join(format!("a.{ext}"));
            assert_eq!(kind_from_path(&path), MediaKind::Video, "{ext}");
        }
    }

    #[test]
    fn kind_from_path_others() {
        for name in ["a.pdf", "a.zip", "a", ""] {
            assert_eq!(kind_from_path(Path::new(name)), MediaKind::File, "{name}");
        }
    }

    #[test]
    fn kind_from_path_case_insensitive() {
        assert_eq!(kind_from_path(Path::new("A.JPG")), MediaKind::Image);
        assert_eq!(kind_from_path(Path::new("A.Mp4")), MediaKind::Video);
    }

    #[test]
    fn detect_image_mime_jpeg() {
        assert_eq!(
            detect_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]),
            "image/jpeg"
        );
    }

    #[test]
    fn detect_image_mime_png() {
        assert_eq!(
            detect_image_mime(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0d"),
            "image/png"
        );
    }

    #[test]
    fn detect_image_mime_gif() {
        assert_eq!(detect_image_mime(b"GIF89a\x01\x00\x00\x00"), "image/gif");
    }

    #[test]
    fn detect_image_mime_webp() {
        assert_eq!(
            detect_image_mime(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            "image/webp"
        );
        assert_eq!(
            detect_image_mime(b"RIFF\x24\x00\x00\x00WAVEfmt "),
            "application/octet-stream"
        );
    }

    #[test]
    fn detect_image_mime_heic() {
        let mut head = vec![0, 0, 0, 24];
        head.extend_from_slice(b"ftypheic");
        head.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(detect_image_mime(&head), "image/heic");
    }

    #[test]
    fn detect_image_mime_unknown() {
        assert_eq!(
            detect_image_mime(b"\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b"),
            "application/octet-stream"
        );
    }

    #[test]
    fn detect_image_mime_short_input() {
        assert_eq!(detect_image_mime(&[0x89, 0x50]), "application/octet-stream");
        assert_eq!(detect_image_mime(b""), "application/octet-stream");
    }
}
