# 0086 — `websearch` 按后端 key 的月度配额 + `backend` 参数 + 429 冷却

给 `websearch` 加三个联动机制：**① 每后端月度请求上限**（`[websearch]` 的 `*_monthly_limit`，本地记账、落
`<root>/websearch-quota.json`、UTC 自然月、超限跳过该家继续链）；**② 可选 `backend` 参数**让模型直接选后端
（搜微信公众号内容走元宝）；**③ 上游 429 后本地冷却该家**（读 `Retry-After`，缺省 60s，封顶 3600s）。
链序**不变**（tavily → deepseek → yuanbao）：免费额度耗尽时自然落到不限量的 DeepSeek（付费）。

## Status

accepted（2026-10-02；设计见 [`docs/arch/websearch-key-rate-limit/design.md`](../arch/websearch-key-rate-limit/design.md)，
需求见 [`context.md`](../arch/websearch-key-rate-limit/context.md)）

## 背景

- 用户诉求（2026-10-02）：「websearch 工具需要能够限制每个 key 的请求次数」，目的是**降低成本**：
  元宝 2000 次/月免费、Tavily 1000 次/月免费、DeepSeek **无免费额度**（每次付费）。
- 已澄清的决策（用户逐条确认）：① 加参数让模型直接选后端；② 链默认按任务来，优先 tavily；
  ③ 付费家先无上限；④ 计数**持久化**、上限在 `config.toml` 配；⑤ 按**自然月**；⑥ 429 冷却一起做；
  ⑦ 免费额度耗尽后**回退 DeepSeek**；⑧ 搜微信公众号内容建议元宝（靠 ① 的 `backend` 参数实现）。
- 现状缺口：`websearch` 每次从头按链序打第一家，**无任何用量记忆**（`adapters/tools-web/src/search.rs:140`）；
  非 2xx 在 `fetch_capped` 直接 return、不读 `Retry-After`（`net.rs:125`）；schema 只有 `query` / `limit`
  （`search.rs:58`）；`[websearch]` 只有三个 key（`apps/ys-agent/src/config.rs:119`、`lib.rs:91`）。

## 决策

1. **配置面**：`[websearch]` 新增 `tavily_monthly_limit` / `deepseek_monthly_limit` / `yuanbao_monthly_limit`
   （`Option<u32>`；**未配置取默认**：1000 / 0 / 2000；**`0` = 不限**；非法值只丢该条 + 一行日志，沿用
   `sanitize_uint(min=0)` 口径）。键名由 `backends.rs` 的 `TABLE` 派生（`Row.limit_field` / `default_limit` +
    `LIMIT_SPECS` **只进注释行**（不能接 `KEY_SPECS` 的 `doc.set_str` 生效循环）；`init` 模板与默认值同源；
   `init` 模板的生效行仍只有 `[websearch]` 与三个空 key（M12）。**不引入任何环境变量**。
2. **上限进 `Backend.cap: Option<u32>`**：`resolve_backends` 在解析期填（`0` ⇒ `None`），随
   `WebConfig::set_search_config` 的 `Arc<RwLock<Vec<Backend>>>` 热替换；`run_chain` 只读 `Backend`，不回查配置。
3. **记账 `Quota` 挂 `WebConfig`（`Arc<Quota>` + 内部 `Mutex<HashMap<Kind, Entry>>`）**：随 `WebConfig` clone
   共享（子 agent 同份计数）。`Entry { month: u32, used: u32, cooldown_until: u64 }`；`month != 当月` ⇒
   惰性视 `used = 0`。**发出即计**：`attempt` 前 `reserve(kind, cap)` 原子重检 + `used += 1`（并发不超发）；
   `plan` 失败不计；超时/失败/429 已发出都计。
4. **落盘** `<root>/websearch-quota.json`（`ConfigPaths.quota`，`--config` 随父目录派生；0600，临时文件 +
   `rename`；JSON，走已有 `serde_json`）。每次 `call` 结束写一次（`spawn_blocking` 一次原子写，**失败静默 +
   `log_line`**，不进本次结果 notice）。**不**并进 `config.toml`（含密钥）也**不**并进 `state.toml`（app 层类型，
   `tools-web` 反向依赖破坏分层）。删文件只在无 `ys-agent` 运行时有效（内存旧账会被下次 `persist` 写回）。
5. **自然月 = UTC**（`unix_secs` → `yyyymm`，10 行整数 `civil_from_days` 算法）；不引时区/日期库。
6. **闸门在 `run_chain` 内**：每个后端在 `slice_for` **之前**先查 `verdict`（`Exhausted{used,limit,month}` /
   `Cooling{until}`）—— 被挡的家**不占预算切片、不发请求**，理由进 `reasons`（与链同序）。`verdict`（读，规划切片）与
   `reserve`（占，原子重检 + `used += 1`）分两步，且 `reserve` 在 `fetch_capped().await` **之前**完成并释放 guard
   （`MutexGuard` 不跨 `await`）。新增 `ChainOutcome::Blocked { reasons }`：**所有家都被闸挡、一个请求都没发** ⇒
   `is_error: true` 且文案明说 `no request was sent`（与「真试过但失败」可区分，免得模型盲目换词重搜）。
   时钟一律作为 `now: u64` 参数传入（`run_chain` 入口取一次），可注入测试。
