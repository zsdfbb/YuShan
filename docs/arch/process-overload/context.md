# 进程数过载 — 架构上下文

> 日期：2026-12-30 ｜ 来源：`docs/TODO.md`「进程数过载」条目与本机过载事故诊断

## 概述

解决 ys-agent 在运行期无进程数约束、系统任务数可被打满的问题，使所有模型可触发的派生点受同一名额闸控制，且启动失败能如实归因。

## 现有架构

### 模块边界

- 命令启动入口 `Exec`（`adapters/tools-basic/src/launch.rs`）：收拢沙箱策略探测、env 快照、沙箱/直通双路径 `spawn` 与 `spawn_sync`、`Child` 枚举。**六类派生点全部经它启动**：
  - 文件操作适配器 `SandboxFsRunner` → `<exe> __fsop`（`fsop.rs`）
  - `bash` 与 `! command` → `SHELL_PROGRAM`（`bash.rs`）
  - `bash_bg` → 后台命令外壳（`background.rs`）
  - `grep` / `find` → `run_bounded` → `exec.spawn`（`exec.rs`）
  - `ocr` → `run_bounded` → `exec.spawn`（`ocr/mod.rs`）
- 子 agent 本身是进程内任务（`subagent.rs`），但继承 `Exec` 建子工具表，成倍放大上述派生。
- 旁路派生点不经 `Exec`、不计入任何名额：`proc_group::kill_group`（unix 每次 `sh -c "kill -9 -{pid}"`）、`background.rs::probe_ulimit_block`（`OnceLock` 每进程一次）、`post_turn::git_head`（每回合 1–2 次）、宿主 `worktree` / 通道侧的 `Command::new`。
- 后台 sweeper（`app_loop.rs`）是 100ms tokio 任务，本身不派生 OS 进程，但超时收尸时调 `kill_group`。

### 核心抽象

- `Exec`：`Clone` 的进程级执行器，内部 `Arc<ExecInner>` 持有 `Option<Arc<Sandbox>>`、env 快照、启动期 workspace。
- `SpawnSpec` / `StdioTarget` / `Child`：命令规格、stdio 接法、三种子进程句柄。
- `DEFAULT_MAX_PARALLEL_TOOLS = 4`（`crates/ys-component/src/limits.rs`）：一批工具 future 的并发度。
- `LiveSubagents` 信号量（初值复用 4）与 `DEFAULT_MAX_DISPATCHES_PER_TURN = 16`：在跑子 agent 与每回合派发总量。
- `BgLimits::max_running = 4`：后台命令条数。

### 关键数据流

1. 模型在一轮里发出多条工具调用 → `BasicLoop` 以 `buffer_unordered(max_parallel_tools)` 并发执行。
2. 每条工具经 `Exec::spawn` / `spawn_sync` 派生一个进程组；macOS 沙箱下先起 `/usr/bin/sandbox-exec`，由它 exec 目标程序，pid 不变。
3. 中止、超时、后台清扫调 `kill_group`，再 fork 一个 `sh` 杀进程组；清理失败被忽略，名额不会因此归还。
4. 系统进程数撞顶后 `fork` 全盘返回 EAGAIN；沙箱路径把底层 errno 字符串化，只剩「failed to start 'sh' via /usr/bin/sandbox-exec」，真实原因被掩盖。

### 外部依赖

| 依赖 | 用途 | 备注 |
|---|---|---|
| `ys-seabox` | macOS Seatbelt / Linux Landlock+seccomp / Windows AppContainer | 沙箱在 `spawn` 时套在子进程上 |
| `tokio::process` | 直通路径异步子进程 | 沙箱路径经 `spawn_blocking` 吸收阻塞 |
| `std::process::Command` | 直通同步路径、旁路派生 | 旁路不在 `Exec` 内 |

## 约束

