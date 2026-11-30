# weixin-channel — 微信通道（架构设计）

> 日期：2026-11-30
> 输入：`context.md`（形态已裁决 A′）、`docs/design-final/headless-worker-contract.md`（`--json` as-built 契约）
> 决策记录：`adr-weixin-channel.md`
> 状态：**待评审**（`review.md` 未出）；Q12 一票否决项**用户未确认**

---

## 0. 一句话

在本仓新增 `apps/weixin-channel/` 独立二进制，用 iLink 长轮询收微信消息，每条消息 spawn 一个
`ys-coding-agent --json [--resume <id>] -- <prompt>` 子进程跑回合，把正文降级 + 切分后发回微信。

**不改 `crates/` 一行。**

---

## 1. 概述

### 1.1 范围

`context.md` §3 已列，此处只列**边界判据**而不是重复清单：

| 范围内 | 判据 |
|---|---|
| 文本入站 → 一个回合 → 文本出站 | 最小闭环，S1 |
| 二维码登录 + 凭证落盘 | 没有它整个需求不可用 |
| `-14` 明确失效 | 静默吞消息是**最差**的失败形态 |
| 「正在输入」 | S2 的唯一可用反馈通道（C2 禁了流式） |
| markdown 降级 + 4000 字切分 | 微信单条上限，**服务端不切** |
| 会话映射 + 重启恢复 | S4 |
| `/new` `/stop` `/status` | 三个命令各自对应一个无法用自然语言表达的意图 |

| 范围外 | 理由 |
|---|---|
| 群聊 | `group_id` 在两个参考实现里都**只存在于类型定义**，无路由逻辑 |
| 入站/出站媒体 | `getuploadurl` + CDN + AES 是一整条链路；v1 丢弃并提示 |
| 工具调用进度（`tool_call_*` item） | 与 `typing` 的收益重叠，v1 只做 typing |
| daemon / 开机自启 / 日志轮转 | 属部署，不属 runtime（Q13） |
| OpenClaw `ChannelPlugin` 宿主契约 | 那是 OpenClaw 生态契约，不是微信契约（`context.md` §1.1） |
| 动 `-p` / `--json` 既有输出字节 | 会破坏 `headless-worker-contract` 的 I1–I11 |

### 1.2 非目标（明确不做，含理由）

- **不做多通道抽象**。`context.md` 已判「只有 YuShan 一家 ⇒ 可能是有意的过度抽象」。本文档在
  §2 逐个回答「这个 trait 防的变化多大概率发生」，答不上来的砍掉。
- **不做进程内集成**。`apps/coding-agent` binary-only（无 `lib.rs`），进程内要重构 6919 行 `main.rs`
  （`context.md` §5.1–5.2）。
- **不做审批闭环**。`ys-coding-agent` 侧恒 `AutoApprove`（`apps/coding-agent/src/main.rs:1092`），
  微信侧做逐条确认只会是假审批 —— 沿用飞书桥结论（Q10）。

### 1.3 与 `context.md` 的关系

`context.md` 负责「为什么是 A′」与协议事实表，本文档**不重复**那两块，只负责「A′ 内部长什么样」。
§11 集中回答 `context.md` 遗留的 Q3–Q13。

---

## 2. 候选方案与对比

三个候选按三种设计哲学生成（最小复杂度 / 可扩展优先 / 健壮性优先），共同前提：A′ 形态、
Rust、不改 `crates/`、C1–C4 各自绕。

### 2.1 候选 A — 最小复杂度

7 个文件 ≈ 1380 行。单文件 `state.json`（凭证 + 每用户状态同一个 JSON），无 trait、
无 `lib.rs`，纯函数集中在 `render.rs` / `agent.rs`。事件解析与切分用 `#[cfg(test)]` 单测覆盖。

### 2.2 候选 B — 可扩展优先

16 个文件 ≈ 2100 行。留两个 trait：`Messenger`（出站）与 `TurnRunner`（跑回合），
后者为「将来换进程内执行」留缝。状态拆成 `account.json` + `chats/<sha8>.json` + `cursor.json`，
理由是「高频小写入不该为低频关键写入冒风险」。

### 2.3 候选 C — 健壮性优先

17 个文件 ≈ 3100 行。三套显式状态机（会话 5 态 / 子进程 5 态 / 登录 8 态），
`flock` 单实例锁，全局子进程信号量 + per-sender 队列双上限，正文缓冲 4MB 上限，`generation` 计数器
防「`/new` 撞上正在收尾的子进程」。

### 2.4 对比矩阵

| 维度 | A 最小复杂度 | B 可扩展优先 | C 健壮性优先 |
|---|---|---|---|
| 代码量 | **1380** | 2100 | 3100 |
| 状态文件数 | 1 | 3 | 4 |
| trait 数 | 0 | 2 | 0（但 5 个 enum） |
| `flock` 单实例 | ❌ `O_EXCL` + pid | ❌ | ✅ |
| 子进程并发上限 | ✅ Semaphore(3) | ✅ Semaphore(2) | ✅ Semaphore(min(4,cpus)) |
| 纯函数可测面 | 中（render + 事件解析） | **高**（`reduce` 独立纯函数） | 中 |
| `-14` 恢复 | 退出码 3 等人工 | 退出码 3 等人工 | 暂停 → 重登 → 恢复 |
| `/new` 与在跑回合冲突 | 未处理 | `generation` 校验 | `generation` 校验 |
| 会话回收 | 无 | Idle 72h | Idle 72h + LRU 2000 |
| 主要风险 | 崩溃残留、`/new` 撞车 | 抽象无消费者 | 状态机交互成 bug 温床 |

### 2.5 裁决：A 的骨架 + B 的 `reduce` + C 的四条硬约束

不选完整 A：它漏了三条「一定会踩」的东西 —— `flock` 单实例（两实例共用 state 目录会互撕状态文件）、
正文缓冲上限（模型失控时桥侧无界增长）、`/new` 与在跑回合的竞态（用户 `/new` 后收到旧回合的结果）。

不选完整 B：`Messenger` / `TurnRunner` 两个 trait 的唯一消费者是**测试**。B 自己在 §7 承认了这点
（「`Messenger` 防的变化：测试替身」）—— 但测试替身不需要 trait，`#[cfg(test)]` 下换 impl 即可，
或用端口级集成测（§12）。为一个测试替身引入 `async_trait` + 30 行 impl 不划算。

不选完整 C：三套状态机的交互面（`/new` 撞收尾、`-14` 撞第 3 段出站）是 bug 温床，而 C 自己说
「测试覆盖必须靠变异测试撑」。桥不是核心库，变异测试的成本落不到它身上。

