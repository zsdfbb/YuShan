//! 常量与路径解析，无 IO 副作用。

use std::path::PathBuf;

/// 扫码登录的默认入口；登录成功后以服务端下发的 base_url 为准。
pub const DEFAULT_ILINK_BASE: &str = "https://ilinkai.weixin.qq.com";
pub const ILINK_APP_ID: &str = "bot";
pub const CHANNEL_VERSION: &str = "2.4.6";
pub const BOT_TYPE: u32 = 3;
pub const LONG_POLL_TIMEOUT_MS: u64 = 35_000;
pub const TYPING_INTERVAL_SECS: u64 = 25;
pub const TYPING_MAX_SECS: u64 = 150;
pub const MAX_GRAPHEMES: usize = 4000;
pub const QUEUE_DEPTH: usize = 4;
pub const QUEUE_WAIT_SECS: u64 = 180;
pub const MAX_INBOUND_BYTES: usize = 256 * 1024;
pub const MAX_TURN_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// 微信 CDN 基址；登录响应里没有这个字段，写死与参考实现一致。
pub const CDN_BASE: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
pub const CDN_FETCH_TIMEOUT_SECS: u64 = 120;
pub const CDN_FETCH_RETRIES: u32 = 3;
/// 入站下载硬上限，超过即拒（与出站上限同一档）。
#[allow(dead_code)] // U5 入站接线时使用
pub const DOWNLOAD_HARD_CAP: u64 = 100 * 1024 * 1024;

/// major<<16 | minor<<8 | patch
pub fn client_version(v: &str) -> u32 {
    let mut parts = v.split('.').map(|p| {
        p.trim()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<u32>()
            .unwrap_or(0)
    });
    let major = parts.next().unwrap_or(0) & 0xff;
    let minor = parts.next().unwrap_or(0) & 0xff;
    let patch = parts.next().unwrap_or(0) & 0xff;
    (major << 16) | (minor << 8) | patch
}

fn env_non_empty(key: &str) -> Option<PathBuf> {
    match std::env::var_os(key) {
        Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => None,
    }
}

/// 状态目录：$YS_WEIXIN_CHANNEL_STATE_DIR 或 ~/.ys-weixin-channel
pub fn state_dir() -> PathBuf {
    if let Some(dir) = env_non_empty("YS_WEIXIN_CHANNEL_STATE_DIR") {
        return dir;
    }
    home_dir()
        .map(|h| h.join(".ys-weixin-channel"))
        .unwrap_or_else(|| PathBuf::from(".ys-weixin-channel"))
}

/// 会话目录：$YUSHAN_SESSIONS_DIR 或 ~/.yushan/sessions
pub fn sessions_dir() -> PathBuf {
    if let Some(dir) = env_non_empty("YUSHAN_SESSIONS_DIR") {
        return dir;
    }
    home_dir()
        .map(|h| h.join(".yushan").join("sessions"))
        .unwrap_or_else(|| PathBuf::from(".yushan/sessions"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_version_packs_nibbles() {
        assert_eq!(client_version("2.4.6"), 0x020406);
        assert_eq!(client_version("1.0.0"), 0x010000);
        assert_eq!(client_version("10.20.30"), 0x0a141e);
        assert_eq!(client_version(""), 0);
        assert_eq!(client_version("2"), 0x020000);
        assert_eq!(client_version("2.4-rc1"), 0x020400);
    }
}
