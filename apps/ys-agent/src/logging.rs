//! 极简日志文件：库内部诊断（配置 / 凭证 / 状态解析失败）在 TUI 起来后 stderr 被冲掉，故落 `<logs>/yushan.log`。任何 IO 错误静默忽略。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// 日志目录来源；清理只作用于 [`LogDirSource::Default`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogDirSource {
    Default,
    Override,
}

/// 一次解析得到的日志目录及其来源。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LogDir {
    pub(crate) path: PathBuf,
    pub(crate) source: LogDirSource,
}

/// 进程级日志目录槽：装配期由 `main` 写一次（来自 `ConfigPaths`），此后只读 —— `log()` 无参，
/// 拿不到 `Config` 的调用点（`provider.rs` / `state.rs` / `subagent.rs`）也能拿到正确落点。
static LOG_DIR_SLOT: RwLock<Option<LogDir>> = RwLock::new(None);

/// 装配期定死日志目录（`Override` = 不参与默认目录的清理）。
pub fn set_log_dir(path: PathBuf, source: LogDirSource) {
    if let Ok(mut slot) = LOG_DIR_SLOT.write() {
        *slot = Some(LogDir { path, source });
    }
}

/// 清空槽（仅测试：用例之间不得互传日志目录）。
#[cfg(test)]
pub(crate) fn clear_log_dir() {
    if let Ok(mut slot) = LOG_DIR_SLOT.write() {
        *slot = None;
    }
}

/// 测试用 RAII：设置日志槽并在作用域结束时清空（调用方仍需持 `env_lock` 串行化）。
#[cfg(test)]
pub(crate) struct LogDirGuard;

#[cfg(test)]
impl LogDirGuard {
    pub(crate) fn set(path: PathBuf, source: LogDirSource) -> Self {
        set_log_dir(path, source);
        Self
    }
}

#[cfg(test)]
impl Drop for LogDirGuard {
    fn drop(&mut self) {
        clear_log_dir();
    }
}

