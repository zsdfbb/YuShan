# YuShan — 轻量、组件化的 Rust Agent Runtime

用于组装 Agent 的运行时（harness），不是自带全部功能的完整 Agent 产品。项目只负责模型调用、消息状态、工具调用循环和事件流；沙箱、隔离、权限、审批和多租户安全由其他项目独立解决。

> **本文件按渐进式披露组织**：只放**每一轮都需要**的东西 —— 定位 / 目录结构 / 常用命令 / 硬性约束 / 工作约定 / 去哪找。
> 架构、模块职责、数据流、命令分工等**细节一律在 `docs/`**（见下方「目录结构」的 `docs/` 部分）。
>
> **往这里加内容前先问一句：它每一轮都需要吗？** 不是 ⇒ 写进 `docs/`，这里只留一行指针。
> 判据与先例见 `docs/arch/skills/design.md`（skill 的渐进式披露）与 `docs/CONTEXT.md`。

## 目录结构

**本节就是「去哪找什么」**：`crates` / `adapters` / `apps` 止于模块名（一行职责），`docs/` 展开到二级
（所有交付物都在那里）。更细的职责看对应模块的 `src/lib.rs` 模块头 `//!` 注释。

```
YuShan/
├── crates/                       # 运行时核心库：13 个 ys-* crate（分层见 docs/architecture.md §1）
│   ├── ys-core                   # 共享词汇与原语（零 tokio）
│   ├── ys-event                  # 事件枚举与推式出口
│   ├── ys-model                  # LLM 后端抽象
│   ├── ys-tool                   # 工具接口与注册表
│   ├── ys-session                # 会话状态管理
│   ├── ys-component              # 运行时上下文容器
│   ├── ys-loop                   # 执行循环与编排（BasicLoop）
│   ├── ys-runtime                # 组装 facade，锁定外部导入路径
│   ├── ys-protocol               # 能力平面（三模式共用）
│   ├── ys-wiring                 # 接线器（会话归属 / 有界事件信道 / 会话目录视图）
│   ├── ys-seabox                 # OS 级沙箱（Linux Landlock+seccomp / macOS Seatbelt；独立可发布）
│   ├── ys-plugin                 # 最小 cordis 插件内核（服务容器 / 依赖生命周期 / 类型化事件；M1）
│   └── ys-tui-coding             # TUI 渲染层（不依赖 ys-runtime，编译器强制）
├── adapters/                     # 可选实现，各自独立 crate
│   ├── model-openai-compatible   # OpenAI 兼容模型后端
│   ├── tools-basic               # 文件与 shell 工具
│   └── tools-web                 # 联网工具（websearch / webfetch）
├── apps/
│   ├── ys-agent                  # 可执行入口：TUI / -p / --json 三模式（用法见其 README.md）
│   └── ys-weixin-channel         # 微信 iLink 通道：把手机微信接到本机 `ys-agent --json`
├── docs/                         # 设计与过程产物；**「去哪找什么」就在这一层**
│   ├── architecture.md           # 架构全貌（15 节：分层 / 信道 / 时序 / 数据流 / 输出三分 / TUI 形态 / 测试分层）
│   ├── design.md                 # 架构规范、核心 trait、Hook/Event 边界、测试矩阵
│   ├── extension-points.md       # 新需求归类（Event / Tool / Follow-up / 还是真需要 Hook）
│   ├── CONTEXT.md                # 术语表（轮 / 回合 / 追问 / 任务 四层计数 + 禁歧义词；StopReason / 错误结果 vs 基础设施失败…）
│   ├── TODO.md                   # 未完成工作台账（完成即删条目；按**已有设计**组织）
│   ├── goals.md                  # 能力目标台账（按**目标场景**倒推缺口，与 TODO.md 互补）
│   ├── adr/                      # 决策记录，**文件名即摘要**
│   ├── arch/                     # 逐需求的 arch-explore → design → review 产出（目录名即主题）
│   ├── design-final/             # as-built：**当前实现的实际形态**（含实现与设计的分歧）
│   ├── design-plans/             # 设计计划（`completed/` 为已归档）
│   ├── exec-plans/               # 执行计划（`completed/` 为已归档）
│   └── reports/                  # 评审与验收报告
├── .claude/                      # Claude Code 本地配置
└── tmp/                          # 临时目录（已被 .gitignore 忽略，勿放正式内容）
```

