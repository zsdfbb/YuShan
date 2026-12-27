//! [`CodingView`] —— UI 想显示什么的定义（app 线程推来的快照，不放进 `ys-protocol`，因为各产品视图字段不同）。

use std::path::PathBuf;
use std::time::Instant;

use ys_core::EffortLevel;

use crate::format::format_duration;
use crate::theme::ThemeKind;

/// 一个已知 provider（`/login` 浮层的选项）；`api_base` 为空串即需要**追问 API base URL**（UI 不硬编码 provider 名单）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderEntry {
    pub name: String,
    /// 内置 API base。**空串 = 该 provider 需要用户显式提供 URL**。
    pub api_base: String,
    /// 该端点的 key **可选**（本地服务默认不校验）：`/login` 允许留空，留空即存空串。
    pub optional_api_key: bool,
}

/// 搜索后端（`/login` 选择器末尾追加段）：名字是 `config.toml` 的 `[websearch]` 键名。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchBackendEntry {
    pub name: String,
    /// 是否已配（`[websearch]` 里有非空值）。
    pub configured: bool,
    /// 是否 URL 形态（`[websearch]` 里该键的值是 URL 而非密钥）。
    pub is_url: bool,
}

/// `/status` 的一行用量：某后端的本月已用 / 月度上限（`limit: None` 表示不限）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuotaEntry {
    /// 后端名（`tavily` / `deepseek` / `yuanbao`）。
    pub name: String,
    /// 本月已发出的请求数。
    pub used: u32,
    /// 月度上限；`None` = 不限（渲染成 `∞`）。
    pub limit: Option<u32>,
    /// 每月免费次数。
    pub free_limit: u32,
    /// 超出免费档后的单价（元 / 1000 次）；`None` = 无付费档。
    pub price_per_1k: Option<u32>,
}

/// 一个已知 skill（`/` 补全浮层的候选 + `/status` 可列举项）；`command` 是**目录名**（`/` 后要敲的词），`label` 是 frontmatter 的 `name`（**仅用于显示**）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillEntry {
    /// 目录名 —— `/` 命令名。
    pub command: String,
    /// frontmatter `name`（仅显示）。
    pub label: String,
    pub description: String,
}

/// `/model` 浮层的一个候选：`model` 是 id，`provider` 是归属；`provider == None` 表示归属未知（显示退化为裸模型名）。不拼成 `provider/model` 一个串，因为选中后要分别送进 `Request::SetModel`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelEntry {
    pub provider: Option<String>,
    pub model: String,
    /// 厂商目录里的展示名（可选）：仅用于浮层显示与筛选，请求仍用 `model` 这个 id。
    pub display_name: Option<String>,
    /// 当前正在跑的那一条。**唯一写者**是 app 侧的 `build_view`（据接线器持有的 model）。
    pub current: bool,
}

impl ModelEntry {
    /// 浮层里的显示串 —— **它同时是反解的契约**：`provider/model` 或裸 `model`，有展示名时并列 `(name)`，`current` → 追加 ` [current]`。
    pub fn label(&self) -> String {
        let mut base = match &self.provider {
            Some(p) => format!("{p}/{}", self.model),
            None => self.model.clone(),
        };
        if let Some(name) = self.display_name.as_deref().map(str::trim)
            && !name.is_empty()
            && name != self.model
        {
            base.push_str(" (");
            base.push_str(name);
            base.push(')');
        }
        if self.current {
            base.push_str(" [current]");
        }
        base
    }
}

/// `/agent` 清单的一行：名字 + 描述；「是否当前」由 [`AgentView::current`] 现算，不在这里存第二份真值。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct AgentEntry {
    pub name: String,
    pub description: String,
}

/// 当前主 agent 的**显示投影**：`current: None` = general；`agents` 是 `general` 恒首位、其余按名升序的完整清单（`/agent` 清单与 Shift-Tab 轮转共用）。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct AgentView {
    pub current: Option<String>,
    pub agents: Vec<AgentEntry>,
}

impl AgentView {
    /// Shift-Tab 轮转的**下一个**目标：按 `agents` 顺序循环（`general` 恒首位）；`None` = 无可轮转项，`Some(None)` = 回 general。
    pub fn next_in_rotation(&self) -> Option<Option<&str>> {
        self.rotation_after(0)
    }

