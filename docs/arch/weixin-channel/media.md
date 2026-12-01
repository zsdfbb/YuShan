# weixin-channel 媒体收发设计

> 需求：让 `ys-weixin-channel` 能收发图片与文件。
> 现状：`inbound_text` 只取 `text_item`，用户发媒体**静默无响应**；出站只发文本。
> 参考实现：`tmp/pi-weixin-bridge/src/ilink/media.ts`（328 行）、`tmp/openclaw-weixin`（同协议）。

## 1. 现状与缺口（逐条带指针）

| 缺口 | 位置 | 事实 |
|---|---|---|
| 协议类型是空壳 | `apps/ys-weixin-channel/src/ilink/proto.rs:103-112` | `ImageItem` / `VoiceItem` / `FileItem` / `VideoItem` 都是 `{}`，无字段 |
| 入站只认文本 | `apps/ys-weixin-channel/src/bridge.rs:420-432` | `inbound_text` 只 `filter_map(text_item)`，其他 item 整条丢弃 |
| 纯媒体消息被忽略 | `apps/ys-weixin-channel/src/bridge.rs:80-95` | `inbound_text` 返回 `None` ⇒ `Route::Ignore`，连拒绝回复都没有 |
| 出站只发文本 | `apps/ys-weixin-channel/src/outbound.rs:72-85` | `text_message` 只构造 `ITEM_TYPE_TEXT` |
| 无 CDN / AES 能力 | `apps/ys-weixin-channel/Cargo.toml` | 只有 serde/tokio/reqwest/qrcodegen/libc/thiserror |

**agent 侧已有能力**（决定方案的关键）：

- `crates/ys-core/src/message.rs:37-42` — `ContentBlock::Image { path, detail }`，**只存路径不存字节**
- `adapters/tools-basic/src/view_image.rs` — `view_image` 工具，按路径读图并交给适配器
- `adapters/model-openai-compatible/src/compat.rs:182-193` — `image_url.detail` 门控已就绪

⇒ 桥只要**把媒体落盘并把路径写进 prompt**，agent 就能用 `view_image` 自己看。**`crates/` 与 `apps/coding-agent/` 零改动。**

## 2. 协议事实（来自参考实现，非推测）

### 2.1 类型常量

```
MessageItemType: TEXT=1 IMAGE=2 VOICE=3 FILE=4 VIDEO=5   (pi types.ts:9-18)
UploadMediaType: IMAGE=1 VIDEO=2 FILE=3 VOICE=4          (pi types.ts:27-32)
```

### 2.2 结构

```rust
CDNMedia { encrypt_query_param, aes_key, encrypt_type, full_url }   // pi types.ts:51-58
ImageItem { media, thumb_media, aeskey /* hex */, url, mid_size, thumb_size }  // :60-68
VoiceItem { media, encode_type, sample_rate, playtime, text /* STT */ }        // :70-78
FileItem  { media, file_name, md5, len /* 明文字节数字符串 */ }                 // :80-85
VideoItem { media, video_size, play_length, thumb_media }                      // :87-92
```

### 2.3 加密

AES-128-ECB + PKCS7（`pi media.ts:11-23`）：

- 密文大小 = `ceil((明文 + 1) / 16) * 16`
- `aes_key` 两种编码（`pi media.ts:28-36`）：
  - 图片：`base64(16 原始字节)`
  - 文件/语音/视频：`base64(32 位 hex 字符串)`，需二次 hex 解码
- **出站**：`aes_key = base64(hex 字符串的 ASCII)`（`pi builder.ts:45`），与入站 hex 分支对应

### 2.4 CDN

```
base = https://novac2c.cdn.weixin.qq.com/c2c        (pi config.ts:202，写死)
download = {base}/download?encrypted_query_param=<urlencoded>
upload   = {base}/upload?encrypted_query_param=<urlencoded upload_param>&filekey=<filekey>
```

- 上传 `POST` 体 = 密文，`Content-Type: application/octet-stream`
- 成功响应头 `x-encrypted-param` = 下载参数
- 服务端可能直接给 `full_url` / `upload_full_url`，**优先用**，否则按上式拼

### 2.5 上传 API

`POST ilink/bot/getuploadurl`（`pi client.ts:248-259`），请求：

