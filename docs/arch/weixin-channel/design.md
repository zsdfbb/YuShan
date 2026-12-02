# weixin-channel — 架构设计

现在：在微信里跟自己的电脑对话这条路只能靠逆向协议或绕过账号，随时封号。
做完之后：手机微信里给一个 bot 发一句「帮我把 xxx 的测试跑一遍」，30 秒后收到结果；
关机重开再发一句「刚才那个报错还在吗」，它记得上下文（会话跨消息保留）。
每条消息都是**本机一次独立的 `ys-coding-agent --json` 进程**，`crates/` 一行不改。

新增三件东西：**一个二进制**（`apps/weixin-channel`，带 `login` / `run` / `status` 三个子命令）、
**一个状态文件**（`state.json`，存凭证与「谁在用同一个会话」）、
**一种会话粘性**（同一发送者的消息默认续上一次的会话，说 `/new` 才换）。

---

## 1. 做成什么样子

### 1.1 产物一：磁盘上多出来的文件

`~/.yushan/weixin/`（权限 `0700`）里只有两个文件，`--state-dir` 或 `YUSHAN_WEIXIN_DIR` 可换位置：

```json
// ~/.yushan/weixin/state.json  （0600；凭证 + 每用户状态，250ms 合并写）
{
  "base_url": "https://ilinkai.weixin.qq.com",
  "bot_token": "44b9b8ec@im.bot:060000b7…",
  "ilink_bot_id": "gh_xxxx",
  "ilink_user_id": "…",
  "logged_in_at": 1760000000,
  "allowed_users": ["wxid_me_001"],
  "users": {
    "wxid_me_001": {
      "session_id": "1796032087_122161000",
      "context_token": "…",
      "typing_ticket": "…",
      "ticket_ts": 1760000000,
      "generation": 3,
      "updated_at": 1760000000
    }
  }
}
```

- `session_id` 不在磁盘上现造：它由子进程分配、桥从 stdout 第一行读回。写成 `""` 就是「下条消息开新会话」。
- `generation` 每次 `/new` 或 `/reset` +1，用来丢弃「用户已经不要了」的在跑回合。
  **它由 `bridge` 持有并比较**：`run_turn` 返回 `TurnOutcome { gen, .. }`，`bridge` 拿回来自查
  `outcome.gen == state.users[uid].generation`，不等就丢弃出站（用户已经 `/new` 了）。
- 一对键一行、无版本号；未知键忽略不报错（前向兼容）。`allowed_users` 默认不校验，
  仅在 `run --allow-list` 时拦截，见 ADR-0078。

全量写走 `open(tmp, O_CREAT|O_EXCL, 0600)` → `sync_all` → `rename` → fsync 父目录，
不先写再 `chmod`（那有权限窗口期）。JSON 解析失败时改名 `state.json.corrupt-<ts>` 并重建，
**保留**旧文件供人工检查 —— 直接覆盖会让「凭证没了」不可恢复。

### 1.2 产物二：会话在微信里长什么样

同一个发送者，前三条续同一会话，第四条换了新会话 —— 这就是「默认 resume」的全部可见效果：

```
你  → 在 /Users/zs/Develop/YuShan 里跑一下 cargo test
bot → 跑完了，38 个用例全过，耗时 7.4 秒。

你  → 刚才那两个 skip 掉的用例是什么
bot → arguments_json_rejects_non_object 和 …（← 用了上一个会话的上下文，不用再说一遍路径）

你  → /status
bot → 会话 1796032087_122161000 · 3 条消息 · 已用 12.4k/3.1k token
      工作目录 /Users/zs/Develop/YuShan

你  → /new
bot → 已新开会话，上下文清空。

你  → 我们刚才在做什么
bot → 我没有上一轮的上下文（这是新会话）。（← 前后对比证明粘性真的生效）
```

`/reset` 与 `/new` 等价，两者都走同一条路径。**不需要** `/resume` 命令：续会话是默认行为，
想**不要**续才说话。换会话后 `session_id` 立刻置空，即使子进程还在跑也不影响下一句。

### 1.3 产物三：子进程的请求与回显

桥对每个回合只做一次 `spawn`，argv 与 env 是它与 agent 的全部接触面。

**请求**（续会话时多两个 token；`--` 永远显式给）：

```
ys-coding-agent --json --resume 1796032087_122161000 -- <prompt>
```

```
YUSHAN_SESSIONS_DIR=~/.yushan/weixin/sessions   # 独占，见 §8
YUSHAN_DEBUG=0                                  # 否则 stderr 被结构化日志淹没
YUSHAN_FOLLOW_UP_ON_COMMIT=0                    # 钉死单回合语义
YUSHAN_API_BASE / YUSHAN_API_KEY / YUSHAN_MODEL / …   # 从桥的 env 原样透传
```

**成功回显**（stdout 逐行；`--resume` 时**仍然**输出首行，实测同一个 id）：

```json
{"id":"1796032087_122161000","type":"session"}
{"source":"agent","turn":1,"event":{"UserMessage":{…}}}
{"source":"agent","turn":1,"event":{"RoundStarted":{"round":1}}}
{"source":"agent","turn":1,"event":{"RunFinished":{"stop_reason":"Completed","usage":{…},"rounds":3}}}
```

**失败回显**（桥在 `spawn` **之前**自己拦，不靠子进程回报）：

