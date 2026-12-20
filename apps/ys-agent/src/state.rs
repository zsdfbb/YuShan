//! 会话状态持久化（`state.toml`，0600）；独立于 `config.toml` —— 它高频机器写，不该反复重写含密钥的文件。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct AppState {
    pub last_active_provider: Option<String>,
    pub last_active_model: Option<String>,
    /// 配色主题的 kebab-case 名；缺键必须能读，否则 `load()` 回落默认值会连 `last_active_model` 一起清掉。
    #[serde(default)]
    pub theme: Option<String>,
}

pub struct StateStore {
    path_override: Option<PathBuf>,
}

impl StateStore {
    pub fn new() -> Self {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        let path_override = home.map(|h| PathBuf::from(h).join(".yushan").join("state.toml"));
        Self { path_override }
    }

    /// 用 `--config` 派生的 `state.toml` 路径构造（生产路径）。
    pub fn with_path(path: PathBuf) -> Self {
        Self {
            path_override: Some(path),
        }
    }

    pub fn load(&self) -> AppState {
        let Some(path) = self.path() else {
            return AppState::default();
        };
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(_) => return AppState::default(),
        };
        match ys_config::ConfigDocument::parse(&raw) {
            Ok(doc) => serde_json::from_value(doc.to_json()).unwrap_or_else(|e| {
                crate::logging::log(&format!("failed to parse state.toml: {e}"));
                AppState::default()
            }),
            Err(e) => {
                crate::logging::log(&format!("failed to parse state.toml: {e}"));
                AppState::default()
            }
        }
    }

    pub fn save(&self, state: &AppState) -> Result<(), String> {
        let Some(path) = self.path() else {
            return Ok(());
        };
        let mut doc = ys_config::ConfigDocument::load(path);
        for (key, value) in [
            ("last_active_provider", &state.last_active_provider),
            ("last_active_model", &state.last_active_model),
            ("theme", &state.theme),
        ] {
            match value {
                Some(v) => doc.set_top_str(key, v),
                None => doc.remove_top(key),
            }
        }
        doc.save(path)
    }

    pub fn exists(&self) -> bool {
        self.path().map(|p| p.exists()).unwrap_or(false)
    }

    fn path(&self) -> Option<&PathBuf> {
        self.path_override.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn set_override(&mut self, p: PathBuf) {
        self.path_override = Some(p);
    }
}

impl Default for StateStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yushan_test_state_{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.toml")
    }

    /// 并行安全的临时路径：名字含进程内原子序号 + `process::id()`，否则并行测试会撞名互删。
    fn unique_temp_path(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_test_state_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.toml")
    }

    #[test]
    fn test_load_nonexistent_returns_default() {
        let mut store = StateStore::new();
        store.set_override(temp_path("nonexistent"));
        let state = store.load();
        assert_eq!(state, AppState::default());
    }

    #[test]
    fn test_roundtrip() {
        let mut store = StateStore::new();
        let path = temp_path("roundtrip");
        store.set_override(path.clone());
        let state = AppState {
            last_active_provider: Some("minimax".into()),
            last_active_model: Some("abab-7".into()),
            ..Default::default()
        };
        store.save(&state).unwrap();
        let loaded = store.load();
        assert_eq!(loaded, state);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn test_save_sets_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let mut store = StateStore::new();
        let path = temp_path("perms");
        store.set_override(path.clone());
        let state = AppState {
            last_active_provider: Some("x".into()),
            last_active_model: Some("y".into()),
            ..Default::default()
        };
        store.save(&state).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn test_exists() {
        let mut store = StateStore::new();
        let path = temp_path("exists");
        store.set_override(path.clone());
        assert!(!store.exists());
        store.save(&AppState::default()).unwrap();
        assert!(store.exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// 变异：`state.toml` 缺 `theme` 键仍须解析成功 —— 哨兵字段断言防「回落 default」冒充成功。
    #[test]
    fn test_old_state_without_theme_keeps_last_model() {
        let mut store = StateStore::new();
        let path = unique_temp_path("legacy_no_theme");
        store.set_override(path.clone());
        // 只有两个老字段，**无** `theme` 键。
        std::fs::write(
            &path,
            "last_active_provider = \"p\"\nlast_active_model = \"m\"\n",
        )
        .unwrap();

        let state = store.load();
        // 哨兵：解析成功才有。若走了回落路径，这条立刻红。
        assert_eq!(
            state.last_active_provider.as_deref(),
            Some("p"),
            "缺 theme 键不得让整份 state 回落默认值"
        );
        assert_eq!(state.last_active_model.as_deref(), Some("m"));
        assert_eq!(state.theme, None, "旧文件就是没有主题偏好");
        assert_ne!(
            state,
            AppState::default(),
            "结果必须来自解析，而不是解析失败后的默认值"
        );

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// `theme` 与其他偏好在同一份 `state.toml` 里共存，互不干扰。
    #[test]
    fn test_theme_roundtrip_alongside_model() {
        let mut store = StateStore::new();
        let path = unique_temp_path("theme_roundtrip");
        store.set_override(path.clone());
        let state = AppState {
            last_active_provider: Some("minimax".into()),
            last_active_model: Some("abab-7".into()),
            theme: Some("nord".into()),
        };
        store.save(&state).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("theme"), "落盘 TOML 应含 theme 键：{raw}");
        assert_eq!(store.load(), state);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
