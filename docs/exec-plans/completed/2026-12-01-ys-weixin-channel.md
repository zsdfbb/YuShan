# 执行计划 — ys-weixin-channel 改名 + 接线 + 命令 + 终端二维码 + 安装脚本

- 设计：`docs/arch/weixin-channel/design.md`（648 行）+ `adr-weixin-channel.md`
- 基线：`1a6bd1296b4483d1d9f79b8425d8ac56e596902c`（工作区干净，无基线 commit）
- 编排方案：`quick`（接线与改名，无需独立 design-plan）
- 形态：改名 `apps/weixin-channel` → `apps/ys-weixin-channel`，把 `main.rs` 的四个 stub 接到
  已有实现，补 4 个命令，`login` 画终端二维码。**不改任何 `crates/`**

## 背景：现状核实

`main.rs:20-44` 四个分支各打一行「尚未实现」并返回 `ExitCode::SUCCESS`（成功码配未实现，
是最坏组合）。四个实现函数本身都是完整的：

| 子命令 | 实现 | 位置 |
|---|---|---|
| `login` | `login_flow` 8 态扫码机 | `ilink/login.rs:23` |
| `run` | 长轮询主循环，已调 `handle_message` | `bridge.rs:210`，`:588` |
| `status` | `StateFile::open/read` 字段齐全 | `state.rs:98-135` |
| `allow` | `allowed_users: Vec<String>` 已有 | `state.rs:22` |

`cargo test -p weixin-channel` 现为 76 项全绿 —— 缺的只是 `main.rs` 这层装配。

## 用户已定的决策

| # | 决策 | 取舍 |
|---|---|---|
| D1 | 包名/目录/协议头统一改 `ys-weixin-channel` | 协议头 `BOT_AGENT`（`proto.rs:7`）一并改 |
| D2 | 缺 `ys-coding-agent` ⇒ 打印错误 + `ExitCode::from(1)` 退出 | 不代装、不猜路径、不改 PATH |
| D3 | `/model` **不做** | `--json` 信封无模型名（`envelope.rs:39-43`），报不出真实值 |
| D4 | `/ping` 只验二进制可执行（`--version`） | 不花 API 调用 |
| D5 | `/pwd` `/cd` 做，`/cd` **不限制路径** | 安全由其他功能解决（用户明示） |
| D6 | `login` 用 `qrcodegen` 画终端二维码，URL 兜底 | 破 `design.md:242/583` 的「不引 qrcode」，需同步文档 |

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|---|---|---|---|---|---|
| U1 | 包名、目录、`BOT_AGENT`、状态目录、环境变量全为 `ys-weixin-channel` / `~/.ys-weixin-channel` / `YS_WEIXIN_CHANNEL_STATE_DIR`，无残留旧名 | `Cargo.toml`, `apps/ys-weixin-channel/src/config.rs`, `apps/ys-weixin-channel/src/ilink/proto.rs`, `apps/ys-weixin-channel/README.md` | — | M | deep |
| U2 | 四个子命令都真的调用实现；缺 `ys-coding-agent` 时 `run` 打一行错误退 1 且**不进轮询** | `apps/ys-weixin-channel/src/main.rs` | U1(hard) | M | deep |
| U3 | `/ping` `/help` `/pwd` `/cd` 四命令可路由且各有回复；`/cd` 存进 `UserState.cwd` 并在 spawn 时作 `current_dir` | `apps/ys-weixin-channel/src/bridge.rs`, `apps/ys-weixin-channel/src/state.rs`, `apps/ys-weixin-channel/src/turn/argv.rs` | U1(hard) | L | deep |
| U4 | `login` 把 `qrcode_img_content`（URL）编成终端二维码，并始终打印 URL；编码失败只降级不失败 | `apps/ys-weixin-channel/src/ilink/login.rs`, `apps/ys-weixin-channel/src/qr.rs`, `apps/ys-weixin-channel/Cargo.toml` | U1(hard) | M | deep |
| U5 | `scripts/install-weixin.sh` 与 `install.sh` 同构（build → 装 → 自检 → `--uninstall`/`--dry-run`），装完查 PATH 里的 `ys-coding-agent` | `scripts/install-weixin.sh` | U2(hard) | M | shallow |

