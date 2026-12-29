//! 工具在**每轮固定前缀**里的文本贡献（snippet + guideline，全部在此声明）：guideline 的渲染序由 [`slot`] 决定、与工具序无关 —— 乱序即改前缀字节 ⇒ 所有人的 prompt cache 失效。

use ys_tool::{Gate, GuidelineBlock, Scope, ToolPrompt};

use crate::prompt::{
    SUBAGENT_AWAIT_DESCRIPTION, SUBAGENT_LIST_DESCRIPTION, SUBAGENT_SEND_DESCRIPTION,
};

/// guideline 块的**全局位次**。升序即渲染序；`slot` 一变前缀字节就变（故用命名常量 —— 插一块到中间会重编号整表）。
pub(crate) mod slot {
    /// `edit` 组 ①：精确匹配。
    pub(crate) const EDIT_PRECISE: u16 = 0;
    /// `edit` 组 ②：一处多改合成一次调用。
    pub(crate) const EDIT_MULTI_LOCATION: u16 = 1;
    /// `edit` 组 ③：`oldText` 尽量短而唯一。
    pub(crate) const EDIT_SMALL_OLDTEXT: u16 = 2;
    /// `write`：只用于新文件或整体重写。
    pub(crate) const WRITE_ONLY_NEW: u16 = 3;
    /// `edit || write`：结构化写入，不用脚本。
    pub(crate) const WRITE_NOT_SCRIPTS: u16 = 4;
    /// `read` 组 ①：一条聚合命令产出完整答案。
    pub(crate) const EXPLORE_ONE_COMMAND: u16 = 5;
    /// `grep`：16 KiB 硬上限。
    pub(crate) const GREP_CAP: u16 = 6;
    /// `read` 组 ②：结构化检索工具的胜出场景。
    pub(crate) const READ_TOOLS_WIN: u16 = 7;
    /// `read || grep`：先撒网再下钻。
    pub(crate) const START_WIDE: u16 = 8;
    /// 七个工作型工具任一在场：过程叙述（仅主 agent）。
    pub(crate) const NARRATE: u16 = 9;
    /// `websearch`。
    pub(crate) const WEBSEARCH: u16 = 10;
    /// `webfetch`。
    pub(crate) const WEBFETCH: u16 = 11;
    /// `bash_bg` ①：长命令后台化、不轮询。
    pub(crate) const BASH_BG_RUN: u16 = 12;
    /// `bash_bg` ②：禁 `sleep` 等待。
    pub(crate) const BASH_BG_NO_SLEEP: u16 = 13;
    /// `subagent_async` ①：并发槽位数。
    pub(crate) const SUBAGENT_PARALLELISM: u16 = 14;
    /// `subagent_async` ②：结果自动送达、不轮询。
    pub(crate) const SUBAGENT_NO_POLL: u16 = 15;
    /// `subagent_async` ③：结果到达即汇报。
    pub(crate) const SUBAGENT_REPORT: u16 = 16;
    /// `subagent_async` ④：成批派发才并发。
    pub(crate) const SUBAGENT_BATCH: u16 = 17;
    /// `subagent_async` ⑤：`prompt` 四要素。
    pub(crate) const SUBAGENT_PROMPT_PARTS: u16 = 18;
    /// `subagent_async` ⑥：依赖不得靠「等一下」。
    pub(crate) const SUBAGENT_DEPENDENCIES: u16 = 19;
    /// `subagent_async` ⑦：错误/取消的诊断。
    pub(crate) const SUBAGENT_DIAGNOSTIC: u16 = 20;
    /// `subagent_async` ⑧：子 agent 不免费。
    pub(crate) const SUBAGENT_COST: u16 = 21;
    /// `subagent_async` ⑨：成批派发探索。
    pub(crate) const SUBAGENT_EXPLORE: u16 = 22;
    /// `subagent_list`：派发前先看在跑的。
    pub(crate) const SUBAGENT_LIST: u16 = 23;
    /// `subagent_send`：给仍在跑的子 agent 插话。
    pub(crate) const SUBAGENT_SEND: u16 = 24;
    /// `subagent_await`：派发后无事可做就声明等待，不轮询。
    pub(crate) const SUBAGENT_AWAIT: u16 = 27;

