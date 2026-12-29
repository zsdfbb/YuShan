# 配置统一（`config.toml` + 删环境变量 + `/login` 配搜索 key）— As-built

> 性质：**实际建成记录**。设计见 `docs/arch/config-toml-migration/design.md`（含 context / review），
> 执行过程见 `docs/exec-plans/completed/2026-12-20-config-toml-migration.md`。日期：2026-12-20。

## 一句话

`ys-agent` 与 `ys-weixin-channel` 的配置统一到 **`~/.yushan/config.toml`**（TOML，0600），
运行态独立成 **`state.toml`**；**全部 `YUSHAN_*` 环境变量删除**（`--config <path>` 取代目录类 env）；
首次启动把旧 `config.json` / `auth.json` / `state.json` 自动迁成 TOML 并保留 `*.json.bak`；
`/login` 选择器里新增各搜索后端（键表由 `KEY_SPECS` 派生），填完 key **立即生效**（不重启）。

## 产物

| 文件 | 内容 | 权限 |
|---|---|---|
| `~/.yushan/config.toml` | 配置 + 凭证（`[providers.<name>]`）+ 目录（`[paths]`）+ 日志档（`[logging]`）+ 运行态（`[runtime]`）+ 搜索（`[websearch]`）+ `[weixin]` + 用户原有段 | 0600 |
| `~/.yushan/state.toml` | `last_active_provider` / `last_active_model` / `theme` | 0600 |
| `~/.yushan/websearch-quota.json` | websearch 月度配额与 429 冷却的记账（ADR-0086；`ConfigPaths.quota`） | 0600 |
| `~/.yushan/*.json.bak` | 迁移后的旧文件（`config.json` / `auth.json` / `state.json`） | 原名保留 |

段与键（除新增的 `[providers]` / `[paths]` / `[logging]` / `[runtime]` / `[weixin]`）与旧 `config.json` 逐字一致；
未知段/键与注释由 `toml_edit` 单键编辑原样保留；一条非法值只丢该条 + 落日志（不整份报错）。

**`[websearch]` 三个月度额度键（ADR-0086，2026-12-22）**：`tavily_monthly_limit`（缺省 1000）/
`yuanbao_monthly_limit`（缺省 0 = 不限；免费 2000 次后 4 元/1000 次）/ `deepseek_monthly_limit`（缺省 0 = 不限；5 元/1000 次）；`0` = 不限。
解析走 `sanitize_uint(min = 0)`（负数 / 小数 / 字符串只丢该条），进 `WebSearchConfig` → `Backend.cap`。
三键只在 `init` 模板的**注释块**里列出（`LIMIT_SPECS`，形如 `# tavily_monthly_limit = 1000`，并提示贴进
已有的 `[websearch]` 段）——**绝不进生效行**（否则 `init` 后默认变 `= 0` 即全不限）。`ConfigPaths.quota` =
`<root>/websearch-quota.json`（`--config` 时同目录派生，不受 `[paths]` 覆盖）。

## 落点

```
crates/ys-config/             新叶子 crate（零 tokio、不依赖任何 ys-*）
├── src/paths.rs              ConfigPaths::resolve / from_root / with_config_file / apply_overrides
├── src/document.rs           ConfigDocument（load/parse/to_json/get_*/set_*/remove/save 原子写 0600）
└── src/migrate.rs            ensure_migrated：config.json + auth.json → config.toml；state.json → state.toml

apps/ys-agent/src/
├── config.rs                 Config::blank / from_paths；load_user_config 走 ConfigDocument；
│                             新增 [runtime] / [logging] 字段与取值器；set_websearch_key（写盘失败不改内存）
├── state.rs                  StateStore → state.toml（with_path）
├── provider.rs               save_auth/load_auth/remove_auth 读写 [providers.<name>]
├── logging.rs                进程级 LOG_DIR_SLOT（set_log_dir / resolve_log_dir）
├── debug_log.rs              进程级 DEBUG_SLOT（set_debug_config / ArgsMode）
├── help.rs                   帮助文案：配置文件段名 + 新旗标（不再列环境变量）
└── main.rs                   --config / --channel / --model；init_startup_paths_and_config 启动序列

adapters/tools-web/src/lib.rs WebConfig.backends 改 Arc<RwLock<..>>（热生效）；degraded_hint 指 config.toml
adapters/tools-basic/src/*    with_result_budget / with_spill_root 注入（不再读 env）

crates/ys-protocol/src/request.rs   Request::SetWebSearch { field, value }
crates/ys-tui-coding/src/{prompter,view,lib}.rs  Login 选择器含 `search: <name>`；SearchBackendEntry

apps/weixin-channel/src/{config,main,bridge,cmd_send}.rs + turn/{argv,mod}.rs
                              --config / --model 旗标 + send --send-to；argv 固定传 --channel weixin；
                              读 [weixin].state_dir / [paths].sessions
```

## 启动序列（`main.rs`）

`parse_args → ConfigPaths::resolve(--config) → ensure_migrated → apply_overrides([paths]) →
set_log_dir → Config::from_paths → set_debug_config([logging])`

- `--config <path>`：该文件即 `config.toml`；**state / logs / sessions / fetched / bg / subagents / worktrees
  全随它的父目录派生**（`[paths].worktrees` 只是一个可解析的派生值，**不再决定**受管 worktree 的落点 ——
  它们现在恒在 `<repo>/.yushan/worktree/<名>`）。`--config=<path>` 这种 `=` 形态被明确报错（提示空格形态）。
