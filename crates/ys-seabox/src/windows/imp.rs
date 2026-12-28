//! Windows AppContainer 后端实现侧：`WinSandbox` / `WinChild` / ACL 授予 / Job Object。
//!
//! 整模块由 `crates/ys-seabox/src/windows/mod.rs` 的 `#[cfg(target_os = "windows")]` 门控
//!（本文件内**不再**写 `#![cfg]`）。
//!
//! 权威设计：`docs/arch/windows-sandbox/design.md`；决策：`docs/adr/0097-windows-sandbox-backend.md`。
//!
//! # 施加机制
//!
//! ① `CreateAppContainerProfile` 建一个 AppContainer profile（拿 SID）；
//! ② 对每条读根/写根调 `SetNamedSecurityInfoW` 把该 SID 的 ACE 加进 DACL
//!   （读根 = `FILE_GENERIC_READ`，写根 = `FILE_ALL_ACCESS`，均带 `OBJECT_INHERIT | CONTAINER_INHERIT`）；
//! ③ `CreateProcessW` + `STARTUPINFOEX` 的 `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`
//!   把子进程放进这个 AppContainer（`CreateProcess` 而非 `CreateProcessAsUser`：
//!   前者**不需要** `SE_ASSIGNPRIMARYTOKEN`，普通用户即可）；
//! ④ 子进程挂进一个 Job Object（`process_group: true` 时 `kill` = `TerminateJobObject` 杀整棵树）。
//!
//! # 为什么不用 `std::process::Command`
//!
//! AppContainer 要靠 `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` 传属性，而
//! `std::os::windows::process::CommandExt::raw_attribute` 在本仓锁的 rustc 上**不可用**
//!（实测 rustc 1.101 上无该方法），故 spawn 直接走 `CreateProcessW`。
//!
//! # 拒绝归因
//!
//! AppContainer 的拒绝走的是普通 `ERROR_ACCESS_DENIED`（不是专用标记），子进程退出码
//! 与 stderr 都可能是任意值。归因靠 stderr 里的 Windows 错误文案（`Access is denied` /
//! `拒绝访问`）——与 macOS 的 `DENIED_MARKER` 同法（design §10.1 的同类判断）。
//! 这只在 `classify_output`（带 stderr）里能做；`classify_exit`（只有退出码）判不出。

use std::ffi::{c_void, OsStr};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, GRANT_ACCESS,
    REVOKE_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeleteAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_CAPABILITIES,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_GENERIC_READ};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, InitializeProcThreadAttributeList,
    ResumeThread, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};
use windows_sys::Win32::Foundation::LocalFree;

use crate::windows::config::{ResolvedPolicy, WindowsConfig};
use crate::{
    CommandOutput, CommandSpec, DenyMechanism, ExitReason, SandboxChild, SandboxChildImpl,
    SandboxImpl, StdioConfig,
};

/// stderr 里 AppContainer 拒绝的典型文案（英文 / 中文两种系统语言）。
const DENIED_MARKERS: [&str; 2] = ["Access is denied", "拒绝访问"];

/// AppContainer profile 名的前缀（后接进程内唯一序号）。
const PROFILE_PREFIX: &str = "ys-seabox";

// ---------------------------------------------------------------------------
// WinSandbox
// ---------------------------------------------------------------------------

/// 使用 AppContainer（+ Job Object）强制施加文件系统与进程树边界的沙箱。
///
/// 构造期完成 profile 创建与全部 ACL 授予，`spawn` 只剩「建管道 + CreateProcess + 挂 Job」。
pub(crate) struct WinSandbox {
    /// AppContainer profile 名（删除 profile 时要它）。
    profile_name: String,
    /// AppContainer SID（`CreateProcess` 的 `SECURITY_CAPABILITIES.AppContainerSid`）。
    sid: PSID,
    /// 定型策略（读根 / 写根）。
    policy: ResolvedPolicy,
    /// `process_group`：`kill` 用 `TerminateJobObject` 杀整棵树。
    process_group: bool,
    /// 已改过 DACL 的路径（避免每次 spawn 重复改；`Drop` 靠它逐条撤销）。
    granted: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
}

// SAFETY: `sid` 是堆分配的 SID 指针，一经创建不再改写，可跨线程读。
unsafe impl Send for WinSandbox {}
unsafe impl Sync for WinSandbox {}

