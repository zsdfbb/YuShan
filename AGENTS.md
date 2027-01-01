# YuShan — 轻量、组件化的 Rust Agent Runtime

组装 Agent 的运行时（harness）。策略来源、多租户与业务级隔离归上层项目。

> **本文件只放每一轮都需要的东西**。其余写进 `docs/`，这里只留指针。判据见 `docs/arch/skills/design.md`。

## 目录结构

模块职责看 `src/lib.rs` 的 `//!` 头。

```
YuShan/
├── crates/ # 运行时核心库（分层见 architecture.md §1）
│   ├── ys-core # 共享词汇与原语（零 tokio）
│   ├── ys-config # 配置格式层：路径派生 / TOML 编辑 / 旧 JSON 迁移
│   ├── ys-event # 事件枚举与推式出口
│   ├── ys-model # LLM 后端抽象
│   ├── ys-tool # 工具接口与注册表
│   ├── ys-session # 会话状态管理
│   ├── ys-component # 运行时上下文容器
│   ├── ys-loop # 执行循环与编排（BasicLoop）
│   ├── ys-runtime # 组装 facade，锁定外部导入路径
│   ├── ys-protocol # 能力平面（三模式共用）
│   ├── ys-wiring # 接线器（会话归属 / 有界事件信道 / 会话目录）
│   ├── ys-seabox # OS 级沙箱（Linux Landlock+seccomp / macOS Seatbelt / Windows AppContainer+Job Object）
│   ├── ys-plugin # 最小 cordis 插件内核（服务容器 / 生命周期 / 类型化事件）
│   └── ys-tui-coding # TUI 渲染层（不依赖 ys-runtime）
├── adapters/ # 可选实现，各自独立 crate
│   ├── model-openai-compatible # OpenAI 兼容模型后端
│   ├── tools-basic # 文件与 shell 工具
│   ├── tools-todo # 任务清单（唯一真值 + 落盘）
│   ├── tools-memory # 跨会话长期记忆
│   └── tools-web # 联网工具（websearch / webfetch）
├── apps/
│   ├── ys-agent # 可执行入口：TUI / -p / --json 三模式（见 README）
│   └── ys-weixin-channel # 微信 iLink 通道：把手机微信接到本机 `ys-agent --json`
├── docs/ # 过程产物
│   ├── architecture.md # 架构骨架（组件化 / 安全 / 资源控制 + 运行时主干）
│   ├── principles.md # 最高原则（P1–P3，优先于其余设计；编号不重用）
│   ├── design.md # 设计契约与当前主要现实设计（每上一个功能都会改；已建成功能面见 §14）
│   ├── extension-points.md # 新需求归类（Event / Tool / Follow-up / 真需要 Hook）
│   ├── CONTEXT.md # 术语表（四层轮次 + 禁用词）
│   ├── TODO.md # 未完成工作台账（完成即删）
│   ├── goals.md # 期望的使用场景（只写干什么活与够用的标准）
│   ├── adr/ # 决策记录，**文件名即摘要**
│   ├── arch/ # **一个需求一个目录**（README.md 是约定）：context / design / review / design-plan / exec-plan / report / final
├── tmp/ # 临时目录（`.gitignore` 已忽略，勿放正式内容）
```

## 常用命令

- **`./scripts/cargo-build.sh`** —— 构建 / 检查的唯一入口，别用裸 `cargo`。首参不是子命令时补 `build`，其余透传。
- **`python3 scripts/par-test.py`** —— 全量测试的唯一入口，各条 lint 与零 warning 门由它一起跑。
- `python3 scripts/mutation.py` —— 变异测试，`--list` 看注入点。
- `cargo run -p ys-agent` —— 交互式 TUI，三种模式见 `apps/ys-agent/README.md`。

**开发工作流的项目声明**（供 `/dev-workflow` 读）：文档布局见 `docs/arch/README.md`。
验收命令是 `./scripts/cargo-build.sh`、`python3 scripts/par-test.py` 与 `./scripts/doc-consistency.sh`
三条都要跑，别只跑一条，也别用裸 `cargo test`。