根文件：`Cargo.toml`（workspace 成员表）、`AGENTS.md`（项目约定，`ys-agent` 会把它作为项目上下文加载）、`LICENSE`、`README.md`。

两条补充指针 —— `docs/arch/` 里个别**跨需求**的常引文档值得单独点出：
`prompt-delivery/notes.md`（把项目约定送到模型面前的通道与成本）、`commands/login-model-behavior/`（`/login` & `/model` 行为设计）。
**尚未落地的主题**见 `docs/TODO.md` §C。

## 常用命令

- **`./scripts/cargo-build.sh` —— 构建 / 检查的入口，改代码后用它而不是裸 `cargo`**
  - 等价用法：`./scripts/cargo-build.sh [<子命令>] [cargo 参数...]`；首参不是子命令时补 `build`
    （`--tests` ⇒ `cargo build --tests`，`check -p ys-loop` ⇒ 原样透传）。退出码原样透传。
  - 它做的事：检查 `target/debug/deps` 条目数，超阈值（默认 **400,000**）就
    `cargo clean -p` **全部 workspace 成员**（实测 5.54s，81,500 → 928 条目），再跑 cargo。
    ⚠️ 不清外部依赖 —— 那 248 个包的重编才是冷构建成本的大头。
  - 动机：rustc 增量编译**从不删旧的 `.rcgu.o`**，改 `ys-core` 每次 +6,247 个。
    堆到 92 万时瓶颈变成文件系统 ⇒ 改 `ys-core` 的增量 4.20s → **163s**、全量测试
    7.55s → **184s**、全量 `cargo clean` 要 **92s**。清完即回到正常。
  - 选项：`CARGO_GUARD_LIMIT` 改阈值（`0` 关闭）、`CARGO_GUARD_KEEP` 保留指定 crate、
    `CARGO_GUARD_QUIET` 不打印清理信息。
- `cargo clippy --all-targets` / `cargo fmt`
- **`python3 scripts/lint-fn-length.py` —— 函数长度 lint，阈值 100 代码行**
  - 口径：`fn` 关键字所在行到函数体右花括号之间的代码行，排除空行与注释行。
  - `./scripts/par-test.sh` 每次测试前都会跑它；`--max` / `--paths` / `--json` / `--self-test` 见 `--help`。
  - 违反就拆函数，不得用 `#[allow(clippy::too_many_lines)]` 绕过。
- **`./scripts/par-test.sh` —— 全量测试的唯一入口，必须用它**
  - `cargo test --workspace` **串行**跑各测试二进制（总耗时 = 各二进制之和），实测 **≈59s**；
    本脚本跨二进制并行（默认 8 路），**≈37s**，用例完全相同。
  - 选项：`--jobs N` 改并行度、`-- --ignored` 透传给每个二进制、`--no-build` 跳过构建、`--no-lint` 跳过函数长度 lint。
  - 测试前先跑 `scripts/lint-fn-length.py`：超过 100 代码行（排除空行与注释行）的函数直接失败。
  - 失败时退出码非 0，完整输出落在 `$TMPDIR/yushan-par-test-keep-*.log`。
  - ⚠️ 直接跑 `cargo test --workspace` **不算跑过测试**；只在需要 cargo 原生输出（如 `--ignored` 的 e2e、基准）时单独用它。