    /// 同 [`next_in_rotation`](Self::next_in_rotation)，但先跳过 `steps` 个尚未被视图确认的轮转（连按 Shift-Tab 不原地打转：新 `current` 要等 `Outbound::View` 才到）。
    pub fn rotation_after(&self, steps: usize) -> Option<Option<&str>> {
        if self.agents.len() <= 1 {
            return None;
        }
        let index = match self.current.as_deref() {
            None => 0,
            Some(cur) => self.agents.iter().position(|a| a.name == cur).unwrap_or(0),
        };
        let next = (index + steps + 1) % self.agents.len();
        if next == 0 {
            Some(None)
        } else {
            Some(Some(self.agents[next].name.as_str()))
        }
    }

    /// `/agent` 无参打的清单正文：当前行 + 每项 `name  description`（当前项追加 ` [current]`）+ 用法行。
    pub fn list_text(&self) -> String {
        let current = self.current.as_deref().unwrap_or("general");
        let width = self
            .agents
            .iter()
            .map(|a| a.name.chars().count())
            .max()
            .unwrap_or(0);
        let mut out = format!("agent: {current}");
        for agent in &self.agents {
            out.push('\n');
            out.push_str("  ");
            out.push_str(&agent.name);
            for _ in agent.name.chars().count()..width {
                out.push(' ');
            }
            out.push_str("  ");
            out.push_str(&agent.description);
            if agent.name == current {
                out.push_str("  [current]");
            }
        }
        out.push_str("\n用法：/agent <name>");
        out
    }
}

/// coding agent 的显示快照。
#[derive(Clone, Debug, PartialEq)]
pub struct CodingView {
    pub cwd: PathBuf,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// 已登录的 provider 名。
    pub logged_in_providers: Vec<String>,
    /// 已知 provider（供后续 `/login` 浮层选择器；同时供「要不要问 URL」判定）。
    pub providers: Vec<ProviderEntry>,
    /// 搜索后端（`/login` 末尾追加；来自 tools-web 的 `KEY_SPECS`）。
    pub search_backends: Vec<SearchBackendEntry>,
    /// `/status` 的 websearch 月度用量行；空 = 整行省略（没有已配后端）。
    pub search_quota: Vec<SearchQuotaEntry>,
    /// `/model` 浮层的候选（带 provider 归属，见 [`ModelEntry`]）。
    pub available_models: Vec<ModelEntry>,
    pub total_input_tokens: u32,
    pub total_output_tokens: u32,
    /// 缓存读数 `(hit, miss)`；`None` = provider 从未上报（显示 `-`，不是 `0%`，解释权在 `ys-core`）。
    pub cache_tokens: Option<(u32, u32)>,
    /// 命中率整数百分比；`None` = 无读数（显示 `-`）。
    pub cache_hit_pct: Option<u8>,
    /// 压缩消耗；`None` = 本 run 没压缩过，元组为 `(压缩 input, 压缩 output)`（与主对话轮的 token 计数**并列**而非子集）。
    pub compaction_tokens: Option<(u32, u32)>,
    pub turn_count: u32,
    /// 会话起点（`session_duration_str` 由此派生；`/new` 后换新）。
    pub session_started: Instant,
    /// **执行时长**累计：与 [`Self::session_started`] 派生的**存活时长**是两个口径，二者之差 = 用户不在时空等输入的时长。
    pub executed: std::time::Duration,
    /// 会话历史条数（含 pending）。
    pub message_count: usize,
    pub tools: Vec<String>,
    /// 已知 skill（供 `/` 补全浮层列举；同时供 `/status` 显示条数）。
    pub skills: Vec<SkillEntry>,
    /// 因整表字节预算被收起的 skill 条数（`/status` 可见；默认预算下恒为 0）。
    pub skills_omitted: usize,
    /// **实际喂入**的 context window（封顶后的值）—— 压缩与回合预算都用它。
    pub context_window: Option<usize>,
    /// 模型**声明**的 context window；与 [`Self::context_window`] 不等时说明存在主动封顶。
    pub context_window_declared: Option<usize>,
    pub session_path: Option<PathBuf>,
    /// 首次运行（无 `auth.json` 凭证）—— 用于欢迎语。
    pub is_first_run: bool,
    /// 会话级思考档位；`None` = provider 默认；真值在 app 侧，TUI 不本地维护第二份。
    pub effort: Option<EffortLevel>,
    /// 会话恢复的 `/thinking` 显示开关**启动初值**（只在启动时被 `App::new` 消费一次，运行期真值是 `App.thinking_visible`）。
    pub thinking_visible: bool,
    /// 配色主题的**启动初值**（来自 `~/.yushan/state.json`）：运行期真值是 `App.theme`，不被 `Outbound::View` 快照覆盖。
    pub theme: ThemeKind,
    /// 二进制版本号（开场引言的 `v…`）：由接线器注入，不用本 crate 的 `CARGO_PKG_VERSION`（那是库的版本）。
    pub version: String,
    /// 定时循环的状态投影（`/loop`）；`None` = 没有循环在跑，间隔与倒计时都已由 app 侧算好。
    pub loop_state: Option<LoopView>,
    /// 跨回合目标的显示投影（`/goal`）；`None` = 状态行不出现 `[goal]` 段。
    pub goal: Option<GoalView>,
    /// 右侧栏的内容投影（todo 清单 + subagent 运行状态），**非 `Option`**：随整份视图整表替换；侧栏的**开关**是 UI 本地状态 `App.panel_visible`，不在本字段里。
    pub panel: PanelView,
    /// 当前角色与可用角色清单的显示投影；`current: None` = general。
    pub agent: AgentView,
    /// 沙箱当前是否**关闭**（无沙箱）；`false` = 正常带沙箱或关着沙箱构建。状态栏只在 `true` 时显示该段。
    pub sandbox_off: bool,
}

