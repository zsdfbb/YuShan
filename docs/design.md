# YuShan 设计规范

> 一个用于组装 Agent 的轻量 Rust Runtime，而不是一个自带所有功能的完整 Agent 产品。

**定位**：本文写**抽象契约与当前主要现实设计** —— 接口、不变量、边界条件、必须满足什么。
它由下层的 `docs/adr/`（决策）上卷而来，
结构骨架见 `docs/architecture.md`，不可让的边界见 `docs/principles.md`。

项目负责模型调用、消息状态、工具调用循环和事件流，并把安全能力作为可选组件内置（OS 级沙箱、审批、权限门），可按本地个人使用场景与企业协作场景组合。**OS 层的强制点（内核沙箱规则、工具调用前的审批门）由本仓实现**；策略来源、多租户安全与业务级隔离由上层项目负责。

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

## 2. 设计原则

**这一节的权威来源是 [`docs/principles.md`](principles.md)**：P1 权限、P2 组件化、P3 省资源。
本文不重复表述，只留下面三条**不在 P1–P3 里、但约束具体设计形状**的原则，
它们的展开在 `docs/architecture.md`（结构）与本文（契约）。

### 执行与状态分离

`AgentLoop` 决定下一步做什么，`Session` 保存已经发生了什么，`Model` 和 `Tool` 分别提供外部能力。

### 事件是一等接口

模型增量、工具调用、工具结果、错误和运行完成都通过事件流暴露；事件可以同时用于 UI、日志、持久化、测试和回放。
**事件只观察，不能改变执行路径**；要控制流程就把机制做进工具、Loop 或 Compaction（§6）。

### Loop 可以替换

基础版本提供 `BasicLoop`。`AgentLoop` 是接口，换实现（流式、规划、回放）不修改
`Model`、`Tool`、`Session` 接口。

## 3. 整体架构

分层图、依赖方向、未采取 tokio 边界的图都在 `docs/architecture.md` §1（唯一真值，不在此重画）。
本仓只有一条硬约束：**依赖只能向下，不能向上**（`docs/principles.md` P2 推论 1）。

## 4. 运行时组件关系

```mermaid
sequenceDiagram
    participant App as 应用
    participant Agent as Agent Runtime
    participant Session as Session
    participant Model as Model
    participant Tools as Tool Registry
    participant Events as Event Sink
    App->>Agent: run_turn(input, AgentPorts)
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

**端口而非字段**：`Agent` 不持有会话、事件出口、模型（三者归接线器），每次 run 经
`AgentPorts<'a>` 借入（`model` / `session` / `events` / `boundary` / `subagent`）——
**`Agent` 因此是无状态执行器**，`/new`、`/model` 这类命令只改接线器，agent 全程不知情（ADR-0010）。
结构形态见 `docs/architecture.md` §1.2。

### `ys-core`

定义所有组件共享的稳定数据：

```rust
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

#[non_exhaustive]
pub enum ContentBlock {
    Text { text: String },
    ToolUse { id: ToolCallId, name: String, arguments: serde_json::Value },
    ToolResult { tool_call_id: ToolCallId, content: String, is_error: bool },
    Image { path: String, detail: Option<ImageDetail> },
}
```

核心类型还包括 `ModelRequest`、`ModelResponse`、`Usage`、`AgentEvent`、`EventError`、`SessionError` 和各类 ID。
**`#[non_exhaustive]`** 的枚举新增变体不算破坏性改动，消费者必须带通配臂。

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

`ModelEventSink` 是模型侧窄事件口（只承载模型事件：`TextDelta` / `ThinkingDelta`），与 run 级 `EventSink` 分离，为动态插件保持模型适配器的最小 ABI 面（ADR-0004）。**`ModelEventSink` 必须保持同步 `fn`**（P2 推论 3）。

适配器只有一个：`adapters/model-openai-compatible`（覆盖 OpenAI 兼容方言与目录）。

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

`ToolSpec` 至少包含 `name`、`description` 和 `input_schema`。`ToolRegistry` **只负责按名称查找工具**；权限判定归组合层在调用前执行（见 `docs/architecture.md` §2.2）。

`Tool` 另有两个不进 `ToolSpec` 的默认方法：`timeout()`（per-tool 墙钟上限，优先级：工具声明 → `bash_timeout` → 300s）与 `is_concurrency_safe()`（默认 `false`）。`ToolContext` 携带 `boundary`（取消探针，工具可自愿检查，Loop 不强制中断执行中的工具）、`cwd` / `workspace_root`、`summarizer`、`subagent` 与 `tool_budget`。

### `ys-session` 与 `ys-event`

```rust
pub trait Session: Send {
    fn messages(&self) -> &[Message];
    fn shared_messages(&self) -> Arc<Vec<Message>>;    // 共享快照，覆写实现应为 O(1)，不深拷
    fn take_recovery(&mut self) -> Option<SessionRecovery>;
    fn meta(&self) -> Option<&SessionMeta>;
    async fn set_meta(&mut self, meta: SessionMeta) -> Result<(), SessionError>;
    async fn append(&mut self, message: Message) -> Result<(), SessionError>;
    async fn clear(&mut self) -> Result<(), SessionError>;
    async fn replace_all(&mut self, messages: Vec<Message>) -> Result<(), SessionError>;
}

pub trait EventSink: Send {
    fn try_emit(&mut self, event: AgentEvent) -> Result<(), AgentEvent>;
    fn emit<'a>(&'a mut self, event: AgentEvent)
        -> Pin<Box<dyn Future<Output = Result<(), EventError>> + Send + 'a>>;
    fn begin_turn(&mut self, _turn: u32) {}            // 回合边界告知
}
```

**`Session` 实现**：`MemorySession`（内存，测试用）与 `JsonlSession`（JSONL 落盘，生产路径）。
**`EventSink` 实现**：`NoopEventSink`（静默）、`CollectingSink` / `FailingSink`（测试替身）、
`ChannelSink`（有界信道，见 `docs/architecture.md` §4.2）。

