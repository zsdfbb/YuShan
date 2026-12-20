# 配置统一（config.toml + 收敛环境变量 + `/login` 配搜索 key）— 架构设计

## 1. 做成什么样子

**做完之后**：磁盘上只剩 TOML（`~/.yushan/config.toml` + `state.toml`，旧的三个 `.json` 首次启动自动迁走留 `.bak`）；
进程不再读任何 `YUSHAN_*` 环境变量（`--config <path>` 取代它们）；`/login` 的选择器里除 provider 外多了五家搜索后端，
填完 key 当场生效（不停进程）。

### 1.1 产物一：`~/.yushan/config.toml`（0600）

原 `config.json` 的段名逐字保留；凭证从 `auth.json` 迁入 `[providers.<name>]`；目录类与运行态类各成一段。

```toml
# 用户手写，app 只在 /login、/logout、/context 时单键回写 —— 注释与未知键保留
sandbox = "rw"                  # rw | ro | off
reasoning_effort = "high"       # 原 YUSHAN_REASONING_EFFORT
memory = false
follow_up_on_commit = true
max_rounds = 40
max_turn_duration_secs = 900
context_cap_tokens = 500000
batch_nudge_at_tool_calls = 0
soft_round_advice_at = 0
stream_interrupt_retries = 1

[context_window]                # 键是 model 名
"glm-4.6" = 200000

[compaction]
trigger_ratio = 0.8
keep_ratio = 0.25

[model_retry]
max_attempts = 2
base_delay_ms = 500
max_delay_ms = 8000

[model_timeout]
connect_secs = 30
idle_secs = 120

[websearch]                     # /login 写这里；五键等价、各自独立进链
searxng_url = "http://127.0.0.1:8888"
tavily_key = "tvly-…"

[providers.deepseek]            # 原 auth.json：{deepseek: {api_base, api_key, model}}
api_base = "https://api.deepseek.com"
api_key = "sk-…"
model = "deepseek-chat"

[providers."opencode-go"]        # 名字带 - 的加引号（TOML 规则），schema 照旧
api_base = "https://opencode.ai/zen/go/v1"
api_key = "sk-…"
model = "glm-5.3"

[paths]                         # 原 YUSHAN_*_DIR；缺省值同现状
logs = "/abs/logs"              # 可省；logs/sessions/fetched/bg/subagents/worktrees
sessions = "/abs/sessions"

[logging]                       # 原 YUSHAN_DEBUG / YUSHAN_DEBUG_ARGS
# `--debug` 旗标仍保留（与 debug 键同义，旗标优先）
debug = true
debug_args = "head"

[runtime]                       # 原 YUSHAN_CHANNEL_CAPACITY / YUSHAN_WORKER_THREADS / YUSHAN_RESULT_BUDGET_BYTES
channel_capacity = 1024
worker_threads = 8
result_budget_bytes = 200000

[weixin]                        # ys-weixin-channel 用；发送目标不在这里（按消息动态，走 --send-to 旗标）
state_dir = "/abs/.ys-weixin-channel"

[mcpServers.tavily]             # 未知段：app 不认识但必须原样保留（本机现有 config.json 就有）
description = "Tavily web search MCP"
type = "http"
url = "https://mcp.tavily.com/mcp/?tavilyApiKey=${TAVILY_API_KEY}"
```

**格式约束**：段名/键名与旧 `config.json` 逐字一致（除新增的 `[providers]` / `[paths]` / `[logging]` / `[runtime]` / `[weixin]`）；
未知键原样保留；**一律用 `toml_edit` 单键编辑，不整份序列化**（注释与键序不丢）；
一条非法值只丢该条 + 落一行日志，**绝不**因一处写错让整份配置失效（沿用既有铁律 `config.rs:754`）。
**没有 `schema` 版本键**：当前无任何读点（“现今不校验”的装饰字段）；将来真需要升级时再加，到时它必须被 `migrate` 真读（见 §10）。

### 1.2 产物二：`~/.yushan/state.toml`（0600，机器写）

```toml
last_active_provider = "deepseek"
last_active_model = "deepseek-chat"
theme = "nord"
```

