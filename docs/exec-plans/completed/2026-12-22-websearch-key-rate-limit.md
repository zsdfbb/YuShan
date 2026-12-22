# websearch 按 key 月度配额 + `backend` 参数 + 429 冷却 执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 上下文引用：`docs/design-plans/2026-12-22-websearch-key-rate-limit.md`
> 设计依据：`docs/arch/websearch-key-rate-limit/design.md` + `docs/adr/0086-websearch-monthly-quota.md`

## 接口冻结（soft 依赖的前提）

- `ys_tools_web::Quota`：`Quota::new(now: u64)` / `Quota::load(path, now) -> Quota` / `quota.verdict(kind, cap, now) -> Verdict` /
  `quota.reserve(kind, cap, now) -> bool` / `quota.settle(kind, RateLimited { retry_after }, now)` /
  `quota.reset(kind, now)` / `quota.snapshot(now) -> Vec<QuotaRow>` / `quota.persist() -> Result<(), String>`
- `ys_tools_web::Verdict { Allow, Exhausted { used: u32, limit: u32, month: u32 }, Cooling { until: u64 } }`
- `ys_tools_web::QuotaRow { kind: Kind, used: u32, cap: Option<u32>, month: u32 }`
- `ys_tools_web::WebConfig::with_quota_path(self, path: PathBuf) -> Self` / `WebConfig::quota(&self) -> Arc<Quota>` /
  `WebConfig::with_logger(self, Arc<dyn Fn(&str) + Send + Sync>) -> Self`
- `ys_tools_web::WebSearchConfig` 新字段：`tavily_monthly_limit: Option<u32>` / `deepseek_monthly_limit: Option<u32>` /
  `yuanbao_monthly_limit: Option<u32>`；常量 `DEFAULT_TAVILY_MONTHLY_LIMIT = 1000`、`DEFAULT_DEEPSEEK_MONTHLY_LIMIT = 0`、
  `DEFAULT_YUANBAO_MONTHLY_LIMIT = 2000`
- `ys_tools_web::Backend.cap: Option<u32>`；`ys_tools_web::LIMIT_SPECS: &[LimitSpec]`（`{ field, default_limit }`，**只进注释块**）
- `ys_tools_web::ChainOutcome::Blocked { reasons: Vec<String> }`
- `ys_tools_web::FetchError::Status { status: u16, url: String, retry_after: Option<u64> }`
- `ys_tools_web::run_chain(..., quota: Option<&Quota>, now: u64)`（8 参，`#[allow(clippy::too_many_arguments)]`）
- `ys_config::ConfigPaths.quota: PathBuf`（`<root>/websearch-quota.json`）
- `ys_tui_coding::SearchQuotaEntry { name: String, used: u32, limit: Option<u32> }`；`CodingView.search_quota: Vec<SearchQuotaEntry>`

## 基线

- **基线 ref**: 由 `baseline.sh` 填写（Phase 3.0）
- **工作区快照**: 由 `baseline.sh` 填写

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | `tools-web` 核心：`Quota` 月度记账（UTC 窗口 + 持久化）、`run_chain` 配额/冷却闸与 `Blocked`、`backend` 参数、`FetchError::Status` 带 `Retry-After`、换 key 归零；既有链序与渲染契约不破 | `adapters/tools-web/src/quota.rs`, `adapters/tools-web/src/lib.rs`, `adapters/tools-web/src/backends.rs`, `adapters/tools-web/src/search.rs`, `adapters/tools-web/src/net.rs`, `adapters/tools-web/tests/contracts.rs`, `adapters/tools-web/tests/tools.rs`, `adapters/tools-web/tests/network.rs`, `adapters/tools-web/tests/mapper.rs`, `adapters/tools-web/tests/harvest.rs` | — | L | deep |
| U2 | 配置面：`[websearch]` 三键解析进 `WebSearchConfig`、`ConfigPaths.quota` 派生、`init` 模板只把 `LIMIT_SPECS` 进注释行、`help` 列出键 | `crates/ys-config/src/paths.rs`, `apps/ys-agent/src/config.rs`, `apps/ys-agent/src/init.rs`, `apps/ys-agent/src/help.rs`, `apps/ys-agent/tests/init_cli.rs`, `apps/ys-agent/tests/help_cli.rs` | U1(hard) | M | deep |
| U3 | 装配与显示：`WebConfig::with_quota_path` 接上、`view0`/`push_view` 投影 `search_quota`、`/status` 追加用量行（无已配后端则省略） | `apps/ys-agent/src/main.rs`, `apps/ys-agent/src/view.rs`, `apps/ys-agent/src/app_loop.rs`, `crates/ys-tui-coding/src/view.rs`, `crates/ys-tui-coding/src/commands.rs` | U1(hard), U2(hard) | M | shallow |

## 单元详情

### U1 — `tools-web` 核心（quota / 闸 / backend / 429 冷却） [deep]

- **涉及文件**: `adapters/tools-web/src/quota.rs` (新建), `adapters/tools-web/src/{lib,backends,search,net}.rs` (修改),
  `adapters/tools-web/tests/{contracts,tools,network,mapper,harvest}.rs` (修改)
- **测试场景**: 月窗纯函数（UTC 边界、闰年、跨月归零）；`verdict`/`reserve`/`settle`/`reset`/`snapshot`；
  超限跳链（`[via …]` + `fell back after` 顺序与文案）；全挡 `Blocked` 零请求；`backend` 合法/非法/未配 key；
  429 冷却（`Retry-After` 有/无/非 429）；持久化往返 + 0600 + 坏文件当空；换 key 归零、同 key 重写不归零；
  契约：`[websearch]` 键快照加三键、链序不变、`fixed order` 保留、print 守卫加 `quota.rs`
