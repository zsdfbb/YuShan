# 0084 — 配置统一为 `~/.yushan/config.toml`；删除 `YUSHAN_*` 环境变量；`/login` 兼配搜索 key

配置收敛为一处：**`~/.yushan/config.toml`（0600）承载全部用户配置与凭证**，`state.toml` 独立；旧的
`config.json` / `auth.json` / `state.json` 首次启动自动迁走并留 `.bak`。进程**不再读任何 `YUSHAN_*` 环境变量**，
`--config <path>` 是指定临时配置（CI / 多环境）的唯一手段。`/login` 的选择器追加五家搜索后端，
填完 key 当回合生效，不新增命令。

## Status

accepted（2026-12-20）

## 背景

- 需求原话：「全量迁移到 config.toml，也看其他配置。能用一份配置文件解决就用一份」「尽量消除环境变量的外部依赖」
  「websearch 的 key 怎么配置」「提供一个类似 /login 的 tui 交互」「复用 login，不要新增」。
- 现状是三份文件 + 约 20 个 env：`config.json`（用户写、app 只读）、`auth.json`（0600，`/login` 写）、
  `state.json`（0600，机器写）；env 覆盖散布在 `apps/ys-agent` 与 `adapters/*` 共 30 处读点。
- 搜索后端（ADR-0083）已经在 `config.json` 的 `websearch` 段，但**只能手写 + 启动期冻结**（改完要重启）。
- 上下文与约束：[`docs/arch/config-toml-migration/context.md`](../arch/config-toml-migration/context.md)；
  候选对比、逐条否决与测试矩阵：[`design.md`](../arch/config-toml-migration/design.md) §8。

## 决策

1. **格式与落点**：`~/.yushan/config.toml`（0600）承载原 `config.json` 全段 + `[providers.<name>]`
   （原 `auth.json`）+ 新增 `[paths]` / `[logging]` / `[runtime]` / `[weixin]`；**无 `schema` 键**（无读点的字段不留）。
   `state.toml` 独立（`last_active_*` / `theme`），不并入 —— 它高频机器写，不该反复重写含密钥文件。
2. **读写途径**：读 = 整份 Document + **逐项**校验（一条非法只丢该条 + 一行日志，绝不整份作废，沿用既有铁律）；
   写 = `toml_edit` **单键编辑** + 临时文件原子 `rename` + 0600，**不整份序列化**（保留用户注释、键序与未知键 ——
   本机现有 `config.json` 就有 app 不认识的 `mcpServers`）。
3. **新叶子 crate `crates/ys-config`**（零 tokio，只依赖 `serde`/`toml`/`toml_edit`，**只做纯 TOML**）：`ConfigPaths::resolve(--config)`、
   `ConfigDocument`（读/单键写/原子写/0600）、`ensure_migrated`。`ys-agent` 与 `weixin-channel` 共用（`weixin-channel → ys-config` 单向依赖，用户已确认可用 `ys-*` crate 但保持单向）；
   **域语义校验不进它**（要引用 `WebSearchConfig` / `ys_component` 常量就反向依赖了），留在 `apps/ys-agent/src/config.rs`。
   `ys-protocol` / `ys-tui-coding` 不依赖它（协议不带路径，UI 不读盘）。
4. **删除全部 `YUSHAN_*`**（仅保留系统变量与仅测试/基准用的 `YUSHAN_BENCH_*` 等）：
   - `API_BASE`/`API_KEY`/`OPENAI_*`/`MODEL` → `[providers.*]` + 活跃 provider 由状态决定；
   - `REASONING_EFFORT` → 顶层 `reasoning_effort`；`SANDBOX`/`FOLLOW_UP_ON_COMMIT`/`MEMORY` → 只认既有同名键；
   - `LOG/SESSIONS/FETCHED/BG/SUBAGENTS/WORKTREES_DIR` → `[paths]`；
   - `DEBUG`/`DEBUG_ARGS` → `[logging]`；`CHANNEL_CAPACITY`/`WORKER_THREADS`/`RESULT_BUDGET_BYTES` → `[runtime]`（`--debug` 旗标保留）；
   - `YUSHAN_CHANNEL` → `--channel <name>`；**动态值不进配置**：`YUSHAN_WEIXIN_SEND_TO`（每条消息的发送者）→ `--send-to <wxid>`，
     `YUSHAN_MODEL`（按请求）→ `--model <name>`；
   - `YUSHAN_MAIN_THINKING` / `YUSHAN_KEEP_CD` → **删除读点**（A/B 与兼容开关，不进配置）；
   - `YS_WEIXIN_CHANNEL_STATE_DIR` → `[weixin].state_dir`（默认值 `~/.ys-weixin-channel` 不变）。
