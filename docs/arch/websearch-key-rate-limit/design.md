# websearch 按 key 月度配额 — 架构设计

> 日期：2026-10-02 ｜ 上游：[`context.md`](./context.md) ｜ 决策：[ADR-0086](../../adr/0086-websearch-monthly-quota.md)
> 一句话：给 `websearch` 加**每个后端的月度请求上限**（本地记账、持久化、超限跳过该家继续链）与**可选 `backend` 参数**，并在 HTTP 429 后本地冷却该家。

## 1. 做成什么样子

**做完之后新增四件东西**：一个记账文件、一个工具参数、结果里两类新理由（配额耗尽 / 冷却中）、`/status` 一行用量。

### 1.1 产物一：磁盘上的记账文件 `~/.yushan/websearch-quota.json`

```json
{
  "version": 1,
  "backends": {
    "tavily": { "month": 202610, "used": 137, "cooldown_until": 0 },
    "deepseek": { "month": 202610, "used": 4, "cooldown_until": 0 },
    "yuanbao": { "month": 202610, "used": 12, "cooldown_until": 1760000060 }
  }
}
```

- 落点 `ConfigPaths.quota` = `<root>/websearch-quota.json`（`--config` 时随它派生，0600，临时文件 + `rename`）。
- `month` 是 `年*100+月`（UTC 自然月）；读到 `month != 当月` 即视为 `used = 0`（惰性归零，无定时任务）。
- `cooldown_until` 是 unix 秒，`0` = 未冷却。解析失败 / 缺键 ⇒ 整份当空，不阻断（与 `state.toml` 同款铁律）。

### 1.2 产物二：配置与 `/status`

`~/.yushan/config.toml` 的 `[websearch]` 段（三个新键，**全为可选**；模板里以注释列出）：

```toml
[websearch]
tavily_key = "tvly-…"
deepseek_key = "sk-…"
yuanbao_key = "sk-…"
tavily_monthly_limit = 1000     # 缺省 1000；0 = 不限
deepseek_monthly_limit = 0      # 缺省 0（付费，不限）
yuanbao_monthly_limit = 2000    # 缺省 2000；0 = 不限
```

`/status` 追加一行（**有已配后端时才出现**；`∞` = 不计上限；标 `(UTC month)` 点明月界）：

```
websearch  tavily 137/1000 · deepseek 4/∞ · yuanbao 12/2000 (UTC month)
```

### 1.3 产物三：`websearch` 的请求与回显

**请求（指定后端）**：

```json
{ "query": "某某公众号 文章", "backend": "yuanbao" }
```

`backend` 是可选字符串，取值 `tavily` / `deepseek` / `yuanbao`（大小写无关）。

**成功回显**（第一家就是被指定的 ⇒ 不标 `[via …]`；正文沿用现有 `title / url / snippet` 三行制）：

```
五个值得关注的技术公众号
https://mp.weixin.qq.com/s/abc123
某篇公众号文章的摘要……

……
```

**降级回显**（Tavily 本月 1000/1000 已用尽，链落到 DeepSeek）：

```
<搜索结果正文>

[via deepseek]
[fell back after: tavily: monthly quota exhausted (1000/1000 for 2026-10)]
```

**失败回显（每类一条，都不重试）**：

| 情形 | 回显 |
|---|---|
| `backend` 不是三家之一 | `ToolError::InvalidInput`：`unknown backend \`bogus\`; expected tavily\|deepseek\|yuanbao` |
| `backend` 合法但该家未配 key | `is_error: true`：`backend \`yuanbao\` requested but \`websearch.yuanbao_key\` is not set (configured: tavily)` |
| 全链都被配额/冷却挡下（**一个请求都没发**） | `is_error: true`：`All search backends are unavailable right now (no request was sent):\n- tavily: monthly quota exhausted (1000/1000 for 2026-10)\n- yuanbao: cooling down after HTTP 429 (42s left)` |
| 有请求失败也有被挡（走了真实请求） | 沿用 `All search backends failed …`，逐条含失败理由 + 被挡理由 |
| 429 后仍有下一家可用 | 下一家成功，notice 里带 `tavily: HTTP 429 …`，且该家进入冷却 |

