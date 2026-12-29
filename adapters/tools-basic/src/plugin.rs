//! 装配期插件：把 0..=8 基础工具与条件 `bash_bg` 作为 `ToolPlugin` 贡献进 `ToolSink`。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ys_plugin::{BoxFuture, Context, Plugin, Result};
use ys_tool::{SessionSlot, ToolPlugin, ToolSink, WorktreeResolver};

use crate::background::BackgroundTasks;
use crate::exec::SearchBackends;
use crate::fsop::FsRunner;
use crate::ocr::engine::OcrEngine;
use crate::{
    BashBgTool, BashTool, EditTool, Exec, FindTool, GrepTool, LsTool, OcrTool, ReadTool,
    ViewImageTool, WriteTool,
};

/// 编译期位次（决定 tools JSON / prompt 清单顺序）。
pub const ORDER_READ: u16 = 0;
/// 见 [`ORDER_READ`]。
pub const ORDER_WRITE: u16 = 1;
/// 见 [`ORDER_READ`]。
pub const ORDER_EDIT: u16 = 2;
/// 见 [`ORDER_READ`]。
pub const ORDER_BASH: u16 = 3;
/// 见 [`ORDER_READ`]。
pub const ORDER_GREP: u16 = 4;
/// 见 [`ORDER_READ`]。
pub const ORDER_FIND: u16 = 5;
/// 见 [`ORDER_READ`]。
pub const ORDER_LS: u16 = 6;
/// 见 [`ORDER_READ`]。
pub const ORDER_OCR: u16 = 7;
/// 见 [`ORDER_READ`]。
pub const ORDER_VIEW_IMAGE: u16 = 8;
/// 父表追加段首位（仅存在后台注册表时贡献）。
pub const ORDER_BASH_BG: u16 = 11;

/// 同源生产者的输入：探测结果与可选后台能力由装配方一次传入。
pub struct BasicPluginInputs<'a> {
    pub workspace: &'a Path,
    pub backends: SearchBackends,
    pub exec: &'a Exec,
    pub ocr: OcrEngine,
    pub result_budget: usize,
    pub backgrounds: Option<(&'a Arc<BackgroundTasks>, &'a SessionSlot)>,
    pub worktrees: Option<Arc<dyn WorktreeResolver>>,
    /// 文件类工具的执行者（`None` ⇒ 进程内直通）；装配处注入沙箱版让权限由内核裁决。
    pub fs_runner: Option<Arc<dyn FsRunner>>,
}

/// 插件持有的 owned 输入：`apply` 返回 `'static` future，不能借用栈上引用。
pub struct BasicPluginInputsOwned {
    workspace: PathBuf,
    backends: SearchBackends,
    exec: Exec,
    ocr: OcrEngine,
    result_budget: usize,
    backgrounds: Option<(Arc<BackgroundTasks>, SessionSlot)>,
    worktrees: Option<Arc<dyn WorktreeResolver>>,
    fs_runner: Option<Arc<dyn FsRunner>>,
}

impl BasicPluginInputsOwned {
    fn from_borrowed(inputs: BasicPluginInputs<'_>) -> Self {
        Self {
            workspace: inputs.workspace.to_path_buf(),
            backends: inputs.backends.clone(),
            exec: inputs.exec.clone(),
            ocr: inputs.ocr.clone(),
            result_budget: inputs.result_budget,
            backgrounds: inputs
                .backgrounds
                .map(|(tasks, session)| (tasks.clone(), session.clone())),
            worktrees: inputs.worktrees,
            fs_runner: inputs.fs_runner,
        }
    }

    fn borrowed(&self) -> BasicPluginInputs<'_> {
        BasicPluginInputs {
            workspace: &self.workspace,
            backends: self.backends.clone(),
            exec: &self.exec,
            ocr: self.ocr.clone(),
            result_budget: self.result_budget,
            backgrounds: self
                .backgrounds
                .as_ref()
                .map(|(tasks, session)| (tasks, session)),
            worktrees: self.worktrees.clone(),
            fs_runner: self.fs_runner.clone(),
        }
    }
}

/// 基础工具插件：贡献 0..=8，有后台注册表时 `bash` 原位替换并追加 11。
pub struct BasicToolsPlugin {
    inputs: BasicPluginInputsOwned,
}

impl BasicToolsPlugin {
    /// 克隆所需输入构造插件，调用方栈帧结束后仍可 `apply`。
    #[must_use]
    pub fn new(inputs: BasicPluginInputs<'_>) -> Self {
        Self {
            inputs: BasicPluginInputsOwned::from_borrowed(inputs),
        }
    }
}

/// 五个文件类工具共有的注入口：装配期一次灌齐，`None` 时保留进程内直通默认。
trait FsAware: Sized {
    /// 挂上执行者（沙箱可用时走子进程）。
    fn with_runner(self, runner: Arc<dyn FsRunner>) -> Self;
}

impl FsAware for ReadTool {
    fn with_runner(self, runner: Arc<dyn FsRunner>) -> Self {
        self.with_fs_runner(runner)
    }
}

