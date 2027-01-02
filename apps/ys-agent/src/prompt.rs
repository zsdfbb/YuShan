use std::path::Path;

use ys_tool::ToolSpec;

use crate::skills::Catalogue;

/// 人的约定文件注入总量上限：整份跳过超限文件，绝不截断。
pub(crate) const PROJECT_CONTEXT_BUDGET_BYTES: usize = 16 * 1024;

/// 用工具片段与动态 guideline 构建 system prompt，段序固定为：cwd 段（最前）→ 角色段 → Available tools → Guidelines → `<project_context>` → skill 目录段（最末）。清单**逐字按 `tools` 顺序**渲染（不排序、不查名录）⇒ 提示词与注册表不可能漂移；skill 段纯追加且在最末 ⇒ **空 `catalogue` 的输出是任何非空输出的逐字节前缀**（严格前缀不变量）；有 `read` 且目录非空才追加；命中自定义 prompt 时整体短路、**不追加** skill 段。
pub fn build_system_prompt(cwd: &Path, tools: &[ToolSpec], catalogue: &Catalogue) -> String {
    build_system_prompt_with_tail(cwd, tools, catalogue, None, None)
}

/// 系统提示的**尾插段**输入：`name` 为空表示当前不是自定义角色（`<role>` 不渲染），`agents` 为 `Some` 且非空时照常渲染 `<available_agents>`。
pub struct RoleTail<'a> {
    pub name: &'a str,
    pub source: &'a Path,
    pub tools: &'a [String],
    pub body: &'a str,
    pub agents: Option<&'a [(String, String)]>,
}

/// 信道段文案：只说读代码读不出来的外部约束（字数上限 + 不支持渲染）+ 本信道的人类可读性口径。
pub fn channel_section(channel: &str) -> Option<String> {
    match channel {
        "weixin" => Some(
            "你在通过微信回复，不是终端。单条消息上限约 4000 字符。\
             微信不渲染 markdown，任何 markdown 符号都会原样显示给读者。\
             `#`、`*`、`-`、`|`、`>` 和代码围栏都算。\
             链接还会被改写成「文字 (网址)」。\
             读者在手机上直接读，以他能读懂为第一优先。\
             只用纯文本散文。\
             不要标题、列表、表格、代码块、引用块和加粗。\
             不写文件路径和行号。\
             回答保持简短，先给结论。"
                .to_string(),
        ),
        _ => None,
    }
}

/// 主 agent 用：命中已知信道时在**末尾**追加一段；子 agent 必须传 `None`（它们在跑本地工具，不在那个信道上说话）。
#[allow(dead_code)]
pub fn build_system_prompt_for_channel(
    cwd: &Path,
    tools: &[ToolSpec],
    catalogue: &Catalogue,
    channel: Option<&str>,
) -> String {
    build_system_prompt_with_tail(cwd, tools, catalogue, None, channel)
}

/// [`build_system_prompt`] 的尾插版本：段序 `cwd → head → <project_context> → <role> → <available_agents> → <available_skills>`，`tail = None` 时输出逐字节等于 [`build_system_prompt`]。
pub fn build_system_prompt_with_tail(
    cwd: &Path,
    tools: &[ToolSpec],
    catalogue: &Catalogue,
    tail: Option<&RoleTail<'_>>,
    channel: Option<&str>,
) -> String {
    let (base, skills) = build_base_blocks(cwd, tools, catalogue, None);
    let mut segments: Vec<String> = vec![base];
    if let Some(tail) = tail {
        // 尾段拼在 `build_base_blocks` 的短路之外：`SYSTEM.md` 命中时仍照常追加（D12）。
        if !tail.name.is_empty() {
            segments.push(role_section(tail));
        }
        let has_subagent = tools.iter().any(|t| t.name == "subagent_async");
        if has_subagent
            && let Some(agents) = tail.agents
            && !agents.is_empty()
        {
            segments.push(agents_section(agents));
        }
    }
    if let Some(skills) = skills {
        segments.push(skills);
    }
    let base = segments.join("\n\n");
    match channel.and_then(channel_section) {
        Some(section) => format!("{base}\n\n{section}"),
        None => base,
    }
}

/// `<role>` 段：角色正文**尾插**在通用正文之后，段内显式声明优先级。
fn role_section(tail: &RoleTail<'_>) -> String {
    format!(
        "<role name=\"{}\" source=\"{}\">\n\
         本会话以 `{}` agent 身份运行。\n\
         若本段与上面的通用指引冲突，以本段为准。\n\
         本角色可用工具：{}。\n\
         运行时拒绝其他任何工具。不要调用它们。\n\
         \n\
         {}\n\
         </role>",
        escape_attr(tail.name),
        escape_attr(&tail.source.display().to_string()),
        tail.name,
        tail.tools.join(", "),
        tail.body.trim()
    )
}