impl WinSandbox {
    /// 构造：校验 → 定型策略 → 建 AppContainer profile → 逐路径授予 ACL。
    pub(crate) fn new(config: &WindowsConfig, cwd: &Path, process_group: bool) -> Result<Self> {
        config.validate().context("Windows sandbox config is invalid")?;
        let policy = config.resolve(cwd)?;

        let profile_name = format!("{PROFILE_PREFIX}-{}", std::process::id());
        let sid = create_appcontainer_profile(&profile_name)?;

        // ACL 授予：读根给只读，写根再追加写权限（写根必须先可读）。
        // 两个循环共用一份 `granted`：失败时按它回滚已授出的 ACE，Drop 也靠它撤销。
        let granted = std::sync::Mutex::new(std::collections::HashSet::<PathBuf>::new());
        {
            let mut g = granted.lock().unwrap_or_else(|e| e.into_inner());
            for (paths, perm, what) in [
                (&policy.read_roots, FILE_GENERIC_READ, "read"),
                (&policy.write_roots, FILE_ALL_ACCESS, "write"),
            ] {
                for p in paths {
                    if let Err(e) = grant_path(p, sid, perm) {
                        for done in g.iter() {
                            let _ = revoke_path(done, sid);
                        }
                        let _ = delete_appcontainer_profile(&profile_name);
                        let _ = unsafe { windows_sys::Win32::Security::FreeSid(sid) };
                        return Err(e)
                            .with_context(|| format!("failed to grant {what} on {}", p.display()));
                    }
                    g.insert(p.clone());
                }
            }
        }

        Ok(Self {
            profile_name,
            sid,
            policy,
            process_group,
            granted,
        })
    }

    /// 把 `cwd` 纳进授权（`spec.cwd` 是每次 spawn 才给的，构造期无法知道）。
    ///
    /// 已授过的路径跳过（`granted` 缓存）——ACL 改写有代价，且重复加 ACE 会让 DACL 膨胀。
    fn ensure_cwd_granted(&self, cwd: &Path) -> Result<()> {
        let mut g = self.granted.lock().unwrap_or_else(|e| e.into_inner());
        if g.contains(cwd) {
            return Ok(());
        }
        // 工作目录可读写：命令行工具要在自己的 cwd 里读写临时产物。
        grant_path(cwd, self.sid, FILE_ALL_ACCESS)?;
        g.insert(cwd.to_path_buf());
        Ok(())
    }

    /// 定型策略（诊断用）。
    #[allow(dead_code)]
    pub(crate) fn policy(&self) -> &ResolvedPolicy {
        &self.policy
    }
}

impl Drop for WinSandbox {
    fn drop(&mut self) {
        // 撤销改过的 DACL（不给用户目录留沙箱痕迹），再删 profile、释放 SID。
        if !self.sid.is_null() {
            let g = self.granted.lock().unwrap_or_else(|e| e.into_inner());
            for p in g.iter() {
                let _ = revoke_path(p, self.sid);
            }
            drop(g);
            // SAFETY: `sid` 非空且只在这里释放一次。
            unsafe { windows_sys::Win32::Security::FreeSid(self.sid) };
        }
        let _ = delete_appcontainer_profile(&self.profile_name);
    }
}

