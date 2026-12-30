# Rust 组件化 Agent 设计

> 一个用于组装 Agent 的轻量 Rust Runtime，而不是一个自带所有功能的完整 Agent 产品。

本文说明一个轻量、可组合、可静态编译，也可通过动态插件扩展的 Rust Agent 组件设计。项目负责模型调用、消息状态、工具调用循环和事件流，并把安全能力作为可选组件内置（OS 级沙箱、审批、权限门），可按本地个人使用场景与企业协作场景组合。**OS 层的强制点（内核沙箱规则、工具调用前的审批门）由本仓实现**；策略来源、多租户安全与业务级隔离由上层项目负责。

## 1. 最小闭环

Agent 的最小工作方式只有一个循环：把用户输入交给模型；模型如果需要工具，就执行工具并把结果交还给模型；模型给出最终回答后结束本轮。

```mermaid
flowchart LR
    U[用户输入] --> M[模型]
    M --> D{需要工具?}
    D -->|否| A[最终回答]
    D -->|是| T[执行工具]
    T --> R[追加工具结果]
    R --> M
```

| Runtime 负责 | 上层项目负责 |
| --- | --- |
| 消息、上下文和模型调用 | 多租户安全与业务级隔离 |
| 工具注册、调用与可选权限门 | 业务级工作流 |
| Agent Loop、运行事件与可选审批 | 具体存储部署策略 |
| Session 持久化接口 | 策略来源（谁能做什么） |
| 可选 OS 级沙箱（`ys-seabox`） |  |

## 2. 核心原则

### 最高原则：权限配置启动期定死、运行期不可变、不可绕过

**本节的权威来源是 [`docs/principles.md`](../principles.md)（P1 权限、P2 组件化、P3 省资源）** —— 那里有完整表述与编号。
这一条**优先于本文与仓库里的其他任何设计**：与它们冲突的设计都是错的，无论多方便或存在了多久。
下文展开 P1；P2 / P3 的展开见「核心最小化」「静态组合优先」「Loop 可以替换」与下文。

**权限配置**（可写目录根 / 读边界 / 网络 / 凭据拒绝清单）是一组**启动时确定、运行后不可变**的配置；
**workspace** 是这份权限配置 + 当前工作目录 + 其余会话归属的集合，其中只有工作目录可调。
术语见 `docs/CONTEXT.md`。

**发现绕过即为必须修复的安全问题**，不得降级为“已知缺口 / 后续优化”挂待办。
现存的冲突设计（`/cd` 重建 `Exec`、`worktree` 入参重算写根、`git_dirs_outside` 从 workspace
内容派生写根）照这条处理：要么改到不冲突，要么被否。

### 核心最小化

默认只提供完成一次 Agent Turn 所需的能力：模型、工具、内存上下文、基本 Loop 和事件出口。文件系统、Shell、数据库、TUI、MCP、记忆和子 Agent 都是可选组件。

### 静态组合优先

普通应用优先通过 Cargo crate 和 feature 组合能力，只编译实际使用的组件。

### 执行与状态分离

`AgentLoop` 决定下一步做什么，`Session` 保存已经发生了什么，`Model` 和 `Tool` 分别提供外部能力。

### 事件是一等接口

模型增量、工具调用、工具结果、错误和运行完成都通过事件流暴露；事件可以同时用于 UI、日志、持久化、测试和回放。

### Loop 可以替换

基础版本提供 `BasicLoop`，后续可增加流式、工作流、规划或回放 Loop，而不修改 Model、Tool 和 Session 接口。

### 安全能力作为可选组件

本项目内置可选的安全组件：`ys-seabox` 提供 OS 级命令沙箱（feature 隔离，可关闭），`ys-tool::ApprovalHandler` 提供审批链，权限门由组合层按场景装配。**OS 层的强制点由本仓负责**：内核沙箱规则与工具调用前的审批门都在本仓实现，且必须不可绕过。策略来源（对谁、对什么、到什么程度）不内置，由上层项目经上述组件组合表达。组件遵循「核心最小化 / 静态组合优先」，默认档位面向本地个人使用。多租户与业务级隔离仍由上层项目负责；动态插件不承担安全边界。

**权限配置在启动期一次定死，运行期不可变，也不可绕过。** 由它推出的三个推论（均为硬约束）：

1. **两个概念不混**：**权限配置**（读写根 / 网络 / 凭据拒绝清单）与**工作目录**分开；**workspace** 是二者加其它会话归属（记忆作用域、工具表等）的集合。
2. **改工作目录不改权限**：`/cd`、`bash` 的 `worktree` 入参只是换工具执行的位置，**不得**重算或替换权限配置——启动时没列入权限配置的目录，换了工作目录仍不可写。
3. **运行期不得重算权限配置**：权限值只能来自上层/启动期的输入（配置、启动参数），不得从沙箱可写区里的内容推出（workspace 内的 `.git` 指针、符号链接、模型写的配置文件）—— 那等于让被沙箱限制的一方自己定权限。

**发现绕过即为必须修复的安全问题**，不得降级为“已知缺口 / 后续优化”挂待办。只有人显式改配置并重启
（或 `/sandbox` 那类人敲的命令）才能改权限配置。本条是「最高原则」（见上方开头）在这个组件上的展开。

## 3. 整体架构

```mermaid
flowchart TB
    APP[应用层Coding Agent / Web / 自定义应用]
    RT[ys-runtimeAgentBuilder / Agent / RuntimeContext]
    LOOP[ys-loopBasicLoop / StreamingLoop / WorkflowLoop]
    COMP[组件接口Model / Tool / Session / EventSink]
    CORE[ys-coreMessage / ToolCall / Event / Error]
    APP --> RT
    RT --> LOOP
    RT --> COMP
    LOOP --> CORE
    COMP --> CORE
```

依赖方向保持单向：

