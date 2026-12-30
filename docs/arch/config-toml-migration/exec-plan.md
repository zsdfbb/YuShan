# 配置统一（config.toml + 收敛环境变量 + `/login` 配搜索 key）执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 单元 = 一个可独立验证的不变量 / 契约，不是「一个目录」。

## 上下文引用
参考设计计划：`docs/design-plans/2026-12-20-config-toml-migration.md`
上游设计：`docs/arch/config-toml-migration/design.md`（§2 落点、§3 数据流、§4 不变量 M1–M7、§12 阶段）

## 接口冻结（soft 依赖的前提）

- `ys_config::ConfigPaths::resolve(cli: Option<&Path>) -> ConfigPaths`；字段 `config` / `state` / `logs` / `sessions` / `fetched` / `bg` / `subagents` / `worktrees`（均为 `PathBuf`）。
- `ys_config::ConfigDocument::load(path) -> Self`、`.get(&[&str]) -> Option<&toml_edit::Item>`、`.set(table: &str, key: &str, value: &str)`、`.remove(table: &str, key: &str)`、`.save(path) -> Result<(), String>`（临时文件 + rename + 0600，保留注释/键序/未知键）。
- `ys_config::ensure_migrated(&ConfigPaths)` — 幂等；`.toml` 存在即跳过；失败只落日志。
- `ys_tools_web::WebConfig::set_search_config(&self, &WebSearchConfig)`；`WebConfig::backends(&self) -> Vec<Backend>`（快照）；`WebSearchConfig::key_specs() -> &'static [KeySpec]`（`KeySpec { field: &'static str, is_url: bool }`）。
- `Request::SetWebSearch { field: String, value: String }`（`value == ""` ⇒ 删除该键）。
- `ys_tool::ReadTool::with_result_budget(usize)`（`ReadTool::new(ws)` 保持默认预算）。
- CLI 新旗标：`ys-agent` 的 `--config <path>` / `--channel <name>` / `--model <name>`；`ys-weixin-channel` 的 `--config <path>`（透传）、`send --send-to <wxid>`。

## 基线
- **基线 ref**: `00872616e171f81b8dae889ecfef3a59f804f33f`（备份分支 `sw-backup/config-toml-migration`，原 HEAD `c1a101b`）· **工作区快照**: `.git/sw-snapshot-config-toml-migration.txt`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | 新叶子 crate `ys-config`：路径派生 / 单键写保注释 / 幂等迁移，零 `ys-*` 依赖 | `crates/ys-config/**`, `Cargo.toml` | — | L | deep |
| U2 | `ys-agent` 配置层读 TOML、凭证进 `[providers]`、状态进 `state.toml`、日志路径可注入、删 env 读点 | `apps/ys-agent/src/config.rs`, `apps/ys-agent/src/state.rs`, `apps/ys-agent/src/provider.rs`, `apps/ys-agent/src/logging.rs`, `apps/ys-agent/Cargo.toml` | U1(hard) | L | deep |
| U3 | 启动接线：`--config`/`--channel`/`--model` 旗标、路径全派生、日志槽装配期写入、`worktree` 继承 | `apps/ys-agent/src/main.rs`, `apps/ys-agent/src/assembly.rs`, `apps/ys-agent/src/subagent.rs`, `apps/ys-agent/src/worktree.rs`, `apps/ys-agent/src/help.rs` | U2(hard) | L | deep |
| U4 | 工具侧：`WebConfig` 共享槽可热换 + `KEY_SPECS`、`ReadTool` 预算注入、删 tools-basic 的 env 读点 | `adapters/tools-web/src/**`, `adapters/tools-basic/src/**`, `crates/ys-tool/src/truncate.rs`, `apps/ys-agent/src/toolset.rs` | U1(soft), U2(soft) | L | deep |
| U5 | `/login` 兼配搜索 key：`PromptKind::Login` 追加后端、`Request::SetWebSearch`、写盘即热生效 | `crates/ys-protocol/src/request.rs`, `crates/ys-tui-coding/src/**`, `apps/ys-agent/src/capabilities.rs`, `apps/ys-agent/src/app_loop.rs`, `apps/ys-agent/src/view.rs` | U2(soft), U4(hard) | L | deep |
| U6 | weixin 走 `--config`/`--send-to`/`--channel`；集成测试改隔离 HOME 的 `config.toml`；文档回写 | `apps/weixin-channel/**`, `apps/ys-agent/tests/**`, `AGENTS.md`, `README.md`, `apps/ys-agent/README.md`, `apps/weixin-channel/README.md` | U3(hard), U5(hard) | L | deep |

