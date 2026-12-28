# YuShan — 轻量、组件化的 Rust Agent Runtime

用于组装 Agent 的运行时（harness），不是自带全部功能的完整 Agent 产品。项目负责模型调用、消息状态、工具调用循环和事件流，并把安全能力作为可选组件内置：OS 级命令沙箱（`ys-seabox`）、审批处理器（`ys-tool::ApprovalHandler`）与权限门可按场景组合。**OS 层的强制点由本仓实现**（内核沙箱规则、工具调用前的审批门）；策略来源（谁能做什么）、多租户与业务级隔离由上层项目负责。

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
├── crates/                       # 运行时核心库：14 个 ys-* crate（分层见 docs/architecture.md §1）
│   ├── ys-core                   # 共享词汇与原语（零 tokio）
│   ├── ys-config                 # 配置文件格式层：路径派生 / TOML 单键编辑 / 旧 JSON 迁移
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
│   ├── tools-todo                # 任务清单（唯一真值 + 落盘 + 一个工具）
│   ├── tools-memory              # 跨会话长期记忆
│   └── tools-web                 # 联网工具（websearch / webfetch）
├── apps/
│   ├── ys-agent                  # 可执行入口：TUI / -p / --json 三模式（用法见其 README.md）
│   └── ys-weixin-channel         # 微信 iLink 通道：把手机微信接到本机 `ys-agent --json`
├── docs/                         # 设计与过程产物；**「去哪找什么」就在这一层**
│   ├── architecture.md           # 架构全貌（15 节：分层 / 信道 / 时序 / 数据流 / 输出三分 / TUI 形态 / 测试分层）
│   ├── principles.md             # 最高原则（优先级高于其余全部设计；编号不重用，可继续追加）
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
├── tmp/                          # 临时目录（已被 .gitignore 忽略，勿放正式内容）
```

根文件：`Cargo.toml`（workspace 成员表）、`AGENTS.md`（项目约定，`ys-agent` 会把它作为项目上下文加载）、`CONTRIBUTING.md`、`LICENSE`、`README.md`。

两条补充指针 —— `docs/arch/` 里个别**跨需求**的常引文档值得单独点出：
`prompt-delivery/notes.md`（把项目约定送到模型面前的通道与成本）、`commands/login-model-behavior/`（`/login` & `/model` 行为设计）。

## 常用命令

- **`./scripts/cargo-build.sh` —— 构建 / 检查的唯一入口，改代码后用它而不是裸 `cargo`**：
  首参不是子命令时补 `build`（`--tests` / `check -p ys-loop` 原样透传）；缓存清理阈值与选项见脚本头注释。
- `cargo clippy --all-targets` / `cargo fmt`
- **`./scripts/par-test.sh` —— 全量测试的唯一入口，必须用它**（直接跑 `cargo test --workspace` 不算跑过）：
  跨二进制并行，选项见 `--help`；跑测试前先跑函数长度 lint（>100 代码行的 `fn` 直接失败）与函数名 lint（非测试 `fn` 名 >32 字符直接失败），构建阶段要求**零 warning**；失败日志在 `$TMPDIR/yushan-par-test-keep-*.log`。
- `python3 scripts/lint-fn-length.py` —— 函数长度 lint，阈值 100 代码行（排除空行与注释行）；
  违者拆出具名辅助函数，不得用 `#[allow(clippy::too_many_lines)]` 绕过。
- `python3 scripts/lint-fn-name.py` —— 函数名 lint，非测试 fn 名 ≤ 32 字符（**测试函数豁免**）；
  违者改名或把参数表折成结构体（见 ADR-0090）。
- `python3 scripts/lint-warnings.py <cargo 的 json 输出>` —— 构建告警 lint：本仓源码不得有 warning
  （外部依赖不计）。`par-test.sh` 构建时自动跑（复用 `--message-format=json`），告警即失败。
