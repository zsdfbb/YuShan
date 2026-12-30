use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use ys_core::ToolResult;
use ys_protocol::BoundarySource;
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec, WorktreeResolver};

use crate::proc_group;

use crate::launch::{Child, Exec, SpawnSpec, StdioTarget};

/// 挂载了 `boundary` 时的中止轮询间隔 —— 命令中止的感知延迟上界。
const ABORT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 杀进程组之后等管道排空收束的上限（插话路径要取回已捕获的输出）。
const PIPE_SETTLE: Duration = Duration::from_secs(2);

/// 内层 deadline 与外层预算之间的余量：内层必须严格早于外层，否则外层 drop future 时只剩 `kill_on_drop`（只杀直接子进程），进程组不会被清理。
const DEADLINE_MARGIN: Duration = Duration::from_secs(5);

/// 生效 deadline 的**下限** —— 外层预算过紧时不得算出 0 或负数。
const MIN_DEADLINE: Duration = Duration::from_secs(1);

/// 每路（stdout / stderr 各自）内存保留上限 —— 与后台命令的磁盘输出上限同额。
const OUTPUT_CAP_BYTES: usize = 2 * 1024 * 1024;

/// 上限的展示值（MiB）—— 由 `OUTPUT_CAP_BYTES` 推导，文案不会与常量漂移。
const OUTPUT_CAP_MIB: usize = OUTPUT_CAP_BYTES / (1024 * 1024);

/// 管道单次读取块大小（与 `exec::run_bounded` 的 `STREAM_CHUNK` 同额）。
const STREAM_CHUNK: usize = 8 * 1024;

/// 生效 deadline = 模型 `timeout` 与外层预算减余量取小；都没传则 `None`（模型值原样参与取小，传 0 即 0 秒）。
fn effective_deadline(model: Option<Duration>, outer: Option<Duration>) -> Option<Duration> {
    match (model, outer) {
        (None, None) => None,
        (Some(model), None) => Some(model),
        (None, Some(outer)) => inner_from_outer(outer),
        (Some(model), Some(outer)) => match inner_from_outer(outer) {
            Some(inner) => Some(model.min(inner)),
            // 外层预算小到减不出内层 ⇒ 视作「没有外层预算」⇒ 只受模型值约束
            None => Some(model),
        },
    }
}

/// 由外层预算推出内层 deadline：取「外层 − 余量」，减不掉时钳到最小正秒数仍须严格早于外层（外层不足 2ns ⇒ `None`）。
fn inner_from_outer(outer: Duration) -> Option<Duration> {
    let inner = outer.saturating_sub(DEADLINE_MARGIN);
    if inner >= MIN_DEADLINE {
        return Some(inner);
    }
    if outer > MIN_DEADLINE {
        return Some(MIN_DEADLINE);
    }
    let half = outer / 2;
    if half.is_zero() { None } else { Some(half) }
}

/// 写进超时文案的秒数（向上取整）：必须与生效值逐字一致，生效 0 就写 0，不抬到 1。
fn deadline_secs(deadline: Duration) -> u64 {
    let nanos = deadline.as_nanos();
    u64::try_from(nanos.div_ceil(1_000_000_000)).unwrap_or(u64::MAX)
}

/// 等待阶段的结局：被中止 / 被插话打断（**带着已取回的输出**） / 撞上生效 deadline / 等待本身失败。
enum WaitOutcome {
    /// 边界发出了中止信号。
    Aborted,
    /// 边界探到了未消费的插话（工具被杀，但输出要回收）；`taken` 为 `Some` 表示输出已在阶段 A 取走（不得再 poll）。
    Steered {
        taken: Option<(Vec<u8>, Vec<u8>, bool)>,
    },
    /// 撞上生效 deadline（携带生效时长）。
    TimedOut(Duration),
    /// 等待本身失败（`wait` 报错）。
    Failed(String),
}

/// 两阶段等待的结局：`(stdout, stderr, 退出码, 是否撞上输出上限)`。
type WaitResult = Result<(Vec<u8>, Vec<u8>, Option<i32>, bool), WaitOutcome>;

/// 边界上的打断信号 —— 整回合中止，或用户插话。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Interrupt {
    /// 整回合中止：以 `Cancelled` 收场。
    Abort,
    /// 插话：停手，让轮边界尽快把插话交给模型。
    Steer,
}

/// 等到边界发出打断信号（事件唤醒）；不登记 waker 的实现靠 100ms 重查兑现。
async fn wait_interrupt(boundary: Option<&dyn BoundarySource>) -> Interrupt {
    let Some(boundary) = boundary else {
        return std::future::pending::<Interrupt>().await;
    };
    loop {
        let got = tokio::select! {
            biased;
            _ = ys_protocol::wait_interrupt(boundary) => true,
            _ = tokio::time::sleep(ABORT_POLL_INTERVAL) => false,
        };
        if boundary.is_aborted() {
            return Interrupt::Abort;
        }
        if boundary.has_pending_steer() {
            return Interrupt::Steer;
        }
        if got {
            // 已被唤醒但探头仍为空（消息被 `take` 走了）：回到等待，不空转。
            continue;
        }
    }
}

/// 等到生效 deadline 到点，携带生效时长；`None` = 没有 deadline ⇒ 永不完成。
async fn wait_deadline(deadline: Option<(Instant, Duration)>) {
    match deadline {
        Some((at, _)) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        None => std::future::pending::<()>().await,
    }
}

pub struct BashTool {
    workspace: PathBuf,
    /// 执行器（`unsandboxed` 默认 = 直通路径）；沙箱探测结果由装配处经 [`BashTool::with_exec`] 注入。
    exec: Exec,
    /// 全文落盘根目录（`<root>/bash-full/`）；由装配处注入，默认取 `<temp_dir>/yushan-bg`。
    spill_root: PathBuf,
    /// 后台注册表 —— `Some` 时超时不杀进程，改为过继给后台并由完成通知送达（仅交互式 TUI 挂载，`-p`/`--json` 不挂）。
    backgrounds: Option<(
        std::sync::Arc<crate::background::BackgroundTasks>,
        crate::background::SessionSlot,
    )>,
    /// 受管 worktree 解析器（装配处注入）；`None` ⇒ 带 `worktree` 入参的调用报错，不带的老路不受影响。
    worktrees: Option<Arc<dyn WorktreeResolver>>,
}

impl BashTool {
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            workspace,
            exec: Exec::unsandboxed(),
            spill_root: crate::background::BackgroundTasks::default_root(),
            backgrounds: None,
            worktrees: None,
        }
    }

    /// 注入全文落盘根目录（与后台命令落盘同根，使 `sweep_bg_root` 能清到 `bash-full/`）。
    pub fn with_spill_root(mut self, root: PathBuf) -> Self {
        self.spill_root = root;
        self
    }

    /// 注入执行器 —— 沙箱可用时每条命令走沙箱，否则与默认的直通路径等价。
    pub fn with_exec(mut self, exec: crate::launch::Exec) -> Self {
        self.exec = exec;
        self
    }

    /// 挂载后台能力 —— 超时改为过继给注册表；带 `SessionSlot` 是因为注册表按会话隔离且会话 id 只能运行时读。
    pub fn with_backgrounds(
        mut self,
        backgrounds: std::sync::Arc<crate::background::BackgroundTasks>,
        session: crate::background::SessionSlot,
    ) -> Self {
        self.backgrounds = Some((backgrounds, session));
        self
    }

    /// 注入受管 worktree 解析器 —— 带 `worktree` 入参的调用按它解析落点并单造一份 `Exec`。
    pub fn with_worktrees(mut self, resolver: Arc<dyn WorktreeResolver>) -> Self {
        self.worktrees = Some(resolver);
        self
    }
}

/// 有界尾部收集器：定长环形缓冲，每字节只写一次（摊销 O(1)）；超出上限即丢最旧前缀并置 `dropped`。
struct TailCapture {
    buf: Vec<u8>,
    cap: usize,
    /// 环形缓冲中有效数据的最旧字节下标。
    start: usize,
    /// 有效字节数（≤ `cap`）。
    filled: usize,
    dropped: bool,
}

impl TailCapture {
    /// 一次按上限定长分配：写满后不再扩容、也不再整体搬移。
    fn new(cap: usize) -> Self {
        Self {
            buf: vec![0u8; cap],
            cap,
            start: 0,
            filled: 0,
            dropped: false,
        }
    }

    /// 把 `bytes` 接到逻辑尾部（可环绕，至多两次 memcpy）。
    fn write_tail(&mut self, bytes: &[u8]) {
        let pos = (self.start + self.filled) % self.cap;
        let first = bytes.len().min(self.cap - pos);
        self.buf[pos..pos + first].copy_from_slice(&bytes[..first]);
        let rest = &bytes[first..];
        if !rest.is_empty() {
            self.buf[..rest.len()].copy_from_slice(rest);
        }
        self.filled += bytes.len();
    }

    /// 追加一段；超出上限时只留最后 `cap` 字节（不按 UTF-8 字符边界调整）。
    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.cap == 0 {
            self.dropped = true;
            return;
        }
        if bytes.len() >= self.cap {
            // 本段已填满上限：之前缓冲的字节全作废，仅「此前为空且恰好填满」不算丢字节。
            if self.filled > 0 || bytes.len() > self.cap {
                self.dropped = true;
            }
            self.buf.copy_from_slice(&bytes[bytes.len() - self.cap..]);
            self.start = 0;
            self.filled = self.cap;
            return;
        }
        if self.filled + bytes.len() <= self.cap {
            self.write_tail(bytes);
            return;
        }
        self.dropped = true;
        let overflow = self.filled + bytes.len() - self.cap;
        self.start = (self.start + overflow) % self.cap;
        self.filled -= overflow;
        self.write_tail(bytes);
    }

    /// 取出尾部字节（按序展开，容量恰为字节数）与「是否丢过早期字节」的标记。
    fn into_vec(self) -> (Vec<u8>, bool) {
        let mut out = Vec::with_capacity(self.filled);
        if self.filled > 0 {
            let first = self.filled.min(self.cap - self.start);
            out.extend_from_slice(&self.buf[self.start..self.start + first]);
            out.extend_from_slice(&self.buf[..self.filled - first]);
        }
        (out, self.dropped)
    }
}

/// 读尽管道（`Ok(0)` / `Err` 才停），全程只保留最后 `cap` 字节 —— 达上限也不提前返回，写入方不会因管道关闭被杀。
async fn drain_tail<R: tokio::io::AsyncRead + Unpin>(mut reader: R, cap: usize) -> (Vec<u8>, bool) {
    let mut capture = TailCapture::new(cap);
    let mut chunk = [0u8; STREAM_CHUNK];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => capture.push(&chunk[..n]),
        }
    }
    capture.into_vec()
}

/// 沙箱拒绝归因：denied 时在结果末段追加诊断；`exit_code` 为 `None` 时仍查 `blocked()`（插话打断场景）。
fn with_denied_notice(
    result: ToolResult,
    #[cfg_attr(not(feature = "sandbox"), allow(unused_variables))] exec: &Exec,
    #[cfg_attr(not(feature = "sandbox"), allow(unused_variables))] child: &Child,
    #[cfg_attr(not(feature = "sandbox"), allow(unused_variables))] exit_code: Option<i32>,
    #[cfg_attr(not(feature = "sandbox"), allow(unused_variables))] stderr: &[u8],
) -> ToolResult {
    #[cfg(feature = "sandbox")]
    {
        let mut result = result;
        let blocked = child.blocked();
        // 无退码且无 blocked ⇒ 无从归因（被我们杀的，不是沙箱拒绝）。
        let code = exit_code.unwrap_or(0);
        let attributable = blocked.is_some() || exit_code.is_some();
        if attributable
            && let Some(sb) = exec.sandbox()
            && let ys_seabox::ExitReason::Denied { message, .. } =
                sb.classify_output(code, blocked, stderr)
        {
            result.content.push_str(&format!(
                "\n\n沙箱拒绝：{message}\n本次写根：{}\n要放开：会话级 `/sandbox off`（立刻生效，不用重启，也不改 config.toml）。",
                crate::launch::write_roots_text(exec)
            ));
        }
        result
    }
    #[cfg(not(feature = "sandbox"))]
    {
        result
    }
}

/// 把 stdout 与 stderr 合并成一条文本（stdout 在前）；渲染与落盘必须用同一份字节，否则尾部对不上。
fn combine_output(stdout: &[u8], stderr: &[u8]) -> String {
    let stdout = crate::decode::decode_output_borrowed(stdout);
    let stderr = crate::decode::decode_output_borrowed(stderr);

    let mut combined = String::new();
    if !stdout.is_empty() {
        combined.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    combined
}

/// 组装工具结果：stdout+stderr 合并、超限尾截断、非零退码标错；`note` 追加在正文后、退码行前且不影响 `is_error`；截断或 `capped` 时用 `spill_text` 落盘并给出路径（`capped` 时落盘的只是尾部，措辞为 `Partial output`）。
fn render_result(
    stdout: &[u8],
    stderr: &[u8],
    exit_code: Option<i32>,
    note: Option<&str>,
    spill_text: Option<&str>,
    spill_root: &Path,
    capped: bool,
) -> ToolResult {
    let combined = combine_output(stdout, stderr);
    // 「丢弃了多少行」的通知由本工具前插；`total_lines - shown_lines` 即被丢弃行数。
    let truncated = ys_tool::tail(&combined, ys_tool::MAX_LINES, ys_tool::MAX_BYTES);
    let mut content = truncated.content;
    let dropped = truncated.total_lines - truncated.shown_lines;
    if dropped > 0 || capped {
        // 落盘失败不影响主结果 —— 只是少了「去哪看落盘文本」这条路。
        let pointer = spill_text
            .and_then(|text| spill_into(spill_root, text))
            .map(|p| {
                let label = if capped {
                    "部分输出"
                } else {
                    "完整输出"
                };
                format!(" {label}: {p}")
            })
            .unwrap_or_default();
        let notice = match (capped, dropped) {
            (true, 0) => format!(
                "[输出超过 {OUTPUT_CAP_MIB} MiB 捕获上限；较早的输出已被丢弃。{pointer}]"
            ),
            (true, n) => format!(
                "[输出超过 {OUTPUT_CAP_MIB} MiB 捕获上限；较早的输出已被丢弃。已截断 {n} 行。{pointer}]"
            ),
            (false, n) => format!("[已截断 {n} 行。{pointer}]"),
        };
        content.insert_str(0, &format!("{notice}\n\n"));
    }

    // 注记追加在正文之后、退码行之前：截断通知紧贴正文，且「失败结果末行是退码行」不位移。
    if let Some(note) = note {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str(note);
    }

    // 检查退出码（被信号杀死时 code 为 None，不视作「非零退码」）
    if let Some(code) = exit_code
        && code != 0
    {
        return ToolResult::text(
            format!("{content}\n\n命令以退出码 {code} 结束"),
            true,
        );
    }

    ToolResult::text(content, false)
}

/// 收场（杀进程组）之后取回已捕获的管道内容 —— 有界等待（孙进程未随组死时到期就放弃）。
async fn drain_after_kill(
    out_task: &mut tokio::task::JoinHandle<(Vec<u8>, bool)>,
    err_task: &mut tokio::task::JoinHandle<(Vec<u8>, bool)>,
) -> (Vec<u8>, Vec<u8>, bool) {
    let settle = async {
        let (out, err) = tokio::join!(&mut *out_task, &mut *err_task);
        let (out, out_capped) = out.unwrap_or_default();
        let (err, err_capped) = err.unwrap_or_default();
        (out, err, out_capped || err_capped)
    };
    match tokio::time::timeout(PIPE_SETTLE, settle).await {
        Ok(triple) => triple,
        Err(_) => {
            out_task.abort();
            err_task.abort();
            (Vec::new(), Vec::new(), false)
        }
    }
}

/// 插话打断但输出未能取回（杀组后管道未收束）时的附言。
const STEER_LOST_NOTE: &str = "[输出未能取回：杀组后管道未收束]";

/// 因**用户插话**提前收口的结果：`is_error = false`（不是失败），已捕获的输出照旧交还。
fn steered_result(
    stdout: &[u8],
    stderr: &[u8],
    note: Option<&str>,
    spill_root: &Path,
    capped: bool,
) -> ToolResult {
    const STEER_NOTE: &str = "[bash: 命令被用户插话打断。插话会在本批工具调用结束后进上下文 —— \
         先读它再决定下一步。上面是打断前已产出的输出；那之后的部分没有执行。]";
    let combined = match note {
        Some(note) => format!("{note}\n{STEER_NOTE}"),
        None => STEER_NOTE.to_string(),
    };
    // 退出码传 `None`：是我们杀掉的，`code` 不承载语义（见 `render_result` 的既有约定）。
    let full = combine_output(stdout, stderr);
    render_result(
        stdout,
        stderr,
        None,
        Some(&combined),
        Some(&full),
        spill_root,
        capped,
    )
}

/// 把给定文本落盘并返回路径（stdout+stderr 合并；被 cap 截断时只是尾部）：`<bg_root>/bash-full/<pid>-<seq>.log`；失败一律 `None`。
fn spill_into(bg_root: &std::path::Path, text: &str) -> Option<String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let root = bg_root.join("bash-full");
    std::fs::create_dir_all(&root).ok()?;
    let pid = std::process::id();
    let path = root.join(format!("{pid}-{}.log", SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&path, text).ok()?;
    Some(path.to_string_lossy().into_owned())
}

/// 决策冗余 `cd`：本工具每次都在 `self.workspace` 起 shell，故指向它的 `cd` 零位移。
fn plan_cd_strip<'a>(command: &'a str, workspace: &Path) -> (&'a str, Option<String>) {
    match redundant_root_cd(command, workspace) {
        Some(tail) => (
            tail,
            Some(format!(
                "[bash: 这个 shell 已在 {} 启动；开头的 cd 被去掉了]",
                workspace.display()
            )),
        ),
        None => (command, None),
    }
}

