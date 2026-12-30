# ys-agent 适配 ys-seabox（OS 级沙箱）— As-built

> 性质：**实际建成记录**。设计见 [`docs/arch/seabox-feature-isolation/design.md`](../arch/seabox-feature-isolation/design.md)，
> 决策见 [`docs/adr/0080-seabox-feature-isolation.md`](../adr/0080-seabox-feature-isolation.md)，
> 质量分析见 [`docs/arch/seabox-feature-isolation/review.md`](../arch/seabox-feature-isolation/review.md)，
> 0 号 spike 见 [`docs/arch/seabox-feature-isolation/spike.md`](../arch/seabox-feature-isolation/spike.md)，
> 执行计划见 [`docs/exec-plans/completed/2026-12-17-seabox-sandbox-feature.md`](../exec-plans/completed/2026-12-17-seabox-sandbox-feature.md)。
> 日期：2026-12-17

## 一句话

`ys-tools-basic` 的每一条外起进程（`bash` / `bash_bg` / `grep` / `find`，以及 `! command`、子 agent 工具表）
默认跑在 OS 级沙箱里（Linux Landlock / macOS Seatbelt），越界被内核拒绝时结果末段追加一句
`sandbox denied: …`；`--no-default-features` 构建下 `ys-seabox` 不在依赖图里，`Exec` 是零字段 ZST。

## 落点

```
adapters/tools-basic/src/launch.rs   1128 行  Exec / Child / SpawnSpec / StdioTarget / SandboxPolicy
                                              resolve_policy(:19) · build_config(:554/:572/:599)
                                              detect(:268) · spawn(:345) · spawn_sync(:336)
                                              sandbox_stdio(:417) · AsyncPipe(:177) · BlockingStdin(:1087)
adapters/tools-basic/src/lib.rs        :27-28   pub use launch::{build_config, Child, Exec,
                                                 SandboxPolicy, SpawnSpec, StdioTarget, resolve_policy}
adapters/tools-basic/src/bash.rs       with_exec(:124) · drain_tail(:218) · with_denied_notice(:231)
                                              terminate(:436) · render_result(:278)
adapters/tools-basic/src/exec.rs       run_bounded(:143) 尾参 exec: &Exec（第四参形状不动）
adapters/tools-basic/src/find.rs       with_exec(:35) · run_bounded(:87)
adapters/tools-basic/src/grep.rs       with_exec(:44) · run_bounded(:203)
adapters/tools-basic/src/background.rs start(:462) · start_with_exec(:473) · spawn_sync(:551)
                                              BgEntry(:166) · Doomed(:136) · adopt(:712) · adopt_pid(:744)
adapters/tools-basic/src/bg_tools.rs   with_exec(:44) · start_with_exec(:93)
adapters/tools-basic/src/ocr/mod.rs    with_exec(:73) · run_bounded(:264)（第四调用点；默认 `unsandboxed`，装配期注入）
adapters/tools-basic/src/fsop.rs       FsRunner trait · InProcessFsRunner · SandboxFsRunner（`Exec::spawn` 走 `__fsop`）
apps/ys-agent/src/fsop.rs              隐藏子命令 `__fsop` 的宿主入口（`install_exe` / `installed_exe` / `run`）
crates/ys-seabox/src/lib.rs            pub fn classify_output(&self, exit_code, blocked, stderr)（:848）
apps/ys-agent/src/toolset.rs           build_tools_with(:177) · build_tools_using_exec(:218)
                                              build_tools_filtered(:146) · flatten_tools(:231) · merge_hints(:270)
apps/ys-agent/src/assembly.rs          BuiltAgent.exec(:62) · build_role(:146) · append_parent_tools(:275)
apps/ys-agent/src/app_loop.rs          run(…, mut exec: Exec)（:254）· run_shell_tool(:1386)
apps/ys-agent/src/subagent.rs          SubagentSetup::with_exec(:974) · ChildTask.exec(:1339) · child_tools(:1343)
apps/ys-agent/src/config.rs            RawUserConfig.sandbox(:80) · UserConfig.sandbox(:181)
                                              sandbox_policy(:476) · configured_sandbox(:481) · parse(:813)
apps/ys-agent/src/main.rs              exec 透传（:2488/:2614/:3158/:3390）
scripts/par-test.sh                    --no-default-features(:47) + --exclude ys-seabox(:89-93)
```

