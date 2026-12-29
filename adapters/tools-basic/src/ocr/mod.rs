//! `ocr` 工具（编排层）：图片里的文字连同位置信息取成文本；探测/argv/落盘在 [`engine`]，解析/过滤/渲染在 [`tsv`]。

pub mod engine;
pub mod tsv;

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use ys_core::ToolResult;
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec};

use self::engine::{Kind, OcrEngine, Spill};
use self::tsv::{FilterStats, Granularity, Header};
use crate::exec::{Bounded, Stop, run_bounded};
use crate::launch::Exec;
use ys_tool::{MAX_BYTES, MAX_LINES, SOFT_RESULT_BYTES, Truncation, head};

/// `lang` 的默认值（design §2.4：7 图逐图 CER 实测，`chi_sim+eng` 7/7 不劣于 `eng`）。
const DEFAULT_LANG: &str = "chi_sim+eng";

/// 参数结构（schema 与解析的同一份定义）；`lang`/`word_boxes` 的缺省必须与 [`Default`] 逐字一致，`path` 无默认。
#[derive(Debug, Clone, Deserialize)]
struct Args {
    /// 图像路径。相对路径以 workspace 根为解析根（与 `read` / `ls` 同口径）。
    path: PathBuf,
    /// 语种参数。**Vision 后端下被忽略**（该后端无语言旋钮，头行打 `n/a`，见 engine §2.3）。
    #[serde(default = "default_lang")]
    lang: String,
    /// 词级坐标。`true` 时恒落盘（词级内联会被误读成「词表只有这么多行」）。
    #[serde(default)]
    word_boxes: bool,
}

/// 落盘路径的临时性自述：不说这句，`--resume` 后 `read` 得 `not found` 时模型分不清「被清理」与「OCR 失败」。
const TEMP_FILE_WARNING: &str = "那个路径是临时文件 —— 系统随时可能清理它；\
     之后要用就现在 `read` 或 `cp` 走";

/// 失败原因摘要的字符上限（stderr 可能是一整页栈）。
const FAILURE_DETAIL_CHARS: usize = 240;

/// 读图像头所需的前缀字节数（TIFF 的 IFD0 可能离文件头较远，故给足）。
const DIM_HEAD_BYTES: usize = 256 * 1024;

/// `String` 的 `Default` 是空串，不是设计缺省值 ⇒ 单独给出。
fn default_lang() -> String {
    DEFAULT_LANG.to_owned()
}

impl Default for Args {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            lang: default_lang(),
            word_boxes: false,
        }
    }
}

/// `ocr` 工具；`workspace` 是相对路径的解析根，经 [`OcrTool::with_workspace`] 注入。
pub struct OcrTool {
    workspace: PathBuf,
    /// 探测结果（值）：测试经 [`OcrTool::with_engine`] 注入假后端目录。
    engine: OcrEngine,
    /// 执行器（`unsandboxed` 默认 = 直通）；沙箱由装配处经 [`OcrTool::with_exec`] 注入。
    exec: Exec,
}

impl OcrTool {
    /// 生产默认：相对路径以进程 cwd 为解析根，引擎按进程 `PATH` 探测。
    pub fn new() -> Self {
        Self {
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            engine: OcrEngine::detect(),
            exec: Exec::unsandboxed(),
        }
    }

    /// 换执行器（与 `GrepTool::with_exec` / `FindTool::with_exec` 同形）。
    pub fn with_exec(mut self, exec: Exec) -> Self {
        self.exec = exec;
        self
    }

    /// 换相对路径的解析根（照 `ReadTool::new(workspace)` 的既有形态）。
    pub fn with_workspace(mut self, workspace: PathBuf) -> Self {
        self.workspace = workspace;
        self
    }

    /// 换引擎探测结果（**构造器注入**：无 `env_lock`、无并行污染，见 design §3.4）。
    pub fn with_engine(mut self, engine: OcrEngine) -> Self {
        self.engine = engine;
        self
    }
}

impl Default for OcrTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for OcrTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            "ocr",
            "提取图片里的文字及其像素位置。设 word_boxes 可拿到逐词坐标",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "图片路径（png/jpg/jpeg/webp/gif/bmp/tiff）。\
                                        相对路径相对 workspace 根解析。"
                    },
                    "lang": {
                        "type": "string",
                        "description": "Tesseract 语言包，如 `eng` 或 `chi_sim+eng`（默认）。\
                                        macOS Vision 后端会忽略它，由后端自行探测语种。"
                    },
                    "word_boxes": {
                        "type": "boolean",
                        "description": "返回逐词坐标而不是逐行坐标（默认 false）。\
                                        此时结果一定写到临时文件。Vision 会退化成分词的行级坐标。"
                    }
                },
                // 只有 `path` 必填：另外两个有缺省值，列进 `required` 会逼模型每次重复默认值。
                "required": ["path"]
            }),
        )
    }

    /// 只读输入 + 幂等落盘（内容哈希命名 + 原子写）⇒ 可与批内其它并发安全的工具并行。
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    // **刻意不实现 `timeout()`** —— 保持默认 `None`。理由见模块头（design §3.1 承重）。

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let args: Args = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidInput(format!("参数不合法：{e}")))?;

        let image = match validate(&self.workspace, &args.path) {
            Ok(image) => image,
            Err(message) => {
                return Ok(ToolResult::text(message, true));
            }
        };

        // ① 探测（启动期一次纯路径扫描，不 fork）。链空 ⇒ 明确说「一个后端都没有」。
        let candidates = self.engine.candidates();
        if candidates.is_empty() {
            return Ok(ToolResult::text(
                format!(
                    "ocr: PATH 上没找到任何 OCR 后端 —— 无法读取 {}。{}",
                    image.display(),
                    OcrEngine::install_hint()
                ),
                true,
            ));
        }

        // ② 逐候选 spawn，成功即停。失败原因逐个累积：只报最后一个会让「Vision 挂了 + tesseract 没装」退化。
        let (kind, bounded) = match self
            .run_candidates(&candidates, &image, &args, ctx.boundary)
            .await?
        {
            CandidateRun::Found(kind, bounded) => (kind, bounded),
            CandidateRun::AllFailed(failures) => {
                return Ok(ToolResult::text(
                    format!(
                        "ocr: 所有 OCR 后端在 {} 上都失败了。{}",
                        image.display(),
                        failures.join(" | ")
                    ),
                    true,
                ));
            }
        };

        // ③ 解析 + 过滤（纯函数）；空结果的成因靠 stdout 是否有输出 + `FilterStats` + stderr 区分。
        let parsed = tsv::parse_tsv(&crate::decode::decode_output(&bounded.stdout));
        let (lines, stats) = tsv::filter(parsed);
        let stderr = crate::decode::decode_output(&bounded.stderr);
        // 「语言包缺失」是**惰性发现**、不进进程状态（§7）：每次调用都重新扫 stderr。
        let lang_missing = stderr.contains("Failed loading language");
        // 插话打断时 stdout 可能还没写 ⇒ 不得判静默失败（否则会谎报「引擎故障」）。
        let silent_failure =
            bounded.stop != Stop::Steered && is_silent_failure(kind, &bounded.stdout);

        // ④ 渲染。头行的 `lang=` 走 `header_lang`：Vision 下回显入参会因果倒置。
        let (width, height) = image_dims(&image);
        let name = image
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| image.display().to_string());
        let word_boxes = args.word_boxes;
        let granularity = if word_boxes {
            Granularity::Word
        } else {
            Granularity::Line
        };
        // `FilterStats::kept` 把词级与行级一起计数，而 `lines=` 必须是本粒度实际渲染的行数，故重数一遍。
        let rendered_rows = visible_rows(&lines, granularity);
        let header = Header {
            name: &name,
            width,
            height,
            via: kind.as_str(),
            lang: OcrEngine::header_lang(kind, &args.lang),
            lines: rendered_rows,
            filtered: stats.filtered,
            degraded: lang_missing.then_some(DEGRADED_LANG_MISSING),
        };
        let rendered = tsv::render_at(&header, &lines, granularity);

        // ⑤ 用量控制：`word_boxes` 恒落盘；静默失败时整份替换渲染结果，否则头行会被读成「引擎跑通了，只是没字」。
        let content = finalize(
            &rendered,
            silent_failure,
            word_boxes,
            rendered_rows,
            &stats,
            lang_missing,
            &name,
            stderr.as_bytes(),
            &image,
            &args.lang,
            kind,
        );
        let mut content = content;
        if bounded.stop == Stop::Steered {
            ys_tool::append_notices(
                &mut content,
                &["被插话打断（未试其它 OCR 后端）".to_owned()],
            );
        }
        Ok(ToolResult::text(content, silent_failure))
    }
}