### 1.4 用户看到的一次会话

1. 用户已有 `tavily_key` + `deepseek_key`；首次 `websearch` 后 `~/.yushan/websearch-quota.json` 出现 `tavily.used = 1`。
2. 用到第 1001 次：不打 Tavily（0 秒、0 费用），落到 DeepSeek，结果带 `[via deepseek]` 与 `fell back after: tavily: monthly quota exhausted (1000/1000 for 2026-10)`。
3. 用户问「某公众号的文章」：模型传 `backend: "yuanbao"`，只打元宝；元宝配额照常计数。
4. 某家回 429 且带 `Retry-After: 120`：该家进冷却 120 秒；期间每次 `websearch` 都在结果里看到它 `cooling down`，**不发该家请求**；重启后冷却仍在（持久化）。
5. 用户 `/login` 换了 `tavily_key`：该家计数归零（新 key 新额度）。
6. 兜底：手工删掉 `websearch-quota.json` ⇒ 计数从 0 开始；文件损坏 ⇒ 当空处理，**不会**让 websearch 不可用。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 配额状态挂 `WebConfig`（`Arc<Quota>` + `Mutex`），随 clone 共享 | 工具拿不到配置（`ToolContext` 无它），子 agent 共享同一份计数 |
| **D2** | 落 `<root>/websearch-quota.json`（JSON，0600，原子写） | `tools-web` 现不依赖 `ys-config`；JSON 走已有 `serde_json`，不新增依赖 |
| **D3** | 自然月用 **UTC**（`unix_secs` → `yyyymm`，纯整数） | 仓内无时区库；跨月判定与计数同一把锁，无定时任务 |
| **D4** | 上限做成 `Backend.cap: Option<u32>`（`None` = 不限） | 上限随 `set_search_config` 热替换，`run_chain` 不再读配置 |
| **D5** | 链顺序**不变**（tavily → deepseek → yuanbao），配额闸跳过超限家 | 维持 `tests/contracts.rs` 的链序契约；tavily 用尽后自然落 DeepSeek（用户明示接受付费回退） |
| **D6** | 新增 `ChainOutcome::Blocked { reasons }` | 「全被挡、0 请求」与「真试过但失败」在 is_error 与文案上要可区分 |
| **D7** | 429 读 `Retry-After` 秒数并本地冷却（缺省 60s，封顶 3600s） | 上游已限流时再打只会继续 429 并消耗预算 |
| **D8** | `backend` 参数在 `call` 内过滤链（不绕配额/冷却闸） | 参数只是选家；额度与冷却规则对指定家同样生效 |

## 2. 模块划分与落点