/// 只认第一段的 `cd <path> && 余下`（`余下` 须非空）；两侧 canonicalize 失败时退化为字面比较，`cd ~`/`$VAR`/`-`/`;`/裸 `cd` 及指向子目录的位移一概不认。
fn redundant_root_cd<'a>(command: &'a str, workspace: &Path) -> Option<&'a str> {
    let rest = command.trim_start();
    let after = rest.strip_prefix("cd")?;
    // `cd` 之后必须是空白，否则是 `cdrom` / `cdparanoia` 这类命令词的开头
    if !after.starts_with(char::is_whitespace) {
        return None;
    }
    let (token, tail) = take_shell_token(after.trim_start())?;
    // 只认 `&&` 且其后真有命令（`cd <目录> &&` 在 `sh` 里是语法错误）。
    let rest = tail.trim_start().strip_prefix("&&")?;
    if rest.trim().is_empty() {
        return None;
    }

    let target = Path::new(token);
    // 空串（`cd "" && …`）在 `sh` 里是失败的切目录，且 `join("")` 会退化成 `workspace/` ⇒ 不守卫会误判冗余。
    if target.as_os_str().is_empty() {
        return None;
    }
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        workspace.join(target)
    };
    let same = match (resolved.canonicalize(), workspace.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        // 任一侧解析不到（目录不存在等）⇒ 退化为字面比较：宁可少说一行，不说错一句
        _ => resolved == workspace,
    };
    // 返回**余下的命令**（`&&` 之后）。调用方据此执行剥离后的命令。
    same.then(|| rest.trim_start())
}

/// 从头切一个 shell 词（裸串读到空白或 shell 元字符，引号串读到配对引号）；元字符必须断词，否则 `cd /a&&ls` 会把 `&&ls` 吃进路径。
fn take_shell_token(s: &str) -> Option<(&str, &str)> {
    let first = s.chars().next()?;
    if first == '\'' || first == '"' {
        let body = &s[first.len_utf8()..];
        let end = body.find(first)?;
        Some((&body[..end], &body[end + first.len_utf8()..]))
    } else {
        let end = s
            .find(|c: char| c.is_whitespace() || "&;|<>()".contains(c))
            .unwrap_or(s.len());
        (end > 0).then(|| (&s[..end], &s[end..]))
    }
}

/// 尽力终止整个进程树（含孙进程），委托 [`proc_group::kill_group_async`]（本 crate 唯一实现）。
pub(crate) async fn kill_process_group(pid: u32) {
    let _ = proc_group::kill_group_async(pid).await;
}

/// 收场：先杀进程树（含孙进程），再杀直接子进程兜底，最后收尸组长；顺序不可颠倒（收尸后 pid 可被复用）。
async fn terminate(child: &mut Child, pid: u32) {
    // 沙箱子进程的 `kill()` 本身就是组杀，只有直通子进程需要单独补一次组杀。
    if matches!(child, Child::Plain { .. }) {
        kill_process_group(pid).await;
    }
    let _ = child.kill();
    let _ = child.wait().await;
}

/// `worktree` 入参：缺省 ⇒ `None`；非字符串或空串 ⇒ `InvalidInput`（模型改参数就能修）。`bash` 与 `bash_bg` 共用。
pub(crate) fn worktree_input(input: &Value) -> Result<Option<String>, ToolError> {
    unknown_input_key(input, &["command", "timeout", "worktree"])?;
    let Some(raw) = input.get("worktree") else {
        return Ok(None);
    };
    match raw.as_str() {
        Some(name) if !name.is_empty() => Ok(Some(name.to_string())),
        _ => Err(ToolError::InvalidInput(
            "worktree 必须是非空字符串".to_string(),
        )),
    }
}

/// 不认识的参数硬报错（不静默丢）：`bash` / `bash_bg` 的参数面就这几个，剩下的都是模型写错了名。
fn unknown_input_key(input: &Value, allowed: &[&str]) -> Result<(), ToolError> {
    let Some(obj) = input.as_object() else {
        return Ok(());
    };
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ToolError::InvalidInput(format!(
                "不认识的参数 `{key}`（可用：{}）",
                allowed.join(" / ")
            )));
        }
    }
    Ok(())
}

/// 失败文案属「名字非法」类（模型改个参数就能修）⇒ `InvalidInput`；其余（分支不对、落点被占、建树失败）⇒ `is_error`。
/// 判据是**前缀**（`WorktreeError::InvalidName` 的 Display），不用子串 —— 树名会嵌进别的文案里。
fn is_invalid_name_message(msg: &str) -> bool {
    msg.starts_with("非法的 worktree 名")
}

/// 未注入解析器时的拒绝结果：宿主的装配状态不对，改参数无用。
fn no_worktree_resolver(name: &str) -> ToolResult {
    ToolResult::text(
        format!("本会话未装配受管 worktree 解析器，无法进入 worktree {name}"),
        true,
    )
}

/// 本次调用的工作目录：带 `worktree` 时换成该树，否则就是本会话 workspace。
struct WorktreeTarget {
    name: String,
    path: PathBuf,
}

impl WorktreeTarget {
    /// 成功结果里的回显注记（与 `cd` 剥离注记同一位置）。
    fn note(&self) -> String {
        format!("[已切到受管 worktree {}：{}]", self.name, self.path.display())
    }
}

/// 树名备好的结果：`Ready` 换 cwd；`Denied` 是宿主侧状态不对（`is_error` 结果，不适成 `ToolError`）。
enum WorktreePrep {
    Ready {
        cwd: PathBuf,
        target: WorktreeTarget,
    },
    Denied(ToolResult),
}

/// 两段注记拼成一段（worktree 切换在前、`cd` 剥离在后，空一行隔开）；都无 ⇒ `None`。
fn combine_notes(worktree_note: Option<String>, cd_note: Option<String>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(note) = worktree_note {
        parts.push(note);
    }
    if let Some(note) = cd_note {
        parts.push(note);
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// 工作目录不成立 ⇒ 硬报错（放行到 spawn 只会得到与「命令本身有问题」无法区分的报错）。
async fn ensure_workspace(workspace: &Path) -> Result<(), ToolError> {
    match tokio::fs::metadata(workspace).await {
        Ok(meta) if !meta.is_dir() => Err(ToolError::Execution(format!(
            "工作目录不是目录：{}",
            workspace.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ToolError::Execution(format!(
            "工作目录不存在：{}",
            workspace.display()
        ))),
        // 存在且是目录，或「读不到但不是 NotFound」⇒ 交给原有 spawn 路径报
        _ => Ok(()),
    }
}

#[async_trait::async_trait]
impl Tool for BashTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "bash",
            &crate::shell::tool_description(),
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "要执行的 shell 命令" },
                    "timeout": { "type": "number", "description": "超时秒数" },
                    "worktree": { "type": "string", "description": "受管 worktree 名。本次调用在那一棵树里跑（只换 cwd）。不改会话工作区，也不改写根。" }
                },
                "required": ["command"]
            }),
        )
    }

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let command = input["command"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("缺少 'command'".into()))?;
        let timeout_secs = input["timeout"].as_u64();

        // 超时一律由工具自己发现（取小后的 deadline）⇒ 走杀进程组分支，而非外层 drop future 时只剩 `kill_on_drop`。
        let deadline = effective_deadline(timeout_secs.map(Duration::from_secs), ctx.tool_budget);

        // 不带 `worktree` ⇒ 与既有行为逐字节相同（本会话 workspace + 本会话 `Exec`）。
        let (cwd, worktree) = match worktree_input(&input)? {
            Some(name) => match self.prepare_worktree_async(&name).await? {
                WorktreePrep::Ready { cwd, target } => (cwd, Some(target)),
                WorktreePrep::Denied(result) => return Ok(result),
            },
            None => (self.workspace.clone(), None),
        };
        let exec = self.exec.clone();

        ensure_workspace(&cwd).await?;

        // 冗余 `cd` 前缀（指向本次调用的工作目录）零位移 ⇒ 剔除后再执行。
        let (effective_command, cd_note) = plan_cd_strip(command, &cwd);
        let note = combine_notes(worktree.as_ref().map(WorktreeTarget::note), cd_note);

        let args = crate::shell::shell_args(&effective_command);
        let mut child = exec
            .spawn_cancellable(
                SpawnSpec {
                    program: crate::shell::SHELL_PROGRAM,
                    args: &args,
                    cwd: &cwd,
                    stdio: StdioTarget::Piped,
                },
                // 满额等待期间也要能被打断，不只是子进程跑起来之后。
                ctx.boundary,
            )
            .await?;

        let pid = child.id();

        // **组长退出 ≠ 管道排空**（孙进程可能仍持写端）⇒ 排空自己也受生效 deadline 约束。
        let stdout_pipe = child.take_stdout().expect("stdout 已 piped");
        let stderr_pipe = child.take_stderr().expect("stderr 已 piped");
        let mut out_task = tokio::spawn(async move {
            let mut pipe = stdout_pipe;
            drain_tail(&mut *pipe, OUTPUT_CAP_BYTES).await
        });
        let mut err_task = tokio::spawn(async move {
            let mut pipe = stderr_pipe;
            drain_tail(&mut *pipe, OUTPUT_CAP_BYTES).await
        });

        // 生效 deadline 的**绝对时刻**与时长 —— 两个阶段共用同一份上界。
        let deadline_at = deadline.map(|d| (Instant::now() + d, d));
        let boundary = ctx.boundary;

        let outcome = wait_for_completion(
            &mut child,
            &mut out_task,
            &mut err_task,
            boundary,
            deadline_at,
        )
        .await;

        self.finish(
            command, pid, child, out_task, err_task, outcome, note, &exec, &cwd,
        )
        .await
    }
}

impl BashTool {
    /// 解析树名并备好本次调用的 cwd（不再换执行器）；不改会话工作区。内部会派生 git 并等名额（阻塞）⇒ 挪到阻塞线程池，不在 async 上下文卡住 runtime。
    async fn prepare_worktree_async(&self, name: &str) -> Result<WorktreePrep, ToolError> {
        let Some(resolver) = self.worktrees.as_ref().map(Arc::clone) else {
            return Ok(WorktreePrep::Denied(no_worktree_resolver(name)));
        };
        let owned = name.to_string();
        tokio::task::spawn_blocking(move || {
            let path = match resolver.resolve(&owned) {
                Ok(path) => path,
                Err(msg) if is_invalid_name_message(&msg) => {
                    return Err(ToolError::InvalidInput(msg));
                }
                Err(msg) => return Ok(WorktreePrep::Denied(ToolResult::text(msg, true))),
            };
            Ok(WorktreePrep::Ready {
                cwd: path.clone(),
                target: WorktreeTarget {
                    name: owned,
                    path,
                },
            })
        })
        .await
        .unwrap_or_else(|e| Err(ToolError::Execution(format!("解析 worktree 失败：{e}"))))
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_steered(
        &self,
        taken: Option<(Vec<u8>, Vec<u8>, bool)>,
        out_task: &mut tokio::task::JoinHandle<(Vec<u8>, bool)>,
        err_task: &mut tokio::task::JoinHandle<(Vec<u8>, bool)>,
        exit_code: Option<i32>,
        note: Option<&str>,
    ) -> Result<(ToolResult, Vec<u8>), ToolError> {
        let _ = exit_code;
        let (stdout, stderr, capped, lost) = match taken {
            Some((o, e, c)) => (o, e, c, false),
            None => {
                let (o, e, c) = drain_after_kill(out_task, err_task).await;
                let lost = o.is_empty() && e.is_empty();
                (o, e, c, lost)
            }
        };
        let combined = match (note, lost) {
            (Some(n), true) => format!("{n}\n{STEER_LOST_NOTE}"),
            (Some(n), false) => n.to_string(),
            (None, true) => STEER_LOST_NOTE.to_string(),
            (None, false) => String::new(),
        };
        let note = (!combined.is_empty()).then_some(combined.as_str());
        let result = steered_result(
            &stdout,
            &stderr,
            note,
            &self.spill_root,
            capped,
        );
        Ok((result, stderr))
    }

    /// 收场：按结局分流（正常渲染 / 超时过继后台 / 中止与等待失败则杀组）。
    #[allow(clippy::too_many_arguments)]
    async fn finish(
        &self,
        command: &str,
        pid: u32,
        mut child: Child,
        mut out_task: tokio::task::JoinHandle<(Vec<u8>, bool)>,
        mut err_task: tokio::task::JoinHandle<(Vec<u8>, bool)>,
        outcome: WaitResult,
        note: Option<String>,
        exec: &Exec,
        workspace: &Path,
    ) -> Result<ToolResult, ToolError> {
        match outcome {
            Ok((stdout, stderr, exit_code, capped)) => {
                // 落盘文本（与 `render_result` 内的合并顺序逐字节一致）；`capped` 时它只是尾部。
                let full = combine_output(&stdout, &stderr);
                let result = render_result(
                    &stdout,
                    &stderr,
                    exit_code,
                    note.as_deref(),
                    Some(&full),
                    &self.spill_root,
                    capped,
                );
                Ok(with_denied_notice(result, exec, &child, exit_code, &stderr))
            }
            // 超时转后台：进程不杀，过继给注册表由完成通知送达；仅在已挂后台能力（交互式 TUI）时可用。
            Err(WaitOutcome::TimedOut(deadline)) if self.backgrounds.is_some() => {
                let (tasks, slot) = self.backgrounds.as_ref().expect("已断言 Some");
                let tasks = tasks.clone();
                let session = slot.get();
                // 过继：只登记 pid（无法转交活句柄给 watcher 的注册表，收尸交给 watcher）。
                let pid = if pid == 0 {
                    return Err(ToolError::Execution(
                        "命令已超时但拿不到它的 pid —— 无法转交后台".into(),
                    ));
                } else {
                    pid
                };
                let handle =
                    tasks.adopt_pid(pid, &session, command.to_string(), workspace.to_path_buf());

                // watcher 接管已在跑的排空任务（管道已被 `take()` 走），先排空再 wait；孙进程持写端时两者都不会早返回。
                tokio::spawn(async move {
                    let mut child = child;
                    let (out, err) = tokio::join!(out_task, err_task);
                    let (tail_out, _) = out.unwrap_or_default();
                    let (tail_err, _) = err.unwrap_or_default();
                    if !tail_out.is_empty() || !tail_err.is_empty() {
                        let mut tail = String::new();
                        tail.push_str(&crate::decode::decode_output(&tail_out));
                        tail.push_str(&crate::decode::decode_output(&tail_err));
                        tasks.append_output(handle, &tail);
                    }
                    let code = child.wait().await.ok().and_then(|s| s.code());
                    tasks.mark_finished(handle, code);
                });

                let mut text = format!(
                    "命令超过了 {}s 超时，现在已在后台运行。\n\
                     handle: {}\n\
                     它跑完后结果会自动送达 —— 不要 poll 它。现在继续做你自己的部分。",
                    deadline_secs(deadline),
                    handle.label()
                );
                // 注记不能丢：`sandbox_lost` 是「这次调用不受限运行」，转后台后更要说。
                if let Some(note) = note.as_deref() {
                    text.push_str("\n\n");
                    text.push_str(note);
                }
                Ok(ToolResult::text(text, false))
            }
            // 插话：先杀组（与中止同一段），**再取回已捕获的输出**（中止那条路直接丢弃）。
            Err(WaitOutcome::Steered { taken }) => {
                terminate(&mut child, pid).await;
                let (result, stderr) = self
                    .finish_steered(taken, &mut out_task, &mut err_task, None, note.as_deref())
                    .await?;
                Ok(with_denied_notice(result, exec, &child, None, &stderr))
            }
            Err(outcome) => {
                // 中止 / 超时（未挂后台能力）/ 等待失败：先杀进程组（含孙进程），再杀子进程兜底，最后收尸
                terminate(&mut child, pid).await;
                // 已丢弃输出，读取任务不必再等（孙进程可能仍持写端）
                out_task.abort();
                err_task.abort();
                Err(match outcome {
                    WaitOutcome::Aborted => ToolError::Execution("被用户中止".into()),
                    WaitOutcome::Steered { .. } => unreachable!("Steered 已在上方单独分流"),
                    WaitOutcome::TimedOut(deadline) => ToolError::Timeout(format!(
                        "命令在 {} 秒后超时",
                        deadline_secs(deadline)
                    )),
                    WaitOutcome::Failed(msg) => {
                        ToolError::Execution(format!("等待命令失败：{msg}"))
                    }
                })
            }
        }
    }
}

/// 两阶段等待：先排空管道到 EOF，再等组长退出并收尸；两阶段共用同一份 deadline 与中止边界。
async fn wait_for_completion(
    child: &mut Child,
    out_task: &mut tokio::task::JoinHandle<(Vec<u8>, bool)>,
    err_task: &mut tokio::task::JoinHandle<(Vec<u8>, bool)>,
    boundary: Option<&dyn BoundarySource>,
    deadline_at: Option<(Instant, Duration)>,
) -> WaitResult {
    // ── 阶段 A：排空管道 ──完成条件是管道 EOF 而非组长退出；此阶段绝不得 `try_wait`/`wait`。
    let drained = {
        let drain = async {
            let (out, err) = tokio::join!(&mut *out_task, &mut *err_task);
            (out.unwrap_or_default(), err.unwrap_or_default())
        };
        tokio::select! {
            biased;
            result = drain => Ok(result),
            reason = wait_interrupt(boundary) => Err(match reason {
                Interrupt::Abort => WaitOutcome::Aborted,
                // 阶段 A 未取回输出 ⇒ 交给 `drain_after_kill` 去等排空任务收束。
                Interrupt::Steer => WaitOutcome::Steered { taken: None },
            }),
            _ = wait_deadline(deadline_at) => Err(WaitOutcome::TimedOut(
                deadline_at.map(|(_, d)| d).unwrap_or_default(),
            )),
        }
    };

    // ── 阶段 B：组长退出并收尸 ──收尸放最后，否则 pid 可被复用 ⇒ `kill -9 -{pid}` 会打到无关进程组。
    match drained {
        Err(outcome) => Err(outcome),
        Ok(((stdout, out_capped), (stderr, err_capped))) => {
            let wait = child.wait();
            tokio::pin!(wait);
            let exited = tokio::select! {
                biased;
                result = &mut wait => match result {
                    Ok(status) => Ok(status.code()),
                    Err(e) => Err(WaitOutcome::Failed(e.to_string())),
                },
                reason = wait_interrupt(boundary) => {
                    // 输出已在阶段 A 取走（`JoinHandle` 已消费，再 poll 会 panic）⇒ 随结局带去。
                    let taken = Some((stdout, stderr, out_capped || err_capped));
                    let outcome = match reason {
                        Interrupt::Abort => WaitOutcome::Aborted,
                        Interrupt::Steer => WaitOutcome::Steered { taken },
                    };
                    return Err(outcome);
                }
                _ = wait_deadline(deadline_at) => Err(WaitOutcome::TimedOut(
                    deadline_at.map(|(_, d)| d).unwrap_or_default(),
                )),
            };
            match exited {
                Ok(exit_code) => Ok((stdout, stderr, exit_code, out_capped || err_capped)),
                Err(outcome) => Err(outcome),
            }
        }
    }
}

/// 这些用例靠 POSIX shell（`sh` / `fake_bin` 脚本）造夹具，故只在 unix 上编译。
#[cfg(test)]
mod tests {
    #![cfg(unix)]

