//! CLI 解析与配置构建。
//!
//! 收纳 `Cli` clap derive 枚举与共享的「argv → SandboxConfig」管线，
//! 供二进制入口（`main.rs`）与 crate API（`SandboxConfig::from_flag_args`）
//! 复用同一个解析器，避免两套语义漂移。
//!
//! 迁移自原 `main.rs`（2026-08-11，Task 2 管线下沉）。CLI 行为零变化。

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use clap::{CommandFactory, FromArgMatches, Parser};

use crate::config::{parse_landlock_spec, NamespacesConfig, SandboxConfig};
use crate::macos::config::MacOsConfig;

/// 解析 `KEY=VALUE` 格式的环境变量，返回 `(key, value)`。
fn parse_env_var(s: &str) -> Result<(String, String), String> {
    let (key, val) = s.split_once('=').ok_or_else(|| {
        format!("invalid --env value '{s}': expected KEY=VALUE format (missing '=')")
    })?;
    if key.is_empty() {
        return Err("invalid --env value: KEY must not be empty".into());
    }
    Ok((key.to_owned(), val.to_owned()))
}

/// 一条挂载动作，按 CLI 出现顺序应用。
///
/// `--bind` / `--ro-bind` / `--tmpfs` 在命令行上可以任意交错，
/// 且覆盖语义依赖顺序（先挂基座再挂叠加层）。clap derive 会把三个 flag
/// 收进三个独立 Vec，丢失跨 flag 的全局顺序，因此用 `indices_of` 恢复。
#[derive(Debug)]
enum MountAction {
    Bind(String, String),
    RoBind(String, String),
    Tmpfs(String),
}

/// 按 CLI 参数出现顺序合并 `--bind` / `--ro-bind` / `--tmpfs`。
///
/// 参照 bwrap：挂载按命令行顺序处理，后出现的挂载点叠加在先前之上。
fn collect_mount_actions(
    matches: &clap::ArgMatches,
    bind: &[String],
    ro_bind: &[String],
    tmpfs: &[String],
) -> Vec<MountAction> {
    let mut actions: Vec<(usize, MountAction)> = Vec::new();
    if let Some(indices) = matches.indices_of("bind") {
        for (i, pair) in indices.zip(bind.chunks(2)) {
            if pair.len() == 2 {
                actions.push((i, MountAction::Bind(pair[0].clone(), pair[1].clone())));
            }
        }
    }
    if let Some(indices) = matches.indices_of("ro_bind") {
        for (i, pair) in indices.zip(ro_bind.chunks(2)) {
            if pair.len() == 2 {
                actions.push((i, MountAction::RoBind(pair[0].clone(), pair[1].clone())));
            }
        }
    }
    if let Some(indices) = matches.indices_of("tmpfs") {
        for (i, t) in indices.zip(tmpfs) {
            actions.push((i, MountAction::Tmpfs(t.clone())));
        }
    }
    actions.sort_by_key(|(i, _)| *i);
    actions.into_iter().map(|(_, a)| a).collect()
}

/// 一条 capability 操作，按 CLI 出现顺序应用。
///
/// 仿 [`MountAction`]：`--cap-add` / `--cap-drop` 在命令行上可以任意交错，
/// 且覆盖语义依赖顺序（先 add 后 drop 或反之）。clap derive 会把两个 flag
/// 收进两个独立 Vec，丢失跨 flag 的全局顺序，因此用 `indices_of` 恢复。
///
/// `"ALL"`（大小写不敏感）在收集时直接映射为 [`CapAction::AddAll`] /
/// [`CapAction::DropAll`]；其余名称在应用时交给 `with_cap_add` /
/// `with_cap_drop` 解析，未知名在此处报错。
#[derive(Debug)]
enum CapAction {
    Add(String),
    Drop(String),
    AddAll,
    DropAll,
}

/// 按 CLI 参数出现顺序合并 `--cap-add` / `--cap-drop`。
///
/// 参照 bwrap：capability 按命令行顺序处理，后出现的操作覆盖先前结果。
fn collect_cap_actions(
    matches: &clap::ArgMatches,
    cap_add: &[String],
    cap_drop: &[String],
) -> Vec<CapAction> {
    let mut actions: Vec<(usize, CapAction)> = Vec::new();
    if let Some(indices) = matches.indices_of("cap_add") {
        for (i, name) in indices.zip(cap_add) {
            let action = if name.eq_ignore_ascii_case("ALL") {
                CapAction::AddAll
            } else {
                CapAction::Add(name.clone())
            };
            actions.push((i, action));
        }
    }
    if let Some(indices) = matches.indices_of("cap_drop") {
        for (i, name) in indices.zip(cap_drop) {
            let action = if name.eq_ignore_ascii_case("ALL") {
                CapAction::DropAll
            } else {
                CapAction::Drop(name.clone())
            };
            actions.push((i, action));
        }
    }
    actions.sort_by_key(|(i, _)| *i);
    actions.into_iter().map(|(_, a)| a).collect()
}

// ---------------------------------------------------------------------------
// CLI 定义
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "ys-seabox",
    version,
    about = "OS 级沙箱（Linux: Landlock + seccomp + namespace / macOS: Seatbelt）",
    args_override_self = true,
    long_about = "\
为 AI Agent 设计的跨平台 OS 级沙箱。\
 在 OS 层面强制施加文件系统与进程限制，无需容器运行时。\
 当前支持 Linux（Landlock + seccomp + namespaces）与 macOS（Seatbelt / SBPL）。

