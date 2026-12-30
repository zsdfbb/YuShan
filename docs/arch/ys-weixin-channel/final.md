# ys-weixin-channel（as-built）

微信通道：长轮询 iLink，把消息变成一次 `ys-agent --json` 子进程调用。
设计与裁决见 `docs/arch/weixin-channel/design.md`；本文只记**实际做成了什么样**。

- 落点：`apps/weixin-channel/`（workspace 成员，仓根 `Cargo.toml` 仅 +1 行）
- **`crates/` / `adapters/` / `apps/ys-agent/` 零改动**
- 15 个源文件（新增 `src/qr.rs`），非测试代码 **2724 行**，含测试 4600 余行
- 测试：crate 内 73 项 + 集成 29 项，全绿；全仓 46 个测试二进制全绿

## 1. 模块实态

| 文件 | 职责 |
|---|---|
| `src/main.rs` | 子命令分派（`login` / `run [--allow-list]` / `status` / `allow`），**已接线**；`login` 成功后**就地进入轮询**（不再是两个进程） |
| `src/qr.rs` | `render_terminal`：文本 → 终端块字符二维码（纯函数，零 IO） |
| `src/config.rs` | 常量（含 `DEFAULT_ILINK_BASE`）、`client_version` 打包、目录解析 |
| `src/render.rs` | `degrade_markdown` + `split_message`（字素簇、围栏跨段闭合） |
| `src/state.rs` | `State`/`UserState`（含 `cwd`）、原子写、`0600`、损坏隔离、`flock` 单实例 |
| `src/ilink/proto.rs` | 纯 serde 类型、`is_session_expired` |
| `src/ilink/mod.rs` | `IlinkClient`：6 端点、鉴权头、错误码映射 |
| `src/ilink/login.rs` | 二维码 8 态机 + PIN 输入 + `announce_qrcode`（画码 + URL 兜底） |
| `src/ilink/poll.rs` | `Poller`：游标仅响应非空才覆盖 |
| `src/turn/argv.rs` | argv 拼装（恒带 `--json --no-sandbox`）+ `should_resume`；`TurnRequest` 带 `cwd` |
| `src/turn/reduce.rs` | `Reducer`：行流 → `TurnOutcome`（C1/C2/C3） |
| `src/turn/mod.rs` | `run_turn`：spawn（`current_dir` 随 `req.cwd`）、读流、reap |
| `src/bridge.rs` | 路由、会话粘性、generation、队列、typing、主循环、7 个命令 |
| `src/outbound.rs` | `send_text` 分段串行、`send_typing` |
| `tests/ilink_mock.rs` | 手搓 HTTP/1.1 mock，真发 HTTP 的集成用例 |

## 2. 命令面（微信侧）

| 命令 | 行为 | 备注 |
|---|---|---|
| `/new` `/reset` | 清 `session_id` + `generation += 1` | 两者等价 |
| `/status` | 会话 id、generation、白名单条目（与 CLI `status` 同文案） | |
| `/ping` | 跑 `ys-agent --version`，回 `pong：<首行>` | 失败回「agent 不可用：…」，**不花 API 调用**，不返回 `Err` |
| `/help` | 列全部命令 + 白名单加人提示 | |
| `/pwd` | 该用户当前工作目录 | 空则报进程 cwd |
| `/cd <dir>` | `canonicalize` 后写入 `UserState.cwd`，影响后续 spawn | 失败不改 state；**不做路径白名单** |
| `/shell <命令>` | 在 `cwd` 下 `sh -c` 执行，回传 stdout+stderr | **需 `run --allow-shell`**；默认关，未开时一行命令都不执行；取**整行剩余原文**（`ls -la /tmp` 不会被切成 `ls`）；30s 超时后整组 `SIGKILL`；输出只留**尾部** 4000 字素簇 |
| `/stop` | 终止当前在跑的回合 | **在锁之前旁路**（见下文）；SIGTERM ⇒ 10s 宽限 ⇒ SIGKILL；只停当前回合，**不清空排队**；无任务回「当前无任务」 |

**没有 `/model`**：`--json` 的事件信封只有 `source` / `turn` / `event`
（`crates/ys-protocol/src/envelope.rs:39-43`），没有任何模型名字段。
桥侧的 `cfg.model` 经 `--model` 旗标透传，而 agent 的
`resolve_model_from_meta` 还有 `config.toml` 的 `[providers]` → resume meta → `state.toml`
→ `/v1/models` 首条四条来源，**桥侧配置与 agent 实际使用的模型不是一回事**。报不出真值就不报。

## 3. 子命令行为

