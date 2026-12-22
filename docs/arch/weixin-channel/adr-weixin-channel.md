# ADR — 微信通道采用「本仓新 app + spawn `--json`」并保持核心零改动

- **Status**：accepted（2026-11-30，已实现：见 `docs/design-final/ys-weixin-channel.md`；评审结论见 `review.md`）
- **Date**：2026-11-30
- **Deciders**：项目所有者
- **相关**：`docs/arch/weixin-channel/context.md`（§5 形态裁决）、`docs/arch/weixin-channel/design.md`

---

## 背景

希望 YuShan 能连接微信：在微信里给一个 Bot 发消息，驱起 YuShan 的一个回合，结果发回微信。

这件事本仓已有先例：G4「连接飞书」被判为已闭环，理由是**入站由仓外的桥项目负责** ——
`../YuShan-lark-agent-bridge` 每条飞书消息 spawn 一个 `ys-agent --json` 进程跑回合。

微信的技术底座是 iLink HTTP 协议（5 个端点，HTTPS + JSON，无 WebSocket），两块参考实现已存在：
`tmp/openclaw-weixin`（腾讯官方，协议权威）与 `tmp/pi-weixin-bridge`（第三方常驻桥，工程形态参考）。

真正的分歧不是「怎么连微信」，而是**落点**：沿用仓外桥，还是在本仓内长出一个「通道」抽象。

### 决定性事实

`apps/ys-agent/` **没有 `lib.rs`**（binary-only）⇒ 任何 `crates/` 成员都不能依赖它。
所以「在 crate 里写微信 + 让 `ys-agent` 集成」的真实形态是：协议客户端进 crate，
而**驱动逻辑（登录态、会话映射、出站切分、并发、重启恢复）仍要落进 6919 行的 `main.rs`**。

`apps/ys-agent/src/app_loop.rs:227` 的 `run` 有 20 个参数，其中三个把它钉死在 TUI 上
（`Outbound<CodingView>` + 双信道）；唯一可复用的 `run_single_turn` 是私有函数。
真要进程内跑，前置工作是**把 `Wiring` / `AgentFactory` / `run_single_turn` 抽成 lib** —— 那是重构，
不是「加一个 crate」。

---

## 决策

### D1. 形态：本仓新增 `apps/weixin-channel/`，spawn `ys-agent --json`

不选另外两条：

- **纯仓外桥（A）**：与 G4 完全同构、边际成本近乎 0，但它是**另一个仓库**，享受不到本仓的
  `cargo clippy` / `par-test.sh` / 版本对齐。
- **进程内集成（B）**：需要前置重构 6919 行 `main.rs`；且把 `ys-agent` 从「编码 agent」
  变成「多租户聊天守护进程」，与「最小核心」「不做安全」的硬约束冲突。

A′（新 app + spawn）取两边代价小的一边：**新二进制进本仓 workspace，但不改任何现有 crate**。

### D2. 语言：Rust

iLink 只有 5 个端点，最重的活（回合 / 工具 / 会话 / skill）全在 `ys-agent` 一侧。
本仓已有 `reqwest` 0.12。

**硬约束：不引第二套 TLS 栈。** 只用 `reqwest` 默认的 native-tls，绝不加 `rustls-tls`
（同 `adapters/tools-web/Cargo.toml:16-18`）。双 TLS 栈会带来根证书来源不一致与体积膨胀。

⚠️ `../YuShan-lark-agent-bridge/docs/arch/bridge-rust-rewrite/adr-001` 判过「**不重写**飞书桥」。
那条结论**不适用**此处：飞书桥是已运行存量（重写 = 推倒重来），微信是新建（无沉没成本），
且不需要飞书那套卡片/WS/官方 SDK。

### D3. 协议类型落 app 内，**不进 `ys-protocol`**

落点：`apps/weixin-channel/src/ilink/proto.rs`。

明确否掉进 `ys-protocol` —— 那里是**多产品共用的能力平面**，微信是**某一产品的通道**。
出现第二个消费方再上提。

### D4. 不建多通道抽象

`context.md` 已判「只有 YuShan 一家 ⇒ 可能是有意的过度抽象」。设计评审时复核了三个候选：

