# 元宝搜索（SearchPro）搜索后端 设计计划

> 日期：2026-12-21 ｜ 上游：Phase 1 核实（腾讯云元宝搜索 SearchPro 文档 + `adapters/tools-web` 现实现）｜
> 决策：`docs/adr/0016-web-tools-design.md`（追加修订）
> 用户签字确认的三点：服务 API KEY + Bearer / 键名 `yuanbao_key`、链序末位 / `passage` 优先回退 `content`、`NeedContent:false`、`Cnt` 按合法档向上取。

## 背景

- 现状：`websearch` 的后端链由 `adapters/tools-web/src/backends.rs` 的 `const TABLE` 唯一决定，当前为 `Tavily → DeepSeek`（`Kind` 只有两个变体）。
- 需求：把腾讯云「元宝搜索 SearchPro」接入为第三家搜索后端，语义与既有两家完全一致（链确定、空结果停链、错误换下一家、`Abort` 停链、逐条列理由、`[via x]` 可见性）。
- 接口规格（来自官方文档 `https://cloud.tencent.com/document/api/1806/121811` 与产品页 1806/130615）：
  - **服务 API KEY 方式**（采用）：`POST https://api.wsa.cloud.tencent.com/SearchPro`，`Authorization: Bearer sk-…`，
    `Content-Type: application/json; charset=UTF-8`，body 字段与标准方式相同。
  - **标准方式**（不采用）：`wsa.tencentcloudapi.com` + `X-TC-Action: SearchPro`、`Version: 2025-05-08` + TC3-HMAC-SHA256 签名；
    仓库 `Cargo.lock` 无 `hmac`/`sha2`，引入签名需新依赖，与仓库「零新依赖」取向冲突，且 Bearer 与现有 `bearer()` 同形。
  - 请求体：`Query`（必填）、`Cnt`（合法值 10/20/30/40/50）、`NeedContent`（bool）、`Mode`/`Site`/`Industry`/`Switch`/`Freshness`/`Deeplinks`（本工具不传）。
  - 响应：`Response.{ Query, Pages, Version, Msg, RequestId }`；`Pages` 是**字符串数组**，每个元素本身是一段 JSON 文本，
    含 `title` / `url` / `date` / `passage`（标准摘要）/ `content`（动态摘要）/ `site` / `score` / `favicon` / `pics` 等。
  - 错误：`Error.{Code, Message}`，错误码 `InternalError` / `InvalidParameter` / `RequestLimitExceeded` / `ResourceNotFound` /
    `ResourceUnavailable` / `UnauthorizedOperation`；另有 `Msg`（如 `hit black query`）。

## 设计

### 决策

1. **接入方式**：服务 API KEY + `Authorization: Bearer`，端点根 `https://api.wsa.cloud.tencent.com`，路径 `/SearchPro`。
   复用 `backends.rs::bearer()`；不新增依赖、不实现 TC3 签名。
2. **配置键与链序**：`[websearch].yuanbao_key`；`TABLE` 末尾追加一行，链序 `Tavily → DeepSeek → 元宝`。
   未配置 key 时在构造期剔除（与既有一致，零配置用户链仍为空）。
3. **请求**：
   - `POST /SearchPro`，body：`{"Query": <query>, "Cnt": <cnt>, "NeedContent": false}`。
   - `Cnt` 取合法档 10/20/30/40/50 中**最小的 ≥ clamped limit 的档**（`limit` 已 clamp 到 `1..=20`，故实际只可能 10 或 20）。
   - 不传 `Mode` / `Site` / `Industry` / `Switch` / `Freshness` / `Deeplinks`（工具不暴露这些旋钮）。