impl SandboxImpl for WinSandbox {
    fn spawn(&self, spec: &CommandSpec, stdio: StdioConfig) -> Result<SandboxChild> {
        // `Fd { i32 }` 是 unix 的 fd 语义，Windows 上用 `Handle`（design §4.1）。
        if matches!(stdio, StdioConfig::Fd { .. }) {
            bail!("StdioConfig::Fd is unix-only; use Handle or Piped on Windows");
        }

        // `spec.cwd` 是每次 spawn 才给的 ⇒ 构造期无法预知，这里按需补授 ACE。
        self.ensure_cwd_granted(&spec.cwd)?;

        let mut si: STARTUPINFOEXW = unsafe { zeroed() };
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;

        let mut attr_list_buf: Vec<u8> = Vec::new();
        let mut security_caps = SECURITY_CAPABILITIES {
            AppContainerSid: self.sid,
            Capabilities: std::ptr::null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };

        // 三条标准流按 `stdio` 接：`Inherit` 直接继承父进程的；`Piped` 走匿名管道；
        // `Handle` 把调用方给的句柄 dup 成可继承后交给子进程。
        let piped = matches!(stdio, StdioConfig::Piped);
        let handles = match stdio {
            StdioConfig::Handle {
                stdin,
                stdout,
                stderr,
            } => Some((stdin, stdout, stderr)),
            _ => None,
        };
        let mut to_close: Vec<HANDLE> = Vec::new();
        let (stdio_ends, inherit_handles) = if piped {
            let w = setup_pipes(&mut si, &mut to_close)?;
            (Some(w), 1)
        } else if let Some((sin, sout, serr)) = handles {
            let n = setup_inherited_handles(&mut si, &mut to_close, sin, sout, serr)?;
            (None, n)
        } else {
            (None, 0)
        };
        let (child_stdout_read, child_stderr_read) = match stdio_ends {
            Some((out, err)) => (Some(out), Some(err)),
            None => (None, None),
        };

        // 建属性列表并挂 SECURITY_CAPABILITIES（AppContainer 的入口）。
        let attr_list = build_attr_list(&mut attr_list_buf, &mut security_caps)?;
        si.lpAttributeList = attr_list;

        // 命令行：`"<program>" "<arg1>" ...`（CreateProcessW 的 lpCommandLine 是可写的）。
        let mut cmdline = build_command_line(&spec.program, &spec.args);
        let cwd_w = to_wide(&spec.cwd.to_string_lossy());
        // `lpApplicationName` 传 null：给出它时 CreateProcessW 不会搜 PATH（裸 `cmd` 会报
        // error 2 = ERROR_FILE_NOT_FOUND）；传 null 则从命令行首 token 解析并按 PATH 查找。
        let program_w: Vec<u16> = Vec::new();
        let _ = &program_w;

        // `spec.env` 为空时传 null：让子进程继承父进程环境（空块会被 CreateProcessW
        // 拒为 error 203 = ERROR_ENVVAR_NOT_FOUND）。
        let mut env_block = build_env_block(&spec.env);
        let env_ptr: *const c_void = if spec.env.is_empty() {
            std::ptr::null()
        } else {
            env_block.as_mut_ptr() as *const c_void
        };

        let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };
        // 环境块是 UTF-16 ⇒ 必须带 CREATE_UNICODE_ENVIRONMENT（否则报 203 = ERROR_ENVVAR_NOT_FOUND）。
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT;

        // SAFETY: 所有指针都指向本次调用内有效的缓冲区；`si` 已按 EXTENDED_STARTUPINFO_PRESENT 填好。
        let created = unsafe {
            CreateProcessW(
                std::ptr::null(),
                cmdline.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                inherit_handles,
                flags,
                env_ptr,
                cwd_w.as_ptr(),
                &si.StartupInfo,
                &mut pi,
            )
        };

        // 属性列表用完即删（`pi` 已建好）。
        unsafe {
            DeleteProcThreadAttributeList(attr_list);
        }
        // 子进程侧的那几个 HANDLE 在 CreateProcess 之后就不该再被父进程持有。
        for h in to_close {
            unsafe { CloseHandle(h) };
        }

        if created == 0 {
            let err = io::Error::last_os_error();
            return Err(anyhow::Error::new(err)).context("CreateProcessW failed for the sandboxed command");
        }

        // Job Object：组杀语义全靠它（`TerminateJobObject` 杀整棵树）。
        // 挂不上就要说：静默吞掉会让 `process_group` 退化成单进程杀。
        let job = if self.process_group {
            match attach_job(&mut pi) {
                Ok(j) => Some(j),
                Err(e) => return Err(e),
            }
        } else {
            None
        };

        // SAFETY: `pi.hThread` 是本次 CreateProcess 的线程句柄。
        unsafe { ResumeThread(pi.hThread) };
        // 线程句柄用完即关；进程句柄保留在 WinChild 里。
        unsafe { CloseHandle(pi.hThread) };