| 情形 | 子进程行为 | 桥对用户说什么 |
|---|---|---|
| `--resume` 指向的 jsonl 不存在 | stdout **空**、stderr 一行、退 1 | 静默改开新会话（不让用户看见错误） |
| argv 拼错 / prompt 为空 / 未选 model | stdout **空**、stderr 一行、退 1 | 「启动失败：<stderr 首行>」（不是「异常退出」） |
| provider 故障 | `RunFailed{error}` 终局、退 1 | 「本轮失败：<error 首行>」，不重试 |
| 用户 `/stop` | `RunFinished{Cancelled}`、退 75 | 「已中断，可重发」+ 已产出的正文 |
| 无产出 | `RunFinished{NoOutput}`、退 75 | 「本轮没有产出」 |
| 被强杀 / 崩溃 | 无终局事件、任意码 | 「执行器异常退出（code）」 |

### 1.4 用户走一遍完整流程

1. **装**：`cargo build`，然后 `ys-weixin-channel login` —— 打印一个二维码 URL，手机微信扫码确认，
   凭证落 `state.json`。全程约 30 秒。
2. **可选加固**：默认不校验白名单。需要额外一道门时用 `run --allow-list`；
   开启且名单为空时 `run` 会在 stderr 警告一次。`login` 已把扫码者自动加入名单。
3. **第一次提问**：`run` 起桥（前台可见日志），手机发「你好」→ 先看到「正在输入」，
   1–2 秒后收到回复。这轮子进程**不带** `--resume`，是全新会话。
4. **第二句**：不发任何命令，直接追问 —— 桥自动带上 `--resume <上一轮的 id>`，它记得上文。
5. **想换话题**：发 `/new`（或 `/reset`）→ 回「已新开会话」，下一句是全新上下文。
6. **重启桥**：`state.json` 里的 `session_id` 还在，所以重启后**仍然续**上一次会话。
7. **纠错路径**：手删了 `sessions/<id>.jsonl` ⇒ 桥发现文件不在就静默开新会话；不会每条消息都退 1。
8. **兜底路径**：会话真值永远在 `~/.yushan/weixin/sessions/<id>.jsonl`，
   桥只是记着「该用哪个 id」。桥的状态文件删了不影响会话文件本身，
   用 `ys-coding-agent --resume <id>` 手工接着跑也行。

### 1.5 运维看到的日志

`run` 是前台进程，出问题第一条命令就是看它的输出：

```
[14:22:07] 已登录 ilink_bot_id=gh_xxxx
[14:22:07] 长轮询已启动 timeout=35s
[14:22:07] 白名单为空 —— 所有人都会被拒。加人：ys-weixin-channel allow <wxid>
[14:23:11] ← wxid_me_001  「在 YuShan 里跑一下 cargo test」
[14:23:11]   spawn 1796032087_122161000  (resume)  pid=41822
[14:23:12]   会话行已到  834ms
[14:23:19]   RunFinished Completed  rounds=3  usage=4.1k/812
[14:23:19] → wxid_me_001  2 段（1.4k 字）
[14:25:40] ← wxid_me_001  「/new」
[14:25:40]   会话已置空 generation=4
[14:25:52] ← wxid_me_001  「你好」
[14:25:52]   spawn -  (新会话)  pid=41930
[14:25:53]   会话行已到  771ms
```

- `spawn` 那行**明确标 `(resume)` 还是 `(新会话)`** —— 这是验证 D10 是否生效的第一现场。
- `会话行已到 834ms` 就是 §5 的启动耗时分位，每回合都记：**变慢可发现**，不是事后猜。
- 三档退出码各有前缀：`Completed` / `失败:` / `已中断（SIGTERM）`。
- 日志走 stderr，不污染 stdout；文件日志可关，前台日志不可关。

### 1.6 决策摘要

详细论证在 §8。

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 本仓新增 `apps/weixin-channel/`，spawn `ys-coding-agent --json` | `apps/coding-agent` 只有 binary、没有 `lib.rs`，进程内集成要重构 6919 行 `main.rs` |
| **D2** | Rust，只用 `reqwest` 默认 native-tls | `adapters/tools-web/Cargo.toml:16-18` 已钉死不引第二套 TLS 栈 |
| **D3** | 协议类型落 `src/ilink/proto.rs`，不进 `ys-protocol` | 那里是多产品共用的能力平面，微信只是某个产品的通道 |
| **D4** | 不建 `Messenger` / `TurnRunner` 抽象 | 唯一消费者是测试替身，而测试替身不需要 trait |
| **D5** | C1–C3 各自绕，不改 `--json` 输出 | 改它要动 `headless-worker-contract` 的 I1–I11，属另一个需求 |
| **D6** | 白名单改为可选校验，默认不拦 | 原「默认全拒」在单用户私有 ClawBot 下只造成首次使用死锁；见 ADR-0078 |
| **D7** | 审批恒 `AutoApprove` | `main.rs:1092` 已硬编码；YuShan 无 sandbox CLI 面，窄档只是假窄档 |
| **D8** | `/stop` 只能整回合 | 实测 SIGTERM ⇒ 轮边界 `Cancelled` ⇒ 退 75，拿到的是干净终局 |
| **D9** | 单实例用 `flock`，不用 pid 文件 | 崩溃残留的 pid 文件会永久阻塞启动，`flock` 随进程退出自动释放 |
| **D10** | **默认续上一次会话**，`/new` 或 `/reset` 才换 | 用户要的是「接着聊」，不是「每次从零开始」；跨消息记忆正是通道的价值 |
| **D11** | `YUSHAN_SESSIONS_DIR` 独占为 `<state>/sessions` | `JsonlSession` 无文件锁，两进程拿同一 id 会互撕 append |