- 候选 B 提出 `Messenger` / `TurnRunner` 两个 trait，但其自述的唯一消费者是**测试替身**。
  测试替身不需要 trait —— `#[cfg(test)]` 换 impl 或端口级集成测即可。
- 复刻 OpenClaw 的 `ChannelPlugin` 宿主契约被明确否决：第二个通道（Telegram）的运输（WS）、
  消息形态、鉴权与长轮询**零重叠**，抽象出来会是一个带 6 个 `Option` 的空 `send/recv`。

**真要加通道时**：`render/` 与 `turn/` 本来就是通道无关的，直接 `mod` 复用即可，不需要提前抽象。

### D5. C1–C3 各自绕，不修 `--json` 契约

| 缺陷 | 绕法 |
|---|---|
| C1 `RoundUsage` 是单轮增量，`RunFinished.usage` 才是累计 | 只认 `RunFinished.usage` |
| C2 `ModelStreamDiscarded` 后模型从头重发 | 缓冲 delta，见 discarded 清空，终局才发 |
| C3 退出码 75 兼表 `Cancelled` 与 `NoOutput` | 读终局事件区分，退出码只作交叉校验 |
| C4 argv 形状 | 校验后拼接（`--json` 首 token、显式 `--`、id 形态正则） |

**不修契约的理由**：修它要动 `docs/design-final/headless-worker-contract.md` 的 I1–I11，
属另一个需求。绕法已被 `-p` 模式的 `PrintBuffer` 验证过（`main.rs:484-500`），桥侧照搬同一语义。

结论写进 `apps/weixin-channel/README.md`，让下一个消费者不必重新踩。

### D6. 安全边界在 weixin-channel 侧：**默认全拒**

> **已由 ADR-0078 替换（2026-12-02）**：现为默认不校验、`run --allow-list` 显式开启。
> 以下保留原始理由，仅作为什么当初这样定的记录。

`state.json` 无 `allowed_users` ⇒ 拒绝所有消息并提示如何配置。

与参考实现**相反**：`pi-weixin-bridge` 未配置时 `allowed=true, admin=true, permission="full"`。
对「能给 bot 发消息即可在你机器上执行命令」的场景，默认允许是不可接受的默认值。

⚠️ A′ 是**独立进程**，有自己的信任边界 ⇒ **不能指望 `ys-agent` 侧兜底**。

### D7. 审批恒 `AutoApprove`

`ys-agent` 侧已硬编码 `AutoApprove`（`apps/ys-agent/src/main.rs:1092`），
且 YuShan 无 sandbox CLI 面 —— 在微信里做逐条确认只是**假审批**。沿用飞书桥同一结论。

### D8. `/stop` 只能是整回合

`SIGTERM` 不硬杀：agent 等价于一次预算到点，回合在轮边界以 `Cancelled` 收场、退出 75。
桥给 10s 宽限再 `SIGKILL`（早杀会留半写会话文件）。

**这是 A′ 相对进程内集成的唯一实质能力差**，已记为重开条件之一。

### D9. 单实例：`flock`，不是 pid 文件

`<state>/instance.lock` + `flock(LOCK_EX|LOCK_NB)`。崩溃残留的 pid 文件会永久阻塞启动，
而「pid 是否存活」判定有 PID 复用问题；`flock` 随进程退出自动释放。

### D10. 默认续上一次会话；`/new` 或 `/reset` 才换

`state.json` 里存在该发送者的 `session_id`、且对应 jsonl 存在 ⇒ 每条普通消息都带
`--resume <id>`；`/new` 或 `/reset` 把它置空 ⇒ 下一条不带 `--resume`，子进程分配新 id。

**为什么默认续**：通道的价值就是「跨消息记得上文」。每次从零开始等于把 agent 当无状态 CLI，
用户得反复重述路径与意图 —— 那不是通道，是远程输入框。

**否决「每条消息都开新会话」**：若选它，第二句「刚才那个报错还在吗」拿不到上文，
回答必然跑偏；S1 也退化成单轮问答。

**否决「显式 `/resume` 命令」**：默认已是最常见意图，加命令只是把默认成本转嫁给每条消息。

