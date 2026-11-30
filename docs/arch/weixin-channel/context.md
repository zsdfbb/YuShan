# 微信通道（weixin-channel）— 架构上下文

> 日期：2026-11-30
> 触发：希望 YuShan 具备连接微信的能力；参考 `tmp/pi-weixin-bridge`（pi 的微信桥）与
> `tmp/openclaw-weixin`（腾讯官方 ClawBot 通道插件）。
> 状态：**已定设计与 ADR** —— 同级目录 `design.md`（模块划分 / 数据流 / 算法 / 并发 / 契约绕法）
> 与 `adr-weixin-channel.md`（D1–D10 决策与重开条件）。§7 的 Q3–Q13 均已裁定（Q12 除外，见下）。
> 产出：`/arch-explore` → `/arch-design`，**不产出代码**。

---

## 概述

一句话：让「在微信里给一个 Bot 发消息」能驱起 YuShan 的一个回合，并把结果发回微信。

这件事在本仓的历史上**已经有一份答案**：G4「连接飞书」被判为 ✅ 已闭环，理由是
出站走 `bash` + `curl`、入站由**仓外的桥项目**负责 —— `docs/goals.md:20`。消费方
`../YuShan-lark-agent-bridge` 就摆在本仓旁边：每条飞书消息 spawn 一个 `ys-coding-agent --json`
进程跑一个回合（`../YuShan-lark-agent-bridge/src/agent/yushan/argv.ts:34`）。

所以本次探索真正要问的**不是**「怎么连微信」（协议已经很清楚，见 §2），而是：

> **微信走和飞书一样的路（仓外桥 + `--json` 子进程），还是要在本仓内长出一个「通道」抽象？**

这个问题决定了后面的一切（依赖方向、crate 边界、是否需要动 `crates/`）。

---

## 现有架构

### 1. 两条参考实现，一个共同的协议底座

| | `tmp/openclaw-weixin` | `tmp/pi-weixin-bridge` |
|---|---|---|
| 来源 | 腾讯官方开源（`Tencent/openclaw-weixin`，v3.0.0-beta-1） | 第三方（`ReachForStar/pi-weixin-bridge`），**剥离了 OpenClaw 依赖**，只留 iLink 客户端 |
| 定位 | OpenClaw 的**通道插件** | 独立**常驻桥服务**（自带 daemon / 登录向导 / 斜杠命令 / 定时任务） |
| 抽象 | `ChannelPlugin` 交给宿主 `api.registerChannel({plugin})`（`src/channel.ts:191`） | 无通道抽象：`bridge.ts` 里一个消息循环直接驱动 pi 的 `AgentSession` |
| 宿主要提供 | `ctx.channelRuntime`（路由 / 会话 / reply dispatcher / commands）—— 缺了即抛「host too old」，`src/channel.ts:563-569` | 无（**自己就是宿主**） |
| 规模 | 大，`src/{api,auth,cdn,channel,compat,config,media,messaging,monitor,storage,util}` | 中，`src/{ilink,message,pi,features}`，约 6 个 iLink 文件 |
| 对 YuShan 的可借用性 | **协议层的权威参考**（类型、端点、错误码、-14 语义） | **工程形态的参考**（长驻进程、多会话、"正在输入"、进度通知、markdown 降级） |

**结论性事实**：两者共用同一套 iLink HTTP 协议，`openclaw-weixin` 的 `ChannelPlugin` 是
**OpenClaw 生态的插件契约，不是微信的契约**。把 YuShan 塞进这个契约等于把 YuShan 的形状
交给 OpenClaw 决定 —— 与「最小核心、组件化」的定位冲突。可借鉴的是**协议与踩坑清单**，
不是它的插件接口。

### 2. iLink 协议事实（本需求真正的技术底座）

依据 `tmp/openclaw-weixin/docs/protocol_zh_CN.md`（690 行，逐端点）与
`tmp/pi-weixin-bridge/src/ilink/client.ts`（260 行，可运行的客户端）。

