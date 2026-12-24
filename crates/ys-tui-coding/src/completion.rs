//! 补全浮层 —— Tab 手动打开 / 边输边自动弹（判据见 [`auto_open_with_skills`]）、↑↓ 选择、Tab/Enter 填入、Esc 关闭；候选 = 内置命令表在前、skill（升序）居中、`/agent <name>` 专属项在后，与内置命令同名的 skill **不进候选**。

use crate::commands::{CommandSpec, all_commands, spec_line};
use crate::view::{AgentEntry, SkillEntry};

/// 一个补全候选项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionItem {
    /// 浮层里显示的一行（如 `/model [model_name]  — 切换模型`）。
    pub display: String,
    /// 选中后写回输入框的文本（如 `/model `）。
    pub replacement: String,
}

/// 浮层的交互状态。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompletionState {
    pub items: Vec<CompletionItem>,
    /// 当前高亮项（`items` 的下标；空列表时无意义）。
    pub selected: usize,
}

impl CompletionState {
    /// 当前选中项（越界返回 `None`）。
    pub fn current(&self) -> Option<&CompletionItem> {
        self.items.get(self.selected)
    }

    /// 高亮上移（到头回卷）。
    pub fn move_up(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.items.len() - 1
        } else {
            self.selected - 1
        };
    }

    /// 高亮下移（到尾回卷）。
    pub fn move_down(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.items.len();
    }
}

/// 一条命令 → 一个候选项。
pub fn item_for(spec: &CommandSpec) -> CompletionItem {
    CompletionItem {
        display: spec_line(spec),
        // 尾随空格：填进输入框后接着敲参数，不必再按一次空格
        replacement: format!("/{} ", spec.name),
    }
}

/// skill 的显示文本：`<command>  — <description>`；补全浮层与 `/skills` 选择器**共用**，且选择器靠它**反解**回 `command`（`Prompter::select` 只回传显示串），故此格式是承重的。
pub fn skill_label(skill: &SkillEntry) -> String {
    format!("/{}  — {}", skill.command, skill.description)
}

/// 一条 skill → 一个候选项。
pub fn skill_item_for(skill: &SkillEntry) -> CompletionItem {
    CompletionItem {
        display: skill_label(skill),
        // 尾随空格：接着敲参数（与内置命令同形）
        replacement: format!("/{} ", skill.command),
    }
}

/// 可被用户调用、且**未被内置命令遮蔽**的 skill，按 `command` 升序；`/` 浮层与 `/skills` 选择器共用。
pub fn selectable_skills(skills: &[SkillEntry]) -> Vec<&SkillEntry> {
    let mut picked: Vec<&SkillEntry> = skills
        .iter()
        .filter(|s| !all_commands().iter().any(|c| c.name == s.command))
        .collect();
    picked.sort_by(|a, b| a.command.cmp(&b.command));
    picked
}

/// skill 段的候选项（`bare` 是**不含前导 `/`** 的前缀，`""` = 全部）。
fn skill_items(skills: &[SkillEntry], bare: &str) -> Vec<CompletionItem> {
    selectable_skills(skills)
        .into_iter()
        .filter(|s| s.command.starts_with(bare))
        .map(skill_item_for)
        .collect()
}

/// `/agent <name>` 专属候选（仅首 token 为 `/agent` 时追加，按清单顺序）。
fn agent_items(agents: &[AgentEntry], token: &str) -> Vec<CompletionItem> {
    if token != "/agent" {
        return Vec::new();
    }
    agents
        .iter()
        .map(|a| {
            let desc = if a.description.trim().is_empty() {
                "切换主 agent"
            } else {
                a.description.as_str()
            };
            CompletionItem {
                display: format!("/agent {}  — {}", a.name, desc),
                replacement: format!("/agent {} ", a.name),
            }
        })
        .collect()
}

/// 全部候选条目（= 全部内置命令），顺序与 [`all_commands`] 一致，**不含 skill 与 agent**。
pub fn entries() -> Vec<CompletionItem> {
    entries_with_skills(&[], &[])
}

