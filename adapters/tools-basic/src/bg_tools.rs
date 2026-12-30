//! 后台命令的启动工具 —— 结果由 harness 主动投递（`Boundary::Deferred`），模型不轮询；启动失败同步报错。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use ys_core::ToolResult;
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec, WorktreeResolver};

use crate::background::{BackgroundTasks, BgError, SessionSlot};
use crate::launch::Exec;

/// `bash_bg` 的工具级墙钟上限 —— 启动本身只是几个同步 syscall（~1ms）。
const BG_TIMEOUT: Duration = Duration::from_secs(30);

/// `bash_bg` —— 启动一条后台命令并**立刻**返回句柄。
pub struct BashBgTool {
    backgrounds: Arc<BackgroundTasks>,
    /// 工作目录 —— **工具自带**，与 `bash` 同一条契约。
    workspace: PathBuf,
    /// 当前会话 id 的共享槽（`/new`、`/resume` 后由 app 层切换）。
    session: SessionSlot,
    /// 执行器（`unsandboxed` 默认 = 直通路径）；沙箱探测结果由装配处经 [`BashBgTool::with_exec`] 注入。
    exec: Exec,
    /// 受管 worktree 解析器（`None` ⇒ 带 `worktree` 入参的调用会报错）；与 `bash` 挂同一份。
    worktrees: Option<Arc<dyn WorktreeResolver>>,
}

impl BashBgTool {
    /// 装配工具 —— `backgrounds` 与 `bash` 共享同一份注册表。
    pub fn new(
        backgrounds: Arc<BackgroundTasks>,
        workspace: PathBuf,
        session: SessionSlot,
    ) -> Self {
        Self {
            backgrounds,
            workspace,
            session,
            exec: Exec::unsandboxed(),
            worktrees: None,
        }
    }

    /// 注入执行器 —— 沙箱可用时 `bash_bg` 启的进程走沙箱，否则与直通路径等价。
    pub fn with_exec(mut self, exec: Exec) -> Self {
        self.exec = exec;
        self
    }

    /// 注入受管 worktree 解析器 —— 与 `bash` 挂同一个实例（`worktree` 入参语义完全一致）。
    pub fn with_worktrees(mut self, resolver: Arc<dyn WorktreeResolver>) -> Self {
        self.worktrees = Some(resolver);
        self
    }
}