/// 定时循环的**显示投影**（不含任何时刻真值，那在 app 侧）。
#[derive(Clone, Debug, PartialEq)]
pub struct LoopView {
    /// 间隔的显示串（`5m` / `2h`）。
    pub interval: String,
    /// `None` = 正在跑回合；`Some` = 空闲，给的是**相对时长**（不是钟点：`Instant → 本地时间` 需要时区偏移，本 crate 不提供那个换算）。
    pub next_label: Option<String>,
}

/// 目标（`/goal`）的**显示投影**：纯显示数据，真值（是否达成、何时收卷）在 app 侧。
#[derive(Clone, Debug, PartialEq)]
pub struct GoalView {
    /// 用户原话（状态行显示时自行截断）。
    pub text: String,
    /// 已消耗回合数。
    pub turns: u32,
    /// 上限（`GOAL_TURN_CAP`，由 app 侧填，本 crate 不定义常量）。
    pub cap: u32,
}

/// 侧栏 todo 栏的**条数**上界；**这是「最多几条」而不是「每条多长」**（字符上界由 app 侧投影另行封顶）。
pub const PANEL_TODO_MAX: usize = 24;

/// 侧栏「在跑」栏的**条数**上界：与侧栏内区高匹配（三格布局下 40 行终端侧栏区 36 ⇒ 内区 14 行，扣掉标题与 `+N` 行后剩 8 条可完整显示），不是派发上限的一半。
pub const PANEL_RUNNING_MAX: usize = 8;

/// 右侧栏的内容投影：上栏 todo 清单 + 下栏 subagent 运行状态；**空态是两个空 `Vec` 而不是 `None`**，否则会诱使渲染层多写「没数据就不画框」的分支。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelView {
    /// 已封顶（[`PANEL_TODO_MAX`]）的 todo 行，按 store 的原顺序。
    pub todos: Vec<TodoLine>,
    /// 超出 [`PANEL_TODO_MAX`] 的条数（0 = 没省略）；UI 据此画 `+N`。
    pub todos_hidden: usize,
    /// 已封顶（[`PANEL_RUNNING_MAX`]）的在跑行。
    pub running: Vec<RunningLine>,
    /// 超出 [`PANEL_RUNNING_MAX`] 的在跑数（0 = 没省略）。
    pub running_hidden: usize,
}

impl Default for PanelView {
    /// 空态 —— **两个空 `Vec` + 两个 `0`**，不是 `None`（见 [`PanelView`] 的类型注释）。
    fn default() -> Self {
        Self {
            todos: Vec::new(),
            todos_hidden: 0,
            running: Vec::new(),
            running_hidden: 0,
        }
    }
}