    /// `todo` 清单 —— 父表追加段倒数第二位（在 `subagent_send` 之后）。
    pub(crate) const TODO_MAINTAIN: u16 = 25;

    /// `remember` 长期记忆 —— 父表追加段**末位**（在 `todo` 之后）。
    pub(crate) const REMEMBER_WHEN: u16 = 26;
}

/// 把多行字面量折成一个 `String` 块（`lines` 的每一项渲染成一行 `- {line}`）。
fn block(slot: u16, gate: Gate, scope: Scope, lines: &[&str]) -> GuidelineBlock {
    GuidelineBlock::new(
        slot,
        gate,
        scope,
        lines.iter().map(|line| (*line).to_string()).collect(),
    )
}

/// 单工具门控、主/子 agent 都渲染的块 —— 最常见的形态。
fn this_tool(slot: u16, lines: &[&str]) -> GuidelineBlock {
    block(slot, Gate::ThisTool, Scope::Always, lines)
}

/// 同 [`this_tool`]，但正文需要运行期插值（并发槽位数来自 `ys-component` 常量）。
fn this_tool_owned(slot: u16, lines: Vec<String>) -> GuidelineBlock {
    GuidelineBlock::new(slot, Gate::ThisTool, Scope::Always, lines)
}

/// narrate 块的门控成员：**工作型**工具（读、检索、执行、写）；纯联网 / 图像 / 派发工具不在内。
const NARRATE_TOOLS: &[&str] = &["read", "grep", "find", "ls", "bash", "edit", "write"];

/// `read` 组的门控成员：四个只读检索工具。
const READ_GROUP: &[&str] = &["read", "grep", "find", "ls"];

/// 全部内置工具的 prompt 声明，**按工具名索引**：不仅 11 条基础插件，父表追加段那 5 个也在这里（它们同样要进 `Available tools:` 与 guideline 展开）。
pub(crate) fn builtin_prompts() -> &'static [ToolPrompt] {
    static PROMPTS: std::sync::OnceLock<Vec<ToolPrompt>> = std::sync::OnceLock::new();
    PROMPTS.get_or_init(build)
}

/// 按工具名取声明（`snippet` 查表与 guideline 展开共用）。
pub(crate) fn prompt_for(name: &str) -> Option<&'static ToolPrompt> {
    builtin_prompts().iter().find(|p| p.tool == name)
}

fn build() -> Vec<ToolPrompt> {
    let mut prompts = Vec::new();
    prompts.extend(read_prompts());
    prompts.extend(write_edit_prompts());
    prompts.extend(search_prompts());
    prompts.extend(media_and_web_prompts());
    prompts.extend(background_prompts());
    prompts.extend(subagent_async_prompts());
    prompts.extend(subagent_steer_prompts());
    prompts.extend(memory_prompts());
    prompts
}