**采纳的具体项**：

| 来源 | 项 | 落点 |
|---|---|---|
| A | 单文件 `state.json` | §8 |
| A | 不建 `lib.rs`，纯函数用 `#[cfg(test)]` | §3 |
| A | `run_turn` 返回终局而非 `Result`（失败也是终局） | §5 |
| B | `reduce()` 纯函数：行流 → `TurnOutcome` | §5、§6.4 |
| B | `split_for_weixin()` 纯函数 | §6.1 |
| C | `flock` 单实例锁 | §7.4 |
| C | per-sender 队列 + 全局信号量双上限 | §7.1 |
| C | 子进程必 `wait()`，`kill_on_drop` 兜底 | §7.3 |
| C | `generation` 防 `/new` 竞态 | §7.2 |
| C | 正文/单条消息/状态文件尺寸上限 | §7.5 |

---

## 3. 模块划分

**先决条件**：`Cargo.toml` 的 `members` 增一行 `"apps/weixin-channel"`。
这是本需求对**仓根**的唯一修改（不放 intra-workspace 依赖，只引第三方 crate）。

```
apps/weixin-channel/
├── Cargo.toml
├── README.md              ← 运维：登录、白名单、`--json` 契约绕法
└── src/
    ├── main.rs            ← 子命令 login / run / status；装配；信号
    ├── config.rs          ← 常量 + 环境变量覆盖
    ├── ilink/
    │   ├── mod.rs         ← `IlinkClient`：4 个端点 + 鉴权头
    │   ├── proto.rs       ← 协议类型（纯 serde，无逻辑）
    │   ├── login.rs       ← 二维码 8 态机
    │   └── poll.rs        ← 长轮询循环 + 游标 + 退避
    ├── turn/
    │   ├── mod.rs         ← `run_turn`：spawn + 读流 + 收尾
    │   ├── argv.rs        ← argv 拼装 + id 形状校验（C4）
    │   └── reduce.rs      ← 纯函数：行流 → `TurnOutcome`（C1/C2/C3）
    ├── render.rs          ← 纯函数：markdown 降级 + 切分
    ├── state.rs           ← `State`：单文件 JSON + 原子写 + `flock`
    ├── bridge.rs          ← 主循环、队列、typing、命令、出站
    └── outbound.rs        ← `send_text` 分段串行发送
```

| 模块 | 职责 | 行数 |
|---|---|---|
| `main.rs` | 参数解析、`login`/`run`/`status` 分派、信号、装配 | 130 |
| `config.rs` | 常量（base、`channel_version`、4000、TTL）+ env | 80 |
| `ilink/proto.rs` | `WeixinMessage` / `Item` / 各 `*_item` / `BaseInfo` / 请求响应体 | 200 |
| `ilink/mod.rs` | 鉴权头、4 端点、`-14` 归一为 `IlinkError::Expired` | 240 |
| `ilink/login.rs` | 8 态机 + `redirect_host` 换 base + 刷新 ≤3 次 | 190 |
| `ilink/poll.rs` | 长轮询、游标推进、`longpolling_timeout_ms` 采纳、退避 | 150 |
| `turn/argv.rs` | argv 拼装 + 校验 | 60 |
| `turn/reduce.rs` | **纯函数**归约 | 150 |
| `turn/mod.rs` | spawn / 逐行读 / SIGTERM 宽限 / reap | 190 |
| `render.rs` | **纯函数**降级 + 切分 | 230 |
| `state.rs` | 原子写 + 权限 + `flock` + 损坏隔离 | 180 |
| `bridge.rs` | 主循环、per-sender 队列、typing、命令 | 260 |
| `outbound.rs` | 分段串行发送 + 单段重试 | 110 |
| | **合计** | **≈2170** |

新增依赖：**无新下载**。`unicode-segmentation`（1.13.3）与 `libc`（0.2.189）都已在
`Cargo.lock` 且被工作区依赖树命中（前者经 `ratatui`/`crossterm`，后者经 `reqwest`），
但在 `apps/weixin-channel` 里是**新增的两个直接依赖**。

**不引 `qrcode`**：`get_bot_qrcode` 返回的 `qrcode_img_content` 是 URL
（形如 `https://ilinkai.weixin.qq.com/ilink/q/<id>`），打印 URL 已可用 —— 在浏览器打开即是可扫的二维码页。
`qrcode-terminal` 渲染是增强不是必需：openclaw 的 `displayQRCode` 在渲染失败时**就是**只打印 URL
（`tmp/openclaw-weixin/src/auth/login-qr.ts:278-288`）。

**不加 `rand`**：`X-WECHAT-UIN` 的随机源用 `std::collections::hash_map::RandomState`。

---

## 4. 关键数据流

```
┌─ 串行：单飞长轮询（游标有状态，绝不并发）──────────────────┐
│ getupdates(buf, tmo) → { msgs?, buf', longpolling_timeout_ms? } │
└────────────────────────┬───────────────────────────────────┘
                         │ 逐条（拉取与执行解耦）
                         ▼
          ┌──────────────────────────────────┐
          │ 1. message_type == 1 ?           │  ← 只处理 USER，忽略自己（BOT）
          │ 1b. group_id 为空 ?              │  ← 群聊排除；群内他人发言 type 也为 1
          │ 2. message_id 不在去重环 ?       │  ← 环形缓冲 512
          │ 3. from_user_id 在白名单 ?       │  ← 否 ⇒ 拒绝并提示配置
          │ 4. item.type == 1 → text         │  ← 非文本丢弃并提示
          │ 5. 刷新 context_token → State    │
          └──────────┬───────────────────────┘
                     │
        ┌────────────┴────────────┐
   以 '/' 开头                普通文本
   （直回，不入队）                │
        │                        ▼
        │            ┌────────────────────────────┐
        │            │ per-sender 串行队列         │  ← key = from_user_id
        │            │ 深度 ≤ 4，等待 ≤ 180s      │
        │            └────────────┬───────────────┘
        │                         ▼
        │            ┌────────────────────────────┐
        │            │ 全局 Semaphore(N) 取许可    │  ← 默认 min(4, cpus)
        │            │ 取不到 ⇒ 排队，不 spawn     │
        │            └────────────┬───────────────┘
        │                         ▼
        │       ┌─────────────────────────────────────────┐
        │       │ spawn ys-coding-agent                    │
        │       │   --json [--resume id] -- <prompt>       │
        │       │                                          │
        │       │ 并发 A：stdout 逐行 → reduce()           │
        │       │   ModelTextDelta      → 累积（C2）        │
        │       │   ModelStreamDiscarded → 清空（C2）       │
        │       │   RunFinished.usage    → 唯一用量（C1）   │
        │       │   RunFailed            → 终局             │
        │       │ 并发 B：typing 心跳，每 25s，上限 150s    │
        │       └────────────────────┬────────────────────┘
        │                            ▼
        │              进程退出 + 最后一个终局事件
        │                    ↓
        │              停心跳（status=2）
        │                    ↓
        │              render：降级 → 切分（≤4000）
        │                    ↓
        │       串行逐段 sendmessage（同 context_token，段间 80ms）
        ▼
   结果合并发回
```

