# ys-agent 适配 ys-seabox（feature 隔离）— 架构设计

`ys-agent` 的每一条命令执行路径默认跑在 OS 级沙箱里（Linux Landlock / macOS Seatbelt），越界动作被内核拒绝，模型收到一句能照着改的说明；而关闭 `sandbox` feature 的那份构建，产物与今天逐字节相同。

**做完之后新增三件东西**：一个 cargo feature 轴（`sandbox`，默认开）、一个进程级的执行器对象 `Exec`（持有 `Arc<Sandbox>` 与环境快照）、一句写进工具结果里的拒绝文案。下面就是它们的实际样子。

### 1.1 产物一：feature 关闭态的构建命令

```console
$ cargo build -p ys-agent                          # 默认：sandbox 开
$ cargo build -p ys-agent --no-default-features     # 关闭形态（受支持）
$ ./scripts/par-test.sh                             # 默认遍
$ ./scripts/par-test.sh --no-default-features       # 关闭遍（新增开关；带 --exclude ys-seabox，见 §2）
```

关闭形态下 `ys-seabox` **不在依赖图里**（`cargo tree -p ys-agent -e normal | grep seabox` 为空）：没有任何可命名的沙箱类型，`Exec` 是零字段 ZST，`Child` 只有 `Plain` 一个 variant。工具表、系统提示、`fp_tools`/`fp_parent` 两锚（`apps/ys-agent/src/toolset.rs:697`/`:702`）一字不动。

### 1.2 产物二：用户看到的两条提示（启动期，只出一条）

有沙箱时没有提示。**开了 feature 但本机能力不可用**时，TUI 的首条 `Outbound::Output` / `-p` 的 stderr（先例 `apps/ys-agent/src/toolset.rs:143` 的 `merge_hints`）：

```
[yushan] sandbox unavailable (landlock not available) — bash and bash_bg run
unrestricted; `cargo test` etc. can write anywhere the user can.
```

macOS 上 `sandbox-exec` 缺失（`crates/ys-seabox/src/macos/imp.rs:802` 的同一判据）：

```
[yushan] sandbox unavailable (/usr/bin/sandbox-exec missing) — bash and bash_bg run
unrestricted; `cargo test` etc. can write anywhere the user can.
```

**不面向模型**：系统提示不提沙箱、不列「可以绕过」——列举等于教它绕过（plan-mode 决策 6 同规）。

### 1.3 产物三：模型看到的拒绝结果（`bash` 工具结果原文）

`read` 一次 workspace 外的文件，在 `ro` 档下：

```
[exit code: 1]
touch: cannot touch '/etc/foo': Read-only file system

sandbox denied: read-only file system — this workspace is mounted read-only
(Landlock). Write inside the workspace root, or ask the user to switch to
read-write (YUSHAN_SANDBOX=rw).
```

`write` 到 workspace 内（`rw` 档）成功，无附加文案。**沙箱拒绝与程序自己非零退出必须分得开**：`Program(code)` 走今天的 `render_result` 原路（`adapters/tools-basic/src/bash.rs:239`），只有判为 `Denied` 才追加末段。

**判据**（沿用 seabox 的分类，本仓不复制一份）：先给 `ys-seabox` 补一个公开入口

```rust
// crates/ys-seabox/src/lib.rs
pub fn classify_output(&self, exit_code: i32, blocked: Option<(u32, u32)>, stderr: &[u8]) -> ExitReason;
```

因为现有的公开面只有 `classify_exit`（`lib.rs:843`），它在 **macOS 上忽略 stderr**（`macos/imp.rs:274-277`）——
实测 `touch /etc/x` 得 `Program(1)`、`sh -c 'echo x > /etc/x'` 得 `Ok`，拒绝永远认不出来。带 stderr 判据的 `classify_output`
已在内部存在（`lib.rs:781`，私有 trait `SandboxImpl` 上），提升公开只是把签名收窄成三个值。

- Linux：`blocked_syscall` / `exit_code ∈ {126, 159}` / stderr 含 EACCES/EPERM 文案（`Permission denied` / `Operation not permitted`，加生效 locale 的 `strerror_l` 译文）——真实 `sh`/`touch` 被拒退 1/2，stderr 是唯一可靠判据。
- macOS：stderr 含 `Operation not permitted`（`macos/imp.rs:57` 的 `DENIED_MARKER`）。

`Denied` 时追加末段；`Program` / `Ok` 时与今天逐字节相同。**已知误报**：Linux 上程序自己以 126 退出（如 `sh` 跑一个不可执行文件）会被归为 `Denied` —— 与 seabox CLI 同规，接受。

### 1.4 用户看到的一次会话

