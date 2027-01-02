//! `ys-agent init`：生成 / 补齐配置（只补缺失键，不覆盖已有值；默认启动不执行）；顶层键注释块放最前、分段块放末尾。

use std::path::{Path, PathBuf};

use ys_component::{
    CompactPolicy, DEFAULT_BATCH_NUDGE_AT_TOOL_CALLS, DEFAULT_REPEAT_NUDGE_AT,
    DEFAULT_SOFT_ROUND_ADVICE_AT, DEFAULT_STREAM_INTERRUPT_RETRIES,
};
use ys_config::ConfigDocument;

use crate::config::{
    DEFAULT_CONTEXT_CAP_TOKENS, DEFAULT_REASONING_EFFORT, ModelRetryConfig, ModelTimeoutConfig,
};

/// 顶层键注释块的起止标记（放文件最前）。
const TOP_START: &str = "# >>> yushan init: 顶层键（全是注释，取消行首 `#` 即生效）";
const TOP_END: &str = "# <<< yushan init: 顶层键";
/// 段注释块的起止标记（放文件末尾）。
const SEC_START: &str = "# >>> yushan init: 分组可配置项（全是注释，取消行首 `#` 即生效）";
const SEC_END: &str = "# <<< yushan init: 分组";
/// 模板说明头（放在顶层键块内，块被剥掉时一并消失）。
const HEADER: &str = "# ys-agent 配置（每一项都可省略，行尾注释是默认值）";

/// 一次 `init` 的结果（打印交给调用方）。
#[derive(Debug, PartialEq, Eq)]
pub enum Report {
    /// 文件不存在 ⇒ 写全新模板。
    Created { path: PathBuf, options: usize },
    /// 文件已存在 ⇒ 补了缺失键 / 刷新了可选项注释块。
    Updated {
        path: PathBuf,
        added_keys: Vec<String>,
        options: usize,
    },
    /// 文件已存在且已含全部可配置项 ⇒ 一个字节都不改。
    UpToDate { path: PathBuf },
}

/// 一条可配置项的位置（用于判断「配置里是否已有」）。
#[derive(Clone, Copy)]
struct At {
    /// `None` = 顶层键。
    section: Option<&'static str>,
    key: &'static str,
}

/// 模板中的一行：`at` 给了 ⇒ 配置里已有该键就不再列；`None` = 示例行，恒列。
struct Opt {
    at: Option<At>,
    line: String,
}

/// 一组可选项（顶层块或一个 `[section]`）。
struct Group {
    /// 说明文案（不带方括号，恒作为 `# <说明>` 出现）。
    title: String,
    /// `Some` ⇒ 组内先给一行 `# [section]`（取消行首 `#` 即合法表头；表已存在时不给，避免重复表）。
    section: Option<&'static str>,
    /// 是否属于顶层键块（放文件最前）。
    top_level: bool,
    opts: Vec<Opt>,
}

/// 顶层键：`key = value` + 行尾说明。
fn top(key: &'static str, value: &str, note: &str) -> Opt {
    Opt {
        at: Some(At { section: None, key }),
        line: format!("# {key} = {value}   # {note}"),
    }
}

/// `[section]` 内的键。
fn sec(section: &'static str, key: &'static str, value: &str, note: &str) -> Opt {
    Opt {
        at: Some(At {
            section: Some(section),
            key,
        }),
        line: format!("# {key} = {value}   # {note}"),
    }
}

/// 示例行：没有固定键名（如 `[context_window]` 的模型名、`[providers.<name>]` 的段头），恒列。
fn example(text: &str) -> Opt {
    Opt {
        at: None,
        line: format!("# {text}"),
    }
}

/// 模板全量：默认值全部取自代码常量，避免与实现漂移。
fn groups() -> Vec<Group> {
    let mut all = vec![top_group()];
    all.extend(section_groups());
    all
}