**`EventSink` 契约**（ADR-0009 修订 ADR-0004 的同步定义）：两个方法的处置不同 ——
`try_emit` 是**同步快路径**，`Err(event)` **仅表示「消费者已消失」**（信道满时实现必须内部缓冲）；
`emit` 是**异步慢路径**（背压点）。**每个 run 恰好一个终局事件**（`RunFinished` / `RunFailed`）；
信道有界、容量可配，传递 `Envelope { source, turn, event }`。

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
EventSink 发送失败                      → 终止回合（观察者消失不是取消，见 §11.3）
```

`RunResult` 携带终止原因、累计 `Usage`、轮数和最终消息（仅 Completed 时为 Some）；错误路径经 `Err(LoopError)` 返回，不产生 `RunResult`。错误回喂与协作式取消的决策记录见 ADR-0001 与 ADR-0002，终局事件不变式见 ADR-0004。

「空响应重试一次」由 `RunLimits::retry_empty_response`（默认 `true`）闸门控制，只对**未被内容过滤**的空回复生效 —— 截断已在 8b 分流、`ContentFilter` 重发同样会被过滤，两者不催；**未识别的 `finish_reason`（`Other`）仍催**（provider 省略该字段很常见，归一化为 `Other("")`，不催就等于静默停摆）；重试消耗一个轮，受 `max_rounds` 与轮边界 abort 约束，仍空才判 `NoOutput`。**这一次催促的请求关掉思考**（`ThinkingOverride::off()`）：推理模型把输出预算全花在思考上时，同一份请求重发只会再空一次。「回合级工具输出总量闸门」由 `RunLimits::max_turn_tool_result_tokens`（库默认 `0` = 关闭；app 侧取 `context_window / 4`）闸门控制，算法在 `crates/ys-loop/src/turn_budget.rs`。

注：「HTTP 200 但响应 `Content-Type` 非 SSE」（网关页 / JSON 错误体）在适配器侧即报 `Provider` 错（Fatal、不重试），不再落成 `NoOutput`。

「截断续写一次」（ADR-0035）：纯文本被截断（`finish_reason = length` 且无工具调用）时，回喂 `TRUNCATED_CONTINUE_PROMPT`、`continue` 让模型接着做完；**只续一次**（循环内一次性标志，非计数器），第二次截断才以 `StopReason::Truncated` 收场。带工具调用的截断仍整批作废 + 错误结果回喂 + 继续（ADR-0020 决策 3），**不**受此上限约束。诚实性不靠「立刻停」保证，而由「绝不因截断判 `Completed`」保证。

## 6. 流程扩展：Event / Tool / 追问

**本项目有意不建通用 Hook 系统**（ADR-0014）。四者边界：

```text
Event      发生了什么        （只观察，不可改流程）
Hook       下一步怎么处理      （可改、可控制；有意推迟，当前无消费者）
Component  谁来提供能力        （Model / Tool / Session / EventSink）
Loop       按什么规则推进
```

**硬边界**：只有「不能改那个工具、却又要加工它的结果」时 Hook 才不可替代；
工具在你自己手里 ⇒ 在工具内部做，别建 hook。新需求先按 `docs/extension-points.md`
的判断链分桶（Event 消费者 / Tool / Follow-up / Compaction / Hook），**七个用例零个需要 Hook**。

**当前实际存在的扩展点**：

| 扩展点 | 在哪 | 形态 |
|---|---|---|
| **Event 消费者** | `EventSink`（`ys-event`） | 观察、副作用；不改流程 |
| **Tool** | `ToolRegistry`（`ys-tool`） | 由模型决定何时调 |
| **Compaction（回合内）** | `BasicLoop` 的轮边界家务 | 缩上下文，不增回合数 |
| **Follow-up（回合之间）** | `app_loop`（`turn_advance`） | 系统再起一轮 |

**若将来真要落地 Hook**（需先有真实消费者）：Hook 按类型分 Observer / Transform / Control，
按优先级升序执行（同级按注册顺序）；Observer 出错记录并继续，Transform 出错终止当前阶段，
Control 的决策由 Runtime 执行。只支持启动时注册，不支持运行期热插拔。

## 7. 静态组合

**装配期把能力折成两个东西**：一张有序工具表 + 一段系统提示词。`AgentBuilder` 只装
**工具 / Loop / 运行限制 / 工作目录 / 审批 / 摘要 / 系统提示词**——
模型、会话、事件出口都由调用方经 `AgentPorts` 借入，不在 builder 上（§4）。

```rust
let agent = AgentBuilder::new()
    .tools(tools)                       // 有序工具表，顺序即契约（§10）
    .system_prompt(prompt)              // 段序固定，见 §10
    .working_dir(cwd, workspace_root)   // 只换执行位置，不改权限配置（P1）
    .limits(limits)                     // max_rounds / context_window / 压缩与预算档
    .approval(AutoApprove)              // 工具调用前的审批门（P1）
    .build()?;                          // 省略 agent_loop ⇒ 回落 BasicLoop
```

| builder 方法 | 装什么 |
|---|---|
| `tool` / `tools` | 有序 `ToolRegistry`（`spec()` 构建期调一次） |
| `limits` | `RunLimits`（`#[non_exhaustive]`，只能 `default()` + 字段赋值） |
| `working_dir` | `cwd` 与 `workspace_root` |
| `approval` | `ApprovalHandler`，由 `ys-loop` 在派发工具前调用 |
| `agent_loop` | 换 `AgentLoop` 实现；不调则 `BasicLoop` |
| `summarizer` | 一次性摘要能力（压缩用） |
| `system_prompt` | 整段提示词文本 |

**注册顺序即语义**：工具表顺序决定 `ToolRegistry::specs()`、系统提示词里工具清单的顺序，
以及父表/子表的**字节前缀不变量**（§10）。

**可选能力靠 crate 边界 + feature 挂上去**，关掉时它不在依赖图里（结构见 `docs/architecture.md` §1.3）。
当前全仓只有一条 feature 轴：

```toml
# adapters/tools-basic/Cargo.toml
[features]
default = ["sandbox"]
sandbox = ["dep:ys-seabox", "dep:anyhow", "tokio/net"]
```

**运行时依赖边界（ADR-0012）**：不宜对 tokio 做 feature 门控。实际边界是——**纯契约层**
（`ys-core` / `ys-event` / `ys-protocol`）保持运行时无关；**执行层**（`ys-session` / `ys-loop` /
`ys-runtime`）可直接依赖 tokio。`ys-component` 不经自身代码用 tokio，但经 `ys-session` 间接引入。

## 8. 动态插件

**当前的插件内核是 `crates/ys-plugin`（最小 cordis 内核）**，**不做动态库加载、无 Manifest、无稳定 ABI**。
它是运行期扩展机制，**不承担安全边界**，不支持热插拔（`docs/principles.md` P2 推论 5）。

```text
Plugin::inject()  声明所需服务 → 等提供方进入 Active 才调 apply
Plugin::apply()   provide 服务 / effect 清理 / on 监听器，全部挂到所属 fiber 的效果栈
```

**硬约束**：

- **零 `ys-*` 依赖**：`ys-plugin` 不依赖本仓任何其它 crate（`ys-core` / `ys-event` / `ys-protocol` 的
  normal 依赖树无 tokio 这条边界不被它破）。
- **撤销即依赖失效**：卸载 / 依赖消失 / `apply` 失败 / `app.shutdown()` 时按**逆注册顺序**
  自动撤销服务、清理与监听器；`apply` 失败不残留服务。
- **不跨边界传实现细节**（`docs/principles.md` P2 推论 3）：不跨动态库边界传 Rust trait object、
  Tokio 类型或跨库所有权对象。

决策见 ADR-0082。

## 9. Crate 结构

分层与依赖方向见 `docs/architecture.md` §1。下表只列当前存在的 crate 与它的职责。

