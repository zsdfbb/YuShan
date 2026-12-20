//! argv 拼装：把一次回合请求翻成 agent 子进程的参数。

use std::path::{Path, PathBuf};

/// 一次回合请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRequest {
    pub prompt: String,
    /// None = 新会话
    pub session_id: Option<String>,
    pub model: Option<String>,
    /// None = 子进程继承本进程 cwd。
    pub cwd: Option<PathBuf>,
    /// 透传给 `ys-agent --config <path>`（`None` = 用 agent 默认 `~/.yushan/config.toml`）。
    pub config: Option<PathBuf>,
    /// 信道名（`--channel`，微信桥固定 `weixin`）。
    pub channel: Option<String>,
}

/// 拼 argv。四条前置校验不过就 Err。
pub fn build(req: &TurnRequest) -> Result<Vec<String>, ArgvError> {
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err(ArgvError::EmptyPrompt);
    }
    if req.model.as_deref().is_some_and(|m| m.trim().is_empty()) {
        return Err(ArgvError::NoModel);
    }
    // 默认关命令沙箱（`--no-sandbox` 压过 `config.toml` 的 sandbox 键）；桥侧不加开关。
    let mut argv = vec!["--json".to_string(), "--no-sandbox".to_string()];
    if let Some(config) = req.config.as_ref() {
        argv.push("--config".to_string());
        argv.push(config.display().to_string());
    }
    if let Some(channel) = req.channel.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        argv.push("--channel".to_string());
        argv.push(channel.to_string());
    }
    if let Some(model) = req.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        argv.push("--model".to_string());
        argv.push(model.to_string());
    }
    if let Some(session_id) = req.session_id.as_deref() {
        if !valid_session_id(session_id) {
            return Err(ArgvError::BadSessionId(session_id.to_string()));
        }
        argv.push("--resume".to_string());
        argv.push(session_id.to_string());
    }
    // `--` 必需：无它时正文会被当成 flag 解析（实测 `--json --stats` 直接退 1）。
    argv.push("--".to_string());
    argv.push(prompt.to_string());
    Ok(argv)
}

/// resume 判定：sid 非空 且 <sessions_dir>/<sid>.jsonl 是文件
pub fn should_resume(session_id: Option<&str>, sessions_dir: &Path) -> bool {
    let Some(session_id) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if !valid_session_id(session_id) {
        return false;
    }
    sessions_dir.join(format!("{session_id}.jsonl")).is_file()
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ArgvError {
    #[error("任务参数为空")]
    EmptyPrompt,
    #[error("会话 id 形状非法：{0}")]
    BadSessionId(String),
    #[error("模型未选择")]
    NoModel,
}

fn valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() < 64
        && session_id.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wx-argv-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn argv_places_double_dash_before_prompt() {
        let req = TurnRequest {
            prompt: "  解释这个仓库  ".to_string(),
            session_id: Some("1796033672_107300000".to_string()),
            model: None,
            cwd: None,
            config: None,
            channel: None,
        };
        let argv = build(&req).expect("合法请求");
        assert_eq!(
            argv,
            vec![
                "--json".to_string(),
                "--no-sandbox".to_string(),
                "--resume".to_string(),
                "1796033672_107300000".to_string(),
                "--".to_string(),
                "解释这个仓库".to_string()
            ]
        );
        let dash = argv.iter().position(|a| a == "--").expect("必须有 --");
        assert_eq!(dash, argv.len() - 2, "`--` 紧贴正文之前");

        let fresh = build(&TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: None,
            cwd: None,
            config: None,
            channel: None,
        })
        .expect("新会话");
        assert_eq!(
            fresh,
            vec![
                "--json".to_string(),
                "--no-sandbox".to_string(),
                "--".to_string(),
                "hi".to_string()
            ]
        );
    }

    /// 微信通道默认关沙箱：无 resume 的请求也必须带 `--no-sandbox`，且它落在 `--` 之前。
    #[test]
    fn argv_always_disables_sandbox_before_double_dash() {
        let argv = build(&TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: None,
            cwd: None,
            config: None,
            channel: None,
        })
        .expect("新会话");
        assert_eq!(argv[1], "--no-sandbox");
        let dash = argv.iter().position(|a| a == "--").expect("必须有 --");
        assert!(argv.iter().position(|a| a == "--no-sandbox").unwrap() < dash);
    }

    /// 变异：`should_resume` 只看 sid 非空 ⇒ jsonl 不存在时断言变红。
    #[test]
    fn should_resume_requires_existing_jsonl() {
        let dir = tmp_dir("resume");
        assert!(!should_resume(Some("1796033672_107300000"), &dir));
        assert!(!should_resume(None, &dir));
        assert!(!should_resume(Some("  "), &dir));

        std::fs::write(dir.join("1796033672_107300000.jsonl"), b"{}\n").expect("落盘");
        assert!(should_resume(Some("1796033672_107300000"), &dir));
        assert!(!should_resume(Some("../escape"), &dir));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// U6：`--config` / `--channel` / `--model` 透传进 argv，且 `--` 仍紧贴正文。
    #[test]
    fn argv_passes_config_channel_model_before_double_dash() {
        let argv = build(&TurnRequest {
            prompt: "hi".to_string(),
            session_id: None,
            model: Some("m1".to_string()),
            cwd: None,
            config: Some(PathBuf::from("/tmp/x/config.toml")),
            channel: Some("weixin".to_string()),
        })
        .expect("合法请求");
        assert_eq!(
            argv,
            vec![
                "--json",
                "--no-sandbox",
                "--config",
                "/tmp/x/config.toml",
                "--channel",
                "weixin",
                "--model",
                "m1",
                "--",
                "hi"
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn build_rejects_bad_requests() {
        let bad = |prompt: &str, session_id: Option<&str>, model: Option<&str>| {
            build(&TurnRequest {
                prompt: prompt.to_string(),
                session_id: session_id.map(str::to_string),
                model: model.map(str::to_string),
                cwd: None,
                config: None,
                channel: None,
            })
        };
        assert_eq!(bad("   ", None, None), Err(ArgvError::EmptyPrompt));
        assert_eq!(
            bad("hi", Some("bad id"), None),
            Err(ArgvError::BadSessionId("bad id".to_string()))
        );
        assert_eq!(
            bad("hi", Some(&"1".repeat(64)), None),
            Err(ArgvError::BadSessionId("1".repeat(64)))
        );
        assert_eq!(bad("hi", None, Some(" ")), Err(ArgvError::NoModel));
    }
}
