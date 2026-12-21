//! 角色定义模块（两层根扫描 / frontmatter 校验 / 唯一取名字口 `find`）：扫描根由调用方显式传入 `[<cwd>/.yushan/agents, <home>/.yushan/agents]`（`roots[0]` = 项目级，顺序即优先级），一个角色 = 一个含 `AGENT.md` 的目录；本模块零新依赖、有界读、不 print，诊断作为返回值。

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::path::{Path, PathBuf};

use ys_core::EffortLevel;

use crate::skills::{self, Key, Scope};

/// `general` / `explore` 由代码保证语义（子表过滤、explore 提示逐字契约、16 轮/300 s 预算），定义目录不得覆盖。
const RESERVED_NAMES: &[&str] = &["general", "explore"];

/// 内置主 agent 的一条定义（代码写定，不来自磁盘）。
struct BuiltinRole {
    name: &'static str,
    description: &'static str,
    /// 允许集（基础 11 元里挑）。
    tools: &'static [&'static str],
    /// 装配期钉住的沙箱档位（`"ro"` = 只读）。
    sandbox: &'static str,
    prompt: &'static str,
}

/// 内置主 agent 的唯一来源：不进磁盘扫描结果，磁盘同名目录不得覆盖它。
const BUILTIN_ROLES: &[BuiltinRole] = &[BuiltinRole {
    name: "plan",
    description: "Read-only planner: investigate and produce a plan without changing files",
    tools: &[
        "read",
        "bash",
        "grep",
        "find",
        "ls",
        "ocr",
        "view_image",
        "websearch",
        "webfetch",
    ],
    sandbox: "ro",
    prompt: PLAN_PROMPT,
}];

/// `plan` 的角色正文：只写代码读不出来的约束（怎么交付计划）；沙箱那一句由 [`prompt_body`] 按真实档位追加。
const PLAN_PROMPT: &str = "You are the `plan` agent: you investigate and produce a plan, you do not execute it.\n\n\
Constraints of this role:\n\
- You cannot modify files in the workspace: `write` and `edit` are not available.\n\
- You cannot dispatch subagents (`subagent_async` is not available), and `remember` is not\n\
  available either — its target file lives inside the workspace.\n\n\
How to work:\n\
1. Read the relevant code, `git diff`, `git log` to understand the current state.\n\
2. State the plan as text: ordered steps, each naming the file or symbol it touches.\n\
3. End by telling the user to run `/agent general` (or press Shift+Tab) when they are ready\n\
   for the plan to be executed.\n";

/// 有沙箱时的补充约束：`bash` 被 `ro` 挡住，这正常。
const SANDBOX_ON_NOTE: &str = "Shell commands run in a read-only sandbox over the workspace (`/tmp` is writable). A denied write means the sandbox is working, not that a tool is broken.";
/// 无沙箱时的补充约束：`bash` 不再被拦，得靠模型自己不去写。
const SANDBOX_OFF_NOTE: &str = "No sandbox is active in this session, so `bash` can modify the workspace — do not use it to write, edit or delete files.";

/// 角色的**实际**提示正文：沙箱状态是装配期事实，按它会话地说（`plan` 的 `ro` 压过 off，但真拿不到沙箱时仍要讲实话）。
pub fn prompt_body(def: &RoleDef, has_sandbox: bool) -> String {
    if !is_readonly_builtin(&def.name) {
        return def.prompt.clone();
    }
    let note = if has_sandbox {
        SANDBOX_ON_NOTE
    } else {
        SANDBOX_OFF_NOTE
    };
    format!("{}\n{note}\n", def.prompt.trim_end())
}

/// 内置主 agent 的名字表（磁盘同名目录一律拒收）。
fn builtin_names() -> Vec<&'static str> {
    BUILTIN_ROLES.iter().map(|role| role.name).collect()
}

/// 按名取内置角色定义；`path` 是非磁盘 locator `builtin:<name>`（只用于 `<role source="…">` 与诊断）。
pub fn builtin(name: &str) -> Option<RoleDef> {
    let role = BUILTIN_ROLES.iter().find(|role| role.name == name)?;
    Some(RoleDef {
        name: role.name.to_string(),
        label: role.name.to_string(),
        description: role.description.to_string(),
        tools: Some(role.tools.iter().map(|t| (*t).to_string()).collect()),
        model: None,
        effort: None,
        prompt: role.prompt.to_string(),
        path: PathBuf::from(format!("builtin:{}", role.name)),
        scope: Scope::Project,
    })
}