独立于 `config.toml`：它由 app 高频写（每次 `/login`、`/model`、主题切换），并入会让每次写状态都重写含密钥的文件。

### 1.3 产物三：`/login` 的交互与回显

**选择器**（`PromptKind::Login`，选项第一段仍是 provider，末尾追加搜索后端）：

```
Select login target
  > deepseek            (已登录)
    minimax
    custom
    …
    search: deepseek
    search: tavily      (已配置)
    search: bocha
    search: firecrawl
    search: searxng
```

**问 key**（searxng 问 URL）：

```
API key  [search: tavily]
▏
```

**成功回显**（`Outbound::Output`）：

```
✓ Saved tavily_key to config.toml — active now (websearch chain: tavily → searxng)
```

失败回显：

| 情形 | 回显 |
|---|---|
| 空答案 / Esc | 整条取消，**不写盘不改状态**（与 `/login` 既有语义一致） |
| 写盘失败 | `Warning: Could not persist search key: <e>`，且**内存后端链不变**（不留半截） |
| 该后端 key 列为空导致链空 | 不出现：写入即该家进链 |

### 1.4 产物四：`--config <path>` 与迁移

```
$ ys-agent -p --config /tmp/ci-config.toml "任务"
```

- `--config` 指向的文件即 `config.toml`；**其余所有落点（state/日志/sessions/fetched/bg/subagents/worktrees）随它的父目录派生**（否则 CI 只隔离一半）。
- **`--config` 不改 skill 扫描根**：它恒为 `<cwd>/.yushan/skills` + `<HOME>/.yushan/skills`（硬约束：无 env，D2′）；也不改 weixin 状态目录的默认值 `~/.ys-weixin-channel`（用户数据零移动，只由 `[weixin].state_dir` 覆盖）。
- 优先级两级：`--config` > 默认 `$HOME/.yushan`。**环境变量不再参与竞争**。
- 首次启动（目标 `.toml` 不存在且旧 `.json` 存在）：
  `config.json` + `auth.json` → `config.toml`；`state.json` → `state.toml`；旧文件改名为 `*.json.bak`（已有备份则加时间戳，不覆盖）。
  幂等：`.toml` 存在就直接跳过，不再碰 `.json`。任一步失败 ⇒ 只落日志、保留旧文件、按「无配置」继续启动（不阻断）。

### 1.5 用户视角场景走查

1. 老用户升级后第一次启动 —— 无需动手：`config.json`/`auth.json`/`state.json` 自动变 `config.toml`/`state.toml` + `.bak`，登录态与主题不变。
2. TUI 里敲 `/login` → 在选择器里选 `search: tavily` → 填 key → 看到 `✓ Saved tavily_key … active now` → 下一个回合 `websearch` 就用它。
3. 想知道配了什么：`cat ~/.yushan/config.toml`，`[websearch]` 段一目了然。
4. 下一步的纠错路径：再敲 `/login` 选同一家重填覆盖；或手写 `config.toml` 后重启。
5. CI / 多环境：往仓库外放一份 `ci.toml`，`ys-agent --config ci.toml -p …`；`~/.yushan` 一字不动。
6. 兜底真值：一切配置的真值就是 `config.toml` 这份文本（没有 env 层、没有第二份 json）。

### 1.6 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 新建叶子 crate `crates/ys-config`（零 tokio、不依赖 ys-*），**只做纯 TOML**：路径 / Document 读写 / 迁移；域语义校验留在 `apps/ys-agent/src/config.rs` | 两个消费方（ys-agent 与 weixin-channel）共享的是「文件格式 + 路径规则」，不是域类型；否则 crate 会反向依赖 tools-web / ys-component |
| **D2** | 读用「整份 Document + 逐项校验」，写用 `toml_edit` 单键编辑 | 保住「单条非法只丢该条」+ 注释/未知键不丢（本机已有 `mcpServers`） |
| **D3** | 凭证并入 `config.toml` 的 `[providers.<name>]`；`state.toml` 独立 | 用户要「一份配置」；状态是高频机器写，不该反复重写含密钥文件 |
| **D4** | 删除全部 `YUSHAN_*`（保留系统变量与仅测试/基准用的 `YUSHAN_BENCH_*`）；`YUSHAN_CHANNEL` → `--channel`；`--config` 取代 `*_DIR` 注入 | 用户要「能不保留就不保留」；配置文件优先 |
| **D5** | 首次启动一次性 json→toml 迁移并留 `.bak` | 老用户零手工；`.bak` 可回滚 |
| **D6** | 复用 `PromptKind::Login`/`Prompter`，新增 `Request::SetWebSearch { field, value }`；`WebConfig.backends` 改 `Arc<RwLock<..>>` | 不新增命令、UI 不认识 tools-web；写入即热生效 |

