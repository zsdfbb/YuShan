# weixin-channel 设计计划（落地展开）

> 日期：2026-11-30
> 上游：`docs/arch/weixin-channel/design.md`（主设计）、`adr-weixin-channel.md`（D1–D12）、
> `review.md`（P1 四条 / P2 五条）、`context.md`（iLink 协议事实与 Q1–Q13）
> 性质：**实现者读的技术设计**。只把 design.md 展开成「写哪个文件、签名长什么样、怎么验、什么顺序」，
> 不重述决策论证。

## 1. 一句话目标

在本仓新增叶子二进制 `apps/weixin-channel`：长轮询 iLink，把一条微信消息变成一次
`ys-coding-agent --json` 子进程调用，再把结果降级切分发回微信，`crates/` 零改动。

与 `design.md` 的关系：**本文件是它的落地展开**，只补它没展开的部分（签名草案、测试文件落点、
实现顺序、逐条易错点）。冲突时**以 `design.md` 为准**。本文不引入新决策 —— 实现中发现
design.md 缺一条约束，改 design.md，不在这里就地决定。

## 2. 交付物清单

design.md §2 的 13 个文件合计 ≈2190 行（**估算**，非实测）。另有两个 `Cargo.toml` 与一个 README。

| # | 路径（`apps/weixin-channel/` 起） | 职责 | 估行 |
|---|---|---|---|
| 1 | `src/main.rs` | 子命令 `login` / `run` / `status` / `allow` 分派、信号、装配 | 130 |
| 2 | `src/config.rs` | 常量（4000 字、25 s / 150 s、队列 4 / 180 s、缓冲 4 MB）+ `YUSHAN_WEIXIN_DIR` 覆盖 | 80 |
| 3 | `src/ilink/proto.rs` | 协议类型，纯 serde 无逻辑：`WeixinMessage` / `Item` / 各端点请求响应体 | 200 |
| 4 | `src/ilink/mod.rs` | `IlinkClient`：4 端点封装 + 三个鉴权头 | 240 |
| 5 | `src/ilink/login.rs` | 二维码登录 8 态机（`wait` / `scaned` / `expired` / … / `confirmed`） | 190 |
| 6 | `src/ilink/poll.rs` | 长轮询单飞循环：游标、`longpolling_timeout_ms` 动态调整、退避、`-14` | 150 |
| 7 | `src/turn/argv.rs` | argv 拼装 + id 形状校验（C4）+ spawn 前四条自检 | 70 |
| 8 | `src/turn/reduce.rs` | 行流 → `TurnOutcome`（C1 / C2 / C3） | 150 |
| 9 | `src/turn/mod.rs` | `run_turn`：spawn、读 stdout 与 typing 心跳并发、收尾、`gen` 透传 | 190 |
| 10 | `src/render.rs` | markdown 降级 + 4000 字素簇切分 + 围栏跨段闭合 | 230 |
| 11 | `src/state.rs` | `State`：单文件 JSON、原子写、`flock`、损坏隔离 | 180 |
| 12 | `src/bridge.rs` | 主循环、per-sender 队列、会话粘性判定、命令分派、`gen` 比对 | 270 |
| 13 | `src/outbound.rs` | `send_text`：分段串行发送（同 `context_token`，段间 80 ms） | 110 |

另三个文件：`Cargo.toml`（依赖只有第三方，**不得出现任何 `ys-*`**）、仓根 `Cargo.toml` 的
`members` 增一行 `"apps/weixin-channel"`（本需求对仓根的唯一修改，`Cargo.toml:3-20`）、
`README.md`（运维：登录、白名单、三档退出码、C1–C4 绕法）。

无新下载：`unicode-segmentation` 1.13.3 与 `libc` 0.2.189 已在 `Cargo.lock:1997-1998` 与
`Cargo.lock:834-835`，但对本 crate 是**两个新增直接依赖**。TLS 只用 `reqwest` 默认 native-tls，
与 `adapters/tools-web/Cargo.toml:16-18` 的「不引第二套 TLS 栈」一致。

## 3. 模块依赖图

`main.rs` 是唯一入口，只有它 `tokio::main`。**纯函数层不出现 `async`、不碰 `reqwest`、不碰 `std::fs`
** —— 这是 §5 第一层测试无需 mock 的前提。