/// 是否是需要只读沙箱的内置角色（`sandbox = "ro"`）。
pub fn is_readonly_builtin(name: &str) -> bool {
    BUILTIN_ROLES
        .iter()
        .any(|role| role.name == name && role.sandbox == "ro")
}

/// 一个角色定义的全部已知信息（扫描期的有界读恰好能给出这些）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleDef {
    /// 目录名 = 角色名（`/agent <name>`、`agent:"<name>"`、Shift-Tab 轮转都用它）。
    pub name: String,
    /// frontmatter 的 `name`，**仅显示用**（缺失或为空时 = [`RoleDef::name`]）。
    pub label: String,
    /// frontmatter 的 `description`，**已单行化**。
    pub description: String,
    /// 允许集；`None` = 基础 11 元全给。
    pub tools: Option<Vec<String>>,
    /// frontmatter 的 `model`（`None` = 继承）。
    pub model: Option<String>,
    /// frontmatter 的 `effort` 原始串（扫描期已校验过 [`EffortLevel`] 可解析）。
    pub effort: Option<String>,
    /// `AGENT.md` 正文（有界读）。
    pub prompt: String,
    /// `AGENT.md` 路径（原样拼接、不 `canonicalize`）。
    pub path: PathBuf,
    /// 发现源（仅用于去重与诊断）。
    pub scope: Scope,
}

/// 扫描显式给出的 roots，返回（角色, 诊断）：`roots[0]` ⇒ 项目级、`roots[1..]` ⇒ 用户级（位置即优先级）；同名遮蔽与 `skills::scan` 同规（保留项目级）。
pub fn scan(roots: &[PathBuf]) -> (Vec<RoleDef>, Vec<String>) {
    let mut found: Vec<RoleDef> = Vec::new();
    let mut diags: Vec<String> = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        let scope = if index == 0 {
            Scope::Project
        } else {
            Scope::User
        };
        found.extend(scan_root(root, scope, &mut diags));
    }
    diags.extend(shadow_diagnostics(&found));
    (dedupe(found), diags)
}

/// 按名去重（project > user，整条替换）并按名升序 —— 与 `skills::normalise` 同规。
fn dedupe(raw: Vec<RoleDef>) -> Vec<RoleDef> {
    let mut best: BTreeMap<String, RoleDef> = BTreeMap::new();
    for role in raw {
        match best.entry(role.name.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(role);
            }
            Entry::Occupied(mut slot) => {
                if role.scope.priority() > slot.get().scope.priority() {
                    slot.insert(role);
                }
            }
        }
    }
    best.into_values().collect()
}

/// 角色定义的**唯一取名字口**（主切换 / Tab / 派发 / `--resume` 恢复四条路径共用）；`"general"` / `""` / 未知名一律 `Err`，未知名正文自带可用清单。
pub fn find<'a>(defs: &'a [RoleDef], name: &str) -> Result<&'a RoleDef, String> {
    let name = name.trim();
    if name.is_empty() || RESERVED_NAMES.contains(&name) {
        return Err(format!(
            "`{name}` 不是自定义角色；可用：{}",
            available(defs).join(", ")
        ));
    }
    defs.iter()
        .find(|role| role.name == name)
        .ok_or_else(|| format!("未知角色 `{name}`；可用：{}", available(defs).join(", ")))
}

/// 主面（`/agent` 切换 / `--agent` / `--resume` 恢复）的取名字口：内置表优先，再看磁盘。
pub fn find_main(defs: &[RoleDef], name: &str) -> Result<RoleDef, String> {
    let name = name.trim();
    if let Some(role) = builtin(name) {
        return Ok(role);
    }
    find(defs, name).cloned()
}

