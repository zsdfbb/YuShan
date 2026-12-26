# search 引擎自动选择 — 架构设计

> 日期：2026-12-22 ｜ 上游：`context.md` ｜ 决策记录：`adr-0095-search-engine-cost-selection.md`

## 1. 做成什么样子

**默认固定顺序链不变，元宝的「2000 次免费」不再当成硬闸；模型从每次 `websearch` 结果尾部看到各引擎的免费剩余与单价，效果不好时直接用现有 `backend` 参数换一家。**

做完之后新增/改变三件东西：

1. **一个默认值的语义修正**：元宝默认不再在第 2001 次被跳过，而是免费用尽后继续用 4 元/1000 次的付费档；用户仍可用 `yuanbao_monthly_limit` 显式设硬上限。
2. **`TABLE` 多两列静态成本元数据**：`free_limit` / `price_per_1k`，派生出 `COST_SPECS` 与 `/status` 的免费额度显示；不进 `KEY_SPECS`、不进 `ToolSpec`。
3. **结果尾部一行成本/换引擎提示**：告诉模型本轮各家免费剩余、付费单价，以及可用 `backend` 换一家重试。

### 1.1 产物一：`config.toml` 与 `websearch-quota.json`

`~/.yushan/config.toml` 的 `[websearch]` 段**键名与生效行不变**（`init` 模板仍只写三个空 key）：

```toml
[websearch]
tavily_key = "tvly-…"
yuanbao_key = "…"
deepseek_key = "sk-…"
# 月度硬上限（UTC 自然月；0 = 不限；缺省 1000 / 0 / 0）
# tavily_monthly_limit = 1000
# yuanbao_monthly_limit = 0
# deepseek_monthly_limit = 0
```

`<root>/websearch-quota.json` 格式不变（按 slug 索引的月度用量与冷却）：

```json
{
  "version": 1,
  "backends": {
    "tavily": { "month": 202612, "used": 1000, "cooldown_until": 0 },
    "yuanbao": { "month": 202612, "used": 2000, "cooldown_until": 0 },
    "deepseek": { "month": 202612, "used": 0, "cooldown_until": 0 }
  }
}
```

`yuanbao.used = 2000` 表示**免费额度已用完**，不是「元宝不可用」；下一次请求继续落元宝并进入 4 元/1000 次计费档。

### 1.2 产物二：模型看到的 `websearch` 描述（静态，零漂移）

`WebSearchTool::spec().description` 只补一句**静态**成本/换引擎说明，「固定顺序」措辞原样保留：

```
搜索互联网。按固定顺序尝试已配置的后端，遇到第一个能回答的就停：空结果集也会停链
（说明这条查询真的没有结果），而错误、超时与限额会落到下一家后端。最多返回
`limit` 条结果（默认 10、最多 20），每条是 标题 / URL / 摘要，摘要截到 300 字符，
整体输出封顶 2000 行 / 50KB。答案来自已配的第一家之外的后端时，输出会说明是哪一家
（如 `[via tavily]`）以及前面几家为什么被跳过。若所有后端都失败，结果是错误，
逐条列出每家后端及其失败原因。整条链共用 30 秒预算，所以慢后端约 8 秒即被放弃。
可选 `backend` 把搜索钉到某一家（tavily / yuanbao / deepseek）而不走整条链；
该家的月度配额与冷却仍然生效。成本：tavily 1000 次/月免费；yuanbao 2000 次/月免费、
超出后 4 元/1000 次；deepseek 5 元/1000 次。某家结果不理想可用 `backend` 换一家重试。
```

常驻上下文增量约 **65 个汉字 / 约 100 token**（每次请求随 `tools` JSON 带入，数值静态 ⇒ 工具表指纹锚只需更新一次）。

### 1.3 产物三：一次调用的请求与回显

**请求**（Tavily 1000/1000、元宝 2000/2000 之后的下一次常规搜索）：

```json
{ "query": "Rust async runtime internals", "limit": 10 }
```

**成功回显**（尾部成本行给出「免费已用完、元宝 4 元最便宜、可换引擎」）：

