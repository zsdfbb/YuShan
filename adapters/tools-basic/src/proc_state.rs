//! 进程存活探测的共享内核 —— **不 spawn `ps`**（受限环境里 `ps` 会被拒，而内核 API 仍可用）。

/// 一个 pid 的存活状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcState {
    /// 还在运行。
    Running,
    /// 已退出但未被收尸（僵尸）。
    Zombie,
    /// 查无此进程（已消失或已收尸）。
    Gone,
    /// 探测本身失败 —— **不得**当成已结束。
    Unknown,
}

/// 查询 `pid` 的存活状态。
#[cfg(target_os = "macos")]
pub fn proc_state(pid: u32) -> ProcState {
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if ret != 0 {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => return ProcState::Gone,
            // 别人的进程：存在但不可发信号，继续查状态。
            Some(libc::EPERM) => {}
            _ => return ProcState::Unknown,
        }
    }
    let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdshortinfo as *mut libc::c_void,
            size,
        )
    };
    if n == size {
        return if info.pbsi_status == libc::SZOMB {
            ProcState::Zombie
        } else {
            ProcState::Running
        };
    }
    // 僵尸没有 task 可查：`proc_pidinfo` 返回 0 + ESRCH，而 `kill(pid, 0)` 仍成功。
    if n == 0 && ret == 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return ProcState::Zombie;
    }
    ProcState::Unknown
}

/// 查询 `pid` 的存活状态（Linux 走 `/proc`）。
#[cfg(target_os = "linux")]
pub fn proc_state(pid: u32) -> ProcState {
    // `/proc/<pid>/stat` 第 3 列是状态字符：`Z` / `X` 为已退出。
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        // 读不到：可能已消失，也可能是别人的进程（EPERM）⇒ 用 kill 区分。
        let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
        return if ret != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            ProcState::Gone
        } else {
            ProcState::Unknown
        };
    };
    match stat.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()) {
        Some('Z') | Some('X') => ProcState::Zombie,
        Some(_) => ProcState::Running,
        None => ProcState::Unknown,
    }
}

/// 查询 `pid` 的存活状态（其它 unix 只有 `kill(pid, 0)`，分不出僵尸）。
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
pub fn proc_state(pid: u32) -> ProcState {
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    match ret {
        0 => ProcState::Running,
        _ if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) => ProcState::Gone,
        _ if std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) => {
            ProcState::Running
        }
        _ => ProcState::Unknown,
    }
}

/// 查询 `pid` 的存活状态（Windows：`OpenProcess` + 零超时等待）。
#[cfg(windows)]
pub fn proc_state(pid: u32) -> ProcState {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    // SAFETY: 只取一个 SYNCHRONIZE 句柄，不读写目标进程内存。
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        // 打不开只有两种可能：进程已不在（ERROR_INVALID_PARAMETER）或无权访问（仍存在）。
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(87) => ProcState::Gone,
            Some(5) => ProcState::Running,
            _ => ProcState::Unknown,
        };
    }
    // SAFETY: `handle` 刚由 `OpenProcess` 取得且未关闭；0ms 即只查当前状态。
    let waited = unsafe { WaitForSingleObject(handle, 0) };
    // SAFETY: 同上，句柄只关一次。
    unsafe { CloseHandle(handle) };
    if waited == WAIT_TIMEOUT {
        ProcState::Running
    } else {
        ProcState::Gone
    }
}

/// 查询 `pid` 的存活状态（其它非 unix 平台不支持）。
#[cfg(not(any(unix, windows)))]
pub fn proc_state(_pid: u32) -> ProcState {
    ProcState::Unknown
}

/// 读 `pid` 的命令行原文（argv 与执行路径；macOS 的块里还含环境）；读不到返回 `None`。
#[cfg(target_os = "macos")]
pub fn proc_cmdline(pid: u32) -> Option<String> {
    let mut mib: [libc::c_int; 3] = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    // 先问需要多大（`oldp == NULL`），再按真实大小取。
    let mut size: libc::size_t = 0;
    let probe = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if probe != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let n = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if n != 0 || size == 0 || size > buf.len() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&buf[..size])
            .replace('\0', " "),
    )
}

/// 读 `pid` 的命令行（`/proc/<pid>/cmdline`，NUL 分隔）。
#[cfg(target_os = "linux")]
pub fn proc_cmdline(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(String::from_utf8_lossy(&raw).replace('\0', " "))
}

/// 读 `pid` 的命令行（其它平台不支持）。
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn proc_cmdline(_pid: u32) -> Option<String> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// 起一个可识别的子进程（`sleep` + 唯一秒数），返回其 `Child` 与标记。
    fn spawn_marked() -> (std::process::Child, String) {
        let secs = 900_000u64
            + std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos() as u64;
        let marker = format!("sleep {secs}");
        let child = Command::new("sleep")
            .arg(secs.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        (child, marker)
    }

    fn wait_state(pid: u32, want: ProcState) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if proc_state(pid) == want {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `/proc/<pid>/cmdline` 在 fork 之后、exec 之前是空串（WSL2 / 高负载下可占数十毫秒），
    /// 刚 spawn 就只读一次会概率拿到空串 ⇒ 与 `wait_state` 同口径轮询到非空再断言。
    #[cfg(target_os = "linux")]
    fn wait_cmdline(pid: u32) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match proc_cmdline(pid) {
                Some(cmd) if !cmd.trim().is_empty() => return Some(cmd),
                _ if Instant::now() >= deadline => return proc_cmdline(pid),
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    /// 活着的进程判为 `Running`，且命令行能按标记认出它。
    #[test]
    fn running_process_is_detected_with_its_cmdline() {
        let (mut child, marker) = spawn_marked();
        let pid = child.id();
        assert!(
            wait_state(pid, ProcState::Running),
            "刚起来的 sleep 应为 Running"
        );
        #[cfg(target_os = "linux")]
        let cmdline = wait_cmdline(pid).expect("应读得到命令行");
        #[cfg(not(target_os = "linux"))]
        let cmdline = proc_cmdline(pid).expect("应读得到命令行");
        assert!(
            cmdline.contains(&marker),
            "命令行应含 `{marker}`：{cmdline}"
        );

        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        let _ = wait_state(pid, ProcState::Zombie);
        // 收尸后必须报 `Gone`（不再占 pid）。
        child.wait().expect("收尸");
        assert!(
            wait_state(pid, ProcState::Gone),
            "收尸后应判为 Gone：{:?}",
            proc_state(pid)
        );
    }

    /// 未收尸的子进程判为 `Zombie`（而非 `Gone`）—— 「杀组前组长还占着 pid」的判据靠它。
    #[test]
    fn unreaped_child_is_zombie_not_gone() {
        let (mut child, _) = spawn_marked();
        let pid = child.id();
        assert!(wait_state(pid, ProcState::Running));
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        assert!(
            wait_state(pid, ProcState::Zombie),
            "退出但未收尸应为 Zombie：{:?}",
            proc_state(pid)
        );
        child.wait().expect("收尸");
    }

    /// 从不存在的 pid 报 `Gone`，不 panic。
    #[test]
    fn unused_pid_is_gone() {
        // 取一个刚结束的 pid：收尸之后必然 Gone。
        let (mut child, _) = spawn_marked();
        let pid = child.id();
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        child.wait().expect("收尸");
        assert!(wait_state(pid, ProcState::Gone), "{:?}", proc_state(pid));
        assert!(
            proc_cmdline(pid).is_none(),
            "gone 进程读不到命令行"
        );
    }
}