/// UI 角色清单（`/agent` 清单 / Shift-Tab 轮转 / 状态行候选）：`general` 恒首位，然后是内置 + 磁盘按名升序。
pub fn agent_list(defs: &[RoleDef]) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = defs
        .iter()
        .map(|role| (role.name.clone(), role.description.clone()))
        .collect();
    entries.extend(
        BUILTIN_ROLES
            .iter()
            .map(|role| (role.name.to_string(), role.description.to_string())),
    );
    entries.sort();
    entries.dedup_by(|a, b| a.0 == b.0);
    let mut out = vec![("general".to_string(), GENERAL_DESCRIPTION.to_string())];
    out.extend(entries);
    out
}

/// `general` 的描述（内置，无磁盘定义可读）。
const GENERAL_DESCRIPTION: &str = "General-purpose coding agent (read and modify the workspace)";

/// 可选角色清单：`["general", <自定义名按名升序>]`。
pub fn available(defs: &[RoleDef]) -> Vec<String> {
    let mut names: Vec<String> = defs.iter().map(|role| role.name.clone()).collect();
    names.sort();
    names.dedup();
    let mut out = vec!["general".to_string()];
    out.extend(names);
    out
}

/// 扫描根里第一个「不能当角色名」的字符（空白或控制字符），无则 `None`。
fn first_illegal_name_char(name: &str) -> Option<char> {
    name.chars().find(|c| c.is_whitespace() || c.is_control())
}

/// 扫一个 root（只下探一层）：目录含 `AGENT.md` 才是一个角色；坏定义只让那一条失效。
fn scan_root(root: &Path, scope: Scope, diags: &mut Vec<String>) -> Vec<RoleDef> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };

    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        dirs.push((name, path));
    }
    // readdir 顺序不保证 ⇒ 显式排序：诊断与返回值的可复现性都靠它。
    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (name, dir) in dirs {
        if let Some(bad) = first_illegal_name_char(&name) {
            diags.push(format!(
                "agent 目录名 {name:?} 含空白/控制字符 {bad:?}，已跳过（角色名不能含空白）"
            ));
            continue;
        }
        let path = dir.join("AGENT.md");
        if !path.is_file() {
            continue;
        }
        if let Some(def) = load_role(&name, &path, scope, diags) {
            out.push(def);
        }
    }
    out
}

/// 读并校验一份 `AGENT.md`：任何一条规则不过 ⇒ `None` + 一行诊断（`description` 缺失除外，与 skill 同规）。
fn load_role(name: &str, path: &Path, scope: Scope, diags: &mut Vec<String>) -> Option<RoleDef> {
    if RESERVED_NAMES.contains(&name) || builtin_names().contains(&name) {
        diags.push(format!(
            "agent {name}: 内置/保留名（{}）不可被磁盘目录覆盖 —— 已跳过 {}",
            RESERVED_NAMES
                .iter()
                .chain(builtin_names().iter())
                .copied()
                .collect::<Vec<_>>()
                .join(" / "),
            path.display()
        ));
        return None;
    }
    let head = skills::read_head(path)?;
    let fm = skills::parse_frontmatter(&head);
    // `description` 缺失或为空 ⇒ **整条不加载**且不产诊断（与 skill 同规），优先于其它字段校验。
    let description = skills::non_empty(fm.description.as_deref())?;

    for (key, ch) in &fm.dropped {
        if *key == Key::Tools {
            diags.push(format!(
                "agent {name}: `tools` 只接受逗号分隔字符串（如 `tools: read, grep`），`[a, b]` 形式不支持（值以 `{ch}` 开头）—— 已跳过该角色"
            ));
            return None;
        }
    }

    let label = skills::non_empty(fm.name.as_deref()).unwrap_or_else(|| name.to_string());

    let tools = match tools_field(name, fm.tools.as_deref(), diags) {
        Field::Keep(value) => value,
        Field::Reject => return None,
    };
    let model = skills::non_empty(fm.model.as_deref());
    let effort = match effort_field(name, fm.effort.as_deref(), diags) {
        Field::Keep(value) => value,
        Field::Reject => return None,
    };

    let prompt = skills::load_body(path, skills::BODY_CAP_BYTES)
        .map_err(|err| diags.push(format!("agent {name}: {err} —— 已跳过该角色")))
        .ok()?;

    Some(RoleDef {
        name: name.to_string(),
        label,
        description,
        tools,
        model,
        effort,
        prompt,
        path: path.to_path_buf(),
        scope,
    })
}