核心理念：Agent 每次执行命令都应默认受限。\
 配置一次策略，Agent 自动遵守。
"
)]
#[allow(clippy::large_enum_variant)]
pub enum Cli {
    /// 在沙箱内运行一条命令
    Run {
        /// Landlock 文件系统 ACL，格式 `path:perm`（可重复）
        ///
        /// 权限预设：ro（只读读执行）/ rw（读写）/ rwx（完全读写+设备创建）/ all（全部）
        /// 示例：--landlock '/:ro' --landlock '/tmp:rw'
        #[arg(long, value_name = "PATH:PERM")]
        landlock: Vec<String>,

        /// 在隔离 netns 中放通 loopback 网络
        ///
        /// 与 --unshare-net 正交组合：不加 --unshare-net 时无效果（主机网络已可用）；
        /// 加 --unshare-net 时放通 lo 接口（127.0.0.1/8）
        #[arg(short = 'n', long)]
        allow_network: bool,

        /// 共享宿主机网络（bwrap 兼容别名）
        ///
        /// 优先级最高：抑制 --unshare-net 的隔离效果。
        /// 与 --allow-network 不同——后者在 --unshare-net 时放通 loopback，不抑制隔离。
        #[arg(long)]
        share_net: bool,

        /// 启用调试输出
        #[arg(short = 'd', long)]
        debug: bool,

        /// 隔离全部 7 种命名空间（user/ipc/mnt/pid/net/uts/cgroup）
        ///
        /// 非 root 下自动启用 user namespace。
        #[arg(long)]
        unshare_all: bool,

        /// 隔离 user 命名空间
        ///
        /// 子进程拥有独立的 UID/GID 映射，ns 内无特权。
        /// 非 root 下是 pid/net namespace 的前置依赖。
        #[arg(long)]
        unshare_user: bool,
        /// 隔离 IPC 命名空间
        ///
        /// 子进程拥有独立的 System V IPC 和 POSIX 消息队列，
        /// 无法与宿主机或其他容器通信。
        #[arg(long)]
        unshare_ipc: bool,
        /// 隔离 mount 命名空间
        ///
        /// 子进程拥有独立的挂载表，配合 --bind/--ro-bind/--tmpfs 使用。
        /// 非 root 下需配合 --unshare-user。
        #[arg(long)]
        unshare_mnt: bool,
        /// 隔离 PID 命名空间
        ///
        /// 子进程无法看到宿主机进程；自身为 PID 1（实际为 reaper）。
        /// 非 root 下自动启用 user namespace。
        #[arg(long)]
        unshare_pid: bool,
        /// 隔离网络命名空间
        ///
        /// 子进程拥有独立的网络栈（默认 lo DOWN，无网络访问）。
        /// 配合 --allow-network 可放通 loopback。
        /// 非 root 下自动启用 user namespace。
        #[arg(long)]
        unshare_net: bool,
        /// 隔离 UTS 命名空间
        ///
        /// 子进程拥有独立的 hostname/domainname。
        /// 配合 --hostname 可自定义主机名。
        #[arg(long)]
        unshare_uts: bool,
        /// 隔离 cgroup 命名空间
        ///
        /// 子进程拥有独立的 cgroup 层次结构视图。
        #[arg(long)]
        unshare_cgroup: bool,

        /// 软性 user 命名空间（内核不支持时静默回退）
        #[arg(long)]
        unshare_user_try: bool,
        /// 软性 cgroup 命名空间（内核不支持时静默回退）
        #[arg(long)]
        unshare_cgroup_try: bool,

        /// 在 user 命名空间中映射的 uid（需 --unshare-user）
        #[arg(long)]
        uid: Option<u32>,
        /// 在 user 命名空间中映射的 gid（需 --unshare-user）
        #[arg(long)]
        gid: Option<u32>,
        /// 在 UTS 命名空间中设置 hostname（需 --unshare-uts）
        #[arg(long, value_name = "NAME")]
        hostname: Option<String>,

        /// 覆盖工作目录（而非继承父进程 cwd）
        #[arg(long, value_name = "DIR")]
        chdir: Option<PathBuf>,

        /// 设置或覆盖环境变量，格式 KEY=VALUE（可重复）
        #[arg(long, value_name = "KEY=VALUE", value_parser = parse_env_var)]
        env: Vec<(String, String)>,

        /// 删除环境变量（可重复）
        #[arg(long, value_name = "KEY")]
        unsetenv: Vec<String>,

        /// 命令超时秒数（默认 30，不超过 --timeout-max）
        #[arg(long)]
        timeout: Option<u64>,

        /// 命令超时上限秒数（影响默认值上限）
        #[arg(long)]
        timeout_max: Option<u64>,

        /// 清空环境变量（不从父进程继承任何环境变量）
        #[arg(long)]
        clearenv: bool,

        /// 可写递归 bind mount，格式 `--bind SRC DST`（可重复）
        ///
        /// 将宿主机路径 SRC 以可写方式挂载到容器内路径 DST。
        /// 非 root 下需配合 --unshare-user。
        #[arg(long, value_names = ["SRC", "DST"], num_args = 2)]
        bind: Vec<String>,

        /// 只读递归 bind mount，格式 `--ro-bind SRC DST`（可重复）
        ///
        /// 将宿主机路径 SRC 以只读方式挂载到容器内路径 DST。
        /// 非 root 下需配合 --unshare-user。
        #[arg(long, value_names = ["SRC", "DST"], num_args = 2)]
        ro_bind: Vec<String>,

        /// 挂载 tmpfs 到指定路径，格式 `--tmpfs DST`（可重复）
        ///
        /// 在容器内 DST 处创建一个空的内存文件系统。
        /// 非 root 下需配合 --unshare-user。
        #[arg(long, value_names = ["DST"])]
        tmpfs: Vec<String>,

        /// 通过 USER_NOTIF 拦截指定 syscall 号（可重复）
        ///
        /// 示例：--seccomp-deny-nr 165（拦截 mount）
        ///        --seccomp-deny-nr 165 --seccomp-deny-nr 97（拦截 mount + unshare）
        /// 常见 syscall 号（x86_64）：165=mount, 97=unshare, 173=ptrace
        #[arg(long, value_name = "NR")]
        seccomp_deny_nr: Vec<u32>,

        /// 在沙箱中保留的 capabilities（可重复，可 ALL，按命令行顺序应用；默认不保留任何 cap）
        #[arg(long, value_name = "CAP")]
        cap_add: Vec<String>,
        /// 从沙箱中移除的 capabilities（可重复，可 ALL，按命令行顺序应用）
        #[arg(long, value_name = "CAP")]
        cap_drop: Vec<String>,
        /// 起点继承当前进程的 capability 位图（bwrap root 语义；默认从空集开始）
        #[arg(long)]
        cap_inherit: bool,

        /// 从文件描述符读取外部原始 cBPF filter（可重复）
        ///
        /// 从指定 fd 读取原始 cBPF 字节码并追加到 seccomp filter 链。
        /// 字节序必须匹配宿主机的 sock_filter 布局。
        ///
        /// 非 unix 平台无 fd 概念，给值即报错。
        #[arg(long, value_name = "FD")]
        seccomp_filter_fd: Vec<i32>,

        // ── macOS Seatbelt（仅在 macOS 生效；Linux 上给出硬错误建议）──
        /// macOS 预设：read-only | workspace-write | full-access
        ///
        /// 预设只填默认值，任何 `--mac-*` 字段都可覆盖对应项。
        /// 不指定任何 `--mac-*` 且无预设 ⇒ 不施加 Seatbelt（与 Linux 空 --landlock 一致）。
        #[arg(long, value_name = "NAME")]
        mac_preset: Option<String>,

        /// macOS 可写目录（可重复；递归含整棵子树与删除权）
        #[arg(long, value_name = "PATH")]
        mac_write: Vec<String>,

        /// macOS 写拒绝目录（可重复；后写赢，嵌在 --mac-write 之后）
        #[arg(long, value_name = "PATH")]
        mac_deny_write: Vec<String>,

        /// workspace-write 预设的写根（默认 cwd）
        #[arg(long, value_name = "DIR")]
        mac_workspace: Option<String>,

        /// macOS 读白名单（可重复；出现即切到 Only 模式，实现真正读隔离）
        #[arg(long, value_name = "PATH")]
        mac_read: Vec<String>,

        /// macOS 读全开（默认；显式覆盖更早的 --mac-read）
        #[arg(long)]
        mac_read_all: bool,

        /// macOS 读拒绝目录（可重复；叠加在内置凭据清单之上）
        #[arg(long, value_name = "PATH")]
        mac_deny_read: Vec<String>,

        /// 凭据拒绝清单（可重复；首次出现即**替换**默认清单，同时封读写）
        #[arg(long, value_name = "PATH")]
        mac_credential_path: Vec<String>,

        /// 关闭 macOS 内置凭据拒绝清单（逃生门；默认开启）
        #[arg(long)]
        mac_no_credential_deny: bool,

        /// 不在 workspace 内放行 .git 写（默认放行；关闭后 git add 会失败于 index.lock）
        #[arg(long)]
        mac_no_git_write: bool,

        /// TMPDIR 不可写（默认在预设下可写）
        #[arg(long)]
        mac_no_tmp_writable: bool,

        /// macOS 网络：deny | loopback | all | 端口列表如 443,80
        #[arg(long, value_name = "SPEC")]
        mac_net: Option<String>,

        /// 放通 macOS loopback 入站连接
        #[arg(long)]
        mac_net_inbound: bool,

        /// 要执行的命令（使用 `--` 分隔选项与命令）
        ///
        /// 示例：ys-seabox run --landlock '/:ro' -- ls -la
        ///        ys-seabox run --unshare-all -- sh -c 'echo hello'
        /// 注意：本工具直接 execve 目标程序，不解释 shell 元字符 (>, |, &&)。
        /// 需要 shell 语法时显式调用 sh -c。
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },

