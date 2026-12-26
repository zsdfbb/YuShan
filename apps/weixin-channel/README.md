# ys-weixin-channel

**在手机微信里用本机的 `ys-agent`。**

你发一条微信，它收下来，在本机起一个 agent 回合去干活，再把结果发回微信。人在外面、
只有手机的时候，也能让家里的机器读代码、跑测试、查资料。

```
微信  ──► ys-weixin-channel ──► ys-agent --json ──► 你的工作目录
      ◄──（纯文本分批发回）◄───── stdout 事件流 ◄──────────
```

它本身不含任何模型调用能力，也不改动 `crates/` —— 与 agent 只经进程边界
（argv + stdout）耦合，所以 agent 升级它不用跟着编。

---

## 1. 前置条件

| 项 | 要求 |
|---|---|
| 系统 | Unix（`flock` / `setsid` / `SIGTERM`）或 Windows（`LockFileEx` / `taskkill /T` / Ctrl+C）；见 [`docs/design-final/windows.md`](../../docs/design-final/windows.md) |
| Rust | 1.88+ |
| 微信 | App 8.0.70+，且已启用 **ClawBot 插件**（路径「我 → 设置 → 插件」，iOS / 安卓均有） |
| agent | PATH 里要有 `ys-agent` —— 它是运行期依赖 |

**一个 ClawBot 只绑一个微信用户、只能连一个 agent 实例。** 该微信号已绑 OpenClaw 等
其它 agent 时，先解绑，否则登录拿不到 `bot_token`。

## 2. 安装

```console
$ ./scripts/install.sh weixin-channel            # 构建 release，装到 ~/.local/bin
$ ./scripts/install.sh weixin-channel --dry-run  # 只看计划
$ ./scripts/install.sh weixin-channel --uninstall
```

装完脚本会检查 PATH 里的 `ys-agent`：缺了只提示、**不代装**。这条检查很重要 ——
`run` 启动时找不到它就直接退 1，不进轮询。

也可以从源码直接跑（开发时）：

```console
$ cargo build -p ys-weixin-channel
$ ./target/debug/ys-weixin-channel login
```

## 3. 登录配对

```console
$ ys-weixin-channel login
```

它把服务端下发的 `qrcode_img_content`（**是个 URL**，形如
`https://ilinkai.weixin.qq.com/ilink/q/<id>`）画成二维码直接显示在终端，手机微信扫它即可。
同时**始终打印 URL 一行** —— 终端画不出码、被遮挡或输出被重定向时用它兜底。

扫码状态机 8 态：`wait` / `scaned` / `confirmed` / `expired` / `scaned_but_redirect` /
`need_verifycode` / `verify_code_blocked` / `binded_redirect`。

- 二维码过期会**自动重拉，超过 3 次**则终止
- 客户端超时一律按 `wait` 处理，不会误报失败
- 手机让你输数字时，在终端**输入后回车**，数字随下一次轮询发出；输错会再问一次
- 数字错得太多（`verify_code_blocked`）会换一张码重来，仍受 3 次上限约束
- 这个 ClawBot 已绑过别的 agent 实例时报 `binded_redirect`，先解绑再登

登录成功后 `bot_token`、`ilink_user_id`、`base_url` 落到状态文件，之后不用重复登录。
**同时把扫码者自己写进白名单**（幂等，重复登录不会重复追加）。

**登录成功即直接进入长轮询**，不用再手动起一次 `run` —— 终端里看到「登录成功」
之后立刻就能在手机上发消息。`login` 接受与 `run` 相同的两个开关：

```console
$ ys-weixin-channel login --allow-list    # 配完直接带白名单校验跑起来
$ ys-weixin-channel login --allow-shell   # 配完直接带 /shell 跑起来
```

`Ctrl-C` 退出后凭证仍在，下次用 `ys-weixin-channel run` 起（不必再扫码）。
若 PATH 里没有 `ys-agent`，`login` 仍会保存凭证、然后退 1 并提示 ——
装好 agent 之后 `run` 一次即可。

## 4. 白名单：默认不校验，可选开启

`run` **默认不校验白名单** —— 谁给这个 ClawBot 发消息，谁就能用。
理由：协议上每个 ClawBot 只绑一个微信用户、只连一个 agent 实例，
能做隔离的是这层绑定，而不是一份要手工维护的名单。

