# 配置统一（config.toml + 收敛环境变量 + /login 配搜索 key）— 架构上下文

> 性质：arch-explore 产出（需求澄清阶段）。
> 日期：2026-12-20
> 关联：ADR-0083（websearch 进 config.json）、ADR-0081、`docs/design-final/coding-agent-tui.md` §11 / §21

## 概述

把分散在「三份文件 + 二十余个环境变量」里的配置收敛到**一份 `~/.yushan/config.toml`**，并让 `/login` 能配搜索后端（复用既有交互，不新增命令）。

## 现有架构

### 配置来源总览（现状）

| 来源 | 位置 | 内容 | 写者 | 权限 |
|---|---|---|---|---|
| 用户配置 | `~/.yushan/config.json` | `context_window`(map) / `compaction{trigger_ratio,keep_ratio}` / `max_rounds` / `max_turn_duration_secs` / `context_cap_tokens` / `batch_nudge_at_tool_calls` / `soft_round_advice_at` / `stream_interrupt_retries` / `follow_up_on_commit` / `memory` / `sandbox` / `model_retry{3}` / `model_timeout{2}` / `websearch{5}` | 用户手写；app 仅一处写（`set_context_window_override`，ADR 铁律「用户写、app 只读」） | 默认 |
| 模型凭证 | `~/.yushan/auth.json` | `{ provider → { api_base, api_key, model } }` | app（`/login`、`/logout` 经 `ProviderRegistry::save_auth/remove_auth`） | 0600 |
| 运行态 | `~/.yushan/state.json` | `last_active_provider` / `last_active_model` / `theme` | app（`StateStore::save`） | 0600 |
| 目录类 | `~/.yushan/{logs,sessions,subagents,fetched,worktrees,skills}` | 落盘产物与扫描根 | 运行期 | 默认 |
| 微信通道 | `~/.ys-weixin-channel`（`YS_WEIXIN_CHANNEL_STATE_DIR` 可覆盖） | bot token / 状态 | `ys-weixin-channel` 自己 | — |

说明：本机 `~/.yushan/config.json` 里还有 `mcpServers` 键（当前 app 不解析，属未知键；`parse_user_config` 对未知键不报错）。任何迁移实现都必须保留未知键。

### 环境变量清单（生产代码，去重）

