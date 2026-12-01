# ys-weixin-channel

把微信（ClawBot 插件）接到 YuShan：长轮询 iLink，把每条消息变成一次
`ys-coding-agent --json` 子进程调用，再把结果降级成纯文本分批发回微信。

**不改动任何 `crates/`** —— 它与 agent 只通过进程边界（argv + env + stdout）耦合。

## 1. 前置

- Rust 1.88+，**仅 Unix**（`flock` 与 `SIGTERM` 是 Unix 语义；非 Unix 目标编译期报错）
- 微信 App 8.0.70+，且已启用 **ClawBot 插件**（路径「我 → 设置 → 插件」，iOS 与安卓均有）
- **每个 ClawBot 只绑一个微信用户、只能连一个 agent 实例**。该微信号已绑 OpenClaw 等
  其它 agent 时，先解绑，否则登录拿不到 `bot_token`

## 2. 构建与登录

```bash
cargo build -p ys-weixin-channel
./target/debug/ys-weixin-channel login
```

`login` 把 `qrcode_img_content`（**是个 URL**，形如 `https://ilinkai.weixin.qq.com/ilink/q/<id>`）
编成二维码直接画在终端，手机微信扫它即可；同时始终打印 URL 一行 —— 终端画不出码、
被遮挡或输出被重定向时用它兑底。
扫码状态机 8 态：`wait` / `scaned` / `confirmed` / `expired` / `scaned_but_redirect` /
`need_verifycode` / `verify_code_blocked` / `binded_redirect`。
二维码过期会自动重拉，**重拉超过 3 次**则终止。客户端超时一律按 `wait` 处理。

登录成功后 `bot_token`、`ilink_user_id`、`base_url` 落到状态文件。

装到 `~/.local/bin`（而不是跑 `target/debug`）：

```console
$ ./scripts/install.sh weixin-channel            # 构建 release 并安装
$ ./scripts/install.sh weixin-channel --dry-run  # 只看计划
$ ./scripts/install.sh weixin-channel --uninstall
```

脚本装完会检查 PATH 里的 `ys-coding-agent`：缺了只提示、不代装。
`run` 启动时若仍找不到它，会直接打一行错误退 1（不进轮询）。

## 3. 白名单：默认全拒

**`state.json` 里没有 `allowed_users` 或为空 ⇒ 拒绝所有人。** 这是刻意的默认值。

```bash
./target/debug/ys-weixin-channel allow wxid_xxxxxxxx
./target/debug/ys-weixin-channel status
```

状态目录默认 `~/.ys-weixin-channel`，用 `YS_WEIXIN_CHANNEL_STATE_DIR` 覆盖。目录内有：

| 文件 | 内容 |
|---|---|
| `state.json` | 凭证、白名单、每用户的会话粘性与 `generation`。权限 `0600`，原子写 |
| `state.json.lock` | 单实例锁（`flock`）。第二个实例会直接退出并打印已有 pid |
| `state.json.corrupt-<ts>` | 解析失败时隔离出的旧文件，**保留供人工检查** |
| `bridge.log` | 运行日志 |

## 4. 运行

```bash
./target/debug/ys-weixin-channel run
```

环境变量：

| 变量 | 作用 |
|---|---|
| `YUSHAN_MODEL` | **选模型的唯一通道** —— argv 层没有 `--model` |
| `YUSHAN_SESSIONS_DIR` | 会话目录覆盖（默认 `~/.yushan/sessions`），用于判断 `--resume` 的目标是否存在 |
| `YS_WEIXIN_CHANNEL_STATE_DIR` | 状态目录覆盖 |

## 5. 会话行为

- **默认续上一次会话**：同一个微信用户连发几句，除第一句外都带 `--resume <上一轮 id>`
- `/new` 或 `/reset` ⇒ 换新会话（置空 `session_id`、`generation += 1`，旧回合的结果被丢弃）
- `/status` ⇒ 会话 id、generation、白名单人数
- `/pwd` ⇒ 当前工作目录；`/cd <dir>` ⇒ 换目录（写进该用户的 `cwd`，影响之后 spawn 的 agent）
- `/ping` ⇒ 跑一次 `ys-coding-agent --version`，验证二进制可用（**不花 API 调用**）
- `/help` ⇒ 列出全部命令
- **没有 `/model`**：`--json` 的事件信封不带模型名，桥报不出真值就不报
- **没有 `/resume` 命令** —— 续会话是默认行为，不需要显式命令

`/cd` **不做路径白名单**：能发消息给这个 ClawBot 的人可以在任意目录下驱动 agent。
沙箱与权限按本仓硬约束归上层项目，白名单是唯一的门。

`--resume` 前会检查 `<sessions_dir>/<id>.jsonl` 是否存在。不存在（例如被手工删掉、
或上一回合没能落盘）就静默开新会话，不会让每条消息都退 1。

## 6. 与 `--json` 的四条契约

桥不改 agent 的任何输出字节，以下四条是它绕开限制的方式：

| 编号 | 契约 | 桥怎么做 |
|---|---|---|
| C1 | `RoundUsage` 是**单轮增量**，`RunFinished.usage` 才是回合累计 | 只认后者，绝不累加前者 |
| C2 | `ModelStreamDiscarded` 表示本轮增量作废、将重发 | 见到即**清空**已累积正文 |
| C3 | `Cancelled` 与 `NoOutput` **退出码同为 75** | 按终局事件的 `stop_reason` 分派，不看退出码 |
| C4 | argv 必须有 `--` 终止符 | prompt 之前恒插 `--` |

**实测的坑**：

- `--json --stats`（没有 `--`）⇒ 直接退 1，stdout 空
- `--json -- --stats` ⇒ 把 `--stats` 当 prompt，正常执行
- 启动期失败（配置错、`--resume` 目标不存在）⇒ **stdout 完全为空**，错误只在 stderr 一行。
  桥因此把「stdout 空 + 非 0 退出」报成「启动失败：<stderr 首行>」，与「执行器崩溃」分开

## 7. 日志与长度限制

| 项 | 值 |
|---|---|
| 单条文本上限 | 4000 字素簇（按字素切，`👨‍👩‍👧` / `👍🏽` / `🇨🇳` 不会被切开） |
| 代码块跨段 | 段尾补 ``` 闭合，下段重开同语言 |
| typing 心跳 | `spawn` 前先发一次，之后每 25 s；**整次 spawn 累计 150 s 后停发**，追问不重置 |
| 单 sender 队列 | 深度 4，等待上限 180 s，超出即回「排队过多」 |
| 全局并发 | 4 |
| 入站单条 | ≤ 256 KB（超出截断） |

## 8. 已知限制

- **不支持文件与图片收发**。`ImageItem` / `VoiceItem` / `FileItem` / `VideoItem` 在
  `src/ilink/proto.rs` 里都是空结构体（无字段），`inbound_text` 只取 `text_item` ——
  用户发图片或文件会**静默无响应**；出站也只发文本。
- 群聊一概忽略（`group_id` 非空即排除）
- 审批恒为 `AutoApprove` —— 这是 `ys-coding-agent` 在 `-p`/`--json` 下的既有行为，桥无法干预
- 不支持中途打断单个回合（`/stop` 之类），只能整回合杀；`SIGTERM` 会拿到干净的 `RunFinished{Cancelled}`
- 真发 HTTP 的部分路径（非 2xx 映射、长轮询超时转空、`redirect_host` 换主机）目前只有
  等价物测试，没有直连集成测 —— 见 `tests/` 与 `docs/arch/weixin-channel/design.md` §7
