//! Agent 装配工厂：启动路径与会话内 `/resume` 换工作区共用这一份序列 —— 工具表 / `working_dir` / 系统提示词三者必须一起换（否则工具写到旧树、提示词谎报 cwd），且装配本身无副作用。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ys_component::RunLimits;
use ys_runtime::{Agent, BuildError};
use ys_tool::Tool;
use ys_tools_basic::{BashBgTool, BashTool};
use ys_tools_web::WebConfig;

use crate::backgrounds::BackgroundContext;
use crate::prompt;
use crate::skills::Catalogue;
use crate::subagent::{
    SubagentHandles, SubagentSetup, SubagentsDir,
};
use crate::{fixed_prompt_tokens, toolset};

/// `run_start` 的工具元数据：名字 + spec 的 JSON 字节数（不记内容）。
fn tool_spec_bytes(specs: &[ys_tool::ToolSpec]) -> Vec<(String, usize)> {
    specs
        .iter()
        .map(|spec| {
            (
                spec.name.clone(),
                serde_json::to_string(spec)
                    .map(|json| json.len())
                    .unwrap_or(0),
            )
        })
        .collect()
}

/// `general` 且无自定义角色 ⇒ `None`（逐字节同今天）；有自定义角色 ⇒ 只渲染 `<available_agents>`。
fn role_tail<'a>(
    role: Option<&'a crate::roles::RoleDef>,
    body: Option<&'a str>,
    tool_names: &'a [String],
    roster: Option<&'a [(String, String)]>,
) -> Option<prompt::RoleTail<'a>> {
    match role {
        Some(def) => Some(prompt::RoleTail {
            name: &def.name,
            source: &def.path,
            tools: tool_names,
            body: body.unwrap_or(&def.prompt),
            agents: roster,
        }),
        None => roster.map(|agents| prompt::RoleTail {
            name: "",
            source: Path::new(""),
            tools: &[],
            body: "",
            agents: Some(agents),
        }),
    }
}

/// 技能目录快照的可变单元：读侧零拷贝拿 `Arc`，写侧仅在字节内容变化时换快照。
pub(crate) struct CatalogueCell {
    inner: Mutex<Arc<Catalogue>>,
}

impl CatalogueCell {
    fn new(catalogue: Catalogue) -> Self {
        Self {
            inner: Mutex::new(Arc::new(catalogue)),
        }
    }

    pub(crate) fn snapshot(&self) -> Arc<Catalogue> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn swap_if_changed(&self, next: Catalogue) -> bool {
        let mut current = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if next == **current {
            return false;
        }
        *current = Arc::new(next);
        true
    }
}

/// 装配工厂：持有工作区**无关**的不变量，按给定工作区产出 agent + 子派发配置。
pub struct AgentFactory {
    /// web 配置（工具表与子表共用；`Clone` 值，连接池共享）。
    web: WebConfig,
    /// 会话所属信道（`None` = 终端）：只给**主 agent** 的提示词追加信道段，子 agent 永不继承。
    channel: Option<String>,
    /// skill 目录（进系统提示词的固定段；回合边界扫盘字节比对后按需换快照）。
    catalogue: CatalogueCell,
    /// 扫描根覆盖（`None` = `Config::default_skill_roots`；仅供测试隔离真实 HOME）。
    skill_roots_override: Option<fn(&Path) -> Vec<PathBuf>>,
    /// 父预算**基值**（`fixed_prompt_tokens` 每次按新提示词重算）。
    limits: RunLimits,
    /// 子 agent 的单回合 wall-clock 预算。
    child_budget: Duration,
    /// 子 agent 产物目录（`Arc` 跨重建共享；清理只在 `main` 启动期做）。
    subagents_dir: Arc<SubagentsDir>,
    /// 后台派发结果的**跨回合**投递表：**进程级**（后台跑着的子 agent 不随重建消失，完成时写的必须是同一份）。
    subagent_results: Arc<crate::subagent::PendingResults>,
    /// 进程级的「仍在跑」计数（ADR-0055）：同上跨重建共享 —— 否则新回合读到的 `0` 会让父回合提前收场。
    subagent_live: Arc<crate::subagent::LiveSubagents>,
    /// handle → 子 agent 自己那份边界源：同上跨重建共享 —— 注册表必须与工具持有的是**同一份**，否则已在跑的子 agent 发不到。
    subagent_handles: Arc<SubagentHandles>,
    /// 后台命令上下文（**进程级**，`None` = 无后台能力）：注册表随工厂冻结，会话 id 在运行期共享槽里。
    backgrounds: Option<BackgroundContext>,
    /// todo 清单的唯一真值（**进程级**）：工具持的就是这份 `Arc` ⇒ `/new` 的 retarget 换内部路径、工具不必重建。
    todo: Arc<ys_tools_todo::TodoStore>,
    /// 跨会话记忆真值（**进程级**）。`None` ⇒ 开关关，父表不加 `remember`（工具面回到 15 元）。
    memory: Option<Arc<ys_tools_memory::MemoryStore>>,
    /// 当前会话 id 的共享槽 —— 后台工具与 `remember` 共读同一份。
    session: ys_tool::SessionSlot,
    /// 扫描得到的自定义角色（启动期一次、`Arc` 跨重建共享）：父提示的 `<available_agents>` 与派发期 `plan_for` 同源读它。
    roles: Arc<Vec<crate::roles::RoleDef>>,
    /// 沙箱覆盖档位（`--no-sandbox` / `/sandbox off` ⇒ `Some("off")`）：运行期可改，压过 `config.toml` 的 `sandbox` 键。
    sandbox_override: Mutex<Option<String>>,
    /// `read` 结果字节预算（`[runtime].result_budget_bytes`）；父子两表同值。
    result_budget: usize,
    /// 在跑子 agent 的唯一记本（名额凭证 / 句柄 / 待投结果同一记录）。
    #[allow(dead_code)]
    live_subagent_ledger: Arc<ys_tools_basic::live_subagent_ledger::LiveSubagentLedger>,
    /// 已探测的环境（后端 / 执行器 / 沙箱提示）按 `(workspace, 沙箱策略)` 缓存：角色切换只重建工具表。
    probe_cache: Mutex<HashMap<ProbeKey, toolset::Probe>>,
    /// 进程级唯一进程名额池；`Arc` 跨工厂重建共享，启动期定死。
    process_pool: Arc<ys_tools_basic::process_pool::ProcessPool>,
    /// 进程级常驻收尸器；与名额池同生命周期。
    exit_reactor: Option<Arc<ys_tools_basic::reactor::ExitReactor>>,
}

/// 探测缓存的键：沙箱配置键 + CLI 覆盖档位 + 凭据拒绝清单三者决定执行器与沙箱提示。
/// **不含工作区**：写根是启动期定死的那份，`/cd` 换目录不应重探也不能重造沙箱。
type ProbeKey = (Option<String>, Option<String>, Option<Vec<String>>);

/// [`AgentFactory::build`] 的产物：`agent` 交运行时；`subagent` 交 `app_loop`；`limits` / `hint` 供启动期提示。
pub struct BuiltAgent {
    pub agent: Agent,
    pub subagent: SubagentSetup,
    /// 已填入 `fixed_prompt_tokens` 的最终预算（供 `fixed_cost_note` 判定）。
    pub limits: RunLimits,
    /// 工具表装配的降级提示（`rg`/`fd` 缺失等）—— **仅在启动期**消费。
    pub hint: Option<String>,
    /// 装配期探测**一次**的执行器（`!command` / 子表复用同一份，不每命令重建沙箱）。
    pub exec: ys_tools_basic::Exec,
    /// 进程级唯一名额池（宿主旁路派生点共用）。
    #[allow(dead_code)]
    pub process_pool: Arc<ys_tools_basic::process_pool::ProcessPool>,

    /// `debug` 的 `run_start` 用：工具名 + JSON spec 字节数（与提示词清单同源、顺序即注册顺序 ⇒ 三者不可能漂移）。
    pub tool_specs: Vec<(String, usize)>,
    /// 真实**父表**的 spec（基础 11 元 + `bash_bg` + 派发工具 + `todo`，后四者追加末位）—— assembly 级断言用。
    #[cfg(test)]
    pub parent_specs: Vec<ys_tool::ToolSpec>,
    /// 真实**子表**的 spec（基础 11 元，无后台能力、无清单）—— assembly 级断言用。
    #[cfg(test)]
    pub child_specs: Vec<ys_tool::ToolSpec>,
}