| 项 | 事实 | 指针 |
|---|---|---|
| 传输 | HTTPS + JSON，**没有 WebSocket**。普通接口 `POST`，二维码状态轮询 `GET` | `protocol_zh_CN.md:21-28` |
| 默认地址 | API `https://ilinkai.weixin.qq.com`，CDN `https://novac2c.cdn.weixin.qq.com/c2c`；登录后因 IDC 调度可能切换 base | `protocol_zh_CN.md:27-28` |
| 鉴权头 | `AuthorizationType: ilink_bot_token` + `Authorization: Bearer <bot_token>` + `X-WECHAT-UIN`（随机 uint32→十进制→base64） | `client.ts:22-44` |
| 请求体公共段 | `base_info.{channel_version, bot_agent}`；`channel_version` 与官方客户端保持一致（pi 用 `2.4.6`，openclaw 为 `2.4.8`） | `client.ts:46-51`、`config.ts:19` |
| **收消息** | `getUpdates` **长轮询**，默认 35s，服务端可下发 `longpolling_timeout_ms` 动态调整；游标 `get_updates_buf` 做增量同步 | `protocol_zh_CN.md:367`、`monitor.ts:19,230-233` |
| **发消息** | `sendMessage`，**一条请求只能带一个 item**（「文字 + 媒体」必须拆成两次请求） | `protocol_zh_CN.md:409`、`send.ts:190-197` |
| **回复必须带回 `context_token`** | 入站消息上的 `context_token` 原样带回，否则回复落不到会话 | `README.md:267` |
| 输入状态 | `getConfig` 拿 `typing_ticket`（缓存，24h TTL）→ `sendTyping`，status `1=TYPING` / `2=CANCEL` | `protocol_zh_CN.md:502,530` |
| 媒体 | `getUploadUrl` + CDN，**AES-128-ECB** 加解密；入站图片解密后转 base64 给模型 | `protocol_zh_CN.md:655-672`、`README.md:267` |
| 会话超时 | `ret/errcode -14` ⇒ 暂停该账号（openclaw 停 1h）+ 需重登 | `client.ts:69`、`session-guard.ts:6` |
| 登录 | 二维码 + 长轮询状态机：`wait/scaned/expired/need_verifycode/verify_code_blocked/scaned_but_redirect/confirmed`；成功后拿 `bot_token`+`ilink_bot_id`，可刷新最多 3 次 | `login.ts:57-141`、`login-qr.ts:495+` |
| 消息模型 | `WeixinMessage{seq,message_id,from_user_id,to_user_id,session_id,group_id,message_type,message_state,item_list,context_token,run_id}`；`item.type` 1=text 2=image 3=voice 4=file 5=video 11/12=tool_call；`message_type` 1=用户 2=Bot | `protocol_zh_CN.md:585-635` |
| 单条文本上限 | 声明 `textChunkLimit = 4000`，**切分由宿主负责**，插件不切 | `channel.ts:278` |
| Markdown | 微信支持有限：保留段落/代码块/列表/引用/H1-H4；**剥离** CJK 粗斜体、H5/H6、**图片整段删除**；切分须按字素簇（ZWJ/肤色/国旗不能被拆散） | `markdown-filter.ts:28-42`、`README.md:270` |

**面向使用的硬前置**：微信 App **8.0.70+** 且账号已开通 **ClawBot 插件**（官方灰度放量中，
`tmp/pi-weixin-bridge/README.md:28-31`）。这是一条**能力可用性风险**，不是实现问题。

### 3. 本仓现有的接缝（微信要复用的面）

