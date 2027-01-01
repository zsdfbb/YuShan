//! 入口：子命令分派。

mod bridge;
mod cmd_send;
mod config;
mod ilink;
mod media;
mod outbound;
mod qr;
mod render;
mod shell;
mod state;
mod turn;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use bridge::BridgeConfig;
use ilink::IlinkClient;
use ilink::login::{LoginOutcome, login_flow};
use state::{State, StateFile};

const USAGE: &str = "\
用法: ys-weixin-channel <子命令>

子命令:
  login [--allow-list] [--allow-shell] [--config <path>] [--model <name>]
                       扫码配对一个 ClawBot，凭证写入状态目录（顺带把自己加入白名单），
                       成功后直接进入长轮询，参数含义同 run
  run [--allow-list] [--allow-shell] [--config <path>] [--model <name>]
                       不扫码，用已保存的凭证长轮询微信消息并驱动 ys-agent
                       --allow-list 开启白名单校验；--allow-shell 允许 /shell 执行命令
                       --config 透传给 ys-agent（同时派生本桥的状态目录）；
                       --model 透传给 ys-agent --model
  status [--config <path>]
                       打印当前登录与白名单状态
  allow <wxid> [--config <path>]
                       把微信用户加入白名单
  send <路径> [--text 说明] [--send-to <wxid>] [--config <path>]
                       发送文件或图片；--send-to 指定白名单内的目标（缺省取最近活跃）
";

/// 驱动回合的外部可执行文件名，必须在 PATH 里。
const AGENT_BINARY: &str = "ys-agent";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    dispatch(&args)
}

fn dispatch(args: &[String]) -> ExitCode {
    let Some(cmd) = args.first().map(String::as_str) else {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    };
    match cmd {
        "login" => cmd_login(&args[1..]),
        "run" => cmd_run(&args[1..]),
        "status" => cmd_status(&args[1..]),
        "allow" => cmd_allow(
            args.get(1).map(String::as_str),
            args.get(2..).unwrap_or(&[]),
        ),
        "send" => cmd_send::run(&args[1..]),
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("未知子命令：{other}");
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// 扫码成功即就地进入长轮询，不必再手动起一次 `run`。
fn cmd_login(args: &[String]) -> ExitCode {
    let flags = match parse_flags(args) {
        Ok(flags) => flags,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(2);
        }
    };
    apply_paths_or_exit(flags.config.as_deref());
    let Some(runtime) = runtime() else {
        return ExitCode::from(1);
    };
    let client = IlinkClient::new(config::DEFAULT_ILINK_BASE);
    let outcome = runtime.block_on(login_flow(&client, &mut std::io::stdout(), &mut read_pin));
    let (bot_token, ilink_user_id, base_url) = match outcome {
        Ok(LoginOutcome::Confirmed {
            bot_token,
            ilink_user_id,
            base_url,
        }) => (bot_token, ilink_user_id, base_url),
        Ok(LoginOutcome::Expired) => {
            eprintln!("二维码刷新次数过多，请重试");
            return ExitCode::from(1);
        }
        Ok(LoginOutcome::Blocked(reason)) => {
            eprintln!("登录被拒绝: {reason}");
            return ExitCode::from(1);
        }
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(1);
        }
    };
    let file = match open_state() {
        Ok(file) => file,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(1);
        }
    };
    // 排他锁一直握到进轮询，中间不给第二个实例插进来的窗口。
    match file.update(|state| apply_login(state, bot_token, &ilink_user_id, base_url)) {
        Ok(state) => {
            println!(
                "登录成功，凭证已写入状态目录（{base}）",
                base = state.base_url
            );
            let count = state.allowed_users.len();
            if count > 1 {
                println!(
                    "白名单共 {count} 人（已把扫码者 {ilink_user_id} 纳入；校验默认不开，\
                     需要时用 --allow-list）"
                );
            }
        }
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(1);
        }
    }
    continue_to_run(&runtime, find_in_path(AGENT_BINARY), file, flags)
}

