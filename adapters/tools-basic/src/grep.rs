//! `grep` 在文件内容里搜模式：`rg --json` 优先，否则降级 POSIX `grep -r`；两条后端都不许静默给错答案。

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use ys_core::ToolResult;
use ys_tool::{Tool, ToolContext, ToolError, ToolSpec, append_notices};

use crate::exec::{Bounded, SearchBackends, Stop, run_bounded};
use crate::launch::Exec;
use crate::search::{BYTE_CAP, DEADLINE, EXCLUDED_DIRS, relativize};
use crate::workspace_path::{absolute_notice, attach_notice};

/// 一次调用返回的命中**条数**上限（与 `byte_cap` / `head` 是三个不同单位的上限）。
const DEFAULT_LIMIT: usize = 100;

/// 命中行上下文的行数（`rg --context` / `grep -C`）。
const DEFAULT_CONTEXT: usize = 0;

/// `grep` 专用字节预算（比通用 `ys_tool::MAX_BYTES` 更紧）；超预算即截断，notice 必带可执行的收窄指引。
const GREP_MAX_RESULT_BYTES: usize = 16 * 1024;

/// `context` 参数上限：`context=N` 把每条命中扩成 `2N+1` 行，是输出爆炸的主因之一，故设硬上限。
const MAX_CONTEXT: usize = 5;

pub struct GrepTool {
    workspace: PathBuf,
    /// **注入**的探测结果（不在工具内部调 `detect()` 读进程 env，否则降级路径无法确定性测试）。
    backends: SearchBackends,
    /// 执行器（`unsandboxed` 默认 = 直通路径）；沙箱探测结果由装配处经 [`GrepTool::with_exec`] 注入。
    exec: Exec,
}

impl GrepTool {
    pub fn new(workspace: PathBuf, backends: SearchBackends) -> Self {
        Self {
            workspace,
            backends,
            exec: Exec::unsandboxed(),
        }
    }

    /// 注入执行器 —— 沙箱可用时每条搜索命令走沙箱，否则与默认的直通路径等价。
    pub fn with_exec(mut self, exec: Exec) -> Self {
        self.exec = exec;
        self
    }

    /// 工具描述里的后端句（「遵不遵守 `.gitignore`」「支不支持 context」取决于当下探测到的后端）。
    fn backend_note(&self) -> &'static str {
        if self.backends.rg.is_some() {
            "有 ripgrep（rg）时遵从 .gitignore"
        } else if self.backends.findstr.is_some() {
            "Windows 回退（findstr）不遵从 .gitignore，且不支持 context 与真正则"
        } else {
            "POSIX 回退（grep -r）不遵从"
        }
    }
}

/// 一条 `begin`/`end`/`summary` 之外的事件。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Match,
    Context,
}

/// 子进程 stdout 的**格式**（决定怎么解析），与「是哪个程序」分开；`findstr` 与 POSIX `grep` 同形，故共用 [`Format::GrepLine`]。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    /// `rg --json` 的 JSON Lines。
    RgJson,
    /// `path:line:text`（`grep` 与 `findstr`）。
    GrepLine,
    /// `findstr /S` 的 `path:line:text`（需要额处排除目录 —— 它没有 `--exclude-dir`）。
    FindstrLine,
}

struct Entry {
    kind: Kind,
    /// **已归一**（相对搜索根）的展示路径。
    path: String,
    line: u64,
    text: String,
}

#[async_trait::async_trait]
impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        // 描述里的上限必须由实现常量插值，否则模型会按错误预算规划取数。
        let description = format!(
            "在文件内容里搜索模式。返回匹配行及其文件路径与行号。\
             {}。\
             它跳过 .git、target、node_modules 与 .venv 等目录。\
             含 '/' 的 `glob`（如 'src/*.rs'）在有 rg 时能在任意深度匹配。\
             无 rg 的后端不接受这种 glob，在那里用 '*.rs' 这种 basename 形式。\
             最多返回 `limit` 处匹配（默认 100）。长行截到 500 字符。\
             输出上限 {} 行 / {} KiB。",
            self.backend_note(),
            ys_tool::MAX_LINES,
            GREP_MAX_RESULT_BYTES / 1024,
        );
        ToolSpec::new(
            "grep",
            description,
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "搜索模式（正则或字面串）" },
                    "path": { "type": "string", "description": "单个目录或文件作为搜索目标（默认是 workspace 根）。相对路径相对 workspace 根解析。有多个目标时用 `paths`，不要用 bash 串接 grep。" },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "一次调用搜多个目录/文件（如 [\"crates/a\", \"docs\"]）。相对路径相对 workspace 根解析。优先于 `path`。比你通过 bash 拼 `grep a && grep b` 更好。"
                    },
                    "glob": { "type": "string", "description": "按 glob 模式过滤文件，如 '*.ts' 或 '**/*.spec.ts'" },
                    "ignoreCase": { "type": "boolean", "description": "忽略大小写（默认 false）" },
                    "literal": { "type": "boolean", "description": "把 pattern 当字面串而不是正则（默认 false）" },
                    "context": { "type": "number", "description": "每处匹配前后显示多少行（默认 0）" },
                    "limit": { "type": "number", "description": "最多返回多少处匹配（默认 100）" }
                },
                "required": ["pattern"]
            }),
        )
    }

    /// 只读工具：同批内可与其它只读工具并发（批内每个都为 `true` 才走并行）。
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, ctx: ToolContext<'_>) -> Result<ToolResult, ToolError> {
        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("缺少 'pattern'".into()))?;
        // 多目标：`paths` 非空时优先（`path` 被它覆盖），否则模型只能串 bash 并丢掉 `.gitignore` 语义。
        let targets: Vec<String> = input
            .get("paths")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let path = input["path"].as_str().unwrap_or(".");
        let multi = targets.len() >= 2;
        // 单目标：保持既有取数（`path`，缺省 `.`）；多目标：用 `paths`。
        let search_paths: Vec<std::path::PathBuf> = if multi {
            targets.iter().map(|t| self.workspace.join(t)).collect()
        } else {
            vec![self.workspace.join(path)]
        };
        // 相对化根：多目标用 workspace（回显带目标前缀，避免同名歧义），单目标沿用该目标本身。
        let rel_root = if multi {
            self.workspace.clone()
        } else {
            search_paths[0].clone()
        };
        // 绝对路径提示：多目标时查第一条绝对路径。
        let notice_probe = if multi {
            targets.first().map(String::as_str).unwrap_or(path)
        } else {
            path
        };
        let path_notice = absolute_notice("grep", notice_probe, &self.workspace);
        let glob = input["glob"].as_str();
        let ignore_case = input["ignoreCase"].as_bool().unwrap_or(false);
        let literal = input["literal"].as_bool().unwrap_or(false);
        let requested_context =
            input["context"].as_u64().unwrap_or(DEFAULT_CONTEXT as u64) as usize;
        let context = requested_context.min(MAX_CONTEXT);
        let context_clamped = requested_context > MAX_CONTEXT;
        // `limit` 至少为 1：0 会让「已截断」判定恒真、并产出 `用 limit=0 看更多` 这类废话。
        let limit = (input["limit"].as_u64().unwrap_or(DEFAULT_LIMIT as u64) as usize).max(1);

        let (label, prog, argv, format) = match self.resolve_backend(
            pattern,
            &search_paths,
            glob,
            ignore_case,
            literal,
            context,
        ) {
            Ok(backend) => backend,
            // 后端表达不了这个 glob ⇒ 直接返回错误结果（不启动子进程）。
            Err(message) => return Ok(attach_notice(message, path_notice.as_deref())),
        };

        let bounded = run_bounded(
            &prog,
            &argv,
            &self.workspace,
            BYTE_CAP,
            DEADLINE,
            ctx.boundary,
            &self.exec,
        )
        .await?;

        let mut entries = parse(&bounded.stdout, format, &rel_root);
        if format != Format::RgJson {
            exclude_managed_worktrees(&mut entries, &search_paths, &rel_root);
        }
        // `findstr` 没有 `--exclude-dir` 的等价物（`/S` 会一直搜进 `.git` / `target`）⇒ 在解析层剔除。
        if format == Format::FindstrLine {
            exclude_dirs(&mut entries);
        }

        Ok(attach_notice(
            self.build_result(
                &bounded,
                &entries,
                limit,
                context,
                context_clamped,
                format == Format::FindstrLine && context > 0,
                label,
            ),
            path_notice.as_deref(),
        ))
    }
}