| 接缝 | 现状 | 对本需求意味着 |
|---|---|---|
| **G4 先例** | ✅ 已闭环，**判据是「不在本仓内」** —— 入站由桥项目负责 | 微信可以直接沿用这条已成立的路径，**零核心改动** |
| `--json` 程序化入口 | 首行 `{"id":…,"type":"session"}`（**实测字段序 `id` 在前**）、逐行 `Envelope`、SIGTERM 收尾、退出码 `0/1/75` 三档 | 桥侧已有成熟消费方式（`argv.ts:34`、`translate.ts`） || `-p` / `--json` 消费循环 | `run_print_mode`（`apps/coding-agent/src/main.rs:2535`）、`run_json_mode`（`:2728`）→ `consume_events`（`:2786`）；`tokio::join!` 并发跑回合与消费 | 第三种消费者可以照此形状写 |
| 事件出口 | `EventSink`（`crates/ys-event/src/sink.rs:11`）：`try_emit`/`emit`/`begin_turn`；`ChannelSink` 包装成有界 mpsc（`apps/coding-agent/src/channel.rs:101,223`） | 已有「把事件翻译成外部协议」的既有实现 |
| 能力平面 | `ys-protocol`：`Request`（17 变体，`request.rs:14`）、`Outbound<V>`（`:149`）、`Boundary`、`Envelope`、`LifecyclePolicy`、`FollowUp` | 纯数据 + 零 tokio，**可被任何前端复用**；但 `Request` 是**人操作**的词汇（`/model`、`/compact`、`SetTheme`） |
| Agent 无状态 | ADR-0010：model / session / events **不进** agent，全部经 `AgentPorts` 每次传入 | 同进程多会话 = 每会话各自持有 `Session` + `AgentPorts`，**核心无需改** |
| 会话 | `Wiring`（`apps/coding-agent/src/wiring.rs:102/115/124/167`）；`JsonlSession` 落盘、截断自愈；id = `{秒}_{纳秒}` 字典序即时间序 | 微信会话 ↔ YuShan 会话需要一张映射表（谁持有？见 Q8） |
| 出站媒体 | `ToolResult.media` + `view_image`（`adapters/tools-basic/src/view_image.rs:217`） | 工具产出的图片**可以**发回微信，链路已存在 |
| 入站图片 | ❌ **没有路径**：`AgentInput` 只有 `Message`（`crates/ys-loop/src/input.rs:4`），理论上 `ContentBlock::Image` 可放，但**全仓没有任何代码从外部注入用户侧图片**；`docs/design-final/vision-input.md:27` 明确「用户输入侧不解析路径」 | 微信发图 ⇒ 先落盘 + 提示词里给路径，让模型自己 `view_image`（**零改动**）；要直接进视觉则需动 `crates/`（Q4） |
| 后台任务/通知 | `bg-notify`：`Boundary::Deferred` + `BackgroundTasks`（`adapters/tools-basic/src/background.rs:423`） | 「长任务每 30s 报进度」可复用这条注入链，不必新造 |

### 4. 桥侧已经踩过的坑（`--json` 作为**对外契约**的既有缺陷）

`../YuShan-lark-agent-bridge` 是现成的、真实的消费方，它的适配层暴露了两类问题 —— 微信桥会**重复踩**：

| # | 坑 | 证据 | 影响 |
|---|---|---|---|
| C1 | **`RoundUsage` 是「每轮增量」**，`RunFinished.usage` 是总量；照抄会**双计** | `translate.ts:20-30` | 桥侧必须知道这个语义差 |
| C2 | **`ModelTextDelta` 不能直接流式转发**：`ModelStreamDiscarded` 后会**重放整段**，转发即出现两份答案且无法撤回 | `translate.ts:23-30` | ⇒ 桥只能缓冲到终局再发。**「边生成边发」在现有协议下不可靠** |
| C3 | **退出码 `75` 语义歧义**：`Cancelled` 与 `NoOutput` 共用，只能靠 JSON 终局事件区分 | `adapter.ts:65`、`docs/design-final/headless-worker-contract.md` 退出码表 | 微信桥若只看退出码会误报 |
| C4 | 会话 id 必须**校验形状**再用（`^[0-9A-Za-z][0-9A-Za-z_-]*$`），且 `--` 终止符必须显式给 | `argv.ts:8,29-33` | 攻击面：prompt 里混入 `--resume` 会被当旗标 |

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| `reqwest` | iLink HTTPS 客户端 | `0.12`（`features=["json"]`） | 仓内已有：`adapters/model-openai-compatible`、`adapters/tools-web`、`apps/coding-agent`。⚠️ `tools-web/Cargo.toml:16-18` 明令**不得**引入第二套 TLS 栈，新 crate 沿用默认 native-tls |
| `serde` / `serde_json` | 协议类型 | workspace | —— |
| AES（媒体加解密） | iLink CDN | 未知 | 仓内**目前没有**任何加解密依赖；出站/入站图片才需要，纯文本通道可完全不引（Q9） |
| 二维码渲染 | 登录 | 未知 | 终端二维码：`qrcode-terminal`（Node）。Rust 侧需选 `qrcode` 之类；或先把二维码内容打印成 URL 让用户自己转（临时方案） |