/// 顶层键组（注释块放文件最前）。
fn top_group() -> Group {
    Group {
        title: "顶层键".to_string(),
        section: None,
        top_level: true,
        opts: vec![
            top(
                "sandbox",
                "\"rw\"",
                "rw | ro | off；默认 rw（--no-sandbox 等价 off）",
            ),
            top(
                "sandbox_credential_paths",
                "[\"~/.aws\", \"~/.gnupg\", \"~/.kube\", \"~/.netrc\", \"~/.npmrc\", \"~/.config/gh\", \"~/.docker/config.json\"]",
                "沙箱凭据拒绝清单（数组；不写 = 上面这份默认，已放行 ~/.ssh 供 git）",
            ),
            top(
                "reasoning_effort",
                &format!("\"{DEFAULT_REASONING_EFFORT}\""),
                "off | minimal | low | medium | high | xhigh | max；默认 high",
            ),
            top("memory", "false", "跨会话长期记忆开关；默认 false"),
            top("learn", "true", "回合末复盘自学习开关；默认 true"),
            top("follow_up_on_commit", "false", "提交后追问开关；默认 false"),
            top(
                "max_rounds",
                "40",
                "单回合模型调用轮数上限；不写 = 不设上限",
            ),
            top(
                "max_turn_duration_secs",
                "172800",
                "单回合 wall-clock 预算（秒）；默认 172800（48h）",
            ),
            top(
                "context_cap_tokens",
                &DEFAULT_CONTEXT_CAP_TOKENS.to_string(),
                "有效窗口上限（0 = 不封顶）",
            ),
            top(
                "batch_nudge_at_tool_calls",
                &DEFAULT_BATCH_NUDGE_AT_TOOL_CALLS.to_string(),
                "批处理提醒阈值（0 = 关闭）",
            ),
            top(
                "soft_round_advice_at",
                &DEFAULT_SOFT_ROUND_ADVICE_AT.to_string(),
                "轮数软提醒阈值（0 = 关闭）",
            ),
            top(
                "repeat_nudge_at",
                &DEFAULT_REPEAT_NUDGE_AT.to_string(),
                "重复工具调用批阈值（0 = 关闭）",
            ),
            top(
                "stream_interrupt_retries",
                &DEFAULT_STREAM_INTERRUPT_RETRIES.to_string(),
                "流中断重试次数（0 = 关闭）",
            ),
        ],
    }
}

/// 分段组：路径 / 日志 / 运行时 / 窗口 / 压缩 / 重试 / 超时 / 凭证 / 微信。
fn section_groups() -> Vec<Group> {
    let mut all = vec![
        paths_group(),
        logging_group(),
        runtime_group(),
        context_window_group(),
        websearch_limits_group(),
    ];
    all.extend(tuning_groups());
    all
}

/// `[websearch]` 的月度额度链：**只进注释块**（生效行由 `render_new` 写三空 key，不能把额度键写成生效的 `= 0`），且不给 `# [websearch]` 表头（该段已在生效）。
fn websearch_limits_group() -> Group {
    Group {
        title: "websearch 段月度请求上限（UTC 自然月，0 为不限）".to_string(),
        section: None,
        top_level: false,
        opts: std::iter::once(example(
            "把下面几行**移动**进上面的 [websearch] 段（留在本块内重跑 init 会被剥掉）",
        ))
        .chain(ys_tools_web::LIMIT_SPECS.iter().map(|spec| {
            let note = if spec.default_limit == 0 {
                "缺省 0（不限）".to_string()
            } else {
                format!("缺省 {}；0 = 不限", spec.default_limit)
            };
            sec(
                "websearch",
                spec.field,
                &spec.default_limit.to_string(),
                &note,
            )
        }))
        .collect(),
    }
}

/// 其余分段组（数值旋钮与两张示例表）。
fn tuning_groups() -> Vec<Group> {
    let compact = CompactPolicy::default();
    let retry = ModelRetryConfig::default();
    let timeout = ModelTimeoutConfig::default();
    vec![
        Group {
            title: "上下文压缩的触发与保留比例".to_string(),
            section: Some("compaction"),
            top_level: false,
            opts: vec![
                sec(
                    "compaction",
                    "trigger_ratio",
                    &format!("{:.2}", compact.trigger_ratio),
                    "占窗口比例达到即压缩",
                ),
                sec(
                    "compaction",
                    "keep_ratio",
                    &format!("{:.2}", compact.keep_ratio),
                    "压缩后保留的窗口比例",
                ),
            ],
        },
        Group {
            title: "模型调用重试（指数退避，单位毫秒）".to_string(),
            section: Some("model_retry"),
            top_level: false,
            opts: vec![
                sec(
                    "model_retry",
                    "max_attempts",
                    &retry.max_attempts.to_string(),
                    "额外重试次数（0 = 不重试）",
                ),
                sec(
                    "model_retry",
                    "base_delay_ms",
                    &retry.base_delay_ms.to_string(),
                    "退避基数",
                ),
                sec(
                    "model_retry",
                    "max_delay_ms",
                    &retry.max_delay_ms.to_string(),
                    "单次退避上限",
                ),
            ],
        },
        Group {
            title: "模型调用超时（秒）".to_string(),
            section: Some("model_timeout"),
            top_level: false,
            opts: vec![
                sec(
                    "model_timeout",
                    "connect_secs",
                    &timeout.connect_secs.to_string(),
                    "连接建立超时",
                ),
                sec(
                    "model_timeout",
                    "idle_secs",
                    &timeout.idle_secs.to_string(),
                    "流空闲超时",
                ),
            ],
        },
        provider_group(),
        weixin_group(),
    ]
}

