# seabox-feature-isolation — 架构质量分析报告

> 日期：2026-12-17
> 对象：[`design.md`](./design.md) + [`../../adr/0080-seabox-feature-isolation.md`](../../adr/0080-seabox-feature-isolation.md)
> 方法：`arch-validate`。**每条结论都回代码/实测核实过**（行号或实测输出见各条）。
> 关注维度：可行性 / 可维护性 / 可理解性 / 简洁性与反过度设计 / 性能与可靠性（全量）。

---

## 结论摘要

**总体健康度：🔴 需修订再实施。** 骨架（feature 轴 / 封闭枚举 / `Exec` 参数化 / 降级不硬失败）是对的，但有 **3 条被实测证伪的核心假设**，其中 1 条会让 §1.3 的「拒绝文案」在 macOS 上**永不触发**，1 条会让接地后的 `bash` 在 Linux 上**大量命令直接失败**。

> **处置状态（2026-12-17）**：R1–R8 已全部落入 `design.md`（D10/D11、§2 落点、§3、§6、§7.1 spike）与 `adr/0080`（决策 12/13）。逐条见文末「处置」。

| 维度 | 判断 | 关键发现 |
|---|---|---|
| 1.1 技术可实现性 | 🟡 | 机制可行；但 `AsyncFd` 需新增 tokio `net` feature（D5 低估） |
| 1.2 依赖成熟度 | 🟢 | 零新第三方依赖；`ys-seabox` 已 vendored |
| 1.3 增量实现路径 | 🟡 | 缺「先做最小验证 spike」；§6 已标对一条但**遗漏两条更致命的** |
| 2.1 模块边界 | 🟢 | `Child` 封闭枚举 + `Exec` 集中构造点是本设计最强的一处 |
| 2.2 接口稳定性 | 🟢 | `new()` 签名不变（134 处调用点无感）；两锚不动 |
| 2.3 错误处理 | 🔴 | **R1 拒绝归因在 macOS 库路径上失效**（实测：`classify_exit` 返 `Ok`/`Program(1)`）；**R2 Linux 基线漏 `/dev` 与 `/tmp`**（现有命令与测试会挂） |
| 2.4 并发安全 | 🟡 | `try_wait`/`kill` 内联 + `Mutex` 临界区判断正确；但 `BgEntry`/`Doomed` 的 enum 化在 design 里**完全没有落点**（R5） |
| 2.5 资源管理 | 🟢 | `ChildGuard` 补 `Drop` 兜底（kill + try_wait）；`drop(take_stdin)` 已识别 |
| 3.1 概念一致性 | 🟡 | `Exec`/`Child`/`SpawnSpec` 命名清楚；但「`with_no_timeout` 必须设」是**伪需求**（R4） |
| 3.2 文档完整度 | 🟡 | §1 样例真实；但 §2 落点表缺 `background.rs` 的句柄改造条目（R5） |
| 3.3 上手成本 | 🟢 | §3 数据流可直接照做 |
| 4.1 性能模型 | 🟢 | 三个数字都标了「估算」并给了源码路径；唯一缺的是 `AsyncFd` 的 feature 净增 |
| 4.2 故障模式 | 🔴 | 「环境透传」的断言存不住漏（R3：变量在但值为空仍绿） |
| 4.3 可观测性 | 🟡 | 降级 hint 有了；沙箱实际是否生效无任何日志（R7） |
| 5. 简洁性与反过度设计 | 🟡 | 有 **1 条确认的伪需求**（`with_no_timeout`）和 **2 条可删项** |

---

## 必须修的缺陷（按影响×可能性排序）

### 🔴 R1 · macOS 上 `classify_exit` 判不出拒绝 ⇒ §1.3 的拒绝文案永不触发

**事实（实测，本机 Darwin 27.2.0 arm64）**：

```
=== cmd: touch /etc/nope_should_fail
exit=1 classify_exit=Program(1)
stderr=["touch: /etc/nope_should_fail: Operation not permitted"]

=== cmd: echo x > /etc/nope2; echo done
exit=0 classify_exit=Ok
stderr=["sh: /etc/nope2: Operation not permitted"]
```

`Sandbox::classify_exit` → `MacSandbox::classify_exit`（`crates/ys-seabox/src/macos/imp.rs:274-277`）**忽略 stderr**，只按退出码判：

| exit | 判据 | 结果 |
|---|---|---|
| 65 + `sandbox-exec:` | — | `InternalError` |
| 65 无判据 | — | `Program(65)` |
| 134 | — | `Denied` |
| 其它 **+ stderr 含 `Operation not permitted`** | — | `Denied` |
| 0 | — | `Ok` |

