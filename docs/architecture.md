# YuShan 架构

> **定位**：本文写**当前系统的结构骨架** —— 边界在哪、强制点在哪、方向朝哪、上限落在谁身上。
> 只写架构级的东西，不写具体机制与实现（那些在 `docs/design.md` 与各需求的 `final.md`）。
>
> 判据改不改这一份：**一次架构决定才会改的内容归这里，每上一个功能都要改的归 `docs/design.md`**。

## 四层文档

| 层 | 文件 | 写什么 | 判据 |
|---|---|---|---|
| 原则 | `docs/principles.md` | 不可让的边界（P1 权限 / P2 组件化 / P3 省资源） | 与它冲突的设计是错的 |
| 架构 | 本文 | 结构骨架：组件边界、强制点、资源上限的落点 | 架构决定才改 |
| 设计 | `docs/design.md` | 抽象契约、不变量、当前主要现实设计 | 每上一个功能都会改 |
| 需求 | `docs/arch/<slug>/` | 单个需求的探索、设计、计划、落地（约定见 `docs/arch/README.md`） | 一份需求一个目录，走完即档案 |

规则：**上层只给结论与指针，不复制下层细节**。上层写过的细节，下层只留指针。
术语见 `docs/CONTEXT.md`；决策的 why 见 `docs/adr/`；实现形态见各需求的 `final.md`。

## 目录