```
1. Rust Async Runtime Internals — https://doc.rust-lang.org/...
   ...
[via yuanbao]
[成本/引擎：tavily 免费 0/1000（无付费档）；yuanbao 免费 0/2000（付费 4 元/1000 次）；deepseek 免费 0/0（付费 5 元/1000 次）；结果不理想可用 backend 指定别家重试]
```

**失败回显**（沿用现有 `Blocked` / `Failed` 文案，尾部同样附成本行）：

| 情形 | 回显 |
|---|---|
| 全被闸挡（零请求） | `所有搜索后端当前都不可用（未发出任何请求），查询 \`…\`：\n- …` + `[成本/引擎：…] …` |
| 全败 | `所有搜索后端都失败，查询 \`…\`：\n- …` + `[成本/引擎：…] …` |
| 用户中止 | `搜索被用户中止。`（不加成本行） |
| 指定 `backend` 未配 key | `请求了后端 \`…\`，但 \`websearch.…\` 未配置（已配置：…）`（不加成本行） |

### 1.4 用户看到的一次会话

1. 用户在 `~/.yushan/config.toml` 配好三个 key，默认不设任何 `*_monthly_limit`。
2. 前 1000 次搜索按 `tavily → yuanbao → deepseek` 走：Tavily 免费额度内答了就停；Tavily 失败/空结果落元宝。
3. Tavily 达到 1000/1000 后，`Quota::verdict` 零请求跳过 Tavily，落元宝（免费 2000 次）。结果尾部 `[成本/引擎：…]` 行显示 `tavily 免费 0/1000`。
4. 元宝达到 2000/2000 后，**继续打元宝**（进入 4 元/1000 次档），不再因为硬闸跳去 5 元/1000 次的 DeepSeek。DeepSeek 只在元宝 429/失败或模型显式 `backend: "deepseek"` 时触达。
5. 用户觉得元宝对某类查询效果不好 ⇒ 模型读到底部提示，自己传 `backend: "tavily"` 或 `backend: "deepseek"` 换一家重试；若想给元宝设月度预算，手动在 `[websearch]` 配 `yuanbao_monthly_limit = 3000` 即可恢复硬闸。
6. 兜底真值：用量与冷却存 `websearch-quota.json`，`/status` 的 `websearch` 行按链序显示各家 `used/limit` 与免费额度；不改配置也能随时查。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 元宝默认 `cap = 0`（不限），保留 `free_limit = 2000` 作成本分档 | 免费用尽继续用 4 元/1000 次，避免硬闸跳去更贵的 5 元/1000 次 DeepSeek |
| **D2** | 成本/换引擎提示进 `ToolResult` 尾部，`ToolSpec` 只补静态成本句 | 模型能自主决策，又不让动态用量污染工具表指纹锚 |
| **D3** | 换引擎复用现有 `backend` 参数，默认仍走固定顺序 | 不引入 `strategy` / `exclude` 新参数，不改 `run_chain` 与「固定顺序」契约 |
| **D4** | `TABLE` 增静态 `free_limit` / `price_per_1k`，派生 `COST_SPECS` | 成本元数据单一真值；新引擎加一行 `Row` 即可带出成本提示 |

## 2. 模块划分与落点

