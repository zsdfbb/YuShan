//! 工具装配的唯一接缝：启动期探测一次后端 → 折平插件声明成有序工具表 → 产出降级提示（本模块不 print，与 `capabilities.rs` 同规）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ys_tool::{Tool, ToolPlugin, WorktreeResolver, sort_plugins};
use ys_tools_basic::exec::SearchBackends;
use ys_tools_basic::plugin::{BasicPluginInputs, basic_tool_plugins};
use ys_tools_basic::{Exec, ocr};
use ys_tools_web::{FetchedDir, WebConfig};

/// 装配顺序的派生量；测试必须用独立的 `EXPECTED_ORDER_FOR_TESTS` 而非本函数，两份真值才能交叉校验。
#[cfg_attr(not(test), allow(dead_code))]
pub fn builtin_order(workspace: &Path, web: WebConfig) -> Vec<String> {
    let plugins = sort_plugins(builtin_plugins(workspace, web))
        .expect("内置 11 条声明必须通过 sort_plugins 的三条声明期校验");
    plugins
        .iter()
        .flat_map(|plugin| plugin.tools.iter().map(|tool| tool.spec().name))
        .collect()
}

/// 内置工具面的唯一声明：11 条、每条一个工具，`order` 是编译期常量且互不相同 —— 它决定工具序与 prompt 缓存前缀，故网侧工具恒注册、降级只在调用期发生，且本函数不得清理落盘目录。
#[cfg_attr(not(test), allow(dead_code))]
pub fn builtin_plugins(workspace: &Path, web: WebConfig) -> Vec<ToolPlugin> {
    builtin_plugins_from(
        workspace,
        web,
        SearchBackends::detect(),
        &Exec::unsandboxed(),
        ys_tool::READ_RESULT_BUDGET_BYTES,
    )
}

/// [`builtin_plugins`] 本体：探测量与预算由调用方传入，网侧两条走同源生产者。
fn builtin_plugins_from(
    workspace: &Path,
    web: WebConfig,
    backends: SearchBackends,
    exec: &Exec,
    result_budget: usize,
) -> Vec<ToolPlugin> {
    builtin_plugins_with_web(
        workspace,
        backends,
        exec,
        ocr::engine::OcrEngine::detect(),
        result_budget,
        ys_tools_web::web_tool_plugins(&web),
    )
}

/// 同上，但网侧声明由调用方提供（装配期插件折表用；同步路径用上面的生产者）；`ocr` 引擎由探测结果传入（不重扫 `PATH`）。
fn builtin_plugins_with_web(
    workspace: &Path,
    backends: SearchBackends,
    exec: &Exec,
    ocr_engine: ocr::engine::OcrEngine,
    result_budget: usize,
    web_plugins: Vec<ToolPlugin>,
) -> Vec<ToolPlugin> {
    basic_tool_plugins(BasicPluginInputs {
        workspace,
        backends,
        exec,
        ocr: ocr_engine,
        result_budget,
        backgrounds: None,
        worktrees: None,
        fs_runner: fs_runner(exec, workspace),
    })
    .into_iter()
    .chain(web_plugins)
    .map(with_prompt_declaration)
    .collect()
}

/// 把 [`crate::tool_prompts`] 里该工具的 snippet 与 guideline 挂到插件上；没有对应条目时插件照旧（清单退化为 `Custom tool`）。
fn with_prompt_declaration(plugin: ToolPlugin) -> ToolPlugin {
    let declared: Vec<ys_tool::ToolPrompt> = plugin
        .tools
        .iter()
        .filter_map(|tool| crate::tool_prompts::prompt_for(&tool.spec().name).cloned())
        .collect();
    plugin.with_prompts(declared)
}

/// 基础表（11 元）之外父表才追加的工具名清单 —— 角色的允许集不得含它们（否则子表可递归派发）。
pub const APPENDED_TOOL_NAMES: &[&str] = &[
    "bash_bg",
    "subagent_async",
    "subagent_list",
    "subagent_send",
    "subagent_await",
    "todo",
    "remember",
];

/// 内置基础工具的名字表（11 元）—— 角色的 `tools` 校验用它判「存在 / 拼错」；用 [`builtin_order`] 而非测试常量，保证与真实装配同源。
pub(crate) fn builtin_tool_names() -> Vec<String> {
    builtin_order(Path::new("."), web_stub())
}

/// 仅需工具**名**的调用（无 IO 语义）用的占位 `WebConfig`：不读 env、不触碰落盘目录。
fn web_stub() -> WebConfig {
    WebConfig::offline(FetchedDir::Temp(PathBuf::new()))
}

/// 探测一次搜索后端，把插件声明折平成有序工具表；该顺序即注册顺序，决定 `ToolRegistry::specs()` 与系统提示词工具清单。
#[cfg_attr(not(test), allow(dead_code))]
pub fn build_tools(workspace: &Path, web: WebConfig) -> (Vec<Box<dyn Tool>>, Option<String>) {
    let (tools, hint, _exec) = build_tools_with(workspace, web, ToolOpts::default());
    (tools, hint)
}

/// 允许集版本：`allow` 每项按名 retain（**保序子序列**，不排序），`None` = 全给；降级 `hint` 只按过滤后剩下的工具名派生。
#[cfg_attr(not(test), allow(dead_code))]
pub fn build_tools_filtered(
    workspace: &Path,
    web: WebConfig,
    allow: Option<&[String]>,
) -> (Vec<Box<dyn Tool>>, Option<String>) {
    let opts = ToolOpts {
        allow,
        ..ToolOpts::default()
    };
    let (tools, hint, _exec) = build_tools_with(workspace, web, opts);
    (tools, hint)
}