/// 全部候选条目：**内置命令（在前）+ skill（居中，按 `command` 升序）**。
pub fn entries_with_skills(
    skills: &[SkillEntry],
    agents: &[AgentEntry],
) -> Vec<CompletionItem> {
    let mut items: Vec<CompletionItem> = all_commands().iter().map(item_for).collect();
    items.extend(skill_items(skills, ""));
    items.extend(agent_items(agents, "/agent"));
    items
}

/// 按前缀过滤（`prefix` 含前导 `/`）：`"/"` → 全部，`"/zzz"` → 空；**不含 skill 与 agent**，是「无 skill 的调用形式」。
#[allow(dead_code)]
pub fn matches(prefix: &str) -> Vec<CompletionItem> {
    matches_with_skills(prefix, &[], &[])
}

/// 按前缀过滤内置命令 + skill + `/agent <name>`（顺序同 [`entries_with_skills`]）。
pub fn matches_with_skills(
    prefix: &str,
    skills: &[SkillEntry],
    agents: &[AgentEntry],
) -> Vec<CompletionItem> {
    let bare = prefix.strip_prefix('/').unwrap_or(prefix);
    let mut items: Vec<CompletionItem> = all_commands()
        .iter()
        .filter(|spec| spec.name.starts_with(bare))
        .map(item_for)
        .collect();
    items.extend(skill_items(skills, bare));
    items.extend(agent_items(agents, prefix));
    items
}

/// 尝试打开浮层：输入必须 `/` 开头且至少命中一条命令，否则 `None`（Tab 无效）；**不含 skill 与 agent**。
#[allow(dead_code)]
pub fn open(input: &str) -> Option<CompletionState> {
    open_with_skills(input, &[], &[])
}

/// 同 [`open`]，但候选里带上 skill 与 `/agent <name>`（设计与 [`crate::commands::parse_with_skills`] 同源）。
pub fn open_with_skills(
    input: &str,
    skills: &[SkillEntry],
    agents: &[AgentEntry],
) -> Option<CompletionState> {
    if !input.starts_with('/') {
        return None;
    }
    let token = input.split_whitespace().next().unwrap_or("");
    let items = matches_with_skills(token, skills, agents);
    if items.is_empty() {
        return None;
    }
    Some(CompletionState { items, selected: 0 })
}