```text
crates/                        # 运行时核心库（14 个）
├── ys-core/                   # 共享词汇与原语（零 tokio）
├── ys-config/                 # 配置格式层：路径派生 / TOML 编辑 / 旧 JSON 迁移
├── ys-event/                  # AgentEvent 与 EventSink
├── ys-model/                  # Model 接口
├── ys-tool/                   # Tool 与 ToolRegistry、ApprovalHandler
├── ys-session/                # Session 接口
├── ys-component/              # RuntimeContext / RunLimits
├── ys-loop/                   # AgentLoop 与 BasicLoop
├── ys-runtime/                # AgentBuilder 与 Agent（对外组装 facade）
├── ys-protocol/               # Request / Boundary / Outbound / Envelope（零 tokio）
├── ys-wiring/                 # 接线器：会话归属 / 有界信道 / 会话目录
├── ys-seabox/                 # OS 级沙箱（feature 可关）
├── ys-plugin/                 # 最小 cordis 插件内核
└── ys-tui-coding/             # TUI 渲染层（不依赖 ys-runtime）
adapters/                      # 可选实现，各自独立 crate
├── model-openai-compatible/
├── tools-basic/               # 文件与 shell 工具（含 sandbox feature）
├── tools-todo/                # 计划清单：TodoStore + todo 工具（ADR-0024）
├── tools-memory/              # 跨会话长期记忆
└── tools-web/                 # 联网工具（ADR-0016）
apps/
├── ys-agent/                  # 可执行入口：TUI / -p / --json 三模式
└── ys-weixin-channel/         # 微信 iLink 通道
```

## 10. Coding Agent 产品层

Coding Agent 是通用 Runtime 之上的独立产品组合，不把文件编辑、Shell、Git、项目上下文或 TUI 放进通用核心。

```mermaid
flowchart TB
    UI[Coding Agent CLI / TUI]
    CA[Coding Agent Assembly<br/>探测后端 → 折平工具表 → 算提示词]
    CT[Coding Toolsread / write / edit / bash …]
    CC[Coding Context项目约定文件 / cwd]
    CP[Coding Prompt装配期纯函数]
    RT[Generic Agent Runtime]
    MODEL[Model]
    SESSION[Session]
    EVENTS[EventSink]
    UI --> CA
    CA --> CT
    CA --> CC
    CA --> CP
    CA --> RT
    RT --> MODEL
    RT --> SESSION
    RT --> EVENTS
```

### 产品边界

| 通用 Runtime | Coding Agent |
| --- | --- |
| Model、Tool、Session 接口 | 系统提示词与默认配置 |
| BasicLoop、Event、Loop 可换 | 项目上下文注入（装配期算好） |
| Registry 和插件加载 | 有序工具表（§10「默认工具」） |
| 通用消息和运行状态 | CLI、TUI 和 coding session |

通用 Runtime **不认识 coding 语义**：文件编辑、Shell、项目上下文、TUI 都在产品层与适配器里。
外层没有独立的 `CodingLoop` —— 需要不同推进策略时换 `AgentLoop` 实现即可（§2「Loop 可以替换」）。

### 默认工具

**基础表 11 元**（= 子 agent 的表），**追加段 6 项**，**父表 17 元**；
`remember` 开关打开时父表 18 元（`remember` 必须在末位）。`explore` 子表 9 元（无 `write` / `edit`）。

| 工具  | 职责  |
| --- | --- |
| `read` | 读取完整文件或指定片段 |
| `write` | 创建文件或完整覆盖内容 |
| `edit` | 对已有文件执行精确修改 |
| `bash` | 执行命令并返回标准输出、错误和退出码 |
| `grep` | 按内容搜索：优先外挂 `rg`，缺失时降级 POSIX `grep` |
| `find` | 按路径 / 名字搜索：优先外挂 `fd`，缺失时降级 POSIX `find` |
| `ls` | 列目录（纯 `read_dir`，不起子进程） |
| `ocr` | 读图取文字 + 像素坐标（外挂 `tesseract` / macOS Vision），图片文字的唯一入口 |
| `view_image` | 只嗅头拿格式与尺寸，把**引用**交给模型适配器，像素与 base64 只在出站时发生 |
| `websearch` | 联网搜索：走确定的后端链（一张 `const TABLE`，不建 trait） |
| `webfetch` | 抓网页 → Markdown → 落盘 + 文件头 + 指针，返回绝对路径供 `read` / `grep` 续读 |

**注册顺序即契约**：`read` → `write` → `edit` → `bash` → `grep` → `find` → `ls` → `ocr` →
`view_image` → `websearch` → `webfetch`，与 `apps/ys-agent/src/toolset.rs::builtin_plugins`
的 `order` 同源 —— 顺序决定 `ToolRegistry::specs()` 与系统提示词里工具清单的顺序，**勿重排**。
工具仍实现通用 `Tool` 接口，Runtime 不感知 Coding 语义。

> **真值在哪**：顺序的唯一声明处是 `builtin_plugins()` 里各插件的 `order`（升序折表），
> 测试侧用**独立的** `EXPECTED_ORDER_FOR_TESTS` 字面量对账 —— 两边都改才能保持绿，
> 这正是它要拦的漂移。追加段固定顺序：`bash_bg` → `subagent_async` → `subagent_list` →
> `subagent_send` → `subagent_await` → `todo`（`remember` 视开关追加在末位）；
> **父表 JSON 必须以子表 JSON 去末尾 `]` 开头**（前缀不变量，`assembly.rs` 断言）。

### 项目上下文与系统提示词

**没有 `ContextProvider`、没有 Hook**：项目上下文与提示词段都在装配期由 `prompt` 模块**纯函数**拼出来，
`build_system_prompt(cwd, tools, catalogue) -> String`，产出一段文本交给 `AgentBuilder::system_prompt`。

**段序固定**（顺序即缓存前缀契约）：

```text
cwd 段（最前）→ 角色段 → Available tools → Guidelines → <project_context> → skill 目录段（最末）
```

- **工具清单逐字按 `tools` 顺序渲染**（不排序、不查名录）⇒ 提示词与注册表不可能漂移。
- **skill 段纯追加且在最末** ⇒ 空目录的输出是任何非空输出的**逐字节前缀**；有 `read` 且目录非空才追加。
- **人的约定文件**：`AGENTS.override.md` / `AGENTS.md` / `YUSHAN.md`（向上找 + `~/.yushan/AGENTS.md`），
  注入总量上限 16 KiB，**超限整份跳过、绝不截断**；诊断走返回值，**绝不进提示词**。
- **命中自定义 prompt 时整体短路**：不追加 skill 段。

### 流程控制在哪

**当前没有 Hook 系统**（§6，ADR-0014）。`design.md` 不再列出 Hook 点 —— 原来那份
`before_model_request` / `before_tool_call` / `turn_finished` 等清单是未实现的设想要项。