---

## 约束

- **技术**
  - `ys-core` / `ys-event` / `ys-protocol` **零 tokio** —— 通道协议类型若落这三个 crate，必须是纯数据。
  - `ys-tui-coding` 不依赖 `ys-runtime`（编译器强制）。
  - **不做安全**：沙箱 / 权限 / 审批 / 多租户由上层解决，`ToolRegistry` 只按名查工具。微信是一个
    **默认对公网开放**的入口，这条边界在本需求里会被强烈挤压（见 Q5 / Q10）。
  - 每回合必须新建 `BoundarySource`（`Abort` 标记永久置位）。
  - 事件出口契约：`try_emit` 的 `Err` 仅表示消费者消失，**满时必须内部缓冲**；消费必须以
    **终局事件**为终止条件，不能等信道关闭。
- **性能**
  - 长轮询 35s/次，单账号 → 请求量可忽略；瓶颈在**回合时长**（数分钟）与**并发会话数**。
  - 微信单条 4000 字、且「一请求一 item」⇒ 长回答要切分、多段发送，**用户会看到多条消息**。
  - 常驻进程的代价：Node 基线 RSS 44.7 MB（`../YuShan-lark-agent-bridge/docs/arch/bridge-rust-rewrite/context.md:31`）；
    Rust 常驻应显著更低，但**这不是需求理由**，只是可行性依据。
- **演进**
  - `--json` 已被外部依赖（`headless-worker-contract` 的 I1–I11 不变量），**改它就是破坏契约**。
  - iLink 是**官方灰度能力**，无 SLA、协议无版本协商（只有 `channel_version` 数字），`-14` / 端点
    随时可能变。任何实现都要能「登录态失效 ⇒ 明确告警而不是静默失联」。
- **组织**
  - 单人维护；已有两个通道先例（飞书桥在仓外、`--json` 契约在仓内）⇒ **第三种形态的边际成本**
    才是决策依据。

---

## 需求范围

### 范围内（候选，待裁决）

- 在微信里收发文本消息，驱动 YuShan 跑一个回合
- 二维码登录 + 凭证落盘（`0o600`）+ `-14` 后明确失效
- 「正在输入」状态（避免数十秒无反馈）
- 长回答按微信限制切分（4000 字、字素簇边界、markdown 降级）
- 会话隔离 + 可恢复（重启后接着聊）
- `/` 命令的最小集（`/new`、`/stop`、`/status`）

### 范围外（明确不做）

- ❌ 把 `ChannelPlugin` / `channelRuntime` 那套 OpenClaw 宿主契约搬进本仓
- ❌ 在本仓内实现「多租户 / 权限 / 审批」—— 那是上层项目的事
- ❌ 群聊（`group_id` 字段存在但 openclaw 也只声明 `chatTypes:["direct"]`，`channel.ts:236-240`）
- ❌ 出站语音（需 silk 编码，`pi-weixin-bridge` 也未做）
- ❌ 动 `-p` / `--json` 的既有输出字节

### 关键场景

- **S1 最小成功路径**：手机扫码 → 微信里发「列一下当前目录」→ 收到结果
- **S2 长任务**：跑测试 3 分钟 → 期间有「正在输入」/进度 → 结束发结果（不能让用户以为卡死）
- **S3 长回答**：回答 8000 字 → 切成多条发送，代码块不被拦腰截断
- **S4 重启恢复**：桥重启 → 用户接着问，上下文还在
- **S5 登录失效**：`-14` 到来 → 日志与（若可达）微信侧提示「需重新登录」，而不是静默吞消息
- **S6 并发**：两个微信会话同时发消息 → 各自独立会话、不串上下文、不互相阻塞

### 三个候选形态（**供给侧，不做选择**）

