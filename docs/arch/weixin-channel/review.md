# weixin-channel 设计评审（arch-validate）

对象：`design.md`（787 行）+ `adr-weixin-channel.md`（174 行）+ `context.md`（352 行）
基线：HEAD `d1bf097`
方法：逐条核验文档里的**事实性断言**（跑代码 / 查依赖树 / 读源码），再做可行性、
简洁性、过度设计与故障模式分析。凡实测推翻文档的，标 P0/P1 并给出改正。

**原计划由独立 subagent（`sa12.5`）出这份评审，它在第 60 轮因模型侧网络错误
（`HTTP request failed … opencode.ai/zen/go`）失败退出、未写文件。本文件由主线补做。**

> 评审针对的是**重排前的 `design.md`**（旧编号 §1–§14）。该文档已按新版 `arch-design` 模板
> 重写为 §1–§12，文内引用的旧编号已失效。旧→新对照：旧 §4 数据流 → 新 §3；
> 旧 §6.4 归约 / §6.5 argv → 新 §8 D5；旧 §7.3 子进程 / §7.4 锁 / §7.6 启动契约 → 新 §8 D8 / D9 / §2；
> 旧 §8 会话 → 新 §1.1–§1.2、§3、§8 D10–D11；旧 §10 安全 → 新 §8 D6；旧 §12 测试 → 新 §7；
> 旧 §13.1 / §13.4 风险与实测 → 新 §6 / §5 / §11。

---

## 结论

**设计可用，可进入实现**，但有 **4 条 P1** 需先修，其中 A1、A2 会直接导致运行期错误
或错误的安全行为。**A′ 形态的裁决在实测后依然成立**，且比设计文本假设的更稳 ——
`SIGTERM` 实测**能**产出 `RunFinished{Cancelled}`，§13.1 对「只能硬杀、丢终局」的顾虑偏保守。

| 级别 | 条数 | 主题 |
|---|---|---|
| P0 | 0 | 无阻塞性错误 |
| P1 | 4 | `--resume` 前置条件、启动失败无终局、白名单默认值的 UX 死锁、`flock` 跨平台 |
| P2 | 5 | 群聊过滤依据、依赖声明、追问与 typing 交互、`generation` 归属、文档指针 |

---

## P1（实现前必须落到设计里）

### A1. `--resume` 要求 `{id}.jsonl` **已存在**，全新会话的首次追问会裸退 1

`apps/coding-agent/src/sessions.rs:79-89`：

```rust
let by_id = dir.join(format!("{id_or_path}.jsonl"));
if by_id.is_file() { return Ok(by_id); }
...
Err(format!("找不到会话：{id_or_path}"))
```

设计 §6.5 / §8 的流程是「从首行会话记录拿到 id ⇒ 下回合 `--resume <id>`」。
但**若某回合没有落盘任何 jsonl**（例如回合在 `UserMessage` 之后立刻 `Failed`，
或首行会话记录的 id 对应文件尚未 flush），下一回合 `--resume` 会命中 `Err`，
**stdout 完全为空、退 1**（本次实测确认）。

设计 §9 已写了「`--resume` 文件不存在 ⇒ 丢弃 id，按新会话跑」，但**只在失败表里**，
§6.5 的 argv 拼装与 §8 的持久化都没有这条前置校验。**需在 `run_turn` 里做落盘存在性检查
（`<sessions_dir>/<id>.jsonl` `is_file()`），而不是等子进程报错后重试。**

### A2. 启动期失败**不产生任何 JSON 事件**，桥不能「读完 stdout 再判断」

实测（`target/release`，v0.0.2）：

| 输入 | stdout | stderr | 退出码 |
|---|---|---|---|
| `--json --resume 1999999999_000000000 -- hi` | **空** | `找不到会话：…` | **1** |
| `--json --stats`（无 `--`） | **空** | `Error: "--json 需要一个任务参数…"` | **1** |

⇒ 桥若按「读 stdout 到 EOF，找不到终局事件就当崩溃」处理，会把**配置错误**误报成
「执行器异常退出」，用户拿不到可操作信息（真正的错在 stderr 一行里）。
**需在 §7.6 明确：`spawn` 之前桥自己校验 §6.5 四条**（`--` 终止符、`--resume` 的参数形态、
非空 prompt、model 已选）；子进程回 1 且 stdout 为空 ⇒ 直接把 stderr 首行回给用户（而不是
「异常退出」）。已在 §9 补了一行，但 §7.6 的启动契约里还没写。