/// 阻塞读 stdin；登录是终端交互，不占 async worker。
fn read_pin(prompt: &str) -> std::io::Result<String> {
    eprint!("{prompt}");
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn cmd_run(args: &[String]) -> ExitCode {
    let flags = match parse_flags(args) {
        Ok(flags) => flags,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(2);
        }
    };
    apply_paths_or_exit(flags.config.as_deref());
    start_run(find_in_path(AGENT_BINARY), &config::state_dir(), flags)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RunFlags {
    allow_list: bool,
    allow_shell: bool,
    /// `--config <path>`：透传给 `ys-agent`（同时派生本桥的状态目录与 sessions 目录）。
    config: Option<PathBuf>,
    /// `--model <name>`：透传给 `ys-agent --model`。
    model: Option<String>,
}

fn parse_flags(args: &[String]) -> Result<RunFlags, String> {
    let mut flags = RunFlags::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--allow-list" => flags.allow_list = true,
            "--allow-shell" => flags.allow_shell = true,
            "--config" => {
                let value = iter.next().ok_or_else(|| "--config 缺少取值".to_string())?;
                flags.config = Some(PathBuf::from(value));
            }
            "--model" => {
                let value = iter.next().ok_or_else(|| "--model 缺少取值".to_string())?;
                flags.model = Some(value.clone());
            }
            other => return Err(format!("不认识这个参数：{other}")),
        }
    }
    Ok(flags)
}

/// 解析 `--config <path>`（status / allow 用）：`None` = 用默认 `~/.yushan/config.toml`。
fn parse_config_flag(args: &[String]) -> Result<Option<PathBuf>, String> {
    let mut config: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--config" => {
                let value = iter.next().ok_or_else(|| "--config 缺少取值".to_string())?;
                config = Some(PathBuf::from(value));
            }
            other => return Err(format!("不认识这个参数：{other}")),
        }
    }
    Ok(config)
}

/// 按 `--config` 解析落点并把状态目录写进槽（进程内只做一次）。
fn apply_paths(cli_config: Option<&Path>) -> Result<config::ResolvedPaths, String> {
    let resolved = config::resolve_paths(cli_config)?;
    config::set_state_dir(resolved.state_dir.clone());
    Ok(resolved)
}

/// 同 [`apply_paths`]，但拿不到落点就报错退出（不得静默回退到 cwd）。
fn apply_paths_or_exit(cli_config: Option<&Path>) {
    if let Err(err) = apply_paths(cli_config) {
        eprintln!("错误: {err}");
        std::process::exit(1);
    }
}

/// 缺 agent 一律在这里短路；不得走进轮询。
fn start_run(agent_binary: Option<PathBuf>, state_dir: &Path, flags: RunFlags) -> ExitCode {
    // 调用方已按 `--config` 调过 `apply_paths` 把槽写死；这里只读它。
    let _ = state_dir;
    let Some(agent_binary) = agent_binary else {
        eprintln!("错误: 找不到 ys-agent（把它放进 PATH 再来）");
        return ExitCode::from(1);
    };
    let state = match StateFile::open(state_dir) {
        Ok(state) => state,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(1);
        }
    };
    let Some(runtime) = runtime() else {
        return ExitCode::from(1);
    };
    run_bridge(&runtime, agent_binary, state, flags)
}

/// 登录成功后的延续：缺 agent 只报错，凭证已经落盘、可直接重起 `run`。
fn continue_to_run(
    runtime: &tokio::runtime::Runtime,
    agent_binary: Option<PathBuf>,
    state: StateFile,
    flags: RunFlags,
) -> ExitCode {
    let Some(agent_binary) = agent_binary else {
        eprintln!(
            "错误: 找不到 ys-agent（把它放进 PATH 再来）。\n\
             凭证已保存，装好后直接 ys-weixin-channel run"
        );
        return ExitCode::from(1);
    };
    eprintln!("开始长轮询（Ctrl-C 退出）；之后可用 ys-weixin-channel run 再启动");
    run_bridge(runtime, agent_binary, state, flags)
}