| | A. 仓外桥（沿用 G4） | B. 仓内 `apps/` 新二进制 | C. 仓内 adapter crate |
|---|---|---|---|
| 形态 | 新仓库 `YuShan-weixin-bridge`（TS 或 Rust），spawn `ys-coding-agent --json` | 本仓 `apps/weixin-channel/`，**同进程**跑 runtime | 本仓 `adapters/channel-weixin/`，只出协议客户端与翻译层，app 仍由别人写 |
| 核心改动 | **零** | 新 app（不碰 `crates/`） | 新 adapter（若是纯协议，零 tokio ⇒ 可放较低层） |
| 优点 | 与 G4 完全同构；故障隔离（桥崩不影响 agent）；可独立发布 | 免进程往返；可用内部 `Boundary` 做中途 `/stop`；无 C1–C3 那类序列化损耗 | 可复用性强、边界最干净；避免把微信词汇灌进 `ys-protocol` |
| 缺点 | 无法中途停（只能 SIGTERM 整个回合）；每次消息一个进程冷启动；C1–C4 的坑全落在桥侧 | 一台机器只能有一个"自己的"微信 bot；常驻进程生命周期、日志、崩溃恢复都要自己写 | 谁会用它？目前只有 YuShan 一家 ⇒ **可能是有意的过度抽象**（`hooks-and-plugins` 同款问题） |
| 先例 | `../YuShan-lark-agent-bridge`（已运行） | `apps/coding-agent` | `adapters/tools-web` |

> ~~我的**倾向**（供反驳）：**先 A，把 B 作为 A 跑不动之后的升级**。~~ —— **已被 §5 取代**：
> 裁决为 **A′（本仓新 app + spawn）**，它取了 A 的「不改核心」与 B 的「进本仓」两边的小代价。
> 下表保留作为决策时的原始候选快照。

---

## 未澄清问题

> **Q1 / Q2 已裁决**（见 §5）；其余 **待用户确认**。每条附我的建议与理由，可以直接反驳。

### 块一：形态与落点（决定后面一切）

- [x] **Q1. 走 A / B / C 哪条路？** —— ✅ **已裁决（2026-11-30）：A′**，
      即「本仓内新增 `apps/weixin-channel/`，spawn `ys-coding-agent --json` 子进程」。
      既不是纯仓外桥（A），也不是进程内集成（B）。依据、否决理由与重开条件见 **§5 决策记录**。
- [x] **Q2. 桥用 Rust 还是 TypeScript？** —— ✅ **已裁决：Rust**（落在 A′ 的新 workspace 成员内）。
      理由：iLink 只 5 个端点，最重的活（回合 / 工具 / 会话 / skill）全在 `ys-coding-agent` 一侧；
      本仓已有 `reqwest` 0.12，不引第二套 TLS 栈（`adapters/tools-web/Cargo.toml:16-18` 的硬约束）。
      ⚠️ `../YuShan-lark-agent-bridge/docs/arch/bridge-rust-rewrite/adr-001` 判过「**不重写**飞书桥」，
      那条结论**不适用**于此处，差异：飞书桥是**已运行**的存量（重写=推倒重来），
      微信是**新建**（选语言没有沉没成本），且不需要飞书那套卡片/WS/官方 SDK。
- [x] **Q3. 微信协议类型放哪一层？** —— ✅ **已裁定：`apps/weixin-channel/src/ilink/proto.rs`**，
      **不进 `ys-protocol`**（那里是多产品共用的能力平面，微信是某一产品的通道）。出现第二个消费方再上提。
      见 `design.md` §3、`adr-weixin-channel.md` D3。

### 块二：微信侧能力边界

- [x] **Q4. 入站图片要不要进视觉？** —— ✅ **已裁定：v1 不做**。收图片只丢弃并回「暂不支持图片」。
      走视觉要落盘 + 提示词给路径（零改动），但那是 v2，需单独论证（会推翻 `vision-input.md:27`
      的「用户输入侧不解析路径」）。见 `design.md` §9。
- [x] **Q5. 谁能给这个 bot 发消息？** —— ✅ **已裁定：默认全拒**。
      `state.json` 无 `allowed_users` ⇒ 拒绝所有消息并提示如何配置；`from_user_id` 只进日志，
      **不回显给发送者**。与 `pi-weixin-bridge` 的「未配置 = 允许所有人 + full 权限」相反。
      见 `design.md` §8 D6、`adr-weixin-channel.md` D6。