**串行点**：长轮询循环本身、同一 sender 的回合、同一回复的分段发送（乱序会被微信拼接成乱码）。
**并发点**：不同 sender 的回合、typing 心跳与读流、长轮询与所有回合。

---

## 5. 核心接口

```rust
// ── turn/reduce.rs：纯函数，无 IO ──
/// 行流 → 回合结论。C1/C2/C3 三条契约缺陷全部在这里被测死。
pub fn reduce<'a>(lines: impl Iterator<Item = &'a str>) -> TurnOutcome;

pub struct TurnOutcome {
    pub session: Option<String>,   // 首行 `{"id":…,"type":"session"}`（按 key 取，不依赖字段顺序）
    pub text: String,              // 降级前的原始 markdown
    pub stop: Stop,
    pub usage: Option<Usage>,
    pub rounds: u32,
    pub parse_errors: u32,
    pub gen: u64,                  // 回显请求时的 generation，供 bridge 比对（§7.2）
}

pub enum Stop {
    Completed, MaxRounds, Truncated,
    Cancelled, NoOutput,                       // ← 二者共用退出码 75
    Failed(String),                            // ← RunFailed
    Crashed(Option<i32>),                      // ← 无终局事件
}

// ── turn/mod.rs ──
/// 跑一个回合。不返回 Result：失败也是一种终局（`Stop::Failed` / `Stop::Crashed`）。
/// `gen` 原样回显到 `TurnOutcome.gen`；bridge 据此丢弃 `/new` 之前发起的回合结果。
pub async fn run_turn(req: TurnRequest, gen: u64, cancel: watch::Receiver<bool>) -> TurnOutcome;

// ── render.rs：纯函数 ──
/// markdown 降级为微信可读文本（§6.2）。
pub fn degrade(md: &str) -> String;
/// 切分为 ≤limit 字素的段，代码围栏跨段闭合重开（§6.1）。
pub fn split_for_weixin(text: &str, limit: usize) -> Vec<String>;

// ── state.rs ──
impl State {
    /// 持 `flock` 独占；失败 ⇒ 已有实例在跑。
    pub fn open(dir: &Path) -> Result<State, StateError>;
    pub fn upsert(&mut self, uid: &str, f: impl FnOnce(&mut UserState));
    /// 250ms 合并后调用；原子写 0600。
    pub fn flush(&self) -> io::Result<()>;
}

// ── ilink/mod.rs ──
impl IlinkClient {
    pub async fn get_updates(&self, buf: &str, tmo: Duration) -> Result<Updates, IlinkError>;
    pub async fn send_text(&self, to: &str, text: &str, ctx: &str) -> Result<(), IlinkError>;
    pub async fn typing(&self, uid: &str, ctx: &str, on: bool) -> Result<(), IlinkError>;
}
```

`reduce` 与 `render` 是**零 IO 纯函数** —— 这是本设计最值钱的 380 行，四个契约坑与切分边角
全部可以用表驱动单测钉死，不需要起进程、不需要 mock HTTP。

---

## 6. 关键算法

### 6.1 切分（`split_for_weixin`）

微信单条上限 4000 字，**切分由桥负责**（参考实现 `textChunkLimit = 4000`，插件不切）。

算法（两阶段）：

1. **段落装箱**：按 `\n{2,}` 切成块，贪心装进当前段直到加下一块会超限。
2. **单块超限 → 字素簇硬切**：用 `unicode_segmentation::UnicodeSegmentation::graphemes(true)`。
   **必须按字素簇**：ZWJ 序列（👨‍👩‍👧）、肤色修饰（👍🏽）、国旗（🇨🇳）被按 `char` 切开会变成散字符。
3. **代码围栏延续**：切点落在围栏内时，段尾补 ``` 闭合、下段头重开同一语言标记。
   否则用户会看到「代码块拦腰截断 + 后续全是裸文本」（S3 的验收项）。

**不切在**：围栏内的行中间（优先在完整的行边界切）、行内代码中间。

### 6.2 markdown 降级（`degrade`）

微信保留段落 / 代码块 / 列表 / 引用 / H1–H4，其余按下面处理：

| 输入 | 处理 |
|---|---|
| `**粗体**` / `*斜体*`（**CJK 紧邻**） | **剥离标记，保留文字** —— CJK 粗斜体在微信里常渲染成字面 `**` |
| `**bold**`（拉丁文） | 保留（微信支持） |
| `##### H5` / `###### H6` | 降为纯文本行（微信只到 H4） |
| `![alt](url)` | **整段删除**（出站图片不发，留链接反而是噪声） |
| `[text](url)` | `text (url)` —— 微信不渲染 markdown 链接 |
| `---` 分隔线 | 保留（无害） |
| 表格 | 原样保留（微信客户端能显示 ASCII 表格，降级反而更差） |

**实现方式**：行级状态机，跟踪「是否在围栏内」——围栏内的内容**一律不降级**（代码里的 `**` 是真语法）。

### 6.3 typing 心跳

`getconfig` 取 `typing_ticket`（缓存 50 分钟，`ticket_ts` 落盘），`sendtyping` 发状态。

| 项 | 取值 | 理由 |
|---|---|---|
| 首次 | 回合开始前立即发 `status=1` | S2：用户马上看到反馈 |
| 心跳间隔 | 25s | 与长轮询 35s 错开，避免扎堆 |
| 硬上限 | 150s 后不再续发 | 防「永远输入中」——服务端无显式 TTL，参考实现也未找到 |
| 收尾 | `finally` 里发 `status=2` | 失败也要停 |
| 计数归属 | **按进程（一次 `spawn`）算，追问回合不重置** | 见下 |
| 取 ticket 失败 | 静默降级为「不打字」 | 不影响回合正确性 |

**追问不重置的理由**：`--json` 一次调用可能跑多个追问回合（§13.1 第 6 条）。若追问时重置，
一个长任务的 typing 可无限延长 —— 而用户看到的是同一个「输入中」。上限的语义应是
「同一次回复里最多显示 150s 输入中」，与内部跑了几个回合无关。