## 2. 模块划分与落点

```mermaid
graph TD
  WC[apps/weixin-channel] --> CFG[crates/ys-config]
  YA[apps/ys-agent] --> CFG
  YA --> TW[adapters/tools-web]
  TU[ys-protocol :: Request] --> YA
  TUI[crates/ys-tui-coding :: prompter] --> TU
```

| 模块 | 职责 | 新/改 | 落点 |
|------|------|-------|------|
| `ys-config` | **纯 TOML**（不认任何域类型）：`ConfigPaths::resolve(--config)`、`ConfigDocument`（读/单键写/保留注释/原子写/0600）、`ensure_migrated()` | 新 | `crates/ys-config/src/{lib,paths,document,migrate}.rs` |
| `config.rs` | `Config::from_env` → `Config::from_paths(paths)`；**域语义校验 `resolve(&Doc) -> UserConfig` 留在这里**（沿用 `parse_user_config` 的逻辑只换解析器）；删 `YUSHAN_*` 读取点；`set_context_window_override` 改走 `ConfigDocument` | 改 | `apps/ys-agent/src/config.rs:283, 565, 575, 754` |
| `provider.rs` | `ProviderRegistry` 的 auth 不再独立成文件：`load_auth`/`save_auth`/`remove_auth` 读写 `config.toml` 的 `[providers]` | 改 | `apps/ys-agent/src/provider.rs:306-366` |
| `state.rs` | `state.json` → `state.toml`，路径来自 `ConfigPaths` | 改 | `apps/ys-agent/src/state.rs:19-56` |
| `logging.rs`/`main.rs`/`subagent.rs`/`worktree.rs`/`tools-web`/`tools-basic` | 删各自 `std::env::var("YUSHAN_*")` 读取点，改吃 `ConfigPaths` / 注入值；**`logging::log()` 加进程级 `OnceLock<PathBuf>` 缝**（装配期写一次、此后只读）：它无参且被 `provider.rs:326`/`state.rs:33`/`subagent.rs:259` 等**拿不到 `Config`** 的地方调用，不设此缝就破 M5 | 改 | `logging.rs:26, 52`、`main.rs:517,535,1488`、`subagent.rs:536`、`worktree.rs:70`、`tools-web/src/lib.rs:81`、`tools-basic/src/background.rs:22`、`tools-basic/src/bash.rs:480`、`tools-basic/src/launch.rs:285` |
| `read.rs` / `toolset.rs` | `read_result_budget()`（`crates/ys-tool/src/truncate.rs:18`）无参且读 env，被 `read.rs:117,154,180` 三处调用；改为 `ReadTool::with_result_budget(usize)`，由 `toolset.rs:45` 注入，删掉该函数与 env 常量 | 改 | `adapters/tools-basic/src/read.rs:8-16, 117`、`apps/ys-agent/src/toolset.rs:45`、`crates/ys-tool/src/truncate.rs:14-24` |
| `main.rs` | `--config` / `--channel` 旗标进 `Flags`；启动序列改为 `parse_args → ConfigPaths → migrate → Config::from_paths` | 改 | `apps/ys-agent/src/main.rs:150, 318, 3236, 3613` |
| `prompter.rs` | `PromptKind::Login` 分支：选项 = provider 名 + 搜索后端（名字来自 `view.search_backends`）；选中搜索后端 ⇒ 文本问 value | 改 | `crates/ys-tui-coding/src/prompter.rs:79` |
| `view.rs`（tui crate + app 侧） | `CodingView` 增 `search_backends: Vec<SearchBackendEntry>`（名字 + 是否已配 + 是否 URL 形态） | 改 | `crates/ys-tui-coding/src/view.rs`、`apps/ys-agent/src/view.rs` |
| `request.rs` | 新增 `Request::SetWebSearch { field: String, value: String }`（`value = ""` = 删除该键） | 改 | `crates/ys-protocol/src/request.rs:30` |
| `capabilities.rs` | 新增 `set_websearch(config, web, field, value)`：写盘 + 更新 `user_config.websearch` + `web.set_search_config(...)` | 改 | `apps/ys-agent/src/capabilities.rs:49 附近` |
| `adapters/tools-web` | `WebSearchConfig` 导出字段表 `KEY_SPECS`（名字/是否 URL 形态）；`WebConfig.backends` → `Arc<RwLock<..>>`，新增 `set_search_config` | 改 | `adapters/tools-web/src/lib.rs:93-135, 161-225`、`backends.rs:39` |
| `tools-web/src/search.rs` | `backends()` 返回快照或读锁（唯一生产调用点） | 改 | `adapters/tools-web/src/search.rs:88-100` |
| `weixin-channel` | 新增 `--config` / `--channel` / `--send-to` / `--model` 透传；删 `YUSHAN_SESSIONS_DIR`/`YUSHAN_WEIXIN_*`/`YUSHAN_MODEL` env 注入；读 `[weixin]`、`[paths]` | 改 | `apps/weixin-channel/src/{config.rs:52-68, bridge.rs:374-380, turn/argv.rs:26, turn/mod.rs:119}` |