## 拓扑序与并发安排

```
U1 ──┬─→ U2 ──→ U5
     ├─→ U3
     └─→ U4
```

- 第一波：U1 单独（改名动 workspace 与全部 `mod` 路径，其余单元的文件路径都由它定）
- 第二波：U2 / U3 / U4 并行（文件集互不相交）
- 第三波：U5（要等 U2 定下二进制名与 `--help` 自检行为）

**两处文件集冲突已按独占切开**（`check-dag.sh` 抓到的真冲突）：

- `apps/ys-weixin-channel/Cargo.toml` 归 **U4** 独占：`name` 改名与 `qrcodegen` 依赖都由它加。
  U1 只改 workspace 根的 `Cargo.toml`（成员表路径），不碰包级那份。
- `apps/ys-weixin-channel/src/state.rs` 归 **U3** 独占（加 `cwd` 字段 + 两条文案改名）。
  U1 不碰它。

于是 U1、U3、U4 三者文件集互不相交，可真并行。

## 单元详情

### U1 — 改名

- **必须做到**
  - `git mv apps/weixin-channel apps/ys-weixin-channel`
  - workspace `Cargo.toml` 成员表改名
  - （包级 `Cargo.toml` 的 `name` 归 U4 —— 它与依赖段同文件，独占避免相交）
  - `ilink/proto.rs:7` `BOT_AGENT` → `"ys-weixin-channel/0.0.2"`
  - `config.rs:40-47`：`YS_WEIXIN_CHANNEL_STATE_DIR`、`~/.ys-weixin-channel`、`.ys-weixin-channel`
  - （`state.rs` 的两条文案改名归 U3 —— 见并发安排，避免文件集相交）
  - `README.md`：命令示例、路径
- **不做**：不改 `CHANNEL_VERSION`（`"2.4.6"` 是服务端协议版本，与本包名无关）
- **验证**：`grep -rn 'weixin-channel' apps/ scripts/ Cargo.toml` 只剩 `ys-weixin-channel` 的子串命中；
  `./scripts/cargo-build.sh check -p ys-weixin-channel`
- **变异靶**：把 `BOT_AGENT` 改回 `weixin-channel/0.0.2` ⇒ 断言变红
- **一句话不变量**：全仓没有任何一处仍以旧名标识本程序

### U2 — main.rs 接线

- **必须做到**
  - `login`：`IlinkClient::new(DEFAULT_ILINK_BASE)`（`https://ilinkai.weixin.qq.com`，与参考实现
    `tmp/openclaw-weixin/src/auth/accounts.ts:12` 同值）→ `login_flow(&client, &mut stdout())` →
    `Confirmed` 写 `bot_token`/`ilink_user_id`/`base_url` 到 state；`Expired` / `Blocked` 打印原因退 1
  - `run`：**先查** `ys-coding-agent` 存在且可执行（PATH 查找）；查不到 →
    `eprintln!("错误: 找不到 ys-coding-agent（放在 PATH 里再来）")` + `ExitCode::from(1)`，**返回前不进 `bridge::run`**
  - `status`：打印 `bot_token` 是否已配（**不打印 token 本身**）、`base_url`、白名单人数与条目
  - `allow <wxid>`：缺参数退 2 并打印用法；有参数则 `state.update` 追加（去重）并回显
  - 未知子命令退 2（现状保留）
- **不做**：不改 `bridge.rs` / `ilink/` 的任何逻辑
- **验证**：`cargo test -p ys-weixin-channel` 新增 4 条用例（`status` 输出含条目、`allow` 去重、
  缺 agent 时 `run` 的概念性判定走「查找函数返回 None」、未知子命令退 2）
- **变异靶**：把「缺 agent 直接退 1」改成「继续跑」⇒ 对应用例红
- **一句话不变量**：任何子命令的退出码与真实结果一致，未实现不再是 `SUCCESS`

### U3 — 命令 `/ping` `/help` `/pwd` `/cd`

