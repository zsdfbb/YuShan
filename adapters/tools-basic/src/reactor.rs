//! 内核通知收尸器（Linux pidfd+epoll、macOS kqueue）；fd 归 reactor 独占，收尸必先 `EPOLL_CTL_DEL` 再 `close`（fork 到 exec 的子进程也持同一 pidfd）。

use std::io;
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex};
use std::thread;

use super::process_pool::{PoolError, ProcessPool, ReactorGuard};

/// 常驻收尸器；`Drop` 时唤醒全部等待者并结束线程。
pub struct ExitReactor {
    /// epoll（Linux）/ kqueue（macOS）实例。
    fd: RawFd,
    /// 唤醒管道的读端与写端都由本结构持有，`Drop` 时一起关。
    wake_read: RawFd,
    wake_write: RawFd,
    stop: Arc<Mutex<bool>>,
    handle: Option<thread::JoinHandle<()>>,
}

/// 唤醒管道两端；两端都带 `FD_CLOEXEC`，不让子进程继承（否则读端永不 EOF）。
#[cfg(unix)]
fn wake_pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    #[cfg(target_os = "linux")]
    // SAFETY: fds 是本栈帧的合法数组，pipe2 写入两个 fd。
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(target_os = "linux"))]
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    for fd in fds {
        // SAFETY: fd 是刚建好的管道端；F_SETFD 只设标志位。
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            let err = io::Error::last_os_error();
            // SAFETY: 两端都是本函数持有的有效 fd。
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(err);
        }
    }
    Ok((fds[0], fds[1]))
}

impl ExitReactor {
    /// 启动期创建；注册失败返回 `ReactorUnavailable { errno }`。
    pub fn start(pool: Arc<ProcessPool>) -> Result<Arc<Self>, PoolError> {
        #[cfg(target_os = "linux")]
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        #[cfg(target_os = "macos")]
        let fd = unsafe { libc::kqueue() };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let fd = -1;
        if fd < 0 {
            return Err(PoolError::ReactorUnavailable {
                errno: io::Error::last_os_error().raw_os_error().unwrap_or(0),
            });
        }
        #[cfg(unix)]
        let wake = match wake_pipe() {
            Ok(pair) => pair,
            Err(e) => {
                let errno = e.raw_os_error().unwrap_or(0);
                unsafe { libc::close(fd) };
                return Err(PoolError::ReactorUnavailable { errno });
            }
        };
        #[cfg(not(unix))]
        let wake = (0 as RawFd, 0 as RawFd);
        let (wake_read, wake_write) = wake;

        let stop = Arc::new(Mutex::new(false));
        let stop2 = Arc::clone(&stop);
        #[cfg(target_os = "linux")]
        let install = unsafe {
            let mut ev: libc::epoll_event = std::mem::zeroed();
            ev.events = libc::EPOLLIN as u32;
            ev.u64 = 0;
            libc::epoll_ctl(fd, libc::EPOLL_CTL_ADD, wake_read, &mut ev)
        };
        #[cfg(target_os = "macos")]
        let install = unsafe {
            let mut ev: libc::kevent = std::mem::zeroed();
            ev.ident = wake_read as usize;
            ev.filter = libc::EVFILT_READ;
            ev.flags = libc::EV_ADD;
            libc::kevent(fd, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null())
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let install = -1;
        if install < 0 {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            unsafe {
                libc::close(wake_read);
                libc::close(wake_write);
                libc::close(fd);
            }
            return Err(PoolError::ReactorUnavailable { errno });
        }
        let guard = ReactorGuard::new(Arc::clone(&pool));
        let handle = thread::Builder::new()
            .name("ys-process-reactor".to_string())
            .spawn(move || {
                let _guard = guard;
                run_loop(fd, wake_read, stop2, pool);
            })
            .map_err(|e| PoolError::ReactorUnavailable {
                errno: e.raw_os_error().unwrap_or(0),
            })?;
        Ok(Arc::new(Self {
            fd,
            wake_read,
            wake_write,
            stop,
            handle: Some(handle),
        }))
    }

    /// 注册一个受管子进程：reactor 自己开 pidfd 并独自持有、关闭（调用方只交 pid）。
    pub fn register(&self, pid: u32) -> Result<(), PoolError> {
        #[cfg(target_os = "linux")]
        {
            // pidfd_open 恒带 O_CLOEXEC（man:pidfd_open(2)），子进程 exec 时不会带走它。
            let watch = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as i32, 0) as RawFd };
            if watch < 0 {
                return Err(PoolError::ReactorUnavailable {
                    errno: io::Error::last_os_error().raw_os_error().unwrap_or(0),
                });
            }
            let rc = unsafe {
                let mut ev: libc::epoll_event = std::mem::zeroed();
                ev.events = libc::EPOLLIN as u32;
                ev.u64 = ((watch as u64) << 32) | (pid as u64);
                libc::epoll_ctl(self.fd, libc::EPOLL_CTL_ADD, watch, &mut ev)
            };
            if rc < 0 {
                let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
                unsafe { libc::close(watch) };
                return Err(PoolError::ReactorUnavailable { errno });
            }
            Ok(())
        }
        #[cfg(target_os = "macos")]
        {
            let rc = unsafe {
                let mut ev: libc::kevent = std::mem::zeroed();
                ev.ident = pid as usize;
                ev.filter = libc::EVFILT_PROC;
                ev.flags = libc::EV_ADD | libc::EV_ONESHOT;
                ev.fflags = libc::NOTE_EXIT;
                libc::kevent(self.fd, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null())
            };
            if rc < 0 {
                return Err(PoolError::ReactorUnavailable {
                    errno: io::Error::last_os_error().raw_os_error().unwrap_or(0),
                });
            }
            Ok(())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = pid;
            Ok(())
        }
    }
}