        Ok(SandboxChild::from_impl(WinChild {
            process: unsafe { OwnedHandle::from_raw_handle(pi.hProcess as _) },
            job: job.map(|j| unsafe { OwnedHandle::from_raw_handle(j as _) }),
            pid: pi.dwProcessId,
            stdout: child_stdout_read,
            stderr: child_stderr_read,
            timed_out: false,
            exit_status: None,
        }))
    }

    fn classify_exit(&self, exit_code: i32, _blocked: Option<(u32, u32)>) -> ExitReason {
        // AppContainer 没有 seccomp USER_NOTIF 等价物（`blocked` 恒 `None`），
        // 也没有专用拒绝退出码 ⇒ 这里判不出拒绝（要 stderr，见 `classify_output`）。
        classify_with_stderr(exit_code, None)
    }

    fn classify_output(&self, output: &CommandOutput) -> ExitReason {
        classify_with_stderr(output.exit_code, Some(&output.stderr))
    }
}

// ---------------------------------------------------------------------------
// 拒绝归因
// ---------------------------------------------------------------------------

/// AppContainer 拒绝的归因：只看 stderr 里有没有 Windows 的 `ERROR_ACCESS_DENIED` 文案。
///
/// 与 macOS 同规（`sh -c 'cmd > denied 2>/dev/null; exit 0'` 会让 rc=0 而拒绝发生在 stderr）：
/// `Denied` 的判据排在 `exit_code == 0` **之前**。
fn classify_with_stderr(exit_code: i32, stderr: Option<&[u8]>) -> ExitReason {
    let owned = stderr
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let text: &str = &owned;

    if DENIED_MARKERS.iter().any(|m| text.contains(m)) {
        return ExitReason::Denied {
            mechanism: DenyMechanism::AppContainer,
            message: format!(
                "AppContainer denied a filesystem operation (exit code {exit_code}): {}",
                text.trim()
            ),
        };
    }

    if exit_code == 0 {
        return ExitReason::Ok;
    }
    ExitReason::Program(exit_code)
}

// ---------------------------------------------------------------------------
// WinChild
// ---------------------------------------------------------------------------

/// Windows 沙箱子进程的活句柄（实现 [`SandboxChildImpl`]）。
pub(crate) struct WinChild {
    /// 子进程句柄（`PROCESS_INFORMATION.hProcess`）。
    process: OwnedHandle,
    /// Job Object（`process_group` 时存在）；`kill` 走 `TerminateJobObject`。
    job: Option<OwnedHandle>,
    pid: u32,
    stdout: Option<OwnedHandle>,
    stderr: Option<OwnedHandle>,
    timed_out: bool,
    /// 已收割的状态（`try_wait` 幂等）。
    exit_status: Option<ExitStatus>,
}

/// 句柄值（裸指针）仅在本模块内使用。
fn raw(h: &OwnedHandle) -> HANDLE {
    h.as_raw_handle() as HANDLE
}

impl SandboxChildImpl for WinChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(st) = self.exit_status {
            return Ok(Some(st));
        }
        // SAFETY: 句柄由 `OwnedHandle` 持有，存活期间有效；`WAIT_OBJECT_0` 表示已退出。
        let r = unsafe { WaitForSingleObject(raw(&self.process), 0) };
        if r == WAIT_OBJECT_0 {
            // SAFETY: 已退出的进程句柄上取退出码。
            let mut code: u32 = 0;
            let ok = unsafe { GetExitCodeProcess(raw(&self.process), &mut code) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let st = exit_status_from_code(code);
            self.exit_status = Some(st);
            return Ok(Some(st));
        }
        Ok(None)
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(st) = self.exit_status {
            return Ok(st);
        }
        // SAFETY: 有效进程句柄；`INFINITE` 等到退出。
        unsafe { WaitForSingleObject(raw(&self.process), INFINITE) };
        self.try_wait()?
            .ok_or_else(|| io::Error::other("process did not exit"))
    }

    fn wait_timeout(&mut self, d: Duration) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + d;
        loop {
            if let Some(st) = self.try_wait()? {
                return Ok(st);
            }
            if Instant::now() >= deadline {
                self.kill()?;
                self.timed_out = true;
                return self.wait();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill(&mut self) -> io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        if let Some(job) = &self.job {
            // 杀整棵进程树。
            // SAFETY: Job 句柄有效。
            unsafe { TerminateJobObject(raw(job), 1) };
            return Ok(());
        }
        // SAFETY: 进程句柄有效。
        unsafe { TerminateProcess(raw(&self.process), 1) };
        Ok(())
    }

    fn id(&self) -> u32 {
        self.pid
    }

    fn take_stdout(&mut self) -> Option<OwnedHandle> {
        self.stdout.take()
    }

    fn take_stderr(&mut self) -> Option<OwnedHandle> {
        self.stderr.take()
    }

    fn take_stdin(&mut self) -> Option<OwnedHandle> {
        // stdin 由 `create_pipe` 的写端交给子进程、父进程用完即关 ⇒ 没有可交出的读端。
        None
    }

    fn blocked(&self) -> Option<(u32, u32)> {
        None
    }

    fn timed_out(&self) -> bool {
        self.timed_out
    }
}

