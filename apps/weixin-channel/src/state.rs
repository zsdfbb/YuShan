//! 状态文件：单实例锁 + 原子写 + 损坏隔离。

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "state.json";
const TMP_PREFIX: &str = "state.json.tmp";
const LOCK_FILE: &str = "state.json.lock";
/// 跨进程短时写锁：单实例锁被 `run` 长期持有，故读改写另用一把锁。
const WRITE_LOCK_FILE: &str = "state.json.write.lock";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 进程内互斥：flock 是 fd 级的，同一 `StateFile` 的两个任务并不互斥。
fn local_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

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
        let file = open_lock_file(path)?;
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

    /// 不取 flock，只开关文件句柄：读侧与 `run` 共存。
    pub fn acquire_read_only(path: &Path) -> Result<File, StateError> {
        open_lock_file(path)
    }

    /// 跨进程写互斥；阻塞等待，持有时间只够一次读改写。
    pub fn acquire_write(path: &Path) -> Result<File, StateError> {
        let file = open_lock_file(path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(StateError::Io(std::io::Error::last_os_error()));
        }
        Ok(file)
    }

    fn open_lock_file(path: &Path) -> Result<File, StateError> {
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(StateError::Io)
    }
}

#[cfg(not(unix))]
mod lock {
    //! Windows：`LockFileEx` —— 与 `flock` 同语义（打开仍成功，冲突靠锁报错）。

    use std::fs::File;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    use super::StateError;

    /// 取独占非阻塞文件锁；句柄 drop（关闭）即释放。
    pub fn acquire(path: &Path) -> Result<File, StateError> {
        let file = open_lock_file(path)?;
        match lock_exclusive(&file, true) {
            Ok(()) => Ok(file),
            // 锁已被占用 = 另一个实例在跑（与 unix 的 EWOULDBLOCK 同义）。
            Err(err) if is_lock_conflict(&err) => Err(StateError::Locked(path.to_path_buf())),
            Err(err) => Err(StateError::Io(err)),
        }
    }

    /// 不取锁，只开关文件句柄：读侧与 `run` 共存。
    pub fn acquire_read_only(path: &Path) -> Result<File, StateError> {
        open_lock_file(path)
    }

    /// 跨进程写互斥；阻塞等待，持有时间只够一次读改写。
    pub fn acquire_write(path: &Path) -> Result<File, StateError> {
        let file = open_lock_file(path)?;
        lock_exclusive(&file, false).map_err(StateError::Io)?;
        Ok(file)
    }

    /// 锁整个文件；`fail_fast` 时不等（已被占用则报错）。
    fn lock_exclusive(file: &File, fail_fast: bool) -> std::io::Result<()> {
        let mut flags = LOCKFILE_EXCLUSIVE_LOCK;
        if fail_fast {
            flags |= LOCKFILE_FAIL_IMMEDIATELY;
        }
        // SAFETY: 全零的 `OVERLAPPED` 即从偏移 0 锁整文件；句柄由 `File` 持有、调用期间有效。
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                flags,
                0,
                u32::MAX,
                u32::MAX,
                &mut OVERLAPPED::default(),
            )
        };
        if ok != 0 {
            return Ok(());
        }
        Err(std::io::Error::last_os_error())
    }

    /// `ERROR_LOCK_VIOLATION` = 别人持着锁（对应 unix 的 `EWOULDBLOCK`）。
    fn is_lock_conflict(err: &std::io::Error) -> bool {
        err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32)
    }

    fn open_lock_file(path: &Path) -> Result<File, StateError> {
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(StateError::Io)
    }
}

pub struct StateFile {
    path: PathBuf,
    // 只用来看住 fd 生命周期，读写一律走 path。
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

