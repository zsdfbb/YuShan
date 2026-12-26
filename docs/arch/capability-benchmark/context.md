# 能力测试（DeepSeek + 基准集）— 架构上下文

> 日期：2026-11-04
> 性质：`arch-explore` 产出（现状 + 约束 + 范围 + 待澄清问题）。**不做方案设计** —— 方案交 `arch-design`。
> 缘起（用户原话）：「考虑一下本项目的的能力测试，比如 deepseek 模型 + 一组 benchmark，来测试当前 harness 的资源使用情况、长任务能力、token 消耗等」；
> 后续约束：「最好使用公开的 benchmark」「除了 coding，也考虑一下办公之类的任务」。
> 调研日期：2026-11-04（公开资料来源见「公开 benchmark 调研」表）。

## 概述

用**固定模型（DeepSeek）+ 固定任务集 + 固定工作区**对 YuShan harness 做可重复的能力与成本测量：
回答「同样的钱/同样的时间，这个 harness 能跑完什么、花多少 token、常驻多少内存、长任务在何处断」。
它不是新增功能，而是把**已有的测量基础设施补齐并组织成一套可复核的评测协议**。

## 现有架构

### 模块边界

测量能力今天分散在四个地方，尚未形成统一评测面：

| 关注点 | 落点 | 现状 |
|---|---|---|
| 基准执行与读数 | `apps/ys-agent/tests/e2e_bench.rs` | `#[ignore]` 基准：`PROMPTS` 8 条只读提示 + 质量机械核对 + 逐次/中位汇总 + JSON 追加落盘 |
| 会话成本审计 | `scripts/audit.py`（`cost` 子命令，`:197`） | 按单价把**真实会话** token 拆成命中/未命中/输出/压缩金额；只读 |
| 启动内存审计 | `scripts/audit.py`（`ram` 子命令，`:566`） | 伪终端起各 coding CLI 比启动 RSS，零 API 调用 |
| 逐轮/回合读数 | `apps/ys-agent/src/round_clock.rs`、`debug_log.rs:990`、`main.rs:1133` | debug JSONL 逐轮 `round_end`/`round_usage`/`model_attempt`，回合 `run_end{usage, rounds, duration_ms, exit_code}`、`run_reading` |

### 核心抽象

- **`Usage`**（`crates/ys-core/src/usage.rs:4`）：`input_tokens`（**含缓存命中**）、`output_tokens`、
  `prompt_cache_hit_tokens: Option<u32>`（`None` = provider 未上报）、恒 `None` 的 `prompt_cache_miss_tokens`、
  `reasoning_tokens: Option<u32>`。`cache_split()` 推导命中/未命中；加法规则见 `:19-27`。
- **`Reading`**（`apps/ys-agent/tests/e2e_bench.rs:63`）：单次运行读数 —— 墙钟、轮数、ttft/gen/tools 三段、
  HTTP attempts/重试、cache_hit/miss、质量位、`tpr_x100` / `input_med` / `single_call_rounds`（来自 `run_reading`）。
  **当前没有**：总 input/output token、总输出金额、RSS/峰值内存、工具调用总数、压缩次数、停止原因。
- **`Quality`**（`e2e_bench.rs:626`）：`Q?` 未设判据 / `Q+` 全过 / `Q~` 部分过 / `Q-` 不过；
  判据 `QualitySpec` 只做机械核对（非空 + `文件:行号` 引用数量与真实性），**不做语义判定**。
- **预算闸门**：`max_rounds`（`config.rs:522`，默认 `u32::MAX`）、`max_turn_duration_secs`（默认 172800）、
  `context_cap_tokens`（默认 500000）、`CompactPolicy::trigger_at`（窗口 × 0.85 受预留量钳制）。
  一次性模式 `-p` / `--json` 走单回合（`run_single_turn`），**不传 boundary**，撞预算只能杀进程。

### 关键数据流