/// 侧栏 todo 栏的一行：已封顶的文本 + 状态字形。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoLine {
    /// 单项内容 —— app 侧已按**字符数**封顶；**显示列**截断由渲染层自己做（CJK 一字算 2 列）。
    pub text: String,
    /// 状态字形。渲染层**只认这个**，不自己判断 todo 的语义。
    pub mark: RowMark,
}

/// 侧栏「在跑」栏的一行：谁在跑 + 在做什么。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningLine {
    /// 派发句柄 —— 子任务的可辨标识。
    pub handle: String,
    /// 工作主题 —— 取派发入参 `description` 的开头一段，app 侧已按字符数封顶。
    pub label: String,
}

/// 状态字形：UI 侧**唯一认这个枚举**（不认 todo 实现里的状态类型），状态到字形的映射在 app 侧投影时完成。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowMark {
    /// 普通项（含 app 侧映射不出的任何状态）。
    Plain,
    /// 正在进行的那一项。
    Active,
    /// 已完成。
    Done,
}

impl Default for CodingView {
    fn default() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            provider: None,
            model: None,
            logged_in_providers: Vec::new(),
            providers: Vec::new(),
            search_backends: Vec::new(),
            search_quota: Vec::new(),
            available_models: Vec::new(),
            total_input_tokens: 0,
            total_output_tokens: 0,
            cache_tokens: None,
            cache_hit_pct: None,
            compaction_tokens: None,
            turn_count: 0,
            session_started: Instant::now(),
            executed: std::time::Duration::ZERO,
            message_count: 0,
            tools: Vec::new(),
            skills: Vec::new(),
            skills_omitted: 0,
            context_window: None,
            context_window_declared: None,
            session_path: None,
            is_first_run: true,
            effort: None,
            thinking_visible: false,
            theme: ThemeKind::default(),
            version: "0.0.0".to_string(),
            loop_state: None,
            goal: None,
            panel: PanelView::default(),
            agent: AgentView::default(),
            sandbox_off: false,
        }
    }
}

impl CodingView {
    /// 已知 provider 名列表（`/status` 的 `known` 与 `/login` 选择器的选项）。
    pub fn provider_names(&self) -> Vec<String> {
        self.providers.iter().map(|p| p.name.clone()).collect()
    }

    /// 搜索后端名（`/login` 选择器末尾追加段）。
    pub fn search_backend_names(&self) -> Vec<String> {
        self.search_backends
            .iter()
            .map(|b| b.name.clone())
            .collect()
    }

    /// 该搜索后端是否已配；未知 ⇒ `false`。
    pub fn search_backend_configured(&self, name: &str) -> bool {
        self.search_backends
            .iter()
            .any(|b| b.name == name && b.configured)
    }

    /// 该搜索后端是否是 URL 形态；未知 ⇒ `false`。
    pub fn search_backend_is_url(&self, name: &str) -> bool {
        self.search_backends
            .iter()
            .any(|b| b.name == name && b.is_url)
    }

    /// 该 provider 是否**没有内置 base**（即 `/login` 时该不该追问 URL）；未知 provider 一律 `false`。
    pub fn provider_needs_api_base_url(&self, name: &str) -> bool {
        self.providers
            .iter()
            .any(|p| p.name == name && p.api_base.is_empty())
    }

    /// 该 provider 的 key 是否**可选**（本地服务默认不校验）：`/login` 据此允许留空；未知 provider 一律 `false`。
    pub fn provider_accepts_empty_api_key(&self, name: &str) -> bool {
        self.providers
            .iter()
            .any(|p| p.name == name && p.optional_api_key)
    }

    /// 会话已开时长：每次调用现算（快照里的必然是起点）。
    pub fn session_duration_str(&self) -> String {
        format_duration(self.session_started.elapsed().as_secs())
    }

    /// **执行时长**的可读形式（Σ 回合实际占用）。
    pub fn executed_duration_str(&self) -> String {
        format_duration(self.executed.as_secs())
    }

    /// 状态行左侧的模型段：`None` → `(no model)`。
    pub fn model_label(&self) -> String {
        self.model
            .clone()
            .unwrap_or_else(|| "(no model)".to_string())
    }