**为什么不用流式正文**：C2 —— `ModelStreamDiscarded` 之后模型会**从头重发**整段，已发出的半句
无法撤回，用户会看到两份答案。这条已被仓内验证：`-p` 模式的 `PrintBuffer` 就是攒到终局才写
（`apps/coding-agent/src/main.rs:484-500`），桥侧照搬同一语义。

### 6.4 事件归约（`reduce`）

这是 C1–C3 的落点，逐条对照：

| 契约缺陷 | 现象 | 落点 |
|---|---|---|
| **C1** | `RoundUsage` 是**单轮增量**，`RunFinished.usage` 是**回合累计**（`crates/ys-loop/src/basic.rs:696-704` 先 `emit RoundUsage` 再 `total_usage = total_usage + response.usage`）。两者相加 = 双计 | **只认 `RunFinished.usage`**，`RoundUsage` 仅用于「本轮有活动」计数 |
| **C2** | `ModelStreamDiscarded` 后模型从头重发（`basic.rs:631-645`） | `ModelTextDelta` → 累积；见 `ModelStreamDiscarded` → **清空缓冲** |
| **C3** | 退出码 75 同时代表 `Cancelled` 与 `NoOutput`（`main.rs:2286-2296`） | **必须**读终局事件区分；退出码只作交叉校验 |

**C3 的完整判定表**（三者交叉，任何单独一条都不足）：

| 终局事件 | 退出码 | 结论 | 回给用户 |
|---|---|---|---|
| `RunFinished{Completed}` | 0 | 正常 | 正文 |
| `RunFinished{MaxRounds}` | 0 | 预算到点，有部分正文 | 正文 + 「（轮数到点）」。**不重试** —— 重试会再撞同一个上限 |
| `RunFinished{Truncated}` | 0 | 截断，有部分正文 | 正文 + 「（输出被截断，可说「继续」）」 |
| `RunFinished{Cancelled}` | 75 | `/stop` 或预算墙钟 | 「已中断，可重发」+ 部分正文（若有） |
| `RunFinished{NoOutput}` | 75 | 无正文 | 「本轮没有产出」 |
| `RunFailed{error}` | 1 | provider 故障 | 「本轮失败：<error 首行>」。**不重试** |
| **无终局事件** | 任意 | 崩溃/被强杀 | 「执行器异常退出（code）」 |

**多终局事件**：`--json` 一次调用**可能产出多个** `RunFinished`。判据链：
`run_json_mode` 每回合跑完一次 `consume_events`（遇到 terminal 就返回），`advance_after_turn`
决定是否 `Push` 下一回合（`apps/coding-agent/src/main.rs:2236-2270`）。所以桥的边界**不是**
「首个终局事件」，而是**「进程退出 + 最后一个终局事件」**。

**正文怎么拼接**：不能简单累加所有 delta —— 追问回合的输入是清单文本，模型会重新组织回答，
累加会得到「两版正文」。做法：按 `Envelope.turn` 分组累积，**只取最后一个 turn 的正文**；
中间回合的正文只用于日志。用量则**全部相加**（`RunFinished.usage` 已经是回合累计，跨回合才需相加）。

默认单回合：`follow_up_on_commit` 默认关（`config.rs:375-392`），且桥的工作目录无 `.yushan/todo`
清单 ⇒ `FollowUp::Stop(NoPlan)`（`turn_advance.rs:48-63`）。二者不足以当保证 ——
桥**额外显式设** `YUSHAN_FOLLOW_UP_ON_COMMIT=0`（§7.6），仍按多终局事件设计。

### 6.5 argv 拼装（C4）

```rust
// 不变量，逐条对应已核实的解析行为
ys-coding-agent --json [--resume <id>] -- <prompt>
//               ^^^^^^ 必须首 token（parse_args 首位判模式）
//                               ^^ 必须显式给（split_leading_flags 遇首个非 flag 即停）
```

| 校验 | 违反后果 | 做法 |
|---|---|---|
| `--json` 首 token | 落到 TUI 模式 | 常量拼接，不接受外部注入 |
| `--` 显式给 | prompt 恰为 `--stats` 会被吞 | 恒给 |
| id 形状 `^[0-9A-Za-z][0-9A-Za-z_-]*$` | 以 `-` 开头会被当旗标 | 从子进程首行读回，落盘前校验 |
| `--resume` 后必须有值 | 裸 `--resume` ⇒ 交互式选择器，非 TTY 下失败 | 有 id 才加两者 |
| prompt 单 argv token | 多 token 会被当旗标/多余参数 | 整个 prompt 作为**一个** `OsString` |
| 不能用 `--resume=<id>` | 已移除，报错退出 | 只用空格形态 |

**`--resume` 找不到 id**：`sessions::resolve` 先试 `dir/{id}.jsonl` 再试字面路径，皆非文件 ⇒
`Err("找不到会话：{id}")` ⇒ `exit_with_debug(1)`（`apps/coding-agent/src/sessions.rs:79-88`）。
**桥必须自己兜住**：`--resume` 前先检查 `<sessions_dir>/<id>.jsonl` 存在，不存在则丢弃该 id
按新会话跑。否则用户手删会话文件后，每条消息都会 exit 1。

### 6.6 登录状态机

`get_bot_qrcode?bot_type=3` 拿 `{qrcode, qrcode_img_content}`，然后长轮询
`get_qrcode_status?qrcode=<id>`。八个状态，**客户端超时一律按 `wait` 继续**（不计入刷新次数）：

| 状态 | 动作 |
|---|---|
| `wait` | 继续轮询 |
| `scaned` | 已扫未确认；**丢弃已存数字**（用户可能换了手机） |
| `confirmed` | 成功，收 `bot_token` + `ilink_bot_id` 落盘 |
| `expired` | 刷新二维码，`refresh_count += 1` |
| `scaned_but_redirect` | 用响应的 `redirect_host` 把轮询 base 换成 `https://<redirect_host>`（IDC 调度） |
| `need_verifycode` | 让用户输数字，**下次轮询带 `verify_code`** |
| `verify_code_blocked` | 刷新二维码，`refresh_count += 1` |
| `binded_redirect` | 已绑定，**不再发凭据**，视为成功但无新 token |

**`refresh_count > 3` ⇒ 终止并报错**（不无限重试）。

以响应里的 `qrcode` 为准（`expired` 后会带新的）。`verify_code` 只在 `need_verifycode` 之后的下一次
轮询带一次；见 `scaned` / `expired` 即清空。

`confirmed` 之后再无 `qrcode` 可用 ⇒ 轮询循环以 `confirmed` / `binded_redirect` / 超时 / 刷新超限四条路径退出。