/// `read` 的声明（四条 guideline，末条 narrate 仅主 agent）。
fn read_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new("read", "读取文件内容").with_guidelines(vec![
            block(
                slot::EXPLORE_ONE_COMMAND,
                Gate::AnyOf(READ_GROUP),
                Scope::Always,
                &[
                    "查东西用一条命令",
                    "不要每个查一次就发一轮",
                    "跨文件的查找或计数，用一条命令输出全部答案",
                    "例如 `for` 循环、`rg -n --context 2`、`awk`",
                    "每条消息都是一整趟模型往返",
                    "十个小查询就是十趟往返",
                    "`rg` 遵从 .gitignore",
                    "用 `-m`、`-l` 或 `| head -n` 限制输出量",
                ],
            ),
            block(
                slot::READ_TOOLS_WIN,
                Gate::AnyOf(READ_GROUP),
                Scope::Always,
                &[
                    "三种情况用 read/grep/find/ls",
                    "下一步取决于刚看到的内容",
                    "需要对单个文件取 offset/limit",
                    "一次定向查找就是全部答案",
                    "`read paths=[...]` 一次读多个已知文件",
                ],
            ),
            block(
                slot::START_WIDE,
                Gate::AnyOf(&["read", "grep"]),
                Scope::Always,
                &[
                    "不知道答案在哪时先撒网",
                    "一次宽搜索胜过几次小试探",
                    "然后一次读多个已找到的文件",
                    "行区间窄只是为了避免结果体积刷屏",
                    "不要当作默认",
                ],
            ),
            block(
                slot::NARRATE,
                Gate::AnyOf(NARRATE_TOOLS),
                Scope::MainOnly,
                &[
                    "新请求的第一个工具调用之前，用一句话说明你要做什么",
                    "用户必须先看到意图，工具才会跑",
                    "此后只在关键节点叙述：目标变了、得出结论、卡住了",
                    "每次更新就一句话，不超过 120 个字符",
                    "说的是你做了什么或将要做什么",
                    "不要陈述假设或推理",
                    "那些是内部的东西，会让用户重新读一大段",
                    "单次或少量的 read 免更新",
                ],
            ),
        ]),
    ]
}

/// `write` 与 `edit` 的声明（结构化写入三条 + 禁脚本一条）。
fn write_edit_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new("write", "新建或覆盖文件").with_guidelines(vec![this_tool(
            slot::WRITE_ONLY_NEW,
            &["只在新文件或整体重写时用 write"],
        )]),
        ToolPrompt::new("edit", "通过精确文本替换做准确的文件修改").with_guidelines(vec![
            this_tool(
                slot::EDIT_PRECISE,
                &["精确修改用 edit（edits[].oldText 必须完全匹配）"],
            ),
            this_tool(
                slot::EDIT_MULTI_LOCATION,
                &["要改一个文件里的多处，用一次 edit 调用带多个条目"],
            ),
            this_tool(
                slot::EDIT_SMALL_OLDTEXT,
                &["edits[].oldText 尽量短，只要在文件里唯一即可"],
            ),
            block(
                slot::WRITE_NOT_SCRIPTS,
                Gate::AnyOf(&["edit", "write"]),
                Scope::Always,
                &[
                    "写入用 edit 和 write，不要用脚本",
                    "一个文件一次 edit 调用（改多处就多个条目）",
                    "新文件一次 write 调用",
                    "分成多次写入没关系",
                    "脚本跳过精确匹配检查",
                ],
            ),
        ]),
    ]
}

/// `bash` / `grep` / `find` / `ls` 的声明（`grep` 带 16 KiB 上限一条）。
fn search_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new("bash", "执行 bash 命令"),
        ToolPrompt::new(
            "grep",
            "在文件内容里搜索模式（有 ripgrep 时遵从 .gitignore）",
        )
        .with_guidelines(vec![this_tool(
            slot::GREP_CAP,
            &[
                "`grep` 的结果上限就是 16 KiB，不管 `limit` 多大",
                "被截断时改用 `glob`、`path` 或更具体的模式收窄",
                "而不是调大 `limit`",
            ],
        )]),
        ToolPrompt::new("find", "按 glob 模式搜文件"),
        ToolPrompt::new("ls", "列出目录内容"),
    ]
}