fn run_bridge(
    runtime: &tokio::runtime::Runtime,
    agent_binary: PathBuf,
    state: StateFile,
    flags: RunFlags,
) -> ExitCode {
    let resolved = match config::resolve_paths(flags.config.as_deref()) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(1);
        }
    };
    let cfg = BridgeConfig {
        agent_binary,
        model: flags.model.clone(),
        state,
        allow_list: flags.allow_list,
        allow_shell: flags.allow_shell,
        config_path: flags.config.clone(),
        sessions_dir: resolved.sessions_dir,
    };
    match runtime.block_on(bridge::run(cfg)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("错误: {err}");
            ExitCode::from(1)
        }
    }
}

fn cmd_status(args: &[String]) -> ExitCode {
    let config = match parse_config_flag(args) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(2);
        }
    };
    apply_paths_or_exit(config.as_deref());
    let state = match open_state_shared().and_then(|file| file.read()) {
        Ok(state) => state,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(1);
        }
    };
    println!("{}", render_status(&state));
    ExitCode::SUCCESS
}

fn cmd_allow(wxid: Option<&str>, rest: &[String]) -> ExitCode {
    let Some(wxid) = wxid.map(str::trim).filter(|w| !w.is_empty()) else {
        eprintln!("用法: ys-weixin-channel allow <wxid>");
        return ExitCode::from(2);
    };
    let config = match parse_config_flag(rest) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("错误: {err}");
            return ExitCode::from(2);
        }
    };
    apply_paths_or_exit(config.as_deref());
    let result = open_state_shared().and_then(|file| {
        file.update(|state| {
            allow_user(state, wxid);
        })
    });
    match result {
        Ok(state) => {
            println!("已允许 {wxid}（白名单共 {} 人）", state.allowed_users.len());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("错误: {err}");
            ExitCode::from(1)
        }
    }
}

fn open_state() -> Result<StateFile, state::StateError> {
    StateFile::open(&config::state_dir())
}

/// status / allow 不抢单片锁：`run` 持排他锁时这两个子命令仍必须可用。
fn open_state_shared() -> Result<StateFile, state::StateError> {
    StateFile::open_shared(&config::state_dir())
}

/// 缺 agent 时 `run` 必须退 1，故这里返回 `Option` 而不是空路径。
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    find_in_path_with(name, &path.to_string_lossy())
}

fn find_in_path_with(name: &str, path: &str) -> Option<PathBuf> {
    let names = candidate_names(name);
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| {
            names
                .iter()
                .map(|name| dir.join(name))
                .find(|candidate| is_executable(candidate))
        })
}

/// 要试的文件名：unix 就是本体；Windows 补 `.exe` 等可执行后缀（`PATH` 上存的是 `ys-agent.exe`）。
#[cfg(not(windows))]
fn candidate_names(name: &str) -> Vec<String> {
    vec![name.to_string()]
}

#[cfg(windows)]
fn candidate_names(name: &str) -> Vec<String> {
    let mut names = Vec::new();
    // `PATHEXT` 里有就用它的顺序；没有则用常见四类。
    let exts: Vec<String> = std::env::var("PATHEXT")
        .ok()
        .map(|raw| {
            raw.split(';')
                .filter(|ext| !ext.trim().is_empty())
                .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
                .collect()
        })
        .filter(|exts: &Vec<String>| !exts.is_empty())
        .unwrap_or_else(|| {
            ["exe", "cmd", "bat", "com"]
                .iter()
                .map(|ext| ext.to_string())
                .collect()
        });
    for ext in exts {
        names.push(format!("{name}.{ext}"));
    }
    names.push(name.to_string());
    names
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Windows：无执行位，按可执行扩展名判定（`PATH` 上同名文件多带 `.exe` / `.cmd` / `.bat`）。
#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    let exe_like = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "exe" | "cmd" | "bat" | "com"))
        .unwrap_or(false);
    exe_like && std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

/// 其它平台：无执行位可言，退化为「是文件」。
#[cfg(not(any(unix, windows)))]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).map(|meta| meta.is_file()).unwrap_or(false)
}