实际承载这些事的机制：

| 本来想放 Hook 的 | 现在在哪 |
|---|---|
| 注入项目上下文与提示词 | 装配期的 `build_system_prompt`（纯函数，一次算好） |
| 整理工具结果 | 工具内部与 `ys-tool` 的裁剪（`head_tail`） |
| 更新会话状态 / 界面 | 事件消费者（`EventSink`）与 app 侧的 `Outbound` |
| 回合之间再起一轮 | `turn_advance`（Follow-up，见 §6） |

### Coding Agent 组装

装配是一步：**探测一次后端 → 折平插件声明成有序工具表 → 算提示词 → `AgentBuilder` 建 Agent**；
模型、会话、事件出口不进 builder，由 `app_loop` 每回合经 `AgentPorts` 借入。

```rust
let agent = AgentBuilder::new()
    .tools(tools)                        // 有序，见 §10「默认工具」
    .system_prompt(prompt)               // 见上
    .working_dir(workspace.clone(), workspace)
    .approval(AutoApprove)
    .limits(limits)                      // 从 config 解析，见下
    .build()?;
```

**`limits` 从配置解析，且必须在 provider/model 恢复之后调**（`context_window` 按模型查表）：
`context_window` 取有效窗口 `min(声明, cap)`、`max_rounds` 取配置、`max_turn_tool_result_tokens`
取有效窗口的 1/4。`RunLimits` 是 `#[non_exhaustive]`，只能 `default()` + 字段赋值。

**事件出口（ADR-0009）**：`EventSink::emit` 为异步，信道有界、容量可配，传递
`Envelope { source, turn, event }`。消费者可为 `-p` / `--json` / TUI / 回放。
工具装配与降级提示的实现在 `apps/ys-agent/src/toolset.rs`，装配级断言在 `assembly.rs`。

### 会话与入口模式

Coding Session 在通用消息之外记录工作目录、模型、Agent 配置、统计与压缩信息，
meta 落在 JSONL 首行（`type` 是必填判别键）。**会话归属（ADR-0010）**：会话由接线器持有，
不由 `Agent` 持有。三种入口与 `/new`、`/resume` 的行为契约见 §13。

## 11. 运行时行为契约

结构形态见 `docs/architecture.md` §4。本节写**必须满足什么**。

### 11.1 信道契约（三条死锁雷区）

1. **`emit()` 总走异步路径** —— 若让它先试快路径，满时 `try_emit` 缓冲后返回 `Ok`，调用方以为已投递，
   **冲刷永不发生** → 终局事件滞留 → 消费者等不到 → 死锁。
2. **`try_emit` 的 `Err` 仅表示「消费者已消失」** —— 信道满时实现**必须内部缓冲**。
   理由：同一个 `Err` 在两条路径上被相反处置（自由函数视为「走慢路径重试」，`Forwarder` 以 `let _ =` 丢弃），
   只有收窄成「消费者消失」二者才自洽。
3. **一次性模式的消费必须与 turn 并发** —— `-p` / `--json` 用 `tokio::join!` 并发消费；
   有界信道若无并发消费者，agent 第一次撞满就会等待 → 死锁。
   且**消费以终局事件为终止条件**，不是等信道关闭（sender 在 agent 侧，不 drop 信道就不会关闭）。

**背压的作用范围**（诚实说明）

| 路径 | 满时行为 | 背压 |
|---|---|---|
| 自由函数（循环内） | 先冲 overflow（`send().await` 阻塞） | ✅ 生效 |
| `Forwarder`（同步回调） | 推入 overflow，无法 await | ❌ 不生效（overflow 上界 ≈ 单次模型响应的增量数） |

后者是「同步回调无法背压」的固有取舍，非缺陷。

### 11.2 取消即消息

`Boundary::Abort` 与 `Steer` 共享同一条有序通道，谁先到由入队顺序决定。
三条硬约束：**每回合新建 `BoundarySource`**（`Abort` 永久置位，复用会让上一回合的取消立刻取消之后每个回合）、
**`Abort` 入队即置位但不随 `take` 清除**、**app 循环空闲期丢弃残留边界消息**。

### 11.3 生命周期策略

「消费者消失后怎么办」是可配策略，不是写死的规则。

| 策略 | 消费者消失后 | 适用 |
|---|---|---|
| `StopWhenConsumerGone`（默认） | 以 `Err(LoopError::Event(SendFailed))` 终止当前 run | 交互式 CLI / TUI |
| `ContinueWithoutConsumer` | 继续跑（靠事件落盘兜底） | 后台长任务 |

**关键规则**：**消费者消失时不打断正在进行的轮** —— 干完当前轮再看策略，避免把正在写的文件砍一半。
**注意「收摊」的返回类型**：是 `Err`，**不是**「与用户取消同类」；取消路径返回
`Ok(RunResult { stop_reason: Cancelled })`。二者不同。

## 12. 测试矩阵

### 12.1 每层必须覆盖什么

| 层 | 必须覆盖 |
|---|---|
| 契约层（纯同步 `#[test]`） | 序列化字面量、往返、`FromStr`/`Display`、`#[non_exhaustive]` 消费 |
| 执行层（`#[tokio::test]`） | Loop 终止与失败语义、并发准入、取消、事件顺序、恢复韧性 |
| 集成（`tests/`） | 跨 crate 闭环；`CARGO_BIN_EXE_*` 起真实子进程测 stdout/stderr 与退出码 |
| 端到端 | 真实 API（`#[ignore]`）必须能跑，且**不得留失败用例** |

**新增模块或接口改动必须对应本矩阵** —— 没有对应测试就不能算做完。

### 12.2 测试替身（均为生产导出，供跨 crate 复用）

| 替身 | 位置 | 用途 |
|---|---|---|
| `MockModel` | `ys-model` | 预写响应队列（`push_text` / `push_tool_call` / `push_error`） |
| `CollectingSink` | `ys-event` | 收集 `AgentEvent` 供断言 |
| `NoopEventSink` | `ys-event` | 静默丢弃 |
| `FailingSink` | `ys-event` | 第 N 次起失败（覆盖「消费者消失」路径） |
| `MemorySession` | `ys-session` | 内存会话 |
| `FakePrompter` | `ys-tui-coding` | 注入模态问答路径（`resolve_prompt` 单测） |

**并行安全的纪律**（都是踩过坑的）：临时目录名必须含**进程内原子序号 + `process::id()`**
（macOS 的 `as_nanos()` 只到微秒级，并行测试会撞名）；进程级 env 改写必须走
`test_env::env_lock()` + `EnvRestore`；**测试产物一律落仓库 `./tmp`**（`scripts/test-runner.sh`
把 `TMPDIR` 钉到 `./tmp/tmpdir`、`GIT_CEILING_DIRECTORIES` 钉到 `./tmp`；沙箱探针用 `./tmp/outside`），
绝不能写用户 `$HOME` 或系统临时目录。

## 13. 入口与切换