impl Drop for ExitReactor {
    fn drop(&mut self) {
        *self.stop.lock().unwrap() = true;
        let byte = 1u8;
        unsafe {
            libc::write(self.wake_write, &byte as *const u8 as *const libc::c_void, 1);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        unsafe {
            libc::close(self.wake_read);
            libc::close(self.wake_write);
            libc::close(self.fd);
        }
    }
}

/// Linux：`waitid` 的结果分类。
#[cfg(target_os = "linux")]
enum Reaped {
    /// 已收尸，附 `waitpid` 口径的原始状态字。
    Exited(i32),
    /// 进程已被别人收走（`ECHILD` / fd 失效）：未知状态，但仍要归还名额。
    Gone,
    /// 通知到了但还没退出（伪唤醒）：保持注册，不关 fd。
    NotYet,
}

/// 用 pidfd 收尸：把 `si_code` / `si_status` 折成 `ExitStatusExt::from_raw` 吃得下的 waitpid 状态字。
#[cfg(target_os = "linux")]
fn reap_pidfd(watch: RawFd) -> Reaped {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PIDFD,
            watch as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG,
        )
    };
    if rc < 0 {
        let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return match errno {
            libc::EINTR => Reaped::NotYet,
            _ => Reaped::Gone,
        };
    }
    if unsafe { info.si_pid() } == 0 {
        return Reaped::NotYet;
    }
    let raw = unsafe { info.si_status() };
    let code = info.si_code;
    let word = match code {
        libc::CLD_EXITED => (raw & 0xff) << 8,
        libc::CLD_KILLED => raw & 0x7f,
        libc::CLD_DUMPED => (raw & 0x7f) | 0x80,
        _ => (raw & 0xff) << 8,
    };
    Reaped::Exited(word)
}

