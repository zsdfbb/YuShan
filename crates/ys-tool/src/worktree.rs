//! 受管工作区解析器：只有 1 个同步方法，无 IO、不引 tokio。

use std::path::PathBuf;

/// 受管工作区解析器：名字 → 已校验且存在的树落点（不存在则建）。
pub trait WorktreeResolver: Send + Sync {
    fn resolve(&self, name: &str) -> Result<PathBuf, String>;
}