```
                     main.rs (bin, #[tokio::main])
                    /      |          |           \
            config.rs   state.rs   bridge.rs   ilink/login.rs
                            |          |             |
                            |          |             └→ ilink/mod.rs ─→ ilink/proto.rs
                            |          |                    ↑
                            |          └→ ilink/poll.rs ────┘
                            |          |
                            |          ├→ turn/mod.rs ─→ turn/reduce.rs  (纯)
                            |          │        └─────→ turn/argv.rs     (纯)
                            |          ├→ render.rs                      (纯)
                            |          └→ outbound.rs ──→ ilink/mod.rs
                            └→ (State 被 bridge / state 共用)
```

| 层 | 模块 | 性质 | 可测性 |
|---|---|---|---|
| 纯函数 | `render.rs`、`turn/reduce.rs`、`turn/argv.rs` | 无 IO、无 async、无网络；入 `&str` / 迭代器，出值 | `#[cfg(test)]` 表驱动单测，零 mock |
| 状态 | `state.rs` | 只有文件 IO；`flock` 与原子写 | 单测用临时目录（`process::id()` + 原子序号） |
| IO | `ilink/*`、`outbound.rs`、`turn/mod.rs` | HTTP 与子进程 | 只能端口级集成测（§5.2） |
| 编排 | `bridge.rs` | 串起全部，唯一持有 `State` 与 `generation` | 集成测 + 变异测试 |
| 入口 | `main.rs` | 子命令、信号、装配；不含业务判断 | 集成测（退出码 / stderr 文案） |

硬约束：`apps/weixin-channel` 是叶子，**不被任何 crate 依赖，自身也不 `use ys_*`**。一旦它
`use ys_runtime`，A′ 就退化成 B 的一半，还白付进程开销。

## 4. 关键类型定义草案

只给签名与一行职责，不写实现。