### 6.7 `-14` 处理

**`-14` 是 body 业务码，不是 HTTP 状态**：判 `ret == -14 || errcode == -14`。
HTTP 401/403 是另一类（`AuthError`），走不同分支。

处理序列（S5）：

1. `IlinkClient` 把 `-14` 归一为 `IlinkError::Expired`，向上冒泡。
2. 停长轮询（不继续打服务端）。
3. **不静默**：stderr + 日志明确「登录已失效，需重新执行 `weixin-channel login`」。
4. 用**已有 `context_token`** 给最近活跃的会话发一条提示（可能也失败，失败即放弃）。
5. 退出码 **3**（区别于 1/75），等人工重登。**不自动重登** —— 二维码必须人扫。

**不重放丢的消息**：游标已在内存推进，重启从 `""` 起；重叠由 `message_id` 去重环兜住。

---

## 7. 并发、串行化与生命周期

### 7.1 三个上限

| 上限 | 值 | 超出行为 |
|---|---|---|
| per-sender 队列深度 | 4 | 立即回「上一条还在跑，请稍等」并丢弃新消息 |
| per-sender 排队等待 | 180s | 出队时已超时 ⇒ 回「等太久了，已丢弃」 |
| 全局子进程并发 | `min(4, cpus)` | 排队（不 spawn、不占进程），typing 心跳照跑 |
| 去重环 | 512 条 `message_id` | 覆盖最旧 |

### 7.2 同一 sender 连发两条

**排队，不合并**。合并会篡改意图（「改一下刚才那句」会变成两次输入拼接）。
第一条在跑时第二条入队，立刻给第二条回一句「已排队（第 N 位）」—— 只发一次，不重复。

**`/new` 与在跑回合的竞态**：`UserState.generation: u64`，`/new` 时 `generation += 1` 并清
`session_id`。回合收尾提交结果前校验 `generation` 未变，变了则**丢弃出站**（用户已经不要了）。
这比 C 的完整状态机轻，但覆盖了唯一的真实竞态。

### 7.3 子进程生命周期

```
Spawn → Streaming → (RunFinished|RunFailed)* → Waiting(退出) → Reaped
           │
           └─ SIGTERM(t) → Graceful → 10s → SIGKILL → 2s → Reaped
```

- **必 `wait()`**：`tokio::process::Child` 不 drop 即不回收会产生僵尸。`kill_on_drop(true)` 兜底。
- **`SIGTERM` 语义**：agent 不硬杀，等价预算到点，回合在轮边界以 `Cancelled` 收场后自退 75。
  宽限 **10s**（照抄飞书桥 `adapter.ts:65`：早杀会留半写会话文件）。
- **读 stdout 用 `BufReader::read_until(b'\n')`**：按字节切行、只在完整行上 `from_utf8`。
  TCP/pipe 分片可能切在多字节字符中间，`String` 级 `lines()` 会损坏 UTF-8。
- **不用 `--stats`**（那是 stderr 统计，桥不需要）。
- **stderr 必须处理**：不读会因管道缓冲写满而**死锁**子进程。转发到桥的日志（截断尾部保留 2KB）。

### 7.4 单实例锁

`<state>/instance.lock` 用 `flock(LOCK_EX | LOCK_NB)`，失败则打印已有 pid 后退出 1。

**为什么不用 `O_EXCL` + pid 文件**（候选 A 的做法）：崩溃残留的 pid 文件会永久阻塞启动，
而「pid 是否存活」的判定有 PID 复用问题。`flock` 随进程退出自动释放，无需判存活。

### 7.5 尺寸上限（长跑健壮性）

| 对象 | 上限 | 超出 |
|---|---|---|
| 单回合正文缓冲 | 4 MB | 截断并标注「（输出过长已截断）」 |
| 单条入站消息文本 | 256 KB | 丢弃并提示 |
| `state.json` | 1 MB | 拒绝写入并告警（不应触及；用户数上限 2000） |
| 单次 `sendmessage` | 4000 字素 | 由切分保证 |

### 7.6 子进程启动契约

A′ 里桥与 agent 的唯一接触面就是一次 `spawn`。四件事必须钉死：

**可执行文件定位**（三档，依次尝试）：

1. `YUSHAN_CODING_AGENT_BIN`（绝对路径；部署与测试用）
2. 与桥自身可执行文件**同目录**的 `ys-coding-agent`（`std::env::current_exe()` 的父目录）——
   同一 `cargo build` 下两个二进制总在同一目录，这是最可靠的默认
3. `PATH` 查找

**三档定位全失败 ⇒ 启动期即报错退出**，不等第一条消息才发现。

**启动前的四项自检**（**桥自己做**，不靠子进程回报）：`--` 终止符在、`--resume` 的参数形态对、
prompt 非空、model 已选。理由：子进程在**启动期**失败时 **stdout 完全为空**、只往 stderr 写一行、
退 1（实测，见 §12.2）。把这种错报成「执行器异常退出」会把真正的错因（在 stderr 里）藏起来。

**`--resume` 的前置条件**：`<sessions_dir>/<id>.jsonl` 必须**已存在**（`sessions.rs:79-89`
的 `resolve` 只查文件、不建文件）。不满足则**丢掉 id 按新会话跑**，不要交给子进程去撞错。

**仅 Unix 的两处**：`flock`（§7.4）与 `SIGTERM` 宽限（§7.3）都是 Unix 语义；
Windows 对应 `LockFileEx` / `TerminateProcess`，待需要时实现（本仓无 CI，编不过不会被拦住）。

**`cwd` = 工作目录**（`--workspace`，默认桥自启的 `cwd`）。agent 的工具相对路径、skills 扫描根的
项目级那一条（`<cwd>/.yushan/skills`）全从这里来。

**必须显式设置的 env**（不靠继承）：

| 变量 | 值 | 理由 |
|---|---|---|
| `YUSHAN_SESSIONS_DIR` | `<state>/sessions` | §8：独占会话目录（`JsonlSession` 无文件锁） |
| `YUSHAN_DEBUG` | `0` | 结构化日志**默认开**（未设置或空串即开）；不关会让 stderr 被淹没 |
| `YUSHAN_FOLLOW_UP_ON_COMMIT` | `0` | 钉死单回合语义（§6.4 的多终局事件）。env 优先于 `config.json` |

**必须透传的 env**（用户给桥什么，子进程就拿什么）：`YUSHAN_API_BASE` / `YUSHAN_API_KEY` /
`YUSHAN_MODEL` / `YUSHAN_REASONING_EFFORT` / `YUSHAN_MAIN_THINKING` 以及搜索后端 key。

