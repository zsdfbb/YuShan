# seabox 沙箱接入（feature 隔离）执行计划

> **本文件是调度图，不是任务提纲。** 执行单元（unit）由 Phase 2 定稿，Phase 3 直接消费，
> **不再重新合并、不再重算波次**。
> 单元 = 一个可独立验证的**不变量 / 契约**（一组改动 + 让它变绿的那组测试），不是「一个目录」。

## 上下文引用

参考设计计划：`docs/design-plans/2026-12-17-seabox-sandbox-feature.md`
设计来源：`docs/arch/seabox-feature-isolation/design.md`（+ `context.md` / `review.md` / `spike.md`）

## 接口冻结（soft 依赖的前提）

> soft 依赖不阻塞派发，前提是这里列出的签名在 Phase 3 期间**不再变更**。

- `ys_seabox::Sandbox::classify_output(&self, exit_code: i32, blocked: Option<(u32, u32)>, stderr: &[u8]) -> ExitReason` — 新增公开入口，签名已定稿
- `ys_tools_basic::launch::Exec`：`detect(workspace: &Path, config_value: Option<&str>) -> (Self, Option<String>)`、`unsandboxed() -> Self`、`spawn(&self, spec: SpawnSpec<'_>) -> Result<Child, ToolError>`；`Exec: Clone` — 已定稿
- `ys_tools_basic::launch::Child`：`id() -> u32`、`take_stdout() -> Option<Box<dyn AsyncRead + Unpin + Send>>`、`take_stderr() -> Option<...>`、`take_stdin() -> Option<OwnedFd>`、`try_wait() -> io::Result<Option<ExitStatus>>`、`kill() -> io::Result<()>`、`wait(&mut self) -> io::Result<ExitStatus>` — 已定稿
- `ys_tools_basic::launch::SpawnSpec<'a> { program: &'a str, args: &'a [String], cwd: &'a Path, stdio: StdioTarget }`，`StdioTarget::{Piped, Fds { stdout: i32, stderr: i32 }}` — 已定稿
- `ys_tools_basic::launch::SandboxPolicy::{WorkspaceRw, WorkspaceRo}`、`resolve_policy(over: Option<&str>, env: Option<&str>, config: Option<&str>) -> Result<Option<SandboxPolicy>, PolicyError>`、`build_config(policy, workspace: &Path, home: Option<&Path>) -> anyhow::Result<ys_seabox::SandboxConfig>` — 已定稿
- `BashTool::with_exec(Exec) -> Self`、`BashBgTool::with_exec(Exec) -> Self`、`GrepTool::with_exec(Exec) -> Self`、`FindTool::with_exec(Exec) -> Self` — 新增 builder，`new()` 签名**不变**
- `run_bounded(prog, args, cwd, byte_cap, deadline, boundary, exec: &Exec)` — 尾参追加，签名已定稿
- `apps/ys-agent` 的 `UserConfig.sandbox: Option<String>`（来自 `~/.yushan/config.json` 的 `sandbox` 键） — 已定稿
- `YUSHAN_SANDBOX` 环境变量：`rw`（默认）/ `ro` / `off` — 已定稿

## 基线

- **基线 ref**: `2bf09130849bf1f888f9d3d2d1c8b5191af0c412`
- **工作区快照**: `.git/sw-snapshot-2026-12-17-seabox-sandbox-feature.txt`
- **备份分支**: `sw-backup/2026-12-17-seabox-sandbox-feature`（原 HEAD `1c3df41`）
- 用途: review 执行 `git diff <基线 ref> -- <files>` 取字节级证据（含 `??` 新文件）；
  Phase 5 用快照 diff 判定「有无计划外改动」

## 执行单元一览

