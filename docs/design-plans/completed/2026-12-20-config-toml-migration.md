# 配置统一（config.toml + 收敛环境变量 + `/login` 配搜索 key）设计计划

> 上游设计：`docs/arch/config-toml-migration/{context,design,review}.md` + `docs/adr/0084-config-toml-and-env-removal.md`
> 本文件只记「要建什么、怎么验」，不做设计论证（论证见 design.md §8）。

## 背景

- 现状三份文件（`config.json` / `auth.json` / `state.json`）+ 约 20 个 `YUSHAN_*` 环境变量；
  搜索 key 只能手写 `config.json` 且**启动期冻结**（改完要重启）。
- 用户决定：能用 TOML 就不用 JSON；能不保留 env 就不保留；配置文件优先；`--config <path>` 指定临时配置；
  `state.toml` 独立；首次启动自动迁移留 `.bak`；`ys-weixin-channel` 一并改；复用 `/login` 不新增命令。

## 设计

1. **`crates/ys-config`**（新叶子 crate，零 tokio、只依赖 `serde`/`toml_edit`）：
   - `ConfigPaths::resolve(cli_config)`：`config.toml` / `state.toml` / logs / sessions / fetched / bg / subagents / worktrees
     全部从 `--config` 的父目录（否则 `$HOME/.yushan`）派生。
   - `ConfigDocument`：`toml_edit::DocumentMut` 封装，读-改-写单键，**保留注释/键序/未知键**；`save()` 临时文件 + rename + 0600。
   - `ensure_migrated(&paths)`：`config.toml` 缺且 `config.json`/`auth.json` 在 ⇒ 转写（auth 进 `[providers]`）并改名 `*.bak`；
     `state.toml` 同理；`.toml` 已存在即跳过（幂等）；失败只落日志不阻断。
2. **`apps/ys-agent`**：
   - `Config::from_paths(paths)` 取代 `from_env()`；域校验 `resolve(&doc)` 留在 `config.rs`（沿用 `parse_user_config` 逻辑，只换解析器）。
   - 凭证读写进 `config.toml` 的 `[providers.<name>]`（`ProviderRegistry`）；`state.toml` 取代 `state.json`。
   - `--config` / `--channel` 新旗标（顶层 / `-p` / `--json` / `worktree` 都认）。
   - 删除全部 `YUSHAN_*` 读点；`logging::set_log_path(path)` 进程级槽取代 `YUSHAN_LOG_DIR`；
     `read_result_budget` 改由 `ReadTool::with_result_budget(usize)` 注入。
3. **`/login` 配搜索 key**：`PromptKind::Login` 选项追加搜索后端（名字取自 `tools-web` 的 `KEY_SPECS`）；
   `Request::SetWebSearch { field, value }`；`WebConfig.backends` 改 `Arc<RwLock<Vec<Backend>>>` 共享槽，写入即热生效。
4. **`apps/weixin-channel`**：`--config` / `--channel` / `--send-to` / `--model`；读 `[weixin].state_dir` / `[paths].sessions`；
   删 `YUSHAN_SESSIONS_DIR` / `YS_WEIXIN_CHANNEL_STATE_DIR` / `YUSHAN_WEIXIN_*` / `YUSHAN_MODEL` 的 env 读取。

## 涉及文件

- 新增：`crates/ys-config/{Cargo.toml,src/{lib,paths,document,migrate}.rs}`
- 修改（ys-agent）：`src/{config,provider,state,logging,main,capabilities,app_loop,view,toolset,assembly,subagent,worktree,help}.rs`
- 修改（其它 crate）：`crates/ys-protocol/src/request.rs`、`crates/ys-tui-coding/src/{prompter,view,commands}.rs`、
  `crates/ys-tool/src/truncate.rs`、`adapters/tools-web/src/{lib,backends,search}.rs`、
  `adapters/tools-basic/src/{read,background,bash,launch}.rs`
- 修改（weixin）：`apps/weixin-channel/src/{config,bridge,cmd_send,main}.rs`、`turn/{argv,mod}.rs`
- 修改（测试/文档）：`apps/ys-agent/tests/*`、`apps/weixin-channel/tests/*`、`Cargo.toml`、`AGENTS.md`、`README.md`、
  `apps/ys-agent/README.md`、`apps/weixin-channel/README.md`、`docs/design-final/{coding-agent-tui,tools-web,ys-weixin-channel}.md`

## 测试策略

