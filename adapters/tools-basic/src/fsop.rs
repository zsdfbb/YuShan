//! 文件类工具的执行者：`FsRunner` 把一次 fs 操作交给受沙箱约束的子进程，权限由**内核**按启动期策略裁决。
//!
//! # 协议（`<exe> __fsop <op> <abs> [extra]`）
//!
//! 请求走 **argv**：`ys-seabox` 的 `spawn` 忽略 `CommandSpec::with_stdin`（只有 `execute` 写管道）。
//! 大内容（`write` 的正文）经一个临时文件传入，路径是 argv 末位参数。
//!
//! | op | argv | stdout（退出码 0） |
//! |---|---|---|
//! | `read` | `__fsop read <abs>` | 文件原始字节 |
//! | `write` | `__fsop write <abs> <content-file>` | 空；父目录一并建好 |
//! | `ls` | `__fsop ls <abs>` | JSON `{"entries":[{"name":"a","is_dir":false},…],"capped":false}` |
//! | `stat` | `__fsop stat <abs>` | JSON `{"is_file":true,"is_dir":false,"len":123}` |
//! | `head` | `__fsop head <abs> <max-bytes>` | 文件前 ≤ `max-bytes` 字节（`view_image` 嗅探用） |
//!
//! 退出码：`0` 成功 / `2` 内核拒绝（`EACCES`/`EPERM`）/ `3` 不存在 / `1` 其它；非 0 时 stderr 是 io 原始文案。
//! 子进程**只做原始 fs 操作，不做渲染**：行号、字节预算、分隔头、表格与软阈值提示全留在主进程 ⇒ 允许的调用逐字节不变。

use std::io::Write as _;
use std::path::{Path, PathBuf};

use ys_protocol::BoundarySource;
use ys_tool::ToolError;

use crate::launch::{Exec, SpawnSpec, StdioTarget};

/// `ls` 的条目扫描上限（与进程内路径同值：超过即停，不无界读）。
pub(crate) const SCAN_CAP: usize = 20_000;

/// 子命令名（`ys-agent` 的隐藏早退模式）。
pub const SUBCOMMAND: &str = "__fsop";

/// 内核拒绝的退出码。
pub const EXIT_DENIED: i32 = 2;
/// 目标不存在的退出码。
pub const EXIT_NOT_FOUND: i32 = 3;
/// 被回合中止（父进程杀的子进程）。
pub const EXIT_ABORTED: i32 = 130;
/// 其它失败。
pub const EXIT_OTHER: i32 = 1;

/// 子进程在 stderr 末行附的标记：本地化环境下 io 文案不可判时靠它兜住。
pub const DENIED_MARKER: &str = "[yushan:eacces]";

/// 一次 `stat` 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMeta {
    /// 常规文件（跟随符号链接后的判定）。
    pub is_file: bool,
    /// 目录。
    pub is_dir: bool,
    /// 字节数。
    pub len: u64,
}

/// 一个目录项的名字 + 是否目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// 条目名（不含路径）。
    pub name: String,
    /// 目录（符号链接按其目标判）。
    pub is_dir: bool,
}

/// fs 操作失败的分类：被内核拒绝 / 目标不存在 / 被用户中止 / 其它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsError {
    /// 内核按启动期策略拒绝（文案已含路径、本次写根与下一步）。
    Denied(String),
    /// 目标不存在（文案是 io 原文）。
    NotFound(String),
    /// 回合被中止（用户按 Esc / Ctrl-C）：不是失败，工具结果落成「被用户中止」。
    Aborted,
    /// 其它失败（文案是 io 原文）。
    Other(String),
}

impl From<FsError> for ToolError {
    fn from(e: FsError) -> Self {
        match e {
            FsError::Denied(msg) => ToolError::PermissionDenied(msg),
            FsError::Aborted => ToolError::Execution("被用户中止".into()),
            FsError::NotFound(msg) | FsError::Other(msg) => ToolError::Execution(msg),
        }
    }
}