7. **`backend` 参数**：schema 加可选 `"backend": {"type":"string","enum":[…]}`（enum 由 `TABLE` 派生）；
   合法值 ⇒ `focus_chain` 只留该家；值非法 ⇒ `ToolError::InvalidInput`（模型可自纠）；合法但未配 key ⇒
   `is_error` 文本点名该键。**指定家同样受配额/冷却闸约束**（不绕）。
8. **429 冷却**：`FetchError::Status` 加 `retry_after: Option<u64>`，**仅 429** 在判非 2xx 前读 `Retry-After`
   （只认整数秒，HTTP-date 忽略）；冷却 `now + min(retry_after.unwrap_or(60), 3600)` 写进 `Entry.cooldown_until`
   （持久化，重启后仍在）。
9. **`/login` 换 key ⇒ 该家计数归零**：`set_search_config` 比较旧链与新链同一 `kind` 的 `key`（`Option` 不等且
   任一为 `Some`），不同即 `quota.reset(kind)`（`used = 0`、`cooldown_until = 0`）；**同 key 重写 / 仅改额度键不归零**。
10. **`/status` 追加一行**：`websearch  tavily 137/1000 · deepseek 4/∞ · yuanbao 12/2000`（有已配后端时才出现；
    `CodingView.search_quota: Vec<SearchQuotaEntry>`，由 `view.rs` 每帧从 `WebConfig.quota().snapshot()` 投影；
    `build_view` 签名不动，`view0` / `push_view` / `build_view_with_loop` 填字段）。
11. **`WebConfig::from_config` 签名不变**：`from_config` 建内存账（路径 `None`）；新增 `with_quota_path(path)`
    在装配期（克隆前）换上带路径的 `Quota` 并 `load` 一次；新增 `quota()` 返回 `Arc`。测试 / 离线构造零改动。

## 理由

- **降低成本靠「先免费、后付费」**：链序不变 + 配额闸跳过超限家 ⇒ Tavily 用尽自然落 DeepSeek；元宝免费
  2000 次留给模型按 `backend` 指定（微信公众号场景）。**不改链序**保住 `tests/contracts.rs` 的
  `tavily → deepseek → yuanbao` 与 description 的 `fixed order` 契约。
- **持久化 + UTC 月窗**：不持久化则重启清零、免费额度会被重复计（多花钱）；UTC 是「不引时区库」下唯一
  可测且不依赖环境的边界选择。
- **闸门在链内而非工具外**：复用既有 `reasons` / `[fell back after: …]` 渲染路径，模型能看懂「为什么跳了这家」，
  且被挡的家 0 耗时（不耗 30s 预算）。

## 影响面

- 新：`adapters/tools-web/src/quota.rs`。
- 改：`adapters/tools-web/src/{lib,backends,search,net}.rs`；`crates/ys-config/src/paths.rs`；
  `apps/ys-agent/src/{config,init,main,view,app_loop}.rs`；`crates/ys-tui-coding/src/{view,commands}.rs`。
- 文档：`AGENTS.md`（`[websearch]` 键）、`apps/ys-agent/README.md`、`docs/design-final/{tools-web,config-toml}.md`。
- 契约测试：`adapters/tools-web/tests/contracts.rs` 的 `[websearch]` 键快照加三键。

## 否决的替代方案

- **`static`/`OnceLock` 全局账本**：若选它会观察到 `WebConfig::offline()` 的测试互相污染计数、`--config`
  隔离失效（全局一份路径）。
- **每次 `websearch` 读/写文件（不用内存账）**：若选它会观察到每调用 2 次文件 IO + 解析，且并发调用读到陈旧值。
- **并进 `state.toml` / `config.toml`**：前者要 `tools-web` 反向依赖 app 层 `StateStore`；后者会高频重写含密钥文件
  （ADR-0084 决策 1 已为此把 `state.toml` 独立）。
- **把 DeepSeek 挪到最后或把元宝提前**：若选它会改链序契约、且默认查询先打元宝（质量/内容差异由用户按 `backend` 选）。
- **全挡并进 `Failed`**：若选它会观察到全挡时返回 `All search backends failed`，模型误以为网络失败反复重试（零成本空转）。
- **不做 429 冷却（只做本地月配额）**：若选它会观察到被 429 后同进程下一次仍打同一家（白等 `Retry-After`、白耗预算）。
- **非法 `backend` 退化成默认链**：若选会观察到模型传错参数仍静默成功，无法发现写错。
- **引 `chrono`/`time` 算月窗**：若选会观察到为了一个 `yyyymm` 多一条传递依赖（仓内只在 `ratatui-widgets` 传递有 `time`）。