/// 候选链的结果：成功即停并带上后端与结果，否则交出全部失败原因。
enum CandidateRun {
    Found(Kind, Bounded),
    AllFailed(Vec<String>),
}

impl OcrTool {
    /// 逐候选 spawn 并收集失败原因；任一候选成功即停。
    async fn run_candidates(
        &self,
        candidates: &[Kind],
        image: &Path,
        args: &Args,
        boundary: Option<&dyn ys_protocol::BoundarySource>,
    ) -> Result<CandidateRun, ToolError> {
        let mut failures: Vec<String> = Vec::new();
        for &kind in candidates {
            let Some(prog) = self.engine.prog(kind) else {
                continue;
            };
            let argv = self.engine.argv(kind, image, &args.lang);
            let bounded = run_bounded(
                &prog,
                &argv,
                &self.workspace,
                crate::search::BYTE_CAP,
                crate::search::DEADLINE,
                boundary,
                // 沙箱由装配处注入（启动期那一份）；默认 `unsandboxed` 只用于单测。
                &self.exec,
            )
            .await?;

            // 插话打断：**立即终止候选链**（不再试下一个后端）——否则插话后还要再等 60s。
            if bounded.stop == Stop::Steered {
                return Ok(CandidateRun::Found(kind, bounded));
            }

            match attempt_error(&bounded, kind, &prog) {
                Some(reason) => failures.push(reason),
                None => return Ok(CandidateRun::Found(kind, bounded)),
            }
        }
        Ok(CandidateRun::AllFailed(failures))
    }
}

/// 渲染结果 → 正文：静默失败整份替换，否则按需落盘 + 头截断 + notices。
#[allow(clippy::too_many_arguments)]
fn finalize(
    rendered: &str,
    silent_failure: bool,
    word_boxes: bool,
    rendered_rows: usize,
    stats: &FilterStats,
    lang_missing: bool,
    name: &str,
    stderr: &[u8],
    image: &Path,
    lang: &str,
    kind: Kind,
) -> String {
    if silent_failure {
        return silent_failure_message(name, stderr, lang_missing);
    }
    let mut notices = empty_result_notices(rendered_rows, stats, lang_missing);
    let mut content = match spill_if_needed(rendered, word_boxes, image, lang, kind, &mut notices) {
        Some(path) => {
            let shown = head(rendered, MAX_LINES, MAX_BYTES);
            let mut content = if word_boxes {
                format!(
                    "{} 个词的词级坐标已写入 {}\n\n{}",
                    rendered_rows,
                    path.display(),
                    shown.content
                )
            } else {
                format!("已写入 {}\n\n{}", path.display(), shown.content)
            };
            record_truncation(&mut content, &shown, &mut notices, rendered.len());
            content
        }
        None => rendered.to_string(),
    };
    ys_tool::append_notices(&mut content, &notices);
    content
}

/// `degraded=` 的原因之一（design §1 头行）。
const DEGRADED_LANG_MISSING: &str = "lang-missing";

/// 单次尝试是否算失败：`None` ⇒ 采用本后端；`stop != Eof` 是我们杀的（超限/中止/超时），一律算失败且要说清哪种。
fn attempt_error(bounded: &Bounded, kind: Kind, prog: &Path) -> Option<String> {
    let label = kind.as_str();
    match bounded.stop {
        Stop::TimedOut => Some(format!(
            "{label} 在 {}s 后超时",
            crate::search::DEADLINE.as_secs()
        )),
        Stop::Aborted => Some(format!("{label} 被中止")),
        Stop::Steered => Some(format!("{label} 被插话打断")),
        Stop::Cap => Some(format!(
            "{label} 产出的 TSV 超过 {} KiB",
            crate::search::BYTE_CAP.div_ceil(1024)
        )),
        Stop::Eof if bounded.code == Some(0) => None,
        Stop::Eof => {
            let code = match bounded.code {
                Some(code) => format!("退出码 {code}"),
                None => "被信号杀死".to_owned(),
            };
            let detail = summarize_stderr(&bounded.stderr);
            Some(if detail.is_empty() {
                format!("{label} ({}) 失败：{code}", prog.display())
            } else {
                format!("{label} ({}) 失败：{code}：{detail}", prog.display())
            })
        }
    }
}