/// `[paths]` 落点覆盖组。
fn paths_group() -> Group {
    Group {
        title: "落点覆盖（只收绝对路径；缺省为 config.toml 同目录下的同名子目录）".to_string(),
        section: Some("paths"),
        top_level: false,
        opts: vec![
            sec(
                "paths",
                "logs",
                "\"/abs/logs\"",
                "结构化日志与 debug 日志目录",
            ),
            sec("paths", "sessions", "\"/abs/sessions\"", "会话落盘目录"),
            sec(
                "paths",
                "fetched",
                "\"/abs/fetched\"",
                "webfetch 抓取落盘目录",
            ),
            sec("paths", "bg", "\"/abs/bg\"", "后台命令落盘根"),
            sec(
                "paths",
                "subagents",
                "\"/abs/subagents\"",
                "子 agent 产物目录",
            ),
            sec(
                "paths",
                "worktrees",
                "\"/abs/worktrees\"",
                "受管工作树父目录",
            ),
        ],
    }
}

/// `[logging]` 组。
fn logging_group() -> Group {
    Group {
        title: "结构化执行日志".to_string(),
        section: Some("logging"),
        top_level: false,
        opts: vec![
            sec("logging", "debug", "true", "默认 true；--debug 旗标优先"),
            sec(
                "logging",
                "debug_args",
                "\"head\"",
                "none | head | full；默认 head",
            ),
        ],
    }
}

/// `[runtime]` 组。
fn runtime_group() -> Group {
    Group {
        title: "事件信道与 runtime 线程".to_string(),
        section: Some("runtime"),
        top_level: false,
        opts: vec![
            sec("runtime", "channel_capacity", "1024", "默认 1024，下限 16"),
            sec(
                "runtime",
                "worker_threads",
                "8",
                "取值 1..=8；缺省 = min(核数, 8)",
            ),
            sec(
                "runtime",
                "result_budget_bytes",
                &ys_tool::READ_RESULT_BUDGET_BYTES.to_string(),
                "read 结果字节预算；默认 16384",
            ),
            sec(
                "runtime",
                "max_processes",
                "128",
                "进程名额上限；默认 128（宿主占 1）；下限 2",
            ),
        ],
    }
}

/// `[context_window]` 组（键是模型名，只给一行示例）。
fn context_window_group() -> Group {
    Group {
        title: "按模型名的上下文窗口覆盖（键是模型名）".to_string(),
        section: Some("context_window"),
        top_level: false,
        opts: vec![example(
            "\"deepseek-chat\" = 128000   # 该模型的上下文窗口（token）",
        )],
    }
}

/// `[providers.<name>]` 示例组。
fn provider_group() -> Group {
    let provider_names = crate::provider::ProviderRegistry::new()
        .providers()
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(" / ");
    Group {
        title: format!("模型凭证（/login 写这里；内置名：{provider_names}）"),
        section: None,
        top_level: false,
        opts: vec![
            example("[providers.deepseek]"),
            example("api_base = \"https://api.deepseek.com\""),
            example("api_key = \"sk-…\""),
            example("model = \"deepseek-chat\""),
        ],
    }
}

/// `[weixin]` 组。
fn weixin_group() -> Group {
    Group {
        title: "微信通道（ys-weixin-channel）".to_string(),
        section: Some("weixin"),
        top_level: false,
        opts: vec![sec(
            "weixin",
            "state_dir",
            "\"/abs/.ys-weixin-channel\"",
            "只收绝对路径；默认 ~/.ys-weixin-channel",
        )],
    }
}

/// 配置里是否已有该键（顶层键或 `[section]` 内的键）。
fn present(doc: &ConfigDocument, at: At) -> bool {
    match at.section {
        None => doc.get_top_item(at.key).is_some(),
        Some(section) => doc.get_item(section, at.key).is_some(),
    }
}

