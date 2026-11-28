//! Agent 装配工厂 —— 启动路径与会话内**换工作区**（`/resume`）共用同一份装配逻辑。
//!
//! # 为什么需要工厂
//!
//! 工作区在**运行期可变**：会话内 `/resume` 到另一条记录了别的工作树的会话时，当前
//! agent 必须按新工作区重建。一次重建要**同时**换掉三处派生自工作区的量：
//!
//! 1. **工具表** —— 每个工具在构造期捕获工作区（`ReadTool::new(ws)` 等，见
//!    `adapters/tools-basic`）；
//! 2. **`AgentBuilder::working_dir`** —— 相对路径的解析根；
//! 3. **系统提示词** —— `Current working directory: …` 与项目上下文
//!    （`<project_context>` 的 `AGENTS.md` / `YUSHAN.md`）。
//!
//! 三者必须一起换，否则会话处于不一致状态（工具写到旧树、提示词谎报 cwd）。启动路径
//! 与运行期重建若各写一份装配序列，必然漂移；本模块是那份序列的**唯一**出处。
//!
//! # 不变量：工厂无副作用
//!
//! [`sweep_fetched`](crate::sweep_fetched)（抓取落盘清理）与
//! [`SubagentsDir::sweep_old`](crate::subagent::SubagentsDir::sweep_old)（子产物清理）
//! 是**启动期一次性**动作，由 `main` 显式调用，**不在**本工厂里 —— 否则每次 `/resume`
//! 重建都会重跑清理（设计 §1.1 硬约束：装配本身无副作用）。
//!
//! # 不变量：工作区无关的量只进一次
//!
//! [`WebConfig`] / [`RunLimits`] / skill [`Catalogue`] / [`SubagentsDir`] / 子预算这些
//! **与工作区无关**的量在 [`AgentFactory::new`] 时冻结；[`AgentFactory::build`] 只把
//! **工作区**作为每次变化的入参。这与工具顺序、提示词工具清单、子表的「同一份真值」
//! 要求一致（见 `toolset` 模块头）。
//!
//! 后台命令上下文（[`BackgroundContext`]：进程级注册表 + 会话槽）同属**工作区无关**
//! 的量 ⇒ 经 [`AgentFactory::with_backgrounds`] 注入一次，随工厂冻结。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ys_component::RunLimits;
use ys_runtime::{Agent, BuildError};
use ys_tool::Tool;
use ys_tools_basic::{BashBgTool, BashTool};
use ys_tools_web::WebConfig;

use crate::prompt;
use crate::skills::Catalogue;
use crate::subagent::{SubagentHandles, SubagentSendTool, SubagentSetup, SubagentsDir};
use crate::wiring::BackgroundContext;
use crate::{fixed_prompt_tokens, toolset};

/// 装配工厂：持有工作区**无关**的不变量，按给定工作区产出 agent + 子派发配置。
pub struct AgentFactory {
    /// web 配置（工具表与子表共用；`Clone` 值，连接池共享）。
    web: WebConfig,
    /// skill 目录（进系统提示词的固定段；工作区无关 —— 扫描根取自启动 cwd，不随切换重扫）。
    catalogue: Catalogue,
    /// 父预算**基值**（`fixed_prompt_tokens` 每次按新提示词重算）。
    limits: RunLimits,
    /// 子 agent 的单回合 wall-clock 预算。
    child_budget: Duration,
    /// 子 agent 产物目录（`Arc` 跨重建共享；清理只在 `main` 启动期做）。
    subagents_dir: Arc<SubagentsDir>,
    /// 后台派发结果的**跨回合**投递表（`Arc` 跨重建共享）。
    ///
    /// 与 `backgrounds` 同理是**进程级**的：工作区切换会重建 agent，但后台跑着的
    /// 子 agent 不会跟着重建 —— 它们完成时写的那份表必须与重建后是同一份。
    subagent_results: Arc<crate::subagent::PendingResults>,
    /// 进程级的「仍在跑」计数（ADR-0055）。与 `subagent_results` 同一理由跨重建共享：
    /// 已在后台跑着的子 agent 的计数必须汇入同一份，否则新回合读到的 `0`
    /// 会让父回合提前收场。
    subagent_live: Arc<crate::subagent::LiveSubagents>,
    /// handle → 子 agent 自己那份边界源（`subagent_send` 的投递目标）。
    ///
    /// 与 `subagent_results` / `subagent_live` 同一理由跨重建共享：`/resume` 会重建
    /// setup，而注册表必须与工具持有的是**同一份**，否则已在跑的子 agent 发不到。
    subagent_handles: Arc<SubagentHandles>,
    /// 后台命令上下文（**进程级**）—— `None` = 本工厂不带后台能力。
    ///
    /// 注册表对象随工厂冻结 ⇒ `/resume` 重建 agent 时仍是**同一份**；
    /// 会话 id 在**共享槽**里（运行时读）⇒ 换会话不必重建工具表。
    backgrounds: Option<BackgroundContext>,
    /// todo 清单的唯一真值（**进程级**，与 `backgrounds` 同一理由跨重建共享）。
    ///
    /// `todo` 工具持的就是这份 `Arc` ⇒ `/new` 的 retarget 换的是**内部路径**，
    /// 工具不需要重建。
    todo: Arc<ys_tools_todo::TodoStore>,
    /// 跨会话记忆真值（**进程级**，与 `todo` 同一理由跨重建共享）。`None` ⇒ 开关关，
    /// 父表不加 `remember`（工具面回到 15 元）。
    memory: Option<Arc<ys_tools_memory::MemoryStore>>,
    /// 当前会话 id 的共享槽 —— 后台工具与 `remember` 共读同一份。
    session: ys_tool::SessionSlot,
}

