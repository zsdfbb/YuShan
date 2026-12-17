# 0 号 spike 结果（design §7.1 实测）

> 日期：2026-12-17
> 环境：macOS Darwin 27.2.0 arm64（Linux 步跳过）
> 材料：`tmp/seabox-spike/`（临时 crate，`.gitignore` 已忽略 `tmp/`；**不入库**）

## 结果

| 步 | 验什么 | 结果 | 实测数据 |
|---|---|---|---|
| 1 | `spawn(Piped)` → `take_stdout()` → `AsyncFd` → 读 10 MiB 只留尾 2 MiB | ✅ PASS | `total=10485760 tail=2097152 exit=0 elapsed=260ms` |
| 2 | `try_wait` 轮询（20 ms）+ 并发 `kill()` 不互相饿死 | ✅ PASS | `exit=None(信号死) waited=305ms polls=15 kill_cost=42µs` |
| 3 | `drop(take_stdin())` ⇒ `cat` 立即 EOF | ✅ PASS | `take_stdin=true wait=Ok(Some(0))` |
| 4 | 拒绝归因：现有公开面判不出 | ✅ 证实 D10 | `exit=1 stderr 含 "Operation not permitted" 但 classify_exit=Program(1)` |
| 5 | macOS `WorkspaceWrite` + `~/.cargo` + `~/.rustup` 真跑 `cargo build` | ✅ PASS | `exit=0 built=true elapsed=219ms`（`Finished dev profile in 0.17s`） |
| 6 | Linux `landlock::is_available()` | ⏭ SKIP | 本机 macOS；**需在 Linux 上跑 `ys-seabox check`** |

## 新增的三条事实（design 需要更新）

### F1 · `AsyncFd::new` 已弃用（unsound）⇒ 用 `AsyncFd::register`（**仅 tokio ≥ 1.54**）

> **实施期纠正（U2，2026-12-17）**：本仓 `Cargo.lock` 锁的是 **tokio 1.53.1**（`Cargo.lock:2211`），
> 它**没有** `register` 且 `new` **未**标 deprecated（已 `grep -c` 核实）。所以实现用 `AsyncFd::new`，
> 并注释「升 1.54 时换 `unsafe { register }`」。下文说的是 **1.54+ 的事实**，作为升级时的待办。

tokio 1.54.1 把 `AsyncFd::new` / `with_interest` / `try_new` / `try_with_interest` 全标了 `#[deprecated]`：

> unsound due to lack of I/O safety; use `AsyncFd::register` instead
> （`tokio-1.54.1/src/io/async_fd.rs:908-913`）

替代品是 **`unsafe fn register(inner: T)`**（`async_fd.rs:239`），且**必须在 tokio runtime 上下文里调用**（`:247`）。
⇒ `launch.rs` 的 `AsyncPipe::new` 要用 `unsafe { AsyncFd::register(fd) }` 并写明 SAFETY 理由（`OwnedFd`
本身就保证 I/O safety：它拥有该 fd、不会被别人关掉），且调用点得在 async 上下文里（`Exec::spawn` 本来就是 async，满足）。

### F2 · `kill()` 后 `try_wait` 立即得到 `Some`，但退出码是 `None`（信号死）

step 2 实测：`kill()` 后第一次 `try_wait` 就拿到 `Some(ExitStatus)`，但 `st.code() == None`（被 SIGKILL）。
现有 `bash.rs` 的 `outcome` 分支用的是 `status.code()`（`Option<i32>`），语义天然兼容；
但要确认 `render_result` 对 `exit_code: None` 的显示路径与今天一致（今天的 `kill` 路径也是信号死，同一条路）。

### F3 · `elapsed` 数字可作成本基线（估算 → 实测）

| 项 | 原估算 | 实测 | 备注 |
|---|---|---|---|
| 沙箱内 10 MiB `dd` + 排空 + 尾保留 2 MiB | — | **260 ms** | 含 `dd` 自身跑完的时间，不是纯开销 |
| 沙箱内 `cargo build`（hello crate） | 2–10 ms 额外 | **219 ms** | 含 cargo 自身 0.17s；`sandbox-exec` 一层无法单独隔离量 |

— 两项都**不足以**分离出 seabox 的净开销（都是「命令自身时间 + 沙箱时间」的合计）。要分离需对照组
（同样命令走 `Plain` 路径），留给实现阶段的 bench。

## 结论

- **D4 / D5 / D6 三条设计押注全部被实测证实**：`spawn(Piped)` + `AsyncFd` + 轮询/并发 `kill` 可行，且 `kill`
  成本 42 µs（不是瓶颈）。
- **D10 被证实**：`classify_exit` 在 macOS 上确实判不出拒绝（step 4 原样复现），公开 `classify_output` 是必须的。
- **D8 的 macOS 写根清单被证实**：`~/.cargo` + `~/.rustup` 两条够跑 `cargo build`。
- **仍未验的只剩 Linux 一侧**（step 6 + Linux 基线 `/tmp:rw` / `/dev/null:rw` 规则是否生效）—— 需在 Linux 机器或 CI 上跑。