```text
ys-core
  ↑
ys-model / ys-tool / ys-session / ys-event
  ↑
ys-loop / ys-runtime
  ↑
Coding Agent / UI / 适配器 / 插件
```

`ys-core` 不依赖 Tokio、HTTP Client、数据库、TUI 或具体模型 SDK。

## 4. 运行时组件关系

```mermaid
sequenceDiagram
    participant App as 应用
    participant Agent as Agent Runtime
    participant Session as Session
    participant Model as Model
    participant Tools as Tool Registry
    participant Events as Event Sink
    App->>Agent: run(input)
    Agent->>Session: 追加用户消息
    Agent->>Events: UserMessage
    Agent->>Model: complete(request)
    Model-->>Events: ModelTextDelta
    Model-->>Agent: Tool Call 或最终回答
    Agent->>Tools: 按名称查找并执行 Tool
    Tools-->>Agent: ToolResult
    Agent->>Session: 追加工具结果
    Agent->>Model: complete(下一次请求)
    Agent-->>App: RunResult
```

### `ys-core`

定义所有组件共享的稳定数据：

```rust
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

pub enum ContentBlock {
    Text(String),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
}

pub struct ToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub arguments: serde_json::Value,
}
```

核心类型还包括 `ModelRequest`、`ModelResponse`、`Usage`、`AgentEvent`、`AgentError`、`SessionError` 和各类 ID。

### `ys-model`

模型只负责把请求转换成模型响应，并可输出增量事件：

```rust
#[async_trait]
pub trait Model: Send + Sync {
    fn model_id(&self) -> &str;

    async fn complete(
        &self,
        request: ModelRequest,
        sink: &mut dyn ModelEventSink,
    ) -> Result<ModelResponse, ModelError>;
}
```

`ModelEventSink` 是模型侧窄事件口（只承载模型事件），与 run 级 `EventSink` 分离，为动态插件保持模型适配器的最小 ABI 面（ADR-0004）。适配器单独实现，例如 `ys-model-openai-compat`、`ys-model-deepseek` 和 `ys-model-ollama`。

### `ys-tool`

工具只描述自身并执行输入：

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    async fn call(
        &self,
        input: serde_json::Value,
        ctx: ToolContext<'_>,
    ) -> Result<ToolResult, ToolError>;
}
```

`ToolSpec` 至少包含 `name`、`description` 和 `input_schema`。`ToolRegistry` 只负责按名称查找工具；权限判定由组合层在调用前执行（见「安全能力作为可选组件」）。`ToolContext` 至少携带取消句柄，工具可自愿检查，Loop 不会强制中断执行中的工具。

### `ys-session` 与 `ys-event`

```rust
pub trait Session {
    fn messages(&self) -> &[Message];

    async fn append(&mut self, message: Message) -> Result<(), SessionError>;
}

pub trait EventSink: Send {
    fn emit(&mut self, event: AgentEvent) -> Result<(), EventError>;
}
```

首批 Session 实现为 `MemorySession`、`JsonlSessionStore` 和可选的 `SqliteSessionStore`。默认 EventSink 为 `NoopEventSink`。

`EventSink` 是异步推式出口：emit 失败即终止 run，信道满时等待以背压反作用于上游；每个 run 恰好一个终局事件（RunFinished / RunFailed），信道为有界、容量可配，传递 `Envelope { source, turn, event }`（ADR-0009 修订 ADR-0004 的同步定义）。

## 5. Agent Loop

`AgentLoop` 是可替换的执行策略：

```rust
#[async_trait]
pub trait AgentLoop: Send + Sync {
    async fn run_turn(
        &self,
        input: AgentInput,
        ctx: &mut RuntimeContext<'_>,
    ) -> Result<RunResult, LoopError>;
}
```

`BasicLoop` 的行为是：

```text
接收输入 → 写入 Session → 调用 Model → 输出事件
  → 无 Tool Call：完成本轮
  → 有 Tool Call：查找并执行 Tool
  → 写入 Tool Result → 回到 Model
```

### 失败与终止语义

```text
工具返回错误结果（含请求了未注册的工具）→ 作为错误 ToolResult 回喂模型，计入轮数
ToolError（工具无法产出可回喂的结果）   → 终止回合，返回 LoopError
达到最大轮数                            → 正常结束，StopReason = MaxRounds
模型输出被截断（纯文本）                → 先回喂续写催促一次并继续；仍截断 ⇒ 正常结束，StopReason = Truncated
模型输出被截断（含被作废的工具批）      → 整批作废 + 错误结果回喂后**继续**（不终止）
模型本轮无可见产出（无正文、无工具调用）→ 先催促重发一次（消耗一轮）；仍空 ⇒ StopReason = NoOutput
本回合工具结果累积超预算                → 降级更早结果（头部 + 续读指针），不改变终止原因
取消（步骤边界检查）                    → 正常结束，StopReason = Cancelled
EventSink 发送失败                      → 终止回合（观察者不阻断属于后续 Hook 阶段的语义）
```

`RunResult` 携带终止原因、累计 `Usage`、轮数和最终消息（仅 Completed 时为 Some）；错误路径经 `Err(LoopError)` 返回，不产生 `RunResult`。错误回喂与协作式取消的决策记录见 ADR-0001 与 ADR-0002，终局事件不变式见 ADR-0004。

「空响应重试一次」由 `RunLimits::retry_empty_response`（默认 `true`）闸门控制，只对**未被内容过滤**的空回复生效 —— 截断已在 8b 分流、`ContentFilter` 重发同样会被过滤，两者不催；**未识别的 `finish_reason`（`Other`）仍催**（provider 省略该字段很常见，归一化为 `Other("")`，不催就等于静默停摆）；重试消耗一个轮，受 `max_rounds` 与轮边界 abort 约束，仍空才判 `NoOutput`。**这一次催促的请求关掉思考**（`ThinkingOverride::off()`）：推理模型把输出预算全花在思考上时，同一份请求重发只会再空一次。「回合级工具输出总量闸门」由 `RunLimits::max_turn_tool_result_tokens`（库默认 `0` = 关闭；app 侧取 `context_window / 4`）闸门控制，算法在 `crates/ys-loop/src/turn_budget.rs`。

注：「HTTP 200 但响应 `Content-Type` 非 SSE」（网关页 / JSON 错误体）在适配器侧即报 `Provider` 错（Fatal、不重试），不再落成 `NoOutput`；指针见 `docs/design-final/non-sse-response-error.md`。

「截断续写一次」（ADR-0035）：纯文本被截断（`finish_reason = length` 且无工具调用）时，回喂 `TRUNCATED_CONTINUE_PROMPT`、`continue` 让模型接着做完；**只续一次**（循环内一次性标志，非计数器），第二次截断才以 `StopReason::Truncated` 收场。带工具调用的截断仍整批作废 + 错误结果回喂 + 继续（ADR-0020 决策 3），**不**受此上限约束。诚实性不靠「立刻停」保证，而由「绝不因截断判 `Completed`」保证。

## 6. Runtime Hook

插件除了注册 Model、Tool 和 Loop，也可以订阅 Runtime 提供的 Hook。Hook 用于参与生命周期；Event 只用于观察已经发生的事情。

```mermaid
flowchart LR
    R[Runtime] --> H[Hook Dispatcher]
    H --> O[Observer Hook只观察]
    H --> X[Transform Hook修改输入或结果]
    H --> C[Control Hook继续 / 跳过 / 重试 / 停止]
    R --> E[Event Dispatcher]
    E --> L[日志 / UI / Replay]
