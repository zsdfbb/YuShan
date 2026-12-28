//! `CodingView` 的构造：app 线程把实时数据源拍成快照经 [`Outbound::View`](ys_protocol::Outbound::View) 推给 UI；可用模型只取 registry 里**已拉到**的目录，TUI 路径不得因重绘发起 HTTP。

use std::time::Instant;

use ys_runtime::Agent;

use ys_tools_todo::TodoStatus;
use ys_tui_coding::{
    CodingView, ModelEntry, PANEL_RUNNING_MAX, PANEL_TODO_MAX, PanelView, ProviderEntry, RowMark,
    RunningLine, SearchBackendEntry, SearchQuotaEntry, ThemeKind, TodoLine,
};

use crate::config::Config;
use crate::provider::ProviderRegistry;
use crate::state::StateStore;
use crate::status::TurnStats;
use ys_wiring::Wiring;

/// 从实时数据源构造显示快照（view₀ + 每个 `Request` 处理完之后调）：`theme` 由调用方传入、**本函数不读盘**（否则变成每轮读一次 `state.toml`）；形参多也不收进结构体，因为这一整类值都由 `app_loop` 的局部状态现算。
#[allow(clippy::too_many_arguments)]
pub fn build_view(
    cfg: &Config,
    agent: &Agent,
    wiring: &Wiring,
    registry: &ProviderRegistry,
    state: &StateStore,
    stats: &TurnStats,
    session_started: Instant,
    theme: ThemeKind,
    role_view: ys_tui_coding::AgentView,
) -> CodingView {
    let logged_in = registry.logged_in_providers();

    CodingView {
        cwd: cfg.cwd.clone(),
        provider: cfg.provider.clone(),
        // 实际在跑的模型（接线器持有），而非 config 里的期望值。
        model: wiring.model_id().map(String::from),
        logged_in_providers: logged_in,
        providers: registry
            .providers()
            .iter()
            .map(|p| ProviderEntry {
                name: p.name.clone(),
                // 内置 base 原样透传（空串 = `custom` 这类需要 `/login` 追问 URL 的）。
                api_base: p.api_base.clone(),
                optional_api_key: p.optional_api_key,
            })
            .collect(),
        // 搜索后端：来自 `KEY_SPECS`（名字/是否 URL 形态），已配与否取自 `config.toml` 的 `[websearch]`。
        search_backends: ys_tools_web::KEY_SPECS
            .iter()
            .map(|spec| SearchBackendEntry {
                name: spec.field.to_string(),
                configured: cfg
                    .websearch()
                    .key_for(spec.field)
                    .is_some_and(|v| !v.trim().is_empty()),
                is_url: spec.is_url,
            })
            .collect(),
        available_models: available_models(cfg, wiring, registry),
        total_input_tokens: stats.total_input_tokens,
        total_output_tokens: stats.total_output_tokens,
        // 缓存三态在此拍定：`cache_reported == false` ⇒ `None`（显示 `-`），`Some` 里的真 0 原样透传。
        cache_tokens: stats
            .cache_reported
            .then_some((stats.total_cache_hit_tokens, stats.total_cache_miss_tokens)),
        cache_hit_pct: stats.cache_hit_pct(),
        // 压缩与主对话轮并列：没压过 ⇒ `None`（整段省略），压过 ⇒ 两个计数。
        compaction_tokens: stats.has_compaction().then_some((
            stats.compaction_usage().input_tokens,
            stats.compaction_usage().output_tokens,
        )),
        turn_count: stats.turn_count,
        session_started,
        executed: stats.executed,
        message_count: wiring.session_messages().len(),
        tools: agent.tool_names(),
        // skill 候选只透传三个显示字段：**准入过滤必须发生在这里** —— `config.skills` 保留全部条目（`expand_invocation` 自己会判），但 `user_invocable: false` 的不得下发给 TUI（否则用户敲下它会被拒绝展开、整条消息原样发回模型，静默降级）。
        skills: cfg
            .skills
            .iter()
            .filter(|s| s.user_invocable)
            .map(|s| ys_tui_coding::SkillEntry {
                command: s.command.clone(),
                label: s.label.clone(),
                description: s.description.clone(),
            })
            .collect(),
        // 预算安全阀把 skill 从模型目录收起时，用户仍要在 `/status` 看得见（默认预算下恒为 0）。
        skills_omitted: cfg.skills_omitted,
        // effective 与 declared 同源取自 `cfg`：本函数产出「下一回合将使用的窗口」这一前瞻视图，取 `agent.context_window()` 会在切换瞬间出现 effective > declared 却标 capped。
        context_window: Some(cfg.effective_context_window()),
        // 声明窗口（未封顶）与 effective 并列：两者不等时 `/status` 显示 `effective / declared (capped)`。
        context_window_declared: Some(cfg.context_window()),
        session_path: wiring.session_path().map(ToOwned::to_owned),
        // 首次运行 = 没有任何 auth 且没有 state.toml（欢迎语用）。
        is_first_run: registry.logged_in_providers().is_empty() && !state.exists(),
        // `/thinking` 显示开关的**启动初值**（resume 时取自 meta；`App::new` 消费一次）。
        thinking_visible: wiring.meta().map(|m| m.thinking_visible).unwrap_or(false),
        // 主题的**启动初值**（来自 `state.toml`；`App::new` 消费一次）。
        theme,
        // 开场引言显示的版本号：取**可执行文件**的版本（本 crate 自己的版本是库的）。
        version: env!("CARGO_PKG_VERSION").to_string(),
        // `/effort` 的当前有效档位：会话覆盖优先，否则配置默认（默认 `high`）。
        effort: cfg.effective_effort_level(),
        // 定时循环的状态由调用方传入（它是 `app_loop` 的局部变量，不属于任何一方）。
        loop_state: None,
        // 目标同上：`build_view` 只给中性初值，真值由 [`build_view_with_loop`] 覆盖。
        goal: None,
        // 侧栏同样是中性初值（本函数不接触 todo / subagent），真值由 [`panel_view`] 经 [`build_view_with_loop`] 覆盖。
        panel: PanelView::default(),
        agent: role_view,
        // 中性初值；真值由 `build_view_with_loop`（每帧）与 `view0` 之后的赋值补上。
        search_quota: Vec::new(),
        // 中性初值；`view0` 由 `main` 按实际执行器补，每帧由 `build_view_with_loop` 填。
        sandbox_off: false,
    }
}

/// 侧栏 todo 单条内容的字符数上界（管「每条多长」），与 [`PANEL_TODO_MAX`] 的「最多几条」正交。
const MAX_TODO_CONTENT_CHARS: usize = 96;