```json
{ "filekey": "32hex", "media_type": 1|2|3|4, "to_user_id": "...",
  "rawsize": 明文长度, "rawfilemd5": "md5hex", "filesize": 密文长度,
  "no_need_thumb": true, "aeskey": "32hex", "base_info": {...} }
```

响应 `upload_full_url` 或 `upload_param`，两者皆无 ⇒ 报错。

## 3. 方案

### 3.0 三个角色与两条方向（先对齐主体）

| 角色 | 是谁 | 职责 |
|---|---|---|
| **用户** | 拿手机的人 | 在微信里直接发文件/图片，**不敲任何命令** |
| **桥** | `ys-weixin-channel` 进程 | 唯一的网络出口：CDN 上传/下载、加密、发消息 |
| **agent** | `ys-coding-agent` 子进程 | 干活；要发文件时**必须经由桥** |

两条方向，两条都由桥执行网络动作：

```
入站（用户 → agent）
  用户微信直接发图/文件
    → 桥下载解密落盘
    → 桥把路径写进 prompt
    → agent 自己调 view_image 看

出站（agent → 用户）
  agent 要发文件
    → agent 调用桥提供的发件工具（见 3.3）
    → 桥校验 → CDN 上传 → 发 file_item
    → 用户微信里直接收到文件
```

### 3.1 入站：落盘 + 路径进 prompt

用户**直接发**，不需要任何命令：

```
消息到达
  → route: 有 text ⇒ Ask{prompt}
          无 text 但有媒体 ⇒ Ask{prompt: ""}   ← 新增判定，不再 Ignore
  → handle_message:
      下载（AES 解密）→ 落盘 <state>/media/inbound/<uuid>-<safe-name>
      图片 → note "[图片 /path/a.jpg]"
      文件 → note "[文件 report.pdf（12345 字节）/path/x-report.pdf]"
      视频 → note "[视频 /path/v.mp4]"
      语音 → 有 STT 文本 ⇒ 直接用作文本；无 ⇒ note "[语音，无转写]"
      prompt = 原文 + 全部 note
  → agent 收到 prompt，对图片自行调 view_image
```

**为什么走路径而不走 base64**：`ContentBlock::Image` 只存路径（`ys-core/src/message.rs:37-42`），且 `--json` 模式下桥与 agent 只有 argv + stdout 边界，没有传图像块的通道。落盘是唯一不需要改 agent 的做法。

### 3.2 出站：独立 `send` 子命令（agent 直接调用）

**agent 不能自己发**——它不知道 token、不知道 CDN 地址、也没有 AES 实现。但**也不需要桥开端口**：
`ys-weixin-channel` 自己就是二进制，加一个 `send` 子命令，agent 用 `bash` 工具直接调。

```
agent（有 bash 工具）:
  ys-weixin-channel send /tmp/report.pdf --text "报告做好了"

send 子命令:
  读 state.json（open_shared，不抢 run 的单实例锁）
  校验白名单 + 路径（在允许根内）+ 大小（按微信上限）
  getuploadurl → AES 加密 → CDN 上传 → send_message(file_item)
  退出码：0 成功 / 1 失败 / 2 参数错
```

**agent 怎么知道「发给谁」**：桥 spawn agent 时经 env 注入（`run_turn` 已有 `envs` 参数，
`turn/mod.rs:58-60` 逐条 `cmd.env`）：

```
YUSHAN_WEIXIN_SEND_TO=<当前消息的 from_user_id>
YUSHAN_WEIXIN_STATE_DIR=<状态目录>   # send 子命令据此找凭证，不依赖 agent 的 cwd
```

`context_token` 由 `send` 自己从 `state.json` 的 `users[to].context_token` 读
（桥在 `bridge.rs:557` 已经写进去了）。

**为什么这比本地 HTTP 好**：

| | 本地 HTTP | **`send` 子命令** |
|---|---|---|
| 监听端口 | 要 | 不要 |
| 鉴权 | 要自己造 token | 靠 `allowed_users` + 允许根 |
| 生命周期 | 要管后台任务 | 进程用完即退 |
| agent 怎么调 | `curl` 拼 JSON | 一行命令 |
| 失败反馈 | 要看 HTTP 码 | 退出码 + stderr |

**代价（诚实记录）**：