| 子命令 | 行为 | 退出码 |
|---|---|---|
| `login [开关]` | 画终端二维码 + 打印 URL；`Confirmed` 写 `bot_token` / `ilink_user_id` / `base_url` / `logged_in_at`，并把扫码者幂等加入 `allowed_users`；**随即就地进入长轮询**（同进程、同一把 `state.json.lock`，开关同 `run`） | 0 正常退出；1 过期/被拒/错误，或缺 agent（凭证已落盘） |
| `run [--allow-list] [--allow-shell]` | **先查** PATH 里的 `ys-agent`，查不到打一行错误；进轮询后打一段启动横幅（登录态、白名单开关与人数、`/shell` 开关、agent 路径、状态目录、`bridge.log` 路径，**不含 `bot_token`**，用例 `startup_banner_*`），并往 `bridge.log` 记一行 | 0 正常退出；1 缺 agent 或 bridge 出错 |
| `status` | 登录状态、`base_url`、`ilink_user_id`、白名单条目 | 0 |
| `allow <wxid>` | 去重追加白名单 | 0；缺参 2 |

缺 agent 时 `run` **不碰状态目录**，也不进轮询 —— 用例
`run_without_agent_exits_1_and_stays_out_of_bridge` 靠「状态目录零条目」断言这一点。
`login` 的顺序相反：**先落盘凭证再查 agent**，缺 agent 只退 1，不得抹掉刚拿到的东西 ——
用例 `continue_to_run_without_agent_keeps_credentials`。

登录后的轮询与 `run` 走同一条 `bridge::run`，区别只在状态文件句柄：`login` 把扫码期间
已握住的排他锁原样传下去，中间不给第二个实例插进来的窗口。

## 4. 落地确认的不变量

每条都有对应用例，且经**变异注入**验证能变红：

| 不变量 | 用例 | 变异注入 |
|---|---|---|
| 切分按字素簇 | `split_keeps_graphemes_intact` | `graphemes()` → `chars()` |
| 围栏跨段配平 | `split_fenced_block_balances` | 去掉段尾闭合 |
| 原子写不残留 | `atomic_write_leaves_no_tmp_file` | `rename` → 直接覆盖 |
| 单实例 | `second_open_is_locked_until_first_dropped` | 去掉 `flock` |
| 游标不误推进 | `empty_buf_keeps_cursor` | 无条件覆盖 |
| `-14` 两路都判 | `body_code_minus_14_is_session_expired` | 只判 `ret` |
| 401/403 独立错误 | `http_401_and_403_are_unauthorized` | 归入 `Business` |
| C1 用量不双计 | `round_usage_never_accumulated` | 累加 `RoundUsage` |
| 粘性需 jsonl 存在 | `plan_turn_resumes_only_when_jsonl_exists` | 只判 sid 非空 |
| `/new` 淘汰旧回合 | `new_then_old_turn_is_discarded` | 恒视为相等 |
| 群聊先于类型排除 | `route_ignores_group_bot_and_empty_text` | 删掉 `group_id` 判断 |
| 同 sender 串行 | `per_user_turns_are_serial` | 单信号量 5 许可 |
| **缺 agent 不进轮询** | `run_without_agent_exits_1_and_stays_out_of_bridge` | 「查不到就继续跑」 |
| **status 不漏 token** | `status_output_never_contains_bot_token` | 直接打印 `bot_token` |
| **两个 status 白名单同文案** | `allow_list_reply_shapes_both_callers_identically` | `write!` → `writeln!`（条目间多空行） |
| **allow 去重** | `allow_twice_keeps_single_entry` | 无条件 push |
| **cwd 传到 spawn** | `run_turn_spawns_child_in_requested_cwd` | 去掉 `current_dir` |
| **`/cd` 写 state** | `cd_writes_canonical_cwd_to_state` | 不写 state |
| **`/cd` 失败不改 state** | `cd_to_missing_dir_keeps_state_untouched` | 先写后 canonicalize |
| **命令不进 Ask** | `new_commands_never_route_to_ask` | 删掉 `parse_command` 分支 |
| **二维码画得出** | `renders_uniform_width_lines` / `top_left_finder_pattern_is_drawn` | `render_terminal` 恒 `None` |
| **URL 兜底不消失** | `announce_prints_qr_and_url` | 编码失败时连 URL 一起跳过 |
| **每条出站带唯一 `client_id`** | `every_message_carries_a_unique_client_id` | `client_id: None` |
| **整段放得下就不切** | `window_keeps_whole_text_when_it_fits` | `window` 恒走 `rollback_backticks` |
| **未开 `--allow-shell` 不执行** | `shell_without_switch_never_runs_the_command` | 去掉 `shell_reply` 里的开关判断 |
| **`/shell` 拿整行原文** | `shell_takes_the_whole_rest_of_the_line` | 只取首个 token |
| **超时杀整组（含孙进程）** | `timeout_kills_the_whole_group` / `timeout_kills_grandchildren_too` | `kill(-group)` → `kill(group)` |
| **杀组时 leader 未被收尸** | `wait_until_stopped_keeps_zombie_unreaped` | 去掉 `WNOWAIT` |
| **正常退出也收尾整组** | `normal_exit_still_kills_background_children` | 去掉 leader 退出后的 `kill_group` |
| **超长输出留尾部** | `keeps_tail_of_long_output_with_notice` | 改成留头部 |
| **输出原样返回** | `output_is_returned_verbatim` | 在 `shell.rs` 里改输出 |