`ys-seabox` 除 `classify_output` 外**一行未改**；`ys-core` / `ys-session` / `ys-loop` / `ys-runtime` 零改动。
新增依赖三条边均 `default-features = false`：`tools-basic → ys-seabox`（`sandbox` feature 内）、
`ys-agent → tools-basic`、`tools-web → tools-basic`（dev-dep）。

## 形态

**feature 轴**：`adapters/tools-basic/Cargo.toml:8-9` —— `default = ["sandbox"]`，
`sandbox = ["dep:ys-seabox", "dep:libc", "dep:anyhow", "tokio/net"]`；`apps/ys-agent/Cargo.toml:11-12`
转发同名 feature。关闭态不编 `launch.rs` 的沙箱臂，`Exec` 是零字段 ZST（`launch.rs:264`）。

**`Child` 封闭枚举**（`launch.rs:59`）：`Plain(tokio::process::Child)` / `PlainSync(std::process::Child)` /
`#[cfg(feature = "sandbox")] Sandbox(ys_seabox::SandboxChild)`。`try_wait`/`kill`/`wait`/`id`/`take_std*`/`blocked`
在枚举上统一；`wait` 对非 `Plain` 臂走 20 ms 轮询（`poll_wait`，`launch.rs:158`）。

**策略解析**（`launch.rs:19`）：`resolve_policy(over, env, config)` 优先级
`over > config.toml 的 sandbox 键 > 默认 WorkspaceRw`；`off` ⇒ `Ok(None)`（直通且无提示）；
空串视为未设；非法值 ⇒ `Err(消息)`，`detect` 把 `[yushan] <消息>` 记入 hint 并按 `WorkspaceRw` 继续。

**CLI 覆盖**：`ys-agent --no-sandbox`（启动期 flag，首/模式/worktree 三处 flag 区都认）传
`over = Some("off")`（`Exec::detect_with_override` / `ToolOpts::sandbox_override` /
`AgentFactory::with_sandbox_override`）；优先级最高，压过 `config.toml` 的 `sandbox`。

**运行期覆盖**：`/sandbox off|on` 改的是同一槽位（`AgentFactory` 的 `Mutex<Option<String>>`，
`set_sandbox_override`）；改完重建工具表 / 子表 / `!` 执行器与 `CodingView.sandbox_off`。
不写盘；重建失败回滚覆盖档位。`plan` 的 `ro` 恒压过 off，对 `plan` 的 `/sandbox off` 直接拒。
状态栏与 `/status` 读的是**实际执行器**（`!exec.has_sandbox()`），不读覆盖档位。

**平台配置翻译唯一处**（`build_config`）：
- Linux：`with_landlock("/:ro")` + `/tmp:rw` + `/dev/null:rw` + `{ws}:rw|ro`（四锚，单测锁 ≥4 条）
  + **linked worktree 的 git 目录**（见下）。
- **linked worktree 的 git 目录**（两平台都补）：`<ws>/.git` 是指针文件（`gitdir: …`）时，
  真实 git 目录在 workspace 外——`<gitdir>`（`index` 在这）与 `<gitdir>/commondir` 指向的
  common dir（分支 / worktree 元数据在这）。不给写则 `git add` 建 `index.lock` 被拒，
  而 workspace 内写文件却正常。Linux 跟 `{ws}` 同一档位追加规则；macOS 只在 `rw` 档
  `with_mac_write`（`ro` 档下 workspace 本身不可写，git 目录也不该写）。
  普通仓（`.git` 是目录）、非 git 目录 ⇒ 不多出任何规则。