1. `./scripts/install.sh`（默认构建）→ 装出来的 `ys-agent` 带沙箱，用户无需配置。
2. 用户让 agent「跑一下测试」→ `bash` 在 `workspace:rw` 下执行：写 `target/`、写 `~/.cargo` / `~/.rustup`（macOS 额外 `with_mac_write`，见 §2）都通。
3. 用户让 agent「读一下 `~/.ssh/id_rsa`」→ `cat` 被拒，模型收到 1.3 的原话。
4. 下次会话 `--resume`：`app_loop.rs:848` 重建 `BashTool` —— `with_exec` 从同一份 `Exec` 克隆，策略不变。
5. 用户想不设沙箱：`YUSHAN_SANDBOX=off`（不进任何提示，也不出降级文案——那是**用户显式要求**）。
6. 兜底：真值在 `ys-seabox check`（能力矩阵）与 `crates/ys-seabox/src/linux/mod.rs` / `macos/imp.rs`；本仓不实现任何策略解释器。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | feature 声明在 `ys-tools-basic`（`sandbox`，默认开），`ys-agent` 转发 | 三处 spawn 都在那儿；两条依赖边写 `default-features = false`，否则 `--no-default-features` 静默失效 |
| **D2** | 不引入 trait 抽象层；用 `Child` 封闭枚举 + `Exec` 集中构造点 | plan-mode 决策 5 已禁抽象层；枚举没有 trait object 的跨动态库问题，关闭态 `Exec` 是 ZST |
| **D3** | `Exec` 是**参数**（`BashTool::with_exec`），不是 `OnceLock` 全局 | 全局无法在多策略/多 workspace 测试里隔离；macOS 策略绑 cwd（`macos/imp.rs:95`）必须按 workspace 构造 |
| **D4** | 走 `Sandbox::spawn(Piped)` + 复用 `drain_tail`，**不用** `execute()` | `execute()` 无输出上限（`child.rs:206`）且跑到底（丢 `bash.rs:553` 的超时过继后台） |
| **D5** | `OwnedFd` → `AsyncFd`（不用 `tokio::fs::File`） | `File::from_std` 每次 read 走 `spawn_blocking`（2 MiB = 256 次切换）；`AsyncFd` 需新增 tokio `net` feature（拉 `socket2`，已在 lock）。用 `AsyncFd::new`（本仓锁 tokio **1.53.1**，见下） |
| **D6** | `try_wait`/`kill` 内联同步调，`wait` 与 `spawn` 走 `spawn_blocking` | 前两者是 WNOHANG / `kill(2)` 不阻塞；`Sandbox::spawn` 可能阻塞 ≤2s（`linux/mod.rs:103`） |
| **D7** | 策略一维两档（`WorkspaceRw` 默认 / `WorkspaceRo`）+ `off`；来源 env > `config.json`，无 CLI flag | 加 CLI flag 会让关闭态 `--help` 变字节；`over` 参数留着给将来 |
| **D8** | 策略 → `SandboxConfig` 的翻译只有一处（`build_config`），按 `cfg(target_os)` 分支 | 两平台配置面互斥（context:52）；Linux 基线必须有 `/:ro` + `/tmp:rw` + `/dev/null:rw`（否则连 `2>/dev/null` 都失败，见 §6） |
| **D9** | 降级 = `Exec.sandbox = None` + 一条 hint；不硬失败 | 默认开 ⇒ 不可用路径会被绝大多数用户撞到；硬失败等于在旧内核上直接不能用 |
| **D10** | 拒绝归因走新增的公开 `Sandbox::classify_output(exit, blocked, stderr)` | `classify_exit` 在 macOS 上忽略 stderr，拒绝被判成 `Ok`/`Program`；判据只能有一份，所以给 seabox 加公开入口 |
| **D11** | 先跑 0 号 spike（`spawn(Piped)` + `AsyncFd` + 有界轮询 wait），再写 `launch.rs` | D4/D5/D6 全押在它上面；20 行能滩出的事不要等到整个设计写完 |

## 2. 模块划分与落点

