//! 状态文件：单实例锁 + 原子写 + 损坏隔离。

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "state.json";
const TMP_FILE: &str = "state.json.tmp";
const LOCK_FILE: &str = "state.json.lock";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub ilink_user_id: String,
    #[serde(default)]
    pub logged_in_at: u64,
    #[serde(default)]
    pub allowed_users: Vec<String>,
    #[serde(default)]
    pub users: HashMap<String, UserState>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserState {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub context_token: String,
    #[serde(default)]
    pub typing_ticket: String,
    #[serde(default)]
    pub ticket_ts: u64,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub updated_at: u64,
    /// 空串 = 未设置，agent 用进程自身 cwd 启动。
    #[serde(default)]
    pub cwd: String,
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("已有另一个 ys-weixin-channel 在运行（{0}）")]
    Locked(PathBuf),
    #[error("状态文件 IO 失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("状态文件解析失败：{0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(unix)]
mod lock {
    use std::fs::File;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    use super::StateError;

    /// 取独占非阻塞文件锁；句柄 drop 即释放。
    pub fn acquire(path: &Path) -> Result<File, StateError> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(code) if code == libc::EWOULDBLOCK => {
                    Err(StateError::Locked(path.to_path_buf()))
                }
                _ => Err(StateError::Io(err)),
            };
        }
        Ok(file)
    }
}

#[cfg(not(unix))]
mod lock {
    compile_error!("ys-weixin-channel 仅支持 Unix");
}

pub struct StateFile {
    path: PathBuf,
    _lock: File,
}

impl StateFile {
    pub fn open(dir: &Path) -> Result<Self, StateError> {
        fs::create_dir_all(dir)?;
        let lock = lock::acquire(&dir.join(LOCK_FILE))?;
        Ok(Self {
            path: dir.join(STATE_FILE),
            _lock: lock,
        })
    }

    pub fn read(&self) -> Result<State, StateError> {
        match self.read_raw() {
            Ok(Some(state)) => Ok(state),
            Ok(None) => Ok(State::default()),
            Err(StateError::Json(_)) => {
                self.quarantine()?;
                Ok(State::default())
            }
            Err(err) => Err(err),
        }
    }

    /// tmp -> sync_all -> rename -> fsync 父目录，权限 0600。
    pub fn write(&self, state: &State) -> Result<(), StateError> {
        let dir = self.dir();
        let tmp = dir.join(TMP_FILE);
        let mut bytes = serde_json::to_vec_pretty(state)?;
        bytes.push(b'\n');
        {
            let mut file = create_private(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    }

    pub fn update<F: FnOnce(&mut State)>(&self, f: F) -> Result<State, StateError> {
        let mut state = self.read()?;
        f(&mut state);
        self.write(&state)?;
        Ok(state)
    }

    fn read_raw(&self) -> Result<Option<State>, StateError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    fn dir(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new("."))
    }

    /// 解析失败的旧文件改名保留，返回备份路径。
    fn quarantine(&self) -> Result<PathBuf, StateError> {
        let dir = self.dir();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        for n in 0..100u32 {
            let name = if n == 0 {
                format!("{STATE_FILE}.corrupt-{ts}")
            } else {
                format!("{STATE_FILE}.corrupt-{ts}-{n}")
            };
            let target = dir.join(name);
            if target.exists() {
                continue;
            }
            fs::rename(&self.path, &target)?;
            return Ok(target);
        }
        Err(StateError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "corrupt 备份名耗尽",
        )))
    }
}