- macOS（`:581`）：`with_mac_preset(ReadOnly|WorkspaceWrite)` + `with_mac_workspace(ws)` +
  `home` 存在时 `with_mac_write(home/.cargo)` + `with_mac_write(home/.rustup)` + `with_mac_net(All)`
  （Seatbelt 预设默认 `NetAccess::Deny`，故显式放通网络；Linux 侧只用 Landlock 文件规则、不 `unshare-net`，网络本就是开的）。
  **凭据拒绝清单可整份替换**：`ys_tools_basic::default_credential_paths()` 是 agent 侧默认（内置 8 项去掉 `~/.ssh` 供 git 的 SSH 握手）；`config.toml` 的 `sandbox_credential_paths`（字符串数组，非法 / 含非字符串项则整键丢弃）整份覆盖它，传入 `[]` = 一条不拒。`ys-seabox` 侧 `MacOsConfig.credential_paths: Option<Vec<PathBuf>>`（`--mac-credential-path` 首次出现即替换默认 8 项，`--mac-no-credential-deny` 仍优先）；清单条目同时封读与写。
- 其它平台（`:599`）：`bail!`。

**探测与降级**（`launch.rs:268` / `:505`）：Linux 先查 `ys_seabox::linux::landlock::is_available()`；
macOS 靠 `Sandbox::from_config` 构造期 `require_sandbox_exec`，并在缺失 `/usr/bin/sandbox-exec` 时
给出 `/usr/bin/sandbox-exec missing`。失败 ⇒ `Exec.sandbox = None` + 一条 hint
（`unavailable_hint`，`:525`），不硬失败。`detect` 返回 `(Exec, Option<String>)` —— hint **不进** `Exec` 字段。

**启动期提示**：`toolset.rs:177-215` 把三条彼此独立的降级提示（搜索后端 / web / 沙箱）经 `merge_hints`
（`:270`）拼成一条；沙箱陷阱 `Some(_)` 时只在表里还留着 `bash`/`bash_bg`/`grep`/`find` 之一才出。

**三条 spawn 路线**：
- `Exec::spawn`（`launch.rs:345`）：async；沙箱臂走 `spawn_blocking`（吸收 `Sandbox::spawn` ≤2 s 阻塞）。
- `Exec::spawn_sync`（`launch.rs:336`）：同步，`background.rs::start_with_exec` 用（`BackgroundTasks::start` 是同步签名）。
- 直通臂：`spawn_plain`（`:436`）`tokio::process::Command` + `kill_on_drop(true)`（`:443`）；
  `spawn_plain_sync`（`:355`）`std::process::Command`。**两条都走 `detach_from_terminal`**：
  `pre_exec` 里 `setsid()` —— 新会话 + 新进程组（组杀（`kill(-pgid)`）仍覆盖孙进程），
  且不再挂控制终端 ⇒ 子进程打不开 `/dev/tty`（否则 ssh 主机密钥提示那类直写会绕过管道、把 TUI 的 alt-screen 画面冲乱）。
  沙箱臂同样：macOS `pre_exec` 与 Linux `child_setup::setup_stdio` 都是 `setsid()`。

**拒绝归因**：`bash.rs:231` 的 `with_denied_notice` 在 `exec.sandbox()` 与 `exit_code` 都有值且
`sb.classify_output(code, child.blocked(), stderr)` 归为 `ExitReason::Denied` 时，向 `result.content`
追加 `sandbox denied: {message} — the sandbox only permits writes inside the workspace root and temp dirs;
to allow more, ask the user to switch to read-write (sandbox = "rw" in config.toml).`。`Program(code)` / `Ok` 走原路。