1. **拿不到 agent 的真实身份**。`send` 从 state 里挑「最近活跃的用户」（`updated_at` 最大），
   同一时刻有多个用户并发时可能发错人。缓解：env 里给了 `SEND_TO` 就用它，只有缺 env 时才猜。
2. **无法确认 agent 确实要发**。agent 可能被提示注入诱导去调 `send`。
   缓解：限制允许根 + 上限 + 在 agent 的 prompt 里明写这条能力。

### 3.3 模块划分

```
src/media/
├── mod.rs       # 对外：download_inbound / upload_outbound
├── aes.rs       # encrypt/decrypt_ecb、padded_size、parse_aes_key（纯函数，无 IO）
├── cdn.rs       # 下载（限流+超时+重试）、上传（重试+4xx 快速失败）
├── mime.rs      # 扩展名 → media_type、魔数嗅探图片 MIME
└── store.rs     # 落盘：目录、文件名净化、大小上限

src/cmd_send.rs  # send 子命令：读 state → 校验 → 上传 → 发消息
```

## 4. 关键决策

| # | 决策 | 理由 | 代价 |
|---|---|---|---|
| **M1** | 入站媒体落盘，路径进 prompt，不传字节 | agent 已有 `view_image`；`ContentBlock::Image` 本就只存路径；零 agent 改动 | 多一次磁盘写；prompt 里出现本机路径 |
| **M2** | 出站做成独立 `send` 子命令，agent 用 bash 调用 | 不开端口、不造 token、进程用完即退；`ys-weixin-channel` 本就是二进制 | 拿不到 agent 身份，只能靠 env 传 |
| **M3** | 新依赖只加 `aes` / `md-5` / `base64` | `base64` 已在 workspace（`adapters/model-openai-compatible/Cargo.toml:17`）；AES-128-ECB 与 MD5 无现成替代 | 三个叶子依赖 |
| **M4** | 加 `CDN_BASE` 常量写死 | 参考实现同样写死（`pi config.ts:202`）；登录响应里无此字段 | 服务端换域名需改代码 |
| **M5** | 上限跟随微信：普通文件 100 MiB、图片 10 MiB、视频 25 MiB | 微信客户端自身的上限；超出微信会拒收，提前拦能给出准确原因 | 上限是硬编码估计值，微信可能调整 |
| **M6** | 语音只取 STT 文本，不做 SILK 转码 | `ContentBlock` 只有 Text/ToolUse/ToolResult/Image，**没有 Audio**；转码了 agent 也处理不了 | 无转写时只能说「收到语音」 |
| **M7** | 下载走流式 + `content-length` 预检 | 参考实现踩过「先占满内存再拒」（`pi media.ts:60-88`） | 代码略长 |

| **M8** | 允许根 = 会话 cwd 及其子目录 | 零配置，与已有 `/cd` 语义一致；越界直接拒 | agent 需先 `/cd` 到目标目录才能发那儿的文件 |

## 5. 风险

| # | 风险 | 缓解 |
|---|---|---|
| R1 | AES 密钥编码猜错（图片 vs 文件两套） | 两条路径各写用例，用参考实现的样本值 |
| R2 | CDN 半截响应 ⇒ 解密报 padding 错，掩盖真因 | 校验实收字节 == `content-length`，不符按截断报错 |
| R3 | 文件名含 `../` 或控制字符 ⇒ 路径穿越 | `basename` + 非法字符替换 + 随机前缀 |
| R4 | 媒体消息被当成空消息仍静默 | `route` 增加「有媒体」判定；两者皆无才 Ignore |
| R5 | 上传大文件阻塞回合 | 上限预检 + 超时 |

## 6. 测试合同

