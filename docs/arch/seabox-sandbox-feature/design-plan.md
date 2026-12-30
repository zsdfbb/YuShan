# seabox 沙箱接入（feature 隔离）设计计划

> 设计来源：[`docs/arch/seabox-feature-isolation/design.md`](../arch/seabox-feature-isolation/design.md)（含 `context.md` / `review.md` / `spike.md`）
> 日期：2026-12-17
> 状态：Phase 2 设计计划（先于实现）

## 背景

`crates/ys-seabox` 已在 workspace 中（commit `1c3df41`），但没有任何 crate 依赖它 —— vendored、零消费者。而 `ys-agent` 的三条命令执行路径（`bash` / `bash_bg` / 搜索二进制）目前完全没有边界：`adapters/tools-basic/src/bash.rs:458`、`background.rs:520`、`exec.rs:150` 各自直连 `Command`。

本变更把 seabox 接入为**编译期可选能力**（`sandbox` feature，**默认开**），关闭形态（`--no-default-features`）逐字节不变。

## 设计

### 总体

- **feature 轴**：`adapters/tools-basic` 声明 `sandbox`（`default = ["sandbox"]`），`apps/ys-agent` 转发同名 feature。所有指向 `ys-tools-basic` / `ys-seabox` 的依赖边写 `default-features = false`（含 `tools-web` 的 dev-dep），否则 cargo 的 feature 统一会把默认值拉回来，`--no-default-features` 静默失效。
- **封闭枚举，不引入 trait 抽象层**（plan-mode 决策 5 禁抽象层）：`launch::Child` 是封闭枚举（`Plain(std::process::Child)` / `#[cfg(feature="sandbox")] Sandbox(ys_seabox::SandboxChild)`），`launch::Exec` 是集中构造点。
- **`Exec` 是参数不是全局**：`Exec::detect(workspace, config_value) -> (Self, Option<String>)` 每 workspace 一次，`Arc` 克隆分发；工具侧只加 `with_exec` builder，`new()` 签名不变（实测 134 处调用点）。
- **走 `Sandbox::spawn(Piped)`**，不用 `execute()`（无输出上限 `child.rs:206`、跑到底丢失超时过继后台 `bash.rs:553`）。
- **`OwnedFd` → `AsyncFd`**，复用 `drain_tail`；用 `unsafe AsyncFd::register`（`AsyncFd::new` 在 tokio 1.54 已弃用，`async_fd.rs:908`），需在 runtime 上下文。
- **阻塞归位**：`try_wait`/`kill` 内联同步（WNOHANG / `kill(2)` 不阻塞）；`Sandbox::spawn`（≤2s）与 `wait` 走 `spawn_blocking`。
- **策略**：`SandboxPolicy::{WorkspaceRw, WorkspaceRo}` + `off`；来源 `over > YUSHAN_SANDBOX > ~/.yushan/config.json 的 sandbox 键 > 默认 rw`；v1 不加 CLI flag（`--help` 文本必须不变）。
- **`build_config` 是唯一翻译点**（按 `cfg(target_os)` 分支）：
  - Linux：`with_landlock("/:ro")` + `with_landlock("/tmp:rw")` + `with_landlock("/dev/null:rw")` + `with_landlock("{ws}:rw|ro")`
  - macOS：`with_mac_preset(ReadOnly|WorkspaceWrite)` + `with_mac_workspace(ws)` + `with_mac_write(home/.cargo)` + `with_mac_write(home/.rustup)`
- **不可用即降级 + 一条 hint**（`Exec.sandbox = None`，提示并入 `toolset.rs:143` 的 `merge_hints`），不硬失败。探测：Linux `landlock::is_available()`（`crates/ys-seabox/src/linux/landlock.rs:52`）；macOS 靠 `from_config` 的 `require_sandbox_exec`。
- **`drop(take_stdin())` 必须**（否则 `rg`/`grep` 挂起）；不调 `CommandSpec::with_timeout`（`spec.timeout` 只在 `child.rs:66` 的 `execute()` 路径读）。
- **拒绝归因**：给 `ys-seabox` 加公开 `pub fn classify_output(&self, exit_code: i32, blocked: Option<(u32,u32)>, stderr: &[u8]) -> ExitReason`（现有 `classify_exit` 在 macOS 忽略 stderr，实测拒绝判成 `Program(1)`/`Ok`）。`Denied` 时工具结果追加 `sandbox denied: …` 末段。
- **关闭形态的测试**：`scripts/par-test.sh` 加 `--no-default-features` 开关，且**必须带 `--exclude ys-seabox`**（否则其 `cli` feature 被关、`tests/macos_config_test.rs:38` 编译不过）。两条指纹锚 `fp_tools`/`fp_parent`（`toolset.rs:697`/`:702`）不动。

### 涉及文件

