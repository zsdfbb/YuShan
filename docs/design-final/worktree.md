# git worktree 支持（`worktree` 子命令）— As-built

> 性质：**实际建成记录**。设计见 `docs/arch/worktree/design.md`（+ `context.md`），决策见
> `docs/adr/0034-worktree-cli.md`，质量分析见 `docs/arch/worktree/review.md`，计划见
> `docs/design-plans/completed/2026-10-11-worktree.md` 与 `docs/exec-plans/completed/2026-10-11-worktree.md`。
> 日期：2026-10-12 ｜ 基线 `555d7fe`。

## 一句话

`ys-agent worktree {create, attach, list, remove}` —— 一个需求 = 一棵 git 工作树，
安置在**仓库内**（`<repo>/.yushan/worktree/<name>`）。`list` / `remove` 是 `git worktree` 的薄包装；
**`create` = 建树 + 以新树为工作区启动**，**`attach` = 启动（或 resume）时绑定到既有树**
—— 两者共用同一注入点与同一套尾部 flag。无工具、无斜杠命令、无中途切换、无 IPC。

## 落点

```
apps/ys-agent/src/worktree.rs       唯一 git 调用点（全仓仅此模块 spawn git）
apps/ys-agent/src/assembly.rs       AgentFactory：启动与会话内重建共用的装配序列
apps/ys-agent/src/main.rs           WorktreeCmd / parse_worktree / resolve_attach_target /
                                        run_worktree_early / attach 注入 / --resume 恢复 / 退出行
apps/ys-agent/src/app_loop.rs       WorktreeBinding + WorktreeHandle + apply_resumed_workspace
crates/ys-session/src/meta.rs           SessionMeta.workspace: Option<PathBuf>（**唯一核心 crate 改动**）
apps/ys-agent/tests/worktree_cli.rs 子进程 e2e（真起 git 仓）
```

**落点是仓内嵌套目录** `<repo>/.yushan/worktree/<name>/`（`worktree.rs:88-96`）。
树进仓后「模型能写的地方」就是一个仓库根，写根不再随目录变（P1：权限配置启动期定死）。
`create` 成功后向 `.git/info/exclude` 幂等追一行 `.yushan/worktree/`（不进 `.gitignore`）。
落点与 exclude 写入前都过软链校验（`.yushan` / `.yushan/worktree` 指向外部 ⇒ 报错，不建到仓外）。
宿主 `git` 调用一律加 `-c core.fsmonitor=false -c core.hooksPath=/dev/null`：
`.git` 在写根内、模型改得了 `core.fsmonitor` 与 hooks，宿主 git 不得执行它们。
主仓根取 `git rev-parse --git-common-dir` 的**父目录**（`--show-toplevel` 在 linked worktree 内
会返回树根，派生写根会多一层错名，`worktree.rs:173-206`）。

`AgentFactory`（`assembly.rs:46-132`）冻结**工作区无关**的量（`WebConfig` / `RunLimits` / skill
`Catalogue` / `SubagentsDir` / 子预算），`build(workspace)` 只把工作区作入参，**启动路径与会话内
`/resume` 重建共用同一份序列**（防漂移）。工厂**无副作用**：`sweep_fetched` 与
`SubagentsDir::sweep_old` 仍只由 `main` 在启动期各调一次。`WorktreeHandle`
（`app_loop.rs:147-171`）是跨生命周期的工作区句柄，形态照 `SessionPathHandle`：`main` 启动期播种
（`main.rs:1759-1763`）、`app` 循环在 `/resume` 后刷新、`main` 在 `rt.shutdown_timeout` 之后读
（打退出行，`main.rs:1371-1373`）。

## 三个「工作区可变」时机