```mermaid
graph TD
  A[quota.rs<br/>记账+窗口+冷却] --> B[lib.rs WebConfig<br/>quota: Arc<Quota>]
  C[backends.rs<br/>resolve_backends 填 cap] --> B
  B --> D[search.rs WebSearchTool::call<br/>focus_chain / run_chain / render]
  D --> E[net.rs fetch_capped<br/>Status{retry_after}]
  F[apps/ys-agent/config.rs<br/>parse_websearch 三键] --> C
  G[main.rs 装配<br/>with_quota_path(paths.quota)] --> B
  H[view.rs + ys-tui-coding<br/>/status 用量行] --> B
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `quota.rs` | `Quota`（Mutex 内的 `[Entry; 3]` 定长数组，按 `Kind` 下标取；**不**用 `HashMap<Kind, _>`，`Kind` 现无 `Hash`）、`verdict` / `reserve` / `settle` / `reset` / `snapshot` / `persist`、`month_of(unix_secs) -> u32`、`parse_retry_after`；**时钟一律作为 `now: u64` 参数传入**（`run_chain` 入口取一次），无内部 `SystemTime::now`；`persist` 失败返回 `Err`（调用方定处置） | 新 | `adapters/tools-web/src/quota.rs` |
| `lib.rs` | `WebSearchConfig` 加三 `Option<u32>` + `DEFAULT_*_MONTHLY_LIMIT` 常量；`Backend` 加 `cap: Option<u32>`；`WebConfig` 加 `quota: Arc<Quota>`；新增 `with_quota_path(self, path)`（换新 `Quota` 并 `load` 一次）× `quota()`；`set_search_config` 里「旧链/新链同 kind 的 `key` 不同（任一为 `Some`）⇒ `reset(kind)`」（**同 key 重写不归零**） | 改 | `adapters/tools-web/src/lib.rs:91,129,165,178,232` |
| `backends.rs` | `Row` 加 `limit_field: &'static str` + `default_limit: u32`；派生 `LIMIT_SPECS`（**仅注释块**用，见下）；`resolve_backends` 填 `cap` | 改 | `adapters/tools-web/src/backends.rs:35,54,80` |
| `search.rs` | schema 加 `backend`；`call` 解析 `backend` → `focus_chain`；`run_chain` 加 `quota: Option<&Quota>` 与 `now: u64`（8 参 ⇒ `#[allow(clippy::too_many_arguments)]`，仓内先例 `view.rs:20`）；闸门、`Blocked`、`render_chain_outcome` 新文案 | 改 | `adapters/tools-web/src/search.rs:44,68,140,240` |
| `net.rs` | `FetchError::Status { status, url, retry_after: Option<u64> }`：**仅 429** 读 `Retry-After` 头（其余 2xx / 非 2xx 零变化） | 改 | `adapters/tools-web/src/net.rs:54,126` |
| `ys-config` | `ConfigPaths` 加 `quota: PathBuf`（`root.join("websearch-quota.json")`） | 改 | `crates/ys-config/src/paths.rs:13,53` |
| `apps/ys-agent/src/config.rs` | `RawWebSearch` 加三键；`parse_websearch` 用 `sanitize_uint(min=0)` 逐键解析、非法只丢该条 | 改 | `apps/ys-agent/src/config.rs:119,1043` |
| `apps/ys-agent/src/main.rs` | 装配 `WebConfig::from_config(…).with_quota_path(paths.quota.clone())`；`view0` 补 `search_quota` | 改 | `apps/ys-agent/src/main.rs:3665,2838` |
| `apps/ys-agent/src/init.rs` | 模板加一组注释行（三个 `LIMIT_SPECS` 的 `*_monthly_limit`，默认值取代码常量） | 改 | `apps/ys-agent/src/init.rs:444` |
| `apps/ys-agent/src/view.rs` + `app_loop.rs` | `search_quota_rows(web, cfg)`；`push_view` / `view0` 填 `view.search_quota`（**不动 `build_view` 签名**） | 改 | `apps/ys-agent/src/view.rs:21`、`app_loop.rs:724` |
| `ys-tui-coding` | `SearchQuotaEntry { name, used, limit: Option<u32> }`、`CodingView.search_quota: Vec<_>`（默认空）、`status_text` 追加一行 | 改 | `crates/ys-tui-coding/src/view.rs:136`、`commands.rs:893` |

`WebConfig::from_config` 签名**不变**：`Quota` 由它建为空账（内存，路径 `None`）；新增 `with_quota_path(self, path) -> Self` 在装配期（克隆前）换成带路径的 `Quota` 并立即 `load` 一次；新增 `quota() -> Arc<Quota>`。这样只有生产装配一处改，测试 / 离线构造零改动。

**依赖方向**：`tools-web` 仍**不**依赖 `ys-config`（JSON + 自有原子写）；`ys-tui-coding` 不依赖 `ys-runtime`（只收中性结构体）。`tools-web` 绝不 print：`persist` 失败返回 `Err`，默认**静默**；可选经新增 `WebConfig::with_logger(Arc<dyn Fn(&str) + Send + Sync>)`（先例 `ModelLogger`，`adapters/model-openai-compatible/src/lib.rs:93`）注入去向 —— app 装配时接 `crate::logging::log`，未注入即静默（与 `model-openai-compatible` 的 `log: Option<ModelLogger>` 同形）。**`log_line` 是 `apps/ys-agent/src/main.rs:894` 的 `pub(crate)`，`tools-web` 调不到**。