impl FsAware for WriteTool {
    fn with_runner(self, runner: Arc<dyn FsRunner>) -> Self {
        self.with_fs_runner(runner)
    }
}

impl FsAware for EditTool {
    fn with_runner(self, runner: Arc<dyn FsRunner>) -> Self {
        self.with_fs_runner(runner)
    }
}

impl FsAware for LsTool {
    fn with_runner(self, runner: Arc<dyn FsRunner>) -> Self {
        self.with_fs_runner(runner)
    }
}

impl FsAware for ViewImageTool {
    fn with_runner(self, runner: Arc<dyn FsRunner>) -> Self {
        self.with_fs_runner(runner)
    }
}

/// 有 runner 就灌进工具；`None` 保留进程内直通（未注入时行为逐字节不变）。
fn with_fs<T: FsAware>(tool: T, runner: &Option<Arc<dyn FsRunner>>) -> T {
    match runner {
        Some(arc) => tool.with_runner(arc.clone()),
        None => tool,
    }
}

/// `bash` 的唯一构造点：装配了解析器就挂上（`None` ⇒ 不挂，带 `worktree` 入参的调用会报错）。
fn bash_tool(ws: &Path, exec: &Exec, worktrees: Option<Arc<dyn WorktreeResolver>>) -> BashTool {
    let tool = BashTool::new(ws.to_path_buf()).with_exec(exec.clone());
    match worktrees {
        Some(resolver) => tool.with_worktrees(resolver),
        None => tool,
    }
}

/// 0..=8 与条件 11 的工具声明的**唯一构造**：插件 `apply` 与同步路径共用，保证两路径同源。
#[must_use]
pub fn basic_tool_plugins(inputs: BasicPluginInputs<'_>) -> Vec<ToolPlugin> {
    let ws = inputs.workspace.to_path_buf();
    let backends = inputs.backends.clone();
    let exec = inputs.exec.clone();
    let result_budget = inputs.result_budget;
    let worktrees = inputs.worktrees.clone();
    let fs = inputs.fs_runner.clone();
    let mut plugins = vec![
        ToolPlugin::new(
            ORDER_READ,
            vec![Box::new(with_fs(
                ReadTool::new(ws.clone()).with_result_budget(result_budget),
                &fs,
            ))],
        ),
        ToolPlugin::new(
            ORDER_WRITE,
            vec![Box::new(with_fs(WriteTool::new(ws.clone()), &fs))],
        ),
        ToolPlugin::new(
            ORDER_EDIT,
            vec![Box::new(with_fs(EditTool::new(ws.clone()), &fs))],
        ),
        ToolPlugin::new(
            ORDER_BASH,
            vec![Box::new(bash_tool(&ws, &exec, worktrees.clone()))],
        ),
        // `grep` 拿 clone、`find` 拿走本体：同一次探测的后端认知，两工具不得分歧。
        ToolPlugin::new(
            ORDER_GREP,
            vec![Box::new(
                GrepTool::new(ws.clone(), backends.clone()).with_exec(exec.clone()),
            )],
        ),
        ToolPlugin::new(
            ORDER_FIND,
            vec![Box::new(
                FindTool::new(ws.clone(), backends).with_exec(exec.clone()),
            )],
        ),
        ToolPlugin::new(
            ORDER_LS,
            vec![Box::new(with_fs(LsTool::new(ws.clone()), &fs))],
        ),
        // `ocr` 只读本地输入，与文件类工具同组。
        ToolPlugin::new(
            ORDER_OCR,
            vec![Box::new(
                OcrTool::new()
                    .with_engine(inputs.ocr)
                    .with_workspace(ws.clone())
                    .with_exec(exec.clone()),
            )],
        ),
        // `view_image` 同样只读，紧跟 `ocr`（同一件事的两面）。
        ToolPlugin::new(
            ORDER_VIEW_IMAGE,
            vec![Box::new(with_fs(
                ViewImageTool::default().with_workspace(ws.clone()),
                &fs,
            ))],
        ),
    ];

    if let Some((tasks, session)) = inputs.backgrounds {
        // `bash` 原位换成挂后台能力的版本：位置不动（仍在 order 3），否则前缀契约失败。
        plugins[usize::from(ORDER_BASH)] = ToolPlugin::new(
            ORDER_BASH,
            vec![Box::new(
                bash_tool(&ws, &exec, worktrees)
                    .with_backgrounds(tasks.clone(), session.clone())
                    .with_spill_root(tasks.root().to_path_buf()),
            )],
        );
        plugins.push(ToolPlugin::new(
            ORDER_BASH_BG,
            vec![Box::new(
                BashBgTool::new(tasks.clone(), ws, session.clone()).with_exec(exec),
            )],
        ));
    }
    plugins
}

impl Plugin for BasicToolsPlugin {
    fn name(&self) -> &str {
        "tools-basic"
    }