/// 折表时的全部可选输入：未给项各自走默认（允许集全给 / 沙箱读配置 / 默认预算 / 内置凭据清单 / 同步同源生产者）。
#[derive(Default)]
pub struct ToolOpts<'a> {
    /// 允许集：按名 retain 的保序子序列，`None` = 全给。
    pub allow: Option<&'a [String]>,
    /// 配置里的 `sandbox` 键。
    pub sandbox: Option<&'a str>,
    /// 覆盖档位（`--no-sandbox` / `/sandbox off` ⇒ `Some("off")`），优先级最高；owned，故可跨锁取快照。
    pub sandbox_override: Option<String>,
    /// `read` 结果字节预算（来源 `[runtime].result_budget_bytes`）；`None` = [`ys_tool::READ_RESULT_BUDGET_BYTES`]。
    pub budget: Option<usize>,
    /// 沙箱凭据拒绝清单（整份替换）；`None` = [`ys_tools_basic::default_credential_paths`]。
    pub credentials: Option<&'a [String]>,
    /// 装配期插件折出的网侧声明（`None` = 走同步同源生产者）。
    pub plugins: Option<Vec<ToolPlugin>>,
    /// 装配期插件折出的基础 9 条（`None` = 走 `basic_tool_plugins` 同步同源生产者）。
    pub basic_plugins: Option<Vec<ToolPlugin>>,
    /// 已探测的后端 / 执行器（`None` = 现探）：角色切换只需重建工具表，不必重跑 PATH 扫描与沙箱 canary。
    pub probe: Option<&'a Probe>,
}

/// 与角色无关的探测结果：同一 `(workspace, 沙箱策略)` 下反复装配（角色切换）可复用。
#[derive(Clone)]
pub struct Probe {
    pub backends: SearchBackends,
    pub exec: Exec,
    /// 沙箱探测的降级提示（`None` = 正常）。
    pub exec_hint: Option<String>,
    /// OCR 引擎探测（按 `PATH` 扫一次）：随探测一起缓存，不每次重建工具表重扫。
    pub ocr: ys_tools_basic::ocr::engine::OcrEngine,
}

/// 探测一次执行器并折出工具表：返回表、降级提示与执行器（后者供父表追加段复用，故只探测一次）。
pub fn build_tools_with(
    workspace: &Path,
    web: WebConfig,
    opts: ToolOpts<'_>,
) -> (Vec<Box<dyn Tool>>, Option<String>, Exec) {
    let probe = match opts.probe {
        Some(probe) => probe.clone(),
        None => probe_env(workspace, &opts),
    };
    let tools = flatten_tools(
        workspace,
        web.clone(),
        &probe,
        opts.allow,
        opts.budget.unwrap_or(ys_tool::READ_RESULT_BUDGET_BYTES),
        opts.plugins,
        opts.basic_plugins,
    );
    // 沙箱提示只在表里还有会 spawn 的命令类工具时给出。
    let exec_hint = probe
        .exec_hint
        .clone()
        .filter(|_| has_any(&tools, &["bash", "bash_bg", "grep", "find"]));
    let hint = merge_hints(
        probe
            .backends
            .degraded_hint()
            .filter(|_| has_any(&tools, &["grep", "find"])),
        web.degraded_hint()
            .filter(|_| has_any(&tools, &["websearch", "webfetch"])),
        exec_hint,
    );

    (tools, hint, probe.exec)
}

/// 现探一次（不带缓存时用）：`PATH` 扫描 + 执行器 / 沙箱探测。
    pub fn probe_env(workspace: &Path, opts: &ToolOpts<'_>) -> Probe {
        probe_env_with_pool(workspace, opts, None, None)
    }

    /// 同 [`probe_env`]，注入装配期唯一名额池与收尸器。
    pub fn probe_env_with_pool(
        workspace: &Path,
        opts: &ToolOpts<'_>,
        pool: Option<&Arc<ys_tools_basic::process_pool::ProcessPool>>,
        reactor: Option<&Arc<ys_tools_basic::reactor::ExitReactor>>,
    ) -> Probe {
        let credential_paths: Option<Vec<PathBuf>> = opts
            .credentials
            .map(|paths| paths.iter().map(PathBuf::from).collect());
        let (exec, exec_hint) = match (pool, reactor) {
            (Some(pool), reactor) => ys_tools_basic::Exec::detect_with_pool(
                workspace,
                opts.sandbox,
                opts.sandbox_override.as_deref(),
                credential_paths.as_deref(),
                Arc::clone(pool),
                reactor.cloned(),
            ),
            (None, _) => Exec::detect_with_credentials(
                workspace,
                opts.sandbox,
                opts.sandbox_override.as_deref(),
                credential_paths.as_deref(),
            ),
        };
        Probe {
            backends: SearchBackends::detect(),
            exec,
            exec_hint,
            ocr: ys_tools_basic::ocr::engine::OcrEngine::detect(),
        }
    }

/// 宿主侧解析器：落点由传入的 `workspace` 现算（不进 `Probe` 缓存 —— 缓存键里没有工作区，会陈旧）。
pub fn host_worktrees(workspace: &Path) -> Arc<dyn WorktreeResolver> {
    Arc::new(crate::worktree_resolver::HostWorktrees::new(
        workspace.to_path_buf(),
    ))
}

/// 文件类工具的执行者：沿用沙箱时缺什么就怎么退（见下）。
/// - 无沙箱（`off` / 无 feature / 不可用）⇒ `None`：工具保留进程内直通（与 `bash` 一致）。
/// - 有沙箱 + 已登记可执行文件 ⇒ `SandboxFsRunner`（权限由内核裁决）。
/// - 有沙箱 + **生产里**拿不到自身路径（`current_exe()` 失败）⇒ `DeniedFsRunner`（fail-closed）。
/// - 有沙箱 + 从未跑过登记（测试二进制）⇒ `None`：保留进程内直通，单测不依赖外部二进制。
pub fn fs_runner(
    exec: &Exec,
    workspace: &Path,
) -> Option<Arc<dyn ys_tools_basic::FsRunner>> {
    fs_runner_for(
        exec,
        workspace,
        crate::fsop::installed_exe(),
        crate::fsop::exe_step_ran(),
    )
}

/// 判定本体（纯函数，可测）：四个分支见 [`fs_runner`] 的文档。
fn fs_runner_for(
    exec: &Exec,
    workspace: &Path,
    installed: Option<PathBuf>,
    step_ran: bool,
) -> Option<Arc<dyn ys_tools_basic::FsRunner>> {
    if !exec.has_sandbox() {
        return None;
    }
    match (installed, step_ran) {
        (Some(exe), _) => Some(Arc::new(ys_tools_basic::SandboxFsRunner::new(
            exec.clone(),
            exe,
            workspace.to_path_buf(),
        ))),
        (None, true) => Some(Arc::new(ys_tools_basic::DeniedFsRunner)),
        (None, false) => None,
    }
}