#[cfg(target_os = "linux")]
fn run_loop(fd: RawFd, wake_read: RawFd, stop: Arc<Mutex<bool>>, pool: Arc<ProcessPool>) {
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 64];
    loop {
        let n = unsafe { libc::epoll_wait(fd, events.as_mut_ptr(), events.len() as i32, -1) };
        if n < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        for ev in events.iter().take(n as usize) {
            if ev.u64 == 0 {
                let mut buf = [0u8; 64];
                unsafe { libc::read(wake_read, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if *stop.lock().unwrap() {
                    return;
                }
                continue;
            }
            let pid = (ev.u64 & 0xffff_ffff) as u32;
            let watch = (ev.u64 >> 32) as RawFd;
            let status = match reap_pidfd(watch) {
                Reaped::NotYet => continue,
                Reaped::Exited(word) => Some(word),
                Reaped::Gone => None,
            };
            // 先摘链再关：fork 期间的子进程也持着同一 fd，只 close 摘不掉 epoll 表项。
            unsafe {
                libc::epoll_ctl(fd, libc::EPOLL_CTL_DEL, watch, std::ptr::null_mut());
                libc::close(watch);
            }
            pool.finish_pid(pid, status);
        }
    }
}

#[cfg(target_os = "macos")]
fn run_loop(fd: RawFd, wake_read: RawFd, stop: Arc<Mutex<bool>>, pool: Arc<ProcessPool>) {
    let mut events = [libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }; 64];
    loop {
        let n = unsafe {
            libc::kevent(
                fd,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as i32,
                std::ptr::null(),
            )
        };
        if n < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        for ev in events.iter().take(n as usize) {
            let (filter, ident) = (ev.filter, ev.ident);
            if filter == libc::EVFILT_READ && ident == wake_read as usize {
                let mut buf = [0u8; 64];
                unsafe { libc::read(wake_read, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if *stop.lock().unwrap() {
                    return;
                }
                continue;
            }
            let pid = ident as u32;
            let mut status: libc::c_int = 0;
            let rc = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
            let status = (rc > 0).then_some(status);
            pool.finish_pid(pid, status);
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn run_loop(_fd: RawFd, _wake_read: RawFd, _stop: Arc<Mutex<bool>>, _pool: Arc<ProcessPool>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// T8：内核通知路径下子进程退出即归还名额并写回原始 wait 状态字，不留受管 Z 僵尸。
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn t8_reactor_reaps_child_and_releases_slot() {
        let pool = Arc::new(ProcessPool::new(2));
        let reactor = ExitReactor::start(Arc::clone(&pool)).unwrap();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exit 7")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let permit = pool.acquire_sync(Duration::from_secs(1)).unwrap();
        pool.track(permit, pid);
        reactor.register(pid).unwrap();
        // 不调 child.wait()：由 reactor 收尸，验证名额不依赖调用方等待。
        let deadline = Instant::now() + Duration::from_secs(3);
        while pool.exit_status_of(pid).flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            pool.exit_status_of(pid),
            Some(Some(7 << 8)),
            "reactor 必须写回真实 wait 状态"
        );
        assert_eq!(pool.in_use(), 1, "收尸后名额必须归还");
        let _ = child.wait();
    }

    /// 同一个 pid 注册后只处理一次：事件处理完即摘链关 fd，不再重复投递（回归：同一事件被无限重投）。
    #[cfg(target_os = "linux")]
    #[test]
    fn t16_exit_event_is_delivered_once() {
        let pool = Arc::new(ProcessPool::new(4));
        let reactor = ExitReactor::start(Arc::clone(&pool)).unwrap();
        let mut kids: Vec<std::process::Child> = Vec::new();
        let mut pids: Vec<u32> = Vec::new();
        for _ in 0..3 {
            let child = Command::new("sh")
                .arg("-c")
                .arg("exit 0")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id();
            let permit = pool.acquire_sync(Duration::from_secs(1)).unwrap();
            pool.track(permit, pid);
            reactor.register(pid).unwrap();
            pids.push(pid);
            kids.push(child);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while pids.iter().any(|p| pool.exit_status_of(*p).flatten().is_none())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(pool.in_use(), 1, "三个子进程收完后只剩宿主");
        // 事件不再重投：再过一会儿名额数不会继续往下掉（宿主那 1 个不能被误还）。
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(pool.in_use(), 1, "重复事件不得压低在跑数");
        for child in &mut kids {
            let _ = child.wait();
        }
    }
}