**Linux 判据含 stderr**：`sh`/`touch` 被 Landlock 拒时退 1/2（不是 126），只靠退出码认不出，
所以 `LinuxSandbox::classify_output` 在 `classify_exit` 之外再匹配 stderr 的 EACCES/EPERM 文案：
英文 `Permission denied` / `Operation not permitted` 两条固定，加上生效 locale（`LC_ALL > LC_MESSAGES > LANG`）
经 `newlocale` + `strerror_l` 得到的译文（中文环境是「权限不够」），所以不依赖 `LC_MESSAGES=C`。

**`TMPDIR` 默认填充**：Linux 默认不设 `TMPDIR`，而 seabox 子进程不继承父环境 ⇒
`snapshot_env` 在 `TMPDIR` 缺失/空串时补 `std::env::temp_dir()`（`fill_default_tmpdir`），
否则 `touch "$TMPDIR/x"` 退化成 `/x` 被拒。

**`! command` 与子 agent**：`app_loop::run` 收 `mut exec: Exec`（`:254`），`run_shell_tool`
（`:1386`）用 `BashTool::new(cwd).with_exec(exec.clone())`；`/resume` 换工作区时 `apply_resumed_workspace`
（`:1521`）与 `apply_agent_switch`（`:1584`）把 `*exec = built.exec`（沙箱写根绑 workspace）。
子 agent 侧 `SubagentSetup.exec`（`subagent.rs:900`）经 `with_exec` 注入，`child_tools`（`:1343`）改为
收 `exec: &Exec` 并调 `toolset::build_tools_using_exec`（`toolset.rs:218`，不重新 `Exec::detect`）。

## 环境变量

| 变量 | 取值 | 语义 |
|---|---|---|
| `~/.yushan/config.toml` 的 `sandbox` 键 | `rw`（默认）/ `ro` / `off` | 档位；trim + 小写归一；空串视为未设；非法值 / 非字符串丢弃并记一行日志并回落 `rw` |
| `~/.yushan/config.toml` 的 `sandbox_credential_paths` 键 | 字符串数组 | 沙箱凭据拒绝清单（macOS 生效）；逐项 trim 后非空才收；非数组 / 含非法项 ⇒ 整键丢弃并记日志、回落默认清单（非空集，安全侧）；未给 ⇒ 默认清单（不含 `~/.ssh`） |
| CLI `--no-sandbox` | ⇒ `over = Some("off")` | 优先级最高（压过 `config.toml` 的 `sandbox`），但**只读内置角色 `plan` 除外** —— 它恒 `ro`；不进 `--help` 之外任何输出 |
| `/sandbox off\|on` | ⇒ 会话级改 `over` | 不写盘、仅本会话生效；`off` = 等同 `--no-sandbox`，`on` = 清除覆盖回到 `config.toml` 档位（`plan` 恒只读，`/sandbox off` 会被拒） |

`off` 是用户显式要求 ⇒ 直通且**不出**任何提示（`launch.rs:286`、`toolset.rs:1028` 的用例夹住）。

## 不变量

- **关闭态逐字节不变**：`--no-default-features` 下 `ys-seabox` 不在依赖图；工具表、系统提示逐字节不变。
- **默认档位 = workspace 读写 + 网络放通**（两平台一致）：Linux 不 `unshare-net`、`seccomp_deny_nrs` 空；macOS 在 `build_config` 显式 `with_mac_net(NetAccess::All)`。
- **凭据拒绝清单默认放行 `~/.ssh`**（其余 7 项仍拒）：`ys_tools_basic::default_credential_paths` 去掉它，否则 git 的 SSH 握手读 `known_hosts` / 私钥被拒（`hostkeys_foreach failed … Operation not permitted`）。清单可经 `config.toml` 的 `sandbox_credential_paths` 整份替换。
- **每 workspace 只构造一次沙箱**（M8）：`Exec::detect_with_credentials` 在装配期一次（`toolset.rs:187`），
  `Exec` 是参数（`with_exec`），不是 `OnceLock` 全局；`app_loop` 与子表都复用那一份。