5. **`--config <path>`**：指到 `config.toml`，**其余落点随其父目录派生**（state/logs/sessions/fetched/bg/subagents/worktrees）；
   优先级两级：`--config` > 默认 `~/.yushan`。环境变量不再参与竞争。顶层与 `-p`/`--json`/`worktree` 皆可。
   **不改** skill 扫描根（恒为 `<cwd>/.yushan/skills` + `<HOME>/.yushan/skills`，D2′）。
   `logging::log()` 无参且被拿不到 `Config` 的地方调用 ⇒ 装配期 `logging::init(paths.log_file)` 写进程级 `OnceLock`，此后只读。
   `read_result_budget()`（`ys-tool` 无参读 env）→ `ReadTool::with_result_budget(usize)`，由 `toolset.rs` 注入。
6. **迁移**：启动读到配置前 `ensure_migrated`：目标 `.toml` 存在 ⇒ 跳过（幂等）；目标缺且源 `.json` 存在 ⇒
   转写 → 原子 rename → 源改名 `*.json.bak`（已有则加时间戳，不覆盖）。任一步失败 ⇒ 落日志、保留源、按无配置启动（不阻断）。
7. **`/login` 兼配搜索 key**：`PromptKind::Login` 的选项 = provider 名 + 五家搜索后端（名字由
   `adapters/tools-web` 的 `TABLE` 导出，UI 不硬编码）；选中搜索后端 ⇒ 文本问 key（searxng 问 URL）⇒
   新 `Request::SetWebSearch { field, value }`（`value = ""` 删键）⇒ 写盘 + 更新 `user_config.websearch` +
   `WebConfig::set_search_config`。`WebConfig.backends` 改 `Arc<RwLock<Vec<Backend>>>` 共享槽 ⇒ **同进程立刻生效**。
   写盘失败 ⇒ 告警且内存/后端链不变（不留半截）。

## 理由

- **单一真值**：不用再问「这个配置该写哪个文件 / env 还是 json」；`cat config.toml` 就能看全。
- **env 的天然缺陷**：不随项目/会话隔离、随 shell 漂移、CI 里难复现（ADR-0083 已为搜索后端记过同一条）；
  `--config` 把「换一套配置」变成显式参数，测试隔离也从「逐键 `env_remove`」变成「指向一个临时文件」。
- **TOML 优于 JSON 之处**：可写注释（用户在配置里说明取值理由）、无逗号/引号地狱、手写更不易整份写错。
- **凭证并入 config.toml 的代价**（整份 0600、写 `/context` 也会重写含密钥文件）由用户明示取舍：
  「能用一份配置文件解决就用一份」。

## 影响面

- 新：`crates/ys-config/`（paths / document / migrate，纯 TOML）。
- 改：`apps/ys-agent/src/{config,provider,state,logging,main,app_loop,capabilities,view}.rs` +
  `apps/ys-agent/src/{subagent,worktree}.rs`、`crates/ys-protocol/src/request.rs`、
  `crates/ys-tui-coding/src/{prompter,view,commands}.rs`、`adapters/tools-web/src/{lib,backends,search}.rs`、
  `adapters/tools-basic/src/{background,bash,launch}.rs`、`crates/ys-tool/src/truncate.rs`、
  `apps/weixin-channel/src/{config,bridge,main}.rs` 与 `turn/{argv,mod}.rs`。
- 文档：`AGENTS.md`（env 清单与 `config.json` 表述）、`README.md`、`apps/ys-agent/README.md`、
  `apps/ys-agent/src/help.rs`（`--help` 的 env 段改配置文件段）、`docs/design-final/coding-agent-tui.md` §11、
  `docs/design-final/tools-web.md`、`docs/design-final/ys-weixin-channel.md`。
- 测试：`EnvRestore`/`env_lock` 涉及约 20 个文件；e2e 靠 env 供凭证的用例改 `--config`；新增「env 失效」反证用例。
- ADR-0083 的「websearch 在 config.json」这条由本文取代（格式与可写性）；其「删搜索 env」的决策不变。

## 否决的替代方案

- **`ys-config` 也做域语义校验**：要引用 `WebSearchConfig` 与 `ys_component` 常量，就不再是叶子（自相矛盾），且把 tools-web 拖进 weixin 的依赖树。
- **不抽 crate、留在 app 内**：weixin-channel 要手抄第二份 TOML 解析与路径派生，两份格式规则必然漂移。
- **把 `[weixin].send_to` 写进配置**：它不是静态值（每条消息按发送者动态，`bridge.rs:374`）。
- **`serde` 整份反序列化**：一条写错就整份失效（违背既有铁律），且未知键会被静默丢掉。
- **整份 `toml::to_string` 写回**：抹掉用户注释与键序。
- **保留 env 覆盖层 / 过渡期读 env 打 warning**：用户明示「能不保留就不保留」；双源会让「谁生效」再次模糊。
- **新增 `/websearch` 命令**：用户明示「复用 login，不要新增」。
