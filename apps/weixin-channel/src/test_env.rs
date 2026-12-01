//! 测试用的进程级 env 互斥与恢复：`set_var` 与并发 `getenv` 存在数据竞争，故改写 env 的测试必须走 [`env_lock`] + [`EnvRestore`]。

use std::sync::{Mutex, MutexGuard, OnceLock};

/// 取唯一的进程级 env 锁；中毒时取回内部值继续。
pub(crate) fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 记录环境变量原值，`Drop` 时恢复；调用方须先持 [`env_lock`]。
pub(crate) struct EnvRestore {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    pub(crate) fn capture(keys: &[&'static str]) -> Self {
        EnvRestore {
            saved: keys.iter().map(|k| (*k, std::env::var_os(k))).collect(),
        }
    }

    /// 记下原值后写入新值。
    pub(crate) fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let saved = EnvRestore::capture(&[key]);
        // SAFETY: 调用方持有 env_lock，独占进程环境变量的修改与恢复。
        unsafe { std::env::set_var(key, value) };
        saved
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
