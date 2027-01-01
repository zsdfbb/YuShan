//! 配置路径派生：`--config <path>` 指向的文件即 `config.toml`，**其余落点随它的父目录派生**（否则隔离只做一半）。

use std::path::{Path, PathBuf};

/// 一次解析出的全部落点。`config` 是用户给的（或默认），其余都由它的父目录派生。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    /// 根目录（`config.toml` 的父目录）。
    pub root: PathBuf,
    /// `config.toml`：用户配置 + 凭证（0600）。
    pub config: PathBuf,
    /// `state.toml`：机器写的运行态（0600）。
    pub state: PathBuf,
    /// `websearch-quota.json`：websearch 月度配额与 429 冷却的记账（0600）。
    pub quota: PathBuf,
    /// 结构化日志与 debug 日志目录。
    pub logs: PathBuf,
    /// 会话落盘目录。
    pub sessions: PathBuf,
    /// webfetch 落盘目录。
    pub fetched: PathBuf,
    /// 后台命令落盘根。
    pub bg: PathBuf,
    /// 子 agent 产物目录。
    pub subagents: PathBuf,
    /// 受管工作树父目录。
    pub worktrees: PathBuf,
    /// 用户画像真值（`USER.md`）：与其它落点同根，`--config` 换目录它也跟着走。
    pub user_profile: PathBuf,
    /// `[paths]` 里显式给过值的键名（影响「只写不删」档位判定）。
    pub explicit: Vec<&'static str>,
}

impl ConfigPaths {
    /// `--config` 给定 ⇒ 以它的父目录为根；否则 `$HOME/.yushan`（`USERPROFILE` 兜底）。
    /// 两者都不可得时**报错**：没有落点就无从运行，尤其是不能回退到相对 `.yushan`（那会把日志 / 会话写进当前目录，往往就是仓库）。
    pub fn resolve(cli_config: Option<&Path>) -> Result<Self, String> {
        Self::resolve_with(cli_config, default_root())
    }

    /// 同 [`Self::resolve`]，但根目录由调用方给（测试注入用，不读 env）。
    pub fn resolve_with(cli_config: Option<&Path>, root: Option<PathBuf>) -> Result<Self, String> {
        let root = match cli_config {
            Some(path) => path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
            None => root.ok_or_else(|| {
                "找不到配置根目录：HOME（或 USERPROFILE）未设。请先设定它，或用 --config <path> 指定落点".to_string()
            })?,
        };
        let derived = Self::from_root(root);
        Ok(match cli_config {
            Some(path) => derived.with_config_file(path.to_path_buf()),
            None => derived,
        })
    }

    /// 由根目录构造全部落点；`config.toml` 可由 [`Self::with_config_file`] 再钉到精确文件名。
    pub fn from_root(root: PathBuf) -> Self {
        Self {
            config: root.join("config.toml"),
            state: root.join("state.toml"),
            quota: root.join("websearch-quota.json"),
            logs: root.join("logs"),
            sessions: root.join("sessions"),
            fetched: root.join("fetched"),
            bg: root.join("bg"),
            subagents: root.join("subagents"),
            worktrees: root.join("worktrees"),
            user_profile: root.join("USER.md"),
            explicit: Vec::new(),
            root,
        }
    }

    /// 把 `config.toml` 的 `[paths]` 覆盖项（绝对路径才收）应用到派生结果上，生效键名记入 [`Self::explicit`]。
    pub fn apply_overrides(&mut self, doc: &crate::ConfigDocument) {
        let mut applied = Vec::new();
        for (key, slot) in [
            ("logs", &mut self.logs),
            ("sessions", &mut self.sessions),
            ("fetched", &mut self.fetched),
            ("bg", &mut self.bg),
            ("subagents", &mut self.subagents),
            ("worktrees", &mut self.worktrees),
        ] {
            if let Some(raw) = doc.get_str("paths", key) {
                let path = PathBuf::from(raw);
                if path.is_absolute() {
                    *slot = path;
                    applied.push(key);
                }
            }
        }
        self.explicit = applied;
    }