/// [`AgentFactory::build`] 的产物。
///
/// 把「agent 本身」与「退出后仍需的东西」分开装：`agent` 交给运行时；`subagent` 交给
/// `app_loop`（每回合造 runner）；`limits` / `hint` 供启动期提示用。
pub struct BuiltAgent {
    pub agent: Agent,
    pub subagent: SubagentSetup,
    /// 已填入 `fixed_prompt_tokens` 的最终预算（供 `fixed_cost_note` 判定）。
    pub limits: RunLimits,
    /// 工具表装配的降级提示（`rg`/`fd` 缺失等）—— **仅在启动期**消费。
    pub hint: Option<String>,
    /// `debug` 的 `run_start` 用：工具名 + JSON spec 字节数（顺序即注册顺序）。
    ///
    /// 与提示词工具清单同源 —— 注册顺序、提示词顺序、这里的元数据三者不可能漂移。
    pub tool_specs: Vec<(String, usize)>,
    /// 真实**父表**的 spec（装配产物）—— assembly 级断言用。
    ///
    /// 父表 = 基础 11 元 + `bash_bg` + `subagent_async` + `subagent_send` + `todo`（后四者追加末位）。
    #[cfg(test)]
    pub parent_specs: Vec<ys_tool::ToolSpec>,
    /// 真实**子表**的 spec（装配产物）—— assembly 级断言用。
    ///
    /// 子表 = 基础 11 元（**无后台能力、无清单**）。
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
    ) -> Self {
        Self {
            web,
            catalogue,
            limits,
            child_budget,
            subagents_dir,
            subagent_results: Arc::new(crate::subagent::PendingResults::default()),
            subagent_live: Arc::new(crate::subagent::LiveSubagents::default()),
            subagent_handles: Arc::new(SubagentHandles::default()),
            backgrounds: None,
            todo,
            memory,
            session: ys_tool::SessionSlot::new(""),
        }
    }

    /// 记忆真值（`app_loop` 的回合边界注入读它；开关关时 `None` ⇒ 注入判据自然为假）。
    pub fn memory(&self) -> Option<Arc<ys_tools_memory::MemoryStore>> {
        self.memory.clone()
    }

    /// 注入后台命令上下文（**进程级**）—— 随工厂冻结。
    ///
    /// `/resume` 重建 agent 时走的是**同一个工厂** ⇒ 注册表对象是**同一份**
    /// （后台命令跨工作区切换仍然可查）；会话 id 住在共享槽里 ⇒ 换会话不必重建工具表。
    ///
    /// 未注入时工厂**不带**后台能力（父表少两元）—— 测试装配走这条。
    pub fn with_backgrounds(mut self, backgrounds: BackgroundContext) -> Self {
        // 会话槽**借用后台上下文那一份**：`/new` / `/resume` 的同步只发生在那份上，
        // 各持一份会让 `remember` 的 `source` 在换会话后永久停在初值。
        self.session = backgrounds.session().clone();
        self.backgrounds = Some(backgrounds);
        self
    }

    /// 同步口：`-p` / `--json` 不挂后台上下文（推迟到后台的命令无人回收），
    /// 但 `remember` 仍需正确的 `source` ⇒ 这两个入口直接写同一份槽。
    pub fn sync_session(&self, session: impl Into<String>) {
        self.session.set(session);
    }

    /// 清单真值的只读句柄（`Arc` 克隆）—— 入口在会话路径确定后调 [`TodoStore::retarget`]。
    ///
    /// 新会话的路径在 `Wiring` 建好之后才知道（惰性落盘），而工厂在那之前就装配了，
    /// 所以初始 retarget 不能发生在 [`new`](Self::new) 里。
    pub fn todo(&self) -> Arc<ys_tools_todo::TodoStore> {
        self.todo.clone()
    }

    /// 按 `workspace` 装配（工具表 / working_dir / system prompt 三者同源）。
    ///
    /// 顺序照设计 §1.2「启动期」：**先探测装工具**（`toolset` 是唯一装配接缝），
    /// **再由工具表派生提示词的工具清单** —— 同一份表，清单顺序 == 注册顺序。
    pub fn build(&self, workspace: &Path) -> Result<BuiltAgent, BuildError> {
        // **作用域随 `build(workspace)` 重算**（设计 §4.3）：会话内 `/resume` 换工作区后，
        // 记忆必须跟着换读那一份 `MEMORY.md`，否则会读写启动目录的旧作用域。
        if let Some(memory) = &self.memory {
            memory.reopen(&crate::config::Config::memory_roots(workspace));
        }

        // 子 agent 的工具表 = 基础 11 元表（**去掉派发工具**）—— 结构上不可能递归。
        let (base_tools, hint) = toolset::build_tools(workspace, self.web.clone());
        let child_specs: Vec<_> = base_tools.iter().map(|t| t.spec()).collect();
        let child_prompt = prompt::build_system_prompt(workspace, &child_specs, &self.catalogue);

        // 探索模式从同一张子表里按名字去掉写工具（10 元 ⇒ 8 元）
        // —— 装配逻辑只有一份，模式只是过滤器；提示词单独构建（只读角色 + `path:line` 输出契约）。
        //
        // **新增工具默认进 explore 表**：下面是「排除集之外全进」的补集推导，故否决某个
        // 工具的只读准入时，必须把它**显式**写进排除集（`write` / `edit` 即此），而不是
        // 依赖「记得别让它进来」。加工具时顺手判一条：它只读输入、不写 workspace 吗？
        //
        // `ocr` 注册进 `base_tools` 后**有意留在这里**，不加进排除集：只读输入 + 内容
        // 哈希幂等落盘到临时目录（不碰 workspace）+ 子 agent 自带 8 轮 / 300s 硬预算，
        // 三条合起来正好落在 explore 的既有权限边界内。承重理由是 explore 的典型任务
        // 就是「这张截图里的错误是什么」—— 禁掉它，子 agent 只能答「我只能告诉你有个
        // png」，或改道 `bash` 绕过工具级禁令（后者一条也拦不住）。
        let explore_specs: Vec<_> = child_specs
            .iter()
            .filter(|spec| !matches!(spec.name.as_str(), "write" | "edit"))
            .cloned()
            .collect();
        let explore_prompt =
            prompt::build_explore_prompt(workspace, &explore_specs, &self.catalogue);

        // 子预算与主 agent 同源，但 `fixed_prompt_tokens` 必须填**探索子表**的值 ——
        // 两种模式共用同一份预算，取更紧的那份（只读表）作为固定开销基线。
        let mut child_limits = self.limits.clone();
        child_limits.fixed_prompt_tokens = fixed_prompt_tokens(&explore_prompt, &explore_specs);
        let subagent = SubagentSetup::shared(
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
        .with_handles(self.subagent_handles.clone());

        // 父表 = 基础 11 元 + `bash_bg` + 派发工具 + `todo` **追加末位**
        // （子 tools JSON 仍是父的字节前缀 ⇒ 命中缓存）。
        //
        // **插入位置是契约**：追加段只能长在子表之后（`bash_bg` 先、派发工具后） ⇒
        // 父表的前 10 项逐字节等于子表 ⇒ 父 JSON 仍以子 JSON 去末尾 `]` 开头。
        //
        // 后台命令的结果由注册表的清扫路径**主动投递**（`Boundary::Deferred`）——
        // 模型不需要轮询工具，故父表里没有 `bash_poll`。
        let mut tools: Vec<Box<dyn Tool>> = base_tools;
        if let Some(context) = &self.backgrounds {
            // **父表的 `bash` 换上挂了后台能力的版本**：超时不杀进程组，改为过继给
            // 注册表，结果由完成通知送达。位置不能动 —— 它仍在第 4 位，否则父表
            // 的前 10 项就不再逐字节等于子表（缓存前缀契约）。
            if let Some(bash) = tools.iter_mut().find(|t| t.spec().name == "bash") {
                *bash = Box::new(
                    BashTool::new(workspace.to_path_buf())
                        .with_backgrounds(context.tasks().clone(), context.session().clone()),
                );
            }
            tools.push(Box::new(BashBgTool::new(
                context.tasks().clone(),
                workspace.to_path_buf(),
                context.session().clone(),
            )));
        }
        // **追加顺序是契约**：`subagent_async` 必须排在 `bash_bg` **之后**，且追加段只能往后长 ——
        // 子表（= 基础 11 元）仍是父表 JSON 的**字节前缀**（`toolset.rs` 的
        // `prefix_fingerprint_is_anchored_and_stable` 钉住这条）。
        tools.push(Box::new(crate::subagent::SubagentAsyncTool::new()));
        tools.push(Box::new(SubagentSendTool::new()));
        // **`todo` 在父表追加段末位**。它只能在这里，不能进 `build_tools()` 的 11 元基础表：
        // 子表 = 基础表 ⇒ `todo` 进了基础表就同时打破两件事 —— (i) 子表不再是父表的字节前缀
        // （缓存前缀契约失效）；(ii) 子 agent 与父 agent 并发写同一份清单（lost update）。
        // 位置本身不影响前缀：追加段里怎么排都不动子表那 11 项。
        tools.push(ys_tools_todo::todo_tool(self.todo.clone()));
        // **`remember` 在父表追加段末位**（`todo` 之后）。它不能进 `build_tools()` 的 11 元
        // 基础表：子表 = 基础表 ⇒ `remember` 进了基础表就打破前缀契约（子表不再是父表 JSON
        // 的字节前缀）。
        if let Some(memory) = &self.memory {
            tools.push(ys_tools_memory::remember_tool(
                memory.clone(),
                self.session.clone(),
            ));
        }
        let specs: Vec<_> = tools.iter().map(|t| t.spec()).collect();
        // `run_start` 的工具元数据：名字 + spec 的 JSON 字节数（不记内容）。
        let tool_specs: Vec<(String, usize)> = specs
            .iter()
            .map(|spec| {
                (
                    spec.name.clone(),
                    serde_json::to_string(spec)
                        .map(|json| json.len())
                        .unwrap_or(0),
                )
            })
            .collect();
        let system_prompt = prompt::build_system_prompt(workspace, &specs, &self.catalogue);

        // **压缩耦合修正**（设计 §选择理由 E）：量一次每轮固定开销交给 `BasicLoop`。
        let mut limits = self.limits.clone();
        limits.fixed_prompt_tokens = fixed_prompt_tokens(&system_prompt, &specs);

        let agent = crate::build_agent(
            system_prompt,
            workspace.to_path_buf(),
            tools,
            limits.clone(),
        )?;
        Ok(BuiltAgent {
            agent,
            subagent,
            limits,
            hint,
            tool_specs,
            #[cfg(test)]
            parent_specs: specs,
            #[cfg(test)]
            child_specs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use ys_tools_basic::{BackgroundTasks, BgLimits, SessionSlot};
    use ys_tools_web::FetchedDir;

    use crate::subagent::SubagentsDir;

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

    /// 生产同形的工厂 —— **带**后台命令上下文（注册表 + 会话槽）。
    ///
    /// 注册表落在临时目录里（**绝不**碰真实的 `YUSHAN_BG_DIR`）。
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
        )
        .with_backgrounds(backgrounds)
    }

    /// 同一工厂、两个工作区：工具表恒 13 元（10 基础 + bg×2 + `subagent_async` + `subagent_send`），而 system prompt 的
    /// `Current working directory` **跟着工作区变** —— 这是「三者一起换」中提示词那一处
    /// 的可观测证据。
    ///
    /// 观测手段是 `limits.fixed_prompt_tokens`：它是 system prompt + 工具表 spec 的估算
    /// token 数。两个工作区的目录名**长度不同**（`a` vs `a-longer-name`）⇒ 提示词里
    /// `Current working directory: …` 那一行长度不同 ⇒ 估算值不同。
    ///
    /// 变异：把 `build` 里的 `build_system_prompt(workspace, …)` 换成常量 cwd（或漏传
    /// 工作区）⇒ 两条提示词的 cwd 行**逐字相同** ⇒ 估算值相等 ⇒ 第一条 `assert_ne!` 变红。
    #[test]
    fn build_tracks_workspace_in_prompt_fixed_cost() {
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
                "subagent_send".to_string(),
                "todo".to_string(),
            ])
            .collect();
        assert_eq!(
            built_short.agent.tool_names(),
            expected,
            "父表应为 11 基础 + bash_bg + subagent_async + subagent_send + todo\
             （后四者追加在末位）"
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

    /// **assembly 级断言** —— 真实父表 13 元 / 子表 10 元；父表 JSON 以子表 JSON
    /// 去末尾 `]` 开头；派发工具族收尾。
    ///
    /// **为什么必须是 assembly 级**：`toolset` 里那条 10 元顺序用例**自拼父表**
    /// （自己在子表后面追加 `subagent_async`）⇒ 往父表里插新工具后它照样全绿，
    /// 却已经不再描述真实父表。本用例断言的是**装配产物本身**（`build` 的真实输出），
    /// 不是另拼一份。
    ///
    /// 变异：把派发工具插到 `bash_bg` **之前** ⇒ 本用例的追加段断言与
    /// `real_parent_table_ends_with_the_subagent_tool` 的末位断言**同时**变红。
    #[test]
    fn real_parent_table_keeps_the_child_table_as_its_byte_prefix() {
        let base = unique_dir("parent_prefix");
        let f = factory(&base);
        let built = f.build(&base).unwrap();

        // ① 真实父表 15 元、子表 11 元（子 agent 天然没有后台能力与 todo）。
        let parent_names: Vec<&str> = built
            .parent_specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(parent_names.len(), 15, "真实父表应为 15 元");
        assert_eq!(built.child_specs.len(), 11, "真实子表应为 11 元");
        assert_eq!(
            built.agent.tool_names().len(),
            15,
            "注册进 agent 的父表应为 15 元"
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

        // 追加段（子表之后的那几项）必须是 `bash_bg` + `subagent_async` + `subagent_send`
        // + `todo` —— 顺序即契约：后台工具排在派发工具**之前**，`todo` 收尾
        // （新增项只能往后加，否则已缓存的父前缀提前断掉）。
        let appended = &parent_json[child_json.len() - 1..];
        let tail: Vec<ys_tool::ToolSpec> = built.parent_specs[built.child_specs.len()..].to_vec();
        assert_eq!(
            tail.iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<&str>>(),
            vec!["bash_bg", "subagent_async", "subagent_send", "todo"],
            "父表的追加段必须是 bash_bg + subagent_async + subagent_send + todo（顺序即契约）"
        );
        let tail_json = serde_json::to_string(&tail).unwrap();
        assert_eq!(
            appended,
            format!(",{}", &tail_json[1..]),
            "父表 JSON 的追加段必须逐字节等于 bash_bg + 派发工具 + 发消息工具 + todo 的序列化"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// **assembly 级断言（末位）** —— 追加段收尾。
    ///
    /// 子表（基础 11 元）是父表的**前缀**；追加段里 `bash_bg` 在前，`subagent_async` /
    /// `subagent_send` / `todo` 收尾。
    ///
    /// 变异：把 `todo` 挤进基础表（或插到追加段中间）⇒ 子表不再是父表字节前缀，
    /// 且子 agent 会拿到清单工具。
    #[test]
    fn real_parent_table_ends_with_the_subagent_tools() {
        let base = unique_dir("parent_last");
        let f = factory(&base);
        let built = f.build(&base).unwrap();

        let parent_names: Vec<&str> = built
            .parent_specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        // **清单工具在末位**（`subagent_send` 在其前）：子表（基础 11 元）仍是父表
        // JSON 的字节前缀。末位一旦换人，已缓存的父前缀就提前断掉。
        assert_eq!(
            &parent_names[parent_names.len() - 3..],
            &["subagent_async", "subagent_send", "todo"],
            "追加段必须是 subagent_async / subagent_send / todo"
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

    /// **开关开 ⇒ 父表 16 元，`remember` 在末位，子表仍是父表字节前缀。**
    ///
    /// 变异：把 `remember` 挪进 `build_tools()` 的 11 元基础表 ⇒ 子表不再是父表前缀、
    /// 且子 agent 拿到记忆工具（两者都在本用例的断言范围内）。
    /// 变异：把 `remember` 插到 `todo` **之前** ⇒ 末位断言变红（前缀仍绿，追加段内
    /// 相对顺序不影响子表那 11 项）。
    #[test]
    fn real_parent_table_appends_remember_when_memory_is_enabled() {
        let base = unique_dir("parent_memory");
        let f = factory_with_memory(&base);
        let built = f.build(&base).unwrap();

        let parent_names: Vec<&str> = built
            .parent_specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(parent_names.len(), 16, "开关开时父表应为 16 元");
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
