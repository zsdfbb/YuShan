//! `view_image` 工具：只读文件头嗅探格式与尺寸，把**引用**交给适配器（像素读取与 base64 只在出站时发生）。

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use ys_core::{ImageDetail, MediaAttachment, ToolResult, sniff_image};
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec};

use crate::workspace_path::{absolute_notice, attach_notice};

/// 嗅探时最多读的文件头字节数；六种格式的尺寸字段都在前 64 字节内，取 256 KiB 作宽裕上界。
const HEAD_BYTES: usize = 256 * 1024;

/// 单图体积硬上限（与适配器 `DEFAULT_SINGLE_MAX_BYTES` 同值）：判据是 **base64 编码后**的线上长度，工具层先拒一次以早点告知模型。
const MAX_BYTES: u64 = 32 * 1024 * 1024;

/// `data:` URL 的线上长度（base64 膨胀 4/3 + 前缀）；必须与适配器判 32 MiB 的算术逐字相同。
fn wire_len(raw: u64, mime: &str) -> u64 {
    raw.div_ceil(3) * 4 + "data:".len() as u64 + mime.len() as u64 + ";base64,".len() as u64
}

/// `detail` schema 接受的全部取值；`low` / `auto` 一律 `InvalidInput`，不静默当成 `high`。
const DETAIL_VALUES: [&str; 2] = ["high", "original"];

pub struct ViewImageTool {
    workspace: PathBuf,
}

impl ViewImageTool {
    /// 工作区根：相对路径以它为解析根，与 `read` / `ocr` 同口径。
    pub fn with_workspace(mut self, workspace: PathBuf) -> Self {
        self.workspace = workspace;
        self
    }

    fn new_with(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

/// 缺省工作区 = 进程 cwd（与 `read` 的 `Default` 同规：装配端总会显式传入真实根）。
impl Default for ViewImageTool {
    fn default() -> Self {
        Self::new_with(PathBuf::from("."))
    }
}

#[async_trait::async_trait]
impl Tool for ViewImageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "view_image",
            // 陈述自己的场景即可；分流句在两处工具描述都写一遍，模型才能判「要字还是要形」。
            "View a local image file from the filesystem when visual inspection is needed. \
             Use this for images already available on disk; use `ocr` instead when you need the \
             text in the image together with its pixel coordinates. \
             URLs are not accepted.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to a local image file. Relative paths resolve \
                                        against the workspace root (URLs are not accepted)."
                    },
                    "detail": {
                        "type": "string",
                        "enum": DETAIL_VALUES,
                        "description": "How much visual detail the model should receive \
                                        (default `high`)."
                    }
                },
                // 只有 `path` 必填：`detail` 有缺省值，列进 `required` 会逼模型每次重复默认值。
                "required": ["path"]
            }),
        )
    }

    /// 只读：读文件头 + `metadata`，不写任何位置 ⇒ 与 `read` / `ls` 同组。
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, _ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let raw = input["path"]
            .as_str()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidInput(
                    "view_image: missing 'path' — pass a local image path, e.g. \
                     view_image(path=\"shot.png\")"
                        .to_owned(),
                )
            })?;

        let detail = parse_detail(input.get("detail"))?;
        let path = resolve(&self.workspace, raw);
        let path_notice = absolute_notice("view_image", raw, &self.workspace);

        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(failure(format!(
                    "view_image: image not found: {}",
                    path.display()
                )));
            }
            Err(e) => {
                return Ok(failure(format!(
                    "view_image: cannot stat {}: {e}",
                    path.display()
                )));
            }
        };
        // `metadata` 跟随符号链接 ⇒ 指向目录的链接也归入「不是常规文件」，与用户直觉一致。
        if !meta.is_file() {
            return Ok(failure(format!(
                "view_image: not a regular file: {} (directories, FIFOs and devices cannot be \
                 viewed as images — pass the image file inside it)",
                path.display()
            )));
        }
        let len = meta.len();

        // 只读有界前缀 `min(HEAD_BYTES, len)`：体积闸门依赖嗅探出的 mime，故先读头，代价恒定。
        let head = match read_head(&path, len as usize) {
            Ok(head) => head,
            Err(e) => {
                return Ok(failure(format!(
                    "view_image: cannot read {}: {e}",
                    path.display()
                )));
            }
        };
        let Some((format, width, height)) = sniff_image(&head) else {
            return Ok(failure(format!(
                "view_image: not a supported image: {} (supported: png, jpeg, gif, webp, bmp, \
                 tiff)",
                path.display()
            )));
        };

        // 体积闸门按编码后判（与适配器同口径），否则模型会先见「成功」再在出站时见「超限」。
        let wire = wire_len(len, format.mime());
        if wire > MAX_BYTES {
            // 一并给出精确字节数：边界附近两种体量会舍入成同一个 `mib` 读数。
            return Ok(failure(format!(
                "view_image: image too large: {} ({} once base64-encoded ({} B) > {} ({} B); the \
                 file on disk is {})",
                path.display(),
                mib(wire),
                wire,
                mib(MAX_BYTES),
                MAX_BYTES,
                mib(len)
            )));
        }

        // 文案报原图体积（与 `ls -l` 一致）；`is_vision_supported` 为假的格式仍照常交出附件，由适配器判决。
        let content = format!(
            "image: {} ({}, {}×{}, {}) — attached as pixels, not text",
            path.display(),
            format.mime(),
            width,
            height,
            mib(len)
        );
        Ok(attach_notice(
            ToolResult {
                content,
                is_error: false,
                media: vec![MediaAttachment::Image {
                    // 原样保留调用方给的路径串：适配器与 TUI 都按它回读/显示。
                    path: raw.to_owned(),
                    detail: Some(detail),
                }],
            },
            path_notice.as_deref(),
        ))
    }
}