真正带 stderr 判据的是 `classify_output`（`macos/imp.rs:140-142`），但它是**私有**（`lib.rs:781` 在私有 `trait SandboxImpl` 里），公开面只有 `classify_exit`（`lib.rs:843`）。所以本文 §1.3 写「靠 stderr 关键字」是**错的**——`spawn` 路径上拿不到那个分类。

**影响**：设计的核心产物之一（模型收到可执行拒绝文案）在 macOS 上**完全不生效**；Linux 上也只在 exit 恰为 126 时生效，而 `sh -c 'touch /x'` 真实退 1，所以**绝大多数拒绝都不会被识别**（实测 `sh -c "exit 126"` 与 `sh -c /tmp/notexec` 才退 126）。

**修法（三选一，需决策）**：
- **(a)** 本仓自己判：`stdout`/`stderr` 已在手（`drain_tail` 的产物），做与 `macos/imp.rs:307` 同款的 `contains("Operation not permitted")` + Linux 的 `exit_code ∈ {126,159}` / `blocked_syscall`。代价：复制一份判据，与 seabox 的 `classify_*` 有漂移风险。
- **(b)** 给 `ys-seabox` 加 `pub fn classify_with_stderr(...)` 或让 `classify_output` 公开（独立可发布 crate，但这是纯增量 API）。
- **(c)** 降级：**不做**拒绝文案（§1.3 整节删除），只报命令自身的 stderr —— 最省，但模型会反复重试同一条命令（plan-mode 决策 6 已论证过要避免这点）。

**我建议 (b)**：判据只有一份（在 seabox 内），本仓不复制；改动是纯增量、不破坏现有 API。

### 🔴 R2 · Linux 基线漏 `/dev` 与 `/tmp` ⇒ 现有命令与测试会挂

design §2/D8 写的 Linux 基线是：`with_landlock("/:ro") + with_landlock("{ws}:rw")`。

**实测依据**（seabox 自己的测试注释，`crates/ys-seabox/tests/landlock_test.rs:1179`）：

> 注意：`> /dev/null` 需要 `/dev` 的写权限，不与 `/:ro` 兼容，故省去。

**后果**：`/:ro` 下 `/dev/null` 不可写 ⇒ 所有 `2>/dev/null` 的命令都报错。本仓现有代码里就有（`adapters/tools-basic/src/background.rs:23` 的 `FILE_LIMIT_SCRIPT` 与 `:40-42` 探测脚本、`bg_tools.rs:183`、以及大量模型自己会写的重定向）。此外 `/tmp` 不可写 ⇒ `std::env::temp_dir()` 相关路径（`background.rs:38`/`:424` 后台落盘根、bash 超限落盘的 `bash-full/`）全部失败。

设计里对 `/tmp` **一字未提**（grep `design.md` 的 `tmp` 只命中 macOS 的 TMPDIR 与文档路径），只在 §5 风险里写了一条 macOS 写根不足。

**修法（需决策，Linux 侧）**：
- 基线改为 `/:ro` + `/tmp:rw` + `/dev/null` 可写（`/dev` 整体 `rw` 是 seabox README:142 的官方示例 `--landlock '/:ro' --landlock '/tmp:rw'`，`/dev/null` 另加一条 `with_landlock("/dev/null:rw")`；需实测 `add_rules` 对单文件路径是否生效——Landlock 的规则是 path-beneath，单文件要单独验证）。
- 并把「哪些路径必须可写」列成一张表进 `build_config` 的注释与单测（`/:ro`、`/tmp:rw`、`{ws}:rw|ro`、`/dev/null:rw`）。

**grep 证据**：`design.md` 的 Linux 基线只出现 `with_landlock("/:ro")` 与 `with_landlock("{ws}:rw|ro")`，无 `/tmp` / `/dev`。

### 🟡 R3 · macOS 写点清单只列了 `~/.cargo`，漏了 `~/.rustup`；M5 的断言测不出「env 为空」

**实测**（Darwin 27.2.0 arm64，`MacPreset::WorkspaceWrite` + `with_mac_workspace(cwd)`）：

