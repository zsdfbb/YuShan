# websearch 按 key 月度配额 + `backend` 参数 + 429 冷却 设计计划

> 日期：2026-12-22 ｜ 上游：`docs/arch/websearch-key-rate-limit/design.md`（+ `context.md` / `review.md`）｜
> 决策：`docs/adr/0086-websearch-monthly-quota.md`
> 本文件只记「要建什么、怎么验」；设计论证见 `design.md` §8。

## 背景

- 目标：**降低 websearch 付费成本**。Tavily 1000 次/月免费、元宝 2000 次/月免费、DeepSeek 无免费额度。
- 现状：`websearch` 每次从链序第一家开始打（`adapters/tools-web/src/search.rs:140`），**无用量记忆**；
  非 2xx 在 `net.rs:125` 直接 return、不读 `Retry-After`；schema 只有 `query` / `limit`（`search.rs:58`）。
- 要加：本地月度配额（超限跳过该家继续链、免费耗尽自然落 DeepSeek）、`backend` 参数（模型指定元宝）、
  429 冷却、`/status` 用量行、`[websearch]` 三个 `*_monthly_limit` 键。

## 设计

- **状态**：`Quota`（`Mutex<[Entry; 3]>`，按 `Kind` 下标）挂 `WebConfig` 的 `Arc<Quota>`，随 clone 共享；
  `Entry { month: u32, used: u32, cooldown_until: u64 }`；`month != 当月` 视 `used = 0`（UTC 自然月）。
- **落盘**：`<root>/websearch-quota.json`（`ConfigPaths.quota`）；0600 原子写；`spawn_blocking`；
  失败静默（可选注入 logger）。
- **配置**：`[websearch]` 增 `tavily_monthly_limit`(默认 1000) / `deepseek_monthly_limit`(0) /
  `yuanbao_monthly_limit`(2000)；`0` = 不限；解析进 `WebSearchConfig` → `Backend.cap: Option<u32>`。
- **闸门**：`run_chain` 内 `verdict`（读，规划切片）→ `reserve`（原子重检 + `used += 1`，在 `.await` 前）→
  `settle`（429 写冷却）；全被挡 ⇒ 新 `ChainOutcome::Blocked { reasons }`。
- **429 冷却**：`FetchError::Status { status, url, retry_after: Option<u64> }`（仅 429 读头）；
  `until = now + min(retry_after.unwrap_or(60), 3600)`。
- **`backend` 参数**：schema 加可选 `backend`（enum 从 `TABLE` 派生）；合法 ⇒ `focus_chain` 只留该家；
  非法 ⇒ `ToolError::InvalidInput`；未配 key ⇒ `is_error` 文本；指定家仍受配额/冷却闸。
- **换 key 归零**：`set_search_config` 比较旧链/新链同 kind 的 `key`（不等且任一 `Some`）⇒ `reset(kind)`；
  同 key 重写不归零。
- **`/status`**：`CodingView.search_quota: Vec<SearchQuotaEntry>`，`status_text` 追加一行。

## 涉及文件

- 新增: `adapters/tools-web/src/quota.rs`
- 修改（U1）: `adapters/tools-web/src/{lib,backends,search,net}.rs`、
  `adapters/tools-web/tests/{contracts,tools,harvest,mapper,network}.rs`、`adapters/tools-web/Cargo.toml`（如需）
- 修改（U2）: `crates/ys-config/src/paths.rs`、`apps/ys-agent/src/{config,init,main,help}.rs`、
  `apps/ys-agent/tests/{init_cli,help_cli}.rs`
- 修改（U3）: `crates/ys-tui-coding/src/{view,commands}.rs`、`apps/ys-agent/src/{view,app_loop}.rs`
- 文档（Phase 4）: `docs/design-final/{tools-web,config-toml,coding-agent-tui}.md`
  （+ `AGENTS.md`、`apps/ys-agent/README.md` 的 `[websearch]` 键）

## 测试策略

### 测试合同（Phase 3 审查依据）