**依赖方向**：`ys-config` 是叶子（只依赖 `serde`/`toml`/`toml_edit`，**零 tokio、不认任何 `ys-*` 类型**），放 `crates/` 底层；
**域语义校验不在 `ys-config`**（`WebSearchConfig` 来自 `adapters/tools-web`、默认常量来自 `ys-component` —— 放进它就要反向依赖它们），留在 `apps/ys-agent/src/config.rs`；
`ys-protocol` **不依赖它**（协议不携带文件路径）；`ys-tui-coding` **不依赖它**（UI 不读盘）。
`weixin-channel` 为此**新增一个叶子依赖** `ys-config`（用户已确认：weixin-channel 可以用 `ys-*` crate，但**必须保持单向依赖** —— 只允许 `weixin-channel → ys-config` 这一个方向，不允许任何 `ys-*` / `ys-agent` 反向依赖它，也不允许它依赖 `ys-agent` 或把 tokio runtime 拖进桥）；
`ys-config` 自身零 tokio、不依赖其它 `ys-*`，故该依赖不破坏分层。两边共享的是文件格式与路径规则（现 `weixin-channel/src/config.rs:61` 已经手抄了一遍 `sessions_dir`）。

## 3. 关键数据流

**启动**：

```
parse_args（含 --config / --channel）
  → ConfigPaths::resolve(cli_config, HOME)
      ↘ HOME 不可用且无 --config ⇒ 走 temp 兜底（同 sessions_dir 四级）
  → ensure_migrated(&paths)
      ↳ 目标 .toml 存在        ⇒ 跳过（幂等，不碰 .json）
      ↳ 目标缺且源 .json 在    ⇒ 转写 → 原子 rename → 源改名 .bak
      ↳ 写失败                 ⇒ 落一行日志、保留源、按无配置继续启动
  → ConfigDocument::load(paths.config)
      ↳ 不存在 ⇒ 空文档（全默认，不报错）
      ↳ 整份畸形 ⇒ 全默认 + 落日志（绝不 panic）
  → config.rs::resolve(&doc) → UserConfig（单条非法 ⇒ 丢该条 + 落日志）
  → Config::from_paths(paths, user_config) / StateStore::new(paths.state_file)
  → logging::init(paths.log_file)（OnceLock：此后所有 log() 不再读 env / 不猜 HOME）
  → WebConfig::from_config(user_config.websearch, fetched) —— 同一 Arc 交给所有工具
  → ProviderRegistry::with_paths(paths)（凭证取自 [providers]）
```