## 5. 实现与设计的偏差（全部已核实）

1. **`main.rs` 已接线**（前版本是 stub）。装配仍在 `bridge.rs`（非测试 691 行），
   `main.rs`（非测试 252 行）只做子命令分派与状态读写。
2. **引了 `qrcodegen`**（设计原写「不引 qrcode」）。理由见 `design.md` §2：纯 Rust 单用途，
   只进叶子 crate；URL 始终兼任兜底。
3. **`/cd` 做了且不限制路径**（设计原写「不做 `/cd`」）。用户明确要求；路径白名单按
   `AGENTS.md` 归上层项目。**代价**：不开启 `--allow-list` 时没有任何门，能发消息的人
   可在任意目录驱动 agent —— 故 README 明写「不要分享这个 ClawBot」。
4. **`--model` / `--config` / `--channel` 已进 argv**（`turn/argv.rs`）：桥把这三者拼在
   `--json` 之前。**沙箱则恒关**：argv 恒带 `--no-sandbox`（压过 `config.toml` 的 `sandbox`），
   桥侧不提供开关。通道能发消息的人已在驱动本机 agent（`/cd` 也不限路径），
   要沙箱就别走微信通道。
5. **`gen` 是 edition 2024 保留字**。字段对外仍叫 `gen`，写法 `pub r#gen: u64`。
6. **同 sender 串行 = 1 个 `AsyncMutex` + 5 个队列额度**（`QUEUE_DEPTH + 1`）。
7. **仅 Unix**。`state.rs` 里 `#[cfg(not(unix))] compile_error!` 直接阻断。
8. **集成测用 `#[path]` include 源码**。binary crate 无 `lib.rs`，`tests/` 无法
   `use ys_weixin_channel::*`。新增 `qr.rs` 后必须同步加 `#[path = "../src/qr.rs"] mod qr;`，
   否则整个测试二进制编不过。
9. **`StateFile::write` 只在测试里存在**（`#[cfg(test)]`）。生产路径一律走 `update`，
   整份覆盖没有合法调用方。
10. **锁分两层，`status` / `allow` 不抢单实例锁**。`state.json.lock` 是 `run` 独占的
    单实例锁；`flock` 的 `LOCK_SH` 与 `LOCK_EX` 互斥（实测：持 `LOCK_EX` 时取 `LOCK_SH` 被拒），
    故共享锁方案行不通。`status` / `allow` 改用 `open_shared`（不开 flock），
    跨进程读改写靠独立的 `state.json.write.lock` 短时独占。
    读侧安全来自原子写（整份 `rename`），不需要锁。
11. **出站消息必须带唯一 `client_id`**。`sendmessage` 对缺失的 `client_id`
    **照样返回 `200 {"message_id":...}`**，但服务端投递时按它去重：缺字段时所有消息
    共用一个空值，**只有该会话第一条漏过，之后全被当重复丢弃**。所以 HTTP 层、
    `check_codes`、`deliver` 都报成功，日志写「回发成功 N 段」，而微信里什么都没有。
    格式对齐参考实现（`tmp/openclaw-weixin/src/messaging/send.ts:112`）：
    `前缀:毫秒-随机hex`，见 `src/ilink/mod.rs` 的 `new_client_id`。
    真机验收只能看出「某一条收到」，看不出后面全丢 —— 这是该 bug 藏得深的原因。