pub fn runtime() -> Option<tokio::runtime::Runtime> {
    match tokio::runtime::Runtime::new() {
        Ok(runtime) => Some(runtime),
        Err(err) => {
            eprintln!("错误: 无法启动异步运行时（{err}）");
            None
        }
    }
}

/// 白名单按原串去重；重复加入不改变顺序。
/// 写入登录凭证，并把扫码者（服务端确认的授权人）纳入白名单。
fn apply_login(state: &mut State, bot_token: String, ilink_user_id: &str, base_url: String) {
    state.bot_token = bot_token;
    state.ilink_user_id = ilink_user_id.to_string();
    state.base_url = base_url;
    state.logged_in_at = now_secs();
    allow_user(state, ilink_user_id);
}

fn allow_user(state: &mut State, wxid: &str) -> bool {
    if state.allowed_users.iter().any(|allowed| allowed == wxid) {
        return false;
    }
    state.allowed_users.push(wxid.to_string());
    true
}

/// 只输出登录与否，绝不带出 `bot_token`。
fn render_status(state: &State) -> String {
    let mut out = String::new();
    let logged_in = !state.bot_token.trim().is_empty() && !state.base_url.trim().is_empty();
    let login = if logged_in { "已登录" } else { "未登录" };
    let _ = writeln!(out, "登录状态：{login}");
    let _ = writeln!(out, "base_url：{}", or_dash(&state.base_url));
    let _ = writeln!(out, "ilink_user_id：{}", or_dash(&state.ilink_user_id));
    out.push_str(&bridge::allow_list_reply(&state.allowed_users));
    out
}