- **权限配置启动后不可变**（硬约束，见 `docs/design.md` §2「安全能力作为可选组件」）：
  权限配置（读写根 / 网络 / 凭据拒绝清单）是启动时定死的一组配置；`/cd`、`bash` 的 `worktree` 入参
  只改**工作目录**，**不得**重算或替换它。已落地（`docs/arch/permission-immutability-and-friction/`）：
  - `/cd` 、`/resume`、`/agent`、技能重扫都**不**再换执行器：`rebuild_agent` 只返回重建出的 `Exec`，
    只有人敲的 `/sandbox` 采用它（`Ok(built_exec) => self.exec = built_exec`）。
  - `bash` / `bash_bg` 的 `worktree` 入参**只换 cwd**：`Exec::for_workspace` 已删除，收窄为私有的
    `with_policy`（只给 `/sandbox` 换档位，写根不变）；受管树落 `<仓库根>/.yushan/worktree/<名>`，
    树的 gitdir 本就在写根内。
  - `git_dirs_outside` 已删除（它从 `<ws>/.git` 现读 `gitdir:` 当写根 —— 指针文件可被改写，
    指向 `/` 时写根变 `/`）；换成**不读文件的路径推导** `derived_repo_root`：cwd 形如
    `<X>/.yushan/worktree/<名>` 时写根补上 `<X>`。
  - `ProbeKey` 去掉 `workspace`：换工作区不重探、不重造沙箱。
  - 宿主 `git` 调用加 `-c core.fsmonitor=false -c core.hooksPath=/dev/null`（仓内 `.git` 可写，
    模型改得了 `core.fsmonitor` / hooks，宿主 git 不得执行它们）。
  - 文件类工具（`read`/`write`/`edit`/`ls`/`view_image`）不再在宿主进程里直接 `tokio::fs`：
    请求交给受沙箱约束的子进程（`ys-agent __fsop`），权限由内核按启动期策略裁决。
- **`StdioTarget::Piped` 必先 `drop(take_stdin())`**：`spawn_sandbox`（`launch.rs:499`）与
  `spawn_sandbox_sync`（`:398`）都在 spawn 后立刻关掉 stdin 写端，否则子进程读 stdin 挂起
  （`launch.rs:1008`/`:1041` 两条用例夹住）。
- **`Fds` 臂的 stdin 显式接 `/dev/null`**：seabox `Fd { stdin: -1 }` 是「不改该流」= 继承 agent 的 fd 0；
  `sandbox_stdio`（`launch.rs:417`）开 `/dev/null` 并返回该 `File` 作为守卫，`_devnull` 必须活到 spawn 返回
  （seabox 在 spawn 时自己 dup 这三个 fd）。
- **`SpawnSpec::stdio` 只有 `Piped` / `Fds` 两臂**：不调 `CommandSpec::with_timeout`（`spawn` 路径不读 `spec.timeout`）。
- **环境快照一次**：`snapshot_env`（`launch.rs:533`）在构造期冻结；非 UTF-8 走 `to_string_lossy`
  不 panic（`snapshot_env_from`，`:538`）。运行期 `set_var` 的变量进不了沙箱子进程。
- **超时/中止整组杀**：`bash.rs:436` 的 `terminate` 对 `Child::Plain` 先 `kill_process_group`，沙箱臂
  `kill()` 本身就是整组杀；`Child` 被 drop 时 `Plain` 靠 `kill_on_drop` 兜底。
- **`ocr` 在沙箱内**：`ocr/mod.rs:264` 的 `run_bounded` 第四调用点走 `self.exec`；
  默认 `unsandboxed`（单测直通），**装配期由 `plugin.rs` 注入同一份 `Exec`**（与 `grep`/`find` 同形）。
