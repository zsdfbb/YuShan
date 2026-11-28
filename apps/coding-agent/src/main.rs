//! 入口：模式分发（TUI / `-p` / `--json`）+ 接线器组装（设计 §7 初始化顺序）。
//!
//! # 线程模型（TUI 模式）
//!
//! ```text
//! 主线程（**不在 runtime 上下文里**）        app 线程（tokio multi-thread worker）
//! ─────────────────────────────────         ────────────────────────────────────
//! ys_tui_coding::run(view₀, rx_out,          app_loop::run(agent, wiring, …)
//!                    tx_req, tx_boundary)      loop { req = request_rx.recv() }
//! ```
//!
//! `ys_tui_coding::run` 用 `Sender::blocking_send` 投请求，**必须在非 async
//! 线程调用** —— 故 `main` 是普通 `fn`：先建 runtime（异步初始化 `Wiring`），
//! `rt.spawn(app_loop)`，再在**当前线程**跑阻塞的 UI 循环。UI 退出 → `tx_req`
//! 被 drop → app 线程 `recv()` 得 `None` → 自然收摊。
//!
//! 初始化顺序（含 R7 的阻塞提前返回）。`main` 的实际次序：
//!
//! ```text
//! 0. parse_args（含 --resume 形态）
//! 1. Config::from_env → registry.load_auth → 用户配置（config.json）
//!    → skill 扫描（default_skill_roots + load_skills + catalogue）
//! 2. state.json → sessions_dir → resolve_resume（`--resume <id>` 解析 / 裸 `--resume` 走 picker）
//! 3. 模型解析（env > meta > state.json > 首个有凭证）→ resolve_limits → set_model_factory
//! 4. WebConfig::from_env → 启动期清理（仅 Primary 档）
//!    → 装工具表（toolset 探测一次）→ 由工具表派生 system prompt → 合并启动期提示
//! 5. 建 runtime（三模式共用；UI 循环不在它上面跑，见上文线程模型）
//! 6. 按模式分发：
//!    - `-p` / `--json`：建 ChannelSink + Agent + Wiring → 跑单回合
//!    - TUI：建 ChannelSink + Agent + 【阻塞】Wiring → view₀
//!           → 建三条信道 request / boundary / outbound → spawn app 线程 + 当前线程跑 UI
//! ```
//!
//! `--resume` 解析与模型解析必须在**建 runtime 之前**完成：meta 参与模型选择，
//! 且 picker 的一切输出走 stderr（起屏前才安全，设计 §5.4/D12）。第 4 步的工具表
//! 既进 agent，也派生提示词清单 —— 同一份表，顺序自然一致（设计 §1.2 / §1.5）。
//!
//! 注意 **Agent 先于 Wiring 建**（`run_interactive` 的实际顺序）：二者互不依赖，
//! 而 `view₀` 要同时借用它们，故都放在 view₀ 之前。承重的不变量是「`begin_turn`
//! 只可能在 `rt.spawn` 之后发生」（`view₀` 因此必然看到 turn 恒 0），与这两者
//! 的先后无关。

mod app_loop;
mod assembly;
mod capabilities;
mod channel;
mod config;
mod debug_log;
mod goal;
mod goal_state;
mod help;
mod logging;
mod memory_inject;
mod post_turn;
mod prompt;
mod provider;
mod round_clock;
mod sessions;
mod skills;
mod state;
mod status;
mod subagent;
mod todo_inject;
mod tool_prompts;
mod toolset;
mod turn_advance;
mod view;
mod wiring;
mod worktree;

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

use channel::{ChannelSink, ChannelStatsHandle};
use debug_log::{ArgsMode, DebugIds, DebugRecord, DebugSink};
use round_clock::RoundClock;
use wiring::{BackgroundContext, Wiring};

/// OTel GenAI semconv 版本：与 `SCHEMA_VERSION` 一起钉死并写进 `run_start`。
const SEMCONV_VERSION: &str = "otel-genai/1.36.0";

/// 进程级后台命令上下文 —— 注册表 + 会话槽。
///
/// **为什么是进程级单例**：注册表对象随进程存活（工具表是**建表期产物** ⇒ 注册表
/// 不能随会话重建）；而**进程退出路径也要用它** —— 退出原语**不跑析构** ⇒
/// 清理必须在退出原语之前显式发生，而退出函数是自由函数（拿不到 `Wiring`、
/// 也拿不到装配工厂）。
static BACKGROUNDS: OnceLock<BackgroundContext> = OnceLock::new();

/// 进程级后台命令上下文 —— 启动期尚未建立时为 `None`。
///
/// 启动早期的退出路径（凭证 / 配置出错）没有后台任务 ⇒ `None` 即「无需清理」。
pub(crate) fn backgrounds() -> Option<&'static BackgroundContext> {
    BACKGROUNDS.get()
}

/// 把进程级后台命令上下文挂到接线器上 —— 会话槽随即同步到**当前**会话。
///
/// 三个模式（`-p` / `--json` / TUI）各建一次接线器 ⇒ 各挂一次；挂的是**同一份**
/// 上下文（注册表与槽都是 `Arc` 共享）⇒ 工具与清理点看到的会话 id 必然一致。
fn attach_background_context(wiring: &mut Wiring) {
    if let Some(context) = backgrounds() {
        wiring.attach_backgrounds(context.clone());
    }
}

/// 运行模式。
#[derive(Debug, PartialEq, Eq)]
enum Mode {
    /// 单次 print 模式：回合结束才输出正文（失败回合零输出）。
    ///
    /// **不边生成边打印**：循环遇到可重试的 provider 错误会丢弃整次模型尝试并重发，
    /// 已写出的半句无法撕回 —— 缓冲到终局才能保证「只在成功时输出完整正文」。
    Print(String),
    /// JSON 事件模式：逐行序列化 [`Envelope`]。
    Json(String),
    /// 交互式 TUI：真正的 UI 在 `ys-tui-coding`（独立 crate），本 crate 只接线。
    Interactive,
    /// 打印帮助文档后退出（`--help` / `-h` / `help`）。
    Help,
    /// 打印版本后退出（`--version`）。
    ///
    /// **无别名的单形态**：没有 `-V`。输出恰好一行 `<bin> <version>` 走 stdout，
    /// 不读凭证、不建 debug sink、不建 runtime。
    Version,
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

/// `worktree` 子命令（CLI 四动词）。
///
/// `create` / `attach` 的名参可省（`None` ⇒ 自动命名 / 列表选取）；两者都吃模式 flag
/// （`-p` / `--json` / `--resume` / `--debug`）—— `create` 建完树即**以该树为工作区启动**，
/// 等价于「建树 + attach」，故与 `attach` 共用同一套尾部解析。`list` 无参；`remove` 必须有名字。
#[derive(Debug, Clone, PartialEq, Eq)]
enum WorktreeCmd {
    /// `worktree create [name]`：建树并以新树为工作区启动（`None` ⇒ `worktree::auto_name()`）。
    Create(Option<String>),
    /// `worktree attach [name]`：启动即绑定工作区（`None` ⇒ 列表选取）。
    Attach(Option<String>),
    /// `worktree list`：列出受管工作树。
    List,
    /// `worktree remove <name>`：删树（留分支、脏则拒删）。
    Remove(String),
}

/// 解析后的命令行参数。
#[derive(Debug, PartialEq, Eq)]
struct Args {
    mode: Mode,
    /// `--stats`：显式要求把背压读数摘要写到 stderr（无论有无背压）。
    stats: bool,
    /// `--debug`：兼容旧脚本；结构化执行日志默认开启，`YUSHAN_DEBUG` 可关闭。
    debug: bool,
    /// 启动期会话形态。
    resume: Resume,
    /// `worktree` 子命令；`None` = 未走该子命令。
    worktree: Option<WorktreeCmd>,
}

/// 循环剥离「模式 flag 之后、任务文本之前」的 flag 区。
///
/// 只认**紧邻**位置（`-p --stats --resume 2026-10-07-abc "任务"`）：任务文本一旦开始，后续
/// `--stats` / `--resume` 就是文本的一部分（`-p "任务" --stats` → 文本
/// `"任务 --stats"`），从而保住「任务文本逐字保留」的既有语义。
///
/// `--resume` 取**紧随其后**的 token 为 id（空格形态 `--resume <id>`）—— 但仅当其后**还留有
/// 任务文本**（至少还有一个 token）；否则它是裸 `--resume`（列表选择），紧跟的 token 归任务。
/// 理由：`-p` / `--json` 的任务文本**必需**，`--resume` 绝不能把它吃掉 ⇒ `--resume <id> <任务>`
/// 取 id，`--resume <任务>`（其后无 token）是裸 flag + 任务文本。下一 token 不存在或以 `-`
/// 开头同样 ⇒ 裸 `--resume`。`--resume=<id>`（`=` 形态）**已移除** ⇒ 报错。
///
/// 对 `--stats` / `--debug` 与 `--resume` **顺序无关**（循环剥离）。重复 flag **last-wins
/// 且静默丢弃**：这是有意保留的语义，不做冲突报错。
///
/// `--debug` 只认 flag 区：任务文本一旦开始就不再剥离（`-p "任务 --debug"` 的任务文本
/// 逐字保留 `--debug`）。
///
/// `--` 是**终止符**：它结束 flag 剥离，自身不进入任务文本，其后的一切（含 `--stats` /
/// `--debug` / `--resume`）逐字成为任务文本。故 `-p --stats -- x` 是 stats + `x`，
/// 而 `-p -- --stats` 是裸 `-p` + 任务文本 `--stats`。`--` 之后为空（`-p --`）⇒ 任务为空
/// ⇒ 交给调用方报「需要一个任务参数」。
fn split_leading_flags(rest: &[String]) -> Result<(bool, bool, Resume, &[String]), String> {
    let mut stats = false;
    let mut debug = false;
    let mut resume = Resume::New;
    let mut idx = 0;
    while idx < rest.len() {
        match rest[idx].as_str() {
            "--stats" => {
                stats = true;
                idx += 1;
            }
            "--debug" => {
                debug = true;
                idx += 1;
            }
            "--resume" => {
                // 空格形态 `--resume <id>`；id **可选**（缺省 ⇒ 裸 `--resume` = 列表选择）。
                // `-p` / `--json` 的任务文本是**必需的** ⇒ 只有当 `--resume` 之后**还留着
                // 任务文本**（至少还有一个 token）时，紧跟的那个 token 才当 id，绝不把任务
                // 吃掉。于是 `--resume <id> <任务>` 取 id，`--resume <任务>`（其后无 token）
                // 是裸 flag + 任务文本。
                match rest.get(idx + 1).filter(|t| !t.starts_with('-')) {
                    Some(id) if idx + 2 < rest.len() => {
                        resume = Resume::Id(id.clone());
                        idx += 2;
                    }
                    _ => {
                        resume = Resume::Pick;
                        idx += 1;
                    }
                }
            }
            s if s.starts_with("--resume=") => {
                return Err("--resume 改为空格形态：`--resume <id>`（不再支持 `=`）。\
                     例如：-p --resume 2026-10-07-abc \"任务\""
                    .into());
            }
            // 终止符：跳过自身后停止剥离，剩余 token（可能为空）全部归任务文本。
            "--" => {
                idx += 1;
                break;
            }
            _ => break,
        }
    }
    Ok((stats, debug, resume, &rest[idx..]))
}

/// 解析 argv（不含 argv[0]）。
///
/// **只在首个参数位置判定模式 flag**：任务文本本身可能以 `-` 开头，
/// 例如 `-p --help me` 的任务文本就是 `--help me`。
/// 例外是模式 flag 之后的 flag 区——见 [`split_leading_flags`]。
///
/// TUI 形态：首个位置可为裸 `--resume`（列表选择）或 `--resume <id>`（指定会话，**空格形态**），
/// 其后参数照旧忽略。`--resume=<id>`（`=` 形态）已移除 ⇒ 报错。
fn parse_args(argv: &[String]) -> Result<Args, String> {
    // TUI 首部的 flag 区：`--debug`（可重复）与 `--resume [<id>]`，**顺序无关**。
    // 与 `split_leading_flags` 同一套循环语义：一旦遇到非 flag（模式 flag / 子命令 /
    // 裸词）就停止剥离。`--resume=<id>` 的旧形态在这里也给出同样的可操作错误。
    let mut debug = false;
    let mut resume = Resume::New;
    let mut idx = 0;
    while idx < argv.len() {
        match argv[idx].as_str() {
            "--debug" => {
                debug = true;
                idx += 1;
            }
            "--resume" => match argv.get(idx + 1).filter(|t| !t.starts_with('-')) {
                Some(id) => {
                    resume = Resume::Id(id.clone());
                    idx += 2;
                }
                None => {
                    resume = Resume::Pick;
                    idx += 1;
                }
            },
            f if f.starts_with("--resume=") => {
                return Err("--resume 改为空格形态：`--resume <id>`（不再支持 `=`）".into());
            }
            _ => break,
        }
    }

    // 模式 flag 之后的 flag 区（`-p` / `--json` / `worktree attach`）在下方解析；
    // 其中的 `--resume` 若出现，按 last-wins 覆盖首部（重复 flag 静默丢弃）。
    let merge = |args: &mut Args, flag_stats: bool, flag_debug: bool, flag_resume: Resume| {
        args.stats |= flag_stats;
        args.debug |= debug || flag_debug;
        if flag_resume != Resume::New {
            args.resume = flag_resume;
        } else if args.resume == Resume::New {
            args.resume = resume.clone();
        }
    };

    let Some(first) = argv.get(idx).map(String::as_str) else {
        return Ok(Args {
            mode: Mode::Interactive,
            stats: false,
            debug,
            resume,
            worktree: None,
        });
    };

    match first {
        "help" | "--help" | "-h" => Ok(Args {
            mode: Mode::Help,
            stats: false,
            debug,
            resume,
            worktree: None,
        }),
        "--version" => Ok(Args {
            mode: Mode::Version,
            stats: false,
            debug,
            resume,
            worktree: None,
        }),
        "-p" => {
            let (stats, flag_debug, flag_resume, rest) = split_leading_flags(&argv[idx + 1..])?;
            let task = rest.join(" ");
            if task.is_empty() {
                Err("-p 需要一个任务参数，例如：ys-coding-agent -p \"修复这个 bug\"".into())
            } else {
                let mut args = Args {
                    mode: Mode::Print(task),
                    stats: false,
                    debug: false,
                    resume: Resume::New,
                    worktree: None,
                };
                merge(&mut args, stats, flag_debug, flag_resume);
                Ok(args)
            }
        }
        "--json" => {
            let (stats, flag_debug, flag_resume, rest) = split_leading_flags(&argv[idx + 1..])?;
            let task = rest.join(" ");
            if task.is_empty() {
                Err("--json 需要一个任务参数，例如：ys-coding-agent --json \"修复这个 bug\"".into())
            } else {
                let mut args = Args {
                    mode: Mode::Json(task),
                    stats: false,
                    debug: false,
                    resume: Resume::New,
                    worktree: None,
                };
                merge(&mut args, stats, flag_debug, flag_resume);
                Ok(args)
            }
        }
        "worktree" => {
            let mut args = parse_worktree(&argv[idx + 1..])?;
            args.debug |= debug;
            Ok(args)
        }
        // 未知 flag：仅当它出现在**首个**位置时才算 flag（其余位置属任务文本）。
        // 单独的 `-` 视为普通参数（约定：读 stdin 的占位，本轮不支持）。
        f if f.starts_with('-') && f != "-" => Err(format!(
            "未知参数：{f}（可用：-p [--stats] [--debug] [--resume <id>] <任务> | --json ... | \
             [--debug] [--resume [<id>]]）"
        )),
        // 无 flag：交互式。**非 flag 首 token 的静默 Interactive 行为保持不变**
        // （`worktree` 已由上面的臂截获，故此兜底只处理任务无关的裸词）。
        _ => Ok(Args {
            mode: Mode::Interactive,
            stats: false,
            debug,
            resume,
            worktree: None,
        }),
    }
}

/// 默认的交互式 [`Args`]（无 worktree 子命令）。
fn new_interactive() -> Args {
    Args {
        mode: Mode::Interactive,
        stats: false,
        debug: false,
        resume: Resume::New,
        worktree: None,
    }
}

/// 解析 `worktree` 子命令（`argv` 为 `worktree` 之后的 token）。
///
/// 未知动词 ⇒ `Err`。`create` / `attach` 的名参可选（`create` 多参 / `remove` 缺名 ⇒ `Err`）。
fn parse_worktree(argv: &[String]) -> Result<Args, String> {
    let Some(verb) = argv.first().map(String::as_str) else {
        return Err(
            "worktree 需要一个动词：create [name] | attach [name] | list | remove <name>".into(),
        );
    };
    match verb {
        "list" => {
            if argv.len() > 1 {
                return Err("worktree list 不接受参数".into());
            }
            Ok(Args {
                worktree: Some(WorktreeCmd::List),
                ..new_interactive()
            })
        }
        "remove" => {
            let Some(name) = argv.get(1).filter(|_| argv.len() == 2) else {
                return Err("worktree remove 需要一个名字：worktree remove <name>".into());
            };
            Ok(Args {
                worktree: Some(WorktreeCmd::Remove(name.clone())),
                ..new_interactive()
            })
        }
        // `create` 与 `attach` 同形：名参可选 + 模式 flag 区（`create` 建完即在该树启动）。
        "create" | "attach" => parse_worktree_binding(verb, &argv[1..]),
        other => Err(format!(
            "未知的 worktree 动词：{other}（可用：create / attach / list / remove）"
        )),
    }
}

/// `create` / `attach` 共用的形态：`[name] [模式 flag...]`。
///
/// 名参可选 —— **首 token 以 `-` 开头即视为无名**（此后整段进模式 flag 区），故
/// `worktree create -p "任务"` 是「自动命名 + single-shot」，不会建出一棵名为 `-p` 的树。
/// `attach` 可带 `-p` / `--json` / `--resume [<id>]`（设计 §5.1）；`create` 同权。
fn parse_worktree_binding(verb: &str, rest: &[String]) -> Result<Args, String> {
    let (name, tail) = match rest.first().map(String::as_str) {
        None => (None, &rest[0..]),
        Some(s) if s.starts_with('-') && s != "-" => (None, rest),
        Some(_) => (Some(rest[0].clone()), &rest[1..]),
    };
    let (mode, stats, debug, resume) = parse_mode_tail(tail, verb)?;
    let worktree = if verb == "create" {
        WorktreeCmd::Create(name)
    } else {
        WorktreeCmd::Attach(name)
    };
    Ok(Args {
        mode,
        stats,
        debug,
        resume,
        worktree: Some(worktree),
    })
}

/// 解析 `worktree <动词>` 名参之后的模式 flag 区（照顶层 `parse_args` 的形态）。
///
/// `verb` 只用于报错文案（`create` / `attach` 同一套语法）。
fn parse_mode_tail(tail: &[String], verb: &str) -> Result<(Mode, bool, bool, Resume), String> {
    let Some(first) = tail.first().map(String::as_str) else {
        return Ok((Mode::Interactive, false, false, Resume::New));
    };
    match first {
        "-p" => {
            let (stats, debug, resume, rest) = split_leading_flags(&tail[1..])?;
            let task = rest.join(" ");
            if task.is_empty() {
                Err("-p 需要一个任务参数".into())
            } else {
                Ok((Mode::Print(task), stats, debug, resume))
            }
        }
        "--json" => {
            let (stats, debug, resume, rest) = split_leading_flags(&tail[1..])?;
            let task = rest.join(" ");
            if task.is_empty() {
                Err("--json 需要一个任务参数".into())
            } else {
                Ok((Mode::Json(task), stats, debug, resume))
            }
        }
        // 交互式 flag 区与 `-p` / `--json` 共用同一套循环：`--debug` 可出现在
        // `--resume` 之前或之后（顺序无关），`--resume=<id>` 同样给出可操作错误。
        f if f == "--resume" || f.starts_with("--resume=") => {
            let (stats, debug, resume, rest) = split_leading_flags(tail)?;
            if !rest.is_empty() {
                return Err(format!(
                    "worktree {verb} 的交互式 flag 之后不能再跟任务文本：{}",
                    rest.join(" ")
                ));
            }
            Ok((Mode::Interactive, stats, debug, resume))
        }
        other => Err(format!(
            "worktree {verb} 只接受 -p / --json / --resume [<id>] / --debug 与可选名字；\
             未知参数：{other}"
        )),
    }
}

/// 交互模式信道容量：设计 §8 back-of-envelope 给交互式建议 1024
/// （约 112 KiB 内存；后台长任务可另配 4096）。
/// 可用环境变量 `YUSHAN_CHANNEL_CAPACITY` 覆盖。
const DEFAULT_CHANNEL_CAPACITY: usize = 1024;

/// 信道容量下限。低于此值时每个事件几乎必然撞满 → 每事件都走异步慢路径
/// （正确但性能差），且易诱发配置误用。设计容量本就不该这么小，
/// 故 clamp 到 16 并在 stderr 警告一次（env 覆盖路径）。
const MIN_CHANNEL_CAPACITY: usize = 16;

/// Outbound（app → UI）信道容量。UI 每个 poll 周期排空一次，积压量很小。
const OUTBOUND_CAPACITY: usize = 1024;
/// Request（UI → app）信道容量。UI 用 `blocking_send`，容量给足避免误阻塞。
const REQUEST_CAPACITY: usize = 64;
/// Boundary（UI → `BasicLoop`）信道容量。回合结束后的残留由 app 侧清空。
const BOUNDARY_CAPACITY: usize = 64;
/// UI 退出后，给 app 线程收摊的宽限时长（超时即连 runtime 一起丢弃）。
// 必须大于 `debug_log::FLUSH_TIMEOUT`（2 s）：app 线程退出前要排空 debug
// 队列并写 `run_end`，宽限更短会让慢盘上的 `run_end` 被 runtime 直接掐掉。
const APP_THREAD_GRACE: Duration = Duration::from_secs(3);

/// 把请求容量 clamp 到 [`MIN_CHANNEL_CAPACITY`]。
///
/// 注意：死锁已由「自由函数总走慢路径」结构性修复，clamp **不是**正确性补丁，
/// 只是避免把容量配成 1 这类性能误用的护栏。死锁回归测试直接用
/// `ChannelSink::new(1/2, …)` 覆盖真正的极小容量。
#[inline]
fn clamp_capacity(requested: usize) -> usize {
    requested.max(MIN_CHANNEL_CAPACITY)
}

fn channel_capacity() -> usize {
    let requested = std::env::var("YUSHAN_CHANNEL_CAPACITY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_CHANNEL_CAPACITY);
    let clamped = clamp_capacity(requested);
    if clamped != requested {
        eprintln!(
            "warning: YUSHAN_CHANNEL_CAPACITY={requested} 低于下限 {MIN_CHANNEL_CAPACITY}，已 clamp 到 {clamped}"
        );
    }
    clamped
}

/// runtime worker 线程数上限。
///
/// **负载形态**：模型流、子进程、文件 IO 全走 async（`reqwest` 流 / `tokio::process` /
/// `tokio::fs`），worker 几乎全程在**等 IO** 而非算。故 worker 数不随核数放大 ——
/// tokio 默认 `available_parallelism`，在 32 核机器上是 32 个线程，每个线程一份栈 +
/// 一份 glibc arena，实测多花约 1 MB RSS，而并发能力一点没多出来。
///
/// **8 的依据**：同批并发工具上限 [`ys_component::DEFAULT_MAX_PARALLEL_TOOLS`] 为 4，
/// 取它的一倍覆盖「并行批 + 在跑的子 agent」同时活跃的情形。**下限不得低于 4** ——
/// 工具主路径虽是 async，但 `bash` 落盘 / `debug_log` 等仍有零星同步 IO，worker 少于
/// 并行批上限会让它们互相排队。
const MAX_WORKER_THREADS: usize = 8;

/// `YUSHAN_WORKER_THREADS` 的变量名 —— 单一定义处（用例与 [`worker_threads`] 共用）。
const WORKER_THREADS_ENV: &str = "YUSHAN_WORKER_THREADS";

/// runtime 实际 worker 数：`min(可用核数, MAX_WORKER_THREADS)`，可经
/// `YUSHAN_WORKER_THREADS` 覆盖（取值被 clamp 到 `[1, MAX_WORKER_THREADS]`）。
///
/// 覆盖**不能放大**：上限是内存账，不是正确性护栏；真要更多并发就调高
/// `MAX_WORKER_THREADS` 常量（那要连同内存预算一起复核）。
fn worker_threads() -> usize {
    let available = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let requested = std::env::var(WORKER_THREADS_ENV)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| available.min(MAX_WORKER_THREADS));
    let clamped = requested.clamp(1, MAX_WORKER_THREADS);
    if clamped != requested {
        eprintln!(
            "warning: {WORKER_THREADS_ENV}={requested} 超出 [1, {MAX_WORKER_THREADS}]，已 clamp 到 {clamped}"
        );
    }
    clamped
}

/// 把信封序列化为一行 JSON 写入（供 `--json` 模式）。输出后换行。
///
/// 直接 `to_writer`（不经过中间 `String`），最后补一个 `\n` —— 一行一个信封。
fn write_json_envelope<W: Write>(w: &mut W, env: &Envelope) -> io::Result<()> {
    serde_json::to_writer(&mut *w, env).map_err(io::Error::other)?;
    w.write_all(b"\n")
}

/// 从事件中提取可打印的文本增量（供 `-p` 模式）。
///
/// 返回 `Some(text)` 当且仅当该事件是 [`AgentEvent::ModelTextDelta`]。
fn print_delta_text(env: &Envelope) -> Option<&str> {
    match &env.event {
        AgentEvent::ModelTextDelta { text } => Some(text),
        _ => None,
    }
}

/// `-p` 的正文累计器：整回合先攒着，到终局才决定写不写。
///
/// 之所以不能逐 delta 直写 stdout：循环遇到可重试的 provider 错误会丢弃**整次**模型尝试
/// 并用同一请求重发（并发一条 [`AgentEvent::ModelStreamDiscarded`]）—— 已写出的那半句无法
/// 撤回，重放会让屏幕上出现两份。故：[`discard`](Self::discard) 清空、
/// [`RunFinished`](AgentEvent::RunFinished) 一次性写出、其余什么都不写（回合失败 ⇒ 零输出）。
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

// ─────────────────────────────── debug 日志接线 ───────────────────────────────
//
// 关闭时调用方持有 `None`：不解析路径、不建文件、不起线程（`open_enabled` 早退）。
// 打开时本模块只负责**把事件翻成记录**；写盘、序列化与排队都在 `debug_log` 的
// 独立 writer 线程里（消费侧绝不碰文件 IO）。

/// 消费侧持有的 debug 上下文：sink + 当前会话 id（记录的 `session_id` 字段）。
///
/// 会话在运行期可变（TUI 的 `/new` / `/resume`），故 id 由调用方随时刷新后传入。
pub(crate) struct DebugTap<'a> {
    pub sink: &'a mut DebugSink,
    pub session_id: &'a str,
}