### A3. 安全默认全拒 + `/status` 只能看 = **首次使用死锁**

§10 决定「`state.json` 无 `allowed_users` ⇒ 拒绝所有消息并提示配置」（这条**方向正确**，
是刻意与 `pi-weixin-bridge` 的「未配置即放行 + full 权限」相反）。但 §7.4/§9 里，
配置白名单要**手工编辑 `state.json`** 或改 CLI。风险：

1. 用户在微信里发消息 → 被拒 → 提示去改配置 → 用户不知道 `state.json` 在哪
   （§10 没规定「拒绝提示里必须带绝对路径」）。
2. `state.json` 是 `0600` 单文件、无 schema 文档面向用户（`README.md` 才面向运维）。

**建议**：拒绝提示必须含**绝对路径**与**一行可复制的 CLI**（`weixin-channel allow <wxid>`），
且 `run` 启动时若白名单为空，**stderr 打一次醒目警告**（不进 stdout，不阻塞启动）。
这不是放宽安全，是让「安全默认」可用。

### A4. `flock` / `SIGTERM` 是 Unix-only，设计写成了无条件依赖

§7.4 全部押在 `flock(LOCK_EX|LOCK_NB)`，§7.3 押在 `SIGTERM` + 10s 宽限。两者都是 Unix 语义。
本仓并非从未考虑 Windows —— `crates/ys-tui-coding/src/run.rs:152,157` 就有 `#[cfg(windows)]`
分支，说明**代码层面是跨平台的**。但本仓**没有 CI**（无 `.github/workflows/`），
所以 Windows 上的编译错不会被自动拦住。

⇒ 不是「必须做 Windows 支持」，而是：**§7.3/§7.4 应各加一句「仅 Unix；Windows 走
`LockFileEx` / `TerminateProcess`，待需要时」**，避免实现者写出能编过 Unix、编不过 Windows 的代码
却不自知。`flock` 依赖 `libc`，而 `libc::flock` 本身在 Windows 上就不存在。

---

## P2（建议改，不阻塞）

### B1. 群聊过滤的依据缺了一层

设计 §4 的过滤只有一步 `message_type == 1`（第 190 行）。但 **`group_id` 非空才是群聊**，
而 `message_type` 是消息来源类型（1=USER / 2=BOT），`group_id` 是会话归属，**二者独立** ——
群里别的用户发言时 `message_type` 同样是 1。`WeixinMessage` 有 `group_id` 字段
（`context.md:65` 已列出）。

⇒ §4 的过滤链需补一条 **`group_id` 为空**。本需求范围本就排除群聊（`context.md:149`），
所以这个过滤是**必需的，不是可选的**。

### B2. 「零真实新增依赖」表述过强

`unicode-segmentation` 在 `Cargo.lock` 里是因为 **`ratatui` / `crossterm`**（经 `ys-tui-coding`），
而不在 `weixin-channel` 的父依赖链上。加进 `apps/weixin-channel/Cargo.toml` 不会触发
新下载（版本 1.13.3 已被锁定），但它是**新增的直接依赖**，应写成
「无新下载，但新增两个直接依赖（`unicode-segmentation`、`libc`）」。

### B3. 追问回合与 typing 心跳的交互没定义

§6.3 的 typing 心跳「每 25s，上限 150s」是按**单回合**写的。但 `--json` 一次调用
可能跑**多个追问回合**（§13.1 第 6 条自己指出来了）。追问时 typing 该不该重发？
150s 上限是按进程算还是按回合算？—— 需明确「按进程（整次 spawn）算，追问不重置」。

### B4. `generation` 的归属地在接口层不清楚

§5 的 `State` 里有 `generation`，§7.2 说「`/new` 递增 `generation` 防竞态」，
但**谁持有、谁比较**没写（是 `bridge` 的比较，还是 `run_turn` 的回调参数）。
需在 §5 的签名里体现（例如 `run_turn(..., gen: u64)` + 返回体带 `gen`，由 bridge 比对后决定是否落盘）。

### B5. 两处文档指针需同步修正（非本设计的问题，但会被本设计引用）