```mermaid
graph TD
  T[backends.rs TABLE] --> R[resolve_backends → Backend.cap]
  T --> F[COST_SPECS / 成本提示]
  Q[quota.rs Quota] --> V[verdict / reserve]
  R --> C[WebSearchTool::call]
  V --> C
  C --> CH[run_chain]
  CH --> OUT[render_chain_outcome + 成本行]
  OUT --> ST[spawn_blocking persist]
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `backends.rs` | `Row` 增 `free_limit` / `price_per_1k`；派生 `COST_SPECS` 与 `cost_line(quota, chain, now)` | 改 | `adapters/tools-web/src/backends.rs:25-82` |
| `lib.rs` | `DEFAULT_YUANBAO_MONTHLY_LIMIT` 改 `0`；导出 `COST_SPECS` | 改 | `adapters/tools-web/src/lib.rs:120-138` |
| `search.rs` | description 补静态成本/换引擎句；`render_chain_outcome` 增成本行入口 | 改 | `adapters/tools-web/src/search.rs:45-70, 371-447` |
| `view.rs` | `/status` 用量行显示免费额度与单价 | 改 | `apps/ys-agent/src/view.rs:206-220` |
| `init.rs` / `help.rs` / README / `design-final` | 缺省值 `1000 / 0 / 0` 与免费档说明同步 | 改 | `apps/ys-agent/src/init.rs:663`、`help.rs:37` 等 |
| `toolset.rs` | 工具表指纹锚随 description 更新一次 | 改 | `apps/ys-agent/src/toolset.rs:917` |

依赖方向不变：`tools-web` 不认识 app 层类型，`Quota` 不跨 await 持锁，`tools-web` 绝不 print。

## 3. 关键数据流

```
call(query, limit, backend?)
  → focused：指定家过滤链（不回落，保持现状）
  → run_chain：for backend in 固定序链
       quota.verdict(kind, cap, now)
         ├─ Exhausted / Cooling ⇒ reasons.push，continue（0 请求）
         └─ Allow ⇒ slice_for → plan → quota.reserve → attempt
              ├─ Ok(hits)（含空）⇒ Answered，停链
              ├─ Aborted ⇒ 立刻停链
              ├─ Status 429 ⇒ quota.settle 冷却，记理由，continue
              └─ 其它 Err ⇒ 记理由，continue
  → render_chain_outcome：hits + [via x] + [此前失败：…]
  → cost_line(quota, backends, now)：追加 [成本/引擎：…] 一行
  → spawn_blocking：quota.persist()