### 13.1 三种入口模式

三种模式**互斥**（一次跑一个），共用同一套 `Agent` 与 `Wiring`；**只有 TUI 走三信道 / 两线程**
（图见 `docs/architecture.md` §1.2、§4.1）。

| 模式 | 怎么跑 | 消费 |
|---|---|---|
| 交互（默认） | `rt.spawn(app_loop)` 后当前线程阻塞跑 `ys_tui_coding::run` | 经三信道 |
| `-p 任务` | `run_single_turn`（`run_turn` + `begin_turn(1)`） | `tokio::join!` 消费 `Envelope`，取 `TextDelta` 打印 |
| `--json 任务` | 同上 | `tokio::join!`，逐行序列化 `Envelope` |

**三模式统一落盘**（`persistent_new` / `resume`），共用同一个回合末 meta 写入点
`finalize_turn_meta`；三模式退出时都把 `session: <id>` 打到 stderr（stdout 是数据流），
共用 `main::session_exit_line`，使任何一次运行都能被后续 `--resume` 找回。
`Wiring::ephemeral`（`MemorySession`）已降为测试专用。

**默认新会话**：启动不再隐式恢复「最近会话」；恢复只走显式 `--resume`（裸 flag = 列表选择，
`--resume <id>` = 指定 id）。`resolve` / `pick` 在**起屏 / 建 runtime 之前**解析（读回的 meta
参与模型选择）；列表为空 ⇒ 回落默认新会话；非 TTY 且裸 `--resume` ⇒ stderr 打列表并报错退出。


**`-p` / `--json` 的回合数**：两条入口都有跨回合推进的外层 `loop`。继续条件只有一份
（`turn_advance::advance`）：有未完成清单项则再起一轮，清单为空时退回一期 `git HEAD` 判据
（`follow_up_on_commit` 开关，至多一次）。模型不写清单且开关关 ⇒ 跑完即退出。
`Envelope.turn` 逐轮递增，多回合输出可区分。

### 13.2 `/new`：换一条会话日志

**`/new` 不是「告诉 agent 重置」，而是换一个 `Wiring` 的 session —— agent 全程不知情**
（ADR-0010）。会话由接线器持有，不由 `Agent` 持有；agent 下次只是被喂一个新 `Session`。

**惰性创建**：`/new` 只换 `session` 句柄，**不预建空文件**（首次 `append` 才落盘），旧文件保留。
运行期恢复（`/resume`，仅 TUI）与之同构：切换是**替换而非合并**，磁盘上的旧文件不删；
切换失败不改状态。

### 13.3 输出与诊断三分

**按时机三分**：

| 时机 | 去处 |
|---|---|
| 启动期（TUI 未起） | **stderr** |
| 命令期间（有 TUI） | **`Outbound::Output`** → transcript |
| 退出时 | **stderr**，但**仅当 stdout 是终端**（ADR-0067） |
| 库内部 / 随时 | **日志文件**（落点在装配期冻结进 `Config::log_path`） |
| debug 运行期间（默认开） | 独立 JSONL 文件，**不占 stdout / stderr** |

**硬约束**：`capabilities.rs` **绝不 print**；一次性模式的 stderr 正常路径**完全为空**
（只在消费侧出错时写一行）；**运行读数不上人读出口**（只落 debug 与 bench）。

**用量三个数的关系**（`--json` 与任何外部消费方必读）：`RunFinished.usage` 是本回合主对话轮的消耗，
**不含**压缩；压缩走 `RoundUsage{purpose:"compaction"}` 与 `RunResult.compaction_usage`。
**本回合总花费 ≈ `RunFinished.usage` + 所有 `purpose:"compaction"` 行的和。**
**命中率的分母是 `hit + miss`，不是 `input_tokens`**（后者含缓存命中，拿它当分母会算错）。

## 14. 功能面（已成体系）

以下各功能面的设计意图与不能动的约束。具体数值、阈值与落点不写在这里（它们会过期）——
要改某块时去读代码与测试；决定为什么这么定的在 ADR。

### 14.1 上下文窗口与压缩

**窗口是四级链，按 `model` 解析（不按 provider）**：配置 → provider 目录自报 → 内置表 → 兜底。
兜底取**偏大**的一侧 —— 估小会顶到服务端上限，估大只是多压一次。压缩与预算一律用**有效窗口**
（声明与 cap 取小）。

压缩的约束：**保留段首条不得含 `ToolResult`**（其配对 `ToolUse` 已被摘要掉 ⇒ provider 400，
且会话已落盘 ⇒ 之后每回合都 400，会话被锁死到 `/new`）；两段都必须非空；
**失败零副作用**（`execute()` 不改任何东西，应用由调用方做）；**不落占位符、不伪造 assistant ack**
（伪造的模型输出会进 JSONL、重启当真实发言重放）。

### 14.2 Skills

扫描根：项目级优先，同名项目级覆盖用户级。

**两条激活路，且零新工具、零新协议变体、零新依赖**：模型自主读系统提示里的目录段（用既有 `read` 打开），
或用户 `/skill-name` 展开成信封。目录段门控：工具表里有 `read` 且目录非空才追加。
`disable-model-invocation` ⇒ 不进目录段，只有人敲才展开。
读不出 / 未知命令 ⇒ **原样发普通消息**，不塞半截指令。
**回合边界扫盘比对**，变了才换快照并重建 agent（先 build 成功再 swap，不留半换窗口）。

### 14.3 角色与主 agent 视图

**同一份角色定义，两个视图** —— `/agent <name>` 切成主 agent，`subagent_async{…, agent:"<name>"}` 派成子 agent。

- 角色**只过滤基础表**，追加段恒在（它仍是最新的末位）。
- 内置 `plan` 是唯一内置角色：**不进磁盘扫描、同名目录不得覆盖**。
- 子 agent 的上下文窗口按**子模型 + 归属 provider** 取 —— 继承父窗口是静默错。

### 14.4 子 agent

**只有一个派发工具，父回合不等子 agent**：结果经进程级投递表跨回合送达，回合已经结束就
**自动起一个新回合**；`subagent_send` 给仍在跑的子 agent 插话。
投递表、在跑计数、handle 注册表都是**进程级** —— 会话重建不能让它们消失。

只读子 agent 有硬预算（轮数与墙钟是**或**关系，任一先到即进收卷轮）与固定回报契约。
`subagent_await` 的暂停用 `ToolResult.end_turn` 让 Loop 立刻收场，再由 `Advance::Parked` 阻止追问链推进。

### 14.5 跨会话记忆与复盘

**真值在磁盘 `MEMORY.md`**，内存里那个只是镜像；`remember` 是模型唯一的写入面。
同 id 项目级**整条替换**用户级。`/new` **不换根** —— 跨会话存活是记忆的全部意义。

