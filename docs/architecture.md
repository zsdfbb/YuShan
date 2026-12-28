# YuShan 架构图说

> **最后更新**：2026-11-01（subagent 异步收敛：异步派发、结果自动起回合、`subagent_send`）
>
> 用图解释设计。**规范细节**见 `docs/design.md`；**as-built 实现形态**（含实现与设计的分歧）见 `docs/design-final/coding-agent-tui.md`（路线 B，最新；核心信道第一刀见 `docs/design-final/core-channel.md`，其信道/actor 部分已被前者取代）；术语见 `docs/CONTEXT.md`；决策的 why 见 `docs/adr/`。
>
> 本文只回答「**长什么样、怎么流动**」。

## 目录

1. [分层与依赖](#1-分层与依赖)
2. [三信道与两线程](#2-三信道与两线程)
3. [组件关系](#3-组件关系运行时静态结构)
4. [一次 run 的完整时序](#4-一次-run-的完整时序)
5. [出站数据流：事件](#5-出站数据流事件)
6. [入站数据流（回合边界与轮边界）](#6-入站数据流回合边界与轮边界)
7. [事件信道的两条路径](#7-事件信道的两条路径)
8. [流式响应路径](#8-流式响应路径sse--事件)
9. [生命周期策略](#9-生命周期策略)
10. [三种入口模式](#10-三种入口模式)
11. [`/new` 换 Wiring](#11-new-换-wiring)
12. [会话落盘与恢复](#12-会话落盘与恢复)
13. [输出与诊断三分](#13-输出与诊断三分)
14. [`ys-tui-coding` 形态与命令分工](#14-ys-tui-coding-形态与命令分工)
15. [附录：测试分层](#15-附录测试分层)

---

## 1. 分层与依赖

**唯一的硬约束：依赖只能向下，不能向上。**

```mermaid
flowchart TB
    subgraph L0["L0 · 原语层"]
        CORE["ys-core<br/>Message / Role / Usage<br/>StopReason / ToolCall / EventError"]
    end

    subgraph L1["L1 · 契约与接口"]
        EVENT["ys-event<br/>AgentEvent + EventSink"]
        PROTO["ys-protocol<br/>Request / Boundary / Outbound&lt;V&gt;<br/>BoundarySource / Envelope<br/>（零 tokio）"]
        TOOL["ys-tool<br/>Tool + ToolRegistry"]
        MODEL["ys-model<br/>Model + ModelEvent"]
        SESSION["ys-session<br/>Session"]
    end

    subgraph L2["L2 · 运行时"]
        COMP["ys-component<br/>RuntimeContext / RunLimits"]
        LOOP["ys-loop<br/>AgentLoop / BasicLoop"]
        RT["ys-runtime<br/>Agent / AgentBuilder / AgentPorts"]
        WIRING["ys-wiring<br/>Wiring / ChannelSink / sessions"]
    end

    subgraph L3["L3 · 适配器（可选）"]
        OAI["model-openai-compatible"]
        TB["tools-basic"]
    end

    subgraph L4["L4 · 产品层"]
        TUI["ys-tui-coding<br/>CodingView / 三 pane / 输入 / 补全<br/>（不依赖 ys-runtime）"]
        CA["ys-agent<br/>app_loop / capabilities / toolset / prompt"]
    end

    CORE --> EVENT
    CORE --> PROTO
    CORE --> TOOL
    CORE --> MODEL
    CORE --> SESSION
    EVENT --> PROTO
    MODEL --> COMP
    TOOL --> COMP
    SESSION --> COMP
    PROTO --> COMP
    COMP --> LOOP
    LOOP --> RT
    MODEL --> OAI
    TOOL --> TB
    CORE --> TUI
    EVENT --> TUI
    PROTO --> TUI
    TUI --> CA
    RT --> CA
    PROTO --> WIRING
    RT --> WIRING
    WIRING --> CA
    OAI --> CA
    TB --> CA
```

**读图要点**

| 观察 | 含义 |
|---|---|
| `ys-core` 无任何出边 | 它是最底层词汇表，零外部依赖 |
| `ys-protocol` 只依赖 core + event | 它装的是**数据与纯 trait**（能力平面/协议），不依赖任何组件接口，且**零 tokio** |
| `ys-wiring` 是通用接线器 | 会话归属 / 有界事件信道 / 会话目录视图；**不认识 coding 语义**（无工具表 / prompt / worktree），不依赖任何 `adapters/` |
| `ys-component` 汇聚 model/tool/session/event/protocol | `RuntimeContext` 是「运行时能用到的全部东西」的容器 |
| 适配器只依赖接口层，**不依赖 `ys-runtime`** | 工具/模型不认识 Agent |
| `ys-tui-coding` **不依赖 `ys-runtime`** | TUI 不认识 `Agent` —— **编译器强制**（crate 边界），只经 `ys-protocol` 与 app 通话 |
| 应用层汇聚一切 | 它是**接线器**，只做组装 |

> `crates/ys-channel` 整 crate **已删除**（2026-09-14），其 `Envelope` / `Source` / `LifecyclePolicy`
> 三型（纯数据，零改动）随迁 `ys-protocol`；`Inbox` / `Intent` / `QueueMode` 语义消失。详见 ADR-0013。

**tokio 边界**（ADR-0012）

```mermaid
flowchart LR
    NO["不含 tokio（直接与间接）<br/>ys-core · ys-event · ys-protocol"]:::safe
    SEMI["不跑 runtime<br/>ys-component（经 ys-session 间接引入）<br/>ys-tui-coding（只用 tokio::sync 的 mpsc 类型）"]:::semi
    YES["可跑 tokio runtime<br/>ys-session（tokio::fs）· ys-loop（tokio::time）<br/>ys-runtime · adapters/* · apps/*"]:::rt

    NO --> SEMI --> YES

    classDef safe fill:#e8f5e9,stroke:#2e7d32
    classDef semi fill:#fff8e1,stroke:#f9a825
    classDef rt fill:#e3f2fd,stroke:#1565c0
```

判据是「**自身代码是否使用 tokio API / 是否需要 runtime**」——`ys-component` 不用，但它持有
`&mut dyn Session`，而 `ys-session` 用 `tokio::fs`；`ys-tui-coding` 的 UI 线程是**普通同步 `fn`**，
只用 tokio 的 mpsc 类型，自己不跑 runtime。

---

## 2. 三信道与两线程

路线 B 的核心拓扑（ADR-0013）：**`ys-tui-coding` 不认识 `Agent`，故 agent 必须在另一个线程**。
两线程之间只有**三条信道** + `ys-protocol` 的纯数据类型。

```mermaid
flowchart LR
    subgraph UI["UI 线程 · 普通同步 fn，无 runtime"]
        UIRUN["ys_tui_coding::run(view₀, rx_out, tx_req, tx_boundary)<br/>按需 draw · try_recv 排空出站<br/>poll(50ms) 键鼠 · 300ms 节拍 · 挂断看守"]
    end

    subgraph APP["app 线程 · tokio worker（rt.spawn）"]
        APPLOOP["app_loop::run<br/>空闲期丢弃残留边界 · recv Request · 跑 run_turn"]
        PUMP["select! 中把 boundary_rx 收到的<br/>Boundary push 进本回合的 QueueBoundarySource"]
        BL["BasicLoop<br/>轮边界 take() · 模型调用前 is_aborted()"]
        APPLOOP --> PUMP --> BL
    end

    UIRUN -->|"① Request · blocking_send（回合边界）"| APPLOOP
    UIRUN -->|"② Boundary · blocking_send（轮边界）"| PUMP
    APPLOOP -->|"③ Outbound&lt;CodingView&gt;（单一出站写者）"| UIRUN

    NOTE["UI 退出 → drop 发送端 → app 线程 recv() 得 None → 正常收摊"]:::note
    UIRUN -.-> NOTE

    classDef note fill:#fff8e1,stroke:#f9a825
```

| 信道 | 类型 | 方向 | 目的地 / 消费时机 | 容量 |
|---|---|---|---|---|
| ① Request | `ys_protocol::Request` | UI → app | app 线程 `recv().await`（**回合边界**） | 64 |
| ② Boundary | `ys_protocol::Boundary` | UI → `BasicLoop` | **轮边界**拉取（`take`）；模型调用前 / 工具轮询用 `is_aborted`。变体：`Steer` / `Deferred` / `Compact` / `Abort` | 64 |
| ③ Outbound | `ys_protocol::Outbound<CodingView>` | app → UI | UI 事件循环 `try_recv` 排空 | 1024 |

**为何 ② 必须独立于 ①**：回合跑动时 app 线程阻塞在 `agent.run_turn()` 里，**不可能** `recv` ①；
而 `Steer`（插话）/ `Abort`（取消）要**中途**被看到 → 只能由 `BasicLoop` 在轮边界拉。

**为何分线程**：`ys_tui_coding::run()` 阻塞在自己的事件循环里（用 `Sender::blocking_send`），
且**不认识 `Agent`** —— 若在同一线程跑 agent，拆 crate 就成了摆设。

**单一出站写者**：`Outbound<V>` 是 UI 的唯一输入流。`ChannelSink` 仍写自己的 `Envelope` 信道，
app 侧多跑一个转发循环把它转成 `Outbound::Event`，换来事件与 `Output` 的**确定顺序**
（两条信道各排各的话，顺序无保证）。

**Drop 语义即退出信号**：UI 退出时 drop 掉 `tx_req` / `tx_boundary` → app 线程 `recv()` 得 `None`
→ `app_loop::run` 返回 `Ok(())`。无需显式关机协议。

---

## 3. 组件关系（运行时静态结构）

`Agent` **不持有**会话、事件出口、模型——这三者由**接线器**持有，每次运行经端口传入。
轮边界控制源（`boundary`）**由 app 循环每回合新建**、随手传入。

```mermaid
flowchart TB
    subgraph WIRING["接线器（ys-wiring · Wiring）"]
        W_MODEL["model: Option&lt;Box&lt;dyn Model&gt;&gt;"]
        W_SESS["session: Box&lt;dyn Session&gt;"]
        W_EVENTS["events: Box&lt;dyn EventSink&gt;"]
    end

    subgraph AGENT["Agent（无状态执行器）"]
        A_LOOP["loop_impl: Box&lt;dyn AgentLoop&gt;"]
        A_REG["registry: ToolRegistry"]
        A_LIMITS["limits: RunLimits"]
        A_CWD["cwd / workspace_root"]
        A_PROMPT["system_prompt / approval"]
    end

    PORTS["AgentPorts&lt;'a&gt;<br/>model · session · events · boundary"]

    WIRING -->|借出 model/session/events| PORTS
    PORTS -->|每次 run_turn 传入| AGENT

    AGENT --> CTX["RuntimeContext&lt;'a&gt;"]
    CTX --> C_MODEL["&amp;dyn Model"]
    CTX --> C_SESS["&amp;mut dyn Session"]
    CTX --> C_EV["&amp;mut dyn EventSink"]
    CTX --> C_REG["&amp;ToolRegistry"]
    CTX --> C_BND["Option&lt;&amp;dyn BoundarySource&gt;"]
```

```rust
pub struct AgentPorts<'a> {
    pub model:    Option<&'a dyn Model>,          // None = 未配置，run_turn 返回 ConfigError
    pub session:  &'a mut dyn Session,             // 归接线器；/new 换的就是它
    pub events:   &'a mut dyn EventSink,           // 归接线器
    pub boundary: Option<&'a dyn BoundarySource>,  // 轮边界控制（Steer/Abort），每回合新建
}

pub async fn run_turn(&mut self, input: AgentInput, ports: AgentPorts<'_>) -> Result<RunResult, LoopError>;
```

**为什么要这样拆**：`Agent` 一旦「自己转」（长时间持有 `&mut self`），外部就拿不到 `&mut Agent`。
若会话/模型还在 Agent 里，`/new`、`/model` 这些命令就**没有合法途径**生效。把三者外置后，
命令只改接线器，agent 全程不知情（ADR-0010）。

> **附注（2026-09-14）**：`Agent::run(inbox)` 与 `RunSummary` **已删除**。**actor 循环**（多回合 /
> followUp 的驱动）**上移到 `apps/ys-agent/src/app_loop.rs`**（ADR-0010 附注、ADR-0013）。
> `Agent` 的公开面收窄为 `run_turn` + 只读查询（`tool_names` / `context_window`）——
> 「只持执行能力、不持会话」的结论**一字未改**，只是承载者换了。
> `-p` / `--json` 不再经 `Agent::run`：直接 `run_turn` + `begin_turn(1)`，一次运行恒为 turn 1。

---

## 4. 一次 run 的完整时序

```mermaid
sequenceDiagram
    autonumber
    participant U as UI 线程
    participant A as app_loop
    participant G as Agent
    participant L as BasicLoop
    participant S as Session
    participant M as Model
    participant T as Tool
    participant C as 消费者（Outbound → TUI）

    U->>A: ① Request::Prompt(msg)
    A->>A: turns += 1; events.begin_turn(turns)
    A->>A: 新建 QueueBoundarySource（每回合）
    A->>G: run_turn(input, AgentPorts::new(.., Some(&boundary)))
    Note over A: 同时 select! boundary_rx → push 进源
    G->>L: run_turn(input, ctx)
    L->>S: append(user message)
    L-->>C: emit UserMessage
    loop 每一轮（Round）
        Note over L: 轮边界 take()（Steer 注入）；模型调用前 is_aborted()
        L->>S: append(steering messages)
        L->>S: messages() 取全量历史
        L->>M: complete(ModelRequest, forwarder)
        M-->>C: ModelTextDelta / ModelThinkingDelta（流式）
        M-->>L: ModelResponse
        L->>S: append(assistant message)
        alt 有 tool call
            L-->>C: emit ToolCall
            L->>T: call(args, ctx)
            T-->>C: emit ToolResult
            L->>S: append(tool result message)
        else 无 tool call
            L-->>C: emit RunFinished
        end
    end
    G-->>A: RunResult
    A-->>C: ③ Outbound（Event / View / Output）
    A-->>U: rx_out.try_recv 更新 transcript / view
```

**并行工具批（Step 9）**：只有当一批工具 **多于一个** 且 **每一个**都声明
`is_concurrency_safe() == true` 时才走并行；混合批仍走串行。并行路径在 9a 按原始调用顺序
emit 全部 `ToolCall`，9b 用 `buffer_unordered(max_parallel_tools.max(1))` 执行，任一工具完成时
立即 emit 对应的 `ToolResult` 并写回原始 index；9c 再按原始 `tool_calls` 顺序组装回喂模型的
单条 `Role::User` 消息。因此**事件结果按完成顺序出现，模型消息仍按调用顺序配对**；
TUI 按 `ToolCallId` 回填，不依赖 `ToolResult` 事件顺序。当前声明并发安全的集合是
只读工具 `read` / `find` / `ls` / `grep` 与 `subagent_async` / `subagent_send`
（后两个只登记后台任务、只往子的边界源入队，都不跑子 agent、不等待）；
`bash` / `write` / `edit` / `bash_bg` / `websearch` / `webfetch` 保持串行准入。

**两个边界的区别**（容易混淆）

| 边界 | 何时 | 拉哪条信道 | 语义 |
|---|---|---|---|
| **回合**（Turn） | 一个回合开始前 | ① `Request::Prompt` | 「等它跑完再说」—— 排队等下一趟 |
| **轮**（Round） | 每次模型调用前 | ② `Boundary::Steer` | 「agent 正在跑，我插句话」—— 中途掌舵 |
| **轮**（Round） | 每次模型调用前 | ② `Boundary::Compact` | 「正在跑的回合里压一次上下文」—— 手动 `/compact` 的回合中投递路径（ADR-0052） |

回合边界的拉取在 `app_loop::run` 里（`recv().await`）；轮边界的拉取在 `BasicLoop::run_turn`
主循环里（否则 `AgentLoop` 就该感知信道，破坏分层）。

---

## 5. 出站数据流：事件

事件从模型一直流到消费者，中间经过**两次转换**；TUI 形态下 app 侧还会**多转发一跳**
（`Envelope` → `Outbound::Event`），以换取与 `Output` 的确定顺序。

```mermaid
flowchart LR
    subgraph ADAPTER["模型适配器"]
        SSE["SSE 字节流"] --> PARSE["feed_sse_bytes<br/>字节级缓冲 → 按行解析"]
        PARSE --> ME["ModelEvent<br/>TextDelta / ThinkingDelta"]
    end

    subgraph LOOP["ys-loop"]
        ME -->|同步回调| FWD["Forwarder<br/>实现同步的 ModelEventSink"]
        FWD -->|try_emit| AE["AgentEvent"]
        LOOPEMIT["自由函数 emit()"] -->|"总走异步路径"| AE
        AE --> ES["dyn EventSink"]
    end

    subgraph WIRE["接线器（app 侧）"]
        ES --> CS["ChannelSink<br/>包成 Envelope"]
        CS --> OVF{"信道满？"}
        OVF -->|否| TX["mpsc::Sender"]
        OVF -->|是| BUF["overflow 缓冲<br/>下次 emit().await 冲掉"]
        BUF --> TX
    end

    TX --> RX["mpsc::Receiver&lt;Envelope&gt;"]
    RX --> FWD2["app 转发循环<br/>Envelope → Outbound::Event"]
    FWD2 --> OB["Outbound&lt;CodingView&gt;<br/>单一出站写者"]
    OB --> U["TUI：try_recv 排空 → 更新 transcript / view"]
    RX --> P["-p：取 TextDelta 打印"]
    RX --> J["--json：逐行序列化 Envelope"]

    style ME fill:#e3f2fd
    style AE fill:#e8f5e9
```

> `-p` / `--json` 不经 app 转发循环，直接从 `ChannelSink` 的接收端消费 `Envelope`（见 §10）。

**两次转换**

```
ModelEvent          →   AgentEvent          →   Envelope
（模型层窄口）           （运行层事件）            （信道传输单位）
TextDelta               ModelTextDelta          { source, turn, event }
ThinkingDelta           ModelThinkingDelta
（工具参数增量不冒泡，适配器内组装）
```

**为什么 `ModelEventSink` 保持同步**：`Forwarder` 实现的是**同步** `ModelEventSink`。若把它改成 async，会连带改动**所有模型适配器**，并破坏 ADR-0004 点 2 为 v3 动态插件保留的「最小 ABI 面」（async trait 跨动态库边界困难）。这正是不把 `EventSink` 直接做成纯 async 的**首要理由**。

---

## 6. 入站数据流（回合边界与轮边界）

旧拓扑的 `Inbox`（`Arc<Mutex<Inner{steering, follow_up}>>` + `Intent` + `QueueMode`，强调
「队列 = 会话 = 历史 + pending 转移」）已在 2026-09-14 **整体删除**（ADR-0013）。取而代之的是
**两条各司其职的边界**：`Request`（回合）与 `Boundary`（轮）。

```mermaid
flowchart TB
    PROD["生产者 = UI<br/>tx.blocking_send"] --> REQ
    PROD --> BND

    subgraph IN["两条边界（取代旧 Inbox）"]
        REQ["① Request（回合边界）<br/>Prompt / SetModel / Login / Logout<br/>/ NewSession / Compact / Export"]
        BND["② Boundary（轮边界）<br/>Steer(Message) / Deferred / Compact / Abort"]
    end

    REQ -->|Prompt| TURN["app_loop 跑一个 turn"]
    REQ -->|其余命令| CAP["capabilities → Vec&lt;String&gt;<br/>→ Outbound::Output"]

    BND --> BL["BasicLoop（在 run_turn 内）"]
    BL -->|Steer| SESS["Session::append + emit UserMessage<br/>（不增 rounds）"]
    BL -->|Abort| FIN["emit RunFinished（Cancelled）"]
    BL -.->|is_aborted 探针| PROBE["模型调用前 / BashTool 100ms 轮询"]
```

**关键性质**

| 性质 | 说明 |
|---|---|
| **取消即消息** | `Boundary::Abort` 与 `Steer` **共享同一条有序通道**；谁先到由**入队顺序**决定（旧 topology 下不确定） |
| **回合 vs 轮** | `Request` 只在回合之间被 `recv`；`Boundary` 在回合**跑动中**就被 `BasicLoop` 拉到 |
| **`Abort` 入队即置位** | `is_aborted()` 立刻为真（供「随时探针」），但**照常入队**（保序，`take` 仍会交还）；标记**不随 `take` 清除** |
| **每回合必须新建 `BoundarySource`** | 标记永久置位，复用会让「上一回合的取消」立刻取消之后每个回合；app 循环还须在空闲期丢弃残留边界消息 |
| **消息只存一份** | 不再有 pending 队列 = 转移模型；消息经 `Session::append` 落历史 |
| **投递去向显式**（ADR-0047） | 回合中提交的用户输入经 `Boundary::Steer` **下一轮**生效；app 侧另有跨回合队列承担「下一回合」语义（系统 follow-up）。详见 `docs/adr/0047-input-delivery-target-and-queue.md` |

### `BoundarySource` 与 Abort 语义

```rust
// ys-protocol，零 tokio
pub trait BoundarySource: Send + Sync {
    fn take(&self) -> Option<Boundary>;   // 轮边界：非阻塞、保序
    fn is_aborted(&self) -> bool;          // 非破坏性探针（模型调用前 / 工具轮询）
}

pub struct QueueBoundarySource { inner: Mutex<Inner { queue: VecDeque<Boundary>, aborted: bool }> }
```

- 两方法都是 **`&self`（内可变）**：`BasicLoop` 经 `&dyn BoundarySource` 访问，生产者（app 侧）
  却可并发 `push` —— 旧 `Inbox` 用 `Arc<Mutex<Inner>>` 达到同样效果，这里用 `std::sync::Mutex`
  足够（trait 对象本身可 `&` 共享；临界区只有队列操作，不跨 `await`）。
- `QueueBoundarySource` 是**唯一具体实现**；消费者侧看到的只有 trait。
- **Abort 的三条出路**（`BasicLoop`）：Step 1（入口）与 Step 3（模型调用前）用 `is_aborted()` 探针
  提前收场；Step 4b（轮边界）`take()` 到 `Abort` 是**压缩窗口的防御路径**（`await` 期间 Abort 才到）。
  命中即 `emit RunFinished{Cancelled}`。
- **工具级取消载体**：`ToolContext.boundary: Option<&dyn BoundarySource>`。`BashTool` 挂载时
  以 **100ms** 间隔轮询 `is_aborted()`，命中则杀**进程组**（`sh -c "kill -9 -{pid}"`，**不引 libc**）；
  未挂载时行为与改动前完全一致。
- **工具表与执行批**：启动期装配 **12 个工具**（基础 9：`read/write/edit/bash/grep/find/ls/websearch/webfetch`
  + 末位 `bash_bg` / `subagent_async` / `subagent_send`；见 `docs/design-final/coding-agent-tui.md` §13）。`Tool` 另有两个不进 `ToolSpec`
  的默认方法：`timeout()`（per-tool 墙钟上限，优先级 工具声明 → `bash_timeout` → 300s）与
  `is_concurrency_safe()`（默认 `false`）。只有当一批 **每一个**工具都为 `true` 时才并发
  （`buffer_unordered(max_parallel_tools.max(1))`，**完成即发**）；否则保持原串行路径
  （事件 `C1,R1,C2,R2`）。当前安全集合为只读 4 元 `read` / `find` / `ls` / `grep`
  加 `subagent_async` / `subagent_send`。
  并行批的模型回喂消息仍在 Step 9c 按原 `tool_calls` 顺序组装。

---

## 7. 事件信道的两条路径

`EventSink` 有两个方法，**各有明确归属**——搞混会导致死锁。本节结论在路线 B 之后**一字未改**
（`try_emit` 的实现契约与非 TUI 模式的消费路径均保持）。

```mermaid
flowchart TB
    START["要发一个事件"] --> WHO{"谁在发？"}

    WHO -->|"Forwarder<br/>（同步 ModelEventSink 回调）"| FAST["try_emit —— 同步快路径"]
    WHO -->|"循环内<br/>（BasicLoop 的 emit 调用点）"| SLOW["自由函数 emit() —— 异步"]
    WHO -.->|"错：Forwarder 走 async"| X1["编译不过<br/>（同步 trait 无法 await）"]:::bad
    WHO -.->|"错：循环走 try_emit 快路径"| X2["死锁<br/>满时缓冲后返回 Ok<br/>冲刷永不发生 → 终局事件滞留"]:::bad

    FAST --> FULL{"信道满？"}
    FULL -->|否| DONE["已投递"]
    FULL -->|是| OVF["推入 overflow，返回 Ok<br/>（契约：满时内部缓冲，不得返回 Err）"]
    FULL -->|"接收端关闭"| POLICY{"policy"}

    SLOW --> FLUSH["先按序冲干 overflow<br/>（背压点在此）"]
    FLUSH --> SEND2["再发本次"]
    SEND2 --> CLOSED{"接收端关闭？"}
    CLOSED -->|否| DONE
    CLOSED -->|是| POLICY

    POLICY -->|StopWhenConsumerGone| ERR["Err(SendFailed)<br/>终止本 run"]
    POLICY -->|ContinueWithoutConsumer| SWALLOW["Ok —— 丢弃，继续跑"]

    classDef bad fill:#ffebee,stroke:#c62828
```

**两条铁律**（都是修过的 bug）

1. **自由函数 `emit()` 必须总走异步路径** —— 若让它先试快路径，满时 `try_emit` 缓冲后返回 `Ok`，调用方以为已投递，**冲刷永不发生** → 终局事件滞留 → 消费者等不到 → 死锁。
2. **`try_emit` 的 `Err` 仅表示「消费者已消失」** —— 信道满时实现**必须内部缓冲**。理由：同一个 `Err` 在两条路径上被相反处置（自由函数视为「走慢路径重试」，`Forwarder` 以 `let _ =` 丢弃），只有收窄成「消费者消失」二者才自洽。

**背压的作用范围**（诚实说明）

| 路径 | 满时行为 | 背压 |
|---|---|---|
| 自由函数（循环内） | 先冲 overflow（`send().await` 阻塞） | ✅ 生效 |
| `Forwarder`（同步回调） | 推入 overflow，无法 await | ❌ 不生效（overflow 上界 ≈ 单次模型响应的增量数） |

后者是「同步回调无法背压」的固有取舍，非缺陷。

---

## 8. 流式响应路径（SSE → 事件）

```mermaid
sequenceDiagram
    autonumber
    participant S as SSE 连接
    participant B as feed_sse_bytes
    participant A as StreamAccumulator
    participant K as EventSink
    participant R as ModelResponse

    loop 每个 TCP chunk（任意字节边界）
        S->>B: bytes
        B->>B: buffer.extend_from_slice(bytes)
        Note over B: 缓冲是 Vec&lt;u8&gt;，未闭合的行留在 buffer
        loop 每个完整的行（含 \n）
            B->>B: 在字节层找 b'\n'，只对完整行解码 UTF-8
            B->>A: StreamEvent::Delta
            A->>A: 累积 text / reasoning / tool_call 碎片
            A->>K: ModelEvent::TextDelta（逐块）
            A->>K: ModelEvent::ThinkingDelta（按 compat 门控）
        end
    end
    A->>R: finish() —— 组装完整 Message
    Note over R: text → ContentBlock::Text<br/>tool_calls 按 index 组装 → ToolUse<br/>usage 取末包
```

**为什么缓冲必须是字节级**：TCP 分片可能切在一个多字节字符**中间**。若对每个 chunk 单独 `from_utf8_lossy`，半个汉字会变成 U+FFFD（`你好世界` → `���好世界`）。字节级缓冲 + 只在完整行上解码，才能保证跨片字符完整。

**工具参数不进 `ModelEvent`**：设计定「工具参数不冒泡」——它按 `index` 在适配器内累积成完整 `ToolUse`，直接进 `ModelResponse`。若做成 `ModelEvent` 变体，`Forwarder` 的 `_ => Ok(())` 会吞掉它，成为 dead variant。

---

## 9. 生命周期策略

「消费者消失后怎么办」是可配策略，不是写死的规则。

```mermaid
stateDiagram-v2
    [*] --> 空闲
    空闲 --> 跑回合: ① Request::Prompt 到达
    跑回合 --> 跑回合: 还有轮（② Steer 在轮边界注入）
    跑回合 --> 判策略: 回合结束
    判策略 --> 空闲: 返回 RunResult，app_loop 继续 recv
    判策略 --> 空闲: 信道空（等下一个 Request）
    判策略 --> 消费者消失: 收发失败
    消费者消失 --> 收摊: StopWhenConsumerGone
    消费者消失 --> 继续跑: ContinueWithoutConsumer
    继续跑 --> 跑回合
    收摊 --> [*]
```

| 策略 | 消费者消失后 | 适用 |
|---|---|---|
| `StopWhenConsumerGone`（默认） | 以 `Err(LoopError::Event(SendFailed))` 终止当前 run | 交互式 CLI / TUI |
| `ContinueWithoutConsumer` | 继续跑（靠事件落盘兜底） | 后台长任务 |

**关键规则**：**消费者消失时不打断正在进行的轮** —— 干完当前轮再看策略（学 pi-server 的 *"releases its attachment only after admitted service calls settle"*）。避免把正在写的文件砍一半。

**注意「收摊」的返回类型**：是 `Err`，**不是**「与用户取消同类」——取消路径返回 `Ok(RunResult { stop_reason: Cancelled })`。二者不同。

---

## 10. 三种入口模式

三种模式**互斥**（一次跑一个），共用同一套 `Agent` 与 `Wiring`；**只有 TUI 走三信道 / 两线程**。

```mermaid
flowchart TB
    ARGV["argv"] --> PARSE["parse_args()<br/>（含 --resume [&lt;id&gt;]）"]
    PARSE --> M{"mode"}

    M -->|"（默认）"| TUI["Interactive"]
    M -->|"-p 任务"| P["Print"]
    M -->|"--json 任务"| J["Json"]

    TUI --> TUI_S["ChannelSink<br/>policy = StopWhenConsumerGone"]
    P --> P_S["ChannelSink<br/>同上"]
    J --> J_S["ChannelSink<br/>同上"]

    TUI_S --> TUI_W["Wiring::persistent_new / resume<br/>（JsonlSession 落盘）"]
    P_S --> P_W["Wiring::persistent_new / resume<br/>（JsonlSession 落盘）"]
    J_S --> J_W["Wiring::persistent_new / resume<br/>（同上）"]

    TUI_W --> TUI_D["rt.spawn(app_loop) + 当前线程跑 UI<br/>① Request / ② Boundary / ③ Outbound"]
    P_W --> P_D["run_single_turn（begin_turn(1)）<br/>tokio::join! 消费 Envelope"]
    J_W --> J_D["run_single_turn（begin_turn(1)）<br/>tokio::join! 消费 Envelope"]
```

- **TUI**：`rt.spawn(app_loop)` 后，当前线程阻塞跑 `ys_tui_coding::run`（见 §2）。
- **`-p` / `--json`**：直接 `run_turn` + `begin_turn(1)`（`run_single_turn`），**不经 `Agent::run`**，
  消费端直接从 `ChannelSink` 收 `Envelope`（`-p` 取 `ModelTextDelta` 打印；`--json` 逐行序列化）。

**为什么 `-p`/`--json` 必须 `join!`**：有界信道若无**并发**消费者，agent 第一次撞满就会等待 → 死锁。

**为什么消费以「终局事件」而非「信道关闭」为终止条件**：sender 在 agent 侧（`ChannelSink` 归接线器），
不 drop 信道就不会关闭；等关闭必死锁。

**为什么 `-p`/`--json` 也持久化**：三模式统一落盘（`persistent_new` / `resume`），共用同一个回合末
meta 写入点 `finalize_turn_meta`（title / model / provider / tokens / thinking）；**三模式退出时**
都把 `session: <id>` 打到 **stderr**（stdout 是数据流）—— TUI 在退出回放之后、`-p`/`--json` 在
收尾处 —— 三处共用 `main::session_exit_line`，使任何一次运行都能被后续 `--resume` 找回。
`Wiring::ephemeral`（`MemorySession`）降为**测试专用**（`#[cfg(test)]`），生产路径不再用它。

- **默认新会话**：启动不再隐式恢复「最近会话」；恢复只走显式 `--resume`——裸 flag = 列表选择，
  `--resume <id>` = 指定 id（或路径，空格形态）；`--resume=<id>`（`=` 形态）已移除。
- `resolve` / `pick` 在**起屏 / 建 runtime 之前**解析（meta 参与模型选择）；picker 的列表 / 提示 /
  错误**一律写 stderr**。列表为空 ⇒ **回落默认新会话**（stderr 一行提示，不报错）；非 TTY 且裸
  `--resume` ⇒ stderr 打印列表 + 报错退出。
- `-p` / `--json` 也落盘（`persistent_new` / `resume`）——见 §12。

---

## 11. `/new` 换 Wiring

**`/new` 不是「告诉 agent 重置」，而是「换一个 `Wiring`」——agent 全程不知情。**

```mermaid
flowchart LR
    subgraph OLD["旧 Wiring（保留在磁盘）"]
        OS["session: JsonlSession<br/>（旧文件）"]
        OM["model: 旧选择"]
    end

    subgraph NEW["新 Wiring"]
        NS["session: JsonlSession<br/>（惰性新建：首次 append 才落盘）"]
        NM["model: 当前选择"]
    end

    UI["UI：Request::NewSession"] --> CAP["capabilities::new_session（async）"]
    CAP -->|替换| NEW
    OLD -->|"/new 替换"| NEW

    NOTE["agent 不知情：<br/>它下次只是被喂一个新 Session"]:::note
    NEW -.-> NOTE

    classDef note fill:#fff8e1,stroke:#f9a825
```

**`/new` 惰性创建即可**：启动不再隐式恢复「最近会话」（§12，恢复只走显式 `--resume`）后，
「新文件若惰性创建 → 重启选回旧文件」的旧理由**已失效**——故 `/new` 只换 `session` 句柄，
新文件**首次 `append` 才落盘**（不预建空文件）；旧文件保留。

> 旧拓扑（2026-09-14 前）的表述是「换队列：pending 丢弃、新 `Inbox` 为空」——`Inbox` 已删，
> 现只换 `session` / `model`（`Wiring` 的两个字段）。状态行的会话时长在 `/new` 后归零。

---

## 12. 会话落盘与恢复

**默认新会话；恢复走显式入口 —— 启动期 `--resume` flag，运行期 `/resume` 命令，两者共用同一套
模型 / 统计 / 历史语义。** `Wiring` 拆成 `persistent_new`（默认）与 `resume`（显式），
删除了 `latest_session_path` 的隐式「恢复最近」。会话状态写进 JSONL **首行的 meta**（无 sidecar），
`JsonlSession` 全量重写时保住它。

```mermaid
flowchart TB
    START["启动：parse_args（含 --resume）"] --> R{"--resume ?"}

    R -->|无| NEW["默认新会话：persistent_new<br/>算出 {unix}_{纳秒}.jsonl<br/>惰性：零目录扫描、不预建"]
    R -->|"--resume &lt;id&gt;"| RES["sessions::resolve<br/>先 dir/{id}.jsonl，再按字面路径"]
    R -->|"裸 --resume"| LIST["sessions::list（mtime DESC）<br/>只读首行 + 4 KiB 封顶"]

    LIST --> EMPTY{"列表空？"}
    EMPTY -->|"是：回落新会话"| NEW
    EMPTY -->|否| TTY{"TTY？"}
    TTY -->|否| ABORT["stderr 打列表 + 提示<br/>exit(1)"]:::bad
    TTY -->|是| PICK["sessions::pick<br/>两列读 stdin（输出全走 stderr）"]

    RES -->|未命中| ABORT
    RES -->|命中| LOAD
    PICK --> LOAD
    NEW --> RUN

    LOAD["JsonlSession::open<br/>逐行判别 meta / Message，坏行跳过并告警<br/>TurnStats 由 meta 播种"] --> RUN["正常运行"]
    RUN --> APPEND["每回合 append（全量重写）<br/>先写 meta 行、再写消息 ⇒ meta 永不丢（C1）"]
    RUN --> FTM["回合末 finalize_turn_meta（三模式共用）<br/>title / model / provider / tokens / thinking"]
    RUN --> NEWCMD["/new"] --> NEWSESS["换 session 句柄，惰性新建<br/>旧文件保留、不预建空文件"]

    style LOAD fill:#e8f5e9
    classDef bad fill:#ffebee,stroke:#c62828
```

**默认新会话**：`persistent_new` 只 `create_dir_all` + 算出 `{unix秒}_{纳秒}.jsonl`，**零目录扫描、
不预建**（首次 `append` 才落盘）。启动期**不再**提示可恢复会话 —— 可发现性改由空会话引言
（`/resume`）承担。

**启动期恢复走显式 `--resume`**：

- `--resume <id>` → `sessions::resolve`：先 `dir/{id}.jsonl`、再按字面路径；未命中 ⇒ stderr 报错 + `exit(1)`。
- 裸 `--resume` → `sessions::list`（**mtime DESC**）+ `sessions::pick`。**空列表回落默认新会话**
  （stderr 一行提示，不报错）；**非 TTY** ⇒ stderr 打印列表 + 提示改用 `--resume <id>` 后报错退出。
- 解析与 pick 都在**起屏 / 建 runtime 之前**（读回的 meta 参与模型选择）；picker 的列表 / 提示 /
  错误**一律 stderr**（`-p` 的 stdout 是模型文本、`--json` 的 stdout 是逐行 `Envelope`）。

**运行期恢复走 `/resume` 命令**（仅 TUI；`-p` / `--json` 是一次性进程，无运行期切换）：无参时浮层
列出既有会话（`Request::ListSessions` → `Outbound::SessionList`），有参（`/resume <id>`）直切；两者最终
都发 `Request::ResumeSession{target}`。app 侧把「恢复一个既有会话」做成与启动期**共用的能力路径** ——
同一条模型优先级链、同样的统计播种（`TurnStats` 由 meta 落值、`session_started` 不恢复）、同一份历史
（经 `Outbound::SessionResumed` 回放上屏）。切换失败**不改状态**；切换是**替换而非合并** —— `Wiring.session`
整体替换、内存里的旧 transcript 被丢弃、**磁盘上的旧文件不删**（`/new`、`/clear` 同此）。

**meta 首行**（可缺省）：形状
`{"type":"meta","v":1,"title":…,"provider":…,"model":…,"thinking_visible":…,"input_tokens":…,"output_tokens":…,"turns":…,"created_at":…,"workspace":…,"cwd":…}`；
`type` 是**必填**判别键。逐行判别：先按 `Message` 解析 → 失败再按 `SessionMeta` → 皆失败走既有
「坏行跳过 + 告警」。判别安全的依赖是 **`Message` 无顶层 `type`**（有契约快照用例钉住）。

- **`workspace` 与 `cwd` 职责分离**：`workspace` 是**工作树绑定**（`worktree attach` 时才写，`--resume`
  据此切回那棵树）；`cwd` 是**会话归属目录**（首次创建时写一次、之后不再变，三模式都写，
  `None` 时不落盘）。读取方**绝不可**据 `cwd` 切换工作区 —— 共享工作区不是一次「恢复」。
  `cwd` 的用途只是外部工具按工作目录筛选会话；它**不随 `--resume` 刷新** —— 在 B 目录恢复一个
  在 A 创建的会话，归属仍是 A（否则会话会从 A 的列表凭空漂到 B 的）。

- **C1 · meta 永不因重写丢失**：`flush_to_file` 是唯一落盘点，**先写 meta 行、再写消息**；
  `append` / `clear` / `replace_all` / `set_meta` 全经它 ⇒ `/compact`（走 `replace_all`）也保住 meta。
- **title（C2 / C3 / C6）**：素材是 **skill 展开之前**的用户原文（C3）；仅 `title.is_none()` 时写
  `derive_stored_title(raw)`（折叠空白 + `chars().take(500)`，UTF-8 安全）⇒ 幂等，且已落盘故
  `/compact` 改写首条也不污染标题。显示层再截到 50 字符 + `…`。500 字符 CJK ≈ 1.5 KiB ⇒ meta 行有界，
  撑起「列表只读首行 + 4 KiB 封顶」（C6）。
- **列表读取**：`list` 只 `stat` + 读**首行**（**字节级读取、换行切分、封顶 4 KiB，最后才解码**；
  打不开 / 首行超封顶切在多字节字符中间 / `.jsonl.tmp` 残留一律跳过）；标题取 `meta.title` 截断，
  缺省「新会话」。
- **`/new` 惰性换文件**：只换 `session` 句柄，**不预建空文件**（旧文件保留）——启动不再隐式恢复最近，
  预建失去理由。
- **恢复后语义**：`JsonlSession::open` 读回 meta + messages；模型按
  `env 凭证 > meta（须 registry.auth_for 命中）> state.json > 首个有凭证者` 解析（provider 无凭证时
  **降级而非失败**，见 `docs/design-final/session-default-new.md`）；`TurnStats` 用 meta 的
  `input_tokens / output_tokens / turns` **播种**（`session_started` 状态行时长**不恢复**）；
  `Envelope.turn` 是**本进程**回合序，resume 后仍从 1 起。

| 项 | 值 |
|---|---|
| 路径 | `~/.yushan/sessions/{unix秒}_{纳秒}.jsonl` |
| 覆盖 | `[paths].sessions` 或 `--config` 派生（只收绝对路径）；缺省 `$HOME/.yushan/sessions`（非绝对 `HOME` ⇒ 降级到绝对临时目录） |
| 写策略 | 原子：写 `{file}.jsonl.tmp` → `rename`；**全量重写**（每次 `append` 重写整文件） |
| meta 行 | JSONL **首行**（可缺省），其余行是裸 `Message`；`type:"meta"` 判别键；title 写前 `chars().take(500)` |
| 损坏处理 | 跳过坏行并告警，不终止；无 meta 的老会话照常可达（标题显示「新会话」） |
| 已知缺口 | **多进程并发写同一文件无锁**（整文件重写 + 固定 tmp 名会丢更新）；`-p`/`--json` 与 `/new` 会产生空会话（不清理）；`update_meta` 每回合一次全量重写（写放大） |

---

## 13. 输出与诊断三分

TUI 起屏后 stderr/stdout 会冲掉整屏，故按**时机**三分（解 review R2）：

| 时机 | 内容 | 去处 |
|---|---|---|
| **启动期**（TUI 未起） | 容量 clamp 警告、`No model configured` | **stderr**（照旧） |
| **命令期间**（有 TUI） | `/login` 的 "✓ Logged in…"、"Warning: Could not persist credentials" 等 | **`Outbound::Output`** → transcript |
| **退出时** | `session: <id>`（TUI 退出**摘要写回主屏之后**写 stderr；`-p` / `--json` 收尾） | **stderr**，但**仅当 stdout 是终端** |
| **库内部 / 随时** | `config.toml` / `state.toml` 解析失败 | **日志文件** `~/.yushan/logs/yushan.log`（落点在**装配期**冻结进 `Config::log_path`，写入点不再读环境变量） |
| **debug 运行期间（默认开启）** | 结构化执行记录（`run_start` / `turn_*` / `round_*` / 工具元数据 / 逐轮 usage / 回合读数） | **独立 JSONL 文件** `~/.yushan/logs/debug-<session>.jsonl`（或 `[paths].logs` / `--config` 派生）；**不占 stdout / stderr** |

**异常是唯一的例外**：一次性模式（`-p` / `--json`）的 stderr 正常路径**完全为空**；
只在消费侧出错时写一行错误（回合错误优先传播，且不覆盖消费侧那一行）。

**收尾提示都在 TTY 门控下**（ADR-0067）：`session: <id>` / `worktree: <name>`
只在 **stdout 是终端**时打 —— 被程序调用时（管道 / 脚本 / `$(...)`）
调用方要的是结果与退出码，会话 id 可以从会话目录或自身日志里取。
`stdin` 不参与判定（`echo q | yushan -p …` 仍然是人）。
**例外**：纯建树分支（`worktree create` 起不了 TUI，无会话也无结果流）照旧打告知行。

**运行读数不上人读出口**（ADR-0067）：每回合的 `turn=… rounds=… tpr_x100=…` 这类
定形行**只**落 debug（`ev="run_reading"`）与 bench（`bench-summary.json`）。
`-p` / `--json` 的调用方要的是结果，TUI 用户要的是对话 —— 三模式都不打印它。
TUI 展示的是**会话开了多久**
（`Ns / NmMs / NhMm`）；`/status` 另给 `duration`（存活）与 `executed`（Σ 回合实际
占用）两个口径。

**退出时**是第三类时机：TUI 已退 alt-screen（`restore_terminal` 已把**一行退出摘要**写回 stdout），此刻写 stderr
的字节落在主屏、不会被冲掉，也不污染 `-p` 的模型文本 / `--json` 的逐行 `Envelope`。内容由
`main::session_exit_line` 唯一给出（**只对已落盘的会话**打印 —— 惰性新会话若一个回合都没跑过就没有
文件，打出的 id `--resume` 也找不到），详见 ADR-0032。

**用量三个数的关系（`--json` 与任何外部消费方必读）**：

| 字段 | 含义 | 是否含压缩 |
|---|---|---|
| `RunFinished.usage` | 本回合**主对话轮**的消耗 | ❌ **不含** |
| `RoundUsage{purpose:"compaction"}` | 每次压缩摘要调用的消耗 | — |
| `RunResult.compaction_usage` | 本回合**成功**压缩的累计（仅 app 内部可见） | ✅ 仅压缩 |

**本回合总花费 ≈ `RunFinished.usage` + 所有 `purpose:"compaction"` 行的和。**
只想看「模型轮花了多少」就只读 `RunFinished.usage`；想看「这个回合总共烧了多少」
必须把两者相加。**已知缺口**：压缩失败路径不计（失败时摘要调用可能已真实消耗，见 ADR-0061 D5）。

同一个坑还有一处：**命中率的分母是 `hit + miss`，不是 `input_tokens`**。
`input_tokens` 是 provider 回报的 prompt **总量（含缓存命中）**（ADR-0061 D1），
拿它当分母会算出错误的百分比。

**日志文件**（`apps/ys-agent/src/logging.rs`）：手写极简 logger —— 追加写、行首 `[unix秒]` 前缀、
**best-effort**（目录创建 / 打开 / 写入的任何 IO 错误一律静默忽略，返回值 `()`，不 panic、不传播）。
**不引新依赖**。`app_loop` 也用它记录「回合失败」与「app 循环异常退出」（不打扰用户）。

> **只有 2 处（`provider.rs` / `state.rs`）严格需要日志文件** —— 其余靠「启动期 stderr / 命令期
> `Output`」就够。日志文件的价值是**通用兜底**：TUI 应用没有「历史输出」可看。

**debug 结构化记录**（`apps/ys-agent/src/debug_log.rs`）：与 `yushan.log` 同目录、独立文件，
一行一条 JSON（`schema: yushan.debug/1`）。`[logging].debug` 缺省 `true`（默认开启）；
`--debug` 旗标仍被接受且**优先**（旗标开 ⇒ 开）。契约：

- **显式关闭只关闭 sink**：`[logging].debug = false` 时 `open_enabled` 返回 `None`，
  不创建 debug 文件、writer 线程或 sink；正常启动仍会在早退之后解析一次 `LogDir`，
  并对 `Default` 目录执行启动期 sweep。
- **异步单写者**：调用线程只做「取时间/序号 → 序列化 → `try_send`」；有界队列满时**丢当前记录并计数**
  （`dropped`），绝不阻塞 agent。一行一次 `write_all`：**正常 flush / 排空时**末行完整；
  SIGKILL 等不可捕获退出仍可能截断末行（T5 的 P1 项）。
- **只记段，不记增量**：`ModelTextDelta` / `ModelThinkingDelta` 只累计计数，不产生记录（长回答不会撑爆文件）。
- **模型尝试可拆账**：`model_attempt` 记录每次 HTTP 尝试的 `ttfb_ms` / `response_headers_ms` /
  `duration_ms`、重试分类、实际退避与抑制原因；`ttft` 不再把适配器内部重试混成不可解释的长尾。
- **压缩 / 截断边界**：`context_compacted`、`context_compaction_failed`、`response_truncated`
  独立落盘，分别记录估算 token 前后值、失败原因与被作废的工具调用数。
- **不占输出通道**：debug 内容只进文件；`-p` 的 stdout 与 `--json` 的逐行 `Envelope` 保持原契约。
- **退出收敛**：`main.rs` 的裸退出原语只允许出现在 `exit_with_debug`（先 `flush` 再 `exit`）。
- **默认目录保留**：正常启动时只清理 `Default` 日志目录中超过 7 天、文件名匹配
  `debug-*.jsonl` 的普通文件；不跟随符号链接，保留同名目录、符号链接、近期文件与 `yushan.log`。
  `--config` 或 `[paths].logs` 显式给出为 `Override`，照常写入但不清理。清理独立于开关，
  `[logging].debug = false` 的正常启动仍执行。日志目录在启动期一次解析为 `path + source`，
  sweep、初始 sink 与 `/new` / `/resume` 的后续路径都使用同一结果。

**subagent 失败现场**：子 agent 的本地 `CollectingSink` 捕获本次回合事件，不进入父事件流；
转录按子会话内容块保留 `Text`、`ToolUse` 参数与 `ToolResult`，工具结果正文优先取事件中的原始
`ToolResult`（会话可能被 turn budget 降级），仅在事件缺失时回退会话正文。非 `Completed` 结果的正文以
`[diagnostic: ...]` 开头：物理单行、控制字符替换为空格、总计不超过 1024 字节；
`Cancelled` 带 `cause=parent-turn-cancelled|child-budget|unknown`。结果渲染成一条 `Role::Harness`
消息经 `PendingResults` 送达（不是工具返回值），正文顺序是诊断 → 摘要 → 转录路径。
子回合已经启动、`child.run_turn` 返回 `Err` 的路径生成 `stop_reason=Failed` 的诊断并附
真实错误文本（故障不是取消 ⇒ 不带 `cause`）；`AgentBuilder` 组装失败同在子任务内，
落成 `stop_reason=Failed` + 「子 agent 未启动」的最小转录。无可用模型、派发次数超限等
发生在 `spawn` **之前**的错误由 `SubagentRunner::spawn` 返回 `Err`，
`SubagentAsyncTool` 以 `ToolError::Execution` 上报，没有 diagnostic 前缀。转录写失败不 panic，
错误并入诊断；摘要文本主体按 `MAX_SUMMARY_BYTES` 截断，截断标记与随后保证的 `## Files`
节可使最终 summary 略超该值。

**`capabilities.rs` 绝不 print** —— 命令期间的失败也走 `Output`。
`--stats` 的背压读数**只在非 TUI 模式**出现，写 stderr，不污染 stdout 的 JSON / 文本流。

---

## 14. `ys-tui-coding` 形态与命令分工

**表在 TUI 侧**（`crates/ys-tui-coding/src/commands.rs`，26 条 `CommandSpec`）：命令的**用户可见行为**
（提示什么、问什么）归 UI；**能力实现**归 app（`capabilities.rs`）。二者唯一契约是 `Request` ——
漏实现是**编译错误**（app 循环对 `Request` 的 `match` 必须穷尽），不会静默漂移。

```mermaid
flowchart TB
    IN["输入字符串"] --> PARSE["parse()"]
    PARSE --> ACT["Action"]
    ACT -->|Local| LOCAL["TUI 自己处理（写 transcript）"]
    ACT -->|Request| REQ["① Request → app 线程"]
    ACT -->|Prompt| PR["模态浮层 → resolve_prompt"] --> REQ
    ACT -->|Abort| AB["② Boundary → 轮边界"]
    ACT -->|Quit| Q["退出 UI（drop 发送端）"]
```

**`! <cmd>` 走同一条 `Request` 路**：它不是斜杠命令（不进 `COMMANDS` 表 ⇒ `/help` 与 `/` 补全都不列它），
整行解析为 `Request::RunShell`；app 在 `config.cwd` 用 `ys_tools_basic::BashTool` 跑本机 `sh -c`，
**不经过模型、不起回合**，输出进 transcript 并以 `Role::Harness` 进下一回合上下文；命令**开始执行**时
app 先发 `Outbound::RequestStarted`，TUI 据此点亮在飞位（`command_in_flight`）—— 回合中排队的
`!cmd` 因此也能被 Esc 取消。
细节见 `docs/design-final/coding-agent-tui.md` §6。

| 命令 | TUI 做什么 | 发给 app |
|---|---|---|
| `/help [command]` | 本地打印命令表（有参只给该条） | — |
| `/status` | 本地（`CodingView` 在 TUI 手里） | — |
| `/skills` | **浮层选择** skill，选中后把 `/<command> ` 回填输入框（**不发请求**） | — |
| `/copy` | 本地（最后一条 assistant 回复写进 transcript，**无剪贴板依赖**） | — |
| `/quit` | 本地 | — |
| `/thinking [on\|off]` | 本地开关（thinking 默认隐藏，开启后暗色渲染） | — |
| `/effort [level]` | 无参本地显示当前有效档位与用法；有参直发（`default` 清除会话覆盖、恢复配置默认） | `SetEffort` |
| `/model [name]` | 无参时**浮层选择**（`available_models`） | `SetModel` |
| `/login` | **问 provider / api_key**（`Prompter` 浮层） | `Login` |
| `/logout` | — | `Logout` |
| `/new` | — | `NewSession` |
| `/clear` | **清屏 + 清空上下文**（旧会话文件保留，可 `/resume` 找回）；回合中发出则先补一行提示，本回合结束后才执行 | `ClearSession` |
| `/resume [id]` | 无参时**浮层选择**（会话列表，Esc 取消）；有参**直切** | `ListSessions` / `ResumeSession` |
| `/cd <dir>` | 无参打印当前工作区（本地，不发请求）；有参**原话**交给 app（相对路径的基准是当前工作区） | `SetCwd` |
| `/compact` | 空闲 ⇒ 立即压；**回合中 ⇒ 改投 `Boundary::Compact`**，下一个轮边界执行（ADR-0052） | `Compact` |
| `/export [path]` | — | `Export` |
| `/agent [name]` | 无参打印当前与全部可选（`name` + `description` + `[current]`）；有参直发（`general` 归一回 general） | `SetAgent` |
| `/plan [任务]` | 无参只切只读主 agent；有任务时就地回显用户行**但不置 turn 态**（切失败则 app 不派活，界面不能卡在 Working） | `Plan` |
| `/sandbox [on\|off]` | 无参本地显示当前沙箱状态（不发请求）；`off` / `on` 直发（会话级覆盖，不写盘） | `SetSandbox` |

**`Prompter` trait 保留**：`select` / `text` 是「选择器可测」的答案。**决策逻辑**抽在纯函数
`resolve_prompt(PromptKind, &dyn Prompter, &CodingView)` 里，单测注入 `FakePrompter`；TUI 实现
`TuiPrompter` 把同一套问答画成嵌套事件循环的模态浮层。任一问答步骤取消 → **不产生任何 `Request`**。

**app 侧能力**（`apps/ys-agent/src/capabilities.rs`）：`login` / `logout` / `set_model` /
`set_effort` / `new_session` / `compact` / `export` 每个返回 `Vec<String>`（每项一行），由 `app_loop` 包成
`Outbound::Output`；`clear_session` 返回 `(Vec<String>, bool)` —— 那个 `bool` 就是「要不要清屏」，
为真时 `app_loop` 先发 `Outbound::SessionCleared`、再发那些行；`list_sessions` 返回 `Vec<SessionSummary>`（走 `Outbound::SessionList`）；
`resume_session` 返回「文本行 + 可选 `ResumedSession`」（成功后由 `app_loop` 组装
`Outbound::SessionResumed`）。

### UI 形态

| pane | 约束 | 说明 |
|---|---|---|
| **Chat** | `Constraint::Min(3)` | 唯一可滚动区域；滚动以 **wrap 后的视觉行**为单位；**视窗化渲染**（折行结果按条目记忆，只画视窗覆盖的行）与「视窗原地不动」的跟随语义见 `docs/adr/0045-tui-scroll-viewport.md` |
| **Input** | `Constraint::Length(1..=5)` | 高度随内容自适应（`INPUT_MAX_LINES = 5`） |
| **Status** | `Constraint::Length(1)` | **最底**，常驻一行 |

补全浮层 / 模态选择器**独立于三 pane**（`Clear` 后盖在 Chat 区域上）。要点：

- **对话区**：`TranscriptLine` 结构化（`User` / `Assistant` / `Thinking` / `Tool{…}` / `Summary` /
  `Error` / `System`）；工具调用压一行，摘要由 `summarize_tool_args` 抽取（摘要规则属产品知识，故在
  TUI crate 而非协议）。
- **回合摘要**：`Summary` 输出 `{symbol} {stop-label} · N rounds · X.Ys`。五种已知
  `StopReason` 使用 `completed` / `max rounds` / `cancelled` / `truncated` / `no output`，
  未来变体由通配分支显示 `unknown`；TUI 与退出 scrollback 共用这一格式。
- **状态行**：**末尾**恒为状态标记（回合中 `⏳ Working·` 按 300ms 节拍前进，暂停态 `⏸ Ready`），
  其前为 `角色名 · model · ↑↓tokens · 时长`，窄屏**从尾部剥**，标记段在任何宽度下都不剥；
  回合中在其前再插 `第 N 轮` / `本回合 Ns` 两个进度段。
- **输入区**：多行（`Shift/Alt+Enter` 换行、`Enter` 提交）；启用 bracketed paste（`Event::Paste`
  原样 `insert_str`）；`InputBuffer.cursor` 是 **char 索引**，退格走字节边界求区间再 `replace_range`
  —— 修掉了旧 `ui/events.rs:131` 的 `cursor - 1` 落在多字节字符中间导致的**中文退格 panic**。
- **退出**：无条件恢复终端 —— 把**一行退出摘要**（model / 用量 / 轮数 / 时长）写回**主屏 scrollback**，
  再离开 alt-screen；**不回放对话内容**（看内容用 `--resume`）。

---

## 15. 附录：测试分层

```mermaid
flowchart TB
    subgraph UNIT["crate 内联单测（主流）"]
        U1["契约层：纯同步 #[test]<br/>能不用 tokio 就不用"]
        U2["执行层：#[tokio::test]"]
    end

    subgraph INTEG["集成测试（tests/ 目录）"]
        I1["ys-runtime/tests/run_turn_boundary.rs<br/>run_turn + BoundarySource 轮边界语义"]
        I2["ys-runtime/tests/v0_integration.rs<br/>跨 crate 闭环"]
        I3["ys-agent/tests/integration.rs<br/>工具层"]
        I4["ys-agent/tests/stream_usage_fallback.rs<br/>流式 usage 门控与 400 回退"]
        I5["ys-agent/tests/session_cli.rs<br/>子进程：会话装配 / --resume / 模型恢复优先级"]
    end

    APP["apps/ys-agent/src/app_loop.rs 内联<br/>app 循环：Prompt→事件、残留 Abort 丢弃（变异测试）"]
    E2E["ys-agent/tests/e2e_tools.rs<br/>真实 API（#[ignore]）"]

    UNIT --> INTEG --> E2E
    APP --> E2E
```

`session_cli.rs` 经 `CARGO_BIN_EXE_*` 起**真实子进程**：捕获真实 stdout/stderr（断言非 TTY picker
不污染 stdout、空列表回落、退出码）与**真实 HTTP 请求**（回环 mock listener 读 `model` 字段，
端到端复核恢复优先级）。详见 `docs/design-final/session-default-new.md`。

**测试替身（均为生产导出，供跨 crate 复用）**

| 替身 | 位置 | 用途 |
|---|---|---|
| `MockModel` | `ys-model` | 预写响应队列（`push_text` / `push_tool_call` / `push_error`） |
| `CollectingSink` | `ys-event` | 收集 `AgentEvent` 供断言 |
| `NoopEventSink` | `ys-event` | 静默丢弃 |
| `FailingSink` | `ys-event` | 第 N 次起失败（覆盖「消费者消失」路径） |
| `MemorySession` | `ys-session` | 内存会话 |
| `FakePrompter` | `ys-tui-coding` | 注入模态问答路径（`resolve_prompt` 单测） |

**删 / 搬（2026-09-14）**：`ys-channel` 的全部单测（`Inbox`/`Intent`/`QueueMode` 语义消失）；
`ys-runtime/tests/actor_run.rs`（7 条，测已删的 `Agent::run` 自转）；app 旧 `ui/` 模块的渲染断言
（重写进 `ys-tui-coding`）。多回合语义的等价覆盖落在 `app_loop.rs` 内联测试与
`crates/ys-runtime/tests/run_turn_boundary.rs`。

**两条并行安全的纪律**（都是踩过坑的）

- 临时目录名必须含**进程内原子序号 + `process::id()`** —— macOS 的 `as_nanos()` 只到微秒级，并行测试会撞名，先完成者的 `remove_dir_all` 会删掉他人的文件
- 进程级 env 改写必须走 `test_env::env_lock()` + `EnvRestore`（RAII 恢复）—— 直接 `set_var` 散在测试里会造成 `getenv`/`unsetenv` 数据竞争
- **测试产物一律落仓库 `./tmp`**：`scripts/test-runner.sh`（`.cargo/config.toml` 的 `runner`）把 `TMPDIR` 钉到 `./tmp/tmpdir`、`GIT_CEILING_DIRECTORIES` 钉到 `./tmp`（否则仓内临时目录会让 `git rev-parse` 向上找到本仓 `.git`）；`par-test.sh` 自己再钉一遍。需要「落在 TMPDIR 与 workspace 之外」的沙箱探针用 `./tmp/outside`（`test_env::outside_tmpdir` / `test_support::outside_tmpdir`）。绝不能写用户 `$HOME` 或系统临时目录

**一条方法论**：关键逻辑要做**变异测试**（注入 bug 验证测试能抓到）。本项目多个真 bug（死锁、跨分片 UTF-8 损坏、`/new` 失效）**都是「测试全绿时依然存在」**，靠变异测试与端到端复现才暴露。
