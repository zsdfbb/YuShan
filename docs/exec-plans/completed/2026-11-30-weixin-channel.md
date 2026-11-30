# 执行计划 — weixin-channel（微信通道）

- 设计：`docs/arch/weixin-channel/design.md`（648 行）+ `adr-weixin-channel.md`
- 设计计划：`docs/design-plans/2026-11-30-weixin-channel.md`
- 编排方案：`full`
- 形态：本仓新增 `apps/weixin-channel/`，spawn `ys-coding-agent --json`；**不改任何现有 crate**

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|---|---|---|---|---|---|
| U1 | 通道是个只依赖 `reqwest`/`serde`/`libc`/`unicode-segmentation` 的叶子 crate，不 `use ys_runtime`；`render.rs` 是纯函数（降级 + 按字素簇切分 ≤4000，围栏跨段闭合） | `Cargo.toml`, `apps/weixin-channel/Cargo.toml`, `apps/weixin-channel/src/main.rs`, `apps/weixin-channel/src/config.rs`, `apps/weixin-channel/src/render.rs` | — | M | deep |
| U2 | `state.json` 原子写（tmp→sync→rename→fsync 父目录）、`0600`、损坏改名隔离、`flock` 单实例；`generation` 由 bridge 比对 | `apps/weixin-channel/src/state.rs` | U1(hard) | M | deep |
| U3 | iLink 4 端点 + 8 态登录 + 35s 长轮询；游标仅当响应非空才覆盖；`-14` 判 body 业务码（`ret` 或 `errcode`），与 HTTP 401/403 分开 | `apps/weixin-channel/src/ilink/**` | U1(hard) | L | deep |
| U4 | `turn/reduce.rs` 是纯函数：C1 只认 `RunFinished.usage`、C2 `ModelStreamDiscarded` 清空、C3 按终局事件分 `Cancelled`/`NoOutput`；`argv.rs` 必带 `--` 终止符且 `--resume` 前先查 `<sessions_dir>/<id>.jsonl` 存在 | `apps/weixin-channel/src/turn/**` | U1(hard) | L | deep |
| U5 | per-sender 队列 + 全局信号量；子进程必 reap（无孤儿）；`gen` 不等则丢弃出站；回复分段串行发送 | `apps/weixin-channel/src/bridge.rs`, `apps/weixin-channel/src/outbound.rs` | U2(hard), U3(hard), U4(hard) | L | deep |
| U6 | 端口级集成测用 `TcpListener` 手搓 iLink mock（S1–S10），断言走**真二进制**；README 写清登录/白名单/`--json` 绕法 | `apps/weixin-channel/tests/**`, `apps/weixin-channel/README.md` | U5(hard) | M | shallow |

## 拓扑序与并发安排

```
U1 ──┬─→ U2 ──┐
     ├─→ U3 ──┼─→ U5 ─→ U6
     └─→ U4 ──┘
```

- 第一波：U1 单独（它建 crate 骨架与 workspace 成员，其余单元都编不过没它）
- 第二波：U2 / U3 / U4 三路并行（文件集互不相交，各自只依赖 U1）
- 第三波：U5（合并三者）
- 第四波：U6（要先有能跑起来的二进制）

**U1 会创建 U2–U6 名下文件的空占位**（每文件一行 `//`，无内容），使 `mod` 树从第一刻就完整、
`cargo check` 可跑。占位内容不构成所有权：那些文件的**内容**由各归属单元负责，U1 之后不再碰。

## 单元详情

### U1 — crate 骨架 + 纯函数 render

- **涉及文件**：`Cargo.toml`（workspace 成员 +1）、`apps/weixin-channel/Cargo.toml`、
  `src/main.rs`、`src/config.rs`、`src/render.rs`