/// stderr 的**单行**摘要（压空白 + 截断）—— 多行原文会把错误正文撑成一页。
fn summarize_stderr(stderr: &[u8]) -> String {
    let flattened = crate::decode::decode_output_borrowed(stderr)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flattened.chars().count() <= FAILURE_DETAIL_CHARS {
        return flattened;
    }
    let head: String = flattened.chars().take(FAILURE_DETAIL_CHARS).collect();
    format!("{head}…")
}

/// 某粒度实际可见的行数（与 [`tsv::render_at`] 的挑选规则一致）。
fn visible_rows(lines: &[tsv::OcrLine], granularity: Granularity) -> usize {
    lines
        .iter()
        .filter(|line| match granularity {
            Granularity::Line => line.word_no.is_none(),
            Granularity::Word => line.word_no.is_some(),
        })
        .count()
}

/// 静默失败判据（只对 Tesseract 成立）：`exit 0` 但 stdout 没有非空白字节；提成纯函数以便脱离平台候选链测试。
fn is_silent_failure(kind: Kind, stdout: &[u8]) -> bool {
    matches!(kind, Kind::Tesseract) && !stdout.iter().any(|byte| !byte.is_ascii_whitespace())
}

/// 静默失败的文案：成因必须钉在引擎上并交出 stderr，不得说「图中没字」（模型会据此放弃重试）。
fn silent_failure_message(name: &str, stderr: &[u8], lang_missing: bool) -> String {
    let detail = summarize_stderr(stderr);
    let mut message = format!(
        "ocr: OCR 引擎对 {name} 没有任何输出 —— 它成功退出了但 stdout 一个字节都没写，\
         所以文字没读出来（这是引擎故障，不是图片里没有文字）"
    );
    if !detail.is_empty() {
        message.push_str(&format!(": {detail}"));
    }
    if lang_missing {
        message.push_str(&format!(". {}", OcrEngine::install_hint()));
    }
    message
}

/// 空结果三分的 notice（**不可合并**）：三种成因在头行上的读数不同，合并会让模型对第一种反复重试。
fn empty_result_notices(
    rendered_rows: usize,
    stats: &FilterStats,
    lang_missing: bool,
) -> Vec<String> {
    let mut notices = Vec::new();
    if rendered_rows == 0 {
        if stats.filtered == 0 {
            notices.push(
                "图中未检出文字（也没有任何行被过滤 —— 图片里确实没有可读的文字）".to_owned(),
            );
        } else {
            notices.push(format!(
                "未检出文字：{} 条候选行都因太窄（宽 < 6 px，即笔画与引号）被丢弃 —— \
                 用 word_boxes=true 重试可以看到它们",
                stats.filtered
            ));
        }
    }
    if lang_missing {
        notices.push(format!(
            "引擎报了 'Failed loading language' —— 语言包大概没装，所以文字是用已装的语言包 \
             识别的。{}",
            OcrEngine::install_hint()
        ));
    }
    notices
}

/// 落盘判定 + 半文件防护：顺序承重 —— 写入的永远是 [`rendered`] 全量，截断只发生在其后的回显上。
fn spill_if_needed(
    rendered: &str,
    word_boxes: bool,
    image: &Path,
    lang: &str,
    kind: Kind,
    notices: &mut Vec<String>,
) -> Option<PathBuf> {
    if !word_boxes && rendered.len() <= SOFT_RESULT_BYTES {
        return None;
    }

    let stem = image
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".to_owned());
    let ocr_dir = Spill::dir();
    match Spill::write(&ocr_dir, &stem, image, lang, kind, word_boxes, rendered) {
        Ok(path) => {
            notices.push(TEMP_FILE_WARNING.to_owned());
            Some(path)
        }
        Err(e) => {
            // 落盘失败不能吞成成功：此时回显就是**唯一**的一份产物，必须让截断可见。
            notices.push(format!(
                "无法把完整结果写入 {}：{e}",
                ocr_dir.display()
            ));
            None
        }
    }
}

/// 把「被截断」这件事说清楚：文件是全量、回显只到硬闸门（§4.3）。
fn record_truncation(
    content: &mut String,
    shown: &Truncation,
    notices: &mut Vec<String>,
    total_bytes: usize,
) {
    if shown.hit.is_none() {
        return;
    }
    content.push_str(&format!(
        "\n[已截断：只显示第 1-{} 行，共 {} 行。上面的文件是完整内容。]",
        shown.shown_lines, shown.total_lines
    ));
    notices.push(ys_tool::size_notice(total_bytes, None));
}

/// 读图像头得出 `(W, H)`（只读文件头、不解码像素）；任何不认识/读不到的形态返回 `(0, 0)`。
fn image_dims(image: &Path) -> (u32, u32) {
    use std::io::Read;

    let Ok(mut file) = std::fs::File::open(image) else {
        return (0, 0);
    };
    let mut head = vec![0u8; DIM_HEAD_BYTES];
    let Ok(read) = file.read(&mut head) else {
        return (0, 0);
    };
    head.truncate(read);
    dims_from_header(&head).unwrap_or((0, 0))
}

/// [`image_dims`] 的纯函数内核：前缀字节 → `(W, H)`。
fn dims_from_header(head: &[u8]) -> Option<(u32, u32)> {
    if let Some(rest) = head.strip_prefix(b"\x89PNG\r\n\x1a\n") {
        // IHDR 恒是第一个 chunk：4 字节长度 + "IHDR" + 宽高各 4 字节大端。
        let body = rest.get(4..)?;
        if body.get(..4)? != b"IHDR" {
            return None;
        }
        let w = u32::from_be_bytes(body.get(4..8)?.try_into().ok()?);
        let h = u32::from_be_bytes(body.get(8..12)?.try_into().ok()?);
        return Some((w, h));
    }
    if let Some(rest) = head
        .strip_prefix(b"GIF87a")
        .or_else(|| head.strip_prefix(b"GIF89a"))
    {
        // 逻辑屏幕宽高是小端 u16（GIF 没有 32 位尺寸）。
        let w = u16::from_le_bytes(rest.get(..2)?.try_into().ok()?);
        let h = u16::from_le_bytes(rest.get(2..4)?.try_into().ok()?);
        return Some((u32::from(w), u32::from(h)));
    }
    if let Some(rest) = head.strip_prefix(b"BM") {
        // BITMAPINFOHEADER：宽高是有符号 32 位小端，高度为负表示自上而下。
        let w = i32::from_le_bytes(rest.get(18..22)?.try_into().ok()?);
        let h = i32::from_le_bytes(rest.get(22..26)?.try_into().ok()?);
        return Some((w.unsigned_abs(), h.unsigned_abs()));
    }
    if head.get(..4) == Some(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return webp_dims(head.get(12..)?);
    }
    if let Some(rest) = head.strip_prefix(b"II\x2a\x00") {
        return tiff_dims(rest, true);
    }
    if let Some(rest) = head.strip_prefix(b"MM\x00\x2a") {
        return tiff_dims(rest, false);
    }
    jpeg_dims(head)
}