/// 从 `Option<&mut DebugSink>` 重新借出 sink。
///
/// `Option::as_deref_mut` 在这里是恒等操作（clippy `needless_option_as_deref`），
/// 而 `if let Some(sink) = debug` 会移动整个 `Option`、后续无法再用 —— 故显式再借。
fn reborrow_sink<'a, 'b>(debug: &'a mut Option<&'b mut DebugSink>) -> Option<&'a mut DebugSink>
where
    'b: 'a,
{
    debug.as_mut().map(|sink| &mut **sink)
}

/// 会话 id：与 session 文件 stem 同源；无文件（一次性会话）时退回进程级稳定值。
pub(crate) fn session_id_for(path: Option<&Path>) -> String {
    path.and_then(Path::file_stem)
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("ephemeral-{}", std::process::id()))
}

/// 一次性的**回合边界记忆注入**（`-p` / `--json`）。
///
/// 与 TUI 的 `app_loop` 注入块同一份判据（[`crate::memory_inject::should_inject`]）：
/// 两条入口必须逐字同源，否则「同一个任务在两条入口上看到不同上下文」。
/// 角色恒为 `Role::Harness`：用户没说过这些话。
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

/// 回合输入的字节数（仅正文块；用于 `turn_start.input_bytes`）。
///
/// 它是「本回合输入有多大规模」的**观测值**，不是 token 估算：
/// - `Image` 块计**路径长度**：路径就是该块在消息里的全部文本内容。**不计图片字节** ——
///   那要在统计路径上读盘、且数字会随图大小暴涨。
/// - 图片的真实上下文开销由 `ys_loop::token` 用固定估算承担（`IMAGE_TOKEN_ESTIMATE`），
///   两处不重复承担同一职责。
/// - 非正文块（`ToolUse` / `ToolResult`）计 0：它们的体积不进本指标。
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

/// 把 [`round_clock::RoundObservation`] 一分为二：文本行进 `yushan.log`，记录进 sink。
///
/// 两条路径（`observe` / `observe_debug`）的文本行逐字节相同 —— 分流只影响 debug
/// 文件，不影响既有日志。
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

/// 落一行诊断日志到**装配期冻结**的路径。
///
/// 路径不可得时静默跳过 —— 与 [`logging::log_to`] 的 best-effort 语义一致；
/// **不**回退到环境变量：那样会退回「谁现改环境、日志就落进谁家」的错位。
pub(crate) fn log_line(log_path: Option<&Path>, line: &str) {
    if let Some(path) = log_path {
        logging::log_to(path, line);
    }
}

/// 把压缩 / 截断 / 流式作废这类低频、高影响的边界事件翻成 debug 记录。
///
/// 抽成纯构造函数以便单测；它们不属于逐轮时钟的状态机，避免把 `RoundClock`
/// 变成所有事件的转储点。**增量事件（`ModelTextDelta` / `ModelThinkingDelta`）不在此列**：
/// 只记段、不记增量（长回答不会撑爆文件）。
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

/// 作废原因的可记录形式：压掉内嵌控制字符（保一行一条 JSON 可读），再按**字符**截到
/// [`DISCARD_REASON_MAX_CHARS`]，超长补 `…`。
///
/// `reason` 是 provider / 适配器给的诊断串，可能很长（含响应体片段）—— 记录里只需足够归因，
/// 不能让一个巨型响应体把一行刷成几十 KiB。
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
    // 只列 `YUSHAN_*` 的**名字**：这些是配置面，名字本身不泄露凭证。
    let mut env_names: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.to_str().map(str::to_string))
        .filter(|name| name.starts_with("YUSHAN_"))
        .collect();
    env_names.sort();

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
    fields.insert("gen_ai.request.model".into(), json!(config.model));
    // 记录的是 **wire 值**（模型代际门控与方言折叠之后），不是原始配置值：
    // 请求体里没这个字段时为 `null`，GLM 的 `xhigh` 在这里显示为 `max`。
    // 口径为**启动期配置默认**（`config.reasoning_effort()`），不含会话内 `/effort` 覆盖。
    let wire_reasoning_effort = reasoning_effort_for(
        &config.current_compat(),
        &config.model,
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

/// `run_reading`：回合级读数行落进 debug 日志。
///
/// `line` 是**人读出口**、也是既有格式契约；结构化数字字段由
/// [`record_run_reading_fields`] 写入。本入口只拿到文本（TUI 路径），故从 `line`
/// 反解数字字段 —— 它和 [`RoundClock::summary_fields`] 出自同一行，不会出现两套口径。
pub(crate) fn record_run_reading(sink: &mut DebugSink, session_id: &str, turn: u32, line: &str) {
    let fields = parse_reading_fields(line);
    record_run_reading_fields(sink, session_id, turn, line, &fields);
}

/// 写 `run_reading` 的结构化字段。
///
/// `line` 保留为**人读出口**与既有格式契约；`turn` / `rounds` / `tools` /
/// `tpr_x100` / `ttft_ms` / `gen_ms` / `tools_ms` / `input_med` 另以顶层数字字段落盘，
/// 供 bench 等离线分析直接读取，免得再从文本里 grep。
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

/// 从读数行反解数字字段；键顺序与 [`RoundClock::summary_fields`] 一致。
///
/// 只认 `key=数字` 的精确形态，避免 `tools` 误中 `tools_ms` 一类前缀。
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

/// [`consume_events`] 的产物：事件流累计轮数 + 回合级读数行。
///
/// 读数行由**消费者侧**的 [`RoundClock`] 汇总（口径与 TUI 入口一致）。它**只是内部
/// 记录**：`-p` / `--json` 的 stdout 承载结果、stderr 只在有异常时说话，故读数行既不
/// 进 stdout 也不进 stderr，只经 `record_run_reading_fields` 落 debug JSONL（供 bench
/// 与事后分析）。`dead_code`：`-p` / `--json` 的唯一出口是 debug，关掉 debug 时无人读。
#[derive(Debug)]
struct ConsumeOutcome {
    rounds: u32,
    /// 消费循环是**看到终局事件**才退出的（`false` = 信道提前关闭）。
    ///
    /// 正常路径恒为 `true`：`agent` 持有 sender 且不 drop 它。`false` 意味着事件流
    /// 被截断 —— 此时输出不完整，调用方**必须**当异常处理，不能按内容已完整收场。
    terminal: bool,
    #[cfg_attr(not(test), allow(dead_code))]
    reading: String,
    /// 与 `reading` 同源的数字字段（见 [`RoundClock::summary_fields`]）。
    #[cfg_attr(not(test), allow(dead_code))]
    reading_fields: Vec<(&'static str, u128)>,
}

/// 消费事件流，直到收到终局事件（`RunFinished` / `RunFailed`）。
///
/// **终止条件是终局事件，不是信道关闭** —— sender 在 Agent 里，
/// Agent 不 drop 信道就不会关闭；若等关闭会死锁。
///
/// 每个事件 `on_event` 处理完后 `flush()`：`-p` 只在终局那一次写出正文，flush 仍须保证
/// 那一刻写出的字节落到终端（stdout 非行缓冲时尤其必要）。
///
/// `turn` 是**回合号**（`-p` / `--json` 恒为 1，取自 `begin_turn(1)` 的同一取值），
/// 只用于读数行的 `turn=` 字段（该行只进 debug，见 [`ConsumeOutcome`]）。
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
    // 逐轮读数（`crate::round_clock`）：`-p` / `--json` 与 TUI 落同一套行，跨入口可比。
    // 时钟建在**消费者**里，是因为两条入口的消费点不同（TUI 是 `app_loop` 的事件泵）。
    //
    // 摘要档位只影响 debug 记录；关闭时 `Head` 是 `Default` 的同一取值。
    let args_mode = debug
        .as_ref()
        .map(|tap| tap.sink.args_mode())
        .unwrap_or(ArgsMode::Head);
    let mut clock = RoundClock::new(args_mode);
    // 本回合已开始的轮数：成功路径最终以 `RunResult.rounds` 为准，但**失败路径**
    // 没有 `RunResult` —— 事件流是两条路径共有的唯一来源。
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
    // 信道关闭前没见到终局事件 ⇒ 事件流被截断。仍正常返回（由调用方决定如何
    // 降级），但 `terminal = false` 必须带出去 —— 默认当“已收全”会让调用方
    // 把半截结果当完整结果交付。
    w.flush()?;
    Ok(ConsumeOutcome {
        rounds: observed_rounds,
        terminal: false,
        reading: clock.summary_line(turn),
        reading_fields: clock.summary_fields(turn),
    })
}

/// 组装 agent（无状态执行器）。
///
/// ADR-0010：会话、事件出口与模型不再进入 agent —— 它们归 [`Wiring`]，
/// 运行时经端口传入。
///
/// **工具表由调用方装配后传入**（[`toolset::build_tools`] 唯一装配：探测一次 +
/// 固定顺序）：同一份表既进 `ToolRegistry`，也派生系统提示词的工具清单 ——
/// 二者因此不可能漂移（设计 §1.5）。
///
/// **`limits` 必须由调用方传入**（U6b 接线）：此前本函数从不调 `.limits()`，
/// `AgentBuilder` 落回 `RunLimits::default()` ⇒ `context_window` 恒为兜底默认值 ——
/// 这正是「1M 模型在 11 万 token 就被压缩」的根因。传给 `build_agent` 的
/// `context_window` 只是**启动时初值**：TUI 模式下 `app_loop` 每回合按当前 model
/// 重算（`/login` / `/model` 能在运行中换到 16 倍窗口的模型）。
pub(crate) fn build_agent(
    system_prompt: String,
    workspace: PathBuf,
    tools: Vec<Box<dyn Tool>>,
    limits: ys_component::RunLimits,
) -> Result<Agent, BuildError> {
    AgentBuilder::new()
        .tools(tools)
        .system_prompt(system_prompt)
        .working_dir(workspace.clone(), workspace)
        .approval(ys_tool::AutoApprove)
        .limits(limits)
        .build()
}

/// 从 [`Config`] 解析出这次运行的执行限制。
///
/// # 为什么抽成独立函数
///
/// **只为可测**：这段装配若留在 `main()` 里，测试够不着 —— `main()` 会真读环境变量、
/// 真起 runtime、真进 TUI。而它恰恰是本刀（U6b）修复的**接线**那一步：
/// [`build_agent`] 已能正确应用传入的 `limits`（有单测钉住），但「取 `config` 的值
/// 再传进去」若被误写成 `RunLimits::default()`，**全部测试依旧全绿**，
/// 而回归的正是「1M 模型在 11 万 token 就被压缩」这个 bug。抽出来后可被单测直接调用。
///
/// # 依赖顺序
///
/// 调用方必须在 **provider/model 恢复之后**调用：`context_window()` 按 `config.model`
/// 查表（`config.json` 覆盖 > 目录 > 内置表 > 兜底默认值），恢复逻辑会改写 `config.model`。
///
/// `RunLimits` 是 `#[non_exhaustive]`：跨 crate **不能**用结构体字面量，
/// 只能 `default()` + 字段赋值。
fn resolve_limits(config: &config::Config) -> ys_component::RunLimits {
    let mut limits = ys_component::RunLimits::default();
    // 压缩与回合预算一律用**有效窗口**（`min(声明, context_cap_tokens)`），
    // 声明窗口只用于展示。
    limits.context_window = config.effective_context_window();
    limits.compaction = config.compact_policy();
    limits.max_rounds = config.max_rounds();
    // 回合级工具结果预算：取**有效窗口**的 1/4（200k → 50k）。不新增 config 字段 ——
    // 初值即可，真实会话再校准；`0` 会关闭闸门，故必须显式设非零。
    //
    // **只在 `resolve_limits` 算一次**：运行中 `/model` 换模型时
    // `set_context_window` 只刷新窗口，**不重算**本值（既有行为，本期不改）。
    limits.max_turn_tool_result_tokens = config.effective_context_window() / 4;
    // A4 / A6 的应用默认值：库面默认 0（关闭）⇒ 老调用方逐字节不变；
    // app 侧走配置的 12 / 60。
    limits.batch_nudge_at_tool_calls = config.batch_nudge_at_tool_calls();
    limits.soft_round_advice_at = config.soft_round_advice_at();
    // 流中断重试：provider 可以在 200 + 正常 ttfb 之后把流中途截断，而适配器
    // 因「已吐 delta」拒绝重试（重放会把已渲染文本再渲染一遍）。那个理由只对
    // **适配器单体**成立 —— 循环层能发 `ModelStreamDiscarded` 让消费端丢弃本轮
    // 增量、再重发同一请求，失败分支不 append ⇒ 会话幂等。
    //
    // 库面默认 `0`（关闭）；app 侧走配置值，`config.json` 可覆盖。
    limits.stream_interrupt_retries = config.stream_interrupt_retries();
    // 主轮关思考：**默认 `None`**（不干预）⇒ 未设 env 时行为逐字节不变。
    //
    // 用 env 而非配置项：先拿 A/B 读数，再决定要不要把它升格为默认值或用户配置。
    // `on` 不是一个新的能力 —— provider 默认即开，表达它只会给不认识该字段的端点添风险。
    limits.main_disable_thinking = match std::env::var(config::MAIN_THINKING_ENV).as_deref() {
        Ok("off") => Some(true),
        _ => None,
    };
    limits
}

/// 本次请求实际要发的 `reasoning_effort`：能力位 + **模型级**方言共同决定。
///
/// 能力位只回答「这个 provider 认不认该字段」；GLM 一类端点还要求档位落在
/// 该模型代际接受的集合里（非法值直接 400，不静默折叠），故门控与折叠都交给
/// [`ProviderCompat::effort_for`]。
///
/// `None` = 整个字段不序列化：provider 不声明支持、或该模型代际不接受该字段时
/// 一律不发，避免严格端点因未知字段 400。
fn reasoning_effort_for(
    compat: &ys_model_openai_compat::compat::ProviderCompat,
    model: &str,
    configured: Option<&str>,
) -> Option<String> {
    compat.effort_for(model, configured)
}

/// 每轮**固定开销**的 token 估算：system prompt + 工具表的 JSON spec。
///
/// 压缩触发（`ys-loop`）此前只算 session 消息，这两项是盲区；skill 目录入场后
/// 缺口从 ~1.1k 涨到 ~9.6k（设计 §选择理由 E）。量一次、交给 `RunLimits`。
///
/// **估算器不引额外依赖**：复用 `ys_loop::token`（全仓唯一的估算实现）。
/// `serde_json::to_string` 失败（不可能：`ToolSpec` 是可序列化的纯数据）时按
/// 空串计 —— 宁可低估，也不要让启动失败。
pub(crate) fn fixed_prompt_tokens(system_prompt: &str, specs: &[ys_tool::ToolSpec]) -> usize {
    ys_loop::token::estimate_text_tokens(system_prompt)
        + ys_loop::token::estimate_text_tokens(&serde_json::to_string(specs).unwrap_or_default())
}

/// R5：固定开销已经**不小于**压缩触发点 ⇒ 压缩即便触发也帮不上（消息已到底），
/// 或永不触发而溢出。给一条可操作的启动期提示（调大窗口 / 减少 skill）。
///
/// **只诊断、不改变行为**：触发条件与 `trigger_at` 的语义都不动（设计 §选择理由 E
/// 明确「扣减发生在比较的输入端」，`trigger_at` 原样保留）。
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

/// 自定义 prompt（`.yushan/SYSTEM.md`）命中时的**代价说明**。
///
/// `build_system_prompt` 的短路是既有契约（用户全权接管提示词，逐字保留），代价是
/// skill 目录段**不会**注入 ⇒ 模型无法自主发现 skill。但不该**静默**：`/skill-name`
/// 的确定性路线仍可用（设计 §F「自定义 prompt 短路」行）。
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

/// 汇总启动期提示为**一条**（多行），**绝不互相覆盖**。
///
/// 五类来源彼此独立（缺 `rg`/`fd`、skill 遮蔽、自定义 prompt、窗口装不下固定开销、
/// 记忆读盘降级），合并成一条是因为它们**去处相同**：TUI 模式下它是
/// `Outbound::Output` 的第一条（排在对话之前），`-p` / `--json` 下是 stderr 的若干行
/// （**绝不能**混进 stdout）。
///
/// 与 `toolset::merge_hints`（私有、两源）同规：空集返回 `None`，否则 `"\n"` 连接。
fn startup_hints(
    tool_hint: Option<String>,
    skill_diags: &[String],
    custom_prompt: Option<String>,
    fixed_cost: Option<String>,
    memory_hint: Option<String>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    parts.extend(tool_hint);
    parts.extend(skill_diags.iter().cloned());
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

/// 把建树告知（`worktree create` 成功）并入启动期提示，**放在最前**（它是最相关的上下文）。
///
/// 与 [`prepend_hint`] 同规：不覆盖既有提示，多行拼接。
fn with_worktree_note(hint: Option<String>, note: Option<String>) -> Option<String> {
    prepend_hint(hint, note)
}

/// 把「模型目录拉不到、已以无模型状态启动」并入启动期提示，**放在最前**。
///
/// 没有模型时它是用户最需要看到的一条 —— 后续的降级提示 / 会话回放都不该把它压到
/// 视野之外。
fn with_catalog_hint(hint: Option<String>, note: Option<String>) -> Option<String> {
    prepend_hint(hint, note)
}

/// `worktree create` 成功的告知行：名字 / 路径 / 分支（未合并）。
///
/// 与退出行 `worktree: <name>` 同一格式（[`worktree_exit_line`]），便于脚本与测试识别。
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

/// 能否起 TUI：stdin 与 stdout 都是终端。
///
/// 交互式模式依赖 `enable_raw_mode()` + alt-screen，管道 stdio 下必然失败 ⇒ 非终端环境
/// （CI / 脚本 / 管道）**不**启动 TUI，由调用方降级为纯建树语义。
fn tui_available() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// 收尾提示（`session: <id>` / `worktree: <name>`）该不该落 stderr。
///
/// 口径是「**stdout / stdin 是不是终端**」，不是「哪个模式」：
///
/// - 终端里的人（`-p` 亲自跑也算）需要这两行 —— 拿 `session: <id>` 去 `--resume`、
///   确认刚才落在哪棵树。
/// - 被程序调用时（管道 / 脚本 / `$(...)`）它们只是要过滤的噪音：调用方要的是
///   结果与退出码，会话 id 可以从会话目录或自身日志里取。
///
/// 与 [`tui_available`] 不同，它**不要求 stdin**（`echo q | yushan -p ...` 仍然是人）。
fn stderr_is_human_facing() -> bool {
    io::stdout().is_terminal()
}

/// 把打开会话时产生的一次性修复摘要追加到启动期提示末尾。
///
/// 与 [`with_resume_hint`] 同规：原提示逐字保留在前，空摘要不产生空行。调用点必须
/// 在 `SessionResumed` 回放之后投递这条提示，否则 UI 的回放清屏会把它吃掉。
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

/// `-p` / `--json` 的 task 展开：与 TUI 的 `Request::Prompt` 走**同一套**逻辑
/// （`skills::expand_invocation`），三模式行为一致（设计 §关键数据流）。
fn expand_task(task: String, skill_entries: &[skills::SkillEntry]) -> String {
    skills::expand_invocation(&task, skill_entries).unwrap_or(task)
}

/// `-p` / `--json`：标题素材取 **skill 展开之前**的原文（C3），展开只用于送给
/// 模型的正文。
///
/// 两臂共用 —— 「先留底稿、再展开」的顺序是 **C3 的唯一保证点**：`raw` 进
/// [`finalize_turn_meta`] 落盘为 `title`，`expanded` 进 `run_turn` 送给模型；
/// 顺序反了就会把 `<skill …>` 信封（可达 9k 正文）当成标题。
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

/// 回合末写穿会话 meta（**三模式共用**，设计 C7）。
///
/// - `title`：仅当缺省且素材非空时写 `derive_stored_title(raw)`（幂等，C2）；
///   素材须是 **skill 展开之前**的用户原文（C3）。
/// - `provider` / `model`：**仅 `Some` 时写**。env 凭证路径下 `config.provider`
///   恒为 `None`，无条件写会把 `/login` 落到 meta 的 provider 清空 —— 设计 D10
///   第 2 级恢复（`meta.provider` + `registry.auth_for`）便永久失效。
/// - `thinking`：仅 `Some` 时写（`-p`/`--json` 不参与 thinking 开关）。
/// - `effort`：外层 `None` = **不写**（`-p`/`--json`）；`Some(v)` = 写入
///   `meta.effort = v`（`v = None` 即清除已持久化的档位）。
/// - `workspace`：**仅某种 attach 状态时写**（`Some` = 本次工作区绑定到该树路径）。
///   `None`（共享工作区）**不写** —— 把共享工作区（= 启动 cwd）记进 meta 是无用噪声，
///   且下次 `--resume` 会据此做一次无意义的「恢复」。
/// - `cwd`：**仅首次时写**（`meta.cwd.is_none()`，与 `title` 同语义），三模式都写
///   （TUI / `-p` / `--json`）。它是**会话归属目录**，外部工具（bridge 的 `/resume`）
///   据此按工作目录筛选会话 ⇒ 一旦写入就不再变：在 B 目录 `--resume` 一个在 A 目录
///   创建的会话，归属仍是 A（否则会话会从 A 的列表凭空漂到 B 的）。
///   与 `workspace` 职责分离：本字段只作记录，任何读取方都**不得**据此切换工作区。
/// - tokens / turns：无条件写 `stats`。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finalize_turn_meta(
    wiring: &mut Wiring,
    raw_user_text: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
    thinking_visible: Option<bool>,
    effort: Option<Option<EffortLevel>>,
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

/// 退出时的会话提示行：`session: <id>`；`None` = 不打。
///
/// **只在会话文件已落盘时才打** —— 默认新会话是惰性的（首次追加才落盘），一个回合
/// 都没跑过的会话压根没有文件，打出的 id 连 `--resume` 都找不到（`sessions::resolve`
/// 会报「找不到会话」），那是误导而不是提示。
///
/// **只在面向人的终端里打**（[`stderr_is_human_facing`]）：管道调用方要的是结果，
/// 会话 id 属于可以事后从会话目录取的信息。
///
/// 三模式共用同一条：`-p` / `--json` 收尾与 TUI 退出后（`run_interactive`）都经此，
/// 措辞因此不可能漂移。三处都写 **stderr**（stdout 属数据流：`-p` 是模型文本、
/// `--json` 是逐行 `Envelope`、TUI 是退出回放的 transcript）。
fn session_exit_line(path: Option<&Path>) -> Option<String> {
    exit_line_for(path, stderr_is_human_facing())
}

/// [`session_exit_line`] 的可测内核：把「有没有文件」与「要不要吐给人」分开，
/// 故两条闸都能在不依赖真实终端的前提下铉住。
fn exit_line_for(path: Option<&Path>, human_facing: bool) -> Option<String> {
    if !human_facing {
        return None;
    }
    let path = path.filter(|p| p.is_file())?;
    Some(format!("session: {}", session_id_of(path)?))
}

/// 退出时的工作树提示行：`worktree: <name>`（未绑定任何树时不打）。
///
/// 与 [`session_exit_line`] 并列、同落 **stderr**。名字取自
/// [`app_loop::WorktreeHandle`] —— 工作区在**运行期可变**（会话内 `/resume` 可切换），
/// 故退出行不能由启动期局部量给出，必须与回合末的 meta 写入同源。
fn worktree_exit_line(name: &str) -> String {
    format!("worktree: {name}")
}

/// 两路径是否指向**同一目录**：能 canonicalize 就按规范化结果比，否则按字面比。
///
/// 用于「显式 attach 的树」与「meta 记录的树」是否同一个 —— 二者来源不同
/// （一者经 `path_for` 拼接、一者来自落盘 meta），字面可能差在符号链接 / `..` 上。
pub(crate) fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    norm(a) == norm(b)
}

/// 抓取落盘文件的保留时长：超过即被启动期清理（**只对 Primary 档**生效）。
///
/// `tools-web` 未把它导出为 pub 常量（设计 §1.8 的常量清单里只有散文），故在此
/// 定义为**调用方的策略值**：7 天 —— 足够跨会话 `grep` 回看，又不会无限堆积。
const FETCHED_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// 启动期清理抓取落盘目录 —— **只对可清理档生效**，best-effort、静默。
///
/// # 为什么必须由 `main` 显式调
///
/// 设计 §1.1 硬约束：[`toolset::build_tools`] 与 [`WebConfig::from_env`] **无副作用到
/// 「清理」为止**。若把清理塞进其中任何一处，`toolset` 的**测试**（它们会调
/// `build_tools`）就会删掉用户真实的 `~/.yushan/fetched` —— 测试越界改用户数据。
///
/// # 只对 `Primary` 档
///
/// 用户用 `YUSHAN_FETCHED_DIR` 显式指定的目录（`Override` 档）**只写不删** ——
/// 用户既然点名了目录，清理就是越界。[`FetchedDir::is_cleanable`] 在**类型上**
/// 给出这条保证，不靠自觉。
///
/// 失败静默（照 `logging.rs` 的 best-effort 风格）：清理是**附带动作**，
/// 它永远不该成为一次启动失败的原因。
///
/// # 为什么 `max_age` 是参数而不是直接读常量
///
/// 常量 [`FETCHED_MAX_AGE`]（7 天）是**调用方策略**，生产路径照常传它。把它做成
/// 参数**只为可测**：测试要造「已超龄」的文件，若阈值写死 7 天就只能靠改 mtime
/// 到 8 天前 —— 能测，但测的是「7 天这个数」。参数化后可直接传 `Duration::ZERO`
/// 或小阈值，从而把被测对象收敛到「**是否清理**」（guard 语义），与本函数无关的
/// 保留时长解耦。行为不变：`main` 传的仍是 [`FETCHED_MAX_AGE`]。
///
/// [`FetchedDir::is_cleanable`]: ys_tools_web::FetchedDir::is_cleanable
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

/// 后台命令落盘目录里旧会话目录的保留时长：超过即被启动期清理。
///
/// 与抓取落盘同一档（7 天）—— 后台输出是**会话级**产物，会话结束即失去意义；
/// 留几天只为同机排查时能回看。
const BG_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// 启动期清扫后台命令落盘根目录 —— 只删**超龄**的输出文件（及随之空掉的会话目录），
/// best-effort、静默。
///
/// # 为什么只删超龄的
///
/// 落盘根目录可能被**同机并行的另一个实例**共用（默认档就是 `<temp>/yushan-bg`）
/// ⇒ 无条件清空会把别人**在跑**的命令的输出文件删掉（进程还在写，文件却没了）。
/// 故与 `sweep_fetched` 同策：只清超龄的。
///
/// # 为什么必须由 `main` 显式调
///
/// 与 `sweep_fetched` 同理：清理放进装配序列会让**测试**删掉用户真实的数据。
///
/// 失败静默（照 `logging.rs` 的 best-effort 风格）：清理是**附带动作**，
/// 它永远不该成为一次启动失败的原因。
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

/// 会话落盘目录 —— **自己的降级绝不产生相对路径**。
///
/// # 四档（优先级从高到低）
///
/// 1. `$YUSHAN_SESSIONS_DIR`（非空）—— 显式覆盖（测试 / 用户指定）。
/// 2. `<HOME>/.yushan/sessions` —— 主目录档。
/// 3. `<USERPROFILE>/.yushan/sessions` —— 同档的 Windows 变量名。
/// 4. `<temp_dir>/yushan-sessions-<pid>` —— 无主目录时的降级。
///
/// # 为什么第 4 档不能是 `.yushan/sessions`
///
/// 相对路径会解析到 **CWD**，而 coding agent 的 CWD **就是用户仓库** —— 会话文件
/// 会落进用户的 git 工作区（`.gitignore` 里有 `tmp/` 时连 `git status` 都看不见，
/// 比看得见的污染更危险）。故降级用 `temp_dir()`，与 `tools-web` 的落盘目录降级
/// 同思路。
///
/// 注意：第 1 档**逐字返回**用户给的值（可能是相对路径）—— 那是显式配置，
/// 责任在配置方；本函数只保证**自己的降级**不产生相对路径。第 2/3 档同样带
/// 绝对性闸门（`HOME=""` / 相对取值会拼出相对路径）。
fn sessions_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("YUSHAN_SESSIONS_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = PathBuf::from(home);
        if home.is_absolute() {
            return home.join(".yushan").join("sessions");
        }
    }
    // `TMPDIR` 被设成相对路径时 `temp_dir()` 会**原样返回**它 —— 那时需要一个
    // 恒为绝对的兜底（本项目只支持 Linux/macOS）。
    let base = std::env::temp_dir();
    let base = if base.is_absolute() {
        base
    } else {
        PathBuf::from("/tmp")
    };
    base.join(format!("yushan-sessions-{}", std::process::id()))
}