- **验证命令**:
  - `cargo test -p ys-tools-web --lib` — 全过（含 quota 单测）
  - `cargo test -p ys-tools-web --test contracts --test tools --test mapper --test network` — 全过
  - `python3 scripts/lint-fn-length.py` — 全部 ≤ 100 行
- **变异要求**（实现与 review 必做，至少 1 条以上）：
  - M2：把闸条件 `used >= cap` 改 `>` 或去掉闸 → 超限跳链用例红
  - M4：把 `reserve` 挪到 `Ok` 分支之后 → 发出即计用例红
  - M5：429 判断改 `!= 429` / 不写 `cooldown_until` → 冷却用例红
  - M3：`Blocked` 折回 `Failed` → 全挡文案断言红
- **说明**: `Quota` 用 `Mutex<[Entry; 3]>`（`Kind` 无 `Hash`，用下标函数）；`persist` 在 `call` 末尾经
  `spawn_blocking` 一次原子写（失败只走注入 logger / 静默）；`run_chain` 8 参加 `#[allow(clippy::too_many_arguments)]`；
  穷尽字面量 `WebSearchConfig` 6 处、`Backend` 5 处（编译报错逐处补）；`FetchError::Status` 加 `retry_after` 波及
  `net.rs:126`、`tests/network.rs:295`、`fetch.rs` 兜底分支
- **MANUAL_ACK_REQUIRED**: 无

### U2 — 配置面（`config.rs` / `paths.rs` / `init` / `help`） [deep]

- **涉及文件**: `crates/ys-config/src/paths.rs` (修改), `apps/ys-agent/src/config.rs` (修改),
  `apps/ys-agent/src/init.rs` (修改), `apps/ys-agent/src/help.rs` (修改),
  `apps/ys-agent/tests/{init_cli,help_cli}.rs` (修改)
- **测试场景**: `parse_websearch` 三键（缺省/合法/非法类型只丢该条并落日志）；`ConfigPaths.quota` 随 `--config` 派生；
  `init` 模板生效行仍只有 `[websearch]` + 三个空 key，三个 `*_monthly_limit` 只在 `# ` 注释行且取消注释合法 TOML；
  `init` 已有配置只补缺失 key 不改注释/未知键；`help` 列出三键
- **验证命令**:
  - `cargo test -p ys-agent --lib config` — 全过
  - `cargo test -p ys-agent --lib init` — 全过
  - `cargo test -p ys-agent --test init_cli --test help_cli` — 全过
  - `cargo test -p ys-config --lib` — 全过
- **变异要求**: M12：把 `LIMIT_SPECS` 接进 `doc.set_str` 循环 → `template_only_writes_blank_websearch_keys` 红；
  `parse_websearch` 三键漏一个 → 对应 config 用例红
- **deps 理由**: `U1(hard)` — 需 `WebSearchConfig` 三个新字段与 `LIMIT_SPECS` 落地才能编译
- **说明**: `sanitize_uint(..., 0u32, ...)` 逐键解析（`0` 合法 = 不限）；`ConfigPaths::from_root` 加
  `quota: root.join("websearch-quota.json")`，`resolve_with_cli_config_derives_all_paths_from_parent` 断言加一行；
  `init.rs` 的 `render_new` 与 `render_block` 只把 `LIMIT_SPECS` 排进注释行（**绝不**进 `KEY_SPECS` 的 `set_str` 循环）
- **MANUAL_ACK_REQUIRED**: 无

### U3 — 装配与 `/status` 用量行 [shallow]

- **涉及文件**: `apps/ys-agent/src/main.rs` (修改), `apps/ys-agent/src/view.rs` (修改),
  `apps/ys-agent/src/app_loop.rs` (修改), `crates/ys-tui-coding/src/view.rs` (修改),
  `crates/ys-tui-coding/src/commands.rs` (修改)
- **测试场景**: `CodingView::search_quota` 空 ⇒ `status_text` 无 `websearch` 行；有 ⇒
  `websearch  tavily 137/1000 · deepseek 4/∞ · yuanbao 12/2000 (UTC month)`；`∞` 语义（`limit: None`）；
  `view.rs` 的 `search_quota_rows(web, cfg)` 投影；`main.rs:3665` 接 `.with_quota_path(paths.quota.clone())` 与
  `.with_logger(...)`；`view0` / `push_view` 填 `search_quota`（`build_view` 签名不动，`build_view_with_loop` 加参数）
- **验证命令**:
  - `cargo test -p ys-tui-coding --lib commands` — 全过
  - `cargo test -p ys-agent --lib view` — 全过
  - `cargo test -p ys-agent --lib app_loop` — 全过
- **变异要求**: M9：`status_text` 的"空则省略"改成恒输出（或去掉行）→ 对应用例红
- **deps 理由**: `U1(hard)` — 需 `WebConfig::quota()` / `Quota::snapshot`；`U2(hard)` — 需 `ConfigPaths.quota` 与
  `WebSearchConfig` 三键
- **说明**: `CodingView` 的 `Default`/`for_test` 字面量加 `search_quota: Vec::new()`；`status_text` 在 `skills` 行后或
  `tools` 行后追加（仅 `!view.search_quota.is_empty()` 时）；`view.rs` 的 `search_quota_rows` 受 `KEY_SPECS` 顺序驱动
- **MANUAL_ACK_REQUIRED**: 无

## 验证清单

- [ ] 每个不变量都有对应用例，且能被破坏后变红（M1–M13）
- [ ] `bash /home/zs/.yushan/skills/sequential-workflow/scripts/check-dag.sh docs/exec-plans/2026-12-22-websearch-key-rate-limit.md` — PASS
- [ ] `./scripts/par-test.sh` 全绿（N13）