/// 边输边弹的判据，比 [`open_with_skills`] 严：光有 `/` 不弹（会盖住聊天）、光标已越过首 token 不弹（人在敲参数）、**首 token 已是某条候选的完整名**时不弹（此时 Enter 该提交命令）。
///
/// `cursor` 是**字符**索引（同 [`crate::input::InputBuffer::cursor`]）。
/// Tab 的手动路径仍走 [`open_with_skills`]，不受这些限制。
pub fn auto_open_with_skills(
    input: &str,
    cursor: usize,
    skills: &[SkillEntry],
    agents: &[AgentEntry],
) -> Option<CompletionState> {
    let token = input.split_whitespace().next().unwrap_or("");
    if token.chars().count() < 2 {
        return None;
    }
    // 光标前出现空白 ⇒ 开始敲参数了（`/model gpt-4o`），首 token 的候选不再相干。
    if input.chars().take(cursor).any(char::is_whitespace) {
        return None;
    }
    let items = matches_with_skills(token, skills, agents);
    // 已经敲完整：`/status` 回车要执行命令，弹层会把这一下变成「填入」。
    if items.iter().any(|i| i.replacement.trim_end() == token) {
        return None;
    }
    if items.is_empty() {
        return None;
    }
    Some(CompletionState { items, selected: 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_entries_mirror_the_command_table() {
        let items = entries();
        assert_eq!(items.len(), all_commands().len());
        for (item, spec) in items.iter().zip(all_commands()) {
            assert_eq!(
                item.display,
                format!("{}  — {}", prefix_with_hint(spec), spec.description)
            );
            assert_eq!(item.replacement, format!("/{} ", spec.name));
        }
    }

    fn prefix_with_hint(spec: &CommandSpec) -> String {
        match spec.arg_hint {
            Some(h) => format!("/{} {h}", spec.name),
            None => format!("/{}", spec.name),
        }
    }

    #[test]
    fn test_display_format_matches_design_mockup() {
        let model = entries()
            .into_iter()
            .find(|i| i.display.starts_with("/model"))
            .expect("命令表里应有 /model");
        assert_eq!(
            model.display,
            "/model [model_name]  — 切换模型（无参时浮层选择）"
        );
        assert_eq!(model.replacement, "/model ");
    }

    #[test]
    fn test_matches_filters_by_prefix() {
        let mo = matches("/mo");
        assert_eq!(mo.len(), 1, "只有 model：{mo:?}");
        assert_eq!(mo[0].replacement, "/model ");

        assert_eq!(matches("/").len(), all_commands().len(), "光 `/` 给全部");
        assert!(matches("/zzz").is_empty(), "无命中即空");
        assert!(matches("/c").iter().any(|i| i.replacement == "/copy "));
        assert!(matches("/c").iter().any(|i| i.replacement == "/compact "));
    }

    #[test]
    fn test_open_requires_slash_and_a_hit() {
        assert!(open("hello").is_none(), "非 / 开头不补全");
        assert!(open("").is_none());
        assert!(open("/zzz").is_none(), "无命中不开浮层");
        let state = open("/").expect("`/` 开全部");
        assert_eq!(state.selected, 0);
        assert_eq!(state.items.len(), all_commands().len());
    }

    /// 已经带上参数时只看**第一个词**，浮层照样能开（`/model ` 后按 Tab）。
    #[test]
    fn test_open_uses_first_token_only() {
        let state = open("/model ").expect("第一个词是 /model");
        assert_eq!(state.items.len(), 1);
        assert!(open("/model gpt-4o").is_some());
    }

    #[test]
    fn test_current_respects_bounds() {
        let state = CompletionState::default();
        assert!(state.current().is_none(), "空列表无选中项");

        let state = CompletionState {
            items: vec![CompletionItem {
                display: "/help".into(),
                replacement: "/help ".into(),
            }],
            selected: 1, // 越界
        };
        assert!(state.current().is_none());
    }

    #[test]
    fn test_current_returns_selected() {
        let state = CompletionState {
            items: vec![
                CompletionItem {
                    display: "a".into(),
                    replacement: "a".into(),
                },
                CompletionItem {
                    display: "b".into(),
                    replacement: "b".into(),
                },
            ],
            selected: 1,
        };
        assert_eq!(state.current().unwrap().display, "b");
    }

    #[test]
    fn test_move_up_down_wrap_around() {
        let mut state = open("/").unwrap();
        let n = state.items.len();
        assert!(n >= 3, "至少三条命令");

        state.move_down();
        assert_eq!(state.selected, 1);
        state.move_up();
        assert_eq!(state.selected, 0);
        state.move_up();
        assert_eq!(state.selected, n - 1, "到头回卷到尾");
        state.move_down();
        assert_eq!(state.selected, 0, "到尾回卷到头");
    }

    #[test]
    fn test_move_on_empty_state_is_noop() {
        let mut state = CompletionState::default();
        state.move_up();
        state.move_down();
        assert_eq!(state.selected, 0);
        assert!(state.current().is_none());
    }

    // skill 候选（与 `parse_with_skills` 同源、同硬序）

    fn skill(command: &str, description: &str) -> SkillEntry {
        SkillEntry {
            command: command.into(),
            label: command.into(),
            description: description.into(),
        }
    }

    /// 内置在前、skill 在后，且 skill 段按 `command` **升序**（与传入顺序无关）。
    #[test]
    fn test_entries_with_skills_orders_builtin_first_then_sorted_skills() {
        let skills = [skill("zeta", "z"), skill("alpha", "a"), skill("mid", "m")];
        let items = entries_with_skills(&skills, &[]);
        let builtin_len = all_commands().len();
        assert_eq!(items.len(), builtin_len + 3);

        for (i, spec) in all_commands().iter().enumerate() {
            assert_eq!(
                items[i].replacement,
                format!("/{} ", spec.name),
                "内置段保持表序"
            );
        }
        let skill_section: Vec<&str> = items[builtin_len..]
            .iter()
            .map(|i| i.replacement.as_str())
            .collect();
        assert_eq!(
            skill_section,
            vec!["/alpha ", "/mid ", "/zeta "],
            "skill 段按 command 升序"
        );

        let one = entries_with_skills(&[skill("alpha", "甲")], &[]);
        assert_eq!(one[builtin_len].display, "/alpha  — 甲");
        assert_eq!(one[builtin_len].replacement, "/alpha ");
    }

    /// 与内置命令同名的 skill **不进候选**（否则浮层会出现两行一样的 `/status`）。
    #[test]
    fn test_skill_shadowed_by_builtin_is_not_offered() {
        let skills = [skill("status", "想遮蔽 /status"), skill("zeta", "z")];
        let items = entries_with_skills(&skills, &[]);
        assert_eq!(items.len(), all_commands().len() + 1, "同名 skill 被吃掉");
        assert_eq!(
            items.iter().filter(|i| i.replacement == "/status ").count(),
            1
        );
        assert!(items.iter().any(|i| i.replacement == "/zeta "));
    }

    /// `matches_with_skills` 两段都按前缀过滤。
    #[test]
    fn test_matches_with_skills_filters_both_sections() {
        let skills = [skill("commit", "提交"), skill("compact-notes", "笔记")];
        let got: Vec<String> = matches_with_skills("/co", &skills, &[])
            .into_iter()
            .map(|i| i.replacement)
            .collect();
        assert_eq!(
            got,
            vec![
                "/copy ",
                "/context ",
                "/compact ",
                "/commit ",
                "/compact-notes "
            ],
            "内置（表序）在前，skill（升序）在后"
        );

        let only: Vec<String> = matches_with_skills("/commit", &skills, &[])
            .into_iter()
            .map(|i| i.replacement)
            .collect();
        assert_eq!(only, vec!["/commit "], "只有 skill 命中时也返回");
        assert!(matches_with_skills("/zzz", &skills, &[]).is_empty());
    }

    /// `open_with_skills`：skill 命中也能开浮层；无命中仍 `None`（Tab 无效）。
    #[test]
    fn test_open_with_skills_hits_and_misses() {
        let skills = [skill("git-status", "看仓库状态")];
        assert!(
            open_with_skills("hello", &skills, &[]).is_none(),
            "非 / 开头不补全"
        );
        assert!(
            open_with_skills("/zzz", &skills, &[]).is_none(),
            "无命中不开浮层"
        );

        let state = open_with_skills("/git", &skills, &[]).expect("skill 命中即开浮层");
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].replacement, "/git-status ");
        assert_eq!(state.items[0].display, "/git-status  — 看仓库状态");
        assert_eq!(state.selected, 0);

        assert!(
            open_with_skills("/git-status x", &skills, &[]).is_some(),
            "只看第一个词"
        );
    }

    /// 薄包装的正确性：`entries` / `matches` / `open` ≡ 各自的 `_with_skills(.., &[])`。
    #[test]
    fn test_legacy_wrappers_equal_empty_skills_variants() {
        assert_eq!(entries(), entries_with_skills(&[], &[]));
        for prefix in ["/", "/m", "/mo", "/zzz", "mo"] {
            assert_eq!(
                matches(prefix),
                matches_with_skills(prefix, &[], &[]),
                "前缀 `{prefix}`"
            );
        }
        for input in ["/", "/mo", "/model ", "/zzz", "hello", ""] {
            assert_eq!(
                open(input),
                open_with_skills(input, &[], &[]),
                "输入 `{input}`"
            );
        }
    }

    /// `/keybind` 必须出现在**补全浮层**与 `/help` 里（试不出来就等于没有）。
    #[test]
    fn test_keybind_is_discoverable_via_completion_and_help() {
        let items = matches("/keyb");
        assert!(
            items.iter().any(|i| i.replacement == "/keybind "),
            "补全必须给出 /keybind：{items:?}"
        );
        let help = crate::commands::help_text();
        assert!(help.contains("/keybind"), "命令索引必须列 keybind");
    }

    /// `/theme` 在**三个面**上同源：命令表、补全浮层、`/help` 正文；真正要守的是**无重名**，不写死条数。
    #[test]
    fn test_theme_in_commands_and_completion() {
        let specs = all_commands();
        let mut names: Vec<&str> = specs.iter().map(|s| s.name).collect();
        names.sort_unstable();
        let deduped = {
            let mut n = names.clone();
            n.dedup();
            n
        };
        assert_eq!(names, deduped, "命令表不得有重名");
        let theme = specs
            .iter()
            .find(|s| s.name == "theme")
            .expect("命令表里必须有 theme");
        assert_eq!(theme.arg_hint, Some("[name]"));
        assert!(!theme.description.is_empty());

        // 输入 `/them`：唯一命中 theme（`/th` 也会命中 `/thinking`），接受后回填串带尾随空格。
        let hits = open("/them").expect("`/them` 应开浮层");
        assert_eq!(hits.items.len(), 1, "只有 theme：{hits:?}");
        assert_eq!(hits.items[0].replacement, "/theme ");
        assert_eq!(hits.items[0].display, "/theme [name]  — 切换配色主题");
        // 短前缀 `/th` 则不应漏掉 theme（与 thinking 并列命中，两者都在）。
        let both: Vec<String> = matches_with_skills("/th", &[], &[])
            .into_iter()
            .map(|i| i.replacement)
            .collect();
        assert_eq!(both, vec!["/thinking ", "/theme "], "表序：thinking 在前");

        // `/help` 正文同样看得到（与浮层同源）。
        assert!(
            crate::commands::help_text().contains("/theme [name]"),
            "`/help` 必须列出 /theme"
        );
    }

    fn agent(name: &str, desc: &str) -> AgentEntry {
        AgentEntry {
            name: name.into(),
            description: desc.into(),
        }
    }

    /// `/agent` + Tab 出 agent 候选：内置 `/agent` 在前，agent 专属项在后，replacement 带尾随空格。
    #[test]
    fn test_open_agent_tab_offers_agent_names() {
        let skills = [skill("agent-tools", "工具技能")];
        let agents = [agent("general", "通用"), agent("reviewer", "审查代码")];
        let state = open_with_skills("/agent", &skills, &agents).expect("`/agent` 应开浮层");
        let reps: Vec<&str> = state.items.iter().map(|i| i.replacement.as_str()).collect();
        assert_eq!(
            reps,
            vec![
                "/agent ",
                "/agent-tools ",
                "/agent general ",
                "/agent reviewer "
            ]
        );
        assert_eq!(state.items[2].display, "/agent general  — 通用");
        assert_eq!(state.items[3].display, "/agent reviewer  — 审查代码");
        assert_eq!(state.selected, 0);

        let empty_desc = open_with_skills("/agent", &[], &[agent("worker", "  ")]).unwrap();
        assert_eq!(empty_desc.items[1].display, "/agent worker  — 切换主 agent");
    }

    /// `/` 浮层顺序不变：内置命令在前、skill 居中，agent 专属项只在首 token 为 `/agent` 时追加。
    #[test]
    fn test_entries_order_builtin_then_skills_then_agents() {
        let skills = [skill("zeta", "z"), skill("alpha", "a")];
        let agents = [agent("reviewer", "审查")];
        let items = entries_with_skills(&skills, &agents);
        let builtin_len = all_commands().len();
        assert_eq!(items.len(), builtin_len + 3);
        assert_eq!(items[builtin_len].replacement, "/alpha ");
        assert_eq!(items[builtin_len + 1].replacement, "/zeta ");
        assert_eq!(items[builtin_len + 2].replacement, "/agent reviewer ");

        let slash = open_with_skills("/", &skills, &agents).unwrap();
        let reps: Vec<&str> = slash.items.iter().map(|i| i.replacement.as_str()).collect();
        assert_eq!(&reps[..builtin_len], entries_with_skills(&[], &[]).iter().map(|i| i.replacement.as_str()).collect::<Vec<_>>());
        assert!(!reps.contains(&"/agent reviewer "), "`/` 不追加 agent 专属项");
    }

    /// `auto_open` 完整命令不弹判据不变（含 `/agent` 完整名）。
    #[test]
    fn test_auto_open_full_command_stays_silent() {
        let agents = [agent("reviewer", "审查")];
        assert!(auto_open_with_skills("/status", 7, &[], &agents).is_none());
        assert!(auto_open_with_skills("/agent", 6, &[], &agents).is_none());
        assert!(auto_open_with_skills("/agent ", 7, &[], &agents).is_none());
        assert!(auto_open_with_skills("/ag", 3, &[], &agents).is_some());
    }
}