/// 解析日志目录：先看装配期写进槽的值，否则 `$HOME/.yushan/logs`（两者都不可得时为 `None`）。
pub(crate) fn resolve_log_dir() -> Option<LogDir> {
    if let Ok(slot) = LOG_DIR_SLOT.read()
        && let Some(dir) = slot.clone()
    {
        return Some(dir);
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(LogDir {
        path: PathBuf::from(home).join(".yushan").join("logs"),
        source: LogDirSource::Default,
    })
}

/// 日志**目录**：槽里的值，否则 `~/.yushan/logs`。
pub fn log_dir() -> Option<PathBuf> {
    resolve_log_dir().map(|dir| dir.path)
}

/// 默认日志文件：`log_dir()/yushan.log`（目录不可得时为 `None`）。
pub fn default_log_path() -> Option<PathBuf> {
    Some(log_dir()?.join("yushan.log"))
}

/// 穿通默认路径追加一条日志；落点由装配期 [`set_log_dir`] 冻结。
pub fn log(msg: &str) {
    if let Some(path) = default_log_path() {
        log_to(&path, msg);
    }
}

/// 追加一条日志到**指定**路径。`log()` 调它 + 默认路径；测试直接调它。
pub fn log_to(path: &Path, msg: &str) {
    // 目录不存在则自建（父目录即 `~/.yushan`）。失败即放弃本次日志。
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    // 写失败同样静默：调用方在读 config.toml / state.toml 的中途，不该被日志打断。
    let _ = writeln!(file, "{} {msg}", timestamp());
}

/// 时间戳前缀 `[unix秒]`；时钟早于 epoch 时退化为 `[?]`。
fn timestamp() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => format!("[{}]", d.as_secs()),
        Err(_) => "[?]".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 测试目录名含**进程内原子序号 + `process::id()`**：并行测试不得撞名。
    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_logging_{name}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 追加语义：两次调用 → 两行（第二次不得覆盖第一次）。
    #[test]
    fn test_log_appends_two_lines() {
        let dir = temp_dir("append");
        let path = dir.join("yushan.log");

        log_to(&path, "first");
        log_to(&path, "second");

        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "两次追加应为两行：{content:?}");
        assert!(lines[0].ends_with("first"), "{}", lines[0]);
        assert!(lines[1].ends_with("second"), "{}", lines[1]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 目录不存在则自建（`~/.yushan/logs/` 那条路径）。
    #[test]
    fn test_log_creates_missing_parent_dirs() {
        let dir = temp_dir("mkdir");
        let path = dir.join("nested").join("deeper").join("yushan.log");
        assert!(!path.parent().unwrap().exists());

        log_to(&path, "hello");

        assert!(path.exists(), "应自建父目录并落盘");
        assert!(std::fs::read_to_string(&path).unwrap().contains("hello"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 变异：把 `let Ok(mut file) = … else { return }` 改成 `.unwrap()` ⇒ panic。
    #[test]
    fn test_log_to_unwritable_target_is_silent() {
        let dir = temp_dir("unwritable");
        // 打开目录作为文件写入在 Unix/macOS 上必然失败。
        log_to(&dir, "should be swallowed");
        // 走到这里没 panic 就是通过；目录内容不受影响。
        assert!(dir.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 变异：把 `create_dir_all(parent).is_err()` 的早退改成 `unwrap()` ⇒ 本测试变红。
    #[test]
    fn test_log_silent_when_parent_is_a_file() {
        let dir = temp_dir("parent_is_file");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"not a dir").unwrap();
        let path = blocker.join("yushan.log");

        log_to(&path, "should be swallowed");

        assert!(blocker.is_file(), "阻塞文件本身不受影响");
        assert!(!path.exists(), "不得在文件下造出日志");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 槽值优先于 `HOME`；槽为空时回落 `$HOME/.yushan/logs` 并标为 `Default`。
    #[test]
    fn test_log_dir_slot_overrides_default_path() {
        let _guard = crate::test_env::env_lock();
        let _env = crate::test_env::EnvRestore::capture(&["HOME", "USERPROFILE"]);
        let dir = temp_dir("log_dir_slot");

        set_log_dir(dir.clone(), LogDirSource::Override);
        assert_eq!(default_log_path(), Some(dir.join("yushan.log")));
        assert_eq!(
            resolve_log_dir(),
            Some(LogDir {
                path: dir.clone(),
                source: LogDirSource::Override,
            })
        );

        // 槽优先于 HOME：即便 HOME 不可得也照样给出路径。
        // SAFETY: 持有 env_lock，独占这两个变量的修改与恢复。
        unsafe { std::env::remove_var("HOME") };
        assert_eq!(default_log_path(), Some(dir.join("yushan.log")));

        // 清槽：有 HOME 时回落默认目录并标为 Default。
        clear_log_dir();
        // SAFETY: 同上。
        unsafe { std::env::set_var("HOME", &dir) };
        assert_eq!(
            resolve_log_dir(),
            Some(LogDir {
                path: dir.join(".yushan").join("logs"),
                source: LogDirSource::Default,
            }),
            "无槽值时应回落 HOME 下的默认目录"
        );

        // 无 HOME 且无槽 ⇒ None，而不是 `./yushan.log`。
        // SAFETY: 同上。
        unsafe {
            std::env::remove_var("HOME");
            std::env::remove_var("USERPROFILE");
        }
        assert_eq!(default_log_path(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 无 HOME 的默认路径：返回 `None` 而不是 panic。
    #[test]
    fn test_default_log_path_without_home() {
        let _guard = crate::test_env::env_lock();
        let _env = crate::test_env::EnvRestore::capture(&["HOME", "USERPROFILE"]);
        clear_log_dir();
        // SAFETY: 持有 env_lock，独占这两个变量的修改与恢复。
        unsafe {
            std::env::remove_var("HOME");
            std::env::remove_var("USERPROFILE");
        }
        assert_eq!(default_log_path(), None);
        log("no-op"); // 不得 panic
    }

    /// 每行以 `[unix秒] ` 开头，且秒数可解析、量级正确（不是 0、不是纳秒）。
    #[test]
    fn test_log_lines_carry_unix_second_prefix() {
        let dir = temp_dir("timestamp");
        let path = dir.join("yushan.log");
        log_to(&path, "msg");

        let content = std::fs::read_to_string(&path).unwrap();
        let line = content.lines().next().unwrap();
        let rest = line
            .strip_prefix('[')
            .expect("应以 `[` 开头")
            .split_once(']')
            .expect("应有闭合 `]`")
            .0;
        let secs: u64 = rest.parse().expect("前缀应为 unix 秒");
        // 2020-01-01 之后、且远小于纳秒级（纳秒约 1.7e18）。
        assert!(secs > 1_577_836_800, "秒数应大于 2020 年：{secs}");
        assert!(secs < 10_000_000_000, "应是秒而非纳秒：{secs}");
        assert_eq!(line, format!("[{secs}] msg"), "{line}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