**`LIMIT_SPECS` 的边界（易错）**：`init.rs:444` 的 `KEY_SPECS` 循环给模板写的是**生效行**（`doc.set_str`）；额度键**绝不能**进去，否则用户 `init` 后三个 `*_monthly_limit` 变成生效的 `= 0`（有效行为变「不限」或「全禁」）。`LIMIT_SPECS` 只存在注释行里（`render_new` 与 `render_block` 的 `sec(…)`），默认值取 `Row.default_limit`。

## 3. 关键数据流

```
WebSearchTool::call
  parse query / limit / backend（非法 ⇒ ToolError::InvalidInput）
  client? backends.is_empty()?  ⇒ is_error（现状）
  chain = focus_chain(backends, backend)
      ├ Some(k) 不在链上 ⇒ is_error 文本（含已配清单）
      └ Some(k) 在链上 ⇒ 只留 [k]
  now = unix_secs()                         // 只取一次，全程传入（测试可注入）
  outcome = run_chain(client, &chain, query, limit, CHAIN_BUDGET, boundary, Some(cfg.quota()), now)
  spawn_blocking(cfg.quota().persist())    // 一次原子写；失败只走注入的 logger（未注入即静默），不进结果 notice
  render_chain_outcome(outcome, query, limit)

run_chain 循环（每个 backend）：
  ① 锁不跨 await：每步查/改都在同步块内完成、立即释放 guard
  ② slot = quota.verdict(kind, cap, now)      // 先读（不计数）：规划切片用
       ├ Exhausted{used,limit,month} ⇒ reasons.push("… monthly quota exhausted (used/limit for YYYY-MM)"); continue
       └ Cooling{until}             ⇒ reasons.push("… cooling down after HTTP 429 (Ns left)"); continue
  ③ slice = slice_for(remaining, backends_left)  // 被挡的家不占切片
  ③b plan(client, backend, query, limit)  // 纯函数；失败 ⇒ 记理由继续、**不计次**（排在 reserve 之前）
  ④ attempt 之前 reserve：quota.reserve(kind, cap, now)   // 原子重检 + used += 1（TOCTOU 防护）
       ├ 拒绝（并发被别处抢到最后一名额 / 别处刚把它推入冷却）⇒ 重判 `verdict` 后再记理由（不把冷却说成配额耗尽）；continue
       └ 放行 ⇒ fetch_capped(...).await（**锁已释放**；计数已 +1 = 发出即计）
             Ok(hits) ⇒ Answered（现状）
             Err(Net(Status{status:429, retry_after})) ⇒ quota.settle(kind, RateLimited{retry_after}, now) 并记理由继续
             Err(其余) ⇒ 记理由继续（计数不退）
             Err(Aborted) ⇒ Aborted（不退）
  ⑤ 中途跨月：下次 verdict 看 month != 当月 ⇒ used 归零（惰性）
  终局：全部被闸挡（gated == backends.len()）⇒ Blocked{reasons}；否则 Failed{reasons} 或 Answered
```

**为什么分 `verdict`（读）与 `reserve`（占）两步**：`verdict` 只用于规划切片（不占名额），真正要发请求时才 `reserve` 原子重检；提前盲占会把名额占在 slice 不够、根本不会发请求的家上。

**为什么 `reserve` 不能在 `attempt` 内**：`attempt` 里有 `fetch_capped().await`；`reserve` 必须在 `.await` **之前**完成并释放 guard —— 否则持锁等待网络会把整条链串行化（且触发 `clippy::await_holding_lock`）。

**为什么 `persist` 不能同步写在 `call` 末尾**：`WebSearchTool::call` 跑在 tokio worker 上，`std::fs` 写 + `rename` + `chmod` 是阻塞 IO；走 `spawn_blocking`（或 `tokio::fs`），失败只走 `WebConfig` 注入的 logger（未注入即静默）。

冷却时间：`until = now + min(retry_after.unwrap_or(60), 3600)`；`Retry-After` 只认非负整数秒（HTTP-date 形态忽略，按缺省 60s）—— 与 `adapters/model-openai-compatible/src/lib.rs:1018` 的 `parse_retry_after` 同口径（那个是私有函数，本 crate 自写一份 10 行）。