    /// 检查当前系统可用的沙箱能力
    ///
    /// 显示 Landlock ABI 版本、seccomp 可用性、以及 7 种 namespace
    /// 在当前内核上的支持情况。
    Check,

    /// 启动 HTTP API 服务器（尚未实现）
    Serve {
        /// 服务器监听端口
        #[arg(long, default_value_t = 7878)]
        port: u16,
    },
}

// ---------------------------------------------------------------------------
// 解析：Cli → (SandboxConfig, RunSpec)
// ---------------------------------------------------------------------------

/// `run` 子命令的命令规格部分（与沙箱配置分离，供 `CommandSpec` 使用）。
#[derive(Debug)]
pub struct RunSpec {
    pub command: Vec<String>,
    pub chdir: Option<PathBuf>,
    pub env: HashMap<String, String>,
    pub timeout: Duration,
}

/// 解析 `--mac-preset` 的取值。
fn parse_mac_preset(s: &str) -> anyhow::Result<crate::macos::config::MacPreset> {
    use crate::macos::config::MacPreset;
    match s {
        "read-only" => Ok(MacPreset::ReadOnly),
        "workspace-write" => Ok(MacPreset::WorkspaceWrite),
        "full-access" => Ok(MacPreset::FullAccess),
        other => anyhow::bail!(
            "unknown --mac-preset {:?}; expected read-only | workspace-write | full-access",
            other
        ),
    }
}