- [x] **Q6. 输出形态做到哪一档？** —— ✅ **已裁定**：做 markdown 降级 + 4000 字素簇切分 + typing；
      **不做**工具调用进度（与 typing 收益重叠）、**不做**流式（C2 禁止）、**不做**卡片（微信没有）。
      见 `design.md` §3、§8 D5。
- [x] **Q7. 回合中控制**：—— ✅ **已裁定：只能整回合**。
      `SIGTERM` ⇒ 轮边界 `Cancelled` ⇒ 退出 75，桥回「已中断」，宽限 10s 再 `SIGKILL`。
      **这是 A′ 与 B 之间唯一实质性的能力差**，已列为重开条件之一。见 `design.md` §8 D8、§11.1。

### 块三：与 YuShan 语义的对齐

- [x] **Q8. 微信会话 ↔ YuShan 会话的映射粒度？** —— ✅ **已裁定：按 `from_user_id` 一对一，且默认续上一次会话**。
      **不用**参考实现的两段键（账号 + 微信会话）：单 bot token 下「账号」维度只有 1，两段键是纯冗余。
      映射表由 app 持有（`state.json`），session id 由子进程分配、桥从首行读回。
      粘性规则：`session_id` 非空且 jsonl 存在 ⇒ 带 `--resume <id>`；`/new` 或 `/reset` ⇒ 置空 ⇒ 新会话。
      见 `design.md` §1.2、§3、§8 D10。
- [x] **Q9. 「项目/工作目录」怎么定？** —— ✅ **已裁定：固定** `--workspace` 参数（默认 `cwd`）。
      v1 不做 `/cd`：微信里换目录的需求未验证，且 `/cd` 是提权面。见 `design.md` §9。
- [x] **Q10. 工具审批怎么办？** —— ✅ **已裁定：恒 `AutoApprove`**，沿用飞书桥结论。
      `ys-coding-agent` 侧已硬编码 `AutoApprove`（`main.rs:1092`），且 YuShan 无 sandbox CLI 面 ——
      在微信里做逐条确认只是**假审批**。见 `design.md` §8 D7、`adr-weixin-channel.md` D7。

### 块四：契约与风险

- [x] **Q11. C1–C3 三处 `--json` 契约缺陷，本次修还是各自绕？** —— ✅ **已裁定：各自绕**。
      C1 只认 `RunFinished.usage`；C2 缓冲 delta、见 `ModelStreamDiscarded` 清空；C3 读终局事件区分。
      结论写进 app README。真要修属另一个需求（会破坏 `headless-worker-contract` 的 I1–I11）。
      见 `design.md` §8 D5、`adr-weixin-channel.md` D5。
- [ ] **Q12. ClawBot 插件灰度**（**唯一未裁定项**）：确认你的微信账号**已开通**该插件吗？若没有，整个需求的
      验收会停在「登录不上」——建议先花 10 分钟验证这一点。
      **这条现在是唯一的「一票否决」**：形态已定，但协议拿不到就无从验收。
      设计与 ADR 不因此失效（形态与协议事实独立于灰度），但实现前应先验证。
      **怎么验（已查证）**：路径「我→设置→插件」；**iOS 与安卓均有**（安卓为使用者实机确认）。
      版本下限以本机微信更新可见的为准（社区资料提到 iOS 8.0.70+，安卓未核实）。
      列表里无该条目 ⇒ 未被放量，需求暂停。
      有则跑 `weixin-channel login` 扫码至 `confirmed` 拿 `bot_token` 即验通。
      另：每个 ClawBot **绑定一个微信用户、只能连一个 agent 实例**，已绑其他 agent 需先解绑。
      本机 `~/.pi-weixin-bridge` 不存在 ⇒ 从未配对过，无法从本地数据判定。
- [x] **Q13. 常驻形态**：—— ✅ **已裁定：不做 daemon**（systemd / launchd 属部署）。
      但做 `flock` 单实例锁 + 凭证可恢复，使外部 daemon 化成为可能。见 `design.md` §8 D9。

---

## 后续建议

1. **先做 Q12 的 10 分钟验证**（账号是否已开通 ClawBot）—— 形态已定，但协议拿不到就无从验收。
2. 形态已定（§5），下一步走 `arch-design`：出 `apps/weixin-channel/` 的模块划分、
   会话映射表形态、切分/降级算法、并发与串行化策略。