impl AgentFactory {
    /// 冻结工作区无关的量。`limits` 是**基值**（`fixed_prompt_tokens` 由 [`build`](Self::build) 按提示词填）。
    // 参数已到 8 个（工作区无关的量各占一个位置）；包成 struct 只会把「装配期必须显式给出」变成一层间接。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        web: WebConfig,
        catalogue: Catalogue,
        limits: RunLimits,
        child_budget: Duration,
        subagents_dir: Arc<SubagentsDir>,
        todo: Arc<ys_tools_todo::TodoStore>,
        memory: Option<Arc<ys_tools_memory::MemoryStore>>,
        roles: Arc<Vec<crate::roles::RoleDef>>,
        max_processes: usize,
    ) -> Self {
        let process_pool = std::sync::Arc::clone(&crate::post_turn::process_pool(max_processes));
        let exit_reactor = crate::post_turn::process_reactor();
        Self {
            web,
            channel: None,
            catalogue: CatalogueCell::new(catalogue),
            skill_roots_override: None,
            limits,
            child_budget,
            subagents_dir,
            subagent_results: Arc::new(crate::subagent::PendingResults::default()),
            subagent_live: Arc::new(crate::subagent::LiveSubagents::default()),
            subagent_handles: Arc::new(SubagentHandles::default()),
            live_subagent_ledger: Arc::new(ys_tools_basic::live_subagent_ledger::LiveSubagentLedger::default()),
            backgrounds: None,
            todo,
            memory,
            session: ys_tool::SessionSlot::new(""),
            roles,
            sandbox_override: Mutex::new(None),
            result_budget: ys_tool::READ_RESULT_BUDGET_BYTES,
            probe_cache: Mutex::new(HashMap::new()),
            process_pool,
            exit_reactor,
        }
    }
    /// 技能目录快照单元（回合边界重扫按字节比对后换快照）。
    pub(crate) fn catalogue(&self) -> &CatalogueCell {
        &self.catalogue
    }

    /// 回合边界重扫用的 skill 根（生产与启动期同源；测试可覆写以免读真实 HOME）。
    pub(crate) fn skill_roots(&self, cwd: &Path) -> Vec<PathBuf> {
        match self.skill_roots_override {
            Some(f) => f(cwd),
            None => crate::config::Config::default_skill_roots(cwd),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_skill_roots_override(mut self, f: fn(&Path) -> Vec<PathBuf>) -> Self {
        self.skill_roots_override = Some(f);
        self
    }

    /// 搜索后端共享槽的句柄（`/login` 写盘后调 `set_search_config` 热生效）。
    pub fn web(&self) -> &WebConfig {
        &self.web
    }

    /// 记忆真值（`app_loop` 的回合边界注入读它；开关关时 `None` ⇒ 注入判据自然为假）。
    pub fn memory(&self) -> Option<Arc<ys_tools_memory::MemoryStore>> {
        self.memory.clone()
    }

    /// 会话槽（`remember` 的 `source` 与后台工具共读同一份）。
    pub fn session_slot(&self) -> &ys_tool::SessionSlot {
        &self.session
    }

    /// `read` 结果字节预算（装配期插件折表与工具表同源）。
    pub fn result_budget(&self) -> usize {
        self.result_budget
    }

    /// 后台命令上下文（进程级，`None` = 无后台能力）。
    pub fn backgrounds(&self) -> Option<&BackgroundContext> {
        self.backgrounds.as_ref()
    }

    /// 注入后台命令上下文（**进程级**，随工厂冻结）：`/resume` 重建走同一工厂 ⇒ 注册表同一份；未注入则父表少两元。
    pub fn with_backgrounds(mut self, backgrounds: BackgroundContext) -> Self {
        // 会话槽**借用后台上下文那一份**：各持一份会让 `remember` 的 `source` 在换会话后永久停在初值。
        self.session = backgrounds.session().clone();
        self.backgrounds = Some(backgrounds);
        self
    }

    /// 会话所属信道（只影响主 agent 提示词；子 agent 不继承）。
    pub fn with_channel(mut self, channel: Option<String>) -> Self {
        self.channel = channel;
        self
    }

    /// 沙箱覆盖档位初值（`--no-sandbox` ⇒ `Some("off")`）：压过 `config.toml` 的 sandbox 键。
    pub fn with_sandbox_override(mut self, value: Option<String>) -> Self {
        self.sandbox_override = Mutex::new(value);
        self
    }

    /// 运行期改沙箱覆盖档位（`/sandbox off|on`）：`Some("off")` = 关，`None` = 回到配置档位。
    pub fn set_sandbox_override(&self, value: Option<String>) {
        *self
            .sandbox_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
    }

    /// 当前沙箱覆盖档位（`Some("off")` = 被关闭；`None` = 走配置档位）。
    pub fn sandbox_override(&self) -> Option<String> {
        self.sandbox_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 注入 `read` 结果字节预算（父子两表同值）。
    pub fn with_result_budget(mut self, result_budget: usize) -> Self {
        self.result_budget = result_budget;
        self
    }

    /// 同步口：`-p` / `--json` 不挂后台上下文，但 `remember` 仍需正确的 `source` ⇒ 直接写同一份槽。
    pub fn sync_session(&self, session: impl Into<String>) {
        self.session.set(session);
    }

    /// 清单真值的只读句柄 —— 初始 [`TodoStore::retarget`] 只能由入口在会话路径确定后调（惰性落盘）。
    pub fn todo(&self) -> Arc<ys_tools_todo::TodoStore> {
        self.todo.clone()
    }

    /// 在跑子 agent 的唯一记本（与名额池共享同一 `Arc` 的独立类型）。
    #[allow(dead_code)]
    pub fn live_subagent_ledger(&self) -> Arc<ys_tools_basic::live_subagent_ledger::LiveSubagentLedger> {
        self.live_subagent_ledger.clone()
    }

    /// 子 agent 结果投递表（`subagent_await` 工具与追问判据共享同一份）。
    pub fn subagent_results(&self) -> Arc<crate::subagent::PendingResults> {
        self.subagent_results.clone()
    }

    /// 扫描得到的角色定义（`app_loop` 的角色投影与 `/agent` 切换读同一份）。
    pub fn roles(&self) -> Arc<Vec<crate::roles::RoleDef>> {
        self.roles.clone()
    }

    /// 按 `workspace` 装配 general 视图：逐字节等于 [`build_role`](Self::build_role)`(workspace, None)`。
    #[allow(dead_code)]
    pub fn build(&self, workspace: &Path) -> Result<BuiltAgent, BuildError> {
        self.build_role(workspace, None)
    }

    /// 按 `workspace` + 角色装配：`role = None` ⇒ general（与今天逐字节相同），`Some(def)` ⇒ 父表 = 基础 11 元按 `def.tools` 过滤 + 追加段恒在、父提示带 `<role>`；子/explore 视图同源过滤。
    pub fn build_role(
        &self,
        workspace: &Path,
        role: Option<&crate::roles::RoleDef>,
    ) -> Result<BuiltAgent, BuildError> {
        self.build_role_with_plugins(workspace, role, None)
    }

    /// 同 [`build_role`](Self::build_role)，但接受装配期插件折出的工具声明（`None` = 走同步同源路径）。
    /// `plugins` 由 [`crate::plugin_assembly::fold_plugin_tools`] 在 tokio runtime 内产出。
    pub fn build_role_with_plugins(
        &self,
        workspace: &Path,
        role: Option<&crate::roles::RoleDef>,
        plugins: Option<crate::plugin_assembly::PluginTools>,
    ) -> Result<BuiltAgent, BuildError> {
        let catalogue = self.catalogue.snapshot();
        self.build_role_with_catalogue(workspace, role, plugins, &catalogue)
    }

    /// 用显式 `catalogue` 装配：重扫时先按新目录 build、成功后再换快照，消除半换窗口。
    pub(crate) fn build_role_with_catalogue(
        &self,
        workspace: &Path,
        role: Option<&crate::roles::RoleDef>,
        plugins: Option<crate::plugin_assembly::PluginTools>,
        catalogue: &crate::skills::Catalogue,
    ) -> Result<BuiltAgent, BuildError> {
        // 作用域随工作区重算：会话内 `/resume` 换工作区后记忆必须换读那一份 `MEMORY.md`。
        if let Some(memory) = &self.memory {
            memory.reopen(&crate::config::Config::memory_roots(workspace));
        }

        // 子 agent 的工具表 = 基础 11 元（按角色允许集过滤；`None` 时逐字节同 `build_tools`）—— 永远无追加段。
        let sandbox_config = crate::config::Config::configured_sandbox();
        let credential_paths = crate::config::Config::configured_credential_paths();
        let opts = self.probe_opts(role, sandbox_config.as_deref(), credential_paths.as_deref());
        // 探测（PATH 扫描 + 执行器 / 沙箱）与角色无关 ⇒ 按 `(workspace, 策略)` 缓存，切换角色只重建工具表。
        let probe = self.cached_probe(workspace, &opts);
        let readonly_builtin = role
            .map(|def| crate::roles::is_readonly_builtin(&def.name))
            .unwrap_or(false);
        type PluginSlot = Option<Vec<ys_tool::ToolPlugin>>;
        type LoopSlot = Option<std::sync::Arc<dyn crate::agent_loop_service::AgentLoopFactory>>;
        let (base_plugins, basic_and_appended, appended, loop_factory):
            (PluginSlot, PluginSlot, PluginSlot, LoopSlot) = match plugins {
            Some(tools) => (
                Some(tools.base),
                Some(tools.basic_and_appended),
                Some(tools.appended),
                tools.loop_factory,
            ),
            None => (None, None, None, None),
        };
        let buf_opts = toolset::ToolOpts {
            probe: Some(&probe),
            plugins: base_plugins,
            ..opts
        };
        let (base_tools, hint, exec) =
            toolset::build_tools_with(workspace, self.web.clone(), buf_opts);
        let child_specs: Vec<_> = base_tools.iter().map(|t| t.spec()).collect();
        let child_prompt =
            prompt::build_system_prompt(workspace, &child_specs, catalogue);

        let subagent = self.build_subagent_setup(
            workspace,
            &child_specs,
            child_prompt,
            exec.clone(),
            role.and_then(|def| def.tools.as_deref()),
        );

        // 父表 = 子表 + 追加段末位（追加段恒在，过滤只作用于基础 11 元）。
        let tools = self.append_parent_tools(
            workspace,
            base_tools,
            &exec,
            readonly_builtin,
            basic_and_appended,
            appended,
        );
        let specs: Vec<_> = tools.iter().map(|t| t.spec()).collect();
        // `run_start` 的工具元数据：名字 + spec 的 JSON 字节数（不记内容）。
        let tool_specs = tool_spec_bytes(&specs);

        let roster = self.role_roster();
        let role_tool_names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
        let body = role.map(|def| crate::roles::prompt_body(def, exec.has_sandbox()));
        let tail = role_tail(role, body.as_deref(), &role_tool_names, roster.as_deref());
        let system_prompt = prompt::build_system_prompt_with_tail(
            workspace,
            &specs,
            catalogue,
            tail.as_ref(),
            self.channel.as_deref(),
        );

        // **压缩耦合修正**（设计 §选择理由 E）：量一次每轮固定开销交给 `BasicLoop`。
        let mut limits = self.limits.clone();
        limits.fixed_prompt_tokens = fixed_prompt_tokens(&system_prompt, &specs);

        let agent = crate::build_agent_with_loop(
            system_prompt,
            workspace.to_path_buf(),
            tools,
            limits.clone(),
            loop_factory,
        )?;
        Ok(BuiltAgent {
            agent,
            subagent,
            limits,
            hint,
            exec,
            process_pool: Arc::clone(&self.process_pool),
            tool_specs,
            #[cfg(test)]
            parent_specs: specs,
            #[cfg(test)]
            child_specs,
        })
    }

    /// 装配期探测键：与 `build_role_with_plugins` 同源，保证 `fold_plugins` 与装配共用同一份 `Probe`。
    pub fn probe_opts<'a>(
        &'a self,
        role: Option<&'a crate::roles::RoleDef>,
        sandbox_config: Option<&'a str>,
        credential_paths: Option<&'a [String]>,
    ) -> toolset::ToolOpts<'a> {
        let readonly_builtin = role
            .map(|def| crate::roles::is_readonly_builtin(&def.name))
            .unwrap_or(false);
        let override_value = self.sandbox_override();
        let sandbox_override: Option<String> = if readonly_builtin {
            Some("ro".to_string())
        } else {
            override_value
        };
        toolset::ToolOpts {
            allow: role.and_then(|def| def.tools.as_deref()),
            sandbox: sandbox_config,
            sandbox_override,
            budget: Some(self.result_budget),
            credentials: credential_paths,
            ..toolset::ToolOpts::default()
        }
    }

    /// 取缓存的探测结果（未命中则现探并记下）：键 = 工作区 + 两个沙箱选择键。
    pub fn probe_for(&self, workspace: &Path, opts: &toolset::ToolOpts<'_>) -> toolset::Probe {
        self.cached_probe(workspace, opts)
    }

    /// 取缓存的探测结果（未命中则现探并记下）：键 = 两个沙箱选择键 + 凭据清单（无工作区）。
    fn cached_probe(&self, workspace: &Path, opts: &toolset::ToolOpts<'_>) -> toolset::Probe {
        let key: ProbeKey = (
            opts.sandbox.map(str::to_owned),
            opts.sandbox_override.clone(),
            opts.credentials.map(|paths| paths.to_vec()),
        );
        if let Some(probe) = self
            .probe_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).cloned())
        {
            return probe;
        }
        let fresh = toolset::probe_env_with_pool(
            workspace,
            opts,
            Some(&self.process_pool),
            self.exit_reactor.as_ref(),
        );
        if let Ok(mut cache) = self.probe_cache.lock() {
            cache.insert(key, fresh.clone());
        }
        fresh
    }

    /// 子 agent 装配：探索提示 + 子预算（`fixed_prompt_tokens` 取**探索子表**的值）。
    fn build_subagent_setup(
        &self,
        workspace: &Path,
        child_specs: &[ys_tool::ToolSpec],
        child_prompt: String,
        exec: ys_tools_basic::Exec,
        parent_allow: Option<&[String]>,
    ) -> SubagentSetup {
        // 探索表 = 子表去掉写工具（**排除集之外全进** ⇒ 新增工具默认进 explore，`ocr` 是有意保留的只读例外）。
        let explore_specs: Vec<_> = child_specs
            .iter()
            .filter(|spec| !matches!(spec.name.as_str(), "write" | "edit"))
            .cloned()
            .collect();
        let explore_prompt =
            prompt::build_explore_prompt(workspace, &explore_specs, &self.catalogue.snapshot());

        // 子预算同源，但 `fixed_prompt_tokens` 必须填**探索子表**的值（取更紧的只读表作基线）。
        let mut child_limits = self.limits.clone();
        child_limits.fixed_prompt_tokens = fixed_prompt_tokens(&explore_prompt, &explore_specs);
        SubagentSetup::shared(
            child_prompt,
            child_limits,
            self.child_budget,
            workspace.to_path_buf(),
            self.web.clone(),
            self.subagents_dir.clone(),
            self.subagent_results.clone(),
            self.subagent_live.clone(),
        )
        .with_explore_prompt(explore_prompt)
        .with_roles(self.roles.clone(), (*self.catalogue.snapshot()).clone())
        .with_handles(self.subagent_handles.clone())
        // 与后台工具 / `remember` 共用同一份会话槽：`/new` / `/resume` 写槽即同时刷新子 agent 结果的会话归属。
        .with_session(self.session.clone())
        .with_result_budget(self.result_budget)
        .with_parent_allow(parent_allow.map(|a| a.to_vec()))
        .with_exec(exec)
    }

    /// `<available_agents>` 的角色清单（按名升序；空角色集 ⇒ `None`）。
    fn role_roster(&self) -> Option<Vec<(String, String)>> {
        if self.roles.is_empty() {
            return None;
        }
        let mut roster: Vec<(String, String)> = self
            .roles
            .iter()
            .map(|def| (def.name.clone(), def.description.clone()))
            .collect();
        roster.sort();
        Some(roster)
    }

    /// 在子表后追加父表专属工具（顺序是契约：只会往后长）；只读内置角色减 `remember` 与三个 `subagent_*`。
    #[allow(clippy::too_many_arguments)]
    fn append_parent_tools(
        &self,
        workspace: &Path,
        mut tools: Vec<Box<dyn Tool>>,
        exec: &ys_tools_basic::Exec,
        readonly_builtin: bool,
        basic_and_appended: Option<Vec<ys_tool::ToolPlugin>>,
        appended: Option<Vec<ys_tool::ToolPlugin>>,
    ) -> Vec<Box<dyn Tool>> {
        let basic_plugins = match basic_and_appended {
            Some(plugins) => plugins,
            None => crate::subagent_plugin::subagent_tool_plugins(self.subagent_results.clone()),
        };
        if let Some(context) = &self.backgrounds {
            // 父表的 `bash` 换成挂后台能力的版本（超时不杀进程组，过继给注册表）：**位置不能动**（仍在原位，否则前缀契约失败）。
            if let Some(bash) = tools.iter_mut().find(|t| t.spec().name == "bash") {
                *bash = Box::new(
                    BashTool::new(workspace.to_path_buf())
                        .with_exec(exec.clone())
                        .with_worktrees(Arc::new(
                            crate::worktree_resolver::HostWorktrees::new(workspace.to_path_buf()),
                        ))
                        .with_backgrounds(context.tasks().clone(), context.session().clone())
                        .with_spill_root(context.tasks().root().to_path_buf()),
                );
            }
            tools.push(Box::new(
                BashBgTool::new(
                    context.tasks().clone(),
                    workspace.to_path_buf(),
                    context.session().clone(),
                )
                .with_exec(exec.clone())
                .with_worktrees(Arc::new(
                    crate::worktree_resolver::HostWorktrees::new(workspace.to_path_buf()),
                )),
            ));
        }
        // **追加顺序是契约**：`subagent_async` 必须排在 `bash_bg` **之后**，追加段只能往后长 —— 子表仍是父表 JSON 的字节前缀。
        // 只读内置角色也挂派发面：派出的子表继承父允许集（`with_parent_allow`）⇒ 仍无 `write`/`edit`。
        for plugin in &basic_plugins {
            if crate::plugin_assembly::APPENDED_ORDER.contains(&plugin.order)
                && plugin.order != ys_tools_basic::plugin::ORDER_BASH_BG
            {
                tools.extend(plugin.tools.iter().map(|t| {
                    // 三条 `subagent_*` 无状态，按同源声明重建（不能从 `&dyn Tool` 克隆）。
                    match t.spec().name.as_str() {
                        "subagent_async" => {
                            Box::new(crate::subagent::SubagentAsyncTool::new()) as Box<dyn Tool>
                        }
                        "subagent_list" => {
                            Box::new(crate::subagent::SubagentListTool::new()) as Box<dyn Tool>
                        }
                        "subagent_send" => {
                            Box::new(crate::subagent::SubagentSendTool::new()) as Box<dyn Tool>
                        }
                        "subagent_await" => Box::new(crate::subagent::SubagentAwaitTool::new(
                            self.subagent_results.clone(),
                        )) as Box<dyn Tool>,
                        other => panic!("追加段声明含未知工具: {other}"),
                    }
                }));
            }
        }
        // 追加段末两位：插件折表给的 `todo`（100）与 `remember`（101）；`None` ⇒ 同步同源构造。
        match appended {
            Some(plugins) => {
                for plugin in plugins {
                    if readonly_builtin && is_memory_plugin(&plugin) {
                        continue;
                    }
                    tools.extend(plugin.tools);
                }
            }
            None => {
                // **`todo` 在追加段末位**：进基础表会同时打破前缀契约与「子 agent 不写同一份清单」。
                tools.push(ys_tools_todo::todo_tool(self.todo.clone()));
                // **`remember` 在 `todo` 之后**：同样不能进基础表，否则子表不再是父表 JSON 的字节前缀。
                // 只读内置角色不挂它：它写的 `MEMORY.md` 就在 `<workspace>/.yushan/memory/`。
                if !readonly_builtin && let Some(memory) = &self.memory {
                    tools.push(ys_tools_memory::remember_tool(
                        memory.clone(),
                        self.session.clone(),
                    ));
                }
            }
        }
        tools
    }
}

