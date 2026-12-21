# websearch 按 key 限流 — 架构上下文

> 日期：2026-10-02 ｜ 性质：arch-explore 产出（现状 + 约束 + 范围）。**不做方案设计** —— 方案交 `arch-design`。

## 概述

给 `websearch` 工具加「**每个搜索后端 key 的请求次数限制**」：本地按 key 记月度用量，额度耗尽的家**跳过不请求**（降级到链上下一家）。

**目标（用户 2026-10-02 确认）：降低付费成本。**
免费额度：元宝 **2000 次/月**、Tavily **1000 次/月**；DeepSeek **无免费额度**（每次付费）。
额度过期/上策（用户 2026-10-02）：**免费额度耗尽后优先使用 DeepSeek（付费）**；**搜微信公众号内容建议用元宝搜索**。
现状链序 `tavily → deepseek → yuanbao` 把**付费的 DeepSeek 夹在两家免费之间** ⇒ 免费额度还没用完就会打 DeepSeek 花钱。

## 现有架构

### 模块边界

```
ys-config（纯 TOML 文档层，不认域类型）
   └─ apps/ys-agent/src/config.rs（Config::websearch() → WebSearchConfig）
        └─ WebConfig（adapters/tools-web/src/lib.rs:165）
             └─ WebSearchTool（adapters/tools-web/src/search.rs:25）
                  └─ run_chain / plan / fetch_capped（backends.rs:35 TABLE、net.rs）
```

- 搜索配置**唯一源**是 `~/.yushan/config.toml` 的 `[websearch]` 段，**无任何环境变量**（AGENTS.md 硬约定）。
- `WebConfig` 是**注入值**（不是 `static`）：`from_config`（lib.rs:178，生产）/ `with_client` / `offline`（测试与降级）；装配点在 `apps/ys-agent/src/main.rs:3665`，再由 `toolset.rs:83` 的 `WebSearchTool::new(web.clone())` 注入。
- 工具拿不到配置：`ToolContext` 只有 `boundary` / `cwd` / `workspace_root`。新状态**只能挂在 `WebConfig` 上**（或经它传给 `run_chain`）。
- `tools-web` **绝不 print**：诊断走 `WebConfig::degraded_hint()` / 工具结果文本（`tests/contracts.rs` 源码扫描钉死）。

### 核心抽象

| 抽象 | 出处 | 与限流相关的事实 |
|---|---|---|
| `Backend { kind, endpoint, key }` | `adapters/tools-web/src/lib.rs:129` | 一次链尝试的单位；`key` 是 `Option<String>`（手工构造可为 `None`，`require_key` 才报错） |
| `TABLE` / `resolve_backends` | `backends.rs:35` / `backends.rs:80` | 链序恒为 **tavily → deepseek → yuanbao**；未配 key 的行在解析期即剔除，故「有 key 的后端」集合是冻结的 |
| `KEY_SPECS` | `backends.rs:69`（由 `TABLE` 派生） | **被 `apps/ys-agent/src/init.rs:444/544` 当「键表」遍历**生成模板与 `/login` 选项 —— 往 `[websearch]` 加非 key 字段时不能混进 `KEY_SPECS` |
| `WebConfig.backends: Arc<RwLock<Vec<Backend>>>` | `lib.rs:169` | **clone 出去的句柄共享同一槽**（`test_clone_shares_backend_slot`）；`/login` 写 key 后 `set_search_config`（lib.rs:232）热替换，装配期克隆的工具下一次调用立刻可见 |
| `ChainOutcome` / `run_chain` | `search.rs:123` / `search.rs:140` | 链驱动**每次调用从头开始**：`budget` 30s（`CHAIN_BUDGET`），`slice_for` 均分、单家硬下界 8s，`Ok(hits)`（含空结果）停链，`Err` 记理由继续下一家，`Aborted` 立刻停链 |
| `AttemptError` | `search.rs:203` | `Plan` / `Net(FetchError)` / `Parse` / `TooLarge` 四态；**无「配额耗尽」态** |