/// 失败结果：`is_error: true` 且 **`media` 恒空**（跨层硬不变量）。
fn failure(reason: String) -> ToolResult {
    ToolResult::text(reason, true)
}

/// `detail` 只接受 [`DETAIL_VALUES`]，缺省 [`ImageDetail::High`]；显式传 `low` / `auto` 一律 `InvalidInput`。
fn parse_detail(value: Option<&Value>) -> Result<ImageDetail, ToolError> {
    match value {
        None | Some(Value::Null) => Ok(ImageDetail::High),
        Some(Value::String(s)) if s == "high" => Ok(ImageDetail::High),
        Some(Value::String(s)) if s == "original" => Ok(ImageDetail::Original),
        Some(other) => Err(ToolError::InvalidInput(format!(
            "view_image: 'detail' must be one of {DETAIL_VALUES:?} (default \"high\"), got {other}"
        ))),
    }
}

/// 相对路径以 workspace 根为根；绝对路径原样使用。
fn resolve(workspace: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    }
}

/// 读文件头的前 [`HEAD_BYTES`] 字节（不超过 `len`）。
fn read_head(path: &Path, len: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut head = vec![0u8; len.min(HEAD_BYTES)];
    let mut filled = 0;
    // `read` 可能短读（管道/特殊文件），故循环到填满或 EOF。
    while filled < head.len() {
        match file.read(&mut head[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    head.truncate(filled);
    Ok(head)
}

/// 人类可读的体量（`1.4 MiB` / `512 B`），与 C4 的样例句式一致。
fn mib(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < MIB as u64 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{ctx, test_dir};

    fn tool(dir: &Path) -> ViewImageTool {
        ViewImageTool::new_with(dir.to_path_buf())
    }

    /// 造一个「合法 PNG 头 + 垃圾尾部」的文件：头给出尺寸，尾部让总体积可控。
    fn write_png(dir: &Path, name: &str, width: u32, height: u32, total: usize) -> PathBuf {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        assert!(total > bytes.len(), "total 必须大于头长");
        bytes.resize(total, 0x5A);
        let path = dir.join(name);
        std::fs::write(&path, &bytes).unwrap();
        path
    }

    /// C4 三条断言：`content` 不含 `base64` / `data:`、体积有界、`media` 恰 1 条；夹具取 22 MiB（编码后在 32 MiB 上限内）。
    #[test]
    fn content_is_bounded_metadata_and_media_holds_the_reference() {
        let started = std::time::Instant::now();
        let dir = test_dir("view_image_big");
        std::fs::create_dir_all(&dir).unwrap();
        const BIG: usize = 22 * 1024 * 1024;
        let path = write_png(&dir, "big.png", 1920, 1080, BIG);
        assert!(path.is_file(), "夹具应落盘");

        let result = run(tool(&dir), json!({ "path": "big.png" }));

        // ① 绝不是 data URL。
        assert!(
            !result.content.contains("base64"),
            "content 不得含 base64：{}",
            result.content
        );
        assert!(
            !result.content.contains("data:"),
            "content 不得含 data:：{}",
            result.content
        );
        // 判据是编码后：22 MiB 编码后 ≈ 29.3 MiB 仍在上限内。
        let wire = wire_len(BIG as u64, "image/png");
        assert!(
            wire < MAX_BYTES,
            "前提：夹具编码后必须仍在上限内（{wire} < {MAX_BYTES}）"
        );
        // ② 有界：路径 + 百字节量级。40 MiB 的文件也不得把界突破。
        assert!(
            result.content.len() < 500,
            "content 必须是一行有界元信息（实测 {} 字节）：{}",
            result.content.len(),
            result.content
        );
        assert!(
            !result.content.contains('\n'),
            "content 必须只有一行：{}",
            result.content
        );
        // ③ 媒体恰一条，且指向调用方给的路径。
        assert!(!result.is_error, "合法 PNG 不该失败：{}", result.content);
        assert_eq!(result.media.len(), 1, "media 恰有 1 条");
        assert_eq!(
            result.media[0],
            MediaAttachment::Image {
                path: "big.png".to_owned(),
                detail: Some(ImageDetail::High),
            },
            "media 只带路径与 detail，不带字节"
        );

        println!(
            "C4 夹具（22 MiB 原图 / 编码后 {}）耗时 {:?}；content = {:?}（{} 字节）",
            mib(wire),
            started.elapsed(),
            result.content,
            result.content.len()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `detail` schema 的枚举值恰为 `["high","original"]`，且 `required` 只有 `path`。
    #[test]
    fn spec_detail_enum_is_exactly_high_and_original() {
        let spec = ViewImageTool::default().spec();
        assert_eq!(spec.name, "view_image");
        assert_eq!(
            spec.description,
            "View a local image file from the filesystem when visual inspection is needed. \
             Use this for images already available on disk; use `ocr` instead when you need the \
             text in the image together with its pixel coordinates. \
             URLs are not accepted.",
            "描述逐字（陈述自己的场景，不声明独家；含到 `ocr` 的分流指引）"
        );

        let detail = &spec.parameters["properties"]["detail"];
        assert_eq!(
            detail["enum"],
            json!(["high", "original"]),
            "工具层收窄到两档（low/auto 不进 schema）"
        );
        assert_eq!(spec.parameters["required"], json!(["path"]));
        println!(
            "view_image 的 parameters schema：{}",
            serde_json::to_string_pretty(&spec.parameters).unwrap()
        );
        assert!(
            spec.parameters["properties"]["path"]["description"]
                .as_str()
                .unwrap()
                .contains("workspace root"),
            "path 描述须说明相对 workspace 根解析"
        );
    }

    /// 缺省 `high`；`original` 原样透传。
    #[test]
    fn detail_defaults_to_high_and_accepts_original() {
        let dir = test_dir("view_image_detail");
        std::fs::create_dir_all(&dir).unwrap();
        let _ = write_png(&dir, "a.png", 8, 6, 64);

        let default = run(tool(&dir), json!({ "path": "a.png" }));
        assert_eq!(
            default.media[0],
            MediaAttachment::Image {
                path: "a.png".into(),
                detail: Some(ImageDetail::High),
            }
        );

        let original = run(tool(&dir), json!({ "path": "a.png", "detail": "original" }));
        assert_eq!(
            original.media[0],
            MediaAttachment::Image {
                path: "a.png".into(),
                detail: Some(ImageDetail::Original),
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 传 `low` / `auto` / 未知值 ⇒ `InvalidInput`（不是静默当成 `high`）。
    #[test]
    fn low_and_auto_and_unknown_are_invalid_input() {
        for bad in ["low", "auto", "HIGH", ""] {
            let err = call_err(
                tool(Path::new(".")),
                json!({ "path": "a.png", "detail": bad }),
            );
            println!("detail={bad:?} ⇒ {err:?}");
            assert!(
                matches!(err, ToolError::InvalidInput(_)),
                "detail={bad:?} 应判 InvalidInput，实得 {err:?}"
            );
        }
    }

    /// 相对路径以 workspace 根为根（不是进程 cwd）。
    #[test]
    fn relative_path_resolves_against_workspace_root() {
        let dir = test_dir("view_image_rel");
        std::fs::create_dir_all(dir.join("shots")).unwrap();
        let _ = write_png(&dir.join("shots"), "a.png", 640, 480, 128);

        let result = run(tool(&dir), json!({ "path": "shots/a.png" }));
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("shots/a.png"),
            "元信息里的路径是 workspace 相对的原始串：{}",
            result.content
        );
        assert!(
            result.content.contains("640×480"),
            "尺寸来自文件头：{}",
            result.content
        );
        assert!(result.content.contains("image/png"), "{}", result.content);

        // 从别处起工具就不该找得到它（证明解析根确实是 workspace）。
        let other = test_dir("view_image_rel_other");
        std::fs::create_dir_all(&other).unwrap();
        let missing = run(tool(&other), json!({ "path": "shots/a.png" }));
        assert!(
            missing.is_error,
            "workspace 外不应命中：{}",
            missing.content
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
    }

    /// 失败路径统一形态：`is_error: true` 且 `media` 恒空（跨层硬不变量），覆盖不存在 / 非常规文件 / 非图片 / 编码后超限。
    #[test]
    fn failures_report_facts_with_empty_media() {
        let dir = test_dir("view_image_fail");
        std::fs::create_dir_all(dir.join("adir")).unwrap();
        std::fs::write(dir.join("notes.txt"), b"just text, no magic bytes").unwrap();
        // 头合法但编码后超 32 MiB：24 MiB 原图编码后恰是 32 MiB 载荷 + 22 B 前缀。
        let _ = write_png(&dir, "huge.png", 100, 100, 24 * 1024 * 1024);

        let cases = [
            ("missing.png", "not found"),
            ("adir", "not a regular file"),
            ("notes.txt", "not a supported image"),
            ("huge.png", "image too large"),
        ];
        for (path, expected) in cases {
            let result = run(tool(&dir), json!({ "path": path }));
            println!(
                "失败路径 {path}: is_error=true, media={:?}, content={:?}",
                result.media, result.content
            );
            assert!(result.is_error, "{path} 应判失败：{}", result.content);
            assert!(
                result.media.is_empty(),
                "{path} 失败时 media 必须为空（is_error ⇒ 无附件），实得 {:?}",
                result.media
            );
            assert!(
                result.content.contains(expected),
                "{path} 的原因应含 {expected:?}：{}",
                result.content
            );
        }

        // 缺 `path` 是**参数**错误（不是结果错误）：走 `Err` 而不是 `is_error`。
        let err = call_err(tool(&dir), json!({}));
        assert!(matches!(err, ToolError::InvalidInput(_)), "实得 {err:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 反向用例（体积判据的口径）：24 MiB 原图编码后 33,554,454 B > 32 MiB ⇒ 必须拒绝；按原图判会放过它。
    #[test]
    fn rejects_when_encoded_size_exceeds_limit_though_raw_does_not() {
        let dir = test_dir("view_image_wire");
        std::fs::create_dir_all(&dir).unwrap();
        const RAW: usize = 24 * 1024 * 1024;
        let path = write_png(&dir, "fits-on-disk.png", 1920, 1080, RAW);
        let raw = std::fs::metadata(&path).unwrap().len();
        let wire = wire_len(raw, "image/png");

        // 前提：按原图判会放过它，按编码后判必须拒。
        assert!(
            raw < MAX_BYTES,
            "前提：原图字节数在上限之内（{raw} < {MAX_BYTES}），按原图判就会放过它"
        );
        assert_eq!(wire, 33_554_454, "24 MiB 编码后 = 32 MiB 载荷 + 22 B 前缀");
        assert!(wire > MAX_BYTES, "编码后必须超限：{wire} > {MAX_BYTES}");

        let result = run(tool(&dir), json!({ "path": "fits-on-disk.png" }));

        assert!(
            result.is_error,
            "编码后超限必须拒绝，实得：{}",
            result.content
        );
        assert!(
            result.media.is_empty(),
            "失败时 media 恒空，实得 {:?}",
            result.media
        );
        // 文案报的是**编码后**的数（32.0 MiB），不是磁盘上的原图数（24.0 MiB）。
        assert!(
            result
                .content
                .contains(&format!("{} once base64-encoded", mib(wire))),
            "体积必须按编码后报：{}",
            result.content
        );
        // 双侧都显示「32.0 MiB」，只有精确字节数能区开 ⇒ 文案必须带上它，否则模型会拼命重试。
        assert!(
            result.content.contains(&format!("{wire} B"))
                && result.content.contains(&format!("{MAX_BYTES} B")),
            "边界附近两个体量舍入后同值，必须附精确字节数：{}",
            result.content
        );
        assert!(
            !result
                .content
                .contains(&format!("{} once base64-encoded", mib(raw))),
            "不得把原图大小当成编码后的数：{}",
            result.content
        );
        println!(
            "编码后超限：原图 {raw} B（{}）/ 编码后 {wire} B（{}）⇒ {}",
            mib(raw),
            mib(wire),
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只读工具 ⇒ `is_concurrency_safe()` 为真（与 `read` / `ls` 同组）。
    #[test]
    fn is_concurrency_safe_because_read_only() {
        assert!(ViewImageTool::default().is_concurrency_safe());
    }

    /// 后台运行时驱动一次 `call`。
    fn run(tool: ViewImageTool, input: Value) -> ToolResult {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async { tool.call(input, ctx()).await.unwrap() })
    }

    /// 期望 `Err` 的调用（参数校验失败）。
    fn call_err(tool: ViewImageTool, input: Value) -> ToolError {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async { tool.call(input, ctx()).await })
            .expect_err("应返回 InvalidInput")
    }
}