```text
YUSHAN_BENCH_* 环境变量
  └─► e2e_bench::bench_report（#[ignore]）
       ├─ write_run_config：复制用户 config.toml，只改 [paths] 与可选 api_base
       ├─ 逐条 PROMPTS × REPEATS：ys-agent --config <run_cfg> -p --debug <task>
       │    ├─ stdout.txt（答案文本）  ──► quality_of 机械判据
       │    ├─ logs/debug-*.jsonl     ──► parse_debug_text → Reading
       │    └─ stderr.txt / 进程墙钟  ──► 异常与超时诊断
       └─ bench-summary.json（追加，损坏先备份）+ 中位汇总表
```

`parse_debug_text`（`:199`）以第一条 `run_end` 为界，`round_usage` 只累计 `purpose == "turn"` 的
cache_hit/miss；`debug_file_for_pid`（`:262`）按 `run_start.pid` 选文件，避免模型自起子进程污染读数。

### 外部依赖

| 依赖 | 用途 | 备注 |
|---|---|---|
| DeepSeek API（`deepseek-chat` / `deepseek-reasoner`） | 被测模型后端 | 需真实凭证 + 真金白银；`config.rs:1377` 有内置 provider 目录项 |
| `YUSHAN_BENCH_API_BASE` / `_API_KEY` / `_MODEL` | 基准专用凭证白名单 | 产品无环境变量面（`AGENTS.md`）；`_BASE` 会覆写所有 provider 的 `api_base` |
| `YUSHAN_BENCH_*` 其余开关 | `REPEATS` / `ONLY` / `TIMEOUT_SECS` / `CLEAN` / `HEAVY` / `PROTOCOL` / `BASE` / `OUT` | 见 `e2e_bench.rs:854-865`、`apps/ys-agent/README.md:319` |
| `scripts/audit.py` | 成本拆解 / 启动 RSS 对照 | 只读，不触发模型调用（除 `ram` 起 CLI 进程但不调 API） |

## 公开 benchmark 调研（含办公 / 通用任务）

优先选**公开、机械判分、可本地复现**的任务集，避免自建判据带来的主观性。

| Benchmark | 规模 / 版本 | 环境与运行成本 | 判分方式 | 与 YuShan 的适配性 |
|---|---|---|---|---|
| **Terminal-Bench** | 2.0：89 任务；4.1.0：66 任务（另 63 任务 CPU-only 子集） | 每任务一个 Docker 容器，经 Harbor 运行；4.x 单任务超时 8h；2.0 多为 1 CPU / 2 GB / 10 GB 盘 | 对容器**最终状态**跑测试，写 `/logs/verifier/reward.txt`；公布解决率与 95% CI，Harbor 同时记 tokens / cost / timing | **最契合**：终端 + shell 任务直接对应 `ys-agent -p` 与 bash/read/edit 工具；长尾任务天然压测长程能力与 token |
| **GAIA** | 466 题（公开 dev/validation 166；私有 test 300），L1/L2/L3 三级 | 无每任务容器；依赖联网检索 + 附件（PDF/CSV/图片/音频）+ 代码计算 | 精确匹配短答案，按难度分层；test 答案不公开（抗污染） | **办公/助理类首选**：多步检索、读文档、算表、交叉核对；对工具面敏感（websearch/webfetch/read/bash 已具备），需补附件与多模态时的取舍 |
| **OfficeBench** | 300 任务（单应用 93 / 双应用 95 / 三应用 112） | Docker 容器（LibreOffice / 邮件 / 日历 / Excel / Word / PDF / OCR） | Exact Matching / Fuzzy Matching / Execution-based Evaluation | **办公多应用长程规划**最贴合；但原框架是受限函数调用动作空间，接到 CLI agent 需适配任务材料与评分入口 |
| **SWE-bench Verified** | 500 个 Python issue（全量 SWE-bench 2294） | 每任务一个 Docker 镜像；官方建议 8 核 / 16 GB RAM / 120 GB 盘；全量约 $100–2000 | patch 应用 + FAIL_TO_PASS / PASS_TO_PASS 测试 | 权威性高、长程写码压力大；但资源与费用重，宜抽子集而非全量 |
| **Aider Polyglot** | 225 道 Exercism 题（6 语言） | 本地进程跑单元测试，无重容器；按编辑格式（whole/diff）提交 | 两次尝试内通过单元测试的比例，同时统计 prompt/completion tokens | 轻量、便宜，测编辑格式合规与生成效率；不测长程规划 |
| **τ-bench / τ²-bench** | 零售 + 航空（后继增加领域） | 用户模拟器 + 有状态 API 工具 + 书面策略 | 任务解决与**策略合规**分别判分，主指标 pass^k | 办公流程中「按规则办事、身份校验、副作用完整」的维度；需多轮对话，与当前 `-p` 单回合形态有摩擦 |
| **OSWorld** | 369 Ubuntu VM 任务（另 43 Windows），含 LibreOffice / Chrome / Thunderbird | 每任务一个真实桌面 VM；GUI 操作 | 执行式检查文件/应用/系统最终状态 | 桌面 GUI 任务，YuShan 现无 GUI 操作工具，仅作远期参照 |