12. **`/shell` 默认关，且它是一道硬通道而非软边界**。开启后任何能给这个 ClawBot 发消息的人
    都能执行任意命令（且经 `/cd` 还能换目录）。进程侧只做三件事：`sh -c` 原样执行、
    **每次都以整组 `SIGKILL` 收尾**（`setsid` 自成会话 + 进程组、`kill(-pgid)`）、
    输出只留尾部 4000 字素簇。**不做命令白名单、不做路径限制** —— 按 `AGENTS.md`
    「不做安全」，沙箱与审批归上层项目。开关判断在 `shell_reply` 最前面，早于任何 spawn。
    **收尾杀不是只在超时时做**：leader 正常退出不代表组空了，`cmd &` 的残留会握着
    管道让 `drain` 等到它自然结束（实测 `sleep 5 &` 把返回拖到 5.02s）。故 leader 退出后
    无条件再 `kill(-pgid)` 一次；此时 `drain` 已拿到 EOF，输出不会丢。
    ⚠️ **pgid 复用窗口已关**：收尾 `kill` 不再在 `child.wait()` 之后发。
    改用 `waitid(WNOWAIT)` 阻塞到 leader 停止但**不回收它** —— 僵尸期间 pid/pgid
    都被占用，`kill(-pgid)` 不可能误中复用了同一号的无关进程；杀完才 `wait()` 收尸。
    `waitid` 是阻塞调用，放在 `spawn_blocking` 里，超时提前返回时那个任务不取消
    （`kill_group` 一杀 leader 就让它自然返回）。
    用例 `wait_until_stopped_keeps_zombie_unreaped` 钉住「只探测不收尸」：去掉
    `WNOWAIT` 它就变红。
13. **`/shell` 不做 markdown 处理**。输出原样返回，不预转义、不包装。
    降级是上层（`outbound.rs` 的 `deliver`）的事 —— 本层不该猜上层怎么渲染，
    也不该为它的实现细节（如围栏布尔翻转的缺陷）补偿。
    代价：命令输出若含 `[文字](链接)` / `![图](链接)`，会被上层降级成
    `文字 (链接)` / 整行删除。这是**已知且接受**的损失：典型 bash 输出
    （`ls` / `df -h` / `git status`）实测不被改写。
    用例 `output_is_returned_verbatim` 钉住「本层不改写」。
14. **`bridge.log` 收紧到 `0600`**。`/shell` 是第一个会把任意命令原文写进日志的命令
    （`curl -H 'Authorization: …'`、`export TOKEN=…`），而该文件原先继承 umask 得到 `0644`
    （同目录 `state.json` 早已是 `0600`）。`record()` 现在建文件时带 `mode(0o600)`，
    并对已存在的文件补一次 `set_permissions` —— 建新文件的 `mode` 不会改动旧文件。
15. **`/shell` 执行会落一条摘要日志**：回复字节数与耗时，**不记命令原文与输出内容**
    （原文那行在 `bridge.rs:219` 已有，受上面第 14 条保护）。
16. **`/stop` 必须在 `acquire_turn` 之前旁路**。`dispatch` 原先对**每条**消息先抢用户串行锁
    （等 `QUEUE_WAIT_SECS = 180s`）再路由命令，故一个走常规路径的 `/stop` 会被排在
    当前回合之后。`stop_bypass` 在抢锁之前只认 `/stop` 并直接终止 ——
    用例 `stop_bypass_does_not_wait_for_the_user_lock` 钉住它（改成先抢锁即变红）。
17. **pid 登记靠 RAII 注销**。`run_and_reply` 的 `break done?` 会提前返回，手写注销会漏；
    改为 `PidRegistration` 的 `Drop`，覆盖 `?` 与 `select!` 的所有返回路径。
    表本身是 `std::sync::Mutex`，但 `running_pid` 取锁即返回、**不跨 await 持锁**。
18. **截断只有一份实现**。`clip_tail` 在 `render.rs`（pub），`shell.rs` 的 `/shell` 输出与
    `turn/reduce.rs` 的回合正文**共用它**；`max` 是**正文**字素额度、标注另算，
    所以出站长度是 `MAX_GRAPHEMES` + 标注。出现在 `REPLY_TRUNCATED` 里的数字是**丢弃的字节数**。
19. **回发失败补发一条短提示**（`REPLY_SEND_FAILED` + 错误），文案由纯函数
    `failure_notice` 给出 ⇒ 不会递归成环。这正是 `ret=-2 prepare failed`
    从前表现为「等完什么都没收到」的那个洞。

## 6. 没有测试覆盖的部分（诚实清单）