### 测试合同（Phase 3 审查依据）

#### N1: 迁移幂等 + `.bak` 不覆盖
- **验收方法**: `cargo test -p ys-config` 中 `migrate` 用例 — 期望 `config.toml` 已存在时二次调用不改写；已有 `.bak` 时新备份带时间戳
- **优先级**: 必测
- **验收人**: review subagent

#### N2: 未知键 / 注释 / 键序保留
- **验收方法**: `cargo test -p ys-config` 中 `document` 用例 — 单键写后 `[mcpServers.*]` 与 `#` 注释逐字仍在
- **优先级**: 必测
- **验收人**: review subagent

#### N3: 单条非法不连坐
- **验收方法**: `cargo test -p ys-agent config` — `max_rounds = "x"` 与合法 `[websearch]` 共存 ⇒ 前者丢 + 一条日志，后者生效
- **优先级**: 必测
- **验收人**: review subagent

#### N4: 搜索 key 热生效
- **验收方法**: `cargo test -p ys-tools-web`（`set_search_config` 后 `backends()` 立刻变化且 clone 句柄可见）
  + `cargo test -p ys-tui-coding prompter`（FakePrompter 选中搜索后端产出 `SetWebSearch`；Esc ⇒ 取消）
  + `cargo test -p ys-agent capabilities`（写盘 + 内存 + `set_search_config` 三处一致）
- **优先级**: 必测
- **验收人**: review subagent

#### N5: `--config` 路径派生、`~/.yushan` 零写入
- **验收方法**: `cargo test -p ys-agent --test config_cli` — 用 `--config /tmp/x/config.toml` 跑一次 `-p`，断言 `$HOME/.yushan` 不存在/未变
- **优先级**: 必测
- **验收人**: review subagent

#### N6: 0600 权限
- **验收方法**: `cargo test -p ys-config` — 写入后 `mode & 0o777 == 0o600`
- **优先级**: 必测
- **验收人**: review subagent

#### N7: 无 env 依赖
- **验收方法**: `rg -n 'env::var\("YUSHAN_|env::var_os\("YUSHAN_|YUSHAN_[A-Z_]+_ENV' apps crates adapters -g '!**/tests/**' -g '!*test*'` — 只剩 `YUSHAN_BENCH_*` / `YUSHAN_BASELINE_BIN`
  且 `cargo test -p ys-agent --test config_cli` 有「设了 `YUSHAN_API_KEY` 也不生效」反证用例
- **优先级**: 必测
- **验收人**: review subagent

#### 护栏: 既有行为保持不变
- **验收方法**: `./scripts/par-test.sh` 全绿；`python3 scripts/lint-fn-length.py` 通过
- **优先级**: 必测
- **验收人**: orchestrator

### 测试框架与命令
- 单元：`cargo test -p ys-config` / `-p ys-agent` / `-p ys-tools-web` / `-p ys-tui-coding` / `-p ys-weixin-channel`
- 全量：`./scripts/par-test.sh`（含函数长度 lint）
- 函数长度：`python3 scripts/lint-fn-length.py`

## 波及文档

- `AGENTS.md`（环境变量清单 / `config.json` 表述）、`README.md`、`apps/ys-agent/README.md`、`apps/weixin-channel/README.md`
- `apps/ys-agent/src/help.rs`（`--help` 的 env 段改配置文件段）
- `docs/design-final/{coding-agent-tui,tools-web,ys-weixin-channel}.md`（回写 as-built）

## 风险与注意事项

- **测试改造量最大**：`apps/ys-agent/tests` 有 218 处 `YUSHAN_*`；改造方式统一为「写隔离 HOME 下的 `config.toml`」，
  少用 `--config`（`--config` 留给专门用例）。
- **`logging` 槽**：设计写 `OnceLock`，但测试需要可重设 ⇒ 用 `RwLock<Option<PathBuf>>`，文档约定「装配期写一次」。
- **`worktree` 子命令**：新旗标必须并进 `parse_worktree` 的继承点（现只并 `debug`/`no_sandbox`）。
- **`YUSHAN_WEIXIN_STATE_DIR` 是死注入**（全仓无读取方）⇒ 直接删，不进 `[weixin]`。
- **`--send-to` 属 `ys-weixin-channel send`**（不是 ys-agent）；`--model` / `--channel` 是 ys-agent 新旗标。
- 迁移失败不得阻断启动；`.toml` 存在即不碰 `.json`。