### 关键数据流

```
模型 → tool call(websearch{query,limit})
  → WebSearchTool::call（search.rs:66）：client? → backends.is_empty()? → run_chain
      for backend in backends（链序）:
        slice_for(remaining, backends_left)  ← 预算不足则之后每家都列理由
        attempt = plan → fetch_capped(timeout(slice)) → parse
        Ok(hits)  ⇒ ChainOutcome::Answered{ index, reasons }   // index>0 输出 `[via x]`
        Err       ⇒ reasons.push("{kind}: {why}") 继续
  → render_chain_outcome：is_error = 仅 `Failed`；胜出非首家标 `[via x]`，胜出前有失败者附 `[fell back after: …]`
```

现状的**关键缺口**：

- **429 只是普通失败**：非 2xx 在 `fetch_capped` 里成 `FetchError::Status`，**不读响应体**（`tests/fixtures/README.md:45`），也无 `Retry-After` / 配额文案。
- **跨调用零记忆**：每次都按链序打第一家；链序里 DeepSeek 居中 ⇒ 免费家（Tavily）一失败就打付费的 DeepSeek，**元宝那 2000 次免费反而排最后**。
- **不记用量**：没有任何地方统计「这个 key 本月已请求 N 次」。
- **无本地配额配置位**：`[websearch]` 目前只有三个 key（`RawWebSearch`，`apps/ys-agent/src/config.rs:119`）；`WebSearchConfig` 只有三个 `Option<String>`（`lib.rs:91`）。
- **无跨调用状态容器**：`websearch` 调用在 `docs/architecture.md:284` 属**串行准入**（同一 agent loop 内），但子 agent / 后台子 agent 共享同一 `WebConfig` 克隆（`subagent.rs:1018/1318/1403` 传 `self.web.clone()`）。

### 外部依赖

| 依赖 | 用途 | 备注 |
|---|---|---|
| `reqwest` 0.12 | HTTP | 已有；**不加 `rustls-tls`** |
| `tokio` | 时间（`Instant`/`Duration`） | 已有；月度窗口判断用 `std::time` / 本地日期即可 |
| 日期/时区 | 月度窗口 | 目前仓内无时间库（需查 `Cargo.lock`）；不引新依赖即可用「按月纪元（epoch day/30 近似）」或 `SystemTime` 自算 UTC 年月 |

## 约束

- **技术**：`tools-web` 绝不 print；`[websearch]` 是唯一配置源、**不引入环境变量**；`KEY_SPECS` 被 init 模板与 `/login` 选择性遍历，新配置键必须**不**混进它；`WebConfig` 是注入值，测试必须能构造**确定性**的限流场景；单函数 ≤100 代码行；注释 ≤1 行/处。
- **性能**：链总预算 30s、单家下界 8s；**月度额度已耗尽的家应在 `attempt` 之前就跳过**（0 耗时、0 费用），不能靠打一次再退避 —— 否则浪费预算又花钱。
- **演进**：`set_search_config` 热替换后，**计数与 key 的绑定**要明确（换 key ⇒ 新额度？）；`WebConfig` 的 clone 必须共享计数槽（与 `backends` 同款 `Arc`），否则子 agent 各自计数。
- **组织**：单人维护的小仓；改动限于 `adapters/tools-web` + `apps/ys-agent/src/{config,init}` + 文档。

## 需求范围

### 范围内

- **本地按 key 记月度用量**（自然月）：超过「月度免费额度」后该 key **不再打**（不再免费）；
  **全部免费额度都耗尽后 → 回退到 DeepSeek（付费）**；单家免费额度耗尽只跳那一家，继续链上其他免费家。