#[async_trait::async_trait]
impl Tool for BashBgTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "bash_bg",
            "在后台启动一条 shell 命令，立刻拿到句柄。\
             你继续做别的事时它照常跑。\
             它跑完后结果会自动送到你面前。\
             不要 poll 它。\
             适合耗时超过几秒的命令（测试、构建）。\
             快命令用 bash。",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "要执行的 shell 命令" },
                    "timeout": { "type": "number", "description": "最长存活秒数（默认 900，最大 3600）" },
                    "worktree": { "type": "string", "description": "受管 worktree 名。本次调用在那一棵树里跑（只换 cwd）。不改会话工作区，也不改写根。" }
                },
                "required": ["command"]
            }),
        )
    }

    /// 启动会 spawn 进程 ⇒ 有副作用 ⇒ **永不准开并行**。
    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn timeout(&self) -> Option<Duration> {
        Some(BG_TIMEOUT)
    }

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let command = input["command"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("缺少 'command'".into()))?;
        if command.trim().is_empty() {
            return Err(ToolError::InvalidInput("'command' 不能为空".into()));
        }
        let timeout = input["timeout"].as_u64().map(Duration::from_secs);
        let session = self.session.get();

        // `worktree` 入参：只换本次调用的 cwd（与 `bash` 同一语义）；不认识的参数硬报错。
        let cwd = match crate::bash::worktree_input(&input)? {
            Some(name) => {
                let Some(resolver) = self.worktrees.as_ref().map(std::sync::Arc::clone) else {
                    return Ok(ToolResult::text(
                        format!("本会话未装配受管 worktree 解析器，无法进入 worktree {name}"),
                        true,
                    ));
                };
                // 解析会派生 git 并等名额（阻塞）⇒ 挪到阻塞线程池，不在 async 上下文卡住 runtime。
                let owned = name.clone();
                let resolved = tokio::task::spawn_blocking(move || resolver.resolve(&owned))
                    .await
                    .unwrap_or_else(|e| Err(format!("解析 worktree 失败：{e}")));
                match resolved {
                    Ok(path) => path,
                    Err(msg) if msg.starts_with("非法的 worktree 名") => {
                        return Err(ToolError::InvalidInput(msg));
                    }
                    Err(msg) => return Ok(ToolResult::text(msg, true)),
                }
            }
            None => self.workspace.clone(),
        };

        // 启动失败同步报错；名额异步等（可被 Abort 打断），剩下的同步部分进阻塞线程池。
        let permit = match self.exec.acquire_permit_async(ctx.boundary).await {
            Ok(permit) => permit,
            Err(error) => {
                return Err(ToolError::Execution(format!(
                    "[bash_bg] 启动命令失败：{error}"
                )));
            }
        };
        let backgrounds = std::sync::Arc::clone(&self.backgrounds);
        let session_for_start = session.clone();
        let command_owned = command.to_string();
        let cwd_for_start = cwd.clone();
        let exec = self.exec.clone();
        let handle = tokio::task::spawn_blocking(move || {
            backgrounds.start_with_exec_permit(
                &session_for_start,
                &command_owned,
                &cwd_for_start,
                timeout,
                &exec,
                permit,
            )
        })
        .await
        .map_err(|error| ToolError::Execution(format!("[bash_bg] 启动命令失败：{error}")))?
        .map_err(|error| match error {
                // 文案只指向模型真能做的动作：模型面没有 kill 入口。
                BgError::TooManyRunning { limit } => ToolError::Execution(format!(
                    "[bash_bg] 在跑的后台命令已达上限（{limit}）—— \
                     等一条跑完再启另一条"
                )),
                // 表满 ⇒ 全部条目都在跑 ⇒ 同样只能等（腾出的条目由下次 start 淘汰）。
                BgError::TableFull { limit } => ToolError::Execution(format!(
                    "[bash_bg] 后台命令表已满（{limit}）—— \
                     等一条跑完再启另一条"
                )),
                BgError::Spawn { source, .. } => {
                    ToolError::Execution(format!("[bash_bg] 启动命令失败：{source}"))
                }
                other => {
                    ToolError::Execution(format!("[bash_bg] 启动命令失败：{other}"))
                }
            })?;

        let snapshot = self.backgrounds.snapshot(handle, &session).ok_or_else(|| {
            ToolError::Execution(format!(
                "[bash_bg] 句柄 {} 刚启动就消失了",
                handle.label()
            ))
        })?;

        // 文案断言**不要轮询**：结果是 harness 主动送达的，模型该继续自己那部分工作。
        let label = snapshot.handle.label();
        Ok(ToolResult::text(
            format!(
                "已在后台启动。\n\
                 handle: {label}\n\
                 pid: {}\n\
                 cwd: {}\n\
                 output: {}\n\
                 它跑完后结果会自动送到你面前 —— 不要 poll 它。\n\
                 现在继续做你自己那部分。若本回合先结束，结果会在下一个回合开头送达。",
                snapshot.pid,
                snapshot.cwd.display(),
                snapshot.output_path.display(),
            ),
            false,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    #[cfg(unix)]
    use std::time::Instant;

    use serde_json::json;

    #[cfg(unix)]
    use crate::background::{BgHandle, BgSnapshot, BgState};
    use crate::background::BgLimits;
    use crate::test_support::{ctx, test_dir};

    /// 造一套最小装配：注册表 + `bash_bg`，返回 `(注册表, bash_bg, 落盘根目录)`。
    fn tools(tag: &str) -> (Arc<BackgroundTasks>, BashBgTool, PathBuf) {
        let root = test_dir(tag);
        let tasks = Arc::new(BackgroundTasks::new(root.clone(), BgLimits::default()));
        let workspace = std::env::temp_dir();
        let session = SessionSlot::new("session-a");
        let bg = BashBgTool::new(tasks.clone(), workspace, session);
        (tasks, bg, root)
    }

    /// 收尾：杀掉该会话的全部后台进程组并收尸，删掉落盘目录 —— 不留孤儿进程。
    async fn cleanup(tasks: &BackgroundTasks, root: &Path) {
        tasks.kill_all("session-a");
        tasks.sweep().await;
        let _ = fs::remove_dir_all(root);
    }

    /// 等命令离开 `Running`（到点即返回当前状态，不挂死）。
    #[cfg(unix)]
    async fn wait_until_done(
        tasks: &BackgroundTasks,
        handle: BgHandle,
        limit: Duration,
    ) -> BgSnapshot {
        let deadline = Instant::now() + limit;
        loop {
            let snapshot = tasks.snapshot(handle, "session-a").expect("句柄应存在");
            if snapshot.state != BgState::Running || Instant::now() >= deadline {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// 产出一条**慢速**写 stdout 的命令 —— 输出闸门是轮询式的，写得快就来不及被杀。
    #[cfg(unix)]
    fn slow_writer(chunk_bytes: u32, chunks: u32) -> String {
        format!(
            "i=0; while [ \"$i\" -lt {chunks} ]; do \
            dd if=/dev/zero bs={chunk_bytes} count=1 2>/dev/null | tr '\\000' 'x'; \
            sleep 1; i=$((i+1)); done"
        )
    }

    // ---------- spec 逐字 ----------

    /// `spec` **逐字**钉住 —— spec 是模型可见契约，改字即改契约。
    #[test]
    fn the_spec_matches_the_model_visible_contract() {
        let (_tasks, bg, _root) = tools("bg_spec");

        let spec = bg.spec();
        assert_eq!(spec.name, "bash_bg");
        assert_eq!(
            spec.description,
            "在后台启动一条 shell 命令，立刻拿到句柄。\
             你继续做别的事时它照常跑。\
             它跑完后结果会自动送到你面前。\
             不要 poll 它。\
             适合耗时超过几秒的命令（测试、构建）。\
             快命令用 bash。"
        );
        assert!(
            !spec.description.contains("bash_poll"),
            "模型面已没有轮询工具 ⇒ spec 不得指向它：{}",
            spec.description
        );
        assert_eq!(
            spec.parameters,
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "要执行的 shell 命令" },
                    "timeout": { "type": "number", "description": "最长存活秒数（默认 900，最大 3600）" },
                    "worktree": { "type": "string", "description": "受管 worktree 名。本次调用在那一棵树里跑（只换 cwd）。不改会话工作区，也不改写根。" }
                },
                "required": ["command"]
            })
        );
    }

    // ---------- 启动文案 ----------

    /// 启动结果必须明确要求不要轮询，并给出句柄 / pid / cwd / 输出路径。
    #[tokio::test]
    async fn the_start_result_tells_the_model_not_to_poll() {
        let (tasks, bg, root) = tools("bg_start_text");
        let result = bg
            .call(json!({ "command": "sleep 30" }), ctx())
            .await
            .unwrap();

        let content = &result.content;
        assert!(!result.is_error, "启动不是错误结果：{content}");
        assert!(
            content.starts_with("已在后台启动。\n"),
            "首行固定：{content}"
        );
        assert!(content.contains("handle: bg1"), "必须给出句柄：{content}");
        assert!(content.contains("pid: "), "必须给出 pid：{content}");
        assert!(
            content.contains(&format!("cwd: {}", std::env::temp_dir().display())),
            "必须给出 cwd：{content}"
        );
        let path = root.join("session-a").join("bg1.log");
        assert!(
            content.contains(&format!("output: {}", path.display())),
            "必须给出输出文件路径：{content}"
        );
        assert!(
            content.contains("它跑完后结果会自动送到你面前"),
            "必须说明结果会自动送到：{content}"
        );
        assert!(
            content.contains("不要 poll 它"),
            "必须明确禁止轮询：{content}"
        );
        assert!(
            content.contains("现在继续做你自己那部分"),
            "必须让模型继续自己那部分工作：{content}"
        );
        assert!(
            content.contains("结果会在下一个回合开头送达"),
            "跨回合送达必须说清：{content}"
        );
        assert!(
            !content.contains("bash_poll"),
            "模型面已没有轮询工具 ⇒ 文案不得指向它：{content}"
        );

        cleanup(&tasks, &root).await;
    }

    /// `timeout()` 与并发标志 —— **不准开并行**。
    #[test]
    fn timeouts_and_concurrency_flags_match_the_contract() {
        let (_tasks, bg, _root) = tools("bg_flags");

        assert_eq!(bg.timeout(), Some(Duration::from_secs(30)));
        assert!(
            !bg.is_concurrency_safe(),
            "启动会 spawn 进程 ⇒ 有副作用 ⇒ 永不准开并行"
        );
    }

    // ---------- 错误路径 ----------

    /// 启动失败 ⇒ **同步报错**，且注册表**无新条目**。
    #[tokio::test]
    async fn a_failed_start_reports_an_error_and_leaves_no_entry() {
        let root = test_dir("bg_start_fail");
        let tasks = Arc::new(BackgroundTasks::new(root.clone(), BgLimits::default()));
        let session = SessionSlot::new("session-a");
        // 工作目录不存在 ⇒ spawn 失败
        let bg = BashBgTool::new(tasks.clone(), root.join("no-such-dir"), session);

        let result = bg.call(json!({ "command": "true" }), ctx()).await;
        let error = result.expect_err("工作目录不存在 ⇒ 启动必须同步报错");
        assert!(
            error.to_string().contains("启动命令失败"),
            "got {error}"
        );
        assert_eq!(tasks.entry_count(), 0, "启动失败不得留下条目");

        let _ = fs::remove_dir_all(&root);
    }

    /// 超 `max_running` 的报错只指向模型真能做的动作（模型面没有 kill 入口）。
    #[tokio::test]
    async fn the_too_many_running_message_points_only_at_actions_the_model_can_take() {
        let root = test_dir("bg_max_running");
        let limits = BgLimits {
            max_running: 1,
            ..BgLimits::default()
        };
        let tasks = Arc::new(BackgroundTasks::new(root.clone(), limits));
        let session = SessionSlot::new("session-a");
        let bg = BashBgTool::new(tasks.clone(), std::env::temp_dir(), session);

        bg.call(json!({ "command": "sleep 30" }), ctx())
            .await
            .unwrap();
        let error = bg
            .call(json!({ "command": "true" }), ctx())
            .await
            .expect_err("超过 max_running 必须同步报错");
        let message = error.to_string();
        assert!(
            message.contains("在跑的后台命令已达上限（1）"),
            "got {message}"
        );
        assert!(
            message.contains("等一条跑完再启另一条"),
            "文案必须指向模型真能做的动作（等一条跑完）：got {message}"
        );
        assert!(
            !message.contains("kill"),
            "模型面没有 kill 入口 ⇒ 文案不得指向 kill：got {message}"
        );

        cleanup(&tasks, &root).await;
    }

    /// 两条限额分开：`max_running` 数在跑的，`max_entries` 数条目表。
    // 夹具命令是 POSIX shell（`true` / `dd` / `tr` 循环），Windows 的 cmd 无对应物。
    #[cfg(unix)]
    #[tokio::test]
    async fn a_finished_entry_occupies_a_table_slot_but_not_a_running_slot() {
        let root = test_dir("bg_limits");
        let limits = BgLimits {
            max_running: 1,
            max_entries: 8,
            ..BgLimits::default()
        };
        let tasks = Arc::new(BackgroundTasks::new(root.clone(), limits));
        let session = SessionSlot::new("session-a");
        let bg = BashBgTool::new(tasks.clone(), std::env::temp_dir(), session);

        // 第一条跑完 ⇒ 终态 ⇒ 不占 `max_running` 名额（但仍占条目表）。
        bg.call(json!({ "command": "true" }), ctx()).await.unwrap();
        let finished = wait_until_done(&tasks, BgHandle(1), Duration::from_secs(5)).await;
        assert_eq!(
            finished.state,
            BgState::Exited(Some(0)),
            "第一条必须已正常结束"
        );
        assert_eq!(tasks.entry_count(), 1, "终态条目仍占条目表");
        assert!(
            tasks.running_handles("session-a").is_empty(),
            "终态条目不在跑 ⇒ 不占 max_running 名额"
        );

        // 唯一的名额空着 ⇒ 还能再起一条（在跑的）。
        bg.call(json!({ "command": "sleep 30" }), ctx())
            .await
            .unwrap();
        assert_eq!(
            tasks.running_handles("session-a"),
            vec![BgHandle(2)],
            "在跑的条目占着唯一的名额"
        );

        // 名额用满 ⇒ 报错（已结束的那条**不**算在内）。
        let error = bg
            .call(json!({ "command": "true" }), ctx())
            .await
            .expect_err("在跑的条数到上限必须同步报错");
        assert!(
            error
                .to_string()
                .contains("在跑的后台命令已达上限（1）"),
            "got {error}"
        );

        cleanup(&tasks, &root).await;
    }

    // ---------- 输出闸门 ----------

    /// 输出上限闸门（**精确闸门**）：写爆输出的命令被**杀掉**，输出不会无限膨胀。
    // 夹具命令是 POSIX shell（`true` / `dd` / `tr` 循环），Windows 的 cmd 无对应物。
    #[cfg(unix)]
    #[tokio::test]
    async fn the_output_cap_stops_a_runaway_command() {
        let root = test_dir("bg_cap");
        let limits = BgLimits {
            max_output_bytes: 4096,
            ..BgLimits::default()
        };
        let tasks = Arc::new(BackgroundTasks::new(root.clone(), limits));
        let session = SessionSlot::new("session-a");
        let bg = BashBgTool::new(tasks.clone(), std::env::temp_dir(), session);

        bg.call(json!({ "command": slow_writer(64 * 1024, 64) }), ctx())
            .await
            .unwrap();
        let snapshot = wait_until_done(&tasks, BgHandle(1), Duration::from_secs(15)).await;

        assert_eq!(
            snapshot.state,
            BgState::Killed,
            "输出超限必须被 harness 杀掉（而不是静默截断）"
        );
        assert!(
            snapshot.output_bytes >= 4096 && snapshot.output_bytes <= 4096 + 256 * 1024,
            "输出闸门必须兜住，实际写了 {} 字节",
            snapshot.output_bytes
        );

        tasks.kill_all("session-a");
        tasks.sweep().await;
        let _ = fs::remove_dir_all(&root);
    }

    /// 内核限额是进程级的，必须高于输出上限：设成输出上限会让正常写大文件的命令吃 `SIGXFSZ`。
    // 夹具命令是 POSIX shell（`true` / `dd` / `tr` 循环），Windows 的 cmd 无对应物。
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_writing_a_large_file_is_not_killed_by_the_kernel_limit() {
        let root = test_dir("bg_big_file");
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let tasks = Arc::new(BackgroundTasks::new(root.join("bg"), BgLimits::default()));
        let session = SessionSlot::new("session-a");
        let bg = BashBgTool::new(tasks.clone(), workspace.clone(), session);

        bg.call(
            json!({ "command": "dd if=/dev/zero of=big.bin bs=1048576 count=100 2>/dev/null" }),
            ctx(),
        )
        .await
        .unwrap();
        let snapshot = wait_until_done(&tasks, BgHandle(1), Duration::from_secs(60)).await;

        assert_eq!(
            snapshot.state,
            BgState::Exited(Some(0)),
            "写大文件的命令必须正常跑完（内核限额不得打断它）"
        );
        let big = workspace.join("big.bin");
        let size = fs::metadata(&big).map(|meta| meta.len()).unwrap_or(0);
        assert_eq!(
            size,
            100 * 1024 * 1024,
            "文件必须完整写完（内核限额不得打断正常写盘）"
        );

        tasks.kill_all("session-a");
        tasks.sweep().await;
        let _ = fs::remove_dir_all(&root);
    }

    // ---------- 沙箱 ----------

    /// 沙箱档位下 `bash_bg` 启的命令能跑、能被收尸推进到终态，且输出真的落到 `bg1.log`。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn a_sandboxed_bg_command_runs_and_writes_its_output_file() {
        use crate::launch::SandboxPolicy;

        let root = test_dir("bg_sandbox_run");
        let workspace = root.join("ws");
        fs::create_dir_all(&workspace).unwrap();
        let tasks = Arc::new(BackgroundTasks::new(root.join("bg"), BgLimits::default()));
        // 嵌套沙箱（外层已套沙箱）时 apply 被拒 ⇒ 跳过。
        let exec = Exec::sandboxed(&workspace, SandboxPolicy::WorkspaceRw)
            .ok()
            .filter(|_| crate::launch::sandbox_applicable());
        let Some(exec) = exec else {
            let _ = fs::remove_dir_all(&root);
            return;
        };
        let bg = BashBgTool::new(
            tasks.clone(),
            workspace.clone(),
            SessionSlot::new("session-a"),
        )
        .with_exec(exec);

        let result = bg
            .call(json!({ "command": "echo hello-from-sandbox" }), ctx())
            .await
            .expect("沙箱档下启动必须成功");
        assert!(
            result.content.contains("handle: bg1"),
            "必须给出句柄：{}",
            result.content
        );

        let snapshot = wait_until_done(&tasks, BgHandle(1), Duration::from_secs(20)).await;
        assert_eq!(
            snapshot.state,
            BgState::Exited(Some(0)),
            "沙箱内命令必须正常跑完：{snapshot:?}"
        );
        let text = fs::read_to_string(&snapshot.output_path).unwrap_or_default();
        assert_eq!(text.trim(), "hello-from-sandbox", "输出必须落到 bg1.log");

        cleanup(&tasks, &root).await;
    }

    /// `ro` 档：写 workspace 与临时目录之外的位置必须被沙箱拒绝（命令以非零退出）。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn a_sandboxed_bg_command_cannot_write_outside_the_workspace_in_ro() {
        use crate::launch::SandboxPolicy;

        let root = test_dir("bg_sandbox_ro");
        let workspace = root.join("ws");
        fs::create_dir_all(&workspace).unwrap();
        let tasks = Arc::new(BackgroundTasks::new(root.join("bg"), BgLimits::default()));
        let Ok(exec) = Exec::sandboxed(&workspace, SandboxPolicy::WorkspaceRo) else {
            let _ = fs::remove_dir_all(&root);
            return;
        };
        let bg = BashBgTool::new(
            tasks.clone(),
            workspace.clone(),
            SessionSlot::new("session-a"),
        )
        .with_exec(exec);
        // 目标必须在 workspace 与 TMPDIR **之外**（两平台都把 TMPDIR 列为可写）。
        let target = crate::test_support::outside_tmpdir("bg_sandbox_probe");
        let _ = fs::remove_file(&target);

        bg.call(
            json!({ "command": format!("echo x > {}", target.display()) }),
            ctx(),
        )
        .await
        .expect("启动本身应成功（拒绝发生在命令内部）");
        let snapshot = wait_until_done(&tasks, BgHandle(1), Duration::from_secs(20)).await;
        assert_ne!(
            snapshot.state,
            BgState::Exited(Some(0)),
            "ro 档下写 workspace 外必须失败：{snapshot:?}"
        );
        assert!(!target.exists(), "被拒的写不得真的落下文件");

        let _ = fs::remove_file(&target);
        cleanup(&tasks, &root).await;
    }

    // ---------- 组装的**单一真源** ----------

    /// 单一真源的守卫：本模块（非测试部分）不得出现输出拼装的字样 —— 那些字样只允许在 `bg_output` 里。
    #[test]
    fn the_output_assembly_lives_only_in_the_shared_module() {
        let source = include_str!("bg_tools.rs");
        let body = source
            .split_once("#[cfg(test)]")
            .expect("本模块必须有测试段")
            .0;
        for marker in ["省略 {} 行", "未送达（头尾裁剪）", "完整输出："] {
            assert!(
                !body.contains(marker),
                "输出拼装只能有一处真源（`bg_output::assemble`）—— 本模块出现了 {marker:?}"
            );
        }
    }
}
