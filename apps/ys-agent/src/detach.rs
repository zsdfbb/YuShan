//! 让直接 spawn 的子进程脱离控制终端：`setsid` 建新会话与新进程组，子进程此后打不开 `/dev/tty`。

use std::process::Command;

/// 在 `pre_exec` 里 `setsid()`；非 unix 平台无控制终端概念，留空实现。
#[cfg(unix)]
pub(crate) fn detach_from_terminal(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: 闭包在 fork 后、exec 前执行，只调 setsid(2) 一个 async-signal-safe 的纯 syscall。
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn detach_from_terminal(_cmd: &mut Command) {}