/// 该声明是否属于 `remember`（只读内置角色不挂它）—— 按 order 判，不靠工具名字符串。
fn is_memory_plugin(plugin: &ys_tool::ToolPlugin) -> bool {
    plugin.order == ys_tools_memory::ORDER
}

// 沙箱探针在 Windows 上没有可观察结果，那份断言与变量会空悬。
#[cfg(test)]
mod tests {
    #![cfg_attr(not(unix), allow(dead_code, unused_variables))]

    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use ys_tools_basic::{BackgroundTasks, BgLimits, SessionSlot};
    use ys_tools_web::FetchedDir;

    use crate::subagent::SubagentsDir;

    /// 连续两次 `snapshot()` 共用同一个 `Arc`，不复制目录内容。
    #[test]
    fn snapshot_reuses_the_same_arc() {
        let cell = CatalogueCell::new(crate::skills::catalogue(
            Vec::new(),
            crate::skills::Budget::default(),
        ));
        let a = cell.snapshot();
        let b = cell.snapshot();
        assert!(Arc::ptr_eq(&a, &b));
    }

    /// 内容相同不换快照；内容变了才换。
    #[test]
    fn unchanged_catalogue_does_not_swap() {
        let budget = crate::skills::Budget::default();
        let cell = CatalogueCell::new(crate::skills::catalogue(Vec::new(), budget));
        let before = cell.snapshot();

        assert!(!cell.swap_if_changed(crate::skills::catalogue(Vec::new(), budget)));
        assert!(Arc::ptr_eq(&before, &cell.snapshot()));

        let changed = crate::skills::catalogue(
            vec![crate::skills::SkillEntry {
                command: "alpha".into(),
                label: "alpha".into(),
                description: "测试条目".into(),
                path: PathBuf::from("/tmp/alpha/SKILL.md"),
                scope: crate::skills::Scope::User,
                model_visible: true,
                user_invocable: true,
            }],
            budget,
        );
        assert!(cell.swap_if_changed(changed));
        assert!(!Arc::ptr_eq(&before, &cell.snapshot()));

        // 同长度不同内容也必须触发替换，防止把判据退化成只比 `bytes`。
        let same_size = crate::skills::catalogue(
            vec![crate::skills::SkillEntry {
                command: "alpha".into(),
                label: "alpha".into(),
                description: "甲乙丙丁".into(),
                path: PathBuf::from("/tmp/alpha/SKILL.md"),
                scope: crate::skills::Scope::User,
                model_visible: true,
                user_invocable: true,
            }],
            budget,
        );
        let prev = cell.snapshot();
        assert_eq!(prev.bytes, same_size.bytes, "测试前提：两条目录等长");
        assert!(cell.swap_if_changed(same_size));
        assert!(!Arc::ptr_eq(&prev, &cell.snapshot()));
    }

