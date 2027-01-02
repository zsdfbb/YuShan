# YuShan 设计规范

> 一个用于组装 Agent 的轻量 Rust Runtime，而不是一个自带所有功能的完整 Agent 产品。

**定位**：本文写**抽象契约与当前主要现实设计** —— 接口、不变量、边界条件、必须满足什么。
它由下层的 `docs/arch/`（需求探索与设计）与 `docs/adr/`（决策）上卷而来，
结构骨架见 `docs/architecture.md`，实现形态见 `docs/arch/<slug>/final.md`，不可让的边界见 `docs/principles.md`。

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

**这一节的权威来源是 [`docs/principles.md`](../principles.md)**：P1 权限、P2 组件化、P3 省资源。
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

注：「HTTP 200 但响应 `Content-Type` 非 SSE」（网关页 / JSON 错误体）在适配器侧即报 `Provider` 错（Fatal、不重试），不再落成 `NoOutput`；指针见 `docs/arch/non-sse-response-error/final.md`。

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
| **Compaction（回合内）** | `BasicLoop` 的轮边界家务 | 缩上下文，不增回合数。见 `docs/arch/compaction/final.md` |
| **Follow-up（回合之间）** | `app_loop`（`turn_advance`） | 系统再起一轮。见 `docs/arch/todo/final.md` §1.10 |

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

实现形态、六态生命周期与锁序见 `docs/arch/plugin-kernel/final.md`，决策见 ADR-0082。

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

结构形态见 `docs/architecture.md` §4。本节写**必须满足什么**，实现形态见 `docs/arch/<slug>/final.md`。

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

**新增模块或接口改动必须对应本矩阵与 §12.2 的细目** —— 没有对应测试就不能算做完。

### 12.2 细目在哪

**具体条目、断言与数字**在 `docs/test-matrix.md`。
本节保的是契约（上面那张表），细目那条表格的每一行都有指向对应需求 `final.md` 的说明。

### 12.3 测试替身（均为生产导出，供跨 crate 复用）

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

### 12.4 测试看护的是设计

测试不是把当前行为录一遍，是**把设计意图钉成一条会失败的断言**：它证明这个不变量
存在，且以后改坏了会被发现。本项目多个真 bug（死锁、跨分片 UTF-8 损坏、`/new` 失效）
都是「测试全绿时依然存在」—— 用例跑到了代码，却没钉住不变量。写用例时问三句：

- **它在守哪条设计？** 先能说出被守的不变量是什么（一句可判真假的话）。说不出来的
  断言只是把当前行为录了一遍。
- **期望值是谁算的？** 写死的字面量或手算结果可以，把被测函数自己算出来的值当期望不行 ——
  那是循环论证，实现错了它也跟着错。
- **边界在不在？** 空输入、恰好等于上限、超过一个单位、只有一项。只测「中间值」的用例
  挡不住 `<=` 写成 `<`。

写完之后做一次自查（不是测试的目的，只是确认它真的在守）：把被测条件反过来、把它删掉、
把常量换掉，这条断言会不会失败？不会就说明它没守住任何东西。结论写进断言旁边的注释
（`/// 变异：把 X 改成 Y ⇒ 本用例变红`），下一个人读到就知道它守的是什么。开发期用
任何手段验证都行（手改源码、写临时脚本），**验证完就复原，不留常驻脚本**。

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
实现细节见 `docs/arch/session-default-new/final.md` 与 `runtime-resume.md`。

**`-p` / `--json` 的回合数**：两条入口都有跨回合推进的外层 `loop`。继续条件只有一份
（`turn_advance::advance`）：有未完成清单项则再起一轮，清单为空时退回一期 `git HEAD` 判据
（`follow_up_on_commit` 开关，至多一次）。模型不写清单且开关关 ⇒ 跑完即退出。
`Envelope.turn` 逐轮递增，多回合输出可区分。详见 `docs/arch/todo/final.md` §1.10。

### 13.2 `/new`：换一条会话日志

**`/new` 不是「告诉 agent 重置」，而是换一个 `Wiring` 的 session —— agent 全程不知情**
（ADR-0010）。会话由接线器持有，不由 `Agent` 持有；agent 下次只是被喂一个新 `Session`。

**惰性创建**：`/new` 只换 `session` 句柄，**不预建空文件**（首次 `append` 才落盘），旧文件保留。
运行期恢复（`/resume`，仅 TUI）与之同构：切换是**替换而非合并**，磁盘上的旧文件不删；
切换失败不改状态。