> 单元数目标 **3–6 个**。`deps` 语法：`U1(hard)` = 必须等 U1 的文件落地；`U1(soft)` = 只需 U1 的接口，不阻塞派发。
> `weight`：S≈8min / M≈20min / L≈35min。**低于 15 分钟的单元必须合并进邻居**。

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | 公开 `Sandbox::classify_output(exit, blocked, stderr)`，两平台拒绝都能命中 | `crates/ys-seabox/src/**` | — | M | deep |
| U2 | `launch.rs`：`Exec`/`Child`/`SpawnSpec`/策略/resolve/build_config 成形，沙箱开与关都能编译 | `adapters/tools-basic/src/launch.rs`, `adapters/tools-basic/src/lib.rs` | U1(soft) | L | deep |
| U3 | feature 轴与依赖边打通：`tools-basic` 声明 `sandbox`（默认开），`ys-agent` 转发，关闭遍可编译 | `adapters/tools-basic/Cargo.toml`, `apps/ys-agent/Cargo.toml`, `adapters/tools-web/Cargo.toml`, `scripts/par-test.sh` | U2(soft) | M | deep |
| U4 | 三处 spawn 走 `Exec::spawn` 且行为语义全保（上限/落盘/过继后台/组杀/env） | `adapters/tools-basic/src/bash.rs`, `adapters/tools-basic/src/exec.rs`, `adapters/tools-basic/src/grep.rs`, `adapters/tools-basic/src/find.rs` | U2(hard), U3(hard) | L | deep |
| U5 | `bash_bg` 接入 + `BgEntry`/`Doomed` 换 `Child`，后台收尸与落盘仍通 | `adapters/tools-basic/src/background.rs`, `adapters/tools-basic/src/bg_tools.rs` | U2(hard), U4(soft) | L | deep |
| U6 | `ys-agent` 装配 + 策略来源 + 降级提示；`fp_tools`/`fp_parent` 两锚不动 | `apps/ys-agent/src/toolset.rs`, `apps/ys-agent/src/assembly.rs`, `apps/ys-agent/src/app_loop.rs`, `apps/ys-agent/src/config.rs` | U3(hard), U4(soft), U5(soft) | M | deep |

## 单元详情

### U1 — 公开 `Sandbox::classify_output(exit, blocked, stderr)`，两平台拒绝都能命中  [deep]
- **涉及文件**:
  - `crates/ys-seabox/src/lib.rs` (修改: 在 `impl Sandbox` 上加公开 `classify_output`，把 `SandboxImpl::classify_output`（`lib.rs:781`）提升为公开入口)
  - `crates/ys-seabox/src/macos/imp.rs` (如需要: 确认 `classify_with_stderr` 的调用路径)
  - `crates/ys-seabox/tests/deny_detect_test.rs` (修改: 加 `classify_output` 用例)
- **测试场景**: Linux: `exit_code == 126` → `Denied{Landlock}`；`159`/`31` → `Denied{Seccomp}`；`blocked_syscall = Some((nr, arch))` → `Denied{Seccomp}`；`exit=0` → `Ok`。macOS: `exit=1` + stderr 含 `Operation not permitted` → `Denied{Seatbelt}`；`exit=0` + stderr 含该 marker → `Denied`；`exit=65` + `sandbox-exec:` → `InternalError`；`exit=65` 无判据 → `Program(65)`；`exit=1` 无 marker → `Program(1)`
- **验证命令**（review 与 Phase 5 共用）:
  - `./scripts/cargo-build.sh check -p ys-seabox` — 期望无 error
  - `cargo test -p ys-seabox --test deny_detect_test` — 期望新增用例全过
  - `cargo test -p ys-seabox` — 期望既有 171 项不回归
- **变异要求**（关键不变量，实现 subagent 必做）: 把 `classify_output` 里 macOS 的 stderr 判据删掉 → `exit=1 + marker` 那条用例必须变红；把 Linux 的 `126` 判据删掉 → 126 那条变红
- **约束**: 不改任何既有公开方法的签名；`classify_exit` 保持原样（向后兼容）

### U2 — `launch.rs`：`Exec`/`Child`/`SpawnSpec`/策略/resolve/build_config 成形  [deep]
- **涉及文件**:
  - `adapters/tools-basic/src/launch.rs` (新建, ~350 行: `Exec` / `Child` / `SpawnSpec` / `StdioTarget` / `SandboxPolicy` / `PolicyError` / `resolve_policy` / `build_config` / env 快照 / `AsyncPipe`（`AsyncFd::register`） / `ChildGuard`)
  - `adapters/tools-basic/src/lib.rs` (修改: `pub mod launch;` + re-export `launch::{Exec, Child, SpawnSpec, ...}`)