| 场景 | 实测结果 |
|---|---|
| 不传 env | `cargo` → exit 127 `command not found`；`touch $TMPDIR/probe_x` → `touch: /probe_x`（`$TMPDIR` 为空串） |
| 传 env（`std::env::vars()` 全量） | `tmp_ok`、`cargo_ok`（`$TMPDIR` 可写） |
| 传 env，未加 `with_mac_write` | `touch $HOME/.cargo_probe` → `Operation not permitted` |
| 传 env + `with_mac_write(~/.cargo)` + `with_mac_write(~/.rustup)` | 两者均可写，`cargo metadata` exit 0 |

两个结论：
1. **D7（env 透传）与 D8（`with_mac_write(~/.cargo)`）都是必要的**，已实测验证。但**只加 `~/.cargo` 不够**——D8 只列了 `~/.cargo`，实测需同时 `~/.rustup`，否则 `cargo build` 在写 rustup 工具链时被拒。
2. **M5 的断言方式有洞**：它写「子进程看见 `PATH`/`HOME`/`TMPDIR`」，但 env 里的 key **存在而值为空**时断言仍绿（不传 env 时 `$TMPDIR` 就是空串）。必须断言值非空（或直接断言 `touch "$TMPDIR/x"` 成功）。

**修法**：`build_config` 的 macOS 臂补 `with_mac_write(home/.rustup)`；M5 改成值非空 + 一条真写测试；§6 风险表把「`cargo build` 真跑一次」升为前置验证。

---

## 应当修的（🟡）

### R4 · `with_no_timeout()` 是**伪需求**，应从「必须设」降级为「不要设 `with_timeout`」

`CommandSpec::timeout`（`crates/ys-seabox/src/lib.rs:549`）**只在 `child.rs:66` 的 `run_to_output` 里被读**（`execute()` 路径，`lib.rs:831`）。`spawn` 路径（我们的 D4 选型）**完全不看它**：

```
$ grep -rn "spec.timeout" crates/ys-seabox/src
crates/ys-seabox/src/main.rs:71        (CLI)
crates/ys-seabox/src/child.rs:66        (execute / run_to_output)
```

所以 design §3 表格里「否则 `spec.timeout` 会让 seabox 自己杀进程（`lib.rs:829`）」把行号指到了 `execute()` 的定义上 —— 那条论证只对 `execute()` 成立。**`with_no_timeout()` 在 `spawn` 路径上是可删项**；真正要守的是「不要调 `with_timeout`」（本来就是 `None` 默认，`lib.rs:562`）。

**修法**：删掉这条「必须」与 M3 的变异靶（改成「若有人改成 `execute()` 路径则 M3 该红」），并把 `lib.rs:829` 的引用改成 `child.rs:66`。

### R5 · `bash_bg` 的句柄改造在 design 里没有落点

design §2 落点表列了 `background.rs:520` 的 spawn 改动，但 **`BgEntry.child`（`adapters/tools-basic/src/background.rs:183`）、`reap`（`:1016-1050`）、`Doomed`（`:142`）、`wait_for_exit`（`:1056`）、`evict_oldest_completed`（`:1109`）全部没出现**——grep `design.md` 无 `BgEntry`/`reap`/`Doomed`。这四个地方都直接调 `tokio::process::Child::try_wait`，换 `Child` 之后要么换类型要么加 arm。

**修法**：§2 补一行「`background.rs:183` `BgEntry.child` 与 `:142` `Doomed.child` 类型换 `Child`；三处同步 `try_wait` 调用零改动」——一句就够，但不能不写（否则实现者会漏）。

### R6 · feature 关闭遍的 `--exclude` 缺了（实测发现）

design D5/§1.1 写 `./scripts/par-test.sh --no-default-features` 一遍全绿。**实测**：直接 `cargo test --workspace --no-default-features` 会失败——

```
error[E0432]: unresolved import `ys_seabox::cli`
  --> crates/ys-seabox/tests/macos_config_test.rs:38:16
   = note: found an item that was configured out
```

因为 workspace 级的 `--no-default-features` 同时关掉了 `ys-seabox` 自己的 `cli` feature（它需要 clap/dirs 跑 CLI 测试）。加上 `--exclude ys-seabox` 后编译通过（已实测）。

**修法**：`par-test.sh` 的关闭遍 = `--no-default-features --exclude ys-seabox`（并在 `cargo-build.sh` 同名开关里同样处理）；或给 `ys-seabox` 加 `--features cli` 保持它自己的测试。

### R7 · 「沙箱是否真的生效」没有任何可观测点

D9 只保证「不可用 ⇒ 提示」。但**用了沙箱却没生效**（比如 Linux 上 `build_config` 漏了一条规则 ⇒ 白名单空 ⇒ `build_ruleset` 返 `None`，`linux/mod.rs:145-147`：**不施加任何限制**）**完全静默**。