### 13.3 输出与诊断三分

**按时机三分**（作为契约，具体落点见 `docs/arch/coding-agent-tui/final.md` §7）：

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

## 14. 功能面契约（已建成）

本节把各需求的 `final.md` 里**已经落地的结论**上卷成契约：只留会绊人的不变量与判据，
机制与落点回下层查。

### 14.1 上下文窗口与压缩

**窗口是四级链，按 `model` 解析（不按 provider）**：① `[context_window]` 配置 →
② provider 目录自报 → ③ 内置表 → ④ 兜底 1_000_000。兜底取**偏大**的一侧 ——
估小会直接顶到服务端上限 400，估大只是多压一次。压缩与预算一律用**有效窗口**
`min(声明, context_cap_tokens)`（默认 cap 500_000，`0` = 不封顶）。

默认阈值：触发 0.85、保留 0.10（下限 0.01 / 上限 0.10）、`output_reserve` 4096 + headroom 1024。
保留预算**先扣每轮固定开销**（`fixed_prompt_tokens`）—— 压不掉的固定开销不扣就会压完仍超预算。

三条承重不变量：

- **`trigger_at > keep_budget`** —— 违反则 `keep_from` 恒为 0，压缩每轮空转、永不推进。
  小窗口下预留量会把触发点压到 0，故先钳预留、再兜底 `.max(keep + 1)`。
- **两段非空（B-1）** —— `keep_from` 既不小于 1 也不等于 `len`；`len < 2` 直接不压。
- **保留段首条不得含 `ToolResult`（P1-2）** —— 否则其配对 `ToolUse` 已被摘要掉，provider 400；
  而会话已经 `replace_all` 落盘 ⇒ **之后每回合都 400，会话被锁死到 `/new`**。
  算完 `keep_from` 只向前推进跳过含 `ToolResult` 的消息；推到末尾仍非法 ⇒ **返回 `None`（不压）**。

**失败零副作用**：`execute()` 自己什么都不改、返回 `Err`，`replace_all` 由调用方做 ——
失败时会话一个字节未动。`plan.len == messages.len` 且两区间无缝覆盖是**显式检查**
（release 下同样生效，不能 `debug_assert`）。压缩**不落占位符、不伪造 assistant ack**
（伪造的模型输出会进 JSONL、重启当真实发言重放、下次再被摘要一遍）。

实现与全部数字见 `docs/arch/compaction/final.md`，决策 ADR-0017 / ADR-0093。

### 14.2 Skills

扫描根 `<cwd>/.yushan/skills` 与 `<home>/.yushan/skills`（`roots[0]` 项目级优先，同名项目级覆盖用户级）。

**两条激活路，且零新工具、零新协议变体、零新依赖**（工具枚举与 `Request` 枚举一行不动）：

| 路线 | 怎么走 |
|---|---|
| 模型自主 | 系统提示末段的 `<available_skills>` 目录（`<command>` + 描述 + 绝对路径），模型用**既有** `read` 打开 |
| 用户 `/skill-name` | app 层展开成 `<skill name location>正文</skill>` 信封，再走回合启动路径 |

- 目录段门控：工具表里有 `read` **且**目录非空才追加，否则一字不加（§10）。
- `disable-model-invocation` ⇒ 不进目录段，只有人敲才展开；`user-invocable: false` ⇒ 不作用户命令。
- 首块不是 `Text`、未知命令、正文读不出 ⇒ **原样发普通消息**，不塞半截指令。
- **回合边界扫盘比对**，变了才换快照并重建 agent（先按新目录 build 成功再 swap，不留半换窗口）。
- 整表有字节安全阀（默认 32 KiB），超出的条目被收起并计数成诊断。

见 `docs/arch/skills/final.md`、ADR-0019 / ADR-0099。

### 14.3 角色与主 agent 视图

`.yushan/agents/<name>/AGENT.md`（项目级优先）或 `~/.yushan/agents/<name>/AGENT.md` 定义一份角色：
**同一份定义，两个视图** —— `/agent <name>` 切成主 agent，`subagent_async{…, agent:"<name>"}` 派成子 agent。

- 角色**只过滤基础表**：父表 = 基础表按角色允许集过滤 + 追加段恒在（追加段仍是最新的末位）。
- 内置 `plan` 是唯一内置角色：**不进磁盘扫描、同名目录不得覆盖**；基础表 9 元（无 `write` / `edit`）
  且沙箱档位钉成只读。