4. **响应映射**（`parse(Kind::Yuanbao, body)`）：
   - 顶层取 `Response` 对象；`Response.Pages` 是数组（**缺失 / null / 非数组 ⇒ Err**，链继续换下一家）。
   - 每个元素是字符串 → `serde_json::from_str` 成对象；非字符串/坏 JSON/非对象/无有效 `url` ⇒ 跳过该条（容错不 panic）。
   - 字段：`title → title`、`url → url`；`snippet` 取 `passage`，缺失/`null`/空则回退 `content`；其余字段忽略。
   - `Response.Pages == []` ⇒ `Ok(0)`（真没结果，链**停**）。
   - 错误信封：`Response.Error`（取 `Code` + `Message`）→ `Err`；无 `Pages` 且 `Response.Msg` 非空 → `Err`（带 `Msg`）；否则 `Err("yuanbao 响应缺少 Response.Pages 数组")`。
   - 顶层不是对象 / 非 JSON ⇒ `Err`（沿用 `parse` 的 JSON 解析错误路径）。
5. **标识与文案**：`kind_slug(Kind::Yuanbao) == "yuanbao"`（`[via yuanbao]` / fixtures 名 / 错误理由）；
   链为空与 `degraded_hint` 文案列出 `deepseek_key / tavily_key / yuanbao_key`。
6. **不变**：预算切片（30s / MIN_SLICE 8s）、去重、`SNIPPET_MAX_CHARS=300`、`RESPONSE_CAP=2MiB`、`Aborted` 停链、
   `is_error` 语义、`NeedContent:false`（正文由 `webfetch` 抓）、不读任何环境变量、工具面恒 9 个。

### 数据流

```
[websearch] config.toml: deepseek_key / tavily_key / yuanbao_key
  → parse_websearch → WebSearchConfig{.., yuanbao_key}
  → resolve_backends(TABLE) → Vec<Backend>（未配 key 行剔除；顺序 Tavily→DeepSeek→Yuanbao）
  → WebSearchTool::call → run_chain → attempt
      → plan(client, Backend, query, limit) → POST /SearchPro {Query,Cnt,NeedContent:false} + Bearer
      → fetch_capped → parse(Kind::Yuanbao, body) → Vec<SearchHit> → 既有渲染
```

### 接口变更

- `ys_tools_web::Kind` 增 `Yuanbao`（穷尽 `match` 的编译错误把所有落点指出来）。
- `ys_tools_web::WebSearchConfig` 增 `pub yuanbao_key: Option<String>`；`key_for("yuanbao_key")` 走表校验后匹配。
- `ys_tools_web::KEY_SPECS` 自动多一项 `yuanbao_key`（由 `TABLE` 派生）。
- `apps/ys-agent`：`RawWebSearch.yuanbao_key`、`parse_websearch`、`set_websearch_key` 的字段匹配臂。
- 无新 crate、无新依赖、无签名变化。

## 涉及文件

- 修改（核心）：`adapters/tools-web/src/{lib.rs, backends.rs, search.rs}`
- 修改（测试）：`adapters/tools-web/tests/{mapper.rs, contracts.rs, tools.rs, harvest.rs, fixtures/README.md}`
- 新增（测试）：`adapters/tools-web/tests/fixtures/yuanbao_{ok,empty,error}.json`
- 修改（app 配置/UI）：`apps/ys-agent/src/{config.rs, init.rs, help.rs, main.rs, view.rs, capabilities.rs}`、
  `apps/ys-agent/tests/{init_cli.rs, degraded_search.rs}`、`crates/ys-tui-coding/src/{view.rs, prompter.rs}`
- 修改（文档）：`docs/design-final/tools-web.md`、`docs/adr/0016-web-tools-design.md`、`AGENTS.md`、`apps/ys-agent/README.md`

## 测试策略

### 测试合同（Phase 3 审查依据）

#### N1: `yuanbao_key` 进入配置契约
- **验收方法**: `cargo test -p ys-tools-web --test contracts` — `key_for("yuanbao_key")` 取值、空/空白算未配、`KEY_SPECS` 三项
- **优先级**: 必测
- **验收人**: review subagent

#### N2: 链序 `Tavily → DeepSeek → Yuanbao`，未配 key 剔除
- **验收方法**: `cargo test -p ys-tools-web --test contracts`（`chain_order_puts_tavily_first` 更新为三项）+ `lib.rs` 单测
- **优先级**: 必测
- **验收人**: review subagent