    /// 只读打开：不抢 flock，`run` 持排他锁时 status / allow 仍可用。
    /// 读侧安全靠原子写（整份 rename），不需要锁。
    pub fn open_shared(dir: &Path) -> Result<Self, StateError> {
        fs::create_dir_all(dir)?;
        let lock = lock::acquire_read_only(&dir.join(LOCK_FILE))?;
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

    /// 整份覆盖：只给测试造初始状态，生产路径一律走 [`Self::update`]。
    #[cfg(test)]
    pub fn write(&self, state: &State) -> Result<(), StateError> {
        let _guard = local_lock();
        let _cross = lock::acquire_write(&self.dir().join(WRITE_LOCK_FILE))?;
        sweep_stale_tmp(self.dir());
        self.write_locked(state)
    }

    fn write_locked(&self, state: &State) -> Result<(), StateError> {
        let dir = self.dir();
        let tmp = dir.join(tmp_name());
        let mut bytes = serde_json::to_vec_pretty(state)?;
        bytes.push(b'\n');
        {
            let mut file = create_private(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        if let Err(err) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
        // 目录 fsync 只在 unix 有意义：Windows 上 `File::open(dir)` 本身就会被拒。
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok(())
    }

    /// 读改写的整个读改写段都在写锁内，否则后写的会抹掉先写的。
    pub fn update<F: FnOnce(&mut State)>(&self, f: F) -> Result<State, StateError> {
        let _guard = local_lock();
        let _cross = lock::acquire_write(&self.dir().join(WRITE_LOCK_FILE))?;
        sweep_stale_tmp(self.dir());
        let mut state = self.read()?;
        f(&mut state);
        self.write_locked(&state)?;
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

    /// 状态目录；启动横幅要把它打印出来，好让用户知道文件在哪。
    pub fn dir(&self) -> &Path {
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

fn tmp_name() -> String {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{TMP_PREFIX}.{}.{seq}", process::id())
}

/// 清掉上一次性崩溃留下的 tmp；持锁调用，故不会误删在写的文件。
fn sweep_stale_tmp(dir: &Path) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for path in entries.filter_map(|entry| entry.ok().map(|e| e.path())) {
        let stale = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(TMP_PREFIX));
        if stale {
            let _ = fs::remove_file(&path);
        }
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
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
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

        // 0600 是 unix 权限位的概念（Windows 的等价物是 ACL，不由 mode 表达）。
        #[cfg(unix)]
        {
            let mode = fs::metadata(dir.path().join(STATE_FILE))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "权限应为 0600，实际 {mode:o}");
        }
    }

    #[test]
    fn atomic_write_leaves_no_tmp_file() {
        let dir = TempDir::new("atomic");
        let file = StateFile::open(dir.path()).expect("open");
        file.write(&State::default()).expect("write 1");
        assert!(tmp_files(dir.path()).is_empty(), "第一次写残留 tmp");
        file.write(&sample()).expect("write 2");
        assert!(tmp_files(dir.path()).is_empty(), "第二次写残留 tmp");

        // 上一进程崩溃留下的 tmp 不该让下一次写失败，也不该被留着
        let stale = dir.path().join(format!("{TMP_PREFIX}.99999.7"));
        fs::write(&stale, b"stale").expect("造陈旧 tmp");
        file.write(&sample()).expect("写第三个");
        assert!(!stale.exists(), "陈旧 tmp 未清理");
        assert!(
            tmp_files(dir.path()).is_empty(),
            "写完仍有 tmp：{:?}",
            tmp_files(dir.path())
        );
    }

    fn tmp_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .expect("列目录")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(TMP_PREFIX))
            })
            .collect()
    }

    #[test]
    fn concurrent_updates_keep_every_write() {
        let dir = TempDir::new("concurrent-update");
        let file = Arc::new(StateFile::open(dir.path()).expect("open"));
        file.write(&State::default()).expect("write 起点");

        let threads: Vec<_> = (0..16u64)
            .map(|i| {
                let file = Arc::clone(&file);
                std::thread::spawn(move || {
                    file.update(|state| {
                        state.users.insert(
                            format!("wxid_{i}"),
                            UserState {
                                generation: i,
                                ..UserState::default()
                            },
                        );
                    })?;
                    Ok::<(), StateError>(())
                })
            })
            .collect();
        for handle in threads {
            handle.join().expect("线程不 panic").expect("update 不报错");
        }

        let state = file.read().expect("read");
        assert_eq!(
            state.users.len(),
            16,
            "并发 update 丢写入，只剩 {} 条：{:?}",
            state.users.len(),
            {
                let mut keys: Vec<_> = state.users.keys().cloned().collect();
                keys.sort();
                keys
            }
        );
    }

    #[test]
    fn concurrent_writes_never_fail() {
        let dir = TempDir::new("concurrent-write");
        let file = Arc::new(StateFile::open(dir.path()).expect("open"));

        let threads: Vec<_> = (0..16u64)
            .map(|i| {
                let file = Arc::clone(&file);
                std::thread::spawn(move || {
                    let state = State {
                        bot_token: format!("tok-{i}"),
                        ..State::default()
                    };
                    file.write(&state)
                })
            })
            .collect();
        for handle in threads {
            handle
                .join()
                .expect("线程不 panic")
                .expect("并发 write 全部成功");
        }

        let state = file.read().expect("read");
        assert!(
            state.bot_token.starts_with("tok-"),
            "写后内容异常：{:?}",
            state.bot_token
        );
        assert!(
            tmp_files(dir.path()).is_empty(),
            "并发写残留 tmp：{:?}",
            tmp_files(dir.path())
        );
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

    /// drop 后重取排他锁：并行时别的测试 fork 的子进程会短暂继承锁 fd，
    /// fd 关闭后锁要等那个子进程 exec / 退出才释放，故给一个短窗口重试而不是一次断言。
    fn reopen_exclusive(dir: &Path) -> StateFile {
        for _ in 0..200 {
            match StateFile::open(dir) {
                Ok(file) => return file,
                Err(StateError::Locked(_)) => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(err) => panic!("重取排他锁失败：{err:?}"),
            }
        }
        panic!("drop 之后排他锁仍拿不到（等了 2s）");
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
        drop(reopen_exclusive(dir.path()));
    }

    #[test]
    fn shared_open_works_while_exclusive_held() {
        let dir = TempDir::new("shared-while-run");
        let running = StateFile::open(dir.path()).expect("run 持排他锁");
        let mut state = sample();
        state.bot_token = "tok-live".to_string();
        running.write(&state).expect("写入");

        let status = StateFile::open_shared(dir.path()).expect("run 跑着时 status 必须能打开");
        let seen = status.read().expect("run 跑着时 status 必须能读");
        assert_eq!(seen.bot_token, "tok-live");

        let allow = StateFile::open_shared(dir.path()).expect("allow 也要能打开");
        allow
            .update(|state| state.allowed_users.push("wxid_c".to_string()))
            .expect("allow 必须能写 state");
        let back = running.read().expect("run 能看到新白名单");
        assert!(back.allowed_users.contains(&"wxid_c".to_string()));

        // 共享 fd 必须先放（它们持有自己的锁 fd）；否则 drop(running) 后重取排他会撞上它们。
        drop(allow);
        drop(status);
        drop(running);
        drop(reopen_exclusive(dir.path()));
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