- `--config` **不改** skill / agent / memory 扫描根（恒 `<cwd>/.yushan/*` + `<HOME>/.yushan/*`），
  也不改 weixin 状态目录默认值 `~/.ys-weixin-channel`（只由 `[weixin].state_dir` 覆盖）。
- `[paths]` 只收**绝对路径**；未给 / 相对路径 ⇒ 该键忽略并记一行日志。

## `ys-agent init`（生成 / 补齐配置）

默认启动**不会**生成 `config.toml`；只有显式 `ys-agent init` 才写。位置：`main.rs` 的 `Mode::Init`，
与 `--help` / `--version` 同一早退点（不建 runtime、不读凭证、不写日志，无凭证也能跑）。

- **文件不存在**：写出模板（0600）：`[websearch]` 三个 **空** key（`tavily_key` / `yuanbao_key` / `deepseek_key`，空串 = 未配置，行为与缺键等价）+ 两块注释：
  顶层键排在文件最前（`# >>> yushan init: 顶层键 … # <<<`）、分组可选项排在末尾（`…: 分组`）——
  这个位置是**必须的**：顶层键的 `# key = v` 若落在文件末尾，取消注释后会变成最后一个 `[section]` 的键。
   模板默认值全部取自代码常量（`CompactPolicy::default()` / `ModelRetryConfig::default()` / `DEFAULT_*`），不手抄。
- **文件已存在**：只补缺失的 `[websearch]` 键与缺失的可选项注释行，**不覆盖任何已有值**；
  注释、键序、未知段（如 `[mcpServers.*]`）保留（`toml_edit` 单键编辑）。重跑先剥旧注释块再按当前配置重算，
  故幂等（没变化时**不写盘**）。段头已在文件里时只提示「把下面的键贴进该段」，不再列 `# [section]`。
- 现有文件不是合法 TOML ⇒ 报错、非零退出、**一字不改**；多余参数（非公共 flag）拒绕。

落点：`apps/ys-agent/src/init.rs`（模板 + `run`）、`Mode::Init` / `parse_init_args` / `print_early_mode`（`main.rs`）、
`ConfigDocument::save_if_missing`（`crates/ys-config/src/document.rs`，`create_new` 防并发覆盖，0600）。

## `/login` 兼配搜索 key

`PromptKind::Login` 的选项 = provider 名 + 各家 `search: <name>`（由 `KEY_SPECS` 派生）；选中 `search: …` 即问值，
产出 `Request::SetWebSearch { field, value }`，由
`capabilities::set_websearch(config, web, field, value)` 写 `config.toml` 的 `[websearch]` +
更新内存 + 调 `WebConfig::set_search_config`（装配期克隆出去的工具同样可见）。
写盘失败只报 `Warning`，**内存与后端链不变**。

## 迁移（`ensure_migrated`）

首次启动（目标 `.toml` 不存在且旧 `.json` 存在）：
`config.json` + `auth.json` → `config.toml`（凭证进 `[providers.<name>]`）；
`state.json` → `state.toml`；旧文件改名 `*.json.bak`（已有备份加时间戳，不覆盖）。
幂等：`.toml` 存在就跳过，不再碰 `.json`；任一步失败只落日志、保留旧文件、按「无配置」继续启动。

## 测试与守卫

- `crates/ys-config`：20 个单测（路径派生 / 单键编辑保注释与未知键 / 迁移幂等与 `.bak` / 0600）。
- `apps/ys-agent`：745 个 bin 单测 + 19 个集成测试文件全绿（`./scripts/par-test.sh` 71 个测试二进制全过）；新增 `tests/config_cli.rs`：
  M5（`--config` 下 `~/.yushan` 零写入，派生落点在 `--config` 父目录）、
  M7 反证（设 `YUSHAN_*` 不生效）、M7 静态断言（源码不再有 `env::var("YUSHAN_…")`，白名单 `YUSHAN_BENCH_*`）。
- `ys-agent init`（新增 `tests/init_cli.rs` 8 条 + `init.rs` 2 条单测）：模板含全部可配置项锚点 / 0600 / 幂等 / 
  只补缺失键不覆盖（注释·值·未知段保留）/ 非法 TOML 拒改 / 无凭证可跑 / **默认启动不得生成**（`--json` 后 config 仍不存在）/ 多余参数拒绕；
  单测：模板里**唯一生效行**是 `[websearch]` 三空 key；可选行取消注释后逐行都是合法 TOML。
- 变异验证（已恢复）：日志槽回退、单条非法连坐、0600 删除、`worktree` 漏并 `--config`、
  prompt 选中搜索后端不出 `SetWebSearch`、写盘失败仍改内存、weixin argv 漏 `--config`。

## 与设计的偏差

- 设计写「`logging::init(paths.log_file)` 写进程级 `OnceLock`」；实现为 `LOG_DIR_SLOT: RwLock<Option<LogDir>>`
  （需在测试里可反复改写 / 恢复，`OnceLock` 做不到；`LogDirSource` 判 Override/Default 供清理策略）。
- 设计写 `[providers]` 的凭证「`Config::from_paths` 填回 `api_base`/`api_key`」；
  实现**只** `registry.load_auth()`，`config.api_base`/`api_key` 由 `resolve_model_from_meta`
  的档 4（首个有凭证的 provider）经 `apply_model_choice` 填回。
- `ys-agent/src/config.rs` 的 `RawUserConfig` **没有**顶层 `model` 字段（设计里也没有）——
  模型名来自 `[providers.<name>].model`、`state.toml` 或 `--model`。
- `ys-weixin-channel` 自己的状态文件仍是 `state.json`（本次只迁 `~/.yushan` 下三份），未改。