- 新建: `adapters/tools-basic/src/launch.rs`（`Exec` / `Child` / `SpawnSpec` / `SandboxPolicy` / `resolve_policy` / `build_config` / env 快照）
- 修改: `adapters/tools-basic/Cargo.toml`（`[features] default=["sandbox"]`、`ys-seabox` optional + `default-features=false`、tokio 加 `net` feature）
- 修改: `adapters/tools-basic/src/lib.rs`（`pub mod launch` + re-export）
- 修改: `adapters/tools-basic/src/bash.rs`（`BashTool` 加 `exec` 字段 + `with_exec`；`:458` spawn 改走 `Exec::spawn`；`ChildGuard`；结果末段拒绝文案）
- 修改: `adapters/tools-basic/src/background.rs`（`BgEntry.child` / `Doomed.child` 类型换 `Child`；`:520` spawn 改走 `Exec::spawn`）
- 修改: `adapters/tools-basic/src/bg_tools.rs`（`BashBgTool` 加 `with_exec`）
- 修改: `adapters/tools-basic/src/exec.rs`（`run_bounded` 加 `exec: &Exec` 尾参）
- 修改: `adapters/tools-basic/src/grep.rs`、`find.rs`（`with_exec` + `run_bounded` 调用点）
- 修改: `crates/ys-seabox/src/lib.rs`（公开 `classify_output`）
- 修改: `apps/ys-agent/Cargo.toml`（`[features] default=["sandbox"]; sandbox = ["ys-tools-basic/sandbox"]`、`ys-tools-basic` 的 `default-features=false`）
- 修改: `apps/ys-agent/src/toolset.rs`（`Exec::detect` 一次 + clone 分发 + hint 并入 `merge_hints`）
- 修改: `apps/ys-agent/src/assembly.rs`、`app_loop.rs:848`/`:8274`（`with_exec` 挂载，收成一个 `bash_for` 包装）
- 修改: `apps/ys-agent/src/config.rs`（`RawUserConfig.sandbox: Option<serde_json::Value>` + `parse_user_config` + `UserConfig.sandbox`）
- 修改: `adapters/tools-web/Cargo.toml`（dev-dep `ys-tools-basic` 加 `default-features = false`）
- 修改: `scripts/par-test.sh`（`--no-default-features` 开关，带 `--exclude ys-seabox`）

## 测试策略

### 测试合同（Phase 3 审查依据）

#### N1: feature 关闭态逐字节不变
- **验收方法**: `./scripts/cargo-build.sh test --workspace --no-run --no-default-features --exclude ys-seabox` 编译通过；`cargo tree -p ys-agent -e normal | grep seabox` 为空；`toolset.rs:697`/`:702` 两锚不变
- **优先级**: 必测
- **验收人**: review subagent

#### N2: Linux 基线规则集齐全
- **验收方法**: `build_config(WorkspaceRw)` 单测断言规则集含 `/:ro`、`/tmp:rw`、`/dev/null:rw`、`{ws}:rw`（≥4 条）；macOS 写根含 `~/.cargo` 与 `~/.rustup`
- **优先级**: 必测
- **验收人**: review subagent

#### N3: 拒绝与失败可区分（两平台）
- **验收方法**: `ro` 档下写 workspace 外 ⇒ 工具结果末段含 `sandbox denied:`；写 workspace 内 ⇒ 无该段。`classify_output` 单测覆盖 Linux（126/159/blocked）与 macOS（stderr 含 `Operation not permitted`）
- **优先级**: 必测
- **验收人**: review subagent

#### N4: 输出上限与尾保留（M2）
- **验收方法**: 沙箱内 10 MiB 输出 ⇒ 尾 2 MiB + 落盘 + 截断行数提示；既有 `bash` 上限测试不回归
- **优先级**: 必测
- **验收人**: review subagent

#### N5: 超时过继后台 / 中止组杀（M3/M4）
- **验收方法**: 既有 `bash` 测试（`test_bash_timeout_hands_off_to_background_when_mounted`、`test_bash_timeout_kills_grandchild_with_boundary`）在 sandbox 开下仍绿
- **优先级**: 必测
- **验收人**: review subagent

#### N6: 环境透传值非空（M5）
- **验收方法**: 沙箱子进程看到 `PATH`/`HOME`/`TMPDIR` 且**值非空**，`touch "$TMPDIR/x"` 成功
- **优先级**: 必测
- **验收人**: review subagent

#### N7: 不可用即降级出提示（M7）
- **验收方法**: 探测打桩为不可用 ⇒ `Exec::detect` 返回 `(_, Some(hint))` 且 `spawn` 回落 `Plain` 路径
- **优先级**: 必测
- **验收人**: review subagent

#### N8: 关闭遍脚本全绿
- **验收方法**: `./scripts/par-test.sh --no-default-features` 全绿（带 `--exclude ys-seabox`）
- **优先级**: 必测
- **验收人**: review subagent

#### N9: 沙箱内 `cargo build` 可跑（macOS 实测已过，Linux 待确认）
- **验收方法**: `#[cfg(feature="sandbox")]` 的集成用例在 macOS 上真跑 `cargo build`（已在 `spike.md` 实测 219ms 通过）
- **优先级**: 可推迟（Linux 侧由用户换机器确认）
- **验收人**: 用户

### 测试框架与命令

- 单元测试: `./scripts/cargo-build.sh test -p ys-tools-basic --no-run` + `cargo test -p ys-tools-basic`
- 集成测试: `./scripts/cargo-build.sh test -p ys-agent --no-run`
- 全量: `./scripts/par-test.sh`（默认开）+ `./scripts/par-test.sh --no-default-features`
- Clippy: `cargo clippy --all-targets`
- 变异测试: `python3 scripts/mutation.py --check-anchors`（新增锚点按需登记）

## 波及文档

- `docs/design-final/`：新增 `sandbox.md`（当前无沙箱主题文档）
- `docs/arch/seabox-feature-isolation/`：`design.md` / `review.md` / `spike.md`（已存在，Phase 4 归档）
- `docs/TODO.md`：如记录「seabox 未接」条目则更新
- `AGENTS.md`：环境变量表加入 `YUSHAN_SANDBOX` 与 `sandbox` feature 的说明

## 偏差记录（Phase 1 核实）

- `adapters/tools-basic/src/background.rs` 持有的是 `std::process::Child`（`use std::process::{Child, Command, Stdio}`，`:7`），不是 `tokio::process::Child`。设计文档已注明为 `Child` 封闭枚举包装；实现时 `BgEntry.child` 应为 `Option<crate::launch::Child>`。
- 其余 20 处 `path:line` 引用与真实代码一致（已逐条 `sed -n` 核对）。