**不看两个参数**：`--stats`（stderr 统计，桥不需要）、`--debug`（已被 `YUSHAN_DEBUG` 覆盖且后者优先）。

---

## 8. 状态与持久化

目录默认 `~/.yushan/weixin/`（`0700`），`--state-dir` 可覆盖，`YUSHAN_WEIXIN_DIR` 环境变量优先。

**单文件** `state.json`（`0600`）：

```json
{
  "base_url": "https://ilinkai.weixin.qq.com",
  "bot_token": "…",
  "ilink_bot_id": "…",
  "ilink_user_id": "…",
  "logged_in_at": 1760000000,
  "users": {
    "<from_user_id>": {
      "session_id": "1794403057_979860000",
      "context_token": "…",
      "typing_ticket": "…",
      "ticket_ts": 1760000000,
      "generation": 0,
      "updated_at": 1760000000
    }
  }
}
```

**为什么单文件而非拆三个**（驳候选 B）：B 的理由是「高频小写不该为低频关键写冒风险」，
但本设计用 **250ms 合并写**——高频写已经被合并成每 250ms 一次全量写，拆分不再降低风险，
只增加「三份文件不一致」的新风险。`state.json` 稳态 < 100 KB，全量写代价可忽略。

| 项 | 存 | 不存 | 理由 |
|---|---|---|---|
| 凭证 | ✅ `state.json` | | 重启免重登 |
| `context_token` | ✅ | | 重启后可主动推送；每条入站刷新 |
| `typing_ticket` | ✅ + `ticket_ts` | | 50 分钟 TTL，重取要一次 `getconfig` |
| `session_id` | ✅ | | S4 重启续上下文 |
| `get_updates_buf` | | ❌ **只存内存** | 短生命周期游标，重启后旧值会重放历史消息 |

**写入语义**：

- 原子写 = `open(tmp, O_CREAT|O_EXCL, 0600)` → 写满循环 → `sync_all` → `rename` → fsync 父目录。
  **不做「先写再 `set_permissions`」**：那有权限窗口期。
- 合并写：`context_token` / `session_id` 变更后 250ms 触发一次；退出前 `flush`。
- 损坏隔离：JSON 解析失败 ⇒ 改名 `state.json.corrupt-<ts>` + 全量重建（**保留**旧文件供人工检查）。
  直接覆盖会让「凭证没了」变成不可恢复。
- 崩溃语义：最坏丢 250ms 窗口（≤1 条 `context_token` 刷新）⇒ 丢一条回复的投递能力，
  下一条入站消息立刻刷新。

**`YUSHAN_SESSIONS_DIR` 必须独占**：设为 `<state>/sessions`。理由：`JsonlSession` 无文件锁
（全仓 `flock` 零命中，`context.md` §5.6 第 2 条），两个进程拿同一个 id 会互撕 append。
独占目录 + 同 sender 串行 + id 不复用 ⇒ 结构上不可能并发写同一文件。

**session id 由子进程分配，桥只读回**：不自行构造（避免猜形状），从首行
（形如 `{"id":"1796018816_440072000","type":"session"}`）读回并校验形状后落盘。

⚠️ **按 key 取，不按字节顺序匹配**：实测首行字段序是 `id` 在前（`json!` 宏按字母序），
而 `headless-worker-contract.md:13` 与 `apps/coding-agent/README.md:289` 写的是 `type` 在前。
语义一致，但任何依赖字段顺序的解析都会错。

首行缺失（内存会话）⇒ 记 warning，本回合结果照发但**不绑定 id**（下回合开新会话）。

---

## 9. 失败与恢复

| 情形 | 处理 | 重试 |
|---|---|---|
| 正常 | 发正文 | — |
| `RunFailed` / 退出 1 | 回「本轮失败：<error 首行>」 | ❌ provider 故障，同 prompt 多半同错 |
| `Cancelled` / 退出 75 | 回「已中断」+ 部分正文 | ❌ 用户主动 |
| `NoOutput` / 退出 75 | 回「本轮没有产出」 | ❌ 允许用户手动重发 |
| 崩溃（无终局事件） | 回「执行器异常退出（code）」；**不丢 session id**（已落盘部分仍有效） | ❌ |
| **启动期就失败**（argv 拼错、`--resume` 不命中、未选 model） | stdout **完全为空**、无任何 JSON（实测：仅 stderr 一行、退 1）⇒ 必须在 `spawn` 前自己验完 §6.5 的四条，不能指望子进程回报 | ❌ |
| `--resume` 文件不存在 | 丢弃 id，按新会话跑（§6.5） | 自动 |
| stdout 行非法 JSON | 跳过并计数；终局缺失 ⇒ 按崩溃处理；告警带 stderr 尾部 | — |
| `getupdates` 网络/5xx | 退避 3s，连续 ≥5 次 → 30s；游标不变（去重环兜住重叠） | ✅ |
| `sendmessage` 单段失败 | 复用同一 `client_id` 重试 2 次（服务端按它幂等，1s/3s） | ✅ 2 次 |
| `sendmessage` 全失败 | 该段标 `undelivered`，下条回复前补一句「上文有 N 段未送达」 | ❌ |
| `-14` | §6.7，退出码 3 | ❌ 需人扫 |
| `state.json` 写失败 | 告警不 panic；连续 3 次 ⇒ 停止写盘（内存继续），`/status` 报 DEGRADED | — |
| `SIGTERM` 到桥 | 停轮询 → 子进程 `SIGTERM` → 等 10s → `SIGKILL` → `flush` → 退出 0 | — |

---

## 10. 安全边界

**这是本需求的信任边界所在**，A′ 下更关键：`ys-coding-agent` 侧恒 `AutoApprove`
（`apps/coding-agent/src/main.rs:1092`），桥不能指望它兜底。

**默认全拒**：`state.json` 无 `allowed_users`（或为空）⇒ **拒绝所有消息**，回一条
「本 bot 未配置白名单，请在 `state.json` 的 `allowed_users` 加入你的 `from_user_id`」。
`from_user_id` 打日志（方便自查），但**不回显给发送者**（不给攻击者确认通道）。

**拒绝提示必须给出路**（否则安全默认就是死锁）：提示里带 `state.json` 的**绝对路径**
与一行可复制的 `weixin-channel allow <from_user_id>`；`run` 启动时白名单为空则在 **stderr**
打一次醒目警告（不进 stdout、不阻塞启动）。

与参考实现相反：`pi-weixin-bridge` 未配置时 `allowed: true, admin: true, permission: "full"`
（`features/policy.ts:33-40`）。对「能给 bot 发消息即可在你机器上执行命令」的场景，
默认允许是**不可接受**的默认值。