    /// 测试构造：字段齐全但值中性，避免每个测试重复 16 个字段。
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            cwd: PathBuf::from("/tmp"),
            provider: Some("deepseek".into()),
            model: Some("deepseek-chat".into()),
            logged_in_providers: vec!["deepseek".into()],
            // 三个搜索后端：一个已配、两个未配。
            search_backends: vec![
                SearchBackendEntry {
                    name: "tavily_key".into(),
                    configured: true,
                    is_url: false,
                },
                SearchBackendEntry {
                    name: "yuanbao_key".into(),
                    configured: false,
                    is_url: false,
                },
                SearchBackendEntry {
                    name: "deepseek_key".into(),
                    configured: false,
                    is_url: false,
                },
            ],
            search_quota: Vec::new(),
            // 一个「有内置 base」+ 一个「需要用户填 URL」的 provider，两条追问路径都能走到。
            providers: vec![
                ProviderEntry {
                    name: "deepseek".into(),
                    api_base: "https://api.deepseek.com".into(),
                    optional_api_key: false,
                },
                ProviderEntry {
                    name: "custom".into(),
                    api_base: String::new(),
                    optional_api_key: false,
                },
            ],
            available_models: vec![ModelEntry {
                provider: Some("deepseek".into()),
                model: "deepseek-chat".into(),
                display_name: None,
                current: true,
            }],
            total_input_tokens: 0,
            total_output_tokens: 0,
            cache_tokens: None,
            cache_hit_pct: None,
            compaction_tokens: None,
            turn_count: 0,
            session_started: Instant::now(),
            executed: std::time::Duration::ZERO,
            message_count: 0,
            tools: vec!["read".into(), "write".into()],
            // 两条 skill：`command` 与 `label` 故意不同 —— 覆盖「补全用目录名、显示用 frontmatter name」两条路径。
            skills: vec![
                SkillEntry {
                    command: "commit".into(),
                    label: "Git Commit".into(),
                    description: "生成一条提交信息".into(),
                },
                SkillEntry {
                    command: "review".into(),
                    label: "Code Review".into(),
                    description: "审查当前改动".into(),
                },
            ],
            // 非零值：让 `/status` 里「有 skill 被预算收起」那一行能被测试走到。
            skills_omitted: 3,
            context_window: Some(65_536),
            context_window_declared: Some(65_536),
            session_path: None,
            is_first_run: false,
            effort: None,
            thinking_visible: false,
            theme: ThemeKind::default(),
            version: "0.0.0".to_string(),
            loop_state: None,
            // 中性值：测试默认不带活动目标，需要时用例自己填。
            goal: None,
            // 中性值：侧栏空态（两个空 Vec），用例需要内容时自己填。
            panel: PanelView::default(),
            // 中性值：general（`current: None`）+ 无可轮转角色。
            agent: AgentView::default(),
            // 中性值：默认认为带沙箱，需要时用例自己填。
            sandbox_off: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_default_is_neutral() {
        let v = CodingView::default();
        assert!(v.model.is_none());
        assert!(v.effort.is_none(), "默认无档位 = provider 默认");
        assert!(v.is_first_run);
        assert_eq!(v.session_duration_str(), "0s");
    }

    #[test]
    fn test_session_duration_str_tracks_start() {
        let v = CodingView {
            session_started: Instant::now() - Duration::from_secs(83),
            ..CodingView::default()
        };
        // 允许跨秒抖动：83~84 秒都可能
        let s = v.session_duration_str();
        assert!(s == "1m23s" || s == "1m24s", "got {s}");
    }

    #[test]
    fn test_model_label_fallback() {
        let mut v = CodingView::default();
        assert_eq!(v.model_label(), "(no model)");
        v.model = Some("gpt-4o".into());
        assert_eq!(v.model_label(), "gpt-4o");
    }

    /// `/login` 追问 URL 的判据：**只有**「已知且内置 base 为空」才追问。
    #[test]
    fn test_provider_needs_api_base_url_only_for_known_empty_base() {
        let v = CodingView::for_test();
        assert!(
            v.provider_needs_api_base_url("custom"),
            "custom 无内置 base → 应追问 URL"
        );
        assert!(
            !v.provider_needs_api_base_url("deepseek"),
            "有内置 base → 不得多问一句"
        );
        assert!(
            !v.provider_needs_api_base_url("nope"),
            "未知 provider → 不追问"
        );
        assert_eq!(
            v.provider_names(),
            vec!["deepseek".to_string(), "custom".to_string()]
        );
    }