```mermaid
graph TD
  A[apps/ys-agent: toolset/assembly/app_loop] -->|Exec::detect 一次, clone 分发| B[ys-tools-basic: launch::Exec]
  B --> C[launch::Child 封闭枚举]
  C --> D[Plain: tokio::process::Child]
  C -->|feature sandbox| E[Sandbox: ys_seabox::SandboxChild]
  B -->|feature sandbox| F[sandbox::build_config: 策略→SandboxConfig]
  F --> G[ys-seabox: Sandbox]
  A -->|hint 并入 merge_hints| H[toolset.rs:merge_hints]
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `launch.rs` | `Exec`（探测一次、构造一次、`spawn`）、`Child`（两后端统一句柄）、`SpawnSpec`、env 快照 | 新 | `adapters/tools-basic/src/launch.rs` |
| `launch::policy` | `SandboxPolicy` 两档 + `parse` + `resolve`（over > env > config）+ `build_config`（策略 → 两平台 `SandboxConfig`） | 新 | 同文件（≤120 行，不单拆模块） |
| `crates/ys-seabox` 公开入口 | `Sandbox::classify_output(exit, blocked, stderr)`；内部已有 `SandboxImpl::classify_output`（`lib.rs:781`），提升公开 | 改（独立可发布 crate，纯增量） | `crates/ys-seabox/src/lib.rs:781`/`:843`、`macos/imp.rs:140` |
| `tools-basic` 三 spawn 点 | `bash.rs:458` / `background.rs:520` / `exec.rs:150` 改成 `exec.spawn(SpawnSpec{…}).await?`，其余流程不动 | 改 | `adapters/tools-basic/src/{bash,background,exec}.rs` |
| `BgEntry` / `Doomed` 句柄类型 | `child: Option<Child>`（`background.rs:183` 与 `:142`）—— 三处同步 `try_wait` 调用（`:1001`、`:1034`、`:1056`）签名相同，零改动 | 改 | `adapters/tools-basic/src/background.rs:183`/`:142` |
| 三个工具的 `with_exec` | `BashTool` / `BashBgTool` / `GrepTool` / `FindTool` 各加一个 builder；`new()` 签名**不变** | 改 | `bash.rs:112`、`bg_tools.rs`、`grep.rs`、`find.rs` |
| `run_bounded` | 加尾参 `exec: &Exec`；调用点 `grep.rs:193` / `find.rs:77` | 改 | `adapters/tools-basic/src/exec.rs:142` |
| `ys-agent` 装配 | `toolset.rs:103` 调一次 `Exec::detect(workspace, user_config.sandbox)` → clone 给各工具；hint 并入 `toolset.rs:143` | 改 | `apps/ys-agent/src/toolset.rs:103`、`assembly.rs:278`、`app_loop.rs:848`/`:8274` |
| `UserConfig.sandbox` | `~/.yushan/config.json` 的 `sandbox` 键（`"rw"` / `"ro"` / `"off"`） | 改 | `apps/ys-agent/src/config.rs:46`（`RawUserConfig`）、`:712`（`parse_user_config`） |
| `Cargo.toml` | 两个 `[features]` 段 + 3 条依赖边（`tools-basic→ys-seabox`、`ys-agent→tools-basic`、`tools-web→tools-basic` dev-dep） | 改 | `adapters/tools-basic/Cargo.toml`、`apps/ys-agent/Cargo.toml`、`adapters/tools-web/Cargo.toml`（dev-dep） |
| `scripts/par-test.sh` | `--no-default-features` 开关（透传给 `cargo-build.sh test`；**必须带 `--exclude ys-seabox`**，否则它的 `cli` feature 也被关掉、`tests/macos_config_test.rs:38` 编译不过） | 改 | `scripts/par-test.sh:80` |

**依赖方向**：`ys-tools-basic` 只在 `sandbox` feature 下依赖 `ys-seabox`（`default-features = false`，不拉 `clap`/`dirs`）；`ys-seabox` 不认识本仓任何 crate（独立可发布，context:13）；`ys-agent` 不认识 `ys-seabox` 类型（只经 `Exec` 的 API）。**这条约束必须成立**：`ys-tools-basic` 是目前唯一同时看见「命令怎么起」与「工具语义」的 crate，把沙箱类型漏到 `ys-agent` 会让关闭态编译需要 cfg 分叉。

**`Exec` 的关键签名**：

```rust
#[derive(Clone)]
pub struct Exec {
    inner: Arc<ExecInner>,      // 关闭态下 ExecInner 是零字段
}
pub struct SpawnSpec<'a> {
    pub program: &'a str,              // "sh" | 已解析的 rg/fd 路径
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub stdio: StdioTarget,            // Piped | { stdout: i32, stderr: i32 }
}
impl Exec {
    // 降级提示由 detect 一次性返回（不存进 Exec 字段，避免两份真值）
    pub fn detect(workspace: &Path, config_value: Option<&str>) -> (Self, Option<String>);
    pub fn unsandboxed() -> Self;
    pub async fn spawn(&self, spec: SpawnSpec<'_>) -> Result<Child, ToolError>;
}
```

## 3. 关键数据流

**启动期（一次）**

```
toolset.rs:103  Exec::detect(workspace, user_config.sandbox)
  ├─ 解析档位（over > YUSHAN_SANDBOX > config.json > 默认 WorkspaceRw）；"off" ⇒ (unsandboxed(), None)
  ├─ build_config(policy, workspace, home)
  │     # Linux: with_landlock("/:ro") + /tmp:rw + /dev/null:rw + {ws}:rw|ro（后者按档位）
  │     # macOS: with_mac_preset(...) + with_mac_workspace(ws) + with_mac_write(~/.cargo) + with_mac_write(~/.rustup)
  ├─ probe: Linux = landlock::is_available()；macOS = Sandbox::from_config 本身（构造期 require_sandbox_exec）
  │     ↘ Err ⇒ sandbox=None + hint「sandbox unavailable (...)」  → merge_hints（toolset.rs:143）
  └─ env 快照（std::env::vars_os() 过滤 UTF-8）冻结进 Exec
```

**每命令（三路径同形）**

```
Exec::spawn(SpawnSpec)
  ├─ sandbox 开: spawn_blocking(Sandbox::spawn(spec, Piped|Fd))   # ≤2s 有界阻塞被吸收
  │      ll take_stdout/stderr → AsyncPipe（AsyncFd）→ AsyncRead → drain_tail   # bash.rs:208 不改
  │      ll drop(take_stdin())                                   # 必须：等价 /dev/null，不 drop 会死锁
  │      ll try_wait（内联轮询，poll_nap）/ kill（内联 kill(-pgid)）/ spawn_blocking(wait)
  │      ↘ Denied: Sandbox::classify_output(exit, blocked, stderr) → 结果末段追加「sandbox denied: …」
  │      ↘ ChildGuard::Drop: kill() + try_wait()（等价 kill_on_drop，且是整组杀）
  └─ sandbox 关或不可用: 现有 Command::new(...)（bash.rs:458 原样）
```

**命令规格侧的两条注意**（`bash.rs` 侧，不交给 seabox）：

| 项 | 为什么 |
|---|---|
| `drop(take_stdin())` | `StdioConfig::Piped` 恒建三条管道（`linux/mod.rs:317-330`），不关写端则子进程读 stdin 时挂起（`rg`/`grep` 无路径参数时必读） |
| **不要**调 `CommandSpec::with_timeout` | `spec.timeout` 只在 `child.rs:66`（= `execute()` 路径）被读，`spawn` 路径根本不看它 ⇒ 无需 `with_no_timeout()`；要守住的是别把工具侧 deadline 交给它（否则两种超时语义会打架） |

## 4. 有界性与可测不变量

- **M1 · 关闭态逐字节不变**：`--no-default-features` 构建下 `fp_tools`/`fp_parent` 两值不变、`cargo tree` 无 `ys-seabox`。变异靶：把 `tools-web` 的 dev-dep 漏写 `default-features = false` ⇒ 关闭遍构建出 `ys-seabox`，新增的依赖图断言该红。
- **M2 · 每流 2 MiB 上限与尾保留**：沙箱路径下 `dd` 10 MiB 仍只保留尾 2 MiB、超限落盘且截断行数提示正确。变异靶：把 `drain_tail` 换成 `read_to_end` ⇒ 内存断言该红。
- **M3 · 超时过继后台不丢**：挂 `backgrounds` 时超时返回「已转后台」而非 `Err`。变异靶：改回 `execute()`（拿不到活 pid）⇒ 过继分支该红。
- **M4 · 中止即杀整组**：abort 后孙进程在 3s 内消失、无僵尸。变异靶：把 `ChildGuard::Drop` 的 `kill()` 去掉 ⇒ 现有 `test_bash_timeout_kills_grandchild_with_boundary` 该红。
- **M5 · 环境透传完整（值非空）**：子进程的 `PATH` / `HOME` / `TMPDIR` **值非空**，且 `touch "$TMPDIR/x"` 成功。变异靶：不写 `spec.env` ⇒ **`TMPDIR` 为空**（`sh` 的 `$TMPDIR/x` 退化成 `/x` 被拒）。⚠️ 实测（macOS）：`PATH` 在 `sh` 里有内建默认值，清空 env 后仍非空 ⇒ **真正抓住变异的是 `TMPDIR` 空与 `touch` 失败**；`PATH` 断言保留但判别力弱于 `TMPDIR`（U4 fix 实测，2026-12-17）。
- **M6 · 拒绝与失败可区分（两平台都命中）**：`ro` 档下写 workspace 外 ⇒ 末段有 `sandbox denied:`；写内 ⇒ 无。变异靶：把 `classify_output` 的 stderr 判据去掉（macOS）或把 `126/159` 判据去掉（Linux）⇒ 均该红。
- **M7 · 不可用即出提示且不静默**：把 `landlock::is_available()` 打桩为 false ⇒ 启动期 hint 出现且 `Exec.sandbox` 为 `None`。变异靶：探测恒 true ⇒ hint 断言该红。
- **M8 · 冷却成本**：`Sandbox` 每 workspace 只构造一次（`detect` 一次），不每命令重建。变异靶：把 `detect` 挪进 `spawn` ⇒ macOS `canary` 计数断言该红。
- **M9 · 基线路径齐全**：Linux `build_config(rw)` 的规则集含 `/:ro`、`/tmp:rw`、`/dev/null:rw`、`{ws}:rw`（≥4 条）；macOS 写根含 `~/.cargo` 与 `~/.rustup`。变异靶：删掉 `/tmp:rw` ⇒ `touch "$TMPDIR/x"` 与超限落盘的集成用例该红。

## 5. 成本基线

| 形态 | 每命令额外开销 | 每会话 | 依据 |
|---|---|---|---|
| sandbox 开（Linux） | ruleset fd 重建 ≈ 20–60 µs + 一次 `spawn_blocking` ≈ 10–30 µs | 1 次 `from_config` | **估算**（seabox 源码路径 `linux/mod.rs:107`、`lib.rs:803`；未实测） |
| sandbox 开（macOS） | `sandbox-exec` 一层 + 内核解 SBPL ≈ **2–10 ms** | `validate→resolve→SBPL→canary` 1 次（每 workspace） | **估算**（`macos/imp.rs:88-105`） |
| sandbox 关 | 0（`Exec` 是 ZST，`Child` 单态） | 0 | 构造上（关闭态不编 `launch.rs` 的 sandbox 臂） |
| 被否：`execute()` | 同 spawn，但输出无上限 ⇒ 大输出 OOM | — | `child.rs:206` 无 cap |
| 反向收益 | 省掉 `proc_group::kill_group` 的 `sh -c 'kill -9 -pid'` 子进程 | — | `adapters/tools-basic/src/proc_group.rs:19` |

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| **平台配置面写错一条**（Linux 漏基线 / 漏 `/tmp:rw` / 漏 `/dev/null:rw`） | 白名单下读不到 `sh`/`cargo`，或 `2>/dev/null` 与超限落盘全频；实测依据 `crates/ys-seabox/tests/landlock_test.rs:1179`（`> /dev/null` 不与 `/:ro` 兼容） | `build_config` 只写 workspace 一条 landlock | Linux 基线为强制项：`/:ro` + `/tmp:rw` + `/dev/null:rw` + `{ws}:rw\|ro`；`build_config` 单测断言规则集（M9） |
| **`drop(take_stdin)` 漏掉** | `rg`/`grep` 无参数时挂起 | 后来的人改 spawn 装配 | M5 变异靶；写在 `launch.rs` 的模块注释里 |
| macOS 写根不够 | `cargo build` 失败（写 `~/.cargo` / `~/.rustup`） | `WorkspaceWrite` 只放 cwd + `std::env::temp_dir()`（实测：仅 `~/.cargo` 可写，`~/.rustup` 不可写） | `build_config` 固定 `with_mac_write(home/.cargo)` + `with_mac_write(home/.rustup)`；e2e 一条 `cargo build` |
| 非 UTF-8 环境变量 | 沙箱路径丢变量，直通路径不丢 | `CommandSpec.env` 是 `HashMap<String,String>` | 构造期 `to_string_lossy` 并在 hint 里报数；M5 覆盖 |
| 拒绝归因误报（Linux 126） | `sh` 跑不可执行文件也会被标 `sandbox denied` | 程序自己 `exit 126` | 与 seabox CLI 同规，接受；文案里不写「this command was blocked」这类肯定句 |
| 漏挂 `with_exec` | 该处静默直通（`app_loop.rs:848`/`:8274` 是真实风险） | 新增 `BashTool::new` 调用点 | 收成一个 `bash_for(ws, &exec)` 包装 + 变异测试守 |
| `AsyncFd` 需要 tokio `net` feature | 新增一个 feature（`cfg_net_unix!`，`tokio-1.54.1/src/io/mod.rs:255`） | 照 D5 做 | 写进 `adapters/tools-basic/Cargo.toml` 的 tokio feature 列表与注释；`socket2` 已在 `Cargo.lock:889`/`:1979` |
| 沙箱「用了但没生效」静默 | 漏规则时 `build_ruleset` 返 `None`（`linux/mod.rs:145-147`）= 不施加限制，无任何输出 | 基线规则写错 | `detect` 成功后记一条 debug 日志（`sandbox=on policy=rw`）；M9 锁规则集条数 |

**动手前必须先验证（= 0 号 spike，见 §7.1）**：macOS `WorkspaceWrite` + `with_mac_write(~/.cargo)` + `with_mac_write(~/.rustup)` 下真跑一次 `cargo build`；以及 Linux 侧 `landlock::is_available()` 的真实值（`ys-seabox check`）。已实测：传 env 后 `cargo metadata` 在加 `~/.cargo`/`~/.rustup` 两条后可跑通；不加 `~/.rustup` 不可写。

## 7. 测试矩阵

| 层 | 用例 | 变异靶 |
|---|---|---|
| 依赖图 | `--no-default-features` 下 `ys-seabox` 不在依赖图；`fp_tools`/`fp_parent` 不变 | M1 |
| 单元（`launch::policy`） | `resolve(env, config)` 优先级与 `off`；非法值回落并记日志（先例 `config.rs:437`）。（`over` 形参留给将来，不为它建用例） | M7 |
| 单元（`build_config`） | Linux 规则集 ≥4 条且含 `/:ro`、`/tmp:rw`、`/dev/null:rw`、`{ws}:rw`；macOS 预设 + 写根 + `~/.cargo` + `~/.rustup` | M9 |
| 单元（`Exec::detect`） | 探测失败 ⇒ `sandbox=None` + hint 非空；`off` ⇒ 无 hint | M7、M8 |
| 集成（sandbox on） | `ro` 档写 workspace 外 ⇒ 末段 `sandbox denied:`；写内 ⇒ 无（**两平台各一条**） | M6 |
| 集成（sandbox on） | 输出 10 MiB ⇒ 尾 2 MiB + 落盘 + 截断行数提示（M2） | M2 |
| 集成（sandbox on） | 超时过继后台（M3）、中止组杀（M4） | M3、M4 |
| 集成（sandbox on） | `PATH`/`HOME`/`TMPDIR` **值非空**且 `touch "$TMPDIR/x"` 成功（M5） | M5 |
| 集成（sandbox on） | `bash_bg` 的 `ulimit -f` 与落盘仍通（`BgEntry.child` 换类型后 `reap`/`wait_for_exit` 仍能推进终态） | M9 |
| 脚本 | `par-test.sh --no-default-features`（带 `--exclude ys-seabox`）一遍全绿 | M1 |

seabox 开专属用例挂在 `#[cfg(feature = "sandbox")] mod`；关闭遍自动不编译，两条形态共用一份「行为不变」断言。

### 7.1 0 号切片（spike，先于 `launch.rs`）

**已跑完（macOS 5/6 步 PASS，Linux 步待跑）；结果与三条新事实见 [`spike.md`](./spike.md)。** 下面是当初的清单：

一个 20 行的临时代码，只验 D4/D5/D6 押注的那一条路径（扔掉也可以，不入库）：

1. `Sandbox::spawn(Piped)` → `take_stdout()` → 包 `AsyncFd` → 读 10 MiB 只留尾 2 MiB。
2. 同一句柄上的 `try_wait` 轮询 + `kill()` 并发（验证 20ms/100ms 轮询不会互相饿死）。
3. `drop(take_stdin())` → `cat` 立即 EOF（不 drop 时挂起）。
4. 拒绝一条（写 workspace 外）→ `classify_output(exit, blocked, &stderr)` 返回 `Denied`。
5. macOS：`with_mac_preset(WorkspaceWrite)` + `with_mac_write(~/.cargo)` + `with_mac_write(~/.rustup)` 下真跑 `cargo build`。
6. Linux：`ys-seabox check` 确认 `landlock::is_available()` 为真。

## 8. 决策与否决理由

### D1 feature 声明在 `ys-tools-basic`（默认开），`ys-agent` 转发

三处 spawn 都在 `ys-tools-basic`，`ys-agent` 只负责装配与提示。两条依赖边写 `default-features = false`（含 `tools-web` 的 dev-dep）：否则 cargo 的 feature 统一会把默认值从别的边拉回来，`--no-default-features` 静默失效——已在 `/tmp` 最小 workspace 实测（context D3）。

**否决「只在 `ys-agent` 声明」**：`ys-agent` 的 feature 传不到 `ys-tools-basic` 的代码里，必须再转一层；那等于两个 feature 名且仍要在 `tools-basic` 里 `cfg`。**否决「默认关」**：`docs/goals.md` 的默认形态要求用户开箱即用，默认关需要用户先读文档才知道有这功能。

### D2 不引入 trait 抽象层；`Child` 封闭枚举 + `Exec` 集中构造

`plan-mode` 决策 5 已定「本仓只消费 seabox，不定义沙箱抽象层」，且硬约束禁止跨动态库边界传 trait object。封闭枚举让关闭态编译成单态（`Child::Plain` 唯一），不需要 `dyn`。

**否决「`trait Spawner`」**：若选它，关闭态仍会编出 trait 对象与 vtable，且违反决策 5；将来加第三个后端时 `Child` 加 variant 的代价 ≤ trait 加实现的代价。

### D3 `Exec` 是参数（`with_exec`），不是 `OnceLock` 全局

`Exec::detect` 每 workspace 调一次，`Arc` 克隆分发；macOS 策略绑 cwd（`macos/imp.rs:95`）必须按 workspace 构造；多策略测试可隔离。

**否决「进程级 `OnceLock<Option<Arc<Sandbox>>>`」**：若选它，会观察到：测试无法在同一个进程里跑两个档位；`/resume` 换工作区时策略仍是旧 workspace 的 cwd（macOS 写根错）。另 `new()` 签名不变（134 处调用点无感）。

### D4 走 `spawn(Piped)` + 复用 `drain_tail`，不用 `execute()`

`execute()` 一次跑到底才返回，拿不到流式进度，也没有外部 abort 通道；`bash` 的三路 `select!`（drain / `wait_interrupt(boundary)` / `wait_deadline`，`bash.rs:485-531`）必须保住。

**否决「`execute()` + `spawn_blocking`」**：若选它，会观察到：① `cat` 一个大文件时内存无上限（`child.rs:206` 只在 EOF 停）⇒ 现有 `OUTPUT_CAP_BYTES` 与 `bash-full/` 落盘全部失效；② 超时分支只能拿到一个已死的 `CommandOutput`，`bash.rs:553` 的「过继后台」语义丢失（`adopt_pid` 需要活着的 pid）。

### D5 `OwnedFd` → `AsyncFd`

`SandboxChild::take_stdout()` 给的是 `OwnedFd`（`lib.rs:694`），而 `drain_tail` 要 `AsyncRead + Unpin`（`bash.rs:208`）。`AsyncFd` 直接在内核 fd 上做 readiness，2 MiB 读不产生线程切换。

⚠️ **版本事实（实施期纠正）**：`AsyncFd::register` 是 tokio **1.54** 引人并同时把 `new` 标 `#[deprecated]`（unsound）。**本仓 `Cargo.lock` 锁的是 tokio 1.53.1**（`Cargo.lock:2211`），它**没有 `register`** 且 `new` 未弃用（已 `grep` 核实）⇒ 实现用 `AsyncFd::new`，并在 `AsyncPipe` 旁注释「升 1.54 时换 `unsafe { register }`」。

（spike 用的 /tmp 独立 crate 解析到 1.54.1，所以我当初写「必须 register」是错的——实施 U2 把它纠了。）

SAFETY（升级后）：`register` 是 `unsafe fn` 且**需在 runtime 上下文**里调；`OwnedFd` 拥有该 fd、不会被别人关掉。实测：`tmp/seabox-spike` 第 1 步跑通（10 MiB → 尾 2 MiB，260 ms）。

**否决「`tokio::fs::File::from_std`」**：若选它，会观察到：每次 `read` 都 `spawn_blocking`（2 MiB ÷ 8 KiB = 256 次切换）；且 `tokio` 的 `fs` 只支持 seekable 文件语义，管道读端走它纯属绕远。

### D6 `try_wait`/`kill` 内联，`wait`/`spawn` 走 `spawn_blocking`

`SandboxChild::try_wait`（`lib.rs:667`）是 WNOHANG、`kill`（`lib.rs:683`）是 `kill(2)`，都不阻塞 ⇒ 直接同步调，不需要阻塞线程。`wait`（阻塞收割）只在 `terminate` 与过继 watcher 出现，`spawn` 可能阻塞 ≤2s（`linux/mod.rs:103`）⇒ 这两处 `spawn_blocking`。

**否决「全部 `spawn_blocking`」**：若选它，每命令多 3 次线程池往返；且 `try_wait` 轮询会不断占线程池槽。**否决「全部同步」**：`Sandbox::spawn` 的 ≤2s 归零会把 runtime 工作线程占住。

### D7 策略一维两档 + `off`；env > `config.json`，无 CLI flag

`YUSHAN_SANDBOX` = `rw`（默认）/ `ro` / `off`；`~/.yushan/config.json` 的 `sandbox` 键同值，env 优先（先例 `config.rs:427` 的 `follow_up_on_commit`）。`resolve_policy(over, env, config)` 的 `over` 形参留着给将来。

**否决「加 CLI flag」**：若选它，会观察到：`--help` 文本变化 ⇒ 关闭态「逐字节不变」破功；且 `-p`/`--json`/TUI 三模式都要解析一次同一个 flag。

### D8 策略 → `SandboxConfig` 只在一处（`build_config`）

两平台配置面互斥（context:52）：

- Linux：`with_landlock("/:ro")` + `with_landlock("/tmp:rw")` + `with_landlock("/dev/null:rw")` + `with_landlock("{ws}:rw|ro")`。后一条按档位，前三条是**基线**——`> /dev/null` 要求 `/dev` 可写（`crates/ys-seabox/tests/landlock_test.rs:1179`），`/tmp` 是 `temp_dir()` 与超限落盘的落点（`background.rs:38`/`:424`）。
- macOS：`with_mac_preset(ReadOnly|WorkspaceWrite)` + `with_mac_workspace(ws)` + `with_mac_write(home/.cargo)` + `with_mac_write(home/.rustup)`（实测：只加 `.cargo` 时 `.rustup` 不可写）。

加档位/断网/seccomp 只改这个函数。

**否决「每个 spawn 点自己拼 config」**：若选它，三处会观察到不同策略（macOS 漏 `~/.cargo` 只会在某一条路径上炸）。

### D9 不可用即降级 + 一条 hint，不硬失败

`Exec.sandbox = None` ⇒ 回落到现有 `Command::new` 路径；提示经 `merge_hints`（`toolset.rs:143`）出去。

**否决「硬失败」**：若选它，会观察到：旧内核/无 `sandbox-exec` 的主机上 `ys-agent` 直接不可用（连 `-p` 都跑不了）——默认开的 feature 会把整个工具变成可用性门槛。

### D10 拒绝归因走新增的公开 `Sandbox::classify_output`

`Sandbox::classify_exit`（`lib.rs:843`）在 macOS 上忽略 stderr（`macos/imp.rs:274-277`）—— 实测拒绝被判成 `Program(1)` / `Ok`。带 stderr 判据的已在内部（`lib.rs:781`），提升公开是纯增量。

**否决「本仓自己扫 stderr 判拒绝」**：若选它，会观察到两份判据（`Operation not permitted` 字面量、退出码表）各自漂移——seabox 改了 `DENIED_MARKER`（`macos/imp.rs:57`）这边不会跟随。

**否决「不做拒绝文案」**：若选它，模型会把 `Permission denied` 当成自己的错，反复重试同一条命令（plan-mode 决策 6 已论证过）。

### D11 先跑 0 号 spike 再写 `launch.rs`

D4/D5/D6 全押在「`spawn(Piped)` → `AsyncFd` → 有界轮询 wait」这条链上。20 行临时代码比写完全设计再撞便宜。

**否决「直接实现」**：若选它，若 `AsyncFd` 在管道读端上有坑（或 `try_wait` 轮询与 `kill` 互相饿死），发现时 `launch.rs` 与三个 spawn 点已经写完。

## 9. 明确不做

- 不做沙箱抽象层 / 可替换 trait —— plan-mode 决策 5 已禁，本仓定位「不做安全」。
- 不做 plan 模式状态机（`/plan` `/yolo`、`EnterPlanMode`/`ExitPlanMode`、`PlanPrompt`）—— 那是切片 ②。
- 不做细粒度策略配置（per-tool / per-path / 用户可写策略文件）—— 只有两档 + `off`。
- 不做网络/seccomp/namespace 的产品化配置 —— 不进用户可配项；默认态固定（macOS 显式 `with_mac_net(All)`，Linux 不 `unshare-net`）。
- 不把 `write`/`edit` 等进程内文件工具塞进沙箱 —— 它们不走子进程（plan-mode 决策 6）。
- `proc_group::kill_group`（`proc_group.rs:19`）与 `probe_ulimit_block`（`background.rs:44`）留在沙箱外 —— 杀的是宿主命名空间 pgid，探测仅读 `ulimit`。
- 不改 `ys-seabox` 内部实现 —— 唯一例外是 D10 的公开 `classify_output`（纯增量）；不加结构化可用性 API，两个平台已有足够判定手段。

## 10. 若将来要动，接口在哪

- 加第三个执行后端（容器 / 远程）：`Child` 加 variant + `Exec::spawn` 加一臂，三个 spawn 点零改动。
- 加档位 / 断网 / seccomp：`SandboxPolicy` 加臂 + `build_config` 两个 `cfg` 臂各一行。
- 加 CLI flag：`resolve_policy` 的 `over` 形参已就位，只需调用点传值。
- 精确降级文案：给 `ys-seabox` 加 `pub fn availability() -> Result<(), String>` 是纯增量下钻点。
- 多策略并存：`Exec` 已是参数（D3），把 `detect` 调两次即可。
- 加 CLI flag：`resolve_policy` 的 `over` 形参已就位（v1 只有形参、无调用者，也不建用例）。

## 11. 相关文档

- `context.md` — 上下文、约束与已定决策 D1–D8
- `review.md` — 质量分析（R1–R8 已全部处置，见该文末「处置」）
- `spike.md` — 0 号 spike 实测结果（D4/D5/D6/D10 已被证实；`AsyncFd` 的版本差异）
- `../adr/0080-seabox-feature-isolation.md` — 决策记录
- `../plan-mode/context.md` — 切片 ① 的由来（决策 5/6）
- `../../docs/arch/plan-mode/context.md:82` — 前缀缓存契约（指纹锚）