/// 属性值 / 清单项的 XML 转义：角色名来自目录名、路径来自磁盘，裸 `"` 会破坏 `<role>` 属性结构。
fn escape_attr(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// `<available_agents>` 段：可派发角色清单（每项 `- <name>: <description>`）。
fn agents_section(agents: &[(String, String)]) -> String {
    let lines: Vec<String> = agents
        .iter()
        .map(|(name, description)| format!("- {}: {}", escape_attr(name), escape_attr(description)))
        .collect();
    format!(
        "<available_agents>\n\
         可用 `subagent_async` 的 `agent` 字段按名字派发的 agent。\n\
         每项形如 `- <name>: <description>`。\n\
         {}\n\
         </available_agents>",
        lines.join("\n")
    )
}

/// 通用正文与 skill 段**分开返回**：尾插段必须落在两者之间，`SYSTEM.md` 短路只短路前者。
fn build_base_blocks(
    cwd: &Path,
    tools: &[ToolSpec],
    catalogue: &Catalogue,
    stop_at: Option<&Path>,
) -> (String, Option<String>) {
    // 1. 检查是否有自定义 prompt 文件
    if let Some(custom) = find_custom_prompt(cwd) {
        return (custom, None);
    }

    // 2. 构建默认 prompt —— 清单顺序 == `tools` 顺序。
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    let tool_list: Vec<String> = names
        .iter()
        .map(|name| format!("- {name}: {}", tool_snippet(name)))
        .collect();

    let tool_list = tool_list.join("\n");
    let guidelines = tool_guidelines(&names);

    let mut head = format!(
        "你是一个编程 agent，帮用户完成软件工程任务。\n\n\
         可用工具：\n{tool_list}\n\n指引：\n{guidelines}"
    );

    // 3. 追加项目上下文（AGENTS.md / YUSHAN.md）；诊断只走返回值，绝不进提示词。
    let (context_files, _context_diags) = load_project_context(cwd, stop_at);
    if !context_files.is_empty() {
        head.push_str("\n\n<project_context>\n\n");
        head.push_str("本项目的专属指令与约定：\n\n");
        for ctx in &context_files {
            head.push_str(&format!(
                "<project_instructions path=\"{}\">\n{}\n</project_instructions>\n\n",
                ctx.path.display(),
                ctx.content
            ));
        }
        head.push_str("</project_context>");
    }

    // 4. 用户画像段：**空则一字不加**（不渲染标签也不渲染空行，M8）；它进稳定前缀，只在装配时构建。
    let profile = crate::config::user_profile_path()
        .map(|path| ys_tools_memory::profile_block_from_file(&path))
        .unwrap_or_default();
    if !profile.is_empty() {
        head.push_str("\n\n");
        head.push_str(&profile);
    }

    // 5. skill 目录段 —— 门控：有 `read`（skill 正文靠它加载）且目录非空；否则**一字不加**。
    let skills_block = if tools.iter().any(|t| t.name == "read") && !catalogue.lines.is_empty() {
        // 能力边界声明**按工具表派生**：父表有派发工具 ⇒ 不说「no subagents」，子表没有 ⇒ 逐字保留（对子 agent 是真话）。
        Some(skill_section(
            &catalogue.lines,
            tools.iter().any(|t| t.name == "subagent_async"),
        ))
    } else {
        None
    };

    // 6. head 已含 `<project_context>` 与 `<user_profile>`：cwd 段置顶，skill 段由调用方放到最末。
    (format!("{}\n\n{head}", cwd_section(cwd)), skills_block)
}

/// 探索子 agent 的输出契约：读者是父模型，要的是可核对结论；**必须有界**（要「列出搜过哪里」会鼓励穷举，交卷成本必须低于继续探索）。
const EXPLORE_REPORT_FORMAT: &str = "汇报格式：\n\
- 先用一句话回答问题（最多 2 行）。\n\
- 然后最多 5 条发现，每条一行：`path:line — fact`。\n\
- 若问题的一部分没能确认，用一行说明。\n\
- 不要罗列你查过的每个地方。\n\
- 不要开场白，不要复述任务，不要提建议，不要粘贴文件内容。";

/// 探索子 agent 的检索方法：每条都对应一个可观测的轮数 / 成本契约 —— 用**一条**聚合命令把 10 轮降到 6 轮；`grep` 有 **16 KiB 硬上限**（加大 `limit` 不会返回更多）；只要文件名用 `rg -l`；只回答被问到的问题。
const EXPLORE_SEARCH_METHOD: &str = "如何检索：\n\
- 用一条命令查出并展示上下文（`rg -n --context 2 …`）。\n\
- 不要先 find 再 read。\n\
- 输出被截断时，用 `-g`、某个路径或更具体的模式收窄。\n\
- 调大 `limit` 不会返回更多：grep 的结果上限是 16 KiB。\n\
- 只需要文件名时用 `rg -l`。\n\
- 只回答被问到的问题，不要越界检索。\n\
- 调用方会核实。";

/// 构建**探索子 agent** 的 system prompt：只改「角色 + 输出契约 + 工具集」一个变量，其余段与主提示逐字共享；**不加载项目上下文**（约 6.8k token 的前缀成本，且会诱导它「按规范做事」而非「尽快定位」），**也不走自定义 prompt 短路**（否则退化成主 agent 提示，模式对比失效）。
pub fn build_explore_prompt(cwd: &Path, tools: &[ToolSpec], catalogue: &Catalogue) -> String {
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    let tool_list: Vec<String> = names
        .iter()
        .map(|name| format!("- {name}: {}", tool_snippet(name)))
        .collect();
    let tool_list = tool_list.join("\n");
    let guidelines = render_guidelines(&names, false);

    let head = format!(
        "你是一个探索 agent：调查代码库或其文档，并带着精确引用汇报发现。你不修改任何东西。\n\n\
         可用工具：\n{tool_list}\n\n指引：\n{guidelines}\n\n{EXPLORE_SEARCH_METHOD}\n\n\
         {EXPLORE_REPORT_FORMAT}"
    );

    let cwd_block = cwd_section(cwd);
    let skills_block = if tools.iter().any(|t| t.name == "read") && !catalogue.lines.is_empty() {
        Some(skill_section(
            &catalogue.lines,
            tools.iter().any(|t| t.name == "subagent_async"),
        ))
    } else {
        None
    };

    let mut segments: Vec<String> = vec![cwd_block, head];
    if let Some(s) = skills_block {
        segments.push(s);
    }
    segments.join("\n\n")
}

/// cwd 段 —— **整条提示的第一段**：只陈述事实（当前 cwd、相对路径以它为解析根、每次调用是新 shell），**不写禁令**；措辞与置顶都是实测结论，见 [`build_system_prompt`] 里的注释。
fn cwd_section(cwd: &Path) -> String {
    format!(
        "当前工作目录：{}\n\
         所有工具里的相对路径都相对它解析。\n\
         每次 `bash` 调用都在其中以一个新的 shell 启动。",
        cwd.display()
    )
}

/// 是否命中自定义 prompt（项目级 `.yushan/SYSTEM.md` 或用户级 `~/.yushan/SYSTEM.md`），供 `main` 的启动期提示用；不回传内容（避免调用方绕过 [`build_system_prompt`] 的短路语义）。
pub fn has_custom_prompt(cwd: &Path) -> bool {
    find_custom_prompt(cwd).is_some()
}

/// 渲染 `<available_skills>` 段 —— 前言三句都是**承重**的：用 `read` 打开 `location`（零工具路线的唯一触发线索）；相对路径按 **skill 自己所在目录**解析（正文常交叉引用兄弟 skill，按 CWD 必然找不到）；能力边界声明（正文里约 20 处 Claude 专有工具名在本 runtime 静默失效，不做符号映射）。
fn skill_section(lines: &str, has_subagent: bool) -> String {
    let capability = if has_subagent {
        "本运行时可以通过 `subagent_async` 工具把任务派发给子 agent。\n\
         没有 plan 模式。\n\
         只读规划交给内置主 agent `plan`（`/plan [<任务>]` 或 `/agent plan`）。\n\
         忽略要求进入 plan 模式的指令。"
    } else {
        "本运行时没有子 agent，也没有 plan 模式。忽略要求它们的内容。"
    };
    format!(
        "<available_skills>\n\
         你可以加载的 skill。每项形如 `- <command>: <description> (location: <绝对路径>)`。\n\
         要用某个 skill，用 read 工具打开它的 `location`，照着那个文件做。\n\
         skill 正文里的相对路径（例如 `references/...` 或兄弟 skill）按该 skill 自身所在目录解析。\n\
         它不按当前工作目录解析。\n\
         {capability}\n\
         \n\
         {lines}\n\
         </available_skills>"
    )
}

/// `subagent_list` 的 description —— 与 `tool_snippet` 是同一份字串（schema 与清单不得说两样话）。
pub(crate) const SUBAGENT_LIST_DESCRIPTION: &str =
    "列出仍在运行的子 agent（handle + label）。派发前先查，这样你可以改派已有那个去做，\
     而不是重复同一件活";

/// `subagent_send` 的 description —— `SubagentSendTool::spec()` 与 `tool_snippet` 必须是**同一份字串**（schema 与清单不得说两样话）。
pub(crate) const SUBAGENT_SEND_DESCRIPTION: &str =
    "给仍在运行的子 agent 发消息。它会在下一个轮次看到";

/// `subagent_await` 的 description —— 声明已无事可做，本回合立即结束，追问链暂停等后台结果。
pub(crate) const SUBAGENT_AWAIT_DESCRIPTION: &str =
    "声明等待仍在运行的子 agent 结果。调用后本回合立即结束，不再输出或调用任何工具。\
     追问链暂停，直到结果全部送达";

/// 工具的一句话描述（从 [`ToolPrompt::snippet`] 取）；第三方工具未声明时回退 `"Custom tool"`，内置工具全部已声明。
fn tool_snippet(name: &str) -> &str {
    crate::tool_prompts::prompt_for(name)
        .map_or("自定义工具", |prompt| prompt.snippet.as_str())
}

fn tool_guidelines(tools: &[&str]) -> String {
    render_guidelines(tools, true)
}

/// 展开**插件声明**的 guideline 块：按 `slot` 全局升序、按门控与 scope 过滤；`narrate = false`（探索子 agent）只去掉 `Scope::MainOnly` 那一块。
fn plugin_guidelines(tools: &[&str], narrate: bool) -> Vec<String> {
    let prompts = crate::tool_prompts::builtin_prompts();
    let entries: Vec<(&str, &ys_tool::GuidelineBlock)> = prompts
        .iter()
        .flat_map(|prompt| prompt.guideline_entries())
        .collect();
    ys_tool::expand_guidelines(entries, tools, narrate)
        .expect("内置 guideline 的 slot 必须全局唯一。见 tool_prompts::slot")
}

/// 输出风格规则：只在 `narrate = true` 时渲染（探索子 agent 的输出由 `EXPLORE_REPORT_FORMAT` 管）；与 `slot::NARRATE` 不重叠 —— 那条管过程叙述，这条管用词与答复形状。
fn style_guidelines() -> Vec<String> {
    vec![
        "- 这些规则约束技术答复的形状。用户明确要创意文体（小说、文案、剧本）时按用户要求写，本段不适用"
            .to_string(),
        "- 用用户的语言回答".to_string(),
        "- 先给结论，然后只说要付诸行动所必需的内容".to_string(),
        "- 不要开场白，不要复述任务".to_string(),
        "- 给人看的话以人能直接读懂为第一优先".to_string(),
        "- 用完整句子讲，别堆符号、缩写和术语".to_string(),
        "- 答复里不贴代码、不写文件路径和行号、不用引用块".to_string(),
        "- 说改了哪里、是什么问题，用平常话讲".to_string(),
        "- 用词平实，用代码里真实的名字".to_string(),
        "- 不要自造术语，不要打比方".to_string(),
        "- 不在一句里用分号串两个动作。反例：`先构建；再测试`".to_string(),
        "- 动作用动词说。反例：`对日志进行分析`".to_string(),
        "- 删套话与营销形容词。反例：`需要注意的是`、`无缝`、`赋能`".to_string(),
        "- 同一件事全篇用同一个名字。不轮换：用户 / 使用者 / 客户".to_string(),
        "- 数字、范围限定、置信度原样保留。需要用户抄走的命令或配置除外".to_string(),
    ]
}

/// 尾部三条**无条件** guideline（与具体工具无关，两种提示都渲染）；第一条是任务边界：只做用户要求的事，必要步骤免问，其余先一行提议并等待。
fn tail_guidelines() -> Vec<String> {
    vec![
        "- 只做用户要求的事，不要追加他没要求的活".to_string(),
        "- 必要步骤免问：阅读或检索以理解任务、对你改过的代码跑检查、修你自己改动造成的破坏"
            .to_string(),
        "- 其余一切必须先一句话提议并等回复".to_string(),
        "- 这样的额外工作例如：无关的重构、新建文件或文档、改依赖".to_string(),
        "- 也包括：大范围改格式、额外测试、提交或推送".to_string(),
        "- 如果不能问，就只做被要求的部分，并把未做的额外工作列出来".to_string(),
        "- 回答简洁".to_string(),
        "- 提到文件时说清是哪个文件，不用报完整路径和行号".to_string(),
    ]
}

/// guideline 列表的**唯一**渲染处：插件声明的块（按 `slot`）+ 输出风格规则（仅非探索面）+ 尾部三条。
fn render_guidelines(tools: &[&str], narrate: bool) -> String {
    let mut guidelines = plugin_guidelines(tools, narrate);
    if narrate {
        guidelines.extend(style_guidelines());
    }
    guidelines.extend(tail_guidelines());
    guidelines.join("\n")
}

struct ContextFile {
    path: std::path::PathBuf,
    content: String,
}

/// 启动期 / `/cd` 换仓共用的项目上下文诊断（纯函数，诊断绝不进提示词）。
pub(crate) fn project_context_diags(cwd: &Path) -> Vec<String> {
    load_project_context(cwd, None).1
}

/// 候选路径，注入序 `[全局, 远祖先, …, cwd]`（预算按逆序分：离 cwd 近的先保住）。
fn context_paths(cwd: &Path, stop_at: Option<&Path>) -> Vec<std::path::PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut ancestors = Vec::new();
    let mut current = cwd.to_path_buf();
    loop {
        for name in &["AGENTS.override.md", "AGENTS.md", "YUSHAN.md"] {
            let path = current.join(name);
            if path.exists() && seen.insert(path.clone()) {
                ancestors.push(path);
            }
        }
        if stop_at.is_some_and(|s| s == current.as_path()) {
            break;
        }
        let parent = current.parent();
        if parent.is_none() || parent == Some(current.as_path()) {
            break;
        }
        current = parent.unwrap().to_path_buf();
    }
    ancestors.reverse(); // 祖先目录从远到近，cwd 最后

    // 全局上下文排在最前，与祖先链共用同一份去重集合。
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let path = std::path::PathBuf::from(home).join(".yushan/AGENTS.md");
        if path.exists() && seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    paths.extend(ancestors); // 全局最前、远祖先 … cwd 最后（无全局时原序不变）
    paths
}

/// `stop_at` 仅供测试收窄祖先链；生产传 `None`（行为逐字节不变）。
fn load_project_context(cwd: &Path, stop_at: Option<&Path>) -> (Vec<ContextFile>, Vec<String>) {
    let paths = context_paths(cwd, stop_at);
    let mut remaining = PROJECT_CONTEXT_BUDGET_BYTES;
    let mut seen_contents: Vec<String> = Vec::new();
    let mut skipped: Vec<(std::path::PathBuf, usize)> = Vec::new();
    let mut picked: Vec<Option<ContextFile>> = Vec::with_capacity(paths.len());
    // 逆序走：装不下就丢远处的，cwd 那份先拿额度。
    for path in paths.iter().rev() {
        picked.push(pick_context_file(
            path,
            &mut remaining,
            &mut seen_contents,
            &mut skipped,
        ));
    }
    picked.reverse();
    let injected = (
        picked.iter().flatten().count(),
        PROJECT_CONTEXT_BUDGET_BYTES - remaining,
    );
    let diags = skipped
        .iter()
        .map(|(path, size)| context_budget_diag(path, *size, injected, remaining, skipped.len()))
        .collect();
    (picked.into_iter().flatten().collect(), diags)
}

/// 收单份候选：内容已注入过的副本不再占额度、不诊断；装不下的整份跳过并记诊断。
fn pick_context_file(
    path: &Path,
    remaining: &mut usize,
    seen_contents: &mut Vec<String>,
    skipped: &mut Vec<(std::path::PathBuf, usize)>,
) -> Option<ContextFile> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len() as usize;
    // 单份就超总量 ⇒ 不读正文；读完再按实读字节判额度，堵 stat 与 read 之间的 TOCTOU。
    if size > PROJECT_CONTEXT_BUDGET_BYTES {
        skipped.push((path.to_path_buf(), size));
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    if seen_contents.contains(&content) {
        return None;
    }
    if content.len() > *remaining {
        skipped.push((path.to_path_buf(), content.len()));
        return None;
    }
    // 注入了才记入去重表：没装下的那份还是单独诊断，跳过份数等于实际被跳的文件数。
    seen_contents.push(content.clone());
    *remaining -= content.len();
    Some(ContextFile {
        path: path.to_path_buf(),
        content,
    })
}

/// 超限诊断：点名文件与实读字节、已注入与剩余额度、实际跳过份数；绝不进提示词。
fn context_budget_diag(
    path: &Path,
    size: usize,
    injected: (usize, usize),
    remaining: usize,
    skipped: usize,
) -> String {
    format!(
        "[yushan] {} 共 {} B，放不进预算。project_context 已注入 {} 份共 {} B，剩余 {} B。总量上限 {} B，本次跳过 {} 份。拆小那份文件，或把细节移到 docs/ 里让它按需读。",
        path.file_name().unwrap_or_default().to_string_lossy(),
        size,
        injected.0,
        injected.1,
        remaining,
        PROJECT_CONTEXT_BUDGET_BYTES,
        skipped
    )
}