`set_search_config` 换 key 归零：先比较旧链与新链同一 `kind` 的 `key`（`Option` 不等且任一为 `Some`），不同 ⇒ `quota.reset(kind)`（`used = 0`、`cooldown_until = 0`，`month` 留当前），再换链。**同 key 重写不归零**（含仅改额度键的场景）。

**手工删文件**：只在没有 `ys-agent` 运行时有效 —— 已持有的 `Quota` 内存账会在下次 `persist` 把旧值写回。实现可选：`persist` 前重读文件，对同 `month` 的 `used` 取 `max(内存, 盘上)`（多做一次读，能兼容手工删）。

## 4. 有界性与可测不变量

- **M1 · 月窗纯函数**：`month_of(secs)` 在 `2025-12-31T23:59:59Z → 202512`、`+1s → 202601`、闰年 2/29 正确；跨月加载后 `used` 归零。变异靶：把 `civil_from_days` 的 `+` 改 `-` 或去掉 `month != cur` 归零 ⇒ 用例红。
- **M2 · 超限只跳过该家**：`cap = Some(1)`、`used = 1` ⇒ 该家**零次** HTTP 请求，落到下一家且 `reasons` 含 `monthly quota exhausted`；`Answered.index` 正确 ⇒ 输出含 `[via next]` + `fell back after`。变异靶：闸判 `>` 改 `>=` 反向 / 闸后仍 `attempt` ⇒ 用例红。
- **M3 · 全部被挡 = `Blocked` 且零请求**：所有家 gated ⇒ `Blocked`，mock server 收到 0 请求，`is_error = true`、文案含 `no request was sent`。变异靶：把 Blocked 折回 Failed ⇒ 断言红。
- **M4 · 发出即计**：成功、超时、429 的尝试都让 `used +1`；`plan` 失败（如非法 key）不计。变异靶：把 `reserve` 挪到 `Ok` 分支后 ⇒ 用例红。
- **M5 · 429 冷却**：`Retry-After: 120` ⇒ `cooldown_until = now+120`，期间同家零请求、理由含 `cooling down`；`Retry-After` 缺省 ⇒ 60s；非 429 的 `Status` 不触发冷却。变异靶：把 429 判断改 `!= 429` / 不写 cooldown ⇒ 用例红。
- **M6 · 持久化往返**：写盘后新建 `Quota::load(同路径)` 读到同值；文件 0600；坏 JSON ⇒ 空账、不 panic。变异靶：不写 `used` / 不处理解析失败 ⇒ 用例红。
- **M7 · `backend` 参数**：合法值只打该家（另一个 mock server 0 请求）；非法值 `ToolError::InvalidInput` 且零请求；合法但未配 key ⇒ `is_error` 文案点名未配键；指定家超额 ⇒ 仍被闸挡（**不绕过**）。变异靶：过滤写成「优先排序但保留其它家」⇒ 用例红。
- **M8 · 换 key 归零**：`set_search_config` 改 `tavily_key` ⇒ `tavily` 的 `used` 归零；改其它家 key 不动它。变异靶：不比较 key ⇒ 用例红。
- **M9 · `/status` 用量行**：有已配后端时出现 `websearch` 行且 `used/limit`（`∞` 表示不限）；`search_quota` 为空 ⇒ 整行省略。变异靶：改判断恒出现 ⇒ 用例红。
- **M10 · 契约不破**：`[websearch]` 键快照加三键、链序仍 `[Tavily, Deepseek, Yuanbao]`、`description` 仍含 `fixed order`、`tools-web` 源码仍无 print 宏（`contracts.rs:167` 的 8 文件清单要加 `quota.rs`，否则新文件逃过守卫）。变异靶：删掉任一 ⇒ `tests/contracts.rs` 红。
- **M11 · 锁不跨 `.await`**：`reserve`/`settle` 在 `attempt` 的 `fetch_capped().await` 之前/之后各自独立同步块；变异靶：把 `reserve` 挪进 `attempt` 并持 guard ⇒ `clippy::await_holding_lock` 或编译报错。
- **M12 · `LIMIT_SPECS` 不进生效模板**：`init` 模板的生效行**只有** `[websearch]` 与三个空 key（现有断言 `init.rs:594` 不变），三个 `*_monthly_limit` 只以 `# ` 注释行出现；变异靶：把 `LIMIT_SPECS` 接进 `doc.set_str` 循环 ⇒ 生效行断言红。
- **M13 · 同 key 重写不归零**：`set_search_config` 同 `key` 重传（或只改 `*_monthly_limit`）⇒ `used` 不变；改 key ⇒ 归零。变异靶：reset 写成无条件 ⇒ 用例红。

