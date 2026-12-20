# ADR-0083：搜索后端配置从环境变量迁到 `config.json` 的 `websearch` 段

- 状态：accepted
- 日期：2026-12-19

## 背景

`websearch` 的五家后端原先各读一个环境变量（`YUSHAN_SEARCH_SEARXNG_URL` /
`YUSHAN_SEARCH_DEEPSEEK_KEY` / `YUSHAN_SEARCH_TAVILY_KEY` / `YUSHAN_SEARCH_BOCHA_KEY` /
`YUSHAN_SEARCH_FIRECRAWL_KEY`，后两家通用名 `DEEPSEEK_API_KEY` / `TAVILY_API_KEY` 作回退）。
`ys-agent` 其余可配项（`context_window` / `compaction` / `max_rounds` / `sandbox` /
`model_retry` / `model_timeout`）早已统一落在 `~/.yushan/config.json`，只有搜索后端是例外：
它散在 shell 环境里，用户看不到、改不了、也无从发现「下一步该配什么」。

## 决策

1. **搜索后端只认 `~/.yushan/config.json` 的 `websearch` 段**（五个键全可选，未给 = 那家不进链）：

   ```json
   { "websearch": { "searxng_url": "http://127.0.0.1:8888", "deepseek_key": "sk-…",
                    "tavily_key": "tvly-…", "bocha_key": "sk-…", "firecrawl_key": "fc-…" } }
   ```

   段内键名即契约。空串 / 纯空白算未配；非字符串**只丢该键**并记一行日志，不得让整份
   `config.json` 作废。
2. **六个环境变量全部移除**：`YUSHAN_SEARCH_*` 与 `DEEPSEEK_API_KEY` / `TAVILY_API_KEY`
   不再是配置源。原先的「通用名作回退」整条删除（配置里已是分明的键）。
3. **`resolve_backends` 改为吃 `WebSearchConfig` 值**，不再接收 env 取值函数：
   配置从 `Config::websearch()`（已由 `load_user_config` 解析）注入 `WebConfig::from_config`。
   与既有的「配置是**注入值**而不是 `static`」先例一致，测试不再需要进程级 env 改写。
4. **落盘目录 `$YUSHAN_FETCHED_DIR` 保留不动**（它属 `WebConfig` 的另一半，不是搜索后端）；
   提示文案从「点名 env」改为「指向 `~/.yushan/config.json` 的 `websearch` 段」。
5. **不改 `TABLE` 的链序与 `plan`/`parse`**：只换配置来源，请求形状与响应映射逐字节不变。

## 理由

- **可发现性**：查看一个文件就能知道搜索配了哪家；`config.json` 已有「用户写、app 只读」的铁律。
- **环境变量的天然缺陷**：不随会话 / 项目隔离，随 shell 漂移（测试隔离不得不逐键 `env_remove`）；
  `DEEPSEEK_API_KEY` 这类通用名还可能被别的工具占用，进链与否随开发机而异。
- **零新概念**：`websearch` 段与 `model_retry` / `model_timeout` / `compaction` 同形（按功能成段），
  不做顶层扁平键。
- **代价**：已经按 env 配好的用户需要把值搬进 `config.json`（`websearch` 只在调用期／启动期读一次，
  没有兼容回退——留着 env 回退会让「环境变量到底还生效吗」再次模糊）。

## 影响面

- `adapters/tools-web/src/{lib,backends,search}.rs`：删 6 个 env 常量、新增
  `WebSearchConfig`、`WebConfig::from_env` → `from_config`、提示文案点名配置键。
- `apps/ys-agent/src/{config,main}.rs`：`websearch` 段解析 + `Config::websearch()` + 装配点。
- `apps/ys-agent/src/help.rs`、`README.md`、`AGENTS.md`：env 清单去掉六项，改为 `websearch` 段示例。
- 测试：契约改为键名快照；`ys-agent/tests/degraded_search.rs` 加两条
  「config 生效 / env 不生效」端到端覆盖；9 个集成测试的 env 隔离删掉失效键。
