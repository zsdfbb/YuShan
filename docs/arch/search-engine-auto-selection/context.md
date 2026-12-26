# search 引擎自动选择 — 架构上下文

> 日期：2026-12-22 ｜ 性质：arch-explore 产出（现状 + 约束 + 范围 + 待澄清问题）。**不做方案设计** —— 方案交 `arch-design`。

## 概述

在保留现有「固定顺序 + 配额/冷却闸」默认行为的前提下，让 agent 能用好多个搜索引擎：**默认按固定顺序先用免费额度，免费额度用完后按单价选便宜的付费渠道；当某个渠道搜索效果不好时，开放更多 search 引擎让 agent 都用起来**（通过 `backend` 参数或扩展引擎表）。

现状链序 `tavily → yuanbao → deepseek`（`adapters/tools-web/src/backends.rs:38-61` 的 `TABLE`），`run_chain` 按序逐家尝试；`Quota` 负责「超额/429 冷却 ⇒ 跳过该家」。模型目前只有可选 `backend` 参数可以把搜索钉到某一家，但**看不到各家的剩余额度与单价**，因此无法在免费额度用尽后主动挑更便宜的渠道，也无法基于任务/效果在多家之间切换。

## 现有架构

### 模块边界

```
config.toml [websearch]（唯一配置源，无 YUSHAN_* 环境变量）
   └─ apps/ys-agent/src/config.rs（Config::websearch → WebSearchConfig）
        └─ WebConfig（adapters/tools-web/src/lib.rs）
             ├─ backends: Arc<RwLock<Vec<Backend>>>（resolve_backends 按 TABLE 派生，未配 key 剔除）
             ├─ quota: Arc<Quota>（月度用量 + 429 冷却，websearch-quota.json 持久化）
             └─ WebSearchTool（search.rs）→ run_chain / plan / parse / render_chain_outcome
```

- `WebConfig` 是**注入值**（不是全局单例），clone 共享 `backends` 与 `quota` 槽；`/login` 改 key 经 `set_search_config` 热替换，子 agent 与后台子 agent 共享同一 `WebConfig` 克隆。
- 工具拿不到配置：`ToolContext` 只有 `boundary` / `cwd` / `workspace_root`；搜索状态只能挂在 `WebConfig` 上再传给 `run_chain`。
- `tools-web` **绝不 print**（`tests/contracts.rs` 源码守卫）；诊断文案由 `WebConfig::degraded_hint` / 工具结果文本产出，由 app 层决定去处。
- 系统提示里的工具指引钉死了「联网搜索（按固定顺序尝试已配置的后端，第一个有结果的就停）」（`apps/ys-agent/src/prompt.rs:635`），`tests/contracts.rs:139` 钉死 description 含「固定顺序」。

### 核心抽象

| 抽象 | 出处 | 与自动选择相关的事实 |
|---|---|---|
| `TABLE` / `resolve_backends` | `backends.rs:38-61` / `:140` | 链序唯一真值；`KEY_SPECS`、`LIMIT_SPECS`、`BACKEND_NAMES` 全由它派生；未配 key 的行在构造期剔除 |
| `Backend { kind, endpoint, key, cap }` | `lib.rs` | 一次尝试的单位；`cap: Option<u32>` 为本月上限（`None` = 不限） |
| `Kind` | `lib.rs:100-115` | `Tavily` / `Yuanbao` / `Deepseek`；`from_name` 大小写无关 |
| `WebSearchTool::spec()` | `search.rs:45-70` | schema 为 `query` / `limit` / `backend`（enum 由 `BACKEND_NAMES` 派生）；description 说明固定顺序、30s 预算、`[via x]` 与 fallback 理由 |
| `run_chain` | `search.rs:202-300` | 每次调用从链首开始；每家先 `quota.verdict`（超额/冷却跳过、记理由）→ `slice_for`（总预算 30s、单家下界 8s）→ `plan` → `reserve`（发出即计）→ `attempt`；`Ok(hits)`（含空结果）停链，`Aborted` 立刻停链 |
| `ChainOutcome` | `search.rs:182-198` | `Answered { backend, index, hits, reasons }` / `Blocked` / `Failed` / `Aborted`；非首家胜出标 `[via x]`，胜出前理由进 `[此前失败：…]` |
| `Quota` | `quota.rs:59-...` | `Mutex<[Entry; 3]>`，每家 `{ month, used, cooldown_until }`；UTC 自然月惰性归零；`verdict` / `reserve` / `settle` / `snapshot` / `persist` |
| `search_quota_rows` | `apps/ys-agent/src/view.rs:206` | `/status` 用量行：只列已配后端，按 `resolve_backends` 链序，取 `cap` 与账本 `used` |
| `CodingView.search_backends` | `apps/ys-agent/src/view.rs:51` | `/login` 选择器选项来自 `KEY_SPECS`，顺序即链序 |