    /// 把 `config.toml` 钉到用户给的那个文件名（根仍是它的父目录）。
    pub fn with_config_file(mut self, file: PathBuf) -> Self {
        self.config = file;
        self
    }
}

/// 默认根：`$HOME/.yushan`，`USERPROFILE` 兜底；空值视为未设。
fn default_root() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))?;
    Some(PathBuf::from(home).join(".yushan"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--config /tmp/x/config.toml` ⇒ 全部落点在 `/tmp/x` 内（`~/.yushan` 一个都不碰）。
    #[test]
    fn resolve_with_cli_config_derives_all_paths_from_parent() {
        let p = ConfigPaths::resolve(Some(Path::new("/tmp/x/config.toml"))).unwrap();
        assert_eq!(p.root, PathBuf::from("/tmp/x"));
        assert_eq!(p.config, PathBuf::from("/tmp/x/config.toml"));
        assert_eq!(p.state, PathBuf::from("/tmp/x/state.toml"));
        assert_eq!(p.quota, PathBuf::from("/tmp/x/websearch-quota.json"));
        assert_eq!(p.logs, PathBuf::from("/tmp/x/logs"));
        assert_eq!(p.sessions, PathBuf::from("/tmp/x/sessions"));
        assert_eq!(p.fetched, PathBuf::from("/tmp/x/fetched"));
        assert_eq!(p.bg, PathBuf::from("/tmp/x/bg"));
        assert_eq!(p.subagents, PathBuf::from("/tmp/x/subagents"));
        assert_eq!(p.worktrees, PathBuf::from("/tmp/x/worktrees"));
        assert_eq!(p.user_profile, PathBuf::from("/tmp/x/USER.md"));
    }

    /// 相对文件名的 `--config`（`ci.toml`）⇒ 根是 `.`，不能 panic 也不能退回 `$HOME`。
    #[test]
    fn resolve_with_bare_filename_uses_cwd() {
        let p = ConfigPaths::resolve(Some(Path::new("ci.toml"))).unwrap();
        assert_eq!(p.root, PathBuf::from("."));
        assert_eq!(p.config, PathBuf::from("ci.toml"));
        assert_eq!(p.state, PathBuf::from("./state.toml"));
        assert_eq!(p.quota, PathBuf::from("./websearch-quota.json"));
    }

    /// 不给 `--config` ⇒ 根是 `$HOME/.yushan`（用真实 env 取一次，期望与手工拼接一致）。
    #[test]
    fn resolve_without_cli_uses_home() {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let p = ConfigPaths::resolve(None).unwrap();
            assert_eq!(p.root, PathBuf::from(home).join(".yushan"));
            assert_eq!(
                p.config,
                PathBuf::from(std::env::var_os("HOME").unwrap()).join(".yushan/config.toml")
            );
        }
    }

    /// HOME / USERPROFILE 都不可得且未给 `--config` ⇒ 报错，**不得**回退到相对 `.yushan`（那会把落点写进 cwd）。
    #[test]
    fn resolve_without_any_home_is_an_error() {
        let err = ConfigPaths::resolve_with(None, None).unwrap_err();
        assert!(err.contains("HOME"), "错误文案要指出缺什么：{err}");
    }

    /// 给了 `--config` 就不需要 HOME（它的父目录就是根）。
    #[test]
    fn cli_config_needs_no_home() {
        let p = ConfigPaths::resolve_with(Some(Path::new("/tmp/x/config.toml")), None).unwrap();
        assert_eq!(p.root, PathBuf::from("/tmp/x"));
    }

    /// `with_config_file` 只改 config 那一个字段，根不动。
    #[test]
    fn with_config_file_only_repoints_config() {
        let p = ConfigPaths::from_root(PathBuf::from("/tmp/x"))
            .with_config_file(PathBuf::from("/tmp/x/other.toml"));
        assert_eq!(p.config, PathBuf::from("/tmp/x/other.toml"));
        assert_eq!(p.root, PathBuf::from("/tmp/x"));
        assert_eq!(p.state, PathBuf::from("/tmp/x/state.toml"));
    }
}