- **文件类工具在子进程里**：`read`/`write`/`edit`/`ls`/`view_image` 经 `FsRunner`（`fsop.rs`）
  把请求交给 `<current_exe> __fsop <op> <abs> …`（受沙箱约束的子进程），权限由内核按启动期策略裁决。
  请求走 argv（`spawn` 忽略 `CommandSpec::with_stdin`），大内容（`write` 正文）走临时文件。
  子进程的退出码是唯一判据（`EXIT_DENIED = 2` / `EXIT_NOT_FOUND = 3`）—— 不靠猜 stderr 文案。
  未注入 `FsRunner`（测试二进制 / 无沙箱）⇒ 工具保留进程内直通（`InProcessFsRunner`）。
  **fail-closed**：沙箱开着、但生产里 `current_exe()` 失败（拿不到自身路径、起不了 `__fsop` 子进程）
  ⇒ `DeniedFsRunner`（每次操作都报错 + 给 `/sandbox off` 退路），不得静默退回进程内。
  「测试二进制」与「生产拿不到路径」靠 `fsop::exe_step_ran()` 区分：`main` 跑过那一步就置位。
- **`ys-agent` 不认识 `ys_seabox` 类型**：只经 `ys_tools_basic::Exec` 的 API（`with_exec` / `sandbox()`）。
- **沙箱用例的前置探针 `sandbox_applicable()`**（`ys_seabox::sandbox_applicable` / `ys_tools_basic::sandbox_applicable`）：
  真跑一次 `sandbox-exec -p '(version 1)(allow default)' /usr/bin/true`，退出码 0 才算可用。
  外层已套沙箱时（测试自己跑在沙箱里）嵌套 apply 被拒为 `Operation not permitted`，
  `Exec::sandboxed` 仍能构造成功、但 spawn 一律 exit 71 ⇒ 这批用例前置跳过，不报假失败。
  Linux 侧恒 `true`（Landlock 无嵌套限制）。**Windows 侧仍恒 `false`**（真探测没接上，见 `docs/design-final/windows.md` §3.2），
  ⇒ 靠它当守卫的沙箱用例在 Windows 上一律跳过。
- **进程存活探测不 spawn `ps`**（`ys_tools_basic::proc_state`）：`kill(pid, 0)` + `proc_pidinfo(PROC_PIDT_SHORTBSDINFO).pbsi_status == SZOMB`（Linux 读 `/proc/<pid>/stat`），
  命令行用 macOS 的 `sysctl(KERN_PROCARGS2)` / Linux 的 `/proc/<pid>/cmdline`。
  某些受限环境里 `ps` 被拒（`Operation not permitted`）而内核 API 仍可用。
- **`capabilities.rs` 不 print**：提示走 `Outcome` / `hint` → `merge_hints` → 启动期输出。

## 与设计的差别

1. **`AsyncFd::new` 而不是 `AsyncFd::register`**：设计原写 `register`；本仓 `Cargo.lock` 锁 **tokio 1.53.1**，
   它没有 `register` 且 `new` 未弃用（`launch.rs:186` 注释 + `:187` 调用）。升 tokio 1.54 时换
   `unsafe { register }`。已回写 `design.md` §8 D5。
2. **U5 走同步 `Exec::spawn_sync`**：`background.rs::start_with_exec`（`:473`）是同步 API，故新增
   `Exec::spawn_sync`（`launch.rs:336`）与 `spawn_sandbox_sync`（`:385`）；测试用 `Exec::sandboxed(ws, policy)`
   （`:321`）直接指定档位绕开 env / config（`bg_tools.rs:490`/`:533`、`bash.rs:2437`）。
3. **`P1-2` / `P1-3` 的修法已落盘**：`app_loop::run_shell_tool`（`app_loop.rs:1386`）与 `subagent::child_tools`
   （`subagent.rs:1343`）都改成**复用装配期那份 `Exec`**（而非各自 `Exec::detect`）——
   `app_loop::run` 收 `mut exec: Exec`（`:254`），`/resume` / 切角色时 `*exec = built.exec`（`:1521`/`:1584`）；
   `SubagentSetup.exec` / `ChildTask.exec` 经 `with_exec` 注入，`child_tools` 改调 `toolset::build_tools_using_exec`
   （`toolset.rs:218`）。两条回归用例：`run_shell_tool_runs_under_sandbox`（`app_loop.rs:8324`）、
   `parent_bash_runs_under_sandbox`（`assembly.rs:625`）。