/// 起屏前解析 `--resume`：返回恢复路径（`None` = 默认新会话）与其 meta。
///
/// 空列表按**默认新会话**处理（stderr 提示，不报错）；`resolve` / `pick` 的 Err
/// ⇒ stderr 报错后退出。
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

/// 模型选择的**纯解析结果** —— [`resolve_model_from_meta`] 的产物。
///
/// 纯数据：调用方决定何时写回 `Config`（启动期立即写；运行期 `/resume` 在提交步写）。
pub(crate) struct ModelChoice {
    pub provider: Option<String>,
    pub api_base: String,
    pub api_key: String,
    pub model: String,
}

/// 按**既定优先级链**纯解析出要用的模型四字段（**不写 `cfg`**）：
///
/// 1. **env 完整凭证**（`cfg.is_configured()`）⇒ 原样取 `cfg` 的四字段；
/// 2. `meta` 的 `provider` + `model`（`provider` 须 `registry.auth_for` 命中）；
/// 3. `state` 的 last-active `provider` + `model`（`provider` 须为**已知 provider**且
///    有凭证）；
/// 4. 第一个存有凭证的内置 provider。
///
/// 某档的 provider 无凭证时**降级到下一档而非失败**；全部耗尽 ⇒ `None`。启动期与
/// 运行期 `/resume` 共用这一条链（设计 §5.6 / §3.3）。
pub(crate) fn resolve_model_from_meta(
    cfg: &config::Config,
    meta: Option<&ys_session::SessionMeta>,
    state: Option<&state::AppState>,
) -> Option<ModelChoice> {
    // 档 1：env 完整凭证 —— 原样保留（等价于启动期的 `if !is_configured()` 短路）。
    if cfg.is_configured() {
        return Some(ModelChoice {
            provider: cfg.provider.clone(),
            api_base: cfg.api_base.clone().unwrap_or_default(),
            api_key: cfg.api_key.clone().unwrap_or_default(),
            model: cfg.model.clone(),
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
        });
    }

    // 档 3：state.json 的 last-active（provider 须为已知 provider 且有凭证）。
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
            });
        }
    }

    None
}

/// 按会话 meta 恢复思考档位：`None` meta / meta 未记录 ⇒ 未设置（provider 默认）。
///
/// **调用点顺序**：必须在 model factory 注册与首次 `build_model()` **之前** ——
/// factory 在构建实例时读 `cfg.effort`；晚于首次构建则第一个模型不带恢复的档位。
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
         请显式设置 YUSHAN_MODEL，或在 TUI 里用 `/model <provider>/<name>` 指定"
    )
}

/// 目录拉取失败的分流：**交互式**降级为启动期提示，**一次性**硬失败。
///
/// TUI 能带着「无模型」启动（状态行 `(no model)`；发请求前由运行时拦下并提示
/// `/login`）—— 只有让它起来，用户才有机会用 `/login` / `/model` 修复凭证或点名
/// 模型。`-p` / `--json` 没有后续输入窗口，缺模型必然跑不了 ⇒ 直接失败并给出原因。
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

/// 把目录里的**第一条**当起始模型：写进 `config.model`，并把整份目录并入 registry
/// 的目录缓存 —— `/model` 候选（`models_for_provider`）与 `context_window_for` 的
/// ② 级（目录里厂商自己报的窗口）立刻可用。
///
/// 空目录 ⇒ `Err(原因)`：**不猜**（既不改 `config.model`，也不动端点）。
fn adopt_first_catalog_model(
    config: &mut config::Config,
    base: &str,
    models: Vec<provider::ApiModel>,
) -> Result<(), &'static str> {
    // **先过滤再取第一条**：目录里可能有本仓用不了的模型（实测 MiMo 把语音模型
    // 排在最前，而它们在 chat 端点上必然 400）⇒ 不过滤的话起始模型会是一个
    // 用不了的模型。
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

/// 启动期「模型名缺失」时采用一次目录请求的结果。
///
/// 成功 ⇒ 目录第一条写进 `config.model` 并并入缓存，返回 `None`（无诊断）；
/// 失败 / 空目录 ⇒ 交 [`catalog_failure`] 按模式分流。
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

/// 把一份目录并入 registry 的目录缓存（**不改 `config.model`**）。
///
/// 与 [`adopt_first_catalog_model`] 的差别只有「动不动模型名」：那函数在**没有**
/// 模型名时拿目录的第一条当起始模型；本函数在模型名**已定**时只补目录。
///
/// 供 `-p` / `--json` 的**窗口解析**用：厂商目录里报的 `context_window` 是窗口的
/// 第一手来源（`Config::context_window_for` 的 ② 级），没有目录就只能落到兜底值。
fn seed_catalog_only(config: &mut config::Config, base: &str, models: Vec<provider::ApiModel>) {
    let mut cache = provider::ModelCache::new();
    cache.insert(base.trim_end_matches('/').to_string(), models);
    config.registry.apply_model_cache(cache);
}

/// `-p` / `--json` 单回合收尾：由 meta 播种统计、`record(usage)` 后写穿 meta，
/// 并把 `session: <id>`（以及 `worktree: <name>`，若在树内）打到 **stderr**
/// （stdout 属数据流，不得污染）。
///
/// `binding` 由**工作区句柄**读出（`Some` = 绑定到某棵树），meta 的 `workspace` 与退出行
/// 同源于它 —— 二者不可能各说一套。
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

/// print / json 模式的前置检查：无 model 时给出可操作提示并退出。
///
/// **启动期诊断 → stderr**（设计 §5）：此刻 TUI 还没起屏，stderr 是正确去处。
fn ensure_configured(
    wiring: &Wiring,
    mut debug: Option<&mut DebugSink>,
) -> Result<(), Box<dyn std::error::Error>> {
    if wiring.is_configured() {
        return Ok(());
    }
    eprintln!("Error: No model configured.");
    eprintln!("Set environment variables:");
    eprintln!("  YUSHAN_API_BASE  — API endpoint URL");
    eprintln!("  YUSHAN_API_KEY   — API authentication key");
    eprintln!("  YUSHAN_MODEL     — Model name (unset: 取该端点 /v1/models 的第一条)");
    eprintln!("Or run in interactive mode and use /login to configure.");
    // 已打开的 debug 文件也必须收尾（`run_end`），再走统一退出路径。
    if let Some(sink) = debug.as_mut() {
        sink.flush("RunFailed");
    }
    exit_with_debug(&mut None, 1);
}

/// [`run_single_turn`] 的输入集合。
///
/// 收成结构体而不是 8 个平铺参数：其中数项在调用点恒为 `None`（测试）或恒为同一组值
/// （生产），逐个平铺只是重复。**与 `run_turn_once` 的 `TurnCtx` 同一个理由** ——
/// 同一族函数的输入集合不该一半用结构体、一半用长参数表。
struct SingleTurnInputs<'a> {
    input: AgentInput,
    /// 本回合的 wall-clock 预算（`config.max_turn_duration()`）。
    budget: Duration,
    /// `None` = 无配置（测试）。影响按名构造模型与等待上限的收紧。
    config: Option<&'a config::Config>,
    subagent: Option<&'a subagent::SubagentSetup>,
    debug: Option<&'a crate::debug_log::DebugHandle>,
    session_id: &'a str,
    /// 回合号（从 1 起）。`Envelope.turn` 与 debug 记录的 `turn=` 都取它 ——
    /// 多回合链里两个回合的事件必须可区分，否则事后无法把事件归到具体回合。
    turn: u32,
    /// 承载 `SIGTERM` 的监听器（`None` = 测试路径，不参与信号处理）。
    ///
    /// 由调用方在**回合循环之前**建好、每回合 `reborrow` 传入：若每回合新建，
    /// 回合之间的 `SIGTERM` 会落进没人 `recv` 的窗口而丢失。
    #[cfg(unix)]
    signal: Option<&'a mut tokio::signal::unix::Signal>,
}

/// 建 `SIGTERM` 监听器。
///
/// 只在 `-p` / `--json` 的**回合循环之前**调一次：监听器必须活过整条链，
/// 每回合只 reborrow 传下去。注册失败时返回 `None` 并说明到 stderr —— 那是
/// 环境问题（信号资源耗尽），不应影响回合本身。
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

/// 等一个 `SIGTERM`；没有监听器（测试路径）时**永不就绪**。
///
/// `Signal::recv` 是可取消的（cancel safe）：`select!` 丢弃它不会丢信号，
/// 该信号仍留在监听器里等下一次 `recv`。
#[cfg(unix)]
async fn recv_sigterm(signal: &mut Option<&mut tokio::signal::unix::Signal>) {
    match signal {
        Some(sig) => {
            sig.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// `-p` / `--json` 的驱动：跑**一个** turn。
///
/// `Inbox` / `Agent::run` 已删（T1）：单次运行就是一次 `run_turn`，`begin_turn(1)`
/// 让 `Envelope.turn` 从 1 起（不再有逐回合递增的多回合循环）。
///
/// **wall-clock 预算**：`deadline = Instant::now() + budget`，本路径只有一个回合，
/// 故只算一次。到点**先**向 **stderr** 写说明行（stdout 承载模型增量流 / JSON 流，
/// 必须保持干净），**再**向本回合新建的边界源 `push(Boundary::Abort)`；回合在轮
/// 边界看到后以 `Cancelled` 收场。`budget` 由调用方取自
/// `config.max_turn_duration()`，**绝不写死**。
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
        #[cfg(unix)]
        signal,
    } = params;
    // 预算计时原点与本回合耗时原点**同一个** —— 两个 `Instant::now()` 会让
    // `elapsed` 与 `budget_remaining` 对不上账。
    let started = Instant::now();
    let deadline = started + budget;
    // 本回合专属的边界源：`Abort` 的标志位随回合作废，绝不跨回合复用。
    let boundary = Arc::new(QueueBoundarySource::new());
    // 模型取**共享所有权**副本（异步派发的后台任务要 `'static`）；在 `ports` 的
    // 可变借用之前取，避免借用冲突。
    let model_arc = wiring.model_arc();
    let ports = wiring.ports_with_boundary(Some(boundary.clone()));
    ports.events.begin_turn(turn);

    // subagent 能力：每回合造一份 runner（派发计数器天然 per-turn）。
    // 父边界源与 `AgentPorts` 共用**同一份** `Arc` ⇒ 子 agent 的 `ChildBoundary`
    // 透传得到父的中止状态。
    //
    // 结果落点同样要绑（守卫活到函数末）：完成时本回合若仍活着就直接进边界源。
    // 一次性模式只有一个回合 ⇒ 回合结束后才完成的结果没有下一回合可补投
    // （`-p` / `--json` 是「跑完即退出」，不存在后续回合）。
    let _subagent_binding = subagent.map(|s| s.bind_results(boundary.clone()));
    // 单回合模式**没有下一回合** ⇒ 不自动起回合（自动回合只在 TUI 的 app 循环里）：
    // 结果只落跨回合投递表，落盘但不再回放。
    let totals = std::sync::Arc::new(subagent::UsageTotals::default());
    let runner = subagent.map(|s| {
        s.make_runner(
            config,
            model_arc.clone(),
            totals.clone(),
            Some(boundary.clone()),
        )
    });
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
    #[cfg(unix)]
    let mut signal = signal;
    // 预算计时器**只允许触发一次**：到点后置位，`select!` 的 `if` 前置条件随即
    // 禁用该分支（`sleep_until` 对已过去的 deadline 会持续 Ready ⇒ 否则忙等 +
    // 重复发说明行 + 重复 push `Abort`）。
    let mut budget_exhausted = false;
    // 信号分支与预算分支**同样**只允许触发一次并置位。`Signal::recv` 消费掉一个
    // 信号后不会自行再次就绪，且 `QueueBoundarySource::push(Abort)` 本身幂等（重复
    // push 只多入队一条 `Abort`），故重复触发并无副作用；守卫的作用是让「一次性」
    // 这条不变量在两个分支上**对称**成立，不必依赖上述实现细节未来不变。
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
                // 记录必须与 `push` 同刻：此刻回合仍在 await 模型，消费者线程
                // 持有 `&mut DebugSink`，故用可克隆句柄写记录（共享 seq/order）。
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
            // `SIGTERM` 与预算到点**同一个收场方式**：只向本回合的边界源投
            // `Abort`，让回合自己在轮边界收手（ADR-0013「取消即消息」）。
            // 这里**不**退进程、**不**改退出码 —— 进程怎么退由 [`exit_with_run_end`]
            // 统一给出（那里顺手收 debug 尾部与后台进程组）。
            //
            // `tokio::select!` 的分支规则不接受属性（以 `$p:pat = $f:expr` 开头），
            // 故平台门控放在分支的未来表达式内：非 unix 没有 `SIGTERM` 监听器，
            // 这一分支恒不就绪。
            _ = async {
                #[cfg(unix)]
                recv_sigterm(&mut signal).await;
                #[cfg(not(unix))]
                std::future::pending::<()>().await;
            }, if !signal_aborted => {
                signal_aborted = true;
                eprintln!("SIGTERM received — aborting this turn");
                boundary.push(Boundary::Abort);
            }
        }
    };
    // 子 agent 的 usage **上卷**：预算独立、记账上卷（ADR-0029 决策）。
    let outcome = match outcome {
        Ok(mut r) => {
            let (subagent, subagent_cache) = totals.drain();
            if let Some((hit, miss)) = subagent_cache {
                r.cache_reading = Some(match r.cache_reading {
                    Some((h, m)) => (h.saturating_add(hit), m.saturating_add(miss)),
                    None => (hit, miss),
                });
            }
            r.usage = r.usage + subagent;
            // 空产出在**一次性模式**下必须留一行可见说明（`-p` 只打文本增量，否则 stderr
            // 与 stdout 都为空 = 静默）。退出码由 [`single_turn_exit_code`] 给 `75`（可重试档）。
            if r.stop_reason == StopReason::NoOutput {
                eprintln!(
                    "model returned no visible output this turn (nothing to print) — retry or rephrase"
                );
            }
            Ok(r)
        }
        Err(e) => Err(e),
    };
    // 回合边界读数（与 TUI 入口同格式，跨入口可 grep 比对）。
    // **只在成功路径落**：失败回合拿不到 `RunResult`，写 `rounds=0` 会把「没跑到」与
    // 「跑了 N 轮才失败」混同 —— 那一回合的轮数由逐轮行给出（见 `crate::round_clock`）。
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

/// `-p` 模式的事件消费：把 [`AgentEvent::ModelTextDelta`] 的文本增量**按序拼接**后整回合
/// 写出（**不换行**），其余事件不产出任何输出；返回是否写出过文本。
///
/// 为什么是「整回合缓冲」而不是逐 delta 直写：循环丢弃整次模型尝试（provider 可重试错误）后
/// 会用同一请求重发 —— 已写出的字无法撤回，重放会造成屏幕上两份。故
/// [`AgentEvent::ModelStreamDiscarded`] 清空缓冲、只在 [`AgentEvent::RunFinished`] 时写出；
/// [`AgentEvent::RunFailed`] 不写（失败回合零输出，故它中途累计的正文也不外泄）。
///
/// 写出目标参数化为 `W: Write`：生产传 `io::stdout()`，测试传 `Vec<u8>`，
/// 保证被测的就是生产消费路径（`consume_events` + [`PrintBuffer`]）。
/// 终止由 `consume_events` 依**终局事件**判定，不依赖信道关闭。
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
        // 未见到终局事件 ⇒ 本回合的文本永远等不到 `RunFinished` 来提交。
        // 重置为“逐 delta 直写”时代的底线行为：已生成的部分仍写出去（尽力而为，
        // 宁可给半截也不静默丢弃），同时把消费结果标为异常 —— 让退出码非 0。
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

/// 把背压读数摘要写到 **stderr**（固定不污染 stdout 的 JSON / 文本流）。
///
/// 仅在「有事发生」（有背压 / 有积压 / 消费者消失）或 `--stats` 显式要求时
/// 输出一行；否则保持 stderr 干净，正常运行时零噪音。
fn report_channel_stats(handle: &ChannelStatsHandle, force: bool) {
    let snapshot = handle.snapshot();
    let line = if force {
        Some(channel::format_stats_forced(&snapshot))
    } else {
        channel::format_stats(&snapshot)
    };
    if let Some(line) = line {
        eprintln!("{line}");
    }
}

/// 消费侧异常时 stderr 的**首段**。测试以它判定「报的是消费异常而非回合错误」。
const EVENT_STREAM_BROKEN: &str = "event stream broken";

/// 事件流**未收到终局事件**就关闭了。与 [`EVENT_STREAM_BROKEN`] 分开：前者是消费者
/// 自身出错，这里是上游提前断流 —— 回合结果可能已经不完整。
const EVENT_TRUNCATED: &str = "event stream truncated";

/// 一次性模式的收尾：合并回合结果与消费结果，必要时向 stderr 报**消费**异常，再传播错误。
///
/// 读数行**不写 stderr**：`-p` / `--json` 的调用方要的是结果，不是运行读数 ——
/// 它只落 debug JSONL（见 [`ConsumeOutcome`]）。正常路径因此完全零噪音，stderr
/// 只在真出异常时说话。
///
/// 消费异常**先于**回合结果汇报：回合失败时 `run_result` 会提前返回，若先传播回合
/// 错误，消费侧的真实异常就被它挡住了。
///
/// 错误优先级：回合错误先于消费错误（模型错误是用户真正要看的）。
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

/// 跨回合推进的**判据**（`docs/arch/cross-turn-advance/design.md` §5.9）。
///
/// TUI（`app_loop`）与 `-p` / `--json` **共用这一份**：两条入口的判据必须逐字同源，
/// 否则「同一个任务在两条入口上跑出不同轮数」这种漂移无从发现。
///
/// 末位 `goal` 恒为 `None`：`-p` / `--json` 没有收卷回合、也没有目标，
/// 因而**永不**得到 [`crate::turn_advance::Advance::FinalReport`]
/// （D-K：不给一次性模式设目标上限）。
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
) -> crate::turn_advance::Advance {
    crate::turn_advance::advance(
        todo_store,
        state,
        outcome,
        enabled,
        head_before,
        head_after,
        None,
    )
}