- 子 agent 的上下文窗口按**子模型 + 归属 provider** 取 —— 继承父窗口是静默错。

见 `docs/arch/custom-agents/final.md`、ADR-0079。

### 14.4 子 agent

**只有一个派发工具 `subagent_async`，父回合不等子 agent**：结果经进程级投递表跨回合送达，
回合已经结束就**自动起一个新回合**把它交给模型；`subagent_send` 给仍在跑的子 agent 插话。
投递表、在跑计数、handle 注册表都是**进程级** —— 会话重建不能让它们消失。

`mode="explore"` 是只读、有硬预算、按固定契约回报 `path:line` 的子 agent：
轮数 16 与墙钟 300s 是**或**关系，任一先到即进收卷轮；只给「多个独立、每个都要多轮」的问题批量派发。
`subagent_await` 的暂停用 `ToolResult.end_turn` 让 Loop 立刻收场，再由 `Advance::Parked` 阻止追问链推进。

见 `docs/arch/subagent-async/final.md`、`subagent-explore.md`，ADR-0065。

### 14.5 跨会话记忆与复盘

**真值在磁盘 `MEMORY.md`**，`MemoryStore` 只是内存镜像；`remember` 是模型唯一的写入面。
作用域 `<cwd>/.yushan/memory` 与 `<home>/.yushan/memory`，同 id 项目级**整条替换**用户级。
`/new` **不换根**（跨会话存活是记忆的全部意义）。

- 开关 `memory` **默认开**；关掉则不读不写盘、父表 17 元（无 `remember`，§10）。
- 回合边界注入判据：索引非空 ∧ 历史里没有当前哈希的标记 ∧ 本会话未回显 ⇒
  渲染一条 `Role::Harness` 追加到 `messages` 尾部。
- 条目正文里的块边界标签**渲染时转义**，磁盘真值必须是人的原话（否则正文可伪造块边界注入指令）。
- **自学习（复盘）默认开**：回合末让父 agent 自己再跑一回合（同提示词字节 / 同工具表 / 同模型
  ⇒ 命中前缀缓存）把跨会话仍成立的事实写进记忆。攒够 10 个用户回合或 15 次工具迭代才跑一次，
  本回合写过就清零；人显式说「记住」或 `/remember` 当回合就学。

见 `docs/arch/persistent-memory/final.md`、`self-learning-loop.md`，ADR-0076 / ADR-0097。

### 14.6 目标与追问

- **目标**（`/goal`）不落盘，`/goal clear` 作废。回合上限 200（常量，不读配置），到顶起一个收卷回合；
  无清单提醒至多 5 次，只改文案、不占回合额度。
- 注入块与收卷块**只由目标原文决定**（不含回合序号）—— 含序号就是每回合一笔全价尾字节，前缀缓存失效。
- **要不要再来一轮只有一份判据**（`turn_advance::advance`），TUI 与 `-p` / `--json` 共用。
- 计划清单真值在 `<stem>.todo.json`，**不在会话里**；回合边界按「状态变了 ∨ 历史缺标记」
  渲染成 `Role::Harness` 追加到 `messages` 尾部。

见 `docs/arch/todo/final.md`、ADR-0024 / ADR-0072 / ADR-0094。

### 14.7 受管 worktree

`ys-agent worktree {create, attach, list, remove}`：一个需求一棵 git 工作树。
落点 `<repo>/.yushan/worktree/<name>` —— **在仓库写根内**，所以「模型能写的地方」不随目录变（P1）。

- `create` = 建树 + 以新树为工作区启动；`attach` = 启动（或 resume）时绑定既有树；共用同一注入点。
- `bash` 的可选入参 `worktree`：给了就在那棵树的 cwd 里跑，**只换执行位置，不改会话工作区**。
- 全仓**唯一 spawn `git` 的模块**；树名落 `<git>/info/exclude`，不进 PR diff。

见 `docs/arch/worktree/final.md`、`pr-review-workflow.md`，ADR-0034 / ADR-0100 / ADR-0101。

### 14.8 平台契约

Windows（`x86_64-pc-windows-msvc`）可编译、可运行：shell 换 `cmd /C`、进程终止换 `taskkill /T /F`、
文件锁换 `LockFileEx`、沙箱换 AppContainer（文件系统）+ Job Object（进程树）。
平台差异集中在执行器与 `ys-seabox` 两个点，其余能力（工具 / TUI / 会话 / 记忆 / web）不降级。

见 `docs/arch/windows/final.md`（含已知缺口与验收口径），ADR-0103。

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
