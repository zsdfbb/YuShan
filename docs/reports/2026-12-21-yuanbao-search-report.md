# 元宝搜索（SearchPro）后端接入 — 修改报告

> 日期：2026-12-21 ｜ 编排方案：full ｜ 基线：`1537a5bf2d8e0fcfc44880115000718493403d6c`（备份分支 `sw-backup/2026-12-21-yuanbao-search`，原始 HEAD `a5b79e4`）
> 设计计划：`docs/design-plans/completed/2026-12-21-yuanbao-search.md`；执行计划：`docs/exec-plans/completed/2026-12-21-yuanbao-search.md`

## 一句话

`websearch` 的搜索后端新增第三家「腾讯云元宝搜索 SearchPro」（`Kind::Yuanbao`），链序
`Tavily → DeepSeek → 元宝`，凭据走 `config.toml` 的 `[websearch].yuanbao_key`，接入用服务 API KEY 方式
（`POST https://api.wsa.cloud.tencent.com/SearchPro` + `Authorization: Bearer`）。既有两家行为不变。

## 变更

### 核心（`adapters/tools-web/src/`）

- `lib.rs`：`Kind::Yuanbao`；`WebSearchConfig.yuanbao_key`；`key_for("yuanbao_key")`；`degraded_hint` 列三键。
- `backends.rs`：`YUANBAO_ROOT = "https://api.wsa.cloud.tencent.com"`；`TABLE` 末行 `{Yuanbao, /SearchPro, yuanbao_key}`；
  `kind_slug` = `"yuanbao"`；`plan` 走 `Bearer`、body `{Query, Cnt, NeedContent:false}`；
  `Cnt` 经 `yuanbao_cnt` 取合法档 `10/20/30/40/50` 中最小 ≥ clamped limit；`parse → yuanbao_hits`：
  `Response.Pages` 是 JSON 文本数组（每条二次 `serde_json::from_str`），`passage` 优先、空/缺失回退 `content`，
  坏元素跳过不 panic，`Pages` 缺失/null/非数组 ⇒ `Err`，`Response.Error`/顶层 `Error` ⇒ `Err`（Code+Message），
  无 `Pages` 且 `Msg` 非空 ⇒ `Err`，`Pages: []` ⇒ `Ok(0)`（停链）。
- `search.rs`：链空提示文案列出 `yuanbao_key`。

### 配置 / 界面（`apps/ys-agent`、`crates/ys-tui-coding`）

- `config.rs`：`RawWebSearch.yuanbao_key`、`parse_websearch`、`set_websearch_key` 三个字段臂。
- `init.rs` / `help.rs` / `main.rs`：模板、帮助、init 报告文案同步三键与链序 `tavily → deepseek → yuanbao`。
- `view.rs` / `capabilities.rs` / `ys-tui-coding` 的 `view.rs`、`prompter.rs`：`/login` 选择器与视图条目含 `yuanbao_key`。
- `AGENTS.md`、`apps/ys-agent/README.md`：`[websearch]` 键清单补第三键。

### 文档

- `docs/design-final/tools-web.md`：新增「2026-12-21 增补：元宝搜索（腾讯云 SearchPro）后端」；链序/三键/fixture/测试计数同步。
- `docs/adr/0016-web-tools-design.md`：修订记录追加一条、决策 2 链序改为三键。
- `docs/design-final/coding-agent-tui.md`：`[websearch]` 键清单补 `yuanbao_key`。

### 测试

- 新增 fixture：`adapters/tools-web/tests/fixtures/yuanbao_{ok,empty,error}.json`（fixtures 总数 7 → 10）。
- `mapper.rs` 18 → 27 条（元宝三态、`Error.Message`、顶层 `Error`、坏元素、`Pages` 缺失/null/非数组/缺 `Response`/空白 `Msg`、空串 `passage` 回退、`kind_slug` 逐字、`plan` 的 `/SearchPro`+`Cnt` 档位+`NeedContent:false`）。
- `contracts.rs` 8 条（三键快照 + 链序三项）；`tools.rs` 37 → 38 条（元宝链胜出、端到端请求断言、链空三键文案）；`harvest.rs` 2 → 3 条（`harvest_yuanbao`，`#[ignore]`）；`backends.rs` 单测 6 → 7 条（`yuanbao_cnt` 档位）；`capabilities.rs` 增 `yuanbao_key` 写盘+热生效断言；`help_cli.rs` / `init_cli.rs` 增 `yuanbao_key` 断言。

## 验证

| 命令 | 结果 |
|---|---|
| `./scripts/par-test.sh` | **72 个测试二进制全部通过**（函数长度 lint 通过） |
| `./scripts/cargo-build.sh test --workspace` | **3385 passed / 0 failed / 12 ignored** |
| `./scripts/cargo-build.sh test -p ys-tools-web` | 124 passed / 0 failed（3 ignored） |
| `./scripts/cargo-build.sh test -p ys-agent` | 882 passed / 0 failed |
| `./scripts/cargo-build.sh test -p ys-tui-coding --lib` | 664 passed / 0 failed / 4 ignored |
| `python3 scripts/lint-fn-length.py` | 全部函数 ≤ 100 行 |
| `cargo clippy --all-targets` | 仅 4 条基线既有告警（`layout.rs` / `assembly.rs` / `toolset.rs`），本次未引入 |
| `cargo fmt --check`（本次改动文件） | 已对齐（剩余差异为基线既有） |

## Review 结论

- **U1 元宝后端核心（deep，独立 subagent）**：首轮判「不通过」（7 条 P1，均为断言↔声称缺口，非行为错误：`Error.Message` 未测、
  顶层 `Error` 无用例、缺 `Response`/空白 `Msg` 无用例、`passage: ""` 无用例、`set_websearch_key("yuanbao_key")` 未测、
  help/init 三键文案无断言、`kind_slug` 无逐字断言）。**已逐条修复并复跑**：定向测试 + 全量 `par-test.sh` 全绿。
  变异复跑（5 条）全部被测试抓住并逐字还原（sha256 + diff 双确认）；修复后又做一条 `kind_slug` 变异复核，被新用例抓住并还原。
- **U2 app 配置/init/help（shallow，orchestrator 自检）**：通过。
- **U3 /login 与视图（shallow，orchestrator 自检）**：通过。

## 已知缺口 / 可推迟

1. `harvest_yuanbao` 真实凭证采集需用户配 `[websearch].yuanbao_key` 后运行（`#[ignore]`，不进 CI）。
2. 未接入标准 TC3-HMAC-SHA256 签名方式（需新增 `hmac`/`sha2` 依赖，与仓库零新依赖取向冲突）。
3. 若将来 `limit` 上限放宽到 50 以上，`yuanbao_cnt` 的 `unwrap_or(50)` 才有实际边界意义。

## 基线说明

`baseline.sh` 因工作区含两份未跟踪 plan 文件而生成了基线 commit `1537a5b`：
如需撤销该提交而保留后续工作区改动，可 `git reset --soft a5b79e4`。