/// 追问回合的输入 —— [`crate::todo_inject::follow_up_text`] 的薄包装。
///
/// 判据本身住在 `todo_inject`，因为 **TUI 与 `-p` / `--json` 必须共用同一份**；
/// 两个入口各自一份实现正是曾经出现过的缺陷形态（同一个任务在两条入口上会
/// 得到不同的追问输入）。
///
/// 角色恒为 `Role::Harness`：用户没说过这些话，记成用户说的会污染
/// 「我是谁、我说过什么」（设计 §3.1a）。
fn follow_up_input(
    todo_store: &ys_tools_todo::TodoStore,
    last_injected_rev: &mut Option<u64>,
    session: &[ys_core::Message],
) -> AgentInput {
    AgentInput::new(ys_core::Message {
        role: ys_core::Role::Harness,
        content: vec![ys_core::ContentBlock::Text {
            text: crate::todo_inject::follow_up_text(todo_store, last_injected_rev, session, None),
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

/// `-p` 模式：并发消费事件流，把文本增量实时写到 stdout。
///
/// 收尾补一个换行，与旧实现（`println!` final_message）的输出保持一致。
/// turn 结束、消费排空后，把背压读数写到 stderr（见 [`report_channel_stats`]）。
///
/// # 跨回合推进（`docs/arch/cross-turn-advance/design.md` §5.9）
///
/// 外层 `loop` 每轮跑**一个** turn，跑完经 [`advance_after_turn`] 问一次「要不要
/// 再来一轮」；判据与 TUI 侧**同一份实现**（`turn_advance::advance`）。
/// 追问回合的输入由 [`crate::todo_inject::follow_up_text`] 给出，
/// 与 TUI 的 `Request::Prompt` 臂**同一份判据**。
///
/// **`rx` 是 `&mut`**：每轮 `join!` 各调一次消费，信道与消费方**一一对应**；
/// 按值传会在第二个回合拿不到 `rx`。
///
/// 返回**最后一个**回合的 `RunResult` —— 退出码要反映最终收场形态（追问回合失败
/// 就该非零），不是首个回合。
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
) -> Result<RunResult, Box<dyn std::error::Error>> {
    ensure_configured(wiring, debug.as_deref_mut())?;

    // `head_before` **只取一次**（首个回合之前），循环里不更新：一期判据是「相对
    // 首次取值变了没」，每轮重取会把追问回合自己的提交当成新变化 ⇒ 无限追问。
    // 开关关时**不 spawn git**（每回合两次 fork+exec，判据默认关）。
    let enabled = config.follow_up_on_commit();
    let workspace = enabled.then(|| config.cwd.clone());
    let head_before = crate::post_turn::git_head(workspace.as_deref());
    let mut advance_state = crate::turn_advance::AdvanceState::new();
    let mut last_injected_rev = None;
    // 回合号从 1 起，逐轮递增：`Envelope.turn` 与 debug 的 `turn=` 都取它，
    // 多回合链里两个回合的事件必须可区分。
    let mut turn: u32 = 1;
    let mut input = AgentInput::text(task.as_str());
    // `SIGTERM` 监听器建在**循环之前**：每回合 reborrow 传下去。若每回合新建，
    // 回合之间的 `SIGTERM` 会落进没人 `recv` 的窗口而丢失。
    #[cfg(unix)]
    let mut sigterm = sigterm_listener();

    loop {
        // 回合边界 · 记忆索引注入（与 TUI 同形、同一判据）。
        inject_memory_if_needed(wiring, memory_store).await?;
        // 回合边界记录在 `join` **之前 / 之后**写：`consume_events` 与跑回合必须并发，
        // 二者不可能同时持有同一个 `&mut DebugSink`（有界信道若无并发消费者即死锁）。
        // 故 sink 在回合执行期间归消费者；回合执行侧只拿一个可克隆句柄（`DebugHandle`），
        // 用于在预算 `push` 的同刻写 `boundary`。
        let turn_started = Instant::now();
        let deadline = turn_started + budget;
        let input_bytes = input_bytes(&input);
        if let Some(sink) = reborrow_sink(&mut debug) {
            record_turn_start(sink, session_id, turn, input_bytes, budget);
        }
        let debug_handle = debug.as_ref().map(|sink| sink.handle());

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
                    #[cfg(unix)]
                    signal: sigterm.as_mut(),
                },
            ),
            consume_print_events(
                rx,
                io::stdout(),
                debug.as_deref_mut(),
                session_id,
                turn,
                config.log_path(),
            ),
        );

        // 失败回合没有 `RunResult` ⇒ 轮数取事件流累计（成功时仍以 `RunResult` 为准）。
        if let Ok((_, consumed)) = &consume_result {
            *observed_rounds = consumed.rounds;
        }
        // 读数行在消费侧汇总；debug 记录与 stderr 出口共用同一份文本。
        let reading = consume_result
            .as_ref()
            .ok()
            .map(|(_, consumed)| (consumed.reading.clone(), consumed.reading_fields.clone()));
        if let Some(sink) = reborrow_sink(&mut debug) {
            // `Cancelled` ⇒ 补 `observed`：`enqueued` 说明 Abort 已投递（在
            // `run_single_turn` 内与 `push` 同刻写），`observed` 说明回合确实看到了它。
            if matches!(&run_result, Ok(r) if r.stop_reason == StopReason::Cancelled) {
                record_boundary(sink, session_id, Some(turn), "observed", "abort", None);
            }
            record_turn_end(
                sink,
                session_id,
                turn,
                run_result
                    .as_ref()
                    .map(|r| r.rounds)
                    .unwrap_or(*observed_rounds),
                turn_started.elapsed(),
                deadline.saturating_duration_since(Instant::now()),
                round_clock::turn_cache(&run_result),
            );
            if let Some((line, fields)) = &reading {
                record_run_reading_fields(sink, session_id, turn, line, fields);
            }
        }

        // 消费已排空（join 返回）→ 此刻读读数为终态。先报告，再传播错误。
        report_channel_stats(stats, force_stats);
        // 读数行**只进 debug**（上面已写）；stdout 承载模型增量流、stderr 只在异常时说话。
        let (result, (printed_any, consumed)) =
            finish_after_reading(&mut io::stderr(), run_result, consume_result)?;
        *observed_rounds = consumed.rounds;

        if printed_any {
            println!();
        }

        // ── 跨回合推进 ──
        // 判据要的是「本回合的收场形态」，失败也要能判（不可续），故先包成 `Result`。
        let outcome: Result<RunResult, LoopError> = Ok(result);
        let head_after = crate::post_turn::git_head(workspace.as_deref());
        let step = advance_after_turn(
            wiring,
            todo_store,
            &mut advance_state,
            &outcome,
            enabled,
            head_before.as_deref(),
            head_after,
            Some(turn_started.elapsed()),
        )
        .await;
        match step {
            crate::turn_advance::Advance::Push => {}
            // **`-p` 不接收卷回合** —— 与 TUI 有意不等价。
            //
            // TUI 在预算耗尽（`FinalReport`）时会跑一个不计入预算的收卷回合：那是交互形态，
            // 用户人在屏前、看得到收尾。`-p` 是一次性输出，多跑一个回合只会拉长墙钟并往
            // stdout 多塞一段文字，对调用方没有价值。故 `Stop` 与 `FinalReport` 在此**同处理**：
            // 都走原来的终止路径 —— 返回**最后**一个回合的结果（退出码反映最终收场）。
            // 目标判据面也是空的（`advance_after_turn` 传 `None`）⇒ 实际永不出现 `FinalReport`。
            crate::turn_advance::Advance::Stop(_) | crate::turn_advance::Advance::FinalReport => {
                return match outcome {
                    Ok(result) => Ok(result),
                    Err(e) => Err(Box::new(e) as Box<dyn std::error::Error>),
                };
            }
        }
        // 诊断计数（不含首个回合），**不参与任何闸门** —— `-p` / `--json` 没有目标，
        // 上限判据只存在于 `goal.exhausted()`。
        advance_state.used = advance_state.used.saturating_add(1);
        turn = turn.saturating_add(1);

        // 追问回合**之前**注入清单（与 TUI 同形、同一判据）：模型必须看得见
        // 本回合结束时的清单状态。清单为空 ⇒ 注入的是 harness 追问句。
        input = follow_up_input(
            todo_store,
            &mut last_injected_rev,
            wiring.session_messages(),
        );
    }
}

/// `--json` 模式：并发消费事件流，逐行输出 `Envelope` 的 JSON。
///
/// 背压读数走 stderr（[`report_channel_stats`]），不混入 stdout 的 JSON 流。
///
/// # 首行：会话记录
///
/// `ensure_configured` 通过后，**先于任何 `Envelope`** 往 stdout 写一行
/// `{"type":"session","id":"<id>"}`（ADR-001 决策 1）：会话 id 是「进程 ↔ 调用方」
/// 的握手信息，不属于「回合内发生了什么」，故不进 `AgentEvent` / `Envelope`。
/// 调用方拿到它就能用 `--resume <id>` 续跑。
///
/// **只在 `--json`**：`-p` 的 stdout 是正文，不能多出一行；故写在本函数体内，
/// 不写两条入口共用的 `consume_events`。
///
/// **在 `ensure_configured` 之后**：无配置早退时不能报出一个不会被落盘的假 id。
/// **只在本会话有落盘路径时**：内存会话（`session_path == None`）没有可 `--resume` 的 id，
/// 不输出该行。
///
/// # 跨回合推进
///
/// 结构与 [`run_print_mode`] **逐行同形**（同一个 `advance_after_turn`、同一个
/// `follow_up_input`）：两条入口的推进只允许有一份判据实现，否则「同一个任务在
/// `-p` 与 `--json` 上跑出不同轮数」这种漂移无从发现。
///
/// 差别只在消费端：`--json` 逐行写 `Envelope`（每行都带 `turn` 号，两个回合可区分），
/// 不攒正文、不补末尾换行。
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
) -> Result<RunResult, Box<dyn std::error::Error>> {
    ensure_configured(wiring, debug.as_deref_mut())?;
    emit_session_line(wiring.session_path());

    // `head_before` 只取一次，理由同 `run_print_mode`（一期判据是「相对首次取值」。）
    let enabled = config.follow_up_on_commit();
    let workspace = enabled.then(|| config.cwd.clone());
    let head_before = crate::post_turn::git_head(workspace.as_deref());
    let mut advance_state = crate::turn_advance::AdvanceState::new();
    let mut last_injected_rev = None;
    let mut turn: u32 = 1;
    let mut input = AgentInput::text(task.as_str());
    // 同 `run_print_mode`：`SIGTERM` 监听器建在循环之前，逐回合 reborrow。
    #[cfg(unix)]
    let mut sigterm = sigterm_listener();

    loop {
        inject_memory_if_needed(wiring, memory_store).await?;
        // 同 `run_print_mode`：sink 在 join 期间归消费者，回合执行侧只拿可克隆句柄。
        let turn_started = Instant::now();
        let deadline = turn_started + budget;
        let bytes = input_bytes(&input);
        if let Some(sink) = reborrow_sink(&mut debug) {
            record_turn_start(sink, session_id, turn, bytes, budget);
        }
        let debug_handle = debug.as_ref().map(|sink| sink.handle());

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
                    #[cfg(unix)]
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
        if let Ok(consumed) = &consume_result {
            *observed_rounds = consumed.rounds;
        }
        let reading = consume_result
            .as_ref()
            .ok()
            .map(|consumed| (consumed.reading.clone(), consumed.reading_fields.clone()));
        if let Some(sink) = reborrow_sink(&mut debug) {
            if matches!(&run_result, Ok(r) if r.stop_reason == StopReason::Cancelled) {
                record_boundary(sink, session_id, Some(turn), "observed", "abort", None);
            }
            record_turn_end(
                sink,
                session_id,
                turn,
                run_result
                    .as_ref()
                    .map(|r| r.rounds)
                    .unwrap_or(*observed_rounds),
                turn_started.elapsed(),
                deadline.saturating_duration_since(Instant::now()),
                round_clock::turn_cache(&run_result),
            );
            if let Some((line, fields)) = &reading {
                record_run_reading_fields(sink, session_id, turn, line, fields);
            }
        }

        report_channel_stats(stats, force_stats);
        // 读数行**只进 debug**（上面已写）；stdout 是逐行 `Envelope` 流、stderr 只在异常时说话。
        let (result, consumed) =
            finish_after_reading(&mut io::stderr(), run_result, consume_result)?;
        *observed_rounds = consumed.rounds;

        // ── 跨回合推进 ──
        let outcome: Result<RunResult, LoopError> = Ok(result);
        let head_after = crate::post_turn::git_head(workspace.as_deref());
        let step = advance_after_turn(
            wiring,
            todo_store,
            &mut advance_state,
            &outcome,
            enabled,
            head_before.as_deref(),
            head_after,
            Some(turn_started.elapsed()),
        )
        .await;
        match step {
            crate::turn_advance::Advance::Push => {}
            // **`--json` 不接收卷回合**，理由与 `-p` 同（见 `run_print_mode`）：
            // `Stop` 与 `FinalReport` 在此**同处理**，都走原来的 `return` 终止路径。
            // 目标判据面同样是 `None`（`advance_after_turn` 传 `None`）⇒ 永不出现 `FinalReport`。
            crate::turn_advance::Advance::Stop(_) | crate::turn_advance::Advance::FinalReport => {
                return match outcome {
                    Ok(result) => Ok(result),
                    Err(e) => Err(Box::new(e) as Box<dyn std::error::Error>),
                };
            }
        }
        // 诊断计数（不含首个回合），**不参与任何闸门** —— `-p` / `--json` 没有目标，
        // 上限判据只存在于 `goal.exhausted()`。
        advance_state.used = advance_state.used.saturating_add(1);
        turn = turn.saturating_add(1);

        input = follow_up_input(
            todo_store,
            &mut last_injected_rev,
            wiring.session_messages(),
        );
    }
}

/// `--json` 首行的会话记录（ADR-001 决策 1）。
///
/// 形如 `{"type":"session","id":"2026-10-10-abc"}`，先于任何 `Envelope`。
/// `path == None`（内存会话）时不输出 —— 那种会话没有可 `--resume` 的 id，
/// 报一个编造值只会让调用方后续失败。
///
/// id 取文件名 stem（与 `exit_line_for` 的 `session: <id>` 同一个来源），
/// 不是在调用时去读文件：`Wiring` 在构造期就已算定落盘路径。
fn emit_session_line(path: Option<&Path>) {
    if let Some(record) = session_record(path) {
        println!("{record}");
    }
}

/// [`emit_session_line`] 的可测内核：给出**这一行**的 JSON 文本，`None` = 不输出。
///
/// 与 `exit_line_for` 同一个理由：把「有没有 id」与「往哪儿写」分开，断言才能钉在
/// 记录形状（`type` / `id` 两个键）上，而不依赖捕获 stdout。
fn session_record(path: Option<&Path>) -> Option<String> {
    let id = path.and_then(session_id_of)?;
    Some(json!({ "type": "session", "id": id }).to_string())
}

/// 一次性模式的退出码三档（ADR-001 决策 3）。
///
/// | 收场形态 | 退出码 | 含义 |
/// |---|---|---|
/// | `Completed` / `MaxRounds` / `Truncated` | `0` | 有可交差的输出（`Truncated` 至少有一段不完整的正文） |
/// | `Cancelled` / `NoOutput` | `75` | 被中断（预算 / `SIGTERM`）或模型没给出可见内容 —— **可重试** |
/// | `Failed` | `1` | provider 侧故障 —— **不可重试**（直接重试只会重现） |
///
/// `75` 取 `EX_TEMPFAIL`：调用方据此把「重试」与「报警」分开；只按 `!= 0` 判断的
/// 调用方不受影响。
fn single_turn_exit_code(result: &RunResult) -> i32 {
    match result.stop_reason {
        StopReason::Completed | StopReason::MaxRounds | StopReason::Truncated => 0,
        // 被中断或无所出：重试可能成功。`Cancelled` 是预算 / `SIGTERM` 的唯一信号。
        StopReason::Cancelled | StopReason::NoOutput => 75,
        // 故障（provider 错误）：本回合**没跑完**，不能报 0 静默装作成功。
        StopReason::Failed => 1,
        // `StopReason` 是 `#[non_exhaustive]`：新增变体应在上方**显式归类**，
        // 不要落到这里 —— 默认 `0` 会把一种未知收场形态静默报成成功。
        #[allow(unreachable_patterns)]
        _ => 0,
    }
}

/// 进程退出的**唯一**落点：先收尾 debug sink，再走进程退出原语。
///
/// 非零退出码时**先冲刷 stdout**：`-p` 的文本增量是直写 stdout 的（不带换行），
/// 退出原语虽会经 `rt::cleanup` 冲刷 stdio，此处仍显式 `flush` 把「退出前 stdout
/// 已排空」写显，并对未来的缓冲实现保持保守。说明行已由 [`run_single_turn`] 写到
/// stderr，这里**不打印 `Error:` 噪声**。
///
/// `debug` 为 `None` 时零副作用；打开时 `flush` 会排空队列并写 `run_end`（best-effort，
/// 最多等 2 s）。**任何新退出路径都必须走本函数** —— 裸调用退出原语会丢掉队列尾部。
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

/// 带完整 `run_end` 元数据的退出路径（`rounds` / `exit_code` / 累计 usage）。
///
/// `stop_reason` 是**终局事件名**：预算取消 / 无输出仍属 `RunFinished`，
/// 由 `exit_code` 区分（design §4.2 的 `run_end` 字段）。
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
    // 后台命令清理**必须在退出原语之前**：退出原语**不跑析构** ⇒
    // `BackgroundTasks` 的 `Drop` 兜底在此路径**无效**。
    kill_backgrounds_on_exit();
    std::process::exit(code);
}

/// 进程退出前的后台命令清理 —— 杀掉**全部**会话的后台进程组。
///
/// **为什么必须显式**：退出原语**不跑析构** ⇒ `BackgroundTasks` 的
/// `Drop` 兜底在此路径**无效** ⇒ 只能在这里显式杀。
///
/// **怎么覆盖「全部」**：注册表的 `kill_all` **按会话过滤** ⇒ 逐个会话调。会话 id
/// 取自落盘目录名（`<bg_root>/<session_id>/`）—— 别的进程的目录也在那儿，但它们的
/// 条目**不在本进程的注册表里** ⇒ 命中不了 ⇒ 不会误杀别人的进程。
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

/// 启动期要入队的出站序列，按**入队顺序**排列。
///
/// **顺序不变量（I10）**：`--resume` 的回放（`SessionResumed`）必须排在启动降级提示
/// **之前** —— 反了的话，回放触发的 UI 清屏会把先入队的提示吃掉。这是启动期唯一
/// 给出该次序的地方，`run_interactive` 只按返回的次序投递。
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

/// 启动期回放载荷：仅在**本次带 `--resume`**（`resuming`）时构造 `Outbound::SessionResumed`
/// —— 让恢复的会话历史上屏（设计 D3）。`history` / `thinking_visible` 取自接线器已恢复
/// 的会话。
fn resume_replay(wiring: &Wiring, resuming: bool) -> Option<Outbound<CodingView>> {
    if !resuming {
        return None;
    }
    let path = wiring.session_path()?;
    let meta = wiring.meta();
    Some(Outbound::SessionResumed {
        summary: capabilities::session_summary(path, meta),
        thinking_visible: meta.map(|m| m.thinking_visible).unwrap_or(false),
        history: wiring.session_messages().to_vec(),
    })
}

/// TUI 模式的全部组装（设计 §7 初始化顺序 1–5）。
///
/// **必须在非 async 线程上调用末尾的 UI 循环** —— 故这里只做「异步初始化 +
/// spawn app 线程 + 跑 UI」这三件事，`rt` 由调用方持有。
///
/// `agent` / `subagent` 是 [`assembly::AgentFactory`] 按启动工作区装配好的产物；
/// `factory` 与 `default_workspace` 交给 `app_loop`，供会话内 `/resume` 换工作区时
/// **重建** agent（[`app_loop::WorktreeHandle`] 承载运行期可变的工作区绑定，
/// `main` 退出后读它打 `worktree:` 行）。
#[allow(clippy::too_many_arguments)]
fn run_interactive(
    rt: tokio::runtime::Runtime,
    config: config::Config,
    state_store: state::StateStore,
    // 启动期从 `state.json` 解析出的主题（`main` 已 `load()` 过一次，不在这里重读）。
    // 它只是 view₀ 的初值：运行期真值在 UI 侧，app 侧镜像由 `Request::SetTheme` 更新。
    theme: ThemeKind,
    agent: Agent,
    subagent: subagent::SubagentSetup,
    factory: assembly::AgentFactory,
    startup_hint: Option<String>,
    sessions_dir: PathBuf,
    resume_path: Option<PathBuf>,
    worktree: app_loop::WorktreeHandle,
    default_workspace: PathBuf,
    debug_flag: bool,
    log_dir: Option<&logging::LogDir>,
    model_trace: Option<debug_log::ModelTraceRouter>,
    tool_specs: Vec<(String, usize)>,
) -> Result<(), Box<dyn std::error::Error>> {
    // 1. 事件出口：有界信道 + 既定 policy（R7 的阻塞早退不影响它 —— 没 turn 就没有事件）。
    let (sink, sink_rx) =
        ChannelSink::new(channel_capacity(), LifecyclePolicy::StopWhenConsumerGone);

    // agent 已由装配工厂按启动工作区建好（工具表 + working_dir + system prompt 三者同源）；
    // session/model/events 经端口传入。

    // 2.【阻塞】会话 + model 构造 —— 失败会提前返回（此刻 turn 恒 0 也无所谓）。
    //    有 resume 路径 ⇒ 恢复它；否则默认新会话（惰性落盘）。
    let model = config.build_model();
    let mut wiring = rt.block_on(async {
        match resume_path.as_deref() {
            Some(path) => {
                Wiring::resume(model, Box::new(sink), sessions_dir, path.to_path_buf()).await
            }
            None => Wiring::persistent_new(model, Box::new(sink), sessions_dir).await,
        }
    })?;
    attach_background_context(&mut wiring);
    // 清单真值跟随本会话的落盘文件（新会话路径只有 `Wiring` 建好才知道）。
    factory.todo().retarget(wiring.session_path());
    let startup_hint = with_session_recovery_hint(startup_hint, wiring.take_recovery());

    // 会话路径快照：UI 退出后打印 `session: <id>` 用。启动态在此播种（此刻只有
    // 这里知道 `persistent_new` 算出的文件名），`/new` 之后由 app 循环刷新。
    let session_path =
        app_loop::SessionPathHandle::new(wiring.session_path().map(Path::to_path_buf));

    // debug sink：**必须在 `Wiring` 建好、会话路径已知之后**打开（文件名取自它）。
    // 关闭时 `open_enabled` 早退 ⇒ 不建文件、不起线程；`run_start` 是文件里的第一条。
    let mut debug = debug_log::open_enabled(debug_flag, wiring.session_path(), log_dir);
    if let Some(sink) = debug.as_mut() {
        let session_id = session_id_for(wiring.session_path());
        if let Some(trace) = &model_trace {
            trace.attach(sink.handle(), session_id.clone());
        }
        emit_run_start(
            sink,
            &config,
            wiring.session_path(),
            &session_id,
            &tool_specs,
        );
    }

    // 2b.【后台】拉每个已登录 provider 的 `/v1/models`，缓存供 `/model` 浮层用。
    //
    // **不再阻塞起屏**：起屏前只摘出 `(api_base, api_key)` 目标，拉取在 TUI 起屏后
    // `rt.spawn` 到后台；目录到手经信道送回 app 循环（`app_loop::run` 的 `models_rx`）
    // 写进 registry 并刷新视图。渲染路径依旧一次 HTTP 都不发（设计 M4）—— 写与读同
    // 在 app 循环那一线程，后台任务只负责网络、不碰 registry（唯一写者不分裂）。
    //
    // `/model` 候选在目录回来前只有当前在跑的那条模型，回来后由视图刷新补上目录。
    // 5s 超时且并发；某一家拉不到就**没有**那一家（不再拿写死的名字充数）。
    // 无任何可拉目标时不拉（`models_rx = None`）。
    // env 直连（`provider` 无名）的端点也要拉：那条路径的 `/model` 候选与窗口查询
    // 同样只有「目录」一个来源，registry 里没有它的名字，只能按 base 认。
    let env_direct = if config.provider.is_none() {
        config.api_base.clone().zip(config.api_key.clone())
    } else {
        None
    };
    let fetch_targets = config.registry.fetch_targets(env_direct);
    let models_rx = if fetch_targets.is_empty() {
        None
    } else {
        let (models_tx, models_rx) = mpsc::channel::<provider::ModelCache>(1);
        rt.spawn(async move {
            let cache = provider::ProviderRegistry::fetch_all(fetch_targets).await;
            // app 循环已收摊（UI 退出）时无人接收 —— 静默丢弃即可。
            let _ = models_tx.send(cache).await;
        });
        Some(models_rx)
    };

    // 由 meta 播种累计统计（resume 后状态行的 tokens / turns 不归零）。
    // `session_started`（状态行时长）属展示、非执行状态，不恢复。
    let stats = seed_stats(&wiring);
    let session_started = Instant::now();

    // 3. view₀ —— 在把 config 移交给 app 线程之前构造。
    let view0 = view::build_view(
        &config,
        &agent,
        &wiring,
        &config.registry,
        &state_store,
        &stats,
        session_started,
        theme,
    );

    // 4. 三条信道：① Request（回合边界）/ ② Boundary（轮边界）/ ③ Outbound（app → UI）。
    let (request_tx, request_rx) = mpsc::channel::<Request>(REQUEST_CAPACITY);
    let (boundary_tx, boundary_rx) = mpsc::channel::<Boundary>(BOUNDARY_CAPACITY);
    let (out_tx, out_rx) = mpsc::channel::<Outbound<CodingView>>(OUTBOUND_CAPACITY);

    // 4b. 启动期入队：**先回放（`--resume`）、后降级提示**（顺序不变量 I10）。
    //
    // 带 `--resume` 时把历史经 `Outbound::SessionResumed` 交给 UI —— `App::new` 的
    // transcript 恒空，不回放则恢复的会话在屏上是空的（设计 D3）。
    //
    // **顺序不可反**：回放触发 UI 侧的清屏（`reset_for_replay`），若降级提示先入队，
    // 它会被这次清屏吃掉 —— 正是 I10 要防的 bug。故二者由
    // [`startup_outbound_sequence`] 统一给出次序，本地不再各投各的。
    //
    // 起屏前写 stderr 的行会留在主屏缓冲区里，退出 alt-screen 后又回到屏幕上，
    // 成为残渣（设计 §5 的「命令期间 → `Outbound::Output`」在启动期的延伸）。
    // 在 spawn 之前投递 ⇒ 它在信道里稳稳排在对话之前。
    // 容量 1024 且信道全新 ⇒ `try_send` 不可能失败；真失败也只落日志，不 panic。
    let replay = resume_replay(&wiring, resume_path.is_some());
    for msg in startup_outbound_sequence(replay, startup_hint) {
        if let Err(e) = out_tx.try_send(msg) {
            logging::log(&format!("failed to enqueue startup outbound: {e}"));
        }
    }

    // 5. app 线程（tokio worker）跑循环；当前线程跑**阻塞**的 UI 循环。
    //    app 循环唯一的失败是「UI 侧收摊」，不该惊动用户 —— 落日志即可。
    let app_session_path = session_path.clone();
    let app_worktree = worktree.clone();
    // 启动期视图要交给**两方**：app 循环拿它当侧栏推送的起始基线（首个回合内
    // 就能推侧栏），TUI 拿它画首屏。`async move` 会把 `view0` 整份移进去，
    // 故在 spawn **之前** clone。
    let view0_for_app = view0.clone();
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
            default_workspace,
            app_session_path,
            app_worktree,
            debug,
            model_trace,
            tool_specs,
        )
        .await
        {
            logging::log(&format!("app loop exited with error: {e}"));
        }
    });

    // 不在 runtime 上下文里 → `blocking_send` 不会 panic。
    let tui_result = ys_tui_coding::run(view0, out_rx, request_tx, boundary_tx);

    // UI 退出已把 `request_tx` / `boundary_tx` drop → app 线程 `recv()` 得 `None`。
    // 给一段宽限让它收摊（回合跑在半途时最多等这么久），超时连 runtime 一起丢。
    // 宽限**先于**读快照：正在收尾的 `/new` / `/resume` 有机会把新值写进来。
    rt.shutdown_timeout(APP_THREAD_GRACE);

    // 退出提示：`session: <id>` 落到**主屏**（alt-screen 已由 TUI 退出时恢复），
    // 让用户拿得到刚才那轮的会话号去 `--resume`。与 `-p` / `--json` 同一行、同一去处
    // ——见 [`session_exit_line`]。
    if let Some(line) = session_exit_line(session_path.get().as_deref()) {
        eprintln!("{line}");
    }
    // `worktree:` 行取自**运行期可变**的工作区绑定快照（`/resume` 可能已切树）。
    if let Some(b) = worktree.get().filter(|_| stderr_is_human_facing()) {
        eprintln!("{}", worktree_exit_line(&b.name));
    }

    tui_result?;
    Ok(())
}