    fn apply(&self, ctx: Context) -> BoxFuture<'static, Result<()>> {
        let plugins = basic_tool_plugins(self.inputs.borrowed());
        Box::pin(async move {
            let sink = ctx.expect::<ToolSink>("tool-sink")?;
            for plugin in plugins {
                let id = sink
                    .contribute(plugin)
                    .map_err(|e| ys_plugin::Error::PluginFailed {
                        plugin: "tools-basic".to_string(),
                        source: Box::new(e),
                    })?;
                ctx.effect("tool contribution", Some(Box::new(move || id.dispose())))?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ys_plugin::{App, Fiber};

    fn inputs<'a>(
        workspace: &'a Path,
        exec: &'a Exec,
        backgrounds: Option<(&'a Arc<BackgroundTasks>, &'a SessionSlot)>,
    ) -> BasicPluginInputs<'a> {
        BasicPluginInputs {
            workspace,
            backends: SearchBackends::default(),
            exec,
            ocr: OcrEngine::detect(),
            result_budget: ys_tool::READ_RESULT_BUDGET_BYTES,
            backgrounds,
            worktrees: None,
            fs_runner: None,
        }
    }

    fn names(plugins: &[ToolPlugin]) -> Vec<String> {
        plugins
            .iter()
            .flat_map(|p| p.tools.iter().map(|t| t.spec().name))
            .collect()
    }

    fn unique_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "ys_tools_basic_plugin_{tag}_{}_{seq}",
            std::process::id()
        ))
    }

    #[test]
    fn order_constants_are_frozen() {
        assert_eq!(ORDER_READ, 0);
        assert_eq!(ORDER_WRITE, 1);
        assert_eq!(ORDER_EDIT, 2);
        assert_eq!(ORDER_BASH, 3);
        assert_eq!(ORDER_GREP, 4);
        assert_eq!(ORDER_FIND, 5);
        assert_eq!(ORDER_LS, 6);
        assert_eq!(ORDER_OCR, 7);
        assert_eq!(ORDER_VIEW_IMAGE, 8);
        assert_eq!(ORDER_BASH_BG, 11);
    }

    #[test]
    fn basic_tool_plugins_without_backgrounds_declares_nine() {
        let dir = unique_dir("plain");
        let exec = Exec::unsandboxed();
        let plugins = basic_tool_plugins(inputs(&dir, &exec, None));
        let orders: Vec<u16> = plugins.iter().map(|p| p.order).collect();
        assert_eq!(orders, (0..=8).collect::<Vec<u16>>());
        assert_eq!(
            names(&plugins),
            [
                "read",
                "write",
                "edit",
                "bash",
                "grep",
                "find",
                "ls",
                "ocr",
                "view_image"
            ]
            .map(str::to_string)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn basic_tool_plugins_with_backgrounds_replaces_bash_in_place() {
        let dir = unique_dir("bg");
        let exec = Exec::unsandboxed();
        let tasks = Arc::new(BackgroundTasks::new(
            dir.join("bg"),
            crate::BgLimits::default(),
        ));
        let session = SessionSlot::new("s1");
        let plugins = basic_tool_plugins(inputs(&dir, &exec, Some((&tasks, &session))));
        let orders: Vec<u16> = plugins.iter().map(|p| p.order).collect();
        assert_eq!(orders, vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 11]);
        assert_eq!(
            names(&plugins),
            [
                "read",
                "write",
                "edit",
                "bash",
                "grep",
                "find",
                "ls",
                "ocr",
                "view_image",
                "bash_bg"
            ]
            .map(str::to_string)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn mount(inputs: BasicPluginInputs<'_>) -> (App, Arc<ToolSink>, Fiber) {
        let app = App::new().unwrap();
        let root = app.root();
        let sink = Arc::new(ToolSink::new());
        root.provide_arc::<ToolSink>("tool-sink", Arc::clone(&sink))
            .unwrap();
        let fiber = root
            .plugin(BasicToolsPlugin::new(inputs))
            .unwrap()
            .ready()
            .await
            .unwrap();
        (app, sink, fiber)
    }

    #[tokio::test]
    async fn apply_contributes_and_dispose_withdraws_in_reverse() {
        let dir = unique_dir("apply");
        let exec = Exec::unsandboxed();
        let tasks = Arc::new(BackgroundTasks::new(
            dir.join("bg"),
            crate::BgLimits::default(),
        ));
        let session = SessionSlot::new("s1");
        let (app, sink, fiber) = mount(inputs(&dir, &exec, Some((&tasks, &session)))).await;
        assert_eq!(fiber.effects(), vec!["tool contribution"; 10]);
        assert_eq!(sink.drain_sorted().len(), 10);
        app.shutdown().await;

        let (app, sink, fiber) = mount(inputs(&dir, &exec, Some((&tasks, &session)))).await;
        fiber.dispose();
        fiber.ready().await.unwrap();
        assert!(sink.drain_sorted().is_empty(), "卸载后贡献必须全部撤销");
        app.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_tool_sink_fails_apply() {
        let dir = unique_dir("missing");
        let exec = Exec::unsandboxed();
        let app = App::new().unwrap();
        let fiber = app
            .root()
            .plugin(BasicToolsPlugin::new(inputs(&dir, &exec, None)))
            .unwrap();
        let err = fiber.ready().await.expect_err("缺 tool-sink 必须报错");
        assert!(err.to_string().contains("tool-sink"), "{err}");
        app.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
