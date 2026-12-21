# 元宝搜索（SearchPro）搜索后端 执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 上下文引用：`docs/design-plans/2026-12-21-yuanbao-search.md`

## 接口冻结（soft 依赖的前提）

- `ys_tools_web::Kind::Yuanbao`（新变体，`kind_slug` = `"yuanbao"`）
- `ys_tools_web::WebSearchConfig.yuanbao_key: Option<String>`；`KEY_SPECS` 第三项 `{field:"yuanbao_key", is_url:false}`
- `ys_tools_web::TABLE` 末行 `{Kind::Yuanbao, endpoint:"https://api.wsa.cloud.tencent.com", key_field:"yuanbao_key"}`
- 请求 `POST /SearchPro` body `{"Query","Cnt","NeedContent":false}` + `Authorization: Bearer`

## 基线

- **基线 ref**: `<baseline.sh 填写>` · **工作区快照**: `<快照路径>`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | 元宝搜索作为第三家后端：plan/parse 按上述契约工作，链序与键表由 TABLE 派生，既有两家行为不变 | `adapters/tools-web/src/*.rs`, `adapters/tools-web/tests/**` | — | L | deep |
| U2 | 配置与 init/help 快照同步：`yuanbao_key` 可读写、模板与帮助文案列出三键 | `apps/ys-agent/src/config.rs`, `apps/ys-agent/src/init.rs`, `apps/ys-agent/src/help.rs`, `apps/ys-agent/src/main.rs`, `apps/ys-agent/tests/*.rs`, `AGENTS.md`, `apps/ys-agent/README.md` | U1(hard) | M | shallow |
| U3 | `/login` 选择器与视图快照同步：`search: yuanbao_key` 可选中并热生效 | `crates/ys-tui-coding/src/*.rs`, `apps/ys-agent/src/view.rs`, `apps/ys-agent/src/capabilities.rs` | U1(hard) | M | shallow |

## 单元详情

### U1 — 元宝搜索后端核心  [deep]
- **涉及文件**: `adapters/tools-web/src/{lib.rs, backends.rs, search.rs}` (修改),
  `adapters/tools-web/tests/{mapper.rs, contracts.rs, tools.rs, harvest.rs, fixtures/README.md}` (修改),
  `adapters/tools-web/tests/fixtures/yuanbao_{ok,empty,error}.json` (新建)
- **测试场景**: 键表/链序快照、plan 请求构造（method/URL/Bearer/body/Cnt 档位/无 key 报错）、parse 三态与容错（Pages 双层 JSON、坏元素跳过、passage→content 回退、Response.Error/Msg）、链驱动（via/fell back/空结果停/Abort）
- **验证命令**:
  - `cargo test -p ys-tools-web --lib` — 全过
  - `cargo test -p ys-tools-web --test mapper --test contracts --test tools` — 全过
- **变异要求**（实现与 review 必做）：`Pages` 键名改错 / `passage`→`content` 顺序反转 / 删 `NeedContent:false` / TABLE 顺序改错 → 对应用例变红
- **MANUAL_ACK_REQUIRED**: [ ] 用户配真实 `yuanbao_key` 后跑 `harvest --ignored`（可推迟）

### U2 — app 配置与 init/help  [shallow]
- **涉及文件**: `apps/ys-agent/src/config.rs` (修改), `apps/ys-agent/src/init.rs` (修改), `apps/ys-agent/src/help.rs` (修改), `apps/ys-agent/src/main.rs` (修改), `apps/ys-agent/tests/init_cli.rs` (修改), `apps/ys-agent/tests/degraded_search.rs` (修改), `AGENTS.md` (修改), `apps/ys-agent/README.md` (修改)
- **验证命令**: `cargo test -p ys-agent` — 全过（config/init_cli/help 用例含 `yuanbao_key`）
- **deps 理由**: `U1(hard)` — 需 `WebSearchConfig.yuanbao_key` 与 `KEY_SPECS` 第三项落地才能编译
- **说明**: `init::render_new` 注释链序改为 `tavily → deepseek → yuanbao`；`main.rs` 的 init 报告文案列出三键；`parse_websearch` / `set_websearch_key` 加臂

### U3 — `/login` 选择器与视图  [shallow]
- **涉及文件**: `crates/ys-tui-coding/src/view.rs` (修改), `crates/ys-tui-coding/src/prompter.rs` (修改), `apps/ys-agent/src/view.rs` (修改), `apps/ys-agent/src/capabilities.rs` (修改)
- **验证命令**:
  - `cargo test -p ys-tui-coding --lib prompter` — 全过
  - `cargo test -p ys-agent --lib view` — 全过
- **deps 理由**: `U1(hard)` — 需 `KEY_SPECS` 三项与 `Kind::Yuanbao` 落地
- **说明**: `CodingView::for_test` 的 `search_backends` 增第三项；`prompter.rs` 期望选项串追加 `search: yuanbao_key`；`view.rs` 测试补 `yuanbao_key` 断言；`capabilities.rs` 视需要补元宝写入回显（链含 `yuanbao`）

## 验证清单
- [ ] 每个不变量都有对应用例，且能被破坏后变红
- [ ] `bash scripts/check-dag.sh [ROOT] docs/exec-plans/2026-12-21-yuanbao-search.md` — PASS
- [ ] `./scripts/par-test.sh` 全绿
