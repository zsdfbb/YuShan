//! `__fsop` 子命令的宿主侧入口：它就是**在沙箱里**做那一次 fs 操作的那个进程。
//!
//! 参数与回显协议全部定义在 `ys_tools_basic::fsop`（唯一真值在此），本模块只把 argv 交过去、把结果写出去。
//! 这条路径不读 `config.toml`、不建 tokio runtime、不连模型 —— 它比 `main` 里的一切都早返回。

use std::path::PathBuf;
use std::sync::OnceLock;

/// 本进程的可执行文件路径（`main` 启动时登记一次）：文件类工具的子进程就是它。
static EXE: OnceLock<PathBuf> = OnceLock::new();

/// `main` 已经试着登记过（无论成败）—— 它区分「测试二进制（从不登记、≠ 进入真实运行）」
/// 与「生产里 `current_exe()` 失败」（后者必须 fail-closed，不得默默退回主进程）。
static RESOLVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 登记本进程的可执行文件 —— 生产装配注入沙箱文件执行者时只认这一处登记。
pub fn install_exe(path: PathBuf) {
    let _ = EXE.set(path);
    RESOLVED.store(true, std::sync::atomic::Ordering::Release);
}

/// 标记「已尝试登记但拿不到自身路径」（`current_exe()` 失败）—— 调用方据此 fail-closed。
pub fn mark_unresolved() {
    RESOLVED.store(true, std::sync::atomic::Ordering::Release);
}

/// 已登记的可执行文件；`None` ⇒ 未登记。
pub fn installed_exe() -> Option<PathBuf> {
    EXE.get().cloned()
}

/// `main` 是否已尝试过登记（生产下恒为真；测试二进制里为假）。
pub fn exe_step_ran() -> bool {
    RESOLVED.load(std::sync::atomic::Ordering::Acquire)
}

/// 早退处理：做那一次 fs 操作并把结果 + 退出码交出去，**不返回**。
pub fn run(args: &[String]) -> ! {
    let served = ys_tools_basic::fsop::serve(args);
    ys_tools_basic::fsop::emit(&served)
}