/// 一个 frontmatter 字段的校验结果：`Keep(None)` = 缺省（继承 / 全给），`Reject` = 整条角色跳过。
enum Field<T> {
    Keep(Option<T>),
    Reject,
}

/// 校验 `tools`：逗号分隔字符串 → 允许集；含 6 个追加段名之一 ⇒ 整条拒绝（结构性不可递归）。
fn tools_field(name: &str, raw: Option<&str>, diags: &mut Vec<String>) -> Field<Vec<String>> {
    let Some(raw) = raw else {
        return Field::Keep(None);
    };
    let names: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect();
    if names.is_empty() {
        return Field::Keep(None);
    }
    let appended: Vec<&str> = names
        .iter()
        .filter(|item| crate::toolset::APPENDED_TOOL_NAMES.contains(&item.as_str()))
        .map(String::as_str)
        .collect();
    if !appended.is_empty() {
        diags.push(format!(
            "agent {name}: `tools` 不得含追加段工具（{}）—— 已跳过该角色",
            appended.join(", ")
        ));
        return Field::Reject;
    }
    let base = crate::toolset::builtin_tool_names();
    let mut allowed: Vec<String> = Vec::new();
    for item in &names {
        if base.iter().any(|known| known == item) {
            if !allowed.contains(item) {
                allowed.push(item.clone());
            }
        } else {
            diags.push(format!("agent {name}: tools 里 `{item}` 不存在，已忽略"));
        }
    }
    if allowed.is_empty() {
        diags.push(format!(
            "agent {name}: 过滤后工具表为空（允许集 {} 都不存在）—— 已跳过该角色",
            names.join(", ")
        ));
        return Field::Reject;
    }
    Field::Keep(Some(allowed))
}

/// 校验 `effort`：必须是 [`EffortLevel`] 的七个规范拼写之一，否则整条跳过。
fn effort_field(name: &str, raw: Option<&str>, diags: &mut Vec<String>) -> Field<String> {
    let Some(value) = skills::non_empty(raw) else {
        return Field::Keep(None);
    };
    if value.parse::<EffortLevel>().is_err() {
        diags.push(format!(
            "agent {name}: `effort` 只能是 off/minimal/low/medium/high/xhigh/max，收到 {value:?} —— 已跳过该角色"
        ));
        return Field::Reject;
    }
    Field::Keep(Some(value))
}