```rust
// turn/reduce.rs —— 纯函数，C1 / C2 / C3 三处的唯一归约点。
/// 一次 `ys-coding-agent --json` 调用的归约结果；`gen` 由调用方透传，归约器不看。
pub struct TurnOutcome {
    pub gen: u64,                    // 快照自 `run_turn` 入参，bridge 拿回来自查是否已被 `/new` 作废
    pub session_id: Option<String>,  // 首行 `{"id":…,"type":"session"}` 读到的 id；`--resume` 时与入参同
    pub text: String,                // `ModelTextDelta` 累积，`ModelStreamDiscarded` 清空（`ys-event/src/event.rs:52,60`）
    pub usage: Option<Usage>,        // 只取 `RunFinished.usage`（回合累计），**绝不**累加 `RoundUsage`
    pub rounds: u32,                 // 多个终局事件的 `rounds` 相加
    pub stop: TurnStop,              // Completed / Failed / Cancelled / NoOutput / Crashed / StartupFailed
    pub bad_lines: usize,            // 非法 JSON 行计数：跳过不中断，只进日志
}
/// 吃一行 stdout，就地更新缓冲或记终局。
pub fn reduce_line(out: &mut TurnOutcome, line: &str);
/// 子进程退出后收尾：无终局事件 ⇒ `Crashed`（不是 `Failed`）。
pub fn finish(out: &mut TurnOutcome, exit_code: i32);

// turn/argv.rs —— 纯函数。
/// `["--json"] + (resume ? ["--resume", sid] : []) + ["--", prompt]`；`--` 永远显式。
pub fn build_argv(resume: Option<&str>, prompt: &str) -> Vec<String>;
/// 子进程分配 id 的形状校验（C4）；不合形状即丢弃。
pub fn is_valid_session_id(s: &str) -> bool;
/// spawn 前四条自检：prompt 非空、model 已选、resume 形态、id 形状；返首条失败原因（M8）。
pub fn preflight(prompt: &str, model: Option<&str>, resume: Option<&str>) -> Result<(), String>;

// render.rs —— 纯函数。
/// 降级：保留段落 / 围栏 / 列表 / 引用 / H1–H4；剥 CJK 粗斜体、H5–H6、整段图片。
pub fn degrade(md: &str) -> String;
/// 按 limit 个**字素簇**切分，围栏跨段时补闭合与重开；每段可直接 sendmessage。
pub fn split(md: &str, limit: usize) -> Vec<String>;

// state.rs
/// `state.json` 的内存形态，一对键一行、无版本号；未知键忽略。
pub struct State {
    pub base_url: String, pub bot_token: String,
    pub ilink_bot_id: String, pub ilink_user_id: String, pub logged_in_at: i64,
    pub allowed_users: Vec<String>,        // 缺失或空 = **拒绝所有人**
    pub users: HashMap<String, UserState>, // key = from_user_id
}
/// 一个发送者的会话粘性来源 + typing 凭据缓存。
pub struct UserState {
    pub session_id: String,   // `""` = 下条消息开新会话；由子进程首行读回，不现造
    pub context_token: String,// 回复必须原样带回，否则落不到会话
    pub typing_ticket: String, pub ticket_ts: i64,  // 24h TTL 缓存
    pub generation: u64,      // `/new` 或 `/reset` 时 +1；**由 bridge 持有并比较**
    pub updated_at: i64,
}
/// `open(tmp, O_CREAT|O_EXCL, 0600)` → `sync_all` → `rename` → fsync 父目录；解析失败改名 `.corrupt-<ts>` 保留。
pub fn save(dir: &Path, state: &State) -> io::Result<()>;
pub fn load(dir: &Path) -> io::Result<State>;
/// 进程级 `flock(LOCK_EX|LOCK_NB)`；拿不到即退 1 并打印持有者 pid。仅 Unix。
pub struct InstanceLock(());

// ilink/mod.rs
/// 4 端点的薄封装 + 鉴权头；无状态机、无重试（重试归 poll.rs）。
pub struct IlinkClient { /* base_url + bot_token + client + uin */ }
impl IlinkClient {
    /// `getupdates` 长轮询 ⇒ (msgs, buf', 服务端给的 timeout_ms)。
    pub async fn get_updates(&self, buf: &str, timeout_ms: u32) -> Result<Updates, IlinkError>;
    /// `sendmessage`：一条请求只能一个 item，故一次只发一段。
    pub async fn send_text(&self, to: &str, ctx: &str, text: &str) -> Result<(), IlinkError>;
    /// `sendtyping`：`status` 1=TYPING / 2=CANCEL。
    pub async fn send_typing(&self, to: &str, ticket: &str, status: u8) -> Result<(), IlinkError>;
    /// `getconfig` ⇒ `typing_ticket`。
    pub async fn get_config(&self, to: &str) -> Result<String, IlinkError>;
}

// turn/mod.rs —— IO 编排，唯一与子进程接触的地方。
/// spawn 一个回合，并发读 stdout 与发 typing 心跳；`gen` 原样写进结果供 bridge 比对。
pub async fn run_turn(client: &IlinkClient, resume: Option<&str>, prompt: &str, gen: u64) -> TurnOutcome;
```

`TurnOutcome.gen` 是 design.md §1.1 与 review.md §B4 的共同要求：`generation` 的**持有者与比较者
都是 `bridge`**，`run_turn` 只透传，不读不判。

## 5. 测试策略

三层，对应 design.md §7.1 / §7.2 / §7.3。本仓硬约束要求「新模块须能对应 `docs/design.md` §12 的条目」。
「必测」= 阻断合入；「可推迟」= 首个 PR 可缺，须在 PR 描述写明。

### 5.1 纯函数单测（`#[cfg(test)]`，同文件）

落点：`render.rs` / `turn/reduce.rs` / `turn/argv.rs` 各自的 `mod tests`。不建 `tests/` 文件。

| 用例 | 落点 | 靶 |
|---|---|---|
| `RoundUsage{100}` + `RunFinished{usage:100}` ⇒ 100 不是 200 | reduce | M1 |
| delta「AB」+ `ModelStreamDiscarded` + delta「AB」⇒ 「AB」 | reduce | M2 |
| 无终局 ⇒ `Crashed`；`RunFinished{NoOutput}` ⇒ `NoOutput` | reduce | M3 |
| 两个 `RunFinished` ⇒ 正文取最后一个 turn，`usage` 与 `rounds` 相加 | reduce | M1/M3 |
| 非法 JSON 行跳过且 `bad_lines` +1；缓冲超 4 MB 截断 | reduce | M11 |
| 👨‍👩‍👧 / 👍🏽 / 🇨🇳 不被切开；恰好 4000 / 4001 / 空串 / 单块 12000 | render | M4 |
| 代码块跨段：段尾有闭合、下段重开同语言 | render | M5 |
| CJK `**粗**`→`粗`；拉丁 `**b**` 保留；`![img](u)` 整段消失；围栏内 `**` 不动 | render | — |
| argv：无 resume / 有 resume / prompt 以 `-` 开头 | argv | M6 |
| `is_valid_session_id` 拒 `/`、`..`、空格、空串；`preflight` 四条各返不同原因 | argv | C4/M8 |