- **测试场景**:
  - `resolve_policy`：四级优先级（over > env > config > 默认 rw）、`off` ⇒ `Ok(None)`、非法值 ⇒ 回落默认并返回 `PolicyError`（或按现有先例 `config.rs:437` 记日志）
  - `build_config`：Linux 规则集 ≥4 条且含 `/:ro`、`/tmp:rw`、`/dev/null:rw`、`{ws}:rw`（`cfg(target_os="linux")` 下）；macOS 写根含 `~/.cargo`、`~/.rustup`；`WorkspaceRo` 档 `{ws}:ro`
  - `Child`：`Plain` 与 `Sandbox` 两臂 `id()`/`try_wait()`/`kill()` 语义一致；`#[cfg(not(feature="sandbox"))]` 下 `Exec` 为零字段、`Child` 只有 `Plain`（php 编译通过）
  - `env` 快照：`std::env::vars_os()` 过滤 UTF-8，非 UTF-8 被 `to_string_lossy` 替换
- **验证命令**:
  - `./scripts/cargo-build.sh check -p ys-tools-basic` — 期望无 error（默认 feature）
  - `./scripts/cargo-build.sh check -p ys-tools-basic --no-default-features` — 期望无 error
  - `cargo test -p ys-tools-basic launch::` — 期望全过
- **变异要求**: 把 `build_config` 的 Linux `/tmp:rw` 删掉 → 规则集断言该红；把 `resolve_policy` 的 `off` 分支删掉 → `off` 用例该红
- **约束**: 不引入 trait 抽象层（封闭枚举）；`AsyncFd` 用 `unsafe fn register` 且写明 SAFETY；`Child::wait` 在 sandbox 臂走 `spawn_blocking`
- **注意**: U2 只需要 `ys-seabox` 在 `sandbox` feature 下可见（U3 会把 feature 轴打通）；若 U3 未落地，本单元可在 `feature = "sandbox"` 分支先写代码，U3 负责让它编译

### U3 — feature 轴与依赖边打通：关闭遍可编译  [deep]
- **涉及文件**:
  - `adapters/tools-basic/Cargo.toml` (修改: `[features] default = ["sandbox"]; sandbox = ["dep:ys-seabox"]`；`ys-seabox = { path = "../../crates/ys-seabox", default-features = false, optional = true }`；tokio 加 `net`)
  - `apps/ys-agent/Cargo.toml` (修改: `[features] default = ["sandbox"]; sandbox = ["ys-tools-basic/sandbox"]`；`ys-tools-basic` 加 `default-features = false`)
  - `adapters/tools-web/Cargo.toml` (修改: dev-dep `ys-tools-basic` 加 `default-features = false`)
  - `scripts/par-test.sh` (修改: 加 `--no-default-features` 开关，透传给 `cargo-build.sh test`，**带 `--exclude ys-seabox`**)
- **测试场景**:
  - 默认构建：`ys-seabox` 在依赖图中
  - 关闭遍：`cargo tree -p ys-agent -e normal | grep seabox` 为空
  - `par-test.sh --no-default-features` 全绿（含 `--exclude ys-seabox`）
  - `fp_tools`/`fp_parent` 两锚不变（`toolset.rs:697`/`:702`）
- **验证命令**:
  - `./scripts/cargo-build.sh check --workspace` — 期望无 error
  - `./scripts/cargo-build.sh test --workspace --no-run --no-default-features --exclude ys-seabox` — 期望无 error
  - `./scripts/par-test.sh --no-default-features` — 期望全绿
  - `cargo tree -p ys-agent -e normal | grep -c seabox` — **默认**期望 ≥1
  - `cargo tree -p ys-agent --no-default-features -e normal | grep -c seabox` — **关闭遍**期望 0
  - `cargo tree --workspace --exclude ys-seabox --no-default-features -e normal,dev | grep -c seabox` — 期望 0（证明无一条边把默认值拉回）