/// WebP 三种容器：`VP8 `（有损）/ `VP8L`（无损）/ `VP8X`（扩展），宽高都在各自头里。
fn webp_dims(rest: &[u8]) -> Option<(u32, u32)> {
    match rest.get(..4)? {
        b"VP8 " => {
            let frame = rest.get(8..)?;
            // 关键帧起始码 9d 01 2a 之后紧跟 14 位宽、14 位高（小端，各含 2 位缩放）。
            if frame.get(3..6)? != [0x9d, 0x01, 0x2a] {
                return None;
            }
            let w = u16::from_le_bytes(frame.get(6..8)?.try_into().ok()?) & 0x3fff;
            let h = u16::from_le_bytes(frame.get(8..10)?.try_into().ok()?) & 0x3fff;
            Some((u32::from(w), u32::from(h)))
        }
        b"VP8L" => {
            // 签名 0x2f 之后 28 位：宽-1 与高-1 各 14 位。
            let bits = u32::from_le_bytes(rest.get(9..13)?.try_into().ok()?);
            if rest.get(8) != Some(&0x2f) {
                return None;
            }
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        // `VP8X`：24 位标志 + 24 位画布宽-1 + 24 位画布高-1。
        b"VP8X" => {
            let canvas = rest.get(12..18)?;
            let w = u32::from(canvas[0]) | u32::from(canvas[1]) << 8 | u32::from(canvas[2]) << 16;
            let h = u32::from(canvas[3]) | u32::from(canvas[4]) << 8 | u32::from(canvas[5]) << 16;
            Some((w + 1, h + 1))
        }
        _ => None,
    }
}

/// TIFF：IFD0 里 tag 256 / 257 是宽高（`little` 决定字节序）。
fn tiff_dims(rest: &[u8], little: bool) -> Option<(u32, u32)> {
    let read16 = |b: &[u8]| -> Option<u16> {
        let arr: [u8; 2] = b.get(..2)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(arr)
        } else {
            u16::from_be_bytes(arr)
        })
    };
    let read32 = |b: &[u8]| -> Option<u32> {
        let arr: [u8; 4] = b.get(..4)?.try_into().ok()?;
        Some(if little {
            u32::from_le_bytes(arr)
        } else {
            u32::from_be_bytes(arr)
        })
    };

    let ifd = usize::try_from(read32(rest)?).ok()?;
    let ifd = rest.get(ifd..)?;
    let count = usize::from(read16(ifd)?);
    let mut dims = (None, None);
    for i in 0..count {
        let entry = ifd.get(2 + i * 12..)?;
        let tag = read16(entry)?;
        let kind = read16(&entry[2..])?;
        // 只有 SHORT(3) / LONG(4) 的尺寸是内联在值字段里的标量，其余形态一律不猜。
        let value = match kind {
            3 => read16(&entry[8..]).map(u32::from),
            4 => read32(&entry[8..]),
            _ => None,
        };
        match tag {
            256 => dims.0 = value,
            257 => dims.1 = value,
            _ => {}
        }
    }
    Some((dims.0?, dims.1?))
}

/// JPEG：逐个段走到 `SOFn`（`0xC0`–`0xCF`，跳过 `C4`/`C8`/`CC`），高宽是其后 5 字节的 2+2。
fn jpeg_dims(head: &[u8]) -> Option<(u32, u32)> {
    if head.get(..2)? != [0xff, 0xd8] {
        return None;
    }
    let mut i = 2;
    while i + 3 < head.len() {
        if head[i] != 0xff {
            return None;
        }
        let marker = head[i + 1];
        // 填充字节（连续 0xff）与无载荷的独立段都要跳过，否则长度解析会错位。
        if marker == 0xff {
            i += 1;
            continue;
        }
        if marker == 0xd8 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            i += 2;
            continue;
        }
        let len = usize::from(u16::from_be_bytes(head.get(i + 2..i + 4)?.try_into().ok()?));
        let is_sof = (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc);
        if is_sof {
            let seg = head.get(i + 4..)?;
            let h = u16::from_be_bytes(seg.get(1..3)?.try_into().ok()?);
            let w = u16::from_be_bytes(seg.get(3..5)?.try_into().ok()?);
            return Some((u32::from(w), u32::from(h)));
        }
        if len < 2 {
            return None;
        }
        i += 2 + len;
    }
    None
}

/// 校验 `path` 并返回生效路径（相对路径按 `workspace` 解析）：空/不存在/不是常规文件三态的文案必须说清是哪种并回显路径。
fn validate(workspace: &Path, raw: &Path) -> Result<PathBuf, String> {
    if raw.as_os_str().is_empty() {
        return Err(
            "ocr: 'path' 是空的 —— 请传入图片文件的路径，例如 ocr(path=\"shot.png\")"
                .to_owned(),
        );
    }

    let image = workspace.join(raw);
    // `metadata` 跟随符号链接 ⇒ 指向目录的链接也归入「不是常规文件」，与用户直觉一致。
    let meta = match std::fs::metadata(&image) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("ocr: 找不到图片：{}", image.display()));
        }
        Err(e) => {
            return Err(format!("ocr: 无法访问 {}：{e}", image.display()));
        }
    };
    if !meta.is_file() {
        return Err(format!(
            "ocr: 不是常规文件：{}（目录、FIFO 和设备都不能当图片读 —— \
             请传入目录里的图片文件）",
            image.display()
        ));
    }

    Ok(image)
}

/// 这些用例靠 POSIX shell（`sh` / `fake_bin` 脚本）造夹具，故只在 unix 上编译。
#[cfg(test)]
mod tests {
    #![cfg(unix)]

    use super::*;

