# tools-web（`websearch` / `webfetch`）执行计划

> 每个任务按目录划分。按依赖顺序执行。
> 上下文引用：`docs/arch/tools-web/design-plan.md`（测试合同 S1–S14）

## 任务清单

### Task 1: crates/ys-tool + adapters/tools-basic — `append_notices` 上提 [type=impl]
- **涉及目录**: `crates/ys-tool/src/`, `adapters/tools-basic/src/`
- **涉及文件**: `crates/ys-tool/src/notice.rs`(新), `crates/ys-tool/src/lib.rs`, `adapters/tools-basic/src/lib.rs`, `adapters/tools-basic/src/{grep,find,ls}.rs`
- **描述**: 把 `adapters/tools-basic/src/lib.rs:77-87` 的 `search::append_notices`（8 行纯函数）搬到 `crates/ys-tool/src/notice.rs` 并 `pub use notice::*`；`tools-basic` 的三处调用点（`grep.rs:269`/`find.rs:218`/`ls.rs:129`）改用 `ys_tool::append_notices`；原 `search::append_notices` 保留为一行委托（或删除并改完三处）
- **关联测试任务**: T2

### Task 2: 上提后输出逐字节不变 [type=test]
- **涉及文件**: `adapters/tools-basic/src/{grep,find,ls}.rs`（测试段）
- **描述**: 断言三工具的 notice 形态（`\n\n[a. b]`）**逐字节不变**；变异：改分隔符 `. ` → 既有测试变红
- **验证方法**: `cargo test -p ys-tool -p ys-tools-basic` — 全 passed
- **关联 impl**: T1

### Task 3: adapters/tools-web — crate 骨架 + `WebConfig` [type=impl]
- **涉及目录**: `adapters/tools-web/`, `Cargo.toml`(根)
- **涉及文件**: `adapters/tools-web/Cargo.toml`(新), `adapters/tools-web/src/lib.rs`(新), `Cargo.toml`(members +一行)
- **描述**: 新 crate（`reqwest 0.12 {json}` **不加 rustls-tls** + `htmd 0.5` + ys-tool/ys-protocol/ys-core/serde_json/async-trait/tokio）；`WebConfig{client: Option<Client>, backends: Vec<Backend>, fetched: FetchedDir}`；`enum FetchedDir{Override,Primary,Temp,None}`；`resolve_fetched_dir()`（四档，**尝试创建、失败降级**，**绝不相对路径**）；`from_env`/`with_client`/`offline`/`degraded_hint`（只产文案、**不 print**）
- **关联测试任务**: T4

### Task 4: `WebConfig` 行为 [type=test]
- **涉及文件**: `adapters/tools-web/src/lib.rs`(内联 tests)
- **描述**: S9 + S5 的解析部分 —— env 表；`offline`/`with_client`；**无任何配置时 `degraded_hint` 为 `Some`**；四档解析（无 HOME / 只读 HOME → temp；全不可用 → `None`）；**结果必为绝对路径**。用 `test_dir`（含 `pid` + 原子序号）
- **验证方法**: `cargo test -p ys-tools-web`
- **关联 impl**: T3

### Task 5: adapters/tools-web — 网络层（`guard.rs` + `net.rs`）[type=impl]
- **涉及文件**: `adapters/tools-web/src/guard.rs`(新), `adapters/tools-web/src/net.rs`(新), `adapters/tools-web/tests/common/mod.rs`(新)
- **描述**: `vet_url(&Url) -> Result<(), String>`（~35 行：scheme 白名单 / 拒 userinfo / 拒 localhost·`.local`·单标签 / IP 段判定含 **`::ffff:a.b.c.d` 递归按 v4**）；`build_client`（UA / `CONNECT_TIMEOUT` / redirect 策略）；`fetch_capped(req, cap, budget, boundary)`（**Content-Length 不当分配指令** `reserve(min(len,cap,256KiB))` / 越界即停**不排空** —— 与 `run_bounded` 相反，**须写进注释** / 逐 chunk 轮询 `is_aborted()`）。`tests/common/mod.rs`：假服务器（**脚本化应答 + delay + 超时护栏**）
- **关联测试任务**: T6

### Task 6: 网络层测试 [type=test]
- **描述**: S2/S2b/S3 —— SSRF URL 表（含 `::ffff:127.0.0.1`）；**守卫不误伤自建后端**（一对测试）；假服务器上的 超时 / **redirect 每跳重跑 vet**（302→`127.0.0.1` 被拒）/ `Content-Length: 4GiB` 不预分配 / 越界即停
- **验证方法**: `cargo test -p ys-tools-web`
- **关联 impl**: T5

### Task 7: adapters/tools-web — `convert.rs` + `store.rs` [type=impl]
- **涉及文件**: `adapters/tools-web/src/convert.rs`(新), `adapters/tools-web/src/store.rs`(新), `adapters/tools-web/tests/golden/*.html`(新)
- **描述**: `convert.rs`：`html_to_markdown(&str) -> String`（`HtmlToMarkdown::builder().skip_tags(vec![...]).build()`；跳 `script,style,noscript,svg,iframe,form,button,nav,footer,aside`，**刻意不跳 `header`**；`Err` → `is_error` 结果 + notice），模块头注明「**单函数、不流式**，`htmd` 要整块输入」。`store.rs`：`write_fetched`（**唯一 tmp 名**含 `pid`+原子序号 + `rename` 原子写）+ `sweep`（**只清 `Primary`**，best-effort 静默）。golden：5 类真实页面各 ≤200KB
- **关联测试任务**: T8