#### N3: 请求构造正确
- **验收方法**: `cargo test -p ys-tools-web --test mapper` — `plan` 对 `Kind::Yuanbao`：POST、URL `…/SearchPro`、`Authorization: Bearer`、body `{Query,Cnt,NeedContent:false}`、`Cnt` 合法档、无 key 报错点名 `websearch.yuanbao_key`
- **优先级**: 必测
- **验收人**: review subagent

#### N4: 响应解析三态与容错
- **验收方法**: `cargo test -p ys-tools-web --test mapper` — 三份 fixture（ok/empty/error）；`Pages` 缺失/null/非数组 ⇒ Err；坏元素跳过；`passage` 优先 `content` 回退；非对象顶层不 panic
- **优先级**: 必测
- **验收人**: review subagent

#### N5: 链驱动语义延续
- **验收方法**: `cargo test -p ys-tools-web --test tools` — 元宝作为后续顺位胜出时 `[via yuanbao]` + `fell back after`；空结果停链；`Aborted` 停链；三元宝链渲染
- **优先级**: 必测
- **验收人**: review subagent

#### N6: `kind_slug` / 降级文案
- **验收方法**: `cargo test -p ys-tools-web --test contracts --test tools` — `kind_slug(Yuanbao)=="yuanbao"`；链为空文案含 `yuanbao_key`
- **优先级**: 必测
- **验收人**: review subagent

#### N7: app/UI 配置接缝同步
- **验收方法**: `cargo test -p ys-agent`（config / init / help / view）+ `cargo test -p ys-tui-coding`（prompter） — 快照全部包含 `yuanbao_key`
- **优先级**: 必测
- **验收人**: review subagent

#### N8: 全量测试与 lint
- **验收方法**: `./scripts/par-test.sh` 全绿；`python3 scripts/lint-fn-length.py` 通过；`cargo clippy --all-targets` 无新增告警
- **优先级**: 必测
- **验收人**: review subagent

#### N9: 变异验证
- **验收方法**: 注入 4 条 bug（改 `Pages` 键名、`passage`/`content` 顺序反转、`NeedContent` 删掉、`TABLE` 顺序错）→ 对应用例必须变红，恢复后全绿
- **优先级**: 必测
- **验收人**: review subagent

#### N10: 真实凭证采集（人工）
- **验收方法**: 配 `yuanbao_key` 后 `cargo test -p ys-tools-web --test harvest -- --ignored harvest_yuanbao`
- **优先级**: 可推迟（`#[ignore]`，不进 CI）
- **验收人**: 用户

#### 护栏: 既有两家行为逐字节不变
- **验收方法**: 既有 `deepseek_*` / `tavily_*` fixture、`tools.rs` 全部用例不改断言仍通过（除链序与键表快照必然更新处）
- **优先级**: 必测
- **验收人**: review subagent

### 测试框架与命令

- 单元/集成：`./scripts/par-test.sh`（唯一入口）；定向：`cargo test -p ys-tools-web`、`cargo test -p ys-agent`、`cargo test -p ys-tui-coding`
- lint：`python3 scripts/lint-fn-length.py`
- 变异：手工注入后定向重跑对应测试（N9）

## 波及文档

- `docs/design-final/tools-web.md`（新增「2026-12-21 增补：元宝搜索后端」节 + 常量/测试计数更新）
- `docs/adr/0016-web-tools-design.md`（修订记录追加一条）
- `AGENTS.md`（`[websearch]` 键名清单）
- `apps/ys-agent/README.md`（`[websearch]` 键名、`/login` 搜索后端示例）

## 风险与注意事项

1. `Pages` 元素是**双层编码 JSON**（字符串里嵌 JSON）：解析失败必须逐条容错，不能整份失败。
2. `Cnt` 合法值是 10/20/30/40/50，与既有 `limit`（1..=20）不同：向上取合法档且测试钉死。
3. 错误响应可能落在 `Response.Error` 或顶层 `Error`（文档措辞「将返回 Error 对象」），解析器两者都认，避免把错误当空结果。
4. 既有契约测试逐字快照（`KEY_SPECS`、`/login` 选项、`init` 模板、降级文案）必须同步更新，不是回归。
5. 请求不带 `Accept-Encoding: gzip`（`reqwest` 未开 `gzip` feature）⇒ 走 identity 响应，不需要解压。