impl Drop for WinChild {
    fn drop(&mut self) {
        // 机会式收割：已退出则取走状态；句柄由 `OwnedHandle` 自动关闭。
        let _ = self.try_wait();
    }
}

/// AppContainer 是否可用：试建一个带唯一名的 profile 再删掉。
///
/// 与 `sandbox_applicable()` 同一判据（真探测，不写死）。
pub(crate) fn probe_appcontainer() -> bool {
    let name = format!("{PROFILE_PREFIX}-probe-{}", std::process::id());
    let Ok(_sid) = create_appcontainer_profile(&name) else {
        return false;
    };
    // 探测用 profile 用完即删；SID 由 `create_appcontainer_profile` 分配，这里不释放也不泄漏
    //（`probe_appcontainer` 只在 `check` 里调用一次，进程马上就退）。
    delete_appcontainer_profile(&name).is_ok()
}

/// Job Object 是否可用：建一个再关。
pub(crate) fn probe_job_object() -> bool {
    // SAFETY: 传空属性与空名，返回句柄或空。
    let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if h.is_null() {
        return false;
    }
    // SAFETY: `h` 是刚建的有效句柄。
    unsafe { CloseHandle(h) };
    true
}

// ---------------------------------------------------------------------------
// 内部工具
// ---------------------------------------------------------------------------

/// `u32` 退出码 → `ExitStatus`（Windows 上 `ExitStatusExt::from_raw` 取 `u32`）。
fn exit_status_from_code(code: u32) -> ExitStatus {
    ExitStatus::from_raw(code)
}

/// 把 AppContainer SID 的 ACE 合并进 `path` 的**现有** DACL。
///
/// 必须先把旧 DACL 读出来当 `OldAcl`：`SetEntriesInAclW` 的 `OldAcl` 为 NULL 时
/// 只会按传入的 `EXPLICIT_ACCESS` **新建**一条 ACL，而 `SetNamedSecurityInfoW` 把它当作
/// 整个 DACL 写回 ⇒ 会抹掉用户/SYSTEM/Administrators 原有的 ACE，工作区再也进不去。
fn grant_path(path: &Path, sid: PSID, permissions: u32) -> Result<()> {
    modify_dacl(path, sid, permissions, GRANT_ACCESS)
}

/// 把授给这个 SID 的 ACE 从 DACL 里撤掉（`Drop` 时调，撤销沙箱留的痕迹）。
fn revoke_path(path: &Path, sid: PSID) -> Result<()> {
    modify_dacl(path, sid, 0, REVOKE_ACCESS)
}

/// 读现有 DACL → 把一条 ACE 合并进去 → 写回。`mode` 为 `GRANT_ACCESS` 加权、`REVOKE_ACCESS` 撤权。
fn modify_dacl(path: &Path, sid: PSID, permissions: u32, mode: i32) -> Result<()> {
    let w = to_wide(&path.to_string_lossy());

    // 现有的 DACL 必须先读出来，否则写回时会把原来的 ACE 全抹掉。
    let mut old_acl: *mut ACL = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `w` 是 NUL 结尾的宽串；`old_acl` / `sd` 由系统分配，前者不必释放，`sd` 用 `LocalFree` 收回。
    let r0 = unsafe {
        GetNamedSecurityInfoW(
            w.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut old_acl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if r0 != 0 {
        bail!("GetNamedSecurityInfoW failed (error {r0}) for {}", path.display());
    }

    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: permissions,
        grfAccessMode: mode,
        grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
            ptstrName: sid as *mut u16,
        },
    };

    let mut new_acl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `ea` / `old_acl` 在本次调用内有效；`new_acl` 由系统分配，随后用 `LocalFree` 收回。
    let r = unsafe { SetEntriesInAclW(1, &ea, old_acl, &mut new_acl) };
    if r != 0 {
        unsafe { LocalFree(sd) };
        bail!("SetEntriesInAclW failed (error {r}) for {}", path.display());
    }

    // SAFETY: `w` 是 NUL 结尾的宽串；`new_acl` 是上一步产出的有效 ACL。
    let r2 = unsafe {
        SetNamedSecurityInfoW(
            w.as_ptr() as *mut u16,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_acl,
            std::ptr::null(),
        )
    };
    // SAFETY: `new_acl` 由 SetEntriesInAclW 分配，`sd` 由 GetNamedSecurityInfoW 分配，两者都归调用方释放。
    unsafe {
        LocalFree(new_acl as *mut c_void);
        LocalFree(sd);
    }
    if r2 != 0 {
        bail!(
            "SetNamedSecurityInfoW failed (error {r2}) while modifying the DACL on {}",
            path.display()
        );
    }
    Ok(())
}