/// 一段注释块：`doc` 给了 ⇒ 只列缺失项；一项都不缺 ⇒ `None`。返回 (行, 条目数)。
fn render_block(
    groups: &[Group],
    top_level: bool,
    doc: Option<&ConfigDocument>,
) -> Option<(Vec<String>, usize)> {
    let (start, end) = if top_level {
        (TOP_START, TOP_END)
    } else {
        (SEC_START, SEC_END)
    };
    let mut lines = vec![start.to_string()];
    if top_level {
        // 说明头也在块内：`strip_blocks` 把它一并剥掉，`compose` 重拼时位置恒定（幂等）。
        lines.push(HEADER.to_string());
    }
    let mut count = 0usize;
    for group in groups.iter().filter(|g| g.top_level == top_level) {
        let kept: Vec<&Opt> = group
            .opts
            .iter()
            .filter(|opt| match (opt.at, doc) {
                (Some(at), Some(doc)) => !present(doc, at),
                _ => true,
            })
            .collect();
        if kept.is_empty() {
            continue;
        }
        let mut wrote_title = false;
        let push_title = |lines: &mut Vec<String>, wrote: &mut bool| {
            if !*wrote {
                lines.push(format!("# {}", group.title));
                *wrote = true;
            }
        };
        if let Some(section) = group.section {
            // 表已在文件里 ⇒ 不再给 `# [section]`（取消注释会变成重复表头）；只提示把键贴进该段。
            let exists = doc.is_some_and(|d| d.doc().get(section).is_some());
            if exists {
                push_title(&mut lines, &mut wrote_title);
                lines.push(format!("# 已有 [{section}]：把下面的键贴进该段"));
            } else {
                push_title(&mut lines, &mut wrote_title);
                lines.push(format!("# [{section}]"));
            }
        } else {
            push_title(&mut lines, &mut wrote_title);
        }
        for opt in kept {
            lines.push(opt.line.clone());
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    lines.push(end.to_string());
    Some((lines, count))
}

/// 新文件的模板：`[websearch]` 生效空 key + 两块注释（`compose` 会把顶层块前置、分组块后置）。
fn render_new() -> (String, usize) {
    let mut text = String::new();
    text.push_str(
        "[websearch]\n# 搜索后端：填了 key 的那家才进链（顺序恒为 tavily → yuanbao → deepseek）\n",
    );
    for spec in ys_tools_web::KEY_SPECS {
        text.push_str(&format!("{} = \"\"\n", spec.field));
    }
    let groups = groups();
    let options = render_block(&groups, true, None)
        .map(|(_, n)| n)
        .unwrap_or(0)
        + render_block(&groups, false, None)
            .map(|(_, n)| n)
            .unwrap_or(0);
    (text, options)
}

/// 剥掉两块旧的注释块（幂等：重跑会按当前配置重算并重写）。
fn strip_blocks(raw: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut inside: Option<&str> = None;
    for line in raw.lines() {
        let trimmed = line.trim_end();
        if trimmed == TOP_START {
            inside = Some(TOP_END);
            continue;
        }
        if trimmed == SEC_START {
            inside = Some(SEC_END);
            continue;
        }
        if let Some(end) = inside {
            if trimmed == end {
                inside = None;
            }
            continue;
        }
        out.push(line);
    }
    // 合并多重空行并去掉首尾空行，让「剥掉 → 重拼」逐字节稳定。
    let mut collapsed: Vec<&str> = Vec::new();
    for line in out {
        if line.trim().is_empty() && collapsed.last().is_some_and(|l| l.trim().is_empty()) {
            continue;
        }
        collapsed.push(line);
    }
    while collapsed.first().is_some_and(|l| l.trim().is_empty()) {
        collapsed.remove(0);
    }
    while collapsed.last().is_some_and(|l| l.trim().is_empty()) {
        collapsed.pop();
    }
    collapsed.join("\n")
}

/// 拼最终文本：顶层注释块放最前、段注释块放最后（中间是用户正文）。
fn compose(body: &str, top: Option<&[String]>, sections: Option<&[String]>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(lines) = top {
        parts.push(lines.join("\n"));
    }
    if !body.trim().is_empty() {
        parts.push(body.trim_end().to_string());
    }
    if let Some(lines) = sections {
        parts.push(lines.join("\n"));
    }
    let mut text = parts.join("\n\n");
    text.push('\n');
    text
}

/// 生成 / 补齐配置文件：文件不存在 ⇒ 写模板；已存在 ⇒ 只补缺失键（不覆盖任何已有值）。
pub fn run(path: &Path) -> Result<Report, String> {
    if !path.exists() {
        let (body, options) = render_new();
        let groups = groups();
        let top = render_block(&groups, true, None);
        let sections = render_block(&groups, false, None);
        let text = compose(
            &body,
            top.as_ref().map(|(l, _)| l.as_slice()),
            sections.as_ref().map(|(l, _)| l.as_slice()),
        );
        let doc = ConfigDocument::parse(&text)?;
        if doc.save_if_missing(path)? {
            return Ok(Report::Created {
                path: path.to_path_buf(),
                options,
            });
        }
        // 竞态：别的进程刚建出文件 ⇒ 走下面的已有文件路径。
    }

    let groups = groups();

    let raw =
        std::fs::read_to_string(path).map_err(|e| format!("无法读取 {}（{e}）", path.display()))?;
    let stripped = strip_blocks(&raw);
    let mut doc = ConfigDocument::parse(&stripped)
        .map_err(|e| format!("{} 不是合法 TOML（{e}）— 未做任何改动", path.display()))?;

    let mut added_keys = Vec::new();
    for spec in ys_tools_web::KEY_SPECS {
        if doc.get_item("websearch", spec.field).is_none() {
            doc.set_str("websearch", spec.field, "");
            added_keys.push(spec.field.to_string());
        }
    }
    let body = if added_keys.is_empty() {
        stripped
    } else {
        doc.doc().to_string()
    };
    let top = render_block(&groups, true, Some(&doc));
    let sections = render_block(&groups, false, Some(&doc));
    let options = top.as_ref().map(|(_, n)| *n).unwrap_or(0)
        + sections.as_ref().map(|(_, n)| *n).unwrap_or(0);
    let final_text = compose(
        &body,
        top.as_ref().map(|(l, _)| l.as_slice()),
        sections.as_ref().map(|(l, _)| l.as_slice()),
    );
    if final_text == raw {
        return Ok(Report::UpToDate {
            path: path.to_path_buf(),
        });
    }
    ConfigDocument::parse(&final_text)?.save(path)?;
    Ok(Report::Updated {
        path: path.to_path_buf(),
        added_keys,
        options,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 进程内唯一临时目录（含 `process::id()` + 原子序号，并行安全）。
    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_init_{tag}_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 新模板的唯一生效行是 `[websearch]` 的三个空 key（空串 = 未配置 ⇒ 行为与缺键等价）。
    #[test]
    fn template_only_writes_blank_websearch_keys() {
        let dir = temp_dir("tpl");
        let path = dir.join("config.toml");
        let report = run(&path).unwrap();
        assert!(matches!(report, Report::Created { .. }), "{report:?}");

        let text = std::fs::read_to_string(&path).unwrap();
        let effective: Vec<&str> = text
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with('#')
            })
            .collect();
        assert_eq!(
            effective,
            vec![
                "[websearch]",
                "tavily_key = \"\"",
                "yuanbao_key = \"\"",
                "deepseek_key = \"\""
            ],
            "模板里只有 [websearch] 生效（空值）：{effective:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 三个额度键只以 `# ` 注释行出现（缺省值来自 `LIMIT_SPECS`），生效行仍只有三空 key。
    #[test]
    fn template_lists_monthly_limits_only_as_comments() {
        let dir = temp_dir("limits");
        let path = dir.join("config.toml");
        let report = run(&path).unwrap();
        assert!(matches!(report, Report::Created { .. }), "{report:?}");

        let text = std::fs::read_to_string(&path).unwrap();
        for (field, default) in [
            ("tavily_monthly_limit", 1000),
            ("yuanbao_monthly_limit", 0),
            ("deepseek_monthly_limit", 0),
        ] {
            let want = format!("# {field} = {default}");
            assert!(
                text.lines().any(|l| l.starts_with(&want)),
                "模板缺注释行 `{want}`：\n{text}"
            );
            assert!(
                !text
                    .lines()
                    .any(|l| !l.starts_with('#') && l.starts_with(&format!("{field} ="))),
                "{field} 绝不得成为生效行：\n{text}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 取消注释的每一行都是合法 TOML 的键或表头（`# ` 前缀去掉后逐行验证）。
    #[test]
    fn uncommented_option_lines_are_valid_toml() {
        let dir = temp_dir("uncomment");
        let path = dir.join("config.toml");
        run(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();

        for line in text.lines() {
            let Some(body) = line.strip_prefix("# ") else {
                continue;
            };
            // 跳过分组说明行（它们不带 `=` 也不是表头）。
            if !body.contains('=') && !body.starts_with('[') {
                continue;
            }
            let doc = ConfigDocument::parse(body);
            assert!(doc.is_ok(), "取消注释后应仍是合法 TOML：{body:?} ⇒ {doc:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