- **必须做到**
  - `main.rs`：子命令 `login` / `run` / `status` / `allow` 分派；`mod` 树完整；
    Unix 信号（`SIGTERM`/`SIGINT`）收尾钩子
  - `config.rs`：常量（`iLink-App-Id: "bot"`、`channel_version`、`bot_type=3`、
    长轮询 35 s、typing 25 s/150 s、单条 4000 字素）+ 环境变量覆盖
  - `render.rs`：markdown 降级（保留段落/代码块/列表/引用/H1–H4，剥离 CJK 粗斜体与 H5/H6）；
    按**字素簇**切分 ≤4000；切点落在代码块内时段尾补围栏、下段重开同语言
- **不做**：不引 `qrcode`（`qrcode_img_content` 本身就是 URL）、不引 `rand`（用 `RandomState`）、
  **不加 `rustls-tls`**（`adapters/tools-web/Cargo.toml:16` 的硬约束）
- **验证**：`./scripts/cargo-build.sh check -p weixin-channel` 通过；
  `cargo test -p weixin-channel render` 覆盖 👨‍👩‍👧 / 👍🏽 / 🇨🇳、4000/4001/空串/单块 12000、围栏跨段
- **变异靶**：`graphemes()` 改 `chars()` ⇒ 字素用例红；去掉围栏闭合 ⇒ 围栏用例红
- **一句话不变量**：渲染层零 IO、零全局状态，同样输入必得同样字节

### U2 — state

- **涉及文件**：`apps/weixin-channel/src/state.rs`
- **必须做到**：`State` / `UserState` 序列化（字段见 design.md §1.1）；原子写；
  `0600`；解析失败改名 `state.json.corrupt-<ts>` 并重建（**保留**旧文件）；
  `flock(LOCK_EX|LOCK_NB)` 单实例（`#[cfg(unix)]` 隔离）；`session_id` / `context_token` /
  `typing_ticket` / `generation` 存取
- **验证**：`cargo test -p weixin-channel state` —— 原子写后旧内容不残留、损坏文件被改名且新文件可读、
  第二个 `flock` 拿不到锁
- **变异靶**：改成直接覆盖写 ⇒ 损坏隔离用例红；去掉 `flock` ⇒ 单实例用例红
- **一句话不变量**：任何时刻磁盘上的 `state.json` 要么是旧的完整内容，要么是新的完整内容

### U3 — ilink

- **涉及文件**：`apps/weixin-channel/src/ilink/{mod,proto,login,poll}.rs`
- **必须做到**：鉴权头（`AuthorizationType: ilink_bot_token`、`X-WECHAT-UIN: base64(十进制
  random uint32)`、`iLink-App-Id: "bot"`、`iLink-App-ClientVersion: major<<16|minor<<8|patch`、
  `Authorization: Bearer <token>`）；`get_bot_qrcode`（`bot_type=3`）/ `get_qrcode_status`（8 态，
  刷新 >3 次终止，客户端超时一律按 `wait`）/ `getupdates`（游标仅响应非空才覆盖，首次发 `""`）/
  `sendmessage` / `getconfig` / `sendtyping`
- **不做**：不建重试框架（只对网络错误退避 1/2/4 s，上限 3 次）
- **验证**：`cargo test -p weixin-channel ilink` —— 头构造、8 态映射、游标不前进、
  `ret:-14` 与 `errcode:-14` 都判失效、HTTP 401 判另一类
- **变异靶**：游标无条件覆盖 ⇒ 「空响应不推进」用例红；只判 `ret` 不判 `errcode` ⇒ `-14` 用例红
- **一句话不变量**：协议类型只做 serde，不含任何业务判断

### U4 — turn

- **涉及文件**：`apps/weixin-channel/src/turn/{mod,argv,reduce}.rs`
- **必须做到**
  - `argv.rs`：`["--json"] + (resume ? ["--resume", sid] : []) + ["--", prompt]`；
    `resume = sid 非空 && <sessions_dir>/<sid>.jsonl is_file()`；四道前置校验
    （终止符、`--resume` 参数形态、非空 prompt、model 已选）
  - `reduce.rs`：`TurnOutcome { text, usage, rounds, stop, gen, .. }`，C1/C2/C3
  - `mod.rs`：spawn + 逐行读 + 收尾；stdout 空且退非 0 ⇒ 「启动失败：<stderr 首行>」（**不**报「异常退出」）