/// 同名遮蔽诊断（**不改变返回值**，只产线）：每个被遮蔽的角色一行，按名排序输出。
fn shadow_diagnostics(roles: &[RoleDef]) -> Vec<String> {
    let mut groups: BTreeMap<&str, Vec<&RoleDef>> = BTreeMap::new();
    for role in roles {
        groups.entry(role.name.as_str()).or_default().push(role);
    }
    let mut diags = Vec::new();
    for (name, group) in groups {
        if group.len() < 2 {
            continue;
        }
        let winner = group
            .iter()
            .enumerate()
            .max_by_key(|(_, role)| role.scope.priority())
            .map(|(i, _)| i)
            .unwrap_or(0);
        for (index, role) in group.iter().enumerate() {
            if index == winner {
                continue;
            }
            diags.push(format!(
                "agent {name}: {} 级遮蔽 {} 级（保留 {}）",
                group[winner].scope.label(),
                role.scope.label(),
                group[winner].path.display()
            ));
        }
    }
    diags
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 进程内唯一临时目录（原子序号 + `process::id()`，并行安全）。
    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_roles_{tag}_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 在 `root/<name>/AGENT.md` 落一份角色定义，返回 `AGENT.md` 路径。
    fn write_role(root: &Path, name: &str, content: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("AGENT.md");
        std::fs::write(&path, content).unwrap();
        path
    }

    /// 合成条目（不落盘）：断言 `find` / `available` 用。
    fn synthetic(name: &str, scope: Scope) -> RoleDef {
        RoleDef {
            name: name.to_string(),
            label: name.to_string(),
            description: format!("{name} role"),
            tools: None,
            model: None,
            effort: None,
            prompt: String::new(),
            path: PathBuf::from(format!("/{name}/AGENT.md")),
            scope,
        }
    }

    const GOOD: &str = "---\nname: Code Reviewer\ndescription: Review code\ntools: read, grep, ls\n---\n\nYou review code.\n";

    /// 两层根：项目级同名目录胜（整条替换）并产遮蔽诊断。
    #[test]
    fn project_role_shadows_user_role_with_diagnostic() {
        let project = temp_dir("shadow_project");
        let user = temp_dir("shadow_user");
        write_role(&project, "reviewer", GOOD);
        write_role(
            &user,
            "reviewer",
            "---\ndescription: User reviewer\n---\n\nuser body\n",
        );

        let (roles, diags) = scan(&[project.clone(), user.clone()]);
        assert_eq!(roles.len(), 1, "同名去重后只应有一条：{roles:?}");
        assert_eq!(roles[0].scope, Scope::Project, "项目级必须胜");
        assert_eq!(roles[0].description, "Review code");
        assert_eq!(roles[0].prompt.trim(), "You review code.");
        assert!(
            diags.iter().any(|d| d.contains("遮蔽")
                && d.contains("project")
                && d.contains("user")
                && d.contains("保留")),
            "须产遮蔽诊断：{diags:?}"
        );

        let _ = std::fs::remove_dir_all(&project);
        let _ = std::fs::remove_dir_all(&user);
    }

    /// `tools: [read, grep]` 不接受 —— 整条跳过 + 诊断点名写法（现有 frontmatter 把裸 `[` 丢弃）。
    #[test]
    fn array_style_tools_is_rejected_with_writing_hint() {
        let root = temp_dir("tools_array");
        write_role(
            &root,
            "reviewer",
            "---\ndescription: Review code\ntools: [read, grep]\n---\n\nbody\n",
        );

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert!(roles.is_empty(), "`[a, b]` 形式必须整条跳过：{roles:?}");
        assert!(
            diags
                .iter()
                .any(|d| d.contains("agent reviewer") && d.contains("逗号分隔")),
            "诊断须点名写法：{diags:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 允许集含追加段名（`subagent_async` / `todo`）⇒ 整条拒绝 + 诊断（结构性不可递归）。
    #[test]
    fn appended_tool_name_in_allow_set_is_rejected() {
        let root = temp_dir("appended");
        write_role(
            &root,
            "reviewer",
            "---\ndescription: Review code\ntools: read, subagent_async, todo\n---\n\nbody\n",
        );

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert!(roles.is_empty(), "含追加段名字必须整条拒绝：{roles:?}");
        assert!(
            diags
                .iter()
                .any(|d| d.contains("subagent_async") && d.contains("已跳过该角色")),
            "诊断须点名被拒的工具：{diags:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `effort` 非法 ⇒ 整条不加载 + 诊断点名合法档位。
    #[test]
    fn invalid_effort_skips_role_with_diagnostic() {
        let root = temp_dir("effort");
        write_role(
            &root,
            "reviewer",
            "---\ndescription: Review code\neffort: very-high\n---\n\nbody\n",
        );

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert!(roles.is_empty(), "非法 effort 必须整条跳过：{roles:?}");
        assert!(
            diags
                .iter()
                .any(|d| d.contains("very-high")
                    && d.contains("off/minimal/low/medium/high/xhigh/max")),
            "诊断须点名合法档位与收到的值：{diags:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 保留名 `general` / `explore` 的目录存在即拒绝 + 诊断。
    #[test]
    fn reserved_names_are_rejected() {
        let root = temp_dir("reserved");
        write_role(&root, "general", GOOD);
        write_role(&root, "explore", GOOD);

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert!(roles.is_empty(), "保留名目录不得加载：{roles:?}");
        for name in ["general", "explore"] {
            assert!(
                diags
                    .iter()
                    .any(|d| d.contains(name) && d.contains("保留名")),
                "诊断须点名保留名 {name}：{diags:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 允许集过滤后工具表为空 ⇒ 整条跳过 + 诊断点名拼错的名字。
    #[test]
    fn all_unknown_tools_skips_role_and_names_typo() {
        let root = temp_dir("all_unknown");
        write_role(
            &root,
            "reviewer",
            "---\ndescription: Review code\ntools: reed, wite\n---\n\nbody\n",
        );

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert!(roles.is_empty(), "过滤后为空必须整条跳过：{roles:?}");
        assert!(
            diags.iter().any(|d| d.contains("过滤后工具表为空")
                && d.contains("reed")
                && d.contains("wite")),
            "诊断须点名拼错的名字与空表：{diags:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 部分拼错只丢该名 + 一行诊断，其余允许集保留。
    #[test]
    fn unknown_tool_name_is_dropped_with_diagnostic() {
        let root = temp_dir("partial_unknown");
        write_role(
            &root,
            "reviewer",
            "---\ndescription: Review code\ntools: read, wite\n---\n\nbody\n",
        );

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert_eq!(roles.len(), 1, "仍有合法工具时应加载：{roles:?}");
        assert_eq!(roles[0].tools, Some(vec!["read".to_string()]));
        assert!(
            diags
                .iter()
                .any(|d| d.contains("wite") && d.contains("不存在")),
            "诊断须点名未知工具：{diags:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `description` 缺失或为空 ⇒ 静默不加载（与 skill 同规，不产诊断）。
    #[test]
    fn missing_description_is_silent() {
        let root = temp_dir("no_desc");
        write_role(&root, "reviewer", "---\nname: X\n---\n\nbody\n");

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert!(roles.is_empty(), "缺 description 不得加载：{roles:?}");
        assert!(diags.is_empty(), "不产诊断（与 skill 同规）：{diags:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `tools` 缺省 ⇒ `None`（= 基础全给）；合法角色字段逐一落到 `RoleDef`。
    #[test]
    fn good_role_parses_all_fields() {
        let root = temp_dir("good");
        write_role(
            &root,
            "reviewer",
            "---\nname: Code Reviewer\ndescription: Review code\ntools: read, grep, ls\nmodel: glm-5\neffort: high\n---\n\nYou review code.\n",
        );

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert_eq!(roles.len(), 1, "应恰好一条：{roles:?}（{diags:?}）");
        let role = &roles[0];
        assert_eq!(role.name, "reviewer");
        assert_eq!(role.label, "Code Reviewer");
        assert_eq!(role.description, "Review code");
        assert_eq!(
            role.tools,
            Some(vec![
                "read".to_string(),
                "grep".to_string(),
                "ls".to_string()
            ])
        );
        assert_eq!(role.model.as_deref(), Some("glm-5"));
        assert_eq!(role.effort.as_deref(), Some("high"));
        assert_eq!(role.prompt.trim(), "You review code.");
        assert_eq!(role.path, root.join("reviewer").join("AGENT.md"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `find` 未知名 ⇒ `Err` 且正文含可用清单（fail-closed，绝不回退 general）。
    #[test]
    fn find_unknown_name_err_lists_available() {
        let defs = vec![
            synthetic("reviewer", Scope::User),
            synthetic("scout", Scope::User),
        ];

        let err = find(&defs, "nope").expect_err("未知名必须 Err");
        assert!(
            err.contains("未知角色 `nope`") && err.contains("general, reviewer, scout"),
            "Err 正文须自带可用清单：{err}"
        );
        assert!(find(&defs, "reviewer").is_ok(), "已知名应命中");
    }

    /// 目录名含空白/控制字符 ⇒ 诊断 + 跳过（角色名不能含空白）。
    #[test]
    fn illegal_name_char_dir_is_skipped_with_diagnostic() {
        let root = temp_dir("illegal_name");
        write_role(&root, "bad name", GOOD);
        write_role(&root, "tab\tname", GOOD);

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert!(roles.is_empty(), "非法名目录必须跳过：{roles:?}");
        assert!(
            diags
                .iter()
                .any(|d| d.contains("bad name") && d.contains("已跳过")),
            "须点名该目录并说明已跳过：{diags:?}"
        );
        assert!(
            diags
                .iter()
                .any(|d| d.contains("tab\\tname") && d.contains("已跳过")),
            "制表符控制字符同样算非法名：{diags:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `find` 先裁剪前后空白：带空白的名字仍命中；全空白 / 空名 ⇒ `Err`。
    #[test]
    fn find_trims_whitespace_and_rejects_blank() {
        let defs = vec![synthetic("reviewer", Scope::User)];

        assert_eq!(
            find(&defs, " reviewer ").map(|r| r.name.as_str()),
            Ok("reviewer"),
            "前后空白裁掉后应命中"
        );
        assert!(find(&defs, "  ").is_err(), "全空白必须 Err");
        assert!(find(&defs, "").is_err(), "空名必须 Err");
    }

    /// `find("general")` / `find("")` ⇒ `Err`（调用方按「回 general」处理）。
    #[test]
    fn find_general_and_empty_are_err() {
        let defs = vec![synthetic("reviewer", Scope::User)];
        assert!(find(&defs, "general").is_err(), "general 不是自定义角色");
        assert!(find(&defs, "").is_err(), "空名必须 Err");
    }

    /// `available()` 顺序：`general` 恒首位，自定义名按名升序。
    #[test]
    fn available_is_general_then_sorted_names() {
        let defs = vec![
            synthetic("scout", Scope::User),
            synthetic("reviewer", Scope::Project),
            synthetic("architect", Scope::User),
        ];
        assert_eq!(
            available(&defs),
            vec!["general", "architect", "reviewer", "scout"]
        );
    }

    /// 目录没有 `AGENT.md`（只有 `.md` 散文件）⇒ 不是角色；隐藏目录跳过。
    #[test]
    fn non_agent_dirs_are_ignored() {
        let root = temp_dir("ignored");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs").join("README.md"), "x").unwrap();
        std::fs::write(root.join("loose.md"), "x").unwrap();
        write_role(&root, ".hidden", GOOD);

        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert!(roles.is_empty(), "只有 `AGENT.md` 目录才是角色：{roles:?}");
        assert!(diags.is_empty(), "这些形态不产诊断：{diags:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 内置 `plan`：`builtin("plan")` 命中且 `path = builtin:plan`、tools 无 `write`/`edit`；
    /// `find_main` 命中内置、`find`（派发面）对 `plan` 仍是 Err 且错误文案不列 `plan`。
    #[test]
    fn builtin_plan_is_main_only_and_never_dispatchable() {
        let defs: Vec<RoleDef> = vec![synthetic("reviewer", Scope::User)];
        let def = builtin("plan").expect("内置 plan 应存在");
        assert_eq!(def.path, PathBuf::from("builtin:plan"));
        let tools = def.tools.clone().expect("内置角色必须给允许集");
        assert!(
            !tools.iter().any(|t| t == "write" || t == "edit"),
            "plan 不得含写工具：{tools:?}"
        );
        assert!(
            tools.iter().any(|t| t == "read"),
            "plan 必须能 read：{tools:?}"
        );
        assert!(is_readonly_builtin("plan"));
        assert!(!is_readonly_builtin("reviewer"));

        assert_eq!(
            find_main(&defs, "plan").unwrap().path,
            PathBuf::from("builtin:plan")
        );
        assert_eq!(find_main(&defs, "reviewer").unwrap().name, "reviewer");

        let err = find(&defs, "plan").unwrap_err();
        assert!(err.contains("未知角色"), "{err}");
        let listed = err.split("可用：").nth(1).unwrap_or("");
        assert!(
            !listed.contains("plan"),
            "可用清单不得列 plan（否则诱导派发）：{err}"
        );

        // UI 清单含 plan 一次；可用（错误文案）清单不含。
        let order: Vec<String> = agent_list(&defs).into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            order.iter().filter(|n| *n == "plan").count(),
            1,
            "{order:?}"
        );
        assert_eq!(order, vec!["general", "plan", "reviewer"]);
        assert_eq!(available(&defs), vec!["general", "reviewer"]);
    }

    /// 磁盘同名 `plan` 目录被拒 + 诊断，不覆盖内置定义。
    #[test]
    fn disk_plan_directory_is_rejected_with_diagnostic() {
        let root = temp_dir("builtin_shadow");
        write_role(&root, "plan", GOOD);
        let (roles, diags) = scan(std::slice::from_ref(&root));
        assert!(roles.is_empty(), "内置名不得被磁盘目录覆盖：{roles:?}");
        assert!(
            diags
                .iter()
                .any(|d| d.contains("plan") && d.contains("内置")),
            "须产点名诊断：{diags:?}"
        );
        assert_eq!(
            find_main(&roles, "plan").unwrap().path,
            PathBuf::from("builtin:plan")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