**`/login` 配搜索 key**：

```
TUI: resolve_prompt(Login) → 选 search: tavily → 问 key → Request::SetWebSearch { field, value }
  → app_loop 新臂 → capabilities::set_websearch
      ① ConfigDocument 单键写 [websearch].<field>（原子写、0600）
            ↘ 写盘失败 ⇒ 报 Warning、内存与后端链不变
      ② config.user_config.websearch[field] = value
      ③ web.set_search_config(&config.websearch())  → 重新 resolve_backends 写进 RwLock
      ④ 回显一行（含当前链序）
  → 下一回合同一进程内的 WebSearchTool 直接读新链（无需重启）
```

**热路径**：`WebSearchTool::call`（`search.rs:88`）每次 `web.backends()` 取一份快照（读锁），空链 ⇒ 仍走既有「未配置后端」文案。

## 4. 有界性与可测不变量

- **M1 · 迁移幂等**：`config.toml` 已存在时启动不再写它、也不再碰 `config.json`（`mtime` 不变）。
  变异靶：去掉「目标存在则跳过」的判断 ⇒ 用例红。
- **M2 · 未知键与注释保留**：已知项写回（`/context`、`save_auth`、`SetWebSearch`）之后，
  文件里的 `[mcpServers.*]` 与 `#` 注释逐字仍在。
  变异靶：把单键 `toml_edit` 编辑换成整份 `toml::to_string(settings)` ⇒ 用例红。
- **M3 · 单条非法不连坐**：一份含 `max_rounds = "x"` 与合法 `[websearch]` 的配置，两者互不影响，日志恰一条。
  变异靶：把 `resolve` 改成整份 `Deserialize` 出错即丢弃 ⇒ 用例红。
- **M4 · 搜索 key 热生效**：`set_websearch` 之后不重启，`backends()` 立刻含该后端；
  **装配期克隆出去的工具**（`WebConfig` 的 clone）同样可见。
  变异靶：`WebConfig` 退回 `Vec<Backend>` 值拷贝、或用 `Arc<RwLock<WebConfig>>` 顶层而 `backends` 仍在里面被 clone ⇒ 用例红。
  （不要求 `degraded_hint` 随热更新变——它只在启动期消费一次，见 `toolset.rs:158-160`。）
- **M5 · 路径派生**：`--config /tmp/x/config.toml` 时，`~/.yushan` 下**零写入**
  （log、state、sessions、fetched、bg、subagents、worktrees 全在 `/tmp/x` 内；含 `logging::log()` 这条无参路径）。
  变异靶：任一落点仍用 `HOME` 拼接，或 `logging::log()` 仍回读 env ⇒ 用例红。
- **M6 · 权限**：写入 `config.toml` / `state.toml` 后 `mode == 0o600`。
  变异靶：删 `set_permissions` ⇒ 用例红。
- **M7 · 无 env 依赖**：`rg 'YUSHAN_' apps crates adapters -g '!tests/**'` 只剩 `YUSHAN_BENCH_*` 等测试/基准专用前缀。
  变异靶：漏删一个 `std::env::var("YUSHAN_…")` ⇒ 该断言红。

## 5. 成本基线

| 形态 | 代码量（估算） | 说明 |
|---|---|---|
| 本设计（新 `ys-config`） | ~450 行新代码 + ~20 个测试文件改造 | 估算：paths 120 / document 150 / migrate 100 / 其余为改点；`resolve` 沿用现 `config.rs` 逻辑不新增 |
| 不抽 crate（app 内 `paths.rs`+`migrate.rs`） | 少 ~100 行，但 weixin 侧要手抄格式与路径推导（~80 行且必然漂移） | 估算 |
| 保留 env 层 + 配置文件双写 | 0 迁移收益，长期两套语义 | 否决 |

