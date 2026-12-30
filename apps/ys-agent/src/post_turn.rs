//! 回合结束后的追问判据（纯函数）；触发依据是 `git HEAD` 前后不等而非模型自述。
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use ys_tools_basic::process_pool::{Permit, ProcessPool};
use ys_tools_basic::reactor::ExitReactor;

/// 取进程级唯一名额池；首次调用按 `limit` 定死，后续调用沿用同一把池。
pub(crate) fn process_pool(limit: usize) -> Arc<ProcessPool> {
    ys_tools_basic::process_pool::shared(limit)
}

/// 取进程级常驻收尸器（与唯一名额池同生命周期）。
pub(crate) fn process_reactor() -> Option<Arc<ExitReactor>> {
    ys_tools_basic::process_pool::shared_reactor()
}

/// 宿主旁路派生点统一取名额；取不到就不派生（不静默降级），并记一条日志。池的上限由装配期定死，此处只取同一把。
pub(crate) fn host_permit() -> Option<Permit> {
    let pool = process_pool(ys_tools_basic::process_pool::DEFAULT_MAX_PROCESSES);
    match pool.acquire_sync_cancellable(Duration::from_secs(300), None) {
        Ok(permit) => Some(permit),
        Err(e) => {
            crate::logging::log(&format!("宿主派生跳过：进程名额不可用：{e}"));
            None
        }
    }
}