- `cargo nextest run --workspace` — 已装（`~/.cargo/bin`）。每用例独立进程、隔离更严，但本机 fork 贵 ⇒ **≈14.1s**，比脚本慢；需要重试 / 慢测试报告时用它。
- `./scripts/build-baseline.sh <label>` — 构建耗时基线（冷 / 改底层 crate / 改叶文件 / 无改动），对比构建配置收益用
- `python3 scripts/mutation.py` — **变异测试的唯一入口**：83 个注入点分 8 组（cancellation 12 / goal 11 / selection 13 / theme 3 / vision 18 / wheel 11 / plugin 10 / cross-provider 5），注入 bug ⇒ 期望用例变红。`--list` 只列清单、`--check-anchors` 只做锚点自检（不编译）、`<组名>` 只跑该组、`<组名> 3 7` 只跑该组指定编号。⚠️ 单个全量跑要几分钟（每条都重编译），收尾验证时跑 |
- `./scripts/install.sh [ys-agent|weixin-channel|hooks|all]` — 从本仓源码构建并安装（默认 `ys-agent`），可给多个目标；`all` = 两个二进制。`--dry-run` 看计划、`--uninstall` 卸载、`--dest DIR` 换目录；`hooks` 目标不构建
- `python3 scripts/audit.py <comments|cost|cd-rate|ram>` — 只读审计工具集：注释规则 / 会话成本拆解 / `cd` 前缀率 / 启动内存对比。参数见 `audit.py <子命令> --help`
- `cargo run -p ys-agent` — 交互式 TUI
- `cargo run -p ys-agent -- --resume [<id>]` — 恢复既有会话（**默认新会话**；裸 `--resume` 列表选择，`--resume <id>` 指定 id / 路径；`=` 形态已移除）
- `cargo run -p ys-agent -- -p "任务"` — 单次 Print 模式（整回合跑完才输出正文；失败回合零输出）
- `cargo run -p ys-agent -- --json "任务"` — JSON 事件模式（逐行 `Envelope`）
- `cargo run -p ys-agent -- --json --stats "任务"` — 额外输出背压统计到 stderr
- `cargo test -p ys-agent e2e -- --ignored --nocapture` — 端到端（需 `YUSHAN_BENCH_API_BASE` + `YUSHAN_BENCH_API_KEY`）
- `cargo test -p ys-agent --test e2e_skills -- --ignored --nocapture` — **R8 对账**（skill 目录段的真实 input token 成本；`#[ignore]`，**已校准：真实/估算 = 0.704**（2026-09-21 实测，见 `docs/design-final/skills.md`）；provider 不回报 usage 时只打印「未校准」、不做断言。需同上凭证）
- `cargo test -p ys-agent --test e2e_bench -- --ignored --nocapture` — **基准**（同一任务的轮数 / 墙钟 / `ttft`·`gen`·`tools` 切分；`#[ignore]`，**只测量、不做任何内容判定**，需同上凭证；调参见 `YUSHAN_BENCH_REPEATS` / `YUSHAN_BENCH_ONLY` / `YUSHAN_BENCH_TIMEOUT_SECS` / `YUSHAN_BENCH_CLEAN` / `YUSHAN_BENCH_HEAVY` / `YUSHAN_BENCH_PROTOCOL` / `YUSHAN_BENCH_BASE` / `YUSHAN_BENCH_OUT`；**默认保留**逐轮日志等证据供回溯；长跑项默认跳过（机制保留，当前无条目用它）。默认集 7 条 ≈ **2 分钟**；其中 `fact/1` 是**可判定**任务 —— 时间与质量同时可测，是唯一能做外部对照的提示）