- 回合边界注入判据：索引非空 ∧ 历史里没有当前哈希的标记 ∧ 本会话未回显。
- 条目正文里的块边界标签**渲染时转义** —— 磁盘真值必须是人的原话，否则正文可伪造块边界注入指令。
- **自学习默认开**：回合末让父 agent 自己再跑一回合（同提示词、同工具表、同模型
  ⇒ 命中前缀缓存）把跨会话仍成立的事实写进记忆。攒够阈值才跑，本回合写过就清零。

### 14.6 目标与追问

- **目标**不落盘，`/goal clear` 作废。回合到顶起一个收卷回合。
- 注入块与收卷块**只由目标原文决定**（不含回合序号）—— 含序号就是每回合一笔全价尾字节，前缀缓存失效。
- **要不要再来一轮只有一份判据**，TUI 与 `-p` / `--json` 共用。
- 计划清单真值不在会话里；回合边界按「状态变了 ∨ 历史缺标记」渲染成 `Role::Harness` 追加到尾部。

### 14.7 受管 worktree

`ys-agent worktree {create, attach, list, remove}`：一个需求一棵 git 工作树。
落点在仓库写根内 —— 「模型能写的地方」不随目录变（P1）。

- `create` 建树并以新树为工作区启动，`attach` 绑定既有树，两者共用同一注入点。
- `bash` 的可选入参 `worktree`：只换执行位置，**不改会话工作区**。
- 全仓**唯一 spawn `git` 的模块**；树名落 `<git>/info/exclude`，不进 PR diff。

### 14.8 平台契约

Windows 可编译、可运行：shell、进程终止、文件锁、沙箱各有 Windows 实现。
平台差异集中在执行器与 `ys-seabox` 两个点，其余能力（工具 / TUI / 会话 / 记忆 / web）不降级。

### 14.9 工具与输出边界

- 模糊匹配的替换必须在原文空间做，命中区间外的字节（零宽字符、弯引号、行尾空白、BOM）逐字节保留；否则模糊匹配会悄悄改坏内容，甚至拆散 emoji 的 ZWJ 序列。
- 精确命中必须按精确口径判断唯一性；一旦统一按归一化空间计数，同批里另一条需要归一化的 edit 会把“原文只出现一次”算成歧义，模型加多少上下文都无解。
- 无改动的判定只落在原文或请求层面，任何一层判定为“无改动”都报错且不写文件；用归一化等价来判定 no-op，会拒绝真实的空白改写。
- 每路输出必须做有界尾部收集；超限时只丢弃最旧前缀，并继续读到 EOF，绝不杀进程。杀掉进程会让模型拿不到退出码。
- 截断通知必须按“落盘的是全文还是只有尾部”分别显示 Full／Partial output 指针，否则模型会把尾部当成完整输出。
- 图片输入只能通过外部进程完成，不能引入图像解码依赖；尺寸读不到时降级为 0x0，落盘失败时退回内联并附 notice，都不升级为工具失败。落盘只是投递方式。
- “图里没有文字”是有效观测（is_error=false），引擎零输出才是故障；按置信度过滤或把空结果当错误，都会静默吞掉真文本。
- 头行、行级、词级输出格式是逐字节契约，内联与落盘必须同格式。
- 截断意味着这一轮模型没说完。同批工具调用必须整批作废，并合成错误结果回喂，不做“只丢被掐断的那条”；废弃批还必须保持 tool_use 与 tool_result 成对，否则真实 provider 拒收。
- 被截断绝不能判 Completed；带工具调用的截断整批作废后继续循环，纯文本截断先续写一次，第二次才以 Truncated 诚实收场。
- 截断分支不得进入审批（不执行就不该弹审批），也不得消耗模型调用。
- 回合级闸门只降级更早的工具结果，最新一条永不降级，且不改块类型与 tool_call_id，只缩 content、不增删消息；否则会与窗口压缩、配对完整性冲突。
- 降级必须幂等（靠固定哨兵 notice），预算判定按降级后残量；下界保守钳制，宁少降级不误删更早历史。
- 两个开关的默认值都是承重默认。闸门默认关闭，未知消费者必须逐字节不变，所以 app 侧必须显式设非零才会生效。
- 截断通知必须带收窄指引（“截断而无指针”正是要治的最坏形态）；软阈值只在未硬截断时触发，二者不重复。
- 空产出必须在 TUI、退出码、stderr 三处同时可见；单靠一个符号用户读不懂。
- 优先使用环境已有的 rg／fd，缺失才降级 POSIX，绝不下载；绝不 sh -c，达上限要杀整个进程组，否则孙进程漏网成孤儿并攥住管道。
- 退出码判定先看 stop 再看 code：我们杀的不是错误、无命中不是错误、读到了输出却零 match 事件才是格式漂移错误。
- 排除目录只作用于降级路径；受管树的排除按“搜索根前缀”过滤命中，不把路径 glob 交给 grep，否则 cwd 落在树里会把整棵树排掉。
- ToolUse.arguments 的契约是 JSON 对象，降级目标必须是 {} 而非 null；坏块落盘后每回合都在 round=1 失败，用户只能 /new。
- 产生端、发送端、加载端三道护栏互相不可替代；加载端的自愈必须先落盘再交出，否则下次 resume 再失败。
- 越界 offset 必须报错并给出真实行数（只报越界等于让模型再猜一次）；但单目标错误不拖垮整批。
- 被截断丢掉的部分不能永久不可达，必须给出可 read 的落盘路径。

### 14.10 联网工具

- 两个 web 工具恒注册，不按登录态或配置增减；降级一律发生在调用期。工具面会变会被模型读成“我记错了”。
- 搜索链顺序是确定的常量表，无动态选择；空结果停链（空结果=真没结果）、错误换下一家、用户取消整链停且不算失败。
- 搜索凭证不得复用模型网关的 key 或同名环境变量；抓回内容绝不写进 workspace，且文件头部带不可信警示。
- 额度和冷却必须在发请求前原子预扣、发出即计；换 key 才归零，同 key 重写不归零。
- 摘要失败、跳过都是错误结果，不是工具失败（is_error=false）；用户取消则不回落头部正文。

### 14.11 模型与 provider 方言