```

### Hook 点

```text
before_model_request
after_model_response
before_tool_call
after_tool_result
before_session_append
turn_finished
run_finished
run_failed
```

| Hook 类型 | 能力  | 典型用途 |
| --- | --- | --- |
| Observer | 只观察，不改变流程 | 日志、统计、UI 推送 |
| Transform | 返回修改后的数据 | 注入上下文、追加提示、结果整理 |
| Control | 决定下一步行为 | 重试、短路、去重、提前结束 |

Hook 不直接持有可变的 `Agent`，而是通过明确的输入、输出和决策参与流程：

```rust
pub enum HookDecision {
    Continue,
    Skip,
    Retry,
    Stop(RunResult),
}

#[async_trait]
pub trait RuntimeHook: Send + Sync {
    async fn before_model_request(
        &self,
        request: ModelRequest,
        ctx: &mut HookContext<'_>,
    ) -> Result<ModelRequest, HookError>;
}
```

多个 Hook 按优先级升序执行；优先级相同时按注册顺序执行。Observer Hook 出错时记录并继续，Transform Hook 出错时终止当前阶段，Control Hook 的结果由 Runtime 执行。

Hook 和 Event 的边界是：

```text
Event：发生了什么
Hook：下一步怎么处理
Component：谁来提供能力
Loop：按什么规则推进
```

静态插件直接注册 Rust Hook，动态插件通过 ABI 注册 Hook Adapter。第一版只支持启动时注册，不支持 Agent 运行期间热插拔或热卸载。

> **状态（2026-10-22 更新）**：Hook 系统**有意推迟** —— 见 [ADR-0014](adr/0014-follow-up-without-hook-system.md)。
> `app_loop` 层的 **follow-up（追问）**（设计见 `docs/design-plans/completed/2026-09-15-follow-up.md`）
> **已落地**：一期判据在 `apps/ys-agent/src/post_turn.rs:66`（`should_follow_up`），
> 三期清单 + 证据验收在 `apps/ys-agent/src/turn_advance.rs:59`（`advance`），两条入口共用。
> 本节规范（Hook 系统）仍保持有效，待第二个真实消费者出现再落地。
> **其协议格（跨回合投递队列）已由 [ADR-0047](adr/0047-input-delivery-target-and-queue.md) 备好**
> —— `Delivery{origin: System}`，队列住在 app 侧且跨回合存活。

## 7. 静态组合

```rust
let agent = AgentBuilder::new()
    .model(model)
    .tool(ReadFileTool::new())
    .tool(WriteFileTool::new())
    .session(MemorySession::new())
    .events(NoopEventSink::new())
    .build();
```

```mermaid
flowchart LR
    B[AgentBuilder] --> M[Model]
    B --> T[ToolRegistry]
    B --> S[Session]
    B --> E[EventSink]
    B --> L[AgentLoop]
    M --> A[Agent]
    T --> A
    S --> A
    E --> A
    L --> A
```

建议通过 Cargo features 控制可选依赖：

```toml
[features]
default = ["runtime-tokio"]
runtime-tokio = ["dep:tokio"]
model-openai-compatible = ["dep:ys-model-openai-compat"]
session-jsonl = ["dep:ys-session-jsonl"]
session-sqlite = ["dep:ys-session-sqlite"]
```

**运行时依赖边界（ADR-0012）**：不宜对 tokio 做 feature 门控。实际边界是——**纯契约层**（`ys-core`/`ys-event`/`ys-protocol`/`ys-component`）保持运行时无关；**执行层**（`ys-session`/`ys-loop`/`ys-runtime`）可直接依赖 tokio。上表 `runtime-tokio` 一项**不实施**。

## 8. 动态插件

动态插件用于运行时扩展，不承担安全边界：

```mermaid
flowchart LR
    H[Host Runtime] -->|加载动态库| P[Dynamic Plugin]
    P -->|Manifest| H
    P -->|注册 Model / Tool / Loop| R[Registry]
    R --> A[Agent]