### Task 8: `convert` / `store` 测试 [type=test]
- **描述**: S4 + S5 —— `skip_tags` **移除子树**（`<script>x</script>` → `""`）；golden 5 页（nav/script 消失、正文完整）；**唯一 tmp 名**；**`sweep` 只清 `Primary`、不碰 `Override`**
- **验证方法**: `cargo test -p ys-tools-web`
- **关联 impl**: T7

### Task 9: adapters/tools-web — `backends.rs` + fixtures [type=impl]
- **涉及文件**: `adapters/tools-web/src/backends.rs`(新), `adapters/tools-web/tests/{harvest.rs, fixtures/*}`(新)
- **描述**: `enum Kind`、`const TABLE`（顺序 `已配 key 的 provider（tavily → bocha → firecrawl） → searxng`；**Firecrawl 需 key、searxng 退末位**，2026-09-18 修订见 ADR-0016）、`struct Backend`、`plan(&Backend,q,limit) -> Result<RequestBuilder,String>`、`parse(Kind, ctype, body) -> Result<Vec<SearchHit>,String>`（**纯函数**；**SearXNG 非 JSON → Err** 附 `settings.yml` 修复指引）；`SearchHit{title,url,snippet}`。fixtures：`harvest.rs` 每后端一个 `#[ignore]` 测试（env 取 key/URL，**写盘前断言 key 不出现在响应里**；**端点从 `TABLE` 取、不硬编码**）；无 key 时用手写最小 JSON + README 标注「未经真实校验」
- **关联测试任务**: T10

### Task 10: mapper 三态测试 [type=test]
- **描述**: S6 —— `_ok`/`_empty`/`_error` 三态；容错（未知/缺/`null`/非对象字段**不 panic**）；SearXNG `200+text/html` → `Err`。变异：改字段名一字母 → 红
- **验证方法**: `cargo test -p ys-tools-web`
- **关联 impl**: T9

### Task 11: adapters/tools-web — `search.rs` + `fetch.rs` 两工具面 [type=impl]
- **涉及文件**: `adapters/tools-web/src/search.rs`(新), `adapters/tools-web/src/fetch.rs`(新)
- **描述**: `search.rs`：链驱动（启动期冻结的 `Vec<Backend>`；**预算切片**按 `remaining<MIN_SLICE → 不试`；**空结果停、错误继续**；`dedupe_by_url`；全失败逐条列理由；`[via X]` 明示）。`fetch.rs`：`WebFetchTool` 全流程（vet → fetch_capped → Content-Type 分派 → convert → **文件头 2 行 + 落盘** → `head(整个文件)` → notice 与 `read` 同构）。两个 `Tool` impl 的 `spec()`/`call()` 照 `grep.rs` 风格
- **关联测试任务**: T12

### Task 12: 链 + fetch 全流程测试 [type=test]
- **描述**: S7 + S8 + S8b —— 链的降级 / 空结果停 / 预算切片 / 中止；fetch 的重定向回显 / 超 5MiB notice / 二进制错误 / charset notice / **落盘后 workspace 逐文件不变**；**跨工具**：webfetch 的绝对路径喂 `ReadTool`，`offset` 对齐
- **验证方法**: `cargo test -p ys-tools-web`
- **关联 impl**: T11

### Task 13: apps/coding-agent — 22 处连锁 + `sessions_dir` bug [type=impl]
- **涉及文件**: `apps/coding-agent/{Cargo.toml, src/{toolset.rs, prompt.rs, main.rs}}`
- **描述**: `Cargo.toml` +`ys-tools-web`；`toolset.rs`（`EXPECTED_ORDER` 追加两个；`build_tools` 加 `web: WebConfig` 参数；**两条 hint 合并**；3 处 `len()==7`→9；测试改名；2 处文案）；`prompt.rs`（`tool_snippet`/`tool_guidelines` 各 +2 分支）；`main.rs`（调用点 + **显式调清理**）；**修 `sessions_dir()` 无 HOME 时的相对路径 bug**（→ 绝对路径降级）
- **关联测试任务**: T14

### Task 14: app 侧测试 [type=test]
- **描述**: S11 + S11b —— 9 工具 + 顺序 + 穿透 `agent.tool_names()`；**两条 hint 都出现**（合并非覆盖）；`no_hint_when_both_backends_present` 改用**确定性 `WebConfig`**；两个 snippet 的**逐字断言**；**`sessions_dir` 无 HOME → 绝对路径**的回归测试
- **验证方法**: `cargo test -p ys-coding-agent`
- **关联 impl**: T13

### Task 15: 契约测试套 + 不 print 守卫 + 全局 [type=test]
- **涉及文件**: `adapters/tools-web/tests/contracts.rs`(新), `apps/coding-agent/tests/`(如需)
- **描述**: S12 + S13 + G —— `contracts.rs`（工具数/顺序、env 名快照、落盘命名形状、offset 对齐、绝对路径、清理不碰 Override）；`tools-web` 源码扫描无 print 宏；`cargo test --workspace` 全绿；`clippy --all-targets` 不新增 warning；`fmt --check`；CLI 降级端到端（受限 PATH + 空 HOME → stderr 有提示、stdout 为空）
- **验证方法**: 上述命令逐条
- **关联 impl**: T3, T5, T7, T9, T11, T13

## 验证清单
- [ ] **所有 (impl, test) 配对均已 completed**
- [ ] `cargo test --workspace` — 全绿（≥513 + 新增）
- [ ] `cargo clippy --all-targets` — 不新增 warning
- [ ] `cargo fmt --all -- --check` — 通过
