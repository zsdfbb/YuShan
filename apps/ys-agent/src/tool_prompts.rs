//! 工具在**每轮固定前缀**里的文本贡献（snippet + guideline，全部在此声明）：guideline 的渲染序由 [`slot`] 决定、与工具序无关 —— 乱序即改前缀字节 ⇒ 所有人的 prompt cache 失效。

use ys_tool::{Gate, GuidelineBlock, Scope, ToolPrompt};

use crate::prompt::{SUBAGENT_LIST_DESCRIPTION, SUBAGENT_SEND_DESCRIPTION};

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
        ToolPrompt::new("read", "Read file contents").with_guidelines(vec![
            block(
                slot::EXPLORE_ONE_COMMAND,
                Gate::AnyOf(READ_GROUP),
                Scope::Always,
                &[
                    "Explore with one command, not one call per lookup. For a lookup or count \
                     across files, write ONE command that prints the whole answer — a `for` loop, \
                     `rg -n --context 2`, an `awk`. Each message is a full model round-trip: ten \
                     small queries cost ten round-trips. `rg` respects .gitignore; bound output \
                     with `-m`, `-l`, or `| head -n`.",
                ],
            ),
            block(
                slot::READ_TOOLS_WIN,
                Gate::AnyOf(READ_GROUP),
                Scope::Always,
                &[
                    "Use read/grep/find/ls when the next step depends on what you just saw, when \
                     you need offset/limit on one file, or when one targeted lookup is the whole \
                     answer — `read paths=[...]` reads several known files at once",
                ],
            ),
            block(
                slot::START_WIDE,
                Gate::AnyOf(&["read", "grep"]),
                Scope::Always,
                &[
                    "Start wide when you don't know where the answer is: one broad search beats \
                     several small probes, then read what you found several files at a time. \
                     Keep line ranges narrow to hold a result's size down, not as the default",
                ],
            ),
            block(
                slot::NARRATE,
                Gate::AnyOf(NARRATE_TOOLS),
                Scope::MainOnly,
                &[
                    "Before the first tool call of a new request, say in one short sentence what \
                     you are about to do — the user must see the intent before any tool fires. \
                     After that, narrate only at milestones (target changed, conclusion reached, \
                     blocked). Each update is one short sentence, at most 120 characters, saying \
                     what you did or will do. Never state hypotheses or reasoning — those are \
                     internal and cost the user a large re-read.",
                ],
            ),
        ]),
    ]
}

/// `write` 与 `edit` 的声明（结构化写入三条 + 禁脚本一条）。
fn write_edit_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new("write", "Create or overwrite files").with_guidelines(vec![this_tool(
            slot::WRITE_ONLY_NEW,
            &["Use write only for new files or complete rewrites"],
        )]),
        ToolPrompt::new(
            "edit",
            "Make precise file edits with exact text replacement",
        )
        .with_guidelines(vec![
            this_tool(
                slot::EDIT_PRECISE,
                &["Use edit for precise changes (edits[].oldText must match exactly)"],
            ),
            this_tool(
                slot::EDIT_MULTI_LOCATION,
                &[
                    "To change several places in one file, use one edit call with several entries",
                ],
            ),
            this_tool(
                slot::EDIT_SMALL_OLDTEXT,
                &[
                    "Keep edits[].oldText as small as possible while still unique in the file",
                ],
            ),
            block(
                slot::WRITE_NOT_SCRIPTS,
                Gate::AnyOf(&["edit", "write"]),
                Scope::Always,
                &[
                    "Write with edit and write, never with scripts: one edit call per file \
                     (several entries for several places), one write call per new file. Splitting \
                     writes across calls is fine — a script skips the exact-match check",
                ],
            ),
        ]),
    ]
}