/// 解析 `--mac-net` 的取值。
fn parse_mac_net(s: &str) -> anyhow::Result<crate::macos::config::NetAccess> {
    use crate::macos::config::NetAccess;
    match s {
        "deny" => Ok(NetAccess::Deny),
        "loopback" => Ok(NetAccess::Loopback),
        "all" => Ok(NetAccess::All),
        ports => {
            let mut out = Vec::new();
            for item in ports.split(',') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                let p: u16 = item.parse().map_err(|_| {
                    anyhow::anyhow!(
                        "invalid port {:?} in --mac-net; expected deny | loopback | all | comma-separated ports",
                        item
                    )
                })?;
                out.push(p);
            }
            if out.is_empty() {
                anyhow::bail!(
                    "empty port list in --mac-net; expected deny | loopback | all | comma-separated ports"
                );
            }
            Ok(NetAccess::Ports(out))
        }
    }
}

/// 从已解析的 `Cli` 构建 `(SandboxConfig, RunSpec)`。
///
/// CLI 与 `SandboxConfig::from_flag_args` 共用此函数，保证同一解析管线。
pub fn parse_run(
    cli: Cli,
    run_matches: &clap::ArgMatches,
) -> anyhow::Result<(SandboxConfig, RunSpec)> {
    let run = extract_run_args(cli)?;
    validate_run_args(&run)?;

    // ── macOS Seatbelt 配置（顺序即语义：预设先填默认，字段逐个覆盖）──
    #[cfg(target_os = "macos")]
    let linux_only = LinuxOnlyFlags::from_run(&run);
    let macos = build_macos_config(&run)?;

    // design §4.6：macOS 与 Linux 配置面双向互斥。
    // macOS 特有配置在 Linux 上无法生效，反过来也一样——静默忽略是最差的选择，
    // 用户会以为已经受限。
    #[cfg(target_os = "linux")]
    {
        if macos.is_configured() {
            anyhow::bail!(
                "--mac-* options are macOS-only and have no effect on Linux; \
                 use --landlock / --unshare-* / --seccomp-deny-nr instead"
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        reject_linux_only_flags(linux_only)?;
    }

    let mut config = build_config_from_run(&run, macos)?;

    // --cap-add / --cap-drop: 按 CLI 顺序应用（含 ALL）。未知 cap 名在此报错。
    let cap_actions = collect_cap_actions(run_matches, &run.cap_add, &run.cap_drop);
    config = apply_cap_actions(config, cap_actions)?;
    // --cap-inherit: 起点继承当前进程 capability 位图（D1 逃生门）。
    if run.cap_inherit {
        config = config.with_cap_inherit(true);
    }

    // --bind / --ro-bind / --tmpfs: 按 CLI 顺序添加 mount 规格。
    // 覆盖语义依赖顺序：先挂基座（如 --ro-bind），再挂叠加层
    // （如 --bind 到基座内部的可写目录）。
    let mount_actions = collect_mount_actions(run_matches, &run.bind, &run.ro_bind, &run.tmpfs);
    config = apply_mount_actions(config, mount_actions);

    config = apply_seccomp_flags(config, &run.seccomp_deny_nr, &run.seccomp_filter_fd)?;

    // --timeout SECS 覆盖默认值，但不允许超过 timeout_max_secs
    let timeout_secs = match run.timeout {
        Some(s) => s.min(config.timeout_max_secs),
        None => config.timeout_default_secs,
    };

    let env = build_env(run.clearenv, &run.unsetenv, &run.env_vars);

    Ok((
        config,
        RunSpec {
            command: run.command,
            chdir: run.chdir,
            env,
            timeout: Duration::from_secs(timeout_secs),
        },
    ))
}

/// 解包 `Cli::Run` 为 `RunArgs`；其他子命令报错。
fn extract_run_args(cli: Cli) -> anyhow::Result<RunArgs> {
    let Cli::Run {
        landlock,
        allow_network,
        share_net,
        debug: _,
        command,
        unshare_all,
        unshare_user,
        unshare_ipc,
        unshare_mnt,
        unshare_pid,
        unshare_net,
        unshare_uts,
        unshare_cgroup,
        unshare_user_try,
        unshare_cgroup_try,
        uid,
        gid,
        hostname,
        chdir,
        env: env_vars,
        unsetenv,
        clearenv,
        bind,
        ro_bind,
        tmpfs,
        seccomp_deny_nr,
        seccomp_filter_fd,
        cap_add,
        cap_drop,
        cap_inherit,
        timeout,
        timeout_max,
        mac_preset,
        mac_write,
        mac_deny_write,
        mac_workspace,
        mac_read,
        mac_read_all,
        mac_deny_read,
        mac_credential_path,
        mac_no_credential_deny,
        mac_no_git_write,
        mac_no_tmp_writable,
        mac_net,
        mac_net_inbound,
    } = cli
    else {
        anyhow::bail!("expected run subcommand");
    };
    Ok(RunArgs {
        landlock,
        allow_network,
        share_net,
        command,
        unshare_all,
        unshare_user,
        unshare_ipc,
        unshare_mnt,
        unshare_pid,
        unshare_net,
        unshare_uts,
        unshare_cgroup,
        unshare_user_try,
        unshare_cgroup_try,
        uid,
        gid,
        hostname,
        chdir,
        env_vars,
        unsetenv,
        clearenv,
        bind,
        ro_bind,
        tmpfs,
        seccomp_deny_nr,
        seccomp_filter_fd,
        cap_add,
        cap_drop,
        cap_inherit,
        timeout,
        timeout_max,
        mac_preset,
        mac_write,
        mac_deny_write,
        mac_workspace,
        mac_read,
        mac_read_all,
        mac_deny_read,
        mac_credential_path,
        mac_no_credential_deny,
        mac_no_git_write,
        mac_no_tmp_writable,
        mac_net,
        mac_net_inbound,
    })
}

/// 从 `run` 字段集构建 `SandboxConfig`（网络标志解冲突 + namespace/超时映射）。
fn build_config_from_run(run: &RunArgs, macos: MacOsConfig) -> anyhow::Result<SandboxConfig> {
    let (effective_net, effective_network) = resolve_network_config(
        run.unshare_net,
        run.share_net,
        run.allow_network,
        run.unshare_all,
    );
    build_config(
        run.landlock.clone(),
        effective_network,
        &run.cap_add,
        run.unshare_all,
        run.unshare_user,
        run.unshare_ipc,
        run.unshare_mnt,
        run.unshare_pid,
        effective_net,
        run.unshare_uts,
        run.unshare_cgroup,
        run.unshare_user_try,
        run.unshare_cgroup_try,
        run.uid,
        run.gid,
        run.hostname.clone(),
        run.timeout_max,
        macos,
    )
}

/// `parse_run` 的 `run` 子命令字段（从 `Cli::Run` 原样搬运）。
struct RunArgs {
    landlock: Vec<String>,
    allow_network: bool,
    share_net: bool,
    command: Vec<String>,
    unshare_all: bool,
    unshare_user: bool,
    unshare_ipc: bool,
    unshare_mnt: bool,
    unshare_pid: bool,
    unshare_net: bool,
    unshare_uts: bool,
    unshare_cgroup: bool,
    unshare_user_try: bool,
    unshare_cgroup_try: bool,
    uid: Option<u32>,
    gid: Option<u32>,
    hostname: Option<String>,
    chdir: Option<PathBuf>,
    env_vars: Vec<(String, String)>,
    unsetenv: Vec<String>,
    clearenv: bool,
    bind: Vec<String>,
    ro_bind: Vec<String>,
    tmpfs: Vec<String>,
    seccomp_deny_nr: Vec<u32>,
    seccomp_filter_fd: Vec<i32>,
    cap_add: Vec<String>,
    cap_drop: Vec<String>,
    cap_inherit: bool,
    timeout: Option<u64>,
    timeout_max: Option<u64>,
    mac_preset: Option<String>,
    mac_write: Vec<String>,
    mac_deny_write: Vec<String>,
    mac_workspace: Option<String>,
    mac_read: Vec<String>,
    mac_read_all: bool,
    mac_deny_read: Vec<String>,
    mac_credential_path: Vec<String>,
    mac_no_credential_deny: bool,
    mac_no_git_write: bool,
    mac_no_tmp_writable: bool,
    mac_net: Option<String>,
    mac_net_inbound: bool,
}

/// flag 之间的依赖检查：缺命令、`--uid/--gid` 需 user ns、`--hostname` 需 UTS ns。
fn validate_run_args(run: &RunArgs) -> anyhow::Result<()> {
    if run.command.is_empty() {
        anyhow::bail!(
            "error: no command specified.\n\
             Usage: ys-seabox run [OPTIONS] <COMMAND>...\n\
             For example: ys-seabox run ls -la"
        );
    }

    // --uid/--gid 需要 --unshare-user
    if run.uid.is_some() && !run.unshare_user && !run.unshare_all {
        anyhow::bail!("--uid requires --unshare-user or --unshare-all");
    }
    if run.gid.is_some() && !run.unshare_user && !run.unshare_all {
        anyhow::bail!("--gid requires --unshare-user or --unshare-all");
    }
    // --hostname 需要 --unshare-uts
    if run.hostname.is_some() && !run.unshare_uts && !run.unshare_all {
        anyhow::bail!("--hostname requires --unshare-uts or --unshare-all");
    }
    Ok(())
}

/// `parse_run` 消费的 `--mac-*` 字段集（从 `RunArgs` 读取）。
fn build_macos_config(run: &RunArgs) -> anyhow::Result<MacOsConfig> {
    let mut macos = MacOsConfig::default();
    if let Some(p) = run.mac_preset.as_deref() {
        macos = macos.with_mac_preset(parse_mac_preset(p)?);
    }
    if let Some(ws) = run.mac_workspace.clone() {
        macos = macos.with_mac_workspace(ws);
    }
    for w in &run.mac_write {
        macos = macos.with_mac_write(w);
    }
    for d in &run.mac_deny_write {
        macos = macos.with_mac_deny_write(d);
    }
    // 读侧：--mac-read 出现即切 Only；--mac-read-all 显式回到 All（后写赢）
    if run.mac_read_all {
        macos = macos.with_mac_read_all();
    }
    for r in &run.mac_read {
        macos = macos.with_mac_read(r);
    }
    for d in &run.mac_deny_read {
        macos = macos.with_mac_deny_read(d);
    }
    for p in &run.mac_credential_path {
        macos = macos.with_mac_credential_path(p);
    }
    if run.mac_no_credential_deny {
        macos = macos.with_mac_no_credential_deny();
    }
    if run.mac_no_git_write {
        macos = macos.with_mac_no_git_write();
    }
    if run.mac_no_tmp_writable {
        macos = macos.with_mac_no_tmp_writable();
    }
    if let Some(n) = run.mac_net.as_deref() {
        macos = macos.with_mac_net(parse_mac_net(n)?);
    }
    if run.mac_net_inbound {
        macos = macos.with_mac_net_inbound(true);
    }
    Ok(macos)
}

/// 参与「Linux 专属」判定的 `--unshare-*` 与网络标志。
#[cfg(target_os = "macos")]
struct LinuxUnshareFlags {
    user: bool,
    user_try: bool,
    all: bool,
    ipc: bool,
    mnt: bool,
    pid: bool,
    net: bool,
    uts: bool,
    cgroup: bool,
    cgroup_try: bool,
}

/// 在 macOS 上必须报错的 Linux 专属 flag（只记「是否出现」，不持引用）。
#[cfg(target_os = "macos")]
struct LinuxOnlyFlags {
    landlock: bool,
    unshare: LinuxUnshareFlags,
    allow_network: bool,
    share_net: bool,
    seccomp: bool,
    caps: bool,
    mounts: bool,
}

#[cfg(target_os = "macos")]
impl LinuxOnlyFlags {
    fn from_run(run: &RunArgs) -> Self {
        Self {
            landlock: !run.landlock.is_empty(),
            unshare: LinuxUnshareFlags {
                user: run.unshare_user,
                user_try: run.unshare_user_try,
                all: run.unshare_all,
                ipc: run.unshare_ipc,
                mnt: run.unshare_mnt,
                pid: run.unshare_pid,
                net: run.unshare_net,
                uts: run.unshare_uts,
                cgroup: run.unshare_cgroup,
                cgroup_try: run.unshare_cgroup_try,
            },
            allow_network: run.allow_network,
            share_net: run.share_net,
            seccomp: !run.seccomp_deny_nr.is_empty() || !run.seccomp_filter_fd.is_empty(),
            caps: !run.cap_add.is_empty() || !run.cap_drop.is_empty() || run.cap_inherit,
            mounts: !run.bind.is_empty() || !run.ro_bind.is_empty() || !run.tmpfs.is_empty(),
        }
    }
}

/// 在 macOS 上拒绝 Linux 专属 flag：静默忽略会让用户以为已经受限。
#[cfg(target_os = "macos")]
fn reject_linux_only_flags(f: LinuxOnlyFlags) -> anyhow::Result<()> {
    if f.landlock {
        anyhow::bail!(
            "--landlock is Linux-only and has no effect on macOS; \
             use --mac-preset / --mac-write / --mac-read instead"
        );
    }
    let u = &f.unshare;
    if u.user
        || u.user_try
        || u.all
        || u.ipc
        || u.mnt
        || u.pid
        || u.net
        || u.uts
        || u.cgroup
        || u.cgroup_try
        || f.allow_network
        || f.share_net
    {
        anyhow::bail!(
            "--unshare-* (namespace isolation) is Linux-only and has no effect on macOS; \
             use --mac-preset / --mac-read instead"
        );
    }
    if f.seccomp {
        anyhow::bail!("--seccomp-* is Linux-only and has no effect on macOS");
    }
    if f.caps {
        anyhow::bail!("--cap-* is Linux-only and has no effect on macOS");
    }
    if f.mounts {
        anyhow::bail!("--bind / --ro-bind / --tmpfs require mount namespaces and are Linux-only");
    }
    Ok(())
}

/// 按 CLI 出现顺序应用 `--cap-add` / `--cap-drop`（未知 cap 名在此报错）。
fn apply_cap_actions(
    mut config: SandboxConfig,
    actions: Vec<CapAction>,
) -> anyhow::Result<SandboxConfig> {
    for action in actions {
        config = match action {
            CapAction::Add(name) => config.with_cap_add(&name)?,
            CapAction::Drop(name) => config.with_cap_drop(&name)?,
            CapAction::AddAll => config.with_cap_add_all(),
            CapAction::DropAll => config.with_cap_drop_all(),
        };
    }
    Ok(config)
}

/// 按 CLI 出现顺序应用 `--bind` / `--ro-bind` / `--tmpfs`。
fn apply_mount_actions(mut config: SandboxConfig, actions: Vec<MountAction>) -> SandboxConfig {
    for action in actions {
        config = match action {
            MountAction::Bind(src, dst) => config.with_bind(&src, &dst),
            MountAction::RoBind(src, dst) => config.with_ro_bind(&src, &dst),
            MountAction::Tmpfs(dst) => config.with_tmpfs(&dst),
        };
    }
    config
}

/// 追加 `--seccomp-deny-nr` 与 `--seccomp-filter-fd` 读到的原始 cBPF 字节。
fn apply_seccomp_flags(
    mut config: SandboxConfig,
    deny_nrs: &[u32],
    filter_fds: &[i32],
) -> anyhow::Result<SandboxConfig> {
    for &nr in deny_nrs {
        config = config.with_seccomp_deny_nr(nr);
    }
    // fd 只在 unix 上有意义（且 seccomp 本就只在 Linux 生效）。
    #[cfg(unix)]
    for &fd in filter_fds {
        use std::os::fd::FromRawFd;
        // SAFETY: fd 来自 CLI 参数，用户负责确保其有效性。
        // 转为 OwnedFd 确保读取后自动 close。
        let owned_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        let mut file = std::fs::File::from(owned_fd);
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes)
            .map_err(|e| anyhow::anyhow!("failed to read seccomp BPF from fd {fd}: {e}"))?;
        config = config.with_seccomp_filter(bytes);
    }
    // 非 unix：`--seccomp-filter-fd` 无 fd 概念，带值就直接报错（不能静默忽略）。
    #[cfg(not(unix))]
    if let Some(&fd) = filter_fds.first() {
        anyhow::bail!("--seccomp-filter-fd {fd}: no file descriptors on this platform");
    }
    Ok(config)
}

/// 处理 `--clearenv` + `--unsetenv` + `--env`。
fn build_env(
    clearenv: bool,
    unsetenv: &[String],
    env_vars: &[(String, String)],
) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = if clearenv {
        HashMap::new()
    } else {
        std::env::vars().collect()
    };
    for key in unsetenv {
        env.remove(key);
    }
    for (key, value) in env_vars {
        env.insert(key.clone(), value.clone());
    }
    env
}