需要额外一道门时显式开启：

```console
$ ys-weixin-channel run --allow-list        # 开启校验：名单外的人被拒
$ ys-weixin-channel allow o9cq...@im.wechat # 加人
$ ys-weixin-channel status                  # 看名单内容
```

开启且名单为空时，`run` 会在 stderr 警告一次 —— 那种状态所有人都会被拒。

**名单填的是 `from_user_id`**，形如 `o9cq809Tyaljq80Vew6I5hvQN8mc@im.wechat`
（你自己的可以在 `status` 的 `ilink_user_id` 或 `bridge.log` 里找到）。
协议里没有微信号 / 昵称字段，所以**填不了微信号**。

**安全提醒**：不开启校验时，`/cd` 也不做路径限制 —— 能给它发消息的人可以在任意
目录下驱动 agent。所以**不要把这个 ClawBot 分享给别人**；要分享就先开 `--allow-list`。
沙箱与权限按本项目硬约束归上层（[seabox](https://github.com/zsdfbb/seabox)）。
**桥每次 spawn 都给 agent 带 `--no-sandbox`**（子进程默认关命令沙箱）—— 这是固定行为，
没有桥侧开关；要让模型侧命令受沙箱约束，别经微信通道。

## 5. 运行

```console
$ ys-weixin-channel run
$ ys-weixin-channel run --allow-list    # 额外开启白名单校验
$ ys-weixin-channel run --allow-shell   # 额外开启 /shell（任意命令执行）
```

已登录时用它启动；**首次仍然用 `login`**，它扫码成功后就地进轮询。
两个开关本身也是**运行期开关**：`run` 的开关状态不落盘，换开关就是重启一次。

长轮询 iLink（35 s 一轮），收到消息就 spawn 一个 agent 回合。按 `Ctrl-C` 或发 `SIGTERM`
退出 —— 若正在跑回合，会拿到干净的终止结果而不是半截输出。

启动后会打印一段状态横幅（不带出 `bot_token`）：

```console
$ ys-weixin-channel run
微信通道已启动（长轮询中，Ctrl-C / SIGTERM 退出）
  登录：已登录 · base_url=https://ilinkai.weixin.qq.com · ilink_user_id=o9cq...@im.wechat
  白名单：不校验 · 名单 1 人（需要拦截时 run --allow-list）
  /shell：关闭（需要时 run --allow-shell）
  agent：/home/you/.local/bin/ys-agent
  会话：1 个微信用户有记录
  状态目录：/home/you/.ys-weixin-channel
  日志：/home/you/.ys-weixin-channel/bridge.log
```

它同时往 `bridge.log` 写一行启动记录。启动期若状态里缺 `bot_token` / `base_url`，
横幅会报「未登录」并退出、提示先跑 `login`。

**单实例**：靠 `state.json.lock` 的 `flock` 独占。第二个实例会直接退出并打印已有 pid。

### 旗标与配置

| 项 | 作用 |
|---|---|
| `--config <path>` | 透传给 `ys-agent --config`；**同时派生本桥的状态目录与 `[paths].sessions`**（`login` / `run` / `status` / `allow` / `send` 都收） |
| `--model <name>` | 透传给 `ys-agent --model`（`login` / `run`） |
| `send --send-to <wxid>` | 指定收件人（白名单内的 wxid；缺省取最近活跃） |
| `send --text <说明>` | 附带的说明文字 |

信道名没有旗标：桥固定传 `--channel weixin` 给 agent。

状态目录优先读 `config.toml` 的 `[weixin].state_dir`（**只收绝对路径**，默认 `~/.ys-weixin-channel`）；
会话目录读 `[paths].sessions`（默认 `<config 根>/sessions`，用来判断 `--resume` 目标是否存在）。
**桥不再向子进程注入任何 `YUSHAN_*` 环境变量**：模型、会话目录、信道名全部走 argv。
`--config` 默认指 `~/.yushan/config.toml`（与 agent 共用同一份）。

## 6. 在微信里怎么用

直接说人话就是干活 —— 「看下 xxx 项目为什么测试失败」会变成一个 agent 回合。

**会话是粘的**：同一个微信用户连发几句，除第一句外都自动 `--resume` 上一次的会话，
不用每次交代背景。

### 内置命令

| 命令 | 作用 |
|---|---|
| `/new`、`/reset` | 换新会话（旧回合的结果被丢弃） |
| `/status` | 会话 id、generation、白名单人数 |
| `/pwd` | 当前工作目录 |
| `/cd <dir>` | 换目录，影响之后 spawn 的 agent |
| `/ping` | 跑一次 `ys-agent --version`，验证二进制可用（**不花 API 调用**） |
| `/shell <命令>` | 在 `cwd` 下执行 shell 命令，回传 stdout+stderr（**需 `run --allow-shell`**） |
| `/help` | 列出全部命令 |

### `/shell`：默认关闭的直执行通道

不开 `--allow-shell` 时，`/shell` 只回一行提示，**一行命令都不会执行**。

开启后行为：

```
/shell ls -la /tmp          # 取整行剩余原文，不会被切成 `ls`
/shell git log --oneline -5
```

- 在当前工作目录（`/cd` 改的那个）下跑 `sh -c <命令>`
- stdout 与 stderr 都回传；非 0 退出码附「（退出码 N）」
- 每次执行都以**整组进程** `SIGKILL` 收尾 —— `cmd &` 派生的子进程、孙进程都会一起死，
  不会把孤儿进程留在你机器上（超时只是提前触发同一条路径）
- 输出超过 4000 字素簇时**只留尾部**（报错与结论都在最后），并标注丢弃了多少字节
- 输出**原样回传**，本层不做任何 markdown 包装。微信不渲染 markdown，降级由出站层统一做：
  所以命令输出里的 `[文字](链接)` 仍会被改成 `文字 (链接)`、`![图](链接)` 会被删掉，
  典型 bash 输出（`ls` / `df -h` / `git status`）不受影响

**这个开关管的是「不经模型直执行」这条通路**：不开 `--allow-shell` 时，命令执行仍可经模型的
`bash` 工具发生 —— 管不到那一条。它省掉的是模型往返的延迟与 API 成本，不是一道安全边界。

**风险提示**：这是一道硬通道，不是软边界。开启后**任何能给这个 ClawBot 发消息的人**
都能在你机器上执行任意命令，还能配合 `/cd` 换到任意目录。不做命令白名单、不做路径限制 ——
沙箱与审批归上层项目。只在完全信任的环境下开，且不要把这个 ClawBot 分享给别人。

**没有 `/model`** —— `--json` 的事件信封不带模型名，桥报不出真值就不报，换模型请用
`--model`。**没有 `/resume`** —— 续会话是默认行为。**没有 `/stop`** —— 不支持
中途打断单个回合，只能整回合杀。

若 `--resume` 的目标会话文件不存在（被手工删掉、或上一回合没落盘），会**静默开新会话**，
而不是每条消息都退 1。

## 7. 收发文件与图片

**发给它**：直接把图或文件丢进来。入站媒体会下载并落盘到
`<state>/media/inbound/`，然后把**路径拼进 prompt** 交给 agent —— agent 用它自己的
`read` / `view_image` / `ocr` 去处理。

- iOS 客户端发图可能是 HEIC，落盘**前**自动转成 JPEG 并缩到长边 ≤ 2048
  （`view_image` 只认 PNG / GIF / BMP / WebP / TIFF / JPEG）
- 下载失败会在 prompt 里留一条 `[媒体] 下载失败：<原因>`，不会静默吞掉

**它发给你**：agent 在回合里调

```console
$ ys-weixin-channel send <路径> [--text 说明]
```

上传到微信 CDN 并推给**最近的活跃用户**。收件人由桥在 spawn 回合时注入的 `--send-to <wxid>`
决定（`send --send-to` 显式指定）；手工在终端跑而没有 `--send-to` 时，退化为「最近更新过的用户」，
多用户并发可能发错人。路径限定在**会话 cwd 及子目录**内（拦住 `../` 逃逸、
前缀陷阱与符号链接逃逸）。

## 8. 限制与配额

| 项 | 值 |
|---|---|
| 单条文本上限 | 4000 字素簇（按字素切，`👨‍👩‍👧` / `👍🏽` / `🇨🇳` 不会被切开） |
| 代码块跨段 | 段尾补 ``` 闭合，下段重开同语言 |
| typing 心跳 | `spawn` 前先发一次，之后每 25 s；**整次 spawn 累计 150 s 后停发**，追问不重置 |
| 单 sender 队列 | 深度 4，等待上限 180 s，超出即回「排队过多」 |
| 全局并发 | 4 |
| 入站单条 | ≤ 256 KB（超出截断） |
| 图片 / 视频 / 文件 | 10 MB / 25 MB / 100 MB |

长文本不会发成一条 —— 按上表自动切段发送，段间给微信留处理时间。

## 9. 已知限制

- **群聊一概忽略**（`group_id` 非空即排除）
- **审批恒为 `AutoApprove`** —— 这是 `ys-agent` 在 `-p` / `--json` 下的既有行为，桥无法干预
- **出站 HEIC 不转码** —— `send` 原样上传
- **真机已验**（Windows，2026-12-26）：真机扫码登录；真实消息往返 3 次（回合 19 / 2 / 1 轮，回发 627 / 311 / 266 字符）；
  **入站图片**：`media/inbound/2592-0-image.jpg`（836 KB 真 JPEG，带 EXIF），路径已拼进 prompt（`[图片] <路径>（image/jpeg）`），
  agent 随后 `view_image` 读到 `1216×2640 / 817.2 KiB`
- **真机未验的部分**：媒体**出站**（`send` 上传到微信 CDN，只跑过 mock）
  详见 [`docs/design-final/ys-weixin-channel.md`](../../docs/design-final/ys-weixin-channel.md) §6

## 10. 状态文件与日志

状态目录默认 `~/.ys-weixin-channel`（`[weixin].state_dir` 可改）：

| 文件 | 内容 |
|---|---|
| `state.json` | 凭证、白名单、每用户的会话粘性与 `cwd`。权限 `0600`，原子写 |
| `state.json.lock` | 单实例锁（`flock`），`run` 独占 |
| `state.json.write.lock` | 跨进程读改写的短时独占锁（`status` / `allow` 用） |
| `state.json.corrupt-<ts>` | 解析失败时隔离出的旧文件，**保留供人工检查** |
| `bridge.log` | 运行日志（`0600`，`/shell` 原文可能含密钥） |
| `media/inbound/` | 入站媒体落盘 |

`status` / `allow` 不抢单实例锁，可以在 `run` 存续期间执行 —— 加白名单不用停机。

## 11. 排错

**`run` 直接退 1，一键不动** —— 大概率 PATH 里没有 `ys-agent`。先用
`/ping` 或 `ys-agent --version` 验证一次。

**发了消息没反应** —— 先查 `bridge.log`（`run` 启动横幅的最后一行就是它的路径），
再确认自己在白名单里（`status` 能看到人数）。群聊默认忽略，请私聊。

**启动期失败是「静默」的** —— 配置错、`--resume` 目标不存在这类情况，agent 的
**stdout 完全为空**，错误只在 stderr 一行。桥据此把「stdout 空 + 非 0 退出」报成
「启动失败：<stderr 首行>」，与「执行器崩溃」分开。

## 12. 实现要点

给要改它的人。桥不改 agent 的任何输出字节，以下四条契约是它绕开限制的方式：

| 编号 | 契约 | 桥怎么做 |
|---|---|---|
| C1 | `RoundUsage` 是**单轮增量**，`RunFinished.usage` 才是回合累计 | 只认后者，绝不累加前者 |
| C2 | `ModelStreamDiscarded` 表示本轮增量作废、将重发 | 见到即**清空**已累积正文 |
| C3 | `Cancelled` 与 `NoOutput` **退出码同为 75** | 按终局事件的 `stop_reason` 分派，不看退出码 |
| C4 | argv 必须有 `--` 终止符 | prompt 之前恒插 `--` |
| — | 子进程默认关沙箱（`--no-sandbox`） | 组装 argv 时恒插 `--no-sandbox`（在 `--` 之前），桥侧无开关 |

C4 的实测表现：`--json --stats` 直接退 1、stdout 空；`--json -- --stats` 则把 `--stats`
当 prompt 正常执行。

模块划分：`ilink/`（登录、长轮询、协议）、`turn/`（argv 拼装、事件归约）、
`media/`（AES、CDN、HEIC、落盘）、`render.rs`（文本分段的纯函数）、
`bridge.rs`（消息分派与会话粘性）。

设计与未验清单见 [`docs/design-final/ys-weixin-channel.md`](../../docs/design-final/ys-weixin-channel.md)。