- **变异要求**: 把 `tools-web` dev-dep 的 `default-features = false` 去掉 → 关闭遍 `ys-seabox` 被拉回、依赖图断言该红
- **风险**: workspace 级 `--no-default-features` 会同时关掉 `ys-seabox` 自己的 `cli` feature（`tests/macos_config_test.rs:38` 编译失败）——`--exclude ys-seabox` 已实测可解

### U4 — 三处 spawn 走 `Exec::spawn` 且行为语义全保  [deep]
- **涉及文件**:
  - `adapters/tools-basic/src/bash.rs` (修改: `BashTool` 加 `exec: Exec` + `with_exec`；`:458` spawn 改 `self.exec.spawn(SpawnSpec{..})`；`ChildGuard`；`drop(take_stdin())`；`Denied` 分支追加末段文案)
  - `adapters/tools-basic/src/exec.rs` (修改: `run_bounded` 加尾参 `exec: &Exec`；`:150` spawn 改 `exec.spawn`；组杀改 `child.kill()` + `spawn_blocking(wait)`)
  - `adapters/tools-basic/src/grep.rs` (修改: `with_exec` + `run_bounded` 调用点 `:193`)
  - `adapters/tools-basic/src/find.rs` (修改: `with_exec` + `run_bounded` 调用点 `:77`)
  - `adapters/tools-basic/src/ocr/mod.rs` (修改: **计划外连带** —— `:167` 的 `run_bounded` 调用点也要补尾参；它是 `run_bounded` 的第四个调用方，原计划清单漏了它)
- **测试场景**:
  - 既有 `bash` 全部测试仍绿（`test_bash_echo` / `test_bash_stderr` / `test_bash_timeout` / `test_bash_abort_mid_command_kills_it` / `test_bash_timeout_kills_grandchild_with_boundary` / `test_bash_truncation_*` / `test_bash_timeout_hands_off_to_background_when_mounted`）
  - sandbox 开新增：`ro` 档写 workspace 外 ⇒ 结果末段 `sandbox denied:`；写内 ⇒ 无
  - 输出 10 MiB ⇒ 尾 2 MiB + 落盘 + 截断行数提示
  - 子进程 env `PATH`/`HOME`/`TMPDIR` 值非空，`touch "$TMPDIR/x"` 成功
  - `drop(take_stdin())`：`cat` 立即 EOF
- **验证命令**:
  - `cargo test -p ys-tools-basic` — 期望全过
  - `cargo test -p ys-tools-basic sandbox_` — 期望新增用例全过
- **变异要求**: 去掉 `drop(take_stdin())` → `cat` 挂起用例该红；把 `Denied` 分支改成恒 `Program` → `sandbox denied:` 断言该红；把 `ChildGuard::Drop` 的 `kill()` 去掉 → 孙进程清理用例该红
- **硬约束**: 不调 `CommandSpec::with_timeout`；`spec.env` 必须全量透传

### U5 — `bash_bg` 接入 + `BgEntry`/`Doomed` 换 `Child`  [deep]
- **涉及文件**:
  - `adapters/tools-basic/src/background.rs` (修改: `BgEntry.child: Option<Child>`、`Doomed.child: Option<Child>`；`:520` spawn 改 `exec.spawn`；`start` / `reap` / `wait_for_exit` / `evict_oldest_completed` 的 `try_wait` 调用)
  - `adapters/tools-basic/src/bg_tools.rs` (修改: `BashBgTool` 加 `with_exec`；`:83` `tasks.start(...)` 透传 exec)
- **测试场景**:
  - 既有 `background` 测试仍绿（`an_adopted_child_is_reaped_and_deliverable` / `an_adopted_child_accepts_appended_output` / `bg_start_*` / `bg_flags`)
  - `ulimit -f` 落盘仍通（`FILE_LIMIT_SCRIPT`）
  - 沙箱开下 `bash_bg` 起一条命令能跑、能收尸、能落盘
- **验证命令**:
  - `cargo test -p ys-tools-basic background` — 期望全过
  - `cargo test -p ys-tools-basic bg_` — 期望全过