| 时机 | 触发 | 实际行为 |
|---|---|---|
| 启动期 `create` | `main` 在 `Config::from_env()` 后、skill 扫描前（`main.rs:2523-2560`） | 先 `worktree::create` 建树；成功 ⇒ **与 `attach` 同点注入**（`config.cwd` / `worktree_name` / `worktree_path`），告知行并入启动期提示；失败 ⇒ 硬失败（非零退出 + 原因 + 退路）。非终端环境（`tui_available()` 假）⇒ 打印告知后 `exit(0)`，不启 TUI |
| 启动期 `attach` | 同上（`main.rs:2561-2590`） | `resolve_attach_target` 解析树路径 ⇒ `config.cwd = tree`；其余启动路径逐字节不变（skill 根 / 提示词 / 工具三者都从 `config.cwd` 派生）。主仓有项目级 `.yushan/` 则向 stderr 打**缺失警告**（`worktree.rs:406-412`）。失败 ⇒ 响亮警告 + 保持共享工作区继续启动，不早退不 panic |
| 启动期 `--resume` 按 `SessionMeta.workspace` 恢复 | `main` 在 `create` / `attach` 之后、skill 扫描之前（`main.rs:2590-2630`） | 显式 `create` / `attach` 优先（与记录不同则说明）；无显式绑定且有记录且树仍在 ⇒ `config.cwd = recorded` 并告知「已恢复到工作树」；有记录但树已不在 ⇒ 告知「已不存在」后**按共享工作区启动**；无记录 ⇒ 什么都不做、不打任何东西 |
| 会话内 `/resume` 重建 Agent | `app_loop` 处理 `Request::ResumeSession`（`app_loop.rs:373-412`） | `apply_resumed_workspace`（`app_loop.rs:455-507`）按目标 meta 的 `workspace` 换工作区，**成功则 `factory.build` 一次性换掉工具表 + `working_dir` + system prompt + subagent**，并刷新 `config.cwd` 与工作区句柄 |

**会话内 `/resume` 的四情形**（`app_loop.rs:446-454`）：①记录存在、树仍在且与当前不同 ⇒ 重建到该树并告知；
②记录存在但树已不在 ⇒ 明确告知、**保持当前工作区**（不重建）；③无记录且当前在工作树 ⇒ 切回**共享工作区**
（`main.rs:1504-1507` 在 `attach` 改写 `config.cwd` **之前**捕获的进程启动目录：`shared_workspace`）并告知；
④无记录且已在共享 ⇒ 不动。

**「绝不取调用方 cwd」**：三个时机的目标工作区**只**来自 meta 记录、显式 `attach` 或共享工作区 ——
绝不回退成调用方当前 cwd（那会静默扩大可写根，`app_loop.rs:453-454` / `main.rs:1562-1563`）。

## 与设计的偏离（本轮真实发生）

1. **取消 `.yushan` 软链**（用户裁定）。设计稿让 `create` 在 `<树>/.yushan` 建一条指向主仓的软链；
   实测 git 2.54 下 linked worktree **不读** `<gitdir>/info/exclude`，软链会把树弄脏、`remove` 需
   `--force` 才能过。消解只有两条路 —— 改**用户仓库 common config**（`extensions.worktreeConfig` +
   `core.excludesFile`）或保留 `--force` 销毁路径 —— **两者皆否决**。实际形态：`create` **只做
   `git worktree add`，不建任何软链**（`worktree.rs:221-235`）；项目级 `.yushan/` 在树内**不可见**，
   `has_project_config` 看主仓的 `.yushan/skills` 或 `.yushan/SYSTEM.md`（不再只看目录存在 ——
   建树必会造出 `.yushan/worktree`），`attach` 成功且为假时向 stderr 打缺失警告。
2. **落点从「仓外嵌套」改为「仓内」**（`docs/arch/permission-immutability-and-friction/`）。
   原先是 `<worktrees_dir>/<仓库 HOME 相对路径>/<name>/`（默认 `~/.yushan/worktrees`）；现在一律
   `<repo>/.yushan/worktree/<name>/`，`worktrees_dir()` / `repo_components()` / `WORKTREES_ROOT` 已删
   （`[paths].worktrees` 键仍可解析，但不再影响落点）。理由：权限配置启动期定死（P1）⇒ 写根就得
   是一个稳定容器；树在仓外时「进树」必换写根。
3. **`remove` 默认带 `--force`**（推翻原「脏则拒删」）。脏树/`locked` 树删不掉等于永远占盘；
   现在 `worktree::remove` 固定先试 `--force`，不行再 `-f -f`，仍不行则过软链校验后
   `remove_dir_all` + `git worktree prune` 兜底。分支永不删。
4. **`remove` 的 `--force` 选项仍在**（与第 3 条并存）：`parse_worktree_remove` 仍接受 `<name> [--force]`
   （未知 flag / 缺名 / 多参仍报错），只是调用方不再靠它才能删脏树。
5. **「会话内 `/resume` 重建 Agent」被加入**（用户要求）。设计稿断言「工作区运行期不变、退出行不需要
   `SessionPathHandle` 式快照」—— **已被推翻**。故新增 `assembly.rs::AgentFactory` +
   `app_loop::WorktreeHandle` + `apply_resumed_workspace`（见上「三个时机」第三行）。