    /// 一次性临时目录（名字含 `pid` + 进程内原子序号 ⇒ 并行安全）。
    fn dir(tag: &str) -> PathBuf {
        let dir = crate::test_support::test_dir(&format!("ocr_tool_{tag}"));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn tool(dir: &Path) -> OcrTool {
        OcrTool::new().with_workspace(dir.to_path_buf())
    }

    async fn run(tool: &OcrTool, input: Value) -> ToolResult {
        tool.call(input, crate::test_support::ctx())
            .await
            .expect("校验失败走 error 结果，不抛 Err")
    }

    /// 必填字段名是 `path`，**不是** `image`（design §1 的旧名残留会静默漂移契约）。
    #[test]
    fn schema_requires_path_and_does_not_mention_image() {
        let spec = OcrTool::new().spec();
        assert_eq!(spec.name, "ocr");

        let required = spec.parameters["required"]
            .as_array()
            .expect("schema 必须有 required 数组");
        assert_eq!(required.len(), 1, "只有 `path` 必填，其余两个有缺省值");
        assert_eq!(required[0].as_str(), Some("path"));

        let props = spec.parameters["properties"]
            .as_object()
            .expect("schema 必须有 properties");
        for key in ["path", "lang", "word_boxes"] {
            assert!(props.contains_key(key), "schema 缺字段 `{key}`");
        }
        assert_eq!(props.len(), 3, "参数面只有 3 个字段（design §1）");
        assert!(
            !props.contains_key("image"),
            "必填字段名是 `path`，不是 `image`"
        );
    }

    /// 缺 `path` ⇒ 解析失败（`path` 无默认值，`required` 在解析层同样成立）。
    #[tokio::test]
    async fn missing_path_fails_to_parse() {
        let dir = dir("missing_path");
        let err = tool(&dir)
            .call(json!({ "lang": "eng" }), crate::test_support::ctx())
            .await
            .expect_err("缺 path 应解析失败");
        assert!(
            matches!(err, ToolError::InvalidInput(_)),
            "应为 InvalidInput，实际 {err:?}"
        );
        assert!(
            err.to_string().contains("path"),
            "文案要点名缺的字段：{err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空串 `path` ⇒ error 结果（不是 panic，也不是 `Err`），文案说明是哪一种情况。
    #[tokio::test]
    async fn empty_path_is_an_error_result() {
        let dir = dir("empty_path");
        let result = run(&tool(&dir), json!({ "path": "" })).await;
        assert!(result.is_error, "空 path 应是 error 结果：{result:?}");
        assert!(
            result.content.contains("'path' 是空的"),
            "文案要说出「为空」：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 文件不存在 ⇒ error 结果，且**回显该路径**（模型据此判断是路径写错）。
    #[tokio::test]
    async fn nonexistent_path_is_an_error_result_echoing_the_path() {
        let dir = dir("not_found");
        let missing = dir.join("shot.png");
        let result = run(&tool(&dir), json!({ "path": "shot.png" })).await;

        assert!(result.is_error, "不存在的文件应是 error 结果");
        assert!(
            result.content.contains(&missing.display().to_string()),
            "文案必须回显生效路径 {}：{}",
            missing.display(),
            result.content
        );
        assert!(
            result.content.contains("找不到图片"),
            "文案要说出「不存在」：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 目录 ⇒ error 结果（`is_file()` 为假），文案与「不存在」区分开。
    #[tokio::test]
    async fn directory_is_rejected_as_not_a_regular_file() {
        let dir = dir("is_dir");
        let result = run(&tool(&dir), json!({ "path": "." })).await;

        assert!(result.is_error, "目录应是 error 结果");
        assert!(
            result.content.contains("不是常规文件"),
            "文案要说出「不是常规文件」：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `lang` 的缺省值是 `chi_sim+eng`（design §2.4），且 `Default` 是唯一真值。
    #[test]
    fn default_lang_is_chi_sim_plus_eng() {
        assert_eq!(Args::default().lang, DEFAULT_LANG);
        assert_eq!(DEFAULT_LANG, "chi_sim+eng");
        assert!(!Args::default().word_boxes);
    }

    /// 只读输入 + 幂等落盘 ⇒ 批内可并发（design §7）。
    #[test]
    fn is_concurrency_safe() {
        assert!(OcrTool::new().is_concurrency_safe());
    }

    /// **承重**：不实现 `timeout()` ⇒ 外层回落到 `bash_timeout`（300s），内层 60s 严格早于外层才能走「杀进程组」。
    #[test]
    fn timeout_is_not_declared() {
        assert!(
            OcrTool::new().timeout().is_none(),
            "OcrTool 必须不声明 timeout（见模块头 / design §3.1）"
        );
    }

    // ---------------------------------------------------------------------

    /// 一张只读头就够的假 PNG（签名 + IHDR）；尾随 `noise` 让同一次运行内的内容哈希各不相同。
    fn write_png(dir: &Path, name: &str, w: u32, h: u32, noise: &str) -> PathBuf {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&w.to_be_bytes());
        bytes.extend_from_slice(&h.to_be_bytes());
        bytes.extend_from_slice(noise.as_bytes());
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("写假 PNG");
        path
    }

    /// 在 `bin` 目录造假 `tesseract`，并把该目录当作**唯一**的 `PATH` 注入探测结果。
    fn tool_with_fake_engine(dir: &Path, script_body: &str) -> OcrTool {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).expect("建假 bin 目录");
        crate::test_support::fake_bin(&bin, "tesseract", script_body);
        OcrTool::new()
            .with_workspace(dir.to_path_buf())
            .with_engine(OcrEngine::detect_from(&bin.to_string_lossy()))
    }

    /// 两行 TSV（行级 + 各自一个词）—— 与 `tsv.rs` 的 golden fixture 同数值。
    fn two_line_tsv() -> String {
        [
            "4\t1\t1\t1\t1\t1\t62\t49\t890\t28\t96\t第三章 配置文件说明",
            "5\t1\t1\t1\t1\t1\t62\t49\t890\t28\t96\t第三章",
            "4\t1\t1\t1\t2\t1\t61\t116\t906\t26\t91\t应用程序启动时会依次读取以下三个位置的配置文件，",
            "5\t1\t1\t1\t2\t1\t61\t116\t906\t26\t91\t应用程序启动时会依次读取以下三个位置的配置文件，",
        ]
        .join("\n")
    }

    /// 把任意 TSV 固定输出的假引擎脚本。
    fn echoing_tsv(tsv: &str) -> String {
        format!("cat <<'YUSHAN_TSV_EOF'\n{tsv}\nYUSHAN_TSV_EOF\n")
    }

    /// 正常路径：假引擎吐 2 行 TSV ⇒ 头行正确、两行行级记录、`is_error == false`；`WxH` 来自 PNG 文件头。
    #[tokio::test]
    async fn pipeline_renders_two_line_records_with_correct_header() {
        let dir = dir("pipeline_ok");
        write_png(&dir, "shot.png", 1200, 900, "pipeline_ok");
        let tool = tool_with_fake_engine(&dir, &echoing_tsv(&two_line_tsv()));

        let result = run(&tool, json!({ "path": "shot.png" })).await;
        assert!(!result.is_error, "成功的 OCR 不是 error：{result:?}");

        let content = &result.content;
        assert!(
            content.starts_with(
                "# shot.png 1200x900 via=tesseract lang=chi_sim+eng lines=2 filtered=0"
            ),
            "头行与 design §1 不符：{content}"
        );
        assert!(
            content.contains("\n1 (62,49,890,28) conf_min:96 第三章 配置文件说明\n"),
            "第一行记录不对：{content}"
        );
        assert!(
            content.contains(
                "\n2 (61,116,906,26) conf_min:91 应用程序启动时会依次读取以下三个位置的配置文件，\n"
            ),
            "第二行记录不对：{content}"
        );
        // 内联分支：8 KiB 内不落盘，结果里不该出现临时路径。
        assert!(!content.contains("已写入"), "小结果应内联：{content}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `word_boxes=true` ⇒ 恒落盘（即使结果很小），且落盘文件是未截断的全量。
    #[tokio::test]
    async fn word_boxes_always_spills_and_file_is_the_full_render() {
        let dir = dir("word_boxes_spill");
        let image = write_png(&dir, "shot.png", 1200, 900, "word_boxes_spill");
        let tool = tool_with_fake_engine(&dir, &echoing_tsv(&two_line_tsv()));

        let result = run(&tool, json!({ "path": "shot.png", "word_boxes": true })).await;
        assert!(!result.is_error, "word_boxes 的成功路径：{result:?}");
        assert!(
            result.content.contains("词级坐标已写入"),
            "word_boxes 必须落盘并说明：{}",
            result.content
        );

        // 期望值由**纯函数**独立算出（不复用流水线的产物），才是真正的逐字节比对。
        let parsed = tsv::parse_tsv(&two_line_tsv());
        let (lines, stats) = tsv::filter(parsed);
        let expected = tsv::render_at(
            &Header {
                name: "shot.png",
                width: 1200,
                height: 900,
                via: "tesseract",
                lang: "chi_sim+eng",
                lines: 2,
                filtered: 0,
                degraded: None,
            },
            &lines,
            Granularity::Word,
        );
        assert_eq!(stats.filtered, 0, "两行都不该被滤");

        let target = spill_path_from(&result.content);
        let written = std::fs::read_to_string(&target).expect("落盘文件应存在");
        assert_eq!(
            written, expected,
            "落盘必须是未截断的全量（且格式与内联完全一致）"
        );
        assert!(
            result.content.contains("1.1 (62,49,890,28) conf:96 第三章"),
            "词级内联形态：{}",
            result.content
        );
        assert!(
            result.content.contains("临时文件"),
            "落盘路径必须自述临时性（design §3.4）：{}",
            result.content
        );

        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = image;
    }

    /// 引擎全不可用 ⇒ error 结果，且文案含**两平台**安装命令（design §2.2 / §7）。
    #[tokio::test]
    async fn no_engine_available_is_an_error_with_install_hint() {
        let dir = dir("no_engine");
        write_png(&dir, "shot.png", 40, 40, "no_engine");
        // 空目录 ⇒ 链为空。
        let empty_bin = dir.join("empty_bin");
        std::fs::create_dir_all(&empty_bin).expect("建空 bin 目录");
        let tool = OcrTool::new()
            .with_workspace(dir.to_path_buf())
            .with_engine(OcrEngine::detect_from(&empty_bin.to_string_lossy()));

        let result = run(&tool, json!({ "path": "shot.png" })).await;
        assert!(result.is_error, "无可用后端应是 error 结果：{result:?}");
        for needle in [
            "没找到任何 OCR 后端",
            "xcode-select --install",
            "apt install tesseract-ocr",
            "brew install tesseract",
        ] {
            assert!(
                result.content.contains(needle),
                "安装提示缺 `{needle}`：{}",
                result.content
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 全部候选失败 ⇒ error 结果，且每个后端的原因都在（只报最后一个会掩盖「Vision 挂了」）。
    #[tokio::test]
    async fn all_backends_failing_reports_every_reason() {
        let dir = dir("all_fail");
        write_png(&dir, "shot.png", 40, 40, "all_fail");
        let tool = tool_with_fake_engine(
            &dir,
            "echo 'tesseract: cannot open data file /opt/lang/chi_sim.traineddata' >&2\nexit 3\n",
        );

        let result = run(&tool, json!({ "path": "shot.png" })).await;
        assert!(result.is_error, "全失败应是 error 结果：{result:?}");
        assert!(
            result.content.contains("tesseract") && result.content.contains("退出码 3"),
            "要带后端名与退出码：{}",
            result.content
        );
        assert!(
            result.content.contains("cannot open data file"),
            "要带 stderr 摘要：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空结果三分之二：`lines == 0 && filtered == 0` 且有 TSV 输出 ⇒ 成功说「图中未检出文字」。
    #[tokio::test]
    async fn empty_output_is_a_success_saying_no_text_was_detected() {
        let dir = dir("empty_output");
        write_png(&dir, "blank.png", 30, 30, "empty_output");
        let tsv = [
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext",
            "1\t1\t0\t0\t0\t0\t0\t0\t30\t30\t-1\t",
            "2\t1\t1\t0\t0\t0\t0\t0\t30\t30\t-1\t",
            "3\t1\t1\t1\t0\t0\t0\t0\t30\t30\t-1\t",
        ]
        .join("\n");
        let tool = tool_with_fake_engine(&dir, &echoing_tsv(&tsv));

        let result = run(&tool, json!({ "path": "blank.png" })).await;
        assert!(!result.is_error, "「图里没字」不是 error：{result:?}");
        assert!(
            result
                .content
                .starts_with("# blank.png 30x30 via=tesseract"),
            "头行要带 `lines=0 filtered=0`：{}",
            result.content
        );
        assert!(
            result.content.contains("图中未检出文字"),
            "要明说图中未检出文字：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空结果第四档（静默失败）：`exit 0` 但 stdout 一个字节都没有 ⇒ error，措辞把成因钉在引擎上。
    #[tokio::test]
    async fn silent_engine_with_no_output_is_an_error_not_an_empty_image() {
        let dir = dir("silent_engine");
        write_png(&dir, "shot.png", 40, 40, "silent_engine");
        let tool = tool_with_fake_engine(
            &dir,
            "echo \"read_params_file: Can't open tsv\" >&2\nexit 0\n",
        );

        let result = run(&tool, json!({ "path": "shot.png" })).await;
        assert!(
            result.is_error,
            "引擎一字节不吐是失败，不是空结果：{result:?}"
        );
        assert!(
            result.content.contains("没有任何输出"),
            "要说出「引擎没有任何输出」：{}",
            result.content
        );
        assert!(
            result
                .content
                .contains("这是引擎故障，不是图片里没有文字"),
            "要把成因钉在引擎上：{}",
            result.content
        );
        assert!(
            !result.content.contains("图中未检出文字"),
            "不得把它说成「图中没字」：{}",
            result.content
        );
        assert!(
            result.content.contains("read_params_file"),
            "要带上 stderr（唯一线索）：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只有空白的 stdout 不能绕过静默失败档 —— 判据是「没有任何非空白字节」。
    #[tokio::test]
    async fn whitespace_only_output_still_counts_as_no_output() {
        let dir = dir("blank_line_output");
        write_png(&dir, "shot.png", 40, 40, "blank_line_output");
        let tool = tool_with_fake_engine(&dir, "printf '\\n'\nexit 0\n");

        let result = run(&tool, json!({ "path": "shot.png" })).await;
        assert!(result.is_error, "只剩空行也是引擎失败：{result:?}");
        assert!(
            result.content.contains("没有任何输出")
                && !result.content.contains("图中未检出文字"),
            "措辞必须把成因钉在引擎上：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 静默失败判据只对 Tesseract 成立，与平台无关（替身：非 macOS 的候选链里没有 Vision）。
    #[test]
    fn silent_failure_is_tesseract_only() {
        // Tesseract：零字节 / 只有空白 ⇒ 静默失败（引擎没跑通）。
        for blank in [b"".as_slice(), b"\n", b" \n\t\r\n"] {
            assert!(
                is_silent_failure(Kind::Tesseract, blank),
                "Tesseract 的零字节/纯空白输出应判为静默失败：{blank:?}"
            );
        }
        // 只要有**一个**非空白字节就不算静默 —— 头行也是真输出。
        assert!(
            !is_silent_failure(Kind::Tesseract, b"level\tpage_num\n"),
            "有任何非空白字节 = 引擎吐了东西，不是静默失败"
        );
        // Vision：零字节是**正常空结果**，不得判失败。
        for blank in [b"".as_slice(), b"\n", b"  \n"] {
            assert!(
                !is_silent_failure(Kind::Vision, blank),
                "Vision 的零字节输出是正常空结果，不得判成失败：{blank:?}"
            );
        }
    }

    /// 静默失败档只对 Tesseract 成立：`vision.swift` 不吐头行，空白图本来就是零字节输出。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn zero_byte_vision_output_is_still_a_plain_empty_result() {
        let dir = dir("silent_vision");
        write_png(&dir, "blank.png", 30, 30, "silent_vision");
        // 只放 `vision`：候选链里没有 tesseract，走的必然是 Vision 档。
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).expect("建假 bin 目录");
        crate::test_support::fake_bin(&bin, "vision", "exit 0\n");
        let tool = OcrTool::new()
            .with_workspace(dir.to_path_buf())
            .with_engine(OcrEngine::detect_from(&bin.to_string_lossy()));

        let result = run(&tool, json!({ "path": "blank.png" })).await;
        assert!(
            !result.is_error,
            "Vision 的零字节输出是正常空结果：{result:?}"
        );
        assert!(
            result.content.contains("via=vision") && result.content.contains("lines=0"),
            "头行要如实报 lines=0：{}",
            result.content
        );
        assert!(
            result.content.contains("图中未检出文字"),
            "要明说图中未检出文字：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空结果三分之三：`lines == 0 && filtered > 0`（全被 `width<6` 滤掉）⇒ 成功 + 建议 `word_boxes=true`。
    #[tokio::test]
    async fn all_rows_filtered_suggests_word_boxes() {
        let dir = dir("all_filtered");
        write_png(&dir, "thin.png", 30, 30, "all_filtered");
        let tsv = [
            "4\t1\t1\t1\t1\t1\t5\t5\t3\t20\t88\t1",
            "4\t1\t1\t1\t2\t1\t5\t40\t2\t20\t80\t\"",
        ]
        .join("\n");
        let tool = tool_with_fake_engine(&dir, &echoing_tsv(&tsv));

        let result = run(&tool, json!({ "path": "thin.png" })).await;
        assert!(!result.is_error, "全被滤不是 error：{result:?}");
        assert!(
            result.content.contains("filtered=2"),
            "头行要如实计数：{}",
            result.content
        );
        assert!(
            result.content.contains("word_boxes=true"),
            "要建议用 word_boxes 复取：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 语言包缺失：stderr 含 `Failed loading language` ⇒ 成功结果 + `degraded=lang-missing`（不是 error）。
    #[tokio::test]
    async fn missing_language_pack_degrades_instead_of_failing() {
        let dir = dir("lang_missing");
        write_png(&dir, "shot.png", 100, 60, "lang_missing");
        let script = format!(
            "echo 'Failed loading language \'chi_sim\'\nTesseract could not load any languages' >&2\n{}",
            echoing_tsv(&two_line_tsv())
        );
        let tool = tool_with_fake_engine(&dir, &script);

        let result = run(&tool, json!({ "path": "shot.png" })).await;
        assert!(
            !result.is_error,
            "缺语言包是降级，不是失败（design §3.2）：{result:?}"
        );
        assert!(
            result.content.contains("degraded=lang-missing"),
            "头行要标降级：{}",
            result.content
        );
        assert!(
            result.content.contains("Failed loading language"),
            "notice 要引用引擎原话：{}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 最关键的契约：渲染结果越过 50 KiB 硬闸门 ⇒ 内联被截断而落盘是全量；数据必须越过 50 KiB 而非 8 KiB 软阈值。
    #[tokio::test]
    async fn oversized_result_truncates_inline_but_spills_everything() {
        let dir = dir("oversized");
        write_png(&dir, "long.png", 1200, 2000, "oversized_result");
        // 900 行 × ~240 字节 ≈ 210 KiB —— 越过 50 KiB 硬闸门（行数仍 < 2000），内联必定被截断。
        let script = "pad=$(printf '%0200d' 0)\ni=0\nwhile [ \"$i\" -lt 900 ]; do \
                      printf '4\\t1\\t1\\t1\\t1\\t1\\t10\\t10\\t200\\t20\\t90\\tline %s %s\\n' \"$i\" \"$pad\"; \
                      i=$((i+1)); \
                    done\n";
        let tool = tool_with_fake_engine(&dir, script);

        let result = run(&tool, json!({ "path": "long.png" })).await;
        assert!(!result.is_error, "大结果不是 error：{result:?}");

        let target = spill_path_from(&result.content);
        let written = std::fs::read_to_string(&target).expect("落盘文件应存在");
        let inline = inline_body(&result.content);

        assert!(
            written.len() > SOFT_RESULT_BYTES,
            "落盘应是全量（> 8 KiB），实际 {} 字节",
            written.len()
        );
        assert!(
            written.len() > inline.len(),
            "落盘必须大于内联：落盘 {} vs 内联 {}",
            written.len(),
            inline.len()
        );
        // `head_lines` 的字节预算不含行分隔符，故内联正文最多多出一个每行一个 `\n` 的余量（下界同样承重）。
        assert!(
            inline.len() >= MAX_BYTES && inline.len() <= MAX_BYTES + MAX_LINES,
            "内联应恰好填满硬闸门 {MAX_BYTES}（+ 行分隔符余量），实际 {} —— 太小说明截断阈值\
             不是 MAX_BYTES",
            inline.len()
        );
        assert!(
            inline.lines().count() <= MAX_LINES,
            "内联行数不得超硬闸门 {MAX_LINES}"
        );
        assert!(
            result.content.contains("上面的文件是完整内容"),
            "要说明落盘文件是全量：{}",
            result.content
        );
        // 900 行行级记录全在文件里 —— 证明写的是**未截断**的渲染结果。
        assert_eq!(written.lines().count(), 901, "头行 + 900 行记录都应落盘");

        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 渲染在 8 KiB–50 KiB 之间时内联就是全量：8 KiB 软阈值只决定是否落盘，不是截断阈值。
    #[tokio::test]
    async fn result_between_soft_and_hard_limit_spills_without_truncating_inline() {
        let dir = dir("midband");
        write_png(&dir, "mid.png", 1200, 2000, "midband_result");
        // 200 行 × ~67 字节 ≈ 13 KiB —— 稳在 [8 KiB, 50 KiB) 区间内，行数也远小于 2000。
        let script = "pad=$(printf '%030d' 0)\ni=0\nwhile [ \"$i\" -lt 200 ]; do \
                      printf '4\\t1\\t1\\t1\\t1\\t1\\t10\\t10\\t200\\t20\\t90\\tline %s %s\\n' \"$i\" \"$pad\"; \
                      i=$((i+1)); \
                    done\n";
        let tool = tool_with_fake_engine(&dir, script);

        let result = run(&tool, json!({ "path": "mid.png" })).await;
        assert!(!result.is_error, "中等结果不是 error：{result:?}");

        let target = spill_path_from(&result.content);
        let written = std::fs::read_to_string(&target).expect("落盘文件应存在");
        // 路径行与正文之间是 `\n\n`，去掉那个空隔行才能与文件内容逐字节比。
        let inline = inline_body(&result.content);
        let inline = inline.trim_start_matches('\n');

        // 前提：数据确实落在两阈值之间（否则本用例测不到那个区间，会退化成废话）。
        assert!(
            written.len() > SOFT_RESULT_BYTES && written.len() < MAX_BYTES,
            "数据应落在 [软阈值 {SOFT_RESULT_BYTES}, 硬闸门 {MAX_BYTES}) 之间，实际 {} 字节",
            written.len()
        );
        assert_eq!(
            inline.len(),
            written.len(),
            "8 KiB–50 KiB 区间内联不截断：内联 {} vs 落盘 {}",
            inline.len(),
            written.len()
        );
        assert_eq!(written.lines().count(), 201, "头行 + 200 行记录都应落盘");

        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 从结果正文里取出落盘路径（`已写入 <path>` 那一行的行尾）。
    fn spill_path_from(content: &str) -> PathBuf {
        let line = content
            .lines()
            .find(|line| line.contains("已写入 "))
            .unwrap_or_else(|| panic!("结果里应有落盘路径：{content}"));
        let start = line.find("已写入 ").expect("已确认含该子串") + "已写入 ".len();
        PathBuf::from(line[start..].trim())
    }

    /// 内联正文 = 落盘路径行之后的全部内容（截止 notice 段）：行尾 `[已截断：...]` 与 `[...]` 属元信息，不算正文。
    fn inline_body(content: &str) -> String {
        let mut seen_path = false;
        let mut body: Vec<&str> = Vec::new();
        for line in content.lines() {
            if !seen_path {
                seen_path = line.contains("已写入 ");
                continue;
            }
            let meta = (line.starts_with('[') && line.ends_with(']'))
                || (line.starts_with("[truncated: ") && line.ends_with(']'));
            if meta {
                break;
            }
            body.push(line);
        }
        body.join("\n")
    }

    /// **M11**：`ocr` 接上 `Exec` 后，写根外的图片被内核拒（不再硬传 `unsandboxed`）。
    ///
    /// 沙箱不可用时早退：这条用例验的是「内核按启动期策略裁决」，无沙箱就无物可验。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn outside_write_root_input_is_denied_by_kernel() {
        if !crate::launch::sandbox_applicable() {
            return;
        }
        let dir = dir("outside_denied");
        write_png(&dir, "shot.png", 40, 40, "outside_denied");
        // 写根外的一张图（`outside_tmpdir` 落在仓库 `./tmp/outside`，不在沙箱目录内）。
        let outside = crate::test_support::outside_tmpdir("ocr_outside");
        std::fs::copy(dir.join("shot.png"), &outside).expect("复制到写根外");

        let (exec, _hint) = crate::launch::Exec::detect(&dir, Some("rw"));
        if exec.sandbox().is_none() {
            let _ = std::fs::remove_file(&outside);
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        // 注入假后端，否则没装 tesseract 的 Linux 在探测阶段就早退。
        // 假脚本写 `$1`（写根外图片），让内核而非脚本决定结局。
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).expect("建假 bin 目录");
        crate::test_support::fake_bin(&bin, "tesseract", "echo blocked >> \"$1\"\n");
        let engine = OcrEngine::detect_from(&bin.to_string_lossy());
        let tool = OcrTool::new()
            .with_workspace(dir.clone())
            .with_engine(engine)
            .with_exec(exec);

        let result = run(&tool, json!({ "path": outside.to_string_lossy() })).await;
        assert!(
            result.is_error,
            "写根外输入必须失败（内核拒）：{result:?}"
        );
        assert!(
            !result.content.contains("没找到任何 OCR 后端"),
            "先被内核/后端拒，不是「没装后端」：{}",
            result.content
        );
        assert!(
            result.content.contains("tesseract") && result.content.contains("失败"),
            "必须是后端被内核拒绝后的失败，不是引擎故障：{}",
            result.content
        );

        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