### 5.2 端口级集成测（`tests/`，spawn 真二进制）

`tokio::net::TcpListener` 手搓极简 HTTP/1.1 mock（4 端点全 JSON），形状照
`apps/coding-agent/tests/headless_contract.rs`（671 行，同类先例）。

| 文件 | 场景 | 靶 | 口径 |
|---|---|---|---|
| `tests/bridge_flow.rs` | S1 最小成功、S6 并发不串、白名单未配置零正文 | M10 | 必测 |
| `tests/sticky_session.rs` | S4 重启续会话、S8 `/new`、S9 `/reset`、S10 jsonl 被删 | M6/M7 | 必测 |
| `tests/render_e2e.rs` | S3 8000 字 ⇒ ≥2 段、每段 ≤4000 字素、围栏完整 | M4/M5 | 必测 |
| `tests/typing.rs` | S2 首 1 次 + 每 25 s、150 s 后停发、终局必发 `status:2`、追问不重置 | M12 | 必测 |
| `tests/startup_fail.rs` | S7 非法 argv ⇒ 「启动失败：<stderr 首行>」而非「异常退出」 | M8 | 必测 |
| `tests/single_instance.rs` | 同 state 目录第二个桥 ⇒ 退 1 + 打印已有 pid | M9 | 必测 |
| `tests/login_expired.rs` | S5 mock 返 `ret:-14` ⇒ 退 3 + stderr 含「登录已失效」 | — | 可推迟 |

临时目录名必须含**进程内原子序号 + `process::id()`**；进程级 env 改写走 `env_lock()` + `EnvRestore`
（`apps/coding-agent/src/test_env.rs` 的形态；本 crate 自建同名模块，不跨 crate 引用）。

### 5.3 变异测试（`scripts/`，脚本化注入）

形态照 `scripts/cancellation-mutation.py`：注入 N 处 bug、跑指定用例、期望变红并给汇总表。

| 注入的 bug | 期望变红 | 靶 |
|---|---|---|
| `RunFinished.usage` 改成累加 `RoundUsage` | 5.1 用量 | M1 |
| 删掉 `ModelStreamDiscarded` 的清空 | 5.1 正文「ABAB」 | M2 |
| 切分改用 `chars()` / 去掉围栏闭合 | 5.1 字素簇 / 围栏 | M4/M5 |
| typing 硬上限去掉或改成按回合重置 | 5.2 `typing.rs` | M12 |
| `generation` 校验去掉 | 5.2 `/new` 竞态 | M6 |
| `--resume` 恒加上 / 恒不加 | 5.2 `sticky_session.rs` | M6 |
| 去掉会话文件存在性检查 / 白名单缺省当允许 | 5.2 S10 / 白名单 | M7/M10 |
| 去掉 `flock` / 启动失败与崩溃共用文案 | 5.2 `single_instance` / `startup_fail` | M9/M8 |

**口径**：脚本本身可推迟（先有用例再写脚本），但每条靶必须在 5.1 / 5.2 有对应用例 ——
否则注入 bug 时无处变红。

## 6. 实现顺序建议

纯函数先行。**前四步不碰网络，不需要真实凭证**。