impl GrepTool {
    /// 选定后端并拼出它的 argv（`rg` → `findstr` → POSIX `grep`）。返回 `Err(结果)` 表示该后端表达不了这个 glob（已渲染成模型可见结果）—— 从 `call` 里拆出来只为把后者控制在函数长度上限内。
    #[allow(clippy::too_many_arguments)]
    fn resolve_backend(
        &self,
        pattern: &str,
        paths: &[std::path::PathBuf],
        glob: Option<&str>,
        ignore_case: bool,
        literal: bool,
        context: usize,
    ) -> Result<(&'static str, PathBuf, Vec<String>, Format), ToolResult> {
        match &self.backends.rg {
            Some(rg) => {
                // 以 `/` 开头的 glob 在 rg 里锚定 cwd（不是搜索根），无法表达「锚定搜索根」⇒ 明确报错。
                if let Some(g) = glob.filter(|g| g.starts_with('/')) {
                    return Err(ToolResult::text(
                        format!(
                            "glob '{g}' starts with '/' — ripgrep anchors such globs to the \
                             working directory, not to the search root. Drop the leading '/' \
                             (e.g. 'src/*.rs') to match at any depth under the search root."
                        ),
                        true,
                    ));
                }
                Ok((
                    "ripgrep",
                    rg.clone(),
                    rg_argv(pattern, paths, glob, ignore_case, literal, context),
                    Format::RgJson,
                ))
            }
            // 没有 rg ⇒ 先看 Windows 自带的 `findstr`（比 POSIX 候选更可能真的存在）。
            None => match &self.backends.findstr {
                Some(findstr) => {
                    // `findstr` 的文件规格只认 basename 通配（`*.rs`），带 `/` 的 glob 表达不了。
                    if let Some(g) = glob.filter(|g| g.contains('/')) {
                        return Err(ToolResult::text(
                            format!(
                                "glob '{g}' contains '/' which findstr (the Windows fallback) \
                                 cannot express — it matches basenames only. Retry with a \
                                 basename glob (e.g. '*.rs'), or install ripgrep (rg) for \
                                 path-aware globs."
                            ),
                            true,
                        ));
                    }
                    Ok((
                        "findstr",
                        findstr.clone(),
                        findstr_argv(pattern, paths, glob, ignore_case, literal),
                        Format::FindstrLine,
                    ))
                }
                None => {
                    // `grep --include=GLOB` 只按 basename 匹配，含 `/` 的 glob 会一条都不中 ⇒ 明确报错。
                    if glob.is_some_and(|g| g.contains('/')) {
                        return Err(ToolResult::text(
                            format!(
                                "glob '{g}' contains '/' which the POSIX fallback (grep --include) \
                                 cannot express — it matches basenames only. Retry with a basename \
                                 glob (e.g. '*.rs'), or install ripgrep (rg) for path-aware globs.",
                                g = glob.unwrap_or_default()
                            ),
                            true,
                        ));
                    }
                    Ok((
                        "grep",
                        PathBuf::from("grep"),
                        grep_argv(pattern, paths, glob, ignore_case, literal, context),
                        Format::GrepLine,
                    ))
                }
            },
        }
    }

    /// 退出码判定 + 渲染。**先看 `stop` 再看 `code`**（设计 §1.4）。
    #[allow(clippy::too_many_arguments)]
    fn build_result(
        &self,
        bounded: &Bounded,
        entries: &[Entry],
        limit: usize,
        context: usize,
        context_clamped: bool,
        context_unsupported: bool,
        label: &str,
    ) -> ToolResult {
        let killed_by_us = bounded.stop != Stop::Eof;

        if !killed_by_us {
            match bounded.code {
                Some(0) => {}
                // 1 = 无命中。**不是错误** —— 否则模型每次搜空都以为工具坏了。
                Some(1) => {
                    return ToolResult::text("没有匹配", false);
                }
                // ≥2 = 真出错（路径不存在、正则非法…）：stderr 前 4 KiB 是给模型看的线索。
                _ => return exit_error(label, bounded),
            }
        }

        let matches = entries.iter().filter(|e| e.kind == Kind::Match).count();

        // 退出码 0 却零 `type:"match"` = 输出格式漂移，不得当成无命中。
        if matches == 0 && !killed_by_us {
            return ToolResult::text(
                format!(
                    "{label} 退出码 0 但没产出任何可解析的匹配事件 —— 它的输出格式可能变了。\
                     拒绝谎报「无匹配」。",
                ),
                true,
            );
        }

        let (lines, limit_reached, lines_truncated, total_matches) =
            render_entries(entries, limit, context);
        // ★ 专用预算（收紧）：grep 单条结果按 `GREP_MAX_RESULT_BYTES` 截断，低于通用 `MAX_BYTES`。
        let truncated = ys_tool::head_lines(&lines, ys_tool::MAX_LINES, GREP_MAX_RESULT_BYTES);
        let rendered_bytes: usize = lines.iter().map(|l| l.len()).sum();
        // 字节/行截断发生时 `limit` 不再是瓶颈，故不得再建议加大 limit。
        let byte_truncated = truncated.hit.is_some() || bounded.stdout.len() >= BYTE_CAP;

        let mut notices: Vec<String> = Vec::new();
        if context_clamped {
            notices.push(format!(
                "context 已被限到 {MAX_CONTEXT}（你要的比这多）。用更窄的 pattern 才能看到更多上下文行"
            ));
        }
        if context_unsupported {
            // `findstr` 没有上下文行的等价选项 —— 说清楚而不是静默降级。
            notices.push(
                "当前后端是 findstr，不支持 context（上下文行）：只返回了命中行。\
                 要看上下文请用 read 工具，或装 ripgrep（rg）。"
                    .into(),
            );
        }
        if byte_truncated {
            // 合并为一条可执行的 notice；报的是渲染后行数（含 context），与 `head_lines` 口径一致。
            let cap = if truncated.hit.is_some() {
                format!("{} KiB", GREP_MAX_RESULT_BYTES / 1024)
            } else {
                format!("{} MiB", BYTE_CAP / (1024 * 1024))
            };
            notices.push(format!(
                "找到 {total_matches} 处匹配；只显示前 {} 行（输出封顶 {cap}）。\
                 调大 `limit` 不会返回更多 —— 用 `glob`、`path` 或更精确的 `pattern` 收窄。",
                truncated.shown_lines
            ));
        } else if limit_reached {
            // 仅 limit 触发时加大 limit 是**正确**建议；顺带报出总数，让模型知道还差多少。
            notices.push(format!(
                "找到 {total_matches} 处匹配；只显示 {limit} 处。用 limit={} 看更多",
                limit.saturating_mul(2)
            ));
        }
        // ★ F1：用 stdout 长度判定，不能依赖 `stop == Cap`（越限与自然退出可能撞在同一轮询窗口）。
        if bounded.stdout.len() >= BYTE_CAP {
            notices.push(format!(
                "{}MB 输出上限已达，结果可能不完整",
                BYTE_CAP / (1024 * 1024)
            ));
        }
        if truncated.hit.is_some() {
            notices.push(format!(
                "已截断 {} 行，只显示前 {}。收窄搜索（更小的 context、更精确的 pattern/path，\
                 或加一个 `glob`）才能看到剩下的",
                truncated.total_lines - truncated.shown_lines,
                truncated.shown_lines
            ));
        }
        if lines_truncated {
            notices.push(format!(
                "有些行被截到 {} 字符。用 read 工具看完整行",
                ys_tool::GREP_MAX_LINE_CHARS
            ));
        }
        // 软阈值只在未硬截断时出现（截断 notice 已带收窄指引）。
        if truncated.hit.is_none() && rendered_bytes >= ys_tool::SOFT_RESULT_BYTES {
            notices.push(ys_tool::size_notice(rendered_bytes, Some(matches)));
        }
        match bounded.stop {
            Stop::Aborted => notices.push("搜索被中止".into()),
            Stop::Steered => notices.push("搜索被插话打断".into()),
            Stop::TimedOut => notices.push(format!(
                "搜索在 {}s 后超时，结果可能不完整",
                DEADLINE.as_secs()
            )),
            Stop::Eof | Stop::Cap => {}
        }

        // 零命中时只在未被我们杀的情况下说「无命中」（被中止/超时收场时那句话是误导）。
        let mut content = truncated.content;
        if content.is_empty() && matches == 0 && !killed_by_us {
            content = "没有匹配".into();
        }
        append_notices(&mut content, &notices);

        ToolResult::text(content, false)
    }
}

/// 降级 grep 的 `--exclude` 不认含 `/` 的路径模式 ⇒ 按搜索根前缀排掉受管树。
fn exclude_managed_worktrees(
    entries: &mut Vec<Entry>,
    search_paths: &[std::path::PathBuf],
    rel_root: &std::path::Path,
) {
    let normalize = |p: &std::path::Path| {
        let root = p.to_string_lossy();
        let root = root.trim_end_matches('/');
        root.strip_suffix("/.").unwrap_or(root).to_string()
    };
    let excluded: Vec<String> = search_paths
        .iter()
        .map(|p| format!("{}/.yushan/worktree/", normalize(p)))
        .collect();
    let rel = normalize(rel_root);
    entries.retain(|e| {
        let full = if e.path.starts_with('/') {
            e.path.clone()
        } else {
            format!("{rel}/{}", e.path)
        };
        !excluded.iter().any(|prefix| full.starts_with(prefix))
    });
}