/// 图像与联网四条声明。
fn media_and_web_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new(
            "ocr",
            "提取图片里的文字及其像素位置。设 word_boxes 可拿到逐词坐标",
        ),
        ToolPrompt::new(
            "view_image",
            "需要看图时查看本地图片文件。需要图片里的文字及其像素位置时改用 `ocr`。\
             不接受 URL。",
        ),
        ToolPrompt::new(
            "websearch",
            "联网搜索（按固定顺序尝试已配置的后端，第一个有结果的就停）",
        )
        .with_guidelines(vec![this_tool(
            slot::WEBSEARCH,
            &["查仓库以外的信息（API 文档、错误含义）用 websearch"],
        )]),
        ToolPrompt::new(
            "webfetch",
            "抓取 URL 并存成 Markdown 文件。只返回头部加完整路径。\
             续读用 read offset= 或 grep，传 prompt 要摘要",
        )
        .with_guidelines(vec![this_tool(
            slot::WEBFETCH,
            &[
                "用 webfetch 把 URL 内容存成本地文件，只拿回头部",
                "读那个路径或 grep 它拿更多",
                "不要重复抓同一个 URL",
                "只有需要答案而不需要页面时才传 prompt",
                "那会多花一次模型调用",
            ],
        )]),
    ]
}

/// 父表追加段：`bash_bg`（后台命令）。三条文案都只引用它，故单工具门控。
fn background_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new(
            "bash_bg",
            "在后台启动 shell 命令并立即拿回 handle。命令继续跑，你可以做别的工作",
        )
        .with_guidelines(vec![
            this_tool(
                slot::BASH_BG_RUN,
                &[
                    "要跑几秒以上的命令用 bash_bg",
                    "然后继续干你自己那部分",
                    "它跑完后结果会自动送达",
                    "不要 poll 它",
                    "如果回合先结束了，结果会在你下一个回合开头到达",
                ],
            ),
            this_tool(
                slot::BASH_BG_NO_SLEEP,
                &["不要用 sleep 等东西", "用 bash_bg 启动它，跑完会通知你"],
            ),
        ]),
    ]
}

/// `subagent_async` 的声明（九条 guideline，首条并发槽位数是运行期插值）。
fn subagent_async_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new(
            "subagent_async",
            "在后台启动一个子 agent 并立即拿回 handle。它跑完后结果自动送达",
        )
        .with_guidelines(vec![
            this_tool_owned(
                slot::SUBAGENT_PARALLELISM,
                vec![format!(
                    "一个回合内最多并行 {} 个子 agent，多出的调用排队。只派发你确实有的\
                     那么多独立子任务。",
                    ys_component::DEFAULT_MAX_PARALLEL_TOOLS
                )],
            ),
            this_tool(
                slot::SUBAGENT_NO_POLL,
                &[
                    "用 subagent_async 把一个大而自包含的调查挡在这个上下文之外",
                    "它立即返回 handle",
                    "子 agent 看不到这个对话，所以 `prompt` 必须自包含",
                    "它跑完后结果会自动送达",
                    "不要 poll 它",
                    "做完你自己那部分就收尾，让回合结束",
                    "结果到达时会自动开一个新回合",
                    "永远不要声称某个子 agent 还在跑",
                    "也不要重派同一件活",
                ],
            ),
            this_tool(
                slot::SUBAGENT_REPORT,
                &["子 agent 的结果到达时，用一句话说它发现了什么、你下一步做什么", "然后继续"],
            ),
            this_tool(
                slot::SUBAGENT_BATCH,
                &[
                    "派发的规模要配得上任务",
                    "一个小查找派一个子 agent 就够",
                    "对真正独立的子任务，把所有 `subagent_async` 调用放在一条消息里",
                    "同一个批次并发跑",
                    "一轮一个则是串行（慢 N 倍）",
                ],
            ),
            this_tool(
                slot::SUBAGENT_PROMPT_PARTS,
                &[
                    "每个 `prompt` 都要写清四部分：目标、期望的输出格式、用哪些来源或工具、明确的边界",
                    "含糊的 prompt 会让子 agent 互相重复干活",
                ],
            ),
            this_tool(
                slot::SUBAGENT_DEPENDENCIES,
                &[
                    "派发多个子 agent 之前，先看它们的依赖并写好各自的写入范围",
                    "若一个任务要用另一个任务的输出或检查它的改动，必须等前置任务的结果到达后再派",
                    "只有输出独立且写入范围不相交时才并行",
                    "范围不明就串行",
                ],
            ),
            this_tool(
                slot::SUBAGENT_DIAGNOSTIC,
                &[
                    "若子 agent 返回错误或被取消，先读它的诊断信息",
                    "然后缩窄任务重试，或向用户报告失败",
                ],
            ),
            this_tool(
                slot::SUBAGENT_COST,
                &[
                    "子 agent 不便宜：它是一次额外的模型调用加一份额外的系统提示",
                    "用它是为了省上下文，不是为了用而用",
                ],
            ),
            this_tool(
                slot::SUBAGENT_EXPLORE,
                &[
                    "只有当你手上有好几个各自需要多轮才能查清的独立问题时，才把探索派出去",
                    "在一条消息里用 `subagent_async` 加 `mode=\"explore\"` 发出，让它们并行",
                    "然后直接信它们给的 `path:line`",
                    "一两个小查找自己搜就行",
                    "子 agent 的冷启动成本比查找本身还高",
                ],
            ),
        ]),
    ]
}