/// 从 CLI flag 文本序列构建 `SandboxConfig`（crate API 镜像）。
///
/// 合成 `["ys-seabox", "run", ...args, "--", "true"]` argv，走与 CLI 同一条
/// `profile::preprocess` + clap 解析 + [`parse_run`] 管线，保证单一语义来源。
/// `args` 中可含 `@file` token 与 `{workspace}`/`~` 占位符（与 CLI 一致）。
pub fn config_from_flag_args<I, S>(args: I) -> anyhow::Result<SandboxConfig>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    use std::ffi::OsString;

    let mut argv: Vec<OsString> = vec![OsString::from("ys-seabox"), OsString::from("run")];
    argv.extend(args.into_iter().map(|s| OsString::from(s.as_ref())));
    argv.push(OsString::from("--"));
    argv.push(OsString::from("true"));

    let cwd = std::env::current_dir()?;
    let home = dirs::home_dir();
    let argv = crate::profile::preprocess(argv, &cwd, home.as_deref())?;

    let matches = Cli::command().get_matches_from(argv);
    let cli = Cli::from_arg_matches(&matches)?;
    let run_matches = matches
        .subcommand_matches("run")
        .expect("matched Run subcommand");
    let (config, _spec) = parse_run(cli, run_matches)?;
    Ok(config)
}