- 请求历史与工具表是共享快照，clone 必须 O(1)，写路径在快照释放后仍能原地追加；否则每回合都深拷贝整段历史。
- ModelRequest 不派生 serde 是设计——它是进程内调用契约，跨线格式归适配器内部类型。
- HTTP 200 但正文不是 SSE 必须判为故障；否则零 delta 会被当成合法空回复，故障看着像正常收尾。
- 缺 Content-Type 一律放行（缺头不构成证据），判定用 essence 精确等于而非 contains。
- 这类失败是 Fatal，不消耗重试预算；错误路径的正文读必须有界并带超时兜底，不能在网关半吐 body 时挂死。
- “流已开始后中断”必须与其它 provider 失败分开上报，循环层只对前者重发；否则会把适配器重试预算再乘一遍。
- 重发前必须发作废信号，让 TUI／-p 丢弃本轮已渲染的增量，用户不应看到半截输出。
- 用户可见错误必须带 source() 链根因；只给最外层一句等于不可诊断。
- 模型名只有目录一个来源；拿不到目录的端点用种子写进缓存（种子就是目录、被真实目录整体覆盖），不在视图层另开一份内置名单。
- reasoning_effort 必须在本地按模型代际映射后下发，且 off 不是该端点的合法 wire 值；直接透传配置值会 400。
- 目录过滤必须作用于“进缓存前”和“选起始模型前”两处；只在展示层过滤会导致登录后当前模型在 chat 端点上必然 400。
- 排除按能力类型分段精确匹配而非子串或白名单，否则既误伤近名字又误杀未来新增的 chat 模型；厂商错误文案漏了合法值，以实测为准。
- 端点自己折叠 effort 方言的 provider 只做白名单校验，不在本地再折；本地词表会随模型家族漂移。
- 能力位只按实测声明；key 可空、端口可配的 provider，其内置 base 是默认值而不是硬承诺。
- 目录必须按厂商自报的协议字段过滤（type 加 api），不按 id 白名单；两样都缺才放行，否则会误杀 go／custom／种子目录。
- 没跑通一次成功响应的能力位必须保持 false（没证据不声明，不是已知不支持）；不同网关面的凭证不通用，不得混用。
- 需要会话头的网关，头解析必须同时按 provider 名与 api_base 匹配（env 直连路径 provider 恒为 None），否则这类用户每次请求都 400。
- 头值要求进程级稳定但跨进程可能不同（模型构造点拿不到会话 id，且网关只要求对话内稳定、仅影响缓存亲和）。
- 协议归属不按模型名猜，只认实测；目录不做静态过滤，限制写在文档而不是代码里。
- 有效强度 = 会话覆盖 > 配置默认；设置后必须重建回合所用的模型实例，且设置只对后续回合生效（不打断进行中的回合）；配置默认与运行期覆盖不得互相写入对方所在层（会话覆盖不得写入 `config.toml`，`-p`/`--json` 不得覆写会话 meta）。
- 能力检查只在一个地方判定（由 provider 级能力位与模型级 `supports_effort` 组合，且无法解析模型 id 时 fail-closed 不发字段），上层不得再写第二份判定；否则日志中记录的“已发送”与请求真实发送的字段就会不一致。
- 把档位折叠成方言支持的取值只能发生在方言层，且 `Verbatim`（逐字透传）必须保持透传；给某个 provider 加档位映射不得改变其它 provider 的 wire 值，规范档位拼写只有一个来源。

### 14.12 插件与资源

- 插件 `apply` 期间 provide 的服务、注册的监听器、登记的 effect 清理全部挂到所属 fiber 的效果栈，并在卸载、依赖消失、`apply` 失败或 `shutdown()` 时按逆注册顺序撤销；否则停止某个插件后，它注册的监听器仍会响应事件，`waterfall` 仍会调用已卸载的拦截器。
- 事件的分发模式和类型在首次注册时固定，`emit`、注册或经过 `waterfall` 时任何一处不匹配都报错而不静默放行；`waterfall` 分发使用快照游标，因此分发过程中发生注册或撤销不会影响正在进行的调用链。
- 任何锁都不跨 `.await`，锁的获取顺序固定为 services→state→inertia 且不可反向；否则异步插件（如 `service_plugin`）会死锁。
- 进程名额只有一个进程级进程池 `ProcessPool` 提供，所有派生入口共享它；若某处自建进程池或 reactor，`max_processes` 上限就会失效，并出现“池内已满而系统还能继续派生”的偏差。
- 每个子进程的收尸权按类型唯一划分：同步通道和沙箱只读取池槽状态，不与 `ExitReactor` 争抢 `waitpid`；同一个 pidfd 只能有一个持有者，否则会出现 fd 被两个持有者重复 close 的 IO Safety abort，或同一事件被重复投递。
- 名额按槽号记录占用，进程变成僵尸时立即归还名额，不等待管道 EOF 或句柄 drop；提交清理不能通过派生新进程（如临时启动 `sh`）完成，否则名额会以清理自身的形式泄漏、循环不可收敛。
- 关闭沙箱态（`--no-default-features`）必须逐字节不变；沙箱化实现不得改变工具表与系统提示。
- 权限配置（读写根、网络、凭据拒绝清单）在启动后不可变，`/cd` 与 `worktree` 参数只改变工作目录，不得重算或替换它；执行器只能由人执行的 `/sandbox` 替换，否则模型能自己扩大可写根。
- 需要执行或解析文件时，不得在宿主进程里用特权 API 直接完成（文件类工具走受沙箱约束的子进程，宿主 git 禁 `fsmonitor`/hooks，不读仓内可被模型改写的指针文件来推导写根）；沙箱已开启但自身路径不可用时必须 fail-closed 拒绝，不得静默退回进程内直通。

### 14.13 配置与提示词

- 配置应只有单一来源：`~/.yushan/config.toml`（0600）加运行态 `state.toml`，不得再新增环境变量作为配置通道；否则两套配置来源会再次漂移，使 `--config` 直连的测试或沙箱环境失效。
- 配置写入要么完整原子写盘，要么内存也不变（写盘失败不得先改内存）；编辑单个键时必须保留注释与未知段——配置文件同时是面向人的文档格式。
- 启动路径全部从配置目录派生，默认启动不得产生任何写盘（含 `init` 模板不得隐式生成）；否则只读或临时环境下就会被首次启动污染 `~/.yushan`。
- 提示词的结构（段序、`slot`、`Gate`、`Scope`、工具表元数与顺序）是缓存前缀契约，只能改文本、不能改结构；否则会在提示词侧自伤前缀缓存命中。
- 面向人的输出与面向模型的文本有不同体裁要求：给人看的答复禁止 `path:line` 引用、代码块与引用块；而给父模型消费的探索回报格式保留 `path:line — fact`；错误消息与日志这类会被当作数据消费的文本也不得按格式风格规则改写。
- 渠道渲染能力决定输出体裁（微信不渲染 markdown，任何符号都原样显示，故在渠道段直接禁止 markdown 语法）；这类约束写进提示词而非在 TUI 层清洗。

### 14.14 节奏控制（插话 / 重复 / 提醒）