白名单配置：

```json
"allowed_users": ["wxid_abc123"]
```

**不做的事**（和 `context.md` 一致）：不实现分级权限、不实现审批、不做多租户隔离。
一个 bot token = 一个信任域。

---

## 11. `context.md` 遗留问题的裁定

| Q | 裁定 | 落点 |
|---|---|---|
| **Q3** 协议类型放哪层 | `apps/weixin-channel/src/ilink/proto.rs`。**明确不进 `ys-protocol`** —— 那是多产品共用的能力平面，微信是某一产品的通道。出现第二个消费方再上提 | §3 |
| **Q4** 入站图片进视觉 | **否**。v1 收图片只丢弃并回「暂不支持图片」。走视觉要落盘 + 提示词给路径（零改动），但那是 v2，需单独论证（会推翻 `vision-input.md:27` 的「用户输入侧不解析路径」） | §1.1 |
| **Q5** 谁能发消息 | **默认全拒**，白名单显式配置 | §10 |
| **Q6** 输出形态档位 | 做：markdown 降级 + 4000 字素簇切分 + typing。**不做**：工具调用进度（与 typing 收益重叠）、流式（C2 禁止）、卡片（微信没有） | §6.1–6.3 |
| **Q7** `/stop` 中途打断 | **只能整回合**：SIGTERM ⇒ 轮边界 `Cancelled` ⇒ 退出 75。桥回「已中断」。这是 A′ 相对 B 的唯一实质能力差 | §7.3 |
| **Q8** 会话映射粒度 | 按 `from_user_id` 一对一。**不用**参考实现的两段键（账号 + 微信会话）—— 单 bot token 下「账号」维度只有 1，两段键是纯冗余 | §8 |
| **Q9** 项目/工作目录 | **固定** `--workspace` 参数（默认 `cwd`），v1 不做 `/cd`。微信里换目录的需求未验证，且 `/cd` 是提权面 | §1.1 |
| **Q10** 工具审批 | **恒 `AutoApprove`**，沿用飞书桥结论。理由：YuShan 无 sandbox CLI 面，给窄档只是假窄档 | §1.2 |
| **Q11** C1–C3 修还是绕 | **各自绕**，结论写进 app README。真要修属另一个需求（会破坏 `headless-worker-contract` 的 I1–I11） | §6.4 |
| **Q12** ClawBot 插件是否已开通 | **未确认 —— 唯一一票否决**。设计不受影响，验收会停在「登录不上」 | 待用户 |
| **Q13** 常驻形态 | **不做 daemon**（systemd / launchd 属部署）。但做 `flock` 单实例锁 + 凭证可恢复，使外部 daemon 化成为可能 | §7.4 |

---

## 12. 测试策略

对齐 `apps/coding-agent/tests/headless_contract.rs` 的形态（进程级集成测）。

### 12.1 纯函数单测（`#[cfg(test)]`，无 IO）

| 目标 | 用例 |
|---|---|
| `reduce` C1 | 喂 `RoundUsage{100}` + `RunFinished{usage:100}` ⇒ 总量 100（**不是** 200） |
| `reduce` C2 | 喂 delta「AB」+ `ModelStreamDiscarded` + delta「AB」⇒ 正文「AB」 |
| `reduce` C3 | 无终局事件的 `Ok(())` ⇒ `Stop::Crashed`；`RunFinished{NoOutput}` ⇒ `Stop::NoOutput` |
| `reduce` 多终局 | 两个 `RunFinished` ⇒ 正文拼接、用量相加、`rounds` 相加 |
| `reduce` 噪声 | 非法 JSON 行跳过且计数 +1，不中断 |
| `split` 字素簇 | 👨‍👩‍👧 / 👍🏽 / 🇨🇳 不被切开 |
| `split` 围栏 | 代码块跨段时，段尾有闭合、下段有重开 |
| `split` 边界 | 恰好 4000 / 4001；空串；单块 12000 |
| `degrade` | CJK `**粗**` → `粗`；拉丁 `**b**` 保留；`![img](u)` 整段消失；围栏内 `**` 不动 |

### 12.2 端口级集成测（`tests/`，spawn 真二进制）

用 `tokio::net::TcpListener` 手搓极简 HTTP/1.1 mock（iLink 只有 4 端点，全 JSON）。

| 场景 | 断言 |
|---|---|
| S1 最小成功 | mock `getupdates` 出一条文本 → mock `sendmessage` 收到正文 |
| S2 长任务 | 子进程 3 分钟内不退出 ⇒ 每 25s 一次 `sendtyping{status:1}`，结束时 `status:2` |
| S3 长回答 | 8000 字回答 ⇒ ≥2 次 `sendmessage`，每段 ≤4000 字素，围栏完整 |
| S4 重启 | 跑一回合 → 杀桥 → 重启 → 第二回合 argv 含 `--resume <id>` |
| S5 `-14` | mock 返回 `ret:-14` ⇒ 退出码 3 + stderr 含「登录已失效」 |
| S6 并发 | 两个 sender 并发 ⇒ 两个子进程、正文不串 |
| 白名单 | 未配置 ⇒ 零 `sendmessage` 正文（只发拒绝提示）；配置后放行 |
| 单实例 | 启动第二个桥 ⇒ 退出 1 + 打印已有 pid |
| S7 启动失败无终局 | 子进程走非法 argv（如 `--resume` 不命中）⇒ 桥不无限等 EOF，按「启动失败」回告警 |

**已实测的底层契约**（`ys-coding-agent` v0.0.2，`target/release`，不需 mock 即可复现）：

| 情形 | 实测结果 |
|---|---|
| `--json -- <<prompt>>` 正常运行 | 首行 `{"id":…,"type":"session"}`，随后逐行 `Envelope` |
| `SIGTERM` 于回合中途 | **仍产 `RunFinished{\"stop_reason\":\"Cancelled\"}`**，退 **75**（非掉帧、不需靠 `SIGKILL`） |
| `--resume <不存在>` | stdout **空**、stderr 仅一行、退 **1**（无 JSON 可解析） |
| `--json` 后无 `--` 且参数像 flag | 报「需要一个任务参数」、退 **1**；`--json -- --stats` 则正常把 `--stats` 当 prompt |

### 12.3 变异测试（关键逻辑）

按 AGENTS.md「关键逻辑要做变异测试」：