    /// key 可选判据：只有显式声明的 provider 允许留空，未知 / 默认一律不允许。
    #[test]
    fn test_provider_accepts_empty_api_key_only_when_declared() {
        let mut v = CodingView::for_test();
        v.providers = vec![
            ProviderEntry {
                name: "strata".into(),
                api_base: "http://127.0.0.1:8080/v1".into(),
                optional_api_key: true,
            },
            ProviderEntry {
                name: "deepseek".into(),
                api_base: "https://api.deepseek.com".into(),
                optional_api_key: false,
            },
        ];

        assert!(v.provider_accepts_empty_api_key("strata"));
        assert!(!v.provider_accepts_empty_api_key("deepseek"));
        assert!(
            !v.provider_accepts_empty_api_key("nope"),
            "未知 provider → 不放开空 key"
        );
    }

    /// 还没收到任何快照（`Default`）时判据也不 panic、一律不追问。
    #[test]
    fn test_default_view_never_asks_for_api_base_url() {
        let v = CodingView::default();
        assert!(!v.provider_needs_api_base_url("custom"));
        assert!(v.provider_names().is_empty());
    }

    /// `Default` 的中性值：没有 skill，也没有被收起的 skill。
    #[test]
    fn test_default_view_has_no_skills() {
        let v = CodingView::default();
        assert!(v.skills.is_empty(), "Default 无 skill");
        assert_eq!(v.skills_omitted, 0, "默认预算下无收起");
    }

    /// `for_test` 字段齐全：skill 的 `command`/`label` 分属两个词表，且 `skills_omitted` 非零。
    #[test]
    fn test_for_test_view_carries_skills() {
        let v = CodingView::for_test();
        assert_eq!(v.skills.len(), 2, "两条构造 skill");
        assert_eq!(v.skills[0].command, "commit");
        assert_eq!(v.skills[0].label, "Git Commit", "label ≠ command");
        assert_eq!(v.skills[1].command, "review");
        assert_eq!(v.skills_omitted, 3, "非零：覆盖「已收起」显示路径");
    }

    /// `SkillEntry` 可比较（`/` 补全去重与测试断言都靠它）。
    #[test]
    fn test_skill_entry_equality() {
        let a = SkillEntry {
            command: "commit".into(),
            label: "Git Commit".into(),
            description: "d".into(),
        };
        assert_eq!(a.clone(), a);
        let b = SkillEntry {
            command: "commit".into(),
            label: "Committing".into(),
            description: "d".into(),
        };
        assert_ne!(a, b, "label 不同即不等");
    }

    /// **`ModelEntry::label` 是浮层的显示串，同时是反解的契约** —— 三种形状各钉一遍。
    #[test]
    fn test_model_entry_label_shapes() {
        let with_provider = ModelEntry {
            provider: Some("deepseek".into()),
            model: "deepseek-chat".into(),
            display_name: None,
            current: false,
        };
        assert_eq!(with_provider.label(), "deepseek/deepseek-chat");

        let unowned = ModelEntry {
            provider: None,
            model: "gw/model".into(),
            display_name: None,
            current: false,
        };
        assert_eq!(unowned.label(), "gw/model", "归属未知 ⇒ 裸模型名");

        let current = ModelEntry {
            current: true,
            ..with_provider.clone()
        };
        assert_eq!(current.label(), "deepseek/deepseek-chat [current]");
        assert_ne!(current.label(), with_provider.label(), "[current] 必须可辨");

        let named = ModelEntry {
            provider: Some("opencode-go".into()),
            model: "hy4-flash".into(),
            display_name: Some("Hy4.1 flash".into()),
            current: true,
        };
        assert_eq!(
            named.label(),
            "opencode-go/hy4-flash (Hy4.1 flash) [current]",
            "展示名与 id 并列，且都在筛选串里"
        );

        let same_name = ModelEntry {
            display_name: Some("deepseek-chat".into()),
            ..with_provider.clone()
        };
        assert_eq!(
            same_name.label(),
            with_provider.label(),
            "展示名与 id 相同则不重复"
        );
    }

    /// 没有目标时状态行不该出现 `[goal]` 段 —— `Default` 必须是 `None`。
    #[test]
    fn coding_view_default_has_no_goal() {
        assert!(
            CodingView::default().goal.is_none(),
            "无条件目标 ⇒ 无 [goal] 段"
        );
    }