## 5. 成本基线

| 形态 | 每次 `websearch` 额外开销 | 依据 |
|---|---|---|
| 选中形态（`Mutex` + 内存 `HashMap`） | 1 次加锁 + 3 次 map 查找（~百纳秒）；结束时 1 次原子写（~200 字节） | 估算 |
| 每次调用都读/写文件（被否） | 每调用 2 次文件 IO + 解析 | 与一次 100ms+ 的网络搜索同量级，无收益 |
| 引入令牌桶/UTC 日期库（被否） | 新依赖 | 同仓无该依赖，月窗只需 10 行整数运算 |

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| **UTC 月界** | 东八区用户在月初/月末各有 8 小时按前一月/当月计算 | 用户本地时间跨月而 UTC 未跨 | 接受（写明）；`/status` 行标 `(UTC month)` |
| **多进程并发** | 两进程各记各的，后写者覆盖，可能少记 | 同时开两个 `ys-agent` | 接受（用量级很低）；删 `websearch-quota.json` 只在无 `ys-agent` 运行时有效（内存旧账会被写回），实现可选 `persist` 前重读取 `max` |
| **`FetchError::Status` 加字段** | 波及 `net.rs` match、`tests/network.rs:295`、`fetch.rs` 的兜底分支 | 编译期强查 | 全仓 `grep FetchError::Status` 一次改齐（4 处） |
| **`WebSearchConfig` / `Backend` 加字段** | 既有字面量构造点编译报错 | 结构体字面量不含 `..Default::default()` | 穷尽字面量 6 处 `WebSearchConfig`（`config.rs:1047,2884`、`contracts.rs:16,46,72`、`harvest.rs:43`、`lib.rs:857` 里已用 `..Default` 的除外）、5 处 `Backend`（`toolset.rs:342`、`tools.rs:50`、`mapper.rs:505`、`backends.rs:87,458`）；`harvest.rs:226/252/276` 有 `..clone()` 不受影响 —— 编译报错逐处补 |
| **计数偏保守（多发即计）** | 网络超时/连接失败也消耗本地额度 | 网络抖动 | 与上游多数计费口径一致（发出即算）；宁多算不少算，方向安全 |
| **`LIMIT_SPECS` 被误接进 `KEY_SPECS` 的循环** | 用户 `init` 后模板变成生效的 `= 0` 行（默认全变不限） | 照抄 `KEY_SPECS` 的 `doc.set_str` 写法 | M12 断言；注释写死「仅注释块」 |
| **时钟回拨** | `cooldown_until > now` 判定变长；跨月判定往回时 `used` 归零一次 | 系统时间回拨 | 接受（可忽略）；不 panic |

动手前必须先验证：`Retry-After` 头在 429 上能被 `reqwest` 的 `resp.headers()` 拿到（要**先**取 header 再判 `!is_success()`，现状在判非 2xx 时直接 return）。