```

失败分支：`Blocked`（全被闸挡）、`Failed`（全败）同样追加成本行；`Aborted` 与参数错误不加。

## 4. 有界性与可测不变量

- **M1 · 元宝免费用尽不硬闸**：缺省 `cap = None`，`used = 2000` 时 `verdict == Allow` 且 `reserve == true`。变异靶：把 `DEFAULT_YUANBAO_MONTHLY_LIMIT` 改回 `2000` ⇒ `backends.rs` 与 `contracts.rs` 的缺省 cap 断言红。
- **M2 · Tavily 免费硬闸不变**：缺省 `cap = Some(1000)`，`used = 1000` 时 `verdict == Exhausted`、零请求落元宝。变异靶：改 Tavily 缺省上限 ⇒ 同一断言红。
- **M3 · 用户显式上限优先**：配 `yuanbao_monthly_limit = 2500` ⇒ `cap = Some(2500)`，`used = 2500` 时 `Exhausted`；配 `0` ⇒ 不限。变异靶：`resolve_backends` 忽略显式值 ⇒ 红。
- **M4 · 成本行反映实时读数**：`used` 变化后 `[成本/引擎：…]` 行的免费剩余随之变；`Blocked` 与 `Failed` 也有该行，`Aborted` 没有。变异靶：删掉成本行或写死数字 ⇒ 渲染测试红。
- **M5 · 成本元数据单一真值**：`COST_SPECS` 与 `LIMIT_SPECS` 均由 `TABLE` 派生，不混入 `KEY_SPECS`；`init` 模板生效行仍只有三个空 key。变异靶：改 `TABLE` 不更新断言 ⇒ 契约红。
- **M6 · 固定顺序契约不破**：`description` 含「固定顺序」，`prompt.rs:635` 不变，`backend` 参数仍不回落。变异靶：动 `run_chain` 顺序或 description 措辞 ⇒ 契约红。

## 5. 成本基线

| 形态 | 每会话 | 每轮 | 依据 |
|---|---|---|---|
| 选中形态（静态描述 + 结果尾部成本行） | 工具描述 +约 100 token（常驻）；每次 `websearch` 结果 +约 60 token | 0 额外模型调用、0 额外 HTTP | 静态句约 65 汉字；成本行约 45 汉字（估算） |
| 否决：动态用量进 `ToolSpec` | 工具描述随用量变化，指纹锚每轮漂移 | 0，但破坏 `toolset.rs:917` 锚与缓存 | 工具表指纹锚机制（`apps/ys-agent/src/toolset.rs:917`） |
| 否决：新增只读 `websearch_status` 工具 | 多一个工具 schema 常驻 | 模型每轮多一次工具调用（估算 1 轮延迟 + 输入 token） | `ToolSpec` 进 `ModelRequest.tools` |
| 否决：小模型/分类器路由 | 无 | +1 次模型调用（成本与延迟均高于一次搜索本身） | 搜索单价 4–5 元/1000 次 ≈ 0.004–0.005 元/次 |

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| 元宝超 2000 次后无预算封顶 | 静默产生 4 元/1000 次费用 | 用户不设 `yuanbao_monthly_limit` 且高频搜索 | 接受：与 DeepSeek 现状一致（`cap = 0`）；成本行与 `/status` 可见，用户可显式设上限 |
| 本地计数与厂商计费有偏差 | 免费额度判定近似 | 跨进程并发 / 厂商侧口径不同 | 接受：沿用 `websearch-quota.json` 近似记账 |
| 成本行改变既有结果文本契约 | 部分断言精确匹配结果的用例需更新 | 上线后 | 随实现同步更新断言与工具表指纹锚 |
| Tavily 超出 1000 次后单价未知 | 无法与 4/5 元比较 | Tavily 超额 | 保守保留 1000 次硬闸；单价明确后再纳入比较 |

**动手前必须先验证**：`render_chain_outcome` 的既有契约测试是否对结果文本做精确匹配（若是，成本行需纳入断言而非破坏它们）。

## 7. 测试矩阵

对应 `docs/design.md` §12。

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元 | `resolve_backends` 缺省 caps = `[Some(1000), None, None]`；显式 `yuanbao_monthly_limit` 生效 | M1, M2, M3 |
| 单元 | `COST_SPECS` 与 `LIMIT_SPECS` 由 `TABLE` 派生，不混入 `KEY_SPECS` | M5 |
| 契约 | `description` 含「固定顺序」+ 静态成本句；`prompt.rs:635` 不变；`toolset.rs:917` 锚同步 | M6 |
| 集成 | `used = 2000` 元宝继续 `Allow` 并 `reserve`；Tavily `used = 1000` 跳过落元宝 | M1, M2 |
| 集成 | `render_chain_outcome_with` 的 `Answered` / `Blocked` / `Failed` 带 `[成本/引擎：…]` 行，`Aborted` 不带 | M4 |
| 集成 | `/status` 用量行显示免费额度与单价 | M5 |

## 8. 决策与否决理由

### D1 元宝默认不限，把「免费 2000 次」与「硬上限」拆开

结论：`DEFAULT_YUANBAO_MONTHLY_LIMIT` 由 `2000` 改 `0`（不限），`free_limit = 2000` 只作成本分档与展示；用户显式配 `yuanbao_monthly_limit` 才恢复硬闸。

依据：现状 `Quota::verdict`（`quota.rs:88-105`）在 `used >= cap` 时直接跳过该家。元宝 `cap = 2000` 时，第 2001 次搜索跳过 4 元/1000 次的元宝、去打 5 元/1000 次的 DeepSeek —— 与用户「免费额度用完后使用便宜的渠道」相反。改一个常量即纠正该成本序，且 `cap` 仍是可配预算闸。

**否决「保持 `cap = 2000` 硬闸并提醒用户手动调高」**：若选它，默认安装下第 2001 次仍会观察到 `[via deepseek]`（更贵），而用户要的是默认行为正确；要求每个用户手动改配置等于没修。

### D2 成本/换引擎提示进结果尾部，`ToolSpec` 只放静态成本句

结论：`description` 补静态一句成本与 `backend` 换引擎说明；每次 `websearch` 结果尾部追加 `[成本/引擎：…]` 一行，实时显示各家免费剩余与单价。

依据：模型需要「免费还剩多少 / 谁更便宜 / 换引擎怎么做」才能自主决策；`Quota::snapshot` 已有全部数据，渲染一行即可。`ToolSpec` 保持静态，避免工具表指纹锚（`toolset.rs:917`）随用量漂移。

**否决「动态用量进 `ToolSpec`」**：若选它，每次请求 `tools` JSON 都会因 `used` 变化而不同，工具表指纹锚每次变红，且所有会话的模型前缀缓存失效 —— 可观察的持续回归。

**否决「新增只读 `websearch_status` 工具」**：若选它，模型要自主选引擎必须先多一次工具调用（多一轮延迟 + 输入 token），而搜索本身仅 4–5 元/1000 次 ≈ 0.005 元/次；收益不抵开销。

### D3 换引擎复用 `backend` 参数，不改默认固定顺序

结论：默认链仍按 `TABLE` 固定顺序；模型觉得结果不好时自己传 `backend` 指定别家，仍不回落、仍受配额/冷却闸约束。

依据：`search.rs:61-65, 83-97, 118-136` 已提供该能力；`tests/contracts.rs:139` 与 `prompt.rs:635` 钉死「固定顺序」，用户也明确默认顺序不变。

**否决「在 `ToolSpec` 加 `strategy` / `exclude` 参数」**：若选它，工具表 schema 与指纹锚都要改，且「效果好不好」是模型对结果的主观判断，规则化参数无法替代模型自己决定重试 —— 增加概念而无对应收益。

**否决「小模型/分类器按 query 路由」**：若选它，每次搜索前多一次模型调用（延迟与成本均高于一次 0.005 元的搜索），且当前只有三家引擎，路由收益覆盖不了开销。

### D4 `TABLE` 增静态成本元数据，保持单一真值

结论：`Row` 增 `free_limit` / `price_per_1k`，派生 `COST_SPECS` 与成本行，不混入 `KEY_SPECS` / `LIMIT_SPECS`。

依据：`backends.rs:38-61` 已是链序、键表、额度表的唯一真值；新引擎加一行 `Row` 就能带出免费档与单价，与现有派生模式一致。

**否决「函数指针 `plan_fn`/`parse_fn` 替代 `match`」**（可扩展候选）：若选它，`plan`/`parse` 从穷尽 `match` 变成运行时函数指针，新增 `Kind` 时漏改臂不再由编译器报错，削弱现有编译护栏；当前三家差异全是数据，无需动 `match`。

**否决「`Quota` 槽位数据驱动 + `Verdict::Allow { tier }`」**（可扩展候选）：若选它，要改 `[Entry; 3]`、`KINDS`、`slot`、`Verdict` 与 `run_chain` 的判定分支；当前免费档与硬上限的区分只需一个常量 + 一行展示，改动面与风险都更大。

## 9. 明确不做

- 不做 `strategy` / `exclude` 等新路由参数——现有 `backend` 已够，模型自主判断效果。
- 不做集中式 `SearchRouter` / 月度美元预算 / 熔断器——轻量 harness 不做全局预算与熔断。
- 不做小模型/分类器路由——额外一轮模型调用贵过一次搜索。
- 不新增只读 `websearch_status` 工具——成本行已进结果，`/status` 已有用量行。
- 不改 `webfetch`、不改 `ys-core` / `ys-event` / `ys-protocol` 的 tokio 约束。

## 10. 若将来要动，接口在哪

- **扩引擎**：`backends.rs` 的 `TABLE` 加一行 `Row` + `Kind` 加变体 + `plan`/`parse` 补穷尽臂；`KEY_SPECS` / `LIMIT_SPECS` / `COST_SPECS` / `BACKEND_NAMES` 自动派生。
- **Tavily 超额单价纳入比较**：有了明确单价后，在 `Row.price_per_1k` 填值并决定是否放开 `DEFAULT_TAVILY_MONTHLY_LIMIT`。
- **付费预算硬上限**：用户配 `yuanbao_monthly_limit` 即可；若要产品级默认预算，再引入月度美元预算概念（届时另立 ADR）。

## 11. 相关文档

- `context.md` — 上下文与约束
- `../../adr/0095-search-engine-cost-selection.md` — 本方案决策记录
- `../../adr/0086-websearch-monthly-quota.md` — 月度配额与冷却（当时决策；当前形态见 `../../design-final/tools-web.md`）