**修法**：`Exec::detect` 成功后把「sandbox=on, policy=rw」写进 debug 日志（`debug_log.rs` 已有先例）；并加一条断言式单测：Linux 下 `build_config(rw).landlock.len() >= 3`（`/:ro` + `/tmp:rw` + `{ws}:rw`）。

### R8 · `AsyncFd` 需要新增 tokio `net` feature（D5 低估）

`tokio::io::unix::AsyncFd` 的门是 `cfg_net_unix!` ⇒ 需 `tokio/net`（`tokio-1.54.1/src/io/mod.rs:255`、`src/macros/cfg.rs:374-382`）。`ys-tools-basic` 当前 tokio feature 列表**无 `net`**（`adapters/tools-basic/Cargo.toml:14`）。

**实测 `cargo tree -p ys-tools-basic -e features`**：已有 `mio`/`libc`（由 `process` 带入），`net` 只是再加一个 `socket2`（`Cargo.lock:889`/`:1979` 已有）。所以 D5 的结论（比 `File::from_std` 好）成立，但「只多一个 feature」要写成「新增 tokio `net` feature（拉 `socket2`，已在 lock）」——否则实现者会被 feature 报错挡一下。

---

## 简洁性与反过度设计

**删除测试**（移掉它，哪条需求/故障场景会失败？）逐项过：

| 机制 | 删除测试 | 结论 |
|---|---|---|
| `with_no_timeout()` | 不设也不会坏（`spawn` 不读 `timeout`，见 R4） | **删**（伪需求） |
| `SandboxPolicy` 枚举（两档） | 需要两档 + `off` ⇒ 不能删；但 `resolve_policy(over, env, config)` 的 `over` 形参**当前无调用者**（v1 无 CLI flag） | **保留形参**（一处 `None`，成本近零），但**不要**为它写单测/变异靶 |
| `Exec::unsandboxed()` | `off` 档与 `detect` 失败都用它 ⇒ 需要 | 保留 |
| `Exec.degraded_hint()` | `detect` 已算出字符串，再存一份只为暴露 | 可**简化为 `detect` 返回 `(Exec, Option<String>)`**（design 已这么写签名） ⇒ hint 不必进 `Exec` 字段 |
| `ChildGuard`（R2 候选 C 提的） | 无 `kill_on_drop` 等价物就丢兜底 ⇒ 需要 | 保留（但 design 里**没写**这个类型，只在 §4 M4 提到） |
| `SpawnSpec.stdio: StdioTarget` | 只有 `Piped` 与 `{stdout,stderr} i32` 两种 ⇒ 枚举 2 臂 | 保留（`bash_bg` 必须用 `Fd`，见 `background.rs:520`） |
| `launch::policy` 单拆模块 | 与 `launch.rs` 同文件 ≤120 行，design 已说「不单拆」 | **不拆** ✅ |
| 新增 `Tokio feature "net"` | D5 必需 | 保留（记进 Cargo.toml 注释） |

**简化建议**（收益排序）：
1. **删 `with_no_timeout()` 这条「必须」**（R4）—— 少一个实现者要记的陷阱，少一个错的变异靶。
2. **`degraded_hint` 不进 `Exec` 字段** —— `detect` 返回 `(Exec, Option<String>)` 已是 design 的签名，别再把 hint 抄进结构体（`§2` 的 `Exec::degraded_hint()` 与 `detect` 返回 hint **重复**）。
3. **`over` 形参不为它建测试** —— 现在没有 CLI flag，别为未存在的调用者写用例。

---

## 可测性缺口

| # | 缺的用例 | 为什么会漏 |
|---|---|---|
| T1 | Linux 基线规则集含 `/:ro` + `/tmp:rw` + `{ws}:rw`（≥3 条） | design 的 M 集**无**一条测「规则集条数/内容」 |
| T2 | 拒绝识别在**两条平台**都能命中（Linux exit126/blocked、macOS stderr 关键字） | M6 只写了「ro 档写外部有 `sandbox denied:`」，没分平台；macOS 上按现设计必失败 |
| T3 | `$TMPDIR` 值非空（不只是「变量存在」） | M5 只断言变量在，R3 的实测正说明「在但为空」会漏 |
| T4 | `cargo build` 在 macOS 沙箱里真跑通 | §6 风险写了「e2e 一条」，但 §7 测试矩阵**没有这一行** |
| T5 | feature 关闭遍**真正**全绿（含 `--exclude`） | §7 只写「`par-test.sh --no-default-features` 一遍全绿」，没写 `--exclude ys-seabox`（R6） |
| T6 | `BgEntry.child` 换成 `Child` 后 `reap`/`wait_for_exit` 仍能用 | R5 的落点缺 ⇒ 必然缺测试 |