/// 解析 `attach` 的目标树路径与名字。
///
/// 指名 ⇒ 直接用；无名 ⇒ 从受管工作树中选取（**恰一棵**则用它，否则报错并**列出候选**）。
///
/// 0 棵 / 多棵都用 [`worktree::WorktreeError::NoAttachTarget`]（`Display` 即完整提示）：
/// 多棵时逐行给出**名字 + 路径**，用户可直接复制名字重试；0 棵时说明「本仓还没有工作树，
/// 先 `worktree create`」。调用方（`main`）对这条错误**降级**为共享工作区启动。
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
                    "本仓还没有工作树（NoAttachTarget）；先用 `ys-coding-agent worktree create` 建一棵，\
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

/// 执行 `worktree list` / `remove`：打印结果后**早退**（不建 runtime / 不建 agent）。
///
/// `remove` 是显式动作 ⇒ 失败即**硬失败**（stderr 写明原因 + 退路，退出码非零）。
/// `list` 结果写 **stdout**（数据流），仓库头写到 **stderr**（诊断）。
///
/// `create` / `attach` **不在此处** —— 它们要改写工作区后继续启动（`main` 内联处理）。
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
        WorktreeCmd::Remove(name) => {
            match worktree::main_repo(cwd).and_then(|repo| worktree::remove(&repo.root, name)) {
                Ok(()) => {
                    eprintln!("已删除 worktree：{name}（分支 worktree-{name} 保留）");
                    exit_with_debug(&mut None, 0);
                }
                Err(e) => {
                    eprintln!("删除 worktree 失败：{e}");
                    eprintln!(
                        "退路：先 merge 该分支或清理未提交改动；确要丢弃可 `git worktree remove --force`。"
                    );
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

/// 按 `config.model` 构造主模型（生产 model factory 的唯一实现）。
///
/// **空模型名 ⇒ `None`**：模型名是请求的必填字段，拿空名建实例只会换来 400。
/// 空名出现在「目录没拉到、`/login` 只存了凭证」的启动路径 —— 返回 `None` 让接线器
/// 进入「未配置模型」状态（状态行 `(no model)`；发请求前由运行时提示 `/login`），
/// 而不是假装已配置。
fn build_configured_model(
    cfg: &config::Config,
    trace: Option<&debug_log::ModelTraceRouter>,
) -> Option<Box<dyn ys_model::Model>> {
    if cfg.model.is_empty() {
        return None;
    }
    let base = cfg.api_base.as_ref()?;
    let key = cfg.api_key.as_ref()?;
    let compat = cfg.current_compat();
    let effective_effort = cfg.effective_reasoning_effort();
    let reasoning_effort = reasoning_effort_for(&compat, &cfg.model, effective_effort.as_deref());
    // 与 `reasoning_effort` **相互独立**地判定「关闭思考」：`off` 不是 DeepSeek 的
    // 合法强度值（422），只能走 `thinking` 开关。
    let disable_thinking = cfg.disable_thinking();
    // `new` 自建 client（`owns_client == true`），故 `with_timeouts` 会按配置重建
    // 带 `connect_timeout` 的 client —— 见适配器 `with_timeouts` 的守卫。
    let retry = cfg.model_retry();
    let timeout = cfg.model_timeout();
    let mut model = OpenAICompatibleModel::new(OpenAICompatibleConfig {
        api_base: base.clone(),
        api_key: key.clone(),
        model: cfg.model.clone(),
        // 不设输出上限：交由 **provider 自身的模型上限**（DeepSeek 单次可达 ~200k）。
        // 主循环的 `ModelRequest.max_tokens` 也是 `None` ⇒ 适配器**整个字段不序列化**，
        // 绝不人为把模型掐断。辅助调用（摘要）在各自的请求里自带上限。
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
    // 重试痕迹走 app 的 logging（ADR-0028 决策 7）：对 TUI 不可见、对排障可见。
    // 适配器绝不直接 print —— 这条回调是它唯一的诊断出口。
    .with_logger(std::sync::Arc::new(|msg: &str| crate::logging::log(msg)));
    if let Some(trace) = trace {
        model = model.with_trace(trace.callback());
    }
    // 网关接入要求（OpenCode Go 的 `x-opencode-session` 等）：属**传输层**，
    // 由 provider 知识给出，不经 `OpenAICompatibleConfig`（那是方言）。
    for (header, value) in cfg.request_headers() {
        model = model.with_extra_header(&header, &value);
    }
    Some(Box::new(model))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 模式与 `--resume` 必须在一切之前确定（决定事件消费者 / sink / 会话形态）。
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = parse_args(&argv)?;

    // help 是**纯打印**：不建 runtime、不读凭证、不进 TUI。
    // 紧跟 `parse_args` 早退 ⇒ 无凭证也能跑；输出走 stdout，stderr 不打任何东西。
    if let Mode::Help = args.mode {
        println!("{}", help::help_text());
        // 走进程退出的唯一落点：此时 debug sink 尚未建立，`None` 分支零副作用。
        exit_with_debug(&mut None, 0);
    }

    // version 同样是**纯打印**：恰好一行 `<bin> <version>` 走 stdout，stderr 一个字节都不打。
    // 与 help 同一落点 ⇒ 无凭证也能跑、也不留下日志文件。
    // 命令名取 `CARGO_BIN_NAME`（编译期常量）：包无 `[lib]` / `[[bin]]` 覆盖 ⇒ 与默认 bin 名一致。
    if let Mode::Version = args.mode {
        println!(
            "{}",
            concat!(env!("CARGO_BIN_NAME"), " ", env!("CARGO_PKG_VERSION"))
        );
        exit_with_debug(&mut None, 0);
    }

    let mut config = config::Config::from_env()?;

    // 从 auth.json 加载已保存的凭证
    config.registry.load_auth();

    // 读 `~/.yushan/config.json` 的用户覆盖（context_window / compaction 比例）。
    //
    // 路径由调用方解析（`Config::default_user_config_path`）后显式传入 —— 取不到
    // 路径（无 `HOME` / `USERPROFILE`）就跳过，`load_user_config` 对「文件不存在」
    // 本就静默（用户没写配置文件是常态，不是故障）。
    if let Some(path) = config::Config::default_user_config_path() {
        config.load_user_config(&path);
    }

    // **共享工作区**：进程启动目录，在 `attach` 改写 `config.cwd` **之前**捕获。
    // 会话内 `/resume` 到「无工作区记录」的会话时切回它（`app_loop::apply_resumed_workspace`
    // 的第三种情形）—— 这是「绝不静默采用调用方 cwd」的落点：目标只可能是记录或此值。
    let shared_workspace = config.cwd.clone();

    // `worktree` 子命令分流（**必须早于 skill 扫描**：`create` / `attach` 改写 `config.cwd`，
    // 而 skill 根 / 提示词 / 工具三者都从它派生，设计 §1.1/§1.2）。
    //
    // `create` = **建树 + 以新树为工作区启动**（与 `attach` 同一注入点、同一时机）；
    // `attach` 只把工作区换到既有树上（失败则响亮警告 + 保持共享工作区）；
    // `list` / `remove` 是进程级动作 ⇒ 在此**执行并早退**，不建 runtime。
    // 捕获的树名 / 树路径**只用于播种**启动期的绑定快照 —— 工作区在运行期可变
    // （会话内 `/resume` 可切树），故后续读取一律走 `WorktreeHandle`（见 `app_loop`）。
    let mut worktree_name: Option<String> = None;
    // 本会话**当前绑定**的工作树路径（显式 create/attach 或从 meta 恢复时给出；否则共享工作区 ⇒ None）。
    // 回合末据此写 `SessionMeta.workspace`：共享工作区写进去是无用噪声。
    let mut worktree_path: Option<PathBuf> = None;
    // 建树成功的告知行。**不进 stderr**（TUI 起屏前写 stderr 会在退出 alt-screen 后变成
    // 主屏残渣，设计 §5），改为并入启动期提示：TUI 进 transcript、`-p`/`--json` 进 stderr。
    // 非面向人的终端（管道）下整行不提（ADR-0067）。
    let mut worktree_note: Option<String> = None;
    // 是否**显式**指定了工作树（`create` 或 `attach`，含 attach 的失败降级）。
    // 显式者优先于 meta 记录：只要用户点名了工作树，就不再套用 meta 里的记录
    // （哪怕是回退到共享工作区）。
    let explicit_binding = matches!(
        &args.worktree,
        Some(WorktreeCmd::Create(_) | WorktreeCmd::Attach(_))
    );
    match &args.worktree {
        Some(WorktreeCmd::Create(name)) => {
            let created = worktree::main_repo(&config.cwd)
                .and_then(|repo| worktree::create(&repo.root, name.as_deref()));
            match created {
                Ok(entry) => {
                    // 建树成功 ⇒ 与 `attach` 同点注入：工具 / 提示词 / skill 根都从新树派生。
                    worktree_path = Some(entry.path.clone());
                    worktree_name = Some(entry.name.clone());
                    config.cwd = entry.path.clone();
                    worktree_note = stderr_is_human_facing().then(|| worktree_created_note(&entry));

                    // **起不了 TUI 就不起**：交互式模式要求 stdin/stdout 是终端（`enable_raw_mode`
                    // 在管道 stdio 下必失败）。非终端环境（CI / 脚本 / 管道）保持纯建树语义
                    // —— 打印结果后 exit 0，不报错、不阻塞。
                    if matches!(args.mode, Mode::Interactive) && !tui_available() {
                        eprintln!("{}", worktree_exit_line(&entry.name));
                        eprintln!("路径：{}", entry.path.display());
                        if let Some(branch) = &entry.branch {
                            eprintln!("分支：{branch}（未合并）");
                        }
                        eprintln!(
                            "非交互环境（stdin/stdout 不是终端），未启动 TUI；\
                             要在该树里开会话：ys-coding-agent worktree attach {}",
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
                    worktree_path = Some(path.clone());
                    config.cwd = path;
                    worktree_name = Some(resolved);
                    // 项目级 `.yushan/`（skills / SYSTEM.md）是未跟踪文件，不随 `git worktree`
                    // 迁入 ⇒ 树内不可见。主仓有则响亮告知；无则不打，免噪声。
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

    // 进程级 help / worktree 子命令已早退。此刻执行一次启动期保留清理：
    // 它不依赖 debug 开关，且发生在任何正常模式的 sink 创建之前。
    let resolved_log_dir = logging::resolve_log_dir();
    debug_log::sweep_default_logs(resolved_log_dir.as_ref());

    // 会话目录 + `--resume` 解析 —— 必须**在模型解析之前**（meta 参与模型选择），
    // 且**在 skill 扫描之前**：meta 记录的工作区要与 `attach` 注入 `config.cwd`
    // **同一时机**生效，而 skill 根 / 提示词 / 工具都从 `config.cwd` 派生。
    let sessions_dir = sessions_dir();
    let (resume_path, resume_meta) = resolve_resume(&args.resume, &sessions_dir);

    // —— `--resume` 的工作区恢复（**代码在 `create` / `attach` 之后、skill 扫描之前**）——
    //
    // 铁律（Codex issue #4791 的教训）：`--resume` **必须**优先采用 meta 记录的工作区，
    // **绝不**静默采用调用方的当前 cwd —— 那会扩大可写根。四情形：
    //   · 显式 `create` / `attach` 已给定 ⇒ 显式者优先，此处不动作（仅在与记录不同时说明）；
    //   · 有记录且树仍在 ⇒ 恢复到该树，并告知；
    //   · 有记录但树已不在 ⇒ 明确告知后按共享工作区启动（`config.cwd` 不变）；
    //   · 无记录 ⇒ 什么都不做、**不打任何东西**。
    if explicit_binding {
        if let (Some(explicit), Some(recorded)) = (
            worktree_path.as_deref(),
            resume_meta.as_ref().and_then(|m| m.workspace.as_deref()),
        ) && !same_dir(explicit, recorded)
        {
            eprintln!(
                "注意：本会话记录的工作树为 {}，但已按显式指定的工作树使用 {}。",
                recorded.display(),
                explicit.display()
            );
        }
    } else if let Some(recorded) = resume_meta.as_ref().and_then(|m| m.workspace.clone()) {
        if recorded.is_dir() {
            let name = recorded
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| recorded.display().to_string());
            eprintln!("已恢复到工作树：{name}（{}）", recorded.display());
            config.cwd = recorded.clone();
            worktree_name = Some(name);
            worktree_path = Some(recorded);
        } else {
            eprintln!(
                "记录的工作树已不存在（{}），本会话以共享工作区启动",
                recorded.display()
            );
        }
    }

    // 启动期扫描 skill（**紧跟用户配置**，设计 §关键数据流）：根顺序 = 优先级
    // （project 在前），由 `default_skill_roots` 唯一给出。诊断**不由本模块打印** ——
    // 它与 `toolset` 的降级提示合并成一条，走既有的启动期提示通道。
    let skill_roots = config::Config::default_skill_roots(&config.cwd);
    let skill_diags = config.load_skills(&skill_roots);

    // 目录归一（去重 project > user + 按 command 升序 + 预算收束）一次，供
    // 系统提示段与 `/` 浮层共用；`omitted` 写回 config（`build_view` 的取数口）。
    let catalogue = skills::catalogue(config.skills.clone(), skills::Budget::default());
    config.skills_omitted = catalogue.omitted;

    // 从 state.json 加载已保存的会话状态
    let state_store = state::StateStore::new();
    let saved_state = state_store.load();
    // 主题是**全局偏好**（`/new` 不重置、`/resume` 不跟会话变）⇒ 只从 `state.json` 取，
    // 不看 resume meta。未知 / 缺失的名字一律回落默认主题。
    let theme: ThemeKind = saved_state
        .theme
        .as_deref()
        .and_then(|s| ThemeKind::from_str(s).ok())
        .unwrap_or_default();

    // 模型解析（优先级，设计 §5.6）：env 完整凭证 > resume meta（provider 须有凭证）
    // > state.json（last-active provider+model）> 第一个存有凭证的 provider。
    // provider 无凭证时**降级而非失败**。整条链抽成**纯函数** `resolve_model_from_meta`
    // —— 启动期与运行期 `/resume` 共用，杜绝两处漂移。
    //
    // runtime 在此**之前**建：下面「模型名缺失 ⇒ 问端点要一个」那一步可能要同步拉一次
    // `/v1/models`。手工建（而非 `#[tokio::main]`）的理由不变 —— TUI 模式的 UI 循环
    // **必须在没有 runtime 上下文的线程上跑**（它用 `blocking_send`）。
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads())
        .enable_all()
        .build()?;

    if let Some(choice) = resolve_model_from_meta(&config, resume_meta.as_ref(), Some(&saved_state))
    {
        config.provider = choice.provider;
        config.api_base = Some(choice.api_base);
        config.api_key = Some(choice.api_key);
        config.model = choice.model;
    }
    // 思考档位随会话恢复；无 resume meta ⇒ 保持未设置（provider 默认）。
    // 必须在下方注册 model factory 与首次 `build_model()` **之前**。
    restore_effort_from_meta(&mut config, resume_meta.as_ref());

    // 走到这里**仍没有模型名**、而端点与凭证齐全 ⇒ 同步拉一次该端点的 `/v1/models`，
    // 取**第一条**当起始模型。两种情形落在这里：
    //   · `YUSHAN_API_BASE` + `YUSHAN_API_KEY` 直连、但没给 `YUSHAN_MODEL`；
    //   · auth 里有凭证、但 `model` 是空的（上次 `/login` 时没能读到目录）。
    // 这是启动期**唯一**可能等网络的路径，且只在「用户没点名模型」时发生。
    // 拉不到 ⇒ **交互式降级、一次性硬失败**（见 [`catalog_failure`]）：TUI 若也
    // 起不来，用户就没有 `/login` / `/model` 这两条修复路径；而 `-p` / `--json`
    // 缺模型必然跑不了，早失败并说明原因才可操作。
    let mut catalog_hint: Option<String> = None;
    if config.model.is_empty() && config.is_configured() {
        let base = config.api_base.clone().unwrap_or_default();
        let key = config.api_key.clone().unwrap_or_default();
        let result = rt.block_on(provider::ProviderRegistry::fetch_models(&base, &key));
        catalog_hint = apply_startup_catalog(
            &mut config,
            &base,
            result,
            matches!(args.mode, Mode::Interactive),
        )?;
    }

    // `-p` / `--json`：**同步**拉一次当前端点的目录，让窗口解析能命中 ② 级
    // （厂商在 `/v1/models` 里自报的 `context_window`）。
    //
    // TUI 模式不需要这一步：它起屏后在后台拉目录（`run_interactive` 的 2b 段），
    // 目录到手后由 `app_loop` 每回合重算窗口。而一次性模式**只跑一个回合**——
    // 后台任务来不及送达，窗口会整个停在兜底值（模型报 1M 却按 128k 压缩）。
    //
    // **失败不致命**：网络不通 / 鉴权失败时静默降级到兜底窗口，只落日志。
    // 拉目录是为了**把窗口估准**，不是为了选模型（模型名此时已定）——
    // 拉不到不该拦住一次正常运行。
    if matches!(args.mode, Mode::Print(_) | Mode::Json(_))
        && let (Some(base), Some(key)) = (config.api_base.clone(), config.api_key.clone())
        && !base.is_empty()
    {
        match rt.block_on(provider::ProviderRegistry::fetch_models(&base, &key)) {
            provider::FetchModelsResult::Success(models) if !models.is_empty() => {
                seed_catalog_only(&mut config, &base, models);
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

    // 窗口配置接线（U6b）—— 必须在 **provider 恢复之后**：`context_window()` 按
    // `config.model` 查表，恢复逻辑会改写它。
    //
    // 装配本身在 [`resolve_limits`]（抽出去只为可测，见该函数）；这里算的是
    // **启动时初值**：`-p`/`--json` 单次运行内不会换 provider，一次定死即可；
    // TUI 模式的窗口由 `app_loop` 每回合按当前 model 重算（见该文件）。
    //
    // 这份是**基值**：`fixed_prompt_tokens` 由 [`assembly::AgentFactory::build`] 按每次
    // 工作区派生出的 system prompt 量（见下方装配段），故本值不影响 `context_window`。
    let limits = resolve_limits(&config);
    // 适配器尝试读数只在 debug 实际开启时注入：关闭路径连路由器与回调也不分配，
    // 保持“零文件、零线程、零额外分配”。文件打开后再 attach 当前会话。
    let model_trace = debug_log::debug_enabled(args.debug).then(debug_log::ModelTraceRouter::new);

    // 注册 model factory（适配器特有的构建逻辑）
    let trace_for_main = model_trace.clone();
    config.set_model_factory(move |cfg| build_configured_model(cfg, trace_for_main.as_ref()));

    // 按**模型名**构造（subagent 的 `model` 参数）：同一 provider 上的另一个模型。
    // 未配置凭证 / 名字为空 ⇒ `None` ⇒ 调用方 **fail-closed**（绝不静默回退到父模型）。
    config.set_model_factory_for(move |cfg, name| {
        if name.is_empty() {
            return None;
        }
        let base = cfg.api_base.as_ref()?;
        let key = cfg.api_key.as_ref()?;
        let compat = cfg.current_compat();
        let effective_effort = cfg.effective_reasoning_effort();
        // 门控与折叠都按**本次构造的**模型名判：同一 provider 上的不同代际取值集合不同。
        let reasoning_effort = reasoning_effort_for(&compat, name, effective_effort.as_deref());
        let disable_thinking = cfg.disable_thinking();
        let retry = cfg.model_retry();
        let timeout = cfg.model_timeout();
        let mut model = OpenAICompatibleModel::new(OpenAICompatibleConfig {
            api_base: base.clone(),
            api_key: key.clone(),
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
        for (header, value) in cfg.request_headers() {
            model = model.with_extra_header(&header, &value);
        }
        Some(Box::new(model))
    });

    // ── 装配工厂 ──
    //
    // 工具表 / `working_dir` / system prompt 三者同源于 `workspace`；启动路径与会话内
    // `/resume` 换工作区共用 [`assembly::AgentFactory`] 这一份装配序列（防漂移）。
    // 顺序即设计 §1.2「启动期」：**先探测装工具**（`toolset` 是唯一装配接缝），
    // **再由工具表派生提示词的工具清单** —— 同一份表，清单顺序 == 注册顺序。
    let workspace = config.cwd.clone();
    // web 配置与模型配置**无关**（工具拿不到 `Model` 的正面利用）：`from_env()` 只读
    // env 一次并冻结，**无副作用到「清理」为止**。
    let web = WebConfig::from_env();
    // 清理在此**显式**发生，且**只在启动期一次**：只对 Primary 档。**不进工厂** ——
    // 工厂每次 `build`（含 `/resume` 重建）都会跑，清理塞进去会重复删用户数据。
    sweep_fetched(&web, FETCHED_MAX_AGE);
    let subagents_dir = std::sync::Arc::new(subagent::SubagentsDir::resolve());
    // 产物目录清理：只清 Primary 档的超龄文件（`YUSHAN_SUBAGENTS_DIR` 只写不删）。
    subagents_dir.sweep_old();

    // ── 后台命令上下文（**进程级**）──
    //
    // 注册表对象建**一次** ⇒ 随工厂冻结（`/resume` 重建 agent 时仍是同一份）、
    // 随接线器共享（清理点与工具看到同一份）。会话 id 住在**共享槽**里 ——
    // 工具表是建表期产物 ⇒ 会话 id 只能运行时读；`/new`、`/resume` 换会话时
    // 由接线器改槽。
    //
    // **只在交互式 TUI 下挂载**：`-p` / `--json` 是单回合，回合结束即退出 ⇒
    // `Boundary::Deferred` 只在 `BasicLoop` 的轮边界被消费，无人回收 ⇒
    // 转后台的命令结果会永远丢失（且超时会被报成「成功」）。这三种模式下
    // `BashTool` 拿不到注册表 ⇒ 超时走原路径（杀进程组 + 明确报错）。
    //
    // 落盘根目录：`$YUSHAN_BG_DIR`（须绝对路径）或 `<temp_dir>/yushan-bg`。
    let bg_root = BackgroundTasks::default_root();
    let backgrounds = if matches!(args.mode, Mode::Interactive) {
        let tasks = std::sync::Arc::new(BackgroundTasks::new(bg_root.clone(), BgLimits::default()));
        // 完成正文的渲染回调 —— 进程级装一次。渲染要读输出文件（锁外做），
        // 且正文口径只有 `bg_output` 一处；未装载时清扫**不投递**（回 `Pending`）。
        tasks.set_completion_renderer(ys_tools_basic::render_completion);
        let context = BackgroundContext::new(
            tasks,
            // 初值只是占位 —— 真正的会话 id 由接线器挂载上下文时写入（工具运行时读槽）。
            SessionSlot::new("startup"),
        );
        // 进程级单例：退出路径也要用它清理（退出原语不跑析构）。
        let _ = BACKGROUNDS.set(context.clone());
        Some(context)
    } else {
        None
    };
    // 落盘目录清理：只删**超龄**的输出文件（默认档可能被同机并行的另一个实例共用）。
    // 与是否挂载无关 —— 别的实例写下的旧文件同样该扫地。
    sweep_bg_root(&bg_root, BG_MAX_AGE);

    // 跨会话记忆真值：**三个模式都读真实路径** —— 记忆的唯一意义是跨会话，`-p` 写下的
    // 条目下次 TUI 会话应看得见。开关关 ⇒ `None`（不读不写盘、不建目录、父表无 `remember`）。
    let memory = config
        .memory_enabled()
        .then(|| ys_tools_memory::MemoryStore::open(&config::Config::memory_roots(&workspace)));
    let factory = assembly::AgentFactory::new(
        web,
        catalogue,
        limits,
        config.max_turn_duration(),
        subagents_dir,
        // 清单真值：**只有 TUI 落盘**（`-p` / `--json` 是一次性会话 ⇒ 纯内存，不写盘）。
        // 新会话的文件名要等 `Wiring` 建好才知道，故这里只给恢复路径，
        // 新会话由入口在拿到 `wiring` 后 retarget（`Arc` 身份不变）。
        ys_tools_todo::TodoStore::open(if matches!(args.mode, Mode::Interactive) {
            resume_path.as_deref()
        } else {
            None
        }),
        memory.clone(),
    );
    let factory = match &backgrounds {
        Some(context) => factory.with_backgrounds(context.clone()),
        None => factory,
    };
    // 清单真值的**生产路径句柄**：`todo` 工具持的就是这份 `Arc`（`assembly` 里注入），
    // 故 `-p` / `--json` 的推进循环读到的就是模型写进去的同一份。
    let todo_store = factory.todo();
    // 一次装配：工具表 / working_dir / system prompt 三者同源于 `workspace`。
    let assembly::BuiltAgent {
        mut agent,
        subagent,
        limits: agent_limits,
        hint: tool_hint,
        tool_specs,
        ..
    } = factory.build(&workspace)?;

    // **启动期提示合并成一条**（多行、绝不互相覆盖）：工具降级 + skill 诊断
    // （遮蔽 / 非法值）+ 自定义 prompt 的代价说明 + R5 的窗口警告 + 记忆读盘降级。
    // 去处由模式决定：TUI → `Outbound::Output`（transcript）；`-p` / `--json` → stderr。
    let memory_hint = memory.as_ref().and_then(|store| store.take_degraded_hint());
    let hint = startup_hints(
        tool_hint,
        &skill_diags,
        custom_prompt_note(&workspace, config.skills.len()),
        fixed_cost_note(&agent_limits),
        memory_hint,
    );

    // 建树告知（`create` 路径）并入同一条启动期提示：名字 / 路径 / 分支未合并。
    // 不进 stderr 是因为 TUI 起屏前写 stderr 会在退出 alt-screen 后变成主屏残渣（设计 §5）。
    let hint = with_worktree_note(hint, worktree_note);

    // 目录拉不到的降级告知（仅 TUI；一次性模式已在模型解析处硬失败）放在最前。
    let hint = with_catalog_hint(hint, catalog_hint);

    // **工作区绑定快照**：名字 + 路径同源于启动期捕获的树名 / 树路径（attach 或 meta 恢复）。
    // 工作区在运行期可变（会话内 `/resume` 切树），故退出行与回合末 meta 都经此句柄读，
    // 不取固定局部量（见 `app_loop::WorktreeHandle`）。
    let worktree_binding = worktree_name
        .clone()
        .zip(worktree_path.clone())
        .map(|(name, path)| app_loop::WorktreeBinding { name, path });
    let worktree_handle = app_loop::WorktreeHandle::new(worktree_binding);

    match args.mode {
        Mode::Print(task) => {
            // 无 TUI → 启动期降级提示照旧走 stderr（设计 §5 输出三分）。
            if let Some(hint) = &hint {
                eprintln!("{hint}");
            }
            // 与 TUI 的 `Request::Prompt` **同一套**展开：`-p "/git-status"` 也生效。
            // 标题素材（`raw_task`）由 [`raw_and_expanded_task`] 在展开之前留底（C3）。
            let (raw_task, task) = raw_and_expanded_task(task, &config.skills);
            let (sink, mut rx) =
                ChannelSink::new(channel_capacity(), LifecyclePolicy::StopWhenConsumerGone);
            // 装箱前取读数句柄：装箱后仍能读到终态背压计数。
            let stats_handle = sink.stats_handle();
            let model = config.build_model();
            let mut wiring = rt.block_on(async {
                match resume_path.clone() {
                    Some(p) => Wiring::resume(model, Box::new(sink), sessions_dir.clone(), p).await,
                    None => {
                        Wiring::persistent_new(model, Box::new(sink), sessions_dir.clone()).await
                    }
                }
            })?;
            attach_background_context(&mut wiring);
            // `remember` 的 `source` 取当前会话 id：不挂后台上下文的入口由这里同步。
            factory.sync_session(session_id_for(wiring.session_path()));
            if let Some(recovery) = wiring.take_recovery() {
                eprintln!("{}", capabilities::session_recovery_notice(recovery));
            }
            let debug_session_id = session_id_for(wiring.session_path());
            let mut debug = debug_log::open_enabled(
                args.debug,
                wiring.session_path(),
                resolved_log_dir.as_ref(),
            );
            if let Some(sink) = debug.as_mut() {
                if let Some(trace) = &model_trace {
                    trace.attach(sink.handle(), debug_session_id.clone());
                }
                emit_run_start(
                    sink,
                    &config,
                    wiring.session_path(),
                    &debug_session_id,
                    &tool_specs,
                );
            }
            let mut observed_rounds = 0u32;
            let result = match rt.block_on(run_print_mode(
                &mut agent,
                &mut wiring,
                &mut rx,
                task,
                config.max_turn_duration(),
                &stats_handle,
                args.stats,
                &config,
                Some(&subagent),
                &todo_store,
                memory.as_deref(),
                debug.as_mut(),
                &debug_session_id,
                &mut observed_rounds,
            )) {
                Ok(result) => result,
                // 失败路径的退出也必须经过收尾：否则队列尾部与 `run_end` 会丢。
                Err(e) => {
                    eprintln!("Error: {e:?}");
                    exit_with_run_end(&mut debug, "RunFailed", observed_rounds, 1, None);
                }
            };
            // 单回合模式不换工作区，但退出行 / meta 仍从同一句柄读（与 TUI 路径同源）。
            let binding = worktree_handle.get();
            if let Err(e) = rt.block_on(persist_single_turn(
                &mut wiring,
                &raw_task,
                config.provider.as_deref(),
                binding.as_ref(),
                Some(config.cwd.as_path()),
                &result,
            )) {
                eprintln!("Error: {e:?}");
                exit_with_run_end(
                    &mut debug,
                    "RunFailed",
                    result.rounds,
                    1,
                    Some(&result.usage),
                );
            }
            // 预算到点 ⇒ 非零退出（正常完成路径退出码不变）。
            let code = single_turn_exit_code(&result);
            exit_with_run_end(
                &mut debug,
                "RunFinished",
                result.rounds,
                code,
                Some(&result.usage),
            );
        }
        Mode::Json(task) => {
            // 同 `-p`：无 TUI → stderr（**绝不能**混进 stdout 的逐行 Envelope）。
            if let Some(hint) = &hint {
                eprintln!("{hint}");
            }
            let (raw_task, task) = raw_and_expanded_task(task, &config.skills);
            let (sink, mut rx) =
                ChannelSink::new(channel_capacity(), LifecyclePolicy::StopWhenConsumerGone);
            let stats_handle = sink.stats_handle();
            let model = config.build_model();
            let mut wiring = rt.block_on(async {
                match resume_path.clone() {
                    Some(p) => Wiring::resume(model, Box::new(sink), sessions_dir.clone(), p).await,
                    None => {
                        Wiring::persistent_new(model, Box::new(sink), sessions_dir.clone()).await
                    }
                }
            })?;
            attach_background_context(&mut wiring);
            // `remember` 的 `source` 取当前会话 id：不挂后台上下文的入口由这里同步。
            factory.sync_session(session_id_for(wiring.session_path()));
            if let Some(recovery) = wiring.take_recovery() {
                eprintln!("{}", capabilities::session_recovery_notice(recovery));
            }
            let debug_session_id = session_id_for(wiring.session_path());
            let mut debug = debug_log::open_enabled(
                args.debug,
                wiring.session_path(),
                resolved_log_dir.as_ref(),
            );
            if let Some(sink) = debug.as_mut() {
                if let Some(trace) = &model_trace {
                    trace.attach(sink.handle(), debug_session_id.clone());
                }
                emit_run_start(
                    sink,
                    &config,
                    wiring.session_path(),
                    &debug_session_id,
                    &tool_specs,
                );
            }
            let mut observed_rounds = 0u32;
            let result = match rt.block_on(run_json_mode(
                &mut agent,
                &mut wiring,
                &mut rx,
                task,
                config.max_turn_duration(),
                &stats_handle,
                args.stats,
                &config,
                Some(&subagent),
                &todo_store,
                memory.as_deref(),
                debug.as_mut(),
                &debug_session_id,
                &mut observed_rounds,
            )) {
                Ok(result) => result,
                Err(e) => {
                    eprintln!("Error: {e:?}");
                    exit_with_run_end(&mut debug, "RunFailed", observed_rounds, 1, None);
                }
            };
            let binding = worktree_handle.get();
            if let Err(e) = rt.block_on(persist_single_turn(
                &mut wiring,
                &raw_task,
                config.provider.as_deref(),
                binding.as_ref(),
                Some(config.cwd.as_path()),
                &result,
            )) {
                eprintln!("Error: {e:?}");
                exit_with_run_end(
                    &mut debug,
                    "RunFailed",
                    result.rounds,
                    1,
                    Some(&result.usage),
                );
            }
            // 预算到点 ⇒ 非零退出（正常完成路径退出码不变）。
            let code = single_turn_exit_code(&result);
            exit_with_run_end(
                &mut debug,
                "RunFinished",
                result.rounds,
                code,
                Some(&result.usage),
            );
        }
        Mode::Interactive => {
            // TUI 模式下提示**不进 stderr**，改走 transcript（`Outbound::Output`）——
            // 起屏前写 stderr 的行会落在主屏上，退出 alt-screen 后成为残渣。
            run_interactive(
                rt,
                config,
                state_store,
                theme,
                agent,
                subagent,
                factory,
                hint,
                sessions_dir,
                resume_path,
                worktree_handle,
                shared_workspace,
                args.debug,
                resolved_log_dir.as_ref(),
                model_trace,
                tool_specs,
            )?;
        }
        // `main` 在 `parse_args` 之后立即打印并退出，不应到达此处。
        Mode::Help => unreachable!("Help 已由 main 提前处理，不应到达此处"),
        Mode::Version => unreachable!("Version 已由 main 提前处理，不应到达此处"),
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

    /// 进程内唯一临时目录（**原子序号 + `process::id()`**，与 `toolset.rs` 同规）：
    /// `SystemTime::as_nanos()` 在 macOS 只到微秒级，并行测试会撞名互删。
    fn unique_tmp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_sweep_{tag}_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `log_line` 只写**传入的**路径，绝不回头读 `YUSHAN_LOG_DIR`。
    ///
    /// 钉住的是并发错位：调用方对环境的独占只覆盖装配那一小段，写入往往发生在之后
    /// （回合末、后台回收、延迟唤醒）。若写入点自己 `getenv`，那时环境可能已被别的
    /// 线程改掉 ⇒ 本会话的诊断行落进别人的目录。本用例把环境指向 `bait`、把冻结路径
    /// 给 `frozen`，两个目录里应该只出现 `frozen` 那一行。
    ///
    /// 变异：`log_line` 改回 `logging::log(line)` ⇒ `bait` 多出一行，首条断言变红。
    #[test]
    fn log_line_writes_only_the_frozen_path() {
        let _guard = env_lock();
        let frozen = unique_tmp_dir("log_frozen");
        let bait = unique_tmp_dir("log_bait");
        let _env = EnvRestore::capture(&[crate::logging::LOG_DIR_ENV]);
        // SAFETY: 持有 env_lock。
        unsafe { std::env::set_var(crate::logging::LOG_DIR_ENV, &bait) };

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

    /// `log_line(None, ..)` 静默跳过：不从环境变量兜底（否则「不落诊断」这个
    /// 契约就无法表达，测试也就无法真正隔离日志）。
    ///
    /// 变异：`None` 分支改成 `logging::log(line)` ⇒ `None` 也写进 `YUSHAN_LOG_DIR`，变红。
    #[test]
    fn log_line_none_writes_nothing() {
        let _guard = env_lock();
        let bait = unique_tmp_dir("log_none");
        let _env = EnvRestore::capture(&[crate::logging::LOG_DIR_ENV]);
        // SAFETY: 持有 env_lock。
        unsafe { std::env::set_var(crate::logging::LOG_DIR_ENV, &bait) };

        log_line(None, "should-not-appear");

        let leaked = std::fs::read_to_string(bait.join("yushan.log")).unwrap_or_default();
        assert!(
            !leaked.contains("should-not-appear"),
            "`None` 表示不落诊断，不得回退到环境变量：{leaked}"
        );
        let _ = std::fs::remove_dir_all(&bait);
    }

    /// 在 `dir` 下写一个**超龄**（mtime = 8 天前）且名字**符合落盘命名形状**
    /// （`<slug>-<16hex>.md`）的文件，返回其路径。
    ///
    /// 名字直接调 `ys_tools_web::fetched_file_name`（落盘文件名的**唯一定义**），
    /// 不手抄形状 —— 否则 `sweep` 认不出它，测试会「因为文件本来就不会被删」而假绿。
    /// mtime 用 `File::set_modified`（Rust 1.75+ 稳定）显式拨到 8 天前，不依赖
    /// 文件系统时间戳精度或写入耗时，从而**确定性**地满足 `mtime < now - max_age`。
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

    /// 按**调用序**应答的模型替身。
    ///
    /// 主回合脚本（按**回合**分岔，不按调用序 —— 一个回合内会有多轮调用）：
    ///
    /// - **首回合**：第 1 轮写一份留 `pending` 的清单，第 2 轮收尾正文。
    ///   ⇒ 回合结束时清单有 open 项 ⇒ 判据放行。
    /// - **追问回合**：第 1 轮把该项标成 `completed`，第 2 轮收尾正文。
    ///   ⇒ 清单清空且 `revision > 0` ⇒ `AllDone` 收场，不多跑一轮。
    ///
    /// 回合分岔依据：追问输入是 `Role::Harness`（清单注入），它总是会话最后一条。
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

    /// 压缩 / 截断边界事件必须落成独立记录；普通逐轮事件不得被这条路径重复记录。
    ///
    /// 变异：把 `estimated_delta` 改成 `before + after` ⇒ 第一条断言红；
    /// 让 `_ => None` 改成任意事件都产记录 ⇒ 最后一条断言红。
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

    /// **U9**：`message_bytes` 对 `Image` 块计**路径长度**，不读图。
    ///
    /// 它服务的是 `turn_start.input_bytes`（回合输入规模的观测值），不是 token 估算 ——
    /// 图片的真实开销由 `ys_loop::token` 的固定估算承担。故这里只需要「图片块不再计 0」：
    /// 一个 0 字节的图片块会让这场回合看起来比实际更小。
    ///
    /// **变异**：把 `Image` 臂删回 `_ => 0` ⇒ 第一个断言变红。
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

    /// 记录每次 `write` 调用的 writer，用于断言「分次写出」而非「缓冲后一次写出」。
    ///
    /// `flush` 不计入 `write_calls`（`consume_events` 每事件后都会 flush，
    /// 若计入则无法区分写出次数与冲刷次数）。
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
                worktree: None,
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
                worktree: None,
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
                worktree: None,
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

    /// 回归护栏：`--help` 只在**首个参数位置**判定模式 flag —— 模式 flag 之后它是任务文本的
    /// 一部分（与 `--stats` 同一套剥离规则，只认紧邻 flag 区）。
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
        // worktree 子命令不认 help：`--help` 是以 `-` 开头的名参 ⇒ 既有校验报错
        assert!(parse_args(&s(&["worktree", "--help"])).is_err());
        // 首部 flag 区之后才出现 help ⇒ 仍按首 token 之前的 flag 语义解析
        assert_eq!(
            parse_args(&s(&["--debug", "--help"])).unwrap().mode,
            Mode::Help
        );
    }

    /// T3：`--version` 只在**首个位置**成立，且无 `-V` 别名。
    ///
    /// 跟在 `-p` 之后时它是任务文本（与 `--help` / `--stats` 同一套剥离规则）。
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

    /// T4：`--` 终止 flag 剥离且自身不进任务文本。
    ///
    /// `--stats` 出现在 `--` 之后 ⇒ 不剥离（stats 保持 false）、逐字进任务文本。
    /// 变异：删掉 `split_leading_flags` 里的 `"--"` 分支 ⇒ `--stats` 被当成 flag 吃掉，
    /// 本用例变红。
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

    /// T6：`--` 只终止剥离，已有 flag 区语义不变 —— `--resume <id>` 仍取到 id，
    /// `--` 之后的任务文本仍逐字保留。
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
            "ys-coding-agent",
            "-p <任务>",
            "--json <任务>",
            "--resume [<id>]",
            "--debug",
            "--stats",
            "--version",
            "--              终止 flag 解析",
            "create",
            "attach",
            "list",
            "remove",
        ] {
            assert!(text.contains(needle), "缺 {needle:?}：\n{text}");
        }
    }

    /// 帮助文案：15 个 `YUSHAN_*` 环境变量名 + 另外两个目录覆盖。
    #[test]
    fn help_text_lists_env_vars() {
        let text = help::help_text();
        for var in [
            "YUSHAN_API_BASE",
            "YUSHAN_API_KEY",
            "YUSHAN_MODEL",
            "YUSHAN_REASONING_EFFORT",
            "YUSHAN_CHANNEL_CAPACITY",
            "YUSHAN_SESSIONS_DIR",
            "YUSHAN_LOG_DIR",
            "YUSHAN_DEBUG",
            "YUSHAN_DEBUG_ARGS",
            "YUSHAN_SEARCH_SEARXNG_URL",
            "YUSHAN_SEARCH_DEEPSEEK_KEY",
            "YUSHAN_SEARCH_TAVILY_KEY",
            "YUSHAN_SEARCH_BOCHA_KEY",
            "YUSHAN_SEARCH_FIRECRAWL_KEY",
            "YUSHAN_FETCHED_DIR",
            "YUSHAN_SUBAGENTS_DIR",
            "YUSHAN_WORKTREES_DIR",
        ] {
            assert!(text.contains(var), "缺环境变量 {var}：\n{text}");
        }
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
                worktree: None,
            }
        );
        assert_eq!(
            parse_args(&s(&["--json", "--stats", "do", "x"])).unwrap(),
            Args {
                mode: Mode::Json("do x".into()),
                stats: true,
                debug: false,
                resume: Resume::New,
                worktree: None,
            }
        );
    }

    /// `--stats` 只认「模式 flag 之后、任务文本之前」：任务文本一旦开始（含
    /// 首参数被 `--stats` 后仍有文本），后续 `--stats` 就是文本的一部分。
    #[test]
    fn parse_stats_after_task_text_is_verbatim() {
        assert_eq!(
            parse_args(&s(&["-p", "hi", "--stats"])).unwrap(),
            Args {
                mode: Mode::Print("hi --stats".into()),
                stats: false,
                debug: false,
                resume: Resume::New,
                worktree: None,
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
                worktree: None,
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

    /// **解析矩阵**：三模式 × `--resume [<id>]` / `--stats`，含**两种 flag 顺序**；
    /// 任务文本逐字保留；未知 flag 与旧 `=` 形态都报错。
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
                worktree: None,
            }
        );
        assert_eq!(
            parse_args(&s(&["--resume", "abc"])).unwrap(),
            Args {
                mode: Mode::Interactive,
                stats: false,
                debug: false,
                resume: Resume::Id("abc".into()),
                worktree: None,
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
                worktree: None,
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
                worktree: None,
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
                worktree: None,
            }
        );
        assert_eq!(
            parse_args(&s(&["-p", "--resume", "solo"])).unwrap(),
            Args {
                mode: Mode::Print("solo".into()),
                stats: false,
                debug: false,
                resume: Resume::Pick,
                worktree: None,
            }
        );

        // flag 区之后：任务文本逐字保留（`--resume` 落进文本就不再是 flag）。
        assert_eq!(
            parse_args(&s(&["-p", "hi", "--resume=x"])).unwrap(),
            Args {
                mode: Mode::Print("hi --resume=x".into()),
                stats: false,
                debug: false,
                resume: Resume::New,
                worktree: None,
            }
        );

        // 拼错的 flag 仍报错。
        assert!(parse_args(&s(&["--nope"])).is_err());
        assert!(parse_args(&s(&["--resum=x"])).is_err());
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
                worktree: Some(WorktreeCmd::Create(Some("x".into()))),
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
            Some(WorktreeCmd::Remove("y".into()))
        );
        assert!(parse_args(&s(&["worktree", "explode"])).is_err());
        assert!(parse_args(&s(&["worktree"])).is_err());
        assert!(parse_args(&s(&["worktree", "remove"])).is_err());
        assert!(parse_args(&s(&["worktree", "list", "extra"])).is_err());
    }

    /// `worktree create` 与 `attach` 同形：名参可选，且**首 token 是 flag 即视为无名**
    /// ——`create -p "任务"` 是「自动命名 + 单次回合」，不会建一棵名为 `-p` 的树。
    ///
    /// 变异：把 `parse_worktree_binding` 的 `starts_with('-')` 守卫删掉 ⇒ `create -p`
    /// 变 `Create(Some("-p"))` ⇒ 本测试红。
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
                worktree: Some(WorktreeCmd::Attach(Some("feat".into()))),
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

    /// `worktree` 的 `-p` / `--json` 与顶层共用 `split_leading_flags` ⇒ `--` 语义自动一致。
    ///
    /// 守的是「**只有一份** flag 剥离循环」：若将来给 `parse_mode_tail` 单开一份剥离循环，
    /// 下面的两条会变成「`--stats` 被吃掉、stats 为 true」 ⇒ 本用例变红。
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

    /// `worktree` 的**名字参数**位置不受 `--` 影响：`--` 只在 `-p` / `--json` 的 flag 区生效。
    ///
    /// `worktree create -- x` 的 `--` 是名参位置的首 token（以 `-` 开头 ⇒ 视为无名），
    /// 随后落进 `parse_mode_tail` 的未知参数臂 ⇒ 报错。
    #[test]
    fn worktree_name_position_rejects_double_dash() {
        assert!(parse_args(&s(&["worktree", "create", "--", "x"])).is_err());
        assert!(parse_args(&s(&["worktree", "attach", "--", "x"])).is_err());
    }

    /// N11 回归：**非 flag 首 token 的既有静默 Interactive 行为不变**。
    #[test]
    fn parse_non_flag_token_still_interactive() {
        assert_eq!(parse_args(&s(&["whatever"])).unwrap(), new_interactive());
    }

    /// 6. `write_json_envelope`：合法 JSON、含 `event` 字段、以 `\n` 结尾；
    ///    连续两条 → 两行。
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

    /// 8. **防死锁关键测试**：终局事件到达即返回，**不**等信道关闭。
    ///    sender 保持不 drop —— 若实现退化为「等 rx.recv() 返回 None」，此测试会超时。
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

    /// 9. **M2 并发死锁回归**：小容量（2）下 `run_turn` 与 `consume_events`
    ///    并发执行，MockModel 产出的事件数 > 容量。
    ///
    ///    旧实现下 run_turn 内的自由函数先走同步快路径，不 yield；
    ///    终局事件被缓冲进 overflow 后无人冲刷 → consume 永不返回 → join 挂起。
    ///    修复后（自由函数总走慢路径）应在超时内完成且收到 RunFinished。
    ///
    ///    驱动走**生产路径** [`run_single_turn`]（`begin_turn(1)` + `run_turn`）。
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
                        #[cfg(unix)]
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

    /// 9b. **多回合不死锁**：小容量（2）下 `run_print_mode` 连跑**两个**回合，
    ///     两回合的事件都超过容量。
    ///
    /// 这是 `rx` 从按值改成 `&mut` 的**唯一理由** —— 第 9 号用例是单回合的，
    /// 覆盖不到「第二个回合的 `join!` 还能不能拿到 `rx`」，也覆盖不到
    /// 「第一回合的终局事件与第二回合的开场事件在同一条信道里串行消费」。
    ///
    /// 驱动走**生产路径** [`run_print_mode`]（不是手搭 `join!`）：只有走它才能
    /// 同时钉住「`advance` 真的让循环进第二轮」与「第二轮的消费不挂死」。
    ///
    /// 模型替身按**调用序**应答：第 1 次写清单（一项 `pending`），第 2 次收尾正文。
    /// ⇒ 首回合结束时有 open 项 ⇒ `decide` 判据 5 放行 ⇒ 第二个回合必然发生。
    #[tokio::test]
    async fn print_mode_two_turns_do_not_deadlock_at_small_capacity() {
        let model = ScriptedModel::default();
        let main_calls = model.main_calls.clone();

        // 清单真值：纯内存（与 `-p` 生产路径的 `TodoStore::open(None)` 同形）。
        let todo_store = ys_tools_todo::TodoStore::open(None);
        let memory_store = ys_tools_memory::MemoryStore::open(&[]);

        // 容量 2：单个回合的事件数（RoundStarted / ToolCall / ToolResult /
        // ModelTextDelta / RoundFinished / RunFinished）远超它 ⇒ 两回合都必须
        // 依赖「消费与跑回合并发」才不挂死。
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
        // 诊断日志钉在临时目录：`Config::from_env` 会按开发机的 `$HOME`
        // 解出真实 `yushan.log`，不改就会把本用例的逐轮读数写进开发者日志。
        let log_dir = unique_tmp_dir("print_two_turns");
        // `from_env` 会 `getenv` 凭证 key，须与并发改写 env 的测试串行。
        // 追问开关默认**关** ⇒ 本用例的第二回合只可能来自清单判据。
        let config = {
            let _guard = crate::test_env::env_lock();
            let mut c = config::Config::from_env().unwrap();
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

        // 两个回合确实都跑了：主模型共 4 次调用 = **两回合 × 每回合 2 轮**
        // （写清单 + 收尾正文）。只跑一回合会是 2 次 —— 这个差值就是「循环真的进了第二轮」的证据。
        assert_eq!(
            main_calls.load(Ordering::SeqCst),
            4,
            "首回合留 open 项 ⇒ 必须再跑一个追问回合（2 回合 × 2 轮）"
        );
        // 首回合 1 轮已经写完清单（有 open 项 ⇒ 放行）；追问回合在第 1 轮里就把项标成
        // completed ⇒ 清单清空 ⇒ 判据 `AllDone` 收场，也不再多跑一轮。故两回合合计 2 轮。
        assert_eq!(observed_rounds, 2, "两回合各一轮");
        // 两回合各有一轮 `RoundStarted` ⇒ `Envelope.turn` 必须区分它们。
        // 这由 `run_print_mode` 的 `turn` 递增保证（每轮传给 `begin_turn`）。
        assert!(
            !todo_store.has_open_items(),
            "第二回合应把清单核完（AllDone 收场，而不是撞上限）"
        );
    }

    /// **`-p` / `--json` 不看 `used`**：追问回合计数再大也走清单判据。
    ///
    /// 两条入口的 `advance_after_turn` 都把 `goal` 传 `None` ⇒ 永不 `FinalReport`
    /// （D-K：不给一次性模式设目标上限）。本用例从 `main.rs` 这一侧锁定它：
    /// 同一个函数、同一个 `used = 999` 的 `AdvanceState`，结论只随**清单**变。
    ///
    /// 变异：在 [`advance_after_turn`] 里加 `if state.used >= N { return
    /// Advance::Stop(..) }`（或把 `used` 当上限传给 `advance`）⇒ 第一段从
    /// `Push` 变成 `Stop`，本用例变红。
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

        // 判据不需要模型，也不需要事件；`wiring` 只是函数签名的一部分。
        // `rx` 绑在名字上（不是 `_`）⇒ 活到用例结束，sink 不会因消费者消失而失配。
        let (sink, _rx) =
            ChannelSink::new(MIN_CHANNEL_CAPACITY, LifecyclePolicy::StopWhenConsumerGone);
        let mut wiring = Wiring::ephemeral(None, Box::new(sink));
        // 一个「已经跑了 999 个追问回合」的推进状态。
        let mut state = crate::turn_advance::AdvanceState::new();
        state.used = 999;
        // 收场形态可续；追问开关关 + HEAD 未变 ⇒ `Stop`/`FinalReport` 只可能
        // 来自目标预算，而目标面是 `None`。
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
        )
        .await;
        assert!(
            matches!(step, crate::turn_advance::Advance::Push),
            "`used = 999` 不得止住 `-p`：有 open 项就继续推，实际 {step:?}"
        );

        // 清单清空 ⇒ 同一条路径改成按清单收场（`AllDone`，不是 `FinalReport`）：
        // `used` 再大也只影响诊断读数。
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

    /// worker 线程数：默认取 `min(核数, 上限)`，env 可覆盖但被 clamp 到 `[1, 上限]`。
    ///
    /// 变异：去掉 `.clamp(1, MAX_WORKER_THREADS)` ⇒ 「放大请求」与「0」两段变红。
    ///
    /// **为什么这是必测项**：worker 数是**内存账**（每线程一份栈 + 一份 arena），
    /// 写错的后果是「32 核机器默默多花 1 MB 且无人发现」—— 没有任何行为会报错。
    #[test]
    fn worker_threads_defaults_to_available_and_clamps_override() {
        let _guard = crate::test_env::env_lock();
        let _env = crate::test_env::EnvRestore::capture(&[WORKER_THREADS_ENV]);
        let available = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        // 未设 env ⇒ `min(核数, 上限)`。
        unsafe { std::env::remove_var(WORKER_THREADS_ENV) };
        assert_eq!(worker_threads(), available.min(MAX_WORKER_THREADS));

        // 未超上限的显式值原样采用（本机核数很多时也要能压到 4）。
        unsafe { std::env::set_var(WORKER_THREADS_ENV, "4") };
        assert_eq!(worker_threads(), 4);

        // 超过上限 ⇒ clamp（**不得**放大）。
        unsafe { std::env::set_var(WORKER_THREADS_ENV, "64") };
        assert_eq!(worker_threads(), MAX_WORKER_THREADS);

        // 0 / 非数字 ⇒ 回落默认，而不是 panic 或起 0 个线程（`Builder` 会 assert）。
        unsafe { std::env::set_var(WORKER_THREADS_ENV, "0") };
        assert_eq!(worker_threads(), available.min(MAX_WORKER_THREADS));
        unsafe { std::env::set_var(WORKER_THREADS_ENV, "not-a-number") };
        assert_eq!(worker_threads(), available.min(MAX_WORKER_THREADS));
    }

    /// 12. **-p 按序拼接（整回合缓冲后一次写出）**：多个 `ModelTextDelta` 必须**按序**拼接到
    ///     写出目标；非文本事件（`UserMessage` / `ToolCall`）不产出；终局事件（`RunFinished`）
    ///     触发写出并**正常返回**（不依赖 sender drop）。拼接结果恰为 `"Hello world"` ——
    ///     锁定「无丢字、无重复、无多余换行」。
    ///
    ///     **缓冲语义单独锁定**：正文只在 `RunFinished` 时写出一次（`write_calls == 1`）。
    ///     逐 delta 直写会让被作废的尝试（`ModelStreamDiscarded` 后重发）在屏上留下两份；
    ///     **变异**：改回「每个 delta 写一次」⇒ 本断言变红。
    ///
    ///     说明：模型适配器已接通流式（`stream: true`），生产中一次响应会发多个
    ///     delta，本路径即为其真实消费路径；本测试**手工投递多个 delta** 锁定顺序。
    ///     消费走**生产路径** `consume_print_events`（内部即 `consume_events` + [`PrintBuffer`]），
    ///     未重写逻辑。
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

    /// 信道**提前关闭**（未发终局事件）不得静默丢弃已生成的正文，也不得报成功。
    ///
    /// 整回合缓冲把写盘时机推到了 `RunFinished` —— 一旦上游 sender 先消失，那段正文就
    /// 再没机会写出。此时底线是「写出已累计的部分 + 报错」，而不是空 stdout 且退出码为 0。
    ///
    /// **变异**：恢复「信道关闭即 `Ok`」⇒ 本用例的 `is_err` 与正文断言全变红。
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

    /// `-p` 的「作废后重放」：本轮流式增量作废时，已累计的正文必须丢掉，只写重放后的那一份。
    ///
    /// 两条序列各自钉一个出口：
    ///  1. `[delta("工"), delta("作"), RunFailed]` ⇒ 零输出且 `printed_any == false`
    ///     （失败回合的正文不得外泄，调用方也不会多补一个换行）；
    ///  2. `[delta("工"), ModelStreamDiscarded, delta("完成"), RunFinished]` ⇒ 恰好 `"完成"`
    ///     （作废前的那半句不得残留在输出里）。
    ///
    /// **变异**：`RunFailed` 也写出缓冲 ⇒ 第 1 条变红；不清缓冲 ⇒ 第 2 条得到 `"工完成"`
    /// （屏上就是两份）；把 `printed_any` 改成「收到过 delta 即为真」⇒ 第 1 条变红。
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

    /// 一次性入口的**回合边界记忆注入**：索引非空 ⇒ 推一条 `Role::Harness` 消息；
    /// 历史里已有同一份块 ⇒ 不再推第二份。
    ///
    /// 这是 `-p` / `--json` 与 TUI 共用判据的那个薄包装 —— 三个入口看得到同一份上下文。
    ///
    /// 变异：把 `should_inject` 删掉（无条件 push）⇒ 第二次调用后历史里两份块 ⇒ 红。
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

    /// 13. **一次性模式的回合号**：`-p`/`--json` 走 [`run_single_turn`]
    ///     （`begin_turn(1)` + `run_turn`），信道上所有 `Envelope.turn` 从 **1** 起。
    ///
    ///     `Inbox`/`Agent::run` 已删：不再有逐回合递增，一次运行恒为 turn 1。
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
                    #[cfg(unix)]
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

    /// 测试模型：每次 `complete` 先停留 [`SlowToolCallModel::DELAY`]，再返回一个
    /// **不存在**的 tool call。
    ///
    /// 停留让 wall-clock 计时器得以在回合**进行中**到点；返回 tool call（而非纯文本）
    /// 让回合跨过一个轮边界，`BasicLoop` 的 abort 探针得以命中计时器 push 的 `Abort`。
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

    /// 13b. **一次性模式的 wall-clock 预算**（`-p` / `--json` 的兜底）：预算到点 ⇒
    ///      回合以 `Cancelled` 收场。
    ///
    /// 预算时长来自 `config.json` 的 `max_turn_duration_secs`（经 `load_user_config`
    /// 加载）。先钉住「取到的正是写入的 `1s`」——与配置值绑定，**不是**写死的常量；
    /// 再断言回合终局。变异：把 `config.max_turn_duration()` 换成写死的 48h 默认值 ⇒
    /// 计时器不会在用例内到点，回合跑满 `max_rounds` 以 `MaxRounds` 收场 ⇒ 本用例变红。
    ///
    /// `max_rounds = 2` 给「无计时器」的情形一个**有界**收场（`MaxRounds`），使误删
    /// 计时器表现为干净的断言失败，而非无限挂起。
    ///
    /// **说明**：到点的说明行走 **stderr**（stdout 承载模型增量 / JSON 流，必须干净），
    /// 进程内无法可靠捕获 ⇒ 说明行的存在性留给进程级 T10 用例；本用例只钉住用户可观察
    /// 的终局 `Cancelled`。
    #[tokio::test]
    async fn budget_exhaustion_cancels_single_turn() {
        // `Config::from_env` 会 `getenv` 凭证 key，须与并发改写 env 的测试串行。
        let mut config = {
            let _guard = crate::test_env::env_lock();
            config::Config::from_env().unwrap()
        };

        let dir = unique_tmp_dir("budget_cancel");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"max_turn_duration_secs": 1}"#).unwrap();
        config.load_user_config(&path);
        // 不写死时长：断言取到的正是配置里写的 1s（与写入值绑定）。
        assert_eq!(
            config.max_turn_duration(),
            Duration::from_secs(1),
            "预算时长必须来自 config.json（max_turn_duration_secs）"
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
                        #[cfg(unix)]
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

    /// 13c. **退出码三档**（`-p` / `--json` 的退出契约，ADR-001 决策 3）。
    ///
    /// 钉住退出码**判定**：`Cancelled` / `NoOutput` ⇒ `75`（可重试）、`Failed` ⇒ `1`
    /// （不可重试）、其余 ⇒ `0`。进程退出原语本身只能在进程级验证，但「按什么退出」
    /// 由 [`single_turn_exit_code`] 决定，故此处直接覆盖：变异「`Cancelled` 与 `Failed`
    /// 同码」会让第一条断言变红。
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
        // 变异：把 `StopReason::NoOutput` 从 75 档摘掉 ⇒ 本断言变红。
        assert_eq!(
            single_turn_exit_code(&no_output),
            75,
            "空产出（NoOutput）应报可重试档 75"
        );
        // 故障不可重试，必须与 75 区分。
        // 变异：把 `StopReason::Failed` 并进 75 档 ⇒ 本断言变红。
        assert_eq!(
            single_turn_exit_code(&failed),
            1,
            "故障（Failed）须报不可重试档 1"
        );
    }

    /// 13d. **`--json` 首行是会话记录**（ADR-001 决策 1）：`ensure_configured` 之后
    /// 先于任何 `Envelope` 写一行 `{"type":"session","id":…}`，id 非空且取文件名 stem。
    ///
    /// 变异：把输出挪到 `ensure_configured` 之前 ⇒ 无配置早退那条用例变红；
    /// 把 `emit_session_line` 挪进共用的 `consume_events` ⇒ `-p` 污染用例变红。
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

    /// 14. **`sessions_dir` 回归（S11b）**：无 `HOME` / `USERPROFILE` 且
    ///     `YUSHAN_SESSIONS_DIR` 未设时，降级路径**必须是绝对路径**。
    ///
    ///     改前的 bug：回退到 `PathBuf::from(".yushan/sessions")` —— **相对路径**，
    ///     会解析到 CWD，而 coding agent 的 CWD **就是用户仓库** → 会话文件落进
    ///     用户的 git 工作区（`.gitignore` 有 `tmp/` 时连 `git status` 都看不见）。
    ///
    ///     ⚠️ 必须同时摘掉 `HOME` **与** `USERPROFILE`：任一个存在都会走主目录档，
    ///     那档本身就含 `.yushan/sessions`（但那是**绝对**路径，是合法结果），
    ///     从而让本用例的「不含相对形态」断言失去意义。
    ///
    ///     变异：把回退改回 `PathBuf::from(".yushan/sessions")` → 本用例变红
    ///     （`is_absolute()` 与「不含 `.yushan/sessions`」两条同时失败）。
    #[test]
    fn sessions_dir_fallback_is_absolute_when_home_missing() {
        let _guard = env_lock();
        let _env = EnvRestore::capture(&["HOME", "USERPROFILE", "YUSHAN_SESSIONS_DIR"]);
        // SAFETY: 调用方持有 env_lock，独占这几个 key 的修改。
        unsafe {
            std::env::remove_var("HOME");
            std::env::remove_var("USERPROFILE");
            std::env::remove_var("YUSHAN_SESSIONS_DIR");
        }

        let dir = sessions_dir();
        assert!(
            dir.is_absolute(),
            "无主目录时的降级必须是绝对路径（相对路径会落进用户仓库）；got = {}",
            dir.display()
        );
        assert!(
            !dir.to_string_lossy().contains(".yushan/sessions"),
            "降级不得退化成相对形态 .yushan/sessions；got = {}",
            dir.display()
        );
        assert!(
            dir.to_string_lossy().contains("yushan-sessions-"),
            "降级应是 <temp_dir>/yushan-sessions-<pid>；got = {}",
            dir.display()
        );

        // 主目录存在时仍走主目录档（绝对路径）——确认改动没有把正常路径也换掉。
        // SAFETY: 同上，仍持锁。
        unsafe {
            std::env::set_var("HOME", "/tmp/yushan-home-probe");
        }
        let with_home = sessions_dir();
        assert_eq!(
            with_home,
            PathBuf::from("/tmp/yushan-home-probe/.yushan/sessions"),
            "有 HOME 时应走主目录档"
        );
    }

    /// 15. **`sweep_fetched` 的档位 guard**：只清 `Primary`，`Override` 档**只写不删**。
    ///
    ///     两个临时目录扮演两档，各放一个**超龄且命名形状正确**的文件：
    ///     - `Override` → 文件**必须仍在**（用户点名的目录，清理即越界）；
    ///     - `Primary`  → 文件**必须被删**。
    ///
    ///     第二条是第一条的**对照**：它证明这个探针**能**删（命名形状、mtime、
    ///     目录参数都对得上），否则「Override 文件仍在」可能只是因为**什么都没删**，
    ///     变成一条恒真的空断言。
    ///
    ///     变异：删掉 `sweep_fetched` 里 `if !fetched.is_cleanable() { return; }`
    ///     这段 guard → `Override` 文件被删 → 本用例第一条断言变红。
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
            "Override 档（$YUSHAN_FETCHED_DIR）只写不删 —— 用户点名的目录不得被清理；got = {}",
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

    /// 15b. **「未超龄」不删**：同一 `Primary` 档、同一命名形状，mtime = 现在 +
    ///      `max_age` = 7 天 → 文件必须**仍在**。
    ///
    ///      这是 15 的**阈值对照**：15 只证明「超龄会被删」，若实现把阈值判据写反
    ///      （`mtime >= cutoff` 写成恒真/恒假的另一侧），15 仍可能绿。本用例把
    ///      `mtime > cutoff` 这一侧钉住。
    ///
    ///      变异：`store.rs::sweep` 的 `if mtime >= cutoff { continue; }` 改成
    ///      `if mtime <= cutoff { continue; }` → 本用例变红（刚写的文件被删）。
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

    /// 16. **`build_agent` 必须把 `limits` 真的挂到 agent 上**（U6b 根因回归）。
    ///
    ///     改前 `build_agent` 从不调 `.limits()` ⇒ `AgentBuilder` 落回
    ///     `RunLimits::default()` ⇒ `context_window` 恒为 128_000 —— 这就是
    ///     「1M 模型在 11 万 token 就被压缩」的根因（压缩阈值按错误的窗口算）。
    ///
    ///     变异：删掉 `build_agent` 里的 `.limits(limits)` → 断言变红
    ///     （`262_144 != 1_000_000`）。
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

    /// **`resolve_limits` 必须真的从 `Config` 取值**（U6b 装配回归）。
    ///
    /// [`build_agent_applies_context_window_from_limits`] 钉住的是「**传入的 limits**
    /// 会生效」；但「**从 config 取出来再传进去**」那一步原先在 `main()` 里，
    /// 测试够不着 —— 若有人把它误写成 `RunLimits::default()`，那条测试照样全绿，
    /// 而本刀修的 bug（1M 模型按 128k 压缩）会**悄悄复活**。本用例直接调
    /// [`resolve_limits`]，把装配这一步钉住。
    ///
    /// 断言**刻意选与默认值不同的数**：窗口 `262_144 ≠ 1_000_000`、触发比例
    /// `0.5 ≠ 0.85`（`CompactPolicy::default`）。若取默认值，两个值都能区分开，
    /// 断言不会恒真。
    ///
    /// 变异：把 `resolve_limits` 改成直接 `return RunLimits::default()` →
    /// 本用例变红（`context_window` 落回 1_000_000、`trigger_ratio` 落回 0.85）。
    #[test]
    fn resolve_limits_reads_window_and_policy_from_config() {
        // `Config::from_env` 会 `getenv` 四个凭证 key，而 `config.rs` 的用例正在
        // `env_lock` 下对这些 key 做 `set_var` / `remove_var` —— 二者跨线程并发即
        // 数据竞争（`set_var` 在 edition 2024 因此是 `unsafe`）。**只读也要持锁**，
        // 把本用例与那些改写串行化。
        let _guard = crate::test_env::env_lock();

        let dir = unique_tmp_dir("resolve_limits");
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{
                "context_window": { "resolve-limits-model": 262144 },
                "compaction": { "trigger_ratio": 0.5, "keep_ratio": 0.25 },
                "max_rounds": 42
            }"#,
        )
        .unwrap();

        // `model` 随即被覆盖，环境里的 `YUSHAN_MODEL` 影响不到本用例的断言；
        // 但 `from_env` 的 `getenv` 仍须与改写的测试串行（见函数开头的锁）。
        let mut config = config::Config::from_env().unwrap();
        config.model = "resolve-limits-model".into();
        config.load_user_config(&path);

        let limits = resolve_limits(&config);

        assert_eq!(
            limits.context_window, 200_000,
            "有效窗口 = min(声明 262144, 默认 cap 200000)"
        );
        assert_eq!(
            limits.context_window,
            config.effective_context_window(),
            "resolve_limits 必须走 effective 口径"
        );
        assert_ne!(
            limits.context_window,
            ys_component::RunLimits::default().context_window,
            "若等于默认 1_000_000，说明装配没引用 config"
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
            "max_rounds 必须来自 config（config.json 的显式值）"
        );
        assert_eq!(
            limits.max_rounds,
            config.max_rounds(),
            "resolve_limits 必须逐值取自 config.max_rounds()"
        );

        // 缺省回落：`config.json` 未给 `max_rounds` ⇒ `u32::MAX`（= 不设）。
        // 断言取与库默认（10）不同的值，避免「恰好等于保守默认」的恒真。
        let dir_default = unique_tmp_dir("resolve_limits_default");
        let path_default = dir_default.join("config.json");
        std::fs::write(
            &path_default,
            r#"{ "context_window": { "resolve-limits-model": 262144 } }"#,
        )
        .unwrap();
        let mut config_default = config::Config::from_env().unwrap();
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

    /// `stream_interrupt_retries` 可被 `config.json` 覆盖（`0` = 关闭）。
    ///
    /// 变异：把 `resolve_limits` 里的赋值删掉 / 写死成 `0` ⇒ 本用例变红。
    #[test]
    fn resolve_limits_reads_stream_interrupt_retries_from_config() {
        let _guard = crate::test_env::env_lock();

        for (raw, expect) in [("1", 1u32), ("0", 0), ("3", 3)] {
            let dir = unique_tmp_dir("resolve_limits_stream_retry");
            let path = dir.join("config.json");
            std::fs::write(&path, format!(r#"{{ "stream_interrupt_retries": {raw} }}"#)).unwrap();

            let mut config = config::Config::from_env().unwrap();
            config.model = "resolve-limits-model".into();
            config.load_user_config(&path);

            assert_eq!(
                resolve_limits(&config).stream_interrupt_retries,
                expect,
                "config.json 的显式值必须生效（raw = {raw}）"
            );

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// 主轮思考开关只认 `YUSHAN_MAIN_THINKING=off`，其余一律 `None`（不干预）。
    ///
    /// **默认 `None` 是承重默认**：没设 env 时主轮仍随 provider 默认思考，
    /// 既有消费者的行为逐字节不变。`on` 刻意**不是**一个有效值 —— provider 默认即开，
    /// 主动表达「开」只会给不认识该字段的端点添风险。
    ///
    /// 变异：把 `Ok("off") => Some(true)` 改成 `_ => Some(true)` ⇒ 第二条变红；
    /// 把默认改成 `Some(false)` ⇒ 第一条变红。
    #[test]
    fn resolve_limits_reads_main_thinking_env() {
        let _guard = crate::test_env::env_lock();
        let _env = EnvRestore::capture(&[config::MAIN_THINKING_ENV]);

        let mut config = config::Config::from_env().unwrap();
        config.model = "any-model".into();

        // 未设 ⇒ 不干预。
        // SAFETY: 持有 env_lock，独占该 key。
        unsafe { std::env::remove_var(config::MAIN_THINKING_ENV) };
        assert_eq!(
            resolve_limits(&config).main_disable_thinking,
            None,
            "未设 env 时必须是 None（既有行为逐字节不变）"
        );

        // `off` ⇒ 要求关闭。
        // SAFETY: 同上。
        unsafe { std::env::set_var(config::MAIN_THINKING_ENV, "off") };
        assert_eq!(
            resolve_limits(&config).main_disable_thinking,
            Some(true),
            "off 必须落成要求关闭"
        );

        // 其他值（含 `on`）⇒ 仍是不干预。
        for other in ["on", "high", "OFF ", ""] {
            // SAFETY: 同上。
            unsafe { std::env::set_var(config::MAIN_THINKING_ENV, other) };
            assert_eq!(
                resolve_limits(&config).main_disable_thinking,
                None,
                "{other:?} 不是有效值，必须保持不干预"
            );
        }
    }

    /// **N16**：`resolve_limits` 把回合级工具结果预算设为**有效窗口**的 1/4。
    ///
    /// 声明 262144 被默认 cap 200000 封顶 ⇒ 预算 50000（而非声明值的 65536）。
    /// 断言选与默认值不同的窗口，且预算非零（`0` 会关闭闸门）。
    ///
    /// 变异：把 `limits.max_turn_tool_result_tokens = config.effective_context_window() / 4;`
    /// 这行删掉 ⇒ 落回默认 `0` ⇒ 变红；改回声明窗口 ⇒ 65536 ⇒ 变红；把 `/ 4` 改成别的比例 ⇒ 变红。
    #[test]
    fn resolve_limits_sets_turn_budget_from_window() {
        let _guard = crate::test_env::env_lock();

        let dir = unique_tmp_dir("resolve_limits_budget");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{ "context_window": { "budget-model": 262144 } }"#).unwrap();
        let mut config = config::Config::from_env().unwrap();
        config.model = "budget-model".into();
        config.load_user_config(&path);

        let limits = resolve_limits(&config);
        assert_eq!(
            limits.context_window, 200_000,
            "前置：有效窗口被封到默认 cap"
        );
        assert_eq!(
            limits.max_turn_tool_result_tokens, 50_000,
            "回合级预算必须 == effective_context_window / 4"
        );
        assert_ne!(
            limits.max_turn_tool_result_tokens, 0,
            "预算不得为 0（0 = 关闭闸门）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A4 / A6 的应用默认值必须从 config 接进 `RunLimits`：缺省 12 / 60；
    /// 配置显式 `0` 时保持 0（关闭）。
    ///
    /// 变异：删掉 `resolve_limits` 里的两行赋值 ⇒ 落回库面默认 0 ⇒ 默认段变红；
    /// 把 config 的 0 覆盖成默认值 ⇒ 第二段变红。
    #[test]
    fn resolve_limits_sets_reminder_thresholds_from_config() {
        let _guard = crate::test_env::env_lock();

        let mut config = config::Config::from_env().unwrap();
        config.model = "reminder-model".into();
        let limits = resolve_limits(&config);
        assert_eq!(limits.batch_nudge_at_tool_calls, 12, "app 默认 A4 阈值");
        assert_eq!(limits.soft_round_advice_at, 60, "app 默认 A6 阈值");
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

        // 显式 0 ⇒ 关闭；不得被 app 默认 12 / 60 覆盖。
        let dir = unique_tmp_dir("resolve_limits_reminders_zero");
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{ "batch_nudge_at_tool_calls": 0, "soft_round_advice_at": 0 }"#,
        )
        .unwrap();
        let mut config = config::Config::from_env().unwrap();
        config.model = "reminder-model".into();
        config.load_user_config(&path);
        let limits = resolve_limits(&config);
        assert_eq!(limits.batch_nudge_at_tool_calls, 0, "0 = 关闭");
        assert_eq!(limits.soft_round_advice_at, 0, "0 = 关闭");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// D5：`run_start` 并列记录**声明窗口**与**有效窗口**，原字段名保持声明值。
    ///
    /// 变异：把 `context_window` 改成 effective（或删掉 `_effective`）⇒ 本条变红。
    #[test]
    fn run_start_records_declared_and_effective_context_window() {
        let _guard = crate::test_env::env_lock();
        let mut config = config::Config::from_env().unwrap();
        config.model = "MiniMax-M3".into(); // 内置表声明 1M

        let fields = run_start_fields(&config, None, &[]);
        assert_eq!(
            fields["limits"]["context_window"],
            json!(1_000_000),
            "原字段名保留声明值（既有日志消费方）"
        );
        assert_eq!(
            fields["limits"]["context_window_effective"],
            json!(200_000),
            "新增字段给出默认 cap 下的有效窗口"
        );
    }

    /// `-p` / `--json` 的读数行由消费者侧汇总，但**不出现**在任何输出通道上：
    /// stdout 承载结果、stderr 只在异常时说话，读数只落 debug。
    ///
    /// 变异：把读数行也写进 `w` ⇒ stdout 断言变红；`turn` 不取自入参 ⇒ 首段变红。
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

    /// 回合失败时 stderr **不写读数行**：一次性模式的调用方要的是结果与错误，
    /// 不是运行读数；读数只落 debug（`run_reading`）。
    ///
    /// 本用例驱动真实失败回合（`MockModel::push_error` ⇒ `RunFailed` +
    /// `run_single_turn` 返回 `Err`），再以 `Vec<u8>` 代 stderr 断言：stderr 为空、
    /// 暴露的是回合错误（调用方据此非零退出）。
    ///
    /// 变异：把读数行写回 stderr ⇒ stderr 断言变红。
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
                        #[cfg(unix)]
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

    /// 收尾的错误优先级与「消费异常要留一条」：
    /// 回合与消费都失败 ⇒ 暴露回合错误，但消费异常仍先落一行 stderr。
    ///
    /// 变异：把消费异常那一行移到 `result?` 之后 ⇒ stderr 变空、断言变红。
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
    ///
    /// 变异：无条件写一行 ⇒ 断言变红。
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
    ///
    /// 变异：`record_run_reading` 改用别的 `ev`（或不写）⇒ 本条变红。
    #[test]
    fn run_reading_debug_record_is_written_when_debug_enabled() {
        let dir = unique_tmp_dir("run_reading");
        let _guard = env_lock();
        let _env = EnvRestore::capture(&[crate::logging::LOG_DIR_ENV, debug_log::DEBUG_ENV]);
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var(crate::logging::LOG_DIR_ENV, &dir);
            std::env::set_var(debug_log::DEBUG_ENV, "1");
        }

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

    /// 生产 `run_reading` 记录必须**同时**带 `line` 与结构化数字字段 ——
    /// bench 的 N16 门禁直接读 `tpr_x100` / `input_med`，只写 `line` 会让它恒读假 0。
    ///
    /// 变异：`record_run_reading` 只写 `line` ⇒ 两个数字字段断言变红。
    #[test]
    fn run_reading_debug_record_carries_structured_fields() {
        let dir = unique_tmp_dir("run_reading_fields");
        let _guard = env_lock();
        let _env = EnvRestore::capture(&[crate::logging::LOG_DIR_ENV, debug_log::DEBUG_ENV]);
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var(crate::logging::LOG_DIR_ENV, &dir);
            std::env::set_var(debug_log::DEBUG_ENV, "1");
        }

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

    /// 推理强度只发给声明支持的 provider；配置存在也不能盲发给未知端点。
    ///
    /// 声明支持也不等于每个模型都发：GLM 要求 id 能解析出代际（fail-closed），且可用档位
    /// 随代际收缩（`glm-5.3` 只收 `low|high|max`，`glm-5.2` 自行映射，`< (5,2)` 原样透传）。
    /// 故这里同时钉住**能力位**与**模型级方言**两条门。
    ///
    /// 变异：去掉 compat 守卫 ⇒ `standard` 断言从 `None` 变成 `Some("high")`；
    /// 把 `Glm` 方言误用到所有 provider ⇒ `opencode_go` 的 `xhigh` 锚点变成 `max`；
    /// 把 `< (5,2)` 分支的 `off` 映射去掉 ⇒ `glm-5` 的 `off` 锚点变成 `Some("off")`。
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

    /// `run_start` 的 `gen_ai.request.reasoning_effort` 记录的是 **wire 值**：
    /// 模型级门控与方言折叠**之后**的结果，而不是原始配置值。
    ///
    /// 变异：把这段改回只看 provider 能力位（`supports_reasoning_effort`）⇒
    /// `glm-5.3` 从 `max` 变成 `xhigh`（折叠丢了）；把模型级门控改成只看代际 `≥ (5,2)`
    /// ⇒ 无法解析 id 那条从 `null` 变成 `xhigh`（把不发的东西报成发了），两条断言均变红。
    #[test]
    fn run_start_records_wire_reasoning_effort() {
        let _guard = env_lock();
        let _env = EnvRestore::capture(&["YUSHAN_REASONING_EFFORT"]);
        // SAFETY: 持有 env_lock，独占该 key 的修改与恢复。
        unsafe { std::env::set_var("YUSHAN_REASONING_EFFORT", "xhigh") };

        let mut config = config::Config::from_env().unwrap();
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

    /// **两组默认常数不许漂移**（跨 crate 守卫）。
    ///
    /// 适配器侧 `RetryConfig::default()` / `TimeoutConfig::default()` 与 app 侧
    /// [`config::ModelRetryConfig::default`] / [`config::ModelTimeoutConfig::default`]
    /// 是同一组常数各写一份，本用例逐字段钉住相等。
    ///
    /// **两侧语义不对称**：生产路径的 model factory（本文件）**总是**显式调用
    /// `.with_retry(cfg.model_retry())` / `.with_timeouts(cfg.model_timeout())`，
    /// 故生效的是 **app 侧常量** —— 改 app 侧默认值有生产后果；改适配器侧的
    /// `RetryConfig::default()` / `TimeoutConfig::default()` 在生产行为上**惰性**
    /// （它们不在任何生产路径上），仅当将来撤掉显式注入、或出现别的直接消费者时
    /// 才显现。本用例的价值是把两组常数锁在一起，堵住「谁才是真源」的漂移。
    ///
    /// 变异：把 app 侧任一默认值改掉（如 `ModelRetryConfig::max_attempts` 5 → 4）⇒
    /// 本用例变红。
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

    // ───────────────────── skills 启动装配（T13） ─────────────────────

    /// **`fixed_prompt_tokens` 由 system prompt 与工具表派生**（设计 §选择理由 E）：
    /// 必须 > 0（工具表的 JSON spec 本身就占 token），且随 prompt 增长。
    ///
    /// 变异：把它写死成 `RunLimits::default()` 的 0（= 本刀修的那个盲区复活）⇒
    /// 第一条断言变红。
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

    /// **R5**：固定开销 ≥ 压缩触发点 ⇒ 必须有明确提示；差一个 token 就不提示。
    ///
    /// 两条对照（`fixed = trigger - 1` 与大窗口 + 9.6k 固定开销）是为了让「有提示」
    /// 不成为恒真断言 —— 一个永远返回 `Some` 的实现过不了后两条。
    ///
    /// 变异：把判据写成 `<`（方向倒转）⇒ 第一条断言变红。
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

    /// 启动期提示**合并成一条、绝不互相覆盖**（照 `toolset::merge_hints` 的立场：
    /// 五类来源彼此独立，丢任何一条用户就少了可操作信息）。
    ///
    /// 变异：把实现改成「后取者覆盖先取者」（只留一条）⇒ 各 `contains` 断言变红。
    #[test]
    fn startup_hints_merge_all_sources() {
        let merged = startup_hints(
            Some("tool-hint".into()),
            &["skill-diag-a".to_string(), "skill-diag-b".to_string()],
            Some("custom-note".into()),
            Some("fixed-note".into()),
            Some("memory-note".into()),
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
        assert!(startup_hints(None, &[], None, None, None).is_none());

        // **只有 skill 诊断**也要出（工具侧没有不能把 skill 侧吞掉）。
        assert_eq!(
            startup_hints(None, &["x".into()], None, None, None).as_deref(),
            Some("x")
        );

        // **只有记忆降级**也要出（别的源全空不能把它吞掉）。
        assert_eq!(
            startup_hints(None, &[], None, None, Some("mem".into())).as_deref(),
            Some("mem")
        );
    }

    /// 目录失败提示**前置且不覆盖**既有启动期提示。
    ///
    /// 变异：把 [`prepend_hint`] 的拼接顺序反过来 ⇒ 第二条断言变红。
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

    /// 退出提示行（[`session_exit_line`]）：会话文件已落盘 ⇒ `session: <id>`
    /// （id = 文件 stem）；未落盘 / 无路径 ⇒ `None`。
    ///
    /// 变异：去掉 `is_file` 守卫 ⇒ 惰性新会话也会打出一个 `--resume` 找不到的 id，
    /// 第一条与第三条断言变红。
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

    /// **非面向人的终端不吐收尾提示**（[`exit_line_for`] 的 `human_facing = false`）：
    /// 被程序调用时（管道 / 脚本）`-p` 的 stderr 必须全空，即便会话文件已落盘。
    ///
    /// 变异：把 `human_facing` 闸去掉（恒 `true`）⇒ 首条断言变红。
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

    /// 自定义 prompt 提示：**两个条件同时成立**才出（有自定义 SYSTEM.md 且发现了 skill）。
    ///
    /// 变异：去掉 `skill_count == 0` 的守卫 ⇒ 第二条断言变红（没 skill 还提示 skill
    /// 不可见，是纯粹的噪音）。
    #[test]
    fn custom_prompt_note_requires_both_conditions() {
        let _guard = env_lock();
        let _env = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        // SAFETY: 调用方持有 env_lock，独占这两个 key 的修改与恢复。
        unsafe {
            std::env::set_var("HOME", "/nonexistent-yushan-note-home");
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

    /// **`-p` / `--json` 的 task 也展开**（三模式行为一致）：命中已知 skill 时 task
    /// 被重写成带正文的信封；普通 task **逐字节不变**。
    ///
    /// 变异：把 `expand_task` 改成恒等（忘了接）⇒ 第一条断言变红。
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

    /// `finalize_turn_meta`：首行为 meta、title 折叠空白取展开前原文、provider/model
    /// 与 tokens 落盘、title 幂等；`workspace` 与 `cwd` 各存一份、互不覆盖。
    ///
    /// 变异：① 把 `if let Some(c) = cwd` 删掉 ⇒ `cwd` 从未落盘，首条断言变红；
    /// ② 去掉 `meta.cwd.is_none()` 守卫（改成无条件赋值）⇒ 第二次传 `/tmp/ys-cwd/B`
    /// 会把归属改写成 B，末条断言变红（会话会从 A 的 `/resume` 列表凭空漂到 B 的）。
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

        // 第二次：title 幂等，tokens / turns 刷新；workspace 传 `None`（共享工作区）
        // **不写**，故已落盘的记录**不得被清空**（与 provider/model 同语义）。
        // `cwd` 传**另一个目录**：这是方案 A 的核心 —— 归属目录写一次就不再变
        // （在 B 目录 `--resume` 一个在 A 创建的会话，归属仍是 A）。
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

    /// `finalize_turn_meta`：`provider` / `model` **仅 `Some` 时写** —— 后一次调用的
    /// `None` 不得清空前一次落盘的 provider / model（env 凭证路径下 D10 第 2 级恢复的
    /// 前提），而 tokens / turns 照常刷新。
    ///
    /// 变异：把 `if let Some` 改回无条件赋值 ⇒ 末两条 provider / model 断言变红
    /// （被清成 null，resume 再也恢复不出该会话的 model）。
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
            &stats,
        )
        .await
        .unwrap();
        assert_eq!(wiring.meta().unwrap().provider.as_deref(), Some("deepseek"));
        assert_eq!(wiring.meta().unwrap().model.as_deref(), Some("m1"));

        // 第二次：provider / model 为 `None`（env 凭证路径下 `config.provider` 恒为
        // `None`）—— 不得清空；tokens / turns 仍刷新。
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

    /// `finalize_turn_meta` 的 effort 三态：`Some(Some(..))` 写入、`Some(None)` 清除、
    /// 外层 `None` 不改动既有值。
    ///
    /// 变异：把 `if let Some(e) = effort` 改成无条件 `meta.effort = effort.unwrap_or(None)`
    /// ⇒ 第三条断言的「不写」部分变红（既有 High 被清成 None）。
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
            &stats,
        )
        .await
        .unwrap();
        assert_eq!(wiring.meta().unwrap().effort, None, "Some(None) 应清除");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 启动期档位恢复的三态：`meta = None` ⇒ 未设置；meta 未记录 ⇒ 未设置；
    /// meta 记录 `Some(High)` ⇒ 恢复为 `Some(High)`。
    ///
    /// 变异：函数体改成恒 `None` ⇒ 第三条断言变红；恒用 `meta.effort.unwrap_or(High)`
    /// ⇒ 前两条变红。
    #[test]
    fn restore_effort_from_meta_three_states() {
        let mut cfg = {
            let _guard = env_lock();
            config::Config::from_env().unwrap()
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

    /// `raw_and_expanded_task`（`-p` / `--json` 共用）：`expanded` 是带 `<skill …>`
    /// 信封的正文，`raw` 必须**等于展开前原文**且不含 `<skill` —— 它是
    /// [`finalize_turn_meta`] 的标题素材（C3），落盘标题里也不可能出现信封。
    ///
    /// 变异：把函数体里的 `raw` 改成 `expanded.clone()` ⇒ 第一条断言变红。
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

    /// `persist_single_turn`（`-p`/`--json` 收尾路径）：落盘首行为 meta，title 取
    /// **展开前**原文，model 来自接线器、tokens 来自 `RunResult.usage`。
    ///
    /// 变异：① 把 `run_print_mode` / `run_json_mode` 两处的 `Some(config.cwd.as_path())`
    /// 改成 `None`（照 `effort` 那样按模式置空）⇒ `cwd` 断言变红；
    /// ② 去掉 `meta.cwd.is_none()` 守卫 ⇒ 第二次以 C 收尾会把归属改写成 C，末条变红。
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

        // 第二次以**另一个目录**收尾（模拟在别的目录 `--resume` 同一会话）：
        // 归属目录不得被改写 —— 与 TUI 路径的守卫同源。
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

    // ───────────── 运行期 `/resume`：模型解析纯函数 + 启动期顺序（T10 / N4） ─────────────

    /// 造一份**未配置**（无 env 凭证）的 `Config`，auth 落临时目录。
    fn unconfigured_config(tag: &str) -> (config::Config, PathBuf) {
        let dir = unique_tmp_dir(tag);
        let mut cfg = config::Config::from_env().unwrap();
        cfg.api_base = None;
        cfg.api_key = None;
        cfg.provider = None;
        cfg.model = "cfg-default-model".into();
        cfg.registry.set_auth_override(dir.join("auth.json"));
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

    /// **T10 —— 四档优先级链**：env 完整凭证 > meta（provider 须 `auth_for` 命中）
    /// > state.json > 首个有凭证者；provider 无凭证时**降级而非失败**。
    ///
    /// 与 `apps/coding-agent/tests/session_cli.rs` 组 3 的五例同源（那里钉的是子进程
    /// 实发的 `"model"`）—— 本函数是它们的**纯函数版**。
    #[test]
    fn resolve_model_from_meta_follows_priority_chain() {
        let _guard = crate::test_env::env_lock();

        // ---- 档 1：env 完整凭证 ⇒ 原样取 cfg（即便 meta 指向别的 provider）。----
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
        assert_eq!(choice.model, "env-model", "env 凭证必须压过 meta");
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

        // ---- 档 3：state.json 的 last-active。----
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

    /// **N4（I10）—— 启动期出站顺序**：`--resume` 的回放（`SessionResumed`）必须排在
    /// 启动降级提示**之前** —— 反序会让回放触发的 UI 清屏把提示吃掉。
    ///
    /// 变异：把 `startup_outbound_sequence` 的两个 push 对调 ⇒ 本用例第一条断言变红。
    #[test]
    fn startup_outbound_sequence_puts_replay_before_hint() {
        let replay = Outbound::<CodingView>::SessionResumed {
            summary: ys_protocol::SessionSummary {
                id: "sess-1".into(),
                path: PathBuf::from("/tmp/sess-1.jsonl"),
                mtime: SystemTime::UNIX_EPOCH,
                title: "标题".into(),
            },
            thinking_visible: true,
            history: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text { text: "hi".into() }],
            }],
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

    /// `resume_replay` 的**构造本身**（区别于 `startup_outbound_sequence` 只管顺序）：
    /// 带 `--resume`（`resuming = true`）时**真的**从接线器已恢复的会话造出
    /// `SessionResumed` —— `history` 非空、`thinking_visible` 取自目标 meta；不带时
    /// 恒 `None`（不回放）。既有用例只喂**手工构造**的 replay，不证「带 `--resume`
    /// 时 replay 真的会被构造出来」。
    ///
    /// 变异：删掉 `if !resuming { return None; }` ⇒ 第二条断言变红；把 `history` 改成
    /// `Vec::new()` ⇒ 第一条的 `history.len()` 断言变红。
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

    /// **模型名没有内置默认值**：缺失时把目录第一条当起始模型 —— 并**同时**把目录
    /// 并入缓存，于是窗口解析的 ② 级（厂商自己在目录里报的 `context_window`）立刻生效。
    ///
    /// 变异：取 `models.last()`、或只写 `config.model` 而不 `apply_model_cache`
    /// ⇒ 下面两条断言分别变红。
    #[test]
    fn adopt_first_catalog_model_takes_first_and_seeds_catalog() {
        let _guard = crate::test_env::env_lock();
        let mut cfg = config::Config::from_env().unwrap();
        cfg.model = String::new();

        let models = vec![
            provider::ApiModel {
                id: "deepseek-flash".into(),
                owned_by: Some("deepseek".into()),
                name: None,
                context_window: Some(1_048_576),
            },
            provider::ApiModel {
                id: "deepseek-v4-pro".into(),
                owned_by: Some("deepseek".into()),
                name: None,
                context_window: Some(1_048_576),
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
        let mut cfg = config::Config::from_env().unwrap();
        cfg.model = String::new();

        assert!(adopt_first_catalog_model(&mut cfg, "https://x/v1", Vec::new()).is_err());
        assert!(cfg.model.is_empty(), "不得写入任何模型名");
        assert!(cfg.registry.models_for_base("https://x/v1").is_empty());
    }

    /// 启动期目录拉取失败：**交互式降级**（返回启动期提示、不写模型名），
    /// **一次性硬失败**（返回 `Err`）。
    ///
    /// 交互式降级是 `/login` / `/model` 唯一可达的前提 —— 若这里也 `Err`，提示里
    /// 建议的修复路径就被启动失败本身堵死了。
    ///
    /// 变异：把 `catalog_failure` 的 interactive 分支也改成 `Err` ⇒ 第一条
    /// `expect` 变红；把 else 分支改成 `Ok` ⇒ 第二条 `expect_err` 变红。
    #[test]
    fn startup_catalog_failure_degrades_only_in_interactive_mode() {
        let _guard = crate::test_env::env_lock();
        let mut cfg = config::Config::from_env().unwrap();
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
        assert!(
            err.contains("YUSHAN_MODEL"),
            "一次性模式的提示要可操作：{err}"
        );
        assert!(cfg.model.is_empty(), "失败路径同样不得写模型名");
    }

    /// 目录成功 ⇒ 采用第一条并返回 `None`（无诊断）；空目录 ⇒ 与拉不到同规，
    /// 交 [`catalog_failure`] 分流。
    #[test]
    fn startup_catalog_success_adopts_first_and_empty_catalog_degrades() {
        let _guard = crate::test_env::env_lock();
        let mut cfg = config::Config::from_env().unwrap();
        cfg.model.clear();

        let models = vec![provider::ApiModel {
            id: "first-model".into(),
            owned_by: None,
            name: None,
            context_window: None,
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

    /// 生产 model factory：**空模型名 ⇒ `None`**。
    ///
    /// 「只存了凭证、没有模型名」是 `/login` 拉不到目录后的合法持久化状态；它必须
    /// 表现为「未配置模型」（状态行 `(no model)`、发请求前被运行时拦下），而不是
    /// 一个模型名为空串的实例 —— 那只会把 400 留到第一次对话。
    ///
    /// 变异：删掉 `build_configured_model` 开头的 `cfg.model.is_empty()` 守卫
    /// ⇒ 第一条断言变红。
    #[test]
    fn configured_model_requires_non_empty_model_name() {
        let _guard = crate::test_env::env_lock();
        let mut cfg = config::Config::from_env().unwrap();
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

    // ───────────────────────── debug 接线（Task 14）─────────────────────────

    /// T1（负向验收）：debug 关时消费路径**零 `debug-*.jsonl`**，且 `yushan.log`
    /// 逐字节不变。
    ///
    /// 只喂「文本增量 + 终局事件」——没有 `RoundStarted`，故逐轮文本行也不会写
    /// `yushan.log`；这样「逐字节不变」检验的正是 debug 开关，而不是日志内容。
    ///
    /// 变异：把 `open_enabled` 的开关判断删掉（总是建 sink）⇒ 目录出现
    /// `debug-*.jsonl` ⇒ 第一条断言红。
    // 整段持有 `env_lock` 是测试隔离的要求；`#[tokio::test]` 是 current-thread
    // 运行时，guard 不会被跨线程发送（clippy 的通用提醒在此不适用）。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn debug_off_writes_no_file_and_leaves_existing_log_byte_identical() {
        let dir = unique_tmp_dir("debug_off");
        let log = dir.join("yushan.log");
        let original = b"pre-existing log line\n";
        std::fs::write(&log, original).unwrap();

        let _guard = env_lock();
        let _env = EnvRestore::capture(&[crate::logging::LOG_DIR_ENV, debug_log::DEBUG_ENV]);
        // SAFETY: 持有 env_lock，独占这两个变量。
        unsafe {
            std::env::set_var(crate::logging::LOG_DIR_ENV, &dir);
            std::env::set_var(debug_log::DEBUG_ENV, "0");
        }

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

    /// T2：`--json` 下的 `RoundUsage` 是**加法**事件 —— 每个模型轮恰好多一行；
    /// 删掉这些行后与不含 `RoundUsage` 的基线逐字节相同。
    ///
    /// 同时钉住 `RunFinished.usage` 的 `reasoning_tokens: None` **不出现**该键
    /// （`skip_serializing_if` 的承重契约）。
    ///
    /// 变异：在 `consume_events` 里过滤掉 `RoundUsage` ⇒ 「轮数 × 1 行」变红；
    /// 把 debug 记录也写进 stdout ⇒ 过滤后与基线不再逐字节相同。
    // 同 T1：整段持有 `env_lock`，current-thread 运行时不会发送该 guard。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn json_round_usage_is_additive_and_filtered_output_is_byte_identical() {
        let dir = unique_tmp_dir("debug_json_round_usage");
        let _guard = env_lock();
        let _env = EnvRestore::capture(&[crate::logging::LOG_DIR_ENV, debug_log::DEBUG_ENV]);
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var(crate::logging::LOG_DIR_ENV, &dir);
            std::env::set_var(debug_log::DEBUG_ENV, "0");
        }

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

    /// T6：`process` + `::` + `exit` 在 `main.rs` 里**恰好出现一次**，且位于
    /// [`exit_with_run_end`] 的函数体内（`exit_with_debug` 只是它的简化入口）。
    ///
    /// 断言用的 needle 在运行时拼接 —— 否则 `include_str!` 会把本测试自己的字面量
    /// 也算进去（永远 > 1）。
    ///
    /// 变异：把任意一处 `exit_with_debug` 改回裸退出原语 ⇒ 计数变 2 ⇒ 红。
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

    /// **退出路径断言**：后台命令的清理调用与裸退出原语**同在一个函数体内**、
    /// 且排在它**之前**；裸退出原语在全文件**仍只有一处**。
    ///
    /// 断言用的 needle 在运行时拼接 —— 否则 `include_str!` 会把本测试自己的字面量
    /// 也算进去（永远 > 1）。
    ///
    /// 变异：把清理调用移到 `exit_with_debug` **之后**（挪出退出函数体）⇒ 位置断言变红。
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

    /// 启动期清扫：只删**超龄**的输出文件；未超龄的必须留着
    /// （同机并行的另一个实例可能正在用它）。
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
    ///
    /// 变异：把 `RoundUsage` 加进 [`is_terminal`] ⇒ 消费循环在每轮 usage 后提前
    /// 退出 ⇒ 本用例红（T2 的「多一行」也会随之消失）。
    #[test]
    fn round_usage_is_not_terminal() {
        let event = AgentEvent::RoundUsage {
            purpose: ys_event::RoundPurpose::Turn,
            round: 1,
            usage: ys_core::Usage::default(),
        };
        assert!(!is_terminal(&event), "`RoundUsage` 不得被当作终局事件");
    }

    /// T5（部分）：`flush` 之后文件末尾是**完整 JSON 行**且以 `\n` 结尾。
    ///
    /// 进程被 kill 的场景按设计推迟到 P1。
    ///
    /// 变异：`record` 入队前不拼 `\n`（或 `flush` 跳过排空）⇒ 末行不完整 /
    /// 不以换行结尾 ⇒ 红。
    #[test]
    fn flush_leaves_complete_json_lines() {
        let dir = unique_tmp_dir("debug_flush");
        let _guard = env_lock();
        let _env = EnvRestore::capture(&[crate::logging::LOG_DIR_ENV, debug_log::DEBUG_ENV]);
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var(crate::logging::LOG_DIR_ENV, &dir);
            std::env::set_var(debug_log::DEBUG_ENV, "1");
        }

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

    /// `--debug` 的解析：模式 flag 之后的 flag 区、TUI 首部、顺序无关；
    /// **任务文本里出现的 `--debug` 不得被吃掉**（既有 `--stats` 语义）。
    ///
    /// 变异：把剥离条件从「仅 flag 区」改成「全文扫描」⇒ 任务文本断言红。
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

    /// 未设置 / 空串默认开启；`0/false/no/off` 一律关且优先于 `--debug`。
    ///
    /// 变异：把未设置 / 空串回落到 flag ⇒ 默认开断言红；
    /// 去掉 `debug_enabled` 的环境变量分支 ⇒ 显式关闭断言红。
    #[test]
    fn debug_enabled_env_overrides_cli_flag() {
        let _guard = env_lock();
        let _env = EnvRestore::capture(&[debug_log::DEBUG_ENV]);
        // SAFETY: 持有 env_lock。
        unsafe { std::env::remove_var(debug_log::DEBUG_ENV) };
        assert!(debug_log::debug_enabled(false), "未设置时默认开启");
        assert!(debug_log::debug_enabled(true));

        for on in ["1", "true", "yes", "on", "TRUE", " On "] {
            // SAFETY: 持有 env_lock。
            unsafe { std::env::set_var(debug_log::DEBUG_ENV, on) };
            assert!(
                debug_log::debug_enabled(false),
                "{on:?} 应视为开（env 优先）"
            );
        }
        for off in ["0", "false", "no", "off"] {
            // SAFETY: 持有 env_lock。
            unsafe { std::env::set_var(debug_log::DEBUG_ENV, off) };
            assert!(
                !debug_log::debug_enabled(true),
                "{off:?} 应视为关（env 优先）"
            );
        }
        // SAFETY: 持有 env_lock。
        unsafe { std::env::set_var(debug_log::DEBUG_ENV, "") };
        assert!(debug_log::debug_enabled(false), "空串应默认开启");
        assert!(debug_log::debug_enabled(true), "空串应默认开启");
    }
}
