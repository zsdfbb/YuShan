# 进程名额池类改动的测试补强 — 架构上下文

> 日期：2026-12-31 ｜ 来源：PR #5（`docs/arch/process-overload/`）审查暴露的测试缺口

## 概述

回答一个问题：PR #5 那类「资源计数 + 跨平台内核路径 + 并发派生」的改动，为什么现有测试一条都拦不住，该补哪几层测试才拦得住。

结论（预览）：现有一层缺的是**守恒断言**（没有一条用例检查名额 / fd 归还）、**另一平台的编译验证**（`cfg` 分支从未被编译）、**经过真实装配的端到端**（`max_processes` 在 `tests/` 零命中），以及**把这三层写进门的机制**（没有 CI，只有人手敲的脚本）。

## 现有架构

### 模块边界（测试基建的入口）

- **`./scripts/par-test.sh`** —— 全量测试唯一入口。默认 `--jobs 8` 跨测试二进制并行，libtest 内部默认按核数并行。开跑前先过四条 lint（`lint-fn-length.py` / `lint-fn-name.py` / `lint-comments.py` / `lint-prompt-text.py`），构建后要求零 warning（`lint-warnings.py`）。
- **`./scripts/verify.sh`** —— 提交前唯一验证入口，串起 `par-test.sh` 与 `python3 scripts/mutation.py`（83 个变异点、8 组：cancellation / cross-provider / cwd / empty-retry / goal / plan / plugin / sandbox / selection / steer）。
- **`./scripts/cargo-build.sh`** —— 构建唯一入口，带 `target/debug/deps` 条目数门禁（40 万阈值）。
- **`.cargo/config.toml` 的 `runner = scripts/test-runner.sh`** —— 把测试二进制的 `TMPDIR` 钉到 `./tmp/tmpdir`、`GIT_CEILING_DIRECTORIES` 钉到 `./tmp`，测试产物一律仓内闭环。
- **测试分层**（`docs/design.md` §12.1）：契约层 `#[test]`、执行层 `#[tokio::test]`、集成 `tests/`（可 `CARGO_BIN_EXE_*` 起真实子进程）、端到端（真实 API、`#[ignore]`）。
- **`apps/ys-agent/tests/` 24 个集成测试文件**，其中 `headless_contract.rs` 已有完整一套「真实二进制 + 回环 mock 模型 + 隔离 HOME/PATH + 管道排空线程」的 harness（`Roots` / `Spawned` / `isolate_env` / `write_config`）。
- **`apps/ys-agent/src/app_loop.rs` 的 `Harness`** —— 进程内装配级 harness（`spawn_app_loop_with` 可改写 `Config`），已有 60+ 用例。
- **没有 CI**：仓内无 `.github/`、无 `.gitlab-ci.yml`，所有门都靠人手敲。

### 核心抽象

| 抽象 | 位置 | 现状与缺口 |
|---|---|---|
| `scripts/par-test.sh` | `scripts/` | 并行度可配；`--jobs 2` 是过载时的临时降档，降档即掩盖并发缺陷 |
| `scripts/mutation.py` | `scripts/` | 8 组变异点**不含**名额 / 进程 / 归还相关项 |
| `Harness` | `apps/ys-agent/src/app_loop.rs` | 进程内装配、`MockModel` 可注入；只测到 `Config` 与循环 |
| `Roots` / `Spawned` | `apps/ys-agent/tests/headless_contract.rs` | 真实 `ys-agent` 二进制 + 回环 HTTP mock；目前只被 `--json` / `SIGTERM` / 退出码三条契约用到 |
| `sandbox_applicable()` | `crates/ys-seabox/src/lib.rs` | 跨平台探测；Linux 恒 `true`，macOS 真探测，Windows 恒 `false`（靠它当守卫的沙箱用例在 Windows 上全跳） |
| `scripts/test-runner.sh` | `scripts/` | 测试隔离的兜底；只作用于 `target/*/deps/` |

### 关键数据流

1. 开发改代码 → `./scripts/cargo-build.sh` → `./scripts/par-test.sh` → `./scripts/verify.sh`（含变异）→ 人工提交。**没有一步在另一平台上跑。**
2. `par-test.sh` 8 路并行跑全部测试二进制，libtest 内部再按核数并行。资源类缺陷（名额泄漏、fd 双关）只在「并行 + 池跑满」时出现。
3. 变异测试按 `old` 文本锚点命中源码，注入了 bug 后重跑用例，期望变红。名额池那条改动**没有进任何一组**。

### 外部依赖

| 依赖 | 用途 | 备注 |
|---|---|---|
| rustup target | 编译到另一平台 | 本机只装了 `x86_64-unknown-linux-gnu`，没有 macOS target |
| 回环 TCP mock（`TcpListener::bind("127.0.0.1:0")`） | 端到端里的假模型 | 10 个集成测试文件已在用，成熟可复用 |
| `CARGO_BIN_EXE_ys-agent` | 起真实二进制 | 6 个集成测试文件已在用 |