| # | 验收 | 优先级 |
|---|---|---|
| T1 | `padded_size` 与参考实现逐值一致（0/1/15/16/17/1000） | 必测 |
| T2 | `parse_aes_key` 两种编码都解出同一把 16 字节密钥 | 必测 |
| T3 | ECB 加解密往返（含跨块、恰好整块、空输入） | 必测 |
| T4 | 纯图片消息不再 `Ignore`，产生含路径的 prompt | 必测 |
| T5 | 纯文件 / 纯视频 / 纯语音消息同样不丢 | 必测 |
| T6 | 语音有 STT 文本时用作文本，不产生 note | 必测 |
| T7 | 文件名 `../../etc/passwd` 落盘后仍在 media 目录内 | 必测 |
| T8 | 超上限的下载在写完前中止 | 必测 |
| T9 | `send` 无凭证 / 未登录 ⇒ 退出码 1 + 明确错误 | 必测 |
| T10 | `send` 路径不在允许根内 ⇒ 拒绝（不读文件） | 必测 |
| T11 | `send` 按扩展名选对 `media_type`（.jpg→IMAGE、.mp4→VIDEO、.pdf→FILE） | 必测 |
| T12 | 出站 `image_item.aes_key` = base64(hex ASCII) | 必测 |
| T13 | `send` 不抢 `run` 的单实例锁（用 `open_shared`） | 必测 |
| T14 | `SEND_TO` env 优先于「最近活跃用户」推测 | 必测 |
| T15 | 真 CDN 上传下载 | MANUAL_ACK_REQUIRED |
| T16 | 微信里真实收发图片/文件 | MANUAL_ACK_REQUIRED |

## 9. 已确认

1. **入站**：用户在微信里**直接发**文件/图片，不敲命令。
2. **出站**：`ys-coding-agent` 要发文件时**经桥**（工具调用或命令脚本皆可）。
3. **上限**：跟随微信，不用内存硬上限做约束。

## 7. HEIC 转码

微信 iOS 客户端发图可能是 HEIC。`ys-core::sniff_image`（`crates/ys-core/src/media.rs:60-87`）
只认 PNG / GIF / BMP / WebP / TIFF / JPEG，`view_image` 会回 `not a supported image`。
且视觉模型只接受 PNG / JPEG / GIF / WebP（`is_vision_supported`，`:31-33`）。

**因此必须真转码，不能只做嗅探认识**。

### 7.1 方案

入站图片落盘前插入一步：若字节是 HEIC ⇒ 解码 → 缩到长边 ≤ 2048 → 编码 JPEG ⇒ 落盘 `.jpg`。

```
下载解密 → 是 HEIC？ ─否→ 原样落盘（现有路径）
                └是→ heic-rs 解码 → thumbnail(2048) → JPEG 编码 → 落盘 .jpg
```

插入点在 `media/mod.rs` 的 `image_note`：拿到 `bytes` 之后、`store::unique_path` 之前。
**不动 `crates/` 任何代码** —— `view_image` 拿到的已经是 JPEG。

### 7.2 HEIC 魔数

```
偏移 [4..8]  == b"ftyp"
偏移 [8..12] ∈ {heic, heix, hevc, hevx, heim, heis, hevm, hevs, mif1, msf1}
```

只用 `major_brand` 判，**不再看兼容品牌**：实测 6 个 macOS 自带 HEIC，`major_brand` 全是 `heic`，
而 `mif1` 等兼容品牌亦可能出现在纯 AVIF 里，看了反而误判。

### 7.3 代价（实测）

本机 `Mac Blue.heic`（9.3 MB，6016×6016）：

| 阶段 | 耗时 |
|---|---|
| `heic-rs` 解码 | 3.6s（产出 108 MB RGB） |
| `thumbnail(2048)` | 2.6s |
| JPEG 编码 | 0.7s |
| **合计** | **≈7s**，输出 256 KB |

12MP iPhone 照片（4032×3024）像素内存约 35 MB。

### 7.4 新增依赖

```toml
heic-rs = "0.1"                                    # 纯 Rust，无 C，MIT/Apache
image = { version = "0.25", default-features = false, features = ["jpeg"] }
```

长边上限 2048 写成常量 `HEIC_MAX_EDGE`，可按需调整。

### 7.5 失败处置

转码失败（损坏的 HEIC / 超长耗时）⇒ 按现有 `fail_note` 报错，**不静默落盘原始 HEIC**。
理由：落了也用不了，不如说清楚。

## 8. 已确认的取舍

1. **入站**：用户在微信里**直接发**文件/图片，不敲命令。
2. **出站**：`ys-coding-agent` 要发文件时**经桥**，形态为 `ys-weixin-channel send` 子命令。
3. **上限**：跟随微信（普通文件 100 MiB / 图片 10 MiB / 视频 25 MiB）。
4. **允许根**：会话 cwd 及其子目录（用户选 A）。