**配置全在 `~/.yushan/config.toml`（TOML，0600）**；`state.toml` 独立存运行态（`last_active_*` / `theme`）；旧 `config.json` / `auth.json` / `state.json` 首次启动自动迁移并留 `.json.bak`。**`--config <path>`** 换配置文件（其余落点随它的父目录派生）；`--channel` / `--model` 是会话级旗标。
- 顶层：`sandbox`（`rw`/`ro`/`off`，默认 `rw`；`--no-sandbox` 亦可）、`reasoning_effort`（`minimal`/`low`/`medium`/`high`/`xhigh`/`max`，默认 `high`；发送与否经两层门控，见 `docs/design-final/effort.md`）、`memory`、`max_rounds`、`max_turn_duration_secs`、`context_cap_tokens`…
- `[providers.<name>]`：`api_base` / `api_key` / `model`（原 `auth.json`；`/login` 写、`/logout` 清）
- `[paths]`：`logs` / `sessions` / `fetched` / `bg` / `subagents` / `worktrees`（**只收绝对路径**；缺省 `~/.yushan/*`）
- `[logging]`：`debug`（默认 `true`；`--debug` 旗标优先）、`debug_args`（`none`/`head`/`full`，默认 `head`；脱敏在所有档位生效）
- `[runtime]`：`channel_capacity`（默认 1024、下限 16）、`worker_threads`、`result_budget_bytes`
- `[websearch]`：`deepseek_key` / `tavily_key` / `yuanbao_key`（各自配置才进链）；`/login` 选择器里的 `search: <name>` 也能写它且**立即生效**（写盘失败只 Warning、内存与链不变）。月度上限键 `tavily_monthly_limit`（缺省 1000）/ `deepseek_monthly_limit`（缺省 0 = 不限）/ `yuanbao_monthly_limit`（缺省 2000），`0` = 不限；用量账在 `~/.yushan/websearch-quota.json`（同目录，UTC 自然月）；429 冷却 60s/`Retry-After`（封顶 3600s）
- `[weixin]`：`state_dir`（默认 `~/.ys-weixin-channel`）
- 未知段/键与注释原样保留（`toml_edit` 单键编辑）；一条非法值只丢该条 + 落日志。

**全部 `YUSHAN_*` 环境变量已删除**（设了无效；反证与静态断言在 `apps/ys-agent/tests/config_cli.rs`）。
仅**基准/测试**用：`YUSHAN_BENCH_*`（repeats / only / timeout_secs / clean / heavy / protocol / base / out / api_base / api_key / model）、`YUSHAN_BASELINE_BIN`。

搜索后端**没有任何环境变量** —— 只认 `~/.yushan/config.toml` 的 `[websearch]` 段（`deepseek_key` / `tavily_key` / `yuanbao_key` 与三个 `*_monthly_limit`，各自配置才进链）。
**skills 没有任何环境变量**（D2′：不开路径配置项）—— 扫描根恒为 `[<cwd>/.yushan/skills, <home>/.yushan/skills]`，由 `Config::default_skill_roots` 唯一给出，**顺序即优先级**（`roots[0]` = 项目级）。

## 硬性约束

以下是 `docs/design.md` 不变量 + 历次 ADR 的摘要。**新增代码违反任何一条都算设计偏离，需先改设计文档。**

- **依赖方向单向**：`ys-core` ← 组件接口 ← loop/runtime ← 应用适配器
  - **`ys-core` / `ys-event` / `ys-protocol` 不含 tokio**（直接与间接皆无）—— 它们只装数据与纯 trait
  - **`ys-tui-coding` 不依赖 `ys-runtime`**（不认识 `Agent`）—— **编译器强制**（crate 边界），不靠自觉。**UI 线程必须无 runtime 上下文**（它用 `blocking_send`，在 async 上下文会 panic）—— 这条编译器管不住。
  - **`ys-component` 不直接依赖 tokio**（自身代码不用 tokio API），但经 `ys-session` **间接**引入（ADR-0012）
  - `ys-session` / `ys-loop` / `ys-runtime` 可直接依赖 tokio（文件 IO、工具超时）