/// `bash` / `grep` / `find` / `ls` 的声明（`grep` 带 16 KiB 上限一条）。
fn search_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new("bash", "Execute bash commands"),
        ToolPrompt::new(
            "grep",
            "Search file contents for a pattern (respects .gitignore when ripgrep is available)",
        )
        .with_guidelines(vec![this_tool(
            slot::GREP_CAP,
            &[
                "The `grep` tool caps its result at 16 KiB regardless of `limit`: when it \
                 truncates, narrow with `glob`, `path`, or a more specific pattern instead of \
                 raising `limit`",
            ],        )]),
        ToolPrompt::new("find", "Search for files by glob pattern"),
        ToolPrompt::new("ls", "List directory contents"),
    ]
}

/// 图像与联网四条声明。
fn media_and_web_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new(
            "ocr",
            "Extract the text in an image together with its pixel positions; set word_boxes for \
             per-word coordinates",
        ),
        ToolPrompt::new(
            "view_image",
            "View a local image file when you need to see it. Use `ocr` instead when you need the \
             text in the image with its pixel positions. URLs are not accepted.",
        ),
        ToolPrompt::new(
            "websearch",
            "Search the web (tries the configured backends in a fixed order, stops at the first one \
             that answers)",
        )
        .with_guidelines(vec![this_tool(
            slot::WEBSEARCH,
            &["Use websearch for information outside the repository (API docs, error meanings)"],
        )]),
        ToolPrompt::new(
            "webfetch",
            "Fetch a URL as Markdown saved to a file, returning the head plus the full path \
             (continue with read offset= or grep, or pass prompt for a summary)",
        )
        .with_guidelines(vec![this_tool(
            slot::WEBFETCH,
            &[
                "Use webfetch to save a URL's content to a local file and get back only its head — \
                 read that path or grep it for more, and do not refetch the same URL. Pass prompt \
                 only when you need an answer rather than the page: it costs one extra model call",
            ],
        )]),    ]
}

/// 父表追加段：`bash_bg`（后台命令）。三条文案都只引用它，故单工具门控。
fn background_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new(
            "bash_bg",
            "Start a shell command in the background and get a handle back immediately; the \
             command keeps running while you do other work",
        )
        .with_guidelines(vec![
            this_tool(
                slot::BASH_BG_RUN,
                &[
                    "Run a command that takes more than a few seconds with bash_bg, then keep \
                     working on your own part — its result is delivered to you automatically when \
                     it finishes. Do NOT poll for it. If the turn ends first, the result arrives at \
                     the start of your next turn",
                ],
            ),
            this_tool(
                slot::BASH_BG_NO_SLEEP,
                &[
                    "Never use sleep to wait for something: start it with bash_bg; you will be \
                     notified when it finishes",
                ],
            ),        ]),
    ]
}