    /// `goal` 字段必须**真参与** `PartialEq`；注意 `Option` 在 `None` vs `Some` 时会短路，故必须再钉一对「两侧都是 `Some` 但内容不同」。
    #[test]
    fn goal_field_participates_in_eq() {
        // 必须从**同一份** base 克隆：`for_test()` 每次现取 `session_started`，两个独立构造的视图本就因该字段不等。
        let base = CodingView::for_test();
        let goal = |turns: u32| GoalView {
            text: "修好 flaky test".into(),
            turns,
            cap: 200,
        };

        let no_goal = CodingView {
            goal: None,
            ..base.clone()
        };
        let with_goal = CodingView {
            goal: Some(goal(3)),
            ..base.clone()
        };
        assert_eq!(
            no_goal,
            CodingView {
                goal: None,
                ..base.clone()
            },
            "除 goal 外全同 ⇒ 相等（`goal: None` 不破坏比较）"
        );
        assert_ne!(no_goal, with_goal, "除 goal 外相同 ⇒ 不等只因 goal");
        assert_eq!(with_goal, with_goal.clone(), "自反");

        // 两侧都是 `Some`：差异只能由内层 `GoalView::eq` 报出来。
        let other_goal = CodingView {
            goal: Some(goal(4)),
            ..base
        };
        assert_ne!(with_goal, other_goal, "turns 不同 ⇒ 不等");
    }

    /// `GoalView` 三个字段都是可读的显示数据，原样带过去。
    #[test]
    fn goal_view_carries_display_data() {
        let g = GoalView {
            text: "修好 flaky test".into(),
            turns: 7,
            cap: 200,
        };
        assert_eq!(g.text, "修好 flaky test");
        assert_eq!(g.turns, 7);
        assert_eq!(g.cap, 200, "cap 由 app 侧填，本 crate 不定义常量");
    }

    /// 侧栏的默认态必须是**空态**：两个空 `Vec` + 两个 `0`（既不能改成 `Option`，也不能塞假数据）。
    #[test]
    fn default_coding_view_has_empty_panel() {
        let panel = CodingView::default().panel;
        assert_eq!(
            panel,
            PanelView::default(),
            "默认 panel 即 PanelView::default"
        );
        assert!(panel.todos.is_empty(), "默认无 todo 行");
        assert!(panel.running.is_empty(), "默认无在跑行");
        assert_eq!(panel.todos_hidden, 0, "默认没有被省略的 todo");
        assert_eq!(panel.running_hidden, 0, "默认没有被省略的在跑项");
    }

    /// `panel` 必须**真参与** `CodingView` 的 `PartialEq`（app 侧靠它决定要不要再推快照），两个差异点各钉一遍：`todos` 行内容与 `todos_hidden` 这个纯计数。
    #[test]
    fn coding_view_partial_eq_is_sensitive_to_panel() {
        let a = CodingView::default();
        let mut b = a.clone();
        assert_eq!(a, b, "除 panel 外全同（同一份克隆）⇒ 相等");

        b.panel.todos.push(TodoLine {
            text: "x".into(),
            mark: RowMark::Plain,
        });
        assert_ne!(a, b, "只多一条 todo ⇒ 必须判「变了」");

        // 把差异收敛回单个字段：先抹掉上面那条 todo，再只动 `todos_hidden`。
        b.panel.todos.clear();
        assert_eq!(
            a, b,
            "清回空清单后应恢复相等（否则下面的断言测不到 hidden）"
        );
        let mut c = a.clone();
        c.panel.todos_hidden = 1;
        assert_ne!(a, c, "其余全同、只改 todos_hidden ⇒ 仍需判「变了」");
    }