- `docs/design-final/headless-worker-contract.md:13` 与 `apps/coding-agent/README.md:289`
  都写 `{"type":"session","id":…}`，**实测是 `{"id":…,"type":"session"}`**。
- 建议在实现该通道时顺手修这两处（一行改动），否则下一个集成方还会踩。

---

## 已被实测**证实**的断言（不用改，但值得记进文档）

以下几条我从「设计声称」升级为「已验证」，都写在 `design.md` §12.2 的表里：

1. **`SIGTERM` 于回合中途 ⇒ 仍产 `RunFinished{"stop_reason":"Cancelled"}`、退 75**。
   这比 §13.1 假设的「只能杀、丢终局」好 —— `/stop` 拿到的是**干净终局**，
   部分正文也能拿到（`usage` 为 0 是因为 3 秒内没跑完一轮）。
2. **`--json --` 与 `--json` 的差别是硬性的**：`--json --stats`（无 `--`）直接退 1；
   `--json -- --stats` 则把 `--stats` 当 prompt。C4 的「终止符必须显式」成立。
3. **`--resume` 同时接受 id 与路径**（`sessions.rs:79-89`），设计 §6.5 的两种形态都对。
4. **依赖前提成立**：`unicode-segmentation` 1.13.3 与 `libc` 0.2.189 均已在工作区依赖树内。

---

## 过度设计检查（结论：没有明显的）

- 明确**没做**：多通道抽象（`Messenger`/`TurnRunner` trait）、三套状态机、进程池、daemon、
  `qrcode` 渲染依赖、第二套 TLS 栈。每一条都给了否决理由，且理由**是「当前不需要」
  而不是「以后可能要」**（后者才是过度设计的正确形态反过来用错）。
- 13 个文件 / ≈2170 行对 7 个 iLink 端点 + 一次 spawn 而言**偏大但不虚**：
  最大两块是 `proto.rs`（纯类型）与 `reduce.rs`（纯函数），都可单测，符合本仓
  「纯逻辑外提、IO 层薄」的既有风格。
- 唯一可疑的是 §6.1 的 markdown 降级（保留段落/代码块/列表/引用/H1–H4，
  剥离 CJK 粗斜体与 H5/H6）：规则数量多、边角多。但它**是需求本身**
  （微信不吃 markdown），不是设计自行加的抽象，且是纯函数可表驱动测试。

---

## 故障模式（补设计 §9 未覆盖的三条）

| 情形 | 现状 | 建议 |
|---|---|---|
| `state.json` 与 `YUSHAN_SESSIONS_DIR` 指向同一磁盘满 | 未定义 | 写盘失败已降级，但会话落盘失败会让 `--resume` 永久失效 ⇒ 应告警 |
| 同一 `wxid` 连发 10 条 | §7.1 **已覆盖**：队列深度 4、等待 180s，超出即拒 | — |
| 桥被 `SIGKILL`（非 `SIGTERM`） | 子进程成孤儿 | **未覆盖**。§7.3 只有 `kill_on_drop` 兜底，那只桥正常退出有效。建议：子进程落 pid 到 `state.json`，下次启动时检测遗留 pid |

---

## 一票否决项（Q12，仍未解决）

**Q12 = 微信账号是否已开通 ClawBot 插件。** 本次查证得到可执行结论（`context.md` 只写
「未确认」，没有给出**怎么确认**）：

- 路径「我 → 设置 → 插件」；**iOS 与安卓均有**（安卓为使用者实机确认）。
  社区资料提到的 iOS 8.0.70+ 下限在安卓上**未核实**，不应当成安卓的版本门槛。
- 每个 ClawBot **绑定一个微信用户、只能连一个 agent 实例**。
- 本机 `~/.pi-weixin-bridge` 不存在，说明从未配对过（`tmp/` 下的参考实现也无凭证）。

⇒ **验证成本**：一台装了微信的手机（iOS 或安卓均可），扫一次码（`get_bot_qrcode` →
`get_qrcode_status` 轮询至 `confirmed` 拿 `bot_token`）。若「设置 → 插件」里没有
ClawBot 条目，就是未被放量，**整个需求验收无法进行**。

**建议**：把这条写进 `context.md` 的 Q12 而不是只写「未确认」，并明确「实现可以先做，
验收必须等这台设备」。