/// 侧栏「在跑」每行 label 的字符数上界（同 [`MAX_TODO_CONTENT_CHARS`]，与 [`PANEL_RUNNING_MAX`] 正交）。
const MAX_DESCRIPTION_CHARS: usize = 120;

/// 侧栏的投影：app 侧只做数据挑选与封顶、不碰显示列；封顶一律按字符数（`&s[..n]` 会切坏多字节序列），主题不进投影（`PanelView` 参与 `PartialEq` 变更检测）。
pub fn panel_view(
    todo: &ys_tools_todo::TodoStore,
    subagent: Option<&crate::subagent::SubagentSetup>,
) -> PanelView {
    // **保持 store 的原顺序**：清单的顺序是模型表达的计划次序，排序会篡改语义。
    let items = todo.snapshot();
    let todos: Vec<TodoLine> = items
        .iter()
        .take(PANEL_TODO_MAX)
        .map(|item| TodoLine {
            text: item.content.chars().take(MAX_TODO_CONTENT_CHARS).collect(),
            mark: match item.status {
                TodoStatus::Pending => RowMark::Plain,
                TodoStatus::InProgress => RowMark::Active,
                // 放弃也是「不用再做了」：字形与完成同档。
                TodoStatus::Completed | TodoStatus::Cancelled => RowMark::Done,
                // `TodoStatus` 是 `#[non_exhaustive]`：新增状态会静默显示为 Plain，不阻断编译。
                _ => RowMark::Plain,
            },
        })
        .collect();

    // `live_labels()` 已按 handle 升序，且只含仍在跑的；这里不再排、不再筛。
    let labels = subagent.map(|s| s.live_labels()).unwrap_or_default();
    let running: Vec<RunningLine> = labels
        .iter()
        .take(PANEL_RUNNING_MAX)
        .map(|(handle, label)| RunningLine {
            // handle 是派发方的可辨标识，**不截断** —— 截了就对不上话。
            handle: handle.clone(),
            label: label.chars().take(MAX_DESCRIPTION_CHARS).collect(),
        })
        .collect();

    PanelView {
        // 溢出只计数、不留文本：UI 据此画 `+N` / `+N 在跑`。
        todos_hidden: items.len().saturating_sub(todos.len()),
        todos,
        running_hidden: labels.len().saturating_sub(running.len()),
        running,
    }
}

/// [`build_view`] 的变体：额外带上定时循环、跨回合目标与侧栏的状态投影；循环状态只存在于 `app_loop::run` 的局部变量，故单独开一个入口。
#[allow(clippy::too_many_arguments)]
pub fn build_view_with_loop(
    cfg: &Config,
    agent: &Agent,
    wiring: &Wiring,
    registry: &ProviderRegistry,
    state: &StateStore,
    stats: &TurnStats,
    session_started: Instant,
    theme: ThemeKind,
    loop_state: Option<ys_tui_coding::LoopView>,
    goal: Option<ys_tui_coding::GoalView>,
    panel: PanelView,
    role_view: ys_tui_coding::AgentView,
    web: &ys_tools_web::WebConfig,
    // 当前执行器是否无沙箱（状态栏与 `/status` 的真值）。
    sandbox_off: bool,
) -> CodingView {
    let mut view = build_view(
        cfg,
        agent,
        wiring,
        registry,
        state,
        stats,
        session_started,
        theme,
        role_view,
    );
    view.loop_state = loop_state;
    view.goal = goal;
    view.panel = panel;
    view.search_quota = search_quota_rows(web, cfg);
    view.sandbox_off = sandbox_off;
    view
}

/// `/status` 的 websearch 用量行投影：只列**已配后端**（按 `resolve_backends` 的链序，即 `KEY_SPECS` 顺序），`limit` 直接取解析后的 `Backend.cap`（`None` = 不限）。
pub fn search_quota_rows(web: &ys_tools_web::WebConfig, cfg: &Config) -> Vec<SearchQuotaEntry> {
    let snapshot = web.quota().snapshot(ys_tools_web::now_secs());
    ys_tools_web::resolve_backends(cfg.websearch())
        .into_iter()
        .filter_map(|backend| {
            let row = snapshot.iter().find(|r| r.kind == backend.kind)?;
            let cost = ys_tools_web::cost_spec(backend.kind);
            Some(SearchQuotaEntry {
                name: ys_tools_web::kind_slug(backend.kind).to_string(),
                used: row.used,
                limit: backend.cap,
                free_limit: cost.free_limit,
                price_per_1k: cost.price_per_1k,
            })
        })
        .collect()
}

/// 当前角色的视图投影：`current: None` = `general`；`agents` = `roles::agent_list`（`general` 首位 + 内置 + 自定义按名升序）。
pub fn agent_view(cfg: &Config, roles: &[crate::roles::RoleDef]) -> ys_tui_coding::AgentView {
    ys_tui_coding::AgentView {
        current: cfg.current_agent.clone(),
        agents: crate::roles::agent_list(roles)
            .into_iter()
            .map(|(name, description)| ys_tui_coding::AgentEntry { name, description })
            .collect(),
    }
}

/// `/model` 候选 = 所有已登录 provider 已拉到的目录，**去重键是 `(provider, model)` 而非 `model`**（网关会转售别家模型的同名 id，按 id 去重会把其中一条吃掉）；**没有静态回退**（写死的名字必然过时，选中即 400）。
fn available_models(cfg: &Config, wiring: &Wiring, registry: &ProviderRegistry) -> Vec<ModelEntry> {
    let mut out: Vec<ModelEntry> = Vec::new();
    for name in registry.logged_in_providers() {
        for (id, display_name) in registry.catalog_entries_for_provider(&name) {
            push_model(&mut out, Some(name.clone()), id, display_name, false);
        }
    }
    if cfg.provider.is_none()
        && let Some(base) = cfg.api_base.as_deref()
    {
        for (id, display_name) in registry.catalog_entries_for_base(base) {
            push_model(&mut out, None, id, display_name, false);
        }
    }

    // **当前在跑的模型必须在候选里**（否则切走就选不回来）；取据是接线器实际持有的 model 而非 auth entry 的 `model`（后者是 `/login` 时的快照），归属取 `cfg.provider` 权威值而非 `provider_for_model` 反查（那会遍历 `HashMap`，同名 id 反查到任一家）。
    let running = wiring.model_id().map(String::from);
    for m in [running.clone(), Some(cfg.model.clone())]
        .into_iter()
        .flatten()
    {
        let current = running.as_deref() == Some(m.as_str());
        push_model(&mut out, cfg.provider.clone(), m, None, current);
    }
    out
}