| 步 | 内容 | 验收信号 |
|---|---|---|
| 0 | 仓根 `members` 加一行；`Cargo.toml` + 空 `main.rs` | `./scripts/cargo-build.sh` 绿；`cargo tree -p ys-weixin-channel` 无 `ys-*` |
| 1 | `turn/argv.rs` + `turn/reduce.rs` + 5.1 前半 | 测试绿；M1/M2/M3 用例齐 |
| 2 | `render.rs` + 5.1 后半 | M4/M5 用例齐；`split` 幂等（`split(join(split(x)))` 等价） |
| 3 | `state.rs`：原子写、损坏隔离、`flock` | 两进程抢同目录 ⇒ 第二个退 1；`state.json` 实测 `0600` |
| 4 | `ilink/proto.rs` + `ilink/mod.rs` + mock 骨架 | 请求体与头逐项对齐 `context.md` §2 表 |
| 5 | `poll.rs` + `turn/mod.rs` + `outbound.rs`：串起 S1 | `bridge_flow.rs` S1 绿；日志出现 `spawn … (新会话)` |
| 6 | `bridge.rs`：粘性 + `/new` `/reset` `/status` + `gen` 比对 | `sticky_session.rs` 全绿（S4/S8/S9/S10） |
| 7 | typing 心跳（按 spawn 计，150 s 上限） | `typing.rs` 绿；日志每 25 s 一行 |
| 8 | `login.rs` + `main.rs` 的 `login` / `status` / `allow` | 真机扫码拿到 `bot_token`；`state.json` 落盘 |
| 9 | 白名单拒绝路径带**绝对路径 + 可复制 CLI**；空白名单启动警告 | 新用户凭一条消息里的提示自助放行 |
| 10 | 5.2 剩余文件 + 5.3 脚本 + `README.md` | 全靶变红；README 含三档退出码表 |

理由：1–2 是纯函数、改动最频繁且零依赖，先钉死 M1/M2/M4/M5；`bridge.rs` 放第 6 步，
因为它的每条行为都要靠 `turn/*` 与 `render.rs` 的输出来断言 —— 先写只能靠 mock 猜。

## 7. 已知易错点

每条一句「做错会怎样」。1–4 来自 review.md P1，其余来自 design.md §4。

1. **`--resume` 前不做落盘存在性检查** ⇒ 会话文件被删时子进程 stdout 全空、退 1
   （`apps/coding-agent/src/sessions.rs:79-89` 只认已存在文件）⇒ 用户每条消息收一次失败（M7）。
   `run_turn` 里先 `is_file()`，不能靠子进程报错后重试。
2. **把「stdout 空 + 退 1」一律报成「执行器异常退出」** ⇒ 配置错误（缺 model、argv 拼错）被伪装成故障，
   真因在 stderr 一行里，用户拿不到可操作信息（M8）。spawn 前桥自己跑 `preflight`。
3. **默认全拒却不给出去路** ⇒ 首次使用死锁。拒绝提示必须带 `state.json` **绝对路径**与一行
   `weixin-channel allow <wxid>`，空白名单启动时 stderr 打一次警告（M10）。
4. **把 `flock` / `SIGTERM` 当无条件可用** ⇒ 写出能编过 Unix、编不过 Windows 的代码而无人发现
   （仓内无 `.github/`，无 CI）。加锁块与信号处理各自 `#[cfg(unix)]`，非 Unix 给 `compile_error!`
   与移植点，不写「能编过但行为错」的 fallback。
5. **把 `RoundUsage` 与 `RunFinished.usage` 相加** ⇒ 用量翻倍（100 变 200），成本统计全错（M1）。
   前者单轮增量、后者回合累计（`crates/ys-loop/src/basic.rs:696-704`）。
6. **`ModelStreamDiscarded` 后不清空正文缓冲** ⇒ 重放后用户看到「ABAB」两份答案且无法撤回（M2）。
   同一原因让「边生成边发」在现有 `--json` 下不可靠 —— 必须缓冲到终局。
7. **只按退出码 75 判断取消** ⇒ `Cancelled` 与 `NoOutput` 共用 75
   （`apps/coding-agent/src/main.rs:2286-2293`）⇒ 用户被告知「本轮没有产出」而非「已中断」（M3）。
8. **过滤链漏掉 `group_id` 为空** ⇒ 群聊里他人发言（`message_type` 同样是 1）被当成一对一消息执行命令。
   `message_type` 是来源类型，`group_id` 是会话归属，两者独立（review.md §B1）。

另两条实现期陷阱：**typing 按「回合」而非整次 spawn 计时** ⇒ 追问场景超 7 次 `status:1`（M12）；
**多个终局事件时提前 break** ⇒ 清单驱动追问产生的后续正文被丢，以**进程退出**为边界（design.md §6 R6）。

## Files

- `docs/design-plans/2026-11-30-weixin-channel.md`（新建）