- `python3 scripts/mutation.py` —— 变异测试的唯一入口（`--list` 看注入点，全量要几分钟）：注入 bug ⇒ 期望用例变红。
- `./scripts/install.sh [ys-agent|weixin-channel|hooks|all]` —— 从源码构建安装（默认 `ys-agent`）；`--dry-run` / `--uninstall` / `--dest DIR` / `--no-deps`（构建依赖只查不装）/ `--optional-deps`（顺带装 rg/fd/tesseract），`hooks` 不构建。
- `.\scripts\install.cmd [ys-agent|weixin-channel|all]` —— **Windows 的同一个入口**（包装 `install.ps1`，自动带 `-ExecutionPolicy Bypass`）：`-DryRun` / `-Uninstall` / `-Dest DIR` / `-NoPath`。`install.sh` 在 Windows 上用不了（它查 `cc`，Windows 走 MSVC）；安装用法与排错见 `docs/design-final/windows.md` §5.2。
- `python3 scripts/audit.py <comments|cost|cd-rate|ram>` —— 只读审计：注释规则 / 会话成本 / `cd` 前缀率 / 启动内存。
- `cargo run -p ys-agent` —— 交互式 TUI；`-- --resume [<id>]` 恢复会话（默认新会话）；`-- -p "任务"` 单次 Print；`-- --json "任务"` 逐行事件（`--stats` 加背压统计）。
- `cargo test -p ys-agent --test e2e_{tools,skills,bench} -- --ignored --nocapture` —— 端到端 / R8 对账 / 基准（需 `YUSHAN_BENCH_API_BASE` + `_API_KEY`；细分见 `apps/ys-agent/README.md`）。

**配置全在 `~/.yushan/config.toml`（TOML，0600）**；`state.toml` 存运行态；旧 `*.json` 首次启动自动迁移并留 `.json.bak`。`--config <path>` 换配置文件（其余落点随父目录派生）；`--channel` / `--model` 是会话级旗标。段与键全表见 `docs/design-final/config-toml.md`。

**全部 `YUSHAN_*` 环境变量已删除**（设了无效；反证在 `apps/ys-agent/tests/config_cli.rs`），仅基准/测试用 `YUSHAN_BENCH_*` / `YUSHAN_BASELINE_BIN`。搜索与 skills 均无环境变量：搜索只认 `[websearch]` 段（含 `*_monthly_limit` 三键）；skills 扫描根恒为 `[<cwd>/.yushan/skills, <home>/.yushan/skills]`（`roots[0]` = 项目级，顺序即优先级）。

## 硬性约束

以下是 `docs/design.md` 不变量 + 历次 ADR 的摘要。**新增代码违反任何一条都算设计偏离，需先改设计文档。**

**最高原则（优先于本文件其余每一条）：权限配置启动期定死、运行期不可变、不可绕过。**
**与之冲突的设计都是错的** —— 无论它多方便。全文见 `docs/principles.md`（P1），
术语见 `docs/CONTEXT.md` 的「权限配置 / workspace / 工作目录」。

- **依赖方向单向**：`ys-core` ← 组件接口 ← loop/runtime ← 应用适配器
  - **`ys-core` / `ys-event` / `ys-protocol` 不含 tokio**（直接与间接皆无）
  - **`ys-tui-coding` 不依赖 `ys-runtime`**（编译器强制）；**UI 线程必须无 runtime 上下文**（`blocking_send` 在 async 上下文会 panic）
  - **`ys-component` 不直接依赖 tokio**（经 `ys-session` 间接引入）；`ys-session` / `ys-loop` / `ys-runtime` 可用 tokio