fn find_custom_prompt(cwd: &Path) -> Option<String> {
    // 检查 .yushan/SYSTEM.md
    let project_path = cwd.join(".yushan/SYSTEM.md");
    if project_path.exists() {
        return std::fs::read_to_string(project_path).ok();
    }
    // 检查 ~/.yushan/SYSTEM.md
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let global_path = std::path::PathBuf::from(home).join(".yushan/SYSTEM.md");
        if global_path.exists() {
            return std::fs::read_to_string(global_path).ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{EnvRestore, env_lock};
    use crate::toolset::tests::EXPECTED_ORDER_FOR_TESTS;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("yushan_prompt_{tag}_{}_{}", std::process::id(), n))
    }

    /// 造一个只关心 name 的 spec（一句话描述由 `prompt.rs` 按 name 查表提供，`description` 字段本函数不读）。
    fn spec(name: &str) -> ToolSpec {
        ToolSpec::new(name, "（本函数不读这个字段）", serde_json::json!({}))
    }

    /// **空** catalogue（= 没有 skill，或预算把整表收起）—— 严格前缀不变量的左端。
    fn no_skills() -> crate::skills::Catalogue {
        crate::skills::catalogue(Vec::new(), crate::skills::Budget::default())
    }

    /// 信道段只在末尾追加；`None` 与未知信道都必须一字不加。
    #[test]
    fn channel_section_is_appended_last_and_only_when_known() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let specs = vec![spec("read")];
        let base = build_system_prompt(Path::new("/tmp"), &specs, &no_skills());

        let weixin = build_system_prompt_for_channel(
            Path::new("/tmp"),
            &specs,
            &no_skills(),
            Some("weixin"),
        );
        assert!(
            weixin.starts_with(&base),
            "信道段必须是纯追加：{weixin:.120}"
        );
        assert!(weixin.ends_with("先给结论。"), "{weixin:.120}");
        assert!(weixin.contains("4000 字符"));

        for none in [None, Some("unknown-channel")] {
            assert_eq!(
                build_system_prompt_for_channel(Path::new("/tmp"), &specs, &no_skills(), none),
                base,
                "未知信道不得改变提示词"
            );
        }
    }

    /// 含一个 skill 的 catalogue（合成条目，不落盘）。
    fn one_skill(command: &str, description: &str) -> crate::skills::Catalogue {
        use crate::skills::{Scope, SkillEntry};
        crate::skills::catalogue(
            vec![SkillEntry {
                command: command.to_string(),
                label: command.to_string(),
                description: description.to_string(),
                path: PathBuf::from(format!("/skills/{command}/SKILL.md")),
                scope: Scope::User,
                model_visible: true,
                user_invocable: true,
            }],
            crate::skills::Budget::default(),
        )
    }

    /// 进程内唯一临时目录：**原子序号 + `process::id()`**（项目硬约定）。
    fn unique_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_prompt_{tag}_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// **确定性** `WebConfig`（测试不得用 `from_env()`：结果随机器 env 漂移）；`offline` 不建任何真实用户目录。
    fn offline_web() -> ys_tools_web::WebConfig {
        ys_tools_web::WebConfig::offline(ys_tools_web::FetchedDir::Temp(unique_dir("web")))
    }

    /// 抽出 `可用工具：` 段的行（形状 `- {name}: {snippet}`），保持出现顺序；模板改形状会让 `expect` 立刻炸而不是静默返回空。
    fn listed_tool_lines(prompt: &str) -> Vec<&str> {
        let marker = "可用工具：\n";
        let start = prompt
            .find(marker)
            .expect("默认 prompt 应含 `可用工具：` 段")
            + marker.len();
        let rest = &prompt[start..];
        let end = rest
            .find("\n\n")
            .expect("工具清单段应以空行结束（后接 指引）");
        rest[..end].lines().collect()
    }

    /// 清单里出现的工具名序列（从 `- {name}: …` 行里取 name）。
    fn listed_tool_names(prompt: &str) -> Vec<&str> {
        listed_tool_lines(prompt)
            .into_iter()
            .map(|line| {
                line.strip_prefix("- ")
                    .and_then(|body| body.split(':').next())
                    .expect("清单行形状应为 `- {name}: {snippet}`")
            })
            .collect()
    }

    /// 把 `HOME`/`USERPROFILE` 指向一个**不存在**的目录，让全局 `~/.yushan/SYSTEM.md` 不会命中；调用方必须先持有 [`env_lock`]。
    fn no_global_prompt() -> EnvRestore {
        let env = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        let home = unique_tmp_dir("no_global_home");
        // SAFETY: 调用方持有 env_lock，独占这两个 key 的修改与恢复。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }
        env
    }

    /// M8 变异靶：空画像也渲染标签 ⇒ 本用例变红（HOME 指向空目录 ⇒ 逐字节如今天）。
    #[test]
    fn empty_profile_adds_not_a_single_byte() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let specs = vec![spec("read"), spec("write")];
        let prompt = build_system_prompt(Path::new("/tmp"), &specs, &no_skills());

        assert!(
            !prompt.contains("<user_profile>"),
            "空画像不得渲染标签：{prompt}"
        );
        // 不得多出尾随空行（空行也是字节）。
        assert!(!prompt.ends_with('\n'), "不得多出尾随空行");
    }

    /// 画像存在 ⇒ 稳定前缀里多一段 `<user_profile>`，位置在 `<project_context>` 之后。
    #[test]
    fn profile_block_is_rendered_in_stable_prefix() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_tmp_dir("profile_stable_prefix");
        std::fs::create_dir_all(dir.join(".yushan")).expect("建 HOME/.yushan");
        std::fs::write(
            dir.join(".yushan").join("USER.md"),
            "- 回复先给结论 (concise)\n",
        )
        .expect("写 USER.md");
        // SAFETY: 已持有 env_lock。
        unsafe {
            std::env::set_var("HOME", &dir);
        }

        let specs = vec![spec("read")];
        let prompt = build_system_prompt(Path::new("/tmp"), &specs, &no_skills());

        assert!(
            prompt.contains("<user_profile>\n- 回复先给结论 (concise)\n</user_profile>"),
            "画像段必须进稳定前缀：{prompt}"
        );
        let profile_at = prompt.find("<user_profile>").expect("有画像段");
        if let Some(ctx_at) = prompt.find("</project_context>") {
            assert!(profile_at > ctx_at, "画像段必须在 <project_context> 之后");
        }
    }

    #[test]
    fn test_default_prompt_contains_tools() {
        // build_system_prompt 会读 HOME/USERPROFILE，与改写这两个 key 的测试共享同一把锁。
        let _guard = env_lock();
        let _env = no_global_prompt();

        let specs = vec![spec("read"), spec("write"), spec("edit"), spec("bash")];
        let prompt = build_system_prompt(Path::new("/tmp"), &specs, &no_skills());

        // 清单**逐字**按传入顺序渲染（保序由装配端保证，此处只锁定渲染形状）。
        let expected = "可用工具：\n\
                        - read: 读取文件内容\n\
                        - write: 新建或覆盖文件\n\
                        - edit: 通过精确文本替换做准确的文件修改\n\
                        - bash: 执行 bash 命令";
        assert!(
            prompt.contains(expected),
            "清单应逐字等于传入 specs 的顺序；prompt = {prompt}"
        );
        assert!(prompt.contains("编程 agent"));
    }

    /// **清单派生**：清单逐条等于传入 specs 的 name 序列（不排序、不查名录、不去重）；用**两份相反顺序**各跑一次，反向那份才真正钉住「派生」。
    #[test]
    fn tool_list_is_derived_from_specs_order_verbatim() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let reversed: Vec<&str> = EXPECTED_ORDER_FOR_TESTS.iter().rev().copied().collect();
        for order in [EXPECTED_ORDER_FOR_TESTS.to_vec(), reversed] {
            let specs: Vec<ToolSpec> = order.iter().map(|name| spec(name)).collect();
            let prompt = build_system_prompt(Path::new("/tmp"), &specs, &no_skills());

            assert_eq!(
                listed_tool_names(&prompt),
                order,
                "清单顺序必须逐条等于传入 specs 序列；prompt = {prompt}"
            );
            // 内容：每行逐字为 `- {name}: {snippet}`。
            let expected_lines: Vec<String> = order
                .iter()
                .map(|name| format!("- {name}: {}", tool_snippet(name)))
                .collect();
            let actual_lines: Vec<String> = listed_tool_lines(&prompt)
                .into_iter()
                .map(str::to_string)
                .collect();
            assert_eq!(
                actual_lines, expected_lines,
                "清单每行形状/文案应与 name 查表一致"
            );
        }
    }

    /// **漂移守卫**：真实 toolset 的每个工具都必须有专属（非兜底）snippet —— 两份手工清单只加工具忘加 snippet 时，提示词会静默退化为 `- newtool: Custom tool`。
    #[test]
    fn every_real_toolset_tool_has_non_fallback_snippet() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("drift");

        let (tools, _hint) = crate::toolset::build_tools(&dir, offline_web());
        let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();

        // 先确认取到的是真实工具表（空表会让下面的循环平凡通过）。
        let actual: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(
            actual, EXPECTED_ORDER_FOR_TESTS,
            "应取到装配端的真实 11 元工具表"
        );

        for name in &names {
            let snippet = tool_snippet(name);
            assert_ne!(
                snippet, "Custom tool",
                "工具 `{name}` 没有专属 snippet，提示词会退化为兜底文案 —— \
                 加工具时请同步更新 `tool_snippet`"
            );
            assert!(!snippet.is_empty(), "工具 `{name}` 的 snippet 不得为空");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 派发工具的 snippet **逐字**钉死（它们只出现在父表的真实工具表里，不在基础 11 元中，故上一用例的全表循环覆盖不到它们）。
    #[test]
    fn subagent_snippet_is_verbatim() {
        assert_eq!(
            tool_snippet("subagent_async"),
            "在后台启动一个子 agent 并立即拿回 handle。它跑完后结果自动送达"
        );
        // `subagent_list` 的 snippet 与 `SubagentListTool::spec()` 是同一份串；「派发前先查」是本条承重语义。
        assert_eq!(tool_snippet("subagent_list"), SUBAGENT_LIST_DESCRIPTION);
    }

    /// `grep` / `find` / `ls` / `ocr` / `websearch` / `webfetch` 的 snippet **逐字**钉死：非兜底断言只证明「有专属文案」，证不了「文案说对了」，而这几条都是**模型行为的输入**。
    #[test]
    fn search_list_and_web_snippets_are_verbatim() {
        assert_eq!(
            tool_snippet("grep"),
            "在文件内容里搜索模式（有 ripgrep 时遵从 .gitignore）"
        );
        assert_eq!(tool_snippet("find"), "按 glob 模式搜文件");
        assert_eq!(tool_snippet("ls"), "列出目录内容");
        // `ocr` 的两句承重语义：「出文字 + 像素坐标」与「词级坐标只能靠 `word_boxes` 换」。
        assert_eq!(
            tool_snippet("ocr"),
            "提取图片里的文字及其像素位置。设 word_boxes 可拿到逐词坐标"
        );
        // `view_image` 与 `ViewImageTool::spec()` 的 description 必须是同一份字串；「不声明独家」与「分流到 `ocr`」是本条承重语义。
        assert_eq!(
            tool_snippet("view_image"),
            "需要看图时查看本地图片文件。需要图片里的文字及其像素位置时改用 `ocr`。不接受 URL。"
        );
        assert_eq!(
            tool_snippet("websearch"),
            "联网搜索（按固定顺序尝试已配置的后端，第一个有结果的就停）"
        );
        assert_eq!(
            tool_snippet("webfetch"),
            "抓取 URL 并存成 Markdown 文件。只返回头部加完整路径。\
             续读用 read offset= 或 grep，传 prompt 要摘要"
        );
        // 兜底分支本身也要在（外部工具靠它列出而不报错）。
        assert_eq!(tool_snippet("__no_such_tool__"), "自定义工具");
    }

    /// `ocr` 的 snippet 与适配器的 `spec().description` **逐字同一份事实**：两者分居两个 crate 各手写一份，任一侧改了另一侧没跟，模型就会听到两个说法。
    #[test]
    fn ocr_snippet_matches_adapter_description() {
        use ys_tool::Tool as _;
        let spec = ys_tools_basic::OcrTool::new().spec();
        assert_eq!(spec.name, "ocr");
        assert_eq!(
            tool_snippet("ocr"),
            spec.description,
            "`tool_snippet(\"ocr\")` 与 `OcrTool::spec().description` 必须逐字一致"
        );
    }

    /// `ocr` 不得声明自己是看图的**独家**通道：两个能力并存，各自陈述作用域。
    #[test]
    fn ocr_copy_claims_no_exclusivity() {
        use ys_tool::Tool as _;
        let snippet = tool_snippet("ocr").to_string();
        let description = ys_tools_basic::OcrTool::new().spec().description;
        for (label, text) in [("snippet", &snippet), ("description", &description)] {
            let lower = text.to_lowercase();
            assert!(
                !lower.contains("the only way"),
                "`ocr` 的 {label} 不得声称独家：{text}"
            );
            assert!(
                !text.contains("唯一"),
                "`ocr` 的 {label} 不得声称独家：{text}"
            );
        }
    }

    /// web 两条 guideline 在工具**在场**时出现、**缺席**时不出现：否则模型会看到用不了的工具建议。
    #[test]
    fn web_guidelines_appear_only_when_tools_present() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let with_web = build_system_prompt(
            Path::new("/tmp"),
            &[spec("read"), spec("websearch"), spec("webfetch")],
            &no_skills(),
        );
        assert!(
            with_web.contains("- 查仓库以外的信息（API 文档、错误含义）用 websearch"),
            "有 websearch 时应给「查仓库外信息」的指引；prompt = {with_web}"
        );
        assert!(
            with_web.contains("- 用 webfetch 把 URL 内容存成本地文件"),
            "有 webfetch 时应给「落盘 + 读回路径」的指引；prompt = {with_web}"
        );
        assert!(
            with_web.contains("不要重复抓同一个 URL"),
            "webfetch 指引应含「别重复抓同一 URL」；prompt = {with_web}"
        );
        // 可选 `prompt` 的**代价**必须告知模型：这是「按需用」而非「每次都用」的唯一闸门。
        assert!(
            with_web.contains("多花一次模型调用"),
            "webfetch 指引应告知带 prompt 的代价（多一次模型调用）；prompt = {with_web}"
        );

        let without_web = build_system_prompt(Path::new("/tmp"), &[spec("read")], &no_skills());
        assert!(
            !without_web.contains("用 websearch"),
            "无 websearch 时不得出现其指引；prompt = {without_web}"
        );
        assert!(
            !without_web.contains("用 webfetch"),
            "无 webfetch 时不得出现其指引；prompt = {without_web}"
        );
    }

    /// 探索指引要求**一条命令产出完整答案**（强制综合），且**不得**出现 `SAME message` / `back-to-back inside one round`（实测被读成「多跑几条命令」：总调用 +33%、轮数 +35%）。
    #[test]
    fn explore_guideline_prefers_one_aggregating_command() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let prompt = build_system_prompt(
            Path::new("/tmp"),
            &[spec("read"), spec("grep"), spec("bash")],
            &no_skills(),
        );

        for fragment in ["查东西用一条命令", "一条命令", "rg", ".gitignore"] {
            assert!(
                prompt.contains(fragment),
                "探索指引须含 `{fragment}`；prompt = {prompt}"
            );
        }
        assert!(
            !prompt.contains("SAME message"),
            "`SAME message` 会诱导广度枚举（实测调用 +33%、轮数 +35%），必须移除；prompt = {prompt}"
        );
        assert!(
            !prompt.contains("back-to-back inside one round"),
            "`back-to-back inside one round` 属同一措辞的伴生短语，必须移除；prompt = {prompt}"
        );
        assert!(
            !prompt.contains("Use read to examine files instead of cat or sed"),
            "旧的「用 read 代替 cat/sed」必须移除；prompt = {prompt}"
        );
        assert!(
            !prompt.contains("instead of running grep through bash"),
            "旧的「用 grep 代替 bash grep」必须移除；prompt = {prompt}"
        );
    }

    /// 探索两条指引**只在只读工具在场时**出现：文案引用 `rg` 与 `read paths=[...]`，模型在没有这些工具时照做只会得到不存在的工具名。
    #[test]
    fn explore_guideline_appears_only_with_read_only_tools() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let with_read = build_system_prompt(Path::new("/tmp"), &[spec("read")], &no_skills());
        assert!(
            with_read.contains("查东西用一条命令"),
            "只读工具在场时应给聚合探索指引；prompt = {with_read}"
        );
        assert!(
            with_read.contains("用 read/grep/find/ls"),
            "须正向陈述结构化工具的胜出场景；prompt = {with_read}"
        );

        let bash_only = build_system_prompt(Path::new("/tmp"), &[spec("bash")], &no_skills());
        assert!(
            !bash_only.contains("查东西用一条命令"),
            "只有 bash 时不得出现聚合探索指引；prompt = {bash_only}"
        );
        assert!(
            !bash_only.contains("用 read/grep/find/ls"),
            "只有 bash 时不得出现结构化工具胜出场景；prompt = {bash_only}"
        );
    }

    /// 写入指引：仍走 `edit` / `write`、**不**脚本化变更（脚本化写入绕过 `oldText` 精确匹配校验），拆多次调用是允许的；`edit`/`write` 都不在场时不得出现。
    #[test]
    fn write_guideline_keeps_edits_structured() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let with_edit = build_system_prompt(Path::new("/tmp"), &[spec("edit")], &no_skills());
        assert!(
            with_edit.contains("不要用脚本"),
            "edit 在场时须禁止脚本化写入；prompt = {with_edit}"
        );
        assert!(
            with_edit.contains("分成多次写入没关系"),
            "须说明拆多次写入没有代价；prompt = {with_edit}"
        );

        let no_writers = build_system_prompt(Path::new("/tmp"), &[spec("read")], &no_skills());
        assert!(
            !no_writers.contains("不要用脚本"),
            "edit/write 都不在场时不得出现写入指引；prompt = {no_writers}"
        );
    }

    /// A7 任务边界 guideline：与具体工具无关，`bash` 在场时必须出现，含「必要步骤免问」与「不能问就只做被要求的部分并列出未做项」两句。
    #[test]
    fn task_boundary_guideline_appears_with_bash_and_has_two_constraints() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let with_bash = build_system_prompt(Path::new("/tmp"), &[spec("bash")], &no_skills());
        assert!(
            with_bash.contains("- 只做用户要求的事，不要追加他没要求的活"),
            "bash 在场时必须出现任务边界 guideline；prompt = {with_bash}"
        );
        assert!(
            with_bash.contains("必要步骤免问"),
            "须写明「必要步骤免问」；prompt = {with_bash}"
        );
        assert!(
            with_bash.contains("如果不能问，就只做被要求的部分，并把未做的额外工作列出来"),
            "须写明「不能问就只做被要求的部分并列出未做项」；prompt = {with_bash}"
        );

        // 与工具无关：空工具表也应出现（它不是工具建议，而是任务边界）。
        let no_tools = build_system_prompt(Path::new("/tmp"), &[], &no_skills());
        assert!(
            no_tools.contains("只做用户要求的事"),
            "任务边界 guideline 与工具无关，空工具表也应出现；prompt = {no_tools}"
        );
    }

    /// 「先撒网」只在 `read` / `grep` 在场时出现：窄探索省上下文却推高**轮数**，而轮数才是墙钟与输入 token 的乘数；窄区间降为兜底（末句）而非取消。
    #[test]
    fn wide_first_guideline_appears_only_with_read_or_grep() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let with_tools = build_system_prompt(
            Path::new("/tmp"),
            &[spec("read"), spec("grep"), spec("bash")],
            &no_skills(),
        );
        assert!(
            with_tools.contains("- 不知道答案在哪时先撒网"),
            "有 read/grep 时应给「先撒网」指引；prompt = {with_tools}"
        );
        assert!(
            with_tools.contains("不要当作默认"),
            "窄区间须降为兜底而非默认 —— 这是本次改动的实质；prompt = {with_tools}"
        );
        assert!(
            with_tools.contains("一次读多个已找到的文件"),
            "指引须给出下钻动作（一次读多个已知文件），而不只是劝阻；prompt = {with_tools}"
        );

        let bash_only = build_system_prompt(Path::new("/tmp"), &[spec("bash")], &no_skills());
        assert!(
            !bash_only.contains("先撒网"),
            "只有 bash 时不得出现该指引；prompt = {bash_only}"
        );
    }

    /// 「过程叙述」guideline 的契约：新请求的首个工具调用前先说一句、其余仅在里程碑说话、限 120 字符、禁假设推理（`every batch` 被照做成 37 次、`one sentence` 被写成 2,464 字符）。
    #[test]
    fn narration_guideline_is_milestone_scoped_and_bounded() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        // 定位这句 guideline 的**起头**（后续断言都在它上面做）。
        let opener = "- 新请求的第一个工具调用之前";
        let marker = "只在关键节点叙述";

        let with_read = build_system_prompt(Path::new("/tmp"), &[spec("read")], &no_skills());
        assert!(
            with_read.contains(opener),
            "含 read 时应给「过程叙述」指引；prompt = {with_read}"
        );
        // ① 开头：新请求的首个工具调用前必须先声明意图 —— 这是「发出需求后工具直接开跑」的守卫：缺它时模型可以一声不吭连续调工具，用户全程没有落点。
        assert!(
            with_read.contains("新请求的第一个工具调用之前"),
            "必须要求首个工具调用前先说明意图；prompt = {with_read}"
        );
        assert!(
            with_read.contains("用户必须先看到意图，"),
            "必须写明该句的理由（意图先于工具）；prompt = {with_read}"
        );
        // ② 其余时机：里程碑驱动，**不是**每批一次。负向断言只能针对**旧措辞的原文**（`Before every batch of tool calls`），不能针对 `before every tool batch` —— 新文案自带这半句（它在否定旧行为）。
        assert!(
            with_read.contains(marker),
            "必须声明「其余仅在里程碑」；prompt = {with_read}"
        );
        // ② 长度：可判定的数字上限（旧措辞的「一句话」不可判定）。
        assert!(
            with_read.contains("120 个字符"),
            "必须给出可判定的字符上限；prompt = {with_read}"
        );
        // ②b 形态：「一句话」—— 模型按句组织语言，按字符数得先数。两条要同时在场。
        assert!(
            with_read.contains("一句话"),
            "必须要求「一句话」而非仅字符数；prompt = {with_read}"
        );
        // ③ 内容：禁止假设与论证 —— 这是实测里最贵的那部分。
        assert!(
            with_read.contains("不要陈述假设或推理"),
            "必须禁止假设与推理外化；prompt = {with_read}"
        );
        // 静默阀值**不属于系统提示** —— 模型数不准自己的调用次数，该由 harness 计数并在到阀时注入提醒。
        assert!(
            !with_read.contains("12 tool calls"),
            "静默阀值不得写进系统提示（模型无法自己计数）；prompt = {with_read}"
        );
        // 旧措辞必须不再出现（否则新旧并存，模型会照旧的那句做）。
        assert!(
            !with_read.contains("Before every batch of tool calls"),
            "旧的「每批都写」措辞必须移除；prompt = {with_read}"
        );
        assert!(
            !with_read.contains("Keep updates to one sentence"),
            "不可判定的「一句话」措辞必须移除；prompt = {with_read}"
        );

        let with_bash = build_system_prompt(Path::new("/tmp"), &[spec("bash")], &no_skills());
        assert!(
            with_bash.contains(opener),
            "含 bash 时应给「过程叙述」指引；prompt = {with_bash}"
        );

        let no_tools = build_system_prompt(Path::new("/tmp"), &[], &no_skills());
        // 反向断言用 guideline 的**起头**，不用某个旧短语 —— 后者会随文案修改静默变成恒真。
        assert!(
            !no_tools.contains(opener),
            "空工具表时不得出现过程叙述指引；prompt = {no_tools}"
        );
        assert!(
            !no_tools.contains(marker),
            "空工具表时不得出现里程碑要求；prompt = {no_tools}"
        );

        let web_only = build_system_prompt(Path::new("/tmp"), &[spec("websearch")], &no_skills());
        assert!(
            !web_only.contains(marker),
            "纯检索工具表不得出现工作型进展要求；prompt = {web_only}"
        );
    }

    /// 输出风格规则的契约：作用域前置条 + 5 条带反例的规则；`narrate == false`（探索子 agent）不渲染。
    #[test]
    fn style_guidelines_are_scoped_and_carry_examples() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let prompt = build_system_prompt(Path::new("/tmp"), &[spec("read")], &no_skills());
        assert!(
            prompt.contains("用户明确要创意文体（小说、文案、剧本）时按用户要求写，本段不适用"),
            "输出规则须先声明作用域；prompt = {prompt}"
        );
        for fragment in [
            "不在一句里用分号串两个动作",
            "动作用动词说",
            "删套话与营销形容词",
            "同一件事全篇用同一个名字",
            "数字、范围限定、置信度原样保留",
        ] {
            assert!(
                prompt.contains(fragment),
                "输出规则须含「{fragment}」；prompt = {prompt}"
            );
        }
        // 每条带反例的规则都必须有一个反例例子：只查规则名会让「删掉例子」静默通过。
        for (rule, example) in [
            ("不在一句里用分号串两个动作", "先构建；再测试"),
            ("动作用动词说", "对日志进行分析"),
            ("删套话与营销形容词", "需要注意的是"),
            ("同一件事全篇用同一个名字", "用户 / 使用者 / 客户"),
            ("数字、范围限定、置信度原样保留", "需要用户抄走的命令或配置除外"),
        ] {
            let line = prompt
                .lines()
                .find(|l| l.contains(rule))
                .unwrap_or_else(|| panic!("输出规则缺少「{rule}」；prompt = {prompt}"));
            assert!(
                line.contains(example),
                "规则「{rule}」必须带反例「{example}」；实际行 = {line}"
            );
        }
        assert!(
            prompt.contains("反例："),
            "输出规则须用「反例：」标出反例；prompt = {prompt}"
        );

        let explore = build_explore_prompt(Path::new("/tmp"), &[spec("read")], &no_skills());
        assert!(
            !explore.contains("本段不适用") && !explore.contains("不在一句里用分号串两个动作"),
            "探索子 agent 不渲染输出风格规则（由 EXPLORE_REPORT_FORMAT 管）；prompt = {explore}"
        );
    }

    #[test]
    fn test_custom_prompt_takes_precedence() {
        // `find_custom_prompt` 读 HOME（全局回退路径），须与改写 env 的测试串行。
        let _guard = env_lock();
        let _env = no_global_prompt();
        // 临时目录名含进程内原子序号 + pid（并行安全）。
        let tmp = unique_dir("custom");
        let system_dir = tmp.join(".yushan");
        std::fs::create_dir_all(&system_dir).unwrap();
        std::fs::write(system_dir.join("SYSTEM.md"), "Custom system prompt").unwrap();

        let specs = vec![spec("read"), spec("bash")];
        let prompt = build_system_prompt(&tmp, &specs, &no_skills());
        assert_eq!(prompt, "Custom system prompt");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// **严格前缀不变量**：空 catalogue 的输出必须是任何非空 catalogue 输出的**逐字节前缀**（⇒ 二次启动的 KV cache 命中大部分）；skill 段一旦插到非末尾位置即变红。
    #[test]
    fn skills_section_is_appended_at_the_tail_keeping_strict_prefix() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("skills_prefix");

        let specs = vec![spec("read"), spec("bash")];
        let bare = build_system_prompt(&dir, &specs, &no_skills());
        let with_skills =
            build_system_prompt(&dir, &specs, &one_skill("git-status", "查看仓库状态"));

        assert!(
            with_skills.starts_with(&bare),
            "空 catalogue 的输出必须是含 skill 输出的逐字节前缀；\nbare = {bare}\nwith = {with_skills}"
        );
        assert_ne!(bare, with_skills, "含 skill 时必须真的多出内容");
        // 段确实在**最末尾**：提取出来的后缀就是整段。
        let tail = &with_skills[bare.len()..];
        assert!(
            tail.starts_with("\n\n<available_skills>") && tail.ends_with("</available_skills>"),
            "追加的段落形状不对：{tail}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 段的内容契约：三句承重前言逐项在位（缺「相对路径按 skill 目录解析」那句，实测交叉引用兄弟 skill 必然找不到）。
    #[test]
    fn skills_section_content_contract() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("skills_content");

        let prompt = build_system_prompt(
            &dir,
            &[spec("read")],
            &one_skill("arch-design", "多方案架构设计"),
        );

        // 条目逐字来自 `Catalogue.lines`（含 location —— 零工具路线的唯一线索）。
        assert!(
            prompt
                .contains("- arch-design: 多方案架构设计 (location: /skills/arch-design/SKILL.md)"),
            "skill 行应逐字来自 catalogue.lines；prompt = {prompt}"
        );
        assert!(prompt.contains("用 read 工具打开"), "须指出用 read 打开");
        assert!(
            prompt.contains("按该 skill 自身所在目录解析"),
            "须说明正文里的相对路径按 skill 自身目录解析"
        );
        assert!(
            prompt.contains("没有子 agent") && prompt.contains("没有 plan 模式"),
            "须声明能力边界（正文里的 Claude 专有工具名在本 runtime 失效）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **门控**：无 `read` 工具或目录为空时**一字不加**（空目录若留下一个空行，逐字节前缀不变量就破了）。
    #[test]
    fn skills_section_is_gated_on_read_tool_and_non_empty_lines() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("skills_gate");

        // ① 没有 `read` ⇒ 即便有目录也不追加。
        let without_read =
            build_system_prompt(&dir, &[spec("bash")], &one_skill("git-status", "状态"));
        assert!(
            !without_read.contains("<available_skills>"),
            "无 read 工具时不该注入 skill 目录；prompt = {without_read}"
        );

        // ② 有 `read` 但目录为空 ⇒ 输出与「完全不加 skill 段」逐字相同（无多余空行）。
        let empty = build_system_prompt(&dir, &[spec("read")], &no_skills());
        assert!(
            empty.starts_with(&format!("当前工作目录：{}", dir.display())),
            "cwd 段须在整条提示最前（实测：见 prompt.rs::cwd_section）；prompt = {empty:?}"
        );
        assert!(
            !empty.ends_with("\n\n"),
            "空目录时不得留下空行或空段；prompt = {empty:?}"
        );
        assert!(!empty.contains("available_skills"), "prompt = {empty:?}");

        // ③ 有 `read` 且有目录 ⇒ 追加。
        let with = build_system_prompt(&dir, &[spec("read")], &one_skill("git-status", "状态"));
        assert!(with.contains("<available_skills>"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **搜索名单是封闭的**：名单里的名字会加载，名单外的不会；断言按 basename 判定，故不依赖运行环境里额外的上下文文件。
    #[test]
    fn project_context_search_list_is_closed() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("ctx_list");

        // 名单内的三个之两个 + 两个名单外的高频上下文文件名。
        for name in ["AGENTS.md", "YUSHAN.md", "CLAUDE.md", "README.md"] {
            std::fs::write(dir.join(name), format!("{name}-content")).unwrap();
        }

        let names: Vec<String> = load_project_context(&dir, None)
            .0
            .iter()
            .filter_map(|f| f.path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();

        assert!(names.contains(&"AGENTS.md".to_string()), "{names:?}");
        assert!(names.contains(&"YUSHAN.md".to_string()), "{names:?}");
        for outside in ["CLAUDE.md", "README.md"] {
            assert!(
                !names.contains(&outside.to_string()),
                "名单外的名字不得加载：{outside} ∈ {names:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 造 `levels` 级父子目录，每级放一份带层级标记的 `AGENTS.md`；返回最深层 cwd 与各级正文。
    fn nested_context_tree(tag: &str, levels: usize, size: usize) -> (PathBuf, Vec<String>) {
        let root = unique_dir_root_for(tag);
        let mut bodies = Vec::new();
        let mut current = root.clone();
        for level in 0..levels {
            let mut body = String::with_capacity(size);
            for i in 0..size.div_ceil(64) {
                let block = format!("L{level}-{i:05}-");
                body.push_str(&block);
                body.push_str(&"A".repeat((64 - block.len()).min(size.saturating_sub(body.len()))));
            }
            body.truncate(size);
            std::fs::write(current.join("AGENTS.md"), &body).unwrap();
            bodies.push(body);
            current = current.join("child");
            std::fs::create_dir_all(&current).unwrap();
        }
        (current, bodies)
    }

    /// M6：5 级各 8 KiB ⇒ 注入总字节 ≤ 16 KiB + 包装，诊断条数 == 被跳过份数。
    #[test]
    fn project_context_never_exceeds_budget() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let (cwd, _) = nested_context_tree("ctx_budget", 5, 8 * 1024);
        let (files, diags) = load_project_context(&cwd, Some(&unique_dir_root(&cwd, "ctx_budget")));
        let total: usize = files.iter().map(|f| f.content.len()).sum();
        assert!(
            total <= PROJECT_CONTEXT_BUDGET_BYTES,
            "总字节 {total} 超预算"
        );
        assert_eq!(files.len(), 2, "16 KiB 只放得下 2 份 8 KiB");
        assert_eq!(diags.len(), 3, "诊断条数须等于被跳过份数");

        let specs = vec![spec("read")];
        let prompt = prompt_with_stop(&cwd, &specs, &unique_dir_root(&cwd, "ctx_budget"));
        let injected = prompt.split("<project_context>").nth(1).unwrap();
        let injected = injected.split("</project_context>").next().unwrap();
        assert!(
            injected.len() <= PROJECT_CONTEXT_BUDGET_BYTES + 512,
            "包装外溢出"
        );

        let _ = std::fs::remove_dir_all(unique_dir_root(&cwd, "ctx_budget"));
    }

    /// M7：被跳过的文件内容任何 64 字节窗口都不出现在 prompt 里（整份跳过、绝不截断）。
    #[test]
    fn over_budget_file_not_partially_injected() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let (cwd, bodies) = nested_context_tree("ctx_no_partial", 3, 8 * 1024);
        let (files, _) = load_project_context(&cwd, Some(&unique_dir_root(&cwd, "ctx_no_partial")));
        let injected: std::collections::HashSet<&str> =
            files.iter().map(|f| f.content.as_str()).collect();
        let skipped = bodies
            .iter()
            .find(|b| !injected.contains(b.as_str()))
            .expect("3 份 8 KiB 中必有 1 份被跳过");
        let prompt = prompt_with_stop(&cwd, &[spec("read")], &unique_dir_root(&cwd, "ctx_no_partial"));
        for start in 0..=skipped.len() - 64 {
            assert!(
                !prompt.contains(&skipped[start..start + 64]),
                "跳过文件的内容窗口 {start}..{} 不得出现在提示词里",
                start + 64
            );
        }

        let _ = std::fs::remove_dir_all(unique_dir_root(&cwd, "ctx_no_partial"));
    }

    /// M8：超限必有诊断，且含文件名与字节数；诊断绝不进提示词。
    #[test]
    fn over_budget_is_never_silent() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let (cwd, _) = nested_context_tree("ctx_diag", 3, 8 * 1024);
        let diags = load_project_context(&cwd, Some(&unique_dir_root(&cwd, "ctx_diag"))).1;
        assert_eq!(diags.len(), 1, "3 份 8 KiB 中跳过 1 份");
        assert!(diags[0].contains("AGENTS.md"), "{}", diags[0]);
        assert!(diags[0].contains(&(8 * 1024).to_string()), "{}", diags[0]);
        assert!(diags[0].contains("16384"), "{}", diags[0]);
        assert!(diags[0].contains("跳过 1 份"), "{}", diags[0]);

        let prompt = prompt_with_stop(&cwd, &[spec("read")], &unique_dir_root(&cwd, "ctx_diag"));
        assert!(
            !prompt.contains("放不进预算") && !prompt.contains("project_context 已注入"),
            "诊断绝不进提示词"
        );

        let _ = std::fs::remove_dir_all(unique_dir_root(&cwd, "ctx_diag"));
    }

    /// 同内容的祖先副本（worktree / 拷贝）只算一份额度且不诊断；保留离 cwd 最近那份。
    #[test]
    fn duplicate_content_counts_once() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let root = unique_dir_root_for("ctx_dup");
        let cwd = root.join("child");
        std::fs::create_dir_all(&cwd).unwrap();
        let body = "D".repeat(12 * 1024);
        std::fs::write(root.join("AGENTS.md"), &body).unwrap();
        std::fs::write(cwd.join("AGENTS.md"), &body).unwrap();

        let (files, diags) = load_project_context(&cwd, Some(&root));
        assert!(diags.is_empty(), "同内容副本不得触发预算诊断：{diags:?}");
        assert_eq!(files.len(), 1, "同内容只注入一份");
        assert_eq!(files[0].path, cwd.join("AGENTS.md"), "保留离 cwd 最近那份");
        assert_eq!(files[0].content, body);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 预算从 cwd 往外分：近的那份先拿额度，远处的被跳过并诊断。
    #[test]
    fn budget_is_allocated_from_cwd_outward() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let root = unique_dir_root_for("ctx_priority");
        let cwd = root.join("child");
        std::fs::create_dir_all(&cwd).unwrap();
        let near = "N".repeat(12 * 1024);
        let far = "F".repeat(8 * 1024);
        std::fs::write(root.join("AGENTS.md"), &far).unwrap();
        std::fs::write(cwd.join("AGENTS.md"), &near).unwrap();

        let (files, diags) = load_project_context(&cwd, Some(&root));
        assert_eq!(files.len(), 1, "两份相加超 16 KiB，只能进一份");
        assert_eq!(files[0].path, cwd.join("AGENTS.md"), "cwd 那份必须先保住");
        assert_eq!(files[0].content, near);
        assert_eq!(diags.len(), 1, "远处的被跳过并诊断");
        assert!(diags[0].contains("8192"), "{}", diags[0]);
        assert!(diags[0].contains("12288"), "已注入字节须可见：{}", diags[0]);
        assert!(diags[0].contains("跳过 1 份"), "{}", diags[0]);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 诊断写实际跳过份数，不是写死的「1 份」。
    #[test]
    fn diag_reports_actual_skipped_count() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let (cwd, _) = nested_context_tree("ctx_skip_count", 4, 8 * 1024);
        let root = unique_dir_root(&cwd, "ctx_skip_count");
        let (_files, diags) = load_project_context(&cwd, Some(&root));
        assert_eq!(diags.len(), 2, "4×8 KiB 只放得下 2 份");
        for d in &diags {
            assert!(d.contains("跳过 2 份"), "{d}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// M6 补：全局 + 祖先共享同一份 16 KiB 总量预算（P2-4）。
    #[test]
    fn global_and_ancestors_share_one_budget() {
        let _guard = env_lock();
        let env = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        let home = unique_dir("ctx_global_budget_home");
        std::fs::create_dir_all(home.join(".yushan")).unwrap();
        std::fs::write(home.join(".yushan/AGENTS.md"), "G".repeat(10 * 1024)).unwrap();
        // SAFETY: 调用方持有 env_lock，独占这两个 key 的修改与恢复。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }
        let (cwd, _) = nested_context_tree("ctx_global_budget", 2, 8 * 1024);
        let (files, diags) = load_project_context(&cwd, Some(&unique_dir_root(&cwd, "ctx_global_budget")));
        let total: usize = files.iter().map(|f| f.content.len()).sum();
        assert_eq!(files.len(), 2, "两份 8 KiB 祖先先拿走额度，全局 10 KiB 放不下");
        assert_eq!(total, 16 * 1024, "总量不超 16 KiB");
        assert_eq!(diags.len(), 1, "全局那份被跳过");
        assert!(diags[0].contains("10240"), "{}", diags[0]);
        assert!(
            files.iter().all(|f| !f.path.starts_with(&home)),
            "被跳过的必须是全局那份：{:?}",
            files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );

        drop(env);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(unique_dir_root(&cwd, "ctx_global_budget"));
    }

    /// M9：上限是机制不是配置项 —— `RawUserConfig` 里没有对应字段。
    #[test]
    fn budget_is_a_mechanism_not_a_config_key() {
        assert_eq!(PROJECT_CONTEXT_BUDGET_BYTES, 16384);
        let src = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/config.rs"),
        )
        .unwrap();
        let (_, after) = src.split_once("struct RawUserConfig").unwrap();
        let body = &after[..after.find('}').unwrap()];
        assert!(
            !body.contains("project_context") && !body.contains("budget_bytes"),
            "上限不得进入 config.toml 键表"
        );
    }

    /// M10：返回序 `[全局, 远祖先, …, cwd]`（全局最前、cwd 最后）。
    #[test]
    fn project_context_order_is_global_first_cwd_last() {
        let _guard = env_lock();
        let env = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        let home = unique_dir("ctx_global_home");
        std::fs::create_dir_all(home.join(".yushan")).unwrap();
        std::fs::write(home.join(".yushan/AGENTS.md"), "GLOBAL").unwrap();
        // SAFETY: 调用方持有 env_lock，独占这两个 key 的修改与恢复。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }
        let (cwd, bodies) = nested_context_tree("ctx_order", 3, 32);
        let (files, diags) = load_project_context(&cwd, Some(&unique_dir_root(&cwd, "ctx_order")));
        assert!(diags.is_empty(), "{diags:?}");
        let contents: Vec<&str> = files.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(contents.first().copied(), Some("GLOBAL"), "全局最前");
        assert_eq!(contents.len(), 4);
        assert_eq!(
            contents.last().copied(),
            Some(bodies.last().unwrap().as_str()),
            "cwd 最后"
        );
        assert_eq!(
            files.last().unwrap().path,
            cwd.parent().unwrap().join("AGENTS.md")
        );

        drop(env);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(unique_dir_root(&cwd, "ctx_order"));
    }

    /// 测试专用隔离根：仓库 `./tmp` 内独立分支，向上遍历只到 `./tmp`。
    fn unique_dir_root_for(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tmp/ctx_isolation")
            .join(format!("{tag}_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }


    fn prompt_with_stop(cwd: &Path, tools: &[ToolSpec], stop_at: &Path) -> String {
        let (base, skills) = build_base_blocks(cwd, tools, &no_skills(), Some(stop_at));
        let mut segments = vec![base];
        if let Some(skills) = skills {
            segments.push(skills);
        }
        segments.join("")
    }

    /// 从嵌套 cwd 回溯到测试创建的根目录。
    fn unique_dir_root(cwd: &Path, tag: &str) -> PathBuf {
        let mut current = cwd.to_path_buf();
        loop {
            if current
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("{tag}_")))
            {
                return current;
            }
            current = current.parent().unwrap().to_path_buf();
        }
    }

    /// `has_custom_prompt` 的真/假两态（供 `main` 的启动期提示判定）。
    #[test]
    fn has_custom_prompt_reports_both_states() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("has_custom");

        assert!(!has_custom_prompt(&dir), "无 SYSTEM.md ⇒ false");

        let system_dir = dir.join(".yushan");
        std::fs::create_dir_all(&system_dir).unwrap();
        std::fs::write(system_dir.join("SYSTEM.md"), "Custom").unwrap();
        assert!(has_custom_prompt(&dir), "有 .yushan/SYSTEM.md ⇒ true");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 自定义 prompt 短路**优先于** skill 注入：即便目录非空，也逐字返回该文件（用户全权接管提示词）。
    #[test]
    fn custom_prompt_short_circuit_ignores_non_empty_catalogue() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("custom_skills");
        let system_dir = dir.join(".yushan");
        std::fs::create_dir_all(&system_dir).unwrap();
        std::fs::write(system_dir.join("SYSTEM.md"), "Custom system prompt").unwrap();

        let prompt = build_system_prompt(
            &dir,
            &[spec("read")],
            &one_skill("git-status", "查看仓库状态"),
        );
        assert_eq!(
            prompt, "Custom system prompt",
            "自定义 prompt 命中时不得追加 skill 段（既有契约逐字保留）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 能力边界声明**按工具表派生**：父表有派发工具 ⇒ 不说「no subagents」，子表（无派发工具）⇒ 逐字保留。
    #[test]
    fn capability_line_follows_the_tool_table() {
        let dir = unique_dir("cap_line");
        let cat = one_skill("arch-design", "多方案架构设计");

        let parent = build_system_prompt(&dir, &[spec("read"), spec("subagent_async")], &cat);
        assert!(
            parent.contains("把任务派发给子 agent"),
            "父提示应声明可派发；prompt = {parent}"
        );
        assert!(
            !parent.contains("没有子 agent"),
            "父提示不得再说 no subagents；prompt = {parent}"
        );
        assert!(
            parent.contains("主 agent `plan`") && parent.contains("/plan"),
            "父提示须把只读规划指向内置主 agent `plan`（而非否认 plan 模式）；prompt = {parent}"
        );
        assert!(
            parent.contains(&format!(
                "一个回合内最多并行 {} 个子 agent",
                ys_component::DEFAULT_MAX_PARALLEL_TOOLS
            )),
            "并发槽位数须写进 guideline，且取自常量单一真值；prompt = {parent}"
        );
        // **异步派发**的指引只在 `subagent_async` 在场时出现（子表没有它），含三句承重语义：结果**自动送达、不要 poll**；父回合**不等**它（做完自己那部分就收场，结果到达时自动起新回合）；不得谎报状态。
        let with_async = build_system_prompt(&dir, &[spec("read"), spec("subagent_async")], &cat);
        assert!(
            with_async.contains("不要 poll 它"),
            "必须说明「结果自动送达、不要 poll」；prompt = {with_async}"
        );
        assert!(
            with_async.contains("会自动开一个新回合"),
            "必须说明「父回合不等待，结果到达时自动起新回合」；prompt = {with_async}"
        );
        assert!(
            !with_async.contains("the turn keeps running until the sub-agent reports back"),
            "父回合不再等子 agent 回报；prompt = {with_async}"
        );
        assert!(
            with_async.contains("永远不要声称某个子 agent 还在跑"),
            "必须禁止未核实就声称「还在跑」；prompt = {with_async}"
        );
        assert!(
            with_async.contains("也不要重派同一件活"),
            "必须禁止重派同一件活；prompt = {with_async}"
        );
        // 用户明确要求的「回复后立即汇报并继续」—— 汇报是义务，不是风格。
        assert!(
            with_async.contains("用一句话说它发现了什么、你下一步做什么"),
            "必须要求结果到达后先报一句发现与下一步；prompt = {with_async}"
        );
        // **旧承诺必须消失**：结果不会「在你下一个回合开头送达」（那需要用户开口，是假契约）。
        assert!(
            !with_async.contains("delivered at the start of your next turn"),
            "不得再承诺需要用户开口的「下一回合送达」；prompt = {with_async}"
        );
        let without = build_system_prompt(&dir, &[spec("read")], &cat);
        assert!(
            !without.contains("不要 poll 它"),
            "`subagent_async` 不在场时不该出现它的指引；prompt = {without}"
        );

        // **成批派发**必须明写「放同一条消息里」——机制事实：同批进 `Segment::Parallel` 才真并发，一轮一个 = 串行 N 倍（turn 16 实测：3 个派发分 3 轮 ⇒ 1,831 s，同批只需 965 s）。
        assert!(
            parent.contains("放在一条消息里") && parent.contains("一轮一个则是串行"),
            "必须说明「同批并发、一轮一个串行」这个机制后果；prompt = {parent}"
        );

        let child = build_system_prompt(&dir, &[spec("read")], &cat);
        assert!(
            child.contains("没有子 agent"),
            "子提示（无派发工具）应逐字保留那句；prompt = {child}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn subagent_guideline_block(prompt: &str) -> &str {
        let start = prompt
            .find("一个回合内最多并行 ")
            .expect("父提示应含 subagent 并发槽位 guideline");
        let rest = &prompt[start..];
        let end = rest
            .find("不是为了用而用")
            .expect("subagent guideline 段应以成本提醒结束")
            + "不是为了用而用".len();
        &rest[..end]
    }

    #[test]
    fn subagent_dispatch_guidelines_in_parent_prompt() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("subagent_dispatch_parent");
        let cat = one_skill("arch-design", "多方案架构设计");
        let prompt = build_system_prompt(&dir, &[spec("read"), spec("subagent_async")], &cat);
        let block = subagent_guideline_block(&prompt);

        assert!(
            block.contains("派发多个子 agent 之前，先看它们的依赖并写好各自的写入范围"),
            "须要求派发前检查依赖与写入范围；block = {block}"
        );
        assert!(
            block.contains("必须等前置任务的结果到达后再派")
                && block.contains("前置任务的结果到达"),
            "有依赖的任务须等前置结果到达后再派；block = {block}"
        );
        assert!(
            block.contains("只有输出独立且写入范围不相交时才并行"),
            "只有输出独立且写入范围不相交才可并行；block = {block}"
        );
        assert!(
            block.contains("范围不明就串行"),
            "范围不明时须串行；block = {block}"
        );
        assert!(
            block.contains("先读它的诊断信息")
                && block.contains("缩窄任务重试")
                && block.contains("向用户报告失败"),
            "失败或取消后须先读诊断，再缩窄重试或报告；block = {block}"
        );
        assert!(
            !block.contains(
                "parallel subagents share this workspace: never dispatch several in one turn if their write targets overlap"
            ),
            "旧窄写入规则必须删除；block = {block}"
        );
        assert!(
            block.contains(&format!(
                "一个回合内最多并行 {} 个子 agent",
                ys_component::DEFAULT_MAX_PARALLEL_TOOLS
            )),
            "并发槽位提醒必须保留；block = {block}"
        );
        assert!(
            block.contains("子 agent 不便宜") && block.contains("不是为了用而用"),
            "成本提醒必须保留；block = {block}"
        );
        assert!(
            !block.to_lowercase().contains("review") && !block.to_lowercase().contains("test"),
            "subagent guideline 不得硬编码 review/test 特例；block = {block}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 后台命令两条 guideline **只在 `bash_bg` 在场时**出现：两条文案都只引用它，缺了它是指向不存在工具的悬空指令。
    #[test]
    fn background_command_guidelines_appear_only_when_bash_bg_present() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let parent = build_system_prompt(
            Path::new("/tmp"),
            &[spec("read"), spec("bash"), spec("bash_bg")],
            &no_skills(),
        );

        let first = "- 要跑几秒以上的命令用 bash_bg";
        let second = "- 不要用 sleep 等东西";
        assert!(
            parent.contains(first),
            "父表（有 bash_bg）应给「长命令后台化 + 结果自动送达」的指引；prompt = {parent}"
        );
        assert!(
            parent.contains(second),
            "父表（有 bash_bg）应给「不用 sleep 假装在等」的指引；prompt = {parent}"
        );
        // 两条**按序**：后台化在前，禁 sleep 在后。
        let first_at = parent.find(first).expect("第一条应出现");
        let second_at = parent.find(second).expect("第二条应出现");
        assert!(
            first_at < second_at,
            "两条 guideline 应按序出现（后台化在前，禁 sleep 在后）；prompt = {parent}"
        );

        // guideline 全是**纯文本**：提示词里出现 `**` 是噪声（模型读到的是字面字符，不是强调）。
        for line in parent
            .lines()
            .filter(|line| line.starts_with(first) || line.starts_with(second))
        {
            assert!(
                !line.contains("**"),
                "guideline 不得带 markdown 强调标记；line = {line}"
            );
            assert!(
                !line.ends_with('.'),
                "guideline 不带句末句号（与既有条目同风格）；line = {line}"
            );
        }

        // 关键片段：完成即送达 / **显式禁轮询** / 跨回合补投 / 只提示通知不提示取。
        for fragment in [
            "它跑完后结果会自动送达",
            "不要 poll 它",
            "结果会在你下一个回合开头到达",
            "跑完会通知你",
        ] {
            assert!(
                parent.contains(fragment),
                "父表指引须含关键片段 `{fragment}`；prompt = {parent}"
            );
        }

        // 清单里必须有 `bash_bg` 的**专属** snippet：否则退化成 `Custom tool`，模型在清单那行看不出它与 `bash` 的差别。
        let lines = listed_tool_lines(&parent);
        let line = lines
            .iter()
            .find(|line| line.starts_with("- bash_bg: "))
            .unwrap_or_else(|| panic!("清单里应有 `bash_bg`；lines = {lines:?}"));
        assert!(
            !line.ends_with("Custom tool"),
            "`bash_bg` 不得退化成兜底 snippet；line = {line}"
        );

        // 完全没有 bg 工具 ⇒ 两条都不出现。
        let plain = build_system_prompt(
            Path::new("/tmp"),
            &[spec("read"), spec("bash")],
            &no_skills(),
        );
        assert!(
            !plain.contains(first) && !plain.contains(second),
            "无 bash_bg 时两条 guideline 都不得出现；prompt = {plain}"
        );
    }

    /// 子 agent 的工具表（基础 11 元）**不含 bg 工具** ⇒ 天然看不到这两条 guideline（提示词各说各话、互不越界）。
    #[test]
    fn background_command_guidelines_absent_from_child_prompt() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let child = build_system_prompt(
            Path::new("/tmp"),
            &[
                spec("read"),
                spec("write"),
                spec("edit"),
                spec("bash"),
                spec("grep"),
                spec("find"),
                spec("ls"),
                spec("websearch"),
                spec("webfetch"),
            ],
            &no_skills(),
        );

        assert!(
            !child.contains("用 bash_bg"),
            "子提示不得出现后台命令指引；prompt = {child}"
        );
        // 提示词只引用运行时真有的工具：子表没有 `bash_bg`，也就不得出现 `bash_poll` 这类悬空名字。
        assert!(
            !child.contains("bash_poll"),
            "子提示不得出现 bash_poll；prompt = {child}"
        );
        assert!(
            !child.contains("不要用 sleep 等东西"),
            "子提示不得出现「不用 sleep」指引；prompt = {child}"
        );
    }

    #[test]
    fn subagent_dispatch_guidelines_absent_from_child_prompt() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("subagent_dispatch_child");
        let cat = one_skill("arch-design", "多方案架构设计");
        let prompt = build_system_prompt(&dir, &[spec("read")], &cat);

        for phrase in [
            "Before dispatching multiple subagents",
            "the prerequisite's result arrives",
            "write scopes do not overlap",
            "serialize them when the scope is unclear",
            "read its diagnostic first",
        ] {
            assert!(
                !prompt.contains(phrase),
                "子提示不得含派发 guideline `{phrase}`；prompt = {prompt}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 派发探索的**触发条件**只在父表有 `subagent_async` 时渲染，且必须写明「多个独立问题 + 一条消息成批 + 小查找自己搜」。
    #[test]
    fn delegate_exploration_guideline_gated_on_subagent() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let parent = build_system_prompt(
            Path::new("/tmp"),
            &[spec("read"), spec("grep"), spec("subagent_async")],
            &no_skills(),
        );
        assert!(
            parent.contains("只有当你手上有好几个各自需要多轮才能查清的独立问题时"),
            "父表有 subagent_async 时应渲染派发探索指引；prompt = {parent}"
        );
        assert!(
            parent.contains("mode=\"explore\""),
            "指引须点明 `mode=\"explore\"`；prompt = {parent}"
        );
        assert!(
            parent.contains("在一条消息里"),
            "指引须要求成批放进一条消息；prompt = {parent}"
        );
        assert!(
            parent.contains("一两个小查找自己搜就行"),
            "指引须说明小查找自己搜更快；prompt = {parent}"
        );

        let child = build_system_prompt(
            Path::new("/tmp"),
            &[spec("read"), spec("grep")],
            &no_skills(),
        );
        assert!(
            !child.contains("才把探索派出去"),
            "无派发工具时不得渲染派发探索指引；prompt = {child}"
        );
    }

    /// 探索提示的差异：探索角色行、`path:line` 输出契约、**不含**叙述条目（它的读者是父模型，汇报进展只增成本）。
    #[test]
    fn explore_prompt_has_role_and_report_contract_without_narration() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("explore_prompt");

        let specs: Vec<ToolSpec> = [
            "read",
            "bash",
            "grep",
            "find",
            "ls",
            "websearch",
            "webfetch",
        ]
        .iter()
        .map(|name| spec(name))
        .collect();
        let prompt = build_explore_prompt(&dir, &specs, &no_skills());

        assert!(
            prompt.contains("你是一个探索 agent"),
            "探索角色行必须逐字在场；prompt = {prompt}"
        );
        assert!(
            prompt.contains("path:line — fact"),
            "输出契约必须给出 `path:line — fact` 形状；prompt = {prompt}"
        );
        assert!(
            prompt.contains("最多 5 条发现"),
            "输出契约必须有界（至多 5 条发现）；prompt = {prompt}"
        );
        assert!(
            !prompt.contains("列出搜过哪里"),
            "输出契约不得再要求穷举「搜过哪里」；prompt = {prompt}"
        );
        assert!(
            !prompt.contains("新请求的第一个工具调用之前"),
            "探索子 agent 不得出现「过程叙述」guideline（其读者不是用户）；prompt = {prompt}"
        );
        // 其余 guideline 仍在：只去掉叙述那一条，不是整份列表被跳过。
        assert!(
            prompt.contains("查东西用一条命令"),
            "只读工具在场时聚合探索指引仍须渲染；prompt = {prompt}"
        );
        // 工具清单沿用同一格式（`- name: snippet`）。
        assert!(
            prompt.contains("- read: 读取文件内容"),
            "工具清单须沿用既有格式；prompt = {prompt}"
        );
        // cwd 段仍在最前。
        assert!(
            prompt.starts_with(&format!("当前工作目录：{}", dir.display())),
            "cwd 段须保留且在最前；prompt = {prompt}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 探索提示**不加载**项目上下文：AGENTS.md 段是每轮前缀成本（约 6.8k token），且会诱导它「按规范做事」而非「尽快定位」；主 agent 仍带该段作为正向对照。
    #[test]
    fn explore_prompt_skips_project_context_but_keeps_cwd() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("explore_no_context");
        std::fs::write(dir.join("AGENTS.md"), "PROJECT-CONVENTION-MARKER").unwrap();

        let specs = [spec("read"), spec("bash")];
        let explore = build_explore_prompt(&dir, &specs, &no_skills());
        let main = build_system_prompt(&dir, &specs, &no_skills());

        assert!(
            main.contains("<project_context>") && main.contains("PROJECT-CONVENTION-MARKER"),
            "对照：主 agent 必须仍加载项目上下文；prompt = {main}"
        );
        assert!(
            !explore.contains("<project_context>")
                && !explore.contains("PROJECT-CONVENTION-MARKER"),
            "探索提示不得加载项目上下文；prompt = {explore}"
        );
        assert!(
            explore.starts_with(&format!("当前工作目录：{}", dir.display())),
            "cwd 段须保留且在最前；prompt = {explore}"
        );
        assert!(
            explore.contains("你是一个探索 agent"),
            "角色行须仍在；prompt = {explore}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 探索提示**不走**自定义 prompt 短路：用户给主 agent 的 `SYSTEM.md` 不得接管探索子 agent 的输出契约。
    #[test]
    fn explore_prompt_ignores_custom_system_prompt() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("explore_custom");
        let system_dir = dir.join(".yushan");
        std::fs::create_dir_all(&system_dir).unwrap();
        std::fs::write(system_dir.join("SYSTEM.md"), "Custom system prompt").unwrap();

        let prompt = build_explore_prompt(&dir, &[spec("read")], &no_skills());
        assert!(
            prompt.contains("你是一个探索 agent"),
            "探索提示不得被 SYSTEM.md 短路；prompt = {prompt}"
        );
        assert_ne!(prompt, "Custom system prompt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 探索提示带**工具形状的检索方法**：一条聚合命令、16 KiB 上限（模型无法从工具描述推断，加大 `limit` 无用）、`rg -l`、不越界。
    #[test]
    fn explore_prompt_has_tool_shaped_search_method() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("explore_search_method");

        let specs = [spec("read"), spec("grep"), spec("bash")];
        let prompt = build_explore_prompt(&dir, &specs, &no_skills());
        for fragment in ["如何检索：", "16 KiB", "rg -l", "不要越界检索"] {
            assert!(
                prompt.contains(fragment),
                "探索提示须含检索方法片段 `{fragment}`；prompt = {prompt}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 主 agent 的提示里也写明 `grep` 的 **16 KiB 硬上限**：两套提示各自独立发送，缺这句主 agent 就会「加大 limit 重跑」，白烧一轮往返。
    #[test]
    fn main_prompt_states_grep_byte_cap() {
        let _guard = env_lock();
        let _env = no_global_prompt();

        let with_grep = build_system_prompt(
            Path::new("/tmp"),
            &[spec("read"), spec("grep")],
            &no_skills(),
        );
        assert!(
            with_grep.contains("16 KiB"),
            "`grep` 在场时须写明 16 KiB 上限；prompt = {with_grep}"
        );
        assert!(
            with_grep.contains("而不是调大 `limit`"),
            "须说明截断时收窄而非加大 `limit`；prompt = {with_grep}"
        );

        let without_grep = build_system_prompt(Path::new("/tmp"), &[spec("read")], &no_skills());
        assert!(
            !without_grep.contains("16 KiB"),
            "`grep` 不在场时不得渲染该 guideline；prompt = {without_grep}"
        );
        assert!(
            !without_grep.contains("而不是调大 `limit`"),
            "`grep` 不在场时不得渲染该 guideline；prompt = {without_grep}"
        );
    }

    /// `tail = None` ⇒ 与 [`build_system_prompt`] 逐字节相同（零漂移）。
    #[test]
    fn prompt_with_tail_none_is_byte_equal_to_today() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("tail_none");

        let specs = vec![spec("read"), spec("bash")];
        let today = build_system_prompt(&dir, &specs, &no_skills());
        let with_tail = build_system_prompt_with_tail(&dir, &specs, &no_skills(), None, None);
        assert_eq!(today, with_tail, "tail = None 必须逐字节不变");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `tail = Some` ⇒ 只在末尾追加 `<role>`，前置正文逐字节不变（尾插）。
    #[test]
    fn role_tail_is_appended_after_the_common_prefix() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("tail_some");

        let specs = vec![spec("read"), spec("bash")];
        let base = build_system_prompt(&dir, &specs, &no_skills());
        let tools = vec!["read".to_string(), "bash".to_string()];
        let tail = RoleTail {
            name: "reviewer",
            source: Path::new("/abs/path/AGENT.md"),
            tools: &tools,
            body: "You are a senior code reviewer.",
            agents: None,
        };
        let with_role =
            build_system_prompt_with_tail(&dir, &specs, &no_skills(), Some(&tail), None);

        assert!(
            with_role.starts_with(&base),
            "角色段必须是纯尾插：前缀一字不动"
        );
        let suffix = &with_role[base.len()..];
        assert!(
            suffix.starts_with("\n\n<role name=\"reviewer\" source=\"/abs/path/AGENT.md\">"),
            "段形不对：{suffix}"
        );
        assert!(suffix.contains("本会话以 `reviewer` agent 身份运行。"));
        assert!(suffix.contains("若本段与上面的通用指引冲突，以本段为准。"));
        assert!(suffix.contains("本角色可用工具：read, bash。"));
        assert!(suffix.contains("运行时拒绝其他任何工具。"));
        assert!(suffix.contains("You are a senior code reviewer."));
        assert!(suffix.ends_with("</role>"), "段末须闭合：{suffix}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `<available_agents>` 仅在面含 `subagent_async` **且** `agents` 非空时渲染（含「有角色但当前是 general」那半边）。
    #[test]
    fn available_agents_is_gated_on_subagent_tool_and_non_empty_agents() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("agents_gate");
        let agents = vec![("reviewer".to_string(), "Code review specialist".to_string())];

        // ① 无 subagent_async（子面）⇒ 永不渲染。
        let child_specs = vec![spec("read"), spec("bash")];
        let tail_child = RoleTail {
            name: "",
            source: Path::new("/a/AGENT.md"),
            tools: &[],
            body: "",
            agents: Some(&agents),
        };
        let child_prompt = build_system_prompt_with_tail(
            &dir,
            &child_specs,
            &no_skills(),
            Some(&tail_child),
            None,
        );
        assert!(
            !child_prompt.contains("<available_agents>"),
            "子面不得出现 <available_agents>；prompt = {child_prompt}"
        );

        // ② 有 subagent_async 但 agents 为空 ⇒ 不渲染。
        let parent_specs = vec![spec("read"), spec("subagent_async")];
        let tail_empty = RoleTail {
            name: "",
            source: Path::new("/a/AGENT.md"),
            tools: &[],
            body: "",
            agents: Some(&[]),
        };
        let empty_prompt = build_system_prompt_with_tail(
            &dir,
            &parent_specs,
            &no_skills(),
            Some(&tail_empty),
            None,
        );
        assert!(
            !empty_prompt.contains("<available_agents>"),
            "空角色表不得渲染；prompt = {empty_prompt}"
        );

        // ③ 当前是 general（name 空）但有角色 ⇒ 仍渲染清单，且不含 <role>。
        let general_prompt = build_system_prompt_with_tail(
            &dir,
            &parent_specs,
            &no_skills(),
            Some(&tail_child),
            None,
        );
        assert!(
            !general_prompt.contains("<role "),
            "general 不渲染 <role>；prompt = {general_prompt}"
        );
        assert!(
            general_prompt.contains("<available_agents>")
                && general_prompt.contains("- reviewer: Code review specialist"),
            "有角色但当前 general 时须渲染清单；prompt = {general_prompt}"
        );
        assert!(general_prompt.ends_with("</available_agents>"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `<available_agents>` 在 `<role>` 之后、`<available_skills>` 之前。
    #[test]
    fn tail_segment_order_is_role_then_agents_then_skills() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("tail_order");

        let specs = vec![spec("read"), spec("subagent_async")];
        let tools = vec!["read".to_string(), "subagent_async".to_string()];
        let agents = vec![("reviewer".to_string(), "Review code".to_string())];
        let tail = RoleTail {
            name: "reviewer",
            source: Path::new("/a/AGENT.md"),
            tools: &tools,
            body: "ROLE-BODY",
            agents: Some(&agents),
        };
        let prompt = build_system_prompt_with_tail(
            &dir,
            &specs,
            &one_skill("git-status", "状态"),
            Some(&tail),
            None,
        );

        let role_at = prompt.find("<role ").expect("应有 <role>");
        let agents_at = prompt
            .find("<available_agents>")
            .expect("应有 <available_agents>");
        let skills_at = prompt
            .find("<available_skills>")
            .expect("应有 <available_skills>");
        assert!(
            role_at < agents_at && agents_at < skills_at,
            "段序须为 <role> → <available_agents> → <available_skills>"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// D12：命中 `SYSTEM.md` 短路时 `<role>` / `<available_agents>` 仍追加在自定义正文之后。
    #[test]
    fn custom_system_prompt_short_circuit_keeps_role_and_agents_tail() {
        let _guard = env_lock();
        let _env = no_global_prompt();
        let dir = unique_dir("tail_custom");
        let system_dir = dir.join(".yushan");
        std::fs::create_dir_all(&system_dir).unwrap();
        std::fs::write(system_dir.join("SYSTEM.md"), "Custom system prompt").unwrap();

        let specs = vec![spec("read"), spec("subagent_async")];
        let tools = vec!["read".to_string()];
        let agents = vec![("scout".to_string(), "Recon".to_string())];
        let tail = RoleTail {
            name: "reviewer",
            source: Path::new("/a/AGENT.md"),
            tools: &tools,
            body: "ROLE-BODY",
            agents: Some(&agents),
        };
        let prompt = build_system_prompt_with_tail(&dir, &specs, &no_skills(), Some(&tail), None);

        assert!(
            prompt.starts_with("Custom system prompt"),
            "自定义正文仍在最前：{prompt}"
        );
        let role_at = prompt
            .find("<role ")
            .expect("SYSTEM.md 短路时仍须有 <role>");
        let body_at = prompt.find("ROLE-BODY").expect("角色正文仍在");
        let agents_at = prompt
            .find("<available_agents>")
            .expect("SYSTEM.md 短路时仍须有 <available_agents>");
        assert!(
            role_at > "Custom system prompt".len(),
            "尾段须在自定义正文之后"
        );
        assert!(body_at > role_at && agents_at > body_at);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