3. 可直接复用 `tmp/pi-weixin-bridge` 的 iLink 客户端作为**协议参考**（可运行，且已剥离
   OpenClaw 依赖），把它的踩坑清单（§4 的 C1–C4）当验收项。
4. **不初 `crates/`**（应为「不动 `crates/`」）：`docs/goals.md` 对 G4 的裁决是「入站由桥负责」，微信没有理由例外；
   A′ 保持这一点（新增 workspace 成员，不改任何现有 crate）。

---

## 5. 决策记录：形态选 A′（本仓新 app + spawn）

> 2026-11-30。用户提案的二选一：「crate 里写微信、`ys-coding-agent` 直接集成」vs
> 「新 app spawn `ys-coding-agent`」。裁决为**后者**，但入口从「仓外仓」改为「**本仓内新 workspace 成员**」
> —— 两边的代价它都取了小的一边。

### 5.1 决定性事实：`ys-coding-agent` 是 binary-only

`apps/coding-agent/` **没有 `lib.rs`**（`ls` 零命中）⇒ **任何 `crates/` 成员都不能依赖它**。
所以「crate 里写微信」的真实形态是：

```
crates/ys-channel-weixin/     只能装协议客户端（端点 + 类型 + 消息映射）
apps/coding-agent/src/main.rs  ← 驱动逻辑（登录态、会话映射、出站切分、并发、重启恢复）仍落这里
```

而 `main.rs` 已 **6919 行**。 ⇒ 对比「新 app」，对现有代码的改动量是 **零 vs 数千行**。

### 5.2 `app_loop::run` 不是可复用的运行器，是 UI driver

`apps/coding-agent/src/app_loop.rs:227` 的签名有 20 个参数，其中三个把它钉在 TUI 上：
`out_tx: mpsc::Sender<Outbound<CodingView>>`（`ys-tui-coding` 的类型）、
`request_rx: mpsc::Receiver<Request>`、`boundary_rx: mpsc::Receiver<Boundary>`。

右侧的真陈述：

| 候选复用单元 | 能否当 transport 无关的会话运行器 |
|---|---|
| `app_loop::run` | ❌ 绑定 `Outbound<CodingView>` + 双信道；它**就是** UI driver |
| `run_single_turn`（`main.rs:1713`） | ✅ 只需 `Agent` + `Wiring`，自建 `QueueBoundarySource`，不碰 TUI —— 但它是 main.rs 里的**私有**函数 |

⇒ 真要在进程内跑，**正确做法是先把 `Wiring` / `AgentFactory` / `run_single_turn` 抽成 lib**，
让第二个二进制复用 —— 那是重构 6919 行的活，不是「加一个 crate」。**这是本次否决 B 的主要理由**，
不是性能。

### 5.3 进程内多会话的额外成本（B 的真实坟）

| 障碍 | 证据 | 后果 |
|---|---|---|
| `AgentFactory.session` 是**单个** `SessionSlot` | `apps/coding-agent/src/assembly.rs:145`（`SessionSlot::new("")`） | N 个微信会话 ⇒ N 个 factory |
| `TodoStore::retarget` 会 **删掉旧路径** | `adapters/tools-todo/src/store.rs:277`（`remove_file(&old_path)`） | 共享一个 store 会让会话互删清单 |
| 每 factory 重扫 skills + 重建工具表 | `assembly.rs:186` `build(workspace)` | N 倍的启动开销与内存 |
| `state.json` 无锁（裸 `fs::write`） | `apps/coding-agent/src/state.rs:64` | 多进程也是 last-writer-wins（**A′ 同样存在**，见 §5.6） |
| `JsonlSession` 无文件锁 | `grep 'flock\|file_lock'` 全仓零命中 | ⇒ **桥必须独占会话 id 分配**，否则 append 互撕 |

A′ 下前三条由内核（进程隔离）天然解决；后两条**两个形态都有**，需要显式处理。

### 5.4 两形态逐项对比