    /// M2：`build_role_with_catalogue` 的 `limits.fixed_prompt_tokens` 随显式目录快照重算。
    #[test]
    fn explicit_catalogue_recomputes_fixed_prompt_tokens() {
        let base = unique_dir("m2_fixed");
        let f = factory(&base);
        let budget = crate::skills::Budget::default();
        let empty = crate::skills::catalogue(Vec::new(), budget);
        let full = crate::skills::catalogue(
            vec![crate::skills::SkillEntry {
                command: "probe".into(),
                label: "probe".into(),
                description: "重扫固定开销探针".into(),
                path: base.join("probe/SKILL.md"),
                scope: crate::skills::Scope::User,
                model_visible: true,
                user_invocable: true,
            }],
            budget,
        );
        let a = f
            .build_role_with_catalogue(&base, None, None, &empty)
            .unwrap();
        let b = f
            .build_role_with_catalogue(&base, None, None, &full)
            .unwrap();
        assert!(
            b.limits.fixed_prompt_tokens > a.limits.fixed_prompt_tokens,
            "新目录段变长后固定开销须随之增大"
        );
        assert_eq!(
            b.limits.fixed_prompt_tokens,
            fixed_prompt_tokens(b.agent.system_prompt().unwrap(), &b.parent_specs),
            "fixed_prompt_tokens 必须等于新提示词 + 工具表的估算值"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// I1 / T13：进程内唯一名额池跨工厂重建共享，且 `Exec` 也指向同一把池。
    #[test]
    fn single_process_pool_shared_across_rebuilds_and_exec() {
        let base = unique_dir("single_pool");
        let f = factory(&base);
        let built1 = f.build(&base).unwrap();
        let built2 = f.build(&base).unwrap();
        assert!(Arc::ptr_eq(&f.process_pool, &built1.process_pool));
        assert!(Arc::ptr_eq(&f.process_pool, &built2.process_pool));
        assert!(Arc::ptr_eq(&f.process_pool, built1.exec.process_pool()));
        assert!(Arc::ptr_eq(&f.process_pool, built2.exec.process_pool()));
        assert!(Arc::ptr_eq(&f.process_pool, &crate::post_turn::process_pool(32)));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 进程内唯一临时目录（原子序号 + `process::id()`，并行安全）。
    fn unique_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_assembly_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `unique_dir` 的 `target/tmp` 版：在 `/tmp` 之外（`WorkspaceRo` 恒放 `/tmp:rw`），
    /// 又落在 workspace 内，跑在外层只读/读写沙箱里都可写。
    fn unique_target_tmp(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(format!(
                "yushan_assembly_{tag}_{}_{seq}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 生产同形的工厂（**带**后台上下文）：注册表落临时目录，**绝不**碰真实 `bg` 目录。
    fn factory(base: &Path) -> AgentFactory {
        // 确定性 web 配置：绝不 `from_env()`（结果随机器 env 漂移）。
        let web = WebConfig::offline(FetchedDir::Temp(base.join("fetched")));
        let catalogue = crate::skills::catalogue(Vec::new(), crate::skills::Budget::default());
        let backgrounds = BackgroundContext::new(
            Arc::new(BackgroundTasks::new(base.join("bg"), BgLimits::default())),
            SessionSlot::new("assembly-test"),
        );
        AgentFactory::new(
            web,
            catalogue,
            RunLimits::default(),
            Duration::from_secs(30),
            Arc::new(SubagentsDir::at(base.join("subagents"), false)),
            ys_tools_todo::TodoStore::open(Some(&base.join("assembly-test.todo.json"))),
            None,
            Arc::new(Vec::new()),
            32,
        )
        .with_backgrounds(backgrounds)
    }

    /// 同形工厂，但**记忆开关开** ⇒ 父表 16 元（生产形态的默认形状之一）。
    fn factory_with_memory(base: &Path) -> AgentFactory {
        let web = WebConfig::offline(FetchedDir::Temp(base.join("fetched")));
        let catalogue = crate::skills::catalogue(Vec::new(), crate::skills::Budget::default());
        let backgrounds = BackgroundContext::new(
            Arc::new(BackgroundTasks::new(base.join("bg"), BgLimits::default())),
            SessionSlot::new("assembly-test"),
        );
        AgentFactory::new(
            web,
            catalogue,
            RunLimits::default(),
            Duration::from_secs(30),
            Arc::new(SubagentsDir::at(base.join("subagents"), false)),
            ys_tools_todo::TodoStore::open(Some(&base.join("assembly-test.todo.json"))),
            Some(ys_tools_memory::MemoryStore::open(&[])),
            Arc::new(Vec::new()),
            32,
        )
        .with_backgrounds(backgrounds)
    }

    /// 同一工厂两个工作区：工具表恒 13 元，而 system prompt 的 `当前工作目录` 跟着工作区变；观测手段是 `limits.fixed_prompt_tokens`（目录名长度不同 ⇒ 估算值不同）。
    #[test]
    fn build_tracks_workspace_in_prompt_fixed_cost() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("tracks");
        let short = base.join("a");
        let long = base.join("a-much-longer-workspace-name");
        std::fs::create_dir_all(&short).unwrap();
        std::fs::create_dir_all(&long).unwrap();

        let f = factory(&base);
        let built_short = f.build(&short).unwrap();
        let built_long = f.build(&long).unwrap();

        let expected: Vec<String> = crate::toolset::tests::expected_order_for_tests()
            .into_iter()
            .chain([
                "bash_bg".to_string(),
                "subagent_async".to_string(),
                "subagent_list".to_string(),
                "subagent_send".to_string(),
                "subagent_await".to_string(),
                "todo".to_string(),
            ])
            .collect();
        assert_eq!(
            built_short.agent.tool_names(),
            expected,
            "父表应为 11 基础 + bash_bg + subagent_async + subagent_list + subagent_send + subagent_await + todo\
             （后六者追加在末位）"
        );
        assert_eq!(
            built_long.agent.tool_names(),
            expected,
            "换工作区不得改变工具表构成"
        );

        assert_eq!(
            built_short.limits.context_window, built_long.limits.context_window,
            "窗口与工作区无关（同一基值）"
        );
        assert_ne!(
            built_short.limits.fixed_prompt_tokens, built_long.limits.fixed_prompt_tokens,
            "system prompt 必须随工作区变（cwd 行长度不同 ⇒ 固定开销不同）"
        );

        // 同一工作区两次构建 ⇒ 固定开销逐值相同（提示词派生是纯函数，无随机/时间量）。
        let again = f.build(&short).unwrap();
        assert_eq!(
            again.limits.fixed_prompt_tokens, built_short.limits.fixed_prompt_tokens,
            "同一工作区两次构建的固定开销必须一致"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// **assembly 级断言**：真实父表 13 元 / 子表 10 元、父表 JSON 以子表 JSON 去末尾 `]` 开头、派发工具族收尾 —— 断言的是 `build` 的真实产物，不是另拼一份。
    #[test]
    fn real_parent_table_keeps_the_child_table_as_its_byte_prefix() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("parent_prefix");
        let f = factory(&base);
        let built = f.build(&base).unwrap();

        // ① 真实父表 17 元、子表 11 元（子 agent 天然没有后台能力与 todo）。
        let parent_names: Vec<&str> = built
            .parent_specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(parent_names.len(), 17, "真实父表应为 17 元");
        assert_eq!(built.child_specs.len(), 11, "真实子表应为 11 元");
        assert_eq!(
            built.agent.tool_names().len(),
            17,
            "注册进 agent 的父表应为 17 元"
        );
        assert!(
            !built.child_specs.iter().any(|spec| spec.name == "bash_bg"),
            "子表不得含后台工具（子 agent 没有后台能力）"
        );

        // ② 真实父表 JSON 以子表 JSON 去末尾 `]` 开头（前缀不变量）。
        let parent_json = serde_json::to_string(&built.parent_specs).unwrap();
        let child_json = serde_json::to_string(&built.child_specs).unwrap();
        assert!(
            parent_json.starts_with(&child_json[..child_json.len() - 1]),
            "父表 JSON 必须以子表 JSON 去末尾 `]` 开头（前缀不变量）"
        );

        // 追加段必须是 `bash_bg` + `subagent_async` + `subagent_list` + `subagent_send` + `subagent_await` + `todo`：顺序即契约，新增项只能往后加（否则已缓存的父前缀提前断掉）。
        let appended = &parent_json[child_json.len() - 1..];
        let tail: Vec<ys_tool::ToolSpec> = built.parent_specs[built.child_specs.len()..].to_vec();
        assert_eq!(
            tail.iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<&str>>(),
            vec![
                "bash_bg",
                "subagent_async",
                "subagent_list",
                "subagent_send",
                "subagent_await",
                "todo"
            ],
            "父表的追加段必须是 bash_bg + subagent_async + subagent_list + subagent_send + subagent_await + todo（顺序即契约）"
        );
        let tail_json = serde_json::to_string(&tail).unwrap();
        assert_eq!(
            appended,
            format!(",{}", &tail_json[1..]),
            "父表 JSON 的追加段必须逐字节等于 bash_bg + 派发工具 + 查清单工具 + 发消息工具 + todo 的序列化"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// **assembly 级断言（末位）**：子表是父表前缀，追加段里 `bash_bg` 在前、`subagent_async` / `subagent_list` / `subagent_send` / `todo` 收尾。
    #[test]
    fn real_parent_table_ends_with_the_subagent_tools() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("parent_last");
        let f = factory(&base);
        let built = f.build(&base).unwrap();

        let parent_names: Vec<&str> = built
            .parent_specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        // **清单工具在末位**：末位一旦换人，已缓存的父前缀就提前断掉。
        assert_eq!(
            &parent_names[parent_names.len() - 5..],
            &[
                "subagent_async",
                "subagent_list",
                "subagent_send",
                "subagent_await",
                "todo"
            ],
            "追加段必须是 subagent_async / subagent_list / subagent_send / subagent_await / todo"
        );
        assert_eq!(
            parent_names.last().copied(),
            Some("todo"),
            "父表末位必须是 `todo`"
        );
        assert_eq!(
            built.agent.tool_names().last().map(String::as_str),
            Some("todo"),
            "注册进 agent 的父表末位也必须是 `todo`"
        );
        // 子 agent 拿不到清单工具 —— 并发写同一份清单会 lost update。
        assert!(
            !built.child_specs.iter().any(|spec| spec.name == "todo"),
            "子表不得包含 `todo`"
        );

        // 开关关 ⇒ 父表仍 15 元、不含 `remember`（工具面与未接线之前逐项相同）。
        assert!(
            !built
                .parent_specs
                .iter()
                .any(|spec| spec.name == "remember"),
            "记忆开关关时父表不得含 `remember`"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// **开关开 ⇒ 父表 16 元，`remember` 在末位（`todo` 之后），子表仍是父表字节前缀。**
    #[test]
    fn real_parent_table_appends_remember_when_memory_is_enabled() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("parent_memory");
        let f = factory_with_memory(&base);
        let built = f.build(&base).unwrap();

        let parent_names: Vec<&str> = built
            .parent_specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(parent_names.len(), 18, "开关开时父表应为 18 元");
        assert_eq!(
            built.child_specs.len(),
            11,
            "子表恒 11 元（记忆工具不进子表）"
        );
        assert_eq!(parent_names.last().copied(), Some("remember"));
        assert_eq!(
            &parent_names[parent_names.len() - 2..],
            &["todo", "remember"],
            "`remember` 紧跟在 `todo` 之后（追加段末位）"
        );
        assert!(
            !built.child_specs.iter().any(|spec| spec.name == "remember"),
            "子表不得含 `remember`"
        );

        // 前缀不变量：子表 11 元仍是父表 JSON 的字节前缀（`]` 换 `,`）。
        let parent_json = serde_json::to_string(&built.parent_specs).unwrap();
        let child_json = serde_json::to_string(&built.child_specs).unwrap();
        assert!(
            parent_json.starts_with(&child_json[..child_json.len() - 1]),
            "追加 `remember` 后子表仍必须是父表 JSON 的字节前缀"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 带自定义角色的工厂：`roles` 非空 ⇒ `general` 的提示也带 `<available_agents>`（只改提示，不改表）。
    fn factory_with_roles(base: &Path, roles: Vec<crate::roles::RoleDef>) -> AgentFactory {
        let web = WebConfig::offline(FetchedDir::Temp(base.join("fetched")));
        let catalogue = crate::skills::catalogue(Vec::new(), crate::skills::Budget::default());
        let backgrounds = BackgroundContext::new(
            Arc::new(BackgroundTasks::new(base.join("bg"), BgLimits::default())),
            SessionSlot::new("assembly-test"),
        );
        AgentFactory::new(
            web,
            catalogue,
            RunLimits::default(),
            Duration::from_secs(30),
            Arc::new(SubagentsDir::at(base.join("subagents"), false)),
            ys_tools_todo::TodoStore::open(Some(&base.join("assembly-test.todo.json"))),
            None,
            Arc::new(roles),
            32,
        )
        .with_backgrounds(backgrounds)
    }

    /// 合成角色定义（不落盘）：断言 `build_role` 的表 / 提示派生用。
    fn role_def(name: &str, tools: Option<Vec<&str>>) -> crate::roles::RoleDef {
        crate::roles::RoleDef {
            name: name.to_string(),
            label: name.to_string(),
            description: format!("{name} role"),
            tools: tools.map(|list| list.into_iter().map(str::to_string).collect()),
            model: None,
            effort: None,
            prompt: format!("You are the {name}."),
            path: PathBuf::from(format!("/agents/{name}/AGENT.md")),
            scope: crate::skills::Scope::Project,
        }
    }

    /// `plan` 的只读承诺：`bash` 写**工作区内**文件被沙箱拒绝（工作区需在 `/tmp` 外：`WorkspaceRo` 恒放 `/tmp:rw`）。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn plan_bash_cannot_write_inside_workspace() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        // 锁只包住读 env / 探沙箱那一段：`await` 前释放，不跟着挂起。
        let prepared = {
            let _guard = crate::test_env::env_lock();
            let base = unique_dir("plan_ro");
            let ws = unique_target_tmp(&format!(
                "plan_ro_ws_{}",
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let def = crate::roles::builtin("plan").expect("内置 plan 应存在");
            let f = factory(&base);
            let built = f.build_role(&ws, Some(&def)).unwrap();
            if !built.exec.has_sandbox() {
                // 本机无沙箱（无 feature 或 seabox 不可用）⇒ 这条用例不适用（此时由提示文案兜底）。
                let _ = std::fs::remove_dir_all(&base);
                let _ = std::fs::remove_dir_all(&ws);
                return;
            }
            let (base_tools, _hint, _exec) = crate::toolset::build_tools_with(
                &ws,
                WebConfig::offline(FetchedDir::Temp(base.join("fetched"))),
                crate::toolset::ToolOpts {
                    allow: def.tools.as_deref(),
                    sandbox: Some("ro"),
                    ..crate::toolset::ToolOpts::default()
                },
            );
            let tools = f.append_parent_tools(&ws, base_tools, &built.exec, true, None, None);
            (base, ws, tools)
        };
        let (base, ws, mut tools) = prepared;
        let bash = tools
            .iter_mut()
            .find(|t| t.spec().name == "bash")
            .expect("plan 父表应有 bash");
        let target = ws.join("plan_probe.txt");
        let ctx = ys_tool::ToolContext::new(None, ws.clone(), ws.clone());
        let result = ys_tool::Tool::call(
            bash.as_ref(),
            serde_json::json!({ "command": format!("echo x > '{}'", target.display()) }),
            ctx,
        )
        .await
        .expect("沙箱拒绝走结果，不是 ToolError");
        assert!(
            result.content.contains("沙箱拒绝："),
            "plan 下 bash 写工作区必须被拒：{}",
            result.content
        );
        assert!(!target.exists(), "目标文件不得被写出");
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 父表追加段的 `bash` 必须真拿到执行器：`ro` 档写 workspace 外必须报 `sandbox denied:`。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn parent_bash_runs_under_sandbox() {
        // `HOME` 是目标落点而 `ro` 恒放通 `/tmp:rw`：不持锁时并发用例把 `HOME` 改到 `/tmp` 下就会假绿。
        let prepared = {
            let _guard = crate::test_env::env_lock();
            let base = unique_dir("parent_sandbox");
            let ws = unique_dir("parent_sandbox_ws");
            let (exec, _hint) = ys_tools_basic::Exec::detect(&ws, Some("ro"));
            if exec.sandbox().is_none() {
                // macOS 上 `sandbox-exec` 缺失即真失败，不得静默跳过。
                if cfg!(target_os = "macos") {
                    panic!("macOS 必须能构造沙箱（/usr/bin/sandbox-exec 缺失？）");
                }
                let _ = std::fs::remove_dir_all(&base);
                let _ = std::fs::remove_dir_all(&ws);
                return;
            }
            // 目标必须落 workspace 与 TMPDIR 之外（两平台都把 TMPDIR 列为可写）。
            let outside = crate::test_env::outside_tmpdir("parent_sandbox_probe");
            let _ = std::fs::remove_file(&outside);
            let (base_tools, _hint, _exec2) = crate::toolset::build_tools_with(
                &ws,
                WebConfig::offline(FetchedDir::Temp(base.join("fetched"))),
                crate::toolset::ToolOpts {
                    sandbox: Some("ro"),
                    ..crate::toolset::ToolOpts::default()
                },
            );
            let f = factory(&base);
            let tools = f.append_parent_tools(&ws, base_tools, &exec, false, None, None);
            (base, ws, outside, tools)
        };
        let (base, ws, outside, mut tools) = prepared;

        let bash = tools
            .iter_mut()
            .find(|t| t.spec().name == "bash")
            .expect("父表里应有 bash");
        let ctx = ys_tool::ToolContext::new(None, ws.clone(), ws.clone());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            ys_tool::Tool::call(
                bash.as_ref(),
                serde_json::json!({ "command": format!("echo x > '{}'", outside.display()) }),
                ctx,
            ),
        )
        .await
        .expect("沙箱内命令不得挂起")
        .expect("沙箱拒绝走结果，不是 ToolError");
        assert!(
            result.content.contains("沙箱拒绝："),
            "父表的 bash 必须挂上执行器（否则直通、静默写出 workspace）；实际：{}",
            result.content
        );

        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// **回归**：父表 `bash` 在 `rw` 档下必须能沿目录树 `link`/`rename`（需 `Refer`）。
    ///
    /// 缺 `Refer` 时内核回 EXDEV（“无效的跨设备链接”），直接后果是 `cargo build`
    /// （写临时目录 → rename 到位）在 agent 的 bash 里跑不起来。
    /// 用 `ln` 而不用 `mv`：`mv` 遇 EXDEV 会回退成复制+删原件而报成功（假绿）。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn parent_bash_can_link_across_dirs_under_sandbox() {
        let base = unique_dir("rw_refer");
        let ws = unique_dir("rw_refer_ws");
        let from = ws.join("from");
        let to = ws.join("to");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let (exec, _hint) = ys_tools_basic::Exec::detect(&ws, Some("rw"));
        // 嵌套沙箱（外层已套沙箱）时 apply 被拒 ⇒ 跳过；否则 mac 上缺沙箱即硬失败。
        let usable = ys_tools_basic::sandbox_applicable();
        if !usable || exec.sandbox().is_none() {
            if usable && cfg!(target_os = "macos") {
                panic!("macOS 必须能构造沙箱（/usr/bin/sandbox-exec 缺失？）");
            }
            let _ = std::fs::remove_dir_all(&base);
            let _ = std::fs::remove_dir_all(&ws);
            return;
        }
        let (base_tools, _hint, _exec2) = crate::toolset::build_tools_with(
            &ws,
            WebConfig::offline(FetchedDir::Temp(base.join("fetched"))),
            crate::toolset::ToolOpts {
                sandbox: Some("rw"),
                ..crate::toolset::ToolOpts::default()
            },
        );
        let f = factory(&base);
        let mut tools = f.append_parent_tools(&ws, base_tools, &exec, false, None, None);
        let bash = tools
            .iter_mut()
            .find(|t| t.spec().name == "bash")
            .expect("父表里应有 bash");
        let command = format!(
            "echo x > '{from}/f' && ln '{from}/f' '{to}/f' && echo LINKED",
            from = from.display(),
            to = to.display()
        );
        let ctx = ys_tool::ToolContext::new(None, ws.clone(), ws.clone());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            ys_tool::Tool::call(
                bash.as_ref(),
                serde_json::json!({ "command": command }),
                ctx,
            ),
        )
        .await
        .expect("沙箱内命令不得挂起")
        .expect("跳目录硬链接走结果，不是 ToolError");
        assert!(
            result.content.contains("LINKED"),
            "rw 档的父表 bash 必须放行跨目录 link（缺 Refer ⇒ EXDEV）；实际：{}",
            result.content
        );
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// **N4**：同一 `(workspace, 策略)` 的折表与装配共用同一份 `Probe`（缓存只填一项）。
    #[test]
    fn cached_probe_is_shared_and_deterministic() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("shared_probe");
        let f = factory(&base);
        let opts = f.probe_opts(None, None, None);
        let _first = f.probe_for(&base, &opts);
        let _second = f.probe_for(&base, &opts);
        assert_eq!(f.probe_cache.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// **M3（写根不变）**：换个工作区不新增缓存项 —— 键里没有工作区 ⇒ `/cd` 不会重探、也不会重造沙箱。
    #[test]
    fn probe_cache_does_not_grow_across_workspaces() {
        let _guard = crate::test_env::env_lock();
        let a = unique_dir("probe_ws_a");
        let b = unique_dir("probe_ws_b");
        let f = factory(&a);
        let opts = f.probe_opts(None, None, None);
        let _ = f.probe_for(&a, &opts);
        let _ = f.probe_for(&b, &opts);
        assert_eq!(
            f.probe_cache.lock().unwrap().len(),
            1,
            "换工作区不得新增探测缓存项（键里没有工作区）"
        );
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    /// **M2**：插件折表路径（`build_role_with_plugins`）与同步路径（`build_role`）的两表 JSON 逐字节相同。
    /// 这是「装配表改读插件但不改前缀字节」的直接锚点。
    #[tokio::test]
    async fn plugin_folded_build_role_is_byte_equal_to_sync_path() {
        // 锁只包住探 `PATH` 那两段（`factory` 与 `build_role*`）；插件的 `await` 不读 env，锁得先放。
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("plugin_fold_eq");
        let f = factory(&base);
        let todo = f.todo();
        let memory = f.memory();
        drop(_guard);
        let probe = toolset::probe_env(&base, &toolset::ToolOpts::default());
        let plugins = crate::plugin_assembly::fold_plugin_tools(
            crate::plugin_assembly::PluginInputs {
                workspace: &base,
                probe: &probe,
                result_budget: f.result_budget(),
                backgrounds: None,
                web: f.web(),
                todo: &todo,
                subagent_results: &f.subagent_results(),
                memory: memory.as_ref().map(|m| (m, f.session_slot())),
            },
        )
        .await
        .unwrap();
        let _guard = crate::test_env::env_lock();

        let sync_built = f.build_role(&base, None).unwrap();
        let folded_built = f
            .build_role_with_plugins(&base, None, Some(plugins))
            .unwrap();
        assert_eq!(
            serde_json::to_string(&sync_built.parent_specs).unwrap(),
            serde_json::to_string(&folded_built.parent_specs).unwrap(),
            "父表 JSON 逐字节相同（插件折表不得改前缀字节）"
        );
        assert_eq!(
            serde_json::to_string(&sync_built.child_specs).unwrap(),
            serde_json::to_string(&folded_built.child_specs).unwrap(),
            "子表 JSON 逐字节相同"
        );
        assert_eq!(
            sync_built.limits.fixed_prompt_tokens, folded_built.limits.fixed_prompt_tokens,
            "fixed_prompt_tokens 必须相同"
        );
        assert_eq!(sync_built.hint, folded_built.hint, "降级 hint 必须相同");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// **M1**：`build_role(ws, None)` == `build(ws)`（逐字节：两表 JSON、`fixed_prompt_tokens`、`tool_specs`、`hint`）。
    #[test]
    fn build_role_none_is_byte_equal_to_build() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("role_none");
        let f = factory(&base);
        let a = f.build(&base).unwrap();
        let b = f.build_role(&base, None).unwrap();
        assert_eq!(
            serde_json::to_string(&a.parent_specs).unwrap(),
            serde_json::to_string(&b.parent_specs).unwrap(),
            "父表 JSON 必须逐字节相同"
        );
        assert_eq!(
            serde_json::to_string(&a.child_specs).unwrap(),
            serde_json::to_string(&b.child_specs).unwrap(),
            "子表 JSON 必须逐字节相同"
        );
        assert_eq!(
            a.limits.fixed_prompt_tokens, b.limits.fixed_prompt_tokens,
            "fixed_prompt_tokens 必须相同"
        );
        assert_eq!(a.hint, b.hint, "降级 hint 必须相同");
        assert_eq!(a.tool_specs, b.tool_specs, "工具元数据必须相同");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// **M5 / M3**：每个角色父表 JSON 以自己的子表 JSON（去末尾 `]`）为前缀；子表永无追加段。
    #[test]
    fn role_parent_table_keeps_its_own_child_table_as_byte_prefix() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("role_prefix");
        let roles = vec![
            role_def("reviewer", Some(vec!["read", "grep", "ls"])),
            role_def("scout", None),
        ];
        let f = factory_with_roles(&base, roles.clone());
        for def in &roles {
            let built = f.build_role(&base, Some(def)).unwrap();
            let parent_json = serde_json::to_string(&built.parent_specs).unwrap();
            let child_json = serde_json::to_string(&built.child_specs).unwrap();
            assert!(
                parent_json.starts_with(&child_json[..child_json.len() - 1]),
                "角色 {} 的父表必须以自己的子表为前缀",
                def.name
            );
            for appended in toolset::APPENDED_TOOL_NAMES {
                assert!(
                    !built.child_specs.iter().any(|s| s.name == *appended),
                    "角色 {} 的子表不得含追加段 `{appended}`",
                    def.name
                );
            }
            // 追加段仍恒在父表尾（过滤只作用于基础表）。
            assert!(
                built
                    .parent_specs
                    .iter()
                    .any(|s| s.name == "subagent_async"),
                "角色 {} 的父表必须含追加段",
                def.name
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 内置 `plan`：父表 = 基础 9 元 + `bash_bg`/`subagent_*`/`todo`，
    /// 无 `write`/`edit`/`remember`；派出的子表继承父允许集 ⇒ 同样无写工具。`Exec` 为 `ro`。
    #[test]
    fn builtin_plan_parent_table_is_readonly_and_dispatches_readonly_children() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("plan_table");
        let def = crate::roles::builtin("plan").expect("内置 plan 应存在");
        let f = factory(&base);
        let built = f.build_role(&base, Some(&def)).unwrap();

        let names: Vec<&str> = built.parent_specs.iter().map(|s| s.name.as_str()).collect();
        for gone in ["write", "edit", "remember"] {
            assert!(
                !names.contains(&gone),
                "plan 父表不得含 `{gone}`：{names:?}"
            );
        }
        for present in ["subagent_async", "subagent_list", "subagent_send"] {
            assert!(
                names.contains(&present),
                "plan 父表应可派发子 agent（仍无写工具）：缺 `{present}`：{names:?}"
            );
        }
        assert!(names.contains(&"todo"), "plan 仍需 todo：{names:?}");
        assert!(
            names.contains(&"bash_bg"),
            "interactive 下 plan 仍需 bash_bg：{names:?}"
        );
        assert!(names.contains(&"read") && names.contains(&"bash"));

        let parent_json = serde_json::to_string(&built.parent_specs).unwrap();
        let child_json = serde_json::to_string(&built.child_specs).unwrap();
        assert!(
            parent_json.starts_with(&child_json[..child_json.len() - 1]),
            "plan 父表仍须以自己的子表为前缀"
        );

        // 有 sandbox feature 且本平台有沙箱后端（Windows 没有）：必须拿到 ro 沙箱。
        #[cfg(feature = "sandbox")]
        if ys_tools_basic::sandbox_applicable() {
            assert!(built.exec.has_sandbox(), "plan 必须拿到 ro 沙箱");
        }

        // 派出去的子 agent 继承父允许集（`parent_allow`），故不能在父表层面放写工具。
        assert_eq!(
            built.subagent.parent_allow_for_test().as_deref(),
            def.tools.as_deref(),
            "plan 父允许集必须传给派发器 ⇒ 子 agent 也无写工具"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `plan` 的 `ro` 压过 `--no-sandbox`（`sandbox_override = Some("off")`）：用户显式关沙箱也不让 plan 失去只读。
    #[test]
    fn plan_override_beats_no_sandbox() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("plan_off");
        let def = crate::roles::builtin("plan").expect("内置 plan 应存在");
        let f = factory(&base).with_sandbox_override(Some("off".to_string()));
        let built = f.build_role(&base, Some(&def)).unwrap();
        #[cfg(feature = "sandbox")]
        if ys_tools_basic::sandbox_applicable() {
            assert!(
                built.exec.has_sandbox(),
                "plan 的 ro 必须压过 --no-sandbox ⇒ 仍应有沙箱"
            );
        }
        // 其余角色遵守 `--no-sandbox`（off 照旧生效）。
        let general = f.build_role(&base, None).unwrap();
        assert!(
            !general.exec.has_sandbox(),
            "general 必须遵守 off（其他 agent 符合 --no-sandbox）"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 运行期改沙箱覆盖（`/sandbox off|on` 的底层）：`off` ⇒ 无沙箱，`on` ⇒ 回到配置档位（这里是默认 `rw`）。
    #[test]
    fn runtime_sandbox_override_toggles_exec() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("runtime_sandbox_override");
        let f = factory(&base);
        #[cfg(feature = "sandbox")]
        assert!(f.build_role(&base, None).unwrap().exec.has_sandbox());

        f.set_sandbox_override(Some("off".to_string()));
        let off = f.build_role(&base, None).unwrap();
        assert!(!off.exec.has_sandbox(), "运行期 off ⇒ 无沙箱");
        assert_eq!(f.sandbox_override().as_deref(), Some("off"));

        f.set_sandbox_override(None);
        let on = f.build_role(&base, None).unwrap();
        #[cfg(feature = "sandbox")]
        assert!(on.exec.has_sandbox(), "恢复配置档位 ⇒ 又有沙箱");
        let _ = &on;
        assert_eq!(f.sandbox_override(), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `plan` 拿到沙箱时，`<role>` 正文必须声称「只读沙箱」—— 钉住 `readonly_builtin ⇒ ro` 这条耦合
    /// （`has_sandbox()` 只判「有沙箱」，`rw` 也会让它为真；若哪天 `ro` 被覆写，这条断言会红）。
    #[test]
    fn plan_prompt_claims_only_readonly_sandbox() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("plan_prompt_ro");
        let def = crate::roles::builtin("plan").expect("内置 plan 应存在");
        let built = factory(&base).build_role(&base, Some(&def)).unwrap();
        if !built.exec.has_sandbox() {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let prompt = built.agent.system_prompt().unwrap_or("");
        assert!(
            prompt.contains("只读沙箱"),
            "plan 拿到沙箱时正文必须声称只读：{prompt}"
        );
        assert!(
            !prompt.contains("没有开启沙箱"),
            "plan 拿到沙箱时不得走无沙箱文案：{prompt}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `plan` 的提示正文按真实沙箱状态写：有沙箱说 ro，无沙箱说「bash 可写、不要写」。
    #[test]
    fn plan_prompt_body_tracks_sandbox_state() {
        let def = crate::roles::builtin("plan").expect("内置 plan 应存在");
        let on = crate::roles::prompt_body(&def, true);
        let off = crate::roles::prompt_body(&def, false);
        assert!(on.contains("只读沙箱"), "{on}");
        assert!(!on.contains("没有开启沙箱"), "{on}");
        assert!(off.contains("本会话没有开启沙箱"), "{off}");
        assert!(!off.contains("只读沙箱"), "{off}");
        assert!(!off.contains("写操作被拒"), "无沙箱文案不得提 denied write");
        // 非只读角色：正文原样（不加沙箱句）。
        let reviewer = role_def("reviewer", Some(vec!["read"]));
        assert_eq!(crate::roles::prompt_body(&reviewer, true), reviewer.prompt);
        assert_eq!(crate::roles::prompt_body(&reviewer, false), reviewer.prompt);
    }

    /// **§5**：角色的 `fixed_prompt_tokens` 与 general 不同值（提示多了 `<role>` + 工具表不同）。
    #[test]
    fn role_has_its_own_fixed_prompt_tokens() {
        let _guard = crate::test_env::env_lock();
        let base = unique_dir("role_fixed");
        let def = role_def("reviewer", Some(vec!["read", "grep", "ls"]));
        let f = factory_with_roles(&base, vec![def.clone()]);
        let general = f.build_role(&base, None).unwrap();
        let role = f.build_role(&base, Some(&def)).unwrap();
        assert_ne!(
            general.limits.fixed_prompt_tokens, role.limits.fixed_prompt_tokens,
            "角色固定开销必须与 general 不同"
        );
        // 有角色而当前是 general ⇒ 提示多 <available_agents>（只变 fixed_prompt_tokens）。
        let plain = factory(&base).build_role(&base, None).unwrap();
        assert_ne!(
            plain.limits.fixed_prompt_tokens, general.limits.fixed_prompt_tokens,
            "有自定义角色时 general 的提示应多 <available_agents>"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `build(workspace)` 重算记忆作用域（`/resume` 换工作区的支撑，设计 §4.3）。
    #[test]
    fn build_rescopes_memory_to_the_new_workspace() {
        use crate::test_env::{EnvRestore, env_lock};
        let _guard = env_lock();
        let home = unique_dir("memory_home");
        let _env = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        // SAFETY: 调用方持有 env_lock，独占这两个 key 的修改与恢复。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }

        let a = unique_dir("memory_a");
        let b = unique_dir("memory_b");
        for (dir, text) in [(&a, "属于 A 的事实"), (&b, "属于 B 的事实")] {
            let layer = dir.join(".yushan").join("memory");
            std::fs::create_dir_all(&layer).unwrap();
            std::fs::write(layer.join("MEMORY.md"), format!("- {text} (same)\n")).unwrap();
        }

        // 启动期以 A 为作用域（`build` 里 `reopen` 生效）。
        let boot = unique_dir("memory_boot");
        let store = ys_tools_memory::MemoryStore::open(&[
            boot.join(".yushan").join("memory"),
            home.join(".yushan").join("memory"),
        ]);
        let f = AgentFactory::new(
            WebConfig::offline(FetchedDir::Temp(boot.join("fetched"))),
            crate::skills::catalogue(Vec::new(), crate::skills::Budget::default()),
            RunLimits::default(),
            Duration::from_secs(30),
            Arc::new(SubagentsDir::at(boot.join("subagents"), false)),
            ys_tools_todo::TodoStore::open(None),
            Some(store.clone()),
            Arc::new(Vec::new()),
            32,
        );

        f.build(&a).unwrap();
        assert!(
            store.index_block().contains("属于 A 的事实"),
            "build(A) 后应读 A：{}",
            store.index_block()
        );

        f.build(&b).unwrap();
        let block = store.index_block();
        assert!(
            block.contains("属于 B 的事实"),
            "build(B) 后应读 B：{block}"
        );
        assert!(!block.contains("属于 A 的事实"), "A 必须消失：{block}");

        for dir in [&home, &a, &b, &boot] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