/// `subagent_async` 的声明（九条 guideline，首条并发槽位数是运行期插值）。
fn subagent_async_prompts() -> Vec<ToolPrompt> {
    vec![
        ToolPrompt::new(
            "subagent_async",
            "Start a sub-agent in the background and get a handle immediately; its result arrives \
             automatically when it finishes",
        )
        .with_guidelines(vec![
            this_tool_owned(
                slot::SUBAGENT_PARALLELISM,
                vec![format!(
                    "At most {} subagents run in parallel in one turn; extra calls queue. Dispatch \
                     only as many independent sub-tasks as you actually have.",
                    ys_component::DEFAULT_MAX_PARALLEL_TOOLS
                )],
            ),
            this_tool(
                slot::SUBAGENT_NO_POLL,
                &[
                    "Use subagent_async to keep a big self-contained investigation out of this \
                     context: it returns a handle at once, the sub-agent does NOT see this \
                     conversation, so `prompt` must stand alone, and its result is delivered to you \
                     automatically when it finishes — do NOT poll for it. Finish your own part and \
                     let the turn end; the result arrives as a new turn. Never claim a sub-agent is \
                     still running and never re-dispatch the same work",
                ],
            ),
            this_tool(
                slot::SUBAGENT_REPORT,
                &[
                    "When a sub-agent's result arrives, say in one line what it found and what you \
                     are doing next, then continue",
                ],
            ),
            this_tool(
                slot::SUBAGENT_BATCH,
                &[
                    "Scale the dispatch: one subagent is enough for a simple lookup. For truly \
                     independent sub-tasks, send ALL the `subagent_async` calls in ONE message — \
                     one batch runs concurrently, while one call per round runs them one after \
                     another (N times slower)",
                ],
            ),
            this_tool(
                slot::SUBAGENT_PROMPT_PARTS,
                &[
                    "Write each `prompt` with four parts: goal, expected output format, \
                     sources/tools to use, and explicit boundaries — vague prompts make the \
                     sub-agents repeat each other's work",
                ],
            ),
            this_tool(
                slot::SUBAGENT_DEPENDENCIES,
                &[
                    "Before dispatching several subagents, check their dependencies and write \
                     scopes. If a task uses another task's output or checks its changes, dispatch \
                     it only after the prerequisite's result arrives. Run tasks in parallel only \
                     when their outputs are independent and their write scopes do not overlap; \
                     serialize them when the scope is unclear",
                ],
            ),
            this_tool(
                slot::SUBAGENT_DIAGNOSTIC,
                &[
                    "If a subagent returns an error or is cancelled, read its diagnostic first, \
                     then either narrow the task and retry or report the failure to the user",
                ],
            ),
            this_tool(
                slot::SUBAGENT_COST,
                &[
                    "A subagent is not free: it is another inference call plus another system \
                     prompt — use it to save context, not just to use it",
                ],
            ),
            this_tool(
                slot::SUBAGENT_EXPLORE,
                &[
                    "Delegate exploration only when you have several independent questions that \
                     each need many rounds: send them in ONE message as `subagent_async` with \
                     `mode=\"explore\"` so they run in parallel, then trust their `path:line` \
                     findings. For one or two small lookups, search directly — an agent's cold \
                     start costs more than the lookup itself.",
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
                    "Call `subagent_list` BEFORE dispatching when work may already be in flight: \
                     it returns every running sub-agent with its handle and label. If one already \
                     covers the task, steer it with `subagent_send` instead of starting a second \
                     agent on the same files \u{2014} two writers on one file overwrite each other, and \
                     the damage usually surfaces late (a compile error, not a failing test)",
                ],
            ),
        ]),
        ToolPrompt::new("subagent_send", SUBAGENT_SEND_DESCRIPTION).with_guidelines(vec![
            this_tool(
                slot::SUBAGENT_SEND,
                &[
                    "Use subagent_send to steer a sub-agent that is still running: tell it to \
                     converge, add a constraint, or change direction, addressing it with the handle \
                     subagent_async returned (e.g. `sa3.2`). Your message reaches it at its next \
                     round boundary, not immediately, and does not interrupt the tool it is \
                     running. Any wording is fine, but it never replaces dispatching new work",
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
            "Maintain the task checklist: pass the COMPLETE list every call; mark abandoned \
             items `cancelled` instead of deleting them",
        )
        .with_guidelines(vec![this_tool(
            slot::TODO_MAINTAIN,
            &[
                "Use `todo` for multi-step work: 3 or more tool calls, several files, or ordered \
                 steps. Write the checklist before starting — one item per step, concrete enough \
                 that you can point at it and say it is done. Keep exactly one item `in_progress`. \
                 Update the list at milestones (an item finished, the plan changed), not after every \
                 action. Items are never deleted — an item you will not do is marked `cancelled`, \
                 because dropping an open item silently ends the loop that keeps you advancing",
            ],
        )]),
        // 父表追加段末位：`remember`（与工具表顺序一致）；子表不含它 ⇒ 门控自然不命中。
        ToolPrompt::new("remember", "Write one durable fact to cross-session memory")
            .with_guidelines(vec![this_tool(
                slot::REMEMBER_WHEN,
                &[
                    "Record a fact with `remember` only when it stays true in later sessions and \
                     reading the code would not tell you: build commands, environment constraints, \
                     traps you already fell into, user preferences. Do not record one-off process \
                     details, anything the code or docs already say, or a decision that holds only \
                     for this task. One sentence per entry, at most 160 bytes — longer text is \
                     rejected",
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
        assert_eq!(block.lines.len(), 1, "一块一块，正文不分行");

        let text = &block.lines[0];
        for keyword in ["stays true", "code", "160 bytes"] {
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