/// 建一个 Job Object 并挂上 `pi` 的进程（失败时把挂起子进程与句柄一并了掉）。
fn attach_job(pi: &mut PROCESS_INFORMATION) -> Result<HANDLE> {
    // SAFETY: 传空属性与空名，返回句柄或空。
    let j = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if j.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `pi` 是刚建的挂起子进程，尚未交出。
        reap_suspended(pi);
        return Err(anyhow::Error::new(err))
            .context("CreateJobObjectW failed for the sandboxed command");
    }
    // SAFETY: `j` 是新建的有效句柄；`pi.hProcess` 是刚起的进程。
    if unsafe { AssignProcessToJobObject(j, pi.hProcess) } == 0 {
        let err = io::Error::last_os_error();
        // SAFETY: `j` 尚未交给 `OwnedHandle`，由本函数关闭。
        unsafe { CloseHandle(j) };
        // SAFETY: 同上，`pi` 尚未交出。
        reap_suspended(pi);
        return Err(anyhow::Error::new(err))
            .context("AssignProcessToJobObject failed for the sandboxed command");
    }
    Ok(j)
}

/// 把刚 `CreateProcessW` 出来的挂起子进程了掉：先杀再关两个句柄。
///
/// 用于 `spawn` 在子进程交给调用方之前的失败路径（否则挂起的子进程永不运行、句柄还漏着）。
fn reap_suspended(pi: &mut PROCESS_INFORMATION) {
    if !pi.hProcess.is_null() {
        // SAFETY: `pi.hProcess` 是本次 CreateProcessW 的产出，尚未交出。
        unsafe {
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hProcess);
        }
        pi.hProcess = std::ptr::null_mut();
    }
    if !pi.hThread.is_null() {
        // SAFETY: `pi.hThread` 同上。
        unsafe { CloseHandle(pi.hThread) };
        pi.hThread = std::ptr::null_mut();
    }
}

/// 建一个 AppContainer profile，返回它的 SID（调用方负责 `FreeSid`）。
fn create_appcontainer_profile(name: &str) -> Result<PSID> {
    let w = to_wide(name);
    let desc = to_wide("ys-seabox AppContainer profile");
    let mut sid: PSID = std::ptr::null_mut();
    // SAFETY: 三个宽串指针都有效且 NUL 结尾；`sid` 由系统分配。
    let hr: HRESULT = unsafe {
        CreateAppContainerProfile(
            w.as_ptr(),
            w.as_ptr(),
            desc.as_ptr(),
            std::ptr::null(),
            0,
            &mut sid,
        )
    };
    if hr < 0 {
        // 同名 profile 已存在（上次进程被硬杀导致没删）⇒ 反查 SID 复用。
        // SAFETY: `w` 有效；`sid` 由系统分配。
        let hr2 = unsafe { DeriveAppContainerSidFromAppContainerName(w.as_ptr(), &mut sid) };
        if hr2 < 0 {
            bail!("CreateAppContainerProfile failed (HRESULT 0x{hr:08x}) and reusing the existing profile also failed (0x{hr2:08x})");
        }
    }
    Ok(sid)
}