**统一编排层**：Harbor（Apache-2.0，Terminal-Bench 官方底座）提供 `BaseInstalledAgent` 自定义 agent 接入（`harbor run -a module.path:ClassName`）、`AgentContext` 上报 token/cost、trial 落 reward/cost/tokens/timing 与 ATIF trajectory。若采用 Terminal-Bench，可直接复用这套读数口径；GAIA / OfficeBench 则需各自的结果解析脚本汇到同一汇总格式。

**选定组合（已定，待细化子集与预算）**：

| 维度 | 选定 | 理由 | 主要代价 / 缺口 |
|---|---|---|---|
| **coding** | **Terminal-Bench**（优先 CPU-only 子集，Harbor 运行） | 终端 + shell 任务直接对应 `ys-agent -p` 与 bash/read/edit 工具；按容器最终状态机械判分；Harbor 自带 reward/tokens/cost/timing 与 `BaseInstalledAgent` 接入；长尾任务天然压测长程能力与 token | 需 Docker + Harbor（Python）；4.x 单任务超时 8h，须设子集与墙钟上界 |
| **办公 / 助理** | **GAIA public dev（166 题，L1/L2/L3）** | 无需每任务容器；精确匹配短答案、按难度分层；多步检索、读文档、算表、交叉核对契合现有 `websearch`/`webfetch`/`read`/`bash` 工具面；dev 集公开可本地判分 | 部分题需图片/音频多模态或附件解析，须先筛出文本可解子集；dev 集可能已被训练污染，分数仅作 harness 对照而非榜单成绩 |

不选 OfficeBench（受限函数调用动作空间 + Docker/LibreOffice 适配成本高）、SWE-bench Verified（500 题资源与费用重，留作按需压测）、Aider Polyglot（不测长程）、OSWorld（无 GUI 工具）、τ-bench（需多轮用户模拟器）。

## 约束

- **口径归属**：Terminal-Bench 榜单每行是 harness × model 合体分（同模型换 harness 分数差可达十几到几十个百分点），
  故结果只能报「YuShan harness + DeepSeek」，对照行必须注明 harness 名，不得当作模型能力分。
- **技术**
  - `ys-core` / `ys-event` / `ys-protocol` 不含 tokio；新增读数若进核心须保持纯数据。
  - `-p` / `--json` 消费必须与 turn 并发（`tokio::join!`），终局事件为终止条件（`AGENTS.md` 信道契约）。
  - 基准任务**只读**：写工作区的任务在重复运行下自毁可比性（`e2e_bench.rs:11`）。
  - 测试隔离：临时目录含进程内原子序号 + `process::id()`；产物一律落 `./tmp`。
  - 函数 ≤100 代码行、非测试函数 ≤32 字符、注释最多一行；关键逻辑需过 `scripts/mutation.py`。
