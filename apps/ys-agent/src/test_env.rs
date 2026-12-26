//! 测试用的进程级 env 互斥与恢复：`set_var` 与并发 `getenv` 存在数据竞争（Rust 2024 因此标为 unsafe），故所有改写 env 的测试都必须走 [`env_lock`] + [`EnvRestore`]。

// 部分助手只被 unix 限定的用例消费，Windows 上会空悬。
#![cfg_attr(not(unix), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// 沙箱「可写区之外」的探针目录：在仓库 `./tmp/outside`。
///
/// 必须落在 TMPDIR（`./tmp/tmpdir`）与 workspace 之外（两平台都把 TMPDIR 列为可写），
/// 又不得写用户 `$HOME`。
pub(crate) fn outside_tmpdir(tag: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tmp/outside");
    let _ = std::fs::create_dir_all(&root);
    root.join(format!(
        "yushan_{tag}_{}_{}.txt",
        std::process::id(),
        nanos()
    ))
}

/// 纳秒级序号：并发用例同名会互相覆盖。
fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// 获取唯一的进程级 env 锁；中毒时取回内部值继续（断言失败不应让后续测试连锁失败）。
pub(crate) fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 记录若干环境变量原值，`Drop` 时恢复（断言 panic 也能恢复）；调用方须先持 [`env_lock`]。
pub(crate) struct EnvRestore {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    /// 记录 `keys` 在当前进程中的原值。
    pub(crate) fn capture(keys: &[&'static str]) -> Self {
        EnvRestore {
            saved: keys.iter().map(|k| (*k, std::env::var_os(k))).collect(),
        }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        // SAFETY: 调用方持有 env_lock，独占进程环境变量的修改与恢复。
        unsafe {
            for (key, value) in &self.saved {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}