**已知代价**：用户忘了 `/new` 会把上个任务的上下文带进无关问题。
用 `/status` 显示当前 `session_id` 与消息数，使「串味」可发现。

### D11. `YUSHAN_SESSIONS_DIR` 独占

设为 `<state>/sessions`。理由：`JsonlSession` **无文件锁**（`ys-session` 内无 `flock`；桥自身的 `state.rs` 有）。
独占目录 + 同 sender 串行 + session id 不复用 ⇒ 结构上不可能并发写同一文件。

**session id 由子进程分配，桥只读回**（从首行 `{"type":"session","id":…}`），不自行构造形状。

---

## 后果

### 正面

- **`crates/` 零改动**：A′ 的边界是那份已冻结的 `--json` 契约，不新增跨 crate 耦合。
- **故障隔离**：桥崩不影响 agent，agent 崩不影响登录态；改 iLink 代码只重启桥。
- **可测试**：与 `apps/ys-agent/tests/headless_contract.rs` 同形，端口级 mock 即可覆盖 S1–S6。
- **定位清晰**：agent 还是 agent，通道还是通道。下一个 Discord / Slack 走同一条路。

### 负面（必须接受）

- **每回合冷启动 —— 已实测 p50 ≈ 1.1 s**（`design.md` §13.4）：从 `spawn` 到子进程分配会话 id；
  临时 HOME 仅 `auth.json` 时 ≈ 0.48 s。这**越过**了 `context.md` §5.6 自己定的 500ms 重开阈值，
  但本 ADR 判它单独不足以转 B（需前置重构 6919 行 `main.rs`），且设计侧已采取两条缓解
  （typing 在 `spawn` 前发、启动耗时进日志）。不做进程池：池化破坏一次性语义 + 需自管 session 独占。
  另测得 `--json` 在启动期**同步**拉 `/v1/models`（`main.rs:2882-2891`，超时 5s）是抖动主因，
  且对桥是白付的 —— 本 ADR 不改它（属核心侧），但列为潜在优化点。
- **无流式**：C2 强制缓冲到终局 ⇒ 长任务期间零正文，只有 typing。
- **`/stop` 不能在回合中途精确收手**：只能杀整回合。
- **多终局事件的处理边界是「进程退出」**而非「首个终局事件」—— 因为 `--json` 一次调用可能
  跑多个追问回合（`main.rs:2236-2270`）。这要求子进程**一定**退出，靠 `SIGKILL` 兜底。
- **`state.json` 单文件全量写**：稳态 < 100 KB 可接受，但用户数增长时是 O(n) 写。
  已设 2000 用户上限。

### 中性

- **零真实新增依赖**：`unicode-segmentation` 已在 `Cargo.lock`（1.13.3），加进 `Cargo.toml` 不产生新下载。
  **不引 `qrcode`**：`qrcode_img_content` 本身就是 URL，打印链接已可用
  （`tmp/openclaw-weixin/src/auth/login-qr.ts:278-288` 的渲染失败分支就是只打印 URL）。
  **不加 `rand`**：`X-WECHAT-UIN` 用 `RandomState`。

---

## 重开条件

按优先级：

1. **`/stop` 中途打断成为刚需** —— 用户不能接受「只能杀整回合」⇒ 转进程内集成（B）。
2. ~~实测启动成本 > 500ms 且逐消息可感知~~ ⇒ **已触发（p50 ≈ 1.1 s）**，但**单独不转 B**：
   1.1s 在人类打字节奏下尚可接受，而转 B 需前置重构。与第 1 或第 3 条同时成立时才转。
3. **出现「回合中必须流式回传」的真实需求** ⇒ 转 B；⚠️ **需先修 `ModelStreamDiscarded` 重放**，
   否则流出去的半句无法撕回。
4. **多终局事件成为常态**（用户普遍用清单驱动追问）⇒ 进程边界语义开始碍事，转 B。

## 不再有否决项

原 Q12（ClawBot 插件是否开通）已解除：插件对所有用户开放，启用路径「我 → 设置 → 插件」。
剩下的唯一前置是**每个 ClawBot 只绑一个微信用户、只能连一个 agent 实例** ——
已绑其它 agent 时需先解绑，否则登录拿不到 `bot_token`。