/// `subagent_list` / `subagent_send` 的声明（派发前查看 + 运行中插话）。
fn subagent_steer_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new("subagent_list", SUBAGENT_LIST_DESCRIPTION).with_guidelines(vec![
            this_tool(
                slot::SUBAGENT_LIST,
                &[
                    "派发之前先调 `subagent_list`",
                    "尤其是工作可能已经有人在做时",
                    "它返回每个在跑的子 agent 及其 handle 和 label",
                    "若已有一个覆盖了这件活，用 `subagent_send` 改派它",
                    "不要再开一个 agent 写同一批文件",
                    "两个写者在同一个文件上会互相覆盖",
                    "损害往往很晚才发作（编译错，而不是测试失败）",
                ],
            ),
        ]),
        ToolPrompt::new("subagent_send", SUBAGENT_SEND_DESCRIPTION).with_guidelines(vec![
            this_tool(
                slot::SUBAGENT_SEND,
                &[
                    "用 subagent_send 改派一个还在跑的子 agent",
                    "让它收敛、加一条约束或换方向",
                    "用 subagent_async 返回的 handle 指定它（如 `sa3.2`）",
                    "你的消息在它下一个轮次边界才到达，不是立刻",
                    "也不会打断它正在跑的工具",
                    "措辞不限",
                    "但它永远不能代替派发新工作",
                ],
            ),
        ]),
        ToolPrompt::new("subagent_await", SUBAGENT_AWAIT_DESCRIPTION).with_guidelines(vec![
            this_tool(
                slot::SUBAGENT_AWAIT,
                &[
                    "派发后自己无事可做就调 subagent_await",
                    "调用后立刻停止，不要再输出文字或调用任何工具",
                    "不要轮询 subagent_list / git status / 子 agent 产物文件",
                    "也不要重复调 subagent_await",
                    "结果全部送达后 harness 会自动起新回合",
                ],
            ),
        ]),
    ]
}