- **必须做到**
  - `Command` 枚举加 `Ping` / `Help` / `Pwd` / `Cd(Option<String>)`；`parse_command` 认它们
  - `/ping`：执行 `ys-coding-agent --version`，成功回 `pong：<首行>`，失败回不可用原因
  - `/help`：列全部命令（含白名单怎么加）
  - `/pwd`：回报该用户当前 cwd（`UserState.cwd`，空则报进程 cwd）
  - `/cd <dir>`：`canonicalize` 后存进 `UserState.cwd`；目录不存在则回报错误且不改
  - `plan_turn` / `run_turn` 带上 cwd，spawn 时 `.current_dir(...)`（`turn/mod.rs:52`）
- **不做**：不限制 `/cd` 的目标（D5）；不校验是否白名单子树
- **验证**：每个命令至少 1 条用例；`/cd` 的两条（存在/不存在）
- **变异靶**：`/cd` 不写 `current_dir` ⇒ 「cd 后 spawn 用新目录」用例红
- **一句话不变量**：五个命令都只走「纯函数解析 + 一次状态写」，不触发 agent 回合

### U4 — login 终端二维码

- **必须做到**
  - 加依赖 `qrcodegen = "1"`（纯 Rust，只出矩阵，无图像/IO）
  - 新文件 `src/qr.rs`：`pub fn render_terminal(text: &str) -> Option<String>` —— 用半角块字符
    （`▀▄█ `）两行并一行；`None` 表示编码失败（内容过长等）
  - `login_flow` 拿到 `qrcode_img_content` 后先 `render_terminal` 画码，再打印
    「或用浏览器打开：<url>」；`None` 时只打印 URL，**不失败**
  - `qr.rs` 零 IO、零全局态，纯函数
- **不做**：不引 `image` / 不做 PNG；不改 8 态状态机
- **验证**：`qr.rs` 单测（已知 URL 的矩阵尺寸与三个定位图形角落为黑；空串/超长返回 `None`）；
  `login.rs` 一条用例断言 `Confirmed` 路径的 stdout 同时含块字符与 URL
- **变异靶**：`render_terminal` 恒返回 `None` ⇒ 二维码用例红
- **一句话不变量**：打印 URL 的行为在任何情况下都不消失

### U5 — 安装脚本

- **必须做到**
  - `scripts/install-weixin.sh`，与 `scripts/install.sh` 同构：工具链检查、`--dest`/`--prefix`、
    `--dry-run`、`--uninstall`、临时文件 + `mv` 原子替换、末尾 PATH 提示
  - 二进制名 `ys-weixin-channel`；构建走 `./scripts/cargo-build.sh build --release -p ys-weixin-channel`
  - 自检 `ys-weixin-channel --help` 正常退出（该路径不联网、不读凭证）
  - 装完检查 PATH 里的 `ys-coding-agent`：缺则**只打印一行提示**（不代装）
- **不做**：不装 skill（本二进制无 skill）；不改 PATH
- **验证**：`bash -n` 语法检查；`--dry-run` 在无网络下能跑完；`--uninstall` 幂等
- **一句话不变量**：脚本本身失败时不留下半个二进制

## 测试合同

| # | 验收项 | 方法 | 优先级 |
|---|---|---|---|
| T1 | 改名后全仓无旧名残留 | `grep` 断言 | 必测 |
| T2 | 四个子命令退出码与真实结果一致 | 单元用例 | 必测 |
| T3 | 缺 `ys-coding-agent` 时 `run` 退 1 且不进轮询 | 单元用例（查找函数返回 None） | 必测 |
| T4 | 五个命令可路由且各有回复 | 单元用例 | 必测 |
| T5 | `/cd` 影响 spawn 的 `current_dir` | 单元用例 | 必测 |
| T6 | 二维码渲染为纯函数且 URL 兜底不消失 | 单元用例 | 必测 |
| T7 | 安装脚本语法与 dry-run | `bash -n` + `--dry-run` | 必测 |
| T8 | 全仓测试与 clippy | `./scripts/par-test.sh` | 必测 |
| T9 | **真机扫码登录** | 人工：手机微信扫终端二维码 | MANUAL_ACK_REQUIRED |
| T10 | 微信里真实收发一条消息 | 人工：手机发「你好」看回执 | MANUAL_ACK_REQUIRED |