| 变量 | 读取点 | 现状语义 | 可否进配置文件 |
|---|---|---|---|
| `YUSHAN_API_BASE` / `OPENAI_API_BASE` | `config.rs:281` | 模型端点；`/login` 的 base 回退之一 | 与 `auth.json` 重复 |
| `YUSHAN_API_KEY` / `OPENAI_API_KEY` | `config.rs:284` | 模型凭证（env 直连，不写 auth） | 同上 |
| `YUSHAN_MODEL` | `config.rs:288` | 模型名（覆盖 meta/首个有凭证者） | 可 |
| `YUSHAN_REASONING_EFFORT` | `config.rs:293` | 思考档位默认值 | 可（`config.json` 目前无此键） |
| `YUSHAN_SANDBOX` | `tools-basic/src/launch.rs:285`、`config.rs::configured_sandbox` | 沙箱档位，**压过** `config.json` 的 `sandbox` | 已有同义键 |
| `YUSHAN_FOLLOW_UP_ON_COMMIT` | `config.rs:455` | 压过 `config.json` 的 `follow_up_on_commit` | 已有同义键 |
| `YUSHAN_MEMORY` | `config.rs:475` | 压过 `config.json` 的 `memory` | 已有同义键 |
| `YUSHAN_LOG_DIR` | `logging.rs:26` | 日志目录覆盖 | 可 |
| `YUSHAN_SESSIONS_DIR` | `main.rs:1488`、`weixin-channel/config.rs` | 会话目录覆盖 | 可 |
| `YUSHAN_FETCHED_DIR` | `tools-web/src/lib.rs:81` | webfetch 落盘目录（须绝对路径） | 可 |
| `YUSHAN_BG_DIR` | `tools-basic/src/background.rs:22` | 后台命令落盘根 | 可 |
| `YUSHAN_SUBAGENTS_DIR` | `subagent.rs:536` | 子 agent 产物目录 | 可 |
| `YUSHAN_WORKTREES_DIR` | `worktree.rs:70` | 受管工作树父目录 | 可 |
| `YUSHAN_DEBUG` / `YUSHAN_DEBUG_ARGS` | `debug_log.rs:21,23` | 结构化日志开关 / 参数摘要档位 | 可 |
| `YUSHAN_CHANNEL_CAPACITY` | `main.rs:517` | 事件信道容量 | 可 |
| `YUSHAN_WORKER_THREADS` | `main.rs:535` | tokio worker 线程数 | 可 |
| `YUSHAN_RESULT_BUDGET_BYTES` | `ys-tool/src/truncate.rs:15` | 工具结果字节预算 | 可 |
| `YUSHAN_CHANNEL` | `config.rs:25`（`channel_from_env`） | 会话所属信道（weixin 桥注入） | **运行期注入，不应进配置** |
| `YUSHAN_MAIN_THINKING` | `config.rs:38` | A/B 开关，仅 `off` 生效 | 实验开关，保留 env 或删除 |
| `YUSHAN_KEEP_CD` | `tools-basic/src/bash.rs:480` | 旧行为兼容开关 | 可删 / 进配置 |
| `YUSHAN_WEIXIN_SEND_TO` / `YUSHAN_WEIXIN_STATE_DIR` / `YS_WEIXIN_CHANNEL_STATE_DIR` | `weixin-channel` | 通道专用 | 属另一个二进制，另议 |
| `YUSHAN_BENCH_*` / `YUSHAN_BASELINE_BIN` | 测试与基准 | 仅测试/基准期 | 不进配置 |

另：`HOME` / `USERPROFILE` / `PATH` / `LANG` 等系统变量不算配置源。

### 模块边界

- `apps/ys-agent/src/config.rs`：`Config`（运行期镜像）+ `RawUserConfig`（serde 原始形态）+ `parse_user_config` 逐项校验；**唯一写路径** `set_context_window_override`（读 `Value` → 改单键 → 整份写回）。
- `apps/ys-agent/src/provider.rs`：`ProviderRegistry`，含 `auth.json` 读写（原子性 / 0600）。
- `apps/ys-agent/src/state.rs`：`StateStore`（`state.json`）。
- `apps/ys-agent/src/{logging,worktree,subagent}.rs`、`main.rs`、`adapters/*`：各自直接读自己的环境变量与路径。
- `adapters/tools-web`：`WebSearchConfig` / `WebConfig`（启动期 `from_config` 冻结后端链）。
- `crates/ys-tui-coding/src/prompter.rs`：`Prompter` trait + `resolve_prompt`，`/login` 问答的纯决策层。
- `crates/ys-protocol/src/request.rs`：`Request` 枚举（UI → app 唯一能力平面）。

### 核心抽象

- `Config::from_env()`（名字即暗示当时选择：配置主要从 env 来）
- `UserConfig`（`config.json` 解析结果，含 `WebSearchConfig`）
- `ProviderRegistry::load_auth / save_auth / remove_auth`（`auth.json`）
- `AppState`（`state.json`）
- `WebConfig`（冻结的搜索后端链）
- `Prompter` / `PromptKind` / `PromptOutcome`（TUI 交互决策）
- `Request::Login { provider, api_key, api_base }`

### 关键数据流