```

插件入口保持最小：

```text
plugin_manifest
plugin_init
plugin_register
plugin_shutdown
```

静态组件使用 Rust trait；动态库使用稳定 ABI 和序列化数据。不要直接跨动态库传递 Rust trait object、Tokio 类型或跨库所有权对象。

插件可以注册 Model、Tool、Loop、SessionStore、EventSink 或 Runtime Hook。Hook 的动态调用由宿主侧 Adapter 包装，BasicLoop 不需要知道 Hook 来自静态 crate 还是动态库。

## 9. Crate 结构

```text
agent/
├── crates/
│   ├── ys-core/              # 基础数据类型
│   ├── ys-component/         # Component 与 Registry
│   ├── ys-model/             # Model 接口
│   ├── ys-tool/              # Tool 与 ToolRegistry
│   ├── ys-session/           # Session 接口
│   ├── ys-event/             # AgentEvent 与 EventSink
│   ├── ys-loop/              # AgentLoop 与 BasicLoop
│   ├── ys-runtime/           # AgentBuilder 与 Agent
│   ├── ys-plugin-api/        # 动态插件 ABI
│   └── ys-plugin-loader/     # 动态库加载器
├── adapters/
│   ├── model-openai-compatible/
│   ├── model-deepseek/
│   ├── tools-basic/
│   ├── tools-todo/           # 计划清单：TodoStore + todo 工具（ADR-0024）
│   ├── tools-web/            # 联网工具（ADR-0016）
│   └── session-jsonl/
└── apps/
    └── ys-agent/
```

## 10. Coding Agent 产品层

Coding Agent 是通用 Runtime 之上的独立产品组合，不把文件编辑、Shell、Git、项目上下文或 TUI 放进通用核心。

```mermaid
flowchart TB
    UI[Coding Agent CLI / TUI]
    CA[Coding Agent Assembly]
    CT[Coding Toolsread / write / edit / bash]
    CC[Coding Context项目文件 / Git / 指令文件]
    CP[Coding Prompt]
    CH[Coding Hooks]
    RT[Generic Agent Runtime]
    MODEL[Model]
    SESSION[Session]
    EVENTS[EventSink]
    UI --> CA
    CA --> CT
    CA --> CC
    CA --> CP
    CA --> CH
    CA --> RT
    RT --> MODEL
    RT --> SESSION
    RT --> EVENTS
```

### 产品边界

| 通用 Runtime | Coding Agent |
| --- | --- |
| Model、Tool、Session 接口 | Coding Prompt 和默认配置 |
| BasicLoop、Event、Hook | 项目上下文发现 |
| Registry 和插件加载 | 16 个工具（父表；基础 11 元 + 追加段，见下「默认工具」；`remember` 需 `memory = true` 开） |
| 通用消息和运行状态 | CLI、TUI 和 coding session |

第一版优先使用 `BasicLoop + Coding Tools + Coding Hooks + Coding Prompt`。只有在需要自动验证、失败修复、特殊压缩或任务阶段管理时，才增加独立的 `CodingLoop`。

### 默认工具

| 工具  | 职责  |
| --- | --- |
| `read` | 读取完整文件或指定片段 |
| `write` | 创建文件或完整覆盖内容 |
| `edit` | 对已有文件执行精确修改 |
| `bash` | 执行命令并返回标准输出、错误和退出码 |
| `grep` | 按内容搜索：优先外挂 `rg`，缺失时降级 POSIX `grep` |
| `find` | 按路径 / 名字搜索：优先外挂 `fd`，缺失时降级 POSIX `find` |
| `ls` | 列目录（纯 `read_dir`，不起子进程） |
| `ocr` | 读图取文字 + 像素坐标（外挂 `tesseract` / macOS Vision，是唯一的图片输入通道） |
| `websearch` | 联网搜索：走确定的后端链（一张 `const TABLE`，不建 trait） |
| `webfetch` | 抓网页 → Markdown → 落盘 + 文件头 + 指针，返回绝对路径供 `read` / `grep` 续读 |

**注册顺序即契约**：`read` → `write` → `edit` → `bash` → `grep` → `find` → `ls` → `ocr` →
`view_image` → `websearch` → `webfetch`（共 **11 个**，这是子表 / 基础表），
与 `apps/ys-agent/src/toolset.rs::builtin_plugins` 的 `order` 同源 —— 顺序决定
`ToolRegistry::specs()` 与系统提示词里工具清单的顺序，**勿重排**。
工具仍实现通用 `Tool` 接口，Runtime 不感知 Coding 语义。

> **真值在哪**：顺序的唯一声明处是 `builtin_plugins()` 里各插件的 `order`（升序折表），
> 测试侧用**独立的** `EXPECTED_ORDER_FOR_TESTS` 字面量对账 —— 两边都改才能保持绿，
> 这正是它要拦的漂移。父表 = 本表 + 追加段（`bash_bg` / `subagent_async` / `subagent_send` /
> `todo`），子表 **就是**本表（子 agent 无后台能力、无清单）。

> **状态（2026-09-17）**：`grep` / `find` / `ls` **已实现**（外挂 `rg`/`fd` → 降级 POSIX `grep`/`find`，绝不下载）；
> 见 `docs/design-final/search-tools.md` 与 ADR-0015。`git` 工具仍未做。
>
> **状态（2026-09-18）**：`websearch` / `webfetch` **已实现**，落在新 crate `adapters/tools-web`
> （**本仓库第一个带网络**的工具适配器；`tools-basic` 保持无网络，由 crate 边界强制）；
> 见 `docs/design-final/tools-web.md` 与 ADR-0016。至此默认工具共 **9 个**。
>
> **状态（2026-11-04）**：`ocr` **已实现**，落在 `adapters/tools-basic/src/ocr/`
> （macOS Vision 优先、`tesseract` 兜底；只读输入，落盘只在 `<temp>/yushan-ocr/`）；
> 见 `docs/design-final/ocr-tool.md` 与 ADR-0068。至此默认工具共 **10 个**。

### 项目上下文与 Coding Prompt

`CodingContextProvider` 负责按需发现当前工作目录、项目根目录、`AGENTS.md`、`CLAUDE.md`、`README.md`、`Cargo.toml`、`package.json`、Git 状态和用户显式提供的文件。

```rust
#[async_trait]
pub trait ContextProvider: Send + Sync {
    async fn provide(
        &self,
        request: &ContextRequest,
    ) -> Result<Vec<ContextItem>, ContextError>;
}
```

上下文通过 `before_model_request` Hook 注入，不写入通用 Runtime。Coding Prompt 同样由独立 Renderer 生成。

### Coding Hooks

```text
before_model_request  → 注入项目上下文和 Coding Prompt
before_tool_call      → 更新操作状态和界面
after_tool_result     → 整理命令或编译错误
turn_finished         → 更新会话状态
run_finished          → 生成变更与验证摘要
```

### 会话与入口模式

Coding Session 在通用消息之外记录工作目录、模型、Git 分支、Agent 配置和上下文压缩信息。建议提供四种入口：

```text
ys-agent                 交互式 TUI
ys-agent -p "task"       单次 Print 模式
ys-agent --json          JSON 事件模式
ys-agent --rpc           RPC 集成模式
```

第一版必须支持交互式 CLI、Print 模式和 JSON 事件模式；TUI、RPC、会话分支和上下文压缩可以后续增加。

**`-p` / `--json` 的回合数**：两条入口都有跨回合推进的外层 `loop`（`apps/ys-agent/src/main.rs:2410`、`:2558`）。
继续条件只有一份（`turn_advance::advance`）：有未完成清单项则再起一轮，清单为空时退回一期 `git HEAD` 判据
（`follow_up_on_commit` 开关，至多一次）。模型不写清单且开关关 ⇒ 跑完即退出，与单回合行为一致。
`Envelope.turn` 逐轮递增，多回合输出可区分。详见 `docs/design-final/todo.md` §1.10。

**会话归属（ADR-0010）**：会话由接线器持有，不由 Agent 持有。`/new` 是**换一条会话日志**（agent 不知情）；队列即该日志「处理到哪了」游标之后的视图。详见 `docs/arch/gap-closure/context.md`。

### Coding Agent 组装

```rust
let agent = AgentBuilder::new()
    .model(model)
    .tool(ReadTool::new(workspace.clone()))
    .tool(WriteTool::new(workspace.clone()))
    .tool(EditTool::new(workspace.clone()))
    .tool(BashTool::new(workspace.clone()))
    .hook(ProjectContextHook::new(context_provider))
    .hook(CodingPromptHook::new(prompt_renderer))
    .session(session)      // 会话实例；agent 不持有其所有权语义，见 ADR-0010
    .events(events)        // 事件出口；异步推式，见 ADR-0009
    .build();