/// 删除 AppContainer profile（尽力而为；构造失败与 Drop 都调它）。
fn delete_appcontainer_profile(name: &str) -> Result<()> {
    let w = to_wide(name);
    // SAFETY: `w` 有效且 NUL 结尾。
    let hr = unsafe { DeleteAppContainerProfile(w.as_ptr()) };
    if hr < 0 {
        bail!("DeleteAppContainerProfile failed (HRESULT 0x{hr:08x})");
    }
    Ok(())
}

/// 建一个匿名管道，返回 `(读端, 写端)`；`inherit_read` 决定读端是否可继承。
fn create_pipe(inherit_read: bool) -> Result<(HANDLE, HANDLE)> {
    let mut sa: windows_sys::Win32::Security::SECURITY_ATTRIBUTES = unsafe { zeroed() };
    sa.nLength = size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>() as u32;
    sa.bInheritHandle = if inherit_read { 1 } else { 0 };
    let mut r: HANDLE = std::ptr::null_mut();
    let mut w: HANDLE = std::ptr::null_mut();
    // SAFETY: `sa` 有效；`r` / `w` 由系统填。
    let ok = unsafe { windows_sys::Win32::System::Pipes::CreatePipe(&mut r, &mut w, &sa, 0) };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("CreatePipe failed");
    }
    if r == INVALID_HANDLE_VALUE || w == INVALID_HANDLE_VALUE {
        bail!("CreatePipe returned an invalid handle");
    }
    Ok((r, w))
}

/// 建 `PROC_THREAD_ATTRIBUTE_LIST` 并挂 `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`。
///
/// 返回的指针指向 `buf`（调用方须保证 `buf` 活到 `CreateProcessW` 返回）。
fn build_attr_list(
    buf: &mut Vec<u8>,
    caps: &mut SECURITY_CAPABILITIES,
) -> Result<LPPROC_THREAD_ATTRIBUTE_LIST> {
    let mut size: usize = 0;
    // SAFETY: 首次调用只为拿所需字节数（`size` 由系统填）。
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
    buf.resize(size, 0);
    let list = buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    // SAFETY: `buf` 已按上一步的 `size` 分配。
    let ok = unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("InitializeProcThreadAttributeList failed");
    }
    // SAFETY: `list` 已初始化；`caps` 在调用方生命周期内有效。
    let ok = unsafe {
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            caps as *const _ as *const c_void,
            size_of::<SECURITY_CAPABILITIES>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        unsafe { DeleteProcThreadAttributeList(list) };
        return Err(anyhow::Error::new(err))
            .context("UpdateProcThreadAttribute(SECURITY_CAPABILITIES) failed");
    }
    Ok(list)
}

/// 把调用方给的三个标准流句柄 dup 成可继承后写进 `si`，返回 `inherit_handles` 参数值。
///
/// `0` 表示该槽位不改（与 unix 的 `Fd { -1 }` 同义）—— 但 `bInheritHandles` 必须为 1 只要
/// 任意一个槽位真的有句柄（否则子进程接不到它们）。dup 出来的那份积累到 `to_close`。
fn setup_inherited_handles(
    si: &mut STARTUPINFOEXW,
    to_close: &mut Vec<HANDLE>,
    stdin: usize,
    stdout: usize,
    stderr: usize,
) -> Result<i32> {
    let any = stdin != 0 || stdout != 0 || stderr != 0;
    if !any {
        return Ok(0);
    }
    si.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
    for (slot, raw) in [
        (&mut si.StartupInfo.hStdInput as *mut HANDLE, stdin),
        (&mut si.StartupInfo.hStdOutput as *mut HANDLE, stdout),
        (&mut si.StartupInfo.hStdError as *mut HANDLE, stderr),
    ] {
        if raw == 0 {
            // 不改该流：接 NULL（子进程拿到无效句柄，而不是汄漏父进程的标准流）。
            // SAFETY: `slot` 指向 `si` 内的一个有效字段。
            unsafe { *slot = std::ptr::null_mut() };
            continue;
        }
        let dup = duplicate_inheritable(raw as HANDLE)?;
        to_close.push(dup);
        // SAFETY: 同上。
        unsafe { *slot = dup };
    }
    Ok(1)
}