**必须如实说明的一件事**：本设计**不**声称缩短启动时间或省内存；收益可发现性、可回滚性、单一真值。
**工作量主体是测试**（`EnvRestore`/`env_lock` 涉及 20 个文件、385 处引用、70 处 `capture`；`YUSHAN_*` 在 `apps/ys-agent/tests` 218 处、源码读点约 30 处）——
预计占实现时间一半以上，故按 §12 分 4 个阶段落。

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| 迁移半途写坏旧数据 | 用户丢凭证 | 写入磁盘失败 / 进程被杀 | 先写临时文件再 `rename`；写成功才改 `.bak`；失败保留源文件 |
| 删 env 破坏既有脚本 / CI | `YUSHAN_API_KEY=… ys-agent -p` 立即失败 | 升级后 | 错误文案点名 `--config <path>`；`docs/` + `--help` 同步；属用户明示取舍 |
| 一份文件多个写者 | **可能丢写**（接受的代价） | 两进程（如 weixin 桥 + 手工 TUI）同时 `/login` 或 `/context`（read-modify-write） | app 侧请求循环天然串行；跨进程用原子 `rename` 保证**不半写**，但**不防丢更新** —— 不引入文件锁（明确接受此代价，不写「后果等价」） |
| `logging::log()` 拿不到新日志目录 | `--config` 下仍写 `~/.yushan/logs`，破 M5 | 删 `YUSHAN_LOG_DIR` 后 | 装配期 `logging::init(paths.log_file)` 写进程级 `OnceLock`；`log()` 只读它 |
| `read_result_budget()` 无参 | 删 env 后无法从配置取值 | 实现时 | 改 `ReadTool::with_result_budget(usize)`，由 `toolset.rs:45` 注入；删该函数与 env 常量 |
| `WebConfig` 内部可变牵动签名 | `backends()` 调用点改 | 实现时 | 只有 `search.rs:88-100` 一个生产调用点（已核实） |
| `weixin-channel` 新增叶子依赖 `ys-config` | 依赖图多一条边 | D1 采纳 | 单向：`weixin-channel → ys-config`（叶子、零 tokio），无反向边；`docs/design-final/ys-weixin-channel.md` 同步订正 |
| 热生效只覆盖 `[websearch]` | 改 `[paths]`/`[runtime]` 需重启 | 运行时改文件 | 文档写明；`/login` 只碰 `[websearch]` 与 `[providers]` |

**动手前必须先验证**：`crates/ys-config` 与 `apps/weixin-channel` 的 `toml`/`toml_edit` 依赖是否已在 `Cargo.lock` 可离线用（`toml 0.8.23`、`toml_edit 0.22.27` 已在本机 registry cache，**已核实**）。

## 7. 测试矩阵

对应 `docs/design.md` §12。

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（`ys-config`） | 迁移幂等；`.bak` 不覆盖已有备份；半迁移（只有 `auth.json`）也能搬 | M1 |
| 单元（`ys-config`） | 单键写后未知键 `mcpServers` 与注释逐字保留；键序不变 | M2 |
| 单元（`config.rs`） | `max_rounds = "x"` + 合法 `[websearch]` ⇒ 前者丢 + 一条日志，后者生效 | M3 |
| 单元（`config.rs`） | `Config::from_paths` 无配置文件 ⇒ 全默认；`config.toml` 缺 `[websearch]` ⇒ 链空 + `degraded_hint` 可达 | M3 |
| 单元（`logging.rs`） | `init(path)` 后 `log()` 写到该路径，**不再**回读 env / `HOME` | M5 |
| 单元（`read.rs`） | `with_result_budget` 注入值生效，不再读 env | M7 |
| 单元（`tools-web`） | `set_search_config` 后 `backends()` 立刻变化；clone 出去的句柄也看到 | M4 |
| 单元（`prompter.rs`，`FakePrompter`） | 选搜索后端 → 问 key → 产出 `SetWebSearch`；空答案 / Esc ⇒ `Cancelled` 且无 `Request` | M4 |
| 单元（`capabilities.rs`） | `set_websearch` 写盘 + 更新内存 + 调用 `set_search_config`；写盘失败时内存不变 | M4 |
| 单元（`main.rs` parse_args） | `--config <p>` 在顶/`-p`/`--json`/`worktree` 都生效；`--channel` 同理 | M5 |
| 集成（`ys-agent/tests`） | `--config /tmp/x/config.toml` 时 `~/.yushan` 零写入 | M5 |
| 集成（`ys-agent/tests`） | 旧三份 `.json` 首次启动 → 三份 `.toml` + `.bak`，二次启动不再写 | M1 |
| 集成（`ys-agent/tests`） | `YUSHAN_API_KEY` 等环境变量失效反证（设了也不生效） | M7 |
| 权限 | `config.toml` / `state.toml` 写入后 0600 | M6 |
| 静态断言 | 源码不再出现 `std::env::var("YUSHAN_…")`（白名单 `YUSHAN_BENCH_*`） | M7 |