### 关键数据流

```
模型 → tool call(websearch{query, limit, backend?})
  → WebSearchTool::call（search.rs:72）：参数校验 → focused 过滤链
  → run_chain：for backend in chain（固定序）
       quota.verdict（超额/冷却 ⇒ 跳过、记理由）
       slice_for → plan → quota.reserve → attempt → parse
       Ok(hits) ⇒ 停链；Err ⇒ 记理由继续
  → render_chain_outcome：输出 hits + [via x] + 此前失败理由
  → spawn_blocking 持久化 quota
```

**当前缺口**：

- **默认链固定、免费额度用尽后的行为与真实计费不符**：Tavily 1000 次/月免费、元宝 2000 次/月免费（超出后 4 元/1000 次）、DeepSeek 5 元/1000 次。现状 `yuanbao_monthly_limit` 缺省 2000 把元宝在第 2001 次直接闸掉，跳到更贵的 DeepSeek；正确策略是免费额度用完后**继续用更便宜的元宝**，而非换更贵的 DeepSeek。
- **单价/额度不可见于决策**：`Quota` 有 `snapshot` 与 `/status` 投影，但单价与计费档没有进入 `ToolSpec` / 工具结果 / 系统提示，模型无法把「元宝 4 元/1000 次 vs DeepSeek 5 元/1000 次」纳入选择。
- **任务适配性未建模**：三家引擎的检索特点（如元宝对微信公众号内容更适配）目前只散落在文档与描述建议里，没有结构化信号；`query` 本身未被用于选择。
- **效果反馈不可见**：若某渠道对当前任务搜索不好，模型只能靠结果文本判断，缺少「换一家再搜」的明确通道或成本提示。
- **固定顺序契约**：`tests/contracts.rs::descriptions_pin_chain_and_save_semantics` 要求 description 含「固定顺序」，`prompt.rs:635` 也钉死该措辞；用户已明确**保留默认固定顺序**，这两处契约可不动。

### 外部依赖

| 依赖 | 用途 | 备注 |
|---|---|---|
| `reqwest` 0.12 | HTTP | 已有；三家 API 均为 Bearer key |
| `serde_json` | 请求/响应与 `websearch-quota.json` | 已有；账本是 tools-web 自有 JSON，不并进 `config.toml` / `state.toml` |
| `tokio` | 超时、预算、`spawn_blocking` 持久化 | 已有；`run_chain` 的 `now: u64` 由调用方注入，测试可确定性构造 |
| `ys-plugin` / `ys-tool` | `WebToolsPlugin` 贡献工具 | 已有；`ToolContext` 无配置字段，状态注入点在 `WebConfig` |

## 约束

- **技术**：`tools-web` 绝不 print；`[websearch]` 是唯一配置源、不引入环境变量；`KEY_SPECS` 被 init 模板与 `/login` 选择器遍历，新配置键不得混进它；单函数 ≤100 代码行、函数名 ≤32 字符；注释 ≤1 行/处；关键逻辑要有变异测试。
- **性能**：链总预算 30s、单家下界 8s；被闸挡的家必须 0 请求、0 耗时地跳过；选择机制本身不能给每次 `websearch` 增加一轮模型调用（否则成本与延迟反增）。
- **成本**：默认固定顺序先吃 Tavily 1000 次/月免费、元宝 2000 次/月免费；之后按单价选便宜渠道（元宝 4 元/1000 次 < DeepSeek 5 元/1000 次），不得因为把元宝 2000 次当硬上限而提前落去更贵的 DeepSeek。
- **演进**：`set_search_config` 热替换 key 时对应计数归零；`WebConfig` 的 clone 必须共享选择所需状态；默认固定顺序与 description / 系统提示的「固定顺序」契约保留；扩展新引擎时 `TABLE`、`Kind`、`KEY_SPECS`、`LIMIT_SPECS`、`BACKEND_NAMES` 保持单一真值派生。
- **组织**：单人维护的小仓；改动限于 `adapters/tools-web`、`apps/ys-agent/src/{prompt,view,init,help,toolset}`、`crates/ys-tui-coding`、契约测试与文档。

## 需求范围

### 范围内（用户已定方向，细节待澄清）

- **默认策略不变**：固定顺序 `tavily → yuanbao → deepseek`，先按固定顺序使用，先用免费额度。
- **免费额度用尽后按单价选便宜渠道**：元宝 2000 次/月免费、超出 4 元/1000 次；DeepSeek 5 元/1000 次；Tavily 1000 次/月免费（超出单价待确认）。
- **效果不佳时开放更多引擎让 agent 都用起来**：agent 能基于任务/效果自主切换或指定引擎（现有 `backend` 参数是入口），并在需要时接入更多 search 引擎。
- **成本/用量信号可见**：让 agent 知道各引擎的剩余免费额度与单价，以便「先用免费、再用便宜」和「效果不好换一家」都有依据。