- **性能 / 资源**
  - 启动 RSS 基线 ~7 MiB（`docs/arch/memory-footprint/context.md`）；要测的是长任务峰值与增长，不是启动。
  - 现有成本模型：墙钟 ≈ 轮数 × 每轮模型耗时（ttft ≈ 80%、gen ≈ 19%、工具 ≈ 1%，见 `docs/arch/explore-speed/cost-model.md`）；
    本地只读工具是毫秒项，分钟级真命令才是工具侧主因。
- **演进**
  - `Usage` 字段语义已固定：`None` ≠ `Some(0)`；`input_tokens` 含缓存命中；旧 JSONL 须可反序列化。
  - `bench-summary.json` 是付费读数历史：损坏时只能备份，不得覆盖（`e2e_bench.rs:467`）。
  - 既有 `docs/arch/{cost-optimization,usage-observability,execution-efficiency,memory-footprint,long-horizon-completion}`
    分别从成本/观测/效率/内存/长程完成角度探索过；本文是**把它们放进一套可重复的能力测试**，不重复其结论。
- **组织**
  - 基准 `#[ignore]` 仅用于需真实付费凭证的手动基准；**单元/集成测试不得 `#[ignore]`**（`AGENTS.md`）。
  - 文档、注释、讨论用中文；代码标识符用英文。

## 需求范围

### 范围内

- **固定模型 + 两个公开 benchmark 的能力评测协议**：以 DeepSeek 为默认被测模型，
  - **coding = Terminal-Bench**（Harbor + 自定义 `BaseInstalledAgent` 接 `ys-agent -p`，默认 CPU-only 子集）；
  - **办公/助理 = GAIA public dev**（文本可解子集，按 L1/L2/L3 分层）；
  - 轻量回归：保留现有 `e2e_bench.rs` 只读提示。
- **统一读数口径**：两套结果汇到同一汇总格式，均采集
  - 资源使用（墙钟、峰值 RSS、工具调用次数/失败率、重试与退避、事件信道背压）；
  - token 消耗（总 input/output/reasoning、缓存命中率、每轮输入中位数、压缩开销、按 DeepSeek 单价折算金额）；
  - 长任务能力（完成率/解决率、撞 `max_rounds` / 超时 / 压缩 / `RunFailed` 的比例、判分结果）。
- **读数补齐与统一落盘**：把当前 `Reading` 缺的 token 总量、停止原因、RSS 峰值、压缩次数、工具调用统计补进 debug/汇总，
  并与 Harbor 的 reward/cost/tokens 及 `scripts/audit.py` 的口径可互相对账。
- **可复核性**：同一任务可多次重复取中位数；保留逐轮 debug 日志与 stdout 作为证据；读数缺失写 `null`，不伪装成 0。

### 范围外（明确不做的）

- 不自造大规模任务集与主观判据 —— 优先复用公开 benchmark 的指令与验证器；自建任务仅限轻量回归。
- 不默认跑全量 Terminal-Bench（66–89 题）或 GAIA dev（166 题）；以子集 + 可配置规模为默认。
- 不引入 OfficeBench / SWE-bench Verified / Aider Polyglot / OSWorld / τ-bench 作为本次评测集。
- 不改模型适配器、提示词、压缩策略或预算默认值 —— 本需求只测量，不优化（优化结论另立需求）。
- 不做跨 harness 竞品对照作为必选项（可复用 `scripts/audit.py ram` 的既有能力）。
- 不做安全/沙箱/权限相关评测（归上层项目，见 `AGENTS.md`「不做安全」）。
- 不把付费基准并入 `./scripts/par-test.sh` 默认全量测试。

### 关键场景