## 8. 决策与否决理由

### D1 新建叶子 crate `crates/ys-config`（**只做纯 TOML**）

结论：`ys-agent` 与 `weixin-channel` 共用一份「文件格式 + 路径规则 + 迁移」实现；**域语义校验不在它里面**，
留在 `apps/ys-agent/src/config.rs`（沿用 `parse_user_config` 的校验逻辑，只把解析器从 JSON 换成 TOML）。

**否决「让 `ys-config` 也做 `resolve`」**：若选它，会观察到 ——
`resolve` 要产出 `WebSearchConfig`（`adapters/tools-web`）并用 `ys_component` 的默认常量，
`ys-config` 就得依赖 `ys-tools-web` 与 `ys-component`，不再是叶子（与「零 `ys-*` 依赖」自相矛盾）；
且 `weixin-channel` 会被连带拉进 tools-web/component 的依赖树。

**否决「app 内新增 `paths.rs`+`migrate.rs`（不抽 crate）」**：若选它，会观察到 ——
`weixin-channel` 仍然要自己解析 `YUSHAN_SESSIONS_DIR` 与 `~/.ys-weixin-channel`（`apps/weixin-channel/src/config.rs:52-68` 已有一次手抄的 `sessions_dir`），
而本轮它要读 `[weixin]`、`[paths]` 并透传 `--config`，**必然手抄第二份 TOML 解析**；两份格式规则日后各自演化。
**否决「让 weixin 依赖 `ys-agent`」**：`ys-agent` 是二进制 crate，依赖它会把 runtime/tokio 拖进桥，且违反「只经进程边界耦合」的单向依赖约定；允许的只是 `weixin-channel → ys-config` 这条指向叶子 crate 的边。

### D2 读用 Document 逐项校验、写用 `toml_edit` 单键

结论：保留「单条非法只丢该条」与注释/未知键不动，两个写路径（`/context`、`/login`）共用一个入口。

**否决「`serde` 整份反序列化成 `Config` 结构体」**：若选它，会观察到 —
一条写错的键让整份配置失效（现 `config.rs:754` 的 `parse_user_config` 明确不这么做），
且未知键（本机 `config.json` 里的 `mcpServers`）在写回时**静默消失**。
**否决「整份 `toml::to_string` 写回」**：用户手写注释与键序会被抹掉。

### D3 凭证并入 `config.toml`，`state.toml` 独立

结论：一份 `config.toml` 承载配置与凭证；`state.toml` 独立。

**否决「三份合并成一份」**：若选它，会观察到 ——
`SaveState`（主题切换 / `/model`）每次要读写含明文 key 的整份文件并重写 0600；
一次写状态的失败面从「丢主题」放大到「可能碰坏凭证」。
**否决「凭证留在独立 `auth.toml`」**：用户明确要「能用一份配置文件解决就用一份」；凭证与配置同处 0600 文件在本仓可接受（`state.json` 本就 0600）。

### D4 删除全部 `YUSHAN_*`（保留系统变量 + 仅测试/基准）

结论：`--config` 与配置文件是唯二配置源；`YUSHAN_CHANNEL` → `--channel`；
**动态值不进配置**：`YUSHAN_WEIXIN_SEND_TO`（按每条消息的发送者，`bridge.rs:374`）→ `--send-to <wxid>`；
`YUSHAN_MODEL`（按请求，`turn/mod.rs:119`）→ `--model <name>`。