## 7. 测试矩阵

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（`quota.rs`） | `month_of` 边界与闰年；`verdict`/`reserve` 的 Exhausted/Cooling/Allow；`settle` 写冷却；`reset`；`load` 坏文件⇒空；`parse_retry_after` 合法/缺省/封顶 | M1 M4 M5 M6 |
| 单元（`backends.rs`） | `resolve_backends` 填 `cap`：缺省 1000/0/2000、`Some(0)`⇒`None`（不限） | M2 |
| 单元（`search.rs`） | `focus_chain`：指定在场/不在场；`render_chain_outcome(Blocked)` 文案 | M3 M7 |
| 集成（`tests/tools.rs`） | 超限跳链（含 `[via …]` + `fell back after` 顺序与文案）、全挡零请求、429 冷却后第二次零请求、`backend` 指定/非法/未配 key | M2 M3 M5 M7 |
| 集成（`tools-web` lib 测试） | `with_quota_path` 后落盘 + 重载读到；`set_search_config` 换 key 归零；同 key 重写不归零 | M6 M8 M13 |
| 契约（`tests/contracts.rs`） | `[websearch]` 键快照加三键、链序不变、description 仍含 `fixed order`、不 print | M10 |
| `backends.rs` | `LIMIT_SPECS` 由 `TABLE` 派生：三项顺序与链序相同、默认值为 1000 / 0 / 2000 | M10 |
| `ys-tui-coding` | `CodingView::search_quota` 空 ⇒ 无行；有 ⇒ `tavily 137/1000 · deepseek 4/∞` | M9 |
| `apps/ys-agent` | `parse_websearch` 三键（类型非法只丢该条）；`init` 模板含三条注释行且取消注释是合法 TOML；生效行仍只有三空 key | M1 M10 M12 |

## 8. 决策与否决理由

### D1 状态挂 `WebConfig` 的 `Arc<Quota>`（`Mutex` 内 `HashMap`），不另建全局单例

工具只拿得到 `ToolContext`（`boundary`/`cwd`/`workspace_root`），拿不到配置；`WebConfig` 的 clone 必须共享（子 agent 拿 `web.clone()`，`subagent.rs:1018`）。`Mutex` 而非原子：一次调用只有 3 次查表，锁竞争发生在同一进程的并发工具调用间（`websearch` 本身串行准入），同文件其余共享槽也用 `RwLock`/`Mutex`（`lib.rs:169`）。

**否决「`static`/`OnceLock` 全局账本」**：若选它会观察到 `WebConfig::offline()` 的测试互相污染计数、且 `--config` 隔离失效（全局只有一份，无法按实例给路径）。

### D2 独立 JSON 文件 `websearch-quota.json`，不并进 `state.toml` 也不进 `config.toml`

`config.toml` 含密钥、用户手写，高频机器写会重写含密钥文件（ADR-0084 决策 1 已为此把 `state.toml` 独立）；`state.toml` 的 `StateStore` 在 app 层（`apps/ys-agent/src/state.rs`），`tools-web` 反向依赖它破坏分层。`tools-web` 已依赖 `serde_json`，JSON 不再加依赖。`from_config` 签名不变（`with_quota_path` 在装配期接上路径），测试与离线构造零改动。

**否决「`tools-web` 改依赖 `ys-config` 用 `ConfigDocument` 写 TOML」**：若选它会观察到 `tools-web` 的依赖树多出一层（现为 dev-dependency，改常驻）以换取一个 80 字节文件的格式化，收益不抵；且 `ys-config` 只做纯 TOML，不管 0600/原子写以外的语义。

**否决「每次 `verdict` 都读文件」**：若选它会观察到每次 `websearch` 多两次文件 IO，且并发调用读到陈旧值。

### D3 UTC 自然月、惰性归零

仓内无 `chrono`/`time` 直接依赖（`time` 只在 `ratatui-widgets` 传递依赖里），引新依赖只为一个 `yyyymm` 不值。UTC 月界是**无时区库下唯一确定性选择**，测试可跨进程复现。`month != 当月` 即视 `used = 0`，无需定时任务或启动清扫。

**否决「本地时区（UTC+8）月界」**：若选它会观察到要么引 `chrono`/手写时区表，要么比较逻辑依赖 `TZ` 环境（本仓已删掉全部 `YUSHAN_*` env，不该再引读取环境的路径）。

### D4 上限写成 `Backend.cap`，`resolve_backends` 填入，随 `set_search_config` 热替换

后端链已有一个热替换槽 `Arc<RwLock<Vec<Backend>>>`（`lib.rs:169`）；把上限作为后端的一列（与 `endpoint`/`key` 同源、同生命周期）后，`run_chain` 只读 `Backend`，不回头查配置。`/login` 改 key 同一次写盘同时刷新上限与链。