---

## 风险排序（影响 × 可能性）

| 序 | 风险 | 影响 | 可能性 | 处置 |
|---|---|---|---|---|
| 1 | **R1** macOS 拒绝判不出 ⇒ 文案不生效 | 设计核心产物失效 | **高**（实测已发生） | 需决策（建议 (b)：给 seabox 加公开的 `classify_output`） |
| 2 | **R2** Linux 基线漏 `/dev` 与 `/tmp` | 大量现有命令/测试失败 | **高**（seabox 自己测试注释已写明） | 基线补 `/tmp:rw` + `/dev/null:rw`；单测锁规则集 |
| 3 | **R3** macOS 写点缺 `~/.rustup`；M5 测不出空值 | `cargo build` 失败 / env 漏检 | 中（实测已见） | 补 `~/.rustup` + M5 改断言值非空 |
| 4 | R5 `BgEntry` 改造无落点 | 实现时漏 ⇒ 编译能过但后台收尸错 | 中 | §2 补一行 |
| 5 | R6 关闭遍 `--exclude` 缺 | 关闭遍跑不起来（D1/D5 的「受支持形态」名存实亡） | **确定**（实测失败） | `par-test.sh` 加 `--exclude ys-seabox` |
| 6 | R8 tokio `net` feature | 实现者被编译错误挡一下 | 确定 | Cargo.toml 注释写明 |
| 7 | 漏挂 `with_exec` | 该处静默直通 | 中 | 已收成 `bash_for` 包装 + 变异测试 ✅ |
| 8 | 非 UTF-8 env | 沙箱路径丢变量 | 低 | 已写进 design ✅ |

---

## 改进建议（分层）

### 易修复（直接改 design.md）

1. **删 `with_no_timeout()` 的「必须」**（R4）：把 §3 表的两行改成一张「`spawn` 路径不看 `timeout` ⇒ 不要调 `with_timeout`」；M3 的变异靶改指 `execute()` 路径。
2. **§2 落点表补 `background.rs:183`/`:142` 的 `Child` 类型替换**（R5）。
3. **§1.1 关闭遍加 `--exclude ys-seabox`**（R6）。
4. **`Exec.degraded_hint()` 与 `detect` 返回 hint 二选一**（简化项 2）。
5. **`over` 形参不建测试**（简化项 3）。
6. **§7 测试矩阵补 T1–T6 六行**。

### 需讨论（需要你拍板）

7. **R1 的三条修法**：(a) 本仓复制判据 / (b) 给 `ys-seabox` 加公开的 `classify_output`（**建议**）/ (c) 不做拒绝文案。
8. **R2 的 Linux 基线清单**：`/:ro` + `/tmp:rw` + `{ws}:rw|ro` + `/dev/null:rw`；`/dev/null` 单文件 Landlock 规则是否生效需实测。
9. **R3 的 macOS 写点清单**：`~/.cargo`（已定）+ `~/.rustup`（实测必需）；是否还有 `~/.cache` / `~/.gitconfig` —— 需真跑一次 `cargo build` 定案。

### 架构级

10. **增加「0 号 spike 切片」**：动手写 `launch.rs` 之前，先用 20 行代码跑通「`spawn(Piped)` + `AsyncFd` 读 2 MiB + 有界轮询 wait」这一条最不确定的路径（D4/D5/D6 全押在它上面）。design §6 已标「动手前必须先验证」的 macOS 一条，实际还有 R1/R2/R3 三条同等量级。

---

## 已核实、无需改动的部分（保持）