- **最小核心**：Runtime 只提供一次 Agent Turn 所需能力；文件系统、Shell、MCP、TUI、记忆、子 Agent 均为可选组件
- **不做安全**：沙箱、隔离、权限、审批、多租户由上层项目解决；`ToolRegistry` 只按名称查找工具
- **四者边界不可混淆**：Event 观察「发生了什么」，Hook 决定「下一步怎么处理」，Component 提供能力，Loop 决定推进规则
- **静态组合优先**：能力通过 crate + Cargo feature 组合；动态插件只做运行时扩展，第一版不支持热插拔
- **不跨动态库边界传递 Rust trait object、Tokio 类型或跨库所有权对象**
  - 推论：**`ModelEventSink` 必须保持同步 `fn`**（async trait 跨动态库边界困难）—— 这是 try/await 双路径存在的首要理由
- **Agent 无状态**（ADR-0010）：不持有 session / events / model；会话、配置、历史归接线器。**actor 循环已上移到 `app_loop`**（ADR-0010 附注）
- **取消即消息**（ADR-0013）：`CancelToken` / `Agent::cancel()` 已删；`Boundary::Abort` + `BoundarySource` 取代 `Inbox` / `Intent` / `QueueMode`。
  **每回合必须新建 `BoundarySource`** —— `Abort` 的标记**永久置位**，复用会让「上一回合的取消」立刻取消之后每个回合。
- **信道契约**（ADR-0009 / 0011 / 0013）：有界、容量可配；`try_emit` 的 `Err` 仅表示消费者消失；信道满时实现**必须内部缓冲**，不得返回 `Err`。
  - **循环内的自由函数 `emit()` 总是走异步路径** —— 让它先试同步快路径，满时 `try_emit` 会把事件缓冲进 overflow 并返回 `Ok`，此后**冲刷永不发生** ⇒ 终局事件滞留、背压失效。
  - **`-p` / `--json` 的消费必须与 turn 并发**（`tokio::join!`）—— 有界信道若无并发消费者，第一次撞满即死锁。
  - **消费循环以终局事件（`RunFinished` / `RunFailed`）为终止条件**，不是等信道关闭 —— sender 在 agent 侧，等关闭必死锁。
- **事件只观察，Hook 才控制流程**：`AgentEvent` 不可用于改变执行路径
- **`capabilities.rs` 绝不 print**：命令期间的一切输出走 `Outbound::Output` → transcript（输出按**时机**三分，见 `docs/architecture.md` §13）

## 工作约定

- **开发流程由 skill 承担**：skill 不入本仓，单一来源是 `JackCC/claude/skills`（软链到 `~/.yushan/skills`）。
  `arch-explore` → `arch-design` → `arch-validate` 管设计，`sequential-workflow` 管端到端实现
  （所有代码修改经 subagent 派发），`diagnose` 管疑难 bug。**产物落点与本仓库目录一致**
  （`docs/arch/` / `design-plans/` / `exec-plans/` / `reports/` / `design-final/`），不另建结构。
  skill 正文里的 `EnterPlanMode` / Explore agent 是上游术语，本 runtime 无 plan mode ——
  等价做法与任务选型见 [`CONTRIBUTING.md`](CONTRIBUTING.md)「用本项目自己开发」。
- **文档、注释、讨论、commit message、PR 描述用中文**；代码标识符用英文（技术术语/专名可夹英文）
- **注释最多一行**（`//` / `///` / `//!` 同此上限，`src/lib.rs` 模块头除外）：
  - **一行写不完 ⇒ 只保留最重要的那一句，其余不写**（不抽段落、不拆成多行）。
  - 判据：只写**读代码读不出来**的东西 —— 不变量、外部契约/格式、踩过的坑；
    命名、类型、结构能表达的，一律不写。
  - **唯一例外：`src/lib.rs` 的 `//!` 模块头不限行数** —— 它是 crate 级契约（分层、
    依赖方向、公开面、不给谁用）的唯一自然落点，压缩它等于把契约碾成口号。
    其余一切（含其它文件的 `//!`、所有 `///`、所有 `//`）仍受一行上限。
  - 禁止：连续 `//` 块 > 1 行、无主的 `// TODO`、被注释掉的代码。
  - 长 rationale 的落点是 `docs/`（`design-final` / `adr`），不是注释。
  - 存量已按本规则全仓清理一次；`python3 scripts/audit.py comments` 是唯一的审计口径（只读，`--paths` / `--json` 供派发用）。