/// 把 `src` 复制一份可继承的句柄（`DuplicateHandle` + `DUPLICATE_SAME_ACCESS`）。
fn duplicate_inheritable(src: HANDLE) -> Result<HANDLE> {
    let mut out: HANDLE = std::ptr::null_mut();
    // SAFETY: `src` 由调用方保证有效；`out` 由系统填。
    let ok = unsafe {
        windows_sys::Win32::Foundation::DuplicateHandle(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            src,
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            &mut out,
            0,
            1,
            windows_sys::Win32::Foundation::DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("DuplicateHandle failed for a stdio handle");
    }
    Ok(out)
}

/// 建三条匿名管道并写进 `si` 的标准流字段，返回父进程要读的两端 `(stdout, stderr)`。
///
/// 三个管道都建成可继承（子进程要拿 in_r / out_w / err_w），再把父进程自己用的那一端
/// （in_w / out_r / err_r）的继承位去掉。子进程侧的句柄积累到 `to_close`，由调用方在
/// `CreateProcessW` 之后关闭。
fn setup_pipes(
    si: &mut STARTUPINFOEXW,
    to_close: &mut Vec<HANDLE>,
) -> Result<(OwnedHandle, OwnedHandle)> {
    let (in_r, in_w) = create_pipe(true)?;
    let (out_r, out_w) = create_pipe(true)?;
    let (err_r, err_w) = create_pipe(true)?;
    for h in [in_w, out_r, err_r] {
        // SAFETY: 这些句柄都是刚建的有效句柄。
        unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
    }
    si.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = in_r;
    si.StartupInfo.hStdOutput = out_w;
    si.StartupInfo.hStdError = err_w;
    to_close.extend([in_r, out_w, err_w]);
    // 写端交给子进程后父进程立刻关（本函数内无 stdin 写入）。
    unsafe { CloseHandle(in_w) };
    Ok((
        unsafe { OwnedHandle::from_raw_handle(out_r as _) },
        unsafe { OwnedHandle::from_raw_handle(err_r as _) },
    ))
}

/// 拼 `CreateProcessW` 的 `lpCommandLine`，NUL 结尾。
///
/// 默认按 Windows argv 规则逐个按需加引号；**但 `cmd.exe` 的 `/C` / `/K` 后那个参数例外**：
/// cmd 解析的是原始命令行文本而非 argv，给它加引号会让引号成为命令内容
///（`cmd /D /C "echo hi"` ⇒ `'"echo hi"' 不是内部或外部命令`）。
fn build_command_line(program: &str, args: &[String]) -> Vec<u16> {
    let mut line = String::new();
    push_quoted(&mut line, program);
    let cmd_shell = is_cmd_shell(program);
    // cmd 的 `/C` / `/K` 后那一个参数是原始脚本文本，不能加引号。
    let mut raw_next = false;
    for a in args {
        line.push(' ');
        if raw_next {
            line.push_str(a);
            raw_next = false;
            continue;
        }
        if cmd_shell && is_c_or_k(a) {
            line.push_str(a);
            raw_next = true;
            continue;
        }
        push_quoted(&mut line, a);
    }
    to_wide(&line)
}

/// `program` 是否是 cmd 外壳（cmd / cmd.exe，大小写不限）。
fn is_cmd_shell(program: &str) -> bool {
    let base = program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    base == "cmd" || base == "cmd.exe"
}

fn is_c_or_k(arg: &str) -> bool {
    arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k")
}

/// 按需加引号：含空白或为空才包引号，否则原样输出。
fn push_quoted(line: &mut String, arg: &str) {
    if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
        line.push('"');
        line.push_str(&arg.replace('"', "\\\""));
        line.push('"');
    } else {
        line.push_str(arg);
    }
}

/// `HashMap<String, String>` → 环境块（`K=V\0K=V\0\0`，宽字符）。
fn build_env_block(env: &std::collections::HashMap<String, String>) -> Vec<u16> {
    if env.is_empty() {
        // 空块（两个 NUL）⇒ 子进程拿空环境（与 `with_clearenv` 同义）。
        return vec![0, 0];
    }
    let mut out: Vec<u16> = Vec::new();
    for (k, v) in env {
        out.extend(OsStr::new(k).encode_wide());
        out.push('=' as u16);
        out.extend(OsStr::new(v).encode_wide());
        out.push(0);
    }
    out.push(0);
    out
}

/// 转 UTF-16 + NUL 结尾。
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
