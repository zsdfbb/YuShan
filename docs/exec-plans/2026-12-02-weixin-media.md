# exec-plan: weixin-channel 媒体收发

- 需求：`ys-weixin-channel` 支持收发图片与文件
- 设计：`docs/arch/weixin-channel/media.md`
- 基线：`e3ab698`（备份分支 `sw-backup/weixin-media`）
- 范围：**只改 `apps/ys-weixin-channel/`**。`crates/` / `adapters/` / `apps/coding-agent/` 零改动

## 接口冻结

跨单元共享的签名，Phase 3 不得变更：

```rust
// src/media/aes.rs
pub fn padded_size(plain: usize) -> usize;
pub fn encrypt_ecb(plain: &[u8], key: &[u8; 16]) -> Result<Vec<u8>, MediaError>;
pub fn decrypt_ecb(cipher: &[u8], key: &[u8; 16]) -> Result<Vec<u8>, MediaError>;
pub fn parse_aes_key(base64_key: &str) -> Result<[u8; 16], MediaError>;

// src/media/mime.rs
pub enum MediaKind { Image, Video, File }
pub fn kind_from_path(path: &Path) -> MediaKind;
pub fn detect_image_mime(head: &[u8]) -> &'static str;

// src/media/store.rs
pub fn sanitize_name(raw: &str) -> String;
pub fn media_dir(state_dir: &Path) -> PathBuf;

// src/media/mod.rs
pub struct InboundMedia { pub notes: Vec<String>, pub text: Option<String> }
pub async fn download_inbound(client: &IlinkClient, items: &[MessageItem], dir: &Path) -> Result<InboundMedia, MediaError>;
pub async fn upload_outbound(client: &IlinkClient, path: &Path, to: &str) -> Result<UploadedInfo, MediaError>;

// src/ilink/mod.rs（U4 补，`post` 现在是私有的）
pub async fn get_upload_url(&self, req: &GetUploadUrlReq) -> Result<GetUploadUrlResp, IlinkError>;
```

## 文件集冲突处置

`src/bridge.rs` 被 U5（`route` / `handle_message`）与 U6（`run_and_reply` 注入 env）共同修改。
**串行**：U6 `deps = U4(hard), U5(hard)`，不得并行。

`src/ilink/mod.rs` 只由 U4 改（加 `get_upload_url`），与 U2 的 `proto.rs` 不冲突。

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | AES-128-ECB 加解密与 `aes_key` 两种编码解析逐值正确 | `src/media/aes.rs`, `src/media/mod.rs`(骨架) | — | M | deep |
| U2 | 协议媒体字段与参考实现逐字段一致，序列化往返不丢字段 | `src/ilink/proto.rs` | — | M | shallow |
| U3 | 入站媒体落盘，文件名不可逃逸 media 目录 | `src/media/store.rs`, `src/media/mime.rs` | U1(soft) | M | deep |
| U4 | CDN 上传下载：超限/截断/4xx 都有明确错误，不静默 | `src/media/cdn.rs` | U1(hard), U2(hard) | L | deep |
| U5 | 纯媒体消息不再被静默丢弃，prompt 里带路径 | `src/bridge.rs`(route + handle), `src/media/mod.rs` | U3(hard), U4(hard) | L | deep |
| U6 | `send` 子命令：允许根外拒发、不抢 run 的锁 | `src/cmd_send.rs`, `src/main.rs`, `src/bridge.rs`(env 注入) | U4(hard), U5(hard) | M | deep |

## 单元详情

### U1 — AES-128-ECB 与密钥解析  [deep]

- **涉及文件**：
  - `src/media/aes.rs`（新建，~90 行）
  - `src/media/mod.rs`（新建，~40 行：`MediaError` + `pub mod` 声明）
  - `Cargo.toml`（加 `aes` / `md-5` / `base64`）
- **契约**：
  - `padded_size(n) = ((n + 1 + 15) / 16) * 16`，与参考实现 `pi media.ts:23` 逐值一致
  - `parse_aes_key`：base64 解出 16 字节 ⇒ 直接用；解出 32 字节且是 hex ASCII ⇒ 二次 hex 解码；其余报错
  - `encrypt_ecb` / `decrypt_ecb` 用 PKCS7 填充
- **测试场景**：`padded_size` 边界（0/1/15/16/17/1000）；两种密钥编码解出同一把 key；加解密往返（空/整块/跨块）；非法密钥报错不 panic
- **验证命令**：
  - `./scripts/cargo-build.sh test -p ys-weixin-channel media::aes` — 期望 10+ passed
  - `cargo fmt -p ys-weixin-channel -- --check`