**配置在 `~/.yushan/config.toml`（0600）**，运行态在同目录的 `state.toml`。`--config <path>` 换配置文件，`--channel` / `--model` 是会话级旗标。段与键表见 `docs/arch/config-toml/final.md`。


## 硬性约束

摘自 `docs/design.md` 不变量与 `docs/adr/`。**违反任一条即设计偏离**。

**最高原则（高于本文件每一条）**：全文 `docs/principles.md`。

- **P1** 权限配置启动期定死、运行期不可变、不可绕过。冲突即错
- **P2** 组件化：解耦 + 单向依赖
- **P3** 尽可能减少资源使用

- **依赖方向单向**：`ys-core` ← 组件接口 ← loop/runtime ← 应用适配器
- **tokio 边界**：`ys-core` / `ys-event` / `ys-protocol` / `ys-component` 不含 tokio。`ys-session` / `ys-loop` / `ys-runtime` 可用
- **UI 线程无 runtime 上下文**：`ys-tui-coding` 不依赖 `ys-runtime`
- **最小核心**：Runtime 只提供一次 Agent Turn 所需能力，其余均为可选组件。全文见 `docs/principles.md` P2 与 `docs/architecture.md` §1
- **安全能力内置、按场景组合**：`ys-seabox`、`ys-tool::ApprovalHandler` 与权限门都是可选组件。**OS 层强制点由本仓负责**。`ToolRegistry` 只按名称查找，权限判定归组合层。Windows 缺口见 `docs/arch/windows/final.md` §3.2
- **四者边界**：Event 观察、Hook 控制、Component 提供能力、Loop 推进。不可混淆
- **静态组合优先**：能力通过 crate + feature 组合。动态插件只做运行时扩展，不支持热插拔
- **不跨动态库边界传递 Rust trait object、Tokio 类型或跨库所有权对象**。推论：`ModelEventSink` 必须保持同步 `fn`
- **Agent 无状态**（ADR-0010）：会话 / 事件 / 模型归接线器。actor 循环在 `app_loop`
- **取消即消息**（ADR-0013）：`Boundary::Abort` + `BoundarySource`。**每回合必须新建 `BoundarySource`**
- **信道契约**（ADR-0009 / 0011 / 0013）：有界、容量可配。`try_emit` 的 `Err` 仅表示消费者消失，满时必须内部缓冲。三条死锁雷区：**`emit()` 总走异步路径**、**`-p` / `--json` 的消费必须与 turn 并发**、**消费以终局事件为终止条件**。全文见 `docs/design.md` §11.1
- **事件只观察，Hook 才控制流程**：`AgentEvent` 不可用于改变执行路径
- **`capabilities.rs` 绝不 print**：输出走 `Outbound::Output` → transcript（见 `docs/design.md` §13.3，实现在 `docs/arch/coding-agent-tui/final.md` §7）
- **测试例必须成功**：不得用 `#[ignore]` 忽略或跳过失败用例

## 工作约定

- **文档、注释、讨论、commit message、PR 描述用中文**，标识符用英文
- **注释只写读代码读不出来的东西**：不变量、外部契约、踩过的坑。`src/lib.rs` 的 `//!` 模块头不限行数。
- **注释只写当前设计**：不写历史、竞品与变更叙事。长 rationale 去 `docs/adr/`。
- **轮次必须写明是哪一层**：轮 / 回合 / 追问 / 任务，四者定义与禁用词见 `docs/CONTEXT.md`。
- **新模块和接口改动须对应 `docs/design.md` §12 测试矩阵条目**（细目在 `docs/test-matrix.md`）
- **测试隔离（并行安全）**：临时目录名含**进程内原子序号 + `process::id()`**。进程级 env 改写走 `crate::test_env::env_lock()` + `EnvRestore`。
- **静态状态断言必须带指针**：引代码，或带 `[已实现]` 的需求 `final.md`。
- **流式/字节路径注意 UTF-8 边界**：缓冲必须字节级，只在完整行上解码。