/// `findstr` 没有 `--exclude-dir`（`/S` 会一直搜进 `.git` / `target`）⇒ 按**完整路径分量**剔除（`target` 不误伤 `target_dir`）。
fn exclude_dirs(entries: &mut Vec<Entry>) {
    entries.retain(|e| {
        !e.path
            .split(['/', '\\'])
            .any(|seg| EXCLUDED_DIRS.contains(&seg))
    });
}

/// `findstr /S /N [/I] /C:"PATTERN" SPEC…`（SPEC 是 `<搜索根>\<通配或文件>`）。与 `rg_argv` 的两个差异：`/C:` 不带 `/R` 时是**字面串**匹配（故 `literal` 不传参）；没有上下文行选项（`context` 在这里被丢弃，由调用方补 notice）。
#[cfg_attr(unix, allow(dead_code))]
fn findstr_argv(
    pattern: &str,
    paths: &[std::path::PathBuf],
    glob: Option<&str>,
    ignore_case: bool,
    literal: bool,
) -> Vec<String> {
    let mut argv: Vec<String> = vec!["/S".into(), "/N".into()];
    if ignore_case {
        argv.push("/I".into());
    }
    // `literal` 为 true 时靠 `/C:` 的字面串语义，不加 `/R`；否则启用极有限的正则（`.` `*` `^` `$` `[ ]`）。
    if !literal {
        argv.push("/R".into());
    }
    argv.push(format!("/C:{pattern}"));
    for p in paths {
        let spec = findstr_spec(p, glob);
        argv.push(spec);
    }
    argv
}

/// `findstr` 的文件规格：目录拼通配，文件原样（它不接受裸目录，实测 rc=1）；先看磁盘真实类型，按扩展名猜会把 `src/v1.2` 这类带点目录当文件。
fn findstr_spec(path: &std::path::Path, glob: Option<&str>) -> String {
    let base = path.to_string_lossy().into_owned();
    // 路径不存在时（测试夹具）退回按扩展名判，此时只能接受这个近似。
    let not_a_dir = path.is_file() || (!path.exists() && path.extension().is_some());
    if not_a_dir {
        return base;
    }
    let wildcard = glob.unwrap_or("*");
    let sep = if base.ends_with(['\\', '/']) { "" } else { "\\" };
    format!("{base}{sep}{wildcard}")
}

/// 参数：`rg --json --line-number --color=never --hidden --glob=!.git/ […] -- PATTERN PATH`；`--hidden` 与 `--glob=!.git/` 必须成对，且路径参数绝不省（非 tty 下 rg 会改读 stdin，挂到 deadline）。
fn rg_argv(
    pattern: &str,
    paths: &[std::path::PathBuf],
    glob: Option<&str>,
    ignore_case: bool,
    literal: bool,
    context: usize,
) -> Vec<String> {
    let mut argv: Vec<String> = vec![
        "--json".into(),
        "--line-number".into(),
        "--color=never".into(),
        "--hidden".into(),
        "--glob=!.git/".into(),
    ];
    if ignore_case {
        argv.push("--ignore-case".into());
    }
    if literal {
        argv.push("--fixed-strings".into());
    }
    if context > 0 {
        argv.push("--context".into());
        argv.push(context.to_string());
    }
    if let Some(g) = glob {
        argv.push("--glob".into());
        argv.push(normalize_rg_glob(g));
    }
    argv.push("--".into());
    argv.push(pattern.into());
    // **多目标**：rg 原生接受多个搜索路径（`rg PATTERN d1 d2 d3`）。
    for p in paths {
        argv.push(p.to_string_lossy().into_owned());
    }
    argv
}

/// 含 `/` 的 glob 补 `**/` 前缀：不补时 rg 按原样匹配带前缀的路径，静默返回空集（无前缀的 glob 保持 basename 语义）。
fn normalize_rg_glob(glob: &str) -> String {
    if glob.contains('/') && !glob.starts_with("**/") {
        format!("**/{glob}")
    } else {
        glob.to_string()
    }
}

/// `grep -r -n -I [--exclude-dir=…] [--include=GLOB] [-i] [-F] [-C N] -- PATTERN PATH`；排除目录只作用于降级路径（rg 自带 `.gitignore`）。
fn grep_argv(
    pattern: &str,
    paths: &[std::path::PathBuf],
    glob: Option<&str>,
    ignore_case: bool,
    literal: bool,
    context: usize,
) -> Vec<String> {
    let mut argv: Vec<String> = vec!["-r".into(), "-n".into(), "-I".into()];
    for dir in EXCLUDED_DIRS {
        argv.push(format!("--exclude-dir={dir}"));
    }
    // 受管树在仓内（`.yushan/worktree/`），按 basename 排除 `worktree` 会误伤同名目录；GNU grep 的 `--exclude` 只按 basename 匹配，含 `/` 不生效 ⇒ 在解析层按搜索根过滤。
    if let Some(g) = glob {
        argv.push(format!("--include={g}"));
    }
    if ignore_case {
        argv.push("-i".into());
    }
    if literal {
        argv.push("-F".into());
    }
    if context > 0 {
        argv.push("-C".into());
        argv.push(context.to_string());
    }
    argv.push("--".into());
    argv.push(pattern.into());
    // **多目标**：GNU grep 也接受多个搜索路径（`grep -rn PATTERN d1 d2`）。
    for p in paths {
        argv.push(p.to_string_lossy().into_owned());
    }
    argv
}

/// 解析 stdout（`rg --json` 走 JSON Lines，`grep` / `findstr` 走 `path:line:text`）；只按完整行解码，字节级切分只在这里发生。
fn parse(stdout: &[u8], format: Format, search_root: &Path) -> Vec<Entry> {
    let text = crate::decode::decode_output_borrowed(stdout);
    let mut entries = Vec::new();
    for line in text.lines() {
        let entry = match format {
            Format::RgJson => parse_rg_event(line, search_root),
            // `findstr /S` 回显绝对路径（反斜杠）与 `path:line:text` 完全相同。
            Format::GrepLine | Format::FindstrLine => parse_grep_line(line, search_root),
        };
        if let Some(entry) = entry {
            entries.push(entry);
        }
    }
    entries
}

/// 一行 `rg --json` 事件 → 条目（`begin` / `end` / `summary` 返回 `None`）。
fn parse_rg_event(line: &str, search_root: &Path) -> Option<Entry> {
    let event: Value = serde_json::from_str(line).ok()?;
    let kind = match event["type"].as_str()? {
        "match" => Kind::Match,
        "context" => Kind::Context,
        _ => return None,
    };
    let data = &event["data"];
    let raw_path = data["path"]["text"].as_str()?;
    let line_number = data["line_number"].as_u64()?;
    // `lines.text` 可含多行（`-U` 多行匹配），此处只取本次事件的行。
    let text = data["lines"]["text"]
        .as_str()?
        .trim_end_matches(['\n', '\r']);
    Some(Entry {
        kind,
        path: relativize(raw_path, search_root),
        line: line_number,
        text: text.to_string(),
    })
}

/// 一行 `grep` 输出 → 条目：路径可含 `:`，故找「分隔符 + 纯数字 + 同种分隔符」且先试 `:` 命中形态（`-` 判别力弱）。
fn parse_grep_line(line: &str, search_root: &Path) -> Option<Entry> {
    let bytes = line.as_bytes();
    let candidate = |sep: u8| -> Option<(usize, usize, u64)> {
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == sep {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                // 数字串溢出 u64 只跳过该候选，不得因此放弃整行（`?` 会让扫描提前收束）。
                if j > i + 1
                    && j < bytes.len()
                    && bytes[j] == sep
                    && let Ok(number) = line[i + 1..j].parse::<u64>()
                {
                    return Some((i, j, number));
                }
            }
            i += 1;
        }
        None
    };

    let (kind, start, sep_len, number) = match candidate(b':') {
        Some((i, j, n)) => (Kind::Match, i, j, n),
        None => match candidate(b'-') {
            Some((i, j, n)) => (Kind::Context, i, j, n),
            None => return None,
        },
    };

    let path = relativize(&line[..start], search_root);
    let text = line[sep_len + 1..].to_string();
    Some(Entry {
        kind,
        path,
        line: number,
        text,
    })
}