fn or_dash(value: &str) -> &str {
    let value = value.trim();
    if value.is_empty() { "-" } else { value }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("weixin-main-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("建临时目录");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn state_with_token(token: &str) -> State {
        State {
            bot_token: token.to_string(),
            base_url: "https://example.invalid".to_string(),
            ilink_user_id: "user-1".to_string(),
            logged_in_at: 1_700_000_000,
            ..State::default()
        }
    }

    #[test]
    fn status_and_allow_work_while_run_holds_exclusive_lock() {
        let dir = TempDir::new("status-while-run");
        // 模拟 run：持排他锁的 StateFile 一直活着。
        let running = StateFile::open(dir.path()).expect("run 持排他锁");
        let mut seed = state_with_token("tok-live");
        seed.allowed_users = vec!["wxid_a".to_string()];
        running.write(&seed).expect("写入初始状态");

        // 走真实子命令入口，而不是在测试里手调 open_shared；状态目录经 `[weixin].state_dir` 指向临时目录。
        let cfg = dir.path().join("config.toml");
        // Windows 路径的反斜杠在 TOML 基本字符串里是转义符 ⇒ 必须双写（否则「非法转义」⇒ 配置整份读不进）。
        let state_dir = dir.path().to_string_lossy().replace('\\', "\\\\");
        std::fs::write(&cfg, format!("[weixin]\nstate_dir = \"{state_dir}\"\n"))
            .expect("写 config.toml");
        let cfg_args = vec!["--config".to_string(), cfg.display().to_string()];

        assert_eq!(
            cmd_allow(Some("wxid_b"), &cfg_args),
            ExitCode::SUCCESS,
            "run 跑着时 allow 必须能加人"
        );
        assert_eq!(
            cmd_status(&cfg_args),
            ExitCode::SUCCESS,
            "run 跑着时 status 必须能读"
        );

        let back = running.read().expect("run 能看到新白名单");
        assert_eq!(
            back.allowed_users,
            vec!["wxid_a".to_string(), "wxid_b".to_string()],
            "allow 的写入没落到 run 的状态里"
        );
    }

    #[test]
    fn allow_twice_keeps_single_entry() {
        let mut state = State::default();
        assert!(allow_user(&mut state, "wxid_a"), "首次应加入");
        assert!(!allow_user(&mut state, "wxid_a"), "重复应被忽略");
        assert_eq!(state.allowed_users, vec!["wxid_a".to_string()]);

        assert!(allow_user(&mut state, "wxid_b"), "另一个用户应加入");
        assert_eq!(
            state.allowed_users,
            vec!["wxid_a".to_string(), "wxid_b".to_string()]
        );
    }

    #[test]
    fn status_output_never_contains_bot_token() {
        let secret = "bot-token-do-not-leak-0123456789";
        let mut state = state_with_token(secret);
        state.allowed_users = vec!["wxid_a".to_string(), "wxid_b".to_string()];

        let out = render_status(&state);
        assert!(!out.contains(secret), "状态输出泄露了 token：{out}");
        assert!(out.contains("已登录"), "应报告已登录：{out}");
        assert!(
            out.contains("https://example.invalid"),
            "应打印 base_url：{out}"
        );
        assert!(out.contains("user-1"), "应打印 ilink_user_id：{out}");
        assert!(out.contains("白名单：2 人"), "应打印白名单人数：{out}");
        for wxid in &state.allowed_users {
            assert!(out.contains(wxid.as_str()), "应逐个打印 wxid：{out}");
        }

        let anonymous = render_status(&State::default());
        assert!(
            anonymous.contains("未登录"),
            "空状态应报未登录：{anonymous}"
        );
        assert!(
            anonymous.contains("默认不校验"),
            "空白名单必须说清默认不拦：{anonymous}"
        );
    }

    #[test]
    fn run_flags_accept_only_known_switches() {
        assert_eq!(parse_flags(&[]).expect("无参数合法"), RunFlags::default());
        assert_eq!(
            parse_flags(&["--allow-list".to_string()]).expect("开关合法"),
            RunFlags {
                allow_list: true,
                allow_shell: false,
                ..RunFlags::default()
            },
            "--allow-list 应只开校验"
        );
        assert_eq!(
            parse_flags(&["--allow-shell".to_string()]).expect("开关合法"),
            RunFlags {
                allow_list: false,
                allow_shell: true,
                ..RunFlags::default()
            },
            "--allow-shell 应只开命令执行"
        );
        let both = parse_flags(&["--allow-list".to_string(), "--allow-shell".to_string()])
            .expect("两个开关可共存");
        assert!(both.allow_list && both.allow_shell);
        let err = parse_flags(&["--nope".to_string()]).expect_err("未知参数必须拒");
        assert!(err.contains("--nope"), "{err}");
    }

    /// login 成功后直接进轮询，故它必须认 run 的两个开关，且同样拒绝未知参数。
    #[test]
    fn login_accepts_run_switches_and_rejects_unknown() {
        assert_eq!(dispatch(&args(&["login", "--nope"])), ExitCode::from(2));
        assert_eq!(
            dispatch(&args(&["run", "--nope"])),
            ExitCode::from(2),
            "run 与 login 共用同一套参数校验"
        );
        let flags = parse_flags(&["--allow-shell".to_string()]).expect("开关合法");
        assert!(flags.allow_shell, "login 要把开关透传给轮询");
    }

    /// 登录已落盘但 PATH 里没有 agent：必须退 1，且不能把凭证删掉。
    #[test]
    fn continue_to_run_without_agent_keeps_credentials() {
        let dir = TempDir::new("login-no-agent");
        let file = StateFile::open(dir.path()).expect("持锁");
        file.update(|state| {
            apply_login(
                state,
                "tok".to_string(),
                "o9cq@im.wechat",
                "https://h".to_string(),
            );
        })
        .expect("写入凭证");

        let runtime = runtime().expect("建运行时");
        let code = continue_to_run(&runtime, None, file, RunFlags::default());
        assert_eq!(code, ExitCode::from(1), "缺 agent 必须退 1");

        let back = StateFile::open_shared(dir.path())
            .and_then(|shared| shared.read())
            .expect("读回状态");
        assert_eq!(back.bot_token, "tok", "缺 agent 不得抹掉已登录凭证");
        assert_eq!(
            back.allowed_users,
            vec!["o9cq@im.wechat".to_string()],
            "缺 agent 不得抹掉白名单"
        );
    }

    /// login 成功要把扫码者写进白名单，且重复登录不重复追加。
    #[test]
    fn login_records_scanner_once() {
        let mut state = State::default();
        assert!(allow_user(&mut state, "o9cq@im.wechat"));
        assert!(!allow_user(&mut state, "o9cq@im.wechat"));
        assert_eq!(state.allowed_users, vec!["o9cq@im.wechat".to_string()]);
    }

    /// `apply_login` 是 login 的落盘逻辑：漏写白名单或覆盖已有名单都算错。
    #[test]
    fn apply_login_records_scanner_and_keeps_others() {
        let mut state = State::default();
        allow_user(&mut state, "already@im.wechat");
        apply_login(
            &mut state,
            "tok".to_string(),
            "o9cq@im.wechat",
            "https://h".to_string(),
        );
        assert_eq!(state.bot_token, "tok");
        assert_eq!(state.ilink_user_id, "o9cq@im.wechat");
        assert_eq!(state.base_url, "https://h");
        assert_eq!(
            state.allowed_users,
            vec![
                "already@im.wechat".to_string(),
                "o9cq@im.wechat".to_string()
            ],
            "扫码者必须进名单，且不得抹掉已有条目"
        );
        assert!(state.logged_in_at > 0, "必须盖时间戳");

        apply_login(
            &mut state,
            "tok2".to_string(),
            "o9cq@im.wechat",
            "https://h".to_string(),
        );
        assert_eq!(state.allowed_users.len(), 2, "重复登录不得重复追加");
    }

    #[test]
    fn find_in_path_with_reports_missing_agent() {
        let dir = TempDir::new("missing-agent");
        // 目录存在但里面没有该二进制
        let path = dir.path().to_string_lossy().to_string();
        assert_eq!(
            find_in_path_with("ys-agent", &path),
            None,
            "空目录里不该找到 agent"
        );
        assert_eq!(find_in_path_with("ys-agent", ""), None);
        // 普通文件但没有执行位
        let plain = dir.path().join("ys-agent");
        fs::write(&plain, b"#!/bin/sh\n").expect("写文件");
        assert_eq!(find_in_path_with("ys-agent", &path), None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).expect("加执行位");
            assert_eq!(
                find_in_path_with("ys-agent", &path),
                Some(plain.clone()),
                "带执行位的应被找到"
            );
            let mixed = format!("/nonexistent-dir:{}", dir.path().to_string_lossy());
            assert_eq!(find_in_path_with("ys-agent", &mixed), Some(plain));
        }
    }

    #[test]
    fn run_without_agent_exits_1_and_stays_out_of_bridge() {
        let dir = TempDir::new("no-agent");
        let code = start_run(None, dir.path(), RunFlags::default());
        assert_eq!(code, ExitCode::from(1), "缺 agent 必须退 1");
        let entries: Vec<_> = fs::read_dir(dir.path())
            .expect("列目录")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        assert!(
            entries.is_empty(),
            "缺 agent 时不该碰状态目录（锁文件 = 已进轮询）：{entries:?}"
        );
    }

    #[test]
    fn unknown_subcommand_exits_2() {
        assert_eq!(dispatch(&args(&["nope"])), ExitCode::from(2));
        assert_eq!(dispatch(&args(&[])), ExitCode::from(2));
    }

    #[test]
    fn allow_without_argument_exits_2() {
        assert_eq!(dispatch(&args(&["allow"])), ExitCode::from(2));
        assert_eq!(dispatch(&args(&["allow", "   "])), ExitCode::from(2));
    }
}