/// `git rev-parse HEAD`；非 git 仓库 / 无 git / 失败 / 无工作区均返回 `None`（护栏③：静默跳过）。同步版：满额等名额会阻塞当前线程，只能在阻塞上下文调。
pub fn git_head(workspace: Option<&Path>) -> Option<String> {
    let _permit = host_permit();
    let dir = workspace?;
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        // 仓内 `.git/config` 可写（模型改得了 `core.fsmonitor` / hooks）⇒ 宿主 git 不得执行它们。
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
        .args(["rev-parse", "HEAD"])
        // 父进程导出的 `GIT_DIR` / `GIT_WORK_TREE` 会覆盖 `-C <dir>` 的定位 —— 显式移除，保证只认 `-C`。
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    crate::detach::detach_from_terminal(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if head.is_empty() { None } else { Some(head) }
}

/// 异步版：派生 git 与等名额挪到阻塞线程池，不在 async 上下文同步阻塞（满额时最多等 300 秒）。
pub async fn git_head_async(workspace: Option<PathBuf>) -> Option<String> {
    workspace.as_ref()?;
    tokio::task::spawn_blocking(move || git_head(workspace.as_deref()))
        .await
        .unwrap_or(None)
}

/// 开关开 + 回合正常收场（`Ok` + `Completed`）+ `HEAD` 前后都有值且不等，三者全成立才追问；任一侧 `None` 静默跳过。
pub fn should_follow_up(
    outcome: &Result<ys_loop::RunResult, ys_loop::LoopError>,
    head_before: Option<&str>,
    head_after: Option<String>,
    enabled: bool,
) -> bool {
    if !enabled {
        return false;
    }
    let result = match outcome {
        Ok(result) => result,
        // 模型 / 工具失败：不追加回合。
        Err(_) => return false,
    };
    // `StopReason` 是 `#[non_exhaustive]`：通配臂兜住未来变体，未知收场一律按「非正常」不花钱。
    match result.stop_reason {
        ys_core::StopReason::Completed => {}
        _ => return false,
    }
    let (Some(before), Some(after)) = (head_before, head_after) else {
        return false;
    };
    before != after
}

/// 追问回合的占位输入：`Role::Harness`（出站映射成 user）；只说「历史变了」不说「产生了提交」—— `reset`/`checkout` 也改 `HEAD`。
pub fn harness_input_text() -> String {
    "[harness] 本回合的 git 历史发生了变化，请检查文档（AGENTS.md 等）\
     是否需同步更新；无需改动则直接说明。"
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use ys_core::{StopReason, Usage};
    use ys_loop::{LoopError, RunResult};

    use super::{git_head, git_head_async, harness_input_text, should_follow_up};

    /// 进程内原子序号：`SystemTime::as_nanos()` 在 macOS 只到微秒级，并行测试会撞名。
    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// 造一个确定不属于任何 git 仓库的临时目录。
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yushan-post-turn-test-{}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            tag
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 造一个指定 `stop_reason` 的成功回合结果；其余字段取无意义的占位值。
    fn run_result(stop_reason: StopReason) -> RunResult {
        RunResult {
            stop_reason,
            usage: Usage::default(),
            cache_reading: None,
            compaction_usage: Usage::default(),
            rounds: 1,
            final_message: None,
        }
    }

    fn ok(stop_reason: StopReason) -> Result<RunResult, LoopError> {
        Ok(run_result(stop_reason))
    }

    #[test]
    fn git_head_none_workspace_is_none() {
        assert_eq!(git_head(None), None);
    }

    #[test]
    fn git_head_non_git_dir_is_none() {
        let _guard = crate::test_env::env_lock();
        let dir = temp_dir("non-git");
        assert_eq!(git_head(Some(dir.as_path())), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 异步入口的两条腿：无工作区直接短路，非 git 目录返回 `None`（不 panic）。
    #[tokio::test]
    async fn git_head_async_matches_sync_behaviour() {
        assert_eq!(git_head_async(None).await, None);
        let dir = temp_dir("async-non-git");
        assert_eq!(git_head_async(Some(dir.clone())).await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_head_after_commit_is_some() {
        let _guard = crate::test_env::env_lock();
        let dir = temp_dir("git");
        // 未装 git ⇒ 本用例无事可验，直接跳过（不装 git 的机器上 `None` 已是契约）。
        let init = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["init", "-q"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output();
        let Ok(init) = init else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        if !init.status.success() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let commit = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args([
                "-c",
                "user.name=yushan-test",
                "-c",
                "user.email=yushan-test@example.invalid",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "init",
            ])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("git commit");
        assert!(commit.status.success(), "git commit 应成功");

        let head = git_head(Some(dir.as_path()));
        assert!(
            head.as_deref().is_some_and(|h| !h.is_empty()),
            "提交后应有 HEAD，实际 {:?}",
            head
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn harness_input_text_names_source_and_exit() {
        let text = harness_input_text();
        // 正文标明来源，且给出「无需改动」的出口。
        assert!(text.starts_with("[harness]"), "正文应标出来源：{text}");
        assert!(text.contains("AGENTS.md"), "正文应点名要检查的文档：{text}");
        assert!(
            text.contains("无需改动则直接说明"),
            "正文应给出不做时的出口：{text}"
        );
    }

    #[test]
    fn follow_up_disabled_is_false() {
        assert!(!should_follow_up(
            &ok(StopReason::Completed),
            Some("aaa"),
            Some("bbb".to_string()),
            false,
        ));
    }

    #[test]
    fn follow_up_err_outcome_is_false() {
        let outcome: Result<RunResult, LoopError> = Err(LoopError::ConfigError("boom".into()));
        assert!(!should_follow_up(
            &outcome,
            Some("aaa"),
            Some("bbb".to_string()),
            true,
        ));
    }

    #[test]
    fn follow_up_non_completed_stop_reasons_are_false() {
        // 非正常收场一律不追问：它们是故障、截断、轮数用尽、无产出或用户取消。
        for stop_reason in [
            StopReason::Cancelled,
            StopReason::Truncated,
            StopReason::MaxRounds,
            StopReason::NoOutput,
            StopReason::Failed,
        ] {
            assert!(
                !should_follow_up(
                    &ok(stop_reason.clone()),
                    Some("aaa"),
                    Some("bbb".to_string()),
                    true,
                ),
                "{stop_reason:?} 不该追问"
            );
        }
    }

    #[test]
    fn follow_up_completed_with_head_change_is_true() {
        assert!(should_follow_up(
            &ok(StopReason::Completed),
            Some("aaa"),
            Some("bbb".to_string()),
            true,
        ));
    }

    #[test]
    fn follow_up_completed_without_head_change_is_false() {
        assert!(!should_follow_up(
            &ok(StopReason::Completed),
            Some("aaa"),
            Some("aaa".to_string()),
            true,
        ));
    }

    #[test]
    fn follow_up_head_before_none_is_false() {
        assert!(!should_follow_up(
            &ok(StopReason::Completed),
            None,
            Some("bbb".to_string()),
            true,
        ));
    }

    #[test]
    fn follow_up_head_after_none_is_false() {
        assert!(!should_follow_up(
            &ok(StopReason::Completed),
            Some("aaa"),
            None,
            true,
        ));
    }

    /// 变异：取点改用「工作树绑定」而非回合真正的工作目录 ⇒ 判据恒 `false`，本用例变红。
    #[test]
    fn follow_up_true_across_real_commit() {
        let _guard = crate::test_env::env_lock();
        let dir = temp_dir("real-commit");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .output()
        };
        // 未装 git ⇒ 本用例无事可验（`None` 已是契约），直接返回。
        let Ok(init) = git(&["init", "-q"]) else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        if !init.status.success() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let before = git_head(Some(dir.as_path()));
        // 空仓库无 HEAD ⇒ 先落一个 commit 当基准。
        std::fs::write(dir.join("a.txt"), "a").expect("写文件");
        let _ = git(&["add", "."]);
        let _ = git(&["commit", "-qm", "base"]);
        let base = git_head(Some(dir.as_path()));
        assert!(base.is_some(), "有提交后 HEAD 必须有值（否则判据会恒为假）");
        assert_eq!(before, None, "空仓库无 HEAD");

        // 基准 HEAD + 新提交 ⇒ 判据为真。
        std::fs::write(dir.join("b.txt"), "b").expect("写文件");
        let _ = git(&["add", "."]);
        let _ = git(&["commit", "-qm", "next"]);
        let after = git_head(Some(dir.as_path()));
        assert!(should_follow_up(
            &ok(StopReason::Completed),
            base.as_deref(),
            after,
            true,
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