- **最小核心**：Runtime 只提供一次 Agent Turn 所需能力，其余（文件系统 / Shell / TUI / 记忆 / 子 Agent）均为可选组件；原则全文见 `docs/design.md` §2
- **安全能力内置、按场景组合**：`ys-seabox`（OS 级沙箱）、`ys-tool::ApprovalHandler`（审批）、权限门作为可选组件提供，默认档位面向本地个人使用，可按场景组合成更严格的企业协作档。**OS 层强制点（内核沙箱、审批调用点）由本仓负责**；策略来源与多租户、业务级隔离由上层项目负责。静态编译与 feature 隔离保持，安全组件可关；`ToolRegistry` 只按名称查找工具，权限判定由组合层执行
- **权限配置不可变（P1 摘要）**：运行期不得重算或替换权限配置（`/cd`、`worktree` 入参都是只改工作目录）；不得从沙箱可写区内容派生权限；**发现绕过即为必须修复的安全问题**。详见 `docs/principles.md` P1
- **四者边界不可混淆**：Event 观察、Hook 控制、Component 提供能力、Loop 决定推进规则
- **静态组合优先**：能力通过 crate + feature 组合；动态插件只做运行时扩展、不支持热插拔
- **不跨动态库边界传递 Rust trait object、Tokio 类型或跨库所有权对象** —— 推论：`ModelEventSink` 必须保持同步 `fn`
- **Agent 无状态**（ADR-0010）：会话 / 事件 / 模型归接线器；actor 循环在 `app_loop`
- **取消即消息**（ADR-0013）：`Boundary::Abort` + `BoundarySource`；**每回合必须新建 `BoundarySource`**（`Abort` 永久置位，复用会让上一回合的取消立刻取消之后每个回合）
- **信道契约**（ADR-0009 / 0011 / 0013）：有界、容量可配；`try_emit` 的 `Err` 仅表示消费者消失，满时必须内部缓冲不得返回 `Err`。
  - **循环内的自由函数 `emit()` 总是走异步路径** —— 走同步快路径会在满时把事件缓冲进 overflow 并返回 `Ok`，此后**冲刷永不发生** ⇒ 终局事件滞留、背压失效
  - **`-p` / `--json` 的消费必须与 turn 并发**（`tokio::join!`）—— 有界信道无并发消费者，第一次撞满即死锁
  - **消费循环以终局事件（`RunFinished` / `RunFailed`）为终止条件**，不是等信道关闭 —— sender 在 agent 侧，等关闭必死锁
- **事件只观察，Hook 才控制流程**：`AgentEvent` 不可用于改变执行路径
- **`capabilities.rs` 绝不 print**：输出走 `Outbound::Output` → transcript（见 `docs/architecture.md` §13）
- **测试例必须成功**：测试用例必须通过,不得用 `#[ignore]` 标记忽略或跳过失败用例

## 工作约定

- **开发流程由 skill 承担**：skill 不入本仓，单一来源是 `JackCC/claude/skills`（软链到 `~/.yushan/skills`）；
  `arch-explore` → `arch-design` → `arch-validate` 管设计，`sequential-workflow` 管实现，`diagnose` 管疑难 bug；
  产物落点同本仓库 `docs/`，上游术语的差异见 [`CONTRIBUTING.md`](CONTRIBUTING.md)。
- **文档、注释、讨论、commit message、PR 描述用中文**；代码标识符用英文
- **注释最多一行**（`//` / `///` / `//!` 同此上限）：只写**读代码读不出来**的东西（不变量、外部契约、踩过的坑）；
  写不完就只留最重要的一句。唯一例外：`src/lib.rs` 的 `//!` 模块头不限行数。
  禁止：连续 `//` 块 > 1 行、无主的 `// TODO`、被注释掉的代码；审计口径：`python3 scripts/audit.py comments`。
- **注释只写当前设计 —— 不写历史，也不写竞品**：要写现在时的行为契约与属于本设计的取舍理由；
  不写变更叙事与「别的产品也这么做」；例外：外部格式/协议的定义来源。长 rationale 去 `docs/adr/`，变更过程去 `git log`。
- 路线图：最小闭环 → 可用适配器 → 静态组件生态 → 动态插件 → Coding Agent MVP；动态插件有意推迟（ADR-0021 / 0014）。剩余项见 `docs/TODO.md`。
- **轮次必须写明是哪一层**：**轮**（一次模型调用）/ **回合**（`run_turn_chain`）/ **追问**（系统追加的下一个回合）/ **任务**（一个预算生命周期）；
  「跨轮」「链级」是禁用词；权威定义见 `docs/CONTEXT.md`。
- **新模块和接口改动须能对应上 `docs/design.md` §12 测试矩阵中的条目**
- **测试隔离（并行安全）**：临时目录名含**进程内原子序号 + `process::id()`**；进程级 env 改写走 `crate::test_env::env_lock()` + `EnvRestore`；**测试产物一律落仓库 `./tmp`**（`scripts/test-runner.sh` 钉 `TMPDIR`，不写 `$HOME` 与系统临时目录）。
- **关键逻辑要做变异测试**：注入 bug 验证测试能抓到（`scripts/mutation.py`）。
- **静态状态断言必须带指针**：引代码或带 `[已实现]` 标记的 `docs/design-final/`；旧 ADR 只记 why，不能佐证 now。
- **流式/字节路径注意 UTF-8 边界**：缓冲必须是字节级，只在完整行上解码。
- `tmp/` 已被 `.gitignore` 忽略，勿放正式内容