/// 往 `/model` 候选里加一条：按 `(provider, model)` 判重，重复时只升 `current` 标记、不新增行。
fn push_model(
    out: &mut Vec<ModelEntry>,
    provider: Option<String>,
    model: String,
    display_name: Option<String>,
    current: bool,
) {
    if model.is_empty() {
        return;
    }
    if let Some(existing) = out
        .iter_mut()
        .find(|e| e.provider == provider && e.model == model)
    {
        existing.current |= current;
        if existing.display_name.is_none() {
            existing.display_name = display_name;
        }
        return;
    }
    out.push(ModelEntry {
        provider,
        model,
        display_name,
        current,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use ys_event::CollectingSink;
    use ys_model::MockModel;

    /// 候选里是否含该模型 id（归属另有专门用例）。
    fn has_model(view: &CodingView, id: &str) -> bool {
        view.available_models.iter().any(|c| c.model == id)
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_view_{tag}_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_agent() -> Agent {
        ys_runtime::AgentBuilder::new().build().unwrap()
    }

    /// U5：`CodingView.search_backends` 的条目名来自 `KEY_SPECS`，`configured` 与 `is_url` 逐项对得上。
    #[test]
    fn test_build_view_fills_search_backends_from_key_specs() {
        let dir = temp_dir("search_backends");
        let mut cfg = Config::blank();
        cfg.cwd = PathBuf::from("/tmp/proj");
        let cfg_path = dir.join("config.toml");
        std::fs::write(&cfg_path, "[websearch]\ntavily_key = \"tvly-x\"\n").unwrap();
        cfg.load_user_config(&cfg_path);
        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        let agent = test_agent();

        let view = build_view(
            &cfg,
            &agent,
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        let names: Vec<String> = view
            .search_backends
            .iter()
            .map(|b| b.name.clone())
            .collect();
        let want: Vec<String> = ys_tools_web::KEY_SPECS
            .iter()
            .map(|s| s.field.to_string())
            .collect();
        assert_eq!(names, want, "条目必须与 KEY_SPECS 同序同名");
        assert!(
            view.search_backend_configured("tavily_key"),
            "已配的应标 configured"
        );
        assert!(
            !view.search_backend_is_url("tavily_key"),
            "tavily 是 key 形态"
        );
        assert!(
            !view.search_backend_configured("deepseek_key"),
            "未配的为 false"
        );
        assert!(
            !view.search_backend_configured("yuanbao_key"),
            "元宝搜索未配也为 false"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 无凭证、无 state：字段取默认值，`is_first_run` 为真。
    #[test]
    fn test_build_view_defaults_without_credentials() {
        let dir = temp_dir("defaults");
        let mut cfg = Config::blank();
        cfg.api_base = None;
        cfg.api_key = None;
        cfg.model = "deepseek-chat".into();
        cfg.cwd = PathBuf::from("/tmp/proj");
        cfg.provider = None;
        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        let agent = test_agent();

        let view = build_view(
            &cfg,
            &agent,
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        assert_eq!(view.cwd, PathBuf::from("/tmp/proj"));
        assert!(view.provider.is_none());
        assert!(view.model.is_none(), "无 model → 状态行显示 (no model)");
        assert!(view.logged_in_providers.is_empty());
        assert_eq!(
            view.providers.len(),
            9,
            "内置 provider 全部进 /login 选择器"
        );
        assert!(view.provider_names().contains(&"deepseek".to_string()));
        assert!(
            view.provider_names().contains(&"opencode-go".to_string()),
            "opencode-go 必须出现在 /login 的 provider 选择器里"
        );
        assert!(
            view.provider_names().contains(&"zen".to_string()),
            "zen 必须出现在 /login 的 provider 选择器里"
        );
        // GLM 两个端点都带内置 base ⇒ `/login` 不该再多问一句 URL。
        for name in ["glm", "glm-coding", "mimo", "strata"] {
            assert!(
                view.provider_names().contains(&name.to_string()),
                "{name} 必须在 /login 的 provider 选择器里：{:?}",
                view.provider_names()
            );
            assert!(
                !view.provider_needs_api_base_url(name),
                "{name} 有内置 base → /login 不该多问一句"
            );
        }
        // **回归锚点**：内置 base 必须原样透传（空串 = `custom`，`/login` 据此追问 URL）。
        assert!(
            view.provider_needs_api_base_url("custom"),
            "custom 无内置 base → /login 应追问 URL：{:?}",
            view.providers
        );
        assert!(
            !view.provider_needs_api_base_url("deepseek"),
            "deepseek 有内置 base → /login 不该多问一句"
        );
        // 无凭证、无目录 ⇒ 候选里只剩当前在跑的那条（没有静态表）。
        assert!(has_model(&view, "deepseek-chat"));
        assert_eq!(view.turn_count, 0);
        assert_eq!(view.message_count, 0);
        assert!(view.session_path.is_none(), "一次性会话无文件");
        assert!(view.is_first_run);
        assert_eq!(
            view.context_window,
            Some(cfg.effective_context_window()),
            "effective 窗口与 declared 同源取自 cfg（前瞻视图）"
        );
        assert_eq!(
            view.context_window_declared,
            Some(cfg.context_window()),
            "声明窗口必须进快照：与 effective 不等时 /status 显示 (capped)"
        );
        assert_eq!(
            view.effort,
            Some(ys_core::EffortLevel::High),
            "未覆盖时视图显示配置默认 high"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住主题的持久化闭环：`state.toml` 的 `theme` → `CodingView.theme`（UI 侧由 `App::new` 消费一次作初值）。
    #[test]
    fn test_state_theme_reaches_view_and_app() {
        let dir = temp_dir("theme_e2e");
        let path = dir.join("state.toml");
        let mut state = StateStore::new();
        state.set_override(path.clone());
        let mut st = state.load();
        st.theme = Some("nord".into());
        state.save(&st).unwrap();

        // 与启动期同一条解析路径（main.rs 的 `saved_state.theme`）。
        let theme: ThemeKind = state
            .load()
            .theme
            .as_deref()
            .and_then(|s| s.parse::<ThemeKind>().ok())
            .unwrap_or_default();
        assert_eq!(
            theme,
            ThemeKind::Nord,
            "前置：state.toml 的名字应解析成 Nord"
        );

        let cfg = Config::blank();
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        let agent = test_agent();
        let view = build_view(
            &cfg,
            &agent,
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            theme,
            Default::default(),
        );
        assert_eq!(view.theme, ThemeKind::Nord, "视图必须带上持久化的主题");

        // UI 侧消费作初值的断言在 `ys-tui-coding` 的 `app.rs`（`App.theme` 跨 crate 读不到）。

        // 未知名回落默认（不 panic、不污染）。
        let mut st2 = state.load();
        st2.theme = Some("no-such-theme".into());
        state.save(&st2).unwrap();
        let fallback: ThemeKind = state
            .load()
            .theme
            .as_deref()
            .and_then(|s| s.parse::<ThemeKind>().ok())
            .unwrap_or_default();
        assert_eq!(fallback, ThemeKind::default(), "未知名应回落默认主题");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `CodingView.effort` 透传有效档位（会话覆盖优先于配置默认）。
    #[test]
    fn test_build_view_passes_effort() {
        let dir = temp_dir("effort");
        let mut cfg = Config::blank();
        cfg.effort = Some(ys_core::EffortLevel::High);
        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        let agent = test_agent();

        let view = build_view(
            &cfg,
            &agent,
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        assert_eq!(view.effort, Some(ys_core::EffortLevel::High));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 统计与工具透传：`TurnStats` 与 `Agent::tool_names` 原样进快照。
    #[test]
    fn test_build_view_passes_stats_tools_and_session_path() {
        let dir = temp_dir("stats");
        let mut stats = TurnStats::default();
        stats.record(&ys_core::Usage {
            input_tokens: 120,
            output_tokens: 45,
            ..Default::default()
        });
        stats.record(&ys_core::Usage {
            input_tokens: 1,
            output_tokens: 2,
            ..Default::default()
        });
        // 执行时长也要透传（**两个口径各自独立**）。
        stats.record_elapsed(std::time::Duration::from_secs(95));

        let cfg = Config::blank();
        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        let agent = ys_runtime::AgentBuilder::new()
            .tool(ys_tools_basic::ReadTool::new(PathBuf::from(".")))
            .build()
            .unwrap();
        let started = Instant::now();

        let view = build_view(
            &cfg,
            &agent,
            &wiring,
            &cfg.registry,
            &state,
            &stats,
            started,
            ThemeKind::default(),
            Default::default(),
        );

        assert_eq!(view.total_input_tokens, 121);
        assert_eq!(view.total_output_tokens, 47);
        assert_eq!(view.turn_count, 2);
        assert_eq!(view.tools, vec!["read".to_string()]);
        assert_eq!(view.session_started, started);
        assert_eq!(
            view.executed,
            std::time::Duration::from_secs(95),
            "执行时长必须从 TurnStats 透传到快照（否则 /status 永远显示 0）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缓存三态透传：**有读数 / 无读数 / 真 0** 在快照里必须可区分（`None` 与 `Some((0, 0))` 不能混）。
    #[test]
    fn test_build_view_projects_cache_three_states() {
        let dir = temp_dir("cache_proj");
        let cfg = Config::blank();
        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        let agent = test_agent();
        let project = |stats: &TurnStats| {
            build_view(
                &cfg,
                &agent,
                &wiring,
                &cfg.registry,
                &state,
                stats,
                Instant::now(),
                ThemeKind::default(),
                Default::default(),
            )
        };

        // ① 无读数：provider 从没报过 ⇒ 三个字段全 `None`。
        let mut unreported = TurnStats::default();
        unreported.record(&ys_core::Usage {
            input_tokens: 100,
            output_tokens: 10,
            ..Default::default()
        });
        let v = project(&unreported);
        assert_eq!(v.cache_tokens, None, "没上报 ⇒ cache_tokens 为 None");
        assert_eq!(v.cache_hit_pct, None, "没上报 ⇒ 命中率为 None（显示 -）");

        // ② 真 0 命中：上报了 `hit = 0` ⇒ `Some((0, 100))` + `Some(0)`。
        let mut zero = TurnStats::default();
        zero.record(&ys_core::Usage {
            input_tokens: 100,
            prompt_cache_hit_tokens: Some(0),
            ..Default::default()
        });
        let v = project(&zero);
        assert_eq!(
            v.cache_tokens,
            Some((0, 100)),
            "真 0 命中必须与「未上报」可区分"
        );
        assert_eq!(v.cache_hit_pct, Some(0), "真 0 ⇒ 0%");

        // ③ 有读数：`hit = 98` ⇒ `Some((98, 2))` + `Some(98)`。
        let mut hit = TurnStats::default();
        hit.record(&ys_core::Usage {
            input_tokens: 100,
            prompt_cache_hit_tokens: Some(98),
            ..Default::default()
        });
        let v = project(&hit);
        assert_eq!(v.cache_tokens, Some((98, 2)));
        assert_eq!(v.cache_hit_pct, Some(98));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 压缩桶透传：没压过 ⇒ `None`（`/status` 与状态行整段省略），压过 ⇒ `Some((input, output))`。
    #[test]
    fn test_build_view_projects_compaction_tokens() {
        let dir = temp_dir("compaction_proj");
        let cfg = Config::blank();
        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        let agent = test_agent();
        let project = |stats: &TurnStats| {
            build_view(
                &cfg,
                &agent,
                &wiring,
                &cfg.registry,
                &state,
                stats,
                Instant::now(),
                ThemeKind::default(),
                Default::default(),
            )
        };

        let v = project(&TurnStats::default());
        assert_eq!(v.compaction_tokens, None, "没压过 ⇒ None");

        let mut compacted = TurnStats::default();
        compacted.record_result(&ys_loop::RunResult {
            stop_reason: ys_core::StopReason::Completed,
            usage: ys_core::Usage {
                input_tokens: 100,
                output_tokens: 10,
                ..Default::default()
            },
            cache_reading: None,
            compaction_usage: ys_core::Usage {
                input_tokens: 4_000,
                output_tokens: 600,
                ..Default::default()
            },
            rounds: 1,
            final_message: None,
        });
        let v = project(&compacted);
        assert_eq!(
            v.compaction_tokens,
            Some((4_000, 600)),
            "压缩 input/output 原样透传"
        );
        assert_eq!(
            (v.total_input_tokens, v.total_output_tokens),
            (100, 10),
            "主对话轮桶不被压缩污染"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 当前正在跑的模型被补进 `available_models`（即便所在 provider 的目录还没拉回来）。
    #[tokio::test]
    async fn test_build_view_includes_bound_provider_model() {
        use crate::provider::AuthEntry;

        let dir = temp_dir("models");
        let mut cfg = Config::blank();
        cfg.provider = Some("deepseek".into());
        cfg.model = "some-other-model".into();
        cfg.registry.set_auth_override(dir.join("config.toml"));
        cfg.registry
            .save_auth(
                "deepseek",
                &AuthEntry {
                    api_base: "https://api.deepseek.com".into(),
                    api_key: "sk-x".into(),
                    model: "deepseek-reasoner".into(),
                },
            )
            .unwrap();

        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        // 持久会话：session_path 应被填进快照。
        let wiring = Wiring::persistent_new(
            Some(Box::new(MockModel::new("deepseek-reasoner"))),
            Box::new(CollectingSink::new()),
            dir.join("sessions"),
        )
        .await
        .unwrap();

        let view = build_view(
            &cfg,
            &test_agent(),
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        assert!(
            has_model(&view, "deepseek-reasoner"),
            "绑定的 auth model 应在选择器里：{:?}",
            view.available_models
        );
        assert_eq!(
            view.model.as_deref(),
            Some("deepseek-reasoner"),
            "快照里的 model 来自接线器（实际在跑的）"
        );
        assert_eq!(view.logged_in_providers, vec!["deepseek".to_string()]);
        assert!(view.session_path.is_some(), "持久会话应有会话文件");
        assert!(!view.is_first_run, "有 auth → 不是首次运行");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住「要不要补进候选」的判据取自接线器实际持有的 model：`/model X` 只改 config/wiring、从不改 auth entry，拿后者会补进登录时的旧值。
    #[tokio::test]
    async fn test_build_view_always_includes_the_running_model() {
        use crate::provider::AuthEntry;

        let dir = temp_dir("running_model");
        let mut cfg = Config::blank();
        cfg.provider = Some("minimax".into());
        cfg.model = "MiniMax-M3".into(); // 用户刚 /model 切到的
        cfg.registry.set_auth_override(dir.join("config.toml"));
        cfg.registry
            .save_auth(
                "minimax",
                &AuthEntry {
                    api_base: "https://api.minimax.chat/v1".into(),
                    api_key: "sk-x".into(),
                    model: "MiniMax-Text-01".into(), // 登录时的旧值
                },
            )
            .unwrap();

        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::persistent_new(
            Some(Box::new(MockModel::new("MiniMax-M3"))),
            Box::new(CollectingSink::new()),
            dir.join("sessions"),
        )
        .await
        .unwrap();

        let view = build_view(
            &cfg,
            &test_agent(),
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        assert!(
            has_model(&view, "MiniMax-M3"),
            "正在跑的模型必须在候选里：{:?}",
            view.available_models
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住目录覆盖**所有已登录 provider**，而不只是当前那一个。
    #[tokio::test]
    async fn test_build_view_unions_models_of_all_logged_in_providers() {
        use crate::provider::AuthEntry;

        let dir = temp_dir("union");
        let mut cfg = Config::blank();
        cfg.provider = Some("deepseek".into());
        cfg.model = "deepseek-v4".into();
        cfg.registry.set_auth_override(dir.join("config.toml"));
        for (name, base, model) in [
            ("deepseek", "https://api.deepseek.com", "deepseek-v4"),
            ("minimax", "https://api.minimax.chat/v1", "MiniMax-M3"),
        ] {
            cfg.registry
                .save_auth(
                    name,
                    &AuthEntry {
                        api_base: base.into(),
                        api_key: format!("sk-{name}"),
                        model: model.into(),
                    },
                )
                .unwrap();
        }
        // 后台拉到的两个目录（真实路径是 `apply_model_cache` 写缓存）。
        cfg.registry
            .seed_cached_models("https://api.deepseek.com", &["deepseek-v4"]);
        cfg.registry.seed_cached_models(
            "https://api.minimax.chat/v1",
            &["MiniMax-M3", "MiniMax-M2.7"],
        );

        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::persistent_new(
            Some(Box::new(MockModel::new("deepseek-v4"))),
            Box::new(CollectingSink::new()),
            dir.join("sessions"),
        )
        .await
        .unwrap();

        let view = build_view(
            &cfg,
            &test_agent(),
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        for expected in ["deepseek-v4", "MiniMax-M3", "MiniMax-M2.7"] {
            assert!(
                has_model(&view, expected),
                "候选里缺 `{expected}`（应含所有已登录 provider 的目录）：{:?}",
                view.available_models
            );
        }
        // 模型名只有目录一个来源 ⇒ 拉到了就不该再出现别的（写死的）名字。
        assert!(
            !has_model(&view, "deepseek-chat"),
            "有目录时不得再掺静态条目：{:?}",
            view.available_models
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住种子目录能进 `/model` 候选（`CatalogSource::Seed` 构造时已写进 `model_cache`，无需网络），前提是该 provider **已登录**。
    #[test]
    fn test_build_view_glm_seed_catalog_enters_model_candidates() {
        use crate::provider::AuthEntry;

        let dir = temp_dir("glm_seed");
        let mut cfg = Config::blank();
        cfg.api_base = None;
        cfg.api_key = None;
        cfg.provider = Some("glm".into());
        cfg.model = "glm-5.3".into();
        cfg.registry.set_auth_override(dir.join("config.toml"));
        // base 逐字取内置值（种子就是按这个 base 预热的）。
        for name in ["glm", "glm-coding"] {
            let base = cfg
                .registry
                .find_provider(name)
                .expect("内置 provider")
                .api_base
                .clone();
            cfg.registry
                .save_auth(
                    name,
                    &AuthEntry {
                        api_base: base,
                        api_key: "sk-glm".into(),
                        model: "glm-5.3".into(),
                    },
                )
                .unwrap();
        }

        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));

        let view = build_view(
            &cfg,
            &test_agent(),
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        for id in ["glm-5.3", "glm-5.3-flash"] {
            assert!(
                has_model(&view, id),
                "GLM 种子目录应进 /model 候选：{id} 缺失 {:?}",
                view.available_models
            );
        }
        // 两个 GLM 端点目录相同 ⇒ 同名各占一行（靠 label 的 provider 前缀区分）。
        let rows: Vec<_> = view
            .available_models
            .iter()
            .filter(|c| c.model == "glm-5.3-flash")
            .collect();
        assert_eq!(
            rows.len(),
            2,
            "glm 与 glm-coding 的目录同名，应各占一行：{:?}",
            view.available_models
        );
        // 窗口随种子落地（厂商未提供列表接口，这个值是目录里的唯一口径）。
        assert_eq!(
            cfg.registry.catalog_context_window("glm-5.3"),
            Some(1_000_000),
            "种子必须带上下文窗口"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住逐字同名的 id（网关转售的真实形态）**各占一行**：靠 label 的 provider 前缀区分，归属由条目自带，不再靠 `provider_for_model` 猜。
    #[tokio::test]
    async fn test_build_view_same_model_id_under_two_providers_gets_two_rows() {
        use crate::provider::AuthEntry;

        let dir = temp_dir("same_id");
        let mut cfg = Config::blank();
        cfg.provider = Some("deepseek".into());
        cfg.model = "shared-flash".into();
        cfg.registry.set_auth_override(dir.join("config.toml"));
        for (name, base) in [
            ("deepseek", "https://api.deepseek.com"),
            ("opencode-go", "https://opencode.ai/zen/go/v1"),
        ] {
            cfg.registry
                .save_auth(
                    name,
                    &AuthEntry {
                        api_base: base.into(),
                        api_key: format!("sk-{name}"),
                        model: "shared-flash".into(),
                    },
                )
                .unwrap();
        }
        // **同一个 id 挂在两个 base 下。**
        cfg.registry
            .seed_cached_models("https://api.deepseek.com", &["shared-flash"]);
        cfg.registry
            .seed_cached_models("https://opencode.ai/zen/go/v1", &["shared-flash"]);

        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::persistent_new(
            Some(Box::new(MockModel::new("shared-flash"))),
            Box::new(CollectingSink::new()),
            dir.join("sessions"),
        )
        .await
        .unwrap();

        let view = build_view(
            &cfg,
            &test_agent(),
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        let rows: Vec<_> = view
            .available_models
            .iter()
            .filter(|c| c.model == "shared-flash")
            .collect();
        assert_eq!(
            rows.len(),
            2,
            "同名跨 provider 必须各占一行，否则有一条选不到：{:?}",
            view.available_models
        );
        let providers: Vec<&str> = rows.iter().filter_map(|c| c.provider.as_deref()).collect();
        for expected in ["deepseek", "opencode-go"] {
            assert!(
                providers.contains(&expected),
                "缺 provider `{expected}`：{providers:?}"
            );
        }
        // 「正在跑的那条」与目录里的同一条是**同一行**（不新增），且标记只落在它身上。
        let current: Vec<&ModelEntry> =
            view.available_models.iter().filter(|c| c.current).collect();
        assert_eq!(current.len(), 1, "current 只该有一条：{current:?}");
        assert_eq!(current[0].provider.as_deref(), Some("deepseek"));
        assert!(
            current[0].label().ends_with(" [current]"),
            "label 须带标记：{}",
            current[0].label()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 厂商目录的展示名要跟着 id 进 `/model` 候选，使浮层既能按 id 也能按展示名筛到；当前行不能因补入丢掉展示名。
    #[tokio::test]
    async fn test_build_view_carries_catalog_display_name() {
        use crate::provider::{ApiModel, AuthEntry};

        let dir = temp_dir("display_name");
        let mut cfg = Config::blank();
        cfg.provider = Some("opencode-go".into());
        cfg.model = "hy4-flash".into();
        cfg.registry.set_auth_override(dir.join("config.toml"));
        cfg.registry
            .save_auth(
                "opencode-go",
                &AuthEntry {
                    api_base: "https://opencode.ai/zen/go/v1".into(),
                    api_key: "sk-test".into(),
                    model: "hy4-flash".into(),
                },
            )
            .unwrap();
        cfg.registry.seed_cached_catalog(
            "https://opencode.ai/zen/go/v1",
            &[ApiModel {
                id: "hy4-flash".into(),
                owned_by: None,
                name: Some("Hy4.1 flash".into()),
                context_window: None,
                kind: None,
                api: None,
            }],
        );

        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::persistent_new(
            Some(Box::new(MockModel::new("hy4-flash"))),
            Box::new(CollectingSink::new()),
            dir.join("sessions"),
        )
        .await
        .unwrap();

        let view = build_view(
            &cfg,
            &test_agent(),
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        let entry = view
            .available_models
            .iter()
            .find(|e| e.provider.as_deref() == Some("opencode-go") && e.model == "hy4-flash")
            .expect("候选里应有 hy4-flash");
        assert_eq!(entry.display_name.as_deref(), Some("Hy4.1 flash"));
        assert_eq!(
            entry.label(),
            "opencode-go/hy4-flash (Hy4.1 flash) [current]"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 归属未知的模型（env 直连 / 目录里没有的手敲名）：`provider == None`，label 退化为裸模型名。
    #[tokio::test]
    async fn test_build_view_env_direct_running_model_has_no_provider() {
        let dir = temp_dir("no_provider");
        let mut cfg = Config::blank();
        cfg.provider = None;
        cfg.model = "my-local-model".into();
        cfg.registry.set_auth_override(dir.join("config.toml"));

        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::persistent_new(
            Some(Box::new(MockModel::new("my-local-model"))),
            Box::new(CollectingSink::new()),
            dir.join("sessions"),
        )
        .await
        .unwrap();

        let view = build_view(
            &cfg,
            &test_agent(),
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        let row = view
            .available_models
            .iter()
            .find(|c| c.model == "my-local-model")
            .expect("正在跑的模型必须在候选里");
        assert_eq!(row.provider, None, "无 cfg.provider ⇒ 归属未知");
        assert_eq!(
            row.label(),
            "my-local-model [current]",
            "退化裸名（无 provider 前缀），正在跑故带标记"
        );
        assert!(
            !row.label().contains('/'),
            "无归属不得伪造 provider 前缀：{}",
            row.label()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住 skill 透传与保序（顺序归 `catalogue`，本函数不重排）、`skills_omitted` 原样进快照、路径不外泄。
    #[test]
    fn test_build_view_passes_skills_and_omitted_count() {
        use crate::skills::{Scope, SkillEntry};

        let dir = temp_dir("skills");
        let mut cfg = Config::blank();
        cfg.cwd = PathBuf::from("/tmp/proj");
        // 刻意**逆序**喂入：透传必须保序（顺序归 `catalogue` 管，`build_view` 不重排）。
        cfg.skills = vec![
            SkillEntry {
                command: "zeta".into(),
                label: "Z 标签".into(),
                description: "Z 描述".into(),
                path: PathBuf::from("/secret/zeta/SKILL.md"),
                scope: Scope::User,
                model_visible: true,
                user_invocable: true,
            },
            SkillEntry {
                command: "alpha".into(),
                label: "A 标签".into(),
                description: "A 描述".into(),
                path: PathBuf::from("/secret/alpha/SKILL.md"),
                scope: Scope::Project,
                model_visible: false,
                user_invocable: true,
            },
        ];
        cfg.skills_omitted = 3;

        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));

        let view = build_view(
            &cfg,
            &test_agent(),
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        let carried: Vec<(String, String, String)> = view
            .skills
            .iter()
            .map(|s| (s.command.clone(), s.label.clone(), s.description.clone()))
            .collect();
        assert_eq!(
            carried,
            vec![
                (
                    "zeta".to_string(),
                    "Z 标签".to_string(),
                    "Z 描述".to_string()
                ),
                (
                    "alpha".to_string(),
                    "A 标签".to_string(),
                    "A 描述".to_string()
                ),
            ],
            "skill 的 command/label/description 必须逐条透传且保序"
        );
        // `model_visible: false` 的条目**仍进浮层候选**（只给用户敲、不给模型读），可见性由 `Catalogue.lines` 决定。
        assert!(view.skills.iter().any(|s| s.command == "alpha"));
        assert_eq!(
            view.skills_omitted, 3,
            "预算收起的计数必须透传（/status 要显示）"
        );
        // 路径不外泄：TUI 拿到的类型里根本没有这个字段。
        assert!(
            !format!("{:?}", view.skills).contains("SKILL.md"),
            "路径不得进入 UI 侧数据：{:?}",
            view.skills
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住准入契约：`user_invocable: false` 的 skill 不得进 `CodingView.skills`（`config.skills` 仍保留全部条目）。
    #[test]
    fn test_build_view_filters_out_non_user_invocable_skills() {
        use crate::skills::{Scope, SkillEntry};

        let dir = temp_dir("skills_invocable");
        let mut cfg = Config::blank();
        cfg.cwd = PathBuf::from("/tmp/proj");
        cfg.skills = vec![
            SkillEntry {
                command: "user-facing".into(),
                label: "可调用".into(),
                description: "用户能敲".into(),
                path: PathBuf::from("/secret/user/SKILL.md"),
                scope: Scope::User,
                model_visible: false,
                user_invocable: true,
            },
            SkillEntry {
                command: "model-only".into(),
                label: "只给模型".into(),
                description: "用户不可敲".into(),
                path: PathBuf::from("/secret/model/SKILL.md"),
                scope: Scope::Project,
                model_visible: true,
                user_invocable: false,
            },
        ];

        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));

        let view = build_view(
            &cfg,
            &test_agent(),
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Default::default(),
        );

        let commands: Vec<&str> = view.skills.iter().map(|s| s.command.as_str()).collect();
        assert_eq!(
            commands,
            vec!["user-facing"],
            "只有 user_invocable 的 skill 能进 TUI 候选：{:?}",
            view.skills
        );
        // 过滤只作用于快照：`config.skills` 仍保留 model-only 的正文供 `expand_invocation` 用。
        assert_eq!(
            cfg.skills.len(),
            2,
            "config.skills 必须保留全部条目（不过滤）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `loop_state` 与 `goal` 两个投影同时传 `Some` 时都进快照（串位守护）。
    #[test]
    fn build_view_with_loop_keeps_both_options() {
        let dir = temp_dir("both_options");
        let cfg = Config::blank();
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        let agent = test_agent();
        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));

        let loop_view = ys_tui_coding::LoopView {
            interval: "5m".into(),
            next_label: Some("14 分后".into()),
        };
        let goal_view = ys_tui_coding::GoalView {
            text: "把测试跑绿".into(),
            turns: 3,
            cap: 20,
        };

        let view = build_view_with_loop(
            &cfg,
            &agent,
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            Some(loop_view.clone()),
            Some(goal_view.clone()),
            PanelView::default(),
            Default::default(),
            &ys_tools_web::WebConfig::offline(ys_tools_web::FetchedDir::None),
            false,
        );

        assert_eq!(view.loop_state, Some(loop_view), "loop_state 必须原样透传");
        assert_eq!(view.goal, Some(goal_view), "goal 必须原样透传");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两个投影都传 `None` 时快照里也是 `None`（不凭空造出空投影）。
    #[test]
    fn build_view_with_loop_accepts_none_goal() {
        let dir = temp_dir("none_goal");
        let cfg = Config::blank();
        let wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        let agent = test_agent();
        let mut state = StateStore::new();
        state.set_override(dir.join("state.toml"));

        let view = build_view_with_loop(
            &cfg,
            &agent,
            &wiring,
            &cfg.registry,
            &state,
            &TurnStats::default(),
            Instant::now(),
            ThemeKind::default(),
            None,
            None,
            PanelView::default(),
            Default::default(),
            &ys_tools_web::WebConfig::offline(ys_tools_web::FetchedDir::None),
            false,
        );

        assert_eq!(view.loop_state, None, "没循环时 loop_state 必须是 None");
        assert_eq!(view.goal, None, "没目标时 goal 必须是 None");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 侧栏投影（`panel_view`）──────────────────────────────────────────

    /// 造一个纯内存清单（`open(None)` ⇒ 不落盘）；全 `Pending` 项让灌入顺序即 `snapshot()` 顺序。
    fn todo_store(items: Vec<ys_tools_todo::TodoItem>) -> std::sync::Arc<ys_tools_todo::TodoStore> {
        let store = ys_tools_todo::TodoStore::open(None);
        store.apply(items).expect("纯 Pending 清单必然被接受");
        store
    }

    /// 造 `n` 条 `Pending` 清单项，内容为 `任务{i}`。
    fn pending_items(n: usize) -> Vec<ys_tools_todo::TodoItem> {
        (0..n)
            .map(|i| ys_tools_todo::TodoItem::new(format!("任务{i}"), TodoStatus::Pending))
            .collect()
    }

    /// 造一份 `SubagentSetup` 并登记 `n` 个仍在跑的子 agent；返回的 guard 必须活到断言之后（句柄生死 = `Weak` 能否 `upgrade`）。
    fn subagent_with_live(
        n: usize,
    ) -> (
        crate::subagent::SubagentSetup,
        Vec<std::sync::Arc<ys_protocol::QueueBoundarySource>>,
    ) {
        use std::sync::Arc;

        use ys_protocol::QueueBoundarySource;
        use ys_tools_web::FetchedDir;

        use crate::subagent::{LiveSubagents, PendingResults, SubagentHandles, SubagentsDir};

        let dir = temp_dir("panel_running");
        let handles = Arc::new(SubagentHandles::default());
        let setup = crate::subagent::SubagentSetup::shared(
            "child prompt".to_string(),
            ys_component::RunLimits::new(3),
            std::time::Duration::from_secs(30),
            dir.clone(),
            ys_tools_web::WebConfig::offline(FetchedDir::Temp(dir.join("fetched"))),
            Arc::new(SubagentsDir::at(dir.join("subagents"), false)),
            Arc::new(PendingResults::default()),
            Arc::new(LiveSubagents::default()),
        )
        .with_handles(handles.clone());

        let mut keeps = Vec::with_capacity(n);
        for i in 0..n {
            let own = Arc::new(QueueBoundarySource::new());
            handles.register(
                format!("sa1.{i}"),
                own.clone(),
                Arc::from(format!("主题{i}").as_str()),
            );
            keeps.push(own);
        }
        (setup, keeps)
    }

    /// 锁住 todo 入口封顶：条目数 ≤ [`PANEL_TODO_MAX`]、溢出只报数，且前 N 条按灌入顺序原样保留（清单顺序是模型表达的计划次序）。
    #[test]
    fn panel_view_caps_todos_and_reports_hidden() {
        let store = todo_store(pending_items(25));
        let panel = panel_view(&store, None);

        assert_eq!(panel.todos.len(), PANEL_TODO_MAX, "条目数必须封顶");
        assert_eq!(panel.todos_hidden, 1, "溢出条数只留下计数");
        let texts: Vec<&str> = panel.todos.iter().map(|t| t.text.as_str()).collect();
        let expected: Vec<String> = (0..PANEL_TODO_MAX).map(|i| format!("任务{i}")).collect();
        assert_eq!(
            texts,
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "前 24 条必须与灌入顺序逐一相同（不排序、不跳条）"
        );
    }

    /// 锁住在跑栏同样封顶、溢出只计数。
    #[test]
    fn panel_view_caps_running_and_reports_hidden() {
        let store = todo_store(Vec::new());
        let (setup, _keeps) = subagent_with_live(9);
        let panel = panel_view(&store, Some(&setup));

        assert_eq!(panel.running.len(), PANEL_RUNNING_MAX, "在跑栏必须封顶");
        assert_eq!(panel.running_hidden, 1, "溢出的在跑项只留下计数");
    }

    /// 锁住按**字符**截断（`&s[..96]` 这类字节截断会切坏多字节序列）。
    #[test]
    fn panel_view_truncates_todo_content_by_chars_not_bytes() {
        let store = todo_store(vec![ys_tools_todo::TodoItem::new(
            "字".repeat(200),
            TodoStatus::Pending,
        )]);
        let panel = panel_view(&store, None);

        assert_eq!(
            panel.todos[0].text.chars().count(),
            MAX_TODO_CONTENT_CHARS,
            "截断按字符数，不是字节数、也不是显示列宽"
        );
    }

    /// 锁住状态映射不错位（尤其 `Cancelled` 落 `Done` 而非 `Plain`）。
    #[test]
    fn panel_view_maps_todo_status_to_row_mark() {
        let store = todo_store(vec![
            ys_tools_todo::TodoItem::new("①", TodoStatus::Pending),
            ys_tools_todo::TodoItem::new("②", TodoStatus::InProgress),
            ys_tools_todo::TodoItem::new("③", TodoStatus::Completed),
            ys_tools_todo::TodoItem::new("④", TodoStatus::Cancelled),
            ys_tools_todo::TodoItem::new("⑤", TodoStatus::Pending),
        ]);
        let panel = panel_view(&store, None);

        let marks: Vec<RowMark> = panel.todos.iter().map(|t| t.mark).collect();
        assert_eq!(
            marks,
            vec![
                RowMark::Plain,
                RowMark::Active,
                RowMark::Done,
                // 放弃也是「不用再做了」：与完成同档。
                RowMark::Done,
                RowMark::Plain,
            ],
            "`Cancelled` 必须落 `Done`（落 `Plain` 会让放弃项显示成待办）"
        );
    }

    /// 锁住空态是**两个空 `Vec` + 两个 0** 而非 `None`（侧栏恒有一个框）。
    #[test]
    fn panel_view_returns_empty_panel_for_empty_inputs() {
        let store = todo_store(Vec::new());
        let panel = panel_view(&store, None);

        assert!(panel.todos.is_empty(), "无清单时 todo 栏是空 Vec");
        assert!(panel.running.is_empty(), "无子 agent 时在跑栏是空 Vec");
        assert_eq!(panel.todos_hidden, 0, "空态不得报溢出");
        assert_eq!(panel.running_hidden, 0, "空态不得报溢出");
    }

    /// 锁住「恰好取满」这个边界（`saturating_sub`，不该下溢）。
    #[test]
    fn panel_view_exactly_at_limits_reports_no_hidden() {
        let store = todo_store(pending_items(PANEL_TODO_MAX));
        let (setup, _keeps) = subagent_with_live(PANEL_RUNNING_MAX);
        let panel = panel_view(&store, Some(&setup));

        assert_eq!(panel.todos.len(), PANEL_TODO_MAX);
        assert_eq!(panel.todos_hidden, 0, "恰好取满不得报溢出");
        assert_eq!(panel.running.len(), PANEL_RUNNING_MAX);
        assert_eq!(panel.running_hidden, 0, "恰好取满不得报溢出");
    }

    /// M9 投影：`search_quota_rows` 只列已配后端，`limit` 取 `[websearch]` 的额度键（`0` ⇒ `None` 即不限）。
    #[test]
    fn search_quota_rows_lists_only_configured_backends_in_chain_order() {
        let dir = temp_dir("quota_rows");
        let mut cfg = Config::blank();
        let cfg_path = dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            "[websearch]\ntavily_key = \"t\"\nyuanbao_key = \"y\"\ntavily_monthly_limit = 0\n",
        )
        .unwrap();
        cfg.load_user_config(&cfg_path);

        let web = ys_tools_web::WebConfig::with_client(
            reqwest::Client::new(),
            ys_tools_web::FetchedDir::None,
        );
        let rows = search_quota_rows(&web, &cfg);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["tavily", "yuanbao"], "只列已配后端且按链序");
        assert_eq!(rows[0].limit, None, "tavily 的额度键 0 ⇒ 不限");
        assert_eq!(rows[1].limit, None, "yuanbao 缺省 = 不限（免费 2000 后计费）");
        assert_eq!(rows[0].free_limit, 1000);
        assert_eq!(rows[1].free_limit, 2000);
        assert_eq!(rows[1].price_per_1k, Some(4));
        assert!(rows.iter().all(|r| r.used == 0), "新账本全 0");

        // 记一次 tavily 消费，快照随之反映。
        assert!(
            web.quota()
                .reserve(ys_tools_web::Kind::Tavily, None, ys_tools_web::now_secs())
        );
        let rows = search_quota_rows(&web, &cfg);
        assert_eq!(rows[0].used, 1, "已用数取自账本");

        // 零配置 ⇒ 空（`/status` 整行省略）。
        let empty = Config::blank();
        assert!(search_quota_rows(&web, &empty).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