- **验证**：`cargo test -p weixin-channel turn` —— 无终局 `Ok(())` ⇒ `Crashed`；
  `RunFinished{NoOutput}` ⇒ `NoOutput`；两个 `RunFinished` ⇒ 正文取最后一个、用量相加；
  非法 JSON 行跳过计数不中断
- **变异靶**：`RunFinished.usage` 改成累加 `RoundUsage` ⇒ 双计用例红；删掉清空 ⇒ 「ABAB」用例红；
  去掉 jsonl 存在性检查 ⇒ 连续退 1 用例红
- **一句话不变量**：读流是纯归约，任何字节序列都不 panic

### U5 — bridge + outbound

- **涉及文件**：`apps/weixin-channel/src/bridge.rs`、`src/outbound.rs`
- **必须做到**：长轮询主循环；per-sender 队列（深度 4、等待 180 s，超出即拒）+ 全局信号量；
  **会话粘性三行逻辑**（design.md §3）；`/new` `/reset` 置空 + `generation += 1`；
  `gen` 不等则丢弃出站；typing 心跳（spawn 前起算，25 s/次，全程 150 s 上限，追问不重置）；
  子进程必 reap；`outbound.rs` 分段串行 + 段间 80 ms
- **安全**：`state.json` 无 `allowed_users` ⇒ 拒绝所有消息，提示带**绝对路径** + 可复制 CLI
- **验证**：`cargo test -p weixin-channel bridge` —— 粘性判定、`gen` 丢弃、队列满即拒、
  白名单为空零出站
- **变异靶**：`--resume` 恒加上 ⇒ 「/new 后仍续旧会话」红；去掉 `gen` 比对 ⇒ `/new` 竞态红
- **一句话不变量**：同一 sender 的回合严格串行，不同 sender 互不阻塞

### U6 — 集成测 + README

- **涉及文件**：`apps/weixin-channel/tests/**`、`apps/weixin-channel/README.md`
- **必须做到**：`TcpListener` 手搓 HTTP/1.1 mock，覆盖 S1–S10（design.md §7.2）；
  README 写清登录、白名单配置、`--json` 契约绕法（C1–C3）与平台限制（仅 Unix）
- **验证**：`cargo test -p weixin-channel --test ilink_mock` 全绿；
  `./scripts/par-test.sh` 全仓绿
- **不变**：测试只经进程边界，不 import crate 内部类型（binary crate，本也 import 不到）
- **一句话不变量**：每条集成测都能在无凭证、无网络的机器上跑通

## 全局约束（每个单元都适用）

- 中文注释，**最多一行**；代码标识符英文
- 不引第二套 TLS 栈；`reqwest` 只用默认 native-tls + `json`
- `apps/weixin-channel` **不 `use` 任何 `ys-*` crate**（依赖方向由进程边界保证）
- 临时目录/测试隔离遵循 `AGENTS.md`：目录名含原子序号 + `process::id()`；env 改写走
  `env_lock()` + `EnvRestore`（本 crate 是新 crate，需自建同款小工具）
- 构建用 `./scripts/cargo-build.sh`，全量测试用 `./scripts/par-test.sh`
- 每个单元至少 1–2 条**变异验证**，并把变异证据写进汇报

## 基线

Phase 3.0 用 `scripts/baseline.sh` 建字节级基线；review 靠 `git diff <baseline> -- <files>` 取证。

## 已知风险与处置

| 风险 | 处置 |
|---|---|
| 6 个单元里有 5 个 deep review，成本高 | U2/U3 上下文不重合，不合并；U1 与 U4 都碰契约，仍分开（U4 是纯函数、U1 是骨架） |
| U1 的占位文件被误认为已完成 | review 检查占位是否只剩 `//`；内容由归属单元负责 |
| mock HTTP 手搓出 bug 导致假绿 | U6 必须先让 mock 自己过一条「故意失败」的自检用例 |
| iLink 是无文档的外部协议 | 全部事实以 `tmp/pi-weixin-bridge/src/` 与 `tmp/openclaw-weixin/` 为准，U3 汇报需附 `path:line` |