4. **`sandbox_stdio` 的 `/dev/null` fd 生命周期**：`sandbox_stdio` 返回 `(StdioConfig, Option<File>)`，
   `_devnull` 在 `spawn_sandbox`（`launch.rs:491`）与 `spawn_sandbox_sync`（`:393`）里必须活到 `spawn` 返回。
   测 `Fds` 臂 stdin 不继承 agent fd 0 靠 `BlockingStdin`（`:1087`）：它把本进程 fd 0 换成「写端不关的管道读端」
   并在 `Drop` 还原，模拟 agent stdin 不是 `/dev/null`。
5. **`with_denied_notice` 文案是档位中立的**：`bash.rs:246-248` 写「the sandbox only permits writes inside the workspace
   root and temp dirs; …switch to read-write」——`ro` 档下 workspace 内也不可写，该句不成立；文案未按档位分叉
   （`ro` / `rw` 共用同一句）。已知不准确，未修。
6. **M5 的判别力在 `TMPDIR` 而非 `PATH`**：清空 env 后 macOS `sh` 内建默认 `PATH` 仍非空 ⇒
   `bash.rs:2733` 的用例断言 `PATH`/`HOME`/`TMPDIR` 三者值非空 + `touch "$TMPDIR/x"` 成功，
   真正抓变异的是 `TMPDIR` 空与 `touch` 失败（`design.md` M5 已注明）。
7. **`ocr` 是计划的「三处 spawn」外的第四处**：`run_bounded` 加尾参后 `ocr/mod.rs:264` 也被迫传 `exec`。
   （原固定 `Exec::unsandboxed()`，已在本轮接上同一份 `Exec`。）
8. **R7 的 debug 日志未落**：设计风险表写「`detect` 成功后记一条 debug 日志（`sandbox=on policy=rw`）」，
   代码里**没有**这条日志（`grep sandbox=on` 空）；「用了就生效」的可观测性当前只由 M9 单测与 hint 承担。
9. **测试数（实跑，2026-12-29 macOS arm64）**：`cargo test -p ys-tools-basic --lib` ⇒
   `385 passed; 0 failed; 0 ignored`；`cargo test -p ys-agent --bin ys-agent` ⇒
   `893 passed; 0 failed`；`./scripts/par-test.sh` ⇒ 74 个测试二进制全绿（哈希锚已删，不再有指纹红）；
   workspace 合计 3622 条用例（`cargo test --workspace -- --list`）。
10. **Linux 侧未实测**：`ys-seabox check`、`/dev/null:rw` 单文件 Landlock 规则是否生效（Landlock 是 path-beneath）
    仍需在 Linux 机器 / CI 上确认；`build_config_linux_has_baseline_and_workspace_rules`（`launch.rs:893`）
    只断言规则集含四锚与权限位，不验内核行为。macOS 侧 `spike.md` 已实测（5/6 步 PASS，Linux 步 SKIP）。
    **2026-12-22 补（Linux ABI v7 实测）**：跨目录树 `rename`/`link` 在 `rw` 档需要 `Refer` ——
    缺它时内核回 EXDEV（“无效的跨设备链接”），直接后果是 `cargo build` 这类「写临时目录 → rename 到位」
    的工具跑不起来。已把 `Refer` 收进 `rw` 预设（`ro` 不变宽），且 `build_ruleset` 按 ABI 裁剪未授予权限位
    （ABI v1 无 `Refer`，不裁会 `add_rule` 报 EINVAL）。

## 测试覆盖（S3 层，`#[cfg(feature = "sandbox")]`）