1. 启动：`parse_args` → `Config::from_env()`（读 env）→ `load_auth()`（读 `auth.json`）→ `load_user_config(path)`（读 `config.json`）→ `build_factory`（`WebConfig::from_config(config.websearch())`、`configured_sandbox()` 再次直读 `config.json`）。
2. `/login`：TUI `resolve_prompt(PromptKind::Login)` → `Request::Login` → `app_loop::handle_login` → 拉 `/v1/models` → `capabilities::login` → `ProviderRegistry::save_auth`（写 `auth.json`）+ `wiring.set_model` + `state.json`。
3. `/context <n>`：`capabilities::set_context_window` → `Config::set_context_window_override`（读盘改单键写回 `config.json`）。
4. `websearch` 调用：`WebSearchTool` 持有启动期冻结的 `WebConfig`，`backends()` 为空时返回「未配置后端」错误。
5. weixin 桥：以子进程方式起 `ys-agent --json`，通过 env 注入 `YUSHAN_CHANNEL`、`YUSHAN_API_*`、`YUSHAN_MODEL` 等。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| `serde_json` | `config.json` / `auth.json` / `state.json` / 工具参数 | workspace 既有 | — |
| `toml` | 仅 `crates/ys-seabox/Cargo.toml:37` 声明 | 0.8 | 已在 `Cargo.lock`，为 workspace 现成依赖 |

## 约束

- **技术**：`ys-protocol` 零 tokio；`ys-tui-coding` 不依赖 `ys-runtime`；crate 间不能互引（`adapters/tools-web` 不依赖 `ys-agent`）。
- **配置语义**：单条非法只丢该条 + 落日志，绝不因一处写错让整份配置失效（既有铁律）；未知键必须保留（本机就有 `mcpServers`）。
- **「用户写、app 只读」**：目前 app 唯一写路径是 `/context`；若 `/login` 开始写搜索 key，需要同步订正这条约定与其文档。
- **测试隔离**：进程级 env 必须先 `env_lock()` + `EnvRestore`；临时目录含 `process::id()` + 原子序号；测试不得依赖本机 env（现有测试大量靠 env 注入隔离 → 收敛 env 会牵动测试基础设施）。
- **权限**：`auth.json` / `state.json` 现为 0600；合并进单一配置文件后，整份文件的权限等级必须高于现状（含明文 key）。
- **依赖**：新增 `toml` 依赖到 `ys-agent`（workspace 已有 0.8）。
- **演进**：已有用户的 `config.json` / `auth.json` / `state.json` 必须可读（迁移方案待定）。

## 需求范围

### 范围内

- 配置格式改 `config.toml`（单文件承载所有可配项：「能用一份配置文件解决就用一份」）。
- 收敛环境变量：能用配置文件替代的就进配置文件。
- 复用 `/login` 配置搜索 key（不新增命令）。
- 迁移 / 向后兼容策略（待确认）。

### 范围外（明确不做的）

- 不改任何配置项的语义、默认值（除迁移形态）。
- 不引入热重载（重启生效），除非明确要求。
- 不动 `ys-weixin-channel` 的独立状态目录（另一个二进制），除非被要求纳入。
- 不动仅测试/基准使用的 `YUSHAN_BENCH_*` 等。

### 关键场景

- 场景 1：新用户在 TUI 里 `/login` 选搜索后端 → 填 key → 立刻生效且重启后仍生效。
- 场景 2：老用户从 `config.json` 升级：现有配置与凭证不丢。
- 场景 3：用户在 `config.toml` 里手写注释与未知键，app 写配置时（`/context`、`/login`）不破坏注释/未知键。
- 场景 4：CI / 无 `~/.yushan` 环境下（`-p` / `--json`）依然能用 env 或文件提供凭证。

## 澄清结果（2026-12-20 用户确认）

1. **能使用 TOML 就不使用 JSON** —— `config.json` / `auth.json` / `state.json` 全部改为 TOML。
2. **能不保留环境变量就不保留** —— 凡能由配置文件承担的 `YUSHAN_*` 一律移除，不再保留 env 层。
3. **配置文件优先** —— 若仍有必须留的 env，冲突时以配置文件为准；并提供 `--config <path>` 指定临时配置文件（CI / 多环境用）。

### 据此确定的方向（待 arch-design 细化）