- **真机扫码登录**（`login` 走真 iLink 服务端）——**已于 2026-12-26 真机验收（Windows）**：
  凭证落盘（`status` 报已登录、`ilink_user_id` = `o9cq80-…@im.wechat`）。
  仍留的教训：mock 打到的是本项目的实现假设，**不充当「服务端一致」的证据**：
  `get_qrcode_status` 曾用 POST+body、`get_bot_qrcode` 曾发 `base_info`，
  两处都与协议不符（应为 GET+query、只带 `local_token_list`），mock 跟着错实现一起绿。
  现已按 `tmp/openclaw-weixin/docs/protocol_zh_CN.md:140,286` 与
  `tmp/pi-weixin-bridge/src/ilink/client.ts:173,182` 改正，并断言方法/头/query。
- **微信里真实收发消息**（`run` + 手机）——**已于 2026-12-26 真机验收**：3 次完整往返（回合 19 / 2 / 1 轮，
  回发 627 / 311 / 266 字符）。出站 `client_id` 去重仍未验：mock 会返回 200 加 `message_id`，
  看不出服务端后续把重复消息丢了。
- `handle_message` 完整链路里真发 HTTP 的部分（mock 覆盖协议反应，不覆盖服务端一致性）
- typing 心跳的真实节拍（只测了判定函数 `typing_should_fire`）
- 全局并发上限 4、排队 180 s 超时的提示文案
- **`run` 存续期间 `status` / `allow` 的并发行为只做了单进程验证**：用「持排他锁的
  `StateFile` 活着」模拟 `run`，覆盖了锁共存与读改写落盘，但没有起真 `run` 进程。
- `send_text` 的真 HTTP 与段间 80 ms（只测了抽出的 `plan_segments`）
- **入站图片已真机验收（2026-12-26）**：`media/inbound/2592-0-image.jpg`（836 KB 带 EXIF 的真 JPEG）已落盘，
  路径拼进 prompt（`[图片] <路径>（image/jpeg）`），agent 随后 `view_image` 读出 `1216×2640 / 817.2 KiB`。
- **出站（`send`）仍真机未验**。协议字段已按参考实现填实（`ilink/proto.rs`），出站走 `send` 子命令。
  mock 覆盖了协议交互（164 + 40 用例），**但未对真实微信服务端上传过任何媒体**，见 §6.1。

## 6.1 媒体收发的已知缺口

- **HEIC 入站已转码**：微信 iOS 客户端发图可能是 HEIC，而 `ys-core::sniff_image`
  （`crates/ys-core/src/media.rs:60-87`）只认 PNG / GIF / BMP / WebP / TIFF / JPEG —— 落盘原样
  HEIC 会让 `view_image` 回 `not a supported image`。故落盘**前**转码：`media/heic.rs` 的
  `is_heic` 按 major_brand 判定，`to_jpeg` 解码后缩到长边 ≤ 2048 再编码 JPEG，产出 `image.jpg`
  并在 note 标注「由 HEIC 转换」。转码在 `spawn_blocking` 里跑（9.3 MB / 6016×6016 实测
  6.8 s，直接跑会堵死 tokio worker），失败则 `fail_note` 且**不落盘**。
  小图不放大（`fit_within` 先判尺寸）：120×120 实测 21 ms、尺寸原样。
  7 种 `PixelLayout` 全部显式处理，`Bgr8`/`Bgra8` 做 R/B 通道交换（直接当 RGB 会静默错色），
  16bit 取高字节降位。`crates/` 零改动 —— 转码发生在入站，`view_image` 拿到时已是标准 JPEG。
  仍存缺口：**出站 HEIC 不转码**（`send` 原样上传），且真机未验（入站 HEIC 转码本身仍未真机验 ——
  真机测到的那张是 image/jpeg 原图）。
- **`send` 的收件人**：靠 `send --send-to <wxid>` 旗标（桥在 `bridge.rs` 的 `run_and_reply`
  透传）；缺旗标时退化为「`updated_at` 最大的用户」，同一时刻多用户并发可能发错人。
- **允许根 = 会话 cwd 及子目录**：canonicalize 后按 `Path::starts_with` 分量比较
  （`cmd_send.rs` 的 `ensure_within_root`），拦住 `../` 逃逸、前缀陷阱与符号链接逃逸。
- **`send` 的真实上传未验**：`getuploadurl` → AES 加密 → CDN 上传 → `sendmessage`
  全链路只在 mock 上跑过 image 一路；file / video 只到消息构造单测。

## 7. 安装

```console
$ ./scripts/install.sh weixin-channel          # 构建 release，装到 ~/.local/bin
$ ./scripts/install.sh weixin-channel --dry-run
$ ./scripts/install.sh weixin-channel --uninstall
```

脚本装完会检查 PATH 里的 `ys-agent`：缺了只打印一行提示，**不代装**
（运行期依赖，缺了 `run` 会直接报错退出）。
