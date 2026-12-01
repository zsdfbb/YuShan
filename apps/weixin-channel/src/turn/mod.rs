//! 回合执行：spawn agent 子进程、逐行归约 stdout、收尾复判。

pub mod argv;
pub mod reduce;

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::config::MAX_TURN_BUFFER_BYTES;
use crate::turn::argv::TurnRequest;
use crate::turn::reduce::Reducer;

#[allow(unused_imports)]
pub use reduce::{TurnOutcome, TurnStop, Usage};

/// stderr 只留尾部这么多字节。
const STDERR_TAIL_BYTES: usize = 4 * 1024;

/// 已 spawn 的子进程（kill_on_drop，未 `wait` 即 drop 会被杀掉）。
pub struct SpawnedTurn {
    pub child: tokio::process::Child,
}

pub struct TurnResult {
    pub outcome: TurnOutcome,
    pub session_id: Option<String>,
    pub bad_lines: u32,
}

/// spawn 子进程，逐行读 stdout 喂 Reducer，同时读 stderr 留尾部 4KB。
pub async fn run_turn(
    req: &TurnRequest,
    binary: &Path,
    envs: &[(String, String)],
) -> Result<TurnResult, std::io::Error> {
    run_turn_with_timeout(req, binary, envs, None).await
}

/// 同 [`run_turn`]，可注入超时；到点杀子进程并按「无终局事件」判定。
pub async fn run_turn_with_timeout(
    req: &TurnRequest,
    binary: &Path,
    envs: &[(String, String)],
    limit: Option<Duration>,
) -> Result<TurnResult, std::io::Error> {
    let argv =
        argv::build(req).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut cmd = Command::new(binary);
    cmd.args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    if let Some(dir) = &req.cwd {
        cmd.current_dir(dir);
    }
    if let Some(model) = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .filter(|_| !envs.iter().any(|(key, _)| key == "YUSHAN_MODEL"))
    {
        cmd.env("YUSHAN_MODEL", model);
    }
    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("子进程 stdout 不可读"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("子进程 stderr 不可读"))?;

    let stderr_task = tokio::spawn(read_stderr_tail(stderr));
    let mut reducer = Reducer::new();
    let collect = async {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line).await?;
            if read == 0 {
                break;
            }
            if line.len() > MAX_TURN_BUFFER_BYTES {
                line.truncate(MAX_TURN_BUFFER_BYTES);
            }
            reducer.push_line(&String::from_utf8_lossy(&line));
        }
        // 必须 reap：kill_on_drop 只保证清理，退出状态仍得自己收。
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(status)
    };

    let status = match limit {
        None => collect.await?,
        Some(duration) => match tokio::time::timeout(duration, collect).await {
            Ok(status) => status?,
            Err(_) => {
                child.kill().await.ok();
                child.wait().await?;
                let stderr_tail = stderr_task.await.unwrap_or_default();
                let session_id = reducer.session_id().map(str::to_string);
                let bad_lines = reducer.bad_lines();
                return Ok(TurnResult {
                    outcome: reducer.finish(None, &stderr_tail),
                    session_id,
                    bad_lines,
                });
            }
        },
    };
    let stderr_tail = stderr_task.await.unwrap_or_default();
    let session_id = reducer.session_id().map(str::to_string);
    let bad_lines = reducer.bad_lines();
    Ok(TurnResult {
        outcome: reducer.finish(status.code(), &stderr_tail),
        session_id,
        bad_lines,
    })
}

async fn read_stderr_tail(mut stderr: tokio::process::ChildStderr) -> String {
    let mut tail: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > STDERR_TAIL_BYTES {
                    tail.drain(..tail.len() - STDERR_TAIL_BYTES);
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&tail).into_owned();
    text.trim_start_matches('\u{FFFD}').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::argv::TurnRequest;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wx-turn-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-agent.sh");
        std::fs::write(&path, body).expect("写脚本");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("可执行位");
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_turn_reads_lines_and_reaps_child() {
        let dir = tmp_dir("ok");
        let script = write_script(
            &dir,
            "#!/bin/sh\n\
             printf '%s\\n' '{\"id\":\"1796033672_107300000\",\"type\":\"session\"}'\n\
             printf '%s\\n' '{\"source\":\"agent\",\"turn\":1,\"event\":{\"RoundUsage\":{\"purpose\":\"turn\",\"round\":1,\"usage\":{\"input_tokens\":100,\"output_tokens\":2}}}}'\n\
             printf '%s\\n' '{\"source\":\"agent\",\"turn\":1,\"event\":{\"ModelTextDelta\":{\"text\":\"OK\"}}}'\n\
             printf '%s\\n' '{\"source\":\"agent\",\"turn\":1,\"event\":{\"RunFinished\":{\"stop_reason\":\"Completed\",\"usage\":{\"input_tokens\":7,\"output_tokens\":3},\"rounds\":1}}}'\n\
             printf '%s\\n' 'garbage'\n",
        );
        let req = TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: None,
            cwd: None,
        };
        let result = run_turn(&req, &script, &[]).await.expect("回合跑通");
        assert_eq!(result.session_id.as_deref(), Some("1796033672_107300000"));
        assert_eq!(result.bad_lines, 1);
        assert_eq!(result.outcome.text, "OK");
        assert_eq!(
            result.outcome.usage,
            Usage {
                input_tokens: 7,
                output_tokens: 3
            }
        );
        assert_eq!(result.outcome.stop, TurnStop::Completed);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_turn_reports_startup_failure_on_empty_stdout() {
        let dir = tmp_dir("startup");
        let script = write_script(
            &dir,
            "#!/bin/sh\necho '配置错误：缺少 YUSHAN_API_KEY' >&2\nexit 1\n",
        );
        let req = TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: None,
            cwd: None,
        };
        let result = run_turn(&req, &script, &[]).await.expect("回合跑通");
        assert_eq!(
            result.outcome.stop,
            TurnStop::StartupFailed("配置错误：缺少 YUSHAN_API_KEY".to_string())
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 变异：去掉 `current_dir` ⇒ 子进程看到的 cwd 不是 req.cwd。
    #[cfg(unix)]
    #[tokio::test]
    async fn run_turn_spawns_child_in_requested_cwd() {
        let dir = tmp_dir("cwd");
        let elsewhere = tmp_dir("cwd-target");
        let script = write_script(&dir, "#!/bin/sh\npwd -P >&2\nexit 1\n");
        let req = TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: None,
            cwd: Some(elsewhere.clone()),
        };
        let result = run_turn(&req, &script, &[]).await.expect("回合跑通");
        let expected = std::fs::canonicalize(&elsewhere).expect("canonicalize");
        assert_eq!(
            result.outcome.stop,
            TurnStop::StartupFailed(expected.display().to_string()),
            "子进程必须在 req.cwd 下启动"
        );

        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&elsewhere).ok();
    }
}