| | B: crate + 集成进 `ys-coding-agent` | **A′: 新 app spawn `--json`** |
|---|---|---|
| 现有代码改动 | `main.rs` 加一套常驻循环（+ 抽 lib 的前置重构） | **零** |
| 契约 | 进程内直读 `AgentEvent`，**绕开 C1–C4 全部四个坑** | 走已冻结的 `headless-worker-contract`（I1–I11）；C1–C4 均需绕（修法已被飞书桥踩出：`translate.ts:20-30`） |
| `/stop` 中途打断 | `Boundary::Abort` 精确收手 | `SIGTERM` 整回合（退出码 75），桥侧 10s 宽限（`../YuShan-lark-agent-bridge/src/agent/yushan/adapter.ts:65`） |
| 故障隔离 | 微信循环 panic/挂死 = agent 一起死；bot token 与 TUI 会话同信任域 | 桥崩不影响 agent；agent 崩不影响登录态 |
| 重启代价 | 改一行 iLink 代码要重启整个 coding agent | 独立重启 |
| 定位 | `ys-coding-agent` 从「编码 agent」变成「多租户聊天守护进程」 | 各归各位 |
| 测试 | binary-only ⇒ 只能起子进程做集成测 | 与 `tests/headless_contract.rs`（732 行）同形 |

**最后一行是本次最重要的理由**：微信一旦进了 `ys-coding-agent`，下一个 Discord / Telegram / Slack
会提同样的要求，而本仓硬约束写着「最小核心」「不做安全」。`apps/weixin-channel` spawning `--json`
保住了边界：**agent 还是 agent，通道还是通道，中间是那份已冻结的契约**。

### 5.5 为何不选纯仓外桥（A）

与 G4（飞书）完全同构，边际成本近乎 0 —— 但它是**另一个仓库**，本需求的提问是
「作为**本仓**的一个 crate / 或新 app」。A′ 把新二进制放进本仓 workspace，
使它享受本仓的 `cargo clippy` / `par-test.sh` / 版本对齐，同时**仍然不改任何现有 crate**。

### 5.6 已知遗留风险（两个形态共有，不因选型消失）

1. **`state.json` 无锁**（`state.rs:64` 裸 `fs::write`）：并发写是 last-writer-wins。
   影响面小（只存 theme / 默认 model），但要知道。
2. **`JsonlSession` 无文件锁**：⇒ 桥 **必须独占** session id 分配，
   绝不让两个进程拿同一个 id。飞书桥的做法可照抄：把 `YUSHAN_SESSIONS_DIR` 设成
   per-profile（`adapter.ts:88`）。
3. ~~**唯一没测准的数**~~ ⇒ ✅ **已测（2026-11-30，`design.md` §5 / §11.2）**：
   从 `spawn` 到子进程分配会话 id，**p50 ≈ 1.1 s**（min 0.84 / max 3.4）；
   临时 HOME 只放 `auth.json` 时 **≈ 0.48 s**。方法：会话 id 的 `{secs}_{nanos}` 就是装配完成时刻
   （`wiring.rs:266`），而 `run_start` 落在装配之后故量不到。
   已**越过本节自己定的 500ms 重开阈值**，但不足以单独转 B（理由与完整数据见 `design.md` §5、§8 D1、§11.1）。
   另发现一条：`--json` 模式在启动期**同步**拉 `/v1/models`（`main.rs:2882-2891`，超时 5s），
   是抖动主因；TUI 走后台 `rt.spawn`。

### 5.7 重开（转回 B）的触发条件

- `/stop` **中途打断**成为刚需（用户不能接受「只能杀整回合」）
- 实测启动成本 > 500 ms 且逐消息可感知
- 出现「回合中必须流式回传」的真实需求（注意：**这需要先修 `ModelStreamDiscarded` 重放**，
  否则流出去的半句无法撕回，见 C2）

### 5.8 目标形态（交给 `arch-design` 细化）

```
apps/weixin-channel/          ← 新 workspace 成员，独立二进制
  ├─ ilink/                   ← 协议客户端（端点 / 类型 / 登录 / 长轮询）
  ├─ session/                 ← 微信会话 ↔ YuShan session id 映射（桥独占）
  ├─ render/                  ← markdown 降级 + 4000 字字素簇切分
  └─ spawn/                   ← ys-coding-agent --json [--resume id] -- <prompt>
```

先做**纯文本最小闭环**（S1 / S2 / S4），不碰图片、不碰群聊、不碰审批。