/// 父表追加段末尾两条：`todo` 与 `remember`。
fn memory_prompts() -> Vec<ToolPrompt> {
    vec![
        // 父表追加段倒数第二位：`todo`；子表不含它 ⇒ `Gate::ThisTool` 在子提示里自然不命中。
        ToolPrompt::new(
            "todo",
            "维护任务清单。每次都传完整列表。不再做的项标 `cancelled`，不要删除",
        )
        .with_guidelines(vec![this_tool(
            slot::TODO_MAINTAIN,
            &[
                "多步骤工作用 `todo`",
                "判据：3 次以上工具调用、多个文件、或有先后顺序的步骤",
                "开始前先写好清单",
                "一步一项，具体到你能指着它说做完了",
                "始终只有一项 `in_progress`",
                "在里程碑时更新清单：某项完成了、计划变了",
                "不要每做一步就更新",
                "列项永不删除",
                "不会做的项标为 `cancelled`",
                "默默丢掉一个未完成的项，会让推着你往前走的循环无声地结束",
                "不要重复渲染计划内容",
            ],
        )]),
        // 父表追加段末位：`remember`（与工具表顺序一致）；子表不含它 ⇒ 门控自然不命中。
        ToolPrompt::new(
            "remember",
            "向跨会话记忆写入一条持久事实（按必填的 scope 选落点）",
        )
        .with_guidelines(vec![this_tool(
            slot::REMEMBER_WHEN,
            &[
                "只在一条事实对以后的会话仍然成立时才用 `remember` 记它",
                "它还得是读代码看不出来的",
                "适合记：构建命令、环境约束、你已经踩过的坑、用户偏好",
                "不要记一次性的过程细节",
                "不要记代码或文档里已经写了的东西",
                "不要记只对这个任务成立的决策",
                "每条一句话，最多 160 字节",
                "更长会被拒",
                "`scope` 必填，不写会被拒",
                "默认 `user`，拿不准就选它",
                "`user` 写 ~/.yushan/USER.md，跨项目常驻，只有这个人看得见",
                "用户的偏好、习惯、风格、语言、常用工具链都归 `user`",
                "只有换个仓库就不成立的本仓事实才用 `project`",
                "`project` 写在仓库的 .yushan/memory/ 里，会进 git",
            ],
        )]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `remember` 的声明必须在 `todo` **之后** —— 声明序即父表追加段顺序，否则 `Available tools:` 清单与真实工具表错位。
    #[test]
    fn remember_declaration_follows_todo() {
        let names: Vec<&str> = builtin_prompts().iter().map(|p| p.tool.as_str()).collect();
        let todo = names
            .iter()
            .position(|n| *n == "todo")
            .expect("todo 必须已声明");
        let remember = names
            .iter()
            .position(|n| *n == "remember")
            .expect("remember 必须已声明");
        assert!(
            remember > todo,
            "`remember` 须在 `todo` 之后（与父表追加段顺序一致）；names = {names:?}"
        );
        assert_eq!(
            remember,
            names.len() - 1,
            "`remember` 是父表追加段末位；names = {names:?}"
        );
    }

    /// guideline 带「该记什么、不该记什么、≤160 B」三个判据。
    #[test]
    fn remember_prompt_carries_snippet_and_guideline() {
        let prompt = prompt_for("remember").expect("remember 必须有 prompt 声明");
        assert!(!prompt.snippet.is_empty(), "snippet 不得为空");
        assert!(
            prompt.snippet.len() < 100,
            "snippet 进工具表、逐字计费，必须一行极简；snippet = {:?}",
            prompt.snippet
        );
        assert_eq!(prompt.guidelines.len(), 1, "只声明一块 guideline");

        let block = &prompt.guidelines[0];
        assert_eq!(block.slot, slot::REMEMBER_WHEN);
        assert_eq!(block.gate, Gate::ThisTool);
        assert_eq!(block.scope, Scope::Always);
        assert_eq!(block.lines.len(), 14, "一条约束一行");

        let text = block.lines.join(" ");
        for keyword in ["以后", "代码", "160 字节"] {
            assert!(
                text.contains(keyword),
                "guideline 须含判据 {keyword:?}；text = {text}"
            );
        }
    }

    /// 全部内置声明的 `slot` 必须唯一 —— 重复会让渲染序取决于传入顺序。
    #[test]
    fn slots_are_unique() {
        let mut slots: Vec<u16> = builtin_prompts()
            .iter()
            .flat_map(|p| p.guidelines.iter().map(|g| g.slot))
            .collect();
        let total = slots.len();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), total, "guideline slot 必须全局唯一");
    }
}