// ---------------------------------------------------------------------------
// 配置辅助函数
// ---------------------------------------------------------------------------

/// 解析网络标志冲突，返回 (是否隔离 netns, 是否放通 loopback)。
///
/// - `--share-net` 强制共享宿主机网络（bwrap 兼容别名），抑制 netns 隔离。
/// - `--allow-network` 只放通 loopback：配合 `--unshare-net` 时在隔离 netns 内
///   lo UP（127.0.0.1/8）；不隔离时对宿主机网络无效果。
/// - 两者相互正交，互不抑制。
fn resolve_network_config(
    unshare_net: bool,
    share_net: bool,
    allow_network: bool,
    unshare_all: bool,
) -> (bool, bool) {
    let effective_net = !share_net && (unshare_net || unshare_all);
    let effective_loopback = allow_network;
    (effective_net, effective_loopback)
}

#[allow(clippy::too_many_arguments)]
fn build_config(
    landlock: Vec<String>,
    loopback_enabled: bool,
    cap_add: &[String],
    // namespace flags
    unshare_all: bool,
    unshare_user: bool,
    unshare_ipc: bool,
    unshare_mnt: bool,
    unshare_pid: bool,
    unshare_net: bool,
    unshare_uts: bool,
    unshare_cgroup: bool,
    unshare_user_try: bool,
    unshare_cgroup_try: bool,
    uid: Option<u32>,
    gid: Option<u32>,
    hostname: Option<String>,
    timeout_max: Option<u64>,
    macos: MacOsConfig,
) -> anyhow::Result<SandboxConfig> {
    let rules = landlock
        .iter()
        .map(|s| parse_landlock_spec(s))
        .collect::<anyhow::Result<Vec<_>>>()?;

    // --unshare-pid / --unshare-net 在非 root 下需要 user ns 来获取 CAP_SYS_ADMIN
    let pid_without_user = unshare_pid && !unshare_all && !unshare_user;
    let need_user_for_pid = pid_without_user && !crate::running_as_root();
    let net_without_user = unshare_net && !unshare_all && !unshare_user;
    let need_user_for_net = net_without_user && !crate::running_as_root();
    // --cap-add 需要 user ns 承载新增 cap（D2：防 cap 回灌宿主命名空间），root 也触发。
    let need_user_for_cap_add = !cap_add.is_empty();
    let effective_user = unshare_user
        || unshare_all
        || need_user_for_pid
        || need_user_for_net
        || need_user_for_cap_add;

    Ok(SandboxConfig {
        landlock: rules,
        namespaces: NamespacesConfig {
            user: effective_user,
            ipc: unshare_ipc || unshare_all,
            mnt: unshare_mnt || unshare_all,
            pid: unshare_pid || unshare_all,
            net: unshare_net || unshare_all,
            uts: unshare_uts || unshare_all,
            cgroup: unshare_cgroup || unshare_all,
            user_try: unshare_user_try,
            cgroup_try: unshare_cgroup_try,
            uid,
            gid,
            hostname,
        },
        network: crate::config::NetworkConfig {
            loopback: loopback_enabled,
        },
        mount: crate::config::MountConfig::default(),
        timeout_default_secs: 30,
        timeout_max_secs: timeout_max.unwrap_or(300),
        seccomp_deny_nrs: vec![],
        seccomp_filter_bytes: vec![],
        // --cap-add/--cap-drop/--cap-inherit 在 parse_run 中按 CLI 顺序应用。
        capabilities: crate::config::CapabilityConfig::default(),
        // D-A7：CLI 默认组杀（process_group=true）。
        process_group: true,
        // --mac-* flag 解析结果（parse_run 中构建）；不配则不施加 Seatbelt。
        macos,
        // Windows 配置面尚未开 CLI flag（本轮只落地库 API）。
        windows: crate::windows::config::WindowsConfig::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::{collect_cap_actions, resolve_network_config, CapAction, Cli};
    use clap::{CommandFactory, FromArgMatches};

    /// 保序语义：`--cap-add X --cap-drop Y --cap-add ALL` 交错出现时按 CLI 出现顺序
    /// 合并为 `[Add(X), Drop(Y), AddAll]`（仿 collect_mount_actions 的 indices_of 保序，
    /// 覆盖语义依赖顺序：先 add 后 drop 或反之）。
    #[test]
    fn collect_cap_actions_preserves_cli_order() {
        let matches = Cli::command()
            .try_get_matches_from([
                "ys-seabox",
                "run",
                "--cap-add",
                "CHOWN",
                "--cap-drop",
                "NET_RAW",
                "--cap-add",
                "ALL",
                "--",
                "true",
            ])
            .expect("cli args should parse");
        let cli = Cli::from_arg_matches(&matches).expect("from_arg_matches");
        let (cap_add, cap_drop) = match cli {
            Cli::Run {
                cap_add, cap_drop, ..
            } => (cap_add, cap_drop),
            _ => unreachable!("expected Run subcommand"),
        };
        let run_matches = matches
            .subcommand_matches("run")
            .expect("run subcommand matches");
        let actions = collect_cap_actions(run_matches, &cap_add, &cap_drop);

        assert_eq!(actions.len(), 3, "three interleaved cap actions");
        assert!(
            matches!(&actions[0], CapAction::Add(n) if n == "CHOWN"),
            "first action should be Add(CHOWN), got: {:?}",
            actions
        );
        assert!(
            matches!(&actions[1], CapAction::Drop(n) if n == "NET_RAW"),
            "second action should be Drop(NET_RAW), got: {:?}",
            actions
        );
        assert!(
            matches!(actions[2], CapAction::AddAll),
            "third action should be AddAll, got: {:?}",
            actions
        );
    }

    /// `ALL` 大小写不敏感映射 + 尾部 drop-all：`--cap-add all --cap-drop ALL` →
    /// `[AddAll, DropAll]`（保序，后出现的 drop-all 覆盖前面的 add-all）。
    #[test]
    fn collect_cap_actions_maps_all_case_insensitive() {
        let matches = Cli::command()
            .try_get_matches_from([
                "ys-seabox",
                "run",
                "--cap-add",
                "all",
                "--cap-drop",
                "ALL",
                "--",
                "true",
            ])
            .expect("cli args should parse");
        let cli = Cli::from_arg_matches(&matches).expect("from_arg_matches");
        let (cap_add, cap_drop) = match cli {
            Cli::Run {
                cap_add, cap_drop, ..
            } => (cap_add, cap_drop),
            _ => unreachable!("expected Run subcommand"),
        };
        let run_matches = matches
            .subcommand_matches("run")
            .expect("run subcommand matches");
        let actions = collect_cap_actions(run_matches, &cap_add, &cap_drop);

        assert_eq!(actions.len(), 2, "two ALL actions");
        assert!(
            matches!(actions[0], CapAction::AddAll),
            "lowercase 'all' should map to AddAll, got: {:?}",
            actions
        );
        assert!(
            matches!(actions[1], CapAction::DropAll),
            "uppercase 'ALL' on drop should map to DropAll, got: {:?}",
            actions
        );
    }

    #[test]
    fn default_no_network_flags() {
        assert_eq!(
            resolve_network_config(false, false, false, false),
            (false, false)
        );
    }

    #[test]
    fn unshare_net_isolates() {
        assert_eq!(
            resolve_network_config(true, false, false, false),
            (true, false)
        );
    }

    #[test]
    fn allow_network_is_orthogonal_to_unshare_net() {
        // 核心修复：--unshare-net --allow-network → 隔离 netns + lo UP
        assert_eq!(
            resolve_network_config(true, false, true, false),
            (true, true)
        );
    }

    #[test]
    fn allow_network_alone_does_not_isolate() {
        assert_eq!(
            resolve_network_config(false, false, true, false),
            (false, true)
        );
    }

    #[test]
    fn share_net_suppresses_unshare_net() {
        assert_eq!(
            resolve_network_config(true, true, false, false),
            (false, false)
        );
    }

    #[test]
    fn share_net_beats_allow_network_for_isolation() {
        // share-net 抑制隔离；allow-network 仍设 loopback 标志（无 netns 时无效）
        assert_eq!(
            resolve_network_config(true, true, true, false),
            (false, true)
        );
    }

    #[test]
    fn unshare_all_isolates_net() {
        assert_eq!(
            resolve_network_config(false, false, false, true),
            (true, false)
        );
    }

    #[test]
    fn unshare_all_with_allow_network_loopback() {
        assert_eq!(
            resolve_network_config(false, false, true, true),
            (true, true)
        );
    }
}