    use super::*;

    fn make_ctx() -> ToolContext<'static> {
        ToolContext::new(None, PathBuf::from("."), PathBuf::from("."))
    }

    /// 描述即契约：每次调用在 `workspace` 起新 shell、相对路径按它解析、`cd` 不跨调用；只陈述事实不写禁令。
    #[test]
    fn spec_description_states_the_cwd_contract() {
        let tool = BashTool::new(PathBuf::from("."));
        let d = tool.spec().description;
        assert!(
            d.contains("workspace 根"),
            "描述须说明每次调用的工作目录；description = {d}"
        );
        assert!(
            d.contains("`cd`") && d.contains("不会在调用之间保留"),
            "描述须说明 `cd` 不跨调用保留（否则模型仍会防御性加前缀）；description = {d}"
        );
        assert!(
            !d.contains("system prompt"),
            "描述不得依赖可能被 SYSTEM.md 短路掉的系统提示文本；description = {d}"
        );
        assert!(
            !d.contains("do not prefix") && !d.contains("or chain"),
            "描述只陈述事实，不写禁令与逃生口；description = {d}"
        );
    }

    /// 临时目录名含**进程内原子序号 + `process::id()`**（并行安全的既有样板，见 `read.rs`）。
    fn test_dir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "agent_tools_basic_bash_test_{id}_{}_{seq}",
            std::process::id()
        ))
    }

    /// 子进程不得继承 agent 的 stdin（`cat`/`rg` 无路径参数时读 stdin，永不 EOF 则阻塞到超时）；故重执行测试二进制并把 stdin 接成永不关闭的管道。
    #[test]
    fn bash_does_not_inherit_agent_stdin() {
        const INNER: &str = "YS_BASH_STDIN_INNER";
        const MARKER: &str = "YS_BASH_STDIN_MARKER";

        if std::env::var_os(INNER).is_some() {
            // 内层：留下 marker，防「过滤器没命中、0 个测试也退出 0」的假绿。
            if let Some(marker) = std::env::var_os(MARKER) {
                std::fs::write(marker, b"ran").expect("写 marker");
            }

            let rt = tokio::runtime::Runtime::new().expect("建 tokio runtime");
            rt.block_on(async {
                let dir = test_dir();
                tokio::fs::create_dir_all(&dir).await.unwrap();
                let tool = BashTool::new(dir.clone());

                let started = Instant::now();
                let result = tokio::time::timeout(
                    TOOL_CALL_GUARD,
                    tool.call(json!({ "command": "cat", "timeout": 2 }), make_ctx()),
                )
                .await
                .expect("cat 不应挂起（2s 工具超时应有界）");
                let elapsed = started.elapsed();

                let result = result.expect("读 stdin 的命令必须正常返回，不是超时错误");
                assert!(
                    !result.is_error,
                    "cat 读空 stdin 应成功：{}",
                    result.content
                );
                assert!(result.content.is_empty(), "没有输入 ⇒ 输出为空");
                assert!(
                    elapsed < Duration::from_secs(1),
                    "应远小于 2s 超时；实际 {elapsed:?}（说明 stdin 未被接成 null）"
                );

                let _ = tokio::fs::remove_dir_all(&dir).await;
            });
            return;
        }

        // 外层：起一根永不关闭的管道作为内层测试进程的 stdin。
        let exe = std::env::current_exe().expect("取当前测试二进制");
        let marker = test_dir().join("ran");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        let mut child = std::process::Command::new(exe)
            .arg("--exact")
            .arg("bash::tests::bash_does_not_inherit_agent_stdin")
            .env(INNER, "1")
            .env(MARKER, &marker)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("重新执行测试二进制");
        // 写端要自己持有：`Child::wait` 会 drop stdin（std 防死锁）⇒ 管道 EOF、缺陷不复现。
        let stdin = child.stdin.take().expect("stdin 已 piped");
        let status = child.wait().expect("等内层测试退出");
        drop(stdin);

        assert!(
            marker.exists(),
            "内层用例没有被执行（过滤器未命中）—— 无法证明 stdin 契约"
        );
        assert!(
            status.success(),
            "内层用例失败（{status:?}）：子进程很可能继承了永不 EOF 的 stdin"
        );
        let _ = std::fs::remove_dir_all(marker.parent().unwrap());
    }

    #[tokio::test]
    async fn test_bash_echo() {
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = make_ctx();
        let input = json!({ "command": "echo hello" });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(result.content.contains("hello"));
    }

    #[tokio::test]
    async fn test_bash_nonzero_exit() {
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = make_ctx();
        let input = json!({ "command": "exit 42" });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(result.is_error);
        assert!(result.content.contains("以退出码 42 结束"));
    }

    /// 已挂后台能力时超时不杀进程，而是过继给注册表并返回 `bgN` 句柄（进程继续跑，由 watcher 收尾）。
    #[tokio::test]
    async fn test_bash_timeout_hands_off_to_background_when_mounted() {
        let dir = std::env::temp_dir().join(format!(
            "ys-bash-adopt-{}-{}",
            std::process::id(),
            ADOPT_TEST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let tasks = std::sync::Arc::new(crate::background::BackgroundTasks::new(
            dir.clone(),
            crate::background::BgLimits::default(),
        ));
        let slot = crate::background::SessionSlot::new("adopt-test");
        let tool = BashTool::new(dir.clone()).with_backgrounds(tasks.clone(), slot);

        let input = json!({ "command": "sleep 30", "timeout": 1 });
        let result = tokio::time::timeout(Duration::from_secs(10), tool.call(input, make_ctx()))
            .await
            .expect("超时应由工具自己发现")
            .expect("已挂后台 ⇒ 超时应返回 Ok（转后台），不是 Err");

        assert!(!result.is_error, "转后台不是错误");
        assert!(
            result.content.contains("handle: bg"),
            "必须告诉模型句柄；实际 = {}",
            result.content
        );
        assert!(
            result.content.contains("不要 poll 它"),
            "必须明确禁止轮询；实际 = {}",
            result.content
        );

        // 进程没被杀：注册表里有一条仍在跑（或刚结束）的条目。
        assert!(
            !tasks.running_handles("adopt-test").is_empty(),
            "过继的条目应仍在注册表里"
        );

        // 收拾：杀掉那条，避免留下 30s 的 sleep。
        tasks.kill_all("adopt-test");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 超时之后写出的输出也必须落盘 —— watcher 必须接管既有的排空任务，不得重新 `take()`。
    #[tokio::test]
    async fn test_handed_off_command_keeps_output_written_after_the_timeout() {
        let dir = std::env::temp_dir().join(format!(
            "ys-bash-adopt-tail-{}-{}",
            std::process::id(),
            ADOPT_TEST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let tasks = std::sync::Arc::new(crate::background::BackgroundTasks::new(
            dir.clone(),
            crate::background::BgLimits::default(),
        ));
        let tool = BashTool::new(dir.clone()).with_backgrounds(
            tasks.clone(),
            crate::background::SessionSlot::new("tail-test"),
        );

        // 1s 超时；超时**后**才打印 `late` ⇒ 只有在 watcher 接管管道时才可能读到。
        let input = json!({
            "command": "sleep 2; echo late",
            "timeout": 1
        });
        let result = tokio::time::timeout(Duration::from_secs(10), tool.call(input, make_ctx()))
            .await
            .expect("超时应由工具自己发现")
            .expect("已挂后台 ⇒ 应转后台");
        assert!(!result.is_error);

        // 等 watcher 收尾（进程 2s 后才退出，多等一会儿）。
        let h0 = tasks
            .running_handles("tail-test")
            .first()
            .copied()
            .expect("过继后应有一条在跑条目");
        let path0 = tasks.output_path_of(h0).expect("条目应有输出路径");
        let mut text = String::new();
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tasks.sweep().await;
            let handles = tasks.running_handles("tail-test");
            let done = handles.iter().all(|h| {
                tasks
                    .snapshot(*h, "tail-test")
                    .is_some_and(|s| s.state != crate::background::BgState::Running)
            });
            if done {
                text = std::fs::read_to_string(&path0).unwrap_or_default();
                break;
            }
        }
        assert!(
            text.contains("late"),
            "超时之后写出的输出必须落盘（watcher 要接管既有排空任务）；实际 = {text:?}"
        );

        tasks.kill_all("tail-test");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 序列号 —— 临时目录名要含「进程内原子序号 + pid」（并行测试会撞名）。
    static ADOPT_TEST_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    #[tokio::test]
    async fn test_bash_timeout() {
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = make_ctx();
        let input = json!({ "command": "sleep 30", "timeout": 1 });
        // 墙钟上界：超时必须由**工具自己**发现（工具内没有 deadline 时会挂到 sleep 自然结束）
        let result = tokio::time::timeout(Duration::from_secs(10), tool.call(input, ctx))
            .await
            .expect("超时应由工具自己发现（10s 内返回）");

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ToolError::Timeout(_)));
    }

    /// 超时后直接子进程必须已被杀死（`sh` 死于 1s、来不及时 2s 的 `touch`）；只看进程存在性。
    #[tokio::test]
    async fn test_bash_timeout_does_not_leak_child_process() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let sentinel = dir.join("leaked.txt");

        let tool = BashTool::new(dir.clone());
        let ctx = make_ctx();
        let input = json!({
            "command": format!("sleep 2; touch {}", sentinel.display()),
            "timeout": 1
        });

        let started = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(10), tool.call(input, ctx))
            .await
            .expect("call 应在 ~1s 内返回；超过 10s 视为挂起（死锁必须表现为失败）");
        let elapsed = started.elapsed();

        let err = result.expect_err("超时必须返回 Err");
        assert!(
            matches!(err, ToolError::Timeout(_)),
            "expected Timeout, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "超时应按 timeout 收敛（1s），实际耗时 {elapsed:?}"
        );

        // 等过命令里 `sleep 2` 的时点：若子进程没被杀死，此刻 sentinel 已被 touch 出来。
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            !sentinel.exists(),
            "超时后子进程仍存活并执行了 touch（终止动作未生效）：{}",
            sentinel.display()
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 工具 future 被外部 drop ⇒ 只剩 `kill_on_drop` 杀直接子进程（孙进程仍可能成孤儿）；判据是进程存在性。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_dropping_the_tool_future_kills_the_direct_child() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let pid_file = dir.join("leader.pid");
        let secs = unique_sleep_secs(&dir);
        let marker = format!("sleep {secs}");
        // 残留守卫：断言 panic 时也不留孤儿
        let _guard = LeftoverGuard::new(&pid_file, &marker);

        let tool = BashTool::new(dir.clone());
        let ctx = make_ctx();
        // `exec sleep <secs>` 让组长自己变成那个 `sleep`（pid 不变）⇒ 没有孙进程。
        let input = json!({
            "command": format!("echo $$ > '{}'; exec sleep {secs}", pid_file.display())
        });

        let handle = tokio::spawn(async move { tool.call(input, ctx).await });
        let pid = read_pid(&pid_file).await;
        assert_eq!(
            grandchild_alive(pid, &marker),
            Some(true),
            "组长必须已经起来（pid {pid}）"
        );

        // 模拟外层预算到点：drop 工具 future ⇒ `Child` 被 drop ⇒ `kill_on_drop` 生效
        handle.abort();
        let _ = handle.await;

        let gone = wait_until_gone(pid, &marker, Duration::from_secs(5)).await;
        assert!(
            gone,
            "工具 future 被 drop 后直接子进程必须已被 kill_on_drop 杀掉（pid {pid}）"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    // ── D2：超时后孙进程必须一起消失 ──────────────────────────────

    /// 诊断用的进程状态快照：**不 spawn `ps`**（受限环境里 `ps` 会被拒）。
    #[cfg(unix)]
    fn ps_snapshot(pid: u32) -> String {
        let state = match crate::proc_state::proc_state(pid) {
            crate::proc_state::ProcState::Running => "运行中",
            crate::proc_state::ProcState::Zombie => "僵尸",
            crate::proc_state::ProcState::Gone => return String::new(),
            crate::proc_state::ProcState::Unknown => "未知",
        };
        let cmd = crate::proc_state::proc_cmdline(pid).unwrap_or_default();
        format!("{state} {}", cmd.trim())
    }

    /// 失败路径清理：按 pid 杀掉仍活着的残留孙进程（按唯一 `sleep` 标记确认身份，不误伤 pid 复用）。
    #[cfg(unix)]
    async fn kill_leftover_grandchild(pid_file: &Path, marker: &str) {
        let Ok(text) = tokio::fs::read_to_string(pid_file).await else {
            return;
        };
        let Ok(pid) = text.trim().parse::<u32>() else {
            return;
        };
        kill_grandchild(pid, marker);
    }

    /// 拼一条「后台跑 `sleep` 并把 pid 写进文件」的命令：秒数取自测试目录序号 ⇒ 本进程内唯一，按 pid 认领不靠进程名。
    fn grandchild_command(pid_file: &Path, secs: u64) -> String {
        format!("sleep {secs} & echo $! > '{}'; wait", pid_file.display())
    }

    /// 拼一条「组长先退出」的命令（与 [`grandchild_command`] 只差一个 `wait`）⇒ 孙进程独自持有 stdout 管道写端。
    fn leader_exits_first_command(pid_file: &Path, secs: u64) -> String {
        format!("sleep {secs} & echo $! > '{}'", pid_file.display())
    }

    /// 工具调用的墙钟上界 —— 没有它，缺 deadline 时会挂到 `sleep` 自然结束而不是快速失败。
    const TOOL_CALL_GUARD: Duration = Duration::from_secs(10);

    /// 残留孙进程的清理守卫：`Drop` 时按标记确认身份后杀掉，让断言 panic 也不留孤儿。
    struct LeftoverGuard {
        pid_file: PathBuf,
        marker: String,
    }

    impl LeftoverGuard {
        fn new(pid_file: &Path, marker: &str) -> Self {
            Self {
                pid_file: pid_file.to_path_buf(),
                marker: marker.to_string(),
            }
        }
    }

    impl Drop for LeftoverGuard {
        fn drop(&mut self) {
            // panic 展开时不能再 await ⇒ 同步清理
            let Ok(text) = std::fs::read_to_string(&self.pid_file) else {
                return;
            };
            let Ok(pid) = text.trim().parse::<u32>() else {
                return;
            };
            kill_grandchild(pid, &self.marker);
        }
    }

    /// 从测试目录名里取出序号 ⇒ 本次运行内唯一的 `sleep` 秒数。
    fn unique_sleep_secs(dir: &Path) -> u64 {
        let seq = dir
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.rsplit('_').next())
            .and_then(|seq| seq.parse::<u64>().ok())
            .unwrap_or(0);
        900_000 + seq
    }

    /// 该 pid 是否仍是活着的孙进程（存在、非僵尸、命令就是那个 `sleep`）；`None` = 无法判定，不得当成已死。
    fn grandchild_alive(pid: u32, marker: &str) -> Option<bool> {
        use crate::proc_state::ProcState;
        match crate::proc_state::proc_state(pid) {
            ProcState::Gone | ProcState::Zombie => Some(false),
            ProcState::Unknown => None,
            ProcState::Running => Some(
                crate::proc_state::proc_cmdline(pid)
                    .map(|cmd| cmd.contains(marker))
                    .unwrap_or(false),
            ),
        }
    }

    /// 查 pid 的存活状态：`None` = 无法判定 / `Some(None)` = 已收尸 / `Some(Some(状态))`。
    fn ps_stat(pid: u32) -> Option<Option<String>> {
        use crate::proc_state::ProcState;
        match crate::proc_state::proc_state(pid) {
            ProcState::Unknown => None,
            ProcState::Gone => Some(None),
            ProcState::Zombie => Some(Some("Z".to_string())),
            ProcState::Running => Some(Some("R".to_string())),
        }
    }

    /// 按 pid 杀残留孙进程（`Drop` 守卫与异步清理共用）：无法确认身份 ⇒ 不动手。
    fn kill_grandchild(pid: u32, marker: &str) {
        if grandchild_alive(pid, marker) != Some(true) {
            return;
        }
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }

    /// 读 pid 文件（还没写好 ⇒ `None`）—— 观测循环用，不 panic。
    async fn read_pid_if_present(path: &Path) -> Option<u32> {
        let text = tokio::fs::read_to_string(path).await.ok()?;
        text.trim().parse::<u32>().ok()
    }

    /// 等孙进程 pid 文件出现并读出 pid（命令一起来就写，通常在工具返回前就已在）。
    async fn read_pid(path: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(text) = tokio::fs::read_to_string(path).await
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "孙进程 pid 文件始终没出现：{}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 等到该 pid 不再是活着的孙进程（或预算耗尽）；`ps` 无法判定时返回 `false`。
    async fn wait_until_gone(pid: u32, marker: &str, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            match grandchild_alive(pid, marker) {
                Some(false) => return true,
                Some(true) => {}
                None => return false,
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// 无 boundary 路径：超时后孙进程必须不存在（按 pid 查 `ps`，错误文案在修与不修时一模一样）。
    #[tokio::test]
    #[cfg(unix)]
    async fn test_bash_timeout_kills_grandchild_without_boundary() {
        assert_grandchild_killed(make_ctx()).await;
    }

    /// 有 boundary 路径：与无 boundary 同款进程存在性判据（两路走同一份内核）。
    #[tokio::test]
    #[cfg(unix)]
    async fn test_bash_timeout_kills_grandchild_with_boundary() {
        let boundary = ys_protocol::QueueBoundarySource::new();
        assert_grandchild_killed(ctx_with(&boundary)).await;
    }

    /// D2 断言的公共体：跑「后台 `sleep` + `wait`」后断言孙进程消失；三处等待都有上界 ⇒ 注入 bug 快速失败而不挂死。
    #[cfg(unix)]
    async fn assert_grandchild_killed(ctx: ToolContext<'_>) {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let pid_file = dir.join("grandchild.pid");
        let secs = unique_sleep_secs(&dir);
        let marker = format!("sleep {secs}");
        // 断言 panic 也不留孤儿
        let _guard = LeftoverGuard::new(&pid_file, &marker);

        let tool = BashTool::new(dir.clone());
        let input = json!({
            "command": grandchild_command(&pid_file, secs),
            "timeout": 1
        });

        let result = match tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, ctx)).await {
            Ok(result) => result,
            Err(_) => {
                // 工具没按时返回 ⇒ 命令挂到了 `sleep` 的自然结束 ⇒ 先清残留再失败
                kill_leftover_grandchild(&pid_file, &marker).await;
                panic!(
                    "工具调用未在 {TOOL_CALL_GUARD:?} 内返回 —— 工具内没有 deadline \
                     （命令会挂到 sleep 自然结束）"
                );
            }
        };
        let err = result.expect_err("超时必须返回 Err");
        assert!(
            matches!(err, ToolError::Timeout(_)),
            "expected Timeout, got {err:?}"
        );

        let pid = read_pid(&pid_file).await;
        let gone = wait_until_gone(pid, &marker, Duration::from_secs(3)).await;
        // 诊断快照在清理**之前**取 —— 清掉之后就看不到残留进程了
        let snapshot = ps_snapshot(pid);
        if !gone {
            kill_leftover_grandchild(&pid_file, &marker).await;
        }
        assert!(
            gone,
            "超时后孙进程仍在运行（{marker}，pid={pid}）—— 进程组没被杀；ps: {snapshot}"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    // ── 组长先退出：管道排空必须同样受生效 deadline 约束 ──────────────

    /// 「组长先退出 + 孙进程持管道」的公共断言体：工具在生效 deadline 内返回 `Timeout`，且孙进程按 pid 查 `ps` 不存在。
    #[cfg(unix)]
    async fn assert_leader_exited_grandchild_killed(
        ctx: ToolContext<'_>,
        timeout_secs: Option<u64>,
    ) {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let pid_file = dir.join("grandchild.pid");
        let secs = unique_sleep_secs(&dir);
        let marker = format!("sleep {secs}");
        // 断言 panic 也不留孤儿
        let _guard = LeftoverGuard::new(&pid_file, &marker);

        let tool = BashTool::new(dir.clone());
        let mut input = json!({ "command": leader_exits_first_command(&pid_file, secs) });
        if let Some(timeout_secs) = timeout_secs {
            input["timeout"] = json!(timeout_secs);
        }

        let started = Instant::now();
        let result = match tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, ctx)).await {
            Ok(result) => result,
            Err(_) => {
                panic!(
                    "工具调用未在 {TOOL_CALL_GUARD:?} 内返回 —— 管道排空未受生效 deadline 约束 \
                     （孙进程攥着管道写端不放，工具越过自己的 deadline 一直阻塞）"
                );
            }
        };
        let elapsed = started.elapsed();

        let err = result.expect_err("超时必须返回 Err");
        assert!(
            matches!(err, ToolError::Timeout(_)),
            "expected Timeout, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "超时应按生效 deadline 收敛（~1s），实际耗时 {elapsed:?}"
        );

        let pid = read_pid(&pid_file).await;
        let gone = wait_until_gone(pid, &marker, Duration::from_secs(3)).await;
        // 诊断快照在清理**之前**取 —— 清掉之后就看不到残留进程了
        let snapshot = ps_snapshot(pid);
        assert!(
            gone,
            "组长先退出后孙进程仍在运行（{marker}，pid={pid}）—— 进程组没被杀；ps: {snapshot}"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 边界路径 · 组长先退出：这是生产默认形状（每回合都挂 boundary），越过 deadline 阻塞会卡住整轮。
    #[tokio::test]
    #[cfg(unix)]
    async fn test_boundary_path_kills_grandchild_when_leader_exits_first() {
        let boundary = ys_protocol::QueueBoundarySource::new();
        assert_leader_exited_grandchild_killed(ctx_with(&boundary), Some(1)).await;
    }

    /// 无边界路径 · 组长先退出：与有 boundary 路径同款判据（排空不以组长退出为完成）。
    #[tokio::test]
    #[cfg(unix)]
    async fn test_no_boundary_path_kills_grandchild_when_leader_exits_first() {
        assert_leader_exited_grandchild_killed(make_ctx(), Some(1)).await;
    }

    /// 模型不传 `timeout` + 外层预算到点 ⇒ 进程组被杀（判据是进程存在性，不是错误文案）。
    #[tokio::test]
    #[cfg(unix)]
    async fn test_outer_budget_kills_grandchild_without_model_timeout() {
        let ctx = ctx_with_budget(Duration::from_secs(6));
        assert_leader_exited_grandchild_killed(ctx, None).await;
    }

    /// 「先杀后收」的顺序判据：轮询组长 `ps` —— 退出的组长须仍是僵尸（`Z`），且孙进程活着时组长不得被回收。
    #[tokio::test]
    #[cfg(unix)]
    async fn test_group_is_killed_before_the_leader_is_reaped() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let leader_file = dir.join("leader.pid");
        let pid_file = dir.join("grandchild.pid");
        let secs = unique_sleep_secs(&dir);
        let marker = format!("sleep {secs}");
        let _guard = LeftoverGuard::new(&pid_file, &marker);

        // 组长写下自己的 pid 后立刻退出（**不带 `wait`**）⇒ 孙进程独自持有管道写端。
        let command = format!(
            "echo $$ > '{}'; sleep {secs} & echo $! > '{}'",
            leader_file.display(),
            pid_file.display()
        );
        let tool = BashTool::new(dir.clone());
        let input = json!({ "command": command, "timeout": 1 });
        let ctx = make_ctx();

        let handle = tokio::spawn(async move { tool.call(input, ctx).await });

        let mut saw_zombie = false;
        let mut reaped_first: Option<String> = None;
        // 观测窗口有上界 —— 工具挂住时观测循环也必须收场（不得把测试挂死）
        let watch_until = Instant::now() + TOOL_CALL_GUARD;
        while !handle.is_finished() && Instant::now() < watch_until {
            if let Some(leader_pid) = read_pid_if_present(&leader_file).await {
                match ps_stat(leader_pid) {
                    // 组长已退出、**未收尸**（僵尸）⇒ 收尸发生在杀组之后
                    Some(Some(stat)) if stat.contains('Z') => saw_zombie = true,
                    // 组长查无此进程 ⇒ 已被收尸
                    Some(None) => {
                        if let Some(gc_pid) = read_pid_if_present(&pid_file).await {
                            // 给 SIGKILL 的落地留一点宽限，再判孙进程是否还活着
                            let grace = Instant::now() + Duration::from_millis(300);
                            while grandchild_alive(gc_pid, &marker) == Some(true)
                                && Instant::now() < grace
                            {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            if grandchild_alive(gc_pid, &marker) == Some(true) {
                                reaped_first = Some(format!(
                                    "组长（pid={leader_pid}）已被收尸，而孙进程（pid={gc_pid}）仍在运行"
                                ));
                                break;
                            }
                        }
                    }
                    // `ps` 无法判定 / 组长还在跑 ⇒ 不作结论
                    None => {}
                    Some(Some(_)) => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let result = tokio::time::timeout(TOOL_CALL_GUARD, handle)
            .await
            .expect("工具调用必须在墙钟上界内返回 —— 管道排空未受生效 deadline 约束")
            .expect("工具调用 task 不应 panic");
        let err = result.expect_err("超时必须返回 Err");
        assert!(
            matches!(err, ToolError::Timeout(_)),
            "expected Timeout, got {err:?}"
        );
        assert!(
            reaped_first.is_none(),
            "顺序错：{} ⇒ 是「先收后杀」（pid 复用窗口）",
            reaped_first.unwrap_or_default()
        );
        assert!(
            saw_zombie,
            "组长退出后应处于僵尸态（Z）—— 它**尚未被收尸**；\
             若实现先收后杀，组长会被立即回收，观察不到 Z"
        );

        let pid = read_pid(&pid_file).await;
        let gone = wait_until_gone(pid, &marker, Duration::from_secs(3)).await;
        let snapshot = ps_snapshot(pid);
        assert!(
            gone,
            "超时后孙进程仍在运行（{marker}，pid={pid}）—— 进程组没被杀；ps: {snapshot}"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn test_bash_stderr() {
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = make_ctx();
        let input = json!({ "command": "echo err >&2" });
        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(result.content.contains("err"));
    }

    // ── 边界控制：`ToolContext.boundary` 报 Abort 时中止命令 ──────────────

    /// 挂载了 `QueueBoundarySource` 的 ctx 构造辅助。
    fn ctx_with(boundary: &ys_protocol::QueueBoundarySource) -> ToolContext<'_> {
        ToolContext::new(Some(boundary), PathBuf::from("."), PathBuf::from("."))
    }

    /// 没有任何边界信号时，挂载 `boundary` 不得改变既有行为。
    #[tokio::test]
    async fn test_bash_boundary_present_without_abort_runs_normally() {
        let boundary = ys_protocol::QueueBoundarySource::new();
        let tool = BashTool::new(PathBuf::from("."));
        let input = json!({ "command": "echo ok" });

        let result = tool.call(input, ctx_with(&boundary)).await.unwrap();

        assert!(!result.is_error);
        assert!(result.content.contains("ok"));
    }

    /// 命令启动前已置 Abort → 立刻收场，不跑满命令。
    #[tokio::test]
    async fn test_bash_aborted_before_start_returns_immediately() {
        use ys_protocol::Boundary;

        let boundary = ys_protocol::QueueBoundarySource::new();
        boundary.push(Boundary::Abort);
        assert!(boundary.is_aborted());

        let tool = BashTool::new(PathBuf::from("."));
        let input = json!({ "command": "sleep 10" });

        let started = Instant::now();
        let result = tool.call(input, ctx_with(&boundary)).await;
        let elapsed = started.elapsed();

        let err = result.expect_err("Abort 后不应成功返回");
        assert!(
            matches!(err, ToolError::Execution(ref m) if m.contains("中止")),
            "expected abort Execution error, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "Abort 应立即中止，实际耗时 {elapsed:?}"
        );
    }

    /// 命令运行**期间**收到 Abort → 进程被终止，`call` 很快返回（不等 10 秒）。
    #[tokio::test]
    async fn test_bash_abort_mid_command_kills_it() {
        use std::sync::Arc;
        use ys_protocol::{Boundary, QueueBoundarySource};

        let boundary = Arc::new(QueueBoundarySource::new());
        let producer = Arc::clone(&boundary);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            producer.push(Boundary::Abort);
        });

        let tool = BashTool::new(PathBuf::from("."));
        let input = json!({ "command": "sleep 10" });

        let started = Instant::now();
        let result = tool.call(input, ctx_with(&boundary)).await;
        let elapsed = started.elapsed();

        let err = result.expect_err("运行中 Abort 应终止命令");
        assert!(
            matches!(err, ToolError::Execution(ref m) if m.contains("中止")),
            "expected abort Execution error, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "不应等到命令自然结束（10s），实际耗时 {elapsed:?}"
        );
    }

    /// 阶段 B（排空已 EOF、还在等组长退出）命中插话：不得二次 poll 已消费的 `JoinHandle`（会 panic）。
    #[tokio::test]
    #[cfg(unix)]
    async fn test_bash_steer_stage_b_keeps_drained_output() {
        use ys_protocol::Boundary;

        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let boundary = std::sync::Arc::new(ys_protocol::QueueBoundarySource::new());
        let producer = std::sync::Arc::clone(&boundary);
        // 阶段 A 立刻结束（无孙进程持写端）→ 进入阶段 B；组长还活着（sleep）
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            producer.push(Boundary::Steer(ys_core::Message {
                role: ys_core::Role::User,
                content: vec![ys_core::ContentBlock::Text {
                    text: "先看这个".into(),
                }],
            }));
        });

        let tool = BashTool::new(dir.clone());
        // 先吐输出，**再关掉两个写端** ⇒ 阶段 A 立刻 EOF 收束；组长仍活着 ⇒ 插话只能在阶段 B 命中。
        let input = json!({ "command": "echo stage-b-output; exec 1>&- 2>&-; sleep 30" });
        let result = tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, ctx_with(&boundary)))
            .await
            .expect("阶段 B 命中插话也必须能收口");
        let result = result.expect("被插话打断不是错误");
        assert!(!result.is_error, "插话打断不是错误：{}", result.content);
        assert!(
            result.content.contains("stage-b-output"),
            "阶段 A 已取回的输出不得丢（否则就是对已消费的 JoinHandle 二次 poll）：{}",
            result.content
        );
        assert!(
            result.content.contains("被用户插话打断"),
            "仍须说清为何停在这里：{}",
            result.content
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 挂载 `boundary` 时，既有的 `timeout` 语义仍生效（未投 Abort 也必须在到期时中止）。
    #[tokio::test]
    async fn test_bash_timeout_still_applies_with_boundary() {
        let boundary = ys_protocol::QueueBoundarySource::new();
        let tool = BashTool::new(PathBuf::from("."));
        let input = json!({ "command": "sleep 10", "timeout": 1 });

        let started = Instant::now();
        // 墙钟上界：命令的 `sleep 10` 远长于此 ⇒ 工具内没有 deadline 时会在这里卡住
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            tool.call(input, ctx_with(&boundary)),
        )
        .await
        .expect("超时应由工具自己发现（8s 内返回）");
        let elapsed = started.elapsed();

        let err = result.expect_err("超时应中止");
        assert!(
            matches!(err, ToolError::Timeout(_)),
            "expected Timeout, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "超时应按 timeout 收敛（1s），实际耗时 {elapsed:?}"
        );
    }

    /// 命令运行期间用户插话 ⇒ 进程组被杀、提前收场、已产出输出回喂，且插话仍在队列里（工具不得偷吃）。
    #[tokio::test]
    #[cfg(unix)]
    async fn test_bash_steer_mid_command_stops_it() {
        use ys_protocol::Boundary;

        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let pid_file = dir.join("grandchild.pid");
        // 长命令：插话必须把它提前收口（若旧行为它要跑满 30s）。
        let secs = 30;
        let marker = format!("sleep {secs}");
        let _guard = LeftoverGuard::new(&pid_file, &marker);

        let boundary = std::sync::Arc::new(ys_protocol::QueueBoundarySource::new());
        let steer = Boundary::Steer(ys_core::Message {
            role: ys_core::Role::User,
            content: vec![ys_core::ContentBlock::Text {
                text: "停一下，先看别的".into(),
            }],
        });
        // 命令**跑起来之后**才插话（真实时序：插话总是在工具已在跑时到达）
        let producer = std::sync::Arc::clone(&boundary);
        let steer_for_task = steer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            producer.push(steer_for_task);
        });
        assert!(boundary.is_empty(), "插话尚未到达");

        let tool = BashTool::new(dir.clone());
        // 先把输出吐出来，再挂到 `wait` 上 —— 插话到达时命令正卡在阶段 B。
        let input = json!({
            "command": format!(
                "echo started; {} ; wait",
                grandchild_command(&pid_file, secs)
            )
        });

        let started = Instant::now();
        let result = tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, ctx_with(&boundary)))
            .await
            .expect("插话应在 100ms 轮询后收口");
        let elapsed = started.elapsed();

        let result = result.expect("被插话打断不是错误（是我们杀的）");
        assert!(
            elapsed < Duration::from_secs(5),
            "插话必须提前收口（不得跑满 {secs}s），实际耗时 {elapsed:?}"
        );
        assert!(!result.is_error, "插话打断不是错误：{}", result.content);
        assert!(
            result.content.contains("started"),
            "打断前已产出的 stdout 必须回喂：{}",
            result.content
        );
        assert!(
            result.content.contains("被用户插话打断"),
            "结果必须告诉模型为何停在这里：{}",
            result.content
        );
        assert!(
            result.content.contains("插话会在本批工具调用结束后进上下文"),
            "必须告诉模型插话还在队列里、先读它：{}",
            result.content
        );

        // ③ 孙进程被组杀（不是自然退出）
        let pid = read_pid(&pid_file).await;
        let gone = wait_until_gone(pid, &marker, Duration::from_secs(3)).await;
        let snapshot = ps_snapshot(pid);
        if !gone {
            kill_leftover_grandchild(&pid_file, &marker).await;
        }
        assert!(
            gone,
            "孙进程应随组被杀（{marker}，pid={pid}）；ps: {snapshot}"
        );

        // ④ 插话**未被消费**：仍排着，等轮边界
        assert_eq!(boundary.len(), 1, "工具不得消费用户的插话");
        assert_eq!(boundary.take(), Some(steer), "插话原样留在队列里");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 未超限：`truncate::tail` 原样返回（含尾随换行），无需通知。
    #[test]
    fn test_tail_truncate_short() {
        let input = "line1\nline2\nline3\n";
        let result = ys_tool::tail(input, ys_tool::MAX_LINES, ys_tool::MAX_BYTES);
        assert_eq!(result.content, input);
        assert_eq!(result.shown_lines, result.total_lines);
    }

    /// 超限：保留末尾（含最后一行）且确有行被丢弃（= 调用方会拼出 `[Truncated N lines.]`）。
    #[test]
    fn test_tail_truncate_long() {
        let lines: Vec<String> = (1..=3000).map(|i| format!("line{i}")).collect();
        let input = lines.join("\n");
        let result = ys_tool::tail(&input, ys_tool::MAX_LINES, ys_tool::MAX_BYTES);
        assert!(result.shown_lines < result.total_lines);
        assert!(result.content.contains("line3000"));
    }

    /// 走完整 `call` 路径钉住 `[Truncated N lines.]` 的字面文案与具体 N：3000 行 × 40 B 让字节闸先于行数闸生效，`51200 / 41 = 1248` ⇒ N = 1752。
    #[tokio::test]
    async fn test_bash_truncation_notice_reports_exact_line_count() {
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = make_ctx();
        // 输出 3000 行、每行恰好 40 个 'x'（纯 ASCII，字节数 = 字符数）。
        let input = json!({
            "command":
                "awk 'BEGIN { s=\"\"; for (i=0;i<40;i++) s=s \"x\"; for (i=0;i<3000;i++) print s }'"
        });

        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(
            result
                .content
                .starts_with("[已截断 1752 行。 完整输出: "),
            "通知文案（含丢弃行数）必须精确，并带全文路径；实际开头：{:?}",
            result.content.chars().take(80).collect::<String>()
        );
        // 通知 2 行（正文 + 空行）+ 保留的 1248 行。
        assert_eq!(
            result.content.lines().count(),
            2 + 1248,
            "通知后应恰好保留 1248 行正文"
        );
        // 尾截断的语义：保留的是**末尾**。
        assert!(
            result.content.lines().skip(2).all(|l| l == "x".repeat(40)),
            "保留正文应全为 40 字节行"
        );
    }

    /// 注入的落盘根目录生效：全文落在该根目录的 `bash-full/` 下（而不是进程默认临时目录）。
    #[tokio::test]
    async fn test_bash_spill_root_is_injected() {
        let root = test_dir();
        std::fs::create_dir_all(&root).unwrap();
        let tool = BashTool::new(PathBuf::from(".")).with_spill_root(root.clone());
        let input = json!({
            "command":
                "awk 'BEGIN { s=\"\"; for (i=0;i<40;i++) s=s \"x\"; for (i=0;i<3000;i++) print s }'"
        });

        let result = tool.call(input, make_ctx()).await.unwrap();
        let path = result
            .content
            .split("完整输出: ")
            .nth(1)
            .and_then(|s| s.split(']').next())
            .expect("截断必须给出落盘路径")
            .trim()
            .to_string();
        assert!(
            Path::new(&path).starts_with(&root),
            "落盘必须在注入的根目录下：{path}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 截断时必须给出完整输出的落盘路径，且该路径真能读到被丢掉的头部（否则头部对模型永久不可达）。
    #[tokio::test]
    async fn test_bash_truncation_spills_full_output() {
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = make_ctx();
        // 首行是哨兵（会被尾截断丢掉），后面 3000 行撑满字节闸。
        let input = json!({
            "command":
                "echo SENTINEL_HEAD; awk 'BEGIN { s=\"\"; for (i=0;i<40;i++) s=s \"x\"; for (i=0;i<3000;i++) print s }'"
        });

        let result = tool.call(input, ctx).await.unwrap();

        assert!(!result.is_error);
        assert!(
            result.content.contains("完整输出: "),
            "截断必须给出全文路径；实际开头：{:?}",
            result.content.chars().take(200).collect::<String>()
        );
        // 哨兵行在保留的尾部里**看不到**（证明真的被截断了）。
        assert!(!result.content.contains("SENTINEL_HEAD"));

        // 从通知里抽出路径，验证完整输出真的落了盘、且含被丢掉的首行。
        let path = result
            .content
            .split("完整输出: ")
            .nth(1)
            .and_then(|s| s.split(']').next())
            .expect("完整输出: 后应跟路径")
            .trim()
            .to_string();
        let spilled = std::fs::read_to_string(&path).expect("落盘文件必须可读");
        assert!(
            spilled.contains("SENTINEL_HEAD"),
            "完整输出必须包含被截断丢掉的首行；path = {path}"
        );
        assert_eq!(spilled.lines().count(), 3001, "完整输出不得被截断");

        let _ = std::fs::remove_file(&path);
    }

    /// 落盘目录层次必须与 `sweep_bg_root` 对得上（`root/<dir>/<file>`），多一层就永远不被清理。
    #[test]
    fn spill_path_is_two_levels_below_bg_root() {
        let dir = test_dir();
        std::fs::create_dir_all(&dir).unwrap();

        let path = spill_into(&dir, "body").expect("应能落盘");
        let rel = std::path::Path::new(&path)
            .strip_prefix(&dir)
            .expect("落点必须在 bg_root 之下");

        // 恰好 `bash-full/<file>` 两段。
        assert_eq!(
            rel.components().count(),
            2,
            "目录层次必须是 root/<dir>/<file>，否则 sweep_bg_root 扫不到；rel = {rel:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "body");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 未截断时不得落盘（模型已拿到全部内容，写盘是纯浪费）。
    #[tokio::test]
    async fn test_bash_no_spill_when_not_truncated() {
        let tool = BashTool::new(PathBuf::from("."));
        let result = tool
            .call(json!({ "command": "echo short" }), make_ctx())
            .await
            .unwrap();
        assert!(!result.is_error);
        assert!(!result.content.contains("完整输出: "));
        assert!(!result.content.contains("[Truncated"));
    }

    // ==================== 有界尾部收集（`OUTPUT_CAP_BYTES`） ====================

    /// 收集器：多段总量超 cap ⇒ 只留最后 cap 字节、置 `dropped`；恰好 cap ⇒ 不置且内容完整。
    #[test]
    fn tail_capture_keeps_last_cap_bytes_and_flags_drops() {
        let mut capture = TailCapture::new(10);
        capture.push(b"0123456");
        capture.push(b"789abc");
        let (kept, dropped) = capture.into_vec();
        assert_eq!(kept, b"3456789abc", "只留最后 10 字节（丢了最旧的 3 个）");
        assert!(dropped, "超过上限必须置 dropped");
        assert_eq!(kept.len(), 10);

        // 恰好等于上限：不丢字节、不置标记。
        let mut exact = TailCapture::new(6);
        exact.push(b"abc");
        exact.push(b"def");
        let (kept, dropped) = exact.into_vec();
        assert_eq!(kept, b"abcdef");
        assert!(!dropped, "恰好等于上限不算丢弃");

        // 单块大于 cap：只留该块的最后 cap 字节，且后续小块仍按尾滑动。
        let mut big = TailCapture::new(4);
        big.push(b"0123456789");
        big.push(b"XY");
        let (kept, dropped) = big.into_vec();
        assert_eq!(kept, b"89XY");
        assert!(dropped, "单块超限也必须置 dropped");
    }

    /// 非对齐的变长分块 + 环绕：结果必须等于朴素尾截断（钉住环形缓冲的 wrap 边界）。
    #[test]
    fn tail_capture_matches_naive_tail_for_irregular_chunks() {
        const CAP: usize = 37;
        let source: Vec<u8> = (0..5000u32).map(|i| (i % 256) as u8).collect();

        let mut capture = TailCapture::new(CAP);
        let mut naive: Vec<u8> = Vec::new();
        let mut at = 0usize;
        let mut step = 1usize;
        while at < source.len() {
            let end = (at + step).min(source.len());
            capture.push(&source[at..end]);
            naive.extend_from_slice(&source[at..end]);
            if naive.len() > CAP {
                naive.drain(..naive.len() - CAP);
            }
            at = end;
            step = (step * 3 + 1) % 91 + 1;
        }

        let (kept, dropped) = capture.into_vec();
        assert_eq!(kept, naive, "环形缓冲结果必须等于「保留最后 CAP 字节」");
        assert!(dropped);
        assert_eq!(kept.len(), CAP);
    }

    /// 总量 10× cap：展开后恰为 cap 字节（旧缓冲不得泄漏进结果），内容等于最后 cap 字节；内部缓冲定长由 `TailCapture::new` 保证，本用例不观测私有字段。
    #[test]
    fn tail_capture_bounded_over_ten_times_cap() {
        const CHUNK: usize = 8 * 1024;
        let cap = OUTPUT_CAP_BYTES;
        let total_chunks = cap * 10 / CHUNK;

        let mut capture = TailCapture::new(cap);
        let chunk_of = |i: usize| vec![(i % 251) as u8; CHUNK];
        for i in 0..total_chunks {
            capture.push(&chunk_of(i));
        }
        let (kept, dropped) = capture.into_vec();

        assert_eq!(
            kept.len(),
            cap,
            "展开后必须恰为 cap 字节（旧缓冲不得泄漏进结果）"
        );
        assert_eq!(
            kept.capacity(),
            cap,
            "展开后容量必须恰为 cap（不得为旧缓冲多分配或泄漏多余容量）"
        );
        assert!(dropped, "总量超上限必须置 dropped");

        // 期望值：最后 cap/CHUNK 段逐段拼接的分布。
        let mut expected = Vec::with_capacity(cap);
        for i in (total_chunks - cap / CHUNK)..total_chunks {
            expected.extend_from_slice(&chunk_of(i));
        }
        assert_eq!(kept, expected, "内容必须是输入的最后 cap 字节");
    }

    /// 超限不杀进程且仍读到 EOF：先 2.5 MiB 输出、再写哨兵文件，调用必须成功且哨兵文件存在。
    #[tokio::test]
    async fn test_bash_output_beyond_cap_does_not_kill_command_and_still_reads_to_eof() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let tool = BashTool::new(dir.clone());

        // 60000 行 × 41 B ≈ 2.46 MiB > 2 MiB 上限；尾部与哨兵文件在超限输出之后。
        let command = "echo FIRST_LINE_SENTINEL; \
             awk 'BEGIN { s=\"\"; for (i=0;i<40;i++) s=s \"x\"; for (i=0;i<60000;i++) print s }'; \
             echo LAST_LINE_SENTINEL; echo done > marker";
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            tool.call(json!({ "command": command }), make_ctx()),
        )
        .await
        .expect("超限输出不得让调用挂起")
        .expect("超限不杀进程 ⇒ 应正常返回");

        assert!(!result.is_error, "超限不是错误：{}", result.content);
        let notice = result.content.lines().next().unwrap_or_default();
        assert!(
            result.content.starts_with('[') && notice.ends_with(']'),
            "通知必须是一行 [..] 前缀；实际 = {notice:?}"
        );
        assert!(
            notice.contains(&format!("{OUTPUT_CAP_MIB} MiB"))
                && notice.contains("较早的输出已被丢弃"),
            "通知须显式说明 {OUTPUT_CAP_MIB} MiB 上限与早期输出被丢弃；实际 = {notice:?}"
        );
        assert!(
            notice.contains("部分输出: "),
            "被 cap 截断时落盘指针不得叫 Full output；实际 = {notice:?}"
        );
        assert!(!notice.contains("完整输出"), "实际 = {notice:?}");
        // 正文是尾截断后的内容：最早的行不见、最后一行的哨兵仍在。
        assert!(
            !result.content.contains("FIRST_LINE_SENTINEL"),
            "最早的输出必须已被丢弃"
        );
        assert!(
            result.content.contains("LAST_LINE_SENTINEL"),
            "末尾的输出必须保留"
        );
        assert!(
            dir.join("marker").exists(),
            "超限后命令必须继续跑到 EOF（哨兵文件证明未被杀）"
        );

        if let Some(path) = notice
            .split("部分输出: ")
            .nth(1)
            .and_then(|s| s.split(']').next())
        {
            let _ = std::fs::remove_file(path.trim());
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 被 cap 截断时落盘文件是 cap 后的尾部：可读、≤ 2 MiB 且接近满是 cap、含末尾哨兵、不含最早的行。
    #[tokio::test]
    async fn test_bash_output_beyond_cap_spills_partial_output() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let tool = BashTool::new(dir.clone());

        let command = "echo FIRST_LINE_SENTINEL; \
             awk 'BEGIN { s=\"\"; for (i=0;i<40;i++) s=s \"x\"; for (i=0;i<60000;i++) print s }'; \
             echo LAST_LINE_SENTINEL";
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            tool.call(json!({ "command": command }), make_ctx()),
        )
        .await
        .expect("超限输出不得让调用挂起")
        .expect("超限不杀进程 ⇒ 应正常返回");

        assert!(!result.is_error);
        let path = result
            .content
            .split("部分输出: ")
            .nth(1)
            .and_then(|s| s.split(']').next())
            .expect("被 cap 截断时通知里应有 部分输出 路径")
            .trim()
            .to_string();
        let spilled = std::fs::read(&path).expect("落盘文件必须可读");
        assert!(
            spilled.len() <= OUTPUT_CAP_BYTES,
            "落盘的只是 cap 后的尾部，不得超过 2 MiB；实际 = {} 字节",
            spilled.len()
        );
        assert!(
            spilled.len() > OUTPUT_CAP_BYTES - 8192,
            "落盘的尾部应接近满 cap（至多短一个 8 KiB 读块）；实际 = {} 字节",
            spilled.len()
        );
        let text = String::from_utf8_lossy(&spilled);
        assert!(
            text.contains("LAST_LINE_SENTINEL"),
            "落盘文件必须含最后一行"
        );
        assert!(
            !text.contains("FIRST_LINE_SENTINEL"),
            "落盘文件不得含最早的行（它已被 cap 丢弃）"
        );

        let _ = std::fs::remove_file(&path);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    // ==================== 冗余 `cd` 的事实回显（见 `redundant_root_cd`） ====================

    /// 只认「命令开头的 `cd` 落回 workspace 本身」= 零位移（纯函数用例，不起进程）。
    #[test]
    fn test_redundant_root_cd_accepts_only_zero_displacement_forms() {
        let dir = test_dir();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let ws = dir.canonicalize().unwrap();
        let abs = ws.display().to_string();
        let name = ws.file_name().unwrap().to_string_lossy().to_string();

        for cmd in [
            format!("cd {abs} && ls"),
            format!("cd {abs}&&ls"),
            format!("cd '{abs}' && ls"),
            format!("cd \"{abs}\" && ls"),
            format!("cd {abs}/. && ls"),
            format!("cd {abs}/../{name} && ls"),
            format!("  cd {abs} && ls"),
            format!("\ncd {abs} && ls"),
            "cd . && ls".to_string(),
            format!("cd {abs} && cd sub && ls"),
        ] {
            let tail = redundant_root_cd(&cmd, &ws);
            assert!(tail.is_some(), "应判为冗余：{cmd}");
            // 剥离后的余下命令**必须以 `ls` 结尾**（前缀确实被摘掉了）。
            assert!(
                tail.is_some_and(|t| t.ends_with("ls")),
                "剥离结果应是 `&& ` 之后的命令：{cmd} ⇒ {tail:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判定的反例：有真实位移的、不在开头的、静态判不出指向的，一律不判冗余。
    #[test]
    fn test_redundant_root_cd_rejects_everything_else() {
        let dir = test_dir();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let ws = dir.canonicalize().unwrap();
        let abs = ws.display().to_string();

        for cmd in [
            // 真实位移
            format!("cd {abs}/sub && ls"),
            "cd .. && ls".to_string(),
            "cd /tmp && ls".to_string(),
            // 不在开头：本模块只判开头的「开局钉位置」
            format!("ls && cd {abs} && make"),
            // 静态判不出指向何处，或语义不是路径
            "cd ~/x && ls".to_string(),
            "cd $ROOT && ls".to_string(),
            "cd - && ls".to_string(),
            "cd && ls".to_string(),
            // 词边界与空输入
            "cdx && ls".to_string(),
            // 词边界守卫唯一的可观测点：没有守卫时 `cd<abs>` 会被切成 `cd` + `<abs>` ⇒ 误报。
            format!("cd{abs} && ls"),
            "cd".to_string(),
            "echo hi".to_string(),
            // 空串：`sh` 里 `cd ""` 是**失败**的切目录，不是 no-op
            "cd \"\" && ls".to_string(),
            // 没有下文命令可省 / 只认 `&&` 分隔
            format!("cd {abs}"),
            format!("cd {abs} ; ls"),
            format!("cd {abs} &&"),
        ] {
            assert!(
                redundant_root_cd(&cmd, &ws).is_none(),
                "不应判为冗余：{cmd}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 冗余前缀真的被剥离且注记文案随之改变；走纯函数是因为 `cd <ws> && X` 与 `X` 的输出完全一样。
    #[test]
    fn plan_cd_strip_actually_strips_redundant_prefix() {
        let dir = test_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.canonicalize().unwrap();
        let abs = ws.display().to_string();

        // ① 冗余 ⇒ 执行**剥离后**的命令，注记说 removed。
        let cmd = format!("cd {abs} && echo hi");
        let (effective, note) = plan_cd_strip(&cmd, &ws);
        assert_eq!(effective, "echo hi", "必须真的剥离");
        let note = note.expect("冗余时应回一行事实");
        assert!(note.contains("开头的 cd 被去掉了"), "注记应说明已剥离：{note}");

        // ② 非冗余（`cd` 去**别处**）⇒ 完全不动、不注记。
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let other = format!("cd {abs}/sub && ls");
        let (effective, note) = plan_cd_strip(&other, &ws);
        assert_eq!(effective, other, "有位移的 cd 绝不剥离");
        assert!(note.is_none(), "非冗余不该注记");

        // ③ 无 `cd` 前缀 ⇒ 不动、不注记。
        let (effective, note) = plan_cd_strip("echo hi", &ws);
        assert_eq!(effective, "echo hi");
        assert!(note.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 走完整 `call`：冗余 `cd` 被剥掉、且只这类调用回一行工具自撰事实；命令输出与 `is_error` 语义逐字节不变。
    #[tokio::test]
    async fn test_redundant_cd_note_is_added_only_when_the_cd_has_no_displacement() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let ws = dir.canonicalize().unwrap();
        let abs = ws.display().to_string();
        let note =
            format!("[bash: 这个 shell 已在 {abs} 启动；开头的 cd 被去掉了]");
        let tool = BashTool::new(ws.clone());

        // ① 无前缀 ⇒ 无注记，输出就是命令输出
        let plain = tool
            .call(json!({ "command": "echo hi" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(plain.content, "hi\n");
        assert!(!plain.content.contains("[bash:"));

        // ② 有前缀 ⇒ 正文逐字节不变，注记追加其后
        let prefixed = tool
            .call(
                json!({ "command": format!("cd {abs} && echo hi") }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert!(!prefixed.is_error);
        assert_eq!(prefixed.content, format!("hi\n\n\n{note}"));

        // ③ 命令失败：注记在，退码行仍是**最后一行**（既有不变量）
        let failed = tool
            .call(
                json!({ "command": format!("cd {abs} && exit 7") }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert!(failed.is_error);
        assert!(failed.content.contains(&note));
        assert_eq!(
            failed.content.lines().last().unwrap(),
            "命令以退出码 7 结束"
        );

        // ④ 空输出：注记独占一行，前面不空行
        let silent = tool
            .call(
                json!({ "command": format!("cd {abs} && true") }),
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(silent.content, note);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 注记与 `[Truncated N lines.]` 的相对顺序：截断通知在最前（紧贴正文），注记在最后。
    #[tokio::test]
    async fn test_redundant_cd_note_does_not_displace_the_truncation_notice() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let ws = dir.canonicalize().unwrap();
        let abs = ws.display().to_string();
        let tool = BashTool::new(ws.clone());

        let input = json!({
            "command": format!(
                "cd {abs} && awk 'BEGIN {{ s=\"\"; for (i=0;i<40;i++) s=s \"x\"; \
                 for (i=0;i<3000;i++) print s }}'"
            )
        });
        let result = tool.call(input, make_ctx()).await.unwrap();

        assert!(
            result
                .content
                .starts_with("[已截断 1752 行。 完整输出: "),
            "截断通知仍须在最前（带全文路径）；实际开头：{:?}",
            result.content.chars().take(60).collect::<String>()
        );
        assert!(
            result.content.ends_with(&format!(
                "[bash: 这个 shell 已在 {abs} 启动；开头的 cd 被去掉了]"
            )),
            "注记应在最末"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 工作目录不成立 ⇒ 硬报错，而不是让 `spawn` 报一句与「命令本身有问题」无法区分的失败。
    #[tokio::test]
    async fn test_missing_workspace_is_an_explicit_error() {
        let dir = test_dir();
        assert!(!dir.exists(), "本用例要求目录不存在");
        let tool = BashTool::new(dir.clone());

        let err = tool
            .call(json!({ "command": "echo hi" }), make_ctx())
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("工作目录不存在"), "{msg}");
        assert!(msg.contains(&dir.display().to_string()), "{msg}");
    }

    /// 工作目录**是文件**（不是目录）⇒ 文案必须与「不存在」区分开，否则用户查错方向。
    #[tokio::test]
    async fn test_workspace_that_is_not_a_directory_is_an_explicit_error() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let file = dir.join("not-a-dir");
        tokio::fs::write(&file, "x").await.unwrap();
        let tool = BashTool::new(file.clone());

        let err = tool
            .call(json!({ "command": "echo hi" }), make_ctx())
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("不是目录"), "{msg}");
        assert!(msg.contains(&file.display().to_string()), "{msg}");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    // ── D1：工具内始终有 deadline，且超时文案写**生效值** ──────────────

    /// 挂上**外层工具预算**的上下文 —— 无 boundary。
    fn ctx_with_budget(budget: Duration) -> ToolContext<'static> {
        ToolContext::new(None, PathBuf::from("."), PathBuf::from(".")).with_tool_budget(budget)
    }

    /// 挂上**外层工具预算**且**挂 boundary** 的上下文。
    fn ctx_with_boundary_and_budget(
        boundary: &ys_protocol::QueueBoundarySource,
        budget: Duration,
    ) -> ToolContext<'_> {
        ToolContext::new(Some(boundary), PathBuf::from("."), PathBuf::from("."))
            .with_tool_budget(budget)
    }

    /// 模型传 `timeout: 900` + 外层 300s ⇒ 生效 deadline = 295s（取外层 − 余量，不是模型值）。
    #[test]
    fn test_effective_deadline_takes_the_smaller_of_model_value_and_outer_minus_margin() {
        let effective = effective_deadline(
            Some(Duration::from_secs(900)),
            Some(Duration::from_secs(300)),
        );
        assert_eq!(
            effective,
            Some(Duration::from_secs(295)),
            "生效 deadline 应为外层 300s 减余量 5s"
        );
        assert_eq!(deadline_secs(effective.unwrap()), 295);
    }

    /// 模型不传 `timeout` + 外层 300s ⇒ 仍有 deadline（295s），不是「无 deadline」。
    #[test]
    fn test_effective_deadline_without_model_timeout_is_outer_minus_margin() {
        let effective = effective_deadline(None, Some(Duration::from_secs(300)));
        assert_eq!(
            effective,
            Some(Duration::from_secs(295)),
            "模型没传 timeout 时仍须有 deadline（外层 300s 减余量 5s）"
        );
        assert_eq!(deadline_secs(effective.unwrap()), 295);
    }

    /// 外层预算**没有**挂载 ⇒ 只有模型值约束（沿用既有语义）；两者皆无 ⇒ 无 deadline。
    #[test]
    fn test_effective_deadline_without_outer_budget_follows_the_model_value_only() {
        assert_eq!(
            effective_deadline(Some(Duration::from_secs(900)), None),
            Some(Duration::from_secs(900)),
            "没有外层预算时只受模型值约束"
        );
        assert_eq!(
            effective_deadline(None, None),
            None,
            "既无外层预算也无模型值 ⇒ 无 deadline（跑到自然结束）"
        );
    }

    /// 外层预算 < 余量 ⇒ 钳到**最小正秒数**，不得算出 0 或负数。
    #[test]
    fn test_effective_deadline_clamps_to_a_positive_minimum_when_outer_is_tighter() {
        let effective = effective_deadline(None, Some(Duration::from_secs(3)));
        let effective = effective.expect("外层预算存在 ⇒ 必有 deadline");
        assert_eq!(
            effective,
            Duration::from_secs(1),
            "外层预算小于余量时应钳到最小正秒数"
        );
        assert!(effective_secs_positive(effective));
    }

    /// 生效 deadline 必须是**正**的 —— 0 或负数会让超时立即触发或永不触发。
    fn effective_secs_positive(deadline: Duration) -> bool {
        !deadline.is_zero() && deadline_secs(deadline) >= 1
    }

    /// 生效 deadline 必须严格早于外层预算（否则外层先赢 ⇒ 只剩 `kill_on_drop`）；外层不足 2ns ⇒ `None`。
    #[test]
    fn test_effective_deadline_is_strictly_earlier_than_the_outer_budget() {
        for outer_ms in [1u64, 3, 10, 100, 999, 1000, 5000, 6000, 60_000, 300_000] {
            let outer = Duration::from_millis(outer_ms);
            let effective = effective_deadline(None, Some(outer));
            let Some(effective) = effective else {
                panic!("外层预算 {outer_ms}ms ⇒ 须有生效 deadline");
            };
            assert!(
                effective > Duration::ZERO && effective < outer,
                "生效 deadline {effective:?} 必须是正的且严格早于外层预算 {outer:?}"
            );
        }
        // 外层不足 2ns ⇒ 取半后为 0 ⇒ 无预算可用（不得算出大于外层的值）
        let outer = Duration::from_nanos(1);
        assert_eq!(
            effective_deadline(None, Some(outer)),
            None,
            "外层预算不足 2ns ⇒ 减不出「正的且严格早于外层」的值 ⇒ 无预算可用"
        );
        // 有模型值时：外层视作「没有外层预算」⇒ 只受模型值约束
        assert_eq!(
            effective_deadline(Some(Duration::from_secs(5)), Some(outer)),
            Some(Duration::from_secs(5)),
            "外层预算不足 2ns ⇒ 视作没有外层预算"
        );
    }

    /// 模型传 `timeout: 900`、外层预算 6s ⇒ 生效 1s，文案写 1（不写模型值）。
    #[tokio::test]
    async fn test_timeout_message_writes_the_effective_seconds_not_the_model_value() {
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = ctx_with_budget(Duration::from_secs(6));
        let input = json!({ "command": "sleep 30", "timeout": 900 });

        let started = Instant::now();
        // 墙钟上界：工具内没有 deadline 时会挂到 `sleep 30` 自然结束 ⇒ 必须快速失败
        let err = tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, ctx))
            .await
            .expect("1s 后必须超时返回 Err")
            .expect_err("1s 后必须超时返回 Err");
        let elapsed = started.elapsed();

        assert!(matches!(err, ToolError::Timeout(_)), "got {err:?}");
        let msg = match &err {
            ToolError::Timeout(m) => m.clone(),
            _ => unreachable!(),
        };
        assert!(
            msg.contains("命令在 1 秒后超时"),
            "文案须写生效值（1s），实际：{msg}"
        );
        assert!(!msg.contains("900"), "文案不得写模型传的值（900）：{msg}");
        assert!(
            elapsed < Duration::from_secs(3),
            "超时应按生效 deadline 收敛（~1s），实际耗时 {elapsed:?}"
        );
    }

    /// 模型不传 `timeout` + 外层预算 6s ⇒ 无 boundary 路径同样有 deadline，由工具自己终止（先杀组、再收尸）。
    #[tokio::test]
    async fn test_no_boundary_path_still_times_out_on_the_outer_budget_without_model_timeout() {
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = ctx_with_budget(Duration::from_secs(6));
        let input = json!({ "command": "sleep 30" });

        let started = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(10), tool.call(input, ctx))
            .await
            .expect("无 boundary 路径也必须有 deadline（10s 内必须返回）");
        let elapsed = started.elapsed();

        let err = result.expect_err("超时必须返回 Err");
        assert!(matches!(err, ToolError::Timeout(_)), "got {err:?}");
        let msg = match &err {
            ToolError::Timeout(m) => m.clone(),
            _ => unreachable!(),
        };
        assert!(
            msg.contains("命令在 1 秒后超时"),
            "文案须写生效值（外层 6s 减余量 5s = 1s），实际：{msg}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "超时应按生效 deadline 收敛（~1s），实际耗时 {elapsed:?}"
        );
    }

    /// 有 boundary 路径用**同一份生效值** ⇒ 文案与无 boundary 路径逐字相同。
    #[tokio::test]
    async fn test_boundary_path_uses_the_same_effective_value() {
        let boundary = ys_protocol::QueueBoundarySource::new();
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = ctx_with_boundary_and_budget(&boundary, Duration::from_secs(6));
        let input = json!({ "command": "sleep 30", "timeout": 900 });

        let started = Instant::now();
        // 墙钟上界：工具内没有 deadline 时会挂到 `sleep 30` 自然结束 ⇒ 必须快速失败
        let err = tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, ctx))
            .await
            .expect("1s 后必须超时返回 Err")
            .expect_err("1s 后必须超时返回 Err");
        let elapsed = started.elapsed();

        assert!(matches!(err, ToolError::Timeout(_)), "got {err:?}");
        let msg = match &err {
            ToolError::Timeout(m) => m.clone(),
            _ => unreachable!(),
        };
        assert!(
            msg.contains("命令在 1 秒后超时"),
            "两条路径须用同一份生效值，实际：{msg}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "超时应按生效 deadline 收敛（~1s），实际耗时 {elapsed:?}"
        );
    }

    /// 模型传 `timeout: 0` ⇒ 生效 deadline 为 0 ⇒ 文案逐字写 0，不得抬到 1。
    #[tokio::test]
    async fn test_timeout_message_writes_zero_when_the_effective_deadline_is_zero() {
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = make_ctx();
        let input = json!({ "command": "sleep 30", "timeout": 0 });

        let started = Instant::now();
        let err = tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, ctx))
            .await
            .expect("生效 deadline 为 0 ⇒ 必须立刻返回 Err（10s 内返回）")
            .expect_err("生效 deadline 为 0 ⇒ 必须返回 Err");
        let elapsed = started.elapsed();

        assert!(matches!(err, ToolError::Timeout(_)), "got {err:?}");
        let msg = match &err {
            ToolError::Timeout(m) => m.clone(),
            _ => unreachable!(),
        };
        assert!(
            msg.contains("命令在 0 秒后超时"),
            "文案须逐字写生效值（0s），实际：{msg}"
        );
        assert!(
            !msg.contains("after 1 seconds"),
            "文案不得把 0 抬到 1：{msg}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "生效 deadline 为 0 ⇒ 必须立刻返回，实际耗时 {elapsed:?}"
        );
    }

    /// 「无 deadline」档位（挂 boundary、不挂 `tool_budget`、不传 `timeout`）下正常命令必须正常返回。
    #[tokio::test]
    async fn test_no_deadline_tier_returns_a_normal_command() {
        let boundary = ys_protocol::QueueBoundarySource::new();
        let tool = BashTool::new(PathBuf::from("."));
        let ctx = ctx_with(&boundary);
        assert!(
            ctx.tool_budget.is_none(),
            "本用例的前提是不挂 tool_budget（否则不是「无 deadline」档位）"
        );
        let input = json!({ "command": "echo no-deadline-tier" });

        let result = tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, ctx))
            .await
            .expect("无 deadline 档位的正常命令必须在 10s 内返回")
            .expect("无 deadline 档位的正常命令必须成功返回");

        assert!(!result.is_error, "正常命令不该报错：{}", result.content);
        assert!(
            result.content.contains("no-deadline-tier"),
            "正常命令的输出必须完整返回：{}",
            result.content
        );
    }

    // ==================== 受管 worktree 入参（`worktree`） ====================

    /// 桩解析器：按构造时给的结局回答，不碰磁盘（真解析器在 `apps/ys-agent/src/worktree_resolver.rs`）。
    struct StubResolver {
        outcome: Result<PathBuf, String>,
    }

    impl ys_tool::WorktreeResolver for StubResolver {
        fn resolve(&self, _name: &str) -> Result<PathBuf, String> {
            self.outcome.clone()
        }
    }

    fn stub_resolver(outcome: Result<PathBuf, String>) -> Arc<dyn ys_tool::WorktreeResolver> {
        Arc::new(StubResolver { outcome })
    }

    /// M1：带 `worktree` 的调用在树里跑并回显注记；后续不带 `worktree` 的调用仍回到会话 workspace。
    #[tokio::test]
    async fn bash_with_worktree_does_not_touch_session_workspace() {
        let main = test_dir();
        let tree = test_dir();
        tokio::fs::create_dir_all(&main).await.unwrap();
        tokio::fs::create_dir_all(&tree).await.unwrap();
        let main = main.canonicalize().unwrap();
        let tree = tree.canonicalize().unwrap();
        let tool = BashTool::new(main.clone()).with_worktrees(stub_resolver(Ok(tree.clone())));

        let in_tree = tool
            .call(json!({ "command": "pwd", "worktree": "pr-42" }), make_ctx())
            .await
            .unwrap();
        assert!(
            !in_tree.is_error,
            "在树里 pwd 不该报错：{}",
            in_tree.content
        );
        assert_eq!(
            in_tree.content.lines().next().unwrap(),
            tree.display().to_string(),
            "cwd 必须是该树：{}",
            in_tree.content
        );
        assert!(
            in_tree
                .content
                .contains(&format!("[已切到受管 worktree pr-42：{}]", tree.display())),
            "必须回显注记：{}",
            in_tree.content
        );

        // 会话工作区一字不变：下一次不带 `worktree` 的调用还在原 workspace，且无注记。
        let plain = tool
            .call(json!({ "command": "pwd" }), make_ctx())
            .await
            .unwrap();
        assert_eq!(
            plain.content,
            format!("{}\n", main.display()),
            "不带 worktree 必须回到会话 workspace"
        );

        let _ = tokio::fs::remove_dir_all(&main).await;
        let _ = tokio::fs::remove_dir_all(&tree).await;
    }

    /// 两条注记同时在时**顺序**：worktree 切换在前、`cd` 剥离在后（`combine_notes` 的实参不能对调）。
    #[tokio::test]
    async fn worktree_note_precedes_cd_strip_note() {
        let main = test_dir();
        let tree = test_dir();
        tokio::fs::create_dir_all(&main).await.unwrap();
        tokio::fs::create_dir_all(&tree).await.unwrap();
        let main = main.canonicalize().unwrap();
        let tree = tree.canonicalize().unwrap();
        let tool = BashTool::new(main.clone()).with_worktrees(stub_resolver(Ok(tree.clone())));

        let cmd = format!("cd {} && echo hi", tree.display());
        let out = tool
            .call(json!({ "command": cmd, "worktree": "pr-42" }), make_ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "不该报错：{}", out.content);
        let wt = out
            .content
            .find("[已切到受管 worktree pr-42：")
            .unwrap_or_else(|| panic!("缺 worktree 注记：{}", out.content));
        let cd = out
            .content
            .find("开头的 cd 被去掉了")
            .unwrap_or_else(|| panic!("缺 cd 剥离注记：{}", out.content));
        assert!(wt < cd, "worktree 注记必须在前：{}", out.content);

        let _ = tokio::fs::remove_dir_all(&main).await;
        let _ = tokio::fs::remove_dir_all(&tree).await;
    }

    /// M7：名字非法 ⇒ `InvalidInput`（模型改个参数就能修）。
    #[tokio::test]
    async fn worktree_invalid_name_is_invalid_input() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let msg = "非法的 worktree 名 `..`（InvalidName）：不得为空、不得含 `/` 或 `\\`，也不得是 `.` 或 `..`";
        let tool = BashTool::new(dir.clone()).with_worktrees(stub_resolver(Err(msg.to_string())));

        let err = tool
            .call(json!({ "command": "pwd", "worktree": ".." }), make_ctx())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::InvalidInput(_)),
            "名字非法必须是 InvalidInput，实际：{err:?}"
        );
        assert!(err.to_string().contains("非法的 worktree 名"), "{err}");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// M7：分支不对（宿主状态不对，改参数无用）⇒ `is_error` 结果，不是 `InvalidInput`。
    #[tokio::test]
    async fn wrong_branch_is_error_result_not_invalid_input() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let msg = "受管 worktree pr-42 已存在但分支是 other，不是 worktree-pr-42；拒绝接管。要复用请先 git worktree remove --force <落点>，或换一个树名";
        let tool = BashTool::new(dir.clone()).with_worktrees(stub_resolver(Err(msg.to_string())));

        let result = tool
            .call(json!({ "command": "pwd", "worktree": "pr-42" }), make_ctx())
            .await
            .expect("分支不对走结果，不走 ToolError");
        assert!(result.is_error, "分支不对必须标错：{}", result.content);
        assert!(
            result.content.contains(msg),
            "正文就是解析器的文案：{}",
            result.content
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 未装配解析器 ⇒ `is_error` 结果（宿主装配状态不对，不冒充模型传错参数）。
    #[tokio::test]
    async fn worktree_without_resolver_is_error_result() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let tool = BashTool::new(dir.clone());

        let result = tool
            .call(json!({ "command": "pwd", "worktree": "pr-42" }), make_ctx())
            .await
            .expect("未装配必须走结果，不走 ToolError");
        assert!(result.is_error, "未装配必须标错：{}", result.content);
        assert!(
            result.content.contains("未装配受管 worktree 解析器"),
            "文案须说明未装配：{}",
            result.content
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `worktree` 传空串或非字符串 ⇒ `InvalidInput`（且不碰到解析器）。
    #[tokio::test]
    async fn worktree_non_string_or_empty_is_invalid_input() {
        let tree = test_dir();
        tokio::fs::create_dir_all(&tree).await.unwrap();
        let tool =
            BashTool::new(PathBuf::from(".")).with_worktrees(stub_resolver(Ok(tree.clone())));

        for bad in [json!(""), json!(42), json!(null), json!(true)] {
            let err = tool
                .call(json!({ "command": "pwd", "worktree": bad }), make_ctx())
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidInput(_)),
                "worktree = {bad} 必须是 InvalidInput，实际：{err:?}"
            );
            assert!(
                err.to_string().contains("worktree 必须是非空字符串"),
                "{err}"
            );
        }

        let _ = tokio::fs::remove_dir_all(&tree).await;
    }

    /// 判据是**前缀**不是子串：文案里含「非法的 worktree 名」但不在开头 ⇒ 不算名字非法（否则树名能骗过分类）。
    #[test]
    fn invalid_name_predicate_is_prefix_only() {
        assert!(is_invalid_name_message(
            "非法的 worktree 名 `..`（InvalidName）：不得为空……"
        ));
        assert!(is_invalid_name_message(
            "非法的 worktree 名 `-x`（InvalidName）：……，也不得以 - 开头"
        ));
        assert!(
            !is_invalid_name_message(
                "受管 worktree 非法的 worktree 名 已存在但分支是 other，不是 worktree-pr-42；拒绝接管"
            ),
            "含该词但不在开头 ⇒ 不算名字非法"
        );
        assert!(!is_invalid_name_message("git 命令失败（Git）：…"));
    }

    /// 注记只有一行（不再重建沙箱 ⇒ 没有「未能重建沙箱」那一行）。
    #[test]
    fn worktree_note_names_tree_and_path() {
        let t = WorktreeTarget {
            name: "pr-42".into(),
            path: PathBuf::from("/tmp/trees/pr-42"),
        };
        let note = t.note();
        assert!(
            note.contains("已切到受管 worktree pr-42") && note.contains("/tmp/trees/pr-42"),
            "注记必须说清切到了哪棵树：{note}"
        );
        assert!(
            !note.contains("未能重建沙箱"),
            "不再重建执行器 ⇒ 不得出现旧注记：{note}"
        );
    }

    /// D4：不认识的参数硬报错，文案列出可用参数。
    #[test]
    fn unknown_argument_is_hard_error() {
        let err = worktree_input(&json!({"command": "x", "workdir": "pr-3"}))
            .expect_err("workdir 不是合法参数");
        let msg = err.to_string();
        assert!(msg.contains("workdir"), "文案必须含参数名：{msg}");
        assert!(
            msg.contains("command") && msg.contains("worktree"),
            "文案必须列出可用参数：{msg}"
        );
        assert!(
            worktree_input(&json!({"command": "x", "timeout": 5})).is_ok(),
            "合法的三个参数不得被报错"
        );
    }

    /// schema：`worktree` 是可选字符串，`required` 仍只有 `command`。
    #[test]
    fn spec_declares_optional_worktree_field() {
        let spec = BashTool::new(PathBuf::from(".")).spec();
        let worktree = &spec.parameters["properties"]["worktree"];
        assert_eq!(worktree["type"], "string", "worktree 必须是字符串字段");
        assert!(
            worktree["description"]
                .as_str()
                .is_some_and(|d| !d.is_empty()),
            "worktree 字段必须有说明"
        );
        assert_eq!(
            spec.parameters["required"],
            json!(["command"]),
            "required 仍只含 command"
        );
    }

    // ==================== 沙箱路径（feature = "sandbox"） ====================

    /// 探测沙箱执行器：平台不支持 / 嵌套沙箱（外层已套沙箱）⇒ `None` 跳过。
    #[cfg(all(feature = "sandbox", unix))]
    async fn sandboxed_exec(dir: &Path, policy: &str) -> Option<Exec> {
        if !crate::launch::sandbox_applicable() {
            return None;
        }
        for _ in 0..100 {
            let (exec, _hint) = Exec::detect(dir, Some(policy));
            if exec.sandbox().is_some() {
                return Some(exec);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // macOS 上 `/usr/bin/sandbox-exec` 缺失即降级 ⇒ 那是真失败，不得静默跳过。
        if cfg!(target_os = "macos") {
            panic!("macOS 必须能构造沙箱");
        }
        None
    }

    /// 直接造沙箱执行器（不经 env ⇒ 不被并发用例影响）；本机不可用则 `None` 跳过。
    #[cfg(all(feature = "sandbox", unix))]
    fn direct_sandboxed_exec(dir: &Path, policy: crate::launch::SandboxPolicy) -> Option<Exec> {
        if !crate::launch::sandbox_applicable() {
            return None;
        }
        Exec::sandboxed(dir, policy).ok()
    }

    /// 沙箱 `TMPDIR` 在 `ro` 档下仍可写 ⇒ 拒绝用例必须拿 workspace 与 `TMPDIR` 之外的路径。
    #[cfg(all(feature = "sandbox", unix))]
    fn outside_tmpdir(tag: &str) -> PathBuf {
        crate::test_support::outside_tmpdir(tag)
    }

    /// 沙箱开下跑 `echo hi`：结果必须含 `hi`（证明 `Exec::spawn` 沙箱子进程的管道可读）。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_echo_returns_output() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let Some(exec) = sandboxed_exec(&dir, "rw").await else {
            return;
        };
        let tool = BashTool::new(dir.clone()).with_exec(exec);

        let result = tokio::time::timeout(
            TOOL_CALL_GUARD,
            tool.call(json!({ "command": "echo hi" }), make_ctx()),
        )
        .await
        .expect("沙箱内命令不得挂起")
        .expect("echo 必须正常返回");

        assert!(!result.is_error, "echo 不该报错：{}", result.content);
        assert!(
            result.content.contains("hi"),
            "沙箱子进程的 stdout 必须提得出来；实际：{}",
            result.content
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `ro` 档写 workspace 外 ⇒ 结果末段带 `sandbox denied:` 与可执行的下一步。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_denies_write_outside_workspace() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let Some(exec) = sandboxed_exec(&dir, "ro").await else {
            return;
        };
        let tool = BashTool::new(dir.clone()).with_exec(exec);

        let target = outside_tmpdir("sandbox_denied_outside");
        let _ = std::fs::remove_file(&target);
        let command = format!("touch '{}'", target.display());
        let result = tokio::time::timeout(
            TOOL_CALL_GUARD,
            tool.call(json!({ "command": command }), make_ctx()),
        )
        .await
        .expect("沙箱内 touch 不得挂起")
        .expect("沙箱拒绝走结果，不是 ToolError");

        assert!(
            result.content.contains("沙箱拒绝："),
            "写 workspace 外必须报 sandbox denied；实际：{}",
            result.content
        );
        assert!(
            result.content.contains("本次写根："),
            "拒绝文案须列出本次实际写根；实际：{}",
            result.content
        );
        assert!(
            result.content.contains("/sandbox off"),
            "拒绝文案须给可照做的下一步；实际：{}",
            result.content
        );
        assert!(
            !result.content.contains("sandbox = \"rw\""),
            "不得再指向要重启才能生效的 config.toml 改法；实际：{}",
            result.content
        );
        let _ = std::fs::remove_file(&target);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `rw` 档写 workspace 内 ⇒ 正常成功且不带 `sandbox denied`。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_allows_write_inside_workspace() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let Some(exec) = sandboxed_exec(&dir, "rw").await else {
            return;
        };
        let tool = BashTool::new(dir.clone()).with_exec(exec);

        let result = tokio::time::timeout(
            TOOL_CALL_GUARD,
            tool.call(json!({ "command": "echo inside > inner.txt" }), make_ctx()),
        )
        .await
        .expect("写 workspace 内不得挂起")
        .expect("写 workspace 内必须正常返回");

        assert!(
            !result.is_error,
            "写 workspace 内不该报错：{}",
            result.content
        );
        assert!(
            !result.content.contains("沙箱拒绝："),
            "workspace 内写成功不得带拒绝文案；实际：{}",
            result.content
        );
        assert!(
            dir.join("inner.txt").exists(),
            "workspace 内的文件必须真被写出来"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 带 `worktree` 的调用只换 cwd，写根仍是启动期那一份 ⇒ 树在写根内时相对路径写落进树。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn worktree_call_writes_inside_the_tree() {
        let main = outside_tmpdir("wt_sandbox_main").with_extension("d");
        let tree = main.join(".yushan/worktree/pr-42");
        tokio::fs::create_dir_all(&main).await.unwrap();
        tokio::fs::create_dir_all(&tree).await.unwrap();
        let Some(exec) = sandboxed_exec(&main, "rw").await else {
            let _ = tokio::fs::remove_dir_all(&main).await;
            return;
        };
        let tool = BashTool::new(main.clone())
            .with_exec(exec)
            .with_worktrees(stub_resolver(Ok(tree.clone())));

        let result = tokio::time::timeout(
            TOOL_CALL_GUARD,
            tool.call(
                json!({ "command": "echo in-tree > marker.txt", "worktree": "pr-42" }),
                make_ctx(),
            ),
        )
        .await
        .expect("沙箱内写树不得挂起")
        .expect("沙箱内写树必须正常返回");

        assert!(!result.is_error, "写树不该报错：{}", result.content);
        assert!(
            tree.join("marker.txt").exists(),
            "相对路径必须落在树里；实际结果：{}",
            result.content
        );
        assert!(
            !main.join("marker.txt").exists(),
            "会话 workspace 不得被写"
        );

        let _ = tokio::fs::remove_dir_all(&main).await;
    }

    /// **M3**：带 `worktree` 的调用不重建执行器 —— 沙箱本体还是同一份。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn worktree_call_keeps_the_same_sandbox() {
        let main = outside_tmpdir("wt_same_sandbox").with_extension("d");
        tokio::fs::create_dir_all(&main).await.unwrap();
        let Some(exec) = sandboxed_exec(&main, "ro").await else {
            let _ = tokio::fs::remove_dir_all(&main).await;
            return;
        };
        let before_ptr = exec.sandbox().map(|s| s as *const _ as usize);
        let probe = exec.clone();
        let tool = BashTool::new(main.clone())
            .with_exec(exec)
            .with_worktrees(stub_resolver(Ok(main.clone())));

        let result = tokio::time::timeout(
            TOOL_CALL_GUARD,
            tool.call(
                json!({ "command": "echo x > denied.txt", "worktree": "pr-42" }),
                make_ctx(),
            ),
        )
        .await
        .expect("沙箱内写不得挂起")
        .expect("沙箱拒绝走结果，不是 ToolError");

        assert_eq!(
            probe.sandbox().map(|s| s as *const _ as usize),
            before_ptr,
            "沙箱本体必须是同一份（带 worktree 不重建）"
        );
        assert!(
            result.content.contains("沙箱拒绝："),
            "`ro` 档下在树里写仍应被拒；实际：{}",
            result.content
        );
        let _ = tokio::fs::remove_dir_all(&main).await;
    }

    /// **回归**：`rw` 档必须能跨目录树 `rename`/`link`（需 `Refer`）。
    ///
    /// 缺 `Refer` 时内核回 EXDEV（“无效的跨设备链接”，实际并未跨设备），
    /// 症状是 `cargo build` 这类「写临时目录 → rename 到位」的工具当场挂。
    ///
    /// 用 `ln` 而**不用 `mv`**：`mv` 遇 EXDEV 会回退成「复制 + 删原件」而报成功，
    /// 那条命令永远绿（假绿 — 它根本没走 `rename(2)`）。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_allows_cross_directory_link() {
        let dir = test_dir();
        let from = dir.join("from");
        let to = dir.join("to");
        tokio::fs::create_dir_all(&from).await.unwrap();
        tokio::fs::create_dir_all(&to).await.unwrap();
        let Some(exec) = sandboxed_exec(&dir, "rw").await else {
            return;
        };
        let tool = BashTool::new(dir.clone()).with_exec(exec);

        let command = format!(
            "echo x > '{from}/f' && ln '{from}/f' '{to}/f' && echo LINKED",
            from = from.display(),
            to = to.display()
        );
        let result = tokio::time::timeout(
            TOOL_CALL_GUARD,
            tool.call(json!({ "command": command }), make_ctx()),
        )
        .await
        .expect("跨目录硬链接不得挂起")
        .expect("跨目录硬链接走结果，不是 ToolError");

        assert!(
            result.content.contains("LINKED"),
            "rw 档必须放行跨目录 link（缺 Refer ⇒ EXDEV）；实际：{}",
            result.content
        );
        assert!(
            to.join("f").exists(),
            "link 必须真的生效（目标目录里要有文件）"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 10 MiB 输出 ⇒ 只保留尾 2 MiB（有界尾部收集器生效，落盘也只是尾部）。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_large_output_keeps_only_the_tail() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let Some(exec) = sandboxed_exec(&dir, "rw").await else {
            return;
        };
        let tool = BashTool::new(dir.clone()).with_exec(exec);

        let result = tokio::time::timeout(
            Duration::from_secs(60),
            tool.call(
                json!({ "command": "dd if=/dev/zero bs=1048576 count=10 2>/dev/null" }),
                make_ctx(),
            ),
        )
        .await
        .expect("10 MiB 输出不得挂起")
        .expect("超限不杀进程 ⇒ 应正常返回");

        assert!(
            result.content.len() < 100 * 1024,
            "10 MiB 输出只应保留尾 2 MiB 再经 50 KiB 结果截断；实际 {} 字节",
            result.content.len()
        );
        assert!(
            result.content.contains("2 MiB 捕获上限"),
            "必须说明 2 MiB 上限；实际首行：{}",
            result.content.lines().next().unwrap_or_default()
        );
        let path = result
            .content
            .split("部分输出: ")
            .nth(1)
            .and_then(|s| s.split(']').next())
            .expect("被 cap 截断时通知里应有 部分输出 路径")
            .trim()
            .to_string();
        let spilled = std::fs::read(&path).expect("落盘文件必须可读");
        assert!(
            spilled.len() <= OUTPUT_CAP_BYTES,
            "落盘只应是尾 2 MiB；实际 {} 字节",
            spilled.len()
        );
        assert!(
            spilled.len() > OUTPUT_CAP_BYTES - 8192,
            "落盘尾部应接近满 2 MiB；实际 {} 字节",
            spilled.len()
        );
        let _ = std::fs::remove_file(&path);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 沙箱子进程超时：`terminate` 必须真的把子进程杀掉并收尸，而不是阻塞在 `wait()` 上。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_timeout_kills_and_reaps_the_child() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let Some(exec) = sandboxed_exec(&dir, "rw").await else {
            return;
        };
        let tool = BashTool::new(dir.clone()).with_exec(exec);

        let started = Instant::now();
        let err = tokio::time::timeout(
            TOOL_CALL_GUARD,
            tool.call(json!({ "command": "sleep 30", "timeout": 1 }), make_ctx()),
        )
        .await
        .expect("超时必须由工具自己发现（否则会挂到 sleep 自然结束）")
        .expect_err("超时必须返回 Err");
        let elapsed = started.elapsed();

        assert!(matches!(err, ToolError::Timeout(_)), "got {err:?}");
        assert!(
            elapsed < Duration::from_secs(5),
            "沙箱子进程超时后必须已杀掉并收尸（否则 `wait()` 会阻塞到 sleep 自然结束）；实际 {elapsed:?}"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// M3：沙箱子进程挂 `backgrounds` 时超时过继给注册表 —— 返回「已转后台」的 `Ok` 而非 `Err`。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_timeout_hands_off_to_background_when_mounted() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let Some(exec) = direct_sandboxed_exec(&dir, crate::launch::SandboxPolicy::WorkspaceRw)
        else {
            return;
        };
        let tasks = std::sync::Arc::new(crate::background::BackgroundTasks::new(
            dir.clone(),
            crate::background::BgLimits::default(),
        ));
        let session = "sandbox-adopt-test";
        let slot = crate::background::SessionSlot::new(session);
        let tool = BashTool::new(dir.clone())
            .with_exec(exec)
            .with_backgrounds(tasks.clone(), slot);

        let input = json!({ "command": "sleep 30", "timeout": 1 });
        let result = tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, make_ctx()))
            .await
            .expect("超时应由工具自己发现")
            .expect("已挂后台 ⇒ 超时应返回 Ok（转后台），不是 Err");

        assert!(!result.is_error, "转后台不是错误：{}", result.content);
        assert!(
            result.content.contains("handle: bg"),
            "必须告诉模型句柄；实际 = {}",
            result.content
        );
        assert!(
            !tasks.running_handles(session).is_empty(),
            "过继的条目应仍在注册表里"
        );

        tasks.kill_all(session);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// M4：沙箱子进程 abort ⇒ 整组被杀，孙进程在 3s 内消失且无僵尸。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_abort_kills_the_process_group() {
        use std::sync::Arc;
        use ys_protocol::{Boundary, QueueBoundarySource};

        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let Some(exec) = direct_sandboxed_exec(&dir, crate::launch::SandboxPolicy::WorkspaceRw)
        else {
            return;
        };
        let pid_file = dir.join("grandchild.pid");
        let secs = unique_sleep_secs(&dir);
        let marker = format!("sleep {secs}");
        let _guard = LeftoverGuard::new(&pid_file, &marker);

        let boundary = Arc::new(QueueBoundarySource::new());
        let producer = Arc::clone(&boundary);
        let pid_wait = pid_file.clone();
        tokio::spawn(async move {
            // 等孙进程已起好再投 Abort，否则杀组可能落在 `sleep` 创建之前。
            read_pid(&pid_wait).await;
            producer.push(Boundary::Abort);
        });

        let tool = BashTool::new(dir.clone()).with_exec(exec);
        let input = json!({ "command": grandchild_command(&pid_file, secs) });
        let result = tokio::time::timeout(TOOL_CALL_GUARD, tool.call(input, ctx_with(&boundary)))
            .await
            .expect("abort 后应很快返回");

        let err = result.expect_err("Abort 必须返回 Err");
        assert!(
            matches!(err, ToolError::Execution(ref m) if m.contains("中止")),
            "expected abort Execution error, got {err:?}"
        );

        let pid = read_pid(&pid_file).await;
        let gone = wait_until_gone(pid, &marker, Duration::from_secs(3)).await;
        let snapshot = ps_snapshot(pid);
        if !gone {
            kill_leftover_grandchild(&pid_file, &marker).await;
        }
        assert!(
            gone,
            "abort 后孙进程仍在运行（{marker}，pid={pid}）—— 进程组没被杀；ps: {snapshot}"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// M5：沙箱子进程的 `PATH` / `HOME` / `TMPDIR` 值非空，且 `touch "$TMPDIR/x"` 成功。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn sandbox_env_has_path_home_tmpdir_and_tmpdir_is_writable() {
        let dir = test_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let Some(exec) = direct_sandboxed_exec(&dir, crate::launch::SandboxPolicy::WorkspaceRw)
        else {
            return;
        };
        let tool = BashTool::new(dir.clone()).with_exec(exec);

        let probe = format!(
            "ys_env_probe_{}_{}",
            std::process::id(),
            dir.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.rsplit('_').next())
                .unwrap_or("0")
        );
        let command = format!(
            "echo \"PATH=$PATH|HOME=$HOME|TMPDIR=$TMPDIR\"; touch \"$TMPDIR/{probe}\" && echo tmp_ok"
        );
        let result = tokio::time::timeout(
            TOOL_CALL_GUARD,
            tool.call(json!({ "command": command }), make_ctx()),
        )
        .await
        .expect("沙箱内 env 探测不得挂起")
        .expect("沙箱内 env 探测必须正常返回");

        assert!(
            result.content.contains("tmp_ok"),
            "{probe} 必须能写进 $TMPDIR；实际：{}",
            result.content
        );
        let line = result
            .content
            .lines()
            .find(|l| l.starts_with("PATH="))
            .expect("脚本必须回显 PATH|HOME|TMPDIR");
        let fields: Vec<&str> = line.split('|').collect();
        assert_eq!(fields.len(), 3, "期望三段，实际：{line}");
        let path = fields[0].trim_start_matches("PATH=");
        let home = fields[1].trim_start_matches("HOME=");
        let tmpdir = fields[2].trim_start_matches("TMPDIR=");
        assert!(!path.is_empty(), "PATH 值必须非空；实际：{line}");
        assert!(!home.is_empty(), "HOME 值必须非空；实际：{line}");
        assert!(!tmpdir.is_empty(), "TMPDIR 值必须非空；实际：{line}");

        let _ = std::fs::remove_file(PathBuf::from(tmpdir).join(&probe));
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