## 单元详情

### U1 — `crates/ys-config`（路径 / Document / 迁移）  [deep]
- **涉及文件**: `crates/ys-config/Cargo.toml`（新）、`src/{lib,paths,document,migrate}.rs`（新）、`Cargo.toml`（加成员）
- **不变量**: M1 迁移幂等；M2 注释/未知键/键序保留；M6 0600；`--config` 的父目录派生全部落点。
- **测试场景**: 迁移幂等（`.toml` 在则不写、`.json` 的 mtime 不变）；`.bak` 已存在时加时间戳不覆盖；半迁移（只有 `auth.json`）；
  单键写后 `[mcpServers.*]` 与 `#` 注释逐字保留；0600；`resolve(None)` 走 `$HOME/.yushan`、`resolve(Some(/tmp/x/config.toml))` 全部落 `/tmp/x`。
- **验证命令**:
  - `cargo test -p ys-config` — 期望全绿
  - `python3 scripts/lint-fn-length.py --paths crates/ys-config` — 期望通过
- **变异要求**: 删「目标 `.toml` 存在则跳过」⇒ 幂等用例红；把单键写换成整份 `toml::to_string` ⇒ 注释/未知键用例红；删 `set_permissions` ⇒ 0600 用例红。

### U2 — `ys-agent` 配置层（TOML 读取 / 凭证 / 状态 / 日志槽）  [deep]
- **涉及文件**: `apps/ys-agent/src/config.rs`、`state.rs`、`provider.rs`、`logging.rs`、`apps/ys-agent/Cargo.toml`
- **不变量**: M3 单条非法不连坐；凭证读写落 `config.toml` 的 `[providers]`；`state.toml` 取代 `state.json`；
  `logging::set_log_path` 后 `log()` 不再读 env/HOME；`Config::from_paths` 不再读任何 `YUSHAN_*`。
- **测试场景**: `max_rounds = "x"` + 合法 `[websearch]` 互不影响且日志恰一条；`save_auth`/`remove_auth` 写 `[providers]` 且保留注释；
  `state.toml` 读写 + 0600；`set_log_path` 后 `log()` 写该路径；无配置文件 ⇒ 全默认。
- **验证命令**:
  - `cargo test -p ys-agent --lib config::` — 期望全绿
  - `cargo test -p ys-agent --lib state::` / `provider::` / `logging::` — 期望全绿
  - `python3 scripts/lint-fn-length.py --paths apps/ys-agent/src/config.rs` — 期望通过
- **变异要求**: 把 `resolve` 改成整份 `Deserialize` 出错即丢弃 ⇒ M3 用例红；`log()` 改回读 env ⇒ 日志槽用例红；删 0600 ⇒ 权限用例红。

### U3 — 启动接线与旗标  [deep]
- **涉及文件**: `apps/ys-agent/src/{main,assembly,subagent,worktree,help}.rs`
- **不变量**: M5 `--config` 下 `~/.yushan` 零写入（含 `logging::log()` 这条无参路径）；`--config`/`--channel`/`--model` 在顶层、
  `-p`、`--json`、`worktree` 都生效；`worktree` 子命令继承新旗标；skills 根不变。
- **测试场景**: `parse_args` 四形态各认 `--config`/`--channel`/`--model`；`--config=/x` 形式报错提示空格形态；
  `sessions_dir`/`worktrees_dir`/`subagents_dir`/`log_path`/`state` 全来自 `ConfigPaths`；`channel` 由旗标而非 env 决定。
- **验证命令**:
  - `cargo test -p ys-agent --lib` — 期望全绿（含 parse_args 用例）
  - `python3 scripts/lint-fn-length.py --paths apps/ys-agent/src/main.rs` — 期望通过
- **变异要求**: 任一落点改回 `HOME` 拼接 ⇒ 路径派生用例红；`worktree` 分支漏并 `--config` ⇒ 该用例红。