- **技术**：P1 权限配置启动期定死、运行期不可变；策略仍由内核按启动期配置裁决，不引入进程内自研权限判据。依赖方向单向，`tools-basic` 是工具层，名额池应落在 `Exec` 内而非 `ys-core`。名额上限可配置、默认 32、启动期定死运行期不可变；统计口径是**包括 ys-agent 宿主进程在内的总限制**。Linux 与 macOS 都要成立：macOS 走 `sandbox-exec` 外壳，Linux 走 raw `fork()` + Landlock/seccomp + 可选 PID namespace double-fork，归还点不同。
- **性能**：P3 要求「不给系统留无上限的派生点」；名额上限要能换算成可声明的私有内存上界（实测 `__fsop` 每次 2.8ms、私有脏页 2.2MB，`sh -c true` 1.4MB）。改动要能量化前后，靠 `scripts/audit.py` 与 debug 探针，不靠感觉。
- **演进**：ADR-0102 已选「所有工具经沙箱子进程、每次文件调用一个子进程」，接受 +2~7ms；任何把 `__fsop` 改成常驻子进程的方案都与它矛盾，需重开 ADR，但 P1 的「策略启动期定死」不动。现有 4 类上限语义保持，不合并成单一全局上限。
- **组织**：`docs/TODO.md` 建议顺序 ① 进程名额收进 `Exec` → ② `__fsop` 常驻 → ③ 合并子 agent 三份状态 → ④ 上限措辞；只做一件选 ①。旁路派生点是否纳入名额尚未定案。

## 需求范围

### 范围内

- 进程名额上限可配置、默认 32、启动期定死运行期不可变；统计口径包括 ys-agent 宿主进程在内的总限制。
- 名额上限可配置（`[runtime].max_processes`）、默认 32、启动期定死运行期不可变；统计口径包括 ys-agent 宿主进程在内的单个进程及其派生树总限制，宿主自身占 1 个名额。
- 进程名额做成进程级共享模块，由装配期注入命令启动入口；六类经 `Exec` 的派生点、宿主 git、worktree 命令、ulimit 探测共用同一个池，跨在跑子 agent 共享。
- 名额满时排队等待，受单次工具 300 秒预算约束并响应取消；子进程结束立刻归还。
- 启动失败保留底层 errno，把「资源暂时不可用」归成可识别的失败类别；清理路径改直接系统调用杀组，清理失败可观测。
- 合并子 agent 三份状态（名额、句柄、待投结果）为一份在跑子 agent 记本模块。

### 范围外（明确不做的）

- 不重开 ADR-0102、不做 `__fsop` 每会话常驻子进程（候选 4 暂缓，名额闸落地后不再是止住过载的必需项）。
- 不引入 CPU / 内存 / 磁盘 I/O 配额（属 `docs/TODO.md` 另一条「沙箱与 OS 层隔离的缺口」③ 的其余部分）。
- 不拆 `ys-agent` 为独立小二进制（已否决，不减少进程个数）。
- 不把沙箱套到 `ys-agent` 宿主进程自身（ADR-0102 方案 B 已否，macOS 不能嵌套、Linux 不可撤）。
- 不改 `subagent_list` 模型侧输出字段数，不新增逐子 agent 的轮次/用量记账。

### 关键场景

- 场景 1：模型在一轮里连发多条含 shell 循环的 bash 命令，进程名额满时后续派生排队或明确报「进程名额已满」，系统任务数不撞顶。
- 场景 2：系统级 fork 失败（EAGAIN）或本机名额耗尽时，工具结果明确报出「资源暂时不可用」与原始 errno，而非「failed to start 'sh' via /usr/bin/sandbox-exec」。
- 场景 3：取消/超时/后台清扫触发杀组，不再额外派生 `sh`，名额能及时归还。
- 场景 4：在跑子 agent 的名额、句柄、待投结果合并为一份记本，进程预算折算与清单读取都从这一处取数。

## 未澄清问题

均已澄清（2026-12-30）：

- [x] 名额上限可配置（`[runtime].max_processes`），默认 32，启动期定死、运行期不可变。
- [x] 统计口径：单个 ys-agent 进程及其派生树总限制，宿主自身占 1 个名额（实际可派生 31 个）。
- [x] 名额满时排队，受单次工具 300 秒预算约束并响应取消；子进程结束立刻归还。
- [x] 旁路计入同一名额池；`kill_group` 改直接系统调用后不派生、不占名额。
- [x] Linux 按「一次派生」计一个名额，跨平台一致；注明 PID namespace 下实际 pid 峰值可能略高于名额数。
- [x] 验收以名额池并发峰值为主、系统任务数撞顶次数与 EAGAIN 报错为旁证。
- [x] 名额池接缝放在进程级共享模块，由装配期注入命令启动入口。
- [x] 候选 5（合并子 agent 三份状态）纳入本次范围；候选 4（`__fsop` 常驻）暂缓。

## 后续建议

- 术语「进程名额」若需进入项目常驻词汇表，走 `arch-context` 写入 `docs/CONTEXT.md`。
- 名额池与 `Exec` 接口形状用 `arch-design` 做设计；涉及 `__fsop` 常驻时先重开 ADR-0102。
- 旁路 `kill_group` 改直接系统调用与错误归因可独立成小提交，先于名额池落地。