## 约束

- **技术**：跨平台是硬要求（Linux / macOS / Windows / Termux）。`#[cfg(target_os = ...)]` 在 `src` 下 54 处、`ys-seabox` 与 `tools-basic` 里 45 处，这些块在非目标平台上**连类型检查都不过**（PR #5 的 `si_pid` 报错与 T8 状态字口径都只存在于 Linux 分支）。乘法项多但互不共码 —— Linux `epoll`+`waitid` 与 macOS `kqueue`+`waitpid` 只在最后一句汇合。
- **技术（测试纪律）**：临时目录名必须含线程内原子序号 + `process::id()`；进程级 env 改写必须走 `crate::test_env::env_lock()` + `EnvRestore`；测试产物一律落 `./tmp`；**不得用 `#[ignore]` 忽略或跳过失败用例**（`AGENTS.md` 硬性约束）。
- **性能（P3）**：`par-test.sh` 之所以 8 路并行，是因为串行跑全量太慢（实测 34s vs 7.4s）。任何新门不能把这些时间吃回去。过载时降 `--jobs` 是权宜手段，不是解决办法。
- **演进**：新增模块或接口改动必须对应 `docs/design.md` §12 的测试矩阵条目，细目在 `docs/test-matrix.md`。§12.1 的「端到端」那一行目前只写了「真实 API（`#[ignore]`）」，**没有「真实二进制 + 回环 mock」这一档**。
- **组织**：单人开发、无 CI 管道（无 `.github/`），所有门靠人手敲；跨平台验证要一台 Mac 或一个 cross 构建目标。

## 需求范围

### 范围内

- 判清 PR #5 那类改动该被哪几层测试拦住，以及每层缺什么。
- 给出「资源计数类」改动的通用测试契约：守恒断言、并行满额、装配级端到端、跨平台编译验证。
- 把缺口与建议写进可执行的条目（候选：`docs/test-matrix.md` 新增一行、`mutation.py` 新增一组、`par-test.sh` / `verify.sh` 新增门）。

### 范围外（明确不做的）

- 不重开 PR #5 的功能设计（名额池、收尸权、errno 穿透的决策归 `docs/arch/process-overload/`）。
- 不引入 nextest、rexpect、portable-pty 等新测试依赖（`.cargo/config.toml` 已说明 nextest 在本机比 `par-test.sh` 慢一倍）。
- 不为 Windows 补沙箱探测（那是 `docs/TODO.md`「Windows 适配」条目）。
- 不写一个「把 `#[ignore]` 全部打开」的门（违背「测试例必须成功」约定，且真实 API 需要凭证）。

### 关键场景

- 场景 1：一次派生子进程后，名额 `in_use` 回到 1；连续 31 次 spawn 后仍是 1。任何泄漏在第 32 次请求上前置失败。
- 场景 2：32 个并发派生把池跑满，取消其中一个 → 其余被唤醒，最终全归还。串行下不成立，必须并行跑。
- 场景 3：真实 `ys-agent` 二进制 + `[runtime].max_processes = 4` + 回环 mock 模型发一连串含循环的 bash → 退出码、stdout 与「名额满时排队而不报错」可断言。
- 场景 4：改一个 `#[cfg(target_os = "linux")]` 块，能有一条命令在非 Linux 目标（`cargo check --target` 或真机）上把编译错挡下来。
- 场景 5：变异注入「去掉 `Permit` 归还」「让 `kill_group` 换回 `Command::new("sh")`」→ 对应守恒 / 不派生断言变红。

## 未澄清问题（待用户确认）

- [ ] 范围是只补「进程名额池」这一处的测试，还是立一条通用门（以后的资源计数类改动都靠它挡）？
- [x] 跨平台验证的口径（2026-12-31 定）：**只要求另一平台能编译**，不要求真机跑全量。一台机器测不完，运行期语义差异（如退出状态字的两种口径）留待第一、二条改进抓，或真机人工确认。
- [ ] 「端到端」一档要不要新增「真实二进制 + 回环 mock 模型」并作为**硬门**（不 `#[ignore]`）？还是维持现约定（只有真实 API 的 `#[ignore]` 端到端）？
- [ ] 并行满额 / 守恒用例要不要进 `par-test.sh` 的默认路径（每次全量都跑，占用 8 路并行下的资源），还是单独脚本、只在 `verify.sh` 里跑？
- [ ] 没有 CI 是不是本次要一并解决的部分，还是继续靠人手敲三条验收命令？

## 候选改进（按性价比排序，2026-12-31 定）

### 一、名额守恒断言（含沙箱路径与并行满额）

每条派生路径补一条「派生子进程 → 等内核通知收尸 → 名额回到只剩宿主 1 个」的守恒断言；沙箱路径单列一条；再加一条并行满额用例（小容量池、多线程同时申请、期间取消一个等待者），断言峰值不超容量、其余等待者被唤醒、最终不泄漏。

