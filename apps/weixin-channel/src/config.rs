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

/// 配置解析结果：全部落点来自 `ys_config::ConfigPaths`（`--config` 的父目录派生），
/// 状态目录优先取 `config.toml` 的 `[weixin].state_dir`（绝对路径才收）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPaths {
    pub config: PathBuf,
    pub state_dir: PathBuf,
    pub sessions_dir: PathBuf,
}

/// 解析路径：`--config` 给定时以它的父目录为根，否则 `$HOME/.yushan`。拿不到根目录则报错（不得回退到相对路径）。
pub fn resolve_paths(cli_config: Option<&std::path::Path>) -> Result<ResolvedPaths, String> {
    let paths = ys_config::ConfigPaths::resolve(cli_config)?;
    let mut state_dir = home_dir()
        .map(|h| h.join(".ys-weixin-channel"))
        .ok_or_else(|| "找不到状态目录：HOME（或 USERPROFILE）未设".to_string())?;
    let mut sessions_dir = paths.sessions.clone();
    if let Ok(raw) = std::fs::read_to_string(&paths.config)
        && let Ok(doc) = ys_config::ConfigDocument::parse(&raw)
    {
        if let Some(dir) = doc.get_str("weixin", "state_dir") {
            let p = PathBuf::from(dir);
            if p.is_absolute() {
                state_dir = p;
            }
        }
        if let Some(dir) = doc.get_str("paths", "sessions") {
            let p = PathBuf::from(dir);
            if p.is_absolute() {
                sessions_dir = p;
            }
        }
    }
    Ok(ResolvedPaths {
        config: paths.config,
        state_dir,
        sessions_dir,
    })
}

/// 状态目录的进程级槽：装配期由 `main` 写一次（来自 [`resolve_paths`]），此后只读。
static STATE_DIR_SLOT: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// 装配期定死状态目录（`--config` 与会话目录同源）。
pub fn set_state_dir(dir: PathBuf) {
    if let Ok(mut slot) = STATE_DIR_SLOT.write() {
        *slot = Some(dir);
    }
}

/// 状态目录：槽里的值，否则 `~/.ys-weixin-channel`。
pub fn state_dir() -> PathBuf {
    if let Ok(slot) = STATE_DIR_SLOT.read()
        && let Some(dir) = slot.clone()
    {
        return dir;
    }
    home_dir()
        .map(|h| h.join(".ys-weixin-channel"))
        .unwrap_or_else(|| PathBuf::from(".ys-weixin-channel"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// U6：`--config` 派生状态/会话目录；`[weixin].state_dir` 绝对路径才收，相对路径被忽略。
    #[test]
    fn resolve_paths_reads_weixin_state_dir_and_derives_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "wx-cfg-paths-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let cfg = dir.join("config.toml");
        // 绝对路径断言要跨平台：Windows 上 `/tmp/...` 无盘符，`is_absolute()` 为假。
        let abs_state = std::env::temp_dir().join("wx-state-override");
        let abs_sessions = std::env::temp_dir().join("wx-sessions");
        let toml_path = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &cfg,
            format!(
                "[weixin]\nstate_dir = \"{}\"\n\n[paths]\nsessions = \"{}\"\n",
                toml_path(&abs_state),
                toml_path(&abs_sessions)
            ),
        )
        .expect("写配置");

        let resolved = resolve_paths(Some(&cfg)).unwrap();
        assert_eq!(resolved.state_dir, abs_state);
        assert_eq!(resolved.sessions_dir, abs_sessions);
        assert_eq!(resolved.config, cfg);

        // 相对路径一律忽略（`[weixin].state_dir` 只收绝对）。
        std::fs::write(&cfg, "[weixin]\nstate_dir = \"relative/state\"\n").expect("改写");
        let resolved = resolve_paths(Some(&cfg)).unwrap();
        assert_ne!(resolved.state_dir, PathBuf::from("relative/state"));
        assert!(
            resolved.state_dir.ends_with(".ys-weixin-channel"),
            "相对路径必须被忽略，回落默认：{:?}",
            resolved.state_dir
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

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