/// 用**给定**执行器建表（不重新探测）：子表与父表共用装配期那一份（M8：每工作区只构造一次沙箱）；预算必须由调用方显式注入（父子同值，否则同一 `read` 两处行为不一致）。
pub fn build_tools_using_exec(
    workspace: &Path,
    web: WebConfig,
    exec: &Exec,
    allow: Option<&[String]>,
    result_budget: usize,
) -> Vec<Box<dyn Tool>> {
    // `backends` / `ocr` 仍现扫 `PATH`（只读路径扫描、不 spawn、不碰沙箱）。
    let probe = Probe {
        backends: SearchBackends::detect(),
        exec: exec.clone(),
        exec_hint: None,
        ocr: ys_tools_basic::ocr::engine::OcrEngine::detect(),
    };
    flatten_tools(workspace, web, &probe, allow, result_budget, None, None)
}

/// 表本体的唯一构造：按声明排序 → 折平 → 按 `allow` 保序 retain；`plugins` 非空时网侧声明来自装配期插件（`None` = 同步生产者）。
fn flatten_tools(
    workspace: &Path,
    web: WebConfig,
    probe: &Probe,
    allow: Option<&[String]>,
    result_budget: usize,
    plugins: Option<Vec<ToolPlugin>>,
    basic_plugins: Option<Vec<ToolPlugin>>,
) -> Vec<Box<dyn Tool>> {
    let web_plugins = match plugins {
        Some(plugins) => plugins,
        None => ys_tools_web::web_tool_plugins(&web),
    };
    let basic = match basic_plugins {
        Some(plugins) => plugins,
        None => basic_tool_plugins(BasicPluginInputs {
            workspace,
            backends: probe.backends.clone(),
            exec: &probe.exec,
            ocr: probe.ocr.clone(),
            result_budget,
            backgrounds: None,
            worktrees: Some(host_worktrees(workspace)),
            fs_runner: fs_runner(&probe.exec, workspace),
        }),
    };
    let plugins = sort_plugins(
        basic
            .into_iter()
            .chain(web_plugins)
            .map(with_prompt_declaration)
            .collect(),
    )
    .expect("内置 11 条声明必须通过 sort_plugins 的三条声明期校验");
    let mut tools: Vec<Box<dyn Tool>> = plugins
        .into_iter()
        .flat_map(|plugin| plugin.tools)
        .collect();
    if let Some(allow) = allow {
        tools.retain(|tool| allow.iter().any(|name| *name == tool.spec().name));
    }
    tools
}

/// 过滤后的表里是否还存在 `names` 中的任一工具。
fn has_any(tools: &[Box<dyn Tool>], names: &[&str]) -> bool {
    tools
        .iter()
        .any(|tool| names.contains(&tool.spec().name.as_str()))
}

