//! 入口：模式分发（TUI / `-p` / `--json`）+ 接线器组装；TUI 的 UI 循环必须跑在**无 runtime 上下文**的线程上（它用 `blocking_send`）。

mod agent_loop_service;
mod app_loop;
mod assembly;
mod backgrounds;
mod capabilities;
mod config;
mod debug_log;
mod detach;
mod goal;
mod goal_state;
mod fsop;
mod help;
mod init;
mod logging;
mod memory_inject;
mod plugin_assembly;
mod post_turn;
mod prompt;
mod reflect;
mod provider;
mod roles;
mod round_clock;
mod skills;
mod state;
mod status;
mod subagent;
mod subagent_plugin;
mod todo_inject;
mod tool_prompts;
mod toolset;
mod turn_advance;
mod view;
mod worktree;
mod worktree_resolver;

/// 测试专用：进程级 env 互斥与恢复，供各模块测试复用。
#[cfg(test)]
mod test_env;

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use ys_core::{EffortLevel, StopReason};
use ys_event::AgentEvent;
use ys_loop::{AgentInput, LoopError, RunResult};
use ys_model_openai_compat::{
    OpenAICompatibleConfig, OpenAICompatibleModel, RetryConfig, TimeoutConfig,
};
use ys_protocol::{Boundary, Envelope, LifecyclePolicy, Outbound, QueueBoundarySource, Request};
use ys_runtime::{Agent, AgentBuilder, AgentPorts, BuildError};
use ys_session::SessionError;
use ys_tool::Tool;
use ys_tools_basic::{BackgroundTasks, BgLimits, SessionSlot};
use ys_tools_web::WebConfig;
use ys_tui_coding::{CodingView, ThemeKind};

use crate::backgrounds::BackgroundContext;
use debug_log::{ArgsMode, DebugIds, DebugRecord, DebugSink};
use round_clock::RoundClock;
use ys_wiring::{ChannelSink, ChannelStatsHandle, Wiring, sessions};

/// OTel GenAI semconv 版本：与 `SCHEMA_VERSION` 一起钉死并写进 `run_start`。
const SEMCONV_VERSION: &str = "otel-genai/1.36.0";

/// 进程级后台命令上下文 —— 退出原语不跑析构，清理必须在它之前显式发生，而退出函数拿不到 `Wiring`。
static BACKGROUNDS: OnceLock<BackgroundContext> = OnceLock::new();

/// 进程级后台命令上下文 —— 启动早期（凭证 / 配置出错）退出时尚未建立，`None` 即「无需清理」。
pub(crate) fn backgrounds() -> Option<&'static BackgroundContext> {
    BACKGROUNDS.get()
}

/// 把进程级后台命令上下文挂到接线器上 —— 三模式挂的是同一份 `Arc`，故工具与清理点看到的会话 id 必然一致。
fn attach_background_context(wiring: &mut Wiring) {
    if let Some(context) = backgrounds() {
        wiring.attach_session_slot(context.session().clone());
    }
}

/// 把信道声明写进会话 meta（只在缺省时写一次）：存量会话首次跑到这里补齐，之后读回同一值。
fn persist_channel(rt: &tokio::runtime::Runtime, wiring: &mut Wiring, channel: Option<&str>) {
    let Some(channel) = config::normalize_channel(channel) else {
        return;
    };
    let _ = rt.block_on(wiring.update_meta(|meta| {
        if meta.channel.is_none() {
            meta.channel = Some(channel.clone());
        }
    }));
}

/// 运行模式。
#[derive(Debug, PartialEq, Eq)]
enum Mode {
    /// 单次 print 模式：整回合缓冲、终局才输出正文（失败回合零输出），可重试错误重发时屏上不会出现两份。
    Print(String),
    /// JSON 事件模式：逐行序列化 [`Envelope`]。
    Json(String),
    /// 交互式 TUI：真正的 UI 在 `ys-tui-coding`（独立 crate），本 crate 只接线。
    Interactive,
    /// 打印帮助文档后退出（`--help` / `-h` / `help`，含子命令帮助）。
    Help,
    /// `worktree` 子命令帮助：`worktree [--help|help] [verb ...]` 或 `worktree <verb> --help`。
    WorktreeHelp,
    /// `init` 子命令帮助：`init --help` / `init -h` / `init help`。
    InitHelp,
    /// 打印版本后退出（`--version`，无 `-V` 别名）：一行 `<bin> <version>` 走 stdout，不读凭证、不建 debug sink 与 runtime。
    Version,
    /// `init`：生成 / 补齐 `config.toml`（只补缺失键，不覆盖已有值）；默认启动流程**不**执行。
    Init,
    /// 隐藏子命令 `__fsop`：受沙箱约束的文件操作执行者（参数见 `ys_tools_basic::fsop` 模块头）。
    FsOp(Vec<String>),
    /// `session [list]`：只读列出会话（id + 标题），不建 runtime、不读凭证。
    SessionList,
    /// `session` 子命令帮助：`session --help` / `-h` / `help`。
    SessionHelp,
}

/// 启动期会话形态。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resume {
    /// 新会话（默认）。
    New,
    /// `--resume`：交互式列表选择。
    Pick,
    /// `--resume <id>`：指定会话（id 或路径，空格形态）。
    Id(String),
}

/// `worktree` 子命令（四动词）：`create` / `attach` 名参可省并共用同一套尾部 flag 解析（`create` 建完树即以该树为工作区启动）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum WorktreeCmd {
    /// `worktree create [name]`：建树并以新树为工作区启动（`None` ⇒ `worktree::auto_name()`）。
    Create(Option<String>),
    /// `worktree attach [name]`：启动即绑定工作区（`None` ⇒ 列表选取）。
    Attach(Option<String>),
    /// `worktree list`：列出受管工作树。
    List,
    /// `worktree remove <name> [--force]`：删树（留分支、脏则拒删；`--force` 显式丢弃改动）。
    Remove { name: String, force: bool },
}

/// 解析后的命令行参数。
#[derive(Debug, PartialEq, Eq)]
struct Args {
    mode: Mode,
    /// `--stats`：显式要求把背压读数摘要写到 stderr（无论有无背压）。
    stats: bool,
    /// `--debug`：兼容旧脚本；结构化执行日志默认开启，`[logging].debug = false` 可关闭。
    debug: bool,
    /// 启动期会话形态。
    resume: Resume,
    /// `--agent <name>`：启动期压过 `--resume` meta 的角色（不写回 meta，D14）。
    agent: Option<String>,
    /// `--no-sandbox`：启动期强制关闭命令沙箱（`--no-sandbox` 优先级最高）。
    no_sandbox: bool,
    /// `--config <path>`：指定配置文件（其余落点随它的父目录派生）。
    config: Option<PathBuf>,
    /// `--channel <name>`：会话所属信道。
    channel: Option<String>,
    /// `--model <name>`：启动期模型名。
    model: Option<String>,
    /// `worktree` 子命令；`None` = 未走该子命令。
    worktree: Option<WorktreeCmd>,
}

/// 模式 flag 区 / 首部 flag 区的解析结果（新增 flag 只改这里，不拖垮元组）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Flags {
    stats: bool,
    debug: bool,
    resume: Resume,
    agent: Option<String>,
    no_sandbox: bool,
    config: Option<PathBuf>,
    channel: Option<String>,
    model: Option<String>,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            stats: false,
            debug: false,
            resume: Resume::New,
            agent: None,
            no_sandbox: false,
            config: None,
            channel: None,
            model: None,
        }
    }
}

/// flag 表：每个 `--name` 只在这里登记一次，解析与报错文案都由此派生。
struct FlagSpec {
    name: &'static str,
    short: Option<&'static str>,
    /// 值占位符（`<path>` / `<name>`…）；布尔 flag 为空串。兼作缺值报错的文案。
    value: &'static str,
    /// 带 `<v>` 的 flag 由它取下一个 token；布尔 flag 传 `None`。
    apply: fn(&mut Flags, Option<&str>),
    /// 值是必需的（缺值报错）还是可选的（缺值退化成布尔语义）。
    takes_value: bool,
}

/// 全表：新增一个 flag 只加一行，首部 / `-p` / `init` / `worktree` 四处自动同权。
const FLAG_TABLE: &[FlagSpec] = &[
    FlagSpec {
        name: "--stats",
        short: Some("-s"),
        value: "",
        apply: |f, _| f.stats = true,
        takes_value: false,
    },
    FlagSpec {
        name: "--debug",
        short: Some("-d"),
        value: "",
        apply: |f, _| f.debug = true,
        takes_value: false,
    },
    FlagSpec {
        name: "--no-sandbox",
        short: Some("-n"),
        value: "",
        apply: |f, _| f.no_sandbox = true,
        takes_value: false,
    },
    FlagSpec {
        name: "--config",
        short: Some("-c"),
        value: "<path>",
        apply: |f, v| f.config = v.map(PathBuf::from),
        takes_value: true,
    },
    FlagSpec {
        name: "--channel",
        short: None,
        value: "<name>",
        apply: |f, v| f.channel = v.map(str::to_owned),
        takes_value: true,
    },
    FlagSpec {
        name: "--model",
        short: Some("-m"),
        value: "<name>",
        apply: |f, v| f.model = v.map(str::to_owned),
        takes_value: true,
    },
    FlagSpec {
        name: "--agent",
        short: Some("-a"),
        value: "<name>",
        apply: |f, v| f.agent = v.map(str::to_owned),
        takes_value: true,
    },
];

/// 表里的 flag 名清单（供「未知参数」文案拼出来，永远与表一致）。
fn flag_names() -> String {
    FLAG_TABLE
        .iter()
        .map(|s| match s.short {
            Some(short) => format!("{short} / {}", s.name),
            None => s.name.to_owned(),
        })
        .chain(std::iter::once("-r / --resume".to_owned()))
        .collect::<Vec<_>>()
        .join(" / ")
}

/// 按长名或短名查表。
fn find_flag(token: &str) -> Option<&'static FlagSpec> {
    FLAG_TABLE
        .iter()
        .find(|s| s.name == token || s.short == Some(token))
}

/// 报错里的规范长名（短名报错也指向长名，避免两套文案）。
fn canonical_name(spec: &FlagSpec) -> &'static str {
    spec.name
}

/// 剥离一段 flag 区（顺序无关，遇非 flag 即停）：遇到表外的 `-x` 一律停下来交给调用方——
/// 是模式 flag（`-p` / `--json` / `--help`…）就要当成首位置 token，是未知 flag 就由调用方报错。
/// `resume_takes_trailing` 决定裸 `--resume` 是否吃掉下一个 token（首部无论后面有无文本都吃，
/// `-p` 尾部必须给它留出任务文本）。
fn scan_flags(
    rest: &[String],
    resume_takes_trailing: bool,
) -> Result<(Flags, &[String]), String> {
    let mut flags = Flags::default();
    let mut idx = 0;
    while idx < rest.len() {
        let token = rest[idx].as_str();
        // 终止符：跳过自身后停止剥离，剩余 token（可能为空）全部归任务文本。
        if token == "--" {
            idx += 1;
            break;
        }
        // `--resume` 是唯一的特例（值可选且取不取看后面还有没有 token），故留在表外。
        if token == "--resume" || token == "-r" {
            let next = rest.get(idx + 1).filter(|t| !t.starts_with('-'));
            let eat = next.is_some() && (!resume_takes_trailing || idx + 2 < rest.len());
            if eat {
                flags.resume = Resume::Id(rest[idx + 1].clone());
                idx += 2;
            } else {
                flags.resume = Resume::Pick;
                idx += 1;
            }
            continue;
        }
        if token.starts_with("--resume=") || token.starts_with("-r=") {
            return Err("--resume / -r 改为空格形态：`--resume <id>`（不再支持 `=`）。\
                 例如：-p --resume 2026-10-07-abc \"任务\""
                .into());
        }
        let Some(spec) = find_flag(token) else {
            // `--name=value` / `-x=value` 形态统一拒绝（改用空格形态）。
            if let Some((name, _)) = token.split_once('=')
                && let Some(spec) = find_flag(name)
            {
                return Err(format!(
                    "{} 改为空格形态：`{} {}`（不再支持 `=`）",
                    canonical_name(spec),
                    canonical_name(spec),
                    spec.value
                ));
            }
            break;
        };
        if !spec.takes_value {
            (spec.apply)(&mut flags, None);
            idx += 1;
            continue;
        }
        match rest.get(idx + 1).filter(|t| !t.starts_with('-')) {
            Some(v) => {
                (spec.apply)(&mut flags, Some(v));
                idx += 2;
            }
            None => {
                return Err(format!(
                    "{} 需要一个值：`{} {}`",
                    canonical_name(spec),
                    canonical_name(spec),
                    spec.value
                ));
            }
        }
    }
    Ok((flags, &rest[idx..]))
}

/// `--stats` 用在不支持它的模式下时的统一报错文案。
const STATS_ONLY_PRINT: &str = "--stats / -s 只对 -p / -j 有意义";

/// 合并首部 flag 与模式 flag 之后的 flag 区：后者 last-wins 覆盖 `--resume` / `--agent`，布尔 flag 取或。
fn merge_flags(args: &mut Args, head: &Flags, tail: Flags) {
    args.stats |= head.stats || tail.stats;
    args.debug |= head.debug || tail.debug;
    args.no_sandbox |= head.no_sandbox || tail.no_sandbox;
    if tail.config.is_some() {
        args.config = tail.config;
    } else if args.config.is_none() {
        args.config = head.config.clone();
    }
    if tail.channel.is_some() {
        args.channel = tail.channel;
    } else if args.channel.is_none() {
        args.channel = head.channel.clone();
    }
    if tail.model.is_some() {
        args.model = tail.model;
    } else if args.model.is_none() {
        args.model = head.model.clone();
    }
    if tail.resume != Resume::New {
        args.resume = tail.resume;
    } else if args.resume == Resume::New {
        args.resume = head.resume.clone();
    }
    if tail.agent.is_some() {
        args.agent = tail.agent;
    } else if args.agent.is_none() {
        args.agent = head.agent.clone();
    }
}

/// `-p` / `--json`：任务文本与其后的 flag 区（空任务即报错，`json` 只影响模式与报错文案）。
fn parse_task_args(tail: &[String], json: bool, head: &Flags) -> Result<Args, String> {
    let (tail, rest) = scan_flags(tail, true)?;
    let task = rest.join(" ");
    if task.is_empty() {
        let label = if json { "--json" } else { "-p" };
        return Err(format!(
            "{label} 需要一个任务参数，例如：ys-agent {label} \"修复这个 bug\""
        ));
    }
    let mode = if json {
        Mode::Json(task)
    } else {
        Mode::Print(task)
    };
    let mut args = Args {
        mode,
        stats: false,
        debug: false,
        resume: Resume::New,
        agent: None,
        no_sandbox: false,
        config: None,
        channel: None,
        model: None,
        worktree: None,
    };
    merge_flags(&mut args, head, tail);
    Ok(args)
}

/// 解析 argv（不含 argv[0]）：模式 flag 只在首个位置判定（任务文本可本身以 `-` 开头），其后的 flag 区见 [`scan_flags`]。
fn parse_args(argv: &[String]) -> Result<Args, String> {
    let (head, rest) = scan_flags(argv, false)?;
    let first = rest.first().map(String::as_str);
    // `--stats` 只对 `-p` / `--json` 有意义；其余模式（含裸交互式）一律拒。
    if head.stats && !matches!(first, Some("-p" | "--json" | "-j")) {
        return Err(STATS_ONLY_PRINT.into());
    }

    let Some(first) = first else {
        return Ok(Args {
            mode: Mode::Interactive,
            stats: false,
            debug: head.debug,
            resume: head.resume,
            agent: head.agent,
            no_sandbox: head.no_sandbox,
            config: head.config.clone(),
            channel: head.channel.clone(),
            model: head.model.clone(),
            worktree: None,
        });
    };

    match first {
        // 隐藏子命令：参数原样交给 `fsop::run`（不做任何 flag 解析），不读配置、不建 runtime。
        "__fsop" => Ok(Args {
            mode: Mode::FsOp(rest[1..].to_vec()),
            stats: false,
            debug: false,
            resume: Resume::New,
            agent: None,
            no_sandbox: false,
            config: head.config.clone(),
            channel: None,
            model: None,
            worktree: None,
        }),
        "help" | "--help" | "-h" => Ok(Args {
            mode: Mode::Help,
            stats: false,
            debug: head.debug,
            resume: head.resume,
            agent: None,
            no_sandbox: head.no_sandbox,
            config: head.config.clone(),
            channel: head.channel.clone(),
            model: head.model.clone(),
            worktree: None,
        }),
        "--version" => Ok(Args {
            mode: Mode::Version,
            stats: false,
            debug: head.debug,
            resume: head.resume,
            agent: None,
            no_sandbox: head.no_sandbox,
            config: head.config.clone(),
            channel: head.channel.clone(),
            model: head.model.clone(),
            worktree: None,
        }),
        "init" => parse_init_args(&rest[1..], &head),
        "session" | "s" => parse_session_args(&rest[1..], &head),
        "-p" => parse_task_args(&rest[1..], false, &head),
        "--json" | "-j" => parse_task_args(&rest[1..], true, &head),
        "worktree" | "wt" => {
            let mut args = parse_worktree(&rest[1..])?;
            args.debug |= head.debug;
            args.no_sandbox |= head.no_sandbox;
            if head.config.is_some() {
                args.config = head.config.clone();
            }
            if head.channel.is_some() {
                args.channel = head.channel.clone();
            }
            if head.model.is_some() {
                args.model = head.model.clone();
            }
            Ok(args)
        }
        // 单独的 `-` 是普通位置参数（不当 flag 也不报错），照旧退成交互式。
        "-" => Ok(Args {
            mode: Mode::Interactive,
            stats: false,
            debug: head.debug,
            resume: head.resume,
            agent: head.agent,
            no_sandbox: head.no_sandbox,
            config: head.config.clone(),
            channel: head.channel.clone(),
            model: head.model.clone(),
            worktree: None,
        }),
        // 未知参数（含未知 flag 与裸词）：无子命令时不静默降级成交互式。
        other => Err(format!(
            "未知参数：{other}（可用：-p <任务> | -j <任务> | [worktree|wt …] | session|s [list] | init | help；公共 flag：{names}）",
            names = flag_names()
        )),
    }
}

/// `init` 子命令：只接受公共 flag（`--config <path>` 等），不接受任务文本。
fn parse_init_args(rest: &[String], head: &Flags) -> Result<Args, String> {
    if is_help_token(rest.first().map(String::as_str).unwrap_or("")) {
        return Ok(init_help_args());
    }
    let (tail, leftover) = scan_flags(rest, true)?;
    if let Some(extra) = leftover.first() {
        if is_help_token(extra.as_str()) {
            return Ok(init_help_args());
        }
        return Err(format!(
            "init 不接受参数：{extra}（可用：init [--config <path>]）"
        ));
    }
    if tail.stats {
        return Err(STATS_ONLY_PRINT.into());
    }
    let mut args = Args {
        mode: Mode::Init,
        stats: false,
        debug: false,
        resume: Resume::New,
        agent: None,
        no_sandbox: head.no_sandbox,
        config: head.config.clone(),
        channel: None,
        model: None,
        worktree: None,
    };
    merge_flags(&mut args, head, tail);
    Ok(args)
}

/// `session` 子命令：`session [list]` 只读列会话；短名 `s` 是纯别名，公共 flag 可放在动词前后。
fn parse_session_args(rest: &[String], head: &Flags) -> Result<Args, String> {
    let (pre, leftover) = scan_flags(rest, true)?;
    let mut words = leftover.iter().map(String::as_str);
    let verb = match words.next() {
        None => "list",
        Some(s) if is_help_token(s) => return Ok(session_help_args()),
        Some("list") => "list",
        Some(other) => {
            return Err(format!("未知的 session 动词：{other}（可用：list | help）"));
        }
    };
    // 动词之后仍可跟公共 flag（`session list --config <path>`），与 `init` 同权。
    let (post, leftover) = scan_flags(leftover.get(1..).unwrap_or(&[]), true)?;
    if let Some(extra) = leftover.first() {
        if is_help_token(extra.as_str()) {
            return Ok(session_help_args());
        }
        return Err(format!(
            "session {verb} 不接受参数：{extra}（可用：session [list]）"
        ));
    }
    if pre.stats || post.stats {
        return Err(STATS_ONLY_PRINT.into());
    }
    let mut args = Args {
        mode: Mode::SessionList,
        ..new_interactive()
    };
    merge_flags(&mut args, head, pre);
    merge_flags(&mut args, head, post);
    Ok(args)
}

/// `session` 帮助早退参数（不读凭证、不扫目录）。
fn session_help_args() -> Args {
    Args {
        mode: Mode::SessionHelp,
        ..new_interactive()
    }
}

/// 默认的交互式 [`Args`]（无 worktree 子命令）。
fn new_interactive() -> Args {
    Args {
        mode: Mode::Interactive,
        stats: false,
        debug: false,
        resume: Resume::New,
        agent: None,
        no_sandbox: false,
        config: None,
        channel: None,
        model: None,
        worktree: None,
    }
}

/// `help` / `--help` / `-h`：顶层与子命令位置共用。
fn is_help_token(token: &str) -> bool {
    matches!(token, "help" | "--help" | "-h")
}

/// `worktree` 帮助早退参数（不建树、不读凭证）。
fn worktree_help_args() -> Args {
    Args {
        mode: Mode::WorktreeHelp,
        ..new_interactive()
    }
}

/// `init` 帮助早退参数（不写配置）。
fn init_help_args() -> Args {
    Args {
        mode: Mode::InitHelp,
        ..new_interactive()
    }
}

/// `parse_worktree` 的动词别名规范化：只映射名字，不改参数与行为。
fn canonical_worktree_verb(verb: &str) -> &str {
    match verb {
        "c" => "create",
        "a" => "attach",
        "l" => "list",
        "rm" => "remove",
        other => other,
    }
}

/// 解析 `worktree` 子命令：未知动词 / `create` 多参 / `remove` 缺名 ⇒ `Err`。
fn parse_worktree(argv: &[String]) -> Result<Args, String> {
    if is_help_token(argv.first().map(String::as_str).unwrap_or("")) {
        return Ok(worktree_help_args());
    }
    let Some(raw_verb) = argv.first().map(String::as_str) else {
        return Err(
            "worktree 需要一个动词：create [name] | attach [name] | list | remove <name> | help".into(),
        );
    };
    let verb = canonical_worktree_verb(raw_verb);
    if is_help_token(verb) {
        return Ok(worktree_help_args());
    }
    match verb {
        "list" => {
            if argv.len() > 1 {
                if is_help_token(argv[1].as_str()) {
                    return Ok(worktree_help_args());
                }
                return Err("worktree list 不接受参数".into());
            }
            Ok(Args {
                worktree: Some(WorktreeCmd::List),
                ..new_interactive()
            })
        }
        "remove" => parse_worktree_remove(&argv[1..]),
        // `create` / `attach` 同形：名参可选 + 模式 flag 区。
        "create" | "attach" => parse_worktree_binding(verb, &argv[1..]),
        other => Err(format!(
            "未知的 worktree 动词：{other}（可用：create / attach / list / remove / help；简写：c / a / l / rm）"
        )),
    }
}

/// `remove` 形态 `<name> [--force]`，`--force` 可在名字前后；未知 flag / 缺名 / 多参 ⇒ `Err`。
fn parse_worktree_remove(rest: &[String]) -> Result<Args, String> {
    if rest.iter().any(|t| is_help_token(t.as_str())) {
        return Ok(worktree_help_args());
    }
    let mut name: Option<String> = None;
    let mut force = false;
    for token in rest {
        match token.as_str() {
            "--force" if !force => force = true,
            "--force" => return Err("worktree remove 只需一个 --force".into()),
            s if s.starts_with('-') && s != "-" => {
                return Err(format!(
                    "worktree remove 未知参数：{s}（可用：<name> [--force]）"
                ));
            }
            s if name.is_none() => name = Some(s.to_owned()),
            s => return Err(format!("worktree remove 不接受多个名字：{s}")),
        }
    }
    let Some(name) = name else {
        return Err("worktree remove 需要一个名字：worktree remove <name> [--force]".into());
    };
    Ok(Args {
        worktree: Some(WorktreeCmd::Remove { name, force }),
        ..new_interactive()
    })
}

/// `create` / `attach` 共用的形态 `[name] [模式 flag...]`：首 token 以 `-` 开头即视为无名（否则会建出一棵名为 `-p` 的树）。
fn parse_worktree_binding(verb: &str, rest: &[String]) -> Result<Args, String> {
    let (name, tail) = match rest.first().map(String::as_str) {
        None => (None, &rest[0..]),
        Some(s) if is_help_token(s) => return Ok(worktree_help_args()),
        Some(s) if s.starts_with('-') && s != "-" => (None, rest),
        Some(_) => (Some(rest[0].clone()), &rest[1..]),
    };
    if is_help_token(tail.first().map(String::as_str).unwrap_or("")) {
        return Ok(worktree_help_args());
    }
    let (mode, head) = parse_mode_tail(tail, verb)?;
    let worktree = if verb == "create" {
        WorktreeCmd::Create(name)
    } else {
        WorktreeCmd::Attach(name)
    };
    Ok(Args {
        mode,
        stats: head.stats,
        debug: head.debug,
        resume: head.resume,
        agent: head.agent,
        no_sandbox: head.no_sandbox,
        config: head.config,
        channel: head.channel,
        model: head.model,
        worktree: Some(worktree),
    })
}

/// 解析名参之后的模式 flag 区（照顶层 [`parse_args`] 的形态，`verb` 只用于报错文案）。
fn parse_mode_tail(tail: &[String], verb: &str) -> Result<(Mode, Flags), String> {
    let Some(first) = tail.first().map(String::as_str) else {
        return Ok((Mode::Interactive, Flags::default()));
    };
    if is_help_token(first) {
        return Ok((Mode::WorktreeHelp, Flags::default()));
    }
    match first {
        "-p" | "--json" | "-j" => {
            let json = first != "-p";
            let (head, rest) = scan_flags(&tail[1..], true)?;
            let task = rest.join(" ");
            if task.is_empty() {
                Err(format!("{first} 需要一个任务参数"))
            } else {
                Ok((
                    if json {
                        Mode::Json(task)
                    } else {
                        Mode::Print(task)
                    },
                    head,
                ))
            }
        }
        // 交互式 flag 区与 `-p` / `--json` 共用同一套循环（顺序无关）；剥离后仍有残留或零消费 ⇒ 未知参数。
        f if f.starts_with('-') && f != "-" => {
            let (head, rest) = scan_flags(tail, true)?;
            if rest.len() == tail.len() {
                return Err(format!(
                    "worktree {verb} 只接受 -p / -j / {names} 与可选名字；未知参数：{f}",
                    names = flag_names()
                ));
            }
            if is_help_token(rest.first().map(String::as_str).unwrap_or("")) {
                return Ok((Mode::WorktreeHelp, head));
            }
            if !rest.is_empty() {
                return Err(format!(
                    "worktree {verb} 的交互式 flag 之后不能再跟任务文本：{}",
                    rest.join(" ")
                ));
            }
            if head.stats {
                return Err(STATS_ONLY_PRINT.into());
            }
            Ok((Mode::Interactive, head))
        }
        other => Err(format!(
            "worktree {verb} 只接受 -p / -j / {names} 与可选名字；未知参数：{other}",
            names = flag_names()
        )),
    }
}

/// 交互模式信道容量（`[runtime].channel_capacity` 可覆盖）。
const DEFAULT_CHANNEL_CAPACITY: usize = 1024;

/// 信道容量下限：再低则每个事件几乎必然撞满、全走异步慢路径，故 clamp 并在 stderr 警告一次。
const MIN_CHANNEL_CAPACITY: usize = 16;

/// Outbound（app → UI）信道容量。UI 每个 poll 周期排空一次，积压量很小。
const OUTBOUND_CAPACITY: usize = 1024;
/// Request（UI → app）信道容量。UI 用 `blocking_send`，容量给足避免误阻塞。
const REQUEST_CAPACITY: usize = 64;
/// Boundary（UI → `BasicLoop`）信道容量。回合结束后的残留由 app 侧清空。
const BOUNDARY_CAPACITY: usize = 64;
/// UI 退出后，给 app 线程收摊的宽限时长（超时即连 runtime 一起丢弃）。
// 必须大于 `debug_log::FLUSH_TIMEOUT`（2 s）：宽限更短会让慢盘上的 `run_end` 被 runtime 直接掐掉。
const APP_THREAD_GRACE: Duration = Duration::from_secs(3);

/// 把请求容量 clamp 到 [`MIN_CHANNEL_CAPACITY`]：不是死锁补丁（死锁已由「自由函数总走慢路径」结构性修复），只防容量配成 1 这类误用。
#[inline]
fn clamp_capacity(requested: usize) -> usize {
    requested.max(MIN_CHANNEL_CAPACITY)
}

fn channel_capacity(requested: Option<usize>) -> usize {
    let requested = requested.unwrap_or(DEFAULT_CHANNEL_CAPACITY);
    let clamped = clamp_capacity(requested);
    if clamped != requested {
        eprintln!(
            "warning: runtime.channel_capacity={requested} 低于下限 {MIN_CHANNEL_CAPACITY}，已 clamp 到 {clamped}"
        );
    }
    clamped
}

/// runtime worker 线程数上限：worker 几乎全程等 IO（模型流 / 子进程 / 文件 IO 全 async）故不随核数放大；且不得低于并行工具上限（[`ys_component::DEFAULT_MAX_PARALLEL_TOOLS`] 为 4），否则零星同步 IO 会互相排队。
const MAX_WORKER_THREADS: usize = 8;

/// runtime 实际 worker 数：`min(可用核数, MAX_WORKER_THREADS)`；`[runtime].worker_threads` 可往下调但不能放大。
fn worker_threads(requested: Option<usize>) -> usize {
    let available = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let requested = requested.unwrap_or_else(|| available.min(MAX_WORKER_THREADS));
    let clamped = requested.clamp(1, MAX_WORKER_THREADS);
    if clamped != requested {
        eprintln!(
            "warning: runtime.worker_threads={requested} 超出 [1, {MAX_WORKER_THREADS}]，已 clamp 到 {clamped}"
        );
    }
    clamped
}

/// 把信封序列化为一行 JSON 写入（末尾补 `\n`，直接 `to_writer` 不经中间 `String`）。
fn write_json_envelope<W: Write>(w: &mut W, env: &Envelope) -> io::Result<()> {
    serde_json::to_writer(&mut *w, env).map_err(io::Error::other)?;
    w.write_all(b"\n")
}

/// 从事件中提取可打印的文本增量（供 `-p` 模式，仅 [`AgentEvent::ModelTextDelta`]）。
fn print_delta_text(env: &Envelope) -> Option<&str> {
    match &env.event {
        AgentEvent::ModelTextDelta { text } => Some(text),
        _ => None,
    }
}

/// `-p` 的正文累计器：可重试错误会丢弃整次模型尝试并重发，逐 delta 直写会让屏上出现两份 ⇒ 攒到终局一次性写出。
#[derive(Default)]
struct PrintBuffer {
    text: String,
    /// 是否真向 `w` 写出过文本（`run_print_mode` 据此补末尾换行）。
    written: bool,
}

impl PrintBuffer {
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
    }

    /// 作废本次尝试已累计的正文（重放会重新累计）。
    fn discard(&mut self) {
        self.text.clear();
    }

    /// 回合正常结束：一次性写出并标记「写过」。空缓冲不产生任何 `write` 调用。
    fn commit(&mut self, w: &mut impl Write) -> io::Result<()> {
        if self.text.is_empty() {
            return Ok(());
        }
        w.write_all(self.text.as_bytes())?;
        self.written = true;
        Ok(())
    }
}

/// 终局事件：消费循环的退出条件。
fn is_terminal(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::RunFinished { .. } | AgentEvent::RunFailed { .. }
    )
}

// debug 日志接线：关闭时调用方持有 `None`（`open_enabled` 早退）；打开时本处只把事件翻成记录，写盘与排队都在独立 writer 线程。

/// 消费侧持有的 debug 上下文：会话在运行期可变（TUI 的 `/new` / `/resume`），故 id 由调用方随时刷新后传入。
pub(crate) struct DebugTap<'a> {
    pub sink: &'a mut DebugSink,
    pub session_id: &'a str,
}

/// 从 `Option<&mut DebugSink>` 重新借出 sink：`if let Some(sink) = debug` 会移动整个 `Option`、后续无法再用。
fn reborrow_sink<'a, 'b>(debug: &'a mut Option<&'b mut DebugSink>) -> Option<&'a mut DebugSink>
where
    'b: 'a,
{
    debug.as_mut().map(|sink| &mut **sink)
}

/// 一次性的回合边界记忆注入（`-p` / `--json`）：判据与 TUI 的 `app_loop` 逐字同源，否则同一任务在两条入口看到不同上下文。
async fn inject_memory_if_needed(
    wiring: &mut Wiring,
    store: Option<&ys_tools_memory::MemoryStore>,
) -> Result<(), SessionError> {
    let Some(store) = store else {
        return Ok(());
    };
    let block = store.index_block();
    if !crate::memory_inject::should_inject(store.index_hash(), &block, wiring.session_messages()) {
        return Ok(());
    }
    wiring
        .append_message(ys_core::Message {
            role: ys_core::Role::Harness,
            content: vec![ys_core::ContentBlock::Text {
                text: crate::memory_inject::injection_text(&block),
            }],
        })
        .await
}

/// unix 毫秒（`DebugSink::begin_run` 的原点参数）。
pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 回合输入的字节数（仅正文块）：`Image` 块只计路径长度、不计图片字节，非正文块计 0。
pub(crate) fn message_bytes(message: &ys_core::Message) -> usize {
    message
        .content
        .iter()
        .map(|block| match block {
            ys_core::ContentBlock::Text { text } => text.len(),
            ys_core::ContentBlock::Image { path, .. } => path.len(),
            _ => 0,
        })
        .sum()
}

/// 记录一条 debug 事件（统一构造 [`DebugIds`]）。
pub(crate) fn debug_record(
    sink: &mut DebugSink,
    session_id: &str,
    ev: &'static str,
    turn: Option<u32>,
    round: Option<u32>,
    fields: Map<String, Value>,
) {
    sink.record(
        ev,
        DebugIds {
            session_id,
            turn,
            round,
            tool_call_id: None,
        },
        fields,
    );
}

/// 与 [`record_boundary`] 同形，但走可克隆句柄（回合执行侧并发写记录用）。
fn record_boundary_handle(
    handle: &debug_log::DebugHandle,
    session_id: &str,
    turn: Option<u32>,
    phase: &str,
    kind: &str,
    origin: Option<&str>,
) {
    let mut fields = Map::new();
    fields.insert("phase".into(), json!(phase));
    fields.insert("kind".into(), json!(kind));
    if let Some(origin) = origin {
        fields.insert("origin".into(), json!(origin));
    }
    handle.record(
        "boundary",
        debug_log::DebugIds {
            session_id,
            turn,
            round: None,
            tool_call_id: None,
        },
        fields,
    );
}

/// 两条路径（`observe` / `observe_debug`）的文本行逐字节相同 —— 分流只影响 debug 文件，不影响既有日志。
pub(crate) fn emit_observation(
    sink: &mut DebugSink,
    session_id: &str,
    turn: Option<u32>,
    observation: round_clock::RoundObservation,
    log_path: Option<&Path>,
) {
    let round_clock::RoundObservation { lines, records } = observation;
    for line in lines {
        log_line(log_path, &line);
    }
    for record in records {
        let DebugRecord {
            ev,
            round,
            tool_call_id,
            fields,
        } = record;
        sink.record(
            ev,
            DebugIds {
                session_id,
                turn,
                round,
                tool_call_id: tool_call_id.as_deref(),
            },
            fields,
        );
    }
}

/// 观察一条事件：debug 开走富化路径，关走既有只读路径。
pub(crate) fn observe_event(
    debug: Option<&mut DebugSink>,
    clock: &mut RoundClock,
    env: &Envelope,
    session_id: &str,
    log_path: Option<&Path>,
) {
    match debug {
        Some(sink) => {
            let observation = clock.observe_debug(env, Instant::now());
            emit_observation(sink, session_id, Some(env.turn), observation, log_path);
            record_special_event(sink, session_id, env);
        }
        None => {
            for line in clock.observe(env, Instant::now()) {
                log_line(log_path, &line);
            }
        }
    }
}

/// 落一行诊断日志到装配期冻结的路径：路径不可得时静默跳过，**不**回退到环境变量（否则谁现改环境、日志就落进谁家）。
pub(crate) fn log_line(log_path: Option<&Path>, line: &str) {
    if let Some(path) = log_path {
        logging::log_to(path, line);
    }
}

/// 把压缩 / 截断 / 流式作废这类低频高影响事件翻成 debug 记录；增量事件不在此列（只记段、不记增量，长回答不会撑爆文件）。
fn special_event_record(env: &Envelope) -> Option<DebugRecord> {
    let mut fields = Map::new();
    let ev = match &env.event {
        AgentEvent::ContextCompacted {
            estimated_tokens_before,
            estimated_tokens_after,
            summarized,
            kept,
        } => {
            fields.insert(
                "estimated_tokens_before".into(),
                json!(estimated_tokens_before),
            );
            fields.insert(
                "estimated_tokens_after".into(),
                json!(estimated_tokens_after),
            );
            fields.insert(
                "estimated_delta".into(),
                json!(
                    (*estimated_tokens_before as i64)
                        .saturating_sub(*estimated_tokens_after as i64)
                ),
            );
            fields.insert("summarized".into(), json!(summarized));
            fields.insert("kept".into(), json!(kept));
            "context_compacted"
        }
        AgentEvent::ContextCompactionFailed { reason } => {
            fields.insert("reason".into(), json!(reason));
            "context_compaction_failed"
        }
        AgentEvent::ResponseTruncated { dropped_tool_calls } => {
            fields.insert("dropped_tool_calls".into(), json!(dropped_tool_calls));
            "response_truncated"
        }
        // 整次模型尝试被丢弃后重发：屏上那半句作废、会重画一遍。
        AgentEvent::ModelStreamDiscarded { reason } => {
            fields.insert("reason".into(), json!(clip_reason(reason)));
            "model_stream_discarded"
        }
        _ => return None,
    };
    Some(DebugRecord {
        ev,
        round: None,
        tool_call_id: None,
        fields,
    })
}

/// 作废原因的可记录形式：压掉内嵌控制字符（保证一行一条 JSON 可读），再按字符截到 [`DISCARD_REASON_MAX_CHARS`]。
fn clip_reason(reason: &str) -> String {
    let flat: String = reason
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    let mut out: String = flat.chars().take(DISCARD_REASON_MAX_CHARS).collect();
    if flat.chars().count() > DISCARD_REASON_MAX_CHARS {
        out.push('…');
    }
    out
}

/// 作废原因在 debug 记录里的字符上界。
const DISCARD_REASON_MAX_CHARS: usize = 200;

fn record_special_event(sink: &mut DebugSink, session_id: &str, env: &Envelope) {
    if let Some(record) = special_event_record(env) {
        sink.record(
            record.ev,
            DebugIds {
                session_id,
                turn: Some(env.turn),
                round: record.round,
                tool_call_id: None,
            },
            record.fields,
        );
    }
}

/// `api_base` 只留 **scheme + host**：路径 / query 可能含租户信息。
fn api_origin(base: &str) -> String {
    let (scheme, rest) = match base.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, base),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    match scheme {
        Some(scheme) => format!("{scheme}://{authority}"),
        None => authority.to_string(),
    }
}

/// `run_start` 的字段：一次运行的环境事实（只记名字，不记值）。
pub(crate) fn run_start_fields(
    config: &config::Config,
    session_path: Option<&Path>,
    tools: &[(String, usize)],
) -> Map<String, Value> {
    let limits = resolve_limits(config);
    let tools: Vec<Value> = tools
        .iter()
        .map(|(name, spec_bytes)| json!({"name": name, "spec_bytes": spec_bytes}))
        .collect();
    // 配置面已迁 `config.toml`（无 `YUSHAN_*` 配置项）；字段恒空但保留以维持 schema 兼容。
    let env_names: Vec<String> = Vec::new();

    let mut fields = Map::new();
    fields.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
    fields.insert("pid".into(), json!(std::process::id()));
    fields.insert("os".into(), json!(std::env::consts::OS));
    fields.insert("arch".into(), json!(std::env::consts::ARCH));
    fields.insert("cwd".into(), json!(config.cwd.display().to_string()));
    fields.insert(
        "session_file".into(),
        match session_path {
            Some(path) => json!(path.display().to_string()),
            None => Value::Null,
        },
    );
    fields.insert(
        "gen_ai.system".into(),
        json!(config.provider.as_deref().unwrap_or("custom")),
    );
    let model_name = config.effective_model();
    fields.insert("gen_ai.request.model".into(), json!(model_name));
    // 记录的是 wire 值（模型代际门控与方言折叠之后），非原始配置值；不含会话内 `/effort` 覆盖。
    let wire_reasoning_effort = reasoning_effort_for(
        &config.current_compat(),
        &model_name,
        config.reasoning_effort(),
    );
    fields.insert(
        "gen_ai.request.reasoning_effort".into(),
        wire_reasoning_effort
            .map(|effort| json!(effort))
            .unwrap_or(Value::Null),
    );
    fields.insert(
        "api_base".into(),
        match config.api_base.as_deref() {
            Some(base) => json!(api_origin(base)),
            None => Value::Null,
        },
    );
    fields.insert(
        "limits".into(),
        json!({
            "max_rounds": limits.max_rounds,
            "wall_clock_ms": config.max_turn_duration().as_millis() as u64,
            // 原字段名保留（既有日志消费方按它读**声明值**）；新增 effective 并列。
            "context_window": config.context_window(),
            "context_window_effective": limits.context_window,
        }),
    );
    fields.insert("tools".into(), Value::Array(tools));
    fields.insert(
        "skills".into(),
        json!({
            "count": config.skills.len(),
            "budget": skills::Budget::default().total_bytes,
        }),
    );
    fields.insert("env_names".into(), json!(env_names));
    fields.insert("semconv".into(), json!(SEMCONV_VERSION));
    fields
}

/// 写一条 `run_start`（初次启动、TUI 的 `/new` / `/resume` 共用）。
pub(crate) fn emit_run_start(
    sink: &mut DebugSink,
    config: &config::Config,
    session_path: Option<&Path>,
    session_id: &str,
    tools: &[(String, usize)],
) {
    let fields = run_start_fields(config, session_path, tools);
    debug_record(sink, session_id, "run_start", None, None, fields);
}

/// `empty_output`：回合以无可见产出收场 —— 靠它区分「模型只想不说」与「端点退化」；不记它就只能猜。
pub(crate) fn record_empty_output(sink: &mut DebugSink, session_id: &str, turn: u32, rounds: u32) {
    let mut fields = Map::new();
    fields.insert("rounds".into(), json!(rounds));
    debug_record(sink, session_id, "empty_output", Some(turn), None, fields);
}

/// `turn_start`：输入规模与回合预算。
pub(crate) fn record_turn_start(
    sink: &mut DebugSink,
    session_id: &str,
    turn: u32,
    input_bytes: usize,
    budget: Duration,
) {
    let mut fields = Map::new();
    fields.insert("input_bytes".into(), json!(input_bytes));
    fields.insert("budget_ms".into(), json!(budget.as_millis() as u64));
    debug_record(sink, session_id, "turn_start", Some(turn), None, fields);
}

/// `turn_end`：轮数、耗时与回合末缓存读数（读不到时写 `null`，不伪造成 0）。
pub(crate) fn record_turn_end(
    sink: &mut DebugSink,
    session_id: &str,
    turn: u32,
    rounds: u32,
    elapsed: Duration,
    budget_remaining: Duration,
    cache: Option<(u32, u32)>,
) {
    let mut fields = Map::new();
    fields.insert("rounds".into(), json!(rounds));
    fields.insert("elapsed_ms".into(), json!(elapsed.as_millis() as u64));
    fields.insert(
        "budget_remaining_ms".into(),
        json!(budget_remaining.as_millis() as u64),
    );
    fields.insert("cache_hit".into(), json!(cache.map(|(hit, _)| hit)));
    fields.insert("cache_miss".into(), json!(cache.map(|(_, miss)| miss)));
    debug_record(sink, session_id, "turn_end", Some(turn), None, fields);
}

/// `run_reading`：`line` 是既有格式契约与结构化字段的唯一来源（同一行反解，不会出现两套口径）。
pub(crate) fn record_run_reading(sink: &mut DebugSink, session_id: &str, turn: u32, line: &str) {
    let fields = parse_reading_fields(line);
    record_run_reading_fields(sink, session_id, turn, line, &fields);
}

/// 写 `run_reading` 的结构化字段：数字另以顶层字段落盘，供离线分析直接读取而不必 grep 文本。
pub(crate) fn record_run_reading_fields(
    sink: &mut DebugSink,
    session_id: &str,
    turn: u32,
    line: &str,
    fields: &[(&'static str, u128)],
) {
    let mut map = Map::new();
    map.insert("line".into(), json!(line));
    for &(key, value) in fields {
        map.insert(key.into(), json!(value));
    }
    debug_record(sink, session_id, "run_reading", Some(turn), None, map);
}

/// 从读数行反解数字字段（只认 `key=数字` 的精确形态，避免 `tools` 误中 `tools_ms` 一类前缀）。
fn parse_reading_fields(line: &str) -> Vec<(&'static str, u128)> {
    const KEYS: [&str; 8] = [
        "turn",
        "rounds",
        "tools",
        "tpr_x100",
        "ttft_ms",
        "gen_ms",
        "tools_ms",
        "input_med",
    ];
    KEYS.iter()
        .filter_map(|key| reading_field(line, key).map(|value| (*key, value)))
        .collect()
}

/// 取 `key=<数字>` 的值；键不存在或后面不是数字时返回 `None`。
fn reading_field(line: &str, key: &str) -> Option<u128> {
    let pattern = format!("{key}=");
    let start = line.find(&pattern)? + pattern.len();
    let rest = &line[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse().ok()
}

/// `boundary` 记录：`phase` ∈ `enqueued` / `observed`，`kind` ∈ `abort` / `steer`。
pub(crate) fn record_boundary(
    sink: &mut DebugSink,
    session_id: &str,
    turn: Option<u32>,
    phase: &str,
    kind: &str,
    origin: Option<&str>,
) {
    let mut fields = Map::new();
    fields.insert("phase".into(), json!(phase));
    fields.insert("kind".into(), json!(kind));
    if let Some(origin) = origin {
        fields.insert("origin".into(), json!(origin));
    }
    debug_record(sink, session_id, "boundary", turn, None, fields);
}

/// [`consume_events`] 的产物：读数行只经 `record_run_reading_fields` 落 debug JSONL，既不进 stdout 也不进 stderr。
#[derive(Debug)]
struct ConsumeOutcome {
    rounds: u32,
    /// 消费循环看到终局事件才退出；`false` = 信道提前关闭 ⇒ 输出不完整，调用方**必须**当异常处理。
    terminal: bool,
    #[cfg_attr(not(test), allow(dead_code))]
    reading: String,
    /// 与 `reading` 同源的数字字段（见 [`RoundClock::summary_fields`]）。
    #[cfg_attr(not(test), allow(dead_code))]
    reading_fields: Vec<(&'static str, u128)>,
}

/// 消费事件流直到**终局事件**：sender 在 Agent 里、不 drop 就不会关信道，等关闭必死锁。
async fn consume_events<W, F>(
    rx: &mut mpsc::Receiver<Envelope>,
    mut w: W,
    mut on_event: F,
    mut debug: Option<DebugTap<'_>>,
    turn: u32,
    log_path: Option<&Path>,
) -> io::Result<ConsumeOutcome>
where
    W: Write,
    F: FnMut(&mut W, &Envelope) -> io::Result<()>,
{
    // 逐轮读数与 TUI 落同一套行（时钟建在消费者里，因两条入口的消费点不同）。
    let args_mode = debug
        .as_ref()
        .map(|tap| tap.sink.args_mode())
        .unwrap_or(ArgsMode::Head);
    let mut clock = RoundClock::new(args_mode);
    // 轮数取事件流：失败路径没有 `RunResult`，事件流是两条路径唯一共有来源。
    let mut observed_rounds: u32 = 0;
    while let Some(env) = rx.recv().await {
        if matches!(env.event, AgentEvent::RoundStarted { .. }) {
            observed_rounds = observed_rounds.saturating_add(1);
        }
        match debug.as_mut() {
            Some(tap) => {
                let observation = clock.observe_debug(&env, Instant::now());
                emit_observation(
                    tap.sink,
                    tap.session_id,
                    Some(env.turn),
                    observation,
                    log_path,
                );
                record_special_event(tap.sink, tap.session_id, &env);
            }
            None => {
                for line in clock.observe(&env, Instant::now()) {
                    log_line(log_path, &line);
                }
            }
        }
        // `RoundUsage` 等服务所有消费者：**原样**交给 `on_event`（`--json` 序列化它）。
        on_event(&mut w, &env)?;
        w.flush()?;
        if is_terminal(&env.event) {
            // 兜底：终局事件没能关闭某轮（理论上不会）时仍落一行。
            for line in clock.take_lines() {
                log_line(log_path, &line);
            }
            return Ok(ConsumeOutcome {
                rounds: observed_rounds,
                terminal: true,
                reading: clock.summary_line(turn),
                reading_fields: clock.summary_fields(turn),
            });
        }
    }
    for line in clock.take_lines() {
        log_line(log_path, &line);
    }
    // 未见到终局事件 ⇒ 事件流被截断；仍正常返回，但 `terminal` 必须带出去，否则调用方会把半截结果当完整结果。
    w.flush()?;
    Ok(ConsumeOutcome {
        rounds: observed_rounds,
        terminal: false,
        reading: clock.summary_line(turn),
        reading_fields: clock.summary_fields(turn),
    })
}

/// 组装无状态 agent：会话 / 事件出口 / 模型经端口传入，工具表与 `limits` 必须由调用方装配后传入否则无法被测住。
#[cfg(test)]
pub(crate) fn build_agent(
    system_prompt: String,
    workspace: PathBuf,
    tools: Vec<Box<dyn Tool>>,
    limits: ys_component::RunLimits,
) -> Result<Agent, BuildError> {
    build_agent_with_loop(system_prompt, workspace, tools, limits, None)
}

/// 同 [`build_agent`]，但接受 `agent-loop` 服务产出的工厂；`None` ⇒ 不调 setter，`AgentBuilder` 回落 `BasicLoop`。
pub(crate) fn build_agent_with_loop(
    system_prompt: String,
    workspace: PathBuf,
    tools: Vec<Box<dyn Tool>>,
    limits: ys_component::RunLimits,
    loop_factory: Option<std::sync::Arc<dyn crate::agent_loop_service::AgentLoopFactory>>,
) -> Result<Agent, BuildError> {
    let mut builder = AgentBuilder::new()
        .tools(tools)
        .system_prompt(system_prompt)
        .working_dir(workspace.clone(), workspace)
        .approval(ys_tool::AutoApprove)
        .limits(limits);
    if let Some(factory) = loop_factory {
        builder = builder.agent_loop(BoxedLoop(factory.build()));
    }
    builder.build()
}

/// `Box<dyn AgentLoop>` 的薄包装（`AgentBuilder::agent_loop` 收 `impl AgentLoop + 'static`）。
struct BoxedLoop(Box<dyn ys_loop::AgentLoop>);

#[async_trait::async_trait]
impl ys_loop::AgentLoop for BoxedLoop {
    async fn run_turn(
        &self,
        input: ys_loop::AgentInput,
        ctx: &mut ys_component::RuntimeContext<'_>,
    ) -> Result<ys_loop::RunResult, ys_loop::LoopError> {
        self.0.run_turn(input, ctx).await
    }
}

/// 从 [`Config`] 解析执行限制：必须在 provider/model 恢复**之后**调（`context_window()` 按 `config.model` 查表，`RunLimits` 是 `#[non_exhaustive]`，只能 `default()` + 字段赋值）。
fn resolve_limits(config: &config::Config) -> ys_component::RunLimits {
    let mut limits = ys_component::RunLimits::default();
    // 压缩与回合预算一律用有效窗口（`min(声明, context_cap_tokens)`），声明窗口只用于展示。
    limits.context_window = config.effective_context_window();
    limits.compaction = config.compact_policy();
    limits.max_rounds = config.max_rounds();
    // 回合级工具结果预算取有效窗口的 1/4；`0` 会关闭闸门，故必须显式设非零。
    limits.max_turn_tool_result_tokens = config.effective_context_window() / 4;
    // A4 / A6 的应用默认值：库面默认 0（关闭）⇒ 老调用方逐字节不变；app 侧走配置的 12 / 60。
    // A4 / A6 / 重复批的应用默认值：库面默认 0（关闭）⇒ 老调用方逐字节不变；app 侧走配置的 12 / 60 / 3。
    limits.batch_nudge_at_tool_calls = config.batch_nudge_at_tool_calls();
    limits.soft_round_advice_at = config.soft_round_advice_at();
    limits.repeat_nudge_at = config.repeat_nudge_at();
    // 流中断重试：适配器因已吐 delta 拒绝重试，但循环层能发 `ModelStreamDiscarded` 让消费端丢弃本轮增量再重发同一请求（失败分支不 append ⇒ 会话幂等）。
    limits.stream_interrupt_retries = config.stream_interrupt_retries();
    limits
}

/// 本次请求实际要发的 `reasoning_effort`：`None` = 整个字段不序列化（provider 不认或该代际不接受）。
fn reasoning_effort_for(
    compat: &ys_model_openai_compat::compat::ProviderCompat,
    model: &str,
    configured: Option<&str>,
) -> Option<String> {
    compat.effort_for(model, configured)
}

/// 每轮固定开销的 token 估算：system prompt + 工具表 JSON spec；估算器复用 `ys_loop::token`，失败时按空串计（宁可低估，也不要让启动失败）。
pub(crate) fn fixed_prompt_tokens(system_prompt: &str, specs: &[ys_tool::ToolSpec]) -> usize {
    ys_loop::token::estimate_text_tokens(system_prompt)
        + ys_loop::token::estimate_text_tokens(&serde_json::to_string(specs).unwrap_or_default())
}

/// R5：固定开销已不小于压缩触发点 ⇒ 压缩即便触发也帮不上，给一条可操作的启动期提示（调大窗口 / 减少 skill），只诊断、不改变 `trigger_at` 语义。
fn fixed_cost_note(limits: &ys_component::RunLimits) -> Option<String> {
    let trigger = limits.compaction.trigger_at(limits.context_window);
    if limits.fixed_prompt_tokens < trigger {
        return None;
    }
    Some(format!(
        "[yushan] 每轮固定开销（system prompt + 工具表）≈ {} token，已达压缩触发点 {} token \
         （有效 context_window = {}）—— 压缩无从下手，长会话会直接撞窗口。请调大 context_window / \
         context_cap_tokens、或给部分 skill 标 `disable-model-invocation` 以减少 skill 目录。",
        limits.fixed_prompt_tokens, trigger, limits.context_window
    ))
}

/// 自定义 prompt（`.yushan/SYSTEM.md`）命中时的代价说明：`build_system_prompt` 短路后 skill 目录段不会注入，但不该静默。
fn custom_prompt_note(cwd: &std::path::Path, skill_count: usize) -> Option<String> {
    if skill_count == 0 || !prompt::has_custom_prompt(cwd) {
        return None;
    }
    Some(format!(
        "[yushan] 检测到自定义 SYSTEM.md —— 已发现 {skill_count} 个 skill，但 skill 目录\
         **未**注入系统提示（自定义提示词逐字生效），模型无法自主发现它们；`/skill-name` \
         仍可用（不依赖系统提示）。"
    ))
}

/// 汇总启动期提示为一条（多行）、绝不互相覆盖：TUI 下它是 `Outbound::Output` 第一条，`-p` / `--json` 下是 stderr 若干行（绝不能混进 stdout）。
fn startup_hints(
    tool_hint: Option<String>,
    skill_diags: &[String],
    role_diags: &[String],
    custom_prompt: Option<String>,
    fixed_cost: Option<String>,
    memory_hint: Option<String>,
    cwd: &std::path::Path,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    parts.extend(tool_hint);
    parts.extend(crate::prompt::project_context_diags(cwd));
    parts.extend(skill_diags.iter().cloned());
    parts.extend(role_diags.iter().cloned());
    parts.extend(custom_prompt);
    parts.extend(fixed_cost);
    parts.extend(memory_hint);
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// 把一条提示**前置**到既有启动期提示，**不覆盖**（`None` 原样返回）。
fn prepend_hint(hint: Option<String>, note: Option<String>) -> Option<String> {
    let Some(note) = note else {
        return hint;
    };
    Some(match hint {
        Some(h) => format!("{note}\n{h}"),
        None => note,
    })
}

/// 把建树告知（`worktree create` 成功）并入启动期提示并放在最前（不覆盖既有提示）。
fn with_worktree_note(hint: Option<String>, note: Option<String>) -> Option<String> {
    prepend_hint(hint, note)
}

/// 把「模型目录拉不到、已以无模型状态启动」放在启动期提示最前 —— 没有模型时这是用户最需要看到的一条。
fn with_catalog_hint(hint: Option<String>, note: Option<String>) -> Option<String> {
    prepend_hint(hint, note)
}

/// `worktree create` 成功的告知行；与退出行 [`worktree_exit_line`] 同一格式，便于脚本与测试识别。
fn worktree_created_note(entry: &worktree::Entry) -> String {
    let mut note = format!(
        "{}\n路径：{}",
        worktree_exit_line(&entry.name),
        entry.path.display()
    );
    if let Some(branch) = &entry.branch {
        note.push_str(&format!("\n分支：{branch}（未合并）"));
    }
    note
}

/// 能否起 TUI：stdin 与 stdout 都是终端（管道 stdio 下 `enable_raw_mode()` 必然失败）。
fn tui_available() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// 收尾提示（`session: <id>` / `worktree: <name>`）该不该落 stderr：口径是「stdout / stdin 是不是终端」，不是「哪个模式」，且不要求 stdin。
fn stderr_is_human_facing() -> bool {
    io::stdout().is_terminal()
}

/// 把一次性修复摘要追加到启动期提示末尾；调用点必须在 `SessionResumed` 回放之后投递，否则 UI 回放清屏会把它吃掉。
fn with_session_recovery_hint(
    hint: Option<String>,
    recovery: Option<ys_session::SessionRecovery>,
) -> Option<String> {
    let Some(recovery) = recovery else {
        return hint;
    };
    let notice = capabilities::session_recovery_notice(recovery);
    Some(match hint {
        Some(h) => format!("{h}\n{notice}"),
        None => notice,
    })
}

/// `-p` / `--json` 的 task 展开：与 TUI 的 `Request::Prompt` 走同一套 `skills::expand_invocation`，三模式行为一致。
fn expand_task(task: String, skill_entries: &[skills::SkillEntry]) -> String {
    skills::expand_invocation(&task, skill_entries).unwrap_or(task)
}

/// `-p` / `--json`：标题素材取 skill 展开**之前**的原文，顺序反了会把 `<skill …>` 信封当成标题。
fn raw_and_expanded_task(task: String, skills: &[skills::SkillEntry]) -> (String, String) {
    let raw = task.clone();
    (raw, expand_task(task, skills))
}

/// 由 meta 播种回合统计（resume 后状态行的累计不归零；`Envelope.turn` 仍从 1 起）。
pub(crate) fn seed_stats(wiring: &Wiring) -> status::TurnStats {
    let mut stats = status::TurnStats::default();
    if let Some(m) = wiring.meta() {
        stats.total_input_tokens = m.input_tokens;
        stats.total_output_tokens = m.output_tokens;
        stats.turn_count = m.turns;
    }
    stats
}

/// 回合末写穿会话 meta：`provider` / `model` / `thinking` 仅 `Some` 时写（无条件写会清空 `/login` 落下的 provider），`title` / `cwd` 仅首次写，`cwd` 一旦写入不再变（会话归属目录）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finalize_turn_meta(
    wiring: &mut Wiring,
    raw_user_text: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
    thinking_visible: Option<bool>,
    effort: Option<Option<EffortLevel>>,
    agent: Option<Option<&str>>,
    workspace: Option<&Path>,
    cwd: Option<&Path>,
    stats: &status::TurnStats,
) -> Result<(), SessionError> {
    let title = raw_user_text
        .map(sessions::derive_stored_title)
        .filter(|t| !t.is_empty());
    wiring
        .update_meta(|meta| {
            if meta.title.is_none()
                && let Some(t) = title
            {
                meta.title = Some(t);
            }
            if let Some(p) = provider {
                meta.provider = Some(p.to_owned());
            }
            if let Some(m) = model {
                meta.model = Some(m.to_owned());
            }
            if let Some(tv) = thinking_visible {
                meta.thinking_visible = tv;
            }
            if let Some(e) = effort {
                meta.effort = e;
            }
            // 三态：`Some(Some(n))` 写 / `Some(None)` 清 / `None` 不动（照 effort）。
            match agent {
                Some(Some(n)) => meta.agent = Some(n.to_owned()),
                Some(None) => meta.agent = None,
                None => {}
            }
            if let Some(w) = workspace {
                meta.workspace = Some(w.to_path_buf());
            }
            if meta.cwd.is_none()
                && let Some(c) = cwd
            {
                meta.cwd = Some(c.to_path_buf());
            }
            meta.input_tokens = stats.total_input_tokens;
            meta.output_tokens = stats.total_output_tokens;
            meta.turns = stats.turn_count;
        })
        .await
}

/// 会话文件 stem（`session: <id>` 提示用）。
fn session_id_of(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string)
}

/// 退出时的会话提示行 `session: <id>`：只在会话文件已落盘（新会话惰性落盘）且面向人的终端时打，且恒走 stderr。
fn session_exit_line(path: Option<&Path>) -> Option<String> {
    exit_line_for(path, stderr_is_human_facing())
}

/// [`session_exit_line`] 的可测内核：把「有没有文件」与「要不要吐给人」分成两条闸。
fn exit_line_for(path: Option<&Path>, human_facing: bool) -> Option<String> {
    if !human_facing {
        return None;
    }
    let path = path.filter(|p| p.is_file())?;
    Some(format!("session: {}", session_id_of(path)?))
}

/// 退出时的工作树提示行 `worktree: <name>`（同落 stderr）：名字取自 [`app_loop::WorktreeHandle`]，因工作区运行期可变。
fn worktree_exit_line(name: &str) -> String {
    format!("worktree: {name}")
}

/// 两路径是否指向同一目录：能 canonicalize 就按规范化结果比，否则按字面比（字面可能差在符号链接 / `..` 上）。
pub(crate) fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    norm(a) == norm(b)
}

/// 抓取落盘文件的保留时长（只对 Primary 档生效）：7 天足够跨会话 `grep` 回看又不会无限堆积。
const FETCHED_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// 启动期清理抓取落盘目录（只对可清理档，best-effort 静默）：必须由 `main` 显式调 —— 放进 `build_tools` / `WebConfig::from_env` 会让测试删掉用户真实数据；`Override` 档只写不删。
fn sweep_fetched(web: &WebConfig, max_age: Duration) {
    let fetched = web.fetched();
    if !fetched.is_cleanable() {
        return;
    }
    let Some(dir) = fetched.path() else {
        return;
    };
    let _ = ys_tools_web::sweep(dir, max_age);
}

/// 后台命令落盘目录里旧会话目录的保留时长（7 天，与抓取落盘同档）：后台输出是会话级产物，留几天只为同机排查。
const BG_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// 启动期清扫后台命令落盘根目录（只删超龄文件，best-effort 静默）：无条件清空会删掉同机另一实例**在跑**命令的输出，故同 `sweep_fetched` 只清超龄的。
fn sweep_bg_root(root: &Path, max_age: Duration) {
    let Some(cutoff) = SystemTime::now().checked_sub(max_age) else {
        return;
    };
    let Ok(sessions) = std::fs::read_dir(root) else {
        return;
    };
    for session in sessions.flatten() {
        let dir = session.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in files.flatten() {
            let Ok(meta) = file.metadata() else {
                continue;
            };
            let Ok(mtime) = meta.modified() else {
                continue;
            };
            if mtime < cutoff {
                let _ = std::fs::remove_file(file.path());
            }
        }
        // 清空的会话目录一并删掉（不留空壳）。
        if std::fs::read_dir(&dir)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false)
        {
            let _ = std::fs::remove_dir(&dir);
        }
    }
}

/// 起屏前解析 `--resume`：`None` = 默认新会话；空列表按新会话处理（stderr 提示，不报错）。
fn resolve_resume(
    resume: &Resume,
    dir: &Path,
) -> (Option<PathBuf>, Option<ys_session::SessionMeta>) {
    let path = match resume {
        Resume::New => None,
        Resume::Id(id) => {
            if id.is_empty() {
                eprintln!("--resume 需要一个会话 id（例如 --resume 2026-10-07-abc）");
                exit_with_debug(&mut None, 1);
            }
            match sessions::resolve(dir, id) {
                Ok(p) => Some(p),
                Err(e) => {
                    eprintln!("{e}");
                    exit_with_debug(&mut None, 1);
                }
            }
        }
        Resume::Pick => {
            let entries = sessions::list(dir);
            if entries.is_empty() {
                eprintln!("没有可恢复的会话");
                None
            } else {
                match sessions::pick(&entries) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        eprintln!("{e}");
                        exit_with_debug(&mut None, 1);
                    }
                }
            }
        }
    };
    let meta = path.as_deref().and_then(sessions::read_meta);
    (path, meta)
}

/// 模型选择的纯解析结果：调用方决定何时写回 `Config`（启动期立即写；运行期 `/resume` 在提交步写）。
pub(crate) struct ModelChoice {
    pub provider: Option<String>,
    pub api_base: String,
    pub api_key: String,
    pub model: String,
    /// `true` = 档 1「原样保留」：调用方**不得**把 `model` 写回模型格（否则会把角色模型/空串固化）。
    pub preserve: bool,
}

/// 按优先级链纯解析模型四字段（不写 `cfg`）：`cfg` 已带完整凭证 > `meta`（provider 须有凭证）> `state` last-active > 第一个有凭证的 provider；某档无凭证即降级而非失败。
pub(crate) fn resolve_model_from_meta(
    cfg: &config::Config,
    meta: Option<&ys_session::SessionMeta>,
    state: Option<&state::AppState>,
) -> Option<ModelChoice> {
    // 档 1：`cfg` 已带完整凭证（`api_base` + `api_key`）—— 原样保留；模型名取**生效格**，`Config.model` 只是启动期默认。
    if cfg.is_configured() {
        return Some(ModelChoice {
            provider: cfg.provider.clone(),
            api_base: cfg.api_base.clone().unwrap_or_default(),
            api_key: cfg.api_key.clone().unwrap_or_default(),
            model: cfg.effective_model(),
            preserve: true,
        });
    }

    // 档 2：resume meta（provider 须有 auth entry；不看是否为已知 provider）。
    if let Some(provider) = meta.and_then(|m| m.provider.as_deref())
        && let Some(entry) = cfg.registry.auth_for(provider)
    {
        let model = meta
            .and_then(|m| m.model.clone())
            .unwrap_or_else(|| entry.model.clone());
        return Some(ModelChoice {
            provider: Some(provider.to_string()),
            api_base: entry.api_base.clone(),
            api_key: entry.api_key.clone(),
            model,
            preserve: false,
        });
    }

    // 档 3：state.toml 的 last-active（provider 须为已知 provider 且有凭证）。
    if let Some(state) = state
        && let Some(recovered) = state
            .last_active_provider
            .as_deref()
            .and_then(|name| cfg.registry.find_provider(name))
            .zip(
                state
                    .last_active_provider
                    .as_deref()
                    .and_then(|name| cfg.registry.auth_for(name)),
            )
    {
        let (provider, entry) = recovered;
        let model = state
            .last_active_model
            .clone()
            .unwrap_or_else(|| entry.model.clone());
        return Some(ModelChoice {
            provider: Some(provider.name.clone()),
            api_base: entry.api_base.clone(),
            api_key: entry.api_key.clone(),
            model,
            preserve: false,
        });
    }

    // 档 4：第一个存有凭证的内置 provider。
    for provider in cfg.registry.providers() {
        if let Some(entry) = cfg.registry.auth_for(&provider.name) {
            return Some(ModelChoice {
                provider: Some(provider.name.clone()),
                api_base: entry.api_base.clone(),
                api_key: entry.api_key.clone(),
                model: entry.model.clone(),
                preserve: false,
            });
        }
    }

    None
}

/// 把启动期解析结果写回 `Config`：档 1 只补凭证、不写模型格；其余档落 `user_model`，**空名不落**（`Some("")` 会永久压过目录采用器写的 `Config.model`）。
pub(crate) fn apply_model_choice(config: &mut config::Config, choice: ModelChoice) {
    config.provider = choice.provider;
    config.api_base = Some(choice.api_base);
    config.api_key = Some(choice.api_key);
    if !choice.preserve && !choice.model.is_empty() {
        config.user_model = Some(choice.model);
    }
}

/// 按会话 meta 恢复思考档位：**必须在 model factory 注册与首次 `build_model()` 之前** —— factory 在构建实例时读 `cfg.effort`。
pub(crate) fn restore_effort_from_meta(
    cfg: &mut config::Config,
    meta: Option<&ys_session::SessionMeta>,
) {
    cfg.effort = meta.and_then(|m| m.effort);
}

/// 起屏前拉不到模型目录时的统一说法：**点名要求**（不再有内置默认名）。
fn catalog_unavailable(base: &str, reason: &str) -> String {
    format!(
        "无法从 {base} 读取模型目录（{reason}）；模型名不再有内置默认值 —— \
         请用 `--model <name>` 指定，或在 TUI 里用 `/model <provider>/<name>` 指定"
    )
}

/// 目录拉取失败的分流：交互式降级为启动期提示（否则用户没有 `/login` / `/model` 的修复入口），一次性直接硬失败。
fn catalog_failure(base: &str, reason: &str, interactive: bool) -> Result<Option<String>, String> {
    if interactive {
        Ok(Some(format!(
            "无法从 {base} 读取模型目录（{reason}）；已以无模型状态启动 —— \
             用 `/login` 重新登录，或用 `/model <provider>/<name>` 指定模型"
        )))
    } else {
        Err(catalog_unavailable(base, reason))
    }
}

/// 把目录第一条当起始模型并并入 registry 目录缓存（`/model` 候选与 `context_window_for` 的目录级立刻可用）；空目录 ⇒ `Err`，**不猜**。
fn adopt_first_catalog_model(
    config: &mut config::Config,
    base: &str,
    models: Vec<provider::ApiModel>,
) -> Result<(), &'static str> {
    // 先过滤再取第一条：目录里可能有本仓用不了的模型（如语音模型），否则起始模型会直接 400。
    let models = config.registry.filter_catalog(base, models);
    let Some(first) = models.first() else {
        return Err("端点返回了空目录");
    };
    config.model = first.id.clone();
    let mut cache = provider::ModelCache::new();
    cache.insert(base.trim_end_matches('/').to_string(), models);
    config.registry.apply_model_cache(cache);
    Ok(())
}

/// 启动期「模型名缺失」时采用一次目录请求的结果：成功 ⇒ 第一条写进 `config.model` 并并入缓存、返回 `None`；失败 / 空目录 ⇒ 交 [`catalog_failure`] 分流。
fn apply_startup_catalog(
    config: &mut config::Config,
    base: &str,
    result: provider::FetchModelsResult,
    interactive: bool,
) -> Result<Option<String>, String> {
    match result {
        provider::FetchModelsResult::Success(models) => {
            match adopt_first_catalog_model(config, base, models) {
                Ok(()) => Ok(None),
                Err(reason) => catalog_failure(base, reason, interactive),
            }
        }
        provider::FetchModelsResult::AuthError(_) => catalog_failure(base, "鉴权失败", interactive),
        provider::FetchModelsResult::NetworkError(_) => {
            catalog_failure(base, "网络不可达", interactive)
        }
    }
}

/// 把一份目录并入 registry 目录缓存（**不改 `config.model`**）：厂商报的 `context_window` 是窗口解析的第一手来源。
fn seed_catalog_only(config: &mut config::Config, base: &str, models: Vec<provider::ApiModel>) {
    let mut cache = provider::ModelCache::new();
    cache.insert(base.trim_end_matches('/').to_string(), models);
    config.registry.apply_model_cache(cache);
}

/// `-p` / `--json` 单回合收尾：meta 播种、`record(usage)`、写穿 meta，并把 `session: <id>` / `worktree: <name>` 打到 stderr（stdout 属数据流）。
async fn persist_single_turn(
    wiring: &mut Wiring,
    raw_task: &str,
    provider: Option<&str>,
    binding: Option<&app_loop::WorktreeBinding>,
    cwd: Option<&Path>,
    result: &RunResult,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut stats = seed_stats(wiring);
    stats.record_result(result);
    let model = wiring.model_id().map(str::to_string);
    finalize_turn_meta(
        wiring,
        Some(raw_task),
        provider,
        model.as_deref(),
        None,
        // `-p` / `--json` 不写档位（不改变既有会话 meta 里的值）。
        None,
        // 同上：无头一次性路径不写角色（`--agent` 不写回 meta，D14）。
        None,
        binding.map(|b| b.path.as_path()),
        // 启动 cwd 三模式都写（与 `workspace` 无关，仅供外部工具按目录筛选会话）。
        cwd,
        &stats,
    )
    .await?;
    if let Some(line) = session_exit_line(wiring.session_path()) {
        eprintln!("{line}");
    }
    if let Some(b) = binding.filter(|_| stderr_is_human_facing()) {
        eprintln!("{}", worktree_exit_line(&b.name));
    }
    Ok(())
}

/// print / json 模式的前置检查：无 model 时给出可操作提示并退出（诊断走 stderr，此刻尚未起屏）。
fn ensure_configured(
    wiring: &Wiring,
    mut debug: Option<&mut DebugSink>,
) -> Result<(), Box<dyn std::error::Error>> {
    if wiring.is_configured() {
        return Ok(());
    }
    eprintln!("Error: No model configured.");
    eprintln!("Add a provider to ~/.yushan/config.toml:");
    eprintln!("  [providers.deepseek]");
    eprintln!("  api_base = \"https://api.deepseek.com\"");
    eprintln!("  api_key = \"sk-…\"");
    eprintln!("  model = \"deepseek-chat\"");
    eprintln!("Or run in interactive mode and use /login to configure.");
    // 已打开的 debug 文件也必须收尾（`run_end`），再走统一退出路径。
    if let Some(sink) = debug.as_mut() {
        sink.flush("RunFailed");
    }
    exit_with_debug(&mut None, 1);
}

/// [`run_single_turn`] 的输入集合（数项在调用点恒为 `None` 或同一组值，逐项平铺只是重复）。
struct SingleTurnInputs<'a> {
    input: AgentInput,
    /// 本回合的 wall-clock 预算（`config.max_turn_duration()`）。
    budget: Duration,
    /// `None` = 无配置（测试）。影响按名构造模型与等待上限的收紧。
    config: Option<&'a config::Config>,
    subagent: Option<&'a subagent::SubagentSetup>,
    debug: Option<&'a crate::debug_log::DebugHandle>,
    session_id: &'a str,
    /// 回合号（从 1 起）：`Envelope.turn` 与 debug 记录的 `turn=` 都取它，否则事后无法把事件归到具体回合。
    turn: u32,
    /// `SIGTERM` 监听器，由调用方在回合循环之前建好并每回合 `reborrow` 传入：每回合新建会让回合之间的信号落进没人 `recv` 的窗口而丢失。
    #[cfg(unix)]
    signal: Option<&'a mut tokio::signal::unix::Signal>,
    /// Windows 无 `SIGTERM`：改为等 Ctrl+C（与信号同一收场方式：只投 `Abort`）。
    #[cfg(not(unix))]
    signal: Option<&'a mut SignalSlot>,
}

/// 建 `SIGTERM` 监听器：只在回合循环之前调一次，监听器必须活过整条链；注册失败返回 `None` 并说明到 stderr（环境问题，不影响回合）。
#[cfg(unix)]
fn sigterm_listener() -> Option<tokio::signal::unix::Signal> {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(sig) => Some(sig),
        Err(e) => {
            eprintln!("failed to install SIGTERM handler: {e}");
            None
        }
    }
}

/// 等一个 `SIGTERM`；没有监听器（测试路径）时永不就绪（`Signal::recv` 是 cancel safe，`select!` 丢弃不丢信号）。
#[cfg(unix)]
async fn recv_sigterm(signal: &mut Option<&mut tokio::signal::unix::Signal>) {
    match signal {
        Some(sig) => {
            sig.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// 非 unix 的信号槽：Windows 上只有 Ctrl+C（无 `SIGTERM`）。
#[cfg(not(unix))]
pub(crate) struct SignalSlot;

/// 非 unix：建监听器（Ctrl+C 无须预先注册，故只当作「已启用」）。
#[cfg(not(unix))]
fn sigterm_listener() -> Option<SignalSlot> {
    Some(SignalSlot)
}

/// 非 unix：等 Ctrl+C；无监听器（测试路径）时永不就绪。
#[cfg(not(unix))]
async fn recv_sigterm(signal: &mut Option<&mut SignalSlot>) {
    match signal {
        Some(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// 本回合的 subagent runner（父边界源与 `AgentPorts` 共用同一份 `Arc` ⇒ 子 agent 的 `ChildBoundary` 透传到父的中止状态）。
fn make_subagent_runner<'a>(
    config: Option<&'a config::Config>,
    subagent: Option<&'a subagent::SubagentSetup>,
    model_arc: Option<Arc<dyn ys_model::Model>>,
    totals: &Arc<subagent::UsageTotals>,
    boundary: &Arc<QueueBoundarySource>,
) -> Option<subagent::AppSubagentRunner<'a>> {
    subagent.map(|s| s.make_runner(config, model_arc, totals.clone(), Some(boundary.clone())))
}

/// 回合收场：把子 agent 的 usage / 缓存读数上卷到本回合结果，并对空产出补一行 stderr 说明。
fn fold_subagent_usage(
    outcome: Result<RunResult, LoopError>,
    totals: &Arc<subagent::UsageTotals>,
) -> Result<RunResult, LoopError> {
    match outcome {
        Ok(mut r) => {
            let (subagent, subagent_cache) = totals.drain();
            if let Some((hit, miss)) = subagent_cache {
                r.cache_reading = Some(match r.cache_reading {
                    Some((h, m)) => (h.saturating_add(hit), m.saturating_add(miss)),
                    None => (hit, miss),
                });
            }
            r.usage = r.usage + subagent;
            // 空产出在一次性模式下必须留一行可见说明（否则 stderr 与 stdout 都为空 = 静默）。
            if r.stop_reason == StopReason::NoOutput {
                eprintln!(
                    "model returned no visible output this turn (nothing to print) — retry or rephrase"
                );
            }
            Ok(r)
        }
        Err(e) => Err(e),
    }
}

/// `-p` / `--json` 的驱动：跑一个 turn（`begin_turn(1)` ⇒ `Envelope.turn` 从 1 起）；wall-clock 预算到点先写 stderr 说明行、再 `push(Boundary::Abort)`。
async fn run_single_turn(
    agent: &mut Agent,
    wiring: &mut Wiring,
    params: SingleTurnInputs<'_>,
) -> Result<RunResult, LoopError> {
    let SingleTurnInputs {
        input,
        budget,
        config,
        subagent,
        debug,
        session_id,
        turn,
        signal,
    } = params;
    // 预算计时原点与回合耗时原点必须是同一个 `Instant::now()`，否则 `elapsed` 与 `budget_remaining` 对不上账。
    let started = Instant::now();
    let deadline = started + budget;
    // 本回合专属的边界源：`Abort` 的标志位随回合作废，绝不跨回合复用。
    let boundary = Arc::new(QueueBoundarySource::new());
    // 模型取共享所有权副本（异步派发的后台任务要 `'static`），且须在 `ports` 可变借用之前取。
    let model_arc = wiring.model_arc();
    let ports = wiring.ports_with_boundary(Some(boundary.clone()));
    ports.events.begin_turn(turn);
    // subagent 每回合造一份 runner；父边界源与 `AgentPorts` 共用同一份 `Arc` ⇒ 子 agent 的 `ChildBoundary` 透传到父的中止状态。
    let _subagent_binding = subagent.map(|s| s.bind_results(boundary.clone()));
    // 单回合模式没有下一回合 ⇒ 不自动起回合（那只在 TUI 的 app 循环里发生）。
    let totals = std::sync::Arc::new(subagent::UsageTotals::default());
    let runner = make_subagent_runner(config, subagent, model_arc, &totals, &boundary);
    let mut agent_ports = AgentPorts::new(
        ports.model,
        ports.session,
        ports.events,
        Some(boundary.clone()),
    );
    if let Some(r) = &runner {
        agent_ports = agent_ports.with_subagent(r);
    }

    let turn = agent.run_turn(input, agent_ports);
    tokio::pin!(turn);
    // 信号监听器要能被 `select!` 逐回合 reborrow，故此处拿可变绑定。
    let mut signal = signal;
    // 预算计时器只触发一次并置位：`sleep_until` 对已过去的 deadline 持续 Ready ⇒ 不置位会忙等 + 重复 push `Abort`。
    let mut budget_exhausted = false;
    // 信号分支同样只触发一次并置位：让「一次性」这条不变量在两个分支上对称，而不依赖 `push` 幂等这类实现细节。
    let mut signal_aborted = false;
    let outcome = loop {
        tokio::select! {
            result = &mut turn => break result,
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)),
                if !budget_exhausted => {
                budget_exhausted = true;
                let secs = budget.as_secs();
                eprintln!(
                    "budget exhausted: wall-clock budget of {secs}s elapsed — aborting this turn"
                );
                boundary.push(Boundary::Abort);
                // 记录必须与 `push` 同刻：此刻消费者线程持有 `&mut DebugSink`，故用可克隆句柄写（共享 seq/order）。
                if let Some(handle) = debug {
                    record_boundary_handle(
                        handle,
                        session_id,
                        Some(1),
                        "enqueued",
                        "abort",
                        Some("budget"),
                    );
                }
            }
            // `SIGTERM`（Windows 上是 Ctrl+C）与预算到点同一个收场方式：只投 `Abort` 让回合在轮边界收手，不退进程、不改退出码。
            _ = recv_sigterm(&mut signal), if !signal_aborted => {
                signal_aborted = true;
                #[cfg(unix)]
                eprintln!("SIGTERM received — aborting this turn");
                #[cfg(not(unix))]
                eprintln!("Ctrl+C received — aborting this turn");
                boundary.push(Boundary::Abort);
            }
        }
    };
    // 子 agent 的 usage **上卷**：预算独立、记账上卷（ADR-0029 决策）。
    let outcome = fold_subagent_usage(outcome, &totals);
    // 回合边界读数只在成功路径落：失败回合写 `rounds=0` 会把「没跑到」与「跑了 N 轮才失败」混同。
    if let Ok(r) = &outcome {
        let line = round_clock::turn_line(
            1,
            r.rounds,
            started.elapsed(),
            r.rounds,
            deadline.saturating_duration_since(Instant::now()),
            round_clock::turn_cache(&outcome),
        );
        log_line(config.and_then(|c| c.log_path()), &line);
    }
    outcome
}

/// `-p` 模式的事件消费：整回合缓冲文本增量，只在终局写出（可重试错误重发时屏上不会出现两份），目标参数化为 `W: Write`。
async fn consume_print_events<W: Write>(
    rx: &mut mpsc::Receiver<Envelope>,
    mut w: W,
    debug: Option<&mut DebugSink>,
    session_id: &str,
    turn: u32,
    log_path: Option<&Path>,
) -> io::Result<(bool, ConsumeOutcome)> {
    let mut buf = PrintBuffer::default();
    let tap = debug.map(|sink| DebugTap { sink, session_id });
    let mut truncated = false;
    let consumed = consume_events(
        rx,
        &mut w,
        |w, env| {
            match &env.event {
                AgentEvent::ModelStreamDiscarded { .. } => buf.discard(),
                AgentEvent::RunFinished { .. } => buf.commit(w)?,
                // `RunFailed` 与非文本事件都不写：前者刻意零输出，后者无正文。
                _ => {
                    if let Some(text) = print_delta_text(env) {
                        buf.push(text);
                    }
                }
            }
            Ok(())
        },
        tap,
        turn,
        log_path,
    )
    .await?;
    if !consumed.terminal {
        // 未见到终局事件 ⇒ 等不到 `RunFinished` 来提交；仍尽力写出已生成部分，并把消费结果标为异常（退出码非 0）。
        truncated = true;
        buf.commit(&mut w)?;
        w.flush()?;
    }
    if truncated {
        return Err(io::Error::other(format!(
            "{EVENT_TRUNCATED}: event stream closed after {} round(s) without a terminal event",
            consumed.rounds
        )));
    }
    Ok((buf.written, consumed))
}

/// 把背压读数摘要写到 **stderr**：仅在有背压 / 积压 / 消费者消失或有 `--stats` 时输出一行，正常运行时零噪音。
fn report_channel_stats(handle: &ChannelStatsHandle, force: bool) {
    let snapshot = handle.snapshot();
    let line = if force {
        Some(ys_wiring::format_stats_forced(&snapshot))
    } else {
        ys_wiring::format_stats(&snapshot)
    };
    if let Some(line) = line {
        eprintln!("{line}");
    }
}

/// 消费侧异常时 stderr 的**首段**。测试以它判定「报的是消费异常而非回合错误」。
const EVENT_STREAM_BROKEN: &str = "event stream broken";

/// 事件流未收到终局事件就关闭了（上游提前断流 ⇒ 回合结果可能已不完整）。
const EVENT_TRUNCATED: &str = "event stream truncated";

/// 一次性模式的收尾：必要时向 stderr 报消费异常；错误优先级为回合错误先于消费错误（模型错误是用户真正要看的）。
fn finish_after_reading<ER, EC, T>(
    stderr: &mut impl Write,
    run_result: Result<RunResult, ER>,
    consume_result: Result<T, EC>,
) -> Result<(RunResult, T), Box<dyn std::error::Error>>
where
    ER: std::error::Error + 'static,
    EC: std::error::Error + 'static,
{
    if let Some(err) = consume_result.as_ref().err() {
        // 与 `eprintln!` 一致：stderr 写失败不改变退出语义。
        let _ = writeln!(stderr, "{EVENT_STREAM_BROKEN}: {err}");
    }
    let result = run_result.map_err(|e| Box::new(e) as Box<dyn std::error::Error>)?;
    let consumed = consume_result.map_err(|e| Box::new(e) as Box<dyn std::error::Error>)?;
    Ok((result, consumed))
}

/// 跨回合推进的判据：TUI（`app_loop`）与 `-p` / `--json` **共用这一份**，否则同一任务在两条入口跑出的轮数可能不同。
#[allow(clippy::too_many_arguments)]
async fn advance_after_turn(
    _wiring: &mut Wiring,
    todo_store: &ys_tools_todo::TodoStore,
    state: &mut crate::turn_advance::AdvanceState,
    outcome: &Result<RunResult, LoopError>,
    enabled: bool,
    head_before: Option<&str>,
    head_after: Option<String>,
    _elapsed: Option<Duration>,
    parked: bool,
) -> crate::turn_advance::Advance {
    crate::turn_advance::advance(
        todo_store,
        state,
        outcome,
        enabled,
        head_before,
        head_after,
        None,
        parked,
    )
}

/// 追问回合的输入（`todo_inject::follow_up_text` 的薄包装）：判据必须与 TUI 共用同一份，否则同一任务在两条入口得到不同追问输入。
fn follow_up_input(
    todo_store: &ys_tools_todo::TodoStore,
    last_injected_rev: &mut Option<u64>,
    session: &[ys_core::Message],
    empty_output: bool,
) -> AgentInput {
    AgentInput::new(ys_core::Message {
        role: ys_core::Role::Harness,
        content: vec![ys_core::ContentBlock::Text {
            text: crate::todo_inject::follow_up_text(
                todo_store,
                last_injected_rev,
                session,
                None,
                empty_output,
            ),
        }],
    })
}

/// 一条输入消息的字节量（debug 的 `input_bytes` 字段）。
fn input_bytes(input: &AgentInput) -> usize {
    input
        .message
        .content
        .iter()
        .map(|block| match block {
            ys_core::ContentBlock::Text { text } => text.len(),
            _ => 0,
        })
        .sum()
}

/// 读数行与其数字字段（debug `run_reading` 的两个来源）。
type Reading = (String, Vec<(&'static str, u128)>);

/// 从消费结果取读数行与数字字段。
fn reading_of(consumed: &ConsumeOutcome) -> Reading {
    (consumed.reading.clone(), consumed.reading_fields.clone())
}

/// 失败回合没有 `RunResult` ⇒ 轮数取事件流累计（成功时仍以 `RunResult` 为准），并回传读数行。
fn note_consumed(observed_rounds: &mut u32, consumed: Option<&ConsumeOutcome>) -> Option<Reading> {
    let consumed = consumed?;
    *observed_rounds = consumed.rounds;
    Some(reading_of(consumed))
}

/// 回合开始：取计时原点、写 `turn_start` 并返回可克隆 debug 句柄（sink 归消费者，执行侧只拿句柄）。
fn begin_turn_debug(
    debug: &mut Option<&mut DebugSink>,
    session_id: &str,
    turn: u32,
    input: &AgentInput,
    budget: Duration,
) -> (Instant, Instant, Option<debug_log::DebugHandle>) {
    let turn_started = Instant::now();
    let deadline = turn_started + budget;
    let bytes = input_bytes(input);
    if let Some(sink) = reborrow_sink(debug) {
        record_turn_start(sink, session_id, turn, bytes, budget);
    }
    (
        turn_started,
        deadline,
        debug.as_ref().map(|sink| sink.handle()),
    )
}

/// 追问回合的准备：诊断计数（不含首个回合，不参与任何闸门）、回合号 +1，并给出注入清单后的下一输入。
fn next_follow_up_input(
    state: &mut crate::turn_advance::AdvanceState,
    turn: &mut u32,
    todo_store: &ys_tools_todo::TodoStore,
    last_injected_rev: &mut Option<u64>,
    session: &[ys_core::Message],
    outcome: &Result<RunResult, LoopError>,
) -> AgentInput {
    state.used = state.used.saturating_add(1);
    *turn = turn.saturating_add(1);
    follow_up_input(
        todo_store,
        last_injected_rev,
        session,
        crate::turn_advance::was_empty(outcome),
    )
}

/// 跨回合推进到停：`-p` / `--json` 都不接收卷回合，故 `Stop` 与 `FinalReport` 同处理。
fn stop_result(
    outcome: Result<RunResult, LoopError>,
) -> Result<RunResult, Box<dyn std::error::Error>> {
    match outcome {
        Ok(result) => Ok(result),
        Err(e) => Err(Box::new(e) as Box<dyn std::error::Error>),
    }
}

/// 跨回合追问的启动期取值：`head_before` 只取一次（首个回合之前），每轮重取会把追问回合自己的提交当成新变化 ⇒ 无限追问。
struct FollowUpCtx {
    enabled: bool,
    workspace: Option<PathBuf>,
    head_before: Option<String>,
}

impl FollowUpCtx {
    async fn new(config: &config::Config) -> Self {
        let enabled = config.follow_up_on_commit();
        let workspace = enabled.then(|| config.cwd.clone());
        let head_before = crate::post_turn::git_head_async(workspace.clone()).await;
        Self {
            enabled,
            workspace,
            head_before,
        }
    }
}

/// 回合末 debug 记录：`observed` 边界（仅 `Cancelled`）、`turn_end` 与读数行；`-p` / `--json` 同形。
#[allow(clippy::too_many_arguments)]
fn record_turn_debug(
    debug: &mut Option<&mut DebugSink>,
    session_id: &str,
    turn: u32,
    run_result: &Result<RunResult, LoopError>,
    observed_rounds: u32,
    turn_started: Instant,
    deadline: Instant,
    reading: Option<&Reading>,
) {
    if let Some(sink) = reborrow_sink(debug) {
        // `Cancelled` ⇒ 补 `observed`：`enqueued` 说明 Abort 已投递，`observed` 说明回合确实看到了它。
        if matches!(run_result, Ok(r) if r.stop_reason == StopReason::Cancelled) {
            record_boundary(sink, session_id, Some(turn), "observed", "abort", None);
        }
        // 空产出单独记一条：`turn_end` 里只有轮数，分不清是模型只想不说还是端点退化。
        if matches!(run_result, Ok(r) if r.stop_reason == StopReason::NoOutput) {
            let rounds = run_result.as_ref().map(|r| r.rounds).unwrap_or(observed_rounds);
            record_empty_output(sink, session_id, turn, rounds);
        }
        record_turn_end(
            sink,
            session_id,
            turn,
            run_result
                .as_ref()
                .map(|r| r.rounds)
                .unwrap_or(observed_rounds),
            turn_started.elapsed(),
            deadline.saturating_duration_since(Instant::now()),
            round_clock::turn_cache(run_result),
        );
        if let Some((line, fields)) = reading {
            record_run_reading_fields(sink, session_id, turn, line, fields);
        }
    }
}

/// 跨回合推进的判定（`-p` / `--json` 同形）：`head_after` 在回合结束后重取。
async fn advance_after_turn_step(
    wiring: &mut Wiring,
    todo_store: &ys_tools_todo::TodoStore,
    state: &mut crate::turn_advance::AdvanceState,
    follow: &FollowUpCtx,
    turn_started: Instant,
    outcome: &Result<RunResult, LoopError>,
    parked: bool,
) -> crate::turn_advance::Advance {
    let head_after = crate::post_turn::git_head_async(follow.workspace.clone()).await;
    advance_after_turn(
        wiring,
        todo_store,
        state,
        outcome,
        follow.enabled,
        follow.head_before.as_deref(),
        head_after,
        Some(turn_started.elapsed()),
        parked,
    )
    .await
}

/// 追问推进与等待释放：`false` = 本回合收场，调用方据此退出循环。
async fn follow_up_step(
    wiring: &mut Wiring,
    todo_store: &ys_tools_todo::TodoStore,
    state: &mut crate::turn_advance::AdvanceState,
    follow: &FollowUpCtx,
    turn_started: Instant,
    outcome: &Result<RunResult, LoopError>,
    subagent: Option<&subagent::SubagentSetup>,
) -> bool {
    let step = advance_after_turn_step(
        wiring,
        todo_store,
        state,
        follow,
        turn_started,
        outcome,
        subagent.is_some_and(|s| s.is_parked()),
    )
    .await;
    match step {
        crate::turn_advance::Advance::Push => true,
        crate::turn_advance::Advance::Stop(_) | crate::turn_advance::Advance::FinalReport => false,
        crate::turn_advance::Advance::Parked => {
            if let Some(s) = subagent {
                s.wait_release().await;
            }
            true
        }
    }
}

/// `-p` 模式：`join!` 并发消费事件流（有界信道若无并发消费者即死锁），返回**最后一个**回合的 `RunResult`（退出码要反映最终收场形态）。
#[allow(clippy::too_many_arguments)]
async fn run_print_mode(
    agent: &mut Agent,
    wiring: &mut Wiring,
    rx: &mut mpsc::Receiver<Envelope>,
    task: String,
    budget: Duration,
    stats: &ChannelStatsHandle,
    force_stats: bool,
    config: &config::Config,
    subagent: Option<&subagent::SubagentSetup>,
    todo_store: &ys_tools_todo::TodoStore,
    memory_store: Option<&ys_tools_memory::MemoryStore>,
    mut debug: Option<&mut DebugSink>,
    session_id: &str,
    observed_rounds: &mut u32,
    reflect: &mut crate::reflect::ReflectState,
    explicit: bool,
) -> Result<RunResult, Box<dyn std::error::Error>> {
    ensure_configured(wiring, debug.as_deref_mut())?;

    let follow = FollowUpCtx::new(config).await;
    let mut advance_state = crate::turn_advance::AdvanceState::new();
    let mut last_injected_rev = None;
    // 回合号从 1 起逐轮递增：`Envelope.turn` 与 debug 的 `turn=` 都取它，多回合链里两个回合的事件必须可区分。
    let mut turn: u32 = 1;
    let mut input = AgentInput::text(task.as_str());
    // `SIGTERM` 监听器建在循环之前、每回合 reborrow：每回合新建会让回合之间的信号落进没人 `recv` 的窗口而丢失。
    let mut sigterm = sigterm_listener();

    loop {
        // 回合边界 · 记忆索引注入（与 TUI 同形、同一判据）。
        inject_memory_if_needed(wiring, memory_store).await?;
        // 本回合起始下标（写后清零只看本回合新增的消息）；`join!` 前记边界记录：执行侧只拿可克隆句柄。
        let turn_start_len = wiring.session_messages().len();
        let (turn_started, deadline, debug_handle) =
            begin_turn_debug(&mut debug, session_id, turn, &input, budget);

        // 消费与跑回合必须**并发**：有界信道若无并发消费者，agent 撞满即等待 → 死锁。
        let (run_result, consume_result) = tokio::join!(
            run_single_turn(
                agent,
                wiring,
                SingleTurnInputs {
                    input,
                    budget,
                    config: Some(config),
                    subagent,
                    debug: debug_handle.as_ref(),
                    session_id,
                    turn,
                    signal: sigterm.as_mut(),
                },
            ),
            consume_print_events(rx, io::stdout(), debug.as_deref_mut(), session_id, turn, config.log_path()),
        );

        // 失败回合没有 `RunResult` ⇒ 轮数取事件流累计（成功时仍以 `RunResult` 为准）。
        let reading = note_consumed(
            observed_rounds,
            consume_result.as_ref().ok().map(|(_, c)| c),
        );
        record_turn_debug(
            &mut debug,
            session_id,
            turn,
            &run_result,
            *observed_rounds,
            turn_started,
            deadline,
            reading.as_ref(),
        );

        // 消费已排空（join 返回）→ 此刻读读数为终态。先报告，再传播错误。
        report_channel_stats(stats, force_stats);
        // 读数行**只进 debug**（上面已写）；stdout 承载模型增量流、stderr 只在异常时说话。
        let (result, (printed_any, consumed)) =
            finish_after_reading(&mut io::stderr(), run_result, consume_result)?;
        *observed_rounds = consumed.rounds;

        if printed_any {
            println!();
        }

        let outcome: Result<RunResult, LoopError> = Ok(result);
        if !follow_up_step(
            wiring,
            todo_store,
            &mut advance_state,
            &follow,
            turn_started,
            &outcome,
            subagent,
        )
        .await
        {
            reflect_at_chain_end(agent, wiring, config, reflect, &outcome, explicit, turn_start_len).await;
            return stop_result(outcome);
        }
        // 追问回合之前注入清单（与 TUI 同一判据）：模型必须看得见本回合结束时的清单状态。
        input = next_follow_up_input(
            &mut advance_state,
            &mut turn,
            todo_store,
            &mut last_injected_rev,
            wiring.session_messages(),
            &outcome,
        );
    }
}

/// `--json` 模式：并发消费事件流（`join!`，有界信道无并发消费者即死锁），逐行输出 `Envelope`；首行 `session` 记录在 `ensure_configured` 之后、且仅在本会话有落盘路径时写。
#[allow(clippy::too_many_arguments)]
async fn run_json_mode(
    agent: &mut Agent,
    wiring: &mut Wiring,
    rx: &mut mpsc::Receiver<Envelope>,
    task: String,
    budget: Duration,
    stats: &ChannelStatsHandle,
    force_stats: bool,
    config: &config::Config,
    subagent: Option<&subagent::SubagentSetup>,
    todo_store: &ys_tools_todo::TodoStore,
    memory_store: Option<&ys_tools_memory::MemoryStore>,
    mut debug: Option<&mut DebugSink>,
    session_id: &str,
    observed_rounds: &mut u32,
    reflect: &mut crate::reflect::ReflectState,
    explicit: bool,
) -> Result<RunResult, Box<dyn std::error::Error>> {
    ensure_configured(wiring, debug.as_deref_mut())?;
    emit_session_line(wiring.session_path());

    let follow = FollowUpCtx::new(config).await;
    let mut advance_state = crate::turn_advance::AdvanceState::new();
    let mut last_injected_rev = None;
    let mut turn: u32 = 1;
    let mut input = AgentInput::text(task.as_str());
    // 同 `run_print_mode`：`SIGTERM` 监听器建在循环之前，逐回合 reborrow。
    let mut sigterm = sigterm_listener();

    loop {
        inject_memory_if_needed(wiring, memory_store).await?;
        // 同 `run_print_mode`：回合起始下标 + 边界记录（sink 归消费者）。
        let turn_start_len = wiring.session_messages().len();
        let (turn_started, deadline, debug_handle) =
            begin_turn_debug(&mut debug, session_id, turn, &input, budget);

        let (run_result, consume_result) = tokio::join!(
            run_single_turn(
                agent,
                wiring,
                SingleTurnInputs {
                    input,
                    budget,
                    config: Some(config),
                    subagent,
                    debug: debug_handle.as_ref(),
                    session_id,
                    turn,
                    signal: sigterm.as_mut(),
                },
            ),
            consume_events(
                rx,
                io::stdout(),
                write_json_envelope,
                debug
                    .as_deref_mut()
                    .map(|sink| DebugTap { sink, session_id }),
                turn,
                config.log_path(),
            ),
        );

        // 失败回合没有 `RunResult` ⇒ 轮数取事件流累计。
        let reading = note_consumed(observed_rounds, consume_result.as_ref().ok());
        record_turn_debug(
            &mut debug,
            session_id,
            turn,
            &run_result,
            *observed_rounds,
            turn_started,
            deadline,
            reading.as_ref(),
        );

        report_channel_stats(stats, force_stats);
        // 读数行**只进 debug**（上面已写）；stdout 是逐行 `Envelope` 流、stderr 只在异常时说话。
        let (result, consumed) =
            finish_after_reading(&mut io::stderr(), run_result, consume_result)?;
        *observed_rounds = consumed.rounds;

        // ── 跨回合推进 ──
        let outcome: Result<RunResult, LoopError> = Ok(result);
        if !follow_up_step(
            wiring,
            todo_store,
            &mut advance_state,
            &follow,
            turn_started,
            &outcome,
            subagent,
        )
        .await
        {
            reflect_at_chain_end(agent, wiring, config, reflect, &outcome, explicit, turn_start_len).await;
            return stop_result(outcome);
        }
        // 诊断计数（不含首个回合），不参与任何闸门（同 `run_print_mode`）。
        input = next_follow_up_input(
            &mut advance_state,
            &mut turn,
            todo_store,
            &mut last_injected_rev,
            wiring.session_messages(),
            &outcome,
        );
    }
}

/// `-p` / `--json` 链尾的自学习：**只有链真的收场**才学一次（追问链还在跑时学太早）。
async fn reflect_at_chain_end(
    agent: &mut Agent,
    wiring: &Wiring,
    config: &config::Config,
    state: &mut crate::reflect::ReflectState,
    outcome: &Result<RunResult, LoopError>,
    explicit: bool,
    turn_start_len: usize,
) {
    let summary = crate::reflect::TurnSummary::of(outcome);
    reflect_after_turn(agent, wiring, config, state, summary, explicit, turn_start_len).await;
}

/// `-p` / `--json` 的回合末自学习：与 TUI 同一判据，但状态行文案走 **stderr** —— stdout 是给脚本的结果，不得被瞬时提示弄脏（M10）。
async fn reflect_after_turn(
    agent: &mut Agent,
    wiring: &Wiring,
    config: &config::Config,
    state: &mut crate::reflect::ReflectState,
    summary: crate::reflect::TurnSummary,
    explicit: bool,
    turn_start_len: usize,
) {
    let history = wiring.session_messages().to_vec();
    let wrote = crate::reflect::called_remember(&history, turn_start_len);
    let history_tokens = ys_loop::token::estimate_session_tokens(&history);
    let plan = crate::reflect::plan_reflect(crate::reflect::PlanCtx {
        state,
        config,
        agent,
        model: wiring.model_arc(),
        history_tokens,
        summary,
        explicit,
        wrote_this_turn: wrote,
    });
    if !plan.is_run() {
        return;
    }
    // 开始行先落地（跟 await 同生共死），再跑，再发结果行。
    eprintln!("{}", crate::reflect::START_LINE);
    let line = crate::reflect::finish_reflect(state, agent, plan, history).await;
    eprintln!("{line}");
}

/// `--json` 首行的会话记录（ADR-001 决策 1）：形如 `{"type":"session","id":"<stem>"}`，先于任何 `Envelope`；`path == None`（内存会话）不输出。
fn emit_session_line(path: Option<&Path>) {
    if let Some(record) = session_record(path) {
        println!("{record}");
    }
}

/// [`emit_session_line`] 的可测内核：给出这一行的 JSON 文本（`None` = 不输出），断言因此能钉在记录形状上而不依赖捕获 stdout。
fn session_record(path: Option<&Path>) -> Option<String> {
    let id = path.and_then(session_id_of)?;
    Some(json!({ "type": "session", "id": id }).to_string())
}

/// 一次性模式的退出码：`Completed` / `MaxRounds` / `Truncated` ⇒ `0`，`Cancelled` / `NoOutput` ⇒ `75`（`EX_TEMPFAIL`，可重试），`Failed` ⇒ `1`（不可重试）。
fn single_turn_exit_code(result: &RunResult) -> i32 {
    match result.stop_reason {
        StopReason::Completed | StopReason::MaxRounds | StopReason::Truncated => 0,
        // 被中断或无所出：重试可能成功。`Cancelled` 是预算 / `SIGTERM` 的唯一信号。
        StopReason::Cancelled | StopReason::NoOutput => 75,
        // 故障（provider 错误）：本回合**没跑完**，不能报 0 静默装作成功。
        StopReason::Failed => 1,
        // `StopReason` 是 `#[non_exhaustive]`：新增变体应在上方显式归类 —— 默认 `0` 会把未知收场形态静默报成成功。
        #[allow(unreachable_patterns)]
        _ => 0,
    }
}

/// 进程退出的唯一落点：先收尾 debug sink 再退，并先 `flush` stdout；任何新退出路径都必须走本函数，否则 `rt::cleanup` 不跑析构会丢掉队列尾部。
fn exit_with_debug(debug: &mut Option<DebugSink>, code: i32) -> ! {
    exit_with_run_end(
        debug,
        if code == 0 {
            "RunFinished"
        } else {
            "RunFailed"
        },
        0,
        code,
        None,
    );
}

/// 带完整 `run_end` 元数据的退出路径：`stop_reason` 是**终局事件名**（预算取消 / 无输出仍属 `RunFinished`，由 `exit_code` 区分）。
fn exit_with_run_end(
    debug: &mut Option<DebugSink>,
    stop_reason: &str,
    rounds: u32,
    code: i32,
    usage: Option<&ys_core::Usage>,
) -> ! {
    if code != 0 {
        let _ = io::stdout().flush();
    }
    if let Some(sink) = debug.as_mut() {
        sink.flush_run(debug_log::RunEndMeta {
            stop_reason,
            rounds,
            exit_code: code,
            usage,
        });
    }
    // 后台命令清理必须在退出原语之前：退出原语不跑析构 ⇒ `BackgroundTasks` 的 `Drop` 兜底无效。
    kill_backgrounds_on_exit();
    std::process::exit(code);
}

/// 进程退出前的后台命令清理（杀掉全部会话的后台进程组）：退出原语不跑析构，且 `kill_all` 按会话过滤 ⇒ 需逐会话调，别的进程的条目不在本进程注册表里故不会误杀。
fn kill_backgrounds_on_exit() {
    let Some(context) = backgrounds() else {
        return;
    };
    let tasks = context.tasks();
    // 当前会话先杀（绝大多数情况下的唯一活会话）。
    tasks.kill_all(&context.session_id());
    // 再按落盘目录里的会话目录逐个清 —— 覆盖「换过会话但清理点漏了」的情形。
    for session in bg_session_dirs(tasks.root()) {
        tasks.kill_all(&session);
    }
}

/// 落盘根目录下的**会话目录名** —— 目录名即会话 id。
fn bg_session_dirs(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .collect()
}

/// 启动期要入队的出站序列：顺序不变量 I10 —— `--resume` 的回放必须排在启动降级提示**之前**，否则回放触发的 UI 清屏会把先入队的提示吃掉。
fn startup_outbound_sequence(
    replay: Option<Outbound<CodingView>>,
    hint: Option<String>,
) -> Vec<Outbound<CodingView>> {
    let mut out = Vec::new();
    if let Some(msg) = replay {
        out.push(msg);
    }
    if let Some(hint) = hint {
        out.push(Outbound::Output(hint));
    }
    out
}

/// 启动期回放载荷：仅在本次带 `--resume` 时构造 `Outbound::SessionResumed`，让恢复的会话历史上屏。
fn resume_replay(wiring: &Wiring, resuming: bool) -> Option<Outbound<CodingView>> {
    if !resuming {
        return None;
    }
    let path = wiring.session_path()?;
    let meta = wiring.meta();
    Some(Outbound::SessionResumed {
        summary: capabilities::session_summary(path, meta),
        thinking_visible: meta.map(|m| m.thinking_visible).unwrap_or(false),
        history: ys_protocol::SharedHistory::new(wiring.shared_messages()),
    })
}

/// 建接线器（事件出口 + model + 会话）：`resume_path` 有则恢复，否则默认新会话惰性落盘；读数句柄在装箱前取，装箱后仍能读到终态背压计数。
fn open_wiring(
    rt: &tokio::runtime::Runtime,
    config: &config::Config,
    resume_path: Option<&Path>,
    sessions_dir: &Path,
) -> Result<(Wiring, mpsc::Receiver<Envelope>, ChannelStatsHandle), Box<dyn std::error::Error>> {
    let (sink, rx) = ChannelSink::new(
        channel_capacity(config.channel_capacity()),
        LifecyclePolicy::StopWhenConsumerGone,
    );
    let stats_handle = sink.stats_handle();
    let model = config.build_model();
    let wiring = rt.block_on(async {
        match resume_path {
            Some(path) => {
                Wiring::resume(
                    model,
                    Box::new(sink),
                    sessions_dir.to_path_buf(),
                    path.to_path_buf(),
                )
                .await
            }
            None => Wiring::persistent_new(model, Box::new(sink), sessions_dir.to_path_buf()).await,
        }
    })?;
    Ok((wiring, rx, stats_handle))
}

/// UI 退出提示：`session: <id>` 与 `worktree: <name>` 落主屏（alt-screen 已恢复），与 `-p` / `--json` 同一行、同一去处。
fn print_exit_notes(
    session_path: &app_loop::SessionPathHandle,
    worktree: &app_loop::WorktreeHandle,
) {
    if let Some(line) = session_exit_line(session_path.get().as_deref()) {
        eprintln!("{line}");
    }
    // `worktree:` 行取自**运行期可变**的工作区绑定快照（`/resume` 可能已切树）。
    if let Some(b) = worktree.get().filter(|_| stderr_is_human_facing()) {
        eprintln!("{}", worktree_exit_line(&b.name));
    }
}

/// 打开 debug sink 并把 `run_start` 写成文件里的第一条（需在 `Wiring` 建好、会话路径已知之后调）。
fn open_run_debug(
    debug_flag: bool,
    wiring: &Wiring,
    log_dir: Option<&logging::LogDir>,
    model_trace: Option<&debug_log::ModelTraceRouter>,
    config: &config::Config,
    tool_specs: &[(String, usize)],
) -> Option<DebugSink> {
    let mut debug = debug_log::open_enabled(debug_flag, wiring.session_path(), log_dir);
    if let Some(sink) = debug.as_mut() {
        let session_id = ys_wiring::session_id_for(wiring.session_path());
        if let Some(trace) = model_trace {
            trace.attach(sink.handle(), session_id.clone());
        }
        emit_run_start(sink, config, wiring.session_path(), &session_id, tool_specs);
    }
    debug
}

/// 后台拉每个已登录 provider 的 `/v1/models` 供 `/model` 浮层：不阻塞起屏，目录到手后经信道送回 app 循环写 registry（渲染路径一次 HTTP 都不发）。
fn spawn_model_fetch(
    rt: &tokio::runtime::Runtime,
    config: &config::Config,
) -> Option<mpsc::Receiver<provider::ModelCache>> {
    let env_direct = if config.provider.is_none() {
        config.api_base.clone().zip(config.api_key.clone())
    } else {
        None
    };
    let fetch_targets = config.registry.fetch_targets(env_direct);
    if fetch_targets.is_empty() {
        return None;
    }
    let (models_tx, models_rx) = mpsc::channel::<provider::ModelCache>(1);
    rt.spawn(async move {
        let cache = provider::ProviderRegistry::fetch_all(fetch_targets).await;
        // app 循环已收摊（UI 退出）时无人接收 —— 静默丢弃即可。
        let _ = models_tx.send(cache).await;
    });
    Some(models_rx)
}

/// 启动期入队序列（顺序不变量 I10）：先回放（`--resume` 触发 UI 清屏）、后降级提示，否则提示被清屏吃掉；单条失败只落日志。
fn enqueue_startup_outbound(
    out_tx: &mpsc::Sender<Outbound<CodingView>>,
    replay: Option<Outbound<CodingView>>,
    hint: Option<String>,
) {
    for msg in startup_outbound_sequence(replay, hint) {
        if let Err(e) = out_tx.try_send(msg) {
            logging::log(&format!("failed to enqueue startup outbound: {e}"));
        }
    }
}

/// TUI 模式的全部组装：必须在非 async 线程上跑末尾的 UI 循环（它用 `blocking_send`），`rt` 由调用方持有。
#[allow(clippy::too_many_arguments)]
fn run_interactive(
    rt: tokio::runtime::Runtime,
    config: config::Config,
    state_store: state::StateStore,
    // 启动期从 `state.toml` 解析出的主题，只是 view₀ 的初值：运行期真值在 UI 侧。
    theme: ThemeKind,
    agent: Agent,
    subagent: subagent::SubagentSetup,
    factory: assembly::AgentFactory,
    // 装配期探测一次的执行器（`! command` 复用，不每命令重建沙箱）。
    exec: ys_tools_basic::Exec,
    startup_hint: Option<String>,
    sessions_dir: PathBuf,
    resume_path: Option<PathBuf>,
    worktree: app_loop::WorktreeHandle,
    default_workspace: PathBuf,
    debug_flag: bool,
    log_dir: Option<&logging::LogDir>,
    model_trace: Option<debug_log::ModelTraceRouter>,
    tool_specs: Vec<(String, usize)>,
    backgrounds: Option<crate::backgrounds::BackgroundContext>,
    channel: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    // 1. 事件出口：有界信道 + 既定 policy（R7 的阻塞早退不影响它 —— 没 turn 就没有事件）。

    // agent 已由装配工厂按启动工作区建好（工具表 + working_dir + system prompt 三者同源），session/model/events 经端口传入。

    // 2.【阻塞】会话 + model 构造（失败即早退；有 resume 路径则恢复它，否则默认新会话惰性落盘）。
    let (mut wiring, sink_rx, _) =
        open_wiring(&rt, &config, resume_path.as_deref(), &sessions_dir)?;
    attach_background_context(&mut wiring);
    persist_channel(&rt, &mut wiring, channel.as_deref());
    // 清单真值跟随本会话的落盘文件（新会话路径只有 `Wiring` 建好才知道）。
    factory.todo().retarget(wiring.session_path());
    let startup_hint = with_session_recovery_hint(startup_hint, wiring.take_recovery());

    // 会话路径快照：UI 退出后打印 `session: <id>` 用（启动态在此播种，`/new` 之后由 app 循环刷新）。
    let session_path =
        app_loop::SessionPathHandle::new(wiring.session_path().map(Path::to_path_buf));

    // debug sink 必须在 `Wiring` 建好、会话路径已知之后打开（文件名取自它）；`run_start` 是文件里的第一条。
    let debug = open_run_debug(
        debug_flag,
        &wiring,
        log_dir,
        model_trace.as_ref(),
        &config,
        &tool_specs,
    );

    // 2b.【后台】拉每个已登录 provider 的 `/v1/models` 供 `/model` 浮层。
    let models_rx = spawn_model_fetch(&rt, &config);

    // 由 meta 播种累计统计（resume 后状态行的 tokens / turns 不归零）。
    let stats = seed_stats(&wiring);
    let session_started = Instant::now();

    // 3. view₀ —— 在把 config 移交给 app 线程之前构造。
    let mut view0 = view::build_view(
        &config,
        &agent,
        &wiring,
        &config.registry,
        &state_store,
        &stats,
        session_started,
        theme,
        view::agent_view(&config, &factory.roles()),
    );
    // `build_view` 的签名不含 `WebConfig`（17 处既有测试零改动），首屏的用量行由这里补。
    view0.search_quota = view::search_quota_rows(factory.web(), &config);
    // 首屏的沙箱状态也由这里补（`--no-sandbox` / 配置 `off` / 降级直通都要在首屏就显示）。
    view0.sandbox_off = !exec.has_sandbox();

    // 4. 三条信道：① Request（回合边界）/ ② Boundary（轮边界）/ ③ Outbound（app → UI）。
    let (request_tx, request_rx) = mpsc::channel::<Request>(REQUEST_CAPACITY);
    let (boundary_tx, boundary_rx) = mpsc::channel::<Boundary>(BOUNDARY_CAPACITY);
    let (out_tx, out_rx) = mpsc::channel::<Outbound<CodingView>>(OUTBOUND_CAPACITY);

    // 4b. 启动期入队顺序不变量 I10。
    let replay = resume_replay(&wiring, resume_path.is_some());
    enqueue_startup_outbound(&out_tx, replay, startup_hint);

    // 5. app 线程跑循环；当前线程跑阻塞的 UI 循环（app 循环唯一的失败是 UI 收摊，落日志即可）。
    let app_session_path = session_path.clone();
    let app_worktree = worktree.clone();
    // `view0` 要交给两方（app 循环的侧栏基线 + TUI 首屏），故须在 `async move` 之前 clone。
    let view0_for_app = view0.clone();
    // 后台上下文要交进 app 线程，而 `main` 之后退出清理还要用它。
    let app_backgrounds = backgrounds.clone();
    rt.spawn(async move {
        if let Err(e) = app_loop::run(
            agent,
            wiring,
            config,
            state_store,
            stats,
            session_started,
            view0_for_app,
            request_rx,
            boundary_rx,
            out_tx,
            sink_rx,
            models_rx,
            Some(subagent),
            factory,
            exec,
            default_workspace,
            app_session_path,
            app_worktree,
            debug,
            model_trace,
            tool_specs,
            app_backgrounds,
        )
        .await
        {
            logging::log(&format!("app loop exited with error: {e}"));
        }
    });

    // 不在 runtime 上下文里 → `blocking_send` 不会 panic。
    let tui_result = ys_tui_coding::run(view0, out_rx, request_tx, boundary_tx);

    // UI 退出已 drop `request_tx` / `boundary_tx` ⇒ app 线程 `recv()` 得 `None`；宽限先于读快照，让收尾中的 `/new` 有机会写入新值。
    rt.shutdown_timeout(APP_THREAD_GRACE);

    // 退出提示 `session: <id>` 落主屏（alt-screen 已恢复）。
    print_exit_notes(&session_path, &worktree);

    tui_result?;
    Ok(())
}

/// 解析 `attach` 的目标树路径与名字：无名时从受管工作树中选取（恰一棵则用它，0 棵 / 多棵报错并列出候选），调用方把该错误降级为共享工作区启动。
fn resolve_attach_target(
    cwd: &Path,
    name: Option<&str>,
) -> Result<(PathBuf, String), worktree::WorktreeError> {
    match name {
        Some(n) => worktree::attach_target(cwd, n).map(|p| (p, n.to_string())),
        None => {
            let repo = worktree::main_repo(cwd)?;
            let entries = worktree::list(&repo.root)?;
            match entries.as_slice() {
                [] => Err(worktree::WorktreeError::NoAttachTarget(
                    "本仓还没有工作树（NoAttachTarget）；先用 `ys-agent worktree create` 建一棵，\
                     再 `worktree attach <名字>`（省略名字 = 从候选里选用唯一一棵）"
                        .into(),
                )),
                [only] => Ok((only.path.clone(), only.name.clone())),
                many => {
                    let mut msg = format!(
                        "本仓有 {} 个工作树（NoAttachTarget），请指名其一后重试：",
                        many.len()
                    );
                    for e in many {
                        msg.push_str(&format!("\n  {}  {}", e.name, e.path.display()));
                    }
                    Err(worktree::WorktreeError::NoAttachTarget(msg))
                }
            }
        }
    }
}

/// 执行 `worktree list` / `remove` 后早退（不建 agent）：`remove` 失败即硬失败，`list` 结果写 stdout、仓库头写 stderr。
fn run_worktree_early(cmd: &WorktreeCmd, cwd: &Path) -> ! {
    match cmd {
        WorktreeCmd::List => {
            let listed = worktree::main_repo(cwd).and_then(|repo| {
                eprintln!("仓库：{}（{}）", repo.name, repo.root.display());
                worktree::list(&repo.root)
            });
            match listed {
                Ok(entries) => {
                    for e in entries {
                        let branch = e.branch.as_deref().unwrap_or("-");
                        let state = if e.dirty { "dirty" } else { "clean" };
                        println!("{}\t{}\t{}\t{}", e.name, e.path.display(), branch, state);
                    }
                    exit_with_debug(&mut None, 0);
                }
                Err(e) => {
                    eprintln!("列出 worktree 失败：{e}");
                    exit_with_debug(&mut None, 1);
                }
            }
        }
        WorktreeCmd::Remove { name, force } => {
            match worktree::main_repo(cwd)
                .and_then(|repo| worktree::remove(&repo.root, name, *force))
            {
                Ok(()) => {
                    eprintln!("已删除 worktree：{name}（分支 worktree-{name} 保留）");
                    exit_with_debug(&mut None, 0);
                }
                Err(e) => {
                    eprintln!("删除 worktree 失败：{e}");
                    eprintln!("退路：先 merge 该分支或清理未提交改动；确要丢弃可加 `--force`。");
                    exit_with_debug(&mut None, 1);
                }
            }
        }
        // `create` / `attach` 不早退（由 `main` 在进入本函数前单独处理）；此处不可达。
        WorktreeCmd::Create(_) | WorktreeCmd::Attach(_) => {
            unreachable!("Create / Attach 已由 main 提前处理，不应到达 run_worktree_early")
        }
    }
}

/// 按 `config.model` 构造主模型：空模型名 ⇒ `None`（模型名是必填字段，空名只会换来 400），让接线器进入「未配置模型」状态。
fn build_configured_model(
    cfg: &config::Config,
    trace: Option<&debug_log::ModelTraceRouter>,
) -> Option<Box<dyn ys_model::Model>> {
    let model_name = cfg.effective_model();
    if model_name.is_empty() {
        return None;
    }
    let base = cfg.api_base.as_ref()?;
    let key = cfg.api_key.as_ref()?;
    let compat = cfg.current_compat();
    let effective_effort = cfg.effective_reasoning_effort();
    let reasoning_effort = reasoning_effort_for(&compat, &model_name, effective_effort.as_deref());
    // 与 `reasoning_effort` 相互独立：`off` 不是 DeepSeek 的合法强度值（422），只能走 `thinking` 开关。
    let disable_thinking = cfg.disable_thinking();
    // `new` 自建 client（`owns_client == true`），故 `with_timeouts` 按配置重建带 `connect_timeout` 的 client。
    let retry = cfg.model_retry();
    let timeout = cfg.model_timeout();
    let mut model = OpenAICompatibleModel::new(OpenAICompatibleConfig {
        api_base: base.clone(),
        api_key: key.clone(),
        model: model_name,
        // 不设输出上限：交由 provider 自身的模型上限（`max_tokens: None` ⇒ 适配器整个字段不序列化）。
        max_tokens: None,
        temperature: Some(0.7),
        reasoning_effort,
        disable_thinking,
        compat,
    })
    .with_retry(RetryConfig {
        max_attempts: retry.max_attempts,
        base_delay_ms: retry.base_delay_ms,
        max_delay_ms: retry.max_delay_ms,
    })
    .with_timeouts(TimeoutConfig {
        connect_secs: timeout.connect_secs,
        idle_secs: timeout.idle_secs,
    })
    // 重试痕迹走 app 的 logging（ADR-0028 决策 7）：对 TUI 不可见、对排障可见；适配器绝不直接 print。
    .with_logger(std::sync::Arc::new(|msg: &str| crate::logging::log(msg)));
    if let Some(trace) = trace {
        model = model.with_trace(trace.callback());
    }
    // 网关接入要求（如 `x-opencode-session`）属传输层，由 provider 知识给出，不经方言配置。
    for (header, value) in cfg.request_headers() {
        model = model.with_extra_header(&header, &value);
    }
    Some(Box::new(model))
}

/// `-p` / `--json` 的启动与收尾：提示走 stderr（绝不能混进 stdout）、展开任务、建接线器、开 debug sink、跑回合、写穿 meta 后退出。
#[allow(clippy::too_many_arguments)]
fn run_one_shot(
    json: bool,
    task: String,
    rt: &tokio::runtime::Runtime,
    config: &config::Config,
    resume_path: Option<&Path>,
    sessions_dir: &Path,
    debug_flag: bool,
    stats_flag: bool,
    log_dir: Option<&logging::LogDir>,
    model_trace: Option<&debug_log::ModelTraceRouter>,
    tool_specs: &[(String, usize)],
    agent: &mut Agent,
    subagent: &subagent::SubagentSetup,
    factory: &assembly::AgentFactory,
    todo_store: &ys_tools_todo::TodoStore,
    memory: Option<&ys_tools_memory::MemoryStore>,
    hint: Option<&str>,
    worktree_handle: &app_loop::WorktreeHandle,
    channel: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    // 无 TUI → 启动期降级提示照旧走 stderr（设计 §5 输出三分）。
    if let Some(hint) = hint {
        eprintln!("{hint}");
    }
    // 与 TUI 的 `Request::Prompt` 同一套展开；标题素材在展开之前留底（C3）。
    let (raw_task, task) = raw_and_expanded_task(task, &config.skills);
    let (mut wiring, mut rx, stats_handle) = open_wiring(rt, config, resume_path, sessions_dir)?;
    attach_background_context(&mut wiring);
    persist_channel(rt, &mut wiring, channel);
    // `remember` 的 `source` 取当前会话 id：不挂后台上下文的入口由这里同步。
    factory.sync_session(ys_wiring::session_id_for(wiring.session_path()));
    if let Some(recovery) = wiring.take_recovery() {
        eprintln!("{}", capabilities::session_recovery_notice(recovery));
    }
    let debug_session_id = ys_wiring::session_id_for(wiring.session_path());
    let mut debug = open_run_debug(
        debug_flag,
        &wiring,
        log_dir,
        model_trace,
        config,
        tool_specs,
    );
    let mut observed_rounds = 0u32;
    // 自学习回路的两个跨回合计数器（一次 run 内跨回合累加；进程结束即丢）。
    let mut reflect_state = crate::reflect::ReflectState::default();
    // 用户显式说「记住 X」⇒ 当回合就学（不要等计数，M9）。判据用**展开前**的原文。
    let explicit = crate::reflect::is_explicit_request(&raw_task);
    let outcome = if json {
        rt.block_on(run_json_mode(
            agent,
            &mut wiring,
            &mut rx,
            task,
            config.max_turn_duration(),
            &stats_handle,
            stats_flag,
            config,
            Some(subagent),
            todo_store,
            memory,
            debug.as_mut(),
            &debug_session_id,
            &mut observed_rounds,
            &mut reflect_state,
            explicit,
        ))
    } else {
        rt.block_on(run_print_mode(
            agent,
            &mut wiring,
            &mut rx,
            task,
            config.max_turn_duration(),
            &stats_handle,
            stats_flag,
            config,
            Some(subagent),
            todo_store,
            memory,
            debug.as_mut(),
            &debug_session_id,
            &mut observed_rounds,
            &mut reflect_state,
            explicit,
        ))
    };
    let result = match outcome {
        Ok(result) => result,
        // 失败路径的退出也必须经过收尾：否则队列尾部与 `run_end` 会丢。
        Err(e) => {
            eprintln!("Error: {e:?}");
            exit_with_run_end(&mut debug, "RunFailed", observed_rounds, 1, None);
        }
    };
    finish_single_turn(
        rt,
        &mut wiring,
        &mut debug,
        worktree_handle,
        &raw_task,
        config,
        &result,
    )
}

/// 单回合模式的收尾：写穿 meta 后按预算 / 收场形态退出（`-p` / `--json` 同形，退出行 / meta 都从同一句柄读）。
#[allow(clippy::too_many_arguments)]
fn finish_single_turn(
    rt: &tokio::runtime::Runtime,
    wiring: &mut Wiring,
    debug: &mut Option<DebugSink>,
    worktree_handle: &app_loop::WorktreeHandle,
    raw_task: &str,
    config: &config::Config,
    result: &RunResult,
) -> ! {
    // 单回合模式不换工作区，但退出行 / meta 仍从同一句柄读（与 TUI 路径同源）。
    let binding = worktree_handle.get();
    if let Err(e) = rt.block_on(persist_single_turn(
        wiring,
        raw_task,
        config.provider.as_deref(),
        binding.as_ref(),
        Some(config.cwd.as_path()),
        result,
    )) {
        eprintln!("Error: {e:?}");
        exit_with_run_end(debug, "RunFailed", result.rounds, 1, Some(&result.usage));
    }
    // 预算到点 ⇒ 非零退出（正常完成路径退出码不变）。
    let code = single_turn_exit_code(result);
    exit_with_run_end(
        debug,
        "RunFinished",
        result.rounds,
        code,
        Some(&result.usage),
    );
}

/// 按模型名构造（subagent 的 `model` 参数 / 角色 `model:`）：端点口径由 `endpoint` 给出（可跨 provider）；未配置凭证 / 名字为空 ⇒ `None`，调用方必须 fail-closed，绝不回退到父模型。
fn build_named_model(
    cfg: &config::Config,
    endpoint: &config::ModelEndpoint,
    name: &str,
    effort: Option<&str>,
) -> Option<Box<dyn ys_model::Model>> {
    if name.is_empty() {
        return None;
    }
    // 方言与请求头按**归属 provider** 取：跨 provider 派发时不能沿用当前 provider 的。
    let compat = cfg.compat_for_endpoint(endpoint);
    let base = endpoint.api_base.clone();
    let key = endpoint.api_key.clone();
    // 角色 `effort` 优先于本 config 的有效强度（`/effort` > 角色 > 配置默认），与 `effective_reasoning_effort` 同源。
    let effective_effort = effort
        .map(str::to_owned)
        .or_else(|| cfg.effective_reasoning_effort());
    // 门控与折叠都按**本次构造的**模型名判：同一 provider 上的不同代际取值集合不同。
    let reasoning_effort = reasoning_effort_for(&compat, name, effective_effort.as_deref());
    let disable_thinking = cfg.disable_thinking();
    let retry = cfg.model_retry();
    let timeout = cfg.model_timeout();
    let mut model = OpenAICompatibleModel::new(OpenAICompatibleConfig {
        api_base: base,
        api_key: key,
        model: name.to_string(),
        // 同主工厂：不设输出上限，交由 provider 自身的模型上限。
        max_tokens: None,
        temperature: Some(0.7),
        reasoning_effort,
        disable_thinking,
        compat,
    })
    .with_retry(RetryConfig {
        max_attempts: retry.max_attempts,
        base_delay_ms: retry.base_delay_ms,
        max_delay_ms: retry.max_delay_ms,
    })
    .with_timeouts(TimeoutConfig {
        connect_secs: timeout.connect_secs,
        idle_secs: timeout.idle_secs,
    })
    .with_logger(std::sync::Arc::new(|msg: &str| crate::logging::log(msg)));
    for (header, value) in cfg.request_headers_for_endpoint(endpoint) {
        model = model.with_extra_header(&header, &value);
    }
    Some(Box::new(model))
}

/// 启动角色真值：`--agent` 压过 `--resume` meta（D14）；`meta_agent` 是会话 meta 的应写值，`--agent` 不动它。
fn resolve_start_role(
    config: &mut config::Config,
    roles: &[crate::roles::RoleDef],
    resume_meta: Option<&ys_session::SessionMeta>,
    flag_agent: Option<&str>,
) -> Option<crate::roles::RoleDef> {
    // `--agent <name>`：fail-closed（未知名 ⇒ 报错退出，**不进入回合**）；`general` / 空串 ⇒ 显式回 general。
    let flag_agent: Option<Option<String>> = match flag_agent.map(str::trim) {
        None => None,
        Some("") | Some("general") => Some(None),
        Some(name) => match crate::roles::find_main(roles, name) {
            Ok(def) => Some(Some(def.name.clone())),
            Err(e) => {
                eprintln!("{e}");
                exit_with_debug(&mut None, 1);
            }
        },
    };
    let (start_role, start_meta_agent) = match flag_agent {
        Some(Some(name)) => (Some(name), resume_meta.and_then(|m| m.agent.clone())),
        Some(None) => (None, resume_meta.and_then(|m| m.agent.clone())),
        None => {
            let recorded = resume_meta.and_then(|m| m.agent.clone());
            let resolved = match recorded.as_deref() {
                None => None,
                Some(name) => match crate::roles::find_main(roles, name) {
                    Ok(def) => Some(def.name.clone()),
                    Err(_) => {
                        eprintln!("记录的角色 `{name}` 已不存在，以 general 恢复");
                        None
                    }
                },
            };
            (resolved, recorded)
        }
    };
    config.current_agent = start_role.clone();
    config.meta_agent = start_meta_agent;
    let start_role_def = config
        .current_agent
        .as_deref()
        .and_then(|name| crate::roles::find_main(roles, name).ok());
    config.role_model = start_role_def.as_ref().and_then(|d| d.model.clone());
    config.role_effort = start_role_def
        .as_ref()
        .and_then(|d| d.effort.as_deref())
        .and_then(|s| s.parse().ok());
    start_role_def
}

/// 装配工厂 + 跨会话记忆：工具表 / `working_dir` / system prompt 三者同源于 `workspace`（先探测装工具，再由工具表派生提示词清单）。
#[allow(clippy::too_many_arguments)]
fn build_factory(
    config: &config::Config,
    web: WebConfig,
    catalogue: skills::Catalogue,
    limits: ys_component::RunLimits,
    subagents_dir: std::sync::Arc<subagent::SubagentsDir>,
    backgrounds: Option<&BackgroundContext>,
    resume_path: Option<&Path>,
    interactive: bool,
    workspace: &Path,
    roles: std::sync::Arc<Vec<crate::roles::RoleDef>>,
    no_sandbox: bool,
    channel: Option<&str>,
) -> (
    assembly::AgentFactory,
    Option<std::sync::Arc<ys_tools_memory::MemoryStore>>,
) {
    // 跨会话记忆三个模式都读真实路径（记忆的意义就是跨会话）；开关关 ⇒ `None`，不读不写盘。
    // 画像（`~/.yushan/USER.md`）单独挂：它不在 `memory_roots`（那两个根是 `.../memory/` 目录）。
    let memory = config.memory_enabled().then(|| {
        ys_tools_memory::MemoryStore::open_with_profile(
            &config::Config::memory_roots(workspace),
            config::user_profile_path(),
        )
    });
    let factory = assembly::AgentFactory::new(
        web,
        catalogue,
        limits,
        config.max_turn_duration(),
        subagents_dir,
        // 清单只有 TUI 落盘（`-p` / `--json` 是纯内存会话）；新会话文件名要等 `Wiring` 建好，故这里只给恢复路径。
        ys_tools_todo::TodoStore::open(if interactive { resume_path } else { None }),
        memory.clone(),
        roles,
        config.process_pool_limit(),
    );
    let factory = match backgrounds {
        Some(context) => factory.with_backgrounds(context.clone()),
        None => factory,
    };
    // 信道只由外部通道声明（如 weixin 桥的 `--channel weixin`）；终端下路为空，提示词一字不变。
    let factory = factory.with_channel(config::normalize_channel(channel));
    // `--no-sandbox` ⇒ `Some("off")`（压过 `config.toml` 的 sandbox 键）。
    let factory = factory.with_sandbox_override(no_sandbox.then(|| "off".to_string()));
    let factory = factory.with_result_budget(
        config
            .result_budget_bytes()
            .unwrap_or(ys_tool::READ_RESULT_BUDGET_BYTES),
    );
    (factory, memory)
}

/// help / version / init / 子命令帮助：在 `parse_args` 之后早退 ⇒ 不建 runtime、不读凭证、不进 TUI，且无凭证也能跑。
fn print_early_mode(mode: &Mode, config: Option<&Path>) {
    match mode {
        Mode::Help => {
            println!("{}", help::help_text());
            // 走进程退出的唯一落点：此时 debug sink 尚未建立，`None` 分支零副作用。
            exit_with_debug(&mut None, 0);
        }
        Mode::WorktreeHelp => {
            println!("{}", help::subcommand_help_text("worktree"));
            exit_with_debug(&mut None, 0);
        }
        Mode::InitHelp => {
            println!("{}", help::subcommand_help_text("init"));
            exit_with_debug(&mut None, 0);
        }
        Mode::SessionHelp => {
            println!("{}", help::subcommand_help_text("session"));
            exit_with_debug(&mut None, 0);
        }
        Mode::SessionList => run_session_list(&resolve_early_paths(config)),
        Mode::Version => {
            println!(
                "{}",
                concat!(env!("CARGO_BIN_NAME"), " ", env!("CARGO_PKG_VERSION"))
            );
            exit_with_debug(&mut None, 0);
        }
        Mode::Init => {
            let path = ys_config::ConfigPaths::resolve(config).config;
            match init::run(&path) {
                Ok(report) => {
                    print_init_report(&report);
                    exit_with_debug(&mut None, 0);
                }
                Err(e) => {
                    eprintln!("init failed: {e}");
                    exit_with_debug(&mut None, 1);
                }
            }
        }
        Mode::FsOp(args) => crate::fsop::run(args),
        _ => {}
    }
}

/// 早退路径的落点解析：`--config` 派生 → 旧 json 迁移 → `[paths]` 覆盖（与启动期同一套口径，但不建日志槽 / state）。
fn resolve_early_paths(config: Option<&Path>) -> ys_config::ConfigPaths {
    let mut paths = ys_config::ConfigPaths::resolve(config);
    for note in ys_config::ensure_migrated(&paths) {
        eprintln!("{note}");
    }
    let raw = std::fs::read_to_string(&paths.config).unwrap_or_default();
    match ys_config::ConfigDocument::parse(&raw) {
        Ok(doc) => paths.apply_overrides(&doc),
        // 坏配置不静默：说清退路，再按未覆盖的默认落点继续。
        Err(e) if paths.config.is_file() => {
            eprintln!("忽略 [paths] 覆盖（{} 解析失败：{e}）", paths.config.display());
        }
        Err(_) => {}
    }
    paths
}

/// `session [list]` 早退：清单走 stdout（`<id>\t<标题>`，mtime 倒序）、说明走 stderr。
fn run_session_list(paths: &ys_config::ConfigPaths) -> ! {
    let dir = paths.sessions.as_path();
    let entries = sessions::list(dir);
    eprintln!("会话目录：{}", dir.display());
    if entries.is_empty() {
        eprintln!("没有会话");
        exit_with_debug(&mut None, 0);
    }
    for entry in entries {
        println!("{}\t{}", entry.id, entry.title);
    }
    exit_with_debug(&mut None, 0);
}

/// `init` 的结果人话：路径 + 做了什么（写盘之外都走 stdout，失败走 stderr）。
fn print_init_report(report: &init::Report) {
    match report {
        init::Report::Created { path, options } => {
            println!("wrote {}", path.display());
            println!(
                "  [websearch] 填入 tavily_key / yuanbao_key / deepseek_key 之一即可用 websearch"
            );
            println!("  {options} 条其余可选项以注释列出，取消行首 `#` 即生效");
        }
        init::Report::Updated {
            path,
            added_keys,
            options,
        } => {
            println!("updated {}", path.display());
            if added_keys.is_empty() {
                println!("  [websearch] 键已齐全，未改动");
            } else {
                println!("  added [websearch] keys: {}", added_keys.join(", "));
            }
            println!("  {options} 条可选项仍为注释，取消行首 `#` 即生效");
        }
        init::Report::UpToDate { path } => {
            println!("{}", path.display());
            println!("  已包含全部可配置项，未做任何改动");
        }
    }
}

/// `worktree` 子命令的分流结果（`None` 字段 = 共享工作区）。
struct WorktreeStartup {
    name: Option<String>,
    path: Option<PathBuf>,
    note: Option<String>,
}

/// `worktree` 子命令分流，必须早于 skill 扫描：`create` / `attach` 改写 `config.cwd`，而 skill 根 / 提示词 / 工具三者都从它派生。
fn apply_worktree_cmd(
    cmd: Option<&WorktreeCmd>,
    mode: &Mode,
    config: &mut config::Config,
) -> WorktreeStartup {
    let mut startup = WorktreeStartup {
        name: None,
        path: None,
        note: None,
    };
    match cmd {
        Some(WorktreeCmd::Create(name)) => {
            let created = worktree::main_repo(&config.cwd)
                .and_then(|repo| worktree::create(&repo.root, name.as_deref()));
            match created {
                Ok(entry) => {
                    // 建树成功 ⇒ 与 `attach` 同点注入：工具 / 提示词 / skill 根都从新树派生。
                    startup.path = Some(entry.path.clone());
                    startup.name = Some(entry.name.clone());
                    config.cwd = entry.path.clone();
                    startup.note = stderr_is_human_facing().then(|| worktree_created_note(&entry));

                    // 起不了 TUI 就不起（管道 stdio 下 `enable_raw_mode` 必失败）：保持纯建树语义，打印结果后 exit 0。
                    if matches!(mode, Mode::Interactive) && !tui_available() {
                        eprintln!("{}", worktree_exit_line(&entry.name));
                        eprintln!("路径：{}", entry.path.display());
                        if let Some(branch) = &entry.branch {
                            eprintln!("分支：{branch}（未合并）");
                        }
                        eprintln!(
                            "非交互环境（stdin/stdout 不是终端），未启动 TUI；\
                             要在该树里开会话：ys-agent worktree attach {}",
                            entry.name
                        );
                        exit_with_debug(&mut None, 0);
                    }
                }
                Err(e) => {
                    // `create` 是显式动作 ⇒ **硬失败**（非零退出 + 明确原因 + 退路）。
                    eprintln!("创建 worktree 失败：{e}");
                    eprintln!(
                        "退路：确认当前目录在 git 仓库内、已安装 git；若提示路径已被登记，可 `git worktree prune` 后重试。"
                    );
                    exit_with_debug(&mut None, 1);
                }
            }
        }
        Some(WorktreeCmd::Attach(name)) => {
            match resolve_attach_target(&config.cwd, name.as_deref()) {
                Ok((path, resolved)) => {
                    // 主仓根须在改写 `config.cwd` **之前**取（改后 cwd 已是树根）。
                    let main_root = worktree::main_repo(&config.cwd).ok().map(|r| r.root);
                    startup.path = Some(path.clone());
                    config.cwd = path;
                    startup.name = Some(resolved);
                    // 项目级 `.yushan/`（skills / SYSTEM.md）是未跟踪文件，不随 `git worktree` 迁入 ⇒ 树内不可见。
                    if let Some(root) = main_root
                        && worktree::has_project_config(&root)
                    {
                        eprintln!(
                            "警告：本仓有项目级配置 `.yushan/`（skills / SYSTEM.md），\
                             但它不随 `git worktree` 迁入，本会话中不可见。"
                        );
                    }
                }
                Err(e) => {
                    // 显式降级（设计 §5.3-b）：响亮警告，保持共享工作区继续启动，不早退、不 panic。
                    eprintln!("警告：无法绑定工作树（{e}）");
                    eprintln!("将以共享工作区（{}）继续启动。", config.cwd.display());
                }
            }
        }
        Some(cmd) => run_worktree_early(cmd, &config.cwd),
        None => {}
    }
    startup
}

/// `--resume` 的工作区恢复：必须优先采用 meta 记录的工作区，绝不静默采用调用方 cwd（那会扩大可写根）；显式 create/attach 优先于记录。
fn restore_resume_workspace(
    explicit_binding: bool,
    startup: &mut WorktreeStartup,
    resume_meta: Option<&ys_session::SessionMeta>,
    config: &mut config::Config,
) {
    if explicit_binding {
        if let (Some(explicit), Some(recorded)) = (
            startup.path.as_deref(),
            resume_meta.and_then(|m| m.workspace.as_deref()),
        ) && !same_dir(explicit, recorded)
        {
            eprintln!(
                "注意：本会话记录的工作树为 {}，但已按显式指定的工作树使用 {}。",
                recorded.display(),
                explicit.display()
            );
        }
    } else if let Some(recorded) = resume_meta.and_then(|m| m.workspace.clone()) {
        if recorded.is_dir() {
            let name = recorded
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| recorded.display().to_string());
            eprintln!("已恢复到工作树：{name}（{}）", recorded.display());
            config.cwd = recorded.clone();
            startup.name = Some(name);
            startup.path = Some(recorded);
        } else {
            eprintln!(
                "记录的工作树已不存在（{}），本会话以共享工作区启动",
                recorded.display()
            );
        }
    }
}

/// 启动期扫描的产物：skill 目录、角色与启动角色、state.toml 与主题。
struct StartupScan {
    skill_diags: Vec<String>,
    catalogue: skills::Catalogue,
    role_diags: Vec<String>,
    roles: std::sync::Arc<Vec<crate::roles::RoleDef>>,
    start_role_def: Option<crate::roles::RoleDef>,
    state_store: state::StateStore,
    saved_state: state::AppState,
    theme: ThemeKind,
}

/// 启动期扫描 skill / 角色并读 `state.toml`；诊断不在这里打印，走启动期提示通道。
fn scan_startup(
    config: &mut config::Config,
    agent_flag: Option<&str>,
    resume_meta: Option<&ys_session::SessionMeta>,
    state_path: PathBuf,
) -> StartupScan {
    // 启动期扫描 skill：根顺序即优先级（project 在前）。
    let skill_roots = config::Config::default_skill_roots(&config.cwd);
    let skill_diags = config.load_skills(&skill_roots);

    // 目录归一（去重 project > user + 按 command 升序 + 预算收束）一次，供系统提示段与 `/` 浮层共用；`omitted` 写回 config。
    let catalogue = skills::catalogue(config.skills.clone(), skills::Budget::default());
    config.skills_omitted = catalogue.omitted;

    // 角色扫描：两层根一次；诊断进启动期提示通道（绝不 print from roles），坏定义只让那一条失效。
    let agent_roots = config::Config::default_agent_roots(&config.cwd);
    let (role_defs, role_diags) = crate::roles::scan(&agent_roots);
    let roles: std::sync::Arc<Vec<crate::roles::RoleDef>> = std::sync::Arc::new(role_defs);
    let start_role_def = resolve_start_role(config, &roles, resume_meta, agent_flag);

    // 从 state.toml 加载已保存的会话状态（路径来自 `--config` 派生）
    let state_store = state::StateStore::with_path(state_path);
    let saved_state = state_store.load();
    // 主题是全局偏好（`/new` 不重置、`/resume` 不跟会话变）⇒ 只从 `state.toml` 取，不看 resume meta。
    let theme: ThemeKind = saved_state
        .theme
        .as_deref()
        .and_then(|s| ThemeKind::from_str(s).ok())
        .unwrap_or_default();
    StartupScan {
        skill_diags,
        catalogue,
        role_diags,
        roles,
        start_role_def,
        state_store,
        saved_state,
        theme,
    }
}

/// 注册两个 model factory（主模型 / 按模型名），并在 debug 开启时建适配器尝试读数路由器。
fn configure_model_factories(
    config: &mut config::Config,
    debug: bool,
) -> Option<debug_log::ModelTraceRouter> {
    // 适配器尝试读数只在 debug 实际开启时注入：关闭路径保持零文件、零线程、零额外分配。
    let model_trace = debug_log::debug_enabled(debug).then(debug_log::ModelTraceRouter::new);
    // 注册 model factory（适配器特有的构建逻辑）
    let trace_for_main = model_trace.clone();
    config.set_model_factory(move |cfg| build_configured_model(cfg, trace_for_main.as_ref()));
    // 按模型名构造（subagent 的 `model` 参数）。
    config.set_model_factory_for(build_named_model);
    model_trace
}

/// 启动期模型解析：按优先级链写回 `config`（`config.toml` 的 `[providers]` / resume meta / `state.toml` / 首个有凭证）、恢复思考档位，并在缺模型名时拉一次目录；返回目录不可用时的降级提示。
fn resolve_startup_models(
    rt: &tokio::runtime::Runtime,
    config: &mut config::Config,
    resume_meta: Option<&ys_session::SessionMeta>,
    saved_state: &state::AppState,
    interactive: bool,
    cli_model: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(choice) = resolve_model_from_meta(config, resume_meta, Some(saved_state)) {
        crate::apply_model_choice(config, choice);
    }
    // `--model <name>` 是显式旗标，**压过**上面恢复出的所有档（resume meta / state.toml / 首个有凭证）。
    if let Some(model) = cli_model {
        config.user_model = Some(model.to_string());
        config.model = model.to_string();
    }
    // 思考档位随会话恢复，必须在 model factory 注册与首次 `build_model()` 之前。
    restore_effort_from_meta(config, resume_meta);

    // 仍无模型名而端点凭证齐全 ⇒ 同步拉一次 `/v1/models` 取第一条：这是启动期唯一可能等网络的路径；拉不到则交互式降级、一次性硬失败。
    let mut catalog_hint: Option<String> = None;
    if config.effective_model().is_empty() && config.is_configured() {
        let base = config.api_base.clone().unwrap_or_default();
        let key = config.api_key.clone().unwrap_or_default();
        let result = rt.block_on(provider::ProviderRegistry::fetch_models(&base, &key));
        catalog_hint = apply_startup_catalog(config, &base, result, interactive)?;
    }

    // `-p` / `--json` 同步拉一次目录：单回合跑完即退，后台拉来不及送达，否则窗口会停在兜底值；失败不致命（静默降级，只落日志）。
    if !interactive
        && let (Some(base), Some(key)) = (config.api_base.clone(), config.api_key.clone())
        && !base.is_empty()
    {
        match rt.block_on(provider::ProviderRegistry::fetch_models(&base, &key)) {
            provider::FetchModelsResult::Success(models) if !models.is_empty() => {
                seed_catalog_only(config, &base, models);
            }
            provider::FetchModelsResult::Success(_) => {
                // 空目录视同拉不到（与 `fetch_all` 的处理一致）。
            }
            provider::FetchModelsResult::AuthError(e) => {
                crate::logging::log(&format!("model refresh {base}: auth error: {e}"));
            }
            provider::FetchModelsResult::NetworkError(e) => {
                crate::logging::log(&format!("model refresh {base}: network error: {e}"));
            }
        }
    }
    Ok(catalog_hint)
}

/// 装配期的全部产物：工厂、工具表 / agent、启动期提示与工作区绑定句柄。
struct StartupAssembly {
    factory: assembly::AgentFactory,
    memory: Option<std::sync::Arc<ys_tools_memory::MemoryStore>>,
    todo_store: std::sync::Arc<ys_tools_todo::TodoStore>,
    agent: Agent,
    subagent: subagent::SubagentSetup,
    exec: ys_tools_basic::Exec,
    tool_specs: Vec<(String, usize)>,
    hint: Option<String>,
    worktree_handle: app_loop::WorktreeHandle,
    backgrounds: Option<BackgroundContext>,
}

/// 装配期插件折表（需 tokio runtime）：全部 adapter 插件贡献工具声明，`App` 用完即弃。
fn fold_plugins(
    factory: &assembly::AgentFactory,
    todo: &std::sync::Arc<ys_tools_todo::TodoStore>,
    memory: Option<&std::sync::Arc<ys_tools_memory::MemoryStore>>,
    workspace: &Path,
    rt: &tokio::runtime::Handle,
) -> Result<crate::plugin_assembly::PluginTools, Box<dyn std::error::Error>> {
    let sandbox_config = crate::config::Config::configured_sandbox();
    let credential_paths = crate::config::Config::configured_credential_paths();
    let opts = factory.probe_opts(None, sandbox_config.as_deref(), credential_paths.as_deref());
    let probe = factory.probe_for(&workspace, &opts);
    Ok(rt.block_on(crate::plugin_assembly::fold_plugin_tools(
        crate::plugin_assembly::PluginInputs {
            workspace: &workspace,
            probe: &probe,
            result_budget: factory.result_budget(),
            backgrounds: factory.backgrounds(),
            web: factory.web(),
            todo,
            subagent_results: &factory.subagent_results(),
            memory: memory.map(|store| (store, factory.session_slot())),
        },
    ))?)
}

/// 后台命令上下文：注册表建一次随工厂冻结、随接线器共享，与唯一名额池同生命周期。
fn assemble_backgrounds(interactive: bool, bg_root: &Path) -> Option<BackgroundContext> {
    if !interactive {
        return None;
    }
    // 池已在装配期按 `[runtime].max_processes` 定死（`assemble_startup` 先建）；这里只能取同一把，不得再传上限。
    let pool = crate::post_turn::process_pool(ys_tools_basic::process_pool::DEFAULT_MAX_PROCESSES);
    let reactor = crate::post_turn::process_reactor();
    let tasks = std::sync::Arc::new(BackgroundTasks::with_process_pool(
        bg_root.to_path_buf(),
        BgLimits::default(),
        Some(Arc::clone(&pool)),
        reactor,
    ));
    // 完成正文的渲染回调（进程级装一次）：未装载时清扫不投递（回 `Pending`）。
    tasks.set_completion_renderer(ys_tools_basic::render_completion);
    let context = BackgroundContext::new(
        tasks,
        // 初值只是占位 —— 真正的会话 id 由接线器挂载上下文时写入（工具运行时读槽）。
        SessionSlot::new("startup"),
    );
    // 进程级单例：退出路径也要用它清理（退出原语不跑析构）。
    let _ = BACKGROUNDS.set(context.clone());
    Some(context)
}

/// 装配工厂与 agent（工具表 / `working_dir` / system prompt 三者同源于 `workspace`），并汇总启动期提示。
#[allow(clippy::too_many_arguments)]
fn assemble_startup(
    config: &config::Config,
    interactive: bool,
    catalogue: skills::Catalogue,
    limits: ys_component::RunLimits,
    resume_path: Option<&Path>,
    roles: std::sync::Arc<Vec<crate::roles::RoleDef>>,
    start_role_def: Option<&crate::roles::RoleDef>,
    skill_diags: &[String],
    role_diags: &[String],
    catalog_hint: Option<String>,
    worktree: &WorktreeStartup,
    no_sandbox: bool,
    channel: Option<&str>,
    paths: &ys_config::ConfigPaths,
    rt: &tokio::runtime::Handle,
) -> Result<StartupAssembly, Box<dyn std::error::Error>> {
    let workspace = config.cwd.clone();
    // web 配置与模型配置无关：搜索后端取自 `config.toml` 的 `websearch` 段，落盘目录来自 `ConfigPaths`。
    let (fetched, fetched_note) = ys_tools_web::resolve_fetched_dir(Some(&paths.fetched));
    // 配额账本落 `<root>/websearch-quota.json`（`--config` 时随它派生）；记账失败只走日志。
    let web = WebConfig::from_config(config.websearch().clone(), fetched, fetched_note)
        .with_quota_path(paths.quota.clone())
        .with_logger(std::sync::Arc::new(|msg: &str| crate::logging::log(msg)));
    // 清理只在启动期显式发生一次，不进工厂：工厂每次 `build`（含 `/resume` 重建）都会跑，清理塞进去会重复删用户数据。
    sweep_fetched(&web, FETCHED_MAX_AGE);
    let subagents_dir = std::sync::Arc::new(subagent::SubagentsDir::from_paths(
        paths.subagents.clone(),
        paths.explicit.contains(&"subagents"),
    ));
    // 产物目录清理：只清 Primary 档的超龄文件（`[paths].subagents` 显式指定则只写不删）。
    subagents_dir.sweep_old();

    // 唯一名额池在启动期定死；宿主旁路（git / worktree / ulimit 探测）与 Exec 共用这一把。
    crate::post_turn::process_pool(config.process_pool_limit());
    let backgrounds = assemble_backgrounds(interactive, &paths.bg);
    // 落盘目录清理：只删超龄文件（默认档可能被同机并行的另一实例共用），与是否挂载无关。
    sweep_bg_root(&paths.bg, BG_MAX_AGE);

    let (factory, memory) = build_factory(
        config,
        web,
        catalogue,
        limits,
        subagents_dir,
        backgrounds.as_ref(),
        resume_path,
        interactive,
        &workspace,
        roles,
        no_sandbox,
        channel,
    );
    // 清单真值的生产路径句柄：`todo` 工具持的就是这份 `Arc`（`Arc` 身份不变，改名不影响已发出的句柄）。
    let todo_store = factory.todo();
    let plugin_tools = fold_plugins(&factory, &todo_store, memory.as_ref(), &workspace, rt)?;
    // 一次装配：工具表 / working_dir / system prompt 三者同源于 `workspace`。
    let assembly::BuiltAgent {
        agent,
        subagent,
        limits: agent_limits,
        hint: tool_hint,
        exec,
        tool_specs,
        ..
    } = factory.build_role_with_plugins(&workspace, start_role_def, Some(plugin_tools))?;

    // 启动期提示合并成一条（多行、绝不互相覆盖）：TUI → `Outbound::Output`，`-p` / `--json` → stderr。
    let memory_hint = memory.as_ref().and_then(|store| store.take_degraded_hint());
    let hint = startup_hints(
        tool_hint,
        skill_diags,
        role_diags,
        custom_prompt_note(&workspace, config.skills.len()),
        fixed_cost_note(&agent_limits),
        memory_hint,
        &config.cwd,
    );

    // 建树告知并入同一条启动期提示：不进 stderr，因为 TUI 起屏前写 stderr 会在退出 alt-screen 后变成残渣。
    let hint = with_worktree_note(hint, worktree.note.clone());

    // 目录拉不到的降级告知（仅 TUI；一次性模式已在模型解析处硬失败）放在最前。
    let hint = with_catalog_hint(hint, catalog_hint);

    // 工作区绑定快照：运行期可变（会话内 `/resume` 切树），故退出行与回合末 meta 都经此句柄读。
    let worktree_binding = worktree
        .name
        .clone()
        .zip(worktree.path.clone())
        .map(|(name, path)| app_loop::WorktreeBinding { name, path });
    let worktree_handle = app_loop::WorktreeHandle::new(worktree_binding);

    Ok(StartupAssembly {
        factory,
        memory,
        todo_store,
        agent,
        subagent,
        exec,
        tool_specs,
        hint,
        worktree_handle,
        backgrounds,
    })
}

/// 启动期路径与配置：派生落点 → 旧 json 迁移 → `[paths]` 覆盖 → 日志槽 / 工作树根 → 读 `config.toml`。
fn init_startup_paths_and_config(
    args: &Args,
) -> Result<(ys_config::ConfigPaths, Option<String>, config::Config), Box<dyn std::error::Error>> {
    // 路径派生 + 旧 json 迁移 + 读 `config.toml`（不读任何环境变量）。
    let mut paths = ys_config::ConfigPaths::resolve(args.config.as_deref());
    for note in ys_config::ensure_migrated(&paths) {
        logging::log(&note);
    }
    // `[paths]` 覆盖项（绝对路径才收）在迁移之后读：日志目录也要跟着它。
    if let Ok(doc) = ys_config::ConfigDocument::parse(
        &std::fs::read_to_string(&paths.config).unwrap_or_default(),
    ) {
        paths.apply_overrides(&doc);
    }
    logging::set_log_dir(
        paths.logs.clone(),
        if args.config.is_some() || paths.explicit.contains(&"logs") {
            logging::LogDirSource::Override
        } else {
            logging::LogDirSource::Default
        },
    );
    // 画像落点随 `--config` 派生（与其它落点同源）；未设 `--config` 时它也是 `~/.yushan/USER.md`。
    config::set_user_profile_path(paths.user_profile.clone());
    let channel = config::normalize_channel(args.channel.as_deref());
    let mut config = config::Config::from_paths(&paths)?;
    if let Some(model) = args.model.as_deref() {
        config.model = model.to_string();
    }
    // `[logging]` 段写进 debug 进程级槽：`debug_enabled` / `ArgsMode` 此后不再读 env。
    debug_log::set_debug_config(
        config.logging_debug().unwrap_or(true),
        debug_log::ArgsMode::parse(config.logging_debug_args()),
    );
    Ok((paths, channel, config))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 中文按 UTF-8 写到控制台；Windows 默认代码页 936(GBK) 会把它们显示成乱码。
    set_console_utf8();
    // 模式与 `--resume` 必须在一切之前确定（决定事件消费者 / sink / 会话形态）。
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = parse_args(&argv)?;

    print_early_mode(&args.mode, args.config.as_deref());

    // 登记本可执行文件：文件类工具的 `__fsop` 子进程就是它。拿不到自身路径 ⇒ 沙箱下文件工具 fail-closed。
    match std::env::current_exe() {
        Ok(exe) => crate::fsop::install_exe(exe),
        Err(_) => crate::fsop::mark_unresolved(),
    }

    let (paths, channel, mut config) = init_startup_paths_and_config(&args)?;
    // 唯一名额池必须在这里定死（而不是在 `assemble_startup`）：更早的 `apply_worktree_cmd` 会派生 git，它也取名额，谁先调到谁定上限。
    let _ = crate::post_turn::process_pool(config.process_pool_limit());

    // 共享工作区（进程启动目录）：必须在 `attach` 改写 `config.cwd` 之前捕获 —— 会话内切回「无工作区记录」的会话时只能用它。
    let shared_workspace = config.cwd.clone();

    // 用户是否显式指定了工作树（`create` / `attach`）：显式者优先于 meta 记录，哪怕结果是回退到共享工作区。
    let explicit_binding = matches!(
        &args.worktree,
        Some(WorktreeCmd::Create(_) | WorktreeCmd::Attach(_))
    );
    let mut worktree = apply_worktree_cmd(args.worktree.as_ref(), &args.mode, &mut config);

    // 进程级 help / worktree 子命令已早退；此处做一次启动期保留清理（不依赖 debug 开关，且在任何 sink 创建之前）。
    let resolved_log_dir = logging::resolve_log_dir();
    debug_log::sweep_default_logs(resolved_log_dir.as_ref());

    // 会话目录 + `--resume` 解析必须在模型解析与 skill 扫描之前：meta 参与模型选择，且其工作区要在此注入 `config.cwd`。
    let sessions_dir = paths.sessions.clone();
    let (resume_path, resume_meta) = resolve_resume(&args.resume, &sessions_dir);

    restore_resume_workspace(
        explicit_binding,
        &mut worktree,
        resume_meta.as_ref(),
        &mut config,
    );

    let scan = scan_startup(
        &mut config,
        args.agent.as_deref(),
        resume_meta.as_ref(),
        paths.state.clone(),
    );

    // 模型解析（完整凭证 > resume meta > state.toml > 首个有凭证），整条链是纯函数供启动期与运行期 `/resume` 共用。
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads(config.worker_threads()))
        .enable_all()
        .build()?;

    let catalog_hint = resolve_startup_models(
        &rt,
        &mut config,
        resume_meta.as_ref(),
        &scan.saved_state,
        matches!(args.mode, Mode::Interactive),
        args.model.as_deref(),
    )?;

    // 窗口配置接线必须在 provider 恢复之后（`context_window()` 按 `config.model` 查表，恢复逻辑会改写它）。
    let limits = resolve_limits(&config);
    let model_trace = configure_model_factories(&mut config, args.debug);

    let asm = assemble_startup(
        &config,
        matches!(args.mode, Mode::Interactive),
        scan.catalogue,
        limits,
        resume_path.as_deref(),
        scan.roles,
        scan.start_role_def.as_ref(),
        &scan.skill_diags,
        &scan.role_diags,
        catalog_hint,
        &worktree,
        args.no_sandbox,
        channel.as_deref(),
        &paths,
        rt.handle(),
    )?;

    dispatch_mode(
        args,
        rt,
        config,
        scan.state_store,
        scan.theme,
        asm,
        resume_path,
        sessions_dir,
        shared_workspace,
        resolved_log_dir,
        model_trace,
        channel,
    )
}

/// 把控制台输出代码页切成 UTF-8（Windows）；失败也不影响运行。
#[cfg(windows)]
fn set_console_utf8() {
    // SAFETY: 只改本进程控制台的代码页，无指针、无内存读写。
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleOutputCP(65001);
        windows_sys::Win32::System::Console::SetConsoleCP(65001);
    }
}

#[cfg(not(windows))]
fn set_console_utf8() {}

/// 按模式分派：`-p` / `--json` 走一次性，其余走 TUI（`Help` / `Version` 已在 `main` 早退）。
#[allow(clippy::too_many_arguments)]
fn dispatch_mode(
    args: Args,
    rt: tokio::runtime::Runtime,
    config: config::Config,
    state_store: state::StateStore,
    theme: ThemeKind,
    mut asm: StartupAssembly,
    resume_path: Option<PathBuf>,
    sessions_dir: PathBuf,
    shared_workspace: PathBuf,
    resolved_log_dir: Option<logging::LogDir>,
    model_trace: Option<debug_log::ModelTraceRouter>,
    channel: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let json = matches!(&args.mode, Mode::Json(_));
    match args.mode {
        Mode::Print(task) | Mode::Json(task) => run_one_shot(
            json,
            task,
            &rt,
            &config,
            resume_path.as_deref(),
            &sessions_dir,
            args.debug,
            args.stats,
            resolved_log_dir.as_ref(),
            model_trace.as_ref(),
            &asm.tool_specs,
            &mut asm.agent,
            &asm.subagent,
            &asm.factory,
            &asm.todo_store,
            asm.memory.as_deref(),
            asm.hint.as_deref(),
            &asm.worktree_handle,
            channel.as_deref(),
        )?,
        Mode::Interactive => {
            // TUI 模式下提示走 transcript 而非 stderr：起屏前写 stderr 的行会在退出 alt-screen 后成为残渣。
            run_interactive(
                rt,
                config,
                state_store,
                theme,
                asm.agent,
                asm.subagent,
                asm.factory,
                asm.exec,
                asm.hint,
                sessions_dir,
                resume_path,
                asm.worktree_handle,
                shared_workspace,
                args.debug,
                resolved_log_dir.as_ref(),
                model_trace,
                asm.tool_specs,
                asm.backgrounds,
                channel,
            )?;
        }
        // `main` 在 `parse_args` 之后立即打印并退出，不应到达此处。
        Mode::Help | Mode::WorktreeHelp | Mode::InitHelp | Mode::SessionHelp => {
            unreachable!("Help 已由 main 提前处理，不应到达此处")
        }
        Mode::SessionList => unreachable!("SessionList 已由 main 提前处理，不应到达此处"),
        Mode::Version => unreachable!("Version 已由 main 提前处理，不应到达此处"),
        Mode::Init => unreachable!("Init 已由 main 提前处理，不应到达此处"),
        Mode::FsOp(_) => unreachable!("FsOp 已由 main 提前处理，不应到达此处"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    use ys_core::{ContentBlock, Message, Role, StopReason, ToolCall, ToolCallId, Usage};
    use ys_model::MockModel;
    use ys_protocol::Source;
    use ys_tools_web::FetchedDir;

    use crate::provider::AuthEntry;
    use crate::test_env::{EnvRestore, env_lock};

    /// 进程内唯一临时目录（含原子序号 + `process::id()`）：`SystemTime::as_nanos()` 在 macOS 只到微秒级，并行测试会撞名互删。
    fn unique_tmp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_sweep_{tag}_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `log_line` 只写传入的冻结路径，绝不回头读日志槽（写入点多在装配之后，槽可能已被改掉）。
    #[test]
    fn log_line_writes_only_the_frozen_path() {
        let _guard = env_lock();
        let frozen = unique_tmp_dir("log_frozen");
        let bait = unique_tmp_dir("log_bait");
        let _slot =
            crate::logging::LogDirGuard::set(bait.clone(), crate::logging::LogDirSource::Override);

        let target = frozen.join("yushan.log");
        log_line(Some(&target), "frozen-line");

        let written = std::fs::read_to_string(&target).unwrap_or_default();
        assert!(
            written.contains("frozen-line"),
            "冻结路径应收到这一行：{written}"
        );
        let leaked = std::fs::read_to_string(bait.join("yushan.log")).unwrap_or_default();
        assert!(
            !leaked.contains("frozen-line"),
            "写入点不得回头读环境变量（泄漏进了 {bait:?}）：{leaked}"
        );

        let _ = std::fs::remove_dir_all(&frozen);
        let _ = std::fs::remove_dir_all(&bait);
    }

    /// `log_line(None, ..)` 静默跳过，不从日志槽兜底（否则「不落诊断」这个契约无法表达）。
    #[test]
    fn log_line_none_writes_nothing() {
        let _guard = env_lock();
        let bait = unique_tmp_dir("log_none");
        let _slot =
            crate::logging::LogDirGuard::set(bait.clone(), crate::logging::LogDirSource::Override);

        log_line(None, "should-not-appear");

        let leaked = std::fs::read_to_string(bait.join("yushan.log")).unwrap_or_default();
        assert!(
            !leaked.contains("should-not-appear"),
            "`None` 表示不落诊断，不得回退到环境变量：{leaked}"
        );
        let _ = std::fs::remove_dir_all(&bait);
    }

    /// 在 `dir` 下写一个超龄（`set_modified` 拨到 8 天前）且文件名符合落盘命名形状的文件：名字取自落盘实现的唯一定义，否则 `sweep` 认不出它会假绿。
    fn write_aged_fetched(dir: &Path, final_url: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(ys_tools_web::fetched_file_name(final_url));
        let file = std::fs::File::create(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60))
            .unwrap();
        path
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// 按调用序应答的模型替身：首回合留 `pending` 清单项 ⇒ 判据放行；追问回合标 `completed` ⇒ `AllDone` 收场（回合分岔看末条是否 `Role::Harness`）。
    #[derive(Default, Clone)]
    struct ScriptedModel {
        main_calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ys_model::Model for ScriptedModel {
        fn model_id(&self) -> &str {
            "scripted"
        }

        async fn complete(
            &self,
            request: ys_model::ModelRequest,
            _sink: &mut dyn ys_model::ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            let text = |s: &str| Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text { text: s.into() }],
            };
            let n = self.main_calls.fetch_add(1, Ordering::SeqCst);
            // 追问回合的输入是清单注入（`Role::Harness`），它在会话末尾。
            let follow_up = matches!(
                request.messages.last().map(|m| &m.role),
                Some(Role::Harness)
            );
            let status = if follow_up { "completed" } else { "pending" };
            let (message, finish_reason) = match (follow_up, n % 2) {
                (_, 0) => (
                    Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: ToolCallId(format!("t{n}")),
                            name: "todo".into(),
                            arguments: serde_json::json!({
                                "todos": [{"content": "写文档", "status": status}]
                            }),
                        }],
                    },
                    ys_model::FinishReason::ToolCalls,
                ),
                (_, _) => (text("done"), ys_model::FinishReason::Stop),
            };
            Ok(ys_model::ModelResponse {
                message,
                usage: Usage::default(),
                finish_reason,
            })
        }
    }

    /// 测试用默认 limits —— `build_agent` 现在必须显式收一个（U6b 接线）。
    fn default_limits() -> ys_component::RunLimits {
        ys_component::RunLimits::default()
    }

    fn env(event: AgentEvent) -> Envelope {
        Envelope::new(Source::agent(), 0, event)
    }

    /// 压缩 / 截断边界事件必须落成独立记录，普通逐轮事件不得被这条路径重复记录。
    #[test]
    fn special_events_map_to_debug_records() {
        let compacted = special_event_record(&env(AgentEvent::ContextCompacted {
            estimated_tokens_before: 10_000,
            estimated_tokens_after: 4_000,
            summarized: 12,
            kept: 3,
        }))
        .expect("压缩完成应有记录");
        assert_eq!(compacted.ev, "context_compacted");
        assert_eq!(compacted.fields["estimated_delta"], 6_000);
        assert_eq!(compacted.fields["summarized"], 12);
        assert_eq!(compacted.fields["kept"], 3);

        let failed = special_event_record(&env(AgentEvent::ContextCompactionFailed {
            reason: "boom".into(),
        }))
        .expect("压缩失败应有记录");
        assert_eq!(failed.ev, "context_compaction_failed");
        assert_eq!(failed.fields["reason"], "boom");

        let truncated = special_event_record(&env(AgentEvent::ResponseTruncated {
            dropped_tool_calls: 2,
        }))
        .expect("截断应有记录");
        assert_eq!(truncated.ev, "response_truncated");
        assert_eq!(truncated.fields["dropped_tool_calls"], 2);

        let discarded = special_event_record(&env(AgentEvent::ModelStreamDiscarded {
            reason: "provider stream error".into(),
        }))
        .expect("整次尝试被丢弃应有记录（屏上那半句已作废，否则无法归因）");
        assert_eq!(discarded.ev, "model_stream_discarded");
        assert_eq!(discarded.fields["reason"], "provider stream error");

        // 超长 `reason`：压掉换行并截到字符上界，不能让一个巨型响应体把一行刷爆。
        let huge = format!("line1\nline2 {}", "æ¼¢".repeat(500));
        let huge_record =
            special_event_record(&env(AgentEvent::ModelStreamDiscarded { reason: huge }))
                .expect("超长 reason 仍应有记录");
        let clipped = huge_record.fields["reason"].as_str().unwrap();
        assert!(!clipped.contains('\n'), "记录里不得残留换行：{clipped}");
        assert_eq!(
            clipped.chars().count(),
            DISCARD_REASON_MAX_CHARS + 1,
            "应截到上界 + 省略号：{clipped}"
        );
        assert!(clipped.ends_with('…'), "截断必须可见地标明：{clipped}");

        // 增量事件不产记录 —— 只记段、不记增量。
        assert!(special_event_record(&env(delta("x"))).is_none());
    }

    /// `message_bytes` 对 `Image` 块计**路径长度**而非读图（图片的真实开销由 `ys_loop::token` 的固定估算承担）。
    #[test]
    fn u9_message_bytes_counts_image_path_only() {
        let msg = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "看图".into(),
                },
                ContentBlock::Image {
                    path: "/tmp/a.png".into(),
                    detail: Some(ys_core::ImageDetail::High),
                },
                ContentBlock::Image {
                    path: "/tmp/b.png".into(),
                    detail: None,
                },
            ],
        };
        assert_eq!(
            message_bytes(&msg),
            "看图".len() + "/tmp/a.png".len() + "/tmp/b.png".len(),
            "图片块只计路径字节（档位不参与）"
        );
        // 同一张图换档位 ⇒ 字节数不变：`detail` 不是文本内容。
        let other = Message {
            role: Role::User,
            content: vec![ContentBlock::Image {
                path: "/tmp/a.png".into(),
                detail: Some(ys_core::ImageDetail::Original),
            }],
        };
        assert_eq!(message_bytes(&other), "/tmp/a.png".len());
    }

    fn delta(text: &str) -> AgentEvent {
        AgentEvent::ModelTextDelta {
            text: text.to_string(),
        }
    }

    fn finished() -> AgentEvent {
        AgentEvent::RunFinished {
            stop_reason: StopReason::Completed,
            usage: Usage::default(),
            rounds: 1,
        }
    }

    /// 记录每次 `write` 调用的 writer：`flush` 不计入 `write_calls`，否则无法区分写出次数与冲刷次数。
    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        write_calls: usize,
    }

    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.write_calls += 1;
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// 1. `-p <任务>` → Print。
    #[test]
    fn parse_p_single_arg() {
        assert_eq!(
            parse_args(&s(&["-p", "hello"])).unwrap(),
            Args {
                mode: Mode::Print("hello".into()),
                stats: false,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
    }

    /// 2. `--json <任务...>` → Json，多参数 join。
    #[test]
    fn parse_json_joins_remaining_args() {
        assert_eq!(
            parse_args(&s(&["--json", "do", "x"])).unwrap(),
            Args {
                mode: Mode::Json("do x".into()),
                stats: false,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
    }

    /// 3. 无 flag → Interactive。
    #[test]
    fn parse_no_flag_is_interactive() {
        assert_eq!(
            parse_args(&[]).unwrap(),
            Args {
                mode: Mode::Interactive,
                stats: false,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
    }

    /// 4. `-p` 后无参数 → Err。
    #[test]
    fn parse_p_without_task_errors() {
        let err = parse_args(&s(&["-p"])).unwrap_err();
        assert!(err.contains("-p"), "err = {err}");
    }

    /// 5. `--json` 后无参数 → Err。
    #[test]
    fn parse_json_without_task_errors() {
        let err = parse_args(&s(&["--json"])).unwrap_err();
        assert!(err.contains("--json"), "err = {err}");
    }

    /// 补充：未知 flag（首位置）→ Err；但任务文本里的 `-` 开头不受影响。
    #[test]
    fn parse_unknown_flag_errors_but_task_text_is_verbatim() {
        assert!(parse_args(&s(&["--nope"])).is_err());
        // 任务文本以 `-` 开头（非首位置）仍原样保留
        assert_eq!(
            parse_args(&s(&["-p", "--help", "me"])).unwrap().mode,
            Mode::Print("--help me".into())
        );
    }

    /// 三种触发形态（`--help` / `-h` / 裸词 `help`）在**首个位置**都得到 [`Mode::Help`]。
    #[test]
    fn parse_help_flag_and_alias_and_bare_word() {
        for argv in [s(&["--help"]), s(&["-h"]), s(&["help"])] {
            assert_eq!(
                parse_args(&argv).unwrap().mode,
                Mode::Help,
                "argv = {argv:?}"
            );
        }
    }

    /// 回归护栏：`--help` 只在首个参数位置判定模式 flag，之后它属任务文本（与 `--stats` 同一套剥离规则）。
    #[test]
    fn parse_help_is_only_a_leading_mode_flag() {
        assert_eq!(
            parse_args(&s(&["-p", "--help", "me"])).unwrap().mode,
            Mode::Print("--help me".into())
        );
        assert_eq!(
            parse_args(&s(&["--json", "--help", "me"])).unwrap().mode,
            Mode::Json("--help me".into())
        );
        // worktree 子命令认 help：`--help` / `-h` / `help` 早退打印子命令帮助
        assert_eq!(
            parse_args(&s(&["worktree", "--help"])).unwrap().mode,
            Mode::WorktreeHelp
        );
        // 首部 flag 区之后才出现 help ⇒ 仍按首 token 之前的 flag 语义解析
        assert_eq!(
            parse_args(&s(&["--debug", "--help"])).unwrap().mode,
            Mode::Help
        );
    }

    /// T3：`--version` 只在首个位置成立且无 `-V` 别名，跟在 `-p` 之后时属任务文本。
    #[test]
    fn parse_version_is_only_a_leading_mode_flag() {
        let args = parse_args(&s(&["--version"])).unwrap();
        assert_eq!(args.mode, Mode::Version);
        assert!(!args.stats);
        assert!(!args.debug);
        assert_eq!(args.resume, Resume::New);

        assert_eq!(
            parse_args(&s(&["-p", "--version"])).unwrap().mode,
            Mode::Print("--version".into())
        );
        // 无 `-V` 别名：它落在未知参数臂。
        assert!(parse_args(&s(&["-V"])).is_err());
        // 首部 flag 区之后才出现 ⇒ 仍按首位置判定。
        assert_eq!(
            parse_args(&s(&["--debug", "--version"])).unwrap().mode,
            Mode::Version
        );
    }

    /// 隐藏子命令 `__fsop`：参数原样进 `Mode::FsOp`，不被 flag 扫描或子命令解析吃掉。
    #[test]
    fn parse_fsop_subcommand_keeps_its_argv() {
        let args = parse_args(&s(&["__fsop", "read", "/abs/a.txt"])).unwrap();
        assert_eq!(
            args.mode,
            Mode::FsOp(vec!["read".into(), "/abs/a.txt".into()])
        );
        // 参数里带 `-` 开头的东西也不得被当成 flag。
        let args = parse_args(&s(&["__fsop", "head", "/abs/a.txt", "-1"])).unwrap();
        assert_eq!(
            args.mode,
            Mode::FsOp(vec!["head".into(), "/abs/a.txt".into(), "-1".into()])
        );
        // 非首位置不得当成子命令（`-p` 的任务文本可以包含它）。
        assert_eq!(
            parse_args(&s(&["-p", "__fsop read"])).unwrap().mode,
            Mode::Print("__fsop read".into())
        );
    }

    /// `init` 只在首位置成立，且只接受公共 flag（不接受任务文本）；`--config` 前后置等价。
    #[test]
    fn parse_init_mode_and_config_forms() {
        let a = parse_args(&s(&["init"])).unwrap();
        assert_eq!(a.mode, Mode::Init);
        assert_eq!(a.config, None);

        // `--config` 放在前 / 后等价：都钉到同一个配置文件。
        let after = parse_args(&s(&["init", "--config", "/tmp/x/config.toml"])).unwrap();
        let before = parse_args(&s(&["--config", "/tmp/x/config.toml", "init"])).unwrap();
        assert_eq!(after.mode, Mode::Init);
        assert_eq!(before.mode, Mode::Init);
        assert_eq!(after.config, Some(PathBuf::from("/tmp/x/config.toml")));
        assert_eq!(before.config, Some(PathBuf::from("/tmp/x/config.toml")));

        // 非首位置 / 任务文本里的 `init` 不得当成子命令。
        assert_eq!(
            parse_args(&s(&["-p", "init"])).unwrap().mode,
            Mode::Print("init".into())
        );
        // 只接受公共 flag：多余的位置参数报错。
        assert!(parse_args(&s(&["init", "extra"])).is_err());
        assert!(parse_args(&s(&["init", "--stats"])).is_err());
    }

    /// T4：`--` 终止 flag 剥离且自身不进任务文本（其后的 `--stats` 逐字归任务）。
    #[test]
    fn double_dash_terminates_flag_stripping() {
        let args = parse_args(&s(&["--json", "--", "--stats"])).unwrap();
        assert_eq!(args.mode, Mode::Json("--stats".into()));
        assert!(!args.stats);
    }

    /// T5：`--` 之后的 `--stats` / `--debug` 一律当任务文本。
    #[test]
    fn flags_after_double_dash_become_task_text() {
        let args = parse_args(&s(&["-p", "--", "--stats", "--debug"])).unwrap();
        assert_eq!(args.mode, Mode::Print("--stats --debug".into()));
        assert!(!args.stats);
        assert!(!args.debug);
    }

    /// T6：`--` 只终止剥离，已有 flag 区语义不变 —— `--resume <id>` 仍取到 id。
    #[test]
    fn double_dash_after_resume_keeps_id_and_task() {
        let args = parse_args(&s(&["-p", "--resume", "2026-10-07-abc", "--", "x"])).unwrap();
        assert_eq!(args.mode, Mode::Print("x".into()));
        assert_eq!(args.resume, Resume::Id("2026-10-07-abc".into()));
        assert!(!args.stats);
    }

    /// T7：回归 —— `--` 不得改变既有三条语义（flag 剥离 / 文本逐字 / `--` 自身不入文本）。
    #[test]
    fn double_dash_does_not_disturb_existing_flag_semantics() {
        let args = parse_args(&s(&["-p", "--stats", "hi"])).unwrap();
        assert_eq!(args.mode, Mode::Print("hi".into()));
        assert!(args.stats);

        let args = parse_args(&s(&["-p", "hi --stats"])).unwrap();
        assert_eq!(args.mode, Mode::Print("hi --stats".into()));
        assert!(!args.stats);

        // 第二个 `--` 已是任务文本（终止符只认 flag 区里的第一个）。
        let args = parse_args(&s(&["-p", "--", "--"])).unwrap();
        assert_eq!(args.mode, Mode::Print("--".into()));
    }

    /// `--` 之后为空 ⇒ 任务为空 ⇒ 沿用既有的「需要一个任务参数」错误。
    #[test]
    fn double_dash_without_task_is_an_error() {
        let err = parse_args(&s(&["-p", "--"])).unwrap_err();
        assert!(err.contains("需要一个任务参数"), "实得：{err}");
        assert!(parse_args(&s(&["--json", "--"])).is_err());
    }

    /// 帮助文案：三种触发形态 + 公共 flag + worktree 四动词。
    #[test]
    fn help_text_mentions_cli_shapes_and_flags() {
        let text = help::help_text();
        for needle in [
            "--help",
            "-h",
            " help ",
            "ys-agent",
            "-p <任务>",
            "--json <任务>",
            "-j <任务>",
            "--resume [<id>]",
            "-r, --resume",
            "--debug",
            "-d, --debug",
            "--no-sandbox",
            "-n, --no-sandbox",
            "--stats",
            "-s, --stats",
            "--version",
            "--                  终止 flag 解析",
            "create",
            "attach",
            "list",
            "remove",
            "wt c|a|l|rm",
        ] {
            assert!(text.contains(needle), "缺 {needle:?}：\n{text}");
        }
    }

    /// 帮助文案：表中每个长短名都出现，配置段名齐全，且不再提已删的 `YUSHAN_*` 环境变量。
    #[test]
    fn help_text_lists_config_sections() {
        let text = help::help_text();
        for spec in FLAG_TABLE {
            assert!(text.contains(spec.name), "缺 {}：\n{text}", spec.name);
            if let Some(short) = spec.short {
                assert!(text.contains(short), "缺 {short}：\n{text}");
            }
        }
        assert!(text.contains("-r, --resume"), "缺 -r, --resume");
        for needle in [
            "--channel <name>",
            "[providers.<name>]",
            "[websearch]",
            "[paths]",
            "[logging]",
            "[runtime]",
            "config.toml",
            "ys-agent init",
        ] {
            assert!(text.contains(needle), "缺 {needle}：\n{text}");
        }
        assert!(
            !text.contains("YUSHAN_"),
            "帮助文案不得再提已删的 YUSHAN_* 环境变量：\n{text}"
        );
    }

    /// 帮助文案：斜杠命令名与总行数区间（防空壳 / 失控膨胀）。
    #[test]
    fn help_text_lists_slash_commands_within_size_bounds() {
        let text = help::help_text();
        for cmd in [
            "/help",
            "/status",
            "/skills",
            "/copy",
            "/quit",
            "/thinking",
            "/effort",
            "/model",
            "/login",
            "/logout",
            "/new",
            "/resume",
            "/compact",
            "/export",
        ] {
            assert!(text.contains(cmd), "缺斜杠命令 {cmd}：\n{text}");
        }
        let lines = text.lines().count();
        assert!(
            (40..=120).contains(&lines),
            "帮助总行数应在 40..=120，实得 {lines}：\n{text}"
        );
    }

    /// `--stats` 紧随模式 flag → 识别为 flag，任务文本不含它；两种模式均可组合。
    #[test]
    fn parse_stats_flag_after_mode() {
        assert_eq!(
            parse_args(&s(&["-p", "--stats", "hi"])).unwrap(),
            Args {
                mode: Mode::Print("hi".into()),
                stats: true,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
        assert_eq!(
            parse_args(&s(&["--json", "--stats", "do", "x"])).unwrap(),
            Args {
                mode: Mode::Json("do x".into()),
                stats: true,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
    }

    /// `--stats` 只认「模式 flag 之后、任务文本之前」：任务文本一旦开始，后续 `--stats` 就是文本的一部分。
    #[test]
    fn parse_stats_after_task_text_is_verbatim() {
        assert_eq!(
            parse_args(&s(&["-p", "hi", "--stats"])).unwrap(),
            Args {
                mode: Mode::Print("hi --stats".into()),
                stats: false,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
        // 既有语义不破：`--help` 从来不是 flag（仅首位置判定，且此处非 `--stats`）。
        assert_eq!(
            parse_args(&s(&["-p", "--help", "me"])).unwrap(),
            Args {
                mode: Mode::Print("--help me".into()),
                stats: false,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
    }

    /// `-p --stats`（有 flag 无任务）→ Err，不会把 `--stats` 当任务。
    #[test]
    fn parse_stats_without_task_errors() {
        let err = parse_args(&s(&["-p", "--stats"])).unwrap_err();
        assert!(err.contains("-p"), "err = {err}");
        let err = parse_args(&s(&["--json", "--stats"])).unwrap_err();
        assert!(err.contains("--json"), "err = {err}");
    }

    /// 任务文本一旦开始便逐字保留：其后的 flag 字面量不再被解析；拼错的 flag 仍报错。
    #[test]
    fn parse_task_text_keeps_flag_literals() {
        // flag 区之后：任务文本逐字保留（`--resume` 落进文本就不再是 flag）。
        assert_eq!(
            parse_args(&s(&["-p", "hi", "--resume=x"])).unwrap(),
            Args {
                mode: Mode::Print("hi --resume=x".into()),
                stats: false,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );

        // 拼错的 flag 仍报错。
        assert!(parse_args(&s(&["--nope"])).is_err());
        assert!(parse_args(&s(&["--resum=x"])).is_err());
    }

    /// 解析矩阵：三模式 × `--resume [<id>]` / `--stats`（含两种 flag 顺序）；任务文本逐字保留，未知 flag 与旧 `=` 形态都报错。
    #[test]
    fn parse_resume_matrix_and_flag_order() {
        // TUI 形态：裸 `--resume` = Pick；`--resume <id>`（空格） = Id。
        assert_eq!(
            parse_args(&s(&["--resume"])).unwrap(),
            Args {
                mode: Mode::Interactive,
                stats: false,
                debug: false,
                resume: Resume::Pick,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
        assert_eq!(
            parse_args(&s(&["--resume", "abc"])).unwrap(),
            Args {
                mode: Mode::Interactive,
                stats: false,
                debug: false,
                resume: Resume::Id("abc".into()),
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
        // `=` 形态已移除 ⇒ 报错（不再静默降级）。
        assert!(parse_args(&s(&["--resume=abc"])).is_err());

        // `-p`：`--stats` 与 `--resume <id>` **顺序无关**。
        let a = parse_args(&s(&["-p", "--stats", "--resume", "x", "do", "it"])).unwrap();
        let b = parse_args(&s(&["-p", "--resume", "x", "--stats", "do", "it"])).unwrap();
        assert_eq!(a, b, "两种 flag 顺序应等价");
        assert_eq!(
            a,
            Args {
                mode: Mode::Print("do it".into()),
                stats: true,
                debug: false,
                resume: Resume::Id("x".into()),
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );

        // `-p --resume <id> <任务>`：id 归 resume，任务文本保留。
        assert_eq!(
            parse_args(&s(&["-p", "--resume", "abc", "task"])).unwrap(),
            Args {
                mode: Mode::Print("task".into()),
                stats: false,
                debug: false,
                resume: Resume::Id("abc".into()),
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );

        // `--resume <任务>`（其后无 token）：任务文本必需 ⇒ 不当 id，裸 flag + 任务。
        assert_eq!(
            parse_args(&s(&["--json", "--resume", "task"])).unwrap(),
            Args {
                mode: Mode::Json("task".into()),
                stats: false,
                debug: false,
                resume: Resume::Pick,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
        assert_eq!(
            parse_args(&s(&["-p", "--resume", "solo"])).unwrap(),
            Args {
                mode: Mode::Print("solo".into()),
                stats: false,
                debug: false,
                resume: Resume::Pick,
                agent: None,
                no_sandbox: false,
                worktree: None,
                config: None,
                channel: None,
                model: None,
            }
        );
    }

    /// `--config` 派生全部落点（含 `[paths]` 覆盖）：`~/.yushan` 一个都不碰。
    #[test]
    fn config_paths_cover_all_dirs_and_apply_overrides() {
        let _guard = env_lock();
        let dir = unique_tmp_dir("cfg_paths");
        let cfg = dir.join("my.toml");
        // 绝对路径断言要跨平台：Windows 上 `/tmp/...` 没有盘符，`is_absolute()` 为假。
        let abs_logs = std::env::temp_dir().join("yushan-override-logs");
        let abs_logs_str = abs_logs.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &cfg,
            format!("[paths]\nlogs = \"{abs_logs_str}\"\nrelative = \"ignored\"\n"),
        )
        .unwrap();
        let mut paths = ys_config::ConfigPaths::resolve(Some(&cfg));
        assert_eq!(paths.sessions, dir.join("sessions"));
        assert_eq!(paths.worktrees, dir.join("worktrees"));
        assert_eq!(paths.subagents, dir.join("subagents"));
        assert_eq!(paths.state, dir.join("state.toml"));

        let doc =
            ys_config::ConfigDocument::parse(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        paths.apply_overrides(&doc);
        assert_eq!(paths.logs, abs_logs);
        assert!(paths.explicit.contains(&"logs"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 反证：设了 `YUSHAN_*` 环境变量也不生效（配置只认 `config.toml` 与旗标）。
    #[test]
    fn env_vars_are_ignored() {
        let _guard = env_lock();
        let _env = EnvRestore::capture(&[
            "YUSHAN_MODEL",
            "YUSHAN_API_KEY",
            "YUSHAN_API_BASE",
            "YUSHAN_CHANNEL",
            "YUSHAN_SESSIONS_DIR",
        ]);
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var("YUSHAN_MODEL", "env-model");
            std::env::set_var("YUSHAN_API_KEY", "sk-env");
            std::env::set_var("YUSHAN_API_BASE", "https://env.example");
            std::env::set_var("YUSHAN_CHANNEL", "env-channel");
            std::env::set_var("YUSHAN_SESSIONS_DIR", "/tmp/env-sessions");
        }

        let dir = unique_tmp_dir("env_ignored");
        let paths = ys_config::ConfigPaths::resolve(Some(&dir.join("config.toml")));
        let config = config::Config::from_paths(&paths).unwrap();
        assert_eq!(config.model, "", "YUSHAN_MODEL 不得生效");
        assert!(config.api_key.is_none(), "YUSHAN_API_KEY 不得生效");
        assert!(config.api_base.is_none(), "YUSHAN_API_BASE 不得生效");
        assert_eq!(
            paths.sessions,
            dir.join("sessions"),
            "YUSHAN_SESSIONS_DIR 不得生效"
        );
        assert!(config::normalize_channel(None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--config` / `--channel` / `--model` 在顶层、`-p`、`--json`、`worktree` 四形态都生效；`=` 形态报错。
    #[test]
    fn parse_config_channel_model_flags_in_all_modes() {
        // 顶层（TUI）。
        let a = parse_args(&s(&[
            "--config",
            "/tmp/x/config.toml",
            "--channel",
            "weixin",
            "--model",
            "m1",
        ]))
        .unwrap();
        assert_eq!(a.config.as_deref(), Some(Path::new("/tmp/x/config.toml")));
        assert_eq!(a.channel.as_deref(), Some("weixin"));
        assert_eq!(a.model.as_deref(), Some("m1"));
        assert_eq!(a.mode, Mode::Interactive);

        // `-p` 的 flag 区。
        let a = parse_args(&s(&[
            "-p",
            "--config",
            "/tmp/x/config.toml",
            "--channel",
            "weixin",
            "--model",
            "m1",
            "do",
        ]))
        .unwrap();
        assert_eq!(a.config.as_deref(), Some(Path::new("/tmp/x/config.toml")));
        assert_eq!(a.channel.as_deref(), Some("weixin"));
        assert_eq!(a.model.as_deref(), Some("m1"));
        assert_eq!(a.mode, Mode::Print("do".into()));

        // `--json` 的 flag 区。
        let a = parse_args(&s(&["--json", "--config", "/tmp/x/config.toml", "do"])).unwrap();
        assert_eq!(a.config.as_deref(), Some(Path::new("/tmp/x/config.toml")));
        assert_eq!(a.mode, Mode::Json("do".into()));

        // `worktree` 子命令继承新旗标（在动词前）。
        let a = parse_args(&s(&[
            "--config",
            "/tmp/x/config.toml",
            "--channel",
            "weixin",
            "--model",
            "m1",
            "worktree",
            "create",
            "x",
        ]))
        .unwrap();
        assert_eq!(a.config.as_deref(), Some(Path::new("/tmp/x/config.toml")));
        assert_eq!(a.channel.as_deref(), Some("weixin"));
        assert_eq!(a.model.as_deref(), Some("m1"));
        assert_eq!(a.worktree, Some(WorktreeCmd::Create(Some("x".into()))));

        // `=` 形态报错并提示空格形态。
        let err = parse_args(&s(&["--config=/tmp/x/config.toml"])).unwrap_err();
        assert!(err.contains("空格形态"), "err = {err}");
        // 缺值报错。
        assert!(parse_args(&s(&["--channel"])).is_err());
        assert!(parse_args(&s(&["--model"])).is_err());
    }

    /// `worktree` 子命令解析：四动词 + 名参可省 + 未知动词 / 缺名 ⇒ Err。
    #[test]
    fn parse_worktree_subcommands() {
        assert_eq!(
            parse_args(&s(&["worktree", "create", "x"])).unwrap(),
            Args {
                mode: Mode::Interactive,
                stats: false,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: Some(WorktreeCmd::Create(Some("x".into()))),
                config: None,
                channel: None,
                model: None,
            }
        );
        assert_eq!(
            parse_args(&s(&["worktree", "create"])).unwrap().worktree,
            Some(WorktreeCmd::Create(None))
        );
        assert_eq!(
            parse_args(&s(&["worktree", "list"])).unwrap().worktree,
            Some(WorktreeCmd::List)
        );
        assert_eq!(
            parse_args(&s(&["worktree", "remove", "y"]))
                .unwrap()
                .worktree,
            Some(WorktreeCmd::Remove {
                name: "y".into(),
                force: false
            })
        );
        assert!(parse_args(&s(&["worktree", "explode"])).is_err());
        assert!(parse_args(&s(&["worktree"])).is_err());
        assert!(parse_args(&s(&["worktree", "remove"])).is_err());
        assert!(parse_args(&s(&["worktree", "list", "extra"])).is_err());
    }

    /// `worktree` / `init` 子命令 help：三种触发形态 + 别名 + 动词后位置，且早退不写盘。
    #[test]
    fn parse_subcommand_help_forms() {
        for prefix in ["worktree", "wt"] {
            for suffix in [
                vec!["--help"],
                vec!["-h"],
                vec!["help"],
                vec!["create", "--help"],
                vec!["attach", "-h"],
                vec!["list", "help"],
                vec!["remove", "--help"],
                vec!["remove", "--force", "--help"],
                vec!["c", "--help"],
                vec!["create", "feat", "--debug", "--help"],
            ] {
                let mut argv = vec![prefix.to_owned()];
                argv.extend(suffix.iter().map(|s| (*s).to_owned()));
                assert_eq!(
                    parse_args(&argv).unwrap().mode,
                    Mode::WorktreeHelp,
                    "argv = {argv:?}"
                );
            }
        }
        for argv in [
            s(&["init", "--help"]),
            s(&["init", "-h"]),
            s(&["init", "help"]),
            s(&["init", "--config", "/tmp/x/config.toml", "--help"]),
        ] {
            assert_eq!(
                parse_args(&argv).unwrap().mode,
                Mode::InitHelp,
                "argv = {argv:?}"
            );
        }
        // help 不是合法工作树名 / 任务文本：命中帮助早退而非建树。
        assert_eq!(
            parse_args(&s(&["worktree", "create", "help"]))
                .unwrap()
                .mode,
            Mode::WorktreeHelp
        );
        assert_eq!(
            parse_args(&s(&["worktree", "attach", "--debug", "help"]))
                .unwrap()
                .mode,
            Mode::WorktreeHelp
        );
    }

    /// `remove` 的显式 `--force`：名字前后皆可、别名 `wt rm` 同权，未知 flag 与缺名仍报错。
    #[test]
    fn parse_worktree_remove_force() {
        assert_eq!(
            parse_args(&s(&["worktree", "remove", "y", "--force"]))
                .unwrap()
                .worktree,
            Some(WorktreeCmd::Remove {
                name: "y".into(),
                force: true
            })
        );
        assert_eq!(
            parse_args(&s(&["wt", "rm", "--force", "y"]))
                .unwrap()
                .worktree,
            Some(WorktreeCmd::Remove {
                name: "y".into(),
                force: true
            })
        );
        assert_eq!(
            parse_args(&s(&["worktree", "remove", "y"]))
                .unwrap()
                .worktree,
            Some(WorktreeCmd::Remove {
                name: "y".into(),
                force: false
            })
        );
        assert!(parse_args(&s(&["wt", "rm", "--force"])).is_err());
        assert!(parse_args(&s(&["wt", "rm", "y", "--nope"])).is_err());
    }

    /// `worktree create` 与 `attach` 同形：首 token 是 flag 即视为无名 ⇒ `create -p "任务"` 是「自动命名 + 单次回合」。
    #[test]
    fn parse_worktree_create_accepts_mode_flags() {
        let p = parse_args(&s(&["worktree", "create", "-p", "do it"])).unwrap();
        assert_eq!(p.mode, Mode::Print("do it".into()));
        assert_eq!(p.worktree, Some(WorktreeCmd::Create(None)));

        let j = parse_args(&s(&["worktree", "create", "feat", "--json", "do"])).unwrap();
        assert_eq!(j.mode, Mode::Json("do".into()));
        assert_eq!(j.worktree, Some(WorktreeCmd::Create(Some("feat".into()))));

        // `-p` 缺任务文本 ⇒ Err（与顶层同规）。
        assert!(parse_args(&s(&["worktree", "create", "-p"])).is_err());
        // 未知 flag ⇒ Err。
        assert!(parse_args(&s(&["worktree", "create", "--nope"])).is_err());
        // 省略名字 ⇒ 自动命名。
        assert_eq!(
            parse_args(&s(&["worktree", "create"])).unwrap().worktree,
            Some(WorktreeCmd::Create(None))
        );
    }

    /// `attach` 名参可选，且可带 `-p` / `--json` / `--resume [<id>]`（设计 §5.1）。
    #[test]
    fn parse_worktree_attach_modes() {
        assert_eq!(
            parse_args(&s(&["worktree", "attach", "feat"])).unwrap(),
            Args {
                mode: Mode::Interactive,
                stats: false,
                debug: false,
                resume: Resume::New,
                agent: None,
                no_sandbox: false,
                worktree: Some(WorktreeCmd::Attach(Some("feat".into()))),
                config: None,
                channel: None,
                model: None,
            }
        );
        assert_eq!(
            parse_args(&s(&["worktree", "attach"])).unwrap().worktree,
            Some(WorktreeCmd::Attach(None))
        );
        let p = parse_args(&s(&["worktree", "attach", "feat", "-p", "do it"])).unwrap();
        assert_eq!(p.mode, Mode::Print("do it".into()));
        assert_eq!(p.worktree, Some(WorktreeCmd::Attach(Some("feat".into()))));
        let j = parse_args(&s(&["worktree", "attach", "--json", "--resume", "x", "do"])).unwrap();
        assert_eq!(j.mode, Mode::Json("do".into()));
        assert_eq!(j.resume, Resume::Id("x".into()));
        assert_eq!(j.worktree, Some(WorktreeCmd::Attach(None)));
    }

    /// `worktree` 的 `-p` / `--json` 与顶层共用 `split_leading_flags` ⇒ `--` 语义自动一致（守的是「只有一份 flag 剥离循环」）。
    #[test]
    fn worktree_mode_tail_shares_double_dash_semantics() {
        let p = parse_args(&s(&["worktree", "create", "-p", "--", "--stats"])).unwrap();
        assert_eq!(p.mode, Mode::Print("--stats".into()));
        assert!(!p.stats);
        assert_eq!(p.worktree, Some(WorktreeCmd::Create(None)));

        let j = parse_args(&s(&["worktree", "attach", "--json", "--", "--stats"])).unwrap();
        assert_eq!(j.mode, Mode::Json("--stats".into()));
        assert!(!j.stats);
        assert_eq!(j.worktree, Some(WorktreeCmd::Attach(None)));
    }

    /// `worktree` 的名字参数位置不受 `--` 影响：`--` 只在 `-p` / `--json` 的 flag 区生效。
    #[test]
    fn worktree_name_position_rejects_double_dash() {
        assert!(parse_args(&s(&["worktree", "create", "--", "x"])).is_err());
        assert!(parse_args(&s(&["worktree", "attach", "--", "x"])).is_err());
    }

    /// N1：表里的每个 flag 在四个入口（首部 / `-p` / `init` / `worktree attach`）都不会被当成未知参数——
    /// 新增一行表就自动受本测保护，不会再出现「文案列了但某入口不认」。
    /// 个别入口会因模式规则拒绝它（如 `--stats`），但那不是「未知」。
    #[test]
    fn parse_flag_table_covers_every_entry_point() {
        for spec in FLAG_TABLE {
            let mut argv = vec![spec.name.to_string()];
            if spec.takes_value {
                argv.push("v".to_string());
            }
            let short_argv = spec.short.map(|s| {
                let mut v = vec![s.to_string()];
                if spec.takes_value {
                    v.push("v".to_string());
                }
                v
            });
            for (entry, argv) in std::iter::once(("首部·长名", argv.clone()))
                .chain(short_argv.map(|a| ("首部·短名", a)))
            {
                let mut cases: Vec<(&str, Vec<String>)> = vec![(entry, argv.clone())];
                let mut print = vec!["-p".to_string()];
                print.extend(argv.clone());
                print.push("task".to_string());
                cases.push(("-p", print));
                let mut init = vec!["init".to_string()];
                init.extend(argv.clone());
                cases.push(("init", init));
                let mut wt = vec!["worktree".to_string(), "attach".to_string()];
                wt.extend(argv.clone());
                cases.push(("worktree attach", wt));

                for (entry, case) in cases {
                    if let Err(err) = parse_args(&case) {
                        assert!(
                            !err.contains("未知参数"),
                            "{entry} 把表里的 {} 当成未知了：{err}",
                            spec.name
                        );
                    }
                }
            }
        }
    }

    /// 短名与长名逐字段等价，四入口同权，且长短混用 last-wins。
    #[test]
    fn parse_short_flags_match_long_flags() {
        let pairs: &[(&[&str], &[&str])] = &[
            (&["-s", "-d", "-n", "-m", "m1", "-a", "r1", "-p", "hi"],
                &["--stats", "--debug", "--no-sandbox", "--model", "m1", "--agent", "r1", "-p", "hi"]),
            (&["-c", "/tmp/x/config.toml"], &["--config", "/tmp/x/config.toml"]),
            (&["-r", "abc"], &["--resume", "abc"]),
            (&["-j", "-s", "hi"], &["--json", "--stats", "hi"]),
        ];
        for (short, long) in pairs {
            assert_eq!(
                parse_args(&s(short)).unwrap(),
                parse_args(&s(long)).unwrap(),
                "短名 {short:?} 与长名 {long:?} 不等价"
            );
        }
        let mixed = parse_args(&s(&["-p", "--model", "m1", "-m", "m2", "hi"])).unwrap();
        assert_eq!(mixed.model.as_deref(), Some("m2"));
        assert_eq!(mixed.mode, Mode::Print("hi".into()));
    }

    /// 短名的边界：不支持组合、紧贴值、`=` 形态；`--` 后文本逐字保留。
    /// `scan_flags` 遇到未知 `-x` 即停：`-c/path` 不当 flag，原样落进任务文本。
    #[test]
    fn parse_short_flags_reject_compound_equals_and_attached_values() {
        assert!(parse_args(&s(&["-ds"])).is_err());
        let attached = parse_args(&s(&["-p", "-c/tmp/x/config.toml", "hi"])).unwrap();
        assert!(attached.config.is_none());
        assert_eq!(attached.mode, Mode::Print("-c/tmp/x/config.toml hi".into()));
        for token in ["-c=/tmp/x", "-m=m1", "-r=abc", "-s=true"] {
            let err = parse_args(&s(&["-p", token, "hi"])).unwrap_err();
            assert!(err.contains("空格形态"), "{token} 报错不合预期：{err}");
        }
        let args = parse_args(&s(&["-p", "-s", "--", "-s"])).unwrap();
        assert!(args.stats);
        assert_eq!(args.mode, Mode::Print("-s".into()));
        assert!(parse_args(&s(&["-s"])).unwrap_err().contains("-p / -j"));
    }

    /// `wt` 与 `c`/`a`/`l`/`rm` 是纯别名，与长形态逐字段一致，长短可混用。
    #[test]
    fn parse_worktree_aliases_match_long_forms() {
        let pairs: &[(&[&str], &[&str])] = &[
            (&["wt", "l"], &["worktree", "list"]),
            (&["wt", "c", "feat"], &["worktree", "create", "feat"]),
            (&["wt", "a", "feat", "-p", "hi"], &["worktree", "attach", "feat", "-p", "hi"]),
            (&["wt", "rm", "feat"], &["worktree", "remove", "feat"]),
            (&["worktree", "c", "feat", "-n"], &["wt", "create", "feat", "--no-sandbox"]),
        ];
        for (alias, long) in pairs {
            assert_eq!(
                parse_args(&s(alias)).unwrap(),
                parse_args(&s(long)).unwrap(),
                "别名 {alias:?} 与长形态 {long:?} 不等价"
            );
        }
        assert!(parse_args(&s(&["wt", "l", "extra"])).is_err());
        assert!(parse_args(&s(&["wt", "rm"])).is_err());
        let err = parse_args(&s(&["wt", "c", "--nope"])).unwrap_err();
        assert!(err.contains("worktree create"), "应只呈现规范动词：{err}");
    }

    /// `s` 是纯别名：`ys-agent s` / `s list` / `s --help` 与长形态逐字段一致；`-s` 仍归 `--stats`。
    #[test]
    fn parse_session_short_alias_matches_long_forms() {
        let pairs: &[(&[&str], &[&str])] = &[
            (&["s"], &["session"]),
            (&["s", "list"], &["session", "list"]),
            (
                &["s", "list", "--config", "/x/c.toml"],
                &["session", "list", "-c", "/x/c.toml"],
            ),
            (&["s", "--help"], &["session", "--help"]),
            (&["s", "list", "-h"], &["session", "list", "--help"]),
        ];
        for (alias, long) in pairs {
            assert_eq!(
                parse_args(&s(alias)).unwrap(),
                parse_args(&s(long)).unwrap(),
                "别名 {alias:?} 与长形态 {long:?} 不等价"
            );
        }
        // 短名不得吃掉未知动词 / 多余参数。
        assert!(parse_args(&s(&["s", "explode"])).is_err());
        assert!(parse_args(&s(&["s", "list", "extra"])).is_err());
        // `-s`（带横哨）仍是 `--stats`，与裸词 `s` 不冲突。
        let err = parse_args(&s(&["-s"])).unwrap_err();
        assert!(err.contains("-p / -j"), "-s 仍归 --stats：{err}");
    }

    /// N2：报错文案里的 flag 清单由表生成（改表即改文案，不会自相矛盾）。
    #[test]
    fn parse_error_lists_flags_from_the_table() {
        let listed = flag_names();
        for spec in FLAG_TABLE {
            assert!(listed.contains(spec.name), "{} 不在清单里", spec.name);
            if let Some(short) = spec.short {
                assert!(listed.contains(short), "{short} 不在清单里");
            }
        }
        assert!(listed.contains("-r / --resume"), "--resume 必须在清单里");
        let err = parse_args(&s(&["--nope"])).unwrap_err();
        assert!(
            err.contains(&listed),
            "未知参数文案未用表生成：{err} / {listed}"
        );
    }

    /// 交互式 flag 区（`--debug` / `--no-sandbox` / `--resume` / `--agent`）：名字前后皆可，且不止 `--resume` / `--agent` 开头。
    #[test]
    fn parse_worktree_attach_accepts_interactive_flags() {
        let a = parse_args(&s(&[
            "worktree",
            "attach",
            "1797857392_433932413",
            "--no-sandbox",
        ]))
        .unwrap();
        assert!(a.no_sandbox, "--no-sandbox 必须被吃下");
        assert_eq!(
            a.worktree,
            Some(WorktreeCmd::Attach(Some("1797857392_433932413".into())))
        );
        assert_eq!(a.mode, Mode::Interactive);

        let d = parse_args(&s(&["worktree", "attach", "--debug"])).unwrap();
        assert!(d.debug, "--debug 必须被吃下");
        assert_eq!(d.worktree, Some(WorktreeCmd::Attach(None)));

        let c = parse_args(&s(&["worktree", "create", "feat", "--no-sandbox", "--debug"])).unwrap();
        assert!(c.no_sandbox && c.debug);
        assert_eq!(c.mode, Mode::Interactive);

        // 未知 flag 仍报错，且不再自相矛盾地列出不认的 flag。
        let err = parse_args(&s(&["worktree", "attach", "x", "--nope"])).unwrap_err();
        assert!(err.contains("--nope"), "err = {err}");
    }

    /// N11 修订：首位置的非 flag 裸词不再静默降级成交互式，而是报未知参数（含退路提示）。
    #[test]
    fn parse_non_flag_token_errors_instead_of_silent_interactive() {
        let err = parse_args(&s(&["whatever"])).unwrap_err();
        assert!(err.contains("whatever"), "err = {err}");
        // 裸 `-` 仍是个普通位置参数（不当 flag 也不报错）。
        assert_eq!(parse_args(&s(&["-"])).unwrap(), new_interactive());
    }

    /// 6. `write_json_envelope`：合法 JSON、含 `event` 字段、以 `\n` 结尾（连续两条 → 两行）。
    #[test]
    fn write_json_envelope_emits_one_json_line() {
        let e = env(delta("hi"));
        let mut buf = Vec::new();
        write_json_envelope(&mut buf, &e).unwrap();

        assert!(buf.ends_with(b"\n"), "应以换行结尾");
        let line = std::str::from_utf8(&buf).unwrap();
        let v: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert!(v.get("event").is_some(), "json = {line}");
        assert_eq!(v["source"], "agent");
        assert_eq!(v["turn"], 0);
        assert_eq!(v["event"]["ModelTextDelta"]["text"], "hi");

        let mut buf2 = Vec::new();
        write_json_envelope(&mut buf2, &e).unwrap();
        write_json_envelope(&mut buf2, &e).unwrap();
        let text = String::from_utf8(buf2).unwrap();
        assert_eq!(text.lines().count(), 2, "两条信封应为两行");
    }

    /// 7. `print_delta_text`：ModelTextDelta → Some；ToolCall / RunFinished → None。
    #[test]
    fn print_delta_text_only_matches_model_text_delta() {
        let d = env(delta("chunk"));
        assert_eq!(print_delta_text(&d), Some("chunk"));

        let tool_call = env(AgentEvent::ToolCall {
            call: ToolCall {
                id: ToolCallId("c1".into()),
                name: "bash".into(),
                arguments: serde_json::Value::Null,
            },
        });
        assert_eq!(print_delta_text(&tool_call), None);
        assert_eq!(print_delta_text(&env(finished())), None);
    }

    /// 8. 防死锁关键测试：终局事件到达即返回、不等信道关闭（sender 保持不 drop）。
    #[tokio::test]
    async fn consume_events_stops_at_terminal_event_without_channel_close() {
        let (tx, mut rx) = mpsc::channel(8);
        tx.send(env(delta("a"))).await.unwrap();
        tx.send(env(delta("b"))).await.unwrap();
        tx.send(env(finished())).await.unwrap();

        let mut out: Vec<u8> = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            consume_events(&mut rx, &mut out, write_json_envelope, None, 1, None),
        )
        .await;

        assert!(result.is_ok(), "应收到终局事件即返回，而非等待信道关闭");
        result.unwrap().unwrap();

        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 3, "三条信封应全部写出");
        assert!(text.contains("RunFinished"), "text = {text}");

        // 显式保留到断言之后：证明 consume_events 未依赖 tx 被 drop。
        drop(tx);
    }

    /// 9. M2 并发死锁回归：小容量（2）下 `run_turn` 与 `consume_events` 并发，事件数超容量；自由函数若走同步快路径则终局事件滞留 overflow，join 永不返回。
    #[tokio::test]
    async fn run_turn_and_consume_do_not_deadlock_at_small_capacity() {
        let model = MockModel::new("m");
        model.push_text("hello world");

        let (sink, mut rx) = ChannelSink::new(2, LifecyclePolicy::StopWhenConsumerGone);
        let mut agent = build_agent(
            String::new(),
            PathBuf::from("."),
            Vec::new(),
            default_limits(),
        )
        .unwrap();
        let mut wiring = Wiring::ephemeral(Some(Box::new(model)), Box::new(sink));

        let mut out: Vec<u8> = Vec::new();
        let joined = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                run_single_turn(
                    &mut agent,
                    &mut wiring,
                    SingleTurnInputs {
                        input: AgentInput::text("hi"),
                        budget: Duration::from_secs(60),
                        config: None,
                        subagent: None,
                        debug: None,
                        session_id: "test-session",
                        turn: 1,
                        signal: None,
                    }
                ),
                consume_events(&mut rx, &mut out, write_json_envelope, None, 1, None),
            )
        })
        .await;

        assert!(joined.is_ok(), "run_turn 与 consume_events 并发不得挂起");
        let (turn_result, consume_result) = joined.unwrap();
        turn_result.expect("turn 应成功");
        consume_result.expect("consume 应成功");

        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("RunFinished"), "text = {text}");
        assert!(text.contains("ModelTextDelta"), "text = {text}");
    }

    /// 9b. 多回合不死锁：小容量（2）下 `run_print_mode` 连跑两个回合，两者事件都超容量（这是 `rx` 必须为 `&mut` 的理由）。
    #[tokio::test]
    async fn print_mode_two_turns_do_not_deadlock_at_small_capacity() {
        let model = ScriptedModel::default();
        let main_calls = model.main_calls.clone();

        // 清单真值：纯内存（与 `-p` 生产路径的 `TodoStore::open(None)` 同形）。
        let todo_store = ys_tools_todo::TodoStore::open(None);
        let memory_store = ys_tools_memory::MemoryStore::open(&[]);

        // 容量 2：单个回合的事件数远超它 ⇒ 两回合都必须依赖「消费与跑回合并发」才不挂死。
        let (sink, mut rx) = ChannelSink::new(2, LifecyclePolicy::StopWhenConsumerGone);
        let stats_handle = sink.stats_handle();
        let mut agent = build_agent(
            String::new(),
            PathBuf::from("."),
            // `todo` 工具必须真的注册：清单只能经它写入（`TodoStore::apply` 没有别的生产入口）。
            vec![ys_tools_todo::todo_tool(todo_store.clone())],
            default_limits(),
        )
        .unwrap();
        let mut wiring = Wiring::ephemeral(Some(Box::new(model)), Box::new(sink));

        let mut observed_rounds = 0u32;
        let mut reflect_state = crate::reflect::ReflectState::default();
        // 诊断日志钉在临时目录：`Config::from_env` 会按开发机的 `$HOME` 解出真实 `yushan.log`。
        let log_dir = unique_tmp_dir("print_two_turns");
        // `from_env` 会 `getenv` 凭证 key，须与并发改写 env 的测试串行；追问开关默认关 ⇒ 第二回合只可能来自清单判据。
        let config = {
            let _guard = crate::test_env::env_lock();
            let mut c = config::Config::blank();
            c.set_log_path(Some(log_dir.join("yushan.log")));
            c
        };

        // 超时即失败：真挂死时不要等到 CI 杀进程（那样看不出是哪一步挂的）。
        let joined = tokio::time::timeout(
            Duration::from_secs(10),
            run_print_mode(
                &mut agent,
                &mut wiring,
                &mut rx,
                "hi".to_string(),
                Duration::from_secs(60),
                &stats_handle,
                false,
                &config,
                None,
                &todo_store,
                Some(&memory_store),
                None,
                "test-session",
                &mut observed_rounds,
                &mut reflect_state,
                false,
            ),
        )
        .await;

        assert!(
            joined.is_ok(),
            "多回合（容量 2）不得挂起：第二回合的 join! 必须仍能拿到 rx"
        );
        let result = joined.unwrap().expect("两个回合都应成功");
        // 返回的是**最后**一个回合的结果（退出码反映最终收场）。
        assert_eq!(result.stop_reason, StopReason::Completed);

        // 两个回合确实都跑了：主模型 4 次调用 = 两回合 × 每回合 2 轮（写清单 + 收尾正文）。
        assert_eq!(
            main_calls.load(Ordering::SeqCst),
            4,
            "首回合留 open 项 ⇒ 必须再跑一个追问回合（2 回合 × 2 轮）"
        );
        // 首回合写完清单即放行；追问回合第 1 轮就标 completed ⇒ 判据 `AllDone` 收场，故合计 2 轮。
        assert_eq!(observed_rounds, 2, "两回合各一轮");
        // 两回合各有一轮 `RoundStarted` ⇒ `Envelope.turn` 必须能区分它们。
        assert!(
            !todo_store.has_open_items(),
            "第二回合应把清单核完（AllDone 收场，而不是撞上限）"
        );
    }

    /// `-p` / `--json` 不看 `used`：两条入口的 `advance_after_turn` 都把 `goal` 传 `None` ⇒ 永不 `FinalReport`，结论只随清单变。
    #[tokio::test]
    async fn print_mode_ignores_goal_budget() {
        let store = ys_tools_todo::TodoStore::open(None);
        let todo = |status: &str| {
            vec![ys_tools_todo::TodoItem {
                content: "写文档".into(),
                status: match status {
                    "pending" => ys_tools_todo::TodoStatus::Pending,
                    _ => ys_tools_todo::TodoStatus::Completed,
                },
            }]
        };
        store.apply(todo("pending")).unwrap();
        assert!(store.has_open_items(), "前置：清单有 open 项");

        // 判据不需要模型与事件，`wiring` 只是签名的一部分；`rx` 绑在名字上 ⇒ 活到用例结束，sink 不会因消费者消失而失配。
        let (sink, _rx) =
            ChannelSink::new(MIN_CHANNEL_CAPACITY, LifecyclePolicy::StopWhenConsumerGone);
        let mut wiring = Wiring::ephemeral(None, Box::new(sink));
        // 一个「已经跑了 999 个追问回合」的推进状态。
        let mut state = crate::turn_advance::AdvanceState::new();
        state.used = 999;
        // 收场形态可续；追问开关关 + HEAD 未变 ⇒ `Stop` / `FinalReport` 只可能来自目标预算，而目标面是 `None`。
        let outcome: Result<RunResult, LoopError> = Ok(RunResult {
            stop_reason: StopReason::Completed,
            usage: Usage::default(),
            cache_reading: None,
            compaction_usage: Usage::default(),
            rounds: 1,
            final_message: None,
        });
        let step = advance_after_turn(
            &mut wiring,
            &store,
            &mut state,
            &outcome,
            false,
            None,
            None,
            None,
            false,
        )
        .await;
        assert!(
            matches!(step, crate::turn_advance::Advance::Push),
            "`used = 999` 不得止住 `-p`：有 open 项就继续推，实际 {step:?}"
        );

        // 清单清空 ⇒ 同一条路径改按清单收场（`AllDone`，不是 `FinalReport`）：`used` 再大只影响诊断读数。
        store.apply(todo("completed")).unwrap();
        assert!(!store.has_open_items(), "前置：清单已清空");
        let step = advance_after_turn(
            &mut wiring,
            &store,
            &mut state,
            &outcome,
            false,
            None,
            None,
            None,
            false,
        )
        .await;
        assert!(
            matches!(
                step,
                crate::turn_advance::Advance::Stop(ys_protocol::StopCause::AllDone)
            ),
            "清单清空 ⇒ `AllDone`（无目标 ⇒ 永不 `FinalReport`），实际 {step:?}"
        );
    }

    /// 10. 容量 clamp：过小容量被抬到下限；正常容量不动。
    #[test]
    fn channel_capacity_is_clamped_to_floor() {
        assert_eq!(clamp_capacity(1), MIN_CHANNEL_CAPACITY);
        assert_eq!(clamp_capacity(2), MIN_CHANNEL_CAPACITY);
        assert_eq!(
            clamp_capacity(MIN_CHANNEL_CAPACITY - 1),
            MIN_CHANNEL_CAPACITY
        );
        assert_eq!(clamp_capacity(MIN_CHANNEL_CAPACITY), MIN_CHANNEL_CAPACITY);
        assert_eq!(
            clamp_capacity(DEFAULT_CHANNEL_CAPACITY),
            DEFAULT_CHANNEL_CAPACITY
        );
    }

    /// worker 线程数：默认 `min(核数, 上限)`，`[runtime].worker_threads` 可覆盖但被 clamp 到 `[1, 上限]`。
    #[test]
    fn worker_threads_defaults_to_available_and_clamps_override() {
        let available = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        // 未配置 ⇒ `min(核数, 上限)`。
        assert_eq!(worker_threads(None), available.min(MAX_WORKER_THREADS));

        // 未超上限的显式值原样采用（本机核数很多时也要能压到 4）。
        assert_eq!(worker_threads(Some(4)), 4);

        // 超过上限 ⇒ clamp（**不得**放大）。
        assert_eq!(worker_threads(Some(64)), MAX_WORKER_THREADS);

        // 0 ⇒ clamp 到下限 1，而不是起 0 个线程（`Builder` 会 assert）。
        assert_eq!(worker_threads(Some(0)), 1);
    }

    /// 12. `-p` 按序拼接：多个 delta 按序拼成 `"Hello world"`，正文只在 `RunFinished` 时写出一次（`write_calls == 1`），终局即返回不等 sender drop。
    #[tokio::test]
    async fn print_mode_writes_deltas_in_order() {
        let (tx, mut rx) = mpsc::channel(8);
        tx.send(env(AgentEvent::UserMessage {
            message: Message {
                role: Role::User,
                content: vec![ContentBlock::Text { text: "hi".into() }],
            },
        }))
        .await
        .unwrap();
        tx.send(env(delta("Hel"))).await.unwrap();
        tx.send(env(delta("lo"))).await.unwrap();
        tx.send(env(delta(" world"))).await.unwrap();
        tx.send(env(AgentEvent::ToolCall {
            call: ToolCall {
                id: ToolCallId("c1".into()),
                name: "bash".into(),
                arguments: serde_json::Value::Null,
            },
        }))
        .await
        .unwrap();
        tx.send(env(finished())).await.unwrap();

        let mut out = CountingWriter::default();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            consume_print_events(&mut rx, &mut out, None, "test-session", 1, None),
        )
        .await;

        assert!(
            result.is_ok(),
            "收到 RunFinished 应即返回，而非等待信道关闭"
        );
        let (printed_any, _rounds) = result.unwrap().unwrap();
        assert!(printed_any, "应写出过文本增量");

        // 顺序正确、无非文本事件输出、无多余换行：恰为 "Hello world"。
        assert_eq!(out.bytes.len(), "Hello world".len(), "字节数应恰为 11");
        assert_eq!(String::from_utf8(out.bytes).unwrap(), "Hello world");

        // **整回合缓冲**：只在 `RunFinished` 时写出一次。
        assert_eq!(
            out.write_calls, 1,
            "正文只在终局时写一次（逐 delta 直写会让作废的尝试在屏上留两份）"
        );

        // 显式保留到断言之后：证明 consume_print_events 未依赖 tx 被 drop。
        drop(tx);
    }

    /// 信道提前关闭（未发终局事件）不得静默丢弃已生成正文，也不得报成功：写出已累计部分 + 报错。
    #[tokio::test]
    async fn print_mode_reports_truncated_stream_and_still_writes_text() {
        let (tx, mut rx) = mpsc::channel(8);
        tx.send(env(delta("工"))).await.unwrap();
        tx.send(env(delta("作"))).await.unwrap();
        // 不发 `RunFinished` ⇒ 信道关闭。
        drop(tx);

        let mut out: Vec<u8> = Vec::new();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            consume_print_events(&mut rx, &mut out, None, "test-session", 1, None),
        )
        .await
        .expect("信道关闭 ⇒ 应立即返回，不得挂起")
        .expect_err("未收到终局事件就必须报错（否则退出码为 0 且 stdout 空白）");

        assert!(
            error.to_string().contains(EVENT_TRUNCATED),
            "错误里须能看出是事件流被截断：{error}"
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "工作",
            "已生成的部分仍须写出（宁可半截也不静默丢弃）"
        );
    }

    /// `-p` 的「作废后重放」：`RunFailed` ⇒ 零输出且 `printed_any == false`；`ModelStreamDiscarded` 之后的重放 ⇒ 只留重放那一份。
    #[tokio::test]
    async fn print_mode_drops_discarded_attempt_and_keeps_failed_turn_silent() {
        // ① 失败回合：缓冲里的半句话不写。
        let (tx, mut rx) = mpsc::channel(8);
        tx.send(env(delta("工"))).await.unwrap();
        tx.send(env(delta("作"))).await.unwrap();
        tx.send(env(AgentEvent::RunFailed {
            error: "provider boom".into(),
        }))
        .await
        .unwrap();

        let mut failed_out: Vec<u8> = Vec::new();
        let (printed_any, _) = tokio::time::timeout(
            Duration::from_secs(5),
            consume_print_events(&mut rx, &mut failed_out, None, "test-session", 1, None),
        )
        .await
        .expect("RunFailed 是终局事件，应即返回")
        .expect("消费本身不应异常");
        assert!(
            !printed_any,
            "没写出任何正文 ⇒ printed_any 为假（不补换行）"
        );
        assert!(failed_out.is_empty(), "失败回合必须零输出");

        // ② 作废后重放：只留重放的那一份。
        let (tx, mut rx) = mpsc::channel(8);
        tx.send(env(delta("工"))).await.unwrap();
        tx.send(env(AgentEvent::ModelStreamDiscarded {
            reason: "provider stream error".into(),
        }))
        .await
        .unwrap();
        tx.send(env(delta("完成"))).await.unwrap();
        tx.send(env(finished())).await.unwrap();

        let mut out: Vec<u8> = Vec::new();
        let (printed_any, _) = tokio::time::timeout(
            Duration::from_secs(5),
            consume_print_events(&mut rx, &mut out, None, "test-session", 1, None),
        )
        .await
        .expect("应收到终局事件即返回")
        .unwrap();
        assert!(printed_any, "重放后写出了正文");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "完成",
            "作废的那半句必须丢掉"
        );
    }

    /// 一次性入口的回合边界记忆注入：判据与 TUI 共用，同一份块不推第二次。
    #[tokio::test]
    async fn inject_memory_if_needed_appends_once_and_is_idempotent() {
        let (sink, _rx) = ChannelSink::new(8, LifecyclePolicy::StopWhenConsumerGone);
        let mut wiring = Wiring::ephemeral(None, Box::new(sink));
        let store = ys_tools_memory::MemoryStore::open(&[]);

        // 空索引 ⇒ 什么都不推。
        inject_memory_if_needed(&mut wiring, Some(&store))
            .await
            .unwrap();
        assert!(wiring.session_messages().is_empty(), "空索引不注入");

        store
            .add("build-rule", "构建用 ./scripts/cargo-build.sh", None)
            .unwrap();
        inject_memory_if_needed(&mut wiring, Some(&store))
            .await
            .unwrap();
        let messages = wiring.session_messages();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, ys_core::Role::Harness);
        assert!(matches!(
            &messages[0].content[0],
            ys_core::ContentBlock::Text { text } if text.contains("<memory_index") && text.contains("build-rule")
        ));

        // 第二次：同一份块已在历史里 ⇒ 不再推。
        inject_memory_if_needed(&mut wiring, Some(&store))
            .await
            .unwrap();
        assert_eq!(wiring.session_messages().len(), 1, "不得堆叠第二份块");
    }

    /// 13. 一次性模式的回合号：`-p` / `--json` 走 [`run_single_turn`]（`begin_turn(1)`），所有 `Envelope.turn` 从 1 起。
    #[tokio::test]
    async fn run_single_turn_sets_turn_from_one() {
        let model = MockModel::new("m");
        model.push_text("hello");

        let (sink, mut rx) = ChannelSink::new(
            DEFAULT_CHANNEL_CAPACITY,
            LifecyclePolicy::StopWhenConsumerGone,
        );
        let mut agent = build_agent(
            String::new(),
            PathBuf::from("."),
            Vec::new(),
            default_limits(),
        )
        .unwrap();
        let mut wiring = Wiring::ephemeral(Some(Box::new(model)), Box::new(sink));

        let mut out: Vec<u8> = Vec::new();
        let (run_result, consume_result) = tokio::join!(
            run_single_turn(
                &mut agent,
                &mut wiring,
                SingleTurnInputs {
                    input: AgentInput::text("hi"),
                    budget: Duration::from_secs(60),
                    config: None,
                    subagent: None,
                    debug: None,
                    session_id: "test-session",
                    turn: 1,
                    signal: None,
                }
            ),
            consume_events(&mut rx, &mut out, write_json_envelope, None, 1, None),
        );
        run_result.expect("run_turn 应成功");
        consume_result.expect("consume 应成功");

        let text = String::from_utf8(out).unwrap();
        let turns: Vec<u64> = text
            .lines()
            .map(|l| {
                serde_json::from_str::<serde_json::Value>(l).unwrap()["turn"]
                    .as_u64()
                    .expect("Envelope 应含 turn 字段")
            })
            .collect();

        assert!(!turns.is_empty(), "应至少收到一个信封；text = {text}");
        assert!(text.contains("RunFinished"), "text = {text}");
        assert!(
            turns.iter().all(|&t| t == 1),
            "所有信封的 turn 应从 1 开始；turns = {turns:?}"
        );
    }

    /// 测试模型：先停留 [`SlowToolCallModel::DELAY`] 让预算计时器在回合进行中到点，再返回一个不存在的 tool call 让回合跨轮（abort 探针才能命中 `Abort`）。
    struct SlowToolCallModel;

    impl SlowToolCallModel {
        /// 略长于测试用的 `1s` 预算，保证计时器先到点。
        const DELAY: Duration = Duration::from_millis(1300);

        fn new() -> Self {
            Self
        }
    }

    #[async_trait::async_trait]
    impl ys_model::Model for SlowToolCallModel {
        fn model_id(&self) -> &str {
            "slow-tool-call"
        }

        async fn complete(
            &self,
            _request: ys_model::ModelRequest,
            _sink: &mut dyn ys_model::ModelEventSink,
        ) -> Result<ys_model::ModelResponse, ys_model::ModelError> {
            tokio::time::sleep(Self::DELAY).await;
            Ok(ys_model::ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: ToolCallId("slow-1".into()),
                        name: "noop".into(),
                        arguments: serde_json::Value::Null,
                    }],
                },
                usage: Usage::default(),
                finish_reason: ys_model::FinishReason::ToolCalls,
            })
        }
    }

    /// 13b. 一次性模式的 wall-clock 预算：预算时长取自 `config.toml` 的 `max_turn_duration_secs`（不得写死），到点则以 `Cancelled` 收场；说明行走 stderr 不在本用例范围。
    #[tokio::test]
    async fn budget_exhaustion_cancels_single_turn() {
        // `Config::from_env` 会 `getenv` 凭证 key，须与并发改写 env 的测试串行。
        let mut config = {
            let _guard = crate::test_env::env_lock();
            config::Config::blank()
        };

        let dir = unique_tmp_dir("budget_cancel");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            ys_config::json_to_toml_string(&serde_json::json!({"max_turn_duration_secs": 1})),
        )
        .unwrap();
        config.load_user_config(&path);
        // 不写死时长：断言取到的正是配置里写的 1s（与写入值绑定）。
        assert_eq!(
            config.max_turn_duration(),
            Duration::from_secs(1),
            "预算时长必须来自 config.toml（max_turn_duration_secs）"
        );

        let (sink, mut rx) = ChannelSink::new(
            DEFAULT_CHANNEL_CAPACITY,
            LifecyclePolicy::StopWhenConsumerGone,
        );
        let mut agent = build_agent(
            String::new(),
            PathBuf::from("."),
            Vec::new(),
            ys_component::RunLimits::new(2),
        )
        .unwrap();
        let mut wiring =
            Wiring::ephemeral(Some(Box::new(SlowToolCallModel::new())), Box::new(sink));

        let mut out: Vec<u8> = Vec::new();
        let joined = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(
                run_single_turn(
                    &mut agent,
                    &mut wiring,
                    SingleTurnInputs {
                        input: AgentInput::text("hi"),
                        budget: config.max_turn_duration(),
                        config: None,
                        subagent: None,
                        debug: None,
                        session_id: "test-session",
                        turn: 1,
                        signal: None,
                    }
                ),
                consume_events(&mut rx, &mut out, write_json_envelope, None, 1, None),
            )
        })
        .await;

        let _ = std::fs::remove_dir_all(&dir);

        let (run_result, consume_result) =
            joined.expect("预算到点后回合应结束（预算不生效时回合跑满 max_rounds 收场，非挂起）");
        let result = run_result.expect("turn 应成功返回（Cancelled 是正常 RunResult）");
        consume_result.expect("consume 应成功");
        assert_eq!(
            result.stop_reason,
            StopReason::Cancelled,
            "预算耗尽应以 Cancelled 收场（时长写死为默认 48h ⇒ 本回合 MaxRounds 收场，用例变红）"
        );
    }

    /// 13c. 退出码三档（ADR-001 决策 3）：`Cancelled` / `NoOutput` ⇒ `75`（可重试），`Failed` ⇒ `1`（不可重试），其余 ⇒ `0`。
    #[test]
    fn single_turn_exit_code_has_three_tiers() {
        let cancelled = RunResult {
            stop_reason: StopReason::Cancelled,
            usage: Usage::default(),
            cache_reading: None,
            compaction_usage: ys_core::Usage::default(),
            rounds: 0,
            final_message: None,
        };
        let completed = RunResult {
            stop_reason: StopReason::Completed,
            usage: Usage::default(),
            cache_reading: None,
            compaction_usage: ys_core::Usage::default(),
            rounds: 1,
            final_message: None,
        };
        let no_output = RunResult {
            stop_reason: StopReason::NoOutput,
            usage: Usage::default(),
            cache_reading: None,
            compaction_usage: ys_core::Usage::default(),
            rounds: 1,
            final_message: None,
        };
        // `Failed` 必须与 `Cancelled` **不同码**：调用方靠这个差别决定「重试」还是「报警」。
        let failed = RunResult {
            stop_reason: StopReason::Failed,
            usage: Usage::default(),
            cache_reading: None,
            compaction_usage: ys_core::Usage::default(),
            rounds: 0,
            final_message: None,
        };
        assert_eq!(
            single_turn_exit_code(&cancelled),
            75,
            "被中断（Cancelled）应报可重试档 75"
        );
        assert_eq!(
            single_turn_exit_code(&completed),
            0,
            "正常完成路径退出码不变（回归护栏）"
        );
        // 空产出没有可交差的输出 ⇒ 与中断同档（重试可能拿到输出）。
        assert_eq!(
            single_turn_exit_code(&no_output),
            75,
            "空产出（NoOutput）应报可重试档 75"
        );
        // 故障不可重试，必须与 75 区分（调用方靠这个差别决定重试还是报警）。
        assert_eq!(
            single_turn_exit_code(&failed),
            1,
            "故障（Failed）须报不可重试档 1"
        );
    }

    /// 13d. `--json` 首行是会话记录：`ensure_configured` 之后、先于任何 `Envelope` 写一行 `{"type":"session","id":…}`，id 取文件 stem。
    #[test]
    fn session_record_prints_id_from_file_stem() {
        let line = session_record(Some(Path::new("/tmp/sessions/2026-11-10-abc.jsonl")))
            .expect("有落盘路径时必须输出 session 行");
        let value: Value = serde_json::from_str(&line).expect("session 行必须是合法 JSON");
        assert_eq!(value["type"], "session", "首行 type 必须是 session：{line}");
        assert_eq!(value["id"], "2026-11-10-abc", "id 取文件名 stem：{line}");
        assert!(
            !value["id"].as_str().unwrap_or("").is_empty(),
            "id 不得为空：{line}"
        );

        // 内存会话：没有可 `--resume` 的 id ⇒ 不输出该行（不造一个编造值）。
        assert!(
            session_record(None).is_none(),
            "内存会话（无 session_path）不得输出 session 行"
        );
    }

    /// 15. `sweep_fetched` 的档位 guard：只清 `Primary`，`Override` 档只写不删；「Primary 确实被删」是对照，否则前者可能只是什么都没删。
    #[test]
    fn sweep_fetched_only_cleans_primary_tier() {
        let name_src = "https://example.com/aged-article";

        // ---- 档 3：Override（用户显式指定）→ 只写不删 ----
        let override_dir = unique_tmp_dir("override");
        let override_file = write_aged_fetched(&override_dir, name_src);
        let override_web = WebConfig::offline(FetchedDir::Override(override_dir.clone()));
        // max_age 传 7 天（== 生产常量）：文件 mtime 是 8 天前，确实超龄。
        sweep_fetched(&override_web, FETCHED_MAX_AGE);
        assert!(
            override_file.exists(),
            "Override 档（[paths].fetched）只写不删 —— 用户点名的目录不得被清理；got = {}",
            override_file.display()
        );

        // ---- 档 2：Primary（应用目录）→ 清理生效 ----
        let primary_dir = unique_tmp_dir("primary");
        let primary_file = write_aged_fetched(&primary_dir, name_src);
        let primary_web = WebConfig::offline(FetchedDir::Primary(primary_dir.clone()));
        sweep_fetched(&primary_web, FETCHED_MAX_AGE);
        assert!(
            !primary_file.exists(),
            "Primary 档的超龄落盘文件应被清理（否则上一条断言是空断言）"
        );

        let _ = std::fs::remove_dir_all(&override_dir);
        let _ = std::fs::remove_dir_all(&primary_dir);
    }

    /// 15b. 「未超龄」不删：与 15 形成阈值对照，把 `mtime > cutoff` 这一侧钉住（只测 15 时阈值写反仍可能绿）。
    #[test]
    fn sweep_fetched_keeps_recent_files() {
        let primary_dir = unique_tmp_dir("recent");
        let fresh_file = write_aged_fetched(&primary_dir, "https://example.com/fresh-article");
        // 把 mtime 拨回「刚刚」——在 7 天阈值内。
        std::fs::File::options()
            .write(true)
            .open(&fresh_file)
            .unwrap()
            .set_modified(SystemTime::now())
            .unwrap();

        let web = WebConfig::offline(FetchedDir::Primary(primary_dir.clone()));
        sweep_fetched(&web, FETCHED_MAX_AGE);
        assert!(
            fresh_file.exists(),
            "未超龄（7 天内）的落盘文件不得被清理；got = {}",
            fresh_file.display()
        );

        let _ = std::fs::remove_dir_all(&primary_dir);
    }

    /// 16. `build_agent` 必须把 `limits` 真的挂到 agent 上：漏挂则落回 `RunLimits::default()`，`context_window` 恒为默认值（那就是「1M 模型被提前压缩」的根因）。
    #[test]
    fn build_agent_applies_context_window_from_limits() {
        let mut limits = ys_component::RunLimits::default();
        limits.context_window = 262_144;
        limits.compaction.trigger_ratio = 0.5;

        let agent = build_agent(String::new(), PathBuf::from("."), Vec::new(), limits)
            .expect("空工具表也应能构建");

        assert_eq!(
            agent.context_window(),
            262_144,
            "传入的 limits.context_window 必须生效，否则压缩按错误的窗口触发"
        );
        // 反证：这个值确实不同于「落回默认」的结果（不是恒真断言）
        assert_ne!(
            agent.context_window(),
            ys_component::RunLimits::default().context_window,
            "若仍等于默认窗口，说明 .limits() 没生效"
        );
    }

    /// M2：`build_agent_with_loop` 必须把 `agent-loop` 服务产出的工厂真的装进 Agent。
    /// 只测服务读取不够 —— 工厂被忽略时 builder 仍回落 `BasicLoop`，行为会静默退步。
    #[tokio::test]
    async fn build_agent_with_loop_uses_the_factory() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct MarkLoop(Arc<AtomicBool>);

        #[async_trait::async_trait]
        impl ys_loop::AgentLoop for MarkLoop {
            async fn run_turn(
                &self,
                _input: ys_loop::AgentInput,
                _ctx: &mut ys_component::RuntimeContext<'_>,
            ) -> Result<ys_loop::RunResult, ys_loop::LoopError> {
                self.0.store(true, Ordering::SeqCst);
                Ok(ys_loop::RunResult {
                    stop_reason: ys_core::StopReason::Completed,
                    usage: ys_core::Usage::default(),
                    cache_reading: None,
                    compaction_usage: ys_core::Usage::default(),
                    rounds: 7,
                    final_message: None,
                })
            }
        }

        struct Factory(Arc<AtomicBool>);

        impl crate::agent_loop_service::AgentLoopFactory for Factory {
            fn build(&self) -> Box<dyn ys_loop::AgentLoop> {
                Box::new(MarkLoop(self.0.clone()))
            }
        }

        let called = Arc::new(AtomicBool::new(false));
        let mut agent = build_agent_with_loop(
            String::new(),
            PathBuf::from("."),
            Vec::new(),
            ys_component::RunLimits::default(),
            Some(Arc::new(Factory(called.clone()))),
        )
        .expect("带 loop factory 也应能构建");

        let model = ys_model::MockModel::new("m");
        let mut session = ys_session::MemorySession::new();
        let mut events = ys_event::CollectingSink::new();
        let result = agent
            .run_turn(
                ys_loop::AgentInput::text("go"),
                AgentPorts::new(Some(&model), &mut session, &mut events, None),
            )
            .await
            .unwrap();
        assert!(
            called.load(Ordering::SeqCst),
            "agent-loop 服务产出的工厂必须真被调用（否则 builder 回落 BasicLoop）"
        );
        assert_eq!(result.rounds, 7, "结果应来自自定义 Loop");
    }

    /// `resolve_limits` 必须真的从 `Config` 取值（装配这一步若写成 `RunLimits::default()`，`build_agent` 侧用例照样全绿），断言的数刻意与默认值不同以免恒真。
    #[test]
    fn resolve_limits_reads_window_and_policy_from_config() {
        // `Config::from_env` 会 `getenv` 四个凭证 key，而别的用例正在 `env_lock` 下改写它们 ⇒ 只读也要持锁串行化。
        let _guard = crate::test_env::env_lock();

        let dir = unique_tmp_dir("resolve_limits");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "max_rounds = 42\n\n[context_window]\nresolve-limits-model = 262144\n\n[compaction]\ntrigger_ratio = 0.5\nkeep_ratio = 0.25\n",
        )
        .unwrap();

        // `model` 随即被覆盖；`getenv` 仍须与改写同一 key 的测试串行。
        let mut config = config::Config::blank();
        config.model = "resolve-limits-model".into();
        config.load_user_config(&path);

        let limits = resolve_limits(&config);

        // 声明 262144 在默认上限下可能封顶、也可能不封；断言机制而不是数字（上限可调）。
        let cap = config::DEFAULT_CONTEXT_CAP_TOKENS;
        assert_eq!(
            limits.context_window,
            config.effective_context_window(),
            "resolve_limits 必须走 effective 口径"
        );
        assert_eq!(
            limits.context_window,
            262_144.min(cap),
            "有效窗口 = min(声明 262144, 默认上限)"
        );
        assert_ne!(
            limits.context_window,
            ys_component::RunLimits::default().context_window,
            "若等于库默认窗口，说明装配没引用 config"
        );
        assert_eq!(
            limits.compaction.trigger_ratio, 0.5,
            "compact_policy 必须来自 config"
        );
        assert_eq!(limits.compaction.keep_ratio, 0.25, "逐字段独立覆盖");
        assert_ne!(
            limits.compaction.trigger_ratio,
            ys_component::CompactPolicy::default().trigger_ratio,
            "若等于默认 0.85，说明装配没引用 config"
        );
        assert_eq!(
            limits.max_rounds, 42,
            "max_rounds 必须来自 config（config.toml 的显式值）"
        );
        assert_eq!(
            limits.max_rounds,
            config.max_rounds(),
            "resolve_limits 必须逐值取自 config.max_rounds()"
        );

        // 缺省回落 `u32::MAX`（= 不设）；断言取值与库默认（10）不同，避免恒真。
        let dir_default = unique_tmp_dir("resolve_limits_default");
        let path_default = dir_default.join("config.toml");
        std::fs::write(
            &path_default,
            "[context_window]\nresolve-limits-model = 262144\n",
        )
        .unwrap();
        let mut config_default = config::Config::blank();
        config_default.model = "resolve-limits-model".into();
        config_default.load_user_config(&path_default);
        let limits_default = resolve_limits(&config_default);
        assert_eq!(
            limits_default.max_rounds,
            config_default.max_rounds(),
            "缺省时必须取自 config.max_rounds()"
        );
        assert_eq!(limits_default.max_rounds, u32::MAX, "缺省 = 不设");
        assert_ne!(
            limits_default.max_rounds,
            ys_component::RunLimits::default().max_rounds,
            "app 产品默认必须与库的保守默认（10）分离（防恒真）"
        );

        // 流中断重试：缺省走 app 产品默认（非零），与库默认（`0` = 关闭）分离。
        assert_eq!(
            limits_default.stream_interrupt_retries,
            ys_component::DEFAULT_STREAM_INTERRUPT_RETRIES,
            "缺省必须走 app 产品默认"
        );
        assert_ne!(
            limits_default.stream_interrupt_retries,
            ys_component::RunLimits::default().stream_interrupt_retries,
            "若等于库默认 0，说明装配没接上（主轮就不会重试）"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir_default);
    }

    /// `stream_interrupt_retries` 可被 `config.toml` 覆盖（`0` = 关闭）。
    #[test]
    fn resolve_limits_reads_stream_interrupt_retries_from_config() {
        let _guard = crate::test_env::env_lock();

        for (raw, expect) in [("1", 1u32), ("0", 0), ("3", 3)] {
            let dir = unique_tmp_dir("resolve_limits_stream_retry");
            let path = dir.join("config.toml");
            std::fs::write(&path, format!("stream_interrupt_retries = {raw}\n")).unwrap();

            let mut config = config::Config::blank();
            config.model = "resolve-limits-model".into();
            config.load_user_config(&path);

            assert_eq!(
                resolve_limits(&config).stream_interrupt_retries,
                expect,
                "config.toml 的显式值必须生效（raw = {raw}）"
            );

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// N16：`resolve_limits` 把回合级工具结果预算设为有效窗口的 1/4；派生值是必需的默认值。
    #[test]
    fn resolve_limits_sets_turn_budget_from_window() {
        let _guard = crate::test_env::env_lock();

        let dir = unique_tmp_dir("resolve_limits_budget");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            ys_config::json_to_toml_string(
                &serde_json::json!({ "context_window": { "budget-model": 262144 } }),
            ),
        )
        .unwrap();
        let mut config = config::Config::blank();
        config.model = "budget-model".into();
        config.load_user_config(&path);

        let limits = resolve_limits(&config);
        assert_eq!(
            limits.max_turn_tool_result_tokens,
            limits.context_window / 4,
            "回合级预算必须 == 有效窗口 / 4"
        );
        assert_ne!(
            limits.max_turn_tool_result_tokens, 0,
            "预算不得为 0（0 = 关闭闸门）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A4 / A6 / 重复批的应用默认值必须从 config 接进 `RunLimits`：缺省 12 / 60 / 3，配置显式 `0` 时保持 0（关闭）。
    #[test]
    fn resolve_limits_sets_reminder_thresholds_from_config() {
        let _guard = crate::test_env::env_lock();

        let mut config = config::Config::blank();
        config.model = "reminder-model".into();
        let limits = resolve_limits(&config);
        assert_eq!(limits.batch_nudge_at_tool_calls, 12, "app 默认 A4 阈值");
        assert_eq!(limits.soft_round_advice_at, 60, "app 默认 A6 阈值");
        assert_eq!(
            limits.repeat_nudge_at,
            ys_component::DEFAULT_REPEAT_NUDGE_AT,
            "app 默认重复批阈值"
        );
        assert_ne!(
            limits.batch_nudge_at_tool_calls,
            ys_component::RunLimits::default().batch_nudge_at_tool_calls,
            "必须与库面默认 0 分离（防恒真）"
        );
        assert_ne!(
            limits.soft_round_advice_at,
            ys_component::RunLimits::default().soft_round_advice_at,
            "必须与库面默认 0 分离（防恒真）"
        );
        assert_ne!(
            limits.repeat_nudge_at,
            ys_component::RunLimits::default().repeat_nudge_at,
            "必须与库面默认 0 分离（防恒真）"
        );

        // 显式 0 ⇒ 关闭；不得被 app 默认 12 / 60 / 3 覆盖。
        let dir = unique_tmp_dir("resolve_limits_reminders_zero");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "batch_nudge_at_tool_calls = 0\nsoft_round_advice_at = 0\nrepeat_nudge_at = 0\n",
        )
        .unwrap();
        let mut config = config::Config::blank();
        config.model = "reminder-model".into();
        config.load_user_config(&path);
        let limits = resolve_limits(&config);
        assert_eq!(limits.batch_nudge_at_tool_calls, 0, "0 = 关闭");
        assert_eq!(limits.soft_round_advice_at, 0, "0 = 关闭");
        assert_eq!(limits.repeat_nudge_at, 0, "0 = 关闭");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// D5：`run_start` 并列记录声明窗口与有效窗口，原字段名保持声明值。
    #[test]
    fn run_start_records_declared_and_effective_context_window() {
        let _guard = crate::test_env::env_lock();
        let mut config = config::Config::blank();
        config.model = "MiniMax-M3".into(); // 内置表声明 1M

        let fields = run_start_fields(&config, None, &[]);
        assert_eq!(
            fields["limits"]["context_window"],
            json!(1_000_000),
            "原字段名保留声明值（既有日志消费方）"
        );
        assert_eq!(
            fields["limits"]["context_window_effective"],
            json!(config.effective_context_window()),
            "新增字段给出默认上限下的有效窗口"
        );
    }

    /// `-p` / `--json` 的读数行由消费者侧汇总但不出现于任何输出通道（stdout 承载结果、stderr 只在异常时说话），只落 debug。
    #[tokio::test]
    async fn consume_events_returns_run_reading_and_keeps_stdout_clean() {
        let (tx, mut rx) = mpsc::channel(8);
        tx.send(env(AgentEvent::RoundStarted { round: 1 }))
            .await
            .unwrap();
        tx.send(env(delta("a"))).await.unwrap();
        tx.send(env(finished())).await.unwrap();

        let mut out: Vec<u8> = Vec::new();
        let consumed = consume_events(&mut rx, &mut out, write_json_envelope, None, 7, None)
            .await
            .unwrap();

        assert!(
            consumed.reading.starts_with("turn=7 rounds=1 "),
            "读数行仍要按调用方给的回合号汇总（供 debug 记录）：{}",
            consumed.reading
        );
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            !stdout.contains("tpr_x100") && !stdout.contains("turn=7 rounds="),
            "读数行不得混入 stdout：{stdout}"
        );
    }

    /// 回合失败时 stderr 不写读数行（调用方要的是结果与错误）；本用例断言 stderr 为空且暴露回合错误。
    #[tokio::test]
    async fn failed_turn_writes_no_reading_line_to_stderr() {
        let model = MockModel::new("m");
        model.push_error("provider boom");

        let (sink, mut rx) = ChannelSink::new(
            DEFAULT_CHANNEL_CAPACITY,
            LifecyclePolicy::StopWhenConsumerGone,
        );
        let mut agent = build_agent(
            String::new(),
            PathBuf::from("."),
            Vec::new(),
            default_limits(),
        )
        .unwrap();
        let mut wiring = Wiring::ephemeral(Some(Box::new(model)), Box::new(sink));

        let mut stdout: Vec<u8> = Vec::new();
        let (run_result, consume_result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                run_single_turn(
                    &mut agent,
                    &mut wiring,
                    SingleTurnInputs {
                        input: AgentInput::text("hi"),
                        budget: Duration::from_secs(60),
                        config: None,
                        subagent: None,
                        debug: None,
                        session_id: "test-session",
                        turn: 1,
                        signal: None,
                    }
                ),
                consume_print_events(&mut rx, &mut stdout, None, "test-session", 1, None),
            )
        })
        .await
        .expect("失败回合也应在超时内收场");

        assert!(run_result.is_err(), "模型错误应使回合失败");
        let (printed_any, _consumed) = consume_result
            .as_ref()
            .expect("RunFailed 是终局事件，消费应成功");
        assert!(!*printed_any, "错误回合没有文本增量");
        assert!(stdout.is_empty(), "stdout 必须干净（读数只进 debug）");

        let mut stderr: Vec<u8> = Vec::new();
        let outcome = finish_after_reading(&mut stderr, run_result, consume_result);

        let err = outcome
            .err()
            .expect("回合错误必须继续传播（调用方据此非零退出）");
        assert!(
            err.to_string().contains("provider boom"),
            "暴露的应是回合错误：{err}"
        );
        assert!(
            stderr.is_empty(),
            "一次性模式的 stderr 不得承载读数行：{:?}",
            String::from_utf8(stderr).unwrap()
        );
    }

    /// 收尾的错误优先级：回合与消费都失败 ⇒ 暴露回合错误，但消费异常仍先落一行 stderr。
    #[test]
    fn finish_after_reading_reports_consume_breakage_and_prefers_turn_error() {
        let mut stderr: Vec<u8> = Vec::new();
        let err = finish_after_reading(
            &mut stderr,
            Err::<RunResult, _>(io::Error::other("turn boom")),
            Err::<(), _>(io::Error::other("consume boom")),
        )
        .err()
        .expect("两个错误都必须传播");
        assert!(
            err.to_string().contains("turn boom"),
            "回合错误优先于消费错误：{err}"
        );
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(
            stderr.contains(EVENT_STREAM_BROKEN) && stderr.contains("consume boom"),
            "消费异常仍须留一行 stderr：{stderr:?}"
        );
        assert_eq!(
            stderr.trim_end().lines().count(),
            1,
            "恰为一行，且不含读数：{stderr:?}"
        );
    }

    /// 回合成功且消费成功 ⇒ stderr 完全干净（正常路径零噪音）。
    #[test]
    fn finish_after_reading_stays_silent_on_success() {
        let ok_run = RunResult {
            stop_reason: StopReason::Completed,
            usage: Usage::default(),
            cache_reading: None,
            compaction_usage: ys_core::Usage::default(),
            rounds: 1,
            final_message: None,
        };
        let mut stderr: Vec<u8> = Vec::new();
        let out = finish_after_reading(
            &mut stderr,
            Ok::<_, io::Error>(ok_run),
            Ok::<_, io::Error>(7_u8),
        );
        let (_, consumed) = out.expect("两边都成功时必须返回结果");
        assert_eq!(consumed, 7, "消费结果原样带出");
        assert!(stderr.is_empty(), "成功路径 stderr 必须为空");
    }

    /// debug 开启时 `run_reading` 必须落一条记录（`ev` 是开放的 `&'static str`）。
    #[test]
    fn run_reading_debug_record_is_written_when_debug_enabled() {
        let dir = unique_tmp_dir("run_reading");
        let _guard = env_lock();
        let _slot =
            crate::logging::LogDirGuard::set(dir.clone(), crate::logging::LogDirSource::Override);
        let _cfg = debug_log::DebugConfigGuard::set(true, debug_log::ArgsMode::Head);

        let session = dir.join("2026-10-29-reading.jsonl");
        let log_dir = crate::logging::resolve_log_dir().expect("测试日志目录应可解析");
        let path = debug_log::debug_path_for(Some(&session), &log_dir);
        let mut sink =
            debug_log::open_enabled(true, Some(&session), Some(&log_dir)).expect("sink 应打开");
        record_run_reading(
            &mut sink,
            "2026-10-29-reading",
            2,
            "turn=2 rounds=3 tools=4",
        );
        sink.flush("RunFinished");

        let content = std::fs::read_to_string(&path).unwrap();
        let record = content
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|record| record["ev"] == "run_reading")
            .expect("debug 开启时应产生 run_reading 记录");
        assert_eq!(record["turn"], json!(2));
        assert_eq!(record["line"], json!("turn=2 rounds=3 tools=4"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 生产 `run_reading` 记录必须同时带 `line` 与结构化数字字段：bench 的 N16 门禁直接读 `tpr_x100` / `input_med`。
    #[test]
    fn run_reading_debug_record_carries_structured_fields() {
        let dir = unique_tmp_dir("run_reading_fields");
        let _guard = env_lock();
        let _slot =
            crate::logging::LogDirGuard::set(dir.clone(), crate::logging::LogDirSource::Override);
        let _cfg = debug_log::DebugConfigGuard::set(true, debug_log::ArgsMode::Head);

        let session = dir.join("2026-10-29-reading-fields.jsonl");
        let log_dir = crate::logging::resolve_log_dir().expect("测试日志目录应可解析");
        let path = debug_log::debug_path_for(Some(&session), &log_dir);
        let mut sink =
            debug_log::open_enabled(true, Some(&session), Some(&log_dir)).expect("sink 应打开");

        // 一轮、一次工具调用、一条 input=128 的 usage ⇒ tpr_x100=100、input_med=128。
        let t0 = Instant::now();
        let mut clock = RoundClock::default();
        let _ = clock.observe(&env(AgentEvent::RoundStarted { round: 1 }), t0);
        let _ = clock.observe(&env(delta("x")), t0 + Duration::from_millis(10));
        let _ = clock.observe(
            &env(AgentEvent::ToolCall {
                call: ToolCall {
                    id: ToolCallId("c1".into()),
                    name: "read".into(),
                    arguments: Value::Null,
                },
            }),
            t0 + Duration::from_millis(20),
        );
        let _ = clock.observe(
            &env(AgentEvent::ToolResult {
                id: ToolCallId("c1".into()),
                result: ys_core::ToolResult::text("ok", false),
            }),
            t0 + Duration::from_millis(30),
        );
        let _ = clock.observe(
            &env(AgentEvent::RoundUsage {
                purpose: ys_event::RoundPurpose::Turn,
                round: 1,
                usage: Usage {
                    input_tokens: 128,
                    output_tokens: 4,
                    ..Default::default()
                },
            }),
            t0 + Duration::from_millis(40),
        );
        // 开第二轮即关闭第一轮（累加进 totals）。
        let _ = clock.observe(
            &env(AgentEvent::RoundStarted { round: 2 }),
            t0 + Duration::from_millis(50),
        );

        let line = clock.summary_line(1);
        record_run_reading(&mut sink, "2026-10-29-reading-fields", 1, &line);
        sink.flush("RunFinished");

        let content = std::fs::read_to_string(&path).unwrap();
        let record = content
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|record| record["ev"] == "run_reading")
            .expect("debug 开启时应产生 run_reading 记录");
        assert_eq!(record["line"], json!(line), "人读出口保留");
        assert_eq!(record["tpr_x100"], json!(100), "1 轮 1 次工具调用");
        assert_eq!(record["input_med"], json!(128));
        assert_eq!(record["rounds"], json!(1));
        assert_eq!(record["tools"], json!(1));
        assert_eq!(record["turn"], json!(1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 推理强度只发给声明支持的 provider，且模型级方言还要求 id 能解析出代际（fail-closed）；能力位通过不等于每个模型都发。
    #[test]
    fn reasoning_effort_is_gated_by_provider_compat() {
        use ys_model_openai_compat::compat::ProviderCompat;

        // 能力位关：无论模型为何都不发。
        for model in ["glm-5.3", "any-model"] {
            assert_eq!(
                reasoning_effort_for(&ProviderCompat::standard(), model, Some("high")),
                None
            );
            assert_eq!(
                reasoning_effort_for(&ProviderCompat::deepseek(), model, Some("high")),
                None
            );
        }

        // `Verbatim` 方言原样透传 —— 回归锚点：GLM 的折叠不得影响 opencode-go。
        let opencode = ProviderCompat::opencode_go();
        assert_eq!(
            reasoning_effort_for(&opencode, "any-model", Some("high")),
            Some("high".to_string())
        );
        assert_eq!(
            reasoning_effort_for(&opencode, "any-model", Some("xhigh")),
            Some("xhigh".to_string())
        );

        // GLM：能力位 + id 可识别 + 按代际折叠到该代际真正接受的集合。
        let glm = ProviderCompat::glm();
        for (model, configured, expected) in [
            ("glm-5.3", "xhigh", Some("max")),
            ("glm-5.3", "off", Some("low")),
            ("glm-5.3", "medium", Some("high")),
            ("glm-5.3-flash", "minimal", Some("low")),
            ("glm-5.2", "low", Some("high")),
            // 5.2 之前的代际（`glm-5` 解析为 `(5, 0)`）实测接受全集（含 `xhigh`），原样透传。
            ("glm-5", "high", Some("high")),
            ("glm-5", "xhigh", Some("xhigh")),
            // `off` 不是合法 wire 值（原样发返回 code 1210）⇒ `< (5,2)` 映射到 `minimal`。
            ("glm-5", "off", Some("minimal")),
            // 代际无法从 id 解析 ⇒ fail-closed。
            ("unknown-model", "high", None),
        ] {
            assert_eq!(
                reasoning_effort_for(&glm, model, Some(configured)).as_deref(),
                expected,
                "model = {model}, configured = {configured}"
            );
            // 无配置值时任何档位都不发。
            assert_eq!(
                reasoning_effort_for(&glm, model, None),
                None,
                "model = {model}, configured = None"
            );
        }
    }

    /// `run_start` 的 `gen_ai.request.reasoning_effort` 记录的是 wire 值（模型级门控与方言折叠之后），不是原始配置值。
    #[test]
    fn run_start_records_wire_reasoning_effort() {
        let dir = unique_tmp_dir("wire_effort");
        let path = dir.join("config.toml");
        std::fs::write(&path, "reasoning_effort = \"xhigh\"\n").unwrap();
        let mut config = config::Config::blank();
        config.load_user_config(&path);
        assert_eq!(
            config.reasoning_effort(),
            Some("xhigh"),
            "前置：配置值是 `xhigh`（否则下面的折叠断言无法区分）"
        );

        // GLM 5.3：`xhigh` 折叠为 `max`。
        config.provider = Some("glm".into());
        config.model = "glm-5.3".into();
        let fields = run_start_fields(&config, None, &[]);
        assert_eq!(
            fields["gen_ai.request.reasoning_effort"],
            json!("max"),
            "记录的必须是折叠后的 wire 值"
        );

        // 5.2 之前的代际：接受全集（含 `xhigh`）⇒ 原样记录。
        config.model = "glm-5".into();
        let fields = run_start_fields(&config, None, &[]);
        assert_eq!(
            fields["gen_ai.request.reasoning_effort"],
            json!("xhigh"),
            "5.2 之前的代际接受 `xhigh`，wire 值就是配置值"
        );

        // 无法解析出 GLM 代际的 id：不发 ⇒ `null`。
        config.model = "unknown-model".into();
        let fields = run_start_fields(&config, None, &[]);
        assert_eq!(
            fields["gen_ai.request.reasoning_effort"],
            Value::Null,
            "模型级门控 fail-closed 时请求体里没有该字段 ⇒ 必须记 `null`"
        );

        // `Verbatim` 方言：原样透传。
        config.provider = Some("opencode-go".into());
        config.model = "any-model".into();
        let fields = run_start_fields(&config, None, &[]);
        assert_eq!(
            fields["gen_ai.request.reasoning_effort"],
            json!("xhigh"),
            "`Verbatim` 方言不得折叠"
        );
    }

    /// 两组默认常数不许漂移（跨 crate 守卫）：生产路径总是显式注入 app 侧配置 ⇒ 生效的是 app 侧常量，适配器侧默认值在生产上惰性。
    #[test]
    fn adapter_and_app_defaults_do_not_drift() {
        let app_retry = config::ModelRetryConfig::default();
        let adapter_retry = RetryConfig::default();
        assert_eq!(
            app_retry.max_attempts, adapter_retry.max_attempts,
            "model_retry.max_attempts 默认值两边必须一致"
        );
        assert_eq!(
            app_retry.base_delay_ms, adapter_retry.base_delay_ms,
            "model_retry.base_delay_ms 默认值两边必须一致"
        );
        assert_eq!(
            app_retry.max_delay_ms, adapter_retry.max_delay_ms,
            "model_retry.max_delay_ms 默认值两边必须一致"
        );

        let app_timeout = config::ModelTimeoutConfig::default();
        let adapter_timeout = TimeoutConfig::default();
        assert_eq!(
            app_timeout.connect_secs, adapter_timeout.connect_secs,
            "model_timeout.connect_secs 默认值两边必须一致"
        );
        assert_eq!(
            app_timeout.idle_secs, adapter_timeout.idle_secs,
            "model_timeout.idle_secs 默认值两边必须一致"
        );
    }

    // skills 启动装配（T13）

    /// `fixed_prompt_tokens` 由 system prompt 与工具表派生（工具表的 JSON spec 本身就占 token）：必须 > 0 且随 prompt 增长。
    #[test]
    fn fixed_prompt_tokens_derives_from_prompt_and_tool_specs() {
        let specs = vec![ys_tool::ToolSpec::new(
            "read",
            "Read file contents",
            serde_json::json!({"type": "object"}),
        )];

        let short = fixed_prompt_tokens("hi", &specs);
        let long = fixed_prompt_tokens(&"x".repeat(4096), &specs);
        assert!(short > 0, "工具表 spec 本身即固定开销");
        assert!(
            long > short,
            "prompt 变长 ⇒ 固定开销必须变长（{short} → {long}）"
        );

        // 边界：空 prompt + 空工具表 ⇒ 0（估算器对空串给 0，`[]` 也只有 2 字节）
        assert_eq!(fixed_prompt_tokens("", &[]), 0);
        assert_eq!(fixed_prompt_tokens("abcdefgh", &[]), 2);
    }

    /// R5：固定开销 ≥ 压缩触发点 ⇒ 必须有提示，差一个 token 就不提示（两条对照防「永远返回 `Some`」过测）。
    #[test]
    fn fixed_cost_note_fires_when_trigger_point_is_out_of_reach() {
        let mut limits = ys_component::RunLimits::default();
        limits.context_window = 8_000;
        let trigger = limits.compaction.trigger_at(8_000);
        assert!(trigger > 0, "测试前提：触发点非零（P1 不变量给的兜底）");

        limits.fixed_prompt_tokens = trigger;
        let note = fixed_cost_note(&limits).expect("固定开销 = 触发点 ⇒ 必须提示");
        assert!(
            note.contains(&trigger.to_string()),
            "提示应给出触发点：{note}"
        );
        assert!(note.contains("context_window"), "提示应可操作：{note}");

        // 差一个 token ⇒ 仍装得下 ⇒ 不提示。
        limits.fixed_prompt_tokens = trigger - 1;
        assert!(fixed_cost_note(&limits).is_none(), "未达触发点不该打扰用户");

        // 真实量级的对照：128k 窗口装得下 ~9.6k 的 skill 目录。
        let mut wide = ys_component::RunLimits::default();
        wide.fixed_prompt_tokens = 9_600;
        assert!(
            fixed_cost_note(&wide).is_none(),
            "128k 窗口下 skill 目录（~9.6k）远不到触发点"
        );
    }

    /// 启动期提示合并成一条、绝不互相覆盖（五类来源彼此独立，丢任何一条用户就少了可操作信息）。
    #[test]
    fn startup_hints_merge_all_sources() {
        let merged = startup_hints(
            Some("tool-hint".into()),
            &["skill-diag-a".to_string(), "skill-diag-b".to_string()],
            &[],
            Some("custom-note".into()),
            Some("fixed-note".into()),
            Some("memory-note".into()),
            Path::new("/nonexistent-yushan-cwd"),
        )
        .expect("五源皆有 ⇒ 一条提示");

        for part in [
            "tool-hint",
            "skill-diag-a",
            "skill-diag-b",
            "custom-note",
            "fixed-note",
            "memory-note",
        ] {
            assert!(merged.contains(part), "合并后不得丢掉 `{part}`：{merged}");
        }
        assert!(merged.starts_with("tool-hint"), "工具降级在最前：{merged}");
        assert!(merged.ends_with("memory-note"), "记忆降级在最后：{merged}");
        assert_eq!(merged.lines().count(), 6, "一行一事：{merged}");
        // 顺序就是拼接顺序，逐行相等（不是只「含」）。
        assert_eq!(
            merged.lines().collect::<Vec<_>>(),
            vec![
                "tool-hint",
                "skill-diag-a",
                "skill-diag-b",
                "custom-note",
                "fixed-note",
                "memory-note",
            ],
            "五源顺序不得变"
        );

        // 全空 ⇒ None（不留空行）。
        assert!(startup_hints(None, &[], &[], None, None, None, Path::new("/nonexistent-yushan-cwd")).is_none());

        // **只有 skill 诊断**也要出（工具侧没有不能把 skill 侧吞掉）。
        assert_eq!(
            startup_hints(None, &["x".into()], &[], None, None, None, Path::new("/nonexistent-yushan-cwd")).as_deref(),
            Some("x")
        );

        // **只有记忆降级**也要出（别的源全空不能把它吞掉）。
        assert_eq!(
            startup_hints(None, &[], &[], None, None, Some("mem".into()), Path::new("/nonexistent-yushan-cwd")).as_deref(),
            Some("mem")
        );
    }

    /// 目录失败提示前置且不覆盖既有启动期提示。
    #[test]
    fn with_catalog_hint_prepends_and_preserves_existing() {
        assert_eq!(
            with_catalog_hint(None, Some("catalog-note".into())).as_deref(),
            Some("catalog-note")
        );
        assert_eq!(
            with_catalog_hint(Some("原有提示".into()), Some("catalog-note".into())).as_deref(),
            Some("catalog-note\n原有提示"),
            "目录失败最要紧，必须排在最前"
        );
        assert_eq!(
            with_catalog_hint(Some("原有提示".into()), None).as_deref(),
            Some("原有提示"),
            "无提示必须原样返回"
        );
    }

    #[test]
    fn with_session_recovery_hint_preserves_existing_hint_and_skips_empty() {
        let recovery = ys_session::SessionRecovery {
            repaired_tool_calls: 1,
            normalized_tool_arguments: 0,
            skipped_lines: 2,
        };
        let merged = with_session_recovery_hint(Some("原有提示".into()), Some(recovery))
            .expect("修复摘要应形成提示");
        assert!(merged.starts_with("原有提示\nSession recovery:"));
        assert!(merged.contains("1 interrupted tool call"));
        assert!(merged.contains("2 corrupt session lines"));

        assert_eq!(
            with_session_recovery_hint(Some("原有提示".into()), None).as_deref(),
            Some("原有提示"),
            "无修复任务时必须原样返回"
        );
    }

    /// 退出提示行：会话文件已落盘 ⇒ `session: <id>`（id = 文件 stem）；惰性新会话无文件 ⇒ `None`（否则打出 `--resume` 找不到的 id）。
    #[test]
    fn session_exit_line_requires_persisted_file() {
        let dir = unique_tmp_dir("session_exit_line");
        let path = dir.join("2026-10-10-abc.jsonl");
        assert_eq!(exit_line_for(Some(&path), true), None, "未落盘不得打 id");
        assert_eq!(exit_line_for(None, true), None, "一次性会话无文件");

        std::fs::write(&path, "{}\n").unwrap();
        assert_eq!(
            exit_line_for(Some(&path), true).as_deref(),
            Some("session: 2026-10-10-abc"),
            "id 取文件 stem"
        );

        // 目录（而非文件）同名时不算落盘：`is_file` 而非 `exists`。
        let as_dir = dir.join("2026-10-10-dir.jsonl");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert_eq!(exit_line_for(Some(&as_dir), true), None);
    }

    /// 非面向人的终端不吐收尾提示（`human_facing = false`）：管道 / 脚本调用下 `-p` 的 stderr 必须全空。
    #[test]
    fn exit_line_is_silent_when_stderr_is_not_human_facing() {
        let dir = unique_tmp_dir("exit_line_tty");
        let path = dir.join("2026-10-10-tty.jsonl");
        std::fs::write(&path, "{}\n").unwrap();

        assert_eq!(
            exit_line_for(Some(&path), false),
            None,
            "管道调用不得收到 `session: <id>`"
        );
        assert_eq!(
            exit_line_for(Some(&path), true).as_deref(),
            Some("session: 2026-10-10-tty"),
            "终端里仍要给人看"
        );
    }

    /// 自定义 prompt 提示：两个条件同时成立才出（有自定义 SYSTEM.md 且发现了 skill），否则是纯噪音。
    #[test]
    fn custom_prompt_note_requires_both_conditions() {
        let _guard = env_lock();
        let _env = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        let home = unique_tmp_dir("nonexistent_note_home");
        // SAFETY: 调用方持有 env_lock，独占这两个 key 的修改与恢复。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }

        let dir = unique_tmp_dir("custom_note");
        assert!(
            custom_prompt_note(&dir, 3).is_none(),
            "无自定义 prompt ⇒ 无提示"
        );

        let system_dir = dir.join(".yushan");
        std::fs::create_dir_all(&system_dir).unwrap();
        std::fs::write(system_dir.join("SYSTEM.md"), "Custom").unwrap();

        assert!(
            custom_prompt_note(&dir, 0).is_none(),
            "一个 skill 都没有 ⇒ 无提示（避免噪音）"
        );
        let note = custom_prompt_note(&dir, 3).expect("两者皆有 ⇒ 提示");
        assert!(note.contains('3'), "提示应给出 skill 数：{note}");
        assert!(
            note.contains("/skill-name"),
            "提示应指出确定性路线仍可用：{note}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `-p` / `--json` 的 task 也展开（三模式行为一致）：命中已知 skill 时改写成带正文的信封，普通 task 逐字节不变。
    #[test]
    fn print_task_skill_invocation_is_expanded_like_the_tui_path() {
        let dir = unique_tmp_dir("expand_task");
        let skill_dir = dir.join("git-status");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: git-status\ndescription: 状态\n---\n正文第一行\n",
        )
        .unwrap();
        let (entries, diags) = crate::skills::scan(std::slice::from_ref(&dir));
        assert_eq!(entries.len(), 1, "测试前提：{diags:?}");

        let expanded = expand_task("/git-status 现在改了什么".to_string(), &entries);
        assert!(
            expanded.contains("<skill name=\"git-status\""),
            "{expanded}"
        );
        assert!(expanded.contains("正文第一行"), "{expanded}");
        assert!(
            expanded.contains("现在改了什么"),
            "参数原样保留：{expanded}"
        );

        let plain = "修一下这个 bug".to_string();
        assert_eq!(
            expand_task(plain.clone(), &entries),
            plain,
            "非 skill 的 task 必须逐字节不变"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `finalize_turn_meta`：title 折叠空白且取展开前原文、幂等；`workspace` 与 `cwd` 各存一份、互不覆盖，`cwd` 写一次就不再变。
    #[tokio::test]
    async fn finalize_turn_meta_writes_title_once_and_refreshes_stats() {
        let dir = unique_tmp_dir("finalize");
        let mut wiring =
            Wiring::persistent_new(None, Box::new(ys_event::CollectingSink::new()), dir.clone())
                .await
                .unwrap();
        let mut stats = status::TurnStats::default();
        stats.record(&Usage {
            input_tokens: 11,
            output_tokens: 4,
            ..Default::default()
        });

        finalize_turn_meta(
            &mut wiring,
            Some("  第一条   用户消息  "),
            Some("deepseek"),
            Some("deepseek-chat"),
            None,
            None,
            None,
            Some(Path::new("/tmp/yushan-tree")),
            Some(Path::new("/tmp/ys-cwd/A")),
            &stats,
        )
        .await
        .unwrap();

        let path = wiring.session_path().unwrap().to_path_buf();
        let content = std::fs::read_to_string(&path).unwrap();
        // 首行必须是 meta（不是裸 Message）。
        let meta: ys_session::SessionMeta =
            serde_json::from_str(content.lines().next().unwrap()).unwrap();
        assert_eq!(meta.title.as_deref(), Some("第一条 用户消息"), "折叠空白");
        assert_eq!(meta.provider.as_deref(), Some("deepseek"));
        assert_eq!(meta.model.as_deref(), Some("deepseek-chat"));
        assert_eq!(meta.input_tokens, 11);
        assert_eq!(meta.output_tokens, 4);
        assert_eq!(meta.turns, 1);
        assert_eq!(
            meta.workspace.as_deref(),
            Some(Path::new("/tmp/yushan-tree")),
            "attach 状态应把工作树路径写进 meta"
        );
        assert_eq!(
            meta.cwd.as_deref(),
            Some(Path::new("/tmp/ys-cwd/A")),
            "启动 cwd 应写进 meta（与 workspace 各存一份）"
        );

        // 第二次：title 幂等、tokens / turns 刷新；`workspace` 传 `None` 不得清空已落盘值；`cwd` 传另一个目录也不改写归属。
        stats.record(&Usage {
            input_tokens: 1,
            output_tokens: 1,
            ..Default::default()
        });
        finalize_turn_meta(
            &mut wiring,
            Some("第二条"),
            Some("deepseek"),
            Some("deepseek-chat"),
            None,
            None,
            None,
            None,
            Some(Path::new("/tmp/ys-cwd/B")),
            &stats,
        )
        .await
        .unwrap();
        let meta = wiring.meta().unwrap();
        assert_eq!(
            meta.title.as_deref(),
            Some("第一条 用户消息"),
            "title 只写一次"
        );
        assert_eq!(meta.turns, 2);
        assert_eq!(meta.input_tokens, 12);
        assert_eq!(
            meta.workspace.as_deref(),
            Some(Path::new("/tmp/yushan-tree")),
            "workspace 传 None 不得清空已记录的工作树"
        );
        assert_eq!(
            meta.cwd.as_deref(),
            Some(Path::new("/tmp/ys-cwd/A")),
            "cwd 只写一次：后续回合传另一目录不得改写归属"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `finalize_turn_meta`：`provider` / `model` 仅 `Some` 时写 —— 后一次调用的 `None` 不得清空已落盘值（否则 D10 第 2 级恢复永久失效），tokens / turns 照常刷新。
    #[tokio::test]
    async fn finalize_turn_meta_keeps_provider_model_when_none() {
        let dir = unique_tmp_dir("finalize_keep");
        let mut wiring =
            Wiring::persistent_new(None, Box::new(ys_event::CollectingSink::new()), dir.clone())
                .await
                .unwrap();

        let mut stats = status::TurnStats::default();
        stats.record(&Usage {
            input_tokens: 3,
            output_tokens: 2,
            ..Default::default()
        });
        finalize_turn_meta(
            &mut wiring,
            Some("第一条"),
            Some("deepseek"),
            Some("m1"),
            None,
            None,
            None,
            None,
            None,
            &stats,
        )
        .await
        .unwrap();
        assert_eq!(wiring.meta().unwrap().provider.as_deref(), Some("deepseek"));
        assert_eq!(wiring.meta().unwrap().model.as_deref(), Some("m1"));

        // 第二次：provider / model 为 `None`（未解析出 provider 时恒为 `None`）—— 不得清空；tokens / turns 仍刷新。
        stats.record(&Usage {
            input_tokens: 4,
            output_tokens: 1,
            ..Default::default()
        });
        finalize_turn_meta(
            &mut wiring,
            Some("第二条"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &stats,
        )
        .await
        .unwrap();

        let meta = wiring.meta().unwrap();
        assert_eq!(
            meta.provider.as_deref(),
            Some("deepseek"),
            "None 不得清空已落盘的 provider"
        );
        assert_eq!(
            meta.model.as_deref(),
            Some("m1"),
            "None 不得清空已落盘的 model"
        );
        assert_eq!(meta.input_tokens, 7, "tokens 照常刷新");
        assert_eq!(meta.turns, 2, "turns 照常刷新");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `finalize_turn_meta` 的 effort 三态：`Some(Some(..))` 写入、`Some(None)` 清除、外层 `None` 不改动既有值。
    #[tokio::test]
    async fn finalize_turn_meta_effort_three_states() {
        let dir = unique_tmp_dir("finalize_effort");
        let mut wiring =
            Wiring::persistent_new(None, Box::new(ys_event::CollectingSink::new()), dir.clone())
                .await
                .unwrap();
        let stats = status::TurnStats::default();

        // 1) Some(Some(High)) ⇒ 写入。
        finalize_turn_meta(
            &mut wiring,
            None,
            None,
            None,
            None,
            Some(Some(EffortLevel::High)),
            None,
            None,
            None,
            &stats,
        )
        .await
        .unwrap();
        assert_eq!(wiring.meta().unwrap().effort, Some(EffortLevel::High));

        // 2) 外层 None ⇒ 不改动（仍是 High）。
        finalize_turn_meta(
            &mut wiring,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &stats,
        )
        .await
        .unwrap();
        assert_eq!(
            wiring.meta().unwrap().effort,
            Some(EffortLevel::High),
            "外层 None 不得改动既有档位"
        );

        // 3) Some(None) ⇒ 清除。
        finalize_turn_meta(
            &mut wiring,
            None,
            None,
            None,
            None,
            Some(None),
            None,
            None,
            None,
            &stats,
        )
        .await
        .unwrap();
        assert_eq!(wiring.meta().unwrap().effort, None, "Some(None) 应清除");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `finalize_turn_meta` 的 agent 三态（照 effort）：`Some(Some(..))` 写、`Some(None)` 清、外层 `None` 不动。
    #[tokio::test]
    async fn finalize_turn_meta_agent_three_states() {
        let dir = unique_tmp_dir("finalize_agent");
        let mut wiring =
            Wiring::persistent_new(None, Box::new(ys_event::CollectingSink::new()), dir.clone())
                .await
                .unwrap();
        let stats = status::TurnStats::default();

        // 1) Some(Some("reviewer")) ⇒ 写。
        finalize_turn_meta(
            &mut wiring,
            None,
            None,
            None,
            None,
            None,
            Some(Some("reviewer")),
            None,
            None,
            &stats,
        )
        .await
        .unwrap();
        assert_eq!(wiring.meta().unwrap().agent.as_deref(), Some("reviewer"));

        // 2) 外层 None ⇒ 不改动（仍是 reviewer）。
        finalize_turn_meta(
            &mut wiring,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &stats,
        )
        .await
        .unwrap();
        assert_eq!(
            wiring.meta().unwrap().agent.as_deref(),
            Some("reviewer"),
            "外层 None 不得改动既有角色"
        );

        // 3) Some(None) ⇒ 清除。
        finalize_turn_meta(
            &mut wiring,
            None,
            None,
            None,
            None,
            None,
            Some(None),
            None,
            None,
            &stats,
        )
        .await
        .unwrap();
        assert_eq!(wiring.meta().unwrap().agent, None, "Some(None) 应清除");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--agent <name>`：三模式共用；`--agent <name>` 与 `--resume <id>` 共存可解析；`=` 形态错误。
    #[test]
    fn parse_agent_flag_across_modes() {
        assert_eq!(
            parse_args(&s(&["--agent", "reviewer"]))
                .unwrap()
                .agent
                .as_deref(),
            Some("reviewer")
        );
        assert_eq!(
            parse_args(&s(&["-p", "--agent", "reviewer", "do it"]))
                .unwrap()
                .agent
                .as_deref(),
            Some("reviewer")
        );
        assert_eq!(
            parse_args(&s(&["--json", "--agent", "reviewer", "do it"]))
                .unwrap()
                .agent
                .as_deref(),
            Some("reviewer")
        );
        let both = parse_args(&s(&["--resume", "abc", "--agent", "reviewer"])).unwrap();
        assert_eq!(both.agent.as_deref(), Some("reviewer"));
        assert_eq!(both.resume, Resume::Id("abc".into()));
        assert!(
            parse_args(&s(&["--agent"])).is_err(),
            "--agent 缺名字必须 Err"
        );
        assert!(
            parse_args(&s(&["--agent=reviewer"])).is_err(),
            "--agent= 形态不支持（同 --resume）"
        );
    }

    /// 启动期档位恢复的三态：`meta = None` 或未记录 ⇒ 未设置；记录了 `Some(High)` ⇒ 恢复（不得用 `unwrap_or` 兜底）。
    #[test]
    fn restore_effort_from_meta_three_states() {
        let mut cfg = {
            let _guard = env_lock();
            config::Config::blank()
        };
        cfg.effort = Some(EffortLevel::Low); // 旧值，必须被覆盖

        restore_effort_from_meta(&mut cfg, None);
        assert_eq!(cfg.effort, None, "无 resume meta ⇒ 未设置");

        let mut meta = ys_session::SessionMeta::new(0);
        meta.effort = None;
        cfg.effort = Some(EffortLevel::Low);
        restore_effort_from_meta(&mut cfg, Some(&meta));
        assert_eq!(cfg.effort, None, "meta 未记录档位 ⇒ 未设置");

        meta.effort = Some(EffortLevel::High);
        restore_effort_from_meta(&mut cfg, Some(&meta));
        assert_eq!(cfg.effort, Some(EffortLevel::High), "应恢复记录的档位");
    }

    /// `raw_and_expanded_task`（`-p` / `--json` 共用）：`expanded` 是带 `<skill …>` 信封的正文，`raw` 必须等于展开前原文且不含信封（它是标题素材，C3）。
    #[test]
    fn raw_and_expanded_task_keeps_raw_free_of_skill_envelope() {
        let dir = unique_tmp_dir("raw_expand");
        let skill_dir = dir.join("git-status");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: git-status\ndescription: 状态\n---\n正文第一行\n",
        )
        .unwrap();
        let (entries, diags) = crate::skills::scan(std::slice::from_ref(&dir));
        assert_eq!(entries.len(), 1, "测试前提：{diags:?}");

        let original = "/git-status 现在改了什么".to_string();
        let (raw, expanded) = raw_and_expanded_task(original.clone(), &entries);
        assert!(
            expanded.contains("<skill name=\"git-status\""),
            "展开用于送给模型：{expanded}"
        );
        assert_eq!(raw, original, "标题素材必须是展开前原文");
        assert!(!raw.contains("<skill"), "标题素材不得含信封：{raw}");
        assert!(
            !sessions::derive_stored_title(&raw).contains("<skill"),
            "落盘标题里也不得出现信封"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `persist_single_turn`（`-p` / `--json` 收尾）：落盘首行为 meta，title 取展开前原文，model 来自接线器、tokens 来自 `RunResult.usage`，`cwd` 写一次不再变。
    #[tokio::test]
    async fn persist_single_turn_writes_meta_with_title_model_tokens() {
        let dir = unique_tmp_dir("persist_single");
        let mut wiring = Wiring::persistent_new(
            Some(Box::new(MockModel::new("harness-model"))),
            Box::new(ys_event::CollectingSink::new()),
            dir.clone(),
        )
        .await
        .unwrap();

        let result = RunResult {
            stop_reason: StopReason::Completed,
            usage: Usage {
                input_tokens: 7,
                output_tokens: 5,
                ..Default::default()
            },
            cache_reading: None,
            compaction_usage: ys_core::Usage::default(),
            rounds: 1,
            final_message: None,
        };

        persist_single_turn(
            &mut wiring,
            "展开前的原文",
            Some("deepseek"),
            None,
            Some(Path::new("/tmp/ys-cwd/B")),
            &result,
        )
        .await
        .unwrap();

        let path = wiring.session_path().unwrap().to_path_buf();
        let content = std::fs::read_to_string(&path).unwrap();
        let meta: ys_session::SessionMeta =
            serde_json::from_str(content.lines().next().unwrap()).unwrap();
        assert_eq!(meta.title.as_deref(), Some("展开前的原文"));
        assert_eq!(meta.provider.as_deref(), Some("deepseek"));
        assert_eq!(meta.model.as_deref(), Some("harness-model"));
        assert_eq!(meta.input_tokens, 7);
        assert_eq!(meta.output_tokens, 5);
        assert_eq!(meta.turns, 1);
        assert_eq!(
            meta.cwd.as_deref(),
            Some(Path::new("/tmp/ys-cwd/B")),
            "`-p` / `--json` 路径也要把启动 cwd 写进 meta（三模式一致）"
        );
        assert_eq!(
            meta.workspace, None,
            "无工作区绑定时 cwd 不得被写成 workspace"
        );

        // 第二次以另一个目录收尾（模拟在别的目录 `--resume` 同一会话）：归属目录不得被改写，与 TUI 路径同源。
        persist_single_turn(
            &mut wiring,
            "第二条原文",
            Some("deepseek"),
            None,
            Some(Path::new("/tmp/ys-cwd/C")),
            &result,
        )
        .await
        .unwrap();
        assert_eq!(
            wiring.meta().unwrap().cwd.as_deref(),
            Some(Path::new("/tmp/ys-cwd/B")),
            "cwd 写一次：再以 C 目录收尾不得把归属改写成 C"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // 运行期 `/resume`：模型解析纯函数 + 启动期顺序（T10 / N4）

    /// 造一份**未配置**（无凭证）的 `Config`，auth 落临时目录。
    fn unconfigured_config(tag: &str) -> (config::Config, PathBuf) {
        let dir = unique_tmp_dir(tag);
        let mut cfg = config::Config::blank();
        cfg.api_base = None;
        cfg.api_key = None;
        cfg.provider = None;
        cfg.model = "cfg-default-model".into();
        cfg.registry.set_auth_override(dir.join("config.toml"));
        (cfg, dir)
    }

    fn auth(api_base: &str, api_key: &str, model: &str) -> AuthEntry {
        AuthEntry {
            api_base: api_base.into(),
            api_key: api_key.into(),
            model: model.into(),
        }
    }

    fn meta_with(provider: Option<&str>, model: Option<&str>) -> ys_session::SessionMeta {
        let mut m = ys_session::SessionMeta::new(0);
        m.provider = provider.map(str::to_string);
        m.model = model.map(str::to_string);
        m
    }

    /// T10 —— 四档优先级链：`cfg` 已带完整凭证 > meta（provider 须 `auth_for` 命中）> `state.toml` > 首个有凭证者；某档无凭证即降级而非失败。
    #[test]
    fn resolve_model_from_meta_follows_priority_chain() {
        let _guard = crate::test_env::env_lock();

        // ---- 档 1：cfg 已带完整凭证 ⇒ 原样取 cfg（即便 meta 指向别的 provider）。----
        let (mut cfg, dir) = unconfigured_config("rmfm_env");
        cfg.api_base = Some("http://env-base/v1".into());
        cfg.api_key = Some("sk-env".into());
        cfg.model = "env-model".into();
        cfg.registry
            .save_auth("minimax", &auth("http://minimax/v1", "sk-mm", "mm-default"))
            .unwrap();
        let choice = resolve_model_from_meta(
            &cfg,
            Some(&meta_with(Some("minimax"), Some("meta-model"))),
            None,
        )
        .expect("env 档应有结果");
        assert_eq!(choice.api_base, "http://env-base/v1");
        assert_eq!(choice.api_key, "sk-env");
        assert_eq!(choice.model, "env-model", "cfg 完整凭证必须压过 meta");
        let _ = std::fs::remove_dir_all(&dir);

        // ---- 档 2：meta 的 provider + model（provider 须 auth_for 命中）。----
        let (mut cfg, dir) = unconfigured_config("rmfm_meta");
        cfg.registry
            .save_auth("minimax", &auth("http://minimax/v1", "sk-mm", "mm-default"))
            .unwrap();
        let choice = resolve_model_from_meta(
            &cfg,
            Some(&meta_with(Some("minimax"), Some("meta-model"))),
            None,
        )
        .expect("meta 档");
        assert_eq!(choice.provider.as_deref(), Some("minimax"));
        assert_eq!(choice.api_base, "http://minimax/v1");
        assert_eq!(choice.api_key, "sk-mm");
        assert_eq!(choice.model, "meta-model");

        // 档 2b：meta.model 为 None ⇒ 回落 entry.model。
        let choice =
            resolve_model_from_meta(&cfg, Some(&meta_with(Some("minimax"), None)), None).unwrap();
        assert_eq!(
            choice.model, "mm-default",
            "meta.model 为空应回落 entry.model"
        );

        // 档 2c：meta 的 provider **无凭证** ⇒ 降级（不失败）到下一档。
        cfg.registry
            .save_auth("deepseek", &auth("http://ds/v1", "sk-ds", "ds-default"))
            .unwrap();
        // 无 state ⇒ 落到档 4（首个有凭证者，注册序 deepseek 在前）。
        let choice = resolve_model_from_meta(
            &cfg,
            Some(&meta_with(Some("ghost"), Some("ghost-model"))),
            None,
        )
        .expect("降级到档 4");
        assert_eq!(
            choice.provider.as_deref(),
            Some("deepseek"),
            "无凭证的 meta provider 应降级，不得启用"
        );
        assert_ne!(choice.model, "ghost-model");
        let _ = std::fs::remove_dir_all(&dir);

        // ---- 档 3：state.toml 的 last-active。----
        let (mut cfg, dir) = unconfigured_config("rmfm_state");
        cfg.registry
            .save_auth("deepseek", &auth("http://ds/v1", "sk-ds", "ds-default"))
            .unwrap();
        cfg.registry
            .save_auth("minimax", &auth("http://mm/v1", "sk-mm", "mm-default"))
            .unwrap();
        let state = crate::state::AppState {
            last_active_provider: Some("minimax".into()),
            last_active_model: Some("state-model".into()),
            ..Default::default()
        };
        let choice = resolve_model_from_meta(&cfg, None, Some(&state)).expect("state 档");
        assert_eq!(choice.provider.as_deref(), Some("minimax"));
        assert_eq!(choice.model, "state-model");

        // 档 3 的 provider 是**未知** provider ⇒ 降级到档 4。
        let unknown = crate::state::AppState {
            last_active_provider: Some("nope".into()),
            last_active_model: Some("nope-model".into()),
            ..Default::default()
        };
        let choice = resolve_model_from_meta(&cfg, None, Some(&unknown)).expect("降级到档 4");
        assert_eq!(
            choice.provider.as_deref(),
            Some("deepseek"),
            "未知 provider 应降级到首个有凭证者"
        );
        assert_ne!(choice.model, "nope-model");

        // 档 4：无 meta / 无 state ⇒ 首个有凭证者（注册序 deepseek 在前）。
        let choice = resolve_model_from_meta(&cfg, None, None).expect("档 4");
        assert_eq!(choice.provider.as_deref(), Some("deepseek"));
        assert_eq!(choice.model, "ds-default");
        let _ = std::fs::remove_dir_all(&dir);

        // ---- 全部耗尽：无任何凭证 ⇒ None（降级到耗尽，不 panic、不 Err）。----
        let (cfg, dir) = unconfigured_config("rmfm_none");
        assert!(
            resolve_model_from_meta(&cfg, None, None).is_none(),
            "无凭证 ⇒ None"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// N4（I10）—— 启动期出站顺序：`--resume` 的回放必须排在启动降级提示之前（反序会让回放触发的 UI 清屏把提示吃掉）。
    #[test]
    fn startup_outbound_sequence_puts_replay_before_hint() {
        let replay = Outbound::<CodingView>::SessionResumed {
            summary: ys_protocol::SessionSummary {
                id: "sess-1".into(),
                path: PathBuf::from("/tmp/sess-1.jsonl"),
                mtime: SystemTime::UNIX_EPOCH,
                title: "标题".into(),
                input_tokens: 0,
                output_tokens: 0,
            },
            thinking_visible: true,
            history: ys_protocol::SharedHistory::new(Arc::new(vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text { text: "hi".into() }],
            }])),
        };

        let seq = startup_outbound_sequence(Some(replay), Some("降级提示".into()));
        assert_eq!(seq.len(), 2);
        assert!(
            matches!(seq[0], Outbound::SessionResumed { .. }),
            "回放必须排在最前（I10）：{seq:?}"
        );
        assert!(
            matches!(&seq[1], Outbound::Output(t) if t == "降级提示"),
            "启动提示排在回放之后：{seq:?}"
        );

        // 无回放时只剩提示；无提示时只剩回放。
        assert!(matches!(
            startup_outbound_sequence(None, Some("h".into())).as_slice(),
            [Outbound::Output(_)]
        ));
        assert!(matches!(
            startup_outbound_sequence(Some(Outbound::Quit), None).as_slice(),
            [Outbound::Quit]
        ));
    }

    /// `resume_replay` 的构造本身（区别于只管顺序的 `startup_outbound_sequence`）：带 `--resume` 时才真的从已恢复会话造出 `SessionResumed`，不带时恒 `None`。
    #[tokio::test]
    async fn resume_replay_builds_session_resumed_only_when_resuming() {
        let dir = unique_tmp_dir("resume_replay");
        let path = dir.join("sess-replay.jsonl");

        // 手写一份含 meta + 两条消息的会话文件（`Wiring::resume` 读回）。
        let mut meta = ys_session::SessionMeta::new(0);
        meta.title = Some("回放目标".into());
        meta.thinking_visible = true;
        let mut content = format!("{}\n", serde_json::to_string(&meta).unwrap());
        for m in [
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "旧问题".into(),
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "旧回答".into(),
                }],
            },
        ] {
            content.push_str(&format!("{}\n", serde_json::to_string(&m).unwrap()));
        }
        std::fs::write(&path, content).unwrap();

        let wiring = Wiring::resume(
            None,
            Box::new(ys_event::CollectingSink::new()),
            dir.clone(),
            path.clone(),
        )
        .await
        .unwrap();

        // 带 `--resume` ⇒ 构造出回放：history 非空、thinking 取自 meta、id/标题正确。
        match resume_replay(&wiring, true) {
            Some(Outbound::SessionResumed {
                summary,
                thinking_visible,
                history,
            }) => {
                assert_eq!(summary.id, "sess-replay");
                assert_eq!(summary.title, "回放目标");
                assert!(thinking_visible, "thinking 取自目标 meta");
                assert_eq!(history.len(), 2, "history 应含会话全部消息：{history:?}");
                assert!(
                    Arc::ptr_eq(history.arc(), &wiring.shared_messages()),
                    "M5：回放的 history 必须是会话的同一份 Arc（未复制历史）"
                );
            }
            other => panic!("带 --resume 必须构造 SessionResumed：{other:?}"),
        }

        // 不带 `--resume` ⇒ 不回放。
        assert!(
            resume_replay(&wiring, false).is_none(),
            "未带 --resume 不得构造回放"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 档 1 `preserve` + 空名不落：启动期不得把空串或角色模型固化成 `user_model`（`Some("")` 会永久压过目录采用器写的 `Config.model`）。
    #[test]
    fn apply_model_choice_preserves_and_ignores_empty() {
        let _guard = crate::test_env::env_lock();

        // 档 1：cfg 凭证完整且三格皆空 ⇒ 不写 `user_model`（后续目录采用器还能把 `config.model` 立起来）。
        let (mut cfg, dir) = unconfigured_config("amc_preserve");
        cfg.api_base = Some("http://env-base/v1".into());
        cfg.api_key = Some("sk-env".into());
        let choice = resolve_model_from_meta(&cfg, None, None).expect("档 1 应有结果");
        assert!(choice.preserve, "档 1 必须标记 preserve");
        apply_model_choice(&mut cfg, choice);
        assert_eq!(cfg.user_model, None, "档 1 不得写模型格");
        // 目录采用器随后写 `config.model` ⇒ 生效模型必须看得到（否则被 Some("") 永远压住）。
        cfg.model = "from-catalog".into();
        assert_eq!(cfg.effective_model(), "from-catalog");
        let _ = std::fs::remove_dir_all(&dir);

        // 档 1 且角色有模型 ⇒ 不得把角色模型固化成用户选择（D13 分格）。
        let (mut cfg, dir) = unconfigured_config("amc_role");
        cfg.api_base = Some("http://env-base/v1".into());
        cfg.api_key = Some("sk-env".into());
        cfg.role_model = Some("role-model".into());
        let choice = resolve_model_from_meta(&cfg, None, None).expect("档 1 应有结果");
        assert_eq!(choice.model, "role-model", "档 1 取生效格（用于构建候选）");
        apply_model_choice(&mut cfg, choice);
        assert_eq!(cfg.user_model, None, "角色模型不得被固化进用户格");
        let _ = std::fs::remove_dir_all(&dir);

        // 非档 1 但模型名为空（auth entry 的 model 为空串）⇒ 同样不落 `Some("")`。
        let (mut cfg, dir) = unconfigured_config("amc_empty");
        cfg.registry
            .save_auth("minimax", &auth("http://minimax/v1", "sk-mm", ""))
            .unwrap();
        let choice = resolve_model_from_meta(&cfg, None, None).expect("档 4 应有结果");
        assert!(!choice.preserve);
        apply_model_choice(&mut cfg, choice);
        assert_eq!(cfg.user_model, None, "空模型名不得落格");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `run_start` 的 `gen_ai.request.model` 记**生效模型**（不是启动期默认 `Config.model` 那一格）。
    #[test]
    fn run_start_records_effective_model() {
        let _guard = crate::test_env::env_lock();
        let mut config = config::Config::blank();
        config.model = "cfg-default".into();
        config.user_model = Some("user-picked".into());
        let fields = run_start_fields(&config, None, &[]);
        assert_eq!(
            fields["gen_ai.request.model"],
            json!("user-picked"),
            "必须记生效模型，而非启动期默认"
        );
    }

    /// 模型名没有内置默认值：缺失时取目录第一条当起始模型，并同时把目录并入缓存（窗口解析的目录级立刻生效）。
    #[test]
    fn adopt_first_catalog_model_takes_first_and_seeds_catalog() {
        let _guard = crate::test_env::env_lock();
        let mut cfg = config::Config::blank();
        cfg.model = String::new();

        let models = vec![
            provider::ApiModel {
                id: "deepseek-flash".into(),
                owned_by: Some("deepseek".into()),
                name: None,
                context_window: Some(1_048_576),
                kind: None,
                api: None,
            },
            provider::ApiModel {
                id: "deepseek-v4-pro".into(),
                owned_by: Some("deepseek".into()),
                name: None,
                context_window: Some(1_048_576),
                kind: None,
                api: None,
            },
        ];
        adopt_first_catalog_model(&mut cfg, "https://api.deepseek.com/", models).unwrap();

        assert_eq!(cfg.model, "deepseek-flash", "起始模型 = 目录第一条");
        assert_eq!(
            cfg.context_window_for("deepseek-flash"),
            1_048_576,
            "窗口取自目录（② 级），不再落到 128K 兜底"
        );
        assert_eq!(
            cfg.registry.models_for_base("https://api.deepseek.com"),
            vec!["deepseek-flash".to_string(), "deepseek-v4-pro".to_string()],
            "目录同时进缓存（`/model` 候选）—— 尾斜杠归一"
        );
    }

    /// 空目录 ⇒ `Err` 且**什么都不改**：宁可失败，也不猜一个可能不存在的模型名。
    #[test]
    fn adopt_first_catalog_model_refuses_empty_catalog() {
        let _guard = crate::test_env::env_lock();
        let mut cfg = config::Config::blank();
        cfg.model = String::new();

        assert!(adopt_first_catalog_model(&mut cfg, "https://x/v1", Vec::new()).is_err());
        assert!(cfg.model.is_empty(), "不得写入任何模型名");
        assert!(cfg.registry.models_for_base("https://x/v1").is_empty());
    }

    /// 启动期目录拉取失败：交互式降级（返回启动期提示、不写模型名），一次性硬失败 —— 交互式若也 `Err`，提示里建议的 `/login` 修复路径就被启动失败堵死了。
    #[test]
    fn startup_catalog_failure_degrades_only_in_interactive_mode() {
        let _guard = crate::test_env::env_lock();
        let mut cfg = config::Config::blank();
        cfg.model.clear();

        let note = apply_startup_catalog(
            &mut cfg,
            "https://api.deepseek.com",
            provider::FetchModelsResult::AuthError("401".into()),
            true,
        )
        .expect("交互式模式不得把目录失败变成启动失败")
        .expect("交互式降级必须给一条启动期提示");
        assert!(note.contains("api.deepseek.com"), "提示要点名端点：{note}");
        assert!(note.contains("鉴权失败"), "提示要带上失败原因：{note}");
        assert!(note.contains("/login"), "提示要给出修复路径：{note}");
        assert!(cfg.model.is_empty(), "拿不到目录就不得写模型名");

        let err = apply_startup_catalog(
            &mut cfg,
            "https://api.deepseek.com",
            provider::FetchModelsResult::AuthError("401".into()),
            false,
        )
        .expect_err("一次性模式缺模型必须早失败");
        assert!(err.contains("--model"), "一次性模式的提示要可操作：{err}");
        assert!(cfg.model.is_empty(), "失败路径同样不得写模型名");
    }

    /// 目录成功 ⇒ 采用第一条并返回 `None`；空目录 ⇒ 与拉不到同规，交 [`catalog_failure`] 分流。
    #[test]
    fn startup_catalog_success_adopts_first_and_empty_catalog_degrades() {
        let _guard = crate::test_env::env_lock();
        let mut cfg = config::Config::blank();
        cfg.model.clear();

        let models = vec![provider::ApiModel {
            id: "first-model".into(),
            owned_by: None,
            name: None,
            context_window: None,
            kind: None,
            api: None,
        }];
        let note = apply_startup_catalog(
            &mut cfg,
            "https://x/v1",
            provider::FetchModelsResult::Success(models),
            false,
        )
        .expect("拿到目录必须成功");
        assert!(note.is_none(), "成功路径不该产生诊断");
        assert_eq!(cfg.model, "first-model");

        cfg.model.clear();
        let note = apply_startup_catalog(
            &mut cfg,
            "https://x/v1",
            provider::FetchModelsResult::Success(Vec::new()),
            true,
        )
        .expect("交互式模式下空目录也不得启动失败")
        .expect("空目录要给出启动期提示");
        assert!(note.contains("空目录"), "提示要说明原因：{note}");
        assert!(cfg.model.is_empty());
    }

    /// 生产 model factory：空模型名 ⇒ `None`（`/login` 拉不到目录后的合法持久化状态必须表现为「未配置模型」，而不是留一个空名实例把 400 推到第一次对话）。
    #[test]
    fn configured_model_requires_non_empty_model_name() {
        let _guard = crate::test_env::env_lock();
        let mut cfg = config::Config::blank();
        cfg.api_base = Some("https://api.example.com".into());
        cfg.api_key = Some("sk-test".into());
        cfg.model.clear();

        assert!(
            build_configured_model(&cfg, None).is_none(),
            "空模型名不得构造实例"
        );

        cfg.model = "some-model".into();
        assert!(
            build_configured_model(&cfg, None).is_some(),
            "端点 / 凭证 / 模型名齐全时应能构造"
        );
    }

    // debug 接线（Task 14）

    /// T1（负向验收）：debug 关时消费路径零 `debug-*.jsonl`，且 `yushan.log` 逐字节不变（只喂文本增量 + 终局事件，故检验的是开关而非日志内容）。
    // 整段持有 `env_lock` 是测试隔离要求；`#[tokio::test]` 是 current-thread 运行时，guard 不会被跨线程发送。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn debug_off_writes_no_file_and_leaves_existing_log_byte_identical() {
        let dir = unique_tmp_dir("debug_off");
        let log = dir.join("yushan.log");
        let original = b"pre-existing log line\n";
        std::fs::write(&log, original).unwrap();

        let _guard = env_lock();
        let _slot =
            crate::logging::LogDirGuard::set(dir.clone(), crate::logging::LogDirSource::Override);
        let _cfg = debug_log::DebugConfigGuard::set(false, debug_log::ArgsMode::Head);

        // 关闭 ⇒ `None`（不解析路径、不建文件、不起线程）。
        let log_dir = crate::logging::resolve_log_dir().expect("测试日志目录应可解析");
        let debug =
            debug_log::open_enabled(false, Some(&dir.join("session.jsonl")), Some(&log_dir));
        assert!(debug.is_none(), "debug 关时不得创建 sink");

        let (tx, mut rx) = mpsc::channel(8);
        tx.send(env(delta("a"))).await.unwrap();
        tx.send(env(finished())).await.unwrap();
        let mut out: Vec<u8> = Vec::new();
        consume_events(&mut rx, &mut out, write_json_envelope, None, 1, None)
            .await
            .unwrap();

        let debug_files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("debug-") && name.ends_with(".jsonl"))
            .collect();
        assert!(
            debug_files.is_empty(),
            "debug 关时不得出现 debug 文件：{debug_files:?}"
        );
        assert_eq!(
            std::fs::read(&log).unwrap(),
            original,
            "yushan.log 必须逐字节不变"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T2：`--json` 下的 `RoundUsage` 是加法事件（每模型轮恰好多一行，删掉后与基线逐字节相同）；`RunFinished.usage` 的 `reasoning_tokens: None` 不出该键。
    // 同 T1：整段持有 `env_lock`，current-thread 运行时不会发送该 guard。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn json_round_usage_is_additive_and_filtered_output_is_byte_identical() {
        let dir = unique_tmp_dir("debug_json_round_usage");
        let _guard = env_lock();
        let _slot =
            crate::logging::LogDirGuard::set(dir.clone(), crate::logging::LogDirSource::Override);
        let _cfg = debug_log::DebugConfigGuard::set(false, debug_log::ArgsMode::Head);

        let usage = ys_core::Usage {
            input_tokens: 10,
            output_tokens: 2,
            ..Default::default()
        };
        let round_usage = |round: u32| AgentEvent::RoundUsage {
            purpose: ys_event::RoundPurpose::Turn,
            round,
            usage: usage.clone(),
        };
        let base = vec![
            AgentEvent::RoundStarted { round: 1 },
            delta("a"),
            AgentEvent::RoundStarted { round: 2 },
            delta("b"),
            finished(),
        ];
        let with_usage = vec![
            AgentEvent::RoundStarted { round: 1 },
            delta("a"),
            round_usage(1),
            AgentEvent::RoundStarted { round: 2 },
            delta("b"),
            round_usage(2),
            finished(),
        ];

        let capture = |events: Vec<AgentEvent>| async move {
            let (tx, mut rx) = mpsc::channel(16);
            for event in events {
                tx.send(env(event)).await.unwrap();
            }
            drop(tx);
            let mut out: Vec<u8> = Vec::new();
            consume_events(&mut rx, &mut out, write_json_envelope, None, 1, None)
                .await
                .unwrap();
            out
        };
        let baseline = capture(base).await;
        let actual = capture(with_usage).await;

        let filtered: Vec<u8> = String::from_utf8(actual.clone())
            .unwrap()
            .lines()
            .filter(|line| {
                let value: Value = serde_json::from_str(line).unwrap();
                value
                    .get("event")
                    .and_then(|event| event.get("RoundUsage"))
                    .is_none()
            })
            .map(|line| format!("{line}\n"))
            .collect::<String>()
            .into_bytes();
        assert_eq!(
            filtered, baseline,
            "过滤 `RoundUsage` 后必须与基线逐字节相同"
        );

        let round_usage_lines = String::from_utf8(actual)
            .unwrap()
            .lines()
            .filter(|line| {
                let value: Value = serde_json::from_str(line).unwrap();
                value
                    .get("event")
                    .and_then(|event| event.get("RoundUsage"))
                    .is_some()
            })
            .count();
        assert_eq!(
            round_usage_lines, 2,
            "每个模型轮恰好一条 `RoundUsage`（加法契约）"
        );

        // `RunFinished` 的 usage 不含 `reasoning_tokens`（`None` 不序列化）。
        let (tx, mut rx) = mpsc::channel(4);
        tx.send(env(finished())).await.unwrap();
        drop(tx);
        let mut out: Vec<u8> = Vec::new();
        consume_events(&mut rx, &mut out, write_json_envelope, None, 1, None)
            .await
            .unwrap();
        let finished_line = String::from_utf8(out)
            .unwrap()
            .lines()
            .find(|line| line.contains("RunFinished"))
            .unwrap()
            .to_string();
        let value: Value = serde_json::from_str(&finished_line).unwrap();
        assert!(
            value["event"]["RunFinished"]["usage"]
                .get("reasoning_tokens")
                .is_none(),
            "`None` 不得序列化该键：{finished_line}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T6：`process` + `::` + `exit` 在 `main.rs` 里恰好出现一次且位于 [`exit_with_run_end`] 内；needle 运行时拼接，否则 `include_str!` 会把本测试自己的字面量算进去。
    #[test]
    fn bare_process_exit_appears_only_inside_exit_with_debug() {
        let needle = ["process", "::", "exit"].concat();
        let source = include_str!("main.rs");
        assert_eq!(
            source.matches(&needle).count(),
            1,
            "裸退出原语只允许出现在 `exit_with_run_end` 内"
        );
        let at = source.find(&needle).expect("必须存在唯一一处");
        let fn_start = source.find("fn exit_with_run_end").expect("函数必须存在");
        let fn_end = source[fn_start..]
            .find("\n}\n")
            .map(|offset| fn_start + offset + 3)
            .expect("函数体必须闭合");
        assert!(
            fn_start < at && at < fn_end,
            "唯一一处裸退出原语必须在 `exit_with_run_end` 函数体内"
        );
    }

    /// 退出路径：后台命令清理与裸退出原语同在一个函数体内且排在其前（needle 运行时拼接，避免 `include_str!` 自算）。
    #[test]
    fn background_cleanup_runs_before_the_process_exit_primitive() {
        let exit_needle = ["process", "::", "exit"].concat();
        let cleanup_needle = ["kill_backgrounds_on_exit", "();"].concat();
        let source = include_str!("main.rs");

        assert_eq!(
            source.matches(&exit_needle).count(),
            1,
            "裸退出原语在全文件只允许出现一次"
        );
        assert_eq!(
            source.matches(&cleanup_needle).count(),
            1,
            "后台清理调用必须**恰好一处**"
        );

        let cleanup_at = source
            .find(&cleanup_needle)
            .expect("必须存在唯一一处清理调用");
        let exit_at = source.find(&exit_needle).expect("必须存在唯一一处退出原语");
        let fn_start = source
            .find("fn exit_with_run_end")
            .expect("退出函数必须存在");
        let fn_end = source[fn_start..]
            .find("\n}\n")
            .map(|offset| fn_start + offset + 3)
            .expect("函数体必须闭合");
        assert!(
            fn_start < cleanup_at && cleanup_at < exit_at && exit_at < fn_end,
            "后台清理调用必须与裸退出原语同在 `exit_with_run_end` 函数体内，且**排在它之前**"
        );
    }

    /// 启动期清扫只删超龄的输出文件；未超龄的必须留着（同机并行的另一实例可能正在用它）。
    #[test]
    fn sweep_bg_root_removes_only_aged_output_files() {
        let root = unique_tmp_dir("bg_sweep");
        let aged = root.join("aged-session");
        let fresh = root.join("fresh-session");
        std::fs::create_dir_all(&aged).unwrap();
        std::fs::create_dir_all(&fresh).unwrap();
        let aged_file = aged.join("bg1.log");
        let fresh_file = fresh.join("bg1.log");
        std::fs::File::create(&aged_file).unwrap();
        std::fs::File::create(&fresh_file).unwrap();
        // 把 aged 的输出文件拨到 8 天前（阈值 7 天之外）。
        std::fs::File::options()
            .write(true)
            .open(&aged_file)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60))
            .unwrap();

        sweep_bg_root(&root, BG_MAX_AGE);

        assert!(!aged_file.exists(), "超龄的输出文件必须被清理");
        assert!(!aged.exists(), "清空后的会话目录必须被清理");
        assert!(fresh_file.exists(), "未超龄的输出文件必须留着");
        assert!(fresh.exists(), "未超龄的会话目录必须留着");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `RoundUsage` 是非终局事件：消费循环不得在它之后提前返回。
    #[test]
    fn round_usage_is_not_terminal() {
        let event = AgentEvent::RoundUsage {
            purpose: ys_event::RoundPurpose::Turn,
            round: 1,
            usage: ys_core::Usage::default(),
        };
        assert!(!is_terminal(&event), "`RoundUsage` 不得被当作终局事件");
    }

    /// T5（部分）：`flush` 之后文件末尾是完整 JSON 行且以 `\n` 结尾（进程被 kill 的场景按设计推迟到 P1）。
    #[test]
    fn flush_leaves_complete_json_lines() {
        let dir = unique_tmp_dir("debug_flush");
        let _guard = env_lock();
        let _slot =
            crate::logging::LogDirGuard::set(dir.clone(), crate::logging::LogDirSource::Override);
        let _cfg = debug_log::DebugConfigGuard::set(true, debug_log::ArgsMode::Head);

        let session = dir.join("2026-10-17-abc.jsonl");
        let log_dir = crate::logging::resolve_log_dir().expect("测试日志目录应可解析");
        let path = debug_log::debug_path_for(Some(&session), &log_dir);
        let mut sink =
            debug_log::open_enabled(true, Some(&session), Some(&log_dir)).expect("sink 应打开");
        let mut fields = Map::new();
        fields.insert("probe".into(), json!(1));
        sink.record(
            "probe",
            DebugIds {
                session_id: "2026-10-17-abc",
                turn: None,
                round: None,
                tool_call_id: None,
            },
            fields,
        );
        sink.flush("RunFinished");

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.ends_with('\n'), "文件必须以换行结尾：{content:?}");
        for line in content.lines() {
            serde_json::from_str::<Value>(line).expect("每行必须是一个完整 JSON 对象");
        }
        assert!(
            content
                .lines()
                .any(|line| line.contains("\"ev\":\"probe\"")),
            "flush 前的记录必须已落盘：{content}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--debug` 的解析：只认 flag 区（模式 flag 之后与 TUI 首部）、顺序无关，任务文本里的 `--debug` 不得被吃掉。
    #[test]
    fn parse_debug_flag_in_all_positions() {
        let print = parse_args(&s(&["-p", "--debug", "hi"])).unwrap();
        assert_eq!(print.mode, Mode::Print("hi".into()));
        assert!(print.debug);

        let json = parse_args(&s(&["--json", "--debug", "do", "x"])).unwrap();
        assert_eq!(json.mode, Mode::Json("do x".into()));
        assert!(json.debug);

        // 与 `--stats` / `--resume` 顺序无关。
        let a = parse_args(&s(&[
            "-p", "--debug", "--stats", "--resume", "x", "do", "it",
        ]))
        .unwrap();
        let b = parse_args(&s(&[
            "-p", "--stats", "--resume", "x", "--debug", "do", "it",
        ]))
        .unwrap();
        assert_eq!(a, b, "flag 顺序不影响结果");
        assert!(a.debug && a.stats);
        assert_eq!(a.mode, Mode::Print("do it".into()));
        assert_eq!(a.resume, Resume::Id("x".into()));

        // TUI 首部：`--debug` 可先于 `--resume`。
        let tui = parse_args(&s(&["--debug", "--resume", "abc"])).unwrap();
        assert!(tui.debug);
        assert_eq!(tui.mode, Mode::Interactive);
        assert_eq!(tui.resume, Resume::Id("abc".into()));

        let bare = parse_args(&s(&["--debug"])).unwrap();
        assert!(bare.debug);
        assert_eq!(bare.mode, Mode::Interactive);

        // 任务文本一旦开始，`--debug` 就是文本。
        let text = parse_args(&s(&["-p", "hi", "--debug"])).unwrap();
        assert!(!text.debug, "任务文本里的 `--debug` 不得被吃掉");
        assert_eq!(text.mode, Mode::Print("hi --debug".into()));
        let text_json = parse_args(&s(&["--json", "do", "--debug", "x"])).unwrap();
        assert!(!text_json.debug);
        assert_eq!(text_json.mode, Mode::Json("do --debug x".into()));
    }

    /// `--no-sandbox` 只在 flag 区有效（与 `--stats` / `--debug` 同规），任务文本里的同名 token 逐字保留。
    #[test]
    fn parse_no_sandbox_flag_positions() {
        let p = parse_args(&s(&["-p", "--no-sandbox", "hi"])).unwrap();
        assert!(p.no_sandbox);
        assert_eq!(p.mode, Mode::Print("hi".into()));

        let j = parse_args(&s(&["--json", "--debug", "--no-sandbox", "do"])).unwrap();
        assert!(j.no_sandbox && j.debug);
        assert_eq!(j.mode, Mode::Json("do".into()));

        // TUI 首部：顺序无关。
        let tui = parse_args(&s(&["--no-sandbox", "--debug"])).unwrap();
        assert!(tui.no_sandbox && tui.debug);
        assert_eq!(tui.mode, Mode::Interactive);

        // 任务文本一旦开始，`--no-sandbox` 就是文本。
        let text = parse_args(&s(&["-p", "hi --no-sandbox"])).unwrap();
        assert!(!text.no_sandbox);
        assert_eq!(text.mode, Mode::Print("hi --no-sandbox".into()));

        // `--` 之后同样归文本。
        let after = parse_args(&s(&["-p", "--", "--no-sandbox"])).unwrap();
        assert!(!after.no_sandbox);

        // worktree：首部 flag 区与 `-p` flag 区都认（与 `--debug` 同规）。
        let wt_head = parse_args(&s(&["--no-sandbox", "worktree", "create", "-p", "do"])).unwrap();
        assert!(wt_head.no_sandbox);
        assert_eq!(wt_head.mode, Mode::Print("do".into()));
        let wt = parse_args(&s(&["worktree", "create", "-p", "--no-sandbox", "do"])).unwrap();
        assert!(wt.no_sandbox);
        assert_eq!(wt.mode, Mode::Print("do".into()));
    }

    /// `debug_enabled`：槽空 ⇒ 默认开启；槽里 `false` ⇒ 关，但 `--debug` 旗标优先。
    #[test]
    fn debug_enabled_config_overrides_cli_flag() {
        let _guard = env_lock();
        debug_log::clear_debug_config();
        assert!(debug_log::debug_enabled(false), "槽空时默认开启");
        assert!(debug_log::debug_enabled(true));

        let _off = debug_log::DebugConfigGuard::set(false, debug_log::ArgsMode::Head);
        assert!(!debug_log::debug_enabled(false), "配置为关时应关");
        assert!(debug_log::debug_enabled(true), "`--debug` 旗标优先于配置");

        let _on = debug_log::DebugConfigGuard::set(true, debug_log::ArgsMode::Head);
        assert!(debug_log::debug_enabled(false), "配置为开时应开");
    }

    /// `-p` / `--json` 侧的追问输入真的看 `outcome`；变异：把 `was_empty(outcome)` 改成 `false` ⇒ 本用例红。
    #[test]
    fn print_side_follow_up_input_uses_empty_output_wording() {
        let store = ys_tools_todo::TodoStore::open(None);
        store
            .apply(vec![ys_tools_todo::TodoItem::new(
                "跑测试",
                ys_tools_todo::TodoStatus::Pending,
            )])
            .unwrap();

        let run = |stop: StopReason| -> Result<RunResult, LoopError> {
            Ok(RunResult {
                stop_reason: stop,
                usage: Usage::default(),
                cache_reading: None,
                compaction_usage: Usage::default(),
                rounds: 1,
                final_message: None,
            })
        };

        let empty = run(StopReason::NoOutput);
        let mut state = crate::turn_advance::AdvanceState::new();
        let mut turn = 1;
        let mut rev = None;
        let input = next_follow_up_input(&mut state, &mut turn, &store, &mut rev, &[], &empty);
        let text = first_text(&input);
        assert!(
            text.starts_with(crate::todo_inject::EMPTY_OUTPUT_PREFIX),
            "空产出后的追问必须带空产出话术：{text}"
        );

        let done = run(StopReason::Completed);
        let mut state = crate::turn_advance::AdvanceState::new();
        let mut turn = 1;
        let mut rev = None;
        let input = next_follow_up_input(&mut state, &mut turn, &store, &mut rev, &[], &done);
        let text = first_text(&input);
        assert!(
            !text.contains(crate::todo_inject::EMPTY_OUTPUT_PREFIX),
            "正常收场的追问不得带空产出话术：{text}"
        );
    }

    /// 取一条 `AgentInput` 里的第一段正文（测试断言用）。
    fn first_text(input: &AgentInput) -> String {
        input
            .message
            .content
            .iter()
            .find_map(|b| match b {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }
}