- **feature 轴与 `default-features = false` 的四条边**：`/tmp` 最小 workspace 实测「默认真 / `--no-default-features` 假」。
- **`Child` 封闭枚举 + `Exec` 参数化**：模块边界干净；`new()` 签名不变（实测 134 处调用点，`BashTool::new` 117 处）。
- **`drop(take_stdin())` 必须**：实测 `take_stdin = true`，不 drop 时 `cat` 挂起（`StdioConfig::Piped` 恒建三条管道，`linux/mod.rs:317-330`）。
- **`try_wait`/`kill` 内联同步**：`lib.rs:667`/`:683` 确为 WNOHANG / `kill(2)`；`kill` 是 `kill(-pgid)` 整组杀（`linux/mod.rs:634-649`）。
- **`ChildGuard::Drop` 补 `kill_on_drop`**：`linux/mod.rs:692-693` 的 drop 语义确为「机会收割后放生」，所以必须自己补。
- **降级不硬失败**：`landlock::is_available()` 是 `pub`（`linux/landlock.rs:52`）且 `pub mod linux`（`lib.rs:26`）；macOS 侧 `from_config` 构造期 `require_sandbox_exec()`（`macos/imp.rs:158`）⇒ 行为即探测，成立。
- **两条指纹锚不动**：`toolset.rs:697`/`:702`（已核行号）。
- **`merge_hints` 嵌套调用不改签名**：`toolset.rs:143` 现在是两参；加一条 hint 需要第三参或嵌套——design 写「不改 `merge_hints`（嵌套调用即可）」成立（`Some(merge_hints(a,b).unwrap_or_default() + "\n" + h)` 形态可行）。

---

## 处置（2026-12-17，已按建议落地）

| # | 处置 | 落在哪 |
|---|---|---|
| R1 | 选 **(b)**：给 `ys-seabox` 加公开的 `Sandbox::classify_output(exit, blocked, stderr)`；D10；§1.3 重写判据段 | `design.md` §1.3/§2/§8 D10；`adr/0080` 决策 12 |
| R2 | Linux 基线改 `/:ro` + `/tmp:rw` + `/dev/null:rw` + `{ws}:rw\|ro`；M9 锁规则集条数；§6 风险表重写 | `design.md` §2 落点、§3 数据流、§4 M9、§6、§8 D8 |
| R3 | macOS 写根补 `~/.rustup`；M5 改为「值非空 + 真写一次 `$TMPDIR/x`」 | `design.md` §3/§4 M5、§6、§8 D8；`adr/0080` 决策 8 |
| R4 | 删掉 `with_no_timeout()` 的「必须」与错误变异靶，改为「不要调 `with_timeout`」 | `design.md` §3 表、§4 M3、§8、`adr/0080` 决策 10 |
| R5 | §2 落点表补 `BgEntry.child`/`Doomed.child` 换 `Child`（三处同步 `try_wait` 零改动） | `design.md` §2 |
| R6 | 关闭遍改 `par-test.sh --no-default-features --exclude ys-seabox`；§1.1/§2/§7 三处同步 | `design.md` §1.1/§2/§7；`adr/0080` 决策 11 |
| R7 | `detect` 成功后记一条 debug 日志（`sandbox=on policy=rw`）+ M9 | `design.md` §6 |
| R8 | Cargo.toml 注释写明需新增 tokio `net` feature；D5 措辞修正 | `design.md` §1.5 D5、§6、§8 D5 |
| 简化 1 | 删 `with_no_timeout()`（同 R4） | 同上 |
| 简化 2 | `degraded_hint()` 不进 `Exec` 字段（`detect` 返回 hint） | `design.md` §2 签名块 |
| 简化 3 | `over` 形参不建用例（§7 已改） | `design.md` §7、§10 |
| T1–T6 | 六条缺口全补入 §7 测试矩阵（Linux 规则集 / 两平台拒绝 / `TMPDIR` 非空 / `cargo build` / 关闭遍 `--exclude` / `BgEntry` 收尸） | `design.md` §7 |
| 架构级 | 新增 **§7.1 0 号 spike**（6 步，每步一条断言）+ D11 | `design.md` §7.1、§1.5 D11、§8 D11；`adr/0080` 决策 13 |

**spike 已跑（2026-12-17，macOS, deficit 5/6 PASS）**，见 [`spike.md`](./spike.md)：D4/D5/D6/D10 均被证实（10 MiB→尾 2 MiB 260 ms；`kill` 42 µs；`cargo build` 219 ms；`classify_exit=Program(1)` 复现了 R1）。新得三条事实：**`AsyncFd::new` 已弃用 ⇒ 用 `unsafe fn register`**（tokio 1.54）、`kill()` 后 `try_wait` 立即 `Some` 但 `code()==None`（信号死）、两项耗时都是「含命令自身」的合计、分离不出净开销。

**仍未定案（需 Linux 机器或 CI）**：Linux `landlock::is_available()` 的真实值；单文件 `/dev/null:rw` 规则是否生效（Landlock 是 path-beneath）；macOS 是否还需 `~/.cache` / `~/.gitconfig`（`cargo build` 实测未需要）。
