//! `__fsop` 子命令的宿主侧入口：它就是**在沙箱里**做那一次 fs 操作的那个进程。
//!
//! 参数与回显协议全部定义在 `ys_tools_basic::fsop`（唯一真值在此），本模块只把 argv 交过去、把结果写出去。
//! 这条路径不读 `config.toml`、不建 tokio runtime、不连模型 —— 它比 `main` 里的一切都早返回。

use std::path::PathBuf;
use std::sync::OnceLock;

/// 本进程的可执行文件路径（`main` 启动时登记一次）：文件类工具的子进程就是它。
static EXE: OnceLock<PathBuf> = OnceLock::new();

/// 登记本进程的可执行文件 —— 生产装配注入沙箱文件执行者时只认这一处登记（未登记 ⇒ 不注入）。
pub fn install_exe(path: PathBuf) {
    let _ = EXE.set(path);
}

/// 已登记的可执行文件；`None` ⇒ 未登记（测试二进制里从不登记，工具保留进程内直通）。
pub fn installed_exe() -> Option<PathBuf> {
    EXE.get().cloned()
}

/// 早退处理：做那一次 fs 操作并把结果 + 退出码交出去，**不返回**。
pub fn run(args: &[String]) -> ! {
    let served = ys_tools_basic::fsop::serve(args);
    ys_tools_basic::fsop::emit(&served)
}