/// 合并三条彼此独立的启动期降级提示（搜索后端 + web 配置 + 沙箱）—— 绝不互相覆盖；非空侧按 `\n` 拼接。
fn merge_hints(
    search: Option<String>,
    web: Option<String>,
    sandbox: Option<String>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(search) = search {
        parts.push(search);
    }
    if let Some(web) = web {
        parts.push(web);
    }
    if let Some(sandbox) = sandbox {
        parts.push(sandbox);
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    use ys_runtime::AgentBuilder;
    use ys_tool::AutoApprove;
    use ys_tools_basic::{BackgroundTasks, BgLimits, SessionSlot};
    use ys_tools_web::{Backend, FetchedDir, Kind};

    use crate::test_env::{EnvRestore, env_lock};

    /// 测试侧的独立顺序真值（硬编码，不引用 `builtin_plugins()` / `builtin_order()`）；`assembly.rs` / `prompt.rs` 的测试共用这一份。
    pub(crate) const EXPECTED_ORDER_FOR_TESTS: &[&str] = &[
        "read",
        "write",
        "edit",
        "bash",
        "grep",
        "find",
        "ls",
        "ocr",
        "view_image",
        "websearch",
        "webfetch",
    ];

    /// [`EXPECTED_ORDER_FOR_TESTS`] 的 owned 形式（`spec().name` / `tool_names()` 都是 `String`）。
    pub(crate) fn expected_order_for_tests() -> Vec<String> {
        EXPECTED_ORDER_FOR_TESTS
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// 确定性 `WebConfig`：无搜索后端、`offline`、落盘走 `Temp` 档；测试绝不用 `WebConfig::from_env()`（会随本机 env 漂移）。
    fn offline_web() -> WebConfig {
        WebConfig::offline(FetchedDir::Temp(unique_dir("web")))
    }

    /// 确定性「已配置」`WebConfig`：HTTP 栈可用 + 链非空 → `degraded_hint()` 恒 `None`；endpoint 与 key 是占位值不被消费。
    fn configured_web() -> WebConfig {
        WebConfig::with_client(
            reqwest::Client::new(),
            FetchedDir::Temp(unique_dir("web_client")),
        )
        .with_backends(vec![Backend {
            kind: Kind::Tavily,
            endpoint: "https://api.tavily.com".to_string(),
            key: Some("k".into()),
            cap: None,
        }])
    }

    /// 进程内唯一临时目录：原子序号 + `process::id()`，因 `as_nanos()` 在 macOS 只到微秒级、并行测试会撞名互删。
    fn unique_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_toolset_{tag}_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 把进程 `PATH` 指向 `dir`，Drop 时恢复原值；调用方必须先持有 [`env_lock`]。
    fn set_path(dir: &Path) -> EnvRestore {
        let env = EnvRestore::capture(&["PATH"]);
        // SAFETY: 调用方持有 env_lock，独占 PATH 的修改与恢复。
        unsafe {
            std::env::set_var("PATH", dir);
        }
        env
    }

    /// 写一个「能被探测认出」的假后端；探测是纯路径扫描（不 spawn），故脚本内容不必真能跑且绝不能被真的执行。
    #[cfg(unix)]
    fn write_fake_backend(dir: &Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// 锁住 `build_tools` 返回恰好 11 个工具且名字序逐字等于测试侧硬编码序。
    #[test]
    fn build_tools_returns_fixed_order_of_eleven() {
        let _guard = env_lock();
        let dir = unique_dir("order");

        let (tools, _hint) = build_tools(&dir, offline_web());
        assert_eq!(tools.len(), 11, "工具表应为 11 个");

        let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
        assert_eq!(
            names,
            expected_order_for_tests(),
            "装配顺序即语义（决定 prompt 工具清单顺序）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住声明本身：11 条、每条一个工具、`order` 升序逐字等于 [`EXPECTED_ORDER_FOR_TESTS`]（不经 `sort_plugins`）。
    #[test]
    fn builtin_plugins_declares_eleven_in_test_side_order() {
        let _guard = env_lock();
        let dir = unique_dir("plugins_decl");

        let plugins = builtin_plugins(&dir, offline_web());
        assert_eq!(plugins.len(), 11, "内置工具面应为 11 条声明");
        assert!(
            plugins.iter().all(|plugin| plugin.tools.len() == 1),
            "一条声明一个工具（顺序真值才能与工具名一一对应）"
        );

        let names: Vec<String> = plugins
            .iter()
            .flat_map(|plugin| plugin.tools.iter().map(|tool| tool.spec().name))
            .collect();
        assert_eq!(
            names,
            expected_order_for_tests(),
            "声明的 order 升序必须逐字等于测试侧的独立硬编码序"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 交叉校验：装配端派生量 [`builtin_order`] 必须逐项等于测试端硬编码序。
    #[test]
    fn derived_order_matches_test_side_literal() {
        let _guard = env_lock();
        let dir = unique_dir("plugins_derived");

        assert_eq!(
            builtin_order(&dir, offline_web()),
            expected_order_for_tests(),
            "装配端派生量必须逐字等于测试侧的独立硬编码序"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住「折表结果由 `order` 决定、与传入顺序无关」：整表反向传入后仍须折回期望序。
    #[test]
    fn sort_plugins_folds_reversed_declarations_back_to_order() {
        let _guard = env_lock();
        let dir = unique_dir("plugins_sort");

        let mut plugins = builtin_plugins(&dir, offline_web());
        let mut reversed_names: Vec<String> = plugins
            .iter()
            .flat_map(|plugin| plugin.tools.iter().map(|tool| tool.spec().name))
            .collect();
        reversed_names.reverse();
        assert_ne!(
            reversed_names,
            expected_order_for_tests(),
            "反向序列必须与期望序不同，否则本用例无法发现「不排序」"
        );

        plugins.reverse();
        let sorted =
            sort_plugins(plugins).expect("11 条声明互不重名、order 唯一、无 guideline slot");
        let names: Vec<String> = sorted
            .iter()
            .flat_map(|plugin| plugin.tools.iter().map(|tool| tool.spec().name))
            .collect();
        assert_eq!(
            names,
            expected_order_for_tests(),
            "折表结果由 order 决定，与传入顺序无关"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住顺序穿透到 agent：`build_tools` → `AgentBuilder::tools` → `agent.tool_names()` 仍是该 11 元序列。
    #[test]
    fn tool_order_survives_registry_into_agent() {
        let _guard = env_lock();
        let dir = unique_dir("agent");

        let (tools, _hint) = build_tools(&dir, offline_web());
        let agent = AgentBuilder::new()
            .tools(tools)
            .system_prompt("")
            .working_dir(dir.clone(), dir.clone())
            .approval(AutoApprove)
            .build()
            .expect("装配 11 个基本工具应能建成 agent");

        assert_eq!(agent.tool_names(), expected_order_for_tests());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住降级提示的逐字内容（`rg` / `fd` / `.gitignore`），只断言内容片段才能抓到硬编码文案。
    #[test]
    fn degraded_hint_is_verbatim_from_detect_when_backends_missing() {
        let _guard = env_lock();
        let dir = unique_dir("degraded_path");
        // 空目录即「PATH 上什么都没有」——绝对不命中任何后端。
        let _env = set_path(&dir);

        let (tools, hint) = build_tools(&dir, offline_web());
        assert_eq!(
            tools.len(),
            11,
            "降级不影响工具数量（grep/find 退 POSIX 路径；web 工具恒注册）"
        );

        let hint = hint.expect("两后端皆缺时应给出启动期降级提示");
        assert!(hint.contains("rg"), "提示应点名缺 rg；hint = {hint}");
        assert!(hint.contains("fd"), "提示应点名缺 fd；hint = {hint}");
        assert!(
            hint.contains(".gitignore"),
            "提示应说明后果（POSIX 回退不读 .gitignore）；hint = {hint}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住「两侧都无问题 ⇒ `hint == None`」；web 侧必须显式注入 `configured_web`，否则合并判据会出提示。
    #[cfg(unix)]
    #[test]
    fn no_hint_when_both_backends_present() {
        let _guard = env_lock();
        let dir = unique_dir("both_backends");
        write_fake_backend(&dir, "rg");
        write_fake_backend(&dir, "fd");
        let _env = set_path(&dir);

        let (tools, hint) = build_tools(&dir, configured_web());
        assert_eq!(tools.len(), 11);
        assert_eq!(hint, None, "两侧都无问题时不得产出任何提示");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住两条 hint 合并、绝不互相覆盖：两侧同时非空时提示须同时含两侧文案，且顺序为「搜索后端 → web」。
    #[test]
    fn both_hints_are_merged_not_overwritten() {
        let _guard = env_lock();
        let dir = unique_dir("merged_hints");
        // 空目录即「PATH 上什么都没有」——搜索后端侧必然出提示。
        let _env = set_path(&dir);

        let (_tools, hint) = build_tools(&dir, offline_web());
        let hint = hint.expect("两侧都降级时应给出提示（合并后的那一条）");

        // 搜索后端侧（`SearchBackends::degraded_hint` 的逐字片段）。
        assert!(
            hint.contains("rg"),
            "合并提示应含搜索后端侧点名 rg；hint = {hint}"
        );
        assert!(
            hint.contains("fd"),
            "合并提示应含搜索后端侧点名 fd；hint = {hint}"
        );
        assert!(
            hint.contains(".gitignore"),
            "合并提示应含搜索后端侧的后果句；hint = {hint}"
        );
        // web 侧（`WebConfig::degraded_hint` 的逐字片段）。
        assert!(
            hint.contains("未配置任何搜索后端"),
            "合并提示应含 web 侧「未配置任何搜索后端」；hint = {hint}"
        );

        // 两条**都在**（不是一条覆盖另一条）：顺序为「搜索后端 → web」。
        let search_at = hint.find("rg").unwrap();
        let web_at = hint.find("未配置任何搜索后端").unwrap();
        assert!(
            search_at < web_at,
            "合并顺序应为 搜索后端 → web；hint = {hint}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住 `toolset.rs` 不 print；针脚用 `concat!` 拼出，避免扫描命中自己的断言字符串。
    #[test]
    fn toolset_source_contains_no_print_macros() {
        let src = include_str!("toolset.rs");
        let needles = [
            concat!("print", "ln!"),
            concat!("eprint", "ln!"),
            concat!("dbg", "!"),
        ];
        for needle in needles {
            assert!(
                !src.contains(needle),
                "toolset.rs 不得出现 {needle}：本模块只产出文案，打印归 main（输出三分）"
            );
        }
    }

    /// 锁住 `merge_hints` 的 `(Some(search), None)`：web 侧无问题时搜索后端侧的提示仍须独存。
    #[test]
    fn search_hint_survives_when_web_side_is_clean() {
        let _guard = env_lock();
        let dir = unique_dir("search_only_hint");
        // 空目录即「PATH 上什么都没有」——搜索后端侧必然出提示。
        let _env = set_path(&dir);

        let (_tools, hint) = build_tools(&dir, configured_web());
        let hint =
            hint.expect("本机缺 rg/fd 时必须给出提示 —— web 侧无问题（configured_web）不抵消它");
        assert!(hint.contains("rg"), "提示应点名缺 rg；hint = {hint}");
        assert!(hint.contains("fd"), "提示应点名缺 fd；hint = {hint}");
        assert!(
            hint.contains(".gitignore"),
            "提示应说明后果（POSIX 回退不读 .gitignore）；hint = {hint}"
        );
        // web 侧本条无问题：不应混入 web 侧那句（否则说明合并把来源搞串了）。
        assert!(
            !hint.contains("未配置任何搜索后端"),
            "web 侧 configured_web 无问题，提示里不应出现 web 侧文案；hint = {hint}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住 `merge_hints` 的 `(None, Some(web))`：搜索后端齐全时 web 侧文案仍须独存，断言用逐字文案。
    #[cfg(unix)]
    #[test]
    fn web_hint_survives_when_search_backends_present() {
        let _guard = env_lock();
        let dir = unique_dir("web_only_hint");
        write_fake_backend(&dir, "rg");
        write_fake_backend(&dir, "fd");
        let _env = set_path(&dir);

        let (_tools, hint) = build_tools(&dir, offline_web());
        let hint = hint.expect("web 侧降级（offline + 空链）时必须给出提示 —— rg/fd 齐全不抵消它");
        assert!(
            hint.contains("未配置任何搜索后端"),
            "提示应逐字含 web 侧「未配置任何搜索后端」；hint = {hint}"
        );
        // 搜索后端侧本条无问题：不应混入搜索后端侧的后果句。
        assert!(
            !hint.contains(".gitignore"),
            "rg/fd 齐全时不应出现搜索后端侧的 `.gitignore` 后果句；hint = {hint}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住 `build_tools` 的无副作用：装配路径不得清理落盘目录（清理只由 `main` 在装配序列里显式调）。
    #[test]
    fn build_tools_has_no_sweep_side_effect() {
        let _guard = env_lock();
        let workspace = unique_dir("no_sweep_ws");
        let fetched = unique_dir("no_sweep_fetched");
        let aged = write_aged_fetched(&fetched, "https://example.com/aged-page");

        let web = WebConfig::offline(FetchedDir::Primary(fetched.clone()));
        let (tools, _hint) = build_tools(&workspace, web);

        assert_eq!(tools.len(), 11, "装配本身不应受影响");
        assert!(
            aged.exists(),
            "build_tools 装配不得清理落盘目录（设计 §1.1）；被删 = {}",
            aged.display()
        );

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&fetched);
    }

    /// 注入的 `read` 预算真落到表里的 `read`：同文件下窄预算的结果远小于默认预算，且仍带续读通知。
    #[tokio::test]
    async fn result_budget_reaches_read_tool_in_table() {
        let dir = unique_dir("budget_read");
        let file = dir.join("wide.txt");
        std::fs::write(&file, format!("{}\n", "y".repeat(300)).repeat(100)).unwrap();

        // 建表（探 PATH）要独占 env；`read.call` 的 await 不读 env，不带着锁跑。
        let build = |budget: usize| {
            let dir = dir.clone();
            let _guard = env_lock();
            let allow = ["read".to_string()];
            let opts = ToolOpts {
                allow: Some(&allow),
                budget: Some(budget),
                ..ToolOpts::default()
            };
            let (tools, _hint, _exec) = build_tools_with(&dir, offline_web(), opts);
            let item = tools
                .into_iter()
                .find(|t| t.spec().name == "read")
                .expect("表里应有 read");
            (dir, item)
        };

        let (dir_w, wide_read) = build(ys_tool::READ_RESULT_BUDGET_BYTES);
        let wide = wide_read
            .call(
                serde_json::json!({ "path": "wide.txt" }),
                ys_tool::ToolContext::new(None, dir_w.clone(), dir_w.clone()),
            )
            .await
            .unwrap();
        let (dir_n, narrow_read) = build(1024);
        let narrow = narrow_read
            .call(
                serde_json::json!({ "path": "wide.txt" }),
                ys_tool::ToolContext::new(None, dir_n.clone(), dir_n.clone()),
            )
            .await
            .unwrap();
        assert!(!narrow.is_error);
        assert!(
            narrow.content.len() < wide.content.len(),
            "注入更窄预算必须真收窄：narrow={} wide={}",
            narrow.content.len(),
            wide.content.len()
        );
        assert!(
            narrow.content.contains("用 offset="),
            "收窄后必须给续读通知：{}",
            narrow.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住并发准入表：只有只读工具声明 `is_concurrency_safe`（断言精确集合，漏标会静默退回串行、错标会并发写）。
    #[test]
    fn only_read_only_tools_are_concurrency_safe() {
        let _guard = env_lock();
        let dir = unique_dir("concurrency");

        let (tools, _hint) = build_tools(&dir, offline_web());
        let safe: Vec<String> = tools
            .iter()
            .filter(|t| t.is_concurrency_safe())
            .map(|t| t.spec().name)
            .collect();
        assert_eq!(
            safe,
            vec!["read", "grep", "find", "ls", "ocr", "view_image"],
            "并发安全的应恰是六个只读工具（顺序随工具表）；写/执行/联网工具必须保持默认 false"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 真实 `bash_bg` 的 `spec()`；用真工具而非手写 `ToolSpec`，锚点要钉模型真看到的 schema，且不碰真实的 `bg` 目录。
    fn bash_bg_spec(workspace: &Path) -> ys_tool::ToolSpec {
        let tasks = Arc::new(BackgroundTasks::new(
            workspace.join("bg"),
            BgLimits::default(),
        ));
        ys_tools_basic::BashBgTool::new(tasks, workspace.to_path_buf(), SessionSlot::new("anchor"))
            .spec()
    }

    /// 记忆工具的 spec —— 与父表锚点用的同一个真工具（纯内存 store ⇒ 不碰盘）。
    fn remember_spec() -> ys_tool::ToolSpec {
        ys_tools_memory::remember_tool(
            ys_tools_memory::MemoryStore::open(&[]),
            SessionSlot::new("anchor"),
        )
        .spec()
    }

    /// 在 `dir` 下写一个超龄（8 天前）且名字符合落盘形状的文件，做真会命中 sweep 判据的靶子。
    fn write_aged_fetched(dir: &Path, final_url: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(ys_tools_web::fetched_file_name(final_url));
        let file = std::fs::File::create(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60))
            .unwrap();
        path
    }

    /// 锁住「所有带 `path` 参数的文件工具都说明相对路径的解析根」—— 系统提示的 cwd 段可能被 `SYSTEM.md` 短路，但工具 schema 每次请求都发给模型。
    #[test]
    fn path_parameters_state_workspace_relative_resolution() {
        let _guard = env_lock();
        let dir = unique_dir("path-contract");
        let (tools, _) = build_tools(&dir, offline_web());

        for tool in tools {
            let spec = tool.spec();
            let Some(path_description) =
                spec.parameters["properties"]["path"]["description"].as_str()
            else {
                continue;
            };
            assert!(
                path_description.contains("workspace 根"),
                "{} 的 path 描述须说明相对 workspace 根解析；description = {path_description}",
                spec.name
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁住基础表 11 元且顺序 == [`EXPECTED_ORDER_FOR_TESTS`]、父表追加段顺序即契约、同一份表构造两次逐字节相同。
    #[test]
    fn tool_table_shape_and_prefix_are_stable() {
        let _guard = env_lock();
        let dir = unique_dir("fingerprint");

        let (tools, _) = build_tools(&dir, offline_web());
        let specs: Vec<ys_tool::ToolSpec> = tools.iter().map(|t| t.spec()).collect();
        assert_eq!(specs.len(), 11, "基础表应为 11 个（子 agent 的表）");
        let names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
        assert_eq!(names, expected_order_for_tests(), "顺序即语义");
        assert!(
            !names.iter().any(|n| n == "remember"),
            "`remember` 不得进基础表（否则子表不再是父表前缀）"
        );

        let json = serde_json::to_string(&specs).unwrap();

        // 父表 = 11 元 + 五个追加项（取真工具的 `spec()`），且父 JSON 必须是子 JSON 的字节前缀 + 追加项。
        let mut parent_specs = specs.clone();
        parent_specs.push(bash_bg_spec(&dir));
        parent_specs.push(crate::subagent::SubagentAsyncTool::new().spec());
        parent_specs.push(crate::subagent::SubagentListTool::new().spec());
        parent_specs.push(crate::subagent::SubagentSendTool::new().spec());
        parent_specs.push(
            crate::subagent::SubagentAwaitTool::new(std::sync::Arc::new(
                crate::subagent::PendingResults::default(),
            ))
            .spec(),
        );
        parent_specs.push(ys_tools_todo::todo_tool(ys_tools_todo::TodoStore::open(None)).spec());
        parent_specs.push(remember_spec());
        assert_eq!(
            parent_specs.len(),
            18,
            "父表应为 18 元（11 基础 + bash_bg + subagent_async + subagent_list + subagent_send + subagent_await + todo + remember）"
        );
        // 合同：父表不得含同步 `subagent`（只能用 `==` 精确比较，改 `contains` 会让断言恒真）。
        assert!(
            !parent_specs.iter().any(|s| s.name == "subagent"),
            "同步 `subagent` 工具已删除，父表不得含它（子 agent 靠 `subagent_async` 派发）"
        );
        assert_eq!(
            parent_specs[parent_specs.len() - 7..]
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<&str>>(),
            vec![
                "bash_bg",
                "subagent_async",
                "subagent_list",
                "subagent_send",
                "subagent_await",
                "todo",
                "remember"
            ],
            "追加段顺序即契约：后台工具在派发工具**之前**，`todo` 收尾后紧跟 `remember`\
             （与 assembly.rs 尾断言逐项一致，否则子表不再是父的字节前缀）"
        );
        let parent_json = serde_json::to_string(&parent_specs).unwrap();
        assert!(
            parent_json.starts_with(&json[..json.len() - 1]),
            "父表 JSON 必须是子表 JSON 的字节前缀（去掉末尾 `]`）+ 追加项"
        );

        // 同一份表构造两次须逐字节相同。
        let (tools2, _) = build_tools(&dir, offline_web());
        let specs2: Vec<ys_tool::ToolSpec> = tools2.iter().map(|t| t.spec()).collect();
        let json2 = serde_json::to_string(&specs2).unwrap();
        assert_eq!(
            json, json2,
            "同一工具表构造两次必须逐字节相同（子 agent 缓存跨派发稳定）"
        );

        // 同一份表两次构建的系统提示必须逐字节相同（空 catalogue）。
        let cat = crate::skills::Catalogue {
            lines: String::new(),
            bytes: 0,
            omitted: 0,
            entries: Vec::new(),
        };
        let prompt = crate::prompt::build_system_prompt(&dir, &specs, &cat);
        let prompt2 = crate::prompt::build_system_prompt(&dir, &specs2, &cat);
        assert_eq!(prompt, prompt2, "两次构建的系统提示必须逐字节相同");

        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 追加段常量本身：6 项且顺序为设计值（与父表真实 push 序列同源的锚留给 assembly 测试）。
    #[test]
    fn appended_tool_names_match_design_order() {
        assert_eq!(
            APPENDED_TOOL_NAMES,
            &[
                "bash_bg",
                "subagent_async",
                "subagent_list",
                "subagent_send",
                "subagent_await",
                "todo",
                "remember"
            ],
            "追加段名清单的顺序即父表尾段契约"
        );
    }

    /// 允许集 ⇒ 基础表的**保序子序列**（不排序、不重排）。
    #[test]
    fn filtered_tools_are_ordered_subsequence_of_base_table() {
        let _guard = env_lock();
        let dir = unique_dir("filtered_subseq");

        let allow = vec!["ls".to_string(), "read".to_string()];
        let (tools, _hint) = build_tools_filtered(&dir, offline_web(), Some(&allow));
        let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
        assert_eq!(
            names,
            vec!["read", "ls"],
            "过滤后顺序必须跟基础表（`read` 在 `ls` 前），不跟允许集顺序"
        );
        let base = expected_order_for_tests();
        let positions: Vec<usize> = names
            .iter()
            .map(|n| {
                base.iter()
                    .position(|b| b == n)
                    .expect("允许集只含基础工具")
            })
            .collect();
        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "必须是基础表的保序子序列：{names:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `allow = None` 与 `build_tools` 逐字节相同（工具表 JSON + 降级 hint）。
    #[test]
    fn build_tools_filtered_none_is_byte_equal_to_build_tools() {
        let _guard = env_lock();
        let dir = unique_dir("filtered_none");
        let empty_path = unique_dir("filtered_none_path");
        let _env = set_path(&empty_path);

        let (tools_a, hint_a) = build_tools(&dir, offline_web());
        let (tools_b, hint_b) = build_tools_filtered(&dir, offline_web(), None);
        let specs_a: Vec<ys_tool::ToolSpec> = tools_a.iter().map(|t| t.spec()).collect();
        let specs_b: Vec<ys_tool::ToolSpec> = tools_b.iter().map(|t| t.spec()).collect();
        assert_eq!(
            serde_json::to_string(&specs_a).unwrap(),
            serde_json::to_string(&specs_b).unwrap(),
            "allow = None 时工具表必须与 build_tools 逐字节相同"
        );
        assert_eq!(hint_a, hint_b, "hint 也必须逐字节相同");
        assert!(
            hint_a.is_some(),
            "空 PATH 下应有降级 hint，否则 hint 断言退化为恒真"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty_path);
    }

    /// 允许集不含任何搜索 / 抓取工具时，hint 不得报搜索后端 / web 降级（R10）。
    #[test]
    fn hint_is_derived_from_filtered_tool_names() {
        let _guard = env_lock();
        let dir = unique_dir("filtered_hint");
        let empty_path = unique_dir("filtered_hint_path");
        let _env = set_path(&empty_path);

        let allow = vec!["read".to_string(), "ls".to_string()];
        let (tools, hint) = build_tools_filtered(&dir, offline_web(), Some(&allow));
        let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
        assert_eq!(names, vec!["read", "ls"]);
        assert_eq!(
            hint, None,
            "无 grep/find 不报搜索后端降级、无 websearch/webfetch 不报 web 降级；hint = {hint:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty_path);
    }

    // ==================== 沙箱装配（U6） ====================

    /// `over = Some("off")` ⇒ `Exec::detect_with_override` 得直通且无提示（`off` 是显式要求）。
    #[test]
    fn detect_off_override_gives_unsandboxed_without_hint() {
        let dir = unique_dir("sandbox_off");

        let (exec, hint) = Exec::detect_with_override(&dir, Some("rw"), Some("off"));
        assert!(hint.is_none(), "off ⇒ 无提示: {hint:?}");
        #[cfg(feature = "sandbox")]
        assert!(exec.sandbox().is_none(), "off ⇒ 直通（即使 config 写 rw）");
        let _ = &exec;

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// CLI `--no-sandbox` 走 `over` 槽：压过 config 的 `sandbox` 键。
    #[test]
    fn detect_cli_override_off_wins_over_config() {
        let dir = unique_dir("sandbox_override");

        let (exec, hint) = Exec::detect_with_override(&dir, Some("ro"), Some("off"));
        assert!(hint.is_none(), "override off ⇒ 无提示: {hint:?}");
        #[cfg(feature = "sandbox")]
        assert!(
            exec.sandbox().is_none(),
            "override off ⇒ 直通（压过 config）"
        );
        let _ = &exec;

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--no-sandbox` 必须在 `build_tools_with` 的 `sandbox_override` 里生效（不只是 `detect`）。
    #[test]
    fn toolset_override_off_disables_sandbox_and_hint() {
        let dir = unique_dir("sandbox_override_toolset");

        let (_tools, hint, exec) = build_tools_with(
            &dir,
            offline_web(),
            ToolOpts {
                sandbox: Some("ro"),
                sandbox_override: Some("off".to_string()),
                ..ToolOpts::default()
            },
        );
        // `offline_web()` 会带 web/搜索后端降级提示；重点是**没有沙箱降级提示**。
        let hint_text = hint.unwrap_or_default();
        assert!(
            !hint_text.contains("sandbox"),
            "override off ⇒ 不报沙箱降级: {hint_text}"
        );
        #[cfg(feature = "sandbox")]
        assert!(exec.sandbox().is_none(), "override off ⇒ 表里的执行器直通");
        let _ = &exec;

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 非法沙箱档位的提示必须**并入** `hint`，且不覆盖搜索后端 / web 两侧的提示。
    #[cfg(feature = "sandbox")]
    #[test]
    fn sandbox_hint_is_merged_into_returned_hint() {
        let _guard = env_lock();
        let dir = unique_dir("sandbox_hint");
        let empty_path = unique_dir("sandbox_hint_path");
        let _path = set_path(&empty_path);

        let (_tools, hint, _exec) = build_tools_with(
            &dir,
            offline_web(),
            ToolOpts {
                sandbox: Some("bogus"),
                ..ToolOpts::default()
            },
        );
        let hint = hint.expect("非法沙箱档位必须给提示");
        assert!(
            hint.contains("沙箱策略不合法"),
            "提示须含非法档位文案；hint = {hint}"
        );
        assert!(hint.contains("bogus"), "提示须点名非法值；hint = {hint}");
        // 另两侧（空 PATH + offline web）同时降级：三条提示必须共存，不得互相覆盖。
        assert!(hint.contains("rg"), "搜索后端侧不得被覆盖；hint = {hint}");
        assert!(
            hint.contains("未配置任何搜索后端"),
            "web 侧不得被覆盖；hint = {hint}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty_path);
    }

    /// 表里就那两根：沙箱档位由 config 值传进来时同样生效。
    #[cfg(feature = "sandbox")]
    #[test]
    fn sandbox_config_value_reaches_detect() {
        let _guard = env_lock();
        let dir = unique_dir("sandbox_config_value");
        let empty_path = unique_dir("sandbox_config_value_path");
        let _path = set_path(&empty_path);

        let (_tools, hint, exec) = build_tools_with(
            &dir,
            offline_web(),
            ToolOpts {
                sandbox: Some("bogus"),
                ..ToolOpts::default()
            },
        );
        let hint = hint.expect("非法 config 值必须给提示");
        assert!(
            hint.contains("沙箱策略不合法") && hint.contains("config"),
            "提示须说明非法值来自 config 源；hint = {hint}"
        );
        // 非法值回落默认 `rw` ⇒ 沙箱仍建起来（不可用平台上此处为降级，仍不应 panic）。
        assert!(
            exec.sandbox().is_some() || hint.contains("沙箱不可用"),
            "hint = {hint}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty_path);
    }

    /// 沙箱档位经 `build_tools_with` 的 `sandbox` 进表：`ro` 档写 workspace 与临时目录之外必须报 `sandbox denied:`。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn bash_tool_in_table_runs_under_sandbox() {
        use crate::test_env::env_lock;

        // 锁只圈住 env 改写与构建（不跨 await，`MutexGuard` 非 `Send`）。
        let (dir, mut tools, target) = {
            let _guard = env_lock();
            let dir = unique_dir("sandbox_in_table");
            let (probe, _) = Exec::detect(&dir, Some("ro"));
            if probe.sandbox().is_none() {
                // macOS 上 `sandbox-exec` 缺失即真失败，不得静默跳过。
                if cfg!(target_os = "macos") {
                    panic!("macOS 必须能构造沙箱（/usr/bin/sandbox-exec 缺失？）");
                }
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            // 目标必须在 workspace 与 TMPDIR 之外：两平台都把 TMPDIR 列为可写。
            let target = crate::test_env::outside_tmpdir("toolset_sandbox_probe");
            let _ = std::fs::remove_file(&target);
            let (tools, _hint, _exec) = build_tools_with(
                &dir,
                offline_web(),
                ToolOpts {
                    sandbox: Some("ro"),
                    ..ToolOpts::default()
                },
            );
            (dir, tools, target)
        };

        let bash = tools
            .iter_mut()
            .find(|t| t.spec().name == "bash")
            .expect("表里应有 bash");
        let ctx = ys_tool::ToolContext::new(None, dir.clone(), dir.clone());
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            bash.call(
                serde_json::json!({ "command": format!("echo x > '{}'", target.display()) }),
                ctx,
            ),
        )
        .await
        .expect("沙箱内命令不得挂起")
        .expect("沙箱拒绝走结果，不是 ToolError");
        assert!(
            result.content.contains("沙箱拒绝："),
            "ro 档写 workspace 外必须被拒——否则说明表里的 bash 没拿到执行器；实际：{}",
            result.content
        );

        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **fail-closed**：沙箱开着但生产里拿不到自身路径（`current_exe()` 失败）⇒ 必须给 `DeniedFsRunner`，
    /// 不得默默退回进程内直通。测试二进制（从未跑登记）仍为 `None`（直通，单测不依赖外部二进制）。
    #[cfg(all(feature = "sandbox", unix))]
    #[tokio::test]
    async fn fs_runner_for_is_fail_closed_when_exe_is_unknown() {
        let dir = unique_dir("fs_runner_for");
        let (exec, _) = Exec::detect(&dir, Some("rw"));
        if exec.sandbox().is_none() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        // 有沙箱 + 已登记 ⇒ 沙箱版。
        assert!(
            fs_runner_for(&exec, &dir, Some(PathBuf::from("/bin/true")), true).is_some(),
            "登记了可执行文件必须给沙箱版"
        );
        // 有沙箱 + 跑过登记但拿不到路径（生产里 current_exe() 失败）⇒ fail-closed。
        let denied = fs_runner_for(&exec, &dir, None, true).expect("必须给 fail-closed 的 runner");
        let got = denied.read(&dir.join("whatever"), None).await;
        match got {
            Err(ys_tools_basic::FsError::Denied(msg)) => {
                assert!(msg.contains("拿不到本进程的可执行文件路径"), "{msg}");
                assert!(msg.contains("/sandbox off"), "{msg}");
            }
            other => panic!("必须报 Denied，不得直通：{other:?}"),
        }
        // 有沙箱 + 从未跑登记（测试二进制）⇒ None（保留进程内直通）。
        assert!(
            fs_runner_for(&exec, &dir, None, false).is_none(),
            "未跑登记（测试）必须给 None，不破坏既有单测"
        );
        // 无沙箱 ⇒ 无论登记与否都是 None。
        assert!(
            fs_runner_for(&Exec::unsandboxed(), &dir, Some(PathBuf::from("/bin/true")), true)
                .is_none(),
            "off 档必须直通"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