- **场景 1（单次能力画像）**：设 `YUSHAN_BENCH_API_*` 指向 DeepSeek，跑一组公开任务；每条输出墙钟/轮数/token/缓存率/金额/判分结果与峰值 RSS，汇总表可横向比较。
- **场景 2（长任务压力）**：Terminal-Bench CPU-only 子集中的多步任务在独立容器跑，设明确的轮数/时长上界；记录是 `Completed` 还是 `MaxRounds` / 超时，以及断在哪一轮、累计烧了多少 token。
- **场景 3（办公/助理）**：GAIA dev 文本可解子集，测多步检索、文档/表格处理与交叉核对；输出按 L1/L2/L3 分层的解决率与单位成本。
- **场景 4（跨配置对照）**：同任务同模型，只改一个变量（如思考档位、上下文上限、协议面），汇总 JSON 追加到同一文件，事后按字段分组对比。
- **场景 5（读数可信）**：provider 未上报缓存字段时记 `None`/`null`；进程超时或异常退出时记「无读数」，不补假数。

### 异常 / 边界

- DeepSeek 的 `deepseek-reasoner` 返回 `reasoning_tokens` 与 `deepseek-chat` 不同；金额折算需区分输入/输出/缓存命中/推理单价，且单价会变，须可配置而非硬编码。
- 长任务若写工作区，必须复制仓库或建独立临时工作区，不能污染真工作区，也不能让重复运行互相影响。
- 采样 RSS 需区分启动基线、逐轮增长与子进程（bash/rg）峰值，否则归因错误。
- `--debug` 默认开启但 `[logging].debug = false` 可关；基准必须显式保证 debug 开启，否则读数全空。
- `YUSHAN_BENCH_BASE` 会覆写**所有** provider 的 `api_base`，且无 API key 时无效（`e2e_bench.rs:570`）—— 指向 DeepSeek 时须说明凭证与 base 的归属。

## 未澄清问题

- [ ] **两套各自的子集规模**：Terminal-Bench 取 CPU-only 全 63 题还是更小固定子集（如 10–20 题）？GAIA dev 文本可解子集取多少题、是否全难度覆盖？**待用户确认**。
- [ ] **是否接受 Docker / Harbor 依赖**：Terminal-Bench 需 Docker + Harbor（Python）。本机是否具备，是否允许作为评测前置依赖？**待用户确认**。
- [ ] **DeepSeek 具体模型与端点**：用 `deepseek-chat`、`deepseek-reasoner` 还是两者都测？走官方 `api.deepseek.com` 还是中转网关？**待用户确认**。
- [ ] **长任务的上界与隔离方式**：轮数/墙钟预算取多少？写操作在容器/临时副本内还是只读仓库内？**待用户确认**。
- [ ] **资源指标的采集深度**：是否需要逐轮 RSS 曲线、还是只要进程峰值 RSS？是否需要采集 tokio 运行时/事件信道背压统计（`--stats`）？**待用户确认**。
- [ ] **金额折算的单价来源**：按 DeepSeek 官方当前价写死在脚本、可配置、还是只报 token 不报钱？**待用户确认**。
- [ ] **产出形态**：扩展 `e2e_bench.rs`、新增 Harbor 自定义 agent 适配，还是独立 Python 编排脚本 + 统一汇总？**待用户确认**。

## 后续建议

- 用 `arch-design` 做方案设计：先定「公开 benchmark 组合 + 读数口径 + 落盘格式」，再决定编排落在 Harbor 还是自有脚本。
- 动手前先做一次小规模实测（DeepSeek + 1–2 条 Terminal-Bench / GAIA 任务），验证 `Usage` 上报、缓存命中与 debug 日志字段是否齐全，再定汇总 schema。
- 若选 Terminal-Bench，先用 oracle 解验证本机 Docker 环境（`harbor run -a oracle`），再接自定义 `BaseInstalledAgent`。
- 内存口径参考 `scripts/audit.py ram` 的 `/proc/<pid>/status` `VmRSS` 读法；长会话增长参考 `docs/arch/memory-footprint/context.md` 的 P1/P2 清单。