```

**事件出口（ADR-0009）**：`EventSink::emit` 为异步；信道有界、容量可配，传递 `Envelope { source, turn, event }`。消费者可为 `-p` / `--json` / TUI / 回放。

## 11. 实现路线

1. **最小闭环**：实现 Core、Model、Tool、Session、Event、Loop、最小 ToolRegistry 和 Runtime；Mock Model 可以完成文本回复和 Tool Call。

2. **可用适配器**：增加 OpenAI-compatible、DeepSeek 和 JSONL Session。

3. **静态组件生态**：扩展 Registry、增加可替换 Loop、SQLite Session、UI 适配器和 Runtime Hook Dispatcher。

4. **动态插件**：增加 Manifest、稳定 ABI、动态库加载、组件注册和 Hook Adapter。

5. **Coding Agent MVP**：组装 Coding Prompt、项目上下文、read/write/edit/bash、Print 模式和 JSON 事件模式。


## 12. 测试矩阵

| 模块  | 重点测试 |
| --- | --- |
| `ys-core` | 消息、Tool Call、事件和序列化；**终止原因（含 `NoOutput`）的序列化字面量契约**；`ToolResult.end_turn` 默认省略键、为真时往返 |
| `ys-tool` | `head_tail` 头尾混合裁剪**纯函数**（无 IO、无全局状态）：`omitted_bytes` 报出**源文本**中被跳过的字节数（含行尾与行间换行符）；**预算不放宽**：头 ≤ `head_bytes`、尾 ≤ `max_bytes − head_bytes`、头尾合计 ≤ `max_bytes`、头尾行数之和 ≤ `max_lines`；头尾不重叠；单行超预算 ⇒ **须**取该行的**前缀**而非整段让位；取不到时必须报出 `omitted_bytes`（不得静默丢失）；**恒等式**：源文本字节被「头 + 跳过段 + 尾」完整瓜分；crate 根可达（`ys_tool::head_tail`） |
| `/effort`（思考档位） | `EffortLevel` 七档 `FromStr` / `Display` / serde 往返（`default` 与未知值被拒）；`SetEffort` 协议双形态往返；`SessionMeta.effort` 可缺省与往返；有效强度 = 会话覆盖 > 配置默认（`high`）；provider 能力门控（`supports_reasoning_effort`）；`set_effort` 重建模型 / 无凭证清空 / 不支持提示；`/resume` 还原、回合末三态写穿；TUI 四形态解析与本地显示 |
| provider 方言与目录过滤 | **方言折叠**（`EffortDialect`）：`Verbatim` 逐字透传；`Glm` 按代际折叠（5.3 / 5.2 / 更早三代际逐档）；`Mimo` 折叠到该端点实测合法集（`off`/`minimal`→`low`、`xhigh`→`max`）；白名单外取值不发；**模型级门控 fail-closed**（识别不出模型身份 ⇒ 不发）；**跨方言不外溢**（折叠不得改变别的 provider 的 wire 值）。**目录过滤**（`catalog_exclude`）：按 id 的 `-` 分段精确匹配（非子串）；过滤发生在「取起始模型」**之前**；过滤规则只挂指定的 provider；目录排除词表 ≡ 「音频词表 ∪ 禁用词表」 |
| `BasicLoop` | 文本回复、工具调用、模型错误、工具错误、取消、最大轮数、增量拼接与终态消息一致、截断保护；**工具超时闸（工具声明 → `bash_timeout` → 300s）**；**并行批闸门与保序**（默认串行 `C1,R1,C2,R2` 不变；全 safe 才并行 `C1,C2,R1,R2`；混合退回串行；`max_parallel_tools` 限流）；**空 / 纯思考响应 ⇒ `NoOutput`**（不再静默当 `Completed`，空白字符同样算空）；**空响应重试一次**（首轮空 + 次轮正常 ⇒ `Completed`、`rounds == 2`；两轮空 ⇒ `NoOutput`、`rounds == 2`；`retry_empty_response = false` ⇒ 首轮即 `NoOutput`、`rounds == 1`；**催促轮关掉思考**（`empty_retry_round_disables_thinking`））；**截断续写一次**（纯文本截断 ⇒ 回喂续写催促 + 继续，续写后完成 ⇒ `Completed`、`rounds == 2`；续写仍截断 ⇒ `Truncated`、`rounds == 2`；带工具调用的截断仍整批作废 + 继续，不设上限）；**回合级工具输出闸门**（超预算降最旧、保留最新、配对完整；`budget = 0` / 未超预算 ⇒ 会话逐字节不变）；**重复工具调用批闸**（连续同形批到 `repeat_nudge_at`：命中批跳过不执行、不发 `ToolCall`、回 `is_error` 且 ToolUse/ToolResult 配对完整；下一轮 `AdviceInjected{kind: Repeat, threshold}` 不落 session；同一连串只提醒一次、换签名/空批重新起算；收卷轮优先作废其余提醒；库面默认 `0` 关闭、app 默认 `3`；含 `subagent_await` 的批免于跳过）**；**工具请求结束回合**（`ToolResult.end_turn` 在并行段与串行段都传播，回喂后直接 `StopReason::Completed` 收场，不再调模型）|
| `插话打断工具`（ADR-0091） | **探针非消费**（`has_pending_steer` 后 `take()` 仍取回；队列 `[Compact, Steer]` 取走 `Compact` 后仍为真）；**只认 `Steer`**（`Compact`/`Deferred`/`Abort` 不置位）；**`Abort` 优先于 `Steer`**；`Steered` 结果 `is_error=false` 且已产出输出照旧回喂；`Compact` 不打断（跑到 `Eof`）；**同批剩余串行调用被跳过**（不发 `ToolCall`、配对完整）；**`ChildBoundary` 探针只看 `own`**（父插话不打断子）；`ocr` 候选链被打断即短路不试下一后端；TUI 「正在打断…」 → 「已进入上下文」 |
| `TUI 滚动`（视窗化） | **视窗渲染 ≡ 整段渲染**（逐行相同）；N4（逐条目折行之和 == 整段折行）；**视窗有界**（送进渲染的行数 ≤ 视窗高 + 1，与 transcript 长度无关）；内容未变 ⇒ 不重新解析；**视窗原地不动**（新内容到达不把视窗拽回底部）+ 状态行「↓ 有新内容」提示位；跳到最新/最早（`End` / `Ctrl+End` / `Ctrl+↓` / `Ctrl+Home` / `Ctrl+↑`）；`PageUp/PageDown` 步长 = 视窗高 − 1（ADR-0045） |
| `Registry` | 注册、查找、重复名称和缺失组件 |
| `Session` | 追加消息、保存恢复、空会话和损坏数据；损坏行跳过计数，悬空 `ToolUse` 合成错误结果并先原子落盘，修复摘要一次性取出 |
| `EventSink` | 事件顺序、失败传播和 Noop Sink |
| `HookDispatcher` | Hook 顺序、Observer 错误、Transform 修改和 Control 决策 |
| 动态插件 | Manifest、ABI 版本、组件注册、Hook 注册、初始化失败和生命周期 |
| Coding Agent | 项目上下文发现、四个默认工具、Print 模式、JSON 事件和会话恢复；会话默认新会话（零目录扫描）、`--resume`（pick / 指定 / 非 TTY 与空列表的两种收场）、meta 首行（title/provider/model/tokens）与 resume 的模型恢复优先级（`cfg` 完整凭证 > meta > `state.toml` > 首个有凭证）；**恢复韧性**：悬空工具调用补错误结果并先落盘，坏行跳过计数，修复摘要三模式可见且排在会话回放之后（ADR-0043）；**退出时三模式都打 `session: <id>`**（TUI 退出回放后 / 一次性收尾，仅对已落盘会话，见 ADR-0032）；**工具调用效率**：bash 描述写明 cwd 契约（每次从工作区根起新 shell、`cd` 不跨调用）、`read` 描述点明 `offset`/`limit` 区间读、只读工具（`read`/`grep`/`find`/`ls`）声明 `is_concurrency_safe`（批内全只读才并行，混入 bash/write/edit 自动退回串行，见 `apps/ys-agent/src/toolset.rs` 的准入表测试）；**工具调用可观测性**：debug 结构化日志的 `tool_call` 记录带 `command_fp`（重复命令的稳定指纹；命令类工具给数字、非命令类工具给 `null`；只落指纹、不落命令正文）；**单回合输出收窄**：`grep` 专用结果预算（单条 ≤ 16 KiB，截断 notice 带收窄指引）、软阈值提示（≥8 KiB）、`context` 上限（≤5）、`read` 大结果软阈值提示、「先窄后宽」guideline；**空产出（`NoOutput`）三处可见**：TUI 一行 System 提示 + `-p`/`--json` 退出码 1 + stderr 一行；TUI：turn 活渲染（提交即见 + Working 动画 + Turn 行）、事件路径取消、slash 命令时 TUI 让位（真实终端执行）、退出回放按 thinking 开关打印对话、单键退出、默认仅对话窗口（status/footer 可选面板）；**subagent 派发**：工具表前缀不变量（父 13 元 = 10 基础 + `bash_bg` + `subagent_async` + `subagent_send`，子 10 元，同表构造两次逐字节相同，追加段顺序即契约）、`subagent_async` 工具（子失败不拖垮父 + `is_error`）、usage 上卷、**每回合派发总量上限**、产物目录 sweep 与 `[paths].subagents`、`model` 名解析失败 fail-closed、父子提示词的能力边界声明（按工具表派生）；**工具表元数契约**：父表**不含**已删除的同步 `subagent`（精确相等断言，非子串）；**新增工具同步上移元数**（`ocr` 已注册：子表 10 元 / 父表 13 元 / explore 子表 8 元，子表仍是父表 JSON 的字节前缀）；**TUI 问答边界**：每条非首条可见 `User` 之前恒 2 行空白（首条不留白；滚动数学与退出回放同形）；**TUI 行动块**：条目按 `LineClass` 分 `Prompt`/`Action`/`Content` 三类，行动块（思考 + 工具）缩进 2/4 格并降为暗灰，类别变化处留 1 行块边界（与问答边界正交叠加；不可见条目不留白） |
| `subagent_await` 声明式等待（ADR-0094、`docs/arch/wait-pause/design.md`） | 真实会话 id 置位与核销（`SubagentRunner::session_id()` 与 `deliver` / `is_parked` 同源）、空集合不 park、全量句柄与双路投递才解除、会话隔离；`end_turn` 立即收场且追问链 `Advance::Parked` 暂停；结果到齐自动起新回合；重复调用不被 `RepeatTracker` 跳过 |
| 后台命令执行 | 落盘目录契约（`[paths].bg` 须为**绝对路径**；缺省 `<root>/bg`）；句柄单调递增且**永不复用**、条目带会话字段并在 poll 时核对（跨会话句柄不命中）；六个清理点（abort / 回合预算到点 / `/new` / `/resume` / 进程退出 / panic 兜底）**按会话过滤**；轮询按字节偏移**只给增量**；`bash_bg` / `bash_poll` 的 spec、工具表检查与并行准入（两者**均非** `is_concurrency_safe`）；两个工具**已注册**进父表（父 13 元 / 子 10 元 ⇒ 子 agent 天然没有后台能力），as-built 见 `docs/design-final/coding-agent-tui.md` §19 |
| 任务延迟优化（`docs/arch/task-latency-optimization/`，A1–A7） | **A1 度量**：`TurnTotals` 多轮累加（`rounds` / `tool_calls` / 三段耗时 / `input_tokens` / 缓存桶）与 `summary_line` 定形行（整数、grep 友好、无浮点漂移）；缓存分母**只算上报过的轮**、全未上报 ⇒ `cache_pct=n/a`；**读数只进 debug 与 bench**（`ev="run_reading"` + `bench-summary.json`）—— `-p` / `--json` 不打运行读数（stdout 只给结果、stderr 只在异常时说话），TUI transcript 也不装读数，状态行尾段改为 locale 钟点 `HH:MM` + 会话时长（ADR-0067）；**A2**：`read` 的 `required` 不含 `path`、与 `paths` 对齐，只给 `paths` 成功，两者都缺 ⇒ `InvalidInput`；**A3**：探索侧聚合命令指引（门控 `read|grep|find|ls` 任一）——含 `Explore with one command` / `rg -n --context` / `.gitignore`，且**不含**旧四条逐工具禁令；写入侧 `edit`/`write` 指引（门控二者任一）——`never with scripts`（脚本化写入绕过精确匹配）、**允许多次调用拆分**；**A4**：回合内**累计**工具调用数（单调、多调用轮不清零），到阈值（默认 12）**且 `tpr < 1.5`** 才注入并阈值翻倍（12→24→48）；`tpr >= 1.5`（已在批处理）**不触发也不推进阈值**、不落 session；**A5**：`effective_context_window = min(声明, cap)`（`cap=0` 不封顶）且压缩触发 / 保留 / 回合预算三处同源，`child_limits_for` 不绕过父 cap（父 200k + 子声明 1M ⇒ 子 200k），`/status` 在 declared ≠ effective 时渲染 `200k / 1M (capped)`；**A6**：`soft_round_advice_at` 默认 60、触发后 60→120→240 翻倍、每回合重置、不落 session、`0` 关闭；**提醒通道**：注入优先级 `narration > A4 > A6`、**每轮至多一条**、未发标志顺延不清零 |
| subagent `explore` 模式（`docs/design-final/subagent-explore.md`） | **`SubagentMode` 解析**：缺省 / `"general"` ⇒ `General`、`"explore"` ⇒ `Explore`，其余值（含非字符串）⇒ `InvalidInput` fail-closed；**工具集**：explore 子表 8 元且不含 `write`/`edit`，general 仍 10 元；**硬预算**：`EXPLORE_MAX_ROUNDS = 8` / `EXPLORE_WALL_CLOCK = 300s` 与父配置取 `min`，general 不受影响；**提示**：explore 不加载 `<project_context>`、含 `EXPLORE_SEARCH_METHOD` 与有界 `EXPLORE_REPORT_FORMAT`、无 narration 指引；**派发指引**：父提示的成批探索指引（`mode="explore"`）门控 `subagent_async` 在场才渲染、子提示不含；**stdin**：`bash` 子进程 stdin 为 `Stdio::null()`（读 stdin 的命令不阻塞） |
| subagent 异步收敛（`docs/design-final/subagent-async.md`，ADR-0065） | **①`subagent_send` 通路**：`send("sa1.1", msg)` 后子的 `own.take()` 得到 `Boundary::Steer` 且角色为 `Role::User`、正文逐字相等；`BasicLoop` 的 `drain_boundary` 在下一个轮边界 append 并 `continue`，该 Steer 出现在下一轮 `ModelRequest.messages` 里；**②fail-closed**：未知 handle / 已收尾（`Weak` 升级失败）⇒ `Err` 且正文含当前有效 handle 列表（变异：返回 `Ok` ⇒ 红）；**③句柄跨回合唯一**：两个不同 turn 各派发一次 ⇒ `sa1.1` / `sa2.1` 不相等且匹配 `^sa\d+\.\d+$`（变异：turn 硬编码 ⇒ 红）；**④父回合不等待**：子模型睡 400ms，父第 1 轮派发后立刻给最终答复 ⇒ 父回合收场时子仍在跑；**⑤结果自动起回合**：父回合结束后子才返回 ⇒ 出现第二个回合（父 `complete` 被再次调用）、该回合请求含子结果正文、且全程无 `Request::Prompt`（变异：唤醒臂改 `continue` 只提示 ⇒ 红）；**⑥工具表元数与名字**：父表 13 元且不含 `subagent`、含 `subagent_async` / `subagent_send`，追加段顺序 `bash_bg` → `subagent_async` → `subagent_send`，子表 10 元（不含追加段三个工具）；`SubagentAsyncTool::is_concurrency_safe() == true`；**⑦插话后仍能收尾**：子跑 ≥2 轮、中途 `send` 一条 ⇒ 子 `stop_reason == Completed`、转录 `.md` 已落盘、不出现 `LoopError`（变异：`take()` 吞掉 `Steer` ⇒ 红）；**⑧表语义**：`deliver` 已绑定 ⇒ 直接进边界源（返回值 `true`）、未绑定 ⇒ 留表（`false`）且 `has_pending` 为真；`has_pending` **只读不取**（连续两次为真，`take_pending` 一次清空）；晚 drop 的旧绑定不抹掉新落点（代数）；`notify_one` 存 permit ⇒ 无等待者时唤醒不丢 |
| 插件内核（`ys-plugin` M1，`docs/design-final/plugin-kernel.md`） | **六态生命周期 + `inertia` 互斥**：`Pending → Loading → Active`，`apply` 失败 ⇒ `Failed`（副作用已撤销），依赖消失 ⇒ `Unloading → Pending`；**依赖唤醒连锁**（先挂消费者后挂提供者、A→B→C 到不动点）；**逆注册序撤销 + 单个清理 panic 不阻断其余**（`catch_unwind`）；**双次 dispose no-op**（`Disposer` 与 `fiber.dispose()`）；**撤销即依赖失效**（下游自动卸载、再 `provide` 重载）；**`apply` 失败不残留服务**；**事件按名字绑定契约**（同名换负载类型 ⇒ `EventPayloadMismatch`、换模式 ⇒ `EventModeMismatch`）；**瀑布快照游标**（分发途中注册不影响在飞链条；不调 `next` 即短路）；**`shutdown` 撤销根与全部子 fiber 的 `provide`/`on`/`effect`**；**锁序 `services → state → inertia`**（`provide` 释放 `services` 锁后才唤醒，并行 `provide` + `plugin` 不超时）；**零 `ys-*` 依赖、零 tokio 边界未破**（`ys-core`/`ys-event`/`ys-protocol` 的 normal 依赖树无 tokio） |
| 代码规模（`scripts/lint-fn-length.py`，ADR-0081） | 函数长度上限 **100 代码行**（排除空行、行注释与块注释；`fn` 行到函数体右花括号）：扫描器自测（`--self-test`，含注释/字符串/原始字符串/生命周期干扰字面量）、`par-test.sh` 每次测试前先跑 lint 与自测、超限即失败（退出码 1）、不得用 `#[allow(clippy::too_many_lines)]` 绕过 |
| 函数名长度（`scripts/lint-fn-name.py`，ADR-0090） | 非测试 fn 名上限 **32 字符**；**测试函数全部豁免**（`#[test]` / `#[tokio::test]` / `#[cfg(test)] mod` 内 / `tests/` 目录）：扫描器自测（`--self-test`，含注释/字符串里的 `fn` 不误报、测试属性与 `cfg(test)` 块豁免边界、32 过 / 33 报）、`par-test.sh` 每次测试前先跑自测与 lint、超限即失败（退出码 1）；参数表过宽时折成 `ToolOpts` 类结构体而不是把参数名写进函数名 |
| 权限配置不可变（`docs/arch/permission-immutability-and-friction/`，ADR-0101/0102） | **M1–M15 不变量**：受管树落 `<repo>/.yushan/worktree/<名>` 且不进 `git status`；`/cd`、`/resume`、`/agent`、技能重扫**不**重造 `Exec`（只有 `/sandbox` 采用重建出的那份）；`bash` 的 `worktree` 入参只换 cwd；删 `git_dirs_outside`，写根只由启动期 workspace + 纯路径推导 `derived_repo_root` 定；`ProbeKey` 去掉 workspace；宿主 git 加 `-c core.fsmonitor=false -c core.hooksPath=/dev/null`；落点/exclude 软链被拒；文件类工具走 `__fsop` 子沙箱子进程（写根外 ⇒ 拒绝，写根内逐字节同今；软链逃逸被拒；沙箱开着但拿不到自身路径 ⇒ fail-closed 不直通）；`ocr` 也接同一份 `Exec`；拒绝文案带本次写根 + `/sandbox off`；`bash`/`bash_bg` 未知入参硬报错；同错自停只提醒不跳过（`error_signature` + `observe_error`）；`install.sh` 同时产出 `ys-agent` 与 `ys-seabox`；`test-runner.sh` 的 `mkdir` 失败回退 |

## 13. 总结

```text
用最小的核心类型表达 Agent 状态，
用独立组件提供模型和工具，
用可替换 Loop 驱动执行，
用事件流连接 UI、日志和持久化，
用 Hook 参与生命周期和流程控制，
用静态编译获得轻量性，
用动态插件获得可扩展性，
用独立 Coding Agent 组合提供代码开发体验。
```