fn create_private(path: &Path) -> io::Result<File> {
    let open = || {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(path)
    };
    match open() {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_file(path)?;
            open()
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("weixin-state-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("建临时目录");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample() -> State {
        let mut state = State {
            bot_token: "tok-1".to_string(),
            base_url: "https://example.invalid".to_string(),
            ilink_user_id: "user-1".to_string(),
            logged_in_at: 1_700_000_000,
            allowed_users: vec!["wxid_a".to_string(), "wxid_b".to_string()],
            ..State::default()
        };
        state.users.insert(
            "wxid_a".to_string(),
            UserState {
                session_id: "sess-1".to_string(),
                context_token: "ctx-1".to_string(),
                typing_ticket: "ticket-1".to_string(),
                ticket_ts: 1_700_000_100,
                generation: 3,
                updated_at: 1_700_000_200,
                cwd: "/tmp/wx".to_string(),
            },
        );
        state
    }

    fn json(state: &State) -> serde_json::Value {
        serde_json::to_value(state).expect("序列化")
    }

    #[test]
    fn write_then_read_roundtrip_and_mode_0600() {
        let dir = TempDir::new("roundtrip");
        let file = StateFile::open(dir.path()).expect("open");
        let state = sample();
        file.write(&state).expect("write");

        let back = file.read().expect("read");
        assert_eq!(json(&state), json(&back));

        let mode = fs::metadata(dir.path().join(STATE_FILE))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "权限应为 0600，实际 {mode:o}");
    }

    #[test]
    fn atomic_write_leaves_no_tmp_file() {
        let dir = TempDir::new("atomic");
        let file = StateFile::open(dir.path()).expect("open");
        file.write(&State::default()).expect("write 1");
        assert!(!dir.path().join(TMP_FILE).exists(), "第一次写残留 tmp");
        file.write(&sample()).expect("write 2");
        assert!(!dir.path().join(TMP_FILE).exists(), "第二次写残留 tmp");

        // 残留的 tmp 不该让下一次写失败
        fs::write(dir.path().join(TMP_FILE), b"stale").expect("造陈旧 tmp");
        file.write(&sample()).expect("写第三个");
        assert!(!dir.path().join(TMP_FILE).exists(), "陈旧 tmp 未清理");
    }

    #[test]
    fn corrupt_json_is_quarantined_and_reads_default() {
        let dir = TempDir::new("corrupt");
        let file = StateFile::open(dir.path()).expect("open");
        let broken = "{ not json at all";
        fs::write(dir.path().join(STATE_FILE), broken).expect("写坏文件");

        let state = file.read().expect("坏文件不报错");
        assert_eq!(json(&State::default()), json(&state));

        let backups: Vec<PathBuf> = fs::read_dir(dir.path())
            .expect("列目录")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("state.json.corrupt-"))
            })
            .collect();
        assert_eq!(backups.len(), 1, "应留下一个 corrupt 备份：{backups:?}");
        assert_eq!(fs::read_to_string(&backups[0]).expect("读备份"), broken);
    }

    #[test]
    fn second_open_is_locked_until_first_dropped() {
        let dir = TempDir::new("lock");
        let first = StateFile::open(dir.path()).expect("第一次 open");
        match StateFile::open(dir.path()) {
            Err(StateError::Locked(path)) => {
                assert!(
                    path.to_string_lossy().contains(LOCK_FILE),
                    "锁路径：{path:?}"
                );
            }
            other => panic!("第二次 open 应 Locked，实际 {:?}", other.map(|_| "ok")),
        }
        drop(first);
        StateFile::open(dir.path()).expect("drop 后可再次 open");
    }

    #[test]
    fn missing_file_reads_default() {
        let dir = TempDir::new("missing");
        let file = StateFile::open(dir.path()).expect("open");
        let state = file.read().expect("read");
        assert!(state.bot_token.is_empty());
        assert!(state.allowed_users.is_empty(), "缺失即空 vec = 拒绝所有人");
        assert!(state.users.is_empty());
        assert!(!dir.path().join(STATE_FILE).exists());
    }

    #[test]
    fn legacy_user_json_without_cwd_reads_as_empty() {
        let dir = TempDir::new("legacy-cwd");
        let file = StateFile::open(dir.path()).expect("open");
        fs::write(
            dir.path().join(STATE_FILE),
            br#"{"users":{"wxid_a":{"session_id":"sess-1","generation":2}}}"#,
        )
        .expect("写旧版文件");

        let state = file.read().expect("旧文件可读");
        assert_eq!(state.users["wxid_a"].session_id, "sess-1");
        assert_eq!(state.users["wxid_a"].cwd, "", "缺字段即未设置");
    }

    #[test]
    fn update_keeps_other_fields() {
        let dir = TempDir::new("update");
        let file = StateFile::open(dir.path()).expect("open");
        file.write(&sample()).expect("write");

        let after = file
            .update(|s| {
                s.bot_token = "tok-2".to_string();
            })
            .expect("update");
        assert_eq!(after.bot_token, "tok-2");
        assert_eq!(after.ilink_user_id, "user-1");
        assert_eq!(after.logged_in_at, 1_700_000_000);
        assert_eq!(
            after.allowed_users,
            vec!["wxid_a".to_string(), "wxid_b".to_string()]
        );
        assert_eq!(after.users["wxid_a"].generation, 3);

        let back = file.read().expect("read");
        assert_eq!(json(&after), json(&back));
    }
}