**否决「`run_chain` 额外接 `&WebSearchConfig`」**：若选它会观察到同一个值有两个来源（链里的 key 与配置里的 key 可能瞬时不一致），且每次调用多一次配置读取。

### D5 链顺序不改（tavily → deepseek → yuanbao），只靠配额闸跳过

`tests/contracts.rs::chain_order_puts_tavily_first` 与 `description` 的 `fixed order` 是发布契约；用户确认「基于任务来吧,优先 tavily」「额度耗尽后优先使用deepseek」——现有顺序正好满足：tavily 用尽 → DeepSeek（付费、默认不限）。元宝免费 2000 次主要留给模型通过 `backend` 指定的场景（搜微信公众号内容）。

**否决「把元宝提前或让付费家排最后」**：若选它会观察到用户想用 DeepSeek 质量时、默认查询仍先打元宝（质量/内容不同），且要改链序契约测试。

### D6 新增 `ChainOutcome::Blocked { reasons }`

「所有家都被配额/冷却挡住、**一个请求都没发**」与「真试过但失败」对用户的处置不同（前者要改配置/等冷却，后者可换词重试）。`Blocked` 渲染成 `is_error: true` 且文案明说 `no request was sent`，模型据此不会盲目换词重搜。

**否决「全部并进 `Failed`」**：若选它会观察到全挡时返回 `All search backends failed`，模型以为网络请求失败会反复重试 —— 每次都零成本地空转并制造「失败」噪声。

### D7 429 冷却同时做（读 `Retry-After`，缺省 60s，封顶 3600s）

用户确认「可以一起做」。`fetch_capped` 现在在非 2xx 直接 return（`net.rs:125`），要在判失败前先取 `Retry-After` 头。冷却与配额共用 `Quota` 的 `Entry`（同一持久化文件、同一把锁），闸门判定的顺序相同。

**否决「只做本地月度配额、不做冷却」**：若选会观察到同进程在被打 429 后下一次调用仍打同一家（等 `Retry-After` 要白等），预算被 429 吃掉且模型看到重复失败。

### D8 `backend` 参数只过滤链，不绕配额闸

参数只选「打哪家」，不改变「这家还有没有额度 / 是否在冷却」。非法值走 `ToolError::InvalidInput`（与缺 `query` 同类：模型参数错误，可自纠）；合法但未配 key 走 `is_error` 文本（用户要配 key，模型改不了）。

**否决「非法值退化成默认链」**：若选会观察到模型传错 backend 仍静默成功，无法发现参数写错。

## 9. 明确不做

- 不做多 key 轮换池（每 kind 一 key 的现状不变）。
- 不做上游厂商配额的精确同步（拿不到服务端真实计数）。
- 不做跨进程文件锁/全局配额协调（多进程后写者胜，见风险）。
- 不做 `webfetch` 配额（用户只要求 websearch）。
- 不做 `/websearch` 新命令（ADR-0084 已否）。
- 不做时区/本地月界。

## 10. 若将来要动，接口在哪

- 加「每日/滑动窗口」：`quota.rs::month_of` 换成 `window_of(now, Window)`；`Entry` 内部结构可换成时间戳列表，`run_chain` 与 `WebConfig` 不动。
- 加「多 key 池」：`Kind` 换成 `SlotId(Kind, u16)`；`Quota` 的 key 类型随之加宽。
- 配额耗尽后要「回退付费并设付费上限」：给 `deepseek_monthly_limit` 配一个正数即可（机制已在：`cap = Some(n)`）。
- `/status` 显示冷却倒计时：`SearchQuotaEntry` 加 `cooldown_until: u64` 字段。

## 11. 相关文档

- [`context.md`](./context.md) — 现状、约束与已确认决策
- [`../../adr/0086-websearch-monthly-quota.md`](../../adr/0086-websearch-monthly-quota.md) — 决策记录
- `docs/design-final/tools-web.md`、`docs/design-final/config-toml.md` — 实现后需补「配额」段