- **单一配置文件 `~/.yushan/config.toml`**：承载用户配置 + 凭证（原 `config.json` 的段全部迁入，原 `auth.json` 的 `{provider → {api_base, api_key, model}}` 迁入为 TOML 表），因含密钥，整份文件权限 0600。
- **`state.toml`**（原 `state.json`）是否并入同文件留待设计权衡：它是机器高频写的运行态（`theme` / `last_active_*`），并入会每次写状态都重写含密钥的文件。
- **写配置保留注释与未知键**：仓库已有 `toml 0.8`（传递依赖 `toml_edit 0.22`），程序写配置用 `toml_edit` 做单键编辑，避免丢用户注释与未识别键（本机 `config.json` 里就有 `mcpServers`）。
- **环境变量收敛清单**（按「能删就删」）：
  - 删除：`YUSHAN_API_BASE`/`OPENAI_API_BASE`、`YUSHAN_API_KEY`/`OPENAI_API_KEY`、`YUSHAN_MODEL`、`YUSHAN_REASONING_EFFORT`、`YUSHAN_SANDBOX`、`YUSHAN_FOLLOW_UP_ON_COMMIT`、`YUSHAN_MEMORY`、`YUSHAN_LOG_DIR`、`YUSHAN_SESSIONS_DIR`、`YUSHAN_FETCHED_DIR`、`YUSHAN_BG_DIR`、`YUSHAN_SUBAGENTS_DIR`、`YUSHAN_WORKTREES_DIR`、`YUSHAN_DEBUG`、`YUSHAN_DEBUG_ARGS`、`YUSHAN_CHANNEL_CAPACITY`、`YUSHAN_WORKER_THREADS`、`YUSHAN_RESULT_BUDGET_BYTES`、`YUSHAN_KEEP_CD`、`YUSHAN_MAIN_THINKING`、`YUSHAN_CHANNEL`（改为 `--channel <name>` 旗标，weixin 桥改传旗标）。
  - 保留（系统变量，不是本项目的配置）：`HOME` / `USERPROFILE` / `PATH` / `TMPDIR` / `LANG` / `USER`。
  - 仅测试/基准使用、不属产品配置：`YUSHAN_BENCH_*`、`YUSHAN_BASELINE_BIN`、`YUSHAN_WEIXIN_*`（另一二进制，另议）。
- **`--config <path>`**：指向一份临时配置文件（不落默认位置），用于 CI / 多环境；配置文件优先级高于任何残留 env。
- **迁移**：旧 `config.json` / `auth.json` 首次启动可读并转写为 TOML（是否留 `.bak` 待设计定）。
- **搜索 key**：仍在 `[websearch]` 段（`searxng_url` / `deepseek_key` / `tavily_key` / `bocha_key` / `firecrawl_key`），由 `/login` 写入并热生效（复用既有 `Prompter` 交互，不新增命令）。

## 未澄清问题（已全部拍板，2026-12-20）

- [x] `state.json` → 独立 `state.toml`（不并入 `config.toml`）—— 用户「按建议」。
- [x] 迁移：首次加载时把 `config.json` / `auth.json` 转写为 TOML，旧文件留 `.bak` —— 用户「按建议」。
- [x] `ys-weixin-channel` 一并修改：`YS_WEIXIN_CHANNEL_STATE_DIR` / `YUSHAN_WEIXIN_*` / `YUSHAN_SESSIONS_DIR` 等收敛进统一配置与 `--config`；桥给 `ys-agent` 的 `YUSHAN_CHANNEL` 改传 `--channel`。
- [x] `YUSHAN_CHANNEL` → `--channel <name>`；`YUSHAN_API_BASE`/`YUSHAN_API_KEY`/`YUSHAN_MODEL` 也删除，改由配置文件 / `--config` 供给。

## 后续建议

- 进入 `arch-design` 出方案（TOML schema 与迁移 + env 收敛清单 + `--config` + `/login` 配搜索 key 热生效）。