- **函数不超过 100 代码行**：`python3 scripts/lint-fn-length.py`（排除空行与注释行），
  `./scripts/par-test.sh` 每次测试前跑。超了就拆出具名辅助函数，不得加 `#[allow(clippy::too_many_lines)]`。
- **注释只写当前设计 —— 不写历史，也不写竞品**：
  - **要写**：这段代码**现在**的行为契约、不变量、约束；以及**属于本设计自身**的取舍理由（依赖方向、性能、安全、数据格式）。用现在时或条件句（「若 X 则 Y」）。
  - **不写**：**变更叙事**（「曾经在这里…」「以前是…」「修过…」「长期未被发现」）；**拿别的产品的做法当本设计的理由**（「X 是这么做的」「X 用 80%，我们取中」）。
  - **例外，要留**：外部**格式 / 协议 / 标准**的定义来源。「`SKILL.md` 是 Claude Code 定义的格式」是**兼容性契约**，属设计本身，不是竞品对照。
  - **去处**：设计的 why → `docs/adr/`；跨产品取舍对照 → `docs/arch/**/research.md`；变更过程 → `git log` 与 commit message。
- 实现顺序遵循路线图：最小闭环 → 可用适配器 → 静态组件生态 → 动态插件 → Coding Agent MVP。
  **当前**：前三级与 Coding Agent MVP 已落地；**动态插件有意推迟** —— ADR-0021 只留 `ToolPlugin` 装配缝、不建 hook 系统（ADR-0014 同）。剩余项见 `docs/TODO.md`。
- **轮次必须写明是哪一层**：**轮**（round，一次模型调用）/ **回合**（turn，一次 `run_turn_chain`）/
  **追问**（系统追加的下一个回合）/ **任务**（一个预算生命周期，`/loop` 每个 tick 各是一个）。
  **「跨轮」是禁用词**（可指三者任一）；「链级」同样不用，说「任务级」。权威定义见 `docs/CONTEXT.md`。
- **新模块和接口改动须能对应上 `docs/design.md` §12 测试矩阵中的条目**
- **测试隔离（并行安全，血的教训）**：
  - 临时目录名必须含**进程内原子序号 + `process::id()`**（`SystemTime::as_nanos()` 在 macOS 只到微秒级，并行测试会撞名 → 互删文件）
  - **进程级 env 改写必须走 `crate::test_env::env_lock()` + `EnvRestore`**（RAII 恢复）；直接把 `set_var` 散在测试里会造成 getenv/unsetenv 数据竞争
- **关键逻辑要做变异测试**：注入 bug 验证测试能抓到。本项目多个真 bug（死锁、UTF-8 损坏、`/new` 失效）都是「测试全绿时依然存在」，靠变异测试与端到端复现才暴露
- **事实性断言的指针纪律**：任何关于「X 当前是 Y 状态」的静态断言（已实现/未实现、是/否占位、有/没有 trait），必须引用 `code/` 或带 `[已关闭]`/`[已实现]` 标记的 `docs/design-final/`；旧 ADR / 旧 design plan 只记 **why**，不能用来佐证 **now**。候选清单里出现这类断言而无指针 ⇒ 不写进回答。
- **流式/字节路径注意 UTF-8 边界**：TCP 分片可能切在多字节字符中间；缓冲必须是**字节级**，只在完整行上解码
- `tmp/` 已被 `.gitignore` 忽略，勿将正式内容放入