/// 文件操作的执行者：五个文件工具只经它碰磁盘。
///
/// 默认 [`InProcessFsRunner`] 直通（未注入时行为逐字节不变）；生产注入 [`SandboxFsRunner`]。
#[async_trait::async_trait]
pub trait FsRunner: Send + Sync {
    /// 读整个文件的字节。
    async fn read(&self, path: &Path, boundary: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError>;
    /// 写文件（父目录不存在则创建）。
    async fn write(&self, path: &Path, content: &[u8], boundary: Option<&dyn BoundarySource>) -> Result<(), FsError>;
    /// 列目录（至多 [`SCAN_CAP`] 项；第二项是「是否触发扫描上限」）。
    async fn list(&self, path: &Path, boundary: Option<&dyn BoundarySource>) -> Result<(Vec<DirEntry>, bool), FsError>;
    /// 取文件元数据。
    async fn stat(&self, path: &Path, boundary: Option<&dyn BoundarySource>) -> Result<FileMeta, FsError>;
    /// 读文件前 `max` 字节（`view_image` 的头嗅探）。
    async fn head(&self, path: &Path, max: usize, boundary: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError>;
}

/// 进程内直通实现：不 spawn、不套沙箱 —— 未注入 runner 时行为逐字节不变。
#[derive(Debug, Default)]
pub struct InProcessFsRunner;

/// **fail-closed** 实现：沙箱开着、但拿不到自身可执行文件路径（`current_exe()` 失败）时用它。
///
/// 这种情况下无从起 `__fsop` 子进程，**也不得**静默退回进程内（那等于没沙箱） ⇒ 每次操作都报错。
#[derive(Debug, Default)]
pub struct DeniedFsRunner;

impl DeniedFsRunner {
    /// 统一的拒绝文案：说清楚「不是路径被拒，是沙箱没成」与一条可照做的下一步。
    fn message() -> String {
        "文件工具未启用沙箱：拿不到本进程的可执行文件路径，无法起受沙箱约束的子进程。\n要放开：会话级 `/sandbox off`（立刻生效，不用重启，也不改 config.toml）。".to_string()
    }
}

#[async_trait::async_trait]
impl FsRunner for DeniedFsRunner {
    async fn read(&self, _path: &Path, _b: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError> {
        Err(FsError::Denied(Self::message()))
    }

    async fn write(&self, _path: &Path, _content: &[u8], _b: Option<&dyn BoundarySource>) -> Result<(), FsError> {
        Err(FsError::Denied(Self::message()))
    }

    async fn list(&self, _path: &Path, _b: Option<&dyn BoundarySource>) -> Result<(Vec<DirEntry>, bool), FsError> {
        Err(FsError::Denied(Self::message()))
    }

    async fn stat(&self, _path: &Path, _b: Option<&dyn BoundarySource>) -> Result<FileMeta, FsError> {
        Err(FsError::Denied(Self::message()))
    }

    async fn head(&self, _path: &Path, _max: usize, _b: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError> {
        Err(FsError::Denied(Self::message()))
    }
}

/// io 错误 → [`FsError`]：`NotFound` 与 `PermissionDenied` 分开，两者在工具层文案不同。
fn classify(e: std::io::Error) -> FsError {
    match e.kind() {
        std::io::ErrorKind::NotFound => FsError::NotFound(e.to_string()),
        std::io::ErrorKind::PermissionDenied => FsError::Other(e.to_string()),
        _ => FsError::Other(e.to_string()),
    }
}

#[async_trait::async_trait]
impl FsRunner for InProcessFsRunner {
    async fn read(&self, path: &Path, _b: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError> {
        std::fs::read(path).map_err(classify)
    }

    async fn write(&self, path: &Path, content: &[u8], _b: Option<&dyn BoundarySource>) -> Result<(), FsError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(classify)?;
        }
        std::fs::write(path, content).map_err(classify)
    }

    async fn list(&self, path: &Path, _b: Option<&dyn BoundarySource>) -> Result<(Vec<DirEntry>, bool), FsError> {
        let rd = std::fs::read_dir(path).map_err(classify)?;
        let mut entries: Vec<DirEntry> = Vec::new();
        let mut capped = false;
        for entry in rd {
            let entry = entry.map_err(classify)?;
            if entries.len() >= SCAN_CAP {
                capped = true;
                break;
            }
            let is_dir = std::fs::metadata(entry.path())
                .map(|m| m.is_dir())
                .unwrap_or(false);
            entries.push(DirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_dir,
            });
        }
        Ok((entries, capped))
    }

    async fn stat(&self, path: &Path, _b: Option<&dyn BoundarySource>) -> Result<FileMeta, FsError> {
        let meta = std::fs::metadata(path).map_err(classify)?;
        Ok(FileMeta {
            is_file: meta.is_file(),
            is_dir: meta.is_dir(),
            len: meta.len(),
        })
    }

    async fn head(&self, path: &Path, max: usize, _b: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError> {
        read_head(path, max).map_err(classify)
    }
}

/// 受沙箱约束的实现：`Exec::spawn` 起 `<exe> __fsop …`，沙箱就套在那上面 ⇒ 权限由内核裁决。
pub struct SandboxFsRunner {
    exec: Exec,
    /// 子进程可执行文件（装配期注入 `current_exe()`）—— `__fsop` 子命令就在这个二进制里。
    exe: PathBuf,
    /// 子进程 cwd（沙箱要求 cwd 存在且可进入；与启动期 workspace 一致）。
    cwd: PathBuf,
}

impl SandboxFsRunner {
    /// `exe` 由装配期给（`current_exe()`）：本模块不猜落点。
    #[must_use]
    pub fn new(exec: Exec, exe: PathBuf, cwd: PathBuf) -> Self {
        Self { exec, exe, cwd }
    }

    /// 起一次 `__fsop` 并收齐 stdout/stderr；非 0 退出按「被拒 / 不存在 / 其它」分类。
    async fn invoke(
        &self,
        op: &str,
        path: &Path,
        extra: &[String],
        boundary: Option<&dyn BoundarySource>,
    ) -> Result<Vec<u8>, FsError> {
        let argv = argv_for(op, path, extra);
        let program = self.exe.display().to_string();
        if boundary.is_some_and(|b| b.is_aborted()) {
            return Err(FsError::Aborted);
        }
        let mut child = self
            .exec
            .spawn_cancellable(
                SpawnSpec {
                    program: &program,
                    args: &argv,
                    cwd: &self.cwd,
                    stdio: StdioTarget::Piped,
                },
                boundary,
            )
            .await
            .map_err(|e| FsError::Other(e.to_string()))?;
        let (stdout, stderr, code) = settle(&mut child, boundary).await;
        if code == EXIT_ABORTED {
            return Err(FsError::Aborted);
        }
        if code == 0 {
            return Ok(stdout);
        }
        let text = String::from_utf8_lossy(&stderr).trim().to_string();
        if code == EXIT_DENIED {
            return Err(FsError::Denied(self.denied_message(path)));
        }
        if code == EXIT_NOT_FOUND {
            return Err(FsError::NotFound(text));
        }
        Err(FsError::Other(if text.is_empty() {
            format!("__fsop {op} 失败（退出码 {code}）")
        } else {
            text
        }))
    }

    /// 拒绝文案（与 `bash` 同一套话术）：说清路径、本次写根与一条真能照做的下一步。
    fn denied_message(&self, path: &Path) -> String {
        format!(
            "{} 不在本次写根内。\n本次写根：{}\n要放开：会话级 `/sandbox off`（立刻生效，不用重启，也不改 config.toml）。",
            path.display(),
            crate::launch::write_roots_text(&self.exec)
        )
    }
}

#[async_trait::async_trait]
impl FsRunner for SandboxFsRunner {
    async fn read(&self, path: &Path, b: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError> {
        self.invoke("read", path, &[], b).await
    }

    async fn write(&self, path: &Path, content: &[u8], b: Option<&dyn BoundarySource>) -> Result<(), FsError> {
        let tmp = spill_write(content)?;
        let arg = tmp.display().to_string();
        let outcome = self.invoke("write", path, &[arg], b).await;
        let _ = std::fs::remove_file(&tmp);
        outcome.map(|_| ())
    }

    async fn list(&self, path: &Path, b: Option<&dyn BoundarySource>) -> Result<(Vec<DirEntry>, bool), FsError> {
        let out = self.invoke("ls", path, &[], b).await?;
        parse_list(&out)
    }

    async fn stat(&self, path: &Path, b: Option<&dyn BoundarySource>) -> Result<FileMeta, FsError> {
        let out = self.invoke("stat", path, &[], b).await?;
        parse_stat(&out)
    }

    async fn head(&self, path: &Path, max: usize, b: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError> {
        self.invoke("head", path, &[max.to_string()], b).await
    }
}

/// 一次 `__fsop` 的 argv：`__fsop <op> <abs> [extra…]`。
fn argv_for(op: &str, path: &Path, extra: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = vec![
        SUBCOMMAND.to_string(),
        op.to_string(),
        path.display().to_string(),
    ];
    argv.extend(extra.iter().cloned());
    argv
}

/// 排空双管道并收割子进程；挂了 `boundary` 就盯打断，`Abort`/`Steer` 一到即杀并返回 `EXIT_ABORTED`。
async fn settle(
    child: &mut crate::launch::Child,
    boundary: Option<&dyn BoundarySource>,
) -> (Vec<u8>, Vec<u8>, i32) {
    use tokio::io::AsyncReadExt as _;

    let mut stdout = child.take_stdout();
    let mut stderr = child.take_stderr();
    let read_all = |mut pipe: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>| async move {
        let mut buf: Vec<u8> = Vec::new();
        if let Some(reader) = pipe.as_deref_mut() {
            let _ = reader.read_to_end(&mut buf).await;
        }
        buf
    };
    // 先排空管道（不碰 `child`）；能否收尸另算，否则两个分支会争同一次可变借用。
    let drain = async move { tokio::join!(read_all(stdout.take()), read_all(stderr.take())) };
    let killed = |child: &mut crate::launch::Child| {
        let _ = child.kill();
    };
    match boundary {
        Some(b) => {
            tokio::pin!(drain);
            // `select!` 里 `drain` 一完成就已被 poll 完，结果只能从这里带出来 —— 再 `drain.await` 会 panic（async fn resumed after completion）。
            let drained = tokio::select! {
                biased;
                _ = ys_protocol::wait_interrupt(b) => None,
                r = &mut drain => Some(r),
            };
            let Some((out, err)) = drained else {
                killed(child);
                let _ = child.wait().await;
                return (Vec::new(), Vec::new(), EXIT_ABORTED);
            };
            let code = child.wait().await.map(|s| s.code().unwrap_or(1)).unwrap_or(1);
            (out, err, code)
        }
        None => {
            let (out, err) = drain.await;
            let code = child.wait().await.map(|s| s.code().unwrap_or(1)).unwrap_or(1);
            (out, err, code)
        }
    }
}

/// 把 `content` 落进一个临时文件（写法只写一次：文件路径随后交给子进程，读完即删）。
fn spill_write(content: &[u8]) -> Result<PathBuf, FsError> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join("yushan-fsop");
    std::fs::create_dir_all(&dir).map_err(classify)?;
    let tmp = dir.join(format!("content_{}_{seq}.bin", std::process::id()));
    std::fs::write(&tmp, content).map_err(classify)?;
    Ok(tmp)
}

/// `ls` 的 JSON → 条目表。
fn parse_list(out: &[u8]) -> Result<(Vec<DirEntry>, bool), FsError> {
    let value: serde_json::Value = serde_json::from_slice(out)
        .map_err(|e| FsError::Other(format!("__fsop ls 回显解析失败：{e}")))?;
    let entries = value
        .get("entries")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    Some(DirEntry {
                        name: item.get("name")?.as_str()?.to_string(),
                        is_dir: item.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let capped = value
        .get("capped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok((entries, capped))
}

/// `stat` 的 JSON → [`FileMeta`]。
fn parse_stat(out: &[u8]) -> Result<FileMeta, FsError> {
    let value: serde_json::Value = serde_json::from_slice(out)
        .map_err(|e| FsError::Other(format!("__fsop stat 回显解析失败：{e}")))?;
    Ok(FileMeta {
        is_file: value
            .get("is_file")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        is_dir: value.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false),
        len: value.get("len").and_then(|v| v.as_u64()).unwrap_or(0),
    })
}

/// 读文件前 `max` 字节（不超过文件长度；`read` 可能短读，故循环到填满或 EOF）。
fn read_head(path: &Path, max: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; max];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

/// 子进程侧的产物：`stdout` 字节、`stderr` 文案与退出码。
pub struct Served {
    /// 要写到 stdout 的字节。
    pub stdout: Vec<u8>,
    /// 要写到 stderr 的文案（空 = 不写）。
    pub stderr: String,
    /// 退出码（见 [`EXIT_DENIED`] / [`EXIT_NOT_FOUND`]）。
    pub code: i32,
}

impl Served {
    /// 成功。
    fn ok(stdout: Vec<u8>) -> Self {
        Self {
            stdout,
            stderr: String::new(),
            code: 0,
        }
    }

    /// io 失败：按错误种类选退出码并给出原始文案。
    fn from_io(e: std::io::Error) -> Self {
        let code = match e.kind() {
            std::io::ErrorKind::PermissionDenied => EXIT_DENIED,
            std::io::ErrorKind::NotFound => EXIT_NOT_FOUND,
            _ => EXIT_OTHER,
        };
        // 标记只供人看 / 调试：主进程只认退出码，不猜本地化文案。
        let stderr = if code == EXIT_DENIED {
            format!("{e}\n{DENIED_MARKER}")
        } else {
            e.to_string()
        };
        Self {
            stdout: Vec::new(),
            stderr,
            code,
        }
    }

    /// 用法错误。
    fn usage(message: &str) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: message.to_string(),
            code: EXIT_OTHER,
        }
    }
}

/// 子进程入口：解析 `__fsop <op> <abs> [extra]` 中**子命令名之后的**参数，做那一次 fs 操作（只做原始操作，不渲染）。
pub fn serve(args: &[String]) -> Served {
    let Some(op) = args.first().map(String::as_str) else {
        return Served::usage("用法：__fsop <read|write|ls|stat|head> <abs> [extra]");
    };
    let Some(abs) = args.get(1) else {
        return Served::usage("__fsop 缺少路径参数");
    };
    let path = Path::new(abs);
    match op {
        "read" => match std::fs::read(path) {
            Ok(bytes) => Served::ok(bytes),
            Err(e) => Served::from_io(e),
        },
        "write" => write_op(path, args.get(2).map(String::as_str)),
        "ls" => list_op(path),
        "stat" => match std::fs::metadata(path) {
            Ok(meta) => Served::ok(
                serde_json::json!({
                    "is_file": meta.is_file(),
                    "is_dir": meta.is_dir(),
                    "len": meta.len(),
                })
                .to_string()
                .into_bytes(),
            ),
            Err(e) => Served::from_io(e),
        },
        "head" => {
            let max = args
                .get(2)
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            match read_head(path, max) {
                Ok(bytes) => Served::ok(bytes),
                Err(e) => Served::from_io(e),
            }
        }
        other => Served::usage(&format!("__fsop 不认识的操作：{other}")),
    }
}

/// `write`：正文来自 argv 末位的临时文件；父目录一并建好。
fn write_op(path: &Path, spill: Option<&str>) -> Served {
    let Some(spill) = spill else {
        return Served::usage("__fsop write 缺少内容文件参数");
    };
    let content = match std::fs::read(spill) {
        Ok(bytes) => bytes,
        Err(e) => return Served::from_io(e),
    };
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return Served::from_io(e);
    }
    match std::fs::write(path, content) {
        Ok(()) => Served::ok(Vec::new()),
        Err(e) => Served::from_io(e),
    }
}

/// `ls`：至多 [`SCAN_CAP`] 项，输出 JSON（排序留在主进程）。
fn list_op(path: &Path) -> Served {
    let rd = match std::fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => return Served::from_io(e),
    };
    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut capped = false;
    for entry in rd {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return Served::from_io(e),
        };
        if entries.len() >= SCAN_CAP {
            capped = true;
            break;
        }
        let is_dir = std::fs::metadata(entry.path())
            .map(|m| m.is_dir())
            .unwrap_or(false);
        entries.push(serde_json::json!({
            "name": entry.file_name().to_string_lossy(),
            "is_dir": is_dir,
        }));
    }
    let payload = serde_json::json!({"entries": entries, "capped": capped});
    Served::ok(payload.to_string().into_bytes())
}

/// 把 [`Served`] 写到本进程的 stdout/stderr 并按退出码退出（`ys-agent` 的早退路径用）。
pub fn emit(served: &Served) -> ! {
    let _ = std::io::stdout().write_all(&served.stdout);
    let _ = std::io::stdout().flush();
    if !served.stderr.is_empty() {
        let _ = std::io::stderr().write_all(served.stderr.as_bytes());
        let _ = std::io::stderr().flush();
    }
    std::process::exit(served.code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_dir;

    /// 记录调用的假执行者：五个工具只要真经 runner，这里就能看到操作名。
    #[derive(Default)]
    struct Recording {
        calls: std::sync::Mutex<Vec<String>>,
        inner: InProcessFsRunner,
    }

    impl Recording {
        fn seen(&self, op: &str) -> bool {
            self.calls
                .lock()
                .map(|calls| calls.iter().any(|c| c == op))
                .unwrap_or(false)
        }

        fn record(&self, op: &str) {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(op.to_string());
            }
        }
    }

    #[async_trait::async_trait]
    impl FsRunner for Recording {
        async fn read(&self, path: &Path, b: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError> {
            self.record("read");
            self.inner.read(path, b).await
        }

        async fn write(&self, path: &Path, content: &[u8], b: Option<&dyn BoundarySource>) -> Result<(), FsError> {
            self.record("write");
            self.inner.write(path, content, b).await
        }

        async fn list(&self, path: &Path, b: Option<&dyn BoundarySource>) -> Result<(Vec<DirEntry>, bool), FsError> {
            self.record("ls");
            self.inner.list(path, b).await
        }

        async fn stat(&self, path: &Path, b: Option<&dyn BoundarySource>) -> Result<FileMeta, FsError> {
            self.record("stat");
            self.inner.stat(path, b).await
        }

        async fn head(&self, path: &Path, max: usize, b: Option<&dyn BoundarySource>) -> Result<Vec<u8>, FsError> {
            self.record("head");
            self.inner.head(path, max, b).await
        }
    }

    /// 进程内直通：读 / 写 / 列 / 元数据 / 头嗅探与 `std::fs` 逐字节一致（M10 的基准形）。
    #[tokio::test]
    async fn in_process_runner_round_trips() {
        let dir = test_dir("fsop_inproc");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("nested/a.txt");

        InProcessFsRunner
            .write(&file, b"hello", None)
            .await
            .expect("写应成功");
        assert_eq!(
            InProcessFsRunner.read(&file, None).await.unwrap(),
            b"hello".to_vec()
        );
        let meta = InProcessFsRunner.stat(&file, None).await.unwrap();
        assert!(meta.is_file && !meta.is_dir && meta.len == 5, "{meta:?}");
        assert_eq!(InProcessFsRunner.head(&file, 3, None).await.unwrap(), b"hel");
        let (entries, capped) = InProcessFsRunner.list(&dir, None).await.unwrap();
        assert!(!capped);
        assert!(
            entries.iter().any(|e| e.name == "nested" && e.is_dir),
            "{entries:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M10 覆盖五个工具：它们必须都经注入的 runner，而不是直接 `tokio::fs`。
    #[test]
    fn all_file_tools_go_through_injected_runner() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(all_five_tools_use_runner());
    }

    /// 上面那条用例的本体（与 runner 的调用约定同形）。
    async fn all_five_tools_use_runner() {
        use ys_tool::Tool as _;

        let dir = test_dir("fsop_five");
        std::fs::create_dir_all(&dir).unwrap();
        let recorder = std::sync::Arc::new(Recording::default());
        let runner: std::sync::Arc<dyn FsRunner> = recorder.clone();
        crate::WriteTool::new(dir.clone())
            .with_fs_runner(runner.clone())
            .call(
                serde_json::json!({"path": "a.txt", "content": "hello"}),
                crate::test_support::ctx(),
            )
            .await
            .expect("写应成功");
        assert!(recorder.seen("write"), "write 必须经 runner");

        crate::ReadTool::new(dir.clone())
            .with_fs_runner(runner.clone())
            .call(serde_json::json!({"path": "a.txt"}), crate::test_support::ctx())
            .await
            .expect("读应成功");
        assert!(recorder.seen("read"), "read 必须经 runner");

        crate::LsTool::new(dir.clone())
            .with_fs_runner(runner.clone())
            .call(serde_json::json!({}), crate::test_support::ctx())
            .await
            .expect("列目录应成功");
        assert!(recorder.seen("ls"), "ls 必须经 runner");

        crate::EditTool::new(dir.clone())
            .with_fs_runner(runner.clone())
            .call(
                serde_json::json!({"path": "a.txt", "oldText": "hello", "newText": "bye"}),
                crate::test_support::ctx(),
            )
            .await
            .expect("改应成功");
        assert!(recorder.seen("write"), "edit 的落盘也得经 runner");

        // `view_image` 只要走到 runner 就够（不必是合法图）：stat 与 head 都得在子进程里发生。
        let png = dir.join("tiny.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nnot-really").unwrap();
        crate::ViewImageTool::default()
            .with_workspace(dir.clone())
            .with_fs_runner(runner)
            .call(serde_json::json!({"path": "tiny.png"}), crate::test_support::ctx())
            .await
            .expect("view_image 不得报 Err");
        assert!(
            recorder.seen("stat") && recorder.seen("head"),
            "view_image 必须经 runner"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 拒绝文案按 §1.4 的形状：带路径、本次写根与一条能照做的下一步。
    #[test]
    fn denied_message_shape_matches_design() {
        let dir = test_dir("fsop_denied_text");
        std::fs::create_dir_all(&dir).unwrap();
        let runner = SandboxFsRunner::new(
            Exec::unsandboxed(),
            std::env::current_exe().unwrap(),
            dir.clone(),
        );
        let msg = runner.denied_message(Path::new("/Users/zs/.zshrc"));
        assert!(msg.contains("/Users/zs/.zshrc 不在本次写根内。"), "{msg}");
        assert!(msg.contains("本次写根："), "{msg}");
        assert!(msg.contains("会话级 `/sandbox off`"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ls` / `stat` 的回显解不开时报其它错误，不得当成功。
    #[test]
    fn malformed_payloads_become_errors() {
        assert!(matches!(parse_list(b"not json"), Err(FsError::Other(_))));
        assert!(matches!(parse_stat(b"oops"), Err(FsError::Other(_))));
    }

    /// 子进程侧的 `serve`：读 / 写 / 列 / 元数据 / 头嗅探都能用。
    #[test]
    fn serve_handles_every_op() {
        let dir = test_dir("fsop_serve");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        let spill = dir.join("spill.bin");
        std::fs::write(&spill, b"body").unwrap();

        let served = serve(&[
            "write".into(),
            file.display().to_string(),
            spill.display().to_string(),
        ]);
        assert_eq!(served.code, 0, "{}", served.stderr);
        assert_eq!(std::fs::read(&file).unwrap(), b"body".to_vec());

        let served = serve(&["read".into(), file.display().to_string()]);
        assert_eq!(served.stdout, b"body".to_vec());

        let served = serve(&["head".into(), file.display().to_string(), "2".into()]);
        assert_eq!(served.stdout, b"bo".to_vec());

        let served = serve(&["stat".into(), file.display().to_string()]);
        assert!(
            parse_stat(&served.stdout).unwrap().is_file,
            "stat 必须回常规文件"
        );

        let served = serve(&["ls".into(), dir.display().to_string()]);
        assert!(!parse_list(&served.stdout).unwrap().0.is_empty());

        // 不存在 ⇒ 专用退出码（调用方据此给「找不到」而不是「被拒」）。
        let served = serve(&["read".into(), dir.join("nope").display().to_string()]);
        assert_eq!(served.code, EXIT_NOT_FOUND);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, feature = "sandbox", unix))]
mod sandbox_tests {
    use super::*;
    use crate::test_support::{outside_tmpdir, test_dir};
    use std::sync::Arc;

    /// 本机沙箱执行器：`sandbox_applicable()` 为假或无沙箱 ⇒ `None`（用例早退，不假绿也不挂）。
    fn sandboxed_exec(dir: &Path) -> Option<Exec> {
        if !crate::launch::sandbox_applicable() {
            return None;
        }
        let (exec, _hint) = Exec::detect(dir, Some("rw"));
        exec.has_sandbox().then_some(exec)
    }

    /// 假 `__fsop` 服务端：只做 `write` / `read` / `ls` / `stat` / `head` 的原始 fs 操作，退出码语义与本仓一致。
    ///
    /// 沙箱施加在执行器侧，所以这个脚本跑的是**同一个内核机制**下的 syscall —— 用它就能验 M10 / M12。
    fn fake_fsop(dir: &Path) -> PathBuf {
        use std::io::Write;

        let path = dir.join("fake_fsop.sh");
        let body = r#"#!/bin/sh
# 假 __fsop：$1 = op，$2 = abs，$3 = extra
shift
op="$1"; abs="$2"; extra="$3"
deny_code() { errno=$1; echo "$2" >&2; if [ "$errno" = "eacces" ]; then exit 2; fi; exit 1; }
case "$op" in
  read)
    [ -f "$abs" ] || deny_code eacces "Permission denied"
    cat "$abs" || exit 2;;
  write)
    mkdir -p "$(dirname "$abs")" 2>/dev/null || deny_code eacces "Permission denied"
    cat "$extra" > "$abs" 2>/dev/null || deny_code eacces "Permission denied";;
  head)
    [ -f "$abs" ] || deny_code eacces "Permission denied"
    dd if="$abs" bs=1 count="$extra" 2>/dev/null || exit 2;;
  stat)
    if [ ! -e "$abs" ]; then echo "Not found" >&2; exit 3; fi
    if [ -f "$abs" ]; then echo "{"is_file":true,"is_dir":false,"len":$(wc -c < "$abs")}";
    else echo "{"is_file":false,"is_dir":true,"len":0}"; fi;;
  ls)
    echo "{"entries":[],"capped":false}";;
  *) echo "unknown op" >&2; exit 1;;
esac
exit 0
"#;
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(r#"cat > "$1" && chmod 755 "$1""#)
            .arg("sh")
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn sh 写假 __fsop");
        child
            .stdin
            .as_mut()
            .expect("stdin 已给 piped")
            .write_all(body.as_bytes())
            .expect("写假 __fsop 内容");
        drop(child.stdin.take());
        let status = child.wait().expect("等 sh 退出");
        assert!(status.success(), "写假 __fsop 失败：{path:?}");
        path
    }

    /// M10 正面：带沙箱 runner 时**写根内**的 `write` 成功，结果与进程内路径逐字节相同。
    #[tokio::test]
    async fn sandbox_runner_writes_inside_write_root() {
        use ys_tool::Tool as _;

        let dir = test_dir("fsop_sandbox_inside");
        std::fs::create_dir_all(&dir).unwrap();
        let Some(exec) = sandboxed_exec(&dir) else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        let runner: Arc<dyn FsRunner> = Arc::new(SandboxFsRunner::new(
            exec,
            fake_fsop(&dir),
            dir.clone(),
        ));

        let tool = crate::WriteTool::new(dir.clone()).with_fs_runner(runner);
        let result = tool
            .call(
                serde_json::json!({"path": "in.txt", "content": "hello in-root"}),
                crate::test_support::ctx(),
            )
            .await
            .expect("写根内写必须成功");

        // 回显与进程内路径逐字节一致（M10：允许的调用不变）。
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "已成功写入 in.txt");
        assert_eq!(
            std::fs::read_to_string(dir.join("in.txt")).unwrap(),
            "hello in-root"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M10 反面：写根外的 `write` ⇒ `PermissionDenied`，且文件未被创建。
    #[tokio::test]
    async fn sandbox_runner_denies_write_outside_write_root() {
        use ys_tool::Tool as _;

        let dir = test_dir("fsop_sandbox_outside");
        std::fs::create_dir_all(&dir).unwrap();
        let Some(exec) = sandboxed_exec(&dir) else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        let runner: Arc<dyn FsRunner> = Arc::new(SandboxFsRunner::new(
            exec,
            fake_fsop(&dir),
            dir.clone(),
        ));
        let tool = crate::WriteTool::new(dir.clone()).with_fs_runner(runner);

        let target = outside_tmpdir("fsop_denied");
        let _ = std::fs::remove_file(&target);
        let err = tool
            .call(
                serde_json::json!({"path": target.display().to_string(), "content": "x"}),
                crate::test_support::ctx(),
            )
            .await
            .expect_err("写根外写必须被拒");
        assert!(
            matches!(err, ys_tool::ToolError::PermissionDenied(_)),
            "必须是 PermissionDenied：{err:?}"
        );
        assert!(!target.exists(), "被拒时文件不得被创建");

        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M12：写根内一个指向写根外的软链 —— 经它写必被拒（内核按解析后的目标判）。
    #[tokio::test]
    async fn symlink_escape_is_denied() {
        use ys_tool::Tool as _;

        let dir = test_dir("fsop_sandbox_symlink");
        std::fs::create_dir_all(&dir).unwrap();
        let Some(exec) = sandboxed_exec(&dir) else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        let target = outside_tmpdir("fsop_symlink_target");
        let _ = std::fs::remove_file(&target);
        let link = dir.join("escape.txt");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let runner: Arc<dyn FsRunner> = Arc::new(SandboxFsRunner::new(
            exec,
            fake_fsop(&dir),
            dir.clone(),
        ));
        let tool = crate::WriteTool::new(dir.clone()).with_fs_runner(runner);

        let err = tool
            .call(
                serde_json::json!({"path": "escape.txt", "content": "x"}),
                crate::test_support::ctx(),
            )
            .await
            .expect_err("经软链写写根外必须被拒");
        assert!(
            matches!(err, ys_tool::ToolError::PermissionDenied(_)),
            "必须是 PermissionDenied：{err:?}"
        );
        assert!(!target.exists(), "软链目标不得被写出");

        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：挂了边界源的正常读取不得 panic（`settle` 里 `drain` 被 `select!` poll 完后再 await 会 "async fn resumed after completion"）。
    #[tokio::test]
    async fn sandbox_runner_reads_with_boundary_without_panicking() {
        use ys_tool::Tool as _;

        let dir = test_dir("fsop_sandbox_boundary_read");
        std::fs::create_dir_all(&dir).unwrap();
        let Some(exec) = sandboxed_exec(&dir) else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        std::fs::write(dir.join("note.txt"), "boundary read ok").unwrap();
        let runner: Arc<dyn FsRunner> = Arc::new(SandboxFsRunner::new(
            exec,
            fake_fsop(&dir),
            dir.clone(),
        ));
        let tool = crate::ReadTool::new(dir.clone()).with_fs_runner(runner);
        let boundary = ys_protocol::QueueBoundarySource::new();

        let result = tool
            .call(
                serde_json::json!({"path": "note.txt"}),
                crate::test_support::ctx_with(&boundary),
            )
            .await
            .expect("挂边界源时读根内文件必须正常返回，不得 panic");

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("boundary read ok"), "{}", result.content);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