6. **`SessionMeta` 加了 `workspace: Option<PathBuf>`**（`meta.rs:53-58`，`#[serde(default)]`）。这是本轮
   **唯一触碰核心 crate**（`ys-session`）之处；`#[serde(default)]` 是回写兼容契约 —— 早期首行无此键
   ⇒ `None`，仍可反序列化（`meta.rs:79-99`）。回合末由 `finalize_turn_meta` 写穿（`main.rs:664-666`）。
7. **无参 `attach` 不是交互式列表选取**。设计稿把它类比 `--resume` 无参 `Resume::Pick`；实际是
   「**恰一棵**则自动用它，0 棵 / 多棵都报 `NoAttachTarget`（多棵时逐行列出候选）」
   （`resolve_attach_target`，`main.rs:1387-1416`）。`NoAttachTarget` 是 `WorktreeError` 的**第 6 个变体**
   （设计 §5.2 只列了 5 个），刻意不复用 `NotFound`（后者外壳会拼出无意义的 `create <提示>` 退路，
   `worktree.rs:50-54`）。
8. **`create` 建完即启动（U6）**。设计稿让 `create` 成功后提示「下一步：`worktree attach <name>`」
   再早退；实际改为**建树后直接以新树为工作区启动**。落点：`parse_worktree` 的 `create` / `attach`
   合并为 `parse_worktree_binding`（按动词名分派，共用 `parse_mode_tail`）；`parse_mode_tail` 与顶层共用
  表驱动的 `scan_flags`（`FLAG_TABLE` 为唯一真值，白名单不再硬编码）；
  动词别名 `wt`=`worktree`、`c`/`a`/`l`/`rm`=`create`/`attach`/`list`/`remove` 在 `parse_worktree`
  入口先规范化成长名再走原解析路径，报错文案只呈现规范名（见 `docs/arch/cli-short-flags/context.md`）；
   `main` 里 `Create` 臂与 `Attach` 臂同样注入 `config.cwd` / 名字 / 路径；`run_worktree_early`
   只剩 `List` / `Remove`。两个必要的配套：
   - **告知行并入启动期提示**（`worktree_created_note` → `with_worktree_note`）而不是直写 stderr
     —— 起屏前的 stderr 会在退出 alt-screen 后变成主屏残渣（§5 输出三分）。
   - **非终端环境不启 TUI**（`tui_available()`）：`enable_raw_mode()` 在管道 stdio 下必失败，
     CI / 脚本里的 `create` 不能因此不可用 ⇒ 打印告知行 + 一句「未启动 TUI」后 `exit(0)`。
     `-p` / `--json` 不看 TTY，照常真跑。

## 已知限制

- **会话内换工作区不重扫 skill 目录**：`factory.catalogue` 是工作区无关量，`/resume` 重建 agent 时
  **不重新扫描 skill 根**（`assembly.rs:49-50,96-98`）。影响面仅限项目级 skill 段。
- **`SessionMeta.workspace` 只写不清**（`None` 不写）：`finalize_turn_meta` 仅在 `workspace` 为 `Some`
  时写入（`main.rs:664-666` / `631-633`）；若将来允许「同一会话退回共享工作区」，旧记录会残留。
- **`SessionMeta.cwd` 不参与工作区恢复**：它是会话归属目录的**只读记录**（首次写一次，
  `--resume` 不刷新），`--resume` / 启动期恢复**只读 `workspace`**。两个字段职责分离：把共享工作区
  记进 `workspace` 会触发一次无意义的「恢复」，把工作树路径记进 `cwd` 则会让外部工具把树内的
  会话归错目录。
- **`SubagentSetup::model_cache` 每次重建即重置**：`shared()` 新建一份
  `Arc::new(Mutex::new(HashMap::new()))`（`subagent.rs:245-260`）；`/resume` 换工作区重建时模型缓存清空，
  仅一次轻量重建，无正确性影响。
- **`prune` 重试在当前 git 下不可成功**：失败的 `worktree add -b` 会**留下同名分支**（实测），而 `prune`
  不删分支 ⇒ 重试必撞「分支已存在」。故集成测只钉**可观测的 prune 副作用**（失败后陈旧登记已被
  `git worktree prune` 从 git 清除，`worktree_cli.rs:922-962`），谓词本身由
  `is_stale_registration_tracks_registered_but_missing_dir` 覆盖（`worktree.rs:632-723`）。判据按**状态**
  （登记在、目录不在）而非匹配 git 的 stderr 文案（文案随版本 / locale 变，`worktree.rs:296-314`）。