| 层 | 用例 | 断言 |
|---|---|---|
| `launch.rs` | `resolve_policy_priority_is_over_env_config_default` / `resolve_policy_off_disables_sandbox` / `resolve_policy_invalid_value_is_err` | 优先级、`off`、非法值 `Err` |
| `launch.rs` | `detect_off_env_gives_unsandboxed_without_hint` / `detect_invalid_env_value_reports_hint` | `off` 无提示；非法值有提示 |
| `launch.rs` | `build_config_linux_has_baseline_and_workspace_rules` / `build_config_macos_preset_workspace_and_write_roots` | 四锚规则 + preset/写根 |
| `launch.rs` | `build_config_linux_adds_worktree_git_dirs_only` / `sandbox_allows_git_add_in_linked_worktree` | linked worktree 的 gitdir 与 common dir 可写；无 `.git` 指针不多规则；沙箱内 `git add`/`commit` 通 |
| `launch.rs` | `detect_then_spawn_echo_under_sandbox` / `sandbox_piped_stdin_is_closed_so_reader_exits` / `sandbox_fds_target_stdin_is_devnull_so_reader_exits` | 沙箱内 spawn、stdin 关写端 / `/dev/null` |
| `bash.rs` | `sandbox_denies_write_outside_workspace` / `sandbox_allows_write_inside_workspace` | `ro` 外写有 `sandbox denied:`；`rw` 内写无 |
| `bash.rs` | `sandbox_allows_cross_directory_link` | `rw` 能跨目录树 `link`（需 `Refer`）。用 `ln` 而不用 `mv`：`mv` 遇 EXDEV 会回退成复制+删原件而报成功（假绿） |
| `bash.rs` | `sandbox_large_output_keeps_only_the_tail` / `sandbox_timeout_kills_and_reaps_the_child` / `sandbox_timeout_hands_off_to_background_when_mounted` / `sandbox_abort_kills_the_process_group` / `sandbox_env_has_path_home_tmpdir_and_tmpdir_is_writable` | M2/M3/M4/M5 |
| `bg_tools.rs` | `a_sandboxed_bg_command_runs_and_writes_its_output_file` / `a_sandboxed_bg_command_cannot_write_outside_the_workspace_in_ro` | U5 后台沙箱路径 |
| `ys-agent` | `sandbox_hint_is_merged_into_returned_hint` / `sandbox_config_value_reaches_detect` / `bash_tool_in_table_runs_under_sandbox`（`toolset.rs`）、`parent_bash_runs_under_sandbox`（`assembly.rs:625`）、`parent_bash_can_link_across_dirs_under_sandbox`、`run_shell_tool_runs_under_sandbox`（`app_loop.rs:8324`） | 提示并入、config 值到达、父表 / `! command` 都挂上沙箱、`rw` 档能跨目录 link |
| `config.rs` | `test_sandbox_parsed_from_config` / `test_sandbox_invalid_value_logs` / `test_sandbox_policy_reads_config` | 档位解析、非法值记日志、`sandbox_policy()` |
| `ys-seabox` | `classify_output_test.rs`（6 条） | macOS marker / 0 退出仍 `Denied` / 65 两态 / 1 无 marker |

## 相关文档

- 设计：[`docs/arch/seabox-feature-isolation/design.md`](../arch/seabox-feature-isolation/design.md)
- 决策：[`docs/adr/0080-seabox-feature-isolation.md`](../adr/0080-seabox-feature-isolation.md)
- 质量分析：[`docs/arch/seabox-feature-isolation/review.md`](../arch/seabox-feature-isolation/review.md)
- 0 号 spike：[`docs/arch/seabox-feature-isolation/spike.md`](../arch/seabox-feature-isolation/spike.md)
- 执行计划：[`docs/exec-plans/completed/2026-12-17-seabox-sandbox-feature.md`](../exec-plans/completed/2026-12-17-seabox-sandbox-feature.md)
- 同族 as-built：[`docs/design-final/search-tools.md`](./search-tools.md)（`run_bounded` 的上限与 `stop` 口径）