### 范围外（明确不做的）

- 不做多 key 轮换池（每 kind 一 key 的现状不变）。
- 不做上游厂商配额精确同步（本地记账是近似）。
- 不做全局跨进程配额协调（保持 `WebConfig` 内共享 + 落盘）。
- 不改默认固定顺序契约、不改 `webfetch`、不改 `ys-core` / `ys-event` / `ys-protocol` 的 tokio 约束。

### 关键场景

- 场景 1（免费额度内）：Tavily 800/1000、元宝 12/2000 ⇒ 默认按固定顺序打 Tavily，失败/空结果再落元宝。
- 场景 2（元宝免费额度用尽）：Tavily 已超额、元宝 2000/2000 ⇒ **继续用元宝（4 元/1000 次）**，而不是闸掉元宝去打更贵的 DeepSeek（5 元/1000 次）。
- 场景 3（效果不好换引擎）：当前引擎结果不理想或某类内容更适合别家 ⇒ agent 自主指定 `backend` 换一家再搜，必要时扩展新引擎。
- 场景 4（429 冷却）：某家 429 后本地冷却 ⇒ 跳过，结果里说明原因。
- 场景 5（显式覆盖）：模型传 `backend: "tavily"` 钉死一家，仍受配额/冷却闸约束，不回落。

### 异常/边界场景

- 零配置 / 仅配一家 / 全被闸挡 ⇒ 沿用现有 `error_result` / `ChainOutcome::Blocked` 语义。
- 元宝免费额度用尽后是否要设付费上限（预算封顶）⇒ 待澄清。
- 选择机制若引入「给模型看额度/单价」的新输出，不能破坏 `render_chain_outcome` 的既有契约测试。
- 子 agent / 后台并发调用共享同一 `Quota`：`verdict` 与 `reserve` 保持原子，选择不能绕过闸。

## 已澄清问题（用户 2026-12-22）

- [x] **排序的成本依据**：Tavily 每月 1000 次免费；元宝每月 2000 次免费，超出后 4 元/1000 次；DeepSeek 5 元/1000 次（无免费额度）。
- [x] **默认行为**：保持当前固定顺序 `tavily → yuanbao → deepseek`，不改「固定顺序」发布契约。
- [x] **免费额度用尽后**：使用便宜的 search 渠道（元宝 4 元/1000 次优先于 DeepSeek 5 元/1000 次）。
- [x] **效果不好时**：开放更多 search 引擎，让 agent 都用起来（而非锁死单一渠道）。

## 未澄清问题（待用户确认）

- [ ] **「元宝超出 2000 次后继续用」怎么落地？** 现状 `yuanbao_monthly_limit` 缺省 2000 是硬闸（第 2001 次直接跳过元宝去 DeepSeek）；是否要把元宝的默认 `cap` 改为不限（免费 2000 次内不计价、之后按 4 元/1000 次计费），还是保留硬闸并在说明里告知用户手动调高？
- [ ] **agent 自主选择的信息通道**：把「各引擎剩余免费额度 + 单价 + 效果说明」放在哪里？`websearch` 的 description（会随用量变化、触发工具表指纹锚更新）、工具结果尾部 notice、系统提示的 `/status` 行，还是新增只读工具（如 `websearch_status`）？
- [ ] **效果不佳时怎么换？** 是仅靠模型自主传 `backend` 参数重试（零代码改动，只需让它知道可选引擎与特点），还是要新增「排除某家 / 换下一家」的参数或结果提示？
- [ ] **接入更多引擎的优先级**：当前是否就要新增引擎（如 Tavily 之外的 Brave / SerpAPI / SearXNG 等），还是先把现有三家的用量/单价/选择通道打通，扩展留到后续？
- [ ] **付费预算是否要硬上限**：元宝免费用尽后是否需要月度付费预算封顶（例如 `yuanbao_monthly_limit` 配成 3000），还是完全不限、由 agent 按成本自行节制？
- [ ] **Tavily 超出 1000 次后的单价**：是否需要纳入成本比较？

## 后续建议

- 用户回答上述问题后，用 `arch-design` 出多方案对比并定案（重点比较「元宝 cap 放开 + 成本信号可见」vs「仅放开 cap」vs「新增路由参数」）。
- 定案后按 `docs/design.md` §12 测试矩阵补契约/变异测试，并同步 `docs/design-final/tools-web.md` 与 ADR。