**否决「保留 env 覆盖层」**：用户明示「能不保留就不保留」；且 env 与配置文件双源会让「到底哪个生效」再次模糊
（ADR-0083 已因同一理由删掉搜索后端的 6 个 env）。
**否决「窗口期内读旧 env 并打 warning」**：会留下第二套读点与一批只为过渡的测试；升级失败的用户看错误文案即可（`--config` 指向明确）。

### D5 一次性迁移 + `.bak`

结论：首次启动把旧 json 转写为 toml 并留 `.bak`；`.toml` 存在即跳过。

**否决「双读（toml 缺则读 json）但永不迁移」**：会观察到 —— 旧文件永远是活的读写目标，两个真值让写路径方向不定（`/context` 该写哪份？）。

### D6 复用 `/login` + `Request::SetWebSearch` + `WebConfig` 共享槽

结论：不新增命令；搜索后端作为 `/login` 选择器的一部分；写盘后通过共享 `Arc<RwLock<Vec<Backend>>>` 热生效。

**否决「新增 `/websearch` 命令」**：用户明确要求「复用 login，不要新增」。
**否决「搜索后端的 key 仍只靠手写配置文件、重启生效」**：配置的意义就在于可发现；`/login` 已经是唯一写凭证的正路。
**否决「把字段名拼进 `Request::Login` 的 `provider` 字符串」**：协议靠字符串约定语义，改名/新增即静默错。

## 9. 明确不做

- 不做配置热重载（除 `[websearch]` 经 `/login` 写入）：改其它段需重启。
- 不做文件锁 / 跨进程写协调：原子 `rename` 保证不半写，但**接受**两进程并发 read-modify-write 时丢更新。
- 不保留旧 env 兼容层，不做「读 env 并告警」的过渡期。
- 不动 `YUSHAN_BENCH_*` 等仅测试/基准使用的变量。
- 不改任何配置项的默认值（只改承载形态）；不改 skill 扫描根（仍是 `<cwd>/.yushan/skills` + `<HOME>/.yushan/skills`）。

## 10. 若将来要动，接口在哪

- 新增一个搜索后端 = `adapters/tools-web/src/backends.rs::TABLE` 加一行 + `KEY_SPECS` 派生 → 校验与 `/login` 菜单自动跟上（无需改 `ys-config`）。
- 配置格式升级：当前**没有** `schema` 键；真需要时再加，并且必须被 `migrate` 真读（`> 当前` ⇒ 拒迁 + 一行日志），不得留无读点的字段。
- 若需要「多环境配置文件继承」：`--config` 会重复，`includes` 键的落点在 `ys-config::document`。

## 11. 相关文档

- `context.md` — 上下文、约束与已确认决定
- `review.md` — 质量分析（本版的 R1–R12 均已在正文落实）
- `docs/adr/0084-config-toml-and-env-removal.md` — 决策记录
- `docs/adr/0083-websearch-config-in-config-json.md` — 被本轮「格式改 TOML」部分取代（仅格式，不取代其 env 剔除决策）
- `docs/design-final/coding-agent-tui.md` §11 — 现有配置取数口

## 12. 实施阶段（可独立验证的 4 个里程碑）

| # | 内容 | 完成的判据 |
|---|---|---|
| **P1** | 新增 `crates/ys-config`（paths / document / migrate，纯 TOML）；旧 `config.rs` 仍读 JSON | 纯新增、零行为变化；M1 / M2 / M6 变绿 |
| **P2** | `Config::from_paths` + `migrate` 接通（读 TOML；临时仍读 env 作过渡）；`logging::init` 缝 | M1 / M3 / M5 变绿 |
| **P3** | 删 env 读点 + `--config` / `--channel` / `--send-to` / `--model` + `read_result_budget` 注入 + 测试改造（最大一块） | M5 / M7 变绿；`cargo test` 全绿 |
| **P4** | `/login` 配搜索 key + `WebConfig` 共享槽热生效 + weixin 侧 | M4 变绿；端到端 `/login` 后 `websearch` 立即生效 |