### U4 — 工具侧：WebConfig 共享槽 + 预算注入 + 删 env  [deep]
- **涉及文件**: `adapters/tools-web/src/{lib,backends,search}.rs`、`adapters/tools-basic/src/{read,background,bash,launch}.rs`、
  `crates/ys-tool/src/truncate.rs`、`apps/ys-agent/src/toolset.rs`
- **不变量**: M4 `set_search_config` 后 `backends()` 立刻变化且 clone 出去的句柄可见；`KEY_SPECS` 由 `TABLE` 派生；
  `ReadTool::with_result_budget` 注入生效且不再读 env；tools-basic 不再读 `YUSHAN_BG_DIR` / `YUSHAN_KEEP_CD` / `YUSHAN_SANDBOX`。
- **测试场景**: `set_search_config` 前后 `backends()` 差异；`WebConfig::clone` 共享同一槽；`with_result_budget(1024)` 生效；
  `FetchedDir` 由外部传入（不再读 `YUSHAN_FETCHED_DIR`）。
- **验证命令**:
  - `cargo test -p ys-tools-web` — 期望全绿
  - `cargo test -p ys-tools-basic` — 期望全绿
  - `cargo test -p ys-tool` — 期望全绿
  - `python3 scripts/lint-fn-length.py --paths adapters/tools-web/src adapters/tools-basic/src` — 期望通过
- **变异要求**: `WebConfig` 退回值拷贝（无共享槽）⇒ M4 用例红；`with_result_budget` 忽略注入值 ⇒ 该用例红。

### U5 — `/login` 兼配搜索 key  [deep]
- **涉及文件**: `crates/ys-protocol/src/request.rs`、`crates/ys-tui-coding/src/{prompter,view,commands}.rs`、
  `apps/ys-agent/src/{capabilities,app_loop,view}.rs`
- **不变量**: M4 端到端：`/login` 选中搜索后端 → 填 key → `Request::SetWebSearch` → 写盘 + 更新内存 + `set_search_config`；
  空答案/Esc ⇒ `Cancelled` 且无 `Request`；写盘失败 ⇒ 内存与链不变。
- **测试场景**: `FakePrompter` 走成功与取消两条路径；`CodingView.search_backends` 填充（名字来自 `KEY_SPECS`）；
  `capabilities::set_websearch` 三处一致；`app_loop` 新臂分派。
- **验证命令**:
  - `cargo test -p ys-tui-coding prompter` — 期望全绿
  - `cargo test -p ys-agent --lib capabilities::` — 期望全绿
  - `cargo test -p ys-protocol` — 期望全绿
- **变异要求**: 选中搜索后端却不产出 `SetWebSearch` ⇒ 用例红；写盘失败仍改内存 ⇒ 该用例红。

### U6 — weixin 侧 + 集成测试 + 文档  [deep]
- **涉及文件**: `apps/weixin-channel/src/{config,bridge,cmd_send,main}.rs`、`turn/{argv,mod}.rs`、`apps/ys-agent/tests/**`、
  `AGENTS.md`、`README.md`、`apps/ys-agent/README.md`、`apps/weixin-channel/README.md`
- **不变量**: M7 源码不再读 `YUSHAN_*`（白名单 `YUSHAN_BENCH_*` / `YUSHAN_BASELINE_BIN`）；weixin 读 `[weixin].state_dir` /
  `[paths].sessions`，透传 `--config` / `--channel` / `--model`，`send --send-to`；集成测试改隔离 HOME 的 `config.toml`。
- **测试场景**: `ys-weixin-channel` 单测（argv 透传、send 目标、状态目录）；`ys-agent/tests` 全部改造后通过；
  `--config /tmp/x/config.toml` 下 `~/.yushan` 零写入；「设了 `YUSHAN_API_KEY` 也不生效」反证用例。
- **验证命令**:
  - `cargo test -p ys-weixin-channel` — 期望全绿
  - `./scripts/par-test.sh` — 期望全绿
  - `rg -n 'YUSHAN_' apps crates adapters -g '!**/tests/**'` — 期望只剩 `YUSHAN_BENCH_*` / `YUSHAN_BASELINE_BIN`
- **变异要求**: 任一落点改回 env 读取 ⇒ 静态断言红；反证用例里让 env 生效 ⇒ 该用例红。