- **额度重置**：进入新自然月 ⇒ 计数清零，免费额度重新可用。
- **链序与免费优先**：保留 `TABLE` 链序（既有契约），靠额度闸在选家时跳过已超额的家；免费家都用完才轮到 DeepSeek。
- **微信公众号内容 → 推荐元宝**：现状 `websearch` 无「指定后端」参数，单靠工具描述里的建议模型无法强制执行 ⇒ 需决策：加 `backend` / `prefer` 参数，还是自动规则，还是只在 description 里写建议（见未澄清问题）。
- **明确理由**：额度闸命中时给模型可见理由（沿用 `[fell back after: …]` / 全败逐条列 `reasons`），如「`tavily`: monthly free quota exhausted (1000/1000)」。

### 范围外（明确不做的）

- 不做多 key 轮换池（每 kind 一 key 的现状不变）。
- 不做上游厂商配额的**精确同步**（拿不到服务端真实计数；本地记自己发出的请求数作近似）。
- 不做全局跨进程配额协调（除非问题 5 定为要跨进程持久化）。
- 不改 `webfetch`。

### 关键场景

- **场景 1（免费额度内）**：Tavily 本月已用 800/1000 ⇒ 正常请求 Tavily。
- **场景 2（单家免费耗尽）**：Tavily 1000/1000 ⇒ **不打 Tavily**（0 秒、0 费用），跳链到下个**免费且未超额**的家（元宝）⇒ 输出 `[via …]` + `[fell back after: tavily: monthly free quota exhausted (1000/1000)]`。
- **场景 3（免费全部耗尽）**：两家免费家都超额 ⇒ **回退 DeepSeek（付费）** ⇒ 输出 `[via deepseek]` + `[fell back after: …]`（两个免费家的耗尽理由）。
- **场景 4（月度重置）**：进入新自然月 ⇒ 计数清零，免费额度重新可用。
- **场景 5（微信公众号内容）**：用户要搜微信公众号内容 ⇒ 建议/路由到元宝搜索（机制待定，见未澄清问题）。

### 异常/边界场景

- 无 `key` 或 key 为空的 `Backend`（手工构造）→ 不参与记账。
- `/login` 热替换 key ⇒ 计数归零（新 key 新额度）还是延续？
- `Boundary::Abort` 打断时（已发出的请求算，未发出的不算）。
- 额度为 0（如 DeepSeek 默认无免费额度）⇒ 该家直接跳过。
- 月度边界时区：本地（UTC+8）自然月还是 UTC 自然月？
- 子 agent 并发调用共享配额槽 → 需要原子计数（`WebConfig` 内 `Mutex`/`Atomic`），避免并发双发超买。
- 用量持久化（若要做）：写 `state.toml` 与现有 `StateStore`（`apps/ys-agent/src/state.rs`）的关系需定（`state.toml` 是 app 层，`WebConfig` 是 tools-web 层，单向依赖不能反向）。

## 未澄清问题（已由用户 2026-10-02 逐条确认）

- [x] **backend 参数**：`websearch` 提供可选参数让模型直接指定后端（了结「元宝/公众号」的落地方式）。
- [x] **免费家顺序**：保持 `tavily → deepseek → yuanbao`，优先 tavily（基于任务）。
- [x] **付费家上限**：DeepSeek 先无上限（`0`）。
- [x] **计数持久化**：要持久化；上限在 `config.toml` 配。
- [x] **自然月窗口**：按自然月（UTC，见设计 D3）。
- [x] **429 / `Retry-After` 冷却**：一起做。
- [x] **其他（`/login` 换 key 归零、`/status` 用量、配置键名）**：由设计定案，见 `design.md` §1.5。

## 后续建议

- 方案已出：`design.md` + `../../adr/0086-websearch-monthly-quota.md`。
- 用 `prototype` 验证「额度状态挂点」是否破坏现有 `set_search_config` 热替换 / `web.clone()` 共享语义。
- 测试矩阵见 `design.md` §7（M1–M10）。