/// 渲染输出行：`limit` 之外的命中丢弃（context 不计入 limit）；末位返回截断前的命中总数，供 notice 区分「还有命中」与「预算不够」。
fn render_entries(
    entries: &[Entry],
    limit: usize,
    context: usize,
) -> (Vec<String>, bool, bool, usize) {
    let total_matches = entries.iter().filter(|e| e.kind == Kind::Match).count();
    let limit_reached = total_matches > limit;

    let mut lines: Vec<String> = Vec::new();
    let mut lines_truncated = false;
    let mut emitted_upto = 0usize;
    let mut taken = 0usize;
    let mut i = 0usize;

    while i < entries.len() {
        if entries[i].kind != Kind::Match {
            i += 1;
            continue;
        }
        if taken >= limit {
            break;
        }

        // 前置上下文：向前收集同文件、行号连续、至多 `context` 行，且不越过已输出处。
        let mut start = i;
        while start > emitted_upto && i - start < context {
            let prev = &entries[start - 1];
            if prev.kind == Kind::Context
                && prev.path == entries[i].path
                && prev.line + 1 == entries[start].line
            {
                start -= 1;
            } else {
                break;
            }
        }

        for entry in &entries[start..i] {
            push_line(&mut lines, entry, false, &mut lines_truncated);
        }
        push_line(&mut lines, &entries[i], true, &mut lines_truncated);
        taken += 1;

        // 后置上下文：紧随命中、同文件、至多 `context` 行。
        let mut j = i + 1;
        while j < entries.len() && j - i <= context {
            let next = &entries[j];
            if next.kind != Kind::Context || next.path != entries[i].path {
                break;
            }
            push_line(&mut lines, next, false, &mut lines_truncated);
            j += 1;
        }
        emitted_upto = j;
        i = j;
    }

    (lines, limit_reached, lines_truncated, total_matches)
}

/// 一行渲染：命中 `path:line: text`，上下文 `path-line- text`；超长行按字符截，不切碎 UTF-8。
fn push_line(out: &mut Vec<String>, entry: &Entry, is_match: bool, truncated: &mut bool) {
    let (text, cut) = ys_tool::line(&entry.text, ys_tool::GREP_MAX_LINE_CHARS);
    if cut {
        *truncated = true;
    }
    let sep = if is_match { ':' } else { '-' };
    out.push(format!("{}{sep}{}{sep} {}", entry.path, entry.line, text));
}

/// 非零退码（≥2）→ 模型可见的错误结果，附 stderr 前 4 KiB。
fn exit_error(label: &str, bounded: &Bounded) -> ToolResult {
    let stderr = crate::decode::decode_output_borrowed(&bounded.stderr);
    let stderr = stderr.trim();
    let content = if stderr.is_empty() {
        match bounded.code {
            Some(code) => format!("{label} 以退出码 {code} 结束"),
            None => format!("{label} 被信号终止"),
        }
    } else {
        stderr.to_string()
    };
    ToolResult::text(content, true)
}

/// 这些用例靠 POSIX shell（`sh` / `fake_bin` 脚本）造夹具，故只在 unix 上编译。
#[cfg(test)]
mod tests {
    #![cfg(unix)]

    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use ys_protocol::{Boundary, QueueBoundarySource};

    use crate::test_support::{
        brief, ctx, ctx_with, fake_bin, guarded, rg_event_json, rg_match_jsonl, test_dir,
    };

    /// **注入假 `rg`** 的工具 —— 输出与退出码完全受控，不依赖开发机是否装了真 ripgrep。
    #[cfg(unix)]
    fn rg_tool(rg: &Path, workspace: &Path) -> GrepTool {
        GrepTool::new(
            workspace.to_path_buf(),
            SearchBackends {
                rg: Some(rg.to_path_buf()),
                fd: None,
                findstr: None,
                where_exe: None,
            },
        )
    }

    /// 描述即契约：spec 文案里的字节上限必须由 `GREP_MAX_RESULT_BYTES` 插值，否则模型低估截断概率。
    #[test]
    fn spec_byte_cap_matches_result_budget() {
        let tool = GrepTool::new(PathBuf::from("."), SearchBackends::posix_only());
        let d = tool.spec().description;
        let expected = format!("{} KiB", GREP_MAX_RESULT_BYTES / 1024);
        assert!(
            d.contains(&expected),
            "描述里的字节上限必须由 GREP_MAX_RESULT_BYTES 插值（应含 `{expected}`）；description = {d}"
        );
    }

    /// `--hidden` 与 `--glob=!.git/` 必须成对：单独 `--hidden` 会搜进 `.git/`，只排除又搜不到隐藏路径。
    #[test]
    fn rg_argv_pairs_hidden_with_git_exclusion() {
        let argv = rg_argv("pat", &[PathBuf::from(".")], None, false, false, 0);
        assert!(argv.iter().any(|a| a == "--hidden"), "argv = {argv:?}");
        assert!(
            argv.iter().any(|a| a == "--glob=!.git/"),
            "必须挡住 .git/；argv = {argv:?}"
        );

        // 用户给 `glob` 时，排除仍在、且不与用户值争参数位。
        let with_glob = rg_argv("pat", &[PathBuf::from(".")], Some("*.rs"), false, false, 0);
        assert!(with_glob.iter().any(|a| a == "--glob=!.git/"));
        assert!(with_glob.windows(2).any(|w| w == ["--glob", "*.rs"]));
    }