| 注入的 bug | 期望变红的用例 |
|---|---|
| 把 `RunFinished.usage` 改成累加 `RoundUsage` | C1 |
| 删掉 `ModelStreamDiscarded` 的清空 | C2 |
| 切分改用 `chars()` 而非 `graphemes()` | 字素簇 |
| 切分去掉围栏闭合 | 围栏 |
| `typing` 硬上限去掉 | S2 的「150s 后不再发」 |
| `generation` 校验去掉 | `/new` 竞态 |

---

## 13. 残留风险与重开条件

### 13.1 明确的缺点

1. **每回合冷启动 —— 已实测，且已越过 `context.md` 的重开阈值**。见 §13.4。
   本设计不做进程池（池化破坏 `--json` 一次性语义，且要自行管 session 独占）。
2. **无流式**：C2 强制缓冲到终局 ⇒ 3 分钟的任务前 3 分钟零正文，只有 typing + 长轮询在转。
   若上游事件稀疏，反馈也稀疏。叠加 §13.4 的冷启动，拿到第一行正文可能在发消息后 1–2 秒。
3. **切分对 markdown 是「近似」**：围栏延续、列表跨段缩进必有边角错，只能字符级单测覆盖，
   无法证明完备。
4. **会话回收不删 jsonl**：磁盘缓慢增长，无 GC。选不删（误删历史比占空间更糟），
   靠 `/status` 暴露。单会话 1000 回合可达几十 MB，`--resume` 装配成本随历史线性增长。
5. **单实例锁是全局的**：同机跑两个 bot（两 token）需不同 state 目录 + 不同
   `YUSHAN_SESSIONS_DIR`，否则互相拒启。
6. **多终局事件的处理依赖「读到 EOF」**：若桥在读到 `RunFinished` 后提前 break，会丢追问回合。
   本设计明确以「进程退出」为边界，但这要求子进程**一定**退出（§7.3 的 `SIGKILL` 兜底）。

### 13.2 重开条件（转回 B：进程内集成）

沿用 `context.md` §5.7，并补第 4 条：

1. `/stop` **中途打断**成为刚需（不能接受只杀整回合）
2. ~~实测启动成本 > 500ms 且逐消息可感知~~ ⇒ **已触发（实测 p50 ≈ 1.1s，见 §13.4）**。
   但它单独不足以转 B：1.1s 在人类打字节奏下尚可接受，而转 B 需前置重构 6919 行的 `main.rs`。
   **与第 1 条或第 3 条同时成立时才转**。
3. 出现「回合中必须流式回传」的真实需求（**需先修 `ModelStreamDiscarded` 重放**）
4. **多终局事件成为常态**（用户普遍用清单驱动追问）⇒ 进程边界语义开始碍事

### 13.3 一票否决

**Q12 未确认**：微信账号是否已开通 ClawBot 插件。设计不受影响，验收卡在「登录不上」。

**怎么验（本次查证得到，约 10 分钟）**：ClawBot 插件内置于 **iOS 微信 8.0.70+**，
路径「我 → 设置 → 插件」；安卓与 PC 端未提及支持，且处于**逐步放量**（不是全体可见）。
若列表里有 ClawBot ⇒ 跑一次 `weixin-channel login`，扫码至 `confirmed` 拿到 `bot_token` 即验通。
另：**每个 ClawBot 绑定一个微信用户、只能连一个 agent 实例** —— 若已绑到其它 agent，
需先解绑。

### 13.4 实测：子进程启动成本（2026-11-30）

`context.md` §5.6 把这一项列为「唯一没测准的数」并给了 **500ms** 的重开阈值。现已测。

**指标与做法**：`run_start` 事件是在装配**结束之后**才落的，所以调试日志里的 `dt_ms`
**量不到装配**。改用会话 id 反推 —— `new_session_id()`（`apps/coding-agent/src/wiring.rs:266`）
的 `{secs}_{nanos:09}` 就是分配时刻，即装配完成时刻：

```
Popen([ys-coding-agent, --json, --, ok]) → 读 stdout 首行 → 解析 id → t_id - t_spawn
```

| 环境 | 到分配会话 id（p50） | 
|---|---|
| 真实 `~/.yushan`（32 skills + MCP 配置 + 152 个会话） | **≈ 1.1 s**（min 0.84 / max 3.4） |
| 临时 HOME，只放 `auth.json` | **≈ 0.48 s** |
| 临时 HOME，`auth.json` + **拷入** 32 个 skills | **≈ 0.50 s** |
| `YUSHAN_DEBUG=0` | 无显著改善 |

**结论（三条，都可验证）**：

1. **主因不是 skills 解析数**。拷入 32 个 skill 只多 20ms ⇒ 与「文件数 × 解析成本」无关。
   剩余 0.6s 差量落在真实 `~/.yushan` 的其它状态上（MCP 配置、152 个会话文件、日志目录），
   **具体哪一项未分离** —— 不在此猜测。
2. **`--json` 模式在启动期同步拉 `/v1/models`**（`apps/coding-agent/src/main.rs:2882-2891`）：
   `Print` / `Json` 走 `rt.block_on(...fetch_models)`（超时 5s），而 TUI 是后台 `rt.spawn`。
   这条对桥是**白付**的：`--json` 不用模型目录（那是给 `/model` 浮层的）。
   实测换成不可达 base ⇒ p50 仍在 1.2s（网络超时未主导），但**抖动主要来自这里**
   （max 3.4s 那几次就是这个请求在等）。
3. **`YUSHAN_DEBUG=0` 不是免费午餐**：它关掉结构化日志，但不减少装配。

**对设计的影响（不转 B，但补两条）**：

- §6.3 的 typing 心跳**必须**在 `spawn` 之前就发（用户 1.1s 内看不到任何反馈）。已如此设计。
- 桥侧加一个**可观测的启动耗时分位**（每回合记 `spawn → 会话行` 毫秒数到日志），
  使「变慢」可发现。这是给将来重开判据用的，不是优化。

**重申测量方法（任何人可复跑）**：上面的 Python 脚本不需要凭证网络（不可达 base 也能测），
也不需要改代码 —— 它只依赖会话 id 的时间戳。

## 14. 相关文档

- `context.md` — 本需求的架构上下文与 §5 形态裁决
- `docs/design-final/headless-worker-contract.md` — `--json` 的 as-built 契约（I1–I11、退出码三档）
- `apps/coding-agent/README.md:267-300` — 退出码与输出约定的对外说明
- `adr-weixin-channel.md` — 本文档的决策记录
- `review.md` — arch-validate 评审（P1 四条已回写本文档）
- 参考实现：`tmp/pi-weixin-bridge`（工程形态）、`tmp/openclaw-weixin`（协议权威）
- 消费方先例：`../YuShan-lark-agent-bridge/src/agent/yushan/`（argv / translate / adapter）