---

## 2. 模块划分与落点

**先决条件**：`Cargo.toml` 的 `members` 增一行 `"apps/weixin-channel"`。
这是本需求对**仓根**的唯一修改（不放 intra-workspace 依赖，只引第三方 crate）。

```
apps/weixin-channel/
├── Cargo.toml
├── README.md              ← 运维：登录、白名单、`--json` 契约绕法
└── src/
    ├── main.rs            ← 子命令 login / run / status / allow；装配；信号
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
    ├── bridge.rs          ← 主循环、队列、typing、命令、会话粘性
    └── outbound.rs        ← `send_text` 分段串行发送
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `main.rs` | 子命令分派、信号、装配 | 新 | `apps/weixin-channel/src/main.rs` |
| `state.rs` | 原子写、`flock`、损坏隔离、`session_id` 存取 | 新 | 同上 `state.rs` |
| `bridge.rs` | 主循环、per-sender 队列、**会话粘性判定**、命令 | 新 | 同上 `bridge.rs` |
| `turn/argv.rs` | `--resume` 的**加与不加**、前置校验 | 新 | 同上 `turn/argv.rs` |
| `turn/reduce.rs` | 纯函数归约（C1–C3） | 新 | 同上 `turn/reduce.rs` |
| `render.rs` | 降级 + 切分 | 新 | 同上 `render.rs` |
| `ilink/*` | 4 端点、8 态登录、长轮询 | 新 | 同上 `ilink/` |
| 核心 crate | **零改动** | — | — |

| 模块 | 预估 | 实测（不含 `#[cfg(test)]` 之后的行） |
|---|---|---|
| `main.rs` | 130 | 56 |
| `config.rs` | 80 | 59 |
| `ilink/proto.rs` | 200 | 231 |
| `ilink/mod.rs` | 240 | 247 |
| `ilink/login.rs` | 190 | 90 |
| `ilink/poll.rs` | 150 | 62 |
| `turn/argv.rs` | 70 | 63 |
| `turn/reduce.rs` | 150 | 221 |
| `turn/mod.rs` | 190 | 145 |
| `render.rs` | 230 | 229 |
| `state.rs` | 180 | 193 |
| `bridge.rs` | 270 | 535 |
| `outbound.rs` | 110 | 84 |
| **合计** | **≈2190** | **2215** |

实测与预估差 1.1%，但分布挪了：`bridge.rs` 吃下 `main.rs` 未做的那部分装配
（子命令现在是 stub，真正的编排在 bridge），`login.rs` / `poll.rs` 比预估薄
（协议细节集中在 `proto.rs` 与 `mod.rs`）。含测试共 3123 行。

**依赖方向**：`apps/weixin-channel` 是叶子，不被任何 crate 依赖，自身也不依赖 `ys-*` 任何 crate ——
它通过**进程边界**（argv + env + stdout）而非 Rust 类型与 agent 耦合。
这条约束必须成立：一旦它 `use ys_runtime`，就等于把 A′ 退化成 B 的一半（还白付进程开销）。

新增依赖：**无新下载**。`unicode-segmentation`（1.13.3）与 `libc`（0.2.189）都已在
`Cargo.lock` 且被工作区依赖树命中（前者经 `ratatui`/`crossterm`，后者经 `reqwest`），
但在 `apps/weixin-channel` 里是**新增的两个直接依赖**。

**引 `qrcodegen`**：`get_bot_qrcode` 返回的 `qrcode_img_content` 是 URL
（形如 `https://ilinkai.weixin.qq.com/ilink/q/<id>`）。参考实现用 `qrcode-terminal` 把这个 URL 编成
终端二维码（`tmp/openclaw-weixin/src/auth/login-qr.ts:480-487`），只打印 URL 也能用，但要用户
复制到浏览器 —— 扫码是这类工具的标准交互。`qrcodegen` 是纯 Rust 单用途库（只出布尔矩阵，
不碰图像/IO/TLS），因此只进这个叶子 crate，不进 `crates/`。
**URL 始终兼顾**：编码失败、终端不支持块字符、管道输出都仍打印 URL，画不出码不等于登录失败。
**不引 `rand`**：`X-WECHAT-UIN` 的随机源用 `std::collections::hash_map::RandomState`。

---

## 3. 关键数据流

```
┌─ 串行：单飞长轮询（游标有状态，绝不并发）──────────────────────┐
│ getupdates(buf, tmo) → { msgs?, buf', longpolling_timeout_ms? }  │
└────────────────────────┬──────────────────────────────────────┘
                         │ 逐条（拉取与执行解耦）
                         ▼
          ┌──────────────────────────────────┐
          │ 1. message_type == 1 ?           │  ← 只处理 USER，忽略自己（BOT）
          │ 1b. group_id 为空 ?              │  ← 群聊排除；群内他人发言 type 也为 1
          │ 2. message_id 不在去重环 ?       │  ← 环形缓冲 512
          │ 3. allow_list && 不在白名单 ?   │  ← 开启校验且不在名单 ⇒ 拒绝
          │ 4. item.type == 1 → text         │  ← 非文本丢弃并提示
          │ 5. 刷新 context_token → State    │
          └──────────┬───────────────────────┘
                     │
        ┌────────────┴────────────┐
   以 '/' 开头                普通文本
   （直回，不入队）                │
        │                        ▼
        │        ┌───────────────────────────────────────┐
        │        │ 会话粘性判定（D10）                    │
        │        │  sid = state.users[uid].session_id     │
        │        │  sid 非空 且 文件存在 ⇒ --resume sid    │
        │        │ 否则 ⇒ 不带 --resume（新会话）           │
        │        └───────────────────┬───────────────────┘
        │                            ▼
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
        │       │   首行 session 记录 → 新 id（覆盖落盘）   │
        │       │   ModelTextDelta      → 累积（C2）        │
        │       │   ModelStreamDiscarded → 清空（C2）       │
        │       │   RunFinished.usage    → 唯一用量（C1）   │
        │       │   RunFailed            → 终局             │
        │       │ 并发 B：typing 心跳（按整次 spawn 计）    │
        │       │   每 25s，全程上限 150s，追问不重置       │
        │       └────────────────────┬────────────────────┘
        │                            ▼
        │              进程退出 + 最后一个终局事件
        │                    ↓
        │        gen 已变（用户 /new 了）⇒ 丢弃出站，不回
        │                    ↓
        │              render：降级 → 切分（≤4000）
        │                    ↓
        │       串行逐段 sendmessage（同 context_token，段间 80ms）
        ▼
   结果合并发回
```

**会话粘性只有三行逻辑**，但它是本设计的核心行为：

```
sid = state.users[uid].session_id
resume = sid 非空 && <sessions_dir>/<sid>.jsonl 存在
argv   = ["--json"] + (resume ? ["--resume", sid] : []) + ["--", prompt]
```

首行读到 id 后**无条件覆盖落盘**（新会话拿到新 id、续会话拿到同一个 id，两种情况都对）。
`/new` / `/reset` 置 `session_id = ""` 且 `generation += 1`。

**串行点**：长轮询循环本身、同一 sender 的回合、同一回复的分段发送（乱序会被微信拼成乱码）。
**并发点**：不同 sender 的回合、typing 心跳与读流、长轮询与所有回合。

**平台**：`flock` 与 `SIGTERM` 都是 Unix 语义，本通道**只支持 Unix**。`state.rs` 的加锁块
与 turn 收尾的信号处理各自 `#[cfg(unix)]` 隔离，非 Unix 目标给出编译期 `compile_error!`
与其移植点（`LockFileEx` / `TerminateProcess`），不写一个「能编过但行为错」的 fallback。

---

## 4. 有界性与可测不变量

每条都能注入 bug 让用例变红（§7 给对应变异靶）。

- **M1 · 用量不双计**：`RunFinished.usage` 是回合累计，`RoundUsage` 是单轮增量，两者**不相加**。
  变异靶：把它改成累加 `RoundUsage` ⇒ 用例读到 200 而非 100。
- **M2 · 流式丢弃即清空**：见 `ModelStreamDiscarded` 必须清空正文缓冲。
  变异靶：删掉清空 ⇒ 用例拿到「ABAB」。
- **M3 · 两种 75 必须分开**：`Cancelled` 与 `NoOutput` 共用退出码 75，只能靠终局事件区分。
  变异靶：只按退出码判 ⇒ 用户收到「没有产出」而非「已中断」。
- **M4 · 切分不破字素簇**：👨‍👩‍👧 / 👍🏽 / 🇨🇳 不被切开。
  变异靶：改用 `chars()` ⇒ 三个用例变红。
- **M5 · 围栏跨段闭合**：切点落在代码块内时段尾补 ``` 、下段重开同语言。
  变异靶：去掉闭合 ⇒ 用例断言失败。
- **M6 · 会话粘性单向可断**：同 sender 第二句**必须**带 `--resume <上一轮 id>`；
  `/new` 或 `/reset` 后**必须**不带。
  变异靶：把 `--resume` 恒加上 ⇒ 「/new 后仍续旧会话」用例变红；恒不加 ⇒ 「第二句续上」用例变红。
- **M7 · 会话文件缺失不致命**：`session_id` 指向的 jsonl 被删 ⇒ 静默开新会话，
  **不得**让每条消息都退 1。
  变异靶：去掉存在性检查 ⇒ 用例看到连续 exit 1。
- **M8 · 启动失败不与崩溃混淆**：子进程启动期失败（stdout 空）必须报「启动失败：<stderr>」，
  不得报「执行器异常退出」。
  变异靶：让两条分支共用一句文案 ⇒ 用例变红。
- **M9 · 单实例唯一**：同 state 目录起第二个桥必须退出 1。
  变异靶：去掉 `flock` ⇒ 第二个桥正常启动。
- **M10 · 白名单可选**：默认不校验（陌生人也能进）；`--allow-list` 下名单外的人被拒。
  变异靶：把 `allow_list` 短路去掉 ⇒ 开启校验时用例看到陌生人进回合。
- **M11 · 尺寸有界**：单回合正文缓冲 ≤ 4 MB、单条入站 ≤ 256 KB、`state.json` ≤ 1 MB。
  变异靶：去掉上限 ⇒ 内存无界增长用例失败。
- **M12 · typing 按 spawn 计**：心跳从 `spawn` 前起算，每 25 s 一次，**整次 spawn 累计 150 s 后停发**；
  追问不重置计时，终局后必发一次 `status:2`。
  变异靶：把上限改成按回合重置 ⇒ 追问场景用例看到超过 7 次 `status:1`。

---

## 5. 成本基线

**每个数字要么实测（给出处），要么显式标「估算」。**

| 项 | 数值 | 依据 |
|---|---|---|
| 每回合子进程启动（真实 `~/.yushan`，32 skills + 152 会话 + MCP） | **p50 ≈ 1.1 s**（min 0.84 / max 3.4） | 实测，§6 R1 |
| 同上，临时 HOME 只放 `auth.json` | **≈ 0.48 s** | 实测，§6 R1 |
| 同上 + 拷入 32 个 skills | **≈ 0.50 s** | 实测 ⇒ skills 只 +20 ms |
| 启动期 `/v1/models` 同步往返 | 抖动主因；不可达时 p50 仍 1.2 s | 实测，`main.rs:2882-2891` |
| 首字可见延迟（发消息 → 第一段正文） | **1–2 s**（启动 1.1 s + 推理首字） | 估算，基于上两行 |
| 每次 spawn 的 typing 请求 | 首 1 + 每 25 s 一次，全程上限 150 s ⇒ ≤ 7 次 | 估算；参数见 §4 长任务不变量 |
| 单会话 `state.json` 增量 | 每用户 ~200 B | 估算，按 §1.1 字段 |
| 会话 jsonl 增长 | 1000 回合可达几十 MB，无 GC | 估算；`--resume` 装配成本随历史线性增长 |
| 若改为进程内集成（被否的 B） | 省掉 1.1 s 启动，但需重构 6919 行 `main.rs` | `wc -l` 实测 |

---

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| **R1 · 每回合冷启动 1.1 s** | 首字延迟翻倍；网络差时 `fetch_models` 可撞 5 s 超时 | 每条消息 | 缓解：typing 在 `spawn` **之前**发；启动耗时进日志。**不**做进程池（破坏 `--json` 一次性语义） |
| **R2 · 无流式** | 3 分钟的任务前 3 分钟零正文 | 长任务 | 接受：C2 决定 `ModelStreamDiscarded` 后需重发整段，流出半句无法撤回 |
| **R3 · 切分是近似** | 跨段列表缩进、嵌套围栏有边角错 | 复杂 markdown | 接受：纯函数 + 表驱动单测覆盖已知边角 |
| **R4 · 会话文件无 GC** | 磁盘缓慢增长 | 长期使用 | 接受：误删历史比占空间更糟；`/status` 暴露大小 |
| **R5 · 单实例锁是全局的** | 同机两个 bot 互相拒启 | 两 token | 需不同 state 目录 + 不同 `YUSHAN_SESSIONS_DIR` |
| **R6 · 多终局事件的边界依赖 EOF** | 提前 break 会丢追问回合 | 清单驱动追问 | 以「进程退出」为边界；靠 `SIGKILL` 兜底保证一定退出 |
| **R7 · 默认续会话可能「串味」** | 把上一个任务的上下文带进无关问题 | 用户忘了 `/new` | 接受：这是用户要的默认（D10）；`/new` 与 `/reset` 都在 `/status` 里列明 |
| **R8 · 桥被 `SIGKILL`** | 子进程成孤儿 | 强杀桥 | 未覆盖：`kill_on_drop` 只在正常退出有效。**实现时应落 pid 供下次启动清理** |
| **R9 · ClawBot 已绑其它 agent** | 登录拿不到 `bot_token` | 该微信账号已绑 OpenClaw 等 | 先解绑；每个 ClawBot 只能连一个 agent 实例 |

---

## 7. 测试矩阵

对应 `docs/design.md` §12。每行指向 §4 的某条不变量。

### 7.1 纯函数单测（`#[cfg(test)]`，无 IO）

| 用例 | 变异靶 |
|---|---|
| 喂 `RoundUsage{100}` + `RunFinished{usage:100}` ⇒ 总量 100（不是 200） | M1 |
| 喂 delta「AB」+ `ModelStreamDiscarded` + delta「AB」⇒ 正文「AB」 | M2 |
| 无终局事件的 `Ok(())` ⇒ `Crashed`；`RunFinished{NoOutput}` ⇒ `NoOutput` | M3 |
| 两个 `RunFinished` ⇒ 正文取最后一个 turn、用量相加、`rounds` 相加 | M1、M3 |
| 非法 JSON 行跳过且计数 +1，不中断 | — |
| 👨‍👩‍👧 / 👍🏽 / 🇨🇳 不被切开 | M4 |
| 代码块跨段时，段尾有闭合、下段有重开 | M5 |
| 恰好 4000 / 4001；空串；单块 12000 | M4、M5 |
| CJK `**粗**` → `粗`；拉丁 `**b**` 保留；`![img](u)` 整段消失；围栏内 `**` 不动 | — |

### 7.2 端口级集成测（`tests/`，spawn 真二进制）

用 `tokio::net::TcpListener` 手搓极简 HTTP/1.1 mock（iLink 只有 4 端点，全 JSON）。

| 场景 | 断言 | 变异靶 |
|---|---|---|
| S1 最小成功 | mock `getupdates` 出一条文本 → mock `sendmessage` 收到正文 | — |
| S2 长任务 | 子进程 3 分钟不退出 ⇒ 每 25 s 一次 `sendtyping{status:1}`；150 s 后停发；结束 `status:2` | M11 |
| S3 长回答 | 8000 字回答 ⇒ ≥2 次 `sendmessage`，每段 ≤4000 字素，围栏完整 | M4、M5 |
| S4 重启续会话 | 跑一回合 → 杀桥 → 重启 → 第二句 argv 含 `--resume <id>` | M6 |
| **S8 `/new` 断粘性** | 第二句续上后发 `/new` → 第三句 argv **不含** `--resume` | M6 |
| **S9 `/reset` 等价** | 同上，用 `/reset` | M6 |
| **S10 会话文件被删** | 删掉 jsonl 后发消息 ⇒ 不带 `--resume`、正常拿到回复、不 exit 1 | M7 |
| S5 `-14` | mock 返回 `ret:-14` ⇒ 退出码 3 + stderr 含「登录已失效」 | — |
| S6 并发 | 两个 sender 并发 ⇒ 两个子进程、正文不串 | — |
| S7 启动失败无终局 | 非法 argv ⇒ 桥不无限等 EOF，报「启动失败：<stderr 首行>」 | M8 |
| 白名单 | 默认不拦；`--allow-list` 下名单外被拒 | M10 |
| 单实例 | 启动第二个桥 ⇒ 退出 1 + 打印已有 pid | M9 |

**已实测的底层契约**（`ys-coding-agent` v0.0.2，`target/release`，不需 mock 即可复现）：

| 情形 | 实测结果 |
|---|---|
| `--json -- <prompt>` 正常运行 | 首行 `{"id":…,"type":"session"}`，随后逐行 `Envelope` |
| `--json --resume <id> -- <prompt>` | **同样输出首行**，id 与传入的**相同** ⇒ 桥可无条件从首行取 id |
| `SIGTERM` 于回合中途 | **仍产 `RunFinished{Cancelled}`**，退 **75**（干净终局，不需靠 `SIGKILL`） |
| `--resume <不存在>` | stdout **空**、stderr 仅一行、退 **1**（无 JSON 可解析） |
| `--json` 后无 `--` 且参数像 flag | 报「需要一个任务参数」、退 **1**；`--json -- --stats` 则正常把 `--stats` 当 prompt |

### 7.3 变异测试

| 注入的 bug | 期望变红的用例 | 靶 |
|---|---|---|
| 把 `RunFinished.usage` 改成累加 `RoundUsage` | 用量不双计 | M1 |
| 删掉 `ModelStreamDiscarded` 的清空 | 正文「ABAB」 | M2 |
| 切分改用 `chars()` 而非 `graphemes()` | 字素簇 | M4 |
| 切分去掉围栏闭合 | 围栏 | M5 |
| typing 硬上限去掉 / 改成按回合重置 | S2 的「150 s 后不再发」 | M11 |
| `generation` 校验去掉 | `/new` 竞态 | M6 |
| **`--resume` 恒加上 / 恒不加** | S8 / S4 | M6 |
| **去掉会话文件存在性检查** | S10 | M7 |
| **启动失败与崩溃共用文案** | S7 | M8 |
| **去掉 `flock`** | 单实例 | M9 |
| **白名单缺省当允许** | 白名单 | M10 |

---

## 8. 决策与否决理由

### D1 形态：本仓新增 `apps/weixin-channel/`，spawn `ys-coding-agent --json`

桥与 agent 之间只有一次 `spawn`，无 Rust 类型耦合，`crates/` 零改动。

**否决「进程内集成」（候选 B 的方向）**：若选它，会观察到两件事：

| 若选进程内集成，会观察到 | 依据 |
|---|---|
| 必须改 6919 行的 `main.rs` 才能把装配暴露成库 API | `wc -l apps/coding-agent/src/main.rs` = 6919；该 crate **无 `lib.rs`** |
| 每加一个通道就要重构一次装配链 | `run(` 有 20 个参数（`apps/coding-agent/src/app_loop.rs:227`） |

代价是每回合多付 ≈1.1 s 启动（§5 实测）。判它可接受，因为人类打字间隔是秒级。

### D2 语言：Rust

复用本仓的 `reqwest`、`serde`、`tokio`，与 agent 同一 workspace 一次 `cargo build` 产出两个二进制
（§7.1 的可执行文件定位第二档依赖这一点）。

**否决 Node/TypeScript**（参考实现的语言）：会引入第二套 SDK 与第二套 TLS 栈。

| 若选 TS，会观察到 | 依据 |
|---|---|
| 构建链多一条（`npm install` 与 `cargo build` 两套） | — |
| 可能引入 `rustls` 之外的第二套 TLS 实现 | `adapters/tools-web/Cargo.toml:16-18` 已钉死不引第二套 TLS 栈 |

### D3 协议类型落 `apps/weixin-channel/src/ilink/proto.rs`，**不进 `ys-protocol`**

`ys-protocol` 是**多产品共用**的能力平面；微信是某一产品的通道。出现第二个消费方再上提。

### D4 不建多通道抽象

否决候选 B 的 `Messenger` / `TurnRunner` 两个 trait：**唯一消费者是测试替身**，而测试替身不需要 trait
（`#[cfg(test)]` 下换 impl 即可，或用 §7.2 的端口级集成测）。复刻 OpenClaw 的 `ChannelPlugin`
同样否决 —— 那是 OpenClaw 生态的宿主契约，不是微信契约。

### D5 C1–C3 各自绕，不改 `--json` 输出

| 缺陷 | 绕法 | 依据 |
|---|---|---|
| C1 用量双计 | 只认 `RunFinished.usage` | `crates/ys-loop/src/basic.rs:696-704` 先发 `RoundUsage` 再累加 |
| C2 流式重发 | delta 累积，见 `ModelStreamDiscarded` 清空 | `basic.rs:631-645` |
| C3 两种 75 | 读终局事件区分 | `apps/coding-agent/src/main.rs:2286-2296` |

真要修属另一个需求（会破坏 `headless-worker-contract` 的 I1–I11）。

### D6 安全：白名单改为可选校验

**已由 ADR-0078 替换**（2026-12-02）。原决定「`state.json` 无 `allowed_users` ⇒ 拒绝所有消息」
在单用户私有 ClawBot 下只制造了首次使用死锁：`login` 不写白名单，第一条消息必被拒，
而被拒提示不给自己 id。现改为默认不校验、`run --allow-list` 显式开启，
`login` 自动把扫码者加入名单。

仍与参考实现不同：`pi-weixin-bridge` 未配置时 `allowed=true, permission="full"`
（`features/policy.ts:33-40`），我们保留了可选的名单开关而不接受「无名单概念」。

拒绝提示**必须给出路**：带 `state.json` 绝对路径 + 一行可复制的 `ys-weixin-channel allow <wxid>`，
否则安全默认就是死锁。

### D7 审批恒 `AutoApprove`

`apps/coding-agent/src/main.rs:1092` 已硬编码，且 YuShan 无 sandbox CLI 面 ——
在微信里做逐条确认只是**假审批**。沿用飞书桥同一结论。

### D8 `/stop` 只能是整回合

`SIGTERM` 不硬杀：agent 等价一次预算到点，回合在轮边界以 `Cancelled` 收场、退 75。
桥给 10 s 宽限再 `SIGKILL`（早杀会留半写会话文件）。**这是 A′ 相对进程内集成的唯一实质能力差**。

### D9 单实例：`flock`，不用 pid 文件

否决候选 A 的 `O_EXCL` + pid 文件：崩溃残留的 pid 文件会**永久阻塞启动**，
而「pid 是否存活」判定有 PID 复用问题；`flock` 随进程退出自动释放，无需判存活。

### D10 **默认续上一次会话**；`/new` 或 `/reset` 才换

`state.json` 里存在该发送者的 `session_id` 且对应 jsonl 存在 ⇒ 每条普通消息都带
`--resume <id>`；`/new` 或 `/reset` 把它置空 ⇒ 下一条不带 `--resume`，子进程分配新 id。

**为什么这是默认**：通道的价值就是「跨消息记得上文」。每次从零开始等于把 agent 当无状态 CLI，
用户在微信里得反复重述路径与意图 —— 那不是通道，是远程输入框。

**否决「每条消息都开新会话」**：若选它，用户每句话都要重述上下文，S1 也就退化成单轮问答。

**否决「显式 `/resume` 命令」**：默认已是最常见意图，加一个命令只是把默认成本转嫁给每条消息。

| 若选「每条新会话」，会观察到 | 依据 |
|---|---|
| 第二句「刚才那个报错还在吗」拿不到上文，回答必然跑偏 | `session_id` 不落盘即无粘性 |
| 每条消息的 prompt 都要自带完整上下文，token 成本上升 | — |

**代价（R7）**：用户忘了 `/new` 会把上个任务的上下文带进无关问题。用 `/status` 显示当前会话 id
与消息数，让「串味」可发现。

### D11 `YUSHAN_SESSIONS_DIR` 独占

设为 `<state>/sessions`。理由：`JsonlSession` **无文件锁**（全仓 `flock` 零命中），
两进程拿同一 id 会互撕 append。独占目录 + 同 sender 串行 + id 不复用 ⇒ 结构上不可能并发写同一文件。

### D12 ClawBot 插件对所有用户开放，不构成阻塞

启用路径「我 → 设置 → 插件」，**iOS 与安卓均有**。因此「登录拿不到 `bot_token`」只剩一种真实原因：
该 ClawBot **已绑到其它 agent**（每个只绑一个微信用户、只能连一个 agent 实例）⇒ 先解绑。

这条不改变任何设计决策，只影响部署第一步（§1.4 第 1 步 `ys-weixin-channel login`）。

---

## 9. 明确不做

- **不做群聊** —— `group_id` 非空即排除；参考实现也只声明 `chatTypes:["direct"]`。
- **不做入站/出站媒体** —— `getuploadurl` + CDN + AES 是一整条链路；v1 丢弃并提示。
- **不做工具调用进度推送** —— `tool_call_*` item 与 typing 的收益重叠。
- **不做流式正文** —— C2 决定重发时无法撤回半句（§6 R2）。
- **不做 daemon / 开机自启 / 日志轮转** —— 属部署，不属 runtime。
- **不做审批闭环** —— 见 D7。
- **不改 `-p` / `--json` 的输出字节** —— 会破坏 `headless-worker-contract` 的 I1–I11。
- **做 `/cd`，不限制路径** —— 换目录的需求已验证（用户明确要求）；路径白名单**不做**，
  按 `AGENTS.md` 的硬性约束，沙箱与权限归上层项目。推论：能发消息给这个 ClawBot 的人
  可以在任意目录下驱动 agent，白名单是唯一的门。
- **不建进程池** —— 池化破坏 `--json` 一次性语义，且要自行管 session 独占。
- **引 `qrcodegen`，不引 `qrcode` / `rand`** —— 见 §2。
- **不做会话 GC** —— 误删历史比占空间更糟（§6 R4）。

---

## 10. 若将来要动，接口在哪

| 将来的需求 | 缝在哪 | 现在为什么不开 |
|---|---|---|
| 换会话的更多命令（`/resume <id>`、`/sessions`） | `bridge.rs` 的命令分派 + `state.rs` 的 `session_id` 读写 | 默认已是续会话，列历史的需求未验证 |
| 群聊 | §3 数据流第 1b 步的 `group_id` 判断 | 参考实现无路由逻辑，无从抄 |
| 出站图片 | `outbound.rs` 加一个 `send_image`，走 `getuploadurl` + CDN | CDN + AES 是独立链路 |
| 换成进程内集成 | `turn/mod.rs` 的 `run_turn` 换成库调用 | 需先给 `apps/coding-agent` 建 `lib.rs`（§8 D1） |
| 多通道（飞书 + 微信共用） | 抽出 `Messenger` trait | 唯一消费者是测试替身（§8 D4） |
| 回合中流式回传 | `turn/reduce.rs` 不再等终局 | 需先修 `ModelStreamDiscarded` 重放（§8 D5） |

---

## 11. 重开条件与残留风险

### 11.1 重开条件（转回进程内集成）

沿用 `context.md` §5.7，并补第 4 条：

1. `/stop` **中途打断**成为刚需（不能接受只杀整回合）
2. ~~实测启动成本 > 500ms 且逐消息可感知~~ ⇒ **已触发（p50 ≈ 1.1 s，§5 实测）**。
   但它单独不足以转：转过去需前置重构 6919 行 `main.rs`。**与第 1 条或第 3 条同时成立时才转**。
3. 出现「回合中必须流式回传」的真实需求（**需先修 `ModelStreamDiscarded` 重放**）
4. **多终局事件成为常态**（用户普遍用清单驱动追问）⇒ 进程边界语义开始碍事

### 11.2 附录：启动成本怎么测的（可复跑）

`run_start` 事件在装配**之后**才落，所以调试日志的 `dt_ms` **量不到装配**。
改用会话 id 反推 —— `new_session_id()`（`apps/coding-agent/src/wiring.rs:266`）的
`{secs}_{nanos:09}` 就是分配时刻，即装配完成时刻：

```
Popen([ys-coding-agent, --json, --, ok]) → 读 stdout 首行 → 解析 id → t_id - t_spawn
```

| 环境 | 到分配会话 id（p50） |
|---|---|
| 真实 `~/.yushan`（32 skills + MCP 配置 + 152 个会话） | **≈ 1.1 s**（min 0.84 / max 3.4） |
| 临时 HOME，只放 `auth.json` | **≈ 0.48 s** |
| 临时 HOME，`auth.json` + 拷入 32 个 skills | **≈ 0.50 s** |
| `YUSHAN_DEBUG=0` | 无显著改善 |

三条结论：

1. **主因不是 skills 解析数**（拷入 32 个只多 20 ms）；剩余 0.6 s 落在真实 `~/.yushan` 的其它状态上，
   **具体哪一项未分离** —— 不在此猜测。
2. **`--json` 模式在启动期同步拉 `/v1/models`**（`main.rs:2882-2891`，`rt.block_on`，超时 5 s；
   TUI 走后台 `rt.spawn`）。这条对桥是**白付**的：`--json` 不用模型目录。实测把它换成不可达 base
   ⇒ p50 仍 1.2 s（网络超时未主导），但**抖动主要来自这里**（max 3.4 s 那几次就是它在等）。
3. **`YUSHAN_DEBUG=0` 不是免费午餐**：关掉日志但不减少装配。

脚本不需要网络凭证，也不需要改代码 —— 只依赖会话 id 的时间戳。

---

## 12. 相关文档

- `context.md` — 本需求的架构上下文与 §5 形态裁决
- `docs/design-final/headless-worker-contract.md` — `--json` 的 as-built 契约（I1–I11、退出码三档）
- `apps/coding-agent/README.md:267-300` — 退出码与输出约定的对外说明
- `adr-weixin-channel.md` — 本文档的决策记录
- `review.md` — arch-validate 评审（P1 四条已回写本文档）
- 参考实现：`tmp/pi-weixin-bridge`（工程形态）、`tmp/openclaw-weixin`（协议权威）
- 消费方先例：`../YuShan-lark-agent-bridge/src/agent/yushan/`（argv / translate / adapter）