**为什么最有效**：本次两条致命缺陷只能由它抓住 —— 沙箱路径双重 `track` 每起一个进程净漏 1 个名额（不连着来三十来次看不出来）；fd 被关两次只在并行且池满时 abort。现有用例全是「取一个、看一眼」且容量只有 2 或 3，结构上不可能发现。

**注意**：断言只写本池的收支平衡，不写系统任务数（那不受本进程控制）。

### 二、真实二进制 + 回环 mock 模型的端到端，配置写进配置文件

像用户那样起 ys-agent：`[runtime].max_processes` 设小容量，回环 mock 模型连吐多条 bash 调用，断言退出码与「满额时排队而不报错」。

**为什么有效**：它挡住前一条挡不住的**装配**问题。本次名额池有 5 处各自新建（与「一个进程内只造一次」冲突），沙箱路径压根没接进池，六类派生点漏了几处 —— 这些在单元用例里看着全对，因为用例自己造池自己用，从不经过装配。

**成本可控**：`Roots` / `Spawned` / `isolate_env` / `write_config` 这套隔离环境脚手架已经存在，只是留在某一个集成测试文件里未共用（15 个集成测试文件各写各的 `unique_dir`）。先把它提成集成测试的共享模块，端到端成本才降得下来。

**具体做法（2026-12-31）**：

- 可复用的现成东西：`headless_contract.rs` 的回环 `MockServer`（已会发一条 `tool_calls` 的 SSE）、`Roots` / `isolate_env` / `write_config` / `Spawned`（两线程排空管道）、`json_lines` 与 `envelopes` 解析辅助、`CARGO_BIN_EXE_ys-agent`；`budget_exit.rs` 已演示怎么写 `[runtime]` 段配置，`max_processes` 走同一条路。
- 缺的只是 mock 的轮次脚本：按 `chat/completions` 请求计数切换「第 1 轮吐 N 条 bash 调用 / 第 2 轮吐 stop」。
- 用例工序：写 `config.toml`（`[runtime] max_processes` 取紧值，下限 2；`[providers.custom]` 指回环 mock；`[logging] debug = true`）→ 起 mock → `Spawned` 起 `ys-agent --json` 排空输出带超时等 → 断言 → 清理。
- 断言四件事：退出码 0；每行合法 JSON 且事件里有 N 个 `ToolResult` 且 `is_error` 全不为真；工具结果不是「进程名额已满」这类错误；debug JSONL 里无 `kill_group failed` 类记录。**不得只看退出码** —— 一条 `sh -c` 就能过。
- 关键取值：上限设成紧的（如 2，只可派生 1 个）再让 mock 一轮吐 4 条 `sleep`⇒ 多出来的必须**排队而不是报错**（反面断言「进程名额已满」不出现），这才验到名额池而不是只验「跑通了」。
- 前置：先提共享模块，否则就是第 16 份复制；端到端必须走真实 `ys-agent` 二进制，不能像单元用例那样自己 `ProcessPool::new(2)`，才能把「一个进程内只造一次池」放到装配路径上验。

### 三、跨平台编译检查（口径已定：只编译，不真机跑全量）

一条命令，在另一目标上编译一次，覆盖两平台的 `#[cfg]` 块过类型检查。**本机装好目标即可跑，不要求真机** —— 一台机器测不完，真机全量作为可选项留给人手确认。

**为什么有效**：成本最低，而且是本次最直接的证据 —— 编译错误在 Linux 专属的 `#[cfg]` 块里，macOS 上不可见，「Mac 上验过」反而掩盖了它。

**它挡不住的**：运行期语义差异（退出状态字两种口径 `7` 与 `7 << 8`）。那要落回第一、二条，靠符号常量与真机验证。

### 配合动作：变异脚本加「进程名额」组

现有 14 组 / 118 个变异点里没有一条针对名额、收尸或归还。值得加的几条：去掉名额归还、收尸只写状态不释放、取名额忽略超时、取消路径不摘链。写完前两条的用例，靠用它守住这些用例不变「照抄实现」的契约。

### 明确不做

- 不把 `#[ignore]` 的真实 API 端到端改成常跑（需凭证、真金白银）。
- 不引入 nextest / rexpect / portable-pty 等新测试依赖。
- 不引入 CI 管道（单人开发、仓内无 `.github/`），仍靠人手敲三条验收命令。
- 不要求真机跑全量测试（一台机器测不完）；跨平台只做编译门。

## 后续建议

- 测试契约的术语（「资源守恒」「装配级端到端」「跨平台编译门」）若要进项目词汇表，走 `arch-context` 写入 `docs/CONTEXT.md`。
- 方案选型与接口形状（新增哪几个测试文件、门长什么样、`mutation.py` 怎么加组）用 `arch-design` 做设计。
- 需要先在 macOS 真机上确认「另一平台跑全量」的代价与失败面，可先 `prototype` 或直接派人只读调查。