    /// `RowMark` 的三个变体两两可辨，且是 `Copy`（去掉 `Copy` 会让侧栏逐行取 `mark` 的调用点成片编译失败）。
    #[test]
    fn row_mark_states_are_distinct_and_copyable() {
        assert_ne!(RowMark::Plain, RowMark::Active, "Plain ≠ Active");
        assert_ne!(RowMark::Plain, RowMark::Done, "Plain ≠ Done");
        assert_ne!(RowMark::Active, RowMark::Done, "Active ≠ Done");

        // Copy 证明：`m` 被赋给 `n` 之后仍能再用一次。
        let m = RowMark::Active;
        let n = m;
        let _ = m;
        assert_eq!(n, RowMark::Active);

        // `matches!` 正向：每个变体都认得自己。
        assert!(matches!(RowMark::Plain, RowMark::Plain));
        assert!(matches!(RowMark::Active, RowMark::Active));
        assert!(matches!(RowMark::Done, RowMark::Done));
        // `matches!` 负向：一个变体不该落进另一个变体的分支。
        assert!(!matches!(RowMark::Plain, RowMark::Active));
        assert!(!matches!(RowMark::Active, RowMark::Done));

        // `match` 全覆盖（穷尽性由编译器保证：将来加变体而不补分支即编译失败）。
        for mark in [RowMark::Plain, RowMark::Active, RowMark::Done] {
            let glyph = match mark {
                RowMark::Plain => "plain",
                RowMark::Active => "active",
                RowMark::Done => "done",
            };
            assert!(!glyph.is_empty(), "每个变体都有字形");
        }
    }

    /// `Default` 的 `agent` 是 general（`current: None`）且无清单，默认视图不带角色段。
    #[test]
    fn default_coding_view_has_general_agent() {
        let agent = CodingView::default().agent;
        assert_eq!(agent, AgentView::default(), "默认即 AgentView::default");
        assert_eq!(agent.current, None, "默认 general");
        assert!(agent.agents.is_empty(), "默认无角色清单");
        assert_eq!(agent.next_in_rotation(), None, "只有 general ⇒ 无可轮转项");
    }

    fn view_of(current: Option<&str>, names: &[&str]) -> AgentView {
        AgentView {
            current: current.map(str::to_string),
            agents: names
                .iter()
                .map(|n| super::AgentEntry {
                    name: (*n).to_string(),
                    description: format!("{n} role"),
                })
                .collect(),
        }
    }

    /// 轮转顺序：general → a → b → general（`Some(None)` = 回 general）；当前不在清单时从头；只有 general 不轮转。
    #[test]
    fn agent_view_rotation_cycles_through_list() {
        assert_eq!(
            view_of(None, &["general", "a", "b"]).next_in_rotation(),
            Some(Some("a")),
            "general → a"
        );
        assert_eq!(
            view_of(Some("a"), &["general", "a", "b"]).next_in_rotation(),
            Some(Some("b")),
            "a → b"
        );
        assert_eq!(
            view_of(Some("b"), &["general", "a", "b"]).next_in_rotation(),
            Some(None),
            "b 之后回到 general"
        );
        assert_eq!(
            view_of(Some("gone"), &["general", "a"]).next_in_rotation(),
            Some(Some("a")),
            "当前已不可用 ⇒ 从头轮转"
        );
        assert_eq!(
            view_of(None, &["general"]).next_in_rotation(),
            None,
            "只有 general ⇒ 不轮转"
        );
        assert_eq!(AgentView::default().next_in_rotation(), None);
    }

    /// `/agent` 清单正文：当前行 + 每项 `name  description` + 当前项 `[current]` + 用法行。
    #[test]
    fn agent_list_text_marks_current_and_usage() {
        let view = view_of(Some("plan"), &["general", "plan"]);
        let text = view.list_text();
        assert!(text.starts_with("agent: plan"), "{text}");
        assert!(text.contains("general"), "{text}");
        assert!(
            text.lines()
                .any(|l| l.trim_start().starts_with("plan") && l.contains("plan role  [current]")),
            "当前项带 [current]：{text}"
        );
        assert!(!text.contains("general role  [current]"), "{text}");
        assert!(text.ends_with("用法：/agent <name>"), "{text}");
    }

    /// `agent` 必须真参与 `CodingView` 的 `PartialEq`（app 侧靠它决定要不要再推快照）。
    #[test]
    fn coding_view_partial_eq_is_sensitive_to_agent() {
        let a = CodingView::default();
        let mut b = a.clone();
        assert_eq!(a, b, "除 agent 外全同 ⇒ 相等");
        b.agent.current = Some("reviewer".into());
        assert_ne!(a, b, "只改当前角色 ⇒ 必须判「变了」");
        let mut c = a.clone();
        c.agent.agents = view_of(None, &["general", "reviewer"]).agents;
        assert_ne!(a, c, "只改可用清单 ⇒ 仍判「变了」");
    }
}