- **变异要求**：
  - 把 `padded_size` 的 `+1` 去掉 ⇒ 边界用例（16/17）必须变红
  - 把 `parse_aes_key` 的 hex 分支删掉 ⇒ 文件密钥用例必须变红

### U2 — 协议媒体字段  [shallow]

- **涉及文件**：`src/ilink/proto.rs`（修改，~60 行）
- **契约**：`CDNMedia` / `ImageItem` / `VoiceItem` / `FileItem` / `VideoItem` 字段名与 JSON 键与 `pi types.ts:51-92` 逐字段一致；未知字段不报错
- **测试场景**：每个结构体 serde 往返；缺字段用默认值；`GetUploadUrlReq` / `Resp` 序列化键名正确
- **验证命令**：
  - `./scripts/cargo-build.sh test -p ys-weixin-channel ilink::proto` — 期望全过

### U3 — 落盘与文件名净化  [deep]

- **涉及文件**：
  - `src/media/store.rs`（新建，~100 行）
  - `src/media/mime.rs`（新建，~80 行）
- **契约**：
  - `sanitize_name("../../etc/passwd")` 的结果不含 `/`、不以 `.` 开头
  - 落盘路径 = `media_dir/inbound/<pid>-<seq>-<safe>`
  - `kind_from_path`：`.jpg/.png/.gif/.webp` ⇒ Image，`.mp4/.mov` ⇒ Video，其余 ⇒ File
  - `detect_image_mime` 按魔数（JPEG/PNG/GIF/WEBP）
- **测试场景**：路径穿越（`../`、绝对路径、控制字符、超长名）；扩展名大小写；魔数嗅探四种格式；目录不存在时自建
- **验证命令**：
  - `./scripts/cargo-build.sh test -p ys-weixin-channel media::store media::mime`
- **变异要求**：
  - 去掉 `sanitize_name` 里的 `basename` ⇒ 路径穿越用例必须变红

### U4 — CDN 上传下载  [deep]

- **涉及文件**：`src/media/cdn.rs`（新建，~180 行）、`src/ilink/mod.rs`（加 `get_upload_url`，~20 行）
- **契约**：
  - 下载：`full_url` 优先，否则拼 `{CDN_BASE}/download?encrypted_query_param=...`
  - 实收字节 ≠ `content-length` ⇒ 按截断报错（不交给解密去报 padding 错）
  - 超过上限在读完前中止
  - 上传：`upload_full_url` 优先，否则拼 `{CDN_BASE}/upload?...&filekey=...`；响应头 `x-encrypted-param` 是下载参数
  - 4xx 不重试；5xx 重试 3 次
- **测试场景**：正常下载解密；`full_url` 与拼接两条路径；截断检测；超限中止；4xx 快速失败；5xx 重试后成功；缺 `x-encrypted-param` 报错
- **验证命令**：
  - `./scripts/cargo-build.sh test -p ys-weixin-channel media::cdn` — 期望 12+ passed
- **变异要求**：
  - 去掉截断检测 ⇒ 截断用例必须变红
  - 4xx 改成也重试 ⇒ 快速失败用例必须变红

### U5 — 入站接线  [deep]

- **涉及文件**：
  - `src/bridge.rs`（修改：`route` 增加「有媒体」判定；`handle_message` 调 `download_inbound`）
  - `src/media/mod.rs`（补 `download_inbound` 实现）
- **契约**：
  - 有文本无媒体 ⇒ 行为不变
  - 无文本有媒体 ⇒ **不再 `Route::Ignore`**，产生含路径的 prompt
  - 下载失败 ⇒ 回一句明确错误，不静默
- **测试场景**：纯图片/纯文件/纯视频/纯语音（有 STT / 无 STT）；图文混合；下载失败；文件名穿越
- **验证命令**：
  - `./scripts/cargo-build.sh test -p ys-weixin-channel`
- **变异要求**：
  - 把「有媒体」判定删掉 ⇒ 纯图片消息用例必须变红

### U6 — `send` 子命令  [deep]

- **必须可单测的纯函数**（不能把校验埋在 `cmd_send` 里）：

```rust
// 目标已在允许根内 ⇒ Ok；否则 Err 带原因
pub fn ensure_within_root(root: &Path, target: &Path) -> Result<(), String>;
```