- **变异要求**: 把 `BgEntry.child` 的 `try_wait` 调用改成不推进状态 → 收尸用例该红
- **注意**: `background.rs:7` 现在是 `use std::process::{Child, Command, Stdio}` —— 改后 `Child` 类型来自 `crate::launch`

### U6 — `ys-agent` 装配 + 策略来源 + 降级提示  [deep]
- **涉及文件**:
  - `apps/ys-agent/src/toolset.rs` (修改: `toolset.rs:103` 调一次 `Exec::detect(workspace, user_config.sandbox)` + clone 分发；hint 并入 `merge_hints` `:143`)
  - `apps/ys-agent/src/assembly.rs` (修改: `:278` `BashTool::new` → `bash_for(ws, &exec)`；`BashBgTool` 同)
  - `apps/ys-agent/src/app_loop.rs` (修改: `:848`、`:8274` 两处 `BashTool::new` → `bash_for`；exec 从装配处取)
  - `apps/ys-agent/src/config.rs` (修改: `RawUserConfig.sandbox: Option<serde_json::Value>` + `parse_user_config` + `UserConfig.sandbox`)
- **测试场景**:
  - `fp_tools` / `fp_parent` 两锚不变（`toolset.rs:697`/`:702`）
  - `resolve_policy` 的 env/config 来源在 `ys-agent` 生效（`YUSHAN_SANDBOX=off` ⇒ 无 hint、`Exec.unsandboxed()`）
  - 探测失败 ⇒ `hint` 非空且并入 `merge_hints` 的返回值
  - `UserConfig.sandbox` 非法值被忽略（先例 `config.rs:437`）
- **验证命令**:
  - `cargo test -p ys-agent` — 期望全过
  - `cargo test -p ys-agent toolset::` — 期望全过（含指纹锚）
  - `./scripts/par-test.sh` — 期望全绿
- **变异要求**: 把 `toolset.rs` 里 `Exec::detect` 的 hint 从 `merge_hints` 拿掉 → hint 用例该红；把 `bash_for` 换回 `BashTool::new` → `with_exec` 缺挂的用例该红
- **风险**: 漏挂 `with_exec` 会静默直通（`app_loop.rs:848`/`:8274` 是真实风险）——用 `bash_for(ws, &exec)` 包装把所有调用点收成一处

## 依赖图

```
U1 ──(soft)──> U2 ──(soft)──> U3 ──(hard)──> U4 ──(soft)──> U5
                  │                              │
                  └──────────────────────────────> U6 <──(hard)── U3
                                                  ▲
                                              U5(soft)
```

- U1 无 deps（独立可交付：seabox 公开 `classify_output` 单独就有价值）
- U2 只需 U1 的接口（soft）：`classify_output` 的签名已冻结，U2 可先写
- U3 只需 U2 的接口（soft）：`launch.rs` 的模块名与 `lib.rs` 的 `pub mod launch` 已冻结
- U4 hard 依赖 U2 + U3（需要 `Exec::spawn` 与 feature 轴都在）
- U5 hard 依赖 U2，soft 依赖 U4（`run_bounded` 与 `bash` 的 `Child` 用法先落地）
- U6 hard 依赖 U3，soft 依赖 U4/U5（工具侧 `with_exec` 接口已冻结）

## 验证命令汇总（Phase 5 逐条确认）

1. `./scripts/cargo-build.sh check --workspace` — 默认 feature 全绿
2. `./scripts/cargo-build.sh test --workspace --no-run --no-default-features --exclude ys-seabox` — 关闭遍可编译
3. `./scripts/par-test.sh` — 默认遍全绿
4. `./scripts/par-test.sh --no-default-features` — 关闭遍全绿
5. `cargo tree -p ys-agent -e normal | grep seabox` — 默认在、关闭遍不在
6. `cargo clippy --all-targets` — 无新警告
7. `git diff <baseline> -- strategies` — 无计划外改动（Phase 5 对照 SNAPSHOT）
8. `cargo tree -p ys-agent --no-default-features -e normal | grep -c seabox` — 期望 0
9. `cargo tree --workspace --exclude ys-seabox --no-default-features -e normal,dev | grep -c seabox` — 期望 0