#### N1: 月窗纯函数与跨月归零（UTC）
- **验收方法**: `cargo test -p ys-tools-web --lib quota` — `month_of` 边界（`2025-12-31T23:59:59Z → 202512`、
  `+1s → 202601`、闰年 2/29 正确）；槽里 `month != 当前月` ⇒ `used` 视 0
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N2: 超限只跳过该家（不是全链报错）
- **验收方法**: `cargo test -p ys-tools-web --test tools` — `cap=Some(1)` 且 `used=1` ⇒ 该家 0 次 HTTP，
  落到下一家成功，结果含 `[via <next>]` 与 `fell back after: … monthly quota exhausted`
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N3: 全部被挡 ⇒ `Blocked` 且 0 请求
- **验收方法**: `cargo test -p ys-tools-web --test tools` — 各家都超限/冷却 ⇒ `ChainOutcome::Blocked`，
  mock server 收到 0 请求，`is_error=true`，文案含 `no request was sent`
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N4: 发出即计（先占后发）
- **验收方法**: `cargo test -p ys-tools-web --lib quota` + `--test tools` — `reserve` 在一次尝试前 +1；
  失败/超时/429 不退；`plan` 失败不计；并发抢最后名额不超发
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N5: 429 冷却（读 `Retry-After`，缺省 60s，封顶 3600s）
- **验收方法**: `cargo test -p ys-tools-web --test tools` — 429 + `Retry-After: 120` ⇒ 下次同家 0 请求、
  理由含 `cooling down`；无头 ⇒ 60s；非 429 不冷却；持久化后新句柄仍冷却
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N6: 持久化往返 / 0600 / 坏文件当空
- **验收方法**: `cargo test -p ys-tools-web --lib quota` — 写盘后新建读回同值；文件权限 0600；
  坏 JSON ⇒ 空账、不 panic；`with_quota_path` 后 `load` 一次
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N7: `backend` 参数
- **验收方法**: `cargo test -p ys-tools-web --test tools` + `--test contracts` — 合法值只打该家（另一 mock 0 请求）；
  非法值 `ToolError::InvalidInput` 且 0 请求；合法未配 key ⇒ `is_error` 点名该键；指定家超额仍被闸挡；schema enum 由 TABLE 派生
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N8: 换 key 归零 / 同 key 重写不归零
- **验收方法**: `cargo test -p ys-tools-web --lib` — `set_search_config` 改 `tavily_key` ⇒ `tavily` 的 `used` 归零；
  同 key 重传（或只改额度键）⇒ `used` 不变；改别家 key 不动它
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N9: `/status` 用量行
- **验收方法**: `cargo test -p ys-tui-coding --lib` — `search_quota` 空 ⇒ 无该行；有 ⇒
  `websearch  tavily 137/1000 · deepseek 4/∞ · yuanbao 12/2000 (UTC month)`；`cargo test -p ys-agent --lib view` 投影
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N10: 契约不破
- **验收方法**: `cargo test -p ys-tools-web --test contracts` — `[websearch]` 键快照加三键；链序仍
  `[Tavily, Deepseek, Yuanbao]`；`description` 仍含 `fixed order`；print 守卫清单加 `quota.rs`
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N11: 锁不跨 `.await`
- **验收方法**: 代码审查 + `cargo clippy --all-targets` — `reserve`/`settle` 在 `fetch_capped().await` 前后各自独立同步块
- **优先级**: 必测 ｜ **验收人**: review subagent（deep 机械核对）

#### N12: `LIMIT_SPECS` 只进注释块
- **验收方法**: `cargo test -p ys-agent --lib init` + `cargo test -p ys-agent --test init_cli` —
  模板生效行仍只有 `[websearch]` 与三个空 key；三个 `*_monthly_limit` 只以 `# ` 注释行出现且取消注释是合法 TOML
- **优先级**: 必测 ｜ **验收人**: review subagent

#### N13: 全量测试 + lint + clippy
- **验收方法**: `./scripts/par-test.sh` 全绿；`python3 scripts/lint-fn-length.py` 通过；
  `cargo clippy --all-targets` 无新增告警
- **优先级**: 必测 ｜ **验收人**: review subagent

### 护栏（既有行为不得回归）

- **G1 链序不变**：`resolve_backends` 未配 key 行仍剔除；链序 `Tavily → DeepSeek → Yuanbao`（`contracts.rs:71`）。
- **G2 零配置链空**：`WebSearchConfig::default()` ⇒ 空链 + `degraded_hint`（`contracts.rs:60`）。
- **G3 预算切片行为不变**：预算不足以给 `MIN_SLICE` 时零请求、逐条留痕（`tests/tools.rs:438`）。
- **G4 `WebConfig::from_config` 签名不变**：38 处既有测试构造零改动（`with_quota_path` 可选接）。
- **G5 无环境变量**：不新增任何 `YUSHAN_*` 读点；`degraded_hint` 不因新字段改变既有文案（除非新增说明）。
- **G6 不 print**：`tools-web` 全部源码（含新 `quota.rs`）无 `println!`/`eprintln!`/`dbg!`。

### 测试框架与命令

- 单元：`cargo test -p ys-tools-web --lib`、`cargo test -p ys-agent --lib`、`cargo test -p ys-tui-coding --lib`
- 集成：`cargo test -p ys-tools-web --test tools --test contracts --test mapper --test network`
- 全量：`./scripts/par-test.sh`（含函数长度 lint）
- 变异：每条不变量 M1–M13 已给变异靶，实现与 review 各做至少 1 条（改坏源代码 → 对应用例必须红 → 恢复）

## 波及文档

- `docs/design-final/tools-web.md`（配额/冷却/`backend` 参数段）
- `docs/design-final/config-toml.md`（`[websearch]` 三个新键）
- `docs/design-final/coding-agent-tui.md`（`/status` 行）
- `AGENTS.md`（`[websearch]` 键清单）、`apps/ys-agent/README.md`（配置键表）
- `docs/TODO.md`（如有条目）

## 风险与注意事项

- `Kind` 无 `Hash` ⇒ `Quota` 用定长数组 `[Entry; 3]` + `Kind` 下标函数（不改 `Kind` 派生）。
- `log_line` 是 `apps/ys-agent/src/main.rs:894` 的 `pub(crate)`，`tools-web` 调不到 ⇒ `WebConfig::with_logger`。
- `run_chain` 将到 8 参数 ⇒ `#[allow(clippy::too_many_arguments)]`。
- 穷尽字面量：`WebSearchConfig` 6 处、`Backend` 5 处，编译报错逐处补。
- `FetchError::Status` 加字段波及 `tests/network.rs:295` 与 `fetch.rs` 兜底分支。
- `contracts.rs:167` 的 print 守卫是 8 文件硬编码清单 ⇒ 加 `quota.rs`。