- **`worktree remove` 的未知 `-` 开头 token 与多参报错**：`parse_worktree_remove` 接受 `<name> [--force]`（顺序无关），其余 `-x` 报未知参数、第二个裸词报不接受多个名字；不再像旧版那样把 `-p` 当名字传给 `validate_name`。
- **`create` 在非终端环境不启会话**：降级为纯建树（打印告知后 `exit(0)`），要进树得再跑
  `worktree attach <name>`。这是有意的 —— `enable_raw_mode()` 在管道 stdio 下必失败，不能因为
  「想顺手起会话」而让 CI / 脚本里的 `create` 不可用。`-p` / `--json` 不受此限（本就不起 TUI）。
- **首次 `attach` 首轮 prompt cache miss**：cwd 与 `<project_instructions path="…">` 都进提示词文本
  ⇒ 每棵树一份前缀（设计 §5.4，已知代价非缺陷）。
- **`create` 会真调 git、真建目录**：测试必须走 `crate::test_env::env_lock()` + `EnvRestore` 或
  **per-child env 注入**，并在临时 git 仓内跑（本仓此前零 git 调用）。

## 测试现状

- **全量**（2026-12-29）：`./scripts/par-test.sh` ⇒ 74 个测试二进制、3622 条用例；
  唯一红的是 `toolset::tests::prefix_fingerprint_is_anchored_and_stable` 的父表指纹
  （已知、待单独处理）。
- `tests/worktree_cli.rs`：**20 用例**（子进程 e2e，真起临时 git 仓）—— N1 建树+分支、N2 免起名唯一、
  N3 非 git 硬失败、N4 非法名、N5 list、N6 remove 留分支、F1 干净树直接 remove、N8 attach 降级
  不 panic、N9 退出行、A1 项目配置缺失警告、U3 四条（恢复到记录树 / 记录树失效 / 显式绑定优先）、
  U5-4a 陈旧登记 prune 副作用、U5-4b 树内取主仓根、U5-4c 无参 attach 的 0 棵 / 2 棵候选提示、
  U6 两条（`create -p` 真在新树里跑回合 —— 断言**请求体的系统提示**里 `Current working directory`
  就是新树；非终端 `create` 保持 headless 且不走到模型装配）、`remove` 脏树/`locked` 树均能删掉
  （M6）、落点落仓内且不进 `git status`（M1/M2）。
  用例全部经 **per-child env 注入**（不碰父进程 env），并套 60s `CHILD_TIMEOUT`（挂起即失败）。
- `app_loop.rs`：**5 条会话内 `/resume` 工作区用例**（`resume_switches_to_recorded_workspace_consistently`
  / `..._missing_recorded_workspace_keeps_current` / `..._without_recorded_workspace_returns_to_shared`
  / `..._without_workspace_stays_in_shared_silently` / `..._same_recorded_workspace_is_a_noop`）。
- `worktree.rs`：**12 条内联单测**（`auto_name` 唯一性、`validate_name`、`path_for` 落仓内且不含 HOME、
  `create_excludes_tree_from_repo_status`（幂等）、`remove_frees_dirty_and_locked_trees`、
  `host_git_never_runs_repo_config_fsmonitor`、`symlinked_worktree_parent_is_rejected`、
  `attach_target`、`is_stale_registration`、`create_error_hint_*`、`a_git_init_…`、错误 `Display`）。
- `assembly.rs`：1 条（同一工厂两个工作区 ⇒ 工具表恒 10 元而 `fixed_prompt_tokens` 随 cwd 变）。
- `meta.rs`：**1 条向后兼容用例**（无 `workspace` 键的旧首行仍可反序列化 ⇒ `None`）。

**测试基建修正**：`canonical()` 对**已删除**的路径不解析符号链接，加上 macOS `temp_dir()` 派生 `/var/…`
而 git 报告 `/private/var/…` ⇒ 两侧字面不等，曾使 prune 用例的 `is_stale_registration` 判据**空过**
（prune 不执行）。已统一：`Sandbox::new` 的 `base` 与相关单测的临时目录一律取 `canonical`
（`worktree_cli.rs:83-87` / `worktree.rs:635-644`）。

## 参考

- `docs/adr/0034-worktree-cli.md` — 决策记录（含 U4 修订）
- `docs/arch/worktree/{context,design,review}.md`
- `docs/design-plans/completed/2026-10-11-worktree.md`、`docs/exec-plans/completed/2026-10-11-worktree.md`
- `docs/design-final/runtime-resume.md` — `SessionPathHandle` 范式与启动期 `--resume` 的 as-built