1. [组件化架构（P2）](#1-组件化架构p2)
2. [安全架构（P1）](#2-安全架构p1)
3. [资源控制架构（P3）](#3-资源控制架构p3)
4. [运行时主干](#4-运行时主干)
5. [附录：原章节去向](#附录原章节去向)

---

## 1. 组件化架构（P2）

原则：能力以**组件**为单位组织，组件只经**公开接口**相识，**依赖单向且无环**，
**组件边界就是可替换边界**（`docs/principles.md` P2）。

### 1.1 分层与依赖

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

### 1.2 运行时靠端口与消息解耦

**两个组件之间不共享可变状态**：要么经端口（trait 对象，一次性借用），要么经有界信道（消息）。

`Agent` **不持有**会话、事件出口、模型——三者由**接线器**（`ys-wiring::Wiring`）持有，
每次运行经端口传入；轮边界控制源**由 app 循环每回合新建**。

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

    PORTS["AgentPorts&lt;'a&gt;<br/>model · session · events · boundary · subagent"]

    WIRING -->|借出 model/session/events| PORTS
    PORTS -->|每次 run_turn 传入| AGENT

    AGENT --> CTX["RuntimeContext&lt;'a&gt;"]
    CTX --> C_MODEL["&amp;dyn Model"]
    CTX --> C_SESS["&amp;mut dyn Session"]
    CTX --> C_EV["&amp;mut dyn EventSink"]
    CTX --> C_REG["&amp;ToolRegistry"]
    CTX --> C_BND["Option&lt;Arc&lt;dyn BoundarySource&gt;&gt;"]
```

```rust
pub struct AgentPorts<'a> {
    pub model:    Option<&'a dyn Model>,              // None = 未配置，run_turn 先发 RunFailed 再返回 ConfigError
    pub session:  &'a mut dyn Session,                 // 归接线器；/new 换的就是它
    pub events:   &'a mut dyn EventSink,               // 归接线器
    pub boundary: Option<Arc<dyn BoundarySource>>,     // 轮边界控制（Steer/Abort），每回合新建
    pub subagent: Option<&'a dyn SubagentRunner>,      // None = 本回合不支持派发工具
}
```

**为什么要这样拆**：`Agent` 一旦「自己转」（长时间持有 `&mut self`），外部就拿不到 `&mut Agent`。
若会话/模型还在 Agent 里，`/new`、`/model` 这些命令就**没有合法途径**生效。把三者外置后，
命令只改接线器，agent 全程不知情（ADR-0010）。

**产品层与运行时之间同样只有消息**（ADR-0013）：**`ys-tui-coding` 不认识 `Agent`，故 agent 必须在另一个线程**。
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
| ② Boundary | `ys_protocol::Boundary` | UI → `BasicLoop` | **轮边界**拉取（`take`）；模型调用前 / 工具轮询用 `is_aborted` | 64 |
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

### 1.3 可关的边界

**组件边界与 feature 边界同向**：可选能力靠 crate 挂上去，关掉时它**不在依赖图里**，
核心与其余组件照常编译运行（P2 推论 2、P3 推论 3）。

| 能力 | 挂在哪 | 关掉时 |
|---|---|---|
| OS 级沙箱 `ys-seabox` | `adapters/tools-basic` 的 `sandbox` feature（默认开） | 不在依赖图里，`Exec` 是零字段 ZST，沙箱臂不编 |

**不跨边界传实现细节**（P2 推论 3）：不跨动态库边界传 Rust trait object、Tokio 类型或跨库所有权对象。
推论：`ModelEventSink` 保持**同步** `fn`（改成 async 会连带改动所有模型适配器）。

**动态插件不承担安全边界**：最小 cordis 插件内核（`crates/ys-plugin`）只做运行期扩展，
不支持热插拔、不破上面任何一条边界。

---

## 2. 安全架构（P1）

原则：**权限配置启动期定死，运行期不可变、不可绕过**；**发现绕过即为必须修复的安全问题**
（`docs/principles.md` P1）。本节只写强制点在哪，具体机制与实现见
`docs/arch/sandbox/final.md` 与 `docs/adr/0101`、`/0102`、`/0103`。

### 2.1 威胁边界

| 在边界之内（被限制方） | 在边界之外（定权限方） |
|---|---|
| 模型，以及它驱动的每一次工具调用与外起进程 | 权限配置：可写根 / 读边界 / 网络 / 凭据拒绝清单 |
| 沙箱可写区里的**内容**（`.git` 指针、符号链接、模型自己写的配置文件） | 人的输入：配置文件、启动参数、人敲的命令（如 `/sandbox`） |

**权限值不得从可写区内容推出** —— 那等于让被沙箱限制的一方自己定权限（P1 推论 3）。
**工作目录可调，权限配置不可调**（P1 推论 1、2）：`/cd`、`bash` 的 `worktree` 入参只换执行位置。

### 2.2 三个强制点

| 强制点 | 在哪 | 拦什么 |
|---|---|---|
| **OS 级沙箱规则** | `ys-seabox`（Linux Landlock / macOS Seatbelt / Windows AppContainer + Job Object），由 `Exec` 在起进程时施加 | 每次外起进程（`bash` / `bash_bg` / `grep` / `find` / `ocr` / `! cmd` / 子 agent 工具表）越出写根与网络边界 —— **由内核拒绝**，不靠工具自觉 |
| **文件类工具的沙箱子进程** | `__fsop` 子命令（`read` / `write` / `ls` / `stat` / `head` 走它） | 文件操作绕开进程级沙箱；写根外写入被拒，软链逃逸被拒，**沙箱开着但拿不到自身路径 ⇒ fail-closed** |
| **工具调用前的审批门** | `ys-tool::ApprovalHandler`，由 `ys-loop` 在派发工具前调用 | 需要人确认的工具调用（策略由组合层给） |

**权限门判定归组合层，不归工具注册表**：`ToolRegistry` 只按名称查找（不变量见 `docs/design.md`）。

**关掉沙箱 feature 关的是「OS 强制点」这项能力本身**（构建期决定，见 §1.3），不是把已开的沙箱变松 ——
运行期只有人能开关它（会话级 `/sandbox`）。

### 2.3 策略来源外置

**本仓实现强制点，不实现策略**：谁能做什么、多租户、业务级隔离归上层项目；
本仓只保证强制点不可绕过。Windows 档的已知缺口见 `docs/arch/windows/final.md`。

---

## 3. 资源控制架构（P3）

原则：在**不影响正确性**的前提下，内存、启动时间、磁盘与进程数都取**必要的最小值**；
**资源消耗是需要争取的，不是默认先花再省**（`docs/principles.md` P3）。
本节写每条控制在**结构上落在谁身上**，具体数字见各需求的 `final.md`。

### 3.1 有界信道与背压

**所有跨组件投递都有界**：容量可配（有下限），满时**背压**而不是无界堆积。
唯一不能背压的是同步回调路径（`ModelEventSink` 是同步 `fn`），它在内部缓冲，上界 ≈ 单次模型响应的增量数。
不变量与死锁雷区见 `docs/design.md` §11.1。

### 3.2 历史共享，不深拷

**会话历史只存一份**：需要历史的组件拿 `Arc<Vec<Message>>` 共享快照（`Session::shared_messages`，
覆写实现应为 O(1)），不为方便而深拷大对象。
**不把整份输出读进来再截断**：外起进程的输出按字节上限收集，边读边丢。

### 3.3 输出预算与截断

**每条进模型上下文的路径都有字节预算**：工具结果超预算就裁剪（头部 + 续读指针、头尾混合），
并在结果里**报出被跳过的字节数**（不得静默丢失）。
输出上限与截断规则按工具分别定，真值在各需求的 `final.md` 里。

### 3.4 磁盘、进程与启动

- **磁盘有上限、可清理**：会话标题截断（meta 行有界）、debug 日志单条有界且按保留期 sweep、
  子 agent 产物按保留期 sweep、产物目录与日志目录有「显式设置 = 只写不删 / 派生默认 = 可 sweep」两档。
- **不给系统留无上限的派生点**：派发次数有每回合上限；外起进程达上限或命中取消即杀**整个进程组**。进程名额由启动期定死的 `[runtime].max_processes` 统一约束（默认 128，宿主占 1），派生前取名额、内核通知收尸即归还，清理不派生 shell（见 `docs/arch/process-overload/final.md`）。
- **启动不扫目录、不加载用不到的东西**：默认新会话惰性创建（零目录扫描）；可选依赖不进依赖图（§1.3）。
- **可度量才能优化**：改动要能量化前后（`scripts/audit.py` 的 `cost` / `ram`、debug 探针）。

---

## 4. 运行时主干

以下是运行时的**主干**：一次 run 怎么走、事件怎么流、控制怎么入、流式怎么解。
边界情形与不变量见 `docs/design.md`；单份需求的落地形态见 `docs/arch/<slug>/final.md`。

### 4.1 一次 run 的完整时序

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

**并行工具批**：一批工具**多于一个**且**每一个**都声明 `is_concurrency_safe() == true` 时才走并行，
混合批仍走串行。并行路径按原始调用顺序 emit 全部 `ToolCall`，用
`buffer_unordered(max_parallel_tools.max(1))` 执行，任一工具完成即 emit 对应 `ToolResult` 并写回原始 index，
最后按原始 `tool_calls` 顺序组装回喂模型的单条 `Role::User` 消息。因此**事件结果按完成顺序出现，
模型消息仍按调用顺序配对**；TUI 按 `ToolCallId` 回填，不依赖 `ToolResult` 事件顺序。
当前声明并发安全的是只读工具（`read` / `grep` / `find` / `ls` / `ocr` / `view_image`）与
`subagent_async` / `subagent_list` / `subagent_send` / `subagent_await`（只登记与入队，不跑子 agent、不等待）；
`bash` / `write` / `edit` / `bash_bg` / `websearch` / `webfetch` 保持串行准入。

**bootstrap 期装配的工具表**（不变量：顺序即契约，见 `docs/design.md` §10）：
基础表 11 元（= 子 agent 的表）→ 追加段 6 项 → 父表 17 元；`remember` 开时 18 元。

### 4.2 出站数据流：事件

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

> `-p` / `--json` 不经 app 转发循环，直接从 `ChannelSink` 的接收端消费 `Envelope`。

**两次转换**

```
ModelEvent          →   AgentEvent          →   Envelope
（模型层窄口）           （运行层事件）            （信道传输单位）
TextDelta               ModelTextDelta          { source, turn, event }
ThinkingDelta           ModelThinkingDelta
（工具参数增量不冒泡，适配器内组装）
```

**为什么 `ModelEventSink` 保持同步**：`Forwarder` 实现的是**同步** `ModelEventSink`。若把它改成 async，
会连带改动**所有模型适配器**，并破坏 ADR-0004 点 2 为动态插件保留的「最小 ABI 面」
（async trait 跨动态库边界困难）。

### 4.3 入站数据流（回合边界与轮边界）

旧拓扑的 `Inbox`（`Arc<Mutex<Inner{steering, follow_up}>>` + `Intent` + `QueueMode`）已在
2026-09-14 **整体删除**（ADR-0013）。取而代之的是**两条各司其职的边界**：`Request`（回合）与 `Boundary`（轮）。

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
| **取消即消息** | `Boundary::Abort` 与 `Steer` **共享同一条有序通道**；谁先到由**入队顺序**决定 |
| **回合 vs 轮** | `Request` 只在回合之间被 `recv`；`Boundary` 在回合**跑动中**就被 `BasicLoop` 拉到 |
| **`Abort` 入队即置位** | `is_aborted()` 立刻为真（供「随时探针」），但**照常入队**（保序，`take` 仍会交还）；标记**不随 `take` 清除** |
| **每回合必须新建 `BoundarySource`** | 标记永久置位，复用会让「上一回合的取消」立刻取消之后每个回合；app 循环还须在空闲期丢弃残留边界消息 |
| **消息只存一份** | 不再有 pending 队列 = 转移模型；消息经 `Session::append` 落历史 |
| **投递去向显式**（ADR-0047） | 回合中提交的用户输入经 `Boundary::Steer` **下一轮**生效；app 侧另有跨回合队列承担「下一回合」语义（系统 follow-up） |

```rust
// ys-protocol，零 tokio
pub trait BoundarySource: Send + Sync + Debug {
    fn take(&self) -> Option<Boundary>;            // 轮边界：非阻塞、保序
    fn is_aborted(&self) -> bool;                   // 非破坏性探针（模型调用前 / 工具轮询）
    fn has_pending_steer(&self) -> bool { false }   // 非消费探针：只缩短等工具的时间
}

pub struct QueueBoundarySource { inner: Mutex<Inner { queue: VecDeque<Boundary>, aborted: bool }> }
```

- 三个方法都是 **`&self`（内可变）**：`BasicLoop` 经 `&dyn BoundarySource` 访问，生产者（app 侧）
  却可并发 `push` —— 临界区只有队列操作，不跨 `await`。
- `QueueBoundarySource` 是**唯一具体实现**；消费者侧看到的只有 trait。
- **Abort 的三条出路**（`BasicLoop`）：入口与模型调用前用 `is_aborted()` 探针提前收场；
  轮边界 `take()` 到 `Abort` 是**压缩窗口的防御路径**。命中即 `emit RunFinished{Cancelled}`。
- **工具级取消载体**：`ToolContext.boundary: Option<&dyn BoundarySource>`。`BashTool` 挂载时
  以 **100ms** 间隔轮询 `is_aborted()`，命中则杀**进程组**；未挂载时行为与改动前完全一致。

### 4.4 流式响应路径（SSE → 事件）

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

**为什么缓冲必须是字节级**：TCP 分片可能切在一个多字节字符**中间**。若对每个 chunk 单独
`from_utf8_lossy`，半个汉字会变成 U+FFFD。字节级缓冲 + 只在完整行上解码，才能保证跨片字符完整。

**工具参数不进 `ModelEvent`**：工具参数按 `index` 在适配器内累积成完整 `ToolUse`，直接进 `ModelResponse`。

---

## 附录：原章节去向

本文的重构（2026-12）把实现现状类的章节移出——它们属于 `docs/design.md` 与各需求的 `final.md`。

| 原章节 | 现在在哪 |
|---|---|
| 生命周期策略（消费者消失后的策略） | `docs/design.md` §11.3 |
| 事件信道的两条路径与死锁雷区 | 图见 §4.2；不变量见 `docs/design.md` §11.1 |
| 三种入口模式、`/new` 换 Wiring | `docs/design.md` §13.1、§13.2 |
| 会话落盘与恢复 | `docs/arch/runtime-resume/final.md`、`session-default-new.md`、`session-append-only.md` |
| 输出与诊断三分 | `docs/arch/coding-agent-tui/final.md` §7 |
| `ys-tui-coding` 形态与命令表 | `docs/arch/coding-agent-tui/final.md` §5、§6 |
| 附录：测试分层 | `docs/design.md` §12（测试契约与替身表） |