`root` 与 `target` 都由调用方传入**已 canonicalize** 的路径。这样测试不需要真建符号链接也能覆盖
「前缀陷阱」；另补一条用真符号链接的用例。
- **涉及文件**：
  - `src/cmd_send.rs`（新建，~150 行）
  - `src/main.rs`（加 `send` 分支 + USAGE）
  - `src/bridge.rs`（`run_and_reply` 里注入 `YUSHAN_WEIXIN_SEND_TO` / `YUSHAN_WEIXIN_STATE_DIR`）
- **deps 理由**：`U5(hard)` —— 与 U5 共改 `bridge.rs`，必须等 U5 落盘后再动，否则互相覆盖
- **契约**：
  - `send <path> [--text <t>]`
  - 用 `StateFile::open_shared`，不抢 `run` 的排他锁
  - 允许根 = `users[to].cwd`（空则进程 cwd）及其子目录，**双方 `canonicalize` 后按路径分量比较**
  - 目标用户：env `YUSHAN_WEIXIN_SEND_TO` 优先，否则取 `updated_at` 最大的用户
  - 按扩展名选 `media_type`；超过微信上限拒绝
  - 退出码 0/1/2

**允许根校验的三个陷阱（必须都避开）**：

1. **不能用字符串 `starts_with`**：`/home/u/project-evil` 会匹配 `/home/u/project`。
   用 `Path::starts_with`（按分量比较）。
2. **必须先 `canonicalize` 目标路径**：`cwd/link -> /etc` 时 `link/passwd` 字符串上在根内，
   实际指向 `/etc/passwd`。canonicalize 后比较才能拦住。
3. **符号链接在根内指向根外**：同上，canonicalize 解决。

`persist_cd`（`bridge.rs:501-517`）存的是 canonicalize 后的绝对路径，所以允许根本身已是规范形式；
但**仍需 canonicalize 目标**，否则 `cwd/../../../etc/passwd` 会通过字符串检查。
- **测试场景**：未登录；缺参；路径不存在；路径在允许根外；扩展名→类型映射；env 优先于推测；不抢锁（`run` 持锁时仍能读）
- **验证命令**：
  - `./scripts/cargo-build.sh test -p ys-weixin-channel cmd_send`
- **变异要求**：
  - 去掉允许根校验 ⇒ 越界用例必须变红
  - `open_shared` 换成 `open` ⇒ 「run 持锁时 send 可用」用例必须变红

## 出站消息字段（U6 必读，易错）

来源：`tmp/pi-weixin-bridge/src/message/builder.ts:38-113`。**`len` 与 `mid_size` 不同源**：

| 消息 | 字段 | 值 |
|---|---|---|
| image | `image_item.media.encrypt_query_param` | `download_param` |
| image | `image_item.media.aes_key` | **base64(hex 字符串的 ASCII)** |
| image | `image_item.media.encrypt_type` | `1` |
| image | `image_item.mid_size` | **密文**大小 `cipher_size` |
| file | `file_item.len` | **明文**大小 `file_size`（字符串） |
| video | `video_item.video_size` | **密文**大小 `cipher_size` |

`client_id` 参考实现会设，但现有 `text_message` 未设也能发（`outbound.rs:72-85`），不强制。

## 待 U6 一并修

1. **`post_capped` 每次上传新建 `reqwest::Client`**（`media/cdn.rs:258`）。macOS 首次要代理探测约 4s，
   每次 `send` 多付一次。U5 会给 `IlinkClient` 加 `pub fn http()`，U6 改用它。
2. **`config.rs` 的 `#[allow(dead_code)]`** 与 `media/mod.rs` 的模块级 allow：接线完成后重评，能删就删。

## 验证清单

- [ ] 每个单元的不变量都有对应用例，且用例能因该不变量被破坏而变红
- [ ] `./scripts/par-test.sh` — 全绿
- [ ] `cargo fmt --all -- --check` — 干净
- [ ] `./scripts/cargo-build.sh clippy -p ys-weixin-channel --all-targets` — 无新增告警
- [ ] `bash scripts/check-dag.sh [ROOT] docs/exec-plans/2026-12-02-weixin-media.md` — 通过

## MANUAL_ACK_REQUIRED

- [ ] 微信里真实发一张图给 bot，确认 agent 能看到（回复描述图片内容）
- [ ] 微信里真实发一个 PDF 给 bot，确认 agent 能读到路径
- [ ] agent 调 `ys-weixin-channel send <path>`，确认手机收到文件