- 工具只能查看队列状态（探针），不得 `take()` 用户插话（即不把用户插话取走），`Steer` 仍必须由轮边界取走并写进会话；探针是纯读且只对 `Steer` 生效，因为 `Compact`/`Deferred`/`Abort` 各有自己的通路。
- `Abort` 优先于 `Steer`，同时入队时必须按中止处理；子 agent 的 `Steer` 探针只看自己那一份，不透传父（与 `is_aborted` 的“自己或父”刻意不同）。
- 因插话而被截断的工具结果 `is_error = false`，模型不得把它当作可重试错误；`/compact` 仍等待工具自然结束。
- 工具与子 agent 不消费队列，`Steer` 只能由轮边界取走。`Compact` 仍等待工具自然结束，除 `Abort` 外没有别的路径能缩短正在执行的工作。
- 库面对该机制的默认值是关闭（0），由 app 侧显式给阈值；因此既有调用方的行为逐字节不变，未显式开启的宿主不会静默改变循环行为。
- 命中后跳过工具执行，但仍要给每个 `ToolUse` 产出配对的 `ToolResult`（按 `tool_call_id` 配对不可放宽）；若丢掉配对，就会破坏消息协议不变量，而跳过不应消耗工具超时或产生副作用。
- 同一连串重复只提醒一次，遇到签名变化、空批或截断批必须显式重置状态；空批这一路尤其要在接线层重置，否则中间夹一轮没有工具调用时，隔轮的同形调用会被拼成一串并错误跳过。
- 提醒通道是共享的、每轮至多注入一条，优先级为 `final_report > repeat > narration > A4 > A6`，未选中的标志保留到下一轮；提醒只注入本轮请求、不写入会话、不改 system/tools。
- 上限阈值（有效窗口、软提醒）必须在父与子之间取 `min` 生效值，子 agent 不得绕过父级封顶；并且 `0` 表示关闭，判定时必须用 `> 0` 短路，否则 `0 >= 0` 恒真。
- 提示词方向反转：探索鼓励用一条聚合命令（因此删除逐工具禁令），写入仍坚持结构化工具但允许拆开；理由在于轮数而非工具执行时间是墙钟与 token 的共同放大因素。同时，度量文本与结构化字段必须来自同一数据源，未上报缓存的轮不得伪造成 0% 命中。

### 14.15 子 agent 续跑与只读探索

- 等待判据必须放在进程级，不能放在每回合新建的 runner 里。否则上一回合派发、本回合仍在跑的子 agent 会被看漏，父回合提前收场。计数必须有出口（RAII 式自减），漏掉一条退出路径的减计数，父回合就会一直等到上限。
- 唤醒必须可以延迟补发，不能只在有 waiter 时投递通知；消费端大部分时间阻塞在别的等待上，若唤醒落空，“结果已返回”就会永久滞留到下一次结果（也可能永远不来）。
- 超时后不得代替用户再发起一次模型调用，但必须通知用户结果已返回（告知不等于代劳）；合成消息若落盘，会被 `/resume` 回放成用户行。
- 只读子 agent 的预算必须是硬性限制且两者任一先到即收卷（轮数、墙钟），并给软提醒与父级取 `min` 语义（父值更低听父的，`0` 保持关闭）；否则子 agent 会跑成无界探索。
- 预算到点不得直接切断，而是注入一次性收卷指令、再跑一轮；收卷轮必须保留原工具表（工具表在请求最前，一旦改变会使几十万 token 前缀失效并按全价重算），因此只给一次宽限轮，无论产出什么都强制收场。
- 回报契约要容忍“成果落在工具结果里”这一常态，交付回退到最后一条含正文的 assistant 消息、再退到最后一条工具结果；否则撞到上限时父 agent 只拿到第一句开场白。
- 复盘回合必须与父回合使用相同的 system prompt 字节、相同的工具表、相同的模型，才能命中前缀缓存；工具权限只限运行期（保留工具表，非白名单工具返回错误而不裁剪），一次裁剪会毁掉前缀缓存并使父工具的可用工具表不再是同构前缀。
- 复盘结果不得回灌主会话或写进会话文件；必须由触发它的回合决定何时学习：取消或失败的回合不推进计数，本回合模型自己写过就清零，显式入口绕过计数但不绕过开关、历史占比与模型存在性这些守卫。
- 画像与记忆各自有独立配额和独立可见性（画像为空时系统提示逐字节不变），写入作用域（scope）必填且落点唯一、默认指向用户层；否则个人偏好与本仓库事实混在一起，会进入 git 或污染别人的提示词。

### 14.16 流程与渠道

- `worktree` 只能换 cwd，不能换写根或沙箱策略；写根在启动时已定死，树本就位于写根内，否则同一棵树会拿到两份互相冲突的沙箱边界。
- 错误出口必须分层：非法树名返回硬 `InvalidInput`（零副作用，在建树前校验）；树已创建但分支不对时返回 `is_error` 结果交给模型自纠。两者都映射成硬错会让模型失去自恢复路径。
- 合入是没有强制拦截的“把手”（`pr-merge` 带 `disable-model-invocation`，不进系统提示的 skill 目录段），模型不能自行发起合入；强制拦截属于 `ApprovalHandler` 的职责，不在本层。
- 重扫必须发生在回合边界，并且早于 skill 展开与 turn-boundary 注入；同时“先 build 成功、再 swap 快照”，否则 await 窗口会暴露“新快照 + 旧 agent”的半换状态。
- 约定文件预算超限时整份跳过，绝不能截断；从 cwd 向远处分配额度，近者先拿，同内容副本只计一份。截断会让半个 `AGENTS.md` 被当成完整约束执行。
- 16 KiB 是机制常量，不进 `config.toml`；诊断只走 `Outbound::Output`，不进提示词。这类上限若由用户配置，就失去工具性上限的语义。
- 平台差异必须集中在单一契约点（shell / 进程组 / paths），不允许第二处硬编码 `sh`；同时 unix 侧工具描述逐字不变，前缀指纹锚按平台分两份。否则，同一份指纹期望值不可能在两个平台都正确。
- `sandbox_applicable()` 在接入真实探测前仍恒为 `false`，不能因为库 API 存在就宣称沙箱可用（fail-closed）；未实现项宁可显式缺席。
- 改 DACL 必须先用 `GetNamedSecurityInfoW` 读出旧 DACL 合并再写回，并在 `Drop` 时逐条撤销；`OldAcl` 传 null 会抹掉用户、SYSTEM 的 ACE，导致工作区再也进不去。
- 每条出站消息必须带唯一 `client_id`。缺它时服务端静默去重，HTTP 仍返回 200 且日志报成功，因此不能把“HTTP 成功”当作“消息已送达”的证据。
- `/stop` 必须在抢用户串行锁之前直接旁路，否则会被排在当前回合之后，等于失效。
- 通道是单实例（`run` 独占锁；`status` 与 `allow` 不抢锁，读侧靠原子写保证安全），并把身份与安全边界交给上层：argv 恒带 `--no-sandbox`，`/cd` 不做路径限制；因此，能给 ClawBot 发消息就等于能驱动本机 agent。要沙箱就别走这条通道。

## 15. 总结

```text
用最小的核心类型表达 Agent 状态，
用独立组件提供模型和工具，
用可替换 Loop 驱动执行，
用事件流连接 UI、日志和持久化，
用可替换的 Loop 与组合层控制流程（没有 Hook 系统），
用静态编译获得轻量性，
用动态插件获得可扩展性，
用独立 Coding Agent 组合提供代码开发体验。
```