    /// 端到端：真 `rg` 能搜到隐藏路径，且不搜进 `.git/`（无 rg 时跳过）。
    #[cfg(unix)]
    #[tokio::test]
    async fn rg_searches_hidden_paths_but_not_dot_git() {
        let Some(rg) = SearchBackends::detect().rg else {
            return;
        };
        let dir = test_dir("grep-hidden");
        std::fs::create_dir_all(dir.join(".github/workflows")).unwrap();
        std::fs::write(dir.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
        // 造一个真的 `.git` 目录（不是 worktree 的 gitfile），否则挡不挡都看不出来。
        std::fs::create_dir_all(dir.join(".git/refs")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let tool = rg_tool(&rg, &dir);

        let hidden = call(&tool, json!({ "pattern": "name: ci" })).await;
        assert!(
            hidden.content.contains("ci.yml"),
            "隐藏路径必须可搜；content = {}",
            hidden.content
        );

        let git = call(&tool, json!({ "pattern": "refs/heads" })).await;
        assert!(
            !git.content.contains(".git/"),
            ".git/ 内的内容不得进入结果；content = {}",
            git.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 走**降级路径**（真 `grep`）的工具。
    fn posix_tool(workspace: &Path) -> GrepTool {
        GrepTool::new(workspace.to_path_buf(), SearchBackends::posix_only())
    }

    /// 调用 + **挂起护栏**（不返回 = panic，而非测试挂死）。
    async fn call(tool: &GrepTool, input: Value) -> ToolResult {
        guarded("grep::call", tool.call(input, ctx()))
            .await
            .expect("工具调用不应返回 Err（错误一律走 is_error 结果）")
    }

    /// 造一份 **>1 MiB** 的**合法** `rg --json` match JSONL，返回字节数。
    #[cfg(unix)]
    fn write_big_jsonl(path: &Path) -> usize {
        let unit = format!(
            "{}\n",
            rg_match_jsonl("big/f.txt", 1, &"padding ".repeat(8))
        );
        let mut buf = String::with_capacity(BYTE_CAP + 2 * unit.len());
        while buf.len() <= BYTE_CAP {
            buf.push_str(&unit);
        }
        std::fs::write(path, &buf).unwrap();
        buf.len()
    }

    // ── ⓪ C1：多目标（`paths`）─────────────────────────────────────────────

    /// `paths` 把多个目标一次带给 rg：argv 真带上每个目标（假 rg 用 `$*` 回填），回显相对化到 workspace。
    #[cfg(unix)]
    #[tokio::test]
    async fn multi_target_paths_reach_rg_argv_and_relativize_to_workspace() {
        let dir = test_dir("multi_target");
        let ws = dir.join("ws");
        std::fs::create_dir_all(ws.join("crates/a")).unwrap();
        std::fs::create_dir_all(ws.join("docs")).unwrap();

        // 假 rg：一行合法 `rg --json` 命中，`text` 用 `$*` 填（收到的全部参数）；路径用绝对形态。
        let abs = ws.join("crates/a/f.txt");
        let rg = fake_bin(
            &dir,
            "rg",
            &format!(
                "printf '{{\"type\":\"match\",\"data\":{{\"path\":{{\"text\":\"{}\"}},\
                 \"line_number\":7,\"lines\":{{\"text\":\"%s\"}}}}}}\\n' \"$*\"\nexit 0\n",
                abs.display()
            ),
        );

        let tool = rg_tool(&rg, &ws);
        let res = call(
            &tool,
            json!({ "pattern": "x", "paths": ["crates/a", "docs"] }),
        )
        .await;
        assert!(!res.is_error, "多目标不应报错：{}", res.content);

        // ① argv 含**两个**目标（不是只有第一个）。
        assert!(
            res.content.contains("crates/a") && res.content.contains("docs"),
            "argv 必须同时带上两个目标，实际：{}",
            res.content
        );
        // ② 相对化到 workspace ⇒ 带 `crates/a/` 前缀（单目标会被剥掉）。
        assert!(
            res.content.contains("crates/a/f.txt"),
            "多目标应相对化到 workspace（带目标前缀），实际：{}",
            res.content
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 单目标：相对化根仍是该目标本身（既有行为逐字节不变）。
    #[cfg(unix)]
    #[tokio::test]
    async fn single_target_still_relativizes_to_that_target() {
        let dir = test_dir("single_target");
        let ws = dir.join("ws");
        std::fs::create_dir_all(ws.join("crates/a")).unwrap();

        let abs = ws.join("crates/a/f.txt");
        let out = rg_match_jsonl(&abs.to_string_lossy(), 7, "hit");
        let rg = fake_bin(&dir, "rg", &format!("cat <<'EOF'\n{out}\nEOF\nexit 0\n"));

        let tool = rg_tool(&rg, &ws);
        let res = call(&tool, json!({ "pattern": "x", "path": "crates/a" })).await;
        assert!(!res.is_error, "{}", res.content);
        // 单目标：相对化根 = 该目标 ⇒ **不带** `crates/a/` 前缀。
        assert!(
            !res.content.contains("crates/a/"),
            "单目标应相对化到该目标本身（既有行为不变），实际：{}",
            res.content
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // ── ① 退出码四态（设计 §1.4）：**先看 stop，再看 code** ────────────────

    /// `Eof + 1` = 无命中，不是错误（否则模型每次搜空都会以为工具坏了）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_eof_exit_1_is_no_matches_not_error() {
        let dir = test_dir("grep_exit1");
        std::fs::create_dir_all(&dir).unwrap();
        let rg = fake_bin(&dir, "rg", "exit 1\n");

        let result = call(&rg_tool(&rg, &dir), json!({ "pattern": "needle" })).await;

        assert!(
            !result.is_error,
            "退出码 1 = 无命中，绝不是错误；实际：{}",
            brief(&result.content)
        );
        assert_eq!(result.content.trim(), "没有匹配");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// workspace 内绝对搜索路径追加相对路径事实；相对路径不追加。
    #[tokio::test]
    async fn absolute_workspace_path_adds_relative_hint() {
        let dir = test_dir("grep_absolute_hint");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let tool = posix_tool(&dir);

        let absolute = call(
            &tool,
            json!({
                "pattern": "needle",
                "path": file.to_string_lossy()
            }),
        )
        .await;
        assert!(
            absolute
                .content
                .contains("grep：这个路径就在 workspace 根内"),
            "content = {}",
            brief(&absolute.content)
        );
        assert!(absolute.content.contains("`a.txt`"));

        let relative = call(&tool, json!({ "pattern": "needle", "path": "a.txt" })).await;
        assert!(
            !relative.content.contains("这个路径就在 workspace 根内"),
            "相对路径不应触发注记；content = {}",
            brief(&relative.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Eof + ≥2` = 真出错（路径不存在 / 正则非法…）：`is_error == true` 且 stderr 原样可见。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_eof_exit_2_is_error_and_surfaces_stderr() {
        let dir = test_dir("grep_exit2");
        std::fs::create_dir_all(&dir).unwrap();
        let rg = fake_bin(
            &dir,
            "rg",
            "echo 'regex parse error: unclosed group' >&2\nexit 2\n",
        );

        let result = call(&rg_tool(&rg, &dir), json!({ "pattern": "(" })).await;

        assert!(result.is_error, "退出码 2 = 出错");
        assert!(
            result.content.contains("regex parse error: unclosed group"),
            "stderr 是给模型的唯一线索；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Eof + 0` 却零 `type:"match"` 事件 = 输出格式漂移 ⇒ 报错，不得静默当无命中。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_eof_0_without_match_events_is_format_drift_error() {
        let dir = test_dir("grep_drift");
        std::fs::create_dir_all(&dir).unwrap();
        // 合法 JSON、也是 rg 真会吐的事件类型（begin / summary），但没有一条 match。
        let body = concat!(
            "printf '%s\\n' '{\"type\":\"begin\",\"data\":{\"path\":{\"text\":\"a.rs\"}}}'\n",
            "printf '%s\\n' '{\"type\":\"summary\",\"data\":{\"stats\":{}}}'\n",
            "exit 0\n",
        );
        let rg = fake_bin(&dir, "rg", body);

        let result = call(&rg_tool(&rg, &dir), json!({ "pattern": "needle" })).await;

        assert!(
            result.is_error,
            "退出码 0 但零 match 事件 = 格式漂移，必须报错而不是「无命中」；实际：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("没产出任何可解析的匹配事件"),
            "实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `stop != Eof`（我们杀的）⇒ 忽略退出码、已渲染结果照常给且不是错误；用哨兵文件等写入落管道，避免固定睡眠导致 flaky。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_killed_by_us_ignores_code_and_keeps_results() {
        let dir = test_dir("grep_killed");
        std::fs::create_dir_all(&dir).unwrap();
        let hit = rg_match_jsonl("src/a.rs", 7, "hello");
        let wrote = dir.join("wrote.sentinel");
        let rg = fake_bin(
            &dir,
            "rg",
            &format!(
                "printf '%s\\n' '{hit}'\ntouch '{}'\nexec sleep 30\n",
                wrote.display()
            ),
        );

        let boundary = Arc::new(QueueBoundarySource::new());
        let producer = Arc::clone(&boundary);
        let wait_for = wrote.clone();
        tokio::spawn(async move {
            for _ in 0..600 {
                if wait_for.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            producer.push(Boundary::Abort);
        });

        let tool = rg_tool(&rg, &dir);
        let result = guarded(
            "grep::call(abort)",
            tool.call(json!({ "pattern": "hello" }), ctx_with(&*boundary)),
        )
        .await
        .expect("工具调用不应返回 Err");

        assert!(
            wrote.exists(),
            "前置条件：假 rg 必须先吐出命中（哨兵 {} 未出现）",
            wrote.display()
        );
        assert!(
            !result.is_error,
            "被我们自己杀掉不是错误；实际：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("src/a.rs:7: hello"),
            "已解析到的结果必须照常渲染；实际：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("搜索被中止"),
            "收场原因必须显式报出；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `stop != Eof` 且零命中 ⇒ 不拼 `没有匹配`（搜索根本没跑完，那是误导）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_aborted_run_does_not_claim_no_matches() {
        let dir = test_dir("grep_aborted");
        std::fs::create_dir_all(&dir).unwrap();
        // 不吐任何东西就挂住；`exec` 让 sh 自身变成 sleep（不留攥着管道写端的孙进程）。
        let rg = fake_bin(&dir, "rg", "exec sleep 30\n");

        let boundary = Arc::new(QueueBoundarySource::new());
        let producer = Arc::clone(&boundary);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            producer.push(Boundary::Abort);
        });

        let tool = rg_tool(&rg, &dir);
        let result = guarded(
            "grep::call(abort)",
            tool.call(json!({ "pattern": "needle" }), ctx_with(&*boundary)),
        )
        .await
        .expect("工具调用不应返回 Err");

        assert!(!result.is_error, "被我们自己杀掉不是错误");
        assert!(
            !result.content.contains("没有匹配"),
            "被中止时不得声称「无命中」；实际：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("搜索被中止"),
            "实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ② F1：上限判定看 **`stdout` 长度**，不看 `stop == Cap` ─────────────
    /// 自然退出但 stdout 已截到 `BYTE_CAP` 时仍必须报 byte_cap notice（判据是 `stdout.len()`，不看 `Stop`）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_byte_cap_notice_fires_even_when_stop_is_eof() {
        let dir = test_dir("grep_bytecap");
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.jsonl");
        let size = write_big_jsonl(&big);
        assert!(
            size > BYTE_CAP,
            "前置条件：{size} 字节 > BYTE_CAP {BYTE_CAP}"
        );

        // 假 rg：一次 `cat` 把超限输出吐完（`cat` 极快，且脚本随后自然结束）。
        let rg = fake_bin(&dir, "rg", &format!("cat '{}'\n", big.display()));

        let bounded = guarded(
            "run_bounded",
            run_bounded(
                &rg,
                &[],
                &dir,
                BYTE_CAP,
                DEADLINE,
                None,
                &Exec::unsandboxed(),
            ),
        )
        .await
        .expect("自然退出必须是 Ok");
        assert_eq!(
            bounded.stop,
            Stop::Eof,
            "越限后在同一轮询窗口内自然退出 → 先观察到的是 try_wait 的 Eof"
        );
        assert_eq!(bounded.stdout.len(), BYTE_CAP, "stdout 仍被截到上限");

        let result = call(
            &rg_tool(&rg, &dir),
            json!({ "pattern": "padding", "limit": 1_000_000u64 }),
        )
        .await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("1MB 输出上限已达"),
            "上限必须显式报出（判定依据是 stdout.len()，不是 stop == Cap）；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ③ 原生（`rg --json`）解析路径 ────────────────────────────────────

    /// 命中事件 → `path:line: text`，且路径按搜索根归一（剥掉绝对前缀）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_native_renders_match_as_path_line_text() {
        let dir = test_dir("grep_native_match");
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("src/a.rs");
        let hit = rg_match_jsonl(&abs.to_string_lossy(), 12, "let x = 1;");
        let rg = fake_bin(&dir, "rg", &format!("printf '%s\\n' '{hit}'\n"));

        let result = call(&rg_tool(&rg, &dir), json!({ "pattern": "x" })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert_eq!(
            result.content.trim(),
            "src/a.rs:12: let x = 1;",
            "路径必须相对搜索根归一（剥掉绝对前缀）；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 上下文事件按 `-C` 窗口收集，渲染用**不同的分隔符**（命中 `:`、上下文 `-`）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_native_renders_context_window_with_dash_separator() {
        let dir = test_dir("grep_native_context");
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("src/a.rs").to_string_lossy().into_owned();
        let events = [
            rg_event_json("context", &abs, 11, "before"),
            rg_event_json("match", &abs, 12, "let x = 1;"),
            rg_event_json("context", &abs, 13, "after"),
        ];
        let body: String = events
            .iter()
            .map(|e| format!("printf '%s\\n' '{e}'\n"))
            .collect();
        let rg = fake_bin(&dir, "rg", &body);

        let result = call(&rg_tool(&rg, &dir), json!({ "pattern": "x", "context": 1 })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert_eq!(
            result.content.trim(),
            "src/a.rs-11- before\nsrc/a.rs:12: let x = 1;\nsrc/a.rs-13- after",
            "上下文窗口的渲染形态（`: ` vs `- `）；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `limit` 单位是条命中，超出被丢弃且 notice 必须显式报出；仅 limit 触发时建议加大 limit 是正确的。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_native_limit_truncates_and_notices() {
        let dir = test_dir("grep_native_limit");
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("src/a.rs").to_string_lossy().into_owned();
        let body: String = (1..=3)
            .map(|i| {
                format!(
                    "printf '%s\\n' '{}'\n",
                    rg_match_jsonl(&abs, i, &format!("hit{i}"))
                )
            })
            .collect();
        let rg = fake_bin(&dir, "rg", &body);

        let result = call(&rg_tool(&rg, &dir), json!({ "pattern": "hit", "limit": 2 })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert_eq!(
            result
                .content
                .lines()
                .filter(|l| l.contains(": hit"))
                .count(),
            2,
            "只渲染 limit 条；实际：{}",
            brief(&result.content)
        );
        assert!(
            result
                .content
                .contains("找到 3 处匹配；只显示 2 处。用 limit=4 看更多"),
            "截断必须显式报出；实际：{}",
            brief(&result.content)
        );
        assert!(
            !result
                .content
                .contains("调大 `limit` 不会返回更多"),
            "仅 limit 触发时加大 limit 有效，不得说它无用；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两条 notice 并存时钉住拼接分隔符 `[a. b]`（单条 notice 的用例观测不到 `join`）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_two_notices_joined_by_dot_space() {
        let dir = test_dir("grep_two_notices");
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("src/a.rs").to_string_lossy().into_owned();
        // 长于 `GREP_MAX_LINE_CHARS`(500) 的命中行 → 触发「超长行被截」notice。
        let long = "a".repeat(ys_tool::GREP_MAX_LINE_CHARS + 100);
        let body: String = (1..=2)
            .map(|i| format!("printf '%s\\n' '{}'\n", rg_match_jsonl(&abs, i, &long)))
            .collect();
        let rg = fake_bin(&dir, "rg", &body);

        // limit=1 且有 2 条命中 → 触发 `limit` notice；两条 notice 同时出现。
        let result = call(&rg_tool(&rg, &dir), json!({ "pattern": "a", "limit": 1 })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        let tail = result
            .content
            .rsplit_once("\n\n[")
            .map(|(_, rest)| rest)
            .expect("正文后应附 `\\n\\n[… . …]`");
        assert_eq!(
            tail,
            format!(
                "找到 2 处匹配；只显示 1 处。用 limit=2 看更多. \
                 有些行被截到 {} 字符。用 read 工具看完整行]",
                ys_tool::GREP_MAX_LINE_CHARS
            ),
            "两条 notice 必须用 `. ` 连接；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 含 `/` 的 glob 必须归一为 `**/` 前缀后再交给 rg；不归一会静默空集却退出码 0。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_native_glob_with_slash_is_normalized_to_double_star() {
        let dir = test_dir("grep_native_glob");
        std::fs::create_dir_all(&dir).unwrap();
        let dump = dir.join("argv.txt");
        let hit = rg_match_jsonl("src/a.rs", 1, "hit");
        let rg = fake_bin(
            &dir,
            "rg",
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' '{hit}'\n",
                dump.display()
            ),
        );

        let result = call(
            &rg_tool(&rg, &dir),
            json!({ "pattern": "hit", "glob": "src/*.rs" }),
        )
        .await;

        let dump_text = std::fs::read_to_string(&dump).expect("假 rg 应把 argv 落到 dump");
        let args: Vec<&str> = dump_text.lines().collect();
        let gi = args
            .iter()
            .position(|a| *a == "--glob")
            .expect("glob 必须传给 rg");
        assert_eq!(
            args[gi + 1],
            "**/src/*.rs",
            "含 '/' 的 glob 必须补 `**/` 前缀；实际 argv：{args:?}"
        );
        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("src/a.rs:1: hit"),
            "归一后的 glob 应能命中，不得静默报无命中；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 以 `/` 开头的 glob：rg 会锚定 cwd 而非搜索根 ⇒ 明确报错，且在 spawn 之前就拒收。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_native_glob_starting_with_slash_is_rejected_before_spawn() {
        let dir = test_dir("grep_native_absglob");
        std::fs::create_dir_all(&dir).unwrap();
        let sentinel = dir.join("spawned.txt");
        let rg = fake_bin(&dir, "rg", &format!("touch '{}'\n", sentinel.display()));

        let result = call(
            &rg_tool(&rg, &dir),
            json!({ "pattern": "x", "glob": "/src/*.rs" }),
        )
        .await;

        assert!(result.is_error, "必须明确报错，不能静默给错答案");
        assert!(
            result.content.contains("starts with '/'"),
            "实际：{}",
            brief(&result.content)
        );
        assert!(
            !sentinel.exists(),
            "拒收必须在 spawn 之前（哨兵 {} 被创建了）",
            sentinel.display()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 真 rg 端到端：`glob=src/*.rs` 命中 `src/a.rs` 且不过匹配 `mysrc/`、`other/`（无 rg 时跳过）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_real_rg_glob_with_slash_matches_at_depth_without_overmatching() {
        let Some(rg) = SearchBackends::detect().rg else {
            eprintln!("跳过：本机 PATH 上没有 rg");
            return;
        };
        let dir = test_dir("grep_real_rg");
        for sub in ["src", "mysrc", "other"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("src/a.rs"), "NEEDLE\n").unwrap();
        std::fs::write(dir.join("mysrc/b.rs"), "NEEDLE\n").unwrap();
        std::fs::write(dir.join("other/c.rs"), "NEEDLE\n").unwrap();

        let tool = rg_tool(&rg, &dir);
        let result = call(&tool, json!({ "pattern": "NEEDLE", "glob": "src/*.rs" })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("src/a.rs"),
            "含 '/' 的 glob 必须命中搜索根之下的 src/；实际：{}",
            brief(&result.content)
        );
        assert!(
            !result.content.contains("mysrc") && !result.content.contains("other"),
            "不得过匹配；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── ④ 降级（POSIX `grep`）路径 ───────────────────────────────────────

    /// 降级路径的排除目录生效：`node_modules/` 的命中不得出现（POSIX `grep` 没有 `.gitignore`）。
    #[tokio::test]
    async fn test_grep_posix_excludes_node_modules() {
        let dir = test_dir("grep_posix_exclude");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("src/xx.txt"), "NEEDLE here\n").unwrap();
        std::fs::write(dir.join("node_modules/xx.txt"), "NEEDLE here\n").unwrap();

        let result = call(&posix_tool(&dir), json!({ "pattern": "NEEDLE" })).await;

        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("src/xx.txt"),
            "降级路径必须命中 src/；实际：{}",
            brief(&result.content)
        );
        assert!(
            !result.content.contains("node_modules"),
            "降级路径必须排除 node_modules；实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 降级路径**无命中**（`grep` 退出码 1）→ 不是错误。
    #[tokio::test]
    async fn test_grep_posix_no_match_is_not_error() {
        let dir = test_dir("grep_posix_nomatch");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/xx.txt"), "nothing here\n").unwrap();

        let result = call(&posix_tool(&dir), json!({ "pattern": "NEEDLE" })).await;

        assert!(
            !result.is_error,
            "无命中不是错误；实际：{}",
            brief(&result.content)
        );
        assert_eq!(result.content.trim(), "没有匹配");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 降级路径：`--include` 只匹配 basename，含 `/` 的 glob 会一条不中 ⇒ 必须明确报错。
    #[tokio::test]
    async fn test_grep_posix_glob_with_slash_is_rejected_not_silently_empty() {
        let dir = test_dir("grep_posix_glob");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "NEEDLE\n").unwrap();

        let result = call(
            &posix_tool(&dir),
            json!({ "pattern": "NEEDLE", "glob": "src/*.rs" }),
        )
        .await;

        assert!(
            result.is_error,
            "含 '/' 的 glob 在降级路径无法表达，必须报错；实际：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("cannot express"),
            "实际：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 结果规模：专用预算（真收窄）+ 软阈值 + context 上限 ──────────────

    /// 渲染超 `GREP_MAX_RESULT_BYTES` ⇒ 正文截到预算内，notice 报总数并带收窄指引，且不再建议加大 limit。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_truncates_to_result_budget_with_narrowing_hint() {
        let dir = test_dir("grep_budget");
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("src/a.rs").to_string_lossy().into_owned();
        let body: String = (1..=100)
            .map(|i| {
                format!(
                    "printf '%s\\n' '{}'\n",
                    rg_match_jsonl(&abs, i, &"y".repeat(300))
                )
            })
            .collect();
        let rg = fake_bin(&dir, "rg", &body);

        let result = call(&rg_tool(&rg, &dir), json!({ "pattern": "y", "limit": 100 })).await;
        assert!(!result.is_error, "{}", brief(&result.content));

        let (body_text, notices) = result.content.rsplit_once("\n\n[").expect("应带 notice 块");
        // 按 `head_lines` 的计数规则（单行成本 = len，不含换行）核对字节预算。
        let body_bytes: usize = body_text.lines().map(|l| l.len()).sum();
        assert!(
            body_bytes <= GREP_MAX_RESULT_BYTES,
            "正文必须被截到专用预算内：{body_bytes} > {GREP_MAX_RESULT_BYTES}"
        );
        assert!(
            body_text.lines().count() < 100,
            "应确实发生了截断，实际行数 {}",
            body_text.lines().count()
        );
        assert!(
            notices.contains("已截断") && notices.contains("收窄搜索"),
            "截断 notice 必须带收窄指引；实际：{notices}"
        );
        // 字节截断下加大 limit 拿不到更多：不得给出这条错误建议。
        assert!(
            !notices.contains("用 limit="),
            "字节截断时不得再建议加大 limit；实际：{notices}"
        );
        assert!(
            notices.contains("找到 100 处匹配")
                && notices.contains("调大 `limit` 不会返回更多"),
            "合并 notice 必须报出总数并说明加大 limit 无收益；实际：{notices}"
        );
        assert!(
            notices.contains("`glob`")
                && notices.contains("`path`")
                && notices.contains("`pattern`"),
            "合并 notice 必须给出可执行的收窄指引；实际：{notices}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 结果偏大但未被截断 ⇒ 软阈值 notice；小结果 ⇒ 无。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_soft_size_notice_only_when_large_and_not_truncated() {
        // 大但未超预算：~30 行 × ~390 B ≈ 12 KiB ∈ [8 KiB, 16 KiB)
        let big_dir = test_dir("grep_soft_big");
        std::fs::create_dir_all(&big_dir).unwrap();
        let big_abs = big_dir.join("src/a.rs").to_string_lossy().into_owned();
        let big_body: String = (1..=30)
            .map(|i| {
                format!(
                    "printf '%s\\n' '{}'\n",
                    rg_match_jsonl(&big_abs, i, &"z".repeat(300))
                )
            })
            .collect();
        let rg_big = fake_bin(&big_dir, "rg", &big_body);
        let big = call(
            &rg_tool(&rg_big, &big_dir),
            json!({ "pattern": "z", "limit": 100 }),
        )
        .await;
        assert!(!big.is_error, "{}", brief(&big.content));
        assert!(
            big.content.contains("结果很大"),
            "大结果应带软阈值提示：{}",
            brief(&big.content)
        );
        assert!(
            !big.content.contains("已截断"),
            "软提示不应与硬截断共存：{}",
            brief(&big.content)
        );

        // 小结果：3 行 ⇒ 无 size notice
        let small_dir = test_dir("grep_soft_small");
        std::fs::create_dir_all(&small_dir).unwrap();
        let small_abs = small_dir.join("src/a.rs").to_string_lossy().into_owned();
        let small_body: String = (1..=3)
            .map(|i| {
                format!(
                    "printf '%s\\n' '{}'\n",
                    rg_match_jsonl(&small_abs, i, "hit")
                )
            })
            .collect();
        let rg_small = fake_bin(&small_dir, "rg", &small_body);
        let small = call(&rg_tool(&rg_small, &small_dir), json!({ "pattern": "hit" })).await;
        assert!(
            !small.content.contains("结果很大"),
            "小结果不得带软阈值提示：{}",
            brief(&small.content)
        );

        let _ = std::fs::remove_dir_all(&big_dir);
        let _ = std::fs::remove_dir_all(&small_dir);
    }

    /// 命中数 ≤ limit 且总字节远小于预算 ⇒ 无任何规模 notice（`limit_reached` 不得用等号）。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_no_notice_when_neither_limit_nor_bytes_trigger() {
        let dir = test_dir("grep_no_notice");
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("src/a.rs").to_string_lossy().into_owned();
        let body: String = (1..=3)
            .map(|i| {
                format!(
                    "printf '%s\\n' '{}'\n",
                    rg_match_jsonl(&abs, i, &format!("hit{i}"))
                )
            })
            .collect();
        let rg = fake_bin(&dir, "rg", &body);

        let result = call(
            &rg_tool(&rg, &dir),
            json!({ "pattern": "hit", "limit": 100 }),
        )
        .await;
        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("src/a.rs:1: hit1"),
            "正常命中必须渲染；实际：{}",
            brief(&result.content)
        );
        for forbidden in [
            "用 limit=",
            "处匹配",
            "调大 `limit`",
            "已截断",
            "结果很大",
        ] {
            assert!(
                !result.content.contains(forbidden),
                "未触发截断时不得出现 `{forbidden}`；实际：{}",
                brief(&result.content)
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `context` 超 `MAX_CONTEXT` ⇒ 被钳制并出 notice，后置 context 行数 ≤ `MAX_CONTEXT`。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_grep_context_is_capped_with_notice() {
        let dir = test_dir("grep_ctxcap");
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("src/a.rs").to_string_lossy().into_owned();
        let mut body = format!("printf '%s\\n' '{}'\n", rg_match_jsonl(&abs, 1, "hit"));
        for i in 2..=8 {
            body.push_str(&format!(
                "printf '%s\\n' '{}'\n",
                rg_event_json("context", &abs, i, "ctx")
            ));
        }
        let rg = fake_bin(&dir, "rg", &body);

        let result = call(
            &rg_tool(&rg, &dir),
            json!({ "pattern": "hit", "context": 999 }),
        )
        .await;
        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("context 已被限到 5"),
            "应报出 context 被钳制：{}",
            brief(&result.content)
        );
        let ctx_lines = result
            .content
            .lines()
            .filter(|l| l.contains("- ctx"))
            .count();
        assert!(
            ctx_lines <= MAX_CONTEXT,
            "后置 context 行数必须 ≤ {MAX_CONTEXT}，实际 {ctx_lines}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 降级路径精确排除受管树（`.yushan/worktree/`），且**不**误伤同名 `worktree` 目录。
    #[tokio::test]
    async fn test_grep_posix_excludes_managed_worktree_only() {
        let dir = test_dir("grep_posix_worktree");
        std::fs::create_dir_all(dir.join(".yushan/worktree/pr-3")).unwrap();
        std::fs::create_dir_all(dir.join(".yushan/skills")).unwrap();
        std::fs::create_dir_all(dir.join("worktree")).unwrap();
        std::fs::write(dir.join(".yushan/worktree/pr-3/a.txt"), "NEEDLE\n").unwrap();
        std::fs::write(dir.join(".yushan/skills/b.txt"), "NEEDLE\n").unwrap();
        std::fs::write(dir.join("worktree/c.txt"), "NEEDLE\n").unwrap();

        let result = call(&posix_tool(&dir), json!({ "pattern": "NEEDLE" })).await;

        assert!(
            !result.content.contains(".yushan/worktree/"),
            "受管树必须被排除：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains(".yushan/skills/b.txt"),
            "`.yushan/` 下非树目录不得被连坐：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("worktree/c.txt"),
            "同名 `worktree` 目录不得被误伤：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 搜索根本身落在受管树里（会话 cwd 就是个 worktree）时，不得把整棵树排掉。
    #[tokio::test]
    async fn test_grep_posix_root_inside_managed_worktree_still_searches() {
        let dir = test_dir("grep_posix_root_in_tree");
        let ws = dir.join(".yushan/worktree/pr-3");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/x.txt"), "NEEDLE\n").unwrap();

        let result = call(&posix_tool(&ws), json!({ "pattern": "NEEDLE" })).await;

        assert!(
            result.content.contains("src/x.txt"),
            "搜索根在受管树内时仍得命中：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

}

/// Windows 自带后端（`findstr`）的 argv / 解析层回归 —— 不靠 POSIX shell 造夹具，故与上面那个 `#![cfg(unix)]` 的测试模块分开（否则 Windows 上会被整体屏蔽）。
#[cfg(test)]
mod windows_backend_tests {
    use super::*;

    /// `findstr` 的 argv：`/S /N` 必带、`/R` 只在**非**字面串时出现，且文件规格必带通配（它不接受裸目录）。
    #[test]
    fn findstr_argv_carries_recursion_line_numbers_and_spec_wildcards() {
        let argv = findstr_argv("pat", &[PathBuf::from("/w")], None, false, false);
        assert!(argv.iter().any(|a| a == "/S"), "argv = {argv:?}");
        assert!(argv.iter().any(|a| a == "/N"), "argv = {argv:?}");
        assert!(argv.iter().any(|a| a == "/R"), "默认启用有限正则：{argv:?}");
        assert!(
            argv.iter().any(|a| a == "/C:pat"),
            "/C: 的整串形必须完整：{argv:?}"
        );
        assert!(
            argv.last().is_some_and(|a| a.ends_with('*')),
            "目录规格必须带通配：{argv:?}"
        );

        let literal = findstr_argv("pat", &[PathBuf::from("/w")], None, false, true);
        assert!(
            !literal.iter().any(|a| a == "/R"),
            "字面串不传 /R（/C: 默认即字面）：{literal:?}"
        );

        let ci = findstr_argv("pat", &[PathBuf::from("/w")], None, true, false);
        assert!(ci.iter().any(|a| a == "/I"), "ignoreCase 必须成 /I：{ci:?}");
    }

    /// glob 参数当**通配后缀**落进文件规格，而不是 `/R` 的正则模式。
    /// `findstr` 的文件规格：目录则拼通配，文件则不加通配。
    #[test]
    fn findstr_spec_joins_dir_and_glob() {
        let spec = findstr_spec(Path::new("/w/src"), Some("*.rs"));
        assert!(spec.ends_with("*.rs"), "spec = {spec}");
        // 不带 glob 时落回 `*`（否则只搜一层）。
        let bare = findstr_spec(Path::new("/w/src"), None);
        assert!(bare.ends_with('*'), "bare = {bare}");
        // 文件目标不加通配（否则变成「文件\*」）。
        let file = findstr_spec(Path::new("/w/a.rs"), None);
        assert!(!file.ends_with('*'), "文件目标不得加通配：{file}");
    }

    /// 带点的**目录**（`src/v1.2`）不得被当成文件 —— 否则不加通配，`findstr` 对目录实参 rc=1，那整块漏搜。
    #[test]
    fn findstr_spec_treats_dotted_dir_as_dir() {
        let dir = crate::test_support::test_dir("findstr_spec");
        std::fs::create_dir_all(dir.join("v1.2")).unwrap();
        let spec = findstr_spec(&dir.join("v1.2"), None);
        assert!(spec.ends_with('*'), "带点目录也必须拼通配：{spec}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `findstr` 没有 `--exclude-dir`，靠解析层按路径**分量**剔除（`target_dir` 不得被误伤）。
    #[test]
    fn exclude_dirs_drops_whole_segments_only() {
        let mk = |p: &str| Entry {
            kind: Kind::Match,
            path: p.into(),
            line: 1,
            text: "x".into(),
        };
        let mut entries = vec![
            mk("target/debug/a.rs"),
            mk("src/target_dir/b.rs"),
            mk(".git/config"),
            mk("src/lib.rs"),
        ];
        exclude_dirs(&mut entries);
        let kept: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(kept, ["src/target_dir/b.rs", "src/lib.rs"]);
    }

    /// `findstr` 不支持上下文行 ⇒ 工具描述必须**当下**就说清楚（不能写死 rg 那套）。
    #[test]
    fn findstr_backend_note_names_the_context_gap() {
        let tool = GrepTool::new(
            PathBuf::from("."),
            SearchBackends {
                rg: None,
                fd: None,
                findstr: Some(PathBuf::from("findstr")),
                where_exe: None,
            },
        );
        let note = tool.backend_note();
        assert!(note.contains("findstr"), "描述必须点明当下后端：{note}");
        assert!(
            note.contains("context"),
            "findstr 的 context 缺口必须写进描述：{note}"
        );
        assert!(tool.spec().description.contains(note));
    }

    /// `findstr` 回显的反斜杠绝对路径在 `path:line:text` 里能被解对并相对化。
    #[test]
    fn findstr_output_line_parses_with_backslash_paths() {
        let root = Path::new("/w");
        let entries = parse(
            b"/w/src/a.rs:7:fn needle() {}\n",
            Format::FindstrLine,
            root,
        );
        assert_eq!(entries.len(), 1, "应解出一行");
        assert_eq!(entries[0].line, 7);
        assert_eq!(entries[0].text, "fn needle() {}");
        assert!(
            entries[0].path.ends_with("src/a.rs") || entries[0].path.ends_with("src\\a.rs"),
            "path = {}",
            entries[0].path
        );
        // `findstr` 实际回显的是反斜杠绝对路径；unix 下 `\` 是合法文件名字符故不归一，这里只断首尾命中。
        let wins = parse(
            b"/w\\src\\a.rs:7:fn needle() {}\n",
            Format::FindstrLine,
            root,
        );
        assert_eq!(wins.len(), 1, "反斜杠形态也要解出一行");
        assert_eq!(wins[0].line, 7);
        assert!(
            wins[0].path.contains("a.rs"),
            "反斜杠路径也得解对：{}",
            wins[0].path
        );
    }

    /// 端到端：真 `findstr` 能搜到命中、能排除 `target`、能对中文文件给出可解文本。「找不到 findstr 就返回」与既有 `rg` 用例同规：缺系统组件不是本模块的契约。
    #[cfg(windows)]
    #[tokio::test]
    async fn findstr_backend_searches_a_real_workspace_end_to_end() {
        use crate::test_support::{brief, ctx, guarded, test_dir};

        let Some(findstr) = SearchBackends::detect().findstr else {
            return;
        };
        let dir = test_dir("findstr_e2e");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn needle() {}\n").unwrap();
        // 中文行必须能解回来（`decode` 的 GBK 分支）；UTF-8 写入。
        std::fs::write(dir.join("src/b.txt"), "中文 needle 行\n").unwrap();
        // `findstr` 没有 `--exclude-dir` ⇒ 靠解析层剔除。
        std::fs::write(dir.join("target/gen.rs"), "fn needle() {}\n").unwrap();

        let tool = GrepTool::new(
            dir.clone(),
            SearchBackends {
                rg: None,
                fd: None,
                findstr: Some(findstr),
                where_exe: None,
            },
        );
        let result = guarded("findstr grep", tool.call(json!({ "pattern": "needle" }), ctx()))
            .await
            .expect("工具调用不应返回 Err");

        assert!(!result.is_error, "{}", brief(&result.content));
        assert!(
            result.content.contains("src/a.rs"),
            "应命中 src/a.rs：{}",
            brief(&result.content)
        );
        assert!(
            result.content.contains("src/b.txt"),
            "应命中含中文的文件：{}",
            brief(&result.content)
        );
        assert!(
            !result.content.contains("target/gen.rs"),
            "target 下的命中必须被排除：{}",
            brief(&result.content)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
